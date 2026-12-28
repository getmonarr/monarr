//! Read-only Seerr discovery. Accept just the public filter names. Neither
//! auth query parameters nor internal control-plane fields reach the provider.
use super::*;

async fn browse(st: &WebAppState, kind: &str, query: Vec<(String, String)>) -> Response {
    let mut payload = json!({"mode":"discover", "kind":kind});
    for (key, value) in query {
        match key.as_str() {
            "api_key" | "apikey" => continue,
            "page"
            | "language"
            | "genre"
            | "studio"
            | "keywords"
            | "excludeKeywords"
            | "network"
            | "status"
            | "sortBy"
            | "primaryReleaseDateGte"
            | "primaryReleaseDateLte"
            | "firstAirDateGte"
            | "firstAirDateLte"
            | "withRuntimeGte"
            | "withRuntimeLte"
            | "voteAverageGte"
            | "voteAverageLte"
            | "voteCountGte"
            | "voteCountLte"
            | "watchRegion"
            | "watchProviders"
            | "certification"
            | "certificationGte"
            | "certificationLte"
            | "certificationCountry"
            | "certificationMode" => {}
            _ => return json_err(StatusCode::BAD_REQUEST, "Unsupported discovery filter"),
        }
        if payload.get(&key).is_some() {
            return json_err(
                StatusCode::BAD_REQUEST,
                format!("Provide '{key}' only once"),
            );
        }
        payload[key] = json!(value);
    }
    let page = match payload["page"].as_str() {
        Some(s) => match s.parse::<u64>() {
            Ok(p @ 1..=500) => p,
            _ => return json_err(StatusCode::BAD_REQUEST, "Choose a page between 1 and 500"),
        },
        None => 1,
    };
    payload["page"] = json!(page);
    run_discover_list(st, payload, Some(kind), page).await
}

pub(super) async fn movies(
    State(st): State<WebAppState>,
    Query(q): Query<Vec<(String, String)>>,
) -> Response {
    browse(&st, "movie", q).await
}

pub(super) async fn tv(
    State(st): State<WebAppState>,
    Query(q): Query<Vec<(String, String)>>,
) -> Response {
    browse(&st, "tv", q).await
}

async fn by_language(
    st: &WebAppState,
    kind: &str,
    original: String,
    q: DiscoverPageQuery,
) -> Response {
    if original.len() != 2 || !original.bytes().all(|b| b.is_ascii_alphabetic()) {
        return json_err(
            StatusCode::BAD_REQUEST,
            "Use a two-letter original language code such as ja",
        );
    }
    let page = q.page.unwrap_or(1).clamp(1, 500);
    run_discover_list(
        st,
        json!({
            "mode":"discover", "kind":kind, "page":page,
            "original_language": original.to_ascii_lowercase(), "language":q.language
        }),
        Some(kind),
        page,
    )
    .await
}

pub(super) async fn movie_language(
    State(st): State<WebAppState>,
    AxumPath(language): AxumPath<String>,
    Query(q): Query<DiscoverPageQuery>,
) -> Response {
    by_language(&st, "movie", language, q).await
}

pub(super) async fn tv_language(
    State(st): State<WebAppState>,
    AxumPath(language): AxumPath<String>,
    Query(q): Query<DiscoverPageQuery>,
) -> Response {
    by_language(&st, "tv", language, q).await
}

pub(super) fn language_label(code: &str) -> Value {
    let languages = v1_routes::known_languages();
    let name = languages
        .as_array()
        .and_then(|list| list.iter().find(|v| v["iso_639_1"] == code));
    match name {
        Some(v) => json!({"iso_639_1":code,"englishName":v["english_name"],"name":v["name"]}),
        None => json!({"iso_639_1":code}),
    }
}

// Metadata IDs are not title IDs. Project just the documented fields and
// avoid the title enrichment and global membership checks used for movies.
fn private(data: Value) -> Response {
    crate::auth::with_no_store_private(Json(data).into_response())
}

fn incomplete() -> Response {
    json_err(
        StatusCode::BAD_GATEWAY,
        "The metadata provider returned an incomplete response.",
    )
}

async fn lookup(st: &WebAppState, query: Value) -> std::result::Result<Value, Response> {
    st.control
        .submit_request(json!({"__discover":query}))
        .await
        .map_err(|e| seerr_err_response(&e))
}

async fn search(st: &WebAppState, mode: &str, q: DiscoverPageQuery) -> Response {
    let Some(query) = q
        .query
        .as_deref()
        .or(q.q.as_deref())
        .map(str::trim)
        .filter(|t| !t.is_empty() && t.len() <= 512 && !t.chars().any(char::is_control))
    else {
        return json_err(
            StatusCode::BAD_REQUEST,
            "Enter a search term of up to 512 bytes",
        );
    };
    let page = q.page.unwrap_or(1).clamp(1, 500);
    let raw = match lookup(st, json!({"mode":mode, "query":query, "page":page})).await {
        Ok(raw) => raw,
        Err(resp) => return resp,
    };
    let Some(items) = raw["results"].as_array() else {
        return incomplete();
    };
    let results: Vec<_> = items
        .iter()
        .filter_map(|row| {
            let id = row["id"].as_u64().filter(|id| *id > 0)?;
            let name = row["name"].as_str().filter(|s| !s.trim().is_empty())?;
            let mut record = json!({"id":id,"name":name});
            if mode == "company_search" {
                record["logo_path"] = json!(row["logo_path"].as_str());
            }
            Some(record)
        })
        .collect();
    private(json!({
        "page": raw["page"].as_u64().unwrap_or(page),
        "totalPages": raw["total_pages"].as_u64().unwrap_or(1),
        "totalResults": raw["total_results"].as_u64().unwrap_or(results.len() as u64),
        "results": results
    }))
}

pub(super) async fn search_company(
    State(st): State<WebAppState>,
    Query(q): Query<DiscoverPageQuery>,
) -> Response {
    search(&st, "company_search", q).await
}
pub(super) async fn search_keyword(
    State(st): State<WebAppState>,
    Query(q): Query<DiscoverPageQuery>,
) -> Response {
    search(&st, "keyword_search", q).await
}

async fn entity(st: &WebAppState, mode: &str, raw_id: &str) -> Response {
    let id = match parse_positive_u64(raw_id, "metadata ID") {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let kind = if mode == "network" { "tv" } else { "movie" };
    let raw = match lookup(st, json!({"mode":mode, "kind":kind, "tmdb_id":id})).await {
        Ok(raw) => raw,
        Err(resp) => return resp,
    };
    if raw["id"].as_u64() != Some(id) || !raw["name"].is_string() {
        return incomplete();
    }
    let mut item = json!({"id":id,"name":raw["name"]});
    if mode != "keyword" {
        item["logoPath"] = json!(raw["logo_path"].as_str());
        item["originCountry"] = json!(raw["origin_country"].as_str());
    }
    private(item)
}

pub(super) async fn studio(
    State(st): State<WebAppState>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    entity(&st, "company", &id).await
}
pub(super) async fn network(
    State(st): State<WebAppState>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    entity(&st, "network", &id).await
}
pub(super) async fn keyword(
    State(st): State<WebAppState>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    entity(&st, "keyword", &id).await
}

#[derive(Deserialize)]
pub(super) struct ProviderQuery {
    #[serde(rename = "watchRegion")]
    region: Option<String>,
}

pub(super) async fn regions(State(st): State<WebAppState>) -> Response {
    let raw = match lookup(&st, json!({"mode":"watch_regions"})).await {
        Ok(raw) => raw,
        Err(resp) => return resp,
    };
    let Some(rows) = raw["results"].as_array() else {
        return incomplete();
    };
    let regions = rows
        .iter()
        .filter_map(|row| {
            let country = row["iso_3166_1"].as_str()?;
            Some(
                json!({"iso_3166_1":country,"english_name":row["english_name"].as_str()?,
            "native_name":row["native_name"].as_str()}),
            )
        })
        .collect();
    private(Value::Array(regions))
}

async fn providers(st: &WebAppState, kind: &str, q: ProviderQuery) -> Response {
    let Some(region) = q
        .region
        .as_deref()
        .filter(|code| code.len() == 2 && code.bytes().all(|b| b.is_ascii_alphabetic()))
    else {
        return json_err(
            StatusCode::BAD_REQUEST,
            "Choose a two-letter watchRegion such as US",
        );
    };
    let region = region.to_ascii_uppercase();
    let raw = match lookup(
        st,
        json!({"mode":"watch_providers", "kind":kind, "watchRegion":region}),
    )
    .await
    {
        Ok(raw) => raw,
        Err(resp) => return resp,
    };
    let Some(rows) = raw["results"].as_array() else {
        return incomplete();
    };
    let providers = rows
        .iter()
        .filter_map(|row| {
            let id = row["provider_id"].as_u64().filter(|id| *id > 0)?;
            let priority = row["display_priorities"]
                .get(&region)
                .and_then(Value::as_u64)
                .or_else(|| row["display_priority"].as_u64());
            Some(
                json!({"id":id, "name":row["provider_name"].as_str()?, "displayPriority":priority,
            "logoPath":row["logo_path"].as_str()}),
            )
        })
        .collect();
    private(Value::Array(providers))
}

pub(super) async fn movie_providers(
    State(st): State<WebAppState>,
    Query(q): Query<ProviderQuery>,
) -> Response {
    providers(&st, "movie", q).await
}
pub(super) async fn tv_providers(
    State(st): State<WebAppState>,
    Query(q): Query<ProviderQuery>,
) -> Response {
    providers(&st, "tv", q).await
}

async fn certifications(st: &WebAppState, kind: &str) -> Response {
    let raw = match lookup(st, json!({"mode":"certifications", "kind":kind})).await {
        Ok(raw) => raw,
        Err(resp) => return resp,
    };
    let Some(regions) = raw["certifications"].as_object() else {
        return incomplete();
    };
    let mut out = Map::new();
    for (region, entries) in regions {
        if region.len() != 2 || !region.bytes().all(|b| b.is_ascii_alphabetic()) {
            continue;
        }
        let Some(list) = entries.as_array() else {
            return incomplete();
        };
        let ratings = list
            .iter()
            .filter_map(|v| {
                Some(json!({
                    "certification": v["certification"].as_str()?,
                    "meaning": v["meaning"].as_str(), "order": v["order"].as_i64()
                }))
            })
            .collect();
        out.insert(region.clone(), Value::Array(ratings));
    }
    private(json!({"certifications":out}))
}

pub(super) async fn movie_certifications(State(st): State<WebAppState>) -> Response {
    certifications(&st, "movie").await
}
pub(super) async fn tv_certifications(State(st): State<WebAppState>) -> Response {
    certifications(&st, "tv").await
}
