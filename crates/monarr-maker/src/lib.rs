use chrono::Utc;
use monarr_core::config::MakerConfig;
use monarr_core::{MonarrError, Result};
use monarr_metainfo::bencode::BencodeValue;
use monarr_metainfo::metainfo::{TorrentMetainfo, MAX_PIECE_LENGTH, MIN_PIECE_LENGTH};
use rand::Rng;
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

        for entry_res in WalkDir::new(input_path).min_depth(1) {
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
                check_btn_forbidden_file(entry.path(), &mut errors);
            }
        }
    } else {
        check_btn_forbidden_file(input_path, &mut errors);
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
    if !opts.input_path.exists() {
        return Err(MonarrError::NotFound(format!(
            "input path '{}' does not exist",
            opts.input_path.display()
        )));
    }

    let name = opts
        .input_path
        .file_name()
        .ok_or_else(|| MonarrError::Storage("input path has no filename".into()))?
        .to_string_lossy()
        .to_string();

    let is_dir = opts.input_path.is_dir();
    let mut files: Vec<(PathBuf, Vec<String>, u64)> = Vec::new();
    if is_dir {
        for entry_res in WalkDir::new(&opts.input_path).sort_by_file_name() {
            let entry = entry_res.map_err(|e| {
                MonarrError::Storage(format!(
                    "failed walking input directory '{}': {e}",
                    opts.input_path.display()
                ))
            })?;
            if !entry.file_type().is_file() {
                continue;
            }
            let rel = entry
                .path()
                .strip_prefix(&opts.input_path)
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
    } else {
        let len = std::fs::metadata(&opts.input_path)?.len();
        if i64::try_from(len).is_err() {
            return Err(MonarrError::Storage(format!(
                "file '{}' length {} exceeds bencode i64 maximum",
                opts.input_path.display(),
                len
            )));
        }
        files.push((opts.input_path.clone(), vec![name.clone()], len));
    }

    let mut total_bytes: u64 = 0;
    for (_, _, len) in &files {
        total_bytes = total_bytes
            .checked_add(*len)
            .ok_or_else(|| MonarrError::Storage("total torrent size overflows u64".into()))?;
    }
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
        Some(rand::thread_rng().gen_range(1_000_000_i64..=i64::MAX / 2))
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

        let built = build_torrent(&MakeTorrentOptions {
            input_path: release.clone(),
            announce_urls: vec!["https://private.tracker/announce".into()],
            private: true,
            piece_length: Some(16384),
            source_tag: Some("MONARR".into()),
            entropy: Some(424242),
            randomize_entropy: false,
            comment: Some("Built by Monarr".into()),
            created_by: "Monarr/0.1.0".into(),
        })
        .unwrap();

        assert!(built.metainfo.is_private);
        assert_eq!(built.metainfo.source.as_deref(), Some("MONARR"));
        assert_eq!(built.metainfo.files.len(), 2);

        let (ok, total) = built
            .metainfo
            .verify_pieces_against_paths(&[f1, f2])
            .unwrap();
        assert_eq!(ok, total);
        assert!(total >= 3);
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
}
