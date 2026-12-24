use super::{
    json_err, monarr_err_response, parse_bool_exact, parse_positive_i32_exact, reject_detail_query,
    reject_duplicate_param, take_snapshot_array, WebAppState,
};
use axum::extract::{OriginalUri, Path as AxumPath, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use std::cmp::Ordering;
use std::collections::HashMap;

const DEFAULT_PAGE: usize = 1;
const DEFAULT_PAGE_SIZE: usize = 10;
const MAX_PAGE_SIZE: usize = 500;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SortKey {
    ReleaseDate,
    Title,
    ArtistName,
}

impl SortKey {
    fn parse(raw: &str) -> Result<Self, Response> {
        // Lidarr's own page and most tools send the names with their table.
        match raw {
            "releaseDate" | "albums.releaseDate" => Ok(Self::ReleaseDate),
            "title" | "albums.title" => Ok(Self::Title),
            "artistName" | "artistMetadata.sortName" | "artistMetadata.name" => {
                Ok(Self::ArtistName)
            }
            _ => Err(json_err(
                StatusCode::BAD_REQUEST,
                "unsupported sortKey: expected releaseDate, title, or artistName",
            )),
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::ReleaseDate => "releaseDate",
            Self::Title => "title",
            Self::ArtistName => "artistName",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SortDirection {
    Ascending,
    Descending,
}

impl SortDirection {
    fn parse(raw: &str) -> Result<Self, Response> {
        if raw.eq_ignore_ascii_case("ascending") {
            Ok(Self::Ascending)
        } else if raw.eq_ignore_ascii_case("descending") {
            Ok(Self::Descending)
        } else {
            Err(json_err(
                StatusCode::BAD_REQUEST,
                "unsupported sortDirection: expected ascending or descending",
            ))
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Ascending => "ascending",
            Self::Descending => "descending",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct MissingQuery {
    page: usize,
    page_size: usize,
    sort_key: SortKey,
    sort_direction: SortDirection,
    include_artist: bool,
}

fn parse_missing_query(raw_query: &str) -> Result<MissingQuery, Response> {
    let mut page: Option<usize> = None;
    let mut page_size: Option<usize> = None;
    let mut sort_key: Option<SortKey> = None;
    let mut sort_direction: Option<SortDirection> = None;
    let mut include_artist: Option<bool> = None;
    let mut monitored: Option<bool> = None;

    for (k, v) in url::form_urlencoded::parse(raw_query.as_bytes()) {
        match k.as_ref() {
            "page" => {
                reject_duplicate_param(&page, "page")?;
                let parsed = parse_positive_i32_exact(&v, "page")?;
                page = Some(parsed as usize);
            }
            "pageSize" => {
                reject_duplicate_param(&page_size, "pageSize")?;
                let parsed = parse_positive_i32_exact(&v, "pageSize")?;
                page_size = Some((parsed as usize).clamp(1, MAX_PAGE_SIZE));
            }
            "sortKey" => {
                reject_duplicate_param(&sort_key, "sortKey")?;
                sort_key = Some(SortKey::parse(&v)?);
            }
            "sortDirection" => {
                reject_duplicate_param(&sort_direction, "sortDirection")?;
                sort_direction = Some(SortDirection::parse(&v)?);
            }
            "includeArtist" => {
                reject_duplicate_param(&include_artist, "includeArtist")?;
                include_artist = Some(parse_bool_exact(&v, "includeArtist")?);
            }
            "monitored" => {
                reject_duplicate_param(&monitored, "monitored")?;
                let parsed = parse_bool_exact(&v, "monitored")?;
                if !parsed {
                    return Err(json_err(
                        StatusCode::BAD_REQUEST,
                        "unsupported filter: monitored=false is not supported because snapshot statistics only track monitored obligations",
                    ));
                }
                monitored = Some(true);
            }
            _ => {
                return Err(json_err(
                    StatusCode::BAD_REQUEST,
                    "unsupported query parameter",
                ));
            }
        }
    }

    Ok(MissingQuery {
        page: page.unwrap_or(DEFAULT_PAGE),
        page_size: page_size.unwrap_or(DEFAULT_PAGE_SIZE),
        sort_key: sort_key.unwrap_or(SortKey::ReleaseDate),
        sort_direction: sort_direction.unwrap_or(SortDirection::Descending),
        include_artist: include_artist.unwrap_or(false),
    })
}

fn index_artists_by_id(artists: Vec<Value>) -> HashMap<u64, Value> {
    let mut map = HashMap::with_capacity(artists.len());
    for artist in artists {
        if let Some(id) = artist.get("id").and_then(Value::as_u64) {
            map.insert(id, artist);
        }
    }
    map
}

fn parse_released_at(album: &Value, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    let raw = album
        .get("releaseDate")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let parsed = DateTime::parse_from_rfc3339(raw).ok()?.with_timezone(&Utc);
    (parsed <= now).then_some(parsed)
}

fn has_missing_monitored_tracks(album: &Value) -> bool {
    let Some(stats) = album.get("statistics").and_then(Value::as_object) else {
        return false;
    };
    let Some(track_count) = stats.get("trackCount").and_then(Value::as_u64) else {
        return false;
    };
    let Some(track_file_count) = stats.get("trackFileCount").and_then(Value::as_u64) else {
        return false;
    };
    track_count > 0 && track_file_count < track_count
}

fn is_missing_album(
    album: &Value,
    artists_by_id: &HashMap<u64, Value>,
    now: DateTime<Utc>,
) -> Option<DateTime<Utc>> {
    if album.get("monitored").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    let artist = album
        .get("artistId")
        .and_then(Value::as_u64)
        .and_then(|aid| artists_by_id.get(&aid))?;
    if artist.get("monitored").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    if !has_missing_monitored_tracks(album) {
        return None;
    }
    parse_released_at(album, now)
}

fn compare_str_ci(a: &str, b: &str) -> Ordering {
    a.to_ascii_lowercase().cmp(&b.to_ascii_lowercase())
}

fn build_missing_page(
    albums: Vec<Value>,
    artists_by_id: &HashMap<u64, Value>,
    query: &MissingQuery,
    now: DateTime<Utc>,
) -> Value {
    let mut eligible: Vec<(Value, DateTime<Utc>)> = albums
        .into_iter()
        .filter_map(|album| is_missing_album(&album, artists_by_id, now).map(|dt| (album, dt)))
        .collect();

    eligible.sort_by(|(a, a_date), (b, b_date)| {
        let primary = match query.sort_key {
            SortKey::ReleaseDate => a_date.cmp(b_date),
            SortKey::Title => {
                let a_title = a.get("title").and_then(Value::as_str).unwrap_or_default();
                let b_title = b.get("title").and_then(Value::as_str).unwrap_or_default();
                compare_str_ci(a_title, b_title)
            }
            SortKey::ArtistName => {
                let a_name = a
                    .get("artistId")
                    .and_then(Value::as_u64)
                    .and_then(|id| artists_by_id.get(&id))
                    .and_then(|ar| ar.get("artistName"))
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let b_name = b
                    .get("artistId")
                    .and_then(Value::as_u64)
                    .and_then(|id| artists_by_id.get(&id))
                    .and_then(|ar| ar.get("artistName"))
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                compare_str_ci(a_name, b_name)
            }
        };
        let ordered = match query.sort_direction {
            SortDirection::Ascending => primary,
            SortDirection::Descending => primary.reverse(),
        };
        let a_id = a.get("id").and_then(Value::as_u64).unwrap_or(0);
        let b_id = b.get("id").and_then(Value::as_u64).unwrap_or(0);
        ordered.then_with(|| a_id.cmp(&b_id))
    });

    let total_records = eligible.len();
    let offset = query.page.saturating_sub(1).saturating_mul(query.page_size);
    let records: Vec<Value> = eligible
        .into_iter()
        .skip(offset)
        .take(query.page_size)
        .map(|(mut album, _)| {
            if query.include_artist {
                if let Some(artist) = album
                    .get("artistId")
                    .and_then(Value::as_u64)
                    .and_then(|id| artists_by_id.get(&id))
                {
                    if let Some(obj) = album.as_object_mut() {
                        obj.insert("artist".to_string(), artist.clone());
                    }
                }
            }
            album
        })
        .collect();

    json!({
        "page": query.page,
        "pageSize": query.page_size,
        "sortKey": query.sort_key.as_str(),
        "sortDirection": query.sort_direction.as_str(),
        "totalRecords": total_records,
        "records": records,
    })
}

fn find_missing_album_detail(
    albums: Vec<Value>,
    artists_by_id: &HashMap<u64, Value>,
    id: u64,
    now: DateTime<Utc>,
) -> Option<Value> {
    albums.into_iter().find(|album| {
        album.get("id").and_then(Value::as_u64) == Some(id)
            && is_missing_album(album, artists_by_id, now).is_some()
    })
}

pub(super) async fn list(State(st): State<WebAppState>, uri: OriginalUri) -> Response {
    let query = match parse_missing_query(uri.0.query().unwrap_or_default()) {
        Ok(q) => q,
        Err(resp) => return resp,
    };

    let mut snapshot = match st.control.music_catalog_snapshot(None).await {
        Ok(v) => v,
        Err(e) => return monarr_err_response(&e),
    };
    let artists = match take_snapshot_array(&mut snapshot, "artists") {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let albums = match take_snapshot_array(&mut snapshot, "albums") {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    let artists_by_id = index_artists_by_id(artists);
    let page = build_missing_page(albums, &artists_by_id, &query, Utc::now());
    Json(page).into_response()
}

pub(super) async fn detail(
    State(st): State<WebAppState>,
    AxumPath(raw_id): AxumPath<String>,
    uri: OriginalUri,
) -> Response {
    if let Err(resp) = reject_detail_query(&uri) {
        return resp;
    }
    let id = match parse_positive_i32_exact(&raw_id, "id") {
        Ok(id) => id,
        Err(resp) => return resp,
    };

    let mut snapshot = match st.control.music_catalog_snapshot(None).await {
        Ok(v) => v,
        Err(e) => return monarr_err_response(&e),
    };
    let artists = match take_snapshot_array(&mut snapshot, "artists") {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let albums = match take_snapshot_array(&mut snapshot, "albums") {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    let artists_by_id = index_artists_by_id(artists);
    match find_missing_album_detail(albums, &artists_by_id, id, Utc::now()) {
        Some(album) => Json(album).into_response(),
        None => json_err(
            StatusCode::NOT_FOUND,
            format!("missing album {id} not found"),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixed_now() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-06-01T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    fn sample_artists() -> HashMap<u64, Value> {
        index_artists_by_id(vec![
            json!({
                "id": 10,
                "artistName": "Boards of Canada",
                "monitored": true,
            }),
            json!({
                "id": 20,
                "artistName": "Aphex Twin",
                "monitored": true,
            }),
            json!({
                "id": 30,
                "artistName": "Unmonitored Artist",
                "monitored": false,
            }),
        ])
    }

    fn album_fixture(
        id: u64,
        artist_id: u64,
        title: &str,
        monitored: bool,
        release_date: Option<&str>,
        track_count: u64,
        track_file_count: u64,
    ) -> Value {
        let mut obj = json!({
            "id": id,
            "artistId": artist_id,
            "title": title,
            "monitored": monitored,
            "statistics": {
                "trackCount": track_count,
                "trackFileCount": track_file_count,
                "totalTrackCount": track_count,
            }
        });
        if let Some(rd) = release_date {
            obj.as_object_mut()
                .unwrap()
                .insert("releaseDate".to_string(), json!(rd));
        }
        obj
    }

    #[test]
    fn parse_missing_query_defaults_and_valid_values() {
        let defaults = parse_missing_query("").unwrap();
        assert_eq!(
            defaults,
            MissingQuery {
                page: 1,
                page_size: 10,
                sort_key: SortKey::ReleaseDate,
                sort_direction: SortDirection::Descending,
                include_artist: false,
            }
        );

        for (sent, key) in [
            ("albums.releaseDate", SortKey::ReleaseDate),
            ("albums.title", SortKey::Title),
            ("artistMetadata.sortName", SortKey::ArtistName),
        ] {
            let query = parse_missing_query(&format!("sortKey={sent}")).unwrap();
            assert_eq!(query.sort_key, key);
        }

        let custom = parse_missing_query(
            "page=2&pageSize=1000&sortKey=artistName&sortDirection=ascending&includeArtist=true&monitored=true",
        )
        .unwrap();
        assert_eq!(
            custom,
            MissingQuery {
                page: 2,
                page_size: MAX_PAGE_SIZE,
                sort_key: SortKey::ArtistName,
                sort_direction: SortDirection::Ascending,
                include_artist: true,
            }
        );
    }

    #[test]
    fn parse_missing_query_rejects_invalid_duplicates_and_unsupported() {
        for bad in [
            "unknown=1",
            "page=0",
            "page=-1",
            "page=abc",
            "page=2147483648",
            "page=1&page=2",
            "pageSize=0",
            "pageSize=10&pageSize=20",
            "sortKey=id",
            "sortKey=title&sortKey=releaseDate",
            "sortDirection=asc",
            "sortDirection=ascending&sortDirection=descending",
            "includeArtist=yes",
            "includeArtist=true&includeArtist=false",
            "monitored=false",
            "monitored=maybe",
            "monitored=true&monitored=true",
        ] {
            let err = parse_missing_query(bad).unwrap_err();
            assert_eq!(
                err.status(),
                StatusCode::BAD_REQUEST,
                "expected 400 for query '{bad}'"
            );
        }
    }

    #[test]
    fn missing_filtering_excludes_unmonitored_future_unknown_and_complete() {
        let now = fixed_now();
        let artists = sample_artists();
        let albums = vec![
            // Eligible
            album_fixture(
                101,
                10,
                "Geogaddi",
                true,
                Some("2002-02-18T00:00:00Z"),
                23,
                10,
            ),
            // Unmonitored album
            album_fixture(
                102,
                10,
                "Unmonitored Album",
                false,
                Some("2002-02-18T00:00:00Z"),
                10,
                0,
            ),
            // Unmonitored artist
            album_fixture(
                103,
                30,
                "Artist Off",
                true,
                Some("2002-02-18T00:00:00Z"),
                10,
                0,
            ),
            // Future release
            album_fixture(
                104,
                10,
                "Future LP",
                true,
                Some("2026-06-02T00:00:00Z"),
                10,
                0,
            ),
            // Unknown release date
            album_fixture(105, 10, "Unknown Date", true, None, 10, 0),
            // Unverified release date
            album_fixture(106, 10, "Bad Date", true, Some("not-a-date"), 10, 0),
            // Complete album
            album_fixture(
                107,
                20,
                "SAW 85-92",
                true,
                Some("1992-11-09T00:00:00Z"),
                13,
                13,
            ),
            // Zero monitored tracks (e.g. only unmonitored tracks)
            album_fixture(
                108,
                20,
                "Only Unmonitored Tracks",
                true,
                Some("1992-11-09T00:00:00Z"),
                0,
                0,
            ),
            // Dangling artistId (no matching artist in snapshot)
            album_fixture(
                109,
                999,
                "Dangling Artist",
                true,
                Some("2002-02-18T00:00:00Z"),
                10,
                0,
            ),
        ];

        let q = parse_missing_query("").unwrap();
        let page = build_missing_page(albums.clone(), &artists, &q, now);
        assert_eq!(page["totalRecords"], 1);
        let records = page["records"].as_array().unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0]["id"], 101);
        assert_eq!(records[0]["artistId"], 10);
        assert!(records[0].get("artist").is_none());

        assert!(find_missing_album_detail(albums.clone(), &artists, 101, now).is_some());
        for excluded_id in [102, 103, 104, 105, 106, 107, 108, 109, 999] {
            assert!(
                find_missing_album_detail(albums.clone(), &artists, excluded_id, now).is_none(),
                "album {excluded_id} should not be in missing detail"
            );
        }
    }

    #[test]
    fn missing_sorting_ties_pagination_and_include_artist() {
        let now = fixed_now();
        let artists = sample_artists();
        let albums = vec![
            album_fixture(3, 10, "Alpha", true, Some("2000-01-01T00:00:00Z"), 5, 1),
            album_fixture(1, 20, "alpha", true, Some("2000-01-01T00:00:00Z"), 5, 2),
            album_fixture(2, 10, "Beta", true, Some("2005-01-01T00:00:00Z"), 5, 0),
        ];

        // Sort by title ascending: "Alpha"/"alpha" tie-broken deterministically by id (1 before 3), then "Beta" (2)
        let q_title = parse_missing_query(
            "sortKey=title&sortDirection=ascending&page=1&pageSize=2&includeArtist=true",
        )
        .unwrap();
        let page1 = build_missing_page(albums.clone(), &artists, &q_title, now);
        assert_eq!(page1["totalRecords"], 3);
        assert_eq!(page1["page"], 1);
        assert_eq!(page1["pageSize"], 2);
        let recs1 = page1["records"].as_array().unwrap();
        assert_eq!(recs1.len(), 2);
        assert_eq!(recs1[0]["id"], 1);
        assert_eq!(recs1[0]["artist"]["artistName"], "Aphex Twin");
        assert_eq!(recs1[1]["id"], 3);
        assert_eq!(recs1[1]["artist"]["artistName"], "Boards of Canada");

        // Page 2
        let q_title_p2 =
            parse_missing_query("sortKey=title&sortDirection=ascending&page=2&pageSize=2").unwrap();
        let page2 = build_missing_page(albums.clone(), &artists, &q_title_p2, now);
        assert_eq!(page2["totalRecords"], 3);
        let recs2 = page2["records"].as_array().unwrap();
        assert_eq!(recs2.len(), 1);
        assert_eq!(recs2[0]["id"], 2);

        // Sort by artistName ascending: Aphex Twin (1), then Boards of Canada (2, 3)
        let q_artist = parse_missing_query("sortKey=artistName&sortDirection=ascending").unwrap();
        let artist_page = build_missing_page(albums, &artists, &q_artist, now);
        let ids: Vec<u64> = artist_page["records"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["id"].as_u64().unwrap())
            .collect();
        assert_eq!(ids, vec![1, 2, 3]);
    }

    #[test]
    fn missing_sorting_case_insensitive_artist_name_ties_and_descending_id_tiebreak() {
        let now = fixed_now();
        let artists = index_artists_by_id(vec![
            json!({
                "id": 10,
                "artistName": "Artist",
                "monitored": true,
            }),
            json!({
                "id": 20,
                "artistName": "artist",
                "monitored": true,
            }),
            json!({
                "id": 30,
                "artistName": "Zed",
                "monitored": true,
            }),
        ]);
        let albums = vec![
            album_fixture(3, 10, "Title", true, Some("2000-01-01T00:00:00Z"), 5, 1),
            album_fixture(1, 20, "title", true, Some("2000-01-01T00:00:00Z"), 5, 2),
            album_fixture(2, 30, "Other", true, Some("2005-01-01T00:00:00Z"), 5, 0),
        ];

        let q_artist_asc =
            parse_missing_query("sortKey=artistName&sortDirection=ascending").unwrap();
        let asc_page = build_missing_page(albums.clone(), &artists, &q_artist_asc, now);
        let asc_ids: Vec<u64> = asc_page["records"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["id"].as_u64().unwrap())
            .collect();
        assert_eq!(asc_ids, vec![1, 3, 2]);

        let q_title_desc = parse_missing_query("sortKey=title&sortDirection=descending").unwrap();
        let desc_page = build_missing_page(albums, &artists, &q_title_desc, now);
        let desc_ids: Vec<u64> = desc_page["records"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["id"].as_u64().unwrap())
            .collect();
        assert_eq!(desc_ids, vec![1, 3, 2]);
    }

    #[tokio::test]
    async fn parse_missing_query_errors_do_not_echo_caller_values() {
        for (query, secret) in [
            ("secretParam=1", "secretParam"),
            ("sortKey=secretSortKey", "secretSortKey"),
            ("sortDirection=secretSortDir", "secretSortDir"),
        ] {
            let err = parse_missing_query(query).unwrap_err();
            assert_eq!(err.status(), StatusCode::BAD_REQUEST);
            let bytes = axum::body::to_bytes(err.into_body(), 64 * 1024)
                .await
                .unwrap();
            let body = String::from_utf8_lossy(&bytes);
            assert!(
                !body.contains(secret),
                "error response for '{query}' should not echo '{secret}': {body}"
            );
        }
    }
}
