use crate::CatalogCoverage;
use monarr_core::{
    CatalogItem, CatalogNode, CatalogNodeKind as Node, MediaKind, MonarrError, Result,
};
use std::collections::{HashMap, HashSet};

const MIN_PACK_CHILDREN: usize = 2;
const MAX_PACK_CHILDREN: usize = 256;

fn meta_scalar(node: &CatalogNode, key: &str, case_insensitive: bool) -> Option<String> {
    let val = node.domain_meta.get(key)?;
    match val {
        serde_json::Value::Null => None,
        serde_json::Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                None
            } else if case_insensitive {
                Some(trimmed.to_ascii_lowercase())
            } else {
                Some(trimmed.to_string())
            }
        }
        serde_json::Value::Number(n) => Some(n.to_string()),
        serde_json::Value::Bool(b) => Some(b.to_string()),
        other => Some(other.to_string()),
    }
}

fn node_index<'a>(nodes: &'a [CatalogNode]) -> Result<HashMap<&'a str, &'a CatalogNode>> {
    let mut by_id = HashMap::with_capacity(nodes.len());
    for node in nodes {
        if node.id.trim().is_empty() {
            return Err(MonarrError::Policy(
                "catalog node ID cannot be empty".into(),
            ));
        }
        if by_id.insert(node.id.as_str(), node).is_some() {
            return Err(MonarrError::Policy(format!(
                "duplicate catalog node '{}'",
                node.id
            )));
        }
    }
    Ok(by_id)
}

fn pack_child_kind(kind: MediaKind, parent_kind: Node) -> Option<Node> {
    match (kind, parent_kind) {
        (MediaKind::Music, Node::Edition | Node::Album) => Some(Node::Track),
        (MediaKind::Audiobook, Node::Edition) => Some(Node::Chapter),
        (MediaKind::Comic, Node::Collection) => Some(Node::Issue),
        (MediaKind::Manga, Node::Collection | Node::Edition) => Some(Node::Chapter),
        _ => None,
    }
}

fn required_meta_string_for(
    kind_label: &str,
    node: &CatalogNode,
    key: &str,
    case_insensitive: bool,
) -> Result<String> {
    let Some(val) = node.domain_meta.get(key) else {
        return Err(MonarrError::Policy(format!(
            "{kind_label} node '{}' is missing required metadata '{key}'",
            node.id
        )));
    };
    let serde_json::Value::String(s) = val else {
        return Err(MonarrError::Policy(format!(
            "{kind_label} node '{}' has non-string metadata '{key}'",
            node.id
        )));
    };
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return Err(MonarrError::Policy(format!(
            "{kind_label} node '{}' has empty metadata '{key}'",
            node.id
        )));
    }
    Ok(if case_insensitive {
        trimmed.to_ascii_lowercase()
    } else {
        trimmed.to_string()
    })
}

fn optional_meta_string_for(
    kind_label: &str,
    node: &CatalogNode,
    key: &str,
    case_insensitive: bool,
) -> Result<Option<String>> {
    if !node
        .domain_meta
        .as_object()
        .is_some_and(|map| map.contains_key(key))
    {
        return Ok(None);
    }
    required_meta_string_for(kind_label, node, key, case_insensitive).map(Some)
}

fn required_meta_string(node: &CatalogNode, key: &str, case_insensitive: bool) -> Result<String> {
    required_meta_string_for("audiobook", node, key, case_insensitive)
}

fn required_meta_bool(node: &CatalogNode, key: &str) -> Result<bool> {
    let Some(val) = node.domain_meta.get(key) else {
        return Err(MonarrError::Policy(format!(
            "audiobook node '{}' is missing required metadata '{key}'",
            node.id
        )));
    };
    val.as_bool().ok_or_else(|| {
        MonarrError::Policy(format!(
            "audiobook node '{}' has non-boolean metadata '{key}'",
            node.id
        ))
    })
}

fn validate_inherited_meta_string(
    child: &CatalogNode,
    key: &str,
    expected: &str,
    case_insensitive: bool,
) -> Result<()> {
    let Some(val) = child.domain_meta.get(key) else {
        return Ok(());
    };
    if val.is_null() {
        return Ok(());
    }
    let actual = required_meta_string(child, key, case_insensitive)?;
    if actual != expected {
        return Err(MonarrError::Policy(format!(
            "audiobook chapter '{}' metadata '{key}' does not match edition",
            child.id
        )));
    }
    Ok(())
}

fn validate_inherited_meta_bool(child: &CatalogNode, key: &str, expected: bool) -> Result<()> {
    let Some(val) = child.domain_meta.get(key) else {
        return Ok(());
    };
    if val.is_null() {
        return Ok(());
    }
    let actual = required_meta_bool(child, key)?;
    if actual != expected {
        return Err(MonarrError::Policy(format!(
            "audiobook chapter '{}' metadata '{key}' does not match edition",
            child.id
        )));
    }
    Ok(())
}

fn validate_audiobook_pack(
    edition: &CatalogNode,
    children: &[&CatalogNode],
) -> Result<Vec<String>> {
    let edition_id = required_meta_string(edition, "edition_id", false)?;
    let language = required_meta_string(edition, "language", true)?;
    let narrator = required_meta_string(edition, "narrator", true)?;
    let abridged = required_meta_bool(edition, "abridged")?;

    let title_lower = edition.title.to_ascii_lowercase();
    if title_lower.contains("unabridged") && abridged {
        return Err(MonarrError::Policy(format!(
            "audiobook edition '{}' has ambiguous unabridged title with abridged=true",
            edition.id
        )));
    }
    if !title_lower.contains("unabridged") && title_lower.contains("abridged") && !abridged {
        return Err(MonarrError::Policy(format!(
            "audiobook edition '{}' has ambiguous abridged title with abridged=false",
            edition.id
        )));
    }

    let expected_count = children.len() as i32;
    let mut keyed: Vec<(i32, &str)> = Vec::with_capacity(children.len());
    let mut seen_indices = HashSet::with_capacity(children.len());

    for child in children {
        if required_meta_string(child, "edition_id", false)? != edition_id {
            return Err(MonarrError::Policy(format!(
                "audiobook chapter '{}' edition_id does not match edition '{}'",
                child.id, edition.id
            )));
        }
        if required_meta_string(child, "language", true)? != language {
            return Err(MonarrError::Policy(format!(
                "audiobook chapter '{}' language does not match edition '{}'",
                child.id, edition.id
            )));
        }
        validate_inherited_meta_string(child, "narrator", &narrator, true)?;
        validate_inherited_meta_bool(child, "abridged", abridged)?;

        for (key, case_insensitive) in [
            ("edition", false),
            ("revision", false),
            ("translation", true),
            ("variant", true),
        ] {
            if let (Some(ed_val), Some(ch_val)) = (
                meta_scalar(edition, key, case_insensitive),
                meta_scalar(child, key, case_insensitive),
            ) {
                if ed_val != ch_val {
                    return Err(MonarrError::Policy(format!(
                        "audiobook chapter '{}' metadata '{key}' does not match edition '{}'",
                        child.id, edition.id
                    )));
                }
            }
        }

        if child.secondary_index.is_some_and(|sec| sec < 0) {
            return Err(MonarrError::Policy(format!(
                "audiobook chapter '{}' cannot have a negative secondary_index",
                child.id
            )));
        }
        let index = child.index_number.ok_or_else(|| {
            MonarrError::Policy(format!(
                "audiobook chapter '{}' is missing index_number",
                child.id
            ))
        })?;
        if index < 1 || index > expected_count {
            return Err(MonarrError::Policy(format!(
                "audiobook chapter '{}' index_number {index} is outside 1..={expected_count}",
                child.id
            )));
        }
        if !seen_indices.insert(index) {
            return Err(MonarrError::Policy(format!(
                "duplicate chapter number {index} in audiobook pack '{}'",
                edition.id
            )));
        }
        keyed.push((index, child.id.as_str()));
    }

    keyed.sort_unstable();
    Ok(keyed.into_iter().map(|(_, id)| id.to_string()).collect())
}

fn order_illustrated_pack_children(
    parent_id: &str,
    children: &[&CatalogNode],
) -> Result<Vec<String>> {
    let mut keyed: Vec<(i32, i32, &str)> = Vec::with_capacity(children.len());
    let mut seen_positions = HashSet::with_capacity(children.len());
    for child in children {
        let index = child.index_number.ok_or_else(|| {
            MonarrError::Policy(format!("node '{}' is missing index_number", child.id))
        })?;
        if index <= 0 {
            return Err(MonarrError::Policy(format!(
                "node '{}' must have a positive index_number",
                child.id
            )));
        }
        if child.secondary_index.is_some_and(|sec| sec < 0) {
            return Err(MonarrError::Policy(format!(
                "node '{}' cannot have a negative secondary_index",
                child.id
            )));
        }
        let secondary = child.secondary_index.unwrap_or(0);
        if !seen_positions.insert((index, secondary)) {
            return Err(MonarrError::Policy(format!(
                "duplicate issue/chapter number ({index}, {secondary}) in pack '{parent_id}'"
            )));
        }
        keyed.push((index, secondary, child.id.as_str()));
    }
    keyed.sort_unstable();
    Ok(keyed.into_iter().map(|(_, _, id)| id.to_string()).collect())
}

fn validate_manga_edition_pack(
    edition: &CatalogNode,
    children: &[&CatalogNode],
    nodes: &[CatalogNode],
    item_id: &str,
) -> Result<Vec<String>> {
    let language = required_meta_string_for("manga", edition, "language", true)?;
    let edition_id = optional_meta_string_for("manga", edition, "edition_id", false)?;
    let edition_alias = optional_meta_string_for("manga", edition, "edition", false)?;
    if edition_id.is_none() && edition_alias.is_none() {
        return Err(MonarrError::Policy(format!(
            "manga edition '{}' is missing required metadata 'edition_id' or 'edition'",
            edition.id
        )));
    }

    for node in nodes {
        if node.catalog_item_id != item_id || node.id == edition.id {
            continue;
        }
        if node.node_kind == Node::Edition {
            if let Some(ref ed_id) = edition_id {
                if meta_scalar(node, "edition_id", false).as_deref() == Some(ed_id.as_str())
                    || node.id == *ed_id
                {
                    return Err(MonarrError::Policy(format!(
                        "manga edition '{}' reuses edition_id '{}' from edition '{}'",
                        node.id, ed_id, edition.id
                    )));
                }
            } else if let Some(ref alias) = edition_alias {
                if meta_scalar(node, "edition", false).as_deref() == Some(alias.as_str())
                    && meta_scalar(node, "language", true).as_deref() == Some(language.as_str())
                {
                    return Err(MonarrError::Policy(format!(
                        "manga edition '{}' reuses edition '{}' and language '{}' from edition '{}'",
                        node.id, alias, language, edition.id
                    )));
                }
            }
        } else if node.parent_node_id.as_deref() != Some(edition.id.as_str()) {
            if let Some(ref ed_id) = edition_id {
                if meta_scalar(node, "edition_id", false).as_deref() == Some(ed_id.as_str()) {
                    return Err(MonarrError::Policy(format!(
                        "manga node '{}' reuses edition_id '{}' under a different parent",
                        node.id, ed_id
                    )));
                }
            } else if let Some(ref alias) = edition_alias {
                if meta_scalar(node, "edition", false).as_deref() == Some(alias.as_str())
                    && meta_scalar(node, "language", true).as_deref() == Some(language.as_str())
                {
                    return Err(MonarrError::Policy(format!(
                        "manga node '{}' reuses edition '{}' and language '{}' under a different parent",
                        node.id, alias, language
                    )));
                }
            }
        }
    }

    for child in children {
        if required_meta_string_for("manga", child, "language", true)? != language {
            return Err(MonarrError::Policy(format!(
                "manga chapter '{}' language does not match edition '{}'",
                child.id, edition.id
            )));
        }
        match &edition_id {
            Some(ed_id) => {
                if required_meta_string_for("manga", child, "edition_id", false)? != *ed_id {
                    return Err(MonarrError::Policy(format!(
                        "manga chapter '{}' edition_id does not match edition '{}'",
                        child.id, edition.id
                    )));
                }
            }
            None => {
                if let Some(ch_ed_id) = optional_meta_string_for("manga", child, "edition_id", false)?
                {
                    if ch_ed_id != edition.id {
                        return Err(MonarrError::Policy(format!(
                            "manga chapter '{}' edition_id '{}' contradicts edition '{}'",
                            child.id, ch_ed_id, edition.id
                        )));
                    }
                }
            }
        }
        if let Some(ref alias) = edition_alias {
            if edition_id.is_none() {
                if required_meta_string_for("manga", child, "edition", false)? != *alias {
                    return Err(MonarrError::Policy(format!(
                        "manga chapter '{}' edition does not match edition '{}'",
                        child.id, edition.id
                    )));
                }
            } else if let Some(ch_alias) =
                optional_meta_string_for("manga", child, "edition", false)?
            {
                if ch_alias != *alias {
                    return Err(MonarrError::Policy(format!(
                        "manga chapter '{}' edition does not match edition '{}'",
                        child.id, edition.id
                    )));
                }
            }
        }
        for (key, case_insensitive) in [
            ("revision", false),
            ("translation", true),
            ("variant", true),
        ] {
            if let (Some(ed_val), Some(ch_val)) = (
                meta_scalar(edition, key, case_insensitive),
                meta_scalar(child, key, case_insensitive),
            ) {
                if ed_val != ch_val {
                    return Err(MonarrError::Policy(format!(
                        "manga chapter '{}' metadata '{key}' does not match edition '{}'",
                        child.id, edition.id
                    )));
                }
            }
        }
    }

    order_illustrated_pack_children(&edition.id, children)
}

fn homogeneity_key(
    node: &CatalogNode,
) -> (
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
) {
    (
        meta_scalar(node, "edition_id", false),
        meta_scalar(node, "edition", false),
        meta_scalar(node, "language", true),
        meta_scalar(node, "revision", false),
        meta_scalar(node, "translation", true),
        meta_scalar(node, "variant", true),
    )
}

fn ensure_homogeneous_group(children: &[&CatalogNode]) -> Result<()> {
    let Some(first) = children.first() else {
        return Ok(());
    };
    let expected = homogeneity_key(first);
    for child in &children[1..] {
        if homogeneity_key(child) != expected {
            return Err(MonarrError::Policy(
                "pack children cannot mix edition, language, revision, translation, or variant"
                    .into(),
            ));
        }
    }
    Ok(())
}

impl CatalogCoverage {
    /// Expand a validated acquisition selector into canonical leaf occurrence IDs.
    ///
    /// A single monitored occurrence round-trips as `[selector]`. An explicit
    /// monitored Music `Edition` (or `Album` with directly nested `Track`s),
    /// Audiobook `Edition`, Comic `Collection`, or Manga `Collection`/`Edition`
    /// expands to its complete set of `2..=256` homogeneous monitored direct
    /// children in canonical order.
    pub fn acquisition_targets(
        item: &CatalogItem,
        nodes: &[CatalogNode],
        selector: &str,
    ) -> Result<Vec<String>> {
        if !Self::supports(item.kind) {
            return Err(MonarrError::Policy("unsupported occurrence kind".into()));
        }
        if !item.monitored {
            return Err(MonarrError::Policy("catalog item is unmonitored".into()));
        }
        if selector.trim().is_empty() {
            return Err(MonarrError::Policy(
                "target selector cannot be empty".into(),
            ));
        }

        let by_id = node_index(nodes)?;
        let selected = by_id
            .get(selector)
            .copied()
            .ok_or_else(|| MonarrError::NotFound(format!("catalog target node '{selector}'")))?;
        if selected.catalog_item_id != item.id {
            return Err(MonarrError::Policy(format!(
                "target node '{selector}' belongs to a different catalog item"
            )));
        }

        if Self::occurrence(item.kind, selected) {
            let ids = vec![selected.id.clone()];
            Self::validate_targets(item, nodes, &ids)?;
            return Ok(ids);
        }

        let expected_child_kind =
            pack_child_kind(item.kind, selected.node_kind).ok_or_else(|| {
                MonarrError::Policy(format!(
                    "target node '{}' is not a supported occurrence or pack parent",
                    selected.id
                ))
            })?;
        if !selected.monitored {
            return Err(MonarrError::Policy(format!(
                "target node '{}' is unmonitored",
                selected.id
            )));
        }

        let mut children: Vec<&CatalogNode> = Vec::new();
        for node in nodes {
            if node.parent_node_id.as_deref() != Some(selected.id.as_str()) {
                continue;
            }
            if node.catalog_item_id != item.id {
                return Err(MonarrError::Policy(format!(
                    "child node '{}' belongs to a different catalog item",
                    node.id
                )));
            }
            if node.node_kind != expected_child_kind {
                return Err(MonarrError::Policy(format!(
                    "child node '{}' has mixed or unsupported kind for pack",
                    node.id
                )));
            }
            if !node.monitored {
                return Err(MonarrError::Policy(format!(
                    "child node '{}' is unmonitored",
                    node.id
                )));
            }
            Self::validate_targets(item, nodes, std::slice::from_ref(&node.id))?;
            children.push(node);
        }

        if !(MIN_PACK_CHILDREN..=MAX_PACK_CHILDREN).contains(&children.len()) {
            return Err(MonarrError::Policy(format!(
                "pack '{}' must have {MIN_PACK_CHILDREN}..={MAX_PACK_CHILDREN} direct children, found {}",
                selected.id,
                children.len()
            )));
        }

        ensure_homogeneous_group(&children)?;

        let ordered_ids = match item.kind {
            MediaKind::Music => {
                let mut keyed: Vec<(i32, i32, &str)> = Vec::with_capacity(children.len());
                let mut seen_positions = HashSet::with_capacity(children.len());
                for child in &children {
                    let disc = child.secondary_index.unwrap_or(1);
                    let track = child.index_number.ok_or_else(|| {
                        MonarrError::Policy(format!("track '{}' is missing index_number", child.id))
                    })?;
                    if disc <= 0 || track <= 0 {
                        return Err(MonarrError::Policy(format!(
                            "track '{}' must have positive disc and track numbers",
                            child.id
                        )));
                    }
                    if !seen_positions.insert((disc, track)) {
                        return Err(MonarrError::Policy(format!(
                            "duplicate disc/track position ({disc}, {track}) in pack '{}'",
                            selected.id
                        )));
                    }
                    keyed.push((disc, track, child.id.as_str()));
                }
                keyed.sort_unstable();
                keyed
                    .into_iter()
                    .map(|(_, _, id)| id.to_string())
                    .collect::<Vec<_>>()
            }
            MediaKind::Audiobook => validate_audiobook_pack(selected, &children)?,
            MediaKind::Comic | MediaKind::Manga => {
                let ordered = if item.kind == MediaKind::Manga && selected.node_kind == Node::Edition
                {
                    validate_manga_edition_pack(selected, &children, nodes, &item.id)?
                } else {
                    order_illustrated_pack_children(&selected.id, &children)?
                };
                Self::validate_targets(item, nodes, &ordered)?;
                ordered
            }
            _ => {
                return Err(MonarrError::Policy(
                    "pack expansion is only supported for music, audiobook, comic, or manga".into(),
                ));
            }
        };

        Ok(ordered_ids)
    }

    /// Validate leaf target IDs and reverse an exact canonical pack back to its parent selector.
    ///
    /// A single monitored occurrence returns its own ID unchanged. Multiple IDs
    /// must match the exact complete canonical expansion of their shared parent.
    pub fn acquisition_selector(
        item: &CatalogItem,
        nodes: &[CatalogNode],
        ids: &[String],
    ) -> Result<String> {
        if !Self::supports(item.kind) {
            return Err(MonarrError::Policy("unsupported occurrence kind".into()));
        }
        if !item.monitored {
            return Err(MonarrError::Policy("catalog item is unmonitored".into()));
        }
        if ids.is_empty() {
            return Err(MonarrError::Policy("target IDs cannot be empty".into()));
        }

        let mut seen = HashSet::with_capacity(ids.len());
        for id in ids {
            if id.trim().is_empty() {
                return Err(MonarrError::Policy("target ID cannot be empty".into()));
            }
            if !seen.insert(id.as_str()) {
                return Err(MonarrError::Policy(format!("repeated target ID: {id}")));
            }
        }

        if ids.len() == 1 {
            Self::validate_targets(item, nodes, ids)?;
            return Ok(ids[0].clone());
        }

        if !(MIN_PACK_CHILDREN..=MAX_PACK_CHILDREN).contains(&ids.len()) {
            return Err(MonarrError::Policy(format!(
                "pack target count must be {MIN_PACK_CHILDREN}..={MAX_PACK_CHILDREN}, got {}",
                ids.len()
            )));
        }

        let by_id = node_index(nodes)?;
        let first = by_id
            .get(ids[0].as_str())
            .copied()
            .ok_or_else(|| MonarrError::NotFound(format!("catalog target node '{}'", ids[0])))?;
        if first.catalog_item_id != item.id {
            return Err(MonarrError::Policy(format!(
                "target node '{}' belongs to a different catalog item",
                first.id
            )));
        }
        if !Self::occurrence(item.kind, first) {
            return Err(MonarrError::Policy(format!(
                "target node '{}' is not an occurrence kind",
                first.id
            )));
        }
        let parent_id = first
            .parent_node_id
            .as_deref()
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .ok_or_else(|| {
                MonarrError::Policy(format!("pack target '{}' requires a parent node", first.id))
            })?;

        let canonical = Self::acquisition_targets(item, nodes, parent_id)?;
        if canonical.as_slice() != ids {
            return Err(MonarrError::Policy(
                "target IDs do not match canonical complete pack".into(),
            ));
        }

        Ok(parent_id.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use monarr_core::NodeStatus;
    use serde_json::json;
    use std::path::Path;

    fn make_item(id: &str, kind: MediaKind) -> CatalogItem {
        let now = Utc::now();
        CatalogItem {
            id: id.into(),
            kind,
            title: id.into(),
            year: Some(2024),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: Path::new("/library").to_owned(),
            status: "wanted".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        }
    }

    fn make_node(
        id: &str,
        item_id: &str,
        parent: Option<&str>,
        kind: Node,
        index_number: Option<i32>,
        secondary_index: Option<i32>,
        monitored: bool,
        domain_meta: serde_json::Value,
    ) -> CatalogNode {
        let now = Utc::now();
        CatalogNode {
            id: id.into(),
            catalog_item_id: item_id.into(),
            parent_node_id: parent.map(str::to_owned),
            node_kind: kind,
            index_number,
            secondary_index,
            title: id.into(),
            monitored,
            air_or_release_at: None,
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta,
            created_at: now,
            updated_at: now,
        }
    }

    #[test]
    fn single_occurrence_roundtrip_and_blank_rejection() {
        let item = make_item("album-1", MediaKind::Music);
        let ed = make_node(
            "ed-1",
            &item.id,
            None,
            Node::Edition,
            None,
            None,
            true,
            json!({}),
        );
        let track = make_node(
            "t-1",
            &item.id,
            Some("ed-1"),
            Node::Track,
            Some(1),
            Some(1),
            true,
            json!({}),
        );
        let nodes = vec![ed, track];

        let targets = CatalogCoverage::acquisition_targets(&item, &nodes, "t-1").unwrap();
        assert_eq!(targets, vec!["t-1"]);
        let selector = CatalogCoverage::acquisition_selector(&item, &nodes, &targets).unwrap();
        assert_eq!(selector, "t-1");

        assert!(CatalogCoverage::acquisition_targets(&item, &nodes, "").is_err());
        assert!(CatalogCoverage::acquisition_targets(&item, &nodes, "   ").is_err());
        assert!(CatalogCoverage::acquisition_selector(&item, &nodes, &["".into()]).is_err());
        assert!(CatalogCoverage::acquisition_selector(
            &item,
            &nodes,
            &["t-1".into(), "t-1".into()]
        )
        .is_err());
    }

    #[test]
    fn two_disc_music_edition_shared_recording_canonical_roundtrip_and_guards() {
        let item = make_item("artist-1", MediaKind::Music);
        let album = make_node(
            "alb-1",
            &item.id,
            None,
            Node::Album,
            None,
            None,
            true,
            json!({}),
        );
        let edition = make_node(
            "ed-1",
            &item.id,
            Some("alb-1"),
            Node::Edition,
            None,
            None,
            true,
            json!({}),
        );
        // Deliberately unsorted input; d1t1 and d2t1 share recording_id across discs.
        let d2t2 = make_node(
            "d2-t2",
            &item.id,
            Some("ed-1"),
            Node::Track,
            Some(2),
            Some(2),
            true,
            json!({"edition_id": "ed-1", "recording_id": "rec-4"}),
        );
        let d1t2 = make_node(
            "d1-t2",
            &item.id,
            Some("ed-1"),
            Node::Track,
            Some(2),
            None, // absent secondary_index defaults to disc 1
            true,
            json!({"edition_id": "ed-1", "recording_id": "rec-2"}),
        );
        let d2t1 = make_node(
            "d2-t1",
            &item.id,
            Some("ed-1"),
            Node::Track,
            Some(1),
            Some(2),
            true,
            json!({"edition_id": "ed-1", "recording_id": "rec-shared"}),
        );
        let d1t1 = make_node(
            "d1-t1",
            &item.id,
            Some("ed-1"),
            Node::Track,
            Some(1),
            Some(1),
            true,
            json!({"edition_id": "ed-1", "recording_id": "rec-shared"}),
        );
        let nodes = vec![album, edition, d2t2, d1t2, d2t1, d1t1];

        let expected = vec![
            "d1-t1".to_string(),
            "d1-t2".to_string(),
            "d2-t1".to_string(),
            "d2-t2".to_string(),
        ];
        let targets = CatalogCoverage::acquisition_targets(&item, &nodes, "ed-1").unwrap();
        assert_eq!(targets, expected);
        assert_eq!(
            CatalogCoverage::acquisition_selector(&item, &nodes, &targets).unwrap(),
            "ed-1"
        );

        // Album with nested Edition (not direct Tracks) is rejected.
        assert!(CatalogCoverage::acquisition_targets(&item, &nodes, "alb-1").is_err());

        // Non-canonical order, partial subset, unmonitored ancestor, duplicate disc/track fail closed.
        let reversed: Vec<String> = expected.iter().cloned().rev().collect();
        assert!(CatalogCoverage::acquisition_selector(&item, &nodes, &reversed).is_err());
        assert!(CatalogCoverage::acquisition_selector(&item, &nodes, &expected[..3]).is_err());

        let mut unmonitored_album = nodes.clone();
        unmonitored_album[0].monitored = false;
        assert!(CatalogCoverage::acquisition_targets(&item, &unmonitored_album, "ed-1").is_err());

        let mut dup_pos = nodes.clone();
        dup_pos[3].secondary_index = Some(2);
        assert!(CatalogCoverage::acquisition_targets(&item, &dup_pos, "ed-1").is_err());

        let mut zero_disc = nodes.clone();
        zero_disc[2].secondary_index = Some(0);
        assert!(CatalogCoverage::acquisition_targets(&item, &zero_disc, "ed-1").is_err());
    }

    #[test]
    fn six_issue_comic_collection_homogeneous_roundtrip_and_rejections() {
        let item = make_item("comic-1", MediaKind::Comic);
        let col = make_node(
            "col-1",
            &item.id,
            None,
            Node::Collection,
            None,
            None,
            true,
            json!({}),
        );
        let mut nodes = vec![col];
        for i in (1..=6).rev() {
            nodes.push(make_node(
                &format!("issue-{i}"),
                &item.id,
                Some("col-1"),
                Node::Issue,
                Some(i),
                None,
                true,
                json!({
                    "edition_id": "tpb-1",
                    "language": "en",
                    "revision": "v1"
                }),
            ));
        }

        let targets = CatalogCoverage::acquisition_targets(&item, &nodes, "col-1").unwrap();
        assert_eq!(
            targets,
            vec!["issue-1", "issue-2", "issue-3", "issue-4", "issue-5", "issue-6"]
        );
        assert_eq!(
            CatalogCoverage::acquisition_selector(&item, &nodes, &targets).unwrap(),
            "col-1"
        );

        // Reject mixed language, edition, revision, translation, variant, duplicate index, partial subset.
        let mut mixed_lang = nodes.clone();
        mixed_lang[1].domain_meta =
            json!({"edition_id": "tpb-1", "language": "es", "revision": "v1"});
        assert!(CatalogCoverage::acquisition_targets(&item, &mixed_lang, "col-1").is_err());

        let mut mixed_translation = nodes.clone();
        mixed_translation[1].domain_meta = json!({
            "edition_id": "tpb-1",
            "language": "en",
            "revision": "v1",
            "translation": "fan"
        });
        assert!(CatalogCoverage::acquisition_targets(&item, &mixed_translation, "col-1").is_err());

        let mut mixed_variant = nodes.clone();
        mixed_variant[1].domain_meta = json!({
            "edition_id": "tpb-1",
            "language": "en",
            "revision": "v1",
            "variant": "1A"
        });
        assert!(CatalogCoverage::acquisition_targets(&item, &mixed_variant, "col-1").is_err());

        let mut dup_issue = nodes.clone();
        dup_issue[2].index_number = Some(1);
        assert!(CatalogCoverage::acquisition_targets(&item, &dup_issue, "col-1").is_err());

        let mut unmonitored_child = nodes.clone();
        unmonitored_child[3].monitored = false;
        assert!(CatalogCoverage::acquisition_targets(&item, &unmonitored_child, "col-1").is_err());
        assert!(CatalogCoverage::acquisition_selector(&item, &nodes, &targets[..5]).is_err());
    }

    #[test]
    fn manga_decimal_chapters_and_pack_size_bounds() {
        let manga = make_item("manga-1", MediaKind::Manga);
        let col = make_node(
            "vol-1",
            &manga.id,
            None,
            Node::Collection,
            None,
            None,
            true,
            json!({}),
        );
        let ch10_5 = make_node(
            "ch-10_5",
            &manga.id,
            Some("vol-1"),
            Node::Chapter,
            Some(10),
            Some(5),
            true,
            json!({"language": "en"}),
        );
        let ch10 = make_node(
            "ch-10",
            &manga.id,
            Some("vol-1"),
            Node::Chapter,
            Some(10),
            None,
            true,
            json!({"language": "en"}),
        );
        let nodes = vec![col.clone(), ch10_5, ch10];
        let targets = CatalogCoverage::acquisition_targets(&manga, &nodes, "vol-1").unwrap();
        assert_eq!(targets, vec!["ch-10", "ch-10_5"]);
        assert_eq!(
            CatalogCoverage::acquisition_selector(&manga, &nodes, &targets).unwrap(),
            "vol-1"
        );

        // 1 child rejected; 256 accepted; 257 rejected.
        assert!(CatalogCoverage::acquisition_targets(&manga, &nodes[..2], "vol-1").is_err());

        let mut max_nodes = vec![col.clone()];
        for i in 1..=256 {
            max_nodes.push(make_node(
                &format!("ch-{i}"),
                &manga.id,
                Some("vol-1"),
                Node::Chapter,
                Some(i),
                None,
                true,
                json!({"language": "en"}),
            ));
        }
        let max_targets =
            CatalogCoverage::acquisition_targets(&manga, &max_nodes, "vol-1").unwrap();
        assert_eq!(max_targets.len(), 256);
        assert_eq!(
            CatalogCoverage::acquisition_selector(&manga, &max_nodes, &max_targets).unwrap(),
            "vol-1"
        );

        max_nodes.push(make_node(
            "ch-257",
            &manga.id,
            Some("vol-1"),
            Node::Chapter,
            Some(257),
            None,
            true,
            json!({"language": "en"}),
        ));
        assert!(CatalogCoverage::acquisition_targets(&manga, &max_nodes, "vol-1").is_err());
    }

    #[test]
    fn audiobook_edition_pack_canonical_roundtrip_and_rejections() {
        let mut item = make_item("quiet-harbor", MediaKind::Audiobook);
        item.title = "Quiet Harbor".into();
        item.quality_profile = "audiobook-mp3".into();

        let mut edition = make_node(
            "ed-en",
            &item.id,
            None,
            Node::Edition,
            None,
            None,
            true,
            json!({
                "language": "en",
                "edition_id": "ed-en",
                "narrator": "River Reed",
                "abridged": false
            }),
        );
        edition.title = "Unabridged".into();

        let mut nodes = vec![edition.clone()];
        for i in (1..=10).rev() {
            nodes.push(make_node(
                &format!("ch-{i}"),
                &item.id,
                Some("ed-en"),
                Node::Chapter,
                Some(i),
                None,
                true,
                json!({
                    "edition_id": "ed-en",
                    "language": "en"
                }),
            ));
        }

        let expected: Vec<String> = (1..=10).map(|i| format!("ch-{i}")).collect();
        let targets = CatalogCoverage::acquisition_targets(&item, &nodes, "ed-en").unwrap();
        assert_eq!(targets, expected);
        assert_eq!(
            CatalogCoverage::acquisition_selector(&item, &nodes, &targets).unwrap(),
            "ed-en"
        );

        // Single chapter occurrence continues to round-trip unchanged.
        let single = CatalogCoverage::acquisition_targets(&item, &nodes, "ch-1").unwrap();
        assert_eq!(single, vec!["ch-1"]);
        assert_eq!(
            CatalogCoverage::acquisition_selector(&item, &nodes, &single).unwrap(),
            "ch-1"
        );

        // Reject unmonitored edition or chapter, partial subset, and non-canonical order.
        let mut unmonitored_ed = nodes.clone();
        unmonitored_ed[0].monitored = false;
        assert!(CatalogCoverage::acquisition_targets(&item, &unmonitored_ed, "ed-en").is_err());

        let mut unmonitored_ch = nodes.clone();
        unmonitored_ch[3].monitored = false;
        assert!(CatalogCoverage::acquisition_targets(&item, &unmonitored_ch, "ed-en").is_err());

        assert!(CatalogCoverage::acquisition_selector(&item, &nodes, &expected[..9]).is_err());
        let reversed: Vec<String> = expected.iter().cloned().rev().collect();
        assert!(CatalogCoverage::acquisition_selector(&item, &nodes, &reversed).is_err());

        // Reject duplicate chapter number and gap in 1..=N.
        let mut dup_ch = nodes.clone();
        dup_ch[2].index_number = Some(1);
        assert!(CatalogCoverage::acquisition_targets(&item, &dup_ch, "ed-en").is_err());

        let mut gap_ch = nodes.clone();
        gap_ch[1].index_number = Some(11);
        assert!(CatalogCoverage::acquisition_targets(&item, &gap_ch, "ed-en").is_err());

        // Reject mismatched edition_id, language, inherited narrator/abridged, and ambiguous metadata.
        let mut mismatched_ed = nodes.clone();
        mismatched_ed[1].domain_meta = json!({"edition_id": "ed-other", "language": "en"});
        assert!(CatalogCoverage::acquisition_targets(&item, &mismatched_ed, "ed-en").is_err());

        let mut mismatched_lang = nodes.clone();
        mismatched_lang[1].domain_meta = json!({"edition_id": "ed-en", "language": "es"});
        assert!(CatalogCoverage::acquisition_targets(&item, &mismatched_lang, "ed-en").is_err());

        let mut mismatched_narrator = nodes.clone();
        mismatched_narrator[1].domain_meta = json!({
            "edition_id": "ed-en",
            "language": "en",
            "narrator": "Someone Else"
        });
        assert!(
            CatalogCoverage::acquisition_targets(&item, &mismatched_narrator, "ed-en").is_err()
        );

        let mut mismatched_abridged = nodes.clone();
        mismatched_abridged[1].domain_meta = json!({
            "edition_id": "ed-en",
            "language": "en",
            "abridged": true
        });
        assert!(
            CatalogCoverage::acquisition_targets(&item, &mismatched_abridged, "ed-en").is_err()
        );

        let mut missing_narrator = nodes.clone();
        missing_narrator[0].domain_meta = json!({
            "language": "en",
            "edition_id": "ed-en",
            "abridged": false
        });
        assert!(CatalogCoverage::acquisition_targets(&item, &missing_narrator, "ed-en").is_err());

        let mut ambiguous_title = nodes.clone();
        ambiguous_title[0].domain_meta = json!({
            "language": "en",
            "edition_id": "ed-en",
            "narrator": "River Reed",
            "abridged": true
        });
        assert!(CatalogCoverage::acquisition_targets(&item, &ambiguous_title, "ed-en").is_err());
    }

    #[test]
    fn manga_edition_pack_hierarchy_roundtrip_and_rejections() {
        let item = make_item("manga-ed-1", MediaKind::Manga);
        let ed_en = make_node(
            "ed-en",
            &item.id,
            None,
            Node::Edition,
            Some(1),
            None,
            true,
            json!({"language": "en", "edition_id": "ed-en"}),
        );
        let ch2_en = make_node(
            "ch-2-en",
            &item.id,
            Some("ed-en"),
            Node::Chapter,
            Some(2),
            None,
            true,
            json!({"language": "en", "edition_id": "ed-en"}),
        );
        let ch1_en = make_node(
            "ch-1-en",
            &item.id,
            Some("ed-en"),
            Node::Chapter,
            Some(1),
            None,
            true,
            json!({"language": "en", "edition_id": "ed-en"}),
        );
        let ed_es = make_node(
            "ed-es",
            &item.id,
            None,
            Node::Edition,
            Some(2),
            None,
            true,
            json!({"language": "es", "edition_id": "ed-es"}),
        );
        let ch1_es = make_node(
            "ch-1-es",
            &item.id,
            Some("ed-es"),
            Node::Chapter,
            Some(1),
            None,
            true,
            json!({"language": "es", "edition_id": "ed-es"}),
        );
        let nodes = vec![ed_en, ch2_en, ch1_en, ed_es, ch1_es];

        let targets = CatalogCoverage::acquisition_targets(&item, &nodes, "ed-en").unwrap();
        assert_eq!(targets, vec!["ch-1-en", "ch-2-en"]);
        assert_eq!(
            CatalogCoverage::acquisition_selector(&item, &nodes, &targets).unwrap(),
            "ed-en"
        );

        // Single chapter under a separate edition continues to round-trip.
        let single = CatalogCoverage::acquisition_targets(&item, &nodes, "ch-1-es").unwrap();
        assert_eq!(single, vec!["ch-1-es"]);
        assert_eq!(
            CatalogCoverage::acquisition_selector(&item, &nodes, &single).unwrap(),
            "ch-1-es"
        );

        // Edition using `edition` alias without `edition_id` also round-trips.
        let alias_nodes = vec![
            make_node(
                "ed-viz",
                &item.id,
                None,
                Node::Edition,
                Some(1),
                None,
                true,
                json!({"language": "en", "edition": "Viz"}),
            ),
            make_node(
                "viz-ch-1",
                &item.id,
                Some("ed-viz"),
                Node::Chapter,
                Some(1),
                None,
                true,
                json!({"language": "en", "edition": "Viz"}),
            ),
            make_node(
                "viz-ch-2",
                &item.id,
                Some("ed-viz"),
                Node::Chapter,
                Some(2),
                None,
                true,
                json!({"language": "en", "edition": "Viz"}),
            ),
        ];
        assert_eq!(
            CatalogCoverage::acquisition_targets(&item, &alias_nodes, "ed-viz").unwrap(),
            vec!["viz-ch-1", "viz-ch-2"]
        );

        // Reject missing edition metadata, unmonitored members, partial/unordered selectors.
        let mut missing_ed_meta = nodes.clone();
        missing_ed_meta[0].domain_meta = json!({"language": "en"});
        assert!(CatalogCoverage::acquisition_targets(&item, &missing_ed_meta, "ed-en").is_err());

        let mut missing_lang = nodes.clone();
        missing_lang[0].domain_meta = json!({"edition_id": "ed-en"});
        assert!(CatalogCoverage::acquisition_targets(&item, &missing_lang, "ed-en").is_err());

        let mut unmonitored_ch = nodes.clone();
        unmonitored_ch[2].monitored = false;
        assert!(CatalogCoverage::acquisition_targets(&item, &unmonitored_ch, "ed-en").is_err());

        let reversed = vec!["ch-2-en".to_string(), "ch-1-en".to_string()];
        assert!(CatalogCoverage::acquisition_selector(&item, &nodes, &reversed).is_err());
        assert!(
            CatalogCoverage::acquisition_selector(
                &item,
                &nodes,
                &["ch-1-en".into(), "ch-1-es".into()]
            )
            .is_err()
        );

        // Reject contradictory child language, edition_id, or alias.
        let mut bad_lang = nodes.clone();
        bad_lang[1].domain_meta = json!({"language": "es", "edition_id": "ed-en"});
        assert!(CatalogCoverage::acquisition_targets(&item, &bad_lang, "ed-en").is_err());

        let mut bad_ed_id = nodes.clone();
        bad_ed_id[1].domain_meta = json!({"language": "en", "edition_id": "ed-other"});
        assert!(CatalogCoverage::acquisition_targets(&item, &bad_ed_id, "ed-en").is_err());

        let mut bad_alias = nodes.clone();
        bad_alias[0].domain_meta = json!({"language": "en", "edition_id": "ed-en", "edition": "A"});
        bad_alias[1].domain_meta = json!({"language": "en", "edition_id": "ed-en", "edition": "B"});
        assert!(CatalogCoverage::acquisition_targets(&item, &bad_alias, "ed-en").is_err());

        // Reject reused edition across another Edition or under a different parent.
        let mut reused_edition_node = nodes.clone();
        reused_edition_node[3].domain_meta = json!({"language": "es", "edition_id": "ed-en"});
        assert!(
            CatalogCoverage::acquisition_targets(&item, &reused_edition_node, "ed-en").is_err()
        );

        let mut different_parent_member = nodes.clone();
        different_parent_member[4].domain_meta = json!({"language": "en", "edition_id": "ed-en"});
        assert!(
            CatalogCoverage::acquisition_targets(&item, &different_parent_member, "ed-en")
                .is_err()
        );

        // Reject unsupported parent and child Node types.
        let mut unsupported_parent = nodes.clone();
        unsupported_parent[0].node_kind = Node::Album;
        assert!(
            CatalogCoverage::acquisition_targets(&item, &unsupported_parent, "ed-en").is_err()
        );

        let mut unsupported_child = nodes.clone();
        unsupported_child[1].node_kind = Node::Issue;
        assert!(CatalogCoverage::acquisition_targets(&item, &unsupported_child, "ed-en").is_err());
    }
}
