use monarr_scoring::parser::{
    normalize_search_title, parse_episode_title, parse_movie_title, parse_quality,
    parse_release_group,
};

#[tear_pbt::test(profile = "pr", seed = 101)]
fn prop_parsers_never_panic(raw: String, is_movie: bool) {
    let _ = parse_episode_title(&raw);
    let _ = parse_movie_title(&raw);
    let _ = parse_quality(&raw, is_movie);
    let _ = parse_release_group(&raw);
    let _ = normalize_search_title(&raw);
}

#[tear_pbt::test(profile = "pr", seed = 102)]
fn prop_normalize_search_title_idempotent(raw: String) {
    let once = normalize_search_title(&raw);
    let twice = normalize_search_title(&once);
    assert_eq!(once, twice, "normalize_search_title must be idempotent");
}
