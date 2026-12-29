//! Fast flat-scaling H.264 inverse quantization and integer transforms
//! (4x4 IDCT, 8x8 IDCT, 4x4 luma DC Hadamard, 2x2 chroma DC Hadamard)
//! with DC-only shortcuts and direct add-to-plane kernels.

/// Progressive 4x4 zigzag scan: scan index -> raster index (`row * 4 + col`).
pub(crate) const ZIGZAG_4X4: [usize; 16] = [0, 1, 4, 8, 5, 2, 3, 6, 9, 12, 13, 10, 7, 11, 14, 15];

/// Progressive 8x8 zigzag scan: scan index -> raster index (`row * 8 + col`).
#[rustfmt::skip]
pub(crate) const ZIGZAG_8X8: [usize; 64] = [
     0,  1,  8, 16,  9,  2,  3, 10,
    17, 24, 32, 25, 18, 11,  4,  5,
    12, 19, 26, 33, 40, 48, 41, 34,
    27, 20, 13,  6,  7, 14, 21, 28,
    35, 42, 49, 56, 57, 50, 43, 36,
    29, 22, 15, 23, 30, 37, 44, 51,
    58, 59, 52, 45, 38, 31, 39, 46,
    53, 60, 61, 54, 47, 55, 62, 63,
];

/// 4x4 block index (H.264 raster-of-8x8s) -> `(x, y)` luma offset within a 16x16 MB.
pub(crate) const BLK4_XY: [(usize, usize); 16] = [
    (0, 0),
    (4, 0),
    (0, 4),
    (4, 4),
    (8, 0),
    (12, 0),
    (8, 4),
    (12, 4),
    (0, 8),
    (4, 8),
    (0, 12),
    (4, 12),
    (8, 8),
    (12, 8),
    (8, 12),
    (12, 12),
];

/// `(row_4x4, col_4x4)` -> H.264 4x4 block index (0..16).
pub(crate) const RC_TO_BLK4: [[usize; 4]; 4] =
    [[0, 1, 4, 5], [2, 3, 6, 7], [8, 9, 12, 13], [10, 11, 14, 15]];

/// H.264 Table 8-15 `QP_C` mapping.
const QPC_TABLE: [i32; 52] = [
    0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25,
    26, 27, 28, 29, 29, 30, 31, 32, 32, 33, 34, 34, 35, 35, 36, 36, 37, 37, 37, 38, 38, 38, 39, 39,
    39, 39,
];

#[inline(always)]
pub(crate) fn chroma_qp(qp_y: i32, offset: i32) -> i32 {
    QPC_TABLE[(qp_y + offset).clamp(0, 51) as usize]
}

/// Table 8-13 4x4 level scale factors (flat scaling = 16).
const LEVEL_SCALE_4X4: [[i32; 3]; 6] = [
    [10, 13, 16],
    [11, 14, 18],
    [13, 16, 20],
    [14, 18, 23],
    [16, 20, 25],
    [18, 23, 29],
];

/// Precomputed 4x4 flat dequant table indexed by `[qp][scan_pos]` (0..=51, 0..16).
/// Since flat scaling has `scale == 16`, `((c * ls * 16) >> 4) << qp_per == (c * ls) << qp_per`
/// for EVERY `qp` in `0..=51`.
pub(crate) const DEQUANT_4X4_SCAN: [[i32; 16]; 52] = {
    let mut t = [[0i32; 16]; 52];
    let mut qp = 0;
    while qp < 52 {
        let per = (qp / 6) as u32;
        let rem = qp % 6;
        let mut s = 0;
        while s < 16 {
            let raster = ZIGZAG_4X4[s];
            let r = raster >> 2;
            let c = raster & 3;
            let cat = (r & 1) + (c & 1);
            t[qp][s] = LEVEL_SCALE_4X4[rem][cat] << per;
            s += 1;
        }
        qp += 1;
    }
    t
};

/// Table 8-14 8x8 level scale factors.
const LEVEL_SCALE_8X8: [[i32; 6]; 6] = [
    [20, 18, 32, 19, 25, 24],
    [22, 19, 35, 21, 28, 26],
    [26, 23, 42, 24, 33, 31],
    [28, 25, 45, 26, 35, 33],
    [32, 28, 51, 30, 40, 38],
    [36, 32, 58, 34, 46, 43],
];

const POS_CAT_8X8: [usize; 16] = [0, 3, 4, 3, 3, 1, 5, 1, 4, 5, 2, 5, 3, 1, 5, 1];

/// Precomputed 8x8 base scale factor `LEVEL_SCALE_8X8[qp_rem][cat]` indexed by `[qp_rem][scan_pos]`.
pub(crate) const SCALE_8X8_SCAN: [[i32; 64]; 6] = {
    let mut t = [[0i32; 64]; 6];
    let mut rem = 0;
    while rem < 6 {
        let mut s = 0;
        while s < 64 {
            let idx = ZIGZAG_8X8[s];
            let cat = POS_CAT_8X8[((idx >> 3) & 3) * 4 + (idx & 3)];
            t[rem][s] = LEVEL_SCALE_8X8[rem][cat];
            s += 1;
        }
        rem += 1;
    }
    t
};

/// Inverse 4x4 Hadamard + flat dequant for I_16x16 luma DC (`dc` in raster order).
#[inline]
pub(crate) fn idct_dequant_luma_dc(dc: &mut [i32; 16], qp: i32) {
    let mut tmp = [0i32; 16];
    for i in 0..4 {
        let s = i * 4;
        let (a, b, c, d) = (dc[s], dc[s + 1], dc[s + 2], dc[s + 3]);
        tmp[s] = a.wrapping_add(b).wrapping_add(c).wrapping_add(d);
        tmp[s + 1] = a.wrapping_add(b).wrapping_sub(c).wrapping_sub(d);
        tmp[s + 2] = a.wrapping_sub(b).wrapping_sub(c).wrapping_add(d);
        tmp[s + 3] = a.wrapping_sub(b).wrapping_add(c).wrapping_sub(d);
    }
    let qp_per = qp / 6;
    let ls = LEVEL_SCALE_4X4[(qp % 6) as usize][0];
    for j in 0..4 {
        let (a, b, c, d) = (tmp[j], tmp[4 + j], tmp[8 + j], tmp[12 + j]);
        let vals = [
            a.wrapping_add(b).wrapping_add(c).wrapping_add(d),
            a.wrapping_add(b).wrapping_sub(c).wrapping_sub(d),
            a.wrapping_sub(b).wrapping_sub(c).wrapping_add(d),
            a.wrapping_sub(b).wrapping_add(c).wrapping_sub(d),
        ];
        for (r, v) in vals.into_iter().enumerate() {
            dc[r * 4 + j] = if qp_per >= 2 {
                v.wrapping_mul(ls).wrapping_shl((qp_per - 2) as u32)
            } else if qp_per == 1 {
                v.wrapping_mul(ls).wrapping_add(1) >> 1
            } else {
                v.wrapping_mul(ls).wrapping_add(2) >> 2
            };
        }
    }
}

/// Inverse 2x2 Hadamard + flat dequant for 4:2:0 chroma DC (`dc` in raster order).
#[inline]
pub(crate) fn idct_dequant_chroma_dc(dc: &mut [i32; 4], qp: i32) {
    let (c0, c1, c2, c3) = (dc[0], dc[1], dc[2], dc[3]);
    let vals = [
        c0.wrapping_add(c1).wrapping_add(c2).wrapping_add(c3),
        c0.wrapping_sub(c1).wrapping_add(c2).wrapping_sub(c3),
        c0.wrapping_add(c1).wrapping_sub(c2).wrapping_sub(c3),
        c0.wrapping_sub(c1).wrapping_sub(c2).wrapping_add(c3),
    ];
    let qp_per = qp / 6;
    let ls = LEVEL_SCALE_4X4[(qp % 6) as usize][0];
    for (slot, v) in dc.iter_mut().zip(vals) {
        *slot = if qp_per >= 1 {
            v.wrapping_mul(ls).wrapping_shl((qp_per - 1) as u32)
        } else {
            // Spec §8.5.11.2 floors (no rounding term).
            v.wrapping_mul(ls) >> 1
        };
    }
}

/// Add a DC-only 4x4 residual directly onto `plane[base..]` (exact shortcut for `last_pos == 0`).
#[inline(always)]
pub(crate) fn add_idct_4x4_dc(dc: i32, plane: &mut [u8], base: usize, stride: usize) {
    let d = dc.wrapping_add(32) >> 6;
    if d == 0 {
        return;
    }
    for r in 0..4 {
        let off = base + r * stride;
        let row: &mut [u8; 4] = (&mut plane[off..off + 4]).try_into().unwrap();
        for p in row.iter_mut() {
            *p = (i32::from(*p) + d).clamp(0, 255) as u8;
        }
    }
}

/// Run 4x4 integer IDCT in-place and add directly to `plane[base..]`.
#[inline]
pub(crate) fn add_idct_4x4(block: &mut [i32; 16], plane: &mut [u8], base: usize, stride: usize) {
    block[0] = block[0].wrapping_add(32);

    // Horizontal pass (rows), skipping all-zero rows.
    for i in 0..4 {
        let s = i * 4;
        let b0 = block[s];
        let b1 = block[s + 1];
        let b2 = block[s + 2];
        let b3 = block[s + 3];
        if (b0 | b1 | b2 | b3) == 0 {
            continue;
        }
        let z0 = b0.wrapping_add(b2);
        let z1 = b0.wrapping_sub(b2);
        let z2 = (b1 >> 1).wrapping_sub(b3);
        let z3 = b1.wrapping_add(b3 >> 1);
        block[s] = z0.wrapping_add(z3);
        block[s + 1] = z1.wrapping_add(z2);
        block[s + 2] = z1.wrapping_sub(z2);
        block[s + 3] = z0.wrapping_sub(z3);
    }

    // SIMD-friendly vertical pass across all 4 columns, then contiguous 4-byte row add+clip.
    let mut r0 = [0i32; 4];
    let mut r1 = [0i32; 4];
    let mut r2 = [0i32; 4];
    let mut r3 = [0i32; 4];
    for j in 0..4 {
        let b0 = block[j];
        let b1 = block[4 + j];
        let b2 = block[8 + j];
        let b3 = block[12 + j];
        let z0 = b0.wrapping_add(b2);
        let z1 = b0.wrapping_sub(b2);
        let z2 = (b1 >> 1).wrapping_sub(b3);
        let z3 = b1.wrapping_add(b3 >> 1);
        r0[j] = z0.wrapping_add(z3) >> 6;
        r1[j] = z1.wrapping_add(z2) >> 6;
        r2[j] = z1.wrapping_sub(z2) >> 6;
        r3[j] = z0.wrapping_sub(z3) >> 6;
    }
    let rows = [&r0, &r1, &r2, &r3];
    for (r, res) in rows.into_iter().enumerate() {
        let off = base + r * stride;
        let dst: &mut [u8; 4] = (&mut plane[off..off + 4]).try_into().unwrap();
        for j in 0..4 {
            dst[j] = (i32::from(dst[j]) + res[j]).clamp(0, 255) as u8;
        }
    }
}

/// Add a DC-only 8x8 residual directly onto `plane[base..]`.
#[inline(always)]
pub(crate) fn add_idct_8x8_dc(dc: i32, plane: &mut [u8], base: usize, stride: usize) {
    let d = dc.wrapping_add(32) >> 6;
    if d == 0 {
        return;
    }
    for r in 0..8 {
        let off = base + r * stride;
        let row: &mut [u8; 8] = (&mut plane[off..off + 8]).try_into().unwrap();
        for p in row.iter_mut() {
            *p = (i32::from(*p) + d).clamp(0, 255) as u8;
        }
    }
}

#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn idct8_butterfly(
    x0: i32,
    x1: i32,
    x2: i32,
    x3: i32,
    x4: i32,
    x5: i32,
    x6: i32,
    x7: i32,
) -> (i32, i32, i32, i32, i32, i32, i32, i32) {
    let a0 = x0.wrapping_add(x4);
    let a2 = x0.wrapping_sub(x4);
    let a4 = (x2 >> 1).wrapping_sub(x6);
    let a6 = (x6 >> 1).wrapping_add(x2);

    let b0 = a0.wrapping_add(a6);
    let b2 = a2.wrapping_add(a4);
    let b4 = a2.wrapping_sub(a4);
    let b6 = a0.wrapping_sub(a6);

    let a1 = 0i32
        .wrapping_sub(x3)
        .wrapping_add(x5)
        .wrapping_sub(x7)
        .wrapping_sub(x7 >> 1);
    let a3 = x1.wrapping_add(x7).wrapping_sub(x3).wrapping_sub(x3 >> 1);
    let a5 = 0i32
        .wrapping_sub(x1)
        .wrapping_add(x7)
        .wrapping_add(x5)
        .wrapping_add(x5 >> 1);
    let a7 = x3.wrapping_add(x5).wrapping_add(x1).wrapping_add(x1 >> 1);

    let b1 = (a7 >> 2).wrapping_add(a1);
    let b3 = a3.wrapping_add(a5 >> 2);
    let b5 = (a3 >> 2).wrapping_sub(a5);
    let b7 = a7.wrapping_sub(a1 >> 2);

    (b0, b2, b4, b6, b1, b3, b5, b7)
}

/// Run 8x8 integer IDCT in-place and add directly to `plane[base..]`.
/// `row_mask` has bit `r` set for each row containing non-zero coefficients
/// (row 0 is always processed because `+32` rounding is added to `block[0]`).
#[inline]
pub(crate) fn add_idct_8x8(
    block: &mut [i32; 64],
    row_mask: u8,
    plane: &mut [u8],
    base: usize,
    stride: usize,
) {
    block[0] = block[0].wrapping_add(32);
    let active_rows = row_mask | 1;

    // Row pass (skip completely empty rows)
    for i in 0..8 {
        if (active_rows >> i) & 1 == 0 {
            continue;
        }
        let s = i * 8;
        let (b0, b2, b4, b6, b1, b3, b5, b7) = idct8_butterfly(
            block[s],
            block[s + 1],
            block[s + 2],
            block[s + 3],
            block[s + 4],
            block[s + 5],
            block[s + 6],
            block[s + 7],
        );
        block[s] = b0.wrapping_add(b7);
        block[s + 1] = b2.wrapping_add(b5);
        block[s + 2] = b4.wrapping_add(b3);
        block[s + 3] = b6.wrapping_add(b1);
        block[s + 4] = b6.wrapping_sub(b1);
        block[s + 5] = b4.wrapping_sub(b3);
        block[s + 6] = b2.wrapping_sub(b5);
        block[s + 7] = b0.wrapping_sub(b7);
    }

    // SIMD-friendly column pass in-place across all 8 columns,
    // followed by 8 contiguous row-wise clip+add updates.
    for j in 0..8 {
        let (b0, b2, b4, b6, b1, b3, b5, b7) = idct8_butterfly(
            block[j],
            block[j + 8],
            block[j + 16],
            block[j + 24],
            block[j + 32],
            block[j + 40],
            block[j + 48],
            block[j + 56],
        );
        block[j] = b0.wrapping_add(b7) >> 6;
        block[j + 8] = b2.wrapping_add(b5) >> 6;
        block[j + 16] = b4.wrapping_add(b3) >> 6;
        block[j + 24] = b6.wrapping_add(b1) >> 6;
        block[j + 32] = b6.wrapping_sub(b1) >> 6;
        block[j + 40] = b4.wrapping_sub(b3) >> 6;
        block[j + 48] = b2.wrapping_sub(b5) >> 6;
        block[j + 56] = b0.wrapping_sub(b7) >> 6;
    }
    for r in 0..8 {
        let off = base + r * stride;
        let dst: &mut [u8; 8] = (&mut plane[off..off + 8]).try_into().unwrap();
        let res: &[i32; 8] = block[r * 8..r * 8 + 8].try_into().unwrap();
        for j in 0..8 {
            dst[j] = (i32::from(dst[j]) + res[j]).clamp(0, 255) as u8;
        }
    }
}
