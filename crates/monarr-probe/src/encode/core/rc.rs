//! Shared single-pass rate controller (zero re-encodes, zero SSIM scans).
//!
//! Works across codecs via simple QP selection driven by CRF target or
//! target bitrate + rolling buffer fullness.

/// Single-pass rate control mode.
#[derive(Clone, Copy, Debug)]
pub(crate) enum RcMode {
    /// Constant quality target (1..=51). Lower is higher quality.
    Crf(u8),
    /// Average target bitrate in bits per second with smooth QP tracking.
    Vbr {
        target_bps: u32,
        fps_num: u32,
        fps_den: u32,
    },
}

/// Lightweight per-frame rate controller.
pub(crate) struct RateController {
    mode: RcMode,
    /// Frame pixel count (`width * height`) for HD/SD CRF calibration.
    pixels: usize,
    /// Target bits per frame for VBR mode.
    target_bits_per_frame: f64,
    /// Accumulated bit deficit/surplus relative to target (VBR).
    buffer_error_bits: f64,
    /// Smoothed QP estimate across frames.
    last_p_qp: f64,
    /// Previous P-frame average SATD/SAD per MB for gentle CRF complexity scaling.
    last_p_sad_per_mb: f64,
    /// Number of coded frames seen.
    frames: u64,
}

impl RateController {
    pub(crate) fn new(mode: RcMode, width: usize, height: usize) -> Self {
        let (target_bits_per_frame, init_qp) = match mode {
            RcMode::Crf(crf) => (0.0, f64::from(crf)),
            RcMode::Vbr {
                target_bps,
                fps_num,
                fps_den,
            } => {
                let fps = (f64::from(fps_num) / f64::from(fps_den)).max(1.0);
                let bpf = f64::from(target_bps) / fps;
                let pixels = (width * height).max(1) as f64;
                let bpp = bpf / pixels;
                // Coarse initial QP guess from bits-per-pixel.
                let q = if bpp >= 0.40 {
                    18.0
                } else if bpp >= 0.20 {
                    22.0
                } else if bpp >= 0.10 {
                    26.0
                } else if bpp >= 0.05 {
                    30.0
                } else {
                    35.0
                };
                (bpf, q)
            }
        };
        Self {
            mode,
            pixels: width * height,
            target_bits_per_frame,
            buffer_error_bits: 0.0,
            last_p_qp: init_qp,
            last_p_sad_per_mb: 0.0,
            frames: 0,
        }
    }

    /// Select QP for the next frame (`is_key` = IDR/keyframe).
    pub(crate) fn next_qp(&self, is_key: bool) -> i32 {
        match self.mode {
            RcMode::Crf(crf) => {
                // With High Profile `chroma_qp_index_offset = -2`, 8x8 transform,
                // deadzone-0 + unbiased non-zero rounding, P_8x8 partitions, and
                // chroma-aware Intra-in-P: SD uses `crf + 6` on 1-in-4 anchor
                // P-frames and `crf + 7` on 3/4 (`~43.2 dB` @ CRF 23), while HD
                // (>=720p) alternates `crf + 7` / `crf + 8` (`~44.1 dB` @ CRF 23).
                let is_hd = self.pixels >= 1280 * 720;
                if is_key {
                    return (i32::from(crf) + 3).clamp(1, 51);
                }
                let mut q = if is_hd {
                    i32::from(crf) + 7 + i32::from(!self.frames.is_multiple_of(2))
                } else {
                    i32::from(crf) + 6 + i32::from(!self.frames.is_multiple_of(4))
                };
                if self.frames > 1 && self.last_p_sad_per_mb > 2400.0 {
                    q += 1;
                }
                q.clamp(1, 51)
            }
            RcMode::Vbr { .. } => {
                let p_qp = self.last_p_qp.round() as i32;
                if is_key {
                    (p_qp - 3).clamp(1, 51)
                } else {
                    p_qp.clamp(1, 51)
                }
            }
        }
    }

    /// Update controller state after a frame is encoded.
    pub(crate) fn record_frame(&mut self, is_key: bool, bits: usize, avg_sad_per_mb: f64) {
        self.frames += 1;
        if !is_key {
            self.last_p_sad_per_mb = avg_sad_per_mb;
        }
        if let RcMode::Vbr { .. } = self.mode {
            let target = if is_key {
                self.target_bits_per_frame * 2.5
            } else {
                self.target_bits_per_frame
            };
            self.buffer_error_bits += bits as f64 - target;
            // Clamp buffer window to ~12 frames so recovery is smooth.
            let cap = self.target_bits_per_frame * 12.0;
            self.buffer_error_bits = self.buffer_error_bits.clamp(-cap, cap);
            let ratio = self.buffer_error_bits / cap.max(1.0);
            let step = if !is_key && target > 0.0 {
                let frame_ratio = (bits as f64 / target).clamp(0.5, 2.0);
                1.5 * frame_ratio.log2() + 2.0 * ratio
            } else {
                1.5 * ratio
            };
            self.last_p_qp = (self.last_p_qp + step.clamp(-2.0, 2.0)).clamp(12.0, 51.0);
        }
    }
}
