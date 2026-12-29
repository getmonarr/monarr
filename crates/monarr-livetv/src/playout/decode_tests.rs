use super::*;
use chrono::Utc;
use monarr_core::{CatalogItem, EventBus, LiveTvModuleConfig, MediaKind, SecretVault};
use monarr_db::{Database, MediaFileEntry};
use monarr_kernel::{
    ContainerMemoryBudget, HttpClientPool, MemoryPressureMonitor, SharedAdmissionController, MIB,
};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use tempfile::tempdir;

fn open_decode_test_engine(dir: &Path) -> LiveTvEngine {
    let db = Database::open(&dir.join("monarr.db")).unwrap();
    let vault = SecretVault::from_raw_key([0x42; 32]);
    let http = HttpClientPool::new().unwrap();
    let budget = ContainerMemoryBudget::from_cgroup_limit(Some(256 * MIB));
    let admission = SharedAdmissionController::new(&budget);
    let memory = Arc::new(MemoryPressureMonitor::new(budget));
    let events = EventBus::default();
    let cfg = LiveTvModuleConfig {
        allowed_local_roots: vec![dir.to_path_buf()],
        ..Default::default()
    };
    LiveTvEngine::new(
        cfg,
        dir.to_path_buf(),
        db,
        vault,
        http,
        admission,
        memory,
        events,
    )
}

fn ffmpeg_and_ffprobe_available() -> bool {
    let has_ffmpeg = Command::new("ffmpeg")
        .arg("-version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    let has_ffprobe = Command::new("ffprobe")
        .arg("-version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    has_ffmpeg && has_ffprobe
}

fn generate_deterministic_chirp_mkv(
    path: &Path,
    base_freq_hz: u32,
    sweep_hz: u32,
    duration_secs: u64,
) {
    let expr = format!("sin(2*PI*({base_freq_hz}+{sweep_hz}*t)*t)");
    let output = Command::new("ffmpeg")
        .args([
            "-y",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            &format!("aevalsrc={expr}:s=16000:d={duration_secs}"),
            "-c:a",
            "pcm_s16le",
            "-f",
            "matroska",
        ])
        .arg(path)
        .output()
        .expect("spawn ffmpeg to generate deterministic fixture");
    assert!(
        output.status.success(),
        "ffmpeg fixture generation failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn probe_duration_secs(path: &Path) -> f64 {
    let output = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_entries",
            "format=duration",
            "-of",
            "default=noprint_wrappers=1:nokey=1",
        ])
        .arg(path)
        .output()
        .expect("spawn ffprobe");
    assert!(
        output.status.success(),
        "ffprobe failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse::<f64>()
        .expect("parse ffprobe duration")
}

fn decode_pcm_sha256_from_descriptor(
    fd: File,
    offset_secs: u64,
    duration_secs: u64,
) -> (Vec<u8>, usize) {
    let output = Command::new("ffmpeg")
        .args([
            "-v",
            "error",
            "-i",
            "pipe:0",
            "-ss",
            &offset_secs.to_string(),
            "-t",
            &duration_secs.to_string(),
            "-f",
            "s16le",
            "-acodec",
            "pcm_s16le",
            "pipe:1",
        ])
        .stdin(Stdio::from(fd))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("spawn ffmpeg to decode verified descriptor");
    assert!(
        output.status.success(),
        "ffmpeg descriptor decode failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        !output.stdout.is_empty(),
        "ffmpeg descriptor decode produced 0 PCM bytes"
    );
    (Sha256::digest(&output.stdout).to_vec(), output.stdout.len())
}

fn decode_pcm_sha256_from_path(
    path: &Path,
    offset_secs: u64,
    duration_secs: u64,
) -> (Vec<u8>, usize) {
    let output = Command::new("ffmpeg")
        .args(["-v", "error", "-i"])
        .arg(path)
        .args([
            "-ss",
            &offset_secs.to_string(),
            "-t",
            &duration_secs.to_string(),
            "-f",
            "s16le",
            "-acodec",
            "pcm_s16le",
            "pipe:1",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("spawn ffmpeg to decode expected path");
    assert!(
        output.status.success(),
        "ffmpeg path decode failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        !output.stdout.is_empty(),
        "ffmpeg path decode produced 0 PCM bytes"
    );
    (Sha256::digest(&output.stdout).to_vec(), output.stdout.len())
}

pub(crate) async fn register_fixture(
    db: &Database,
    root: &Path,
    item_id: &str,
    title: &str,
    path: PathBuf,
) -> MediaFileEntry {
    let now = Utc::now();
    let item = CatalogItem {
        id: item_id.to_string(),
        kind: MediaKind::Movie,
        title: title.to_string(),
        year: Some(2026),
        external_id: None,
        monitored: true,
        quality_profile: "default".into(),
        root_path: root.to_path_buf(),
        status: "available".into(),
        metadata_json: serde_json::json!({}),
        created_at: now,
        updated_at: now,
    };
    let file = MediaFileEntry::discovered(item_id, path.clone(), &fs::metadata(&path).unwrap());
    db.register_discovered_media(&[item], vec![file.clone()])
        .await
        .unwrap();
    file
}

#[tokio::test]
async fn playout_handoff_decodes_at_dst_reopen_offset_and_falls_back_to_filler_or_held() {
    if !cfg!(unix) {
        eprintln!(
            "skipping playout decode test: unsupported OS (requires unix fd/inode verification)"
        );
        return;
    }
    if !ffmpeg_and_ffprobe_available() {
        eprintln!("skipping playout decode test: ffmpeg or ffprobe not available in PATH");
        return;
    }

    let dir = tempdir().unwrap();
    let engine = open_decode_test_engine(dir.path());

    let p1_path = dir.path().join("program_one.mkv");
    let p2_path = dir.path().join("program_two.mkv");
    let filler_path = dir.path().join("approved_filler.mkv");
    generate_deterministic_chirp_mkv(&p1_path, 220, 120, 6);
    generate_deterministic_chirp_mkv(&p2_path, 440, 150, 6);
    generate_deterministic_chirp_mkv(&filler_path, 880, 0, 4);

    assert!((probe_duration_secs(&p1_path) - 6.0).abs() < 0.25);
    assert!((probe_duration_secs(&p2_path) - 6.0).abs() < 0.25);
    assert!((probe_duration_secs(&filler_path) - 4.0).abs() < 0.25);

    let f1 = register_fixture(
        engine.db(),
        dir.path(),
        "decode-movie-1",
        "Private Feature One",
        p1_path.clone(),
    )
    .await;
    let f2 = register_fixture(
        engine.db(),
        dir.path(),
        "decode-movie-2",
        "Private Feature Two",
        p2_path.clone(),
    )
    .await;
    let filler = register_fixture(
        engine.db(),
        dir.path(),
        "decode-filler-1",
        "Approved Station Bumper",
        filler_path.clone(),
    )
    .await;

    // Spring-forward DST transition at 2026-03-08T07:00:00Z (-05:00 -> -04:00).
    let dst_at_utc = 1_772_953_200;
    let anchor_utc = dst_at_utc - 2; // 06:59:58Z (-05:00)
    let tz = PlayoutTimezone {
        name: "America/New_York".into(),
        standard_offset_secs: -18_000,
        dst_offset_secs: Some(-14_400),
        transitions: vec![TimezoneTransition {
            at_utc: dst_at_utc,
            offset_secs: -14_400,
        }],
    };

    engine
        .publish_playout_revision(PlayoutPublishRequest {
            channel_id: "ch-decode-dst".into(),
            source_id: "monarr-virtual-decode".into(),
            expected_revision: Some(0),
            anchor_utc,
            published_at_utc: anchor_utc,
            timezone: tz,
            order: PlayoutSlotOrder::Ordered,
            items: vec![
                PlayoutSourceItem {
                    media_file_id: f1.id.clone(),
                    duration_secs: 6, // 06:59:58Z..07:00:04Z across DST
                    is_filler: false,
                },
                PlayoutSourceItem {
                    media_file_id: f2.id.clone(),
                    duration_secs: 6, // 07:00:04Z..07:00:10Z
                    is_filler: false,
                },
            ],
            approved_filler_ids: vec![filler.id.clone()],
            loop_schedule: true,
        })
        .await
        .unwrap();
    drop(engine);

    // Reopen SQLite DB after DST transition (07:00:01Z = +3s into Slot 0).
    let reopened = open_decode_test_engine(dir.path());
    let tune_utc = dst_at_utc + 1;
    let expected_offset_secs = u64::try_from(tune_utc - anchor_utc).unwrap();
    assert_eq!(expected_offset_secs, 3);

    let handoff = handoff_playout_tune(&reopened, "ch-decode-dst", tune_utc)
        .await
        .unwrap();
    assert_eq!(handoff.tune.slot_index, 0);
    assert_eq!(handoff.tune.offset_secs, expected_offset_secs);
    assert_eq!(handoff.tune.remaining_secs, 3);
    assert!(handoff.tune.is_dst);
    assert!(handoff.tune.local_start_rfc3339.ends_with("-05:00"));
    assert!(handoff.tune.local_at_rfc3339.ends_with("-04:00"));
    assert_eq!(handoff.tune.display_title, "Private Feature One");

    let guide = reopened
        .project_playout_guide("ch-decode-dst", anchor_utc, anchor_utc + 12)
        .await
        .unwrap();
    assert_eq!(guide.len(), 2);
    assert_eq!(guide[0].revision, handoff.tune.revision);
    assert_eq!(guide[0].slot_index, handoff.tune.slot_index);
    assert_eq!(guide[0].title, handoff.tune.display_title);
    assert!(!guide[0].is_filler);
    assert!(!guide[0].is_dst_at_start);
    assert!(guide[0].is_dst_at_stop);
    assert_eq!(guide[1].title, "Private Feature Two");
    assert!(!guide[1].is_filler);

    let fd = handoff
        .into_descriptor()
        .expect("expected verified read-only descriptor for primary program");
    let (handoff_hash, handoff_len) =
        decode_pcm_sha256_from_descriptor(fd, expected_offset_secs, 2);
    let (expected_hash, expected_len) =
        decode_pcm_sha256_from_path(&p1_path, expected_offset_secs, 2);
    let (offset0_hash, _) = decode_pcm_sha256_from_path(&p1_path, 0, 2);

    assert_eq!(handoff_len, expected_len);
    assert_eq!(handoff_hash, expected_hash);
    assert_ne!(handoff_hash, offset0_hash);

    // Replace/tamper primary source -> must fall back to approved filler with no private title.
    fs::write(&p1_path, b"substituted-unverified-bytes").unwrap();
    let filler_handoff = handoff_playout_tune(&reopened, "ch-decode-dst", tune_utc)
        .await
        .unwrap();
    assert_eq!(filler_handoff.tune.display_title, FALLBACK_FILLER_TITLE);
    assert!(!filler_handoff.tune.display_title.contains("Private"));
    assert!(matches!(
        filler_handoff.tune.media,
        PlayoutMediaResolution::ApprovedFiller { .. }
    ));
    let filler_guide = reopened
        .project_playout_guide("ch-decode-dst", anchor_utc, anchor_utc + 12)
        .await
        .unwrap();
    assert_eq!(filler_guide.len(), 2);
    assert_eq!(filler_guide[0].title, filler_handoff.tune.display_title);
    assert!(!filler_guide[0].title.contains("Private"));
    assert!(filler_guide[0].is_filler);
    assert_eq!(filler_guide[1].title, "Private Feature Two");
    assert!(!filler_guide[1].is_filler);
    let filler_fd = filler_handoff
        .into_descriptor()
        .expect("expected verified read-only descriptor for approved filler");
    let (filler_hash, filler_len) = decode_pcm_sha256_from_descriptor(filler_fd, 0, 2);
    let (expected_filler_hash, expected_filler_len) =
        decode_pcm_sha256_from_path(&filler_path, 0, 2);
    assert_eq!(filler_len, expected_filler_len);
    assert_eq!(filler_hash, expected_filler_hash);

    // Remove approved filler too -> must fall back to Held with no descriptor and no private title.
    fs::remove_file(&filler_path).unwrap();
    let held_handoff = handoff_playout_tune(&reopened, "ch-decode-dst", tune_utc)
        .await
        .unwrap();
    assert_eq!(held_handoff.tune.display_title, FALLBACK_HELD_TITLE);
    assert!(held_handoff.is_held());
    assert!(held_handoff.descriptor().is_none());

    // Delete second program too -> both tune and guide must resolve Held with no private title.
    fs::remove_file(&p2_path).unwrap();
    let deleted_slot1_handoff = handoff_playout_tune(&reopened, "ch-decode-dst", dst_at_utc + 5)
        .await
        .unwrap();
    assert_eq!(
        deleted_slot1_handoff.tune.display_title,
        FALLBACK_HELD_TITLE
    );
    assert!(deleted_slot1_handoff.is_held());
    assert!(deleted_slot1_handoff.descriptor().is_none());
    let held_guide = reopened
        .project_playout_guide("ch-decode-dst", anchor_utc, anchor_utc + 12)
        .await
        .unwrap();
    assert_eq!(held_guide.len(), 2);
    for entry in &held_guide {
        assert_eq!(entry.title, FALLBACK_HELD_TITLE);
        assert!(!entry.title.contains("Private"));
        assert!(!entry.is_filler);
    }
}
