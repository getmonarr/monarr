use super::*;
use crate::api::strip_html_noise;
use crate::views::schedule::model::valid_imdb_id;

fn synopsis(item: &Value) -> String {
    for source in [&item["metadata_json"], item] {
        for key in ["overview", "synopsis", "description", "summary"] {
            if let Some(text) = source[key].as_str() {
                let cleaned = strip_html_noise(text);
                if !cleaned.is_empty() {
                    return cleaned;
                }
            }
        }
    }
    String::new()
}

fn facts(item: &Value, detail: &Value) -> String {
    let sources = [&item["metadata_json"], item, detail];
    let mut parts = Vec::new();
    for source in sources {
        let genres = arr_field(source, &["genres"])
            .iter()
            .filter_map(|g| g.as_str().or_else(|| g["name"].as_str()))
            .map(str::trim)
            .filter(|g| !g.is_empty())
            .take(6)
            .collect::<Vec<_>>();
        if !genres.is_empty() {
            parts.push(genres.join(", "));
            break;
        }
    }
    let text = |key: &str| {
        sources
            .iter()
            .find_map(|v| v[key].as_str().map(str::trim).filter(|s| !s.is_empty()))
    };
    if let Some(rating) = text("certification") {
        parts.push(rating.to_owned());
    }
    let kind = s_field(item, &["kind"]);
    if matches!(kind, "movie" | "tv") {
        let mins = sources
            .iter()
            .map(|v| i_field(v, &["runtime", "runtime_mins", "runtime_minutes"]))
            .find(|&m| m > 0);
        if let Some(mins) = mins {
            parts.push(if kind == "tv" {
                format!("{mins} min per episode")
            } else {
                fmt_duration(mins.saturating_mul(60))
            });
        }
    }
    if let Some(source) = text("network")
        .or_else(|| text("studio"))
        .or_else(|| text("author"))
    {
        parts.push(source.to_owned());
    }
    parts.join(" · ")
}

// A non-numeric catalog ID or a conflicting provider match must not
// trigger a lookup, even if another source gives us a usable number.
fn tmdb_id(
    meta: &Value,
    external: &str,
    mut ids: std::collections::BTreeSet<String>,
) -> Option<u64> {
    if !meta["tmdb_id"].is_null() {
        ids.insert(meta["tmdb_id"].as_u64()?.to_string());
    }
    if let Some((scheme, id)) = external.split_once(':') {
        if scheme.eq_ignore_ascii_case("tmdb") {
            ids.insert(id.to_owned());
        }
    }
    let id = ids.first()?;
    if ids.len() != 1 || !id.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    id.parse().ok().filter(|&n| n > 0)
}

fn video_ids(item: &Value, ids: &[Value]) -> (Option<u64>, Option<String>) {
    let mut providers = episodes::provider_ids(ids);
    let meta = &item["metadata_json"];
    let external = s_field(item, &["external_id"]).trim();
    let tid = tmdb_id(meta, external, providers.remove("TMDB").unwrap_or_default());
    let mut imdb = providers.remove("IMDb").unwrap_or_default();
    for raw in [
        s_field(meta, &["imdb_id"]),
        external.strip_prefix("imdb:").unwrap_or(external),
    ] {
        if let Some(id) = valid_imdb_id(raw) {
            imdb.insert(id);
        }
    }
    let iid = if imdb.len() == 1 {
        imdb.first().and_then(|s| valid_imdb_id(s))
    } else {
        None
    };
    (tid, iid)
}

// Discover can supply a normalized TMDB number alongside the provider's
// own ID. Both must agree, and movies and shows have separate ID spaces.
fn matches_title(v: &Value, kind: &str, id: u64) -> bool {
    v.get("tmdb_id")
        .or_else(|| v.get("id"))
        .and_then(Value::as_u64)
        == Some(id)
        && v.get("id").is_none_or(|value| value.as_u64() == Some(id))
        && s_field(v, &["media_type", "kind"]) == kind
        && v.get("kind")
            .is_none_or(|value| value.as_str() == Some(kind))
}

#[derive(Clone)]
pub(super) struct Lookup {
    path: String,
    detail: ArcRwSignal<Option<Value>>,
}

// Share one optional lookup across tab switches and catalog refreshes.
// A late reply can only update its own title's signal.
fn discover(kind: &str, id: u64, cache: StoredValue<Option<Lookup>>) -> ArcRwSignal<Option<Value>> {
    let path = format!("/api/v1/discover/{kind}/{id}");
    if let Some(prev) = cache.get_value().filter(|prev| prev.path == path) {
        return prev.detail;
    }
    let detail = ArcRwSignal::new(None);
    cache.set_value(Some(Lookup {
        path: path.clone(),
        detail: detail.clone(),
    }));
    let result = detail.clone();
    let kind = kind.to_owned();
    spawn_req_res(
        "GET",
        path,
        None,
        Box::new(move |response| {
            let response = response.unwrap_or(Value::Null);
            let v = response.pointer("/candidates/0").unwrap_or(&response);
            result.set(Some(if matches_title(v, &kind, id) {
                v.clone()
            } else {
                Value::Null
            }));
        }),
    );
    detail
}

pub(super) fn panel(
    item: StoredValue<Value>,
    ids: &[Value],
    cache: StoredValue<Option<Lookup>>,
) -> AnyView {
    let mut links = Vec::new();
    let local = item.with_value(synopsis);
    let lookup = item.with_value(|item| {
        let kind = s_field(item, &["kind"]);
        if !matches!(kind, "movie" | "tv") {
            return None;
        }
        let (tmdb, imdb) = video_ids(item, ids);
        if let Some(id) = imdb {
            links.push(dom::ext_link(
                "item-info-link",
                format!("https://www.imdb.com/title/{id}/"),
                "IMDb ↗",
            ));
        }
        let id = tmdb?;
        links.push(dom::ext_link(
            "item-info-link",
            format!("https://www.themoviedb.org/{kind}/{id}"),
            "TMDB ↗",
        ));
        local.is_empty().then(|| discover(kind, id, cache))
    });
    let description = dom::dyn_v(move || {
        let detail = lookup.as_ref().and_then(|lookup| lookup.get());
        let pending = lookup.is_some() && detail.is_none();
        let data = detail.as_ref().unwrap_or(&Value::Null);
        let facts = item.with_value(|item| facts(item, data));
        let text = if local.is_empty() {
            synopsis(data)
        } else {
            local.clone()
        };
        let mut rows = Vec::new();
        if !facts.is_empty() {
            rows.push(dom::p_t("item-facts sensitive-text", facts));
        }
        if !text.is_empty() {
            rows.push(dom::p_t("item-synopsis sensitive-text", text));
        } else {
            let hint = if pending {
                "Loading synopsis…"
            } else {
                "No synopsis available."
            };
            rows.push(dom::p_t("field-hint", hint.into()));
        }
        dom::el("item-description", rows)
    });
    let mut content = vec![description];
    if !links.is_empty() {
        content.push(dom::el("flex wrap", links));
    }
    dom::el("item-info", content)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn movie_details_use_catalog_metadata_without_files_or_nodes() {
        let movie = json!({"kind":"movie", "metadata_json":{
            "overview":"<p>Two friends build a boat.</p>", "genres":["Adventure", "Family"],
            "runtime":106, "certification":"PG", "studio":"Harbor Films"
        }});
        assert_eq!(synopsis(&movie), "Two friends build a boat.");
        assert_eq!(
            facts(&movie, &Value::Null),
            "Adventure, Family · PG · 1h 46m · Harbor Films"
        );
    }

    #[test]
    fn missing_fields_fall_back_without_replacing_local_metadata() {
        let show = json!({"kind":"tv", "metadata_json":{
            "overview":" ", "summary":"<b></b>", "network":"South Coast", "runtime":42
        }});
        let detail = json!({"genres":[{"name":"Drama"}], "runtime":50});
        assert_eq!(synopsis(&show), "");
        assert_eq!(
            facts(&show, &detail),
            "Drama · 42 min per episode · South Coast"
        );
        assert_eq!(
            synopsis(&json!({"metadata_json":{"overview":" ", "description":"A travel diary."}})),
            "A travel diary."
        );
        assert_eq!(
            facts(
                &json!({"kind":"movie","metadata_json":{"runtime":0}}),
                &Value::Null
            ),
            ""
        );
    }

    #[test]
    fn provider_links_require_a_single_valid_identity() {
        let item = json!({"metadata_json":{"tmdb_id":12}, "external_id":"imdb:tt1234567"});
        let ids = [json!({"scheme":"tmdb", "value":"12"})];
        assert_eq!(video_ids(&item, &ids), (Some(12), Some("tt1234567".into())));
        let conflicts = [
            json!({"scheme":"tmdb", "value":"34"}),
            json!({"scheme":"imdb", "value":"tt7654321"}),
        ];
        assert_eq!(video_ids(&item, &conflicts), (None, None));
        let bad = json!({"external_id":"tmdb:12/other", "metadata_json":{"imdb_id":"tt1234?x"}});
        assert_eq!(video_ids(&bad, &[]), (None, None));
        for bad in [
            json!({"external_id":"TMDB:34"}),
            json!({"metadata_json":{"tmdb_id":"34"}}),
        ] {
            assert_eq!(video_ids(&bad, &ids).0, None);
        }
    }

    #[test]
    fn discovery_must_match_both_identity_and_media_type() {
        let movie = json!({"tmdb_id":12,"id":12,"media_type":"movie"});
        assert!(matches_title(&movie, "movie", 12));
        assert!(!matches_title(&movie, "tv", 12));
        let wrong = json!({"tmdb_id":12,"id":34,"kind":"movie"});
        assert!(!matches_title(&wrong, "movie", 12));
    }
}
