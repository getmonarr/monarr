//! Domain-scoped tools for the shared library. A grant for comics must not
//! authorize an operation on a book (or vice versa), even with a known ID.
use crate::dispatch::{req_str, strip_confirm_token};
use crate::McpServer;
use monarr_core::{CatalogItem, CatalogNodeKind as Node, MediaKind, MonarrError, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub(super) const BOOKS: &str = "monarr_books_catalog";
pub(super) const COMICS: &str = "monarr_comics_catalog";
pub(super) const MUSIC: &str = "monarr_music_catalog";

pub(super) fn definition(name: &str) -> Value {
    let (kinds, nodes, description): (&[&str], &[&str], _) = match name {
        BOOKS => (&["book", "audiobook"], &["work", "edition", "chapter"],
            "Books and audiobooks. Use work and edition for books, edition and chapter for audiobooks."),
        COMICS => (&["comic", "manga"], &["collection", "edition", "issue", "chapter"],
            "Comics and manga. Use issue for comics, chapter for manga, and edition or collection for groupings."),
        MUSIC => (&["music"], &["album", "edition", "track"],
            "Music. Tracks need a parent edition and a positive index_number. snapshot and history take numeric compatibility IDs. retag_preview and monitor_albums also accept native IDs."),
        _ => unreachable!(),
    };
    let mut props = json!({
        "action":{"type":"string","enum":["list","nodes","coverage","add_node","monitor_item","monitor_node"]},
        "kind":{"type":"string","enum":kinds},
        "item_id":{"type":"string","minLength":1},
        "node_id":{"type":"string","minLength":1},
        "monitored":{"type":"boolean"},
        "node":{"type":"object","required":["node_kind","title"],"additionalProperties":false,
            "properties":{
                "node_kind":{"type":"string","enum":nodes},
                "title":{"type":"string","minLength":1},
                "parent_node_id":{"type":"string","minLength":1},
                "index_number":{"type":"integer","minimum":1,"maximum":i32::MAX},
                "secondary_index":{"type":"integer","minimum":1,"maximum":i32::MAX},
                "monitored":{"type":"boolean"},
                "domain_meta":{"type":"object","additionalProperties":false,"properties":{
                    "language":{"type":"string","minLength":1},
                    "edition_id":{"type":"string","minLength":1},
                    "recording_id":{"type":"string","minLength":1}
                }}
            }
        },
        "confirm_token":{"type":"string","minLength":1}
    });
    let mut required = vec!["action"];
    if name == MUSIC {
        props["action"]["enum"]
            .as_array_mut()
            .unwrap()
            .extend(["snapshot", "monitor_albums", "retag_preview", "history"].map(Value::from));
        let id = json!({"type":["string","integer"],"minimum":1,"minLength":1});
        props["artist_id"] = id.clone();
        props["album_id"] = id.clone();
        props["album_ids"] =
            json!({"type":"array","items":id,"minItems":1,"maxItems":200,"uniqueItems":true});
        props["page"] = json!({"type":"integer","minimum":1,"maximum":u32::MAX});
        props["page_size"] = json!({"type":"integer","minimum":1,"maximum":200});
    } else {
        required.push("kind");
    }
    json!({
        "name":name,
        "description":format!("{description} Start with list. Use the returned item_id for nodes and coverage, add_node with node, or monitor_item and monitor_node with monitored. monitor_node also needs node_id. Repeat writes with the same arguments and confirm_token when prompted."),
        "inputSchema":{"type":"object","required":required,"properties":props,"additionalProperties":false}
    })
}

pub(super) fn is_write(args: &Value) -> bool {
    let action = args["action"]
        .as_str()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    !matches!(
        action.as_str(),
        "list" | "nodes" | "coverage" | "snapshot" | "history" | "retag_preview"
    )
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Action {
    List {},
    Nodes {},
    Coverage {},
    MonitorItem { monitored: bool },
    MonitorNode { node_id: String, monitored: bool },
    AddNode { node: NewNode },
}

// Never forward an arbitrary ID, status, cutoff override, or parent owner.
// The native item control assigns the ID and checks the live write policy.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct NewNode {
    node_kind: Node,
    title: String,
    parent_node_id: Option<String>,
    index_number: Option<i32>,
    secondary_index: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    monitored: Option<bool>,
    #[serde(default)]
    domain_meta: serde_json::Map<String, Value>,
}

fn unavailable() -> MonarrError {
    MonarrError::Policy("catalog target unavailable".into())
}

impl NewNode {
    fn validate(&self, kind: MediaKind, current: &[Value]) -> Result<()> {
        let valid_kind = matches!(
            (kind, self.node_kind),
            (MediaKind::Music, Node::Album | Node::Edition | Node::Track)
                | (MediaKind::Book, Node::Work | Node::Edition)
                | (
                    MediaKind::Audiobook,
                    Node::Work | Node::Edition | Node::Chapter
                )
                | (
                    MediaKind::Comic,
                    Node::Collection | Node::Edition | Node::Issue
                )
                | (
                    MediaKind::Manga,
                    Node::Collection | Node::Edition | Node::Chapter
                )
        );
        if !valid_kind
            || self.title.trim().is_empty()
            || self.index_number.is_some_and(|n| n < 1)
            || self.secondary_index.is_some_and(|n| n < 1)
            || self.domain_meta.iter().any(|(k, v)| {
                !matches!(k.as_str(), "language" | "edition_id" | "recording_id")
                    || v.as_str().is_none_or(|s| s.trim().is_empty())
            })
        {
            return Err(MonarrError::Parse(
                "invalid catalog node type, title, position or metadata".into(),
            ));
        }
        let parent = self
            .parent_node_id
            .as_deref()
            .map(|id| {
                current
                    .iter()
                    .find(|row| row["id"].as_str() == Some(id) && !id.trim().is_empty())
                    .ok_or_else(unavailable)
            })
            .transpose()?;
        let edition = self.domain_meta.get("edition_id").and_then(Value::as_str);
        if let Some(p) = parent {
            if p["node_kind"] == "edition" && edition.is_some_and(|id| p["id"] != id) {
                return Err(MonarrError::Parse(
                    "edition_id disagrees with parent edition".into(),
                ));
            }
        }
        if self.node_kind == Node::Track
            && (self.index_number.is_none() || !parent.is_some_and(|p| p["node_kind"] == "edition"))
        {
            return Err(MonarrError::Parse(
                "track requires an edition parent and index_number".into(),
            ));
        }
        Ok(())
    }
}

// Keep paths, provider payloads and arbitrary catalog metadata out of these tools.
fn summary(item: &CatalogItem) -> Value {
    json!({"item_id":item.id,"kind":item.kind,"title":item.title,"year":item.year,
           "monitored":item.monitored,"status":item.status,"quality_profile":item.quality_profile})
}

fn node_view(row: &Value) -> Value {
    json!({"node_id":row["id"],"parent_node_id":row["parent_node_id"],
        "node_kind":row["node_kind"],"title":row["title"],"status":row["status"],
        "index_number":row["index_number"],"secondary_index":row["secondary_index"],
        "monitored":row["monitored"],"language":row["domain_meta"]["language"],
        "edition_id":row["domain_meta"]["edition_id"],"recording_id":row["domain_meta"]["recording_id"]})
}

fn music_filter(args: &Value, key: &str) -> Result<Option<u64>> {
    args.get(key)
        .map(|v| {
            v.as_u64()
                .or_else(|| v.as_str()?.trim().parse().ok())
                .filter(|id| *id != 0)
                .ok_or_else(|| MonarrError::Parse(format!("'{key}' must be a positive integer")))
        })
        .transpose()
}

impl McpServer {
    pub(super) async fn catalog_tool(&self, name: &str, args: Value) -> Result<Value> {
        let mut body = strip_confirm_token(&args);
        let params = body.as_object_mut().ok_or_else(unavailable)?;
        let kind = match params.remove("kind") {
            None if name == MUSIC => MediaKind::Music,
            Some(v) => v
                .as_str()
                .and_then(MediaKind::parse)
                .ok_or_else(unavailable)?,
            None => return Err(MonarrError::Parse("missing 'kind'".into())),
        };
        if !matches!(
            (name, kind),
            (BOOKS, MediaKind::Book | MediaKind::Audiobook)
                | (COMICS, MediaKind::Comic | MediaKind::Manga)
                | (MUSIC, MediaKind::Music)
        ) {
            return Err(unavailable());
        }
        let op = req_str(&args, "action")?.to_ascii_lowercase();
        params.insert("action".into(), json!(op));
        if op != "list" {
            params.remove("item_id");
        }
        let action = serde_json::from_value::<Action>(body)
            .map_err(|e| MonarrError::Parse(format!("invalid catalog arguments: {e}")))?;
        if is_write(&args) {
            crate::recovery::require_unrestricted_roots()?;
        }
        let items = self.control.list_library(Some(kind)).await?;
        let mut matching = items.iter().filter(|it| it.kind == kind);
        if matches!(action, Action::List {}) {
            let items = matching.map(summary).collect::<Vec<_>>();
            return Ok(self
                .fence_payload_live(json!({"count":items.len(),"items":items}))
                .await);
        }
        let id = req_str(&args, "item_id")?;
        let item = matching.find(|it| it.id == id).ok_or_else(unavailable)?;
        if matches!(action, Action::Coverage {}) {
            let proof = self.control.library_item_provenance(id).await?;
            if proof["item"]["id"] != id
                || proof["item"]["kind"] != kind.as_str()
                || !proof["coverage"].is_object()
            {
                return Err(unavailable());
            }
            return Ok(self
                .fence_payload_live(json!({"item":summary(item),"coverage":proof["coverage"]}))
                .await);
        }
        let nodes = self.control.library_item_nodes(id).await?;
        let rows = nodes.as_array().ok_or_else(unavailable)?;
        if rows
            .iter()
            .any(|n| n["catalog_item_id"] != id || !n["id"].is_string())
        {
            return Err(unavailable());
        }
        match &action {
            Action::Nodes {} => {
                let nodes = rows.iter().map(node_view).collect::<Vec<_>>();
                return Ok(self
                    .fence_payload_live(
                        json!({"item":summary(item),"count":nodes.len(),"nodes":nodes}),
                    )
                    .await);
            }
            Action::MonitorNode { node_id, .. } => {
                if node_id.trim().is_empty() || !rows.iter().any(|n| n["id"] == *node_id) {
                    return Err(unavailable());
                }
            }
            Action::AddNode { node } => node.validate(kind, rows)?,
            _ => {}
        }
        // Bind the preview to the owner and the current node generations. A restart,
        // reclassification, concurrent edit or different principal invalidates it.
        let generations = rows
            .iter()
            .map(|n| (&n["id"], &n["updated_at"]))
            .collect::<Vec<_>>();
        let review = json!({
            "item": summary(item),
            "updated_at": item.updated_at,
            "nodes_revision": monarr_core::compute_policy_digest(&json!(generations).to_string(),None),
            "change": strip_confirm_token(&args)
        });
        if let Some(preview) = self.confirm_review(name, &args, &review).await? {
            return Ok(preview);
        }
        let result = match action {
            Action::MonitorItem { monitored } => self
                .control
                .update_library_item(id, json!({"monitored":monitored}))
                .await
                .map(|v| json!({"item_id":id,"kind":kind,"monitored":v["monitored"]})),
            Action::MonitorNode { node_id, monitored } => self
                .control
                .library_node_monitor(id, &node_id, monitored)
                .await
                .map(|v| node_view(&v)),
            Action::AddNode { node } => self
                .control
                .add_library_node(id, json!(node))
                .await
                .map(|v| node_view(&v)),
            _ => unreachable!(),
        };
        self.audit_and_fence(name, &op, false, true, id, result)
            .await
    }
}

fn native_id(value: &Value) -> Result<String> {
    match value {
        Value::String(id) if !id.trim().is_empty() => Ok(id.trim().to_owned()),
        Value::Number(n) if n.as_u64().is_some_and(|id| id > 0) => Ok(n.to_string()),
        _ => Err(MonarrError::Parse(
            "expected native ID or positive integer".into(),
        )),
    }
}

impl McpServer {
    pub(super) async fn music_tool(&self, name: &str, args: Value) -> Result<Value> {
        let op = req_str(&args, "action")?.to_ascii_lowercase();
        let allowed: &[&str] = match op.as_str() {
            "snapshot" => &["artist_id"],
            "retag_preview" => &["artist_id", "album_id"],
            "history" => &["artist_id", "album_id", "page", "page_size"],
            "monitor_albums" => &["album_ids", "monitored", "confirm_token"],
            _ => return self.catalog_tool(name, args).await,
        };
        // A malformed or unsupported music filter must never widen the request.
        if args.get("kind").is_some_and(|k| k != "music")
            || args.as_object().is_none_or(|o| {
                o.keys().any(|key| {
                    !matches!(key.as_str(), "action" | "kind") && !allowed.contains(&key.as_str())
                })
            })
        {
            return Err(MonarrError::Parse(
                "unsupported fields for music action".into(),
            ));
        }
        let result = match op.as_str() {
            "snapshot" => {
                self.control
                    .music_catalog_snapshot(music_filter(&args, "artist_id")?)
                    .await?
            }
            "retag_preview" => {
                let artist = args.get("artist_id").map(native_id).transpose()?;
                let album = args.get("album_id").map(native_id).transpose()?;
                self.control
                    .music_retag_preview(artist.as_deref(), album.as_deref())
                    .await?
            }
            "history" => {
                let page_value = |key: &str, max: u32| -> Result<Option<u32>> {
                    args.get(key)
                        .map(|value| {
                            value
                                .as_u64()
                                .and_then(|n| u32::try_from(n).ok())
                                .filter(|n| (1..=max).contains(n))
                                .ok_or_else(|| {
                                    MonarrError::Parse(format!("'{key}' must be in 1..={max}"))
                                })
                        })
                        .transpose()
                };
                self.control
                    .lidarr_history(monarr_core::LidarrHistoryQuery {
                        since: None,
                        artist_ids: music_filter(&args, "artist_id")?.into_iter().collect(),
                        album_id: music_filter(&args, "album_id")?,
                        download_id: None,
                        event_types: Vec::new(),
                        include_artist: true,
                        include_album: true,
                        include_track: true,
                        ascending: false,
                        page: page_value("page", u32::MAX)?,
                        page_size: page_value("page_size", 200)?.unwrap_or(50),
                    })
                    .await?
            }
            "monitor_albums" => {
                let raw = args["album_ids"]
                    .as_array()
                    .filter(|ids| (1..=200).contains(&ids.len()))
                    .ok_or_else(|| {
                        MonarrError::Parse("album_ids requires 1 to 200 entries".into())
                    })?;
                let ids = raw.iter().map(native_id).collect::<Result<Vec<_>>>()?;
                if ids.iter().collect::<std::collections::HashSet<_>>().len() != ids.len() {
                    return Err(MonarrError::Parse("duplicate album_id in batch".into()));
                }
                let monitored = args["monitored"]
                    .as_bool()
                    .ok_or_else(|| MonarrError::Parse("missing 'monitored' boolean".into()))?;
                crate::recovery::require_unrestricted_roots()?;
                let review = json!({"album_ids":&ids, "monitored":monitored});
                if let Some(preview) = self.confirm_review(name, &args, &review).await? {
                    return Ok(preview);
                }
                let res = self.control.music_albums_monitor(ids, monitored).await;
                return self
                    .audit_and_fence(name, &op, false, true, "album monitoring", res)
                    .await;
            }
            _ => unreachable!(),
        };
        Ok(self.fence_payload_live(result).await)
    }
}

#[cfg(test)]
#[path = "catalog_tests.rs"]
mod tests;
