use super::*;
use crate::journal::Journal;
use monarr_core::EventBus;
use monarr_swarm::{SwarmConfig, SwarmDb, SwarmModule};
use monarr_swarm_crypto::SwarmSigningKey;
use mycelium_api::{Invitation, Product};

mod follows;
#[path = "../../../../../tests/support/reader_catalog.rs"]
mod reader_catalog;

struct Fixture {
    daemon: Arc<Daemon>,
    key: SwarmSigningKey,
    grant: Grant,
    dir: tempfile::TempDir,
}

impl Fixture {
    async fn new(catalog: bool) -> Self {
        Self::paired(catalog, None).await
    }

    async fn paired(catalog: bool, operator: Option<&SwarmSigningKey>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let journal = Journal::open(path).unwrap();
        let db = SwarmDb::open(&path.join("swarm.db")).unwrap();
        let auth = crate::auth::Auth::open(path, &journal.profile(), false, false, false, db)
            .await
            .unwrap();
        let swarm = Arc::new(SwarmModule::new(
            SwarmConfig {
                enabled: true,
                auto_ingest: false,
                listen_addr: "127.0.0.1:0".into(),
                data_dir: path.to_owned(),
                ..Default::default()
            },
            EventBus::new(8),
        ));
        let daemon = Daemon::new(
            swarm,
            journal,
            None,
            None,
            None,
            auth,
            crate::rewards::Rewards::open(path).unwrap(),
        )
        .unwrap()
        .with_readers(true)
        .unwrap()
        .with_follows(operator.is_some())
        .unwrap();
        let key = SwarmSigningKey::generate().unwrap();
        let invite: Invitation = serde_json::from_value(
            daemon
                .invite_reader(
                    key.public_key_b64(),
                    Product::Mycelium,
                    catalog,
                    operator.map(SwarmSigningKey::public_key_b64),
                    None,
                )
                .await
                .unwrap(),
        )
        .unwrap();
        let grant = invite.invitation.body;
        daemon
            .approve_reader(
                invite.challenge,
                key.sign_b64(&grant.acceptance()),
                operator.map(|k| k.sign_b64(&grant.operator_acceptance())),
            )
            .await
            .unwrap();
        Self {
            daemon: Arc::new(daemon),
            key,
            grant,
            dir,
        }
    }

    fn sign<T: Message>(&self, body: T) -> Signed<T> {
        Signed {
            signature: self.key.sign_b64(&body.bytes()),
            body,
        }
    }

    async fn begin(&self, state: &Mutex<Phase>) -> Welcome {
        let hello = self.sign(Hello::new(&self.grant, Scope::Status));
        let reply = Route::Reader
            .dispatch(&self.daemon, state, Request::Hello(hello))
            .await
            .unwrap();
        let Response::Welcome(welcome) = reply else {
            panic!()
        };
        assert!(verifies(
            &self.grant.profile,
            &welcome.body.bytes(),
            &welcome.signature
        ));
        welcome.body
    }

    fn request(&self, welcome: &Welcome, query: Query) -> Request {
        Request::Read(self.sign(Call {
            session: welcome.fingerprint(),
            query,
        }))
    }
}

#[tokio::test]
async fn web_reader_requires_a_subject_and_cannot_authorize_follows() {
    let f = Fixture::new(false).await;
    let client = f.key.public_key_b64();
    let subject = mycelium_api::nonce();
    for (product, actor, operator) in [
        (Product::MonarrWeb, None, None),
        (Product::MonarrWeb, Some("name".to_owned()), None),
        (Product::Monarr, Some(subject.clone()), None),
        (Product::Mycelium, Some(subject.clone()), None),
        (
            Product::MonarrWeb,
            Some(subject.clone()),
            Some(client.clone()),
        ),
    ] {
        assert_eq!(
            f.daemon
                .invite_reader(client.clone(), product, true, operator, actor)
                .await,
            Err("invalid_reader")
        );
    }
    let invite: Invitation = serde_json::from_value(
        f.daemon
            .invite_reader(
                client,
                Product::MonarrWeb,
                false,
                None,
                Some(subject.clone()),
            )
            .await
            .unwrap(),
    )
    .unwrap();
    let grant = invite.invitation.body;
    assert_eq!(grant.actor, subject);
    f.daemon
        .approve_reader(invite.challenge, f.key.sign_b64(&grant.acceptance()), None)
        .await
        .unwrap();
    assert_eq!(
        f.daemon
            .journal()
            .unwrap()
            .db
            .query_row("PRAGMA user_version", [], |r| r.get::<_, u32>(0))
            .unwrap(),
        2
    );
    let mut hello = Hello::new(&grant, Scope::Status);
    hello.actor = f.grant.actor.clone();
    let begin = |h| Request::Hello(f.sign(h));
    assert!(matches!(
        Route::Reader
            .dispatch(&f.daemon, &Mutex::new(Phase::New), begin(hello))
            .await,
        Err(Error::ReaderDenied)
    ));
    let session = Mutex::new(Phase::New);
    let Response::Welcome(welcome) = Route::Reader
        .dispatch(
            &f.daemon,
            &session,
            begin(Hello::new(&grant, Scope::Status)),
        )
        .await
        .unwrap()
    else {
        panic!("expected a signed welcome")
    };
    let read = f.request(&welcome.body, Query::GetReadiness {});
    assert!(matches!(
        Route::Reader.dispatch(&f.daemon, &session, read).await,
        Ok(Response::View(_))
    ));
    f.daemon.revoke_reader(grant.id.clone()).unwrap();
    assert!(matches!(
        Route::Reader
            .dispatch(
                &f.daemon,
                &Mutex::new(Phase::New),
                begin(Hello::new(&grant, Scope::Status))
            )
            .await,
        Err(Error::ReaderDenied)
    ));
}

#[tokio::test]
async fn lost_reply_replay_and_fresh_read_never_open_or_change_the_profile() {
    let f = Fixture::new(false).await;
    let before = f.daemon.journal().unwrap().db.total_changes();
    let connection = Mutex::new(Phase::New);
    let first = f.begin(&connection).await;
    let read = || f.request(&first, Query::GetReadiness {});
    let Response::View(reply) = Route::Reader
        .dispatch(&f.daemon, &connection, read())
        .await
        .unwrap()
    else {
        panic!()
    };
    assert!(matches!(
        reply.body.view,
        View::Readiness(Readiness { catalog: None, .. })
    ));
    drop(reply);
    assert!(matches!(
        Route::Reader.dispatch(&f.daemon, &connection, read()).await,
        Err(Error::StaleSession)
    ));
    let other = Mutex::new(Phase::New);
    let second = f.begin(&other).await;
    assert_ne!(first.nonce, second.nonce);
    assert!(matches!(
        Route::Reader.dispatch(&f.daemon, &other, read()).await,
        Err(Error::StaleSession)
    ));
    let retry = Mutex::new(Phase::New);
    let fresh = f.begin(&retry).await;
    let call = f.request(&fresh, Query::GetReadiness {});
    assert!(matches!(
        Route::Reader.dispatch(&f.daemon, &retry, call).await,
        Ok(Response::View(_))
    ));
    assert_eq!(before, f.daemon.journal().unwrap().db.total_changes());
    assert!(f.daemon.swarm.backend_if_open().await.is_none());
    assert!(!f.dir.path().join("swarm_catalog.db").exists());
}

#[tokio::test]
async fn installation_proof_actor_scope_and_generation_are_independent_checks() {
    let f = Fixture::new(false).await;
    let hello = Hello::new(&f.grant, Scope::Status);
    let wrong = SwarmSigningKey::generate().unwrap();
    let forged = Signed {
        signature: wrong.sign_b64(&hello.bytes()),
        body: hello.clone(),
    };
    assert!(matches!(f.daemon.hello(forged), Err(Error::ReaderDenied)));
    let mut actor = hello.clone();
    actor.actor = nonce();
    assert!(matches!(
        f.daemon.hello(f.sign(actor)),
        Err(Error::ReaderDenied)
    ));
    let (session, _) = f.daemon.hello(f.sign(hello.clone())).unwrap();
    let call = f.sign(Call {
        session: session.welcome.fingerprint(),
        query: Query::ListReleases {
            query: String::new(),
            limit: 1,
            after: None,
        },
    });
    assert!(matches!(
        f.daemon.read_once(session, call).await,
        Err(Error::ScopeRequired)
    ));
    for expired in [true, false] {
        let (mut session, _) = f.daemon.hello(f.sign(hello.clone())).unwrap();
        if expired {
            session.welcome.expires_at = 0;
        } else {
            session.welcome.generation = nonce();
        }
        let call = f.sign(Call {
            session: session.welcome.fingerprint(),
            query: Query::GetReadiness {},
        });
        assert!(matches!(
            f.daemon.read_once(session, call).await,
            Err(Error::StaleSession)
        ));
    }
}

#[tokio::test]
async fn revocation_after_hello_and_replayed_approval_cannot_restore_access() {
    let f = Fixture::new(true).await;
    let state = Mutex::new(Phase::New);
    let welcome = f.begin(&state).await;
    f.daemon.revoke_reader(f.grant.id.clone()).unwrap();
    let request = f.request(&welcome, Query::GetReadiness {});
    assert!(matches!(
        Route::Reader.dispatch(&f.daemon, &state, request).await,
        Err(Error::ReaderDenied)
    ));
    assert!(f
        .daemon
        .approve_reader(
            f.grant.challenge(),
            f.key.sign_b64(&f.grant.acceptance()),
            None
        )
        .await
        .is_err());
    assert!(matches!(
        f.daemon.hello(f.sign(Hello::new(&f.grant, Scope::Status))),
        Err(Error::ReaderDenied)
    ));
}

#[tokio::test]
async fn expiry_cancel_and_tampering_with_the_journal_fail_closed() {
    let f = Fixture::new(false).await;
    for cancelled in [true, false] {
        let invite: Invitation = serde_json::from_value(
            f.daemon
                .invite_reader(f.key.public_key_b64(), Product::Monarr, true, None, None)
                .await
                .unwrap(),
        )
        .unwrap();
        let grant = invite.invitation.body;
        if cancelled {
            f.daemon.revoke_reader(grant.id.clone()).unwrap();
        } else {
            let mut pending = f.daemon.readers.as_ref().unwrap().pending.lock().unwrap();
            pending.get_mut(&invite.challenge).unwrap().0.confirm_by = 0;
        }
        assert!(f
            .daemon
            .approve_reader(invite.challenge, f.key.sign_b64(&grant.acceptance()), None)
            .await
            .is_err());
    }
    let mut forged = f.grant.clone();
    forged.catalog = true;
    f.daemon
        .journal()
        .unwrap()
        .db
        .execute(
            "UPDATE reader_grants SET record=?1 WHERE id=?2",
            rusqlite::params![serde_json::to_string(&forged).unwrap(), forged.id],
        )
        .unwrap();
    assert!(matches!(
        f.daemon.hello(f.sign(Hello::new(&forged, Scope::Catalog))),
        Err(Error::ReaderDenied)
    ));
}
