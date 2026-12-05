#[cfg(feature = "chaptarr")]
pub mod chaptarr;
#[cfg(feature = "feeds")]
pub mod feeds;
#[cfg(feature = "kaizoku")]
pub mod kaizoku;
#[cfg(feature = "kapowarr")]
pub mod kapowarr;
#[cfg(feature = "lidarr")]
pub mod lidarr;
#[cfg(feature = "radarr")]
pub mod radarr;
#[cfg(feature = "sonarr")]
pub mod sonarr;
#[cfg(feature = "whisparr")]
pub mod whisparr;
#[cfg(feature = "feeds")]
pub mod youtube;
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
    #[cfg(feature = "lidarr")]
    out.push(Box::new(lidarr::LidarrDomain));
    #[cfg(feature = "chaptarr")]
    out.push(Box::new(chaptarr::ChaptarrDomain));
    #[cfg(feature = "kapowarr")]
    out.push(Box::new(kapowarr::KapowarrDomain));
    #[cfg(feature = "kaizoku")]
    out.push(Box::new(kaizoku::KaizokuDomain));
    #[cfg(feature = "whisparr")]
    out.push(Box::new(whisparr::WhisparrDomain));
    #[cfg(feature = "feeds")]
    out.push(Box::new(feeds::FeedsDomain));
    out
}

pub fn find_domain(id: ModuleId) -> Option<Box<dyn ArrCatalogDomain>> {
    active_domains().into_iter().find(|d| d.meta().id == id)
}
