//! Safe-Rust, 128-bit NEON & SWAR motion compensation kernels operating on
//! border-padded 4:2:0 reference planes (zero per-pixel boundary clamping).
//!
//! Width-8 luma/chroma paths batch 2 rows (16 pixels) and width-4 paths batch
//! 4 rows (16 pixels) into fixed 16-byte arrays so LLVM emits 128-bit NEON
//! (`umull`/`umlal`/`sqshrun`/`rshrn`) at `opt-level=2`; bi-pred averaging and
//! implicit weighting use branchless 64-bit SWAR.

use super::dpb::{PAD_UV, PAD_Y};

#[inline(always)]
fn clip_u8(v: i32) -> u8 {
    v.clamp(0, 255) as u8
}

#[inline(always)]
fn clip_u8_i16(v: i16) -> u8 {
    v.clamp(0, 255) as u8
}

/// Exact rounding average `(a + b + 1) >> 1` for 8 bytes in 4 ALU instructions.
#[inline(always)]
fn avg_u8x8(a: [u8; 8], b: [u8; 8]) -> [u8; 8] {
    let x = u64::from_ne_bytes(a);
    let y = u64::from_ne_bytes(b);
    let r = (x | y) - (((x ^ y) & 0xFEFE_FEFE_FEFE_FEFE) >> 1);
    r.to_ne_bytes()
}

/// Exact rounding average `(a + b + 1) >> 1` for 4 bytes in 4 ALU instructions.
#[inline(always)]
fn avg_u8x4(a: [u8; 4], b: [u8; 4]) -> [u8; 4] {
    let x = u32::from_ne_bytes(a);
    let y = u32::from_ne_bytes(b);
    let r = (x | y) - (((x ^ y) & 0xFEFE_FEFE) >> 1);
    r.to_ne_bytes()
}

/// Exact SWAR weighted blend `((a * w0 + b * w1 + round) >> shift)` for 8 bytes
/// when `255 * (w0 + w1) + round <= 65535` (holds for chroma 1D and implicit bi-pred).
#[inline(always)]
fn blend_u8x8(a: [u8; 8], b: [u8; 8], w0: u64, w1: u64, round_splat: u64, shift: u32) -> [u8; 8] {
    const LO: u64 = 0x00FF_00FF_00FF_00FF;
    let x = u64::from_le_bytes(a);
    let y = u64::from_le_bytes(b);
    let lo = (((x & LO) * w0 + (y & LO) * w1 + round_splat) >> shift) & LO;
    let hi = ((((x >> 8) & LO) * w0 + ((y >> 8) & LO) * w1 + round_splat) >> shift) & LO;
    (lo | (hi << 8)).to_le_bytes()
}

/// Exact SWAR weighted blend for 4 bytes (`255 * (w0 + w1) + round <= 65535`).
#[inline(always)]
fn blend_u8x4(a: [u8; 4], b: [u8; 4], w0: u32, w1: u32, round_splat: u32, shift: u32) -> [u8; 4] {
    const LO: u32 = 0x00FF_00FF;
    let x = u32::from_le_bytes(a);
    let y = u32::from_le_bytes(b);
    let lo = (((x & LO) * w0 + (y & LO) * w1 + round_splat) >> shift) & LO;
    let hi = ((((x >> 8) & LO) * w0 + ((y >> 8) & LO) * w1 + round_splat) >> shift) & LO;
    (lo | (hi << 8)).to_le_bytes()
}

/// Clamp integer luma coordinates once per partition so every 6-tap access
/// `[ix - 2 .. ix + w + 2]` stays inside the `PAD_Y`-padded reference plane
/// while reading identical edge-replicated pixels to H.264 per-pixel clamping.
#[inline(always)]
fn clamp_luma_origin(ix: i32, iy: i32, coded_w: usize, coded_h: usize) -> (usize, usize) {
    let cx = ix.clamp(-20, coded_w as i32 + 2);
    let cy = iy.clamp(-20, coded_h as i32 + 2);
    ((cx + PAD_Y as i32) as usize, (cy + PAD_Y as i32) as usize)
}

/// Clamp integer chroma coordinates once per partition so every 2-tap bilinear
/// access `[ix .. ix + w]` stays inside the `PAD_UV`-padded plane.
#[inline(always)]
fn clamp_chroma_origin(ix: i32, iy: i32, uv_w: usize, uv_h: usize) -> (usize, usize) {
    let cx = ix.clamp(-10, uv_w as i32);
    let cy = iy.clamp(-10, uv_h as i32);
    ((cx + PAD_UV as i32) as usize, (cy + PAD_UV as i32) as usize)
}

// =========================================================================
// Core 16-wide 6-tap FIR kernels (verified 100% 128-bit NEON at opt-level=2)
// =========================================================================

#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn fir6_16_u8(
    s0: &[u8; 16],
    s1: &[u8; 16],
    s2: &[u8; 16],
    s3: &[u8; 16],
    s4: &[u8; 16],
    s5: &[u8; 16],
    dst: &mut [u8; 16],
) {
    for i in 0..16 {
        let v = i16::from(s0[i]) - 5 * i16::from(s1[i])
            + 20 * (i16::from(s2[i]) + i16::from(s3[i]))
            - 5 * i16::from(s4[i])
            + i16::from(s5[i]);
        dst[i] = clip_u8_i16((v + 16) >> 5);
    }
}

#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn fir6_16_i16(
    s0: &[u8; 16],
    s1: &[u8; 16],
    s2: &[u8; 16],
    s3: &[u8; 16],
    s4: &[u8; 16],
    s5: &[u8; 16],
    dst: &mut [i16; 16],
) {
    for i in 0..16 {
        dst[i] = i16::from(s0[i]) - 5 * i16::from(s1[i])
            + 20 * (i16::from(s2[i]) + i16::from(s3[i]))
            - 5 * i16::from(s4[i])
            + i16::from(s5[i]);
    }
}

#[inline(always)]
fn h_half_row16(src: &[u8], off: usize, dst: &mut [u8; 16]) {
    let s: &[u8; 21] = src[off - 2..off + 19].try_into().unwrap();
    for i in 0..16 {
        let v = i16::from(s[i]) - 5 * i16::from(s[i + 1])
            + 20 * (i16::from(s[i + 2]) + i16::from(s[i + 3]))
            - 5 * i16::from(s[i + 4])
            + i16::from(s[i + 5]);
        dst[i] = clip_u8_i16((v + 16) >> 5);
    }
}

#[inline(always)]
fn h_half_row16_i16(src: &[u8], off: usize, dst: &mut [i16; 16]) {
    let s: &[u8; 21] = src[off - 2..off + 19].try_into().unwrap();
    for i in 0..16 {
        dst[i] = i16::from(s[i]) - 5 * i16::from(s[i + 1])
            + 20 * (i16::from(s[i + 2]) + i16::from(s[i + 3]))
            - 5 * i16::from(s[i + 4])
            + i16::from(s[i + 5]);
    }
}

#[inline(always)]
fn avg16_into(a: &[u8; 16], b: &[u8; 16], dst: &mut [u8]) {
    let r0 = avg_u8x8(a[0..8].try_into().unwrap(), b[0..8].try_into().unwrap());
    let r1 = avg_u8x8(a[8..16].try_into().unwrap(), b[8..16].try_into().unwrap());
    dst[0..8].copy_from_slice(&r0);
    dst[8..16].copy_from_slice(&r1);
}

/// Pack 2 horizontal 8-pixel rows (13 bytes each) into 6×16-byte tap arrays and run 16-wide NEON FIR.
#[inline(always)]
fn h_half_8x2_u8(src: &[u8], o0: usize, o1: usize) -> [u8; 16] {
    let p0: &[u8; 13] = src[o0 - 2..o0 + 11].try_into().unwrap();
    let p1: &[u8; 13] = src[o1 - 2..o1 + 11].try_into().unwrap();
    let mut s0 = [0u8; 16];
    let mut s1 = [0u8; 16];
    let mut s2 = [0u8; 16];
    let mut s3 = [0u8; 16];
    let mut s4 = [0u8; 16];
    let mut s5 = [0u8; 16];
    s0[..8].copy_from_slice(&p0[0..8]);
    s0[8..].copy_from_slice(&p1[0..8]);
    s1[..8].copy_from_slice(&p0[1..9]);
    s1[8..].copy_from_slice(&p1[1..9]);
    s2[..8].copy_from_slice(&p0[2..10]);
    s2[8..].copy_from_slice(&p1[2..10]);
    s3[..8].copy_from_slice(&p0[3..11]);
    s3[8..].copy_from_slice(&p1[3..11]);
    s4[..8].copy_from_slice(&p0[4..12]);
    s4[8..].copy_from_slice(&p1[4..12]);
    s5[..8].copy_from_slice(&p0[5..13]);
    s5[8..].copy_from_slice(&p1[5..13]);
    let mut out = [0u8; 16];
    fir6_16_u8(&s0, &s1, &s2, &s3, &s4, &s5, &mut out);
    out
}

#[inline(always)]
fn h_half_8x2_i16(src: &[u8], o0: usize, o1: usize) -> [i16; 16] {
    let p0: &[u8; 13] = src[o0 - 2..o0 + 11].try_into().unwrap();
    let p1: &[u8; 13] = src[o1 - 2..o1 + 11].try_into().unwrap();
    let mut s0 = [0u8; 16];
    let mut s1 = [0u8; 16];
    let mut s2 = [0u8; 16];
    let mut s3 = [0u8; 16];
    let mut s4 = [0u8; 16];
    let mut s5 = [0u8; 16];
    s0[..8].copy_from_slice(&p0[0..8]);
    s0[8..].copy_from_slice(&p1[0..8]);
    s1[..8].copy_from_slice(&p0[1..9]);
    s1[8..].copy_from_slice(&p1[1..9]);
    s2[..8].copy_from_slice(&p0[2..10]);
    s2[8..].copy_from_slice(&p1[2..10]);
    s3[..8].copy_from_slice(&p0[3..11]);
    s3[8..].copy_from_slice(&p1[3..11]);
    s4[..8].copy_from_slice(&p0[4..12]);
    s4[8..].copy_from_slice(&p1[4..12]);
    s5[..8].copy_from_slice(&p0[5..13]);
    s5[8..].copy_from_slice(&p1[5..13]);
    let mut out = [0i16; 16];
    fir6_16_i16(&s0, &s1, &s2, &s3, &s4, &s5, &mut out);
    out
}

/// Pack 2 vertical 8-pixel rows from 7 preloaded rows into 16-wide NEON FIR.
#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn v_half_8x2_from_rows(
    q0: &[u8; 8],
    q1: &[u8; 8],
    q2: &[u8; 8],
    q3: &[u8; 8],
    q4: &[u8; 8],
    q5: &[u8; 8],
    q6: &[u8; 8],
) -> [u8; 16] {
    let mut r0 = [0u8; 16];
    let mut r1 = [0u8; 16];
    let mut r2 = [0u8; 16];
    let mut r3 = [0u8; 16];
    let mut r4 = [0u8; 16];
    let mut r5 = [0u8; 16];
    r0[..8].copy_from_slice(q0);
    r0[8..].copy_from_slice(q1);
    r1[..8].copy_from_slice(q1);
    r1[8..].copy_from_slice(q2);
    r2[..8].copy_from_slice(q2);
    r2[8..].copy_from_slice(q3);
    r3[..8].copy_from_slice(q3);
    r3[8..].copy_from_slice(q4);
    r4[..8].copy_from_slice(q4);
    r4[8..].copy_from_slice(q5);
    r5[..8].copy_from_slice(q5);
    r5[8..].copy_from_slice(q6);
    let mut out = [0u8; 16];
    fir6_16_u8(&r0, &r1, &r2, &r3, &r4, &r5, &mut out);
    out
}

/// Pack 4 horizontal 4-pixel rows (9 bytes each) into 16-wide NEON FIR.
#[inline(always)]
fn h_half_4x4_u8(src: &[u8], o0: usize, stride: usize) -> [u8; 16] {
    let p0: &[u8; 9] = src[o0 - 2..o0 + 7].try_into().unwrap();
    let p1: &[u8; 9] = src[o0 + stride - 2..o0 + stride + 7].try_into().unwrap();
    let p2: &[u8; 9] = src[o0 + 2 * stride - 2..o0 + 2 * stride + 7]
        .try_into()
        .unwrap();
    let p3: &[u8; 9] = src[o0 + 3 * stride - 2..o0 + 3 * stride + 7]
        .try_into()
        .unwrap();
    let mut s0 = [0u8; 16];
    let mut s1 = [0u8; 16];
    let mut s2 = [0u8; 16];
    let mut s3 = [0u8; 16];
    let mut s4 = [0u8; 16];
    let mut s5 = [0u8; 16];
    for (k, p) in [p0, p1, p2, p3].into_iter().enumerate() {
        let d = k * 4;
        s0[d..d + 4].copy_from_slice(&p[0..4]);
        s1[d..d + 4].copy_from_slice(&p[1..5]);
        s2[d..d + 4].copy_from_slice(&p[2..6]);
        s3[d..d + 4].copy_from_slice(&p[3..7]);
        s4[d..d + 4].copy_from_slice(&p[4..8]);
        s5[d..d + 4].copy_from_slice(&p[5..9]);
    }
    let mut out = [0u8; 16];
    fir6_16_u8(&s0, &s1, &s2, &s3, &s4, &s5, &mut out);
    out
}

/// Pack 4 vertical 4-pixel rows into 16-wide NEON FIR.
#[inline(always)]
fn v_half_4x4_u8(src: &[u8], o: usize, stride: usize) -> [u8; 16] {
    let mut q = [[0u8; 4]; 9];
    let mut row_off = o - 2 * stride;
    for slot in &mut q {
        *slot = src[row_off..row_off + 4].try_into().unwrap();
        row_off += stride;
    }
    let mut r0 = [0u8; 16];
    let mut r1 = [0u8; 16];
    let mut r2 = [0u8; 16];
    let mut r3 = [0u8; 16];
    let mut r4 = [0u8; 16];
    let mut r5 = [0u8; 16];
    for k in 0..4 {
        let d = k * 4;
        r0[d..d + 4].copy_from_slice(&q[k]);
        r1[d..d + 4].copy_from_slice(&q[k + 1]);
        r2[d..d + 4].copy_from_slice(&q[k + 2]);
        r3[d..d + 4].copy_from_slice(&q[k + 3]);
        r4[d..d + 4].copy_from_slice(&q[k + 4]);
        r5[d..d + 4].copy_from_slice(&q[k + 5]);
    }
    let mut out = [0u8; 16];
    fir6_16_u8(&r0, &r1, &r2, &r3, &r4, &r5, &mut out);
    out
}

#[inline(always)]
fn h_half_row_i16_4(src: &[u8], off: usize, dst: &mut [i16; 4]) {
    let s: &[u8; 9] = src[off - 2..off + 7].try_into().unwrap();
    for i in 0..4 {
        dst[i] = i16::from(s[i]) - 5 * i16::from(s[i + 1])
            + 20 * (i16::from(s[i + 2]) + i16::from(s[i + 3]))
            - 5 * i16::from(s[i + 4])
            + i16::from(s[i + 5]);
    }
}

/// H.264 luma motion compensation into `dst` (stride `dst_stride`).
/// `mvx`, `mvy` are in quarter-pel units; `(bx, by)` is the block origin in full luma pixels.
#[inline]
#[allow(clippy::too_many_arguments)]
pub(crate) fn luma_mc_block(
    ref_y: &[u8],
    ref_stride: usize,
    coded_w: usize,
    coded_h: usize,
    bx: i32,
    by: i32,
    mvx: i32,
    mvy: i32,
    w: usize,
    h: usize,
    dst: &mut [u8],
    dst_stride: usize,
) {
    let ix = bx + (mvx >> 2);
    let iy = by + (mvy >> 2);
    let dx = (mvx & 3) as u8;
    let dy = (mvy & 3) as u8;
    let (rx, ry) = clamp_luma_origin(ix, iy, coded_w, coded_h);
    let base = ry * ref_stride + rx;

    match w {
        16 => luma_mc_16(ref_y, ref_stride, base, dx, dy, h, dst, dst_stride),
        8 => luma_mc_8(ref_y, ref_stride, base, dx, dy, h, dst, dst_stride),
        4 => luma_mc_4(ref_y, ref_stride, base, dx, dy, h, dst, dst_stride),
        _ => unreachable!(),
    }
}

#[allow(clippy::too_many_arguments)]
fn luma_mc_16(
    ref_y: &[u8],
    stride: usize,
    base: usize,
    dx: u8,
    dy: u8,
    h: usize,
    dst: &mut [u8],
    dst_stride: usize,
) {
    match (dx, dy) {
        (0, 0) => {
            let mut s = base;
            let mut d = 0;
            for _ in 0..h {
                dst[d..d + 16].copy_from_slice(&ref_y[s..s + 16]);
                s += stride;
                d += dst_stride;
            }
        }
        (2, 0) => {
            let mut s = base;
            let mut d = 0;
            for _ in 0..h {
                let out: &mut [u8; 16] = (&mut dst[d..d + 16]).try_into().unwrap();
                h_half_row16(ref_y, s, out);
                s += stride;
                d += dst_stride;
            }
        }
        (1, 0) | (3, 0) => {
            let int_off = usize::from(dx == 3);
            let mut tmp = [0u8; 16];
            let mut s = base;
            let mut d = 0;
            for _ in 0..h {
                h_half_row16(ref_y, s, &mut tmp);
                let src_int: &[u8; 16] = ref_y[s + int_off..s + int_off + 16].try_into().unwrap();
                avg16_into(src_int, &tmp, &mut dst[d..d + 16]);
                s += stride;
                d += dst_stride;
            }
        }
        (0, 2) => {
            let s2 = stride * 2;
            let mut r0: [u8; 16] = ref_y[base - s2..base - s2 + 16].try_into().unwrap();
            let mut r1: [u8; 16] = ref_y[base - stride..base - stride + 16].try_into().unwrap();
            let mut r2: [u8; 16] = ref_y[base..base + 16].try_into().unwrap();
            let mut r3: [u8; 16] = ref_y[base + stride..base + stride + 16].try_into().unwrap();
            let mut r4: [u8; 16] = ref_y[base + s2..base + s2 + 16].try_into().unwrap();
            let mut next = base + s2 + stride;
            let mut d = 0;
            for _ in 0..h {
                let r5: [u8; 16] = ref_y[next..next + 16].try_into().unwrap();
                let out: &mut [u8; 16] = (&mut dst[d..d + 16]).try_into().unwrap();
                fir6_16_u8(&r0, &r1, &r2, &r3, &r4, &r5, out);
                r0 = r1;
                r1 = r2;
                r2 = r3;
                r3 = r4;
                r4 = r5;
                next += stride;
                d += dst_stride;
            }
        }
        (0, 1) | (0, 3) => {
            let s2 = stride * 2;
            let use_r3 = dy == 3;
            let mut r0: [u8; 16] = ref_y[base - s2..base - s2 + 16].try_into().unwrap();
            let mut r1: [u8; 16] = ref_y[base - stride..base - stride + 16].try_into().unwrap();
            let mut r2: [u8; 16] = ref_y[base..base + 16].try_into().unwrap();
            let mut r3: [u8; 16] = ref_y[base + stride..base + stride + 16].try_into().unwrap();
            let mut r4: [u8; 16] = ref_y[base + s2..base + s2 + 16].try_into().unwrap();
            let mut next = base + s2 + stride;
            let mut tmp = [0u8; 16];
            let mut d = 0;
            for _ in 0..h {
                let r5: [u8; 16] = ref_y[next..next + 16].try_into().unwrap();
                fir6_16_u8(&r0, &r1, &r2, &r3, &r4, &r5, &mut tmp);
                let src_int = if use_r3 { &r3 } else { &r2 };
                avg16_into(src_int, &tmp, &mut dst[d..d + 16]);
                r0 = r1;
                r1 = r2;
                r2 = r3;
                r3 = r4;
                r4 = r5;
                next += stride;
                d += dst_stride;
            }
        }
        (1, 1) | (3, 1) | (1, 3) | (3, 3) => {
            let h_row = if dy == 3 { stride } else { 0 };
            let v_col = usize::from(dx == 3);
            let vb = base + v_col;
            let s2 = stride * 2;
            let mut r0: [u8; 16] = ref_y[vb - s2..vb - s2 + 16].try_into().unwrap();
            let mut r1: [u8; 16] = ref_y[vb - stride..vb - stride + 16].try_into().unwrap();
            let mut r2: [u8; 16] = ref_y[vb..vb + 16].try_into().unwrap();
            let mut r3: [u8; 16] = ref_y[vb + stride..vb + stride + 16].try_into().unwrap();
            let mut r4: [u8; 16] = ref_y[vb + s2..vb + s2 + 16].try_into().unwrap();
            let mut next_v = vb + s2 + stride;
            let mut hs = base + h_row;
            let mut th = [0u8; 16];
            let mut tv = [0u8; 16];
            let mut d = 0;
            for _ in 0..h {
                h_half_row16(ref_y, hs, &mut th);
                let r5: [u8; 16] = ref_y[next_v..next_v + 16].try_into().unwrap();
                fir6_16_u8(&r0, &r1, &r2, &r3, &r4, &r5, &mut tv);
                avg16_into(&th, &tv, &mut dst[d..d + 16]);
                r0 = r1;
                r1 = r2;
                r2 = r3;
                r3 = r4;
                r4 = r5;
                next_v += stride;
                hs += stride;
                d += dst_stride;
            }
        }
        _ => {
            // 6-row register sliding window (eliminates 672-byte zeroed stack ring buffer).
            let mut row_off = base - 2 * stride;
            let mut a0 = [0i16; 16];
            let mut a1 = [0i16; 16];
            let mut a2 = [0i16; 16];
            let mut a3 = [0i16; 16];
            let mut a4 = [0i16; 16];
            let mut a5 = [0i16; 16];
            h_half_row16_i16(ref_y, row_off, &mut a0);
            row_off += stride;
            h_half_row16_i16(ref_y, row_off, &mut a1);
            row_off += stride;
            h_half_row16_i16(ref_y, row_off, &mut a2);
            row_off += stride;
            h_half_row16_i16(ref_y, row_off, &mut a3);
            row_off += stride;
            h_half_row16_i16(ref_y, row_off, &mut a4);
            row_off += stride;
            match (dx, dy) {
                (2, 2) => {
                    let mut d = 0;
                    for _ in 0..h {
                        h_half_row16_i16(ref_y, row_off, &mut a5);
                        let out: &mut [u8; 16] = (&mut dst[d..d + 16]).try_into().unwrap();
                        for i in 0..16 {
                            let v = i32::from(a0[i]) - 5 * i32::from(a1[i])
                                + 20 * (i32::from(a2[i]) + i32::from(a3[i]))
                                - 5 * i32::from(a4[i])
                                + i32::from(a5[i]);
                            out[i] = clip_u8((v + 512) >> 10);
                        }
                        a0 = a1;
                        a1 = a2;
                        a2 = a3;
                        a3 = a4;
                        a4 = a5;
                        row_off += stride;
                        d += dst_stride;
                    }
                }
                (2, 1) | (2, 3) => {
                    let use_a3 = dy == 3;
                    let mut j_row = [0u8; 16];
                    let mut b_row = [0u8; 16];
                    let mut d = 0;
                    for _ in 0..h {
                        h_half_row16_i16(ref_y, row_off, &mut a5);
                        let ab = if use_a3 { &a3 } else { &a2 };
                        for i in 0..16 {
                            let hv = i32::from(a0[i]) - 5 * i32::from(a1[i])
                                + 20 * (i32::from(a2[i]) + i32::from(a3[i]))
                                - 5 * i32::from(a4[i])
                                + i32::from(a5[i]);
                            j_row[i] = clip_u8((hv + 512) >> 10);
                            b_row[i] = clip_u8_i16((ab[i] + 16) >> 5);
                        }
                        avg16_into(&j_row, &b_row, &mut dst[d..d + 16]);
                        a0 = a1;
                        a1 = a2;
                        a2 = a3;
                        a3 = a4;
                        a4 = a5;
                        row_off += stride;
                        d += dst_stride;
                    }
                }
                (1, 2) | (3, 2) => {
                    let v_col = usize::from(dx == 3);
                    let vb = base + v_col;
                    let s2 = stride * 2;
                    let mut v0: [u8; 16] = ref_y[vb - s2..vb - s2 + 16].try_into().unwrap();
                    let mut v1: [u8; 16] = ref_y[vb - stride..vb - stride + 16].try_into().unwrap();
                    let mut v2: [u8; 16] = ref_y[vb..vb + 16].try_into().unwrap();
                    let mut v3: [u8; 16] = ref_y[vb + stride..vb + stride + 16].try_into().unwrap();
                    let mut v4: [u8; 16] = ref_y[vb + s2..vb + s2 + 16].try_into().unwrap();
                    let mut next_v = vb + s2 + stride;
                    let mut j_row = [0u8; 16];
                    let mut tv = [0u8; 16];
                    let mut d = 0;
                    for _ in 0..h {
                        h_half_row16_i16(ref_y, row_off, &mut a5);
                        let v5: [u8; 16] = ref_y[next_v..next_v + 16].try_into().unwrap();
                        fir6_16_u8(&v0, &v1, &v2, &v3, &v4, &v5, &mut tv);
                        for i in 0..16 {
                            let hv = i32::from(a0[i]) - 5 * i32::from(a1[i])
                                + 20 * (i32::from(a2[i]) + i32::from(a3[i]))
                                - 5 * i32::from(a4[i])
                                + i32::from(a5[i]);
                            j_row[i] = clip_u8((hv + 512) >> 10);
                        }
                        avg16_into(&j_row, &tv, &mut dst[d..d + 16]);
                        a0 = a1;
                        a1 = a2;
                        a2 = a3;
                        a3 = a4;
                        a4 = a5;
                        v0 = v1;
                        v1 = v2;
                        v2 = v3;
                        v3 = v4;
                        v4 = v5;
                        row_off += stride;
                        next_v += stride;
                        d += dst_stride;
                    }
                }
                _ => unreachable!(),
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn luma_mc_8(
    ref_y: &[u8],
    stride: usize,
    base: usize,
    dx: u8,
    dy: u8,
    h: usize,
    dst: &mut [u8],
    dst_stride: usize,
) {
    // H.264 8-wide luma partitions always have even height (4, 8, or 16).
    match (dx, dy) {
        (0, 0) => {
            let mut s = base;
            let mut d = 0;
            for _ in 0..h {
                dst[d..d + 8].copy_from_slice(&ref_y[s..s + 8]);
                s += stride;
                d += dst_stride;
            }
        }
        (2, 0) => {
            let mut r = 0;
            while r + 1 < h {
                let o0 = base + r * stride;
                let out = h_half_8x2_u8(ref_y, o0, o0 + stride);
                let d0 = r * dst_stride;
                dst[d0..d0 + 8].copy_from_slice(&out[..8]);
                dst[d0 + dst_stride..d0 + dst_stride + 8].copy_from_slice(&out[8..]);
                r += 2;
            }
        }
        (1, 0) | (3, 0) => {
            let int_off = usize::from(dx == 3);
            let mut r = 0;
            while r + 1 < h {
                let o0 = base + r * stride;
                let o1 = o0 + stride;
                let hh = h_half_8x2_u8(ref_y, o0, o1);
                let i0: [u8; 8] = ref_y[o0 + int_off..o0 + int_off + 8].try_into().unwrap();
                let i1: [u8; 8] = ref_y[o1 + int_off..o1 + int_off + 8].try_into().unwrap();
                let d0 = r * dst_stride;
                dst[d0..d0 + 8].copy_from_slice(&avg_u8x8(i0, hh[..8].try_into().unwrap()));
                dst[d0 + dst_stride..d0 + dst_stride + 8]
                    .copy_from_slice(&avg_u8x8(i1, hh[8..].try_into().unwrap()));
                r += 2;
            }
        }
        (0, 2) => {
            let s2 = stride * 2;
            let mut q0: [u8; 8] = ref_y[base - s2..base - s2 + 8].try_into().unwrap();
            let mut q1: [u8; 8] = ref_y[base - stride..base - stride + 8].try_into().unwrap();
            let mut q2: [u8; 8] = ref_y[base..base + 8].try_into().unwrap();
            let mut q3: [u8; 8] = ref_y[base + stride..base + stride + 8].try_into().unwrap();
            let mut q4: [u8; 8] = ref_y[base + s2..base + s2 + 8].try_into().unwrap();
            let mut next = base + s2 + stride;
            let mut r = 0;
            while r + 1 < h {
                let q5: [u8; 8] = ref_y[next..next + 8].try_into().unwrap();
                let q6: [u8; 8] = ref_y[next + stride..next + stride + 8].try_into().unwrap();
                let out = v_half_8x2_from_rows(&q0, &q1, &q2, &q3, &q4, &q5, &q6);
                let d0 = r * dst_stride;
                dst[d0..d0 + 8].copy_from_slice(&out[..8]);
                dst[d0 + dst_stride..d0 + dst_stride + 8].copy_from_slice(&out[8..]);
                q0 = q2;
                q1 = q3;
                q2 = q4;
                q3 = q5;
                q4 = q6;
                next += s2;
                r += 2;
            }
        }
        (0, 1) | (0, 3) => {
            let use_next = dy == 3;
            let s2 = stride * 2;
            let mut q0: [u8; 8] = ref_y[base - s2..base - s2 + 8].try_into().unwrap();
            let mut q1: [u8; 8] = ref_y[base - stride..base - stride + 8].try_into().unwrap();
            let mut q2: [u8; 8] = ref_y[base..base + 8].try_into().unwrap();
            let mut q3: [u8; 8] = ref_y[base + stride..base + stride + 8].try_into().unwrap();
            let mut q4: [u8; 8] = ref_y[base + s2..base + s2 + 8].try_into().unwrap();
            let mut next = base + s2 + stride;
            let mut r = 0;
            while r + 1 < h {
                let q5: [u8; 8] = ref_y[next..next + 8].try_into().unwrap();
                let q6: [u8; 8] = ref_y[next + stride..next + stride + 8].try_into().unwrap();
                let vh = v_half_8x2_from_rows(&q0, &q1, &q2, &q3, &q4, &q5, &q6);
                let (i0, i1) = if use_next { (q3, q4) } else { (q2, q3) };
                let d0 = r * dst_stride;
                dst[d0..d0 + 8].copy_from_slice(&avg_u8x8(i0, vh[..8].try_into().unwrap()));
                dst[d0 + dst_stride..d0 + dst_stride + 8]
                    .copy_from_slice(&avg_u8x8(i1, vh[8..].try_into().unwrap()));
                q0 = q2;
                q1 = q3;
                q2 = q4;
                q3 = q5;
                q4 = q6;
                next += s2;
                r += 2;
            }
        }
        (1, 1) | (3, 1) | (1, 3) | (3, 3) => {
            let h_row = if dy == 3 { stride } else { 0 };
            let v_col = usize::from(dx == 3);
            let vb = base + v_col;
            let s2 = stride * 2;
            let mut q0: [u8; 8] = ref_y[vb - s2..vb - s2 + 8].try_into().unwrap();
            let mut q1: [u8; 8] = ref_y[vb - stride..vb - stride + 8].try_into().unwrap();
            let mut q2: [u8; 8] = ref_y[vb..vb + 8].try_into().unwrap();
            let mut q3: [u8; 8] = ref_y[vb + stride..vb + stride + 8].try_into().unwrap();
            let mut q4: [u8; 8] = ref_y[vb + s2..vb + s2 + 8].try_into().unwrap();
            let mut next_v = vb + s2 + stride;
            let mut r = 0;
            while r + 1 < h {
                let o0 = base + r * stride + h_row;
                let hh = h_half_8x2_u8(ref_y, o0, o0 + stride);
                let q5: [u8; 8] = ref_y[next_v..next_v + 8].try_into().unwrap();
                let q6: [u8; 8] = ref_y[next_v + stride..next_v + stride + 8]
                    .try_into()
                    .unwrap();
                let vh = v_half_8x2_from_rows(&q0, &q1, &q2, &q3, &q4, &q5, &q6);
                let d0 = r * dst_stride;
                dst[d0..d0 + 8].copy_from_slice(&avg_u8x8(
                    hh[..8].try_into().unwrap(),
                    vh[..8].try_into().unwrap(),
                ));
                dst[d0 + dst_stride..d0 + dst_stride + 8].copy_from_slice(&avg_u8x8(
                    hh[8..].try_into().unwrap(),
                    vh[8..].try_into().unwrap(),
                ));
                q0 = q2;
                q1 = q3;
                q2 = q4;
                q3 = q5;
                q4 = q6;
                next_v += s2;
                r += 2;
            }
        }
        _ => {
            // Sliding 7-row register window for 8-wide diagonal MC (eliminates 352B stack ring).
            let s2 = stride * 2;
            let mut row_off = base - s2;
            let p01 = h_half_8x2_i16(ref_y, row_off, row_off + stride);
            row_off += s2;
            let p23 = h_half_8x2_i16(ref_y, row_off, row_off + stride);
            row_off += s2;
            let p45 = h_half_8x2_i16(ref_y, row_off, row_off + stride);
            let mut c0: [i16; 8] = p01[..8].try_into().unwrap();
            let mut c1: [i16; 8] = p01[8..].try_into().unwrap();
            let mut c2: [i16; 8] = p23[..8].try_into().unwrap();
            let mut c3: [i16; 8] = p23[8..].try_into().unwrap();
            let mut c4: [i16; 8] = p45[..8].try_into().unwrap();
            let mut c5: [i16; 8] = p45[8..].try_into().unwrap();
            let mut next_h = base + 4 * stride;
            match (dx, dy) {
                (2, 2) => {
                    let mut r = 0;
                    while r + 1 < h {
                        let p67 = h_half_8x2_i16(ref_y, next_h, next_h + stride);
                        let c6: [i16; 8] = p67[..8].try_into().unwrap();
                        let out = diag_j_8x2_rows(&c0, &c1, &c2, &c3, &c4, &c5, &c6);
                        let d0 = r * dst_stride;
                        dst[d0..d0 + 8].copy_from_slice(&out[..8]);
                        dst[d0 + dst_stride..d0 + dst_stride + 8].copy_from_slice(&out[8..]);
                        c0 = c2;
                        c1 = c3;
                        c2 = c4;
                        c3 = c5;
                        c4 = c6;
                        c5 = p67[8..].try_into().unwrap();
                        next_h += s2;
                        r += 2;
                    }
                }
                (2, 1) | (2, 3) => {
                    let use_next = dy == 3;
                    let mut r = 0;
                    while r + 1 < h {
                        let p67 = h_half_8x2_i16(ref_y, next_h, next_h + stride);
                        let c6: [i16; 8] = p67[..8].try_into().unwrap();
                        let j = diag_j_8x2_rows(&c0, &c1, &c2, &c3, &c4, &c5, &c6);
                        let (rb0, rb1) = if use_next { (&c3, &c4) } else { (&c2, &c3) };
                        let mut b = [0u8; 16];
                        for i in 0..8 {
                            b[i] = clip_u8_i16((rb0[i] + 16) >> 5);
                            b[8 + i] = clip_u8_i16((rb1[i] + 16) >> 5);
                        }
                        let d0 = r * dst_stride;
                        dst[d0..d0 + 8].copy_from_slice(&avg_u8x8(
                            j[..8].try_into().unwrap(),
                            b[..8].try_into().unwrap(),
                        ));
                        dst[d0 + dst_stride..d0 + dst_stride + 8].copy_from_slice(&avg_u8x8(
                            j[8..].try_into().unwrap(),
                            b[8..].try_into().unwrap(),
                        ));
                        c0 = c2;
                        c1 = c3;
                        c2 = c4;
                        c3 = c5;
                        c4 = c6;
                        c5 = p67[8..].try_into().unwrap();
                        next_h += s2;
                        r += 2;
                    }
                }
                (1, 2) | (3, 2) => {
                    let v_col = usize::from(dx == 3);
                    let vb = base + v_col;
                    let mut q0: [u8; 8] = ref_y[vb - s2..vb - s2 + 8].try_into().unwrap();
                    let mut q1: [u8; 8] = ref_y[vb - stride..vb - stride + 8].try_into().unwrap();
                    let mut q2: [u8; 8] = ref_y[vb..vb + 8].try_into().unwrap();
                    let mut q3: [u8; 8] = ref_y[vb + stride..vb + stride + 8].try_into().unwrap();
                    let mut q4: [u8; 8] = ref_y[vb + s2..vb + s2 + 8].try_into().unwrap();
                    let mut next_v = vb + s2 + stride;
                    let mut r = 0;
                    while r + 1 < h {
                        let p67 = h_half_8x2_i16(ref_y, next_h, next_h + stride);
                        let c6: [i16; 8] = p67[..8].try_into().unwrap();
                        let j = diag_j_8x2_rows(&c0, &c1, &c2, &c3, &c4, &c5, &c6);
                        let q5: [u8; 8] = ref_y[next_v..next_v + 8].try_into().unwrap();
                        let q6: [u8; 8] = ref_y[next_v + stride..next_v + stride + 8]
                            .try_into()
                            .unwrap();
                        let tv = v_half_8x2_from_rows(&q0, &q1, &q2, &q3, &q4, &q5, &q6);
                        let d0 = r * dst_stride;
                        dst[d0..d0 + 8].copy_from_slice(&avg_u8x8(
                            j[..8].try_into().unwrap(),
                            tv[..8].try_into().unwrap(),
                        ));
                        dst[d0 + dst_stride..d0 + dst_stride + 8].copy_from_slice(&avg_u8x8(
                            j[8..].try_into().unwrap(),
                            tv[8..].try_into().unwrap(),
                        ));
                        c0 = c2;
                        c1 = c3;
                        c2 = c4;
                        c3 = c5;
                        c4 = c6;
                        c5 = p67[8..].try_into().unwrap();
                        q0 = q2;
                        q1 = q3;
                        q2 = q4;
                        q3 = q5;
                        q4 = q6;
                        next_h += s2;
                        next_v += s2;
                        r += 2;
                    }
                }
                _ => unreachable!(),
            }
        }
    }
}

/// 2-row 16-wide NEON vertical pass over 7 preloaded `i16` rows for `(2, 2)` luma MC (`W = 8`).
#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn diag_j_8x2_rows(
    c0: &[i16; 8],
    c1: &[i16; 8],
    c2: &[i16; 8],
    c3: &[i16; 8],
    c4: &[i16; 8],
    c5: &[i16; 8],
    c6: &[i16; 8],
) -> [u8; 16] {
    let mut a0 = [0i16; 16];
    let mut a1 = [0i16; 16];
    let mut a2 = [0i16; 16];
    let mut a3 = [0i16; 16];
    let mut a4 = [0i16; 16];
    let mut a5 = [0i16; 16];
    a0[..8].copy_from_slice(c0);
    a0[8..].copy_from_slice(c1);
    a1[..8].copy_from_slice(c1);
    a1[8..].copy_from_slice(c2);
    a2[..8].copy_from_slice(c2);
    a2[8..].copy_from_slice(c3);
    a3[..8].copy_from_slice(c3);
    a3[8..].copy_from_slice(c4);
    a4[..8].copy_from_slice(c4);
    a4[8..].copy_from_slice(c5);
    a5[..8].copy_from_slice(c5);
    a5[8..].copy_from_slice(c6);
    let mut out = [0u8; 16];
    for i in 0..16 {
        let v = i32::from(a0[i]) - 5 * i32::from(a1[i])
            + 20 * (i32::from(a2[i]) + i32::from(a3[i]))
            - 5 * i32::from(a4[i])
            + i32::from(a5[i]);
        out[i] = clip_u8((v + 512) >> 10);
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn luma_mc_4(
    ref_y: &[u8],
    stride: usize,
    base: usize,
    dx: u8,
    dy: u8,
    h: usize,
    dst: &mut [u8],
    dst_stride: usize,
) {
    // H.264 4-wide luma partitions always have height 4 or 8 (multiple of 4).
    match (dx, dy) {
        (0, 0) => {
            let mut s = base;
            let mut d = 0;
            for _ in 0..h {
                dst[d..d + 4].copy_from_slice(&ref_y[s..s + 4]);
                s += stride;
                d += dst_stride;
            }
        }
        (2, 0) => {
            let mut r = 0;
            while r + 3 < h {
                let out = h_half_4x4_u8(ref_y, base + r * stride, stride);
                for k in 0..4 {
                    let d = (r + k) * dst_stride;
                    dst[d..d + 4].copy_from_slice(&out[k * 4..k * 4 + 4]);
                }
                r += 4;
            }
        }
        (1, 0) | (3, 0) => {
            let int_off = usize::from(dx == 3);
            let mut r = 0;
            while r + 3 < h {
                let o0 = base + r * stride;
                let hh = h_half_4x4_u8(ref_y, o0, stride);
                for k in 0..4 {
                    let ok = o0 + k * stride + int_off;
                    let si: [u8; 4] = ref_y[ok..ok + 4].try_into().unwrap();
                    let d = (r + k) * dst_stride;
                    dst[d..d + 4]
                        .copy_from_slice(&avg_u8x4(si, hh[k * 4..k * 4 + 4].try_into().unwrap()));
                }
                r += 4;
            }
        }
        (0, 2) => {
            let mut r = 0;
            while r + 3 < h {
                let out = v_half_4x4_u8(ref_y, base + r * stride, stride);
                for k in 0..4 {
                    let d = (r + k) * dst_stride;
                    dst[d..d + 4].copy_from_slice(&out[k * 4..k * 4 + 4]);
                }
                r += 4;
            }
        }
        (0, 1) | (0, 3) => {
            let int_row = if dy == 3 { stride } else { 0 };
            let mut r = 0;
            while r + 3 < h {
                let o0 = base + r * stride;
                let vh = v_half_4x4_u8(ref_y, o0, stride);
                for k in 0..4 {
                    let ok = o0 + k * stride + int_row;
                    let si: [u8; 4] = ref_y[ok..ok + 4].try_into().unwrap();
                    let d = (r + k) * dst_stride;
                    dst[d..d + 4]
                        .copy_from_slice(&avg_u8x4(si, vh[k * 4..k * 4 + 4].try_into().unwrap()));
                }
                r += 4;
            }
        }
        (1, 1) | (3, 1) | (1, 3) | (3, 3) => {
            let h_row = if dy == 3 { stride } else { 0 };
            let v_col = usize::from(dx == 3);
            let mut r = 0;
            while r + 3 < h {
                let o0 = base + r * stride;
                let hh = h_half_4x4_u8(ref_y, o0 + h_row, stride);
                let vh = v_half_4x4_u8(ref_y, o0 + v_col, stride);
                for k in 0..4 {
                    let d = (r + k) * dst_stride;
                    dst[d..d + 4].copy_from_slice(&avg_u8x4(
                        hh[k * 4..k * 4 + 4].try_into().unwrap(),
                        vh[k * 4..k * 4 + 4].try_into().unwrap(),
                    ));
                }
                r += 4;
            }
        }
        _ => {
            let mut ring = [[0i16; 4]; 13];
            let total_rows = h + 5;
            let mut row_off = base - 2 * stride;
            for slot in ring.iter_mut().take(total_rows) {
                h_half_row_i16_4(ref_y, row_off, slot);
                row_off += stride;
            }
            match (dx, dy) {
                (2, 2) => {
                    for r in 0..h {
                        let d = &mut dst[r * dst_stride..r * dst_stride + 4];
                        for i in 0..4 {
                            let v = i32::from(ring[r][i]) - 5 * i32::from(ring[r + 1][i])
                                + 20 * (i32::from(ring[r + 2][i]) + i32::from(ring[r + 3][i]))
                                - 5 * i32::from(ring[r + 4][i])
                                + i32::from(ring[r + 5][i]);
                            d[i] = clip_u8((v + 512) >> 10);
                        }
                    }
                }
                (2, 1) | (2, 3) => {
                    let b_idx = if dy == 1 { 2 } else { 3 };
                    for r in 0..h {
                        let d = &mut dst[r * dst_stride..r * dst_stride + 4];
                        for i in 0..4 {
                            let hv = i32::from(ring[r][i]) - 5 * i32::from(ring[r + 1][i])
                                + 20 * (i32::from(ring[r + 2][i]) + i32::from(ring[r + 3][i]))
                                - 5 * i32::from(ring[r + 4][i])
                                + i32::from(ring[r + 5][i]);
                            let j = clip_u8((hv + 512) >> 10);
                            let b = clip_u8_i16((ring[r + b_idx][i] + 16) >> 5);
                            d[i] = ((u16::from(j) + u16::from(b) + 1) >> 1) as u8;
                        }
                    }
                }
                (1, 2) | (3, 2) => {
                    let v_col = usize::from(dx == 3);
                    let mut r = 0;
                    while r + 3 < h {
                        let tv = v_half_4x4_u8(ref_y, base + r * stride + v_col, stride);
                        for k in 0..4 {
                            let rr = r + k;
                            let mut j = [0u8; 4];
                            for i in 0..4 {
                                let hv = i32::from(ring[rr][i]) - 5 * i32::from(ring[rr + 1][i])
                                    + 20 * (i32::from(ring[rr + 2][i])
                                        + i32::from(ring[rr + 3][i]))
                                    - 5 * i32::from(ring[rr + 4][i])
                                    + i32::from(ring[rr + 5][i]);
                                j[i] = clip_u8((hv + 512) >> 10);
                            }
                            let d = rr * dst_stride;
                            dst[d..d + 4].copy_from_slice(&avg_u8x4(
                                j,
                                tv[k * 4..k * 4 + 4].try_into().unwrap(),
                            ));
                        }
                        r += 4;
                    }
                }
                _ => unreachable!(),
            }
        }
    }
}

// =========================================================================
// Chroma bilinear MC (128-bit NEON 2-row/4-row batched + 64-bit SWAR 1D)
// =========================================================================

/// H.264 4:2:0 bilinear chroma MC into `dst` (stride `dst_stride`).
/// `mvx`, `mvy` are luma quarter-pel units (= chroma eighth-pel units);
/// `(bx, by)` is block origin in chroma pixels.
#[inline]
#[allow(clippy::too_many_arguments)]
pub(crate) fn chroma_mc_block(
    ref_c: &[u8],
    ref_stride: usize,
    uv_w: usize,
    uv_h: usize,
    bx: i32,
    by: i32,
    mvx: i32,
    mvy: i32,
    w: usize,
    h: usize,
    dst: &mut [u8],
    dst_stride: usize,
) {
    let ix = bx + (mvx >> 3);
    let iy = by + (mvy >> 3);
    let dx = (mvx & 7) as u16;
    let dy = (mvy & 7) as u16;
    let (rx, ry) = clamp_chroma_origin(ix, iy, uv_w, uv_h);
    let base = ry * ref_stride + rx;

    match w {
        8 => chroma_mc_8(ref_c, ref_stride, base, dx, dy, h, dst, dst_stride),
        4 => chroma_mc_4(ref_c, ref_stride, base, dx, dy, h, dst, dst_stride),
        2 => chroma_mc_2(ref_c, ref_stride, base, dx, dy, h, dst, dst_stride),
        _ => unreachable!(),
    }
}

#[allow(clippy::too_many_arguments)]
fn chroma_mc_8(
    ref_c: &[u8],
    stride: usize,
    base: usize,
    dx: u16,
    dy: u16,
    h: usize,
    dst: &mut [u8],
    dst_stride: usize,
) {
    if dx == 0 && dy == 0 {
        let mut s = base;
        let mut d = 0;
        for _ in 0..h {
            dst[d..d + 8].copy_from_slice(&ref_c[s..s + 8]);
            s += stride;
            d += dst_stride;
        }
        return;
    }
    if dy == 0 {
        let w0 = u64::from(8 - dx);
        let w1 = u64::from(dx);
        let mut s = base;
        let mut d = 0;
        for _ in 0..h {
            let row: &[u8; 9] = ref_c[s..s + 9].try_into().unwrap();
            let a: [u8; 8] = row[0..8].try_into().unwrap();
            let b: [u8; 8] = row[1..9].try_into().unwrap();
            dst[d..d + 8].copy_from_slice(&blend_u8x8(a, b, w0, w1, 0x0004_0004_0004_0004, 3));
            s += stride;
            d += dst_stride;
        }
        return;
    }
    if dx == 0 {
        let w0 = u64::from(8 - dy);
        let w1 = u64::from(dy);
        let mut s = base;
        let mut d = 0;
        for _ in 0..h {
            let a: [u8; 8] = ref_c[s..s + 8].try_into().unwrap();
            let b: [u8; 8] = ref_c[s + stride..s + stride + 8].try_into().unwrap();
            dst[d..d + 8].copy_from_slice(&blend_u8x8(a, b, w0, w1, 0x0004_0004_0004_0004, 3));
            s += stride;
            d += dst_stride;
        }
        return;
    }
    // 2D bilinear: batch 2 rows into 16-wide NEON with row carry-over (2 loads per 2 rows).
    let w00 = (8 - dx) * (8 - dy);
    let w10 = dx * (8 - dy);
    let w01 = (8 - dx) * dy;
    let w11 = dx * dy;
    let mut r0: [u8; 9] = ref_c[base..base + 9].try_into().unwrap();
    let mut s = base + stride;
    let mut d0 = 0;
    let mut r = 0;
    while r + 1 < h {
        let r1: [u8; 9] = ref_c[s..s + 9].try_into().unwrap();
        let r2: [u8; 9] = ref_c[s + stride..s + stride + 9].try_into().unwrap();
        let mut a = [0u8; 16];
        let mut b = [0u8; 16];
        let mut c = [0u8; 16];
        let mut e = [0u8; 16];
        a[..8].copy_from_slice(&r0[0..8]);
        a[8..].copy_from_slice(&r1[0..8]);
        b[..8].copy_from_slice(&r0[1..9]);
        b[8..].copy_from_slice(&r1[1..9]);
        c[..8].copy_from_slice(&r1[0..8]);
        c[8..].copy_from_slice(&r2[0..8]);
        e[..8].copy_from_slice(&r1[1..9]);
        e[8..].copy_from_slice(&r2[1..9]);
        let mut out = [0u8; 16];
        for i in 0..16 {
            out[i] = ((w00 * u16::from(a[i])
                + w10 * u16::from(b[i])
                + w01 * u16::from(c[i])
                + w11 * u16::from(e[i])
                + 32)
                >> 6) as u8;
        }
        dst[d0..d0 + 8].copy_from_slice(&out[..8]);
        dst[d0 + dst_stride..d0 + dst_stride + 8].copy_from_slice(&out[8..]);
        r0 = r2;
        s += 2 * stride;
        d0 += 2 * dst_stride;
        r += 2;
    }
}

#[allow(clippy::too_many_arguments)]
fn chroma_mc_4(
    ref_c: &[u8],
    stride: usize,
    base: usize,
    dx: u16,
    dy: u16,
    h: usize,
    dst: &mut [u8],
    dst_stride: usize,
) {
    if dx == 0 && dy == 0 {
        let mut s = base;
        let mut d = 0;
        for _ in 0..h {
            dst[d..d + 4].copy_from_slice(&ref_c[s..s + 4]);
            s += stride;
            d += dst_stride;
        }
        return;
    }
    if dy == 0 {
        let w0 = u32::from(8 - dx);
        let w1 = u32::from(dx);
        let mut s = base;
        let mut d = 0;
        for _ in 0..h {
            let row: &[u8; 5] = ref_c[s..s + 5].try_into().unwrap();
            dst[d..d + 4].copy_from_slice(&blend_u8x4(
                row[0..4].try_into().unwrap(),
                row[1..5].try_into().unwrap(),
                w0,
                w1,
                0x0004_0004,
                3,
            ));
            s += stride;
            d += dst_stride;
        }
        return;
    }
    if dx == 0 {
        let w0 = u32::from(8 - dy);
        let w1 = u32::from(dy);
        let mut s = base;
        let mut d = 0;
        for _ in 0..h {
            dst[d..d + 4].copy_from_slice(&blend_u8x4(
                ref_c[s..s + 4].try_into().unwrap(),
                ref_c[s + stride..s + stride + 4].try_into().unwrap(),
                w0,
                w1,
                0x0004_0004,
                3,
            ));
            s += stride;
            d += dst_stride;
        }
        return;
    }
    let w00 = (8 - dx) * (8 - dy);
    let w10 = dx * (8 - dy);
    let w01 = (8 - dx) * dy;
    let w11 = dx * dy;
    let mut r = 0;
    while r + 3 < h {
        let mut rows = [[0u8; 5]; 5];
        let mut s = base + r * stride;
        for slot in &mut rows {
            *slot = ref_c[s..s + 5].try_into().unwrap();
            s += stride;
        }
        let mut a = [0u8; 16];
        let mut b = [0u8; 16];
        let mut c = [0u8; 16];
        let mut e = [0u8; 16];
        for k in 0..4 {
            let off = k * 4;
            a[off..off + 4].copy_from_slice(&rows[k][0..4]);
            b[off..off + 4].copy_from_slice(&rows[k][1..5]);
            c[off..off + 4].copy_from_slice(&rows[k + 1][0..4]);
            e[off..off + 4].copy_from_slice(&rows[k + 1][1..5]);
        }
        let mut out = [0u8; 16];
        for i in 0..16 {
            out[i] = ((w00 * u16::from(a[i])
                + w10 * u16::from(b[i])
                + w01 * u16::from(c[i])
                + w11 * u16::from(e[i])
                + 32)
                >> 6) as u8;
        }
        for k in 0..4 {
            let d = (r + k) * dst_stride;
            dst[d..d + 4].copy_from_slice(&out[k * 4..k * 4 + 4]);
        }
        r += 4;
    }
    while r < h {
        let s = base + r * stride;
        let r0: &[u8; 5] = ref_c[s..s + 5].try_into().unwrap();
        let r1: &[u8; 5] = ref_c[s + stride..s + stride + 5].try_into().unwrap();
        let d = &mut dst[r * dst_stride..r * dst_stride + 4];
        for i in 0..4 {
            d[i] = ((w00 * u16::from(r0[i])
                + w10 * u16::from(r0[i + 1])
                + w01 * u16::from(r1[i])
                + w11 * u16::from(r1[i + 1])
                + 32)
                >> 6) as u8;
        }
        r += 1;
    }
}

#[allow(clippy::too_many_arguments)]
fn chroma_mc_2(
    ref_c: &[u8],
    stride: usize,
    base: usize,
    dx: u16,
    dy: u16,
    h: usize,
    dst: &mut [u8],
    dst_stride: usize,
) {
    if dx == 0 && dy == 0 {
        for r in 0..h {
            let s = base + r * stride;
            let d = r * dst_stride;
            dst[d..d + 2].copy_from_slice(&ref_c[s..s + 2]);
        }
        return;
    }
    let w00 = (8 - dx) * (8 - dy);
    let w10 = dx * (8 - dy);
    let w01 = (8 - dx) * dy;
    let w11 = dx * dy;
    for r in 0..h {
        let s = base + r * stride;
        let r0: &[u8; 3] = ref_c[s..s + 3].try_into().unwrap();
        let r1: &[u8; 3] = ref_c[s + stride..s + stride + 3].try_into().unwrap();
        let d = &mut dst[r * dst_stride..r * dst_stride + 2];
        for i in 0..2 {
            d[i] = ((w00 * u16::from(r0[i])
                + w10 * u16::from(r0[i + 1])
                + w01 * u16::from(r1[i])
                + w11 * u16::from(r1[i + 1])
                + 32)
                >> 6) as u8;
        }
    }
}

// =========================================================================
// Bi-prediction averaging and weighted prediction (64-bit / 32-bit SWAR)
// =========================================================================

/// Unweighted bi-prediction average: `dst[i] = (p0[i] + p1[i] + 1) >> 1`.
#[inline]
pub(crate) fn avg_bi_block(
    p0: &[u8],
    p1: &[u8],
    src_stride: usize,
    w: usize,
    h: usize,
    dst: &mut [u8],
    dst_stride: usize,
) {
    match w {
        16 => {
            let mut s = 0;
            let mut d = 0;
            for _ in 0..h {
                let r0 = avg_u8x8(
                    p0[s..s + 8].try_into().unwrap(),
                    p1[s..s + 8].try_into().unwrap(),
                );
                let r1 = avg_u8x8(
                    p0[s + 8..s + 16].try_into().unwrap(),
                    p1[s + 8..s + 16].try_into().unwrap(),
                );
                dst[d..d + 8].copy_from_slice(&r0);
                dst[d + 8..d + 16].copy_from_slice(&r1);
                s += src_stride;
                d += dst_stride;
            }
        }
        8 => {
            let mut s = 0;
            let mut d = 0;
            for _ in 0..h {
                let r = avg_u8x8(
                    p0[s..s + 8].try_into().unwrap(),
                    p1[s..s + 8].try_into().unwrap(),
                );
                dst[d..d + 8].copy_from_slice(&r);
                s += src_stride;
                d += dst_stride;
            }
        }
        4 => {
            let mut s = 0;
            let mut d = 0;
            for _ in 0..h {
                let r = avg_u8x4(
                    p0[s..s + 4].try_into().unwrap(),
                    p1[s..s + 4].try_into().unwrap(),
                );
                dst[d..d + 4].copy_from_slice(&r);
                s += src_stride;
                d += dst_stride;
            }
        }
        2 => {
            for r in 0..h {
                let s = r * src_stride;
                let d = r * dst_stride;
                dst[d] = ((u16::from(p0[s]) + u16::from(p1[s]) + 1) >> 1) as u8;
                dst[d + 1] = ((u16::from(p0[s + 1]) + u16::from(p1[s + 1]) + 1) >> 1) as u8;
            }
        }
        _ => unreachable!(),
    }
}

/// Explicit uni-prediction weighting (H.264 §8.4.2.3.2).
#[inline]
#[allow(clippy::too_many_arguments)]
pub(crate) fn weight_uni_block(
    src: &[u8],
    src_stride: usize,
    w: usize,
    h: usize,
    weight: i32,
    offset: i32,
    log2_denom: u32,
    dst: &mut [u8],
    dst_stride: usize,
) {
    match w {
        16 => weight_uni_fixed::<16>(
            src, src_stride, h, weight, offset, log2_denom, dst, dst_stride,
        ),
        8 => weight_uni_fixed::<8>(
            src, src_stride, h, weight, offset, log2_denom, dst, dst_stride,
        ),
        4 => weight_uni_fixed::<4>(
            src, src_stride, h, weight, offset, log2_denom, dst, dst_stride,
        ),
        2 => weight_uni_fixed::<2>(
            src, src_stride, h, weight, offset, log2_denom, dst, dst_stride,
        ),
        _ => unreachable!(),
    }
}

#[allow(clippy::too_many_arguments)]
fn weight_uni_fixed<const W: usize>(
    src: &[u8],
    src_stride: usize,
    h: usize,
    weight: i32,
    offset: i32,
    log2_denom: u32,
    dst: &mut [u8],
    dst_stride: usize,
) {
    if log2_denom == 0 {
        for r in 0..h {
            let s = &src[r * src_stride..r * src_stride + W];
            let d = &mut dst[r * dst_stride..r * dst_stride + W];
            for i in 0..W {
                d[i] = clip_u8(i32::from(s[i]) * weight + offset);
            }
        }
    } else {
        let round = 1i32 << (log2_denom - 1);
        for r in 0..h {
            let s = &src[r * src_stride..r * src_stride + W];
            let d = &mut dst[r * dst_stride..r * dst_stride + W];
            for i in 0..W {
                d[i] = clip_u8(((i32::from(s[i]) * weight + round) >> log2_denom) + offset);
            }
        }
    }
}

/// Explicit or implicit bi-prediction weighting (H.264 §8.4.2.3.2).
#[inline]
#[allow(clippy::too_many_arguments)]
pub(crate) fn weight_bi_block(
    p0: &[u8],
    p1: &[u8],
    src_stride: usize,
    w: usize,
    h: usize,
    w0: i32,
    o0: i32,
    w1: i32,
    o1: i32,
    log2_denom: u32,
    dst: &mut [u8],
    dst_stride: usize,
) {
    // Fast path: implicit default (w0=32, w1=32, o0=0, o1=0, log2_denom=5)
    // or explicit default (w0=1<<d, w1=1<<d, o0=0, o1=0).
    let unit = 1i32 << log2_denom;
    if w0 == unit && w1 == unit && o0 == 0 && o1 == 0 {
        avg_bi_block(p0, p1, src_stride, w, h, dst, dst_stride);
        return;
    }
    // Fast SWAR path for standard implicit weights (0 <= w0, w1 <= 64, o0 == o1 == 0, denom == 5).
    if log2_denom == 5 && o0 == 0 && o1 == 0 && (0..=64).contains(&w0) && w1 == 64 - w0 {
        let wu0 = w0 as u64;
        let wu1 = w1 as u64;
        match w {
            16 => {
                let mut s = 0;
                let mut d = 0;
                for _ in 0..h {
                    let r0 = blend_u8x8(
                        p0[s..s + 8].try_into().unwrap(),
                        p1[s..s + 8].try_into().unwrap(),
                        wu0,
                        wu1,
                        0x0020_0020_0020_0020,
                        6,
                    );
                    let r1 = blend_u8x8(
                        p0[s + 8..s + 16].try_into().unwrap(),
                        p1[s + 8..s + 16].try_into().unwrap(),
                        wu0,
                        wu1,
                        0x0020_0020_0020_0020,
                        6,
                    );
                    dst[d..d + 8].copy_from_slice(&r0);
                    dst[d + 8..d + 16].copy_from_slice(&r1);
                    s += src_stride;
                    d += dst_stride;
                }
                return;
            }
            8 => {
                let mut s = 0;
                let mut d = 0;
                for _ in 0..h {
                    let r = blend_u8x8(
                        p0[s..s + 8].try_into().unwrap(),
                        p1[s..s + 8].try_into().unwrap(),
                        wu0,
                        wu1,
                        0x0020_0020_0020_0020,
                        6,
                    );
                    dst[d..d + 8].copy_from_slice(&r);
                    s += src_stride;
                    d += dst_stride;
                }
                return;
            }
            4 => {
                let mut s = 0;
                let mut d = 0;
                for _ in 0..h {
                    let r = blend_u8x4(
                        p0[s..s + 4].try_into().unwrap(),
                        p1[s..s + 4].try_into().unwrap(),
                        w0 as u32,
                        w1 as u32,
                        0x0020_0020,
                        6,
                    );
                    dst[d..d + 4].copy_from_slice(&r);
                    s += src_stride;
                    d += dst_stride;
                }
                return;
            }
            2 => {
                for r in 0..h {
                    let s = r * src_stride;
                    let d = r * dst_stride;
                    dst[d] = ((u16::from(p0[s]) * w0 as u16 + u16::from(p1[s]) * w1 as u16 + 32)
                        >> 6) as u8;
                    dst[d + 1] =
                        ((u16::from(p0[s + 1]) * w0 as u16 + u16::from(p1[s + 1]) * w1 as u16 + 32)
                            >> 6) as u8;
                }
                return;
            }
            _ => unreachable!(),
        }
    }
    match w {
        16 => weight_bi_fixed::<16>(
            p0, p1, src_stride, h, w0, o0, w1, o1, log2_denom, dst, dst_stride,
        ),
        8 => weight_bi_fixed::<8>(
            p0, p1, src_stride, h, w0, o0, w1, o1, log2_denom, dst, dst_stride,
        ),
        4 => weight_bi_fixed::<4>(
            p0, p1, src_stride, h, w0, o0, w1, o1, log2_denom, dst, dst_stride,
        ),
        2 => weight_bi_fixed::<2>(
            p0, p1, src_stride, h, w0, o0, w1, o1, log2_denom, dst, dst_stride,
        ),
        _ => unreachable!(),
    }
}

#[allow(clippy::too_many_arguments)]
fn weight_bi_fixed<const W: usize>(
    p0: &[u8],
    p1: &[u8],
    src_stride: usize,
    h: usize,
    w0: i32,
    o0: i32,
    w1: i32,
    o1: i32,
    log2_denom: u32,
    dst: &mut [u8],
    dst_stride: usize,
) {
    let shift = log2_denom + 1;
    let round = 1i32 << log2_denom;
    let o_avg = (o0 + o1 + 1) >> 1;
    for r in 0..h {
        let a = &p0[r * src_stride..r * src_stride + W];
        let b = &p1[r * src_stride..r * src_stride + W];
        let d = &mut dst[r * dst_stride..r * dst_stride + W];
        for i in 0..W {
            let v = ((i32::from(a[i]) * w0 + i32::from(b[i]) * w1 + round) >> shift) + o_avg;
            d[i] = clip_u8(v);
        }
    }
}
