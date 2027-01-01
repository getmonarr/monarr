use super::*;
use crate::{local, pair};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use tokio::io::duplex;

const FIRST: &str = "11111111111111111111111111111111";
const SECOND: &str = "22222222222222222222222222222222";

fn plan() -> Value {
    json!({"opening":{"id": FIRST,"endpoint":"127.0.0.1:8001"},
        "closing":{"id":SECOND,"endpoint":"[fd00:ab::5]:8002"}})
}

#[test]
fn signed_job_names_never_supply_dial_addresses() {
    let parse = |v| {
        serde_json::from_value::<Plan>(v).is_ok_and(|plan| plan.validate([FIRST, SECOND]).is_ok())
    };
    assert!(parse(plan()));
    for endpoint in [
        "https://example.test/receipt",
        "127.0.0.1:0",
        "0.0.0.0:9000",
        "169.254.169.254:80",
        "192.0.2.1:8080",
        "[::ffff:127.0.0.1]:8080",
        "[fe80::1]:8000",
        "[::]:9000",
        "[ff02::1]:9012",
        "[fd00:ab::5]:8002",
    ] {
        let mut v = plan();
        v["opening"]["endpoint"] = json!(endpoint);
        assert!(!parse(v));
    }
    for key in ["path", "token", "extra"] {
        let mut v = plan();
        v["closing"][key] = json!("unsupported");
        assert!(!parse(v));
    }
    let mut swapped = plan();
    swapped["opening"]["id"] = json!(SECOND);
    swapped["closing"]["id"] = json!(FIRST);
    assert!(!parse(swapped));
    assert!(private("10.2.0.2:4000".parse().unwrap()));
    assert!(private("172.29.2.3:4000".parse().unwrap()));
}

#[tokio::test]
async fn routes_recheck_pins_and_reject_mixed_credentials() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let dir = root.join("routes");
    let inbox = root.join("inbox");
    local::check_dir(&dir, local::uid().unwrap(), true).unwrap();
    for path in [
        dir.join("identity"),
        root.join("server1"),
        root.join("server2"),
    ] {
        pair::initialize_for(&path, true).unwrap();
        assert!(!path.join("exports.pk8").exists());
        assert_eq!(path.join("pair.owner").metadata().unwrap().len(), 32);
    }
    let put =
        |name: &str, bytes: &[u8]| super::super::write_document(&dir, name, bytes, false).unwrap();
    let cert = fs::read(root.join("server1/cert.der")).unwrap();
    let second = fs::read(root.join("server2/cert.der")).unwrap();
    put("opening.der", &cert);
    put("closing.der", &cert);
    put("routes.json", &serde_json::to_vec(&plan()).unwrap());
    let open = || Routes::open(&dir, &inbox, [FIRST, SECOND]);
    assert!(open().is_err());
    fs::write(dir.join("closing.der"), &second).unwrap();
    let routes = open().unwrap();
    assert!(routes.unchanged().is_ok());
    assert!(open().is_err());
    put("authority.pk8", b"unrelated");
    assert!(routes.unchanged().is_err());
    fs::remove_file(dir.join("authority.pk8")).unwrap();
    fs::write(dir.join("closing.der"), &cert).unwrap();
    assert!(routes.unchanged().is_err());
    fs::write(dir.join("closing.der"), &second).unwrap();
    assert!(routes.unchanged().is_ok());
    fs::set_permissions(dir.join("routes.json"), fs::Permissions::from_mode(0o644)).unwrap();
    assert!(routes.unchanged().is_err());
    fs::set_permissions(dir.join("routes.json"), fs::Permissions::from_mode(0o600)).unwrap();
    assert!(routes.unchanged().is_ok());
    let owner = dir.join("identity/pair.owner");
    let binding = fs::read(&owner).unwrap();
    fs::write(&owner, [0; 32]).unwrap();
    assert!(routes.unchanged().is_err());
    fs::write(&owner, &binding).unwrap();
    assert!(routes.unchanged().is_ok());
    fs::rename(&owner, root.join("original-owner")).unwrap();
    super::super::write_document(&dir.join("identity"), "pair.owner", &binding, false).unwrap();
    assert!(routes.unchanged().is_err());
}

#[tokio::test]
async fn no_partial_unbounded_or_empty_reply_is_accepted() {
    for size in [0, 5, 17, u32::MAX] {
        let (mut output, mut input) = duplex(16);
        output.write_u32(size).await.unwrap();
        output.write_all(b"tiny").await.unwrap();
        drop(output);
        assert!(frame(&mut input, 16).await.is_err());
    }
    let (mut output, mut input) = duplex(32);
    assert!(send(&mut output, b"", 4).await.is_err());
    assert!(send(&mut output, b"excess", 4).await.is_err());
    send(&mut output, b"tiny", 4).await.unwrap();
    send(&mut output, b"next", 4).await.unwrap();
    assert_eq!(frame(&mut input, 4).await.unwrap().as_slice(), b"tiny");
    assert_eq!(frame(&mut input, 4).await.unwrap().as_slice(), b"next");
}

#[tokio::test]
async fn partial_or_missing_confirmation_holds_the_delivery() {
    for response in [None, Some(0), Some(ACK)] {
        let (mut witness, stream) = duplex(16);
        let received = Received {
            stream,
            receipt: Bytes::new(vec![]),
            check: Bytes::new(vec![]),
        };
        let reply = async move {
            assert_eq!(witness.read_u8().await.unwrap(), ACK);
            if let Some(byte) = response {
                witness.write_u8(byte).await.unwrap();
            }
        };
        let (result, ()) = tokio::join!(received.confirm(), reply);
        assert_eq!(result.is_ok(), response == Some(ACK));
    }
}
