//! P2397 is an attribution, not verification. Return candidates only, even
//! when all catalog IDs match. The caller must check YouTube independently.
use super::*;

const SEARCH: &str = "https://www.wikidata.org/w/api.php";
const ENDPOINT: &str = "https://query.wikidata.org/sparql";
const LIMIT: usize = 65;

fn query(key: &Lookup, items: &[u64]) -> String {
    // All properties are constants, values are validated IDs. Never interpolate
    // a search string or an untrusted entity name into SPARQL.
    let mut columns = String::new();
    let source = match key {
        Lookup::Series(ids) => {
            let mut pairs = String::new();
            for (p, id) in ids {
                pairs.push_str(&format!(" (wdt:{p} \"{id}\")"));
                columns.push_str(&format!(" OPTIONAL {{ ?item wdt:{p} ?{p} }}"));
            }
            format!("VALUES (?property ?id) {{ {pairs} }} ?item ?property ?id .")
        }
        Lookup::Title(_) => {
            let values = items
                .iter()
                .map(|id| format!(" wd:Q{id}"))
                .collect::<String>();
            format!("VALUES ?item {{ {values} }} BIND(EXISTS {{ ?item (wdt:P4835|wdt:P4983|wdt:P8600) ?seriesId }} AS ?series)")
        }
        Lookup::Channel(id) => format!("?item wdt:P2397 {} .", json!(id)),
    };
    let channels = r#"
        ?item p:P2397 ?statement .
        ?statement ps:P2397 ?channel; a wikibase:BestRank .
        FILTER NOT EXISTS { ?statement wikibase:rank wikibase:DeprecatedRank }
        FILTER NOT EXISTS { ?statement pq:P582 ?end }
        FILTER NOT EXISTS { ?statement pq:P580 ?start . FILTER(?start > NOW()) }
        OPTIONAL { ?statement pq:P407 ?language .
            OPTIONAL { ?language wdt:P218 ?lang }
            OPTIONAL { ?language rdfs:label ?languageName . FILTER(LANG(?languageName)="en") }
        }
        OPTIONAL { ?item wdt:P364/wdt:P218 ?original }
        OPTIONAL { ?statement pq:P1810 ?name }
        OPTIONAL { ?item rdfs:label ?label . FILTER(LANG(?label)="en") }
    "#;
    // Preserve even entities without a channel for conflict detection.
    let optional = if matches!(key, Lookup::Series(_)) {
        "OPTIONAL"
    } else {
        ""
    };
    let props = if let Lookup::Series(ids) = key {
        ids.keys().map(|p| format!(" ?{p}")).collect::<String>()
    } else if matches!(key, Lookup::Title(_)) {
        " ?series".to_owned()
    } else {
        String::new()
    };
    format!("SELECT DISTINCT ?original ?item ?channel ?lang ?languageName ?name ?label {props} WHERE {{ {source} {columns} {optional} {{ {channels} }} }} LIMIT {LIMIT}")
}

fn parse(key: &Lookup, data: &Value) -> Result<Vec<Candidate>> {
    let rows = data
        .pointer("/results/bindings")
        .and_then(Value::as_array)
        .ok_or_else(|| MonarrError::Network("Invalid Wikidata response.".into()))?;
    if rows.len() >= LIMIT {
        return Err(conflict());
    }
    let mut groups = std::collections::BTreeMap::<&str, Vec<Candidate>>::new();
    let mut series = HashSet::new();
    for row in rows {
        let field = |name: &str| row[name]["value"].as_str().unwrap_or("");
        let entity = field("item")
            .strip_prefix("http://www.wikidata.org/entity/Q")
            .filter(|s| !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit()))
            .ok_or_else(conflict)?;
        if let Lookup::Series(ids) = key {
            let mut matched = false;
            for (p, id) in ids {
                if row.get(*p).is_some() {
                    if field(p) != id {
                        return Err(conflict());
                    }
                    matched = true;
                }
            }
            if !matched {
                return Err(conflict());
            }
        }
        if field("series") == "true" {
            series.insert(entity);
        }
        let group = groups.entry(entity).or_default();
        if row.get("channel").is_none() {
            continue;
        }
        let id = field("channel");
        if !is_valid_channel_id(id)
            || (field("name").trim().is_empty() && field("label").trim().is_empty())
            || field("name").len() > 512
            || field("label").len() > 512
            || field("lang").len() > 3
            || field("languageName").len() > 128
        {
            return Err(conflict());
        }
        let mut candidate = Candidate {
            id: id.to_owned(),
            name: field("name").to_owned(),
            label: field("label").to_owned(),
            lang: field("lang").to_owned(),
            language_name: field("languageName").to_owned(),
            original: !field("lang").is_empty() && field("lang") == field("original"),
            ..Candidate::default()
        };
        if let Some(other) = group.iter_mut().find(|c| c.id == id) {
            // A multilingual series may have more than one original language.
            other.original |= candidate.original;
            candidate.original = other.original;
            if other != &candidate {
                return Err(conflict());
            }
        } else {
            group.push(candidate);
        }
    }
    if let Lookup::Title(title) = key {
        // Exact names win. A short search may find people, bands and several
        // shows. Only expand it to a series with a TV provider ID. Select the
        // entity before filtering editions or rechecking a requested channel.
        let exact = |group: &[Candidate]| {
            group
                .iter()
                .any(|c| words(&c.label) == *title || channel_name(&c.name) == *title)
        };
        if groups.values().any(|group| exact(group)) {
            groups.retain(|_, group| exact(group));
        } else {
            groups.retain(|id, group| {
                series.contains(id)
                    && group.iter().any(|c| {
                        title_prefix(&words(&c.label), title)
                            || title_prefix(&channel_name(&c.name), title)
                    })
            });
        }
    }
    if groups.len() > 1 {
        return Err(conflict());
    }
    let mut rows = groups.into_values().next().unwrap_or_default();
    if let Lookup::Channel(id) = key {
        rows.retain(|c| c.id == *id);
    }
    Ok(rows)
}

fn unavailable() -> MonarrError {
    MonarrError::Network("YouTube channel directory unavailable. Try again later.".into())
}

async fn request(engine: &YouTubeEngine, url: &str, params: &[(&str, &str)]) -> Result<Value> {
    #[cfg(test)]
    let url = engine.test_api_base.as_ref().map_or_else(
        || url.to_owned(),
        |base| {
            if url == SEARCH {
                format!("{base}/w/api.php")
            } else {
                format!("{base}/sparql")
            }
        },
    );
    if engine
        .discovery
        .cooldown
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .is_some_and(|until| until > Instant::now())
    {
        return Err(unavailable());
    }
    let response = engine
        .http
        .get(url)
        .query(params)
        .send()
        .await
        .map_err(|_| unavailable())?;
    if response.status() == reqwest::StatusCode::TOO_MANY_REQUESTS {
        let delay = response
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok()?.parse::<u64>().ok())
            .unwrap_or(60)
            .clamp(1, 86400);
        *engine
            .discovery
            .cooldown
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(Instant::now() + Duration::from_secs(delay));
    }
    if !response.status().is_success() {
        return Err(unavailable());
    }
    monarr_kernel::http::read_bounded_json(response, 256 * 1024)
        .await
        .map_err(|_| unavailable())
}

// Running the text search inside SPARQL can consume the entire source
// deadline on a cold query. Fetch the same bounded list of entity IDs first.
async fn title_items(engine: &YouTubeEngine, title: &str) -> Result<Vec<u64>> {
    let data = request(
        engine,
        SEARCH,
        &[
            ("action", "query"),
            ("format", "json"),
            ("list", "search"),
            ("srsearch", &format!("{title} haswbstatement:P2397")),
            ("srnamespace", "0"),
            ("srlimit", "8"),
            ("srprop", ""),
            ("utf8", "1"),
        ],
    )
    .await?;
    let rows = data
        .pointer("/query/search")
        .and_then(Value::as_array)
        .filter(|rows| rows.len() <= 8)
        .ok_or_else(unavailable)?;
    rows.iter()
        .map(|row| {
            row["title"]
                .as_str()
                .and_then(|s| s.strip_prefix('Q'))
                .filter(|s| !s.starts_with('0') && s.bytes().all(|b| b.is_ascii_digit()))
                .and_then(|s| s.parse().ok())
                .ok_or_else(unavailable)
        })
        .collect()
}

pub(super) async fn candidates(engine: &YouTubeEngine, key: &Lookup) -> Result<Vec<Candidate>> {
    let seconds = if matches!(key, Lookup::Title(_)) {
        5
    } else {
        4
    };
    tokio::time::timeout(Duration::from_secs(seconds), async {
        let mut items = Vec::new();
        if let Lookup::Title(title) = key {
            items = title_items(engine, title).await?;
            if items.is_empty() {
                return Ok(Vec::new());
            }
        }
        let data = request(
            engine,
            ENDPOINT,
            &[("format", "json"), ("query", &query(key, &items))],
        )
        .await?;
        parse(key, &data)
    })
    .await
    .map_err(|_| unavailable())?
}
