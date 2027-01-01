use async_trait::async_trait;
use monarr_core::{
    is_media_path, MonarrError, Result, TransferAttemptRef, TransferBackendKind, TransferFile,
    TransferFilePriority, TransferInfo, TransferState,
};
use std::collections::{BTreeMap, HashSet};
use std::path::{Component, Path, PathBuf};

/// Bin-supplied extractor for completed torrent archive sets.
///
/// Implementations extract into a caller-configured directory under
/// `torrent_archive_root` and return the extracted `TransferFile` descriptors.
#[async_trait]
pub trait TorrentArchiveProcessor: Send + Sync {
    async fn extract(
        &self,
        binding_id: &str,
        attempt: &TransferAttemptRef,
        info: &TransferInfo,
    ) -> Result<Vec<TransferFile>>;
}

#[derive(Debug, Clone)]
pub enum ArchiveManifestSelection<'a> {
    /// Transfer contains no selected or skipped archive-only payload; use normal media path.
    NotArchive,
    /// Transfer is an exclusive, complete, unambiguous archive set with selected archive files.
    Ready(Vec<&'a TransferFile>),
    /// Transfer contains archive files that fail exclusivity, completeness, or manifest checks.
    Refuse { reason: &'static str },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ArchiveSelection {
    /// Transfer contains no selected or skipped archive-only payload; use normal media path.
    NotArchive,
    /// Transfer is an exclusive, complete, unambiguous archive set ready for extraction.
    Ready,
    /// Transfer contains archive files that fail exclusivity, completeness, or ambiguity checks.
    Refuse { reason: &'static str },
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum ArchiveFamily {
    PartRar,
    OldRar,
    ZipDisk,
    ZipFlat,
    SevenZipFlat,
    Single(String),
}

enum ParsedArchiveFile {
    PartRar {
        parent: PathBuf,
        base: String,
        part: u32,
    },
    OldRarMain {
        parent: PathBuf,
        base: String,
    },
    OldRarPart {
        parent: PathBuf,
        base: String,
        part: u32,
    },
    ZipDiskMain {
        parent: PathBuf,
        base: String,
    },
    ZipDiskPart {
        parent: PathBuf,
        base: String,
        part: u32,
    },
    ZipFlat {
        parent: PathBuf,
        base: String,
        part: u32,
    },
    SevenZipFlat {
        parent: PathBuf,
        base: String,
        part: u32,
    },
    Single {
        parent: PathBuf,
        base: String,
        ext: String,
    },
}

#[derive(Default)]
struct ArchiveGroup {
    has_main: bool,
    parts: Vec<u32>,
    single_count: usize,
}

fn is_bzip_tar(lower_name: &str) -> bool {
    lower_name.ends_with(".tar.bz2")
        || lower_name.ends_with(".tbz2")
        || lower_name.ends_with(".tbz")
        || lower_name.ends_with(".tb2")
}

fn is_zstd_tar(lower_name: &str) -> bool {
    lower_name.ends_with(".tar.zst")
        || lower_name.ends_with(".tar.zstd")
        || lower_name.ends_with(".tzst")
}

fn is_scene_sample_path(path: &Path) -> bool {
    let mut components = path.components().peekable();
    while let Some(comp) = components.next() {
        if components.peek().is_none() {
            break;
        }
        if let Component::Normal(part) = comp {
            if part.to_str().is_some_and(|s| {
                s.eq_ignore_ascii_case("sample") || s.eq_ignore_ascii_case("samples")
            }) {
                return true;
            }
        }
    }
    false
}

/// Standard companion files found alongside scene `.rar`/`.r00` releases
/// (`.sfv`, `.par2`, `.nfo`, `.diz`, `.txt`, artwork, subtitles, and `Sample/*`).
fn is_scene_rar_companion(path: &Path, file_name: &str) -> bool {
    if is_native_monarr_archive(file_name)
        || unsupported_archive_or_disc_image_reason(file_name).is_some()
    {
        return false;
    }
    if is_scene_sample_path(path) {
        return true;
    }
    let lower = file_name.to_ascii_lowercase();
    let Some((_, ext)) = lower.rsplit_once('.') else {
        return false;
    };
    matches!(
        ext,
        "sfv" | "par2" | "nfo" | "diz" | "txt" | "jpg" | "jpeg" | "png" | "srt" | "sub" | "idx"
    )
}

fn old_rar_part_index(ext: &str) -> Option<u32> {
    let bytes = ext.as_bytes();
    if bytes.len() != 3 || !bytes[1..].iter().all(u8::is_ascii_digit) {
        return None;
    }
    let prefix = bytes[0];
    if !(b'r'..=b'y').contains(&prefix) {
        return None;
    }
    let tens = (bytes[1] - b'0') as u32;
    let ones = (bytes[2] - b'0') as u32;
    Some(((prefix - b'r') as u32) * 100 + tens * 10 + ones)
}

fn is_native_monarr_archive(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    if [".zip", ".tar", ".tar.gz", ".tgz", ".tar.xz", ".rar", ".7z"]
        .iter()
        .any(|s| lower.ends_with(s))
        || is_bzip_tar(&lower)
        || is_zstd_tar(&lower)
    {
        return true;
    }
    let Some((stem, ext)) = lower.rsplit_once('.') else {
        return false;
    };
    (ext.starts_with('z')
        && ext.len() >= 2
        && ext[1..].bytes().all(|b| b.is_ascii_digit())
        && ext[1..].parse::<u32>().is_ok_and(|idx| {
            let expected_len = if idx < 100 { 2 } else { 3 };
            idx >= 1 && ext.len() - 1 == expected_len
        }))
        || (ext.len() == 3
            && ext.bytes().all(|b| b.is_ascii_digit())
            && ext.parse::<u32>().is_ok_and(|idx| idx >= 1)
            && (stem.ends_with(".zip") || stem.ends_with(".7z")))
        || old_rar_part_index(ext).is_some()
}

fn unsupported_archive_or_disc_image_reason(name: &str) -> Option<&'static str> {
    if is_native_monarr_archive(name) {
        return None;
    }
    let lower = name.to_ascii_lowercase();
    if [".iso", ".img", ".cue", ".mdf", ".mds", ".nrg"]
        .iter()
        .any(|ext| lower.ends_with(ext))
    {
        return Some("disc image or cue-sheet format unsupported; holding for review");
    }
    if [
        ".tar.lzma",
        ".zst",
        ".zstd",
        ".lzma",
        ".bz2",
        ".gz",
        ".xz",
        ".cab",
        ".ace",
        ".arj",
        ".lha",
        ".uha",
    ]
    .iter()
    .any(|ext| lower.ends_with(ext))
    {
        return Some("unsupported archive format; missing native monarr-archive capability");
    }
    None
}

fn is_archive_volume_like(name: &str) -> bool {
    if is_native_monarr_archive(name) || unsupported_archive_or_disc_image_reason(name).is_some() {
        return true;
    }
    let lower = name.to_ascii_lowercase();
    let Some((_, ext)) = lower.rsplit_once('.') else {
        return false;
    };
    matches!(ext, "bz2" | "gz" | "xz" | "zst" | "zstd")
        || (ext.starts_with('z') && ext.len() >= 2 && ext[1..].bytes().all(|b| b.is_ascii_digit()))
        || (ext.len() == 3 && ext.bytes().all(|b| b.is_ascii_digit()))
        || old_rar_part_index(ext).is_some()
}

fn parse_archive_file(path: &Path) -> Option<ParsedArchiveFile> {
    let parent = path.parent().map(Path::to_path_buf).unwrap_or_default();
    let file_name = path.file_name()?.to_str()?;
    let lower = file_name.to_ascii_lowercase();

    for suffix in [
        ".tar.zstd",
        ".tar.zst",
        ".tzst",
        ".tar.gz",
        ".tar.xz",
        ".tar.bz2",
        ".tgz",
        ".tbz2",
        ".tbz",
        ".tb2",
        ".tar",
        ".7z",
    ] {
        if let Some(base) = lower.strip_suffix(suffix) {
            if base.is_empty() {
                return None;
            }
            return Some(ParsedArchiveFile::Single {
                parent,
                base: base.to_string(),
                ext: suffix.trim_start_matches('.').to_string(),
            });
        }
    }

    let (stem, ext) = lower.rsplit_once('.')?;
    if stem.is_empty() {
        return None;
    }

    if ext == "zip" {
        return Some(ParsedArchiveFile::ZipDiskMain {
            parent,
            base: stem.to_string(),
        });
    }

    if ext.starts_with('z') && ext.len() >= 2 && ext[1..].bytes().all(|b| b.is_ascii_digit()) {
        let part = ext[1..].parse::<u32>().ok()?;
        let expected_len = if part < 100 { 2 } else { 3 };
        if part >= 1 && ext.len() - 1 == expected_len {
            return Some(ParsedArchiveFile::ZipDiskPart {
                parent,
                base: stem.to_string(),
                part,
            });
        }
        return None;
    }

    if ext == "rar" {
        if let Some((prefix, num_str)) = stem.rsplit_once(".part") {
            if !prefix.is_empty()
                && !num_str.is_empty()
                && num_str.bytes().all(|b| b.is_ascii_digit())
            {
                let part = num_str.parse::<u32>().ok()?;
                if part == 0 {
                    return None;
                }
                return Some(ParsedArchiveFile::PartRar {
                    parent,
                    base: prefix.to_string(),
                    part,
                });
            }
        }
        return Some(ParsedArchiveFile::OldRarMain {
            parent,
            base: stem.to_string(),
        });
    }

    if let Some(part) = old_rar_part_index(ext) {
        return Some(ParsedArchiveFile::OldRarPart {
            parent,
            base: stem.to_string(),
            part,
        });
    }

    if ext.len() == 3 && ext.bytes().all(|b| b.is_ascii_digit()) {
        let part = ext.parse::<u32>().ok()?;
        if part == 0 {
            return None;
        }
        if let Some(base) = stem.strip_suffix(".zip") {
            if base.is_empty() {
                return None;
            }
            return Some(ParsedArchiveFile::ZipFlat {
                parent,
                base: base.to_string(),
                part,
            });
        }
        if let Some(base) = stem.strip_suffix(".7z") {
            if base.is_empty() {
                return None;
            }
            return Some(ParsedArchiveFile::SevenZipFlat {
                parent,
                base: base.to_string(),
                part,
            });
        }
        return None;
    }

    None
}

/// Consolidated volume parsing and selected raw files manifest validation shared by
/// `monarr-media` completion admission and the runtime archive processor adapter.
pub fn inspect_archive_manifest<'a>(files: &'a [TransferFile]) -> ArchiveManifestSelection<'a> {
    if files.is_empty() {
        return ArchiveManifestSelection::NotArchive;
    }

    let mut slots = HashSet::new();
    let mut paths = HashSet::new();
    let mut seen_names = HashSet::new();
    let mut selected_archives = Vec::new();
    let mut selected_has_media = false;
    let mut selected_has_unrelated = false;
    let mut selected_has_rar_companions = false;
    let mut unsupported_reason: Option<&'static str> = None;
    let mut skipped_has_archive_volume = false;
    let mut skipped_has_parity_or_sfv = false;

    for file in files {
        if !slots.insert(file.index) || !paths.insert(&file.path) {
            return ArchiveManifestSelection::Refuse {
                reason: "duplicate transfer file slot or path",
            };
        }
        if file
            .path
            .components()
            .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
        {
            return ArchiveManifestSelection::Refuse {
                reason: "torrent file path contains traversal",
            };
        }
        let Some(file_name) = file
            .path
            .file_name()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty() && !s.contains('\0'))
        else {
            return ArchiveManifestSelection::Refuse {
                reason: "torrent file entry missing valid UTF-8 filename",
            };
        };

        if file.priority == TransferFilePriority::DoNotDownload {
            if is_archive_volume_like(file_name) {
                skipped_has_archive_volume = true;
            } else if file_name.rsplit_once('.').is_some_and(|(_, ext)| {
                ext.eq_ignore_ascii_case("par2") || ext.eq_ignore_ascii_case("sfv")
            }) {
                skipped_has_parity_or_sfv = true;
            }
            continue;
        }

        if is_native_monarr_archive(file_name) {
            if !seen_names.insert(file_name.to_ascii_lowercase()) {
                return ArchiveManifestSelection::Refuse {
                    reason: "duplicate selected archive entry name",
                };
            }
            if file.size_bytes == 0 {
                return ArchiveManifestSelection::Refuse {
                    reason: "empty selected archive file is not permitted",
                };
            }
            if !file.progress.is_finite()
                || file.progress != 1.0
                || file.verified_bytes != file.size_bytes
            {
                return ArchiveManifestSelection::Refuse {
                    reason: "selected archive file is incomplete or unverified",
                };
            }
            selected_archives.push(file);
        } else if let Some(reason) = unsupported_archive_or_disc_image_reason(file_name) {
            selected_has_unrelated = true;
            if unsupported_reason.is_none() {
                unsupported_reason = Some(reason);
            }
        } else if is_scene_rar_companion(&file.path, file_name) {
            selected_has_rar_companions = true;
        } else if is_media_path(&file.path) {
            selected_has_media = true;
        } else {
            selected_has_unrelated = true;
        }
    }

    if selected_archives.is_empty() {
        if skipped_has_archive_volume && !selected_has_media {
            return ArchiveManifestSelection::Refuse {
                reason: "all archive volumes marked DoNotDownload",
            };
        }
        if !selected_has_media {
            if let Some(reason) = unsupported_reason {
                return ArchiveManifestSelection::Refuse { reason };
            }
        }
        return ArchiveManifestSelection::NotArchive;
    }

    if skipped_has_archive_volume {
        return ArchiveManifestSelection::Refuse {
            reason: "torrent has excluded archive or parity parts; holding extraction",
        };
    }

    if selected_has_media {
        return ArchiveManifestSelection::Refuse {
            reason: "mixed media and archive files selected",
        };
    }

    if selected_has_unrelated {
        if let Some(reason) = unsupported_reason {
            return ArchiveManifestSelection::Refuse { reason };
        }
        return ArchiveManifestSelection::Refuse {
            reason: "torrent selection mixes non-archive or unsupported files",
        };
    }

    let mut groups: BTreeMap<(PathBuf, ArchiveFamily, String), ArchiveGroup> = BTreeMap::new();
    for file in &selected_archives {
        let Some(parsed) = parse_archive_file(&file.path) else {
            return ArchiveManifestSelection::Refuse {
                reason: "unrecognized archive volume naming",
            };
        };
        match parsed {
            ParsedArchiveFile::PartRar { parent, base, part } => {
                groups
                    .entry((parent, ArchiveFamily::PartRar, base))
                    .or_default()
                    .parts
                    .push(part);
            }
            ParsedArchiveFile::OldRarMain { parent, base } => {
                let entry = groups
                    .entry((parent, ArchiveFamily::OldRar, base))
                    .or_default();
                if entry.has_main {
                    return ArchiveManifestSelection::Refuse {
                        reason: "duplicate main archive volume",
                    };
                }
                entry.has_main = true;
            }
            ParsedArchiveFile::OldRarPart { parent, base, part } => {
                groups
                    .entry((parent, ArchiveFamily::OldRar, base))
                    .or_default()
                    .parts
                    .push(part);
            }
            ParsedArchiveFile::ZipDiskMain { parent, base } => {
                let entry = groups
                    .entry((parent, ArchiveFamily::ZipDisk, base))
                    .or_default();
                if entry.has_main {
                    return ArchiveManifestSelection::Refuse {
                        reason: "duplicate main archive volume",
                    };
                }
                entry.has_main = true;
            }
            ParsedArchiveFile::ZipDiskPart { parent, base, part } => {
                groups
                    .entry((parent, ArchiveFamily::ZipDisk, base))
                    .or_default()
                    .parts
                    .push(part);
            }
            ParsedArchiveFile::ZipFlat { parent, base, part } => {
                groups
                    .entry((parent, ArchiveFamily::ZipFlat, base))
                    .or_default()
                    .parts
                    .push(part);
            }
            ParsedArchiveFile::SevenZipFlat { parent, base, part } => {
                groups
                    .entry((parent, ArchiveFamily::SevenZipFlat, base))
                    .or_default()
                    .parts
                    .push(part);
            }
            ParsedArchiveFile::Single { parent, base, ext } => {
                groups
                    .entry((parent, ArchiveFamily::Single(ext), base))
                    .or_default()
                    .single_count += 1;
            }
        }
    }

    if groups.len() != 1 {
        return ArchiveManifestSelection::Refuse {
            reason: "ambiguous multiple archive sets",
        };
    }

    let ((_, family, _), mut group) = groups.into_iter().next().expect("checked len == 1");
    let is_rar_family = matches!(family, ArchiveFamily::PartRar | ArchiveFamily::OldRar);
    if !is_rar_family {
        if selected_has_rar_companions {
            return ArchiveManifestSelection::Refuse {
                reason: "torrent selection mixes non-archive or unsupported files",
            };
        }
        if skipped_has_parity_or_sfv {
            return ArchiveManifestSelection::Refuse {
                reason: "torrent has excluded archive or parity parts; holding extraction",
            };
        }
    }
    match family {
        ArchiveFamily::PartRar | ArchiveFamily::ZipFlat | ArchiveFamily::SevenZipFlat => {
            group.parts.sort_unstable();
            let expected: Vec<u32> = (1..=group.parts.len() as u32).collect();
            if group.parts.is_empty() || group.parts != expected {
                return ArchiveManifestSelection::Refuse {
                    reason: "archive volume gap or duplicate",
                };
            }
        }
        ArchiveFamily::OldRar => {
            if !group.has_main {
                return ArchiveManifestSelection::Refuse {
                    reason: "missing main .rar volume",
                };
            }
            if !group.parts.is_empty() {
                group.parts.sort_unstable();
                let expected: Vec<u32> = (0..group.parts.len() as u32).collect();
                if group.parts != expected {
                    return ArchiveManifestSelection::Refuse {
                        reason: "archive volume gap or duplicate",
                    };
                }
            }
        }
        ArchiveFamily::ZipDisk => {
            if !group.has_main {
                return ArchiveManifestSelection::Refuse {
                    reason: "split ZIP set missing final .zip volume",
                };
            }
            if !group.parts.is_empty() {
                group.parts.sort_unstable();
                let expected: Vec<u32> = (1..=group.parts.len() as u32).collect();
                if group.parts != expected {
                    return ArchiveManifestSelection::Refuse {
                        reason: "archive volume gap or duplicate",
                    };
                }
            }
        }
        ArchiveFamily::Single(_) => {
            if group.single_count != 1 {
                return ArchiveManifestSelection::Refuse {
                    reason: "ambiguous single-volume archive",
                };
            }
        }
    }

    ArchiveManifestSelection::Ready(selected_archives)
}

/// Inspect `info.files` (without scanning sibling files on disk) to determine whether
/// the transfer is an exclusive, selected, complete, and unambiguous archive set.
pub(crate) fn select_exclusive_archive_set(info: &TransferInfo) -> ArchiveSelection {
    if info.backend == TransferBackendKind::Usenet || info.files.is_empty() {
        return ArchiveSelection::NotArchive;
    }

    match inspect_archive_manifest(&info.files) {
        ArchiveManifestSelection::NotArchive => return ArchiveSelection::NotArchive,
        ArchiveManifestSelection::Refuse { reason } => {
            return ArchiveSelection::Refuse { reason };
        }
        ArchiveManifestSelection::Ready(_) => {}
    }

    // Verify transfer-level and manifest-level completeness, containment, and symlink safety.
    let transmission = info.backend == TransferBackendKind::Transmission;
    if (transmission && (info.has_metadata != Some(true) || info.amount_left != Some(0)))
        || info.has_metadata == Some(false)
        || info.amount_left.is_some_and(|n| n != 0)
        || info.progress != 1.0
        || !matches!(
            info.state,
            TransferState::Seeding | TransferState::Paused | TransferState::Completed
        )
        || !info.save_path.is_absolute()
        || info.save_path.is_symlink()
        || info.files.iter().any(|file| {
            let path = &file.path;
            if !path.starts_with(&info.save_path) {
                return true;
            }
            if file.priority == TransferFilePriority::DoNotDownload {
                return false;
            }
            path.ancestors()
                .take_while(|p| *p != info.save_path)
                .any(Path::is_symlink)
                || std::fs::metadata(path)
                    .map_or(true, |m| !m.is_file() || m.len() != file.size_bytes)
        })
    {
        return ArchiveSelection::Refuse {
            reason: "incomplete or unverified archive transfer",
        };
    }

    ArchiveSelection::Ready
}

/// Validate `torrent_archive_root` against `storage_download_roots` (when configured)
/// and ensure it is an absolute, non-symlink, traversal-free path.
pub(crate) fn validate_archive_root(
    archive_root: &Path,
    download_roots: &[PathBuf],
) -> Result<PathBuf> {
    if archive_root.as_os_str().is_empty()
        || !archive_root.is_absolute()
        || crate::has_parent_dir_component(archive_root)
    {
        return Err(MonarrError::Policy(
            "invalid torrent_archive_root path".into(),
        ));
    }
    let normalized = crate::normalize_lexical_path(archive_root);
    if !normalized.is_absolute() || normalized.is_symlink() {
        return Err(MonarrError::Policy(
            "torrent_archive_root must be an absolute non-symlink path".into(),
        ));
    }
    if !download_roots.is_empty() {
        crate::ensure_path_within_roots_sync(&normalized, download_roots, "torrent_archive_root")?;
    }
    Ok(normalized)
}

/// Revalidate that the live manifest after extraction matches the manifest that was extracted
/// (save_path, slot index/name, size, priority, progress/verified_bytes, and no changed neighbor),
/// while ignoring benign changing peer/counter telemetry.
pub(crate) fn archive_manifest_matches(before: &TransferInfo, after: &TransferInfo) -> bool {
    if before.backend != after.backend
        || !before.info_hash.eq_ignore_ascii_case(&after.info_hash)
        || !before.instance_id.eq_ignore_ascii_case(&after.instance_id)
        || before.save_path != after.save_path
        || before.files.len() != after.files.len()
    {
        return false;
    }
    let mut before_files: Vec<&TransferFile> = before.files.iter().collect();
    let mut after_files: Vec<&TransferFile> = after.files.iter().collect();
    before_files.sort_by(|a, b| a.index.cmp(&b.index).then_with(|| a.path.cmp(&b.path)));
    after_files.sort_by(|a, b| a.index.cmp(&b.index).then_with(|| a.path.cmp(&b.path)));
    before_files.into_iter().zip(after_files).all(|(a, b)| {
        a.index == b.index
            && a.path == b.path
            && a.size_bytes == b.size_bytes
            && a.verified_bytes == b.verified_bytes
            && a.priority == b.priority
            && a.progress.is_finite()
            && b.progress.is_finite()
            && a.progress == b.progress
    })
}

/// Compute the first slot index strictly above all client metainfo slot indices.
pub(crate) fn next_archive_slot_base(client_files: &[TransferFile]) -> usize {
    let max_client_index = client_files
        .iter()
        .enumerate()
        .map(|(pos, tf)| {
            if tf.index == 0 && pos > 0 {
                pos
            } else {
                tf.index
            }
        })
        .max();
    max_client_index
        .map_or(0, |m| m.saturating_add(1))
        .max(client_files.len())
}

/// Validate processor-returned `TransferFile`s under `archive_root` (and `download_roots`
/// when configured), sort deterministically, and assign stable slot indices above client indices.
pub(crate) fn validate_and_build_archive_files(
    mut extracted: Vec<TransferFile>,
    archive_root: &Path,
    download_roots: &[PathBuf],
    base_slot_index: usize,
) -> Result<Vec<TransferFile>> {
    if extracted.is_empty() {
        return Err(MonarrError::Policy(
            "archive processor returned no extracted files".into(),
        ));
    }
    if archive_root.is_symlink() {
        return Err(MonarrError::Policy(
            "torrent_archive_root cannot be a symlink".into(),
        ));
    }

    let mut seen_paths = HashSet::new();
    for file in &extracted {
        if file.priority == TransferFilePriority::DoNotDownload
            || file.progress != 1.0
            || file.size_bytes == 0
            || file.verified_bytes != file.size_bytes
            || !file.path.is_absolute()
            || crate::has_parent_dir_component(&file.path)
            || !file.path.starts_with(archive_root)
            || !seen_paths.insert(file.path.clone())
        {
            return Err(MonarrError::Policy(
                "invalid or incomplete archive output file".into(),
            ));
        }

        crate::ensure_path_within_roots_sync(
            &file.path,
            &[archive_root.to_path_buf()],
            "archive output",
        )?;
        if !download_roots.is_empty() {
            crate::ensure_path_within_roots_sync(&file.path, download_roots, "archive output")?;
        }

        if file
            .path
            .ancestors()
            .take_while(|p| *p != archive_root)
            .any(Path::is_symlink)
        {
            return Err(MonarrError::Policy(
                "symlink escape blocked in archive output".into(),
            ));
        }

        let meta = std::fs::symlink_metadata(&file.path).map_err(|e| {
            MonarrError::Storage(format!(
                "missing archive output '{}': {e}",
                file.path.display()
            ))
        })?;
        if meta.file_type().is_symlink() || !meta.is_file() || meta.len() != file.size_bytes {
            return Err(MonarrError::Policy(
                "archive output metadata mismatch".into(),
            ));
        }
    }

    extracted.sort_by(|a, b| a.path.cmp(&b.path));
    for (offset, file) in extracted.iter_mut().enumerate() {
        file.index = base_slot_index
            .checked_add(offset)
            .ok_or_else(|| MonarrError::Policy("archive slot index overflow".into()))?;
    }
    Ok(extracted)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ArchiveRejection {
    pub(crate) code: &'static str,
    pub(crate) reason: String,
}

fn is_transient_archive_error(err: &MonarrError) -> bool {
    match err {
        MonarrError::Network(_) => return true,
        MonarrError::Io(io_err) => {
            if matches!(
                io_err.kind(),
                std::io::ErrorKind::Interrupted
                    | std::io::ErrorKind::TimedOut
                    | std::io::ErrorKind::WouldBlock
                    | std::io::ErrorKind::NotFound
                    | std::io::ErrorKind::PermissionDenied
            ) {
                return true;
            }
        }
        _ => {}
    }
    let lower = err.to_string().to_ascii_lowercase();
    [
        "cancelled",
        "canceled",
        "interrupted",
        "timed out",
        "timeout",
        "offline",
        "unavailable",
        "no space",
        "disk full",
        "insufficient space",
        "capacity",
        "admission",
        "processing is disabled",
        "busy",
        "claimed elsewhere",
        "active attempt no longer valid",
        "attempt ownership mismatch",
        "not in a completed state",
        "progress is incomplete",
        "still has remaining bytes",
        "pieces are incomplete",
        "incomplete or unverified archive transfer",
        "size changed during read",
        "size or type changed",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

/// Classify a torrent archive validation or extraction error into either a definitive
/// operator-visible rejection (`Some`) or a transient retryable state (`None`).
pub(crate) fn classify_archive_error(err: &MonarrError) -> Option<ArchiveRejection> {
    if is_transient_archive_error(err) {
        return None;
    }
    let lower = err.to_string().to_ascii_lowercase();
    if [
        "traversal",
        "parent dir",
        "..",
        "absolute path",
        "escape",
        "outside",
        "symlink",
        "hardlink",
        "redirected archive parent",
        "not a regular file",
        "special file",
        "device",
        "fifo",
        "path too deep",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
    {
        return Some(ArchiveRejection {
            code: "archive_hostile_traversal",
            reason: "Archive rejected: path traversal, unsafe link, or escaping entry detected."
                .to_owned(),
        });
    }
    if lower.contains("nested") || lower.contains("disguised as media") {
        return Some(ArchiveRejection {
            code: "archive_nested_forbidden",
            reason:
                "Archive rejected: nested archive or disguised parity payload is not permitted."
                    .to_owned(),
        });
    }
    if [
        "unsupported",
        "disc image",
        "cue-sheet",
        "unknown split archive",
        "missing native",
        "requires native monarr-archive",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
    {
        return Some(ArchiveRejection {
            code: "archive_unsupported_format",
            reason: "Archive rejected: unsupported archive or disc-image format.".to_owned(),
        });
    }
    if lower.contains("encrypted")
        && !lower.contains("damaged")
        && !lower.contains("extraction failed")
        || lower.contains("password")
        || lower.contains("passphrase")
    {
        return Some(ArchiveRejection {
            code: "archive_encrypted_or_password_failed",
            reason: "Archive rejected: encrypted archive requires a valid vault password."
                .to_owned(),
        });
    }
    if [
        "no extracted",
        "no verified output",
        "contains no files",
        "empty archive",
        "invalid or incomplete archive output",
        "archive output metadata mismatch",
        "expansion limit",
        "file count exceeded",
        "duplicate archive entry",
        "size overflow",
        "exceeds output byte limit",
        "entry count outside processing limits",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
    {
        return Some(ArchiveRejection {
            code: "archive_invalid_payload",
            reason: "Archive rejected: empty, oversized, duplicate, or invalid extracted payload."
                .to_owned(),
        });
    }
    if [
        "extraction failed",
        "corrupt",
        "damaged",
        "crc",
        "checksum",
        "malformed",
        "truncated",
        "unexpected eof",
        "non-utf-8",
        "missing archive volume",
        "duplicate archive volume",
        "missing archive length",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
    {
        return Some(ArchiveRejection {
            code: "archive_corrupt_or_rejected",
            reason:
                "Archive rejected: hostile, encrypted, corrupt, or invalid archive extraction failed."
                    .to_owned(),
        });
    }
    if matches!(err, MonarrError::Policy(_) | MonarrError::Parse(_)) {
        let sanitized = monarr_db::Database::sanitize_transfer_hold_reason(&err.to_string());
        return Some(ArchiveRejection {
            code: "archive_rejected",
            reason: format!("Archive rejected: {sanitized}"),
        });
    }
    None
}

/// Classify a manifest-level `ArchiveSelection::Refuse` reason into a definitive durable hold
/// (`Some`) or transient waiting state (`None`).
pub(crate) fn classify_manifest_refusal(reason: &'static str) -> Option<ArchiveRejection> {
    let lower = reason.to_ascii_lowercase();
    if lower.contains("incomplete or unverified archive transfer") {
        return None;
    }
    if lower.contains("disc image") || lower.contains("cue-sheet") || lower.contains("unsupported")
    {
        return Some(ArchiveRejection {
            code: "archive_unsupported_format",
            reason: monarr_db::Database::sanitize_transfer_hold_reason(reason),
        });
    }
    Some(ArchiveRejection {
        code: "archive_manifest_refused",
        reason: monarr_db::Database::sanitize_transfer_hold_reason(reason),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn make_file(index: usize, path: PathBuf, bytes: &[u8]) -> TransferFile {
        std::fs::write(&path, bytes).unwrap();
        let len = bytes.len() as u64;
        TransferFile {
            index,
            path,
            size_bytes: len,
            verified_bytes: len,
            progress: 1.0,
            priority: TransferFilePriority::Normal,
        }
    }

    fn make_transfer(save_path: PathBuf, files: Vec<TransferFile>) -> TransferInfo {
        TransferInfo {
            backend: TransferBackendKind::Qbittorrent,
            state: TransferState::Seeding,
            has_metadata: Some(true),
            amount_left: Some(0),
            progress: 1.0,
            save_path,
            files,
            ..Default::default()
        }
    }

    #[test]
    fn archive_selection_accepts_complete_single_and_multivolume_sets_without_sibling_scan() {
        let dir = tempdir().unwrap();
        let save = dir.path().join("dl");
        std::fs::create_dir_all(&save).unwrap();

        // Sibling unrelated archive on disk must be ignored (no sibling scan).
        std::fs::write(save.join("sibling_unlisted.rar"), b"sibling").unwrap();

        let part1 = make_file(0, save.join("Show.S01E01.part01.rar"), b"p1");
        let part2 = make_file(1, save.join("Show.S01E01.part02.rar"), b"p2");
        let mut nfo = make_file(2, save.join("Show.S01E01.nfo"), b"nfo");
        nfo.priority = TransferFilePriority::DoNotDownload;
        let info = make_transfer(save.clone(), vec![part1, part2, nfo]);
        assert_eq!(select_exclusive_archive_set(&info), ArchiveSelection::Ready);

        let old_main = make_file(0, save.join("Movie.2024.rar"), b"m0");
        let old_r00 = make_file(1, save.join("Movie.2024.r00"), b"r0");
        let old_r01 = make_file(2, save.join("Movie.2024.r01"), b"r1");
        let info_old = make_transfer(save.clone(), vec![old_main, old_r00, old_r01]);
        assert_eq!(
            select_exclusive_archive_set(&info_old),
            ArchiveSelection::Ready
        );

        let z01 = make_file(0, save.join("Pack.z01"), b"z1");
        let zip_main = make_file(1, save.join("Pack.zip"), b"zm");
        let info_zip = make_transfer(save.clone(), vec![z01, zip_main]);
        assert_eq!(
            select_exclusive_archive_set(&info_zip),
            ArchiveSelection::Ready
        );

        let tar_gz = make_file(0, save.join("Release.tar.gz"), b"tgz");
        assert_eq!(
            select_exclusive_archive_set(&make_transfer(save.clone(), vec![tar_gz])),
            ArchiveSelection::Ready
        );

        let s001 = make_file(0, save.join("Film.7z.001"), b"s1");
        let s002 = make_file(1, save.join("Film.7z.002"), b"s2");
        let info_split = make_transfer(save, vec![s001, s002]);
        assert_eq!(
            select_exclusive_archive_set(&info_split),
            ArchiveSelection::Ready
        );
    }

    #[test]
    fn archive_selection_refuses_gaps_mixed_media_donotdownload_incomplete_and_ambiguous() {
        let dir = tempdir().unwrap();
        let save = dir.path().join("dl");
        let sub = save.join("sub");
        std::fs::create_dir_all(&sub).unwrap();

        // Raw media-only (even with selected .nfo) returns NotArchive.
        let mkv = make_file(0, save.join("Movie.2024.mkv"), b"video");
        let raw_nfo = make_file(1, save.join("Movie.2024.nfo"), b"nfo");
        assert_eq!(
            select_exclusive_archive_set(&make_transfer(
                save.clone(),
                vec![mkv.clone(), raw_nfo.clone()]
            )),
            ArchiveSelection::NotArchive
        );

        // Volume gap: part01 + part03 (missing part02).
        let p1 = make_file(0, save.join("Pack.part01.rar"), b"p1");
        let p3 = make_file(1, save.join("Pack.part03.rar"), b"p3");
        assert!(matches!(
            select_exclusive_archive_set(&make_transfer(save.clone(), vec![p1.clone(), p3])),
            ArchiveSelection::Refuse { .. }
        ));

        // Alias duplicate: part01 + part1.
        let p1_alias = make_file(1, save.join("Pack.part1.rar"), b"p1a");
        assert!(matches!(
            select_exclusive_archive_set(&make_transfer(save.clone(), vec![p1.clone(), p1_alias])),
            ArchiveSelection::Refuse { .. }
        ));

        // Different parent directory.
        let p2_sub = make_file(1, sub.join("Pack.part02.rar"), b"p2");
        assert!(matches!(
            select_exclusive_archive_set(&make_transfer(save.clone(), vec![p1.clone(), p2_sub])),
            ArchiveSelection::Refuse { .. }
        ));

        // Old RAR missing .rar main volume.
        let r00 = make_file(0, save.join("Old.r00"), b"r0");
        assert!(matches!(
            select_exclusive_archive_set(&make_transfer(save.clone(), vec![r00])),
            ArchiveSelection::Refuse { .. }
        ));

        // Mixed media: .rar + .mkv selected.
        assert!(matches!(
            select_exclusive_archive_set(&make_transfer(save.clone(), vec![p1.clone(), mkv])),
            ArchiveSelection::Refuse { .. }
        ));

        // Unrelated non-companion file alongside archive: .rar + .exe selected is still refused,
        // and non-RAR .zip + .nfo selected is still refused.
        let exe_file = make_file(1, save.join("Pack.exe"), b"exe");
        assert!(matches!(
            select_exclusive_archive_set(&make_transfer(save.clone(), vec![p1.clone(), exe_file])),
            ArchiveSelection::Refuse { .. }
        ));
        let zip_only = make_file(0, save.join("ZipWithNfo.zip"), b"zm");
        assert!(matches!(
            select_exclusive_archive_set(&make_transfer(save.clone(), vec![zip_only, raw_nfo])),
            ArchiveSelection::Refuse { .. }
        ));

        // DoNotDownload on an archive volume.
        let mut p2_skip = make_file(1, save.join("Pack.part02.rar"), b"p2");
        p2_skip.priority = TransferFilePriority::DoNotDownload;
        assert!(matches!(
            select_exclusive_archive_set(&make_transfer(save.clone(), vec![p1.clone(), p2_skip])),
            ArchiveSelection::Refuse { .. }
        ));

        // DoNotDownload on .z01 or .par2 alongside selected non-RAR archive.
        let zip_main = make_file(0, save.join("ZipSet.zip"), b"zm");
        let mut z01_skip = make_file(1, save.join("ZipSet.z01"), b"z1");
        z01_skip.priority = TransferFilePriority::DoNotDownload;
        assert!(matches!(
            select_exclusive_archive_set(&make_transfer(
                save.clone(),
                vec![zip_main.clone(), z01_skip]
            )),
            ArchiveSelection::Refuse { .. }
        ));

        let mut par2_skip = make_file(1, save.join("ZipSet.par2"), b"par");
        par2_skip.priority = TransferFilePriority::DoNotDownload;
        assert!(matches!(
            select_exclusive_archive_set(&make_transfer(save.clone(), vec![zip_main, par2_skip])),
            ArchiveSelection::Refuse { .. }
        ));

        // Incomplete archive volume.
        let mut p2_inc = make_file(1, save.join("Pack.part02.rar"), b"p2");
        p2_inc.verified_bytes = 1;
        assert!(matches!(
            select_exclusive_archive_set(&make_transfer(save.clone(), vec![p1.clone(), p2_inc])),
            ArchiveSelection::Refuse { .. }
        ));

        // Ambiguous multiple archive sets.
        let other = make_file(1, save.join("Disc2.rar"), b"d2");
        assert!(matches!(
            select_exclusive_archive_set(&make_transfer(save, vec![p1, other])),
            ArchiveSelection::Refuse { .. }
        ));
    }

    #[test]
    fn archive_output_validation_assigns_stable_indices_above_client_slots() {
        let dir = tempdir().unwrap();
        let dl_root = dir.path().join("downloads");
        let archive_root = dl_root.join("extracted");
        let outside_root = dir.path().join("outside");
        std::fs::create_dir_all(&archive_root).unwrap();
        std::fs::create_dir_all(&outside_root).unwrap();

        let valid_root =
            validate_archive_root(&archive_root, std::slice::from_ref(&dl_root)).unwrap();
        assert!(validate_archive_root(&outside_root, std::slice::from_ref(&dl_root)).is_err());

        let client_files = vec![
            TransferFile {
                index: 0,
                ..Default::default()
            },
            TransferFile {
                index: 4,
                ..Default::default()
            },
        ];
        let base = next_archive_slot_base(&client_files);
        assert_eq!(base, 5);

        let b_out = make_file(0, valid_root.join("b.mkv"), b"video-b");
        let a_out = make_file(0, valid_root.join("a.mkv"), b"video-a");
        let validated = validate_and_build_archive_files(
            vec![b_out, a_out],
            &valid_root,
            std::slice::from_ref(&dl_root),
            base,
        )
        .unwrap();
        assert_eq!(validated[0].path.file_name().unwrap(), "a.mkv");
        assert_eq!(validated[0].index, 5);
        assert_eq!(validated[1].path.file_name().unwrap(), "b.mkv");
        assert_eq!(validated[1].index, 6);

        let escaped = make_file(0, outside_root.join("escape.mkv"), b"bad");
        assert!(
            validate_and_build_archive_files(vec![escaped], &valid_root, &[dl_root], base,)
                .is_err()
        );
    }

    #[test]
    fn inspect_archive_manifest_reports_selected_slots_and_refusals() {
        let dir = tempdir().unwrap();
        let save = dir.path().join("dl");
        std::fs::create_dir_all(&save).unwrap();

        assert!(matches!(
            inspect_archive_manifest(&[]),
            ArchiveManifestSelection::NotArchive
        ));

        let part1 = make_file(0, save.join("Show.S01E01.part01.rar"), b"p1");
        let part2 = make_file(1, save.join("Show.S01E01.part02.rar"), b"p2");
        let mut nfo = make_file(2, save.join("Show.S01E01.nfo"), b"nfo");
        nfo.priority = TransferFilePriority::DoNotDownload;

        let files = vec![part1.clone(), part2, nfo];
        assert!(matches!(
            inspect_archive_manifest(&files),
            ArchiveManifestSelection::Ready(ref selected)
                if selected.iter().map(|f| f.index).collect::<Vec<_>>() == [0, 1]
        ));

        let mut nan_part = make_file(1, save.join("Show.S01E01.part02.rar"), b"p2");
        nan_part.progress = f64::NAN;
        assert!(matches!(
            inspect_archive_manifest(&[part1, nan_part]),
            ArchiveManifestSelection::Refuse { .. }
        ));
    }

    #[test]
    fn archive_manifest_matches_detects_structural_changes_and_ignores_benign_counters() {
        let dir = tempdir().unwrap();
        let save = dir.path().join("dl");
        std::fs::create_dir_all(&save).unwrap();
        assert!(validate_archive_root(Path::new("relative/archive"), &[]).is_err());

        let zip = make_file(0, save.join("Movie.2024.zip"), b"zip-data");
        let mut nfo = make_file(1, save.join("Movie.2024.nfo"), b"nfo-data");
        nfo.priority = TransferFilePriority::DoNotDownload;
        nfo.progress = 0.0;
        nfo.verified_bytes = 0;

        let base = make_transfer(save.clone(), vec![zip, nfo]);
        let mut benign = base.clone();
        benign.num_seeds = Some(42);
        benign.num_leechs = Some(3);
        benign.uploaded_bytes = 1_024_000;
        benign.upload_rate_bps = 50_000;
        benign.ratio = 2.5;
        benign.seed_time_secs = 900;
        assert!(archive_manifest_matches(&base, &benign));

        let mut changed_save = base.clone();
        changed_save.save_path = dir.path().join("other");
        assert!(!archive_manifest_matches(&base, &changed_save));

        let mut changed_idx = base.clone();
        changed_idx.files[0].index = 3;
        assert!(!archive_manifest_matches(&base, &changed_idx));

        let mut changed_name = base.clone();
        changed_name.files[0].path = save.join("Renamed.zip");
        assert!(!archive_manifest_matches(&base, &changed_name));

        let mut changed_size = base.clone();
        changed_size.files[0].size_bytes += 1;
        assert!(!archive_manifest_matches(&base, &changed_size));

        let mut changed_neighbor_prio = base.clone();
        changed_neighbor_prio.files[1].priority = TransferFilePriority::Normal;
        assert!(!archive_manifest_matches(&base, &changed_neighbor_prio));

        let mut changed_progress = base.clone();
        changed_progress.files[0].progress = 0.5;
        assert!(!archive_manifest_matches(&base, &changed_progress));

        let mut added_neighbor = base.clone();
        added_neighbor
            .files
            .push(make_file(2, save.join("extra.mkv"), b"vid"));
        assert!(!archive_manifest_matches(&base, &added_neighbor));
    }

    #[test]
    fn inspect_archive_manifest_holds_unsupported_formats_and_disc_images_explicitly() {
        let dir = tempdir().unwrap();
        let save = dir.path().join("dl");
        std::fs::create_dir_all(&save).unwrap();

        for (name, expected_fragment) in [
            ("Movie.2024.iso", "disc image"),
            ("Album.cue", "cue-sheet"),
            ("Stream.zst", "missing native monarr-archive capability"),
            ("Archive.cab", "missing native monarr-archive capability"),
            ("Stream.bz2", "missing native monarr-archive capability"),
        ] {
            let f = make_file(0, save.join(name), b"payload");
            match inspect_archive_manifest(&[f]) {
                ArchiveManifestSelection::Refuse { reason } => {
                    assert!(
                        reason.contains(expected_fragment),
                        "{name}: unexpected reason {reason}"
                    );
                }
                other => panic!("{name}: expected Refuse, got {other:?}"),
            }
        }

        // Native .tb2 bzip-tar and .tar.zst / .tzst zstd-tar variants are qualified cleanly.
        for name in ["Pack.tb2", "Pack.tar.zst", "Pack.tar.zstd", "Pack.tzst"] {
            let f = make_file(0, save.join(name), b"archive");
            assert!(
                matches!(
                    inspect_archive_manifest(&[f]),
                    ArchiveManifestSelection::Ready(_)
                ),
                "{name} must be selected as a supported native monarr-archive"
            );
        }
    }

    #[test]
    fn scene_rar_companions_and_sample_subdirs_select_exclusively_rar_volumes() {
        let dir = tempdir().unwrap();
        let save = dir.path().join("Scene.Movie.2026.1080p.BluRay-GRP");
        let sample_dir = save.join("Sample");
        let subs_dir = save.join("Subs");
        std::fs::create_dir_all(&sample_dir).unwrap();
        std::fs::create_dir_all(&subs_dir).unwrap();

        let rar = make_file(0, save.join("grp-movie.rar"), b"rar-main");
        let r00 = make_file(1, save.join("grp-movie.r00"), b"rar-00");
        let r01 = make_file(2, save.join("grp-movie.r01"), b"rar-01");
        let sfv = make_file(3, save.join("grp-movie.sfv"), b"sfv");
        let par2 = make_file(4, save.join("grp-movie.par2"), b"par2");
        let nfo = make_file(5, save.join("grp-movie.nfo"), b"nfo");
        let diz = make_file(6, save.join("file_id.diz"), b"diz");
        let txt = make_file(7, save.join("readme.txt"), b"txt");
        let jpg = make_file(8, save.join("proof.jpg"), b"jpg");
        let png = make_file(9, save.join("poster.png"), b"png");
        let srt = make_file(10, subs_dir.join("grp-movie.en.srt"), b"srt");
        let sub = make_file(11, subs_dir.join("grp-movie.sub"), b"sub");
        let idx = make_file(12, subs_dir.join("grp-movie.idx"), b"idx");
        let sample = make_file(13, sample_dir.join("grp-movie-sample.mkv"), b"sample-mkv");

        let mut par2_skipped = par2.clone();
        par2_skipped.index = 14;
        par2_skipped.path = save.join("grp-movie.vol00+01.par2");
        std::fs::write(&par2_skipped.path, b"par2vol").unwrap();
        par2_skipped.priority = TransferFilePriority::DoNotDownload;

        let files = vec![
            rar,
            r00,
            r01,
            sfv,
            par2,
            nfo,
            diz,
            txt,
            jpg,
            png,
            srt,
            sub,
            idx,
            sample,
            par2_skipped,
        ];
        match inspect_archive_manifest(&files) {
            ArchiveManifestSelection::Ready(selected) => {
                let indices: Vec<usize> = selected.iter().map(|f| f.index).collect();
                assert_eq!(
                    indices,
                    vec![0, 1, 2],
                    "only RAR volumes should be selected"
                );
            }
            other => panic!("expected Ready for scene RAR with companions, got {other:?}"),
        }

        let transfer = make_transfer(save, files);
        assert_eq!(
            select_exclusive_archive_set(&transfer),
            ArchiveSelection::Ready
        );
    }

    #[test]
    fn archive_error_classifier_separates_definitive_rejections_from_transient_states() {
        let trav = classify_archive_error(&MonarrError::Policy(
            "archive entry path traversal blocked: /tmp/secret/escape.mkv".into(),
        ))
        .expect("traversal must be definitive");
        assert_eq!(trav.code, "archive_hostile_traversal");
        assert!(!trav.reason.contains("/tmp/secret"));

        let nested = classify_archive_error(&MonarrError::Policy(
            "nested archive or parity file held for review".into(),
        ))
        .expect("nested archive must be definitive");
        assert_eq!(nested.code, "archive_nested_forbidden");

        let unsupported = classify_archive_error(&MonarrError::Policy(
            "disc image or cue-sheet format unsupported; holding for review".into(),
        ))
        .expect("unsupported format must be definitive");
        assert_eq!(unsupported.code, "archive_unsupported_format");

        let missing_capability = classify_archive_error(&MonarrError::Policy(
            "torrent archive extraction refused: missing native monarr-archive capability".into(),
        ))
        .expect("missing archive capability must be definitive");
        assert_eq!(missing_capability.code, "archive_unsupported_format");

        let encrypted = classify_archive_error(&MonarrError::Policy(
            "encrypted archive password mismatch".into(),
        ))
        .expect("encrypted error must be definitive");
        assert_eq!(encrypted.code, "archive_encrypted_or_password_failed");

        let empty = classify_archive_error(&MonarrError::Policy(
            "archive processor returned no extracted files".into(),
        ))
        .expect("empty payload must be definitive");
        assert_eq!(empty.code, "archive_invalid_payload");

        // Native monarr-usenet combined hostile/damaged/encrypted message must be definitive
        // (and MUST NOT be misclassified as transient due to "incomplete set").
        let native_fail = classify_archive_error(&MonarrError::Policy(
            "archive extraction failed, encrypted, damaged or incomplete set".into(),
        ))
        .expect("native extraction failure must be definitive");
        assert_eq!(native_fail.code, "archive_corrupt_or_rejected");

        // Transient conditions MUST return None so recovery retries without persisting a hold.
        for transient in [
            MonarrError::Network("upstream reset".into()),
            MonarrError::Io(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "timed out",
            )),
            MonarrError::Io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "vanished",
            )),
            MonarrError::Policy("torrent archive processing cancelled".into()),
            MonarrError::Policy("owned archive processing is disabled".into()),
            MonarrError::Policy("admission capacity exhausted".into()),
            MonarrError::Policy("incomplete or unverified archive transfer".into()),
            MonarrError::Internal("synthetic extract failure".into()),
        ] {
            assert!(
                classify_archive_error(&transient).is_none(),
                "expected transient None for {transient:?}"
            );
        }

        assert!(classify_manifest_refusal("incomplete or unverified archive transfer").is_none());
        let manifest_iso = classify_manifest_refusal(
            "disc image or cue-sheet format unsupported; holding for review",
        )
        .expect("ISO refusal must persist durable hold");
        assert_eq!(manifest_iso.code, "archive_unsupported_format");
    }
}
