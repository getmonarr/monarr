//! Resolve production credits from TMDB at search time, without a registry of studio IDs.
use super::{MonarrError, Result, WebAppState, WebReadCache};
use serde_json::json;
use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

fn normalize(name: &str) -> String {
    name.split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty())
        .map(str::to_lowercase)
        .collect::<Vec<_>>()
        .join(" ")
}

// Exact names always qualify. For a short brand, accept production divisions,
// but not arbitrary substring hits returned by the provider's fuzzy search.
fn matches_company(term: &str, name: &str) -> bool {
    let name = normalize(name);
    if name == term {
        return true;
    }
    let name = name.strip_prefix("the ").unwrap_or(&name);
    let name = name.strip_prefix("studio ").unwrap_or(name);
    let name = if term.starts_with("disney") {
        name.strip_prefix("walt ").unwrap_or(name)
    } else {
        name
    };
    if term == "disney" && matches!(name, "disneynature" | "disneytoon studios") {
        return true;
    }
    // TMDB can also return a shorter canonical name for a full studio name.
    let Some(rest) = name.strip_prefix(term).or_else(|| term.strip_prefix(name)) else {
        return false;
    };
    const DIVISIONS: &[&str] = &[
        "animation",
        "pictures",
        "films",
        "film",
        "motion",
        "movies",
        "entertainment",
        "studios",
        "studio",
        "productions",
        "production",
        "television",
        "channel",
        "media",
        "cinema",
        "company",
        "classics",
        "group",
        "skg",
        "inc",
        "ltd",
        "international",
        "home",
        "video",
        "feature",
        "distribution",
        "bros",
        "brothers",
    ];
    rest.is_empty()
        || (rest.starts_with(' ') && rest.split_whitespace().all(|w| DIVISIONS.contains(&w)))
}

async fn companies(
    st: &WebAppState,
    cache: &WebReadCache,
    query: &str,
) -> Result<Arc<Vec<(u64, String)>>> {
    let term = normalize(query);
    cache
        .studio_companies(&term)
        .get_or_fetch(|| async {
            // Company pages are independent of movie pages. Bound the extra
            // lookups for common terms and keep earlier hits if a later page fails.
            let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
            let mut matches = Vec::new();
            for page in 1..=3_u64 {
                let lookup = st.control.submit_request(json!({
                    "__discover": {"mode":"company_search", "kind":"movie", "query":query, "page":page}
                }));
                let response = tokio::time::timeout_at(deadline, lookup)
                    .await
                    .unwrap_or_else(|_| Err(MonarrError::Network("company search timed out".into())));
                let response = match response {
                    Ok(value) => value,
                    Err(_) if !matches.is_empty() => break,
                    Err(err) => return Err(err),
                };
                let Some(rows) = response["results"].as_array() else {
                    if !matches.is_empty() {
                        break;
                    }
                    return Err(MonarrError::Parse("missing company results".into()));
                };
                matches.extend(rows.iter().filter_map(|row| {
                    let id = row["id"].as_u64().filter(|&id| id > 0)?;
                    let name = row["name"].as_str()?.trim();
                    matches_company(&term, name).then(|| (id, name.to_owned()))
                }));
                if rows.is_empty() || page >= response["total_pages"].as_u64().unwrap_or(1) {
                    break;
                }
            }
            Ok(matches)
        })
        .await
}

pub(super) async fn resolve(
    st: &WebAppState,
    cache: &WebReadCache,
    query: &str,
) -> Result<Option<(String, String)>> {
    let query = match query.rsplit_once(char::is_whitespace) {
        Some((brand, word)) if word.eq_ignore_ascii_case("movies") => brand.trim_end(),
        _ => query,
    };
    let term = normalize(query);
    if term.is_empty() {
        return Ok(None);
    }
    // Keep the existing Disney family search. Pixar has separate production
    // credits, so resolve both names through the same provider and cache.
    let (matches, related, term) = match term.as_str() {
        "disney"
        | "walt disney"
        | "disney studios"
        | "walt disney studios"
        | "walt disney productions"
        | "the walt disney company" => {
            let (disney, pixar) = tokio::join!(
                companies(st, cache, "Disney"),
                companies(st, cache, "Pixar")
            );
            (disney?, pixar.ok(), "disney")
        }
        _ => (companies(st, cache, query).await?, None, term.as_str()),
    };
    let Some((_, name)) = matches.first() else {
        return Ok(None);
    };
    let label = if term == "disney" {
        "Disney"
    } else {
        // Prefer the provider's spelling and capitalization in the results heading.
        name.to_ascii_lowercase()
            .find(term)
            .and_then(|i| name.get(i..i + term.len()))
            .unwrap_or(name)
    };
    let ids = matches
        .iter()
        .chain(related.iter().flat_map(|rows| rows.iter()))
        .map(|(id, _)| *id)
        .collect::<BTreeSet<_>>();
    let companies = ids.iter().map(u64::to_string).collect::<Vec<_>>().join("|");
    Ok(Some((label.to_owned(), companies)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn studio_search_matches_full_names_and_production_divisions_only() {
        assert!(matches_company("a24", "A24"));
        assert!(matches_company("ghibli", "Studio Ghibli"));
        assert!(matches_company("pixar animation studios", "Pixar"));
        assert!(matches_company("warner bros", "Warner Bros. Pictures"));
        assert!(matches_company("disney", "Walt Disney Animation Studios"));
        assert!(matches_company("disney", "Disneynature"));
        assert!(matches_company("plan b", "Plan B Entertainment"));
        assert!(matches_company("la fabrique", "La Fabrique"));
        assert!(matches_company("glass orchard", "Glass Orchard Movies"));
        assert!(!matches_company("universal", "Universal Music Group"));
        assert!(!matches_company("disney on ice", "Walt Disney Pictures"));
        assert!(!matches_company("star", "Starlight Films"));
    }
}
