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
        match (w, h) {
            (3840.., _) | (_, 2160..) => return 2160,
            (1920.., _) | (_, 1080..) => return 1080,
            (1280, 0..=720) | (0..=1280, 720) => return 720,
            (_, 576) => return 576,
            (_, 480) => return 480,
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
            (2160, &["2160p", "4k", "uhd", "3840x2160"][..]),
            (1080, &["1080p", "1080i", "fhd", "1920x1080"]),
            (720, &["720p", "1280x720"]),
            (576, &["576p", "576i"]),
            (480, &["480p", "480i"]),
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
