//! Operator-only listening review. Control files live outside media roots.
use super::*;
use std::fs;
const CONTROL: &str = "/run/monarr-speech-review";

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SpeechReview {
    item_id: String,
    node_id: String,
    upload: Value,
    retry_at: i64,
    expires_at: i64,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Decision {
    challenge_id: String,
    pcm_sha256: String,
    language: String,
    dialogue: [u32; 2],
    reviewed_conflicts: Vec<u32>,
    foreign_speech: bool,
    wordless: Option<WordlessStory>,
}

/// When there is no dialogue in the story, don't count speech in an
/// appended segment as dialogue in the story. Require a separate review
/// of the *entire* upload, the localized picture and the original track.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WordlessStory {
    title_card: String,
    russian_credits_at: u32,
    story_end: u32,
    whole_upload_heard: bool,
    no_spoken_lines_in_story: bool,
}
impl WordlessStory {
    fn verified(&self, pin: &Value, tagged: bool, dialogue: [u32; 2]) -> bool {
        let [first, second] = dialogue;
        tagged
            && self.whole_upload_heard
            && self.no_spoken_lines_in_story
            && self
                .title_card
                .chars()
                .any(|c| matches!(c, 'А'..='я' | 'Ё' | 'ё'))
            && pin["title"] == self.title_card
            && (390..=self.story_end).contains(&self.russian_credits_at)
            && self.story_end <= first
            && second.saturating_sub(first) >= 30
            && u64::from(second) + 30 <= pin["duration"].as_u64().unwrap_or_default()
    }
}
fn held() -> MonarrError {
    MonarrError::Policy(
        "Could not confirm spoken Russian in the requested listening review.".into(),
    )
}
fn private(path: &Path, directory: bool) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        fs::symlink_metadata(path).is_ok_and(|m| {
            m.uid() == 0
                && m.mode() & 0o077 == 0
                && if directory {
                    m.is_dir()
                } else {
                    m.is_file() && m.nlink() == 1 && m.len() <= 16384
                }
        })
    }
    #[cfg(not(unix))]
    {
        let _ = (path, directory);
        false
    }
}
fn read<T: serde::de::DeserializeOwned>(path: &Path) -> Option<T> {
    if !private(Path::new(CONTROL), true) || !private(path, false) {
        return None;
    }
    serde_json::from_slice(&fs::read(path).ok()?).ok()
}
impl Decision {
    fn confirms(
        &self,
        id: &str,
        digest: &str,
        conflicts: &[u32],
        pin: &Value,
        tagged: bool,
    ) -> bool {
        self.challenge_id == id
            && self.pcm_sha256 == digest
            && self.language == "ru"
            && !self.foreign_speech
            && self.reviewed_conflicts == conflicts
            && match &self.wordless {
                None => {
                    self.dialogue.iter().all(|s| (40..=360).contains(s))
                        && self.dialogue[1] >= self.dialogue[0] + 30
                }
                Some(story) => conflicts.is_empty() && story.verified(pin, tagged, self.dialogue),
            }
    }
}
struct OpenReview(PathBuf, PathBuf);
impl Drop for OpenReview {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
        let _ = fs::remove_file(&self.1);
    }
}
impl SpeechReview {
    pub fn retry_at(&self) -> i64 {
        self.retry_at
    }
    pub(super) fn duration(&self) -> u64 {
        self.upload["duration"].as_u64().unwrap_or_default()
    }
    fn valid_time(&self, retry_at: i64, now: i64) -> bool {
        self.retry_at == retry_at
            && (86401..=604800).contains(&retry_at.saturating_sub(now))
            && (1..=1800).contains(&self.expires_at.saturating_sub(now))
    }
    pub fn pending(
        item: &CatalogItem,
        node: &CatalogNode,
        channel: &str,
        retry_at: i64,
    ) -> Option<Self> {
        let req: Self = read(&Path::new(CONTROL).join("request.json"))?;
        let r = &req.upload;
        (req.valid_time(retry_at, Utc::now().timestamp())
            && item.kind == MediaKind::Tv
            && item.monitored
            && node.monitored
            && matches!(node.status, NodeStatus::Missing | NodeStatus::Wanted)
            && item.id == req.item_id
            && node.catalog_item_id == item.id
            && node.id == req.node_id
            && node.domain_meta["edition_upload"] == *r
            && r["channel_id"] == channel
            && r["title"] == node.title
            && r["episode"] == json!(node.secondary_index)
            && r["season"] == json!(node.index_number)
            && (390..=1800).contains(&req.duration()))
        .then_some(req)
    }
    pub(super) fn consume(
        &self,
        item: &CatalogItem,
        node: Option<&CatalogNode>,
        video_id: &str,
    ) -> Result<()> {
        let channel = self.upload["channel_id"].as_str().ok_or_else(held)?;
        if self.upload["video_id"] != video_id
            || Self::pending(item, node.ok_or_else(held)?, channel, self.retry_at).as_ref()
                != Some(self)
        {
            return Err(held());
        }
        fs::remove_file(Path::new(CONTROL).join("request.json")).map_err(|_| held())?;
        Ok(())
    }
    pub(super) async fn listen(
        &self,
        path: &Path,
        digest: &str,
        conflicts: &[u32],
        tagged: bool,
    ) -> Result<()> {
        use std::io::Write;
        let dir = Path::new(CONTROL);
        if !private(dir, true) || !self.valid_time(self.retry_at, Utc::now().timestamp()) {
            return Err(held());
        }
        let id = Uuid::new_v4().to_string();
        let review = OpenReview(
            dir.join(format!("listening-{id}.json")),
            dir.join(format!("answer-{id}.json")),
        );
        let payload = json!({"challenge_id":id,"request":self,"path":path,"pcm_sha256":digest,"conflicts":conflicts});
        let tmp = dir.join(format!("pending-{id}"));
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        options
            .open(&tmp)?
            .write_all(payload.to_string().as_bytes())?;
        fs::rename(tmp, &review.0)?;
        let deadline = Instant::now() + Duration::from_secs(900);
        while Instant::now() < deadline && self.valid_time(self.retry_at, Utc::now().timestamp()) {
            if review.1.try_exists()? {
                let answer: Decision = read(&review.1).ok_or_else(held)?;
                return answer
                    .confirms(&id, digest, conflicts, &self.upload, tagged)
                    .then_some(())
                    .ok_or_else(held);
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        Err(held())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn listening_cannot_replay_or_skip_disputed_audio() {
        let mut d = Decision {
            challenge_id: "once".into(),
            pcm_sha256: "digest".into(),
            language: "ru".into(),
            dialogue: [55, 151],
            reviewed_conflicts: vec![120, 293],
            foreign_speech: false,
            wordless: None,
        };
        let valid = |v: &Decision| v.confirms("once", "digest", &[120, 293], &Value::Null, false);
        assert!(valid(&d));
        assert!(!d.confirms("other", "digest", &[120, 293], &Value::Null, false));
        assert!(!d.confirms("once", "changed", &[120, 293], &Value::Null, false));
        assert!(!d.confirms("once", "digest", &[120, 293, 333], &Value::Null, false));
        d.dialogue = [150, 179];
        assert!(!valid(&d));
        d.dialogue = [150, 180];
        d.foreign_speech = true;
        assert!(!valid(&d));
        d.foreign_speech = false;
        d.language = "en".into();
        assert!(!valid(&d));
    }
    #[test]
    fn appended_dialogue_cannot_substitute_for_a_full_wordless_edition_review() {
        let mut decision = Decision {
            challenge_id: "review".into(),
            pcm_sha256: "pcm".into(),
            language: "ru".into(),
            dialogue: [430, 510],
            reviewed_conflicts: vec![],
            foreign_speech: false,
            wordless: None,
        };
        let pin = json!({"title":"Без слов","duration":620});
        let check = |d: &Decision| d.confirms("review", "pcm", &[], &pin, true);
        assert!(!check(&decision));
        decision.wordless = Some(WordlessStory {
            title_card: "Без слов".into(),
            russian_credits_at: 400,
            story_end: 415,
            whole_upload_heard: true,
            no_spoken_lines_in_story: true,
        });
        assert!(check(&decision));
        assert!(!decision.confirms("review", "pcm", &[], &pin, false));
        assert!(!decision.confirms(
            "review",
            "pcm",
            &[],
            &json!({"title":"Другая","duration":620}),
            true
        ));
        decision.reviewed_conflicts = vec![100];
        assert!(!decision.confirms("review", "pcm", &[100], &pin, true));
        decision.reviewed_conflicts.clear();
        decision.dialogue = [390, 470];
        assert!(!check(&decision));
        decision.dialogue = [440, 600];
        assert!(!check(&decision));
        decision.dialogue = [430, 510];
        decision.wordless.as_mut().unwrap().whole_upload_heard = false;
        assert!(!check(&decision));
    }
    #[test]
    fn only_a_fresh_request_for_the_exact_long_hold_is_valid() {
        let mut r = SpeechReview {
            item_id: "series".into(),
            node_id: "slot".into(),
            upload: Value::Null,
            retry_at: 500000,
            expires_at: 1800,
        };
        assert!(r.valid_time(500000, 1));
        assert!(!r.valid_time(500001, 1));
        assert!(!r.valid_time(500000, 1800));
        r.retry_at = 86401;
        assert!(!r.valid_time(86401, 1));
    }
}
