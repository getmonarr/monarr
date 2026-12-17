use super::audio_proof::{clean_opt_str, normalize_iso_language, normalize_title_tokens};
use crate::MediaManager;
use monarr_core::reader_proof::ComicInfoIdentity;
use monarr_core::{
    CatalogItem, CatalogNode, CatalogNodeKind, MediaKind, MonarrError, ReaderValidationProof,
    Result,
};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

const MIN_PACK_ITEMS: usize = 2;
const MAX_PACK_ITEMS: usize = 256;
const MAX_CBZ_CANDIDATE_BYTES: u64 = 1024 * 1024 * 1024;

struct Sha256Hasher {
    h: [u32; 8],
    total_bytes: u64,
    buf: [u8; 64],
    buf_len: usize,
}

impl Sha256Hasher {
    fn new() -> Self {
        Self {
            h: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
                0x5be0cd19,
            ],
            total_bytes: 0,
            buf: [0u8; 64],
            buf_len: 0,
        }
    }

    fn compress(h: &mut [u32; 8], block: &[u8]) {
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
        let mut w = [0u32; 64];
        for (i, word) in block.chunks_exact(4).enumerate() {
            w[i] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = *h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        for (slot, val) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *slot = slot.wrapping_add(val);
        }
    }

    fn update(&mut self, mut input: &[u8]) {
        self.total_bytes = self.total_bytes.wrapping_add(input.len() as u64);
        if self.buf_len > 0 {
            let take = (64 - self.buf_len).min(input.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&input[..take]);
            self.buf_len += take;
            input = &input[take..];
            if self.buf_len == 64 {
                Self::compress(&mut self.h, &self.buf);
                self.buf_len = 0;
            }
        }
        while input.len() >= 64 {
            Self::compress(&mut self.h, &input[..64]);
            input = &input[64..];
        }
        if !input.is_empty() {
            self.buf[..input.len()].copy_from_slice(input);
            self.buf_len = input.len();
        }
    }

    fn finalize_hex(mut self) -> String {
        let bit_len = self.total_bytes.wrapping_mul(8);
        self.buf[self.buf_len] = 0x80;
        self.buf_len += 1;
        if self.buf_len > 56 {
            self.buf[self.buf_len..64].fill(0);
            Self::compress(&mut self.h, &self.buf);
            self.buf_len = 0;
        }
        self.buf[self.buf_len..56].fill(0);
        self.buf[56..64].copy_from_slice(&bit_len.to_be_bytes());
        Self::compress(&mut self.h, &self.buf);
        self.h.iter().map(|w| format!("{w:08x}")).collect()
    }
}

async fn bounded_file_sha256(path: &Path, expected_len: u64) -> Result<String> {
    use tokio::io::AsyncReadExt;

    if expected_len > MAX_CBZ_CANDIDATE_BYTES {
        return Err(MonarrError::Policy(
            "illustrated pack candidate exceeds maximum supported CBZ size".into(),
        ));
    }

    let file = tokio::fs::File::open(path).await?;
    let mut reader = file.take(MAX_CBZ_CANDIDATE_BYTES + 1);
    let mut hasher = Sha256Hasher::new();
    let mut buf = vec![0u8; 64 * 1024];
    let mut total: u64 = 0;

    loop {
        let n = reader.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        total = total.saturating_add(n as u64);
        if total > MAX_CBZ_CANDIDATE_BYTES {
            return Err(MonarrError::Policy(
                "illustrated pack candidate exceeds maximum supported CBZ size".into(),
            ));
        }
        hasher.update(&buf[..n]);
    }

    if total == 0 {
        return Err(MonarrError::Policy(
            "illustrated pack candidate must be a nonempty regular file".into(),
        ));
    }

    Ok(hasher.finalize_hex())
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum CanonicalNumber {
    Decimal {
        int_part: String,
        frac_part: Option<String>,
    },
    Label(String),
}

fn is_cbz_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("cbz"))
}

fn is_cbr_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("cbr"))
}

fn is_illustrated_kind(kind: MediaKind) -> bool {
    matches!(kind, MediaKind::Comic | MediaKind::Manga)
}

fn is_illustrated_occurrence_kind(kind: CatalogNodeKind) -> bool {
    matches!(kind, CatalogNodeKind::Issue | CatalogNodeKind::Chapter)
}

fn strip_leading_ascii_zeros(s: &str) -> String {
    let stripped = s.trim_start_matches('0');
    if stripped.is_empty() {
        "0".to_string()
    } else {
        stripped.to_string()
    }
}

fn parse_canonical_number(raw: &str, context: &str) -> Result<CanonicalNumber> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(MonarrError::Policy(format!(
            "empty {context} number for illustrated identity"
        )));
    }
    if let Some((int_raw, frac_raw)) = trimmed.split_once('.') {
        if !int_raw.is_empty()
            && !frac_raw.is_empty()
            && int_raw.bytes().all(|b| b.is_ascii_digit())
            && frac_raw.bytes().all(|b| b.is_ascii_digit())
        {
            return Ok(CanonicalNumber::Decimal {
                int_part: strip_leading_ascii_zeros(int_raw),
                frac_part: Some(frac_raw.to_string()),
            });
        }
        return Ok(CanonicalNumber::Label(trimmed.to_ascii_lowercase()));
    }
    if trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return Ok(CanonicalNumber::Decimal {
            int_part: strip_leading_ascii_zeros(trimmed),
            frac_part: None,
        });
    }
    Ok(CanonicalNumber::Label(trimmed.to_ascii_lowercase()))
}

fn validate_optional_meta_scalar(
    node: &CatalogNode,
    key: &str,
    label: &str,
) -> Result<Option<String>> {
    match node.domain_meta.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                Err(MonarrError::Policy(format!(
                    "empty {label} metadata on illustrated node"
                )))
            } else {
                Ok(Some(trimmed.to_owned()))
            }
        }
        Some(Value::Number(n)) => Ok(Some(n.to_string())),
        Some(_) => Err(MonarrError::Policy(format!(
            "ambiguous {label} metadata on illustrated node"
        ))),
    }
}

fn validate_optional_meta_str(
    node: &CatalogNode,
    key: &str,
    label: &str,
) -> Result<Option<String>> {
    match node.domain_meta.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                Err(MonarrError::Policy(format!(
                    "empty {label} metadata on illustrated node"
                )))
            } else {
                Ok(Some(trimmed.to_owned()))
            }
        }
        Some(_) => Err(MonarrError::Policy(format!(
            "ambiguous {label} metadata on illustrated node"
        ))),
    }
}

fn resolve_node_number(node: &CatalogNode) -> Result<Option<CanonicalNumber>> {
    if let Some(raw_label) = validate_optional_meta_scalar(node, "raw_label", "raw_label")? {
        return parse_canonical_number(&raw_label, "catalog target").map(Some);
    }
    let Some(idx) = node.index_number else {
        if node.secondary_index.is_some() {
            return Err(MonarrError::Policy(
                "illustrated target has secondary_index without index_number".into(),
            ));
        }
        return Ok(None);
    };
    if idx < 0 {
        return Err(MonarrError::Policy(
            "invalid negative index_number on illustrated target".into(),
        ));
    }
    let int_part = idx.to_string();
    let frac_part = match node.secondary_index {
        None => None,
        Some(sec) if sec >= 0 => Some(sec.to_string()),
        Some(_) => {
            return Err(MonarrError::Policy(
                "invalid negative secondary_index on illustrated target".into(),
            ));
        }
    };
    Ok(Some(CanonicalNumber::Decimal {
        int_part,
        frac_part,
    }))
}

fn validate_node_hierarchy<'a>(
    item: &CatalogItem,
    node: &'a CatalogNode,
    by_id: &HashMap<&'a str, &'a CatalogNode>,
) -> Result<Vec<&'a CatalogNode>> {
    if node.catalog_item_id != item.id {
        return Err(MonarrError::Policy(
            "illustrated target node belongs to a different catalog item".into(),
        ));
    }
    if !is_illustrated_occurrence_kind(node.node_kind) {
        return Err(MonarrError::Policy(
            "illustrated target node must be an issue or chapter".into(),
        ));
    }
    if !node.monitored {
        return Err(MonarrError::Policy(
            "illustrated target node is unmonitored".into(),
        ));
    }

    let mut visited = HashSet::new();
    visited.insert(node.id.as_str());
    let mut ancestors = Vec::new();
    let mut cursor = node;
    while let Some(parent_id) = cursor.parent_node_id.as_deref() {
        let trimmed = parent_id.trim();
        if trimmed.is_empty() {
            return Err(MonarrError::Policy(
                "illustrated node has empty parent_node_id".into(),
            ));
        }
        if !visited.insert(trimmed) {
            return Err(MonarrError::Policy(
                "cycle detected in illustrated catalog node hierarchy".into(),
            ));
        }
        let parent = by_id.get(trimmed).copied().ok_or_else(|| {
            MonarrError::Policy("missing parent node for illustrated target".into())
        })?;
        if parent.catalog_item_id != item.id {
            return Err(MonarrError::Policy(
                "parent node belongs to a different catalog item".into(),
            ));
        }
        if !parent.monitored {
            return Err(MonarrError::Policy("ancestor node is unmonitored".into()));
        }
        ancestors.push(parent);
        cursor = parent;
    }

    let edition_id = validate_optional_meta_str(node, "edition_id", "edition_id")?;
    if let (Some(parent_id), Some(meta_ed)) =
        (node.parent_node_id.as_deref(), edition_id.as_deref())
    {
        if parent_id.trim() != meta_ed {
            return Err(MonarrError::Policy(
                "illustrated target edition_id conflicts with parent_node_id".into(),
            ));
        }
    }
    if let Some(parent) = ancestors.first().copied() {
        if parent.node_kind == CatalogNodeKind::Edition {
            if let Some(parent_ed_id) =
                validate_optional_meta_str(parent, "edition_id", "edition_id")?
            {
                if parent_ed_id != parent.id {
                    return Err(MonarrError::Policy(
                        "illustrated edition edition_id conflicts with edition node".into(),
                    ));
                }
            }
        }
    }

    Ok(ancestors)
}

fn resolve_node_language(node: &CatalogNode, ancestors: &[&CatalogNode]) -> Result<Option<String>> {
    let mut resolved: Option<String> = None;

    if let Some(raw) = validate_optional_meta_str(node, "language", "language")? {
        let norm = normalize_iso_language(&raw).ok_or_else(|| {
            MonarrError::Policy("ambiguous language metadata on illustrated node".into())
        })?;
        if norm != "und" {
            resolved = Some(norm);
        }
    }

    for ancestor in ancestors {
        if let Some(raw) = validate_optional_meta_str(ancestor, "language", "language")? {
            let norm = normalize_iso_language(&raw).ok_or_else(|| {
                MonarrError::Policy("ambiguous language metadata on illustrated parent node".into())
            })?;
            if norm != "und" {
                match &resolved {
                    None => resolved = Some(norm),
                    Some(prev) if *prev != norm => {
                        return Err(MonarrError::Policy(
                            "illustrated target language conflicts with parent language".into(),
                        ));
                    }
                    Some(_) => {}
                }
            }
        }
    }

    Ok(resolved)
}

/// Resolve explicit `domain_meta["volume"]` only. Never treat `Edition.index_number`
/// (which orders editions/translations) as a volume number.
fn resolve_node_volume(
    node: &CatalogNode,
    ancestors: &[&CatalogNode],
) -> Result<Option<CanonicalNumber>> {
    let mut resolved: Option<CanonicalNumber> = None;

    if let Some(raw) = validate_optional_meta_scalar(node, "volume", "volume")? {
        resolved = Some(parse_canonical_number(&raw, "catalog volume")?);
    }

    for ancestor in ancestors {
        if let Some(raw) = validate_optional_meta_scalar(ancestor, "volume", "volume")? {
            let parsed = parse_canonical_number(&raw, "catalog parent volume")?;
            match &resolved {
                None => resolved = Some(parsed),
                Some(prev) if *prev != parsed => {
                    return Err(MonarrError::Policy(
                        "illustrated target volume conflicts with parent volume".into(),
                    ));
                }
                Some(_) => {}
            }
        }
    }

    Ok(resolved)
}

#[derive(Debug, Clone)]
struct TargetIdentityGroup {
    parent_node_id: Option<String>,
    edition_id: Option<String>,
    language: Option<String>,
    revision: Option<String>,
    volume: Option<CanonicalNumber>,
}

fn validate_illustrated_item_and_ids(item: &CatalogItem, ids: &[String]) -> Result<()> {
    if !is_illustrated_kind(item.kind) {
        return Err(MonarrError::Policy(
            "illustrated identity validation only supports comic and manga items".into(),
        ));
    }
    if !item.monitored {
        return Err(MonarrError::Policy("catalog item is unmonitored".into()));
    }
    if ids.is_empty() {
        return Err(MonarrError::Policy(
            "illustrated identity validation requires at least one target".into(),
        ));
    }

    let mut seen_ids = HashSet::with_capacity(ids.len());
    for id in ids {
        if id.trim().is_empty() {
            return Err(MonarrError::Policy("target ID cannot be empty".into()));
        }
        if !seen_ids.insert(id.as_str()) {
            return Err(MonarrError::Policy("repeated target ID".into()));
        }
    }
    Ok(())
}

fn resolve_single_target_group<'a>(
    item: &CatalogItem,
    by_id: &HashMap<&'a str, &'a CatalogNode>,
    id: &str,
) -> Result<(&'a CatalogNode, TargetIdentityGroup)> {
    let node = by_id
        .get(id)
        .copied()
        .ok_or_else(|| MonarrError::NotFound("catalog target node".into()))?;
    let ancestors = validate_node_hierarchy(item, node, by_id)?;
    let language = resolve_node_language(node, &ancestors)?;
    let volume = resolve_node_volume(node, &ancestors)?;
    let edition_id = validate_optional_meta_str(node, "edition_id", "edition_id")?;
    let revision = validate_optional_meta_scalar(node, "revision", "revision")?;
    let parent_node_id = node
        .parent_node_id
        .as_deref()
        .map(str::trim)
        .map(str::to_owned);

    Ok((
        node,
        TargetIdentityGroup {
            parent_node_id,
            edition_id,
            language,
            revision,
            volume,
        },
    ))
}

fn validate_target_group<'a>(
    item: &CatalogItem,
    nodes: &'a [CatalogNode],
    ids: &[String],
) -> Result<(Vec<&'a CatalogNode>, TargetIdentityGroup)> {
    validate_illustrated_item_and_ids(item, ids)?;

    let by_id: HashMap<&str, &CatalogNode> = nodes.iter().map(|n| (n.id.as_str(), n)).collect();
    let mut targets = Vec::with_capacity(ids.len());
    let mut common_group: Option<TargetIdentityGroup> = None;

    for id in ids {
        let (node, group) = resolve_single_target_group(item, &by_id, id.as_str())?;
        match &common_group {
            None => common_group = Some(group),
            Some(expected) => {
                if expected.parent_node_id != group.parent_node_id
                    || expected.edition_id != group.edition_id
                    || expected.language != group.language
                    || expected.revision != group.revision
                    || expected.volume != group.volume
                {
                    return Err(MonarrError::Policy(
                        "illustrated targets cannot cross parent, edition, language, revision, or volume"
                            .into(),
                    ));
                }
            }
        }
        targets.push(node);
    }

    let group = common_group.ok_or_else(|| {
        MonarrError::Policy("illustrated identity validation requires at least one target".into())
    })?;
    Ok((targets, group))
}

fn verify_comic_info_against_targets(
    item: &CatalogItem,
    targets: &[&CatalogNode],
    group: &TargetIdentityGroup,
    ci: &ComicInfoIdentity,
    require_explicit: bool,
) -> Result<()> {
    match clean_opt_str(ci.series.as_deref()) {
        None => {
            if require_explicit {
                return Err(MonarrError::Policy(
                    "ComicInfo.xml missing required series".into(),
                ));
            }
        }
        Some(actual_series) => {
            let actual_tokens = normalize_title_tokens(actual_series);
            let expected_tokens = normalize_title_tokens(&item.title);
            if actual_tokens.is_empty()
                || expected_tokens.is_empty()
                || actual_tokens != expected_tokens
            {
                return Err(MonarrError::Policy(
                    "ComicInfo.xml series conflicts with expected catalog title".into(),
                ));
            }
        }
    }

    match clean_opt_str(ci.language_iso.as_deref()) {
        None => {
            if require_explicit && group.language.is_some() {
                return Err(MonarrError::Policy(
                    "ComicInfo.xml missing required language".into(),
                ));
            }
        }
        Some(raw_lang) => {
            let norm = normalize_iso_language(raw_lang).ok_or_else(|| {
                MonarrError::Policy("ComicInfo.xml contains ambiguous language".into())
            })?;
            if require_explicit && group.language.is_some() && norm == "und" {
                return Err(MonarrError::Policy(
                    "ComicInfo.xml contains undetermined language".into(),
                ));
            }
            if let Some(expected_lang) = group.language.as_deref() {
                if norm != "und" && norm != expected_lang {
                    return Err(MonarrError::Policy(
                        "ComicInfo.xml language conflicts with expected catalog language".into(),
                    ));
                }
            }
        }
    }

    match (group.volume.as_ref(), clean_opt_str(ci.volume.as_deref())) {
        (Some(_), None) => {
            if require_explicit {
                return Err(MonarrError::Policy(
                    "ComicInfo.xml missing required volume".into(),
                ));
            }
        }
        (Some(expected_vol), Some(raw_vol)) => {
            let actual_vol = parse_canonical_number(raw_vol, "ComicInfo.xml volume")?;
            if actual_vol != *expected_vol {
                return Err(MonarrError::Policy(
                    "ComicInfo.xml volume conflicts with expected catalog volume".into(),
                ));
            }
        }
        (None, _) => {}
    }

    match clean_opt_str(ci.number.as_deref()) {
        None => {
            if require_explicit {
                return Err(MonarrError::Policy(
                    "ComicInfo.xml missing required number".into(),
                ));
            }
        }
        Some(raw_num) => {
            let actual_num = parse_canonical_number(raw_num, "ComicInfo.xml")?;
            if targets.len() == 1 {
                match resolve_node_number(targets[0])? {
                    Some(expected_num) => {
                        if actual_num != expected_num {
                            return Err(MonarrError::Policy(
                                "ComicInfo.xml number conflicts with expected catalog target"
                                    .into(),
                            ));
                        }
                    }
                    None => {
                        if require_explicit {
                            return Err(MonarrError::Policy(
                                "illustrated target missing issue or chapter number metadata"
                                    .into(),
                            ));
                        }
                    }
                }
            } else {
                for node in targets {
                    if let Some(expected_num) = resolve_node_number(node)? {
                        if actual_num != expected_num {
                            return Err(MonarrError::Policy(
                                "ComicInfo.xml single-issue number conflicts with multi-target selection"
                                    .into(),
                            ));
                        }
                    }
                }
            }
        }
    }

    Ok(())
}

/// Verify that a validated `ReaderValidationProof` matches the selected Comic/Manga
/// catalog target(s). When `require_explicit` is false, absent `ComicInfoIdentity`
/// fields (or non-CBZ proofs without pages) are allowed, but any present conflicting
/// known identity is fatal.
pub(crate) fn verify_illustrated_identity(
    item: &CatalogItem,
    nodes: &[CatalogNode],
    ids: &[String],
    proof: &ReaderValidationProof,
    require_explicit: bool,
) -> Result<()> {
    proof.validate()?;
    let (targets, group) = validate_target_group(item, nodes, ids)?;

    if proof.pages.is_none() {
        if require_explicit {
            return Err(MonarrError::Policy(
                "illustrated identity verification requires CBZ page proof".into(),
            ));
        }
        return Ok(());
    }

    let Some(ci) = proof.comic_info.as_ref() else {
        if require_explicit {
            return Err(MonarrError::Policy(
                "CBZ missing required ComicInfo.xml identity".into(),
            ));
        }
        return Ok(());
    };

    verify_comic_info_against_targets(item, &targets, &group, ci, require_explicit)
}

struct PackTargetSlot<'a> {
    node: &'a CatalogNode,
    group: TargetIdentityGroup,
    number: CanonicalNumber,
}

fn validate_illustrated_pack_targets<'a>(
    item: &CatalogItem,
    nodes: &'a [CatalogNode],
    ids: &[String],
) -> Result<Vec<PackTargetSlot<'a>>> {
    if !(MIN_PACK_ITEMS..=MAX_PACK_ITEMS).contains(&ids.len()) {
        return Err(MonarrError::Policy(format!(
            "illustrated pack slot resolution requires {MIN_PACK_ITEMS}..={MAX_PACK_ITEMS} targets"
        )));
    }
    validate_illustrated_item_and_ids(item, ids)?;

    let by_id: HashMap<&str, &CatalogNode> = nodes.iter().map(|n| (n.id.as_str(), n)).collect();
    let mut slots = Vec::with_capacity(ids.len());
    let mut seen_identities = HashSet::with_capacity(ids.len());

    for id in ids {
        let (node, group) = resolve_single_target_group(item, &by_id, id.as_str())?;
        let number = resolve_node_number(node)?.ok_or_else(|| {
            MonarrError::Policy(
                "illustrated pack target missing issue or chapter number metadata".into(),
            )
        })?;
        if !seen_identities.insert((number.clone(), group.language.clone(), group.volume.clone())) {
            return Err(MonarrError::Policy(
                "ambiguous illustrated pack target identity".into(),
            ));
        }
        slots.push(PackTargetSlot {
            node,
            group,
            number,
        });
    }

    Ok(slots)
}

/// Prove an exact one-to-one mapping between validated multi-issue/chapter Comic/Manga
/// slots and eligible regular CBZ candidate paths before any import publication.
pub(crate) async fn resolve_illustrated_pack_slots(
    mgr: &MediaManager,
    item: &CatalogItem,
    nodes: &[CatalogNode],
    ids: &[String],
    candidates: &[PathBuf],
    source_hash: &str,
) -> Result<HashMap<PathBuf, String>> {
    if source_hash.trim().is_empty() {
        return Err(MonarrError::Policy(
            "illustrated pack slot resolution requires a non-empty source hash".into(),
        ));
    }

    let slots = validate_illustrated_pack_targets(item, nodes, ids)?;
    if candidates.len() != slots.len() {
        return Err(MonarrError::Policy(
            "illustrated pack candidate count does not match selected target count".into(),
        ));
    }

    let validator = mgr.reader_validator().ok_or_else(|| {
        MonarrError::Policy(
            "reader validation proof unavailable; holding illustrated pack import".into(),
        )
    })?;

    let mut slots_by_number: HashMap<&CanonicalNumber, Vec<usize>> =
        HashMap::with_capacity(slots.len());
    for (idx, slot) in slots.iter().enumerate() {
        slots_by_number.entry(&slot.number).or_default().push(idx);
    }

    let mut seen_paths = HashSet::with_capacity(candidates.len());
    let mut seen_canonical = HashSet::with_capacity(candidates.len());
    #[cfg(unix)]
    let mut seen_inodes = HashSet::with_capacity(candidates.len());
    let mut matched_slots = HashSet::with_capacity(candidates.len());
    let mut resolved = HashMap::with_capacity(candidates.len());

    for candidate in candidates {
        if !seen_paths.insert(candidate.as_path()) {
            return Err(MonarrError::Policy(
                "repeated candidate file in illustrated pack".into(),
            ));
        }
        if is_cbr_path(candidate) {
            return Err(MonarrError::Policy(
                "CBR candidate held for confined archive handling; only verified CBZ archives may satisfy illustrated pack slots"
                    .into(),
            ));
        }
        if !is_cbz_path(candidate) {
            return Err(MonarrError::Policy(
                "illustrated pack candidate must be a CBZ file".into(),
            ));
        }

        let meta = tokio::fs::symlink_metadata(candidate).await?;
        if meta.file_type().is_symlink() {
            return Err(MonarrError::Policy(
                "illustrated pack candidate cannot be a symlink".into(),
            ));
        }
        if !meta.is_file() || meta.len() == 0 {
            return Err(MonarrError::Policy(
                "illustrated pack candidate must be a nonempty regular file".into(),
            ));
        }

        let canonical = tokio::fs::canonicalize(candidate).await?;
        if !seen_canonical.insert(canonical) {
            return Err(MonarrError::Policy(
                "repeated canonical file in illustrated pack".into(),
            ));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if meta.ino() != 0 && !seen_inodes.insert((meta.dev(), meta.ino())) {
                return Err(MonarrError::Policy(
                    "repeated file inode in illustrated pack".into(),
                ));
            }
        }

        let actual_sha256 = bounded_file_sha256(candidate, meta.len()).await?;
        let proof = mgr
            .run_reader_validation(validator.clone(), candidate.to_path_buf())
            .await?;
        proof.validate()?;
        if proof.source_sha256 != actual_sha256 {
            return Err(MonarrError::Policy(
                "CBZ reader validation proof SHA-256 mismatch".into(),
            ));
        }

        if proof.pages.is_none() {
            return Err(MonarrError::Policy(
                "illustrated pack candidate requires CBZ page proof".into(),
            ));
        }
        let ci = proof.comic_info.as_ref().ok_or_else(|| {
            MonarrError::Policy("CBZ pack candidate missing required ComicInfo.xml identity".into())
        })?;
        let raw_num = clean_opt_str(ci.number.as_deref()).ok_or_else(|| {
            MonarrError::Policy("CBZ pack candidate missing required ComicInfo.xml number".into())
        })?;
        let number_key = parse_canonical_number(raw_num, "ComicInfo.xml")?;

        let mut matching_slots = Vec::new();
        let mut first_number_err: Option<MonarrError> = None;
        let number_indices = slots_by_number
            .get(&number_key)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let number_candidates = number_indices.len();
        for &idx in number_indices {
            let slot = &slots[idx];
            match verify_comic_info_against_targets(item, &[slot.node], &slot.group, ci, true) {
                Ok(()) => matching_slots.push(idx),
                Err(err) if first_number_err.is_none() => first_number_err = Some(err),
                Err(_) => {}
            }
        }

        let slot_idx = match matching_slots.as_slice() {
            [] => {
                if number_candidates == 0 {
                    return Err(MonarrError::Policy(
                        "CBZ ComicInfo.xml number does not match any selected catalog target"
                            .into(),
                    ));
                }
                if number_candidates == 1 {
                    if let Some(err) = first_number_err {
                        return Err(err);
                    }
                }
                return Err(MonarrError::Policy(
                    "CBZ ComicInfo.xml identity conflicts with selected catalog targets".into(),
                ));
            }
            [idx] => *idx,
            _ => {
                return Err(MonarrError::Policy(
                    "ambiguous CBZ candidate matches multiple illustrated catalog targets".into(),
                ));
            }
        };

        if !matched_slots.insert(slot_idx) {
            return Err(MonarrError::Policy(
                "duplicate CBZ candidate for illustrated catalog target".into(),
            ));
        }

        resolved.insert(candidate.clone(), slots[slot_idx].node.id.clone());
    }

    if resolved.len() != slots.len() {
        return Err(MonarrError::Policy(
            "illustrated pack slot resolution remained incomplete".into(),
        ));
    }

    Ok(resolved)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use monarr_clients::TransferRouter;
    use monarr_core::config::MediaConfig;
    use monarr_core::reader_proof::VerifiedReaderPage;
    use monarr_core::{EventBus, ImportMode, NodeStatus};
    use monarr_db::Database;
    use monarr_indexers::IndexerHub;
    use monarr_storage::StorageEngine;
    use std::sync::Arc;

    fn sha256_hex(data: &[u8]) -> String {
        let mut hasher = Sha256Hasher::new();
        hasher.update(data);
        hasher.finalize_hex()
    }

    fn make_test_mgr(db: &Database) -> Result<MediaManager> {
        let events = EventBus::default();
        Ok(MediaManager::new(
            MediaConfig::default(),
            ImportMode::Hardlink,
            db.clone(),
            StorageEngine::new(db.clone()),
            IndexerHub::from_configs(&[], db.clone(), events.clone())?,
            TransferRouter::new(Default::default()),
            events,
        ))
    }

    fn sample_page() -> VerifiedReaderPage {
        VerifiedReaderPage {
            page_index: 1,
            width: 800,
            height: 1200,
            encoded_sha256: "a".repeat(64),
            rgba_sha256: "b".repeat(64),
        }
    }

    fn build_cbz_with_comic_info(
        series: Option<&str>,
        number: Option<&str>,
        volume: Option<&str>,
        language_iso: Option<&str>,
    ) -> Vec<u8> {
        let mut fields = String::new();
        if let Some(s) = series {
            fields.push_str(&format!("<Series>{s}</Series>"));
        }
        if let Some(n) = number {
            fields.push_str(&format!("<Number>{n}</Number>"));
        }
        if let Some(v) = volume {
            fields.push_str(&format!("<Volume>{v}</Volume>"));
        }
        if let Some(l) = language_iso {
            fields.push_str(&format!("<LanguageISO>{l}</LanguageISO>"));
        }
        let xml = format!("<ComicInfo><PageCount>1</PageCount>{fields}</ComicInfo>");
        let (data, name) = (xml.as_bytes(), b"ComicInfo.xml");
        let crc = !data.iter().fold(0xffff_ffffu32, |c, &b| {
            (0..8).fold(c ^ u32::from(b), |x, _| {
                if x & 1 != 0 {
                    (x >> 1) ^ 0xedb8_8320
                } else {
                    x >> 1
                }
            })
        });
        let (len, nlen) = (data.len() as u32, name.len() as u16);
        let mut out = Vec::with_capacity(98 + name.len() * 2 + data.len());
        for w in [
            0x0403_4b50u32.to_le_bytes().as_slice(),
            &20u16.to_le_bytes(),
            &0u64.to_le_bytes(),
            &crc.to_le_bytes(),
            &len.to_le_bytes(),
            &len.to_le_bytes(),
            &nlen.to_le_bytes(),
            &0u16.to_le_bytes(),
            name,
            data,
        ] {
            out.extend_from_slice(w);
        }
        let cd_offset = out.len() as u32;
        for w in [
            0x0201_4b50u32.to_le_bytes().as_slice(),
            &20u16.to_le_bytes(),
            &20u16.to_le_bytes(),
            &0u64.to_le_bytes(),
            &crc.to_le_bytes(),
            &len.to_le_bytes(),
            &len.to_le_bytes(),
            &nlen.to_le_bytes(),
            &0u64.to_le_bytes(),
            &0u64.to_le_bytes(),
            name,
        ] {
            out.extend_from_slice(w);
        }
        let cd_size = (out.len() as u32) - cd_offset;
        for w in [
            0x0605_4b50u32.to_le_bytes().as_slice(),
            &0u32.to_le_bytes(),
            &1u16.to_le_bytes(),
            &1u16.to_le_bytes(),
            &cd_size.to_le_bytes(),
            &cd_offset.to_le_bytes(),
            &0u16.to_le_bytes(),
        ] {
            out.extend_from_slice(w);
        }
        out
    }

    fn make_manga_item(library_root: PathBuf) -> CatalogItem {
        let now = Utc::now();
        CatalogItem {
            id: "manga-example".into(),
            kind: MediaKind::Manga,
            title: "Example Manga".into(),
            year: Some(2024),
            external_id: None,
            monitored: true,
            quality_profile: "cbz-hq".into(),
            root_path: library_root,
            status: "wanted".into(),
            metadata_json: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        }
    }

    fn make_manga_nodes(item_id: &str) -> (Vec<CatalogNode>, Vec<String>) {
        let now = Utc::now();
        // Edition index_number=2 must never be confused with volume=2.
        let edition = CatalogNode {
            id: "ed-en".into(),
            catalog_item_id: item_id.into(),
            node_kind: CatalogNodeKind::Edition,
            parent_node_id: None,
            index_number: Some(2),
            secondary_index: None,
            monitored: true,
            title: "English Translation".into(),
            air_or_release_at: None,
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: serde_json::json!({
                "language": "en",
                "edition_id": "ed-en",
            }),
            created_at: now,
            updated_at: now,
        };
        let specs = [
            ("manga-ch10", 10, None, Some("10")),
            ("manga-ch10_5", 10, Some(5), None),
            ("manga-ch1a", 1, None, Some("1A")),
        ];
        let mut nodes = vec![edition];
        let mut ids = Vec::new();
        for (id, idx, sec, raw_label) in specs {
            ids.push(id.to_string());
            let mut meta = serde_json::json!({
                "language": "en",
                "edition_id": "ed-en",
            });
            if let Some(lbl) = raw_label {
                meta["raw_label"] = Value::String(lbl.to_string());
            }
            nodes.push(CatalogNode {
                id: id.into(),
                catalog_item_id: item_id.into(),
                node_kind: CatalogNodeKind::Chapter,
                parent_node_id: Some("ed-en".into()),
                index_number: Some(idx),
                secondary_index: sec,
                monitored: true,
                title: format!("Chapter {id}"),
                air_or_release_at: None,
                status: NodeStatus::Wanted,
                cutoff_met: false,
                domain_meta: meta,
                created_at: now,
                updated_at: now,
            });
        }
        (nodes, ids)
    }

    fn install_mock_cbz_validator(
        mgr: &MediaManager,
        entries: Vec<(PathBuf, ComicInfoIdentity)>,
        override_sha: Option<(PathBuf, String)>,
    ) {
        let map: HashMap<PathBuf, ComicInfoIdentity> = entries.into_iter().collect();
        mgr.set_reader_proof_validator(Arc::new(move |path: &Path| {
            let bytes = std::fs::read(path)?;
            let source_sha256 = match &override_sha {
                Some((target, bad_sha)) if target == path => bad_sha.clone(),
                _ => sha256_hex(&bytes),
            };
            let comic_info = map.get(path).cloned();
            Ok(ReaderValidationProof {
                source_sha256,
                pages: Some(vec![sample_page()]),
                comic_info,
            })
        }));
    }

    #[tokio::test]
    async fn illustrated_pack_resolves_cbz_slots_for_10_10_5_and_1a_ignoring_filenames(
    ) -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = Database::open(&dir.path().join("monarr.db"))?;
        let mgr = make_test_mgr(&db)?;
        let item = make_manga_item(dir.path().join("manga"));
        let (nodes, ids) = make_manga_nodes(&item.id);

        // Intentionally misleading filenames and order.
        let p_10_5 = dir.path().join("00-wrong-ch1.cbz");
        let p_1a = dir.path().join("99-wrong-ch10.cbz");
        let p_10 = dir.path().join("50-wrong-ch10_5.cbz");

        std::fs::write(
            &p_10_5,
            build_cbz_with_comic_info(Some("Example Manga"), Some("10.5"), Some("1"), Some("eng")),
        )?;
        std::fs::write(
            &p_1a,
            build_cbz_with_comic_info(Some("Example Manga"), Some("1a"), Some("1"), Some("en")),
        )?;
        std::fs::write(
            &p_10,
            build_cbz_with_comic_info(Some("Example Manga"), Some("010"), Some("1"), Some("en-US")),
        )?;

        install_mock_cbz_validator(
            &mgr,
            vec![
                (
                    p_10_5.clone(),
                    ComicInfoIdentity {
                        series: Some("Example Manga".into()),
                        number: Some("10.5".into()),
                        volume: Some("1".into()),
                        language_iso: Some("eng".into()),
                    },
                ),
                (
                    p_1a.clone(),
                    ComicInfoIdentity {
                        series: Some("Example Manga".into()),
                        number: Some("1a".into()),
                        volume: Some("1".into()),
                        language_iso: Some("en".into()),
                    },
                ),
                (
                    p_10.clone(),
                    ComicInfoIdentity {
                        series: Some("Example Manga".into()),
                        number: Some("010".into()),
                        volume: Some("1".into()),
                        language_iso: Some("en-US".into()),
                    },
                ),
            ],
            None,
        );

        let mapping = resolve_illustrated_pack_slots(
            &mgr,
            &item,
            &nodes,
            &ids,
            &[p_10_5.clone(), p_1a.clone(), p_10.clone()],
            "pack-hash-1",
        )
        .await?;

        assert_eq!(mapping.len(), 3);
        assert_eq!(mapping.get(&p_10).map(String::as_str), Some("manga-ch10"));
        assert_eq!(
            mapping.get(&p_10_5).map(String::as_str),
            Some("manga-ch10_5")
        );
        assert_eq!(mapping.get(&p_1a).map(String::as_str), Some("manga-ch1a"));

        Ok(())
    }

    #[tokio::test]
    async fn illustrated_pack_rejects_mismatches_aliases_symlinks_hardlinks_and_bad_sha(
    ) -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = Database::open(&dir.path().join("monarr.db"))?;
        let mgr = make_test_mgr(&db)?;
        let item = make_manga_item(dir.path().join("manga"));
        let (mut nodes, ids) = make_manga_nodes(&item.id);
        nodes[1].domain_meta["volume"] = serde_json::json!(1);
        nodes[2].domain_meta["volume"] = serde_json::json!(1);
        nodes[3].domain_meta["volume"] = serde_json::json!(1);

        let p_10 = dir.path().join("ch10.cbz");
        let p_10_5 = dir.path().join("ch10_5.cbz");
        let p_1a = dir.path().join("ch1a.cbz");
        let p_cbr = dir.path().join("ch1a.cbr");
        let p_dup_10 = dir.path().join("ch10-dup.cbz");
        let p_bad_series = dir.path().join("ch1a-bad-series.cbz");
        let p_bad_lang = dir.path().join("ch1a-bad-lang.cbz");
        let p_bad_vol = dir.path().join("ch1a-bad-vol.cbz");
        let p_conflated = dir.path().join("ch1a-conflated-1.cbz");
        let p_bad_sha = dir.path().join("ch1a-bad-sha.cbz");

        for p in [
            &p_10,
            &p_10_5,
            &p_1a,
            &p_cbr,
            &p_dup_10,
            &p_bad_series,
            &p_bad_lang,
            &p_bad_vol,
            &p_conflated,
            &p_bad_sha,
        ] {
            std::fs::write(p, b"cbz-payload")?;
        }

        let id_10 = ComicInfoIdentity {
            series: Some("Example Manga".into()),
            number: Some("10".into()),
            volume: Some("1".into()),
            language_iso: Some("en".into()),
        };
        let id_10_5 = ComicInfoIdentity {
            series: Some("Example Manga".into()),
            number: Some("10.5".into()),
            volume: Some("1".into()),
            language_iso: Some("en".into()),
        };
        let id_1a = ComicInfoIdentity {
            series: Some("Example Manga".into()),
            number: Some("1A".into()),
            volume: Some("1".into()),
            language_iso: Some("en".into()),
        };

        install_mock_cbz_validator(
            &mgr,
            vec![
                (p_10.clone(), id_10.clone()),
                (p_10_5.clone(), id_10_5),
                (p_1a.clone(), id_1a.clone()),
                (p_dup_10.clone(), id_10),
                (
                    p_bad_series.clone(),
                    ComicInfoIdentity {
                        series: Some("Other Series".into()),
                        ..id_1a.clone()
                    },
                ),
                (
                    p_bad_lang.clone(),
                    ComicInfoIdentity {
                        language_iso: Some("es".into()),
                        ..id_1a.clone()
                    },
                ),
                (
                    p_bad_vol.clone(),
                    ComicInfoIdentity {
                        volume: Some("2".into()),
                        ..id_1a.clone()
                    },
                ),
                (
                    p_conflated.clone(),
                    ComicInfoIdentity {
                        number: Some("1".into()),
                        ..id_1a.clone()
                    },
                ),
                (p_bad_sha.clone(), id_1a),
            ],
            Some((p_bad_sha.clone(), "0".repeat(64))),
        );

        // Non-CBZ candidate rejected.
        assert!(matches!(
            resolve_illustrated_pack_slots(
                &mgr,
                &item,
                &nodes,
                &ids,
                &[p_10.clone(), p_10_5.clone(), p_cbr],
                "pack-hash",
            )
            .await,
            Err(MonarrError::Policy(_))
        ));

        // Duplicate slot rejected.
        assert!(matches!(
            resolve_illustrated_pack_slots(
                &mgr,
                &item,
                &nodes,
                &ids,
                &[p_10.clone(), p_10_5.clone(), p_dup_10],
                "pack-hash",
            )
            .await,
            Err(MonarrError::Policy(_))
        ));

        // Mismatched series, language, volume, and conflated 1 vs 1A rejected.
        for bad in [p_bad_series, p_bad_lang, p_bad_vol, p_conflated] {
            assert!(matches!(
                resolve_illustrated_pack_slots(
                    &mgr,
                    &item,
                    &nodes,
                    &ids,
                    &[p_10.clone(), p_10_5.clone(), bad],
                    "pack-hash",
                )
                .await,
                Err(MonarrError::Policy(_))
            ));
        }

        // Exact worker SHA mismatch rejected.
        assert!(resolve_illustrated_pack_slots(
            &mgr,
            &item,
            &nodes,
            &ids,
            &[p_10.clone(), p_10_5.clone(), p_bad_sha],
            "pack-hash",
        )
        .await
        .is_err());

        // Path alias reuse rejected.
        let alias_1a = dir.path().join(".").join("ch1a.cbz");
        assert!(matches!(
            resolve_illustrated_pack_slots(
                &mgr,
                &item,
                &nodes,
                &ids,
                &[p_10.clone(), p_1a.clone(), alias_1a],
                "pack-hash",
            )
            .await,
            Err(MonarrError::Policy(_))
        ));

        #[cfg(unix)]
        {
            // Symlink rejected.
            let sym_1a = dir.path().join("ch1a-sym.cbz");
            std::os::unix::fs::symlink(&p_1a, &sym_1a)?;
            assert!(matches!(
                resolve_illustrated_pack_slots(
                    &mgr,
                    &item,
                    &nodes,
                    &ids,
                    &[p_10.clone(), p_10_5.clone(), sym_1a],
                    "pack-hash",
                )
                .await,
                Err(MonarrError::Policy(_))
            ));

            // Hardlink reuse rejected.
            let hard_1a = dir.path().join("ch1a-hard.cbz");
            std::fs::hard_link(&p_1a, &hard_1a)?;
            assert!(matches!(
                resolve_illustrated_pack_slots(
                    &mgr,
                    &item,
                    &nodes,
                    &ids,
                    &[p_10, p_1a, hard_1a],
                    "pack-hash",
                )
                .await,
                Err(MonarrError::Policy(_))
            ));
        }

        Ok(())
    }

    #[test]
    fn verify_illustrated_identity_handles_single_explicit_and_multi_target_trades() {
        let item = make_manga_item(PathBuf::from("/tmp/manga"));
        let (nodes, ids) = make_manga_nodes(&item.id);
        let single_id = vec![ids[1].clone()]; // manga-ch10_5

        // Absent fields allowed when require_explicit = false.
        let partial_proof = ReaderValidationProof {
            source_sha256: "f".repeat(64),
            pages: Some(vec![sample_page()]),
            comic_info: Some(ComicInfoIdentity {
                series: Some("Example Manga".into()),
                number: None,
                volume: None,
                language_iso: None,
            }),
        };
        assert!(
            verify_illustrated_identity(&item, &nodes, &single_id, &partial_proof, false).is_ok()
        );
        assert!(
            verify_illustrated_identity(&item, &nodes, &single_id, &partial_proof, true).is_err()
        );

        // Conflating 10.5 with 10.50 or 10 is fatal even when require_explicit = false.
        for bad_num in ["10", "10.50"] {
            let bad_proof = ReaderValidationProof {
                source_sha256: "f".repeat(64),
                pages: Some(vec![sample_page()]),
                comic_info: Some(ComicInfoIdentity {
                    series: Some("Example Manga".into()),
                    number: Some(bad_num.into()),
                    volume: Some("1".into()),
                    language_iso: Some("en".into()),
                }),
            };
            assert!(
                verify_illustrated_identity(&item, &nodes, &single_id, &bad_proof, false).is_err()
            );
        }

        // Explicit multi-target trade with no number is allowed when require_explicit = false.
        let trade_proof = ReaderValidationProof {
            source_sha256: "f".repeat(64),
            pages: Some(vec![sample_page()]),
            comic_info: Some(ComicInfoIdentity {
                series: Some("Example Manga".into()),
                number: None,
                volume: None,
                language_iso: Some("en".into()),
            }),
        };
        assert!(verify_illustrated_identity(&item, &nodes, &ids, &trade_proof, false).is_ok());

        // Multi-target trade with a conflicting single-issue number is rejected.
        let single_num_trade_proof = ReaderValidationProof {
            source_sha256: "f".repeat(64),
            pages: Some(vec![sample_page()]),
            comic_info: Some(ComicInfoIdentity {
                series: Some("Example Manga".into()),
                number: Some("10".into()),
                volume: None,
                language_iso: Some("en".into()),
            }),
        };
        assert!(
            verify_illustrated_identity(&item, &nodes, &ids, &single_num_trade_proof, false)
                .is_err()
        );
    }

    #[tokio::test]
    async fn illustrated_pack_resolves_dual_language_same_number_and_rejects_conflicts(
    ) -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = Database::open(&dir.path().join("monarr.db"))?;
        let mgr = make_test_mgr(&db)?;
        let item = make_manga_item(dir.path().join("manga"));
        let now = Utc::now();

        let nodes = vec![
            CatalogNode {
                id: "ed-en".into(),
                catalog_item_id: item.id.clone(),
                node_kind: CatalogNodeKind::Edition,
                parent_node_id: None,
                index_number: Some(1),
                secondary_index: None,
                monitored: true,
                title: "English".into(),
                air_or_release_at: None,
                status: NodeStatus::Wanted,
                cutoff_met: false,
                domain_meta: serde_json::json!({ "language": "en", "edition_id": "ed-en" }),
                created_at: now,
                updated_at: now,
            },
            CatalogNode {
                id: "manga-ch1-en".into(),
                catalog_item_id: item.id.clone(),
                node_kind: CatalogNodeKind::Chapter,
                parent_node_id: Some("ed-en".into()),
                index_number: Some(1),
                secondary_index: None,
                monitored: true,
                title: "Chapter 1 (EN)".into(),
                air_or_release_at: None,
                status: NodeStatus::Wanted,
                cutoff_met: false,
                domain_meta: serde_json::json!({ "language": "en", "edition_id": "ed-en" }),
                created_at: now,
                updated_at: now,
            },
            CatalogNode {
                id: "ed-es".into(),
                catalog_item_id: item.id.clone(),
                node_kind: CatalogNodeKind::Edition,
                parent_node_id: None,
                index_number: Some(2),
                secondary_index: None,
                monitored: true,
                title: "Spanish".into(),
                air_or_release_at: None,
                status: NodeStatus::Wanted,
                cutoff_met: false,
                domain_meta: serde_json::json!({ "language": "es", "edition_id": "ed-es" }),
                created_at: now,
                updated_at: now,
            },
            CatalogNode {
                id: "manga-ch1-es".into(),
                catalog_item_id: item.id.clone(),
                node_kind: CatalogNodeKind::Chapter,
                parent_node_id: Some("ed-es".into()),
                index_number: Some(1),
                secondary_index: None,
                monitored: true,
                title: "Capitulo 1 (ES)".into(),
                air_or_release_at: None,
                status: NodeStatus::Wanted,
                cutoff_met: false,
                domain_meta: serde_json::json!({ "language": "es", "edition_id": "ed-es" }),
                created_at: now,
                updated_at: now,
            },
        ];
        let ids = vec!["manga-ch1-en".to_string(), "manga-ch1-es".to_string()];

        let p_en = dir.path().join("opaque_b.cbz");
        let p_es = dir.path().join("opaque_a.cbz");
        let p_en_dup = dir.path().join("opaque_dup_en.cbz");
        let p_missing_lang = dir.path().join("opaque_no_lang.cbz");
        let p_wrong_lang = dir.path().join("opaque_fr.cbz");

        for p in [&p_en, &p_es, &p_en_dup, &p_missing_lang, &p_wrong_lang] {
            std::fs::write(p, b"dual-lang-cbz")?;
        }

        install_mock_cbz_validator(
            &mgr,
            vec![
                (
                    p_en.clone(),
                    ComicInfoIdentity {
                        series: Some("Example Manga".into()),
                        number: Some("1".into()),
                        volume: None,
                        language_iso: Some("en".into()),
                    },
                ),
                (
                    p_es.clone(),
                    ComicInfoIdentity {
                        series: Some("Example Manga".into()),
                        number: Some("1".into()),
                        volume: None,
                        language_iso: Some("es".into()),
                    },
                ),
                (
                    p_en_dup.clone(),
                    ComicInfoIdentity {
                        series: Some("Example Manga".into()),
                        number: Some("1".into()),
                        volume: None,
                        language_iso: Some("en".into()),
                    },
                ),
                (
                    p_missing_lang.clone(),
                    ComicInfoIdentity {
                        series: Some("Example Manga".into()),
                        number: Some("1".into()),
                        volume: None,
                        language_iso: None,
                    },
                ),
                (
                    p_wrong_lang.clone(),
                    ComicInfoIdentity {
                        series: Some("Example Manga".into()),
                        number: Some("1".into()),
                        volume: None,
                        language_iso: Some("fr".into()),
                    },
                ),
            ],
            None,
        );

        let mapping = resolve_illustrated_pack_slots(
            &mgr,
            &item,
            &nodes,
            &ids,
            &[p_es.clone(), p_en.clone()],
            "dual-lang-hash",
        )
        .await?;
        assert_eq!(mapping.len(), 2);
        assert_eq!(mapping.get(&p_en).map(String::as_str), Some("manga-ch1-en"));
        assert_eq!(mapping.get(&p_es).map(String::as_str), Some("manga-ch1-es"));

        for bad in [
            vec![p_en.clone(), p_en_dup],
            vec![p_en.clone(), p_missing_lang],
            vec![p_en.clone(), p_wrong_lang],
            vec![p_en.clone(), dir.path().join(".").join("opaque_b.cbz")],
        ] {
            assert!(matches!(
                resolve_illustrated_pack_slots(&mgr, &item, &nodes, &ids, &bad, "dual-lang-hash",)
                    .await,
                Err(MonarrError::Policy(_))
            ));
        }

        // Non-pack multi-target trade verification still rejects mixed-language selections.
        let trade_proof = ReaderValidationProof {
            source_sha256: "f".repeat(64),
            pages: Some(vec![sample_page()]),
            comic_info: Some(ComicInfoIdentity {
                series: Some("Example Manga".into()),
                number: None,
                volume: None,
                language_iso: Some("en".into()),
            }),
        };
        assert!(verify_illustrated_identity(&item, &nodes, &ids, &trade_proof, false).is_err());

        Ok(())
    }

    #[test]
    fn verify_illustrated_identity_require_explicit_rejects_missing_volume_unnumbered_and_mixed_editions(
    ) {
        let item = make_manga_item(PathBuf::from("/tmp/manga"));
        let now = Utc::now();
        let (mut nodes, ids) = make_manga_nodes(&item.id);
        let numbered_id = vec![ids[0].clone()]; // manga-ch10 under ed-en (index_number=2, no volume)

        // Edition index_number=2 is not treated as volume when domain_meta["volume"] is absent.
        let no_vol_proof = ReaderValidationProof {
            source_sha256: "f".repeat(64),
            pages: Some(vec![sample_page()]),
            comic_info: Some(ComicInfoIdentity {
                series: Some("Example Manga".into()),
                number: Some("10".into()),
                volume: None,
                language_iso: Some("en".into()),
            }),
        };
        assert!(
            verify_illustrated_identity(&item, &nodes, &numbered_id, &no_vol_proof, true).is_ok()
        );
        let vol1_proof = ReaderValidationProof {
            source_sha256: "f".repeat(64),
            pages: Some(vec![sample_page()]),
            comic_info: Some(ComicInfoIdentity {
                series: Some("Example Manga".into()),
                number: Some("10".into()),
                volume: Some("1".into()),
                language_iso: Some("en".into()),
            }),
        };
        assert!(
            verify_illustrated_identity(&item, &nodes, &numbered_id, &vol1_proof, true).is_ok()
        );

        // Explicit target volume requires embedded volume in require_explicit mode.
        nodes[1].domain_meta["volume"] = serde_json::json!(3);
        assert!(
            verify_illustrated_identity(&item, &nodes, &numbered_id, &no_vol_proof, false).is_ok()
        );
        assert!(matches!(
            verify_illustrated_identity(&item, &nodes, &numbered_id, &no_vol_proof, true),
            Err(MonarrError::Policy(_))
        ));
        let vol3_proof = ReaderValidationProof {
            source_sha256: "f".repeat(64),
            pages: Some(vec![sample_page()]),
            comic_info: Some(ComicInfoIdentity {
                series: Some("Example Manga".into()),
                number: Some("10".into()),
                volume: Some("03".into()),
                language_iso: Some("en".into()),
            }),
        };
        assert!(
            verify_illustrated_identity(&item, &nodes, &numbered_id, &vol3_proof, true).is_ok()
        );

        // Single unnumbered target must never count in require_explicit mode.
        nodes.push(CatalogNode {
            id: "manga-unnumbered".into(),
            catalog_item_id: item.id.clone(),
            node_kind: CatalogNodeKind::Chapter,
            parent_node_id: Some("ed-en".into()),
            index_number: None,
            secondary_index: None,
            monitored: true,
            title: "Special".into(),
            air_or_release_at: None,
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: serde_json::json!({ "language": "en", "edition_id": "ed-en" }),
            created_at: now,
            updated_at: now,
        });
        let unnumbered_id = vec!["manga-unnumbered".to_string()];
        assert!(
            verify_illustrated_identity(&item, &nodes, &unnumbered_id, &no_vol_proof, false)
                .is_ok()
        );
        assert!(matches!(
            verify_illustrated_identity(&item, &nodes, &unnumbered_id, &no_vol_proof, true),
            Err(MonarrError::Policy(_))
        ));

        // Mixed Edition groups for a single trade are rejected even when language matches.
        nodes.push(CatalogNode {
            id: "ed-en-alt".into(),
            catalog_item_id: item.id.clone(),
            node_kind: CatalogNodeKind::Edition,
            parent_node_id: None,
            index_number: Some(3),
            secondary_index: None,
            monitored: true,
            title: "English Alt".into(),
            air_or_release_at: None,
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: serde_json::json!({ "language": "en", "edition_id": "ed-en-alt" }),
            created_at: now,
            updated_at: now,
        });
        nodes.push(CatalogNode {
            id: "manga-ch11-alt".into(),
            catalog_item_id: item.id.clone(),
            node_kind: CatalogNodeKind::Chapter,
            parent_node_id: Some("ed-en-alt".into()),
            index_number: Some(11),
            secondary_index: None,
            monitored: true,
            title: "Chapter 11".into(),
            air_or_release_at: None,
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: serde_json::json!({ "language": "en", "edition_id": "ed-en-alt" }),
            created_at: now,
            updated_at: now,
        });
        let mixed_edition_ids = vec![ids[1].clone(), "manga-ch11-alt".to_string()];
        let trade_proof = ReaderValidationProof {
            source_sha256: "f".repeat(64),
            pages: Some(vec![sample_page()]),
            comic_info: Some(ComicInfoIdentity {
                series: Some("Example Manga".into()),
                number: None,
                volume: None,
                language_iso: Some("en".into()),
            }),
        };
        assert!(matches!(
            verify_illustrated_identity(&item, &nodes, &mixed_edition_ids, &trade_proof, false),
            Err(MonarrError::Policy(_))
        ));
    }

    #[tokio::test]
    async fn illustrated_pack_rejects_missing_embedded_volume_when_target_has_explicit_volume(
    ) -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = Database::open(&dir.path().join("monarr.db"))?;
        let mgr = make_test_mgr(&db)?;
        let item = make_manga_item(dir.path().join("manga"));
        let (mut nodes, ids) = make_manga_nodes(&item.id);
        nodes[1].domain_meta["volume"] = serde_json::json!(1);
        nodes[2].domain_meta["volume"] = serde_json::json!(1);
        nodes[3].domain_meta["volume"] = serde_json::json!(1);

        let p_10 = dir.path().join("ch10.cbz");
        let p_10_5 = dir.path().join("ch10_5.cbz");
        let p_1a_no_vol = dir.path().join("ch1a_no_vol.cbz");
        for p in [&p_10, &p_10_5, &p_1a_no_vol] {
            std::fs::write(p, b"cbz-payload")?;
        }

        install_mock_cbz_validator(
            &mgr,
            vec![
                (
                    p_10.clone(),
                    ComicInfoIdentity {
                        series: Some("Example Manga".into()),
                        number: Some("10".into()),
                        volume: Some("1".into()),
                        language_iso: Some("en".into()),
                    },
                ),
                (
                    p_10_5.clone(),
                    ComicInfoIdentity {
                        series: Some("Example Manga".into()),
                        number: Some("10.5".into()),
                        volume: Some("1".into()),
                        language_iso: Some("en".into()),
                    },
                ),
                (
                    p_1a_no_vol.clone(),
                    ComicInfoIdentity {
                        series: Some("Example Manga".into()),
                        number: Some("1A".into()),
                        volume: None,
                        language_iso: Some("en".into()),
                    },
                ),
            ],
            None,
        );

        assert!(matches!(
            resolve_illustrated_pack_slots(
                &mgr,
                &item,
                &nodes,
                &ids,
                &[p_10, p_10_5, p_1a_no_vol],
                "pack-missing-vol",
            )
            .await,
            Err(MonarrError::Policy(_))
        ));

        Ok(())
    }

    #[tokio::test]
    async fn illustrated_pack_special_editions_annuals_and_cbr_hold_preserve_distinct_slots(
    ) -> Result<()> {
        // Distinct canonical numbering for issue 0, 1/2, 1, 1A, Annual 1, Special 1, 10, 10.5.
        let labels = ["0", "1/2", "1", "1A", "Annual 1", "Special 1", "10", "10.5"];
        let parsed: HashSet<CanonicalNumber> = labels
            .iter()
            .map(|lbl| parse_canonical_number(lbl, "special edition").unwrap())
            .collect();
        assert_eq!(parsed.len(), labels.len());
        // Leading zeros normalize for pure integers (`01` == `1`) without colliding with `1A` or `1/2`.
        assert_eq!(
            parse_canonical_number("01", "issue").unwrap(),
            parse_canonical_number("1", "issue").unwrap()
        );
        assert_ne!(
            parse_canonical_number("1", "issue").unwrap(),
            parse_canonical_number("1A", "issue").unwrap()
        );

        let dir = tempfile::tempdir()?;
        let db = Database::open(&dir.path().join("monarr.db"))?;
        let mgr = make_test_mgr(&db)?;
        let item = make_manga_item(dir.path().join("comics"));
        let now = Utc::now();

        let nodes = vec![
            CatalogNode {
                id: "ed-specials".into(),
                catalog_item_id: item.id.clone(),
                node_kind: CatalogNodeKind::Edition,
                parent_node_id: None,
                index_number: Some(1),
                secondary_index: None,
                monitored: true,
                title: "Main Run".into(),
                air_or_release_at: None,
                status: NodeStatus::Wanted,
                cutoff_met: false,
                domain_meta: serde_json::json!({ "language": "en", "edition_id": "ed-specials" }),
                created_at: now,
                updated_at: now,
            },
            CatalogNode {
                id: "iss-annual-1".into(),
                catalog_item_id: item.id.clone(),
                node_kind: CatalogNodeKind::Issue,
                parent_node_id: Some("ed-specials".into()),
                index_number: Some(901),
                secondary_index: None,
                monitored: true,
                title: "Annual 1".into(),
                air_or_release_at: None,
                status: NodeStatus::Wanted,
                cutoff_met: false,
                domain_meta: serde_json::json!({
                    "language": "en",
                    "edition_id": "ed-specials",
                    "raw_label": "Annual 1"
                }),
                created_at: now,
                updated_at: now,
            },
            CatalogNode {
                id: "iss-special-1".into(),
                catalog_item_id: item.id.clone(),
                node_kind: CatalogNodeKind::Issue,
                parent_node_id: Some("ed-specials".into()),
                index_number: Some(902),
                secondary_index: None,
                monitored: true,
                title: "Special 1".into(),
                air_or_release_at: None,
                status: NodeStatus::Wanted,
                cutoff_met: false,
                domain_meta: serde_json::json!({
                    "language": "en",
                    "edition_id": "ed-specials",
                    "raw_label": "Special 1"
                }),
                created_at: now,
                updated_at: now,
            },
        ];
        let ids = vec!["iss-annual-1".to_string(), "iss-special-1".to_string()];

        let p_annual = dir.path().join("annual1.cbz");
        let p_special = dir.path().join("special1.cbz");
        let p_cbr = dir.path().join("special1.cbr");
        std::fs::write(&p_annual, b"cbz-annual")?;
        std::fs::write(&p_special, b"cbz-special")?;
        std::fs::write(&p_cbr, b"Rar!\x1a\x07\x01\x00cbr-payload")?;

        install_mock_cbz_validator(
            &mgr,
            vec![
                (
                    p_annual.clone(),
                    ComicInfoIdentity {
                        series: Some("Example Manga".into()),
                        number: Some("Annual 1".into()),
                        volume: None,
                        language_iso: Some("en".into()),
                    },
                ),
                (
                    p_special.clone(),
                    ComicInfoIdentity {
                        series: Some("Example Manga".into()),
                        number: Some("Special 1".into()),
                        volume: None,
                        language_iso: Some("en".into()),
                    },
                ),
            ],
            None,
        );

        let mapped = resolve_illustrated_pack_slots(
            &mgr,
            &item,
            &nodes,
            &ids,
            &[p_special.clone(), p_annual.clone()],
            "pack-specials",
        )
        .await?;
        assert_eq!(
            mapped.get(&p_annual).map(String::as_str),
            Some("iss-annual-1")
        );
        assert_eq!(
            mapped.get(&p_special).map(String::as_str),
            Some("iss-special-1")
        );

        // `.cbr` candidate is explicitly held under the confined archive handling policy.
        let err = resolve_illustrated_pack_slots(
            &mgr,
            &item,
            &nodes,
            &ids,
            &[p_annual, p_cbr],
            "pack-cbr-hold",
        )
        .await
        .unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)));
        assert!(err.to_string().contains("confined archive handling"));

        Ok(())
    }
}
