//! A strict view of one Plex item. The normal browse parser tolerates missing
//! parts and fields. Silently dropping a part is unsafe for a positive label.
use super::{hold, require, LABEL};
use crate::PlexClient;
use monarr_core::Result;
use monarr_kernel::read_bounded_json;
use reqwest::Method;
use serde_json::Value;
use std::collections::BTreeSet;

pub(super) fn key(s: &str) -> Result<&str> {
    require(
        !s.starts_with('0') && s.bytes().all(|b| b.is_ascii_digit()) && s.parse::<u64>().is_ok(),
    )?;
    Ok(s)
}

fn number(v: &Value) -> Result<u64> {
    v.as_u64()
        .or_else(|| v.as_str()?.parse().ok())
        .ok_or_else(hold)
}

fn array(v: &Value) -> Result<&[Value]> {
    v.as_array().map(Vec::as_slice).ok_or_else(hold)
}

fn optional_array<'a>(v: &'a Value, field: &str) -> Result<&'a [Value]> {
    v.get(field).map_or(Ok(&[]), array)
}

pub(super) fn valid_path(path: &str) -> bool {
    path.starts_with('/')
        && !path.contains('\\')
        && !path.chars().any(char::is_control)
        && path[1..].split('/').all(|p| !matches!(p, "" | "." | ".."))
}

fn parts(item: &Value) -> Result<BTreeSet<String>> {
    let mut paths = BTreeSet::new();
    for media in array(&item["Media"])? {
        let parts = array(&media["Part"])?;
        require(!parts.is_empty())?;
        for part in parts {
            let path = part["file"].as_str().ok_or_else(hold)?;
            require(valid_path(path) && paths.insert(path.to_owned()) && paths.len() <= 64)?;
            for field in ["accessible", "exists"] {
                if let Some(flag) = part.get(field) {
                    require(flag == true || flag == 1 || flag == "1")?;
                }
            }
        }
    }
    require(!paths.is_empty())?;
    Ok(paths)
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct Item {
    pub rating: String,
    pub section: String,
    pub guid: String,
    pub episode: Option<(String, i32, i32)>,
    pub parts: BTreeSet<String>,
    pub label_id: Option<u64>,
    pub updated: u64,
    pub locked: bool,
    pub others: BTreeSet<String>,
}

impl Item {
    pub(super) fn parse(doc: &Value, rating: &str) -> Result<Self> {
        let container = &doc["MediaContainer"];
        let [v] = array(&container["Metadata"])? else {
            return Err(hold());
        };
        require(container["size"] == 1 && v["ratingKey"] == key(rating)?)?;
        let section = number(
            v.get("librarySectionID")
                .unwrap_or(&container["librarySectionID"]),
        )?;
        require(
            section > 0
                && container
                    .get("librarySectionID")
                    .is_none_or(|id| number(id).ok() == Some(section)),
        )?;
        let guid = v["guid"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(hold)?;
        let episode = match v["type"].as_str() {
            Some("movie") => None,
            Some("episode") => Some((
                key(v["grandparentRatingKey"].as_str().ok_or_else(hold)?)?.to_owned(),
                i32::try_from(number(&v["parentIndex"])?).map_err(|_| hold())?,
                i32::try_from(number(&v["index"])?).map_err(|_| hold())?,
            )),
            _ => return Err(hold()),
        };
        let mut label_id = None;
        let mut others = BTreeSet::new();
        for label in optional_array(v, "Label")? {
            let tag = label["tag"].as_str().ok_or_else(hold)?;
            require(!tag.trim().is_empty() && !tag.chars().any(char::is_control))?;
            if tag.trim().eq_ignore_ascii_case(LABEL) {
                require(tag == LABEL && label_id.is_none())?;
                let id = number(&label["id"])?;
                require(id > 0)?;
                label_id = Some(id);
            } else {
                require(others.insert(tag.into()))?;
            }
        }
        // Never take ownership of, unlock, or force edits to a locked field.
        let locked = optional_array(v, "Field")?.iter().any(|f| {
            matches!(f["name"].as_str(), Some("label" | "labels"))
                && !(f["locked"] == false || f["locked"] == 0 || f["locked"] == "0")
        });
        let updated = number(&v["updatedAt"])?;
        require(updated > 0)?;
        Ok(Self {
            rating: rating.into(),
            section: section.to_string(),
            guid: guid.to_owned(),
            episode,
            parts: parts(v)?,
            label_id,
            updated,
            locked,
            others,
        })
    }

    pub(super) fn confirms(&self, after: &Self, add: bool) -> bool {
        let mut expected = self.clone();
        expected.label_id = after.label_id;
        expected.updated = after.updated;
        after.updated >= self.updated && after.label_id.is_some() == add && &expected == after
    }

    fn edit_path(&self, add: bool) -> Result<String> {
        require(!self.locked && self.label_id.is_some() != add)?;
        // Plex tag delta syntax. Never set label.locked, replace metadata, or
        // submit any user-defined label as part of a removal.
        let mut query = url::form_urlencoded::Serializer::new(String::new());
        query.append_pair("type", if self.episode.is_some() { "4" } else { "1" });
        query.append_pair("id", key(&self.rating)?);
        query.append_pair(
            if add {
                "label[0].tag.tag"
            } else {
                "label[].tag.tag-"
            },
            LABEL,
        );
        Ok(format!(
            "/library/sections/{}/all?{}",
            key(&self.section)?,
            query.finish()
        ))
    }
}

impl PlexClient {
    pub(super) async fn label_item(&self, rating: &str) -> Result<Item> {
        let path = format!("/library/metadata/{}?includeGuids=1", key(rating)?);
        let response = self.send_method(Method::GET, &path, &[], None).await?;
        let doc: Value = read_bounded_json(response, 4 * 1024 * 1024).await?;
        Item::parse(&doc, rating)
    }

    pub(super) async fn edit_verified_label(&self, item: &Item, add: bool) -> Result<()> {
        self.send_method(Method::PUT, &item.edit_path(add)?, &[], None)
            .await?;
        Ok(())
    }

    // The ordinary section index contains shows. Narrow to their file-backed
    // episodes and reject partial or shifting pages instead of guessing a key.
    pub(super) async fn episode_target(&self, show: &str, target: &str) -> Result<Option<String>> {
        let path = format!("/library/metadata/{}/allLeaves", key(show)?);
        let mut seen = BTreeSet::new();
        let mut found = None;
        let mut total = None;
        for _ in 0..50 {
            let response = self
                .send_method(
                    Method::GET,
                    &path,
                    &[
                        ("X-Plex-Container-Start", seen.len().to_string()),
                        ("X-Plex-Container-Size", "200".into()),
                    ],
                    None,
                )
                .await?;
            let doc: Value = read_bounded_json(response, 16 * 1024 * 1024).await?;
            let c = &doc["MediaContainer"];
            let count = number(&c["totalSize"])?;
            require(count <= 10000 && total.replace(count).is_none_or(|n| n == count))?;
            let rows = optional_array(c, "Metadata")?;
            require(number(&c["size"])? == rows.len() as u64 && rows.len() <= 200)?;
            for row in rows {
                let id = key(row["ratingKey"].as_str().ok_or_else(hold)?)?;
                require(
                    row["type"] == "episode"
                        && row["grandparentRatingKey"] == show
                        && seen.insert(id.to_owned()),
                )?;
                if parts(row)?.contains(target) {
                    require(found.replace(id.to_owned()).is_none())?;
                }
            }
            if seen.len() as u64 == count {
                return Ok(found);
            }
            require(!rows.is_empty() && (seen.len() as u64) < count)?;
        }
        Err(hold())
    }
}
