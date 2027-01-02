#[path = "support/access_fixture.rs"]
pub mod fixture;
#[path = "../../convex-engine/tests/support/runtime_setup.rs"]
mod support;
use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use convex_server::access::*;
use fixture::*;
use serde_json::json;
use std::sync::{atomic::Ordering, Arc};
use tower::ServiceExt;

#[tokio::test]
async fn default_router_denies_anonymous_read_write_ws_and_job_access() {
    let s = support::setup().await;
    let engine = support::make_engine(
        &s,
        support::archive(&s),
        s.plan.clone(),
        s.store.clone(),
        convex_engine::RuntimeInput::Captured,
    );
    let router = convex_server::routes::create_router(engine);
    for (method, path) in [
        ("GET", "/api/v1/bonds"),
        ("PUT", "/api/v1/books/BOOK-A"),
        ("GET", "/api/v1/books"),
        ("GET", "/ws"),
        ("GET", "/api/v1/ws"),
        ("POST", "/api/v1/jobs"),
        ("GET", "/api/v1/jobs/job-1"),
        ("DELETE", "/api/v1/jobs/job-1"),
    ] {
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(path)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            StatusCode::UNAUTHORIZED,
            "{method} {path}"
        );
    }
}

#[tokio::test]
async fn actual_introspection_roles_scopes_and_nested_resources_are_fail_closed() {
    let issuer = IssuerFixture::start().await;
    let access = AccessControl::new(issuer.verifier.clone(), policy()).unwrap();
    let s = support::setup().await;
    let engine = support::make_engine(
        &s,
        support::archive(&s),
        s.plan.clone(),
        s.store.clone(),
        convex_engine::RuntimeInput::Captured,
    );
    let router =
        convex_server::routes::create_router_with_access(engine.clone(), true, access.clone());
    let book = |id: &str| {
        convex_engine::ports::reference_master::MasterKey::Book(
            convex_core::contracts::ReferenceDataId::new(id).unwrap(),
        )
    };
    let (status, _, bond) = request(
        router.clone(),
        "GET",
        "/api/v1/bonds/BOND-001",
        Some(HUMAN_TOKEN),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{bond}");
    for path in [
        "/api/v1/bonds/BOND-002",
        "/api/v1/bonds",
        "/api/v1/bonds/isin/US0000000000",
        "/api/v1/runtime/results",
        "/api/v1/runtime/curves",
    ] {
        assert_eq!(
            request(router.clone(), "GET", path, Some(HUMAN_TOKEN), None)
                .await
                .0,
            StatusCode::FORBIDDEN,
            "{path}"
        );
    }
    for (method, path) in [
        ("PUT", "/api/v1/books/BOOK-A"),
        ("PUT", "/api/v1/bonds/BOND-001"),
        ("POST", "/api/v1/runtime/valuation"),
        ("POST", "/api/v1/jobs"),
        ("GET", "/api/v1/jobs/job-1"),
        ("DELETE", "/api/v1/jobs/job-1"),
    ] {
        assert_eq!(
            request(
                router.clone(),
                method,
                path,
                Some(SERVICE_TOKEN),
                Some(json!({}))
            )
            .await
            .0,
            StatusCode::FORBIDDEN,
            "{method} {path}"
        );
    }
    let payload = json!({"name":"fixture","currency":"USD","positions":[{"instrument_id":"BOND-002","quantity":"1"}]});
    assert_eq!(
        request(
            router.clone(),
            "PUT",
            "/api/v1/books/BOOK-A",
            Some(HUMAN_TOKEN),
            Some(payload)
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    assert!(engine
        .reference_repository()
        .get_master(&book("BOOK-A"))
        .await
        .unwrap()
        .is_none());
    let (status, _, body) = request(
        router.clone(),
        "PUT",
        "/api/v1/books/BOOK-A",
        Some(HUMAN_TOKEN),
        Some(json!({"name":"fixture","currency":"USD","positions":[]})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(
        request(
            router.clone(),
            "GET",
            "/api/v1/books/BOOK-A",
            Some(HUMAN_TOKEN),
            None
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(
        request(
            router.clone(),
            "GET",
            "/api/v1/books/BOOK-B",
            Some(HUMAN_TOKEN),
            None
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    // Plant an ungranted instrument directly in the book, bypassing HTTP entitlement.
    let planted = engine
        .reference_repository()
        .get_master(&book("BOOK-A"))
        .await
        .unwrap()
        .unwrap();
    let convex_engine::ports::reference_master::MasterDefinition::Book(mut definition) =
        planted.definition.clone()
    else {
        panic!("not a book")
    };
    definition
        .positions
        .push(convex_engine::ports::reference_master::BookPosition {
            instrument_id: convex_core::contracts::InstrumentId::new("BOND-002").unwrap(),
            quantity: convex_core::contracts::ExactDecimal::new(rust_decimal::Decimal::ONE),
            unit: convex_engine::ports::reference_master::QuantityUnit::Face,
            reference_version: None,
            source_identifier: None,
            sector: None,
            rating: None,
        });
    definition.effective.from = planted.recorded_at;
    let command = convex_engine::ports::reference_repository::ReferenceCommand {
        idempotency_key: convex_core::contracts::RequestId::new("access-plant-1").unwrap(),
        changes: Vec::new(),
        master_changes: vec![convex_engine::ports::reference_master::MasterChange {
            expected_version: Some(planted.version),
            definition: convex_engine::ports::reference_master::MasterDefinition::Book(definition),
        }],
    };
    engine
        .commit_reference(
            &command,
            convex_core::contracts::UtcTimestamp::from_datetime(chrono::Utc::now()).unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        request(
            router.clone(),
            "GET",
            "/api/v1/books/BOOK-A",
            Some(HUMAN_TOKEN),
            None
        )
        .await
        .0,
        StatusCode::FORBIDDEN,
        "stored response must not reveal an ungranted instrument"
    );
    // Retiring writes the stored positions again, so it needs each instrument they hold.
    let retire = Request::builder()
        .method("POST")
        .uri("/api/v1/books/BOOK-A/retire")
        .header("authorization", format!("Bearer {HUMAN_TOKEN}"))
        .header("idempotency-key", "access-retire-1")
        .header("if-match", (planted.version.get() + 1).to_string())
        .body(Body::empty())
        .unwrap();
    let response = router.clone().oneshot(retire).await.unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let stored = engine
        .reference_repository()
        .get_master(&book("BOOK-A"))
        .await
        .unwrap()
        .unwrap();
    let convex_engine::ports::reference_master::MasterDefinition::Book(stored) = stored.definition
    else {
        panic!("not a book")
    };
    assert!(
        !stored.is_retired(),
        "a refused retire leaves the book in force"
    );
    // Retired behind the caller's back, the book's analytics are still refused for the
    // ungranted instrument before its retirement is told.
    let mut retired = stored;
    let at = convex_core::contracts::UtcTimestamp::from_datetime(chrono::Utc::now()).unwrap();
    retired.effective.until = Some(at);
    let command = convex_engine::ports::reference_repository::ReferenceCommand {
        idempotency_key: convex_core::contracts::RequestId::new("access-retire-2").unwrap(),
        changes: Vec::new(),
        master_changes: vec![convex_engine::ports::reference_master::MasterChange {
            expected_version: Some(
                convex_core::contracts::Version::new(planted.version.get() + 1).unwrap(),
            ),
            definition: convex_engine::ports::reference_master::MasterDefinition::Book(retired),
        }],
    };
    engine.commit_reference(&command, at).await.unwrap();
    let (status, _, body) = request(
        router.clone(),
        "POST",
        "/api/v1/portfolio/analytics",
        Some(HUMAN_TOKEN),
        Some(json!({"book_id": "BOOK-A"})),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let human = access
        .authenticate(Some(BearerToken::parse(HUMAN_TOKEN).unwrap()))
        .await
        .unwrap();
    let service = access
        .authenticate(Some(BearerToken::parse(SERVICE_TOKEN).unwrap()))
        .await
        .unwrap();
    let resource = Resource::new(ResourceKind::Instrument, "BOND-001");
    for action in [Action::JobSubmit, Action::JobRead, Action::JobCancel] {
        assert_eq!(
            access.authorize_job(&human, action, "BOOK-B", std::slice::from_ref(&resource)),
            Err(AccessError::Forbidden)
        );
        access
            .authorize_job(&human, action, "BOOK-A", std::slice::from_ref(&resource))
            .unwrap();
    }
    assert_eq!(
        access.authorize_job(&service, Action::JobSubmit, "BOOK-A", &[]),
        Err(AccessError::Forbidden)
    );
    assert_eq!(
        access.authorize_job(&service, Action::JobCancel, "BOOK-A", &[]),
        Err(AccessError::Forbidden)
    );
    // Client roles/identity headers and query-string tokens never authorize a request.
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/bonds/BOND-001?access_token=human-fixture-secret-marker")
                .header("x-forwarded-user", "alice")
                .header("x-role", "operator")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let duplicate = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/bonds/BOND-001")
                .header("authorization", format!("Bearer {HUMAN_TOKEN}"))
                .header("authorization", format!("Bearer {HUMAN_TOKEN}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(duplicate.status(), StatusCode::UNAUTHORIZED);
    let ambiguous = router
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/api/v1/books/BOOK-A")
                .header("authorization", format!("Bearer {HUMAN_TOKEN}"))
                .header("content-type", "application/json")
                .header("idempotency-key", "access-ambiguous-1")
                .body(Body::from(
                    r#"{"positions":[{"instrument_id":"BOND-001","instrument_id":"BOND-002","quantity":"1"}]}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ambiguous.status(), StatusCode::BAD_REQUEST);
    let body: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(ambiguous.into_body(), 64 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(body["code"], "INVALID_ACCESS_REQUEST", "{body}");
    assert_eq!(issuer.state.bad_authorization.load(Ordering::SeqCst), 0);
    assert!(issuer.state.calls.load(Ordering::SeqCst) > 10);
    issuer.finish().await;
}

#[tokio::test]
async fn dependency_failure_preserves_liveness_and_strategy_never_becomes_ready() {
    let issuer = IssuerFixture::start().await;
    let document = policy();
    let access = AccessControl::new(issuer.verifier.clone(), document.clone()).unwrap();
    let mut s = support::setup().await;
    // Curve expiry fails only a context that reads the curve, so the plan asks for
    // a spread as well.
    s.plan
        .measures
        .push(convex_core::contracts::MeasureId::new("z_spread_mid").unwrap());
    let engine = support::make_engine(
        &s,
        support::archive(&s),
        s.plan.clone(),
        s.store.clone(),
        convex_engine::RuntimeInput::Captured,
    );
    let router =
        convex_server::routes::create_router_with_access(engine.clone(), true, access.clone());
    assert_eq!(
        request(router.clone(), "GET", "/live", None, None).await.0,
        StatusCode::OK
    );
    let (status, _, view) = request(router.clone(), "GET", "/ready", None, None).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(view["dependencies"][0]["state"], "missing");
    engine.start().await.unwrap();
    assert_eq!(
        request(router.clone(), "GET", "/ready", None, None).await.0,
        StatusCode::OK
    );
    let (status, _, strategy) = request(router.clone(), "GET", "/strategy-ready", None, None).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(strategy["ready"], false);
    assert_eq!(strategy["analytics_ready"], true);
    assert_eq!(strategy["live_inputs_ready"], false);
    // An available issuer cannot make an expired policy ready.
    let mut expired_policy = document.clone();
    expired_policy.valid_until = now() - 1;
    expired_policy.grants.clear();
    let expired = AccessControl::new(issuer.verifier.clone(), expired_policy).unwrap();
    let expired_router =
        convex_server::routes::create_router_with_access(engine.clone(), true, expired);
    let (status, _, view) = request(expired_router.clone(), "GET", "/ready", None, None).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(view["dependencies"][3]["state"], "unavailable");
    assert_eq!(view["dependencies"][4]["state"], "ready");
    assert_eq!(
        request(expired_router, "GET", "/live", None, None).await.0,
        StatusCode::OK
    );
    access.mark_policy_unavailable();
    assert_eq!(
        request(router.clone(), "GET", "/ready", None, None).await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        request(router.clone(), "GET", "/live", None, None).await.0,
        StatusCode::OK
    );
    access.replace_policy(1, document).unwrap();
    issuer.state.unavailable.store(true, Ordering::SeqCst);
    let (_, _, view) = request(router.clone(), "GET", "/ready", None, None).await;
    assert_eq!(view["ready"], false);
    assert_eq!(view["dependencies"][4]["state"], "unavailable");
    assert_eq!(
        request(router.clone(), "GET", "/live", None, None).await.0,
        StatusCode::OK
    );
    assert_eq!(
        request(
            router.clone(),
            "GET",
            "/api/v1/bonds/BOND-001",
            Some(HUMAN_TOKEN),
            None
        )
        .await
        .0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    issuer.state.unavailable.store(false, Ordering::SeqCst);
    let mut updates = engine.subscribe_results();
    engine
        .submit_update(
            support::event(2, 10_001, "98.25"),
            support::time(10_001),
            support::time(10_001),
        )
        .await
        .unwrap();
    let result = updates.recv().await.unwrap();
    assert_eq!(
        result.result.status(),
        convex_core::contracts::ResultStatus::Failed
    );
    let (status, _, view) = request(router.clone(), "GET", "/ready", None, None).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(view["runtime_ready"], false);
    assert_ne!(view["dependencies"][1]["state"], "ready");
    assert_eq!(
        request(router.clone(), "GET", "/live", None, None).await.0,
        StatusCode::OK
    );
    engine.shutdown().await.unwrap();
    issuer.finish().await;
}

#[tokio::test(flavor = "current_thread")]
async fn expiry_revocation_secret_rotation_and_all_failure_output_are_redacted() {
    use std::io::Write;
    #[derive(Clone)]
    struct Log(Arc<std::sync::Mutex<Vec<u8>>>);
    impl Write for Log {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Log {
        type Writer = Log;
        fn make_writer(&'a self) -> Log {
            self.clone()
        }
    }
    let log = Log(Arc::new(std::sync::Mutex::new(Vec::new())));
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_ansi(false)
        .without_time()
        .with_writer(log.clone())
        .finish();
    // Capture this entire test process, including spawned HTTP tasks and parallel tests.
    // A thread-local default can miss events when Tower or Tokio polls work elsewhere.
    tracing::subscriber::set_global_default(subscriber).unwrap();
    let issuer = IssuerFixture::start().await;
    let access = AccessControl::new(issuer.verifier.clone(), policy()).unwrap();
    let s = support::setup().await;
    let engine = support::make_engine(
        &s,
        support::archive(&s),
        s.plan.clone(),
        s.store.clone(),
        convex_engine::RuntimeInput::Captured,
    );
    let router = convex_server::routes::create_router_with_access(engine, true, access.clone());
    let original = claims("alice");
    for (field, value) in [
        ("exp", json!(now() - 1)),
        ("iss", json!("https://wrong.example.invalid")),
        ("aud", json!("login-client")),
        ("nbf", json!(now() + 3600)),
        ("token_type", json!("id_token")),
        ("active", json!(false)),
    ] {
        let mut claim = original.clone();
        claim[field] = value;
        issuer.change(HUMAN_TOKEN, claim);
        let (status, headers, body) = request(
            router.clone(),
            "GET",
            "/api/v1/bonds/BOND-001",
            Some(HUMAN_TOKEN),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{field}");
        assert_eq!(headers["www-authenticate"], "Bearer");
        assert_eq!(body["code"], "UNAUTHENTICATED");
    }
    issuer.change(HUMAN_TOKEN, original.clone());
    let context = access
        .authenticate(Some(BearerToken::parse(HUMAN_TOKEN).unwrap()))
        .await
        .unwrap();
    let identity = context.identity().unwrap();
    assert_eq!(
        access.authorize_at(
            &context,
            identity.expires_at,
            Action::ReferenceRead,
            &[DataScope::Reference],
            &[]
        ),
        Err(AccessError::Unauthenticated)
    );
    let mut changed = policy();
    changed.version = 2;
    changed.grants[0]
        .resources
        .remove(&ResourceKind::Instrument);
    access.replace_policy(1, changed.clone()).unwrap();
    assert_eq!(
        access.authorize(
            &context,
            Action::ReferenceRead,
            &[DataScope::Reference],
            &[Resource::new(ResourceKind::Instrument, "BOND-001")]
        ),
        Err(AccessError::Forbidden)
    );
    assert_eq!(
        request(
            router.clone(),
            "GET",
            "/api/v1/bonds/BOND-001",
            Some(HUMAN_TOKEN),
            None
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        access.replace_policy(1, policy()),
        Err(AccessError::Conflict)
    );
    let mut changed = policy();
    changed.version = 3;
    access.replace_policy(2, changed).unwrap();
    let mut revoked = original;
    revoked["scope"] = json!("unrelated");
    issuer.change(HUMAN_TOKEN, revoked);
    assert_eq!(
        request(
            router.clone(),
            "GET",
            "/api/v1/bonds/BOND-001",
            Some(HUMAN_TOKEN),
            None
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    issuer.change(HUMAN_TOKEN, claims("alice"));
    std::fs::write(
        issuer
            .directory
            .path()
            .join("credential-private-path-marker"),
        "rotated-client-secret-marker",
    )
    .unwrap();
    *issuer.state.expected_basic.write().unwrap() =
        "Basic Y29udmV4LXRlc3Q6cm90YXRlZC1jbGllbnQtc2VjcmV0LW1hcmtlcg==".into();
    assert_eq!(
        request(
            router.clone(),
            "GET",
            "/api/v1/bonds/BOND-001",
            Some(HUMAN_TOKEN),
            None
        )
        .await
        .0,
        StatusCode::OK
    );
    issuer.state.unavailable.store(true, Ordering::SeqCst);
    let (status, _, body) = request(
        router.clone(),
        "GET",
        "/api/v1/bonds/BOND-001",
        Some(HUMAN_TOKEN),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body["code"], "ACCESS_UNAVAILABLE");
    let diagnostics = format!(
        "{:?} {:?} {:?} {}",
        issuer.settings,
        context,
        BearerToken::parse(HUMAN_TOKEN).unwrap(),
        serde_json::to_string(&body).unwrap()
    );
    let logs = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
    assert!(logs.contains("Access denied"));
    assert!(logs.contains("POLICY_ACTIVATED"));
    for secret in [
        HUMAN_TOKEN,
        SERVICE_TOKEN,
        "test-client-secret-marker",
        "rotated-client-secret-marker",
        "private-remote-secret-marker",
        "credential-private-path-marker",
    ] {
        assert!(!diagnostics.contains(secret));
        assert!(!logs.contains(secret), "log leaked {secret}");
    }
    issuer.finish().await;
}

#[tokio::test]
async fn quotas_are_monotonic_bounded_and_release_when_admission_is_dropped() {
    let issuer = IssuerFixture::start().await;
    let mut document = policy();
    document.grants[0].quotas = Quotas {
        requests_per_minute: 3,
        concurrent_requests: 1,
        websocket_sessions: 1,
        subscriptions: 1,
    };
    let access = AccessControl::new(issuer.verifier.clone(), document).unwrap();
    let context = access
        .authenticate(Some(BearerToken::parse(HUMAN_TOKEN).unwrap()))
        .await
        .unwrap();
    let permit = access.admit_attempt().unwrap();
    let admitted = access.admit(&context, false, permit).unwrap();
    assert!(matches!(
        access.admit(&context, false, access.admit_attempt().unwrap()),
        Err(AccessError::Quota)
    ));
    drop(admitted);
    let session = access
        .admit(&context, true, access.admit_attempt().unwrap())
        .unwrap();
    assert!(matches!(
        access.admit(&context, true, access.admit_attempt().unwrap()),
        Err(AccessError::Quota)
    ));
    drop(session);
    let session = access
        .admit(&context, true, access.admit_attempt().unwrap())
        .unwrap();
    drop(session);
    assert!(matches!(
        access.admit_message(&context),
        Err(AccessError::Quota)
    ));
    let mut permits = Vec::new();
    for _ in 0..64 {
        permits.push(access.admit_attempt().unwrap());
    }
    assert!(matches!(access.admit_attempt(), Err(AccessError::Quota)));
    drop(permits);
    assert!(access.admit_attempt().is_ok());
    issuer.finish().await;
}

/// The process windows count only calls to the identity provider. Requests,
/// preflights, WS messages and public probes hold an in-flight permit and count nothing.
/// Credential verifications have 6,000 a minute, and readiness probes 600 of their own,
/// so authenticated traffic cannot make `/ready` fail.
#[tokio::test]
async fn only_identity_provider_calls_count_against_the_process_windows() {
    let issuer = IssuerFixture::start().await;
    let access = AccessControl::new(issuer.verifier.clone(), policy()).unwrap();
    for _ in 0..=VERIFICATIONS_PER_MINUTE {
        drop(access.admit_attempt().unwrap());
    }
    for _ in 0..=VERIFICATIONS_PER_MINUTE {
        assert!(matches!(
            access.authenticate(None).await,
            Err(AccessError::Unauthenticated)
        ));
    }
    let token = || Some(BearerToken::parse(HUMAN_TOKEN).unwrap());
    for _ in 0..VERIFICATIONS_PER_MINUTE {
        access.authenticate(token()).await.unwrap();
    }
    assert!(matches!(
        access.authenticate(token()).await,
        Err(AccessError::Quota)
    ));
    let s = support::setup().await;
    let engine = support::make_engine(
        &s,
        support::archive(&s),
        s.plan.clone(),
        s.store.clone(),
        convex_engine::RuntimeInput::Captured,
    );
    engine.start().await.unwrap();
    let router =
        convex_server::routes::create_router_with_access(engine.clone(), true, access.clone());
    assert_eq!(
        request(router.clone(), "GET", "/live", None, None).await.0,
        StatusCode::OK
    );
    // One readiness probe.
    let (status, _, view) = request(router.clone(), "GET", "/ready", None, None).await;
    assert_eq!(status, StatusCode::OK, "{view}");
    let (status, _, body) = request(
        router.clone(),
        "GET",
        "/api/v1/bonds/BOND-001",
        Some(HUMAN_TOKEN),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(body["code"], "ACCESS_QUOTA_EXCEEDED");
    assert_eq!(
        request(router, "GET", "/api/v1/bonds/BOND-001", None, None)
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
    for _ in 1..READINESS_PROBES_PER_MINUTE {
        assert!(access.health().await.identity_ready);
    }
    assert!(!access.health().await.identity_ready);
    engine.shutdown().await.unwrap();
    issuer.finish().await;
}

/// Local development verifies no credential, so no request counts.
#[tokio::test]
async fn local_development_requests_count_against_no_window() {
    let s = support::setup().await;
    let engine = support::make_engine(
        &s,
        support::archive(&s),
        s.plan.clone(),
        s.store.clone(),
        convex_engine::RuntimeInput::Captured,
    );
    let router = convex_server::routes::create_router_with_access(
        engine,
        true,
        AccessControl::local_development(),
    );
    for _ in 0..=VERIFICATIONS_PER_MINUTE {
        let (status, _, body) = request(router.clone(), "GET", "/live", None, None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
}

#[tokio::test]
async fn canonical_snapshot_input_version_resources_cannot_bypass_scoped_authorization() {
    let issuer = IssuerFixture::start().await;
    let access = AccessControl::new(issuer.verifier.clone(), policy()).unwrap();
    let s = support::setup().await;
    let engine = support::make_engine(
        &s,
        support::archive(&s),
        s.plan.clone(),
        s.store.clone(),
        convex_engine::RuntimeInput::Captured,
    );
    let router = convex_server::routes::create_router_with_access(engine, true, access);
    // Reject an unpermitted calibration dependency before parsing/evaluating the incomplete context.
    let payload = json!({"snapshot":{"curves":[{"curve_id":"CURVE-A","source":"SOURCE-A","input_versions":[{"kind":"instrument","id":"BOND-002","version":1}]}]},"context":{"subject":{"instrument_id":"BOND-001"}}});
    assert_eq!(
        request(
            router,
            "POST",
            "/api/v1/runtime/valuation",
            Some(HUMAN_TOKEN),
            Some(payload)
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    issuer.finish().await;
}

#[tokio::test]
async fn opaque_oidc_subjects_scope_expiry_refresh_identity_and_response_bounds_are_enforced() {
    let issuer = IssuerFixture::start().await;
    let mut doc = policy();
    doc.grants[0].subject = "auth0|alice".into();
    doc.grants[0].valid_until = now() + 600;
    let expiry = doc.grants[0].valid_until;
    let mut identity = claims("auth0|alice");
    identity["scope"] = json!("convex.api remote.read~%");
    issuer.change(HUMAN_TOKEN, identity.clone());
    let access = AccessControl::new(issuer.verifier.clone(), doc).unwrap();
    let ctx = access
        .authenticate(Some(BearerToken::parse(HUMAN_TOKEN).unwrap()))
        .await
        .unwrap();
    assert_eq!(ctx.identity().unwrap().subject, "auth0|alice");
    access
        .authorize_at(
            &ctx,
            expiry - 1,
            Action::ReferenceRead,
            &[DataScope::Reference],
            &[],
        )
        .unwrap();
    assert_eq!(
        access.authorize_at(
            &ctx,
            expiry,
            Action::ReferenceRead,
            &[DataScope::Reference],
            &[]
        ),
        Err(AccessError::Forbidden)
    );
    issuer.change(HUMAN_TOKEN, claims("worker"));
    assert_eq!(
        access.refresh(&ctx).await.unwrap_err(),
        AccessError::Unauthenticated,
        "a refreshed token cannot transfer a retained quota/session to another subject"
    );
    let mut oversized = identity.clone();
    oversized["private_extension"] = json!("x".repeat(16384));
    issuer.change(HUMAN_TOKEN, oversized);
    assert_eq!(
        access
            .authenticate(Some(BearerToken::parse(HUMAN_TOKEN).unwrap()))
            .await
            .unwrap_err(),
        AccessError::Unavailable
    );
    let mut malformed = identity.clone();
    malformed["scope"] = json!(42);
    issuer.change(HUMAN_TOKEN, malformed);
    assert_eq!(
        access
            .authenticate(Some(BearerToken::parse(HUMAN_TOKEN).unwrap()))
            .await
            .unwrap_err(),
        AccessError::Unavailable
    );
    for scope in [
        "convex.api\tremote.read",
        "convex.api  remote.read",
        "convex.api\n",
    ] {
        let mut malformed = identity.clone();
        malformed["scope"] = json!(scope);
        issuer.change(HUMAN_TOKEN, malformed);
        assert_eq!(
            access
                .authenticate(Some(BearerToken::parse(HUMAN_TOKEN).unwrap()))
                .await
                .unwrap_err(),
            AccessError::Unauthenticated
        );
    }
    issuer.change(HUMAN_TOKEN, identity);
    // A newline after the read bound cannot make a truncated credential appear valid.
    std::fs::write(
        issuer
            .directory
            .path()
            .join("credential-private-path-marker"),
        "x".repeat(4096) + "\nmore-secret-marker",
    )
    .unwrap();
    assert_eq!(
        access
            .authenticate(Some(BearerToken::parse(HUMAN_TOKEN).unwrap()))
            .await
            .unwrap_err(),
        AccessError::Unavailable
    );
    issuer.finish().await;
}

#[tokio::test]
async fn policy_replacement_has_one_winner_and_file_errors_do_not_retain_authority() {
    let issuer = IssuerFixture::start().await;
    let document = policy();
    let access = AccessControl::new(issuer.verifier.clone(), document.clone()).unwrap();
    let context = access
        .authenticate(Some(BearerToken::parse(HUMAN_TOKEN).unwrap()))
        .await
        .unwrap();
    let barrier = Arc::new(std::sync::Barrier::new(8));
    let threads: Vec<_> = (0..8)
        .map(|index| {
            let access = access.clone();
            let barrier = barrier.clone();
            let mut document = document.clone();
            document.version = 2;
            document.reason = format!("candidate {index}");
            std::thread::spawn(move || {
                barrier.wait();
                access.replace_policy(1, document)
            })
        })
        .collect();
    let outcomes: Vec<_> = threads.into_iter().map(|t| t.join().unwrap()).collect();
    assert_eq!(outcomes.iter().filter(|r| r.is_ok()).count(), 1);
    let mut revised = document.clone();
    revised.version = 3;
    let path = issuer.directory.path().join("policy.json");
    std::fs::write(&path, serde_json::to_vec(&revised).unwrap()).unwrap();
    let (stop, rx) = tokio::sync::watch::channel(false);
    let watcher = tokio::spawn(
        access
            .clone()
            .watch_policy(path.to_str().unwrap().into(), rx),
    );
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while access.policy_version() != Some(3) {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    std::fs::remove_file(&path).unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while access
            .authorize(
                &context,
                Action::ReferenceRead,
                &[DataScope::Reference],
                &[],
            )
            .is_ok()
        {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        access.authorize(&context, Action::ReferenceRead, &[], &[]),
        Err(AccessError::Unavailable)
    );
    std::fs::write(&path, serde_json::to_vec(&revised).unwrap()).unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while access
            .authorize(
                &context,
                Action::ReferenceRead,
                &[DataScope::Reference],
                &[],
            )
            .is_err()
        {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    std::fs::write(&path, r#"{"schema_version":1,"schema_version":1}"#).unwrap();
    assert_eq!(
        AccessControl::read_policy(path.to_str().unwrap())
            .await
            .unwrap_err(),
        AccessError::InvalidPolicy
    );
    stop.send(true).unwrap();
    watcher.await.unwrap();
    let mut bad = document.clone();
    bad.grants.push(bad.grants[0].clone());
    assert_eq!(bad.validate(), Err(AccessError::InvalidPolicy));
    let mut bad = document;
    bad.grants[0]
        .resources
        .insert(ResourceKind::Book, vec!["*".into(), "BOOK-A".into()]);
    assert_eq!(bad.validate(), Err(AccessError::InvalidPolicy));
    // Price verification is independent of the desk, so no identity is in both.
    let mut bad = policy();
    bad.grants[0].roles = vec![Role::Trader, Role::Controller];
    assert_eq!(bad.validate(), Err(AccessError::InvalidPolicy));
    // One session's topics cover every instrument a runtime values, every book the limit
    // monitor watches and as many books' requests for quote, and that is both the default
    // and the most a grant may set.
    assert_eq!(MAX_SESSION_TOPICS, 4096 + 64 + 64 + 64);
    assert_eq!(Quotas::default().subscriptions, MAX_SESSION_TOPICS);
    let mut full = policy();
    full.grants[0].quotas.subscriptions = MAX_SESSION_TOPICS;
    assert_eq!(full.validate(), Ok(()));
    full.grants[0].quotas.subscriptions = MAX_SESSION_TOPICS + 1;
    assert_eq!(full.validate(), Err(AccessError::InvalidPolicy));
    issuer.finish().await;
}

#[tokio::test]
async fn bootstrap_curve_label_is_not_a_scoped_curve() {
    let issuer = IssuerFixture::start().await;
    let mut document = policy();
    for grant in &mut document.grants {
        grant
            .resources
            .insert(ResourceKind::Curve, vec!["CURVE-A".into()]);
    }
    let access = AccessControl::new(issuer.verifier.clone(), document).unwrap();
    let s = support::setup().await;
    let engine = support::make_engine(
        &s,
        support::archive(&s),
        s.plan.clone(),
        s.store.clone(),
        convex_engine::RuntimeInput::Captured,
    );
    let router = convex_server::routes::create_router_with_access(engine, true, access);
    let payload = json!({"curve_id":"UNGRANTED-LABEL","reference_date":"2026-01-02","instruments":[
        {"type":"Deposit","tenor":0.5,"quote":0.04},
        {"type":"Swap","tenor":2.0,"quote":0.041}]});
    let (status, _, body) = request(
        router.clone(),
        "POST",
        "/api/v1/curves/bootstrap",
        Some(HUMAN_TOKEN),
        Some(payload),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["curve_id"], "UNGRANTED-LABEL");
    let read = request(
        router,
        "GET",
        "/api/v1/curves/UNGRANTED-LABEL",
        Some(HUMAN_TOKEN),
        None,
    )
    .await;
    assert_eq!(read.0, StatusCode::FORBIDDEN, "a stored curve stays scoped");
}

#[tokio::test]
async fn metrics_need_the_operator_role_and_the_operations_grant() {
    use http_body_util::BodyExt;
    let issuer = IssuerFixture::start().await;
    let access = AccessControl::new(issuer.verifier.clone(), policy()).unwrap();
    let s = support::setup().await;
    let engine = support::make_engine(
        &s,
        support::archive(&s),
        s.plan.clone(),
        s.store.clone(),
        convex_engine::RuntimeInput::Captured,
    );
    assert!(convex_server::telemetry::install().is_some());
    // A refused request-time context still records its timing.
    assert!(engine
        .request_context(
            None,
            convex_engine::RequestCutoff::stored_at(support::time(0))
        )
        .await
        .is_err());
    let router = convex_server::routes::create_router_with_access(engine, true, access);
    for (token, expected) in [
        (None, StatusCode::UNAUTHORIZED),
        (Some(SERVICE_TOKEN), StatusCode::FORBIDDEN),
    ] {
        let (status, _, body) = request(router.clone(), "GET", "/metrics", token, None).await;
        assert_eq!(status, expected, "{token:?} {body}");
    }
    let response = router
        .oneshot(
            Request::builder()
                .uri("/metrics")
                .header("authorization", format!("Bearer {HUMAN_TOKEN}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers()["content-type"],
        "text/plain; version=0.0.4; charset=utf-8"
    );
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let body = String::from_utf8(bytes.to_vec()).unwrap();
    assert!(
        body.contains("# TYPE convex_request_context_seconds histogram")
            && body.contains("convex_request_context_seconds_bucket{le="),
        "{body}"
    );
}

#[tokio::test]
async fn live_quote_ingress_needs_writer_market_and_each_event_scope() {
    let issuer = IssuerFixture::start().await;
    let mut document = policy();
    document.grants[0]
        .resources
        .insert(ResourceKind::Source, vec!["feed-a".into()]);
    let access = AccessControl::new(issuer.verifier.clone(), document).unwrap();
    let s = support::setup().await;
    let engine = support::make_engine(
        &s,
        support::archive(&s),
        s.plan.clone(),
        s.store.clone(),
        convex_engine::RuntimeInput::Captured,
    );
    let router = convex_server::routes::create_router_with_access(engine, true, access);
    let stamp = chrono::Utc::now().timestamp_millis();
    let event = support::fixture::event(1, stamp, 0, "99.25");
    let batch =
        |event: &convex_engine::ports::quote_event::QuoteEvent| Some(json!({ "events": [event] }));
    // Admitted: the router has no live runtime, so the handler itself answers 503.
    let (status, _, body) = request(
        router.clone(),
        "POST",
        "/api/v1/market/quotes",
        Some(HUMAN_TOKEN),
        batch(&event),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(body["error"], "this server has no live runtime");
    let mut other_source = event.clone();
    other_source.key.source = "feed-b".into();
    let mut other_instrument = event.clone();
    other_instrument.key.instrument_id = convex_core::ids::InstrumentId::new("BOND-002");
    for (token, event) in [
        (HUMAN_TOKEN, &other_source),
        (HUMAN_TOKEN, &other_instrument),
        (SERVICE_TOKEN, &event),
    ] {
        let (status, _, body) = request(
            router.clone(),
            "POST",
            "/api/v1/market/quotes",
            Some(token),
            batch(event),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    }
}

/// A schema 2 image of a key's mid from one source, a second old.
fn observation(market_data_key: &str, source: &str) -> serde_json::Value {
    json!({
        "schema_version": 2,
        "key": {"market_data_key": market_data_key, "source": source},
        "binding_version": 1, "session": "A", "sequence": 1,
        "source_time_ms": chrono::Utc::now().timestamp_millis() - 1_000,
        "receive_time_ms": 0, "quality": "live", "entitled": true,
        "entitlement_tags": [], "evidence_reference": null,
        "event": {"kind": "image", "fields": [{"field": "mid", "update": {"action": "set",
            "value": {"value": "0.0341", "unit": "decimal_rate"}}}]}
    })
}

#[tokio::test]
async fn observations_need_the_writer_market_and_each_key_and_source_scope() {
    let issuer = IssuerFixture::start().await;
    let mut document = policy();
    document.grants[0]
        .resources
        .insert(ResourceKind::Source, vec!["rates-feed".into()]);
    document.grants[0]
        .resources
        .insert(ResourceKind::Observable, vec!["ois:USD.SOFR:5Y".into()]);
    let access = AccessControl::new(issuer.verifier.clone(), document).unwrap();
    let s = support::setup().await;
    let engine = support::make_engine(
        &s,
        support::archive(&s),
        s.plan.clone(),
        s.store.clone(),
        convex_engine::RuntimeInput::Captured,
    );
    let router = convex_server::routes::create_router_with_access(engine, true, access);
    let event = |key: &str, source: &str| json!({"events": [observation(key, source)]});
    // Admitted by access: the handler finds no definition of the key.
    let (status, _, body) = request(
        router.clone(),
        "POST",
        "/api/v1/market/observations",
        Some(HUMAN_TOKEN),
        Some(event("ois:USD.SOFR:5Y", "rates-feed")),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["rows"][0]["code"], "UNKNOWN_KEY", "{body}");
    for (token, body) in [
        (HUMAN_TOKEN, event("ois:USD.SOFR:7Y", "rates-feed")),
        (HUMAN_TOKEN, event("ois:USD.SOFR:5Y", "other-feed")),
        (SERVICE_TOKEN, event("ois:USD.SOFR:5Y", "rates-feed")),
    ] {
        let (status, _, body) = request(
            router.clone(),
            "POST",
            "/api/v1/market/observations",
            Some(token),
            Some(body),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    }
    // A read is scoped by the key it names, and the source when it names one.
    for (uri, expected) in [
        ("?market_data_key=ois:USD.SOFR:5Y", StatusCode::OK),
        (
            "?market_data_key=ois:USD.SOFR:5Y&source=rates-feed",
            StatusCode::OK,
        ),
        ("?market_data_key=ois:USD.SOFR:7Y", StatusCode::FORBIDDEN),
        (
            "?market_data_key=ois:USD.SOFR:5Y&source=other-feed",
            StatusCode::FORBIDDEN,
        ),
        ("", StatusCode::FORBIDDEN),
    ] {
        let (status, _, body) = request(
            router.clone(),
            "GET",
            &format!("/api/v1/market/observations{uri}"),
            Some(HUMAN_TOKEN),
            None,
        )
        .await;
        assert_eq!(status, expected, "{uri}: {body}");
    }
}

/// A market data set's writer needs a grant for each source in its fallback chains.
#[tokio::test]
async fn a_sets_writer_needs_each_source_in_its_fallback_chains() {
    let issuer = IssuerFixture::start().await;
    let mut document = policy();
    let writer = &mut document.grants[1];
    writer.roles.push(Role::ReferenceWriter);
    // A master commit is scoped to every instrument.
    writer
        .resources
        .insert(ResourceKind::Instrument, vec!["*".into()]);
    // A definition's provenance names its source too.
    writer.resources.insert(
        ResourceKind::Source,
        vec!["rates-feed".into(), "fixture".into()],
    );
    let router = captured_router(&issuer, document).await;
    let set = |key: &str, sources: &[&str]| {
        json!({"idempotency_key": key, "changes": [], "master_changes": [
            {"expected_version": null, "definition": {"kind": "market_data_set", "definition": {
                "set_id": "DESK", "purpose": "desk_close", "cutoff_utc_seconds": 0,
                "observations": [{"curve_group_id": "USD-GOV", "fallback":
                    {"sources": sources, "when_exhausted": "leave_missing"}}],
                "effective": {"from": "2026-01-01T00:00:00Z", "until": null},
                "provenance": {"source": "fixture", "evidence_reference": "access-test"},
            }}},
        ]})
    };
    // Admitted by access: the commit finds no such curve group.
    for (key, sources, expected) in [
        ("granted", &["rates-feed"][..], StatusCode::BAD_REQUEST),
        (
            "ungranted",
            &["rates-feed", "other-feed"],
            StatusCode::FORBIDDEN,
        ),
    ] {
        let (status, _, body) = request(
            router.clone(),
            "POST",
            "/api/v1/reference/transactions",
            Some(SERVICE_TOKEN),
            Some(set(key, sources)),
        )
        .await;
        assert_eq!(status, expected, "{key}: {body}");
    }
}

/// A read of observations is scoped by the key its query names, the source when it names
/// one, and each source its reply holds. A key's `/` and `_` are identity bytes.
#[tokio::test]
async fn an_observation_read_needs_a_grant_for_each_source_it_returns() {
    const KEY: &str = "curve_value:D.OIS/zero_rate:t5";
    let issuer = IssuerFixture::start().await;
    let mut document = policy();
    let [reader, writer] = &mut document.grants[..] else {
        panic!("the fixture has a human and a service grant");
    };
    reader
        .resources
        .insert(ResourceKind::Source, vec!["rates-feed".into()]);
    reader
        .resources
        .insert(ResourceKind::Observable, vec![KEY.into()]);
    // A master commit is scoped to every instrument.
    writer.roles.push(Role::ReferenceWriter);
    writer
        .resources
        .insert(ResourceKind::Instrument, vec!["*".into()]);
    writer
        .resources
        .insert(ResourceKind::Observable, vec!["*".into()]);
    let access = AccessControl::new(issuer.verifier.clone(), document).unwrap();
    let s = support::setup().await;
    let engine = support::make_engine(
        &s,
        support::archive(&s),
        s.plan.clone(),
        s.store.clone(),
        convex_engine::RuntimeInput::Captured,
    );
    let router = convex_server::routes::create_router_with_access(engine, true, access);

    let effective = json!({"from": "2026-01-01T00:00:00Z", "until": null});
    let provenance = json!({"source": "fixture", "evidence_reference": "access-test"});
    let create = |kind: &str, definition: serde_json::Value| json!({"expected_version": null, "definition": {"kind": kind, "definition": definition}});
    let binding = |source: &str| {
        create(
            "source_binding",
            json!({
            "market_data_key": KEY, "source": source,
            "external": {"kind": "provider", "namespace": source, "value": "D.OIS-5"},
            "fields": {"mid": "value"}, "scale": "1",
            "effective": effective, "provenance": provenance}),
        )
    };
    let command = json!({
    "idempotency_key": "observation-read-scope", "changes": [],
    "master_changes": [
        create("observable", json!({
            "market_data_key": KEY,
            "kind": {"kind": "curve_value", "curve_id": "D.OIS", "measure": "zero_rate"},
            "schedule": {"kind": "model_time", "years": "5"},
            "unit": "decimal_rate", "sides": "mid",
            "effective": effective, "provenance": provenance})),
        binding("rates-feed"),
        binding("other-feed"),
    ]});
    let (status, _, body) = request(
        router.clone(),
        "POST",
        "/api/v1/reference/transactions",
        Some(SERVICE_TOKEN),
        Some(command),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let images =
        json!({"events": [observation(KEY, "rates-feed"), observation(KEY, "other-feed")]});
    let (status, _, body) = request(
        router.clone(),
        "POST",
        "/api/v1/market/observations",
        Some(SERVICE_TOKEN),
        Some(images),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");

    // `None`: refused, since the reply would hold a source the grant does not cover.
    for (token, source, returned) in [
        (HUMAN_TOKEN, "&source=rates-feed", Some(&["rates-feed"][..])),
        (HUMAN_TOKEN, "", None),
        (SERVICE_TOKEN, "", Some(&["other-feed", "rates-feed"][..])),
    ] {
        let query = format!("market_data_key={KEY}{source}");
        let (status, _, body) = request(
            router.clone(),
            "GET",
            &format!("/api/v1/market/observations?{query}"),
            Some(token),
            None,
        )
        .await;
        let Some(returned) = returned else {
            assert_eq!(status, StatusCode::FORBIDDEN, "{query}: {body}");
            continue;
        };
        assert_eq!(status, StatusCode::OK, "{query}: {body}");
        let sources: Vec<_> = body["observations"]
            .as_array()
            .unwrap()
            .iter()
            .map(|o| o["watermark"]["key"]["source"].as_str().unwrap())
            .collect();
        assert_eq!(sources, returned, "{query}: {body}");
    }
    // A repeated key never reads. Access checks the last one, so an ungranted last key is
    // refused there; the handler refuses the repeat itself.
    let other = "curve_value:D.OIS/zero_rate:t7";
    for (query, expected) in [
        (
            format!("market_data_key={KEY}&market_data_key={other}"),
            StatusCode::FORBIDDEN,
        ),
        (
            format!("market_data_key={other}&market_data_key={KEY}"),
            StatusCode::BAD_REQUEST,
        ),
    ] {
        let (status, _, body) = request(
            router.clone(),
            "GET",
            &format!("/api/v1/market/observations?{query}&source=rates-feed"),
            Some(HUMAN_TOKEN),
            None,
        )
        .await;
        assert_eq!(status, expected, "{query}: {body}");
    }
}

/// A router under `document`, over a captured runtime.
async fn captured_router(issuer: &IssuerFixture, document: PolicyDocument) -> axum::Router {
    let access = AccessControl::new(issuer.verifier.clone(), document).unwrap();
    let s = support::setup().await;
    let engine = support::make_engine(
        &s,
        support::archive(&s),
        s.plan.clone(),
        s.store.clone(),
        convex_engine::RuntimeInput::Captured,
    );
    convex_server::routes::create_router_with_access(engine, true, access)
}

#[tokio::test]
async fn desk_levels_need_the_trader_market_and_each_bond_and_source_scope() {
    let issuer = IssuerFixture::start().await;
    let router = |document| captured_router(&issuer, document);
    let mut document = policy();
    document.grants[0]
        .resources
        .insert(ResourceKind::Source, vec!["desk".into()]);
    // A reference writer marks no level: the trader does.
    let writer = router(document.clone()).await;
    document.grants[0].roles.push(Role::Trader);
    let scoped = router(document).await;
    let marks = |source: &str, instrument_id: &str| {
        Some(json!({"source": source,
            "levels": [{"instrument_id": instrument_id, "field": "mid_spread", "level": "125"}]}))
    };
    // Admitted: the router has no live runtime, so the handler itself answers 503.
    let (status, _, body) = request(
        scoped.clone(),
        "POST",
        "/api/v1/market/levels",
        Some(HUMAN_TOKEN),
        marks("desk", "BOND-001"),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(body["error"], "this server takes no desk levels");
    let (status, _, body) = request(
        writer,
        "POST",
        "/api/v1/market/levels",
        Some(HUMAN_TOKEN),
        marks("desk", "BOND-001"),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    // Another source, an ungranted bond, or a reader without the trader role.
    for (token, body) in [
        (HUMAN_TOKEN, marks("feed-b", "BOND-001")),
        (HUMAN_TOKEN, marks("desk", "BOND-002")),
        (SERVICE_TOKEN, marks("desk", "BOND-001")),
    ] {
        let (status, _, reply) = request(
            scoped.clone(),
            "POST",
            "/api/v1/market/levels",
            Some(token),
            body,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{reply}");
    }
    // Reading every mark back lists every desk bond, so it needs the wildcards.
    let (status, _, body) = request(
        scoped,
        "GET",
        "/api/v1/market/levels",
        Some(HUMAN_TOKEN),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let mut wildcard = policy();
    wildcard.grants[0]
        .resources
        .insert(ResourceKind::Instrument, vec!["*".into()]);
    let (status, _, body) = request(
        router(wildcard).await,
        "GET",
        "/api/v1/market/levels",
        Some(HUMAN_TOKEN),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    issuer.finish().await;
}

#[tokio::test]
async fn a_frozen_set_is_read_with_whole_grants_on_what_it_holds() {
    let issuer = IssuerFixture::start().await;
    let set = "set_id=DESK&business_date=2025-06-02";
    let index_levels =
        format!("/api/v1/market/sets/index-levels?{set}&curve_group_id=USD-CPI&curve_id=I.CPI");
    let paths = [format!("/api/v1/market/sets?{set}"), index_levels];
    let mut document = policy();
    for kind in [ResourceKind::Instrument, ResourceKind::Observable] {
        document.grants[0].resources.insert(kind, vec!["*".into()]);
    }
    // Admitted: there is no such set, so the handler itself answers 404.
    for (source, expected) in [
        ("*", StatusCode::NOT_FOUND),
        ("desk", StatusCode::FORBIDDEN),
    ] {
        let resources = &mut document.grants[0].resources;
        resources.insert(ResourceKind::Source, vec![source.into()]);
        for path in &paths {
            let router = captured_router(&issuer, document.clone()).await;
            let (status, _, body) = request(router, "GET", path, Some(HUMAN_TOKEN), None).await;
            assert_eq!(status, expected, "{source} {path}: {body}");
        }
    }
    issuer.finish().await;
}

#[tokio::test]
async fn live_curves_are_read_and_tried_with_whole_grants_and_not_the_operators_role() {
    let issuer = IssuerFixture::start().await;
    let whole = [
        ResourceKind::Curve,
        ResourceKind::Observable,
        ResourceKind::Source,
    ];
    let mut document = policy();
    document.grants[0].roles = vec![Role::Reader];
    document.grants[0].data = vec![DataScope::Market];
    document.grants[0].resources = whole.map(|kind| (kind, vec!["*".into()])).into();
    let expires_at = (chrono::Utc::now() + chrono::Duration::hours(1))
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let tried = json!({
        "set_id": "DESK", "target": {"kind": "curve_shift", "curve_id": "ONE"},
        "value": {"value": "10", "unit": "spread_basis_points"},
        "reason": "price_verification", "expires_at": expires_at,
    });
    let read = async |document: PolicyDocument| {
        let router = captured_router(&issuer, document).await;
        let path = "/api/v1/runtime/curves";
        let token = Some(HUMAN_TOKEN);
        let (status, _, body) = request(router.clone(), "GET", path, token, None).await;
        let path = "/api/v1/market/overrides/trial";
        let (trial_status, _, trial) =
            request(router, "POST", path, token, Some(tried.clone())).await;
        assert_eq!(trial_status, status, "{trial}");
        (status, body, trial)
    };
    // A captured runtime builds no curve.
    let (status, body, trial) = read(document.clone()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body["set_id"].is_null(), "{body}");
    assert_eq!(body["groups"], json!([]));
    assert_eq!(trial["groups"], json!([]));
    assert!(trial["broken_group"].is_null(), "{trial}");

    let partial = whole.map(|kind| {
        let mut document = document.clone();
        let named = document.grants[0].resources.get_mut(&kind).unwrap();
        *named = vec!["ONE".into()];
        (format!("one {kind:?}"), document)
    });
    let mut operator = document.clone();
    operator.grants[0].roles = vec![Role::Operator];
    operator.grants[0].data = vec![DataScope::Operations, DataScope::Market];
    let mut results_only = document.clone();
    results_only.grants[0].data = vec![DataScope::Results];
    let others = [
        ("the operator".to_owned(), operator),
        ("no market data".to_owned(), results_only),
    ];
    for (grant, document) in partial.into_iter().chain(others) {
        let (status, body, _) = read(document).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{grant}: {body}");
    }
    issuer.finish().await;
}

#[tokio::test]
async fn rfqs_need_the_source_role_to_send_and_the_trader_role_to_answer() {
    let issuer = IssuerFixture::start().await;
    let router = |document| captured_router(&issuer, document);
    let batch = |book_id: &str| {
        Some(json!({"rfqs": [{
            "source_id": "venue-sim", "rfq_id": "RFQ-1", "client_id": "CLIENT-17",
            "client_tier": "2", "instrument_id": "BOND-001", "side": "buy",
            "face": "1000000", "settlement_date": "2026-11-25", "book_id": book_id,
            "deadline": "2099-01-01T00:00:00Z",
        }]}))
    };
    let key = "0".repeat(64);
    let quote = Some(json!({"clean_price": "99.5"}));
    let outcome = Some(json!({"outcome": "done"}));
    // Without the source's role a grant sends nothing, and without the trader's it answers
    // nothing; the reader reads.
    let plain = router(policy()).await;
    for (method, path, body) in [
        ("POST", "/api/v1/rfqs".to_owned(), batch("BOOK-A")),
        (
            "POST",
            format!("/api/v1/rfqs/{key}/outcome"),
            outcome.clone(),
        ),
        ("POST", format!("/api/v1/rfqs/{key}/quote"), quote.clone()),
        ("POST", format!("/api/v1/rfqs/{key}/pass"), None),
    ] {
        let (status, _, reply) =
            request(plain.clone(), method, &path, Some(HUMAN_TOKEN), body).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{path}: {reply}");
    }
    // The router composes no desk, so an admitted request is answered 503.
    for path in ["/api/v1/rfqs".to_owned(), format!("/api/v1/rfqs/{key}")] {
        let (status, _, reply) =
            request(plain.clone(), "GET", &path, Some(HUMAN_TOKEN), None).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{path}: {reply}");
    }
    let mut document = policy();
    document.grants[0].roles = vec![Role::RfqSource, Role::Trader];
    let both = router(document).await;
    for (method, path, body) in [
        ("POST", "/api/v1/rfqs".to_owned(), batch("BOOK-A")),
        ("POST", format!("/api/v1/rfqs/{key}/outcome"), outcome),
        ("POST", format!("/api/v1/rfqs/{key}/quote"), quote),
        ("POST", format!("/api/v1/rfqs/{key}/pass"), None),
    ] {
        let (status, _, reply) =
            request(both.clone(), method, &path, Some(HUMAN_TOKEN), body).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{path}: {reply}");
    }
    // Each request's book is the handler's to check, so a batch naming an ungranted book
    // is admitted here and answered by the handler (503: no desk).
    let (status, _, reply) = request(
        both,
        "POST",
        "/api/v1/rfqs",
        Some(HUMAN_TOKEN),
        batch("BOOK-B"),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{reply}");
    issuer.finish().await;
}

#[tokio::test]
async fn configuration_writes_need_the_operator_role_and_the_configuration_grant() {
    let issuer = IssuerFixture::start().await;
    let access = AccessControl::new(issuer.verifier.clone(), policy()).unwrap();
    let s = support::setup().await;
    let engine = support::make_engine(
        &s,
        support::archive(&s),
        s.plan.clone(),
        s.store.clone(),
        convex_engine::RuntimeInput::Captured,
    );
    let router = convex_server::routes::create_router_with_access(engine, true, access);
    let body = Some(json!({"reason": "Fictional access check"}));
    // The reader-only service identity can neither inspect nor change configuration.
    for (method, path) in [
        ("POST", "/api/v1/configuration/CONFIG-RESTORE/stage"),
        ("POST", "/api/v1/configuration/CONFIG-RESTORE/activate"),
        ("POST", "/api/v1/configuration/CONFIG-RESTORE/rollback"),
        ("POST", "/api/v1/configuration/validate"),
        (
            "GET",
            "/api/v1/configuration/CONFIG-RESTORE/history?offset=0&limit=10",
        ),
        (
            "GET",
            "/api/v1/configuration/CONFIG-RESTORE/diff?from=1&to=2",
        ),
        ("POST", "/api/v1/reference/import"),
    ] {
        let payload = (method == "POST").then(|| body.clone()).flatten();
        let (status, _, _) =
            request(router.clone(), method, path, Some(SERVICE_TOKEN), payload).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method} {path}");
    }
    // The operator is refused a configuration it holds no grant for.
    let (status, _, _) = request(
        router.clone(),
        "POST",
        "/api/v1/configuration/OTHER-CONFIG/stage",
        Some(HUMAN_TOKEN),
        body.clone(),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    // Admitted, the handler answers: the body is not a staging request.
    let (status, _, refused) = request(
        router.clone(),
        "POST",
        "/api/v1/configuration/CONFIG-RESTORE/stage",
        Some(HUMAN_TOKEN),
        body,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    assert_eq!(refused["error"]["code"], "CONFIGURATION_INVALID");
    // This composition has no configuration use cases.
    let (status, _, unavailable) = request(
        router.clone(),
        "GET",
        "/api/v1/configuration/CONFIG-RESTORE/history?offset=0&limit=10",
        Some(HUMAN_TOKEN),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{unavailable}");
    // Listing every master resource of a kind needs an instrument wildcard grant.
    let (status, _, _) = request(
        router,
        "GET",
        "/api/v1/reference/masters/calendar",
        Some(HUMAN_TOKEN),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn the_largest_curve_definition_commits_and_lists_under_its_grants() {
    let issuer = IssuerFixture::start().await;
    let mut document = policy();
    let writer = &mut document.grants[1];
    writer.roles.push(Role::ReferenceWriter);
    for kind in [
        ResourceKind::Instrument,
        ResourceKind::Observable,
        ResourceKind::Curve,
    ] {
        writer.resources.insert(kind, vec!["*".into()]);
    }
    let access = AccessControl::new(issuer.verifier.clone(), document).unwrap();
    let s = support::setup().await;
    let engine = support::make_engine(
        &s,
        support::archive(&s),
        s.plan.clone(),
        s.store.clone(),
        convex_engine::RuntimeInput::Captured,
    );
    let router = convex_server::routes::create_router_with_access(engine, true, access);
    let effective = json!({"from": "2026-01-01T00:00:00Z", "until": null});
    let provenance = json!({"source": "fixture", "evidence_reference": "access-test"});
    let create = |kind: &str, definition: serde_json::Value| json!({"expected_version": null, "definition": {"kind": kind, "definition": definition}});
    // Eighths of a year, within the 150-year model horizon.
    let years: Vec<String> = (0..1_024)
        .map(|n: u32| {
            let eighth = ["", ".125", ".25", ".375", ".5", ".625", ".75", ".875"][n as usize % 8];
            format!("{}{eighth}", n / 8)
        })
        .collect();
    let key = |years: &str| format!("curve_value:D.WIDE/zero_rate:t{years}");
    let post = |command: serde_json::Value| {
        let router = router.clone();
        async move {
            request(
                router,
                "POST",
                "/api/v1/reference/transactions",
                Some(SERVICE_TOKEN),
                Some(command),
            )
            .await
        }
    };
    for (batch, chunk) in years.chunks(256).enumerate() {
        let changes: Vec<_> = chunk
            .iter()
            .map(|years| {
                create(
                    "observable",
                    json!({
                    "market_data_key": key(years),
                    "kind": {"kind": "curve_value", "curve_id": "D.WIDE", "measure": "zero_rate"},
                    "schedule": {"kind": "model_time", "years": years},
                    "unit": "decimal_rate", "sides": "mid",
                    "effective": effective, "provenance": provenance}),
                )
            })
            .collect();
        let (status, _, body) = post(json!({"idempotency_key": format!("wide-keys-{batch}"),
            "changes": [], "master_changes": changes}))
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    let nodes: Vec<_> = years
        .iter()
        .enumerate()
        .map(|(n, years)| {
            json!({"label": format!("N{n}"), "market_data_key": key(years),
            "side": "mid", "date_rule": {"kind": "model_time"}, "required": true})
        })
        .collect();
    let definition = create(
        "curve_definition",
        json!({
        "curve_id": "D.WIDE", "currency": "USD",
        "construction": {"role": {"kind": "Discount", "collateral_currency": "USD"},
            "time_basis": "Act365Fixed", "representation": {"ZeroRates": {"compounding": "Continuous"}},
            "interpolation": "Linear", "extrapolation": "None", "calibration": "Direct"},
        "form": {"kind": "nodes"}, "nodes": nodes, "depends_on": [],
        "effective": effective, "provenance": provenance}),
    );
    let (status, _, body) = post(json!({"idempotency_key": "wide-curve", "changes": [],
        "master_changes": [definition]}))
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, _, body) = request(
        router.clone(),
        "GET",
        "/api/v1/reference/masters/curve_definition",
        Some(SERVICE_TOKEN),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["items"][0]["definition"]["definition"]["nodes"]
            .as_array()
            .map(Vec::len),
        Some(1_024),
        "{body}"
    );
}
