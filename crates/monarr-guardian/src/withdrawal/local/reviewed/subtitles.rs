//! Subtitles Monarr saved beside an original. They can go with it when the
//! kept copy already has the same language and kind. Any other companion file
//! keeps the original in place.
use super::*;
use crate::withdrawal::preference::tagged_language;
use monarr_core::mediainfo::{mediainfo_fingerprint, MediaInfoSummary, MediaSubtitleTrack};
use monarr_storage::VerifiedCompanion;
use std::collections::HashSet;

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
    embedded: Embedded,
}

#[derive(Clone, Debug, Default, PartialEq)]
struct Embedded {
    tracks: Vec<MediaSubtitleTrack>,
    fingerprint: Option<String>,
}

impl Embedded {
    fn read(raw: &str, fingerprint: Option<String>) -> Option<Self> {
        let mut v: Value = serde_json::from_str(raw).ok()?;
        if v["probe_source"] == "ffprobe" {
            // Legacy inventories predate the file fingerprint and explicit flags.
            return Some(Self {
                tracks: serde_json::from_value(v["subtitle_tracks"].take()).ok()?,
                fingerprint: None,
            });
        }

        // Only the full video container reader establishes embedded coverage.
        // The general cache decoder defaults missing flags to false, which could
        // otherwise turn a partial record into proof of a full subtitle.
        let fingerprint = fingerprint?;
        if v["probe_source"] != "native_container"
            || v["schema_version"] != 1
            || !v["audio_tracks"]
                .as_array()?
                .iter()
                .all(|row| row.get("stream_index").is_some() && row.get("language").is_some())
            || !v["subtitle_tracks"].as_array()?.iter().all(|row| {
                [
                    "stream_index",
                    "title",
                    "default",
                    "forced",
                    "hearing_impaired",
                ]
                .iter()
                .all(|key| row.get(key).is_some())
            })
        {
            return None;
        }
        let info: MediaInfoSummary = serde_json::from_value(v).ok()?;
        if !matches!(
            info.container.as_deref()?.split(',').next()?,
            "matroska" | "webm" | "mov" | "mp4"
        ) || info.video_width? == 0
            || info.video_height? == 0
            || info.video_codec.as_deref()?.is_empty()
            || info.audio_tracks.is_empty()
            || info.subtitle_tracks.is_empty()
        {
            return None;
        }
        let mut streams = HashSet::new();
        for audio in &info.audio_tracks {
            if audio.codec.is_empty() || !streams.insert(audio.stream_index) {
                return None;
            }
        }
        let mut languages = HashSet::new();
        for track in &info.subtitle_tracks {
            let language = track.language.as_deref()?;
            if !streams.insert(track.stream_index) || track.codec.is_empty() || language.is_empty()
            {
                return None;
            }
            languages.insert(language);
        }
        if languages != info.subtitle_languages.iter().map(String::as_str).collect() {
            return None;
        }
        Some(Self {
            tracks: info.subtitle_tracks,
            fingerprint: Some(fingerprint),
        })
    }

    fn tracks_for(&self, kept: &FileIdentity) -> &[MediaSubtitleTrack] {
        if let Some(expected) = &self.fingerprint {
            let current = mediainfo_fingerprint(
                kept.dev,
                kept.ino,
                kept.size_bytes,
                kept.modified_at.timestamp(),
            );
            if *expected != current {
                return &[];
            }
        }
        &self.tracks
    }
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
    let embedded = c
        .prepare_cached(
            "SELECT mediainfo_json,mediainfo_fingerprint FROM media_file_details
             WHERE media_file_id=?1",
        )
        .and_then(|mut q| q.query_row([new], |r| Ok((r.get::<_, Option<String>>(0)?, r.get(1)?))))
        .optional()
        .map_err(db_error)?
        .and_then(|(raw, fingerprint)| Embedded::read(&raw?, fingerprint))
        .unwrap_or_default();
    Ok(Subtitles {
        own,
        kept: saved(c, new)?,
        embedded,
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
        kept: &FileIdentity,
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
        let tracks = self.embedded.tracks_for(kept);
        let mut ids = Vec::with_capacity(self.own.len());
        let read = checks.is_some();
        for s in &self.own {
            let (id, original) = s.on_disk(&pair.root, read)?;
            let kept = if tracks.iter().any(|t| s.embedded_in(t)) {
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

#[test]
fn native_subtitle_proof_requires_complete_current_inventory() {
    let file = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(file.path(), b"kept").unwrap();
    let id = StorageEngine::inspect_file(file.path()).unwrap();
    let fingerprint =
        mediainfo_fingerprint(id.dev, id.ino, id.size_bytes, id.modified_at.timestamp());
    let c = Connection::open_in_memory().unwrap();
    c.execute_batch(
        "CREATE TABLE subtitle_tracks(media_file_id,path,language,forced,hearing_impaired,sha256,size_bytes);
         INSERT INTO subtitle_tracks VALUES('old','old.fr.srt','fr',0,0,NULL,5);
         CREATE TABLE media_file_details(media_file_id,mediainfo_json,mediainfo_fingerprint);
         INSERT INTO media_file_details VALUES('kept',NULL,NULL);",
    )
    .unwrap();
    let covers = |info: &Value, stamp: Option<&str>| {
        c.execute(
            "UPDATE media_file_details SET mediainfo_json=?1,mediainfo_fingerprint=?2",
            params![info.to_string(), stamp],
        )
        .unwrap();
        let subs = load(&c, "old", "kept").unwrap();
        subs.embedded
            .tracks_for(&id)
            .iter()
            .any(|t| subs.own[0].embedded_in(t))
    };
    let full = serde_json::json!({
        "schema_version":1,"probe_source":"native_container","container":"matroska,webm",
        "video_width":1280,"video_height":720,"video_codec":"x264",
        "audio_tracks":[{"stream_index":1,"codec":"aac","language":"eng"}],
        "audio_languages":["eng"],"subtitle_languages":["fre"],
        "subtitle_tracks":[{"stream_index":2,"codec":"subrip","language":"fre",
            "title":null,"default":false,"forced":false,"hearing_impaired":false}]
    });
    let current = Some(fingerprint.as_str());
    assert!(covers(&full, current));
    assert!(!covers(&full, None));
    assert!(!covers(&full, Some("different-file")));
    for (field, value) in [
        ("probe_source", serde_json::json!("container_header")),
        ("probe_source", serde_json::json!("native_m4a")),
        ("audio_tracks", serde_json::json!([{}])),
        ("subtitle_languages", serde_json::json!(["eng"])),
        ("video_width", serde_json::json!(0)),
    ] {
        let mut bad = full.clone();
        bad[field] = value;
        assert!(!covers(&bad, current));
    }
    for (field, value) in [
        ("stream_index", serde_json::json!(1)),
        ("title", serde_json::json!("Signs & Songs")),
        ("codec", serde_json::json!("hdmv_pgs_subtitle")),
        ("forced", serde_json::json!(true)),
        ("hearing_impaired", serde_json::json!(true)),
    ] {
        let mut bad = full.clone();
        bad["subtitle_tracks"][0][field] = value;
        assert!(!covers(&bad, current));
    }
    let mut partial = full.clone();
    partial["subtitle_tracks"][0]
        .as_object_mut()
        .unwrap()
        .remove("forced");
    assert!(!covers(&partial, current));
    let legacy = serde_json::json!({
        "probe_source":"ffprobe","subtitle_tracks":[{"codec":"subrip","language":"fre"}]
    });
    assert!(covers(&legacy, None));
}
