//! Bound submissions are single-torrent operations. A malformed or incomplete
//! response is never permission to release a reservation and dispatch again.
use super::*;
use TransferSubmissionError::{Rejected, Unknown};

pub(super) type Submission<T> = std::result::Result<T, TransferSubmissionError>;

fn failure(backend: &str, reason: &str) -> MonarrError {
    MonarrError::Transfer {
        backend: backend.into(),
        message: reason.into(),
    }
}

enum QbitInventoryMatch {
    Confirmed,
    Retry,
    Unknown,
}

pub(super) struct Binding {
    hash: String,
    marker: String,
}

impl Binding {
    pub(super) fn new(req: &AddTransferRequest, backend: &dyn TransferBackend) -> Submission<Self> {
        let invalid = || Rejected(MonarrError::Policy("invalid bound torrent identity".into()));
        let hash = TransferRouter::extract_info_hash_from_request(req).ok_or_else(invalid)?;
        let marker = req.tags.last().ok_or_else(invalid)?;
        if req.effective_instance_id().is_some_and(|id| {
            !id.eq_ignore_ascii_case(backend.instance_id())
                && !id.eq_ignore_ascii_case(backend.name())
        }) || marker
            .strip_prefix("monarr-")
            .is_none_or(|id| id.trim().is_empty())
            || marker.trim() != marker
            || req
                .tags
                .iter()
                .any(|t| t.contains(',') || t.chars().any(char::is_control))
            || matches!(&req.source, TransferSource::Magnet(uri) if uri.chars().any(char::is_control))
        {
            return Err(invalid());
        }
        Ok(Self {
            hash,
            marker: marker.clone(),
        })
    }

    fn match_qbit_inventory(&self, inventory: &[TransferInfo]) -> QbitInventoryMatch {
        let mut rows = inventory
            .iter()
            .filter(|t| t.info_hash.eq_ignore_ascii_case(&self.hash));
        let Some(row) = rows.next() else {
            return QbitInventoryMatch::Retry;
        };
        if rows.next().is_some() {
            return QbitInventoryMatch::Unknown;
        }
        if row.tags.contains(&self.marker) {
            return QbitInventoryMatch::Confirmed;
        }
        if row.tags.is_empty() {
            QbitInventoryMatch::Retry
        } else {
            QbitInventoryMatch::Unknown
        }
    }

    // Plain Ok. provides no ID. Use an uncached observation of the exact marker
    // on this instance before accepting ownership. Real qBittorrent can return
    // Ok. slightly before the new torrent or its tags appear in fresh inventory,
    // so allow a brief bounded recheck only when absent or untagged.
    pub(super) async fn confirm_qbit(
        &self,
        backend: &QbittorrentBackend,
        status: StatusCode,
        body: &str,
    ) -> Submission<()> {
        const QBIT_RECHECK_TIMEOUT: Duration = Duration::from_millis(600);
        const QBIT_RECHECK_DELAYS_MS: [u64; 2] = [60, 180];

        let unknown = || Unknown(failure("qbittorrent", "unconfirmed torrent submission"));
        let rejected = || Rejected(failure("qbittorrent", "client rejected torrent submission"));
        let body = body.trim();
        if !matches!(status, StatusCode::OK | StatusCode::CONFLICT) {
            return Err(unknown());
        }
        if body.eq_ignore_ascii_case("Fails.") {
            return Err(rejected());
        }
        if status == StatusCode::OK && body.eq_ignore_ascii_case("Ok.") {
            let inventory = backend.list_transfers_hydrated(false, false).await?;
            match self.match_qbit_inventory(&inventory) {
                QbitInventoryMatch::Confirmed => return Ok(()),
                QbitInventoryMatch::Unknown => return Err(unknown()),
                QbitInventoryMatch::Retry => {}
            }
            let recheck = tokio::time::timeout(QBIT_RECHECK_TIMEOUT, async {
                for delay_ms in QBIT_RECHECK_DELAYS_MS {
                    tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                    let inventory = backend.list_transfers_hydrated(false, false).await?;
                    match self.match_qbit_inventory(&inventory) {
                        QbitInventoryMatch::Confirmed => return Ok(()),
                        QbitInventoryMatch::Unknown => return Err(unknown()),
                        QbitInventoryMatch::Retry => {}
                    }
                }
                Err(unknown())
            })
            .await;
            return match recheck {
                Ok(result) => result,
                Err(_) => Err(unknown()),
            };
        }

        // Unlike the permissive compatibility decoder, require all counts.
        #[derive(Deserialize)]
        struct Counts {
            success_count: u64,
            failure_count: u64,
            pending_count: u64,
            #[serde(default)]
            added_torrent_ids: Vec<String>,
        }
        let reply: Counts = serde_json::from_str(body).map_err(|_| unknown())?;
        match (
            reply.success_count,
            reply.failure_count,
            reply.pending_count,
            reply.added_torrent_ids.as_slice(),
        ) {
            (0, 1, 0, []) => Err(rejected()),
            (1, 0, 0, [id]) if status == StatusCode::OK && id.eq_ignore_ascii_case(&self.hash) => {
                Ok(())
            }
            _ => Err(unknown()),
        }
    }

    pub(super) fn transmission_receipt(
        &self,
        rpc: transmission_rpc::Reply,
    ) -> Submission<(String, Option<String>)> {
        #[derive(Deserialize)]
        struct Entry {
            #[serde(rename = "hashString")]
            hash: String,
            name: Option<String>,
        }
        #[derive(Deserialize)]
        #[serde(untagged, deny_unknown_fields)]
        enum Arguments {
            Added {
                #[serde(rename = "torrent-added")]
                entry: Entry,
            },
            Duplicate {
                #[serde(rename = "torrent-duplicate")]
                entry: Entry,
            },
            Empty {},
        }
        #[derive(Deserialize)]
        struct Reply {
            result: String,
            arguments: Arguments,
        }
        let unknown = || Unknown(failure("transmission", "unconfirmed torrent submission"));
        let reply = if rpc.id.is_some() {
            #[derive(Deserialize)]
            struct CurrentEntry {
                hash_string: String,
                name: Option<String>,
            }
            #[derive(Deserialize)]
            #[serde(untagged, deny_unknown_fields)]
            enum Current {
                Added { torrent_added: CurrentEntry },
                Duplicate { torrent_duplicate: CurrentEntry },
            }
            let convert = |row: CurrentEntry| Entry {
                hash: row.hash_string,
                name: row.name,
            };
            let arguments = match rpc.modern::<Current>().map_err(|_| unknown())? {
                Current::Added { torrent_added } => Arguments::Added {
                    entry: convert(torrent_added),
                },
                Current::Duplicate { torrent_duplicate } => Arguments::Duplicate {
                    entry: convert(torrent_duplicate),
                },
            };
            Reply {
                result: "success".into(),
                arguments,
            }
        } else {
            serde_json::from_slice(&rpc.bytes).map_err(|_| unknown())?
        };
        match (reply.result.as_str(), reply.arguments) {
            ("success", Arguments::Added { entry })
                if entry.hash.eq_ignore_ascii_case(&self.hash) =>
            {
                Ok((self.hash.clone(), entry.name))
            }
            ("success", Arguments::Duplicate { entry })
                if entry.hash.eq_ignore_ascii_case(&self.hash) =>
            {
                Err(Rejected(failure(
                    "transmission",
                    "torrent already present on client",
                )))
            }
            (result, Arguments::Empty {})
                if !result.trim().is_empty() && !result.trim().eq_ignore_ascii_case("success") =>
            {
                Err(Rejected(failure(
                    "transmission",
                    "client rejected torrent submission",
                )))
            }
            _ => Err(unknown()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        body::Bytes,
        routing::{get, post},
        Json, Router,
    };
    use serde_json::{json, Value};
    use std::sync::Mutex;
    use tokio::net::TcpListener;

    const HASH: &str = "aaaa1111bbbb2222cccc3333dddd4444eeee5555";

    fn request(marker: &str) -> AddTransferRequest {
        let mut req = AddTransferRequest::from_source(TransferSource::Magnet(format!(
            "magnet:?xt=urn:btih:{HASH}"
        )));
        req.tags = vec!["indexer".into(), marker.into()];
        req
    }

    async fn serve(app: Router) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn bound_submission_qbit_requires_one_receipt_or_exact_inventory_marker() {
        let posted = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&posted);
        let app = Router::new()
            .route("/api/v2/app/version", get(|| async { "v5.2.0" }))
            .route("/api/v2/app/webapiVersion", get(|| async { "2.14.0" }))
            .route("/api/v2/torrents/info", get(|| async {
                Json(json!([{"hash":HASH,"state":"downloading","name":"file","tags":"indexer, monarr-owned"}]))
            }))
            .route("/api/v2/torrents/add", post(move |body: Bytes| {
                let request = String::from_utf8_lossy(&body).into_owned();
                log.lock().unwrap().push(request.clone());
                async move {
                    let ok = StatusCode::OK;
                    if request.contains("monarr-fails") {
                        (ok,"Fails.".to_string())
                    } else if request.contains("monarr-failure") {
                        (StatusCode::CONFLICT, json!({"success_count":0,"failure_count":1,"pending_count":0,"added_torrent_ids":[]}).to_string())
                    } else if request.contains("monarr-empty") {
                        (ok, String::new())
                    } else if request.contains("monarr-mixed") {
                        (ok, json!({"success_count":1,"failure_count":1,"pending_count":0,"added_torrent_ids":[HASH]}).to_string())
                    } else if request.contains("monarr-wrong") {
                        (ok, json!({"success_count":1,"failure_count":0,"pending_count":0,"added_torrent_ids":["f".repeat(40)]}).to_string())
                    } else if request.contains("monarr-json") {
                        (ok, json!({"success_count":1,"failure_count":0,"pending_count":0,"added_torrent_ids":[HASH.to_ascii_uppercase()]}).to_string())
                    } else if request.contains("monarr-proxy") {
                        (StatusCode::BAD_GATEWAY, "Fails.".into())
                    } else if request.contains("monarr-pending") {
                        (StatusCode::ACCEPTED, "Ok.".into())
                    } else if request.contains("monarr-incomplete") {
                        (StatusCode::CONFLICT, r#"{"failure_count":1}"#.into())
                    } else {
                        (ok, "Ok.".into())
                    }
                }
            }));
        let client = QbittorrentBackend::new(QbittorrentConfig {
            url: serve(app).await,
            username: String::new(),
            password: SecretString::new(""),
            read_only: false,
            ..Default::default()
        })
        .unwrap();

        for marker in ["monarr-fails", "monarr-failure"] {
            assert!(
                matches!(
                    client.add_bound_transfer(request(marker)).await,
                    Err(Rejected(_))
                ),
                "{marker}"
            );
        }
        for marker in [
            "monarr-empty",
            "monarr-mixed",
            "monarr-wrong",
            "monarr-proxy",
            "monarr-pending",
            "monarr-incomplete",
            "monarr-own",
        ] {
            assert!(
                matches!(
                    client.add_bound_transfer(request(marker)).await,
                    Err(Unknown(_))
                ),
                "{marker}"
            );
        }
        for marker in ["monarr-owned", "monarr-json"] {
            let accepted = client.add_bound_transfer(request(marker)).await.unwrap();
            assert_eq!(accepted.info_hash, HASH);
            assert!(accepted.tags.iter().any(|t| t == marker));
        }
        let missing_marker = request("untrusted");
        assert!(matches!(
            client.add_bound_transfer(missing_marker).await,
            Err(Rejected(_))
        ));
        assert_eq!(posted.lock().unwrap().len(), 11);
    }

    #[tokio::test]
    async fn bound_submission_qbit_rechecks_when_ok_precedes_fresh_inventory() {
        let add_calls = Arc::new(AtomicU32::new(0));
        let info_calls = Arc::new(AtomicU32::new(0));
        let add_count = Arc::clone(&add_calls);
        let info_count = Arc::clone(&info_calls);
        let app = Router::new()
            .route("/api/v2/app/version", get(|| async { "v5.2.0" }))
            .route("/api/v2/app/webapiVersion", get(|| async { "2.14.0" }))
            .route(
                "/api/v2/torrents/info",
                get(move || {
                    let info_count = Arc::clone(&info_count);
                    async move {
                        if info_count.fetch_add(1, AtomicOrdering::SeqCst) == 0 {
                            Json(json!([]))
                        } else {
                            Json(json!([{
                                "hash": HASH,
                                "state": "downloading",
                                "name": "file",
                                "tags": "indexer, monarr-delayed"
                            }]))
                        }
                    }
                }),
            )
            .route(
                "/api/v2/torrents/add",
                post(move || {
                    add_count.fetch_add(1, AtomicOrdering::SeqCst);
                    async { (StatusCode::OK, "Ok.") }
                }),
            );
        let client = QbittorrentBackend::new(QbittorrentConfig {
            url: serve(app).await,
            username: String::new(),
            password: SecretString::new(""),
            read_only: false,
            ..Default::default()
        })
        .unwrap();

        let accepted = client
            .add_bound_transfer(request("monarr-delayed"))
            .await
            .unwrap();
        assert_eq!(accepted.info_hash, HASH);
        assert!(accepted.tags.iter().any(|t| t == "monarr-delayed"));
        assert_eq!(add_calls.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(info_calls.load(AtomicOrdering::SeqCst), 2);
    }

    #[tokio::test]
    async fn bound_submission_transmission_refuses_duplicate_and_roundtrips_exact_labels() {
        let labels = Arc::new(Mutex::new(Vec::<Value>::new()));
        let log = Arc::clone(&labels);
        let app = Router::new().route("/rpc", post(move |Json(body): Json<Value>| {
            let log = Arc::clone(&log);
            async move {
                let args = &body["arguments"];
                let entry = json!({"hashString": HASH,"name":"test","id":23});
                if body["method"] == "torrent-get" {
                    assert!(args["fields"].as_array().unwrap().contains(&json!("labels")));
                    let current = log.lock().unwrap().last().cloned();
                    return Json(json!({"result":"success","arguments":{"torrents":[{"hashString":HASH,"labels":current}]}}));
                }
                assert_eq!(body["method"],"torrent-add");
                log.lock().unwrap().push(args["labels"].clone());
                let receipt = match args["labels"][1].as_str() {
                    Some("monarr-owned") => json!({"torrent-added":entry}),
                    Some("monarr-malformed") => json!({"torrent-added":{}}),
                    Some("monarr-mixed") => json!({"torrent-added":entry,"torrent-duplicate":entry}),
                    Some("monarr-wrong") => json!({"torrent-added":{"hashString":"f".repeat(40)}}),
                    Some("monarr-reject") => return Json(json!({"result":"invalid or corrupt torrent file","arguments":{}})),
                    Some("monarr-missing") => return Json(json!({"arguments":{}})),
                    _ => json!({"torrent-duplicate":entry}),
                };
                Json(json!({"result":"success","arguments":receipt}))
            }
        }));
        let client = TransmissionBackend::new(TransmissionConfig {
            url: format!("{}/rpc", serve(app).await),
            username: None,
            password: None,
            read_only: false,
            path_mappings: Vec::new(),
        })
        .unwrap();
        for marker in ["monarr-duplicate", "monarr-reject"] {
            assert!(
                matches!(
                    client.add_bound_transfer(request(marker)).await,
                    Err(Rejected(_))
                ),
                "{marker}"
            );
        }
        for marker in [
            "monarr-malformed",
            "monarr-mixed",
            "monarr-wrong",
            "monarr-missing",
        ] {
            assert!(
                matches!(
                    client.add_bound_transfer(request(marker)).await,
                    Err(Unknown(_))
                ),
                "{marker}"
            );
        }
        let accepted = client
            .add_bound_transfer(request("monarr-owned"))
            .await
            .unwrap();
        assert_eq!(accepted.info_hash, HASH);
        let inventory = client.list_transfers().await.unwrap();
        assert_eq!(inventory[0].tags, ["indexer", "monarr-owned"]);
        assert_eq!(inventory[0].info_hash, accepted.info_hash);
        // Existing unbound callers retain duplicate-idempotent semantics.
        assert_eq!(
            client
                .add_transfer(request("ordinary"))
                .await
                .unwrap()
                .info_hash,
            HASH
        );
        assert_eq!(labels.lock().unwrap().len(), 8);
    }

    #[tokio::test]
    async fn bound_submission_transmission_lost_reply_is_unknown_and_never_resent() {
        let calls = Arc::new(AtomicU32::new(0));
        let received = Arc::clone(&calls);
        let app = Router::new().route(
            "/rpc",
            post(move |Json(body): Json<Value>| {
                received.fetch_add(1, AtomicOrdering::SeqCst);
                assert_eq!(
                    body["arguments"]["labels"],
                    json!(["indexer", "monarr-lost"])
                );
                async {
                    axum::body::Body::from_stream(futures::stream::once(async {
                        Err::<Bytes, _>(std::io::Error::other("response interrupted"))
                    }))
                }
            }),
        );
        let client = TransmissionBackend::new(TransmissionConfig {
            url: format!("{}/rpc", serve(app).await),
            username: None,
            password: None,
            read_only: false,
            path_mappings: Vec::new(),
        })
        .unwrap();
        assert!(matches!(
            client.add_bound_transfer(request("monarr-lost")).await,
            Err(Unknown(_))
        ));
        assert_eq!(calls.load(AtomicOrdering::SeqCst), 1);
    }
}
