pub mod auth;
pub mod hdhr;
pub mod jellyfin_livetv;
pub mod m3u_out;
pub mod ssdp;
pub mod xtream_server;

use crate::LiveTvEngine;
use axum::Router;

/// Combined downstream protocol router (`/hdhr/*`, `/xc/*`, `/livetv/*`) mounted by `bin/monarr`.
pub fn build_protocol_router(engine: LiveTvEngine) -> Router {
    Router::new()
        .merge(hdhr::hdhr_router(engine.clone()))
        .merge(xtream_server::xtream_server_router(engine.clone()))
        .merge(m3u_out::m3u_out_router(engine))
}

/// Optional Jellyfin-compatible Live TV router (`/LiveTv/*`) merged under `/media`.
pub fn build_jellyfin_livetv_router(engine: LiveTvEngine) -> Router {
    jellyfin_livetv::jellyfin_livetv_router(engine)
}
