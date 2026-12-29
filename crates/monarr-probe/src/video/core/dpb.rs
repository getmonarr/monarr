//! Reusable border-padded 4:2:0 reference picture pool.
//!
//! Allocating a 32-pixel luma border (16-pixel chroma border) around every
//! decoded picture eliminates per-pixel boundary clamping in motion
//! compensation and lets steady-state decoding recycle frame buffers with zero
//! per-frame heap allocations.

use crate::video::Picture;

/// Luma border padding on each side (must be >= 20 for 16-wide 6-tap FIR).
pub(crate) const PAD_Y: usize = 32;
/// Chroma border padding on each side (must be >= 10 for 8-wide bilinear MC).
pub(crate) const PAD_UV: usize = 16;

/// A border-padded 8-bit 4:2:0 decoded picture buffer.
pub(crate) struct PaddedFrame {
    pub coded_w: usize,
    pub coded_h: usize,
    pub y_stride: usize,
    pub uv_stride: usize,
    pub y_origin: usize,
    pub uv_origin: usize,
    pub y: Vec<u8>,
    pub u: Vec<u8>,
    pub v: Vec<u8>,
}

impl PaddedFrame {
    pub(crate) fn new(coded_w: usize, coded_h: usize) -> Self {
        let y_stride = coded_w + 2 * PAD_Y;
        let y_rows = coded_h + 2 * PAD_Y;
        let uv_w = coded_w / 2;
        let uv_h = coded_h / 2;
        let uv_stride = uv_w + 2 * PAD_UV;
        let uv_rows = uv_h + 2 * PAD_UV;
        Self {
            coded_w,
            coded_h,
            y_stride,
            uv_stride,
            y_origin: PAD_Y * y_stride + PAD_Y,
            uv_origin: PAD_UV * uv_stride + PAD_UV,
            y: vec![0u8; y_stride * y_rows],
            u: vec![128u8; uv_stride * uv_rows],
            v: vec![128u8; uv_stride * uv_rows],
        }
    }

    #[inline]
    pub(crate) fn matches_coded_size(&self, coded_w: usize, coded_h: usize) -> bool {
        self.coded_w == coded_w && self.coded_h == coded_h
    }

    /// Replicate edge samples into the left/right/top/bottom padding borders
    /// so out-of-frame motion vectors read exact H.264/HEVC clamped samples
    /// without any per-pixel clamping.
    pub(crate) fn pad_borders(&mut self) {
        pad_plane(
            &mut self.y,
            self.coded_w,
            self.coded_h,
            self.y_stride,
            PAD_Y,
        );
        pad_plane(
            &mut self.u,
            self.coded_w / 2,
            self.coded_h / 2,
            self.uv_stride,
            PAD_UV,
        );
        pad_plane(
            &mut self.v,
            self.coded_w / 2,
            self.coded_h / 2,
            self.uv_stride,
            PAD_UV,
        );
    }

    /// Copy the visible (cropped) display window into a tightly packed `Picture`.
    pub(crate) fn to_picture(
        &self,
        crop_x: usize,
        crop_y: usize,
        disp_w: usize,
        disp_h: usize,
    ) -> Picture {
        let uv_w = disp_w / 2;
        let uv_h = disp_h / 2;
        let y = extract_plane(
            &self.y,
            self.y_origin + crop_y * self.y_stride + crop_x,
            self.y_stride,
            disp_w,
            disp_h,
        );
        let u = extract_plane(
            &self.u,
            self.uv_origin + (crop_y / 2) * self.uv_stride + (crop_x / 2),
            self.uv_stride,
            uv_w,
            uv_h,
        );
        let v = extract_plane(
            &self.v,
            self.uv_origin + (crop_y / 2) * self.uv_stride + (crop_x / 2),
            self.uv_stride,
            uv_w,
            uv_h,
        );
        Picture {
            width: disp_w as u32,
            height: disp_h as u32,
            planes: [y, u, v],
            depth: 8,
        }
    }
}

fn pad_plane(plane: &mut [u8], w: usize, h: usize, stride: usize, pad: usize) {
    // Left and right borders for each active row.
    for row in 0..h {
        let base = (pad + row) * stride;
        let left_val = plane[base + pad];
        let right_val = plane[base + pad + w - 1];
        plane[base..base + pad].fill(left_val);
        plane[base + pad + w..base + stride].fill(right_val);
    }
    // Top border: replicate the first padded row.
    let first_row_start = pad * stride;
    for r in 0..pad {
        plane.copy_within(first_row_start..first_row_start + stride, r * stride);
    }
    // Bottom border: replicate the last padded row.
    let last_row_start = (pad + h - 1) * stride;
    for r in 0..pad {
        let dst = (pad + h + r) * stride;
        plane.copy_within(last_row_start..last_row_start + stride, dst);
    }
}

fn extract_plane(src: &[u8], start: usize, stride: usize, w: usize, h: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(w * h);
    for row in 0..h {
        let off = start + row * stride;
        out.extend_from_slice(&src[off..off + w]);
    }
    out
}

/// Pool of recycled `PaddedFrame` buffers to avoid per-frame allocations.
#[derive(Default)]
pub(crate) struct FramePool {
    free: Vec<PaddedFrame>,
    max_pooled: usize,
}

impl FramePool {
    pub(crate) fn new(max_pooled: usize) -> Self {
        Self {
            free: Vec::with_capacity(max_pooled),
            max_pooled,
        }
    }

    pub(crate) fn acquire(&mut self, coded_w: usize, coded_h: usize) -> PaddedFrame {
        if let Some(idx) = self
            .free
            .iter()
            .position(|f| f.matches_coded_size(coded_w, coded_h))
        {
            self.free.swap_remove(idx)
        } else {
            PaddedFrame::new(coded_w, coded_h)
        }
    }

    pub(crate) fn recycle(&mut self, frame: PaddedFrame) {
        if self.free.len() < self.max_pooled {
            self.free.push(frame);
        }
    }
}
