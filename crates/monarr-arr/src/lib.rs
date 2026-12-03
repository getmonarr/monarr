pub mod domains;
pub mod lifecycle;
pub mod ops;
pub mod policy;
pub mod postops;
pub mod signal;

use monarr_core::{
    ArrArchetype, ArrModuleMeta, MediaKind, ModuleDescriptor, ModuleId, ModuleState, SafetyVerdict,
    UiSurfaceSpec,
};
use serde_json::{json, Value};
use std::collections::BTreeMap;

/// Shared POSIX inode + Guardian HnR safety verdict enforced across
/// Guardian, Maintainerr (Retention), Tdarr (Transcoder), and Importer.
pub fn compute_safety_verdict(nlink: u64, hnr_locked: bool) -> SafetyVerdict {
    let mut reasons = Vec::new();
    if nlink > 1 {
        reasons.push(format!(
            "inode has nlink={nlink} (>1): hardlinked to active seed/cross-seed"
        ));
    }
    if hnr_locked {
        reasons.push("private-tracker HnR/seeding lock active".to_string());
    }
    SafetyVerdict {
        safe_to_delete_file: nlink <= 1 && !hnr_locked,
        safe_to_transcode_in_place: nlink <= 1 && !hnr_locked,
        hardlink_count: nlink,
        hnr_locked,
        reasons,
    }
}

#[allow(dead_code)]
pub(crate) fn sanitize_path_segment(name: &str) -> String {
    name.chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            other => other,
        })
        .collect::<String>()
        .trim()
        .to_string()
}

/// Canonical registry describing all 32 modular `*arr` capabilities across all 6 archetypes,
/// documenting each module's shared foundation and dissimilar engineering axes.
pub struct ArrEcosystemRegistry;

impl ArrEcosystemRegistry {
    pub fn all_metadata() -> Vec<ArrModuleMeta> {
        vec![
            // ---- Archetype A: Catalog Acquisition ----
            ArrModuleMeta {
                id: ModuleId::MediaTv,
                archetype: ArrArchetype::CatalogAcquisition,
                upstream_projects: vec!["Sonarr"],
                display_name: "TV & Anime Manager (Sonarr)",
                shared_foundation: "Shared CatalogItem + ExternalIdRef + SearchQuery + Scoring + TransferBinding + Hardlink Import",
                dissimilar_axes: vec![
                    "3-tier Series->Season->Episode tree",
                    "Season pack vs single episode search & coverage",
                    "Anime absolute / XEM numbering & S00 specials",
                    "Air-date release gate",
                ],
                supported_kinds: vec![MediaKind::Tv],
                default_categories: vec![5000, 5030, 5040, 5070],
                ui_surface: UiSurfaceSpec {
                    primary_tab: "library",
                    supports_provenance: true,
                    supports_dry_run: false,
                    safety_badges: vec!["hardlink_nlink", "hnr_lock"],
                },
            },
            ArrModuleMeta {
                id: ModuleId::MediaMovies,
                archetype: ArrArchetype::CatalogAcquisition,
                upstream_projects: vec!["Radarr"],
                display_name: "Movie Manager (Radarr)",
                shared_foundation: "Shared CatalogItem + ExternalIdRef + SearchQuery + Scoring + TransferBinding + Hardlink Import",
                dissimilar_axes: vec![
                    "Minimum availability gate (Announced/InCinemas/Digital/Physical)",
                    "Edition parsing (Director's Cut/IMAX/Extended)",
                    "TMDB collection grouping",
                ],
                supported_kinds: vec![MediaKind::Movie],
                default_categories: vec![2000, 2040, 2045],
                ui_surface: UiSurfaceSpec {
                    primary_tab: "library",
                    supports_provenance: true,
                    supports_dry_run: false,
                    safety_badges: vec!["hardlink_nlink", "hnr_lock"],
                },
            },
            ArrModuleMeta {
                id: ModuleId::MediaMusic,
                archetype: ArrArchetype::CatalogAcquisition,
                upstream_projects: vec!["Lidarr"],
                display_name: "Music Manager (Lidarr)",
                shared_foundation: "Shared CatalogItem + ExternalIdRef + SearchQuery + Scoring + TransferBinding + Hardlink Import",
                dissimilar_axes: vec![
                    "Artist->ReleaseGroup->Release->Track tree",
                    "MusicBrainz ID federation",
                    "Lossless FLAC 24-bit + Log + Cue scoring & folder-atomic import",
                ],
                supported_kinds: vec![MediaKind::Music],
                default_categories: vec![3000, 3010, 3040],
                ui_surface: UiSurfaceSpec {
                    primary_tab: "library",
                    supports_provenance: true,
                    supports_dry_run: false,
                    safety_badges: vec!["hardlink_nlink", "hnr_lock"],
                },
            },
            ArrModuleMeta {
                id: ModuleId::MediaBooks,
                archetype: ArrArchetype::CatalogAcquisition,
                upstream_projects: vec!["Chaptarr", "Readarr (retired)"],
                display_name: "Books & Audiobooks (Chaptarr)",
                shared_foundation: "Shared CatalogItem + ExternalIdRef + SearchQuery + Scoring + TransferBinding + Hardlink Import",
                dissimilar_axes: vec![
                    "Author->Work->Edition dual Ebook (EPUB/AZW3) & Audiobook (M4B) model",
                    "ISBN13/ASIN/Hardcover/Goodreads IDs",
                    "Narrator & chaptered M4B distinction",
                ],
                supported_kinds: vec![MediaKind::Book, MediaKind::Audiobook],
                default_categories: vec![3030, 7000, 7020],
                ui_surface: UiSurfaceSpec {
                    primary_tab: "library",
                    supports_provenance: true,
                    supports_dry_run: false,
                    safety_badges: vec!["hardlink_nlink", "hnr_lock"],
                },
            },
            ArrModuleMeta {
                id: ModuleId::MediaComics,
                archetype: ArrArchetype::CatalogAcquisition,
                upstream_projects: vec!["Kapowarr", "Mylar3"],
                display_name: "Comics Manager (Kapowarr)",
                shared_foundation: "Shared CatalogItem + ExternalIdRef + SearchQuery + Scoring + TransferBinding + Hardlink Import",
                dissimilar_axes: vec![
                    "Volume->Issue & StoryArc hierarchy",
                    "TPB/Omnibus vs single-issue coverage dedup",
                    "CBZ/CBR ComicInfo.xml generation",
                ],
                supported_kinds: vec![MediaKind::Comic],
                default_categories: vec![7030],
                ui_surface: UiSurfaceSpec {
                    primary_tab: "library",
                    supports_provenance: true,
                    supports_dry_run: false,
                    safety_badges: vec!["hardlink_nlink"],
                },
            },
            ArrModuleMeta {
                id: ModuleId::MediaManga,
                archetype: ArrArchetype::CatalogAcquisition,
                upstream_projects: vec!["Kaizoku", "Suwayomi"],
                display_name: "Manga Manager (Kaizoku)",
                shared_foundation: "Shared CatalogItem + ExternalIdRef + SearchQuery + Scoring + TransferBinding + Hardlink Import",
                dissimilar_axes: vec![
                    "Series->Volume/Chapter hierarchy",
                    "Scanlation group vs official digital scoring",
                    "AniList/MAL/MangaDex IDs",
                ],
                supported_kinds: vec![MediaKind::Manga],
                default_categories: vec![7030],
                ui_surface: UiSurfaceSpec {
                    primary_tab: "library",
                    supports_provenance: true,
                    supports_dry_run: false,
                    safety_badges: vec!["hardlink_nlink"],
                },
            },
            ArrModuleMeta {
                id: ModuleId::MediaAdult,
                archetype: ArrArchetype::CatalogAcquisition,
                upstream_projects: vec!["Whisparr"],
                display_name: "Adult Scene Manager (Whisparr)",
                shared_foundation: "Shared CatalogItem + ExternalIdRef + SearchQuery + Scoring + TransferBinding + Hardlink Import",
                dissimilar_axes: vec![
                    "Studio/Performer->Scene indexing",
                    "StashDB/TPDB ID federation",
                    "Strict privacy root & search isolation guard",
                ],
                supported_kinds: vec![MediaKind::Adult],
                default_categories: vec![6000, 6040],
                ui_surface: UiSurfaceSpec {
                    primary_tab: "library",
                    supports_provenance: true,
                    supports_dry_run: false,
                    safety_badges: vec!["privacy_isolated", "hardlink_nlink"],
                },
            },
            ArrModuleMeta {
                id: ModuleId::MediaFeeds,
                archetype: ArrArchetype::CatalogAcquisition,
                upstream_projects: vec!["Pinchflat", "Podgrab"],
                display_name: "Channel & Podcast Feeds (Pinchflat/Podgrab)",
                shared_foundation: "Shared CatalogItem + CatalogNode + Storage Hardlink Import",
                dissimilar_axes: vec![
                    "Non-tracker HTTP/RSS/Atom/yt-dlp ingestion",
                    "Rolling retention window & chapter/SponsorBlock metadata",
                ],
                supported_kinds: vec![MediaKind::ChannelFeed],
                default_categories: vec![],
                ui_surface: UiSurfaceSpec {
                    primary_tab: "library",
                    supports_provenance: true,
                    supports_dry_run: false,
                    safety_badges: vec!["non_tracker"],
                },
            },
            // ---- Archetype B: Discovery & Signal ----
            ArrModuleMeta {
                id: ModuleId::Indexers,
                archetype: ArrArchetype::DiscoveryAndSignal,
                upstream_projects: vec!["Prowlarr"],
                display_name: "Indexer Hub (Prowlarr)",
                shared_foundation: "In-process IndexerClient + TokenBucket + CircuitBreaker + grab_history",
                dissimilar_axes: vec![
                    "Per-tracker hourly quota budgets (e.g. BTN 150/hr)",
                    "Priority lanes (Interactive > Racer > RSS > BacklogHunt)",
                    "Multi-*arr read-only indexer sync & secret redaction",
                ],
                supported_kinds: vec![
                    MediaKind::Tv,
                    MediaKind::Movie,
                    MediaKind::Music,
                    MediaKind::Book,
                    MediaKind::Audiobook,
                    MediaKind::Comic,
                    MediaKind::Adult,
                ],
                default_categories: vec![2000, 3000, 5000, 6000, 7000],
                ui_surface: UiSurfaceSpec {
                    primary_tab: "indexers",
                    supports_provenance: false,
                    supports_dry_run: false,
                    safety_badges: vec!["quota_budget", "circuit_breaker"],
                },
            },
            ArrModuleMeta {
                id: ModuleId::Racer,
                archetype: ArrArchetype::DiscoveryAndSignal,
                upstream_projects: vec!["autobrr"],
                display_name: "IRC & RSS Racer (autobrr)",
                shared_foundation: "Shared EventBus + Scoring + TransferRouter",
                dissimilar_axes: vec![
                    "Sub-second TLS/SASL IRC announce parsing",
                    "Freeleech/size/regex filter engine & grab rate caps",
                ],
                supported_kinds: vec![MediaKind::Tv, MediaKind::Movie, MediaKind::Music],
                default_categories: vec![],
                ui_surface: UiSurfaceSpec {
                    primary_tab: "automation",
                    supports_provenance: false,
                    supports_dry_run: false,
                    safety_badges: vec!["rate_capped"],
                },
            },
            ArrModuleMeta {
                id: ModuleId::Hunter,
                archetype: ArrArchetype::DiscoveryAndSignal,
                upstream_projects: vec!["Huntarr"],
                display_name: "Quota-Safe Backlog Hunter (Huntarr)",
                shared_foundation: "Shared CatalogItem/Node wanted state + IndexerHub BacklogHunt lane",
                dissimilar_axes: vec![
                    "Missing & cutoff-unmet prioritization with per-item cooldown",
                    "Yields automatically when hourly quota <= interactive_reserve",
                ],
                supported_kinds: vec![
                    MediaKind::Tv,
                    MediaKind::Movie,
                    MediaKind::Music,
                    MediaKind::Book,
                    MediaKind::Comic,
                ],
                default_categories: vec![],
                ui_surface: UiSurfaceSpec {
                    primary_tab: "automation",
                    supports_provenance: true,
                    supports_dry_run: true,
                    safety_badges: vec!["interactive_reserve"],
                },
            },
            // ---- Archetype C: Transport & Seed Lifecycle ----
            ArrModuleMeta {
                id: ModuleId::BtNative,
                archetype: ArrArchetype::TransportAndLifecycle,
                upstream_projects: vec!["Native Rust BitTorrent"],
                display_name: "Native BitTorrent Engine",
                shared_foundation: "TransferBackend trait + TransferBinding + POSIX StorageEngine",
                dissimilar_axes: vec![
                    "Pure Rust BEP-3/BEP-27 wire & tracker client",
                    "Strict DHT/PEX/LSD disable on private=1",
                ],
                supported_kinds: vec![],
                default_categories: vec![],
                ui_surface: UiSurfaceSpec {
                    primary_tab: "transfers",
                    supports_provenance: true,
                    supports_dry_run: false,
                    safety_badges: vec!["bep27_private"],
                },
            },
            ArrModuleMeta {
                id: ModuleId::BtExternal,
                archetype: ArrArchetype::TransportAndLifecycle,
                upstream_projects: vec!["qBittorrent", "Transmission", "Cleanuperr", "Decluttarr", "Swaparr"],
                display_name: "External BT Clients & Queue Hygiene",
                shared_foundation: "TransferBackend trait + TransferBinding + grab_history blocklist",
                dissimilar_axes: vec![
                    "Multi-instance qBittorrent/Transmission routing for strict tracker whitelists",
                    "Stalled/malware/unregistered Cleanuperr/Swaparr queue hygiene",
                ],
                supported_kinds: vec![],
                default_categories: vec![],
                ui_surface: UiSurfaceSpec {
                    primary_tab: "transfers",
                    supports_provenance: true,
                    supports_dry_run: true,
                    safety_badges: vec!["read_only_capable", "hnr_lock"],
                },
            },
            ArrModuleMeta {
                id: ModuleId::Usenet,
                archetype: ArrArchetype::TransportAndLifecycle,
                upstream_projects: vec!["SABnzbd", "NZBGet"],
                display_name: "Usenet NNTP / NZB Engine",
                shared_foundation: "TransferBackend trait + TransferBinding",
                dissimilar_axes: vec![
                    "NZB segment parsing & multi-server NNTP priority",
                    "PAR2 verification",
                ],
                supported_kinds: vec![],
                default_categories: vec![],
                ui_surface: UiSurfaceSpec {
                    primary_tab: "transfers",
                    supports_provenance: true,
                    supports_dry_run: false,
                    safety_badges: vec![],
                },
            },
            ArrModuleMeta {
                id: ModuleId::CrossSeed,
                archetype: ArrArchetype::TransportAndLifecycle,
                upstream_projects: vec!["cross-seed"],
                display_name: "In-Process Cross-Seeder",
                shared_foundation: "Inode index + BEP-3 piece SHA-1 verification + TransferRouter",
                dissimilar_axes: vec![
                    "Partial-file matching + exact piece-hash verification",
                    "Hardlink tree synthesis + zero-upload skip-hash-check injection",
                ],
                supported_kinds: vec![],
                default_categories: vec![],
                ui_surface: UiSurfaceSpec {
                    primary_tab: "transfers",
                    supports_provenance: true,
                    supports_dry_run: true,
                    safety_badges: vec!["piece_verified", "hardlink_nlink"],
                },
            },
            ArrModuleMeta {
                id: ModuleId::Guardian,
                archetype: ArrArchetype::TransportAndLifecycle,
                upstream_projects: vec!["qbit_manage"],
                display_name: "HnR & Hardlink Guardian (qbit_manage)",
                shared_foundation: "TransferRouter + inode_index + guardian_audit_log",
                dissimilar_axes: vec![
                    "Per-tracker min seed-hours/ratio/bonus rules",
                    "SafeHardlink nlink>1 protection + unregistered grace reannounce",
                ],
                supported_kinds: vec![],
                default_categories: vec![],
                ui_surface: UiSurfaceSpec {
                    primary_tab: "guardian",
                    supports_provenance: true,
                    supports_dry_run: true,
                    safety_badges: vec!["dry_run_default", "hnr_lock", "hardlink_nlink"],
                },
            },
            ArrModuleMeta {
                id: ModuleId::Unpack,
                archetype: ArrArchetype::TransportAndLifecycle,
                upstream_projects: vec!["Unpackerr"],
                display_name: "Archive Unpacker (Unpackerr)",
                shared_foundation: "StorageEngine + EventBus",
                dissimilar_axes: vec![
                    "Zip-Slip traversal-safe extraction + rar/7z staging",
                    "Never deletes packed seed archive while seeding",
                ],
                supported_kinds: vec![],
                default_categories: vec![],
                ui_surface: UiSurfaceSpec {
                    primary_tab: "transfers",
                    supports_provenance: false,
                    supports_dry_run: false,
                    safety_badges: vec!["zip_slip_safe"],
                },
            },
            ArrModuleMeta {
                id: ModuleId::Maker,
                archetype: ArrArchetype::TransportAndLifecycle,
                upstream_projects: vec!["mkbrr"],
                display_name: "Torrent Maker (mkbrr)",
                shared_foundation: "BEP-3/BEP-27 Metainfo encoder",
                dissimilar_axes: vec![
                    "Adaptive power-of-two piece sizing",
                    "Private=1 + source tag enforcement",
                ],
                supported_kinds: vec![],
                default_categories: vec![],
                ui_surface: UiSurfaceSpec {
                    primary_tab: "transfers",
                    supports_provenance: false,
                    supports_dry_run: false,
                    safety_badges: vec!["bep27_private"],
                },
            },
            // ---- Archetype D: Post-Import Ops ----
            ArrModuleMeta {
                id: ModuleId::MediaSubtitles,
                archetype: ArrArchetype::PostImportOps,
                upstream_projects: vec!["Bazarr"],
                display_name: "Subtitle Manager (Bazarr)",
                shared_foundation: "MediaFile + CatalogItem + postprocess_jobs",
                dissimilar_axes: vec![
                    "Sidecar .srt/.ass/.vtt language & forced/SDH coverage",
                    "Audio-subtitle sync planning",
                ],
                supported_kinds: vec![MediaKind::Tv, MediaKind::Movie],
                default_categories: vec![],
                ui_surface: UiSurfaceSpec {
                    primary_tab: "automation",
                    supports_provenance: true,
                    supports_dry_run: true,
                    safety_badges: vec!["sidecar_only"],
                },
            },
            ArrModuleMeta {
                id: ModuleId::Transcode,
                archetype: ArrArchetype::PostImportOps,
                upstream_projects: vec!["Tdarr", "Unmanic", "FileFlows"],
                display_name: "Inode-Safe Transcoder (Tdarr)",
                shared_foundation: "MediaFile + SafetyVerdict (nlink & HnR lock) + postprocess_jobs",
                dissimilar_axes: vec![
                    "Refuses in-place transcode when nlink > 1 or HnR locked",
                    "Plans copy-on-write to new inode to keep seed intact",
                ],
                supported_kinds: vec![MediaKind::Tv, MediaKind::Movie],
                default_categories: vec![],
                ui_surface: UiSurfaceSpec {
                    primary_tab: "automation",
                    supports_provenance: true,
                    supports_dry_run: true,
                    safety_badges: vec!["hardlink_cow_guard", "hnr_lock"],
                },
            },
            ArrModuleMeta {
                id: ModuleId::Integrity,
                archetype: ArrArchetype::PostImportOps,
                upstream_projects: vec!["Checkrr"],
                display_name: "Integrity Checker (Checkrr)",
                shared_foundation: "MediaFile + postprocess_jobs + re-acquisition trigger",
                dissimilar_axes: vec![
                    "Container magic-header & non-zero size verification",
                    "Flags corrupt files for re-snatch",
                ],
                supported_kinds: vec![
                    MediaKind::Tv,
                    MediaKind::Movie,
                    MediaKind::Music,
                    MediaKind::Book,
                    MediaKind::Comic,
                ],
                default_categories: vec![],
                ui_surface: UiSurfaceSpec {
                    primary_tab: "automation",
                    supports_provenance: true,
                    supports_dry_run: true,
                    safety_badges: vec!["read_only_probe"],
                },
            },
            ArrModuleMeta {
                id: ModuleId::Collections,
                archetype: ArrArchetype::PostImportOps,
                upstream_projects: vec!["Kometa (PMM)"],
                display_name: "Smart Collections & Overlays (Kometa)",
                shared_foundation: "CatalogItem + MediaFile + kv_settings",
                dissimilar_axes: vec![
                    "Declarative smart collection evaluation (year/kind/quality/status)",
                    "Overlay badge rules without mutating media files",
                ],
                supported_kinds: vec![MediaKind::Movie, MediaKind::Tv],
                default_categories: vec![],
                ui_surface: UiSurfaceSpec {
                    primary_tab: "automation",
                    supports_provenance: false,
                    supports_dry_run: true,
                    safety_badges: vec![],
                },
            },
            // ---- Archetype E: Policy & Scoring-as-Code ----
            ArrModuleMeta {
                id: ModuleId::PolicySync,
                archetype: ArrArchetype::PolicyAndScoring,
                upstream_projects: vec!["Recyclarr", "Profilarr", "Configarr"],
                display_name: "Policy & TRaSH Sync (Recyclarr/Profilarr)",
                shared_foundation: "monarr-scoring QualityProfile + policy_bundles + kv_settings",
                dissimilar_axes: vec![
                    "Versioned TRaSH/Dictionarry custom-format bundles",
                    "Dry-run drift diff before activating live scoring profiles",
                ],
                supported_kinds: vec![
                    MediaKind::Tv,
                    MediaKind::Movie,
                    MediaKind::Music,
                    MediaKind::Book,
                    MediaKind::Comic,
                ],
                default_categories: vec![],
                ui_surface: UiSurfaceSpec {
                    primary_tab: "automation",
                    supports_provenance: false,
                    supports_dry_run: true,
                    safety_badges: vec!["dry_run_default"],
                },
            },
            // ---- Archetype F: Requests, Retention & Ops ----
            ArrModuleMeta {
                id: ModuleId::Requests,
                archetype: ArrArchetype::RequestsAndOps,
                upstream_projects: vec!["Seerr", "Overseerr", "Jellyseerr"],
                display_name: "Media Requests Portal (Seerr)",
                shared_foundation: "media_requests + CatalogItem + EventBus (auto-fulfill on FileImported)",
                dissimilar_axes: vec![
                    "Per-user weekly request quotas & approval workflow",
                    "Automatic catalog item creation on approval",
                ],
                supported_kinds: vec![
                    MediaKind::Movie,
                    MediaKind::Tv,
                    MediaKind::Music,
                    MediaKind::Book,
                    MediaKind::Audiobook,
                    MediaKind::Comic,
                ],
                default_categories: vec![],
                ui_surface: UiSurfaceSpec {
                    primary_tab: "ops",
                    supports_provenance: true,
                    supports_dry_run: false,
                    safety_badges: vec!["quota_enforced"],
                },
            },
            ArrModuleMeta {
                id: ModuleId::Retention,
                archetype: ArrArchetype::RequestsAndOps,
                upstream_projects: vec!["Maintainerr", "Janitorr"],
                display_name: "HnR-Safe Retention Janitor (Maintainerr)",
                shared_foundation: "CatalogItem + watch_events + TransferBinding + SafetyVerdict",
                dissimilar_axes: vec![
                    "Unwatched age rule evaluation",
                    "Fail-closed HnR & nlink>1 hardlink lock prevents premature deletion",
                ],
                supported_kinds: vec![MediaKind::Movie, MediaKind::Tv],
                default_categories: vec![],
                ui_surface: UiSurfaceSpec {
                    primary_tab: "ops",
                    supports_provenance: true,
                    supports_dry_run: true,
                    safety_badges: vec!["dry_run_default", "hnr_lock", "hardlink_nlink"],
                },
            },
            ArrModuleMeta {
                id: ModuleId::Telemetry,
                archetype: ArrArchetype::RequestsAndOps,
                upstream_projects: vec!["Tautulli", "Tracearr"],
                display_name: "Watch Telemetry (Tautulli)",
                shared_foundation: "watch_events + media_files + EventBus",
                dissimilar_axes: vec![
                    "Playback session tracking & completion aggregation",
                    "Feeds Maintainerr retention eligibility",
                ],
                supported_kinds: vec![MediaKind::Movie, MediaKind::Tv, MediaKind::Music],
                default_categories: vec![],
                ui_surface: UiSurfaceSpec {
                    primary_tab: "ops",
                    supports_provenance: false,
                    supports_dry_run: false,
                    safety_badges: vec![],
                },
            },
            ArrModuleMeta {
                id: ModuleId::Notifications,
                archetype: ArrArchetype::RequestsAndOps,
                upstream_projects: vec!["Notifiarr"],
                display_name: "Event Notifications (Notifiarr)",
                shared_foundation: "EventBus subscriber + kv_settings",
                dissimilar_axes: vec![
                    "Deduplicated event formatting & channel routing",
                    "Redacted webhook secrets + dry-run preview mode",
                ],
                supported_kinds: vec![],
                default_categories: vec![],
                ui_surface: UiSurfaceSpec {
                    primary_tab: "ops",
                    supports_provenance: false,
                    supports_dry_run: true,
                    safety_badges: vec!["secret_redacted"],
                },
            },
            ArrModuleMeta {
                id: ModuleId::Invites,
                archetype: ArrArchetype::RequestsAndOps,
                upstream_projects: vec!["Wizarr"],
                display_name: "User Onboarding & Invites (Wizarr)",
                shared_foundation: "kv_settings invite ledger",
                dissimilar_axes: vec![
                    "Expiring multi-use invite tokens & redemption accounting",
                ],
                supported_kinds: vec![],
                default_categories: vec![],
                ui_surface: UiSurfaceSpec {
                    primary_tab: "ops",
                    supports_provenance: false,
                    supports_dry_run: false,
                    safety_badges: vec![],
                },
            },
            ArrModuleMeta {
                id: ModuleId::LiveTv,
                archetype: ArrArchetype::RequestsAndOps,
                upstream_projects: vec!["Dispatcharr", "Tunarr"],
                display_name: "Live IPTV & Virtual Channels (Dispatcharr/Tunarr)",
                shared_foundation: "CatalogItem + MediaServer HTTP streaming",
                dissimilar_axes: vec![
                    "M3U8 playlist & XMLTV EPG guide generation",
                    "Virtual linear channel scheduling from library items",
                ],
                supported_kinds: vec![MediaKind::LiveChannel],
                default_categories: vec![],
                ui_surface: UiSurfaceSpec {
                    primary_tab: "ops",
                    supports_provenance: false,
                    supports_dry_run: false,
                    safety_badges: vec![],
                },
            },
            ArrModuleMeta {
                id: ModuleId::MediaServer,
                archetype: ArrArchetype::RequestsAndOps,
                upstream_projects: vec!["Jellyfin", "Plex"],
                display_name: "Built-In Media Server",
                shared_foundation: "media_files + watch_progress + HTTP byte-range streaming",
                dissimilar_axes: vec![
                    "Zero-copy HTTP Range streaming & Jellyfin-compatible JSON endpoints",
                ],
                supported_kinds: vec![
                    MediaKind::Tv,
                    MediaKind::Movie,
                    MediaKind::Music,
                    MediaKind::Book,
                ],
                default_categories: vec![],
                ui_surface: UiSurfaceSpec {
                    primary_tab: "library",
                    supports_provenance: true,
                    supports_dry_run: false,
                    safety_badges: vec![],
                },
            },
            ArrModuleMeta {
                id: ModuleId::Plex,
                archetype: ArrArchetype::RequestsAndOps,
                upstream_projects: vec!["Plex Media Server"],
                display_name: "Plex Integration",
                shared_foundation: "CatalogItem + ExternalIdRef + watch_events + EventBus",
                dissimilar_axes: vec![
                    "Coalesced path-scoped scans, SSE live sessions, 3-way drift audit & signed artwork proxy",
                ],
                supported_kinds: vec![MediaKind::Tv, MediaKind::Movie],
                default_categories: vec![],
                ui_surface: UiSurfaceSpec {
                    primary_tab: "plex",
                    supports_provenance: true,
                    supports_dry_run: true,
                    safety_badges: vec!["stream-gated"],
                },
            },
            ArrModuleMeta {
                id: ModuleId::Web,
                archetype: ArrArchetype::RequestsAndOps,
                upstream_projects: vec!["Homarr", "Monarr UI"],
                display_name: "Embedded Web Dashboard & API",
                shared_foundation: "ControlPlane + EventBus WebSocket + static single-binary HTML",
                dissimilar_axes: vec![
                    "Zero-Node.js single-file UI with progressive disclosure & XSS escaping",
                ],
                supported_kinds: vec![],
                default_categories: vec![],
                ui_surface: UiSurfaceSpec {
                    primary_tab: "modules",
                    supports_provenance: true,
                    supports_dry_run: false,
                    safety_badges: vec!["xss_safe"],
                },
            },
            ArrModuleMeta {
                id: ModuleId::Mcp,
                archetype: ArrArchetype::RequestsAndOps,
                upstream_projects: vec!["Model Context Protocol"],
                display_name: "Native MCP Control Server",
                shared_foundation: "ControlPlane + mcp_audit_log",
                dissimilar_axes: vec![
                    "Two-phase confirm_token on destructive ops + untrusted-data fencing",
                ],
                supported_kinds: vec![],
                default_categories: vec![],
                ui_surface: UiSurfaceSpec {
                    primary_tab: "modules",
                    supports_provenance: true,
                    supports_dry_run: true,
                    safety_badges: vec!["confirm_token", "untrusted_fenced"],
                },
            },
            ArrModuleMeta {
                id: ModuleId::Horizon,
                archetype: ArrArchetype::RequestsAndOps,
                upstream_projects: vec![
                    "PoGDesign",
                    "TVMaze",
                    "DVDsReleaseDates",
                    "Blu-ray.com",
                    "The Numbers",
                ],
                display_name: "Horizon Release Radar & Curator",
                shared_foundation: "SQLite 0004_horizon + Polite HTTP Scrapers + Multi-Source Reconciler + Bounded LLM Curator",
                dissimilar_axes: vec![
                    "Multi-milestone tracking (episode_air, theatrical, digital, streaming, bluray, 4k)",
                    "Monthly Premieres & Returning + Recent Additions discovery",
                    "Deterministic conflict resolution with bounded LLM tie-breaking",
                ],
                supported_kinds: vec![MediaKind::Tv, MediaKind::Movie],
                default_categories: vec![],
                ui_surface: UiSurfaceSpec {
                    primary_tab: "horizon",
                    supports_provenance: true,
                    supports_dry_run: true,
                    safety_badges: vec!["polite_http", "bounded_llm"],
                },
            },
        ]
    }

    pub fn ecosystem_json(live_modules: &[ModuleDescriptor]) -> Value {
        let by_id: BTreeMap<ModuleId, &ModuleDescriptor> =
            live_modules.iter().map(|m| (m.id, m)).collect();
        let all_meta = Self::all_metadata();

        let archetypes: Vec<Value> = ArrArchetype::ALL
            .iter()
            .map(|arch| {
                let mods: Vec<Value> = all_meta
                    .iter()
                    .filter(|m| m.archetype == *arch)
                    .map(|m| {
                        let live = by_id.get(&m.id);
                        json!({
                            "id": m.id.as_str(),
                            "archetype": m.archetype.as_str(),
                            "upstream_projects": m.upstream_projects,
                            "display_name": m.display_name,
                            "shared_foundation": m.shared_foundation,
                            "dissimilar_axes": m.dissimilar_axes,
                            "supported_kinds": m.supported_kinds.iter().map(|k| k.as_str()).collect::<Vec<_>>(),
                            "default_categories": m.default_categories,
                            "ui_surface": m.ui_surface,
                            "compiled": live.map(|l| l.compiled).unwrap_or(false),
                            "enabled": live.map(|l| l.enabled).unwrap_or(false),
                            "state": live.map(|l| l.state).unwrap_or(ModuleState::NotCompiled),
                            "last_error": live.and_then(|l| l.last_error.clone()),
                        })
                    })
                    .collect();
                json!({
                    "archetype": arch.as_str(),
                    "display_name": arch.display_name(),
                    "description": arch.description(),
                    "module_count": mods.len(),
                    "modules": mods,
                })
            })
            .collect();

        json!({
            "total_modules": all_meta.len(),
            "archetypes": archetypes,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn registry_covers_every_module_id_across_all_six_archetypes() {
        let meta = ArrEcosystemRegistry::all_metadata();
        assert_eq!(meta.len(), ModuleId::ALL.len());
        let ids: HashSet<ModuleId> = meta.iter().map(|m| m.id).collect();
        for &id in ModuleId::ALL {
            assert!(ids.contains(&id), "missing metadata for {id}");
        }
        let archetypes: HashSet<ArrArchetype> = meta.iter().map(|m| m.archetype).collect();
        assert_eq!(archetypes.len(), 6);
    }

    #[test]
    fn safety_verdict_enforces_hardlink_and_hnr_invariants() {
        let clean = compute_safety_verdict(1, false);
        assert!(clean.safe_to_delete_file);
        assert!(clean.safe_to_transcode_in_place);

        let hardlinked = compute_safety_verdict(2, false);
        assert!(!hardlinked.safe_to_delete_file);
        assert!(!hardlinked.safe_to_transcode_in_place);
        assert!(!hardlinked.reasons.is_empty());

        let hnr = compute_safety_verdict(1, true);
        assert!(!hnr.safe_to_delete_file);
        assert!(!hnr.safe_to_transcode_in_place);
    }
}
