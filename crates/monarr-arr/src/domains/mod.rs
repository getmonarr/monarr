pub mod book_spine;
#[cfg(feature = "feeds")]
mod feed_recycle;
#[cfg(feature = "feeds")]
pub mod feeds;
pub mod illustrated_pages;
#[cfg(feature = "media-music")]
pub mod music;
#[cfg(feature = "radarr")]
pub mod radarr;
#[cfg(feature = "media-books")]
pub mod reader_calibre;
pub mod reader_delivery;
pub mod reader_http;
pub mod reader_observation;
#[cfg(any(feature = "media-books", feature = "media-illustrated"))]
pub mod reading;
#[cfg(feature = "sonarr")]
pub mod sonarr;
#[cfg(feature = "feeds")]
pub mod youtube;
#[cfg(any(feature = "feeds", feature = "sonarr"))]
pub mod youtube_identity;
#[cfg(feature = "feeds")]
pub mod youtube_native_extractor;
#[cfg(feature = "feeds")]
pub mod youtube_native_muxer;
#[cfg(feature = "feeds")]
pub mod youtube_qr;

use monarr_core::{ArrCatalogDomain, ModuleId};

#[allow(clippy::vec_init_then_push)]
pub fn active_domains() -> Vec<Box<dyn ArrCatalogDomain>> {
    #[allow(unused_mut)]
    let mut out: Vec<Box<dyn ArrCatalogDomain>> = Vec::new();
    #[cfg(feature = "sonarr")]
    out.push(Box::new(sonarr::SonarrDomain));
    #[cfg(feature = "radarr")]
    out.push(Box::new(radarr::RadarrDomain));
    #[cfg(feature = "feeds")]
    out.push(Box::new(feeds::FeedsDomain));
    #[cfg(feature = "media-music")]
    out.push(Box::new(music::MusicDomain));
    #[cfg(feature = "media-books")]
    out.push(Box::new(reading::ReadingDomain::books()));
    #[cfg(feature = "media-illustrated")]
    out.push(Box::new(reading::ReadingDomain::illustrated()));
    out
}

pub fn find_domain(id: ModuleId) -> Option<Box<dyn ArrCatalogDomain>> {
    active_domains().into_iter().find(|d| d.meta().id == id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use monarr_core::MediaKind;
    use std::collections::HashSet;

    #[test]
    fn active_domains_are_unique_and_feature_aware_for_find_domain() {
        let domains = active_domains();
        let mut seen = HashSet::new();
        for domain in &domains {
            let id = domain.meta().id;
            assert!(seen.insert(id), "duplicate active domain for {id}");
            let found = find_domain(id).expect("find_domain should resolve active domain");
            assert_eq!(found.meta().id, id);
        }

        assert_eq!(
            find_domain(ModuleId::MediaTv).is_some(),
            cfg!(feature = "sonarr")
        );
        assert_eq!(
            find_domain(ModuleId::MediaMovies).is_some(),
            cfg!(feature = "radarr")
        );
        assert_eq!(
            find_domain(ModuleId::MediaFeeds).is_some(),
            cfg!(feature = "feeds")
        );
        assert_eq!(
            find_domain(ModuleId::MediaMusic).is_some(),
            cfg!(feature = "media-music")
        );
        assert_eq!(
            find_domain(ModuleId::MediaBooks).is_some(),
            cfg!(feature = "media-books")
        );
        assert_eq!(
            find_domain(ModuleId::MediaIllustrated).is_some(),
            cfg!(feature = "media-illustrated")
        );
        if cfg!(feature = "media-books") {
            let books = find_domain(ModuleId::MediaBooks).expect("MediaBooks domain expected");
            assert_eq!(
                books.meta().supported_kinds,
                vec![MediaKind::Book, MediaKind::Audiobook]
            );
        }
        if cfg!(feature = "media-illustrated") {
            let illustrated =
                find_domain(ModuleId::MediaIllustrated).expect("MediaIllustrated domain expected");
            assert_eq!(
                illustrated.meta().supported_kinds,
                vec![MediaKind::Comic, MediaKind::Manga]
            );
        }
        assert!(find_domain(ModuleId::Indexers).is_none());
    }
}
