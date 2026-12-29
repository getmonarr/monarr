//! H.264 intra prediction: Intra_16x16 (4 modes), Intra_4x4 (9 modes),
//! and 4:2:0 Intra_chroma_8x8 (4 modes), reading directly from padded planes.

/// Raster block `(bx, by)` coordinates (in 4-pixel units) for Z-scan index `0..=15`.
pub(crate) const BLK_X: [usize; 16] = [0, 1, 0, 1, 2, 3, 2, 3, 0, 1, 0, 1, 2, 3, 2, 3];
pub(crate) const BLK_Y: [usize; 16] = [0, 0, 1, 1, 0, 0, 1, 1, 2, 2, 3, 3, 2, 2, 3, 3];

/// Whether the 4x4 top-right sample group is available for Intra_4x4 block `blk`
/// (§6.4.11.4, assuming single-slice frame and checking right MB edge via `mb_tr_avail`).
#[inline]
pub(crate) fn i4x4_top_right_avail(blk: usize, mb_x: usize, mb_y: usize, mb_w: usize) -> bool {
    if mb_y == 0 && matches!(blk, 0 | 1 | 4 | 5) {
        return false;
    }
    match blk {
        // Interior blocks whose top-right 4x4 block is already decoded:
        0 | 1 | 2 | 4 | 6 | 8 | 9 | 10 | 12 | 14 => true,
        // Blocks along the right edge of the MB (only block 5 touches mb_tr? No,
        // block 5 is top-right corner of the MB -> reads top-right MB's bottom-left!).
        5 => mb_y > 0 && mb_x + 1 < mb_w,
        // Blocks whose top-right 4x4 neighbor is decoded AFTER them (always unavailable):
        3 | 7 | 11 | 13 | 15 => false,
        _ => false,
    }
}

/// §8.3.1.1 most probable Intra_4x4 prediction mode from left and top neighbors.
#[inline]
pub(crate) fn most_probable_i4x4_mode(
    left_avail: bool,
    left_mode: u8,
    top_avail: bool,
    top_mode: u8,
) -> u8 {
    if !left_avail || !top_avail {
        2 // DC
    } else {
        left_mode.min(top_mode)
    }
}

/// Precomputed Intra_16x16 neighbor samples around a macroblock.
#[derive(Clone, Copy)]
pub(crate) struct Intra16Edge {
    pub top_avail: bool,
    pub left_avail: bool,
    pub top: [u8; 16],
    pub left: [u8; 16],
    pub topleft: u8,
}

impl Intra16Edge {
    #[inline]
    pub(crate) fn gather(
        recon_y: &[u8],
        stride: usize,
        origin: usize,
        mb_x: usize,
        mb_y: usize,
    ) -> Self {
        let base = origin + mb_y * 16 * stride + mb_x * 16;
        let top_avail = mb_y > 0;
        let left_avail = mb_x > 0;
        let mut top = [128u8; 16];
        let mut left = [128u8; 16];
        let mut topleft = 128u8;
        if top_avail {
            top.copy_from_slice(&recon_y[base - stride..base - stride + 16]);
        }
        if left_avail {
            for r in 0..16 {
                left[r] = recon_y[base + r * stride - 1];
            }
        }
        if top_avail && left_avail {
            topleft = recon_y[base - stride - 1];
        }
        Self {
            top_avail,
            left_avail,
            top,
            left,
            topleft,
        }
    }

    #[inline]
    pub(crate) fn allows(&self, mode: u8) -> bool {
        match mode {
            0 => self.top_avail,                    // Vertical
            1 => self.left_avail,                   // Horizontal
            2 => true,                              // DC
            3 => self.top_avail && self.left_avail, // Plane
            _ => false,
        }
    }

    /// §8.3.3 Intra_16x16 prediction into a 16x16 contiguous tile.
    #[inline]
    pub(crate) fn predict(&self, mode: u8, dst: &mut [u8; 256]) {
        match mode {
            0 => {
                // Vertical
                for r in 0..16 {
                    dst[r * 16..r * 16 + 16].copy_from_slice(&self.top);
                }
            }
            1 => {
                // Horizontal
                for r in 0..16 {
                    dst[r * 16..r * 16 + 16].fill(self.left[r]);
                }
            }
            2 => {
                // DC
                let dc = match (self.top_avail, self.left_avail) {
                    (true, true) => {
                        let s: u32 = self.top.iter().map(|&v| u32::from(v)).sum::<u32>()
                            + self.left.iter().map(|&v| u32::from(v)).sum::<u32>();
                        ((s + 16) >> 5) as u8
                    }
                    (true, false) => {
                        let s: u32 = self.top.iter().map(|&v| u32::from(v)).sum();
                        ((s + 8) >> 4) as u8
                    }
                    (false, true) => {
                        let s: u32 = self.left.iter().map(|&v| u32::from(v)).sum();
                        ((s + 8) >> 4) as u8
                    }
                    (false, false) => 128,
                };
                dst.fill(dc);
            }
            _ => {
                // Plane (§8.3.3.4)
                let mut h = 0i32;
                let mut v = 0i32;
                for x in 0..8i32 {
                    let xu = x as usize;
                    let p_r = if xu == 7 {
                        self.top[15]
                    } else {
                        self.top[8 + xu]
                    };
                    let p_l = if xu == 7 {
                        self.topleft
                    } else {
                        self.top[6 - xu]
                    };
                    h += (x + 1) * (i32::from(p_r) - i32::from(p_l));

                    let q_b = self.left[8 + xu];
                    let q_t = if xu == 7 {
                        self.topleft
                    } else {
                        self.left[6 - xu]
                    };
                    v += (x + 1) * (i32::from(q_b) - i32::from(q_t));
                }
                let a = 16 * (i32::from(self.left[15]) + i32::from(self.top[15]));
                let b = (5 * h + 32) >> 6;
                let c = (5 * v + 32) >> 6;
                for y in 0..16i32 {
                    let base_val = a + c * (y - 7) + 16;
                    let row = &mut dst[y as usize * 16..y as usize * 16 + 16];
                    for x in 0..16i32 {
                        row[x as usize] = ((base_val + b * (x - 7)) >> 5).clamp(0, 255) as u8;
                    }
                }
            }
        }
    }
}

/// Neighbor samples around a 4x4 luma block for all 9 Intra_4x4 modes.
#[derive(Clone, Copy)]
pub(crate) struct Intra4Edge {
    pub top_avail: bool,
    pub left_avail: bool,
    /// `[p[0,-1], p[1,-1], ..., p[7,-1]]` (top-right filled with `p[3,-1]` when unavailable).
    pub top: [u8; 8],
    /// `[p[-1,0], p[-1,1], p[-1,2], p[-1,3]]`.
    pub left: [u8; 4],
    pub topleft: u8,
}

impl Intra4Edge {
    #[allow(clippy::too_many_arguments)]
    #[inline]
    pub(crate) fn gather(
        recon_y: &[u8],
        stride: usize,
        origin: usize,
        mb_x: usize,
        mb_y: usize,
        mb_w: usize,
        blk: usize,
    ) -> Self {
        let bx = BLK_X[blk];
        let by = BLK_Y[blk];
        let x = mb_x * 16 + bx * 4;
        let y = mb_y * 16 + by * 4;
        let base = origin + y * stride + x;
        let top_avail = y > 0;
        let left_avail = x > 0;
        let tr_avail = i4x4_top_right_avail(blk, mb_x, mb_y, mb_w);

        let mut top = [128u8; 8];
        if top_avail {
            top[..4].copy_from_slice(&recon_y[base - stride..base - stride + 4]);
            if tr_avail {
                top[4..8].copy_from_slice(&recon_y[base - stride + 4..base - stride + 8]);
            } else {
                let fill = top[3];
                top[4..8].fill(fill);
            }
        }
        let mut left = [128u8; 4];
        if left_avail {
            for r in 0..4 {
                left[r] = recon_y[base + r * stride - 1];
            }
        }
        let topleft = if top_avail && left_avail {
            recon_y[base - stride - 1]
        } else {
            128
        };
        Self {
            top_avail,
            left_avail,
            top,
            left,
            topleft,
        }
    }

    #[inline]
    pub(crate) fn allows(&self, mode: u8) -> bool {
        match mode {
            0 | 3 | 7 => self.top_avail,
            1 | 8 => self.left_avail,
            2 => true,
            4..=6 => self.top_avail && self.left_avail,
            _ => false,
        }
    }

    /// §8.3.1.2.1..9 — predict one 4x4 block into a 16-byte contiguous buffer.
    #[inline]
    pub(crate) fn predict(&self, mode: u8, dst: &mut [u8; 16]) {
        let p = |i: usize| i32::from(self.top[i]);
        let l = |i: usize| i32::from(self.left[i]);
        let tl = i32::from(self.topleft);
        let avg2 = |a: i32, b: i32| ((a + b + 1) >> 1) as u8;
        let avg3 = |a: i32, b: i32, c: i32| ((a + 2 * b + c + 2) >> 2) as u8;
        match mode {
            0 => {
                // Vertical
                for r in 0..4 {
                    dst[r * 4..r * 4 + 4].copy_from_slice(&self.top[..4]);
                }
            }
            1 => {
                // Horizontal
                for r in 0..4 {
                    dst[r * 4..r * 4 + 4].fill(self.left[r]);
                }
            }
            2 => {
                // DC
                let dc = match (self.top_avail, self.left_avail) {
                    (true, true) => {
                        let s = p(0) + p(1) + p(2) + p(3) + l(0) + l(1) + l(2) + l(3);
                        ((s + 4) >> 3) as u8
                    }
                    (true, false) => ((p(0) + p(1) + p(2) + p(3) + 2) >> 2) as u8,
                    (false, true) => ((l(0) + l(1) + l(2) + l(3) + 2) >> 2) as u8,
                    (false, false) => 128,
                };
                dst.fill(dc);
            }
            3 => {
                // Diagonal Down-Left
                let d0 = avg3(p(0), p(1), p(2));
                let d1 = avg3(p(1), p(2), p(3));
                let d2 = avg3(p(2), p(3), p(4));
                let d3 = avg3(p(3), p(4), p(5));
                let d4 = avg3(p(4), p(5), p(6));
                let d5 = avg3(p(5), p(6), p(7));
                let d6 = avg3(p(6), p(7), p(7));
                *dst = [
                    d0, d1, d2, d3, //
                    d1, d2, d3, d4, //
                    d2, d3, d4, d5, //
                    d3, d4, d5, d6,
                ];
            }
            4 => {
                // Diagonal Down-Right
                let d0 = avg3(l(3), l(2), l(1));
                let d1 = avg3(l(2), l(1), l(0));
                let d2 = avg3(l(1), l(0), tl);
                let d3 = avg3(l(0), tl, p(0));
                let d4 = avg3(tl, p(0), p(1));
                let d5 = avg3(p(0), p(1), p(2));
                let d6 = avg3(p(1), p(2), p(3));
                *dst = [
                    d3, d4, d5, d6, //
                    d2, d3, d4, d5, //
                    d1, d2, d3, d4, //
                    d0, d1, d2, d3,
                ];
            }
            5 => {
                // Vertical-Right
                let a0 = avg2(tl, p(0));
                let a1 = avg2(p(0), p(1));
                let a2 = avg2(p(1), p(2));
                let a3 = avg2(p(2), p(3));
                let b0 = avg3(l(0), tl, p(0));
                let b1 = avg3(tl, p(0), p(1));
                let b2 = avg3(p(0), p(1), p(2));
                let b3 = avg3(p(1), p(2), p(3));
                let c0 = avg3(tl, l(0), l(1));
                let c1 = avg3(l(0), l(1), l(2));
                *dst = [
                    a0, a1, a2, a3, //
                    b0, b1, b2, b3, //
                    c0, a0, a1, a2, //
                    c1, b0, b1, b2,
                ];
            }
            6 => {
                // Horizontal-Down
                let a0 = avg2(tl, l(0));
                let a1 = avg2(l(0), l(1));
                let a2 = avg2(l(1), l(2));
                let a3 = avg2(l(2), l(3));
                let b0 = avg3(l(0), tl, p(0));
                let b1 = avg3(tl, l(0), l(1));
                let b2 = avg3(l(0), l(1), l(2));
                let b3 = avg3(l(1), l(2), l(3));
                let c0 = avg3(tl, p(0), p(1));
                let c1 = avg3(p(0), p(1), p(2));
                *dst = [
                    a0, b0, c0, c1, //
                    a1, b1, a0, b0, //
                    a2, b2, a1, b1, //
                    a3, b3, a2, b2,
                ];
            }
            7 => {
                // Vertical-Left
                let a0 = avg2(p(0), p(1));
                let a1 = avg2(p(1), p(2));
                let a2 = avg2(p(2), p(3));
                let a3 = avg2(p(3), p(4));
                let a4 = avg2(p(4), p(5));
                let b0 = avg3(p(0), p(1), p(2));
                let b1 = avg3(p(1), p(2), p(3));
                let b2 = avg3(p(2), p(3), p(4));
                let b3 = avg3(p(3), p(4), p(5));
                let b4 = avg3(p(4), p(5), p(6));
                *dst = [
                    a0, a1, a2, a3, //
                    b0, b1, b2, b3, //
                    a1, a2, a3, a4, //
                    b1, b2, b3, b4,
                ];
            }
            _ => {
                // Horizontal-Up
                let e0 = avg2(l(0), l(1));
                let e1 = avg3(l(0), l(1), l(2));
                let e2 = avg2(l(1), l(2));
                let e3 = avg3(l(1), l(2), l(3));
                let e4 = avg2(l(2), l(3));
                let e5 = avg3(l(2), l(3), l(3));
                let l3 = self.left[3];
                *dst = [
                    e0, e1, e2, e3, //
                    e2, e3, e4, e5, //
                    e4, e5, l3, l3, //
                    l3, l3, l3, l3,
                ];
            }
        }
    }
}

/// Precomputed 8x8 chroma intra prediction neighbors.
#[derive(Clone, Copy)]
pub(crate) struct IntraChromaEdge {
    pub top_avail: bool,
    pub left_avail: bool,
    pub top: [u8; 8],
    pub left: [u8; 8],
    pub topleft: u8,
}

impl IntraChromaEdge {
    #[inline]
    pub(crate) fn gather(
        recon: &[u8],
        stride: usize,
        origin: usize,
        mb_x: usize,
        mb_y: usize,
    ) -> Self {
        let base = origin + mb_y * 8 * stride + mb_x * 8;
        let top_avail = mb_y > 0;
        let left_avail = mb_x > 0;
        let mut top = [128u8; 8];
        let mut left = [128u8; 8];
        let mut topleft = 128u8;
        if top_avail {
            top.copy_from_slice(&recon[base - stride..base - stride + 8]);
        }
        if left_avail {
            for r in 0..8 {
                left[r] = recon[base + r * stride - 1];
            }
        }
        if top_avail && left_avail {
            topleft = recon[base - stride - 1];
        }
        Self {
            top_avail,
            left_avail,
            top,
            left,
            topleft,
        }
    }

    #[inline]
    pub(crate) fn allows(&self, mode: u8) -> bool {
        match mode {
            0 => true,                              // DC
            1 => self.left_avail,                   // Horizontal
            2 => self.top_avail,                    // Vertical
            3 => self.top_avail && self.left_avail, // Plane
            _ => false,
        }
    }

    /// §8.3.4 8x8 chroma prediction (note H.264 chroma numbering: 0=DC, 1=H, 2=V, 3=Plane).
    #[inline]
    pub(crate) fn predict(&self, mode: u8, dst: &mut [u8; 64]) {
        match mode {
            0 => {
                // §8.3.4.1 exact 4x4 sub-block DC prediction.
                let sum_t =
                    |i: usize| -> u32 { self.top[i..i + 4].iter().map(|&v| u32::from(v)).sum() };
                let sum_l =
                    |i: usize| -> u32 { self.left[i..i + 4].iter().map(|&v| u32::from(v)).sum() };
                let (dc00, dc10, dc01, dc11) = match (self.top_avail, self.left_avail) {
                    (true, true) => (
                        ((sum_t(0) + sum_l(0) + 4) >> 3) as u8,
                        ((sum_t(4) + 2) >> 2) as u8,
                        ((sum_l(4) + 2) >> 2) as u8,
                        ((sum_t(4) + sum_l(4) + 4) >> 3) as u8,
                    ),
                    (true, false) => {
                        let d0 = ((sum_t(0) + 2) >> 2) as u8;
                        let d1 = ((sum_t(4) + 2) >> 2) as u8;
                        (d0, d1, d0, d1)
                    }
                    (false, true) => {
                        let d0 = ((sum_l(0) + 2) >> 2) as u8;
                        let d1 = ((sum_l(4) + 2) >> 2) as u8;
                        (d0, d0, d1, d1)
                    }
                    (false, false) => (128, 128, 128, 128),
                };
                for r in 0..4 {
                    dst[r * 8..r * 8 + 4].fill(dc00);
                    dst[r * 8 + 4..r * 8 + 8].fill(dc10);
                }
                for r in 4..8 {
                    dst[r * 8..r * 8 + 4].fill(dc01);
                    dst[r * 8 + 4..r * 8 + 8].fill(dc11);
                }
            }
            1 => {
                // Horizontal
                for r in 0..8 {
                    dst[r * 8..r * 8 + 8].fill(self.left[r]);
                }
            }
            2 => {
                // Vertical
                for r in 0..8 {
                    dst[r * 8..r * 8 + 8].copy_from_slice(&self.top);
                }
            }
            _ => {
                // Plane (§8.3.4.4)
                let mut h = 0i32;
                let mut v = 0i32;
                for x in 0..4i32 {
                    let xu = x as usize;
                    let pr = self.top[4 + xu];
                    let pl = if xu == 3 {
                        self.topleft
                    } else {
                        self.top[2 - xu]
                    };
                    h += (x + 1) * (i32::from(pr) - i32::from(pl));

                    let qb = self.left[4 + xu];
                    let qt = if xu == 3 {
                        self.topleft
                    } else {
                        self.left[2 - xu]
                    };
                    v += (x + 1) * (i32::from(qb) - i32::from(qt));
                }
                let a = 16 * (i32::from(self.left[7]) + i32::from(self.top[7]));
                let b = (34 * h + 32) >> 6;
                let c = (34 * v + 32) >> 6;
                for y in 0..8i32 {
                    let base_val = a + c * (y - 3) + 16;
                    let row = &mut dst[y as usize * 8..y as usize * 8 + 8];
                    for x in 0..8i32 {
                        row[x as usize] = ((base_val + b * (x - 3)) >> 5).clamp(0, 255) as u8;
                    }
                }
            }
        }
    }
}
