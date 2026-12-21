//! A translated premiere can air much later than the catalog premiere.
//! Obtain its publisher's number from a separately verified original upload.
//! Never turn season-relative numbering or an inferred translation into proof.
use super::*;

pub(super) struct Dub {
    pub url: String,
    pub number: u32,
    pub caption: String,
}

pub(super) fn english_dub(link: &AutomaticLink, node: &CatalogNode) -> bool {
    link.language == "en"
        && node
            .title
            .chars()
            .any(|c| matches!(c, 'А'..='я' | 'Ё' | 'ё'))
}

fn same_release(node: &CatalogNode, date: &str, original_secs: u64, seconds: u64) -> bool {
    let (Some(air), Ok(upload)) = (
        node.air_or_release_at,
        chrono::NaiveDate::parse_from_str(date, "%Y%m%d"),
    ) else {
        return false;
    };
    let Some(minutes) = node.domain_meta["runtime"]
        .as_u64()
        .filter(|m| (1..=60).contains(m))
    else {
        return false;
    };
    let expected = minutes * 60;
    // A premiere may contain a second segment. Never accept an arbitrary
    // collection, a clip, or a substantially different cut.
    upload >= air.date_naive()
        && upload <= Utc::now().date_naive()
        && (expected * 3 / 4..=expected * 2 + 60).contains(&seconds)
        && seconds.abs_diff(original_secs) <= 30
}

fn video_row<'a>(r: &'a Value, link: &AutomaticLink) -> Option<(&'a str, String, String)> {
    if r["channel_id"] != link.channel_id {
        return None;
    }
    let (url, video) = validate_wanted_youtube_url(r["webpage_url"].as_str()?).ok()?;
    (r["video_id"] == video).then_some((r["title"].as_str()?, url, video))
}

impl MonarrRuntime {
    pub(super) async fn localized_episode(
        &self,
        item: &CatalogItem,
        node: &CatalogNode,
        link: &AutomaticLink,
    ) -> Result<Option<Dub>> {
        if !english_dub(link, node)
            || node.index_number.is_none_or(|n| n <= 0)
            || node.domain_meta["runtime"].as_u64().is_none()
        {
            return Ok(None);
        }
        let Some((original, rows)) = self
            .youtube
            .verified_original_uploads(item, link, &node.title)
            .await?
        else {
            return Ok(None);
        };
        let brand = item.title.strip_suffix(" (EN)").unwrap_or(&item.title);
        let edition = format!("{brand} (RU)");
        let mut source = None;
        for row in rows {
            let Some((title, _, video)) = video_row(&row, &original) else {
                continue;
            };
            let Some(n) = MediaManager::russian_youtube_episode(&edition, node, title) else {
                continue;
            };
            if !words(title).starts_with(&format!("{} ", words(&original.title))) {
                continue;
            }
            if source.replace((n, video)).is_some() {
                return Ok(None);
            }
        }
        let Some((number, video)) = source else {
            return Ok(None);
        };
        let (owner, actual, date, original_secs) =
            self.youtube.episode_video_details(&video).await?;
        if owner != original.channel_id
            || !words(&actual).starts_with(&format!("{} ", words(&original.title)))
            || !upload_matches(
                &edition,
                node,
                ListedEpisode::Russian(number),
                &actual,
                &date,
                original_secs,
            )
        {
            return Ok(None);
        }
        let rows = self
            .youtube
            .search_automatic_episode(item, link, &format!("Episode {number}"))
            .await?;
        let mut found = None;
        for row in rows {
            let Some((title, url, id)) = video_row(&row, link) else {
                continue;
            };
            let Some(caption) = dub::english_caption(&link.title, title, number) else {
                continue;
            };
            if found.replace((url, id, caption)).is_some() {
                return Ok(None);
            }
        }
        let Some((url, id, caption)) = found else {
            return Ok(None);
        };
        if id == video || self.youtube.youtube_video_held(&id).await? {
            return Ok(None);
        }
        let release = Dub {
            url,
            number,
            caption,
        };
        if self.dub_on_disk(&item.id, &release).await? {
            return Ok(None);
        }
        let (owner, actual, date, seconds) = self.youtube.episode_video_details(&id).await?;
        if owner != link.channel_id
            || !same_release(node, &date, original_secs, seconds)
            || dub::english_caption(&link.title, &actual, number).as_ref() != Some(&release.caption)
        {
            return Ok(None);
        }
        Ok(Some(release))
    }

    pub(super) async fn dub_on_disk(&self, item_id: &str, release: &Dub) -> Result<bool> {
        Ok(self
            .db
            .list_media_files(Some(item_id.to_owned()))
            .await?
            .iter()
            .any(|file| dub::local_match(&file.path, release.number, &release.caption)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn translations_need_matching_cuts_and_a_known_runtime() {
        let now = Utc::now();
        let node = CatalogNode {
            id: "ep".into(),
            node_kind: CatalogNodeKind::Episode,
            catalog_item_id: "show".into(),
            parent_node_id: None,
            index_number: Some(6),
            secondary_index: Some(24),
            title: "Бум - Бум - Барашек".into(),
            monitored: true,
            air_or_release_at: Some("2024-10-17T00:00:00Z".parse().unwrap()),
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: json!({"runtime":7}),
            created_at: now,
            updated_at: now,
        };
        assert!(same_release(&node, "20250307", 826, 815));
        assert!(!same_release(&node, "20240307", 826, 815));
        assert!(!same_release(&node, "20250307", 826, 452));
        assert!(!same_release(&node, "20250307", 2120, 2120));
        assert!(!same_release(&node, "20250307", 125, 125));
        let mut missing = node;
        missing.domain_meta = json!({});
        assert!(!same_release(&missing, "20250307", 826, 815));
    }
}
