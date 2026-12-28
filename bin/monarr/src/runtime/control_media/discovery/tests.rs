use super::*;
use serde_json::json;

#[test]
fn specific_lookups_are_not_interpreted_as_titles() {
    for (mode, path) in [
        ("collection", "collection/10"),
        ("person", "person/10"),
        ("person_credits", "person/10/combined_credits"),
        ("company", "company/10"),
        ("network", "network/10"),
        ("keyword", "keyword/10"),
    ] {
        let build = |id| plan(&json!({"tmdb_id":id}), mode, MediaKind::Movie, 2);
        let (endpoint, pairs, response) = build(10).unwrap();
        assert_eq!(endpoint, path);
        assert!(pairs.is_empty());
        assert_eq!(response, ResponseKind::Record(10));
        assert!(response.verify(&json!({"id":11})).is_err());
        assert!(response.verify(&json!({"results":[]})).is_err());
        assert!(build(0).is_err());
    }
    let (endpoint, pairs, response) = plan(
        &json!({"tmdb_id": 5,"season_number":0,"language":"PT-br"}),
        "season",
        MediaKind::Tv,
        1,
    )
    .unwrap();
    assert_eq!(endpoint, "tv/5/season/0");
    assert_eq!(pairs, [("language".into(), "pt-BR".into())]);
    let season = |id| json!({"season_number":0, "episodes":[{"show_id":id,"season_number":0}]});
    response.verify(&season(5)).unwrap();
    assert!(response.verify(&season(6)).is_err());
    assert!(plan(&json!({"tmdb_id":5}), "season", MediaKind::Tv, 1).is_err());
    assert!(plan(&json!({}), "unknown", MediaKind::Movie, 1).is_err());
}

#[test]
fn discover_passes_the_requested_tv_filters_and_translation_to_tmdb() {
    let (path, pairs, response) = plan(
        &json!({
            "network":"24", "keyword":"12", "status":"0|3", "excludeKeywords":"9,10",
            "original_language":"JA", "language":"en-GB", "genre":"35|18",
            "firstAirDateGte":"2024-02-29", "voteCountGte":"15", "voteAverageLte":"8.5",
            "watchProviders":"8|9", "watchRegion":"gb", "sortBy":"first_air_date.desc",
            "api_key":"should never be passed",
        }),
        "discover",
        MediaKind::Tv,
        3,
    )
    .unwrap();
    assert_eq!(path, "discover/tv");
    assert_eq!(response, ResponseKind::Titles(Some(MediaKind::Tv)));
    let expected = [
        ("page", "3"),
        ("include_adult", "false"),
        ("with_networks", "24"),
        ("with_status", "0|3"),
        ("with_keywords", "12"),
        ("without_keywords", "9,10"),
        ("with_original_language", "ja"),
        ("language", "en-GB"),
        ("with_genres", "35|18"),
        ("first_air_date.gte", "2024-02-29"),
        ("vote_count.gte", "15"),
        ("vote_average.lte", "8.5"),
        ("with_watch_providers", "8|9"),
        ("watch_region", "GB"),
        ("sort_by", "first_air_date.desc"),
    ];
    assert_eq!(pairs.len(), expected.len());
    for (key, value) in expected {
        assert!(pairs.contains(&(key.into(), value.into())), "{key}");
    }
}

#[test]
fn discover_movie_ranges_require_valid_values_before_any_provider_call() {
    let movie = |params: Value| plan(&params, "discover", MediaKind::Movie, 1);
    let (_, pairs, _) = movie(json!({
        "keywords":"2,3","withRuntimeGte":"45","primaryReleaseDateLte":"2026-12-01",
        "certificationMode":"range","certificationGte":"G","certificationLte":"PG-13",
        "certificationCountry":"us",
    }))
    .unwrap();
    for (key, value) in [
        ("with_keywords", "2,3"),
        ("with_runtime.gte", "45"),
        ("primary_release_date.lte", "2026-12-01"),
        ("certification_country", "US"),
        ("certification.gte", "G"),
        ("certification.lte", "PG-13"),
    ] {
        assert!(pairs.contains(&(key.into(), value.into())), "{key}");
    }
    for params in [
        json!({"network":"1"}),
        json!({"genre":"unknown"}),
        json!({"keyword":"0"}),
        json!({"keywords":"1|"}),
        json!({"sortBy":"name.desc"}),
        json!({"withRuntimeGte":"55","withRuntimeLte":"12"}),
        json!({"original_language":"en-US"}),
        json!({"primaryReleaseDateGte":"2025-02-29"}),
        json!({"firstAirDateGte":"2025-01-01"}),
        json!({"voteAverageGte":"NaN"}),
        json!({"watchProviders":"2"}),
        json!({"language":"en&fr"}),
        json!({"certification":"R","certificationGte":"PG","certificationCountry":"US"}),
    ] {
        assert!(movie(params.clone()).is_err(), "{params}");
    }
    assert!(plan(
        &json!({"certification":"TV-14","certificationCountry":"US"}),
        "discover",
        MediaKind::Tv,
        1
    )
    .is_err());
}

#[test]
fn studio_search_resolves_company_names_before_movie_discovery() {
    let plan = |params: &Value| plan(params, "company_search", MediaKind::Movie, 2);
    let (path, params, scope) = plan(&json!({"query":"  Warner Bros.  "})).unwrap();
    assert_eq!(path, "search/company");
    assert_eq!(scope, ResponseKind::Metadata);
    assert!(params.contains(&("query".into(), "Warner Bros.".into())));
    assert!(params.contains(&("page".into(), "2".into())));
    assert!(plan(&json!({})).is_err());
    assert!(plan(&json!({"query":"   "})).is_err());
}

#[test]
fn studio_search_uses_company_union_and_upstream_pages() {
    let (path, params, scope) = plan(
        &json!({"studio":"2|6125|3","year":2013}),
        "studio_search",
        MediaKind::Movie,
        2,
    )
    .unwrap();
    assert_eq!(path, "discover/movie");
    assert_eq!(scope, ResponseKind::Metadata);
    for (key, value) in [
        ("with_companies", "2|6125|3"),
        ("page", "2"),
        ("primary_release_year", "2013"),
        ("include_adult", "false"),
    ] {
        assert!(params.contains(&(key.into(), value.into())));
    }
}
