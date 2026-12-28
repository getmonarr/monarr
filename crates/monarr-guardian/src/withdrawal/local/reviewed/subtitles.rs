//! Subtitles Monarr saved beside an original. They can go with it when the
//! kept copy already has the same language and kind. Any other companion file
//! keeps the original in place.
use super::*;
use crate::withdrawal::preference::tagged_language;
use monarr_core::mediainfo::MediaSubtitleTrack;
use monarr_storage::VerifiedCompanion;

pub(super) const FOREIGN: Held =
    Cow::Borrowed("Other files share its name that Monarr did not add.");
pub(super) const CHANGED: Held =
    Cow::Borrowed("Its subtitle files changed after Monarr saved them.");
pub(super) const UNVERIFIED: Held = Cow::Borrowed(
    "Monarr has no valid checksum for an original subtitle. Keep both copies and check the subtitle file.",
);
pub(super) const UNMATCHED: Held =
    Cow::Borrowed("Monarr can’t verify a matching subtitle on the copy to keep.");

#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub(super) struct Subtitle {
    pub(super) path: PathBuf,
    language: String,
    forced: bool,
    hearing_impaired: bool,
    sha256: Option<String>,
    size_bytes: u64,
}

/// What the catalog says about both files.
#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct Subtitles {
    pub(super) own: Vec<Subtitle>,
    kept: Vec<Subtitle>,
    embedded: Vec<MediaSubtitleTrack>,
}

fn saved(c: &Connection, id: &str) -> Result<Vec<Subtitle>> {
    c.prepare_cached(
        "SELECT path,language,forced,hearing_impaired,sha256,size_bytes FROM subtitle_tracks
         WHERE media_file_id=?1 ORDER BY path",
    )
    .and_then(|mut q| {
        q.query_map([id], |r| {
            Ok(Subtitle {
                path: PathBuf::from(r.get::<_, String>(0)?),
                language: r.get(1)?,
                forced: r.get(2)?,
                hearing_impaired: r.get(3)?,
                sha256: r.get(4)?,
                size_bytes: r.get(5)?,
            })
        })?
        .collect()
    })
    .map_err(db_error)
}

pub(super) fn load(c: &Connection, old: &str, new: &str) -> Result<Subtitles> {
    let own = saved(c, old)?;
    if own.is_empty() {
        return Ok(Subtitles::default());
    }
    let info = c
        .prepare_cached("SELECT mediainfo_json FROM media_file_details WHERE media_file_id=?1")
        .and_then(|mut q| q.query_row([new], |r| r.get::<_, Option<String>>(0)))
        .optional()
        .map_err(db_error)?
        .flatten()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .filter(|v| v["probe_source"] == "ffprobe");
    Ok(Subtitles {
        own,
        kept: saved(c, new)?,
        embedded: info
            .and_then(|mut v| serde_json::from_value(v["subtitle_tracks"].take()).ok())
            .unwrap_or_default(),
    })
}

/// Drop one deleted subtitle from the catalog and note it in the history.
pub(super) fn forget(c: &Connection, id: &str, s: &Subtitle) -> Result<()> {
    let row = params![id, s.path.to_str(), Utc::now().to_rfc3339()];
    c.execute(
        "INSERT INTO subtitle_history(id,catalog_item_id,media_file_id,action,language,forced,
            hearing_impaired,provider,provider_sub_id,score,detail_json,created_at)
         SELECT lower(hex(randomblob(16))),catalog_item_id,media_file_id,'deleted',language,forced,
            hearing_impaired,provider,provider_sub_id,score,json_object('old_path',path),?3
         FROM subtitle_tracks WHERE media_file_id=?1 AND path=?2",
        row,
    )
    .and_then(|_| {
        c.execute(
            "DELETE FROM subtitle_tracks WHERE media_file_id=?1 AND path=?2",
            params![id, s.path.to_str()],
        )
    })
    .map_err(db_error)?;
    Ok(())
}

// Every other name that starts like the video's. None if it cannot be read in
// full, the same limit as the check that automation uses.
fn companions(video: &Path) -> Option<Vec<PathBuf>> {
    let prefix = format!("{}.", video.file_stem()?.to_str()?.to_lowercase());
    let mut found = Vec::new();
    for (i, entry) in std::fs::read_dir(video.parent()?).ok()?.enumerate() {
        let path = entry.ok()?.path();
        if i >= 4096 {
            return None;
        }
        if path != video
            && path
                .file_name()?
                .to_str()?
                .to_lowercase()
                .starts_with(&prefix)
        {
            found.push(path);
        }
    }
    found.sort();
    Some(found)
}

/// One original and the exact separate file that covers it, if needed.
/// These live checks never enter the review fingerprint or a recovery receipt.
pub(super) struct VerifiedSubtitle {
    original: VerifiedCompanion,
    kept: Option<VerifiedCompanion>,
}

impl VerifiedSubtitle {
    pub(super) fn check_current(&self) -> Result<()> {
        self.original
            .check_current()
            .map_err(|_| MonarrError::Policy(CHANGED.into()))?;
        if let Some(kept) = &self.kept {
            kept.check_current()
                .map_err(|_| MonarrError::Policy(UNMATCHED.into()))?;
        }
        Ok(())
    }
}

impl Subtitle {
    /// Require a saved checksum even for the review, before a torrent can be
    /// stopped. A legacy record with only a path and size cannot prove ownership.
    fn on_disk(
        &self,
        root: &PathBuf,
        read: bool,
    ) -> std::result::Result<(FileIdentity, Option<VerifiedCompanion>), Held> {
        let sha = self
            .sha256
            .as_deref()
            .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
            .ok_or(UNVERIFIED)?;
        let roots = std::slice::from_ref(root);
        let id = StorageEngine::catalog_source_identity(&self.path, roots).map_err(|_| CHANGED)?;
        if self.path.canonicalize().map_err(|_| CHANGED)? != self.path
            || id.ino == 0
            || id.nlink != 1
            || id.size_bytes == 0
            || id.size_bytes != self.size_bytes
        {
            return Err(CHANGED);
        }
        let proof = if read {
            Some(VerifiedCompanion::verify(&self.path, roots, &id, sha).map_err(|_| CHANGED)?)
        } else {
            None
        };
        Ok((id, proof))
    }

    fn same_kind(&self, forced: bool, hearing_impaired: bool) -> bool {
        self.forced == forced && self.hearing_impaired == hearing_impaired
    }

    // Text only: a picture track cannot be restyled, searched or resynced. A
    // title can also reveal a partial track whose flags were never set.
    fn embedded_in(&self, track: &MediaSubtitleTrack) -> bool {
        let title = track.title.as_deref().unwrap_or_default().to_lowercase();
        let wanted = tagged_language(&self.language);
        self.same_kind(track.forced, track.hearing_impaired)
            && ["subrip", "ass", "ssa", "mov_text", "webvtt"].contains(&track.codec.as_str())
            && !["forced", "sign", "song", "comment", "sdh"]
                .iter()
                .any(|word| title.contains(word))
            && wanted.is_some()
            && track.language.as_deref().and_then(tagged_language) == wanted
    }
}

impl Subtitles {
    /// The original's own subtitles in catalog order, or why they hold it.
    pub(super) fn inspect(
        &self,
        pair: &LocalPair,
        mut checks: Option<&mut Vec<VerifiedSubtitle>>,
    ) -> std::result::Result<Vec<FileIdentity>, Held> {
        let found = companions(&pair.original).ok_or(FOREIGN)?;
        if !found.iter().all(|f| self.own.iter().any(|s| s.path == *f)) {
            return Err(FOREIGN);
        }
        if found.len() != self.own.len() {
            return Err(CHANGED);
        }
        if found.is_empty() {
            return Ok(Vec::new());
        }
        let beside = companions(&pair.kept).unwrap_or_default();
        let mut ids = Vec::with_capacity(self.own.len());
        let read = checks.is_some();
        for s in &self.own {
            let (id, original) = s.on_disk(&pair.root, read)?;
            let kept = if self.embedded.iter().any(|t| s.embedded_in(t)) {
                None
            } else {
                self.kept
                    .iter()
                    .filter(|k| {
                        s.same_kind(k.forced, k.hearing_impaired)
                            && s.language.eq_ignore_ascii_case(&k.language)
                            && beside.contains(&k.path)
                    })
                    .find_map(|k| k.on_disk(&pair.root, read).ok())
                    .ok_or(UNMATCHED)?
                    .1
            };
            if let Some(proofs) = &mut checks {
                proofs.push(VerifiedSubtitle {
                    original: original.ok_or(CHANGED)?,
                    kept,
                });
            }
            ids.push(id);
        }
        Ok(ids)
    }
}
