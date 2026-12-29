//! In-place ITU-T H.264 §8.7 deblocking filter on padded 8-bit 4:2:0 planes.
//! Eliminates all `Vec<i32>` picture copies and skips `bS == 0` edges instantly.

use super::transform::CHROMA_QP_TABLE;
use crate::encode::core::plane::PaddedFrame;

/// Compact per-macroblock metadata for §8.7 deblocking.
#[derive(Clone, Copy, Default)]
pub(crate) struct MbDeblock {
    pub is_intra: bool,
    pub is_8x8dct: bool,
    pub qp: u8,
    /// Bitmask of non-zero 4x4 luma blocks in raster order (`bit = y*4 + x`).
    pub nz_luma: u16,
    /// Per-8x8-quadrant quarter-pel MVs `[TL, TR, BL, BR]`.
    pub mvs: [(i16, i16); 4],
}

#[inline(always)]
fn mv_diff_ge4(a: (i16, i16), b: (i16, i16)) -> bool {
    (i32::from(a.0) - i32::from(b.0)).abs() >= 4 || (i32::from(a.1) - i32::from(b.1)).abs() >= 4
}

// Table 8-16: alpha' (8-bit)
const ALPHA: [i32; 52] = [
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 4, 4, 5, 6, 7, 8, 9, 10, 12, 13, 15, 17, 20,
    22, 25, 28, 32, 36, 40, 45, 50, 56, 63, 71, 80, 90, 101, 113, 127, 144, 162, 182, 203, 226,
    255, 255,
];

// Table 8-16: beta' (8-bit)
const BETA: [i32; 52] = [
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 6, 6, 7, 7, 8, 8,
    9, 9, 10, 10, 11, 11, 12, 12, 13, 13, 14, 14, 15, 15, 16, 16, 17, 17, 18, 18,
];

// Table 8-17: t'C0 (8-bit) indexed by `[indexA][bS - 1]`.
#[rustfmt::skip]
const TC0: [[i32; 3]; 52] = [
    [0,0,0],[0,0,0],[0,0,0],[0,0,0],[0,0,0],[0,0,0],[0,0,0],[0,0,0],
    [0,0,0],[0,0,0],[0,0,0],[0,0,0],[0,0,0],[0,0,0],[0,0,0],[0,0,0],
    [0,0,0],[0,0,1],[0,0,1],[0,0,1],[0,0,1],[0,1,1],[0,1,1],[1,1,1],
    [1,1,1],[1,1,1],[1,1,1],[1,1,2],[1,1,2],[1,1,2],[1,1,2],[1,2,3],
    [1,2,3],[2,2,3],[2,2,4],[2,3,4],[2,3,4],[3,3,5],[3,4,6],[3,4,6],
    [4,5,7],[4,5,8],[4,6,9],[5,7,10],[6,8,11],[6,8,13],[7,10,14],[8,11,16],
    [9,12,18],[10,13,20],[11,15,23],[13,17,25],
];

/// Precomputed threshold bundle for one deblock edge.
#[derive(Clone, Copy)]
struct EdgeParams {
    bs: u8,
    alpha: i32,
    beta: i32,
    tc0: i32,
}

/// Filter one 1D luma edge (`p3 p2 p1 p0 | q0 q1 q2 q3`).
/// Returns `true` iff any sample was modified.
#[inline(always)]
fn filter_luma_sample(s: &mut [i32; 8], e: EdgeParams) -> bool {
    let ap_q = (s[3] - s[4]).abs();
    let ap_p = (s[2] - s[3]).abs();
    let ap_q1 = (s[5] - s[4]).abs();
    if ap_q >= e.alpha || ap_p >= e.beta || ap_q1 >= e.beta {
        return false;
    }

    let (p3, op2, op1, op0) = (s[0], s[1], s[2], s[3]);
    let (oq0, oq1, oq2, q3) = (s[4], s[5], s[6], s[7]);
    let ap = (op2 - op0).abs();
    let aq = (oq2 - oq0).abs();

    if e.bs == 4 {
        let small = ap_q < ((e.alpha >> 2) + 2);
        if ap < e.beta && small {
            s[3] = (op2 + 2 * op1 + 2 * op0 + 2 * oq0 + oq1 + 4) >> 3;
            s[2] = (op2 + op1 + op0 + oq0 + 2) >> 2;
            s[1] = (2 * p3 + 3 * op2 + op1 + op0 + oq0 + 4) >> 3;
        } else {
            s[3] = (2 * op1 + op0 + oq1 + 2) >> 2;
        }
        if aq < e.beta && small {
            s[4] = (op1 + 2 * op0 + 2 * oq0 + 2 * oq1 + oq2 + 4) >> 3;
            s[5] = (op0 + oq0 + oq1 + oq2 + 2) >> 2;
            s[6] = (2 * q3 + 3 * oq2 + oq1 + oq0 + op0 + 4) >> 3;
        } else {
            s[4] = (2 * oq1 + oq0 + op1 + 2) >> 2;
        }
    } else {
        let tc = e.tc0 + i32::from(ap < e.beta) + i32::from(aq < e.beta);
        let delta = ((((oq0 - op0) << 2) + (op1 - oq1) + 4) >> 3).clamp(-tc, tc);
        s[3] = (op0 + delta).clamp(0, 255);
        s[4] = (oq0 - delta).clamp(0, 255);
        if ap < e.beta {
            s[2] = op1 + (((op2 + ((op0 + oq0 + 1) >> 1) - (op1 << 1)) >> 1).clamp(-e.tc0, e.tc0));
        }
        if aq < e.beta {
            s[5] = oq1 + (((oq2 + ((op0 + oq0 + 1) >> 1) - (oq1 << 1)) >> 1).clamp(-e.tc0, e.tc0));
        }
    }
    true
}

/// Filter one 1D chroma edge (`p1 p0 | q0 q1`). Returns `true` iff modified.
#[inline(always)]
fn filter_chroma_sample(p1: i32, p0: &mut i32, q0: &mut i32, q1: i32, e: EdgeParams) -> bool {
    if (*p0 - *q0).abs() >= e.alpha || (p1 - *p0).abs() >= e.beta || (q1 - *q0).abs() >= e.beta {
        return false;
    }
    let (op0, oq0) = (*p0, *q0);
    if e.bs == 4 {
        *p0 = (2 * p1 + op0 + q1 + 2) >> 2;
        *q0 = (2 * q1 + oq0 + p1 + 2) >> 2;
    } else {
        let tc = e.tc0 + 1;
        let delta = ((((oq0 - op0) << 2) + (p1 - q1) + 4) >> 3).clamp(-tc, tc);
        *p0 = (op0 + delta).clamp(0, 255);
        *q0 = (oq0 - delta).clamp(0, 255);
    }
    true
}

#[inline(always)]
fn edge_params(bs: u8, qp_av: usize) -> EdgeParams {
    EdgeParams {
        bs,
        alpha: ALPHA[qp_av],
        beta: BETA[qp_av],
        tc0: if bs < 4 {
            TC0[qp_av][(bs - 1) as usize]
        } else {
            0
        },
    }
}

#[inline(always)]
fn filter_luma_v(buf: &mut [u8], stride: usize, pos: usize, bs: u8, qp_av: usize) {
    let e = edge_params(bs, qp_av);
    if e.alpha == 0 {
        return;
    }
    for r in 0..4 {
        let idx = pos + r * stride;
        let p0 = i32::from(buf[idx - 1]);
        let q0 = i32::from(buf[idx]);
        if (p0 - q0).abs() >= e.alpha {
            continue;
        }
        let mut s = [
            i32::from(buf[idx - 4]),
            i32::from(buf[idx - 3]),
            i32::from(buf[idx - 2]),
            p0,
            q0,
            i32::from(buf[idx + 1]),
            i32::from(buf[idx + 2]),
            i32::from(buf[idx + 3]),
        ];
        if filter_luma_sample(&mut s, e) {
            buf[idx - 3] = s[1] as u8;
            buf[idx - 2] = s[2] as u8;
            buf[idx - 1] = s[3] as u8;
            buf[idx] = s[4] as u8;
            buf[idx + 1] = s[5] as u8;
            buf[idx + 2] = s[6] as u8;
        }
    }
}

#[inline(always)]
fn filter_luma_h(buf: &mut [u8], stride: usize, pos: usize, bs: u8, qp_av: usize) {
    let e = edge_params(bs, qp_av);
    if e.alpha == 0 {
        return;
    }
    let s2 = 2 * stride;
    let s3 = 3 * stride;
    let s4 = 4 * stride;
    for c in 0..4 {
        let idx = pos + c;
        let p0 = i32::from(buf[idx - stride]);
        let q0 = i32::from(buf[idx]);
        if (p0 - q0).abs() >= e.alpha {
            continue;
        }
        let mut s = [
            i32::from(buf[idx - s4]),
            i32::from(buf[idx - s3]),
            i32::from(buf[idx - s2]),
            p0,
            q0,
            i32::from(buf[idx + stride]),
            i32::from(buf[idx + s2]),
            i32::from(buf[idx + s3]),
        ];
        if filter_luma_sample(&mut s, e) {
            buf[idx - s3] = s[1] as u8;
            buf[idx - s2] = s[2] as u8;
            buf[idx - stride] = s[3] as u8;
            buf[idx] = s[4] as u8;
            buf[idx + stride] = s[5] as u8;
            buf[idx + s2] = s[6] as u8;
        }
    }
}

#[inline(always)]
fn filter_chroma_v(buf: &mut [u8], stride: usize, pos: usize, bs: u8, qp_av: usize) {
    let e = edge_params(bs, qp_av);
    if e.alpha == 0 {
        return;
    }
    for r in 0..2 {
        let idx = pos + r * stride;
        let mut p0 = i32::from(buf[idx - 1]);
        let mut q0 = i32::from(buf[idx]);
        if (p0 - q0).abs() >= e.alpha {
            continue;
        }
        let p1 = i32::from(buf[idx - 2]);
        let q1 = i32::from(buf[idx + 1]);
        if filter_chroma_sample(p1, &mut p0, &mut q0, q1, e) {
            buf[idx - 1] = p0 as u8;
            buf[idx] = q0 as u8;
        }
    }
}

#[inline(always)]
fn filter_chroma_h(buf: &mut [u8], stride: usize, pos: usize, bs: u8, qp_av: usize) {
    let e = edge_params(bs, qp_av);
    if e.alpha == 0 {
        return;
    }
    for c in 0..2 {
        let idx = pos + c;
        let mut p0 = i32::from(buf[idx - stride]);
        let mut q0 = i32::from(buf[idx]);
        if (p0 - q0).abs() >= e.alpha {
            continue;
        }
        let p1 = i32::from(buf[idx - 2 * stride]);
        let q1 = i32::from(buf[idx + stride]);
        if filter_chroma_sample(p1, &mut p0, &mut q0, q1, e) {
            buf[idx - stride] = p0 as u8;
            buf[idx] = q0 as u8;
        }
    }
}

#[inline(always)]
fn chroma_qp_from_luma(luma_qp: usize, offset: i32) -> usize {
    let idx = (luma_qp as i32 + offset).clamp(0, 51) as usize;
    usize::from(CHROMA_QP_TABLE[idx])
}

/// Deblock an entire coded frame in place (`disable_deblocking_filter_idc = 0`,
/// `alpha/beta` offsets = `0`, given `chroma_qp_index_offset`).
pub(crate) fn deblock_frame(
    frame: &mut PaddedFrame,
    grid: &[MbDeblock],
    w_mbs: usize,
    h_mbs: usize,
    chroma_qp_offset: i32,
) {
    let ys = frame.y_stride;
    let yo = frame.y_origin();
    let cs = frame.c_stride;
    let co = frame.c_origin();

    for mb_y in 0..h_mbs {
        for mb_x in 0..w_mbs {
            let mbi = mb_y * w_mbs + mb_x;
            let q = &grid[mbi];
            let q_qp = usize::from(q.qp);
            let q_qpc = chroma_qp_from_luma(q_qp, chroma_qp_offset);

            // ---- Vertical edges (x = 0, 4, 8, 12) ----
            if mb_x > 0 {
                let p = &grid[mbi - 1];
                let mv_diff_top = mv_diff_ge4(p.mvs[1], q.mvs[0]);
                let mv_diff_bot = mv_diff_ge4(p.mvs[3], q.mvs[2]);
                let any_edge = p.is_intra
                    || q.is_intra
                    || mv_diff_top
                    || mv_diff_bot
                    || (p.nz_luma & 0x8888) != 0
                    || (q.nz_luma & 0x1111) != 0;
                if any_edge {
                    let p_qp = usize::from(p.qp);
                    let qp_av = (p_qp + q_qp + 1) >> 1;
                    if ALPHA[qp_av] != 0 {
                        let qpc_av = (chroma_qp_from_luma(p_qp, chroma_qp_offset) + q_qpc + 1) >> 1;
                        let is_intra_edge = p.is_intra || q.is_intra;
                        for by in 0..4 {
                            let bs = if is_intra_edge {
                                4
                            } else if ((p.nz_luma >> (by * 4 + 3)) & 1 != 0)
                                || ((q.nz_luma >> (by * 4)) & 1 != 0)
                            {
                                2
                            } else if (by < 2 && mv_diff_top) || (by >= 2 && mv_diff_bot) {
                                1
                            } else {
                                0
                            };
                            if bs != 0 {
                                let pos = yo + (mb_y * 16 + by * 4) * ys + mb_x * 16;
                                filter_luma_v(&mut frame.y, ys, pos, bs, qp_av);
                                let cpos = co + (mb_y * 8 + by * 2) * cs + mb_x * 8;
                                filter_chroma_v(&mut frame.u, cs, cpos, bs, qpc_av);
                                filter_chroma_v(&mut frame.v, cs, cpos, bs, qpc_av);
                            }
                        }
                    }
                }
            }

            // Internal vertical edges (intra, non-zero coeffs, or 8x16 MV diff at edge == 2).
            let int_v_top = !q.is_intra && mv_diff_ge4(q.mvs[0], q.mvs[1]);
            let int_v_bot = !q.is_intra && mv_diff_ge4(q.mvs[2], q.mvs[3]);
            if (q.is_intra || q.nz_luma != 0 || int_v_top || int_v_bot) && ALPHA[q_qp] != 0 {
                const V_EDGE_MASK: [u16; 4] = [0, 0x3333, 0x6666, 0xCCCC];
                for (edge, &mask) in V_EDGE_MASK.iter().enumerate().skip(1) {
                    // H.264 §8.7.2.1: 8x8 transform skips internal odd edges (x = 4, 12).
                    if q.is_8x8dct && (edge & 1) != 0 {
                        continue;
                    }
                    if !q.is_intra
                        && (q.nz_luma & mask) == 0
                        && !(edge == 2 && (int_v_top || int_v_bot))
                    {
                        continue;
                    }
                    for by in 0..4 {
                        let bs = if q.is_intra {
                            3
                        } else if ((q.nz_luma >> (by * 4 + edge - 1)) & 1 != 0)
                            || ((q.nz_luma >> (by * 4 + edge)) & 1 != 0)
                        {
                            2
                        } else if edge == 2 && ((by < 2 && int_v_top) || (by >= 2 && int_v_bot)) {
                            1
                        } else {
                            0
                        };
                        if bs != 0 {
                            let pos = yo + (mb_y * 16 + by * 4) * ys + mb_x * 16 + edge * 4;
                            filter_luma_v(&mut frame.y, ys, pos, bs, q_qp);
                            if edge == 2 {
                                let cpos = co + (mb_y * 8 + by * 2) * cs + mb_x * 8 + 4;
                                filter_chroma_v(&mut frame.u, cs, cpos, bs, q_qpc);
                                filter_chroma_v(&mut frame.v, cs, cpos, bs, q_qpc);
                            }
                        }
                    }
                }
            }

            // ---- Horizontal edges (y = 0, 4, 8, 12) ----
            if mb_y > 0 {
                let p = &grid[mbi - w_mbs];
                let mv_diff_left = mv_diff_ge4(p.mvs[2], q.mvs[0]);
                let mv_diff_right = mv_diff_ge4(p.mvs[3], q.mvs[1]);
                let any_edge = p.is_intra
                    || q.is_intra
                    || mv_diff_left
                    || mv_diff_right
                    || (p.nz_luma & 0xF000) != 0
                    || (q.nz_luma & 0x000F) != 0;
                if any_edge {
                    let p_qp = usize::from(p.qp);
                    let qp_av = (p_qp + q_qp + 1) >> 1;
                    if ALPHA[qp_av] != 0 {
                        let qpc_av = (chroma_qp_from_luma(p_qp, chroma_qp_offset) + q_qpc + 1) >> 1;
                        let is_intra_edge = p.is_intra || q.is_intra;
                        for bx in 0..4 {
                            let bs = if is_intra_edge {
                                4
                            } else if ((p.nz_luma >> (12 + bx)) & 1 != 0)
                                || ((q.nz_luma >> bx) & 1 != 0)
                            {
                                2
                            } else if (bx < 2 && mv_diff_left) || (bx >= 2 && mv_diff_right) {
                                1
                            } else {
                                0
                            };
                            if bs != 0 {
                                let pos = yo + mb_y * 16 * ys + mb_x * 16 + bx * 4;
                                filter_luma_h(&mut frame.y, ys, pos, bs, qp_av);
                                let cpos = co + mb_y * 8 * cs + mb_x * 8 + bx * 2;
                                filter_chroma_h(&mut frame.u, cs, cpos, bs, qpc_av);
                                filter_chroma_h(&mut frame.v, cs, cpos, bs, qpc_av);
                            }
                        }
                    }
                }
            }

            let int_h_left = !q.is_intra && mv_diff_ge4(q.mvs[0], q.mvs[2]);
            let int_h_right = !q.is_intra && mv_diff_ge4(q.mvs[1], q.mvs[3]);
            if (q.is_intra || q.nz_luma != 0 || int_h_left || int_h_right) && ALPHA[q_qp] != 0 {
                const H_EDGE_MASK: [u16; 4] = [0, 0x00FF, 0x0FF0, 0xFF00];
                for (edge, &mask) in H_EDGE_MASK.iter().enumerate().skip(1) {
                    // H.264 §8.7.2.1: 8x8 transform skips internal odd edges (y = 4, 12).
                    if q.is_8x8dct && (edge & 1) != 0 {
                        continue;
                    }
                    if !q.is_intra
                        && (q.nz_luma & mask) == 0
                        && !(edge == 2 && (int_h_left || int_h_right))
                    {
                        continue;
                    }
                    for bx in 0..4 {
                        let bs = if q.is_intra {
                            3
                        } else if ((q.nz_luma >> ((edge - 1) * 4 + bx)) & 1 != 0)
                            || ((q.nz_luma >> (edge * 4 + bx)) & 1 != 0)
                        {
                            2
                        } else if edge == 2 && ((bx < 2 && int_h_left) || (bx >= 2 && int_h_right))
                        {
                            1
                        } else {
                            0
                        };
                        if bs != 0 {
                            let pos = yo + (mb_y * 16 + edge * 4) * ys + mb_x * 16 + bx * 4;
                            filter_luma_h(&mut frame.y, ys, pos, bs, q_qp);
                            if edge == 2 {
                                let cpos = co + (mb_y * 8 + 4) * cs + mb_x * 8 + bx * 2;
                                filter_chroma_h(&mut frame.u, cs, cpos, bs, q_qpc);
                                filter_chroma_h(&mut frame.v, cs, cpos, bs, q_qpc);
                            }
                        }
                    }
                }
            }
        }
    }
}
