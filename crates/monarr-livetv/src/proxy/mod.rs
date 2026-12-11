pub mod failover;
pub mod hls_follower;
pub mod hub;
pub mod ingest_pipe;
pub mod live_hls;
pub mod ts_sync;
pub mod web_player;

pub use failover::{cooldown_secs_for_failures, FailoverState, FailoverTracker};
pub use hub::{
    ChannelSessionSnapshot, ClientConnectMeta, ClientSessionInfo, ClientStreamHandle,
    PassthroughGuard, ProviderSlotStatus, StreamHub, SubscribeOutcome, TelemetrySnapshot,
};
pub use ingest_pipe::PumpEvent;
pub use live_hls::{cleanup_orphan_hls_dirs, read_live_hls_segment, LiveHlsDir};
pub use ts_sync::{TsPrebuffer, TsSyncFramer, TS_PACKET_SIZE, TS_SYNC_BYTE};
