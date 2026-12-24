//! Subtitles Monarr saved beside an original. They can go with it when the
//! kept copy already has the same language and kind. Any other companion file
//! keeps the original in place.
use super::*;
use crate::withdrawal::preference::tagged_language;
use monarr_core::mediainfo::MediaSubtitleTrack;

pub(super) const FOREIGN: Held =
    Cow::Borrowed("Other files share its name that Monarr did not add.");
pub(super) const CHANGED: Held =
    Cow::Borrowed("Its subtitle files changed after Monarr saved them.");
pub(super) const UNMATCHED: Held =
    Cow::Borrowed("The smaller copy lacks one of its subtitle languages.");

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

impl Subtitle {
    /// Exactly the file Monarr recorded. `read` also compares its contents.
    fn on_disk(&self, root: &PathBuf, read: bool) -> Option<FileIdentity> {
        let roots = std::slice::from_ref(root);
        let id = StorageEngine::catalog_source_identity(&self.path, roots).ok()?;
        let same = |sha: &String| {
            StorageEngine::catalog_source_sha256(&self.path, roots).is_ok_and(|now| now == *sha)
        };
        (self.path.canonicalize().ok()? == self.path
            && id.ino != 0
            && id.nlink == 1
            && id.size_bytes != 0
            && id.size_bytes == self.size_bytes
            && (!read || self.sha256.as_ref().is_none_or(same)))
        .then_some(id)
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
        read: bool,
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
        let ids = self
            .own
            .iter()
            .map(|s| s.on_disk(&pair.root, read).ok_or(CHANGED))
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let beside = companions(&pair.kept).unwrap_or_default();
        let covered = |s: &Subtitle| {
            self.embedded.iter().any(|t| s.embedded_in(t))
                || self.kept.iter().any(|k| {
                    s.same_kind(k.forced, k.hearing_impaired)
                        && s.language.eq_ignore_ascii_case(&k.language)
                        && beside.contains(&k.path)
                        && k.on_disk(&pair.root, read).is_some()
                })
        };
        if !self.own.iter().all(covered) {
            return Err(UNMATCHED);
        }
        Ok(ids)
    }
}
