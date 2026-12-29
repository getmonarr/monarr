//! Progressive 4:2:0 H.264 motion vector prediction, direct mode derivation
//! (spatial & temporal), and weighted prediction parameters.

use super::headers::PredWeightTable;
use super::transform::RC_TO_BLK4;

/// Compact co-located reference picture motion snapshot (for B-slice direct mode).
/// When `direct_8x8` is true, stores only 4 blocks/MB (the 4 corner blocks `0, 5, 10, 15`),
/// cutting snapshot memory and copy cost by 4x; `ref_poc_l0/l1` are 32-entry lookup tables
/// instead of per-block `i32` arrays (saving 1+ MiB per 1080p DPB frame).
#[derive(Default)]
pub(crate) struct ColMotion {
    pub is_intra: bool,
    pub is_p_slice: bool,
    pub direct_8x8: bool,
    pub poc: i32,
    pub mv_l0: Vec<[i16; 2]>,
    pub mv_l1: Vec<[i16; 2]>,
    pub ref_l0: Vec<i8>,
    pub ref_l1: Vec<i8>,
    pub ref_poc_l0: [i32; 32],
    pub ref_poc_l1: [i32; 32],
}

/// Flat per-4x4-block motion storage for a progressive picture (`total_mbs * 16`).
/// Block index within MB `mb_idx` uses H.264 raster-of-8x8s (`RC_TO_BLK4[r][c]`).
#[inline(always)]
pub(crate) fn neighbor_left(
    mv: &[[i16; 2]],
    ref_idx: &[i8],
    mb_x: usize,
    mb_idx: usize,
    x4: usize,
    y4: usize,
) -> Option<([i16; 2], i8)> {
    let (n_mb, nx) = if x4 > 0 {
        (mb_idx, x4 - 1)
    } else if mb_x > 0 {
        (mb_idx - 1, 3)
    } else {
        return None;
    };
    let pos = n_mb * 16 + RC_TO_BLK4[y4][nx];
    Some((mv[pos], ref_idx[pos]))
}

#[inline(always)]
pub(crate) fn neighbor_above(
    mv: &[[i16; 2]],
    ref_idx: &[i8],
    mb_y: usize,
    mb_idx: usize,
    mb_w: usize,
    x4: usize,
    y4: usize,
) -> Option<([i16; 2], i8)> {
    let (n_mb, ny) = if y4 > 0 {
        (mb_idx, y4 - 1)
    } else if mb_y > 0 {
        (mb_idx - mb_w, 3)
    } else {
        return None;
    };
    let pos = n_mb * 16 + RC_TO_BLK4[ny][x4];
    Some((mv[pos], ref_idx[pos]))
}

/// Above-right neighbor C, falling back to above-left D per H.264 §8.4.1.3.2.
/// `w4` is partition width in 4x4 units (1, 2, or 4).
#[inline(always)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn neighbor_above_right_or_left(
    mv: &[[i16; 2]],
    ref_idx: &[i8],
    mb_x: usize,
    mb_y: usize,
    mb_idx: usize,
    mb_w: usize,
    x4: usize,
    y4: usize,
    w4: usize,
) -> Option<([i16; 2], i8)> {
    // Check C availability: (x4 + w4, y4 - 1).
    let c = if y4 == 0 {
        let cx = x4 + w4;
        if cx < 4 {
            if mb_y > 0 {
                let pos = (mb_idx - mb_w) * 16 + RC_TO_BLK4[3][cx];
                Some((mv[pos], ref_idx[pos]))
            } else {
                None
            }
        } else if mb_y > 0 && mb_x + 1 < mb_w {
            let pos = (mb_idx - mb_w + 1) * 16 + RC_TO_BLK4[3][0];
            Some((mv[pos], ref_idx[pos]))
        } else {
            None
        }
    } else {
        let cx = x4 + w4;
        // Inside an MB, C is only already-decoded if it precedes the current 4x4 block in scan order.
        let avail = cx < 4 && RC_TO_BLK4[y4 - 1][cx] < RC_TO_BLK4[y4][x4];
        if avail {
            let pos = mb_idx * 16 + RC_TO_BLK4[y4 - 1][cx];
            Some((mv[pos], ref_idx[pos]))
        } else {
            None
        }
    };

    if c.is_some() {
        return c;
    }

    // Fallback to D: (x4 - 1, y4 - 1).
    let (d_mb, dx, dy) = match (x4 > 0, y4 > 0) {
        (true, true) => (mb_idx, x4 - 1, y4 - 1),
        (false, true) => {
            if mb_x > 0 {
                (mb_idx - 1, 3, y4 - 1)
            } else {
                return None;
            }
        }
        (true, false) => {
            if mb_y > 0 {
                (mb_idx - mb_w, x4 - 1, 3)
            } else {
                return None;
            }
        }
        (false, false) => {
            if mb_x > 0 && mb_y > 0 {
                (mb_idx - mb_w - 1, 3, 3)
            } else {
                return None;
            }
        }
    };
    let pos = d_mb * 16 + RC_TO_BLK4[dy][dx];
    Some((mv[pos], ref_idx[pos]))
}

#[inline(always)]
fn median3(a: i16, b: i16, c: i16) -> i16 {
    a.max(b).min(a.min(b).max(c))
}

/// Core H.264 §8.4.1.3.1 median / single-match MV prediction from `(A, B, C)`.
#[inline(always)]
fn combine_abc(
    a: Option<([i16; 2], i8)>,
    b: Option<([i16; 2], i8)>,
    c: Option<([i16; 2], i8)>,
    target_ref: i8,
) -> [i16; 2] {
    let ra = a.map_or(-1, |(_, r)| r);
    let rb = b.map_or(-1, |(_, r)| r);
    let rc = c.map_or(-1, |(_, r)| r);
    let matches =
        u8::from(ra == target_ref) + u8::from(rb == target_ref) + u8::from(rc == target_ref);
    if matches == 1 {
        if ra == target_ref {
            return a.unwrap().0;
        }
        if rb == target_ref {
            return b.unwrap().0;
        }
        return c.unwrap().0;
    }
    if b.is_none() && c.is_none() {
        if let Some((m, _)) = a {
            return m;
        }
    }
    let ma = a.map_or([0, 0], |(m, _)| m);
    let mb = b.map_or([0, 0], |(m, _)| m);
    let mc = c.map_or([0, 0], |(m, _)| m);
    [median3(ma[0], mb[0], mc[0]), median3(ma[1], mb[1], mc[1])]
}

/// Predict MV for any partition `(x4, y4, w4, h4)` (in 4x4 units), handling
/// H.264 directional overrides for `16x8` (`w4=4, h4=2`) and `8x16` (`w4=2, h4=4`).
#[inline]
#[allow(clippy::too_many_arguments)]
pub(crate) fn predict_mv(
    mv: &[[i16; 2]],
    ref_idx: &[i8],
    mb_x: usize,
    mb_y: usize,
    mb_idx: usize,
    mb_w: usize,
    x4: usize,
    y4: usize,
    w4: usize,
    h4: usize,
    target_ref: i8,
) -> [i16; 2] {
    let a = neighbor_left(mv, ref_idx, mb_x, mb_idx, x4, y4);
    let b = neighbor_above(mv, ref_idx, mb_y, mb_idx, mb_w, x4, y4);
    let c = neighbor_above_right_or_left(mv, ref_idx, mb_x, mb_y, mb_idx, mb_w, x4, y4, w4);

    // Directional overrides (§8.4.1.3.1):
    if w4 == 4 && h4 == 2 {
        // 16x8
        if y4 == 0 {
            if let Some((m, r)) = b {
                if r == target_ref {
                    return m;
                }
            }
        } else if let Some((m, r)) = a {
            if r == target_ref {
                return m;
            }
        }
    } else if w4 == 2 && h4 == 4 {
        // 8x16
        if x4 == 0 {
            if let Some((m, r)) = a {
                if r == target_ref {
                    return m;
                }
            }
        } else if let Some((m, r)) = c {
            if r == target_ref {
                return m;
            }
        }
    }

    combine_abc(a, b, c, target_ref)
}

/// P_Skip MV derivation (H.264 §8.4.1.1).
#[inline]
pub(crate) fn predict_p_skip_mv(
    mv_l0: &[[i16; 2]],
    ref_l0: &[i8],
    mb_x: usize,
    mb_y: usize,
    mb_idx: usize,
    mb_w: usize,
) -> [i16; 2] {
    let a = neighbor_left(mv_l0, ref_l0, mb_x, mb_idx, 0, 0);
    let b = neighbor_above(mv_l0, ref_l0, mb_y, mb_idx, mb_w, 0, 0);
    let a_zero = a.is_none_or(|(m, r)| r == 0 && m == [0, 0]);
    let b_zero = b.is_none_or(|(m, r)| r == 0 && m == [0, 0]);
    if a_zero || b_zero {
        return [0, 0];
    }
    let c = neighbor_above_right_or_left(mv_l0, ref_l0, mb_x, mb_y, mb_idx, mb_w, 0, 0, 4);
    combine_abc(a, b, c, 0)
}

/// Result of direct mode MV derivation for one 8x8 or 4x4 block.
#[derive(Clone, Copy)]
pub(crate) struct DirectMotion {
    pub mv_l0: [i16; 2],
    pub mv_l1: [i16; 2],
    pub ref_l0: i8,
    pub ref_l1: i8,
}

/// Spatial direct base prediction from MB-origin neighbors (invariant across the MB).
#[inline]
#[allow(clippy::too_many_arguments)]
pub(crate) fn spatial_direct_base(
    mv_l0: &[[i16; 2]],
    ref_l0: &[i8],
    mv_l1: &[[i16; 2]],
    ref_l1: &[i8],
    mb_x: usize,
    mb_y: usize,
    mb_idx: usize,
    mb_w: usize,
) -> DirectMotion {
    let derive_list = |mv: &[[i16; 2]], rf: &[i8]| -> ([i16; 2], i8) {
        let a = neighbor_left(mv, rf, mb_x, mb_idx, 0, 0);
        let b = neighbor_above(mv, rf, mb_y, mb_idx, mb_w, 0, 0);
        let c = neighbor_above_right_or_left(mv, rf, mb_x, mb_y, mb_idx, mb_w, 0, 0, 4);
        let ra = a.map_or(-1, |(_, r)| r);
        let rb = b.map_or(-1, |(_, r)| r);
        let rc = c.map_or(-1, |(_, r)| r);
        let mut min_r = i8::MAX;
        if ra >= 0 {
            min_r = min_r.min(ra);
        }
        if rb >= 0 {
            min_r = min_r.min(rb);
        }
        if rc >= 0 {
            min_r = min_r.min(rc);
        }
        if min_r == i8::MAX {
            ([0, 0], -1)
        } else {
            (combine_abc(a, b, c, min_r), min_r)
        }
    };

    let (m0, r0) = derive_list(mv_l0, ref_l0);
    let (m1, r1) = derive_list(mv_l1, ref_l1);
    if r0 < 0 && r1 < 0 {
        DirectMotion {
            mv_l0: [0, 0],
            mv_l1: [0, 0],
            ref_l0: 0,
            ref_l1: 0,
        }
    } else {
        DirectMotion {
            mv_l0: m0,
            mv_l1: m1,
            ref_l0: r0,
            ref_l1: r1,
        }
    }
}

/// Apply spatial direct co-located zero-MV check (H.264 §8.4.1.2.2) for block `blk`.
#[inline]
pub(crate) fn spatial_direct_col_zero(
    mut dm: DirectMotion,
    col: Option<&ColMotion>,
    mb_idx: usize,
    blk: usize,
    direct_8x8_inference: bool,
) -> DirectMotion {
    if dm.ref_l0 != 0 && dm.ref_l1 != 0 {
        return dm;
    }
    let Some(col) = col else {
        return dm;
    };
    if col.is_intra {
        return dm;
    }
    const INFERENCE_MAP: [usize; 4] = [0, 5, 10, 15];
    let pos = if col.direct_8x8 {
        mb_idx * 4 + (blk >> 2)
    } else {
        let eff_blk = if direct_8x8_inference {
            INFERENCE_MAP[blk >> 2]
        } else {
            blk
        };
        mb_idx * 16 + eff_blk
    };
    if pos >= col.ref_l0.len() {
        return dm;
    }
    let cr0 = col.ref_l0[pos];
    let col_zero = if cr0 == 0 {
        let cmv = col.mv_l0[pos];
        cmv[0].abs() <= 1 && cmv[1].abs() <= 1
    } else if cr0 < 0 && !col.is_p_slice && col.ref_l1[pos] == 0 {
        let cmv = col.mv_l1[pos];
        cmv[0].abs() <= 1 && cmv[1].abs() <= 1
    } else {
        false
    };
    if col_zero {
        if dm.ref_l0 == 0 {
            dm.mv_l0 = [0, 0];
        }
        if dm.ref_l1 == 0 {
            dm.mv_l1 = [0, 0];
        }
    }
    dm
}

/// Temporal direct mode MV derivation (H.264 §8.4.1.2.3) for progressive frame `col`.
#[inline]
#[allow(clippy::too_many_arguments)]
pub(crate) fn temporal_direct_blk(
    col: Option<&ColMotion>,
    ref_poc_l0: &[i32],
    ref_lt_l0: &[bool],
    cur_poc: i32,
    mb_idx: usize,
    blk: usize,
    direct_8x8_inference: bool,
) -> DirectMotion {
    const FALLBACK: DirectMotion = DirectMotion {
        mv_l0: [0, 0],
        mv_l1: [0, 0],
        ref_l0: 0,
        ref_l1: 0,
    };
    let Some(col) = col else {
        return FALLBACK;
    };
    if col.is_intra {
        return FALLBACK;
    }
    const INFERENCE_MAP: [usize; 4] = [0, 5, 10, 15];
    let pos = if col.direct_8x8 {
        mb_idx * 4 + (blk >> 2)
    } else {
        let eff_blk = if direct_8x8_inference {
            INFERENCE_MAP[blk >> 2]
        } else {
            blk
        };
        mb_idx * 16 + eff_blk
    };
    if pos >= col.ref_l0.len() {
        return FALLBACK;
    }
    let (col_mv, col_ref_poc) = if col.ref_l0[pos] >= 0 {
        let r0 = (col.ref_l0[pos] as usize) & 31;
        (col.mv_l0[pos], col.ref_poc_l0[r0])
    } else if !col.is_p_slice && col.ref_l1[pos] >= 0 {
        let r1 = (col.ref_l1[pos] as usize) & 31;
        (col.mv_l1[pos], col.ref_poc_l1[r1])
    } else {
        return FALLBACK;
    };

    let ref0 = ref_poc_l0
        .iter()
        .position(|&p| p == col_ref_poc)
        .unwrap_or(0);
    let poc0 = ref_poc_l0.get(ref0).copied().unwrap_or(0);
    let poc1 = col.poc;
    let td = (poc1 - poc0).clamp(-128, 127);
    let is_lt = ref_lt_l0.get(ref0).copied().unwrap_or(false);
    let scale = if td == 0 || is_lt {
        256
    } else {
        let tb = (cur_poc - poc0).clamp(-128, 127);
        let tx = (16384 + (td.abs() >> 1)) / td;
        ((tb * tx + 32) >> 6).clamp(-1024, 1023)
    };
    let mvx = i32::from(col_mv[0]);
    let mvy = i32::from(col_mv[1]);
    let mx = (scale * mvx + 128) >> 8;
    let my = (scale * mvy + 128) >> 8;
    DirectMotion {
        mv_l0: [mx as i16, my as i16],
        mv_l1: [(mx - mvx) as i16, (my - mvy) as i16],
        ref_l0: ref0 as i8,
        ref_l1: 0,
    }
}

/// Precomputed slice-level weighting parameters (zero heap alloc for implicit table).
pub(crate) struct SliceWeights {
    pub mode: u8, // 0 = none, 1 = explicit, 2 = implicit
    pub explicit: Option<PredWeightTable>,
    /// Implicit L0 weights `[l0_idx][l1_idx]` (`w1 = 64 - w0`, `log2_denom = 5`).
    pub implicit_w0: [[i16; 16]; 16],
}

impl SliceWeights {
    pub(crate) fn build(
        mode: u8,
        explicit: Option<PredWeightTable>,
        cur_poc: i32,
        ref_poc_l0: &[i32],
        ref_poc_l1: &[i32],
        ref_lt_l0: &[bool],
        ref_lt_l1: &[bool],
    ) -> Self {
        let mut implicit_w0 = [[32i16; 16]; 16];
        if mode == 2 {
            for (i0, (&poc0, &lt0)) in ref_poc_l0.iter().zip(ref_lt_l0).enumerate().take(16) {
                for (i1, (&poc1, &lt1)) in ref_poc_l1.iter().zip(ref_lt_l1).enumerate().take(16) {
                    if lt0 || lt1 {
                        implicit_w0[i0][i1] = 32;
                    } else {
                        let td = (poc1 - poc0).clamp(-128, 127);
                        if td == 0 {
                            implicit_w0[i0][i1] = 32;
                        } else {
                            let tb = (cur_poc - poc0).clamp(-128, 127);
                            let tx = (16384 + (td.abs() / 2)) / td;
                            let w1 = (tb * tx + 32) >> 8;
                            implicit_w0[i0][i1] = if (-64..=128).contains(&w1) {
                                (64 - w1) as i16
                            } else {
                                32
                            };
                        }
                    }
                }
            }
        }
        Self {
            mode,
            explicit,
            implicit_w0,
        }
    }
}
