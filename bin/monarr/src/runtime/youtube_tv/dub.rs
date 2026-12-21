//! Title evidence for one numbered English premiere. An episode number is
//! meaningful only within the independently verified series and edition.
use super::words;
use std::path::Path;

fn excluded(raw: &str, normalized: &str) -> bool {
    raw.contains(['🆚', '+', '＋'])
        || normalized.contains("best of ")
        || normalized.contains("mega battle")
        || normalized.split_whitespace().any(|word| {
            matches!(
                word,
                "episodes"
                    | "compilation"
                    | "compilations"
                    | "collection"
                    | "collections"
                    | "marathon"
                    | "more"
                    | "vs"
                    | "versus"
                    | "hours"
                    | "hour"
                    | "live"
                    | "livestream"
                    | "stream"
                    | "highlights"
                    | "trailer"
                    | "promo"
                    | "teaser"
                    | "preview"
                    | "short"
                    | "shorts"
                    | "clip"
                    | "clips"
                    | "part"
                    | "parts"
            )
        })
}

// Parse the marker before normalizing punctuation. Otherwise "(Episode -3)"
// and "(Episode 3)" or a range and a title could become indistinguishable.
fn numbered(raw: &str, expected: u32) -> Option<(&str, &str)> {
    let (heading, rest) = raw.split_once('(')?;
    let (marker, tail) = rest.split_once(')')?;
    let mut fields = marker.split_whitespace();
    if expected == 0 || !fields.next()?.eq_ignore_ascii_case("episode") {
        return None;
    }
    let digits = fields.next()?;
    if fields.next().is_some()
        || !digits
            .chars()
            .all(|c| c.is_ascii_digit() || ('０'..='９').contains(&c))
        || words(digits).parse::<u32>().ok()? != expected
        || heading.contains(')')
        || tail.contains(['(', ')'])
    {
        return None;
    }
    Some((heading, tail))
}

pub(super) fn english_caption(brand: &str, title: &str, expected: u32) -> Option<String> {
    let (heading, tail) = numbered(title, expected)?;
    let brand = words(brand);
    let heading = words(heading);
    let tail = words(tail);
    if brand.is_empty() || title.contains(['|', '｜', '/', '#']) || excluded(title, &words(title))
    {
        return None;
    }
    let label = if tail.is_empty() {
        heading.strip_prefix(&brand)?.strip_prefix(' ')?
    } else if tail == brand {
        &heading
    } else {
        return None;
    };
    let mut caption = label.strip_prefix("new episode ")?;
    if let Some((year, rest)) = caption.split_once(' ') {
        if year.len() == 4
            && year
                .parse::<u32>()
                .is_ok_and(|n| (1900..=2099).contains(&n))
        {
            caption = rest;
        }
    }
    if caption.is_empty()
        || !caption.chars().all(|c| c.is_ascii_alphabetic() || c == ' ')
        || caption.split_whitespace().any(|word| word == "episode")
        || format!(" {caption} ").contains(&format!(" {brand} "))
    {
        return None;
    }
    Some(caption.to_owned())
}

fn local_caption(field: &str, caption: &str) -> bool {
    let field = words(field);
    let Some(rest) = field.strip_prefix(caption) else {
        return false;
    };
    rest.is_empty()
        || rest.strip_prefix(' ').is_some_and(|suffix| {
            matches!(
                suffix.split_whitespace().next(),
                Some(
                    "480p"
                        | "576p"
                        | "720p"
                        | "1080p"
                        | "2160p"
                        | "web"
                        | "webdl"
                        | "webrip"
                        | "bluray"
                        | "hdtv"
                )
            )
        })
}

/// A local hit only prevents a duplicate transfer. Never infer availability
/// or attach a file to an episode using the uploader's numbering.
pub(super) fn local_match(path: &Path, number: u32, caption: &str) -> bool {
    let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
        return false;
    };
    let stem = stem
        .strip_suffix(']')
        .and_then(|s| s.rsplit_once(" ["))
        .map_or(stem, |(title, _)| title);
    let title = words(stem);
    if excluded(stem, &title) {
        return false;
    }
    if let Some((heading, tail)) = numbered(stem, number) {
        // Older uploads may have been renamed since publication.
        return !words(heading)
            .replace("new episode ", "")
            .split_whitespace()
            .any(|w| w == "episode")
            && !words(tail)
                .split_whitespace()
                .any(|w| w == "episode" || w.chars().all(|c| c.is_ascii_digit()));
    }
    let caption = words(caption);
    if caption.is_empty()
        || title.split_whitespace().any(|w| w == "episode")
        || !format!(" {title} ").contains(&format!(" {caption} "))
    {
        return false;
    }
    if local_caption(stem, &caption) {
        return true;
    }
    if let Some((prefix, field)) = stem.split_once(" - ") {
        if prefix.starts_with('s') && prefix.contains(".e") && local_caption(field, &caption) {
            return true;
        }
    }
    // A conventional release can contain two separately named stories in
    // one TV slot. Compare complete fields, not mentions in a longer title.
    monarr_scoring::parse_episode_title(stem)
        .single_episode_suffix()
        .is_some_and(|suffix| {
            suffix
                .split('_')
                .any(|field| local_caption(field, &caption))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    const BRAND: &str = "Masha and the Bear";

    #[test]
    fn english_premiere_requires_one_matching_marker_and_exact_brand() {
        let first =
            "Masha and the Bear 🎉 NEW EPISODE 2025 🏡 Welcome Out of Here 🤬🐰 (Episode 127)";
        let last =
            "🎉 NEW EPISODE ２０２６ 🏁 Sudden Turn 🐻🏍️ (Episode １０３) 🎬 Masha and the Bear";
        assert_eq!(
            english_caption(BRAND, first, 127).as_deref(),
            Some("welcome out of here")
        );
        assert_eq!(
            english_caption(BRAND, last, 103).as_deref(),
            Some("sudden turn")
        );
        assert_eq!(english_caption(BRAND, first, 128), None);
        assert_eq!(english_caption("Masha and the Bears", last, 103), None);
        assert_eq!(
            english_caption(
                BRAND,
                "Masha and the Bear NEW EPISODE Jam Day (Episode 6)",
                6
            )
            .as_deref(),
            Some("jam day")
        );
    }

    #[test]
    fn ignore_other_editions_clips_and_ambiguous_headings() {
        for label in [
            "NEW EPISODE Городские джунгли (Episode 6)",
            "NEW EPISODE Jam Day (Серия 6)",
            "Jam Day (Episode 6)",
            "NEW EPISODE Jam Day (Episode 6) (Episode 7)",
            "NEW EPISODE Jam Day (Episode 6–7)",
            "NEW EPISODE Jam Day (Episode -6)",
            "NEW EPISODE Jam Day (Episode 6) - 7",
            "NEW EPISODE Jam Day compilation (Episode 6)",
            "NEW EPISODE Jam Day 🆚 Sudden Turn (Episode 6)",
            "NEW EPISODE Jam Day promo (Episode 6)",
            "NEW EPISODE Jam Day #Shorts (Episode 6)",
            "NEW EPISODE 2026 (Episode 6)",
            "NEW EPISODE Jam Day (Episode 6) other channel",
        ] {
            assert_eq!(
                english_caption(BRAND, &format!("{BRAND} {label}"), 6),
                None,
                "{label}"
            );
        }
    }

    #[test]
    fn local_holds_include_renamed_premieres_and_both_stories_but_not_collections() {
        let old = Path::new("s2026.e121101 - 🎉 NEW EPISODE ２０２６ 🎅 The Sound of Music 🎶🎁 (Episode １４５) 🎬 Masha and the Bear [Pyl-WkLa7Ng].mp4");
        assert!(local_match(old, 145, "different title"));
        assert!(!local_match(old, 14, "different title"));
        let pair = Path::new(
            "Masha.and.the.Bear.S01E05.Jam.Day_Stripes.and.Whiskers.1080p.WEB-DL.H.264.mkv",
        );
        assert!(local_match(pair, 6, "jam day"));
        assert!(local_match(pair, 7, "stripes and whiskers"));
        assert!(!local_match(pair, 6, "jam"));
        assert!(local_match(
            Path::new("Sudden Turn.mp4"),
            103,
            "sudden turn"
        ));
        let collection = Path::new("s2026.e021401 - 🐑 🥰 La-La-Lamb 🆚 Welcome Out of Here 🤬🐰 Mega Battle 🏆🆚💪 Best collection 🎬 Masha and the Bear [VLiWIFZQu9Y].mp4");
        assert!(!local_match(collection, 127, "welcome out of here"));
        assert!(!local_match(
            Path::new("Collection (Episode 127).mp4"),
            127,
            "welcome out of here"
        ));
    }
}
