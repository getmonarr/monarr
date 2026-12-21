use monarr_core::{CatalogItem, ExternalIdRef, ExternalIdScheme, MediaKind, MonarrError, Result};

pub fn is_valid_channel_id(s: &str) -> bool {
    s.starts_with("UC")
        && s.len() == 24
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// A title, handle, subscription or YouTube badge is not proof of an
/// association with this catalog item. Explicit catalog links take precedence.
pub fn official_channels(item: &CatalogItem, ids: &[ExternalIdRef]) -> Result<Vec<String>> {
    let mut channels = Vec::new();
    match item.kind {
        MediaKind::Tv | MediaKind::Movie => {
            for ext in ids
                .iter()
                .filter(|id| id.scheme == ExternalIdScheme::YouTubeChannel)
            {
                if !is_valid_channel_id(&ext.value) {
                    return Err(MonarrError::Policy(
                        "Invalid linked YouTube channel ID.".into(),
                    ));
                }
                channels.push(ext.value.clone());
            }
        }
        MediaKind::ChannelFeed
            if item.metadata_json["source"] == "youtube"
                && item.metadata_json["source_kind"] == "channel" =>
        {
            if let Some(id) = item
                .external_id
                .as_deref()
                .filter(|id| is_valid_channel_id(id) && item.metadata_json["channel_id"] == *id)
            {
                channels.push(id.to_string());
            }
        }
        _ => {}
    }
    Ok(channels)
}
