//! H.264 4x4 integer DCT, 4x4/2x2 Hadamard transforms, pure-`i32` dead-zone
//! quantization, and fast dequant+IDCT+add reconstruction.

/// ITU-T H.264 §8.5.6 4x4 zig-zag scan (scan index -> raster index).
pub(crate) const ZIGZAG4: [usize; 16] = [0, 1, 4, 8, 5, 2, 3, 6, 9, 12, 13, 10, 7, 11, 14, 15];

/// ITU-T H.264 Table 8-15: luma `qP_Y` -> chroma `qP_C`.
pub(crate) const CHROMA_QP_TABLE: [u8; 52] = [
    0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25,
    26, 27, 28, 29, 29, 30, 31, 32, 32, 33, 34, 34, 35, 35, 36, 36, 37, 37, 37, 38, 38, 38, 39, 39,
    39, 39,
];

/// Forward quantizer multipliers per `qP % 6` (even/even, odd/odd, mixed).
const MF: [[i32; 3]; 6] = [
    [13107, 5243, 8066],
    [11916, 4660, 7490],
    [10082, 4194, 6554],
    [9362, 3647, 5825],
    [8192, 3355, 5243],
    [7282, 2893, 4559],
];

/// Inverse quantizer `v` multipliers per `qP % 6` (even/even, odd/odd, mixed)
/// for flat scaling lists (`normAdjust4x4[qP%6][i][j]`, Table 8-13).
const V_SCALE: [[i32; 3]; 6] = [
    [10, 16, 13],
    [11, 18, 14],
    [13, 20, 16],
    [14, 23, 18],
    [16, 25, 20],
    [18, 29, 23],
];

/// Maximum quantized level magnitude (fits comfortably in CAVLC escaping).
const MAX_LEVEL: i32 = 2047;

/// Precomputed quantization and dequantization multipliers for one QP.
#[derive(Clone, Copy)]
pub(crate) struct QuantTable {
    pub qp: u8,
    pub qp_div6: u32,
    pub qbits: u32,
    /// Forward multiplier indexed by zig-zag scan index!
    pub mf_zz: [i32; 16],
    /// Forward multiplier for DC position `(0, 0)`.
    pub mf_dc: i32,
    /// Non-zero rounding offset (`7/16 * 2^qbits`) applied once `|w| * mf >= t_*`,
    /// preserving dead-zone sparsity while eliminating `-Q/3` shrinkage bias on
    /// surviving coefficients (fast approximation of RDOQ/trellis).
    pub f_nz: i32,
    /// Dead-zone threshold in scaled space (`(1 << qbits) - f_inter`).
    pub t_inter: i32,
    /// Dead-zone threshold in scaled space (`(1 << qbits) - f_intra`).
    pub t_intra: i32,
    /// Pre-shifted inverse scaling factor indexed by raster index:
    /// `V_SCALE * (1 << qp_div6)`.
    pub dq_raster: [i32; 16],
    /// Inverse scaling factor for DC `(0, 0)`.
    pub dq_dc: i32,
    /// Exact minimum `|w[r]|` (raster order) that quantizes to non-zero for inter.
    pub zero_thresh_inter: [u16; 16],
    /// Exact minimum `|w[r]|` (raster order) that quantizes to non-zero for intra.
    pub zero_thresh_intra: [u16; 16],
    /// Guaranteed all-zero 4x4/MB SAD threshold for inter blocks.
    pub mb_zero_sad_thresh: u32,
    /// Tight heuristic SAD threshold for entering Step 1 early P_Skip FDCT check.
    pub skip_mb_sad_limit: u32,
}

impl QuantTable {
    pub(crate) const fn new(qp: u8) -> Self {
        let q = qp as usize;
        let m = q % 6;
        let qp_div6 = (q / 6) as u32;
        let qbits = 15 + qp_div6;
        let mut mf_zz = [0i32; 16];
        let mut k = 0usize;
        while k < 16 {
            let r = ZIGZAG4[k];
            let i = r / 4;
            let j = r % 4;
            let cls = match (i & 1, j & 1) {
                (0, 0) => 0,
                (1, 1) => 1,
                _ => 2,
            };
            mf_zz[k] = MF[m][cls];
            k += 1;
        }
        // Standard ITU-T H.264 / JM deadzone threshold: 1/3 intra, 1/6 inter,
        // paired with near-unbiased rounding (`7/16`) for surviving non-zero levels.
        let one = 1i64 << qbits;
        let f_intra = (one / 3) as i32;
        let f_inter = (one / 6) as i32;
        let f_nz = ((one * 7) / 16) as i32;
        let t_inter = (one as u32) - (f_inter as u32);
        let t_intra = (one as u32) - (f_intra as u32);

        let mut dq_raster = [0i32; 16];
        let mut zero_thresh_inter = [0u16; 16];
        let mut zero_thresh_intra = [0u16; 16];
        let mut r = 0usize;
        while r < 16 {
            let i = r / 4;
            let j = r % 4;
            let cls = match (i & 1, j & 1) {
                (0, 0) => 0,
                (1, 1) => 1,
                _ => 2,
            };
            dq_raster[r] = V_SCALE[m][cls] << qp_div6;
            let mf = MF[m][cls] as u32;
            zero_thresh_inter[r] = t_inter.div_ceil(mf) as u16;
            zero_thresh_intra[r] = t_intra.div_ceil(mf) as u16;
            r += 1;
        }

        // Guaranteed-zero SAD bound across all 3 basis classes:
        // |w_ee| <= S, |w_eo| <= 2*S, |w_oo| <= 4*S.
        let b0 = zero_thresh_inter[0] as u32;
        let b1 = (zero_thresh_inter[1] as u32) / 2;
        let b2 = (zero_thresh_inter[5] as u32) / 4;
        let mut min_b = if b0 < b1 { b0 } else { b1 };
        if b2 < min_b {
            min_b = b2;
        }
        let mb_zero_sad_thresh = min_b.saturating_sub(1);
        let lim = (zero_thresh_inter[0] as u32) * 10;
        let skip_mb_sad_limit = if lim > 96 { lim } else { 96 };

        Self {
            qp,
            qp_div6,
            qbits,
            mf_zz,
            mf_dc: MF[m][0],
            f_nz,
            t_inter: t_inter as i32,
            t_intra: t_intra as i32,
            dq_raster,
            dq_dc: V_SCALE[m][0] << qp_div6,
            zero_thresh_inter,
            zero_thresh_intra,
            mb_zero_sad_thresh,
            skip_mb_sad_limit,
        }
    }
}

/// Precomputed quant tables for every valid 8-bit QP `0..=51`.
const fn build_all_quant_tables() -> [QuantTable; 52] {
    let mut tables = [QuantTable::new(0); 52];
    let mut q = 1usize;
    while q < 52 {
        tables[q] = QuantTable::new(q as u8);
        q += 1;
    }
    tables
}

pub(crate) static QUANT_TABLES: [QuantTable; 52] = build_all_quant_tables();

/// Forward 4x4 integer DCT of `src - pred` (raster order) in `i16`.
/// Max coefficient magnitude is `6 * 6 * 255 = 9180 < i16::MAX`.
#[inline(always)]
pub(crate) fn fdct4_diff<const PS: usize>(src: &[u8], src_stride: usize, pred: &[u8]) -> [i16; 16] {
    let src = &src[..3 * src_stride + 4];
    let pred = &pred[..3 * PS + 4];

    let mut t = [0i16; 16];
    for r in 0..4 {
        let so = r * src_stride;
        let po = r * PS;
        let a = i16::from(src[so]) - i16::from(pred[po]);
        let b = i16::from(src[so + 1]) - i16::from(pred[po + 1]);
        let c = i16::from(src[so + 2]) - i16::from(pred[po + 2]);
        let d = i16::from(src[so + 3]) - i16::from(pred[po + 3]);
        let (s0, s1, d0, d1) = (a + d, b + c, a - d, b - c);
        t[r * 4] = s0 + s1;
        t[r * 4 + 1] = (d0 << 1) + d1;
        t[r * 4 + 2] = s0 - s1;
        t[r * 4 + 3] = d0 - (d1 << 1);
    }
    let mut w = [0i16; 16];
    for c in 0..4 {
        let a = t[c];
        let b = t[4 + c];
        let cc = t[8 + c];
        let d = t[12 + c];
        let (s0, s1, d0, d1) = (a + d, b + cc, a - d, b - cc);
        w[c] = s0 + s1;
        w[4 + c] = (d0 << 1) + d1;
        w[8 + c] = s0 - s1;
        w[12 + c] = d0 - (d1 << 1);
    }
    w
}

/// Forward 4x4 Hadamard transform for Intra_16x16 luma DC.
#[inline]
pub(crate) fn hadamard4_fwd(x: &[i32; 16]) -> [i32; 16] {
    let mut t = [0i32; 16];
    for r in 0..4 {
        let (a, b, c, d) = (x[r * 4], x[r * 4 + 1], x[r * 4 + 2], x[r * 4 + 3]);
        let (s0, s1, d0, d1) = (a + d, b + c, a - d, b - c);
        t[r * 4] = s0 + s1;
        t[r * 4 + 1] = d0 + d1;
        t[r * 4 + 2] = s0 - s1;
        t[r * 4 + 3] = d0 - d1;
    }
    let mut w = [0i32; 16];
    for c in 0..4 {
        let (a, b, cc, d) = (t[c], t[4 + c], t[8 + c], t[12 + c]);
        let (s0, s1, d0, d1) = (a + d, b + cc, a - d, b - cc);
        w[c] = s0 + s1;
        w[4 + c] = d0 + d1;
        w[8 + c] = s0 - s1;
        w[12 + c] = d0 - d1;
    }
    w
}

/// Inverse 4x4 Hadamard + dequant (§8.5.10, eq. 8-329..8-330) for flat scaling.
/// Returns scaled DCs in raster block order.
#[inline]
pub(crate) fn hadamard4_inv_dequant(levels_zz: &[i16; 16], qt: &QuantTable) -> [i32; 16] {
    let mut x = [0i32; 16];
    for k in 0..16 {
        x[ZIGZAG4[k]] = i32::from(levels_zz[k]);
    }
    let mut t = [0i32; 16];
    for r in 0..4 {
        let (a, b, c, d) = (x[r * 4], x[r * 4 + 1], x[r * 4 + 2], x[r * 4 + 3]);
        let (s0, s1, d0, d1) = (a + c, a - c, b - d, b + d);
        t[r * 4] = s0 + d1;
        t[r * 4 + 1] = s1 + d0;
        t[r * 4 + 2] = s1 - d0;
        t[r * 4 + 3] = s0 - d1;
    }
    let mut f = [0i32; 16];
    for c in 0..4 {
        let (a, b, cc, d) = (t[c], t[4 + c], t[8 + c], t[12 + c]);
        let (s0, s1, d0, d1) = (a + cc, a - cc, b - d, b + d);
        f[c] = s0 + d1;
        f[4 + c] = s1 + d0;
        f[8 + c] = s1 - d0;
        f[12 + c] = s0 - d1;
    }
    let ls = qt.dq_dc >> qt.qp_div6; // V_SCALE[m][0]
    let qp_div6 = qt.qp_div6;
    if qp_div6 >= 2 {
        let sh = qp_div6 - 2;
        for v in &mut f {
            *v = (*v * ls) << sh;
        }
    } else {
        let sh = 2 - qp_div6;
        let round = 1i32 << (1 - qp_div6);
        for v in &mut f {
            *v = (*v * ls + round) >> sh;
        }
    }
    f
}

/// Forward 2x2 Hadamard transform for 4:2:0 chroma DC.
#[inline(always)]
pub(crate) fn hadamard2_fwd(x: &[i32; 4]) -> [i32; 4] {
    let s0 = x[0] + x[1];
    let s1 = x[2] + x[3];
    let d0 = x[0] - x[1];
    let d1 = x[2] - x[3];
    [s0 + s1, d0 + d1, s0 - s1, d0 - d1]
}

/// Inverse 2x2 Hadamard + dequant (§8.5.11.2, eq. 8-335) for flat scaling.
#[inline(always)]
pub(crate) fn hadamard2_inv_dequant(levels: &[i16; 4], qt_c: &QuantTable) -> [i32; 4] {
    let (a, b, c, d) = (
        i32::from(levels[0]),
        i32::from(levels[1]),
        i32::from(levels[2]),
        i32::from(levels[3]),
    );
    let s0 = a + b;
    let s1 = a - b;
    let d0 = c + d;
    let d1 = c - d;
    let f = [s0 + d0, s1 + d1, s0 - d0, s1 - d1];
    let scale = qt_c.dq_dc; // V_SCALE[m][0] << (qp_c / 6)
    [
        (f[0] * scale) >> 1,
        (f[1] * scale) >> 1,
        (f[2] * scale) >> 1,
        (f[3] * scale) >> 1,
    ]
}

/// Branchless, NEON-vectorizable zero-block test in raster order for inter 4x4.
#[inline(always)]
pub(crate) fn quant_4x4_any_nonzero_inter(w_raster: &[i16; 16], qt: &QuantTable) -> bool {
    let thresh = &qt.zero_thresh_inter;
    let mut any = 0u16;
    for i in 0..16 {
        any |= u16::from(w_raster[i].unsigned_abs() >= thresh[i]);
    }
    any != 0
}

/// Branchless, NEON-vectorizable AC-only zero-block test (`raster[1..16]`).
#[inline(always)]
pub(crate) fn quant_4x4_ac_any_nonzero(w_raster: &[i16; 16], qt: &QuantTable, intra: bool) -> bool {
    let thresh = if intra {
        &qt.zero_thresh_intra
    } else {
        &qt.zero_thresh_inter
    };
    let mut any = 0u16;
    for i in 1..16 {
        any |= u16::from(w_raster[i].unsigned_abs() >= thresh[i]);
    }
    any != 0
}

/// Pure `i32` dead-zone quantization of a 4x4 block in zig-zag order.
///
/// For `FIRST = 1` (Intra_16x16 luma AC / chroma AC), scan position 1 is
/// stored at `out[0]`. Returns the number of non-zero levels (`0..=16-FIRST`).
/// Note: when `0` is returned, `out` is left untouched (callers check `nz == 0`).
#[inline]
pub(crate) fn quant_4x4<const INTRA: bool, const FIRST: usize>(
    w_raster: &[i16; 16],
    qt: &QuantTable,
    out: &mut [i16; 16],
) -> u8 {
    if FIRST == 0 {
        if !INTRA && !quant_4x4_any_nonzero_inter(w_raster, qt) {
            return 0;
        }
    } else if !quant_4x4_ac_any_nonzero(w_raster, qt, INTRA) {
        return 0;
    }

    let thresh = if INTRA { qt.t_intra } else { qt.t_inter };
    let f_nz = qt.f_nz;
    let qbits = qt.qbits;
    let n = 16 - FIRST;
    let mut nz = 0u8;
    for (k, slot) in out.iter_mut().take(n).enumerate() {
        let sk = k + FIRST;
        let coeff = i32::from(w_raster[ZIGZAG4[sk]]);
        let scaled = coeff.abs() * qt.mf_zz[sk];
        if scaled >= thresh {
            let level = ((scaled + f_nz) >> qbits).min(MAX_LEVEL);
            nz += 1;
            *slot = (if coeff < 0 { -level } else { level }) as i16;
        } else {
            *slot = 0;
        }
    }
    for slot in &mut out[n..16] {
        *slot = 0;
    }
    nz
}

/// Quantize the 16 Intra_16x16 luma DC coefficients (zig-zag order).
/// Returns non-zero count.
#[inline]
pub(crate) fn quant_luma_dc(had: &[i32; 16], qt: &QuantTable, out: &mut [i16; 16]) -> u8 {
    let qb = qt.qbits + 2;
    let one = 1i64 << qb;
    let thresh = one - one / 3;
    let f_nz = (one * 7) / 16;
    let mf = i64::from(qt.mf_dc);
    let mut nz = 0u8;
    for (k, slot) in out.iter_mut().enumerate() {
        let coeff = had[ZIGZAG4[k]];
        let scaled = i64::from(coeff.abs()) * mf;
        if scaled >= thresh {
            let level = ((scaled + f_nz) >> qb).min(i64::from(MAX_LEVEL)) as i32;
            nz += 1;
            *slot = (if coeff < 0 { -level } else { level }) as i16;
        } else {
            *slot = 0;
        }
    }
    nz
}

/// Quantize the 4 chroma DC coefficients (raster order). Returns non-zero count.
#[inline]
pub(crate) fn quant_chroma_dc(
    had: &[i32; 4],
    qt_c: &QuantTable,
    intra: bool,
    out: &mut [i16; 4],
) -> u8 {
    let qb = qt_c.qbits + 1;
    let one = 1i64 << qb;
    let thresh = if intra { one - one / 3 } else { one - one / 6 };
    let f_nz = (one * 7) / 16;
    let mf = i64::from(qt_c.mf_dc);
    let mut nz = 0u8;
    for (&coeff, slot) in had.iter().zip(out.iter_mut()) {
        let scaled = i64::from(coeff.abs()) * mf;
        if scaled >= thresh {
            let level = ((scaled + f_nz) >> qb).min(i64::from(MAX_LEVEL)) as i32;
            nz += 1;
            *slot = (if coeff < 0 { -level } else { level }) as i16;
        } else {
            *slot = 0;
        }
    }
    nz
}

/// x264-style coefficient decimation score for a zig-zag quantized 4x4 block.
///
/// Returns `9` immediately if any coefficient has `|level| > 1` (keep block),
/// otherwise sums run-weighted scores for `±1` levels. Callers zero an inter
/// 8x8 luma quadrant when the sum across its 4 sub-blocks is `< 4`, and zero
/// an inter chroma AC plane when the sum across its 4 AC sub-blocks is `< 7`.
#[inline]
pub(crate) fn decimate_score(levels: &[i16; 16], max_coeffs: usize, nz: u8) -> u8 {
    if nz == 0 {
        return 0;
    }
    const TAB: [u8; 16] = [3, 2, 2, 1, 1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    let mut score = 0u8;
    let mut run = 0usize;
    for &lv in levels.iter().take(max_coeffs) {
        if lv == 0 {
            run += 1;
        } else if lv.unsigned_abs() > 1 {
            return 9;
        } else {
            score += TAB[run];
            if score >= 9 {
                return 9;
            }
            run = 0;
        }
    }
    score
}

/// Dequantize, inverse 4x4 integer DCT, add to `pred`, clamp to `0..=255`, and
/// store into `dst`.
///
/// When `dc_override` is `Some(scaled_dc)`, `levels_zz` holds AC coefficients
/// starting at scan index 1 (`levels_zz[0]` -> zig-zag 1) and `scaled_dc` is
/// placed directly into `c[0]`.
#[allow(clippy::too_many_arguments)]
#[inline]
pub(crate) fn dequant_idct4_add<const PS: usize>(
    levels_zz: &[i16; 16],
    nz: u8,
    qt: &QuantTable,
    dc_override: Option<i32>,
    pred: &[u8],
    dst: &mut [u8],
    dst_stride: usize,
) {
    let pred = &pred[..3 * PS + 4];
    let dst = &mut dst[..3 * dst_stride + 4];

    // Fast path 1: zero block.
    if nz == 0 {
        match dc_override {
            None | Some(0) => {
                for r in 0..4 {
                    dst[r * dst_stride..r * dst_stride + 4]
                        .copy_from_slice(&pred[r * PS..r * PS + 4]);
                }
                return;
            }
            Some(dc) => {
                let d = (dc + 32) >> 6;
                for r in 0..4 {
                    let p = &pred[r * PS..r * PS + 4];
                    let o = &mut dst[r * dst_stride..r * dst_stride + 4];
                    for c in 0..4 {
                        o[c] = (i32::from(p[c]) + d).clamp(0, 255) as u8;
                    }
                }
                return;
            }
        }
    }

    // Fast path 2: DC-only block (no AC non-zero).
    if dc_override.is_none() && nz == 1 && levels_zz[0] != 0 {
        let d = (i32::from(levels_zz[0]) * qt.dq_dc + 32) >> 6;
        for r in 0..4 {
            let p = &pred[r * PS..r * PS + 4];
            let o = &mut dst[r * dst_stride..r * dst_stride + 4];
            for c in 0..4 {
                o[c] = (i32::from(p[c]) + d).clamp(0, 255) as u8;
            }
        }
        return;
    }

    // General dequant + 4x4 butterfly IDCT (§8.5.12).
    let mut c = [0i32; 16];
    let first = if let Some(dc) = dc_override {
        c[0] = dc;
        1usize
    } else {
        0usize
    };
    let n = 16 - first;
    for (k, &lv) in levels_zz.iter().take(n).enumerate() {
        if lv != 0 {
            let r = ZIGZAG4[k + first];
            c[r] = i32::from(lv) * qt.dq_raster[r];
        }
    }

    // Horizontal 1D inverse transform.
    let mut h = [0i32; 16];
    for r in 0..4 {
        let a = c[r * 4];
        let b = c[r * 4 + 1];
        let cc = c[r * 4 + 2];
        let d = c[r * 4 + 3];
        let e0 = a + cc;
        let e1 = a - cc;
        let e2 = (b >> 1) - d;
        let e3 = b + (d >> 1);
        h[r * 4] = e0 + e3;
        h[r * 4 + 1] = e1 + e2;
        h[r * 4 + 2] = e1 - e2;
        h[r * 4 + 3] = e0 - e3;
    }

    // Vertical 1D inverse transform + rounding + pred add + clamp.
    for col in 0..4 {
        let a = h[col];
        let b = h[4 + col];
        let cc = h[8 + col];
        let d = h[12 + col];
        let g0 = a + cc;
        let g1 = a - cc;
        let g2 = (b >> 1) - d;
        let g3 = b + (d >> 1);
        let r0 = (g0 + g3 + 32) >> 6;
        let r1 = (g1 + g2 + 32) >> 6;
        let r2 = (g1 - g2 + 32) >> 6;
        let r3 = (g0 - g3 + 32) >> 6;
        dst[col] = (i32::from(pred[col]) + r0).clamp(0, 255) as u8;
        dst[dst_stride + col] = (i32::from(pred[PS + col]) + r1).clamp(0, 255) as u8;
        dst[2 * dst_stride + col] = (i32::from(pred[2 * PS + col]) + r2).clamp(0, 255) as u8;
        dst[3 * dst_stride + col] = (i32::from(pred[3 * PS + col]) + r3).clamp(0, 255) as u8;
    }
}

// ============================================================================
// High Profile 8x8 Integer Transform, Quantization, Decimation & IDCT (§8.5.12)
// ============================================================================

/// ITU-T H.264 Table 8-13: 8x8 frame zig-zag scan (scan index -> raster index).
#[rustfmt::skip]
pub(crate) const ZIGZAG8: [usize; 64] = [
     0,  1,  8, 16,  9,  2,  3, 10,
    17, 24, 32, 25, 18, 11,  4,  5,
    12, 19, 26, 33, 40, 48, 41, 34,
    27, 20, 13,  6,  7, 14, 21, 28,
    35, 42, 49, 56, 57, 50, 43, 36,
    29, 22, 15, 23, 30, 37, 44, 51,
    58, 59, 52, 45, 38, 31, 39, 46,
    53, 60, 61, 54, 47, 55, 62, 63,
];

/// H.264 Table 8-14 `levelScale8x8[qp % 6][cat]` for flat scaling lists.
const LEVEL_SCALE_8X8: [[i32; 6]; 6] = [
    [20, 18, 32, 19, 25, 24],
    [22, 19, 35, 21, 28, 26],
    [26, 23, 42, 24, 33, 31],
    [28, 25, 45, 26, 35, 33],
    [32, 28, 51, 30, 40, 38],
    [36, 32, 58, 34, 46, 43],
];

/// Position category (`(row % 4) * 4 + (col % 4)`) per H.264 Table 8-14.
const POS_CAT_8X8: [usize; 16] = [0, 3, 4, 3, 3, 1, 5, 1, 4, 5, 2, 5, 3, 1, 5, 1];

/// Precomputed High Profile 8x8 quant/dequant table for one QP (flat scaling = 16).
#[derive(Clone, Copy)]
pub(crate) struct QuantTable8 {
    pub qp_div6: u32,
    pub qbits: u32,
    /// Exact forward quantizer multipliers indexed by 8x8 zig-zag scan position.
    pub mf_zz: [i64; 64],
    /// Dead-zone threshold in scaled space (`(1 << qbits) - f_inter`).
    pub t_inter: i64,
    /// Non-zero rounding offset (`7/16 * 2^qbits`) for surviving levels.
    pub f_nz: i64,
    /// `LEVEL_SCALE_8X8[qp % 6][cat] * 16` indexed by 8x8 raster position.
    pub dq_v_raster: [i32; 64],
    /// Exact minimum `|w[r]|` (raster) that quantizes to non-zero for inter.
    pub zero_thresh_inter: [u32; 64],
}

impl QuantTable8 {
    const fn new(qp: u8) -> Self {
        let q = qp as usize;
        let m = q % 6;
        let qp_div6 = (q / 6) as u32;
        // Forward 8x8 uses exact integer `8 * C_8` on rows & cols (64x total),
        // and `idct_8x8` outputs `dequant / 64`, so `qbits = 20 + qp_div6`
        // matches H.264 Table 8-14 flat dequantization to ~0.004% in `i64`.
        let qbits = 20 + qp_div6;
        let one = 1i64 << qbits;
        let f_inter = one / 6;
        let f_nz = (one * 7) / 16;
        let t_inter = (one - f_inter) as u64;

        // Exact squared basis norms `N_u * N_v` as rationals `num / den`:
        // cat0: 64/1, cat1: 83521/1024, cat2: 25/1, cat3: 289/4, cat4: 40/1, cat5: 1445/32.
        const NORM_NUM: [u64; 6] = [64, 83521, 25, 289, 40, 1445];
        const NORM_DEN: [u64; 6] = [1, 1024, 1, 4, 1, 32];

        let mut mf_cat = [0i64; 6];
        let mut c = 0usize;
        while c < 6 {
            let v = LEVEL_SCALE_8X8[m][c] as u64;
            // mf = round(2^22 * NORM_DEN[c] / (NORM_NUM[c] * v))
            let num = (1u64 << 22) * NORM_DEN[c];
            let den = NORM_NUM[c] * v;
            mf_cat[c] = ((num + den / 2) / den) as i64;
            c += 1;
        }

        let mut mf_zz = [0i64; 64];
        let mut k = 0usize;
        while k < 64 {
            let r = ZIGZAG8[k];
            let cat = POS_CAT_8X8[((r >> 3) & 3) * 4 + (r & 3)];
            mf_zz[k] = mf_cat[cat];
            k += 1;
        }

        let mut dq_v_raster = [0i32; 64];
        let mut zero_thresh_inter = [0u32; 64];
        let mut r = 0usize;
        while r < 64 {
            let cat = POS_CAT_8X8[((r >> 3) & 3) * 4 + (r & 3)];
            dq_v_raster[r] = LEVEL_SCALE_8X8[m][cat] * 16;
            let mf = mf_cat[cat] as u64;
            zero_thresh_inter[r] = t_inter.div_ceil(mf) as u32;
            r += 1;
        }

        Self {
            qp_div6,
            qbits,
            mf_zz,
            t_inter: t_inter as i64,
            f_nz,
            dq_v_raster,
            zero_thresh_inter,
        }
    }
}

const fn build_all_quant_tables_8() -> [QuantTable8; 52] {
    let mut tables = [QuantTable8::new(0); 52];
    let mut q = 1usize;
    while q < 52 {
        tables[q] = QuantTable8::new(q as u8);
        q += 1;
    }
    tables
}

pub(crate) static QUANT_TABLES_8: [QuantTable8; 52] = build_all_quant_tables_8();

#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn fdct8_1d(x0: i32, x1: i32, x2: i32, x3: i32, x4: i32, x5: i32, x6: i32, x7: i32) -> [i32; 8] {
    let s0 = x0 + x7;
    let s1 = x1 + x6;
    let s2 = x2 + x5;
    let s3 = x3 + x4;
    let d0 = x0 - x7;
    let d1 = x1 - x6;
    let d2 = x2 - x5;
    let d3 = x3 - x4;

    let a0 = s0 + s3;
    let a1 = s1 + s2;
    let a2 = s0 - s3;
    let a3 = s1 - s2;

    let y0 = (a0 + a1) << 3;
    let y4 = (a0 - a1) << 3;
    let y2 = (a2 << 3) + (a3 << 2);
    let y6 = (a2 << 2) - (a3 << 3);

    let y1 = 12 * d0 + 10 * d1 + 6 * d2 + 3 * d3;
    let y3 = 10 * d0 - 3 * d1 - 12 * d2 - 6 * d3;
    let y5 = 6 * d0 - 12 * d1 + 3 * d2 + 10 * d3;
    let y7 = 3 * d0 - 6 * d1 + 10 * d2 - 12 * d3;

    [y0, y1, y2, y3, y4, y5, y6, y7]
}

/// Forward 8x8 integer DCT of `src - pred` (exact `64 * C_8 * X * C_8^T` in raster order).
#[inline]
pub(crate) fn fdct8_diff<const PS: usize>(src: &[u8], src_stride: usize, pred: &[u8]) -> [i32; 64] {
    let src = &src[..7 * src_stride + 8];
    let pred = &pred[..7 * PS + 8];
    let mut t = [0i32; 64];
    for r in 0..8 {
        let s: &[u8; 8] = src[r * src_stride..r * src_stride + 8].try_into().unwrap();
        let p: &[u8; 8] = pred[r * PS..r * PS + 8].try_into().unwrap();
        let row = fdct8_1d(
            i32::from(s[0]) - i32::from(p[0]),
            i32::from(s[1]) - i32::from(p[1]),
            i32::from(s[2]) - i32::from(p[2]),
            i32::from(s[3]) - i32::from(p[3]),
            i32::from(s[4]) - i32::from(p[4]),
            i32::from(s[5]) - i32::from(p[5]),
            i32::from(s[6]) - i32::from(p[6]),
            i32::from(s[7]) - i32::from(p[7]),
        );
        t[r * 8..r * 8 + 8].copy_from_slice(&row);
    }
    let mut w = [0i32; 64];
    for c in 0..8 {
        let col = fdct8_1d(
            t[c],
            t[8 + c],
            t[16 + c],
            t[24 + c],
            t[32 + c],
            t[40 + c],
            t[48 + c],
            t[56 + c],
        );
        for r in 0..8 {
            w[r * 8 + c] = col[r];
        }
    }
    w
}

/// Branchless zero-block test in raster order for inter 8x8.
#[inline]
fn quant_8x8_any_nonzero_inter(w_raster: &[i32; 64], qt: &QuantTable8) -> bool {
    let mut any = 0u32;
    for (&w, &th) in w_raster.iter().zip(qt.zero_thresh_inter.iter()) {
        any |= u32::from(w.unsigned_abs() >= th);
    }
    any != 0
}

/// Pure-integer dead-zone quantization of an inter 8x8 block into zig-zag order.
/// Returns `(nz, last_pos, sum_abs)` so RD bit estimation needs zero extra scan.
#[inline]
pub(crate) fn quant_8x8_inter(
    w_raster: &[i32; 64],
    qt: &QuantTable8,
    out: &mut [i16; 64],
) -> (u8, usize, u32) {
    if !quant_8x8_any_nonzero_inter(w_raster, qt) {
        return (0, 0, 0);
    }
    let thresh = qt.t_inter;
    let f_nz = qt.f_nz;
    let qbits = qt.qbits;
    let mut nz = 0u8;
    let mut last_pos = 0usize;
    let mut sum_abs = 0u32;
    for (k, slot) in out.iter_mut().enumerate() {
        let coeff = i64::from(w_raster[ZIGZAG8[k]]);
        let scaled = coeff.abs() * qt.mf_zz[k];
        if scaled >= thresh {
            let level = ((scaled + f_nz) >> qbits).min(i64::from(MAX_LEVEL)) as i32;
            nz += 1;
            last_pos = k;
            sum_abs += level as u32;
            *slot = (if coeff < 0 { -level } else { level }) as i16;
        } else {
            *slot = 0;
        }
    }
    (nz, last_pos, sum_abs)
}

/// x264-style inter 8x8 coefficient decimation (`score < 4` -> zero the 8x8 block).
#[inline]
pub(crate) fn decimate_score64(levels: &[i16; 64], nz: u8) -> u8 {
    if nz == 0 {
        return 0;
    }
    const TAB8: [u8; 16] = [3, 3, 3, 3, 2, 2, 2, 2, 2, 2, 2, 2, 1, 1, 1, 1];
    let mut score = 0u8;
    let mut run = 0usize;
    for &lv in levels.iter() {
        if lv == 0 {
            run += 1;
        } else if lv.unsigned_abs() > 1 {
            return 9;
        } else {
            if run < 16 {
                score += TAB8[run];
                if score >= 9 {
                    return 9;
                }
            }
            run = 0;
        }
    }
    score
}

#[allow(clippy::too_many_arguments)]
#[inline(always)]
fn idct8_1d(
    x0: i32,
    x1: i32,
    x2: i32,
    x3: i32,
    x4: i32,
    x5: i32,
    x6: i32,
    x7: i32,
) -> (i32, i32, i32, i32, i32, i32, i32, i32) {
    let a0 = x0 + x4;
    let a2 = x0 - x4;
    let a4 = (x2 >> 1) - x6;
    let a6 = (x6 >> 1) + x2;

    let b0 = a0 + a6;
    let b2 = a2 + a4;
    let b4 = a2 - a4;
    let b6 = a0 - a6;

    let a1 = -x3 + x5 - x7 - (x7 >> 1);
    let a3 = x1 + x7 - x3 - (x3 >> 1);
    let a5 = -x1 + x7 + x5 + (x5 >> 1);
    let a7 = x3 + x5 + x1 + (x1 >> 1);

    let b1 = (a7 >> 2) + a1;
    let b3 = a3 + (a5 >> 2);
    let b5 = (a3 >> 2) - a5;
    let b7 = a7 - (a1 >> 2);

    (b0, b2, b4, b6, b1, b3, b5, b7)
}

/// Spec-exact H.264 §8.5.12 8x8 dequant (flat scaling = 16) + 8x8 IDCT + add to `pred`.
#[inline]
pub(crate) fn dequant_idct8_add<const PS: usize>(
    levels_zz: &[i16; 64],
    nz: u8,
    qt: &QuantTable8,
    pred: &[u8],
    dst: &mut [u8],
    dst_stride: usize,
) {
    let pred = &pred[..7 * PS + 8];
    let dst = &mut dst[..7 * dst_stride + 8];

    if nz == 0 {
        for r in 0..8 {
            dst[r * dst_stride..r * dst_stride + 8].copy_from_slice(&pred[r * PS..r * PS + 8]);
        }
        return;
    }

    let mut b = [0i32; 64];
    let qp_per = qt.qp_div6;
    if qp_per >= 6 {
        let sh = qp_per - 6;
        for (k, &lv) in levels_zz.iter().enumerate() {
            if lv != 0 {
                let r = ZIGZAG8[k];
                b[r] = (i32::from(lv) * qt.dq_v_raster[r]) << sh;
            }
        }
    } else {
        let round = 1i32 << (5 - qp_per);
        let sh = 6 - qp_per;
        for (k, &lv) in levels_zz.iter().enumerate() {
            if lv != 0 {
                let r = ZIGZAG8[k];
                b[r] = (i32::from(lv) * qt.dq_v_raster[r] + round) >> sh;
            }
        }
    }

    b[0] += 32;

    // Row pass.
    for i in 0..8 {
        let s = i * 8;
        let (b0, b2, b4, b6, b1, b3, b5, b7) = idct8_1d(
            b[s],
            b[s + 1],
            b[s + 2],
            b[s + 3],
            b[s + 4],
            b[s + 5],
            b[s + 6],
            b[s + 7],
        );
        b[s] = b0 + b7;
        b[s + 1] = b2 + b5;
        b[s + 2] = b4 + b3;
        b[s + 3] = b6 + b1;
        b[s + 4] = b6 - b1;
        b[s + 5] = b4 - b3;
        b[s + 6] = b2 - b5;
        b[s + 7] = b0 - b7;
    }

    // Column pass + `>> 6` + pred add + clamp.
    for col in 0..8 {
        let (b0, b2, b4, b6, b1, b3, b5, b7) = idct8_1d(
            b[col],
            b[col + 8],
            b[col + 16],
            b[col + 24],
            b[col + 32],
            b[col + 40],
            b[col + 48],
            b[col + 56],
        );
        let r0 = (b0 + b7) >> 6;
        let r1 = (b2 + b5) >> 6;
        let r2 = (b4 + b3) >> 6;
        let r3 = (b6 + b1) >> 6;
        let r4 = (b6 - b1) >> 6;
        let r5 = (b4 - b3) >> 6;
        let r6 = (b2 - b5) >> 6;
        let r7 = (b0 - b7) >> 6;
        dst[col] = (i32::from(pred[col]) + r0).clamp(0, 255) as u8;
        dst[dst_stride + col] = (i32::from(pred[PS + col]) + r1).clamp(0, 255) as u8;
        dst[2 * dst_stride + col] = (i32::from(pred[2 * PS + col]) + r2).clamp(0, 255) as u8;
        dst[3 * dst_stride + col] = (i32::from(pred[3 * PS + col]) + r3).clamp(0, 255) as u8;
        dst[4 * dst_stride + col] = (i32::from(pred[4 * PS + col]) + r4).clamp(0, 255) as u8;
        dst[5 * dst_stride + col] = (i32::from(pred[5 * PS + col]) + r5).clamp(0, 255) as u8;
        dst[6 * dst_stride + col] = (i32::from(pred[6 * PS + col]) + r6).clamp(0, 255) as u8;
        dst[7 * dst_stride + col] = (i32::from(pred[7 * PS + col]) + r7).clamp(0, 255) as u8;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transform_8x8_quant_dequant_roundtrip_accurate() {
        let mut src = [0u8; 64];
        let mut pred = [128u8; 64];
        for r in 0..8 {
            for c in 0..8 {
                src[r * 8 + c] = (80 + r * 12 + c * 9 + ((r ^ c) & 3) * 5) as u8;
                pred[r * 8 + c] = (90 + r * 8 + c * 6) as u8;
            }
        }
        let w = fdct8_diff::<8>(&src, 8, &pred);
        let qt = &QUANT_TABLES_8[12];
        let mut levels = [0i16; 64];
        let (nz, _, _) = quant_8x8_inter(&w, qt, &mut levels);
        assert!(nz > 0);
        let mut rec = [0u8; 64];
        dequant_idct8_add::<8>(&levels, nz, qt, &pred, &mut rec, 8);
        let max_err = src
            .iter()
            .zip(rec.iter())
            .map(|(&a, &b)| a.abs_diff(b))
            .max()
            .unwrap();
        assert!(
            max_err <= 2,
            "expected max_err <= 2 at QP 12, got {max_err}"
        );
    }
}
