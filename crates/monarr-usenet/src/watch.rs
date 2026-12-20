//! Read-only native inbox. The producer publishes a closed file with atomic
//! rename. No permission to write, rename or delete the original is needed.
use super::*;

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatchStatus {
    pub scanned: bool,
    pub blocked: bool,
    pub pending: usize,
    pub receipted: usize,
    pub refused: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

pub(super) async fn run(engine: UsenetEngine, cancel: CancellationToken) {
    #[cfg(unix)]
    let mut inbox = unix::Inbox::default();
    while !cancel.is_cancelled() {
        #[cfg(unix)]
        let scan = inbox.scan(&engine, &cancel).await;
        #[cfg(not(unix))]
        let scan: Result<WatchStatus> = Err(MonarrError::Policy(
            "native NZB inbox unsupported on this platform".into(),
        ));
        let mut result = scan.unwrap_or_else(|err| WatchStatus {
            blocked: true,
            last_error: Some(err.to_string().chars().take(240).collect()),
            ..Default::default()
        });
        result.scanned = true;
        *engine.inner.watch.write().await = result;
        tokio::select! {
            _ = cancel.cancelled() => break,
            _ = tokio::time::sleep(std::time::Duration::from_secs(5)) => {}
        }
    }
}

#[cfg(unix)]
mod unix {
    use super::*;
    use rustix::fs::{flock, open, openat, Dir, FlockOperation, Mode, OFlags};
    use sha2::{Digest, Sha256};
    use std::fs::File;
    use std::io::Read;
    use std::os::unix::fs::MetadataExt;
    use std::path::Component;

    const MAX_ENTRIES: usize = 1024;
    const BATCH: usize = 8;

    fn invalid() -> MonarrError {
        MonarrError::Policy("native NZB inbox unavailable".into())
    }

    fn flags() -> OFlags {
        OFlags::CLOEXEC | OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK
    }

    fn directory(path: &Path) -> Result<File> {
        if !path.is_absolute() || path.parent().is_none() {
            return Err(invalid());
        }
        let flags = flags() | OFlags::DIRECTORY;
        let mut root = open("/", flags, Mode::empty()).map_err(|_| invalid())?;
        for component in path.components().skip(1) {
            let Component::Normal(name) = component else {
                return Err(invalid());
            };
            root = openat(&root, name, flags, Mode::empty()).map_err(|_| invalid())?;
        }
        let root = File::from(root);
        if root.metadata()?.mode() & 0o022 != 0 {
            return Err(invalid());
        }
        Ok(root)
    }

    fn identity(dir: &File) -> Result<(u64, u64)> {
        let m = dir.metadata()?;
        Ok((m.dev(), m.ino()))
    }

    #[derive(PartialEq, Eq, Clone, Copy)]
    struct Stamp {
        dev: u64,
        ino: u64,
        len: u64,
        modified: (i64, i64),
        changed: (i64, i64),
    }

    fn stamp(file: &File, limit: usize) -> Result<Stamp> {
        let m = file.metadata()?;
        if !m.is_file() || m.nlink() != 1 || m.len() == 0 || m.len() > limit as u64 {
            return Err(invalid());
        }
        Ok(Stamp {
            dev: m.dev(),
            ino: m.ino(),
            len: m.len(),
            modified: (m.mtime(), m.mtime_nsec()),
            changed: (m.ctime(), m.ctime_nsec()),
        })
    }

    fn source(dir: &File, name: &str) -> Result<File> {
        let fd = openat(dir, name, flags(), Mode::empty()).map_err(|_| invalid())?;
        Ok(File::from(fd))
    }

    fn read(dir: &File, name: &str, limit: usize) -> Result<(Stamp, Vec<u8>)> {
        let file = source(dir, name)?;
        let before = stamp(&file, limit)?;
        flock(&file, FlockOperation::NonBlockingLockShared).map_err(|_| invalid())?;
        let mut data = Vec::with_capacity(before.len as usize);
        (&file).take(before.len + 1).read_to_end(&mut data)?;
        if data.len() as u64 != before.len
            || before != stamp(&file, limit)?
            || before != stamp(&source(dir, name)?, limit)?
        {
            return Err(invalid());
        }
        Ok((before, data))
    }

    #[derive(Default)]
    pub(super) struct Inbox {
        seen: BTreeMap<String, (Stamp, String)>,
        cursor: usize,
    }

    struct Sample {
        name: String,
        stamp: Stamp,
        digest: String,
        data: Vec<u8>,
    }

    fn observe(root: &File, name: String, strict: bool, limit: usize) -> Result<Sample> {
        let (stamp, data) = read(root, &name, limit)?;
        let digest = hex::encode(Sha256::digest(&data));
        if strict {
            let (_, proof) = read(root, &format!("{name}.sha256"), 66)?;
            let proof = std::str::from_utf8(&proof).map_err(|_| invalid())?.trim();
            if !digest.eq_ignore_ascii_case(proof) {
                return Err(invalid());
            }
        }
        Ok(Sample {
            name,
            stamp,
            digest,
            data,
        })
    }

    struct Scan {
        root: (u64, u64),
        names: BTreeSet<String>,
        batch: Vec<Sample>,
        refused: Vec<String>,
        cursor: usize,
    }

    fn inspect(
        path: &Path,
        excluded: Vec<PathBuf>,
        cursor: usize,
        strict: bool,
        expected: Option<(u64, u64)>,
    ) -> Result<Scan> {
        let dir = directory(path)?;
        let root = identity(&dir)?;
        if expected.is_some_and(|pinned| root != pinned) {
            return Err(invalid());
        }
        for other in excluded {
            let other = normalize_with_existing_prefix(&std::env::current_dir()?.join(other));
            if other.components().any(|c| c == Component::ParentDir)
                || other.starts_with(path)
                || path.starts_with(&other)
            {
                return Err(invalid());
            }
        }
        let mut names = BTreeSet::new();
        let entries = Dir::read_from(&dir).map_err(|_| invalid())?;
        for (i, entry) in entries.enumerate() {
            if i >= MAX_ENTRIES + 2 {
                return Err(MonarrError::Policy(format!(
                    "native NZB inbox exceeded {MAX_ENTRIES} entry threshold"
                )));
            }
            let entry = entry.map_err(|_| invalid())?;
            let Ok(name) = entry.file_name().to_str() else {
                continue;
            };
            if !name.starts_with('.')
                && !name.chars().any(char::is_control)
                && name
                    .rsplit_once('.')
                    .is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("nzb"))
            {
                names.insert(name.to_owned());
            }
        }
        let mut batch = Vec::new();
        let mut refused = Vec::new();
        let mut budget = MAX_NZB_BYTES;
        let mut next = cursor % names.len().max(1);
        for name in names.iter().cycle().skip(next).take(BATCH.min(names.len())) {
            if budget == 0 {
                break;
            }
            match observe(&dir, name.clone(), strict, budget) {
                Ok(sample) => {
                    budget -= sample.data.len();
                    batch.push(sample);
                }
                Err(_) if budget != MAX_NZB_BYTES => break,
                Err(_) => refused.push(name.clone()),
            }
            next += 1;
        }
        if identity(&directory(path)?)? != root {
            return Err(invalid());
        }
        Ok(Scan {
            root,
            names,
            batch,
            refused,
            cursor: next,
        })
    }

    async fn accept(engine: &UsenetEngine, db: &Database, sample: Sample) -> Result<()> {
        let key = format!("usenet.watch.receipt.v1.{}", sample.digest);
        let hash = monarr_core::usenet_job_id("usenet", &sample.data);
        if let Some(saved) = db.get_kv(&key).await? {
            return if saved.as_str() == Some(hash.as_str()) {
                Ok(())
            } else {
                Err(invalid())
            };
        }
        let mut req = AddTransferRequest::from_source(TransferSource::NzbBytes(sample.data));
        req.category = engine.cfg.watch_category.clone();
        let job = engine.add_transfer(req).await?;
        if job.info_hash != hash || job.instance_id != "usenet" {
            return Err(invalid());
        }
        // A crash between these writes re-enters the idempotent reservation.
        // A receipt outlives manual removal and never causes reacquisition.
        db.set_kv(&key, &serde_json::Value::String(hash)).await
    }

    impl Inbox {
        pub(super) async fn scan(
            &mut self,
            engine: &UsenetEngine,
            cancel: &CancellationToken,
        ) -> Result<WatchStatus> {
            let cfg = &engine.cfg;
            let path = cfg.watch_dir.clone().ok_or_else(invalid)?;
            if cfg.servers.is_empty()
                || cfg.validate_native_only().is_err()
                || cfg.watch_category.as_deref().is_some_and(|category| {
                    category.is_empty()
                        || category.len() > 128
                        || category.trim() != category
                        || category.contains(['/', '\\'])
                        || category.chars().any(char::is_control)
                })
            {
                return Err(invalid());
            }
            let db = engine.inner.db.read().await.clone().ok_or_else(invalid)?;
            let mut excluded = vec![cfg.download_dir.clone()];
            excluded.extend(cfg.processing.worker_dir.clone());
            excluded.extend(
                cfg.queues
                    .iter()
                    .filter(|q| !q.local_root.as_os_str().is_empty())
                    .map(|q| q.local_root.clone()),
            );
            if let Some(scope) = engine.inner.consumer_scope.get() {
                let scope = scope.upgrade().ok_or_else(invalid)?;
                let compat = &scope.read().await.usenet_compat;
                for export in [&compat.nzbget_export, &compat.sabnzbd_export]
                    .into_iter()
                    .flatten()
                {
                    excluded.push(export.directory.clone());
                }
            }
            let strict = cfg.watch_require_sha256;
            let cursor = self.cursor;
            let key = format!(
                "usenet.watch.root.v1.{}",
                hex::encode(Sha256::digest(path.as_os_str().as_encoded_bytes()))
            );
            let expected = db
                .get_kv(&key)
                .await?
                .map(serde_json::from_value::<(u64, u64)>)
                .transpose()
                .map_err(|_| invalid())?;
            let scan = tokio::task::spawn_blocking(move || {
                inspect(&path, excluded, cursor, strict, expected)
            })
            .await
            .map_err(|_| invalid())??;
            if expected.is_none() {
                db.set_kv(&key, &serde_json::json!(scan.root)).await?;
            }
            self.cursor = scan.cursor;
            self.seen.retain(|name, _| scan.names.contains(name));
            let mut status = WatchStatus {
                refused: scan.refused.len(),
                ..Default::default()
            };
            for name in scan.refused {
                self.seen.remove(&name);
            }
            for sample in scan.batch {
                if cancel.is_cancelled() {
                    break;
                }
                let observation = (sample.stamp, sample.digest.clone());
                if self.seen.get(&sample.name) != Some(&observation) {
                    self.seen.insert(sample.name, observation);
                    status.pending += 1;
                    continue;
                }
                match accept(engine, &db, sample).await {
                    Ok(()) => status.receipted += 1,
                    Err(_) => status.refused += 1,
                }
            }
            Ok(status)
        }
    }
}

// ---------------------------------------------------------------------------
// P05-A RSS Feed Filters (Bounded Thompson NFA) & Sorting Rule Path Preview
// ---------------------------------------------------------------------------

const MAX_RSS_RULES: usize = 256;
const MAX_RSS_ITEMS: usize = 1024;
const MAX_PATTERN_BYTES: usize = 256;
const MAX_NFA_STATES: usize = 512;
const MAX_QUANTIFIER_REPEAT: usize = 32;
const UNPATCHED: usize = usize::MAX;

/// Action for an RSS feed filter rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RssFilterAction {
    Accept,
    Reject,
    Require,
}

/// Pattern matching mode for an RSS feed filter rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RssMatchKind {
    Substring,
    Regex,
}

/// Single RSS feed filter rule.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RssFilterRule {
    pub name: String,
    pub action: RssFilterAction,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pattern: Option<String>,
    pub match_kind: RssMatchKind,
    #[serde(default)]
    pub case_sensitive: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_size_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_size_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_age_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub categories: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duplicate_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duplicate_score: Option<i32>,
    #[serde(default = "rss_default_true")]
    pub enabled: bool,
}

fn rss_default_true() -> bool {
    true
}

/// Candidate item fetched from an RSS feed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RssFeedItem {
    pub id: String,
    pub title: String,
    pub category: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub published_at_utc: Option<chrono::DateTime<Utc>>,
    pub link: String,
}

/// Decision produced for a single RSS item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RssDecisionKind {
    Accept,
    Reject,
    Hold,
}

/// Deterministic per-item evaluation outcome for RSS filter dry-run or live intake.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RssItemPreview {
    pub item_id: String,
    pub title: String,
    pub decision: RssDecisionKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matched_rule_index: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matched_rule_name: Option<String>,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duplicate_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duplicate_score: Option<i32>,
}

/// Summary report returned by [`preview_rss_feed`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RssPreviewReport {
    pub dry_run: bool,
    pub evaluated_at_utc: chrono::DateTime<Utc>,
    pub total: usize,
    pub accepted: usize,
    pub rejected: usize,
    pub held: usize,
    pub items: Vec<RssItemPreview>,
}

#[derive(Debug, Clone)]
enum CharMatcher {
    Any,
    Literal(char),
    Class {
        negated: bool,
        chars: Vec<char>,
        ranges: Vec<(char, char)>,
        digit: bool,
        word: bool,
        space: bool,
        not_digit: bool,
        not_word: bool,
        not_space: bool,
    },
}

impl CharMatcher {
    fn fold(ch: char, case_sensitive: bool) -> char {
        if case_sensitive {
            ch
        } else {
            ch.to_ascii_lowercase()
        }
    }

    fn matches(&self, raw: char, case_sensitive: bool) -> bool {
        let ch = Self::fold(raw, case_sensitive);
        match self {
            Self::Any => ch != '\n',
            Self::Literal(target) => ch == Self::fold(*target, case_sensitive),
            Self::Class {
                negated,
                chars,
                ranges,
                digit,
                word,
                space,
                not_digit,
                not_word,
                not_space,
            } => {
                let is_word = raw.is_ascii_alphanumeric() || raw == '_';
                let hit = chars.iter().any(|&c| ch == Self::fold(c, case_sensitive))
                    || ranges.iter().any(|&(lo, hi)| {
                        // Compare folded char against folded raw range endpoints while also
                        // handling ASCII ranges spanning case boundaries (e.g. [Z-a]).
                        if lo.is_ascii() && hi.is_ascii() && !case_sensitive && lo <= hi {
                            (lo..=hi).any(|c| Self::fold(c, false) == ch)
                        } else {
                            let a = Self::fold(lo, case_sensitive);
                            let b = Self::fold(hi, case_sensitive);
                            ch >= a && ch <= b
                        }
                    })
                    || (*digit && raw.is_ascii_digit())
                    || (*word && is_word)
                    || (*space && raw.is_ascii_whitespace())
                    || (*not_digit && !raw.is_ascii_digit())
                    || (*not_word && !is_word)
                    || (*not_space && !raw.is_ascii_whitespace());
                if *negated {
                    !hit
                } else {
                    hit
                }
            }
        }
    }
}

#[derive(Debug, Clone)]
enum NfaState {
    Match(CharMatcher, usize),
    Split(usize, usize),
    Jump(usize),
    StartAnchor(usize),
    EndAnchor(usize),
    Accept,
}

#[derive(Debug, Clone, Copy)]
struct Fragment {
    start: usize,
    end: usize,
}

struct BoundedRegex {
    states: Vec<NfaState>,
    start: usize,
    accept: usize,
    case_sensitive: bool,
}

struct NfaCompiler {
    chars: Vec<char>,
    pos: usize,
    states: Vec<NfaState>,
}

impl NfaCompiler {
    fn new(pattern: &str) -> Result<Self> {
        if pattern.len() > MAX_PATTERN_BYTES {
            return Err(MonarrError::Parse(format!(
                "RSS regex exceeds {MAX_PATTERN_BYTES}-byte limit"
            )));
        }
        Ok(Self {
            chars: pattern.chars().collect(),
            pos: 0,
            states: Vec::new(),
        })
    }

    fn push(&mut self, state: NfaState) -> Result<usize> {
        if self.states.len() >= MAX_NFA_STATES {
            return Err(MonarrError::Parse(format!(
                "RSS regex exceeds {MAX_NFA_STATES}-state limit"
            )));
        }
        let idx = self.states.len();
        self.states.push(state);
        Ok(idx)
    }

    fn patch(&mut self, state_idx: usize, target: usize) {
        if let Some(NfaState::Jump(dest)) = self.states.get_mut(state_idx) {
            *dest = target;
        }
    }

    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn next(&mut self) -> Option<char> {
        let ch = self.peek()?;
        self.pos += 1;
        Some(ch)
    }

    fn empty_frag(&mut self) -> Result<Fragment> {
        let s = self.push(NfaState::Jump(UNPATCHED))?;
        Ok(Fragment { start: s, end: s })
    }

    fn single_frag(&mut self, make: impl FnOnce(usize) -> NfaState) -> Result<Fragment> {
        let end = self.push(NfaState::Jump(UNPATCHED))?;
        let start = self.push(make(end))?;
        Ok(Fragment { start, end })
    }

    fn concat(&mut self, a: Fragment, b: Fragment) -> Fragment {
        self.patch(a.end, b.start);
        Fragment {
            start: a.start,
            end: b.end,
        }
    }

    fn alternate(&mut self, a: Fragment, b: Fragment) -> Result<Fragment> {
        let start = self.push(NfaState::Split(a.start, b.start))?;
        let end = self.push(NfaState::Jump(UNPATCHED))?;
        self.patch(a.end, end);
        self.patch(b.end, end);
        Ok(Fragment { start, end })
    }

    fn zero_or_one(&mut self, a: Fragment) -> Result<Fragment> {
        let end = self.push(NfaState::Jump(UNPATCHED))?;
        let start = self.push(NfaState::Split(a.start, end))?;
        self.patch(a.end, end);
        Ok(Fragment { start, end })
    }

    fn zero_or_more(&mut self, a: Fragment) -> Result<Fragment> {
        let end = self.push(NfaState::Jump(UNPATCHED))?;
        let start = self.push(NfaState::Split(a.start, end))?;
        self.patch(a.end, start);
        Ok(Fragment { start, end })
    }

    fn one_or_more(&mut self, a: Fragment) -> Result<Fragment> {
        let end = self.push(NfaState::Jump(UNPATCHED))?;
        let split = self.push(NfaState::Split(a.start, end))?;
        self.patch(a.end, split);
        Ok(Fragment {
            start: a.start,
            end,
        })
    }

    fn parse_alt(&mut self) -> Result<Fragment> {
        let mut lhs = self.parse_concat()?;
        while self.peek() == Some('|') {
            self.next();
            let rhs = self.parse_concat()?;
            lhs = self.alternate(lhs, rhs)?;
        }
        Ok(lhs)
    }

    fn parse_concat(&mut self) -> Result<Fragment> {
        let mut acc: Option<Fragment> = None;
        while let Some(ch) = self.peek() {
            if matches!(ch, '|' | ')') {
                break;
            }
            let part = self.parse_quantified()?;
            acc = Some(match acc {
                Some(prev) => self.concat(prev, part),
                None => part,
            });
        }
        match acc {
            Some(frag) => Ok(frag),
            None => self.empty_frag(),
        }
    }

    fn parse_quantified(&mut self) -> Result<Fragment> {
        let atom_start = self.pos;
        let frag = self.parse_atom()?;
        let atom_end = self.pos;
        match self.peek() {
            Some('*') => {
                self.next();
                self.zero_or_more(frag)
            }
            Some('+') => {
                self.next();
                self.one_or_more(frag)
            }
            Some('?') => {
                self.next();
                self.zero_or_one(frag)
            }
            Some('{') => {
                let (min, max) = self.parse_brace_quantifier()?;
                if min > MAX_QUANTIFIER_REPEAT || max.is_some_and(|m| m > MAX_QUANTIFIER_REPEAT) {
                    return Err(MonarrError::Parse(
                        "RSS regex quantifier repetition exceeds safe bound".into(),
                    ));
                }
                let reparse = |compiler: &mut Self| -> Result<Fragment> {
                    let saved = compiler.pos;
                    compiler.pos = atom_start;
                    let f = compiler.parse_atom()?;
                    if compiler.pos != atom_end {
                        return Err(MonarrError::Parse("malformed RSS regex quantifier".into()));
                    }
                    compiler.pos = saved;
                    Ok(f)
                };
                let mut acc = if min == 0 {
                    self.empty_frag()?
                } else {
                    let mut out = frag;
                    for _ in 1..min {
                        let next_copy = reparse(self)?;
                        out = self.concat(out, next_copy);
                    }
                    out
                };
                match max {
                    Some(hi) => {
                        for _ in min..hi {
                            let copy = reparse(self)?;
                            let opt = self.zero_or_one(copy)?;
                            acc = self.concat(acc, opt);
                        }
                    }
                    None => {
                        let copy = reparse(self)?;
                        let tail = self.zero_or_more(copy)?;
                        acc = self.concat(acc, tail);
                    }
                }
                Ok(acc)
            }
            _ => Ok(frag),
        }
    }

    fn parse_brace_quantifier(&mut self) -> Result<(usize, Option<usize>)> {
        self.next(); // consume '{'
        let mut min_s = String::new();
        while let Some(c) = self.peek().filter(char::is_ascii_digit) {
            min_s.push(c);
            self.next();
        }
        if min_s.is_empty() {
            return Err(MonarrError::Parse("invalid RSS regex '{...}' count".into()));
        }
        let min: usize = min_s
            .parse()
            .map_err(|_| MonarrError::Parse("invalid RSS regex '{...}' min".into()))?;
        match self.next() {
            Some('}') => Ok((min, Some(min))),
            Some(',') => {
                if self.peek() == Some('}') {
                    self.next();
                    return Ok((min, None));
                }
                let mut max_s = String::new();
                while let Some(c) = self.peek().filter(char::is_ascii_digit) {
                    max_s.push(c);
                    self.next();
                }
                if max_s.is_empty() || self.next() != Some('}') {
                    return Err(MonarrError::Parse("invalid RSS regex '{m,n}' range".into()));
                }
                let max: usize = max_s
                    .parse()
                    .map_err(|_| MonarrError::Parse("invalid RSS regex '{m,n}' max".into()))?;
                if max < min {
                    return Err(MonarrError::Parse("RSS regex '{m,n}' has n < m".into()));
                }
                Ok((min, Some(max)))
            }
            _ => Err(MonarrError::Parse(
                "unclosed RSS regex '{' quantifier".into(),
            )),
        }
    }

    fn parse_atom(&mut self) -> Result<Fragment> {
        let Some(ch) = self.next() else {
            return Err(MonarrError::Parse("unexpected end of RSS regex".into()));
        };
        match ch {
            '*' | '+' | '?' | '}' | ')' => Err(MonarrError::Parse(format!(
                "unexpected RSS regex metacharacter '{ch}'"
            ))),
            '^' => self.single_frag(NfaState::StartAnchor),
            '$' => self.single_frag(NfaState::EndAnchor),
            '.' => self.single_frag(|end| NfaState::Match(CharMatcher::Any, end)),
            '(' => {
                if self.peek() == Some('?') {
                    self.next();
                    if self.next() != Some(':') {
                        return Err(MonarrError::Parse(
                            "unsupported RSS regex group modifier (only '(?:' is supported)".into(),
                        ));
                    }
                }
                let inner = self.parse_alt()?;
                if self.next() != Some(')') {
                    return Err(MonarrError::Parse("unclosed '(' in RSS regex".into()));
                }
                Ok(inner)
            }
            '[' => {
                let matcher = self.parse_char_class()?;
                self.single_frag(|end| NfaState::Match(matcher, end))
            }
            '\\' => {
                let matcher = self.parse_escape()?;
                self.single_frag(|end| NfaState::Match(matcher, end))
            }
            lit => self.single_frag(|end| NfaState::Match(CharMatcher::Literal(lit), end)),
        }
    }

    fn parse_escape(&mut self) -> Result<CharMatcher> {
        let Some(esc) = self.next() else {
            return Err(MonarrError::Parse("dangling '\\' in RSS regex".into()));
        };
        let empty = || CharMatcher::Class {
            negated: false,
            chars: Vec::new(),
            ranges: Vec::new(),
            digit: false,
            word: false,
            space: false,
            not_digit: false,
            not_word: false,
            not_space: false,
        };
        let mut cls = empty();
        match esc {
            'd' => {
                if let CharMatcher::Class { digit, .. } = &mut cls {
                    *digit = true;
                }
                Ok(cls)
            }
            'D' => {
                if let CharMatcher::Class { not_digit, .. } = &mut cls {
                    *not_digit = true;
                }
                Ok(cls)
            }
            'w' => {
                if let CharMatcher::Class { word, .. } = &mut cls {
                    *word = true;
                }
                Ok(cls)
            }
            'W' => {
                if let CharMatcher::Class { not_word, .. } = &mut cls {
                    *not_word = true;
                }
                Ok(cls)
            }
            's' => {
                if let CharMatcher::Class { space, .. } = &mut cls {
                    *space = true;
                }
                Ok(cls)
            }
            'S' => {
                if let CharMatcher::Class { not_space, .. } = &mut cls {
                    *not_space = true;
                }
                Ok(cls)
            }
            other => Ok(CharMatcher::Literal(other)),
        }
    }

    fn parse_char_class(&mut self) -> Result<CharMatcher> {
        let negated = if self.peek() == Some('^') {
            self.next();
            true
        } else {
            false
        };
        let mut chars = Vec::new();
        let mut ranges = Vec::new();
        let (mut digit, mut word, mut space) = (false, false, false);
        let (mut not_digit, mut not_word, mut not_space) = (false, false, false);
        let mut any_entry = false;

        while let Some(ch) = self.next() {
            if ch == ']' && any_entry {
                return Ok(CharMatcher::Class {
                    negated,
                    chars,
                    ranges,
                    digit,
                    word,
                    space,
                    not_digit,
                    not_word,
                    not_space,
                });
            }
            any_entry = true;
            if ch == '\\' {
                let Some(esc) = self.next() else {
                    return Err(MonarrError::Parse(
                        "dangling '\\' in character class".into(),
                    ));
                };
                match esc {
                    'd' => digit = true,
                    'D' => not_digit = true,
                    'w' => word = true,
                    'W' => not_word = true,
                    's' => space = true,
                    'S' => not_space = true,
                    other => chars.push(other),
                }
                continue;
            }
            if self.peek() == Some('-') && self.chars.get(self.pos + 1).is_some_and(|&n| n != ']') {
                self.next(); // consume '-'
                let end_ch = match self.next() {
                    Some('\\') => self
                        .next()
                        .ok_or_else(|| MonarrError::Parse("dangling '\\' in class range".into()))?,
                    Some(c) => c,
                    None => {
                        return Err(MonarrError::Parse(
                            "unclosed '[' character class in RSS regex".into(),
                        ))
                    }
                };
                if ch > end_ch {
                    return Err(MonarrError::Parse(format!(
                        "invalid RSS regex character range '{ch}-{end_ch}'"
                    )));
                }
                ranges.push((ch, end_ch));
            } else {
                chars.push(ch);
            }
        }
        Err(MonarrError::Parse(
            "unclosed '[' character class in RSS regex".into(),
        ))
    }

    fn compile(pattern: &str, case_sensitive: bool) -> Result<BoundedRegex> {
        let mut compiler = Self::new(pattern)?;
        let root = compiler.parse_alt()?;
        if compiler.pos != compiler.chars.len() {
            return Err(MonarrError::Parse(
                "unexpected trailing token in RSS regex".into(),
            ));
        }
        let accept = compiler.push(NfaState::Accept)?;
        compiler.patch(root.end, accept);
        Ok(BoundedRegex {
            states: compiler.states,
            start: root.start,
            accept,
            case_sensitive,
        })
    }
}

impl BoundedRegex {
    fn add_epsilon(&self, active: &mut [bool], seed: usize, pos: usize, total_len: usize) {
        let mut stack = vec![seed];
        while let Some(idx) = stack.pop() {
            if idx >= self.states.len() || active[idx] {
                continue;
            }
            active[idx] = true;
            match &self.states[idx] {
                NfaState::Jump(next) if *next != UNPATCHED => stack.push(*next),
                NfaState::Split(a, b) => {
                    stack.push(*a);
                    stack.push(*b);
                }
                NfaState::StartAnchor(next) if pos == 0 && *next != UNPATCHED => stack.push(*next),
                NfaState::EndAnchor(next) if pos == total_len && *next != UNPATCHED => {
                    stack.push(*next)
                }
                _ => {}
            }
        }
    }

    fn is_match(&self, text: &str) -> bool {
        let chars: Vec<char> = text.chars().collect();
        let n = chars.len();
        let mut current = vec![false; self.states.len()];
        let mut next = vec![false; self.states.len()];
        for (pos, &ch) in chars.iter().enumerate() {
            self.add_epsilon(&mut current, self.start, pos, n);
            if current[self.accept] {
                return true;
            }
            next.fill(false);
            for (idx, is_active) in current.iter().enumerate() {
                if !*is_active {
                    continue;
                }
                if let NfaState::Match(ref matcher, target) = self.states[idx] {
                    if target != UNPATCHED && matcher.matches(ch, self.case_sensitive) {
                        self.add_epsilon(&mut next, target, pos + 1, n);
                    }
                }
            }
            std::mem::swap(&mut current, &mut next);
        }
        self.add_epsilon(&mut current, self.start, n, n);
        current[self.accept]
    }
}

enum CompiledPattern {
    Any,
    Substring {
        needle: String,
        case_sensitive: bool,
    },
    Regex(BoundedRegex),
}

impl CompiledPattern {
    fn matches(&self, text: &str) -> bool {
        match self {
            Self::Any => true,
            Self::Substring {
                needle,
                case_sensitive: true,
            } => text.contains(needle.as_str()),
            Self::Substring {
                needle,
                case_sensitive: false,
            } => text
                .to_ascii_lowercase()
                .contains(&needle.to_ascii_lowercase()),
            Self::Regex(re) => re.is_match(text),
        }
    }
}

struct CompiledRssRule<'a> {
    index: usize,
    rule: &'a RssFilterRule,
    pattern: CompiledPattern,
}

impl<'a> CompiledRssRule<'a> {
    fn compile(index: usize, rule: &'a RssFilterRule) -> Result<Self> {
        if rule.name.trim().is_empty() {
            return Err(MonarrError::Config(
                "RSS filter rule requires a name".into(),
            ));
        }
        if let (Some(min), Some(max)) = (rule.min_size_bytes, rule.max_size_bytes) {
            if min > max {
                return Err(MonarrError::Config(format!(
                    "RSS filter '{}' has min_size_bytes > max_size_bytes",
                    rule.name
                )));
            }
        }
        let pattern = match rule.pattern.as_deref() {
            None | Some("") => CompiledPattern::Any,
            Some(pat) => match rule.match_kind {
                RssMatchKind::Substring => {
                    if pat.len() > MAX_PATTERN_BYTES {
                        return Err(MonarrError::Parse(format!(
                            "RSS substring pattern exceeds {MAX_PATTERN_BYTES}-byte limit"
                        )));
                    }
                    CompiledPattern::Substring {
                        needle: pat.to_owned(),
                        case_sensitive: rule.case_sensitive,
                    }
                }
                RssMatchKind::Regex => {
                    CompiledPattern::Regex(NfaCompiler::compile(pat, rule.case_sensitive)?)
                }
            },
        };
        Ok(Self {
            index,
            rule,
            pattern,
        })
    }

    fn matches(&self, item: &RssFeedItem, now: chrono::DateTime<Utc>) -> bool {
        if !self.rule.categories.is_empty()
            && !self
                .rule
                .categories
                .iter()
                .any(|c| c.eq_ignore_ascii_case(item.category.trim()))
        {
            return false;
        }
        if let Some(min) = self.rule.min_size_bytes {
            if item.size_bytes.is_none_or(|sz| sz < min) {
                return false;
            }
        }
        if let Some(max) = self.rule.max_size_bytes {
            if item.size_bytes.is_none_or(|sz| sz > max) {
                return false;
            }
        }
        if let Some(max_age) = self.rule.max_age_secs {
            let Some(published) = item.published_at_utc else {
                return false;
            };
            let age_secs = (now - published).num_seconds();
            if age_secs < 0 || (age_secs as u64) > max_age {
                return false;
            }
        }
        self.pattern.matches(&item.title)
    }
}

/// Evaluate RSS feed filter rules (`Require` -> `Accept` / `Reject` -> default `Hold`)
/// deterministically in dry-run preview or live intake mode.
/// Preview RSS filter decisions without mutating the queue.
///
/// Standalone preview API kept public for upcoming control-plane and UI wiring.
pub fn preview_rss_feed(
    rules: &[RssFilterRule],
    items: &[RssFeedItem],
    now: chrono::DateTime<Utc>,
    dry_run: bool,
) -> Result<RssPreviewReport> {
    if rules.len() > MAX_RSS_RULES {
        return Err(MonarrError::Policy(format!(
            "RSS filter count exceeds {MAX_RSS_RULES} limit"
        )));
    }
    if items.len() > MAX_RSS_ITEMS {
        return Err(MonarrError::Policy(format!(
            "RSS item batch exceeds {MAX_RSS_ITEMS} limit"
        )));
    }
    let mut compiled = Vec::with_capacity(rules.len());
    for (idx, rule) in rules.iter().enumerate() {
        if rule.enabled {
            compiled.push(CompiledRssRule::compile(idx, rule)?);
        }
    }

    let mut previews = Vec::with_capacity(items.len());
    let (mut accepted, mut rejected, mut held) = (0usize, 0usize, 0usize);

    for item in items {
        // 1. All enabled `Require` rules must match first (fail-closed gate).
        let failed_require = compiled
            .iter()
            .find(|c| c.rule.action == RssFilterAction::Require && !c.matches(item, now));
        if let Some(req) = failed_require {
            rejected += 1;
            previews.push(RssItemPreview {
                item_id: item.id.clone(),
                title: item.title.clone(),
                decision: RssDecisionKind::Reject,
                matched_rule_index: Some(req.index),
                matched_rule_name: Some(req.rule.name.clone()),
                reason: format!("failed require rule '{}'", req.rule.name),
                duplicate_key: None,
                duplicate_score: None,
            });
            continue;
        }

        // 2. First matching `Accept` or `Reject` rule determines outcome.
        let decision_rule = compiled.iter().find(|c| {
            matches!(
                c.rule.action,
                RssFilterAction::Accept | RssFilterAction::Reject
            ) && c.matches(item, now)
        });
        match decision_rule {
            Some(matched) if matched.rule.action == RssFilterAction::Accept => {
                accepted += 1;
                previews.push(RssItemPreview {
                    item_id: item.id.clone(),
                    title: item.title.clone(),
                    decision: RssDecisionKind::Accept,
                    matched_rule_index: Some(matched.index),
                    matched_rule_name: Some(matched.rule.name.clone()),
                    reason: format!("accepted by rule '{}'", matched.rule.name),
                    duplicate_key: matched.rule.duplicate_key.clone(),
                    duplicate_score: matched.rule.duplicate_score,
                });
            }
            Some(matched) => {
                rejected += 1;
                previews.push(RssItemPreview {
                    item_id: item.id.clone(),
                    title: item.title.clone(),
                    decision: RssDecisionKind::Reject,
                    matched_rule_index: Some(matched.index),
                    matched_rule_name: Some(matched.rule.name.clone()),
                    reason: format!("rejected by rule '{}'", matched.rule.name),
                    duplicate_key: None,
                    duplicate_score: None,
                });
            }
            None => {
                held += 1;
                previews.push(RssItemPreview {
                    item_id: item.id.clone(),
                    title: item.title.clone(),
                    decision: RssDecisionKind::Hold,
                    matched_rule_index: None,
                    matched_rule_name: None,
                    reason: "no accept or reject rule matched".into(),
                    duplicate_key: None,
                    duplicate_score: None,
                });
            }
        }
    }

    Ok(RssPreviewReport {
        dry_run,
        evaluated_at_utc: now,
        total: items.len(),
        accepted,
        rejected,
        held,
        items: previews,
    })
}

/// Supported sorting rule category kinds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SortingCategoryKind {
    Series,
    Movie,
    DailyDated,
}

/// Metadata supplied to render a sorting rule path preview.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SortingMetadata {
    pub kind: SortingCategoryKind,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub year: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub season: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub episode: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub episode_title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub air_date: Option<chrono::NaiveDate>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quality: Option<String>,
    pub extension: String,
}

/// Sorting rule definition anchored to an approved absolute library root.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SortingRule {
    pub name: String,
    pub kind: SortingCategoryKind,
    pub template: String,
    pub approved_root: PathBuf,
}

/// Previewed destination path after strict root confinement and traversal checks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SortingPreviewResult {
    pub rule_name: String,
    pub relative_path: String,
    pub resolved_path: PathBuf,
    pub approved_root: PathBuf,
    pub safe: bool,
}

fn validate_sorting_token_value(field: &str, raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > 200
        || trimmed == "."
        || trimmed == ".."
        || trimmed.starts_with('.')
        || trimmed
            .split(['/', '\\'])
            .any(|seg| seg == ".." || seg == ".")
        || trimmed.contains(['/', '\\', ':', '*', '?', '<', '>', '|', '"', '\0'])
        || trimmed.chars().any(char::is_control)
    {
        return Err(MonarrError::Policy(format!(
            "unsafe sorting metadata value for '{field}'"
        )));
    }
    Ok(trimmed.to_owned())
}

fn validate_sorting_extension(ext: &str) -> Result<String> {
    let trimmed = ext.trim().trim_start_matches('.');
    if trimmed.is_empty()
        || trimmed.len() > 10
        || !trimmed.bytes().all(|b| b.is_ascii_alphanumeric())
    {
        return Err(MonarrError::Policy("unsafe sorting file extension".into()));
    }
    Ok(trimmed.to_ascii_lowercase())
}

fn validate_approved_root(root: &Path) -> Result<PathBuf> {
    use std::path::Component;
    if !root.is_absolute()
        || root.as_os_str().is_empty()
        || root
            .components()
            .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
    {
        return Err(MonarrError::Policy(
            "sorting approved_root must be a normalized absolute path".into(),
        ));
    }
    // Walk upward to the deepest existing ancestor so non-existent roots under a
    // symlinked parent directory are still rejected fail-closed.
    let mut probe = root;
    loop {
        match std::fs::symlink_metadata(probe) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                    return Err(MonarrError::Policy(
                        "sorting approved_root must not traverse a symlink".into(),
                    ));
                }
                let canon = probe.canonicalize()?;
                if canon != probe {
                    return Err(MonarrError::Policy(
                        "sorting approved_root contains a redirected symlink ancestor".into(),
                    ));
                }
                break;
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                let Some(parent) = probe.parent() else {
                    break;
                };
                probe = parent;
            }
            Err(err) => return Err(err.into()),
        }
    }
    Ok(root.to_path_buf())
}

/// Preview the destination path for a Series, Movie, or Daily-Dated sorting rule,
/// failing closed against path traversal (`..`), drive prefixes, hidden/control segments,
/// symlinked roots/ancestors, or root escapes.
///
/// Standalone preview API kept public for upcoming control-plane and UI wiring.
pub fn preview_sorting_path(
    rule: &SortingRule,
    meta: &SortingMetadata,
) -> Result<SortingPreviewResult> {
    use chrono::Datelike;
    use std::path::Component;

    if rule.name.trim().is_empty() || rule.template.trim().is_empty() {
        return Err(MonarrError::Config(
            "sorting rule requires non-empty name and template".into(),
        ));
    }
    if rule.kind != meta.kind {
        return Err(MonarrError::Policy(
            "sorting rule kind does not match item metadata kind".into(),
        ));
    }
    let approved_root = validate_approved_root(&rule.approved_root)?;
    let title = validate_sorting_token_value("title", &meta.title)?;
    let ext = validate_sorting_extension(&meta.extension)?;

    match meta.kind {
        SortingCategoryKind::Series => {
            if meta.season.is_none() || meta.episode.is_none() {
                return Err(MonarrError::Parse(
                    "series sorting preview requires season and episode numbers".into(),
                ));
            }
        }
        SortingCategoryKind::DailyDated => {
            if meta.air_date.is_none() {
                return Err(MonarrError::Parse(
                    "daily-dated sorting preview requires air_date".into(),
                ));
            }
        }
        SortingCategoryKind::Movie => {}
    }

    let tpl = rule.template.trim();
    if tpl.starts_with(['/', '\\']) || tpl.contains('\\') || tpl.chars().any(char::is_control) {
        return Err(MonarrError::Policy(
            "sorting template must be a relative forward-slash path".into(),
        ));
    }

    let mut rendered = String::with_capacity(tpl.len() + 64);
    let mut chars = tpl.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '{' => {
                let mut token = String::new();
                let mut closed = false;
                for c in chars.by_ref() {
                    if c == '}' {
                        closed = true;
                        break;
                    }
                    if c == '{' {
                        return Err(MonarrError::Parse("nested '{' in sorting template".into()));
                    }
                    token.push(c);
                }
                if !closed || token.is_empty() {
                    return Err(MonarrError::Parse(
                        "unclosed '{' in sorting template".into(),
                    ));
                }
                let value = match token.as_str() {
                    "title" => title.clone(),
                    "year" => meta
                        .year
                        .map(|y| y.to_string())
                        .ok_or_else(|| MonarrError::Parse("missing year for '{year}'".into()))?,
                    "season" => meta.season.map(|s| s.to_string()).ok_or_else(|| {
                        MonarrError::Parse("missing season for '{season}'".into())
                    })?,
                    "season:02" => meta.season.map(|s| format!("{s:02}")).ok_or_else(|| {
                        MonarrError::Parse("missing season for '{season:02}'".into())
                    })?,
                    "episode" => meta.episode.map(|e| e.to_string()).ok_or_else(|| {
                        MonarrError::Parse("missing episode for '{episode}'".into())
                    })?,
                    "episode:02" => meta.episode.map(|e| format!("{e:02}")).ok_or_else(|| {
                        MonarrError::Parse("missing episode for '{episode:02}'".into())
                    })?,
                    "episode_title" => {
                        let raw = meta.episode_title.as_deref().ok_or_else(|| {
                            MonarrError::Parse("missing episode_title for '{episode_title}'".into())
                        })?;
                        validate_sorting_token_value("episode_title", raw)?
                    }
                    "date" => meta
                        .air_date
                        .map(|d| d.format("%Y-%m-%d").to_string())
                        .ok_or_else(|| {
                            MonarrError::Parse("missing air_date for '{date}'".into())
                        })?,
                    "date_year" => meta
                        .air_date
                        .map(|d| format!("{:04}", d.year()))
                        .ok_or_else(|| {
                            MonarrError::Parse("missing air_date for '{date_year}'".into())
                        })?,
                    "date_month" => meta
                        .air_date
                        .map(|d| format!("{:02}", d.month()))
                        .ok_or_else(|| {
                            MonarrError::Parse("missing air_date for '{date_month}'".into())
                        })?,
                    "date_day" => meta
                        .air_date
                        .map(|d| format!("{:02}", d.day()))
                        .ok_or_else(|| {
                            MonarrError::Parse("missing air_date for '{date_day}'".into())
                        })?,
                    "quality" => {
                        let raw = meta.quality.as_deref().ok_or_else(|| {
                            MonarrError::Parse("missing quality for '{quality}'".into())
                        })?;
                        validate_sorting_token_value("quality", raw)?
                    }
                    "ext" => ext.clone(),
                    other => {
                        return Err(MonarrError::Parse(format!(
                            "unknown sorting template token '{{{other}}}'"
                        )))
                    }
                };
                rendered.push_str(&value);
            }
            '}' => {
                return Err(MonarrError::Parse(
                    "unmatched '}' in sorting template".into(),
                ));
            }
            other => rendered.push(other),
        }
    }

    let segments: Vec<&str> = rendered.split('/').collect();
    if segments.is_empty() || segments.len() > 16 || rendered.len() > 2048 {
        return Err(MonarrError::Policy(
            "sorting preview path depth or length exceeds limit".into(),
        ));
    }
    for seg in &segments {
        let has_drive =
            seg.len() >= 2 && seg.as_bytes()[0].is_ascii_alphabetic() && seg.as_bytes()[1] == b':';
        if seg.is_empty()
            || seg.len() > 255
            || *seg == "."
            || *seg == ".."
            || seg.starts_with('.')
            || seg.ends_with([' ', '.'])
            || has_drive
            || seg.contains(['\\', ':', '*', '?', '<', '>', '|', '"', '\0'])
            || seg.chars().any(char::is_control)
        {
            return Err(MonarrError::Policy(format!(
                "sorting preview rejected unsafe path component '{seg}'"
            )));
        }
    }

    let rel_path = Path::new(&rendered);
    if !rel_path
        .components()
        .all(|c| matches!(c, Component::Normal(_)))
    {
        return Err(MonarrError::Policy(
            "sorting preview path contains non-normal traversal components".into(),
        ));
    }
    let resolved_path = approved_root.join(rel_path);
    if !resolved_path.starts_with(&approved_root) {
        return Err(MonarrError::Policy(
            "sorting preview path escapes approved_root".into(),
        ));
    }
    // Reject any symlinked existing ancestor inside approved_root.
    let mut cursor = approved_root.clone();
    for seg in &segments {
        cursor.push(seg);
        if let Ok(meta) = std::fs::symlink_metadata(&cursor) {
            if meta.file_type().is_symlink() {
                return Err(MonarrError::Policy(
                    "sorting preview target traverses a symlink".into(),
                ));
            }
        }
    }

    Ok(SortingPreviewResult {
        rule_name: rule.name.clone(),
        relative_path: rendered,
        resolved_path,
        approved_root,
        safe: true,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const NZB: &[u8] = br#"<nzb><head><meta type="test"/></head><file subject="private"><segments><segment number="1" bytes="42">one@test</segment></segments></file></nzb>"#;

    #[test]
    fn parse_nzb_requires_one_complete_bounded_envelope_before_submission() {
        let good = std::str::from_utf8(NZB).unwrap();
        let declared = format!(r#"<?xml version="1.0"?><!DOCTYPE nzb SYSTEM "nzb.dtd">{good}"#);
        assert!(validate_nzb_bytes(declared.as_bytes()).is_ok());
        let cdata = good.replace("one@test", "<![CDATA[one@test]]>");
        assert_eq!(
            validate_nzb_bytes(cdata.as_bytes()).unwrap().files[0].segments[0].message_id,
            "one@test"
        );
        for bad in [
            good.trim_end_matches("</nzb>").to_owned(),
            format!("{good}{good}"),
            format!("{good}trailer"),
            format!("<wrapper>{good}</wrapper>"),
            good.replace("one@test", "one&unknown;@test"),
            good.replace("one@test", "<group>one@test</group>"),
            good.replace("bytes=", "number=\"2\" bytes="),
            good.replace("<head>", &format!("{}<head>", "<deep>".repeat(33))),
        ] {
            assert!(validate_nzb_bytes(bad.as_bytes()).is_err(), "{bad}");
        }
    }

    #[cfg(unix)]
    fn fixture(dir: &Path) -> UsenetConfig {
        let root = dir.canonicalize().unwrap();
        let inbox = root.join("inbox");
        std::fs::create_dir(&inbox).unwrap();
        UsenetConfig {
            download_dir: root.join("downloads"),
            watch_dir: Some(inbox),
            watch_category: Some("movies".into()),
            servers: vec![NntpServerConfig {
                name: "fixture".into(),
                host: "127.0.0.1".into(),
                port: 0,
                username: None,
                password: None,
                use_tls: false,
                connections: 1,
                priority: 0,
            }],
            ..Default::default()
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn watch_atomic_drop_reconciles_lost_receipt_and_never_requeues_removed_input() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = fixture(dir.path());
        let path = dir.path().join("watch.db");
        let root = cfg.watch_dir.as_ref().unwrap().clone();
        let file = root.join("private.nzb");
        let temp = root.join("write.part");
        let engine = UsenetEngine::new_with_db(cfg.clone(), Database::open(&path).unwrap());
        let mut inbox = unix::Inbox::default();
        let cancel = CancellationToken::new();
        std::fs::write(&temp, NZB).unwrap();
        assert_eq!(inbox.scan(&engine, &cancel).await.unwrap().pending, 0);
        std::fs::rename(&temp, &file).unwrap();
        assert_eq!(inbox.scan(&engine, &cancel).await.unwrap().pending, 1);
        assert!(engine.list_transfers().await.unwrap().is_empty());
        // Simulate interruption immediately after the durable native add.
        let mut req = AddTransferRequest::from_source(TransferSource::NzbBytes(NZB.to_vec()));
        req.category = cfg.watch_category.clone();
        let old = engine.add_transfer(req).await.unwrap();
        drop(engine);

        let engine = UsenetEngine::new_with_db(cfg.clone(), Database::open(&path).unwrap());
        let mut inbox = unix::Inbox::default();
        assert_eq!(inbox.scan(&engine, &cancel).await.unwrap().pending, 1);
        let status = inbox.scan(&engine, &cancel).await.unwrap();
        assert_eq!(status.receipted, 1);
        assert!(!serde_json::to_string(&status).unwrap().contains("private"));
        let jobs = engine.list_transfers().await.unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].save_path, old.save_path);
        engine
            .control_transfer(&old.id, TransferAction::Remove, DeletePolicy::TorrentOnly)
            .await
            .unwrap();
        drop(engine);
        let engine = UsenetEngine::new_with_db(cfg, Database::open(&path).unwrap());
        let mut inbox = unix::Inbox::default();
        inbox.scan(&engine, &cancel).await.unwrap();
        assert_eq!(inbox.scan(&engine, &cancel).await.unwrap().receipted, 1);
        assert!(engine.list_transfers().await.unwrap().is_empty());
        assert_eq!(std::fs::read(&file).unwrap(), NZB);
        assert_eq!(std::fs::read_dir(root).unwrap().count(), 1);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn watch_requires_stable_bytes_proof_and_safe_nonoverlapping_root() {
        use sha2::{Digest, Sha256};
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = fixture(dir.path());
        cfg.watch_require_sha256 = true;
        let root = cfg.watch_dir.clone().unwrap();
        let file = root.join("payload.nzb");
        let proof = root.join("payload.nzb.sha256");
        let engine = UsenetEngine::new_with_db(cfg.clone(), Database::open_in_memory().unwrap());
        let mut inbox = unix::Inbox::default();
        let cancel = CancellationToken::new();
        std::fs::write(&file, NZB).unwrap();
        assert_eq!(inbox.scan(&engine, &cancel).await.unwrap().refused, 1);
        std::fs::write(&proof, hex::encode(Sha256::digest(NZB))).unwrap();
        assert_eq!(inbox.scan(&engine, &cancel).await.unwrap().pending, 1);
        let other = std::str::from_utf8(NZB)
            .unwrap()
            .replace("one@test", "two@test");
        std::fs::write(&file, &other).unwrap();
        assert_eq!(inbox.scan(&engine, &cancel).await.unwrap().refused, 1);
        std::fs::write(&proof, hex::encode(Sha256::digest(other.as_bytes()))).unwrap();
        assert_eq!(inbox.scan(&engine, &cancel).await.unwrap().pending, 1);
        assert!(engine.list_transfers().await.unwrap().is_empty());
        assert_eq!(inbox.scan(&engine, &cancel).await.unwrap().receipted, 1);
        let jobs = engine.list_transfers().await.unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(
            jobs[0].info_hash,
            monarr_core::usenet_job_id("usenet", other.as_bytes())
        );
        assert_eq!(jobs[0].category, cfg.watch_category);
        std::fs::hard_link(&file, root.join("alias.nzb")).unwrap();
        symlink(&file, root.join("redirect.nzb")).unwrap();
        assert_eq!(inbox.scan(&engine, &cancel).await.unwrap().refused, 3);
        std::fs::rename(&root, dir.path().join("moved")).unwrap();
        assert!(inbox.scan(&engine, &cancel).await.is_err());
        std::fs::create_dir(&root).unwrap();
        assert!(inbox.scan(&engine, &cancel).await.is_err());
        cfg.download_dir = root.join("unsafe");
        let overlap = UsenetEngine::new_with_db(cfg.clone(), Database::open_in_memory().unwrap());
        assert!(inbox.scan(&overlap, &cancel).await.is_err());
        cfg.download_dir = dir.path().join("other");
        cfg.default_instance = Some("external".into());
        let external = UsenetEngine::new_with_db(cfg, Database::open_in_memory().unwrap());
        assert!(inbox.scan(&external, &cancel).await.is_err());
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn watch_races_ordinary_upload_into_one_intent_and_reopen_keeps_scored_paused_backup() {
        use monarr_core::{
            config::{UsenetCompatConfig, UsenetQueueDriver::Nzbget},
            UsenetDuplicateMode, UsenetDuplicatePolicy, UsenetQueueCommand as Command,
        };
        use sha2::{Digest, Sha256};

        // Durable admission fields that a reopen must reproduce exactly.
        async fn observe(engine: &UsenetEngine) -> serde_json::Value {
            engine.ensure_jobs_loaded().await.unwrap();
            let jobs = engine.inner.jobs.read().await;
            jobs.values()
                .map(|rec| {
                    let fields = serde_json::json!({
                        "info_hash": rec.info.info_hash,
                        "generation": rec.generation,
                        "category": rec.info.category,
                        "state": rec.info.state,
                        "client_state": rec.info.client_state,
                        "score": rec.duplicate.as_ref().map(|p| p.score),
                        "paused_backup": rec.backup.map(|b| b.paused),
                        "added_at": rec.info.added_at,
                        "save_path": rec.info.save_path,
                        "total_bytes": rec.info.total_bytes,
                        "priority": rec.schedule.priority,
                        "file_order": rec.file_order,
                        "files": rec
                            .doc
                            .files
                            .iter()
                            .zip(&rec.file_states)
                            .map(|(file, state)| {
                                serde_json::json!({
                                    "subject": file.subject,
                                    "bytes": state.expected_size,
                                    "segments": state.total_segments,
                                    "paused": state.paused,
                                })
                            })
                            .collect::<Vec<_>>(),
                    });
                    (rec.info.id.clone(), fields)
                })
                .collect()
        }

        let dir = tempfile::tempdir().unwrap();
        let cfg = fixture(dir.path());
        let path = dir.path().join("race.db");
        let root = cfg.watch_dir.clone().unwrap();
        let category = cfg.watch_category.clone().unwrap();
        let scope = UsenetCompatConfig {
            enabled: true,
            writable: true,
            categories: vec![category.clone()],
            ..Default::default()
        };
        let nzb = |id: &str| {
            let xml = std::str::from_utf8(NZB).unwrap().replace("one@test", id);
            if id == "race@test" {
                xml.replace(
                    "</nzb>",
                    r#"<file subject="sample"><segments><segment number="1" bytes="16">race-2@test</segment></segments></file></nzb>"#,
                )
            } else {
                xml
            }
            .into_bytes()
        };
        let hash = |id: &str| monarr_core::usenet_job_id("usenet", &nzb(id));
        let receipt = |id: &str| {
            let digest = hex::encode(Sha256::digest(nzb(id)));
            format!("usenet.watch.receipt.v1.{digest}")
        };
        let append = |id: &str, paused, score: Option<i32>| Command::Append {
            bytes: nzb(id),
            category: category.clone(),
            paused,
            marker: None,
            verified_handoff: false,
            duplicate: score.map(|score| UsenetDuplicatePolicy {
                name: "release".into(),
                key: "movie-42".into(),
                score,
                mode: UsenetDuplicateMode::Score,
                initial_priority: None,
                initial_top: false,
            }),
        };
        let db = Database::open(&path).unwrap();
        let engine = UsenetEngine::new_with_db(cfg.clone(), db.clone());
        // The higher scored upload parks the paused lower score as its backup.
        for (id, paused, score) in [("low@test", true, 5), ("high@test", false, 50)] {
            let reply = engine
                .queue_command(Nzbget, append(id, paused, Some(score)), &scope)
                .await
                .unwrap();
            assert!(reply["result"].as_i64().unwrap() > 0);
        }
        // The inbox holds the raced NZB and a watch copy of the scored winner.
        std::fs::write(root.join("race.nzb"), nzb("race@test")).unwrap();
        std::fs::write(root.join("winner.nzb"), nzb("high@test")).unwrap();
        let cancel = CancellationToken::new();
        let mut inbox = unix::Inbox::default();
        assert_eq!(inbox.scan(&engine, &cancel).await.unwrap().pending, 2);
        let start = Arc::new(tokio::sync::Barrier::new(3));
        let upload = tokio::spawn({
            let (engine, scope, start) = (engine.clone(), scope.clone(), start.clone());
            let command = append("race@test", false, None);
            async move {
                start.wait().await;
                engine.queue_command(Nzbget, command, &scope).await
            }
        });
        let feed = tokio::spawn({
            let (engine, category, start) = (engine.clone(), category.clone(), start.clone());
            let mut req =
                AddTransferRequest::from_source(TransferSource::NzbBytes(nzb("race@test")));
            req.category = Some(category);
            async move {
                start.wait().await;
                TransferBackend::add_transfer(&engine, req).await
            }
        });
        start.wait().await;
        let status = inbox.scan(&engine, &cancel).await.unwrap();
        let nzbid = upload.await.unwrap().unwrap()["result"].clone();
        let feed_info = feed.await.unwrap().unwrap();
        assert!(nzbid.as_i64().unwrap() > 0);
        // Either winner yields one intent. The watch copy of the scored
        // winner can neither claim nor rescore it.
        assert_eq!(
            (status.pending, status.receipted, status.refused),
            (0, 1, 1)
        );
        let race = hash("race@test");
        assert_eq!(feed_info.id, race);
        assert_eq!(feed_info.info_hash, race);
        assert_eq!(feed_info.category.as_deref(), Some(category.as_str()));
        assert_eq!(
            db.get_kv(&receipt("race@test")).await.unwrap(),
            Some(serde_json::json!(race))
        );
        assert_eq!(db.get_kv(&receipt("high@test")).await.unwrap(), None);
        {
            let jobs = engine.inner.jobs.read().await;
            assert_eq!(jobs.len(), 3);
            let low = &jobs[&hash("low@test")];
            let high = &jobs[&hash("high@test")];
            let raced = &jobs[&race];
            assert!(low.backup.is_some_and(|b| b.paused));
            assert_eq!(low.info.client_state.as_deref(), Some("dupe_backup"));
            assert_eq!(high.duplicate.as_ref().map(|p| p.score), Some(50));
            assert!(high.backup.is_none());
            assert!(raced.duplicate.is_none() && raced.backup.is_none());
            assert_eq!(raced.info.state, TransferState::Queued);
            assert_eq!(raced.info.info_hash, race);
            assert_eq!(raced.info.save_path, feed_info.save_path);
            assert_eq!(raced.info.added_at, feed_info.added_at);
            assert_eq!(raced.schedule.priority, 0);
            assert_eq!(raced.file_order, vec![0, 1]);
            assert_eq!(raced.file_states.len(), 2);
            assert!(!raced.file_states[0].paused);
            assert_eq!(raced.file_states[0].expected_size, 42);
            assert_eq!(raced.file_states[0].total_segments, 1);
            assert_eq!(raced.doc.files[0].subject, "private");
            assert_eq!(raced.doc.files[0].segments[0].message_id, "race@test");
            assert!(!raced.file_states[1].paused);
            assert_eq!(raced.file_states[1].expected_size, 16);
            assert_eq!(raced.file_states[1].total_segments, 1);
            assert_eq!(raced.doc.files[1].subject, "sample");
            assert_eq!(raced.doc.files[1].segments[0].message_id, "race-2@test");
            assert!(jobs
                .values()
                .all(|rec| rec.info.category.as_deref() == Some(category.as_str())));
        }
        let list_race_files = |eng: UsenetEngine| {
            let scope = scope.clone();
            let nzbid = nzbid.clone();
            async move {
                let rows = eng
                    .queue_command(
                        Nzbget,
                        Command::Files {
                            group: None,
                            range: None,
                        },
                        &scope,
                    )
                    .await
                    .unwrap();
                rows["result"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|row| row["NZBID"] == nzbid)
                    .cloned()
                    .collect::<Vec<_>>()
            }
        };
        let race_files = list_race_files(engine.clone()).await;
        assert_eq!(race_files.len(), 2);
        let first_id = race_files[0]["ID"].as_i64().unwrap() as i32;
        let second_id = race_files[1]["ID"].as_i64().unwrap() as i32;
        assert_ne!(first_id, second_id);
        assert_eq!(
            engine
                .queue_command(
                    Nzbget,
                    Command::ToggleFiles {
                        ids: [second_id].into(),
                        paused: true,
                    },
                    &scope,
                )
                .await
                .unwrap()["result"],
            true
        );
        let assert_race_selection = |eng: UsenetEngine| {
            let list_race_files = list_race_files(eng);
            let nzbid = nzbid.clone();
            async move {
                let files = list_race_files.await;
                assert_eq!(files.len(), 2);
                assert_eq!(files[0]["ID"], serde_json::json!(first_id));
                assert_eq!(files[0]["NZBID"], nzbid);
                assert_eq!(files[0]["Paused"], serde_json::json!(false));
                assert_eq!(files[1]["ID"], serde_json::json!(second_id));
                assert_eq!(files[1]["NZBID"], nzbid);
                assert_eq!(files[1]["Paused"], serde_json::json!(true));
            }
        };
        assert_race_selection(engine.clone()).await;
        {
            let jobs = engine.inner.jobs.read().await;
            let raced = &jobs[&race];
            assert!(!raced.file_states[0].paused && raced.file_states[1].paused);
            assert_eq!(raced.info.category.as_deref(), Some(category.as_str()));
        }
        let before = observe(&engine).await;
        drop((engine, db));

        let db = Database::open(&path).unwrap();
        let engine = UsenetEngine::new_with_db(cfg, db);
        assert_eq!(observe(&engine).await, before);
        assert_race_selection(engine.clone()).await;
        let mut inbox = unix::Inbox::default();
        assert_eq!(inbox.scan(&engine, &cancel).await.unwrap().pending, 2);
        let status = inbox.scan(&engine, &cancel).await.unwrap();
        assert_eq!((status.receipted, status.refused), (1, 1));
        let replay = engine
            .queue_command(Nzbget, append("race@test", false, None), &scope)
            .await
            .unwrap();
        assert_eq!(replay["result"], nzbid);
        let mut feed_req =
            AddTransferRequest::from_source(TransferSource::NzbBytes(nzb("race@test")));
        feed_req.category = Some(category.clone());
        let feed_replay = TransferBackend::add_transfer(&engine, feed_req)
            .await
            .unwrap();
        assert_eq!(feed_replay.id, race);
        assert_eq!(feed_replay.info_hash, race);
        assert_eq!(feed_replay.save_path, feed_info.save_path);
        assert_eq!(feed_replay.added_at, feed_info.added_at);
        assert_eq!(feed_replay.category.as_deref(), Some(category.as_str()));
        assert_eq!(observe(&engine).await, before);
        assert_race_selection(engine.clone()).await;
        // The restored winner still outranks a later lower score.
        let lower = engine
            .queue_command(Nzbget, append("mid@test", false, Some(20)), &scope)
            .await
            .unwrap();
        assert!(lower["result"].as_i64().unwrap() > 0);
        let jobs = engine.inner.jobs.read().await;
        assert!(jobs[&hash("mid@test")].backup.is_some_and(|b| !b.paused));
        assert!(jobs[&hash("high@test")].backup.is_none());
        assert_eq!(jobs[&hash("high@test")].info.state, TransferState::Queued);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn watch_excludes_both_nzbget_and_sabnzbd_export_directories() {
        use monarr_core::config::{NzbgetExportConfig, UsenetCompatConfig, WebConfig};
        let dir = tempfile::tempdir().unwrap();
        let cfg = fixture(dir.path());
        let root = cfg.watch_dir.clone().unwrap();
        let cancel = CancellationToken::new();

        for sab in [false, true] {
            let export = NzbgetExportConfig {
                directory: root.join(if sab { "sab-export" } else { "nzbget-export" }),
                client_root: "/downloads".into(),
            };
            let mut compat = UsenetCompatConfig {
                enabled: true,
                writable: true,
                categories: vec!["movies".into()],
                ..Default::default()
            };
            if sab {
                compat.sabnzbd_export = Some(export);
            } else {
                compat.nzbget_export = Some(export);
            }
            let scope = Arc::new(RwLock::new(WebConfig {
                usenet_compat: compat,
                ..Default::default()
            }));
            let engine =
                UsenetEngine::new_with_db(cfg.clone(), Database::open_in_memory().unwrap())
                    .with_consumer_scope(Arc::downgrade(&scope));
            let mut inbox = unix::Inbox::default();
            assert!(
                inbox.scan(&engine, &cancel).await.is_err(),
                "watch must reject overlapping {} directory",
                if sab {
                    "sabnzbd_export"
                } else {
                    "nzbget_export"
                }
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn watch_refuses_enabled_retired_queue_without_reading_files_and_excludes_disabled_local_root(
    ) {
        use monarr_core::config::UsenetQueueConfig;
        use sha2::{Digest, Sha256};

        let dir = tempfile::tempdir().unwrap();
        let mut cfg = fixture(dir.path());
        let root = cfg.watch_dir.clone().unwrap();
        std::fs::write(root.join("payload.nzb"), NZB).unwrap();

        cfg.queues.push(UsenetQueueConfig {
            id: "legacy-sab".into(),
            enabled: true,
            url: "http://127.0.0.1:1".into(),
            local_root: dir.path().join("legacy-sab"),
            ..Default::default()
        });

        let db = Database::open_in_memory().unwrap();
        let engine = UsenetEngine::new_with_db(cfg.clone(), db.clone());
        let mut inbox = unix::Inbox::default();
        let cancel = CancellationToken::new();

        for _ in 0..2 {
            assert!(inbox.scan(&engine, &cancel).await.is_err());
        }
        assert!(engine.list_transfers().await.unwrap().is_empty());
        let root_key = format!(
            "usenet.watch.root.v1.{}",
            hex::encode(Sha256::digest(root.as_os_str().as_encoded_bytes()))
        );
        assert_eq!(db.get_kv(&root_key).await.unwrap(), None);

        cfg.queues[0].enabled = false;
        cfg.queues[0].local_root = root.join("retired-overlap");
        let overlap_engine =
            UsenetEngine::new_with_db(cfg.clone(), Database::open_in_memory().unwrap());
        assert!(inbox.scan(&overlap_engine, &cancel).await.is_err());

        cfg.queues[0].local_root = PathBuf::new();
        let native_engine = UsenetEngine::new_with_db(cfg, Database::open_in_memory().unwrap());
        assert_eq!(
            inbox.scan(&native_engine, &cancel).await.unwrap().pending,
            1
        );
    }

    #[test]
    fn rss_filter_evaluates_require_accept_reject_size_age_category_and_regex_safely() {
        use chrono::TimeZone;

        let now = Utc.with_ymd_and_hms(2026, 12, 13, 20, 0, 0).unwrap();
        let rules = vec![
            RssFilterRule {
                name: "require-hd".into(),
                action: RssFilterAction::Require,
                pattern: Some(r"(1080p|2160p)".into()),
                match_kind: RssMatchKind::Regex,
                case_sensitive: false,
                min_size_bytes: Some(100_000_000),
                max_size_bytes: Some(50_000_000_000),
                max_age_secs: Some(7 * 86_400),
                categories: vec!["tv".into()],
                duplicate_key: None,
                duplicate_score: None,
                enabled: true,
            },
            RssFilterRule {
                name: "reject-cam".into(),
                action: RssFilterAction::Reject,
                pattern: Some(r"(^|[.\s_-])(cam|ts|hdcam)([.\s_-]|$)".into()),
                match_kind: RssMatchKind::Regex,
                case_sensitive: false,
                min_size_bytes: None,
                max_size_bytes: None,
                max_age_secs: None,
                categories: vec![],
                duplicate_key: None,
                duplicate_score: None,
                enabled: true,
            },
            RssFilterRule {
                name: "accept-show".into(),
                action: RssFilterAction::Accept,
                pattern: Some(r"^Night\.Ferry\.S\d{2}E\d{2}\.".into()),
                match_kind: RssMatchKind::Regex,
                case_sensitive: false,
                min_size_bytes: None,
                max_size_bytes: None,
                max_age_secs: None,
                categories: vec!["TV".into()],
                duplicate_key: Some("series=night-ferry".into()),
                duplicate_score: Some(50),
                enabled: true,
            },
            RssFilterRule {
                name: "accept-substr".into(),
                action: RssFilterAction::Accept,
                pattern: Some("Harbor.Lights".into()),
                match_kind: RssMatchKind::Substring,
                case_sensitive: false,
                min_size_bytes: None,
                max_size_bytes: None,
                max_age_secs: None,
                categories: vec!["tv".into()],
                duplicate_key: None,
                duplicate_score: None,
                enabled: true,
            },
        ];

        let items = vec![
            RssFeedItem {
                id: "ok-regex".into(),
                title: "Night.Ferry.S01E02.1080p.WEB-DL".into(),
                category: "tv".into(),
                size_bytes: Some(1_500_000_000),
                published_at_utc: Some(now - chrono::TimeDelta::hours(2)),
                link: "https://indexer.invalid/1.nzb".into(),
            },
            RssFeedItem {
                id: "ok-substr".into(),
                title: "harbor.lights.2160p.web".into(),
                category: "tv".into(),
                size_bytes: Some(2_000_000_000),
                published_at_utc: Some(now - chrono::TimeDelta::hours(1)),
                link: "https://indexer.invalid/2.nzb".into(),
            },
            RssFeedItem {
                id: "rej-cam".into(),
                title: "Night.Ferry.S01E03.1080p.HDCAM".into(),
                category: "tv".into(),
                size_bytes: Some(1_000_000_000),
                published_at_utc: Some(now - chrono::TimeDelta::hours(1)),
                link: "https://indexer.invalid/3.nzb".into(),
            },
            RssFeedItem {
                id: "rej-too-old".into(),
                title: "Night.Ferry.S01E01.1080p.WEB-DL".into(),
                category: "tv".into(),
                size_bytes: Some(1_000_000_000),
                published_at_utc: Some(now - chrono::TimeDelta::days(10)),
                link: "https://indexer.invalid/4.nzb".into(),
            },
            RssFeedItem {
                id: "rej-missing-size".into(),
                title: "Night.Ferry.S01E04.1080p.WEB-DL".into(),
                category: "tv".into(),
                size_bytes: None,
                published_at_utc: Some(now - chrono::TimeDelta::hours(1)),
                link: "https://indexer.invalid/5.nzb".into(),
            },
            RssFeedItem {
                id: "hold-unmatched".into(),
                title: "Other.Show.S01E01.1080p.WEB-DL".into(),
                category: "tv".into(),
                size_bytes: Some(1_000_000_000),
                published_at_utc: Some(now - chrono::TimeDelta::hours(1)),
                link: "https://indexer.invalid/6.nzb".into(),
            },
        ];

        let report = preview_rss_feed(&rules, &items, now, true).unwrap();
        assert!(report.dry_run);
        assert_eq!(
            (report.total, report.accepted, report.rejected, report.held),
            (6, 2, 3, 1)
        );
        assert_eq!(report.items[0].decision, RssDecisionKind::Accept);
        assert_eq!(
            report.items[0].duplicate_key.as_deref(),
            Some("series=night-ferry")
        );
        assert_eq!(report.items[0].duplicate_score, Some(50));
        assert_eq!(report.items[1].decision, RssDecisionKind::Accept);
        assert_eq!(report.items[2].decision, RssDecisionKind::Reject);
        assert_eq!(
            report.items[2].matched_rule_name.as_deref(),
            Some("reject-cam")
        );
        assert_eq!(report.items[3].decision, RssDecisionKind::Reject);
        assert_eq!(
            report.items[3].matched_rule_name.as_deref(),
            Some("require-hd")
        );
        assert_eq!(report.items[4].decision, RssDecisionKind::Reject);
        assert_eq!(report.items[5].decision, RssDecisionKind::Hold);

        // Malformed regex & inverted size bounds fail closed.
        for bad_pattern in [
            "(unclosed",
            "[z-a]",
            "*leading",
            r"dangling\",
            &"(a|b)".repeat(80),
        ] {
            let bad = vec![RssFilterRule {
                name: "bad".into(),
                action: RssFilterAction::Accept,
                pattern: Some(bad_pattern.into()),
                match_kind: RssMatchKind::Regex,
                case_sensitive: false,
                min_size_bytes: None,
                max_size_bytes: None,
                max_age_secs: None,
                categories: vec![],
                duplicate_key: None,
                duplicate_score: None,
                enabled: true,
            }];
            assert!(
                preview_rss_feed(&bad, &[], now, true).is_err(),
                "{bad_pattern}"
            );
        }
    }

    #[test]
    fn sorting_rule_preview_renders_series_movie_daily_and_blocks_traversal_or_escapes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();

        let series_rule = SortingRule {
            name: "tv-default".into(),
            kind: SortingCategoryKind::Series,
            template: "{title}/Season {season:02}/{title} - S{season:02}E{episode:02} - {episode_title}.{ext}".into(),
            approved_root: root.clone(),
        };
        let series_preview = preview_sorting_path(
            &series_rule,
            &SortingMetadata {
                kind: SortingCategoryKind::Series,
                title: "Night Ferry".into(),
                year: Some(2026),
                season: Some(1),
                episode: Some(4),
                episode_title: Some("Fog Signal".into()),
                air_date: None,
                quality: Some("1080p".into()),
                extension: ".MKV".into(),
            },
        )
        .unwrap();
        assert_eq!(
            series_preview.relative_path,
            "Night Ferry/Season 01/Night Ferry - S01E04 - Fog Signal.mkv"
        );
        assert!(series_preview.resolved_path.starts_with(&root));
        assert!(series_preview.safe);

        let movie_rule = SortingRule {
            name: "movies-default".into(),
            kind: SortingCategoryKind::Movie,
            template: "{title} ({year})/{title} ({year}) [{quality}].{ext}".into(),
            approved_root: root.clone(),
        };
        let movie_preview = preview_sorting_path(
            &movie_rule,
            &SortingMetadata {
                kind: SortingCategoryKind::Movie,
                title: "Harbor Watch".into(),
                year: Some(2025),
                season: None,
                episode: None,
                episode_title: None,
                air_date: None,
                quality: Some("2160p".into()),
                extension: "mkv".into(),
            },
        )
        .unwrap();
        assert_eq!(
            movie_preview.relative_path,
            "Harbor Watch (2025)/Harbor Watch (2025) [2160p].mkv"
        );

        let daily_rule = SortingRule {
            name: "daily-default".into(),
            kind: SortingCategoryKind::DailyDated,
            template: "{title}/{date_year}/{title} - {date}.{ext}".into(),
            approved_root: root.clone(),
        };
        let daily_preview = preview_sorting_path(
            &daily_rule,
            &SortingMetadata {
                kind: SortingCategoryKind::DailyDated,
                title: "Evening News".into(),
                year: None,
                season: None,
                episode: None,
                episode_title: None,
                air_date: chrono::NaiveDate::from_ymd_opt(2026, 12, 13),
                quality: None,
                extension: "mp4".into(),
            },
        )
        .unwrap();
        assert_eq!(
            daily_preview.relative_path,
            "Evening News/2026/Evening News - 2026-12-13.mp4"
        );

        // Fail-closed path traversal, root escapes, drive letters, hidden files, and symlinks.
        for evil_title in ["../escape", "a/b", "a\\b", ".hidden", "C:evil", "bad\0name"] {
            assert!(
                preview_sorting_path(
                    &movie_rule,
                    &SortingMetadata {
                        kind: SortingCategoryKind::Movie,
                        title: evil_title.into(),
                        year: Some(2025),
                        season: None,
                        episode: None,
                        episode_title: None,
                        air_date: None,
                        quality: Some("1080p".into()),
                        extension: "mkv".into(),
                    },
                )
                .is_err(),
                "expected rejection for title {evil_title:?}"
            );
        }
        for evil_template in [
            "../outside/{title}.{ext}",
            "/etc/passwd",
            "{title}/../escape.{ext}",
            "{title}/.secret/{title}.{ext}",
            "{title}/{unknown}.{ext}",
        ] {
            let bad_rule = SortingRule {
                name: "bad".into(),
                kind: SortingCategoryKind::Movie,
                template: evil_template.into(),
                approved_root: root.clone(),
            };
            assert!(
                preview_sorting_path(
                    &bad_rule,
                    &SortingMetadata {
                        kind: SortingCategoryKind::Movie,
                        title: "Safe".into(),
                        year: Some(2025),
                        season: None,
                        episode: None,
                        episode_title: None,
                        air_date: None,
                        quality: Some("1080p".into()),
                        extension: "mkv".into(),
                    },
                )
                .is_err(),
                "expected rejection for template {evil_template:?}"
            );
        }
        #[cfg(unix)]
        {
            let outside = tempfile::tempdir().unwrap();
            std::os::unix::fs::symlink(outside.path(), root.join("Harbor Watch (2025)")).unwrap();
            assert!(preview_sorting_path(
                &movie_rule,
                &SortingMetadata {
                    kind: SortingCategoryKind::Movie,
                    title: "Harbor Watch".into(),
                    year: Some(2025),
                    season: None,
                    episode: None,
                    episode_title: None,
                    air_date: None,
                    quality: Some("2160p".into()),
                    extension: "mkv".into(),
                },
            )
            .is_err());

            // USN-23: non-existent root under symlink ancestor rejected; ellipsis accepted.
            let nested_under_link = root.join("Harbor Watch (2025)").join("new-sub");
            let sym_rule = SortingRule {
                name: "sym".into(),
                kind: SortingCategoryKind::Movie,
                template: "{title}.{ext}".into(),
                approved_root: nested_under_link,
            };
            assert!(preview_sorting_path(
                &sym_rule,
                &SortingMetadata {
                    kind: SortingCategoryKind::Movie,
                    title: "Safe".into(),
                    year: Some(2025),
                    season: None,
                    episode: None,
                    episode_title: None,
                    air_date: None,
                    quality: None,
                    extension: "mkv".into(),
                },
            )
            .is_err());
        }

        let ellipsis = preview_sorting_path(
            &movie_rule,
            &SortingMetadata {
                kind: SortingCategoryKind::Movie,
                title: "Waiting...".into(),
                year: Some(2025),
                season: None,
                episode: None,
                episode_title: None,
                air_date: None,
                quality: Some("1080p".into()),
                extension: "mkv".into(),
            },
        )
        .unwrap();
        assert!(ellipsis.safe);

        let rx = NfaCompiler::compile("^[Z-a]$", false).unwrap();
        assert!(rx.is_match("z"));
        assert!(rx.is_match("Z"));
        assert!(rx.is_match("a"));
        assert!(rx.is_match("A"));
    }
}
