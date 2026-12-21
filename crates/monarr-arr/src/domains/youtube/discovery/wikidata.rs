//! P2397 is an attribution, not verification. Return candidates only, even
//! when all catalog IDs match. The caller must check YouTube independently.
use super::*;

const ENDPOINT: &str = "https://query.wikidata.org/sparql";
const LIMIT: usize = 65;

fn query(key: &Lookup) -> String {
    // All properties are constants, values are validated IDs or normalized
    // alphanumeric words. Never interpolate raw user input into SPARQL.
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
        Lookup::Title(q) => format!(
            r#"SERVICE wikibase:mwapi {{
            bd:serviceParam wikibase:endpoint "www.wikidata.org"; wikibase:api "Search"; wikibase:limit 8;
                mwapi:srsearch {q}; mwapi:srlimit 8 .
            ?item wikibase:apiOutputItem mwapi:title .
        }}"#,
            q = json!(format!("{q} haswbstatement:P2397"))
        ),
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
        // An entity search also returns partial hits. Only a whole title
        // or one of that show's localized channel names can select a group.
        groups.retain(|_, group| {
            group
                .iter()
                .any(|c| words(&c.label) == *title || channel_name(&c.name) == *title)
        });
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

pub(super) async fn candidates(engine: &YouTubeEngine, key: &Lookup) -> Result<Vec<Candidate>> {
    let url = ENDPOINT;
    #[cfg(test)]
    let url = engine
        .test_api_base
        .as_ref()
        .map_or_else(|| url.to_owned(), |base| format!("{base}/sparql"));
    let unavailable =
        || MonarrError::Network("YouTube channel directory unavailable. Try again later.".into());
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
        .query(&[("format", "json"), ("query", &query(key))])
        .timeout(Duration::from_secs(4))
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
    let data = monarr_kernel::http::read_bounded_json(response, 256 * 1024)
        .await
        .map_err(|_| unavailable())?;
    parse(key, &data)
}
