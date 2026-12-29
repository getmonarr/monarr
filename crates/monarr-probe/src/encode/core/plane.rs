//! Reusable padded 8-bit 4:2:0 plane buffer for zero-copy, bounds-free
//! motion estimation, intra prediction, and in-loop deblocking.

/// Luma border padding on each side (supports motion search + 6-tap FIR).
pub(crate) const LUMA_PAD: usize = 24;
/// Chroma border padding on each side (half of luma padding for 4:2:0).
pub(crate) const CHROMA_PAD: usize = 12;

/// Reusable padded YUV 4:2:0 frame buffer.
///
/// The active coded picture (`coded_w x coded_h`, multiples of 16) sits at
/// offset `(LUMA_PAD, LUMA_PAD)` inside `y`, and `(CHROMA_PAD, CHROMA_PAD)`
/// inside `u` and `v`.
pub(crate) struct PaddedFrame {
    pub coded_w: usize,
    pub coded_h: usize,
    pub y_stride: usize,
    pub c_stride: usize,
    pub y: Vec<u8>,
    pub u: Vec<u8>,
    pub v: Vec<u8>,
}

impl PaddedFrame {
    pub(crate) fn new(coded_w: usize, coded_h: usize) -> Self {
        let y_stride = coded_w + 2 * LUMA_PAD;
        let y_rows = coded_h + 2 * LUMA_PAD;
        let cw = coded_w / 2;
        let ch = coded_h / 2;
        let c_stride = cw + 2 * CHROMA_PAD;
        let c_rows = ch + 2 * CHROMA_PAD;
        Self {
            coded_w,
            coded_h,
            y_stride,
            c_stride,
            y: vec![0u8; y_stride * y_rows],
            u: vec![0u8; c_stride * c_rows],
            v: vec![0u8; c_stride * c_rows],
        }
    }

    #[inline]
    pub(crate) fn y_origin(&self) -> usize {
        LUMA_PAD * self.y_stride + LUMA_PAD
    }

    #[inline]
    pub(crate) fn c_origin(&self) -> usize {
        CHROMA_PAD * self.c_stride + CHROMA_PAD
    }

    /// Copy tightly packed `vis_w x vis_h` 4:2:0 planes into the active region
    /// and replicate the right/bottom visible edge into any MB-alignment padding
    /// (so cropped inputs like 1080p -> 1088p avoid artificial black borders).
    pub(crate) fn load_from_packed(
        &mut self,
        src_y: &[u8],
        src_u: &[u8],
        src_v: &[u8],
        vis_w: usize,
        vis_h: usize,
    ) {
        load_plane(
            &mut self.y,
            self.y_stride,
            LUMA_PAD,
            self.coded_w,
            self.coded_h,
            src_y,
            vis_w,
            vis_h,
        );
        let cw = self.coded_w / 2;
        let ch = self.coded_h / 2;
        let cvw = vis_w / 2;
        let cvh = vis_h / 2;
        load_plane(
            &mut self.u,
            self.c_stride,
            CHROMA_PAD,
            cw,
            ch,
            src_u,
            cvw,
            cvh,
        );
        load_plane(
            &mut self.v,
            self.c_stride,
            CHROMA_PAD,
            cw,
            ch,
            src_v,
            cvw,
            cvh,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn load_plane(
    dst: &mut [u8],
    dst_stride: usize,
    pad: usize,
    coded_w: usize,
    coded_h: usize,
    src: &[u8],
    vis_w: usize,
    vis_h: usize,
) {
    let origin = pad * dst_stride + pad;
    for r in 0..vis_h {
        let s = &src[r * vis_w..][..vis_w];
        let d = &mut dst[origin + r * dst_stride..][..coded_w];
        d[..vis_w].copy_from_slice(s);
        if coded_w > vis_w {
            d[vis_w..coded_w].fill(s[vis_w - 1]);
        }
    }
    if coded_h > vis_h {
        let src_row_off = origin + (vis_h - 1) * dst_stride;
        for r in vis_h..coded_h {
            let dst_row_off = origin + r * dst_stride;
            dst.copy_within(src_row_off..src_row_off + coded_w, dst_row_off);
        }
    }
}

/// Extend all four `pad`-sample margins of a plane by repeating the coded
/// border pixels (`[0..w, 0..h]`).
pub(crate) fn extend_plane_borders(buf: &mut [u8], stride: usize, pad: usize, w: usize, h: usize) {
    // Left and right margins of active rows.
    for r in 0..h {
        let row_start = (pad + r) * stride;
        let row = &mut buf[row_start..row_start + stride];
        let left_val = row[pad];
        row[..pad].fill(left_val);
        let right_val = row[pad + w - 1];
        row[pad + w..pad + w + pad].fill(right_val);
    }
    // Top margin: repeat first active row.
    let top_src = pad * stride;
    for r in 0..pad {
        buf.copy_within(top_src..top_src + stride, r * stride);
    }
    // Bottom margin: repeat last active row.
    let bot_src = (pad + h - 1) * stride;
    for r in (pad + h)..(pad + h + pad) {
        buf.copy_within(bot_src..bot_src + stride, r * stride);
    }
}
