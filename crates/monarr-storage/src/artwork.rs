use chrono::Utc;
use monarr_core::{MonarrError, Result};
use ring::hmac;
use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};
use tokio::sync::{Notify, Semaphore};

pub const MAX_ARTWORK_BYTES: usize = 10 * 1024 * 1024;
const DEFAULT_TTL_SECS: i64 = 86_400;
const LRU_MTIME_REFRESH_AGE: Duration = Duration::from_secs(3600);

const ALLOWED_ARTWORK_HOSTS: &[&str] = &[
    "image.tmdb.org",
    "static.tvmaze.com",
    "artworks.thetvdb.com",
    "thetvdb.com",
    "assets.fanart.tv",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArtworkKind {
    Poster,
    Fanart,
    SeasonPoster(i32),
}

impl ArtworkKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Poster => "poster",
            Self::Fanart => "fanart",
            Self::SeasonPoster(_) => "season_poster",
        }
    }

    pub fn season_number(&self) -> i32 {
        match self {
            Self::Poster | Self::Fanart => -1,
            Self::SeasonPoster(s) => *s,
        }
    }

    pub fn parse(raw: &str, season: i32) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "poster" => Ok(Self::Poster),
            "fanart" | "backdrop" => Ok(Self::Fanart),
            "season_poster" | "season" => {
                if season < 0 {
                    return Err(MonarrError::Parse(
                        "season_poster requires non-negative season number".into(),
                    ));
                }
                Ok(Self::SeasonPoster(season))
            }
            other => Err(MonarrError::Parse(format!(
                "unsupported artwork kind '{other}' (expected poster, fanart, or season_poster)"
            ))),
        }
    }
}

/// Detect safe raster image MIME type by header magic bytes (JPEG, PNG, WebP).
pub fn validate_image_magic(bytes: &[u8]) -> Option<&'static str> {
    if bytes.is_empty() || bytes.len() > MAX_ARTWORK_BYTES {
        return None;
    }
    if bytes.len() >= 3 && bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF {
        return Some("image/jpeg");
    }
    if bytes.len() >= 8 && bytes[..8] == [0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A] {
        return Some("image/png");
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    None
}

/// Enforce strict SSRF allowlist on remote artwork URLs before fetching.
pub fn validate_allowed_upstream_artwork_url(
    raw_url: &str,
    extra_allowed_origin: Option<&str>,
) -> Result<url::Url> {
    let parsed = url::Url::parse(raw_url.trim())
        .map_err(|e| MonarrError::Parse(format!("invalid artwork URL: {e}")))?;

    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(MonarrError::Policy(
            "remote artwork URL must use http:// or https://".into(),
        ));
    }

    if let Some(extra) = extra_allowed_origin
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if let Ok(extra_u) = url::Url::parse(extra) {
            if matches!(extra_u.scheme(), "http" | "https")
                && parsed.scheme().eq_ignore_ascii_case(extra_u.scheme())
                && parsed.host_str() == extra_u.host_str()
                && parsed.port_or_known_default() == extra_u.port_or_known_default()
            {
                return Ok(parsed);
            }
        }
    }

    if parsed.scheme() != "https" {
        return Err(MonarrError::Policy(
            "remote artwork URL must use https://".into(),
        ));
    }
    let Some(host) = parsed.host_str().map(|h| h.to_ascii_lowercase()) else {
        return Err(MonarrError::Policy("artwork URL missing host".into()));
    };
    if !ALLOWED_ARTWORK_HOSTS.iter().any(|allowed| host == *allowed) {
        return Err(MonarrError::Policy(format!(
            "artwork host '{host}' is not in the allowlist"
        )));
    }
    Ok(parsed)
}

/// Inspect a local media directory for standard poster/fanart sidecar images.
/// Refuses symlinks (for both `dir` and sidecar candidates) and non-regular files (FIFOs/devices).
pub fn detect_sidecar_artwork(dir: &Path, kind: &str) -> Option<PathBuf> {
    if !std::fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir()) {
        return None;
    }
    let stems: &[&str] = match kind.trim().to_ascii_lowercase().as_str() {
        "fanart" | "backdrop" => &["fanart", "backdrop"],
        _ => &["poster", "folder"],
    };
    let exts = ["jpg", "jpeg", "png", "webp"];
    for stem in stems {
        for ext in exts {
            let candidate = dir.join(format!("{stem}.{ext}"));
            if std::fs::symlink_metadata(&candidate).is_ok_and(|m| m.is_file()) {
                return Some(candidate);
            }
        }
    }
    None
}

/// Bounded, non-blocking, symlink-rejecting read + magic-byte validation for a local artwork sidecar file.
pub fn read_sidecar_bytes(path: &Path) -> Result<(Vec<u8>, String)> {
    use std::io::Read as _;
    let link_meta = std::fs::symlink_metadata(path).map_err(|e| {
        MonarrError::NotFound(format!("sidecar '{}' unreadable: {e}", path.display()))
    })?;
    if link_meta.file_type().is_symlink() || !link_meta.is_file() {
        return Err(MonarrError::Policy(format!(
            "refusing non-regular or symlink sidecar '{}'",
            path.display()
        )));
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(
            (rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32,
        );
    }
    let file = opts.open(path).map_err(|e| {
        #[cfg(unix)]
        if e.raw_os_error() == Some(rustix::io::Errno::LOOP.raw_os_error()) {
            return MonarrError::Policy(format!("refusing symlink sidecar '{}'", path.display()));
        }
        MonarrError::NotFound(format!("sidecar '{}' unreadable: {e}", path.display()))
    })?;
    let meta = file.metadata().map_err(|e| {
        MonarrError::NotFound(format!("sidecar '{}' unreadable: {e}", path.display()))
    })?;
    if !meta.is_file() {
        return Err(MonarrError::Policy(format!(
            "refusing non-regular sidecar '{}'",
            path.display()
        )));
    }
    if meta.len() > MAX_ARTWORK_BYTES as u64 {
        return Err(MonarrError::Parse(format!(
            "sidecar '{}' exceeds {} byte artwork cap",
            path.display(),
            MAX_ARTWORK_BYTES
        )));
    }
    let mut bytes = Vec::with_capacity((meta.len() as usize).min(MAX_ARTWORK_BYTES));
    file.take(MAX_ARTWORK_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_ARTWORK_BYTES {
        return Err(MonarrError::Parse(format!(
            "sidecar '{}' exceeds {} byte artwork cap",
            path.display(),
            MAX_ARTWORK_BYTES
        )));
    }
    let ct = validate_image_magic(&bytes).ok_or_else(|| {
        MonarrError::Parse(format!(
            "sidecar '{}' is not a valid JPEG/PNG/WebP image",
            path.display()
        ))
    })?;
    Ok((bytes, ct.to_string()))
}

struct SidecarTempGuard {
    path: PathBuf,
    armed: bool,
}

impl Drop for SidecarTempGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// Atomically persist an opt-in artwork sidecar inside a local media folder.
/// Refuses symlinked directories/targets, creates the temp file with `create_new` + `O_NOFOLLOW`,
/// calls `sync_all()`, and cleans up the temp file if publication fails.
pub fn write_sidecar_atomic(
    dir: &Path,
    kind: &str,
    bytes: &[u8],
    _content_type: &str,
) -> Result<PathBuf> {
    use std::io::Write as _;
    let ct = validate_image_magic(bytes)
        .ok_or_else(|| MonarrError::Parse("refusing to write non-image sidecar bytes".into()))?;
    let ext = match ct {
        "image/png" => "png",
        "image/webp" => "webp",
        _ => "jpg",
    };
    let stem = match kind.trim().to_ascii_lowercase().as_str() {
        "fanart" | "backdrop" => "fanart",
        _ => "poster",
    };
    if let Ok(dir_meta) = std::fs::symlink_metadata(dir) {
        if dir_meta.file_type().is_symlink() || !dir_meta.is_dir() {
            return Err(MonarrError::Policy(format!(
                "refusing non-directory or symlink sidecar folder '{}'",
                dir.display()
            )));
        }
    } else {
        std::fs::create_dir_all(dir)?;
    }
    let target = dir.join(format!("{stem}.{ext}"));
    if let Ok(target_meta) = std::fs::symlink_metadata(&target) {
        if target_meta.file_type().is_symlink() || !target_meta.is_file() {
            return Err(MonarrError::Policy(format!(
                "refusing to overwrite symlink or non-regular sidecar '{}'",
                target.display()
            )));
        }
    }
    let tmp = dir.join(format!(".tmp-{stem}-{}.{ext}", uuid::Uuid::new_v4()));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o644)
            .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32);
    }
    let mut file = opts.open(&tmp)?;
    let mut guard = SidecarTempGuard {
        path: tmp.clone(),
        armed: true,
    };
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(&tmp, &target)?;
    guard.armed = false;
    #[cfg(unix)]
    if let Ok(d) = std::fs::File::open(dir) {
        let _ = d.sync_all();
    }
    Ok(target)
}

#[derive(Clone)]
pub struct ArtworkStore {
    dir: PathBuf,
    max_bytes: u64,
    hmac_key: hmac::Key,
    fetch_sem: Arc<Semaphore>,
    in_flight: Arc<Mutex<HashMap<String, Arc<Notify>>>>,
    writes_since_prune: Arc<AtomicU64>,
    bytes_since_prune: Arc<AtomicU64>,
    prune_in_flight: Arc<AtomicBool>,
}

struct InFlightGuard {
    in_flight: Arc<Mutex<HashMap<String, Arc<Notify>>>>,
    key: String,
    notify: Arc<Notify>,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        {
            let mut guard = self.in_flight.lock().unwrap_or_else(|e| e.into_inner());
            if guard
                .get(&self.key)
                .is_some_and(|n| Arc::ptr_eq(n, &self.notify))
            {
                guard.remove(&self.key);
            }
        }
        self.notify.notify_waiters();
    }
}

impl ArtworkStore {
    pub fn new(dir: PathBuf, max_mb: u64, hmac_secret: &[u8]) -> Result<Self> {
        std::fs::create_dir_all(&dir).map_err(|e| {
            MonarrError::Storage(format!(
                "failed to create artwork cache dir '{}': {e}",
                dir.display()
            ))
        })?;
        let key = hmac::Key::new(hmac::HMAC_SHA256, hmac_secret);
        Ok(Self {
            dir,
            max_bytes: max_mb.max(4) * 1024 * 1024,
            hmac_key: key,
            fetch_sem: Arc::new(Semaphore::new(4)),
            in_flight: Arc::new(Mutex::new(HashMap::new())),
            writes_since_prune: Arc::new(AtomicU64::new(0)),
            bytes_since_prune: Arc::new(AtomicU64::new(0)),
            prune_in_flight: Arc::new(AtomicBool::new(false)),
        })
    }

    /// Override byte quota (primarily for unit tests).
    pub fn set_max_bytes_for_test(&mut self, max_bytes: u64) {
        self.max_bytes = max_bytes;
    }

    pub fn sign_url(&self, item_id: &str) -> String {
        self.sign_url_for(item_id, "poster", -1)
    }

    pub fn sign_url_for(&self, item_id: &str, kind: &str, season: i32) -> String {
        // Round expiry up to next hour boundary so browser cache hits across page reloads.
        let now = Utc::now().timestamp();
        let exp = ((now + DEFAULT_TTL_SECS) / 3600 + 1) * 3600;
        self.sign_url_for_with_exp(item_id, kind, season, exp)
    }

    pub fn sign_url_with_exp(&self, item_id: &str, exp: i64) -> String {
        let msg = format!("{item_id}:{exp}");
        let tag = hmac::sign(&self.hmac_key, msg.as_bytes());
        let sig = hex::encode(tag.as_ref());
        let enc_id =
            percent_encoding::utf8_percent_encode(item_id, percent_encoding::NON_ALPHANUMERIC);
        format!("/api/v1/artwork/{enc_id}?exp={exp}&sig={sig}")
    }

    pub fn sign_url_for_with_exp(
        &self,
        item_id: &str,
        kind: &str,
        season: i32,
        exp: i64,
    ) -> String {
        self.sign_url_full_with_exp(item_id, kind, season, None, exp)
    }

    pub fn sign_url_full(
        &self,
        item_id: &str,
        kind: &str,
        season: i32,
        source: Option<&str>,
    ) -> String {
        let now = Utc::now().timestamp();
        let exp = ((now + DEFAULT_TTL_SECS) / 3600 + 1) * 3600;
        self.sign_url_full_with_exp(item_id, kind, season, source, exp)
    }

    pub fn sign_url_full_with_exp(
        &self,
        item_id: &str,
        kind: &str,
        season: i32,
        source: Option<&str>,
        exp: i64,
    ) -> String {
        let kind_norm = kind.trim().to_ascii_lowercase();
        let kind_eff = if kind_norm.is_empty() {
            "poster"
        } else {
            kind_norm.as_str()
        };
        let src_norm = source
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty());
        let enc_id =
            percent_encoding::utf8_percent_encode(item_id, percent_encoding::NON_ALPHANUMERIC);

        // Preserve exact legacy poster URL shape when kind=poster, season<0, and no source override.
        if kind_eff == "poster" && season < 0 && src_norm.is_none() {
            let msg = format!("{item_id}:{exp}");
            let tag = hmac::sign(&self.hmac_key, msg.as_bytes());
            let sig = hex::encode(tag.as_ref());
            return format!("/api/v1/artwork/{enc_id}?exp={exp}&sig={sig}");
        }

        let src_str = src_norm.as_deref().unwrap_or("");
        let msg = if src_str.is_empty() {
            format!("{item_id}:{kind_eff}:{season}:{exp}")
        } else {
            format!("{item_id}:{kind_eff}:{season}:{src_str}:{exp}")
        };
        let tag = hmac::sign(&self.hmac_key, msg.as_bytes());
        let sig = hex::encode(tag.as_ref());

        let mut qs = format!("kind={kind_eff}");
        if season >= 0 {
            qs.push_str(&format!("&season={season}"));
        }
        if !src_str.is_empty() {
            let enc_src =
                percent_encoding::utf8_percent_encode(src_str, percent_encoding::NON_ALPHANUMERIC);
            qs.push_str(&format!("&source={enc_src}"));
        }
        format!("/api/v1/artwork/{enc_id}?{qs}&exp={exp}&sig={sig}")
    }

    pub fn verify_sig(&self, item_id: &str, exp: i64, sig_hex: &str) -> bool {
        self.verify_sig_full(item_id, "poster", -1, None, exp, sig_hex)
    }

    pub fn verify_sig_for(
        &self,
        item_id: &str,
        kind: &str,
        season: i32,
        exp: i64,
        sig_hex: &str,
    ) -> bool {
        self.verify_sig_full(item_id, kind, season, None, exp, sig_hex)
    }

    pub fn verify_sig_full(
        &self,
        item_id: &str,
        kind: &str,
        season: i32,
        source: Option<&str>,
        exp: i64,
        sig_hex: &str,
    ) -> bool {
        if Utc::now().timestamp() > exp {
            return false;
        }
        let Ok(sig_bytes) = hex::decode(sig_hex.trim()) else {
            return false;
        };
        let kind_norm = kind.trim().to_ascii_lowercase();
        let kind_eff = if kind_norm.is_empty() {
            "poster"
        } else {
            kind_norm.as_str()
        };
        let src_norm = source
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty());

        if let Some(src_str) = src_norm {
            let msg = format!("{item_id}:{kind_eff}:{season}:{src_str}:{exp}");
            return hmac::verify(&self.hmac_key, msg.as_bytes(), &sig_bytes).is_ok();
        }

        let msg = format!("{item_id}:{kind_eff}:{season}:{exp}");
        if hmac::verify(&self.hmac_key, msg.as_bytes(), &sig_bytes).is_ok() {
            return true;
        }
        if kind_eff == "poster" && season < 0 {
            let legacy_msg = format!("{item_id}:{exp}");
            return hmac::verify(&self.hmac_key, legacy_msg.as_bytes(), &sig_bytes).is_ok();
        }
        false
    }

    fn cache_paths_for(&self, cache_key: &str) -> (PathBuf, PathBuf) {
        use sha2::{Digest, Sha256};
        let mut hasher = Sha256::new();
        hasher.update(cache_key.as_bytes());
        let h = hex::encode(hasher.finalize());
        let data_path = self.dir.join(format!("{h}.img"));
        let meta_path = self.dir.join(format!("{h}.ct"));
        (data_path, meta_path)
    }

    pub fn read_cached(&self, cache_key: &str) -> Option<(Vec<u8>, String)> {
        let (data_path, meta_path) = self.cache_paths_for(cache_key);
        let bytes = std::fs::read(&data_path).ok()?;
        // Refresh mtime on cache hit (throttled to >1h age) so quota pruning behaves as LRU.
        if let Ok(meta) = std::fs::metadata(&data_path) {
            if let Ok(modified) = meta.modified() {
                let now = SystemTime::now();
                if now
                    .duration_since(modified)
                    .is_ok_and(|age| age > LRU_MTIME_REFRESH_AGE)
                {
                    if let Ok(file) = std::fs::OpenOptions::new().write(true).open(&data_path) {
                        let _ = file.set_modified(now);
                    }
                }
            }
        }
        let ct = std::fs::read_to_string(&meta_path)
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "image/jpeg".to_string());
        Some((bytes, ct))
    }

    pub fn remove_cached(&self, cache_key: &str) {
        let (data_path, meta_path) = self.cache_paths_for(cache_key);
        let _ = std::fs::remove_file(data_path);
        let _ = std::fs::remove_file(meta_path);
    }

    pub fn write_cached(&self, cache_key: &str, bytes: &[u8], content_type: &str) -> Result<()> {
        if bytes.len() > MAX_ARTWORK_BYTES {
            return Err(MonarrError::Parse("artwork exceeds cache limit".into()));
        }
        let (data_path, meta_path) = self.cache_paths_for(cache_key);
        let tmp_data = self.dir.join(format!(".tmp-{}.img", uuid::Uuid::new_v4()));
        let tmp_meta = self.dir.join(format!(".tmp-{}.ct", uuid::Uuid::new_v4()));
        std::fs::write(&tmp_data, bytes)?;
        std::fs::write(&tmp_meta, content_type.as_bytes())?;
        std::fs::rename(&tmp_data, &data_path)?;
        std::fs::rename(&tmp_meta, &meta_path)?;
        let written = bytes.len() as u64;
        let prev_writes = self.writes_since_prune.fetch_add(1, Ordering::Relaxed);
        let prev_bytes = self.bytes_since_prune.fetch_add(written, Ordering::Relaxed);
        let byte_thresh = (self.max_bytes / 16).clamp(1, 8 * 1024 * 1024);
        if prev_writes.saturating_add(1) >= 32 || prev_bytes.saturating_add(written) >= byte_thresh
        {
            let _ = self.prune_if_over_quota();
        }
        Ok(())
    }

    pub fn prune_if_over_quota(&self) -> Result<usize> {
        if self
            .prune_in_flight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Ok(0);
        }
        struct PruneGuard<'a>(&'a AtomicBool);
        impl Drop for PruneGuard<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }
        let _prune_guard = PruneGuard(&self.prune_in_flight);

        self.writes_since_prune.store(0, Ordering::Relaxed);
        self.bytes_since_prune.store(0, Ordering::Relaxed);
        let entries = std::fs::read_dir(&self.dir)?;
        let mut files: Vec<(PathBuf, u64, SystemTime)> = Vec::new();
        let mut total_bytes: u64 = 0;

        for ent in entries.flatten() {
            let path = ent.path();
            let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
                continue;
            };
            if ext != "img" {
                continue;
            }
            if let Ok(meta) = ent.metadata() {
                let sz = meta.len();
                let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
                total_bytes = total_bytes.saturating_add(sz);
                files.push((path, sz, mtime));
            }
        }

        if total_bytes <= self.max_bytes {
            return Ok(0);
        }

        // Oldest mtime first (LRU approximation without extra index DB).
        files.sort_by_key(|(_, _, mtime)| *mtime);
        let mut removed = 0usize;
        for (img_path, sz, _) in files {
            if total_bytes <= self.max_bytes {
                break;
            }
            let ct_path = img_path.with_extension("ct");
            let _ = std::fs::remove_file(&img_path);
            let _ = std::fs::remove_file(&ct_path);
            total_bytes = total_bytes.saturating_sub(sz);
            removed += 1;
        }
        Ok(removed)
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub async fn read_cached_async(&self, cache_key: &str) -> Option<(Vec<u8>, String)> {
        let this = self.clone();
        let key = cache_key.to_string();
        tokio::task::spawn_blocking(move || this.read_cached(&key))
            .await
            .ok()
            .flatten()
    }

    pub async fn write_cached_async(
        &self,
        cache_key: &str,
        bytes: Vec<u8>,
        content_type: String,
    ) -> Result<()> {
        let this = self.clone();
        let key = cache_key.to_string();
        tokio::task::spawn_blocking(move || this.write_cached(&key, &bytes, &content_type))
            .await
            .map_err(|e| MonarrError::Storage(format!("artwork write task failed: {e}")))?
    }

    pub async fn prune_if_over_quota_async(&self) -> Result<usize> {
        let this = self.clone();
        tokio::task::spawn_blocking(move || this.prune_if_over_quota())
            .await
            .map_err(|e| MonarrError::Storage(format!("artwork prune task failed: {e}")))?
    }

    /// Fetch from disk cache or upstream fetcher closure with single-flight coalescing,
    /// concurrency cap, magic-byte validation, and atomic cache write.
    pub async fn get_or_fetch<F, Fut>(
        &self,
        cache_key: &str,
        fetcher: F,
    ) -> Result<(Vec<u8>, String)>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<(Vec<u8>, String)>>,
    {
        if let Some(hit) = self.read_cached_async(cache_key).await {
            return Ok(hit);
        }

        let mut fetcher_opt = Some(fetcher);
        loop {
            let (notify, is_leader) = {
                let mut guard = self.in_flight.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(existing) = guard.get(cache_key) {
                    (existing.clone(), false)
                } else {
                    let n = Arc::new(Notify::new());
                    guard.insert(cache_key.to_string(), n.clone());
                    (n, true)
                }
            };

            if !is_leader {
                let notified = notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                let still_in_flight = {
                    let guard = self.in_flight.lock().unwrap_or_else(|e| e.into_inner());
                    guard
                        .get(cache_key)
                        .is_some_and(|cur| Arc::ptr_eq(cur, &notify))
                };
                if still_in_flight {
                    notified.await;
                }
                if let Some(hit) = self.read_cached_async(cache_key).await {
                    return Ok(hit);
                }
                if fetcher_opt.is_none() {
                    return Err(MonarrError::Network(
                        "concurrent artwork fetch did not populate cache".into(),
                    ));
                }
                continue;
            }

            // Guard ensures `cache_key` is removed and waiters are woken even if this future
            // is cancelled/dropped mid-flight.
            let _inflight_guard = InFlightGuard {
                in_flight: Arc::clone(&self.in_flight),
                key: cache_key.to_string(),
                notify: Arc::clone(&notify),
            };

            let Some(run_fn) = fetcher_opt.take() else {
                return Err(MonarrError::Internal(
                    "artwork fetcher missing on leader".into(),
                ));
            };

            let _permit = self
                .fetch_sem
                .acquire()
                .await
                .map_err(|_| MonarrError::Internal("artwork semaphore closed".into()))?;
            let (bytes, fetched_ct) = run_fn().await?;
            let verified_ct = validate_image_magic(&bytes)
                .map(ToOwned::to_owned)
                .ok_or_else(|| {
                    MonarrError::Parse(format!(
                        "upstream artwork rejected by image magic check (reported '{fetched_ct}')"
                    ))
                })?;
            let this = self.clone();
            let key = cache_key.to_string();
            let ct = verified_ct.clone();
            let bytes = tokio::task::spawn_blocking(move || {
                if let Err(err) = this.write_cached(&key, &bytes, &ct) {
                    tracing::warn!(cache_key = %key, error = %err, "failed to write artwork cache");
                }
                bytes
            })
            .await
            .map_err(|e| MonarrError::Internal(format!("artwork write task failed: {e}")))?;

            return Ok((bytes, verified_ct));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn prunes_oldest_entries_when_over_quota() {
        let dir = tempdir().unwrap();
        let mut store = ArtworkStore::new(dir.path().to_path_buf(), 4, b"secret-key").unwrap();
        store.set_max_bytes_for_test(200);

        store.write_cached("k1", &[1u8; 100], "image/jpeg").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        store.write_cached("k2", &[2u8; 100], "image/jpeg").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        store.write_cached("k3", &[3u8; 100], "image/jpeg").unwrap();

        assert!(store.read_cached("k1").is_none());
        assert!(store.read_cached("k2").is_some());
        assert!(store.read_cached("k3").is_some());
    }

    #[test]
    fn signs_verifies_kinds_and_legacy_urls() {
        let dir = tempdir().unwrap();
        let store = ArtworkStore::new(dir.path().to_path_buf(), 4, b"secret-key").unwrap();
        let exp = Utc::now().timestamp() + 3600;

        let url_poster = store.sign_url_for_with_exp("mov:1", "poster", -1, exp);
        let sig_poster = url_poster.split("sig=").nth(1).unwrap();
        assert!(store.verify_sig_for("mov:1", "poster", -1, exp, sig_poster));
        assert!(!store.verify_sig_for("mov:1", "fanart", -1, exp, sig_poster));

        let url_fanart = store.sign_url_for_with_exp("mov:1", "fanart", -1, exp);
        let sig_fanart = url_fanart.split("sig=").nth(1).unwrap();
        assert!(store.verify_sig_for("mov:1", "fanart", -1, exp, sig_fanart));

        let url_legacy = store.sign_url_with_exp("mov:1", exp);
        let sig_legacy = url_legacy.split("sig=").nth(1).unwrap();
        assert!(store.verify_sig("mov:1", exp, sig_legacy));
    }

    #[test]
    fn validates_magic_bytes_and_ssrf_allowlist() {
        assert_eq!(
            validate_image_magic(&[0xFF, 0xD8, 0xFF, 0xE0, 0x00]),
            Some("image/jpeg")
        );
        assert_eq!(
            validate_image_magic(&[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00]),
            Some("image/png")
        );
        assert_eq!(validate_image_magic(b"<html>nope</html>"), None);

        assert!(validate_allowed_upstream_artwork_url(
            "https://image.tmdb.org/t/p/w342/abc.jpg",
            None
        )
        .is_ok());
        assert!(
            validate_allowed_upstream_artwork_url("http://169.254.169.254/latest", None).is_err()
        );
        assert!(
            validate_allowed_upstream_artwork_url("https://evil.example/img.jpg", None).is_err()
        );
        assert!(validate_allowed_upstream_artwork_url(
            "http://127.0.0.1:32400/library/metadata/1/thumb",
            Some("http://127.0.0.1:32400")
        )
        .is_ok());
    }

    #[test]
    fn detects_and_validates_sidecar_artwork() {
        let dir = tempdir().unwrap();
        let poster = dir.path().join("poster.jpg");
        let fanart = dir.path().join("backdrop.png");
        std::fs::write(&poster, [0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10]).unwrap();
        std::fs::write(
            &fanart,
            [0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00],
        )
        .unwrap();
        assert_eq!(
            detect_sidecar_artwork(dir.path(), "poster"),
            Some(poster.clone())
        );
        assert_eq!(
            detect_sidecar_artwork(dir.path(), "fanart"),
            Some(fanart.clone())
        );
        let (_, ct) = read_sidecar_bytes(&poster).unwrap();
        assert_eq!(ct, "image/jpeg");
    }

    #[tokio::test]
    async fn get_or_fetch_cleans_up_inflight_when_leader_cancelled() {
        let dir = tempdir().unwrap();
        let store = ArtworkStore::new(dir.path().to_path_buf(), 4, b"secret-key").unwrap();
        let started = Arc::new(tokio::sync::Notify::new());
        let gate = Arc::new(tokio::sync::Notify::new());

        let s1 = store.clone();
        let started1 = Arc::clone(&started);
        let gate1 = Arc::clone(&gate);
        let leader = tokio::spawn(async move {
            s1.get_or_fetch("cancelled-key", || async move {
                started1.notify_one();
                gate1.notified().await;
                Ok((vec![0xFF, 0xD8, 0xFF, 0xE0], "image/jpeg".to_string()))
            })
            .await
        });

        started.notified().await;

        let s2 = store.clone();
        let follower = tokio::spawn(async move {
            s2.get_or_fetch("cancelled-key", || async move {
                Ok((vec![0xFF, 0xD8, 0xFF, 0xE1], "image/jpeg".to_string()))
            })
            .await
        });

        // Give follower a moment to register on the in-flight Notify, then cancel the leader.
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        leader.abort();

        let (bytes, ct) = tokio::time::timeout(std::time::Duration::from_secs(2), follower)
            .await
            .expect("follower must not deadlock after leader cancellation")
            .unwrap()
            .unwrap();
        assert_eq!(ct, "image/jpeg");
        assert_eq!(bytes, vec![0xFF, 0xD8, 0xFF, 0xE1]);
        assert!(store
            .in_flight
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty());
    }

    #[test]
    fn write_cached_throttles_prune_until_threshold() {
        let dir = tempdir().unwrap();
        let mut store = ArtworkStore::new(dir.path().to_path_buf(), 4, b"secret-key").unwrap();
        store.set_max_bytes_for_test(1600);
        // Byte threshold is 1600 / 16 = 100 bytes.
        // Pre-seed k0 directly on disk so only throttled pruning can evict it.
        store
            .write_cached("k0", &[1u8; 1550], "image/jpeg")
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));

        // 40-byte write stays below both 32 writes and 100-byte threshold: prune should NOT run yet.
        store.write_cached("k1", &[2u8; 40], "image/jpeg").unwrap();
        assert!(store.read_cached("k0").is_some());

        // Another 70-byte write crosses 110 >= 100 bytes: prune triggers and evicts k0.
        std::thread::sleep(std::time::Duration::from_millis(20));
        store.write_cached("k2", &[3u8; 70], "image/jpeg").unwrap();
        assert!(store.read_cached("k0").is_none());
        assert!(store.read_cached("k1").is_some());
        assert!(store.read_cached("k2").is_some());
    }

    #[tokio::test]
    async fn accepts_artwork_over_2_mib_and_rejects_over_10_mib() {
        assert_eq!(MAX_ARTWORK_BYTES, 10 * 1024 * 1024);

        let dir = tempdir().unwrap();
        let store = ArtworkStore::new(dir.path().to_path_buf(), 32, b"secret-key").unwrap();

        // 2.5 MiB valid JPEG should pass magic check, sidecar read, cache write, and get_or_fetch.
        let mut big_ok = vec![0u8; 2_600_000];
        big_ok[0..4].copy_from_slice(&[0xFF, 0xD8, 0xFF, 0xE0]);
        assert_eq!(validate_image_magic(&big_ok), Some("image/jpeg"));

        let sidecar_path = dir.path().join("poster.jpg");
        std::fs::write(&sidecar_path, &big_ok).unwrap();
        let (sidecar_bytes, sidecar_ct) = read_sidecar_bytes(&sidecar_path).unwrap();
        assert_eq!(sidecar_bytes.len(), big_ok.len());
        assert_eq!(sidecar_ct, "image/jpeg");

        let expected = big_ok.clone();
        let (fetched, ct) = store
            .get_or_fetch("big-2_5mib", || async move {
                Ok((expected, "image/jpeg".to_string()))
            })
            .await
            .unwrap();
        assert_eq!(fetched.len(), big_ok.len());
        assert_eq!(ct, "image/jpeg");
        assert_eq!(
            store.read_cached("big-2_5mib").unwrap().0.len(),
            big_ok.len()
        );

        // > 10 MiB must be rejected across validation, sidecar, cache write, and get_or_fetch.
        let mut too_big = vec![0u8; MAX_ARTWORK_BYTES + 1];
        too_big[0..4].copy_from_slice(&[0xFF, 0xD8, 0xFF, 0xE0]);
        assert_eq!(validate_image_magic(&too_big), None);
        assert!(store
            .write_cached("too-big", &too_big, "image/jpeg")
            .is_err());

        let big_sidecar = dir.path().join("fanart.jpg");
        std::fs::write(&big_sidecar, &too_big).unwrap();
        assert!(read_sidecar_bytes(&big_sidecar).is_err());

        let err = store
            .get_or_fetch("too-big-fetch", || async move {
                Ok((too_big, "image/jpeg".to_string()))
            })
            .await
            .unwrap_err();
        assert!(err.to_string().contains("magic check"));
    }

    #[test]
    fn read_cached_refreshes_stale_mtime_for_lru_pruning() {
        let dir = tempdir().unwrap();
        let mut store = ArtworkStore::new(dir.path().to_path_buf(), 4, b"secret-key").unwrap();
        store.set_max_bytes_for_test(200);

        store.write_cached("k1", &[1u8; 100], "image/jpeg").unwrap();
        store.write_cached("k2", &[2u8; 100], "image/jpeg").unwrap();

        // Age k1 > 1h and k2 by 30m so k1 starts older than k2.
        let now = SystemTime::now();
        let old_k1 = now - Duration::from_secs(7200);
        let old_k2 = now - Duration::from_secs(1800);
        let (k1_path, _) = store.cache_paths_for("k1");
        let (k2_path, _) = store.cache_paths_for("k2");
        std::fs::OpenOptions::new()
            .write(true)
            .open(&k1_path)
            .unwrap()
            .set_modified(old_k1)
            .unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&k2_path)
            .unwrap()
            .set_modified(old_k2)
            .unwrap();

        // Reading k2 (<1h old) must NOT churn its mtime.
        assert!(store.read_cached("k2").is_some());
        let k2_mtime_after = std::fs::metadata(&k2_path).unwrap().modified().unwrap();
        assert!(
            k2_mtime_after.duration_since(old_k2).unwrap_or_default() < Duration::from_secs(5),
            "fresh entry mtime should not be rewritten on hit"
        );

        // Reading k1 (>1h old) MUST refresh its mtime to ~now.
        assert!(store.read_cached("k1").is_some());
        let k1_mtime_after = std::fs::metadata(&k1_path).unwrap().modified().unwrap();
        assert!(
            now.elapsed().unwrap_or_default() < Duration::from_secs(10) && k1_mtime_after > old_k2,
            "stale entry mtime should be refreshed on hit"
        );

        // Inserting k3 triggers prune (300 > 200): k2 (now oldest) is evicted, k1 survives.
        store.write_cached("k3", &[3u8; 100], "image/jpeg").unwrap();
        store.prune_if_over_quota().unwrap();
        assert!(
            store.read_cached("k1").is_some(),
            "hot k1 must survive LRU prune"
        );
        assert!(
            store.read_cached("k2").is_none(),
            "untouched k2 must be evicted"
        );
        assert!(store.read_cached("k3").is_some());
    }

    #[test]
    fn extra_allowed_origin_rejects_non_http_schemes() {
        assert!(
            validate_allowed_upstream_artwork_url("file:///etc/passwd", Some("file:///")).is_err()
        );
        assert!(validate_allowed_upstream_artwork_url(
            "ftp://plex.local/poster.jpg",
            Some("ftp://plex.local")
        )
        .is_err());
        assert!(validate_allowed_upstream_artwork_url(
            "http://192.168.1.10:32400/library/metadata/1/thumb",
            Some("http://192.168.1.10:32400")
        )
        .is_ok());
        // Without extra_allowed_origin, allowlisted hosts still require https://.
        assert!(validate_allowed_upstream_artwork_url(
            "http://image.tmdb.org/t/p/original/abc.jpg",
            None
        )
        .is_err());
    }

    #[cfg(unix)]
    #[test]
    fn sidecar_helpers_reject_symlinks_and_fifos() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let real_img = outside.path().join("secret.jpg");
        let jpeg = b"\xff\xd8\xff\xe0\x00\x10JFIF\x00\x01\x01\x00\x00\x01\x00\x01\x00\x00\xff\xd9";
        std::fs::write(&real_img, jpeg).unwrap();

        let sym_poster = dir.path().join("poster.jpg");
        std::os::unix::fs::symlink(&real_img, &sym_poster).unwrap();
        assert!(detect_sidecar_artwork(dir.path(), "poster").is_none());
        assert!(matches!(
            read_sidecar_bytes(&sym_poster),
            Err(MonarrError::Policy(_))
        ));
        assert!(matches!(
            write_sidecar_atomic(dir.path(), "poster", jpeg, "image/jpeg"),
            Err(MonarrError::Policy(_))
        ));
        std::fs::remove_file(&sym_poster).unwrap();

        let fifo_path = dir.path().join("poster.jpg");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo_path)
            .status()
            .unwrap();
        assert!(status.success(), "mkfifo failed");
        assert!(detect_sidecar_artwork(dir.path(), "poster").is_none());
        assert!(matches!(
            read_sidecar_bytes(&fifo_path),
            Err(MonarrError::Policy(_))
        ));
    }
}
