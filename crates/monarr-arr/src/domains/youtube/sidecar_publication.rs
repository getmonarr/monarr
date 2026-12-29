use chrono::Utc;
use monarr_core::{MonarrError, Result};
use monarr_db::{
    rusqlite::{params, Connection, OptionalExtension},
    Database,
};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use uuid::Uuid;

const MAX_SIDECAR_SUBTITLE_BYTES: usize = 16 * 1024 * 1024;
const SIDECAR_PROVIDER: &str = "youtube_sidecar";

const SUPPORTED_ISO_639_1: &[&str] = &[
    "aa", "ab", "ae", "af", "ak", "am", "an", "ar", "as", "av", "ay", "az", "ba", "be", "bg", "bh",
    "bi", "bm", "bn", "bo", "br", "bs", "ca", "ce", "ch", "co", "cr", "cs", "cu", "cv", "cy", "da",
    "de", "dv", "dz", "ee", "el", "en", "eo", "es", "et", "eu", "fa", "ff", "fi", "fj", "fo", "fr",
    "fy", "ga", "gd", "gl", "gn", "gu", "gv", "ha", "he", "hi", "ho", "hr", "ht", "hu", "hy", "hz",
    "ia", "id", "ie", "ig", "ii", "ik", "io", "is", "it", "iu", "ja", "jv", "ka", "kg", "ki", "kj",
    "kk", "kl", "km", "kn", "ko", "kr", "ks", "ku", "kv", "kw", "ky", "la", "lb", "lg", "li", "ln",
    "lo", "lt", "lu", "lv", "mg", "mh", "mi", "mk", "ml", "mn", "mr", "ms", "mt", "my", "na", "nb",
    "nd", "ne", "ng", "nl", "nn", "no", "nr", "nv", "ny", "oc", "oj", "om", "or", "os", "pa", "pi",
    "pl", "ps", "pt", "qu", "rm", "rn", "ro", "ru", "rw", "sa", "sc", "sd", "se", "sg", "si", "sk",
    "sl", "sm", "sn", "so", "sq", "sr", "ss", "st", "su", "sv", "sw", "ta", "te", "tg", "th", "ti",
    "tk", "tl", "tn", "to", "tr", "ts", "tt", "tw", "ty", "ug", "uk", "ur", "uz", "ve", "vi", "vo",
    "wa", "wo", "xh", "yi", "yo", "za", "zh", "zu",
];

#[derive(Debug, Clone)]
pub(crate) struct PlannedSidecar {
    pub(crate) dest_path: PathBuf,
    pub(crate) language: String,
    pub(crate) format: String,
    pub(crate) bytes: Arc<[u8]>,
    pub(crate) sha256_hex: String,
    pub(crate) size_bytes: u64,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct SidecarPublicationPlan {
    pub(crate) entries: Vec<PlannedSidecar>,
}

#[derive(Debug, Clone)]
pub(crate) struct PublishedSidecar {
    pub(crate) dest_path: PathBuf,
    pub(crate) language: String,
    pub(crate) format: String,
    pub(crate) size_bytes: u64,
    pub(crate) sha256_hex: String,
    pub(crate) newly_created: bool,
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

#[cfg(unix)]
fn file_dev_ino(meta: &fs::Metadata) -> (u64, u64) {
    use std::os::unix::fs::MetadataExt;
    (meta.dev(), meta.ino())
}

#[cfg(not(unix))]
fn file_dev_ino(_meta: &fs::Metadata) -> (u64, u64) {
    (0, 0)
}

#[cfg(unix)]
fn unix_nofollow_nonblock_flags() -> i32 {
    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    ))]
    {
        // O_NONBLOCK | O_NOFOLLOW
        0x0004 | 0x0100
    }
    #[cfg(all(
        target_os = "linux",
        any(
            target_arch = "aarch64",
            target_arch = "arm",
            target_arch = "powerpc",
            target_arch = "powerpc64"
        )
    ))]
    {
        // O_NONBLOCK | O_NOFOLLOW
        0o4000 | 0o100000
    }
    #[cfg(all(
        target_os = "linux",
        not(any(
            target_arch = "aarch64",
            target_arch = "arm",
            target_arch = "powerpc",
            target_arch = "powerpc64"
        ))
    ))]
    {
        // O_NONBLOCK | O_NOFOLLOW
        0o4000 | 0o400000
    }
    #[cfg(not(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly",
        target_os = "linux"
    )))]
    {
        0
    }
}

fn ensure_real_dir(path: &Path, label: &str) -> Result<()> {
    if path.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(MonarrError::Policy(format!(
            "{label} cannot contain parent traversal ('..')"
        )));
    }
    // Check leaf and every ancestor up to platform symlink roots (e.g. /var -> /private/var on macOS).
    let mut cur = path;
    loop {
        let meta = fs::symlink_metadata(cur).map_err(|e| {
            MonarrError::Storage(format!("{label} '{}' unavailable: {e}", cur.display()))
        })?;
        if meta.file_type().is_symlink() {
            #[cfg(target_os = "macos")]
            if matches!(cur.to_str(), Some("/var" | "/tmp" | "/etc")) {
                break;
            }
            return Err(MonarrError::Policy(format!(
                "{label} '{}' must be a real directory (not a symlink)",
                cur.display()
            )));
        }
        if !meta.file_type().is_dir() {
            return Err(MonarrError::Policy(format!(
                "{label} '{}' must be a real directory (not a symlink)",
                cur.display()
            )));
        }
        match cur.parent() {
            Some(p) if !p.as_os_str().is_empty() && p != cur => cur = p,
            _ => break,
        }
    }
    Ok(())
}

fn read_regular_file_no_symlink(path: &Path, label: &str) -> Result<Vec<u8>> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        ensure_real_dir(parent, label)?;
    }
    let lmeta = fs::symlink_metadata(path).map_err(|e| {
        MonarrError::Storage(format!("{label} '{}' unavailable: {e}", path.display()))
    })?;
    if lmeta.file_type().is_symlink() {
        return Err(MonarrError::Policy(format!(
            "{label} '{}' cannot be a symlink",
            path.display()
        )));
    }
    if !lmeta.file_type().is_file() {
        return Err(MonarrError::Policy(format!(
            "{label} '{}' must be a regular file",
            path.display()
        )));
    }
    if lmeta.len() > MAX_SIDECAR_SUBTITLE_BYTES as u64 {
        return Err(MonarrError::Policy(format!(
            "{label} '{}' exceeds max sidecar size ({} bytes)",
            path.display(),
            MAX_SIDECAR_SUBTITLE_BYTES
        )));
    }

    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(unix_nofollow_nonblock_flags());
    }
    let file = opts.open(path).map_err(|e| {
        MonarrError::Storage(format!("failed opening {label} '{}': {e}", path.display()))
    })?;
    let fmeta = file.metadata().map_err(|e| {
        MonarrError::Storage(format!(
            "failed inspecting {label} '{}': {e}",
            path.display()
        ))
    })?;
    if !fmeta.file_type().is_file() || file_dev_ino(&lmeta) != file_dev_ino(&fmeta) {
        return Err(MonarrError::Policy(format!(
            "{label} '{}' changed or is not a regular file",
            path.display()
        )));
    }

    let mut buf = Vec::with_capacity((lmeta.len() as usize).min(64 * 1024));
    file.take((MAX_SIDECAR_SUBTITLE_BYTES + 1) as u64)
        .read_to_end(&mut buf)
        .map_err(|e| {
            MonarrError::Storage(format!("failed reading {label} '{}': {e}", path.display()))
        })?;
    if buf.len() > MAX_SIDECAR_SUBTITLE_BYTES {
        return Err(MonarrError::Policy(format!(
            "{label} '{}' exceeds max sidecar size ({} bytes)",
            path.display(),
            MAX_SIDECAR_SUBTITLE_BYTES
        )));
    }
    Ok(buf)
}

fn is_supported_language_tag(raw: &str) -> Option<String> {
    let norm = raw.trim().to_ascii_lowercase();
    if norm.is_empty() {
        return None;
    }
    let mut parts = norm.split('-');
    let base = parts.next()?;
    let region_or_script = parts.next();
    if parts.next().is_some() {
        return None;
    }
    if SUPPORTED_ISO_639_1.binary_search(&base).is_err() {
        return None;
    }
    if let Some(sub) = region_or_script {
        let valid_region = sub.len() == 2 && sub.bytes().all(|b| b.is_ascii_lowercase());
        let valid_m49 = sub.len() == 3 && sub.bytes().all(|b| b.is_ascii_digit());
        let valid_script = sub.len() == 4 && sub.bytes().all(|b| b.is_ascii_lowercase());
        if !valid_region && !valid_m49 && !valid_script {
            return None;
        }
    }
    Some(norm)
}

pub(super) async fn stage_captions(
    id: &str,
    languages: &[String],
    staging: &Path,
    cancel: &tokio_util::sync::CancellationToken,
    watch: Option<&serde_json::Value>,
    embed: bool,
) -> Result<Vec<monarr_probe::publish::Captions>> {
    use tokio::io::AsyncWriteExt;
    if !super::is_valid_youtube_video_id(id) || languages.is_empty() || languages.len() > 16 {
        return Err(MonarrError::Policy(
            "Select a video and 1 to 16 subtitle languages.".into(),
        ));
    }
    let mut captions = Vec::new();
    let (client, tracks) =
        match watch.and_then(|player| monarr_kernel::youtube::tracks_from_player(id, player)) {
            Some(tracks) => (
                reqwest::Client::builder()
                    .redirect(reqwest::redirect::Policy::none())
                    .timeout(std::time::Duration::from_secs(20))
                    .build()
                    .map_err(|_| MonarrError::Network("Caption client unavailable".into()))?,
                tracks,
            ),
            None => monarr_kernel::youtube::native_tracks(id)
                .await
                .ok_or_else(|| MonarrError::Network("No readable caption tracks".into()))?,
        };
    let mut seen = HashSet::new();
    for requested in languages {
        let language = is_supported_language_tag(requested)
            .ok_or_else(|| MonarrError::Policy("Unsupported subtitle language.".into()))?;
        if !seen.insert(language.clone()) {
            continue;
        }
        let bytes = tokio::select! {
            _ = cancel.cancelled() => return Err(MonarrError::Policy("Caption download cancelled.".into())),
            body = monarr_kernel::youtube::read_caption(&client,&tracks,&language,false) =>
                body.ok_or_else(|| MonarrError::Network(format!("No readable {language} creator captions.")))?,
        };
        if embed {
            let code = super::wanted::audio_codes(language.split('-').next().unwrap_or_default())
                .and_then(|codes| codes.split(':').next_back())
                .and_then(|iso| iso.as_bytes().try_into().ok())
                .ok_or_else(|| MonarrError::Policy("Unknown caption language".into()))?;
            captions.push(monarr_probe::publish::Captions {
                language: code,
                webvtt: String::from_utf8(bytes)
                    .map_err(|_| MonarrError::Parse("Invalid caption encoding".into()))?,
            });
            continue;
        }
        let mut file =
            tokio::fs::File::create_new(staging.join(format!("{id}.{language}.vtt"))).await?;
        file.write_all(&bytes).await?;
        file.flush().await?;
    }
    Ok(captions)
}

fn parse_exact_sidecar_language(path: &Path) -> Result<(String, String)> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .ok_or_else(|| {
            MonarrError::Policy(format!(
                "sidecar subtitle '{}' is missing extension",
                path.display()
            ))
        })?;
    if ext != "srt" && ext != "vtt" {
        return Err(MonarrError::Policy(format!(
            "unsupported sidecar subtitle format '.{ext}'"
        )));
    }

    let stem = path.file_stem().and_then(|s| s.to_str()).ok_or_else(|| {
        MonarrError::Policy(format!(
            "sidecar subtitle '{}' has non-UTF-8 filename",
            path.display()
        ))
    })?;
    let (base, raw_lang) = stem.rsplit_once('.').ok_or_else(|| {
        MonarrError::Policy(format!(
            "sidecar subtitle '{}' is missing explicit language suffix",
            path.display()
        ))
    })?;
    if base.trim().is_empty() {
        return Err(MonarrError::Policy(format!(
            "sidecar subtitle '{}' has empty base stem",
            path.display()
        )));
    }
    let lang = is_supported_language_tag(raw_lang).ok_or_else(|| {
        MonarrError::Policy(format!(
            "sidecar subtitle '{}' has unsupported language suffix '{raw_lang}'",
            path.display()
        ))
    })?;
    Ok((lang, ext))
}

fn validate_sidecar_bytes(bytes: &[u8], format: &str, path: &Path) -> Result<()> {
    if bytes.is_empty() {
        return Err(MonarrError::Policy(format!(
            "sidecar subtitle '{}' is empty",
            path.display()
        )));
    }
    if bytes.len() > MAX_SIDECAR_SUBTITLE_BYTES {
        return Err(MonarrError::Policy(format!(
            "sidecar subtitle '{}' exceeds max size",
            path.display()
        )));
    }
    if bytes.contains(&0) {
        return Err(MonarrError::Policy(format!(
            "sidecar subtitle '{}' contains null bytes",
            path.display()
        )));
    }
    let text = std::str::from_utf8(bytes).map_err(|_| {
        MonarrError::Policy(format!(
            "sidecar subtitle '{}' is not valid UTF-8",
            path.display()
        ))
    })?;
    if text
        .bytes()
        .any(|b| (b < 0x20 && !matches!(b, b'\n' | b'\r' | b'\t')) || b == 0x7F)
    {
        return Err(MonarrError::Policy(format!(
            "sidecar subtitle '{}' contains disallowed control bytes",
            path.display()
        )));
    }
    let stripped = text.trim_start_matches('\u{feff}');
    let lower = stripped.to_ascii_lowercase();
    if lower.contains("<script") {
        return Err(MonarrError::Policy(format!(
            "sidecar subtitle '{}' contains disallowed script content",
            path.display()
        )));
    }
    match format {
        "vtt" => {
            let after_header = stripped.strip_prefix("WEBVTT").ok_or_else(|| {
                MonarrError::Policy(format!(
                    "sidecar VTT '{}' is missing WEBVTT header",
                    path.display()
                ))
            })?;
            let valid_boundary =
                after_header.is_empty() || after_header.starts_with([' ', '\t', '\r', '\n']);
            if !valid_boundary {
                return Err(MonarrError::Policy(format!(
                    "sidecar VTT '{}' has malformed WEBVTT header",
                    path.display()
                )));
            }
        }
        "srt" => {
            if lower.starts_with("<!doctype") || lower.starts_with("<html") {
                return Err(MonarrError::Policy(format!(
                    "sidecar SRT '{}' contains HTML instead of subtitles",
                    path.display()
                )));
            }
            if !stripped.contains("-->") {
                return Err(MonarrError::Policy(format!(
                    "sidecar SRT '{}' is missing cue timing markers",
                    path.display()
                )));
            }
        }
        _ => {
            return Err(MonarrError::Policy(format!(
                "unsupported sidecar format '{format}'"
            )));
        }
    }
    Ok(())
}

/// Discover and validate all staged `.srt`/`.vtt` sidecar subtitles before any publication.
pub(crate) async fn plan_sidecar_publication(
    db: &Database,
    staging_dir: &Path,
    dest_video_path: &Path,
    catalog_item_id: &str,
    required_languages: &[String],
    require_sidecars: bool,
) -> Result<SidecarPublicationPlan> {
    let staging_owned = staging_dir.to_path_buf();
    let dest_video_owned = dest_video_path.to_path_buf();
    let required_owned: Vec<String> = required_languages.to_vec();

    let plan = tokio::task::spawn_blocking(move || {
        build_sidecar_plan_sync(
            &staging_owned,
            &dest_video_owned,
            &required_owned,
            require_sidecars,
        )
    })
    .await
    .map_err(|e| MonarrError::Internal(format!("sidecar validation task failed: {e}")))??;

    verify_destination_conflicts_and_ownership(db, catalog_item_id, &plan).await?;
    Ok(plan)
}

fn build_sidecar_plan_sync(
    staging_dir: &Path,
    dest_video_path: &Path,
    required_languages: &[String],
    require_sidecars: bool,
) -> Result<SidecarPublicationPlan> {
    ensure_real_dir(staging_dir, "sidecar staging_dir")?;
    let dest_dir = dest_video_path.parent().ok_or_else(|| {
        MonarrError::Policy("destination video path has no parent directory".into())
    })?;
    ensure_real_dir(dest_dir, "sidecar dest_dir")?;

    let dest_stem = dest_video_path
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| {
            MonarrError::Policy("destination video path has invalid file stem".into())
        })?;

    let mut raw_entries: Vec<PathBuf> = fs::read_dir(staging_dir)
        .map_err(|e| MonarrError::Storage(format!("failed reading staging dir: {e}")))?
        .filter_map(|res| res.ok().map(|e| e.path()))
        .collect();
    raw_entries.sort();

    let mut planned = Vec::new();
    let mut seen_langs = HashSet::new();

    for path in raw_entries {
        let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
            continue;
        };
        let ext_low = ext.to_ascii_lowercase();
        if ext_low != "srt" && ext_low != "vtt" {
            continue;
        }

        let bytes = read_regular_file_no_symlink(&path, "staged sidecar")?;
        let (lang, format) = parse_exact_sidecar_language(&path)?;
        validate_sidecar_bytes(&bytes, &format, &path)?;

        if !seen_langs.insert(lang.clone()) {
            return Err(MonarrError::Policy(format!(
                "duplicate sidecar subtitle language '{lang}' in staging"
            )));
        }

        let dest_name = format!("{dest_stem}.{lang}.{format}");
        let dest_path = dest_dir.join(&dest_name);
        if dest_path.parent() != Some(dest_dir)
            || dest_path
                .components()
                .any(|c| matches!(c, Component::ParentDir))
            || dest_path == dest_video_path
        {
            return Err(MonarrError::Policy(format!(
                "unsafe sidecar destination path '{}'",
                dest_path.display()
            )));
        }

        let digest = sha256_hex(&bytes);
        let size_bytes = bytes.len() as u64;
        planned.push(PlannedSidecar {
            dest_path,
            language: lang,
            format,
            bytes: Arc::from(bytes),
            sha256_hex: digest,
            size_bytes,
        });
    }

    if require_sidecars {
        if required_languages.is_empty() {
            if planned.is_empty() {
                return Err(MonarrError::Storage(
                    "required sidecar subtitles were not produced in staging".into(),
                ));
            }
        } else {
            for req in required_languages {
                let norm = is_supported_language_tag(req).ok_or_else(|| {
                    MonarrError::Policy(format!("unsupported required subtitle language '{req}'"))
                })?;
                if !seen_langs.contains(&norm) {
                    return Err(MonarrError::Storage(format!(
                        "missing required sidecar subtitle for language '{norm}'"
                    )));
                }
            }
        }
    }

    planned.sort_by(|a, b| a.language.cmp(&b.language).then(a.format.cmp(&b.format)));
    Ok(SidecarPublicationPlan { entries: planned })
}

async fn verify_destination_conflicts_and_ownership(
    db: &Database,
    catalog_item_id: &str,
    plan: &SidecarPublicationPlan,
) -> Result<()> {
    if plan.entries.is_empty() {
        return Ok(());
    }

    let checks: Vec<(PathBuf, String)> = plan
        .entries
        .iter()
        .map(|e| (e.dest_path.clone(), e.sha256_hex.clone()))
        .collect();
    let cat_id = catalog_item_id.to_string();

    db.with_conn(move |conn| {
        for (dest_path, expected_sha) in &checks {
            let path_str = dest_path.to_string_lossy().to_string();
            let existing: Option<(String, Option<String>)> = conn
                .query_row(
                    "SELECT catalog_item_id, sha256 FROM subtitle_tracks WHERE path = ?1",
                    params![path_str],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()
                .map_err(|e| MonarrError::Database(e.to_string()))?;

            if let Some((owner_item, owner_sha)) = existing {
                if owner_item != cat_id {
                    return Err(MonarrError::Policy(format!(
                        "sidecar destination '{}' is owned by another catalog item",
                        dest_path.display()
                    )));
                }
                if owner_sha.as_deref() != Some(expected_sha.as_str()) {
                    return Err(MonarrError::Policy(format!(
                        "sidecar destination '{}' has conflicting recorded digest",
                        dest_path.display()
                    )));
                }
            }
        }
        Ok(())
    })
    .await?;

    let disk_checks: Vec<(PathBuf, String)> = plan
        .entries
        .iter()
        .map(|e| (e.dest_path.clone(), e.sha256_hex.clone()))
        .collect();
    tokio::task::spawn_blocking(move || {
        for (dest_path, expected_sha) in &disk_checks {
            match fs::symlink_metadata(dest_path) {
                Ok(_) => {
                    let existing_bytes =
                        read_regular_file_no_symlink(dest_path, "existing sidecar")?;
                    if sha256_hex(&existing_bytes) != *expected_sha {
                        return Err(MonarrError::Policy(format!(
                            "sidecar destination '{}' already exists with different bytes",
                            dest_path.display()
                        )));
                    }
                }
                Err(err) if err.kind() == ErrorKind::NotFound => {}
                Err(err) => {
                    return Err(MonarrError::Storage(format!(
                        "failed inspecting sidecar destination '{}': {err}",
                        dest_path.display()
                    )));
                }
            }
        }
        Ok(())
    })
    .await
    .map_err(|e| MonarrError::Internal(format!("sidecar conflict check failed: {e}")))??;

    Ok(())
}

/// Atomically install planned sidecars without clobbering existing files.
/// Matching existing regular files are accepted idempotently.
pub(crate) async fn publish_planned_sidecars(
    plan: &SidecarPublicationPlan,
) -> Result<Vec<PublishedSidecar>> {
    if plan.entries.is_empty() {
        return Ok(Vec::new());
    }
    let entries = plan.entries.clone();
    tokio::task::spawn_blocking(move || {
        let mut out = Vec::with_capacity(entries.len());
        let mut created_paths = Vec::new();
        for entry in &entries {
            match install_sidecar_atomic_noclobber(entry) {
                Ok(reused_existing) => {
                    let newly_created = !reused_existing;
                    if newly_created {
                        created_paths.push(entry.dest_path.clone());
                    }
                    out.push(PublishedSidecar {
                        dest_path: entry.dest_path.clone(),
                        language: entry.language.clone(),
                        format: entry.format.clone(),
                        size_bytes: entry.size_bytes,
                        sha256_hex: entry.sha256_hex.clone(),
                        newly_created,
                    });
                }
                Err(e) => {
                    for p in &created_paths {
                        let _ = fs::remove_file(p);
                    }
                    return Err(e);
                }
            }
        }
        Ok(out)
    })
    .await
    .map_err(|e| MonarrError::Internal(format!("sidecar install task failed: {e}")))?
}

/// Best-effort rollback of sidecars newly installed during a failed publication.
pub(crate) async fn rollback_published_sidecars(published: &[PublishedSidecar]) {
    let created: Vec<PathBuf> = published
        .iter()
        .filter(|s| s.newly_created)
        .map(|s| s.dest_path.clone())
        .collect();
    if created.is_empty() {
        return;
    }
    let _ = tokio::task::spawn_blocking(move || {
        for p in created {
            let _ = fs::remove_file(p);
        }
    })
    .await;
}

fn sync_dir_best_effort(dir: &Path) {
    #[cfg(unix)]
    if let Ok(d) = File::open(dir) {
        let _ = d.sync_all();
    }
    #[cfg(not(unix))]
    let _ = dir;
}

fn install_sidecar_atomic_noclobber(entry: &PlannedSidecar) -> Result<bool> {
    let dest_dir = entry
        .dest_path
        .parent()
        .ok_or_else(|| MonarrError::Policy("sidecar destination has no parent directory".into()))?;
    ensure_real_dir(dest_dir, "sidecar dest_dir")?;

    if fs::symlink_metadata(&entry.dest_path).is_ok() {
        let existing = read_regular_file_no_symlink(&entry.dest_path, "existing sidecar")?;
        if sha256_hex(&existing) == entry.sha256_hex {
            return Ok(true);
        }
        return Err(MonarrError::Policy(format!(
            "sidecar destination '{}' already exists with different bytes",
            entry.dest_path.display()
        )));
    }

    let tmp_path = dest_dir.join(format!(".monarr-sub-{}.tmp", Uuid::new_v4()));
    let write_res = (|| -> Result<()> {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.custom_flags(unix_nofollow_nonblock_flags());
        }
        let mut tmp_file = opts
            .open(&tmp_path)
            .map_err(|e| MonarrError::Storage(format!("failed creating sidecar temp file: {e}")))?;
        tmp_file
            .write_all(&entry.bytes)
            .and_then(|()| tmp_file.sync_all())
            .map_err(|e| MonarrError::Storage(format!("failed writing sidecar temp file: {e}")))?;
        Ok(())
    })();

    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(e);
    }

    let link_res = fs::hard_link(&tmp_path, &entry.dest_path);
    let _ = fs::remove_file(&tmp_path);

    match link_res {
        Ok(()) => {
            sync_dir_best_effort(dest_dir);
            Ok(false)
        }
        Err(err) if err.kind() == ErrorKind::AlreadyExists => {
            let existing = read_regular_file_no_symlink(&entry.dest_path, "existing sidecar")?;
            if sha256_hex(&existing) == entry.sha256_hex {
                Ok(true)
            } else {
                Err(MonarrError::Policy(format!(
                    "sidecar destination '{}' already exists with different bytes",
                    entry.dest_path.display()
                )))
            }
        }
        Err(err)
            if matches!(
                err.kind(),
                ErrorKind::Unsupported | ErrorKind::PermissionDenied
            ) =>
        {
            // Fallback for SMB/FAT where hard_link is unsupported: write+sync a temp file
            // first and atomically rename ONLY if destination does not yet exist; avoid
            // clobbering any concurrent creator by falling back to create_new(true)+O_NOFOLLOW.
            let mut opts = OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.custom_flags(unix_nofollow_nonblock_flags());
            }
            let mut file = match opts.open(&entry.dest_path) {
                Ok(f) => f,
                Err(open_err) if open_err.kind() == ErrorKind::AlreadyExists => {
                    let existing =
                        read_regular_file_no_symlink(&entry.dest_path, "existing sidecar")?;
                    if sha256_hex(&existing) == entry.sha256_hex {
                        return Ok(true);
                    }
                    return Err(MonarrError::Policy(format!(
                        "sidecar destination '{}' already exists with different bytes",
                        entry.dest_path.display()
                    )));
                }
                Err(open_err) => {
                    return Err(MonarrError::Storage(format!(
                        "failed creating sidecar destination '{}': {open_err}",
                        entry.dest_path.display()
                    )));
                }
            };
            if let Err(write_err) = file.write_all(&entry.bytes).and_then(|()| file.sync_all()) {
                let _ = fs::remove_file(&entry.dest_path);
                return Err(MonarrError::Storage(format!(
                    "failed writing sidecar destination '{}': {write_err}",
                    entry.dest_path.display()
                )));
            }
            sync_dir_best_effort(dest_dir);
            Ok(false)
        }
        Err(err) => Err(MonarrError::Storage(format!(
            "failed installing sidecar '{}': {err}",
            entry.dest_path.display()
        ))),
    }
}

/// Persist `subtitle_tracks` mappings for published sidecars within an existing transaction.
pub(crate) fn persist_published_sidecars_tx(
    conn: &Connection,
    catalog_item_id: &str,
    media_file_id: &str,
    published: &[PublishedSidecar],
) -> Result<()> {
    if published.is_empty() {
        return Ok(());
    }
    let now = Utc::now().to_rfc3339();

    for sub in published {
        let path_str = sub.dest_path.to_string_lossy().to_string();
        let existing: Option<(String, String, Option<String>, String, bool)> = conn
            .query_row(
                "SELECT st.id, st.catalog_item_id, st.sha256, st.media_file_id,
                        EXISTS(
                            SELECT 1 FROM media_files mf
                            WHERE mf.id = st.media_file_id AND mf.superseded = 0
                        )
                 FROM subtitle_tracks st
                 WHERE st.path = ?1",
                params![&path_str],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                },
            )
            .optional()
            .map_err(|e| MonarrError::Database(e.to_string()))?;

        if let Some((row_id, owner_item, owner_sha, existing_mf_id, existing_mf_active)) = existing
        {
            if owner_item != catalog_item_id
                || owner_sha.as_deref() != Some(sub.sha256_hex.as_str())
            {
                return Err(MonarrError::Policy(format!(
                    "sidecar mapping conflict for '{}'",
                    sub.dest_path.display()
                )));
            }
            if existing_mf_id != media_file_id && existing_mf_active {
                return Err(MonarrError::Policy(format!(
                    "sidecar mapping conflict for '{}': track belongs to active media file '{}'",
                    sub.dest_path.display(),
                    existing_mf_id
                )));
            }
            conn.execute(
                "UPDATE subtitle_tracks
                 SET media_file_id = ?1, size_bytes = ?2, sha256 = ?3, updated_at = ?4
                 WHERE id = ?5",
                params![
                    media_file_id,
                    sub.size_bytes as i64,
                    &sub.sha256_hex,
                    &now,
                    &row_id
                ],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        } else {
            let id = Uuid::new_v4().to_string();
            conn.execute(
                "INSERT INTO subtitle_tracks (
                    id, media_file_id, catalog_item_id, path, language, format,
                    provider, size_bytes, sha256, created_at, updated_at
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?10)",
                params![
                    &id,
                    media_file_id,
                    catalog_item_id,
                    &path_str,
                    &sub.language,
                    &sub.format,
                    SIDECAR_PROVIDER,
                    sub.size_bytes as i64,
                    &sub.sha256_hex,
                    &now,
                ],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        }
    }
    Ok(())
}

/// Persist `subtitle_tracks` mappings for published sidecars.
#[cfg(test)]
pub(crate) async fn persist_published_sidecars(
    db: &Database,
    catalog_item_id: &str,
    media_file_id: &str,
    published: &[PublishedSidecar],
) -> Result<()> {
    if published.is_empty() {
        return Ok(());
    }
    let cat_id = catalog_item_id.to_string();
    let mf_id = media_file_id.to_string();
    let rows = published.to_vec();

    db.with_conn(move |conn| {
        let tx = conn
            .transaction()
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        persist_published_sidecars_tx(&tx, &cat_id, &mf_id, &rows)?;
        tx.commit()
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(())
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_sidecar(path: &str, language: &str, sha256_hex: &str) -> PublishedSidecar {
        PublishedSidecar {
            dest_path: PathBuf::from(path),
            language: language.to_string(),
            format: "vtt".to_string(),
            size_bytes: 128,
            sha256_hex: sha256_hex.to_string(),
            newly_created: false,
        }
    }

    async fn seed_catalog_and_media_file(
        db: &Database,
        catalog_item_id: &str,
        media_file_id: &str,
        media_path: &str,
        superseded: i64,
    ) -> Result<()> {
        let cat_id = catalog_item_id.to_string();
        let mf_id = media_file_id.to_string();
        let mf_path = media_path.to_string();
        let now = Utc::now().to_rfc3339();
        db.with_conn(move |conn| {
            conn.execute(
                "INSERT OR IGNORE INTO catalog_items (id, kind, title, root_path, created_at, updated_at)
                 VALUES (?1, 'youtube', 'Test Video', '/tmp/yt', ?2, ?2)",
                params![&cat_id, &now],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            conn.execute(
                "INSERT INTO media_files (id, catalog_item_id, path, size_bytes, imported_at, superseded)
                 VALUES (?1, ?2, ?3, 1024, ?4, ?5)",
                params![&mf_id, &cat_id, &mf_path, &now, superseded],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
    }

    #[tokio::test]
    async fn persist_published_sidecars_tx_rejects_reassignment_from_different_active_media_file(
    ) -> Result<()> {
        let db = Database::open_in_memory()?;
        seed_catalog_and_media_file(&db, "cat-1", "mf-1", "/tmp/yt/video1.mp4", 0).await?;
        seed_catalog_and_media_file(&db, "cat-1", "mf-2", "/tmp/yt/video2.mp4", 0).await?;

        let sidecar = sample_sidecar("/tmp/yt/video.en.vtt", "en", "abc123");
        persist_published_sidecars(&db, "cat-1", "mf-1", std::slice::from_ref(&sidecar)).await?;
        // Same media file is idempotent.
        persist_published_sidecars(&db, "cat-1", "mf-1", std::slice::from_ref(&sidecar)).await?;

        // Reassigning to a different media file while mf-1 is still active must fail.
        let err = persist_published_sidecars(&db, "cat-1", "mf-2", &[sidecar])
            .await
            .expect_err("reassignment from active media file must be rejected");
        assert!(matches!(err, MonarrError::Policy(_)));

        let owner_mf: String = db
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT media_file_id FROM subtitle_tracks WHERE path = '/tmp/yt/video.en.vtt'",
                    [],
                    |row| row.get(0),
                )
                .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await?;
        assert_eq!(owner_mf, "mf-1");
        Ok(())
    }

    #[tokio::test]
    async fn persist_published_sidecars_tx_allows_reassignment_from_superseded_media_file_and_checks_owner_digest(
    ) -> Result<()> {
        let db = Database::open_in_memory()?;
        seed_catalog_and_media_file(&db, "cat-1", "mf-1", "/tmp/yt/video1.mp4", 0).await?;
        seed_catalog_and_media_file(&db, "cat-1", "mf-2", "/tmp/yt/video2.mp4", 0).await?;
        seed_catalog_and_media_file(&db, "cat-2", "mf-3", "/tmp/yt/other.mp4", 0).await?;

        let sidecar = sample_sidecar("/tmp/yt/video.en.vtt", "en", "abc123");
        persist_published_sidecars(&db, "cat-1", "mf-1", std::slice::from_ref(&sidecar)).await?;

        let sidecar_for_tx = sidecar.clone();
        db.with_conn(move |conn| {
            conn.execute(
                "UPDATE media_files SET superseded = 1 WHERE id = 'mf-1'",
                [],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            let tx = conn
                .transaction()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            persist_published_sidecars_tx(
                &tx,
                "cat-1",
                "mf-2",
                std::slice::from_ref(&sidecar_for_tx),
            )?;
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await?;

        let owner_mf: String = db
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT media_file_id FROM subtitle_tracks WHERE path = '/tmp/yt/video.en.vtt'",
                    [],
                    |row| row.get(0),
                )
                .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await?;
        assert_eq!(owner_mf, "mf-2");

        let wrong_owner = persist_published_sidecars(&db, "cat-2", "mf-3", &[sidecar]).await;
        assert!(matches!(wrong_owner, Err(MonarrError::Policy(_))));

        let wrong_digest = persist_published_sidecars(
            &db,
            "cat-1",
            "mf-2",
            &[sample_sidecar("/tmp/yt/video.en.vtt", "en", "different")],
        )
        .await;
        assert!(matches!(wrong_digest, Err(MonarrError::Policy(_))));
        Ok(())
    }

    #[tokio::test]
    async fn persist_published_sidecars_rolls_back_all_rows_on_conflict() -> Result<()> {
        let db = Database::open_in_memory()?;
        seed_catalog_and_media_file(&db, "cat-1", "mf-1", "/tmp/yt/video1.mp4", 0).await?;
        seed_catalog_and_media_file(&db, "cat-1", "mf-2", "/tmp/yt/video2.mp4", 0).await?;

        let existing = sample_sidecar("/tmp/yt/existing.en.vtt", "en", "sha-existing");
        persist_published_sidecars(&db, "cat-1", "mf-1", std::slice::from_ref(&existing)).await?;

        let fresh = sample_sidecar("/tmp/yt/fresh.es.vtt", "es", "sha-fresh");
        let err = persist_published_sidecars(&db, "cat-1", "mf-2", &[fresh, existing])
            .await
            .expect_err("second sidecar conflict must fail batch");
        assert!(matches!(err, MonarrError::Policy(_)));

        let fresh_count: i64 = db
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT COUNT(*) FROM subtitle_tracks WHERE path = '/tmp/yt/fresh.es.vtt'",
                    [],
                    |row| row.get(0),
                )
                .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await?;
        assert_eq!(fresh_count, 0);
        Ok(())
    }
}
