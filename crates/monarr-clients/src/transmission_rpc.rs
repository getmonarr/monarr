//! Transmission 4.1 advertises RPC 6 on the CSRF challenge. Only that
//! rejection permits replay. A protocol error after a POST is ambiguous.
//! https://github.com/transmission/transmission/blob/main/docs/rpc-spec.md
use super::*;
use serde_json::{json, Value};
use std::sync::atomic::AtomicU64;

#[derive(Default)]
pub(super) struct Session {
    token: String,
    modern: bool,
    next_id: AtomicU64,
}

impl Session {
    pub(super) fn session_token(&self) -> &str {
        &self.token
    }

    pub(super) fn is_modern(&self) -> bool {
        self.modern
    }
}

pub(super) struct Reply {
    pub(super) id: Option<u64>,
    pub(super) bytes: Vec<u8>,
}

fn failure(reason: &str) -> MonarrError {
    MonarrError::Transfer {
        backend: "transmission".into(),
        message: reason.into(),
    }
}

pub(super) fn api_version(session: &Value) -> Option<String> {
    session
        .get("rpc-version-semver")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| {
            session["rpc-version"]
                .as_u64()
                .map(|value| value.to_string())
        })
}

fn advertised_version(value: &str) -> Result<bool> {
    let version = value.split(['-', '+']).next().unwrap_or_default();
    let mut parts = version.split('.').map(|part| part.parse::<u32>());
    match (parts.next(), parts.next(), parts.next(), parts.next()) {
        (Some(Ok(n @ 1..=6)), Some(Ok(_)), Some(Ok(_)), None) => Ok(n == 6),
        _ => Err(failure("unsupported Transmission RPC version")),
    }
}

// Only rename protocol keys. User data (including labels, magnets, paths,
// passwords and base64 metainfo) must be passed byte-for-byte.
fn snake(key: &str) -> String {
    let mut name = String::with_capacity(key.len());
    for c in key.chars() {
        if c.is_ascii_uppercase() {
            name.push('_');
        }
        name.push(if c == '-' {
            '_'
        } else {
            c.to_ascii_lowercase()
        });
    }
    name
}

fn request(method: &str, args: &Value, id: Option<u64>) -> Result<Value> {
    let Some(id) = id else {
        return Ok(json!({"method":method,"arguments":args}));
    };
    let mut params = serde_json::Map::new();
    for (key, value) in args
        .as_object()
        .ok_or_else(|| failure("invalid Transmission arguments"))?
    {
        let param = if key == "fields" {
            let fields = value
                .as_array()
                .ok_or_else(|| failure("invalid Transmission fields"))?;
            let keys = fields
                .iter()
                .map(|field| {
                    field
                        .as_str()
                        .map(snake)
                        .map(Value::String)
                        .ok_or_else(|| failure("invalid Transmission field"))
                })
                .collect::<Result<Vec<_>>>()?;
            Value::Array(keys)
        } else {
            value.clone()
        };
        params.insert(snake(key), param);
    }
    Ok(json!({"jsonrpc":"2.0","method":snake(method),"id":id,"params":params}))
}

// The existing inventory, slot and session decoders share this vocabulary.
// Mutating receipts are decoded directly from the original bytes below.
fn normalize(value: &mut Value) -> Result<()> {
    match value {
        Value::Array(values) => {
            for entry in values {
                normalize(entry)?;
            }
        }
        Value::Object(fields) => {
            for (key, mut field) in std::mem::take(fields) {
                let name = match key.as_str() {
                    "rpc_version" => "rpc-version",
                    "rpc_version_semver" => "rpc-version-semver",
                    "dht_enabled" => "dht-enabled",
                    "pex_enabled" => "pex-enabled",
                    "lpd_enabled" => "lpd-enabled",
                    "port_is_open" => "port-is-open",
                    "torrent_added" => "torrent-added",
                    "torrent_duplicate" => "torrent-duplicate",
                    "hash_string" => "hashString",
                    "download_dir" => "downloadDir",
                    "total_size" => "totalSize",
                    "downloaded_ever" => "downloadedEver",
                    "uploaded_ever" => "uploadedEver",
                    "rate_download" => "rateDownload",
                    "rate_upload" => "rateUpload",
                    "percent_done" => "percentDone",
                    "upload_ratio" => "uploadRatio",
                    "seconds_seeding" => "secondsSeeding",
                    "added_date" => "addedDate",
                    "done_date" => "doneDate",
                    "is_private" => "isPrivate",
                    "metadata_percent_complete" => "metadataPercentComplete",
                    "left_until_done" => "leftUntilDone",
                    "tracker_stats" => "trackerStats",
                    "last_announce_result" => "lastAnnounceResult",
                    "activity_date" => "activityDate",
                    "file_stats" => "fileStats",
                    "bytes_completed" => "bytesCompleted",
                    "have_unchecked" => "haveUnchecked",
                    "have_valid" => "haveValid",
                    _ => &key,
                };
                normalize(&mut field)?;
                if fields.insert(name.to_owned(), field).is_some() {
                    return Err(failure("conflicting Transmission RPC keys"));
                }
            }
        }
        _ => {}
    }
    Ok(())
}

impl Reply {
    /// Reject mixed success and error envelopes, notifications and wrong IDs.
    /// Decode directly into T to retain duplicate-field checks on receipts.
    pub(super) fn modern<T: serde::de::DeserializeOwned>(&self) -> Result<T> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Envelope<T> {
            jsonrpc: String,
            id: u64,
            result: T,
        }
        let reply: Envelope<T> = serde_json::from_slice(&self.bytes)
            .map_err(|_| failure("invalid or unsuccessful Transmission JSON-RPC reply"))?;
        if reply.jsonrpc != "2.0" || Some(reply.id) != self.id {
            return Err(failure("Transmission JSON-RPC response identity changed"));
        }
        Ok(reply.result)
    }

    pub(super) fn result(self) -> Result<Value> {
        let result = if self.id.is_some() {
            let mut value: Value = self.modern()?;
            normalize(&mut value)?;
            value
        } else {
            #[derive(Deserialize)]
            struct Legacy {
                result: String,
                arguments: Value,
            }
            let response: Legacy = serde_json::from_slice(&self.bytes)
                .map_err(|_| failure("invalid Transmission RPC reply"))?;
            if response.result != "success" {
                let safe_reason = monarr_core::redact_embedded_urls(&response.result);
                return Err(failure(&format!(
                    "Transmission RPC operation failed: {safe_reason}"
                )));
            }
            response.arguments
        };
        if !result.is_object() {
            return Err(failure("missing Transmission result object"));
        }
        Ok(result)
    }
}

impl TransmissionBackend {
    pub(super) async fn rpc_call(&self, method: &str, arguments: Value) -> Result<Value> {
        let reply = self.rpc_payload(method, arguments).await?;
        let result = reply.result()?;
        if method == "session-get" {
            // A server exposing the compatibility API without a challenge can
            // still advertise its modern protocol in the session response.
            if let Some(value) = result.get("rpc-version-semver").and_then(Value::as_str) {
                let modern = advertised_version(value)?;
                let mut session = self.rpc_session.write().await;
                if session.modern && !modern {
                    return Err(failure("Transmission RPC version changed"));
                }
                session.modern = modern;
            }
        }
        Ok(result)
    }

    pub(super) async fn rpc_payload(&self, method: &str, arguments: Value) -> Result<Reply> {
        match self.rpc_payload_inner(method, arguments, false).await {
            Ok(Some(reply)) => Ok(reply),
            Ok(None) => Err(failure("unexpected Transmission session rotation")),
            Err(e) => Err(e),
        }
    }

    pub(super) async fn rpc_payload_stop_on_live_rotation(
        &self,
        method: &str,
        arguments: Value,
    ) -> Result<Option<Reply>> {
        self.rpc_payload_inner(method, arguments, true).await
    }

    async fn rpc_payload_inner(
        &self,
        method: &str,
        arguments: Value,
        stop_on_live_rotation: bool,
    ) -> Result<Option<Reply>> {
        for attempt in 0..2 {
            let (sid, id) = {
                let session = self.rpc_session.read().await;
                let id = session
                    .modern
                    .then(|| session.next_id.fetch_add(1, AtomicOrdering::Relaxed) + 1);
                (session.token.clone(), id)
            };
            let cfg = self.cfg();
            let mut req = self
                .http
                .post(&cfg.url)
                .json(&request(method, &arguments, id)?);
            if !sid.is_empty() {
                req = req.header("X-Transmission-Session-Id", sid.as_str());
            }
            if let Some(user) = &cfg.username {
                req = req.basic_auth(user, cfg.password.as_ref().map(|p| p.expose_secret()));
            }
            let response = req.send().await.map_err(|e| {
                let safe_err = monarr_core::redact_embedded_urls(&e.without_url().to_string());
                failure(&format!("Transmission RPC request failed: {safe_err}"))
            })?;
            if response.status() == StatusCode::CONFLICT && attempt == 0 {
                let replacement = response
                    .headers()
                    .get("X-Transmission-Session-Id")
                    .and_then(|v| v.to_str().ok())
                    .map(str::trim)
                    .filter(|s| {
                        !s.is_empty()
                            && s.len() <= 512
                            && !s.chars().any(|c| c.is_control() || c.is_whitespace())
                            && *s != sid
                    })
                    .ok_or_else(|| failure("invalid Transmission session challenge"))?;
                let advertised = response
                    .headers()
                    .get("X-Transmission-Rpc-Version")
                    .map(|v| {
                        v.to_str()
                            .map_err(|_| failure("invalid Transmission RPC version"))
                            .and_then(advertised_version)
                    })
                    .transpose()?;
                let rotated = {
                    let mut session = self.rpc_session.write().await;
                    if session.modern && advertised == Some(false) {
                        return Err(failure("Transmission protocol downgrade refused"));
                    }
                    let rotated = !sid.is_empty() && (session.token != sid || sid != replacement);
                    if session.token == sid {
                        session.token = replacement.to_owned();
                        session.modern |= advertised.unwrap_or(false);
                    }
                    rotated
                };
                if rotated {
                    self.invalidate_trust_caches().await;
                    if stop_on_live_rotation {
                        return Ok(None);
                    }
                }
                continue;
            }
            if response.status() == StatusCode::UNAUTHORIZED {
                {
                    let mut session = self.rpc_session.write().await;
                    if session.token == sid {
                        session.token.clear();
                    }
                }
                self.invalidate_trust_caches().await;
                return Err(failure("RPC HTTP 401 Unauthorized"));
            }
            redirect_error_if_3xx("transmission", "RPC", &response)?;
            if response.status() != StatusCode::OK {
                return Err(failure(&format!("RPC HTTP {}", response.status())));
            }
            let bytes = read_bounded_response_bytes(
                response,
                TRANSMISSION_MAX_RPC_RESPONSE_BYTES,
                "transmission RPC",
            )
            .await
            .map_err(|e| match e {
                BoundedBodyError::Oversized(msg) => MonarrError::Policy(msg),
                BoundedBodyError::Transport(_) => failure("interrupted Transmission response"),
            })?;
            return Ok(Some(Reply { id, bytes }));
        }
        Err(failure("failed Transmission session handshake"))
    }
}
