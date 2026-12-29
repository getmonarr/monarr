use crate::http::{decode_html_entities, FetchOutcome, PoliteHttpClient};
use monarr_db::horizon::normalize_title_key;
use monarr_db::Database;
use quick_xml::events::Event;
use quick_xml::Reader;
use std::collections::{BTreeSet, HashMap, HashSet};

const REDDIT_TV_RSS: &str = "https://www.reddit.com/r/television/hot.rss?limit=50";
const REDDIT_MOVIES_RSS: &str = "https://www.reddit.com/r/movies/hot.rss?limit=50";
const MAX_FEED_BYTES: usize = 512 * 1024;

#[derive(Debug, Clone)]
pub struct BuzzPost {
    pub kind: String,
    pub normalized_title: String,
}

pub fn parse_reddit_atom_titles(xml: &str, kind: &str) -> Vec<BuzzPost> {
    let capped = if xml.len() > MAX_FEED_BYTES {
        let mut end = MAX_FEED_BYTES;
        while !xml.is_char_boundary(end) && end > 0 {
            end -= 1;
        }
        &xml[..end]
    } else {
        xml
    };

    let mut reader = Reader::from_str(capped);
    let mut in_entry = false;
    let mut in_title = false;
    let mut current_title = String::new();
    let mut posts = Vec::new();
    let mut buf = Vec::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => match e.name().as_ref() {
                b"entry" | b"item" => in_entry = true,
                b"title" if in_entry => {
                    in_title = true;
                    current_title.clear();
                }
                _ => {}
            },
            Ok(Event::Text(e)) if in_title => {
                current_title.push_str(&String::from_utf8_lossy(e.as_ref()));
            }
            // Decoded with the rest of the title.
            Ok(Event::GeneralRef(e)) if in_title => {
                current_title.push('&');
                current_title.push_str(&String::from_utf8_lossy(e.as_ref()));
                current_title.push(';');
            }
            Ok(Event::CData(e)) if in_title => {
                if let Ok(t) = std::str::from_utf8(e.as_ref()) {
                    current_title.push_str(t);
                }
            }
            Ok(Event::End(e)) => match e.name().as_ref() {
                b"title" if in_title => {
                    in_title = false;
                    let decoded = decode_html_entities(&current_title);
                    let norm = normalize_title_key(&decoded);
                    if !norm.is_empty() {
                        posts.push(BuzzPost {
                            kind: kind.to_string(),
                            normalized_title: norm,
                        });
                    }
                }
                b"entry" | b"item" => in_entry = false,
                _ => {}
            },
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    posts
}

fn contains_whole_phrase(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() || haystack.len() < needle.len() {
        return false;
    }
    let hb = haystack.as_bytes();
    let mut start = 0;
    while let Some(pos) = haystack[start..].find(needle) {
        let abs = start + pos;
        let left_ok = abs == 0 || hb[abs - 1] == b' ';
        let right_idx = abs + needle.len();
        let right_ok = right_idx == hb.len() || hb[right_idx] == b' ';
        if left_ok && right_ok {
            return true;
        }
        start = abs + 1;
    }
    false
}

/// Match Reddit hot posts against existing Horizon titles `(title_id, kind, normalized_title)`.
/// Only matches titles with normalized length >= 4 to prevent false positives on short words.
pub fn match_reddit_mentions(
    posts: &[BuzzPost],
    titles: &[(String, String, String)],
) -> HashMap<String, u32> {
    let mut indexed_by_kind: HashMap<&str, HashSet<&str>> = HashMap::new();
    let mut word_lens_by_kind: HashMap<&str, BTreeSet<usize>> = HashMap::new();
    let mut fallback_titles: Vec<(&str, &str, &str)> = Vec::new();

    for (title_id, kind, norm_title) in titles {
        if norm_title.len() < 4 {
            continue;
        }
        let words = norm_title.split(' ');
        let mut count = 0usize;
        let mut canonical = true;
        for w in words {
            if w.is_empty() {
                canonical = false;
                break;
            }
            count += 1;
        }
        if canonical && count > 0 {
            indexed_by_kind
                .entry(kind.as_str())
                .or_default()
                .insert(norm_title.as_str());
            word_lens_by_kind
                .entry(kind.as_str())
                .or_default()
                .insert(count);
        } else {
            fallback_titles.push((title_id.as_str(), kind.as_str(), norm_title.as_str()));
        }
    }

    let mut phrase_hits: HashMap<(&str, &str), u32> = HashMap::new();
    let mut token_spans: Vec<(usize, usize)> = Vec::new();
    let mut seen_in_post: HashSet<&str> = HashSet::new();

    for post in posts {
        let kind = post.kind.as_str();
        let Some(candidates) = indexed_by_kind.get(kind) else {
            continue;
        };
        let Some(word_lens) = word_lens_by_kind.get(kind) else {
            continue;
        };
        let hay = post.normalized_title.as_str();
        token_spans.clear();
        let mut byte_idx = 0usize;
        for part in hay.split(' ') {
            let start = byte_idx;
            let end = start + part.len();
            if !part.is_empty() {
                token_spans.push((start, end));
            }
            byte_idx = end + 1;
        }
        if token_spans.is_empty() {
            continue;
        }
        seen_in_post.clear();
        for &w in word_lens {
            if w > token_spans.len() {
                break;
            }
            for i in 0..=(token_spans.len() - w) {
                let start = token_spans[i].0;
                let end = token_spans[i + w - 1].1;
                let slice = &hay[start..end];
                if candidates.contains(slice) && seen_in_post.insert(slice) {
                    *phrase_hits.entry((kind, slice)).or_insert(0) += 1;
                }
            }
        }
    }

    let mut counts: HashMap<String, u32> = HashMap::new();
    for (title_id, kind, norm_title) in titles {
        if norm_title.len() < 4 {
            continue;
        }
        if let Some(&hits) = phrase_hits.get(&(kind.as_str(), norm_title.as_str())) {
            if hits > 0 {
                counts.insert(title_id.clone(), hits);
            }
        }
    }
    for (title_id, kind, norm_title) in fallback_titles {
        let mut hits = 0u32;
        for post in posts {
            if post.kind == kind && contains_whole_phrase(&post.normalized_title, norm_title) {
                hits += 1;
            }
        }
        if hits > 0 {
            counts.insert(title_id.to_string(), hits);
        }
    }
    counts
}

pub async fn collect_hot_posts(http: &PoliteHttpClient, db: &Database) -> Vec<BuzzPost> {
    let mut posts = Vec::new();
    for (src, kind, url) in [
        ("reddit_tv", "tv", REDDIT_TV_RSS),
        ("reddit_movies", "movie", REDDIT_MOVIES_RSS),
    ] {
        match http.get_text(src, url, Some(db), false).await {
            Ok(FetchOutcome::Fetched { body, .. }) => {
                posts.extend(parse_reddit_atom_titles(&body, kind));
            }
            Ok(FetchOutcome::NotModified) => {}
            Err(e) => {
                tracing::debug!(source = src, error = %e, "reddit buzz feed skipped");
            }
        }
    }
    posts
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_atom_entries_and_matches_whole_phrases_without_short_noise() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
        <feed xmlns="http://www.w3.org/2005/Atom">
          <entry><title>Severance Season 2 Episode 1 Discussion</title></entry>
          <entry><title>[Spoilers] Severance theory thread</title></entry>
          <entry><title>From what I watched last night</title></entry>
          <entry><title>The Pitt is incredible medical drama</title></entry>
          <entry><title>Law &amp; Order: what &#39;s next</title></entry>
        </feed>"#;
        let posts = parse_reddit_atom_titles(xml, "tv");
        assert_eq!(posts.len(), 5);

        let titles = vec![
            (
                "tv:1".to_string(),
                "tv".to_string(),
                "severance".to_string(),
            ),
            ("tv:2".to_string(), "tv".to_string(), "from".to_string()), // "from" is len 4, wait: "From" matches "from what..." -> wait let's test len < 4 like "it" or "you"
            ("tv:3".to_string(), "tv".to_string(), "you".to_string()),
            ("tv:4".to_string(), "tv".to_string(), "pitt".to_string()),
            (
                "tv:5".to_string(),
                "tv".to_string(),
                normalize_title_key("Law & Order"),
            ),
            (
                "mv:1".to_string(),
                "movie".to_string(),
                "severance".to_string(),
            ),
        ];
        let matched = match_reddit_mentions(&posts, &titles);
        assert_eq!(matched.get("tv:1").copied(), Some(2));
        assert_eq!(matched.get("tv:4").copied(), Some(1));
        assert_eq!(matched.get("tv:5").copied(), Some(1));
        assert!(!matched.contains_key("tv:3")); // < 4 chars rejected
        assert!(!matched.contains_key("mv:1")); // wrong kind
    }

    #[test]
    fn indexed_match_matches_reference_scan_for_duplicates_phrases_and_edge_cases() {
        let posts = vec![
            BuzzPost {
                kind: "tv".into(),
                normalized_title: "severance severance season 2 law order".into(),
            },
            BuzzPost {
                kind: "tv".into(),
                normalized_title: "the severance  show law order".into(),
            },
            BuzzPost {
                kind: "movie".into(),
                normalized_title: "dune part two and dune part two again".into(),
            },
        ];
        let titles: Vec<(String, String, String)> = vec![
            ("tv:dup".into(), "tv".into(), "severance".into()),
            ("tv:phrase".into(), "tv".into(), "law order".into()),
            ("tv:missing".into(), "tv".into(), "nonexistent show".into()),
            ("tv:short".into(), "tv".into(), "law".into()),
            ("tv:double_sp".into(), "tv".into(), "severance  show".into()),
            ("mv:dune".into(), "movie".into(), "dune part two".into()),
            ("tv:dup_id2".into(), "tv".into(), "severance".into()),
        ];

        let mut expected = HashMap::new();
        for (title_id, kind, norm_title) in &titles {
            if norm_title.len() < 4 {
                continue;
            }
            let hits = posts
                .iter()
                .filter(|p| {
                    p.kind == *kind && contains_whole_phrase(&p.normalized_title, norm_title)
                })
                .count() as u32;
            if hits > 0 {
                expected.insert(title_id.clone(), hits);
            }
        }

        assert_eq!(match_reddit_mentions(&posts, &titles), expected);
    }
}
