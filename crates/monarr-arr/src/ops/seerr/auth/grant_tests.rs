use super::grants::{
    InviteGrantSpec, InviteGrantState, InviteGrantTransport, MembershipObservation,
};
use super::*;
use async_trait::async_trait;
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use monarr_core::{MonarrError, Result, SecretVault};
use monarr_db::rusqlite::params;
use monarr_db::Database;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Notify;

#[derive(Debug, Clone, PartialEq, Eq)]
enum RemoteOwner {
    Receipt(String),
    Foreign(String),
}

type ServerSlotKey = (String, String, String);

#[derive(Clone)]
struct EnsurePause {
    entered: Arc<Notify>,
    release: Arc<Notify>,
}

#[derive(Default)]
struct MockTransportState {
    memberships: HashMap<ServerSlotKey, RemoteOwner>,
    ensure_calls: HashMap<String, usize>,
    remove_calls: HashMap<String, usize>,
    apply_then_lose_response_once: HashSet<String>,
    fail_ensure_before_apply_once: HashSet<String>,
    pause_ensure: HashMap<String, EnsurePause>,
    yield_on_observe: HashSet<String>,
    fail_observe: HashSet<String>,
    unknown_observe: HashSet<String>,
    fail_remove: HashSet<String>,
}

#[derive(Clone, Default)]
struct MockGrantTransport {
    state: Arc<Mutex<MockTransportState>>,
}

impl MockGrantTransport {
    fn new() -> Self {
        Self::default()
    }

    fn slot_key(server_id: &str, remote_user_id: &str, library_id: &str) -> ServerSlotKey {
        (
            server_id.to_string(),
            remote_user_id.to_string(),
            library_id.to_string(),
        )
    }

    fn seed_foreign(&self, server_id: &str, remote_user_id: &str, library_id: &str, owner: &str) {
        let mut st = self.state.lock().expect("mock transport lock");
        st.memberships.insert(
            Self::slot_key(server_id, remote_user_id, library_id),
            RemoteOwner::Foreign(owner.to_string()),
        );
    }

    fn set_apply_then_lose_response_once(&self, server_id: &str) {
        let mut st = self.state.lock().expect("mock transport lock");
        st.apply_then_lose_response_once
            .insert(server_id.to_string());
    }

    fn set_fail_ensure_before_apply_once(&self, server_id: &str) {
        let mut st = self.state.lock().expect("mock transport lock");
        st.fail_ensure_before_apply_once
            .insert(server_id.to_string());
    }

    fn set_pause_ensure_once(&self, server_id: &str) -> (Arc<Notify>, Arc<Notify>) {
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let mut st = self.state.lock().expect("mock transport lock");
        st.pause_ensure.insert(
            server_id.to_string(),
            EnsurePause {
                entered: Arc::clone(&entered),
                release: Arc::clone(&release),
            },
        );
        (entered, release)
    }

    fn set_yield_on_observe(&self, server_id: &str, enabled: bool) {
        let mut st = self.state.lock().expect("mock transport lock");
        if enabled {
            st.yield_on_observe.insert(server_id.to_string());
        } else {
            st.yield_on_observe.remove(server_id);
        }
    }

    fn seed_owned_receipt(
        &self,
        server_id: &str,
        remote_user_id: &str,
        library_id: &str,
        receipt: &str,
    ) {
        let mut st = self.state.lock().expect("mock transport lock");
        st.memberships.insert(
            Self::slot_key(server_id, remote_user_id, library_id),
            RemoteOwner::Receipt(receipt.to_string()),
        );
    }

    fn set_fail_observe(&self, server_id: &str, enabled: bool) {
        let mut st = self.state.lock().expect("mock transport lock");
        if enabled {
            st.fail_observe.insert(server_id.to_string());
        } else {
            st.fail_observe.remove(server_id);
        }
    }

    fn set_unknown_observe(&self, server_id: &str, enabled: bool) {
        let mut st = self.state.lock().expect("mock transport lock");
        if enabled {
            st.unknown_observe.insert(server_id.to_string());
        } else {
            st.unknown_observe.remove(server_id);
        }
    }

    fn ensure_count(&self, server_id: &str) -> usize {
        let st = self.state.lock().expect("mock transport lock");
        *st.ensure_calls.get(server_id).unwrap_or(&0)
    }

    fn remove_count(&self, server_id: &str) -> usize {
        let st = self.state.lock().expect("mock transport lock");
        *st.remove_calls.get(server_id).unwrap_or(&0)
    }

    fn owner(
        &self,
        server_id: &str,
        remote_user_id: &str,
        library_id: &str,
    ) -> Option<RemoteOwner> {
        let st = self.state.lock().expect("mock transport lock");
        st.memberships
            .get(&Self::slot_key(server_id, remote_user_id, library_id))
            .cloned()
    }
}

#[async_trait]
impl InviteGrantTransport for MockGrantTransport {
    async fn observe(
        &self,
        spec: &InviteGrantSpec,
        receipt: &str,
    ) -> Result<MembershipObservation> {
        let should_yield = {
            let st = self.state.lock().expect("mock transport lock");
            st.yield_on_observe.contains(&spec.server_id)
        };
        if should_yield {
            tokio::task::yield_now().await;
        }
        let st = self.state.lock().expect("mock transport lock");
        if st.fail_observe.contains(&spec.server_id) {
            return Err(MonarrError::Internal("simulated readback failure".into()));
        }
        if st.unknown_observe.contains(&spec.server_id) {
            return Ok(MembershipObservation::Unknown);
        }
        let key = Self::slot_key(&spec.server_id, &spec.remote_user_id, &spec.library_id);
        match st.memberships.get(&key) {
            None => Ok(MembershipObservation::Absent),
            Some(RemoteOwner::Receipt(r)) if r == receipt => Ok(MembershipObservation::Owned),
            Some(RemoteOwner::Receipt(_)) | Some(RemoteOwner::Foreign(_)) => {
                Ok(MembershipObservation::Other)
            }
        }
    }

    async fn ensure(&self, spec: &InviteGrantSpec, receipt: &str) -> Result<()> {
        let pause = {
            let mut st = self.state.lock().expect("mock transport lock");
            *st.ensure_calls.entry(spec.server_id.clone()).or_insert(0) += 1;
            if st.fail_ensure_before_apply_once.remove(&spec.server_id) {
                return Err(MonarrError::Internal(
                    "simulated transport failure before remote apply".into(),
                ));
            }
            st.pause_ensure.remove(&spec.server_id)
        };
        if let Some(pause) = pause {
            pause.entered.notify_one();
            pause.release.notified().await;
        }

        let mut st = self.state.lock().expect("mock transport lock");
        let key = Self::slot_key(&spec.server_id, &spec.remote_user_id, &spec.library_id);
        match st.memberships.get(&key) {
            None => {
                st.memberships
                    .insert(key, RemoteOwner::Receipt(receipt.to_string()));
            }
            Some(RemoteOwner::Receipt(r)) if r == receipt => {}
            Some(_) => {
                return Err(MonarrError::Policy(
                    "remote membership owned by another principal".into(),
                ));
            }
        }
        if st.apply_then_lose_response_once.remove(&spec.server_id) {
            return Err(MonarrError::Internal(
                "simulated lost response after remote apply".into(),
            ));
        }
        Ok(())
    }

    async fn remove(&self, spec: &InviteGrantSpec, receipt: &str) -> Result<()> {
        let mut st = self.state.lock().expect("mock transport lock");
        *st.remove_calls.entry(spec.server_id.clone()).or_insert(0) += 1;
        if st.fail_remove.contains(&spec.server_id) {
            return Err(MonarrError::Internal("simulated remove failure".into()));
        }
        let key = Self::slot_key(&spec.server_id, &spec.remote_user_id, &spec.library_id);
        match st.memberships.get(&key) {
            None => Ok(()),
            Some(RemoteOwner::Receipt(r)) if r == receipt => {
                st.memberships.remove(&key);
                Ok(())
            }
            Some(_) => Err(MonarrError::Policy(
                "cannot remove membership owned by another principal".into(),
            )),
        }
    }
}

fn open_test_auth(db_path: &Path, vault: SecretVault) -> (Database, AuthService) {
    let db = Database::open(db_path).unwrap();
    let auth = AuthService::new(db.clone(), vault)
        .with_password_hasher(Arc::new(Pbkdf2PasswordHasher::for_tests()));
    (db, auth)
}

async fn redeem_test_invite(
    auth: &AuthService,
    username: &str,
    expiry_hours: Option<u64>,
) -> (
    SeerrUserRecord,
    UserInviteRecord,
    UserInviteRedemptionRecord,
) {
    let inv = auth
        .create_invite(CreateInviteInput {
            created_by_user_id: None,
            created_by_label: "admin".into(),
            assigned_role: UserRole::Requester,
            movie_quota_limit: None,
            tv_quota_limit: None,
            allow_4k_requests: false,
            max_uses: Some(1),
            expiry_hours,
            note: None,
        })
        .await
        .unwrap();

    let (user, updated_inv, _session) = auth
        .redeem_invite(RedeemInviteInput {
            code: inv.code,
            username: username.to_string(),
            email: None,
            display_name: None,
            password: None,
            plex: Some(PlexUserLinkInput {
                plex_user_id: format!("plex-{username}"),
                plex_username: username.to_string(),
                email: None,
                thumb_url: None,
                plex_token: None,
            }),
            user_agent: None,
            ip_hint: None,
        })
        .await
        .unwrap();

    let redemptions = auth
        .list_invite_redemptions(Some(&updated_inv.id))
        .await
        .unwrap();
    let redemption = redemptions
        .into_iter()
        .find(|r| r.user_id == user.id)
        .expect("redemption record created");

    (user, updated_inv, redemption)
}

fn make_spec(
    redemption: &UserInviteRedemptionRecord,
    server_id: &str,
    remote_user_id: &str,
    library_id: &str,
    expires_at: DateTime<Utc>,
) -> InviteGrantSpec {
    InviteGrantSpec {
        redemption_id: redemption.id.clone(),
        invite_id: redemption.invite_id.clone(),
        user_id: redemption.user_id.clone(),
        server_id: server_id.to_string(),
        remote_user_id: remote_user_id.to_string(),
        library_id: library_id.to_string(),
        expires_at,
    }
}

#[tokio::test]
async fn three_server_lost_response_reconciles_via_readback_across_two_reopens() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("grants_three_servers.db");
    let vault = SecretVault::ephemeral();
    let (db, auth) = open_test_auth(&db_path, vault.clone());

    let (_user, invite, redemption) = redeem_test_invite(&auth, "grant_three_srv", Some(24)).await;
    let expires_at = invite
        .expires_at
        .unwrap_or_else(|| Utc::now() + ChronoDuration::hours(24));

    let transport = MockGrantTransport::new();
    transport.set_apply_then_lose_response_once("srv-1");
    transport.seed_foreign("srv-3", "remote-u1", "lib-movies", "foreign-owner-1");

    let spec_1 = make_spec(&redemption, "srv-1", "remote-u1", "lib-movies", expires_at);
    let spec_2 = make_spec(&redemption, "srv-2", "remote-u1", "lib-movies", expires_at);
    let spec_3 = make_spec(&redemption, "srv-3", "remote-u1", "lib-movies", expires_at);

    // Server 1 applies remotely then loses response.
    let err_1 = auth
        .reconcile_invite_grant(&spec_1, false, &transport)
        .await
        .unwrap_err();
    assert!(matches!(err_1, MonarrError::Internal(_)));
    assert_eq!(transport.ensure_count("srv-1"), 1);
    assert!(matches!(
        transport.owner("srv-1", "remote-u1", "lib-movies"),
        Some(RemoteOwner::Receipt(_))
    ));

    // Server 3 already has a foreign owner and must stay preexisting without ensure.
    let state_3 = auth
        .reconcile_invite_grant(&spec_3, false, &transport)
        .await
        .unwrap();
    assert_eq!(state_3, InviteGrantState::Preexisting);
    assert_eq!(transport.ensure_count("srv-3"), 0);
    assert_eq!(
        transport.owner("srv-3", "remote-u1", "lib-movies"),
        Some(RemoteOwner::Foreign("foreign-owner-1".into()))
    );

    drop(auth);
    drop(db);

    // First reopen: server 1 reconciles via readback (no second ensure); server 2 is missing and applied.
    let (db2, auth2) = open_test_auth(&db_path, vault.clone());

    let state_1_reopen1 = auth2
        .reconcile_invite_grant(&spec_1, false, &transport)
        .await
        .unwrap();
    assert_eq!(state_1_reopen1, InviteGrantState::Owned);
    assert_eq!(transport.ensure_count("srv-1"), 1);

    let state_2_reopen1 = auth2
        .reconcile_invite_grant(&spec_2, false, &transport)
        .await
        .unwrap();
    assert_eq!(state_2_reopen1, InviteGrantState::Owned);
    assert_eq!(transport.ensure_count("srv-2"), 1);

    drop(auth2);
    drop(db2);

    // Second reopen: all three servers remain idempotent with same IDs across distinct servers.
    let (_db3, auth3) = open_test_auth(&db_path, vault);

    assert_eq!(
        auth3
            .reconcile_invite_grant(&spec_1, false, &transport)
            .await
            .unwrap(),
        InviteGrantState::Owned
    );
    assert_eq!(
        auth3
            .reconcile_invite_grant(&spec_2, false, &transport)
            .await
            .unwrap(),
        InviteGrantState::Owned
    );
    assert_eq!(
        auth3
            .reconcile_invite_grant(&spec_3, false, &transport)
            .await
            .unwrap(),
        InviteGrantState::Preexisting
    );

    assert_eq!(transport.ensure_count("srv-1"), 1);
    assert_eq!(transport.ensure_count("srv-2"), 1);
    assert_eq!(transport.ensure_count("srv-3"), 0);
    assert_eq!(
        transport.owner("srv-3", "remote-u1", "lib-movies"),
        Some(RemoteOwner::Foreign("foreign-owner-1".into()))
    );
}

#[tokio::test]
async fn concurrent_claim_sends_once() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("grants_concurrent.db");
    let vault = SecretVault::ephemeral();
    let (db, auth) = open_test_auth(&db_path, vault);

    let (_user, invite, redemption) = redeem_test_invite(&auth, "grant_concurrent", Some(24)).await;
    let expires_at = invite
        .expires_at
        .unwrap_or_else(|| Utc::now() + ChronoDuration::hours(24));
    let spec = make_spec(
        &redemption,
        "srv-concurrent",
        "remote-conc",
        "lib-tv",
        expires_at,
    );
    let transport = Arc::new(MockGrantTransport::new());
    transport.set_yield_on_observe("srv-concurrent", true);

    let mut handles = Vec::new();
    for _ in 0..6 {
        let auth_c = auth.clone();
        let spec_c = spec.clone();
        let transport_c = Arc::clone(&transport);
        handles.push(tokio::spawn(async move {
            auth_c
                .reconcile_invite_grant(&spec_c, false, transport_c.as_ref())
                .await
        }));
    }

    for h in handles {
        let state = h.await.unwrap().unwrap();
        assert_eq!(state, InviteGrantState::Owned);
    }

    assert_eq!(transport.ensure_count("srv-concurrent"), 1);

    let (row_count, state_str): (i64, String) = db
        .with_conn(move |conn| {
            let count: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM invitation_grants
                     WHERE server_id = 'srv-concurrent'
                       AND remote_user_id = 'remote-conc'
                       AND library_id = 'lib-tv'",
                    [],
                    |r| r.get(0),
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let state: String = conn
                .query_row(
                    "SELECT state FROM invitation_grants
                     WHERE server_id = 'srv-concurrent'
                       AND remote_user_id = 'remote-conc'
                       AND library_id = 'lib-tv'",
                    [],
                    |r| r.get(0),
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok((count, state))
        })
        .await
        .unwrap();

    assert_eq!(row_count, 1);
    assert_eq!(state_str, "owned");
}

#[tokio::test]
async fn revoke_preexisting_without_remote_delete() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("grants_preexisting_revoke.db");
    let vault = SecretVault::ephemeral();
    let (_db, auth) = open_test_auth(&db_path, vault);

    let (_user, invite, redemption) = redeem_test_invite(&auth, "grant_preexist", Some(24)).await;
    let expires_at = invite
        .expires_at
        .unwrap_or_else(|| Utc::now() + ChronoDuration::hours(24));
    let spec = make_spec(&redemption, "srv-pre", "remote-pre", "lib-4k", expires_at);

    let transport = MockGrantTransport::new();
    transport.seed_foreign("srv-pre", "remote-pre", "lib-4k", "existing-owner");

    let initial = auth
        .reconcile_invite_grant(&spec, false, &transport)
        .await
        .unwrap();
    assert_eq!(initial, InviteGrantState::Preexisting);

    let revoked = auth
        .reconcile_invite_grant(&spec, true, &transport)
        .await
        .unwrap();
    assert_eq!(revoked, InviteGrantState::Revoked);

    assert_eq!(transport.ensure_count("srv-pre"), 0);
    assert_eq!(transport.remove_count("srv-pre"), 0);
    assert_eq!(
        transport.owner("srv-pre", "remote-pre", "lib-4k"),
        Some(RemoteOwner::Foreign("existing-owner".into()))
    );
}

#[tokio::test]
async fn local_disable_deletion_and_expiry_block_grant_while_receipt_survives_for_revocation() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("grants_block_and_survive.db");
    let vault = SecretVault::ephemeral();
    let (db, auth) = open_test_auth(&db_path, vault);
    let transport = MockGrantTransport::new();

    // 1. Disabled user blocks grant, and expired spec/invite blocks grant.
    let (user_a, invite_a, redemption_a) =
        redeem_test_invite(&auth, "grant_user_a", Some(24)).await;
    let future_exp = Utc::now() + ChronoDuration::hours(24);
    let spec_a = make_spec(
        &redemption_a,
        "srv-gate",
        "remote-a",
        "lib-movies",
        future_exp,
    );

    auth.update_user(
        &user_a.id,
        UpdateUserInput {
            enabled: Some(false),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    let disabled_err = auth
        .reconcile_invite_grant(&spec_a, false, &transport)
        .await;
    assert!(disabled_err.is_err());
    assert_eq!(transport.ensure_count("srv-gate"), 0);

    // Re-enable user, but test expired spec timestamp.
    auth.update_user(
        &user_a.id,
        UpdateUserInput {
            enabled: Some(true),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    let expired_spec = make_spec(
        &redemption_a,
        "srv-gate",
        "remote-a",
        "lib-movies",
        Utc::now() - ChronoDuration::minutes(5),
    );
    let expired_spec_err = auth
        .reconcile_invite_grant(&expired_spec, false, &transport)
        .await;
    assert!(expired_spec_err.is_err());
    assert_eq!(transport.ensure_count("srv-gate"), 0);

    // Expire the invite row locally and verify grant is blocked even with a future spec timestamp.
    let inv_a_id = invite_a.id.clone();
    let past_s = (Utc::now() - ChronoDuration::minutes(10)).to_rfc3339();
    db.with_conn(move |conn| {
        conn.execute(
            "UPDATE user_invites SET expires_at = ?2 WHERE id = ?1",
            params![inv_a_id, past_s],
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(())
    })
    .await
    .unwrap();

    let expired_inv_err = auth
        .reconcile_invite_grant(&spec_a, false, &transport)
        .await;
    assert!(expired_inv_err.is_err());
    assert_eq!(transport.ensure_count("srv-gate"), 0);

    // 2. Deleted invite and deleted user block new grants, while existing receipt survives for revocation.
    let (user_b, invite_b, redemption_b) =
        redeem_test_invite(&auth, "grant_user_b", Some(24)).await;
    let spec_b = make_spec(
        &redemption_b,
        "srv-del",
        "remote-b",
        "lib-movies",
        future_exp,
    );
    assert_eq!(
        auth.reconcile_invite_grant(&spec_b, false, &transport)
            .await
            .unwrap(),
        InviteGrantState::Owned
    );
    assert_eq!(transport.ensure_count("srv-del"), 1);

    assert!(auth.delete_invite(&invite_b.id).await.unwrap());
    assert!(auth.delete_user(&user_b.id).await.unwrap());

    // New grant after local deletion must be blocked.
    let spec_b_new = make_spec(
        &redemption_b,
        "srv-del",
        "remote-b",
        "lib-music",
        future_exp,
    );
    let deleted_grant_err = auth
        .reconcile_invite_grant(&spec_b_new, false, &transport)
        .await;
    assert!(deleted_grant_err.is_err());
    assert_eq!(transport.ensure_count("srv-del"), 1);

    // Existing receipt must survive deleted invite/user and allow remote revocation.
    let revoked = auth
        .reconcile_invite_grant(&spec_b, true, &transport)
        .await
        .unwrap();
    assert_eq!(revoked, InviteGrantState::Revoked);
    assert_eq!(transport.remove_count("srv-del"), 1);
    assert!(transport
        .owner("srv-del", "remote-b", "lib-movies")
        .is_none());
}

#[tokio::test]
async fn failed_readbacks_and_changed_owner_cannot_grant_or_revoke() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("grants_readback_owner.db");
    let vault = SecretVault::ephemeral();
    let (_db, auth) = open_test_auth(&db_path, vault);

    let (_user, invite, redemption) = redeem_test_invite(&auth, "grant_readback", Some(24)).await;
    let expires_at = invite
        .expires_at
        .unwrap_or_else(|| Utc::now() + ChronoDuration::hours(24));

    let transport = MockGrantTransport::new();

    // Failed readbacks (error and Unknown) block initial grant.
    let spec_err = make_spec(&redemption, "srv-err", "remote-r", "lib-1", expires_at);
    transport.set_fail_observe("srv-err", true);
    assert!(auth
        .reconcile_invite_grant(&spec_err, false, &transport)
        .await
        .is_err());
    assert_eq!(transport.ensure_count("srv-err"), 0);

    let spec_unk = make_spec(&redemption, "srv-unk", "remote-r", "lib-1", expires_at);
    transport.set_unknown_observe("srv-unk", true);
    assert!(auth
        .reconcile_invite_grant(&spec_unk, false, &transport)
        .await
        .is_err());
    assert_eq!(transport.ensure_count("srv-unk"), 0);

    // Establish an owned grant on srv-owner, then test failed readback and changed owner on revoke/grant.
    let spec_owned = make_spec(&redemption, "srv-owner", "remote-r", "lib-1", expires_at);
    assert_eq!(
        auth.reconcile_invite_grant(&spec_owned, false, &transport)
            .await
            .unwrap(),
        InviteGrantState::Owned
    );
    assert_eq!(transport.ensure_count("srv-owner"), 1);

    transport.set_fail_observe("srv-owner", true);
    assert!(auth
        .reconcile_invite_grant(&spec_owned, true, &transport)
        .await
        .is_err());
    assert_eq!(transport.remove_count("srv-owner"), 0);
    transport.set_fail_observe("srv-owner", false);

    transport.set_unknown_observe("srv-owner", true);
    assert!(auth
        .reconcile_invite_grant(&spec_owned, true, &transport)
        .await
        .is_err());
    assert_eq!(transport.remove_count("srv-owner"), 0);
    transport.set_unknown_observe("srv-owner", false);

    // Simulate remote ownership changing to another principal.
    transport.seed_foreign("srv-owner", "remote-r", "lib-1", "foreign-takeover");

    assert!(auth
        .reconcile_invite_grant(&spec_owned, false, &transport)
        .await
        .is_err());
    assert_eq!(transport.ensure_count("srv-owner"), 1);

    assert!(auth
        .reconcile_invite_grant(&spec_owned, true, &transport)
        .await
        .is_err());
    assert_eq!(transport.remove_count("srv-owner"), 0);
    assert_eq!(
        transport.owner("srv-owner", "remote-r", "lib-1"),
        Some(RemoteOwner::Foreign("foreign-takeover".into()))
    );
}

#[tokio::test]
async fn revoke_during_paused_ensure_reconciles_to_revoked_without_stranding() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("grants_paused_ensure_revoke.db");
    let vault = SecretVault::ephemeral();
    let (db, auth) = open_test_auth(&db_path, vault);

    let (_user, invite, redemption) =
        redeem_test_invite(&auth, "grant_paused_ensure", Some(24)).await;
    let expires_at = invite
        .expires_at
        .unwrap_or_else(|| Utc::now() + ChronoDuration::hours(24));

    let transport = Arc::new(MockGrantTransport::new());
    transport.seed_foreign("srv-pause", "remote-p", "lib-foreign", "foreign-owner");

    let spec_foreign = make_spec(
        &redemption,
        "srv-pause",
        "remote-p",
        "lib-foreign",
        expires_at,
    );
    assert_eq!(
        auth.reconcile_invite_grant(&spec_foreign, false, transport.as_ref())
            .await
            .unwrap(),
        InviteGrantState::Preexisting
    );

    let spec = make_spec(
        &redemption,
        "srv-pause",
        "remote-p",
        "lib-movies",
        expires_at,
    );
    let (entered, release) = transport.set_pause_ensure_once("srv-pause");

    let ensure_handle = {
        let auth_c = auth.clone();
        let spec_c = spec.clone();
        let transport_c = Arc::clone(&transport);
        tokio::spawn(async move {
            auth_c
                .reconcile_invite_grant(&spec_c, false, transport_c.as_ref())
                .await
        })
    };

    tokio::time::timeout(Duration::from_secs(5), entered.notified())
        .await
        .expect("ensure entered");

    let revoke_handle = {
        let auth_c = auth.clone();
        let spec_c = spec.clone();
        let transport_c = Arc::clone(&transport);
        tokio::spawn(async move {
            auth_c
                .reconcile_invite_grant(&spec_c, true, transport_c.as_ref())
                .await
        })
    };

    // Yield so the concurrent revoke task starts without blocking on it or using a fixed sleep.
    tokio::task::yield_now().await;
    tokio::task::yield_now().await;

    release.notify_one();

    let (ensure_res, revoke_res) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(ensure_handle, revoke_handle)
    })
    .await
    .expect("paused ensure and concurrent revoke completed");
    let _ = ensure_res.expect("ensure task did not panic");
    let _ = revoke_res.expect("revoke task did not panic");

    let final_state = auth
        .reconcile_invite_grant(&spec, true, transport.as_ref())
        .await
        .unwrap();
    assert_eq!(final_state, InviteGrantState::Revoked);
    assert!(transport
        .owner("srv-pause", "remote-p", "lib-movies")
        .is_none());
    assert_eq!(transport.ensure_count("srv-pause"), 1);
    assert_eq!(transport.remove_count("srv-pause"), 1);

    let foreign_revoked = auth
        .reconcile_invite_grant(&spec_foreign, true, transport.as_ref())
        .await
        .unwrap();
    assert_eq!(foreign_revoked, InviteGrantState::Revoked);
    assert_eq!(transport.remove_count("srv-pause"), 1);
    assert_eq!(
        transport.owner("srv-pause", "remote-p", "lib-foreign"),
        Some(RemoteOwner::Foreign("foreign-owner".into()))
    );

    let redemption_id = redemption.id.clone();
    let state_str: String = db
        .with_conn(move |conn| {
            conn.query_row(
                "SELECT state FROM invitation_grants
                 WHERE redemption_id = ?1
                   AND server_id = 'srv-pause'
                   AND remote_user_id = 'remote-p'
                   AND library_id = 'lib-movies'",
                params![redemption_id],
                |r| r.get(0),
            )
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .unwrap();
    assert_eq!(state_str, "revoked");
}

#[tokio::test]
async fn alternate_remote_user_id_for_active_redemption_server_library_fails_and_preserves_prior() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("grants_reject_rotation.db");
    let vault = SecretVault::ephemeral();
    let (db, auth) = open_test_auth(&db_path, vault);

    let (_user, invite, redemption) = redeem_test_invite(&auth, "grant_rotation", Some(24)).await;
    let expires_at = invite
        .expires_at
        .unwrap_or_else(|| Utc::now() + ChronoDuration::hours(24));

    let transport = MockGrantTransport::new();
    let spec_first = make_spec(
        &redemption,
        "srv-rot",
        "remote-u1",
        "lib-movies",
        expires_at,
    );
    let spec_alt = make_spec(
        &redemption,
        "srv-rot",
        "remote-u2",
        "lib-movies",
        expires_at,
    );

    assert_eq!(
        auth.reconcile_invite_grant(&spec_first, false, &transport)
            .await
            .unwrap(),
        InviteGrantState::Owned
    );
    assert_eq!(transport.ensure_count("srv-rot"), 1);

    let alt_res = auth
        .reconcile_invite_grant(&spec_alt, false, &transport)
        .await;
    assert!(alt_res.is_err());
    assert_eq!(transport.ensure_count("srv-rot"), 1);
    assert!(transport
        .owner("srv-rot", "remote-u2", "lib-movies")
        .is_none());
    assert!(matches!(
        transport.owner("srv-rot", "remote-u1", "lib-movies"),
        Some(RemoteOwner::Receipt(_))
    ));

    assert_eq!(
        auth.reconcile_invite_grant(&spec_first, false, &transport)
            .await
            .unwrap(),
        InviteGrantState::Owned
    );

    let redemption_id = redemption.id.clone();
    let (row_count, remote_uid, state_str): (i64, String, String) = db
        .with_conn(move |conn| {
            let count: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM invitation_grants
                     WHERE redemption_id = ?1
                       AND server_id = 'srv-rot'
                       AND library_id = 'lib-movies'",
                    params![redemption_id],
                    |r| r.get(0),
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let (uid, state): (String, String) = conn
                .query_row(
                    "SELECT remote_user_id, state FROM invitation_grants
                     WHERE redemption_id = ?1
                       AND server_id = 'srv-rot'
                       AND library_id = 'lib-movies'",
                    params![redemption_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok((count, uid, state))
        })
        .await
        .unwrap();
    assert_eq!(row_count, 1);
    assert_eq!(remote_uid, "remote-u1");
    assert_eq!(state_str, "owned");

    assert_eq!(
        auth.reconcile_invite_grant(&spec_first, true, &transport)
            .await
            .unwrap(),
        InviteGrantState::Revoked
    );
    assert!(transport
        .owner("srv-rot", "remote-u1", "lib-movies")
        .is_none());
}

#[tokio::test]
async fn claimed_absent_cannot_be_marked_revoked_without_positive_proof() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("grants_claimed_absent_revoke.db");
    let vault = SecretVault::ephemeral();
    let (db, auth) = open_test_auth(&db_path, vault);

    let (_user, invite, redemption) =
        redeem_test_invite(&auth, "grant_claimed_absent", Some(24)).await;
    let expires_at = invite
        .expires_at
        .unwrap_or_else(|| Utc::now() + ChronoDuration::hours(24));

    let transport = MockGrantTransport::new();
    transport.set_fail_ensure_before_apply_once("srv-claimed-abs");

    let spec = make_spec(
        &redemption,
        "srv-claimed-abs",
        "remote-ca",
        "lib-movies",
        expires_at,
    );

    let ensure_err = auth.reconcile_invite_grant(&spec, false, &transport).await;
    assert!(ensure_err.is_err());
    assert_eq!(transport.ensure_count("srv-claimed-abs"), 1);
    assert!(transport
        .owner("srv-claimed-abs", "remote-ca", "lib-movies")
        .is_none());

    // Revocation while claimed and remotely absent must not mark the grant terminal.
    let revoke_err = auth.reconcile_invite_grant(&spec, true, &transport).await;
    assert!(revoke_err.is_err());
    assert_eq!(transport.remove_count("srv-claimed-abs"), 0);

    let redemption_id = redemption.id.clone();
    let (grant_id, state_before): (String, String) = db
        .with_conn(move |conn| {
            conn.query_row(
                "SELECT id, state FROM invitation_grants
                 WHERE redemption_id = ?1
                   AND server_id = 'srv-claimed-abs'
                   AND remote_user_id = 'remote-ca'
                   AND library_id = 'lib-movies'",
                params![redemption_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .unwrap();
    assert_eq!(state_before, "claimed");

    // Once positive proof of owned remote membership is observed, revocation removes and marks terminal.
    transport.seed_owned_receipt("srv-claimed-abs", "remote-ca", "lib-movies", &grant_id);
    let revoked = auth
        .reconcile_invite_grant(&spec, true, &transport)
        .await
        .unwrap();
    assert_eq!(revoked, InviteGrantState::Revoked);
    assert_eq!(transport.remove_count("srv-claimed-abs"), 1);
    assert!(transport
        .owner("srv-claimed-abs", "remote-ca", "lib-movies")
        .is_none());

    let redemption_id = redemption.id.clone();
    let state_after: String = db
        .with_conn(move |conn| {
            conn.query_row(
                "SELECT state FROM invitation_grants
                 WHERE redemption_id = ?1
                   AND server_id = 'srv-claimed-abs'
                   AND remote_user_id = 'remote-ca'
                   AND library_id = 'lib-movies'",
                params![redemption_id],
                |r| r.get(0),
            )
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .unwrap();
    assert_eq!(state_after, "revoked");
}
