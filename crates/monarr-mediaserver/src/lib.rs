use async_trait::async_trait;
use axum::body::Body;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::Utc;
use monarr_core::config::{HwAccelMode, MediaServerConfig};
use monarr_core::{Module, ModuleId, MonarrError, Result};
use monarr_db::{Database, WatchProgressRow};
use serde::{Deserialize, Serialize};
use std::io::SeekFrom;
use std::path::Path;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio_util::sync::CancellationToken;
use tracing::debug;

#[derive(Clone)]
pub struct MediaServerEngine {
    cfg: MediaServerConfig,
    db: Database,
    http: reqwest::Client,
}

#[derive(Debug, Clone, Serialize)]
pub struct MediaServerStatus {
    pub server_name: String,
    pub web_player_enabled: bool,
    pub jellyfin_compat_enabled: bool,
    pub dlna_enabled: bool,
    pub hw_accel: HwAccelMode,
    pub indexed_media_files: usize,
}

#[derive(Debug, Deserialize)]
pub struct ProgressUpdate {
    pub profile_name: Option<String>,
    pub position_secs: f64,
    pub duration_secs: f64,
    pub completed: Option<bool>,
}

#[derive(Debug, Deserialize)]
pub struct ItemsQuery {
    pub kind: Option<String>,
}

impl MediaServerEngine {
    pub fn new(cfg: MediaServerConfig, db: Database) -> Self {
        Self {
            cfg,
            db,
            http: reqwest::Client::new(),
        }
    }

    pub async fn status(&self) -> Result<MediaServerStatus> {
        let files = self.db.list_media_files(None).await?;
        Ok(MediaServerStatus {
            server_name: self.cfg.server_name.clone(),
            web_player_enabled: self.cfg.enable_web_player,
            jellyfin_compat_enabled: self.cfg.enable_jellyfin_compat,
            dlna_enabled: self.cfg.enable_dlna,
            hw_accel: self.cfg.hw_accel,
            indexed_media_files: files.len(),
        })
    }

    /// Build an `ffmpeg` HLS transcode command respecting configured HW acceleration.
    pub fn build_hls_transcode_args(&self, input: &Path, output_m3u8: &Path) -> Vec<String> {
        let mut args = vec!["-hide_banner".into(), "-y".into()];
        match self.cfg.hw_accel {
            HwAccelMode::Vaapi => {
                args.extend([
                    "-hwaccel".into(),
                    "vaapi".into(),
                    "-vaapi_device".into(),
                    "/dev/dri/renderD128".into(),
                ]);
            }
            HwAccelMode::Qsv => {
                args.extend(["-hwaccel".into(), "qsv".into()]);
            }
            HwAccelMode::Nvenc => {
                args.extend(["-hwaccel".into(), "cuda".into()]);
            }
            HwAccelMode::VideoToolbox => {
                args.extend(["-hwaccel".into(), "videotoolbox".into()]);
            }
            HwAccelMode::None => {}
        }
        args.extend([
            "-i".into(),
            input.to_string_lossy().to_string(),
            "-c:v".into(),
            match self.cfg.hw_accel {
                HwAccelMode::VideoToolbox => "h264_videotoolbox".into(),
                HwAccelMode::Nvenc => "h264_nvenc".into(),
                HwAccelMode::Qsv => "h264_qsv".into(),
                HwAccelMode::Vaapi => "h264_vaapi".into(),
                HwAccelMode::None => "libx264".into(),
            },
            "-c:a".into(),
            "aac".into(),
            "-f".into(),
            "hls".into(),
            "-hls_time".into(),
            "6".into(),
            "-hls_playlist_type".into(),
            "vod".into(),
            output_m3u8.to_string_lossy().to_string(),
        ]);
        args
    }

    /// Notify configured external Plex/Jellyfin servers to refresh their libraries during migration.
    pub async fn notify_external_refresh(&self) -> Vec<(String, std::result::Result<u16, String>)> {
        let mut results = Vec::new();
        for wh in &self.cfg.external_webhooks {
            let mut req = self.http.get(&wh.url);
            if let Some(tok) = &wh.token {
                if wh.kind.eq_ignore_ascii_case("plex") {
                    req = req.header("X-Plex-Token", tok.expose_secret());
                } else {
                    req = req.header("X-Emby-Token", tok.expose_secret());
                }
            }
            let outcome = match req.send().await {
                Ok(r) => Ok(r.status().as_u16()),
                Err(e) => Err(e.to_string()),
            };
            results.push((wh.name.clone(), outcome));
        }
        results
    }

    /// Mountable Axum router providing direct-play Range streaming, watch progress,
    /// and a Jellyfin-compatible API subset (`/System/Info/Public`, `/Items`, `/Videos/{id}/stream`).
    pub fn router(self) -> Router {
        Router::new()
            .route("/System/Info/Public", get(jellyfin_public_info))
            .route("/Items", get(jellyfin_list_items))
            .route("/Videos/{id}/stream", get(stream_media_handler))
            .route("/stream/{id}", get(stream_media_handler))
            .route("/progress/{id}", post(update_progress_handler))
            .with_state(self)
    }
}

async fn jellyfin_public_info(State(srv): State<MediaServerEngine>) -> impl IntoResponse {
    Json(serde_json::json!({
        "ServerName": srv.cfg.server_name,
        "Version": "10.9.0-monarr",
        "ProductName": "Monarr MediaServer",
        "Id": "monarr-mediaserver-01",
        "StartupWizardCompleted": true
    }))
}

async fn jellyfin_list_items(
    State(srv): State<MediaServerEngine>,
    Query(q): Query<ItemsQuery>,
) -> impl IntoResponse {
    let files = srv.db.list_media_files(None).await.unwrap_or_default();
    let catalog = srv.db.list_catalog_items(None).await.unwrap_or_default();
    let items: Vec<serde_json::Value> = files
        .into_iter()
        .filter_map(|f| {
            let parent = catalog.iter().find(|c| c.id == f.catalog_item_id);
            if let Some(ref k) = q.kind {
                if parent.map(|p| p.kind.as_str()) != Some(k.as_str()) {
                    return None;
                }
            }
            Some(serde_json::json!({
                "Id": f.id,
                "Name": parent.map(|p| p.title.clone()).unwrap_or_else(|| {
                    f.path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default()
                }),
                "Type": match parent.map(|p| p.kind) {
                    Some(monarr_core::MediaKind::Movie) | Some(monarr_core::MediaKind::Adult) => {
                        "Movie"
                    }
                    Some(monarr_core::MediaKind::Tv)
                    | Some(monarr_core::MediaKind::ChannelFeed) => "Episode",
                    Some(monarr_core::MediaKind::Music) => "Audio",
                    Some(monarr_core::MediaKind::Book)
                    | Some(monarr_core::MediaKind::Audiobook) => "Book",
                    Some(monarr_core::MediaKind::Comic) | Some(monarr_core::MediaKind::Manga) => {
                        "Book"
                    }
                    Some(monarr_core::MediaKind::LiveChannel) => "TvChannel",
                    _ => "Video",
                },
                "ProductionYear": parent.and_then(|p| p.year),
                "Size": f.size_bytes,
                "Quality": f.quality_label,
                "StreamUrl": format!("/media/stream/{}", f.id),
            }))
        })
        .collect();
    Json(serde_json::json!({
        "TotalRecordCount": items.len(),
        "Items": items
    }))
}

async fn update_progress_handler(
    State(srv): State<MediaServerEngine>,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<ProgressUpdate>,
) -> impl IntoResponse {
    let completed = body.completed.unwrap_or_else(|| {
        body.duration_secs > 0.0 && body.position_secs / body.duration_secs >= 0.9
    });
    let row = WatchProgressRow {
        media_file_id: id,
        profile_name: body.profile_name.unwrap_or_else(|| "default".into()),
        position_secs: body.position_secs,
        duration_secs: body.duration_secs,
        completed,
        updated_at: Utc::now(),
    };
    match srv.db.upsert_watch_progress(&row).await {
        Ok(()) => (StatusCode::OK, Json(serde_json::json!({ "ok": true }))).into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

async fn stream_media_handler(
    State(srv): State<MediaServerEngine>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    let Ok(Some(file_entry)) = srv.db.get_media_file(&id).await else {
        return (StatusCode::NOT_FOUND, "media file not found").into_response();
    };
    match serve_range_file(&file_entry.path, headers.get(header::RANGE)).await {
        Ok(resp) => resp,
        Err(MonarrError::NotFound(m)) => (StatusCode::NOT_FOUND, m).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

pub fn parse_byte_range(header_val: &str, total_len: u64) -> Option<(u64, u64)> {
    let spec = header_val.trim().strip_prefix("bytes=")?;
    let (start_s, end_s) = spec.split_once('-')?;
    if total_len == 0 {
        return None;
    }
    if start_s.is_empty() {
        let suffix: u64 = end_s.parse().ok()?;
        let start = total_len.saturating_sub(suffix);
        return Some((start, total_len - 1));
    }
    let start: u64 = start_s.parse().ok()?;
    if start >= total_len {
        return None;
    }
    let end = if end_s.is_empty() {
        // Cap single range chunk read to 8 MiB for bounded memory when streaming in HTTP handler.
        (start + 8 * 1024 * 1024 - 1).min(total_len - 1)
    } else {
        end_s.parse::<u64>().ok()?.min(total_len - 1)
    };
    if end < start {
        return None;
    }
    Some((start, end))
}

fn mime_for_path(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "mp4" | "m4v" => "video/mp4",
        "mkv" => "video/x-matroska",
        "webm" => "video/webm",
        "flac" => "audio/flac",
        "mp3" => "audio/mpeg",
        "vtt" => "text/vtt",
        "srt" => "application/x-subrip",
        "epub" => "application/epub+zip",
        _ => "application/octet-stream",
    }
}

fn stream_file_region(file: tokio::fs::File, limit: u64) -> Body {
    let stream = futures::stream::try_unfold((file, limit), |(mut f, rem)| async move {
        if rem == 0 {
            return Ok::<_, std::io::Error>(None);
        }
        let to_read = (rem as usize).min(64 * 1024);
        let mut buf = vec![0u8; to_read];
        let n = f.read(&mut buf).await?;
        if n == 0 {
            return Ok(None);
        }
        buf.truncate(n);
        Ok(Some((bytes::Bytes::from(buf), (f, rem - n as u64))))
    });
    Body::from_stream(stream)
}

async fn serve_range_file(
    path: &Path,
    range_hdr: Option<&axum::http::HeaderValue>,
) -> Result<Response> {
    if !path.exists() {
        return Err(MonarrError::NotFound(format!(
            "file '{}' missing on disk",
            path.display()
        )));
    }
    let mut f = tokio::fs::File::open(path).await?;
    let total_len = f.metadata().await?.len();
    let mime = mime_for_path(path);

    if let Some(hdr) = range_hdr.and_then(|v| v.to_str().ok()) {
        let Some((start, end)) = parse_byte_range(hdr, total_len) else {
            return Ok(Response::builder()
                .status(StatusCode::RANGE_NOT_SATISFIABLE)
                .header(header::CONTENT_RANGE, format!("bytes */{total_len}"))
                .body(Body::empty())
                .unwrap());
        };
        let chunk_len = end - start + 1;
        f.seek(SeekFrom::Start(start)).await?;

        return Ok(Response::builder()
            .status(StatusCode::PARTIAL_CONTENT)
            .header(header::CONTENT_TYPE, mime)
            .header(header::ACCEPT_RANGES, "bytes")
            .header(header::CONTENT_LENGTH, chunk_len.to_string())
            .header(
                header::CONTENT_RANGE,
                format!("bytes {start}-{end}/{total_len}"),
            )
            .body(stream_file_region(f, chunk_len))
            .unwrap());
    }

    Ok(Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, mime)
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CONTENT_LENGTH, total_len.to_string())
        .body(stream_file_region(f, total_len))
        .unwrap())
}

#[async_trait]
impl Module for MediaServerEngine {
    fn id(&self) -> ModuleId {
        ModuleId::MediaServer
    }

    fn display_name(&self) -> &'static str {
        "Built-In Media Server"
    }

    fn description(&self) -> &'static str {
        "Zero-rescan HTTP Range direct-play streamer, Jellyfin-compat API, Web Player, optional ffmpeg HW transcode, and Plex refresh hooks"
    }

    async fn run(&self, cancel: CancellationToken) -> Result<()> {
        debug!(server = %self.cfg.server_name, "media server module active");
        cancel.cancelled().await;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::Request;
    use monarr_core::{CatalogItem, MediaKind};
    use monarr_db::MediaFileEntry;
    use std::path::PathBuf;
    use tempfile::tempdir;
    use tower::ServiceExt;

    #[tokio::test]
    async fn streams_206_partial_content_range_and_exposes_jellyfin_public_info() {
        let dir = tempdir().unwrap();
        let video = dir.path().join("demo.mp4");
        std::fs::write(&video, b"0123456789abcdefghij").unwrap();

        let db = Database::open_in_memory().unwrap();
        db.upsert_catalog_item(&CatalogItem {
            id: "cat1".into(),
            kind: MediaKind::Movie,
            title: "Demo Film".into(),
            year: Some(2025),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: dir.path().to_path_buf(),
            status: "available".into(),
            metadata_json: serde_json::json!({}),
            created_at: Utc::now(),
            updated_at: Utc::now(),
        })
        .await
        .unwrap();
        db.insert_media_file(&MediaFileEntry {
            id: "mf1".into(),
            catalog_item_id: "cat1".into(),
            path: video,
            size_bytes: 20,
            dev: 1,
            ino: 1,
            quality_label: "1080p".into(),
            score: 1000,
            source_info_hash: None,
            imported_at: Utc::now(),
        })
        .await
        .unwrap();

        let srv = MediaServerEngine::new(MediaServerConfig::default(), db);
        let app = srv.router();

        // Check Jellyfin-compatible Public Info endpoint.
        let res_info = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/System/Info/Public")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res_info.status(), StatusCode::OK);

        // Check HTTP 206 Range direct-play streaming.
        let res_stream = app
            .oneshot(
                Request::builder()
                    .uri("/Videos/mf1/stream")
                    .header(header::RANGE, "bytes=5-9")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res_stream.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            res_stream.headers().get(header::CONTENT_RANGE).unwrap(),
            "bytes 5-9/20"
        );
        let bytes = axum::body::to_bytes(res_stream.into_body(), 1024)
            .await
            .unwrap();
        assert_eq!(&bytes[..], b"56789");

        // Verify HW accel ffmpeg builder.
        let args = MediaServerEngine::new(
            MediaServerConfig {
                hw_accel: HwAccelMode::VideoToolbox,
                ..Default::default()
            },
            Database::open_in_memory().unwrap(),
        )
        .build_hls_transcode_args(&PathBuf::from("in.mkv"), &PathBuf::from("out.m3u8"));
        assert!(args.contains(&"h264_videotoolbox".to_string()));
    }

    #[tokio::test]
    async fn streams_full_and_ranged_large_file_in_bounded_chunks() {
        let dir = tempdir().unwrap();
        let video = dir.path().join("chunked.mkv");
        let payload: Vec<u8> = (0..(200 * 1024)).map(|i| (i % 251) as u8).collect();
        std::fs::write(&video, &payload).unwrap();

        let db = Database::open_in_memory().unwrap();
        db.upsert_catalog_item(&CatalogItem {
            id: "cat_chunk".into(),
            kind: MediaKind::Movie,
            title: "Chunked Film".into(),
            year: Some(2026),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: dir.path().to_path_buf(),
            status: "available".into(),
            metadata_json: serde_json::json!({}),
            created_at: Utc::now(),
            updated_at: Utc::now(),
        })
        .await
        .unwrap();
        db.insert_media_file(&MediaFileEntry {
            id: "mf_chunk".into(),
            catalog_item_id: "cat_chunk".into(),
            path: video,
            size_bytes: payload.len() as u64,
            dev: 1,
            ino: 2,
            quality_label: "1080p".into(),
            score: 1000,
            source_info_hash: None,
            imported_at: Utc::now(),
        })
        .await
        .unwrap();

        let srv = MediaServerEngine::new(MediaServerConfig::default(), db);
        let app = srv.router();

        // Full-file 200 OK stream without Range header
        let full_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/stream/mf_chunk")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(full_res.status(), StatusCode::OK);
        assert_eq!(
            full_res.headers().get(header::CONTENT_LENGTH).unwrap(),
            &payload.len().to_string()
        );
        let full_bytes = axum::body::to_bytes(full_res.into_body(), 1024 * 1024)
            .await
            .unwrap();
        assert_eq!(full_bytes.as_ref(), payload.as_slice());

        // Cross-chunk 206 Range request (> 64 KiB)
        let range_res = app
            .oneshot(
                Request::builder()
                    .uri("/Videos/mf_chunk/stream")
                    .header(header::RANGE, "bytes=10000-150000")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(range_res.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            range_res.headers().get(header::CONTENT_RANGE).unwrap(),
            &format!("bytes 10000-150000/{}", payload.len())
        );
        let range_bytes = axum::body::to_bytes(range_res.into_body(), 1024 * 1024)
            .await
            .unwrap();
        assert_eq!(range_bytes.as_ref(), &payload[10000..=150000]);
    }
}
