//! Shared resolution for library display and replacement selection. Cropped
//! widescreen releases often keep their full width but lose the black bars.
use crate::{has_token, QualityModel};
use serde_json::Value;
use std::path::Path;

pub fn library_resolution(
    mediainfo: Option<&Value>,
    quality: &Value,
    label: &str,
    path: &Path,
) -> u32 {
    if let Some(info) = mediainfo {
        let w = info["video_width"].as_u64().unwrap_or_default();
        let h = info["video_height"].as_u64().unwrap_or_default();
        // Recognize a full frame or a crop along one axis. Lower bounds
        // alone would certify a 1440p stream as a 1080p replacement.
        match (w, h) {
            (7680, 0..=4320) | (0..=7680, 4320) => return 4320,
            (3840 | 4096, 0..=2160) | (0..=4096, 2160) => return 2160,
            (2560, 0..=1440) | (0..=2560, 1440) => return 1440,
            (1920, 0..=1080) | (0..=1920, 1080) => return 1080,
            (1280, 0..=720) | (0..=1280, 720) => return 720,
            (0..=1024, 576) => return 576,
            (0..=854, 480) => return 480,
            (0..=640, 360) => return 360,
            (0..=426, 240) => return 240,
            // Never let a filename overrule an unrecognized probed frame.
            (1.., 1..) => return 0,
            _ => {}
        }
    }
    if let Ok(model) = serde_json::from_value::<QualityModel>(quality.clone()) {
        let px = model.quality.resolution_px();
        if px > 0 {
            return px;
        }
    }
    for source in [
        label,
        path.file_name()
            .and_then(|s| s.to_str())
            .unwrap_or_default(),
    ] {
        for (px, names) in [
            (4320, &["4320p", "8k", "7680x4320"][..]),
            (2160, &["2160p", "3840x2160"]),
            (1440, &["1440p", "2560x1440"]),
            (1080, &["1080p", "1080i", "fhd", "1920x1080"]),
            (720, &["720p", "1280x720"]),
            (576, &["576p", "576i"]),
            (480, &["480p", "480i"]),
            (360, &["360p"]),
            (240, &["240p"]),
            // A disc or master label, so any pixel count above wins.
            (2160, &["4k", "uhd"]),
        ] {
            if names.iter().any(|name| has_token(source, name)) {
                return px;
            }
        }
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn library_resolution_requires_matching_stream_dimensions() {
        for (width, height, px) in [
            (3840, 1608, 2160),
            (2560, 1440, 1440),
            (1440, 1080, 1080),
            (1280, 536, 720),
            (720, 480, 480),
            (640, 360, 360),
            (1520, 800, 0),
        ] {
            assert_eq!(
                library_resolution(
                    Some(&json!({"video_width":width, "video_height":height})),
                    &Value::Null,
                    "1080p",
                    Path::new("Movie.1080p.mkv")
                ),
                px
            );
        }
    }

    #[test]
    fn library_resolution_prefers_streams_to_labels_and_ignores_parent_folders() {
        let p = Path::new("/data/1080p/Movie.720p.mkv");
        assert_eq!(
            library_resolution(
                Some(&json!({"video_width":1920,"video_height":804})),
                &Value::Null,
                "720p",
                p
            ),
            1080
        );
        assert_eq!(library_resolution(None, &Value::Null, "", p), 720);
        for (name, px) in [
            ("Movie.2019.1080p.UHD.BluRay.mkv", 1080),
            ("Movie.2019.UHD.BluRay.mkv", 2160),
        ] {
            assert_eq!(
                library_resolution(None, &Value::Null, "", Path::new(name)),
                px,
                "{name}"
            );
        }
        assert_eq!(
            library_resolution(
                None,
                &Value::Null,
                "",
                Path::new("/data/1080p/Movie.1720p.mkv")
            ),
            0
        );
    }
}
