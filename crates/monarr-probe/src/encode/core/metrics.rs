//! Auto-vectorizable safe-Rust pixel distortion and variance kernels.
//! Uses column-wise `[u16; 16]` / `[u16; 8]` accumulation and tree reductions
//! so LLVM lowers them to NEON `uabd` + `uaddw` + `urhadd` with zero scalar
//! lane extraction.

#[inline(always)]
fn reduce_u16_16(acc: [u16; 16]) -> u32 {
    let mut s8 = [0u16; 8];
    for i in 0..8 {
        s8[i] = acc[i] + acc[i + 8];
    }
    let mut s4 = [0u16; 4];
    for i in 0..4 {
        s4[i] = s8[i] + s8[i + 4];
    }
    u32::from(s4[0]) + u32::from(s4[1]) + u32::from(s4[2]) + u32::from(s4[3])
}

#[inline(always)]
fn reduce_u16_8(acc: [u16; 8]) -> u32 {
    let s0 = acc[0] + acc[4];
    let s1 = acc[1] + acc[5];
    let s2 = acc[2] + acc[6];
    let s3 = acc[3] + acc[7];
    u32::from(s0) + u32::from(s1) + u32::from(s2) + u32::from(s3)
}

#[inline(always)]
fn sad_4rows_16(a: &[u8], a_stride: usize, b: &[u8], b_stride: usize) -> u32 {
    let a = &a[..3 * a_stride + 16];
    let b = &b[..3 * b_stride + 16];
    let a0: &[u8; 16] = a[..16].try_into().unwrap();
    let a1: &[u8; 16] = a[a_stride..a_stride + 16].try_into().unwrap();
    let a2: &[u8; 16] = a[2 * a_stride..2 * a_stride + 16].try_into().unwrap();
    let a3: &[u8; 16] = a[3 * a_stride..3 * a_stride + 16].try_into().unwrap();
    let b0: &[u8; 16] = b[..16].try_into().unwrap();
    let b1: &[u8; 16] = b[b_stride..b_stride + 16].try_into().unwrap();
    let b2: &[u8; 16] = b[2 * b_stride..2 * b_stride + 16].try_into().unwrap();
    let b3: &[u8; 16] = b[3 * b_stride..3 * b_stride + 16].try_into().unwrap();
    let mut acc = [0u16; 16];
    for c in 0..16 {
        acc[c] = u16::from(a0[c].abs_diff(b0[c]))
            + u16::from(a1[c].abs_diff(b1[c]))
            + u16::from(a2[c].abs_diff(b2[c]))
            + u16::from(a3[c].abs_diff(b3[c]));
    }
    reduce_u16_16(acc)
}

#[inline(always)]
fn sad_4rows_16_avg(s: &[u8], s_stride: usize, p0: &[u8], p1: &[u8], r_stride: usize) -> u32 {
    let s = &s[..3 * s_stride + 16];
    let p0 = &p0[..3 * r_stride + 16];
    let p1 = &p1[..3 * r_stride + 16];
    let s0: &[u8; 16] = s[..16].try_into().unwrap();
    let s1: &[u8; 16] = s[s_stride..s_stride + 16].try_into().unwrap();
    let s2: &[u8; 16] = s[2 * s_stride..2 * s_stride + 16].try_into().unwrap();
    let s3: &[u8; 16] = s[3 * s_stride..3 * s_stride + 16].try_into().unwrap();
    let p00: &[u8; 16] = p0[..16].try_into().unwrap();
    let p01: &[u8; 16] = p0[r_stride..r_stride + 16].try_into().unwrap();
    let p02: &[u8; 16] = p0[2 * r_stride..2 * r_stride + 16].try_into().unwrap();
    let p03: &[u8; 16] = p0[3 * r_stride..3 * r_stride + 16].try_into().unwrap();
    let p10: &[u8; 16] = p1[..16].try_into().unwrap();
    let p11: &[u8; 16] = p1[r_stride..r_stride + 16].try_into().unwrap();
    let p12: &[u8; 16] = p1[2 * r_stride..2 * r_stride + 16].try_into().unwrap();
    let p13: &[u8; 16] = p1[3 * r_stride..3 * r_stride + 16].try_into().unwrap();
    let mut acc = [0u16; 16];
    for c in 0..16 {
        let m0 = ((u16::from(p00[c]) + u16::from(p10[c]) + 1) >> 1) as u8;
        let m1 = ((u16::from(p01[c]) + u16::from(p11[c]) + 1) >> 1) as u8;
        let m2 = ((u16::from(p02[c]) + u16::from(p12[c]) + 1) >> 1) as u8;
        let m3 = ((u16::from(p03[c]) + u16::from(p13[c]) + 1) >> 1) as u8;
        acc[c] = u16::from(s0[c].abs_diff(m0))
            + u16::from(s1[c].abs_diff(m1))
            + u16::from(s2[c].abs_diff(m2))
            + u16::from(s3[c].abs_diff(m3));
    }
    reduce_u16_16(acc)
}

/// SAD of a 16x16 block between `a` and `b`.
#[allow(dead_code)]
#[inline]
pub(crate) fn sad_16x16(a: &[u8], a_stride: usize, b: &[u8], b_stride: usize) -> u32 {
    let a = &a[..15 * a_stride + 16];
    let b = &b[..15 * b_stride + 16];
    sad_4rows_16(a, a_stride, b, b_stride)
        + sad_4rows_16(&a[4 * a_stride..], a_stride, &b[4 * b_stride..], b_stride)
        + sad_4rows_16(&a[8 * a_stride..], a_stride, &b[8 * b_stride..], b_stride)
        + sad_4rows_16(&a[12 * a_stride..], a_stride, &b[12 * b_stride..], b_stride)
}

/// SAD of a 16x16 block with early exit checked every 4 rows.
/// When the returned value exceeds `limit`, it is a valid lower bound.
#[inline]
pub(crate) fn sad_16x16_limit(
    a: &[u8],
    a_stride: usize,
    b: &[u8],
    b_stride: usize,
    limit: u32,
) -> u32 {
    let a = &a[..15 * a_stride + 16];
    let b = &b[..15 * b_stride + 16];
    let mut sum = sad_4rows_16(a, a_stride, b, b_stride);
    if sum > limit {
        return sum;
    }
    sum += sad_4rows_16(&a[4 * a_stride..], a_stride, &b[4 * b_stride..], b_stride);
    if sum > limit {
        return sum;
    }
    sum += sad_4rows_16(&a[8 * a_stride..], a_stride, &b[8 * b_stride..], b_stride);
    if sum > limit {
        return sum;
    }
    sum + sad_4rows_16(&a[12 * a_stride..], a_stride, &b[12 * b_stride..], b_stride)
}

/// SAD between a 16x16 source block and the rounded mean `((p0 + p1 + 1) >> 1)`
/// of two reference blocks at `ref_stride`, with early exit every 4 rows.
#[inline]
pub(crate) fn sad_16x16_avg_limit(
    src: &[u8],
    src_stride: usize,
    p0: &[u8],
    p1: &[u8],
    ref_stride: usize,
    limit: u32,
) -> u32 {
    let src = &src[..15 * src_stride + 16];
    let p0 = &p0[..15 * ref_stride + 16];
    let p1 = &p1[..15 * ref_stride + 16];
    let mut sum = sad_4rows_16_avg(src, src_stride, p0, p1, ref_stride);
    if sum > limit {
        return sum;
    }
    sum += sad_4rows_16_avg(
        &src[4 * src_stride..],
        src_stride,
        &p0[4 * ref_stride..],
        &p1[4 * ref_stride..],
        ref_stride,
    );
    if sum > limit {
        return sum;
    }
    sum += sad_4rows_16_avg(
        &src[8 * src_stride..],
        src_stride,
        &p0[8 * ref_stride..],
        &p1[8 * ref_stride..],
        ref_stride,
    );
    if sum > limit {
        return sum;
    }
    sum + sad_4rows_16_avg(
        &src[12 * src_stride..],
        src_stride,
        &p0[12 * ref_stride..],
        &p1[12 * ref_stride..],
        ref_stride,
    )
}

#[inline(always)]
fn sad_4rows_8(a: &[u8], a_stride: usize, b: &[u8], b_stride: usize) -> [u16; 8] {
    let a = &a[..3 * a_stride + 8];
    let b = &b[..3 * b_stride + 8];
    let a0: &[u8; 8] = a[..8].try_into().unwrap();
    let a1: &[u8; 8] = a[a_stride..a_stride + 8].try_into().unwrap();
    let a2: &[u8; 8] = a[2 * a_stride..2 * a_stride + 8].try_into().unwrap();
    let a3: &[u8; 8] = a[3 * a_stride..3 * a_stride + 8].try_into().unwrap();
    let b0: &[u8; 8] = b[..8].try_into().unwrap();
    let b1: &[u8; 8] = b[b_stride..b_stride + 8].try_into().unwrap();
    let b2: &[u8; 8] = b[2 * b_stride..2 * b_stride + 8].try_into().unwrap();
    let b3: &[u8; 8] = b[3 * b_stride..3 * b_stride + 8].try_into().unwrap();
    let mut acc = [0u16; 8];
    for c in 0..8 {
        acc[c] = u16::from(a0[c].abs_diff(b0[c]))
            + u16::from(a1[c].abs_diff(b1[c]))
            + u16::from(a2[c].abs_diff(b2[c]))
            + u16::from(a3[c].abs_diff(b3[c]));
    }
    acc
}

/// SAD of a 16x8 block with early exit checked after 4 rows.
#[inline]
pub(crate) fn sad_16x8_limit(
    a: &[u8],
    a_stride: usize,
    b: &[u8],
    b_stride: usize,
    limit: u32,
) -> u32 {
    let a = &a[..7 * a_stride + 16];
    let b = &b[..7 * b_stride + 16];
    let sum = sad_4rows_16(a, a_stride, b, b_stride);
    if sum > limit {
        return sum;
    }
    sum + sad_4rows_16(&a[4 * a_stride..], a_stride, &b[4 * b_stride..], b_stride)
}

/// SAD between a 16x8 source block and the rounded mean of two reference blocks.
#[inline]
pub(crate) fn sad_16x8_avg_limit(
    src: &[u8],
    src_stride: usize,
    p0: &[u8],
    p1: &[u8],
    ref_stride: usize,
    limit: u32,
) -> u32 {
    let src = &src[..7 * src_stride + 16];
    let p0 = &p0[..7 * ref_stride + 16];
    let p1 = &p1[..7 * ref_stride + 16];
    let sum = sad_4rows_16_avg(src, src_stride, p0, p1, ref_stride);
    if sum > limit {
        return sum;
    }
    sum + sad_4rows_16_avg(
        &src[4 * src_stride..],
        src_stride,
        &p0[4 * ref_stride..],
        &p1[4 * ref_stride..],
        ref_stride,
    )
}

#[inline(always)]
fn sad_4rows_8_avg(s: &[u8], s_stride: usize, p0: &[u8], p1: &[u8], r_stride: usize) -> [u16; 8] {
    let s = &s[..3 * s_stride + 8];
    let p0 = &p0[..3 * r_stride + 8];
    let p1 = &p1[..3 * r_stride + 8];
    let s0: &[u8; 8] = s[..8].try_into().unwrap();
    let s1: &[u8; 8] = s[s_stride..s_stride + 8].try_into().unwrap();
    let s2: &[u8; 8] = s[2 * s_stride..2 * s_stride + 8].try_into().unwrap();
    let s3: &[u8; 8] = s[3 * s_stride..3 * s_stride + 8].try_into().unwrap();
    let p00: &[u8; 8] = p0[..8].try_into().unwrap();
    let p01: &[u8; 8] = p0[r_stride..r_stride + 8].try_into().unwrap();
    let p02: &[u8; 8] = p0[2 * r_stride..2 * r_stride + 8].try_into().unwrap();
    let p03: &[u8; 8] = p0[3 * r_stride..3 * r_stride + 8].try_into().unwrap();
    let p10: &[u8; 8] = p1[..8].try_into().unwrap();
    let p11: &[u8; 8] = p1[r_stride..r_stride + 8].try_into().unwrap();
    let p12: &[u8; 8] = p1[2 * r_stride..2 * r_stride + 8].try_into().unwrap();
    let p13: &[u8; 8] = p1[3 * r_stride..3 * r_stride + 8].try_into().unwrap();
    let mut acc = [0u16; 8];
    for c in 0..8 {
        let m0 = ((u16::from(p00[c]) + u16::from(p10[c]) + 1) >> 1) as u8;
        let m1 = ((u16::from(p01[c]) + u16::from(p11[c]) + 1) >> 1) as u8;
        let m2 = ((u16::from(p02[c]) + u16::from(p12[c]) + 1) >> 1) as u8;
        let m3 = ((u16::from(p03[c]) + u16::from(p13[c]) + 1) >> 1) as u8;
        acc[c] = u16::from(s0[c].abs_diff(m0))
            + u16::from(s1[c].abs_diff(m1))
            + u16::from(s2[c].abs_diff(m2))
            + u16::from(s3[c].abs_diff(m3));
    }
    acc
}

/// SAD of an 8x16 block with early exit checked after 8 rows.
#[inline]
pub(crate) fn sad_8x16_limit(
    a: &[u8],
    a_stride: usize,
    b: &[u8],
    b_stride: usize,
    limit: u32,
) -> u32 {
    let a = &a[..15 * a_stride + 8];
    let b = &b[..15 * b_stride + 8];
    let r0 = sad_4rows_8(a, a_stride, b, b_stride);
    let r1 = sad_4rows_8(&a[4 * a_stride..], a_stride, &b[4 * b_stride..], b_stride);
    let mut top = [0u16; 8];
    for c in 0..8 {
        top[c] = r0[c] + r1[c];
    }
    let sum = reduce_u16_8(top);
    if sum > limit {
        return sum;
    }
    let r2 = sad_4rows_8(&a[8 * a_stride..], a_stride, &b[8 * b_stride..], b_stride);
    let r3 = sad_4rows_8(&a[12 * a_stride..], a_stride, &b[12 * b_stride..], b_stride);
    let mut bot = [0u16; 8];
    for c in 0..8 {
        bot[c] = r2[c] + r3[c];
    }
    sum + reduce_u16_8(bot)
}

/// SAD between an 8x16 source block and the rounded mean of two reference blocks.
#[inline]
pub(crate) fn sad_8x16_avg_limit(
    src: &[u8],
    src_stride: usize,
    p0: &[u8],
    p1: &[u8],
    ref_stride: usize,
    limit: u32,
) -> u32 {
    let src = &src[..15 * src_stride + 8];
    let p0 = &p0[..15 * ref_stride + 8];
    let p1 = &p1[..15 * ref_stride + 8];
    let r0 = sad_4rows_8_avg(src, src_stride, p0, p1, ref_stride);
    let r1 = sad_4rows_8_avg(
        &src[4 * src_stride..],
        src_stride,
        &p0[4 * ref_stride..],
        &p1[4 * ref_stride..],
        ref_stride,
    );
    let mut top = [0u16; 8];
    for c in 0..8 {
        top[c] = r0[c] + r1[c];
    }
    let sum = reduce_u16_8(top);
    if sum > limit {
        return sum;
    }
    let r2 = sad_4rows_8_avg(
        &src[8 * src_stride..],
        src_stride,
        &p0[8 * ref_stride..],
        &p1[8 * ref_stride..],
        ref_stride,
    );
    let r3 = sad_4rows_8_avg(
        &src[12 * src_stride..],
        src_stride,
        &p0[12 * ref_stride..],
        &p1[12 * ref_stride..],
        ref_stride,
    );
    let mut bot = [0u16; 8];
    for c in 0..8 {
        bot[c] = r2[c] + r3[c];
    }
    sum + reduce_u16_8(bot)
}

/// SAD of an 8x8 block.
#[inline]
pub(crate) fn sad_8x8(a: &[u8], a_stride: usize, b: &[u8], b_stride: usize) -> u32 {
    let a = &a[..7 * a_stride + 8];
    let b = &b[..7 * b_stride + 8];
    let top = sad_4rows_8(a, a_stride, b, b_stride);
    let bot = sad_4rows_8(&a[4 * a_stride..], a_stride, &b[4 * b_stride..], b_stride);
    let mut acc = [0u16; 8];
    for c in 0..8 {
        acc[c] = top[c] + bot[c];
    }
    reduce_u16_8(acc)
}

/// SAD between an 8x8 source block and the rounded mean of two reference blocks.
#[inline]
pub(crate) fn sad_8x8_avg(
    src: &[u8],
    src_stride: usize,
    p0: &[u8],
    p1: &[u8],
    ref_stride: usize,
) -> u32 {
    let src = &src[..7 * src_stride + 8];
    let p0 = &p0[..7 * ref_stride + 8];
    let p1 = &p1[..7 * ref_stride + 8];
    let top = sad_4rows_8_avg(src, src_stride, p0, p1, ref_stride);
    let bot = sad_4rows_8_avg(
        &src[4 * src_stride..],
        src_stride,
        &p0[4 * ref_stride..],
        &p1[4 * ref_stride..],
        ref_stride,
    );
    let mut acc = [0u16; 8];
    for c in 0..8 {
        acc[c] = top[c] + bot[c];
    }
    reduce_u16_8(acc)
}

/// SAD of a 4x4 block.
#[allow(dead_code)]
#[inline]
pub(crate) fn sad_4x4(a: &[u8], a_stride: usize, b: &[u8], b_stride: usize) -> u32 {
    let a = &a[..3 * a_stride + 4];
    let b = &b[..3 * b_stride + 4];
    let mut sum = 0u32;
    let mut ao = 0usize;
    let mut bo = 0usize;
    for _ in 0..4 {
        let ra: &[u8; 4] = a[ao..ao + 4].try_into().unwrap();
        let rb: &[u8; 4] = b[bo..bo + 4].try_into().unwrap();
        sum += u32::from(ra[0].abs_diff(rb[0]))
            + u32::from(ra[1].abs_diff(rb[1]))
            + u32::from(ra[2].abs_diff(rb[2]))
            + u32::from(ra[3].abs_diff(rb[3]));
        ao += a_stride;
        bo += b_stride;
    }
    sum
}

/// Un-halved SATD of a 4x4 block in `i16`.
#[allow(clippy::needless_range_loop)]
#[inline(always)]
fn satd_4x4_raw(a: &[u8], a_stride: usize, b: &[u8], b_stride: usize) -> u32 {
    let a = &a[..3 * a_stride + 4];
    let b = &b[..3 * b_stride + 4];
    let mut t = [[0i16; 4]; 4];
    for r in 0..4 {
        let ra: &[u8; 4] = a[r * a_stride..r * a_stride + 4].try_into().unwrap();
        let rb: &[u8; 4] = b[r * b_stride..r * b_stride + 4].try_into().unwrap();
        let d0 = i16::from(ra[0]) - i16::from(rb[0]);
        let d1 = i16::from(ra[1]) - i16::from(rb[1]);
        let d2 = i16::from(ra[2]) - i16::from(rb[2]);
        let d3 = i16::from(ra[3]) - i16::from(rb[3]);
        let (s0, s1, x0, x1) = (d0 + d3, d1 + d2, d0 - d3, d1 - d2);
        t[r] = [s0 + s1, x0 + x1, s0 - s1, x0 - x1];
    }
    let mut sum = 0u32;
    for c in 0..4 {
        let (a0, a1, a2, a3) = (t[0][c], t[1][c], t[2][c], t[3][c]);
        let (s0, s1, x0, x1) = (a0 + a3, a1 + a2, a0 - a3, a1 - a2);
        sum += u32::from((s0 + s1).unsigned_abs())
            + u32::from((x0 + x1).unsigned_abs())
            + u32::from((s0 - s1).unsigned_abs())
            + u32::from((x0 - x1).unsigned_abs());
    }
    sum
}

/// 4x4 SATD scaled to SAD units (rounded up halving).
#[inline]
pub(crate) fn satd_4x4(a: &[u8], a_stride: usize, b: &[u8], b_stride: usize) -> u32 {
    satd_4x4_raw(a, a_stride, b, b_stride).div_ceil(2)
}

/// Un-halved SATD of a `W x 4` horizontal strip (`W` = 8 or 16).
#[inline(always)]
fn satd_strip<const W: usize>(a: &[u8], a_stride: usize, b: &[u8], b_stride: usize) -> u32 {
    let mut d = [[0i16; W]; 4];
    for r in 0..4 {
        let ra: &[u8; W] = a[r * a_stride..].first_chunk().expect("a row");
        let rb: &[u8; W] = b[r * b_stride..].first_chunk().expect("b row");
        for c in 0..W {
            d[r][c] = i16::from(ra[c]) - i16::from(rb[c]);
        }
    }
    let mut v = [[0i16; W]; 4];
    for c in 0..W {
        let (a0, a1, a2, a3) = (d[0][c], d[1][c], d[2][c], d[3][c]);
        let (s0, s1, x0, x1) = (a0 + a3, a1 + a2, a0 - a3, a1 - a2);
        v[0][c] = s0 + s1;
        v[1][c] = x0 + x1;
        v[2][c] = s0 - s1;
        v[3][c] = x0 - x1;
    }
    let mut sum = 0u32;
    for row in &v {
        let mut acc = 0u32;
        let mut c = 0usize;
        while c < W {
            let (s0, s1, x0, x1) = (
                row[c] + row[c + 3],
                row[c + 1] + row[c + 2],
                row[c] - row[c + 3],
                row[c + 1] - row[c + 2],
            );
            acc += u32::from((s0 + s1).unsigned_abs())
                + u32::from((x0 + x1).unsigned_abs())
                + u32::from((s0 - s1).unsigned_abs())
                + u32::from((x0 - x1).unsigned_abs());
            c += 4;
        }
        sum += acc;
    }
    sum
}

/// 8x8 SATD scaled to SAD units.
#[inline]
pub(crate) fn satd_8x8(a: &[u8], a_stride: usize, b: &[u8], b_stride: usize) -> u32 {
    let raw = satd_strip::<8>(a, a_stride, b, b_stride)
        + satd_strip::<8>(&a[4 * a_stride..], a_stride, &b[4 * b_stride..], b_stride);
    raw.div_ceil(2)
}

/// 16x16 SATD scaled to SAD units.
#[inline]
pub(crate) fn satd_16x16(a: &[u8], a_stride: usize, b: &[u8], b_stride: usize) -> u32 {
    let mut raw = 0u32;
    for by in (0..16).step_by(4) {
        raw += satd_strip::<16>(&a[by * a_stride..], a_stride, &b[by * b_stride..], b_stride);
    }
    raw.div_ceil(2)
}

/// 16x16 SATD against the rounded average of two reference planes (`p0`, `p1`).
#[inline]
pub(crate) fn satd_16x16_avg(
    src: &[u8],
    src_stride: usize,
    p0: &[u8],
    p1: &[u8],
    ref_stride: usize,
) -> u32 {
    let mut pred = [0u8; 256];
    for r in 0..16 {
        let r0: &[u8; 16] = p0[r * ref_stride..].first_chunk().expect("p0 row 16");
        let r1: &[u8; 16] = p1[r * ref_stride..].first_chunk().expect("p1 row 16");
        let out = &mut pred[r * 16..r * 16 + 16];
        for c in 0..16 {
            out[c] = ((u16::from(r0[c]) + u16::from(r1[c]) + 1) >> 1) as u8;
        }
    }
    satd_16x16(src, src_stride, &pred, 16)
}

/// SSD of an 8x8 block (auto-vectorizable, used for 8x8 vs 4x4 RD decisions).
#[inline]
pub(crate) fn ssd_8x8(a: &[u8], a_stride: usize, b: &[u8], b_stride: usize) -> u32 {
    let a = &a[..7 * a_stride + 8];
    let b = &b[..7 * b_stride + 8];
    let mut sum = 0u32;
    for r in 0..8 {
        let ra: &[u8; 8] = a[r * a_stride..r * a_stride + 8].try_into().unwrap();
        let rb: &[u8; 8] = b[r * b_stride..r * b_stride + 8].try_into().unwrap();
        let mut row = 0u32;
        for c in 0..8 {
            let d = i32::from(ra[c]) - i32::from(rb[c]);
            row += (d * d) as u32;
        }
        sum += row;
    }
    sum
}

/// 256 * variance of a 16x16 luma block (`sum(x^2) - sum(x)^2 / 256`),
/// auto-vectorizable safe Rust for variance-based adaptive quantization (AQ).
#[inline]
pub(crate) fn var_16x16(src: &[u8], stride: usize) -> u32 {
    let src = &src[..15 * stride + 16];
    let mut sum_col = [0u16; 16];
    let mut sq_col = [0u32; 16];
    for r in 0..16 {
        let row: &[u8; 16] = src[r * stride..r * stride + 16].try_into().unwrap();
        for c in 0..16 {
            let v = u16::from(row[c]);
            sum_col[c] += v;
            sq_col[c] += u32::from(v) * u32::from(v);
        }
    }
    let mut sum = 0u32;
    let mut sq = 0u32;
    for c in 0..16 {
        sum += u32::from(sum_col[c]);
        sq += sq_col[c];
    }
    sq.saturating_sub((sum * sum) >> 8)
}

/// SSD of a 16x16 block (available for RDO & tests).
#[allow(dead_code)]
#[inline]
pub(crate) fn ssd_16x16(a: &[u8], a_stride: usize, b: &[u8], b_stride: usize) -> u32 {
    let mut sum = 0u32;
    for r in 0..16 {
        let ra: &[u8; 16] = a[r * a_stride..].first_chunk().expect("a row 16");
        let rb: &[u8; 16] = b[r * b_stride..].first_chunk().expect("b row 16");
        let mut row = 0u32;
        for c in 0..16 {
            let d = i32::from(ra[c]) - i32::from(rb[c]);
            row += (d * d) as u32;
        }
        sum += row;
    }
    sum
}
