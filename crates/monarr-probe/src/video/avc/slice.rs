//! Progressive 8-bit 4:2:0 H.264 CABAC slice decoder (I, P, B slices;
//! 4x4 & 8x8 transforms; spatial/temporal direct; explicit & implicit weights).
//!
//! Operates directly on a border-padded `PaddedFrame` and reusable flat
//! per-picture scratch arrays with zero per-frame or per-MB heap allocations.

use anyhow::{bail, Result};

use crate::video::core::dpb::PaddedFrame;
use crate::video::core::mc::{
    avg_bi_block, chroma_mc_block, luma_mc_block, weight_bi_block, weight_uni_block,
};

use super::cabac::CabacDecoder;
use super::deblock::{
    MbMeta, FLAG_8X8DCT, FLAG_DIRECT, FLAG_I16X16, FLAG_INTRA, FLAG_IPCM, FLAG_SKIP,
    FLAG_UNIFORM_MV,
};
use super::headers::{Pps, SliceHeader, SliceType, Sps};
use super::intra::{predict_chroma_8x8, predict_i16x16, predict_i4x4, predict_i8x8};
use super::mv::{
    predict_mv, predict_p_skip_mv, spatial_direct_base, spatial_direct_col_zero,
    temporal_direct_blk, ColMotion, DirectMotion, SliceWeights,
};
use super::transform::{
    add_idct_4x4, add_idct_4x4_dc, add_idct_8x8, add_idct_8x8_dc, chroma_qp,
    idct_dequant_chroma_dc, idct_dequant_luma_dc, BLK4_XY, RC_TO_BLK4,
};

/// Reusable per-picture workspace (allocated once per resolution, cleared cheaply).
pub(crate) struct PicScratch {
    pub mb_w: usize,
    pub mb_h: usize,
    pub meta: Vec<MbMeta>,
    /// Per-MB 4-bit Cb and Cr non-zero AC bitmasks (for CABAC CBF context).
    pub nnz_cb: Vec<u8>,
    pub nnz_cr: Vec<u8>,
    /// Per-4x4-block intra prediction modes (`total_mbs * 16`).
    pub i4x4_modes: Vec<u8>,
    /// Per-4x4-block MVs (`total_mbs * 16`, H.264 raster-of-8x8 block order).
    pub mv_l0: Vec<[i16; 2]>,
    pub mv_l1: Vec<[i16; 2]>,
    pub ref_l0: Vec<i8>,
    pub ref_l1: Vec<i8>,
    pub mvd_l0: Vec<[i16; 2]>,
    pub mvd_l1: Vec<[i16; 2]>,
    /// Per-MB 16-bit direct-block bitmask (for B-slice CABAC `ref_idx` neighbor context).
    pub blk_direct: Vec<u16>,
    /// Reusable MC scratch planes for bi-pred and weighted uni-pred (avoids 768B stack zeroing/call).
    pub mc_y0: [u8; 256],
    pub mc_y1: [u8; 256],
    pub mc_c0: [u8; 64],
    pub mc_c1: [u8; 64],
    /// Reusable 8x8 and 4x4 residual blocks (zeroed only when `last_scan > 0`).
    pub blk64: [i32; 64],
    pub blk16: [i32; 16],
}

impl Default for PicScratch {
    fn default() -> Self {
        Self {
            mb_w: 0,
            mb_h: 0,
            meta: Vec::new(),
            nnz_cb: Vec::new(),
            nnz_cr: Vec::new(),
            i4x4_modes: Vec::new(),
            mv_l0: Vec::new(),
            mv_l1: Vec::new(),
            ref_l0: Vec::new(),
            ref_l1: Vec::new(),
            mvd_l0: Vec::new(),
            mvd_l1: Vec::new(),
            blk_direct: Vec::new(),
            mc_y0: [0; 256],
            mc_y1: [0; 256],
            mc_c0: [0; 64],
            mc_c1: [0; 64],
            blk64: [0; 64],
            blk16: [0; 16],
        }
    }
}

impl PicScratch {
    pub(crate) fn prepare(&mut self, mb_w: usize, mb_h: usize, is_b: bool) {
        let mbs = mb_w * mb_h;
        let blks = mbs * 16;
        if self.mb_w != mb_w || self.mb_h != mb_h {
            self.mb_w = mb_w;
            self.mb_h = mb_h;
            self.meta.resize(mbs, MbMeta::default());
            self.nnz_cb.resize(mbs, 0);
            self.nnz_cr.resize(mbs, 0);
            self.i4x4_modes.resize(blks, 2);
            self.mv_l0.resize(blks, [0, 0]);
            self.mv_l1.resize(blks, [0, 0]);
            self.ref_l0.resize(blks, -1);
            self.ref_l1.resize(blks, -1);
            self.mvd_l0.resize(blks, [0, 0]);
            self.mvd_l1.resize(blks, [0, 0]);
            self.blk_direct.resize(mbs, 0);
        } else {
            self.nnz_cb.fill(0);
            self.nnz_cr.fill(0);
            if is_b {
                self.blk_direct.fill(0);
            }
        }
    }
}

/// Read-only view of reference lists and slice context needed during MB decoding.
pub(crate) struct SliceEnv<'a> {
    pub sps: &'a Sps,
    pub pps: &'a Pps,
    pub hdr: &'a SliceHeader,
    pub cur_poc: i32,
    pub refs_l0: &'a [&'a PaddedFrame],
    pub refs_l1: &'a [&'a PaddedFrame],
    pub ref_poc_l0: &'a [i32],
    pub ref_lt_l0: &'a [bool],
    pub col_motion: Option<&'a ColMotion>,
    pub weights: &'a SliceWeights,
}

// H.264 Table 7-14 B_mb_type 4..=21: `(part_w, part_h, [(l0, l1); 2])`.
#[rustfmt::skip]
#[allow(clippy::type_complexity)]
const B_PART_TABLE: [(usize, usize, [(bool, bool); 2]); 18] = [
    (16, 8, [(true, false), (true, false)]),  // 4:  B_L0_L0_16x8
    (8, 16, [(true, false), (true, false)]),  // 5:  B_L0_L0_8x16
    (16, 8, [(false, true), (false, true)]),  // 6:  B_L1_L1_16x8
    (8, 16, [(false, true), (false, true)]),  // 7:  B_L1_L1_8x16
    (16, 8, [(true, false), (false, true)]),  // 8:  B_L0_L1_16x8
    (8, 16, [(true, false), (false, true)]),  // 9:  B_L0_L1_8x16
    (16, 8, [(false, true), (true, false)]),  // 10: B_L1_L0_16x8
    (8, 16, [(false, true), (true, false)]),  // 11: B_L1_L0_8x16
    (16, 8, [(true, false), (true, true)]),   // 12: B_L0_Bi_16x8
    (8, 16, [(true, false), (true, true)]),   // 13: B_L0_Bi_8x16
    (16, 8, [(false, true), (true, true)]),   // 14: B_L1_Bi_16x8
    (8, 16, [(false, true), (true, true)]),   // 15: B_L1_Bi_8x16
    (16, 8, [(true, true), (true, false)]),   // 16: B_Bi_L0_16x8
    (8, 16, [(true, true), (true, false)]),   // 17: B_Bi_L0_8x16
    (16, 8, [(true, true), (false, true)]),   // 18: B_Bi_L1_16x8
    (8, 16, [(true, true), (false, true)]),   // 19: B_Bi_L1_8x16
    (16, 8, [(true, true), (true, true)]),    // 20: B_Bi_Bi_16x8
    (8, 16, [(true, true), (true, true)]),    // 21: B_Bi_Bi_8x16
];

// H.264 Table 7-18 B_sub_mb_type 0..=12: `(sub_w, sub_h, use_l0, use_l1)`.
#[rustfmt::skip]
const B_SUB_TABLE: [(usize, usize, bool, bool); 13] = [
    (8, 8, false, false), // 0:  B_Direct_8x8
    (8, 8, true, false),  // 1:  B_L0_8x8
    (8, 8, false, true),  // 2:  B_L1_8x8
    (8, 8, true, true),   // 3:  B_Bi_8x8
    (8, 4, true, false),  // 4:  B_L0_8x4
    (4, 8, true, false),  // 5:  B_L0_4x8
    (8, 4, false, true),  // 6:  B_L1_8x4
    (4, 8, false, true),  // 7:  B_L1_4x8
    (8, 4, true, true),   // 8:  B_Bi_8x4
    (4, 8, true, true),   // 9:  B_Bi_4x8
    (4, 4, true, false),  // 10: B_L0_4x4
    (4, 4, false, true),  // 11: B_L1_4x4
    (4, 4, true, true),   // 12: B_Bi_4x4
];

/// Decode all macroblocks of a single-slice CABAC frame directly into `frame`.
pub(crate) fn decode_cabac_slice(
    rbsp: &[u8],
    cabac_byte_offset: usize,
    env: &SliceEnv<'_>,
    frame: &mut PaddedFrame,
    sc: &mut PicScratch,
) -> Result<()> {
    let mb_w = env.sps.mb_width;
    let mb_h = env.sps.mb_height;
    let is_i = env.hdr.slice_type == SliceType::I;
    let is_p = env.hdr.slice_type == SliceType::P;
    let is_b = env.hdr.slice_type == SliceType::B;

    sc.prepare(mb_w, mb_h, is_b);
    let mut cabac = CabacDecoder::new(
        rbsp,
        cabac_byte_offset,
        env.hdr.slice_qp,
        is_i,
        env.hdr.cabac_init_idc,
    );
    let mut prev_qp = env.hdr.slice_qp;
    let mut last_qp_delta_nz = false;

    'slice_loop: for mb_y in 0..mb_h {
        let row_base = mb_y * mb_w;
        for mb_x in 0..mb_w {
            let mb_idx = row_base + mb_x;
            if mb_idx > 0 && cabac.decode_terminate() != 0 {
                sc.meta[mb_idx..].fill(MbMeta::default());
                break 'slice_loop;
            }
            if cabac.overread() {
                bail!("CABAC read past end of slice data");
            }

            if is_i {
                let left_i16 = mb_x > 0 && (sc.meta[mb_idx - 1].flags & FLAG_I16X16 != 0);
                let top_i16 = mb_y > 0 && (sc.meta[mb_idx - mb_w].flags & FLAG_I16X16 != 0);
                let i_type = cabac.decode_intra_mb_type(3, left_i16, top_i16, true);
                decode_intra_mb(
                    &mut cabac,
                    rbsp,
                    env,
                    frame,
                    sc,
                    mb_idx,
                    mb_x,
                    mb_y,
                    i_type,
                    &mut prev_qp,
                    &mut last_qp_delta_nz,
                )?;
                continue;
            }

            // P / B slice: mb_skip_flag
            let left_skip = mb_x == 0 || (sc.meta[mb_idx - 1].flags & FLAG_SKIP != 0);
            let top_skip = mb_y == 0 || (sc.meta[mb_idx - mb_w].flags & FLAG_SKIP != 0);
            if cabac.decode_mb_skip(left_skip, top_skip, is_b) {
                if is_p {
                    decode_p_skip_mb(env, frame, sc, mb_idx, mb_x, mb_y, prev_qp);
                } else {
                    decode_b_skip_mb(env, frame, sc, mb_idx, mb_x, mb_y, prev_qp);
                }
                last_qp_delta_nz = false;
                continue;
            }

            let raw_type = if is_p {
                cabac.decode_p_mb_type()
            } else {
                let left_not_dir = mb_x > 0 && (sc.meta[mb_idx - 1].flags & FLAG_DIRECT == 0);
                let top_not_dir = mb_y > 0 && (sc.meta[mb_idx - mb_w].flags & FLAG_DIRECT == 0);
                cabac.decode_b_mb_type(left_not_dir, top_not_dir)
            };

            let intra_limit = if is_p { 5 } else { 23 };
            if raw_type >= intra_limit {
                decode_intra_mb(
                    &mut cabac,
                    rbsp,
                    env,
                    frame,
                    sc,
                    mb_idx,
                    mb_x,
                    mb_y,
                    raw_type - intra_limit,
                    &mut prev_qp,
                    &mut last_qp_delta_nz,
                )?;
            } else if is_p {
                decode_p_inter_mb(
                    &mut cabac,
                    env,
                    frame,
                    sc,
                    mb_idx,
                    mb_x,
                    mb_y,
                    raw_type,
                    &mut prev_qp,
                    &mut last_qp_delta_nz,
                )?;
            } else {
                decode_b_inter_mb(
                    &mut cabac,
                    env,
                    frame,
                    sc,
                    mb_idx,
                    mb_x,
                    mb_y,
                    raw_type,
                    &mut prev_qp,
                    &mut last_qp_delta_nz,
                )?;
            }
        }
    }

    Ok(())
}

// =========================================================================
// Helper functions for neighbor queries, writing motion, MC, and residuals
// =========================================================================

#[inline(always)]
fn wrap_qp(prev: i32, delta: i32) -> i32 {
    (prev + delta).rem_euclid(52)
}

#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn luma_cbf_neighbor(
    meta: &[MbMeta],
    mb_x: usize,
    mb_y: usize,
    mb_idx: usize,
    mb_w: usize,
    blk: usize,
    is_left: bool,
    is_intra: bool,
) -> bool {
    const LEFT: [i8; 16] = [-6, 0, -8, 2, 1, 4, 3, 6, -14, 8, -16, 10, 9, 12, 11, 14];
    const TOP: [i8; 16] = [-11, -12, 0, 1, -15, -16, 4, 5, 2, 3, 8, 9, 6, 7, 12, 13];
    let n = if is_left { LEFT[blk] } else { TOP[blk] };
    if n >= 0 {
        meta[mb_idx].blk_nz(n as usize)
    } else {
        let nblk = (-(n + 1)) as usize;
        if is_left {
            if mb_x == 0 {
                is_intra
            } else {
                meta[mb_idx - 1].blk_nz(nblk)
            }
        } else if mb_y == 0 {
            is_intra
        } else {
            meta[mb_idx - mb_w].blk_nz(nblk)
        }
    }
}

#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn chroma_cbf_neighbor(
    nnz_c: &[u8],
    mb_x: usize,
    mb_y: usize,
    mb_idx: usize,
    mb_w: usize,
    blk: usize,
    is_left: bool,
    is_intra: bool,
) -> bool {
    let (row, col) = (blk >> 1, blk & 1);
    if is_left {
        if col == 1 {
            (nnz_c[mb_idx] >> (blk - 1)) & 1 != 0
        } else if mb_x == 0 {
            is_intra
        } else {
            (nnz_c[mb_idx - 1] >> (row * 2 + 1)) & 1 != 0
        }
    } else if row == 1 {
        (nnz_c[mb_idx] >> (blk - 2)) & 1 != 0
    } else if mb_y == 0 {
        is_intra
    } else {
        (nnz_c[mb_idx - mb_w] >> (2 + col)) & 1 != 0
    }
}

#[inline(always)]
fn cbp_neighbors(
    meta: &[MbMeta],
    mb_x: usize,
    mb_y: usize,
    mb_idx: usize,
    mb_w: usize,
) -> (u8, u8, u8, u8) {
    let (left_l, left_c) = if mb_x > 0 {
        let c = meta[mb_idx - 1].cbp;
        (c & 0x0F, c >> 4)
    } else {
        (0x0F, 0)
    };
    let (top_l, top_c) = if mb_y > 0 {
        let c = meta[mb_idx - mb_w].cbp;
        (c & 0x0F, c >> 4)
    } else {
        (0x0F, 0)
    };
    (left_l, top_l, left_c, top_c)
}

#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn cabac_neighbor_ref(
    ref_store: &[i8],
    blk_direct: &[u16],
    mb_x: usize,
    mb_y: usize,
    mb_idx: usize,
    mb_w: usize,
    x4: usize,
    y4: usize,
    is_b: bool,
) -> (i8, i8) {
    let left_r = if x4 > 0 {
        let blk = RC_TO_BLK4[y4][x4 - 1];
        if is_b && ((blk_direct[mb_idx] >> blk) & 1 != 0) {
            0
        } else {
            ref_store[mb_idx * 16 + blk]
        }
    } else if mb_x > 0 {
        let blk = RC_TO_BLK4[y4][3];
        if is_b && ((blk_direct[mb_idx - 1] >> blk) & 1 != 0) {
            0
        } else {
            ref_store[(mb_idx - 1) * 16 + blk]
        }
    } else {
        -1
    };
    let top_r = if y4 > 0 {
        let blk = RC_TO_BLK4[y4 - 1][x4];
        if is_b && ((blk_direct[mb_idx] >> blk) & 1 != 0) {
            0
        } else {
            ref_store[mb_idx * 16 + blk]
        }
    } else if mb_y > 0 {
        let blk = RC_TO_BLK4[3][x4];
        if is_b && ((blk_direct[mb_idx - mb_w] >> blk) & 1 != 0) {
            0
        } else {
            ref_store[(mb_idx - mb_w) * 16 + blk]
        }
    } else {
        -1
    };
    (left_r, top_r)
}

#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn cabac_amvd(
    mvd_store: &[[i16; 2]],
    mb_x: usize,
    mb_y: usize,
    mb_idx: usize,
    mb_w: usize,
    x4: usize,
    y4: usize,
    comp: usize,
) -> u32 {
    let left = if x4 > 0 {
        u32::from(mvd_store[mb_idx * 16 + RC_TO_BLK4[y4][x4 - 1]][comp].unsigned_abs())
    } else if mb_x > 0 {
        u32::from(mvd_store[(mb_idx - 1) * 16 + RC_TO_BLK4[y4][3]][comp].unsigned_abs())
    } else {
        0
    };
    let top = if y4 > 0 {
        u32::from(mvd_store[mb_idx * 16 + RC_TO_BLK4[y4 - 1][x4]][comp].unsigned_abs())
    } else if mb_y > 0 {
        u32::from(mvd_store[(mb_idx - mb_w) * 16 + RC_TO_BLK4[3][x4]][comp].unsigned_abs())
    } else {
        0
    };
    left + top
}

#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn predict_i4x4_mode(
    i4x4_modes: &[u8],
    meta: &[MbMeta],
    mb_x: usize,
    mb_y: usize,
    mb_idx: usize,
    mb_w: usize,
    blk: usize,
    constrained_intra: bool,
) -> u8 {
    let (bx, by) = BLK4_XY[blk];
    let (x4, y4) = (bx >> 2, by >> 2);
    let left = if x4 > 0 {
        Some(i4x4_modes[mb_idx * 16 + RC_TO_BLK4[y4][x4 - 1]])
    } else if mb_x > 0 {
        let lm = meta[mb_idx - 1];
        if constrained_intra && !lm.is_intra() {
            None
        } else if !lm.is_intra() || (lm.flags & (FLAG_I16X16 | FLAG_IPCM) != 0) {
            Some(2)
        } else {
            Some(i4x4_modes[(mb_idx - 1) * 16 + RC_TO_BLK4[y4][3]])
        }
    } else {
        None
    };
    let top = if y4 > 0 {
        Some(i4x4_modes[mb_idx * 16 + RC_TO_BLK4[y4 - 1][x4]])
    } else if mb_y > 0 {
        let tm = meta[mb_idx - mb_w];
        if constrained_intra && !tm.is_intra() {
            None
        } else if !tm.is_intra() || (tm.flags & (FLAG_I16X16 | FLAG_IPCM) != 0) {
            Some(2)
        } else {
            Some(i4x4_modes[(mb_idx - mb_w) * 16 + RC_TO_BLK4[3][x4]])
        }
    } else {
        None
    };
    match (left, top) {
        (Some(l), Some(t)) => l.min(t),
        _ => 2,
    }
}

/// Fill a rectangular region `(x4, y4, w4, h4)` of a per-4x4 array for `mb_idx`.
#[inline(always)]
fn fill_4x4<T: Copy>(
    arr: &mut [T],
    mb_idx: usize,
    x4: usize,
    y4: usize,
    w4: usize,
    h4: usize,
    val: T,
) {
    let base = mb_idx * 16;
    if w4 == 4 && h4 == 4 {
        arr[base..base + 16].fill(val);
        return;
    }
    for r in y4..y4 + h4 {
        for c in x4..x4 + w4 {
            arr[base + RC_TO_BLK4[r][c]] = val;
        }
    }
}

/// Perform uni- or bi-predicted MC (luma + Cb + Cr) for partition `(px, py, pw, ph)`
/// directly into `frame`, reusing `sc.mc_*` scratch buffers with zero per-call zeroing.
#[inline]
#[allow(clippy::too_many_arguments)]
fn mc_partition(
    env: &SliceEnv<'_>,
    frame: &mut PaddedFrame,
    sc: &mut PicScratch,
    mb_x: usize,
    mb_y: usize,
    px: usize,
    py: usize,
    pw: usize,
    ph: usize,
    ref_l0: i8,
    mv_l0: [i16; 2],
    ref_l1: i8,
    mv_l1: [i16; 2],
) {
    let coded_w = frame.coded_w;
    let coded_h = frame.coded_h;
    let uv_w = coded_w / 2;
    let uv_h = coded_h / 2;
    let ys = frame.y_stride;
    let uvs = frame.uv_stride;
    let bx = (mb_x * 16 + px) as i32;
    let by = (mb_y * 16 + py) as i32;
    let y_dst = frame.y_origin + (mb_y * 16 + py) * ys + (mb_x * 16 + px);
    let cbx = (mb_x * 8 + (px >> 1)) as i32;
    let cby = (mb_y * 8 + (py >> 1)) as i32;
    let cw = pw >> 1;
    let ch = ph >> 1;
    let uv_dst = frame.uv_origin + (mb_y * 8 + (py >> 1)) * uvs + (mb_x * 8 + (px >> 1));

    let use_l0 = ref_l0 >= 0 && !env.refs_l0.is_empty();
    let use_l1 = ref_l1 >= 0 && !env.refs_l1.is_empty();

    match (use_l0, use_l1) {
        (true, false) | (false, true) => {
            let (r_ref, r_idx, mv, is_l0) = if use_l0 {
                let idx = (ref_l0 as usize).min(env.refs_l0.len() - 1);
                (env.refs_l0[idx], idx, mv_l0, true)
            } else {
                let idx = (ref_l1 as usize).min(env.refs_l1.len() - 1);
                (env.refs_l1[idx], idx, mv_l1, false)
            };
            let mvx = i32::from(mv[0]);
            let mvy = i32::from(mv[1]);
            let mut did_y = false;
            let mut did_u = false;
            let mut did_v = false;
            if env.weights.mode == 1 {
                if let Some(wt) = &env.weights.explicit {
                    let list = if is_l0 { &wt.l0 } else { &wt.l1 };
                    if let Some(rw) = list.get(r_idx) {
                        let y_unit = 1i32 << wt.luma_log2_weight_denom;
                        let c_unit = 1i32 << wt.chroma_log2_weight_denom;
                        if rw.luma_weight != y_unit || rw.luma_offset != 0 {
                            luma_mc_block(
                                &r_ref.y,
                                r_ref.y_stride,
                                coded_w,
                                coded_h,
                                bx,
                                by,
                                mvx,
                                mvy,
                                pw,
                                ph,
                                &mut sc.mc_y0,
                                16,
                            );
                            weight_uni_block(
                                &sc.mc_y0,
                                16,
                                pw,
                                ph,
                                rw.luma_weight,
                                rw.luma_offset,
                                wt.luma_log2_weight_denom,
                                &mut frame.y[y_dst..],
                                ys,
                            );
                            did_y = true;
                        }
                        if rw.chroma_weight[0] != c_unit || rw.chroma_offset[0] != 0 {
                            chroma_mc_block(
                                &r_ref.u,
                                r_ref.uv_stride,
                                uv_w,
                                uv_h,
                                cbx,
                                cby,
                                mvx,
                                mvy,
                                cw,
                                ch,
                                &mut sc.mc_c0,
                                8,
                            );
                            weight_uni_block(
                                &sc.mc_c0,
                                8,
                                cw,
                                ch,
                                rw.chroma_weight[0],
                                rw.chroma_offset[0],
                                wt.chroma_log2_weight_denom,
                                &mut frame.u[uv_dst..],
                                uvs,
                            );
                            did_u = true;
                        }
                        if rw.chroma_weight[1] != c_unit || rw.chroma_offset[1] != 0 {
                            chroma_mc_block(
                                &r_ref.v,
                                r_ref.uv_stride,
                                uv_w,
                                uv_h,
                                cbx,
                                cby,
                                mvx,
                                mvy,
                                cw,
                                ch,
                                &mut sc.mc_c0,
                                8,
                            );
                            weight_uni_block(
                                &sc.mc_c0,
                                8,
                                cw,
                                ch,
                                rw.chroma_weight[1],
                                rw.chroma_offset[1],
                                wt.chroma_log2_weight_denom,
                                &mut frame.v[uv_dst..],
                                uvs,
                            );
                            did_v = true;
                        }
                    }
                }
            }
            if !did_y {
                luma_mc_block(
                    &r_ref.y,
                    r_ref.y_stride,
                    coded_w,
                    coded_h,
                    bx,
                    by,
                    mvx,
                    mvy,
                    pw,
                    ph,
                    &mut frame.y[y_dst..],
                    ys,
                );
            }
            if !did_u {
                chroma_mc_block(
                    &r_ref.u,
                    r_ref.uv_stride,
                    uv_w,
                    uv_h,
                    cbx,
                    cby,
                    mvx,
                    mvy,
                    cw,
                    ch,
                    &mut frame.u[uv_dst..],
                    uvs,
                );
            }
            if !did_v {
                chroma_mc_block(
                    &r_ref.v,
                    r_ref.uv_stride,
                    uv_w,
                    uv_h,
                    cbx,
                    cby,
                    mvx,
                    mvy,
                    cw,
                    ch,
                    &mut frame.v[uv_dst..],
                    uvs,
                );
            }
        }
        (true, true) => {
            let r0_idx = (ref_l0 as usize).min(env.refs_l0.len() - 1);
            let r1_idx = (ref_l1 as usize).min(env.refs_l1.len() - 1);
            let r0 = env.refs_l0[r0_idx];
            let r1 = env.refs_l1[r1_idx];
            let mv0x = i32::from(mv_l0[0]);
            let mv0y = i32::from(mv_l0[1]);
            let mv1x = i32::from(mv_l1[0]);
            let mv1y = i32::from(mv_l1[1]);

            luma_mc_block(
                &r0.y,
                r0.y_stride,
                coded_w,
                coded_h,
                bx,
                by,
                mv0x,
                mv0y,
                pw,
                ph,
                &mut sc.mc_y0,
                16,
            );
            luma_mc_block(
                &r1.y,
                r1.y_stride,
                coded_w,
                coded_h,
                bx,
                by,
                mv1x,
                mv1y,
                pw,
                ph,
                &mut sc.mc_y1,
                16,
            );

            match env.weights.mode {
                1 => {
                    if let Some(wt) = &env.weights.explicit {
                        if let (Some(w0), Some(w1)) = (wt.l0.get(r0_idx), wt.l1.get(r1_idx)) {
                            weight_bi_block(
                                &sc.mc_y0,
                                &sc.mc_y1,
                                16,
                                pw,
                                ph,
                                w0.luma_weight,
                                w0.luma_offset,
                                w1.luma_weight,
                                w1.luma_offset,
                                wt.luma_log2_weight_denom,
                                &mut frame.y[y_dst..],
                                ys,
                            );
                            chroma_mc_block(
                                &r0.u,
                                r0.uv_stride,
                                uv_w,
                                uv_h,
                                cbx,
                                cby,
                                mv0x,
                                mv0y,
                                cw,
                                ch,
                                &mut sc.mc_c0,
                                8,
                            );
                            chroma_mc_block(
                                &r1.u,
                                r1.uv_stride,
                                uv_w,
                                uv_h,
                                cbx,
                                cby,
                                mv1x,
                                mv1y,
                                cw,
                                ch,
                                &mut sc.mc_c1,
                                8,
                            );
                            weight_bi_block(
                                &sc.mc_c0,
                                &sc.mc_c1,
                                8,
                                cw,
                                ch,
                                w0.chroma_weight[0],
                                w0.chroma_offset[0],
                                w1.chroma_weight[0],
                                w1.chroma_offset[0],
                                wt.chroma_log2_weight_denom,
                                &mut frame.u[uv_dst..],
                                uvs,
                            );
                            chroma_mc_block(
                                &r0.v,
                                r0.uv_stride,
                                uv_w,
                                uv_h,
                                cbx,
                                cby,
                                mv0x,
                                mv0y,
                                cw,
                                ch,
                                &mut sc.mc_c0,
                                8,
                            );
                            chroma_mc_block(
                                &r1.v,
                                r1.uv_stride,
                                uv_w,
                                uv_h,
                                cbx,
                                cby,
                                mv1x,
                                mv1y,
                                cw,
                                ch,
                                &mut sc.mc_c1,
                                8,
                            );
                            weight_bi_block(
                                &sc.mc_c0,
                                &sc.mc_c1,
                                8,
                                cw,
                                ch,
                                w0.chroma_weight[1],
                                w0.chroma_offset[1],
                                w1.chroma_weight[1],
                                w1.chroma_offset[1],
                                wt.chroma_log2_weight_denom,
                                &mut frame.v[uv_dst..],
                                uvs,
                            );
                            return;
                        }
                    }
                    avg_bi_block(&sc.mc_y0, &sc.mc_y1, 16, pw, ph, &mut frame.y[y_dst..], ys);
                    chroma_mc_block(
                        &r0.u,
                        r0.uv_stride,
                        uv_w,
                        uv_h,
                        cbx,
                        cby,
                        mv0x,
                        mv0y,
                        cw,
                        ch,
                        &mut sc.mc_c0,
                        8,
                    );
                    chroma_mc_block(
                        &r1.u,
                        r1.uv_stride,
                        uv_w,
                        uv_h,
                        cbx,
                        cby,
                        mv1x,
                        mv1y,
                        cw,
                        ch,
                        &mut sc.mc_c1,
                        8,
                    );
                    avg_bi_block(&sc.mc_c0, &sc.mc_c1, 8, cw, ch, &mut frame.u[uv_dst..], uvs);
                    chroma_mc_block(
                        &r0.v,
                        r0.uv_stride,
                        uv_w,
                        uv_h,
                        cbx,
                        cby,
                        mv0x,
                        mv0y,
                        cw,
                        ch,
                        &mut sc.mc_c0,
                        8,
                    );
                    chroma_mc_block(
                        &r1.v,
                        r1.uv_stride,
                        uv_w,
                        uv_h,
                        cbx,
                        cby,
                        mv1x,
                        mv1y,
                        cw,
                        ch,
                        &mut sc.mc_c1,
                        8,
                    );
                    avg_bi_block(&sc.mc_c0, &sc.mc_c1, 8, cw, ch, &mut frame.v[uv_dst..], uvs);
                }
                2 => {
                    let w0 = if r0_idx < 16 && r1_idx < 16 {
                        i32::from(env.weights.implicit_w0[r0_idx][r1_idx])
                    } else {
                        32
                    };
                    let w1 = 64 - w0;
                    weight_bi_block(
                        &sc.mc_y0,
                        &sc.mc_y1,
                        16,
                        pw,
                        ph,
                        w0,
                        0,
                        w1,
                        0,
                        5,
                        &mut frame.y[y_dst..],
                        ys,
                    );
                    chroma_mc_block(
                        &r0.u,
                        r0.uv_stride,
                        uv_w,
                        uv_h,
                        cbx,
                        cby,
                        mv0x,
                        mv0y,
                        cw,
                        ch,
                        &mut sc.mc_c0,
                        8,
                    );
                    chroma_mc_block(
                        &r1.u,
                        r1.uv_stride,
                        uv_w,
                        uv_h,
                        cbx,
                        cby,
                        mv1x,
                        mv1y,
                        cw,
                        ch,
                        &mut sc.mc_c1,
                        8,
                    );
                    weight_bi_block(
                        &sc.mc_c0,
                        &sc.mc_c1,
                        8,
                        cw,
                        ch,
                        w0,
                        0,
                        w1,
                        0,
                        5,
                        &mut frame.u[uv_dst..],
                        uvs,
                    );
                    chroma_mc_block(
                        &r0.v,
                        r0.uv_stride,
                        uv_w,
                        uv_h,
                        cbx,
                        cby,
                        mv0x,
                        mv0y,
                        cw,
                        ch,
                        &mut sc.mc_c0,
                        8,
                    );
                    chroma_mc_block(
                        &r1.v,
                        r1.uv_stride,
                        uv_w,
                        uv_h,
                        cbx,
                        cby,
                        mv1x,
                        mv1y,
                        cw,
                        ch,
                        &mut sc.mc_c1,
                        8,
                    );
                    weight_bi_block(
                        &sc.mc_c0,
                        &sc.mc_c1,
                        8,
                        cw,
                        ch,
                        w0,
                        0,
                        w1,
                        0,
                        5,
                        &mut frame.v[uv_dst..],
                        uvs,
                    );
                }
                _ => {
                    avg_bi_block(&sc.mc_y0, &sc.mc_y1, 16, pw, ph, &mut frame.y[y_dst..], ys);
                    chroma_mc_block(
                        &r0.u,
                        r0.uv_stride,
                        uv_w,
                        uv_h,
                        cbx,
                        cby,
                        mv0x,
                        mv0y,
                        cw,
                        ch,
                        &mut sc.mc_c0,
                        8,
                    );
                    chroma_mc_block(
                        &r1.u,
                        r1.uv_stride,
                        uv_w,
                        uv_h,
                        cbx,
                        cby,
                        mv1x,
                        mv1y,
                        cw,
                        ch,
                        &mut sc.mc_c1,
                        8,
                    );
                    avg_bi_block(&sc.mc_c0, &sc.mc_c1, 8, cw, ch, &mut frame.u[uv_dst..], uvs);
                    chroma_mc_block(
                        &r0.v,
                        r0.uv_stride,
                        uv_w,
                        uv_h,
                        cbx,
                        cby,
                        mv0x,
                        mv0y,
                        cw,
                        ch,
                        &mut sc.mc_c0,
                        8,
                    );
                    chroma_mc_block(
                        &r1.v,
                        r1.uv_stride,
                        uv_w,
                        uv_h,
                        cbx,
                        cby,
                        mv1x,
                        mv1y,
                        cw,
                        ch,
                        &mut sc.mc_c1,
                        8,
                    );
                    avg_bi_block(&sc.mc_c0, &sc.mc_c1, 8, cw, ch, &mut frame.v[uv_dst..], uvs);
                }
            }
        }
        (false, false) => {
            for r in 0..ph {
                frame.y[y_dst + r * ys..y_dst + r * ys + pw].fill(128);
            }
            for r in 0..ch {
                frame.u[uv_dst + r * uvs..uv_dst + r * uvs + cw].fill(128);
                frame.v[uv_dst + r * uvs..uv_dst + r * uvs + cw].fill(128);
            }
        }
    }
}

/// Decode CABAC chroma residual (DC + AC) and add directly to `frame.u` / `frame.v`.
#[allow(clippy::too_many_arguments)]
fn decode_chroma_residual(
    cabac: &mut CabacDecoder<'_>,
    env: &SliceEnv<'_>,
    frame: &mut PaddedFrame,
    sc: &mut PicScratch,
    mb_idx: usize,
    mb_x: usize,
    mb_y: usize,
    cbp_chroma: u8,
    qp_y: i32,
    is_intra: bool,
) {
    if cbp_chroma == 0 {
        return;
    }
    let mb_w = sc.mb_w;
    let mut dc = [[0i32; 4]; 2];
    for (plane, d) in dc.iter_mut().enumerate() {
        let bit = 1 + plane;
        let left = if mb_x > 0 {
            (sc.meta[mb_idx - 1].dc_nz >> bit) & 1 != 0
        } else {
            is_intra
        };
        let top = if mb_y > 0 {
            (sc.meta[mb_idx - mb_w].dc_nz >> bit) & 1 != 0
        } else {
            is_intra
        };
        if cabac.decode_cbf(3, left, top) {
            cabac.decode_residual_chroma_dc(d);
            sc.meta[mb_idx].dc_nz |= 1 << bit;
        }
    }

    let uvs = frame.uv_stride;
    let uv_base = frame.uv_origin + mb_y * 8 * uvs + mb_x * 8;
    let qp_cb = chroma_qp(qp_y, env.pps.chroma_qp_index_offset);
    let qp_cr = chroma_qp(qp_y, env.pps.second_chroma_qp_index_offset);
    idct_dequant_chroma_dc(&mut dc[0], qp_cb);
    idct_dequant_chroma_dc(&mut dc[1], qp_cr);

    for (plane, plane_dc) in dc.iter().enumerate() {
        let qp_c = if plane == 0 { qp_cb } else { qp_cr } as usize;
        let dst = if plane == 0 {
            &mut frame.u
        } else {
            &mut frame.v
        };
        let nnz_arr = if plane == 0 {
            &mut sc.nnz_cb
        } else {
            &mut sc.nnz_cr
        };
        for (blk, &dc_val) in plane_dc.iter().enumerate() {
            let bx = (blk & 1) * 4;
            let by = (blk >> 1) * 4;
            let base = uv_base + by * uvs + bx;
            if cbp_chroma >= 2 {
                let left =
                    chroma_cbf_neighbor(nnz_arr, mb_x, mb_y, mb_idx, mb_w, blk, true, is_intra);
                let top =
                    chroma_cbf_neighbor(nnz_arr, mb_x, mb_y, mb_idx, mb_w, blk, false, is_intra);
                if cabac.decode_cbf(4, left, top) {
                    let mut block = [0i32; 16];
                    block[0] = dc_val;
                    cabac.decode_residual_4x4_dequant(4, 1, qp_c, &mut block);
                    nnz_arr[mb_idx] |= 1 << blk;
                    add_idct_4x4(&mut block, dst, base, uvs);
                    continue;
                }
            }
            if dc_val != 0 {
                add_idct_4x4_dc(dc_val, dst, base, uvs);
            }
        }
    }
}

/// Decode CABAC inter luma residual (either 4x4 or 8x8) and add directly to `frame.y`.
#[allow(clippy::too_many_arguments)]
fn decode_inter_luma_residual(
    cabac: &mut CabacDecoder<'_>,
    frame: &mut PaddedFrame,
    sc: &mut PicScratch,
    mb_idx: usize,
    mb_x: usize,
    mb_y: usize,
    cbp_luma: u8,
    use_8x8: bool,
    qp_y: i32,
) {
    if cbp_luma == 0 {
        return;
    }
    let ys = frame.y_stride;
    let y_base = frame.y_origin + mb_y * 16 * ys + mb_x * 16;
    let mb_w = sc.mb_w;

    if use_8x8 {
        for blk8 in 0..4 {
            if (cbp_luma >> blk8) & 1 == 0 {
                continue;
            }
            let (tc, last, row_mask) = cabac.decode_residual_8x8_dequant(qp_y, &mut sc.blk64);
            if tc > 0 {
                sc.meta[mb_idx].nnz_y |= 0x000Fu16 << (blk8 * 4);
                let ox = (blk8 & 1) * 8;
                let oy = (blk8 >> 1) * 8;
                let base = y_base + oy * ys + ox;
                if last == 0 {
                    add_idct_8x8_dc(sc.blk64[0], &mut frame.y, base, ys);
                } else {
                    add_idct_8x8(&mut sc.blk64, row_mask, &mut frame.y, base, ys);
                }
            }
        }
    } else {
        for blk8 in 0..4 {
            if (cbp_luma >> blk8) & 1 == 0 {
                continue;
            }
            for sub in 0..4 {
                let blk = blk8 * 4 + sub;
                let left = luma_cbf_neighbor(&sc.meta, mb_x, mb_y, mb_idx, mb_w, blk, true, false);
                let top = luma_cbf_neighbor(&sc.meta, mb_x, mb_y, mb_idx, mb_w, blk, false, false);
                if cabac.decode_cbf(2, left, top) {
                    let (_, last) =
                        cabac.decode_residual_4x4_dequant(2, 0, qp_y as usize, &mut sc.blk16);
                    sc.meta[mb_idx].nnz_y |= 1u16 << blk;
                    let (ox, oy) = BLK4_XY[blk];
                    let base = y_base + oy * ys + ox;
                    if last == 0 {
                        add_idct_4x4_dc(sc.blk16[0], &mut frame.y, base, ys);
                    } else {
                        add_idct_4x4(&mut sc.blk16, &mut frame.y, base, ys);
                    }
                }
            }
        }
    }
}

// =========================================================================
// Intra MB decoder (I_4x4, I_8x8, I_16x16, I_PCM)
// =========================================================================

#[allow(clippy::too_many_arguments)]
fn decode_intra_mb(
    cabac: &mut CabacDecoder<'_>,
    rbsp: &[u8],
    env: &SliceEnv<'_>,
    frame: &mut PaddedFrame,
    sc: &mut PicScratch,
    mb_idx: usize,
    mb_x: usize,
    mb_y: usize,
    i_type: u32,
    prev_qp: &mut i32,
    last_qp_delta_nz: &mut bool,
) -> Result<()> {
    let mb_w = sc.mb_w;
    let ys = frame.y_stride;
    let uvs = frame.uv_stride;
    let y_base = frame.y_origin + mb_y * 16 * ys + mb_x * 16;
    let uv_base = frame.uv_origin + mb_y * 8 * uvs + mb_x * 8;

    // Intra MB has no motion vectors / refs / MVDs (skip dead L1 writes on I/P slices).
    let blk_base = mb_idx * 16;
    if env.hdr.slice_type != SliceType::I {
        sc.ref_l0[blk_base..blk_base + 16].fill(-1);
        sc.mv_l0[blk_base..blk_base + 16].fill([0, 0]);
        sc.mvd_l0[blk_base..blk_base + 16].fill([0, 0]);
        if env.hdr.slice_type == SliceType::B {
            sc.ref_l1[blk_base..blk_base + 16].fill(-1);
            sc.mv_l1[blk_base..blk_base + 16].fill([0, 0]);
            sc.mvd_l1[blk_base..blk_base + 16].fill([0, 0]);
        }
    }

    if i_type == 25 {
        // I_PCM
        let pos = cabac.pcm_byte_position();
        if pos + 384 > rbsp.len() {
            bail!("truncated I_PCM macroblock");
        }
        let pcm = &rbsp[pos..pos + 384];
        for r in 0..16 {
            frame.y[y_base + r * ys..y_base + r * ys + 16]
                .copy_from_slice(&pcm[r * 16..r * 16 + 16]);
        }
        for r in 0..8 {
            frame.u[uv_base + r * uvs..uv_base + r * uvs + 8]
                .copy_from_slice(&pcm[256 + r * 8..256 + r * 8 + 8]);
            frame.v[uv_base + r * uvs..uv_base + r * uvs + 8]
                .copy_from_slice(&pcm[320 + r * 8..320 + r * 8 + 8]);
        }
        cabac.reinit(pos + 384);
        sc.meta[mb_idx] = MbMeta {
            qp_y: 0,
            flags: FLAG_INTRA | FLAG_IPCM,
            nnz_y: 0xFFFF,
            cbp: 0x2F,
            chroma_pred: 0,
            dc_nz: 0x07,
            _pad: 0,
        };
        sc.nnz_cb[mb_idx] = 0x0F;
        sc.nnz_cr[mb_idx] = 0x0F;
        *prev_qp = 0;
        *last_qp_delta_nz = false;
        return Ok(());
    }

    let ci = env.pps.constrained_intra_pred_flag;
    let has_left_mb = mb_x > 0 && (!ci || sc.meta[mb_idx - 1].is_intra());
    let has_above_mb = mb_y > 0 && (!ci || sc.meta[mb_idx - mb_w].is_intra());
    let has_al_mb = mb_x > 0 && mb_y > 0 && (!ci || sc.meta[mb_idx - mb_w - 1].is_intra());
    let has_ar_mb = mb_y > 0 && mb_x + 1 < mb_w && (!ci || sc.meta[mb_idx - mb_w + 1].is_intra());

    if i_type == 0 {
        // I_4x4 or I_8x8
        let left_8x8 = mb_x > 0 && sc.meta[mb_idx - 1].is_8x8dct();
        let top_8x8 = mb_y > 0 && sc.meta[mb_idx - mb_w].is_8x8dct();
        let use_8x8 =
            env.pps.transform_8x8_mode_flag && cabac.decode_transform_8x8_flag(left_8x8, top_8x8);

        let mut modes = [2u8; 16];
        if use_8x8 {
            for blk8 in 0..4 {
                let blk = blk8 * 4;
                let pred =
                    predict_i4x4_mode(&sc.i4x4_modes, &sc.meta, mb_x, mb_y, mb_idx, mb_w, blk, ci);
                let mode = cabac.decode_intra4x4_mode(pred);
                modes[blk..blk + 4].fill(mode);
                sc.i4x4_modes[blk_base + blk..blk_base + blk + 4].fill(mode);
            }
        } else {
            for (blk, slot) in modes.iter_mut().enumerate() {
                let pred =
                    predict_i4x4_mode(&sc.i4x4_modes, &sc.meta, mb_x, mb_y, mb_idx, mb_w, blk, ci);
                let mode = cabac.decode_intra4x4_mode(pred);
                *slot = mode;
                sc.i4x4_modes[blk_base + blk] = mode;
            }
        }

        let left_cm = mb_x > 0 && sc.meta[mb_idx - 1].chroma_pred != 0;
        let top_cm = mb_y > 0 && sc.meta[mb_idx - mb_w].chroma_pred != 0;
        let chroma_mode = cabac.decode_chroma_pred_mode(left_cm, top_cm);

        let (left_l, top_l, left_c, top_c) = cbp_neighbors(&sc.meta, mb_x, mb_y, mb_idx, mb_w);
        let cbp_luma = cabac.decode_cbp_luma(left_l, top_l);
        let cbp_chroma = cabac.decode_cbp_chroma(left_c, top_c);

        let qp_y = if cbp_luma != 0 || cbp_chroma != 0 {
            let delta = cabac.decode_mb_qp_delta(*last_qp_delta_nz);
            *last_qp_delta_nz = delta != 0;
            let q = wrap_qp(*prev_qp, delta);
            *prev_qp = q;
            q
        } else {
            *last_qp_delta_nz = false;
            *prev_qp
        };

        sc.meta[mb_idx] = MbMeta {
            qp_y: qp_y as i8,
            flags: FLAG_INTRA | if use_8x8 { FLAG_8X8DCT } else { 0 },
            nnz_y: 0,
            cbp: cbp_luma | (cbp_chroma << 4),
            chroma_pred: chroma_mode,
            dc_nz: 0,
            _pad: 0,
        };

        if use_8x8 {
            for blk8 in 0..4 {
                let ox = (blk8 & 1) * 8;
                let oy = (blk8 >> 1) * 8;
                let has_above = oy > 0 || has_above_mb;
                let has_left = ox > 0 || has_left_mb;
                let has_al = match (ox > 0, oy > 0) {
                    (true, true) => true,
                    (false, true) => has_left_mb,
                    (true, false) => has_above_mb,
                    (false, false) => has_al_mb,
                };
                let has_ar = match blk8 {
                    0 => has_above_mb,
                    1 => has_ar_mb,
                    2 => true,
                    3 => false,
                    _ => unreachable!(),
                };
                let base = y_base + oy * ys + ox;
                predict_i8x8(
                    &mut frame.y,
                    base,
                    ys,
                    modes[blk8 * 4],
                    has_above,
                    has_left,
                    has_al,
                    has_ar,
                );
                if (cbp_luma >> blk8) & 1 != 0 {
                    let (tc, last, row_mask) =
                        cabac.decode_residual_8x8_dequant(qp_y, &mut sc.blk64);
                    if tc > 0 {
                        sc.meta[mb_idx].nnz_y |= 0x000Fu16 << (blk8 * 4);
                        if last == 0 {
                            add_idct_8x8_dc(sc.blk64[0], &mut frame.y, base, ys);
                        } else {
                            add_idct_8x8(&mut sc.blk64, row_mask, &mut frame.y, base, ys);
                        }
                    }
                }
            }
        } else {
            // I_4x4: reconstruct block by block in H.264 0..16 scan order.
            for (blk, &mode) in modes.iter().enumerate() {
                let (ox, oy) = BLK4_XY[blk];
                let has_above = oy > 0 || has_above_mb;
                let has_left = ox > 0 || has_left_mb;
                let has_al = match (ox > 0, oy > 0) {
                    (true, true) => true,
                    (false, true) => has_left_mb,
                    (true, false) => has_above_mb,
                    (false, false) => has_al_mb,
                };
                // Above-right availability for 4x4 block within MB (spec Table 6-2):
                // Blocks 3, 7, 11, 13, 15 never have above-right; block 5 uses MB above-right.
                let has_ar = match blk {
                    0 | 1 | 4 => has_above_mb,
                    5 => has_ar_mb,
                    2 | 6 | 8 | 9 | 10 | 12 | 14 => true,
                    _ => false, // 3, 7, 11, 13, 15
                };
                let base = y_base + oy * ys + ox;
                predict_i4x4(
                    &mut frame.y,
                    base,
                    ys,
                    mode,
                    has_above,
                    has_left,
                    has_al,
                    has_ar,
                );
                if (cbp_luma >> (blk >> 2)) & 1 != 0 {
                    let left =
                        luma_cbf_neighbor(&sc.meta, mb_x, mb_y, mb_idx, mb_w, blk, true, true);
                    let top =
                        luma_cbf_neighbor(&sc.meta, mb_x, mb_y, mb_idx, mb_w, blk, false, true);
                    if cabac.decode_cbf(2, left, top) {
                        let (_, last) =
                            cabac.decode_residual_4x4_dequant(2, 0, qp_y as usize, &mut sc.blk16);
                        sc.meta[mb_idx].nnz_y |= 1u16 << blk;
                        if last == 0 {
                            add_idct_4x4_dc(sc.blk16[0], &mut frame.y, base, ys);
                        } else {
                            add_idct_4x4(&mut sc.blk16, &mut frame.y, base, ys);
                        }
                    }
                }
            }
        }

        // Chroma intra prediction + residual
        predict_chroma_8x8(
            &mut frame.u,
            uv_base,
            uvs,
            chroma_mode,
            has_above_mb,
            has_left_mb,
            has_al_mb,
        );
        predict_chroma_8x8(
            &mut frame.v,
            uv_base,
            uvs,
            chroma_mode,
            has_above_mb,
            has_left_mb,
            has_al_mb,
        );
        decode_chroma_residual(
            cabac, env, frame, sc, mb_idx, mb_x, mb_y, cbp_chroma, qp_y, true,
        );
    } else {
        // I_16x16 (i_type 1..=24)
        let idx = i_type - 1;
        let pred_mode = (idx & 3) as u8;
        let cbp_chroma = ((idx >> 2) % 3) as u8;
        let cbp_luma = if idx >= 12 { 15u8 } else { 0u8 };

        let left_cm = mb_x > 0 && sc.meta[mb_idx - 1].chroma_pred != 0;
        let top_cm = mb_y > 0 && sc.meta[mb_idx - mb_w].chroma_pred != 0;
        let chroma_mode = cabac.decode_chroma_pred_mode(left_cm, top_cm);

        let delta = cabac.decode_mb_qp_delta(*last_qp_delta_nz);
        *last_qp_delta_nz = delta != 0;
        let qp_y = wrap_qp(*prev_qp, delta);
        *prev_qp = qp_y;

        sc.meta[mb_idx] = MbMeta {
            qp_y: qp_y as i8,
            flags: FLAG_INTRA | FLAG_I16X16,
            nnz_y: 0,
            cbp: cbp_luma | (cbp_chroma << 4),
            chroma_pred: chroma_mode,
            dc_nz: 0,
            _pad: 0,
        };

        // Luma prediction
        predict_i16x16(
            &mut frame.y,
            y_base,
            ys,
            pred_mode,
            has_above_mb,
            has_left_mb,
            has_al_mb,
        );

        // Luma DC (cat = 0)
        let mut luma_dc = [0i32; 16];
        let dc_left = if mb_x > 0 {
            sc.meta[mb_idx - 1].dc_nz & 1 != 0
        } else {
            true
        };
        let dc_top = if mb_y > 0 {
            sc.meta[mb_idx - mb_w].dc_nz & 1 != 0
        } else {
            true
        };
        if cabac.decode_cbf(0, dc_left, dc_top) {
            cabac.decode_residual_luma_dc(&mut luma_dc);
            sc.meta[mb_idx].dc_nz |= 1;
            idct_dequant_luma_dc(&mut luma_dc, qp_y);
        }

        // Luma AC (cat = 1) + 4x4 IDCT
        for (blk, &(ox, oy)) in BLK4_XY.iter().enumerate() {
            let dc_val = luma_dc[(oy >> 2) * 4 + (ox >> 2)];
            let base = y_base + oy * ys + ox;
            if cbp_luma != 0 {
                let left = luma_cbf_neighbor(&sc.meta, mb_x, mb_y, mb_idx, mb_w, blk, true, true);
                let top = luma_cbf_neighbor(&sc.meta, mb_x, mb_y, mb_idx, mb_w, blk, false, true);
                if cabac.decode_cbf(1, left, top) {
                    let mut block = [0i32; 16];
                    block[0] = dc_val;
                    cabac.decode_residual_4x4_dequant(1, 1, qp_y as usize, &mut block);
                    sc.meta[mb_idx].nnz_y |= 1u16 << blk;
                    add_idct_4x4(&mut block, &mut frame.y, base, ys);
                    continue;
                }
            }
            if dc_val != 0 {
                add_idct_4x4_dc(dc_val, &mut frame.y, base, ys);
            }
        }

        // Chroma intra prediction + residual
        predict_chroma_8x8(
            &mut frame.u,
            uv_base,
            uvs,
            chroma_mode,
            has_above_mb,
            has_left_mb,
            has_al_mb,
        );
        predict_chroma_8x8(
            &mut frame.v,
            uv_base,
            uvs,
            chroma_mode,
            has_above_mb,
            has_left_mb,
            has_al_mb,
        );
        decode_chroma_residual(
            cabac, env, frame, sc, mb_idx, mb_x, mb_y, cbp_chroma, qp_y, true,
        );
    }

    Ok(())
}

// =========================================================================
// P-slice Skip & Inter MB decoders
// =========================================================================

fn decode_p_skip_mb(
    env: &SliceEnv<'_>,
    frame: &mut PaddedFrame,
    sc: &mut PicScratch,
    mb_idx: usize,
    mb_x: usize,
    mb_y: usize,
    prev_qp: i32,
) {
    let mv = predict_p_skip_mv(&sc.mv_l0, &sc.ref_l0, mb_x, mb_y, mb_idx, sc.mb_w);
    let b = mb_idx * 16;
    sc.mv_l0[b..b + 16].fill(mv);
    sc.ref_l0[b..b + 16].fill(0);
    sc.mvd_l0[b..b + 16].fill([0, 0]);
    sc.meta[mb_idx] = MbMeta {
        qp_y: prev_qp as i8,
        flags: FLAG_SKIP | FLAG_UNIFORM_MV,
        nnz_y: 0,
        cbp: 0,
        chroma_pred: 0,
        dc_nz: 0,
        _pad: 0,
    };
    mc_partition(env, frame, sc, mb_x, mb_y, 0, 0, 16, 16, 0, mv, -1, [0, 0]);
}

#[allow(clippy::too_many_arguments)]
fn decode_p_inter_mb(
    cabac: &mut CabacDecoder<'_>,
    env: &SliceEnv<'_>,
    frame: &mut PaddedFrame,
    sc: &mut PicScratch,
    mb_idx: usize,
    mb_x: usize,
    mb_y: usize,
    raw_type: u32,
    prev_qp: &mut i32,
    last_qp_delta_nz: &mut bool,
) -> Result<()> {
    let mb_w = sc.mb_w;
    let b = mb_idx * 16;

    let num_ref = env.hdr.num_ref_idx_l0_active;
    let mut no_sub_lt_8x8 = true;
    let mut uniform_mv = false;

    match raw_type {
        0 => {
            // P_L0_16x16
            uniform_mv = true;
            let r = if num_ref > 1 {
                let (lr, tr) = cabac_neighbor_ref(
                    &sc.ref_l0,
                    &sc.blk_direct,
                    mb_x,
                    mb_y,
                    mb_idx,
                    mb_w,
                    0,
                    0,
                    false,
                );
                cabac.decode_ref_idx(lr, tr)
            } else {
                0
            };
            sc.ref_l0[b..b + 16].fill(r);
            let ax = cabac_amvd(&sc.mvd_l0, mb_x, mb_y, mb_idx, mb_w, 0, 0, 0);
            let ay = cabac_amvd(&sc.mvd_l0, mb_x, mb_y, mb_idx, mb_w, 0, 0, 1);
            let dx = cabac.decode_mvd_comp(40, ax) as i16;
            let dy = cabac.decode_mvd_comp(47, ay) as i16;
            let pred = predict_mv(
                &sc.mv_l0, &sc.ref_l0, mb_x, mb_y, mb_idx, mb_w, 0, 0, 4, 4, r,
            );
            let mv = [pred[0].wrapping_add(dx), pred[1].wrapping_add(dy)];
            sc.mv_l0[b..b + 16].fill(mv);
            sc.mvd_l0[b..b + 16].fill([dx, dy]);
            mc_partition(env, frame, sc, mb_x, mb_y, 0, 0, 16, 16, r, mv, -1, [0, 0]);
        }
        1 | 2 => {
            // P_L0_L0_16x8 (1) or P_L0_L0_8x16 (2)
            let (w4, h4, parts) = if raw_type == 1 {
                (4usize, 2usize, [(0usize, 0usize), (0, 2)])
            } else {
                (2usize, 4usize, [(0usize, 0usize), (2, 0)])
            };
            let mut refs = [0i8; 2];
            for (p, &(x4, y4)) in parts.iter().enumerate() {
                if num_ref > 1 {
                    let (lr, tr) = cabac_neighbor_ref(
                        &sc.ref_l0,
                        &sc.blk_direct,
                        mb_x,
                        mb_y,
                        mb_idx,
                        mb_w,
                        x4,
                        y4,
                        false,
                    );
                    refs[p] = cabac.decode_ref_idx(lr, tr);
                }
                fill_4x4(&mut sc.ref_l0, mb_idx, x4, y4, w4, h4, refs[p]);
            }
            for (p, &(x4, y4)) in parts.iter().enumerate() {
                let ax = cabac_amvd(&sc.mvd_l0, mb_x, mb_y, mb_idx, mb_w, x4, y4, 0);
                let ay = cabac_amvd(&sc.mvd_l0, mb_x, mb_y, mb_idx, mb_w, x4, y4, 1);
                let dx = cabac.decode_mvd_comp(40, ax) as i16;
                let dy = cabac.decode_mvd_comp(47, ay) as i16;
                let pred = predict_mv(
                    &sc.mv_l0, &sc.ref_l0, mb_x, mb_y, mb_idx, mb_w, x4, y4, w4, h4, refs[p],
                );
                let mv = [pred[0].wrapping_add(dx), pred[1].wrapping_add(dy)];
                fill_4x4(&mut sc.mv_l0, mb_idx, x4, y4, w4, h4, mv);
                fill_4x4(&mut sc.mvd_l0, mb_idx, x4, y4, w4, h4, [dx, dy]);
                mc_partition(
                    env,
                    frame,
                    sc,
                    mb_x,
                    mb_y,
                    x4 * 4,
                    y4 * 4,
                    w4 * 4,
                    h4 * 4,
                    refs[p],
                    mv,
                    -1,
                    [0, 0],
                );
            }
        }
        3 | 4 => {
            // P_8x8 (3) or P_8x8ref0 (4)
            let mut sub_types = [0u32; 4];
            for st in &mut sub_types {
                *st = cabac.decode_p_sub_mb_type();
                if *st != 0 {
                    no_sub_lt_8x8 = false;
                }
            }
            let origins = [(0usize, 0usize), (2, 0), (0, 2), (2, 2)];
            let mut refs = [0i8; 4];
            if raw_type == 3 {
                for (s, &(sx, sy)) in origins.iter().enumerate() {
                    if num_ref > 1 {
                        let (lr, tr) = cabac_neighbor_ref(
                            &sc.ref_l0,
                            &sc.blk_direct,
                            mb_x,
                            mb_y,
                            mb_idx,
                            mb_w,
                            sx,
                            sy,
                            false,
                        );
                        refs[s] = cabac.decode_ref_idx(lr, tr);
                    }
                    fill_4x4(&mut sc.ref_l0, mb_idx, sx, sy, 2, 2, refs[s]);
                }
            } else {
                sc.ref_l0[b..b + 16].fill(0);
            }
            for (s, &(sx, sy)) in origins.iter().enumerate() {
                let subs: &[(usize, usize, usize, usize)] = match sub_types[s] {
                    0 => &[(0, 0, 2, 2)],
                    1 => &[(0, 0, 2, 1), (0, 1, 2, 1)],
                    2 => &[(0, 0, 1, 2), (1, 0, 1, 2)],
                    3 => &[(0, 0, 1, 1), (1, 0, 1, 1), (0, 1, 1, 1), (1, 1, 1, 1)],
                    _ => bail!("invalid P sub_mb_type"),
                };
                for &(dx4, dy4, w4, h4) in subs {
                    let (x4, y4) = (sx + dx4, sy + dy4);
                    let ax = cabac_amvd(&sc.mvd_l0, mb_x, mb_y, mb_idx, mb_w, x4, y4, 0);
                    let ay = cabac_amvd(&sc.mvd_l0, mb_x, mb_y, mb_idx, mb_w, x4, y4, 1);
                    let dx = cabac.decode_mvd_comp(40, ax) as i16;
                    let dy = cabac.decode_mvd_comp(47, ay) as i16;
                    let pred = predict_mv(
                        &sc.mv_l0, &sc.ref_l0, mb_x, mb_y, mb_idx, mb_w, x4, y4, w4, h4, refs[s],
                    );
                    let mv = [pred[0].wrapping_add(dx), pred[1].wrapping_add(dy)];
                    fill_4x4(&mut sc.mv_l0, mb_idx, x4, y4, w4, h4, mv);
                    fill_4x4(&mut sc.mvd_l0, mb_idx, x4, y4, w4, h4, [dx, dy]);
                    mc_partition(
                        env,
                        frame,
                        sc,
                        mb_x,
                        mb_y,
                        x4 * 4,
                        y4 * 4,
                        w4 * 4,
                        h4 * 4,
                        refs[s],
                        mv,
                        -1,
                        [0, 0],
                    );
                }
            }
        }
        _ => bail!("invalid P mb_type {raw_type}"),
    }

    // CBP, transform_size_8x8_flag, QP delta, residuals
    let (left_l, top_l, left_c, top_c) = cbp_neighbors(&sc.meta, mb_x, mb_y, mb_idx, mb_w);
    let cbp_luma = cabac.decode_cbp_luma(left_l, top_l);
    let cbp_chroma = cabac.decode_cbp_chroma(left_c, top_c);

    let use_8x8 = if cbp_luma != 0 && env.pps.transform_8x8_mode_flag && no_sub_lt_8x8 {
        let l8 = mb_x > 0 && sc.meta[mb_idx - 1].is_8x8dct();
        let t8 = mb_y > 0 && sc.meta[mb_idx - mb_w].is_8x8dct();
        cabac.decode_transform_8x8_flag(l8, t8)
    } else {
        false
    };

    let qp_y = if cbp_luma != 0 || cbp_chroma != 0 {
        let delta = cabac.decode_mb_qp_delta(*last_qp_delta_nz);
        *last_qp_delta_nz = delta != 0;
        let q = wrap_qp(*prev_qp, delta);
        *prev_qp = q;
        q
    } else {
        *last_qp_delta_nz = false;
        *prev_qp
    };

    sc.meta[mb_idx] = MbMeta {
        qp_y: qp_y as i8,
        flags: if uniform_mv { FLAG_UNIFORM_MV } else { 0 } | if use_8x8 { FLAG_8X8DCT } else { 0 },
        nnz_y: 0,
        cbp: cbp_luma | (cbp_chroma << 4),
        chroma_pred: 0,
        dc_nz: 0,
        _pad: 0,
    };

    decode_inter_luma_residual(
        cabac, frame, sc, mb_idx, mb_x, mb_y, cbp_luma, use_8x8, qp_y,
    );
    decode_chroma_residual(
        cabac, env, frame, sc, mb_idx, mb_x, mb_y, cbp_chroma, qp_y, false,
    );
    Ok(())
}

// =========================================================================
// B-slice Skip & Inter MB decoders
// =========================================================================

/// Derive direct motion for an entire 16x16 MB (B_Skip or B_Direct_16x16) and
/// run MC into `frame`. Returns `true` if all 4 quadrants share identical motion.
fn reconstruct_b_direct_16x16(
    env: &SliceEnv<'_>,
    frame: &mut PaddedFrame,
    sc: &mut PicScratch,
    mb_idx: usize,
    mb_x: usize,
    mb_y: usize,
) -> bool {
    let mb_w = sc.mb_w;
    let b = mb_idx * 16;
    sc.blk_direct[mb_idx] = 0xFFFF;
    sc.mvd_l0[b..b + 16].fill([0, 0]);
    sc.mvd_l1[b..b + 16].fill([0, 0]);

    let direct_8x8 = env.sps.direct_8x8_inference_flag;
    let base_spatial = if env.hdr.direct_spatial_mv_pred_flag {
        let base = spatial_direct_base(
            &sc.mv_l0, &sc.ref_l0, &sc.mv_l1, &sc.ref_l1, mb_x, mb_y, mb_idx, mb_w,
        );
        // Fast path: co-located zero-MV check cannot trigger -> uniform 16x16 direct MC!
        if (base.ref_l0 != 0 && base.ref_l1 != 0) || env.col_motion.is_none_or(|c| c.is_intra) {
            sc.mv_l0[b..b + 16].fill(base.mv_l0);
            sc.mv_l1[b..b + 16].fill(base.mv_l1);
            sc.ref_l0[b..b + 16].fill(base.ref_l0);
            sc.ref_l1[b..b + 16].fill(base.ref_l1);
            mc_partition(
                env,
                frame,
                sc,
                mb_x,
                mb_y,
                0,
                0,
                16,
                16,
                base.ref_l0,
                base.mv_l0,
                base.ref_l1,
                base.mv_l1,
            );
            return true;
        }
        Some(base)
    } else {
        None
    };

    if direct_8x8 {
        let mut qm = [DirectMotion {
            mv_l0: [0, 0],
            mv_l1: [0, 0],
            ref_l0: -1,
            ref_l1: -1,
        }; 4];
        for (q, slot) in qm.iter_mut().enumerate() {
            let dm = if let Some(base) = base_spatial {
                spatial_direct_col_zero(base, env.col_motion, mb_idx, q * 4, true)
            } else {
                temporal_direct_blk(
                    env.col_motion,
                    env.ref_poc_l0,
                    env.ref_lt_l0,
                    env.cur_poc,
                    mb_idx,
                    q * 4,
                    true,
                )
            };
            *slot = dm;
            let qbase = b + q * 4;
            sc.mv_l0[qbase..qbase + 4].fill(dm.mv_l0);
            sc.mv_l1[qbase..qbase + 4].fill(dm.mv_l1);
            sc.ref_l0[qbase..qbase + 4].fill(dm.ref_l0);
            sc.ref_l1[qbase..qbase + 4].fill(dm.ref_l1);
        }
        // Fast path: if all 4 quadrants have identical motion (very common in B_Skip!),
        // run a single 16x16 MC instead of four 8x8 MCs!
        let all_same = qm[1..].iter().all(|m| {
            m.ref_l0 == qm[0].ref_l0
                && m.ref_l1 == qm[0].ref_l1
                && m.mv_l0 == qm[0].mv_l0
                && m.mv_l1 == qm[0].mv_l1
        });
        if all_same {
            mc_partition(
                env,
                frame,
                sc,
                mb_x,
                mb_y,
                0,
                0,
                16,
                16,
                qm[0].ref_l0,
                qm[0].mv_l0,
                qm[0].ref_l1,
                qm[0].mv_l1,
            );
            return true;
        }
        let origins = [(0usize, 0usize), (8, 0), (0, 8), (8, 8)];
        for (q, &(px, py)) in origins.iter().enumerate() {
            mc_partition(
                env,
                frame,
                sc,
                mb_x,
                mb_y,
                px,
                py,
                8,
                8,
                qm[q].ref_l0,
                qm[q].mv_l0,
                qm[q].ref_l1,
                qm[q].mv_l1,
            );
        }
        false
    } else {
        for (blk, &(px, py)) in BLK4_XY.iter().enumerate() {
            let dm = if let Some(base) = base_spatial {
                spatial_direct_col_zero(base, env.col_motion, mb_idx, blk, false)
            } else {
                temporal_direct_blk(
                    env.col_motion,
                    env.ref_poc_l0,
                    env.ref_lt_l0,
                    env.cur_poc,
                    mb_idx,
                    blk,
                    false,
                )
            };
            sc.mv_l0[b + blk] = dm.mv_l0;
            sc.mv_l1[b + blk] = dm.mv_l1;
            sc.ref_l0[b + blk] = dm.ref_l0;
            sc.ref_l1[b + blk] = dm.ref_l1;
            mc_partition(
                env, frame, sc, mb_x, mb_y, px, py, 4, 4, dm.ref_l0, dm.mv_l0, dm.ref_l1, dm.mv_l1,
            );
        }
        false
    }
}

fn decode_b_skip_mb(
    env: &SliceEnv<'_>,
    frame: &mut PaddedFrame,
    sc: &mut PicScratch,
    mb_idx: usize,
    mb_x: usize,
    mb_y: usize,
    prev_qp: i32,
) {
    let uniform = reconstruct_b_direct_16x16(env, frame, sc, mb_idx, mb_x, mb_y);
    sc.meta[mb_idx] = MbMeta {
        qp_y: prev_qp as i8,
        flags: FLAG_SKIP | FLAG_DIRECT | if uniform { FLAG_UNIFORM_MV } else { 0 },
        nnz_y: 0,
        cbp: 0,
        chroma_pred: 0,
        dc_nz: 0,
        _pad: 0,
    };
}

#[allow(clippy::too_many_arguments)]
fn decode_b_inter_mb(
    cabac: &mut CabacDecoder<'_>,
    env: &SliceEnv<'_>,
    frame: &mut PaddedFrame,
    sc: &mut PicScratch,
    mb_idx: usize,
    mb_x: usize,
    mb_y: usize,
    raw_type: u32,
    prev_qp: &mut i32,
    last_qp_delta_nz: &mut bool,
) -> Result<()> {
    let mb_w = sc.mb_w;
    let b = mb_idx * 16;
    let num_ref_l0 = env.hdr.num_ref_idx_l0_active;
    let num_ref_l1 = env.hdr.num_ref_idx_l1_active;

    let mut is_direct_mb = false;
    let mut uniform_mv = false;
    let mut no_sub_lt_8x8 = true;

    match raw_type {
        0 => {
            // B_Direct_16x16
            is_direct_mb = true;
            no_sub_lt_8x8 = env.sps.direct_8x8_inference_flag;
            uniform_mv = reconstruct_b_direct_16x16(env, frame, sc, mb_idx, mb_x, mb_y);
        }
        1..=3 => {
            // B_L0_16x16 (1), B_L1_16x16 (2), B_Bi_16x16 (3)
            uniform_mv = true;
            let use_l0 = raw_type == 1 || raw_type == 3;
            let use_l1 = raw_type == 2 || raw_type == 3;
            let mut r0 = -1i8;
            let mut r1 = -1i8;
            let mut mv0 = [0i16; 2];
            let mut mv1 = [0i16; 2];

            if use_l0 {
                r0 = if num_ref_l0 > 1 {
                    let (lr, tr) = cabac_neighbor_ref(
                        &sc.ref_l0,
                        &sc.blk_direct,
                        mb_x,
                        mb_y,
                        mb_idx,
                        mb_w,
                        0,
                        0,
                        true,
                    );
                    cabac.decode_ref_idx(lr, tr)
                } else {
                    0
                };
            }
            sc.ref_l0[b..b + 16].fill(r0);
            if use_l1 {
                r1 = if num_ref_l1 > 1 {
                    let (lr, tr) = cabac_neighbor_ref(
                        &sc.ref_l1,
                        &sc.blk_direct,
                        mb_x,
                        mb_y,
                        mb_idx,
                        mb_w,
                        0,
                        0,
                        true,
                    );
                    cabac.decode_ref_idx(lr, tr)
                } else {
                    0
                };
            }
            sc.ref_l1[b..b + 16].fill(r1);

            if use_l0 {
                let ax = cabac_amvd(&sc.mvd_l0, mb_x, mb_y, mb_idx, mb_w, 0, 0, 0);
                let ay = cabac_amvd(&sc.mvd_l0, mb_x, mb_y, mb_idx, mb_w, 0, 0, 1);
                let dx = cabac.decode_mvd_comp(40, ax) as i16;
                let dy = cabac.decode_mvd_comp(47, ay) as i16;
                let pred = predict_mv(
                    &sc.mv_l0, &sc.ref_l0, mb_x, mb_y, mb_idx, mb_w, 0, 0, 4, 4, r0,
                );
                mv0 = [pred[0].wrapping_add(dx), pred[1].wrapping_add(dy)];
                sc.mvd_l0[b..b + 16].fill([dx, dy]);
            } else {
                sc.mvd_l0[b..b + 16].fill([0, 0]);
            }
            sc.mv_l0[b..b + 16].fill(mv0);

            if use_l1 {
                let ax = cabac_amvd(&sc.mvd_l1, mb_x, mb_y, mb_idx, mb_w, 0, 0, 0);
                let ay = cabac_amvd(&sc.mvd_l1, mb_x, mb_y, mb_idx, mb_w, 0, 0, 1);
                let dx = cabac.decode_mvd_comp(40, ax) as i16;
                let dy = cabac.decode_mvd_comp(47, ay) as i16;
                let pred = predict_mv(
                    &sc.mv_l1, &sc.ref_l1, mb_x, mb_y, mb_idx, mb_w, 0, 0, 4, 4, r1,
                );
                mv1 = [pred[0].wrapping_add(dx), pred[1].wrapping_add(dy)];
                sc.mvd_l1[b..b + 16].fill([dx, dy]);
            } else {
                sc.mvd_l1[b..b + 16].fill([0, 0]);
            }
            sc.mv_l1[b..b + 16].fill(mv1);

            mc_partition(env, frame, sc, mb_x, mb_y, 0, 0, 16, 16, r0, mv0, r1, mv1);
        }
        4..=21 => {
            // 16x8 or 8x16 B-partitions
            let (pw, ph, modes) = B_PART_TABLE[(raw_type - 4) as usize];
            let (w4, h4) = (pw >> 2, ph >> 2);
            let parts = if pw == 16 {
                [(0usize, 0usize), (0, 2)]
            } else {
                [(0usize, 0usize), (2, 0)]
            };
            let mut r0 = [-1i8; 2];
            let mut r1 = [-1i8; 2];
            let mut mv0 = [[0i16; 2]; 2];
            let mut mv1 = [[0i16; 2]; 2];

            // All L0 ref_idx first, then all L1 ref_idx (spec §7.3.5.1).
            for (p, &(x4, y4)) in parts.iter().enumerate() {
                if modes[p].0 {
                    r0[p] = if num_ref_l0 > 1 {
                        let (lr, tr) = cabac_neighbor_ref(
                            &sc.ref_l0,
                            &sc.blk_direct,
                            mb_x,
                            mb_y,
                            mb_idx,
                            mb_w,
                            x4,
                            y4,
                            true,
                        );
                        cabac.decode_ref_idx(lr, tr)
                    } else {
                        0
                    };
                }
                fill_4x4(&mut sc.ref_l0, mb_idx, x4, y4, w4, h4, r0[p]);
            }
            for (p, &(x4, y4)) in parts.iter().enumerate() {
                if modes[p].1 {
                    r1[p] = if num_ref_l1 > 1 {
                        let (lr, tr) = cabac_neighbor_ref(
                            &sc.ref_l1,
                            &sc.blk_direct,
                            mb_x,
                            mb_y,
                            mb_idx,
                            mb_w,
                            x4,
                            y4,
                            true,
                        );
                        cabac.decode_ref_idx(lr, tr)
                    } else {
                        0
                    };
                }
                fill_4x4(&mut sc.ref_l1, mb_idx, x4, y4, w4, h4, r1[p]);
            }

            // All L0 MVDs, then all L1 MVDs.
            for (p, &(x4, y4)) in parts.iter().enumerate() {
                if modes[p].0 {
                    let ax = cabac_amvd(&sc.mvd_l0, mb_x, mb_y, mb_idx, mb_w, x4, y4, 0);
                    let ay = cabac_amvd(&sc.mvd_l0, mb_x, mb_y, mb_idx, mb_w, x4, y4, 1);
                    let dx = cabac.decode_mvd_comp(40, ax) as i16;
                    let dy = cabac.decode_mvd_comp(47, ay) as i16;
                    let pred = predict_mv(
                        &sc.mv_l0, &sc.ref_l0, mb_x, mb_y, mb_idx, mb_w, x4, y4, w4, h4, r0[p],
                    );
                    mv0[p] = [pred[0].wrapping_add(dx), pred[1].wrapping_add(dy)];
                    fill_4x4(&mut sc.mv_l0, mb_idx, x4, y4, w4, h4, mv0[p]);
                    fill_4x4(&mut sc.mvd_l0, mb_idx, x4, y4, w4, h4, [dx, dy]);
                } else {
                    fill_4x4(&mut sc.mv_l0, mb_idx, x4, y4, w4, h4, [0, 0]);
                    fill_4x4(&mut sc.mvd_l0, mb_idx, x4, y4, w4, h4, [0, 0]);
                }
            }
            for (p, &(x4, y4)) in parts.iter().enumerate() {
                if modes[p].1 {
                    let ax = cabac_amvd(&sc.mvd_l1, mb_x, mb_y, mb_idx, mb_w, x4, y4, 0);
                    let ay = cabac_amvd(&sc.mvd_l1, mb_x, mb_y, mb_idx, mb_w, x4, y4, 1);
                    let dx = cabac.decode_mvd_comp(40, ax) as i16;
                    let dy = cabac.decode_mvd_comp(47, ay) as i16;
                    let pred = predict_mv(
                        &sc.mv_l1, &sc.ref_l1, mb_x, mb_y, mb_idx, mb_w, x4, y4, w4, h4, r1[p],
                    );
                    mv1[p] = [pred[0].wrapping_add(dx), pred[1].wrapping_add(dy)];
                    fill_4x4(&mut sc.mv_l1, mb_idx, x4, y4, w4, h4, mv1[p]);
                    fill_4x4(&mut sc.mvd_l1, mb_idx, x4, y4, w4, h4, [dx, dy]);
                } else {
                    fill_4x4(&mut sc.mv_l1, mb_idx, x4, y4, w4, h4, [0, 0]);
                    fill_4x4(&mut sc.mvd_l1, mb_idx, x4, y4, w4, h4, [0, 0]);
                }
            }

            for (p, &(x4, y4)) in parts.iter().enumerate() {
                mc_partition(
                    env,
                    frame,
                    sc,
                    mb_x,
                    mb_y,
                    x4 * 4,
                    y4 * 4,
                    pw,
                    ph,
                    r0[p],
                    mv0[p],
                    r1[p],
                    mv1[p],
                );
            }
        }
        22 => {
            // B_8x8
            let mut sub_types = [0u32; 4];
            let mut any_direct = false;
            for st in &mut sub_types {
                *st = cabac.decode_b_sub_mb_type();
                if *st == 0 {
                    any_direct = true;
                    if !env.sps.direct_8x8_inference_flag {
                        no_sub_lt_8x8 = false;
                    }
                } else if *st > 3 {
                    no_sub_lt_8x8 = false;
                }
            }
            // Compute spatial direct base BEFORE modifying current MB's motion arrays!
            let base_spatial = if any_direct && env.hdr.direct_spatial_mv_pred_flag {
                Some(spatial_direct_base(
                    &sc.mv_l0, &sc.ref_l0, &sc.mv_l1, &sc.ref_l1, mb_x, mb_y, mb_idx, mb_w,
                ))
            } else {
                None
            };

            let origins = [(0usize, 0usize), (2, 0), (0, 2), (2, 2)];
            let mut r0 = [-1i8; 4];
            let mut r1 = [-1i8; 4];

            // Mark direct blocks + parse L0 refs, then L1 refs.
            for (s, &(sx, sy)) in origins.iter().enumerate() {
                let (_, _, use_l0, _) = B_SUB_TABLE[sub_types[s] as usize];
                if sub_types[s] == 0 {
                    sc.blk_direct[mb_idx] |= 0x000Fu16 << (s * 4);
                    if let Some(base) = base_spatial {
                        let dm = spatial_direct_col_zero(
                            base,
                            env.col_motion,
                            mb_idx,
                            s * 4,
                            env.sps.direct_8x8_inference_flag,
                        );
                        r0[s] = dm.ref_l0;
                    }
                } else if use_l0 {
                    r0[s] = if num_ref_l0 > 1 {
                        let (lr, tr) = cabac_neighbor_ref(
                            &sc.ref_l0,
                            &sc.blk_direct,
                            mb_x,
                            mb_y,
                            mb_idx,
                            mb_w,
                            sx,
                            sy,
                            true,
                        );
                        cabac.decode_ref_idx(lr, tr)
                    } else {
                        0
                    };
                }
                fill_4x4(&mut sc.ref_l0, mb_idx, sx, sy, 2, 2, r0[s]);
            }
            for (s, &(sx, sy)) in origins.iter().enumerate() {
                let (_, _, _, use_l1) = B_SUB_TABLE[sub_types[s] as usize];
                if sub_types[s] == 0 {
                    if let Some(base) = base_spatial {
                        let dm = spatial_direct_col_zero(
                            base,
                            env.col_motion,
                            mb_idx,
                            s * 4,
                            env.sps.direct_8x8_inference_flag,
                        );
                        r1[s] = dm.ref_l1;
                    }
                } else if use_l1 {
                    r1[s] = if num_ref_l1 > 1 {
                        let (lr, tr) = cabac_neighbor_ref(
                            &sc.ref_l1,
                            &sc.blk_direct,
                            mb_x,
                            mb_y,
                            mb_idx,
                            mb_w,
                            sx,
                            sy,
                            true,
                        );
                        cabac.decode_ref_idx(lr, tr)
                    } else {
                        0
                    };
                }
                fill_4x4(&mut sc.ref_l1, mb_idx, sx, sy, 2, 2, r1[s]);
            }

            // Populate direct sub-MB MVs and parse L0 MVDs for all 4 sub-MBs.
            for (s, &(sx, sy)) in origins.iter().enumerate() {
                let st = sub_types[s] as usize;
                let (sw, sh, use_l0, _) = B_SUB_TABLE[st];
                if st == 0 {
                    if env.sps.direct_8x8_inference_flag {
                        let dm = if let Some(base) = base_spatial {
                            spatial_direct_col_zero(base, env.col_motion, mb_idx, s * 4, true)
                        } else {
                            temporal_direct_blk(
                                env.col_motion,
                                env.ref_poc_l0,
                                env.ref_lt_l0,
                                env.cur_poc,
                                mb_idx,
                                s * 4,
                                true,
                            )
                        };
                        let qb = b + s * 4;
                        sc.mv_l0[qb..qb + 4].fill(dm.mv_l0);
                        sc.mv_l1[qb..qb + 4].fill(dm.mv_l1);
                        sc.ref_l0[qb..qb + 4].fill(dm.ref_l0);
                        sc.ref_l1[qb..qb + 4].fill(dm.ref_l1);
                    } else {
                        for sub in 0..4 {
                            let blk = s * 4 + sub;
                            let dm = if let Some(base) = base_spatial {
                                spatial_direct_col_zero(base, env.col_motion, mb_idx, blk, false)
                            } else {
                                temporal_direct_blk(
                                    env.col_motion,
                                    env.ref_poc_l0,
                                    env.ref_lt_l0,
                                    env.cur_poc,
                                    mb_idx,
                                    blk,
                                    false,
                                )
                            };
                            sc.mv_l0[b + blk] = dm.mv_l0;
                            sc.mv_l1[b + blk] = dm.mv_l1;
                            sc.ref_l0[b + blk] = dm.ref_l0;
                            sc.ref_l1[b + blk] = dm.ref_l1;
                        }
                    }
                    fill_4x4(&mut sc.mvd_l0, mb_idx, sx, sy, 2, 2, [0, 0]);
                    fill_4x4(&mut sc.mvd_l1, mb_idx, sx, sy, 2, 2, [0, 0]);
                    continue;
                }
                if !use_l0 {
                    fill_4x4(&mut sc.mv_l0, mb_idx, sx, sy, 2, 2, [0, 0]);
                    fill_4x4(&mut sc.mvd_l0, mb_idx, sx, sy, 2, 2, [0, 0]);
                    continue;
                }
                let subs = sub_layout(sw, sh);
                for &(dx4, dy4, w4, h4) in subs {
                    let (x4, y4) = (sx + dx4, sy + dy4);
                    let ax = cabac_amvd(&sc.mvd_l0, mb_x, mb_y, mb_idx, mb_w, x4, y4, 0);
                    let ay = cabac_amvd(&sc.mvd_l0, mb_x, mb_y, mb_idx, mb_w, x4, y4, 1);
                    let dx = cabac.decode_mvd_comp(40, ax) as i16;
                    let dy = cabac.decode_mvd_comp(47, ay) as i16;
                    let pred = predict_mv(
                        &sc.mv_l0, &sc.ref_l0, mb_x, mb_y, mb_idx, mb_w, x4, y4, w4, h4, r0[s],
                    );
                    let mv = [pred[0].wrapping_add(dx), pred[1].wrapping_add(dy)];
                    fill_4x4(&mut sc.mv_l0, mb_idx, x4, y4, w4, h4, mv);
                    fill_4x4(&mut sc.mvd_l0, mb_idx, x4, y4, w4, h4, [dx, dy]);
                }
            }

            // Parse L1 MVDs for all 4 sub-MBs.
            for (s, &(sx, sy)) in origins.iter().enumerate() {
                let st = sub_types[s] as usize;
                if st == 0 {
                    continue;
                }
                let (sw, sh, _, use_l1) = B_SUB_TABLE[st];
                if !use_l1 {
                    fill_4x4(&mut sc.mv_l1, mb_idx, sx, sy, 2, 2, [0, 0]);
                    fill_4x4(&mut sc.mvd_l1, mb_idx, sx, sy, 2, 2, [0, 0]);
                    continue;
                }
                let subs = sub_layout(sw, sh);
                for &(dx4, dy4, w4, h4) in subs {
                    let (x4, y4) = (sx + dx4, sy + dy4);
                    let ax = cabac_amvd(&sc.mvd_l1, mb_x, mb_y, mb_idx, mb_w, x4, y4, 0);
                    let ay = cabac_amvd(&sc.mvd_l1, mb_x, mb_y, mb_idx, mb_w, x4, y4, 1);
                    let dx = cabac.decode_mvd_comp(40, ax) as i16;
                    let dy = cabac.decode_mvd_comp(47, ay) as i16;
                    let pred = predict_mv(
                        &sc.mv_l1, &sc.ref_l1, mb_x, mb_y, mb_idx, mb_w, x4, y4, w4, h4, r1[s],
                    );
                    let mv = [pred[0].wrapping_add(dx), pred[1].wrapping_add(dy)];
                    fill_4x4(&mut sc.mv_l1, mb_idx, x4, y4, w4, h4, mv);
                    fill_4x4(&mut sc.mvd_l1, mb_idx, x4, y4, w4, h4, [dx, dy]);
                }
            }

            // Run MC for all 4 sub-MBs.
            for (s, &(sx, sy)) in origins.iter().enumerate() {
                let st = sub_types[s] as usize;
                if st == 0 && !env.sps.direct_8x8_inference_flag {
                    for sub in 0..4 {
                        let blk = s * 4 + sub;
                        let (px, py) = BLK4_XY[blk];
                        let (rf0, m0, rf1, m1) = (
                            sc.ref_l0[b + blk],
                            sc.mv_l0[b + blk],
                            sc.ref_l1[b + blk],
                            sc.mv_l1[b + blk],
                        );
                        mc_partition(env, frame, sc, mb_x, mb_y, px, py, 4, 4, rf0, m0, rf1, m1);
                    }
                    continue;
                }
                let (sw, sh, _, _) = B_SUB_TABLE[st];
                for &(dx4, dy4, w4, h4) in sub_layout(sw, sh) {
                    let (x4, y4) = (sx + dx4, sy + dy4);
                    let blk = RC_TO_BLK4[y4][x4];
                    let (rf0, m0, rf1, m1) = (
                        sc.ref_l0[b + blk],
                        sc.mv_l0[b + blk],
                        sc.ref_l1[b + blk],
                        sc.mv_l1[b + blk],
                    );
                    mc_partition(
                        env,
                        frame,
                        sc,
                        mb_x,
                        mb_y,
                        x4 * 4,
                        y4 * 4,
                        w4 * 4,
                        h4 * 4,
                        rf0,
                        m0,
                        rf1,
                        m1,
                    );
                }
            }
        }
        _ => bail!("invalid B mb_type {raw_type}"),
    }

    // CBP, transform_size_8x8_flag, QP delta, residuals
    let (left_l, top_l, left_c, top_c) = cbp_neighbors(&sc.meta, mb_x, mb_y, mb_idx, mb_w);
    let cbp_luma = cabac.decode_cbp_luma(left_l, top_l);
    let cbp_chroma = cabac.decode_cbp_chroma(left_c, top_c);

    let use_8x8 = if cbp_luma != 0 && env.pps.transform_8x8_mode_flag && no_sub_lt_8x8 {
        let l8 = mb_x > 0 && sc.meta[mb_idx - 1].is_8x8dct();
        let t8 = mb_y > 0 && sc.meta[mb_idx - mb_w].is_8x8dct();
        cabac.decode_transform_8x8_flag(l8, t8)
    } else {
        false
    };

    let qp_y = if cbp_luma != 0 || cbp_chroma != 0 {
        let delta = cabac.decode_mb_qp_delta(*last_qp_delta_nz);
        *last_qp_delta_nz = delta != 0;
        let q = wrap_qp(*prev_qp, delta);
        *prev_qp = q;
        q
    } else {
        *last_qp_delta_nz = false;
        *prev_qp
    };

    sc.meta[mb_idx] = MbMeta {
        qp_y: qp_y as i8,
        flags: if is_direct_mb { FLAG_DIRECT } else { 0 }
            | if uniform_mv { FLAG_UNIFORM_MV } else { 0 }
            | if use_8x8 { FLAG_8X8DCT } else { 0 },
        nnz_y: 0,
        cbp: cbp_luma | (cbp_chroma << 4),
        chroma_pred: 0,
        dc_nz: 0,
        _pad: 0,
    };

    decode_inter_luma_residual(
        cabac, frame, sc, mb_idx, mb_x, mb_y, cbp_luma, use_8x8, qp_y,
    );
    decode_chroma_residual(
        cabac, env, frame, sc, mb_idx, mb_x, mb_y, cbp_chroma, qp_y, false,
    );
    Ok(())
}

#[inline(always)]
fn sub_layout(sw: usize, sh: usize) -> &'static [(usize, usize, usize, usize)] {
    match (sw, sh) {
        (8, 8) => &[(0, 0, 2, 2)],
        (8, 4) => &[(0, 0, 2, 1), (0, 1, 2, 1)],
        (4, 8) => &[(0, 0, 1, 2), (1, 0, 1, 2)],
        (4, 4) => &[(0, 0, 1, 1), (1, 0, 1, 1), (0, 1, 1, 1), (1, 1, 1, 1)],
        _ => unreachable!(),
    }
}
