use regex::Regex;
use std::sync::OnceLock;

fn re_year_token() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?:^|[\s._\-\[\(])(18[89]\d|19\d{2}|20\d{2})(?:$|[\s._\-\]\)\[])").unwrap()
    })
}

fn re_explicit_edition() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)\{edition-([^}]+)\}").unwrap())
}

fn has_token_str(lower_haystack: &str, lower_needle: &str) -> bool {
    if lower_needle.is_empty() {
        return false;
    }
    let bytes = lower_haystack.as_bytes();
    let nlen = lower_needle.len();
    let mut start = 0usize;
    while let Some(pos) = lower_haystack[start..].find(lower_needle) {
        let abs_pos = start + pos;
        let end_pos = abs_pos + nlen;
        let left_ok = abs_pos == 0 || !bytes[abs_pos - 1].is_ascii_alphanumeric();
        let right_ok = end_pos == bytes.len() || !bytes[end_pos].is_ascii_alphanumeric();
        if left_ok && right_ok {
            return true;
        }
        start = abs_pos + 1;
    }
    false
}

/// Normalize a movie edition string into a canonical lowercase alphanumeric key.
pub fn normalize_movie_edition(raw: Option<&str>) -> Option<String> {
    raw.map(|s| {
        s.trim()
            .to_ascii_lowercase()
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || c.is_ascii_whitespace())
            .collect::<String>()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    })
    .filter(|s| !s.is_empty())
}

/// Detect canonical movie edition tags matching Radarr v5.
pub fn parse_movie_edition(raw_title: &str) -> Option<String> {
    if let Some(cap) = re_explicit_edition().captures(raw_title) {
        let ed = cap.get(1).map(|m| m.as_str().trim().to_string());
        if ed.as_deref().is_some_and(|s| !s.is_empty()) {
            return ed;
        }
    }
    let lower = raw_title.to_ascii_lowercase().replace(['.', '_'], " ");
    let table: &[(&str, &str)] = &[
        ("director's cut", "Director's Cut"),
        ("directors cut", "Director's Cut"),
        ("final cut", "Final Cut"),
        ("extended cut", "Extended"),
        ("extended edition", "Extended"),
        ("extended", "Extended"),
        ("unrated", "Unrated"),
        ("imax", "IMAX"),
        ("criterion collection", "Criterion"),
        ("criterion", "Criterion"),
        ("open matte", "Open Matte"),
        ("collector's edition", "Collector's Edition"),
        ("collectors edition", "Collector's Edition"),
        ("ultimate edition", "Ultimate Edition"),
        ("special edition", "Special Edition"),
        ("theatrical", "Theatrical"),
        ("remastered", "Remastered"),
        ("uncut", "Uncut"),
        ("redux", "Redux"),
    ];
    for (pat, label) in table {
        if has_token_str(&lower, pat) {
            return Some((*label).to_string());
        }
    }
    None
}

/// Split a movie release title at its rightmost year token into `(year, title_prefix, post_year_meta)`.
///
/// When no year token is found, both slices return `raw_title` unchanged to match `parse_movie_title`.
pub fn movie_metadata(raw_title: &str) -> (Option<u16>, &str, &str) {
    // Year extraction: skip resolution tokens (`2160p`), prefer rightmost year before codecs.
    let mut year_cut = raw_title.len();
    let mut year: Option<u16> = None;
    // Resume at the end of the digits: adjacent years (`2049.2017`) share a separator.
    let mut at = 0;
    while let Some(m) = re_year_token()
        .captures_at(raw_title, at)
        .and_then(|c| c.get(1))
    {
        if let Ok(y) = m.as_str().parse::<u16>() {
            year = Some(y);
            year_cut = m.start();
        }
        at = m.end();
    }

    if year.is_some() && year_cut < raw_title.len() {
        (year, &raw_title[..year_cut], &raw_title[year_cut..])
    } else {
        (year, raw_title, raw_title)
    }
}

/// Extract and normalize the movie edition from the post-year metadata slice,
/// matching `parse_movie_title`.
pub fn movie_release_edition(raw_title: &str) -> Option<String> {
    let (_, _, meta_slice) = movie_metadata(raw_title);
    normalize_movie_edition(parse_movie_edition(meta_slice).as_deref())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_movie_editions_consistently() {
        assert_eq!(normalize_movie_edition(None), None);
        assert_eq!(normalize_movie_edition(Some("")), None);
        assert_eq!(normalize_movie_edition(Some("   ---  ")), None);
        assert_eq!(
            normalize_movie_edition(Some("  Director's   Cut  ")),
            Some("directors cut".to_string())
        );
        assert_eq!(
            normalize_movie_edition(Some("IMAX")),
            Some("imax".to_string())
        );
        assert_eq!(
            normalize_movie_edition(Some("Collector's Edition")),
            Some("collectors edition".to_string())
        );
    }

    #[test]
    fn adjacent_years_use_the_last_one() {
        for (title, year, prefix) in [
            (
                "Blade.Runner.2049.2017.1080p.BluRay",
                2017,
                "Blade.Runner.2049.",
            ),
            (
                "Wonder Woman 1984 (2020) 2160p",
                2020,
                "Wonder Woman 1984 (",
            ),
            ("1917.2019.1080p.BluRay", 2019, "1917."),
            ("2012.2009.1080p.BluRay", 2009, "2012."),
            ("Heat.1995.1080p.BluRay", 1995, "Heat."),
        ] {
            let (found, before, _) = movie_metadata(title);
            assert_eq!((found, before), (Some(year), prefix), "{title}");
        }
    }

    #[test]
    fn movie_release_edition_ignores_pre_year_edition_text_and_prefers_post_year_explicit() {
        let pre_year_only = "The.Unrated.Extended.Movie.2022.1080p.WEB-DL-GRP";
        assert_eq!(movie_release_edition(pre_year_only), None);

        let pre_year_with_explicit_post_year =
            "The.Unrated.Movie.2022.{edition-Director's Cut}.2160p.UHD.BluRay-GRP";
        assert_eq!(
            movie_release_edition(pre_year_with_explicit_post_year),
            Some("directors cut".to_string())
        );

        let pre_year_with_table_post_year = "The.Extended.Cut.2022.IMAX.1080p.BluRay-GRP";
        assert_eq!(
            movie_release_edition(pre_year_with_table_post_year),
            Some("imax".to_string())
        );
    }
}
