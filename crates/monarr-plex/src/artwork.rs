use crate::client::PlexClient;
use monarr_core::Result;
pub use monarr_storage::ArtworkStore;
use std::path::PathBuf;

pub type ArtworkCache = ArtworkStore;

/// Helper extensions on `ArtworkStore` for Plex Media Server transcoded thumbs & fanart.
#[async_trait::async_trait]
pub trait PlexArtworkExt {
    async fn get_or_fetch_plex_thumb(
        &self,
        client: &PlexClient,
        cache_key: &str,
        thumb_path: &str,
    ) -> Result<(Vec<u8>, String)>;

    async fn get_or_fetch_plex_art(
        &self,
        client: &PlexClient,
        cache_key: &str,
        art_path: &str,
    ) -> Result<(Vec<u8>, String)>;
}

#[async_trait::async_trait]
impl PlexArtworkExt for ArtworkStore {
    async fn get_or_fetch_plex_thumb(
        &self,
        client: &PlexClient,
        cache_key: &str,
        thumb_path: &str,
    ) -> Result<(Vec<u8>, String)> {
        self.get_or_fetch(cache_key, || async move {
            client.fetch_transcoded_artwork(thumb_path, 342, 513).await
        })
        .await
    }

    async fn get_or_fetch_plex_art(
        &self,
        client: &PlexClient,
        cache_key: &str,
        art_path: &str,
    ) -> Result<(Vec<u8>, String)> {
        self.get_or_fetch(cache_key, || async move {
            client.fetch_transcoded_artwork(art_path, 1280, 720).await
        })
        .await
    }
}

pub fn create_artwork_cache(
    dir: PathBuf,
    max_mb: u64,
    hmac_secret: &[u8],
) -> Result<ArtworkCache> {
    ArtworkStore::new(dir, max_mb, hmac_secret)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn prunes_oldest_entries_when_over_quota() {
        let dir = tempdir().unwrap();
        let mut cache = ArtworkCache::new(dir.path().to_path_buf(), 4, b"secret-key").unwrap();
        cache.set_max_bytes_for_test(200);

        cache
            .write_cached("k1", &vec![1u8; 100], "image/jpeg")
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        cache
            .write_cached("k2", &vec![2u8; 100], "image/jpeg")
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        cache
            .write_cached("k3", &vec![3u8; 100], "image/jpeg")
            .unwrap();

        assert!(cache.read_cached("k1").is_none());
        assert!(cache.read_cached("k2").is_some());
        assert!(cache.read_cached("k3").is_some());
    }
}
