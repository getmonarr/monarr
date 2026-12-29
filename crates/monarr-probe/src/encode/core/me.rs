//! Pre-allocated half-pel reference planes, sub-pel motion compensation, and
//! fast Hexagon + Diamond + sub-pel motion estimation shared across codecs.

use super::bits::se_bits;
use super::metrics::{
    sad_16x16_avg_limit, sad_16x16_limit, sad_16x8_avg_limit, sad_16x8_limit, sad_8x16_avg_limit,
    sad_8x16_limit, sad_8x8, sad_8x8_avg, satd_16x16, satd_16x16_avg,
};
use super::plane::{extend_plane_borders, PaddedFrame, CHROMA_PAD, LUMA_PAD};

/// Result of 16x16 motion search (quarter-pel coordinates).
#[derive(Clone, Copy, Debug)]
pub(crate) struct MeResult {
    pub mv_x: i16,
    pub mv_y: i16,
    /// Prediction SAD of the chosen MV (distortion only, without MV rate).
    pub sad: u32,
}

/// Search tuning knobs.
#[derive(Clone, Copy, Debug)]
pub(crate) struct SearchConfig {
    /// Allowed integer MV range from MB origin (must stay inside `LUMA_PAD`).
    pub max_pel_x: i32,
    pub max_pel_y: i32,
    /// Motion vector rate weight in 1/16 SAD units per bit.
    pub lambda_mv16: u32,
    /// Speed preset: `0` = fast (6 hex iters, SAD subpel), `>=1` = thorough.
    pub speed: u8,
}

/// Pre-allocated padded reference picture with pre-filtered half-pel luma
/// planes (`G`, `b`, `h`, `j` per H.264 §8.4.2.2.1) and padded chroma planes.
/// Swapped between frames with zero heap allocation.
pub(crate) struct HalfPelRef {
    pub coded_w: usize,
    pub coded_h: usize,
    pub y_stride: usize,
    pub y_rows: usize,
    pub c_stride: usize,
    /// Integer luma `G` (padded by `LUMA_PAD` on all sides).
    pub g: Vec<u8>,
    /// Horizontal half-pel `b`.
    pub b: Vec<u8>,
    /// Vertical half-pel `h`.
    pub h: Vec<u8>,
    /// Diagonal half-pel `j`.
    pub j: Vec<u8>,
    /// Reusable 6-row sliding ring buffer for horizontal unrounded 6-tap values
    /// (fits entirely in L1 cache instead of streaming a full-frame `i16` plane).
    b1_ring: [Vec<i16>; 6],
    /// Padded chroma planes (`CHROMA_PAD` on all sides).
    pub u: Vec<u8>,
    pub v: Vec<u8>,
}

impl HalfPelRef {
    pub(crate) fn new(coded_w: usize, coded_h: usize) -> Self {
        let y_stride = coded_w + 2 * LUMA_PAD;
        let y_rows = coded_h + 2 * LUMA_PAD;
        let cw = coded_w / 2;
        let ch = coded_h / 2;
        let c_stride = cw + 2 * CHROMA_PAD;
        let c_rows = ch + 2 * CHROMA_PAD;
        let y_len = y_stride * y_rows;
        let c_len = c_stride * c_rows;
        Self {
            coded_w,
            coded_h,
            y_stride,
            y_rows,
            c_stride,
            g: vec![0u8; y_len],
            b: vec![0u8; y_len],
            h: vec![0u8; y_len],
            j: vec![0u8; y_len],
            b1_ring: std::array::from_fn(|_| vec![0i16; y_stride]),
            u: vec![0u8; c_len],
            v: vec![0u8; c_len],
        }
    }

    #[cfg(test)]
    #[inline]
    pub(crate) fn y_origin(&self) -> usize {
        LUMA_PAD * self.y_stride + LUMA_PAD
    }

    #[cfg(test)]
    #[inline]
    pub(crate) fn c_origin(&self) -> usize {
        CHROMA_PAD * self.c_stride + CHROMA_PAD
    }

    /// Swap the newly decoded+deblocked `recon` planes into this reference
    /// (zero allocation) and regenerate borders + half-pel planes in place.
    pub(crate) fn update_from_recon(&mut self, recon: &mut PaddedFrame) {
        std::mem::swap(&mut self.g, &mut recon.y);
        std::mem::swap(&mut self.u, &mut recon.u);
        std::mem::swap(&mut self.v, &mut recon.v);
        self.prepare_halfpel();
    }

    /// Extend outer borders of `g, u, v` and compute `b, h, j` in place.
    ///
    /// Matches §8.4.2.2.1 bit-for-bit across all interior and border positions.
    /// Note that we filter `[3..y_rows-3, 3..y_stride-3]` which comfortably
    /// covers every integer/half/quarter-pel MV within `±20` pixels outside
    /// `[0..coded_w, 0..coded_h]`.
    pub(crate) fn prepare_halfpel(&mut self) {
        let (w, h, s, rows) = (self.coded_w, self.coded_h, self.y_stride, self.y_rows);
        extend_plane_borders(&mut self.g, s, LUMA_PAD, w, h);
        extend_plane_borders(&mut self.u, self.c_stride, CHROMA_PAD, w / 2, h / 2);
        extend_plane_borders(&mut self.v, self.c_stride, CHROMA_PAD, w / 2, h / 2);

        // Fused L1-cache sliding 6-row FIR pass:
        // Pre-fill horizontal `b` and `b1_ring` for rows 0..5, then for each
        // output row `r in 2..rows-3`, compute horizontal row `r+3` into slot
        // `(r+3)%6` and immediately compute vertical `h[r]` and `j[r]` while
        // all 6 `b1_ring` rows are hot in L1 cache.
        for r in 0..5 {
            let off = r * s;
            horiz_fir_row(
                &self.g[off..off + s],
                &mut self.b[off..off + s],
                &mut self.b1_ring[r],
            );
        }

        for r in 2..(rows - 3) {
            let nr = r + 3;
            let noff = nr * s;
            horiz_fir_row(
                &self.g[noff..noff + s],
                &mut self.b[noff..noff + s],
                &mut self.b1_ring[nr % 6],
            );

            let g0 = &self.g[(r - 2) * s..][..s];
            let g1 = &self.g[(r - 1) * s..][..s];
            let g2 = &self.g[r * s..][..s];
            let g3 = &self.g[(r + 1) * s..][..s];
            let g4 = &self.g[(r + 2) * s..][..s];
            let g5 = &self.g[(r + 3) * s..][..s];
            vert_fir_h_row(g0, g1, g2, g3, g4, g5, &mut self.h[r * s..][..s]);

            let b0 = &self.b1_ring[(r - 2) % 6];
            let b1 = &self.b1_ring[(r - 1) % 6];
            let b2 = &self.b1_ring[r % 6];
            let b3 = &self.b1_ring[(r + 1) % 6];
            let b4 = &self.b1_ring[(r + 2) % 6];
            let b5 = &self.b1_ring[(r + 3) % 6];
            vert_fir_j_row(b0, b1, b2, b3, b4, b5, &mut self.j[r * s..][..s]);
        }
    }

    /// Resolve the one or two padded plane slices for quarter-pel position
    /// `(qx, qy)` measured from coded picture origin `(0, 0)`.
    #[inline(always)]
    fn luma_terms(&self, qx: i32, qy: i32) -> (&[u8], Option<&[u8]>) {
        let s = self.y_stride;
        let x = ((qx >> 2) + LUMA_PAD as i32) as usize;
        let y = ((qy >> 2) + LUMA_PAD as i32) as usize;
        let base = y * s + x;
        match (qx & 3, qy & 3) {
            (0, 0) => (&self.g[base..], None),
            (1, 0) => (&self.g[base..], Some(&self.b[base..])),
            (2, 0) => (&self.b[base..], None),
            (3, 0) => (&self.g[base + 1..], Some(&self.b[base..])),
            (0, 1) => (&self.g[base..], Some(&self.h[base..])),
            (0, 2) => (&self.h[base..], None),
            (0, 3) => (&self.g[base + s..], Some(&self.h[base..])),
            (1, 1) => (&self.b[base..], Some(&self.h[base..])),
            (2, 1) => (&self.b[base..], Some(&self.j[base..])),
            (3, 1) => (&self.b[base..], Some(&self.h[base + 1..])),
            (1, 2) => (&self.h[base..], Some(&self.j[base..])),
            (2, 2) => (&self.j[base..], None),
            (3, 2) => (&self.j[base..], Some(&self.h[base + 1..])),
            (1, 3) => (&self.h[base..], Some(&self.b[base + s..])),
            (2, 3) => (&self.j[base..], Some(&self.b[base + s..])),
            _ => (&self.h[base + 1..], Some(&self.b[base + s..])),
        }
    }

    /// Compute 16x16 luma SAD at quarter-pel position `(qx, qy)` with early exit.
    #[inline]
    pub(crate) fn sad_luma_16x16(
        &self,
        src: &[u8],
        src_stride: usize,
        qx: i32,
        qy: i32,
        limit: u32,
    ) -> u32 {
        let (p0, p1) = self.luma_terms(qx, qy);
        match p1 {
            None => sad_16x16_limit(src, src_stride, p0, self.y_stride, limit),
            Some(p1) => sad_16x16_avg_limit(src, src_stride, p0, p1, self.y_stride, limit),
        }
    }

    /// Compute 16x8 luma SAD at quarter-pel position `(qx, qy)` with early exit.
    #[inline]
    pub(crate) fn sad_luma_16x8(
        &self,
        src: &[u8],
        src_stride: usize,
        qx: i32,
        qy: i32,
        limit: u32,
    ) -> u32 {
        let (p0, p1) = self.luma_terms(qx, qy);
        match p1 {
            None => sad_16x8_limit(src, src_stride, p0, self.y_stride, limit),
            Some(p1) => sad_16x8_avg_limit(src, src_stride, p0, p1, self.y_stride, limit),
        }
    }

    /// Compute 8x16 luma SAD at quarter-pel position `(qx, qy)` with early exit.
    #[inline]
    pub(crate) fn sad_luma_8x16(
        &self,
        src: &[u8],
        src_stride: usize,
        qx: i32,
        qy: i32,
        limit: u32,
    ) -> u32 {
        let (p0, p1) = self.luma_terms(qx, qy);
        match p1 {
            None => sad_8x16_limit(src, src_stride, p0, self.y_stride, limit),
            Some(p1) => sad_8x16_avg_limit(src, src_stride, p0, p1, self.y_stride, limit),
        }
    }

    /// Compute 8x8 luma SAD at quarter-pel position `(qx, qy)`.
    #[inline]
    pub(crate) fn sad_luma_8x8(&self, src: &[u8], src_stride: usize, qx: i32, qy: i32) -> u32 {
        let (p0, p1) = self.luma_terms(qx, qy);
        match p1 {
            None => sad_8x8(src, src_stride, p0, self.y_stride),
            Some(p1) => sad_8x8_avg(src, src_stride, p0, p1, self.y_stride),
        }
    }

    /// Compute 16x16 luma SATD at quarter-pel position `(qx, qy)`.
    #[inline]
    pub(crate) fn satd_luma_16x16(&self, src: &[u8], src_stride: usize, qx: i32, qy: i32) -> u32 {
        let (p0, p1) = self.luma_terms(qx, qy);
        match p1 {
            None => satd_16x16(src, src_stride, p0, self.y_stride),
            Some(p1) => satd_16x16_avg(src, src_stride, p0, p1, self.y_stride),
        }
    }

    /// Write the 16x16 luma prediction at quarter-pel `(qx, qy)` into `dst`.
    #[inline]
    pub(crate) fn predict_luma_16x16(&self, qx: i32, qy: i32, dst: &mut [u8; 256]) {
        let s = self.y_stride;
        let (p0, p1) = self.luma_terms(qx, qy);
        match p1 {
            None => {
                for r in 0..16 {
                    dst[r * 16..r * 16 + 16].copy_from_slice(&p0[r * s..r * s + 16]);
                }
            }
            Some(p1) => {
                for r in 0..16 {
                    let r0: &[u8; 16] = p0[r * s..].first_chunk().expect("p0 row 16");
                    let r1: &[u8; 16] = p1[r * s..].first_chunk().expect("p1 row 16");
                    let o: &mut [u8; 16] = dst[r * 16..].first_chunk_mut().expect("dst row 16");
                    for c in 0..16 {
                        o[c] = ((u16::from(r0[c]) + u16::from(r1[c]) + 1) >> 1) as u8;
                    }
                }
            }
        }
    }

    /// Write a 16x8 luma prediction into `dst` (stride 16).
    #[inline]
    pub(crate) fn predict_luma_16x8(&self, qx: i32, qy: i32, dst: &mut [u8]) {
        let s = self.y_stride;
        let (p0, p1) = self.luma_terms(qx, qy);
        match p1 {
            None => {
                for r in 0..8 {
                    dst[r * 16..r * 16 + 16].copy_from_slice(&p0[r * s..r * s + 16]);
                }
            }
            Some(p1) => {
                for r in 0..8 {
                    let r0: &[u8; 16] = p0[r * s..].first_chunk().expect("p0 row 16");
                    let r1: &[u8; 16] = p1[r * s..].first_chunk().expect("p1 row 16");
                    let o: &mut [u8; 16] = dst[r * 16..].first_chunk_mut().expect("dst row 16");
                    for c in 0..16 {
                        o[c] = ((u16::from(r0[c]) + u16::from(r1[c]) + 1) >> 1) as u8;
                    }
                }
            }
        }
    }

    /// Write an 8x16 luma prediction into `dst` (stride `dst_stride`).
    #[inline]
    pub(crate) fn predict_luma_8x16(&self, qx: i32, qy: i32, dst: &mut [u8], dst_stride: usize) {
        let s = self.y_stride;
        let (p0, p1) = self.luma_terms(qx, qy);
        match p1 {
            None => {
                for r in 0..16 {
                    dst[r * dst_stride..r * dst_stride + 8].copy_from_slice(&p0[r * s..r * s + 8]);
                }
            }
            Some(p1) => {
                for r in 0..16 {
                    let r0: &[u8; 8] = p0[r * s..].first_chunk().expect("p0 row 8");
                    let r1: &[u8; 8] = p1[r * s..].first_chunk().expect("p1 row 8");
                    let o: &mut [u8; 8] =
                        dst[r * dst_stride..].first_chunk_mut().expect("dst row 8");
                    for c in 0..8 {
                        o[c] = ((u16::from(r0[c]) + u16::from(r1[c]) + 1) >> 1) as u8;
                    }
                }
            }
        }
    }

    /// Write an 8x8 luma prediction into `dst` (stride `dst_stride`).
    #[inline]
    pub(crate) fn predict_luma_8x8(&self, qx: i32, qy: i32, dst: &mut [u8], dst_stride: usize) {
        let s = self.y_stride;
        let (p0, p1) = self.luma_terms(qx, qy);
        match p1 {
            None => {
                for r in 0..8 {
                    dst[r * dst_stride..r * dst_stride + 8].copy_from_slice(&p0[r * s..r * s + 8]);
                }
            }
            Some(p1) => {
                for r in 0..8 {
                    let r0: &[u8; 8] = p0[r * s..].first_chunk().expect("p0 row 8");
                    let r1: &[u8; 8] = p1[r * s..].first_chunk().expect("p1 row 8");
                    let o: &mut [u8; 8] =
                        dst[r * dst_stride..].first_chunk_mut().expect("dst row 8");
                    for c in 0..8 {
                        o[c] = ((u16::from(r0[c]) + u16::from(r1[c]) + 1) >> 1) as u8;
                    }
                }
            }
        }
    }

    /// Write a `w x h` (`8x4`, `4x8`, or `4x4`) chroma bilinear prediction into `dst` (stride 8).
    #[allow(clippy::too_many_arguments)]
    #[inline]
    pub(crate) fn predict_chroma_rect(
        &self,
        is_cr: bool,
        cx: usize,
        cy: usize,
        w: usize,
        h: usize,
        mv_x: i16,
        mv_y: i16,
        dst: &mut [u8],
    ) {
        let plane = if is_cr { &self.v } else { &self.u };
        let s = self.c_stride;
        let mx = i32::from(mv_x);
        let my = i32::from(mv_y);
        let x_int = cx as i32 + CHROMA_PAD as i32 + (mx >> 3);
        let y_int = cy as i32 + CHROMA_PAD as i32 + (my >> 3);
        let xf = mx & 7;
        let yf = my & 7;
        let base = y_int as usize * s + x_int as usize;
        let src_win = &plane[base..base + h * s + w + 1];
        if xf == 0 && yf == 0 {
            for r in 0..h {
                dst[r * 8..r * 8 + w].copy_from_slice(&src_win[r * s..r * s + w]);
            }
            return;
        }
        let w00 = ((8 - xf) * (8 - yf)) as u16;
        let w01 = (xf * (8 - yf)) as u16;
        let w10 = ((8 - xf) * yf) as u16;
        let w11 = (xf * yf) as u16;
        for r in 0..h {
            let ra = r * s;
            let rb = ra + s;
            let o = &mut dst[r * 8..r * 8 + w];
            for c in 0..w {
                let v = w00 * u16::from(src_win[ra + c])
                    + w01 * u16::from(src_win[ra + c + 1])
                    + w10 * u16::from(src_win[rb + c])
                    + w11 * u16::from(src_win[rb + c + 1])
                    + 32;
                o[c] = (v >> 6) as u8;
            }
        }
    }

    /// Write 8x8 chroma prediction (4:2:0 bilinear, §8.4.2.2.2) from padded
    /// chroma plane `plane` at chroma position `(cx, cy)` for luma quarter-pel
    /// motion vector `(mv_x, mv_y)`.
    #[inline]
    pub(crate) fn predict_chroma_8x8(
        &self,
        is_cr: bool,
        cx: usize,
        cy: usize,
        mv_x: i16,
        mv_y: i16,
        dst: &mut [u8; 64],
    ) {
        let plane = if is_cr { &self.v } else { &self.u };
        let s = self.c_stride;
        let mx = i32::from(mv_x);
        let my = i32::from(mv_y);
        let x_int = cx as i32 + CHROMA_PAD as i32 + (mx >> 3);
        let y_int = cy as i32 + CHROMA_PAD as i32 + (my >> 3);
        let xf = mx & 7;
        let yf = my & 7;
        let base = y_int as usize * s + x_int as usize;
        let src_win = &plane[base..base + 8 * s + 9];
        if xf == 0 && yf == 0 {
            for r in 0..8 {
                dst[r * 8..r * 8 + 8].copy_from_slice(&src_win[r * s..r * s + 8]);
            }
            return;
        }
        let w00 = ((8 - xf) * (8 - yf)) as u16;
        let w01 = (xf * (8 - yf)) as u16;
        let w10 = ((8 - xf) * yf) as u16;
        let w11 = (xf * yf) as u16;
        for r in 0..8 {
            let ra = r * s;
            let rb = ra + s;
            let a0: &[u8; 8] = src_win[ra..ra + 8].try_into().unwrap();
            let a1: &[u8; 8] = src_win[ra + 1..ra + 9].try_into().unwrap();
            let b0: &[u8; 8] = src_win[rb..rb + 8].try_into().unwrap();
            let b1: &[u8; 8] = src_win[rb + 1..rb + 9].try_into().unwrap();
            let o: &mut [u8; 8] = (&mut dst[r * 8..r * 8 + 8]).try_into().unwrap();
            for c in 0..8 {
                let v = w00 * u16::from(a0[c])
                    + w01 * u16::from(a1[c])
                    + w10 * u16::from(b0[c])
                    + w11 * u16::from(b1[c])
                    + 32;
                o[c] = (v >> 6) as u8;
            }
        }
    }
}

/// Horizontal 6-tap FIR on one padded row: writes `b` (rounded) and `b1` (unrounded `i16`).
#[inline]
fn horiz_fir_row(gr: &[u8], br: &mut [u8], b1r: &mut [i16]) {
    let s = gr.len();
    let n = s - 5;
    let (c0s, _) = gr[..n].as_chunks::<16>();
    let (c1s, _) = gr[1..1 + n].as_chunks::<16>();
    let (c2s, _) = gr[2..2 + n].as_chunks::<16>();
    let (c3s, _) = gr[3..3 + n].as_chunks::<16>();
    let (c4s, _) = gr[4..4 + n].as_chunks::<16>();
    let (c5s, _) = gr[5..5 + n].as_chunks::<16>();
    let (obs, _) = br[2..2 + n].as_chunks_mut::<16>();
    let (ob1s, _) = b1r[2..2 + n].as_chunks_mut::<16>();

    for (((((((c0, c1), c2), c3), c4), c5), ob), ob1) in c0s
        .iter()
        .zip(c1s)
        .zip(c2s)
        .zip(c3s)
        .zip(c4s)
        .zip(c5s)
        .zip(obs)
        .zip(ob1s)
    {
        for k in 0..16 {
            let v = 20 * (i16::from(c2[k]) + i16::from(c3[k]))
                - 5 * (i16::from(c1[k]) + i16::from(c4[k]))
                + (i16::from(c0[k]) + i16::from(c5[k]));
            ob1[k] = v;
            ob[k] = ((v + 16) >> 5).clamp(0, 255) as u8;
        }
    }

    let mut x = 2 + c0s.len() * 16;
    while x < 2 + n {
        let v = 20 * (i16::from(gr[x]) + i16::from(gr[x + 1]))
            - 5 * (i16::from(gr[x - 1]) + i16::from(gr[x + 2]))
            + (i16::from(gr[x - 2]) + i16::from(gr[x + 3]));
        b1r[x] = v;
        br[x] = ((v + 16) >> 5).clamp(0, 255) as u8;
        x += 1;
    }

    let lv = br[2];
    let lb1 = b1r[2];
    br[0] = lv;
    br[1] = lv;
    b1r[0] = lb1;
    b1r[1] = lb1;
    let rv = br[s - 4];
    let rb1 = b1r[s - 4];
    br[s - 3..s].fill(rv);
    b1r[s - 3..s].fill(rb1);
}

/// Vertical 6-tap FIR on 6 `u8` rows producing half-pel `h`.
#[inline]
fn vert_fir_h_row(g0: &[u8], g1: &[u8], g2: &[u8], g3: &[u8], g4: &[u8], g5: &[u8], hr: &mut [u8]) {
    let (v0s, r0) = g0.as_chunks::<16>();
    let (v1s, r1) = g1.as_chunks::<16>();
    let (v2s, r2) = g2.as_chunks::<16>();
    let (v3s, r3) = g3.as_chunks::<16>();
    let (v4s, r4) = g4.as_chunks::<16>();
    let (v5s, r5) = g5.as_chunks::<16>();
    let (ohs, rh) = hr.as_chunks_mut::<16>();

    for ((((((c0, c1), c2), c3), c4), c5), oh) in v0s
        .iter()
        .zip(v1s)
        .zip(v2s)
        .zip(v3s)
        .zip(v4s)
        .zip(v5s)
        .zip(ohs)
    {
        for k in 0..16 {
            let v = 20 * (i16::from(c2[k]) + i16::from(c3[k]))
                - 5 * (i16::from(c1[k]) + i16::from(c4[k]))
                + (i16::from(c0[k]) + i16::from(c5[k]));
            oh[k] = ((v + 16) >> 5).clamp(0, 255) as u8;
        }
    }
    for ((((((x0, x1), x2), x3), x4), x5), oh) in
        r0.iter().zip(r1).zip(r2).zip(r3).zip(r4).zip(r5).zip(rh)
    {
        let v = 20 * (i16::from(*x2) + i16::from(*x3)) - 5 * (i16::from(*x1) + i16::from(*x4))
            + (i16::from(*x0) + i16::from(*x5));
        *oh = ((v + 16) >> 5).clamp(0, 255) as u8;
    }
}

/// Vertical 6-tap FIR on 6 unrounded `i16` rows producing diagonal half-pel `j`.
#[inline]
fn vert_fir_j_row(
    b0: &[i16],
    b1: &[i16],
    b2: &[i16],
    b3: &[i16],
    b4: &[i16],
    b5: &[i16],
    jr: &mut [u8],
) {
    let (v0s, r0) = b0.as_chunks::<16>();
    let (v1s, r1) = b1.as_chunks::<16>();
    let (v2s, r2) = b2.as_chunks::<16>();
    let (v3s, r3) = b3.as_chunks::<16>();
    let (v4s, r4) = b4.as_chunks::<16>();
    let (v5s, r5) = b5.as_chunks::<16>();
    let (ojs, rj) = jr.as_chunks_mut::<16>();

    for ((((((c0, c1), c2), c3), c4), c5), oj) in v0s
        .iter()
        .zip(v1s)
        .zip(v2s)
        .zip(v3s)
        .zip(v4s)
        .zip(v5s)
        .zip(ojs)
    {
        for k in 0..16 {
            let v = 20 * (i32::from(c2[k]) + i32::from(c3[k]))
                - 5 * (i32::from(c1[k]) + i32::from(c4[k]))
                + (i32::from(c0[k]) + i32::from(c5[k]));
            oj[k] = ((v + 512) >> 10).clamp(0, 255) as u8;
        }
    }
    for ((((((x0, x1), x2), x3), x4), x5), oj) in
        r0.iter().zip(r1).zip(r2).zip(r3).zip(r4).zip(r5).zip(rj)
    {
        let v = 20 * (i32::from(*x2) + i32::from(*x3)) - 5 * (i32::from(*x1) + i32::from(*x4))
            + (i32::from(*x0) + i32::from(*x5));
        *oj = ((v + 512) >> 10).clamp(0, 255) as u8;
    }
}

/// Fast Hexagon + Diamond + Half-pel + Quarter-pel 16x16 motion search.
///
/// All candidate MVs are bounded so the 16x16 block stays strictly inside
/// the padded reference planes.
#[allow(clippy::too_many_arguments)]
pub(crate) fn search_16x16(
    src: &[u8],
    src_stride: usize,
    refp: &HalfPelRef,
    mb_x_px: usize,
    mb_y_px: usize,
    mvp: (i16, i16),
    cands: &[(i16, i16)],
    cfg: &SearchConfig,
) -> MeResult {
    // Integer MV limits in whole pixels so padded coordinates never overflow.
    let margin = (LUMA_PAD as i32) - 4;
    let lo_x = (-margin - mb_x_px as i32).max(-cfg.max_pel_x);
    let hi_x = (refp.coded_w as i32 + margin - 16 - mb_x_px as i32).min(cfg.max_pel_x);
    let lo_y = (-margin - mb_y_px as i32).max(-cfg.max_pel_y);
    let hi_y = (refp.coded_h as i32 + margin - 16 - mb_y_px as i32).min(cfg.max_pel_y);

    let qx0 = (mb_x_px as i32) * 4;
    let qy0 = (mb_y_px as i32) * 4;
    let lam = cfg.lambda_mv16;

    let mv_rate = |mvx: i32, mvy: i32| -> u32 {
        (lam * (se_bits(mvx - i32::from(mvp.0)) + se_bits(mvy - i32::from(mvp.1)))) >> 4
    };

    let in_bounds_pel =
        |dx: i32, dy: i32| -> bool { dx >= lo_x && dx <= hi_x && dy >= lo_y && dy <= hi_y };

    let in_bounds_qpel = |mx: i32, my: i32| -> bool {
        mx >= lo_x * 4 && mx <= hi_x * 4 && my >= lo_y * 4 && my <= hi_y * 4
    };

    // Integer search seed evaluation.
    struct State {
        x: i32,
        y: i32,
        sad: u32,
        cost: u32,
    }
    let init_dx = ((i32::from(mvp.0) + 2) >> 2).clamp(lo_x, hi_x);
    let init_dy = ((i32::from(mvp.1) + 2) >> 2).clamp(lo_y, hi_y);
    let init_sad = refp.sad_luma_16x16(
        src,
        src_stride,
        qx0 + init_dx * 4,
        qy0 + init_dy * 4,
        u32::MAX,
    );
    let mut best = State {
        x: init_dx,
        y: init_dy,
        sad: init_sad,
        cost: init_sad + mv_rate(init_dx * 4, init_dy * 4),
    };

    let try_pel = |st: &mut State, dx: i32, dy: i32| -> bool {
        if !in_bounds_pel(dx, dy) || (dx == st.x && dy == st.y) {
            return false;
        }
        let r = mv_rate(dx * 4, dy * 4);
        if r >= st.cost {
            return false;
        }
        let sad = refp.sad_luma_16x16(src, src_stride, qx0 + dx * 4, qy0 + dy * 4, st.cost - r);
        let c = sad + r;
        if c < st.cost {
            st.cost = c;
            st.sad = sad;
            st.x = dx;
            st.y = dy;
            true
        } else {
            false
        }
    };

    // Try (0, 0) and deduplicated neighbor/temporal start vectors.
    try_pel(&mut best, 0, 0);
    for &(cx, cy) in cands {
        let dx = ((i32::from(cx) + 2) >> 2).clamp(lo_x, hi_x);
        let dy = ((i32::from(cy) + 2) >> 2).clamp(lo_y, hi_y);
        try_pel(&mut best, dx, dy);
    }

    // Hexagon search (radius 2) when residual isn't already very small.
    if best.sad > 256 {
        const HEX: [(i32, i32); 6] = [(-2, 0), (-1, -2), (1, -2), (2, 0), (1, 2), (-1, 2)];
        let max_iters = if cfg.speed == 0 { 10 } else { 14 };
        for _ in 0..max_iters {
            let (cx, cy) = (best.x, best.y);
            let mut improved = false;
            for &(ox, oy) in &HEX {
                improved |= try_pel(&mut best, cx + ox, cy + oy);
            }
            if !improved {
                break;
            }
        }
    }

    // Small diamond polish (radius 1).
    let (cx, cy) = (best.x, best.y);
    const DIA: [(i32, i32); 4] = [(-1, 0), (1, 0), (0, -1), (0, 1)];
    for &(ox, oy) in &DIA {
        try_pel(&mut best, cx + ox, cy + oy);
    }

    // Quarter-pel coordinates start from integer winner.
    best.x *= 4;
    best.y *= 4;

    // Skip sub-pel refinement if match is already near-lossless.
    if best.sad > 16 {
        let try_qpel = |st: &mut State, mx: i32, my: i32, use_satd: bool| -> bool {
            if !in_bounds_qpel(mx, my) || (mx == st.x && my == st.y) {
                return false;
            }
            let r = mv_rate(mx, my);
            if r >= st.cost {
                return false;
            }
            let dist = if use_satd {
                refp.satd_luma_16x16(src, src_stride, qx0 + mx, qy0 + my)
            } else {
                refp.sad_luma_16x16(src, src_stride, qx0 + mx, qy0 + my, st.cost - r)
            };
            let c = dist + r;
            if c < st.cost {
                st.cost = c;
                st.sad = dist;
                st.x = mx;
                st.y = my;
                true
            } else {
                false
            }
        };

        // Half-pel diamond (step 2).
        let (hx, hy) = (best.x, best.y);
        let mut h_improved = false;
        for &(ox, oy) in &[(-2, 0), (2, 0), (0, -2), (0, 2)] {
            h_improved |= try_qpel(&mut best, hx + ox, hy + oy, false);
        }
        if cfg.speed >= 1 || h_improved {
            for &(ox, oy) in &[(-2, -2), (2, -2), (-2, 2), (2, 2)] {
                try_qpel(&mut best, hx + ox, hy + oy, false);
            }
        }

        // Quarter-pel diamond (step 1). Use fast 4x4 Hadamard SATD on non-trivial
        // residuals so sub-pel motion directly minimizes DCT transform energy.
        let use_satd = cfg.speed >= 1 || best.sad > 220;
        if use_satd {
            best.sad = refp.satd_luma_16x16(src, src_stride, qx0 + best.x, qy0 + best.y);
            best.cost = best.sad + mv_rate(best.x, best.y);
        }
        let (fx, fy) = (best.x, best.y);
        for &(ox, oy) in &[(-1, 0), (1, 0), (0, -1), (0, 1)] {
            try_qpel(&mut best, fx + ox, fy + oy, use_satd);
        }

        // If we switched metric to SATD, recompute true SAD for downstream thresholds.
        if use_satd {
            best.sad = refp.sad_luma_16x16(src, src_stride, qx0 + best.x, qy0 + best.y, u32::MAX);
        }
    }

    MeResult {
        mv_x: best.x as i16,
        mv_y: best.y as i16,
        sad: best.sad,
    }
}

/// Fast local diamond + half-pel + quarter-pel refinement for a `16x8` or `8x16`
/// sub-partition, seeded from the 16x16 winner, directional `mvp`, and `(0, 0)`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn search_part<const W: usize, const H: usize>(
    src: &[u8],
    src_stride: usize,
    refp: &HalfPelRef,
    x_px: usize,
    y_px: usize,
    mvp: (i16, i16),
    cands: &[(i16, i16)],
    cfg: &SearchConfig,
) -> MeResult {
    let margin = (LUMA_PAD as i32) - 4;
    let lo_x = (-margin - x_px as i32).max(-cfg.max_pel_x);
    let hi_x = (refp.coded_w as i32 + margin - W as i32 - x_px as i32).min(cfg.max_pel_x);
    let lo_y = (-margin - y_px as i32).max(-cfg.max_pel_y);
    let hi_y = (refp.coded_h as i32 + margin - H as i32 - y_px as i32).min(cfg.max_pel_y);

    let qx0 = (x_px as i32) * 4;
    let qy0 = (y_px as i32) * 4;
    let lam = cfg.lambda_mv16;

    let mv_rate = |mvx: i32, mvy: i32| -> u32 {
        (lam * (se_bits(mvx - i32::from(mvp.0)) + se_bits(mvy - i32::from(mvp.1)))) >> 4
    };
    let part_sad = |qx: i32, qy: i32, lim: u32| -> u32 {
        if W == 16 {
            refp.sad_luma_16x8(src, src_stride, qx, qy, lim)
        } else if H == 16 {
            refp.sad_luma_8x16(src, src_stride, qx, qy, lim)
        } else {
            refp.sad_luma_8x8(src, src_stride, qx, qy)
        }
    };

    struct State {
        x: i32,
        y: i32,
        sad: u32,
        cost: u32,
    }

    let init_dx = ((i32::from(mvp.0) + 2) >> 2).clamp(lo_x, hi_x);
    let init_dy = ((i32::from(mvp.1) + 2) >> 2).clamp(lo_y, hi_y);
    let init_sad = part_sad(qx0 + init_dx * 4, qy0 + init_dy * 4, u32::MAX);
    let mut best = State {
        x: init_dx,
        y: init_dy,
        sad: init_sad,
        cost: init_sad + mv_rate(init_dx * 4, init_dy * 4),
    };

    let try_pel = |st: &mut State, dx: i32, dy: i32| -> bool {
        if dx < lo_x || dx > hi_x || dy < lo_y || dy > hi_y || (dx == st.x && dy == st.y) {
            return false;
        }
        let r = mv_rate(dx * 4, dy * 4);
        if r >= st.cost {
            return false;
        }
        let sad = part_sad(qx0 + dx * 4, qy0 + dy * 4, st.cost - r);
        let c = sad + r;
        if c < st.cost {
            st.cost = c;
            st.sad = sad;
            st.x = dx;
            st.y = dy;
            true
        } else {
            false
        }
    };

    try_pel(&mut best, 0, 0);
    for &(cx, cy) in cands {
        let dx = ((i32::from(cx) + 2) >> 2).clamp(lo_x, hi_x);
        let dy = ((i32::from(cy) + 2) >> 2).clamp(lo_y, hi_y);
        try_pel(&mut best, dx, dy);
    }

    // Compact integer diamond polish (up to 2 iterations for speed == 0, 4 otherwise).
    const DIA: [(i32, i32); 4] = [(-1, 0), (1, 0), (0, -1), (0, 1)];
    let max_dia = if cfg.speed == 0 { 2 } else { 4 };
    for _ in 0..max_dia {
        let (cx, cy) = (best.x, best.y);
        let mut improved = false;
        for &(ox, oy) in &DIA {
            improved |= try_pel(&mut best, cx + ox, cy + oy);
        }
        if !improved {
            break;
        }
    }

    best.x *= 4;
    best.y *= 4;

    if best.sad > 16 {
        let try_qpel = |st: &mut State, mx: i32, my: i32| -> bool {
            if mx < lo_x * 4
                || mx > hi_x * 4
                || my < lo_y * 4
                || my > hi_y * 4
                || (mx == st.x && my == st.y)
            {
                return false;
            }
            let r = mv_rate(mx, my);
            if r >= st.cost {
                return false;
            }
            let sad = part_sad(qx0 + mx, qy0 + my, st.cost - r);
            let c = sad + r;
            if c < st.cost {
                st.cost = c;
                st.sad = sad;
                st.x = mx;
                st.y = my;
                true
            } else {
                false
            }
        };

        // Also test exact fractional candidates (e.g., mv16 / mvp) before diamond.
        for &(cx, cy) in cands {
            try_qpel(&mut best, i32::from(cx), i32::from(cy));
        }
        try_qpel(&mut best, i32::from(mvp.0), i32::from(mvp.1));

        let (hx, hy) = (best.x, best.y);
        for &(ox, oy) in &[(-2, 0), (2, 0), (0, -2), (0, 2)] {
            try_qpel(&mut best, hx + ox, hy + oy);
        }
        if cfg.speed >= 1 || best.sad > 64 {
            let (fx, fy) = (best.x, best.y);
            for &(ox, oy) in &[(-1, 0), (1, 0), (0, -1), (0, 1)] {
                try_qpel(&mut best, fx + ox, fy + oy);
            }
        }
    }

    MeResult {
        mv_x: best.x as i16,
        mv_y: best.y as i16,
        sad: best.sad,
    }
}
