use super::*;
use mycelium_api::{nonce, Invitation, Service, Welcome};
use std::fs::{self, Permissions};
use std::os::unix::fs::{symlink, PermissionsExt};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixListener;

/// Fixed synthetic transcript signed independently using Node's Ed25519 and
/// compact JSON. A simultaneous encoding change in both Rust peers must fail
/// this test. No private key or live grant is needed to verify it.
#[test]
fn reads_the_original_v1_transcript() {
    let (offer, hello, welcome, call, receipt): (Invitation, Request, Response, Request, Response) =
        serde_json::from_str(include_str!("../tests/fixtures/reader-v1.json")).unwrap();
    let (
        Request::Hello(hello),
        Response::Welcome(welcome),
        Request::Read(call),
        Response::View(receipt),
    ) = (hello, welcome, call, receipt)
    else {
        panic!("unexpected v1 message order");
    };
    let grant = &offer.invitation.body;
    assert!(offer.ok && grant.valid());
    assert_eq!(offer.challenge, grant.challenge());
    assert!(verify(&grant.profile, &offer.invitation));
    assert!(verify(&grant.client, &hello));
    assert!(verify(&grant.profile, &welcome));
    welcome
        .body
        .validate(&hello.body, grant, 1_767_225_650)
        .unwrap();
    assert!(verify(&grant.client, &call));
    assert_eq!(call.body.session, welcome.body.fingerprint());
    call.body.query.validate().unwrap();
    assert_eq!(call.body.query.scope(), hello.body.required);
    assert!(verify(&grant.profile, &receipt));
    assert_eq!(receipt.body.call_digest, call.body.fingerprint());
    receipt
        .body
        .view
        .validate(&call.body.query, &welcome.body)
        .unwrap();
}

fn invitation(client: String) -> Invitation {
    delegation(client, None)
}

fn delegation(client: String, follow_operator: Option<String>) -> Invitation {
    invitation_for(client, follow_operator, Product::Monarr, nonce())
}

fn invitation_for(
    client: String,
    follow_operator: Option<String>,
    product: Product,
    actor: String,
) -> Invitation {
    let doc = Ed25519KeyPair::generate_pkcs8(&ring::rand::SystemRandom::new()).unwrap();
    let key = Ed25519KeyPair::from_pkcs8(doc.as_ref()).unwrap();
    let body = Grant {
        id: nonce(),
        actor,
        client,
        product,
        profile: key_id(&key),
        pool: None,
        catalog: true,
        confirm_by: mycelium_api::now().unwrap() + 60,
        follow_operator,
    };
    Invitation {
        ok: true,
        challenge: body.challenge(),
        invitation: Signed {
            signature: sign(&key, &body.bytes()),
            body,
        },
    }
}

#[test]
fn web_installation_requires_the_specific_authenticated_user() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("web");
    let other = root.path().join("web2");
    let public = init(&dir, Product::MonarrWeb).unwrap();
    init(&other, Product::MonarrWeb).unwrap();
    let admin = "stable-private-user-id";
    let (client, actor) = web_identity(&dir, admin).unwrap();
    assert_eq!(public, client);
    assert!(mycelium_api::is_id(&actor));
    assert_eq!(actor, web_identity(&dir, admin).unwrap().1);
    assert_ne!(actor, web_identity(&dir, "admin-b").unwrap().1);
    assert_ne!(actor, web_identity(&other, admin).unwrap().1);
    assert!(!dir.join("grant.json").exists());
    let wrong = invitation(client.clone());
    assert!(pair(&dir, &wrong, Some(&wrong.challenge)).is_err());
    let offer = invitation_for(client, None, Product::MonarrWeb, actor);
    pair(&dir, &offer, Some(&offer.challenge)).unwrap();
    assert!(!fs::read_to_string(dir.join("grant.json"))
        .unwrap()
        .contains(admin));
    for product in [Product::MonarrWeb, Product::Monarr, Product::Mycelium] {
        assert!(Client::open(&dir, product).is_err());
    }
    for invalid in [
        "",
        " ",
        " stable-private-user-id",
        "admin-b",
        "bad\nid",
        &"x".repeat(257),
    ] {
        assert!(matches!(
            Client::open_web(&dir, invalid),
            Err(Error::ReaderDenied)
        ));
    }
    let approved = Client::open_web(&dir, admin).unwrap();
    assert_eq!(approved.profile(), offer.invitation.body.profile);
}

#[test]
fn explicit_confirmation_pins_one_owner_and_retries_return_the_same_proof() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("install");
    let id = init(&dir, Product::Monarr).unwrap();
    assert!(init(&dir, Product::Monarr).is_err());
    let offer = invitation(id.clone());
    assert!(pair(&dir, &offer, None).unwrap().is_none());
    assert!(!dir.join("grant.json").exists());
    assert!(pair(&dir, &offer, Some("wrong")).is_err());
    let proof = pair(&dir, &offer, Some(&offer.challenge)).unwrap().unwrap();
    assert_eq!(
        pair(&dir, &offer, Some(&offer.challenge)).unwrap(),
        Some(proof.clone())
    );
    let key = mycelium_api::public_key(&id).unwrap();
    UnparsedPublicKey::new(&ED25519, key)
        .verify(
            &offer.invitation.body.acceptance(),
            &URL_SAFE_NO_PAD.decode(proof).unwrap(),
        )
        .unwrap();
    let other = invitation(id);
    assert!(pair(&dir, &other, Some(&other.challenge)).is_err());
    assert!(Client::open(&dir, Product::Mycelium).is_err());
    assert_eq!(
        Client::open(&dir, Product::Monarr).unwrap().profile(),
        offer.invitation.body.profile
    );
}

#[test]
fn state_rejects_unsafe_keys_aliases_and_pool_markers() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("reader");
    let id = init(&dir, Product::Monarr).unwrap();
    let mut offer = invitation(id);
    offer.invitation.body.catalog = false;
    offer.challenge = offer.invitation.body.challenge();
    assert_eq!(pair(&dir, &offer, None), Err(Error::InvalidInvitation));
    let path = dir.join("monarr.pk8");
    fs::set_permissions(&path, Permissions::from_mode(0o644)).unwrap();
    assert_eq!(pair(&dir, &offer, None), Err(Error::UnsafeReaderState));
    fs::set_permissions(&path, Permissions::from_mode(0o600)).unwrap();
    fs::hard_link(&path, tmp.path().join("alias")).unwrap();
    assert_eq!(pair(&dir, &offer, None), Err(Error::UnsafeReaderState));
    let pool = tmp.path().join("pool");
    fs::create_dir_all(pool.join("sub")).unwrap();
    fs::write(pool.join(".monarr-storage-pool"), b"").unwrap();
    symlink(pool.join("sub"), tmp.path().join("redirect")).unwrap();
    for name in [
        "pool/reader",
        "redirect/reader",
        ".monarr-storage-pool",
        "pool/../reader2",
    ] {
        let attempted = tmp.path().join(name);
        assert_eq!(
            init(&attempted, Product::Mycelium),
            Err(Error::UnsafeReaderState)
        );
        assert!(!attempted.exists());
    }
}

#[tokio::test]
async fn operator_pins_bind_product_grant_installation_and_one_exact_command() {
    use mycelium_api::follow::Command;
    let tmp = tempfile::tempdir().unwrap();
    let reader = tmp.path().join("reader");
    let operator = tmp.path().join("operator");
    let other = tmp.path().join("other");
    let key = init_operator(&operator).unwrap();
    init_operator(&other).unwrap();
    let install = init(&reader, Product::Monarr).unwrap();
    let offer = delegation(install.clone(), Some(key.clone()));
    let pin = operator.join(format!("{}.json", offer.invitation.body.id));
    let confirm = Some(offer.challenge.as_str());
    pair(&reader, &offer, confirm).unwrap();
    assert_eq!(
        authorize_operator(&other, &offer, confirm),
        Err(Error::OperatorDenied)
    );
    assert!(authorize_operator(&operator, &offer, None)
        .unwrap()
        .is_none());
    assert!(!pin.exists());
    let proof = authorize_operator(&operator, &offer, confirm)
        .unwrap()
        .unwrap();
    let public = mycelium_api::public_key(&key).unwrap();
    let verification_key = UnparsedPublicKey::new(&ED25519, public);
    let raw = URL_SAFE_NO_PAD.decode(proof).unwrap();
    verification_key
        .verify(&offer.invitation.body.operator_acceptance(), &raw)
        .unwrap();
    assert!(verification_key
        .verify(&offer.invitation.body.acceptance(), &raw)
        .is_err());
    let snapshot = Command::GetSnapshot {};
    let sign = |file: &Path| follow::authorize(file, Product::Monarr, snapshot.clone());
    assert!(follow::authorize(&pin, Product::Mycelium, snapshot.clone()).is_err());
    let client = Client::open(&reader, Product::Monarr).unwrap();
    let mut assertion = sign(&pin).unwrap();
    assert!(verify(&key, &assertion));
    assert_ne!(assertion.body.nonce, sign(&pin).unwrap().body.nonce);
    assertion.body.command = Command::GetOperation {
        request_id: nonce(),
    };
    let absent = tmp.path().join("no-socket");
    assert_eq!(
        client.follow(&absent, assertion).await,
        Err(Error::OperatorDenied)
    );
    let new = delegation(install, Some(key));
    authorize_operator(&operator, &new, Some(&new.challenge)).unwrap();
    let new_pin = operator.join(format!("{}.json", new.invitation.body.id));
    assert_eq!(
        client.follow(&absent, sign(&new_pin).unwrap()).await,
        Err(Error::OperatorDenied)
    );
    let wrong_name = operator.join("alias.json");
    fs::rename(&pin, &wrong_name).unwrap();
    assert!(matches!(sign(&wrong_name), Err(Error::OperatorDenied)));
    symlink(&wrong_name, &pin).unwrap();
    assert!(matches!(sign(&pin), Err(Error::UnsafeReaderState)));
    fs::set_permissions(operator.join("operator.pk8"), Permissions::from_mode(0o640)).unwrap();
    assert!(matches!(sign(&new_pin), Err(Error::UnsafeReaderState)));
}

/// Even a same-UID socket replacement that parses Hello cannot solicit a title.
#[tokio::test]
async fn search_waits_for_the_pinned_owner() {
    let tmp = tempfile::Builder::new().tempdir_in("/tmp").unwrap();
    fs::set_permissions(tmp.path(), Permissions::from_mode(0o700)).unwrap();
    let dir = tmp.path().join("reader");
    let offer = invitation(init(&dir, Product::Monarr).unwrap());
    pair(&dir, &offer, Some(&offer.challenge)).unwrap();
    let client = Client::open(&dir, Product::Monarr).unwrap();
    let socket = tmp.path().join("s");
    let listener = UnixListener::bind(&socket).unwrap();
    fs::set_permissions(&socket, Permissions::from_mode(0o600)).unwrap();
    let server = async {
        let (stream, _) = listener.accept().await.unwrap();
        let mut reader = BufReader::new(stream);
        let mut headers = String::new();
        while !headers.ends_with("\r\n\r\n") {
            assert!(reader.read_line(&mut headers).await.unwrap() > 0);
        }
        let length = headers
            .lines()
            .find_map(|s| s.strip_prefix("content-length: "))
            .unwrap();
        let mut body = vec![0; length.parse().unwrap()];
        reader.read_exact(&mut body).await.unwrap();
        assert!(!String::from_utf8_lossy(&body).contains("sensitive"));
        let Request::Hello(hello) = serde_json::from_slice(&body).unwrap() else {
            panic!()
        };
        let welcome = Welcome {
            service: Service::Myceliumd,
            version: mycelium_api::VERSION,
            reader_policy: mycelium_api::READER_POLICY,
            storage_protocol: None,
            scopes: client.grant.scopes(),
            hello_digest: hello.body.fingerprint(),
            grant_digest: client.grant.fingerprint(),
            generation: nonce(),
            nonce: nonce(),
            expires_at: mycelium_api::now().unwrap() + 5,
        };
        let body = serde_json::to_string(&Response::Welcome(client.signed(welcome))).unwrap();
        reader
            .get_mut()
            .write_all(
                format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len())
                .as_bytes(),
            )
            .await
            .unwrap();
        let mut rest = Vec::new();
        assert_eq!(reader.read_to_end(&mut rest).await.unwrap(), 0);
    };
    let request = client.read(
        &socket,
        Query::ListReleases {
            query: "sensitive".into(),
            limit: 1,
            after: None,
        },
    );
    let (_, result) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(server, request)
    })
    .await
    .unwrap();
    assert_eq!(result, Err(Error::InvalidOwnerReply));
}
