use super::*;

mod follows;

fn grant() -> Grant {
    Grant {
        id: nonce(),
        actor: nonce(),
        product: Product::Mycelium,
        client: URL_SAFE_NO_PAD.encode([7; 32]),
        profile: URL_SAFE_NO_PAD.encode([8; 32]),
        pool: None,
        catalog: false,
        confirm_by: 20,
        follow_operator: None,
    }
}

#[test]
fn web_grants_are_read_only_and_assert_the_subject_in_every_hello() {
    let mut web = grant();
    web.product = Product::MonarrWeb;
    assert!(web.valid());
    assert_eq!(web.scopes(), [Scope::Status]);
    web.catalog = true;
    let hello = Hello::new(&web, Scope::Catalog);
    assert_eq!(hello.negotiate(&web), Ok(VERSION));
    assert_eq!(
        Hello::new(&web, Scope::Follows).negotiate(&web),
        Err(Error::ScopeRequired)
    );
    let mut changed = hello.clone();
    changed.product = Product::Monarr;
    assert_eq!(changed.negotiate(&web), Err(Error::ReaderDenied));
    changed = hello;
    changed.actor = nonce();
    assert_eq!(changed.negotiate(&web), Err(Error::ReaderDenied));
    web.follow_operator = Some(URL_SAFE_NO_PAD.encode([9; 32]));
    assert!(!web.valid());
}

fn welcome(grant: &Grant, hello: &Hello) -> Welcome {
    Welcome {
        service: Service::Myceliumd,
        version: VERSION,
        reader_policy: READER_POLICY,
        storage_protocol: grant.required_storage_protocol(),
        scopes: grant.scopes(),
        hello_digest: hello.fingerprint(),
        grant_digest: grant.fingerprint(),
        generation: nonce(),
        nonce: nonce(),
        expires_at: 20,
    }
}

#[test]
fn exact_protocol_policy_actor_product_and_scope_are_required() {
    let mut grant = grant();
    let mut hello = Hello::new(&grant, Scope::Status);
    hello.max_version = VERSION + 1;
    assert_eq!(hello.negotiate(&grant), Ok(VERSION));
    hello.min_version = VERSION + 1;
    assert_eq!(hello.negotiate(&grant), Err(Error::IncompatibleReader));
    hello.min_version = 0;
    hello.max_version = VERSION - 1;
    assert_eq!(hello.negotiate(&grant), Err(Error::IncompatibleReader));
    hello.max_version = VERSION;
    hello.required_policy += 1;
    assert_eq!(hello.negotiate(&grant), Err(Error::IncompatibleReader));
    hello.required_policy = READER_POLICY;
    hello.required = Scope::Catalog;
    assert_eq!(hello.negotiate(&grant), Err(Error::ScopeRequired));
    grant.catalog = true;
    assert_eq!(hello.negotiate(&grant), Ok(VERSION));
    hello.actor = nonce();
    assert_eq!(hello.negotiate(&grant), Err(Error::ReaderDenied));
    hello.actor.clone_from(&grant.actor);
    hello.product = Product::Monarr;
    assert_eq!(hello.negotiate(&grant), Err(Error::ReaderDenied));
}

#[test]
fn welcome_cannot_change_the_audience_or_outlive_its_challenge() {
    let mut grant = grant();
    let hello = Hello::new(&grant, Scope::Status);
    let reply = welcome(&grant, &hello);
    assert_eq!(reply.validate(&hello, &grant, 10), Ok(()));
    for t in [9, 20, 21] {
        assert_eq!(reply.validate(&hello, &grant, t), Err(Error::StaleSession));
    }
    assert!(reply
        .validate(&Hello::new(&grant, Scope::Status), &grant, 10)
        .is_err());
    grant.pool = Some(nonce());
    assert!(reply.validate(&hello, &grant, 10).is_err());
    grant.pool = None;
    grant.profile = URL_SAFE_NO_PAD.encode([9; 32]);
    assert!(reply.validate(&hello, &grant, 10).is_err());
}

#[test]
fn both_sides_require_the_exact_storage_protocol_for_a_pinned_pool() {
    let mut grant = grant();
    grant.pool = Some(nonce());
    let mut hello = Hello::new(&grant, Scope::Status);
    let mut reply = welcome(&grant, &hello);
    assert_eq!(reply.validate(&hello, &grant, 10), Ok(()));
    for protocol in [None, Some(0), Some(STORAGE_PROTOCOL + 1)] {
        reply.storage_protocol = protocol;
        assert_eq!(
            reply.validate(&hello, &grant, 10),
            Err(Error::InvalidOwnerReply)
        );
    }
    for protocol in [None, Some(0), Some(STORAGE_PROTOCOL + 1)] {
        hello.required_storage_protocol = protocol;
        assert_eq!(hello.negotiate(&grant), Err(Error::IncompatibleReader));
    }
}

#[test]
fn strict_methods_bounds_and_domains() {
    let query = Query::GetReadiness {};
    assert_eq!(
        serde_json::to_string(&query).unwrap(),
        r#"{"method":"get_readiness"}"#
    );
    for invalid in [
        r#"{"method":"get_readiness","action":"receive"}"#,
        r#"{"method":"list_releases","query":"","limit":2,"path":"/tmp"}"#,
        r#"{"method":"get_readiness","method":"list_releases"}"#,
        r#"{"method":"commit_action"}"#,
    ] {
        assert!(serde_json::from_str::<Query>(invalid).is_err(), "{invalid}");
    }
    for (text, limit, after) in [
        ("x\n", 1, None),
        ("", 0, None),
        ("", 51, None),
        ("", 1, Some("../file")),
    ] {
        let query = Query::ListReleases {
            query: text.into(),
            limit,
            after: after.map(str::to_owned),
        };
        assert_eq!(query.validate(), Err(Error::InvalidRequest));
    }
    let mut grant = grant();
    assert_ne!(grant.bytes(), grant.acceptance());
    let code = grant.challenge();
    grant.catalog = true;
    assert_ne!(code, grant.challenge());
}

#[test]
fn views_must_match_the_query_and_negotiated_storage() {
    let grant = grant();
    let mut session = welcome(&grant, &Hello::new(&grant, Scope::Status));
    let view = View::Readiness(Readiness {
        catalog: None,
        membership_active: None,
        mailbox_configured: false,
        mailbox_reachable: None,
        storage: Storage::Offline {},
        transport_live: false,
        payload_reads_verified: None,
        settlement_ready: None,
    });
    assert!(view.validate(&Query::GetReadiness {}, &session).is_err());
    session.storage_protocol = Some(1);
    assert!(view.validate(&Query::GetReadiness {}, &session).is_ok());
    let query = Query::ListReleases {
        query: String::new(),
        limit: 2,
        after: None,
    };
    assert!(view.validate(&query, &session).is_err());
    let mut page = Page {
        catalog: Freshness {
            sequence: 2,
            last_synced_unix: None,
        },
        count: 1,
        releases: vec![],
        next: None,
        read_only: true,
    };
    assert!(View::Releases(page.clone())
        .validate(&query, &session)
        .is_err());
    page.count = 0;
    assert!(View::Releases(page.clone())
        .validate(&query, &session)
        .is_ok());
    page.read_only = false;
    assert!(View::Releases(page).validate(&query, &session).is_err());
}
