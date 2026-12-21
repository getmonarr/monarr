use super::*;
use monarr_core::{ExternalIdRef, ExternalIdScheme};

/// Only provider-specific, validated identifiers may enter a catalog lookup.
/// The same number in two provider namespaces need not refer to the same show.
pub(super) type Identity = std::collections::BTreeMap<&'static str, String>;

pub(in crate::domains::youtube) fn split_locale(title: &str) -> (&str, Option<String>) {
    if let Some((name, lang)) = title.strip_suffix(')').and_then(|s| s.rsplit_once(" (")) {
        if !name.is_empty() && lang.len() == 2 && lang.bytes().all(|b| b.is_ascii_uppercase()) {
            // Common production-country suffixes distinguish remakes. In
            // particular (UK) and (CA) do not request Ukrainian or Catalan.
            if matches!(lang, "US" | "UK" | "AU" | "CA") {
                return (name, None);
            }
            return (name, Some(lang.to_ascii_lowercase()));
        }
    }
    (title, None)
}

pub(super) fn series_ids(item: &CatalogItem, ids: &[ExternalIdRef]) -> Result<Identity> {
    let mut keys = Identity::new();
    let raw = item.external_id.as_deref().unwrap_or("").trim();
    for (scheme, property) in [
        (ExternalIdScheme::Tvdb, "P4835"),
        (ExternalIdScheme::Tmdb, "P4983"),
        (ExternalIdScheme::TvMaze, "P8600"),
        (ExternalIdScheme::Imdb, "P345"),
    ] {
        let key = scheme.as_str();
        let prefixed = raw
            .strip_prefix(&format!("{key}:"))
            .or_else(|| (scheme == ExternalIdScheme::Imdb && raw.starts_with("tt")).then_some(raw));
        let inline = &item.metadata_json[format!("{key}_id")];
        let metadata = match inline {
            Value::Null => None,
            Value::String(s) => Some(s.clone()),
            _ => Some(inline.to_string()),
        };
        for s in ids
            .iter()
            .filter(|r| r.scheme == scheme)
            .map(|r| r.value.as_str())
            .chain(prefixed)
            .chain(metadata.as_deref())
        {
            let s = s.trim();
            if s.is_empty() || s == "0" {
                continue;
            }
            let valid = if scheme == ExternalIdScheme::Imdb {
                s.strip_prefix("tt").is_some_and(|n| {
                    (7..=12).contains(&n.len()) && n.bytes().all(|b| b.is_ascii_digit())
                })
            } else {
                s.bytes().all(|b| b.is_ascii_digit())
                    && !s.starts_with('0')
                    && s.parse::<u64>().is_ok()
            };
            if !valid || keys.insert(property, s.to_owned()).is_some_and(|v| v != s) {
                return Err(conflict());
            }
        }
    }
    Ok(keys)
}

impl YouTubeEngine {
    /// A localized filesystem entry can share a release calendar with its
    /// unambiguous provider-mapped sibling. This performs no network lookup.
    pub async fn youtube_edition_source(&self, item: &CatalogItem) -> Result<Option<String>> {
        if split_locale(&item.title).1.is_none() {
            return Ok(None);
        }
        let ids = self.db.list_external_ids(&item.id).await?;
        Ok(self
            .series_identity(item, &ids)
            .await?
            .and_then(|(_, sibling)| sibling))
    }

    pub(super) async fn series_identity(
        &self,
        item: &CatalogItem,
        ids: &[ExternalIdRef],
    ) -> Result<Option<(Identity, Option<String>)>> {
        if item.kind != MediaKind::Tv {
            return Ok(None);
        }
        let keys = series_ids(item, ids)?;
        if !keys.is_empty() {
            return Ok(Some((keys, None)));
        }
        // A filesystem language edition may share the provider identity of a
        // unique adjacent series. Never inherit a sibling's channel or locale.
        let (base_title, lang) = split_locale(&item.title);
        if lang.is_none()
            || item.root_path.file_name().and_then(|s| s.to_str()) != Some(&item.title)
        {
            return Ok(None);
        }
        let base = item.root_path.with_file_name(base_title);
        if base.parent() != item.root_path.parent() {
            return Ok(None);
        }
        let title = base_title.to_owned();
        let matches = self
            .db
            .with_conn(move |conn| {
                let err = |e: monarr_db::rusqlite::Error| MonarrError::Database(e.to_string());
                let sql = "SELECT id FROM catalog_items WHERE kind='tv' AND title=?1 AND root_path=?2 LIMIT 2";
                let mut stmt = conn.prepare_cached(sql).map_err(err)?;
                let rows = stmt
                    .query_map(params![title, base.to_string_lossy()], |r| {
                        r.get::<_, String>(0)
                    })
                    .map_err(err)?;
                rows.collect::<std::result::Result<Vec<_>, _>>()
                    .map_err(err)
            })
            .await?;
        let [id] = matches.as_slice() else {
            return Ok(None);
        };
        let Some(sibling) = self.db.get_catalog_item(id).await? else {
            return Ok(None);
        };
        if sibling.kind != MediaKind::Tv
            || item.year.zip(sibling.year).is_some_and(|(a, b)| a != b)
            || sibling.root_path.parent() != item.root_path.parent()
            || sibling.title != base_title
            || !sibling.root_path.ends_with(&sibling.title)
        {
            return Ok(None);
        }
        let keys = series_ids(&sibling, &self.db.list_external_ids(id).await?)?;
        Ok((!keys.is_empty()).then_some((keys, Some(sibling.id))))
    }
}
