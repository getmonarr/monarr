//! Compact progressive single-slice H.264 deblocking driver.
//!
//! Uses an 8-byte `MbMeta` per macroblock (65 KiB for 1080p) and reads motion
//! vectors / reference indices directly from the picture's flat 4x4 motion
//! arrays with zero `MbInfo` copying, skipping empty uniform-motion edges in
//! O(1).

use crate::video::core::deblock::{
    filter_chroma_h2, filter_chroma_uv_h8_normal, filter_chroma_uv_v8_normal, filter_chroma_v2,
    filter_luma_h16_normal, filter_luma_h4, filter_luma_v16_normal, filter_luma_v4, ALPHA_TABLE,
    BETA_TABLE, TC0_TABLE,
};
use crate::video::core::dpb::PaddedFrame;

use super::transform::{chroma_qp, RC_TO_BLK4};

pub(crate) const FLAG_INTRA: u8 = 1 << 0;
pub(crate) const FLAG_IPCM: u8 = 1 << 1;
pub(crate) const FLAG_8X8DCT: u8 = 1 << 2;
pub(crate) const FLAG_UNIFORM_MV: u8 = 1 << 3;
pub(crate) const FLAG_SKIP: u8 = 1 << 4;
pub(crate) const FLAG_DIRECT: u8 = 1 << 5;
pub(crate) const FLAG_I16X16: u8 = 1 << 6;

/// Compact 8-byte per-macroblock metadata shared by neighbor queries and deblocking.
#[derive(Clone, Copy, Default)]
pub(crate) struct MbMeta {
    pub qp_y: i8,
    pub flags: u8,
    /// Bitmask of the 16 4x4 luma blocks (indexed by H.264 block index 0..16) with non-zero coeffs.
    pub nnz_y: u16,
    /// Low 4 bits = luma CBP, bits 4..6 = chroma CBP (0..2).
    pub cbp: u8,
    pub chroma_pred: u8,
    /// Bit 0 = Luma DC (I_16x16), bit 1 = Cb DC, bit 2 = Cr DC.
    pub dc_nz: u8,
    pub _pad: u8,
}

impl MbMeta {
    #[inline(always)]
    pub(crate) fn is_intra(self) -> bool {
        self.flags & (FLAG_INTRA | FLAG_IPCM) != 0
    }

    #[inline(always)]
    pub(crate) fn is_8x8dct(self) -> bool {
        self.flags & FLAG_8X8DCT != 0
    }

    #[inline(always)]
    pub(crate) fn is_uniform_mv(self) -> bool {
        self.flags & FLAG_UNIFORM_MV != 0
    }

    #[inline(always)]
    pub(crate) fn blk_nz(self, blk: usize) -> bool {
        (self.nnz_y >> blk) & 1 != 0
    }
}

#[inline(always)]
fn mv_diff_ge4(a: [i16; 2], b: [i16; 2]) -> bool {
    (a[0].wrapping_sub(b[0]) as u16).wrapping_add(3) > 6
        || (a[1].wrapping_sub(b[1]) as u16).wrapping_add(3) > 6
}

/// Check H.264 §8.7.2.1 motion-difference condition (`bS = 1`) between two 4x4 blocks.
#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn check_mv_diff(
    pos_p: usize,
    pos_q: usize,
    mv_l0: &[[i16; 2]],
    mv_l1: &[[i16; 2]],
    ref_l0: &[i8],
    ref_l1: &[i8],
    ref_poc_l0: &[i32],
    ref_poc_l1: &[i32],
    is_b: bool,
) -> bool {
    let rp0 = ref_l0[pos_p];
    let rq0 = ref_l0[pos_q];
    if !is_b {
        if rp0 != rq0 {
            return true;
        }
        if rp0 < 0 {
            return false;
        }
        return mv_diff_ge4(mv_l0[pos_p], mv_l0[pos_q]);
    }

    let rp1 = ref_l1[pos_p];
    let rq1 = ref_l1[pos_q];
    // Fast path: identical ref indices on both lists and MVs within 3 quarter-pels -> never bS=1.
    if rp0 == rq0
        && rp1 == rq1
        && (rp0 < 0 || !mv_diff_ge4(mv_l0[pos_p], mv_l0[pos_q]))
        && (rp1 < 0 || !mv_diff_ge4(mv_l1[pos_p], mv_l1[pos_q]))
    {
        return false;
    }

    let poc_of = |list: &[i32], idx: i8| -> i32 {
        if idx < 0 {
            i32::MIN
        } else {
            list.get(idx as usize).copied().unwrap_or(i32::MIN + 1)
        }
    };
    let pp0 = poc_of(ref_poc_l0, rp0);
    let pp1 = poc_of(ref_poc_l1, rp1);
    let pq0 = poc_of(ref_poc_l0, rq0);
    let pq1 = poc_of(ref_poc_l1, rq1);

    // Direct match: (P.L0 == Q.L0 && P.L1 == Q.L1)
    let direct_ref_eq = pp0 == pq0 && pp1 == pq1;
    // Cross match: (P.L0 == Q.L1 && P.L1 == Q.L0)
    let cross_ref_eq = pp0 == pq1 && pp1 == pq0;

    if !direct_ref_eq && !cross_ref_eq {
        return true;
    }

    if direct_ref_eq && cross_ref_eq {
        // Both lists refer to the same picture: bS = 1 only if BOTH matchings fail the MV diff check.
        let direct_diff = (rp0 >= 0 && mv_diff_ge4(mv_l0[pos_p], mv_l0[pos_q]))
            || (rp1 >= 0 && mv_diff_ge4(mv_l1[pos_p], mv_l1[pos_q]));
        if !direct_diff {
            return false;
        }
        return (rp0 >= 0 && mv_diff_ge4(mv_l0[pos_p], mv_l1[pos_q]))
            || (rp1 >= 0 && mv_diff_ge4(mv_l1[pos_p], mv_l0[pos_q]));
    }

    if direct_ref_eq {
        (rp0 >= 0 && mv_diff_ge4(mv_l0[pos_p], mv_l0[pos_q]))
            || (rp1 >= 0 && mv_diff_ge4(mv_l1[pos_p], mv_l1[pos_q]))
    } else {
        (rp0 >= 0 && mv_diff_ge4(mv_l0[pos_p], mv_l1[pos_q]))
            || (rp1 >= 0 && mv_diff_ge4(mv_l1[pos_p], mv_l0[pos_q]))
    }
}

/// Apply progressive single-slice H.264 in-loop deblocking directly onto `frame`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn deblock_frame(
    frame: &mut PaddedFrame,
    meta: &[MbMeta],
    mb_w: usize,
    mb_h: usize,
    mv_l0: &[[i16; 2]],
    mv_l1: &[[i16; 2]],
    ref_l0: &[i8],
    ref_l1: &[i8],
    ref_poc_l0: &[i32],
    ref_poc_l1: &[i32],
    is_b: bool,
    disable_idc: u32,
    alpha_off_div2: i32,
    beta_off_div2: i32,
    chroma_qp_off: i32,
    second_chroma_qp_off: i32,
) {
    if disable_idc == 1 {
        return;
    }
    let off_a = alpha_off_div2 * 2;
    let off_b = beta_off_div2 * 2;
    let ys = frame.y_stride;
    let uvs = frame.uv_stride;
    let y0 = frame.y_origin;
    let uv0 = frame.uv_origin;

    for mb_y in 0..mb_h {
        let row_base = mb_y * mb_w;
        for mb_x in 0..mb_w {
            let mb_idx = row_base + mb_x;
            let mq = meta[mb_idx];
            let q_intra = mq.is_intra();
            let q_8x8 = mq.is_8x8dct();
            let q_unif = mq.is_uniform_mv();
            let q_base = mb_idx * 16;

            let mx = mb_x * 16;
            let my = mb_y * 16;
            let cx = mb_x * 8;
            let cy = mb_y * 8;

            // ---- Vertical edges (0 = left MB edge, 1..3 = internal) ----
            for edge in 0..4usize {
                if edge == 0 && mb_x == 0 {
                    continue;
                }
                if edge != 0 && (edge & 1) != 0 && q_8x8 {
                    continue;
                }
                let is_mb_edge = edge == 0;
                let (p_mb_idx, mp) = if is_mb_edge {
                    (mb_idx - 1, meta[mb_idx - 1])
                } else {
                    (mb_idx, mq)
                };

                // Whole-edge fast skip: both inter, zero residual, uniform motion with no MV diff.
                let bs: [u8; 4] = if q_intra || mp.is_intra() {
                    [if is_mb_edge { 4 } else { 3 }; 4]
                } else if !is_mb_edge && q_unif {
                    if mq.nnz_y == 0 {
                        continue;
                    }
                    let mut arr = [0u8; 4];
                    for seg in 0..4 {
                        let bp = RC_TO_BLK4[seg][edge - 1];
                        let bq = RC_TO_BLK4[seg][edge];
                        if mq.blk_nz(bp) || mq.blk_nz(bq) {
                            arr[seg] = 2;
                        }
                    }
                    if arr == [0; 4] {
                        continue;
                    }
                    arr
                } else if is_mb_edge
                    && mp.is_uniform_mv()
                    && q_unif
                    && mp.nnz_y == 0
                    && mq.nnz_y == 0
                {
                    if check_mv_diff(
                        p_mb_idx * 16,
                        q_base,
                        mv_l0,
                        mv_l1,
                        ref_l0,
                        ref_l1,
                        ref_poc_l0,
                        ref_poc_l1,
                        is_b,
                    ) {
                        [1; 4]
                    } else {
                        continue;
                    }
                } else {
                    let p_base = p_mb_idx * 16;
                    let col_p = if is_mb_edge { 3 } else { edge - 1 };
                    let mut arr = [0u8; 4];
                    for seg in 0..4 {
                        let bp = RC_TO_BLK4[seg][col_p];
                        let bq = RC_TO_BLK4[seg][edge];
                        arr[seg] = if mp.blk_nz(bp) || mq.blk_nz(bq) {
                            2
                        } else if check_mv_diff(
                            p_base + bp,
                            q_base + bq,
                            mv_l0,
                            mv_l1,
                            ref_l0,
                            ref_l1,
                            ref_poc_l0,
                            ref_poc_l1,
                            is_b,
                        ) {
                            1
                        } else {
                            0
                        };
                    }
                    if arr == [0; 4] {
                        continue;
                    }
                    arr
                };

                let qp_p = i32::from(mp.qp_y);
                let qp_q = i32::from(mq.qp_y);
                let qp_avg = (qp_p + qp_q + 1) >> 1;
                let idx_a = (qp_avg + off_a).clamp(0, 51) as usize;
                let idx_b = (qp_avg + off_b).clamp(0, 51) as usize;
                let alpha = ALPHA_TABLE[idx_a];
                let beta = BETA_TABLE[idx_b];
                let is_strong = bs[0] == 4;
                if alpha != 0 && beta != 0 {
                    let ex = mx + edge * 4;
                    if is_strong {
                        for seg in 0..4 {
                            let base = y0 + (my + seg * 4) * ys + ex;
                            filter_luma_v4(&mut frame.y, ys, base, 4, alpha, beta, 0);
                        }
                    } else {
                        let base = y0 + my * ys + ex;
                        filter_luma_v16_normal(&mut frame.y, ys, base, bs, idx_a, alpha, beta);
                    }
                }

                // Chroma vertical edge at edge 0 and edge 2 (4:2:0).
                if (edge & 1) == 0 {
                    let cex = cx + edge * 2;
                    let cqp_u = if qp_p == qp_q {
                        chroma_qp(qp_p, chroma_qp_off)
                    } else {
                        (chroma_qp(qp_p, chroma_qp_off) + chroma_qp(qp_q, chroma_qp_off) + 1) >> 1
                    };
                    let cqp_v = if second_chroma_qp_off == chroma_qp_off {
                        cqp_u
                    } else if qp_p == qp_q {
                        chroma_qp(qp_p, second_chroma_qp_off)
                    } else {
                        (chroma_qp(qp_p, second_chroma_qp_off)
                            + chroma_qp(qp_q, second_chroma_qp_off)
                            + 1)
                            >> 1
                    };
                    if !is_strong && cqp_u == cqp_v {
                        let ca_idx = (cqp_u + off_a).clamp(0, 51) as usize;
                        let cb_idx = (cqp_u + off_b).clamp(0, 51) as usize;
                        let ca = ALPHA_TABLE[ca_idx];
                        let cb = BETA_TABLE[cb_idx];
                        if ca != 0 && cb != 0 {
                            let base = uv0 + cy * uvs + cex;
                            filter_chroma_uv_v8_normal(
                                &mut frame.u,
                                &mut frame.v,
                                uvs,
                                base,
                                bs,
                                ca_idx,
                                ca,
                                cb,
                            );
                        }
                    } else {
                        for (plane, cqp) in [(&mut frame.u, cqp_u), (&mut frame.v, cqp_v)] {
                            let ca_idx = (cqp + off_a).clamp(0, 51) as usize;
                            let cb_idx = (cqp + off_b).clamp(0, 51) as usize;
                            let ca = ALPHA_TABLE[ca_idx];
                            let cb = BETA_TABLE[cb_idx];
                            if ca != 0 && cb != 0 {
                                for (seg, &b) in bs.iter().enumerate() {
                                    if b != 0 {
                                        let tc0 = if b < 4 {
                                            TC0_TABLE[ca_idx][(b - 1) as usize]
                                        } else {
                                            0
                                        };
                                        let base = uv0 + (cy + seg * 2) * uvs + cex;
                                        filter_chroma_v2(plane, uvs, base, b, ca, cb, tc0);
                                    }
                                }
                            }
                        }
                    }
                }
            }

            // ---- Horizontal edges (0 = top MB edge, 1..3 = internal) ----
            for edge in 0..4usize {
                if edge == 0 && mb_y == 0 {
                    continue;
                }
                if edge != 0 && (edge & 1) != 0 && q_8x8 {
                    continue;
                }
                let is_mb_edge = edge == 0;
                let (p_mb_idx, mp) = if is_mb_edge {
                    (mb_idx - mb_w, meta[mb_idx - mb_w])
                } else {
                    (mb_idx, mq)
                };

                let bs: [u8; 4] = if q_intra || mp.is_intra() {
                    [if is_mb_edge { 4 } else { 3 }; 4]
                } else if !is_mb_edge && q_unif {
                    if mq.nnz_y == 0 {
                        continue;
                    }
                    let mut arr = [0u8; 4];
                    for seg in 0..4 {
                        let bp = RC_TO_BLK4[edge - 1][seg];
                        let bq = RC_TO_BLK4[edge][seg];
                        if mq.blk_nz(bp) || mq.blk_nz(bq) {
                            arr[seg] = 2;
                        }
                    }
                    if arr == [0; 4] {
                        continue;
                    }
                    arr
                } else if is_mb_edge
                    && mp.is_uniform_mv()
                    && q_unif
                    && mp.nnz_y == 0
                    && mq.nnz_y == 0
                {
                    if check_mv_diff(
                        p_mb_idx * 16,
                        q_base,
                        mv_l0,
                        mv_l1,
                        ref_l0,
                        ref_l1,
                        ref_poc_l0,
                        ref_poc_l1,
                        is_b,
                    ) {
                        [1; 4]
                    } else {
                        continue;
                    }
                } else {
                    let p_base = p_mb_idx * 16;
                    let row_p = if is_mb_edge { 3 } else { edge - 1 };
                    let mut arr = [0u8; 4];
                    for seg in 0..4 {
                        let bp = RC_TO_BLK4[row_p][seg];
                        let bq = RC_TO_BLK4[edge][seg];
                        arr[seg] = if mp.blk_nz(bp) || mq.blk_nz(bq) {
                            2
                        } else if check_mv_diff(
                            p_base + bp,
                            q_base + bq,
                            mv_l0,
                            mv_l1,
                            ref_l0,
                            ref_l1,
                            ref_poc_l0,
                            ref_poc_l1,
                            is_b,
                        ) {
                            1
                        } else {
                            0
                        };
                    }
                    if arr == [0; 4] {
                        continue;
                    }
                    arr
                };

                let qp_p = i32::from(mp.qp_y);
                let qp_q = i32::from(mq.qp_y);
                let qp_avg = (qp_p + qp_q + 1) >> 1;
                let idx_a = (qp_avg + off_a).clamp(0, 51) as usize;
                let idx_b = (qp_avg + off_b).clamp(0, 51) as usize;
                let alpha = ALPHA_TABLE[idx_a];
                let beta = BETA_TABLE[idx_b];
                let is_strong = bs[0] == 4;
                if alpha != 0 && beta != 0 {
                    let ey = my + edge * 4;
                    if is_strong {
                        for seg in 0..4 {
                            let base = y0 + ey * ys + (mx + seg * 4);
                            filter_luma_h4(&mut frame.y, ys, base, 4, alpha, beta, 0);
                        }
                    } else {
                        let base = y0 + ey * ys + mx;
                        filter_luma_h16_normal(&mut frame.y, ys, base, bs, idx_a, alpha, beta);
                    }
                }

                // Chroma horizontal edge at edge 0 and edge 2 (4:2:0).
                if (edge & 1) == 0 {
                    let cey = cy + edge * 2;
                    let cqp_u = if qp_p == qp_q {
                        chroma_qp(qp_p, chroma_qp_off)
                    } else {
                        (chroma_qp(qp_p, chroma_qp_off) + chroma_qp(qp_q, chroma_qp_off) + 1) >> 1
                    };
                    let cqp_v = if second_chroma_qp_off == chroma_qp_off {
                        cqp_u
                    } else if qp_p == qp_q {
                        chroma_qp(qp_p, second_chroma_qp_off)
                    } else {
                        (chroma_qp(qp_p, second_chroma_qp_off)
                            + chroma_qp(qp_q, second_chroma_qp_off)
                            + 1)
                            >> 1
                    };
                    if !is_strong && cqp_u == cqp_v {
                        let ca_idx = (cqp_u + off_a).clamp(0, 51) as usize;
                        let cb_idx = (cqp_u + off_b).clamp(0, 51) as usize;
                        let ca = ALPHA_TABLE[ca_idx];
                        let cb = BETA_TABLE[cb_idx];
                        if ca != 0 && cb != 0 {
                            let base = uv0 + cey * uvs + cx;
                            filter_chroma_uv_h8_normal(
                                &mut frame.u,
                                &mut frame.v,
                                uvs,
                                base,
                                bs,
                                ca_idx,
                                ca,
                                cb,
                            );
                        }
                    } else {
                        for (plane, cqp) in [(&mut frame.u, cqp_u), (&mut frame.v, cqp_v)] {
                            let ca_idx = (cqp + off_a).clamp(0, 51) as usize;
                            let cb_idx = (cqp + off_b).clamp(0, 51) as usize;
                            let ca = ALPHA_TABLE[ca_idx];
                            let cb = BETA_TABLE[cb_idx];
                            if ca != 0 && cb != 0 {
                                for (seg, &b) in bs.iter().enumerate() {
                                    if b != 0 {
                                        let tc0 = if b < 4 {
                                            TC0_TABLE[ca_idx][(b - 1) as usize]
                                        } else {
                                            0
                                        };
                                        let base = uv0 + cey * uvs + (cx + seg * 2);
                                        filter_chroma_h2(plane, uvs, base, b, ca, cb, tc0);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}
