//! H.264 in-loop deblocking edge-filter primitives (Table 8-16 / §8.7.2).

/// H.264 Table 8-16 `alpha(indexA)`.
pub(crate) const ALPHA_TABLE: [i32; 52] = [
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 4, 4, 5, 6, 7, 8, 9, 10, 12, 13, 15, 17, 20,
    22, 25, 28, 32, 36, 40, 45, 50, 56, 63, 71, 80, 90, 101, 113, 127, 144, 162, 182, 203, 226,
    255, 255,
];

/// H.264 Table 8-16 `beta(indexB)`.
pub(crate) const BETA_TABLE: [i32; 52] = [
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 6, 6, 7, 7, 8, 8,
    9, 9, 10, 10, 11, 11, 12, 12, 13, 13, 14, 14, 15, 15, 16, 16, 17, 17, 18, 18,
];

/// H.264 Table 8-16 `tC0(indexA, bS - 1)` for `bS` in `1..=3`.
pub(crate) const TC0_TABLE: [[i32; 3]; 52] = [
    [0, 0, 0],
    [0, 0, 0],
    [0, 0, 0],
    [0, 0, 0],
    [0, 0, 0],
    [0, 0, 0],
    [0, 0, 0],
    [0, 0, 0],
    [0, 0, 0],
    [0, 0, 0],
    [0, 0, 0],
    [0, 0, 0],
    [0, 0, 0],
    [0, 0, 0],
    [0, 0, 0],
    [0, 0, 0],
    [0, 0, 0],
    [0, 0, 1],
    [0, 0, 1],
    [0, 0, 1],
    [0, 0, 1],
    [0, 1, 1],
    [0, 1, 1],
    [1, 1, 1],
    [1, 1, 1],
    [1, 1, 1],
    [1, 1, 1],
    [1, 1, 2],
    [1, 1, 2],
    [1, 1, 2],
    [1, 1, 2],
    [1, 2, 3],
    [1, 2, 3],
    [2, 2, 3],
    [2, 2, 4],
    [2, 3, 4],
    [2, 3, 4],
    [3, 3, 5],
    [3, 4, 6],
    [3, 4, 6],
    [4, 5, 7],
    [4, 5, 8],
    [4, 6, 9],
    [5, 7, 10],
    [6, 8, 11],
    [6, 8, 13],
    [7, 10, 14],
    [8, 11, 16],
    [9, 12, 18],
    [10, 13, 20],
    [11, 15, 23],
    [13, 17, 25],
];

/// Filter one luma sample line (`p3..p0 | q0..q3`) with boundary strength `bs` (`1..=4`).
/// Returns `true` if any sample was modified.
#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn filter_luma_line(
    p3: i32,
    p2: &mut u8,
    p1: &mut u8,
    p0: &mut u8,
    q0: &mut u8,
    q1: &mut u8,
    q2: &mut u8,
    q3: i32,
    bs: u8,
    alpha: i32,
    beta: i32,
    tc0: i32,
) -> bool {
    let vp0 = i32::from(*p0);
    let vq0 = i32::from(*q0);
    if (vp0 - vq0).abs() >= alpha {
        return false;
    }
    let vp1 = i32::from(*p1);
    let vq1 = i32::from(*q1);
    if (vp1 - vp0).abs() >= beta || (vq1 - vq0).abs() >= beta {
        return false;
    }
    let vp2 = i32::from(*p2);
    let vq2 = i32::from(*q2);
    let ap = (vp2 - vp0).abs() < beta;
    let aq = (vq2 - vq0).abs() < beta;

    if bs == 4 {
        let small_gap = (vp0 - vq0).abs() < ((alpha >> 2) + 2);
        if ap && small_gap {
            *p0 = ((vp2 + 2 * vp1 + 2 * vp0 + 2 * vq0 + vq1 + 4) >> 3) as u8;
            *p1 = ((vp2 + vp1 + vp0 + vq0 + 2) >> 2) as u8;
            *p2 = ((2 * p3 + 3 * vp2 + vp1 + vp0 + vq0 + 4) >> 3) as u8;
        } else {
            *p0 = ((2 * vp1 + vp0 + vq1 + 2) >> 2) as u8;
        }
        if aq && small_gap {
            *q0 = ((vp1 + 2 * vp0 + 2 * vq0 + 2 * vq1 + vq2 + 4) >> 3) as u8;
            *q1 = ((vp0 + vq0 + vq1 + vq2 + 2) >> 2) as u8;
            *q2 = ((2 * q3 + 3 * vq2 + vq1 + vq0 + vp0 + 4) >> 3) as u8;
        } else {
            *q0 = ((2 * vq1 + vq0 + vp1 + 2) >> 2) as u8;
        }
    } else {
        let tc = tc0 + i32::from(ap) + i32::from(aq);
        let delta = ((((vq0 - vp0) << 2) + (vp1 - vq1) + 4) >> 3).clamp(-tc, tc);
        *p0 = (vp0 + delta).clamp(0, 255) as u8;
        *q0 = (vq0 - delta).clamp(0, 255) as u8;
        if ap && tc0 > 0 {
            let dp1 = ((vp2 + ((vp0 + vq0 + 1) >> 1) - (vp1 << 1)) >> 1).clamp(-tc0, tc0);
            *p1 = (vp1 + dp1) as u8;
        }
        if aq && tc0 > 0 {
            let dq1 = ((vq2 + ((vp0 + vq0 + 1) >> 1) - (vq1 << 1)) >> 1).clamp(-tc0, tc0);
            *q1 = (vq1 + dq1) as u8;
        }
    }
    true
}

/// Filter 4 luma lines across a vertical edge (between `x - 1` and `x`) starting at `(x, y)`.
#[inline]
#[allow(clippy::too_many_arguments)]
pub(crate) fn filter_luma_v4(
    plane: &mut [u8],
    stride: usize,
    base: usize,
    bs: u8,
    alpha: i32,
    beta: i32,
    tc0: i32,
) {
    let mut pos = base;
    for _ in 0..4 {
        let row = &mut plane[pos - 4..pos + 4];
        let mut p0 = row[3];
        let mut q0 = row[4];
        if (i32::from(p0) - i32::from(q0)).abs() < alpha {
            let mut p1 = row[2];
            let mut q1 = row[5];
            if (i32::from(p1) - i32::from(p0)).abs() < beta
                && (i32::from(q1) - i32::from(q0)).abs() < beta
            {
                let mut p2 = row[1];
                let mut q2 = row[6];
                filter_luma_line(
                    i32::from(row[0]),
                    &mut p2,
                    &mut p1,
                    &mut p0,
                    &mut q0,
                    &mut q1,
                    &mut q2,
                    i32::from(row[7]),
                    bs,
                    alpha,
                    beta,
                    tc0,
                );
                row[1] = p2;
                row[2] = p1;
                row[3] = p0;
                row[4] = q0;
                row[5] = q1;
                row[6] = q2;
            }
        }
        pos += stride;
    }
}

/// Filter 4 luma columns across a horizontal edge (between `y - 1` and `y`) starting at `(x, y)`.
#[inline]
#[allow(clippy::too_many_arguments)]
pub(crate) fn filter_luma_h4(
    plane: &mut [u8],
    stride: usize,
    base: usize,
    bs: u8,
    alpha: i32,
    beta: i32,
    tc0: i32,
) {
    let s1 = stride;
    let s2 = stride * 2;
    let s3 = stride * 3;
    let s4 = stride * 4;
    // Slice the entire 8-row window once so LLVM eliminates per-pixel bounds checks.
    let win = &mut plane[base - s4..base + s3 + 4];
    for c in 0..4 {
        let mut p0 = win[s3 + c];
        let mut q0 = win[s4 + c];
        if (i32::from(p0) - i32::from(q0)).abs() >= alpha {
            continue;
        }
        let mut p1 = win[s2 + c];
        let mut q1 = win[s4 + s1 + c];
        if (i32::from(p1) - i32::from(p0)).abs() >= beta
            || (i32::from(q1) - i32::from(q0)).abs() >= beta
        {
            continue;
        }
        let mut p2 = win[s1 + c];
        let mut q2 = win[s4 + s2 + c];
        let p3 = i32::from(win[c]);
        let q3 = i32::from(win[s4 + s3 + c]);
        filter_luma_line(
            p3, &mut p2, &mut p1, &mut p0, &mut q0, &mut q1, &mut q2, q3, bs, alpha, beta, tc0,
        );
        win[s1 + c] = p2;
        win[s2 + c] = p1;
        win[s3 + c] = p0;
        win[s4 + c] = q0;
        win[s4 + s1 + c] = q1;
        win[s4 + s2 + c] = q2;
    }
}

#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn filter_chroma_line(
    p1: u8,
    p0: &mut u8,
    q0: &mut u8,
    q1: u8,
    bs: u8,
    alpha: i32,
    beta: i32,
    tc0: i32,
) -> bool {
    let vp0 = i32::from(*p0);
    let vq0 = i32::from(*q0);
    if (vp0 - vq0).abs() >= alpha {
        return false;
    }
    let vp1 = i32::from(p1);
    let vq1 = i32::from(q1);
    if (vp1 - vp0).abs() >= beta || (vq1 - vq0).abs() >= beta {
        return false;
    }
    if bs == 4 {
        *p0 = ((2 * vp1 + vp0 + vq1 + 2) >> 2) as u8;
        *q0 = ((2 * vq1 + vq0 + vp1 + 2) >> 2) as u8;
    } else {
        let tc = tc0 + 1;
        let delta = ((((vq0 - vp0) << 2) + (vp1 - vq1) + 4) >> 3).clamp(-tc, tc);
        *p0 = (vp0 + delta).clamp(0, 255) as u8;
        *q0 = (vq0 - delta).clamp(0, 255) as u8;
    }
    true
}

/// Filter 2 chroma lines across a vertical edge (4:2:0 half-resolution of a 4-line luma segment).
#[inline]
#[allow(clippy::too_many_arguments)]
pub(crate) fn filter_chroma_v2(
    plane: &mut [u8],
    stride: usize,
    base: usize,
    bs: u8,
    alpha: i32,
    beta: i32,
    tc0: i32,
) {
    let mut pos = base;
    for _ in 0..2 {
        let row = &mut plane[pos - 2..pos + 2];
        let mut p0 = row[1];
        let mut q0 = row[2];
        if filter_chroma_line(row[0], &mut p0, &mut q0, row[3], bs, alpha, beta, tc0) {
            row[1] = p0;
            row[2] = q0;
        }
        pos += stride;
    }
}

/// Filter 2 chroma columns across a horizontal edge.
#[inline]
#[allow(clippy::too_many_arguments)]
pub(crate) fn filter_chroma_h2(
    plane: &mut [u8],
    stride: usize,
    base: usize,
    bs: u8,
    alpha: i32,
    beta: i32,
    tc0: i32,
) {
    let s1 = stride;
    let s2 = stride * 2;
    for c in 0..2 {
        let pos = base + c;
        let mut p0 = plane[pos - s1];
        let mut q0 = plane[pos];
        if filter_chroma_line(
            plane[pos - s2],
            &mut p0,
            &mut q0,
            plane[pos + s1],
            bs,
            alpha,
            beta,
            tc0,
        ) {
            plane[pos - s1] = p0;
            plane[pos] = q0;
        }
    }
}

// =========================================================================
// 16-wide branchless 128-bit NEON kernels for normal edges (bS in 0..=3)
// =========================================================================

/// Core 16-wide branchless luma normal filter (`bS` in `0..=3`).
/// Compiles to pure 128-bit ARM64 NEON (`uabd.16b`, `cmgt.8h`, `smax.8h`, `smin.8h`).
#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn filter_luma_16_normal_vec(
    p2: &[u8; 16],
    p1: &mut [u8; 16],
    p0: &mut [u8; 16],
    q0: &mut [u8; 16],
    q1: &mut [u8; 16],
    q2: &[u8; 16],
    alpha: i16,
    beta: i16,
    tc0_arr: &[i16; 16],
    active: &[i16; 16],
) {
    for c in 0..16 {
        let vp2 = i16::from(p2[c]);
        let vp1 = i16::from(p1[c]);
        let vp0 = i16::from(p0[c]);
        let vq0 = i16::from(q0[c]);
        let vq1 = i16::from(q1[c]);
        let vq2 = i16::from(q2[c]);
        let m = (active[c] != 0)
            & ((vp0 - vq0).abs() < alpha)
            & ((vp1 - vp0).abs() < beta)
            & ((vq1 - vq0).abs() < beta);
        let ap = (vp2 - vp0).abs() < beta;
        let aq = (vq2 - vq0).abs() < beta;
        let tc0 = tc0_arr[c];
        let tc = tc0 + i16::from(ap) + i16::from(aq);
        let m_mask = -i16::from(m);
        let ap_mask = m_mask & (-i16::from(ap));
        let aq_mask = m_mask & (-i16::from(aq));
        let delta = ((((vq0 - vp0) << 2) + (vp1 - vq1) + 4) >> 3)
            .max(-tc)
            .min(tc)
            & m_mask;
        let avg = (vp0 + vq0 + 1) >> 1;
        let dp1 = ((vp2 + avg - (vp1 << 1)) >> 1).max(-tc0).min(tc0) & ap_mask;
        let dq1 = ((vq2 + avg - (vq1 << 1)) >> 1).max(-tc0).min(tc0) & aq_mask;
        p0[c] = (vp0 + delta).clamp(0, 255) as u8;
        q0[c] = (vq0 - delta).clamp(0, 255) as u8;
        p1[c] = (vp1 + dp1) as u8;
        q1[c] = (vq1 + dq1) as u8;
    }
}

/// Uniform-bS 16-wide branchless luma filter (all 16 lanes share one `tc0`, no `active` mask).
#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn filter_luma_16_uniform_vec(
    p2: &[u8; 16],
    p1: &mut [u8; 16],
    p0: &mut [u8; 16],
    q0: &mut [u8; 16],
    q1: &mut [u8; 16],
    q2: &[u8; 16],
    alpha: i16,
    beta: i16,
    tc0: i16,
) {
    for c in 0..16 {
        let vp2 = i16::from(p2[c]);
        let vp1 = i16::from(p1[c]);
        let vp0 = i16::from(p0[c]);
        let vq0 = i16::from(q0[c]);
        let vq1 = i16::from(q1[c]);
        let vq2 = i16::from(q2[c]);
        let m =
            ((vp0 - vq0).abs() < alpha) & ((vp1 - vp0).abs() < beta) & ((vq1 - vq0).abs() < beta);
        let ap = (vp2 - vp0).abs() < beta;
        let aq = (vq2 - vq0).abs() < beta;
        let tc = tc0 + i16::from(ap) + i16::from(aq);
        let m_mask = -i16::from(m);
        let ap_mask = m_mask & (-i16::from(ap));
        let aq_mask = m_mask & (-i16::from(aq));
        let delta = ((((vq0 - vp0) << 2) + (vp1 - vq1) + 4) >> 3)
            .max(-tc)
            .min(tc)
            & m_mask;
        let avg = (vp0 + vq0 + 1) >> 1;
        let dp1 = ((vp2 + avg - (vp1 << 1)) >> 1).max(-tc0).min(tc0) & ap_mask;
        let dq1 = ((vq2 + avg - (vq1 << 1)) >> 1).max(-tc0).min(tc0) & aq_mask;
        p0[c] = (vp0 + delta).clamp(0, 255) as u8;
        q0[c] = (vq0 - delta).clamp(0, 255) as u8;
        p1[c] = (vp1 + dp1) as u8;
        q1[c] = (vq1 + dq1) as u8;
    }
}

/// Expand 4 per-segment `bS` values (`0..=3`) into 16-lane `(tc0_arr, active)` tables.
#[inline(always)]
fn expand_luma_bs4(bs: [u8; 4], idx_a: usize) -> ([i16; 16], [i16; 16]) {
    let mut tc0 = [0i16; 16];
    let mut act = [0i16; 16];
    for (seg, &b) in bs.iter().enumerate() {
        if b != 0 {
            let t = TC0_TABLE[idx_a][(b - 1) as usize] as i16;
            let o = seg * 4;
            tc0[o] = t;
            tc0[o + 1] = t;
            tc0[o + 2] = t;
            tc0[o + 3] = t;
            act[o] = -1;
            act[o + 1] = -1;
            act[o + 2] = -1;
            act[o + 3] = -1;
        }
    }
    (tc0, act)
}

/// Filter all 16 columns of a horizontal luma edge (`bS` in `0..=3`) in one 128-bit NEON pass.
#[inline]
#[allow(clippy::too_many_arguments)]
pub(crate) fn filter_luma_h16_normal(
    plane: &mut [u8],
    stride: usize,
    base: usize,
    bs: [u8; 4],
    idx_a: usize,
    alpha: i32,
    beta: i32,
) {
    let s1 = stride;
    let s2 = stride * 2;
    let s3 = stride * 3;
    let win = &mut plane[base - s3..base + s3];
    let p2: [u8; 16] = win[0..16].try_into().unwrap();
    let mut p1: [u8; 16] = win[s1..s1 + 16].try_into().unwrap();
    let mut p0: [u8; 16] = win[s2..s2 + 16].try_into().unwrap();
    let mut q0: [u8; 16] = win[s3..s3 + 16].try_into().unwrap();
    let mut q1: [u8; 16] = win[s3 + s1..s3 + s1 + 16].try_into().unwrap();
    let q2: [u8; 16] = win[s3 + s2..s3 + s2 + 16].try_into().unwrap();
    if bs[0] != 0 && bs[1] == bs[0] && bs[2] == bs[0] && bs[3] == bs[0] {
        let tc0 = TC0_TABLE[idx_a][(bs[0] - 1) as usize] as i16;
        filter_luma_16_uniform_vec(
            &p2,
            &mut p1,
            &mut p0,
            &mut q0,
            &mut q1,
            &q2,
            alpha as i16,
            beta as i16,
            tc0,
        );
    } else {
        let (tc0_arr, active) = expand_luma_bs4(bs, idx_a);
        filter_luma_16_normal_vec(
            &p2,
            &mut p1,
            &mut p0,
            &mut q0,
            &mut q1,
            &q2,
            alpha as i16,
            beta as i16,
            &tc0_arr,
            &active,
        );
    }
    win[s1..s1 + 16].copy_from_slice(&p1);
    win[s2..s2 + 16].copy_from_slice(&p0);
    win[s3..s3 + 16].copy_from_slice(&q0);
    win[s3 + s1..s3 + s1 + 16].copy_from_slice(&q1);
}

/// Filter all 16 rows of a vertical luma edge (`bS` in `0..=3`) in one 128-bit NEON pass.
#[inline]
#[allow(clippy::too_many_arguments)]
pub(crate) fn filter_luma_v16_normal(
    plane: &mut [u8],
    stride: usize,
    base: usize,
    bs: [u8; 4],
    idx_a: usize,
    alpha: i32,
    beta: i32,
) {
    let mut p2 = [0u8; 16];
    let mut p1 = [0u8; 16];
    let mut p0 = [0u8; 16];
    let mut q0 = [0u8; 16];
    let mut q1 = [0u8; 16];
    let mut q2 = [0u8; 16];
    let mut pos = base;
    for r in 0..16 {
        let row: &[u8; 6] = plane[pos - 3..pos + 3].try_into().unwrap();
        p2[r] = row[0];
        p1[r] = row[1];
        p0[r] = row[2];
        q0[r] = row[3];
        q1[r] = row[4];
        q2[r] = row[5];
        pos += stride;
    }
    if bs[0] != 0 && bs[1] == bs[0] && bs[2] == bs[0] && bs[3] == bs[0] {
        let tc0 = TC0_TABLE[idx_a][(bs[0] - 1) as usize] as i16;
        filter_luma_16_uniform_vec(
            &p2,
            &mut p1,
            &mut p0,
            &mut q0,
            &mut q1,
            &q2,
            alpha as i16,
            beta as i16,
            tc0,
        );
    } else {
        let (tc0_arr, active) = expand_luma_bs4(bs, idx_a);
        filter_luma_16_normal_vec(
            &p2,
            &mut p1,
            &mut p0,
            &mut q0,
            &mut q1,
            &q2,
            alpha as i16,
            beta as i16,
            &tc0_arr,
            &active,
        );
    }
    let mut pos = base;
    for r in 0..16 {
        let out = [p1[r], p0[r], q0[r], q1[r]];
        plane[pos - 2..pos + 2].copy_from_slice(&out);
        pos += stride;
    }
}

/// Core 16-wide branchless chroma normal filter (`U[0..8]` + `V[0..8]` simultaneously).
#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn filter_chroma_16_normal_vec(
    p1: &[u8; 16],
    p0: &mut [u8; 16],
    q0: &mut [u8; 16],
    q1: &[u8; 16],
    alpha: i16,
    beta: i16,
    tc_arr: &[i16; 16],
    active: &[i16; 16],
) {
    for c in 0..16 {
        let vp1 = i16::from(p1[c]);
        let vp0 = i16::from(p0[c]);
        let vq0 = i16::from(q0[c]);
        let vq1 = i16::from(q1[c]);
        let m = (active[c] != 0)
            & ((vp0 - vq0).abs() < alpha)
            & ((vp1 - vp0).abs() < beta)
            & ((vq1 - vq0).abs() < beta);
        let tc = tc_arr[c];
        let m_mask = -i16::from(m);
        let delta = ((((vq0 - vp0) << 2) + (vp1 - vq1) + 4) >> 3)
            .max(-tc)
            .min(tc)
            & m_mask;
        p0[c] = (vp0 + delta).clamp(0, 255) as u8;
        q0[c] = (vq0 - delta).clamp(0, 255) as u8;
    }
}

#[inline(always)]
fn expand_chroma_bs4(bs: [u8; 4], ca_idx: usize) -> ([i16; 16], [i16; 16]) {
    let mut tc = [0i16; 16];
    let mut act = [0i16; 16];
    for (seg, &b) in bs.iter().enumerate() {
        if b != 0 {
            let t = (TC0_TABLE[ca_idx][(b - 1) as usize] + 1) as i16;
            let o = seg * 2;
            tc[o] = t;
            tc[o + 1] = t;
            tc[8 + o] = t;
            tc[8 + o + 1] = t;
            act[o] = -1;
            act[o + 1] = -1;
            act[8 + o] = -1;
            act[8 + o + 1] = -1;
        }
    }
    (tc, act)
}

/// Filter both `Cb` and `Cr` (8 columns each = 16 pixels) across a horizontal chroma edge
/// when both planes share the same `cqp` and `bS` is in `0..=3`.
#[inline]
#[allow(clippy::too_many_arguments)]
pub(crate) fn filter_chroma_uv_h8_normal(
    u: &mut [u8],
    v: &mut [u8],
    stride: usize,
    base: usize,
    bs: [u8; 4],
    ca_idx: usize,
    alpha: i32,
    beta: i32,
) {
    let s1 = stride;
    let s2 = stride * 2;
    let (tc_arr, active) = expand_chroma_bs4(bs, ca_idx);
    let mut p1 = [0u8; 16];
    let mut p0 = [0u8; 16];
    let mut q0 = [0u8; 16];
    let mut q1 = [0u8; 16];
    p1[..8].copy_from_slice(&u[base - s2..base - s2 + 8]);
    p0[..8].copy_from_slice(&u[base - s1..base - s1 + 8]);
    q0[..8].copy_from_slice(&u[base..base + 8]);
    q1[..8].copy_from_slice(&u[base + s1..base + s1 + 8]);
    p1[8..].copy_from_slice(&v[base - s2..base - s2 + 8]);
    p0[8..].copy_from_slice(&v[base - s1..base - s1 + 8]);
    q0[8..].copy_from_slice(&v[base..base + 8]);
    q1[8..].copy_from_slice(&v[base + s1..base + s1 + 8]);
    filter_chroma_16_normal_vec(
        &p1,
        &mut p0,
        &mut q0,
        &q1,
        alpha as i16,
        beta as i16,
        &tc_arr,
        &active,
    );
    u[base - s1..base - s1 + 8].copy_from_slice(&p0[..8]);
    u[base..base + 8].copy_from_slice(&q0[..8]);
    v[base - s1..base - s1 + 8].copy_from_slice(&p0[8..]);
    v[base..base + 8].copy_from_slice(&q0[8..]);
}

/// Filter both `Cb` and `Cr` (8 rows each = 16 pixels) across a vertical chroma edge
/// when both planes share the same `cqp` and `bS` is in `0..=3`.
#[inline]
#[allow(clippy::too_many_arguments)]
pub(crate) fn filter_chroma_uv_v8_normal(
    u: &mut [u8],
    v: &mut [u8],
    stride: usize,
    base: usize,
    bs: [u8; 4],
    ca_idx: usize,
    alpha: i32,
    beta: i32,
) {
    let (tc_arr, active) = expand_chroma_bs4(bs, ca_idx);
    let mut p1 = [0u8; 16];
    let mut p0 = [0u8; 16];
    let mut q0 = [0u8; 16];
    let mut q1 = [0u8; 16];
    let mut pos = base;
    for r in 0..8 {
        let ru: &[u8; 4] = u[pos - 2..pos + 2].try_into().unwrap();
        let rv: &[u8; 4] = v[pos - 2..pos + 2].try_into().unwrap();
        p1[r] = ru[0];
        p0[r] = ru[1];
        q0[r] = ru[2];
        q1[r] = ru[3];
        p1[8 + r] = rv[0];
        p0[8 + r] = rv[1];
        q0[8 + r] = rv[2];
        q1[8 + r] = rv[3];
        pos += stride;
    }
    filter_chroma_16_normal_vec(
        &p1,
        &mut p0,
        &mut q0,
        &q1,
        alpha as i16,
        beta as i16,
        &tc_arr,
        &active,
    );
    let mut pos = base;
    for r in 0..8 {
        u[pos - 1] = p0[r];
        u[pos] = q0[r];
        v[pos - 1] = p0[8 + r];
        v[pos] = q0[8 + r];
        pos += stride;
    }
}
