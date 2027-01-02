//! Use the same signed fixture and the same dispatcher as real socket clients.
use super::*;
use mycelium_api::follow::{
    Action, Authorization, Call as FollowCall, Change, Command, Plan, Target, View as FollowView,
    PROOF_SECONDS, REPLAY_WINDOW,
};

impl Fixture {
    async fn follow_hello(&self, state: &Mutex<Phase>) -> Welcome {
        let hello = self.sign(Hello::new(&self.grant, Scope::Follows));
        let Response::Welcome(signed) = Route::Follows
            .dispatch(&self.daemon, state, Request::Hello(hello.clone()))
            .await
            .unwrap()
        else {
            panic!()
        };
        assert!(verifies(
            &self.grant.profile,
            &signed.body.bytes(),
            &signed.signature
        ));
        signed
            .body
            .validate(&hello.body, &self.grant, now().unwrap())
            .unwrap();
        signed.body
    }

    fn proof(&self, command: Command) -> Authorization {
        Authorization {
            grant_digest: self.grant.fingerprint(),
            nonce: nonce(),
            expires_at: now().unwrap() + PROOF_SECONDS,
            command,
        }
    }

    fn follow_call(
        &self,
        welcome: &Welcome,
        operator: &SwarmSigningKey,
        body: Authorization,
    ) -> Signed<FollowCall> {
        self.sign(FollowCall {
            session: welcome.fingerprint(),
            authorization: Signed {
                signature: operator.sign_b64(&body.bytes()),
                body,
            },
        })
    }

    async fn follow(&self, operator: &SwarmSigningKey, command: Command) -> Result<FollowView> {
        let state = Mutex::new(Phase::New);
        let welcome = self.follow_hello(&state).await;
        let call = self.follow_call(&welcome, operator, self.proof(command.clone()));
        let digest = call.body.fingerprint();
        let Response::Follow(reply) = Route::Follows
            .dispatch(&self.daemon, &state, Request::Follow(Box::new(call)))
            .await?
        else {
            panic!()
        };
        assert!(verifies(
            &self.grant.profile,
            &reply.body.bytes(),
            &reply.signature
        ));
        assert_eq!(reply.body.call_digest, digest);
        reply.body.view.validate(&command, &welcome, now()?)?;
        Ok(reply.body.view)
    }

    async fn signed_release(&self) -> Target {
        let backend = self.daemon.swarm.ensure_opened().await.unwrap();
        let first = reader_catalog::manifests().remove(0);
        let input = first
            .payload()
            .to_catalog_release_input(
                String::from_utf8(first.to_bounded_json().unwrap()).unwrap(),
                first.publisher_sig_b64().to_owned(),
            )
            .unwrap();
        backend.catalog_db().upsert_release(input).await.unwrap();
        let page = self
            .daemon
            .releases(&self.grant, "Orbit", 1, None)
            .await
            .unwrap();
        let release = &page.releases[0];
        Target {
            id: release.id.clone(),
            revision: release.revision.clone(),
        }
    }
}

fn preview(target: &Target) -> Command {
    Command::PreviewAction {
        change: Change {
            action: Action::Follow,
            target: target.clone(),
        },
        request_id: nonce(),
    }
}

fn commit(plan: &Plan) -> Command {
    Command::CommitAction {
        request_id: plan.request_id.clone(),
        confirmation: plan.confirmation.clone(),
        digest: plan.fingerprint(),
    }
}

#[tokio::test]
async fn neither_installation_nor_operator_can_substitute_for_the_other() {
    let operator = SwarmSigningKey::generate().unwrap();
    let f = Fixture::paired(true, Some(&operator)).await;
    let snapshot = Command::GetSnapshot {};
    let wrong = SwarmSigningKey::generate().unwrap();
    for key in [&f.key, &wrong] {
        assert_eq!(
            f.follow(key, snapshot.clone()).await,
            Err(Error::OperatorDenied)
        );
    }
    let make_hello = || f.sign(Hello::new(&f.grant, Scope::Follows));
    let wrong_route = Mutex::new(Phase::New);
    assert!(matches!(
        Route::Reader
            .dispatch(&f.daemon, &wrong_route, Request::Hello(make_hello()))
            .await,
        Err(Error::ScopeRequired)
    ));
    for case in 0..5 {
        let (session, _) = f.daemon.hello(make_hello()).unwrap();
        let mut proof = f.proof(snapshot.clone());
        match case {
            0 => proof.expires_at = now().unwrap(),
            1 => proof.expires_at += 60,
            2 => proof.grant_digest = mycelium_api::digest(&[0]),
            _ => (),
        }
        let mut call = f.follow_call(&session.welcome, &operator, proof);
        if case == 3 {
            // Same grant and installation, altered command under an old assertion.
            call.body.authorization.body.command = Command::GetOperation {
                request_id: nonce(),
            };
            call = f.sign(call.body);
        }
        if case == 4 {
            call.signature = operator.sign_b64(&call.body.bytes());
        }
        let error = f.daemon.follow_once(session, call).await.unwrap_err();
        assert_eq!(
            error,
            if case == 4 {
                Error::ReaderDenied
            } else {
                Error::OperatorDenied
            }
        );
    }
    let state = Mutex::new(Phase::New);
    let welcome = f.follow_hello(&state).await;
    let old = || {
        Request::Follow(Box::new(f.follow_call(
            &welcome,
            &operator,
            f.proof(snapshot.clone()),
        )))
    };
    assert!(matches!(
        Route::Follows.dispatch(&f.daemon, &state, old()).await,
        Ok(Response::Follow(_))
    ));
    assert!(matches!(
        Route::Follows.dispatch(&f.daemon, &state, old()).await,
        Err(Error::StaleSession)
    ));
    let fresh = Mutex::new(Phase::New);
    f.follow_hello(&fresh).await;
    assert!(matches!(
        Route::Follows.dispatch(&f.daemon, &fresh, old()).await,
        Err(Error::StaleSession)
    ));
    assert!(f.daemon.swarm.backend_if_open().await.is_none());
}

#[tokio::test]
async fn failed_projection_rolls_back_receipt_confirmation_and_outbox_together() {
    let operator = SwarmSigningKey::generate().unwrap();
    let f = Fixture::paired(true, Some(&operator)).await;
    let target = f.signed_release().await;
    let snapshot = Command::GetSnapshot {};
    let before = f.follow(&operator, snapshot.clone()).await.unwrap();
    let FollowView::Preview { plan, .. } = f.follow(&operator, preview(&target)).await.unwrap()
    else {
        panic!()
    };
    let lookup = Command::GetOperation {
        request_id: plan.request_id.clone(),
    };
    f.daemon
        .journal()
        .unwrap()
        .db
        .execute_batch(
            "CREATE TEMP TRIGGER fail_projection BEFORE INSERT ON follow_heads
         BEGIN SELECT RAISE(ABORT, 'simulate a failed write'); END;",
        )
        .unwrap();
    assert_eq!(
        f.follow(&operator, commit(&plan)).await,
        Err(Error::FollowJournalUnavailable)
    );
    assert_eq!(
        f.follow(&operator, snapshot.clone()).await,
        Ok(before.clone())
    );
    assert_eq!(
        f.follow(&operator, lookup.clone()).await,
        Err(Error::OperationNotFound)
    );
    f.daemon
        .journal()
        .unwrap()
        .db
        .execute_batch("DROP TRIGGER fail_projection")
        .unwrap();
    let reply = f.follow(&operator, commit(&plan)).await.unwrap();
    assert_eq!(f.follow(&operator, lookup.clone()).await, Ok(reply.clone()));
    assert_eq!(f.follow(&operator, commit(&plan)).await, Ok(reply));
    let current = f.follow(&operator, snapshot.clone()).await.unwrap();
    assert!(
        matches!(&current, FollowView::Snapshot { follows, sequence: 1, .. } if follows == std::slice::from_ref(&target))
    );

    // A missing outbox entry requires a snapshot. Only the signed projection
    // can be read, and a subsequent mutation must not reuse the lost sequence.
    f.daemon
        .journal()
        .unwrap()
        .db
        .execute("DELETE FROM follow_operations", [])
        .unwrap();
    let FollowView::Snapshot { cursor, .. } = before else {
        panic!()
    };
    assert_eq!(
        f.follow(
            &operator,
            Command::ListEvents {
                after: cursor,
                limit: 5
            }
        )
        .await,
        Err(Error::SnapshotRequired)
    );
    assert_eq!(f.follow(&operator, snapshot.clone()).await, Ok(current));
    let remove = Command::PreviewAction {
        change: Change {
            action: Action::Unfollow,
            target,
        },
        request_id: nonce(),
    };
    let FollowView::Preview { plan, .. } = f.follow(&operator, remove).await.unwrap() else {
        panic!()
    };
    assert_eq!(
        f.follow(&operator, commit(&plan)).await,
        Err(Error::FollowJournalUnavailable)
    );
    f.daemon
        .journal()
        .unwrap()
        .db
        .execute("UPDATE follow_heads SET record='{}'", [])
        .unwrap();
    assert_eq!(
        f.follow(&operator, snapshot).await,
        Err(Error::FollowJournalUnavailable)
    );
}

#[tokio::test]
async fn racing_previews_and_commits_use_one_slot_and_one_sequence() {
    let operator = SwarmSigningKey::generate().unwrap();
    let f = Fixture::paired(true, Some(&operator)).await;
    let target = f.signed_release().await;
    let request = preview(&target);
    let (first, duplicate) = tokio::join!(
        f.follow(&operator, request.clone()),
        f.follow(&operator, request.clone()),
    );
    assert_eq!(first, duplicate);
    let FollowView::Preview { plan, .. } = first.unwrap() else {
        panic!()
    };
    for _ in 1..follow::MAX_PLANS {
        f.follow(&operator, preview(&target)).await.unwrap();
    }
    assert_eq!(
        f.follow(&operator, preview(&target)).await,
        Err(Error::FollowLimit)
    );
    let (a, b) = tokio::join!(
        f.follow(&operator, commit(&plan)),
        f.follow(&operator, commit(&plan)),
    );
    assert_eq!(a, b);
    let FollowView::Operation(op) = a.unwrap() else {
        panic!()
    };
    assert_eq!(op.event.sequence, 1);
    assert_eq!(
        f.follow(&operator, request).await,
        Err(Error::RequestConflict)
    );
    let remove = || Command::PreviewAction {
        change: Change {
            action: Action::Unfollow,
            target: target.clone(),
        },
        request_id: nonce(),
    };
    let FollowView::Preview { plan: left, .. } = f.follow(&operator, remove()).await.unwrap()
    else {
        panic!()
    };
    let FollowView::Preview { plan: right, .. } = f.follow(&operator, remove()).await.unwrap()
    else {
        panic!()
    };
    let (a, b) = tokio::join!(
        f.follow(&operator, commit(&left)),
        f.follow(&operator, commit(&right)),
    );
    assert!(matches!(
        (a, b),
        (Ok(FollowView::Operation(_)), Err(Error::StalePreview))
            | (Err(Error::StalePreview), Ok(FollowView::Operation(_)))
    ));
    assert!(matches!(
        f.follow(&operator, Command::GetSnapshot {}).await,
        Ok(FollowView::Snapshot { sequence: 2, follows, .. }) if follows.is_empty()
    ));
}

#[tokio::test]
async fn old_cursors_require_a_snapshot_but_old_receipts_are_still_idempotent() {
    let operator = SwarmSigningKey::generate().unwrap();
    let f = Fixture::paired(true, Some(&operator)).await;
    let target = f.signed_release().await;
    let snapshot = Command::GetSnapshot {};
    let FollowView::Snapshot { cursor: start, .. } =
        f.follow(&operator, snapshot.clone()).await.unwrap()
    else {
        panic!()
    };
    let FollowView::Preview { plan, .. } = f.follow(&operator, preview(&target)).await.unwrap()
    else {
        panic!()
    };
    let first = f.follow(&operator, commit(&plan)).await.unwrap();
    let FollowView::Snapshot { cursor: next, .. } =
        f.follow(&operator, snapshot.clone()).await.unwrap()
    else {
        panic!()
    };
    for i in 0..REPLAY_WINDOW {
        let mut command = preview(&target);
        if let Command::PreviewAction { change, .. } = &mut command {
            if i % 2 == 0 {
                change.action = Action::Unfollow;
            }
        }
        let FollowView::Preview { plan, .. } = f.follow(&operator, command).await.unwrap() else {
            panic!()
        };
        assert_eq!(plan.base_sequence, i + 1);
        f.follow(&operator, commit(&plan)).await.unwrap();
    }
    let events = |after| Command::ListEvents { after, limit: 1 };
    assert_eq!(
        f.follow(&operator, events(start)).await,
        Err(Error::SnapshotRequired)
    );
    assert!(matches!(
        f.follow(&operator, events(next.clone())).await,
        Ok(FollowView::Events {
            from: 1,
            through: 2,
            more: true,
            ..
        })
    ));
    let current = f.follow(&operator, snapshot.clone()).await.unwrap();
    assert_eq!(f.follow(&operator, commit(&plan)).await, Ok(first));
    assert_eq!(f.follow(&operator, snapshot).await, Ok(current));
    // A valid signature copied from another sequence cannot repair a gap.
    f.daemon.journal().unwrap().db.execute(
        "UPDATE follow_operations SET record=(SELECT record FROM follow_operations WHERE sequence=3)
         WHERE sequence=2", [],
    ).unwrap();
    assert_eq!(
        f.follow(&operator, events(next)).await,
        Err(Error::SnapshotRequired)
    );
}

#[tokio::test]
async fn changed_revision_and_revocation_block_prepared_actions() {
    let operator = SwarmSigningKey::generate().unwrap();
    let f = Fixture::paired(true, Some(&operator)).await;
    let target = f.signed_release().await;
    let FollowView::Preview { plan, .. } = f.follow(&operator, preview(&target)).await.unwrap()
    else {
        panic!()
    };
    let revised = f.signed_release().await;
    assert_eq!(target.id, revised.id);
    assert_ne!(target.revision, revised.revision);
    assert_eq!(
        f.follow(&operator, commit(&plan)).await,
        Err(Error::StalePreview)
    );
    assert_eq!(
        f.follow(&operator, preview(&target)).await,
        Err(Error::RefreshCatalog)
    );
    let FollowView::Preview { plan, .. } = f.follow(&operator, preview(&revised)).await.unwrap()
    else {
        panic!()
    };
    let state = Mutex::new(Phase::New);
    let welcome = f.follow_hello(&state).await;
    let call = f.follow_call(&welcome, &operator, f.proof(commit(&plan)));
    f.daemon.revoke_reader(f.grant.id.clone()).unwrap();
    assert!(matches!(
        Route::Follows
            .dispatch(&f.daemon, &state, Request::Follow(Box::new(call)))
            .await,
        Err(Error::ReaderDenied)
    ));
    let db = f.daemon.journal().unwrap();
    let rows: u32 = db
        .db
        .query_row("SELECT COUNT(*) FROM follow_operations", [], |r| r.get(0))
        .unwrap();
    assert_eq!(rows, 0);
}
