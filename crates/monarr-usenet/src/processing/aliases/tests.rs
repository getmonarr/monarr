use super::super::{stage_inputs, Inputs};
use crate::FileState;
use monarr_core::{config::UsenetConfig, MonarrError, Result};
use sha2::{Digest, Sha256};
use std::fs;
use tempfile::{tempdir, TempDir};
use tokio_util::sync::CancellationToken;

const RAW: &str = "5cf2aba3679eb84cf17a7b271b5fdd98";
const DATA: &[u8] = &[b'Q'; 16_385];

// Independently generated with Python hashlib.md5. Main (4096-byte slices)
// protects a.mkv alone or a.mkv and b.mkv with identical contents. Each
// FileDesc ID hashes MD5(DATA[:16384]) + LE64(size) + unpadded name.
// Only these packets are needed before the separate worker verifies slices.
const ONE: &str = concat!(
    "5041523200504b545c00000000000000f5eb81060913f6f3da510a833e13413a",
    "1851e35c5a80b604d3706ff630936a0750415220322e30004d61696e00000000",
    "00100000000000000100000039b3ff63990ad87c1519df0e788a9a29",
    "5041523200504b5480000000000000005b948b8da3ef763381488bd672e72c44",
    "1851e35c5a80b604d3706ff630936a0750415220322e300046696c6544657363",
    "39b3ff63990ad87c1519df0e788a9a29164b8b6434394e1eb5d90c9d83e6ac08",
    "da499d2b9a0dba2cc294f17ea2f7cc070140000000000000612e6d6b76000000",
);
const TWO: &str = concat!(
    "5041523200504b546c00000000000000b7ac63f3d45ea78c5b5f83122e26b95b",
    "f4bd14bc2b8ad38c1a42ebcc9a8be1b550415220322e30004d61696e00000000",
    "00100000000000000200000039b3ff63990ad87c1519df0e788a9a29980a41c8",
    "7cb95a298f03673da1545d72",
    "5041523200504b5480000000000000006bec29b5140807e39bd2e8fa1fb8fe01",
    "f4bd14bc2b8ad38c1a42ebcc9a8be1b550415220322e300046696c6544657363",
    "39b3ff63990ad87c1519df0e788a9a29164b8b6434394e1eb5d90c9d83e6ac08",
    "da499d2b9a0dba2cc294f17ea2f7cc070140000000000000612e6d6b76000000",
    "5041523200504b548000000000000000f13714bd43f1bcf75d80d05852c82c7b",
    "f4bd14bc2b8ad38c1a42ebcc9a8be1b550415220322e300046696c6544657363",
    "980a41c87cb95a298f03673da1545d72164b8b6434394e1eb5d90c9d83e6ac08",
    "da499d2b9a0dba2cc294f17ea2f7cc070140000000000000622e6d6b76000000",
);

fn fixture(index: &[u8], data: &[u8]) -> (TempDir, Vec<FileState>) {
    let raw = tempdir().unwrap();
    let states = [(RAW, data), ("set.par2", index)]
        .into_iter()
        .map(|(name, bytes)| {
            fs::write(raw.path().join(name), bytes).unwrap();
            FileState {
                sanitized_name: Some(name.into()),
                expected_size: bytes.len() as u64,
                digest: Some(hex::encode(Sha256::digest(bytes))),
                finalized: true,
                ..Default::default()
            }
        })
        .collect();
    (raw, states)
}

async fn stage(raw: &TempDir, states: &[FileState]) -> Result<Inputs> {
    let root = raw.path().canonicalize().unwrap();
    let work = root.join("scratch");
    fs::create_dir(&work).unwrap();
    let mut cfg = UsenetConfig::default();
    cfg.processing.enabled = true;
    cfg.processing.repair = true;
    cfg.processing.par2_bin = "monarr-par2".into();
    stage_inputs(
        &cfg,
        &root,
        &work,
        "alias",
        states,
        &CancellationToken::new(),
    )
    .await
}

#[tokio::test]
async fn native_par2_alias_only_changes_the_staged_inventory() {
    let (raw, states) = fixture(&hex::decode(ONE).unwrap(), DATA);
    let inputs = stage(&raw, &states).await.unwrap();
    assert_eq!(inputs.aliases[RAW], "a.mkv");
    assert_eq!(inputs.names.len(), 1);
    assert!(inputs.names.contains("a.mkv"));
    let work = raw.path().join("scratch");
    assert_eq!(fs::read(work.join("a.mkv")).unwrap(), DATA);
    assert!(!work.join(RAW).exists());
    assert_eq!(fs::read(raw.path().join(RAW)).unwrap(), DATA);
    assert!(!raw.path().join("a.mkv").exists());
}

#[tokio::test]
async fn native_par2_alias_cannot_choose_between_identical_protected_targets() {
    let (raw, mut states) = fixture(&hex::decode(TWO).unwrap(), DATA);
    // A greedy match would leave exactly one descriptor for the missing file.
    states.push(FileState::default());
    assert!(matches!(stage(&raw, &states).await,
        Err(MonarrError::Policy(reason)) if reason.contains("ambiguous PAR2 payload name")));
    for name in ["a.mkv", "b.mkv"] {
        assert!(!raw.path().join("scratch").join(name).exists());
    }
}

#[tokio::test]
async fn native_par2_alias_checks_the_packet_digest_independently_of_raw_sha256() {
    let mut index = hex::decode(ONE).unwrap();
    index[92 + 16] ^= 1; // First checksum byte after the 92-byte Main packet.
    let (raw, states) = fixture(&index, DATA);
    assert!(matches!(stage(&raw, &states).await,
        Err(MonarrError::Policy(reason)) if reason.contains("invalid PAR2 file description")));
}

#[tokio::test]
async fn native_par2_alias_requires_an_intact_source_and_a_matching_tail() {
    let index = hex::decode(ONE).unwrap();
    let mut changed = DATA.to_vec();
    changed[16_384] ^= 1;
    for (bytes, corrupt) in [(changed.as_slice(), false), (DATA, true)] {
        let (raw, mut states) = fixture(&index, bytes);
        states[0].corrupt = corrupt;
        assert!(matches!(stage(&raw, &states).await,
            Err(MonarrError::Policy(reason)) if reason.contains("not uniquely covered by PAR2")));
        assert_eq!(fs::read(raw.path().join(RAW)).unwrap(), bytes);
    }
}

#[tokio::test]
async fn native_par2_alias_counts_repeated_main_once_against_the_shared_limit() {
    use super::super::recovery_sets;

    let raw = tempdir().unwrap();
    let dir = raw.path().canonicalize().unwrap();
    // Repeat the 108-byte Main for a.mkv and b.mkv. A separate set
    // protects c.mkv with the same data. No FileDesc packets are needed
    // to enforce the aggregate limit while reading the Main packets.
    let two = hex::decode(TWO).unwrap();
    fs::write(dir.join("pair.par2"), two[..108].repeat(2)).unwrap();
    let third = hex::decode(concat!(
        "5041523200504b545c00000000000000b9ceb278a9369927db852be271c6d8ce",
        "cd107d01d6b43fe91122217ed7388fe650415220322e30004d61696e00000000",
        "001000000000000001000000cde50f2329da5b57614739ba45ab04d3",
    ))
    .unwrap();
    fs::write(dir.join("third.par2"), third).unwrap();
    let inputs = Inputs {
        parity: vec!["pair.par2".into(), "third.par2".into()],
        ..Default::default()
    };
    let sets = recovery_sets(&dir, &inputs, 3).await.unwrap();
    assert_eq!(sets.len(), 2);
    assert_eq!(sets.values().map(|s| s.protected.len()).sum::<usize>(), 3);
    assert!(matches!(recovery_sets(&dir, &inputs, 2).await,
        Err(MonarrError::Policy(reason)) if reason == "PAR2 recovery size exceeds configured limit"));
}

#[tokio::test]
async fn native_par2_alias_detects_a_hidden_index_and_stages_a_worker_seed() {
    use super::super::{input_hashes, parity, requires_work, unavailable};

    let index = hex::decode(ONE).unwrap();
    let (raw, mut states) = fixture(&index, DATA);
    let hidden = "59db4604db1c3ab43cbf870ef51aa972";
    let path = raw.path().join(hidden);
    fs::rename(raw.path().join("set.par2"), &path).unwrap();
    states[1].sanitized_name = Some(hidden.into());
    let (sha, crc, header) = input_hashes(&path, &CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(states[1].digest.as_ref(), Some(&sha));
    assert_eq!(crc, crc32fast::hash(&index));
    assert!(header);
    states[1].par2_header = header;
    assert!(requires_work(&states, true));
    let mut cfg = UsenetConfig::default();
    cfg.processing.enabled = true;
    cfg.processing.par2_bin = "monarr-par2".into();
    cfg.processing.worker_dir = Some(raw.path().join("missing-worker"));
    assert!(unavailable(&cfg, &states).is_some_and(|s| s.contains("PAR2")));

    let inputs = stage(&raw, &states).await.unwrap();
    assert_eq!(inputs.parity.len(), 1);
    let seed = &inputs.parity[0];
    assert!(parity(seed));
    assert_eq!(
        fs::read(raw.path().join("scratch").join(seed)).unwrap(),
        index
    );
    assert_eq!(inputs.aliases[RAW], "a.mkv");
    assert!(!inputs.names.contains(hidden));
    assert_eq!(fs::read(path).unwrap(), index);
    assert!(!raw.path().join(seed).exists());
}

#[tokio::test]
async fn native_par2_alias_ignores_short_or_shifted_packet_magic() {
    let raw = tempdir().unwrap();
    let path = raw.path().join(RAW);
    let cancel = CancellationToken::new();
    for bytes in [b"ordinary".as_slice(), b"PAR2\0PK", b"xPAR2\0PKT"] {
        fs::write(&path, bytes).unwrap();
        let (sha, crc, header) = super::super::input_hashes(&path, &cancel).await.unwrap();
        assert!(!header);
        assert_eq!(sha, hex::encode(Sha256::digest(bytes)));
        assert_eq!(crc, crc32fast::hash(bytes));
    }
}

#[tokio::test]
async fn unusable_parity_alone_cannot_fall_back_to_unverified_media() {
    let index = hex::decode(ONE).unwrap();
    for seed in ["set.par2", "scrambled"] {
        let (raw, mut states) = fixture(&index, DATA);
        fs::rename(raw.path().join(RAW), raw.path().join("a.mkv")).unwrap();
        states[0].sanitized_name = Some("a.mkv".into());
        if seed != "set.par2" {
            fs::rename(raw.path().join("set.par2"), raw.path().join(seed)).unwrap();
            states[1].sanitized_name = Some(seed.into());
            states[1].par2_header = true;
        }
        states[1].corrupt = true;
        let expected = if seed == "set.par2" {
            "no intact PAR2 volume"
        } else {
            "unverified PAR2 signature"
        };
        assert!(matches!(stage(&raw, &states).await,
            Err(MonarrError::Policy(reason)) if reason.contains(expected)));
        assert_eq!(fs::read(raw.path().join("a.mkv")).unwrap(), DATA);
    }
}

#[tokio::test]
async fn corrupt_signature_cannot_hide_a_payload_beside_a_valid_set() {
    let index = hex::decode(ONE).unwrap();
    let (raw, mut states) = fixture(&index, DATA);
    let extra = b"PAR2\0PKTnot a recovery volume";
    fs::write(raw.path().join("unknown"), extra).unwrap();
    states.push(FileState {
        sanitized_name: Some("unknown".into()),
        expected_size: extra.len() as u64,
        expected_crc: Some(crc32fast::hash(extra) ^ 1),
        finalized: true,
        par2_header: true,
        corrupt: true,
        ..Default::default()
    });
    assert!(matches!(stage(&raw, &states).await,
        Err(MonarrError::Policy(reason)) if reason.contains("unverified PAR2 signature")));
    assert_eq!(fs::read(raw.path().join("unknown")).unwrap(), extra);
}

#[tokio::test]
async fn disabled_parity_does_not_exempt_an_opaque_payload_from_crc() {
    let index = hex::decode(ONE).unwrap();
    let (raw, mut states) = fixture(&index, DATA);
    fs::rename(raw.path().join(RAW), raw.path().join("a.mkv")).unwrap();
    states[0].sanitized_name = Some("a.mkv".into());
    fs::rename(raw.path().join("set.par2"), raw.path().join(RAW)).unwrap();
    states[1].sanitized_name = Some(RAW.into());
    states[1].par2_header = true;
    states[1].expected_crc = Some(crc32fast::hash(&index) ^ 1);
    let mut cfg = UsenetConfig {
        verify_par2: false,
        ..Default::default()
    };
    cfg.processing.enabled = true;
    let root = raw.path().canonicalize().unwrap();
    let result =
        super::super::prepare(&cfg, &root, "alias", &states, &CancellationToken::new()).await;
    assert!(matches!(result, Err(MonarrError::Policy(reason)) if reason.contains("CRC mismatch")));
}

#[tokio::test]
async fn alternate_par2_paths_and_missing_file_descriptors_fail_closed() {
    let one = hex::decode(ONE).unwrap();
    // 1. A PAR2 index containing only the 92-byte Main packet without FileDesc
    //    must fail closed rather than skipping protected member verification.
    let main_only = &one[..92];
    let (raw_missing, states_missing) = fixture(main_only, DATA);
    assert!(matches!(
        stage(&raw_missing, &states_missing).await,
        Err(MonarrError::Policy(reason)) if reason.contains("missing PAR2 file descriptor")
    ));
    assert_eq!(fs::read(raw_missing.path().join(RAW)).unwrap(), DATA);

    // 2. Append a valid-length UniFileN packet sharing ONE's recovery set ID.
    let mut with_unifilen = one.clone();
    let mut pkt = vec![0u8; 64];
    pkt[0..8].copy_from_slice(b"PAR2\0PKT");
    pkt[8..16].copy_from_slice(&64u64.to_le_bytes());
    pkt[32..48].copy_from_slice(&one[32..48]);
    pkt[48..64].copy_from_slice(b"PAR 2.0\0UniFileN");
    with_unifilen.extend_from_slice(&pkt);
    let (raw_alt, states_alt) = fixture(&with_unifilen, DATA);
    assert!(matches!(
        stage(&raw_alt, &states_alt).await,
        Err(MonarrError::Policy(reason)) if reason.contains("alternate PAR2 paths are unsupported")
    ));
    assert_eq!(fs::read(raw_alt.path().join(RAW)).unwrap(), DATA);
}
