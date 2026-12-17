//! Language evidence is independent of the download policy. Retain every
//! detected language, including those that were never requested.
use crate::{normalize_lang_code, subtitle_language_name, SubtitleTrackRow, WantedLanguageSlot};
use monarr_core::MediaSubtitleTrack;
use serde::Serialize;
use std::collections::BTreeMap;

#[derive(Debug, Clone, Default, Serialize)]
pub struct LanguageFlag {
    pub code: String,
    pub name: Option<&'static str>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub audio: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub embedded: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub sidecar: bool,
    /// At least one subtitle track is not marked forced-only.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub full: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub forced: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub hearing_impaired: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub wanted: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub upgrade: bool,
}

fn flag<'a>(map: &'a mut BTreeMap<String, LanguageFlag>, language: &str) -> &'a mut LanguageFlag {
    let mut code = normalize_lang_code(language);
    if !(2..=3).contains(&code.len())
        || !code.bytes().all(|c| c.is_ascii_alphabetic())
        || matches!(code.as_str(), "unk" | "mul" | "mis" | "zxx" | "xx" | "zz")
    {
        code = "und".into();
    }
    map.entry(code).or_insert_with_key(|code| LanguageFlag {
        name: if code == "und" {
            Some("Unknown")
        } else {
            subtitle_language_name(code)
        },
        code: code.clone(),
        ..Default::default()
    })
}

/// Decode a bulk query projection of audio streams, or its language-only
/// fallback. Keep untagged streams distinct from a missing probe.
pub fn cached_audio_languages(raw: Option<&str>) -> Vec<String> {
    #[derive(serde::Deserialize)]
    #[serde(untagged)]
    enum Tag {
        Code(String),
        Stream { language: Option<String> },
    }
    raw.and_then(|s| serde_json::from_str::<Vec<Tag>>(s).ok())
        .unwrap_or_default()
        .into_iter()
        .map(|row| match row {
            Tag::Code(s) | Tag::Stream { language: Some(s) } => s,
            Tag::Stream { language: None } => "und".into(),
        })
        .collect()
}

pub fn language_flags(
    audio: &[String],
    embedded: &[MediaSubtitleTrack],
    sidecars: &[SubtitleTrackRow],
    wanted: &[WantedLanguageSlot],
) -> Vec<LanguageFlag> {
    language_flags_with_sidecars(
        audio,
        embedded,
        sidecars
            .iter()
            .map(|s| (s.language.as_str(), s.forced, s.hearing_impaired)),
        wanted,
    )
}

pub fn language_flags_with_sidecars<'a>(
    audio: &[String],
    embedded: &[MediaSubtitleTrack],
    sidecars: impl IntoIterator<Item = (&'a str, bool, bool)>,
    wanted: &[WantedLanguageSlot],
) -> Vec<LanguageFlag> {
    let mut flags = BTreeMap::new();
    for lang in audio {
        flag(&mut flags, lang).audio = true;
    }
    for t in embedded {
        let f = flag(&mut flags, t.language.as_deref().unwrap_or("und"));
        f.embedded = true;
        f.full |= !t.forced;
        f.forced |= t.forced;
        f.hearing_impaired |= t.hearing_impaired;
    }
    for (lang, forced, hi) in sidecars {
        let f = flag(&mut flags, lang);
        f.sidecar = true;
        f.full |= !forced;
        f.forced |= forced;
        f.hearing_impaired |= hi;
    }
    for slot in wanted {
        let f = flag(&mut flags, &slot.lang);
        f.wanted |= slot.needs_download && !slot.is_upgrade;
        f.upgrade |= slot.is_upgrade;
    }
    flags.into_values().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        evaluate_profile_for_file, providers::LanguageProfileItem, SubtitleLanguageProfile,
    };
    #[test]
    fn language_flags_preserve_variants_and_do_not_expand_requests() {
        let profile = SubtitleLanguageProfile {
            items: ["en", "ar"]
                .into_iter()
                .map(|code| LanguageProfileItem {
                    lang: code.into(),
                    audio_exclude: true,
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        };
        let audio = cached_audio_languages(Some(r#"[{"language":"eng"},{"language":"tam"}]"#));
        assert_eq!(cached_audio_languages(Some(r#"["eng","tam"]"#)), audio);
        assert_eq!(
            cached_audio_languages(Some(r#"[{"language":null}]"#)),
            ["und"]
        );
        let tracks = [
            MediaSubtitleTrack {
                language: Some("ara".into()),
                forced: true,
                ..Default::default()
            },
            MediaSubtitleTrack {
                language: Some("kor".into()),
                ..Default::default()
            },
            MediaSubtitleTrack::default(),
        ];
        let wanted =
            evaluate_profile_for_file(&profile, &audio, &tracks, &[], true, chrono::Utc::now());
        let flags = language_flags_with_sidecars(
            &audio,
            &tracks,
            [("ko-KR", false, true), ("ben", false, false)],
            &wanted,
        );
        let get = |code: &str| flags.iter().find(|f| f.code == code).unwrap();
        assert_eq!(flags.len(), 6);
        assert!(get("en").audio && !get("en").wanted);
        assert!(get("ta").audio && !get("ta").full);
        assert!(get("ar").forced && !get("ar").full && get("ar").wanted);
        assert!(get("ko").embedded && get("ko").sidecar && get("ko").hearing_impaired);
        assert!(get("bn").full && !get("bn").wanted);
        assert!(get("und").embedded && !get("und").wanted);
        assert_eq!(flags.iter().filter(|f| f.wanted).count(), 1);
    }
}
