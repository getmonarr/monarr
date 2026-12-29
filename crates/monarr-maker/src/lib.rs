use chrono::Utc;
use monarr_core::config::MakerConfig;
use monarr_core::{MonarrError, Result};
use monarr_metainfo::bencode::{decode_with_raw_info, BencodeValue};
use monarr_metainfo::merkle::{
    compute_file_merkle_root, compute_piece_merkle_root, compute_single_piece_file_merkle_root,
};
pub use monarr_metainfo::metainfo::TorrentVersion;
use monarr_metainfo::metainfo::{
    rewrite_torrent_preserving_raw_info, TorrentMetainfo, MAX_PIECE_LENGTH, MIN_PIECE_LENGTH,
};
use rand::RngExt;
use serde::{Deserialize, Serialize};
use sha1::{Digest, Sha1};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MakeTorrentOptions {
    pub input_path: PathBuf,
    pub announce_urls: Vec<String>,
    pub private: bool,
    pub piece_length: Option<u64>,
    pub source_tag: Option<String>,
    pub entropy: Option<i64>,
    pub randomize_entropy: bool,
    pub comment: Option<String>,
    pub created_by: String,
}

/// Required `info.source` prefix for Monarr Mycelium (`MonarrSwarm`) metainfo.
pub const SWARM_INFO_SOURCE_PREFIX: &str = "MONARR-SWARM:";

/// Validate a short Monarr Mycelium swarm identifier for `info.source = "MONARR-SWARM:<short>"`.
///
/// Requires non-empty ASCII alphanumeric/hyphen characters (`1..=32` bytes), forbids leading/trailing
/// whitespace or hyphens, and refuses BTN/PTP/strict-whitelist or passkey/watermark substrings.
pub fn validate_swarm_id_short(raw: &str) -> Result<String> {
    if raw.is_empty() || raw.len() > 32 {
        return Err(MonarrError::Policy(
            "swarm_id_short must be 1..=32 ASCII alphanumeric/hyphen characters".into(),
        ));
    }
    if raw.starts_with('-') || raw.ends_with('-') {
        return Err(MonarrError::Policy(
            "swarm_id_short must not start or end with '-'".into(),
        ));
    }
    if !raw.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
        return Err(MonarrError::Policy(format!(
            "swarm_id_short '{raw}' must contain only ASCII alphanumeric characters and '-'"
        )));
    }
    let low = raw.to_ascii_lowercase();
    for forbidden in [
        "btn",
        "ptp",
        "broadcasthe",
        "landof",
        "passthepopcorn",
        "passkey",
        "watermark",
    ] {
        if low.contains(forbidden) {
            return Err(MonarrError::Policy(format!(
                "swarm_id_short '{raw}' contains forbidden token '{forbidden}'"
            )));
        }
    }
    Ok(raw.to_string())
}

fn is_swarm_source(source: &str) -> bool {
    source
        .trim_start()
        .get(..SWARM_INFO_SOURCE_PREFIX.len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(SWARM_INFO_SOURCE_PREFIX))
}

/// Swarm metadata must never carry a tracker URL, watermark or credential.
pub fn validate_swarm_creator(created_by: &str) -> Result<()> {
    let lower = created_by.to_ascii_lowercase();
    if created_by.len() > 96
        || !created_by
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b" -._+/".contains(&b))
        || [
            "btn",
            "ptp",
            "broadcasthe",
            "landof",
            "passthepopcorn",
            "passkey",
            "torrent_pass",
            "watermark",
            "cap1.",
            "svch1.",
        ]
        .iter()
        .any(|token| lower.contains(token))
    {
        return Err(MonarrError::Policy(
            "MONARR-SWARM created_by must be a plain client name and version".into(),
        ));
    }
    Ok(())
}

impl MakeTorrentOptions {
    /// Preset for BroadcasTheNet uploads complying with the July 1, 2023 rule:
    /// `info.private = 1`, `info.source = "BTN"`, and randomized `info.entropy`.
    pub fn btn_preset(input_path: PathBuf, announce_urls: Vec<String>, created_by: String) -> Self {
        Self {
            input_path,
            announce_urls,
            private: true,
            piece_length: None,
            source_tag: Some("BTN".to_string()),
            entropy: None,
            randomize_entropy: true,
            comment: None,
            created_by,
        }
    }

    /// Preset for Monarr Mycelium (`MonarrSwarm`) uploads:
    /// `info.private = 1`, `info.source = "MONARR-SWARM:<short>"`, fresh randomized
    /// `info.entropy`, zero announce URLs/passkeys, and zero comments/watermarks.
    ///
    /// Use [`MakeTorrentV2Options::swarm_preset`] or [`build_swarm_torrent`] to force
    /// BEP-52 Hybrid (v1+v2) metainfo with post-build Merkle verification.
    pub fn swarm_preset(
        input_path: PathBuf,
        swarm_id_short: &str,
        created_by: String,
    ) -> Result<Self> {
        let short = validate_swarm_id_short(swarm_id_short)?;
        validate_swarm_creator(&created_by)?;
        Ok(Self {
            input_path,
            announce_urls: Vec::new(),
            private: true,
            piece_length: None,
            source_tag: Some(format!("{SWARM_INFO_SOURCE_PREFIX}{short}")),
            entropy: None,
            randomize_entropy: true,
            comment: None,
            created_by,
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BtnUploadPreflightReport {
    pub ok: bool,
    pub errors: Vec<String>,
    pub warnings: Vec<String>,
}

const BTN_ALLOWED_RELEASE_CHARS: fn(char) -> bool =
    |c| c.is_ascii_alphanumeric() || c == '.' || c == '-';

const BTN_FORBIDDEN_GROUPS_UNCONDITIONAL: &[&str] = &[
    "3lton",
    "4yeo",
    "7vfr33104d",
    "afg",
    "anihls",
    "animerg",
    "aniurl",
    "deadfish",
    "elite",
    "esc",
    "evo",
    "fenix",
    "fgt",
    "fum",
    "galaxytv",
    "haiku",
    "hi10",
    "ion10",
    "jive",
    "load",
    "megusta",
    "msd",
    "nhanc3",
    "noivtc",
    "playsd",
    "playxd",
    "pr1m371m3",
    "rapidcows",
    "resurrection",
    "rmteam",
    "spasm",
    "telly",
    "tm",
    "uranime",
    "w45ps",
    "xred",
    "xs",
    "zkbl",
    "zmn",
    "zmnt",
    "[oj]",
];

const BTN_FORBIDDEN_GROUPS_CONDITIONAL: &[(&str, &str)] = &[
    ("graniten", "re-encoded WEB-DLs are forbidden on BTN"),
    ("jff", "re-encoded WEB-DLs are forbidden on BTN"),
    (
        "phoenix",
        "SD WEB releases (re-encode/watermarked) are forbidden on BTN",
    ),
    ("robots", "Scene INTERNAL releases are forbidden on BTN"),
    ("rubik", "SD WEB releases (re-encodes) are forbidden on BTN"),
    ("vision", "Xvid re-encodes are forbidden on BTN"),
];

const BTN_BANNED_WEB_TAGS: &[&str] = &[
    "viki",
    "youtube",
    "twitch",
    "dailymotion",
    "steam",
    "facebook",
];

/// Validate BTN upload rules (`rules.php?p=upload`, `kb.php?id=246`, `kb.php?id=257`, `kb.php?id=1880`)
/// before building or submitting a `.torrent`.
pub fn validate_btn_upload_preflight(
    input_path: &Path,
    release_name: &str,
    is_season_pack: bool,
) -> Result<BtnUploadPreflightReport> {
    let mut errors = Vec::new();
    let mut warnings = Vec::new();

    if !input_path.exists() {
        return Err(MonarrError::NotFound(format!(
            "input path '{}' does not exist",
            input_path.display()
        )));
    }

    if release_name.is_empty() || !release_name.chars().all(BTN_ALLOWED_RELEASE_CHARS) {
        errors.push(format!(
            "release name '{release_name}' violates BTN charset [A-Za-z0-9.-]"
        ));
    }

    if let Some((_, grp_raw)) = release_name.rsplit_once('-') {
        let grp = grp_raw.to_ascii_lowercase();
        if BTN_FORBIDDEN_GROUPS_UNCONDITIONAL.contains(&grp.as_str()) {
            errors.push(format!(
                "release group '{grp_raw}' is unconditionally forbidden on BTN (kb.php?id=1880)"
            ));
        } else if let Some((_, reason)) = BTN_FORBIDDEN_GROUPS_CONDITIONAL
            .iter()
            .find(|(g, _)| *g == grp)
        {
            warnings.push(format!(
                "release group '{grp_raw}' has conditional BTN ban: {reason}"
            ));
        }
    }

    let upper_tokens: Vec<String> = release_name
        .split('.')
        .map(|t| t.to_ascii_lowercase())
        .collect();
    for banned in BTN_BANNED_WEB_TAGS {
        if upper_tokens.iter().any(|t| t == banned) {
            errors.push(format!("WEB source '{banned}' is disallowed on BTN"));
        }
    }
    if upper_tokens.iter().any(|t| t == "red")
        && upper_tokens.iter().any(|t| t == "web-dl" || t == "webrip")
    {
        errors.push(
            "WEB source 'RED' (YouTube Red) is banned on BTN (kb.php?id=284 Sec 6.2.1)".into(),
        );
    }

    let is_dir = input_path.is_dir();
    if !is_season_pack && is_dir {
        errors.push(
            "single-episode BTN uploads must be a single file with no wrapping folder".into(),
        );
    }
    if is_season_pack && !is_dir {
        errors.push("season-pack BTN uploads must be packaged in a single flat folder".into());
    }

    if is_dir {
        if let Some(folder_name) = input_path.file_name().and_then(|n| n.to_str()) {
            let fl = folder_name.trim().to_ascii_lowercase();
            if fl.starts_with("season ") || fl == "season" {
                errors.push(format!(
                    "season-pack folder '{folder_name}' must match the release name, never 'Season X'"
                ));
            }
            if is_season_pack && folder_name != release_name {
                warnings.push(format!(
                    "season-pack folder '{folder_name}' should match release name '{release_name}'"
                ));
            }
        }

        let mut file_count = 0usize;
        for entry_res in WalkDir::new(input_path).follow_links(false).min_depth(1) {
            let entry = entry_res.map_err(|e| {
                MonarrError::Storage(format!(
                    "failed walking input directory '{}': {e}",
                    input_path.display()
                ))
            })?;
            let rel = entry
                .path()
                .strip_prefix(input_path)
                .unwrap_or(entry.path());
            if entry.file_type().is_symlink() {
                return Err(MonarrError::Policy(format!(
                    "symlink '{}' is forbidden in BTN upload input directory '{}'",
                    rel.display(),
                    input_path.display()
                )));
            }
            if !entry.file_type().is_dir() && !entry.file_type().is_file() {
                return Err(MonarrError::Policy(format!(
                    "unsupported non-regular entry '{}' in BTN upload input directory '{}'",
                    rel.display(),
                    input_path.display()
                )));
            }
            let parts: Vec<String> = rel
                .components()
                .map(|c| c.as_os_str().to_string_lossy().to_string())
                .collect();
            let in_disc_subtree = parts.iter().any(|p| p == "VIDEO_TS" || p == "BDMV");
            if entry.file_type().is_dir() && !in_disc_subtree {
                errors.push(format!(
                    "nested folder '{}' is forbidden on BTN season packs (except VIDEO_TS/BDMV)",
                    rel.display()
                ));
            } else if entry.file_type().is_file() {
                file_count += 1;
                check_btn_forbidden_file(entry.path(), &mut errors);
                if let Ok(meta) = entry.metadata() {
                    if meta.len() == 0 {
                        warnings.push(format!("empty 0-byte file '{}' in release", rel.display()));
                    }
                }
            }
        }
        if is_season_pack && file_count == 1 {
            warnings.push(
                "season-pack directory contains only 1 file; confirm this is a multi-episode season pack and not a single episode".into(),
            );
        }
    } else {
        check_btn_forbidden_file(input_path, &mut errors);
        if let Ok(meta) = std::fs::metadata(input_path) {
            if meta.len() == 0 {
                warnings.push(format!(
                    "empty 0-byte file '{}' in release",
                    input_path.display()
                ));
            }
        }
    }

    Ok(BtnUploadPreflightReport {
        ok: errors.is_empty(),
        errors,
        warnings,
    })
}

fn check_btn_forbidden_file(path: &Path, errors: &mut Vec<String>) {
    let fname = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    if fname == "thumbs.db" || fname == ".ds_store" || fname.contains("sample") {
        errors.push(format!(
            "forbidden extra/sample file '{fname}' (kb.php?id=246)"
        ));
        return;
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let is_rar_part =
        ext.starts_with('r') && ext.len() == 3 && ext[1..].chars().all(|c| c.is_ascii_digit());
    let banned_ext = matches!(
        ext.as_str(),
        "rar"
            | "zip"
            | "7z"
            | "nfo"
            | "jpg"
            | "jpeg"
            | "png"
            | "txt"
            | "srt"
            | "sub"
            | "idx"
            | "ass"
            | "ssa"
            | "sfv"
    ) || is_rar_part;
    if banned_ext {
        errors.push(format!(
            "forbidden file '{fname}' (archives, NFOs, images, loose subtitles, and text files are disallowed on BTN)"
        ));
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct BuiltTorrent {
    pub metainfo: TorrentMetainfo,
    pub bytes: Vec<u8>,
}

/// Choose an optimal power-of-two piece size between 16 KiB and 16 MiB
/// targeting ~1,000–2,000 pieces (matching private-tracker upload guidelines).
pub fn auto_piece_length(total_bytes: u64) -> u64 {
    let min_piece = 16 * 1024u64;
    let max_piece = 16 * 1024 * 1024u64;
    let target = (total_bytes / 1500).max(min_piece);
    let pow2 = target.next_power_of_two();
    pow2.clamp(min_piece, max_piece)
}

pub fn build_torrent(opts: &MakeTorrentOptions) -> Result<BuiltTorrent> {
    if opts.source_tag.as_deref().is_some_and(is_swarm_source) {
        return Err(MonarrError::Policy(
            "MONARR-SWARM requires the verified Hybrid builder".into(),
        ));
    }
    let (name, is_dir, files, total_bytes) = collect_input_files(&opts.input_path)?;
    let piece_length = opts
        .piece_length
        .unwrap_or_else(|| auto_piece_length(total_bytes));
    if !(MIN_PIECE_LENGTH..=MAX_PIECE_LENGTH).contains(&piece_length)
        || !piece_length.is_power_of_two()
    {
        return Err(MonarrError::Config(format!(
            "piece_length must be a power of two in {MIN_PIECE_LENGTH}..={MAX_PIECE_LENGTH}"
        )));
    }

    // Stream all files sequentially into SHA-1 piece hashes, detecting size-change TOCTOU.
    let pieces_bytes = hash_files_checked(&files, piece_length)?;

    let mut info = BTreeMap::new();
    info.insert(b"name".to_vec(), BencodeValue::Bytes(name.into_bytes()));
    info.insert(
        b"piece length".to_vec(),
        BencodeValue::Int(piece_length as i64),
    );
    info.insert(b"pieces".to_vec(), BencodeValue::Bytes(pieces_bytes));
    if opts.private {
        info.insert(b"private".to_vec(), BencodeValue::Int(1));
    }
    if let Some(ref src) = opts.source_tag {
        if !src.is_empty() {
            info.insert(
                b"source".to_vec(),
                BencodeValue::Bytes(src.as_bytes().to_vec()),
            );
        }
    }
    let entropy_val = if let Some(v) = opts.entropy {
        Some(v)
    } else if opts.randomize_entropy {
        Some(rand::rng().random_range(1_000_000_i64..=i64::MAX / 2))
    } else {
        None
    };
    if let Some(ev) = entropy_val {
        info.insert(b"entropy".to_vec(), BencodeValue::Int(ev));
    }

    if is_dir {
        let file_entries = files
            .iter()
            .map(|(_, parts, len)| {
                let mut entry = BTreeMap::new();
                entry.insert(b"length".to_vec(), BencodeValue::Int(*len as i64));
                entry.insert(
                    b"path".to_vec(),
                    BencodeValue::List(
                        parts
                            .iter()
                            .map(|p| BencodeValue::Bytes(p.as_bytes().to_vec()))
                            .collect(),
                    ),
                );
                BencodeValue::Dict(entry)
            })
            .collect();
        info.insert(b"files".to_vec(), BencodeValue::List(file_entries));
    } else {
        info.insert(b"length".to_vec(), BencodeValue::Int(total_bytes as i64));
    }

    let mut root = BTreeMap::new();
    if let Some(primary) = opts.announce_urls.first() {
        root.insert(
            b"announce".to_vec(),
            BencodeValue::Bytes(primary.as_bytes().to_vec()),
        );
    }
    if opts.announce_urls.len() > 1 {
        let tiers = opts
            .announce_urls
            .iter()
            .map(|u| BencodeValue::List(vec![BencodeValue::Bytes(u.as_bytes().to_vec())]))
            .collect();
        root.insert(b"announce-list".to_vec(), BencodeValue::List(tiers));
    }
    root.insert(
        b"created by".to_vec(),
        BencodeValue::Bytes(opts.created_by.as_bytes().to_vec()),
    );
    root.insert(
        b"creation date".to_vec(),
        BencodeValue::Int(Utc::now().timestamp()),
    );
    if let Some(ref comment) = opts.comment {
        root.insert(
            b"comment".to_vec(),
            BencodeValue::Bytes(comment.as_bytes().to_vec()),
        );
    }
    root.insert(b"info".to_vec(), BencodeValue::Dict(info));

    let bytes = BencodeValue::Dict(root).encode();
    let metainfo = TorrentMetainfo::from_bytes(&bytes)?;
    Ok(BuiltTorrent { metainfo, bytes })
}

/// Extended creation options supporting gated BEP-52 BitTorrent v2 and hybrid metainfo creation
/// with deterministic Merkle-tree hashing and post-build verification.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MakeTorrentV2Options {
    pub base: MakeTorrentOptions,
    pub protocol_version: TorrentVersion,
    /// Fail-closed gate required before emitting BEP-52 v2 or hybrid metainfo.
    pub allow_bep52_experimental: bool,
    /// Re-verify every emitted v1 piece and/or v2 Merkle root against disk files before returning.
    pub verify_after_build: bool,
}

impl MakeTorrentV2Options {
    pub fn v1(base: MakeTorrentOptions) -> Self {
        Self {
            base,
            protocol_version: TorrentVersion::V1,
            allow_bep52_experimental: false,
            verify_after_build: true,
        }
    }

    /// Force BEP-52 Hybrid (v1+v2), `private=1`, `info.source = "MONARR-SWARM:<short>"`,
    /// fresh randomized `info.entropy`, zero passkeys/watermarks, and post-build verification.
    pub fn swarm_preset(
        input_path: PathBuf,
        swarm_id_short: &str,
        created_by: String,
    ) -> Result<Self> {
        let base = MakeTorrentOptions::swarm_preset(input_path, swarm_id_short, created_by)?;
        Ok(Self {
            base,
            protocol_version: TorrentVersion::Hybrid,
            allow_bep52_experimental: true,
            verify_after_build: true,
        })
    }
}

/// Build and verify a BEP-52 Hybrid (`private=1`, `MONARR-SWARM:<short>`) torrent
/// with fresh randomized entropy and zero announce URLs/passkeys/watermarks.
pub fn build_swarm_torrent(
    input_path: PathBuf,
    swarm_id_short: &str,
    created_by: String,
) -> Result<BuiltTorrent> {
    let opts = MakeTorrentV2Options::swarm_preset(input_path, swarm_id_short, created_by)?;
    build_torrent_v2(&opts)
}

/// Options for announce-only (or explicitly confirmed content-key) `.torrent` editing.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TorrentAnnounceEditOptions {
    /// Replacement flat announce URLs (`Some(vec![])` clears `announce` and `announce-list`;
    /// `None` leaves them unchanged).
    pub announce_urls: Option<Vec<String>>,
    /// Optional explicit BEP-12 tier override (takes precedence over flat `announce_urls` tiers).
    pub announce_tiers: Option<Vec<Vec<String>>>,
    /// Optional top-level `comment` override (`Some(None)` removes, `Some(Some(s))` sets).
    pub comment: Option<Option<String>>,
    /// Optional top-level `created by` override.
    pub created_by: Option<Option<String>>,
    /// Optional BEP-19 webseed list (`url-list` top-level key). `Some(vec![])` removes it.
    #[serde(default)]
    pub url_list: Option<Vec<String>>,
    /// Content key (`info.private`): changes infohash when different from existing value.
    pub set_private: Option<bool>,
    /// Content key (`info.source`): changes infohash when different from existing value.
    pub set_source_tag: Option<Option<String>>,
    /// Content key (`info.name`): changes infohash when different from existing value.
    pub set_name: Option<String>,
    /// Content key (`info.entropy`): changes infohash when different from existing value.
    pub set_entropy: Option<Option<i64>>,
    /// Fail-closed gate: `false` refuses any edit that alters an `info` dictionary key/infohash.
    pub allow_infohash_change: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TorrentEditPreview {
    pub original_info_hash_v1_hex: String,
    pub projected_info_hash_v1_hex: String,
    pub original_info_hash_v2_hex: Option<String>,
    pub projected_info_hash_v2_hex: Option<String>,
    pub changed_info_keys: Vec<String>,
    pub would_change_infohash: bool,
    pub blocked_by_announce_only_policy: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EditedTorrent {
    pub bytes: Vec<u8>,
    pub metainfo: TorrentMetainfo,
    pub original_info_hash_v1_hex: String,
    pub new_info_hash_v1_hex: String,
    pub original_info_hash_v2_hex: Option<String>,
    pub new_info_hash_v2_hex: Option<String>,
    pub info_bytes_preserved: bool,
    pub infohash_changed: bool,
    pub changed_info_keys: Vec<String>,
}

fn is_btn_target(opts: &MakeTorrentOptions) -> bool {
    opts.source_tag
        .as_deref()
        .is_some_and(|s| s.trim().eq_ignore_ascii_case("BTN"))
        || opts.announce_urls.iter().any(|u| {
            let low = u.to_ascii_lowercase();
            low.contains("landof.tv") || low.contains("broadcasthe.net")
        })
}

type CollectedInputs = (String, bool, Vec<(PathBuf, Vec<String>, u64)>, u64);

fn collect_input_files(input_path: &Path) -> Result<CollectedInputs> {
    if !input_path.exists() {
        return Err(MonarrError::NotFound(format!(
            "input path '{}' does not exist",
            input_path.display()
        )));
    }
    let name = input_path
        .file_name()
        .ok_or_else(|| MonarrError::Storage("input path has no filename".into()))?
        .to_string_lossy()
        .to_string();

    let is_dir = input_path.is_dir();
    let mut files: Vec<(PathBuf, Vec<String>, u64)> = Vec::new();
    if is_dir {
        for entry_res in WalkDir::new(input_path)
            .follow_links(false)
            .sort_by_file_name()
        {
            let entry = entry_res.map_err(|e| {
                MonarrError::Storage(format!(
                    "failed walking input directory '{}': {e}",
                    input_path.display()
                ))
            })?;
            if entry.depth() > 0 && entry.file_type().is_symlink() {
                return Err(MonarrError::Policy(format!(
                    "symlink '{}' is not allowed inside input directory '{}'",
                    entry.path().display(),
                    input_path.display()
                )));
            }
            if entry.depth() > 0 && !entry.file_type().is_dir() && !entry.file_type().is_file() {
                return Err(MonarrError::Policy(format!(
                    "unsupported non-regular entry '{}' inside input directory '{}'",
                    entry.path().display(),
                    input_path.display()
                )));
            }
            if !entry.file_type().is_file() {
                continue;
            }
            let rel = entry
                .path()
                .strip_prefix(input_path)
                .map_err(|e| MonarrError::Storage(e.to_string()))?;
            let components: Vec<String> = rel
                .components()
                .map(|c| c.as_os_str().to_string_lossy().to_string())
                .collect();
            let len = entry
                .metadata()
                .map_err(|e| MonarrError::Storage(e.to_string()))?
                .len();
            if i64::try_from(len).is_err() {
                return Err(MonarrError::Storage(format!(
                    "file '{}' length {} exceeds bencode i64 maximum",
                    entry.path().display(),
                    len
                )));
            }
            files.push((entry.path().to_path_buf(), components, len));
        }
        if files.is_empty() {
            return Err(MonarrError::Storage("directory contains no files".into()));
        }
        files.sort_by(|a, b| a.1.cmp(&b.1));
    } else {
        let len = std::fs::metadata(input_path)?.len();
        if i64::try_from(len).is_err() {
            return Err(MonarrError::Storage(format!(
                "file '{}' length {} exceeds bencode i64 maximum",
                input_path.display(),
                len
            )));
        }
        files.push((input_path.to_path_buf(), vec![name.clone()], len));
    }

    let mut total_bytes: u64 = 0;
    for (_, _, len) in &files {
        total_bytes = total_bytes
            .checked_add(*len)
            .ok_or_else(|| MonarrError::Storage("total torrent size overflows u64".into()))?;
    }
    Ok((name, is_dir, files, total_bytes))
}

fn insert_v2_file_tree_entry(
    tree: &mut BTreeMap<Vec<u8>, BencodeValue>,
    components: &[String],
    length: u64,
    pieces_root: Option<[u8; 32]>,
) -> Result<()> {
    let Some((first, rest)) = components.split_first() else {
        return Err(MonarrError::Parse("empty BEP-52 file tree path".into()));
    };
    let key = first.as_bytes().to_vec();
    if rest.is_empty() {
        let mut leaf = BTreeMap::new();
        leaf.insert(b"length".to_vec(), BencodeValue::Int(length as i64));
        if let Some(root) = pieces_root {
            leaf.insert(b"pieces root".to_vec(), BencodeValue::Bytes(root.to_vec()));
        }
        let mut leaf_wrapper = BTreeMap::new();
        leaf_wrapper.insert(Vec::new(), BencodeValue::Dict(leaf));
        if tree.contains_key(&key) {
            return Err(MonarrError::Policy(format!(
                "BEP-52 file tree collision at '{first}'"
            )));
        }
        tree.insert(key, BencodeValue::Dict(leaf_wrapper));
        return Ok(());
    }
    let child = tree
        .entry(key)
        .or_insert_with(|| BencodeValue::Dict(BTreeMap::new()));
    let BencodeValue::Dict(child_map) = child else {
        return Err(MonarrError::Policy(format!(
            "BEP-52 file tree path '{first}' collides with non-directory"
        )));
    };
    if child_map.contains_key(b"".as_slice()) {
        return Err(MonarrError::Policy(format!(
            "BEP-52 file tree directory '{first}' collides with file"
        )));
    }
    insert_v2_file_tree_entry(child_map, rest, length, pieces_root)
}

struct V2FileHash {
    pieces_root: Option<[u8; 32]>,
    piece_layer: Option<Vec<[u8; 32]>>,
}

/// Stream a single file once, feeding both BEP-52 SHA-256 Merkle piece hashes and (for hybrid
/// torrents) the optional BEP-3 SHA-1 piece hasher without re-reading the file.
fn hash_file_bep52_and_v1_checked(
    path: &Path,
    expected_len: u64,
    piece_length: u64,
    mut v1_state: Option<(&mut Sha1, &mut usize, &mut Vec<u8>)>,
) -> Result<V2FileHash> {
    if expected_len == 0 {
        let actual = std::fs::metadata(path)?.len();
        if actual != 0 {
            return Err(MonarrError::Storage(format!(
                "file '{}' grew during hashing (expected 0 bytes, actual {} bytes)",
                path.display(),
                actual
            )));
        }
        return Ok(V2FileHash {
            pieces_root: None,
            piece_layer: None,
        });
    }
    let piece_len_usize = usize::try_from(piece_length)
        .map_err(|_| MonarrError::Config("piece_length exceeds addressable usize".into()))?;
    let mut file = File::open(path)?;
    let mut file_read: u64 = 0;

    if expected_len <= piece_length {
        let expected_usize = usize::try_from(expected_len)
            .map_err(|_| MonarrError::Storage("single-piece file exceeds usize".into()))?;
        let mut data = Vec::with_capacity(expected_usize);
        let mut chunk = vec![0u8; 64 * 1024];
        loop {
            let n = file.read(&mut chunk)?;
            if n == 0 {
                break;
            }
            file_read = file_read
                .checked_add(n as u64)
                .ok_or_else(|| MonarrError::Storage("hashed byte count overflow".into()))?;
            if file_read > expected_len {
                return Err(MonarrError::Storage(format!(
                    "file '{}' grew during hashing (expected {} bytes, read > {})",
                    path.display(),
                    expected_len,
                    expected_len
                )));
            }
            if let Some((ref mut hasher, ref mut in_p, ref mut pieces_bytes)) = v1_state {
                let mut slice = &chunk[..n];
                while !slice.is_empty() {
                    let take = slice.len().min(piece_len_usize - **in_p);
                    hasher.update(&slice[..take]);
                    **in_p += take;
                    slice = &slice[take..];
                    if **in_p == piece_len_usize {
                        pieces_bytes.extend_from_slice(&hasher.finalize_reset());
                        **in_p = 0;
                    }
                }
            }
            data.extend_from_slice(&chunk[..n]);
        }
        if file_read != expected_len {
            return Err(MonarrError::Storage(format!(
                "file '{}' changed size during hashing (expected {} bytes, read {} bytes)",
                path.display(),
                expected_len,
                file_read
            )));
        }
        let root = compute_single_piece_file_merkle_root(&data);
        return Ok(V2FileHash {
            pieces_root: Some(root),
            piece_layer: None,
        });
    }

    let mut piece_hashes = Vec::new();
    let mut piece_buf = vec![0u8; piece_len_usize];
    let mut in_piece = 0usize;
    loop {
        let n = file.read(&mut piece_buf[in_piece..])?;
        if n == 0 {
            break;
        }
        file_read = file_read
            .checked_add(n as u64)
            .ok_or_else(|| MonarrError::Storage("hashed byte count overflow".into()))?;
        if file_read > expected_len {
            return Err(MonarrError::Storage(format!(
                "file '{}' grew during hashing (expected {} bytes, read > {})",
                path.display(),
                expected_len,
                expected_len
            )));
        }
        if let Some((ref mut hasher, ref mut v1_in_p, ref mut pieces_bytes)) = v1_state {
            let mut slice = &piece_buf[in_piece..in_piece + n];
            while !slice.is_empty() {
                let take = slice.len().min(piece_len_usize - **v1_in_p);
                hasher.update(&slice[..take]);
                **v1_in_p += take;
                slice = &slice[take..];
                if **v1_in_p == piece_len_usize {
                    pieces_bytes.extend_from_slice(&hasher.finalize_reset());
                    **v1_in_p = 0;
                }
            }
        }
        in_piece += n;
        if in_piece == piece_len_usize {
            piece_hashes.push(compute_piece_merkle_root(&piece_buf, piece_len_usize));
            in_piece = 0;
        }
    }
    if file_read != expected_len {
        return Err(MonarrError::Storage(format!(
            "file '{}' changed size during hashing (expected {} bytes, read {} bytes)",
            path.display(),
            expected_len,
            file_read
        )));
    }
    if in_piece > 0 {
        piece_hashes.push(compute_piece_merkle_root(
            &piece_buf[..in_piece],
            piece_len_usize,
        ));
    }
    let root = compute_file_merkle_root(&piece_hashes, piece_len_usize);
    Ok(V2FileHash {
        pieces_root: Some(root),
        piece_layer: Some(piece_hashes),
    })
}

fn feed_v1_padding(
    hasher: &mut Sha1,
    v1_in_piece: &mut usize,
    pieces_bytes: &mut Vec<u8>,
    piece_len_usize: usize,
    pad_len: u64,
) {
    static ZERO_BUF: [u8; 64 * 1024] = [0u8; 64 * 1024];
    let mut remaining = pad_len;
    while remaining > 0 {
        let feed = ZERO_BUF
            .len()
            .min(usize::try_from(remaining).unwrap_or(ZERO_BUF.len()))
            .min(piece_len_usize - *v1_in_piece);
        hasher.update(&ZERO_BUF[..feed]);
        *v1_in_piece += feed;
        remaining -= feed as u64;
        if *v1_in_piece == piece_len_usize {
            pieces_bytes.extend_from_slice(&hasher.finalize_reset());
            *v1_in_piece = 0;
        }
    }
}

enum HybridStreamEntry {
    File { components: Vec<String>, len: u64 },
    Padding { len: u64 },
}

fn validate_swarm_v2_opts(opts: &MakeTorrentV2Options) -> Result<()> {
    let Some(src) = opts.base.source_tag.as_deref() else {
        return Ok(());
    };
    if !is_swarm_source(src) {
        return Ok(());
    }
    let Some(short) = src.strip_prefix(SWARM_INFO_SOURCE_PREFIX) else {
        return Err(MonarrError::Policy(
            "MONARR-SWARM source prefix must use canonical uppercase 'MONARR-SWARM:'".into(),
        ));
    };
    let _ = validate_swarm_id_short(short)?;
    if opts.protocol_version != TorrentVersion::Hybrid {
        return Err(MonarrError::Policy(
            "MONARR-SWARM torrents must use Hybrid (v1+v2) metainfo".into(),
        ));
    }
    if !opts.base.private {
        return Err(MonarrError::Policy(
            "MONARR-SWARM torrents must set private=true".into(),
        ));
    }
    if !opts.base.announce_urls.is_empty() {
        return Err(MonarrError::Policy(
            "MONARR-SWARM torrents must have empty announce_urls".into(),
        ));
    }
    if opts.base.comment.is_some() {
        return Err(MonarrError::Policy(
            "MONARR-SWARM torrents forbid comments/watermarks".into(),
        ));
    }
    if !opts.base.randomize_entropy || opts.base.entropy.is_some() || !opts.verify_after_build {
        return Err(MonarrError::Policy(
            "MONARR-SWARM requires fresh random entropy and post-build verification".into(),
        ));
    }
    validate_swarm_creator(&opts.base.created_by)
}

/// Build a BitTorrent v1, pure BEP-52 v2, or Hybrid (v1+v2 with BEP-47 piece-aligned padding)
/// `.torrent` with explicit BEP-52 opt-in gating and deterministic piece + Merkle verification.
pub fn build_torrent_v2(opts: &MakeTorrentV2Options) -> Result<BuiltTorrent> {
    build_named_v2(opts, None)
}

/// A new single-file Mycelium torrent must never publish the local release filename.
pub fn build_mycelium_file(opts: &MakeTorrentV2Options, public_name: &str) -> Result<BuiltTorrent> {
    if !opts.base.source_tag.as_deref().is_some_and(is_swarm_source)
        || opts.protocol_version != TorrentVersion::Hybrid
    {
        return Err(MonarrError::Policy(
            "expected a Mycelium hybrid preset".into(),
        ));
    }
    monarr_metainfo::metainfo::validate_path_component(public_name, "Mycelium filename")?;
    build_named_v2(opts, Some(public_name))
}
fn build_named_v2(opts: &MakeTorrentV2Options, public_name: Option<&str>) -> Result<BuiltTorrent> {
    validate_swarm_v2_opts(opts)?;
    if opts.protocol_version == TorrentVersion::V1 {
        let built = build_torrent(&opts.base)?;
        if opts.verify_after_build {
            let (_, _, files, _) = collect_input_files(&opts.base.input_path)?;
            let paths: Vec<PathBuf> = files.into_iter().map(|(p, _, _)| p).collect();
            let (ok, total) = built.metainfo.verify_pieces_against_paths(&paths)?;
            if ok != total {
                return Err(MonarrError::Policy(format!(
                    "post-build v1 piece verification failed ({ok}/{total} pieces valid)"
                )));
            }
        }
        return Ok(built);
    }

    if !opts.allow_bep52_experimental {
        return Err(MonarrError::Policy(
            "BEP-52 v2/hybrid creation requires explicit allow_bep52_experimental opt-in".into(),
        ));
    }
    if is_btn_target(&opts.base) {
        return Err(MonarrError::Policy(
            "BTN uploads require private BitTorrent v1 metainfo; v2/hybrid is blocked".into(),
        ));
    }

    let (mut name, is_dir, mut files, total_bytes) = collect_input_files(&opts.base.input_path)?;
    if let Some(alias) = public_name {
        if is_dir || files.len() != 1 {
            return Err(MonarrError::Policy(
                "expected a single imported file".into(),
            ));
        }
        name = alias.to_string();
        files[0].1 = vec![name.clone()];
    }
    let piece_length = opts
        .base
        .piece_length
        .unwrap_or_else(|| auto_piece_length(total_bytes));
    if !(MIN_PIECE_LENGTH..=MAX_PIECE_LENGTH).contains(&piece_length)
        || !piece_length.is_power_of_two()
    {
        return Err(MonarrError::Config(format!(
            "piece_length must be a power of two in {MIN_PIECE_LENGTH}..={MAX_PIECE_LENGTH}"
        )));
    }

    // Build deterministic BEP-52 file tree and piece layers via `monarr-metainfo::merkle`,
    // streaming each file once to feed both BEP-52 SHA-256 and (for Hybrid) BEP-3 SHA-1.
    let piece_len_usize = usize::try_from(piece_length)
        .map_err(|_| MonarrError::Config("piece_length exceeds addressable usize".into()))?;
    let is_hybrid = opts.protocol_version == TorrentVersion::Hybrid;
    let mut v1_hasher = Sha1::new();
    let mut v1_in_piece = 0usize;
    let mut pieces_v1 = Vec::new();
    let mut hybrid_entries = if is_hybrid && is_dir {
        Vec::with_capacity(files.len() * 2)
    } else {
        Vec::new()
    };

    let mut file_tree: BTreeMap<Vec<u8>, BencodeValue> = BTreeMap::new();
    let mut piece_layers: BTreeMap<Vec<u8>, BencodeValue> = BTreeMap::new();
    for (idx, (path, components, len)) in files.iter().enumerate() {
        let v1_state = if is_hybrid {
            Some((&mut v1_hasher, &mut v1_in_piece, &mut pieces_v1))
        } else {
            None
        };
        let hashed = hash_file_bep52_and_v1_checked(path, *len, piece_length, v1_state)?;
        insert_v2_file_tree_entry(&mut file_tree, components, *len, hashed.pieces_root)?;
        if let (Some(root), Some(layer_hashes)) = (hashed.pieces_root, hashed.piece_layer) {
            let mut raw_layer = Vec::with_capacity(layer_hashes.len() * 32);
            for h in layer_hashes {
                raw_layer.extend_from_slice(&h);
            }
            piece_layers.insert(root.to_vec(), BencodeValue::Bytes(raw_layer));
        }
        if is_hybrid && is_dir {
            hybrid_entries.push(HybridStreamEntry::File {
                components: components.clone(),
                len: *len,
            });
            let is_last = idx + 1 == files.len();
            let rem = *len % piece_length;
            if !is_last && *len > 0 && rem != 0 {
                let pad_len = piece_length - rem;
                feed_v1_padding(
                    &mut v1_hasher,
                    &mut v1_in_piece,
                    &mut pieces_v1,
                    piece_len_usize,
                    pad_len,
                );
                hybrid_entries.push(HybridStreamEntry::Padding { len: pad_len });
            }
        }
    }
    if is_hybrid && v1_in_piece > 0 {
        pieces_v1.extend_from_slice(&v1_hasher.finalize());
    }

    let mut info = BTreeMap::new();
    info.insert(b"file tree".to_vec(), BencodeValue::Dict(file_tree));
    info.insert(b"meta version".to_vec(), BencodeValue::Int(2));
    info.insert(b"name".to_vec(), BencodeValue::Bytes(name.into_bytes()));
    info.insert(
        b"piece length".to_vec(),
        BencodeValue::Int(piece_length as i64),
    );
    if opts.base.private {
        info.insert(b"private".to_vec(), BencodeValue::Int(1));
    }
    if let Some(ref src) = opts.base.source_tag {
        if !src.is_empty() {
            info.insert(
                b"source".to_vec(),
                BencodeValue::Bytes(src.as_bytes().to_vec()),
            );
        }
    }
    let entropy_val = if let Some(v) = opts.base.entropy {
        Some(v)
    } else if opts.base.randomize_entropy {
        Some(rand::rng().random_range(1_000_000_i64..=i64::MAX / 2))
    } else {
        None
    };
    if let Some(ev) = entropy_val {
        info.insert(b"entropy".to_vec(), BencodeValue::Int(ev));
    }

    if is_hybrid {
        if is_dir {
            let v1_file_entries = hybrid_entries
                .iter()
                .map(|entry| match entry {
                    HybridStreamEntry::File { components, len } => {
                        let mut d = BTreeMap::new();
                        d.insert(b"length".to_vec(), BencodeValue::Int(*len as i64));
                        d.insert(
                            b"path".to_vec(),
                            BencodeValue::List(
                                components
                                    .iter()
                                    .map(|p| BencodeValue::Bytes(p.as_bytes().to_vec()))
                                    .collect(),
                            ),
                        );
                        BencodeValue::Dict(d)
                    }
                    HybridStreamEntry::Padding { len } => {
                        let mut d = BTreeMap::new();
                        d.insert(b"attr".to_vec(), BencodeValue::Bytes(b"p".to_vec()));
                        d.insert(b"length".to_vec(), BencodeValue::Int(*len as i64));
                        d.insert(
                            b"path".to_vec(),
                            BencodeValue::List(vec![
                                BencodeValue::Bytes(b".pad".to_vec()),
                                BencodeValue::Bytes(len.to_string().into_bytes()),
                            ]),
                        );
                        BencodeValue::Dict(d)
                    }
                })
                .collect();
            info.insert(b"files".to_vec(), BencodeValue::List(v1_file_entries));
            info.insert(b"pieces".to_vec(), BencodeValue::Bytes(pieces_v1));
        } else {
            info.insert(b"length".to_vec(), BencodeValue::Int(total_bytes as i64));
            info.insert(b"pieces".to_vec(), BencodeValue::Bytes(pieces_v1));
        }
    }

    let mut root = BTreeMap::new();
    if let Some(primary) = opts.base.announce_urls.first() {
        root.insert(
            b"announce".to_vec(),
            BencodeValue::Bytes(primary.as_bytes().to_vec()),
        );
    }
    if opts.base.announce_urls.len() > 1 {
        let tiers = opts
            .base
            .announce_urls
            .iter()
            .map(|u| BencodeValue::List(vec![BencodeValue::Bytes(u.as_bytes().to_vec())]))
            .collect();
        root.insert(b"announce-list".to_vec(), BencodeValue::List(tiers));
    }
    root.insert(
        b"created by".to_vec(),
        BencodeValue::Bytes(opts.base.created_by.as_bytes().to_vec()),
    );
    root.insert(
        b"creation date".to_vec(),
        BencodeValue::Int(Utc::now().timestamp()),
    );
    if let Some(ref comment) = opts.base.comment {
        root.insert(
            b"comment".to_vec(),
            BencodeValue::Bytes(comment.as_bytes().to_vec()),
        );
    }
    root.insert(b"info".to_vec(), BencodeValue::Dict(info));
    root.insert(b"piece layers".to_vec(), BencodeValue::Dict(piece_layers));

    let bytes = BencodeValue::Dict(root).encode();
    let metainfo = TorrentMetainfo::from_bytes(&bytes)?;
    if metainfo.protocol_version != opts.protocol_version {
        return Err(MonarrError::Internal(format!(
            "emitted metainfo version {:?} did not match requested {:?}",
            metainfo.protocol_version, opts.protocol_version
        )));
    }
    if opts.verify_after_build {
        let content_paths: Vec<PathBuf> = files.into_iter().map(|(p, _, _)| p).collect();
        if opts.protocol_version == TorrentVersion::Hybrid {
            let (v1_ok, v1_total) = metainfo.verify_pieces_against_paths(&content_paths)?;
            if v1_ok != v1_total {
                return Err(MonarrError::Policy(format!(
                    "post-build hybrid v1 piece verification failed ({v1_ok}/{v1_total})"
                )));
            }
        }
        let (v2_ok, v2_total) = metainfo.verify_v2_merkle_against_paths(&content_paths)?;
        if v2_ok != v2_total {
            return Err(MonarrError::Policy(format!(
                "post-build BEP-52 Merkle verification failed ({v2_ok}/{v2_total})"
            )));
        }
    }
    Ok(BuiltTorrent { metainfo, bytes })
}

fn build_top_level_updates(
    opts: &TorrentAnnounceEditOptions,
) -> BTreeMap<Vec<u8>, Option<BencodeValue>> {
    let mut updates = BTreeMap::new();
    if let Some(ref tiers) = opts.announce_tiers {
        let clean_tiers: Vec<Vec<String>> = tiers
            .iter()
            .map(|tier| {
                tier.iter()
                    .map(|u| u.trim().to_string())
                    .filter(|u| !u.is_empty())
                    .collect::<Vec<_>>()
            })
            .filter(|t| !t.is_empty())
            .collect();
        if let Some(primary) = clean_tiers.first().and_then(|t| t.first()) {
            updates.insert(
                b"announce".to_vec(),
                Some(BencodeValue::Bytes(primary.as_bytes().to_vec())),
            );
            let encoded_tiers = clean_tiers
                .iter()
                .map(|tier| {
                    BencodeValue::List(
                        tier.iter()
                            .map(|u| BencodeValue::Bytes(u.as_bytes().to_vec()))
                            .collect(),
                    )
                })
                .collect();
            updates.insert(
                b"announce-list".to_vec(),
                Some(BencodeValue::List(encoded_tiers)),
            );
        } else {
            updates.insert(b"announce".to_vec(), None);
            updates.insert(b"announce-list".to_vec(), None);
        }
    } else if let Some(ref urls) = opts.announce_urls {
        let clean: Vec<String> = urls
            .iter()
            .map(|u| u.trim().to_string())
            .filter(|u| !u.is_empty())
            .collect();
        if let Some(primary) = clean.first() {
            updates.insert(
                b"announce".to_vec(),
                Some(BencodeValue::Bytes(primary.as_bytes().to_vec())),
            );
            if clean.len() > 1 {
                let tiers = clean
                    .iter()
                    .map(|u| BencodeValue::List(vec![BencodeValue::Bytes(u.as_bytes().to_vec())]))
                    .collect();
                updates.insert(b"announce-list".to_vec(), Some(BencodeValue::List(tiers)));
            } else {
                updates.insert(b"announce-list".to_vec(), None);
            }
        } else {
            updates.insert(b"announce".to_vec(), None);
            updates.insert(b"announce-list".to_vec(), None);
        }
    }
    if let Some(ref comment_opt) = opts.comment {
        updates.insert(
            b"comment".to_vec(),
            comment_opt
                .as_deref()
                .map(|c| BencodeValue::Bytes(c.as_bytes().to_vec())),
        );
    }
    if let Some(ref created_by_opt) = opts.created_by {
        updates.insert(
            b"created by".to_vec(),
            created_by_opt
                .as_deref()
                .map(|c| BencodeValue::Bytes(c.as_bytes().to_vec())),
        );
    }
    if let Some(ref url_list) = opts.url_list {
        let clean: Vec<String> = url_list
            .iter()
            .map(|u| u.trim().to_string())
            .filter(|u| !u.is_empty())
            .collect();
        if clean.is_empty() {
            updates.insert(b"url-list".to_vec(), None);
        } else if clean.len() == 1 {
            updates.insert(
                b"url-list".to_vec(),
                Some(BencodeValue::Bytes(clean[0].as_bytes().to_vec())),
            );
        } else {
            let encoded = clean
                .into_iter()
                .map(|u| BencodeValue::Bytes(u.as_bytes().to_vec()))
                .collect();
            updates.insert(b"url-list".to_vec(), Some(BencodeValue::List(encoded)));
        }
    }
    updates
}

/// Parse `"v1" | "v2" | "hybrid"` (case-insensitive) for CLI/control parity.
pub fn parse_torrent_format(raw: &str) -> Result<TorrentVersion> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "" | "v1" => Ok(TorrentVersion::V1),
        "v2" => Ok(TorrentVersion::V2),
        "hybrid" => Ok(TorrentVersion::Hybrid),
        other => Err(MonarrError::Parse(format!(
            "invalid torrent format '{other}'; expected v1, v2, or hybrid"
        ))),
    }
}

/// Unified V1/V2/Hybrid creation entrypoint shared by CLI and control-plane handlers.
pub fn build_torrent_with_format(
    base: MakeTorrentOptions,
    format: &str,
    allow_bep52_experimental: bool,
    verify_after_build: bool,
) -> Result<BuiltTorrent> {
    let protocol_version = parse_torrent_format(format)?;
    if protocol_version == TorrentVersion::V1 {
        let built = build_torrent(&base)?;
        if verify_after_build {
            let parsed = TorrentMetainfo::from_bytes(&built.bytes)?;
            let paths: Vec<PathBuf> = if base.input_path.is_file() {
                vec![base.input_path.clone()]
            } else {
                parsed
                    .files
                    .iter()
                    .filter(|f| !f.is_padding)
                    .map(|f| base.input_path.join(&f.relative_path))
                    .collect()
            };
            let (good, total) = parsed.verify_pieces_against_paths(&paths)?;
            if total == 0 || good != total {
                return Err(MonarrError::Storage(format!(
                    "post-build V1 verification failed ({good}/{total} pieces)"
                )));
            }
        }
        return Ok(built);
    }
    build_torrent_v2(&MakeTorrentV2Options {
        base,
        protocol_version,
        allow_bep52_experimental,
        verify_after_build,
    })
}

fn compute_info_content_edits(
    info_map: &BTreeMap<Vec<u8>, BencodeValue>,
    opts: &TorrentAnnounceEditOptions,
) -> (BTreeMap<Vec<u8>, BencodeValue>, Vec<String>) {
    let mut updated = info_map.clone();
    let mut changed = Vec::new();

    if let Some(priv_flag) = opts.set_private {
        let current = info_map
            .get(b"private".as_slice())
            .and_then(BencodeValue::as_int)
            == Some(1);
        if priv_flag != current {
            if priv_flag {
                updated.insert(b"private".to_vec(), BencodeValue::Int(1));
            } else {
                updated.remove(b"private".as_slice());
            }
            changed.push("private".to_string());
        }
    }
    if let Some(ref src_opt) = opts.set_source_tag {
        let desired = src_opt
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.as_bytes().to_vec());
        let current = info_map
            .get(b"source".as_slice())
            .and_then(BencodeValue::as_bytes)
            .map(ToOwned::to_owned);
        if desired != current {
            match desired {
                Some(bytes) => {
                    updated.insert(b"source".to_vec(), BencodeValue::Bytes(bytes));
                }
                None => {
                    updated.remove(b"source".as_slice());
                }
            }
            changed.push("source".to_string());
        }
    }
    if let Some(ref new_name) = opts.set_name {
        let desired = new_name.as_bytes().to_vec();
        let current_name = info_map
            .get(b"name".as_slice())
            .and_then(BencodeValue::as_bytes);
        let current_utf8 = info_map
            .get(b"name.utf-8".as_slice())
            .and_then(BencodeValue::as_bytes);
        let effective_current = current_utf8.or(current_name).map(ToOwned::to_owned);
        let name_differs = current_name != Some(desired.as_slice());
        let utf8_differs = current_utf8.is_some_and(|b| b != desired.as_slice());
        if name_differs || utf8_differs {
            updated.insert(b"name".to_vec(), BencodeValue::Bytes(desired.clone()));
            if name_differs {
                changed.push("name".to_string());
            }
            if utf8_differs {
                updated.remove(b"name.utf-8".as_slice());
                changed.push("name.utf-8".to_string());
            }
            // Keep BEP-52 single-file `info["file tree"]` root key synchronized with `name`.
            if !info_map.contains_key(b"files".as_slice()) {
                if let Some(BencodeValue::Dict(ref mut tree)) =
                    updated.get_mut(b"file tree".as_slice())
                {
                    if tree.len() == 1 {
                        let single_key = tree.keys().next().cloned();
                        if let Some(old_key) = single_key {
                            let is_root_leaf = tree
                                .get(&old_key)
                                .and_then(BencodeValue::as_dict)
                                .is_some_and(|node| {
                                    node.len() == 1 && node.contains_key(b"".as_slice())
                                });
                            if is_root_leaf
                                && effective_current.as_deref() == Some(old_key.as_slice())
                                && old_key != desired
                            {
                                if let Some(leaf_val) = tree.remove(&old_key) {
                                    tree.insert(desired, leaf_val);
                                    changed.push("file tree".to_string());
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    if let Some(entropy_opt) = opts.set_entropy {
        let current = info_map
            .get(b"entropy".as_slice())
            .and_then(BencodeValue::as_int);
        if entropy_opt != current {
            match entropy_opt {
                Some(val) => {
                    updated.insert(b"entropy".to_vec(), BencodeValue::Int(val));
                }
                None => {
                    updated.remove(b"entropy".as_slice());
                }
            }
            changed.push("entropy".to_string());
        }
    }

    (updated, changed)
}

fn check_edit_isolation(
    orig_meta: &TorrentMetainfo,
    opts: &TorrentAnnounceEditOptions,
) -> Result<()> {
    if orig_meta.source.as_deref().is_some_and(is_swarm_source)
        || opts
            .set_source_tag
            .as_ref()
            .and_then(|s| s.as_deref())
            .is_some_and(is_swarm_source)
    {
        return Err(MonarrError::Policy(
            "MONARR-SWARM metainfo must be rebuilt through the verified Hybrid builder".into(),
        ));
    }
    Ok(())
}

/// Preview what an edit would change — reporting every modified `info` content key and
/// projected v1/v2 infohash BEFORE publishing.
pub fn inspect_torrent_edit_diff(
    raw_torrent: &[u8],
    opts: &TorrentAnnounceEditOptions,
) -> Result<TorrentEditPreview> {
    let orig_meta = TorrentMetainfo::from_bytes(raw_torrent)?;
    check_edit_isolation(&orig_meta, opts)?;
    let (root, _) = decode_with_raw_info(raw_torrent)?;
    let BencodeValue::Dict(mut root_map) = root else {
        return Err(MonarrError::Parse(
            "torrent root must be a bencode dictionary".into(),
        ));
    };
    let info_map = root_map
        .get(b"info".as_slice())
        .and_then(BencodeValue::as_dict)
        .ok_or_else(|| MonarrError::Parse("torrent missing 'info' dictionary".into()))?;
    let (updated_info, changed_info_keys) = compute_info_content_edits(info_map, opts);
    if changed_info_keys.is_empty() {
        return Ok(TorrentEditPreview {
            original_info_hash_v1_hex: orig_meta.info_hash_v1_hex.clone(),
            projected_info_hash_v1_hex: orig_meta.info_hash_v1_hex,
            original_info_hash_v2_hex: orig_meta.info_hash_v2_hex.clone(),
            projected_info_hash_v2_hex: orig_meta.info_hash_v2_hex,
            changed_info_keys,
            would_change_infohash: false,
            blocked_by_announce_only_policy: false,
        });
    }

    for (k, v_opt) in build_top_level_updates(opts) {
        match v_opt {
            Some(v) => {
                root_map.insert(k, v);
            }
            None => {
                root_map.remove(&k);
            }
        }
    }
    root_map.insert(b"info".to_vec(), BencodeValue::Dict(updated_info));
    let projected_bytes = BencodeValue::Dict(root_map).encode();
    let projected_meta = TorrentMetainfo::from_bytes(&projected_bytes)?;
    let would_change_infohash = projected_meta.info_hash_v1 != orig_meta.info_hash_v1
        || projected_meta.info_hash_v2 != orig_meta.info_hash_v2;
    Ok(TorrentEditPreview {
        original_info_hash_v1_hex: orig_meta.info_hash_v1_hex,
        projected_info_hash_v1_hex: projected_meta.info_hash_v1_hex,
        original_info_hash_v2_hex: orig_meta.info_hash_v2_hex,
        projected_info_hash_v2_hex: projected_meta.info_hash_v2_hex,
        changed_info_keys,
        would_change_infohash,
        blocked_by_announce_only_policy: would_change_infohash && !opts.allow_infohash_change,
    })
}

/// Edit top-level announce/comment metadata while preserving the **exact raw bencoded `info`
/// dictionary bytes** for announce-only edits. Any requested content-key or infohash change fails
/// closed with a clear list of changed keys unless `opts.allow_infohash_change` is explicitly set.
pub fn edit_torrent_announce(
    raw_torrent: &[u8],
    opts: &TorrentAnnounceEditOptions,
) -> Result<EditedTorrent> {
    let orig_meta = TorrentMetainfo::from_bytes(raw_torrent)?;
    check_edit_isolation(&orig_meta, opts)?;
    let (root, raw_info_opt) = decode_with_raw_info(raw_torrent)?;
    let orig_raw_info = raw_info_opt
        .ok_or_else(|| MonarrError::Parse("torrent missing 'info' dictionary".into()))?;
    let BencodeValue::Dict(mut root_map) = root else {
        return Err(MonarrError::Parse(
            "torrent root must be a bencode dictionary".into(),
        ));
    };
    let info_map = root_map
        .get(b"info".as_slice())
        .and_then(BencodeValue::as_dict)
        .ok_or_else(|| MonarrError::Parse("torrent missing 'info' dictionary".into()))?;

    let (updated_info, changed_info_keys) = compute_info_content_edits(info_map, opts);
    let top_updates = build_top_level_updates(opts);

    if changed_info_keys.is_empty() {
        let bytes = rewrite_torrent_preserving_raw_info(raw_torrent, &top_updates)?;
        let (_, new_raw_info) = decode_with_raw_info(&bytes)?;
        let new_meta = TorrentMetainfo::from_bytes(&bytes)?;
        if new_raw_info != Some(orig_raw_info)
            || new_meta.info_hash_v1 != orig_meta.info_hash_v1
            || new_meta.info_hash_v2 != orig_meta.info_hash_v2
        {
            return Err(MonarrError::Policy(
                "announce-only edit unexpectedly altered raw info bytes or infohash; aborted fail-closed".into(),
            ));
        }
        return Ok(EditedTorrent {
            bytes,
            original_info_hash_v1_hex: orig_meta.info_hash_v1_hex,
            new_info_hash_v1_hex: new_meta.info_hash_v1_hex.clone(),
            original_info_hash_v2_hex: orig_meta.info_hash_v2_hex,
            new_info_hash_v2_hex: new_meta.info_hash_v2_hex.clone(),
            metainfo: new_meta,
            info_bytes_preserved: true,
            infohash_changed: false,
            changed_info_keys: Vec::new(),
        });
    }

    if !opts.allow_infohash_change {
        return Err(MonarrError::Policy(format!(
            "announce-only edit refused fail-closed: content key(s) [{}] would change infohash (review diff and set allow_infohash_change=true to publish)",
            changed_info_keys.join(", ")
        )));
    }

    for (k, v_opt) in top_updates {
        match v_opt {
            Some(v) => {
                root_map.insert(k, v);
            }
            None => {
                root_map.remove(&k);
            }
        }
    }
    root_map.insert(b"info".to_vec(), BencodeValue::Dict(updated_info));
    let bytes = BencodeValue::Dict(root_map).encode();
    let new_meta = TorrentMetainfo::from_bytes(&bytes)?;
    let infohash_changed = new_meta.info_hash_v1 != orig_meta.info_hash_v1
        || new_meta.info_hash_v2 != orig_meta.info_hash_v2;
    Ok(EditedTorrent {
        bytes,
        original_info_hash_v1_hex: orig_meta.info_hash_v1_hex,
        new_info_hash_v1_hex: new_meta.info_hash_v1_hex.clone(),
        original_info_hash_v2_hex: orig_meta.info_hash_v2_hex,
        new_info_hash_v2_hex: new_meta.info_hash_v2_hex.clone(),
        metainfo: new_meta,
        info_bytes_preserved: false,
        infohash_changed,
        changed_info_keys,
    })
}

fn hash_files_checked(files: &[(PathBuf, Vec<String>, u64)], piece_length: u64) -> Result<Vec<u8>> {
    let mut pieces_bytes = Vec::new();
    let mut hasher = Sha1::new();
    let mut in_piece = 0usize;
    let piece_len_usize = usize::try_from(piece_length)
        .map_err(|_| MonarrError::Config("piece_length exceeds addressable usize".into()))?;
    let mut buf = vec![0u8; 64 * 1024];

    for (path, _, expected_len) in files {
        let mut f = File::open(path)?;
        let mut file_read: u64 = 0;
        loop {
            let max_read = buf.len().min(piece_len_usize - in_piece);
            let n = f.read(&mut buf[..max_read])?;
            if n == 0 {
                break;
            }
            file_read = file_read
                .checked_add(n as u64)
                .ok_or_else(|| MonarrError::Storage("hashed byte count overflow".into()))?;
            if file_read > *expected_len {
                return Err(MonarrError::Storage(format!(
                    "file '{}' grew during hashing (expected {} bytes, read > {})",
                    path.display(),
                    expected_len,
                    expected_len
                )));
            }
            hasher.update(&buf[..n]);
            in_piece += n;
            if in_piece == piece_len_usize {
                pieces_bytes.extend_from_slice(&hasher.finalize_reset());
                in_piece = 0;
            }
        }
        if file_read != *expected_len {
            return Err(MonarrError::Storage(format!(
                "file '{}' changed size during hashing (expected {} bytes, read {} bytes)",
                path.display(),
                expected_len,
                file_read
            )));
        }
    }
    if in_piece > 0 {
        pieces_bytes.extend_from_slice(&hasher.finalize());
    }
    Ok(pieces_bytes)
}

#[derive(Clone)]
pub struct MakerEngine {
    cfg: MakerConfig,
}

impl MakerEngine {
    pub fn new(cfg: MakerConfig) -> Self {
        Self { cfg }
    }

    pub fn make_with_defaults(
        &self,
        input_path: &Path,
        announce: Option<String>,
    ) -> Result<BuiltTorrent> {
        let mut urls = self.cfg.default_announce_urls.clone();
        if let Some(a) = announce {
            urls.insert(0, a);
        }
        build_torrent(&MakeTorrentOptions {
            input_path: input_path.to_path_buf(),
            announce_urls: urls,
            private: self.cfg.default_private,
            piece_length: None,
            source_tag: self.cfg.default_source.clone(),
            entropy: None,
            randomize_entropy: self
                .cfg
                .default_source
                .as_deref()
                .map(|s| s.eq_ignore_ascii_case("BTN"))
                .unwrap_or(false),
            comment: None,
            created_by: self.cfg.created_by.clone(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn builds_valid_private_multi_file_torrent_and_verifies_pieces() {
        let dir = tempdir().unwrap();
        let release = dir.path().join("My.Release.2024");
        std::fs::create_dir_all(&release).unwrap();
        let f1 = release.join("episode1.mkv");
        let f2 = release.join("episode2.mkv");
        std::fs::write(&f1, vec![0x11u8; 20_000]).unwrap();
        std::fs::write(&f2, vec![0x22u8; 25_000]).unwrap();

        let opts = MakeTorrentOptions {
            input_path: release.clone(),
            announce_urls: vec!["https://private.tracker/announce".into()],
            private: true,
            piece_length: Some(16_384),
            source_tag: Some("MONARR".into()),
            entropy: Some(424242),
            randomize_entropy: false,
            comment: Some("Built by Monarr".into()),
            created_by: "Monarr/0.1.0".into(),
        };
        let built = build_torrent(&opts).unwrap();

        // Persist .torrent bytes to disk and read back via independent metainfo & bencode parsers.
        let torrent_path = dir.path().join("My.Release.2024.torrent");
        std::fs::write(&torrent_path, &built.bytes).unwrap();
        let persisted = std::fs::read(&torrent_path).unwrap();
        assert_eq!(persisted, built.bytes);

        let parsed = TorrentMetainfo::from_bytes(&persisted).unwrap();
        let root = monarr_metainfo::bencode::decode_strict(&persisted).unwrap();
        let info = root.dict_get("info").unwrap();

        // Private flag, tracker URL, and metadata fields.
        assert!(parsed.is_private);
        assert_eq!(
            info.dict_get("private").and_then(BencodeValue::as_int),
            Some(1)
        );
        assert_eq!(
            parsed.announce.as_deref(),
            Some("https://private.tracker/announce")
        );
        assert_eq!(
            parsed.announce_tiers(),
            vec![vec!["https://private.tracker/announce".to_string()]]
        );
        assert_eq!(
            root.dict_get("announce").and_then(BencodeValue::as_str),
            Some("https://private.tracker/announce")
        );
        assert_eq!(parsed.source.as_deref(), Some("MONARR"));
        assert_eq!(parsed.comment.as_deref(), Some("Built by Monarr"));
        assert_eq!(parsed.created_by.as_deref(), Some("Monarr/0.1.0"));

        // Exact ordered multi-file payload layout.
        assert!(!parsed.is_single_file);
        assert_eq!(parsed.name, "My.Release.2024");
        assert_eq!(parsed.piece_length, 16_384);
        assert_eq!(parsed.total_size, 45_000);
        assert_eq!(parsed.files.len(), 2);
        assert_eq!(parsed.files[0].relative_path, PathBuf::from("episode1.mkv"));
        assert_eq!(parsed.files[0].length, 20_000);
        assert_eq!(parsed.files[1].relative_path, PathBuf::from("episode2.mkv"));
        assert_eq!(parsed.files[1].length, 25_000);

        let bencode_files = info
            .dict_get("files")
            .and_then(BencodeValue::as_list)
            .unwrap();
        assert_eq!(bencode_files.len(), 2);
        assert_eq!(
            bencode_files[0]
                .dict_get("length")
                .and_then(BencodeValue::as_int),
            Some(20_000)
        );
        assert_eq!(
            bencode_files[0]
                .dict_get("path")
                .and_then(BencodeValue::as_list)
                .map(|p| p
                    .iter()
                    .filter_map(BencodeValue::as_str)
                    .collect::<Vec<_>>()),
            Some(vec!["episode1.mkv"])
        );
        assert_eq!(
            bencode_files[1]
                .dict_get("length")
                .and_then(BencodeValue::as_int),
            Some(25_000)
        );
        assert_eq!(
            bencode_files[1]
                .dict_get("path")
                .and_then(BencodeValue::as_list)
                .map(|p| p
                    .iter()
                    .filter_map(BencodeValue::as_str)
                    .collect::<Vec<_>>()),
            Some(vec!["episode2.mkv"])
        );

        // Deterministic identity across repeated builds with fixed entropy.
        assert_eq!(parsed.info_hash_v1, built.metainfo.info_hash_v1);
        assert_eq!(parsed.info_hash_v1_hex, built.metainfo.info_hash_v1_hex);
        let rebuilt = build_torrent(&opts).unwrap();
        assert_eq!(rebuilt.metainfo.info_hash_v1, parsed.info_hash_v1);
        assert_eq!(rebuilt.metainfo.info_hash_v1_hex, parsed.info_hash_v1_hex);
        assert_eq!(rebuilt.metainfo.pieces_v1, parsed.pieces_v1);

        // All 3 pieces including boundary-spanning piece 1 (3,616 B from f1 + 12,768 B from f2).
        assert_eq!(parsed.pieces_v1.len(), 3);
        let mut expected_p1 = Vec::with_capacity(16_384);
        expected_p1.extend_from_slice(&[0x11u8; 3_616]);
        expected_p1.extend_from_slice(&[0x22u8; 12_768]);
        assert_eq!(
            parsed.pieces_v1[0].as_slice(),
            Sha1::digest([0x11u8; 16_384]).as_slice()
        );
        assert_eq!(
            parsed.pieces_v1[1].as_slice(),
            Sha1::digest(&expected_p1).as_slice()
        );
        assert_eq!(
            parsed.pieces_v1[2].as_slice(),
            Sha1::digest([0x22u8; 12_232]).as_slice()
        );

        let (ok, total) = parsed
            .verify_pieces_against_paths(&[f1.clone(), f2.clone()])
            .unwrap();
        assert_eq!(total, 3);
        assert_eq!(ok, total);

        // Negative control: replace second source with same-length altered bytes.
        // Piece 0 (wholly in episode1.mkv) stays valid; boundary piece 1 and piece 2 fail.
        std::fs::write(&f2, vec![0x99u8; 25_000]).unwrap();
        let (corrupt_ok, corrupt_total) = parsed.verify_pieces_against_paths(&[f1, f2]).unwrap();
        assert_eq!(corrupt_total, 3);
        assert_eq!(corrupt_ok, 1);
    }

    #[test]
    fn btn_preset_embeds_private_source_and_random_entropy() {
        let dir = tempdir().unwrap();
        let f = dir
            .path()
            .join("Show.S01E01.1080p.WEB-DL.DDP5.1.H.264-NTb.mkv");
        std::fs::write(&f, vec![0x33u8; 32_768]).unwrap();

        let opts1 = MakeTorrentOptions::btn_preset(
            f.clone(),
            vec!["https://landof.tv/announce".into()],
            "Monarr/0.1.0".into(),
        );
        let opts2 = MakeTorrentOptions::btn_preset(
            f,
            vec!["https://landof.tv/announce".into()],
            "Monarr/0.1.0".into(),
        );
        let b1 = build_torrent(&opts1).unwrap();
        let b2 = build_torrent(&opts2).unwrap();

        assert!(b1.metainfo.is_private);
        assert_eq!(b1.metainfo.source.as_deref(), Some("BTN"));
        assert_ne!(
            b1.metainfo.info_hash_v1_hex, b2.metainfo.info_hash_v1_hex,
            "BTN preset must inject distinct random info.entropy"
        );
        let root = monarr_metainfo::bencode::decode(&b1.bytes).unwrap();
        let info = root
            .as_dict()
            .unwrap()
            .get(b"info".as_slice())
            .unwrap()
            .as_dict()
            .unwrap();
        assert!(matches!(info.get(b"entropy".as_slice()), Some(BencodeValue::Int(v)) if *v > 0));
    }

    #[test]
    fn btn_upload_preflight_catches_junk_nested_folders_charset_and_banned_groups() {
        let dir = tempdir().unwrap();
        let bad_season = dir.path().join("Season 1");
        let nested = bad_season.join("Extras");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(bad_season.join("ep1.mkv"), b"vid").unwrap();
        std::fs::write(bad_season.join("release.nfo"), b"nfo").unwrap();

        let rep =
            validate_btn_upload_preflight(&bad_season, "Show S01! 1080p-MeGusta", true).unwrap();
        assert!(!rep.ok);
        assert!(rep.errors.iter().any(|e| e.contains("charset")));
        assert!(rep.errors.iter().any(|e| e.contains("forbidden on BTN")));
        assert!(rep.errors.iter().any(|e| e.contains("Season X")));
        assert!(rep.errors.iter().any(|e| e.contains("nested folder")));
        assert!(rep.errors.iter().any(|e| e.contains("forbidden file")));

        let good_pack = dir
            .path()
            .join("Show.S01.1080p.AMZN.WEB-DL.DDP5.1.H.264-NTb");
        std::fs::create_dir_all(&good_pack).unwrap();
        std::fs::write(
            good_pack.join("Show.S01E01.1080p.AMZN.WEB-DL.DDP5.1.H.264-NTb.mkv"),
            b"vid",
        )
        .unwrap();
        let rep_ok = validate_btn_upload_preflight(
            &good_pack,
            "Show.S01.1080p.AMZN.WEB-DL.DDP5.1.H.264-NTb",
            true,
        )
        .unwrap();
        assert!(rep_ok.ok, "unexpected errors: {:?}", rep_ok.errors);
    }

    #[test]
    fn btn_upload_preflight_scopes_disc_layout_to_disc_subtree_only() {
        let dir = tempdir().unwrap();
        let pack = dir.path().join("Show.S01.1080p.BluRay.AVC-Grp");
        // BDMV (valid disc layout) + sibling Extras folder (must still be rejected!).
        std::fs::create_dir_all(pack.join("BDMV").join("STREAM")).unwrap();
        std::fs::write(
            pack.join("BDMV").join("STREAM").join("00000.m2ts"),
            b"stream",
        )
        .unwrap();
        std::fs::create_dir_all(pack.join("Extras")).unwrap();
        std::fs::write(pack.join("Extras").join("extra.mkv"), b"vid").unwrap();

        let rep =
            validate_btn_upload_preflight(&pack, "Show.S01.1080p.BluRay.AVC-Grp", true).unwrap();
        assert!(
            !rep.ok,
            "sibling Extras folder beside BDMV must fail preflight"
        );
        assert_eq!(
            rep.errors.len(),
            1,
            "expected only Extras to be flagged, got: {:?}",
            rep.errors
        );
        assert!(
            rep.errors[0].contains("nested folder") && rep.errors[0].contains("Extras"),
            "expected nested folder error for Extras, got: {:?}",
            rep.errors
        );

        // Pure BDMV layout without sibling non-disc folders passes cleanly.
        let clean_disc = dir.path().join("Show.S02.1080p.BluRay.AVC-Grp");
        std::fs::create_dir_all(clean_disc.join("BDMV").join("STREAM")).unwrap();
        std::fs::write(
            clean_disc.join("BDMV").join("STREAM").join("00000.m2ts"),
            b"stream",
        )
        .unwrap();
        let rep_clean =
            validate_btn_upload_preflight(&clean_disc, "Show.S02.1080p.BluRay.AVC-Grp", true)
                .unwrap();
        assert!(
            rep_clean.ok,
            "unexpected errors for pure BDMV pack: {:?}",
            rep_clean.errors
        );
    }

    #[test]
    fn build_torrent_enforces_piece_length_upper_bound() {
        let dir = tempdir().unwrap();
        let f = dir.path().join("demo.mkv");
        std::fs::write(&f, vec![0xABu8; 32_768]).unwrap();

        for bad_pl in [0u64, 8_192, 24_576, MAX_PIECE_LENGTH * 2, 1u64 << 63] {
            let err = build_torrent(&MakeTorrentOptions {
                input_path: f.clone(),
                announce_urls: vec![],
                private: true,
                piece_length: Some(bad_pl),
                source_tag: None,
                entropy: None,
                randomize_entropy: false,
                comment: None,
                created_by: "Monarr/0.1.0".into(),
            })
            .unwrap_err();
            assert!(
                matches!(err, MonarrError::Config(_)),
                "expected Config error for piece_length={bad_pl}, got {err}"
            );
        }

        // Exact boundaries MIN_PIECE_LENGTH and MAX_PIECE_LENGTH must succeed.
        for ok_pl in [MIN_PIECE_LENGTH, MAX_PIECE_LENGTH] {
            let built = build_torrent(&MakeTorrentOptions {
                input_path: f.clone(),
                announce_urls: vec![],
                private: true,
                piece_length: Some(ok_pl),
                source_tag: None,
                entropy: None,
                randomize_entropy: false,
                comment: None,
                created_by: "Monarr/0.1.0".into(),
            })
            .unwrap();
            assert_eq!(built.metainfo.piece_length, ok_pl);
        }
    }

    #[test]
    fn hash_files_checked_detects_toctou_size_growth_and_shrinkage() {
        let dir = tempdir().unwrap();
        let f = dir.path().join("ep.mkv");
        std::fs::write(&f, vec![0x55u8; 4096]).unwrap();

        // Exact length succeeds.
        let ok = hash_files_checked(&[(f.clone(), vec!["ep.mkv".into()], 4096)], 16_384).unwrap();
        assert_eq!(ok.len(), 20);

        // File grew compared to sizing pass (actual 4096 > expected 2048).
        let err_grew =
            hash_files_checked(&[(f.clone(), vec!["ep.mkv".into()], 2048)], 16_384).unwrap_err();
        assert!(err_grew.to_string().contains("grew during hashing"));

        // File shrank compared to sizing pass (actual 4096 < expected 8192).
        let err_shrank =
            hash_files_checked(&[(f, vec!["ep.mkv".into()], 8192)], 16_384).unwrap_err();
        assert!(err_shrank.to_string().contains("changed size"));
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_walkdir_entries_return_error_instead_of_silently_skipping() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempdir().unwrap();
        let pack = dir.path().join("Show.S01.1080p.WEB-DL-Grp");
        let locked = pack.join("LockedSub");
        std::fs::create_dir_all(&locked).unwrap();
        std::fs::write(pack.join("ep1.mkv"), b"video").unwrap();
        std::fs::write(locked.join("bad.nfo"), b"nfo").unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();

        // When running as root (UID 0), chmod 000 is still readable; detect dynamically.
        let can_still_read = std::fs::read_dir(&locked).is_ok();
        if !can_still_read {
            let preflight_err =
                validate_btn_upload_preflight(&pack, "Show.S01.1080p.WEB-DL-Grp", true)
                    .unwrap_err();
            assert!(
                preflight_err.to_string().contains("failed walking"),
                "expected walk error, got {preflight_err}"
            );

            let build_err = build_torrent(&MakeTorrentOptions {
                input_path: pack.clone(),
                announce_urls: vec![],
                private: true,
                piece_length: Some(16_384),
                source_tag: None,
                entropy: None,
                randomize_entropy: false,
                comment: None,
                created_by: "Monarr/0.1.0".into(),
            })
            .unwrap_err();
            assert!(
                build_err.to_string().contains("failed walking"),
                "expected walk error, got {build_err}"
            );
        }

        // Restore permissions so tempdir cleanup succeeds cleanly.
        let _ = std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755));
    }

    #[test]
    fn edit_torrent_announce_preserves_raw_info_and_infohash_and_blocks_content_key_changes() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("Film.2026.1080p.BluRay.mkv");
        std::fs::write(&file, vec![0x42u8; 40_000]).unwrap();

        let built = build_torrent(&MakeTorrentOptions {
            input_path: file.clone(),
            announce_urls: vec!["https://old.tracker/announce".into()],
            private: true,
            piece_length: Some(16_384),
            source_tag: Some("ORIG".into()),
            entropy: Some(987_654),
            randomize_entropy: false,
            comment: Some("initial".into()),
            created_by: "Monarr/0.1.0".into(),
        })
        .unwrap();

        // Inject an opaque custom key inside `info` to verify byte-exact preservation.
        let (mut root, _) = decode_with_raw_info(&built.bytes).unwrap();
        if let BencodeValue::Dict(ref mut root_map) = root {
            if let Some(BencodeValue::Dict(ref mut info_map)) = root_map.get_mut(b"info".as_slice())
            {
                info_map.insert(
                    b"x_custom_maker_tag".to_vec(),
                    BencodeValue::Bytes(vec![0xCA, 0xFE, 0xBA, 0xBE]),
                );
            }
        }
        let custom_torrent = root.encode();
        let (_, orig_raw_info) = decode_with_raw_info(&custom_torrent).unwrap();
        let orig_meta = TorrentMetainfo::from_bytes(&custom_torrent).unwrap();

        // 1) Pure announce + comment + created_by edit (plus no-op set_private=true) preserves raw_info byte-for-byte.
        let announce_only = TorrentAnnounceEditOptions {
            announce_urls: Some(vec![
                "https://new-primary.tracker/announce".into(),
                "https://backup.tracker/announce".into(),
            ]),
            comment: Some(Some("announce-edited".into())),
            created_by: Some(Some("Monarr/edit".into())),
            set_private: Some(true),
            ..Default::default()
        };
        let preview_ok = inspect_torrent_edit_diff(&custom_torrent, &announce_only).unwrap();
        assert!(!preview_ok.would_change_infohash);
        assert!(preview_ok.changed_info_keys.is_empty());
        assert!(!preview_ok.blocked_by_announce_only_policy);

        let edited = edit_torrent_announce(&custom_torrent, &announce_only).unwrap();
        let (_, new_raw_info) = decode_with_raw_info(&edited.bytes).unwrap();
        assert_eq!(
            new_raw_info, orig_raw_info,
            "raw bencoded info dictionary bytes must remain byte-identical"
        );
        assert!(edited.info_bytes_preserved);
        assert!(!edited.infohash_changed);
        assert!(edited.changed_info_keys.is_empty());
        assert_eq!(edited.new_info_hash_v1_hex, orig_meta.info_hash_v1_hex);
        assert_eq!(
            edited.metainfo.announce.as_deref(),
            Some("https://new-primary.tracker/announce")
        );
        assert_eq!(
            edited.metainfo.announce_tiers(),
            vec![
                vec!["https://new-primary.tracker/announce".to_string()],
                vec!["https://backup.tracker/announce".to_string()],
            ]
        );
        assert_eq!(edited.metainfo.comment.as_deref(), Some("announce-edited"));
        assert_eq!(edited.metainfo.created_by.as_deref(), Some("Monarr/edit"));

        // 2) Content-key edits fail closed before publishing when allow_infohash_change == false.
        let content_edit = TorrentAnnounceEditOptions {
            announce_urls: Some(vec!["https://other.tracker/announce".into()]),
            set_source_tag: Some(Some("NEW_TRACKER".into())),
            set_entropy: Some(Some(111_222)),
            allow_infohash_change: false,
            ..Default::default()
        };
        let preview_blocked = inspect_torrent_edit_diff(&custom_torrent, &content_edit).unwrap();
        assert!(preview_blocked.would_change_infohash);
        assert!(preview_blocked.blocked_by_announce_only_policy);
        assert_eq!(
            preview_blocked.changed_info_keys,
            vec!["source".to_string(), "entropy".to_string()]
        );
        assert_ne!(
            preview_blocked.projected_info_hash_v1_hex,
            preview_blocked.original_info_hash_v1_hex
        );

        let blocked_err = edit_torrent_announce(&custom_torrent, &content_edit).unwrap_err();
        assert!(matches!(blocked_err, MonarrError::Policy(_)));
        let err_msg = blocked_err.to_string();
        assert!(
            err_msg.contains("source") && err_msg.contains("entropy"),
            "fail-closed error must list changed content keys: {err_msg}"
        );

        // 3) Explicitly confirming allow_infohash_change publishes with matching projected hash.
        let mut confirmed = content_edit;
        confirmed.allow_infohash_change = true;
        let published = edit_torrent_announce(&custom_torrent, &confirmed).unwrap();
        assert!(!published.info_bytes_preserved);
        assert!(published.infohash_changed);
        assert_eq!(
            published.changed_info_keys,
            vec!["source".to_string(), "entropy".to_string()]
        );
        assert_eq!(
            published.new_info_hash_v1_hex,
            preview_blocked.projected_info_hash_v1_hex
        );
        assert_eq!(published.metainfo.source.as_deref(), Some("NEW_TRACKER"));
    }

    #[test]
    fn build_torrent_v2_and_hybrid_gate_and_verify_deterministic_merkle_trees() {
        let dir = tempdir().unwrap();
        let pack = dir.path().join("Merkle.Pack.2026");
        let sub = pack.join("Bonus");
        std::fs::create_dir_all(&sub).unwrap();
        // Multi-piece file (40 KiB -> 3 pieces @ 16 KiB), single-piece file (5 KiB), nested file (20 KiB), and 0-byte file.
        let f1 = pack.join("01_episode.mkv");
        let f2 = pack.join("02_short.bin");
        let f3 = sub.join("03_bonus.mkv");
        let f4 = pack.join("04_empty.flag");
        std::fs::write(&f1, vec![0x1Au8; 40_000]).unwrap();
        std::fs::write(&f2, vec![0x2Bu8; 5_000]).unwrap();
        std::fs::write(&f3, vec![0x3Cu8; 20_000]).unwrap();
        std::fs::write(&f4, b"").unwrap();

        let base = MakeTorrentOptions {
            input_path: pack.clone(),
            announce_urls: vec!["https://private.tracker/announce".into()],
            private: true,
            piece_length: Some(16_384),
            source_tag: Some("TESTV2".into()),
            entropy: Some(77_777),
            randomize_entropy: false,
            comment: Some("BEP-52 determinism".into()),
            created_by: "Monarr/0.1.0".into(),
        };

        // 1) Fail-closed gate when allow_bep52_experimental == false.
        let gated_v2 = build_torrent_v2(&MakeTorrentV2Options {
            base: base.clone(),
            protocol_version: TorrentVersion::V2,
            allow_bep52_experimental: false,
            verify_after_build: true,
        })
        .unwrap_err();
        assert!(matches!(gated_v2, MonarrError::Policy(_)));

        let gated_hybrid = build_torrent_v2(&MakeTorrentV2Options {
            base: base.clone(),
            protocol_version: TorrentVersion::Hybrid,
            allow_bep52_experimental: false,
            verify_after_build: true,
        })
        .unwrap_err();
        assert!(matches!(gated_hybrid, MonarrError::Policy(_)));

        // 2) BTN target must stay v1-only even when experimental flag is set.
        let btn_v2 = build_torrent_v2(&MakeTorrentV2Options {
            base: MakeTorrentOptions::btn_preset(
                f1.clone(),
                vec!["https://landof.tv/announce".into()],
                "Monarr/0.1.0".into(),
            ),
            protocol_version: TorrentVersion::Hybrid,
            allow_bep52_experimental: true,
            verify_after_build: true,
        })
        .unwrap_err();
        assert!(matches!(btn_v2, MonarrError::Policy(_)));

        // 3) Pure V2 build is deterministic and matches independent BEP-52 Merkle roots.
        let v2_opts = MakeTorrentV2Options {
            base: base.clone(),
            protocol_version: TorrentVersion::V2,
            allow_bep52_experimental: true,
            verify_after_build: true,
        };
        let v2_a = build_torrent_v2(&v2_opts).unwrap();
        let v2_b = build_torrent_v2(&v2_opts).unwrap();
        assert_eq!(v2_a.metainfo.protocol_version, TorrentVersion::V2);
        assert!(v2_a.metainfo.pieces_v1.is_empty());
        assert!(v2_a.metainfo.info_hash_v2.is_some());
        assert_eq!(v2_a.metainfo.info_hash_v2, v2_b.metainfo.info_hash_v2);
        assert_eq!(v2_a.metainfo.piece_layers, v2_b.metainfo.piece_layers);

        // Single-piece file (`02_short.bin`) has pieces_root directly matching single-piece Merkle root
        // and is omitted from `piece layers` per BEP-52.
        let short_entry = v2_a
            .metainfo
            .files
            .iter()
            .find(|f| f.relative_path == std::path::Path::new("02_short.bin"))
            .unwrap();
        let expected_short_root = compute_single_piece_file_merkle_root(&[0x2Bu8; 5_000]);
        assert_eq!(short_entry.pieces_root, Some(expected_short_root));
        assert!(!v2_a
            .metainfo
            .piece_layers
            .contains_key(&expected_short_root));

        // Multi-piece file (`01_episode.mkv`) has exact 3-piece layer & Merkle root.
        let ep_entry = v2_a
            .metainfo
            .files
            .iter()
            .find(|f| f.relative_path == std::path::Path::new("01_episode.mkv"))
            .unwrap();
        let ep_p0 = compute_piece_merkle_root(&[0x1Au8; 16_384], 16_384);
        let ep_p1 = compute_piece_merkle_root(&[0x1Au8; 16_384], 16_384);
        let ep_p2 = compute_piece_merkle_root(&[0x1Au8; 7_232], 16_384);
        let expected_ep_root = compute_file_merkle_root(&[ep_p0, ep_p1, ep_p2], 16_384);
        assert_eq!(ep_entry.pieces_root, Some(expected_ep_root));
        assert_eq!(
            v2_a.metainfo
                .piece_layers
                .get(&expected_ep_root)
                .map(Vec::as_slice),
            Some([ep_p0, ep_p1, ep_p2].as_slice())
        );

        // 4) Hybrid build emits BEP-47 padding files, verifies BOTH v1 SHA-1 & v2 Merkle,
        //    and announce-only editing preserves both hashes + piece_layers + raw info bytes.
        let hybrid_opts = MakeTorrentV2Options {
            base,
            protocol_version: TorrentVersion::Hybrid,
            allow_bep52_experimental: true,
            verify_after_build: true,
        };
        let hyb_a = build_torrent_v2(&hybrid_opts).unwrap();
        let hyb_b = build_torrent_v2(&hybrid_opts).unwrap();
        assert_eq!(hyb_a.metainfo.protocol_version, TorrentVersion::Hybrid);
        assert!(!hyb_a.metainfo.pieces_v1.is_empty());
        assert!(hyb_a.metainfo.info_hash_v2.is_some());
        assert!(
            hyb_a.metainfo.files.iter().any(|f| f.is_padding),
            "multi-file hybrid with non-piece-aligned files must emit BEP-47 padding entries"
        );
        assert_eq!(hyb_a.metainfo.info_hash_v1, hyb_b.metainfo.info_hash_v1);
        assert_eq!(hyb_a.metainfo.info_hash_v2, hyb_b.metainfo.info_hash_v2);
        assert_eq!(hyb_a.metainfo.pieces_v1, hyb_b.metainfo.pieces_v1);
        assert_eq!(hyb_a.metainfo.piece_layers, hyb_b.metainfo.piece_layers);

        let edited_hyb = edit_torrent_announce(
            &hyb_a.bytes,
            &TorrentAnnounceEditOptions {
                announce_urls: Some(vec!["https://mirror.tracker/announce".into()]),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(edited_hyb.info_bytes_preserved);
        assert!(!edited_hyb.infohash_changed);
        assert_eq!(
            edited_hyb.metainfo.info_hash_v1,
            hyb_a.metainfo.info_hash_v1
        );
        assert_eq!(
            edited_hyb.metainfo.info_hash_v2,
            hyb_a.metainfo.info_hash_v2
        );
        assert_eq!(
            edited_hyb.metainfo.piece_layers,
            hyb_a.metainfo.piece_layers
        );

        // Negative control: corrupt 1 byte in `01_episode.mkv` -> both v1 and v2 verification detect it.
        // Canonical sorted component order: 01_episode.mkv, 02_short.bin, 04_empty.flag, Bonus/03_bonus.mkv
        let (_, _, walked, _) = collect_input_files(&pack).unwrap();
        let ordered_paths: Vec<PathBuf> = walked.into_iter().map(|(p, _, _)| p).collect();
        assert_eq!(ordered_paths, vec![f1.clone(), f2, f4, f3]);
        let (ok_before_v1, tot_v1) = hyb_a
            .metainfo
            .verify_pieces_against_paths(&ordered_paths)
            .unwrap();
        let (ok_before_v2, tot_v2) = hyb_a
            .metainfo
            .verify_v2_merkle_against_paths(&ordered_paths)
            .unwrap();
        assert_eq!(ok_before_v1, tot_v1);
        assert_eq!(ok_before_v2, tot_v2);

        // 5) Single-file pure V2 & single-file Hybrid also build and verify cleanly.
        let single_file = dir.path().join("Single.Episode.2026.mkv");
        std::fs::write(&single_file, vec![0x5Du8; 36_000]).unwrap();
        let single_base = MakeTorrentOptions {
            input_path: single_file.clone(),
            announce_urls: vec!["https://private.tracker/announce".into()],
            private: true,
            piece_length: Some(16_384),
            source_tag: Some("SINGLEV2".into()),
            entropy: Some(55_555),
            randomize_entropy: false,
            comment: None,
            created_by: "Monarr/0.1.0".into(),
        };
        let single_v2 = build_torrent_v2(&MakeTorrentV2Options {
            base: single_base.clone(),
            protocol_version: TorrentVersion::V2,
            allow_bep52_experimental: true,
            verify_after_build: true,
        })
        .unwrap();
        assert!(single_v2.metainfo.is_single_file);
        assert_eq!(single_v2.metainfo.protocol_version, TorrentVersion::V2);
        let single_hyb = build_torrent_v2(&MakeTorrentV2Options {
            base: single_base,
            protocol_version: TorrentVersion::Hybrid,
            allow_bep52_experimental: true,
            verify_after_build: true,
        })
        .unwrap();
        assert!(single_hyb.metainfo.is_single_file);
        assert_eq!(single_hyb.metainfo.protocol_version, TorrentVersion::Hybrid);
        assert!(single_hyb.metainfo.info_hash_v2.is_some());

        let mut corrupt = vec![0x1Au8; 40_000];
        corrupt[0] ^= 0xFF;
        std::fs::write(&f1, corrupt).unwrap();
        let (ok_after_v1, _) = hyb_a
            .metainfo
            .verify_pieces_against_paths(&ordered_paths)
            .unwrap();
        let (ok_after_v2, _) = hyb_a
            .metainfo
            .verify_v2_merkle_against_paths(&ordered_paths)
            .unwrap();
        assert!(ok_after_v1 < tot_v1);
        assert!(ok_after_v2 < tot_v2);
    }

    #[test]
    fn btn_upload_preflight_emits_season_pack_warnings_for_mismatch_single_file_and_empty_file() {
        let dir = tempdir().unwrap();
        let pack = dir.path().join("Show.S01.1080p.WEB-DL-WrongFolder");
        std::fs::create_dir_all(&pack).unwrap();
        std::fs::write(pack.join("Show.S01E01.1080p.WEB-DL-Phoenix.mkv"), b"").unwrap();

        let rep =
            validate_btn_upload_preflight(&pack, "Show.S01.1080p.WEB-DL-Phoenix", true).unwrap();
        assert!(
            rep.ok,
            "warnings alone must not mark preflight failed: {:?}",
            rep.errors
        );
        assert!(
            rep.warnings
                .iter()
                .any(|w| w.contains("conditional BTN ban")),
            "expected conditional group warning, got {:?}",
            rep.warnings
        );
        assert!(
            rep.warnings
                .iter()
                .any(|w| w.contains("should match release name")),
            "expected folder/release mismatch warning, got {:?}",
            rep.warnings
        );
        assert!(
            rep.warnings.iter().any(|w| w.contains("only 1 file")),
            "expected single-file season-pack warning, got {:?}",
            rep.warnings
        );
        assert!(
            rep.warnings.iter().any(|w| w.contains("empty 0-byte file")),
            "expected empty file warning, got {:?}",
            rep.warnings
        );
    }

    #[test]
    fn independent_metainfo_round_trip_verifies_v1_v2_hybrid_and_url_list_edits() {
        fn sha256_bytes(input: &[u8]) -> [u8; 32] {
            const K: [u32; 64] = [
                0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
                0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
                0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
                0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
                0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
                0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
                0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
                0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
                0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
                0xc67178f2,
            ];
            let mut h: [u32; 8] = [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
                0x5be0cd19,
            ];
            let mut msg = input.to_vec();
            let bit_len = (msg.len() as u64).wrapping_mul(8);
            msg.push(0x80);
            while (msg.len() % 64) != 56 {
                msg.push(0);
            }
            msg.extend_from_slice(&bit_len.to_be_bytes());
            for block in msg.as_chunks::<64>().0 {
                let mut w = [0u32; 64];
                for i in 0..16 {
                    w[i] = u32::from_be_bytes(block[4 * i..4 * i + 4].try_into().unwrap());
                }
                for i in 16..64 {
                    let s0 =
                        w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
                    let s1 =
                        w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
                    w[i] = w[i - 16]
                        .wrapping_add(s0)
                        .wrapping_add(w[i - 7])
                        .wrapping_add(s1);
                }
                let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
                for i in 0..64 {
                    let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
                    let ch = (e & f) ^ ((!e) & g);
                    let tmp1 = hh
                        .wrapping_add(s1)
                        .wrapping_add(ch)
                        .wrapping_add(K[i])
                        .wrapping_add(w[i]);
                    let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
                    let maj = (a & b) ^ (a & c) ^ (b & c);
                    let tmp2 = s0.wrapping_add(maj);
                    hh = g;
                    g = f;
                    f = e;
                    e = d.wrapping_add(tmp1);
                    d = c;
                    c = b;
                    b = a;
                    a = tmp1.wrapping_add(tmp2);
                }
                for (slot, delta) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
                    *slot = slot.wrapping_add(delta);
                }
            }
            let mut out = [0u8; 32];
            for (i, word) in h.iter().enumerate() {
                out[4 * i..4 * i + 4].copy_from_slice(&word.to_be_bytes());
            }
            out
        }

        fn sha256_pair(left: [u8; 32], right: [u8; 32]) -> [u8; 32] {
            let mut cat = [0u8; 64];
            cat[..32].copy_from_slice(&left);
            cat[32..].copy_from_slice(&right);
            sha256_bytes(&cat)
        }

        fn independent_merkle_root(file_bytes: &[u8], piece_len: usize) -> [u8; 32] {
            const BLOCK: usize = 16 * 1024;
            if file_bytes.len() <= piece_len {
                let mut hashes: Vec<[u8; 32]> =
                    file_bytes.chunks(BLOCK).map(sha256_bytes).collect();
                let mut target = 1usize;
                while target < hashes.len() {
                    target *= 2;
                }
                while hashes.len() < target {
                    hashes.push([0u8; 32]);
                }
                while hashes.len() > 1 {
                    let mut next = Vec::with_capacity(hashes.len() / 2);
                    for pair in hashes.as_chunks::<2>().0 {
                        next.push(sha256_pair(pair[0], pair[1]));
                    }
                    hashes = next;
                }
                return hashes[0];
            }
            let blocks_per_piece = piece_len / BLOCK;
            let mut piece_roots = Vec::new();
            for piece in file_bytes.chunks(piece_len) {
                let mut blocks: Vec<[u8; 32]> = piece.chunks(BLOCK).map(sha256_bytes).collect();
                while blocks.len() < blocks_per_piece {
                    blocks.push([0u8; 32]);
                }
                while blocks.len() > 1 {
                    let mut next = Vec::with_capacity(blocks.len() / 2);
                    for pair in blocks.as_chunks::<2>().0 {
                        next.push(sha256_pair(pair[0], pair[1]));
                    }
                    blocks = next;
                }
                piece_roots.push(blocks[0]);
            }
            let leaf_zero = {
                let mut zero = [0u8; 32];
                let mut n = blocks_per_piece;
                while n > 1 {
                    zero = sha256_pair(zero, zero);
                    n /= 2;
                }
                zero
            };
            let mut tree_leaves = piece_roots;
            let mut target = 1usize;
            while target < tree_leaves.len() {
                target *= 2;
            }
            while tree_leaves.len() < target {
                tree_leaves.push(leaf_zero);
            }
            while tree_leaves.len() > 1 {
                let mut next = Vec::with_capacity(tree_leaves.len() / 2);
                for pair in tree_leaves.as_chunks::<2>().0 {
                    next.push(sha256_pair(pair[0], pair[1]));
                }
                tree_leaves = next;
            }
            tree_leaves[0]
        }

        let dir = tempdir().unwrap();
        let pack = dir.path().join("Independent.Pack");
        std::fs::create_dir_all(pack.join("Extras")).unwrap();
        let large = vec![0x3Du8; 40 * 1024];
        let small = vec![0x5Eu8; 900];
        let extra = vec![0x7Au8; 20 * 1024];
        std::fs::write(pack.join("01_main.mkv"), &large).unwrap();
        std::fs::write(pack.join("02_small.bin"), &small).unwrap();
        std::fs::write(pack.join("Extras/03_extra.mkv"), &extra).unwrap();

        let base = |fmt: &str| {
            let opts = MakeTorrentOptions {
                input_path: pack.clone(),
                announce_urls: vec!["https://tracker.one/announce".into()],
                private: true,
                piece_length: Some(32 * 1024),
                source_tag: Some("TESTSRC".into()),
                entropy: Some(42),
                randomize_entropy: false,
                comment: Some("roundtrip".into()),
                created_by: "Monarr/RoundTrip".into(),
            };
            build_torrent_with_format(opts, fmt, fmt != "v1", true).unwrap()
        };

        let v1 = base("v1");
        let v2 = base("v2");
        let hyb = base("hybrid");

        assert_eq!(v1.metainfo.protocol_version, TorrentVersion::V1);
        assert_eq!(v2.metainfo.protocol_version, TorrentVersion::V2);
        assert_eq!(hyb.metainfo.protocol_version, TorrentVersion::Hybrid);
        assert_ne!(v2.metainfo.info_hash_v2, hyb.metainfo.info_hash_v2);

        // Verify independent Merkle computation matches emitted `pieces_root` across V2 & Hybrid.
        for built in [&v2, &hyb] {
            let mut roots_by_rel = std::collections::BTreeMap::new();
            for f in &built.metainfo.files {
                if !f.is_padding && f.length > 0 {
                    roots_by_rel.insert(f.relative_path.clone(), f.pieces_root.unwrap());
                }
            }
            assert_eq!(
                roots_by_rel.get(&PathBuf::from("01_main.mkv")),
                Some(&independent_merkle_root(&large, 32 * 1024))
            );
            assert_eq!(
                roots_by_rel.get(&PathBuf::from("02_small.bin")),
                Some(&independent_merkle_root(&small, 32 * 1024))
            );
            assert_eq!(
                roots_by_rel.get(&PathBuf::from("Extras/03_extra.mkv")),
                Some(&independent_merkle_root(&extra, 32 * 1024))
            );
        }

        // Edit announce + tiers + comment + url-list across V1, V2, and Hybrid preserving raw info bytes.
        let edit_opts = TorrentAnnounceEditOptions {
            announce_tiers: Some(vec![
                vec!["https://tier1.example/ann".into()],
                vec!["https://tier2.example/ann".into()],
            ]),
            comment: Some(Some("edited".into())),
            url_list: Some(vec!["https://mirror.example/pack/".into()]),
            ..Default::default()
        };
        for orig in [&v1, &v2, &hyb] {
            let diff = inspect_torrent_edit_diff(&orig.bytes, &edit_opts).unwrap();
            assert!(!diff.would_change_infohash);
            let edited = edit_torrent_announce(&orig.bytes, &edit_opts).unwrap();
            assert!(edited.info_bytes_preserved);
            assert_eq!(edited.new_info_hash_v1_hex, orig.metainfo.info_hash_v1_hex);
            assert_eq!(edited.new_info_hash_v2_hex, orig.metainfo.info_hash_v2_hex);
            let parsed = TorrentMetainfo::from_bytes(&edited.bytes).unwrap();
            assert_eq!(parsed.announce_tiers().len(), 2);
            let (root_val, _) = decode_with_raw_info(&edited.bytes).unwrap();
            assert_eq!(
                root_val
                    .as_dict()
                    .and_then(|d| d.get(b"url-list".as_slice()))
                    .and_then(BencodeValue::as_bytes),
                Some(b"https://mirror.example/pack/".as_slice())
            );
        }
    }

    #[test]
    fn mkr01_set_name_renames_single_file_v2_file_tree_and_clears_name_utf8() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("Original.Movie.2026.mkv");
        std::fs::write(&src, vec![0x6Au8; 40_000]).unwrap();

        let inject_name_utf8 = |raw: &[u8], utf8_name: &str| {
            let (mut root, _) = decode_with_raw_info(raw).unwrap();
            if let BencodeValue::Dict(ref mut root_map) = root {
                if let Some(BencodeValue::Dict(ref mut info_map)) =
                    root_map.get_mut(b"info".as_slice())
                {
                    info_map.insert(
                        b"name.utf-8".to_vec(),
                        BencodeValue::Bytes(utf8_name.as_bytes().to_vec()),
                    );
                }
            }
            root.encode()
        };

        for version in [TorrentVersion::V2, TorrentVersion::Hybrid] {
            let built = build_torrent_v2(&MakeTorrentV2Options {
                base: MakeTorrentOptions {
                    input_path: src.clone(),
                    announce_urls: vec!["https://private.tracker/announce".into()],
                    private: true,
                    piece_length: Some(16_384),
                    source_tag: Some("RENAME".into()),
                    entropy: Some(12_345),
                    randomize_entropy: false,
                    comment: None,
                    created_by: "Monarr/0.1.0".into(),
                },
                protocol_version: version,
                allow_bep52_experimental: true,
                verify_after_build: true,
            })
            .unwrap();
            let with_utf8 = inject_name_utf8(&built.bytes, "Original.Movie.2026.mkv");

            let edit_blocked = TorrentAnnounceEditOptions {
                set_name: Some("Renamed.Movie.2026.mkv".into()),
                allow_infohash_change: false,
                ..Default::default()
            };
            let diff = inspect_torrent_edit_diff(&with_utf8, &edit_blocked).unwrap();
            assert!(diff.blocked_by_announce_only_policy);
            assert!(diff.changed_info_keys.contains(&"name".to_string()));
            assert!(diff.changed_info_keys.contains(&"name.utf-8".to_string()));
            assert!(diff.changed_info_keys.contains(&"file tree".to_string()));
            assert!(edit_torrent_announce(&with_utf8, &edit_blocked).is_err());

            let edit_ok = TorrentAnnounceEditOptions {
                set_name: Some("Renamed.Movie.2026.mkv".into()),
                allow_infohash_change: true,
                ..Default::default()
            };
            let edited = edit_torrent_announce(&with_utf8, &edit_ok).unwrap();
            assert_eq!(edited.metainfo.protocol_version, version);
            assert!(edited.metainfo.is_single_file);
            assert_eq!(edited.metainfo.name, "Renamed.Movie.2026.mkv");
            assert_eq!(
                edited.metainfo.files[0].relative_path,
                PathBuf::from("Renamed.Movie.2026.mkv")
            );
            assert_eq!(
                edited.metainfo.files[0].pieces_root,
                built.metainfo.files[0].pieces_root
            );
            let (root, _) = decode_with_raw_info(&edited.bytes).unwrap();
            let info = root.dict_get("info").unwrap();
            assert!(info.dict_get("name.utf-8").is_none());
            let (v2_ok, v2_total) = edited
                .metainfo
                .verify_v2_merkle_against_paths(std::slice::from_ref(&src))
                .unwrap();
            assert_eq!((v2_ok, v2_total), (3, 3));
        }

        // Stale name.utf-8 alone (when info.name already equals set_name) must be removed.
        let v1 = build_torrent(&MakeTorrentOptions {
            input_path: src,
            announce_urls: vec![],
            private: true,
            piece_length: Some(16_384),
            source_tag: None,
            entropy: Some(1),
            randomize_entropy: false,
            comment: None,
            created_by: "Monarr/0.1.0".into(),
        })
        .unwrap();
        let stale = inject_name_utf8(&v1.bytes, "Stale.Name.mkv");
        let cleaned = edit_torrent_announce(
            &stale,
            &TorrentAnnounceEditOptions {
                set_name: Some("Original.Movie.2026.mkv".into()),
                allow_infohash_change: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(cleaned.metainfo.name, "Original.Movie.2026.mkv");
        assert_eq!(cleaned.changed_info_keys, vec!["name.utf-8".to_string()]);
        let (root, _) = decode_with_raw_info(&cleaned.bytes).unwrap();
        assert!(root
            .dict_get("info")
            .unwrap()
            .dict_get("name.utf-8")
            .is_none());
    }

    #[test]
    fn mkr01_zero_byte_hybrid_builds_consistently() {
        let dir = tempdir().unwrap();
        let empty_file = dir.path().join("empty.bin");
        std::fs::write(&empty_file, b"").unwrap();

        let single = build_torrent_v2(&MakeTorrentV2Options {
            base: MakeTorrentOptions {
                input_path: empty_file,
                announce_urls: vec!["https://private.tracker/announce".into()],
                private: true,
                piece_length: Some(16_384),
                source_tag: None,
                entropy: Some(9),
                randomize_entropy: false,
                comment: None,
                created_by: "Monarr/0.1.0".into(),
            },
            protocol_version: TorrentVersion::Hybrid,
            allow_bep52_experimental: true,
            verify_after_build: true,
        })
        .unwrap();
        assert_eq!(single.metainfo.protocol_version, TorrentVersion::Hybrid);
        assert!(single.metainfo.is_single_file);
        assert_eq!(single.metainfo.total_size, 0);
        assert!(single.metainfo.info_hash_v2.is_some());

        let empty_pack = dir.path().join("Empty.Pack");
        std::fs::create_dir_all(&empty_pack).unwrap();
        std::fs::write(empty_pack.join("zero.flag"), b"").unwrap();
        let multi = build_torrent_v2(&MakeTorrentV2Options {
            base: MakeTorrentOptions {
                input_path: empty_pack,
                announce_urls: vec!["https://private.tracker/announce".into()],
                private: true,
                piece_length: Some(16_384),
                source_tag: None,
                entropy: Some(10),
                randomize_entropy: false,
                comment: None,
                created_by: "Monarr/0.1.0".into(),
            },
            protocol_version: TorrentVersion::Hybrid,
            allow_bep52_experimental: true,
            verify_after_build: true,
        })
        .unwrap();
        assert_eq!(multi.metainfo.protocol_version, TorrentVersion::Hybrid);
        assert!(!multi.metainfo.is_single_file);
        assert_eq!(multi.metainfo.total_size, 0);
    }

    #[cfg(unix)]
    #[test]
    fn mkr01_walkdir_fails_closed_on_symlinks() {
        use std::os::unix::fs::symlink;

        let dir = tempdir().unwrap();
        let outside = dir.path().join("outside.nfo");
        std::fs::write(&outside, b"forbidden nfo").unwrap();
        let outside_dir = dir.path().join("outside_dir");
        std::fs::create_dir_all(&outside_dir).unwrap();
        std::fs::write(outside_dir.join("secret.mkv"), b"vid").unwrap();

        for (link_name, target) in [
            ("bad.nfo", outside.as_path()),
            ("dangling.mkv", Path::new("/nonexistent/monarr-dangling")),
            ("linked_dir", outside_dir.as_path()),
        ] {
            let pack = dir
                .path()
                .join(format!("Show.S01.1080p.WEB-DL-{link_name}"));
            std::fs::create_dir_all(&pack).unwrap();
            std::fs::write(pack.join("ep1.mkv"), b"video").unwrap();
            symlink(target, pack.join(link_name)).unwrap();

            let preflight_err =
                validate_btn_upload_preflight(&pack, "Show.S01.1080p.WEB-DL-Grp", true)
                    .unwrap_err();
            assert!(
                matches!(preflight_err, MonarrError::Policy(_))
                    && preflight_err.to_string().contains("symlink"),
                "expected symlink Policy error in preflight for {link_name}, got {preflight_err}"
            );

            let collect_err = collect_input_files(&pack).unwrap_err();
            assert!(
                matches!(collect_err, MonarrError::Policy(_))
                    && collect_err.to_string().contains("symlink"),
                "expected symlink Policy error in collect_input_files for {link_name}, got {collect_err}"
            );

            let build_err = build_torrent(&MakeTorrentOptions {
                input_path: pack.clone(),
                announce_urls: vec![],
                private: true,
                piece_length: Some(16_384),
                source_tag: None,
                entropy: None,
                randomize_entropy: false,
                comment: None,
                created_by: "Monarr/0.1.0".into(),
            })
            .unwrap_err();
            assert!(
                matches!(build_err, MonarrError::Policy(_))
                    && build_err.to_string().contains("symlink"),
                "expected symlink Policy error in build_torrent for {link_name}, got {build_err}"
            );

            let v2_err = build_torrent_v2(&MakeTorrentV2Options {
                base: MakeTorrentOptions {
                    input_path: pack,
                    announce_urls: vec![],
                    private: true,
                    piece_length: Some(16_384),
                    source_tag: None,
                    entropy: None,
                    randomize_entropy: false,
                    comment: None,
                    created_by: "Monarr/0.1.0".into(),
                },
                protocol_version: TorrentVersion::V2,
                allow_bep52_experimental: true,
                verify_after_build: true,
            })
            .unwrap_err();
            assert!(
                matches!(v2_err, MonarrError::Policy(_)) && v2_err.to_string().contains("symlink"),
                "expected symlink Policy error in build_torrent_v2 for {link_name}, got {v2_err}"
            );
        }
    }

    #[test]
    fn swarm_preset_builds_distinct_bep52_hybrid_private_and_blocks_bad_ids() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("Sample.2026.1080p.WEB-DL.mkv");
        std::fs::write(&file, vec![0x42u8; 40_000]).unwrap();

        for bad in [
            "",
            "bad id",
            "bad/id",
            "-lead",
            "trail-",
            "BTN",
            "my-btn-1",
            "ptp",
            "landof",
            "broadcasthe",
            "passthepopcorn",
            "passkey1",
            "watermark",
        ] {
            assert!(
                MakeTorrentV2Options::swarm_preset(file.clone(), bad, "Monarr-Swarm".into())
                    .is_err(),
                "expected swarm_preset to reject '{bad}'"
            );
        }
        assert!(MakeTorrentV2Options::swarm_preset(
            file.clone(),
            "alpha-01",
            "https://tracker.landof.tv/passkey=abc".into()
        )
        .is_err());

        let t1 = build_swarm_torrent(file.clone(), "alpha-01", "Monarr-Swarm/1.0".into()).unwrap();
        let t2 = build_swarm_torrent(file.clone(), "alpha-01", "Monarr-Swarm/1.0".into()).unwrap();
        assert_eq!(t1.metainfo.protocol_version, TorrentVersion::Hybrid);
        assert!(t1.metainfo.is_private);
        assert_eq!(t1.metainfo.source.as_deref(), Some("MONARR-SWARM:alpha-01"));
        assert!(t1.metainfo.all_announce_urls().is_empty());
        assert!(t1.metainfo.comment.is_none());
        assert!(t1.metainfo.info_hash_v2.is_some());
        assert_ne!(t1.metainfo.info_hash_v1, t2.metainfo.info_hash_v1);
        assert_ne!(t1.metainfo.info_hash_v2, t2.metainfo.info_hash_v2);

        let root = monarr_metainfo::bencode::decode_strict(&t1.bytes).unwrap();
        let info = root.dict_get("info").unwrap();
        assert!(info
            .dict_get("entropy")
            .and_then(BencodeValue::as_int)
            .is_some());

        let mut bad_opts =
            MakeTorrentV2Options::swarm_preset(file.clone(), "alpha-01", "Monarr-Swarm".into())
                .unwrap();
        bad_opts.base.private = false;
        assert!(build_torrent_v2(&bad_opts).is_err());

        let preset =
            MakeTorrentV2Options::swarm_preset(file.clone(), "alpha-01", "Monarr-Swarm".into())
                .unwrap();
        assert!(build_torrent(&preset.base).is_err());
        assert!(build_torrent_with_format(preset.base.clone(), "v1", true, true).is_err());
        let mut custom = preset.clone();
        custom.base.entropy = Some(42);
        assert!(build_torrent_v2(&custom).is_err());
        custom.base.entropy = None;
        custom.base.randomize_entropy = false;
        assert!(build_torrent_v2(&custom).is_err());
        custom.base.randomize_entropy = true;
        custom.verify_after_build = false;
        assert!(build_torrent_v2(&custom).is_err());
        let mut ordinary = preset;
        ordinary.base.source_tag = Some("123456789012é".into());
        let ordinary = build_torrent_v2(&ordinary).unwrap();
        assert!(edit_torrent_announce(
            &ordinary.bytes,
            &TorrentAnnounceEditOptions {
                set_source_tag: Some(Some(" monarr-swarm:foo".into())),
                allow_infohash_change: true,
                ..Default::default()
            }
        )
        .is_err());
        assert!(edit_torrent_announce(
            &t1.bytes,
            &TorrentAnnounceEditOptions {
                announce_urls: Some(vec!["https://tracker.landof.tv/announce".into()]),
                ..Default::default()
            }
        )
        .is_err());

        // Bypassing swarm_preset with V1, V2, announce_urls, lowercase prefix, or btn/ptp created_by fails closed.
        let manual_base =
            |source: &str, private: bool, announce_urls: Vec<String>, created_by: &str| {
                MakeTorrentOptions {
                    input_path: file.clone(),
                    announce_urls,
                    private,
                    piece_length: None,
                    source_tag: Some(source.to_string()),
                    entropy: None,
                    randomize_entropy: true,
                    comment: None,
                    created_by: created_by.to_string(),
                }
            };
        let v1_bypass = MakeTorrentV2Options {
            base: manual_base("MONARR-SWARM:alpha-01", true, vec![], "Monarr-Swarm/1.0"),
            protocol_version: TorrentVersion::V1,
            allow_bep52_experimental: true,
            verify_after_build: true,
        };
        assert!(build_torrent_v2(&v1_bypass).is_err());
        let v2_bypass = MakeTorrentV2Options {
            protocol_version: TorrentVersion::V2,
            ..v1_bypass.clone()
        };
        assert!(build_torrent_v2(&v2_bypass).is_err());
        let announce_bypass = MakeTorrentV2Options {
            base: manual_base(
                "MONARR-SWARM:alpha-01",
                true,
                vec!["https://example.org/announce".into()],
                "Monarr-Swarm/1.0",
            ),
            protocol_version: TorrentVersion::Hybrid,
            allow_bep52_experimental: true,
            verify_after_build: true,
        };
        assert!(build_torrent_v2(&announce_bypass).is_err());
        let created_btn = MakeTorrentV2Options {
            base: manual_base("MONARR-SWARM:alpha-01", true, vec![], "my-btn-uploader"),
            protocol_version: TorrentVersion::Hybrid,
            allow_bep52_experimental: true,
            verify_after_build: true,
        };
        assert!(build_torrent_v2(&created_btn).is_err());
        let lower_prefix = MakeTorrentV2Options {
            base: manual_base("monarr-swarm:alpha-01", true, vec![], "Monarr-Swarm/1.0"),
            protocol_version: TorrentVersion::Hybrid,
            allow_bep52_experimental: true,
            verify_after_build: true,
        };
        assert!(build_torrent_v2(&lower_prefix).is_err());
    }

    #[test]
    fn single_pass_hybrid_matches_independent_v1_and_v2_hashes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("pack");
        std::fs::create_dir_all(&root).unwrap();
        let piece_len: u64 = 16_384;
        // File 0 spans multiple pieces with a partial tail (exercises BEP-47 padding).
        let f0: Vec<u8> = (0..(piece_len as usize * 2 + 1234))
            .map(|i| (i % 251) as u8)
            .collect();
        // File 1 is empty (0 bytes).
        let f1: Vec<u8> = Vec::new();
        // File 2 is smaller than one piece (exercises single-piece v2 root + v1 feeding).
        let f2: Vec<u8> = (0..5000).map(|i| ((i * 7) % 241) as u8).collect();
        std::fs::write(root.join("a.bin"), &f0).unwrap();
        std::fs::write(root.join("b.empty"), &f1).unwrap();
        std::fs::write(root.join("c.bin"), &f2).unwrap();

        let opts = MakeTorrentV2Options {
            base: MakeTorrentOptions {
                input_path: root.clone(),
                announce_urls: vec!["https://example.org/announce".into()],
                private: true,
                piece_length: Some(piece_len),
                source_tag: None,
                entropy: Some(42),
                randomize_entropy: false,
                comment: None,
                created_by: "monarr-test/1.0".into(),
            },
            protocol_version: TorrentVersion::Hybrid,
            allow_bep52_experimental: true,
            verify_after_build: true,
        };
        let built = build_torrent_v2(&opts).unwrap();
        let paths = vec![root.join("a.bin"), root.join("b.empty"), root.join("c.bin")];
        let (v1_ok, v1_total) = built.metainfo.verify_pieces_against_paths(&paths).unwrap();
        assert_eq!(v1_ok, v1_total);
        let (v2_ok, v2_total) = built
            .metainfo
            .verify_v2_merkle_against_paths(&paths)
            .unwrap();
        assert_eq!(v2_ok, v2_total);

        // Also verify expected v1 SHA-1 piece stream with explicit zero padding for f0 tail.
        let mut expected_v1 = Vec::new();
        let mut padded_f0 = f0.clone();
        let pad = piece_len as usize - (f0.len() % piece_len as usize);
        padded_f0.resize(f0.len() + pad, 0);
        for chunk in padded_f0.chunks(piece_len as usize) {
            expected_v1.push(<[u8; 20]>::from(Sha1::digest(chunk)));
        }
        expected_v1.push(<[u8; 20]>::from(Sha1::digest(&f2)));
        assert_eq!(built.metainfo.pieces_v1, expected_v1);
    }
}
