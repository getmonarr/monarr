pub mod domains;
pub mod ops;
pub mod policy;
pub mod postops;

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
    let cleaned = name
        .chars()
        .filter(|c| !c.is_control())
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            other => other,
        })
        .collect::<String>()
        .trim()
        .trim_end_matches([' ', '.'])
        .to_string();
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." || cleaned.chars().all(|c| c == '.')
    {
        "_".to_string()
    } else {
        cleaned
    }
}

/// Canonical registry describing all 26 modular `*arr` capabilities across all 6 archetypes,
/// documenting each module's shared foundation and dissimilar engineering axes.
pub struct ArrEcosystemRegistry;

impl ArrEcosystemRegistry {
    pub fn all_metadata() -> Vec<ArrModuleMeta> {
        #[allow(unused_mut)]
        let mut out = vec![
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
            // ---- Archetype C: Transport & Seed Lifecycle ----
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
                archetype: ArrArchetype::DiscoveryAndSignal,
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
            ArrModuleMeta {
                id: ModuleId::MediaMusic,
                archetype: ArrArchetype::CatalogAcquisition,
                upstream_projects: vec!["Lidarr"],
                display_name: "Music & Album Manager (Lidarr)",
                shared_foundation:
                    "Shared CatalogItem + CatalogNode + CatalogOccurrence + ExternalIdRef",
                dissimilar_axes: vec![
                    "Artist -> Album -> Edition -> Medium/Track occurrence mapping",
                    "Shadow coverage scan through existing module lifecycle (no mutations or grabs)",
                ],
                supported_kinds: vec![MediaKind::Music],
                default_categories: vec![3000, 3010, 3020, 3040],
                ui_surface: UiSurfaceSpec {
                    primary_tab: "library",
                    supports_provenance: true,
                    supports_dry_run: true,
                    safety_badges: vec!["shadow_scan", "read_only"],
                },
            },
            ArrModuleMeta {
                id: ModuleId::MediaBooks,
                archetype: ArrArchetype::CatalogAcquisition,
                upstream_projects: vec!["Chaptarr", "Readarr"],
                display_name: "Books & Audiobooks",
                shared_foundation:
                    "Shared CatalogItem + CatalogNode + CatalogOccurrence + ExternalIdRef",
                dissimilar_axes: vec![
                    "Book & Audiobook edition, part, and chapter occurrence mapping",
                    "Native catalog indexing & validation with automatic acquisition disabled",
                ],
                supported_kinds: vec![MediaKind::Book, MediaKind::Audiobook],
                default_categories: vec![],
                ui_surface: UiSurfaceSpec {
                    primary_tab: "library",
                    supports_provenance: true,
                    supports_dry_run: true,
                    safety_badges: vec!["read_only"],
                },
            },
            ArrModuleMeta {
                id: ModuleId::MediaIllustrated,
                archetype: ArrArchetype::CatalogAcquisition,
                upstream_projects: vec!["Kapowarr", "Mylar3", "Suwayomi"],
                display_name: "Comics & Manga",
                shared_foundation:
                    "Shared CatalogItem + CatalogNode + CatalogOccurrence + ExternalIdRef",
                dissimilar_axes: vec![
                    "Comic & Manga series, volume, and chapter/page occurrence mapping",
                    "Native catalog indexing & archive validation with automatic acquisition disabled",
                ],
                supported_kinds: vec![MediaKind::Comic, MediaKind::Manga],
                default_categories: vec![],
                ui_surface: UiSurfaceSpec {
                    primary_tab: "library",
                    supports_provenance: true,
                    supports_dry_run: true,
                    safety_badges: vec!["read_only"],
                },
            },
            ArrModuleMeta {
                id: ModuleId::Swarm,
                archetype: ArrArchetype::TransportAndLifecycle,
                upstream_projects: vec!["monarr-bt", "monarr-capmail"],
                display_name: "MonarrSwarm",
                shared_foundation:
                    "Embedded monarr-bt (BEP-27 strict, public discovery compiled out) + monarr-capmail",
                dissimilar_axes: vec![
                    "Isolated invite-only private swarm behind 4 BTN/PTP isolation walls",
                    "Phase 0 foundation wired and disabled by default; runtime lands in Phases 1–5",
                ],
                supported_kinds: vec![],
                default_categories: vec![],
                ui_surface: UiSurfaceSpec {
                    primary_tab: "pipeline",
                    supports_provenance: true,
                    supports_dry_run: true,
                    safety_badges: vec!["isolated", "disabled_by_default"],
                },
            },
        ];
        out
    }

    /// Canonical aliases accepted by `ModuleId::parse` for search and compatibility round-trips.
    pub fn aliases_for(id: ModuleId) -> &'static [&'static str] {
        match id {
            ModuleId::Indexers => &["indexers", "prowlarr"],
            ModuleId::BtExternal => &[
                "bt-external",
                "bt_external",
                "clients",
                "qbittorrent",
                "qbit",
            ],
            ModuleId::Usenet => &["usenet", "nzb"],
            ModuleId::MediaTv => &["media-tv", "media_tv", "tv", "sonarr"],
            ModuleId::MediaMovies => &["media-movies", "media_movies", "movies", "radarr"],
            ModuleId::MediaSubtitles => {
                &["media-subtitles", "media_subtitles", "subtitles", "bazarr"]
            }
            ModuleId::MediaFeeds => &[
                "media-feeds",
                "media_feeds",
                "feeds",
                "pinchflat",
                "podgrab",
            ],
            ModuleId::MediaMusic => &[
                "media-music",
                "media_music",
                "music_catalog",
                "music-catalog",
                "music",
                "lidarr",
            ],
            ModuleId::MediaBooks => &["media-books", "media_books", "book_catalog", "book-catalog"],
            ModuleId::MediaIllustrated => &[
                "media-illustrated",
                "media_illustrated",
                "illustrated_catalog",
                "illustrated-catalog",
            ],
            ModuleId::CrossSeed => &["cross-seed", "crossseed", "cross_seed"],
            ModuleId::Guardian => &[
                "guardian",
                "hnr",
                "qbit_manage",
                "cleanuperr",
                "decluttarr",
                "swaparr",
            ],
            ModuleId::Racer => &["racer", "autobrr"],
            ModuleId::Transcode => &["transcode", "tdarr", "unmanic", "fileflows"],
            ModuleId::Integrity => &["integrity", "checkrr"],
            ModuleId::Collections => &["collections", "kometa", "pmm"],
            ModuleId::PolicySync => &[
                "policy-sync",
                "policy_sync",
                "recyclarr",
                "profilarr",
                "configarr",
            ],
            ModuleId::Requests => &["requests", "seerr", "overseerr", "jellyseerr"],
            ModuleId::Retention => &["retention", "maintainerr", "janitorr"],
            ModuleId::Notifications => &["notifications", "notifiarr"],
            ModuleId::LiveTv => &["live-tv", "live_tv", "dispatcharr", "tunarr"],
            ModuleId::Horizon => &["horizon"],
            ModuleId::MediaServer => &["media-server", "mediaserver", "media_server", "stream"],
            ModuleId::Plex => &["plex", "pms"],
            ModuleId::Web => &["web", "ui"],
            ModuleId::Mcp => &["mcp"],
            ModuleId::Swarm => &["swarm", "monarr-swarm", "monarr_swarm"],
        }
    }

    /// Required runtime module dependencies whose absence/disablement blocks the module's workflow.
    pub fn dependencies_for(id: ModuleId) -> &'static [ModuleId] {
        match id {
            ModuleId::CrossSeed | ModuleId::Guardian => &[ModuleId::BtExternal],
            _ => &[],
        }
    }

    /// Workflow-scoped cross-module dependencies surfaced in capability responses.
    pub fn workflow_dependencies_for(
        id: ModuleId,
    ) -> &'static [(&'static str, &'static [ModuleId])] {
        match id {
            ModuleId::MediaTv | ModuleId::MediaMovies => &[
                ("release_search", &[ModuleId::Indexers]),
                ("transfer_dispatch", &[ModuleId::BtExternal]),
            ],
            ModuleId::CrossSeed => &[("torrent_client", &[ModuleId::BtExternal])],
            ModuleId::Guardian => &[("torrent_client", &[ModuleId::BtExternal])],
            ModuleId::Racer => &[("transfer_dispatch", &[ModuleId::BtExternal])],
            ModuleId::Horizon => &[("backlog_hunt", &[ModuleId::Indexers])],
            ModuleId::Requests => &[(
                "catalog_provision",
                &[ModuleId::MediaTv, ModuleId::MediaMovies],
            )],
            ModuleId::Collections => &[("plex_sync", &[ModuleId::Plex])],
            _ => &[],
        }
    }

    /// Returns `(qualification_status, operationally_qualified, qualification_note)`.
    pub fn operational_qualification(id: ModuleId) -> (&'static str, bool, &'static str) {
        match id {
            ModuleId::Usenet => (
                "experimental",
                false,
                "Experimental NNTP/yEnc engine (disabled by default; native archive/PAR2 qualification remains partial)",
            ),
            ModuleId::Swarm => (
                "preview_only",
                false,
                "MonarrSwarm foundation wired (disabled by default; runtime subsystems land in Phases 1–5)",
            ),
            ModuleId::MediaMusic => (
                "shadow_preview",
                false,
                "Catalog indexing and read-only shadow coverage only; automated acquisition disabled",
            ),
            ModuleId::MediaBooks => (
                "preview_only",
                false,
                "Native book/audiobook catalog indexing and validation only; automated acquisition disabled",
            ),
            ModuleId::MediaIllustrated => (
                "preview_only",
                false,
                "Native comic/manga catalog indexing and validation only; automated acquisition disabled",
            ),
            ModuleId::Retention => (
                "guarded_preview",
                false,
                "Dry-run and reversible staging only; irreversible permanent purge remains disabled",
            ),
            ModuleId::MediaFeeds => (
                "preview_timers",
                false,
                "Feed import active; scheduled prune timers remain preview-only",
            ),
            _ => (
                "qualified",
                true,
                "Runtime module lifecycle and guarded actions qualified for configured scope",
            ),
        }
    }

    /// Returns `(runtime_toggleable, stop_requires_daemon_shutdown, restart_triggers, lifecycle_note)`.
    pub fn lifecycle_policy(id: ModuleId) -> (bool, bool, &'static [&'static str], &'static str) {
        match id {
            ModuleId::Web => (
                false,
                true,
                &["modules.web", "web.bind", "web.tls", "web.enable_ui"],
                "Core HTTP/UI listener cannot be disabled at runtime; stop the daemon or set [modules] web = false before boot.",
            ),
            ModuleId::Swarm => (
                false,
                true,
                &["modules.swarm"],
                "Restart required. Change swarm under [modules] in monarr.toml, then restart Monarr.",
            ),
            ModuleId::Mcp => (
                true,
                false,
                &[
                    "mcp.http_path",
                    "mcp.auth_token",
                    "mcp.read_only (weakening)",
                    "mcp.require_explicit_confirm_for_destructive (weakening)",
                    "web.assistant_backend",
                ],
                "Runtime enable/disable applies dynamically; changing mcp.http_path, static mcp.auth_token, assistant backend, or weakening MCP security requires daemon restart.",
            ),
            ModuleId::Usenet => (
                true,
                false,
                &["usenet.servers", "usenet.nzbget", "usenet.sabnzbd"],
                "Runtime toggle attaches/detaches the Usenet backend; altering NNTP or legacy client configuration requires editing monarr.toml and restarting.",
            ),
            ModuleId::BtExternal => (
                true,
                false,
                &["clients.qbittorrent", "clients.transmission"],
                "Runtime toggle reconciles external BitTorrent clients and blocks new dispatch while preserving catalog ownership.",
            ),
            _ => (
                true,
                false,
                &["modules.<id> (boot fallback)"],
                "Supports runtime toggle and config patch rollback via ModuleRegistry.",
            ),
        }
    }

    /// Computes uniform lifecycle, dependency, and qualification fields from live descriptors.
    pub fn module_lifecycle_fields(
        id: ModuleId,
        live: Option<&ModuleDescriptor>,
        all_live: &[ModuleDescriptor],
        pending_restart: bool,
    ) -> Value {
        let by_id: BTreeMap<ModuleId, &ModuleDescriptor> =
            all_live.iter().map(|m| (m.id, m)).collect();
        Self::module_lifecycle_fields_with_map(id, live, &by_id, pending_restart)
    }

    fn module_lifecycle_fields_with_map(
        id: ModuleId,
        live: Option<&ModuleDescriptor>,
        by_id: &BTreeMap<ModuleId, &ModuleDescriptor>,
        pending_restart: bool,
    ) -> Value {
        let compiled = live.map(|l| l.compiled).unwrap_or(false);
        let enabled = live.map(|l| l.enabled).unwrap_or(false);
        let state = live.map(|l| l.state).unwrap_or(ModuleState::NotCompiled);
        let healthy = compiled && enabled && state == ModuleState::Running;
        let (qual_status, operationally_qualified, qual_note) = Self::operational_qualification(id);
        let (runtime_toggleable, stop_requires_shutdown, restart_triggers, lifecycle_note) =
            Self::lifecycle_policy(id);
        let deps = Self::dependencies_for(id);
        let blocked_deps: Vec<&'static str> = deps
            .iter()
            .filter(|dep| {
                !by_id.get(dep).is_some_and(|d| {
                    d.compiled
                        && d.enabled
                        && matches!(
                            d.state,
                            ModuleState::Running | ModuleState::Degraded | ModuleState::Starting
                        )
                })
            })
            .map(|dep| dep.as_str())
            .collect();
        let dependency_satisfied = deps.is_empty() || blocked_deps.is_empty();
        let workflow_deps: Vec<Value> = Self::workflow_dependencies_for(id)
            .iter()
            .map(|(workflow, reqs)| {
                let any_ready = reqs.iter().any(|dep| {
                    by_id.get(dep).is_some_and(|d| {
                        d.compiled
                            && d.enabled
                            && matches!(
                                d.state,
                                ModuleState::Running
                                    | ModuleState::Degraded
                                    | ModuleState::Starting
                            )
                    })
                });
                json!({
                    "workflow": workflow,
                    "requires": reqs.iter().map(|d| d.as_str()).collect::<Vec<_>>(),
                    "available": any_ready,
                })
            })
            .collect();
        let available_actions = compiled && enabled && dependency_satisfied;
        let restart_required = pending_restart || (id == ModuleId::Web && compiled && !enabled);

        json!({
            "archetype": id.archetype().as_str(),
            "archetype_display_name": id.archetype().display_name(),
            "aliases": Self::aliases_for(id),
            "dependencies": deps.iter().map(|d| d.as_str()).collect::<Vec<_>>(),
            "blocked_dependencies": blocked_deps,
            "dependency_satisfied": dependency_satisfied,
            "workflow_dependencies": workflow_deps,
            "compiled": compiled,
            "enabled": enabled,
            "healthy": healthy,
            "operationally_qualified": operationally_qualified,
            "qualification_status": qual_status,
            "qualification_note": qual_note,
            "restart_required": restart_required,
            "runtime_toggleable": runtime_toggleable,
            "stop_requires_daemon_shutdown": stop_requires_shutdown,
            "restart_triggers": restart_triggers,
            "lifecycle_note": lifecycle_note,
            "available_actions": available_actions,
            "state": state,
            "last_error": live.and_then(|l| l.last_error.clone()),
        })
    }

    /// Enriches a runtime `ModuleDescriptor` consistently for REST (`/api/v1/modules`) and MCP.
    pub fn describe_module_descriptor(
        desc: &ModuleDescriptor,
        all_live: &[ModuleDescriptor],
        pending_restart: bool,
    ) -> Value {
        let mut obj = json!({
            "id": desc.id,
            "display_name": desc.display_name,
            "description": desc.description,
        });
        let lifecycle =
            Self::module_lifecycle_fields(desc.id, Some(desc), all_live, pending_restart);
        if let (Some(dst), Some(src)) = (obj.as_object_mut(), lifecycle.as_object()) {
            for (k, v) in src {
                dst.insert(k.clone(), v.clone());
            }
        }
        obj
    }

    fn matches_query(meta: &ArrModuleMeta, query: &str) -> bool {
        let q = query.trim().to_ascii_lowercase();
        if q.is_empty() {
            return true;
        }
        let arch_str = meta.archetype.as_str().to_ascii_lowercase();
        let arch_name = meta.archetype.display_name().to_ascii_lowercase();
        meta.id.as_str().to_ascii_lowercase().contains(&q)
            || meta.display_name.to_ascii_lowercase().contains(&q)
            || meta.shared_foundation.to_ascii_lowercase().contains(&q)
            || arch_str.contains(&q)
            || arch_name.contains(&q)
            || Self::aliases_for(meta.id)
                .iter()
                .any(|a| a.to_ascii_lowercase().contains(&q))
            || meta
                .upstream_projects
                .iter()
                .any(|u| u.to_ascii_lowercase().contains(&q))
            || meta
                .supported_kinds
                .iter()
                .any(|k| k.as_str().to_ascii_lowercase().contains(&q))
    }

    pub fn ecosystem_json(live_modules: &[ModuleDescriptor]) -> Value {
        Self::build_ecosystem_json(live_modules, None)
    }

    pub fn search_ecosystem(live_modules: &[ModuleDescriptor], query: &str) -> Value {
        Self::build_ecosystem_json(live_modules, Some(query))
    }

    fn build_ecosystem_json(live_modules: &[ModuleDescriptor], query: Option<&str>) -> Value {
        let by_id: BTreeMap<ModuleId, &ModuleDescriptor> =
            live_modules.iter().map(|m| (m.id, m)).collect();
        let all_meta = Self::all_metadata();
        let q = query.map(str::trim).unwrap_or("");
        let mut matched_total = 0usize;
        let mut compiled_total = 0usize;
        let mut enabled_total = 0usize;
        let mut healthy_total = 0usize;
        let mut qualified_total = 0usize;

        let archetypes: Vec<Value> = ArrArchetype::ALL
            .iter()
            .map(|arch| {
                let mut arch_compiled = 0usize;
                let mut arch_enabled = 0usize;
                let mods: Vec<Value> = all_meta
                    .iter()
                    .filter(|m| m.archetype == *arch && Self::matches_query(m, q))
                    .map(|m| {
                        let live = by_id.get(&m.id).copied();
                        let lc = Self::module_lifecycle_fields_with_map(m.id, live, &by_id, false);
                        if lc["compiled"].as_bool() == Some(true) {
                            arch_compiled += 1;
                            compiled_total += 1;
                        }
                        if lc["enabled"].as_bool() == Some(true) {
                            arch_enabled += 1;
                            enabled_total += 1;
                        }
                        if lc["healthy"].as_bool() == Some(true) {
                            healthy_total += 1;
                        }
                        if lc["operationally_qualified"].as_bool() == Some(true) {
                            qualified_total += 1;
                        }
                        matched_total += 1;
                        let mut entry = json!({
                            "id": m.id.as_str(),
                            "archetype": m.archetype.as_str(),
                            "archetype_display_name": m.archetype.display_name(),
                            "upstream_projects": m.upstream_projects,
                            "display_name": m.display_name,
                            "shared_foundation": m.shared_foundation,
                            "dissimilar_axes": m.dissimilar_axes,
                            "supported_kinds": m.supported_kinds.iter().map(|k| k.as_str()).collect::<Vec<_>>(),
                            "default_categories": m.default_categories,
                            "ui_surface": m.ui_surface,
                        });
                        if let (Some(dst), Some(src)) = (entry.as_object_mut(), lc.as_object()) {
                            for (k, v) in src {
                                dst.insert(k.clone(), v.clone());
                            }
                        }
                        entry
                    })
                    .collect();
                json!({
                    "archetype": arch.as_str(),
                    "display_name": arch.display_name(),
                    "description": arch.description(),
                    "module_count": mods.len(),
                    "compiled_count": arch_compiled,
                    "enabled_count": arch_enabled,
                    "modules": mods,
                })
            })
            .collect();

        json!({
            "total_modules": matched_total,
            "registry_total": all_meta.len(),
            "compiled_modules": compiled_total,
            "enabled_modules": enabled_total,
            "healthy_modules": healthy_total,
            "qualified_modules": qualified_total,
            "query": q,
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
        let ids: HashSet<ModuleId> = meta.iter().map(|m| m.id).collect();
        assert_eq!(ids.len(), meta.len());
        assert_eq!(meta.len(), ModuleId::ALL.len());
        assert_eq!(meta.len(), 27);

        let expected: HashSet<ModuleId> = ModuleId::ALL.iter().copied().collect();
        assert_eq!(
            ids, expected,
            "ArrEcosystemRegistry must exactly equal ModuleId::ALL"
        );

        for m in &meta {
            assert_eq!(
                m.archetype,
                m.id.archetype(),
                "archetype mismatch between ArrEcosystemRegistry and ModuleId::archetype for {}",
                m.id
            );
        }

        let archetypes: HashSet<ArrArchetype> = meta.iter().map(|m| m.archetype).collect();
        assert_eq!(archetypes.len(), 6);
    }

    #[test]
    fn media_music_books_illustrated_descriptors_and_aliases_round_trip() {
        let meta = ArrEcosystemRegistry::all_metadata();
        let music = meta
            .iter()
            .find(|m| m.id == ModuleId::MediaMusic)
            .expect("MediaMusic descriptor expected");
        assert_eq!(music.archetype, ArrArchetype::CatalogAcquisition);
        assert_eq!(music.supported_kinds, vec![MediaKind::Music]);

        let books = meta
            .iter()
            .find(|m| m.id == ModuleId::MediaBooks)
            .expect("MediaBooks descriptor expected");
        assert_eq!(books.archetype, ArrArchetype::CatalogAcquisition);
        assert_eq!(
            books.supported_kinds,
            vec![MediaKind::Book, MediaKind::Audiobook]
        );
        assert_eq!(books.ui_surface.primary_tab, "library");

        let illustrated = meta
            .iter()
            .find(|m| m.id == ModuleId::MediaIllustrated)
            .expect("MediaIllustrated descriptor expected");
        assert_eq!(illustrated.archetype, ArrArchetype::CatalogAcquisition);
        assert_eq!(
            illustrated.supported_kinds,
            vec![MediaKind::Comic, MediaKind::Manga]
        );
        assert_eq!(illustrated.ui_surface.primary_tab, "library");

        for &id in ModuleId::ALL {
            let aliases = ArrEcosystemRegistry::aliases_for(id);
            assert!(!aliases.is_empty(), "aliases missing for {id}");
            assert_eq!(aliases[0], id.as_str());
            for alias in aliases {
                assert_eq!(
                    ModuleId::parse(alias),
                    Some(id),
                    "alias '{alias}' must round-trip to {id}"
                );
            }
        }
        assert_eq!(ModuleId::parse("missing-entry"), None);
    }

    #[test]
    fn ecosystem_json_search_dependencies_and_lifecycle_flags_are_truthful() {
        let live: Vec<ModuleDescriptor> = ModuleId::ALL
            .iter()
            .map(|&id| {
                let compiled = !matches!(id, ModuleId::Usenet);
                let enabled = compiled && !matches!(id, ModuleId::BtExternal);
                let state = if !compiled {
                    ModuleState::NotCompiled
                } else if !enabled {
                    ModuleState::Disabled
                } else {
                    ModuleState::Running
                };
                ModuleDescriptor {
                    id,
                    display_name: id.as_str().to_string(),
                    description: String::new(),
                    compiled,
                    enabled,
                    state,
                    last_error: None,
                }
            })
            .collect();

        let eco = ArrEcosystemRegistry::ecosystem_json(&live);
        assert_eq!(eco["total_modules"], 27);
        assert_eq!(eco["registry_total"], 27);
        assert_eq!(eco["archetypes"].as_array().map(Vec::len), Some(6));
        let group_sum: usize = eco["archetypes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|g| g["module_count"].as_u64().unwrap() as usize)
            .sum();
        assert_eq!(group_sum, 27);

        let all_entries: Vec<&Value> = eco["archetypes"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|g| g["modules"].as_array().unwrap().iter())
            .collect();
        let find_entry = |id: &str| {
            all_entries
                .iter()
                .copied()
                .find(|m| m["id"].as_str() == Some(id))
                .unwrap_or_else(|| panic!("missing module entry {id}"))
        };

        let usenet = find_entry("usenet");
        assert_eq!(usenet["compiled"], false);
        assert_eq!(usenet["healthy"], false);
        assert_eq!(usenet["operationally_qualified"], false);

        let music = find_entry("media-music");
        assert_eq!(music["compiled"], true);
        assert_eq!(music["enabled"], true);
        assert_eq!(music["healthy"], true);
        assert_eq!(music["operationally_qualified"], false);
        assert_eq!(music["qualification_status"], "shadow_preview");
        assert_eq!(music["dependency_satisfied"], true);

        let crossseed = find_entry("cross-seed");
        assert_eq!(crossseed["dependency_satisfied"], false);
        assert_eq!(
            crossseed["blocked_dependencies"],
            serde_json::json!(["bt-external"])
        );
        assert_eq!(crossseed["available_actions"], false);

        let web = find_entry("web");
        assert_eq!(web["runtime_toggleable"], false);
        assert_eq!(web["stop_requires_daemon_shutdown"], true);

        let lidarr_search = ArrEcosystemRegistry::search_ecosystem(&live, "lidarr");
        assert_eq!(lidarr_search["total_modules"], 1);
        let missing_search = ArrEcosystemRegistry::search_ecosystem(&live, "nonexistent-module");
        assert_eq!(missing_search["total_modules"], 0);
        assert_eq!(
            missing_search["archetypes"].as_array().map(Vec::len),
            Some(6)
        );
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

    #[test]
    fn as20_sanitize_path_segment_neutralizes_dots_and_controls() {
        for bad in ["..", ".", "...", "  ..  ", "", "a\0b\nc"] {
            let clean = sanitize_path_segment(bad);
            assert!(!clean.is_empty(), "empty for {bad:?}");
            assert_ne!(clean, ".", "dot for {bad:?}");
            assert_ne!(clean, "..", "dotdot for {bad:?}");
            assert!(!clean.chars().any(char::is_control), "control for {bad:?}");
        }
        assert_eq!(sanitize_path_segment("a\0b\nc"), "abc");
    }
}
