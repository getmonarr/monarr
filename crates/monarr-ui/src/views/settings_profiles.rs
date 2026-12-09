use crate::api::{
    api_delete, api_get, api_post, api_put, arr_field, b_field, copy_to_clipboard, f_field,
    fmt_fixed1, format_local_time_parts, i_field, s_field, spawn_mutation, url_encode,
};
use crate::components::dom as sk;
use crate::json_lite::{json, Map, Value};
use crate::state::AppState;
use leptos::prelude::*;
use std::collections::{BTreeMap, BTreeSet};
use wasm_bindgen_futures::spawn_local;

#[inline(never)]
fn sig_str(s: &str) -> RwSignal<String> {
    RwSignal::new(s.to_string())
}

#[inline(never)]
fn sig_str_owned(s: String) -> RwSignal<String> {
    RwSignal::new(s)
}

#[inline(never)]
fn sig_bool(v: bool) -> RwSignal<bool> {
    RwSignal::new(v)
}

#[inline(never)]
fn sig_vals() -> RwSignal<Vec<Value>> {
    RwSignal::new(Vec::new())
}

#[inline(never)]
fn sig_null() -> RwSignal<Value> {
    RwSignal::new(Value::Null)
}

#[inline(never)]
fn j_obj(pairs: &[(&str, Value)]) -> Value {
    let mut m = Map::with_capacity(pairs.len());
    for (k, v) in pairs {
        m.insert((*k).to_string(), v.clone());
    }
    Value::Object(m)
}

#[inline(never)]
fn j_s(s: String) -> Value {
    Value::String(s)
}

#[inline(never)]
fn j_b(b: bool) -> Value {
    Value::Bool(b)
}

#[derive(Clone, Copy)]
struct QualityMeta {
    serde_key: &'static str,
    title: &'static str,
    sonarr_id: u32,
    radarr_id: u32,
    res_label: &'static str,
}

const QUALITIES: &[QualityMeta] = &[
    QualityMeta {
        serde_key: "unknown",
        title: "Unknown",
        sonarr_id: 0,
        radarr_id: 0,
        res_label: "0p",
    },
    QualityMeta {
        serde_key: "workprint",
        title: "WORKPRINT",
        sonarr_id: 1,
        radarr_id: 24,
        res_label: "CAM",
    },
    QualityMeta {
        serde_key: "cam",
        title: "CAM",
        sonarr_id: 1,
        radarr_id: 25,
        res_label: "CAM",
    },
    QualityMeta {
        serde_key: "telesync",
        title: "TELESYNC",
        sonarr_id: 1,
        radarr_id: 26,
        res_label: "TS",
    },
    QualityMeta {
        serde_key: "telecine",
        title: "TELECINE",
        sonarr_id: 1,
        radarr_id: 27,
        res_label: "TC",
    },
    QualityMeta {
        serde_key: "dvdscr",
        title: "DVDSCR",
        sonarr_id: 2,
        radarr_id: 28,
        res_label: "480p",
    },
    QualityMeta {
        serde_key: "regional",
        title: "REGIONAL",
        sonarr_id: 2,
        radarr_id: 29,
        res_label: "480p",
    },
    QualityMeta {
        serde_key: "sdtv",
        title: "SDTV",
        sonarr_id: 1,
        radarr_id: 1,
        res_label: "480p",
    },
    QualityMeta {
        serde_key: "dvd",
        title: "DVD",
        sonarr_id: 2,
        radarr_id: 2,
        res_label: "480p",
    },
    QualityMeta {
        serde_key: "dvdr",
        title: "DVD-R",
        sonarr_id: 2,
        radarr_id: 23,
        res_label: "480p",
    },
    QualityMeta {
        serde_key: "bluray480p",
        title: "Bluray-480p",
        sonarr_id: 13,
        radarr_id: 20,
        res_label: "480p",
    },
    QualityMeta {
        serde_key: "bluray576p",
        title: "Bluray-576p",
        sonarr_id: 22,
        radarr_id: 21,
        res_label: "576p",
    },
    QualityMeta {
        serde_key: "webrip480p",
        title: "WEBRip-480p",
        sonarr_id: 12,
        radarr_id: 12,
        res_label: "480p",
    },
    QualityMeta {
        serde_key: "webdl480p",
        title: "WEBDL-480p",
        sonarr_id: 8,
        radarr_id: 8,
        res_label: "480p",
    },
    QualityMeta {
        serde_key: "hdtv720p",
        title: "HDTV-720p",
        sonarr_id: 4,
        radarr_id: 4,
        res_label: "720p",
    },
    QualityMeta {
        serde_key: "webrip720p",
        title: "WEBRip-720p",
        sonarr_id: 14,
        radarr_id: 14,
        res_label: "720p",
    },
    QualityMeta {
        serde_key: "webdl720p",
        title: "WEBDL-720p",
        sonarr_id: 5,
        radarr_id: 5,
        res_label: "720p",
    },
    QualityMeta {
        serde_key: "bluray720p",
        title: "Bluray-720p",
        sonarr_id: 6,
        radarr_id: 6,
        res_label: "720p",
    },
    QualityMeta {
        serde_key: "hdtv1080p",
        title: "HDTV-1080p",
        sonarr_id: 9,
        radarr_id: 9,
        res_label: "1080p",
    },
    QualityMeta {
        serde_key: "raw_hd",
        title: "Raw-HD",
        sonarr_id: 10,
        radarr_id: 10,
        res_label: "1080p",
    },
    QualityMeta {
        serde_key: "webrip1080p",
        title: "WEBRip-1080p",
        sonarr_id: 15,
        radarr_id: 15,
        res_label: "1080p",
    },
    QualityMeta {
        serde_key: "webdl1080p",
        title: "WEBDL-1080p",
        sonarr_id: 3,
        radarr_id: 3,
        res_label: "1080p",
    },
    QualityMeta {
        serde_key: "bluray1080p",
        title: "Bluray-1080p",
        sonarr_id: 7,
        radarr_id: 7,
        res_label: "1080p",
    },
    QualityMeta {
        serde_key: "remux1080p",
        title: "Remux-1080p",
        sonarr_id: 20,
        radarr_id: 30,
        res_label: "1080p",
    },
    QualityMeta {
        serde_key: "br_disk",
        title: "BR-DISK",
        sonarr_id: 7,
        radarr_id: 22,
        res_label: "1080p",
    },
    QualityMeta {
        serde_key: "hdtv2160p",
        title: "HDTV-2160p",
        sonarr_id: 16,
        radarr_id: 16,
        res_label: "2160p",
    },
    QualityMeta {
        serde_key: "webrip2160p",
        title: "WEBRip-2160p",
        sonarr_id: 17,
        radarr_id: 17,
        res_label: "2160p",
    },
    QualityMeta {
        serde_key: "webdl2160p",
        title: "WEBDL-2160p",
        sonarr_id: 18,
        radarr_id: 18,
        res_label: "2160p",
    },
    QualityMeta {
        serde_key: "bluray2160p",
        title: "Bluray-2160p",
        sonarr_id: 19,
        radarr_id: 19,
        res_label: "2160p",
    },
    QualityMeta {
        serde_key: "remux2160p",
        title: "Remux-2160p",
        sonarr_id: 21,
        radarr_id: 31,
        res_label: "2160p",
    },
];

const LANGUAGES: &[(&str, &str)] = &[
    ("any", "Any"),
    ("original", "Original"),
    ("english", "English"),
    ("multi", "Multi"),
    ("french", "French"),
    ("spanish", "Spanish"),
    ("spanish_latino", "Spanish (Latino)"),
    ("german", "German"),
    ("italian", "Italian"),
    ("japanese", "Japanese"),
    ("korean", "Korean"),
    ("chinese", "Chinese"),
    ("portuguese", "Portuguese"),
    ("portuguese_brazil", "Portuguese (Brazil)"),
    ("russian", "Russian"),
    ("dutch", "Dutch"),
    ("danish", "Danish"),
    ("swedish", "Swedish"),
    ("norwegian", "Norwegian"),
    ("finnish", "Finnish"),
    ("polish", "Polish"),
    ("czech", "Czech"),
    ("hungarian", "Hungarian"),
    ("turkish", "Turkish"),
    ("greek", "Greek"),
    ("arabic", "Arabic"),
    ("hebrew", "Hebrew"),
    ("hindi", "Hindi"),
    ("thai", "Thai"),
    ("vietnamese", "Vietnamese"),
    ("indonesian", "Indonesian"),
    ("ukrainian", "Ukrainian"),
    ("romanian", "Romanian"),
    ("bulgarian", "Bulgarian"),
    ("croatian", "Croatian"),
    ("serbian", "Serbian"),
    ("slovak", "Slovak"),
    ("icelandic", "Icelandic"),
    ("catalan", "Catalan"),
    ("unknown", "Unknown"),
];

const CF_SPEC_KINDS: &[(&str, &str)] = &[
    ("release_title", "Release Title (Regex)"),
    ("release_group", "Release Group (Regex)"),
    ("edition", "Edition (Regex)"),
    ("source", "Source"),
    ("resolution", "Resolution"),
    ("quality_modifier", "Quality Modifier"),
    ("language", "Language"),
    ("indexer_flag", "Indexer Flag"),
    ("size", "Size (GB)"),
    ("release_type", "Release Type"),
    ("year", "Year Range"),
];

const QUALITY_SOURCES: &[(&str, &str)] = &[
    ("web", "WEB-DL"),
    ("web_rip", "WEBRip"),
    ("bluray", "BluRay"),
    ("bluray_raw", "BluRay Raw / Remux"),
    ("television", "HDTV / Television"),
    ("television_raw", "Television Raw"),
    ("dvd", "DVD"),
    ("cam", "CAM"),
    ("telesync", "Telesync"),
    ("telecine", "Telecine"),
    ("workprint", "Workprint"),
    ("unknown", "Unknown"),
];

const QUALITY_RESOLUTIONS: &[(&str, &str)] = &[
    ("2160", "2160p (4K UHD)"),
    ("1080", "1080p (FHD)"),
    ("720", "720p (HD)"),
    ("576", "576p (PAL)"),
    ("480", "480p (SD)"),
    ("0", "Unknown"),
];

const QUALITY_MODIFIERS: &[(&str, &str)] = &[
    ("remux", "REMUX"),
    ("br_disk", "BR-DISK"),
    ("raw_hd", "Raw-HD"),
    ("screener", "Screener"),
    ("regional", "Regional"),
    ("none", "None"),
];

const INDEXER_FLAGS: &[(&str, &str)] = &[
    ("1", "Freeleech"),
    ("2", "Halfleech (50%)"),
    ("128", "Freeleech (75%)"),
    ("256", "Freeleech (25%)"),
    ("4", "Double Upload"),
    ("32", "Internal / HDB Internal"),
    ("64", "Scene"),
    ("8", "PTP Golden"),
    ("16", "PTP Approved"),
    ("2048", "Nuked"),
];

const RELEASE_TYPES: &[(&str, &str)] = &[
    ("single_episode", "Single Episode"),
    ("multi_episode", "Multi Episode"),
    ("season_pack", "Season Pack"),
    ("multi_season_pack", "Multi-Season Pack"),
    ("unknown", "Unknown"),
];

const COLON_MODES: &[(&str, &str)] = &[
    ("smart", "Smart Replacement"),
    ("delete", "Delete"),
    ("dash", "Dash (-)"),
    ("space_dash", "Space Dash ( -)"),
    ("space_dash_space", "Space Dash Space ( - )"),
    ("custom", "Custom"),
];

const MULTI_EP_STYLES: &[(&str, &str)] = &[
    ("prefixed_range", "Prefixed Range (S01E01-E03)"),
    ("extend", "Extend (S01E01-03)"),
    ("duplicate", "Duplicate (S01E01-S01E03)"),
    ("repeat", "Repeat (S01E01S01E02)"),
    ("scene", "Scene (S01E01-E02)"),
    ("range", "Range (S01E01-03)"),
];

const SONARR_TOKENS: &[&str] = &[
    "{Series Title}",
    "{Series TitleYear}",
    "{Series CleanTitle}",
    "{Series TitleThe}",
    "{Series Year}",
    "S{season:00}E{episode:00}",
    "{season:00}",
    "{episode:00}",
    "{absolute:000}",
    "{Episode Title}",
    "{Episode CleanTitle}",
    "{Air-Date}",
    "{Quality Full}",
    "{Quality Title}",
    "{Release Group}",
    "{Custom Formats}",
    "{MediaInfo VideoCodec}",
    "{MediaInfo AudioCodec}",
    "{MediaInfo AudioChannels}",
    "{MediaInfo VideoDynamicRange}",
    "{TvdbId}",
    "{TmdbId}",
    "{ImdbId}",
];

const RADARR_TOKENS: &[&str] = &[
    "{Movie Title}",
    "{Movie CleanTitle}",
    "{Movie TitleThe}",
    "{Movie OriginalTitle}",
    "{Release Year}",
    "{{edition-{Edition Tags}}}",
    "{Quality Full}",
    "{Quality Title}",
    "{Release Group}",
    "{Custom Formats}",
    "{MediaInfo VideoCodec}",
    "{MediaInfo AudioCodec}",
    "{MediaInfo AudioChannels}",
    "{MediaInfo VideoDynamicRange}",
    "{Movie Certification}",
    "{Movie Collection}",
    "{TmdbId}",
    "{ImdbId}",
];

const IMPORT_PROVIDERS: &[(&str, &str)] = &[
    ("trakt", "Trakt"),
    ("tmdb", "TMDB"),
    ("imdb", "IMDb List"),
    ("mdblist", "MDBList"),
    ("plex_watchlist", "Plex Watchlist"),
    ("rss", "RSS Feed"),
    ("stevenlu", "StevenLu"),
];

const MONITOR_MODES: &[(&str, &str)] = &[
    ("all", "All Episodes / Item"),
    ("future", "Future Episodes"),
    ("missing", "Missing Only"),
    ("none", "Unmonitored"),
];

const SUB_SECTIONS: &[(&str, &str)] = &[
    ("quality", "Quality Profiles"),
    ("cf", "Custom Formats"),
    ("rules", "Definitions & Rules"),
    ("naming", "Media Naming"),
    ("lists", "Import Lists"),
];

fn pair_opts(slice: &[(&str, &str)]) -> Vec<(String, String)> {
    slice
        .iter()
        .map(|&(k, l)| (k.to_string(), l.to_string()))
        .collect()
}

fn lookup_quality_by_key(raw: &str) -> Option<&'static QualityMeta> {
    let norm = raw.trim().to_ascii_lowercase().replace([' ', '-', '_'], "");
    QUALITIES.iter().find(|q| {
        q.serde_key.replace('_', "") == norm
            || q.title.to_ascii_lowercase().replace([' ', '-'], "") == norm
    })
}

fn lookup_quality_by_id(kind: &str, id: u32) -> Option<&'static QualityMeta> {
    let is_mv = kind == "movie";
    QUALITIES.iter().find(|q| {
        if is_mv {
            q.radarr_id == id
        } else {
            q.sonarr_id == id
        }
    })
}

fn quality_id_for(kind: &str, serde_key: &str) -> u32 {
    lookup_quality_by_key(serde_key)
        .map(|q| {
            if kind == "movie" {
                q.radarr_id
            } else {
                q.sonarr_id
            }
        })
        .unwrap_or(0)
}

fn normalize_lang_key(raw: &str) -> String {
    let norm = raw
        .trim()
        .to_ascii_lowercase()
        .replace(['_', '-', ' ', '(', ')'], "");
    for &(k, lbl) in LANGUAGES {
        if k.replace('_', "") == norm
            || lbl.to_ascii_lowercase().replace([' ', '(', ')'], "") == norm
        {
            return k.to_string();
        }
    }
    "any".to_string()
}

fn extract_lang_key(pj: &Value) -> String {
    match pj.get("language") {
        Some(Value::String(s)) => normalize_lang_key(s),
        Some(Value::Object(obj)) => {
            if let Some(name) = obj.get("name").and_then(Value::as_str) {
                normalize_lang_key(name)
            } else if let Some(id) = obj.get("id").and_then(Value::as_i64) {
                match id {
                    -2 => "original",
                    -1 => "any",
                    1 => "english",
                    2 => "french",
                    3 => "spanish",
                    4 => "german",
                    5 => "italian",
                    6 => "danish",
                    7 => "dutch",
                    8 => "japanese",
                    10 => "chinese",
                    11 => "russian",
                    12 => "polish",
                    18 => "portuguese",
                    21 => "korean",
                    _ => "any",
                }
                .to_string()
            } else {
                "any".to_string()
            }
        }
        _ => "any".to_string(),
    }
}

#[derive(Clone, Debug)]
struct QpItemRow {
    id: u32,
    name: RwSignal<String>,
    quality: Option<String>,
    items: Vec<String>,
    allowed: RwSignal<bool>,
    selected: RwSignal<bool>,
    min_size: Option<f64>,
    max_size: Option<f64>,
    preferred_size: Option<f64>,
}

impl QpItemRow {
    fn new_single(kind: &str, key: &str, allowed: bool) -> Self {
        let meta = lookup_quality_by_key(key);
        let title = meta
            .map(|m| m.title.to_string())
            .unwrap_or_else(|| key.to_string());
        Self {
            id: quality_id_for(kind, key),
            name: sig_str_owned(title),
            quality: Some(key.to_string()),
            items: Vec::new(),
            allowed: sig_bool(allowed),
            selected: sig_bool(false),
            min_size: None,
            max_size: None,
            preferred_size: None,
        }
    }

    fn new_group(id: u32, name: String, keys: Vec<String>, allowed: bool) -> Self {
        Self {
            id,
            name: sig_str_owned(name),
            quality: None,
            items: keys,
            allowed: sig_bool(allowed),
            selected: sig_bool(false),
            min_size: None,
            max_size: None,
            preferred_size: None,
        }
    }

    fn is_group(&self) -> bool {
        self.quality.is_none() || !self.items.is_empty()
    }

    fn display_name_untracked(&self) -> String {
        let n = self.name.get_untracked();
        if !n.trim().is_empty() {
            return n;
        }
        if let Some(ref q) = self.quality {
            return lookup_quality_by_key(q)
                .map(|m| m.title.to_string())
                .unwrap_or_else(|| q.clone());
        }
        if !self.items.is_empty() {
            return crate::api::fmt_pre("Group ", &(self.id));
        }
        crate::api::fmt_pre("Item ", &(self.id))
    }

    fn display_name_tracked(&self) -> String {
        let n = self.name.get();
        if !n.trim().is_empty() {
            return n;
        }
        if let Some(ref q) = self.quality {
            return lookup_quality_by_key(q)
                .map(|m| m.title.to_string())
                .unwrap_or_else(|| q.clone());
        }
        if !self.items.is_empty() {
            return crate::api::fmt_pre("Group ", &(self.id));
        }
        crate::api::fmt_pre("Item ", &(self.id))
    }

    fn matches_cutoff(&self, kind: &str, cutoff_id: u32) -> bool {
        if cutoff_id == 0 {
            return false;
        }
        if self.id == cutoff_id {
            return true;
        }
        if let Some(ref q) = self.quality {
            if quality_id_for(kind, q) == cutoff_id {
                return true;
            }
        }
        self.items
            .iter()
            .any(|q| quality_id_for(kind, q) == cutoff_id)
    }

    fn to_json(&self) -> Value {
        let n = self.name.get_untracked();
        json!({
            "id": self.id,
            "name": if n.trim().is_empty() { Value::Null } else { Value::String(n) },
            "quality": self.quality,
            "items": self.items,
            "allowed": self.allowed.get_untracked(),
            "min_size": self.min_size,
            "max_size": self.max_size,
            "preferred_size": self.preferred_size,
        })
    }
}

fn default_qp_items(kind: &str) -> Vec<QpItemRow> {
    let gs = |keys: &[&str]| keys.iter().map(|s| (*s).to_string()).collect::<Vec<_>>();
    vec![
        QpItemRow::new_single(kind, "sdtv", false),
        QpItemRow::new_single(kind, "dvd", false),
        QpItemRow::new_single(kind, "hdtv720p", true),
        QpItemRow::new_group(
            1000,
            "WEB 720p".into(),
            gs(&["webrip720p", "webdl720p"]),
            true,
        ),
        QpItemRow::new_single(kind, "bluray720p", true),
        QpItemRow::new_single(kind, "hdtv1080p", true),
        QpItemRow::new_group(
            1001,
            "WEB 1080p".into(),
            gs(&["webrip1080p", "webdl1080p"]),
            true,
        ),
        QpItemRow::new_single(kind, "bluray1080p", true),
        QpItemRow::new_single(kind, "remux1080p", true),
        QpItemRow::new_group(
            1002,
            "WEB 2160p".into(),
            gs(&["webrip2160p", "webdl2160p"]),
            true,
        ),
        QpItemRow::new_single(kind, "bluray2160p", true),
        QpItemRow::new_single(kind, "remux2160p", true),
    ]
}

fn parse_qp_items(pj: &Value, kind: &str) -> Vec<QpItemRow> {
    let mut out = Vec::new();
    for ri in arr_field(pj, &["items"]) {
        let allowed = b_field(ri, &["allowed"]);
        let raw_id = i_field(ri, &["id"]).max(0) as u32;
        let raw_name = s_field(ri, &["name"]).to_string();
        let single_key = match ri.get("quality") {
            Some(Value::String(s)) => lookup_quality_by_key(s)
                .map(|m| m.serde_key.to_string())
                .or_else(|| Some(s.clone())),
            Some(Value::Object(obj)) => obj
                .get("id")
                .and_then(Value::as_u64)
                .and_then(|n| lookup_quality_by_id(kind, n as u32))
                .or_else(|| {
                    obj.get("name")
                        .and_then(Value::as_str)
                        .and_then(lookup_quality_by_key)
                })
                .map(|m| m.serde_key.to_string()),
            _ => None,
        };
        let mut group_keys = Vec::new();
        for sub in arr_field(ri, &["items"]) {
            if let Some(s) = sub.as_str() {
                if let Some(m) = lookup_quality_by_key(s) {
                    group_keys.push(m.serde_key.to_string());
                }
            } else if let Some(qid) = sub.pointer("/quality/id").and_then(Value::as_u64) {
                if let Some(m) = lookup_quality_by_id(kind, qid as u32) {
                    group_keys.push(m.serde_key.to_string());
                }
            }
        }
        let eff_id = if raw_id > 0 {
            raw_id
        } else if let Some(ref k) = single_key {
            quality_id_for(kind, k)
        } else {
            1000 + out.len() as u32
        };
        let eff_name = if !raw_name.trim().is_empty() {
            raw_name
        } else if let Some(ref k) = single_key {
            lookup_quality_by_key(k)
                .map(|m| m.title.to_string())
                .unwrap_or_else(|| k.clone())
        } else {
            crate::api::fmt_pre("Group ", &(eff_id))
        };
        if single_key.is_some() || !group_keys.is_empty() {
            out.push(QpItemRow {
                id: eff_id,
                name: sig_str_owned(eff_name),
                quality: single_key,
                items: group_keys,
                allowed: sig_bool(allowed),
                selected: sig_bool(false),
                min_size: ri.get("min_size").and_then(Value::as_f64),
                max_size: ri.get("max_size").and_then(Value::as_f64),
                preferred_size: ri.get("preferred_size").and_then(Value::as_f64),
            });
        }
    }
    if out.is_empty() {
        default_qp_items(kind)
    } else {
        out
    }
}

fn resolve_cutoff_id(pj: &Value, items: &[QpItemRow]) -> u32 {
    if let Some(cid) = pj.get("cutoff_id").and_then(Value::as_u64) {
        if cid > 0 {
            return cid as u32;
        }
    }
    if let Some(cv) = pj.get("cutoff") {
        if let Some(cid) = cv.as_u64() {
            if cid > 0 {
                return cid as u32;
            }
        } else if let Some(cs) = cv.as_str() {
            let needle = cs.trim();
            if let Ok(n) = needle.parse::<u32>() {
                return n;
            }
            if let Some(found) = items.iter().find(|it| {
                it.display_name_untracked().eq_ignore_ascii_case(needle)
                    || it.items.iter().any(|q| {
                        lookup_quality_by_key(q)
                            .is_some_and(|m| m.title.eq_ignore_ascii_case(needle))
                    })
            }) {
                return found.id;
            }
        }
    }
    items
        .iter()
        .rev()
        .find(|it| it.allowed.get_untracked())
        .or_else(|| items.last())
        .map(|it| it.id)
        .unwrap_or(0)
}

fn resolve_cutoff_label(row: &Value, pj: &Value, kind: &str, items: &[QpItemRow]) -> String {
    let explicit = s_field(row, &["cutoff"]).trim();
    if !explicit.is_empty() && explicit.parse::<u64>().is_err() {
        return explicit.to_string();
    }
    let cutoff_id = resolve_cutoff_id(pj, items);
    if cutoff_id > 0 {
        for it in items {
            if it.id == cutoff_id {
                return it.display_name_untracked();
            }
            if let Some(ref q) = it.quality {
                if quality_id_for(kind, q) == cutoff_id {
                    return it.display_name_untracked();
                }
            }
            for gq in &it.items {
                if quality_id_for(kind, gq) == cutoff_id {
                    return lookup_quality_by_key(gq)
                        .map(|m| crate::api::sbuf!(m.title, " (", it.display_name_untracked(), ")"))
                        .unwrap_or_else(|| it.display_name_untracked());
                }
            }
        }
        if let Some(meta) = lookup_quality_by_id(kind, cutoff_id) {
            return meta.title.to_string();
        }
    }
    items
        .iter()
        .rev()
        .find(|it| it.allowed.get_untracked())
        .map(QpItemRow::display_name_untracked)
        .unwrap_or_else(|| "Highest Allowed".to_string())
}

fn extract_format_scores(pj: &Value) -> BTreeMap<String, i32> {
    let mut out = BTreeMap::new();
    if let Some(obj) = pj
        .get("format_scores")
        .or_else(|| pj.get("formatScores"))
        .and_then(Value::as_object)
    {
        for (k, v) in obj {
            if let Some(n) = v.as_i64().and_then(|x| i32::try_from(x).ok()) {
                out.insert(k.clone(), n);
            }
        }
    }
    for fi in arr_field(pj, &["formatItems"]) {
        let score = i_field(fi, &["score"]) as i32;
        let name = s_field(fi, &["name"]);
        if !name.is_empty() {
            out.insert(name.to_string(), score);
        }
        let fid = i_field(fi, &["format"]);
        if fid > 0 {
            out.insert(fid.to_string(), score);
        }
    }
    out
}

fn cf_score_lookup(scores: &BTreeMap<String, i32>, cf: &Value) -> i32 {
    let cf_id = s_field(cf, &["id"]);
    let cf_name = s_field(cf, &["name"]);
    let trash_id = s_field(cf, &["trash_id"]);
    let inferred_tid = cf_id
        .strip_prefix("trash:movie:")
        .or_else(|| cf_id.strip_prefix("trash:tv:"))
        .unwrap_or(trash_id);
    if let Some(s) = scores.get(cf_id) {
        return *s;
    }
    if !trash_id.is_empty() {
        if let Some(s) = scores.get(trash_id) {
            return *s;
        }
    }
    if !inferred_tid.is_empty() {
        if let Some(s) = scores.get(inferred_tid) {
            return *s;
        }
    }
    if let Some(s) = scores.get(cf_name) {
        return *s;
    }
    cf.get("default_score")
        .or_else(|| cf.get("score"))
        .and_then(Value::as_i64)
        .and_then(|n| i32::try_from(n).ok())
        .unwrap_or(0)
}

#[derive(Clone, Copy)]
struct QpForm {
    open: RwSignal<bool>,
    id: RwSignal<String>,
    name: RwSignal<String>,
    kind: RwSignal<String>,
    source_app: RwSignal<Option<String>>,
    trash_id: RwSignal<Option<String>>,
    score_set: RwSignal<Option<String>>,
    managed_by: RwSignal<Option<String>>,
    upgrade_allowed: RwSignal<bool>,
    cutoff_id: RwSignal<u32>,
    min_format_score: RwSignal<String>,
    cutoff_format_score: RwSignal<String>,
    min_upgrade_format_score: RwSignal<String>,
    language: RwSignal<String>,
    items: RwSignal<Vec<QpItemRow>>,
    group_name_draft: RwSignal<String>,
    cf_scores: RwSignal<BTreeMap<String, RwSignal<String>>>,
    extra_scores: RwSignal<BTreeMap<String, i32>>,
    quality_definitions: RwSignal<Vec<Value>>,
    cf_search: RwSignal<String>,
    cf_filter: RwSignal<String>,
}

impl QpForm {
    fn new() -> Self {
        Self {
            open: sig_bool(false),
            id: sig_str(""),
            name: sig_str(""),
            kind: sig_str("tv"),
            source_app: RwSignal::new(None),
            trash_id: RwSignal::new(None),
            score_set: RwSignal::new(None),
            managed_by: RwSignal::new(None),
            upgrade_allowed: sig_bool(true),
            cutoff_id: RwSignal::new(1002),
            min_format_score: sig_str("0"),
            cutoff_format_score: sig_str("1800"),
            min_upgrade_format_score: sig_str("1"),
            language: sig_str("english"),
            items: RwSignal::new(Vec::new()),
            group_name_draft: sig_str(""),
            cf_scores: RwSignal::new(BTreeMap::new()),
            extra_scores: RwSignal::new(BTreeMap::new()),
            quality_definitions: RwSignal::new(Vec::new()),
            cf_search: sig_str(""),
            cf_filter: sig_str("all"),
        }
    }

    fn init_cf_scores(&self, cfs: &[Value], raw_scores: &BTreeMap<String, i32>) {
        let mut map = BTreeMap::new();
        let mut used = BTreeSet::new();
        for cf in cfs {
            let cid = s_field(cf, &["id"]).to_string();
            if cid.is_empty() {
                continue;
            }
            let sc = cf_score_lookup(raw_scores, cf);
            used.insert(cid.clone());
            map.insert(cid, RwSignal::new(sc.to_string()));
        }
        let mut extra = BTreeMap::new();
        for (k, &v) in raw_scores {
            if !used.contains(k) {
                extra.insert(k.clone(), v);
            }
        }
        self.cf_scores.set(map);
        self.extra_scores.set(extra);
    }

    fn open_blank(&self, kind: &str, cfs: &[Value]) {
        let items = default_qp_items(kind);
        let cut = quality_id_for(kind, "bluray2160p");
        self.id.set(String::new());
        self.name.set(String::new());
        self.kind.set(kind.to_string());
        self.source_app.set(None);
        self.trash_id.set(None);
        self.score_set.set(None);
        self.managed_by.set(Some("user".to_string()));
        self.upgrade_allowed.set(true);
        self.cutoff_id.set(if cut > 0 { cut } else { 1002 });
        self.min_format_score.set("0".to_string());
        self.cutoff_format_score.set("1800".to_string());
        self.min_upgrade_format_score.set("1".to_string());
        self.language.set("english".to_string());
        self.items.set(items);
        self.group_name_draft.set(String::new());
        self.quality_definitions.set(Vec::new());
        self.init_cf_scores(cfs, &BTreeMap::new());
        self.cf_search.set(String::new());
        self.cf_filter.set("all".to_string());
        self.open.set(true);
    }

    fn open_from_row(&self, row: &Value, fallback_kind: &str, clone_mode: bool, cfs: &[Value]) {
        let pj = row
            .get("profile_json")
            .filter(|v| v.is_object())
            .unwrap_or(row);
        let k_raw = s_field(row, &["kind"]);
        let kind = if k_raw.is_empty() {
            fallback_kind.to_string()
        } else {
            k_raw.to_string()
        };
        let orig_name = s_field(row, &["name"]);
        let items = parse_qp_items(pj, &kind);
        let cut = resolve_cutoff_id(pj, &items);
        let raw_scores = extract_format_scores(pj);

        self.id.set(if clone_mode {
            String::new()
        } else {
            s_field(row, &["id"]).to_string()
        });
        self.name.set(if clone_mode {
            crate::api::fmt_suf(&(orig_name), " (Copy)")
        } else {
            orig_name.to_string()
        });
        self.kind.set(kind);
        self.source_app.set(
            row.get("source_app")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
        );
        self.trash_id.set(if clone_mode {
            None
        } else {
            row.get("trash_id")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned)
        });
        self.score_set.set(
            row.get("score_set")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
        );
        self.managed_by.set(if clone_mode {
            Some("user".to_string())
        } else {
            row.get("managed_by")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned)
        });
        self.upgrade_allowed.set(
            pj.get("upgrade_allowed")
                .or_else(|| pj.get("upgradeAllowed"))
                .and_then(Value::as_bool)
                .unwrap_or(true),
        );
        self.cutoff_id.set(cut);
        self.min_format_score.set(
            pj.get("min_format_score")
                .or_else(|| pj.get("minFormatScore"))
                .or_else(|| pj.get("min_score"))
                .and_then(Value::as_i64)
                .unwrap_or(0)
                .to_string(),
        );
        self.cutoff_format_score.set(
            pj.get("cutoff_format_score")
                .or_else(|| pj.get("cutoffFormatScore"))
                .or_else(|| pj.get("cutoff_score"))
                .and_then(Value::as_i64)
                .unwrap_or(0)
                .to_string(),
        );
        self.min_upgrade_format_score.set(
            pj.get("min_upgrade_format_score")
                .or_else(|| pj.get("minUpgradeFormatScore"))
                .and_then(Value::as_i64)
                .unwrap_or(1)
                .to_string(),
        );
        self.language.set(extract_lang_key(pj));
        self.items.set(items);
        self.group_name_draft.set(String::new());
        self.quality_definitions
            .set(arr_field(pj, &["quality_definitions"]).to_vec());
        self.init_cf_scores(cfs, &raw_scores);
        self.cf_search.set(String::new());
        self.cf_filter.set("all".to_string());
        self.open.set(true);
    }

    fn build_payload(&self) -> Result<Value, String> {
        let name = self.name.get_untracked().trim().to_string();
        if name.is_empty() {
            return Err("Enter a quality profile name".to_string());
        }
        let kind = self.kind.get_untracked();
        let raw_id = self.id.get_untracked().trim().to_string();
        let eff_id = if raw_id.is_empty() {
            crate::api::sbuf!("monarr:", kind, ":", name.to_ascii_lowercase())
        } else {
            raw_id.clone()
        };
        let min_fs: i32 = self
            .min_format_score
            .get_untracked()
            .trim()
            .parse()
            .unwrap_or(0);
        let cut_fs: i32 = self
            .cutoff_format_score
            .get_untracked()
            .trim()
            .parse()
            .unwrap_or(0);
        let upg_fs: i32 = self
            .min_upgrade_format_score
            .get_untracked()
            .trim()
            .parse()
            .unwrap_or(1);

        let mut scores = self.extra_scores.get_untracked();
        for (cid, sig) in self.cf_scores.get_untracked() {
            let n: i32 = sig.get_untracked().trim().parse().unwrap_or(0);
            scores.insert(cid, n);
        }
        let items_json: Vec<Value> = self
            .items
            .get_untracked()
            .iter()
            .map(QpItemRow::to_json)
            .collect();
        let src_app = self.source_app.get_untracked();
        let pj = j_obj(&[
            ("id", j_s(eff_id)),
            ("name", j_s(name.to_string())),
            ("kind", j_s(kind.clone())),
            ("upgrade_allowed", j_b(self.upgrade_allowed.get_untracked())),
            ("cutoff_id", Value::from(self.cutoff_id.get_untracked())),
            ("items", Value::Array(items_json)),
            ("min_format_score", Value::from(min_fs)),
            ("cutoff_format_score", Value::from(cut_fs)),
            ("min_upgrade_format_score", Value::from(upg_fs)),
            (
                "format_scores",
                Value::Object(
                    scores
                        .into_iter()
                        .map(|(k, v)| (k, Value::from(v)))
                        .collect(),
                ),
            ),
            ("language", j_s(self.language.get_untracked())),
            (
                "source_app",
                src_app.clone().map(j_s).unwrap_or(Value::Null),
            ),
            (
                "quality_definitions",
                Value::Array(self.quality_definitions.get_untracked()),
            ),
        ]);
        let mut body = j_obj(&[
            ("name", j_s(name.to_string())),
            ("kind", j_s(kind)),
            ("profile_json", pj),
        ]);
        if let Some(o) = body.as_object_mut() {
            if !raw_id.is_empty() {
                o.insert("id".to_string(), json!(raw_id));
            }
            if let Some(sa) = src_app {
                o.insert("source_app".to_string(), json!(sa));
            }
            if let Some(tid) = self.trash_id.get_untracked() {
                o.insert("trash_id".to_string(), json!(tid));
            }
            if let Some(ss) = self.score_set.get_untracked() {
                o.insert("score_set".to_string(), json!(ss));
            }
            if let Some(mb) = self.managed_by.get_untracked() {
                o.insert("managed_by".to_string(), json!(mb));
            }
        }
        Ok(body)
    }
}

#[derive(Clone, Copy)]
struct CfSpecRow {
    name: RwSignal<String>,
    negate: RwSignal<bool>,
    required: RwSignal<bool>,
    kind: RwSignal<String>,
    pattern: RwSignal<String>,
    source: RwSignal<String>,
    resolution: RwSignal<String>,
    modifier: RwSignal<String>,
    language: RwSignal<String>,
    except_language: RwSignal<bool>,
    flag: RwSignal<String>,
    min_gb: RwSignal<String>,
    max_gb: RwSignal<String>,
    release_type: RwSignal<String>,
    year_min: RwSignal<String>,
    year_max: RwSignal<String>,
}

impl CfSpecRow {
    fn new_default() -> Self {
        Self {
            name: sig_str("Condition"),
            negate: sig_bool(false),
            required: sig_bool(false),
            kind: sig_str("release_title"),
            pattern: sig_str(""),
            source: sig_str("web"),
            resolution: sig_str("1080"),
            modifier: sig_str("remux"),
            language: sig_str("english"),
            except_language: sig_bool(false),
            flag: sig_str("1"),
            min_gb: sig_str("0"),
            max_gb: sig_str("100"),
            release_type: sig_str("season_pack"),
            year_min: sig_str("2000"),
            year_max: sig_str("2026"),
        }
    }

    fn from_value(v: &Value, is_movie: bool) -> Self {
        let s = Self::new_default();
        let name = s_field(v, &["name"]).trim();
        if !name.is_empty() {
            s.name.set(name.to_string());
        }
        s.negate.set(b_field(v, &["negate"]));
        s.required.set(b_field(v, &["required"]));

        if let Some(spec) = v.get("spec").and_then(Value::as_object) {
            let k = spec
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or("release_title");
            s.kind.set(k.to_string());
            match k {
                "release_title" | "release_group" | "edition" => {
                    s.pattern.set(
                        spec.get("pattern")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string(),
                    );
                }
                "source" => {
                    s.source.set(
                        spec.get("source")
                            .and_then(Value::as_str)
                            .unwrap_or("web")
                            .to_string(),
                    );
                }
                "resolution" => {
                    s.resolution.set(
                        spec.get("resolution")
                            .and_then(Value::as_u64)
                            .unwrap_or(1080)
                            .to_string(),
                    );
                }
                "quality_modifier" => {
                    s.modifier.set(
                        spec.get("modifier")
                            .and_then(Value::as_str)
                            .unwrap_or("remux")
                            .to_string(),
                    );
                }
                "language" => {
                    s.language.set(
                        spec.get("language")
                            .and_then(Value::as_str)
                            .map(normalize_lang_key)
                            .unwrap_or_else(|| "english".to_string()),
                    );
                    s.except_language.set(
                        spec.get("except_language")
                            .and_then(Value::as_bool)
                            .unwrap_or(false),
                    );
                }
                "indexer_flag" => {
                    s.flag.set(
                        spec.get("flag")
                            .and_then(Value::as_u64)
                            .unwrap_or(1)
                            .to_string(),
                    );
                }
                "size" => {
                    s.min_gb.set(
                        spec.get("min_gb")
                            .and_then(Value::as_f64)
                            .unwrap_or(0.0)
                            .to_string(),
                    );
                    s.max_gb.set(
                        spec.get("max_gb")
                            .and_then(Value::as_f64)
                            .unwrap_or(100.0)
                            .to_string(),
                    );
                }
                "release_type" => {
                    s.release_type.set(
                        spec.get("release_type")
                            .and_then(Value::as_str)
                            .unwrap_or("season_pack")
                            .to_string(),
                    );
                }
                "year" => {
                    s.year_min.set(
                        spec.get("min")
                            .and_then(Value::as_u64)
                            .unwrap_or(2000)
                            .to_string(),
                    );
                    s.year_max.set(
                        spec.get("max")
                            .and_then(Value::as_u64)
                            .unwrap_or(2026)
                            .to_string(),
                    );
                }
                _ => {}
            }
            return s;
        }

        let impl_raw = s_field(v, &["implementation", "implementationName"])
            .to_ascii_lowercase()
            .replace(' ', "");
        let fields = v.get("fields");
        let f_val = |key: &str| -> Option<&Value> {
            let f = fields?;
            if let Some(obj) = f.as_object() {
                return obj.get(key);
            }
            if let Some(arr) = f.as_array() {
                for item in arr {
                    if s_field(item, &["name"]).eq_ignore_ascii_case(key) {
                        return item.get("value");
                    }
                }
            }
            None
        };
        let f_str =
            |key: &str| -> String { f_val(key).and_then(Value::as_str).unwrap_or("").to_string() };
        match impl_raw.as_str() {
            "releasetitlespecification" | "releasetitle" => {
                s.kind.set("release_title".to_string());
                s.pattern.set(f_str("value"));
            }
            "releasegroupspecification" | "releasegroup" => {
                s.kind.set("release_group".to_string());
                s.pattern.set(f_str("value"));
            }
            "editionspecification" | "edition" => {
                s.kind.set("edition".to_string());
                s.pattern.set(f_str("value"));
            }
            "sourcespecification" | "source" => {
                s.kind.set("source".to_string());
                if let Some(n) = f_val("value").and_then(Value::as_u64) {
                    let src = if is_movie {
                        match n {
                            1 => "cam",
                            2 => "telesync",
                            3 => "telecine",
                            4 => "workprint",
                            5 => "dvd",
                            6 => "television",
                            7 => "web",
                            8 => "web_rip",
                            9 => "bluray",
                            _ => "unknown",
                        }
                    } else {
                        match n {
                            1 => "television",
                            2 => "television_raw",
                            3 => "web",
                            4 => "web_rip",
                            5 => "dvd",
                            6 => "bluray",
                            7 => "bluray_raw",
                            8 => "workprint",
                            9 => "cam",
                            10 => "telesync",
                            11 => "telecine",
                            _ => "unknown",
                        }
                    };
                    s.source.set(src.to_string());
                } else if !f_str("value").is_empty() {
                    s.source.set(f_str("value").to_ascii_lowercase());
                }
            }
            "resolutionspecification" | "resolution" => {
                s.kind.set("resolution".to_string());
                if let Some(n) = f_val("value").and_then(Value::as_u64) {
                    s.resolution.set(n.to_string());
                } else {
                    let rs = f_str("value").trim_end_matches('p').to_string();
                    if !rs.is_empty() {
                        s.resolution.set(rs);
                    }
                }
            }
            "qualitymodifierspecification" | "qualitymodifier" => {
                s.kind.set("quality_modifier".to_string());
                if let Some(n) = f_val("value").and_then(Value::as_u64) {
                    let md = match n {
                        1 => "regional",
                        2 => "screener",
                        3 => "raw_hd",
                        4 => "br_disk",
                        5 => "remux",
                        _ => "none",
                    };
                    s.modifier.set(md.to_string());
                } else if !f_str("value").is_empty() {
                    s.modifier.set(f_str("value").to_ascii_lowercase());
                }
            }
            "languagespecification" | "language" => {
                s.kind.set("language".to_string());
                if let Some(n) = f_val("value").and_then(Value::as_i64) {
                    let lk = match n {
                        -2 => "original",
                        -1 => "any",
                        1 => "english",
                        2 => "french",
                        3 => "spanish",
                        4 => "german",
                        5 => "italian",
                        7 => "dutch",
                        8 => "japanese",
                        10 => "chinese",
                        11 => "russian",
                        12 => "polish",
                        18 => "portuguese",
                        21 => "korean",
                        _ => "english",
                    };
                    s.language.set(lk.to_string());
                } else if !f_str("value").is_empty() {
                    s.language.set(normalize_lang_key(&f_str("value")));
                }
                s.except_language.set(
                    f_val("exceptLanguage")
                        .or_else(|| f_val("except_language"))
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                );
            }
            "indexerflagspecification" | "indexerflag" => {
                s.kind.set("indexer_flag".to_string());
                if let Some(n) = f_val("value").and_then(Value::as_u64) {
                    let canon = if is_movie {
                        n as u32
                    } else {
                        match n {
                            8 => 32,
                            16 => 64,
                            32 => 128,
                            64 => 256,
                            128 => 2048,
                            other => other as u32,
                        }
                    };
                    s.flag.set(canon.to_string());
                }
            }
            "sizespecification" | "size" => {
                s.kind.set("size".to_string());
                s.min_gb.set(
                    f_val("min")
                        .and_then(Value::as_f64)
                        .unwrap_or(0.0)
                        .to_string(),
                );
                s.max_gb.set(
                    f_val("max")
                        .and_then(Value::as_f64)
                        .unwrap_or(100.0)
                        .to_string(),
                );
            }
            "releasetypespecification" | "releasetype" => {
                s.kind.set("release_type".to_string());
                if let Some(n) = f_val("value").and_then(Value::as_u64) {
                    let rt = match n {
                        1 => "single_episode",
                        2 => "multi_episode",
                        3 => "season_pack",
                        4 => "multi_season_pack",
                        _ => "unknown",
                    };
                    s.release_type.set(rt.to_string());
                } else if !f_str("value").is_empty() {
                    s.release_type.set(f_str("value").to_ascii_lowercase());
                }
            }
            "yearspecification" | "year" => {
                s.kind.set("year".to_string());
                s.year_min.set(
                    f_val("min")
                        .and_then(Value::as_u64)
                        .unwrap_or(2000)
                        .to_string(),
                );
                s.year_max.set(
                    f_val("max")
                        .and_then(Value::as_u64)
                        .unwrap_or(2026)
                        .to_string(),
                );
            }
            _ => {}
        }
        s
    }

    #[inline(never)]
    fn to_spec_json(self) -> Result<Value, String> {
        let name_owned = self.name.get_untracked();
        let name = name_owned.trim();
        if name.is_empty() {
            return Err("Each condition needs a non-empty name".to_string());
        }
        let kind = self.kind.get_untracked();
        let spec_obj = match kind.as_str() {
            "release_title" | "release_group" | "edition" => {
                let pat = self.pattern.get_untracked();
                let p = pat.trim();
                if p.is_empty() {
                    return Err(crate::api::fmt_wrap(
                        "Condition '",
                        &(name),
                        "' needs a regex pattern",
                    ));
                }
                j_obj(&[("kind", j_s(kind)), ("pattern", j_s(p.to_string()))])
            }
            "source" => j_obj(&[
                ("kind", j_s("source".to_string())),
                ("source", j_s(self.source.get_untracked())),
            ]),
            "resolution" => {
                let res: u32 = self
                    .resolution
                    .get_untracked()
                    .trim()
                    .parse()
                    .unwrap_or(1080);
                j_obj(&[
                    ("kind", j_s("resolution".to_string())),
                    ("resolution", Value::from(res)),
                ])
            }
            "quality_modifier" => j_obj(&[
                ("kind", j_s("quality_modifier".to_string())),
                ("modifier", j_s(self.modifier.get_untracked())),
            ]),
            "language" => j_obj(&[
                ("kind", j_s("language".to_string())),
                ("language", j_s(self.language.get_untracked())),
                ("except_language", j_b(self.except_language.get_untracked())),
            ]),
            "indexer_flag" => {
                let flag: u32 = self.flag.get_untracked().trim().parse().unwrap_or(1);
                j_obj(&[
                    ("kind", j_s("indexer_flag".to_string())),
                    ("flag", Value::from(flag)),
                ])
            }
            "size" => {
                let min_gb: f64 = self.min_gb.get_untracked().trim().parse().map_err(|_| {
                    crate::api::fmt_wrap("Condition '", &(name), "': invalid Min GB")
                })?;
                let max_gb: f64 = self.max_gb.get_untracked().trim().parse().map_err(|_| {
                    crate::api::fmt_wrap("Condition '", &(name), "': invalid Max GB")
                })?;
                if min_gb < 0.0 || max_gb < 0.0 || (max_gb > 0.0 && min_gb > max_gb) {
                    return Err(crate::api::fmt_wrap(
                        "Condition '",
                        &(name),
                        "': invalid size bounds",
                    ));
                }
                j_obj(&[
                    ("kind", j_s("size".to_string())),
                    ("min_gb", Value::from(min_gb)),
                    ("max_gb", Value::from(max_gb)),
                ])
            }
            "release_type" => j_obj(&[
                ("kind", j_s("release_type".to_string())),
                ("release_type", j_s(self.release_type.get_untracked())),
            ]),
            "year" => {
                let min: u16 = self.year_min.get_untracked().trim().parse().map_err(|_| {
                    crate::api::fmt_wrap("Condition '", &(name), "': invalid min year")
                })?;
                let max: u16 = self.year_max.get_untracked().trim().parse().map_err(|_| {
                    crate::api::fmt_wrap("Condition '", &(name), "': invalid max year")
                })?;
                if min > max {
                    return Err(crate::api::fmt_wrap(
                        "Condition '",
                        &(name),
                        "': min year > max year",
                    ));
                }
                j_obj(&[
                    ("kind", j_s("year".to_string())),
                    ("min", Value::from(min)),
                    ("max", Value::from(max)),
                ])
            }
            other => {
                return Err(crate::api::fmt_pre(
                    "Unsupported condition kind: ",
                    &(other),
                ))
            }
        };
        Ok(j_obj(&[
            ("name", j_s(name.to_string())),
            ("negate", j_b(self.negate.get_untracked())),
            ("required", j_b(self.required.get_untracked())),
            ("spec", spec_obj),
        ]))
    }
}

#[derive(Clone, Copy)]
struct CfForm {
    open: RwSignal<bool>,
    id: RwSignal<String>,
    name: RwSignal<String>,
    kind: RwSignal<String>,
    include_when_renaming: RwSignal<bool>,
    default_score: RwSignal<String>,
    specs: RwSignal<Vec<CfSpecRow>>,
    json_mode: RwSignal<bool>,
    raw_json: RwSignal<String>,
}

impl CfForm {
    fn new() -> Self {
        Self {
            open: sig_bool(false),
            id: sig_str(""),
            name: sig_str(""),
            kind: sig_str("tv"),
            include_when_renaming: sig_bool(false),
            default_score: sig_str(""),
            specs: RwSignal::new(Vec::new()),
            json_mode: sig_bool(false),
            raw_json: sig_str(""),
        }
    }

    fn open_blank(&self, kind: &str) {
        self.id.set(String::new());
        self.name.set(String::new());
        self.kind.set(kind.to_string());
        self.include_when_renaming.set(false);
        self.default_score.set(String::new());
        self.specs.set(vec![CfSpecRow::new_default()]);
        self.json_mode.set(false);
        self.refresh_json();
        self.open.set(true);
    }

    fn apply_value(&self, v: &Value, fallback_kind: &str, clone_mode: bool, keep_id: bool) {
        let k_raw = s_field(v, &["kind"]);
        let kind = if k_raw.is_empty() {
            fallback_kind.to_string()
        } else {
            k_raw.to_string()
        };
        let is_movie = kind == "movie";
        let mut specs: Vec<CfSpecRow> = arr_field(v, &["specs_json", "specifications", "specs"])
            .iter()
            .map(|sp| CfSpecRow::from_value(sp, is_movie))
            .collect();
        if specs.is_empty() {
            specs.push(CfSpecRow::new_default());
        }
        let orig_name = s_field(v, &["name"]);
        let score_str = v
            .get("default_score")
            .or_else(|| v.get("score"))
            .and_then(Value::as_i64)
            .map(|n| n.to_string())
            .unwrap_or_default();
        if !keep_id {
            self.id.set(if clone_mode {
                String::new()
            } else {
                s_field(v, &["id"]).to_string()
            });
        } else if !s_field(v, &["id"]).is_empty() {
            self.id.set(s_field(v, &["id"]).to_string());
        }
        self.name.set(if clone_mode {
            crate::api::fmt_suf(&(orig_name), " (Copy)")
        } else {
            orig_name.to_string()
        });
        self.kind.set(kind);
        self.include_when_renaming.set(b_field(
            v,
            &["include_when_renaming", "includeCustomFormatWhenRenaming"],
        ));
        self.default_score.set(score_str);
        self.specs.set(specs);
        self.json_mode.set(false);
        self.refresh_json();
        self.open.set(true);
    }

    fn to_payload(self) -> Result<Value, String> {
        let name_owned = self.name.get_untracked();
        let name = name_owned.trim();
        if name.is_empty() {
            return Err("Custom Format name cannot be empty".to_string());
        }
        let specs = self.specs.get_untracked();
        if specs.is_empty() {
            return Err("Add at least one condition".to_string());
        }
        let mut specs_json = Vec::with_capacity(specs.len());
        for sp in &specs {
            specs_json.push(sp.to_spec_json()?);
        }
        let ds_owned = self.default_score.get_untracked();
        let def_score = ds_owned.trim();
        let score_val = if def_score.is_empty() {
            Value::Null
        } else {
            let n: i32 = def_score
                .parse()
                .map_err(|_| "Default score must be a whole integer".to_string())?;
            json!(n)
        };
        let mut obj = Map::new();
        let raw_id = self.id.get_untracked();
        if !raw_id.trim().is_empty() {
            obj.insert("id".to_string(), json!(raw_id.trim()));
        }
        obj.insert("name".to_string(), json!(name));
        obj.insert("kind".to_string(), json!(self.kind.get_untracked()));
        obj.insert(
            "include_when_renaming".to_string(),
            json!(self.include_when_renaming.get_untracked()),
        );
        obj.insert("default_score".to_string(), score_val);
        obj.insert("specifications".to_string(), Value::Array(specs_json));
        Ok(Value::Object(obj))
    }

    fn refresh_json(&self) {
        let v = self.to_payload().unwrap_or_else(|_| {
            json!({
                "name": self.name.get_untracked(),
                "kind": self.kind.get_untracked(),
                "include_when_renaming": self.include_when_renaming.get_untracked(),
                "specifications": []
            })
        });
        self.raw_json
            .set(crate::json_lite::to_string_pretty(&v).unwrap_or_default());
    }
}

fn str_or_fallback(s: &str, fallback: &'static str) -> String {
    if s.is_empty() {
        fallback.to_string()
    } else {
        s.to_string()
    }
}

#[derive(Clone)]
struct QdRowData {
    id: u32,
    quality_name: String,
    res: i64,
    source: String,
    title: RwSignal<String>,
    min_size: RwSignal<String>,
    preferred_size: RwSignal<String>,
    max_size: RwSignal<String>,
    dirty: RwSignal<bool>,
}

impl QdRowData {
    fn from_value(v: &Value) -> Self {
        let q = v.get("quality").unwrap_or(v);
        let id = i_field(v, &["id"]).max(i_field(q, &["id"])).max(0) as u32;
        let qname = s_field(q, &["name"]);
        let title_raw = s_field(v, &["title"]);
        let title = if title_raw.is_empty() {
            qname.to_string()
        } else {
            title_raw.to_string()
        };
        Self {
            id,
            quality_name: str_or_fallback(qname, "Unknown"),
            res: i_field(q, &["resolution"]),
            source: s_field(q, &["source"]).to_string(),
            title: sig_str_owned(title),
            min_size: RwSignal::new(fmt_fixed1(f_field(v, &["minSize", "min_size"]))),
            preferred_size: RwSignal::new(fmt_fixed1(f_field(
                v,
                &["preferredSize", "preferred_size"],
            ))),
            max_size: RwSignal::new(fmt_fixed1(f_field(v, &["maxSize", "max_size"]))),
            dirty: sig_bool(false),
        }
    }
}

#[derive(Clone, Copy)]
struct RelForm {
    open: RwSignal<bool>,
    id: RwSignal<String>,
    name: RwSignal<String>,
    kind: RwSignal<String>,
    enabled: RwSignal<bool>,
    required: RwSignal<String>,
    ignored: RwSignal<String>,
    tags: RwSignal<String>,
    excluded_tags: RwSignal<String>,
    indexer_ids: RwSignal<String>,
    air_date_restriction: RwSignal<bool>,
    air_date_grace_hours: RwSignal<String>,
    allow_season_pack: RwSignal<bool>,
}

impl RelForm {
    fn new() -> Self {
        Self {
            open: sig_bool(false),
            id: sig_str(""),
            name: sig_str(""),
            kind: sig_str("tv"),
            enabled: sig_bool(true),
            required: sig_str(""),
            ignored: sig_str(""),
            tags: sig_str(""),
            excluded_tags: sig_str(""),
            indexer_ids: sig_str(""),
            air_date_restriction: sig_bool(false),
            air_date_grace_hours: sig_str("0"),
            allow_season_pack: sig_bool(false),
        }
    }

    fn open_blank(&self, kind: &str) {
        self.id.set(String::new());
        self.name.set(String::new());
        self.kind.set(kind.to_string());
        self.enabled.set(true);
        self.required.set(String::new());
        self.ignored.set(String::new());
        self.tags.set(String::new());
        self.excluded_tags.set(String::new());
        self.indexer_ids.set(String::new());
        self.air_date_restriction.set(false);
        self.air_date_grace_hours.set("0".to_string());
        self.allow_season_pack.set(false);
        self.open.set(true);
    }

    fn open_from_row(&self, row: &Value, fallback_kind: &str) {
        let pj = row
            .get("profile_json")
            .filter(|v| v.is_object())
            .unwrap_or(row);
        let k_raw = s_field(row, &["kind"]);
        let join_lines = |v: &Value, key: &str| -> String {
            arr_field(v, &[key])
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join("\n")
        };
        let join_csv = |v: &Value, key: &str| -> String {
            arr_field(v, &[key])
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(", ")
        };
        self.id.set(s_field(row, &["id"]).to_string());
        self.name.set(s_field(row, &["name"]).to_string());
        self.kind.set(if k_raw.is_empty() {
            fallback_kind.to_string()
        } else {
            k_raw.to_string()
        });
        self.enabled.set(
            row.get("enabled")
                .and_then(Value::as_bool)
                .unwrap_or_else(|| pj.get("enabled").and_then(Value::as_bool).unwrap_or(true)),
        );
        self.required.set(join_lines(pj, "required"));
        self.ignored.set(join_lines(pj, "ignored"));
        self.tags.set(join_csv(pj, "tags"));
        self.excluded_tags.set(join_csv(pj, "excluded_tags"));
        self.indexer_ids.set(join_csv(pj, "indexer_ids"));
        self.air_date_restriction
            .set(b_field(pj, &["air_date_restriction"]));
        self.air_date_grace_hours
            .set(i_field(pj, &["air_date_grace_period_hours"]).to_string());
        self.allow_season_pack.set(b_field(
            pj,
            &["allow_season_pack_without_all_episodes_aired"],
        ));
        self.open.set(true);
    }
}

#[derive(Clone, Copy)]
struct DelForm {
    open: RwSignal<bool>,
    id: RwSignal<String>,
    name: RwSignal<String>,
    kind: RwSignal<String>,
    order_index: RwSignal<String>,
    preferred_protocol: RwSignal<String>,
    enable_usenet: RwSignal<bool>,
    enable_torrent: RwSignal<bool>,
    usenet_delay_mins: RwSignal<String>,
    torrent_delay_mins: RwSignal<String>,
    bypass_highest: RwSignal<bool>,
    bypass_cf: RwSignal<bool>,
    min_cf_score: RwSignal<String>,
    tags: RwSignal<String>,
}

impl DelForm {
    fn new() -> Self {
        Self {
            open: sig_bool(false),
            id: sig_str(""),
            name: sig_str(""),
            kind: sig_str("tv"),
            order_index: sig_str("10"),
            preferred_protocol: sig_str("torrent"),
            enable_usenet: sig_bool(true),
            enable_torrent: sig_bool(true),
            usenet_delay_mins: sig_str("0"),
            torrent_delay_mins: sig_str("0"),
            bypass_highest: sig_bool(true),
            bypass_cf: sig_bool(false),
            min_cf_score: sig_str("0"),
            tags: sig_str(""),
        }
    }

    fn open_blank(&self, kind: &str) {
        self.id.set(String::new());
        self.name.set(String::new());
        self.kind.set(kind.to_string());
        self.order_index.set("10".to_string());
        self.preferred_protocol.set("torrent".to_string());
        self.enable_usenet.set(true);
        self.enable_torrent.set(true);
        self.usenet_delay_mins.set("0".to_string());
        self.torrent_delay_mins.set("0".to_string());
        self.bypass_highest.set(true);
        self.bypass_cf.set(false);
        self.min_cf_score.set("0".to_string());
        self.tags.set(String::new());
        self.open.set(true);
    }

    fn open_from_row(&self, row: &Value, fallback_kind: &str) {
        let pj = row
            .get("profile_json")
            .filter(|v| v.is_object())
            .unwrap_or(row);
        let k_raw = s_field(row, &["kind"]);
        let tags = arr_field(pj, &["tags"])
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join(", ");
        let pref = s_field(pj, &["preferred_protocol", "preferredProtocol"]);
        self.id.set(s_field(row, &["id"]).to_string());
        self.name.set(s_field(row, &["name"]).to_string());
        self.kind.set(if k_raw.is_empty() {
            fallback_kind.to_string()
        } else {
            k_raw.to_string()
        });
        self.order_index.set(
            row.get("order_index")
                .or_else(|| pj.get("order"))
                .and_then(Value::as_i64)
                .unwrap_or(0)
                .to_string(),
        );
        self.preferred_protocol.set(if pref.is_empty() {
            "torrent".to_string()
        } else {
            pref.to_ascii_lowercase()
        });
        self.enable_usenet.set(
            pj.get("enable_usenet")
                .or_else(|| pj.get("enableUsenet"))
                .and_then(Value::as_bool)
                .unwrap_or(true),
        );
        self.enable_torrent.set(
            pj.get("enable_torrent")
                .or_else(|| pj.get("enableTorrent"))
                .and_then(Value::as_bool)
                .unwrap_or(true),
        );
        self.usenet_delay_mins.set(
            i_field(pj, &["usenet_delay_mins", "usenetDelay"])
                .max(0)
                .to_string(),
        );
        self.torrent_delay_mins.set(
            i_field(pj, &["torrent_delay_mins", "torrentDelay"])
                .max(0)
                .to_string(),
        );
        self.bypass_highest.set(b_field(
            pj,
            &["bypass_if_highest_quality", "bypassIfHighestQuality"],
        ));
        self.bypass_cf.set(b_field(
            pj,
            &[
                "bypass_if_above_custom_format_score",
                "bypassIfAboveCustomFormatScore",
            ],
        ));
        self.min_cf_score.set(
            i_field(
                pj,
                &["minimum_custom_format_score", "minimumCustomFormatScore"],
            )
            .to_string(),
        );
        self.tags.set(tags);
        self.open.set(true);
    }
}

#[derive(Clone, Copy)]
struct NamingForm {
    rename_enabled: RwSignal<bool>,
    replace_illegal: RwSignal<bool>,
    colon_mode: RwSignal<String>,
    custom_colon: RwSignal<String>,
    multi_ep_style: RwSignal<String>,
    standard_episode: RwSignal<String>,
    daily_episode: RwSignal<String>,
    anime_episode: RwSignal<String>,
    series_folder: RwSignal<String>,
    season_folder: RwSignal<String>,
    specials_folder: RwSignal<String>,
    movie_folder: RwSignal<String>,
    standard_movie: RwSignal<String>,
}

const DEF_STD_EP: &str =
    "{Series Title} - S{season:00}E{episode:00} - {Episode Title} {[Quality Full]}";
const DEF_DAILY_EP: &str = "{Series Title} - {Air-Date} - {Episode Title} {[Quality Full]}";
const DEF_ANIME_EP: &str =
    "{Series Title} - S{season:00}E{episode:00} - {Episode Title} {[Quality Full]}";
const DEF_SERIES_DIR: &str = "{Series Title}";
const DEF_SEASON_DIR: &str = "Season {season:00}";
const DEF_SPECIALS_DIR: &str = "Specials";
const DEF_MOVIE_DIR: &str = "{Movie Title} ({Release Year})";
const DEF_STD_MOVIE: &str =
    "{Movie Title} ({Release Year}) {{edition-{Edition Tags}}} {[Quality Full]}";

impl NamingForm {
    fn new() -> Self {
        Self {
            rename_enabled: sig_bool(true),
            replace_illegal: sig_bool(true),
            colon_mode: sig_str("smart"),
            custom_colon: sig_str(""),
            multi_ep_style: sig_str("prefixed_range"),
            standard_episode: RwSignal::new(DEF_STD_EP.to_string()),
            daily_episode: RwSignal::new(DEF_DAILY_EP.to_string()),
            anime_episode: RwSignal::new(DEF_ANIME_EP.to_string()),
            series_folder: RwSignal::new(DEF_SERIES_DIR.to_string()),
            season_folder: RwSignal::new(DEF_SEASON_DIR.to_string()),
            specials_folder: RwSignal::new(DEF_SPECIALS_DIR.to_string()),
            movie_folder: RwSignal::new(DEF_MOVIE_DIR.to_string()),
            standard_movie: RwSignal::new(DEF_STD_MOVIE.to_string()),
        }
    }

    fn apply_value(&self, v: &Value, kind: &str) {
        let pick = |keys: &[&str], fallback: &str| -> String {
            let s = s_field(v, keys);
            if s.trim().is_empty() {
                fallback.to_string()
            } else {
                s.to_string()
            }
        };
        let rename = if kind == "movie" {
            v.get("rename_movies")
                .or_else(|| v.get("renameMovies"))
                .and_then(Value::as_bool)
                .unwrap_or(true)
        } else {
            v.get("rename_episodes")
                .or_else(|| v.get("renameEpisodes"))
                .and_then(Value::as_bool)
                .unwrap_or(true)
        };
        self.rename_enabled.set(rename);
        self.replace_illegal.set(
            v.get("replace_illegal_characters")
                .or_else(|| v.get("replaceIllegalCharacters"))
                .and_then(Value::as_bool)
                .unwrap_or(true),
        );
        let colon = s_field(v, &["colon_replacement_format", "colonReplacementFormat"]);
        self.colon_mode.set(if colon.is_empty() {
            "smart".to_string()
        } else {
            colon.to_ascii_lowercase()
        });
        self.custom_colon.set(
            s_field(
                v,
                &[
                    "custom_colon_replacement_format",
                    "customColonReplacementFormat",
                ],
            )
            .to_string(),
        );
        let multi = s_field(v, &["multi_episode_style", "multiEpisodeStyle"]);
        self.multi_ep_style.set(if multi.is_empty() {
            "prefixed_range".to_string()
        } else {
            multi.to_ascii_lowercase()
        });
        self.standard_episode.set(pick(
            &["standard_episode_format", "standardEpisodeFormat"],
            DEF_STD_EP,
        ));
        self.daily_episode.set(pick(
            &["daily_episode_format", "dailyEpisodeFormat"],
            DEF_DAILY_EP,
        ));
        self.anime_episode.set(pick(
            &["anime_episode_format", "animeEpisodeFormat"],
            DEF_ANIME_EP,
        ));
        self.series_folder.set(pick(
            &["series_folder_format", "seriesFolderFormat"],
            DEF_SERIES_DIR,
        ));
        self.season_folder.set(pick(
            &["season_folder_format", "seasonFolderFormat"],
            DEF_SEASON_DIR,
        ));
        self.specials_folder.set(pick(
            &["specials_folder_format", "specialsFolderFormat"],
            DEF_SPECIALS_DIR,
        ));
        self.movie_folder.set(pick(
            &["movie_folder_format", "movieFolderFormat"],
            DEF_MOVIE_DIR,
        ));
        self.standard_movie.set(pick(
            &["standard_movie_format", "standardMovieFormat"],
            DEF_STD_MOVIE,
        ));
    }

    #[inline(never)]
    fn build_naming_json(self, kind: &str, camel: bool) -> Value {
        let mut pairs = vec![
            (
                if kind == "movie" {
                    if camel {
                        "renameMovies"
                    } else {
                        "rename_movies"
                    }
                } else if camel {
                    "renameEpisodes"
                } else {
                    "rename_episodes"
                },
                j_b(self.rename_enabled.get_untracked()),
            ),
            (
                if camel {
                    "replaceIllegalCharacters"
                } else {
                    "replace_illegal_characters"
                },
                j_b(self.replace_illegal.get_untracked()),
            ),
            (
                if camel {
                    "colonReplacementFormat"
                } else {
                    "colon_replacement_format"
                },
                j_s(self.colon_mode.get_untracked()),
            ),
            (
                if camel {
                    "customColonReplacementFormat"
                } else {
                    "custom_colon_replacement_format"
                },
                j_s(self.custom_colon.get_untracked()),
            ),
        ];
        if kind == "movie" {
            pairs.push((
                if camel {
                    "movieFolderFormat"
                } else {
                    "movie_folder_format"
                },
                j_s(self.movie_folder.get_untracked()),
            ));
            pairs.push((
                if camel {
                    "standardMovieFormat"
                } else {
                    "standard_movie_format"
                },
                j_s(self.standard_movie.get_untracked()),
            ));
        } else {
            pairs.extend([
                (
                    if camel {
                        "multiEpisodeStyle"
                    } else {
                        "multi_episode_style"
                    },
                    j_s(self.multi_ep_style.get_untracked()),
                ),
                (
                    if camel {
                        "standardEpisodeFormat"
                    } else {
                        "standard_episode_format"
                    },
                    j_s(self.standard_episode.get_untracked()),
                ),
                (
                    if camel {
                        "dailyEpisodeFormat"
                    } else {
                        "daily_episode_format"
                    },
                    j_s(self.daily_episode.get_untracked()),
                ),
                (
                    if camel {
                        "animeEpisodeFormat"
                    } else {
                        "anime_episode_format"
                    },
                    j_s(self.anime_episode.get_untracked()),
                ),
                (
                    if camel {
                        "seriesFolderFormat"
                    } else {
                        "series_folder_format"
                    },
                    j_s(self.series_folder.get_untracked()),
                ),
                (
                    if camel {
                        "seasonFolderFormat"
                    } else {
                        "season_folder_format"
                    },
                    j_s(self.season_folder.get_untracked()),
                ),
                (
                    if camel {
                        "specialsFolderFormat"
                    } else {
                        "specials_folder_format"
                    },
                    j_s(self.specials_folder.get_untracked()),
                ),
            ]);
        }
        j_obj(&pairs)
    }

    fn to_canonical_json(self, kind: &str) -> Value {
        self.build_naming_json(kind, false)
    }

    /// Sends ARR v3 camelCase keys so `preview_naming` renders live edits instead of defaults.
    fn to_preview_json(self, kind: &str) -> Value {
        self.build_naming_json(kind, true)
    }
}

#[derive(Clone, Copy)]
struct ImportListForm {
    open: RwSignal<bool>,
    id: RwSignal<String>,
    name: RwSignal<String>,
    kind: RwSignal<String>,
    provider: RwSignal<String>,
    enabled: RwSignal<bool>,
    enable_auto_add: RwSignal<bool>,
    search_on_add: RwSignal<bool>,
    monitor_mode: RwSignal<String>,
    quality_profile: RwSignal<String>,
    root_path: RwSignal<String>,
    tags: RwSignal<String>,
    sync_interval_mins: RwSignal<String>,
    vault_secret_key: RwSignal<String>,
    cfg_url: RwSignal<String>,
    cfg_user: RwSignal<String>,
    cfg_slug: RwSignal<String>,
    cfg_list_id: RwSignal<String>,
    cfg_endpoint: RwSignal<String>,
    cfg_client_id: RwSignal<String>,
}

impl ImportListForm {
    fn new() -> Self {
        Self {
            open: sig_bool(false),
            id: sig_str(""),
            name: sig_str(""),
            kind: sig_str("tv"),
            provider: sig_str("trakt"),
            enabled: sig_bool(true),
            enable_auto_add: sig_bool(true),
            search_on_add: sig_bool(false),
            monitor_mode: sig_str("all"),
            quality_profile: sig_str("HD-1080p"),
            root_path: sig_str("/media/tv"),
            tags: sig_str(""),
            sync_interval_mins: sig_str("360"),
            vault_secret_key: sig_str(""),
            cfg_url: sig_str(""),
            cfg_user: sig_str(""),
            cfg_slug: sig_str(""),
            cfg_list_id: sig_str(""),
            cfg_endpoint: sig_str(""),
            cfg_client_id: sig_str(""),
        }
    }

    fn open_blank(&self, kind: &str, default_qp: &str) {
        self.id.set(String::new());
        self.name.set(String::new());
        self.kind.set(kind.to_string());
        self.provider.set("trakt".to_string());
        self.enabled.set(true);
        self.enable_auto_add.set(true);
        self.search_on_add.set(false);
        self.monitor_mode.set("all".to_string());
        self.quality_profile.set(if default_qp.is_empty() {
            "HD-1080p".to_string()
        } else {
            default_qp.to_string()
        });
        self.root_path.set(if kind == "movie" {
            "/media/movies".to_string()
        } else {
            "/media/tv".to_string()
        });
        self.tags.set(String::new());
        self.sync_interval_mins.set("360".to_string());
        self.vault_secret_key.set(String::new());
        self.cfg_url.set(String::new());
        self.cfg_user.set(String::new());
        self.cfg_slug.set(String::new());
        self.cfg_list_id.set(String::new());
        self.cfg_endpoint.set(if kind == "movie" {
            "movies/trending".to_string()
        } else {
            "shows/trending".to_string()
        });
        self.cfg_client_id.set(String::new());
        self.open.set(true);
    }

    fn open_from_value(&self, v: &Value, fallback_kind: &str) {
        let cfg = v.get("config_json").unwrap_or(&Value::Null);
        let k_raw = s_field(v, &["kind"]);
        let secs = i_field(v, &["sync_interval_secs"]).max(300);
        let tags = arr_field(v, &["tags"])
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join(", ");
        let mon = s_field(v, &["monitor_mode"]);
        let prov = s_field(v, &["provider"]);
        let qp = s_field(v, &["quality_profile"]);

        self.id.set(s_field(v, &["id"]).to_string());
        self.name.set(s_field(v, &["name"]).to_string());
        self.kind.set(if k_raw.is_empty() {
            fallback_kind.to_string()
        } else {
            k_raw.to_string()
        });
        self.provider.set(if prov.is_empty() {
            "trakt".to_string()
        } else {
            prov.to_string()
        });
        self.enabled.set(b_field(v, &["enabled"]));
        self.enable_auto_add.set(b_field(v, &["enable_auto_add"]));
        self.search_on_add.set(b_field(v, &["search_on_add"]));
        self.monitor_mode.set(if mon.is_empty() {
            "all".to_string()
        } else {
            mon.to_string()
        });
        self.quality_profile.set(if qp.is_empty() {
            "HD-1080p".to_string()
        } else {
            qp.to_string()
        });
        self.root_path.set(s_field(v, &["root_path"]).to_string());
        self.tags.set(tags);
        self.sync_interval_mins.set((secs / 60).max(5).to_string());
        self.vault_secret_key
            .set(s_field(v, &["vault_secret_key"]).to_string());
        self.cfg_url.set(s_field(cfg, &["url"]).to_string());
        self.cfg_user.set(s_field(cfg, &["user"]).to_string());
        self.cfg_slug.set(s_field(cfg, &["slug"]).to_string());
        self.cfg_list_id.set(s_field(cfg, &["list_id"]).to_string());
        self.cfg_endpoint
            .set(s_field(cfg, &["endpoint"]).to_string());
        self.cfg_client_id
            .set(s_field(cfg, &["client_id"]).to_string());
        self.open.set(true);
    }

    fn to_payload(self) -> Result<Value, String> {
        let name_owned = self.name.get_untracked();
        let name = name_owned.trim();
        if name.is_empty() {
            return Err("Import list name cannot be empty".to_string());
        }
        let mins: i64 = self
            .sync_interval_mins
            .get_untracked()
            .trim()
            .parse()
            .unwrap_or(360);
        let secs = (mins * 60).max(300);
        let mut cfg = Map::new();
        for (k, v) in [
            ("url", self.cfg_url.get_untracked()),
            ("user", self.cfg_user.get_untracked()),
            ("slug", self.cfg_slug.get_untracked()),
            ("list_id", self.cfg_list_id.get_untracked()),
            ("endpoint", self.cfg_endpoint.get_untracked()),
            ("client_id", self.cfg_client_id.get_untracked()),
        ] {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                cfg.insert(k.to_string(), json!(trimmed));
            }
        }
        let tags: Vec<String> = split_terms(&self.tags.get_untracked());
        let mut obj = Map::new();
        let id_owned = self.id.get_untracked();
        if !id_owned.trim().is_empty() {
            obj.insert("id".to_string(), json!(id_owned.trim()));
        }
        obj.insert("name".to_string(), json!(name));
        obj.insert("kind".to_string(), json!(self.kind.get_untracked()));
        obj.insert("provider".to_string(), json!(self.provider.get_untracked()));
        obj.insert("enabled".to_string(), json!(self.enabled.get_untracked()));
        obj.insert(
            "enable_auto_add".to_string(),
            json!(self.enable_auto_add.get_untracked()),
        );
        obj.insert(
            "search_on_add".to_string(),
            json!(self.search_on_add.get_untracked()),
        );
        obj.insert(
            "monitor_mode".to_string(),
            json!(self.monitor_mode.get_untracked()),
        );
        obj.insert(
            "quality_profile".to_string(),
            json!(self.quality_profile.get_untracked().trim()),
        );
        obj.insert(
            "root_path".to_string(),
            json!(self.root_path.get_untracked().trim()),
        );
        obj.insert("tags".to_string(), json!(tags));
        obj.insert("config_json".to_string(), Value::Object(cfg));
        let vsk_owned = self.vault_secret_key.get_untracked();
        let vsk = vsk_owned.trim();
        obj.insert(
            "vault_secret_key".to_string(),
            if vsk.is_empty() {
                Value::Null
            } else {
                json!(vsk)
            },
        );
        obj.insert("sync_interval_secs".to_string(), json!(secs));
        Ok(Value::Object(obj))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum DeleteKind {
    QualityProfile,
    CustomFormat,
    ReleaseProfile,
    DelayProfile,
    ImportList,
}

#[derive(Clone, Debug)]
struct DeleteTarget {
    kind: DeleteKind,
    id: String,
    label: String,
    reassign_options: Vec<(String, String)>,
}

fn split_terms(raw: &str) -> Vec<String> {
    raw.split(['\n', ','])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

#[inline(never)]
fn field_label(label: &'static str) -> AnyView {
    sk::label_for("", label.to_string())
}

#[inline(never)]
fn ctrl_field(label: &'static str, hint: &'static str, ctrl: AnyView) -> AnyView {
    let mut kids = vec![field_label(label), ctrl];
    if !hint.is_empty() {
        kids.push(sk::div_t("field-hint", hint.to_string()));
    }
    sk::el("field", kids)
}

#[inline(never)]
fn sig_input(ty: &'static str, ph: &'static str, sig: RwSignal<String>) -> AnyView {
    sk::input_sig(ty, "", ph, sig)
}

#[inline(never)]
fn sig_select(opts: Vec<(String, String)>, sig: RwSignal<String>) -> AnyView {
    sk::select_sig("", opts, sig)
}

#[inline(never)]
fn check_cb(
    aria: &'static str,
    checked: Box<dyn Fn() -> bool + Send + Sync>,
    on_change: Box<dyn Fn(bool)>,
) -> AnyView {
    sk::checkbox_aria(aria.to_string(), checked, on_change)
}

#[inline(never)]
fn sig_check(label: &'static str, sig: RwSignal<bool>) -> AnyView {
    if label.is_empty() {
        check_cb(
            "Toggle",
            Box::new(move || sig.get()),
            Box::new(move |b| sig.set(b)),
        )
    } else {
        sk::checkbox_row("check-row", label, sig)
    }
}

#[inline(never)]
fn select_cb(
    opts: Vec<(String, String)>,
    value: Box<dyn Fn() -> String + Send + Sync>,
    on_change: Box<dyn Fn(String)>,
) -> AnyView {
    sk::select_ex("", "", "", value, on_change, Box::new(move || opts.clone()))
}

#[inline(never)]
fn clickable_card(kids: Vec<AnyView>, on_click: Box<dyn Fn()>) -> AnyView {
    sk::el_click("subbox stack ptr", on_click, kids)
}

#[inline(never)]
fn stop_prop_flex(kids: Vec<AnyView>) -> AnyView {
    sk::div_stop_prop("flex wrap", kids)
}

#[inline(never)]
fn div_title(cls: &'static str, title: String, text: String) -> AnyView {
    sk::div_t_title(cls, title, text)
}

#[inline(never)]
fn details_box(cls: &'static str, summary: &'static str, body: AnyView) -> AnyView {
    sk::details_box(cls, "", sk::text(summary), vec![body])
}

#[inline(never)]
fn raw_json(value: Value, label: &'static str) -> AnyView {
    sk::raw_json(value, label)
}

#[inline(never)]
fn tablist(aria: &'static str, kids: Vec<AnyView>) -> AnyView {
    sk::el_role("segmented", "tablist", aria.to_string(), false, kids)
}

#[inline(never)]
fn focus_mono_input(ph: &'static str, sig: RwSignal<String>, on_focus: Box<dyn Fn()>) -> AnyView {
    let on_focus = std::rc::Rc::new(on_focus);
    let f1 = on_focus.clone();
    view! {
        <input
            type="text"
            class="mono"
            placeholder=ph
            prop:value=move || sig.get()
            on:focus=move |_| f1()
            on:input=move |ev| {
                on_focus();
                sig.set(event_target_value(&ev));
            }
        />
    }
    .into_any()
}

#[inline(never)]
fn modal_shell(
    backdrop_cls: &'static str,
    card_cls: &'static str,
    title: String,
    sub: String,
    on_close: Box<dyn Fn()>,
    body: AnyView,
    foot: Option<AnyView>,
) -> AnyView {
    let on_close = std::rc::Rc::new(on_close);
    let c1 = on_close.clone();
    let sub_v = if sub.is_empty() {
        sk::empty()
    } else {
        sk::div_t("card-sub", sub)
    };
    let foot_v = foot
        .map(|fv| sk::el("modal-foot", vec![fv]))
        .unwrap_or_else(sk::empty);
    view! {
        <div class=backdrop_cls on:click=move |_| c1()>
            <div class=card_cls role="dialog" aria-modal="true" on:click=move |ev| ev.stop_propagation()>
                <div class="modal-head">
                    <div class="mw-0">
                        <h3 class="trunc">{title}</h3>
                        {sub_v}
                    </div>
                    {sk::btn("btn sm", "Close", move || on_close())}
                </div>
                <div class="modal-body">{body}</div>
                {foot_v}
            </div>
        </div>
    }
    .into_any()
}

#[derive(Clone, Copy)]
struct ProfilesCtx {
    app: AppState,
    kind: RwSignal<String>,
    sub_tab: RwSignal<String>,
    local_tick: RwSignal<u64>,
    qp: RwSignal<Vec<Value>>,
    cfs: RwSignal<Vec<Value>>,
    qdefs: RwSignal<Vec<QdRowData>>,
    release_profiles: RwSignal<Vec<Value>>,
    delay_profiles: RwSignal<Vec<Value>>,
    import_lists: RwSignal<Vec<Value>>,
    bundles: RwSignal<Vec<Value>>,
    qp_form: QpForm,
    cf_search: RwSignal<String>,
    cf_form: CfForm,
    cf_import_open: RwSignal<bool>,
    cf_import_txt: RwSignal<String>,
    rel_form: RelForm,
    del_form: DelForm,
    naming_form: NamingForm,
    naming_raw: RwSignal<String>,
    naming_preview: RwSignal<Value>,
    active_naming_field: RwSignal<&'static str>,
    list_form: ImportListForm,
    list_sync_report: RwSignal<Value>,
    trash_open: RwSignal<bool>,
    trash_syncing: RwSignal<String>,
    trash_result: RwSignal<Value>,
    yaml_open: RwSignal<bool>,
    yaml_txt: RwSignal<String>,
    yaml_result: RwSignal<Value>,
    delete_target: RwSignal<Option<DeleteTarget>>,
    delete_reassign: RwSignal<String>,
    delete_ack: RwSignal<bool>,
    delete_busy: RwSignal<bool>,
    delete_err: RwSignal<String>,
}

pub fn profiles_workspace() -> AnyView {
    let app = expect_context::<AppState>();
    let ctx = ProfilesCtx {
        app,
        kind: sig_str("tv"),
        sub_tab: sig_str("quality"),
        local_tick: RwSignal::new(0u64),
        qp: RwSignal::new(Vec::new()),
        cfs: RwSignal::new(Vec::new()),
        qdefs: RwSignal::new(Vec::new()),
        release_profiles: RwSignal::new(Vec::new()),
        delay_profiles: RwSignal::new(Vec::new()),
        import_lists: RwSignal::new(Vec::new()),
        bundles: RwSignal::new(Vec::new()),
        qp_form: QpForm::new(),
        cf_search: sig_str(""),
        cf_form: CfForm::new(),
        cf_import_open: sig_bool(false),
        cf_import_txt: sig_str(""),
        rel_form: RelForm::new(),
        del_form: DelForm::new(),
        naming_form: NamingForm::new(),
        naming_raw: sig_str(""),
        naming_preview: sig_null(),
        active_naming_field: RwSignal::new("standard_episode"),
        list_form: ImportListForm::new(),
        list_sync_report: sig_null(),
        trash_open: sig_bool(false),
        trash_syncing: sig_str(""),
        trash_result: sig_null(),
        yaml_open: sig_bool(false),
        yaml_txt: sig_str(""),
        yaml_result: sig_null(),
        delete_target: RwSignal::new(None),
        delete_reassign: sig_str(""),
        delete_ack: sig_bool(false),
        delete_busy: sig_bool(false),
        delete_err: sig_str(""),
    };

    Effect::new(move |_| {
        let _tick = app.refresh_tick.get();
        let _lt = ctx.local_tick.get();
        let k = ctx.kind.get();
        if k == "subtitles" {
            return;
        }
        ctx.active_naming_field.set(if k == "movie" {
            "standard_movie"
        } else {
            "standard_episode"
        });
        ctx.naming_preview.set(Value::Null);
        spawn_local(async move {
            type ListEndpoint = (&'static str, &'static [&'static str], RwSignal<Vec<Value>>);
            let endpoints: [ListEndpoint; 5] = [
                (
                    "/api/v1/profiles/quality?kind=",
                    &["profiles", "items"],
                    ctx.qp,
                ),
                (
                    "/api/v1/profiles/custom-formats?kind=",
                    &["custom_formats", "items"],
                    ctx.cfs,
                ),
                (
                    "/api/v1/profiles/release?kind=",
                    &["profiles", "items"],
                    ctx.release_profiles,
                ),
                (
                    "/api/v1/profiles/delay?kind=",
                    &["profiles", "items"],
                    ctx.delay_profiles,
                ),
                (
                    "/api/v1/import-lists?kind=",
                    &["items", "import_lists"],
                    ctx.import_lists,
                ),
            ];
            for (prefix, keys, dst) in endpoints {
                if let Ok(v) = api_get(&crate::api::sbuf!(prefix, k)).await {
                    dst.set(arr_field(&v, keys).to_vec());
                }
            }
            if let Ok(v) = api_get(&crate::api::fmt_pre(
                "/api/v1/profiles/quality-definitions?kind=",
                &(k),
            ))
            .await
            {
                let rows: Vec<QdRowData> = arr_field(&v, &["definitions", "items"])
                    .iter()
                    .map(QdRowData::from_value)
                    .collect();
                ctx.qdefs.set(rows);
            }
            if let Ok(v) = api_get(&crate::api::fmt_pre("/api/v1/naming/", &(k))).await {
                ctx.naming_form.apply_value(&v, &k);
                ctx.naming_raw
                    .set(crate::json_lite::to_string_pretty(&v).unwrap_or_default());
            }
        });
    });

    let kind_btn = move |val: &'static str, lbl: &'static str| {
        sk::btn_dyn(
            move || {
                if ctx.kind.get() == val {
                    "seg-btn active"
                } else {
                    "seg-btn"
                }
            },
            || false,
            move || lbl.to_string(),
            move || ctx.kind.set(val.to_string()),
        )
    };
    let kind_tabs = tablist(
        "Media Kind",
        vec![
            kind_btn("tv", "TV Series"),
            kind_btn("movie", "Movies"),
            sk::show_if(
                move || app.is_module_compiled("media-subtitles"),
                move || kind_btn("subtitles", "Subtitles"),
            ),
        ],
    );
    let sub_tabs = sk::show_if(
        move || ctx.kind.get() != "subtitles",
        move || {
            let btns: Vec<AnyView> = SUB_SECTIONS
                .iter()
                .map(|&(id, lbl)| {
                    sk::btn_dyn(
                        move || {
                            if ctx.sub_tab.get() == id {
                                "seg-btn active"
                            } else {
                                "seg-btn"
                            }
                        },
                        || false,
                        move || lbl.to_string(),
                        move || ctx.sub_tab.set(id.to_string()),
                    )
                })
                .collect();
            tablist("Profile Section", btns)
        },
    );
    let right_actions = sk::show_if(
        move || ctx.kind.get() != "subtitles",
        move || {
            sk::el(
                "toolbar-group",
                vec![
                    sk::btn("btn sm", "Sync TRaSH Guides", move || {
                        ctx.trash_result.set(Value::Null);
                        ctx.trash_open.set(true);
                        spawn_local(async move {
                            if let Ok(v) = api_get("/api/v1/policy/bundles").await {
                                ctx.bundles
                                    .set(arr_field(&v, &["bundles", "items"]).to_vec());
                            }
                        });
                    }),
                    sk::btn("btn sm primary", "Import Recyclarr YAML", move || {
                        ctx.yaml_result.set(Value::Null);
                        ctx.yaml_open.set(true);
                    }),
                ],
            )
        },
    );

    sk::el(
        "page-wrap",
        vec![
            sk::el(
                "toolbar",
                vec![
                    sk::el("toolbar-group", vec![kind_tabs, sub_tabs]),
                    right_actions,
                ],
            ),
            sk::show_if_boxed(
                Box::new(move || {
                    ctx.kind.get() == "subtitles" && app.is_module_compiled("media-subtitles")
                }),
                Box::new(move || render_subtitles_profiles_panel(app)),
            ),
            sk::show_if_boxed(
                Box::new(move || ctx.kind.get() != "subtitles"),
                Box::new(move || match ctx.sub_tab.get().as_str() {
                    "cf" => render_custom_formats_tab(ctx),
                    "rules" => render_definitions_rules_tab(ctx),
                    "naming" => render_naming_tab(ctx),
                    "lists" => render_import_lists_tab(ctx),
                    _ => render_quality_profiles_tab(ctx),
                }),
            ),
            render_qp_editor_modal(ctx),
            render_cf_editor_modal(ctx),
            render_cf_import_modal(ctx),
            render_release_editor_modal(ctx),
            render_delay_editor_modal(ctx),
            render_import_list_editor_modal(ctx),
            render_trash_sync_modal(ctx),
            render_yaml_import_modal(ctx),
            render_delete_confirm_modal(ctx),
        ],
    )
}

#[inline(never)]
fn save_modal_req(
    ctx: ProfilesCtx,
    open: RwSignal<bool>,
    use_put: bool,
    ep: String,
    body: Value,
    ok_msg: &'static str,
) {
    spawn_local(async move {
        let res = if use_put {
            api_put(&ep, body).await
        } else {
            api_post(&ep, body).await
        };
        match res {
            Ok(_) => {
                open.set(false);
                ctx.app.toast("ok", ok_msg);
                ctx.local_tick.update(|n| *n += 1);
            }
            Err(e) => ctx.app.toast("danger", e.to_string()),
        }
    });
}

#[inline(never)]
fn run_trash_sync(ctx: ProfilesCtx, bid: String, dry_run: bool) {
    ctx.trash_syncing.set(bid.clone());
    spawn_local(async move {
        let res = api_post(
            &crate::api::fmt_wrap("/api/v1/policy/bundles/", &(url_encode(&bid)), "/sync"),
            json!({ "dry_run": dry_run }),
        )
        .await;
        ctx.trash_syncing.set(String::new());
        match res {
            Ok(v) => {
                ctx.trash_result.set(v);
                if !dry_run {
                    ctx.app.toast("ok", "TRaSH bundle synced");
                    if let Ok(b_v) = api_get("/api/v1/policy/bundles").await {
                        ctx.bundles
                            .set(arr_field(&b_v, &["bundles", "items"]).to_vec());
                    }
                    ctx.local_tick.update(|n| *n += 1);
                }
            }
            Err(e) => ctx.app.toast("danger", e.to_string()),
        }
    });
}

#[inline(never)]
fn run_yaml_import(ctx: ProfilesCtx, dry_run: bool) {
    let y = ctx.yaml_txt.get_untracked();
    spawn_local(async move {
        match api_post(
            "/api/v1/policy/import-yaml",
            json!({ "yaml": y, "dry_run": dry_run }),
        )
        .await
        {
            Ok(v) => {
                ctx.yaml_result.set(v);
                if !dry_run {
                    ctx.yaml_open.set(false);
                    ctx.app.toast("ok", "Recyclarr YAML imported");
                    ctx.local_tick.update(|n| *n += 1);
                }
            }
            Err(e) => ctx.app.toast("danger", e.to_string()),
        }
    });
}

fn open_qp_delete(ctx: ProfilesCtx, id: String, label: String) {
    let k = ctx.kind.get_untracked();
    let others: Vec<(String, String)> = ctx
        .qp
        .get_untracked()
        .into_iter()
        .filter_map(|p| {
            let pid = s_field(&p, &["id"]).to_string();
            let pname = s_field(&p, &["name"]).to_string();
            let pkind = s_field(&p, &["kind"]);
            if !pid.is_empty() && pid != id && (pkind.is_empty() || pkind == k) {
                Some((pid, pname))
            } else {
                None
            }
        })
        .collect();
    ctx.delete_reassign.set(
        others
            .first()
            .map(|(pid, _)| pid.clone())
            .unwrap_or_default(),
    );
    ctx.delete_ack.set(false);
    ctx.delete_err.set(String::new());
    ctx.delete_target.set(Some(DeleteTarget {
        kind: DeleteKind::QualityProfile,
        id,
        label,
        reassign_options: others,
    }));
}

fn open_simple_delete(ctx: ProfilesCtx, kind: DeleteKind, id: String, label: String) {
    ctx.delete_reassign.set(String::new());
    ctx.delete_ack.set(false);
    ctx.delete_err.set(String::new());
    ctx.delete_target.set(Some(DeleteTarget {
        kind,
        id,
        label,
        reassign_options: Vec::new(),
    }));
}

fn modal_wrap(
    open_sig: RwSignal<bool>,
    wide: bool,
    title: impl Fn() -> String + Send + Sync + 'static,
    subtitle: impl Fn() -> String + Send + Sync + 'static,
    body: impl Fn() -> AnyView + Send + Sync + 'static,
    foot: impl Fn() -> Option<AnyView> + Send + Sync + 'static,
) -> AnyView {
    modal_wrap_boxed(
        open_sig,
        wide,
        Box::new(title),
        Box::new(subtitle),
        Box::new(body),
        Box::new(foot),
    )
}

#[inline(never)]
fn modal_wrap_boxed(
    open_sig: RwSignal<bool>,
    wide: bool,
    title: Box<dyn Fn() -> String + Send + Sync>,
    subtitle: Box<dyn Fn() -> String + Send + Sync>,
    body: Box<dyn Fn() -> AnyView + Send + Sync>,
    foot: Box<dyn Fn() -> Option<AnyView> + Send + Sync>,
) -> AnyView {
    let card_cls = if wide {
        "modal-card wide"
    } else {
        "modal-card narrow"
    };
    sk::show_if(
        move || open_sig.get(),
        move || {
            modal_shell(
                "backdrop",
                card_cls,
                title(),
                subtitle(),
                Box::new(move || open_sig.set(false)),
                body(),
                foot(),
            )
        },
    )
}

#[inline(never)]
fn render_quality_profiles_tab(ctx: ProfilesCtx) -> AnyView {
    sk::dyn_v(move || {
        let profiles = ctx.qp.get();
        let kind = ctx.kind.get();
        let cfs = ctx.cfs.get();

        let k_add = kind.clone();
        let head = sk::card_head(
            if kind == "movie" {
                "Radarr Quality Profiles"
            } else {
                "Sonarr Quality Profiles"
            },
            "Qualities, upgrade cutoffs, and Custom Format score thresholds",
            vec![sk::btn(
                "btn sm primary",
                "+ Add Quality Profile",
                move || {
                    let cur_cfs = ctx.cfs.get_untracked();
                    ctx.qp_form.open_blank(&k_add, &cur_cfs);
                },
            )],
        );

        let body = if profiles.is_empty() {
            sk::empty_state(
                "No quality profiles configured",
                "Create a profile or sync a TRaSH Guides bundle above.",
            )
        } else {
            let cards: Vec<AnyView> = profiles
                .iter()
                .map(|row| {
                    let id = s_field(row, &["id"]).to_string();
                    let name = s_field(row, &["name"]).to_string();
                    let pj = row
                        .get("profile_json")
                        .filter(|v| v.is_object())
                        .unwrap_or(row);
                    let items = parse_qp_items(pj, &kind);
                    let upgrade_allowed = pj
                        .get("upgrade_allowed")
                        .or_else(|| pj.get("upgradeAllowed"))
                        .and_then(Value::as_bool)
                        .unwrap_or(true);
                    let cutoff_lbl = resolve_cutoff_label(row, pj, &kind, &items);
                    let min_cf = i_field(pj, &["min_format_score", "minFormatScore", "min_score"]);
                    let cut_cf = i_field(
                        pj,
                        &["cutoff_format_score", "cutoffFormatScore", "cutoff_score"],
                    );
                    let scores = extract_format_scores(pj);
                    let scored_count = if !cfs.is_empty() {
                        cfs.iter()
                            .filter(|c| cf_score_lookup(&scores, c) != 0)
                            .count()
                    } else {
                        scores.values().filter(|&&v| v != 0).count()
                    };

                    let allowed_names: Vec<String> = items
                        .iter()
                        .rev()
                        .filter(|it| it.allowed.get_untracked())
                        .map(QpItemRow::display_name_untracked)
                        .collect();
                    let total_allowed = allowed_names.len();
                    let mut pills: Vec<AnyView> = allowed_names
                        .into_iter()
                        .take(5)
                        .map(|qn| sk::span_t("badge", qn))
                        .collect();
                    if total_allowed > 5 {
                        pills.push(sk::span_t(
                            "badge mono",
                            crate::api::fmt_wrap("+", &(total_allowed - 5), " more"),
                        ));
                    }
                    if pills.is_empty() {
                        pills.push(sk::span_t("badge warn", "No qualities enabled".to_string()));
                    }

                    let row_edit = row.clone();
                    let row_clone = row.clone();
                    let row_click = row.clone();
                    let k_edit = kind.clone();
                    let k_clone = kind.clone();
                    let k_click = kind.clone();
                    let id_del = id.clone();
                    let name_del = name.clone();

                    let top_row = sk::el(
                        "row",
                        vec![
                            sk::el(
                                "mw-0 f-1",
                                vec![
                                    sk::strong_cls("trunc sensitive-text", name),
                                    sk::div_t(
                                        "field-hint",
                                        crate::api::fmt_pre("Upgrade until: ", &(cutoff_lbl)),
                                    ),
                                ],
                            ),
                            sk::status_badge(
                                if upgrade_allowed { "ok" } else { "info" },
                                if upgrade_allowed {
                                    "Upgrades Allowed".to_string()
                                } else {
                                    "Upgrades Disabled".to_string()
                                },
                            ),
                        ],
                    );

                    let meta_row = sk::el(
                        "flex wrap",
                        vec![
                            sk::span_t("badge mono", crate::api::fmt_pre("Min CF: ", &(min_cf))),
                            sk::span_t("badge mono", crate::api::fmt_pre("Cutoff CF: ", &(cut_cf))),
                            sk::span_t(
                                "badge info mono",
                                crate::api::fmt_suf(&(scored_count), " scored CFs"),
                            ),
                        ],
                    );

                    let actions = sk::el(
                        "flex wrap",
                        vec![
                            sk::btn("btn xs primary", "Edit", move || {
                                let cur_cfs = ctx.cfs.get_untracked();
                                ctx.qp_form
                                    .open_from_row(&row_edit, &k_edit, false, &cur_cfs);
                            }),
                            sk::btn("btn xs", "Clone", move || {
                                let cur_cfs = ctx.cfs.get_untracked();
                                ctx.qp_form
                                    .open_from_row(&row_clone, &k_clone, true, &cur_cfs);
                            }),
                            sk::btn("btn xs danger", "Delete", move || {
                                open_qp_delete(ctx, id_del.clone(), name_del.clone());
                            }),
                        ],
                    );

                    clickable_card(
                        vec![
                            top_row,
                            meta_row,
                            sk::el("flex wrap", pills),
                            stop_prop_flex(vec![actions]),
                        ],
                        Box::new(move || {
                            let cur_cfs = ctx.cfs.get_untracked();
                            ctx.qp_form
                                .open_from_row(&row_click, &k_click, false, &cur_cfs);
                        }),
                    )
                })
                .collect();
            sk::el("auto-grid", cards)
        };

        sk::el("card", vec![head, body])
    })
}

#[inline(never)]
fn render_qp_editor_modal(ctx: ProfilesCtx) -> AnyView {
    let f = ctx.qp_form;
    modal_wrap(
        f.open,
        true,
        move || {
            let n = f.name.get();
            if f.id.get().trim().is_empty() {
                "Add Quality Profile".to_string()
            } else {
                crate::api::fmt_pre("Edit Quality Profile — ", &(n))
            }
        },
        move || {
            crate::api::fmt_suf(
                &(if f.kind.get() == "movie" {
                    "Radarr Movie"
                } else {
                    "Sonarr TV"
                }),
                " profile · Priority ordering & Custom Format scoring",
            )
        },
        move || {
            let cutoff_select = sk::dyn_v(move || {
                let kind_s = f.kind.get();
                let items = f.items.get();
                let cur_cut = f.cutoff_id.get();
                let mut opts: Vec<(String, String)> = items
                    .iter()
                    .rev()
                    .filter(|it| it.allowed.get())
                    .map(|it| (it.id.to_string(), it.display_name_tracked()))
                    .collect();
                if opts.is_empty() {
                    opts = items
                        .iter()
                        .rev()
                        .map(|it| {
                            (
                                it.id.to_string(),
                                crate::api::fmt_suf(&(it.display_name_tracked()), " (disabled)"),
                            )
                        })
                        .collect();
                }
                if !opts.iter().any(|(id, _)| id == &cur_cut.to_string()) && cur_cut > 0 {
                    let lbl = lookup_quality_by_id(&kind_s, cur_cut)
                        .map(|m| m.title.to_string())
                        .unwrap_or_else(|| crate::api::fmt_wrap("Selected (", &(cur_cut), ")"));
                    opts.push((cur_cut.to_string(), lbl));
                }
                select_cb(
                    opts,
                    Box::new(move || f.cutoff_id.get().to_string()),
                    Box::new(move |val| {
                        if let Ok(cid) = val.parse::<u32>() {
                            f.cutoff_id.set(cid);
                        }
                    }),
                )
            });

            let general_grid = sk::el(
                "two-col",
                vec![
                    ctrl_field(
                        "Profile Name",
                        "",
                        sig_input("text", "e.g. UHD Bluray + WEB", f.name),
                    ),
                    ctrl_field("Language", "", sig_select(pair_opts(LANGUAGES), f.language)),
                    ctrl_field(
                        "Upgrade Until Quality",
                        "Stops upgrading once this quality/group is reached",
                        cutoff_select,
                    ),
                    ctrl_field(
                        "Min Format Score",
                        "Releases below this CF total are rejected",
                        sig_input("number", "0", f.min_format_score),
                    ),
                    ctrl_field(
                        "Cutoff Format Score",
                        "Target CF score before stopping upgrades",
                        sig_input("number", "1800", f.cutoff_format_score),
                    ),
                    ctrl_field(
                        "Min Upgrade Format Score",
                        "Minimum CF delta required to upgrade",
                        sig_input("number", "1", f.min_upgrade_format_score),
                    ),
                ],
            );

            let upg_toggle = sig_check("Upgrades Allowed", f.upgrade_allowed);

            let qualities_list = sk::dyn_v(move || {
                let items = f.items.get();
                let kind_s = f.kind.get();
                let len = items.len();
                let mut q_rows = Vec::with_capacity(len);
                for vec_idx in (0..len).rev() {
                    let item = items[vec_idx].clone();
                    let item_id = item.id;
                    let is_group = item.is_group();
                    let kind_row = kind_s.clone();
                    let item_cls = item.clone();
                    let item_cut_chk = item.clone();
                    let item_cut_btn = item.clone();
                    let kind_cut_btn = kind_s.clone();

                    let item_chk = item.clone();
                    let mut left_bits: Vec<AnyView> = vec![check_cb(
                        "Allow quality",
                        Box::new(move || item_chk.allowed.get()),
                        Box::new(move |b| {
                            item.allowed.set(b);
                            if !b && f.cutoff_id.get_untracked() == item_id {
                                if let Some(next_ok) = f
                                    .items
                                    .get_untracked()
                                    .iter()
                                    .rev()
                                    .find(|it| it.allowed.get_untracked())
                                {
                                    f.cutoff_id.set(next_ok.id);
                                }
                            }
                        }),
                    )];

                    if is_group {
                        left_bits.push(sk::span_t("badge accent", "Group".to_string()));
                        left_bits.push(sig_input("text", "Group Name", item.name));
                        let sub_pills: Vec<AnyView> = item
                            .items
                            .iter()
                            .map(|q| {
                                let t = lookup_quality_by_key(q)
                                    .map(|m| m.title.to_string())
                                    .unwrap_or_else(|| q.clone());
                                sk::span_t("badge", t)
                            })
                            .collect();
                        left_bits.push(sk::el("flex wrap", sub_pills));
                    } else {
                        left_bits.push(sk::strong_t(item.display_name_untracked()));
                        if let Some(ref q) = item.quality {
                            if let Some(m) = lookup_quality_by_key(q) {
                                left_bits.push(sk::span_t("badge mono", m.res_label.to_string()));
                            }
                        }
                    }

                    let kind_badge = kind_s.clone();
                    left_bits.push(sk::dyn_v(move || {
                        if item_cut_chk.matches_cutoff(&kind_badge, f.cutoff_id.get()) {
                            sk::span_t("badge ok", "Upgrade Until".to_string())
                        } else {
                            sk::empty()
                        }
                    }));

                    let mut right_bits: Vec<AnyView> = Vec::new();
                    if !is_group {
                        right_bits.push(sig_check("Group", item.selected));
                    } else {
                        right_bits.push(sk::btn("btn xs", "Ungroup", move || {
                            f.items.update(|list| {
                                if vec_idx >= list.len() {
                                    return;
                                }
                                let grp = list.remove(vec_idx);
                                let grp_allowed = grp.allowed.get_untracked();
                                let mut first_id = 0u32;
                                let k = f.kind.get_untracked();
                                for (offset, qk) in grp.items.into_iter().enumerate() {
                                    let row = QpItemRow::new_single(&k, &qk, grp_allowed);
                                    if offset == 0 {
                                        first_id = row.id;
                                    }
                                    list.insert(vec_idx + offset, row);
                                }
                                if f.cutoff_id.get_untracked() == grp.id && first_id > 0 {
                                    f.cutoff_id.set(first_id);
                                }
                            });
                        }));
                    }
                    right_bits.push(sk::dyn_v(move || {
                        if item_cut_btn.allowed.get()
                            && !item_cut_btn.matches_cutoff(&kind_cut_btn, f.cutoff_id.get())
                        {
                            sk::btn("btn xs", "Set Cutoff", move || f.cutoff_id.set(item_id))
                        } else {
                            sk::empty()
                        }
                    }));
                    right_bits.push(sk::btn_dis(
                        "btn xs",
                        "Up".to_string(),
                        vec_idx + 1 >= len,
                        move || {
                            f.items.update(|list| {
                                if vec_idx + 1 < list.len() {
                                    list.swap(vec_idx, vec_idx + 1);
                                }
                            });
                        },
                    ));
                    right_bits.push(sk::btn_dis(
                        "btn xs",
                        "Down".to_string(),
                        vec_idx == 0,
                        move || {
                            f.items.update(|list| {
                                if vec_idx > 0 {
                                    list.swap(vec_idx, vec_idx - 1);
                                }
                            });
                        },
                    ));

                    q_rows.push(sk::el_cls_dyn_boxed(
                        Box::new(move || {
                            if item_cls.matches_cutoff(&kind_row, f.cutoff_id.get()) {
                                "subbox row card-accent"
                            } else {
                                "subbox row p-8-10"
                            }
                        }),
                        vec![
                            sk::el("flex wrap f-1 mw-0", left_bits),
                            sk::el("flex wrap", right_bits),
                        ],
                    ));
                }
                sk::el("stack scroll-sm ofy-auto g-6", q_rows)
            });

            let group_controls = sk::el(
                "row",
                vec![
                    sk::el(
                        "flex wrap",
                        vec![
                            sig_input(
                                "text",
                                "New group name (e.g. WEB 1080p)",
                                f.group_name_draft,
                            ),
                            sk::btn_dyn(
                                || "btn xs primary",
                                move || {
                                    f.items.get().iter().filter(|it| it.selected.get()).count() < 2
                                },
                                move || {
                                    let n =
                                        f.items.get().iter().filter(|it| it.selected.get()).count();
                                    crate::api::fmt_wrap("Create Group (", &(n), ")")
                                },
                                move || {
                                    let k = f.kind.get_untracked();
                                    let cut = f.cutoff_id.get_untracked();
                                    let draft = f.group_name_draft.get_untracked();
                                    f.items.update(|list| {
                                        let idxs: Vec<usize> = list
                                            .iter()
                                            .enumerate()
                                            .filter(|(_, it)| it.selected.get_untracked())
                                            .map(|(i, _)| i)
                                            .collect();
                                        if idxs.len() < 2 {
                                            return;
                                        }
                                        let insert_at = idxs[0];
                                        let mut member_keys = Vec::new();
                                        let mut any_allowed = false;
                                        let mut had_cutoff = false;
                                        for &i in idxs.iter().rev() {
                                            let removed = list.remove(i);
                                            if removed.matches_cutoff(&k, cut) {
                                                had_cutoff = true;
                                            }
                                            any_allowed |= removed.allowed.get_untracked();
                                            if let Some(q) = removed.quality {
                                                member_keys.push(q);
                                            }
                                            member_keys.extend(removed.items);
                                        }
                                        member_keys.reverse();
                                        let next_gid = list
                                            .iter()
                                            .map(|it| it.id)
                                            .max()
                                            .unwrap_or(999)
                                            .max(999)
                                            + 1;
                                        let gname = if draft.trim().is_empty() {
                                            crate::api::fmt_pre("Quality Group ", &(next_gid))
                                        } else {
                                            draft.trim().to_string()
                                        };
                                        list.insert(
                                            insert_at.min(list.len()),
                                            QpItemRow::new_group(
                                                next_gid,
                                                gname,
                                                member_keys,
                                                any_allowed,
                                            ),
                                        );
                                        if had_cutoff {
                                            f.cutoff_id.set(next_gid);
                                        }
                                    });
                                    f.group_name_draft.set(String::new());
                                },
                            ),
                        ],
                    ),
                    sk::dyn_v(move || {
                        let existing: BTreeSet<String> = f
                            .items
                            .get()
                            .iter()
                            .flat_map(|it| {
                                let mut ks = it.items.clone();
                                if let Some(ref q) = it.quality {
                                    ks.push(q.clone());
                                }
                                ks
                            })
                            .collect();
                        let opts: Vec<(String, String)> = QUALITIES
                            .iter()
                            .filter(|q| q.serde_key != "unknown" && !existing.contains(q.serde_key))
                            .map(|q| (q.serde_key.to_string(), q.title.to_string()))
                            .collect();
                        if opts.is_empty() {
                            return sk::empty();
                        }
                        let mut full = vec![("".to_string(), "+ Add quality...".to_string())];
                        full.extend(opts);
                        select_cb(
                            full,
                            Box::new(String::new),
                            Box::new(move |qk| {
                                if qk.is_empty() {
                                    return;
                                }
                                let k = f.kind.get_untracked();
                                f.items.update(|list| {
                                    list.push(QpItemRow::new_single(&k, &qk, true));
                                });
                            }),
                        )
                    }),
                ],
            );

            let qualities_card = sk::el(
                "subbox stack",
                vec![
                    sk::el(
                        "row",
                        vec![
                            sk::strong_t("Qualities & Groups (Top = Highest Priority)".to_string()),
                            sk::dyn_v(move || {
                                sk::span_t(
                                    "field-hint",
                                    crate::api::fmt_suf(&(f.items.get().len()), " entries"),
                                )
                            }),
                        ],
                    ),
                    group_controls,
                    qualities_list,
                ],
            );

            let cf_scores_list = sk::dyn_v(move || {
                let cfs = ctx.cfs.get();
                let scores_map = f.cf_scores.get();
                let q = f.cf_search.get().trim().to_ascii_lowercase();
                let filt = f.cf_filter.get();
                let rows: Vec<AnyView> = cfs
                    .iter()
                    .filter_map(|cf| {
                        let cid = s_field(cf, &["id"]).to_string();
                        let cname = s_field(cf, &["name"]).to_string();
                        if !q.is_empty() && !cname.to_ascii_lowercase().contains(&q) {
                            return None;
                        }
                        let score_sig = scores_map.get(&cid).copied()?;
                        let cur_n: i32 = score_sig.get_untracked().trim().parse().unwrap_or(0);
                        if filt == "scored" && cur_n == 0 {
                            return None;
                        }
                        let spec_cnt = arr_field(cf, &["specs_json", "specifications"]).len();
                        Some(sk::el(
                            "subbox row",
                            vec![
                                sk::el(
                                    "mw-0 f-1",
                                    vec![sk::el(
                                        "flex wrap",
                                        vec![
                                            sk::strong_cls("trunc sensitive-text", cname),
                                            sk::span_t(
                                                "badge mono",
                                                crate::api::fmt_suf(&(spec_cnt), " specs"),
                                            ),
                                            sk::dyn_v(move || {
                                                let n: i32 =
                                                    score_sig.get().trim().parse().unwrap_or(0);
                                                if n > 0 {
                                                    sk::span_t(
                                                        "badge ok mono",
                                                        crate::api::fmt_one(
                                                            &(crate::api::SignedVal(&(n))),
                                                        ),
                                                    )
                                                } else if n < 0 {
                                                    sk::span_t(
                                                        "badge danger mono",
                                                        crate::api::fmt_one(
                                                            &(crate::api::SignedVal(&(n))),
                                                        ),
                                                    )
                                                } else {
                                                    sk::empty()
                                                }
                                            }),
                                        ],
                                    )],
                                ),
                                sk::input_sig("number", "w-110", "", score_sig),
                            ],
                        ))
                    })
                    .collect();

                if rows.is_empty() {
                    sk::div_t("field-hint", "No matching custom formats.".to_string())
                } else {
                    sk::el("stack scroll-sm ofy-auto g-6", rows)
                }
            });

            let cf_scores_card = sk::el(
                "subbox stack",
                vec![
                    sk::el(
                        "row",
                        vec![
                            sk::strong_t("Custom Format Scores".to_string()),
                            sk::el(
                                "flex wrap",
                                vec![
                                    sk::input_sig(
                                        "search",
                                        "input-sm w-190",
                                        "Filter custom formats...",
                                        f.cf_search,
                                    ),
                                    sk::segmented(
                                        vec![("all", "All"), ("scored", "Scored Only")],
                                        f.cf_filter,
                                    ),
                                    sk::btn("btn xs", "Reset to 0", move || {
                                        for sig in f.cf_scores.get_untracked().values() {
                                            sig.set("0".to_string());
                                        }
                                        f.extra_scores.update(|m| {
                                            for v in m.values_mut() {
                                                *v = 0;
                                            }
                                        });
                                    }),
                                ],
                            ),
                        ],
                    ),
                    cf_scores_list,
                ],
            );

            sk::el(
                "stack",
                vec![general_grid, upg_toggle, qualities_card, cf_scores_card],
            )
        },
        move || {
            Some(sk::el(
                "flex wrap",
                vec![
                    sk::btn("btn", "Cancel", move || f.open.set(false)),
                    sk::btn("btn primary", "Save Quality Profile", move || {
                        match f.build_payload() {
                            Ok(body) => save_modal_req(
                                ctx,
                                f.open,
                                false,
                                "/api/v1/profiles/quality".to_string(),
                                body,
                                "Quality profile saved",
                            ),
                            Err(msg) => ctx.app.toast("warn", msg),
                        }
                    }),
                ],
            ))
        },
    )
}

#[inline(never)]
fn render_custom_formats_tab(ctx: ProfilesCtx) -> AnyView {
    let head = sk::card_head(
        "Custom Formats",
        "Match releases by title regex, group, codec, HDR, language, size & flags",
        vec![
            sk::input_sig(
                "search",
                "input-sm w-220",
                "Search custom formats...",
                ctx.cf_search,
            ),
            sk::btn("btn sm", "Import JSON", move || {
                ctx.cf_import_txt.set(String::new());
                ctx.cf_import_open.set(true);
            }),
            sk::btn("btn sm primary", "+ Add Custom Format", move || {
                let k = ctx.kind.get_untracked();
                ctx.cf_form.open_blank(&k);
            }),
        ],
    );

    let grid = sk::dyn_v(move || {
        let cfs = ctx.cfs.get();
        let kind = ctx.kind.get();
        let q = ctx.cf_search.get().trim().to_ascii_lowercase();
        let filtered: Vec<Value> = cfs
            .into_iter()
            .filter(|c| q.is_empty() || s_field(c, &["name"]).to_ascii_lowercase().contains(&q))
            .collect();

        if filtered.is_empty() {
            return sk::empty_state(
                if q.is_empty() {
                    "No custom formats yet"
                } else {
                    "No matching custom formats"
                },
                "Add a custom format manually, import JSON, or sync TRaSH Guides.",
            );
        }

        let cards: Vec<AnyView> = filtered
            .into_iter()
            .map(|c| {
                let id = s_field(&c, &["id"]).to_string();
                let name = s_field(&c, &["name"]).to_string();
                let rename_inc = b_field(
                    &c,
                    &["include_when_renaming", "includeCustomFormatWhenRenaming"],
                );
                let score = c
                    .get("default_score")
                    .or_else(|| c.get("score"))
                    .and_then(Value::as_i64);
                let specs = arr_field(&c, &["specs_json", "specifications", "specs"]).to_vec();
                let spec_pills: Vec<AnyView> = specs
                    .iter()
                    .take(4)
                    .map(|sp| {
                        let sn = s_field(sp, &["name"]);
                        let neg = b_field(sp, &["negate"]);
                        let req = b_field(sp, &["required"]);
                        let lbl = crate::api::sbuf!(
                            if neg { "NOT " } else { "" },
                            sn,
                            if req { " *" } else { "" }
                        );
                        sk::span_t("badge", lbl)
                    })
                    .collect();

                let c_edit = c.clone();
                let c_clone = c.clone();
                let c_click = c.clone();
                let k_edit = kind.clone();
                let k_clone = kind.clone();
                let k_click = kind.clone();
                let id_del = id.clone();
                let name_del = name.clone();

                let mut badges = Vec::new();
                if let Some(sc) = score {
                    let cls = if sc > 0 {
                        "badge ok mono"
                    } else if sc < 0 {
                        "badge danger mono"
                    } else {
                        "badge mono"
                    };
                    badges.push(sk::span_t(
                        cls,
                        crate::api::fmt_one(&(crate::api::SignedVal(&(sc)))),
                    ));
                }
                badges.push(sk::span_t(
                    "badge mono",
                    crate::api::fmt_suf(&(specs.len()), " specs"),
                ));
                if rename_inc {
                    badges.push(sk::span_t("badge accent", "Rename".to_string()));
                }

                clickable_card(
                    vec![
                        sk::el(
                            "row",
                            vec![
                                sk::el(
                                    "mw-0 f-1",
                                    vec![sk::strong_cls("trunc sensitive-text", name)],
                                ),
                                sk::el("flex wrap", badges),
                            ],
                        ),
                        sk::el("flex wrap", spec_pills),
                        stop_prop_flex(vec![
                            sk::btn("btn xs primary", "Edit", move || {
                                ctx.cf_form.apply_value(&c_edit, &k_edit, false, false);
                            }),
                            sk::btn("btn xs", "Clone", move || {
                                ctx.cf_form.apply_value(&c_clone, &k_clone, true, false);
                            }),
                            sk::btn("btn xs danger", "Delete", move || {
                                open_simple_delete(
                                    ctx,
                                    DeleteKind::CustomFormat,
                                    id_del.clone(),
                                    name_del.clone(),
                                );
                            }),
                        ]),
                    ],
                    Box::new(move || {
                        ctx.cf_form.apply_value(&c_click, &k_click, false, false);
                    }),
                )
            })
            .collect();
        sk::el("auto-grid", cards)
    });

    sk::el("card", vec![head, grid])
}

fn render_cf_spec_value_inputs(sp: CfSpecRow) -> AnyView {
    sk::dyn_v(move || match sp.kind.get().as_str() {
        "release_title" | "release_group" | "edition" => ctrl_field(
            "Regex Pattern (case-insensitive)",
            "",
            sig_input("text", r"\b(dv|dovi)\b", sp.pattern),
        ),
        "source" => ctrl_field(
            "Source",
            "",
            sig_select(pair_opts(QUALITY_SOURCES), sp.source),
        ),
        "resolution" => ctrl_field(
            "Resolution",
            "",
            sig_select(pair_opts(QUALITY_RESOLUTIONS), sp.resolution),
        ),
        "quality_modifier" => ctrl_field(
            "Quality Modifier",
            "",
            sig_select(pair_opts(QUALITY_MODIFIERS), sp.modifier),
        ),
        "language" => sk::el(
            "two-col",
            vec![
                ctrl_field(
                    "Language",
                    "",
                    sig_select(pair_opts(LANGUAGES), sp.language),
                ),
                sig_check("Except Language", sp.except_language),
            ],
        ),
        "indexer_flag" => ctrl_field(
            "Indexer Flag",
            "",
            sig_select(pair_opts(INDEXER_FLAGS), sp.flag),
        ),
        "size" => sk::el(
            "two-col",
            vec![
                ctrl_field("Min Size (GB)", "", sig_input("number", "0", sp.min_gb)),
                ctrl_field("Max Size (GB)", "", sig_input("number", "100", sp.max_gb)),
            ],
        ),
        "release_type" => ctrl_field(
            "Release Type",
            "",
            sig_select(pair_opts(RELEASE_TYPES), sp.release_type),
        ),
        "year" => sk::el(
            "two-col",
            vec![
                ctrl_field("Min Year", "", sig_input("number", "2000", sp.year_min)),
                ctrl_field("Max Year", "", sig_input("number", "2026", sp.year_max)),
            ],
        ),
        _ => sk::empty(),
    })
}

#[inline(never)]
fn render_cf_editor_modal(ctx: ProfilesCtx) -> AnyView {
    let f = ctx.cf_form;
    modal_wrap(
        f.open,
        true,
        move || {
            let n = f.name.get();
            if f.id.get().trim().is_empty() {
                "Add Custom Format".to_string()
            } else {
                crate::api::fmt_pre("Edit Custom Format — ", &(n))
            }
        },
        || {
            "OR within identical types, AND across different types (Sonarr/Radarr semantics)"
                .to_string()
        },
        move || {
            let mode_bar = sk::el(
                "row",
                vec![
                    sk::el(
                        "flex wrap",
                        vec![
                            sk::btn_dyn(
                                move || {
                                    if f.json_mode.get() {
                                        "btn xs"
                                    } else {
                                        "btn xs primary"
                                    }
                                },
                                || false,
                                || "Visual Builder".to_string(),
                                move || f.json_mode.set(false),
                            ),
                            sk::btn_dyn(
                                move || {
                                    if f.json_mode.get() {
                                        "btn xs primary"
                                    } else {
                                        "btn xs"
                                    }
                                },
                                || false,
                                || "JSON Import / Export".to_string(),
                                move || {
                                    f.refresh_json();
                                    f.json_mode.set(true);
                                },
                            ),
                        ],
                    ),
                    sk::show_if(
                        move || f.json_mode.get(),
                        move || {
                            sk::btn("btn xs", "Copy JSON", move || {
                                copy_to_clipboard(
                                    ctx.app,
                                    f.raw_json.get_untracked(),
                                    "Custom Format JSON copied",
                                );
                            })
                        },
                    ),
                ],
            );

            let content = sk::dyn_v(move || {
                if f.json_mode.get() {
                    return sk::el(
                        "stack",
                        vec![
                            sk::div_t(
                                "field-hint",
                                "Paste TRaSH Guides, Sonarr/Radarr v3, or Monarr JSON and apply to the builder."
                                    .to_string(),
                            ),
                            sk::textarea_sig("14", "mono", "{}", f.raw_json),
                            sk::btn("btn sm primary", "Apply JSON to Builder", move || {
                                let raw = f.raw_json.get_untracked();
                                let k = f.kind.get_untracked();
                                match crate::json_lite::from_str(&raw) {
                                    Ok(v) => {
                                        f.apply_value(&v, &k, false, true);
                                        ctx.app.toast("ok", "Applied JSON to builder");
                                    }
                                    Err(e) => ctx.app.toast("danger", crate::api::fmt_pre("Invalid JSON: ", &(e))),
                                }
                            }),
                        ],
                    );
                }

                let top_fields = sk::el(
                    "two-col",
                    vec![
                        ctrl_field("Name", "", sig_input("text", "e.g. DV (WEBDL)", f.name)),
                        ctrl_field(
                            "Default Score (Optional)",
                            "",
                            sig_input("number", "e.g. 1500", f.default_score),
                        ),
                    ],
                );
                let rename_chk = sig_check(
                    "Include Custom Format When Renaming",
                    f.include_when_renaming,
                );

                let cond_list = sk::dyn_v(move || {
                    let specs = f.specs.get();
                    let spec_cnt = specs.len();
                    let spec_opts = pair_opts(CF_SPEC_KINDS);
                    let cards: Vec<AnyView> = specs
                        .into_iter()
                        .enumerate()
                        .map(|(idx, sp)| {
                            sk::el(
                                "subbox stack",
                                vec![
                                    sk::el(
                                        "two-col",
                                        vec![
                                            ctrl_field(
                                                "Condition Name",
                                                "",
                                                sig_input("text", "Dolby Vision", sp.name),
                                            ),
                                            ctrl_field(
                                                "Condition Type",
                                                "",
                                                sig_select(spec_opts.clone(), sp.kind),
                                            ),
                                        ],
                                    ),
                                    render_cf_spec_value_inputs(sp),
                                    sk::el(
                                        "row",
                                        vec![
                                            sk::el(
                                                "flex wrap",
                                                vec![
                                                    sig_check("Negate", sp.negate),
                                                    sig_check("Required", sp.required),
                                                ],
                                            ),
                                            sk::btn_dis(
                                                "btn xs danger",
                                                "Remove".to_string(),
                                                spec_cnt <= 1,
                                                move || {
                                                    f.specs.update(|list| {
                                                        if list.len() > 1 && idx < list.len() {
                                                            list.remove(idx);
                                                        }
                                                    });
                                                },
                                            ),
                                        ],
                                    ),
                                ],
                            )
                        })
                        .collect();
                    sk::el("stack", cards)
                });

                let cond_section = sk::el(
                    "stack",
                    vec![
                        sk::el(
                            "row",
                            vec![
                                sk::dyn_v(move || {
                                    sk::strong_t(crate::api::fmt_wrap(
                                        "Conditions (",
                                        &(f.specs.get().len()),
                                        ")",
                                    ))
                                }),
                                sk::btn("btn xs primary", "+ Add Condition", move || {
                                    f.specs.update(|list| list.push(CfSpecRow::new_default()));
                                }),
                            ],
                        ),
                        cond_list,
                    ],
                );

                sk::el("stack", vec![top_fields, rename_chk, cond_section])
            });

            sk::el("stack", vec![mode_bar, content])
        },
        move || {
            Some(sk::el(
                "flex wrap",
                vec![
                    sk::btn("btn", "Cancel", move || f.open.set(false)),
                    sk::btn("btn primary", "Save Custom Format", move || {
                        let body = if f.json_mode.get_untracked() {
                            match crate::json_lite::from_str(&f.raw_json.get_untracked()) {
                                Ok(mut v) => {
                                    if let Some(o) = v.as_object_mut() {
                                        o.entry("kind".to_string())
                                            .or_insert_with(|| json!(f.kind.get_untracked()));
                                    }
                                    Ok(v)
                                }
                                Err(e) => Err(crate::api::fmt_pre("Invalid JSON: ", &(e))),
                            }
                        } else {
                            f.to_payload()
                        };
                        match body {
                            Ok(payload) => save_modal_req(
                                ctx,
                                f.open,
                                false,
                                "/api/v1/profiles/custom-formats".to_string(),
                                payload,
                                "Custom format saved",
                            ),
                            Err(msg) => ctx.app.toast("warn", msg),
                        }
                    }),
                ],
            ))
        },
    )
}

#[inline(never)]
fn render_cf_import_modal(ctx: ProfilesCtx) -> AnyView {
    modal_wrap(
        ctx.cf_import_open,
        false,
        || "Import Custom Format JSON".to_string(),
        String::new,
        move || {
            sk::el(
                "stack",
                vec![
                    sk::div_t(
                        "field-hint",
                        "Paste a single TRaSH Guides / Sonarr / Radarr Custom Format JSON object, or an array of objects."
                            .to_string(),
                    ),
                    sk::textarea_sig(
                        "10",
                        "mono",
                        r#"{"name": "TrueHD ATMOS", "specifications": [...]}"#,
                        ctx.cf_import_txt,
                    ),
                ],
            )
        },
        move || {
            Some(sk::el(
                "flex wrap",
                vec![
                    sk::btn("btn", "Cancel", move || ctx.cf_import_open.set(false)),
                    sk::btn("btn primary", "Import JSON", move || {
                        let raw = ctx.cf_import_txt.get_untracked();
                        let kind = ctx.kind.get_untracked();
                        let parsed = match crate::json_lite::from_str(&raw) {
                            Ok(v) => v,
                            Err(e) => {
                                ctx.app
                                    .toast("danger", crate::api::fmt_pre("Invalid JSON: ", &(e)));
                                return;
                            }
                        };
                        let items: Vec<Value> = if let Some(arr) = parsed.as_array() {
                            arr.clone()
                        } else {
                            vec![parsed]
                        };
                        if items.is_empty() {
                            ctx.app.toast("warn", "JSON array is empty");
                            return;
                        }
                        spawn_local(async move {
                            let mut ok_n = 0usize;
                            let mut first_err: Option<String> = None;
                            for mut item in items {
                                if let Some(o) = item.as_object_mut() {
                                    o.insert("kind".to_string(), json!(kind));
                                }
                                match api_post("/api/v1/profiles/custom-formats", item).await {
                                    Ok(_) => ok_n += 1,
                                    Err(e) => {
                                        if first_err.is_none() {
                                            first_err = Some(e.to_string());
                                        }
                                    }
                                }
                            }
                            if let Some(err) = first_err {
                                ctx.app.toast(
                                    "danger",
                                    crate::api::sbuf!("Imported ", ok_n, "; error: ", err),
                                );
                            } else {
                                ctx.cf_import_open.set(false);
                                ctx.app.toast(
                                    "ok",
                                    crate::api::fmt_wrap("Imported ", &(ok_n), " custom format(s)"),
                                );
                            }
                            ctx.local_tick.update(|n| *n += 1);
                        });
                    }),
                ],
            ))
        },
    )
}

fn qd_input(
    ty: &'static str,
    sig: RwSignal<String>,
    dirty: RwSignal<bool>,
    ph: &'static str,
) -> AnyView {
    view! {
        <input
            type=ty
            placeholder=ph
            prop:value=move || sig.get()
            on:input=move |ev| {
                sig.set(event_target_value(&ev));
                dirty.set(true);
            }
        />
    }
    .into_any()
}

#[inline(never)]
fn render_definitions_rules_tab(ctx: ProfilesCtx) -> AnyView {
    let qd_card = sk::el(
        "card",
        vec![
            sk::card_head(
                "Quality Definitions (MB/min)",
                "Size limits per minute of runtime (0 Max = Unlimited)",
                vec![
                    sk::btn_dyn(
                        || "btn sm",
                        move || !ctx.qdefs.get().iter().any(|r| r.dirty.get()),
                        || "Reset".to_string(),
                        move || ctx.local_tick.update(|n| *n += 1),
                    ),
                    sk::btn_dyn(
                        || "btn sm primary",
                        move || !ctx.qdefs.get().iter().any(|r| r.dirty.get()),
                        move || {
                            let n = ctx.qdefs.get().iter().filter(|r| r.dirty.get()).count();
                            if n > 0 {
                                crate::api::fmt_wrap("Save Definitions (", &(n), ")")
                            } else {
                                "Save Definitions".to_string()
                            }
                        },
                        move || {
                            let k_cur = ctx.kind.get_untracked();
                            let dirty_rows: Vec<QdRowData> = ctx
                                .qdefs
                                .get_untracked()
                                .into_iter()
                                .filter(|r| r.dirty.get_untracked())
                                .collect();
                            if dirty_rows.is_empty() {
                                return;
                            }
                            let mut payloads = Vec::with_capacity(dirty_rows.len());
                            for r in &dirty_rows {
                                let Ok(min_sz) = r.min_size.get_untracked().trim().parse::<f64>()
                                else {
                                    ctx.app.toast(
                                        "warn",
                                        crate::api::fmt_pre(
                                            "Invalid Min size for ",
                                            &(r.quality_name),
                                        ),
                                    );
                                    return;
                                };
                                let Ok(pref_sz) =
                                    r.preferred_size.get_untracked().trim().parse::<f64>()
                                else {
                                    ctx.app.toast(
                                        "warn",
                                        crate::api::fmt_pre(
                                            "Invalid Preferred size for ",
                                            &(r.quality_name),
                                        ),
                                    );
                                    return;
                                };
                                let Ok(max_sz) = r.max_size.get_untracked().trim().parse::<f64>()
                                else {
                                    ctx.app.toast(
                                        "warn",
                                        crate::api::fmt_pre(
                                            "Invalid Max size for ",
                                            &(r.quality_name),
                                        ),
                                    );
                                    return;
                                };
                                if min_sz < 0.0
                                    || pref_sz < 0.0
                                    || max_sz < 0.0
                                    || (max_sz > 0.0 && min_sz > max_sz)
                                {
                                    ctx.app.toast(
                                        "warn",
                                        crate::api::fmt_pre(
                                            "Invalid size bounds for ",
                                            &(r.quality_name),
                                        ),
                                    );
                                    return;
                                }
                                payloads.push(json!({
                                    "kind": k_cur,
                                    "id": r.id,
                                    "quality": { "id": r.id },
                                    "title": r.title.get_untracked().trim(),
                                    "minSize": min_sz,
                                    "preferredSize": pref_sz,
                                    "maxSize": max_sz,
                                }));
                            }
                            spawn_local(async move {
                                let mut saved = 0usize;
                                let mut first_err: Option<String> = None;
                                for p in payloads {
                                    match api_put("/api/v1/profiles/quality-definitions", p).await {
                                        Ok(_) => saved += 1,
                                        Err(e) => {
                                            if first_err.is_none() {
                                                first_err = Some(e.to_string());
                                            }
                                        }
                                    }
                                }
                                if let Some(err) = first_err {
                                    ctx.app.toast(
                                        "danger",
                                        crate::api::sbuf!("Saved ", saved, "; error: ", err),
                                    );
                                } else {
                                    ctx.app.toast(
                                        "ok",
                                        crate::api::fmt_wrap(
                                            "Saved ",
                                            &(saved),
                                            " quality definition(s)",
                                        ),
                                    );
                                }
                                ctx.local_tick.update(|n| *n += 1);
                            });
                        },
                    ),
                ],
            ),
            sk::dyn_v(move || {
                let defs = ctx.qdefs.get();
                if defs.is_empty() {
                    return sk::empty_state("No quality definitions loaded", "");
                }
                let qd_rows: Vec<AnyView> = defs
                    .into_iter()
                    .map(|d| {
                        let res_hint = if d.res > 0 {
                            crate::api::sbuf!(d.res, "p · ", d.source)
                        } else {
                            d.source
                        };
                        let dirty = d.dirty;
                        sk::tr_cells(vec![
                            sk::td_v(
                                "",
                                sk::el(
                                    "",
                                    vec![
                                        sk::strong_t(d.quality_name),
                                        sk::div_t("field-hint mono", res_hint),
                                    ],
                                ),
                            ),
                            sk::td_v("", qd_input("text", d.title, dirty, "Title")),
                            sk::td_v("", qd_input("number", d.min_size, dirty, "0")),
                            sk::td_v("", qd_input("number", d.preferred_size, dirty, "95")),
                            sk::td_v("", qd_input("number", d.max_size, dirty, "0")),
                            sk::td_v(
                                "",
                                sk::dyn_v(move || {
                                    if dirty.get() {
                                        sk::span_t("badge warn", "Modified".to_string())
                                    } else {
                                        sk::span_t("badge", "Saved".to_string())
                                    }
                                }),
                            ),
                        ])
                    })
                    .collect();

                sk::el(
                    "scroll-md ofy-auto",
                    vec![sk::table_view(
                        &[
                            "Quality",
                            "Title",
                            "Min MB/min",
                            "Preferred",
                            "Max (0 = ∞)",
                            "State",
                        ],
                        qd_rows,
                    )],
                )
            }),
        ],
    );

    let rules_row = sk::dyn_v(move || {
        let kind = ctx.kind.get();
        let k_rel = kind.clone();
        let rels = ctx.release_profiles.get();
        let rel_card = sk::el(
            "card",
            vec![
                sk::card_head(
                    "Release Profiles",
                    "Must-contain & must-not-contain release terms (plain text or /regex/i)",
                    vec![sk::btn(
                        "btn sm primary",
                        "+ Add Release Profile",
                        move || {
                            ctx.rel_form.open_blank(&k_rel);
                        },
                    )],
                ),
                if rels.is_empty() {
                    sk::empty_state("No release profiles configured", "")
                } else {
                    let rows: Vec<AnyView> = rels
                        .into_iter()
                        .map(|r| {
                            let id = s_field(&r, &["id"]).to_string();
                            let name = s_field(&r, &["name"]).to_string();
                            let pj = r
                                .get("profile_json")
                                .filter(|v| v.is_object())
                                .unwrap_or(&r);
                            let enabled =
                                r.get("enabled")
                                    .and_then(Value::as_bool)
                                    .unwrap_or_else(|| {
                                        pj.get("enabled").and_then(Value::as_bool).unwrap_or(true)
                                    });
                            let req_n = arr_field(pj, &["required"]).len();
                            let ign_n = arr_field(pj, &["ignored"]).len();
                            let tags_n = arr_field(pj, &["tags"]).len();
                            let r_edit = r.clone();
                            let k_e = kind.clone();
                            let id_d = id.clone();
                            let name_d = name.clone();
                            sk::el(
                                "subbox row",
                                vec![
                                    sk::el(
                                        "mw-0 f-1",
                                        vec![
                                            sk::el(
                                                "flex wrap",
                                                vec![
                                                    sk::strong_t(name),
                                                    sk::status_badge(
                                                        if enabled { "ok" } else { "info" },
                                                        if enabled {
                                                            "Enabled".to_string()
                                                        } else {
                                                            "Disabled".to_string()
                                                        },
                                                    ),
                                                ],
                                            ),
                                            sk::div_t(
                                                "field-hint mono",
                                                crate::api::sbuf!(
                                                    "Must contain: ",
                                                    req_n,
                                                    " · Ignored: ",
                                                    ign_n,
                                                    " · Tags: ",
                                                    tags_n
                                                ),
                                            ),
                                        ],
                                    ),
                                    sk::el(
                                        "flex wrap",
                                        vec![
                                            sk::btn("btn xs", "Edit", move || {
                                                ctx.rel_form.open_from_row(&r_edit, &k_e);
                                            }),
                                            sk::btn("btn xs danger", "Delete", move || {
                                                open_simple_delete(
                                                    ctx,
                                                    DeleteKind::ReleaseProfile,
                                                    id_d.clone(),
                                                    name_d.clone(),
                                                );
                                            }),
                                        ],
                                    ),
                                ],
                            )
                        })
                        .collect();
                    sk::el("stack", rows)
                },
            ],
        );

        let k_del = kind.clone();
        let dels = ctx.delay_profiles.get();
        let del_card = sk::el(
            "card",
            vec![
                sk::card_head(
                    "Delay Profiles",
                    "Protocol preference, grab wait timers & quality/CF bypass rules",
                    vec![sk::btn(
                        "btn sm primary",
                        "+ Add Delay Profile",
                        move || {
                            ctx.del_form.open_blank(&k_del);
                        },
                    )],
                ),
                if dels.is_empty() {
                    sk::empty_state("No delay profiles configured", "")
                } else {
                    let rows: Vec<AnyView> = dels
                        .into_iter()
                        .map(|d| {
                            let id = s_field(&d, &["id"]).to_string();
                            let name = s_field(&d, &["name"]).to_string();
                            let order = i_field(&d, &["order_index"]);
                            let pj = d
                                .get("profile_json")
                                .filter(|v| v.is_object())
                                .unwrap_or(&d);
                            let pref_raw =
                                s_field(pj, &["preferred_protocol", "preferredProtocol"]);
                            let pref = if pref_raw.is_empty() {
                                "torrent"
                            } else {
                                pref_raw
                            };
                            let t_mins = i_field(pj, &["torrent_delay_mins", "torrentDelay"]);
                            let u_mins = i_field(pj, &["usenet_delay_mins", "usenetDelay"]);
                            let d_edit = d.clone();
                            let k_e = kind.clone();
                            let id_d = id.clone();
                            let name_d = name.clone();
                            sk::el(
                                "subbox row",
                                vec![
                                    sk::el(
                                        "mw-0 f-1",
                                        vec![
                                            sk::el(
                                                "flex wrap",
                                                vec![
                                                    sk::strong_t(name),
                                                    sk::span_t(
                                                        "badge mono",
                                                        crate::api::fmt_pre("#", &(order)),
                                                    ),
                                                    sk::span_t(
                                                        "badge accent",
                                                        crate::api::fmt_pre("Prefer ", &(pref)),
                                                    ),
                                                ],
                                            ),
                                            sk::div_t(
                                                "field-hint mono",
                                                crate::api::sbuf!(
                                                    "Torrent: ",
                                                    t_mins,
                                                    "m · Usenet: ",
                                                    u_mins,
                                                    "m"
                                                ),
                                            ),
                                        ],
                                    ),
                                    sk::el(
                                        "flex wrap",
                                        vec![
                                            sk::btn("btn xs", "Edit", move || {
                                                ctx.del_form.open_from_row(&d_edit, &k_e);
                                            }),
                                            sk::btn("btn xs danger", "Delete", move || {
                                                open_simple_delete(
                                                    ctx,
                                                    DeleteKind::DelayProfile,
                                                    id_d.clone(),
                                                    name_d.clone(),
                                                );
                                            }),
                                        ],
                                    ),
                                ],
                            )
                        })
                        .collect();
                    sk::el("stack", rows)
                },
            ],
        );

        sk::el("two-col", vec![rel_card, del_card])
    });

    sk::el("stack", vec![qd_card, rules_row])
}

#[inline(never)]
fn render_release_editor_modal(ctx: ProfilesCtx) -> AnyView {
    let f = ctx.rel_form;
    modal_wrap(
        f.open,
        false,
        move || {
            let n = f.name.get();
            if f.id.get().trim().is_empty() {
                "Add Release Profile".to_string()
            } else {
                crate::api::fmt_pre("Edit Release Profile — ", &(n))
            }
        },
        String::new,
        move || {
            sk::el(
                "stack",
                vec![
                    sk::el(
                        "two-col",
                        vec![
                            ctrl_field(
                                "Name",
                                "",
                                sig_input("text", "e.g. Avoid LQ Groups", f.name),
                            ),
                            ctrl_field(
                                "Indexer IDs (CSV, optional)",
                                "",
                                sig_input("text", "btn-rpc, ptp", f.indexer_ids),
                            ),
                        ],
                    ),
                    sig_check("Enabled", f.enabled),
                    ctrl_field(
                        "Must Contain (one per line or comma-separated)",
                        "Supports substrings or /regex/i",
                        sk::textarea_sig("3", "mono", "/x265|hevc/i", f.required),
                    ),
                    ctrl_field(
                        "Must Not Contain (one per line or comma-separated)",
                        "Releases matching any term here are rejected",
                        sk::textarea_sig("3", "mono", r"YIFY, BrRip, /\.cam\./i", f.ignored),
                    ),
                    sk::el(
                        "two-col",
                        vec![
                            ctrl_field(
                                "Include Tags (CSV)",
                                "",
                                sig_input("text", "anime, 4k", f.tags),
                            ),
                            ctrl_field(
                                "Excluded Tags (CSV)",
                                "",
                                sig_input("text", "archive", f.excluded_tags),
                            ),
                        ],
                    ),
                    sk::el(
                        "flex wrap",
                        vec![
                            sig_check("Air Date Restriction", f.air_date_restriction),
                            sig_check("Allow Season Pack Before All Aired", f.allow_season_pack),
                        ],
                    ),
                    ctrl_field(
                        "Air Date Grace Period (hours)",
                        "",
                        sig_input("number", "0", f.air_date_grace_hours),
                    ),
                ],
            )
        },
        move || {
            Some(sk::el(
                "flex wrap",
                vec![
                    sk::btn("btn", "Cancel", move || f.open.set(false)),
                    sk::btn("btn primary", "Save Release Profile", move || {
                        let name = f.name.get_untracked().trim().to_string();
                        if name.is_empty() {
                            ctx.app.toast("warn", "Enter a release profile name");
                            return;
                        }
                        let grace: i32 = f
                            .air_date_grace_hours
                            .get_untracked()
                            .trim()
                            .parse()
                            .unwrap_or(0);
                        let id = f.id.get_untracked().trim().to_string();
                        let kind = f.kind.get_untracked();
                        let enabled = f.enabled.get_untracked();
                        let pj = j_obj(&[
                            (
                                "id",
                                j_s(if id.is_empty() {
                                    "new".to_string()
                                } else {
                                    id.clone()
                                }),
                            ),
                            ("name", j_s(name.clone())),
                            ("kind", j_s(kind.clone())),
                            ("enabled", j_b(enabled)),
                            (
                                "required",
                                Value::from(split_terms(&f.required.get_untracked())),
                            ),
                            (
                                "ignored",
                                Value::from(split_terms(&f.ignored.get_untracked())),
                            ),
                            (
                                "air_date_restriction",
                                j_b(f.air_date_restriction.get_untracked()),
                            ),
                            ("air_date_grace_period_hours", Value::from(grace)),
                            (
                                "allow_season_pack_without_all_episodes_aired",
                                j_b(f.allow_season_pack.get_untracked()),
                            ),
                            (
                                "indexer_ids",
                                Value::from(split_terms(&f.indexer_ids.get_untracked())),
                            ),
                            ("tags", Value::from(split_terms(&f.tags.get_untracked()))),
                            (
                                "excluded_tags",
                                Value::from(split_terms(&f.excluded_tags.get_untracked())),
                            ),
                        ]);
                        let mut body = j_obj(&[
                            ("name", j_s(name)),
                            ("kind", j_s(kind)),
                            ("enabled", j_b(enabled)),
                            ("profile_json", pj),
                        ]);
                        if !id.is_empty() {
                            if let Some(o) = body.as_object_mut() {
                                o.insert("id".to_string(), json!(id));
                            }
                        }
                        let is_new = id.is_empty();
                        let ep = if is_new {
                            "/api/v1/profiles/release".to_string()
                        } else {
                            crate::api::fmt_pre("/api/v1/profiles/release/", &(url_encode(&id)))
                        };
                        save_modal_req(ctx, f.open, !is_new, ep, body, "Release profile saved");
                    }),
                ],
            ))
        },
    )
}

#[inline(never)]
fn render_delay_editor_modal(ctx: ProfilesCtx) -> AnyView {
    let f = ctx.del_form;
    modal_wrap(
        f.open,
        false,
        move || {
            let n = f.name.get();
            if f.id.get().trim().is_empty() {
                "Add Delay Profile".to_string()
            } else {
                crate::api::fmt_pre("Edit Delay Profile — ", &(n))
            }
        },
        String::new,
        move || {
            let proto_opts = vec![
                ("torrent".to_string(), "Torrent".to_string()),
                ("usenet".to_string(), "Usenet".to_string()),
            ];
            sk::el(
                "stack",
                vec![
                    sk::el(
                        "two-col",
                        vec![
                            ctrl_field("Name", "", sig_input("text", "Default Delay", f.name)),
                            ctrl_field(
                                "Preferred Protocol",
                                "",
                                sig_select(proto_opts, f.preferred_protocol),
                            ),
                            ctrl_field(
                                "Torrent Delay (minutes)",
                                "",
                                sig_input("number", "0", f.torrent_delay_mins),
                            ),
                            ctrl_field(
                                "Usenet Delay (minutes)",
                                "",
                                sig_input("number", "0", f.usenet_delay_mins),
                            ),
                            ctrl_field(
                                "Order Priority",
                                "Lower numbers evaluate first",
                                sig_input("number", "10", f.order_index),
                            ),
                            ctrl_field(
                                "Min CF Score to Bypass",
                                "",
                                sig_input("number", "0", f.min_cf_score),
                            ),
                        ],
                    ),
                    ctrl_field(
                        "Tags (CSV, empty = default untagged)",
                        "",
                        sig_input("text", "4k, anime", f.tags),
                    ),
                    sk::el(
                        "flex wrap",
                        vec![
                            sig_check("Enable Torrent", f.enable_torrent),
                            sig_check("Enable Usenet", f.enable_usenet),
                            sig_check("Bypass if Highest Quality", f.bypass_highest),
                            sig_check("Bypass if Above CF Score", f.bypass_cf),
                        ],
                    ),
                ],
            )
        },
        move || {
            Some(sk::el(
                "flex wrap",
                vec![
                    sk::btn("btn", "Cancel", move || f.open.set(false)),
                    sk::btn("btn primary", "Save Delay Profile", move || {
                        let name = f.name.get_untracked().trim().to_string();
                        if name.is_empty() {
                            ctx.app.toast("warn", "Enter a delay profile name");
                            return;
                        }
                        let order_idx: i32 =
                            f.order_index.get_untracked().trim().parse().unwrap_or(0);
                        let t_delay: u32 = f
                            .torrent_delay_mins
                            .get_untracked()
                            .trim()
                            .parse()
                            .unwrap_or(0);
                        let u_delay: u32 = f
                            .usenet_delay_mins
                            .get_untracked()
                            .trim()
                            .parse()
                            .unwrap_or(0);
                        let min_cf: i32 =
                            f.min_cf_score.get_untracked().trim().parse().unwrap_or(0);
                        let id = f.id.get_untracked().trim().to_string();
                        let kind = f.kind.get_untracked();
                        let pj = j_obj(&[
                            (
                                "id",
                                j_s(if id.is_empty() {
                                    "new".to_string()
                                } else {
                                    id.clone()
                                }),
                            ),
                            ("name", j_s(name.clone())),
                            ("kind", j_s(kind.clone())),
                            ("enable_usenet", j_b(f.enable_usenet.get_untracked())),
                            ("enable_torrent", j_b(f.enable_torrent.get_untracked())),
                            (
                                "preferred_protocol",
                                j_s(f.preferred_protocol.get_untracked()),
                            ),
                            ("usenet_delay_mins", Value::from(u_delay)),
                            ("torrent_delay_mins", Value::from(t_delay)),
                            ("order", Value::from(order_idx)),
                            (
                                "bypass_if_highest_quality",
                                j_b(f.bypass_highest.get_untracked()),
                            ),
                            (
                                "bypass_if_above_custom_format_score",
                                j_b(f.bypass_cf.get_untracked()),
                            ),
                            ("minimum_custom_format_score", Value::from(min_cf)),
                            ("tags", Value::from(split_terms(&f.tags.get_untracked()))),
                        ]);
                        let mut body = j_obj(&[
                            ("name", j_s(name)),
                            ("kind", j_s(kind)),
                            ("order_index", Value::from(order_idx)),
                            ("profile_json", pj),
                        ]);
                        if !id.is_empty() {
                            if let Some(o) = body.as_object_mut() {
                                o.insert("id".to_string(), json!(id));
                            }
                        }
                        let is_new = id.is_empty();
                        let ep = if is_new {
                            "/api/v1/profiles/delay".to_string()
                        } else {
                            crate::api::fmt_pre("/api/v1/profiles/delay/", &(url_encode(&id)))
                        };
                        save_modal_req(ctx, f.open, !is_new, ep, body, "Delay profile saved");
                    }),
                ],
            ))
        },
    )
}

#[inline(never)]
fn naming_field_box(
    ctx: ProfilesCtx,
    field_key: &'static str,
    label: &'static str,
    sig: RwSignal<String>,
    ph: &'static str,
) -> AnyView {
    sk::el(
        "field",
        vec![
            sk::el(
                "row g-6",
                vec![
                    field_label(label),
                    sk::dyn_v(move || {
                        if ctx.active_naming_field.get() == field_key {
                            sk::span_t("badge accent", "Active target for token pills".to_string())
                        } else {
                            sk::empty()
                        }
                    }),
                ],
            ),
            focus_mono_input(
                ph,
                sig,
                Box::new(move || ctx.active_naming_field.set(field_key)),
            ),
        ],
    )
}

fn append_naming_token(ctx: ProfilesCtx, tok: &'static str) {
    let nf = ctx.naming_form;
    let sig = match ctx.active_naming_field.get_untracked() {
        "daily_episode" => nf.daily_episode,
        "anime_episode" => nf.anime_episode,
        "series_folder" => nf.series_folder,
        "season_folder" => nf.season_folder,
        "specials_folder" => nf.specials_folder,
        "movie_folder" => nf.movie_folder,
        "standard_movie" => nf.standard_movie,
        _ if ctx.kind.get_untracked() == "movie" => nf.standard_movie,
        _ => nf.standard_episode,
    };
    sig.update(|slot| {
        if !slot.is_empty() && !slot.ends_with([' ', '-', '.', '/']) {
            slot.push(' ');
        }
        slot.push_str(tok);
    });
}

#[inline(never)]
fn render_naming_tab(ctx: ProfilesCtx) -> AnyView {
    let nf = ctx.naming_form;
    sk::dyn_v(move || {
        let is_movie = ctx.kind.get() == "movie";
        let head = sk::card_head(
            if is_movie {
                "Radarr Movie Naming"
            } else {
                "Sonarr Episode & Folder Naming"
            },
            "Structured format templates with live organizer sample preview",
            vec![
                sk::btn("btn sm", "Preview Naming", move || {
                    let k = ctx.kind.get_untracked();
                    let body = nf.to_preview_json(&k);
                    spawn_local(async move {
                        match api_post(
                            &crate::api::fmt_wrap("/api/v1/naming/", &(k), "/preview"),
                            body,
                        )
                        .await
                        {
                            Ok(v) => ctx.naming_preview.set(v),
                            Err(e) => ctx.app.toast("danger", e.to_string()),
                        }
                    });
                }),
                sk::btn("btn sm primary", "Save Naming", move || {
                    let k = ctx.kind.get_untracked();
                    let body = nf.to_canonical_json(&k);
                    ctx.naming_raw
                        .set(crate::json_lite::to_string_pretty(&body).unwrap_or_default());
                    spawn_local(async move {
                        match api_put(&crate::api::fmt_pre("/api/v1/naming/", &(k)), body).await {
                            Ok(_) => ctx.app.toast("ok", "Media naming saved"),
                            Err(e) => ctx.app.toast("danger", e.to_string()),
                        }
                    });
                }),
            ],
        );

        let toggles = sk::el(
            "flex wrap",
            vec![
                sig_check(
                    if is_movie {
                        "Rename Movies"
                    } else {
                        "Rename Episodes"
                    },
                    nf.rename_enabled,
                ),
                sig_check("Replace Illegal Characters", nf.replace_illegal),
            ],
        );

        let mut select_row = vec![ctrl_field(
            "Colon Replacement",
            "",
            sig_select(pair_opts(COLON_MODES), nf.colon_mode),
        )];
        if !is_movie {
            select_row.push(ctrl_field(
                "Multi-Episode Style",
                "",
                sig_select(pair_opts(MULTI_EP_STYLES), nf.multi_ep_style),
            ));
        }

        let custom_colon_box = sk::show_if(
            move || nf.colon_mode.get() == "custom",
            move || {
                ctrl_field(
                    "Custom Colon String",
                    "",
                    sig_input("text", " - ", nf.custom_colon),
                )
            },
        );

        let format_inputs = if is_movie {
            sk::el(
                "stack",
                vec![
                    naming_field_box(
                        ctx,
                        "standard_movie",
                        "Standard Movie Format",
                        nf.standard_movie,
                        "{Movie Title} ({Release Year}) {[Quality Full]}",
                    ),
                    naming_field_box(
                        ctx,
                        "movie_folder",
                        "Movie Folder Format",
                        nf.movie_folder,
                        "{Movie Title} ({Release Year})",
                    ),
                ],
            )
        } else {
            sk::el(
                "stack",
                vec![
                    naming_field_box(
                        ctx,
                        "standard_episode",
                        "Standard Episode Format",
                        nf.standard_episode,
                        "{Series Title} - S{season:00}E{episode:00} - {Episode Title}",
                    ),
                    naming_field_box(
                        ctx,
                        "daily_episode",
                        "Daily Episode Format",
                        nf.daily_episode,
                        "{Series Title} - {Air-Date} - {Episode Title}",
                    ),
                    naming_field_box(
                        ctx,
                        "anime_episode",
                        "Anime Episode Format",
                        nf.anime_episode,
                        "{Series Title} - S{season:00}E{episode:00} - {Episode Title}",
                    ),
                    sk::el(
                        "three-col",
                        vec![
                            naming_field_box(
                                ctx,
                                "series_folder",
                                "Series Folder Format",
                                nf.series_folder,
                                "{Series Title}",
                            ),
                            naming_field_box(
                                ctx,
                                "season_folder",
                                "Season Folder Format",
                                nf.season_folder,
                                "Season {season:00}",
                            ),
                            naming_field_box(
                                ctx,
                                "specials_folder",
                                "Specials Folder Format",
                                nf.specials_folder,
                                "Specials",
                            ),
                        ],
                    ),
                ],
            )
        };

        let tokens = if is_movie {
            RADARR_TOKENS
        } else {
            SONARR_TOKENS
        };
        let token_chips: Vec<AnyView> = tokens
            .iter()
            .copied()
            .map(|tok| sk::btn("chip mono", tok, move || append_naming_token(ctx, tok)))
            .collect();
        let token_bar = sk::el(
            "subbox stack",
            vec![
                sk::div_t(
                    "field-label",
                    "Click a token to append to the active format input above".to_string(),
                ),
                sk::el("chip-bar", token_chips),
            ],
        );

        let preview_panel = sk::dyn_v(move || {
            let preview = ctx.naming_preview.get();
            if preview.is_null() {
                return sk::el(
                    "subbox",
                    vec![sk::div_t(
                        "field-hint",
                        "Click 'Preview Naming' to render sample target paths from your live format templates."
                            .to_string(),
                    )],
                );
            }
            let entries: Vec<(&str, &str)> = if is_movie {
                vec![("Movie Path", s_field(&preview, &["movie_path", "movie"]))]
            } else {
                vec![
                    (
                        "Standard Episode",
                        s_field(&preview, &["standard_episode", "standard"]),
                    ),
                    ("Multi-Episode", s_field(&preview, &["multi_episode"])),
                    (
                        "Daily Episode",
                        s_field(&preview, &["daily_episode", "daily"]),
                    ),
                    (
                        "Anime Episode",
                        s_field(&preview, &["anime_episode", "anime"]),
                    ),
                ]
            };
            let rows: Vec<AnyView> = entries
                .into_iter()
                .filter(|(_, val)| !val.is_empty())
                .map(|(lbl, val)| {
                    sk::el(
                        "stack",
                        vec![
                            sk::div_t("field-label", lbl.to_string()),
                            sk::div_t("endpoint-url mono sensitive-text", val.to_string()),
                        ],
                    )
                })
                .collect();
            sk::el("subbox stack", rows)
        });

        let raw_details = details_box(
            "debug-raw",
            "Advanced Raw JSON",
            sk::el(
                "stack mt-8",
                vec![
                    sk::textarea_sig("8", "mono", "{}", ctx.naming_raw),
                    sk::el(
                        "flex wrap",
                        vec![
                            sk::btn("btn xs", "Load Into Form", move || {
                                let raw = ctx.naming_raw.get_untracked();
                                let k = ctx.kind.get_untracked();
                                match crate::json_lite::from_str(&raw) {
                                    Ok(v) => {
                                        nf.apply_value(&v, &k);
                                        ctx.app.toast("ok", "Applied JSON to naming form");
                                    }
                                    Err(e) => ctx.app.toast(
                                        "danger",
                                        crate::api::fmt_pre("Invalid JSON: ", &(e)),
                                    ),
                                }
                            }),
                            sk::btn("btn xs primary", "Save Raw JSON", move || {
                                let raw = ctx.naming_raw.get_untracked();
                                let k = ctx.kind.get_untracked();
                                match crate::json_lite::from_str(&raw) {
                                    Ok(body) => {
                                        spawn_local(async move {
                                            match api_put(
                                                &crate::api::fmt_pre("/api/v1/naming/", &(k)),
                                                body,
                                            )
                                            .await
                                            {
                                                Ok(v) => {
                                                    nf.apply_value(&v, &k);
                                                    ctx.app.toast("ok", "Raw naming JSON saved");
                                                }
                                                Err(e) => ctx.app.toast("danger", e.to_string()),
                                            }
                                        });
                                    }
                                    Err(e) => ctx.app.toast(
                                        "danger",
                                        crate::api::fmt_pre("Invalid JSON: ", &(e)),
                                    ),
                                }
                            }),
                        ],
                    ),
                ],
            ),
        );

        sk::el(
            "card",
            vec![
                head,
                toggles,
                sk::el("two-col", select_row),
                custom_colon_box,
                format_inputs,
                token_bar,
                preview_panel,
                raw_details,
            ],
        )
    })
}

#[inline(never)]
fn render_import_lists_tab(ctx: ProfilesCtx) -> AnyView {
    sk::dyn_v(move || {
        let lists = ctx.import_lists.get();
        let kind = ctx.kind.get();
        let first_qp = ctx
            .qp
            .get()
            .first()
            .map(|p| s_field(p, &["name"]).to_string())
            .unwrap_or_default();
        let sync_rep = ctx.list_sync_report.get();

        let k_add = kind.clone();
        let head = sk::card_head(
            "Import Lists",
            "Auto-import shows & movies from Trakt, TMDB, IMDb, MDBList, Plex Watchlist & RSS",
            vec![sk::btn("btn sm primary", "+ Add Import List", move || {
                ctx.list_form.open_blank(&k_add, &first_qp);
            })],
        );

        let body = if lists.is_empty() {
            sk::empty_state(
                "No import lists configured",
                "Add a list to automatically monitor trending, curated, or watchlist titles.",
            )
        } else {
            let cards: Vec<AnyView> = lists
                .into_iter()
                .map(|l| {
                    let id = s_field(&l, &["id"]).to_string();
                    let name = s_field(&l, &["name"]).to_string();
                    let prov = s_field(&l, &["provider"]).to_string();
                    let lkind = s_field(&l, &["kind"]).to_string();
                    let enabled = b_field(&l, &["enabled"]);
                    let auto_add = b_field(&l, &["enable_auto_add"]);
                    let qp = s_field(&l, &["quality_profile"]).to_string();
                    let root = s_field(&l, &["root_path"]).to_string();
                    let err = s_field(&l, &["last_error"]).to_string();
                    let synced_raw = s_field(&l, &["last_synced_at"]);
                    let (rel_age, _, tip) = format_local_time_parts(synced_raw);
                    let synced_lbl = if synced_raw.is_empty() {
                        "Never synced".to_string()
                    } else {
                        crate::api::fmt_pre("Synced ", &(rel_age))
                    };

                    let id_sync = id.clone();
                    let id_del = id.clone();
                    let name_del = name.clone();
                    let l_edit = l.clone();
                    let k_edit = kind.clone();

                    let mut children = vec![sk::el(
                        "row",
                        vec![
                            sk::el(
                                "mw-0 f-1",
                                vec![
                                    sk::el(
                                        "flex wrap",
                                        vec![
                                            sk::strong_cls("trunc sensitive-text", name),
                                            sk::span_t("badge accent", prov),
                                            sk::span_t("badge mono", lkind),
                                        ],
                                    ),
                                    div_title(
                                        "field-hint trunc sensitive-text",
                                        tip,
                                        crate::api::sbuf!(qp, " · ", root, " · ", synced_lbl),
                                    ),
                                ],
                            ),
                            sk::el(
                                "flex wrap",
                                vec![
                                    sk::status_badge(
                                        if enabled { "ok" } else { "info" },
                                        if enabled {
                                            "Enabled".to_string()
                                        } else {
                                            "Disabled".to_string()
                                        },
                                    ),
                                    if auto_add {
                                        sk::span_t("badge", "Auto-Add".to_string())
                                    } else {
                                        sk::empty()
                                    },
                                ],
                            ),
                        ],
                    )];
                    if !err.is_empty() {
                        children.push(sk::el(
                            "banner danger",
                            vec![sk::span_t("sensitive-text", err)],
                        ));
                    }
                    children.push(sk::el(
                        "flex wrap",
                        vec![
                            sk::btn("btn xs primary", "Sync Now", move || {
                                let lid = id_sync.clone();
                                spawn_local(async move {
                                    match api_post(
                                        &crate::api::fmt_wrap(
                                            "/api/v1/import-lists/",
                                            &(url_encode(&lid)),
                                            "/sync",
                                        ),
                                        json!({}),
                                    )
                                    .await
                                    {
                                        Ok(v) => {
                                            ctx.list_sync_report.set(v.clone());
                                            let fetched = i_field(&v, &["fetched_count"]);
                                            let added = i_field(&v, &["added_count"]);
                                            ctx.app.toast(
                                                "ok",
                                                crate::api::sbuf!(
                                                    "List synced: ",
                                                    fetched,
                                                    " fetched, ",
                                                    added,
                                                    " added"
                                                ),
                                            );
                                            ctx.local_tick.update(|n| *n += 1);
                                        }
                                        Err(e) => ctx.app.toast("danger", e.to_string()),
                                    }
                                });
                            }),
                            sk::btn("btn xs", "Edit", move || {
                                ctx.list_form.open_from_value(&l_edit, &k_edit);
                            }),
                            sk::btn("btn xs danger", "Delete", move || {
                                open_simple_delete(
                                    ctx,
                                    DeleteKind::ImportList,
                                    id_del.clone(),
                                    name_del.clone(),
                                );
                            }),
                        ],
                    ));
                    sk::el("subbox stack", children)
                })
                .collect();
            sk::el("auto-grid", cards)
        };

        let report_box = if sync_rep.is_null() {
            sk::empty()
        } else {
            let lname = s_field(&sync_rep, &["list_name"]).to_string();
            let fetched = i_field(&sync_rep, &["fetched_count"]);
            let added = i_field(&sync_rep, &["added_count"]);
            let excl = i_field(&sync_rep, &["excluded_count"]);
            let skip = i_field(&sync_rep, &["skipped_existing"]);
            sk::el(
                "banner info",
                vec![
                    sk::span_t(
                        "sensitive-text",
                        crate::api::sbuf!(
                            "Last sync '",
                            lname,
                            "': ",
                            fetched,
                            " fetched · ",
                            added,
                            " added · ",
                            skip,
                            " existing · ",
                            excl,
                            " excluded"
                        ),
                    ),
                    sk::btn("btn xs", "Dismiss", move || {
                        ctx.list_sync_report.set(Value::Null)
                    }),
                ],
            )
        };

        sk::el("card", vec![head, report_box, body])
    })
}

#[inline(never)]
fn render_import_list_editor_modal(ctx: ProfilesCtx) -> AnyView {
    let f = ctx.list_form;
    modal_wrap(
        f.open,
        true,
        move || {
            let n = f.name.get();
            if f.id.get().trim().is_empty() {
                "Add Import List".to_string()
            } else {
                crate::api::fmt_pre("Edit Import List — ", &(n))
            }
        },
        String::new,
        move || {
            let kind_opts = vec![
                ("tv".to_string(), "TV Series".to_string()),
                ("movie".to_string(), "Movies".to_string()),
                ("any".to_string(), "Any".to_string()),
            ];

            let qp_select = sk::dyn_v(move || {
                let mut opts: Vec<(String, String)> = ctx
                    .qp
                    .get()
                    .iter()
                    .filter_map(|p| {
                        let n = s_field(p, &["name"]);
                        (!n.is_empty()).then(|| (n.to_string(), n.to_string()))
                    })
                    .collect();
                let cur_qp = f.quality_profile.get_untracked();
                if !cur_qp.trim().is_empty() && !opts.iter().any(|(v, _)| v == &cur_qp) {
                    opts.push((cur_qp.clone(), cur_qp));
                }
                if opts.is_empty() {
                    opts.push(("HD-1080p".to_string(), "HD-1080p".to_string()));
                }
                sig_select(opts, f.quality_profile)
            });

            let provider_fields = sk::dyn_v(move || {
                let prov = f.provider.get();
                let mut fields: Vec<AnyView> = Vec::new();
                match prov.as_str() {
                    "trakt" => {
                        fields.push(ctrl_field(
                            "Trakt API Endpoint",
                            "e.g. shows/trending, movies/popular, users/me/watchlist/movies",
                            sig_input("text", "shows/trending", f.cfg_endpoint),
                        ));
                        fields.push(ctrl_field(
                            "Trakt Client ID (optional)",
                            "",
                            sig_input("text", "Trakt client_id", f.cfg_client_id),
                        ));
                    }
                    "tmdb" => {
                        fields.push(ctrl_field(
                            "TMDB Endpoint",
                            "e.g. tv/popular, movie/popular, trending/movie/week",
                            sig_input("text", "movie/popular", f.cfg_endpoint),
                        ));
                    }
                    "imdb" => {
                        fields.push(ctrl_field(
                            "IMDb List ID",
                            "e.g. ls012345678",
                            sig_input("text", "ls012345678", f.cfg_list_id),
                        ));
                    }
                    "mdblist" => {
                        fields.push(ctrl_field(
                            "MDBList User",
                            "",
                            sig_input("text", "username", f.cfg_user),
                        ));
                        fields.push(ctrl_field(
                            "MDBList Slug / List ID",
                            "",
                            sig_input("text", "top-movies", f.cfg_slug),
                        ));
                    }
                    _ => {}
                }
                fields.push(ctrl_field(
                    if matches!(prov.as_str(), "rss" | "stevenlu") {
                        "Feed / JSON URL"
                    } else {
                        "Override URL (optional)"
                    },
                    "",
                    sig_input("url", "https://...", f.cfg_url),
                ));
                sk::el("two-col", fields)
            });

            sk::el(
                "stack",
                vec![
                    sk::el(
                        "two-col",
                        vec![
                            ctrl_field(
                                "List Name",
                                "",
                                sig_input("text", "Trakt Trending", f.name),
                            ),
                            ctrl_field(
                                "Provider",
                                "",
                                sig_select(pair_opts(IMPORT_PROVIDERS), f.provider),
                            ),
                            ctrl_field("Media Kind", "", sig_select(kind_opts, f.kind)),
                            ctrl_field("Quality Profile", "", qp_select),
                            ctrl_field(
                                "Root Path",
                                "",
                                sig_input("text", "/media/tv", f.root_path),
                            ),
                            ctrl_field(
                                "Monitor Mode",
                                "",
                                sig_select(pair_opts(MONITOR_MODES), f.monitor_mode),
                            ),
                            ctrl_field(
                                "Sync Interval (minutes, min 5)",
                                "",
                                sig_input("number", "360", f.sync_interval_mins),
                            ),
                            ctrl_field(
                                "Tags (CSV)",
                                "",
                                sig_input("text", "import, trending", f.tags),
                            ),
                            ctrl_field(
                                "Vault Secret Key (optional)",
                                "",
                                sig_input("text", "e.g. import.trakt_token", f.vault_secret_key),
                            ),
                        ],
                    ),
                    provider_fields,
                    sk::el(
                        "flex wrap",
                        vec![
                            sig_check("Enabled", f.enabled),
                            sig_check("Enable Auto-Add", f.enable_auto_add),
                            sig_check("Search on Add", f.search_on_add),
                        ],
                    ),
                ],
            )
        },
        move || {
            Some(sk::el(
                "flex wrap",
                vec![
                    sk::btn("btn", "Cancel", move || f.open.set(false)),
                    sk::btn("btn primary", "Save Import List", move || {
                        let existing_id = f.id.get_untracked().trim().to_string();
                        match f.to_payload() {
                            Ok(body) => {
                                let is_new = existing_id.is_empty();
                                let ep = if is_new {
                                    "/api/v1/import-lists".to_string()
                                } else {
                                    crate::api::fmt_pre(
                                        "/api/v1/import-lists/",
                                        &(url_encode(&existing_id)),
                                    )
                                };
                                save_modal_req(ctx, f.open, !is_new, ep, body, "Import list saved");
                            }
                            Err(msg) => ctx.app.toast("warn", msg),
                        }
                    }),
                ],
            ))
        },
    )
}

#[inline(never)]
fn render_trash_sync_modal(ctx: ProfilesCtx) -> AnyView {
    modal_wrap(
        ctx.trash_open,
        true,
        || "Sync TRaSH Guides & Curated Bundles".to_string(),
        || {
            "1-click apply or dry-run diff for curated quality profiles and custom formats"
                .to_string()
        },
        move || {
            sk::dyn_v(move || {
                let bundles = ctx.bundles.get();
                let syncing = ctx.trash_syncing.get();
                let res_val = ctx.trash_result.get();

                let cards: Vec<AnyView> = if bundles.is_empty() {
                    vec![sk::empty_state(
                        "Loading TRaSH Guides policy bundles...",
                        "",
                    )]
                } else {
                    bundles
                        .into_iter()
                        .map(|b| {
                            let spec = b.get("spec").unwrap_or(&b);
                            let id = s_field(spec, &["id"]).to_string();
                            let name = s_field(spec, &["name"]).to_string();
                            let source = s_field(spec, &["source"]).to_string();
                            let tkind = s_field(spec, &["target_kind"]).to_string();
                            let cf_cnt = i_field(spec, &["custom_format_count"]);
                            let rev = s_field(spec, &["revision"]).to_string();
                            let synced_rev = s_field(&b, &["synced_revision"]).to_string();
                            let drift = b_field(&b, &["drift_detected"]);
                            let busy = syncing == id;
                            let id_dry = id.clone();
                            let id_sync = id.clone();

                            sk::el(
                                "subbox row",
                                vec![
                                    sk::el(
                                        "mw-0 f-1",
                                        vec![
                                            sk::el(
                                                "flex wrap",
                                                vec![
                                                    sk::strong_t(name),
                                                    sk::span_t("badge accent", source),
                                                    sk::span_t("badge mono", tkind),
                                                    sk::span_t(
                                                        "badge mono",
                                                        crate::api::fmt_suf(&(cf_cnt), " CFs"),
                                                    ),
                                                ],
                                            ),
                                            sk::div_t(
                                                "field-hint mono",
                                                if synced_rev.is_empty() {
                                                    crate::api::fmt_wrap(
                                                        "Revision ",
                                                        &(rev),
                                                        " · Not yet synced",
                                                    )
                                                } else {
                                                    crate::api::sbuf!(
                                                        "Target ",
                                                        rev,
                                                        " · Synced ",
                                                        synced_rev
                                                    )
                                                },
                                            ),
                                        ],
                                    ),
                                    sk::el(
                                        "flex wrap",
                                        vec![
                                            sk::status_badge(
                                                if drift { "warn" } else { "ok" },
                                                if drift {
                                                    "Update / Drift".to_string()
                                                } else {
                                                    "In Sync".to_string()
                                                },
                                            ),
                                            sk::btn_dis(
                                                "btn xs",
                                                "Dry-Run".to_string(),
                                                !syncing.is_empty(),
                                                move || run_trash_sync(ctx, id_dry.clone(), true),
                                            ),
                                            sk::btn_dis(
                                                "btn xs primary",
                                                if busy {
                                                    "Syncing...".to_string()
                                                } else {
                                                    "Sync".to_string()
                                                },
                                                !syncing.is_empty(),
                                                move || run_trash_sync(ctx, id_sync.clone(), false),
                                            ),
                                        ],
                                    ),
                                ],
                            )
                        })
                        .collect()
                };

                let result_box = if res_val.is_null() {
                    sk::empty()
                } else {
                    let summary = s_field(&res_val, &["drift_summary"]);
                    let pname = s_field(&res_val, &["profile_name", "config_name"]);
                    let dry = b_field(&res_val, &["dry_run"]);
                    let applied = b_field(&res_val, &["applied"]);
                    let banner_txt = if !summary.is_empty() {
                        crate::api::sbuf!(pname, ": ", summary)
                    } else if applied {
                        crate::api::fmt_suf(&(pname), ": policy applied")
                    } else if dry {
                        crate::api::fmt_suf(&(pname), ": dry-run preview complete")
                    } else {
                        crate::api::fmt_suf(&(pname), ": sync completed")
                    };
                    sk::el(
                        "subbox stack",
                        vec![
                            sk::el(
                                "row",
                                vec![
                                    sk::strong_t(banner_txt),
                                    sk::status_badge(
                                        if applied { "ok" } else { "info" },
                                        if applied {
                                            "Applied".to_string()
                                        } else {
                                            "Dry-Run".to_string()
                                        },
                                    ),
                                ],
                            ),
                            raw_json(res_val, "Inspect sync diff JSON"),
                        ],
                    )
                };

                sk::el("stack", vec![sk::el("stack", cards), result_box])
            })
        },
        || None,
    )
}

#[inline(never)]
fn render_yaml_import_modal(ctx: ProfilesCtx) -> AnyView {
    modal_wrap(
        ctx.yaml_open,
        false,
        || "Import Recyclarr YAML".to_string(),
        || "Parse recyclarr.yml into declarative Monarr policy sync configurations".to_string(),
        move || {
            let res_box = sk::dyn_v(move || {
                let res_val = ctx.yaml_result.get();
                if res_val.is_null() {
                    return sk::empty();
                }
                let cfgs = arr_field(&res_val, &["imported_configs"]).len();
                let warns = arr_field(&res_val, &["warnings"]);
                let mut kids = vec![sk::strong_t(crate::api::fmt_wrap(
                    "Parsed ",
                    &(cfgs),
                    " policy configuration(s)",
                ))];
                if !warns.is_empty() {
                    let w_txt: String = warns
                        .iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join(" · ");
                    if !w_txt.is_empty() {
                        kids.push(sk::div_t("field-hint", w_txt));
                    }
                }
                kids.push(raw_json(res_val, "Inspect parsed YAML output"));
                sk::el("subbox stack", kids)
            });

            sk::el(
                "stack",
                vec![
                    sk::textarea_sig("10", "mono", "Paste recyclarr.yml...", ctx.yaml_txt),
                    res_box,
                ],
            )
        },
        move || {
            Some(sk::el(
                "flex wrap",
                vec![
                    sk::btn("btn", "Cancel", move || ctx.yaml_open.set(false)),
                    sk::btn("btn", "Dry-Run Parse", move || run_yaml_import(ctx, true)),
                    sk::btn("btn primary", "Import YAML", move || {
                        run_yaml_import(ctx, false);
                    }),
                ],
            ))
        },
    )
}

#[inline(never)]
fn render_delete_confirm_modal(ctx: ProfilesCtx) -> AnyView {
    sk::dyn_v(move || {
        let Some(target) = ctx.delete_target.get() else {
            return sk::empty();
        };
        let kind_label = match target.kind {
            DeleteKind::QualityProfile => "Quality Profile",
            DeleteKind::CustomFormat => "Custom Format",
            DeleteKind::ReleaseProfile => "Release Profile",
            DeleteKind::DelayProfile => "Delay Profile",
            DeleteKind::ImportList => "Import List",
        };

        let mut kids: Vec<AnyView> = vec![sk::el(
            "banner warn",
            vec![sk::span_t(
                "sensitive-text",
                crate::api::sbuf!(
                    "Permanent removal of ",
                    kind_label,
                    " '",
                    target.label,
                    "'."
                ),
            )],
        )];

        if target.kind == DeleteKind::QualityProfile && !target.reassign_options.is_empty() {
            let mut opts = vec![(
                "".to_string(),
                "Do not reassign (fail if in use)".to_string(),
            )];
            opts.extend(target.reassign_options.clone());
            kids.push(ctrl_field(
                "Reassign In-Use Library Items To",
                "Select a fallback quality profile if any series/movies reference this one",
                sig_select(opts, ctx.delete_reassign),
            ));
        }

        kids.push(sk::dyn_v(move || {
            let err = ctx.delete_err.get();
            if err.is_empty() {
                sk::empty()
            } else {
                sk::el("banner danger", vec![sk::span_t("", err)])
            }
        }));
        kids.push(sig_check(
            "Phase-2 Confirm: permanently delete this entry",
            ctx.delete_ack,
        ));

        let foot = sk::el(
            "flex wrap",
            vec![
                sk::btn("btn", "Cancel", move || ctx.delete_target.set(None)),
                sk::btn_dyn(
                    || "btn danger",
                    move || !ctx.delete_ack.get() || ctx.delete_busy.get(),
                    move || {
                        if ctx.delete_busy.get() {
                            "Deleting...".to_string()
                        } else {
                            "Delete Permanently".to_string()
                        }
                    },
                    move || {
                        let Some(cur) = ctx.delete_target.get_untracked() else {
                            return;
                        };
                        let reassign = ctx.delete_reassign.get_untracked();
                        let ep = match cur.kind {
                            DeleteKind::QualityProfile => {
                                if reassign.trim().is_empty() {
                                    crate::api::fmt_pre(
                                        "/api/v1/profiles/quality/",
                                        &(url_encode(&cur.id)),
                                    )
                                } else {
                                    crate::api::sbuf!(
                                        "/api/v1/profiles/quality/",
                                        url_encode(&cur.id),
                                        "?reassign_to=",
                                        url_encode(reassign.trim())
                                    )
                                }
                            }
                            DeleteKind::CustomFormat => crate::api::fmt_pre(
                                "/api/v1/profiles/custom-formats/",
                                &(url_encode(&cur.id)),
                            ),
                            DeleteKind::ReleaseProfile => crate::api::fmt_pre(
                                "/api/v1/profiles/release/",
                                &(url_encode(&cur.id)),
                            ),
                            DeleteKind::DelayProfile => crate::api::fmt_pre(
                                "/api/v1/profiles/delay/",
                                &(url_encode(&cur.id)),
                            ),
                            DeleteKind::ImportList => {
                                crate::api::fmt_pre("/api/v1/import-lists/", &(url_encode(&cur.id)))
                            }
                        };
                        ctx.delete_busy.set(true);
                        ctx.delete_err.set(String::new());
                        spawn_local(async move {
                            let res = api_delete(&ep).await;
                            ctx.delete_busy.set(false);
                            match res {
                                Ok(_) => {
                                    ctx.delete_target.set(None);
                                    ctx.app.toast(
                                        "ok",
                                        crate::api::fmt_suf(&(kind_label), " deleted"),
                                    );
                                    ctx.local_tick.update(|n| *n += 1);
                                }
                                Err(e) => ctx.delete_err.set(e.to_string()),
                            }
                        });
                    },
                ),
            ],
        );

        modal_shell(
            "backdrop confirm-layer",
            "modal-card narrow",
            crate::api::fmt_pre("Delete ", &(kind_label)),
            String::new(),
            Box::new(move || ctx.delete_target.set(None)),
            sk::el("stack", kids),
            Some(foot),
        )
    })
}

#[inline(never)]
fn render_subtitles_profiles_panel(app: AppState) -> AnyView {
    let profiles = sig_vals();
    let providers = sig_vals();
    let local_tick = RwSignal::new(0u64);

    let edit_base = RwSignal::new(Option::<Value>::None);
    let p_name = sig_str("");
    let p_langs = sig_str("en");
    let p_cutoff = sig_str("");
    let p_min_ep = sig_str("70");
    let p_min_mv = sig_str("75");
    let p_default = sig_bool(false);
    let p_forced = sig_bool(false);
    let p_hi = sig_bool(false);
    let p_upgrade = sig_bool(true);
    let p_sync = sig_bool(false);

    let cfg_prov = RwSignal::new(Option::<(String, bool)>::None);
    let prov_key = sig_str("");
    let prov_user = sig_str("");
    let prov_pass = sig_str("");

    let reset_form = move || {
        edit_base.set(None);
        p_name.set(String::new());
        p_langs.set("en".to_string());
        p_cutoff.set(String::new());
        p_min_ep.set("70".to_string());
        p_min_mv.set("75".to_string());
        p_default.set(false);
        p_forced.set(false);
        p_hi.set(false);
        p_upgrade.set(true);
        p_sync.set(false);
    };

    Effect::new(move |_| {
        let _t = app.refresh_tick.get();
        let _lt = local_tick.get();
        let running = app.is_module_running("media-subtitles");
        spawn_local(async move {
            if running {
                match api_get("/api/v1/subtitles/profiles").await {
                    Ok(v) => profiles.set(arr_field(&v, &["profiles", "items"]).to_vec()),
                    Err(e) => app.toast(
                        "danger",
                        crate::api::fmt_pre("Subtitle profiles load failed: ", &(e)),
                    ),
                }
            } else {
                profiles.set(Vec::new());
            }
            match api_get("/api/v1/subtitles/providers").await {
                Ok(v) => providers.set(arr_field(&v, &["providers", "items"]).to_vec()),
                Err(e) => app.toast(
                    "danger",
                    crate::api::fmt_pre("Subtitle providers load failed: ", &(e)),
                ),
            }
        });
    });

    let save_profile = move || {
        let name = p_name.get_untracked().trim().to_string();
        if name.is_empty() {
            app.toast("warn", "Enter a language profile name");
            return;
        }
        let forced = p_forced.get_untracked();
        let hi_val = if p_hi.get_untracked() {
            "include"
        } else {
            "exclude"
        };
        let items: Vec<Value> = p_langs
            .get_untracked()
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|l| {
                json!({
                    "lang": l.to_ascii_lowercase(),
                    "forced": forced,
                    "hi": hi_val,
                    "audio_exclude": false,
                })
            })
            .collect();
        if items.is_empty() {
            app.toast("warn", "Enter at least one ISO language code (e.g. en)");
            return;
        }
        let cutoff = p_cutoff.get_untracked().trim().to_ascii_lowercase();
        let min_ep: i32 = p_min_ep.get_untracked().trim().parse().unwrap_or(70);
        let min_mv: i32 = p_min_mv.get_untracked().trim().parse().unwrap_or(75);
        let editing_val = edit_base.get_untracked();
        let editing_id = editing_val
            .as_ref()
            .map(|v| s_field(v, &["id"]).to_string())
            .filter(|s| !s.is_empty());
        let mut body = editing_val.unwrap_or_else(|| json!({}));
        if let Some(o) = body.as_object_mut() {
            o.insert("name".into(), json!(name));
            o.insert("is_default".into(), json!(p_default.get_untracked()));
            o.insert("items".into(), json!(items));
            o.insert(
                "cutoff_lang".into(),
                if cutoff.is_empty() {
                    Value::Null
                } else {
                    json!(cutoff)
                },
            );
            o.insert("only_forced".into(), json!(forced));
            o.insert("min_score_episode".into(), json!(min_ep));
            o.insert("min_score_movie".into(), json!(min_mv));
            o.insert("upgrade_enabled".into(), json!(p_upgrade.get_untracked()));
            o.insert("auto_sync_enabled".into(), json!(p_sync.get_untracked()));
        }
        reset_form();
        match editing_id {
            Some(id) => spawn_mutation(
                app,
                "PUT",
                crate::api::fmt_pre("/api/v1/subtitles/profiles/", &(url_encode(&id))),
                Some(body),
                "Subtitle profile saved",
                Some(local_tick),
            ),
            None => spawn_mutation(
                app,
                "POST",
                "/api/v1/subtitles/profiles".to_string(),
                Some(body),
                "Subtitle profile saved",
                Some(local_tick),
            ),
        }
    };

    let editor = sk::el(
        "subbox stack",
        vec![
            sk::dyn_v_boxed(Box::new(move || {
                sk::div_t(
                    "field-label",
                    if edit_base.get().is_some() {
                        "Edit Subtitle Profile".to_string()
                    } else {
                        "Create Subtitle Profile".to_string()
                    },
                )
            })),
            sk::el(
                "two-col",
                vec![
                    sk::field_input_ty("Name", "text", "English + Spanish", p_name),
                    sk::field_input_ty("Languages (CSV ISO-639)", "text", "en, es, fr", p_langs),
                ],
            ),
            sk::el(
                "two-col",
                vec![
                    sk::field_input_ty("Cutoff Language (optional)", "text", "en", p_cutoff),
                    sk::el(
                        "two-col",
                        vec![
                            sk::field_input_ty("Min EP %", "number", "70", p_min_ep),
                            sk::field_input_ty("Min MV %", "number", "75", p_min_mv),
                        ],
                    ),
                ],
            ),
            sk::el(
                "flex wrap",
                vec![
                    sk::checkbox_row("check-row", "Default", p_default),
                    sk::checkbox_row("check-row", "Forced only", p_forced),
                    sk::checkbox_row("check-row", "Include HI", p_hi),
                    sk::checkbox_row("check-row", "Upgrades", p_upgrade),
                    sk::checkbox_row("check-row", "Auto-Sync", p_sync),
                ],
            ),
            sk::el(
                "flex",
                vec![
                    sk::btn_dis_fn(
                        "btn sm primary",
                        "Save Profile",
                        Box::new(move || !app.is_module_running("media-subtitles")),
                        "",
                        Box::new(save_profile),
                    ),
                    sk::show_if_boxed(
                        Box::new(move || edit_base.get().is_some()),
                        Box::new(move || {
                            sk::btn_boxed(
                                "btn sm",
                                "Cancel".to_string(),
                                false,
                                Box::new(reset_form),
                            )
                        }),
                    ),
                ],
            ),
        ],
    );

    let profiles_card = sk::el(
        "card",
        vec![
            sk::el(
                "card-head",
                vec![
                    sk::dyn_v_boxed(Box::new(move || {
                        sk::div_t(
                            "card-title",
                            crate::api::fmt_wrap(
                                "Subtitle Language Profiles (",
                                &(profiles.get().len()),
                                ")",
                            ),
                        )
                    })),
                    sk::show_if_boxed(
                        Box::new(move || edit_base.get().is_some()),
                        Box::new(move || {
                            sk::btn_boxed(
                                "btn xs",
                                "+ New Profile".to_string(),
                                false,
                                Box::new(reset_form),
                            )
                        }),
                    ),
                ],
            ),
            sk::dyn_v_boxed(Box::new(move || {
                let list = profiles.get();
                if list.is_empty() {
                    return sk::empty_state("No subtitle language profiles yet", "");
                }
                let rows: Vec<AnyView> = list
                    .into_iter()
                    .map(|p| {
                        let id = s_field(&p, &["id"]).to_string();
                        let name = s_field(&p, &["name"]).to_string();
                        let is_def = b_field(&p, &["is_default"]);
                        let langs_str: String = arr_field(&p, &["items"])
                            .iter()
                            .map(|it| s_field(it, &["lang"]))
                            .filter(|s| !s.is_empty())
                            .collect::<Vec<_>>()
                            .join(", ");
                        let score_hint = crate::api::sbuf!(
                            "Min score EP ",
                            i_field(&p, &["min_score_episode"]),
                            "% / MV ",
                            i_field(&p, &["min_score_movie"]),
                            "%"
                        );
                        let p_for_edit = p;
                        let id_del = id;
                        let langs_e = langs_str.clone();
                        let mut tags = vec![sk::strong_t(name)];
                        if is_def {
                            tags.push(sk::span_t("badge accent", "Default".to_string()));
                        }
                        tags.push(sk::span_t("badge mono", langs_str));
                        let acts = sk::el(
                            "flex",
                            vec![
                                sk::btn_boxed(
                                    "btn xs",
                                    "Edit".to_string(),
                                    false,
                                    Box::new(move || {
                                        let pf = &p_for_edit;
                                        edit_base.set(Some(pf.clone()));
                                        p_name.set(s_field(pf, &["name"]).to_string());
                                        p_langs.set(langs_e.clone());
                                        p_cutoff.set(s_field(pf, &["cutoff_lang"]).to_string());
                                        p_min_ep
                                            .set(i_field(pf, &["min_score_episode"]).to_string());
                                        p_min_mv.set(i_field(pf, &["min_score_movie"]).to_string());
                                        p_default.set(b_field(pf, &["is_default"]));
                                        p_forced.set(b_field(pf, &["only_forced"]));
                                        p_hi.set(
                                            arr_field(pf, &["items"])
                                                .iter()
                                                .any(|it| s_field(it, &["hi"]) != "exclude"),
                                        );
                                        p_upgrade.set(b_field(pf, &["upgrade_enabled"]));
                                        p_sync.set(b_field(pf, &["auto_sync_enabled"]));
                                    }),
                                ),
                                sk::btn_dis_fn(
                                    "btn xs danger",
                                    "Delete",
                                    Box::new(move || !app.is_module_running("media-subtitles")),
                                    "",
                                    Box::new(move || {
                                        spawn_mutation(
                                            app,
                                            "DELETE",
                                            crate::api::fmt_pre(
                                                "/api/v1/subtitles/profiles/",
                                                &(url_encode(&id_del)),
                                            ),
                                            None,
                                            "Subtitle profile deleted",
                                            Some(local_tick),
                                        );
                                    }),
                                ),
                            ],
                        );
                        sk::el(
                            "subbox row",
                            vec![
                                sk::el(
                                    "",
                                    vec![
                                        sk::el("flex wrap", tags),
                                        sk::div_t("field-hint mono", score_hint),
                                    ],
                                ),
                                acts,
                            ],
                        )
                    })
                    .collect();
                sk::el("stack", rows)
            })),
            editor,
        ],
    );

    let providers_card = sk::el(
        "card",
        vec![
            sk::div_t("card-title", "Subtitle Providers".to_string()),
            sk::dyn_v_boxed(Box::new(move || {
                let mut items: Vec<AnyView> = providers
                    .get()
                    .into_iter()
                    .map(|pr| {
                        let pid = s_field(&pr, &["provider", "id"]).to_string();
                        let pname = s_field(&pr, &["name"]).to_string();
                        let enabled = b_field(&pr, &["enabled"]);
                        let configured = b_field(&pr, &["configured"]);
                        let needs_creds = matches!(pid.as_str(), "opensubtitles" | "subdl");
                        let pid_tog = pid.clone();
                        let pid_tst = pid.clone();
                        let pid_cfg = pid.clone();
                        let mut acts = vec![sk::btn_boxed(
                            "btn xs",
                            if enabled { "Disable" } else { "Enable" }.to_string(),
                            false,
                            Box::new(move || {
                                spawn_mutation(
                                    app,
                                    "PATCH",
                                    crate::api::fmt_pre(
                                        "/api/v1/subtitles/providers/",
                                        &(url_encode(&pid_tog)),
                                    ),
                                    Some(json!({ "enabled": !enabled })),
                                    if enabled {
                                        "Provider disabled"
                                    } else {
                                        "Provider enabled"
                                    },
                                    Some(local_tick),
                                );
                            }),
                        )];
                        if needs_creds {
                            acts.push(sk::btn_boxed(
                                "btn xs",
                                "Configure".to_string(),
                                false,
                                Box::new(move || {
                                    prov_key.set(String::new());
                                    prov_user.set(String::new());
                                    prov_pass.set(String::new());
                                    cfg_prov.set(Some((pid_cfg.clone(), enabled)));
                                }),
                            ));
                        }
                        acts.push(sk::btn_dis_fn(
                            "btn xs primary",
                            "Test",
                            Box::new(move || !app.is_module_running("media-subtitles")),
                            "",
                            Box::new(move || {
                                let p = pid_tst.clone();
                                spawn_local(async move {
                                    match api_post(
                                        &crate::api::fmt_wrap(
                                            "/api/v1/subtitles/providers/",
                                            &(url_encode(&p)),
                                            "/test",
                                        ),
                                        json!({}),
                                    )
                                    .await
                                    {
                                        Ok(v) if b_field(&v, &["ok"]) => app.toast(
                                            "ok",
                                            crate::api::sbuf!(
                                                p,
                                                " OK (",
                                                i_field(&v, &["results_count"]),
                                                " results in ",
                                                i_field(&v, &["latency_ms"]),
                                                " ms)"
                                            ),
                                        ),
                                        Ok(v) => {
                                            let err = s_field(&v, &["error", "message"]);
                                            app.toast(
                                                "danger",
                                                if err.is_empty() {
                                                    crate::api::fmt_suf(&(p), " probe failed")
                                                } else {
                                                    crate::api::sbuf!(p, ": ", err)
                                                },
                                            );
                                        }
                                        Err(e) => app.toast("danger", e.to_string()),
                                    }
                                });
                            }),
                        ));
                        let left = sk::el(
                            "",
                            vec![
                                sk::el(
                                    "flex wrap",
                                    vec![sk::strong_t(pname), sk::span_t("badge mono", pid)],
                                ),
                                sk::el(
                                    "flex wrap",
                                    vec![
                                        sk::span_t(
                                            if enabled { "badge ok" } else { "badge info" },
                                            if enabled {
                                                "Enabled".to_string()
                                            } else {
                                                "Disabled".to_string()
                                            },
                                        ),
                                        sk::span_t(
                                            if configured { "badge ok" } else { "badge warn" },
                                            if configured {
                                                "Configured".to_string()
                                            } else {
                                                "Needs Key".to_string()
                                            },
                                        ),
                                    ],
                                ),
                            ],
                        );
                        sk::el("subbox row", vec![left, sk::el("flex wrap", acts)])
                    })
                    .collect();

                if let Some((pid, cur_enabled)) = cfg_prov.get() {
                    let is_os = pid == "opensubtitles";
                    let pid_save = pid.clone();
                    let mut fields = vec![
                        sk::el(
                            "card-head",
                            vec![
                                sk::div_t(
                                    "field-label",
                                    crate::api::fmt_wrap(
                                        "Configure ",
                                        &(pid),
                                        " Credentials (Vault write-only)",
                                    ),
                                ),
                                sk::btn_boxed(
                                    "btn xs",
                                    "Close".to_string(),
                                    false,
                                    Box::new(move || cfg_prov.set(None)),
                                ),
                            ],
                        ),
                        sk::field_input_ty(
                            "",
                            "password",
                            "API Key (leave blank to keep)",
                            prov_key,
                        ),
                    ];
                    if is_os {
                        fields.push(sk::el(
                            "two-col",
                            vec![
                                sk::field_input_ty("", "text", "OpenSubtitles Username", prov_user),
                                sk::field_input_ty(
                                    "",
                                    "password",
                                    "OpenSubtitles Password",
                                    prov_pass,
                                ),
                            ],
                        ));
                    }
                    fields.push(sk::btn_boxed(
                        "btn sm primary",
                        "Save Credentials".to_string(),
                        false,
                        Box::new(move || {
                            let mut body = json!({ "enabled": cur_enabled });
                            if let Some(o) = body.as_object_mut() {
                                let k = prov_key.get_untracked();
                                if !k.trim().is_empty() {
                                    o.insert("api_key".into(), json!(k.trim()));
                                }
                                if is_os {
                                    let u = prov_user.get_untracked();
                                    if !u.trim().is_empty() {
                                        o.insert("username".into(), json!(u.trim()));
                                    }
                                    let pw = prov_pass.get_untracked();
                                    if !pw.is_empty() {
                                        o.insert("password".into(), json!(pw));
                                    }
                                }
                            }
                            prov_key.set(String::new());
                            prov_user.set(String::new());
                            prov_pass.set(String::new());
                            cfg_prov.set(None);
                            spawn_mutation(
                                app,
                                "PATCH",
                                crate::api::fmt_pre(
                                    "/api/v1/subtitles/providers/",
                                    &(url_encode(&pid_save)),
                                ),
                                Some(body),
                                "Provider credentials saved",
                                Some(local_tick),
                            );
                        }),
                    ));
                    items.push(sk::el("subbox stack", fields));
                }
                sk::el("stack", items)
            })),
        ],
    );

    sk::el(
        "stack",
        vec![
            sk::show_if_boxed(
                Box::new(move || !app.is_module_running("media-subtitles")),
                Box::new(|| {
                    sk::el(
                        "banner warn",
                        vec![sk::span_t(
                            "",
                            "Subtitles module is disabled. Enable media-subtitles in Settings -> Setup."
                                .to_string(),
                        )],
                    )
                }),
            ),
            sk::el("two-col", vec![profiles_card, providers_card]),
        ],
    )
}
