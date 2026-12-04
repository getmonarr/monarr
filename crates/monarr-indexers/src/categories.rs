//! Shared bidirectional Newznab <-> native tracker category translation.
//!
//! Centralizes category mapping for HDBits, FileList, UNIT3D, AvistaZ, Gazelle,
//! BeyondHD, and the Torznab proxy server.

use monarr_core::MediaKind;
use std::collections::BTreeMap;

/// Standard Newznab category IDs and labels exposed in Torznab `t=caps`.
pub fn standard_newznab_categories() -> &'static [(u32, &'static str)] {
    &[
        (2000, "Movies"),
        (2030, "Movies/SD"),
        (2040, "Movies/HD"),
        (2045, "Movies/UHD"),
        (2050, "Movies/BluRay"),
        (2060, "Movies/3D"),
        (2080, "Movies/Foreign"),
        (3000, "Audio"),
        (3010, "Audio/MP3"),
        (3030, "Audio/Audiobook"),
        (3040, "Audio/Lossless"),
        (4000, "PC"),
        (4050, "PC/Games"),
        (5000, "TV"),
        (5020, "TV/Foreign"),
        (5030, "TV/SD"),
        (5040, "TV/HD"),
        (5045, "TV/UHD"),
        (5050, "TV/Other"),
        (5060, "TV/Sport"),
        (5070, "TV/Anime"),
        (5080, "TV/Documentary"),
        (6000, "XXX"),
        (7000, "Books"),
        (7020, "Books/EBook"),
        (7030, "Books/Comics"),
        (8000, "Other"),
    ]
}

fn push_unique(out: &mut Vec<u32>, cat: u32) {
    if !out.contains(&cat) {
        out.push(cat);
    }
}

fn title_is_uhd(title: &str) -> bool {
    let lower = title.to_ascii_lowercase();
    lower.contains("2160p") || lower.contains("uhd") || lower.contains("4k")
}

// ---- HDBits ----

/// Translate Newznab category IDs (or direct native IDs < 100) into HDBits `/api/torrents` `category` IDs.
/// HDBits native IDs: 1=Movie, 2=TV, 3=Documentary, 4=Music, 5=Sport, 6=Audio Track, 7=XXX, 8=Misc/Demo.
pub fn hdbits_newznab_to_native(cats: &[u32]) -> Vec<u32> {
    let mut out = Vec::new();
    for &c in cats {
        if c < 100 {
            push_unique(&mut out, c);
            continue;
        }
        match c {
            2080 | 5080 => {
                push_unique(&mut out, 1);
                push_unique(&mut out, 3);
            }
            2000..=2999 => push_unique(&mut out, 1),
            5060 => push_unique(&mut out, 5),
            5000..=5999 => push_unique(&mut out, 2),
            3000..=3999 => push_unique(&mut out, 4),
            6000..=6999 => push_unique(&mut out, 7),
            8000..=8999 => push_unique(&mut out, 8),
            _ => {}
        }
    }
    out
}

/// Translate HDBits `type_category` (and optional `type_medium` / title UHD hint) to Newznab categories.
pub fn hdbits_native_to_newznab(
    type_category: Option<u64>,
    type_medium: Option<u64>,
    title: &str,
) -> Vec<u32> {
    let is_uhd = title_is_uhd(title) || type_medium == Some(6);
    let mut out = Vec::new();
    match type_category {
        Some(1) => {
            push_unique(&mut out, 2000);
            if is_uhd {
                push_unique(&mut out, 2045);
            }
        }
        Some(2) => {
            push_unique(&mut out, 5000);
            if is_uhd {
                push_unique(&mut out, 5045);
            }
        }
        Some(3) => {
            push_unique(&mut out, 2000);
            push_unique(&mut out, 5000);
        }
        Some(4) | Some(6) => push_unique(&mut out, 3000),
        Some(5) => push_unique(&mut out, 5060),
        Some(7) => push_unique(&mut out, 6000),
        Some(8) => push_unique(&mut out, 8000),
        _ => {}
    }
    out
}

// ---- FileList ----

/// Translate Newznab category IDs (or direct native IDs < 100) into FileList `/api.php` `category` IDs.
pub fn filelist_newznab_to_native(cats: &[u32]) -> Vec<u32> {
    let mut out = Vec::new();
    for &c in cats {
        if c < 100 {
            push_unique(&mut out, c);
            continue;
        }
        match c {
            2000 => {
                for id in [1, 4, 6, 19, 20, 25, 26, 28] {
                    push_unique(&mut out, id);
                }
            }
            2040 => {
                for id in [4, 6, 20] {
                    push_unique(&mut out, id);
                }
            }
            2045 => {
                for id in [26, 28] {
                    push_unique(&mut out, id);
                }
            }
            2030 => {
                for id in [1, 19] {
                    push_unique(&mut out, id);
                }
            }
            2001..=2999 => {
                for id in [1, 4, 6, 19, 20, 25, 26, 28] {
                    push_unique(&mut out, id);
                }
            }
            5000 => {
                for id in [21, 23, 27] {
                    push_unique(&mut out, id);
                }
            }
            5040 => push_unique(&mut out, 21),
            5045 => push_unique(&mut out, 27),
            5030 => push_unique(&mut out, 23),
            5070 => push_unique(&mut out, 24),
            5001..=5999 => {
                for id in [21, 23, 27] {
                    push_unique(&mut out, id);
                }
            }
            3000..=3999 => push_unique(&mut out, 11),
            4000..=4999 => {
                push_unique(&mut out, 9);
                push_unique(&mut out, 10);
            }
            7000..=7999 => push_unique(&mut out, 16),
            6000..=6999 => push_unique(&mut out, 7),
            _ => {}
        }
    }
    out
}

/// Translate FileList `category` string or numeric ID into Newznab category IDs.
pub fn filelist_native_to_newznab(raw: &str) -> Vec<u32> {
    let trimmed = raw.trim();
    if let Ok(num) = trimmed.parse::<u32>() {
        return match num {
            26 | 28 => vec![2000, 2045],
            4 | 6 | 20 => vec![2000, 2040],
            1 | 19 | 25 => vec![2000, 2030],
            27 => vec![5000, 5045],
            21 => vec![5000, 5040],
            23 => vec![5000, 5030],
            24 => vec![5000, 5070],
            11 => vec![3000],
            9 | 10 => vec![4000],
            16 => vec![7000],
            7 => vec![6000],
            _ => Vec::new(),
        };
    }

    let low = trimmed.to_ascii_lowercase();
    match low.as_str() {
        "filme 4k" | "filme 4k blu-ray" => vec![2000, 2045],
        "filme hd" | "filme hd-ro" | "filme blu-ray" => vec![2000, 2040],
        "filme sd" | "filme dvd" | "filme dvd-ro" => vec![2000, 2030],
        "filme 3d" => vec![2000, 2060],
        "seriale 4k" => vec![5000, 5045],
        "seriale hd" => vec![5000, 5040],
        "seriale sd" => vec![5000, 5030],
        "anime" | "desene" => vec![5000, 5070],
        "muzica" | "audio" => vec![3000],
        "jocuri pc" | "jocuri console" => vec![4000],
        "docs" => vec![7000],
        "xxx" => vec![6000],
        _ if low.contains("filme") && low.contains("4k") => vec![2000, 2045],
        _ if low.contains("filme") && (low.contains("hd") || low.contains("blu-ray")) => {
            vec![2000, 2040]
        }
        _ if low.contains("filme") => vec![2000],
        _ if low.contains("seriale") && low.contains("4k") => vec![5000, 5045],
        _ if low.contains("seriale") && low.contains("hd") => vec![5000, 5040],
        _ if low.contains("seriale") => vec![5000],
        _ => Vec::new(),
    }
}

// ---- UNIT3D ----

fn parse_extra_u32(extra: &BTreeMap<String, String>, key: &str) -> Option<u32> {
    extra
        .get(key)
        .map(String::as_str)
        .map(str::trim)
        .and_then(|s| s.parse::<u32>().ok())
}

/// Translate Newznab category IDs (or direct native IDs < 100) into UNIT3D `categories[]` IDs.
pub fn unit3d_newznab_to_native(cats: &[u32], extra_params: &BTreeMap<String, String>) -> Vec<u32> {
    let cat_movie = parse_extra_u32(extra_params, "cat_movie").unwrap_or(1);
    let cat_tv = parse_extra_u32(extra_params, "cat_tv").unwrap_or(2);
    let cat_anime = parse_extra_u32(extra_params, "cat_anime");
    let cat_music = parse_extra_u32(extra_params, "cat_music");

    let mut out = Vec::new();
    for &c in cats {
        if c < 100 {
            push_unique(&mut out, c);
            continue;
        }
        match c {
            5070 => {
                if let Some(a) = cat_anime {
                    push_unique(&mut out, a);
                } else {
                    push_unique(&mut out, cat_tv);
                }
            }
            2000..=2999 => push_unique(&mut out, cat_movie),
            5000..=5999 => push_unique(&mut out, cat_tv),
            3000..=3999 => {
                if let Some(m) = cat_music {
                    push_unique(&mut out, m);
                }
            }
            _ => {}
        }
    }
    out
}

/// Translate UNIT3D `category` name / `category_id` back to Newznab categories.
pub fn unit3d_native_to_newznab(
    cat_name: Option<&str>,
    cat_id: Option<u64>,
    extra_params: &BTreeMap<String, String>,
) -> Vec<u32> {
    if let Some(name) = cat_name.map(str::trim).filter(|s| !s.is_empty()) {
        let low = name.to_ascii_lowercase();
        if low.contains("anime") {
            return vec![5000, 5070];
        }
        if low.contains("tv") || low.contains("series") || low.contains("episode") {
            return vec![5000];
        }
        if low.contains("movie") || low.contains("film") {
            return vec![2000];
        }
        if low.contains("music") || low.contains("audio") {
            return vec![3000];
        }
    }
    if let Some(id) = cat_id.and_then(|v| u32::try_from(v).ok()) {
        let cat_movie = parse_extra_u32(extra_params, "cat_movie").unwrap_or(1);
        let cat_tv = parse_extra_u32(extra_params, "cat_tv").unwrap_or(2);
        let cat_anime = parse_extra_u32(extra_params, "cat_anime");
        if Some(id) == cat_anime {
            return vec![5000, 5070];
        }
        if id == cat_movie {
            return vec![2000];
        }
        if id == cat_tv {
            return vec![5000];
        }
    }
    Vec::new()
}

// ---- AvistaZ ----

/// Translate Newznab category IDs + optional `MediaKind` into AvistaZ `type` param (`1`=Movie, `2`=TV, `3`=Music).
/// Returns `None` if both Movies and TV are requested so AvistaZ searches both.
pub fn avistaz_newznab_to_type(cats: &[u32], kind: Option<MediaKind>) -> Option<&'static str> {
    let has_movie = kind == Some(MediaKind::Movie)
        || cats.iter().any(|&c| (2000..=2999).contains(&c) || c == 1);
    let has_tv = kind == Some(MediaKind::Tv)
        || cats.iter().any(|&c| (5000..=5999).contains(&c) || c == 2);
    let has_music = kind == Some(MediaKind::Music)
        || cats.iter().any(|&c| (3000..=3999).contains(&c) || c == 3);

    match (has_movie, has_tv, has_music) {
        (true, false, false) => Some("1"),
        (false, true, false) => Some("2"),
        (false, false, true) => Some("3"),
        _ => None,
    }
}

/// Translate AvistaZ `item["type"]` string into Newznab category IDs.
pub fn avistaz_type_to_newznab(raw_type: &str) -> Vec<u32> {
    let low = raw_type.trim().to_ascii_lowercase();
    match low.as_str() {
        "movie" | "movies" | "1" => vec![2000],
        "tv-show" | "tv show" | "tv" | "2" => vec![5000],
        "music" | "audio" | "3" => vec![3000],
        _ => Vec::new(),
    }
}

// ---- Gazelle ----

/// Translate Newznab category IDs into Gazelle `filter_cat[N]` IDs (`1`=Music, `2`=Apps, `3`=E-Books, `4`=Audiobooks).
pub fn gazelle_newznab_to_filter_cats(
    cats: &[u32],
    extra_params: &BTreeMap<String, String>,
) -> Vec<u32> {
    let music_id = parse_extra_u32(extra_params, "cat_music").unwrap_or(1);
    let apps_id = parse_extra_u32(extra_params, "cat_apps").unwrap_or(2);
    let ebooks_id = parse_extra_u32(extra_params, "cat_ebooks").unwrap_or(3);
    let audiobooks_id = parse_extra_u32(extra_params, "cat_audiobooks").unwrap_or(4);
    let games_id = parse_extra_u32(extra_params, "cat_games");

    let mut out = Vec::new();
    for &c in cats {
        if c < 100 {
            push_unique(&mut out, c);
            continue;
        }
        match c {
            3030 => push_unique(&mut out, audiobooks_id),
            3000..=3999 => push_unique(&mut out, music_id),
            4050 => {
                if let Some(g) = games_id {
                    push_unique(&mut out, g);
                } else {
                    push_unique(&mut out, apps_id);
                }
            }
            4000..=4999 => push_unique(&mut out, apps_id),
            7000..=7999 => push_unique(&mut out, ebooks_id),
            _ => {}
        }
    }
    out
}

/// Translate Gazelle `group.category` string into Newznab category IDs, falling back to `fallback`.
pub fn gazelle_category_to_newznab(raw_cat: Option<&str>, fallback: &[u32]) -> Vec<u32> {
    if let Some(cat) = raw_cat.map(str::trim).filter(|s| !s.is_empty()) {
        let low = cat.to_ascii_lowercase();
        match low.as_str() {
            "music" => return vec![3000],
            "applications" | "apps" => return vec![4000],
            "e-books" | "ebooks" => return vec![7000],
            "audiobooks" => return vec![3030],
            "games" => return vec![4050],
            "comics" => return vec![7030],
            "movies" => return vec![2000],
            "tv" => return vec![5000],
            _ => {}
        }
    }
    fallback.to_vec()
}

// ---- BeyondHD ----

/// Translate `MediaKind` or Newznab categories into BeyondHD `categories` parameter (`"Movies"` / `"TV"`).
pub fn bhd_categories_param(kind: Option<MediaKind>, cats: &[u32]) -> Option<String> {
    match kind {
        Some(MediaKind::Movie) => return Some("Movies".to_string()),
        Some(MediaKind::Tv) => return Some("TV".to_string()),
        _ => {}
    }
    let has_movie = cats.iter().any(|&c| (2000..=2999).contains(&c));
    let has_tv = cats.iter().any(|&c| (5000..=5999).contains(&c));
    match (has_movie, has_tv) {
        (true, false) => Some("Movies".to_string()),
        (false, true) => Some("TV".to_string()),
        (true, true) => Some("Movies,TV".to_string()),
        (false, false) => None,
    }
}

/// Translate BeyondHD response `category` string into Newznab category IDs.
pub fn bhd_native_to_newznab(raw_cat: &str) -> Vec<u32> {
    let low = raw_cat.trim().to_ascii_lowercase();
    match low.as_str() {
        "movies" | "movie" => vec![2000],
        "tv" | "tv shows" => vec![5000],
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hdbits_category_roundtrip() {
        assert_eq!(hdbits_newznab_to_native(&[2000]), vec![1]);
        assert_eq!(hdbits_newznab_to_native(&[5000]), vec![2]);
        assert_eq!(hdbits_newznab_to_native(&[2000, 5000]), vec![1, 2]);
        assert_eq!(hdbits_newznab_to_native(&[2080]), vec![1, 3]);
        assert_eq!(hdbits_newznab_to_native(&[5060]), vec![5]);
        assert_eq!(hdbits_newznab_to_native(&[3]), vec![3]);
        assert_eq!(
            hdbits_native_to_newznab(Some(1), None, "Movie.2024.2160p.UHD.BluRay"),
            vec![2000, 2045]
        );
        assert_eq!(
            hdbits_native_to_newznab(Some(2), None, "Show.S01E01.1080p"),
            vec![5000]
        );
    }

    #[test]
    fn filelist_category_roundtrip() {
        assert_eq!(
            filelist_newznab_to_native(&[2000]),
            vec![1, 4, 6, 19, 20, 25, 26, 28]
        );
        assert_eq!(filelist_newznab_to_native(&[5000]), vec![21, 23, 27]);
        assert_eq!(filelist_newznab_to_native(&[5070]), vec![24]);
        assert_eq!(filelist_native_to_newznab("Filme 4K"), vec![2000, 2045]);
        assert_eq!(filelist_native_to_newznab("Seriale HD"), vec![5000, 5040]);
        assert_eq!(filelist_native_to_newznab("Anime"), vec![5000, 5070]);
    }

    #[test]
    fn unit3d_avistaz_gazelle_and_bhd_categories_translate_cleanly() {
        let mut extra = BTreeMap::new();
        extra.insert("cat_movie".into(), "10".into());
        extra.insert("cat_tv".into(), "20".into());
        assert_eq!(unit3d_newznab_to_native(&[2000, 5000], &extra), vec![10, 20]);
        assert_eq!(
            unit3d_native_to_newznab(Some("Movies"), Some(10), &extra),
            vec![2000]
        );

        assert_eq!(avistaz_newznab_to_type(&[2000], None), Some("1"));
        assert_eq!(avistaz_newznab_to_type(&[5000], None), Some("2"));
        assert_eq!(avistaz_newznab_to_type(&[2000, 5000], None), None);
        assert_eq!(avistaz_type_to_newznab("TV-Show"), vec![5000]);

        assert_eq!(
            gazelle_newznab_to_filter_cats(&[3000, 3030, 7000], &BTreeMap::new()),
            vec![1, 4, 3]
        );
        assert_eq!(
            gazelle_category_to_newznab(Some("Music"), &[]),
            vec![3000]
        );

        assert_eq!(
            bhd_categories_param(None, &[2000]),
            Some("Movies".to_string())
        );
        assert_eq!(bhd_categories_param(None, &[5000]), Some("TV".to_string()));
        assert_eq!(bhd_native_to_newznab("Movies"), vec![2000]);
    }
}
