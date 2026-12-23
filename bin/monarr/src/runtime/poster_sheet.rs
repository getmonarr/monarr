//! The picture behind the wall of transfers: every title's poster, small, on
//! one signed JPEG. It is drawn when a browser first asks for it.
use super::*;
use monarr_kernel::control::{TransferLibrary, TransferTitle};
use std::collections::HashMap;

/// Catalog IDs name their source, so none can start like this.
pub(super) const SHEET_ID: &str = "poster-sheet-";

struct SheetTitle {
    title: TransferTitle,
    /// Changes when the title should show a different poster.
    poster_key: Option<String>,
}

impl MonarrRuntime {
    /// Leave out a transfer that points at several titles instead of guessing.
    async fn sheet_titles(&self) -> Result<(Vec<SheetTitle>, HashMap<String, usize>)> {
        let mut owners: HashMap<String, Option<String>> = HashMap::new();
        for binding in self.db.list_all_transfer_bindings().await? {
            owners
                .entry(binding.info_hash.trim().to_ascii_lowercase())
                .and_modify(|id| {
                    if id.as_deref() != Some(binding.catalog_item_id.as_str()) {
                        *id = None;
                    }
                })
                .or_insert(Some(binding.catalog_item_id));
        }
        self.name_strangers(&mut owners).await?;
        let mut ids: Vec<String> = owners.values().flatten().cloned().collect();
        ids.sort_unstable();
        ids.dedup();
        // This lookup never returns a restricted title.
        let mut items = self.db.get_catalog_items_by_ids(&ids).await?;
        items.retain(|item| self.gate_media_kind(Some(item.kind)).is_ok());
        items.sort_unstable_by(|a, b| a.id.cmp(&b.id));
        items.truncate(monarr_storage::poster_sheet::MAX_TILES);
        let titles = self.titled(items).await?;
        let places: HashMap<&str, usize> = titles
            .iter()
            .enumerate()
            .map(|(place, t)| (t.title.id.as_str(), place))
            .collect();
        let links = owners
            .into_iter()
            .filter_map(|(hash, id)| Some((hash, *places.get(id?.as_str())?)))
            .collect();
        Ok((titles, links))
    }

    /// Most seeds may come from another program or an earlier library. Those
    /// Monarr never linked are recognized by their release name.
    async fn name_strangers(&self, owners: &mut HashMap<String, Option<String>>) -> Result<()> {
        // This list already leaves out the transfers of restricted titles.
        let mut strangers = self.list_transfers().await.unwrap_or_default();
        strangers.retain(|t| !owners.contains_key(&t.info_hash.trim().to_ascii_lowercase()));
        if strangers.is_empty() {
            return Ok(());
        }
        let mut names = super::release_names::Names::default();
        for kind in [MediaKind::Tv, MediaKind::Movie] {
            if self.gate_media_kind(Some(kind)).is_err() {
                continue;
            }
            for item in self.db.list_catalog_items(Some(kind)).await? {
                names.add(
                    item.id,
                    item.kind,
                    item.title,
                    item.year,
                    &item.metadata_json,
                );
            }
        }
        let found = tokio::task::spawn_blocking(move || {
            strangers
                .into_iter()
                .filter_map(|t| {
                    let id = names.find(&t.name)?.to_string();
                    Some((t.info_hash.trim().to_ascii_lowercase(), Some(id)))
                })
                .collect::<Vec<_>>()
        })
        .await
        .map_err(|e| MonarrError::Internal(format!("release names: {e}")))?;
        owners.extend(found);
        Ok(())
    }

    /// Each title with the poster the library shows for it, in the same order.
    async fn titled(&self, items: Vec<monarr_core::CatalogItem>) -> Result<Vec<SheetTitle>> {
        let plex_mode = if self.registry.is_enabled_sync(ModuleId::Plex) {
            let plex = self.config.read().await.effective_plex_config();
            plex.artwork_mode.to_ascii_lowercase()
        } else {
            "off".to_string()
        };
        let rows: HashMap<String, monarr_db::CatalogArtworkRow> = self
            .db
            .list_all_catalog_artwork()
            .await?
            .into_iter()
            .filter(|row| row.kind == "poster" && row.season_number < 0)
            .map(|row| (row.catalog_item_id.clone(), row))
            .collect();
        let mut plex: HashMap<String, String> = HashMap::new();
        if plex_mode != "off" {
            for item in self.db.list_plex_items(None).await? {
                if let (Some(id), Some(path)) = (item.catalog_item_id, item.thumb_path) {
                    if !path.is_empty() && matches!(item.item_type.as_str(), "show" | "movie") {
                        plex.insert(id, path);
                    }
                }
            }
        }

        Ok(items
            .into_iter()
            .map(|item| {
                let row = rows.get(&item.id);
                let thumb = plex.get(&item.id);
                let slot = (item.id.as_str(), "poster", "poster_url");
                let (poster, source, pinned) =
                    self.artwork_slot(&item.metadata_json, slot, row, thumb.is_some(), &plex_mode);
                let poster_key = poster.as_ref().map(|_| {
                    let picked = row.map(|row| {
                        let at = pinned.then(|| row.updated_at.timestamp_micros());
                        (row.source_ref.as_str(), at)
                    });
                    let native = item.metadata_json.get("poster_url");
                    json!([source, picked, thumb, native]).to_string()
                });
                SheetTitle {
                    title: TransferTitle {
                        kind: item.kind.as_str().to_string(),
                        title: item.title,
                        poster_url: poster,
                        id: item.id,
                    },
                    poster_key,
                }
            })
            .collect())
    }

    /// Give a calendar entry without a picture the poster of its title. One that
    /// already names a picture keeps it.
    #[cfg(feature = "media-library")]
    pub(super) async fn add_calendar_posters(&self, calendar: &mut Value) -> Result<()> {
        let bare = |entry: &Value| {
            let named = entry.get("poster_url").and_then(Value::as_str);
            named.is_none_or(|url| url.trim().is_empty())
        };
        let Some(entries) = calendar.get_mut("items").and_then(Value::as_array_mut) else {
            return Ok(());
        };
        let mut ids: Vec<String> = entries
            .iter()
            .filter(|entry| bare(entry))
            .filter_map(|entry| Some(entry.get("catalog_item_id")?.as_str()?.to_string()))
            .collect();
        ids.sort_unstable();
        ids.dedup();
        if ids.is_empty() {
            return Ok(());
        }
        // This lookup never returns a restricted title.
        let items = self.db.get_catalog_items_by_ids(&ids).await?;
        let posters: HashMap<String, String> = self
            .titled(items)
            .await?
            .into_iter()
            .filter_map(|t| Some((t.title.id, t.title.poster_url?)))
            .collect();
        for entry in entries.iter_mut().filter(|entry| bare(entry)) {
            let id = entry.get("catalog_item_id").and_then(Value::as_str);
            let Some(poster) = id.and_then(|id| posters.get(id)) else {
                continue;
            };
            entry["poster_url"] = json!(poster);
        }
        Ok(())
    }

    pub(super) async fn cp_transfer_library(&self) -> Result<TransferLibrary> {
        let (titles, links) = self.sheet_titles().await?;
        let sheet_url = titles.iter().any(|t| t.poster_key.is_some()).then(|| {
            let id = format!("{SHEET_ID}{}", version(&titles));
            self.artwork_store.sign_url(&id)
        });
        Ok(TransferLibrary {
            sheet_url,
            sheet_columns: monarr_storage::poster_sheet::columns(titles.len()),
            titles: titles.into_iter().map(|t| t.title).collect(),
            links,
        })
    }

    #[cfg(feature = "media-library")]
    async fn cached_sheet(&self, version: &str) -> Option<(Vec<u8>, String)> {
        let store = &self.artwork_store;
        match store.read_cached_async(&sheet_key(version)).await {
            Some(sheet) => Some(sheet),
            None => store.read_cached_async(&partial_key(version)).await,
        }
    }

    /// The caller has already checked the signature, which only an admin can get.
    #[cfg(feature = "media-library")]
    pub(super) async fn cp_poster_sheet(&self, wanted: &str) -> Result<(Vec<u8>, String)> {
        use futures::StreamExt as _;
        use monarr_storage::poster_sheet;

        if let Some(sheet) = self.cached_sheet(wanted).await {
            return Ok(sheet);
        }
        let _drawing = self.poster_sheet_build.lock().await;
        if let Some(sheet) = self.cached_sheet(wanted).await {
            return Ok(sheet);
        }
        let (titles, _) = self.sheet_titles().await?;
        if version(&titles) != wanted {
            return Err(MonarrError::NotFound(
                "the library changed; ask for the transfers again".into(),
            ));
        }
        let expected = titles.iter().filter(|t| t.poster_key.is_some()).count();
        // Each small poster is kept, so a dropped request does not start over.
        let tiles: Vec<Option<Vec<u8>>> = futures::stream::iter(titles)
            .map(|title| async move {
                let key = format!(
                    "tile:{}:{}:{}",
                    poster_sheet::SHEET_VERSION,
                    title.title.id,
                    title.poster_key?
                );
                if let Some((tile, _)) = self.artwork_store.read_cached_async(&key).await {
                    return Some(tile);
                }
                let (poster, _) = self
                    .cp_artwork_bytes(&title.title.id, "poster", -1, None)
                    .await
                    .ok()?;
                let tile = tokio::task::spawn_blocking(move || poster_sheet::tile(&poster))
                    .await
                    .ok()?
                    .ok()?;
                if let Err(error) = self
                    .artwork_store
                    .write_cached_async(&key, tile.clone(), "image/jpeg".into())
                    .await
                {
                    tracing::warn!(%error, "small poster was not cached");
                }
                Some(tile)
            })
            .buffered(4)
            .collect()
            .await;
        let complete = tiles.iter().flatten().count() == expected;
        let sheet = tokio::task::spawn_blocking(move || poster_sheet::assemble(&tiles))
            .await
            .map_err(|e| MonarrError::Internal(format!("poster sheet: {e}")))??;
        let key = if complete {
            sheet_key(wanted)
        } else {
            partial_key(wanted)
        };
        if let Err(error) = self
            .artwork_store
            .write_cached_async(&key, sheet.clone(), "image/jpeg".into())
            .await
        {
            tracing::warn!(%error, "poster sheet was not cached");
        }
        Ok((sheet, "image/jpeg".into()))
    }
}

fn version(titles: &[SheetTitle]) -> String {
    let mut hash = ring::digest::Context::new(&ring::digest::SHA256);
    hash.update(monarr_storage::poster_sheet::SHEET_VERSION.as_bytes());
    for title in titles {
        hash.update(
            json!([title.title.id, title.poster_key])
                .to_string()
                .as_bytes(),
        );
    }
    hex::encode(hash.finish())
}

#[cfg(feature = "media-library")]
fn sheet_key(version: &str) -> String {
    format!("sheet:{version}")
}

/// Try again within the hour for the posters that could not be fetched.
#[cfg(feature = "media-library")]
fn partial_key(version: &str) -> String {
    let hour = chrono::Utc::now().timestamp() / 3600;
    format!("sheet:{version}:{hour}")
}
