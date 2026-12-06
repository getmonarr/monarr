pub mod worker;

#[cfg(feature = "subtitles-core")]
pub mod subtitles;

#[cfg(feature = "subtitles")]
pub mod postprocess;

#[cfg(feature = "subtitles")]
pub mod providers;

#[cfg(feature = "subtitles")]
pub mod subtitle_module;

pub use worker::{
    cancel_postprocess_job, claim_next_postprocess_job, complete_postprocess_job,
    enqueue_or_requeue_postprocess_job, get_postprocess_job, list_postprocess_jobs_filtered,
    prune_old_postprocess_jobs, recover_stale_postprocess_leases, renew_postprocess_lease,
    retry_postprocess_job_manual, update_postprocess_progress, EnqueuePostprocessJob, JobContext,
    JobOutcome, PostProcessJobHandler, PostProcessJobRecord, PostProcessJobStatus,
    PostProcessWorker, PostprocessCompletion,
};

#[cfg(feature = "subtitles-core")]
pub use subtitles::{
    canonical_sidecar_filename, clean_ocr_errors, cleanup_sidecars_for_media_file,
    decode_subtitle_bytes_to_utf8, discover_all_sidecars, discover_subtitles, load_subtitle_as_vtt,
    normalize_lang_code, parse_sidecar_filename, probe_container_embedded_subtitles,
    probe_embedded_tracks_cached, rename_sidecars_for_media_file, retime_srt_fps,
    shift_srt_timestamps, strip_sdh_hi_tags, validate_sidecar_target_path,
    validate_subtitle_content, write_sidecar_atomic, DecodedSubtitle, EmbeddedProbeResult,
    ParsedSidecarMetadata, SidecarSubtitleFormat, SubtitleFormat, SubtitleTrack, SubtitleTrackInfo,
};

#[cfg(feature = "subtitles")]
pub use postprocess::{
    align_srt_to_reference, repair_subtitle_text, MediaPostProcessExecutor,
    MediaTaskPostProcessHandler, SubtitlePostProcessHandler, SubtitleRepairOptions,
    SubtitleSyncEngine, SyncMode, SyncOutcome,
};

#[cfg(feature = "subtitles")]
pub use providers::{
    compute_opensubtitles_moviehash, compute_provider_backoff_secs, evaluate_profile_for_file,
    rank_candidates, record_subtitle_provider_failure, record_subtitle_provider_success,
    score_candidate, search_providers_parallel, search_providers_parallel_with_status,
    DownloadedSubtitle, EmbeddedTrackExtractor, GestdownProvider, HearingImpairedPolicy,
    ItemSubtitleProfile, LanguageProfileItem, OpenSubtitlesV1Provider, PodnapisiProvider,
    ProviderError, ProviderHealth, ProviderSearchOutput, ProviderSearchSummary, ScoreBreakdown,
    ScoredSubtitleCandidate, SubdlProvider, SubtitleBlacklistRow, SubtitleCandidate,
    SubtitleHistoryRow, SubtitleLanguageProfile, SubtitleProvider, SubtitleProviderStateRow,
    SubtitleSearchQuery, SubtitleTrackRow, WantedLanguageSlot,
};

#[cfg(feature = "subtitles")]
pub use subtitle_module::{BazarrEngine, SubtitleFileStatus, SubtitleModule, SubtitleScanReport};
