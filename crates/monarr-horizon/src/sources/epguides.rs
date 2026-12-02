use crate::http::{FetchOutcome, PoliteHttpClient};
use crate::sources::{EpguidesEntry, SourceBatchResult};
use monarr_core::Result;
use monarr_db::horizon::normalize_title_key;
use monarr_db::Database;

const EPGUIDES_URL: &str = "https://epguides.com/common/allshows.txt";

pub async fn collect(http: &PoliteHttpClient, db: &Database) -> Result<SourceBatchResult> {
    match http
        .get_text("epguides", EPGUIDES_URL, Some(db), true)
        .await?
    {
        FetchOutcome::NotModified => Ok(SourceBatchResult {
            source: "epguides".to_string(),
            not_modified: true,
            ..Default::default()
        }),
        FetchOutcome::Fetched {
            body,
            etag,
            last_modified,
        } => {
            let entries = parse_epguides_csv(&body);
            Ok(SourceBatchResult {
                source: "epguides".to_string(),
                epguides_entries: entries,
                etag,
                last_modified,
                http_fetched: true,
                ..Default::default()
            })
        }
    }
}

pub fn parse_epguides_csv(csv: &str) -> Vec<EpguidesEntry> {
    let mut out = Vec::new();
    for (idx, line) in csv.lines().enumerate() {
        if idx == 0 || line.trim().is_empty() {
            continue;
        }
        let cols = split_csv_row(line);
        if cols.len() < 11 {
            continue;
        }
        let title = cols[0].trim().to_string();
        if title.is_empty() {
            continue;
        }
        let tvmaze_id = cols[3].trim().parse::<u64>().ok().filter(|&v| v > 0);
        let network = (!cols[8].trim().is_empty()).then(|| cols[8].trim().to_string());
        let country = (!cols[9].trim().is_empty()).then(|| cols[9].trim().to_string());
        let on_hiatus = cols[10].trim().eq_ignore_ascii_case("y")
            || cols[10].trim() == "1"
            || cols[10].trim().eq_ignore_ascii_case("true");
        let normalized_title = normalize_title_key(&title);
        out.push(EpguidesEntry {
            title,
            normalized_title,
            tvmaze_id,
            network,
            country,
            on_hiatus,
        });
    }
    out
}

fn split_csv_row(line: &str) -> Vec<String> {
    let mut fields = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' => {
                if in_quotes && chars.peek() == Some(&'"') {
                    cur.push('"');
                    chars.next();
                } else {
                    in_quotes = !in_quotes;
                }
            }
            ',' if !in_quotes => {
                fields.push(std::mem::take(&mut cur));
            }
            _ => cur.push(c),
        }
    }
    fields.push(cur);
    fields
}
