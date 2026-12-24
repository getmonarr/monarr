//! Cardigann YAML definition engine (`serde_yaml_ng` + `fancy-regex`).
//!
//! Supports Cardigann YAML parsing (capped at 256 KiB / YAML depth 16),
//! login/cookie/form auth, template rendering, CSS/JSONPath/XML row & field extraction,
//! field filters (`re_replace`, `prepend`, `append`, `dateparse`, `size`, `querystring`,
//! `urldecode`, `regexp`, `split`, `replace`, `trim`, `lowercase`, `uppercase`),
//! pagination (bounded), and built-in/custom definition sync (`CardigannRegistry`).
//!
//! Strictly refuses any definition targeting BTN (`broadcasthe.net` / `landof.tv`).

use async_trait::async_trait;
use chrono::{DateTime, Duration as ChronoDuration, NaiveDate, NaiveDateTime, Utc};
use fancy_regex::Regex;
use monarr_core::config::IndexerConfig;
use monarr_core::{
    IndexerClient, MonarrError, ReleaseCandidate, Result, SearchQuery, SecretString,
};
use quick_xml::events::Event as XmlEvent;
use quick_xml::Reader as XmlReader;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::sync::{Arc, LazyLock, Mutex, RwLock};
use url::Url;
use uuid::Uuid;

pub const MAX_CARDIGANN_YAML_BYTES: usize = 256 * 1024;
pub const MAX_CARDIGANN_YAML_DEPTH: usize = 16;
pub const MAX_CARDIGANN_YAML_ANCHORS: usize = 32;
pub const MAX_CARDIGANN_YAML_ALIASES: usize = 64;
pub const MAX_CARDIGANN_REGEX_CACHE_ENTRIES: usize = 512;
pub const MAX_CARDIGANN_REGEX_PATTERN_BYTES: usize = 4096;
pub const MAX_CARDIGANN_REGEX_COMPILED_SIZE_BYTES: usize = 256 * 1024;
pub const MAX_CARDIGANN_REGEX_BACKTRACK_LIMIT: usize = 10_000;
const MAX_CARDIGANN_PAGES: usize = 3;

static CARDIGANN_REGEX_BACKTRACK_EXCEEDED: AtomicU64 = AtomicU64::new(0);

/// Return how many times a Cardigann `fancy_regex` filter aborted due to
/// exceeding [`MAX_CARDIGANN_REGEX_BACKTRACK_LIMIT`].
pub fn cardigann_regex_backtrack_exceeded_count() -> u64 {
    CARDIGANN_REGEX_BACKTRACK_EXCEEDED.load(AtomicOrdering::Relaxed)
}

#[derive(Default)]
struct BoundedCardigannRegexCache {
    map: HashMap<String, Option<Arc<Regex>>>,
    order: VecDeque<String>,
}

impl BoundedCardigannRegexCache {
    fn get(&self, pat: &str) -> Option<&Option<Arc<Regex>>> {
        self.map.get(pat)
    }

    fn insert(&mut self, pat: String, compiled: Option<Arc<Regex>>) {
        if !self.map.contains_key(&pat) {
            while self.map.len() >= MAX_CARDIGANN_REGEX_CACHE_ENTRIES {
                if let Some(oldest) = self.order.pop_front() {
                    self.map.remove(&oldest);
                } else {
                    break;
                }
            }
            self.order.push_back(pat.clone());
        }
        self.map.insert(pat, compiled);
    }
}

static CARDIGANN_REGEX_CACHE: LazyLock<Mutex<BoundedCardigannRegexCache>> =
    LazyLock::new(|| Mutex::new(BoundedCardigannRegexCache::default()));

/// Return the current number of cached Cardigann filter regexes (bounded at 512).
pub fn cardigann_regex_cache_len() -> usize {
    CARDIGANN_REGEX_CACHE
        .lock()
        .map(|g| g.map.len())
        .unwrap_or(0)
}

fn compile_bounded_cardigann_regex(pat: &str) -> Option<Arc<Regex>> {
    if pat.is_empty() || pat.len() > MAX_CARDIGANN_REGEX_PATTERN_BYTES {
        return None;
    }
    if let Ok(guard) = CARDIGANN_REGEX_CACHE.lock() {
        if let Some(cached) = guard.get(pat) {
            return cached.clone();
        }
    }
    let compiled = fancy_regex::RegexBuilder::new(pat)
        .backtrack_limit(MAX_CARDIGANN_REGEX_BACKTRACK_LIMIT)
        .delegate_size_limit(MAX_CARDIGANN_REGEX_COMPILED_SIZE_BYTES)
        .build()
        .ok()
        .map(Arc::new);
    if let Ok(mut guard) = CARDIGANN_REGEX_CACHE.lock() {
        guard.insert(pat.to_string(), compiled.clone());
    }
    compiled
}

fn bounded_regex_replace_all(re: &Regex, input: &str, replacement: &str) -> String {
    // Drive captures manually so BacktrackLimitExceeded is detected, counted, and aborts cleanly.
    let mut out = String::with_capacity(input.len());
    let mut last_end = 0usize;
    let mut matched_any = false;
    for cap_res in re.captures_iter(input) {
        let caps = match cap_res {
            Ok(c) => c,
            Err(fancy_regex::Error::RuntimeError(
                fancy_regex::RuntimeError::BacktrackLimitExceeded,
            )) => {
                CARDIGANN_REGEX_BACKTRACK_EXCEEDED.fetch_add(1, AtomicOrdering::Relaxed);
                tracing::warn!(
                    backtrack_limit = MAX_CARDIGANN_REGEX_BACKTRACK_LIMIT,
                    pattern = re.as_str(),
                    "monarr-indexers/cardigann: fancy_regex re_replace exceeded backtrack_limit"
                );
                return input.to_string();
            }
            Err(_) => return input.to_string(),
        };
        let Some(m) = caps.get(0) else {
            break;
        };
        matched_any = true;
        out.push_str(&input[last_end..m.start()]);
        caps.expand(replacement, &mut out);
        last_end = m.end();
    }
    if !matched_any {
        return input.to_string();
    }
    out.push_str(&input[last_end..]);
    out
}

// ---- YAML Schema Models ----

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CardigannDefinition {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub language: Option<String>,
    #[serde(rename = "type", default)]
    pub privacy: Option<String>,
    #[serde(default)]
    pub encoding: Option<String>,
    #[serde(default)]
    pub links: Vec<String>,
    #[serde(default)]
    pub legacylinks: Vec<String>,
    #[serde(default)]
    pub settings: Vec<CardigannSetting>,
    #[serde(default)]
    pub caps: CardigannCaps,
    #[serde(default)]
    pub login: Option<CardigannLogin>,
    pub search: CardigannSearch,
    #[serde(default)]
    pub download: Option<CardigannDownload>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CardigannSetting {
    pub name: String,
    #[serde(rename = "type", default)]
    pub kind: String,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub default: Option<Value>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CardigannCaps {
    #[serde(default)]
    pub categorymappings: Vec<CardigannCategoryMapping>,
    #[serde(default)]
    pub modes: BTreeMap<String, Vec<String>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CardigannCategoryMapping {
    #[serde(deserialize_with = "de_string_lenient")]
    pub id: String,
    #[serde(deserialize_with = "de_string_lenient")]
    pub cat: String,
    #[serde(default)]
    pub desc: Option<String>,
    #[serde(default)]
    pub default: Option<bool>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CardigannLogin {
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub method: Option<String>,
    #[serde(default, deserialize_with = "de_string_map_lenient")]
    pub inputs: BTreeMap<String, String>,
    #[serde(default)]
    pub headers: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    pub error: Vec<CardigannLoginError>,
    #[serde(default)]
    pub test: Option<CardigannLoginTest>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CardigannLoginError {
    #[serde(default)]
    pub selector: Option<String>,
    #[serde(default)]
    pub message: Option<CardigannFieldSpec>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CardigannLoginTest {
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub selector: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CardigannSearch {
    #[serde(default)]
    pub paths: Vec<CardigannSearchPath>,
    #[serde(default)]
    pub headers: BTreeMap<String, Vec<String>>,
    #[serde(default, deserialize_with = "de_string_map_lenient")]
    pub inputs: BTreeMap<String, String>,
    #[serde(default)]
    pub keywordsfilters: Vec<CardigannFilter>,
    pub rows: CardigannRows,
    /// In file order: a field can use `.Result` of the ones above it.
    #[serde(default, with = "ordered_map")]
    pub fields: Vec<(String, CardigannField)>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CardigannSearchPath {
    pub path: String,
    #[serde(default)]
    pub method: Option<String>,
    #[serde(default, deserialize_with = "de_string_map_lenient")]
    pub inputs: BTreeMap<String, String>,
    #[serde(default, deserialize_with = "de_strings_lenient")]
    pub categories: Vec<String>,
    #[serde(default)]
    pub response: Option<CardigannResponseType>,
    #[serde(default)]
    pub inheritinputs: Option<bool>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CardigannResponseType {
    #[serde(rename = "type", default)]
    pub format: Option<String>,
    #[serde(default)]
    pub no_results_message: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CardigannRows {
    pub selector: String,
    #[serde(default)]
    pub attribute: Option<String>,
    #[serde(default)]
    pub after: Option<usize>,
    #[serde(default)]
    pub remove: Option<String>,
    #[serde(default)]
    pub filters: Vec<CardigannFilter>,
    #[serde(default)]
    pub next: Option<CardigannFieldSpec>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum CardigannField {
    Shorthand(String),
    Spec(CardigannFieldSpec),
}

impl CardigannField {
    pub fn as_spec(&self) -> CardigannFieldSpec {
        match self {
            Self::Shorthand(s) => CardigannFieldSpec {
                selector: Some(s.clone()),
                ..Default::default()
            },
            Self::Spec(spec) => spec.clone(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CardigannFieldSpec {
    #[serde(default)]
    pub selector: Option<String>,
    #[serde(default)]
    pub attribute: Option<String>,
    #[serde(default, deserialize_with = "de_opt_string_lenient")]
    pub text: Option<String>,
    #[serde(default, deserialize_with = "de_opt_string_lenient")]
    pub default: Option<String>,
    #[serde(default)]
    pub optional: Option<bool>,
    #[serde(default)]
    pub remove: Option<String>,
    /// In file order: the first match wins.
    #[serde(
        default,
        serialize_with = "ordered_map::serialize",
        deserialize_with = "de_cases"
    )]
    pub case: Vec<(String, String)>,
    #[serde(default)]
    pub filters: Vec<CardigannFilter>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CardigannFilter {
    pub name: String,
    #[serde(default)]
    pub args: Option<CardigannFilterArgs>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum CardigannFilterArgs {
    Many(Vec<Value>),
    Single(Value),
}

/// A YAML mapping whose order matters.
mod ordered_map {
    use serde::de::{Deserialize, Deserializer, MapAccess, Visitor};
    use serde::{Serialize, Serializer};
    use std::marker::PhantomData;

    pub fn serialize<S: Serializer, T: Serialize>(
        entries: &[(String, T)],
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.collect_map(entries.iter().map(|(k, v)| (k, v)))
    }

    pub fn deserialize<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
        deserializer: D,
    ) -> Result<Vec<(String, T)>, D::Error> {
        struct Entries<T>(PhantomData<T>);
        impl<'de, T: Deserialize<'de>> Visitor<'de> for Entries<T> {
            type Value = Vec<(String, T)>;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a mapping")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut out = Vec::new();
                while let Some(entry) = map.next_entry()? {
                    out.push(entry);
                }
                Ok(out)
            }
        }
        deserializer.deserialize_map(Entries(PhantomData))
    }
}

// Definitions write numbers and booleans without quotes where text is meant (`id: 1`, `"*": 0`).

fn de_string_lenient<'de, D>(deserializer: D) -> std::result::Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Value::deserialize(deserializer).map(|v| value_to_string(&v))
}

fn de_opt_string_lenient<'de, D>(deserializer: D) -> std::result::Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = Option::<Value>::deserialize(deserializer)?;
    Ok(raw.as_ref().map(value_to_string))
}

fn de_strings_lenient<'de, D>(deserializer: D) -> std::result::Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = Vec::<Value>::deserialize(deserializer)?;
    Ok(raw.iter().map(value_to_string).collect())
}

fn de_cases<'de, D>(deserializer: D) -> std::result::Result<Vec<(String, String)>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw: Vec<(String, Value)> = ordered_map::deserialize(deserializer)?;
    Ok(raw
        .into_iter()
        .map(|(k, v)| (k, value_to_string(&v)))
        .collect())
}

fn de_string_map_lenient<'de, D>(
    deserializer: D,
) -> std::result::Result<BTreeMap<String, String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = BTreeMap::<String, Value>::deserialize(deserializer)?;
    Ok(raw
        .into_iter()
        .map(|(k, v)| (k, value_to_string(&v)))
        .collect())
}

impl CardigannFilterArgs {
    pub fn as_strings(&self) -> Vec<String> {
        match self {
            Self::Single(v) => vec![value_to_string(v)],
            Self::Many(vs) => vs.iter().map(value_to_string).collect(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CardigannDownload {
    #[serde(default)]
    pub selectors: Vec<CardigannFieldSpec>,
    #[serde(default)]
    pub method: Option<String>,
    #[serde(default)]
    pub headers: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    pub infohash: Option<CardigannFieldSpec>,
}

fn value_to_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

// ---- YAML Parsing & Safety Guards ----

fn yaml_depth(val: &serde_yaml_ng::Value, current: usize) -> usize {
    if current > MAX_CARDIGANN_YAML_DEPTH {
        return current;
    }
    match val {
        serde_yaml_ng::Value::Sequence(seq) => seq
            .iter()
            .map(|v| yaml_depth(v, current + 1))
            .max()
            .unwrap_or(current),
        serde_yaml_ng::Value::Mapping(map) => map
            .values()
            .map(|v| yaml_depth(v, current + 1))
            .max()
            .unwrap_or(current),
        _ => current,
    }
}

/// Pre-parse guard executed strictly BEFORE `serde_yaml_ng::from_str` so YAML alias bombs
/// ("billion laughs") and deeply nested flow/block trees cannot expand memory or stack inside
/// the YAML parser.
fn validate_cardigann_yaml_preparse(yaml_str: &str) -> Result<()> {
    if yaml_str.len() > MAX_CARDIGANN_YAML_BYTES {
        return Err(MonarrError::Policy(format!(
            "Cardigann YAML size ({} bytes) exceeds {} byte limit",
            yaml_str.len(),
            MAX_CARDIGANN_YAML_BYTES
        )));
    }
    let mut anchors: usize = 0;
    let mut aliases: usize = 0;
    let mut flow_depth: usize = 0;
    let mut indent_stack: Vec<usize> = Vec::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut block_scalar_indent: Option<usize> = None;

    for raw_line in yaml_str.lines() {
        let trimmed_end = raw_line.trim_end();
        let leading_spaces = raw_line.bytes().take_while(|&b| b == b' ').count();
        let rest = &trimmed_end[leading_spaces.min(trimmed_end.len())..];

        if let Some(bs_indent) = block_scalar_indent {
            if rest.is_empty() || leading_spaces > bs_indent {
                continue;
            }
            block_scalar_indent = None;
        }

        if rest.is_empty() || rest.starts_with('#') || rest == "---" || rest == "..." {
            continue;
        }

        if flow_depth == 0 && !in_single && !in_double {
            while indent_stack.last().is_some_and(|&top| leading_spaces < top) {
                indent_stack.pop();
            }
            if indent_stack.last().copied() != Some(leading_spaces) {
                indent_stack.push(leading_spaces);
                if indent_stack.len() > MAX_CARDIGANN_YAML_DEPTH {
                    return Err(MonarrError::Policy(format!(
                        "Cardigann YAML block nesting exceeds depth {MAX_CARDIGANN_YAML_DEPTH}"
                    )));
                }
            }
        }

        let bytes = rest.as_bytes();
        let mut i = 0usize;
        let mut escaped = false;
        let mut prev_delim = true;
        while i < bytes.len() {
            let b = bytes[i];
            if in_double {
                if escaped {
                    escaped = false;
                } else if b == b'\\' {
                    escaped = true;
                } else if b == b'"' {
                    in_double = false;
                }
                i += 1;
                continue;
            }
            if in_single {
                if b == b'\'' {
                    if bytes.get(i + 1) == Some(&b'\'') {
                        i += 2;
                        continue;
                    }
                    in_single = false;
                }
                i += 1;
                continue;
            }
            match b {
                b'#' if prev_delim => break,
                b'"' => {
                    in_double = true;
                    prev_delim = false;
                }
                b'\'' => {
                    in_single = true;
                    prev_delim = false;
                }
                b'[' | b'{' => {
                    flow_depth += 1;
                    if flow_depth + indent_stack.len().saturating_sub(1) > MAX_CARDIGANN_YAML_DEPTH
                    {
                        return Err(MonarrError::Policy(format!(
                            "Cardigann YAML flow nesting exceeds depth {MAX_CARDIGANN_YAML_DEPTH}"
                        )));
                    }
                    prev_delim = true;
                }
                b']' | b'}' => {
                    flow_depth = flow_depth.saturating_sub(1);
                    prev_delim = false;
                }
                b'&' if prev_delim
                    && bytes.get(i + 1).is_some_and(|c| {
                        !c.is_ascii_whitespace() && !matches!(c, b',' | b']' | b'}')
                    }) =>
                {
                    anchors += 1;
                    if anchors > MAX_CARDIGANN_YAML_ANCHORS {
                        return Err(MonarrError::Policy(format!(
                            "Cardigann YAML anchor count exceeds limit of {MAX_CARDIGANN_YAML_ANCHORS}"
                        )));
                    }
                    prev_delim = false;
                }
                b'*' if prev_delim
                    && bytes.get(i + 1).is_some_and(|c| {
                        !c.is_ascii_whitespace() && !matches!(c, b',' | b']' | b'}')
                    }) =>
                {
                    aliases += 1;
                    if aliases > MAX_CARDIGANN_YAML_ALIASES {
                        return Err(MonarrError::Policy(format!(
                            "Cardigann YAML alias count exceeds limit of {MAX_CARDIGANN_YAML_ALIASES}"
                        )));
                    }
                    prev_delim = false;
                }
                b'|' | b'>' if flow_depth == 0 && prev_delim => {
                    // Enter YAML block scalar (`|`, `|-`, `|+`, `>`, `>-`, `>+`).
                    let tail = rest[i + 1..].trim();
                    let is_header = tail.is_empty()
                        || tail.starts_with('#')
                        || matches!(tail.as_bytes().first(), Some(b'-' | b'+' | b'1'..=b'9'));
                    if is_header {
                        block_scalar_indent = Some(leading_spaces);
                        break;
                    }
                    prev_delim = false;
                }
                b' ' | b'\t' | b':' | b',' | b'-' => {
                    prev_delim = true;
                }
                _ => {
                    prev_delim = false;
                }
            }
            i += 1;
        }
    }
    Ok(())
}

/// Parse a Cardigann YAML definition enforcing 256 KiB size, pre-parse anchor/alias/nesting
/// guards, post-parse depth-16 check, and BTN prohibition.
pub fn parse_cardigann_yaml(yaml_str: &str) -> Result<CardigannDefinition> {
    validate_cardigann_yaml_preparse(yaml_str)?;
    let raw_val: serde_yaml_ng::Value = serde_yaml_ng::from_str(yaml_str)
        .map_err(|e| MonarrError::Config(format!("invalid Cardigann YAML: {e}")))?;
    if yaml_depth(&raw_val, 0) > MAX_CARDIGANN_YAML_DEPTH {
        return Err(MonarrError::Policy(format!(
            "Cardigann YAML nesting exceeds depth {MAX_CARDIGANN_YAML_DEPTH}"
        )));
    }
    let def: CardigannDefinition = serde_yaml_ng::from_value(raw_val)
        .map_err(|e| MonarrError::Config(format!("invalid Cardigann schema: {e}")))?;

    let targets_btn = crate::is_btn_name_word(&def.id)
        || crate::is_btn_name_word(&def.name)
        || def.links.iter().chain(def.legacylinks.iter()).any(|l| {
            let ll = l.to_ascii_lowercase();
            crate::is_btn_domain(l) || ll.contains("broadcasthe.net") || ll.contains("landof.tv")
        });
    if targets_btn {
        return Err(MonarrError::Policy(
            "Cardigann definitions targeting BTN are strictly forbidden (JSON-RPC only)".into(),
        ));
    }
    Ok(def)
}

// ---- Definition Registry + Sync ----

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CardigannDefinitionSummary {
    pub id: String,
    pub name: String,
    pub privacy: String,
    pub description: Option<String>,
    pub default_url: Option<String>,
    pub source: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CardigannSyncReport {
    pub loaded_count: usize,
    pub skipped_count: usize,
    pub errors: Vec<String>,
}

/// Thread-safe registry of built-in + custom synced Cardigann YAML definitions.
#[derive(Clone, Default)]
pub struct CardigannRegistry {
    defs: Arc<RwLock<HashMap<String, (CardigannDefinition, String)>>>,
}

impl CardigannRegistry {
    pub fn new() -> Self {
        let reg = Self::default();
        reg.load_builtins();
        reg
    }

    fn load_builtins(&self) {
        static BUILTINS: std::sync::OnceLock<HashMap<String, (CardigannDefinition, String)>> =
            std::sync::OnceLock::new();
        let cached = BUILTINS.get_or_init(|| {
            let mut map = HashMap::new();
            for yaml in BUILTIN_CARDIGANN_YAMLS {
                if let Ok(def) = parse_cardigann_yaml(yaml) {
                    map.insert(def.id.to_ascii_lowercase(), (def, "builtin".to_string()));
                }
            }
            map
        });
        let mut guard = self.defs.write().unwrap_or_else(|e| e.into_inner());
        guard.extend(cached.iter().map(|(k, v)| (k.clone(), v.clone())));
    }

    pub fn register_yaml(&self, yaml_str: &str, source: &str) -> Result<String> {
        let def = parse_cardigann_yaml(yaml_str)?;
        let id = def.id.to_ascii_lowercase();
        let mut guard = self.defs.write().unwrap_or_else(|e| e.into_inner());
        guard.insert(id.clone(), (def, source.to_string()));
        Ok(id)
    }

    pub fn get(&self, id: &str) -> Option<CardigannDefinition> {
        let guard = self.defs.read().unwrap_or_else(|e| e.into_inner());
        guard
            .get(&id.trim().to_ascii_lowercase())
            .map(|(d, _)| d.clone())
    }

    pub fn list(&self) -> Vec<CardigannDefinitionSummary> {
        let guard = self.defs.read().unwrap_or_else(|e| e.into_inner());
        let mut out: Vec<_> = guard
            .values()
            .map(|(d, src)| CardigannDefinitionSummary {
                id: d.id.clone(),
                name: d.name.clone(),
                privacy: d.privacy.clone().unwrap_or_else(|| "public".to_string()),
                description: d.description.clone(),
                default_url: d.links.first().cloned(),
                source: src.clone(),
            })
            .collect();
        out.sort_by(|a, b| a.id.cmp(&b.id));
        out
    }

    /// Load/sync custom Cardigann `.yml` / `.yaml` definitions from a local directory.
    pub fn sync_from_directory(&self, dir: &Path) -> Result<CardigannSyncReport> {
        let entries = std::fs::read_dir(dir).map_err(|e| {
            MonarrError::Config(format!("read cardigann dir '{}': {e}", dir.display()))
        })?;
        let mut loaded_count = 0usize;
        let mut skipped_count = 0usize;
        let mut errors = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            let ext = path
                .extension()
                .and_then(|e| e.to_str())
                .map(str::to_ascii_lowercase);
            if !matches!(ext.as_deref(), Some("yml" | "yaml")) {
                continue;
            }
            match std::fs::read_to_string(&path) {
                Ok(raw) => match self.register_yaml(&raw, "custom_dir") {
                    Ok(_) => loaded_count += 1,
                    Err(e) => {
                        skipped_count += 1;
                        errors.push(format!("{}: {e}", path.display()));
                    }
                },
                Err(e) => {
                    skipped_count += 1;
                    errors.push(format!("{}: {e}", path.display()));
                }
            }
        }
        Ok(CardigannSyncReport {
            loaded_count,
            skipped_count,
            errors,
        })
    }

    /// Sync raw YAML definition strings (e.g. fetched from a remote definition index or custom store).
    pub fn sync_cardigann_definitions(&self, definitions: &[(&str, &str)]) -> CardigannSyncReport {
        let mut loaded_count = 0usize;
        let mut skipped_count = 0usize;
        let mut errors = Vec::new();
        for (source, yaml) in definitions {
            match self.register_yaml(yaml, source) {
                Ok(_) => loaded_count += 1,
                Err(e) => {
                    skipped_count += 1;
                    errors.push(e.to_string());
                }
            }
        }
        CardigannSyncReport {
            loaded_count,
            skipped_count,
            errors,
        }
    }
}

const BUILTIN_CARDIGANN_YAMLS: &[&str] = &[
    r#"
id: yts-api
name: YTS (Cardigann JSON)
description: Built-in YTS JSON API definition
type: public
links:
  - https://yts.mx/
caps:
  categorymappings:
    - { id: movies, cat: Movies, desc: Movies }
search:
  paths:
    - path: api/v2/list_movies.json
      response:
        type: json
  inputs:
    query_term: "{{ .Keywords }}"
    limit: 50
  rows:
    selector: data.movies
  fields:
    title:
      selector: title_long
    details:
      selector: url
    download:
      selector: torrents[0].url
    size:
      selector: torrents[0].size_bytes
    seeders:
      selector: torrents[0].seeds
    leechers:
      selector: torrents[0].peers
    infohash:
      selector: torrents[0].hash
    imdbid:
      selector: imdb_code
    category:
      text: movies
"#,
    r#"
id: eztv-rss
name: EZTV (Cardigann XML)
description: Built-in EZTV RSS/XML definition
type: public
links:
  - https://eztvx.to/
caps:
  categorymappings:
    - { id: tv, cat: TV, desc: TV }
search:
  paths:
    - path: ezrss.xml
      response:
        type: xml
  rows:
    selector: item
  fields:
    title:
      selector: title
    download:
      selector: enclosure
      attribute: url
    size:
      selector: contentLength
    date:
      selector: pubDate
    category:
      text: tv
"#,
];

// ---- Category Mapping ----

fn parse_newznab_cat_label(cat: &str) -> Vec<u32> {
    let trimmed = cat.trim();
    if let Ok(id) = trimmed.parse::<u32>() {
        return vec![id];
    }
    crate::categories::standard_newznab_categories()
        .iter()
        .filter_map(|(id, label)| label.eq_ignore_ascii_case(trimmed).then_some(*id))
        .collect()
}

pub fn map_newznab_to_cardigann_ids(def: &CardigannDefinition, cats: &[u32]) -> Vec<String> {
    let mut out = Vec::new();
    for mapping in &def.caps.categorymappings {
        let mapped_newznab = parse_newznab_cat_label(&mapping.cat);
        let matches = if cats.is_empty() {
            mapping.default.unwrap_or(false)
        } else {
            cats.iter().any(|&c| {
                mapped_newznab.iter().any(|&mc| {
                    mc == c
                        || (c % 1000 == 0 && mc / 1000 == c / 1000)
                        || (mc % 1000 == 0 && c / 1000 == mc / 1000)
                })
            })
        };
        if matches && !out.contains(&mapping.id) {
            out.push(mapping.id.clone());
        }
    }
    out
}

pub fn map_cardigann_id_to_newznab(def: &CardigannDefinition, tracker_cat_id: &str) -> Vec<u32> {
    let target = tracker_cat_id.trim();
    for m in &def.caps.categorymappings {
        if m.id.eq_ignore_ascii_case(target) {
            return parse_newznab_cat_label(&m.cat);
        }
    }
    parse_newznab_cat_label(target)
}

// ---- Template Rendering ----

#[derive(Debug, Clone, Default)]
pub struct TemplateContext {
    pub keywords: String,
    pub imdb_id: String,
    pub imdb_short: String,
    pub tmdb_id: String,
    pub tvdb_id: String,
    pub season: String,
    pub ep: String,
    pub categories: Vec<String>,
    pub config: BTreeMap<String, String>,
    pub result: BTreeMap<String, String>,
}

impl TemplateContext {
    pub fn from_query(def: &CardigannDefinition, cfg: &IndexerConfig, query: &SearchQuery) -> Self {
        let mut config_map = cfg.extra_params.clone();
        if let Some(k) = &cfg.api_key {
            config_map.insert("apikey".to_string(), k.expose_secret().to_string());
        }
        if let Some(u) = &cfg.api_user {
            config_map.insert("username".to_string(), u.expose_secret().to_string());
        }
        if let Some(p) = &cfg.passkey {
            config_map.insert("passkey".to_string(), p.expose_secret().to_string());
        }
        if let Some(c) = &cfg.cookie {
            config_map.insert("cookie".to_string(), c.expose_secret().to_string());
        }

        let imdb_full = query
            .imdb_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| {
                if s.starts_with("tt") {
                    s.to_string()
                } else {
                    format!("tt{s}")
                }
            })
            .unwrap_or_default();
        let imdb_short = imdb_full.trim_start_matches("tt").to_string();

        let eff_cats = if !query.categories.is_empty() {
            &query.categories
        } else {
            &cfg.categories
        };
        let categories = map_newznab_to_cardigann_ids(def, eff_cats);

        let mut keywords = query
            .text
            .as_deref()
            .map(str::trim)
            .unwrap_or_default()
            .to_string();
        if !def.search.keywordsfilters.is_empty() {
            keywords = apply_filters(&keywords, &def.search.keywordsfilters, &Self::default());
        }

        Self {
            keywords,
            imdb_id: imdb_full,
            imdb_short,
            tmdb_id: query.tmdb_id.map(|v| v.to_string()).unwrap_or_default(),
            tvdb_id: query.tvdb_id.map(|v| v.to_string()).unwrap_or_default(),
            season: query.season.map(|v| v.to_string()).unwrap_or_default(),
            ep: query.episode.map(|v| v.to_string()).unwrap_or_default(),
            categories,
            config: config_map,
            result: BTreeMap::new(),
        }
    }

    fn lookup_var(&self, expr: &str) -> String {
        let e = expr.trim();
        match e {
            ".Keywords" => self.keywords.clone(),
            ".Query.Q" | ".Query.Keywords" => self.keywords.clone(),
            ".Query.IMDBID" => self.imdb_id.clone(),
            ".Query.IMDBIDShort" => self.imdb_short.clone(),
            ".Query.TMDBID" => self.tmdb_id.clone(),
            ".Query.TVDBID" => self.tvdb_id.clone(),
            ".Query.Season" => self.season.clone(),
            ".Query.Ep" => self.ep.clone(),
            ".Categories" => self.categories.join(","),
            ".Today.Year" => Utc::now().format("%Y").to_string(),
            _ if e.starts_with(".Config.") => self
                .config
                .get(e.trim_start_matches(".Config."))
                .cloned()
                .unwrap_or_default(),
            _ if e.starts_with(".Result.") => self
                .result
                .get(e.trim_start_matches(".Result."))
                .cloned()
                .unwrap_or_default(),
            _ => String::new(),
        }
    }
}

/// Expand lightweight Go-style Cardigann template expressions (`{{ .Keywords }}`, `{{ if ... }}`).
pub fn render_template(tmpl: &str, ctx: &TemplateContext) -> String {
    let mut out = String::with_capacity(tmpl.len());
    let mut rest = tmpl;

    while let Some(start) = rest.find("{{") {
        out.push_str(&rest[..start]);
        let after_open = &rest[start + 2..];
        let Some(end) = after_open.find("}}") else {
            out.push_str(&rest[start..]);
            return out;
        };
        let expr = after_open[..end].trim();
        rest = &after_open[end + 2..];

        if let Some(cond_var) = expr.strip_prefix("if ") {
            let Some((then_part, else_part, rest_after)) = split_nested_if_block(rest) else {
                continue;
            };
            rest = rest_after;
            let truthy = !ctx.lookup_var(cond_var.trim()).is_empty();
            out.push_str(&render_template(
                if truthy { then_part } else { else_part },
                ctx,
            ));
        } else if let Some(join_args) = expr.strip_prefix("join ") {
            let parts: Vec<&str> = join_args.split_whitespace().collect();
            if parts.len() >= 2 && parts[0].trim() == ".Categories" {
                let sep = parts[1].trim().trim_matches('"');
                out.push_str(&ctx.categories.join(sep));
            }
        } else {
            out.push_str(&ctx.lookup_var(expr));
        }
    }
    out.push_str(rest);
    out
}

/// Split the body after `{{ if ... }}` into `(then_part, else_part, remaining)`
/// while honoring arbitrarily nested `{{ if ... }} ... {{ else }} ... {{ end }}` blocks.
fn split_nested_if_block(input: &str) -> Option<(&str, &str, &str)> {
    let mut depth: usize = 1;
    let mut else_pos: Option<(usize, usize)> = None;
    let mut scan = 0usize;
    while let Some(rel_open) = input[scan..].find("{{") {
        let open = scan + rel_open;
        let after_open = open + 2;
        let rel_close = input[after_open..].find("}}")?;
        let close = after_open + rel_close;
        let tag = input[after_open..close].trim();
        let next = close + 2;
        if tag.starts_with("if ") {
            depth += 1;
        } else if tag == "end" {
            depth -= 1;
            if depth == 0 {
                let (then_part, else_part) = match else_pos {
                    Some((es, ee)) => (&input[..es], &input[ee..open]),
                    None => (&input[..open], ""),
                };
                return Some((then_part, else_part, &input[next..]));
            }
        } else if tag == "else" && depth == 1 && else_pos.is_none() {
            else_pos = Some((open, next));
        }
        scan = next;
    }
    None
}

fn percent_decode_lossy(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                let hex_val = |b: u8| -> Option<u8> {
                    match b {
                        b'0'..=b'9' => Some(b - b'0'),
                        b'a'..=b'f' => Some(b - b'a' + 10),
                        b'A'..=b'F' => Some(b - b'A' + 10),
                        _ => None,
                    }
                };
                if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                    out.push((hi << 4) | lo);
                    i += 3;
                } else {
                    out.push(bytes[i]);
                    i += 1;
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

// ---- Field Filters ----

pub fn apply_filters(input: &str, filters: &[CardigannFilter], ctx: &TemplateContext) -> String {
    let mut val = input.to_string();
    for f in filters {
        let args = f
            .args
            .as_ref()
            .map(CardigannFilterArgs::as_strings)
            .unwrap_or_default()
            .into_iter()
            .map(|a| render_template(&a, ctx))
            .collect::<Vec<_>>();
        match f.name.to_ascii_lowercase().as_str() {
            "re_replace" => {
                if args.len() >= 2 {
                    if let Some(re) = compile_bounded_cardigann_regex(&args[0]) {
                        val = bounded_regex_replace_all(&re, &val, args[1].as_str());
                    }
                }
            }
            "replace" => {
                if args.len() >= 2 {
                    val = val.replace(&args[0], &args[1]);
                }
            }
            "prepend" => {
                if let Some(prefix) = args.first() {
                    val = format!("{prefix}{val}");
                }
            }
            "append" => {
                if let Some(suffix) = args.first() {
                    val = format!("{val}{suffix}");
                }
            }
            "trim" => {
                val = if let Some(chars) = args.first() {
                    let pat: Vec<char> = chars.chars().collect();
                    val.trim_matches(pat.as_slice()).to_string()
                } else {
                    val.trim().to_string()
                };
            }
            "lowercase" | "tolower" => val = val.to_ascii_lowercase(),
            "uppercase" | "toupper" => val = val.to_ascii_uppercase(),
            "urldecode" => {
                val = percent_decode_lossy(&val);
            }
            "urlencode" => {
                val = url::form_urlencoded::byte_serialize(val.as_bytes()).collect();
            }
            "querystring" => {
                if let Some(param) = args.first() {
                    let parsed = Url::parse(&val).or_else(|_| {
                        Url::parse(&format!(
                            "https://placeholder.local/{}",
                            val.trim_start_matches('/')
                        ))
                    });
                    if let Ok(u) = parsed {
                        val = u
                            .query_pairs()
                            .find(|(k, _)| k == param)
                            .map(|(_, v)| v.into_owned())
                            .unwrap_or_default();
                    }
                }
            }
            "split" => {
                if args.len() >= 2 {
                    let sep = &args[0];
                    if let Ok(idx) = args[1].parse::<isize>() {
                        let parts: Vec<&str> = val.split(sep.as_str()).collect();
                        let resolved = if idx < 0 {
                            parts.len().checked_sub(idx.unsigned_abs())
                        } else {
                            Some(idx as usize)
                        };
                        val = resolved
                            .and_then(|i| parts.get(i))
                            .copied()
                            .unwrap_or_default()
                            .to_string();
                    }
                }
            }
            "regexp" => {
                if let Some(pat) = args.first() {
                    if let Some(re) = compile_bounded_cardigann_regex(pat) {
                        match re.captures(&val) {
                            Ok(Some(caps)) => {
                                val = caps
                                    .get(1)
                                    .or_else(|| caps.get(0))
                                    .map(|m| m.as_str().to_string())
                                    .unwrap_or_default();
                            }
                            Ok(None) => {
                                val.clear();
                            }
                            Err(fancy_regex::Error::RuntimeError(
                                fancy_regex::RuntimeError::BacktrackLimitExceeded,
                            )) => {
                                CARDIGANN_REGEX_BACKTRACK_EXCEEDED
                                    .fetch_add(1, AtomicOrdering::Relaxed);
                                tracing::warn!(
                                    backtrack_limit = MAX_CARDIGANN_REGEX_BACKTRACK_LIMIT,
                                    pattern = pat.as_str(),
                                    "monarr-indexers/cardigann: fancy_regex regexp exceeded backtrack_limit"
                                );
                                val.clear();
                            }
                            Err(_) => {
                                val.clear();
                            }
                        }
                    }
                }
            }
            "dateparse" => {
                let fmt = args.first().map(String::as_str);
                if let Some(dt) = parse_cardigann_date(&val, fmt) {
                    val = dt.to_rfc3339();
                }
            }
            "size" => {
                if let Some(bytes) = parse_human_size(&val) {
                    val = bytes.to_string();
                }
            }
            _ => {}
        }
    }
    val
}

/// Tracker pages count in steps of 1024 even when they print `GB`, as Prowlarr assumes too.
pub fn parse_human_size(raw: &str) -> Option<u64> {
    let cleaned = raw.trim().replace(',', "");
    if cleaned.is_empty() {
        return None;
    }
    if let Ok(v) = cleaned.parse::<u64>() {
        return Some(v);
    }
    let mut num_end = 0usize;
    for (i, ch) in cleaned.char_indices() {
        if ch.is_ascii_digit() || ch == '.' {
            num_end = i + ch.len_utf8();
        } else {
            break;
        }
    }
    if num_end == 0 {
        return None;
    }
    let num: f64 = cleaned[..num_end].parse().ok()?;
    let unit = cleaned[num_end..].trim().to_ascii_lowercase();
    let mult: f64 = match unit.as_str() {
        "" | "b" | "bytes" => 1.0,
        "kb" | "kib" | "k" => 1024.0,
        "mb" | "mib" | "m" => 1024.0 * 1024.0,
        "gb" | "gib" | "g" => 1024.0 * 1024.0 * 1024.0,
        "tb" | "tib" | "t" => 1024.0 * 1024.0 * 1024.0 * 1024.0,
        _ => return None,
    };
    Some((num * mult).max(0.0) as u64)
}

pub fn parse_cardigann_date(raw: &str, custom_fmt: Option<&str>) -> Option<DateTime<Utc>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
        return Some(dt.with_timezone(&Utc));
    }
    if let Ok(dt) = DateTime::parse_from_rfc2822(trimmed) {
        return Some(dt.with_timezone(&Utc));
    }
    if let Some(fmt) = custom_fmt.filter(|s| !s.trim().is_empty()) {
        if let Ok(dt) = DateTime::parse_from_str(trimmed, fmt) {
            return Some(dt.with_timezone(&Utc));
        }
        if let Ok(ndt) = NaiveDateTime::parse_from_str(trimmed, fmt) {
            return Some(DateTime::<Utc>::from_naive_utc_and_offset(ndt, Utc));
        }
        if let Ok(nd) = NaiveDate::parse_from_str(trimmed, fmt) {
            if let Some(ndt) = nd.and_hms_opt(0, 0, 0) {
                return Some(DateTime::<Utc>::from_naive_utc_and_offset(ndt, Utc));
            }
        }
    }
    for fmt in [
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%d %H:%M",
        "%d.%m.%Y %H:%M:%S",
        "%d.%m.%Y %H:%M",
        "%d/%m/%Y %H:%M",
        "%b %d %Y %H:%M",
    ] {
        if let Ok(ndt) = NaiveDateTime::parse_from_str(trimmed, fmt) {
            return Some(DateTime::<Utc>::from_naive_utc_and_offset(ndt, Utc));
        }
    }
    if let Ok(nd) = NaiveDate::parse_from_str(trimmed, "%Y-%m-%d") {
        if let Some(ndt) = nd.and_hms_opt(0, 0, 0) {
            return Some(DateTime::<Utc>::from_naive_utc_and_offset(ndt, Utc));
        }
    }

    let low = trimmed.to_ascii_lowercase();
    if low == "just now" || low == "now" {
        return Some(Utc::now());
    }
    parse_age(&low).and_then(|age| Utc::now().checked_sub_signed(age))
}

/// An age such as `3 days ago` or `5 hours, 3 mins`.
fn parse_age(text: &str) -> Option<ChronoDuration> {
    let mut words = text
        .split(|c: char| c.is_whitespace() || c == ',')
        .filter(|w| !w.is_empty());
    let mut secs = None;
    while let Some(num) = words.next().and_then(|w| w.parse::<f64>().ok()) {
        let unit = words.next()?;
        let unit_secs = [
            ("sec", 1.0),
            ("min", 60.0),
            ("hour", 3_600.0),
            ("hr", 3_600.0),
            ("day", 86_400.0),
            ("week", 604_800.0),
            ("month", 2_592_000.0),
            ("year", 31_536_000.0),
        ]
        .into_iter()
        .find_map(|(name, secs)| unit.starts_with(name).then_some(secs))?;
        if num < 0.0 {
            return None;
        }
        secs = Some(secs.unwrap_or(0.0) + num * unit_secs);
    }
    // The numbers are remote page text: an absurd age is no date, never a panic.
    ChronoDuration::try_seconds(secs? as i64)
}

// ---- Lightweight Pure-Rust HTML DOM & CSS Selector Engine ----

const MAX_DOM_DEPTH: usize = 128;
const MAX_DOM_NODES: usize = 100_000;

#[derive(Debug, Clone)]
struct HtmlNode {
    tag: String,
    attrs: BTreeMap<String, String>,
    text: String,
    children: Vec<HtmlNode>,
}

impl Drop for HtmlNode {
    fn drop(&mut self) {
        if self.children.is_empty() {
            return;
        }
        let mut stack = std::mem::take(&mut self.children);
        while let Some(mut node) = stack.pop() {
            if !node.children.is_empty() {
                stack.append(&mut node.children);
            }
        }
    }
}

impl HtmlNode {
    fn id_attr(&self) -> Option<&str> {
        self.attrs.get("id").map(String::as_str)
    }

    fn has_class(&self, cls: &str) -> bool {
        self.attrs
            .get("class")
            .is_some_and(|c| c.split_whitespace().any(|tok| tok == cls))
    }

    fn text_content(&self) -> String {
        let mut out = String::new();
        self.collect_text(&mut out);
        decode_html_entities(out.trim())
    }

    fn collect_text(&self, buf: &mut String) {
        let mut stack = vec![self];
        while let Some(node) = stack.pop() {
            if !node.text.trim().is_empty() {
                if !buf.is_empty() && !buf.ends_with(' ') {
                    buf.push(' ');
                }
                buf.push_str(node.text.trim());
            }
            for child in node.children.iter().rev() {
                stack.push(child);
            }
        }
    }
}

/// Decode numeric entities and the common named ones, each once. Others stay as they are.
fn decode_html_entities(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        let decoded = rest.find(';').filter(|end| *end <= 10).and_then(|end| {
            let ch = match &rest[1..end] {
                "amp" => '&',
                "lt" => '<',
                "gt" => '>',
                "quot" => '"',
                "apos" => '\'',
                "nbsp" => ' ',
                "ndash" => '\u{2013}',
                "mdash" => '\u{2014}',
                name => {
                    let code = name.strip_prefix('#')?;
                    let code = match code.strip_prefix(['x', 'X']) {
                        Some(hex) => u32::from_str_radix(hex, 16),
                        None => code.parse(),
                    };
                    match char::from_u32(code.ok()?)? {
                        '\u{a0}' => ' ',
                        c => c,
                    }
                }
            };
            Some((ch, end + 1))
        });
        let (ch, len) = decoded.unwrap_or(('&', 1));
        out.push(ch);
        rest = &rest[len..];
    }
    out.push_str(rest);
    out
}

fn is_void_html_tag(tag: &str) -> bool {
    matches!(
        tag,
        "area"
            | "base"
            | "br"
            | "col"
            | "embed"
            | "hr"
            | "img"
            | "input"
            | "link"
            | "meta"
            | "param"
            | "source"
            | "track"
            | "wbr"
    )
}

fn parse_html_attrs(raw: &str) -> (BTreeMap<String, String>, bool) {
    let mut attrs = BTreeMap::new();
    let trimmed = raw.trim();
    let self_closing = trimmed.ends_with('/');
    let body = trimmed.trim_end_matches('/').trim();
    let bytes = body.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let name_start = i;
        while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'=' {
            i += 1;
        }
        let name = body[name_start..i].to_ascii_lowercase();
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i < bytes.len() && bytes[i] == b'=' {
            i += 1;
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            let val = if i < bytes.len() && (bytes[i] == b'"' || bytes[i] == b'\'') {
                let q = bytes[i];
                i += 1;
                let v_start = i;
                while i < bytes.len() && bytes[i] != q {
                    i += 1;
                }
                let v = &body[v_start..i];
                if i < bytes.len() {
                    i += 1;
                }
                decode_html_entities(v)
            } else {
                let v_start = i;
                while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
                    i += 1;
                }
                decode_html_entities(&body[v_start..i])
            };
            if !name.is_empty() {
                attrs.insert(name, val);
            }
        } else if !name.is_empty() {
            attrs.insert(name, String::new());
        }
    }
    (attrs, self_closing)
}

/// Where a tag ends. A `>` inside a quoted attribute, such as a tooltip with markup, does not end it.
fn html_tag_end(tag: &str) -> Option<usize> {
    let mut quote = None;
    let mut last = ' ';
    for (i, c) in tag.char_indices() {
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => continue,
            None if c == '>' => return Some(i),
            None if last == '=' && matches!(c, '"' | '\'') => quote = Some(c),
            None => {}
        }
        if !c.is_whitespace() {
            last = c;
        }
    }
    // A quote that never closes.
    tag.find('>')
}

/// What follows the end tag of a script or style element. A `<` inside one starts no tag.
fn after_raw_text<'a>(rest: &'a str, tag: &str) -> &'a str {
    let mut from = 0;
    while let Some(at) = rest[from..].find("</") {
        let name = from + at + 2;
        if rest
            .get(name..name + tag.len())
            .is_some_and(|n| n.eq_ignore_ascii_case(tag))
        {
            return rest[name..]
                .find('>')
                .map_or("", |gt| &rest[name + gt + 1..]);
        }
        from = name;
    }
    ""
}

fn parse_html_tree_checked(html: &str, indexer_id: &str) -> Result<HtmlNode> {
    let mut stack = vec![HtmlNode {
        tag: "root".to_string(),
        attrs: BTreeMap::new(),
        text: String::new(),
        children: Vec::new(),
    }];
    let mut node_count: usize = 1;

    let mut rest = html;
    while let Some(lt) = rest.find('<') {
        let text_chunk = &rest[..lt];
        if !text_chunk.trim().is_empty() {
            if let Some(top) = stack.last_mut() {
                if !top.text.is_empty() {
                    top.text.push(' ');
                }
                top.text.push_str(text_chunk.trim());
            }
        }
        rest = &rest[lt + 1..];

        if rest.starts_with("!--") {
            if let Some(end_c) = rest.find("-->") {
                rest = &rest[end_c + 3..];
                continue;
            }
            break;
        }
        if rest.starts_with('!') || rest.starts_with('?') {
            if let Some(gt) = rest.find('>') {
                rest = &rest[gt + 1..];
                continue;
            }
            break;
        }
        let Some(gt) = html_tag_end(rest) else {
            break;
        };
        let tag_inner = &rest[..gt];
        rest = &rest[gt + 1..];

        let trimmed = tag_inner.trim();
        if let Some(close_name) = trimmed.strip_prefix('/') {
            let tag = close_name.trim().to_ascii_lowercase();
            if let Some(pos) = stack.iter().rposition(|n| n.tag == tag) {
                if pos > 0 {
                    while stack.len() > pos {
                        let Some(finished) = stack.pop() else {
                            break;
                        };
                        if let Some(parent) = stack.last_mut() {
                            parent.children.push(finished);
                        }
                    }
                }
            }
        } else {
            let mut split_idx = trimmed.len();
            for (idx, ch) in trimmed.char_indices() {
                if ch.is_ascii_whitespace() || ch == '/' {
                    split_idx = idx;
                    break;
                }
            }
            let tag = trimmed[..split_idx].to_ascii_lowercase();
            if tag.is_empty() {
                continue;
            }
            if node_count >= MAX_DOM_NODES {
                return Err(MonarrError::Indexer {
                    indexer: indexer_id.to_string(),
                    message: format!("HTML DOM node count exceeds limit ({MAX_DOM_NODES})"),
                });
            }
            let (attrs, self_closing) = parse_html_attrs(&trimmed[split_idx..]);
            let node = HtmlNode {
                tag: tag.clone(),
                attrs,
                text: String::new(),
                children: Vec::new(),
            };
            node_count += 1;
            let raw_text = matches!(tag.as_str(), "script" | "style");
            if raw_text && !self_closing {
                rest = after_raw_text(rest, &tag);
            }
            if self_closing || raw_text || is_void_html_tag(&tag) {
                if let Some(parent) = stack.last_mut() {
                    parent.children.push(node);
                }
            } else {
                if stack.len() >= MAX_DOM_DEPTH {
                    return Err(MonarrError::Indexer {
                        indexer: indexer_id.to_string(),
                        message: format!("HTML DOM nesting depth exceeds limit ({MAX_DOM_DEPTH})"),
                    });
                }
                stack.push(node);
            }
        }
    }
    if !rest.trim().is_empty() {
        if let Some(top) = stack.last_mut() {
            if !top.text.is_empty() {
                top.text.push(' ');
            }
            top.text.push_str(rest.trim());
        }
    }
    while stack.len() > 1 {
        let Some(finished) = stack.pop() else {
            break;
        };
        if let Some(parent) = stack.last_mut() {
            parent.children.push(finished);
        }
    }
    Ok(stack.pop().unwrap_or_else(|| HtmlNode {
        tag: "root".to_string(),
        attrs: BTreeMap::new(),
        text: String::new(),
        children: Vec::new(),
    }))
}

#[allow(dead_code)]
fn parse_html_tree(html: &str) -> HtmlNode {
    parse_html_tree_checked(html, "cardigann").unwrap_or_else(|_| HtmlNode {
        tag: "root".to_string(),
        attrs: BTreeMap::new(),
        text: String::new(),
        children: Vec::new(),
    })
}

#[derive(Debug, Clone)]
struct SimpleSelector {
    tag: Option<String>,
    id: Option<String>,
    classes: Vec<String>,
    attrs: Vec<AttrMatch>,
    nth_child: Option<usize>,
    first_child: bool,
    last_child: bool,
    contains: Option<String>,
}

#[derive(Debug, Clone)]
struct AttrMatch {
    name: String,
    op: Option<String>,
    val: Option<String>,
}

fn parse_simple_selector(raw: &str) -> SimpleSelector {
    let mut sel = SimpleSelector {
        tag: None,
        id: None,
        classes: Vec::new(),
        attrs: Vec::new(),
        nth_child: None,
        first_child: false,
        last_child: false,
        contains: None,
    };
    let s = raw.trim();
    let chars: Vec<char> = s.chars().collect();
    let mut i = 0;

    let read_ident = |i: &mut usize| -> String {
        let start = *i;
        while *i < chars.len() && !matches!(chars[*i], '.' | '#' | '[' | ':' | ' ' | '>') {
            *i += 1;
        }
        chars[start..*i].iter().collect()
    };

    if i < chars.len() && !matches!(chars[i], '.' | '#' | '[' | ':') {
        let t = read_ident(&mut i).to_ascii_lowercase();
        if !t.is_empty() && t != "*" {
            sel.tag = Some(t);
        }
    }

    while i < chars.len() {
        match chars[i] {
            '#' => {
                i += 1;
                let id = read_ident(&mut i);
                if !id.is_empty() {
                    sel.id = Some(id);
                }
            }
            '.' => {
                i += 1;
                let cls = read_ident(&mut i);
                if !cls.is_empty() {
                    sel.classes.push(cls);
                }
            }
            '[' => {
                i += 1;
                let start = i;
                while i < chars.len() && chars[i] != ']' {
                    i += 1;
                }
                let inner: String = chars[start..i].iter().collect();
                if i < chars.len() {
                    i += 1;
                }
                if let Some((left, right)) = inner.split_once('=') {
                    let op = ["*=", "^=", "$="]
                        .iter()
                        .find_map(|prefix_op| {
                            let ch = prefix_op.chars().next()?;
                            left.ends_with(ch).then_some((*prefix_op).to_string())
                        })
                        .unwrap_or_else(|| "=".to_string());
                    let name = left
                        .trim_end_matches(['*', '^', '$'])
                        .trim()
                        .to_ascii_lowercase();
                    let val = right.trim().trim_matches(['"', '\'']).to_string();
                    sel.attrs.push(AttrMatch {
                        name,
                        op: Some(op),
                        val: Some(val),
                    });
                } else {
                    sel.attrs.push(AttrMatch {
                        name: inner.trim().to_ascii_lowercase(),
                        op: None,
                        val: None,
                    });
                }
            }
            ':' => {
                i += 1;
                let start = i;
                while i < chars.len() && !matches!(chars[i], '.' | '#' | '[' | ':') {
                    if chars[i] == '(' {
                        while i < chars.len() && chars[i] != ')' {
                            i += 1;
                        }
                    } else {
                        i += 1;
                    }
                }
                let pseudo: String = chars[start..i].iter().collect();
                if pseudo == "first-child" {
                    sel.first_child = true;
                } else if pseudo == "last-child" {
                    sel.last_child = true;
                } else if let Some(rest) = pseudo.strip_prefix("nth-child(") {
                    if let Ok(n) = rest.trim_end_matches(')').trim().parse::<usize>() {
                        sel.nth_child = Some(n);
                    }
                } else if let Some(rest) = pseudo.strip_prefix("contains(") {
                    let inner = rest
                        .trim_end_matches(')')
                        .trim()
                        .trim_matches(['"', '\''])
                        .to_string();
                    sel.contains = Some(inner);
                }
            }
            _ => {
                i += 1;
            }
        }
    }
    sel
}

fn matches_simple(
    node: &HtmlNode,
    sel: &SimpleSelector,
    child_idx: usize,
    sibling_count: usize,
) -> bool {
    if let Some(ref tag) = sel.tag {
        if &node.tag != tag {
            return false;
        }
    }
    if let Some(ref id) = sel.id {
        if node.id_attr() != Some(id.as_str()) {
            return false;
        }
    }
    for cls in &sel.classes {
        if !node.has_class(cls) {
            return false;
        }
    }
    for attr in &sel.attrs {
        let Some(actual) = node.attrs.get(&attr.name) else {
            return false;
        };
        if let (Some(op), Some(expected)) = (&attr.op, &attr.val) {
            let matched = match op.as_str() {
                "=" => actual == expected,
                "*=" => actual.contains(expected.as_str()),
                "^=" => actual.starts_with(expected.as_str()),
                "$=" => actual.ends_with(expected.as_str()),
                _ => false,
            };
            if !matched {
                return false;
            }
        }
    }
    if sel.first_child && child_idx != 0 {
        return false;
    }
    if sel.last_child && child_idx + 1 != sibling_count {
        return false;
    }
    if let Some(nth) = sel.nth_child {
        if child_idx + 1 != nth {
            return false;
        }
    }
    if let Some(ref sub) = sel.contains {
        if !node
            .text_content()
            .to_ascii_lowercase()
            .contains(&sub.to_ascii_lowercase())
        {
            return false;
        }
    }
    true
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Combinator {
    Descendant,
    Child,
}

fn split_selector_respecting_quotes(raw: &str, delim: char) -> Vec<String> {
    let mut parts = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut paren_depth: usize = 0;
    let mut bracket_depth: usize = 0;
    let mut escaped = false;
    for ch in raw.chars() {
        if escaped {
            cur.push(ch);
            escaped = false;
            continue;
        }
        if ch == '\\' && quote.is_some() {
            cur.push(ch);
            escaped = true;
            continue;
        }
        if let Some(q) = quote {
            cur.push(ch);
            if ch == q {
                quote = None;
            }
            continue;
        }
        match ch {
            '"' | '\'' => {
                quote = Some(ch);
                cur.push(ch);
            }
            '(' => {
                paren_depth += 1;
                cur.push(ch);
            }
            ')' => {
                paren_depth = paren_depth.saturating_sub(1);
                cur.push(ch);
            }
            '[' => {
                bracket_depth += 1;
                cur.push(ch);
            }
            ']' => {
                bracket_depth = bracket_depth.saturating_sub(1);
                cur.push(ch);
            }
            c if c == delim && paren_depth == 0 && bracket_depth == 0 => {
                let t = cur.trim().to_string();
                if !t.is_empty() {
                    parts.push(t);
                }
                cur.clear();
            }
            _ => cur.push(ch),
        }
    }
    let t = cur.trim().to_string();
    if !t.is_empty() {
        parts.push(t);
    }
    parts
}

fn parse_selector_chain(raw: &str) -> Vec<(Option<Combinator>, SimpleSelector)> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut paren_depth: usize = 0;
    let mut bracket_depth: usize = 0;
    let mut escaped = false;
    for ch in raw.chars() {
        if escaped {
            cur.push(ch);
            escaped = false;
            continue;
        }
        if ch == '\\' && quote.is_some() {
            cur.push(ch);
            escaped = true;
            continue;
        }
        if let Some(q) = quote {
            cur.push(ch);
            if ch == q {
                quote = None;
            }
            continue;
        }
        match ch {
            '"' | '\'' => {
                quote = Some(ch);
                cur.push(ch);
            }
            '(' => {
                paren_depth += 1;
                cur.push(ch);
            }
            ')' => {
                paren_depth = paren_depth.saturating_sub(1);
                cur.push(ch);
            }
            '[' => {
                bracket_depth += 1;
                cur.push(ch);
            }
            ']' => {
                bracket_depth = bracket_depth.saturating_sub(1);
                cur.push(ch);
            }
            '>' if paren_depth == 0 && bracket_depth == 0 => {
                if !cur.trim().is_empty() {
                    tokens.push(cur.trim().to_string());
                    cur.clear();
                }
                tokens.push(">".to_string());
            }
            c if c.is_whitespace() && paren_depth == 0 && bracket_depth == 0 => {
                if !cur.trim().is_empty() {
                    tokens.push(cur.trim().to_string());
                    cur.clear();
                }
            }
            _ => cur.push(ch),
        }
    }
    if !cur.trim().is_empty() {
        tokens.push(cur.trim().to_string());
    }

    let mut chain = Vec::new();
    let mut next_comb: Option<Combinator> = None;
    for tok in tokens {
        if tok == ">" {
            next_comb = Some(Combinator::Child);
            continue;
        }
        let comb = if chain.is_empty() {
            None
        } else {
            Some(next_comb.unwrap_or(Combinator::Descendant))
        };
        chain.push((comb, parse_simple_selector(&tok)));
        next_comb = None;
    }
    chain
}

fn select_nodes<'a>(root: &'a HtmlNode, selector: &str) -> Vec<&'a HtmlNode> {
    let mut out = Vec::new();
    for part in split_selector_respecting_quotes(selector, ',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let chain = parse_selector_chain(part);
        if chain.is_empty() {
            continue;
        }
        let mut current: Vec<&'a HtmlNode> = vec![root];
        for (idx, (comb, simple)) in chain.iter().enumerate() {
            let mut next_matches = Vec::new();
            for base in current {
                if idx == 0 || *comb == Some(Combinator::Descendant) {
                    collect_descendant_matches(base, simple, &mut next_matches);
                } else {
                    let count = base.children.len();
                    for (ci, child) in base.children.iter().enumerate() {
                        if matches_simple(child, simple, ci, count) {
                            next_matches.push(child);
                        }
                    }
                }
            }
            current = next_matches;
        }
        out.extend(current);
    }
    out
}

fn collect_descendant_matches<'a>(
    node: &'a HtmlNode,
    sel: &SimpleSelector,
    out: &mut Vec<&'a HtmlNode>,
) {
    let mut stack = vec![node];
    while let Some(cur) = stack.pop() {
        let count = cur.children.len();
        for (ci, child) in cur.children.iter().enumerate() {
            if matches_simple(child, sel, ci, count) {
                out.push(child);
            }
        }
        for child in cur.children.iter().rev() {
            stack.push(child);
        }
    }
}

fn extract_html_field(row: &HtmlNode, spec: &CardigannFieldSpec, ctx: &TemplateContext) -> String {
    if let Some(ref fixed) = spec.text {
        return apply_filters(&render_template(fixed, ctx), &spec.filters, ctx);
    }
    let target = if let Some(ref sel) = spec.selector {
        let trimmed = sel.trim();
        if trimmed.is_empty() || trimmed == "." {
            Some(row)
        } else {
            select_nodes(row, trimmed).into_iter().next()
        }
    } else {
        Some(row)
    };
    let raw = match target {
        Some(node) => match spec
            .attribute
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(attr) => node
                .attrs
                .get(&attr.to_ascii_lowercase())
                .cloned()
                .unwrap_or_default(),
            None => node.text_content(),
        },
        None => spec.default.clone().unwrap_or_default(),
    };
    let resolved = if raw.is_empty() {
        spec.default.clone().unwrap_or_default()
    } else {
        raw
    };
    let filtered = apply_filters(&resolved, &spec.filters, ctx);
    // In a page the cases are selectors, such as `img[alt="Freeleech"]`. A plain value works too.
    let mapped = spec.case.iter().find(|(key, _)| {
        key == "*"
            || *key == filtered
            || target.is_some_and(|node| {
                matches!(parse_selector_chain(key).as_slice(), [(_, own)] if matches_simple(node, own, 0, 1))
                    || !select_nodes(node, key).is_empty()
            })
    });
    match mapped {
        Some((_, value)) => render_template(value, ctx),
        None => filtered,
    }
}

// ---- JSONPath Extractor ----

fn select_json_values<'a>(root: &'a Value, path: &str) -> Vec<&'a Value> {
    let cleaned = path.trim().trim_start_matches('$').trim_start_matches('.');
    if cleaned.is_empty() {
        return vec![root];
    }
    let mut current = vec![root];
    for seg in cleaned.split('.') {
        if seg.is_empty() {
            continue;
        }
        let mut next = Vec::new();
        // Support `torrents[0]` or `items[*]`
        if let Some(open) = seg.find('[') {
            let key = &seg[..open];
            let idx_part = seg[open + 1..].trim_end_matches(']');
            for val in current {
                let target = if key.is_empty() {
                    Some(val)
                } else {
                    val.get(key)
                };
                if let Some(t) = target {
                    if idx_part == "*" || idx_part.is_empty() {
                        if let Some(arr) = t.as_array() {
                            next.extend(arr.iter());
                        }
                    } else if let Ok(idx) = idx_part.parse::<usize>() {
                        if let Some(arr) = t.as_array() {
                            if let Some(elem) = arr.get(idx) {
                                next.push(elem);
                            }
                        }
                    }
                }
            }
        } else {
            for val in current {
                if let Some(child) = val.get(seg) {
                    next.push(child);
                }
            }
        }
        current = next;
    }
    current
}

fn extract_json_field(row: &Value, spec: &CardigannFieldSpec, ctx: &TemplateContext) -> String {
    if let Some(ref fixed) = spec.text {
        return apply_filters(&render_template(fixed, ctx), &spec.filters, ctx);
    }
    let raw = if let Some(ref sel) = spec.selector {
        select_json_values(row, sel)
            .into_iter()
            .next()
            .map(value_to_string)
            .unwrap_or_default()
    } else {
        value_to_string(row)
    };
    let resolved = if raw.is_empty() {
        spec.default.clone().unwrap_or_default()
    } else {
        raw
    };
    let filtered = apply_filters(&resolved, &spec.filters, ctx);
    let mapped = spec
        .case
        .iter()
        .find(|(key, _)| key == "*" || *key == filtered);
    match mapped {
        Some((_, value)) => render_template(value, ctx),
        None => filtered,
    }
}

// ---- XML Row Extractor ----

fn parse_xml_nodes_checked(xml: &str, indexer_id: &str) -> Result<Vec<HtmlNode>> {
    let mut reader = XmlReader::from_str(xml);
    let mut buf = Vec::new();
    let mut stack = vec![HtmlNode {
        tag: "root".to_string(),
        attrs: BTreeMap::new(),
        text: String::new(),
        children: Vec::new(),
    }];
    let mut node_count: usize = 1;

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(XmlEvent::DocType(_)) => {
                return Err(MonarrError::Indexer {
                    indexer: indexer_id.to_string(),
                    message: "DOCTYPE declarations are forbidden in Cardigann XML response".into(),
                });
            }
            Ok(XmlEvent::Start(ref e)) => {
                if node_count >= MAX_DOM_NODES {
                    return Err(MonarrError::Indexer {
                        indexer: indexer_id.to_string(),
                        message: format!("XML DOM node count exceeds limit ({MAX_DOM_NODES})"),
                    });
                }
                if stack.len() >= MAX_DOM_DEPTH {
                    return Err(MonarrError::Indexer {
                        indexer: indexer_id.to_string(),
                        message: format!("XML DOM nesting depth exceeds limit ({MAX_DOM_DEPTH})"),
                    });
                }
                let name = String::from_utf8_lossy(e.name().as_ref())
                    .rsplit(':')
                    .next()
                    .unwrap_or_default()
                    .to_ascii_lowercase();
                let mut attrs = BTreeMap::new();
                for attr in e.attributes().flatten() {
                    let k = String::from_utf8_lossy(attr.key.as_ref()).to_ascii_lowercase();
                    let v = crate::rss::attr_value(&attr);
                    attrs.insert(k, v);
                }
                node_count += 1;
                stack.push(HtmlNode {
                    tag: name,
                    attrs,
                    text: String::new(),
                    children: Vec::new(),
                });
            }
            Ok(XmlEvent::Empty(ref e)) => {
                if node_count >= MAX_DOM_NODES {
                    return Err(MonarrError::Indexer {
                        indexer: indexer_id.to_string(),
                        message: format!("XML DOM node count exceeds limit ({MAX_DOM_NODES})"),
                    });
                }
                let name = String::from_utf8_lossy(e.name().as_ref())
                    .rsplit(':')
                    .next()
                    .unwrap_or_default()
                    .to_ascii_lowercase();
                let mut attrs = BTreeMap::new();
                for attr in e.attributes().flatten() {
                    let k = String::from_utf8_lossy(attr.key.as_ref()).to_ascii_lowercase();
                    let v = crate::rss::attr_value(&attr);
                    attrs.insert(k, v);
                }
                node_count += 1;
                if let Some(parent) = stack.last_mut() {
                    parent.children.push(HtmlNode {
                        tag: name,
                        attrs,
                        text: String::new(),
                        children: Vec::new(),
                    });
                }
            }
            Ok(XmlEvent::Text(ref e)) => {
                if let Some(top) = stack.last_mut() {
                    top.text.push_str(&String::from_utf8_lossy(e.as_ref()));
                }
            }
            // Reading the text of the node decodes it.
            Ok(XmlEvent::GeneralRef(ref e)) => {
                if let Some(top) = stack.last_mut() {
                    top.text.push('&');
                    top.text.push_str(&String::from_utf8_lossy(e.as_ref()));
                    top.text.push(';');
                }
            }
            Ok(XmlEvent::CData(ref e)) => {
                if let Some(top) = stack.last_mut() {
                    top.text.push_str(&String::from_utf8_lossy(e.as_ref()));
                }
            }
            Ok(XmlEvent::End(_)) => {
                if stack.len() > 1 {
                    if let Some(node) = stack.pop() {
                        if let Some(parent) = stack.last_mut() {
                            parent.children.push(node);
                        }
                    }
                }
            }
            Ok(XmlEvent::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    Ok(stack
        .into_iter()
        .next()
        .map(|mut r| std::mem::take(&mut r.children))
        .unwrap_or_default())
}

#[allow(dead_code)]
fn parse_xml_nodes(xml: &str) -> Vec<HtmlNode> {
    parse_xml_nodes_checked(xml, "cardigann").unwrap_or_default()
}

// ---- Cardigann Execution & Adapter ----

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CardigannResponseFormat {
    Html,
    Json,
    Xml,
}

#[derive(Debug, Clone)]
pub struct CardigannExecutionOutput {
    pub candidates: Vec<ReleaseCandidate>,
    pub next_page_url: Option<String>,
}

/// Pure function executing a Cardigann definition's rows + fields extraction against a fetched body.
pub fn execute_cardigann_response(
    def: &CardigannDefinition,
    indexer_id: &str,
    indexer_name: &str,
    base_url: &str,
    format: CardigannResponseFormat,
    body: &str,
    ctx: &TemplateContext,
) -> Result<CardigannExecutionOutput> {
    let base = base_url.trim_end_matches('/');
    let resolve_url = |raw: &str| -> String {
        let trimmed = raw.trim();
        if trimmed.is_empty()
            || trimmed.starts_with("http://")
            || trimmed.starts_with("https://")
            || trimmed.starts_with("magnet:")
        {
            trimmed.to_string()
        } else if let Ok(base_parsed) = Url::parse(&format!("{base}/")) {
            base_parsed
                .join(trimmed)
                .map(|u| u.to_string())
                .unwrap_or_else(|_| trimmed.to_string())
        } else {
            trimmed.to_string()
        }
    };

    let mut candidates = Vec::new();
    let mut next_page_url = None;

    match format {
        CardigannResponseFormat::Json => {
            let val: Value = serde_json::from_str(body).map_err(|e| MonarrError::Indexer {
                indexer: indexer_id.to_string(),
                message: format!("Cardigann JSON parse failed: {e}"),
            })?;
            let row_vals = select_json_values(&val, &def.search.rows.selector);
            let mut rows = Vec::new();
            for rv in row_vals {
                if let Some(arr) = rv.as_array() {
                    rows.extend(arr.iter());
                } else {
                    rows.push(rv);
                }
            }
            for row in rows.into_iter().skip(def.search.rows.after.unwrap_or(0)) {
                let mut row_ctx = ctx.clone();
                let mut extracted = BTreeMap::new();
                for (name, field) in &def.search.fields {
                    let spec = field.as_spec();
                    let val_str = extract_json_field(row, &spec, &row_ctx);
                    row_ctx.result.insert(name.clone(), val_str.clone());
                    extracted.insert(name.clone(), val_str);
                }
                if let Some(cand) = build_candidate_from_fields(
                    def,
                    indexer_id,
                    indexer_name,
                    &extracted,
                    &resolve_url,
                ) {
                    candidates.push(cand);
                }
            }
            if let Some(ref next_spec) = def.search.rows.next {
                let n = extract_json_field(&val, next_spec, ctx);
                if !n.is_empty() {
                    next_page_url = Some(resolve_url(&n));
                }
            }
        }
        CardigannResponseFormat::Html | CardigannResponseFormat::Xml => {
            let root = if format == CardigannResponseFormat::Html {
                parse_html_tree_checked(body, indexer_id)?
            } else {
                HtmlNode {
                    tag: "root".to_string(),
                    attrs: BTreeMap::new(),
                    text: String::new(),
                    children: parse_xml_nodes_checked(body, indexer_id)?,
                }
            };
            let rows = select_nodes(&root, &def.search.rows.selector);
            for row in rows.into_iter().skip(def.search.rows.after.unwrap_or(0)) {
                let mut row_ctx = ctx.clone();
                let mut extracted = BTreeMap::new();
                for (name, field) in &def.search.fields {
                    let spec = field.as_spec();
                    let val_str = extract_html_field(row, &spec, &row_ctx);
                    row_ctx.result.insert(name.clone(), val_str.clone());
                    extracted.insert(name.clone(), val_str);
                }
                if let Some(cand) = build_candidate_from_fields(
                    def,
                    indexer_id,
                    indexer_name,
                    &extracted,
                    &resolve_url,
                ) {
                    candidates.push(cand);
                }
            }
            if let Some(ref next_spec) = def.search.rows.next {
                let n = extract_html_field(&root, next_spec, ctx);
                if !n.is_empty() {
                    next_page_url = Some(resolve_url(&n));
                }
            }
        }
    }

    Ok(CardigannExecutionOutput {
        candidates,
        next_page_url,
    })
}

fn build_candidate_from_fields(
    def: &CardigannDefinition,
    indexer_id: &str,
    indexer_name: &str,
    fields: &BTreeMap<String, String>,
    resolve_url: &dyn Fn(&str) -> String,
) -> Option<ReleaseCandidate> {
    let title = fields.get("title").map(|s| s.trim()).unwrap_or_default();
    let dl_raw = fields
        .get("download")
        .or_else(|| fields.get("magnet"))
        .map(|s| s.trim())
        .unwrap_or_default();
    if title.is_empty() || dl_raw.is_empty() {
        return None;
    }
    let download_url = resolve_url(dl_raw);
    let size_bytes = fields
        .get("size")
        .and_then(|s| parse_human_size(s))
        .unwrap_or(0);
    let count = |name: &str| {
        let digits = fields.get(name)?.trim().replace(',', "");
        digits.parse::<u32>().ok()
    };
    let seeders = count("seeders");
    let leechers = count("leechers");
    let dl_factor = fields
        .get("downloadvolumefactor")
        .and_then(|s| s.trim().parse::<f64>().ok())
        .unwrap_or(1.0);
    let ul_factor = fields
        .get("uploadvolumefactor")
        .and_then(|s| s.trim().parse::<f64>().ok())
        .unwrap_or(1.0);
    let is_freeleech = dl_factor == 0.0;
    let info_hash = fields
        .get("infohash")
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| s.len() == 40);
    let published_at = fields
        .get("date")
        .and_then(|s| parse_cardigann_date(s, None));
    let imdb_id = fields.get("imdbid").and_then(|s| {
        let d = s.trim().trim_start_matches("tt");
        if !d.is_empty() && d.chars().all(|c| c.is_ascii_digit()) {
            Some(format!("tt{d}"))
        } else {
            None
        }
    });
    let tmdb_id = fields
        .get("tmdbid")
        .and_then(|s| s.trim().parse::<u64>().ok())
        .filter(|&v| v > 0);
    let tvdb_id = fields
        .get("tvdbid")
        .and_then(|s| s.trim().parse::<u64>().ok())
        .filter(|&v| v > 0);
    let categories = fields
        .get("category")
        .map(|c| map_cardigann_id_to_newznab(def, c))
        .unwrap_or_default();

    // Use a stable, source-scoped ID without exposing tracker URLs or session
    // parameters in GUIDs. Prefer the tracker identifier or content hash.
    let reference = fields
        .get("guid")
        .map(String::as_str)
        .filter(|v| !v.is_empty())
        .or(info_hash.as_deref())
        .unwrap_or(&download_url);
    let digest = crate::rss::sha256_bytes(&serde_json::to_vec(&(indexer_id, reference)).ok()?);
    Some(ReleaseCandidate {
        id: Uuid::from_bytes(digest[..16].try_into().ok()?).to_string(),
        indexer_id: indexer_id.to_string(),
        indexer_name: indexer_name.to_string(),
        title: title.to_string(),
        download_url,
        info_hash,
        size_bytes,
        seeders,
        leechers,
        is_freeleech,
        download_volume_factor: dl_factor,
        upload_volume_factor: ul_factor,
        published_at,
        categories,
        imdb_id,
        tmdb_id,
        tvdb_id,
        protocol: "torrent".to_string(),
        extra: BTreeMap::new(),
    })
}

pub struct CardigannAdapter {
    cfg: IndexerConfig,
    def: CardigannDefinition,
    http: Client,
    session_cookie: RwLock<Option<SecretString>>,
}

impl CardigannAdapter {
    pub fn new(cfg: IndexerConfig, def: CardigannDefinition, http: Client) -> Self {
        let initial_cookie = cfg.cookie.clone();
        Self {
            cfg,
            def,
            http,
            session_cookie: RwLock::new(initial_cookie),
        }
    }

    fn base_url(&self) -> &str {
        let u = self.cfg.url.trim().trim_end_matches('/');
        if !u.is_empty() {
            u
        } else {
            self.def
                .links
                .first()
                .map(|s| s.trim_end_matches('/'))
                .unwrap_or("")
        }
    }

    fn check_origin(&self, url: &str) -> Result<()> {
        let base = crate::validate_indexer_url_for_kind(
            self.base_url(),
            &self.cfg.id,
            monarr_core::config::IndexerKind::Torznab,
        )
        .map_err(|e| match e {
            MonarrError::Policy(_) => e,
            _ => MonarrError::Policy("Cardigann endpoint outside the configured origin".into()),
        })?;
        let endpoint = crate::validate_indexer_url_for_kind(
            url,
            &self.cfg.id,
            monarr_core::config::IndexerKind::Torznab,
        )
        .map_err(|e| match e {
            MonarrError::Policy(_) => e,
            _ => MonarrError::Policy("Cardigann endpoint outside the configured origin".into()),
        })?;
        if base.origin() != endpoint.origin()
            || !endpoint.username().is_empty()
            || endpoint.password().is_some()
        {
            return Err(MonarrError::Policy(
                "Cardigann endpoint outside the configured origin".into(),
            ));
        }
        Ok(())
    }

    fn matching_login_error(&self, body: &str, ctx: &TemplateContext) -> Option<String> {
        let login = self.def.login.as_ref()?;
        if login.error.is_empty() {
            return None;
        }
        let doc = parse_html_tree_checked(body, &self.cfg.id).ok()?;
        for err_spec in &login.error {
            let Some(ref sel) = err_spec.selector else {
                continue;
            };
            let matches = select_nodes(&doc, sel);
            if let Some(node) = matches.first() {
                let msg = err_spec
                    .message
                    .as_ref()
                    .map(|m| extract_html_field(node, m, ctx))
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| node.text_content());
                let safe = crate::redact_cfg_secrets(
                    if msg.trim().is_empty() {
                        "Cardigann login error selector matched"
                    } else {
                        msg.trim()
                    },
                    &self.cfg,
                );
                return Some(safe);
            }
        }
        None
    }

    async fn clear_session_cookie(&self) {
        *self
            .session_cookie
            .write()
            .unwrap_or_else(|e| e.into_inner()) = None;
    }

    async fn ensure_login(&self, ctx: &TemplateContext) -> Result<()> {
        let Some(ref login) = self.def.login else {
            return Ok(());
        };
        if self
            .session_cookie
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
        {
            return Ok(());
        }
        let method = login
            .method
            .as_deref()
            .unwrap_or("post")
            .to_ascii_lowercase();
        if method == "cookie" {
            if let Some(c) = ctx.config.get("cookie").filter(|s| !s.is_empty()) {
                *self
                    .session_cookie
                    .write()
                    .unwrap_or_else(|e| e.into_inner()) = Some(SecretString::new(c.clone()));
            }
            return Ok(());
        }

        let base = self.base_url();
        let path = login.path.as_deref().unwrap_or("login.php");
        let url = format!("{base}/{}", path.trim_start_matches('/'));
        self.check_origin(&url)?;
        let form: Vec<(String, String)> = login
            .inputs
            .iter()
            .map(|(k, v)| (k.clone(), render_template(v, ctx)))
            .collect();

        let mut req = if method == "get" {
            self.http.get(&url).query(&form)
        } else {
            self.http.post(&url).form(&form)
        };
        for (hk, hv) in &login.headers {
            for v in hv {
                req = req.header(hk.as_str(), render_template(v, ctx));
            }
        }

        let resp = crate::gate::send_req_gated(req, self.cfg.proxy_url.as_deref())
            .await
            .map_err(|e| match e {
                crate::gate::GateSendError::Rejected(_) => e.into_monarr_error(&self.cfg.id),
                crate::gate::GateSendError::Transport(_) => MonarrError::Indexer {
                    indexer: self.cfg.id.clone(),
                    message: "Cardigann login request failed".into(),
                },
            })?;
        let status = resp.status();
        let headers = resp.headers().clone();
        if !status.is_success() && !status.is_redirection() {
            return Err(crate::http_status_error(
                &self.cfg.id,
                status,
                &headers,
                "Cardigann login ",
            ));
        }
        let cookies: Vec<String> = headers
            .get_all(reqwest::header::SET_COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .filter_map(|raw| raw.split(';').next())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .collect();
        let login_body = crate::read_bounded_text(resp, crate::MAX_INDEXER_RESPONSE_BYTES)
            .await
            .unwrap_or_default();
        if let Some(err_msg) = self.matching_login_error(&login_body, ctx) {
            return Err(MonarrError::Indexer {
                indexer: self.cfg.id.clone(),
                message: format!("Cardigann login failed: {err_msg}"),
            });
        }
        let cookie_header = (!cookies.is_empty()).then(|| cookies.join("; "));
        if let Some(ref test_spec) = login.test {
            let test_body = if let Some(ref test_path) = test_spec.path {
                let test_url = format!("{base}/{}", test_path.trim_start_matches('/'));
                self.check_origin(&test_url)?;
                let mut treq = self.http.get(&test_url);
                if let Some(ref ck) = cookie_header {
                    treq = treq.header("Cookie", ck.as_str());
                }
                let tresp = crate::gate::send_req_gated(treq, self.cfg.proxy_url.as_deref())
                    .await
                    .map_err(|e| match e {
                        crate::gate::GateSendError::Rejected(_) => {
                            e.into_monarr_error(&self.cfg.id)
                        }
                        crate::gate::GateSendError::Transport(_) => MonarrError::Indexer {
                            indexer: self.cfg.id.clone(),
                            message: "Cardigann login test request failed".into(),
                        },
                    })?;
                if !tresp.status().is_success() {
                    return Err(crate::http_status_error(
                        &self.cfg.id,
                        tresp.status(),
                        tresp.headers(),
                        "Cardigann login test ",
                    ));
                }
                crate::read_bounded_text(tresp, crate::MAX_INDEXER_RESPONSE_BYTES)
                    .await
                    .map_err(|e| MonarrError::Indexer {
                        indexer: self.cfg.id.clone(),
                        message: crate::redact_cfg_secrets(&e.to_string(), &self.cfg),
                    })?
            } else {
                login_body
            };
            if let Some(ref sel) = test_spec.selector {
                let doc = parse_html_tree_checked(&test_body, &self.cfg.id)?;
                if select_nodes(&doc, sel).is_empty() {
                    return Err(MonarrError::Indexer {
                        indexer: self.cfg.id.clone(),
                        message: "Cardigann login test selector did not match".into(),
                    });
                }
            }
        }
        if let Some(ck) = cookie_header {
            *self
                .session_cookie
                .write()
                .unwrap_or_else(|e| e.into_inner()) = Some(SecretString::new(ck));
        } else if !login.error.is_empty() {
            // Explicit login.error rules without a Set-Cookie means no session was established.
            return Err(MonarrError::Indexer {
                indexer: self.cfg.id.clone(),
                message: "Cardigann login returned no session cookie".into(),
            });
        }
        Ok(())
    }

    fn detect_response_format(
        path_spec: &CardigannSearchPath,
        content_type: Option<&str>,
        body: &str,
    ) -> CardigannResponseFormat {
        if let Some(ref rt) = path_spec.response {
            if let Some(ref fmt) = rt.format {
                match fmt.to_ascii_lowercase().as_str() {
                    "json" => return CardigannResponseFormat::Json,
                    "xml" => return CardigannResponseFormat::Xml,
                    "html" => return CardigannResponseFormat::Html,
                    _ => {}
                }
            }
        }
        if let Some(ct) = content_type {
            let l = ct.to_ascii_lowercase();
            if l.contains("json") {
                return CardigannResponseFormat::Json;
            }
            if l.contains("xml") || l.contains("rss") {
                return CardigannResponseFormat::Xml;
            }
        }
        let trimmed = body.trim_start();
        if trimmed.starts_with('{') || trimmed.starts_with('[') {
            CardigannResponseFormat::Json
        } else if trimmed.starts_with("<?xml") || trimmed.starts_with("<rss") {
            CardigannResponseFormat::Xml
        } else {
            CardigannResponseFormat::Html
        }
    }
}

#[async_trait]
impl IndexerClient for CardigannAdapter {
    fn id(&self) -> &str {
        &self.cfg.id
    }

    fn name(&self) -> &str {
        &self.cfg.name
    }

    fn kind_label(&self) -> &'static str {
        "cardigann"
    }

    fn download_auth_headers(&self) -> Vec<(String, SecretString)> {
        if self.check_origin(self.base_url()).is_err() {
            return Vec::new();
        }
        let mut headers = Vec::new();
        if let Some(cookie) = self
            .session_cookie
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
        {
            headers.push(("Cookie".to_string(), cookie));
        }
        if let Some(dl) = &self.def.download {
            let ctx = TemplateContext::from_query(&self.def, &self.cfg, &SearchQuery::default());
            for (k, vals) in &dl.headers {
                for v in vals {
                    headers.push((k.clone(), SecretString::new(render_template(v, &ctx))));
                }
            }
        }
        headers
    }

    async fn search(&self, query: &SearchQuery) -> Result<Vec<ReleaseCandidate>> {
        let ctx = TemplateContext::from_query(&self.def, &self.cfg, query);
        // An empty mapping would drop the category parameter and turn a
        // constrained query into an unrestricted search. An invalid default
        // must also fail the connection test, which issues a generic query.
        let no_route = || {
            if query.categories.is_empty() {
                Err(MonarrError::Config(
                    "configured categories have no matching Cardigann search path".into(),
                ))
            } else {
                Ok(Vec::new())
            }
        };
        if (!query.categories.is_empty() || !self.cfg.categories.is_empty())
            && ctx.categories.is_empty()
        {
            return no_route();
        }

        let base = self.base_url();
        let default_path = CardigannSearchPath {
            path: "/".to_string(),
            ..Default::default()
        };
        let path_spec = if self.def.search.paths.is_empty() {
            &default_path
        } else {
            let Some(path) = self.def.search.paths.iter().find(|path| {
                path.categories.is_empty()
                    || ctx.categories.is_empty()
                    || path.categories.iter().any(|id| ctx.categories.contains(id))
            }) else {
                return no_route();
            };
            path
        };
        let rendered_path = render_template(&path_spec.path, &ctx);
        let mut url =
            if rendered_path.starts_with("http://") || rendered_path.starts_with("https://") {
                rendered_path
            } else {
                format!("{base}/{}", rendered_path.trim_start_matches('/'))
            };

        let mut inputs: BTreeMap<String, String> = if path_spec.inheritinputs.unwrap_or(true) {
            self.def.search.inputs.clone()
        } else {
            BTreeMap::new()
        };
        for (k, v) in &path_spec.inputs {
            inputs.insert(k.clone(), v.clone());
        }
        let rendered_inputs: Vec<(String, String)> = inputs
            .iter()
            .map(|(k, v)| (k.clone(), render_template(v, &ctx)))
            .filter(|(_, v)| !v.is_empty())
            .collect();

        let method = path_spec
            .method
            .as_deref()
            .unwrap_or("get")
            .to_ascii_lowercase();
        let mut all_results = Vec::new();
        let mut visited_urls = std::collections::HashSet::new();
        let mut seen_bodies = std::collections::HashSet::new();
        let mut seen_items: std::collections::HashSet<(String, String, String, String, u64)> =
            std::collections::HashSet::new();

        let mut reauthed_once = false;
        let mut page = 0usize;
        while page < MAX_CARDIGANN_PAGES {
            crate::gate::check_cancelled()?;
            if !visited_urls.insert(url.clone()) {
                break;
            }
            self.check_origin(&url)?;
            if page == 0 {
                self.ensure_login(&ctx).await?;
            }
            let mut req = if method == "post" {
                self.http.post(&url).form(&rendered_inputs)
            } else if page == 0 {
                self.http.get(&url).query(&rendered_inputs)
            } else {
                self.http.get(&url)
            };
            if let Some(cookie) = self
                .session_cookie
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
            {
                req = req.header("Cookie", cookie.expose_secret());
            }
            for (hk, hv) in &self.def.search.headers {
                for v in hv {
                    req = req.header(hk.as_str(), render_template(v, &ctx));
                }
            }

            let resp = match crate::gate::send_req_gated(req, self.cfg.proxy_url.as_deref()).await {
                Ok(r) => r,
                Err(e) => {
                    if page > 0 && e.is_non_upstream_stop() && !e.is_cancelled_or_open() {
                        crate::gate::clear_active_rejection();
                        break;
                    }
                    return Err(match e {
                        crate::gate::GateSendError::Rejected(_) => {
                            e.into_monarr_error(&self.cfg.id)
                        }
                        crate::gate::GateSendError::Transport(_) => MonarrError::Indexer {
                            indexer: self.cfg.id.clone(),
                            message: "Cardigann search request failed".into(),
                        },
                    });
                }
            };
            let status = resp.status();
            let headers = resp.headers().clone();
            if status == reqwest::StatusCode::UNAUTHORIZED
                && !reauthed_once
                && self.def.login.is_some()
                && page == 0
            {
                reauthed_once = true;
                self.clear_session_cookie().await;
                visited_urls.remove(&url);
                continue;
            }
            if !status.is_success() {
                if status.is_redirection()
                    && !reauthed_once
                    && self.def.login.is_some()
                    && page == 0
                    && headers
                        .get(reqwest::header::LOCATION)
                        .and_then(|v| v.to_str().ok())
                        .is_some_and(|loc| loc.to_ascii_lowercase().contains("login"))
                {
                    reauthed_once = true;
                    self.clear_session_cookie().await;
                    visited_urls.remove(&url);
                    continue;
                }
                return Err(crate::http_status_error(
                    &self.cfg.id,
                    status,
                    &headers,
                    "Cardigann search ",
                ));
            }
            let ct = headers
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .map(ToString::to_string);
            let body = crate::read_bounded_text(resp, crate::MAX_INDEXER_RESPONSE_BYTES)
                .await
                .map_err(|e| MonarrError::Indexer {
                    indexer: self.cfg.id.clone(),
                    message: crate::redact_cfg_secrets(&e.to_string(), &self.cfg),
                })?;

            if page == 0 && !reauthed_once && self.def.login.is_some() {
                let fmt_hint = Self::detect_response_format(path_spec, ct.as_deref(), &body);
                if fmt_hint == CardigannResponseFormat::Html
                    && self.matching_login_error(&body, &ctx).is_some()
                {
                    reauthed_once = true;
                    self.clear_session_cookie().await;
                    visited_urls.remove(&url);
                    continue;
                }
            }

            if !seen_bodies.insert(body.clone()) && page > 0 {
                break;
            }

            let fmt = Self::detect_response_format(path_spec, ct.as_deref(), &body);
            let out = execute_cardigann_response(
                &self.def,
                &self.cfg.id,
                &self.cfg.name,
                base,
                fmt,
                &body,
                &ctx,
            )?;
            let mut added_on_page = 0usize;
            for cand in out.candidates {
                let key = (
                    cand.info_hash.clone().unwrap_or_default(),
                    cand.id.clone(),
                    cand.download_url.clone(),
                    cand.title.clone(),
                    cand.size_bytes,
                );
                if seen_items.insert(key) {
                    all_results.push(cand);
                    added_on_page += 1;
                }
            }
            if page > 0 && added_on_page == 0 {
                break;
            }
            if let Some(limit) = query.limit {
                if all_results.len() >= limit {
                    all_results.truncate(limit);
                    break;
                }
            }
            match out.next_page_url {
                Some(next) if !visited_urls.contains(&next) => url = next,
                _ => break,
            }
            page += 1;
        }

        Ok(all_results)
    }

    async fn test_connection(&self) -> Result<String> {
        let items = self
            .search(&SearchQuery {
                limit: Some(1),
                ..Default::default()
            })
            .await?;
        Ok(format!(
            "cardigann '{}' ok ({} sample results)",
            self.def.id,
            items.len()
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        extract::Query,
        http::{HeaderMap, StatusCode},
        routing::{get, post},
        Router,
    };
    use tokio::net::TcpListener;

    #[test]
    fn relative_dates_from_remote_pages_never_panic() {
        let date = parse_cardigann_date("3 days ago", None).unwrap();
        assert_eq!((Utc::now() - date).num_days(), 3);
        for raw in [
            "99999999 days ago",
            "9223372036854775807 seconds ago",
            "9223372036854775807 weeks ago",
        ] {
            assert_eq!(parse_cardigann_date(raw, None), None, "{raw}");
        }
    }

    #[test]
    fn ages_add_up_and_know_months_and_years() {
        for (raw, minutes) in [
            ("5 hours, 3 mins ago", 303),
            ("1.5 hours", 90),
            ("2 months ago", 60 * 1440),
            ("1 year 1 day", 366 * 1440),
        ] {
            let date = parse_cardigann_date(raw, None).expect(raw);
            assert_eq!((Utc::now() - date).num_minutes(), minutes, "{raw}");
        }
        for raw in ["12 Dec", "-3 days", "3", "soon"] {
            assert_eq!(parse_cardigann_date(raw, None), None, "{raw}");
        }
    }

    /// Written the way published definitions are: plain numbers, fields that build on the ones
    /// above them, and cases that are selectors.
    const PUBLISHED_STYLE: &str = r#"
id: published
name: Published
links:
  - https://tracker.example/
caps:
  categorymappings:
    - { id: 1, cat: Movies/HD }
search:
  paths:
    - path: browse.php
      categories: [1]
  rows:
    selector: tr.row
  fields:
    title_short:
      selector: a.title
    title_full:
      optional: true
      selector: a.title
      attribute: title
    title:
      text: "{{ if .Result.title_full }}{{ .Result.title_full }}{{ else }}{{ .Result.title_short }}{{ end }}"
    category:
      text: 1
    download:
      selector: a.dl
      attribute: href
    size:
      selector: td.size
    seeders:
      selector: td.seeds
    downloadvolumefactor:
      case:
        'img[alt="Free"]': 0
        "*": 1
"#;

    fn run(yaml: &str, format: CardigannResponseFormat, body: &str) -> Vec<ReleaseCandidate> {
        let def = parse_cardigann_yaml(yaml).unwrap();
        let ctx = TemplateContext::default();
        let base = "https://tracker.example";
        execute_cardigann_response(&def, "t", "T", base, format, body, &ctx)
            .unwrap()
            .candidates
    }

    #[test]
    fn published_definitions_read_real_tracker_pages() {
        let page = r#"<html><head><script>if (a<b) { document.write("<tr class='row'>"); }</script></head>
<table>
<tr class="row"><td><img alt="Free">
  <a class="title" title="Grey&#039;s Anatomy S01E01 &amp;amp; More"
     onmouseover="return tip('<img src=&quot;x.jpg&quot;>')" href="/t/1">Grey&#039;s Ana...</a></td>
  <td><a onclick='go(">")' class="dl" href="/dl/1?a=1&amp;b=2">DL</a></td>
  <td class="size">1.5 GB</td><td class="seeds">1,234</td></tr>
<tr class="row"><td><a class="title" href="/t/2">Don&#x27;t &#8211; Look</a></td>
  <td><a class="dl" href="/dl/2">DL</a></td>
  <td class="size">700 MB</td><td class="seeds">3</td></tr>
</table></html>"#;
        let found = run(PUBLISHED_STYLE, CardigannResponseFormat::Html, page);
        let [first, second] = found.as_slice() else {
            panic!("{found:?}");
        };
        assert_eq!(first.title, "Grey's Anatomy S01E01 &amp; More");
        assert_eq!(first.download_url, "https://tracker.example/dl/1?a=1&b=2");
        assert_eq!(first.size_bytes, 3 << 29);
        assert_eq!(first.seeders, Some(1234));
        assert_eq!(first.categories, [2040]);
        assert!(first.is_freeleech);
        assert_eq!(second.title, "Don't \u{2013} Look");
        assert!(!second.is_freeleech);
    }

    #[test]
    fn xml_rows_keep_ampersands_in_titles_and_links() {
        let yaml = r#"
id: xml
name: XML
search:
  rows:
    selector: item
  fields:
    title: title
    download:
      selector: enclosure
      attribute: url
"#;
        let feed = r#"<?xml version="1.0"?><rss><channel><item>
<title>Law &amp; Order S01E01</title>
<enclosure url="https://tracker.example/dl?id=1&amp;key=2"/></item></channel></rss>"#;
        let found = run(yaml, CardigannResponseFormat::Xml, feed);
        assert_eq!(found[0].title, "Law & Order S01E01");
        assert_eq!(
            found[0].download_url,
            "https://tracker.example/dl?id=1&key=2"
        );
    }

    #[test]
    fn rejects_oversized_deep_or_btn_cardigann_yaml() {
        let big = format!(
            "id: big\nname: Big\nsearch:\n  rows:\n    selector: tr\n# {}",
            "a".repeat(MAX_CARDIGANN_YAML_BYTES + 1)
        );
        assert!(parse_cardigann_yaml(&big).is_err());

        let btn_yaml = r#"
id: btn
name: BroadcastheNet
links:
  - https://broadcasthe.net/
search:
  rows:
    selector: tr
"#;
        assert!(parse_cardigann_yaml(btn_yaml).is_err());
    }

    #[test]
    fn executes_html_css_selectors_and_filters() {
        let yaml = r#"
id: mock-html
name: Mock HTML Tracker
type: private
links:
  - https://tracker.example/
caps:
  categorymappings:
    - { id: "1", cat: Movies/HD, desc: HD Movies }
search:
  paths:
    - path: browse.php
  rows:
    selector: table.torrents > tbody > tr.torrent-row
  fields:
    title:
      selector: a.title
    download:
      selector: a[href*="download.php"]
      attribute: href
    size:
      selector: td.size
      filters:
        - name: size
    seeders:
      selector: td:nth-child(4)
      filters:
        - name: re_replace
          args: ["[^0-9]", ""]
    category:
      selector: a[href*="cat="]
      attribute: href
      filters:
        - name: querystring
          args: cat
    date:
      selector: td.date
      filters:
        - name: dateparse
          args: "%Y-%m-%d %H:%M"
    infohash:
      selector: td.hash
      filters:
        - name: trim
        - name: lowercase
"#;
        let def = parse_cardigann_yaml(yaml).unwrap();
        let html = r#"
<html><body>
<table class="torrents"><tbody>
  <tr class="torrent-row">
    <td><a href="browse.php?cat=1">Movies</a></td>
    <td><a class="title" href="/details/42">Dune.Part.Two.2024.1080p.BluRay</a></td>
    <td class="size">12.5 GiB</td>
    <td>42 seeds</td>
    <td class="date">2025-03-10 14:30</td>
    <td class="hash"> ABCDEF0123456789ABCDEF0123456789ABCDEF01 </td>
    <td><a href="/download.php?id=42&amp;token=xyz">DL</a></td>
  </tr>
</tbody></table>
</body></html>
"#;
        let ctx = TemplateContext::default();
        let out = execute_cardigann_response(
            &def,
            "mock-html",
            "Mock HTML Tracker",
            "https://tracker.example",
            CardigannResponseFormat::Html,
            html,
            &ctx,
        )
        .unwrap();

        assert_eq!(out.candidates.len(), 1);
        let c = &out.candidates[0];
        assert_eq!(c.title, "Dune.Part.Two.2024.1080p.BluRay");
        assert_eq!(
            c.download_url,
            "https://tracker.example/download.php?id=42&token=xyz"
        );
        assert_eq!(c.size_bytes, (12.5 * 1024.0 * 1024.0 * 1024.0) as u64);
        assert_eq!(c.seeders, Some(42));
        assert_eq!(c.categories, vec![2040]);
        assert_eq!(
            c.info_hash.as_deref(),
            Some("abcdef0123456789abcdef0123456789abcdef01")
        );
        assert!(c.published_at.is_some());
    }

    #[tokio::test]
    async fn cardigann_adapter_performs_form_login_search_and_pagination() {
        let yaml = r#"
id: mock-login-json
name: Mock Login JSON
type: private
caps:
  categorymappings:
    - { id: tv, cat: TV, desc: TV }
login:
  path: login.php
  method: post
  inputs:
    username: "{{ .Config.username }}"
    password: "{{ .Config.password }}"
search:
  paths:
    - path: unmatched
      categories: [movie]
    - path: api/search
      categories: [tv]
      response:
        type: json
  inputs:
    q: "{{ .Keywords }}"
  rows:
    selector: results
    next:
      selector: next_url
  fields:
    title:
      selector: name
    download:
      selector: dl
      filters:
        - name: prepend
          args: "/torrents/"
    size:
      selector: bytes
    seeders:
      selector: seeders
    category:
      text: tv
"#;
        let def = parse_cardigann_yaml(yaml).unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}");
        let base_p1 = base.clone();

        let alternate = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let offsite = format!("http://{}/page", alternate.local_addr().unwrap());
        let leaked = Arc::new(AtomicU64::new(0));
        let observed = leaked.clone();
        let trap = Router::new().route(
            "/page",
            get(move || {
                observed.fetch_add(1, AtomicOrdering::Relaxed);
                async { "unexpected" }
            }),
        );
        let trap_task = tokio::spawn(async move {
            let _ = axum::serve(alternate, trap).await;
        });
        let app = Router::new()
            .route(
                "/login.php",
                post(|| async {
                    (
                        StatusCode::OK,
                        [("set-cookie", "sid=cardigann_session_999; Path=/; HttpOnly")],
                        "ok",
                    )
                }),
            )
            .route(
                "/api/search",
                get(move |headers: HeaderMap, Query(q): Query<HashMap<String, String>>| {
                    let b = base_p1.clone();
                    let next = offsite.clone();
                    async move {
                        if q.get("q").is_some_and(|v|v=="outofscope") {
                            return (StatusCode::OK,axum::Json(serde_json::json!({"results":[],"next_url":next})));
                        }
                        let cookie = headers
                            .get("cookie")
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("");
                        if !cookie.contains("sid=cardigann_session_999") {
                            return (
                                StatusCode::UNAUTHORIZED,
                                axum::Json(serde_json::json!({"error": "login required"})),
                            );
                        }
                        if q.get("page").map(String::as_str) == Some("2") {
                            return (
                                StatusCode::OK,
                                axum::Json(serde_json::json!({
                                    "results": [
                                        { "name": "Show.S01E02.1080p", "dl": "2.torrent", "bytes": 2000, "seeders": 8 }
                                    ]
                                })),
                            );
                        }
                        (
                            StatusCode::OK,
                            axum::Json(serde_json::json!({
                                "results": [
                                    { "name": "Show.S01E01.1080p", "dl": "1.torrent", "bytes": 1000, "seeders": 12 }
                                ],
                                "next_url": format!("{b}/api/search?page=2")
                            })),
                        )
                    }
                }),
            );

        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let mut cfg = IndexerConfig {
            id: "mock-login-json".into(),
            name: "Mock Login".into(),
            url: base.clone(),
            api_user: Some(SecretString::new("alice")),
            ..Default::default()
        };
        cfg.extra_params.insert("password".into(), "hunter2".into());

        let mut adapter =
            CardigannAdapter::new(cfg, def, Client::builder().no_proxy().build().unwrap());
        adapter.cfg.categories = vec![2040];
        assert!(matches!(
            adapter.test_connection().await,
            Err(MonarrError::Config(_))
        ));
        adapter.cfg.categories.clear();
        let query = |text: &str, cat: u32| SearchQuery {
            text: Some(text.into()),
            categories: vec![cat],
            ..Default::default()
        };
        assert!(adapter
            .search(&query("wrong", 2040))
            .await
            .unwrap()
            .is_empty());
        assert!(adapter.download_auth_headers().is_empty());
        let results = adapter.search(&query("Show", 5040)).await.unwrap();
        let repeated = adapter.search(&query("Show", 5040)).await.unwrap();
        assert_eq!(results[0].id, repeated[0].id);
        assert_ne!(results[0].id, results[1].id);
        let err = adapter
            .search(&query("outofscope", 5040))
            .await
            .unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)));
        assert_eq!(leaked.load(AtomicOrdering::Relaxed), 0);
        trap_task.abort();
        assert_eq!(results.len(), 2);
        assert_eq!(
            results[0].download_url,
            format!("{base}/torrents/1.torrent")
        );
        assert_eq!(results[1].title, "Show.S01E02.1080p");
        assert_eq!(results[0].categories, vec![5000]);

        let auth_headers = adapter.download_auth_headers();
        assert!(
            auth_headers
                .iter()
                .any(|(k, v)| k == "Cookie"
                    && v.expose_secret().contains("sid=cardigann_session_999"))
        );
    }

    #[test]
    fn registry_loads_builtins_and_syncs_definitions() {
        let reg = CardigannRegistry::new();
        let list = reg.list();
        assert!(list.iter().any(|d| d.id == "yts-api"));
        assert!(list.iter().any(|d| d.id == "eztv-rss"));

        let custom = r#"
id: custom-test
name: Custom Test
search:
  rows:
    selector: item
  fields:
    title: title
    download: link
"#;
        let rep = reg.sync_cardigann_definitions(&[("remote", custom)]);
        assert_eq!(rep.loaded_count, 1);
        assert_eq!(rep.skipped_count, 0);
        assert!(reg.get("custom-test").is_some());
    }

    #[test]
    fn cardigann_yaml_preparse_rejects_alias_bombs_and_deep_nesting() {
        // Alias bomb exceeding MAX_CARDIGANN_YAML_ALIASES rejected BEFORE serde_yaml_ng::from_str.
        let mut bomb = String::from("id: bomb\nname: Bomb\na: &a [x, x]\nb:\n");
        for i in 0..=MAX_CARDIGANN_YAML_ALIASES {
            bomb.push_str(&format!("  - *a # {i}\n"));
        }
        let err = parse_cardigann_yaml(&bomb).unwrap_err();
        assert!(
            matches!(err, MonarrError::Policy(_)) && err.to_string().contains("alias"),
            "expected alias cap error, got {err}"
        );

        // Anchor flood exceeding MAX_CARDIGANN_YAML_ANCHORS rejected before from_str.
        let mut anchors = String::from("id: anc\nname: Anc\nitems:\n");
        for i in 0..=MAX_CARDIGANN_YAML_ANCHORS {
            anchors.push_str(&format!("  k{i}: &a{i} val\n"));
        }
        let err_a = parse_cardigann_yaml(&anchors).unwrap_err();
        assert!(
            matches!(err_a, MonarrError::Policy(_)) && err_a.to_string().contains("anchor"),
            "expected anchor cap error, got {err_a}"
        );

        // Deep flow nesting rejected before from_str.
        let deep_flow = format!(
            "id: deep\nname: Deep\nx: {}{}",
            "[".repeat(MAX_CARDIGANN_YAML_DEPTH + 2),
            "]".repeat(MAX_CARDIGANN_YAML_DEPTH + 2)
        );
        assert!(matches!(
            parse_cardigann_yaml(&deep_flow).unwrap_err(),
            MonarrError::Policy(_)
        ));
    }

    #[test]
    fn cardigann_fancy_regex_evil_backtracking_is_bounded_and_cached() {
        let before = cardigann_regex_backtrack_exceeded_count();
        // Lookahead forces fancy_regex VM while nested quantifiers trigger catastrophic
        // backtracking on an unmatched string.
        let evil_input = "a".repeat(48);
        let evil_pat = r"^(a+)+(?=[!])";
        let filters = vec![CardigannFilter {
            name: "regexp".into(),
            args: Some(CardigannFilterArgs::Single(Value::String(evil_pat.into()))),
        }];
        let ctx = TemplateContext::default();
        let started = std::time::Instant::now();
        let out = apply_filters(&evil_input, &filters, &ctx);
        assert!(
            started.elapsed() < std::time::Duration::from_millis(250),
            "regexp filter must abort quickly on backtracking bomb"
        );
        assert!(out.is_empty());
        assert!(
            cardigann_regex_backtrack_exceeded_count() > before,
            "expected backtrack exceeded counter to increment"
        );

        // re_replace also aborts cleanly and preserves original input.
        let before_rep = cardigann_regex_backtrack_exceeded_count();
        let rep_filters = vec![CardigannFilter {
            name: "re_replace".into(),
            args: Some(CardigannFilterArgs::Many(vec![
                Value::String(evil_pat.into()),
                Value::String("X".into()),
            ])),
        }];
        let started_rep = std::time::Instant::now();
        let out_rep = apply_filters(&evil_input, &rep_filters, &ctx);
        assert!(started_rep.elapsed() < std::time::Duration::from_millis(250));
        assert_eq!(out_rep, evil_input);
        assert!(cardigann_regex_backtrack_exceeded_count() > before_rep);

        // Oversized pattern (> 4 KiB) rejected without compilation.
        let huge_pat = "a".repeat(MAX_CARDIGANN_REGEX_PATTERN_BYTES + 1);
        assert!(compile_bounded_cardigann_regex(&huge_pat).is_none());
        assert!(cardigann_regex_cache_len() <= MAX_CARDIGANN_REGEX_CACHE_ENTRIES);
    }

    #[test]
    fn idx03_deeply_nested_html_and_xml_fail_safely_without_stack_overflow() {
        let deep_html = "<div>".repeat(100_000);
        let started = std::time::Instant::now();
        assert!(parse_html_tree_checked(&deep_html, "evil-html").is_err());
        let _ = parse_html_tree(&deep_html);
        assert!(started.elapsed() < std::time::Duration::from_secs(2));

        let deep_xml = format!("{}{}", "<a>".repeat(10_000), "</a>".repeat(10_000));
        let started_xml = std::time::Instant::now();
        assert!(parse_xml_nodes_checked(&deep_xml, "evil-xml").is_err());
        let _ = parse_xml_nodes(&deep_xml);
        assert!(started_xml.elapsed() < std::time::Duration::from_secs(2));
    }

    #[test]
    fn idx19_selector_contains_spaces_urldecode_and_nested_if() {
        let doc = parse_html_tree(r#"<div class="row"><span>Foo Bar</span><span>Baz</span></div>"#);
        let hits = select_nodes(&doc, r#"div.row > span:contains("Foo Bar")"#);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].text_content(), "Foo Bar");

        let filters = vec![CardigannFilter {
            name: "urldecode".into(),
            args: None,
        }];
        let decoded = apply_filters("a=1%202&b=&c=3%2F4", &filters, &TemplateContext::default());
        assert_eq!(decoded, "a=1 2&b=&c=3/4");

        let mut ctx = TemplateContext::default();
        ctx.config.insert("a".into(), "1".into());
        ctx.config.insert("b".into(), "".into());
        let rendered = render_template(
            "{{ if .Config.a }}{{ if .Config.b }}inner-then{{ else }}inner-else{{ end }}{{ else }}outer-else{{ end }}",
            &ctx,
        );
        assert_eq!(rendered, "inner-else");
    }

    #[tokio::test]
    async fn idx13_download_auth_headers_login_error_and_reauth() {
        let yaml = r#"
id: card-login-err
name: Card Login Err
links:
  - https://example.org/
login:
  path: login.php
  method: post
  inputs:
    username: "{{ .Config.username }}"
  error:
    - selector: div.login-error
      message:
        selector: div.login-error
download:
  headers:
    X-Key:
      - "{{ .Config.apikey }}"
search:
  paths:
    - path: search
  rows:
    selector: div.item
  fields:
    title:
      selector: a.title
    download:
      selector: a.dl
      attribute: href
"#;
        let def = parse_cardigann_yaml(yaml).unwrap();
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let login_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let lh = Arc::clone(&login_hits);
        let sh = Arc::clone(&hits);
        let app = Router::new()
            .route(
                "/login.php",
                post(move || {
                    let c = lh.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    async move {
                        if c == 0 {
                            (StatusCode::OK, [("set-cookie", "s=bad")], r#"<div class="login-error">Invalid password</div>"#)
                        } else {
                            (StatusCode::OK, [("set-cookie", "s=good")], "ok")
                        }
                    }
                }),
            )
            .route(
                "/search",
                get(move |headers: HeaderMap| {
                    let sc = sh.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    async move {
                        let ck = headers
                            .get("cookie")
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("");
                        if sc == 0 || !ck.contains("s=good") {
                            (StatusCode::UNAUTHORIZED, "expired")
                        } else {
                            (StatusCode::OK, r#"<div class="item"><a class="title">Item1</a><a class="dl" href="/dl/1">dl</a></div>"#)
                        }
                    }
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let cfg = IndexerConfig {
            id: "card-login-err".into(),
            name: "Card Login Err".into(),
            url: base,
            api_key: Some(SecretString::new("my-api-key-123")),
            api_user: Some(SecretString::new("alice")),
            ..Default::default()
        };
        let adapter =
            CardigannAdapter::new(cfg, def, Client::builder().no_proxy().build().unwrap());
        let dl_headers = adapter.download_auth_headers();
        assert!(dl_headers
            .iter()
            .any(|(k, v)| k == "X-Key" && v.expose_secret() == "my-api-key-123"));

        // Attempt 1 hits login.error selector -> fails closed!
        let err = adapter.search(&SearchQuery::default()).await.unwrap_err();
        assert!(err.to_string().contains("Invalid password"), "got: {err}");

        // Set expired cookie; search gets 401, clears cookie, re-logins once, succeeds!
        *adapter
            .session_cookie
            .write()
            .unwrap_or_else(|e| e.into_inner()) = Some(SecretString::new("s=stale"));
        let items = adapter.search(&SearchQuery::default()).await.unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(login_hits.load(std::sync::atomic::Ordering::SeqCst), 2);

        srv.abort();
    }
}
