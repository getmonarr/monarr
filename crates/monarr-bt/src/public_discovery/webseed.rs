use crate::net_guard;
use crate::swarm::{SwarmCoordinator, TorrentRuntimeEntry};
use monarr_core::{MonarrError, Result, TransferState};
use percent_encoding::{utf8_percent_encode, AsciiSet, CONTROLS};
use reqwest::header::RANGE;
use std::collections::HashSet;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

const PATH_ENCODE_SET: &AsciiSet = &CONTROLS
    .add(b' ')
    .add(b'"')
    .add(b'#')
    .add(b'%')
    .add(b'<')
    .add(b'>')
    .add(b'?')
    .add(b'`')
    .add(b'{')
    .add(b'}');

/// Construct an SSRF-validated BEP-19 HTTP(S) WebSeed URL for a torrent file.
pub fn build_webseed_file_url(
    base_url: &str,
    torrent_name: &str,
    rel_path: &Path,
    is_single_file: bool,
    ssrf_mitigation: bool,
) -> Result<String> {
    let trimmed = base_url.trim();
    net_guard::validate_tracker_url(trimmed, ssrf_mitigation)?;
    let out = if !trimmed.ends_with('/') {
        if !is_single_file {
            return Err(MonarrError::Policy(
                "BEP-19 multi-file WebSeed url-list entry must end with '/'".into(),
            ));
        }
        trimmed.to_string()
    } else if is_single_file {
        format!(
            "{trimmed}{}",
            utf8_percent_encode(torrent_name, PATH_ENCODE_SET)
        )
    } else {
        let mut s = format!(
            "{trimmed}{}",
            utf8_percent_encode(torrent_name, PATH_ENCODE_SET)
        );
        for comp in rel_path.components() {
            let seg = comp.as_os_str().to_str().ok_or_else(|| {
                MonarrError::Parse("non-utf8 path segment in BEP-19 webseed path".into())
            })?;
            s.push('/');
            s.push_str(&utf8_percent_encode(seg, PATH_ENCODE_SET).to_string());
        }
        s
    };
    let parsed = net_guard::validate_tracker_url(&out, ssrf_mitigation)?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(MonarrError::Policy(
            "BEP-19 WebSeed only permits http:// or https://".into(),
        ));
    }
    Ok(parsed.into())
}

async fn read_webseed_body_capped(
    mut resp: reqwest::Response,
    max_bytes: usize,
    dl_meter: Option<&crate::rate::RateMeter>,
) -> Result<Vec<u8>> {
    if let Some(cl) = resp.content_length() {
        if cl > max_bytes as u64 {
            return Err(MonarrError::Transfer {
                backend: "native_bt".into(),
                message: format!("webseed response exceeds {max_bytes} bytes cap"),
            });
        }
    }
    let initial_cap = resp
        .content_length()
        .and_then(|l| usize::try_from(l).ok())
        .map(|l| l.min(max_bytes))
        .unwrap_or(0);
    let mut raw = Vec::with_capacity(initial_cap);
    while let Some(chunk) = resp.chunk().await.map_err(|e| {
        MonarrError::Network(format!(
            "webseed body error: {}",
            crate::tracker::redact_error_urls(&e.without_url().to_string())
        ))
    })? {
        if raw.len().saturating_add(chunk.len()) > max_bytes {
            return Err(MonarrError::Transfer {
                backend: "native_bt".into(),
                message: format!("webseed response exceeds {max_bytes} bytes cap"),
            });
        }
        raw.extend_from_slice(&chunk);
        if let Some(meter) = dl_meter {
            meter.record(chunk.len() as u64);
        }
    }
    Ok(raw)
}

enum WebSeedFetchErr {
    PermanentHttp(reqwest::StatusCode),
    Retryable(MonarrError),
}

impl WebSeedFetchErr {
    #[cfg(test)]
    fn into_monarr(self) -> MonarrError {
        match self {
            Self::PermanentHttp(status) => MonarrError::Transfer {
                backend: "native_bt".into(),
                message: format!("webseed HTTP {status}"),
            },
            Self::Retryable(err) => err,
        }
    }
}

#[cfg(test)]
async fn fetch_range_bytes(
    coord: &SwarmCoordinator,
    url: &str,
    start: u64,
    len: usize,
    piece_len: usize,
) -> Result<Vec<u8>> {
    fetch_range_bytes_classified(coord, url, start, len, piece_len, None)
        .await
        .map_err(WebSeedFetchErr::into_monarr)
}

async fn fetch_range_bytes_classified(
    coord: &SwarmCoordinator,
    url: &str,
    start: u64,
    len: usize,
    piece_len: usize,
    dl_meter: Option<&crate::rate::RateMeter>,
) -> std::result::Result<Vec<u8>, WebSeedFetchErr> {
    if len == 0 {
        return Ok(Vec::new());
    }
    if net_guard::non_empty_opt(coord.cfg.proxy_url.as_deref())
        .is_some_and(net_guard::is_socks5_proxy)
    {
        return Err(WebSeedFetchErr::Retryable(MonarrError::Policy(
            "BEP-19 WebSeed disabled under SOCKS5 proxy kill-switch".into(),
        )));
    }
    let end = start + (len as u64) - 1;
    let resp = coord
        .http
        .get(url)
        .header(RANGE, format!("bytes={start}-{end}"))
        .timeout(Duration::from_secs(20))
        .send()
        .await
        .map_err(|e| {
            WebSeedFetchErr::Retryable(MonarrError::Network(format!(
                "webseed GET failed: {}",
                crate::tracker::redact_error_urls(&e.without_url().to_string())
            )))
        })?;

    let status = resp.status();
    if status == reqwest::StatusCode::NOT_FOUND || status == reqwest::StatusCode::GONE {
        return Err(WebSeedFetchErr::PermanentHttp(status));
    }
    if status != reqwest::StatusCode::PARTIAL_CONTENT && !status.is_success() {
        return Err(WebSeedFetchErr::Retryable(MonarrError::Transfer {
            backend: "native_bt".into(),
            message: format!("webseed HTTP {status}"),
        }));
    }
    let max_response_bytes = if status == reqwest::StatusCode::PARTIAL_CONTENT {
        len
    } else {
        len.max(piece_len)
    };
    if status == reqwest::StatusCode::OK
        && start.saturating_add(len as u64) > max_response_bytes as u64
    {
        return Err(WebSeedFetchErr::Retryable(MonarrError::Transfer {
            backend: "native_bt".into(),
            message: format!(
                "webseed 200 OK range {start}..{} exceeds cap {max_response_bytes}",
                start.saturating_add(len as u64)
            ),
        }));
    }
    let bytes = read_webseed_body_capped(resp, max_response_bytes, dl_meter)
        .await
        .map_err(WebSeedFetchErr::Retryable)?;
    if status == reqwest::StatusCode::PARTIAL_CONTENT && bytes.len() == len {
        return Ok(bytes);
    }
    // Some servers return 200 OK with the full file if small; extract exact slice when safe.
    if status == reqwest::StatusCode::OK && bytes.len() as u64 >= start.saturating_add(len as u64) {
        let s = start as usize;
        return Ok(bytes[s..s + len].to_vec());
    }
    Err(WebSeedFetchErr::Retryable(MonarrError::Transfer {
        backend: "native_bt".into(),
        message: format!(
            "webseed unexpected response status {status} / len {} (wanted {len})",
            bytes.len()
        ),
    }))
}

/// Public-only BEP-19 HTTP WebSeed downloader worker.
/// Hard-refuses to run for BEP-27 private torrents, strict domains, or global strict-private mode.
pub async fn run_webseed_worker(
    coord: SwarmCoordinator,
    entry: Arc<TorrentRuntimeEntry>,
    cancel: CancellationToken,
) {
    let init_policy = entry.policy();
    let init_meta = entry.metainfo_arc();
    if !init_policy.webseed_enabled
        || init_policy.is_private
        || init_meta.is_private
        || coord.is_strict_private_mode()
        || init_meta.url_list.is_empty()
        || net_guard::non_empty_opt(coord.cfg.proxy_url.as_deref())
            .is_some_and(net_guard::is_socks5_proxy)
    {
        return;
    }

    let mut urls: Vec<String> = Vec::new();
    for raw in &init_meta.url_list {
        let trimmed = raw.trim();
        if net_guard::validate_tracker_url(trimmed, coord.cfg.ssrf_mitigation).is_ok() {
            urls.push(trimmed.to_string());
        } else {
            coord.telemetry.ssrf_blocks.fetch_add(1, Ordering::Relaxed);
        }
    }
    if urls.is_empty() {
        return;
    }

    let mut url_idx = 0usize;
    let mut backoff_ms = 200u64;
    let mut backoff_warned = false;
    let skip_set: HashSet<u32> = HashSet::new();

    while !cancel.is_cancelled() && !urls.is_empty() {
        let policy = entry.policy();
        if policy.is_private || coord.is_strict_private_mode() {
            break;
        }
        if entry.current_state() != TransferState::Downloading {
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = tokio::time::sleep(Duration::from_millis(500)) => continue,
            }
        }
        let Some(piece_idx) = entry
            .picker
            .lock()
            .ok()
            .and_then(|pk| pk.next_missing_unclaimed_piece(&skip_set))
        else {
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = tokio::time::sleep(Duration::from_millis(250)) => continue,
            }
        };

        let piece_map = entry.piece_map_arc();
        let meta = entry.metainfo_arc();
        let Some(piece_len) = piece_map.piece_size(piece_idx) else {
            break;
        };
        let write_epoch = entry.lifecycle_epoch.load(Ordering::Acquire);
        let cur_idx = url_idx % urls.len();
        let base_url = urls[cur_idx].clone();

        let fetch_res: std::result::Result<Vec<u8>, WebSeedFetchErr> = async {
            let mut piece_buf = Vec::with_capacity(piece_len);
            let slices = piece_map
                .map_piece_slice(piece_idx, 0, piece_len)
                .map_err(WebSeedFetchErr::Retryable)?;
            for slice in slices {
                let file_meta = meta.files.get(slice.file_idx).or_else(|| {
                    meta.files
                        .iter()
                        .zip(piece_map.files.iter())
                        .find(|(_, mf)| mf.path == slice.path)
                        .map(|(meta_f, _)| meta_f)
                });
                let rel_path = file_meta
                    .map(|f| f.relative_path.as_path())
                    .unwrap_or_else(|| Path::new(&meta.name));
                let file_url = build_webseed_file_url(
                    &base_url,
                    &meta.name,
                    rel_path,
                    meta.is_single_file,
                    coord.cfg.ssrf_mitigation,
                )
                .map_err(WebSeedFetchErr::Retryable)?;
                let chunk = fetch_range_bytes_classified(
                    &coord,
                    &file_url,
                    slice.file_offset,
                    slice.len,
                    piece_len,
                    Some(entry.dl_meter.as_ref()),
                )
                .await?;
                piece_buf.extend_from_slice(&chunk);
            }
            Ok(piece_buf)
        }
        .await;

        match fetch_res {
            Ok(data) => {
                backoff_ms = 200;
                backoff_warned = false;
                coord.global_dl_limit.consume(data.len(), &cancel).await;
                entry.dl_limit.consume(data.len(), &cancel).await;
                coord
                    .telemetry
                    .webseed_bytes_downloaded
                    .fetch_add(data.len() as u64, Ordering::Relaxed);
                let _permit = coord.disk.acquire_write_budget(data.len()).await;
                let write_res = coord
                    .disk
                    .write_verified_piece_guarded(
                        meta.info_hash_v1,
                        piece_map,
                        piece_idx,
                        data,
                        None,
                        Some(Arc::clone(&entry.files_deleted)),
                    )
                    .await;
                coord
                    .finish_piece_write(
                        &entry,
                        piece_idx,
                        piece_len as u64,
                        Vec::new(),
                        write_epoch,
                        write_res,
                    )
                    .await;
            }
            Err(WebSeedFetchErr::PermanentHttp(status)) => {
                let removed = urls.remove(cur_idx);
                warn!(
                    status = %status,
                    url = %monarr_core::redact_url_secrets(&removed),
                    "retiring dead BEP-19 webseed URL"
                );
                if urls.is_empty() {
                    warn!("all BEP-19 webseed URLs permanently retired");
                    break;
                }
                url_idx = cur_idx % urls.len();
            }
            Err(WebSeedFetchErr::Retryable(e)) => {
                debug!(piece = piece_idx, error = %e, "BEP-19 webseed piece fetch failed");
                url_idx = url_idx.wrapping_add(1);
                tokio::select! {
                    _ = cancel.cancelled() => break,
                    _ = tokio::time::sleep(Duration::from_millis(backoff_ms)) => {}
                }
                backoff_ms = (backoff_ms.saturating_mul(2)).min(120_000);
                if backoff_ms >= 30_000 && !backoff_warned {
                    backoff_warned = true;
                    warn!(
                        url = %monarr_core::redact_url_secrets(&base_url),
                        error = %e,
                        "BEP-19 webseed backing off repeatedly"
                    );
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bep19_url_construction_handles_single_multi_and_blocks_ssrf() {
        let single_exact = build_webseed_file_url(
            "https://mirror.example.org/isos/linux.iso",
            "linux.iso",
            Path::new("linux.iso"),
            true,
            true,
        )
        .unwrap();
        assert_eq!(single_exact, "https://mirror.example.org/isos/linux.iso");

        let single_dir = build_webseed_file_url(
            "https://mirror.example.org/isos/",
            "linux 2.iso",
            Path::new("linux 2.iso"),
            true,
            true,
        )
        .unwrap();
        assert_eq!(single_dir, "https://mirror.example.org/isos/linux%202.iso");

        let multi = build_webseed_file_url(
            "https://mirror.example.org/pub/",
            "MyRelease",
            Path::new("dir a/file b.bin"),
            false,
            true,
        )
        .unwrap();
        assert_eq!(
            multi,
            "https://mirror.example.org/pub/MyRelease/dir%20a/file%20b.bin"
        );

        assert!(build_webseed_file_url(
            "http://127.0.0.1/file.iso",
            "file.iso",
            Path::new("file.iso"),
            true,
            true,
        )
        .is_err());
    }

    #[tokio::test]
    async fn webseed_refuses_socks5_proxy_and_caps_oversized_200_ok() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits_c = Arc::clone(&hits);
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                hits_c.fetch_add(1, Ordering::SeqCst);
                let mut req_buf = [0u8; 1024];
                let _ = sock.read(&mut req_buf).await;
                // Stream a 256 KiB 200 OK body without Content-Length to test stream cap.
                let _ = sock
                    .write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n")
                    .await;
                let chunk = vec![0x5Au8; 16 * 1024];
                for _ in 0..16 {
                    if sock.write_all(&chunk).await.is_err() {
                        break;
                    }
                }
            }
        });

        let make_coord = |proxy_url: Option<String>| {
            let cfg = monarr_core::config::BtNativeConfig {
                proxy_url,
                ssrf_mitigation: false,
                ..Default::default()
            };
            SwarmCoordinator::new(
                cfg,
                [0u8; 20],
                reqwest::Client::builder().no_proxy().build().unwrap(),
                crate::storage_io::DiskIoEngine::new(64 * 1024),
                monarr_core::EventBus::default(),
                Arc::new(tokio::sync::RwLock::new(std::collections::HashMap::new())),
                Arc::new(crate::telemetry::BtTelemetryCounters::default()),
                Arc::new(crate::dials::BtTuningDials::default()),
                Arc::new(crate::swarm::BandwidthLimiter::new(0)),
                Arc::new(crate::swarm::BandwidthLimiter::new(0)),
                Arc::new(std::sync::atomic::AtomicBool::new(false)),
            )
        };

        // 1. Under SOCKS5 proxy kill-switch, direct clearnet WebSeed must fail closed with 0 HTTP hits.
        let coord_socks = make_coord(Some("socks5h://127.0.0.1:1080".into()));
        let err_socks = fetch_range_bytes(
            &coord_socks,
            &format!("http://{addr}/file.bin"),
            0,
            16 * 1024,
            16 * 1024,
        )
        .await
        .unwrap_err();
        assert!(matches!(err_socks, MonarrError::Policy(_)));
        assert_eq!(hits.load(Ordering::SeqCst), 0);

        // 2. Without SOCKS5, oversized 200 OK stream is aborted at len.max(piece_len).
        let coord_direct = make_coord(None);
        let err_cap = fetch_range_bytes(
            &coord_direct,
            &format!("http://{addr}/file.bin"),
            0,
            16 * 1024,
            16 * 1024,
        )
        .await
        .unwrap_err();
        assert!(
            err_cap.to_string().contains("exceeds"),
            "expected stream-cap error, got: {err_cap}"
        );
        assert_eq!(hits.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn bep19_worker_retires_permanent_404_url_and_continues_on_healthy_mirror() {
        use crate::TorrentMetainfo;
        use chrono::Utc;
        use monarr_core::config::{BtNativeConfig, PrivateTrackerMode};
        use monarr_metainfo::bencode::BencodeValue;
        use sha1::{Digest, Sha1};
        use std::collections::BTreeMap;
        use std::sync::atomic::AtomicBool;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let payload = vec![0x42u8; 16_384];
        let payload_hash: Vec<u8> = Sha1::digest(&payload).to_vec();

        // Mirror A: permanently returns HTTP 404.
        let ln_404 = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr_404 = ln_404.local_addr().unwrap();
        let hits_404 = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits_404_c = Arc::clone(&hits_404);
        let srv_404 = tokio::spawn(async move {
            loop {
                let Ok((mut s, _)) = ln_404.accept().await else {
                    break;
                };
                hits_404_c.fetch_add(1, Ordering::SeqCst);
                let mut buf = [0u8; 1024];
                let _ = s.read(&mut buf).await;
                let _ = s
                    .write_all(
                        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    )
                    .await;
            }
        });

        // Mirror B: serves valid 206 Partial Content.
        let ln_ok = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr_ok = ln_ok.local_addr().unwrap();
        let hits_ok = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits_ok_c = Arc::clone(&hits_ok);
        let payload_c = payload.clone();
        let srv_ok = tokio::spawn(async move {
            loop {
                let Ok((mut s, _)) = ln_ok.accept().await else {
                    break;
                };
                hits_ok_c.fetch_add(1, Ordering::SeqCst);
                let mut buf = [0u8; 1024];
                let _ = s.read(&mut buf).await;
                let hdr = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes 0-{}/{}\r\nConnection: close\r\n\r\n",
                    payload_c.len(),
                    payload_c.len() - 1,
                    payload_c.len()
                );
                let _ = s.write_all(hdr.as_bytes()).await;
                let _ = s.write_all(&payload_c).await;
            }
        });

        let dir = tempfile::tempdir().unwrap();
        let cfg = BtNativeConfig {
            resume_dir: dir.path().join("res"),
            download_dir: dir.path().join("dl"),
            private_tracker_mode: PrivateTrackerMode::PublicAllowed,
            require_private_torrents: false,
            enable_webseeds_public: true,
            ssrf_mitigation: false,
            ..Default::default()
        };
        let tel = Arc::new(crate::telemetry::BtTelemetryCounters::default());
        let coord = SwarmCoordinator::new(
            cfg.clone(),
            *b"-MN0100-123456789055",
            reqwest::Client::builder().no_proxy().build().unwrap(),
            crate::storage_io::DiskIoEngine::new(64 * 1024),
            monarr_core::EventBus::default(),
            Arc::new(tokio::sync::RwLock::new(std::collections::HashMap::new())),
            Arc::clone(&tel),
            Arc::new(crate::dials::BtTuningDials::default()),
            Arc::new(crate::swarm::BandwidthLimiter::new(0)),
            Arc::new(crate::swarm::BandwidthLimiter::new(0)),
            Arc::new(AtomicBool::new(false)),
        );

        let build_ws_entry = |ws_urls: Vec<String>| {
            let mut info = BTreeMap::new();
            info.insert(
                b"name".to_vec(),
                BencodeValue::Bytes(b"debian-test.iso".to_vec()),
            );
            info.insert(b"length".to_vec(), BencodeValue::Int(payload.len() as i64));
            info.insert(
                b"piece length".to_vec(),
                BencodeValue::Int(payload.len() as i64),
            );
            info.insert(
                b"pieces".to_vec(),
                BencodeValue::Bytes(payload_hash.clone()),
            );
            let mut root = BTreeMap::new();
            root.insert(
                b"url-list".to_vec(),
                BencodeValue::List(
                    ws_urls
                        .into_iter()
                        .map(|u| BencodeValue::Bytes(u.into_bytes()))
                        .collect(),
                ),
            );
            root.insert(b"info".to_vec(), BencodeValue::Dict(info));
            let meta = TorrentMetainfo::from_bytes(&BencodeValue::Dict(root).encode()).unwrap();
            let policy = crate::policy::SwarmPolicy::derive(&meta, &cfg);
            Arc::new(TorrentRuntimeEntry::new(
                meta,
                policy,
                dir.path().join("dl"),
                None,
                vec![],
                TransferState::Downloading,
                crate::storage_io::Bitfield::new(1),
                0,
                0,
                0,
                None,
                Utc::now(),
                None,
                0,
                0,
                false,
            ))
        };

        // 1. All-404 WebSeeds cause worker to retire them and exit cleanly without spinning.
        let dead_only = build_ws_entry(vec![format!("http://{addr_404}/missing.iso")]);
        let dead_only_c = Arc::clone(&dead_only);
        let dead_cancel = CancellationToken::new();
        tokio::time::timeout(
            Duration::from_secs(2),
            run_webseed_worker(coord.clone(), dead_only, dead_cancel),
        )
        .await
        .expect("worker must exit promptly once all webseeds return 404");
        assert_eq!(hits_404.load(Ordering::SeqCst), 1);
        assert_eq!(dead_only_c.dl_meter.rate_bps(), 0);

        // 2. Dead 404 mirror retires immediately while healthy mirror delivers the piece.
        let mixed = build_ws_entry(vec![
            format!("http://{addr_404}/missing.iso"),
            format!("http://{addr_ok}/debian-test.iso"),
        ]);
        let mixed_c = Arc::clone(&mixed);
        let cancel = CancellationToken::new();
        let worker_task = tokio::spawn(run_webseed_worker(coord, mixed, cancel.clone()));
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if mixed_c.picker.lock().unwrap().is_complete() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("healthy mirror must complete piece after retiring 404 mirror");
        assert!(
            mixed_c.dl_meter.rate_bps() > 0,
            "BEP-19 webseed delivery must update entry.dl_meter so rate/state do not show stalledDL"
        );
        cancel.cancel();
        let _ = worker_task.await;
        assert_eq!(hits_404.load(Ordering::SeqCst), 2);
        assert_eq!(hits_ok.load(Ordering::SeqCst), 1);

        srv_404.abort();
        srv_ok.abort();
    }
}
