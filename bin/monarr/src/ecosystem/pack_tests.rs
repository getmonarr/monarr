use super::*;

fn fixture() -> (Options, Check, Vec<Value>) {
    let files = vec![format!("{}:{}", "a".repeat(32), "b".repeat(64))];
    let mut row = season_files(&files).unwrap().remove(0);
    row["size"] = json!(17017);
    row["pieces_root"] = json!("c".repeat(64));
    let digest = "e".repeat(64);
    let plan = Options {
        files,
        job: "season".into(),
        metainfo: "/one.torrent".into(),
        max_blocks: None,
        source_proof: None,
        torrent_sha256: Some(digest.clone()),
        execute: true,
    };
    let reply = Check {
        format: "v2".into(),
        files: vec![TorrentFile {
            size: 17017,
            pieces_root: Some("c".repeat(64)),
        }],
        pool_id: "store".into(),
        proof_match: None,
        torrent_sha256: digest,
    };
    (plan, reply, vec![row])
}

#[test]
fn check_requires_original_pins_and_all_roots() {
    let (mut options, mut check, rows) = fixture();
    assert!(check.compare(&options, "other", &rows).is_err());
    let ok = check.compare(&options, "store", &rows).unwrap();
    assert_eq!(ok["compatible"], true);
    assert_eq!(ok["verified"], false);
    options.torrent_sha256 = Some("a".repeat(64));
    assert!(check.compare(&options, "store", &rows).is_err());
    options.torrent_sha256 = None;
    check.files[0].size += 1;
    assert_eq!(
        check.compare(&options, "store", &rows).unwrap()["mismatched_slots"],
        json!([1])
    );
    check.files[0].size -= 1;
    check.files[0].pieces_root = None;
    assert!(check.compare(&options, "store", &rows).is_err());
    check.format = "unknown".into();
    assert!(check.compare(&options, "store", &rows).is_err());
}

#[test]
fn proof_is_required_for_v1_and_never_overrides_a_bad_root() {
    let (mut options, mut check, rows) = fixture();
    check.format = "v1".into();
    check.files[0].pieces_root = None;
    assert_eq!(
        check.compare(&options, "store", &rows).unwrap()["compatible"],
        false
    );
    check.proof_match = Some(true);
    assert!(check.compare(&options, "store", &rows).is_err());
    options.source_proof = Some("d".repeat(64));
    assert_eq!(
        check.compare(&options, "store", &rows).unwrap()["compatible"],
        true
    );
    check.format = "hybrid".into();
    check.files[0].pieces_root = Some("a".repeat(64));
    assert_eq!(
        check.compare(&options, "store", &rows).unwrap()["compatible"],
        false
    );
    check.files[0].pieces_root = Some("c".repeat(64));
    check.proof_match = Some(false);
    assert_eq!(
        check.compare(&options, "store", &rows).unwrap()["compatible"],
        false
    );
}

#[test]
fn ordered_receipts_do_not_trust_binding_names_or_omit_repeated_files() {
    let (plan, _, rows) = fixture();
    let wanted = season_files(&plan.files).unwrap();
    assert_eq!(layout(&wanted, &json!({"files":rows})).unwrap(), rows);
    let mut other = rows[0].clone();
    other["sha256"] = json!("f".repeat(64));
    assert!(layout(&wanted, &json!({"files":[other]})).is_err());
    let mut receipt = rows[0].clone();
    receipt["object_id"] = json!("d".repeat(32));
    receipt["id"] = json!("e".repeat(32));
    let both = vec![rows[0].clone(); 2];
    assert!(object_map(&both, &json!({"bindings":[receipt]})).is_err());
    assert_eq!(
        object_map(&both, &json!({"bindings":[receipt,receipt]})).unwrap(),
        vec!["d".repeat(32); 2]
    );
    for key in ["size", "sha256", "pieces_root"] {
        let mut altered = receipt.clone();
        altered[key] = Value::Null;
        assert!(object_map(&both, &json!({"bindings":[receipt,altered]})).is_err());
    }
}

#[tokio::test]
async fn invalid_execution_is_rejected_before_contacting_peers() {
    let (mut options, _, _) = fixture();
    assert!(options
        .clone()
        .run(true)
        .await
        .unwrap_err()
        .to_string()
        .contains("locked"));
    options.torrent_sha256 = None;
    assert!(options
        .run(false)
        .await
        .unwrap_err()
        .to_string()
        .contains("preview first"));
}
