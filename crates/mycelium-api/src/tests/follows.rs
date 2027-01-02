use super::{grant, welcome};
use crate::follow::*;
use crate::{nonce, Error, Grant, Hello, Message, Scope, MAX_LIMIT};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};

fn delegation() -> Grant {
    Grant {
        catalog: true,
        follow_operator: Some(URL_SAFE_NO_PAD.encode([3; 32])),
        ..grant()
    }
}

fn follow() -> Change {
    Change {
        action: Action::Follow,
        target: Target {
            id: nonce(),
            revision: nonce(),
        },
    }
}

#[test]
fn scope_requires_independent_keys_and_exact_authorization() {
    let mut g = delegation();
    assert!(g.valid());
    assert_ne!(g.acceptance(), g.operator_acceptance());
    let assertion = Authorization {
        grant_digest: g.fingerprint(),
        nonce: nonce(),
        expires_at: 10 + PROOF_SECONDS,
        command: Command::GetSnapshot {},
    };
    assert_eq!(assertion.validate(&g, 10), Ok(()));
    for time in [9, assertion.expires_at] {
        assert_eq!(assertion.validate(&g, time), Err(Error::OperatorDenied));
    }
    g.actor = nonce();
    assert_eq!(assertion.validate(&g, 10), Err(Error::OperatorDenied));
    g.catalog = false;
    assert!(!g.valid());
    g.catalog = true;
    for key in [g.profile.clone(), g.client.clone(), "bogus".into()] {
        g.follow_operator = Some(key);
        assert!(!g.valid());
    }
    g.follow_operator = None;
    let hello = Hello::new(&g, Scope::Follows);
    assert_eq!(hello.negotiate(&g), Err(Error::ScopeRequired));
}

#[test]
fn plans_require_exact_target_generation_free_terms_and_expiry() {
    let g = delegation();
    let session = welcome(&g, &Hello::new(&g, Scope::Follows));
    let plan = Plan {
        change: follow(),
        title: Some("Orbit Survey".into()),
        request_id: nonce(),
        confirmation: nonce(),
        grant_digest: g.fingerprint(),
        generation: session.generation.clone(),
        base_sequence: 0,
        expires_at: 10 + PLAN_SECONDS,
        purpose: Purpose::PrivateSubscription,
        payload_bytes: 0,
        credits: 0,
    };
    let preview = Command::PreviewAction {
        change: plan.change.clone(),
        request_id: plan.request_id.clone(),
    };
    let result = |plan: Plan| View::Preview {
        digest: plan.fingerprint(),
        plan,
    };
    assert_eq!(
        result(plan.clone()).validate(&preview, &session, 10),
        Ok(())
    );
    for invalid in [
        Plan {
            change: follow(),
            ..plan.clone()
        },
        Plan {
            request_id: nonce(),
            ..plan.clone()
        },
        Plan {
            title: Some("\n".into()),
            ..plan.clone()
        },
        Plan {
            credits: 1,
            ..plan.clone()
        },
        Plan {
            payload_bytes: 1,
            ..plan.clone()
        },
        Plan {
            generation: nonce(),
            ..plan.clone()
        },
        Plan {
            grant_digest: nonce(),
            ..plan.clone()
        },
        Plan {
            expires_at: 10,
            ..plan.clone()
        },
        Plan {
            expires_at: plan.expires_at + 1,
            ..plan.clone()
        },
    ] {
        assert_eq!(
            result(invalid).validate(&preview, &session, 10),
            Err(Error::InvalidOwnerReply)
        );
    }
    let changed = Plan {
        confirmation: nonce(),
        ..plan.clone()
    };
    let swapped = View::Preview {
        digest: plan.fingerprint(),
        plan: changed,
    };
    assert_eq!(
        swapped.validate(&preview, &session, 10),
        Err(Error::InvalidOwnerReply)
    );
}

#[test]
fn strict_commands_contiguous_events_and_unique_snapshots() {
    for bad in [
        r#"{"method":"get_snapshot","actor":"someone"}"#,
        r#"{"method":"get_operation","request_id":"x","path":"/file"}"#,
        r#"{"method":"receive"}"#,
    ] {
        assert!(serde_json::from_str::<Command>(bad).is_err());
    }
    for bad in [
        Command::GetOperation {
            request_id: "../job".into(),
        },
        Command::CommitAction {
            request_id: nonce(),
            confirmation: nonce(),
            digest: "A".repeat(64),
        },
        Command::ListEvents {
            after: nonce(),
            limit: MAX_LIMIT + 1,
        },
        Command::ListEvents {
            after: "".into(),
            limit: 1,
        },
    ] {
        assert_eq!(bad.validate(), Err(Error::InvalidRequest));
    }
    let g = delegation();
    let session = welcome(&g, &Hello::new(&g, Scope::Follows));
    let after = nonce();
    let list = Command::ListEvents {
        after: after.clone(),
        limit: 2,
    };
    let first = Event {
        sequence: 1,
        id: nonce(),
        change: follow(),
    };
    let second = Event {
        sequence: 2,
        id: nonce(),
        change: follow(),
    };
    let page = |events: Vec<Event>, cursor| View::Events {
        from: 0,
        through: 2,
        events,
        cursor,
        more: true,
    };
    let good = vec![first.clone(), second.clone()];
    let check = |view: View| view.validate(&list, &session, 10);
    assert_eq!(check(page(good.clone(), nonce())), Ok(()));
    let invalid = Err(Error::InvalidOwnerReply);
    assert_eq!(check(page(good, after)), invalid);
    assert_eq!(check(page(vec![first.clone()], nonce())), invalid);
    assert_eq!(
        check(page(vec![second.clone(), first.clone()], nonce())),
        invalid
    );
    let repeated = Event {
        id: first.id.clone(),
        ..second
    };
    assert_eq!(check(page(vec![first.clone(), repeated], nonce())), invalid);
    let target = first.change.target;
    let repeated = View::Snapshot {
        sequence: 2,
        follows: vec![target.clone(), target],
        cursor: nonce(),
    };
    assert_eq!(
        repeated.validate(&Command::GetSnapshot {}, &session, 10),
        invalid
    );
}
