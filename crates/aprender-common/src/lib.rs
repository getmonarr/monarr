//! Private compatibility surface for the three helpers used by
//! `aprender-core` 0.63.0. Upstream `aprender-common` always builds a native
//! Zstandard library, even when no compression API is used. A new consumer
//! or upstream API change must be reviewed before expanding this patch.
//!
//! Adapted from `aprender-common` 0.63.0, src/fmt.rs and src/math.rs,
//! by Noah Gift and contributors (MIT OR Apache-2.0).
//! <https://crates.io/crates/aprender-common/0.63.0>
#![forbid(unsafe_code)]

pub mod fmt {
    /// Match the binary thresholds and decimal precision used in tensor reports.
    #[must_use]
    pub fn format_bytes(bytes: u64) -> String {
        if bytes < 1024 {
            return format!("{bytes} B");
        }
        let mut size = bytes as f64;
        for unit in ["KB", "MB", "GB"] {
            size /= 1024.0;
            if size < 1024.0 {
                return format!("{size:.1} {unit}");
            }
        }
        format!("{:.1} TB", size / 1024.0)
    }
}

pub mod math {
    /// Abramowitz and Stegun 7.1.26. Keep intermediate operations in f64
    /// and round only the final result to the precision of the caller.
    #[must_use]
    pub fn erf_f32(x: f32) -> f32 {
        let v = f64::from(x).abs();
        let t = 1.0 / (1.0 + 0.327_591_1 * v);
        let polynomial =
            ((((1.061_405_429 * t - 1.453_152_027) * t + 1.421_413_741) * t - 0.284_496_736) * t
                + 0.254_829_592)
                * t;
        let y = (1.0 - polynomial * (-v * v).exp()) as f32;
        if x < 0.0 {
            -y
        } else {
            y
        }
    }

    /// Sample standard deviation using a mean already computed by the caller.
    #[must_use]
    pub fn std_dev_f32_with_mean(samples: &[f32], mean: f32) -> f32 {
        if samples.len() < 2 {
            return 0.0;
        }
        let squares = samples.iter().map(|x| (x - mean).powi(2)).sum::<f32>();
        (squares / (samples.len() - 1) as f32).sqrt()
    }
}

#[cfg(test)]
mod tests {
    use super::{fmt::format_bytes, math::*};

    #[test]
    fn speech_utility_boundaries() {
        assert_eq!(format_bytes(1023), "1023 B");
        assert_eq!(format_bytes(1536), "1.5 KB");
        assert_eq!(format_bytes(1 << 20), "1.0 MB");
        assert_eq!(format_bytes(1 << 50), "1024.0 TB");
        assert_eq!(erf_f32(1.0), 0.842_700_66);
        assert_eq!(erf_f32(-1.0), -erf_f32(1.0));
        assert_eq!(erf_f32(f32::INFINITY), 1.0);
        assert_eq!(std_dev_f32_with_mean(&[], 3.0), 0.0);
        assert_eq!(std_dev_f32_with_mean(&[1., 2., 3.], 2.), 1.0);
    }
}
