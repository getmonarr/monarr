//! Fast, zero-per-frame-allocation, safe-Rust H.264/AVC Main (CABAC) and
//! Baseline (CAVLC) encoder backend built on `encode::core`.

mod cabac;
mod cavlc;
mod deblock;
mod headers;
mod intra;
mod transform;

use crate::encode::core::{
    bits::{se_bits, write_length_prefixed_nal, BitWriter},
    me::{search_16x16, search_part, HalfPelRef, SearchConfig},
    metrics::{sad_8x8, satd_16x16, satd_4x4, satd_8x8, ssd_8x8, var_16x16},
    plane::PaddedFrame,
    rc::{RateController, RcMode},
};
use cabac::CabacWriter;
use cavlc::{encode_block, encode_empty_block};
use deblock::{deblock_frame, MbDeblock};
use headers::{
    build_avcc, build_pps_nal, build_sps_nal, compute_level_idc, write_idr_slice_header,
    write_p_slice_header,
};
use intra::{most_probable_i4x4_mode, Intra16Edge, Intra4Edge, IntraChromaEdge, BLK_X, BLK_Y};
use transform::{
    decimate_score, decimate_score64, dequant_idct4_add, dequant_idct8_add, fdct4_diff, fdct8_diff,
    hadamard2_fwd, hadamard2_inv_dequant, hadamard4_fwd, hadamard4_inv_dequant, quant_4x4,
    quant_4x4_ac_any_nonzero, quant_4x4_any_nonzero_inter, quant_8x8_inter, quant_chroma_dc,
    quant_luma_dc, QuantTable, CHROMA_QP_TABLE, QUANT_TABLES, QUANT_TABLES_8,
};

/// Table 9-4(a) Intra column inverse (`cbp -> codeNum`).
const ME_INTRA_CBP: [u8; 48] = {
    const FWD: [u8; 48] = [
        47, 31, 15, 0, 23, 27, 29, 30, 7, 11, 13, 14, 39, 43, 45, 46, 16, 3, 5, 10, 12, 19, 21, 26,
        28, 35, 37, 42, 44, 1, 2, 4, 8, 17, 18, 20, 24, 6, 9, 22, 25, 32, 33, 34, 36, 40, 38, 41,
    ];
    let mut inv = [0u8; 48];
    let mut i = 0;
    while i < 48 {
        inv[FWD[i] as usize] = i as u8;
        i += 1;
    }
    inv
};

/// Table 9-4(a) Inter column inverse (`cbp -> codeNum`).
const ME_INTER_CBP: [u8; 48] = {
    const FWD: [u8; 48] = [
        0, 16, 1, 2, 4, 8, 32, 3, 5, 10, 12, 15, 47, 7, 11, 13, 14, 6, 9, 31, 35, 37, 42, 44, 33,
        34, 36, 40, 39, 43, 45, 46, 17, 18, 20, 24, 19, 21, 26, 28, 23, 27, 29, 30, 22, 25, 38, 41,
    ];
    let mut inv = [0u8; 48];
    let mut i = 0;
    while i < 48 {
        inv[FWD[i] as usize] = i as u8;
        i += 1;
    }
    inv
};

/// Configuration for [`FastAvcEncoder`].
pub(crate) struct AvcConfig {
    pub width: usize,
    pub height: usize,
    pub fps_num: u32,
    pub fps_den: u32,
    pub gop: u32,
    /// `0` = fastest (veryfast/superfast/ultrafast), `1` = balanced, `2` = thorough.
    pub speed: u8,
    /// `true` = Main Profile CABAC (`profile_idc = 77`), `false` = Baseline CAVLC.
    pub use_cabac: bool,
    pub rc: RcMode,
}

/// Fast native Rust H.264/AVC encoder (Main Profile CABAC / Baseline CAVLC).
///
/// Outputs 4-byte length-prefixed AVCC access units with 0-frame delay
/// (every input picture immediately emits one packet in presentation order).
pub(crate) struct FastAvcEncoder {
    vis_w: usize,
    vis_h: usize,
    w_mbs: usize,
    h_mbs: usize,
    gop: u32,
    speed: u8,
    use_cabac: bool,
    level_idc: u8,
    avcc: Vec<u8>,
    rc: RateController,

    // Sequence counters.
    frame_idx: u64,
    idr_pic_id: u32,
    frame_num: u32,
    poc_lsb: u32,

    // Reusable buffers (zero steady-state per-frame allocations).
    src: PaddedFrame,
    recon: PaddedFrame,
    ref_pic: HalfPelRef,
    bw: BitWriter,
    cabac: CabacWriter,
    deblock_grid: Vec<MbDeblock>,
    /// Previous frame's per-MB quadrant MVs (`[TL, TR, BL, BR]`) for temporal ME seeds.
    prev_mvs: Vec<[(i16, i16); 4]>,
    /// Non-zero coefficient count per global 4x4 luma block (CAVLC `nC` & CABAC `cbf`).
    nc_luma: Vec<u8>,
    /// Non-zero coefficient count per global 4x4 chroma block (CAVLC `nC` & CABAC `cbf`).
    nc_cb: Vec<u8>,
    nc_cr: Vec<u8>,
    /// Intra_4x4 prediction modes per MB (16 raster entries; `2` = DC for non-I4 MBs).
    i4_modes: Vec<[u8; 16]>,
    /// Per-quadrant motion vectors of coded MBs in the current frame (`[TL, TR, BL, BR]`).
    cur_mvs: Vec<[(i16, i16); 4]>,
    /// `true` if the MB in the current frame was intra-coded.
    cur_is_intra: Vec<bool>,

    // CABAC per-MB neighbor context arrays (reused across frames).
    mb_skip: Vec<bool>,
    /// Bits `0..=3`: luma 8x8 CBP; `4..=5`: chroma CBP; `6`: Cb DC nz; `7`: Cr DC nz; `8`: I16 DC nz.
    mb_cbp: Vec<u16>,
    mb_chroma_mode: Vec<u8>,
    mb_is_i16: Vec<bool>,
    /// `true` if the MB used High Profile 8x8 luma transform (`transform_size_8x8_flag = 1`).
    mb_is_8x8: Vec<bool>,
    /// Four 8x8 quadrant MVDs per MB (`0=TL, 1=TR, 2=BL, 3=BR`).
    mb_mvd: Vec<[(i16, i16); 4]>,
    last_qp_delta_nz: bool,
}

/// Quantized residual for an Intra_16x16 or Inter_16x16/I_4x4 macroblock.
struct ChromaCoded {
    mode: u8,
    cbp_chroma: u8,
    dc: [[i16; 4]; 2],
    dc_nz: [u8; 2],
    ac: [[[i16; 16]; 4]; 2],
    ac_nz: [[u8; 4]; 2],
    rec_u: [u8; 64],
    rec_v: [u8; 64],
}

impl FastAvcEncoder {
    pub(crate) fn new(cfg: AvcConfig) -> Self {
        let w_mbs = cfg.width.div_ceil(16);
        let h_mbs = cfg.height.div_ceil(16);
        let coded_w = w_mbs * 16;
        let coded_h = h_mbs * 16;
        let level_idc = compute_level_idc(w_mbs, h_mbs, cfg.fps_num, cfg.fps_den);
        let sps_nal = build_sps_nal(
            cfg.width,
            cfg.height,
            w_mbs,
            h_mbs,
            level_idc,
            cfg.use_cabac,
        );
        let pps_nal = build_pps_nal(cfg.use_cabac);
        let avcc = build_avcc(&sps_nal, &pps_nal);
        let n_mbs = w_mbs * h_mbs;
        let n_luma_4x4 = (w_mbs * 4) * (h_mbs * 4);
        let n_chroma_4x4 = (w_mbs * 2) * (h_mbs * 2);

        Self {
            vis_w: cfg.width,
            vis_h: cfg.height,
            w_mbs,
            h_mbs,
            gop: cfg.gop.max(1),
            speed: cfg.speed,
            use_cabac: cfg.use_cabac,
            level_idc,
            avcc,
            rc: RateController::new(cfg.rc, cfg.width, cfg.height),
            frame_idx: 0,
            idr_pic_id: 0,
            frame_num: 0,
            poc_lsb: 0,
            src: PaddedFrame::new(coded_w, coded_h),
            recon: PaddedFrame::new(coded_w, coded_h),
            ref_pic: HalfPelRef::new(coded_w, coded_h),
            bw: BitWriter::with_capacity((coded_w * coded_h) / 4 + 4096),
            cabac: CabacWriter::new(),
            deblock_grid: vec![MbDeblock::default(); n_mbs],
            prev_mvs: vec![[(0, 0); 4]; n_mbs],
            nc_luma: vec![0u8; n_luma_4x4],
            nc_cb: vec![0u8; n_chroma_4x4],
            nc_cr: vec![0u8; n_chroma_4x4],
            i4_modes: vec![[2u8; 16]; n_mbs],
            cur_mvs: vec![[(0, 0); 4]; n_mbs],
            cur_is_intra: vec![false; n_mbs],
            mb_skip: vec![false; n_mbs],
            mb_cbp: vec![0u16; n_mbs],
            mb_chroma_mode: vec![0u8; n_mbs],
            mb_is_i16: vec![false; n_mbs],
            mb_is_8x8: vec![false; n_mbs],
            mb_mvd: vec![[(0, 0); 4]; n_mbs],
            last_qp_delta_nz: false,
        }
    }

    pub(crate) fn avcc(&self) -> &[u8] {
        &self.avcc
    }

    /// Borrow the latest post-deblock padded reconstruction (for unit tests).
    #[cfg(test)]
    pub(crate) fn last_recon(&self) -> (&PaddedFrame, &HalfPelRef) {
        (&self.recon, &self.ref_pic)
    }

    /// Encode one 8-bit 4:2:0 frame (planes tightly packed at `vis_w x vis_h`)
    /// and return `(avcc_sample_bytes, is_keyframe)`.
    pub(crate) fn encode_frame(&mut self, planes: &[Vec<u8>; 3]) -> (Vec<u8>, bool) {
        let is_idr = self.frame_idx.is_multiple_of(u64::from(self.gop));
        if is_idr {
            self.frame_num = 0;
            self.poc_lsb = 0;
        }
        let qp = self.rc.next_qp(is_idr) as usize;
        let qt = &QUANT_TABLES[qp];
        let qt_c = self.chroma_qt(qp);

        self.src
            .load_from_packed(&planes[0], &planes[1], &planes[2], self.vis_w, self.vis_h);
        self.bw.clear();
        self.nc_luma.fill(0);
        self.nc_cb.fill(0);
        self.nc_cr.fill(0);
        if self.use_cabac {
            self.mb_skip.fill(false);
            self.mb_cbp.fill(0);
            self.mb_chroma_mode.fill(0);
            self.mb_is_i16.fill(false);
            self.mb_is_8x8.fill(false);
            self.last_qp_delta_nz = false;
        }

        let avg_sad_per_mb = if is_idr {
            write_idr_slice_header(&mut self.bw, self.idr_pic_id, qp as i32, self.use_cabac);
            if self.use_cabac {
                self.cabac.init(qp as i32, true);
            }
            self.encode_i_slice(qt, qt_c);
            self.idr_pic_id = (self.idr_pic_id + 1) & 0xFFFF;
            0.0
        } else {
            write_p_slice_header(
                &mut self.bw,
                self.frame_num,
                self.poc_lsb,
                qp as i32,
                self.use_cabac,
            );
            if self.use_cabac {
                self.cabac.init(qp as i32, false);
            }
            self.encode_p_slice(qt, qt_c)
        };

        if self.use_cabac {
            self.cabac.encode_terminate_1_and_flush(self.bw.buf_mut());
        } else {
            self.bw.rbsp_trailing_bits();
        }

        let nal_header = if is_idr { 0x65 } else { 0x41 };
        let rbsp = self.bw.as_slice();
        let mut out = Vec::with_capacity(rbsp.len() + rbsp.len() / 64 + 16);
        write_length_prefixed_nal(&[nal_header], rbsp, &mut out);

        // In-loop §8.7 deblocking directly on `self.recon`.
        let chroma_qp_offset = if self.use_cabac { -2 } else { 0 };
        deblock_frame(
            &mut self.recon,
            &self.deblock_grid,
            self.w_mbs,
            self.h_mbs,
            chroma_qp_offset,
        );

        // Swap recon into reference buffer and regenerate half-pel planes in place.
        if self.gop > 1 {
            self.ref_pic.update_from_recon(&mut self.recon);
            std::mem::swap(&mut self.prev_mvs, &mut self.cur_mvs);
        }

        // Advance picture counters.
        self.frame_num = (self.frame_num + 1) & 0xFF;
        self.poc_lsb = (self.poc_lsb + 2) & 0xFF;
        self.frame_idx += 1;

        self.rc.record_frame(is_idr, out.len() * 8, avg_sad_per_mb);
        (out, is_idr)
    }

    #[inline]
    fn chroma_qt(&self, luma_qp: usize) -> &'static QuantTable {
        let off = if self.use_cabac { -2 } else { 0 };
        let idx = (luma_qp as i32 + off).clamp(0, 51) as usize;
        &QUANT_TABLES[usize::from(CHROMA_QP_TABLE[idx])]
    }

    #[inline]
    fn mv_limit(&self) -> (i32, i32) {
        let max_v = match self.level_idc {
            0..=10 => 16,
            _ => 20,
        };
        (20, max_v)
    }

    /// §9.2.1.1 neighbor `nC` for a luma 4x4 block.
    #[inline]
    fn get_nc_luma(&self, mb_x: usize, mb_y: usize, bx: usize, by: usize) -> i32 {
        let stride = self.w_mbs * 4;
        let gx = mb_x * 4 + bx;
        let gy = mb_y * 4 + by;
        let la = gx > 0;
        let ta = gy > 0;
        match (la, ta) {
            (true, true) => {
                (i32::from(self.nc_luma[gy * stride + gx - 1])
                    + i32::from(self.nc_luma[(gy - 1) * stride + gx])
                    + 1)
                    >> 1
            }
            (true, false) => i32::from(self.nc_luma[gy * stride + gx - 1]),
            (false, true) => i32::from(self.nc_luma[(gy - 1) * stride + gx]),
            (false, false) => 0,
        }
    }

    /// §9.2.1.1 neighbor `nC` for a chroma 4x4 block.
    #[inline]
    fn get_nc_chroma(&self, is_cr: bool, mb_x: usize, mb_y: usize, cx: usize, cy: usize) -> i32 {
        let grid = if is_cr { &self.nc_cr } else { &self.nc_cb };
        let stride = self.w_mbs * 2;
        let gx = mb_x * 2 + cx;
        let gy = mb_y * 2 + cy;
        let la = gx > 0;
        let ta = gy > 0;
        match (la, ta) {
            (true, true) => {
                (i32::from(grid[gy * stride + gx - 1])
                    + i32::from(grid[(gy - 1) * stride + gx])
                    + 1)
                    >> 1
            }
            (true, false) => i32::from(grid[gy * stride + gx - 1]),
            (false, true) => i32::from(grid[(gy - 1) * stride + gx]),
            (false, false) => 0,
        }
    }

    #[inline]
    fn mv_neighbor(&self, avail: bool, idx: usize, q: usize) -> Option<((i16, i16), i8)> {
        if !avail {
            None
        } else if self.cur_is_intra[idx] {
            Some(((0, 0), -1))
        } else {
            Some((self.cur_mvs[idx][q], 0))
        }
    }

    /// §8.4.1.3 16x16 MV predictor (`mvp`) and §8.4.1.1 `pskip_mv`.
    #[inline]
    fn predict_mv_and_skip(&self, mb_x: usize, mb_y: usize) -> ((i16, i16), (i16, i16)) {
        let w = self.w_mbs;
        let mbi = mb_y * w + mb_x;
        let a = self.mv_neighbor(mb_x > 0, mbi.wrapping_sub(1), 1);
        let b = self.mv_neighbor(mb_y > 0, mbi.wrapping_sub(w), 2);
        let c = self
            .mv_neighbor(
                mb_y > 0 && mb_x + 1 < w,
                mbi.wrapping_sub(w).wrapping_add(1),
                2,
            )
            .or_else(|| self.mv_neighbor(mb_y > 0 && mb_x > 0, mbi.wrapping_sub(w + 1), 3));

        let mvp = resolve_mvp(a, b, c);
        let pskip = if a.is_none()
            || b.is_none()
            || matches!(a, Some(((0, 0), 0)))
            || matches!(b, Some(((0, 0), 0)))
        {
            (0, 0)
        } else {
            mvp
        };
        (mvp, pskip)
    }

    /// §8.4.1.3.1 MV predictor for `P_L0_L0_16x8` top partition (part 0).
    #[inline]
    fn predict_mv_16x8_part0(&self, mb_x: usize, mb_y: usize) -> (i16, i16) {
        let w = self.w_mbs;
        let mbi = mb_y * w + mb_x;
        let a = self.mv_neighbor(mb_x > 0, mbi.wrapping_sub(1), 1);
        let b = self.mv_neighbor(mb_y > 0, mbi.wrapping_sub(w), 2);
        if let Some((mv, 0)) = b {
            return mv;
        }
        let c = self
            .mv_neighbor(
                mb_y > 0 && mb_x + 1 < w,
                mbi.wrapping_sub(w).wrapping_add(1),
                2,
            )
            .or_else(|| self.mv_neighbor(mb_y > 0 && mb_x > 0, mbi.wrapping_sub(w + 1), 3));
        resolve_mvp(a, b, c)
    }

    /// §8.4.1.3.1 MV predictor for `P_L0_L0_16x8` bottom partition (part 1).
    #[inline]
    fn predict_mv_16x8_part1(&self, mb_x: usize, mb_y: usize, part0_mv: (i16, i16)) -> (i16, i16) {
        let mbi = mb_y * self.w_mbs + mb_x;
        let a = self.mv_neighbor(mb_x > 0, mbi.wrapping_sub(1), 3);
        if let Some((mv, 0)) = a {
            return mv;
        }
        let b = Some((part0_mv, 0));
        // C (above-right at py=8, right_col=16) is unavailable -> D = left MB top-right (q=1).
        let c = self.mv_neighbor(mb_x > 0, mbi.wrapping_sub(1), 1);
        resolve_mvp(a, b, c)
    }

    /// §8.4.1.3.1 MV predictor for `P_L0_L0_8x16` left partition (part 0).
    #[inline]
    fn predict_mv_8x16_part0(&self, mb_x: usize, mb_y: usize) -> (i16, i16) {
        let w = self.w_mbs;
        let mbi = mb_y * w + mb_x;
        let a = self.mv_neighbor(mb_x > 0, mbi.wrapping_sub(1), 1);
        if let Some((mv, 0)) = a {
            return mv;
        }
        let b = self.mv_neighbor(mb_y > 0, mbi.wrapping_sub(w), 2);
        // C is above MB bottom-right (q=3); when mb_y == 0 both C and D are unavailable.
        let c = self.mv_neighbor(mb_y > 0, mbi.wrapping_sub(w), 3);
        resolve_mvp(a, b, c)
    }

    /// §8.4.1.3.1 MV predictor for `P_L0_L0_8x16` right partition (part 1).
    #[inline]
    fn predict_mv_8x16_part1(&self, mb_x: usize, mb_y: usize, part0_mv: (i16, i16)) -> (i16, i16) {
        let w = self.w_mbs;
        let mbi = mb_y * w + mb_x;
        let a = Some((part0_mv, 0));
        let b = self.mv_neighbor(mb_y > 0, mbi.wrapping_sub(w), 3);
        let c = self
            .mv_neighbor(
                mb_y > 0 && mb_x + 1 < w,
                mbi.wrapping_sub(w).wrapping_add(1),
                2,
            )
            .or_else(|| self.mv_neighbor(mb_y > 0, mbi.wrapping_sub(w), 2));
        if let Some((mv, 0)) = c {
            return mv;
        }
        resolve_mvp(a, b, c)
    }

    /// §8.4.1.3.1 median MV predictor for `P_8x8` (`P_L0_8x8`) quadrant `q` (`0..=3`).
    #[inline]
    fn predict_mv_8x8(
        &self,
        mb_x: usize,
        mb_y: usize,
        q: usize,
        cur_mvs: &[(i16, i16); 4],
    ) -> (i16, i16) {
        let w = self.w_mbs;
        let mbi = mb_y * w + mb_x;
        match q {
            0 => {
                let a = self.mv_neighbor(mb_x > 0, mbi.wrapping_sub(1), 1);
                let b = self.mv_neighbor(mb_y > 0, mbi.wrapping_sub(w), 2);
                let c = self.mv_neighbor(mb_y > 0, mbi.wrapping_sub(w), 3);
                resolve_mvp(a, b, c)
            }
            1 => {
                let a = Some((cur_mvs[0], 0));
                let b = self.mv_neighbor(mb_y > 0, mbi.wrapping_sub(w), 3);
                let c = self
                    .mv_neighbor(
                        mb_y > 0 && mb_x + 1 < w,
                        mbi.wrapping_sub(w).wrapping_add(1),
                        2,
                    )
                    .or_else(|| self.mv_neighbor(mb_y > 0, mbi.wrapping_sub(w), 2));
                resolve_mvp(a, b, c)
            }
            2 => {
                let a = self.mv_neighbor(mb_x > 0, mbi.wrapping_sub(1), 3);
                let b = Some((cur_mvs[0], 0));
                let c = Some((cur_mvs[1], 0));
                resolve_mvp(a, b, c)
            }
            _ => {
                let a = Some((cur_mvs[2], 0));
                let b = Some((cur_mvs[1], 0));
                // Above-right at (py=8, right_col=16) is unavailable -> D = cur_mvs[0].
                let c = Some((cur_mvs[0], 0));
                resolve_mvp(a, b, c)
            }
        }
    }

    /// Best Intra chroma prediction SATD (U+V) for chroma-aware Intra-in-P decision.
    #[inline]
    fn best_intra_chroma_satd(&self, mb_x: usize, mb_y: usize) -> u32 {
        let cs_r = self.recon.c_stride;
        let co_r = self.recon.c_origin();
        let cs_s = self.src.c_stride;
        let co_s = self.src.c_origin();
        let eu = IntraChromaEdge::gather(&self.recon.u, cs_r, co_r, mb_x, mb_y);
        let ev = IntraChromaEdge::gather(&self.recon.v, cs_r, co_r, mb_x, mb_y);
        let su = &self.src.u[co_s + mb_y * 8 * cs_s + mb_x * 8..];
        let sv = &self.src.v[co_s + mb_y * 8 * cs_s + mb_x * 8..];
        let mut pu = [0u8; 64];
        let mut pv = [0u8; 64];
        let mut best = u32::MAX;
        for mode in 0..4u8 {
            if !eu.allows(mode) {
                continue;
            }
            eu.predict(mode, &mut pu);
            ev.predict(mode, &mut pv);
            let cost = satd_8x8(su, cs_s, &pu, 8) + satd_8x8(sv, cs_s, &pv, 8);
            if cost < best {
                best = cost;
            }
        }
        best
    }

    #[inline]
    fn write_src_to_recon_y(&mut self, mb_x: usize, mb_y: usize, tile: &[u8; 256]) {
        let s = self.recon.y_stride;
        let base = self.recon.y_origin() + mb_y * 16 * s + mb_x * 16;
        for r in 0..16 {
            self.recon.y[base + r * s..base + r * s + 16]
                .copy_from_slice(&tile[r * 16..r * 16 + 16]);
        }
    }

    #[inline]
    fn write_chroma_to_recon(&mut self, mb_x: usize, mb_y: usize, u: &[u8; 64], v: &[u8; 64]) {
        let cs = self.recon.c_stride;
        let base = self.recon.c_origin() + mb_y * 8 * cs + mb_x * 8;
        for r in 0..8 {
            self.recon.u[base + r * cs..base + r * cs + 8].copy_from_slice(&u[r * 8..r * 8 + 8]);
            self.recon.v[base + r * cs..base + r * cs + 8].copy_from_slice(&v[r * 8..r * 8 + 8]);
        }
    }

    #[inline]
    fn i4_neighbor_mode(
        &self,
        cur_i4: &[u8; 16],
        mb_x: usize,
        mb_y: usize,
        bx: usize,
        by: usize,
    ) -> u8 {
        let w = self.w_mbs;
        let left_avail = bx > 0 || mb_x > 0;
        let left_mode = if bx > 0 {
            cur_i4[by * 4 + bx - 1]
        } else if mb_x > 0 {
            self.i4_modes[mb_y * w + mb_x - 1][by * 4 + 3]
        } else {
            2
        };
        let top_avail = by > 0 || mb_y > 0;
        let top_mode = if by > 0 {
            cur_i4[(by - 1) * 4 + bx]
        } else if mb_y > 0 {
            self.i4_modes[(mb_y - 1) * w + mb_x][12 + bx]
        } else {
            2
        };
        most_probable_i4x4_mode(left_avail, left_mode, top_avail, top_mode)
    }

    fn choose_i16_mode(
        &self,
        edge: &Intra16Edge,
        mb_x: usize,
        mb_y: usize,
    ) -> (u8, u32, [u8; 256]) {
        let ys = self.src.y_stride;
        let src_base = self.src.y_origin() + mb_y * 16 * ys + mb_x * 16;
        let src_slice = &self.src.y[src_base..];
        let mut pred = [0u8; 256];
        let mut best_mode = 2u8;
        let mut best_cost = u32::MAX;
        let mut best_pred = [0u8; 256];
        for mode in [2u8, 0, 1, 3] {
            if !edge.allows(mode) {
                continue;
            }
            edge.predict(mode, &mut pred);
            let cost = satd_16x16(src_slice, ys, &pred, 16);
            if cost < best_cost {
                best_cost = cost;
                best_mode = mode;
                best_pred = pred;
            }
        }
        (best_mode, best_cost, best_pred)
    }

    #[allow(clippy::too_many_arguments)]
    fn code_chroma_plane<const INTRA: bool>(
        &self,
        mb_x: usize,
        mb_y: usize,
        is_cr: bool,
        pred: &[u8; 64],
        qt_c: &QuantTable,
        dc_out: &mut [i16; 4],
        ac_out: &mut [[i16; 16]; 4],
        ac_nz_out: &mut [u8; 4],
        rec_out: &mut [u8; 64],
    ) -> (u8, bool, bool) {
        let cs = self.src.c_stride;
        let src_plane = if is_cr { &self.src.v } else { &self.src.u };
        let src_base = self.src.c_origin() + mb_y * 8 * cs + mb_x * 8;
        let mut dc_in = [0i32; 4];
        let mut any_ac = false;

        for b in 0..4 {
            let cx = b & 1;
            let cy = b >> 1;
            let so = src_base + cy * 4 * cs + cx * 4;
            let po = cy * 32 + cx * 4;
            let w = fdct4_diff::<8>(&src_plane[so..], cs, &pred[po..]);
            dc_in[b] = i32::from(w[0]);
            let nz = quant_4x4::<INTRA, 1>(&w, qt_c, &mut ac_out[b]);
            ac_nz_out[b] = nz;
            any_ac |= nz != 0;
        }
        // x264-style inter chroma AC decimation (threshold 7 across 4 blocks).
        if !INTRA && any_ac {
            let mut score = 0u8;
            for b in 0..4 {
                score = score.saturating_add(decimate_score(&ac_out[b], 15, ac_nz_out[b]));
                if score >= 7 {
                    break;
                }
            }
            if score < 7 {
                *ac_nz_out = [0; 4];
                any_ac = false;
            }
        }
        let had = hadamard2_fwd(&dc_in);
        let dc_nz = quant_chroma_dc(&had, qt_c, INTRA, dc_out);
        let dcs = hadamard2_inv_dequant(dc_out, qt_c);
        for (b, &dc) in dcs.iter().enumerate() {
            let cx = b & 1;
            let cy = b >> 1;
            let po = cy * 32 + cx * 4;
            dequant_idct4_add::<8>(
                &ac_out[b],
                ac_nz_out[b],
                qt_c,
                Some(dc),
                &pred[po..],
                &mut rec_out[po..],
                8,
            );
        }
        (dc_nz, dc_nz != 0, any_ac)
    }

    fn code_chroma_intra(&self, mb_x: usize, mb_y: usize, qt_c: &QuantTable) -> ChromaCoded {
        let cs_r = self.recon.c_stride;
        let co_r = self.recon.c_origin();
        let cs_s = self.src.c_stride;
        let co_s = self.src.c_origin();
        let eu = IntraChromaEdge::gather(&self.recon.u, cs_r, co_r, mb_x, mb_y);
        let ev = IntraChromaEdge::gather(&self.recon.v, cs_r, co_r, mb_x, mb_y);
        let su = &self.src.u[co_s + mb_y * 8 * cs_s + mb_x * 8..];
        let sv = &self.src.v[co_s + mb_y * 8 * cs_s + mb_x * 8..];

        let mut best_mode = 0u8;
        let mut best_cost = u32::MAX;
        let mut best_pu = [0u8; 64];
        let mut best_pv = [0u8; 64];
        let mut pu = [0u8; 64];
        let mut pv = [0u8; 64];

        for mode in 0..4u8 {
            if !eu.allows(mode) {
                continue;
            }
            eu.predict(mode, &mut pu);
            ev.predict(mode, &mut pv);
            let cost = satd_8x8(su, cs_s, &pu, 8) + satd_8x8(sv, cs_s, &pv, 8);
            if cost < best_cost {
                best_cost = cost;
                best_mode = mode;
                best_pu = pu;
                best_pv = pv;
            }
        }

        let mut dc = [[0i16; 4]; 2];
        let mut dc_nz = [0u8; 2];
        let mut ac = [[[0i16; 16]; 4]; 2];
        let mut ac_nz = [[0u8; 4]; 2];
        let mut rec_u = [0u8; 64];
        let mut rec_v = [0u8; 64];
        let (dn0, has_dc0, has_ac0) = self.code_chroma_plane::<true>(
            mb_x,
            mb_y,
            false,
            &best_pu,
            qt_c,
            &mut dc[0],
            &mut ac[0],
            &mut ac_nz[0],
            &mut rec_u,
        );
        let (dn1, has_dc1, has_ac1) = self.code_chroma_plane::<true>(
            mb_x,
            mb_y,
            true,
            &best_pv,
            qt_c,
            &mut dc[1],
            &mut ac[1],
            &mut ac_nz[1],
            &mut rec_v,
        );
        dc_nz[0] = dn0;
        dc_nz[1] = dn1;
        let cbp_chroma = if has_ac0 || has_ac1 {
            2
        } else if has_dc0 || has_dc1 {
            1
        } else {
            0
        };
        ChromaCoded {
            mode: best_mode,
            cbp_chroma,
            dc,
            dc_nz,
            ac,
            ac_nz,
            rec_u,
            rec_v,
        }
    }

    /// Gather CABAC `transform_size_8x8_flag` neighbor flags (`left, top`).
    #[inline]
    fn cabac_8x8_neighbors(&self, mb_x: usize, mb_y: usize) -> (bool, bool) {
        let mbi = mb_y * self.w_mbs + mb_x;
        let left = mb_x > 0 && self.mb_is_8x8[mbi - 1];
        let top = mb_y > 0 && self.mb_is_8x8[mbi - self.w_mbs];
        (left, top)
    }

    /// Gather CABAC CBP neighbor contexts (`left_luma, top_luma, left_chroma, top_chroma`).
    #[inline]
    fn cabac_cbp_neighbors(&self, mb_x: usize, mb_y: usize) -> (u8, u8, u8, u8) {
        let mbi = mb_y * self.w_mbs + mb_x;
        let left_raw = if mb_x > 0 {
            self.mb_cbp[mbi - 1]
        } else {
            0x00F
        };
        let top_raw = if mb_y > 0 {
            self.mb_cbp[mbi - self.w_mbs]
        } else {
            0x00F
        };
        (
            (left_raw & 0xF) as u8,
            (top_raw & 0xF) as u8,
            ((left_raw >> 4) & 3) as u8,
            ((top_raw >> 4) & 3) as u8,
        )
    }

    /// Gather CABAC `|mvd|` sum (`amvd_x, amvd_y`) for 8x8 quadrant `(qx, qy)` (`0..=1`).
    #[inline]
    fn cabac_amvd(&self, mb_x: usize, mb_y: usize, qx: usize, qy: usize) -> (u32, u32) {
        let mbi = mb_y * self.w_mbs + mb_x;
        let left = if qx > 0 {
            self.mb_mvd[mbi][qy * 2 + qx - 1]
        } else if mb_x > 0 {
            self.mb_mvd[mbi - 1][qy * 2 + 1]
        } else {
            (0, 0)
        };
        let top = if qy > 0 {
            self.mb_mvd[mbi][(qy - 1) * 2 + qx]
        } else if mb_y > 0 {
            self.mb_mvd[mbi - self.w_mbs][2 + qx]
        } else {
            (0, 0)
        };
        (
            u32::from(left.0.unsigned_abs()) + u32::from(top.0.unsigned_abs()),
            u32::from(left.1.unsigned_abs()) + u32::from(top.1.unsigned_abs()),
        )
    }

    #[inline]
    fn cabac_luma_nz_neighbors(
        &self,
        mb_x: usize,
        mb_y: usize,
        bx: usize,
        by: usize,
        is_intra: bool,
    ) -> (bool, bool) {
        let ls = self.w_mbs * 4;
        let gx = mb_x * 4 + bx;
        let gy = mb_y * 4 + by;
        let left = if gx > 0 {
            self.nc_luma[gy * ls + gx - 1] != 0
        } else {
            is_intra
        };
        let top = if gy > 0 {
            self.nc_luma[(gy - 1) * ls + gx] != 0
        } else {
            is_intra
        };
        (left, top)
    }

    #[inline]
    fn cabac_chroma_nz_neighbors(
        &self,
        is_cr: bool,
        mb_x: usize,
        mb_y: usize,
        cx: usize,
        cy: usize,
        is_intra: bool,
    ) -> (bool, bool) {
        let grid = if is_cr { &self.nc_cr } else { &self.nc_cb };
        let cs = self.w_mbs * 2;
        let gx = mb_x * 2 + cx;
        let gy = mb_y * 2 + cy;
        let left = if gx > 0 {
            grid[gy * cs + gx - 1] != 0
        } else {
            is_intra
        };
        let top = if gy > 0 {
            grid[(gy - 1) * cs + gx] != 0
        } else {
            is_intra
        };
        (left, top)
    }

    #[inline]
    fn cabac_begin_mb(&mut self, mb_x: usize, mb_y: usize) {
        if mb_x > 0 || mb_y > 0 {
            self.cabac.encode_terminate_0(self.bw.buf_mut());
        }
    }

    #[inline]
    fn cabac_write_p_skip(&mut self, mb_x: usize, mb_y: usize, skip: bool) {
        let mbi = mb_y * self.w_mbs + mb_x;
        let left_skip = mb_x == 0 || self.mb_skip[mbi - 1];
        let top_skip = mb_y == 0 || self.mb_skip[mbi - self.w_mbs];
        self.cabac
            .write_mb_skip(self.bw.buf_mut(), left_skip, top_skip, skip);
        self.mb_skip[mbi] = skip;
    }

    fn emit_chroma_residuals(&mut self, mb_x: usize, mb_y: usize, c: &ChromaCoded, is_intra: bool) {
        if c.cbp_chroma == 0 {
            return;
        }
        let mbi = mb_y * self.w_mbs + mb_x;
        if self.use_cabac {
            // Chroma DC (cat = 3, 4:2:0 = 4 coeffs).
            for p in 0..2 {
                let bit = 6 + p;
                let left = if mb_x > 0 {
                    (self.mb_cbp[mbi - 1] >> bit) & 1 != 0
                } else {
                    is_intra
                };
                let top = if mb_y > 0 {
                    (self.mb_cbp[mbi - self.w_mbs] >> bit) & 1 != 0
                } else {
                    is_intra
                };
                let tc = self.cabac.write_residual_block(
                    self.bw.buf_mut(),
                    3,
                    4,
                    left,
                    top,
                    &c.dc[p],
                    c.dc_nz[p],
                );
                if tc != 0 {
                    self.mb_cbp[mbi] |= 1 << bit;
                }
            }
            if c.cbp_chroma == 2 {
                let cs = self.w_mbs * 2;
                for p in 0..2 {
                    let is_cr = p == 1;
                    for b in 0..4 {
                        let cx = b & 1;
                        let cy = b >> 1;
                        let (left, top) =
                            self.cabac_chroma_nz_neighbors(is_cr, mb_x, mb_y, cx, cy, is_intra);
                        let tc = self.cabac.write_residual_block(
                            self.bw.buf_mut(),
                            4,
                            15,
                            left,
                            top,
                            &c.ac[p][b],
                            c.ac_nz[p][b],
                        );
                        let idx = (mb_y * 2 + cy) * cs + mb_x * 2 + cx;
                        if is_cr {
                            self.nc_cr[idx] = tc;
                        } else {
                            self.nc_cb[idx] = tc;
                        }
                    }
                }
            }
            return;
        }
        // CAVLC Chroma DC (4:2:0, nC = -1).
        for p in 0..2 {
            if c.dc_nz[p] != 0 {
                encode_block(&mut self.bw, &c.dc[p], 4, -1);
            } else {
                encode_empty_block(&mut self.bw, -1);
            }
        }
        if c.cbp_chroma == 2 {
            let cs = self.w_mbs * 2;
            for p in 0..2 {
                let is_cr = p == 1;
                for b in 0..4 {
                    let cx = b & 1;
                    let cy = b >> 1;
                    let nc = self.get_nc_chroma(is_cr, mb_x, mb_y, cx, cy);
                    let tc = if c.ac_nz[p][b] == 0 {
                        encode_empty_block(&mut self.bw, nc);
                        0
                    } else {
                        encode_block(&mut self.bw, &c.ac[p][b], 15, nc)
                    };
                    let idx = (mb_y * 2 + cy) * cs + mb_x * 2 + cx;
                    if is_cr {
                        self.nc_cr[idx] = tc;
                    } else {
                        self.nc_cb[idx] = tc;
                    }
                }
            }
        }
    }

    /// Encode and emit an `I_16x16` macroblock. Returns `(nz_luma_mask, did_emit_qp_delta)`.
    #[allow(clippy::too_many_arguments)]
    fn encode_and_write_i16(
        &mut self,
        mb_x: usize,
        mb_y: usize,
        mode: u8,
        pred_y: &[u8; 256],
        qt: &QuantTable,
        qt_c: &QuantTable,
        is_p_slice: bool,
        prev_qp: i32,
    ) -> i32 {
        let ys = self.src.y_stride;
        let src_base = self.src.y_origin() + mb_y * 16 * ys + mb_x * 16;
        let mut dc_in = [0i32; 16];
        let mut ac_levels = [[0i16; 16]; 16];
        let mut ac_nz = [0u8; 16];
        let mut any_ac = false;

        for blk in 0..16 {
            let bx = BLK_X[blk];
            let by = BLK_Y[blk];
            let so = src_base + by * 4 * ys + bx * 4;
            let po = by * 64 + bx * 4;
            let w = fdct4_diff::<16>(&self.src.y[so..], ys, &pred_y[po..]);
            dc_in[by * 4 + bx] = i32::from(w[0]);
            let nz = quant_4x4::<true, 1>(&w, qt, &mut ac_levels[blk]);
            ac_nz[blk] = nz;
            any_ac |= nz != 0;
        }
        let had = hadamard4_fwd(&dc_in);
        let mut dc_levels = [0i16; 16];
        let dc_nz = quant_luma_dc(&had, qt, &mut dc_levels);
        let dcs = hadamard4_inv_dequant(&dc_levels, qt);

        let mut rec_y = [0u8; 256];
        for blk in 0..16 {
            let bx = BLK_X[blk];
            let by = BLK_Y[blk];
            let po = by * 64 + bx * 4;
            dequant_idct4_add::<16>(
                &ac_levels[blk],
                ac_nz[blk],
                qt,
                Some(dcs[by * 4 + bx]),
                &pred_y[po..],
                &mut rec_y[po..],
                16,
            );
        }
        self.write_src_to_recon_y(mb_x, mb_y, &rec_y);
        let chroma = self.code_chroma_intra(mb_x, mb_y, qt_c);
        self.write_chroma_to_recon(mb_x, mb_y, &chroma.rec_u, &chroma.rec_v);

        let mbi = mb_y * self.w_mbs + mb_x;
        let cbp_luma = if any_ac { 15u8 } else { 0u8 };
        let mb_type_i =
            1 + u32::from(mode) + 4 * u32::from(chroma.cbp_chroma) + if any_ac { 12 } else { 0 };
        let qp = i32::from(qt.qp);
        let qp_delta = qp - prev_qp;
        let mut nz_mask = 0u16;

        if self.use_cabac {
            if is_p_slice {
                self.cabac.write_p_mb_type(self.bw.buf_mut(), mb_type_i + 5);
            } else {
                let left_i16 = mb_x > 0 && self.mb_is_i16[mbi - 1];
                let top_i16 = mb_y > 0 && self.mb_is_i16[mbi - self.w_mbs];
                self.cabac.write_intra_mb_type(
                    self.bw.buf_mut(),
                    left_i16,
                    top_i16,
                    true,
                    mb_type_i,
                );
            }
            let left_cm = if mb_x > 0 {
                self.mb_chroma_mode[mbi - 1]
            } else {
                0
            };
            let top_cm = if mb_y > 0 {
                self.mb_chroma_mode[mbi - self.w_mbs]
            } else {
                0
            };
            self.cabac
                .write_chroma_mode(self.bw.buf_mut(), left_cm, top_cm, chroma.mode);
            self.cabac
                .write_mb_qp_delta(self.bw.buf_mut(), self.last_qp_delta_nz, qp_delta);
            self.last_qp_delta_nz = qp_delta != 0;

            // Intra16x16DCLevel (cat = 0).
            let dc_left = if mb_x > 0 {
                (self.mb_cbp[mbi - 1] >> 8) & 1 != 0
            } else {
                true
            };
            let dc_top = if mb_y > 0 {
                (self.mb_cbp[mbi - self.w_mbs] >> 8) & 1 != 0
            } else {
                true
            };
            let tc_dc = self.cabac.write_residual_block(
                self.bw.buf_mut(),
                0,
                16,
                dc_left,
                dc_top,
                &dc_levels,
                dc_nz,
            );
            self.mb_cbp[mbi] = (u16::from(cbp_luma))
                | (u16::from(chroma.cbp_chroma) << 4)
                | (u16::from(tc_dc != 0) << 8);

            if cbp_luma != 0 {
                let ls = self.w_mbs * 4;
                for blk in 0..16 {
                    let bx = BLK_X[blk];
                    let by = BLK_Y[blk];
                    let (left, top) = self.cabac_luma_nz_neighbors(mb_x, mb_y, bx, by, true);
                    let tc = self.cabac.write_residual_block(
                        self.bw.buf_mut(),
                        1,
                        15,
                        left,
                        top,
                        &ac_levels[blk],
                        ac_nz[blk],
                    );
                    self.nc_luma[(mb_y * 4 + by) * ls + mb_x * 4 + bx] = tc;
                    if tc != 0 {
                        nz_mask |= 1 << (by * 4 + bx);
                    }
                }
            }
            self.emit_chroma_residuals(mb_x, mb_y, &chroma, true);
            self.mb_chroma_mode[mbi] = chroma.mode;
            self.mb_is_i16[mbi] = true;
            self.mb_is_8x8[mbi] = false;
            self.mb_mvd[mbi] = [(0, 0); 4];
        } else {
            self.bw
                .ue(if is_p_slice { mb_type_i + 5 } else { mb_type_i });
            self.bw.ue(u32::from(chroma.mode));
            // Intra_16x16 always codes mb_qp_delta.
            self.bw.se(qp_delta);

            // Intra16x16DCLevel: nC = top-left luma 4x4 block (0, 0).
            let nc_dc = self.get_nc_luma(mb_x, mb_y, 0, 0);
            if dc_nz == 0 {
                encode_empty_block(&mut self.bw, nc_dc);
            } else {
                encode_block(&mut self.bw, &dc_levels, 16, nc_dc);
            }

            if cbp_luma != 0 {
                let ls = self.w_mbs * 4;
                for blk in 0..16 {
                    let bx = BLK_X[blk];
                    let by = BLK_Y[blk];
                    let nc = self.get_nc_luma(mb_x, mb_y, bx, by);
                    let tc = if ac_nz[blk] == 0 {
                        encode_empty_block(&mut self.bw, nc);
                        0
                    } else {
                        encode_block(&mut self.bw, &ac_levels[blk], 15, nc)
                    };
                    self.nc_luma[(mb_y * 4 + by) * ls + mb_x * 4 + bx] = tc;
                    if tc != 0 {
                        nz_mask |= 1 << (by * 4 + bx);
                    }
                }
            }
            self.emit_chroma_residuals(mb_x, mb_y, &chroma, true);
        }

        self.cur_is_intra[mbi] = true;
        self.cur_mvs[mbi] = [(0, 0); 4];
        self.i4_modes[mbi] = [2u8; 16];
        self.deblock_grid[mbi] = MbDeblock {
            is_intra: true,
            is_8x8dct: false,
            qp: qt.qp,
            nz_luma: nz_mask,
            mvs: [(0, 0); 4],
        };
        qp
    }

    /// Analyze an `I_4x4` macroblock (leaving reconstruction in `self.recon`
    /// only if we commit it — or we evaluate directly in `self.recon` and return
    /// the coded syntax + cost). Returns `(modes, levels, nz, cbp_luma, total_cost)`.
    fn try_i4(
        &mut self,
        mb_x: usize,
        mb_y: usize,
        qt: &QuantTable,
        lambda_mode: u32,
    ) -> ([u8; 16], [[i16; 16]; 16], [u8; 16], u8, u32) {
        let ys_s = self.src.y_stride;
        let yo_s = self.src.y_origin();
        let ys_r = self.recon.y_stride;
        let yo_r = self.recon.y_origin();
        let mut modes = [2u8; 16];
        let mut levels = [[0i16; 16]; 16];
        let mut nzs = [0u8; 16];
        let mut cbp_luma = 0u8;
        let mut total_cost = 0u32;
        let mut pred = [0u8; 16];
        let mut best_pred = [0u8; 16];

        for blk in 0..16 {
            let bx = BLK_X[blk];
            let by = BLK_Y[blk];
            let so = yo_s + (mb_y * 16 + by * 4) * ys_s + mb_x * 16 + bx * 4;
            let ro = yo_r + (mb_y * 16 + by * 4) * ys_r + mb_x * 16 + bx * 4;
            let edge = Intra4Edge::gather(&self.recon.y, ys_r, yo_r, mb_x, mb_y, self.w_mbs, blk);
            let mpm = self.i4_neighbor_mode(&modes, mb_x, mb_y, bx, by);
            let mut best_mode = 2u8;
            let mut best_c = u32::MAX;
            for mode in 0..9u8 {
                if !edge.allows(mode) {
                    continue;
                }
                edge.predict(mode, &mut pred);
                let dist = satd_4x4(&self.src.y[so..], ys_s, &pred, 4);
                let bits = if mode == mpm { 1 } else { 4 };
                let c = dist + ((lambda_mode * bits) >> 4);
                if c < best_c {
                    best_c = c;
                    best_mode = mode;
                    best_pred = pred;
                }
            }
            modes[by * 4 + bx] = best_mode;
            total_cost += best_c;
            let w = fdct4_diff::<4>(&self.src.y[so..], ys_s, &best_pred);
            let nz = quant_4x4::<true, 0>(&w, qt, &mut levels[blk]);
            nzs[blk] = nz;
            if nz != 0 {
                cbp_luma |= 1 << (blk >> 2);
            }
            dequant_idct4_add::<4>(
                &levels[blk],
                nz,
                qt,
                None,
                &best_pred,
                &mut self.recon.y[ro..],
                ys_r,
            );
        }
        (modes, levels, nzs, cbp_luma, total_cost)
    }

    #[allow(clippy::too_many_arguments)]
    fn write_i4(
        &mut self,
        mb_x: usize,
        mb_y: usize,
        modes: &[u8; 16],
        levels: &[[i16; 16]; 16],
        nzs: &[u8; 16],
        cbp_luma: u8,
        qt: &QuantTable,
        qt_c: &QuantTable,
        is_p_slice: bool,
        prev_qp: i32,
    ) -> i32 {
        let mbi = mb_y * self.w_mbs + mb_x;
        let chroma = self.code_chroma_intra(mb_x, mb_y, qt_c);
        self.write_chroma_to_recon(mb_x, mb_y, &chroma.rec_u, &chroma.rec_v);

        let mut nz_mask = 0u16;
        let ls = self.w_mbs * 4;
        let new_qp = if self.use_cabac {
            if is_p_slice {
                self.cabac.write_p_mb_type(self.bw.buf_mut(), 5);
            } else {
                let left_i16 = mb_x > 0 && self.mb_is_i16[mbi - 1];
                let top_i16 = mb_y > 0 && self.mb_is_i16[mbi - self.w_mbs];
                self.cabac
                    .write_intra_mb_type(self.bw.buf_mut(), left_i16, top_i16, true, 0);
            }
            // High Profile: I_NxN always signals `transform_size_8x8_flag` before pred modes.
            let (l8, t8) = self.cabac_8x8_neighbors(mb_x, mb_y);
            self.cabac
                .write_transform_size_8x8(self.bw.buf_mut(), l8, t8, false);
            self.mb_is_8x8[mbi] = false;
            for blk in 0..16 {
                let bx = BLK_X[blk];
                let by = BLK_Y[blk];
                let mpm = self.i4_neighbor_mode(modes, mb_x, mb_y, bx, by);
                let mode = modes[by * 4 + bx];
                self.cabac.write_i4x4_mode(self.bw.buf_mut(), mpm, mode);
            }
            let left_cm = if mb_x > 0 {
                self.mb_chroma_mode[mbi - 1]
            } else {
                0
            };
            let top_cm = if mb_y > 0 {
                self.mb_chroma_mode[mbi - self.w_mbs]
            } else {
                0
            };
            self.cabac
                .write_chroma_mode(self.bw.buf_mut(), left_cm, top_cm, chroma.mode);

            let (ll, tl, lc, tc_c) = self.cabac_cbp_neighbors(mb_x, mb_y);
            self.cabac.write_cbp(
                self.bw.buf_mut(),
                ll,
                tl,
                lc,
                tc_c,
                cbp_luma,
                chroma.cbp_chroma,
            );
            self.mb_cbp[mbi] = u16::from(cbp_luma) | (u16::from(chroma.cbp_chroma) << 4);

            let new_qp = if cbp_luma != 0 || chroma.cbp_chroma != 0 {
                let qp = i32::from(qt.qp);
                let delta = qp - prev_qp;
                self.cabac
                    .write_mb_qp_delta(self.bw.buf_mut(), self.last_qp_delta_nz, delta);
                self.last_qp_delta_nz = delta != 0;
                qp
            } else {
                self.last_qp_delta_nz = false;
                prev_qp
            };

            for blk8 in 0..4 {
                if (cbp_luma >> blk8) & 1 != 0 {
                    for sub in 0..4 {
                        let blk = blk8 * 4 + sub;
                        let bx = BLK_X[blk];
                        let by = BLK_Y[blk];
                        let (left, top) = self.cabac_luma_nz_neighbors(mb_x, mb_y, bx, by, true);
                        let tc = self.cabac.write_residual_block(
                            self.bw.buf_mut(),
                            2,
                            16,
                            left,
                            top,
                            &levels[blk],
                            nzs[blk],
                        );
                        self.nc_luma[(mb_y * 4 + by) * ls + mb_x * 4 + bx] = tc;
                        if tc != 0 {
                            nz_mask |= 1 << (by * 4 + bx);
                        }
                    }
                }
            }
            self.emit_chroma_residuals(mb_x, mb_y, &chroma, true);
            self.mb_chroma_mode[mbi] = chroma.mode;
            self.mb_is_i16[mbi] = false;
            self.mb_mvd[mbi] = [(0, 0); 4];
            new_qp
        } else {
            self.bw.ue(if is_p_slice { 5 } else { 0 }); // I_NxN (I_4x4)
            for blk in 0..16 {
                let bx = BLK_X[blk];
                let by = BLK_Y[blk];
                let mpm = self.i4_neighbor_mode(modes, mb_x, mb_y, bx, by);
                let mode = modes[by * 4 + bx];
                if mode == mpm {
                    self.bw.write_bit(true);
                } else {
                    self.bw.write_bit(false);
                    let rem = if mode < mpm { mode } else { mode - 1 };
                    self.bw.write_bits(u32::from(rem), 3);
                }
            }
            self.bw.ue(u32::from(chroma.mode));
            let cbp = ((chroma.cbp_chroma as usize) << 4) | (cbp_luma as usize);
            self.bw.ue(u32::from(ME_INTRA_CBP[cbp]));

            let new_qp = if cbp_luma != 0 || chroma.cbp_chroma != 0 {
                let qp = i32::from(qt.qp);
                self.bw.se(qp - prev_qp);
                qp
            } else {
                prev_qp
            };

            for blk8 in 0..4 {
                if (cbp_luma >> blk8) & 1 != 0 {
                    for sub in 0..4 {
                        let blk = blk8 * 4 + sub;
                        let bx = BLK_X[blk];
                        let by = BLK_Y[blk];
                        let nc = self.get_nc_luma(mb_x, mb_y, bx, by);
                        let tc = if nzs[blk] == 0 {
                            encode_empty_block(&mut self.bw, nc);
                            0
                        } else {
                            encode_block(&mut self.bw, &levels[blk], 16, nc)
                        };
                        self.nc_luma[(mb_y * 4 + by) * ls + mb_x * 4 + bx] = tc;
                        if tc != 0 {
                            nz_mask |= 1 << (by * 4 + bx);
                        }
                    }
                }
            }
            self.emit_chroma_residuals(mb_x, mb_y, &chroma, true);
            new_qp
        };

        self.cur_is_intra[mbi] = true;
        self.cur_mvs[mbi] = [(0, 0); 4];
        self.i4_modes[mbi] = *modes;
        self.deblock_grid[mbi] = MbDeblock {
            is_intra: true,
            is_8x8dct: false,
            qp: new_qp as u8,
            nz_luma: nz_mask,
            mvs: [(0, 0); 4],
        };
        new_qp
    }

    /// Estimate frame mean `log2(256 * var)` over non-flat MBs on a 1-in-4 grid
    /// so variance-based AQ is truly zero-mean (unaffected by black bars/flat borders).
    fn frame_mean_log2_var(&self) -> i32 {
        let ys = self.src.y_stride;
        let yo = self.src.y_origin();
        let mut sum = 0u64;
        let mut count = 0u64;
        for mb_y in (0..self.h_mbs).step_by(2) {
            for mb_x in (0..self.w_mbs).step_by(2) {
                let off = yo + mb_y * 16 * ys + mb_x * 16;
                let v = var_16x16(&self.src.y[off..], ys);
                if v >= 256 {
                    sum += u64::from(31 - v.leading_zeros());
                    count += 1;
                }
            }
        }
        (sum + count / 2)
            .checked_div(count)
            .map_or(15, |v| v as i32)
    }

    /// Encode an all-intra IDR slice.
    fn encode_i_slice(&mut self, qt: &QuantTable, _qt_c: &QuantTable) {
        let base_qp = i32::from(qt.qp);
        let mean_log2v = self.frame_mean_log2_var();
        let mut prev_qp = base_qp;
        let ys_s = self.src.y_stride;
        let yo_s = self.src.y_origin();
        let ys_r = self.recon.y_stride;
        let yo_r = self.recon.y_origin();

        for mb_y in 0..self.h_mbs {
            for mb_x in 0..self.w_mbs {
                if self.use_cabac {
                    self.cabac_begin_mb(mb_x, mb_y);
                }
                let src_y_off = yo_s + mb_y * 16 * ys_s + mb_x * 16;
                let mb_qp = (base_qp
                    + aq_qp_offset(var_16x16(&self.src.y[src_y_off..], ys_s), mean_log2v))
                .clamp(1, 51) as usize;
                let mb_qt = &QUANT_TABLES[mb_qp];
                let mb_qt_c = self.chroma_qt(mb_qp);
                let lambda_mode = lambda_sad16(mb_qt.qp);
                let i4_bias = (lambda_mode * 12) >> 4;

                let edge16 = Intra16Edge::gather(&self.recon.y, ys_r, yo_r, mb_x, mb_y);
                let (i16_mode, i16_cost, i16_pred) = self.choose_i16_mode(&edge16, mb_x, mb_y);

                // Always evaluate I_4x4 in I-slices for crisp edges and high PSNR.
                let (modes, levels, nzs, cbp_luma, i4_cost) =
                    self.try_i4(mb_x, mb_y, mb_qt, lambda_mode);
                if i4_cost + i4_bias < i16_cost {
                    // I_4x4 reconstruction is already written in self.recon.y.
                    prev_qp = self.write_i4(
                        mb_x, mb_y, &modes, &levels, &nzs, cbp_luma, mb_qt, mb_qt_c, false, prev_qp,
                    );
                } else {
                    prev_qp = self.encode_and_write_i16(
                        mb_x, mb_y, i16_mode, &i16_pred, mb_qt, mb_qt_c, false, prev_qp,
                    );
                }
            }
        }
    }

    /// Encode a P slice using fast early P_Skip, Hex/Dia/Subpel ME, and
    /// conditional Intra_16x16 / Intra_4x4 fallback.
    fn encode_p_slice(&mut self, qt: &QuantTable, qt_c: &QuantTable) -> f64 {
        let mean_log2v = self.frame_mean_log2_var();
        let qt8_frame = &QUANT_TABLES_8[usize::from(qt.qp)];
        let mut prev_qp = i32::from(qt.qp);
        let mut skip_run = 0u32;
        let lambda16 = lambda_sad16(qt.qp);
        let (max_pel_x, max_pel_y) = self.mv_limit();
        let search_cfg = SearchConfig {
            max_pel_x,
            max_pel_y,
            lambda_mv16: lambda16,
            speed: self.speed,
        };
        let skip_sad_thresh = qt.skip_mb_sad_limit;
        let luma_guaranteed_zero = qt.mb_zero_sad_thresh;
        let chroma_guaranteed_zero = qt_c.mb_zero_sad_thresh;
        let chroma_skip_thresh = (u32::from(qt_c.zero_thresh_inter[0]) * 6).max(64);
        let ys_s = self.src.y_stride;
        let yo_s = self.src.y_origin();
        let cs_s = self.src.c_stride;
        let co_s = self.src.c_origin();
        let ys_r = self.recon.y_stride;
        let yo_r = self.recon.y_origin();
        let mut sad_sum = 0u64;
        let mut pred_y = [0u8; 256];
        let mut pred_u = [0u8; 64];
        let mut pred_v = [0u8; 64];
        let mut rec_y = [0u8; 256];
        let mut rec_u = [0u8; 64];
        let mut rec_v = [0u8; 64];

        for mb_y in 0..self.h_mbs {
            for mb_x in 0..self.w_mbs {
                if self.use_cabac {
                    self.cabac_begin_mb(mb_x, mb_y);
                }
                let mbi = mb_y * self.w_mbs + mb_x;
                let mb_x_px = mb_x * 16;
                let mb_y_px = mb_y * 16;
                let src_y_off = yo_s + mb_y_px * ys_s + mb_x_px;
                let (mvp, pskip_mv) = self.predict_mv_and_skip(mb_x, mb_y);

                // ---- Step 1: Fast early P_Skip check ----
                let skip_sad = self.ref_pic.sad_luma_16x16(
                    &self.src.y[src_y_off..],
                    ys_s,
                    (mb_x_px as i32) * 4 + i32::from(pskip_mv.0),
                    (mb_y_px as i32) * 4 + i32::from(pskip_mv.1),
                    skip_sad_thresh,
                );
                if skip_sad <= skip_sad_thresh {
                    self.ref_pic.predict_luma_16x16(
                        (mb_x_px as i32) * 4 + i32::from(pskip_mv.0),
                        (mb_y_px as i32) * 4 + i32::from(pskip_mv.1),
                        &mut pred_y,
                    );
                    let mut all_zero = true;
                    if skip_sad > luma_guaranteed_zero {
                        let src_y = &self.src.y[src_y_off..];
                        if self.use_cabac {
                            let mut lv8 = [0i16; 64];
                            for i8x8 in 0..4 {
                                let qx = i8x8 & 1;
                                let qy = i8x8 >> 1;
                                let so = qy * 8 * ys_s + qx * 8;
                                let po = qy * 128 + qx * 8;
                                let w8 = fdct8_diff::<16>(&src_y[so..], ys_s, &pred_y[po..]);
                                let (nz8, _, _) = quant_8x8_inter(&w8, qt8_frame, &mut lv8);
                                if nz8 != 0 && decimate_score64(&lv8, nz8) >= 4 {
                                    all_zero = false;
                                    break;
                                }
                            }
                        } else {
                            'luma_check: for blk in 0..16 {
                                let bx = BLK_X[blk];
                                let by = BLK_Y[blk];
                                let so = by * 4 * ys_s + bx * 4;
                                let po = by * 64 + bx * 4;
                                let w = fdct4_diff::<16>(&src_y[so..], ys_s, &pred_y[po..]);
                                if quant_4x4_any_nonzero_inter(&w, qt) {
                                    all_zero = false;
                                    break 'luma_check;
                                }
                            }
                        }
                    }
                    if all_zero {
                        self.ref_pic.predict_chroma_8x8(
                            false,
                            mb_x * 8,
                            mb_y * 8,
                            pskip_mv.0,
                            pskip_mv.1,
                            &mut pred_u,
                        );
                        self.ref_pic.predict_chroma_8x8(
                            true,
                            mb_x * 8,
                            mb_y * 8,
                            pskip_mv.0,
                            pskip_mv.1,
                            &mut pred_v,
                        );
                        let src_u = &self.src.u[co_s + mb_y * 8 * cs_s + mb_x * 8..];
                        let src_v = &self.src.v[co_s + mb_y * 8 * cs_s + mb_x * 8..];
                        let csad =
                            sad_8x8(src_u, cs_s, &pred_u, 8) + sad_8x8(src_v, cs_s, &pred_v, 8);
                        if csad <= chroma_skip_thresh {
                            let mut chroma_zero = true;
                            if csad > chroma_guaranteed_zero {
                                for (sp, pr) in [(src_u, &pred_u), (src_v, &pred_v)] {
                                    let mut dcs = [0i32; 4];
                                    for (b, dc_slot) in dcs.iter_mut().enumerate() {
                                        let cx = b & 1;
                                        let cy = b >> 1;
                                        let w = fdct4_diff::<8>(
                                            &sp[cy * 4 * cs_s + cx * 4..],
                                            cs_s,
                                            &pr[cy * 32 + cx * 4..],
                                        );
                                        *dc_slot = i32::from(w[0]);
                                        if quant_4x4_ac_any_nonzero(&w, qt_c, false) {
                                            chroma_zero = false;
                                            break;
                                        }
                                    }
                                    if !chroma_zero {
                                        break;
                                    }
                                    let had = hadamard2_fwd(&dcs);
                                    let mut dtmp = [0i16; 4];
                                    if quant_chroma_dc(&had, qt_c, false, &mut dtmp) != 0 {
                                        chroma_zero = false;
                                        break;
                                    }
                                }
                            }
                            if chroma_zero {
                                self.write_src_to_recon_y(mb_x, mb_y, &pred_y);
                                self.write_chroma_to_recon(mb_x, mb_y, &pred_u, &pred_v);
                                self.cur_is_intra[mbi] = false;
                                self.cur_mvs[mbi] = [pskip_mv; 4];
                                self.i4_modes[mbi] = [2u8; 16];
                                self.deblock_grid[mbi] = MbDeblock {
                                    is_intra: false,
                                    is_8x8dct: false,
                                    qp: prev_qp as u8,
                                    nz_luma: 0,
                                    mvs: [pskip_mv; 4],
                                };
                                if self.use_cabac {
                                    self.cabac_write_p_skip(mb_x, mb_y, true);
                                    self.mb_cbp[mbi] = 0;
                                    self.mb_chroma_mode[mbi] = 0;
                                    self.mb_is_i16[mbi] = false;
                                    self.mb_is_8x8[mbi] = false;
                                    self.mb_mvd[mbi] = [(0, 0); 4];
                                    self.last_qp_delta_nz = false;
                                } else {
                                    skip_run += 1;
                                }
                                sad_sum += u64::from(skip_sad);
                                continue;
                            }
                        }
                    }
                }

                // ---- Step 2: Motion search (16x16 + SAD-gated 16x8 / 8x16) ----
                let mut cands = [(0i16, 0i16); 5];
                let mut nc = 0usize;
                let mut push_cand = |mv: (i16, i16)| {
                    if nc < cands.len() && mv != (0, 0) && !cands[..nc].contains(&mv) {
                        cands[nc] = mv;
                        nc += 1;
                    }
                };
                push_cand(pskip_mv);
                if mb_x > 0 && !self.cur_is_intra[mbi - 1] {
                    push_cand(self.cur_mvs[mbi - 1][1]);
                }
                if mb_y > 0 && !self.cur_is_intra[mbi - self.w_mbs] {
                    push_cand(self.cur_mvs[mbi - self.w_mbs][2]);
                }
                if mb_y > 0 && mb_x + 1 < self.w_mbs && !self.cur_is_intra[mbi - self.w_mbs + 1] {
                    push_cand(self.cur_mvs[mbi - self.w_mbs + 1][2]);
                }
                push_cand(self.prev_mvs[mbi][0]);

                let me = search_16x16(
                    &self.src.y[src_y_off..],
                    ys_s,
                    &self.ref_pic,
                    mb_x_px,
                    mb_y_px,
                    mvp,
                    &cands[..nc],
                    &search_cfg,
                );
                let mv16 = (me.mv_x, me.mv_y);
                let mut best_part_mode = 0u8; // 0 = 16x16, 1 = 16x8, 2 = 8x16, 3 = P_8x8
                let mut best_mvs = [mv16; 4];
                let mut best_mvps = [mvp; 4];
                let mut best_sad = me.sad;
                let mut inter_cost = me.sad
                    + ((lambda16
                        * (2 + se_bits(i32::from(mv16.0) - i32::from(mvp.0))
                            + se_bits(i32::from(mv16.1) - i32::from(mvp.1))))
                        >> 4);

                // Fast SAD-gated 16x8, 8x16, and P_8x8 split search when 16x16 residual is high.
                let split_thresh = 440 + u32::from(qt.qp) * 18;
                if me.sad > split_thresh {
                    let split_hyst = (lambda16 * 3) >> 4;
                    let part_overhead = (lambda16 * 5) >> 4;

                    // Try P_L0_L0_16x8 (top + bottom), early-aborting bottom if top alone exceeds budget.
                    let mvp_t = self.predict_mv_16x8_part0(mb_x, mb_y);
                    let mut tcands = [mv16, mvp, (0, 0)];
                    let mut ntc = 2usize;
                    if mb_y > 0 && !self.cur_is_intra[mbi - self.w_mbs] {
                        tcands[2] = self.cur_mvs[mbi - self.w_mbs][2];
                        ntc = 3;
                    }
                    let me_t = search_part::<16, 8>(
                        &self.src.y[src_y_off..],
                        ys_s,
                        &self.ref_pic,
                        mb_x_px,
                        mb_y_px,
                        mvp_t,
                        &tcands[..ntc],
                        &search_cfg,
                    );
                    let mv_t = (me_t.mv_x, me_t.mv_y);
                    let bits_t = se_bits(i32::from(mv_t.0) - i32::from(mvp_t.0))
                        + se_bits(i32::from(mv_t.1) - i32::from(mvp_t.1));
                    let cost_t = me_t.sad + part_overhead + ((lambda16 * bits_t) >> 4);
                    if cost_t + split_hyst < inter_cost {
                        let mvp_b = self.predict_mv_16x8_part1(mb_x, mb_y, mv_t);
                        let mut bcands = [mv16, mv_t, (0, 0)];
                        let mut nbc = 2usize;
                        if mb_x > 0 && !self.cur_is_intra[mbi - 1] {
                            bcands[2] = self.cur_mvs[mbi - 1][3];
                            nbc = 3;
                        }
                        let me_b = search_part::<16, 8>(
                            &self.src.y[src_y_off + 8 * ys_s..],
                            ys_s,
                            &self.ref_pic,
                            mb_x_px,
                            mb_y_px + 8,
                            mvp_b,
                            &bcands[..nbc],
                            &search_cfg,
                        );
                        let mv_b = (me_b.mv_x, me_b.mv_y);
                        if mv_t != mv_b {
                            let bits_16x8 = bits_t
                                + se_bits(i32::from(mv_b.0) - i32::from(mvp_b.0))
                                + se_bits(i32::from(mv_b.1) - i32::from(mvp_b.1));
                            let cost_16x8 =
                                me_t.sad + me_b.sad + part_overhead + ((lambda16 * bits_16x8) >> 4);
                            if cost_16x8 + split_hyst < inter_cost {
                                inter_cost = cost_16x8;
                                best_sad = me_t.sad + me_b.sad;
                                best_part_mode = 1;
                                best_mvs = [mv_t, mv_t, mv_b, mv_b];
                                best_mvps = [mvp_t, mvp_t, mvp_b, mvp_b];
                            }
                        }
                    }

                    // Try P_L0_L0_8x16 (left + right), early-aborting right if left alone exceeds budget.
                    let mvp_l = self.predict_mv_8x16_part0(mb_x, mb_y);
                    let mut lcands = [mv16, mvp, (0, 0)];
                    let mut nlc = 2usize;
                    if mb_x > 0 && !self.cur_is_intra[mbi - 1] {
                        lcands[2] = self.cur_mvs[mbi - 1][1];
                        nlc = 3;
                    }
                    let me_l = search_part::<8, 16>(
                        &self.src.y[src_y_off..],
                        ys_s,
                        &self.ref_pic,
                        mb_x_px,
                        mb_y_px,
                        mvp_l,
                        &lcands[..nlc],
                        &search_cfg,
                    );
                    let mv_l = (me_l.mv_x, me_l.mv_y);
                    let bits_l = se_bits(i32::from(mv_l.0) - i32::from(mvp_l.0))
                        + se_bits(i32::from(mv_l.1) - i32::from(mvp_l.1));
                    let cost_l = me_l.sad + part_overhead + ((lambda16 * bits_l) >> 4);
                    if cost_l + split_hyst < inter_cost {
                        let mvp_r = self.predict_mv_8x16_part1(mb_x, mb_y, mv_l);
                        let mut rcands = [mv16, mv_l, (0, 0)];
                        let mut nrc = 2usize;
                        if mb_y > 0 && !self.cur_is_intra[mbi - self.w_mbs] {
                            rcands[2] = self.cur_mvs[mbi - self.w_mbs][3];
                            nrc = 3;
                        }
                        let me_r = search_part::<8, 16>(
                            &self.src.y[src_y_off + 8..],
                            ys_s,
                            &self.ref_pic,
                            mb_x_px + 8,
                            mb_y_px,
                            mvp_r,
                            &rcands[..nrc],
                            &search_cfg,
                        );
                        let mv_r = (me_r.mv_x, me_r.mv_y);
                        if mv_l != mv_r {
                            let bits_8x16 = bits_l
                                + se_bits(i32::from(mv_r.0) - i32::from(mvp_r.0))
                                + se_bits(i32::from(mv_r.1) - i32::from(mvp_r.1));
                            let cost_8x16 =
                                me_l.sad + me_r.sad + part_overhead + ((lambda16 * bits_8x16) >> 4);
                            if cost_8x16 + split_hyst < inter_cost {
                                inter_cost = cost_8x16;
                                best_sad = me_l.sad + me_r.sad;
                                best_part_mode = 2;
                                best_mvs = [mv_l, mv_r, mv_l, mv_r];
                                best_mvps = [mvp_l, mvp_r, mvp_l, mvp_r];
                            }
                        }
                    }

                    // Try P_8x8 (four 8x8 sub-MBs) on high-residual MBs with early abort.
                    let p8_thresh = 500 + u32::from(qt.qp) * 18;
                    if best_sad > p8_thresh {
                        let p8_overhead = (lambda16 * 10) >> 4;
                        let mut mvs8 = [mv16; 4];
                        let mut mvps8 = [mvp; 4];
                        let mut sad8 = 0u32;
                        let mut bits8 = 0u32;
                        let mut ok = true;
                        for q in 0..4 {
                            let qx = q & 1;
                            let qy = q >> 1;
                            let mvp_q = self.predict_mv_8x8(mb_x, mb_y, q, &mvs8);
                            mvps8[q] = mvp_q;
                            let qcands = [best_mvs[q], mv16, mvp_q];
                            let me_q = search_part::<8, 8>(
                                &self.src.y[src_y_off + qy * 8 * ys_s + qx * 8..],
                                ys_s,
                                &self.ref_pic,
                                mb_x_px + qx * 8,
                                mb_y_px + qy * 8,
                                mvp_q,
                                &qcands,
                                &search_cfg,
                            );
                            let mv_q = (me_q.mv_x, me_q.mv_y);
                            mvs8[q] = mv_q;
                            sad8 += me_q.sad;
                            bits8 += se_bits(i32::from(mv_q.0) - i32::from(mvp_q.0))
                                + se_bits(i32::from(mv_q.1) - i32::from(mvp_q.1));
                            let partial_cost = sad8 + p8_overhead + ((lambda16 * bits8) >> 4);
                            if partial_cost + split_hyst >= inter_cost {
                                ok = false;
                                break;
                            }
                        }
                        if ok {
                            let cost_8x8 = sad8 + p8_overhead + ((lambda16 * bits8) >> 4);
                            if cost_8x8 + split_hyst < inter_cost {
                                inter_cost = cost_8x8;
                                best_sad = sad8;
                                best_part_mode = 3;
                                best_mvs = mvs8;
                                best_mvps = mvps8;
                            }
                        }
                    }
                }
                sad_sum += u64::from(best_sad);

                // Per-MB variance-based AQ (`mb_qp_delta` in `-1..=+2` around frame QP).
                let mb_qp = (i32::from(qt.qp)
                    + aq_qp_offset(var_16x16(&self.src.y[src_y_off..], ys_s), mean_log2v))
                .clamp(1, 51) as usize;
                let mb_qt = &QUANT_TABLES[mb_qp];
                let mb_qt_c = self.chroma_qt(mb_qp);
                let mb_qt8 = &QUANT_TABLES_8[mb_qp];

                // ---- Step 3a: Compute Inter MC (luma + chroma, reused in Step 4) ----
                let qx0 = (mb_x_px as i32) * 4;
                let qy0 = (mb_y_px as i32) * 4;
                let cx = mb_x * 8;
                let cy = mb_y * 8;
                match best_part_mode {
                    0 => {
                        self.ref_pic.predict_luma_16x16(
                            qx0 + i32::from(best_mvs[0].0),
                            qy0 + i32::from(best_mvs[0].1),
                            &mut pred_y,
                        );
                        self.ref_pic.predict_chroma_8x8(
                            false,
                            cx,
                            cy,
                            best_mvs[0].0,
                            best_mvs[0].1,
                            &mut pred_u,
                        );
                        self.ref_pic.predict_chroma_8x8(
                            true,
                            cx,
                            cy,
                            best_mvs[0].0,
                            best_mvs[0].1,
                            &mut pred_v,
                        );
                    }
                    1 => {
                        // P_L0_L0_16x8: top (0..8) + bottom (8..16).
                        self.ref_pic.predict_luma_16x8(
                            qx0 + i32::from(best_mvs[0].0),
                            qy0 + i32::from(best_mvs[0].1),
                            &mut pred_y[0..],
                        );
                        self.ref_pic.predict_luma_16x8(
                            qx0 + i32::from(best_mvs[2].0),
                            qy0 + 32 + i32::from(best_mvs[2].1),
                            &mut pred_y[128..],
                        );
                        self.ref_pic.predict_chroma_rect(
                            false,
                            cx,
                            cy,
                            8,
                            4,
                            best_mvs[0].0,
                            best_mvs[0].1,
                            &mut pred_u[0..],
                        );
                        self.ref_pic.predict_chroma_rect(
                            false,
                            cx,
                            cy + 4,
                            8,
                            4,
                            best_mvs[2].0,
                            best_mvs[2].1,
                            &mut pred_u[32..],
                        );
                        self.ref_pic.predict_chroma_rect(
                            true,
                            cx,
                            cy,
                            8,
                            4,
                            best_mvs[0].0,
                            best_mvs[0].1,
                            &mut pred_v[0..],
                        );
                        self.ref_pic.predict_chroma_rect(
                            true,
                            cx,
                            cy + 4,
                            8,
                            4,
                            best_mvs[2].0,
                            best_mvs[2].1,
                            &mut pred_v[32..],
                        );
                    }
                    2 => {
                        // P_L0_L0_8x16: left (0..8) + right (8..16).
                        self.ref_pic.predict_luma_8x16(
                            qx0 + i32::from(best_mvs[0].0),
                            qy0 + i32::from(best_mvs[0].1),
                            &mut pred_y[0..],
                            16,
                        );
                        self.ref_pic.predict_luma_8x16(
                            qx0 + 32 + i32::from(best_mvs[1].0),
                            qy0 + i32::from(best_mvs[1].1),
                            &mut pred_y[8..],
                            16,
                        );
                        self.ref_pic.predict_chroma_rect(
                            false,
                            cx,
                            cy,
                            4,
                            8,
                            best_mvs[0].0,
                            best_mvs[0].1,
                            &mut pred_u[0..],
                        );
                        self.ref_pic.predict_chroma_rect(
                            false,
                            cx + 4,
                            cy,
                            4,
                            8,
                            best_mvs[1].0,
                            best_mvs[1].1,
                            &mut pred_u[4..],
                        );
                        self.ref_pic.predict_chroma_rect(
                            true,
                            cx,
                            cy,
                            4,
                            8,
                            best_mvs[0].0,
                            best_mvs[0].1,
                            &mut pred_v[0..],
                        );
                        self.ref_pic.predict_chroma_rect(
                            true,
                            cx + 4,
                            cy,
                            4,
                            8,
                            best_mvs[1].0,
                            best_mvs[1].1,
                            &mut pred_v[4..],
                        );
                    }
                    _ => {
                        // P_8x8: four 8x8 quadrants.
                        for (q, &mv) in best_mvs.iter().enumerate() {
                            let qx = q & 1;
                            let qy = q >> 1;
                            self.ref_pic.predict_luma_8x8(
                                qx0 + (qx as i32) * 32 + i32::from(mv.0),
                                qy0 + (qy as i32) * 32 + i32::from(mv.1),
                                &mut pred_y[qy * 128 + qx * 8..],
                                16,
                            );
                            self.ref_pic.predict_chroma_rect(
                                false,
                                cx + qx * 4,
                                cy + qy * 4,
                                4,
                                4,
                                mv.0,
                                mv.1,
                                &mut pred_u[qy * 32 + qx * 4..],
                            );
                            self.ref_pic.predict_chroma_rect(
                                true,
                                cx + qx * 4,
                                cy + qy * 4,
                                4,
                                4,
                                mv.0,
                                mv.1,
                                &mut pred_v[qy * 32 + qx * 4..],
                            );
                        }
                    }
                }

                // ---- Step 3b: Chroma-aware Conditional Intra check (apples-to-apples SATD) ----
                // Include chroma SAD/SATD so color-changing sweeps/wedges (low luma SAD,
                // huge chroma mismatch) cleanly choose Intra_16x16 instead of wasting
                // hundreds of chroma residual bits on a mismatched inter MV.
                let src_u_mb = &self.src.u[co_s + cy * cs_s + cx..];
                let src_v_mb = &self.src.v[co_s + cy * cs_s + cx..];
                let inter_chroma_sad =
                    sad_8x8(src_u_mb, cs_s, &pred_u, 8) + sad_8x8(src_v_mb, cs_s, &pred_v, 8);
                let i16_thresh = 100 + u32::from(mb_qt.qp) * 4;
                if best_sad + inter_chroma_sad > i16_thresh {
                    let inter_luma_satd = satd_16x16(&self.src.y[src_y_off..], ys_s, &pred_y, 16);
                    let inter_chroma_satd =
                        satd_8x8(src_u_mb, cs_s, &pred_u, 8) + satd_8x8(src_v_mb, cs_s, &pred_v, 8);
                    let inter_satd_cost =
                        inter_luma_satd + inter_chroma_satd + inter_cost.saturating_sub(best_sad);
                    let intra_chroma_satd = self.best_intra_chroma_satd(mb_x, mb_y);
                    let edge16 = Intra16Edge::gather(&self.recon.y, ys_r, yo_r, mb_x, mb_y);
                    let (i16_mode, i16_luma_satd, i16_pred) =
                        self.choose_i16_mode(&edge16, mb_x, mb_y);
                    // Account for I_16x16's 4x4 Hadamard DC compression when comparing SATD.
                    let i16_cost = i16_luma_satd + intra_chroma_satd;
                    if i16_cost < inter_satd_cost {
                        if self.use_cabac {
                            self.cabac_write_p_skip(mb_x, mb_y, false);
                        } else {
                            self.bw.ue(skip_run);
                            skip_run = 0;
                        }
                        prev_qp = self.encode_and_write_i16(
                            mb_x, mb_y, i16_mode, &i16_pred, mb_qt, mb_qt_c, true, prev_qp,
                        );
                        continue;
                    }
                    let i4_thresh = 420 + u32::from(mb_qt.qp) * 14;
                    if best_sad > i4_thresh && (self.speed >= 1 || i16_cost < inter_satd_cost + 448)
                    {
                        let (modes, levels, nzs, cbp_luma, i4_luma_cost) =
                            self.try_i4(mb_x, mb_y, mb_qt, lambda16);
                        let i4_bias = (lambda16 * 14) >> 4;
                        if i4_luma_cost + intra_chroma_satd + i4_bias < inter_satd_cost {
                            if self.use_cabac {
                                self.cabac_write_p_skip(mb_x, mb_y, false);
                            } else {
                                self.bw.ue(skip_run);
                                skip_run = 0;
                            }
                            prev_qp = self.write_i4(
                                mb_x, mb_y, &modes, &levels, &nzs, cbp_luma, mb_qt, mb_qt_c, true,
                                prev_qp,
                            );
                            continue;
                        }
                    }
                }

                // ---- Step 4: Transform, quantize, decimate, reconstruct Inter MB ----

                let mut luma_levels = [[0i16; 16]; 16];
                let mut luma_nz = [0u8; 16];
                let mut luma8_levels = [[0i16; 64]; 4];
                let mut luma8_nz = [0u8; 4];
                let mut cbp_luma = 0u8;
                let mut use_8x8 = false;
                let src_y = &self.src.y[src_y_off..];

                if self.use_cabac {
                    // High Profile: evaluate 8x8 transform first (4 blocks); skip
                    // 4x4 trial on zero-CBP or sparse 8x8 MBs where 8x8 dominates.
                    let mut cbp8 = 0u8;
                    let mut total_nz8 = 0u32;
                    let mut bits8 = 1u32; // transform_size_8x8_flag
                    for i8x8 in 0..4 {
                        let qx = i8x8 & 1;
                        let qy = i8x8 >> 1;
                        let so = qy * 8 * ys_s + qx * 8;
                        let po = qy * 128 + qx * 8;
                        let w8 = fdct8_diff::<16>(&src_y[so..], ys_s, &pred_y[po..]);
                        let (mut nz8, last8, _) =
                            quant_8x8_inter(&w8, mb_qt8, &mut luma8_levels[i8x8]);
                        if nz8 != 0 && decimate_score64(&luma8_levels[i8x8], nz8) < 4 {
                            nz8 = 0;
                        }
                        luma8_nz[i8x8] = nz8;
                        if nz8 != 0 {
                            cbp8 |= 1 << i8x8;
                            total_nz8 += u32::from(nz8);
                            let mut lv_bits = 0u32;
                            for &lv in &luma8_levels[i8x8][..=last8] {
                                if lv != 0 {
                                    lv_bits += est_cabac_level_bits(u32::from(lv.unsigned_abs()));
                                }
                            }
                            bits8 += 1 + lv_bits + (last8 as u32).div_ceil(6);
                        }
                    }

                    if cbp8 == 0 {
                        rec_y = pred_y;
                    } else if total_nz8 <= 6 {
                        // Sparse residual: 8x8 avoids per-4x4 coded_block_flag overhead and wins.
                        use_8x8 = true;
                        cbp_luma = cbp8;
                        for i8x8 in 0..4 {
                            let qx = i8x8 & 1;
                            let qy = i8x8 >> 1;
                            let po = qy * 128 + qx * 8;
                            dequant_idct8_add::<16>(
                                &luma8_levels[i8x8],
                                luma8_nz[i8x8],
                                mb_qt8,
                                &pred_y[po..],
                                &mut rec_y[po..],
                                16,
                            );
                        }
                    } else {
                        let lam_rd = lambda_rd(mb_qt.qp);
                        let mut rec_y8 = [0u8; 256];
                        let mut ssd8 = 0u32;
                        for i8x8 in 0..4 {
                            let qx = i8x8 & 1;
                            let qy = i8x8 >> 1;
                            let so = qy * 8 * ys_s + qx * 8;
                            let po = qy * 128 + qx * 8;
                            dequant_idct8_add::<16>(
                                &luma8_levels[i8x8],
                                luma8_nz[i8x8],
                                mb_qt8,
                                &pred_y[po..],
                                &mut rec_y8[po..],
                                16,
                            );
                            ssd8 += ssd_8x8(&src_y[so..], ys_s, &rec_y8[po..], 16);
                        }
                        let rd8 = u64::from(ssd8) + u64::from(lam_rd) * u64::from(bits8);

                        // Compare against 4x4 transform.
                        let mut cbp4 = 0u8;
                        for blk in 0..16 {
                            let bx = BLK_X[blk];
                            let by = BLK_Y[blk];
                            let so = by * 4 * ys_s + bx * 4;
                            let po = by * 64 + bx * 4;
                            let w = fdct4_diff::<16>(&src_y[so..], ys_s, &pred_y[po..]);
                            let nz = quant_4x4::<false, 0>(&w, mb_qt, &mut luma_levels[blk]);
                            luma_nz[blk] = nz;
                            if nz != 0 {
                                cbp4 |= 1 << (blk >> 2);
                            }
                        }
                        for blk8 in 0..4 {
                            if (cbp4 >> blk8) & 1 != 0 {
                                let base = blk8 * 4;
                                let mut score = 0u8;
                                for sub in 0..4 {
                                    score = score.saturating_add(decimate_score(
                                        &luma_levels[base + sub],
                                        16,
                                        luma_nz[base + sub],
                                    ));
                                    if score >= 4 {
                                        break;
                                    }
                                }
                                if score < 4 {
                                    cbp4 &= !(1 << blk8);
                                    luma_nz[base..base + 4].fill(0);
                                }
                            }
                        }

                        let mut bits4 = 1u32;
                        if cbp4 == 0 {
                            rec_y = pred_y;
                        } else {
                            for blk in 0..16 {
                                let bx = BLK_X[blk];
                                let by = BLK_Y[blk];
                                let po = by * 64 + bx * 4;
                                dequant_idct4_add::<16>(
                                    &luma_levels[blk],
                                    luma_nz[blk],
                                    mb_qt,
                                    None,
                                    &pred_y[po..],
                                    &mut rec_y[po..],
                                    16,
                                );
                                if (cbp4 >> (blk >> 2)) & 1 != 0 {
                                    bits4 += 1; // coded_block_flag
                                    if luma_nz[blk] != 0 {
                                        let mut lv_bits = 0u32;
                                        let mut lp = 0usize;
                                        for (k, &lv) in luma_levels[blk].iter().enumerate() {
                                            if lv != 0 {
                                                lv_bits += est_cabac_level_bits(u32::from(
                                                    lv.unsigned_abs(),
                                                ));
                                                lp = k;
                                            }
                                        }
                                        bits4 += lv_bits + (lp as u32).div_ceil(4);
                                    }
                                }
                            }
                        }
                        let mut ssd4 = 0u32;
                        for i8x8 in 0..4 {
                            let qx = i8x8 & 1;
                            let qy = i8x8 >> 1;
                            let so = qy * 8 * ys_s + qx * 8;
                            let po = qy * 128 + qx * 8;
                            ssd4 += ssd_8x8(&src_y[so..], ys_s, &rec_y[po..], 16);
                        }
                        let rd4 = u64::from(ssd4) + u64::from(lam_rd) * u64::from(bits4);

                        if rd8 <= rd4 {
                            use_8x8 = true;
                            cbp_luma = cbp8;
                            rec_y = rec_y8;
                        } else {
                            use_8x8 = false;
                            cbp_luma = cbp4;
                        }
                    }
                } else {
                    for blk in 0..16 {
                        let bx = BLK_X[blk];
                        let by = BLK_Y[blk];
                        let so = by * 4 * ys_s + bx * 4;
                        let po = by * 64 + bx * 4;
                        let w = fdct4_diff::<16>(&src_y[so..], ys_s, &pred_y[po..]);
                        let nz = quant_4x4::<false, 0>(&w, mb_qt, &mut luma_levels[blk]);
                        luma_nz[blk] = nz;
                        if nz != 0 {
                            cbp_luma |= 1 << (blk >> 2);
                        }
                    }

                    // x264-style inter 8x8 luma coefficient decimation (threshold 4 per 8x8).
                    for blk8 in 0..4 {
                        if (cbp_luma >> blk8) & 1 != 0 {
                            let base = blk8 * 4;
                            let mut score = 0u8;
                            for sub in 0..4 {
                                score = score.saturating_add(decimate_score(
                                    &luma_levels[base + sub],
                                    16,
                                    luma_nz[base + sub],
                                ));
                                if score >= 4 {
                                    break;
                                }
                            }
                            if score < 4 {
                                cbp_luma &= !(1 << blk8);
                                luma_nz[base..base + 4].fill(0);
                            }
                        }
                    }

                    if cbp_luma == 0 {
                        rec_y = pred_y;
                    } else {
                        for blk in 0..16 {
                            let bx = BLK_X[blk];
                            let by = BLK_Y[blk];
                            let po = by * 64 + bx * 4;
                            dequant_idct4_add::<16>(
                                &luma_levels[blk],
                                luma_nz[blk],
                                mb_qt,
                                None,
                                &pred_y[po..],
                                &mut rec_y[po..],
                                16,
                            );
                        }
                    }
                }

                let mut dc = [[0i16; 4]; 2];
                let mut dc_nz = [0u8; 2];
                let mut ac = [[[0i16; 16]; 4]; 2];
                let mut ac_nz = [[0u8; 4]; 2];
                let (dn0, has_dc0, has_ac0) = self.code_chroma_plane::<false>(
                    mb_x,
                    mb_y,
                    false,
                    &pred_u,
                    mb_qt_c,
                    &mut dc[0],
                    &mut ac[0],
                    &mut ac_nz[0],
                    &mut rec_u,
                );
                let (dn1, has_dc1, has_ac1) = self.code_chroma_plane::<false>(
                    mb_x,
                    mb_y,
                    true,
                    &pred_v,
                    mb_qt_c,
                    &mut dc[1],
                    &mut ac[1],
                    &mut ac_nz[1],
                    &mut rec_v,
                );
                dc_nz[0] = dn0;
                dc_nz[1] = dn1;
                let cbp_chroma = if has_ac0 || has_ac1 {
                    2
                } else if has_dc0 || has_dc1 {
                    1
                } else {
                    0
                };

                self.write_src_to_recon_y(mb_x, mb_y, &rec_y);
                self.write_chroma_to_recon(mb_x, mb_y, &rec_u, &rec_v);

                let quad_mvs = best_mvs;

                // Convert zero-CBP P_L0_16x16 at exact pskip_mv into P_Skip!
                if best_part_mode == 0
                    && cbp_luma == 0
                    && cbp_chroma == 0
                    && best_mvs[0] == pskip_mv
                {
                    self.cur_is_intra[mbi] = false;
                    self.cur_mvs[mbi] = quad_mvs;
                    self.i4_modes[mbi] = [2u8; 16];
                    self.deblock_grid[mbi] = MbDeblock {
                        is_intra: false,
                        is_8x8dct: false,
                        qp: prev_qp as u8,
                        nz_luma: 0,
                        mvs: quad_mvs,
                    };
                    if self.use_cabac {
                        self.cabac_write_p_skip(mb_x, mb_y, true);
                        self.mb_cbp[mbi] = 0;
                        self.mb_chroma_mode[mbi] = 0;
                        self.mb_is_i16[mbi] = false;
                        self.mb_is_8x8[mbi] = false;
                        self.mb_mvd[mbi] = [(0, 0); 4];
                        self.last_qp_delta_nz = false;
                    } else {
                        skip_run += 1;
                    }
                    continue;
                }

                // ---- Step 5: Write Inter MB entropy (16x16 / 16x8 / 8x16 / P_8x8) ----
                let mut nz_mask = 0u16;
                let ls = self.w_mbs * 4;
                let chroma = ChromaCoded {
                    mode: 0,
                    cbp_chroma,
                    dc,
                    dc_nz,
                    ac,
                    ac_nz,
                    rec_u,
                    rec_v,
                };
                let new_qp = if self.use_cabac {
                    self.cabac_write_p_skip(mb_x, mb_y, false);
                    self.cabac
                        .write_p_mb_type(self.bw.buf_mut(), u32::from(best_part_mode));
                    match best_part_mode {
                        0 => {
                            let dx = i32::from(best_mvs[0].0) - i32::from(best_mvps[0].0);
                            let dy = i32::from(best_mvs[0].1) - i32::from(best_mvps[0].1);
                            let (ax, ay) = self.cabac_amvd(mb_x, mb_y, 0, 0);
                            self.cabac.write_mvd(self.bw.buf_mut(), 40, ax, dx);
                            self.cabac.write_mvd(self.bw.buf_mut(), 47, ay, dy);
                            self.mb_mvd[mbi] = [(dx as i16, dy as i16); 4];
                        }
                        1 => {
                            let dx0 = i32::from(best_mvs[0].0) - i32::from(best_mvps[0].0);
                            let dy0 = i32::from(best_mvs[0].1) - i32::from(best_mvps[0].1);
                            let (ax0, ay0) = self.cabac_amvd(mb_x, mb_y, 0, 0);
                            self.cabac.write_mvd(self.bw.buf_mut(), 40, ax0, dx0);
                            self.cabac.write_mvd(self.bw.buf_mut(), 47, ay0, dy0);
                            let m0 = (dx0 as i16, dy0 as i16);
                            self.mb_mvd[mbi][0] = m0;
                            self.mb_mvd[mbi][1] = m0;

                            let dx1 = i32::from(best_mvs[2].0) - i32::from(best_mvps[2].0);
                            let dy1 = i32::from(best_mvs[2].1) - i32::from(best_mvps[2].1);
                            let (ax1, ay1) = self.cabac_amvd(mb_x, mb_y, 0, 1);
                            self.cabac.write_mvd(self.bw.buf_mut(), 40, ax1, dx1);
                            self.cabac.write_mvd(self.bw.buf_mut(), 47, ay1, dy1);
                            let m1 = (dx1 as i16, dy1 as i16);
                            self.mb_mvd[mbi][2] = m1;
                            self.mb_mvd[mbi][3] = m1;
                        }
                        2 => {
                            let dx0 = i32::from(best_mvs[0].0) - i32::from(best_mvps[0].0);
                            let dy0 = i32::from(best_mvs[0].1) - i32::from(best_mvps[0].1);
                            let (ax0, ay0) = self.cabac_amvd(mb_x, mb_y, 0, 0);
                            self.cabac.write_mvd(self.bw.buf_mut(), 40, ax0, dx0);
                            self.cabac.write_mvd(self.bw.buf_mut(), 47, ay0, dy0);
                            let m0 = (dx0 as i16, dy0 as i16);
                            self.mb_mvd[mbi][0] = m0;
                            self.mb_mvd[mbi][2] = m0;

                            let dx1 = i32::from(best_mvs[1].0) - i32::from(best_mvps[1].0);
                            let dy1 = i32::from(best_mvs[1].1) - i32::from(best_mvps[1].1);
                            let (ax1, ay1) = self.cabac_amvd(mb_x, mb_y, 1, 0);
                            self.cabac.write_mvd(self.bw.buf_mut(), 40, ax1, dx1);
                            self.cabac.write_mvd(self.bw.buf_mut(), 47, ay1, dy1);
                            let m1 = (dx1 as i16, dy1 as i16);
                            self.mb_mvd[mbi][1] = m1;
                            self.mb_mvd[mbi][3] = m1;
                        }
                        _ => {
                            // P_8x8: four sub_mb_type = 0 (P_L0_8x8) + four MVDs.
                            for _ in 0..4 {
                                self.cabac.write_p_sub_mb_type_8x8(self.bw.buf_mut());
                            }
                            for q in 0..4 {
                                let dx = i32::from(best_mvs[q].0) - i32::from(best_mvps[q].0);
                                let dy = i32::from(best_mvs[q].1) - i32::from(best_mvps[q].1);
                                let (ax, ay) = self.cabac_amvd(mb_x, mb_y, q & 1, q >> 1);
                                self.cabac.write_mvd(self.bw.buf_mut(), 40, ax, dx);
                                self.cabac.write_mvd(self.bw.buf_mut(), 47, ay, dy);
                                self.mb_mvd[mbi][q] = (dx as i16, dy as i16);
                            }
                        }
                    }

                    let (ll, tl, lc, tc_c) = self.cabac_cbp_neighbors(mb_x, mb_y);
                    self.cabac
                        .write_cbp(self.bw.buf_mut(), ll, tl, lc, tc_c, cbp_luma, cbp_chroma);
                    self.mb_cbp[mbi] = u16::from(cbp_luma) | (u16::from(cbp_chroma) << 4);

                    // High Profile: emit `transform_size_8x8_flag` when `cbp_luma != 0`.
                    if cbp_luma != 0 {
                        let (l8, t8) = self.cabac_8x8_neighbors(mb_x, mb_y);
                        self.cabac
                            .write_transform_size_8x8(self.bw.buf_mut(), l8, t8, use_8x8);
                        self.mb_is_8x8[mbi] = use_8x8;
                    } else {
                        self.mb_is_8x8[mbi] = false;
                    }

                    let new_qp = if cbp_luma != 0 || cbp_chroma != 0 {
                        let qp = i32::from(mb_qt.qp);
                        let delta = qp - prev_qp;
                        self.cabac.write_mb_qp_delta(
                            self.bw.buf_mut(),
                            self.last_qp_delta_nz,
                            delta,
                        );
                        self.last_qp_delta_nz = delta != 0;
                        qp
                    } else {
                        self.last_qp_delta_nz = false;
                        prev_qp
                    };

                    if use_8x8 {
                        for i8x8 in 0..4 {
                            if (cbp_luma >> i8x8) & 1 != 0 {
                                let tc = self.cabac.write_residual_block_8x8(
                                    self.bw.buf_mut(),
                                    &luma8_levels[i8x8],
                                    luma8_nz[i8x8],
                                );
                                let tc_per = tc.div_ceil(4);
                                let qx = i8x8 & 1;
                                let qy = i8x8 >> 1;
                                for dy in 0..2 {
                                    for dx in 0..2 {
                                        let bx = qx * 2 + dx;
                                        let by = qy * 2 + dy;
                                        self.nc_luma[(mb_y * 4 + by) * ls + mb_x * 4 + bx] = tc_per;
                                        nz_mask |= 1 << (by * 4 + bx);
                                    }
                                }
                            }
                        }
                    } else {
                        for blk8 in 0..4 {
                            if (cbp_luma >> blk8) & 1 != 0 {
                                for sub in 0..4 {
                                    let blk = blk8 * 4 + sub;
                                    let bx = BLK_X[blk];
                                    let by = BLK_Y[blk];
                                    let (left, top) =
                                        self.cabac_luma_nz_neighbors(mb_x, mb_y, bx, by, false);
                                    let tc = self.cabac.write_residual_block(
                                        self.bw.buf_mut(),
                                        2,
                                        16,
                                        left,
                                        top,
                                        &luma_levels[blk],
                                        luma_nz[blk],
                                    );
                                    self.nc_luma[(mb_y * 4 + by) * ls + mb_x * 4 + bx] = tc;
                                    if tc != 0 {
                                        nz_mask |= 1 << (by * 4 + bx);
                                    }
                                }
                            }
                        }
                    }
                    self.emit_chroma_residuals(mb_x, mb_y, &chroma, false);
                    self.mb_chroma_mode[mbi] = 0;
                    self.mb_is_i16[mbi] = false;
                    new_qp
                } else {
                    self.bw.ue(skip_run);
                    skip_run = 0;
                    self.bw.ue(u32::from(best_part_mode));
                    match best_part_mode {
                        0 => {
                            self.bw
                                .se(i32::from(best_mvs[0].0) - i32::from(best_mvps[0].0));
                            self.bw
                                .se(i32::from(best_mvs[0].1) - i32::from(best_mvps[0].1));
                        }
                        1 => {
                            self.bw
                                .se(i32::from(best_mvs[0].0) - i32::from(best_mvps[0].0));
                            self.bw
                                .se(i32::from(best_mvs[0].1) - i32::from(best_mvps[0].1));
                            self.bw
                                .se(i32::from(best_mvs[2].0) - i32::from(best_mvps[2].0));
                            self.bw
                                .se(i32::from(best_mvs[2].1) - i32::from(best_mvps[2].1));
                        }
                        2 => {
                            self.bw
                                .se(i32::from(best_mvs[0].0) - i32::from(best_mvps[0].0));
                            self.bw
                                .se(i32::from(best_mvs[0].1) - i32::from(best_mvps[0].1));
                            self.bw
                                .se(i32::from(best_mvs[1].0) - i32::from(best_mvps[1].0));
                            self.bw
                                .se(i32::from(best_mvs[1].1) - i32::from(best_mvps[1].1));
                        }
                        _ => {
                            for _ in 0..4 {
                                self.bw.ue(0); // P_L0_8x8
                            }
                            for q in 0..4 {
                                self.bw
                                    .se(i32::from(best_mvs[q].0) - i32::from(best_mvps[q].0));
                                self.bw
                                    .se(i32::from(best_mvs[q].1) - i32::from(best_mvps[q].1));
                            }
                        }
                    }
                    let cbp = ((cbp_chroma as usize) << 4) | (cbp_luma as usize);
                    self.bw.ue(u32::from(ME_INTER_CBP[cbp]));

                    let new_qp = if cbp_luma != 0 || cbp_chroma != 0 {
                        let qp = i32::from(mb_qt.qp);
                        self.bw.se(qp - prev_qp);
                        qp
                    } else {
                        prev_qp
                    };

                    for blk8 in 0..4 {
                        if (cbp_luma >> blk8) & 1 != 0 {
                            for sub in 0..4 {
                                let blk = blk8 * 4 + sub;
                                let bx = BLK_X[blk];
                                let by = BLK_Y[blk];
                                let nc = self.get_nc_luma(mb_x, mb_y, bx, by);
                                let tc = if luma_nz[blk] == 0 {
                                    encode_empty_block(&mut self.bw, nc);
                                    0
                                } else {
                                    encode_block(&mut self.bw, &luma_levels[blk], 16, nc)
                                };
                                self.nc_luma[(mb_y * 4 + by) * ls + mb_x * 4 + bx] = tc;
                                if tc != 0 {
                                    nz_mask |= 1 << (by * 4 + bx);
                                }
                            }
                        }
                    }
                    self.emit_chroma_residuals(mb_x, mb_y, &chroma, false);
                    new_qp
                };
                prev_qp = new_qp;

                self.cur_is_intra[mbi] = false;
                self.cur_mvs[mbi] = quad_mvs;
                self.i4_modes[mbi] = [2u8; 16];
                self.deblock_grid[mbi] = MbDeblock {
                    is_intra: false,
                    is_8x8dct: use_8x8,
                    qp: new_qp as u8,
                    nz_luma: nz_mask,
                    mvs: quad_mvs,
                };
            }
        }

        if !self.use_cabac && skip_run > 0 {
            self.bw.ue(skip_run);
        }

        sad_sum as f64 / (self.w_mbs * self.h_mbs).max(1) as f64
    }
}

#[inline(always)]
fn median3(a: i16, b: i16, c: i16) -> i16 {
    a.max(b).min(a.min(b).max(c))
}

/// ITU-T H.264 §8.4.1.3.1 median / single-match MV predictor for `ref_idx = 0`.
#[inline(always)]
fn resolve_mvp(
    a: Option<((i16, i16), i8)>,
    b: Option<((i16, i16), i8)>,
    c: Option<((i16, i16), i8)>,
) -> (i16, i16) {
    let ra = a.map_or(-1, |(_, r)| r);
    let rb = b.map_or(-1, |(_, r)| r);
    let rc = c.map_or(-1, |(_, r)| r);
    let count_ref0 = usize::from(ra == 0) + usize::from(rb == 0) + usize::from(rc == 0);
    if count_ref0 == 1 {
        if ra == 0 {
            return a.unwrap().0;
        }
        if rb == 0 {
            return b.unwrap().0;
        }
        return c.unwrap().0;
    }
    if b.is_none() && c.is_none() {
        if let Some((mv, _)) = a {
            return mv;
        }
    }
    let mva = a.map_or((0, 0), |(mv, _)| mv);
    let mvb = b.map_or((0, 0), |(mv, _)| mv);
    let mvc = c.map_or((0, 0), |(mv, _)| mv);
    (median3(mva.0, mvb.0, mvc.0), median3(mva.1, mvb.1, mvc.1))
}

/// Balanced `lambda_motion` in 1/16 SAD units per bit (`~0.65 * 0.92 * 2^((qp-12)/6)`).
#[inline]
fn lambda_sad16(qp: u8) -> u32 {
    const TABLE: [u16; 52] = [
        2, 3, 3, 3, 4, 4, 5, 5, 6, 7, 8, 9, 10, 11, 12, 14, 15, 17, 19, 22, 24, 27, 30, 34, 38, 43,
        48, 54, 61, 68, 77, 86, 97, 109, 122, 137, 154, 172, 193, 217, 244, 274, 307, 345, 387,
        434, 487, 547, 614, 689, 773, 868,
    ];
    u32::from(TABLE[usize::from(qp.min(51))])
}

/// Approximate CABAC bit cost for one non-zero coefficient magnitude `|level| >= 1`.
#[inline(always)]
fn est_cabac_level_bits(abs: u32) -> u32 {
    if abs <= 14 {
        abs + 1
    } else {
        let val = abs - 14;
        15 + 2 * (31 - val.leading_zeros())
    }
}

/// H.264 SSD Lagrange multiplier `0.85 * 2^((qp - 12)/3)` for 8x8 vs 4x4 RDO.
#[inline]
fn lambda_rd(qp: u8) -> u32 {
    const TABLE: [u16; 52] = [
        1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 2, 2, 3, 3, 4, 5, 7, 9, 11, 14, 17, 22, 27,
        34, 43, 54, 68, 86, 109, 137, 172, 217, 274, 345, 435, 548, 690, 869, 1095, 1380, 1739,
        2191, 2761, 3478, 4382, 5521, 6956,
    ];
    u32::from(TABLE[usize::from(qp.min(51))])
}

/// Variance-based Adaptive Quantization (AQ) QP offset (`-1..=+2`):
/// boosts flat gradients by `-1` and trims ultra-high-variance noise by `+1/+2`
/// without degrading PSNR on clean moderate-variance edges.
#[inline]
fn aq_qp_offset(var256: u32, frame_mean_log2v: i32) -> i32 {
    if var256 < 2048 {
        return -1;
    }
    let log2v = (31 - var256.leading_zeros()) as i32;
    let diff = log2v - frame_mean_log2v;
    if diff >= 7 {
        2
    } else if diff >= 5 {
        1
    } else {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encode::core::plane::LUMA_PAD;
    use rust_h264::nal::{parse_avcc, parse_avcc_config};

    fn synthetic_frame(w: usize, h: usize, t: usize) -> [Vec<u8>; 3] {
        let mut y = vec![0u8; w * h];
        for r in 0..h {
            for c in 0..w {
                // Split motion quadrants inside MBs (triggers 16x8 and 8x16 partitions!).
                let (vx, vy) = match (r >= h / 2, c >= w / 2) {
                    (false, false) => (3i32, 2i32),
                    (false, true) => (-4i32, 1i32),
                    (true, false) => (2i32, -3i32),
                    (true, true) => (-2i32, -2i32),
                };
                let bx = ((c as i32) - (t as i32 * vx)) & 31;
                let by = ((r as i32) - (t as i32 * vy)) & 31;
                let checker = if ((bx >> 3) ^ (by >> 3)) & 1 == 0 {
                    45i32
                } else {
                    -35i32
                };
                let grad = ((c * 180) / w.max(1) + (r * 60) / h.max(1)) as i32;
                let noise = (((c * 17 + r * 31 + t * 13) % 19) as i32) - 9;
                y[r * w + c] = (grad + checker + noise).clamp(16, 235) as u8;
            }
        }
        let cw = w / 2;
        let ch = h / 2;
        let mut u = vec![0u8; cw * ch];
        let mut v = vec![0u8; cw * ch];
        for r in 0..ch {
            for c in 0..cw {
                u[r * cw + c] = (96 + ((c + t * 2) % 64)) as u8;
                v[r * cw + c] = (160 - ((r + t * 3) % 64)) as u8;
            }
        }
        [y, u, v]
    }

    fn verify_bitexact(
        w: usize,
        h: usize,
        rc: RcMode,
        speed: u8,
        use_cabac: bool,
        frames: usize,
    ) -> usize {
        let mut enc = FastAvcEncoder::new(AvcConfig {
            width: w,
            height: h,
            fps_num: 24,
            fps_den: 1,
            gop: 6,
            speed,
            use_cabac,
            rc,
        });
        let avcc = enc.avcc().to_vec();
        let cfg = parse_avcc_config(&avcc).expect("valid avcC");
        assert_eq!(cfg.sps_nals.len(), 1);
        assert_eq!(cfg.pps_nals.len(), 1);
        let mut dec = rust_h264::decoder::Decoder::new();
        for n in cfg.sps_nals.iter().chain(&cfg.pps_nals) {
            dec.decode_nal(n).expect("param set decode");
        }

        let mut recons = Vec::with_capacity(frames);
        let mut decoded = Vec::with_capacity(frames);
        let mut total_bytes = 0usize;

        for t in 0..frames {
            let src = synthetic_frame(w, h, t);
            let (sample, sync) = enc.encode_frame(&src);
            total_bytes += sample.len();
            assert_eq!(sync, t % 6 == 0, "sync cadence mismatch at frame {t}");
            // Extract visible post-deblock recon from ref_pic (when gop > 1, updated in place).
            let (_, rp) = enc.last_recon();
            let ys = rp.y_stride;
            let yo = rp.y_origin();
            let cs = rp.c_stride;
            let co = rp.c_origin();
            let mut ry = Vec::with_capacity(w * h);
            for r in 0..h {
                ry.extend_from_slice(&rp.g[yo + r * ys..yo + r * ys + w]);
            }
            let mut ru = Vec::with_capacity(w * h / 4);
            let mut rv = Vec::with_capacity(w * h / 4);
            for r in 0..h / 2 {
                ru.extend_from_slice(&rp.u[co + r * cs..co + r * cs + w / 2]);
                rv.extend_from_slice(&rp.v[co + r * cs..co + r * cs + w / 2]);
            }
            recons.push((ry, ru, rv));

            let nals = parse_avcc(&sample, cfg.length_size);
            assert_eq!(nals.len(), 1, "expected 1 VCL NAL per frame");
            for nal in &nals {
                if let Some(f) = dec.decode_nal(nal).expect("decode slice") {
                    decoded.push(f);
                }
            }
            let _ = LUMA_PAD;
        }
        if let Some(f) = dec.flush() {
            decoded.push(f);
        }
        assert_eq!(decoded.len(), frames, "frame count mismatch");
        for (t, (dec_f, (ry, ru, rv))) in decoded.iter().zip(recons.iter()).enumerate() {
            assert_eq!(dec_f.width as usize, w, "width mismatch at {t}");
            assert_eq!(dec_f.height as usize, h, "height mismatch at {t}");
            assert_eq!(
                &dec_f.y, ry,
                "luma mismatch at {w}x{h} frame {t} speed={speed} cabac={use_cabac} rc={rc:?}"
            );
            assert_eq!(
                &dec_f.u, ru,
                "Cb mismatch at {w}x{h} frame {t} speed={speed} cabac={use_cabac} rc={rc:?}"
            );
            assert_eq!(
                &dec_f.v, rv,
                "Cr mismatch at {w}x{h} frame {t} speed={speed} cabac={use_cabac} rc={rc:?}"
            );
        }
        total_bytes
    }

    #[test]
    fn fast_avc_bitexact_recon_aligned_and_cropped() {
        for &(w, h) in &[(128, 96), (160, 104), (320, 180)] {
            for &qp in &[16u8, 23, 34] {
                let cabac_bytes = verify_bitexact(w, h, RcMode::Crf(qp), 0, true, 10);
                let cavlc_bytes = verify_bitexact(w, h, RcMode::Crf(qp), 0, false, 10);
                assert!(
                    cabac_bytes < cavlc_bytes,
                    "expected CABAC ({cabac_bytes} B) < CAVLC ({cavlc_bytes} B) at {w}x{h} crf={qp}"
                );
            }
            verify_bitexact(
                w,
                h,
                RcMode::Vbr {
                    target_bps: 400_000,
                    fps_num: 24,
                    fps_den: 1,
                },
                1,
                true,
                10,
            );
        }
    }
}
