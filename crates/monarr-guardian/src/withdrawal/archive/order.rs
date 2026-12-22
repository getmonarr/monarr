//! For a different release order require a closed permutation, positive
//! episode titles and identical complete audio. Neither catalog binding moves.
use super::*;
use crate::withdrawal_proof::probed_stream;
use monarr_db::Database;

pub(super) struct Story {
    pub(super) file: MediaFileEntry,
    pub(super) pair: local::LocalPair,
    pub(super) original: String,
    pub(super) digest: String,
}

fn closed(slots: &[Slot]) -> bool {
    let mut keys = HashSet::new();
    let mut values = HashSet::new();
    for slot in slots {
        if let Some(id) = &slot.content_replacement {
            if id == &slot.replacement || !keys.insert(&slot.replacement) || !values.insert(id) {
                return false;
            }
        }
    }
    keys == values
}

fn single(report: &Value) -> bool {
    report["streams"].as_array().is_some_and(|streams| {
        streams
            .iter()
            .filter(|s| s["codec_type"] == "audio")
            .count()
            == 1
    })
}

fn subtitles(old: &Value, new: &Value) -> bool {
    let tracks = |v: &Value| -> Option<Vec<(String, bool, bool)>> {
        v["streams"]
            .as_array()?
            .iter()
            .filter(|s| s["codec_type"] == "subtitle")
            .map(|s| {
                let lang = s["tags"]["language"].as_str()?;
                if lang.is_empty() || lang == "und" {
                    return None;
                }
                let tag = s["tags"]["title"]
                    .as_str()
                    .unwrap_or_default()
                    .to_lowercase();
                Some((
                    lang.to_lowercase(),
                    s["disposition"]["forced"].as_u64()? != 0 || tag.contains("forced"),
                    s["disposition"]["hearing_impaired"].as_u64()? != 0 || tag.contains("sdh"),
                ))
            })
            .collect()
    };
    let (Some(before), Some(mut after)) = (tracks(old), tracks(new)) else {
        return false;
    };
    for track in before {
        let Some(i) = after.iter().position(|v| v == &track) else {
            return false;
        };
        after.swap_remove(i);
    }
    true
}

async fn same_story(
    a: &Candidate,
    b: &Candidate,
    policy: &StoragePolicy,
    tools: (&Path, &Path),
    reader: &Reader,
) -> Result<String> {
    let old = &a.source.path;
    let new = &b.kept.path;
    let (px, duration, first) = probed_stream(tools.0, old).await.ok_or_else(held)?;
    let (target, seconds, second) = probed_stream(tools.0, new).await.ok_or_else(held)?;
    require(
        policy.target_resolution.is_mismatch(px)
            && target == policy.target_resolution.px()
            && (duration - seconds).abs() <= 1.0
            && single(&first)
            && single(&second)
            && preference::audio_languages(&first, &a.pair.languages.0).is_some_and(|langs| {
                !langs.is_empty()
                    && Some(langs) == preference::audio_languages(&second, &b.pair.languages.1)
            })
            && subtitles(&first, &second),
        "story streams",
    )?;
    require(!reader(), "reader")?;
    let digest = monarr_probe::single_audio_sha256(tools.1, old)
        .await
        .ok_or_else(|| policy_error("original audio"))?;
    require(
        !reader()
            && monarr_probe::single_audio_sha256(tools.1, new)
                .await
                .as_ref()
                == Some(&digest),
        "different story audio",
    )?;
    Ok(digest)
}

pub(super) async fn verify(
    candidates: &mut [Candidate],
    request: &Request,
    policy: &StoragePolicy,
    tools: (&Path, &Path),
    reader: &Reader,
    evidence: &mut Vec<Value>,
) -> Result<()> {
    require(
        closed(&request.files)
            && request
                .files
                .iter()
                .filter(|f| f.content_replacement.is_some())
                .count()
                == candidates
                    .iter()
                    .filter(|c| c.slot.content_replacement.is_some())
                    .count(),
        "open episode order",
    )?;
    let mut audio = HashSet::new();
    for i in 0..candidates.len() {
        let a = &candidates[i];
        let Some(id) = &a.slot.content_replacement else {
            continue;
        };
        let episode = a.pair.episode.as_ref().ok_or_else(held)?;
        let mut matches = candidates.iter().filter(|b| {
            a.pair.item == b.pair.item
                && b.pair
                    .episode
                    .as_ref()
                    .is_some_and(|other| episode.matches_story(&a.pair.original, other))
        });
        let b = matches
            .next()
            .ok_or_else(|| policy_error("missing story"))?;
        require(
            matches.next().is_none()
                && &b.kept.id == id
                && b.slot.content_replacement.is_some()
                && (a.kept.dev, a.kept.ino) != (b.kept.dev, b.kept.ino),
            "ambiguous story",
        )?;
        let digest = same_story(a, b, policy, tools, reader).await?;
        evidence.push(json!([a.source.id, b.kept.id, b.digest, digest]));
        require(audio.insert(digest), "repeated story audio")?;
        candidates[i].story = Some(Story {
            file: b.kept.clone(),
            pair: b.pair.clone(),
            original: b.source.id.clone(),
            digest: b.digest.clone(),
        });
    }
    Ok(())
}

impl Story {
    pub(super) async fn recheck(&self, db: &Database) -> Result<MediaRevision> {
        StorageEngine::new(db.clone())
            .ensure_public_paths(&[&self.file.path])
            .await?;
        let revision = db.capture_file_revision(&self.file).await?;
        require(revision.sha256() == self.digest, "story file changed")?;
        Ok(revision)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn archive_reordering_must_be_a_closed_unique_permutation() {
        let slot = |a: &str, b: &str| Slot {
            original: format!("old-{a}"),
            replacement: a.into(),
            snapshot: false,
            content_replacement: Some(b.into()),
        };
        let mut good = vec![slot("1", "3"), slot("2", "1"), slot("3", "2")];
        assert!(closed(&good));
        assert!(!closed(&good[..2]));
        assert!(!closed(&[slot("1", "1")]));
        assert!(!closed(&[slot("1", "3"), slot("2", "3"), slot("3", "1")]));
        good[1].snapshot = true;
        assert!(closed(&good));
        good[1].content_replacement = None;
        assert!(!closed(&good));
    }
    #[test]
    fn archive_story_cannot_lose_captions_or_forced_dialogue() {
        let tracks = |name: &str| json!({"streams":[{"codec_type":"audio"},{"codec_type":"subtitle","tags":{"language":"eng","title":name},"disposition":{"forced":0,"hearing_impaired":0}}]});
        assert!(subtitles(&tracks("SDH"), &tracks("English SDH")));
        assert!(!subtitles(&tracks("SDH"), &tracks("English")));
        assert!(!subtitles(&tracks("Forced"), &tracks("SDH")));
        assert!(!single(
            &json!({"streams":[{"codec_type":"audio"},{"codec_type":"audio"}]})
        ));
    }
}
