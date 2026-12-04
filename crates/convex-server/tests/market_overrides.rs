//! Market overrides and their approval over the real router under required access: who may
//! propose, who may approve, and what a policy changes; and who freezes and signs off a
//! market data set. How a Live runtime prices an override is covered with the desk's levels.
#[allow(dead_code)] // This suite uses the issuer and policy subset.
#[path = "support/access_fixture.rs"]
mod fixture;
#[path = "../../convex-engine/tests/support/products.rs"]
mod products;
#[path = "../../convex-engine/tests/support/runtime_setup.rs"]
mod support;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::{Extension, Router};
use convex_core::contracts::{ReferenceDataId, RequestId};
use convex_engine::ports::market_data::QuoteSource;
use convex_engine::ports::market_data_set::MarketDataSetImage;
use convex_engine::ports::quote_event::QuoteField;
use convex_engine::ports::reference_master::MasterChange;
use convex_engine::ports::reference_repository::ReferenceCommand;
use convex_engine::PricingEngineBuilder;
use convex_server::access::*;
use convex_server::desk_levels::DeskLevels;
use convex_server::market::QuoteIngress;
use fixture::*;
use http_body_util::BodyExt;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::Arc;
use tower::ServiceExt;

const BOND: &str = "BOND-001";
const DESK: &str = "desk";
const OVERRIDES: &str = "/api/v1/market/overrides";
const POLICIES: &str = "/api/v1/approval-policies";

struct Server {
    _issuer: IssuerFixture,
    setup: support::Setup,
    router: Router,
    /// A Live runtime's subscription, so the desk's marks are taken.
    _runtime: Box<dyn std::any::Any>,
}

/// One identity per token: the token is the subject's name.
async fn server() -> Server {
    let issuer = IssuerFixture::start().await;
    let trader = vec![Role::Reader, Role::Trader];
    let controller = vec![Role::Reader, Role::Controller];
    let operator = vec![Role::Reader, Role::Operator];
    let mut document = policy();
    document.grants = [
        ("trader-a", IdentityKind::Human, trader.clone()),
        ("trader-b", IdentityKind::Human, trader.clone()),
        ("trading-bot", IdentityKind::Service, trader),
        ("controller-a", IdentityKind::Human, controller.clone()),
        ("controller-b", IdentityKind::Human, controller),
        ("operator-a", IdentityKind::Human, operator.clone()),
        ("operator-b", IdentityKind::Human, operator),
    ]
    .into_iter()
    .map(|(subject, kind, roles)| {
        issuer.change(subject, claims(subject));
        Grant {
            subject: subject.into(),
            kind,
            roles,
            data: vec![DataScope::Market, DataScope::Configuration],
            resources: BTreeMap::from([
                (ResourceKind::Instrument, vec!["*".into()]),
                (ResourceKind::Curve, vec!["*".into()]),
                (ResourceKind::Observable, vec!["*".into()]),
                (ResourceKind::Source, vec!["*".into()]),
                (
                    ResourceKind::Configuration,
                    vec!["approval-policies".into()],
                ),
            ]),
            token_scopes: vec!["convex.api".into()],
            valid_until: now() + 3600,
            quotas: Quotas::default(),
        }
    })
    .collect();
    let access = AccessControl::new(issuer.verifier.clone(), document).unwrap();

    let setup = support::setup().await;
    let set = |id: &str, purpose: &str| -> MasterChange {
        serde_json::from_value(json!({
            "expected_version": null,
            "definition": {"kind": "market_data_set", "definition": {
                "set_id": id, "purpose": purpose, "cutoff_utc_seconds": 0,
                "effective": {"from": "2025-01-01T00:00:00Z", "until": null},
                "provenance": {"source": "fixture", "evidence_reference": "market-overrides"},
            }},
        }))
        .unwrap()
    };
    let rule = products::pricing_rule(BOND, json!({"kind": "yield"}));
    let command = ReferenceCommand {
        idempotency_key: RequestId::new("sets-and-rule").unwrap(),
        changes: vec![],
        master_changes: vec![set("DESK", "desk_close"), set("IPV", "control"), rule],
    };
    let at = support::fixture::time("2025-06-01T00:00:00Z");
    setup.storage.bonds.commit(&command, at).await.unwrap();

    let mut quote = setup.plan.assembly.quotes[0].clone();
    quote.key.source = DESK.into();
    quote.fields = vec![QuoteField::MidYield];
    let desk = DeskLevels::from_plan(
        DESK,
        ReferenceDataId::new("DESK").unwrap(),
        &[quote.clone()],
    );
    let ingress = Arc::new(QuoteIngress::new([quote.key]).with_desk_levels(desk.unwrap()));
    let runtime = ingress.subscribe(&[]).await.unwrap();
    let engine = PricingEngineBuilder::new()
        .with_storage(setup.storage.clone())
        .build()
        .unwrap();
    let router = convex_server::routes::create_router_with_access(Arc::new(engine), false, access)
        .layer(Extension(ingress));
    Server {
        _issuer: issuer,
        setup,
        router,
        _runtime: Box::new(runtime),
    }
}

impl Server {
    /// One request by `subject`, named `key` and replacing `version` when there is one.
    async fn call(
        &self,
        subject: &str,
        (method, path): (&str, &str),
        key: &str,
        version: Option<u64>,
        body: Value,
    ) -> (StatusCode, Value) {
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header("content-type", "application/json")
            .header("authorization", format!("Bearer {subject}"))
            .header("idempotency-key", key);
        if let Some(version) = version {
            request = request.header("if-match", version.to_string());
        }
        let body = Body::from(serde_json::to_vec(&body).unwrap());
        let response = self
            .router
            .clone()
            .oneshot(request.body(body).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    async fn overrides(&self, set_id: &str) -> Value {
        let path = format!("{OVERRIDES}?set_id={set_id}");
        let (status, body) = self
            .call("trader-a", ("GET", &path), "read", None, Value::Null)
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    }
}

fn target(set_id: &str) -> Value {
    json!({"set_id": set_id, "target": {"kind": "bond_level", "instrument_id": BOND}})
}

/// An override of the bond's level in `set_id`: a yield, as its rule quotes it, and a price
/// in the control set.
fn level(set_id: &str, value: &str, lasts: chrono::Duration) -> Value {
    let unit = if set_id == "IPV" {
        "price_per100"
    } else {
        "yield_decimal"
    };
    let mut request = target(set_id);
    request["value"] = json!({"value": value, "unit": unit});
    request["reason"] = json!("stale_source");
    request["expires_at"] =
        json!((chrono::Utc::now() + lasts).to_rfc3339_opts(chrono::SecondsFormat::Micros, true));
    request
}

#[tokio::test]
async fn an_override_needs_a_second_trader() {
    let server = server().await;
    let request = level("DESK", "0.05", chrono::Duration::hours(1));
    let put = ("PUT", OVERRIDES);
    let approve = ("POST", "/api/v1/market/overrides/approve");

    let (status, proposal) = server
        .call("trader-a", put, "propose", None, request.clone())
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{proposal}");
    // A retry answers with the same proposal, and another body under its key is refused.
    let retried = server
        .call("trader-a", put, "propose", None, request.clone())
        .await;
    assert_eq!(retried, (status, proposal));
    let other = level("DESK", "0.06", chrono::Duration::hours(1));
    let (status, body) = server.call("trader-a", put, "propose", None, other).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let held = server.overrides("DESK").await;
    assert_eq!(held["overrides"], json!([]), "{held}");
    assert_eq!(held["proposals"].as_array().unwrap().len(), 1, "{held}");

    // Its proposer, a service and a controller each may not approve it.
    for (subject, code) in [
        ("trader-a", "SELF_APPROVAL"),
        ("trading-bot", "APPROVER_NOT_HUMAN"),
        ("controller-a", "APPROVAL_ROLE"),
    ] {
        let (status, body) = server
            .call(subject, approve, subject, Some(1), target("DESK"))
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{subject}: {body}");
        assert_eq!(body["code"], code, "{subject}");
    }
    let approved = server
        .call("trader-b", approve, "approve", Some(1), target("DESK"))
        .await;
    assert_eq!(approved.0, StatusCode::CREATED, "{}", approved.1);
    let retried = server
        .call("trader-b", approve, "approve", Some(1), target("DESK"))
        .await;
    assert_eq!(retried, approved);
    let held = server.overrides("DESK").await;
    assert_eq!(held["proposals"], json!([]), "{held}");
    let record = &held["overrides"][0]["definition"]["definition"];
    assert_eq!(record["value"]["value"], "0.05", "{held}");
    assert_ne!(record["proposed_by"], record["approved_by"]);
    assert_eq!(record["proposal_version"], 1);
}

#[tokio::test]
async fn a_control_set_is_the_controllers() {
    let server = server().await;
    let request = level("IPV", "98.5", chrono::Duration::hours(1));
    let put = ("PUT", OVERRIDES);
    let (status, body) = server
        .call("trader-a", put, "by-trader", None, request.clone())
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["code"], "APPROVAL_ROLE");
    let (status, body) = server
        .call("controller-a", put, "by-controller", None, request)
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let (status, body) = server
        .call(
            "controller-b",
            ("POST", "/api/v1/market/overrides/withdraw"),
            "withdraw",
            Some(1),
            target("IPV"),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let held = server.overrides("IPV").await;
    assert_eq!(
        (&held["overrides"], &held["proposals"]),
        (&json!([]), &json!([]))
    );
}

/// The desk's marks apply at once until a policy, which two operators agree, says they
/// need a second trader.
#[tokio::test]
async fn a_policy_makes_the_desks_marks_wait_for_a_second_trader() {
    let server = server().await;
    let levels = ("POST", "/api/v1/market/levels");
    let mark = |level: &str| {
        json!({"source": DESK, "levels": [
            {"instrument_id": BOND, "field": "mid_yield", "level": level},
        ]})
    };
    let (status, body) = server
        .call("trader-a", levels, "mark", None, mark("0.05"))
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["accepted"], 1, "{body}");
    assert!(body.get("proposed").is_none());

    let governs = json!({"governed_kind": "market_override", "scope": "desk_marks"});
    let rule = json!({
        "proposer_role": "trader", "approver_role": "trader",
        "needs_second_subject": true, "approver_identity": "human",
        "max_open_seconds": 3600,
    });
    let policy = json!({"governs": governs, "rule": rule});
    let put = ("PUT", POLICIES);
    let (status, body) = server
        .call("operator-a", put, "policy", None, policy.clone())
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    // Another operator's request under the same key is not a retry.
    let (status, body) = server.call("operator-b", put, "policy", None, policy).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let approve = ("POST", "/api/v1/approval-policies/approve");
    let (status, body) = server
        .call("operator-a", approve, "own", Some(1), governs.clone())
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["code"], "SELF_APPROVAL");
    let (status, body) = server
        .call("operator-b", approve, "policy-approved", Some(1), governs)
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    let (status, body) = server
        .call("trader-a", levels, "mark", None, mark("0.06"))
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(
        (&body["accepted"], &body["proposed"]),
        (&json!(0), &json!(1))
    );
    let marked = |held: &Value| held["overrides"][0]["definition"]["definition"]["value"].clone();
    let held = server.overrides("DESK").await;
    assert_eq!(marked(&held)["value"], "0.05", "{held}");
    let approve = ("POST", "/api/v1/market/overrides/approve");
    let (status, body) = server
        .call("trader-a", approve, "own-mark", Some(1), target("DESK"))
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["code"], "SELF_APPROVAL");
    let (status, body) = server
        .call(
            "trader-b",
            approve,
            "mark-approved",
            Some(1),
            target("DESK"),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(marked(&server.overrides("DESK").await)["value"], "0.06");
}

#[tokio::test]
async fn an_override_is_refused_when_it_would_not_apply() {
    let server = server().await;
    let put = ("PUT", OVERRIDES);
    let hour = chrono::Duration::hours(1);
    let mut as_mark = level("DESK", "0.05", hour);
    as_mark["reason"] = json!("desk_mark");
    // The bond's rule quotes a yield, so a price would hide its quote and price nothing.
    let mut as_price = level("DESK", "98.5", hour);
    as_price["value"]["unit"] = json!("price_per100");
    for (key, request) in [
        ("a desk mark", as_mark),
        ("a price", as_price),
        ("a yield out of range", level("DESK", "98.5", hour)),
        (
            "expired",
            level("DESK", "0.05", -chrono::Duration::hours(1)),
        ),
        (
            "too long",
            level("DESK", "0.05", chrono::Duration::days(31)),
        ),
    ] {
        let (status, body) = server
            .call("trader-a", put, &key.replace(' ', "-"), None, request)
            .await;
        assert!(status.is_client_error(), "{key}: {status} {body}");
    }
    let (status, body) = server
        .call(
            "trader-a",
            put,
            "no-set",
            None,
            level("NOWHERE", "0.05", chrono::Duration::hours(1)),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
}

/// An override set before its bond's rule changed can be ended, though not extended.
#[tokio::test]
async fn an_override_can_be_ended_after_its_bonds_rule_changes() {
    let server = server().await;
    let put = ("PUT", OVERRIDES);
    let approve = ("POST", "/api/v1/market/overrides/approve");
    let lasting = |minutes| level("DESK", "0.05", chrono::Duration::minutes(minutes));
    let (status, body) = server.call("trader-a", put, "set", None, lasting(60)).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let (status, body) = server
        .call("trader-b", approve, "approve", Some(1), target("DESK"))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    let mut rule = products::pricing_rule(BOND, json!({"kind": "price"}));
    rule.expected_version = Some(support::fixture::version(1));
    let command = ReferenceCommand {
        idempotency_key: RequestId::new("quoted-by-price").unwrap(),
        changes: vec![],
        master_changes: vec![rule],
    };
    let at = support::fixture::time("2025-06-02T00:00:00Z");
    let bonds = &server.setup.storage.bonds;
    bonds.commit(&command, at).await.unwrap();

    let (status, body) = server
        .call("trader-a", put, "extend", Some(1), lasting(120))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let (status, body) = server
        .call("trader-a", put, "end", Some(1), lasting(1))
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
}

/// A frozen control set is signed off by a second controller, who is a person.
#[tokio::test]
async fn a_frozen_set_needs_a_second_signature() {
    let server = server().await;
    let storage = &server.setup.storage;
    let no_values = MarketDataSetImage::default();
    let image = storage.market_data_sets.save_image(&no_values);
    let image_id = image.await.unwrap();
    let close: MasterChange = serde_json::from_value(json!({
        "expected_version": null,
        "definition": {"kind": "dated_market_data_set", "definition": {
            "set_id": "DESK", "business_date": "2025-06-02", "image_id": image_id,
            "frozen_at": "2025-06-02T21:00:00Z",
            "effective": {"from": "2025-06-02T21:00:00Z", "until": null},
            "provenance": {"source": "fixture", "evidence_reference": "market-overrides"},
        }},
    }))
    .unwrap();
    let command = ReferenceCommand {
        idempotency_key: RequestId::new("desk-close").unwrap(),
        changes: vec![],
        master_changes: vec![close],
    };
    let at = support::fixture::time("2025-06-02T21:00:00Z");
    storage.bonds.commit(&command, at).await.unwrap();

    let copied = json!({"set_id": "DESK", "business_date": "2025-06-02", "version": 1});
    let request = json!({"set_id": "IPV", "copy_of": copied});
    let freeze = ("POST", "/api/v1/market/sets/freeze");
    let (status, body) = server
        .call("trader-a", freeze, "by-trader", None, request.clone())
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["code"], "APPROVAL_ROLE");
    let frozen = server
        .call("controller-a", freeze, "freeze", None, request.clone())
        .await;
    assert_eq!(frozen.0, StatusCode::CREATED, "{}", frozen.1);
    let retried = server
        .call("controller-a", freeze, "freeze", None, request.clone())
        .await;
    assert_eq!(retried, frozen);
    // Another controller's request under the same key is not a retry.
    let (status, body) = server
        .call("controller-b", freeze, "freeze", None, request)
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");

    let dated = json!({"set_id": "IPV", "business_date": "2025-06-02"});
    let sign_off = ("POST", "/api/v1/market/sets/sign-off");
    for (subject, code) in [
        ("controller-a", "SELF_APPROVAL"),
        ("trader-a", "APPROVAL_ROLE"),
    ] {
        let (status, body) = server
            .call(subject, sign_off, subject, Some(1), dated.clone())
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{subject}: {body}");
        assert_eq!(body["code"], code, "{subject}");
    }
    let signed = server
        .call("controller-b", sign_off, "sign", Some(1), dated)
        .await;
    assert_eq!(signed.0, StatusCode::OK, "{}", signed.1);
    let held = &signed.1["definition"]["definition"];
    assert_ne!(held["signed_off_by"], held["frozen_by"], "{held}");
}
