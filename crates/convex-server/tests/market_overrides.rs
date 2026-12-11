//! Market overrides and their approval over the real router under required access: who may
//! propose, who may approve, and what a policy changes; and who freezes and signs off a
//! market data set. How a Live runtime prices an override is covered with the desk's levels.
#[path = "support/approval_routes.rs"]
mod approval_routes;
#[allow(dead_code)] // This suite uses the issuer and policy subset.
#[path = "support/access_fixture.rs"]
mod fixture;
#[path = "../../convex-engine/tests/support/products.rs"]
mod products;
#[path = "../../convex-engine/tests/support/runtime_setup.rs"]
mod support;

use axum::http::StatusCode;
use axum::{Extension, Router};
use convex_core::contracts::{ReferenceDataId, RequestId};
use convex_engine::ports::market_data::QuoteSource;
use convex_engine::ports::market_data_set::MarketDataSetImage;
use convex_engine::ports::quote_event::QuoteField;
use convex_engine::ports::reference_master::MasterChange;
use convex_engine::ports::reference_repository::ReferenceCommand;
use convex_engine::PricingEngineBuilder;
use convex_mcp::server::ConvexMcpServer;
use convex_mcp::server_tools::{
    ActiveOverridesParams, OverrideReason, OverrideTarget, OverrideValue, ProposeOverrideParams,
    ServerClient,
};
use convex_server::access::*;
use convex_server::desk_levels::DeskLevels;
use convex_server::market::QuoteIngress;
use fixture::*;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::CallToolRequestParams;
use rmcp::ServiceExt;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::Arc;

const BOND: &str = "BOND-001";
const DESK: &str = "desk";
const OVERRIDES: &str = "/api/v1/market/overrides";
const POLICIES: &str = "/api/v1/approval-policies";

struct Server {
    /// The token issuer under required access; none under local development.
    _issuer: Option<IssuerFixture>,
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
    let resources = BTreeMap::from([
        (ResourceKind::Instrument, vec!["*".into()]),
        (ResourceKind::Curve, vec!["*".into()]),
        (ResourceKind::Observable, vec!["*".into()]),
        (ResourceKind::Source, vec!["*".into()]),
        (
            ResourceKind::Configuration,
            vec!["approval-policies".into()],
        ),
    ]);
    let subjects = vec![
        ("trader-a", IdentityKind::Human, trader.clone()),
        ("trader-b", IdentityKind::Human, trader.clone()),
        ("trading-bot", IdentityKind::Service, trader),
        ("controller-a", IdentityKind::Human, controller.clone()),
        ("controller-b", IdentityKind::Human, controller),
        ("operator-a", IdentityKind::Human, operator.clone()),
        ("operator-b", IdentityKind::Human, operator),
    ];
    let data = [DataScope::Market, DataScope::Configuration];
    document.grants = approval_routes::grants(&issuer, subjects, &data, &resources);
    let access = AccessControl::new(issuer.verifier.clone(), document).unwrap();
    serve(Some(issuer), access).await
}

/// The same server under local development, where requests carry no identity.
async fn local_server() -> Server {
    serve(None, AccessControl::local_development()).await
}

async fn serve(issuer: Option<IssuerFixture>, access: Arc<AccessControl>) -> Server {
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
        approval_routes::call(&self.router, subject, (method, path), key, version, body).await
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

const PROPOSE: &str = "/api/v1/market/overrides/propose";
const APPROVE: &str = "/api/v1/market/overrides/approve";

impl Server {
    /// Make the desk-close set's overrides commit at once for any trader, a service included,
    /// as two operators agree.
    async fn commit_desk_overrides_at_once(&self) {
        let governs =
            json!({"governed_kind": "market_override", "scope": {"purpose": "desk_close"}});
        let rule = json!({
            "proposer_role": "trader", "approver_role": "trader",
            "needs_second_subject": false, "approver_identity": "any",
        });
        let policy = json!({"governs": governs, "rule": rule});
        let (status, body) = self
            .call("operator-a", ("PUT", POLICIES), "one-step", None, policy)
            .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let approve = ("POST", "/api/v1/approval-policies/approve");
        let (status, body) = self
            .call("operator-b", approve, "one-step-approved", Some(1), governs)
            .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }

    /// The version of the one open proposal in `set_id`.
    async fn proposal_version(&self, set_id: &str) -> u64 {
        let held = self.overrides(set_id).await;
        assert_eq!(held["proposals"].as_array().unwrap().len(), 1, "{held}");
        held["proposals"][0]["version"].as_u64().unwrap()
    }

    /// The router served on a loopback socket, for a client that speaks HTTP, until the test
    /// ends.
    async fn listen(&self) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let router = self.router.clone();
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        base
    }
}

/// The route that only proposes opens a proposal under a rule that would commit at once, never
/// in place of an open proposal that could still be approved, and never replays a commit.
#[tokio::test]
async fn the_propose_route_waits_for_a_person_under_any_rule() {
    let server = server().await;
    server.commit_desk_overrides_at_once().await;
    let hour = chrono::Duration::hours(1);
    let propose = ("POST", PROPOSE);

    // Through PUT the service's override commits at once; its key is not replayed as a
    // proposal.
    let first = level("DESK", "0.05", hour);
    let (status, body) = server
        .call(
            "trading-bot",
            ("PUT", OVERRIDES),
            "bot-put",
            None,
            first.clone(),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, body) = server
        .call("trading-bot", propose, "bot-put", None, first)
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");

    // Through the propose route it waits, and a retry answers with the same proposal.
    let second = level("DESK", "0.06", hour);
    let proposed = server
        .call(
            "trading-bot",
            propose,
            "bot-propose",
            Some(1),
            second.clone(),
        )
        .await;
    assert_eq!(proposed.0, StatusCode::ACCEPTED, "{}", proposed.1);
    assert_eq!(proposed.1["definition"]["kind"], "proposal");
    let retried = server
        .call("trading-bot", propose, "bot-propose", Some(1), second)
        .await;
    assert_eq!(retried, proposed);

    // Another proposal for the target waits for it to be decided, and a desk mark is refused.
    let third = level("DESK", "0.07", hour);
    let (status, body) = server
        .call("trader-a", propose, "trader-propose", Some(1), third)
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["code"], "PROPOSAL_OPEN");
    let mut mark = level("DESK", "0.07", hour);
    mark["reason"] = json!("desk_mark");
    let (status, body) = server.call("trader-a", propose, "mark", None, mark).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");

    // A person approves it.
    let version = server.proposal_version("DESK").await;
    let (status, body) = server
        .call(
            "trader-a",
            ("POST", APPROVE),
            "approve",
            Some(version),
            target("DESK"),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let held = server.overrides("DESK").await;
    let record = &held["overrides"][0]["definition"]["definition"];
    assert_eq!(record["value"]["value"], "0.06", "{held}");
    assert_eq!(held["proposals"], json!([]), "{held}");
}

/// An override that has expired is named by no version, and a proposal that has expired no
/// longer stands in the way of the route that only proposes.
#[tokio::test]
async fn an_expired_override_or_proposal_is_replaced_without_naming_it() {
    let server = server().await;
    let brief = chrono::Duration::seconds(2);
    let hour = chrono::Duration::hours(1);
    let put = ("PUT", OVERRIDES);
    let propose = ("POST", PROPOSE);
    let approve = ("POST", APPROVE);
    let (status, body) = server
        .call("trader-a", put, "brief", None, level("DESK", "0.05", brief))
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let (status, body) = server
        .call(
            "trader-b",
            approve,
            "brief-approved",
            Some(1),
            target("DESK"),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, body) = server
        .call(
            "controller-a",
            propose,
            "lapsing",
            None,
            level("IPV", "98.5", brief),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    tokio::time::sleep(std::time::Duration::from_secs(3)).await;

    let held = server.overrides("DESK").await;
    assert_eq!(held["overrides"], json!([]), "{held}");
    let again = level("DESK", "0.06", hour);
    let (status, body) = server
        .call("trader-a", put, "named", Some(1), again.clone())
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["code"], "VERSION_CONFLICT");
    let (status, body) = server.call("trader-a", put, "unnamed", None, again).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let version = server.proposal_version("DESK").await;
    let (status, body) = server
        .call(
            "trader-b",
            approve,
            "unnamed-approved",
            Some(version),
            target("DESK"),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (status, body) = server
        .call(
            "controller-b",
            propose,
            "relaid",
            None,
            level("IPV", "98.6", hour),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let held = server.overrides("IPV").await;
    let proposed = &held["proposals"][0]["definition"]["definition"]["change"]["definition"];
    assert_eq!(proposed["value"]["value"], "98.6", "{held}");
}

/// Under local development requests carry no identity: a change through PUT commits at once,
/// one through the route that only proposes waits, and any caller approves it.
#[tokio::test]
async fn under_local_development_a_proposal_waits_and_any_caller_approves_it() {
    let server = local_server().await;
    let hour = chrono::Duration::hours(1);
    let (status, body) = server
        .call(
            "anyone",
            ("PUT", OVERRIDES),
            "put",
            None,
            level("DESK", "0.05", hour),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, body) = server
        .call(
            "anyone",
            ("POST", PROPOSE),
            "propose",
            Some(1),
            level("DESK", "0.06", hour),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    // A change committed at once leaves the proposal behind what it replaces, so it no
    // longer stands in the way of another.
    let (status, body) = server
        .call(
            "anyone",
            ("PUT", OVERRIDES),
            "put-again",
            Some(1),
            level("DESK", "0.055", hour),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = server
        .call(
            "anyone",
            ("POST", PROPOSE),
            "propose-again",
            Some(2),
            level("DESK", "0.07", hour),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let version = server.proposal_version("DESK").await;
    let (status, body) = server
        .call(
            "anyone",
            ("POST", APPROVE),
            "approve",
            Some(version),
            target("DESK"),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let held = server.overrides("DESK").await;
    let record = &held["overrides"][0]["definition"]["definition"];
    assert_eq!(record["value"]["value"], "0.07", "{held}");
    assert_eq!(record["proposed_by"], record["approved_by"]);
}

/// What an agent does through the MCP server tools as a service holding a trader's roles: it
/// proposes and lists what is open, and only a person's approval applies its proposal.
#[tokio::test]
async fn an_agent_proposes_through_the_mcp_tools_and_a_person_approves() {
    let server = server().await;
    let client = ServerClient::new(&server.listen().await, Some("trading-bot")).unwrap();
    let agent = ConvexMcpServer::with_server_client(client);
    let request = level("DESK", "0.05", chrono::Duration::hours(1));
    let propose = ProposeOverrideParams {
        set_id: "DESK".into(),
        target: OverrideTarget::BondLevel {
            instrument_id: BOND.into(),
        },
        value: OverrideValue {
            value: "0.05".into(),
            unit: "yield_decimal".into(),
        },
        reason: OverrideReason::StaleSource,
        note: "The feed has not updated since the open.".into(),
        expires_at: request["expires_at"].as_str().unwrap().into(),
        replaces_version: None,
        idempotency_key: Some("agent-propose".into()),
    };
    let proposed = agent
        .propose_override(Parameters(propose.clone()))
        .await
        .unwrap()
        .into_typed::<Value>()
        .unwrap();
    assert_eq!(proposed["definition"]["kind"], "proposal", "{proposed}");
    let retried = agent
        .propose_override(Parameters(propose.clone()))
        .await
        .unwrap()
        .into_typed::<Value>()
        .unwrap();
    assert_eq!(retried, proposed);

    // Another proposal for the bond waits for this one, and the refusal names its key.
    let mut another = propose.clone();
    another.idempotency_key = None;
    another.value.value = "0.06".into();
    let refused = agent
        .propose_override(Parameters(another))
        .await
        .unwrap_err();
    let data = refused.data.unwrap();
    assert_eq!(data["code"], "PROPOSAL_OPEN", "{data}");
    assert!(data["idempotency_key"]
        .as_str()
        .unwrap()
        .starts_with("mcp-"));

    let listing = |instrument_id: &str| ActiveOverridesParams {
        set_id: "DESK".into(),
        curve_id: None,
        instrument_id: Some(instrument_id.into()),
        market_data_key: None,
    };
    let open = agent
        .active_overrides(Parameters(listing(BOND)))
        .await
        .unwrap()
        .into_typed::<Value>()
        .unwrap();
    assert_eq!(open["override_count"], 0, "{open}");
    assert_eq!(open["proposal_count"], 1, "{open}");
    assert_eq!(open["proposals"][0], proposed);
    let other = agent
        .active_overrides(Parameters(listing("OTHER")))
        .await
        .unwrap()
        .into_typed::<Value>()
        .unwrap();
    assert_eq!(other["proposal_count"], 0, "{other}");

    // No tool approves, and the server refuses the service its own proposal; a person
    // approves it.
    let approve = ("POST", APPROVE);
    let (status, body) = server
        .call(
            "trading-bot",
            approve,
            "bot-approve",
            Some(1),
            target("DESK"),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["code"], "SELF_APPROVAL");
    let (status, body) = server
        .call("trader-a", approve, "approve", Some(1), target("DESK"))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let applied = agent
        .active_overrides(Parameters(listing(BOND)))
        .await
        .unwrap()
        .into_typed::<Value>()
        .unwrap();
    assert_eq!(applied["override_count"], 1, "{applied}");
    assert_eq!(applied["proposal_count"], 0, "{applied}");
    assert_eq!(applied["overrides"][0]["version"], 1, "{applied}");
}

/// The four server tools are listed, and called, over the protocol only where a server client
/// is configured.
#[tokio::test]
async fn the_mcp_server_lists_and_calls_its_server_tools_over_the_protocol() {
    const SERVER_TOOLS: [&str; 4] = [
        "active_overrides",
        "curve_definition",
        "market_data_set",
        "propose_override",
    ];
    async fn connect(
        agent: ConvexMcpServer,
    ) -> rmcp::service::RunningService<rmcp::RoleClient, ()> {
        let (server_io, client_io) = tokio::io::duplex(1 << 20);
        tokio::spawn(async move { agent.serve(server_io).await.unwrap().waiting().await });
        ().serve(client_io).await.unwrap()
    }
    async fn listed(client: &rmcp::service::RunningService<rmcp::RoleClient, ()>) -> Vec<String> {
        let tools = client.list_all_tools().await.unwrap();
        tools
            .into_iter()
            .map(|tool| tool.name.into_owned())
            .collect()
    }

    let analytics = connect(ConvexMcpServer::new()).await;
    let names = listed(&analytics).await;
    assert!(names.contains(&"price_bond".to_owned()), "{names:?}");
    assert!(SERVER_TOOLS
        .iter()
        .all(|tool| !names.contains(&(*tool).to_owned())));

    let server = server().await;
    let client = ServerClient::new(&server.listen().await, Some("trading-bot")).unwrap();
    let agent = connect(ConvexMcpServer::with_server_client(client)).await;
    let names = listed(&agent).await;
    assert!(SERVER_TOOLS
        .iter()
        .all(|tool| names.contains(&(*tool).to_owned())));
    let arguments = json!({"set_id": "DESK"}).as_object().unwrap().clone();
    let open = agent
        .call_tool(CallToolRequestParams::new("active_overrides").with_arguments(arguments))
        .await
        .unwrap()
        .into_typed::<Value>()
        .unwrap();
    assert_eq!(open["override_count"], 0, "{open}");
    let refused = agent
        .call_tool(
            CallToolRequestParams::new("curve_definition").with_arguments(serde_json::Map::new()),
        )
        .await
        .unwrap_err();
    let rmcp::service::ServiceError::McpError(error) = refused else {
        panic!("{refused:?}");
    };
    assert_eq!(error.code, rmcp::model::ErrorCode::INVALID_PARAMS);
}

/// The MCP tools' override inputs decode as the override route's own types.
#[test]
fn the_mcp_override_inputs_decode_as_the_routes_types() {
    use convex_engine::ports::market_override::{
        OverrideReason as RouteReason, OverrideTarget as RouteTarget,
    };
    use convex_engine::ports::quote_event::QuoteValue;
    fn round_trips<
        Input: serde::Serialize,
        Route: serde::de::DeserializeOwned + serde::Serialize,
    >(
        input: &Input,
    ) {
        let written = serde_json::to_value(input).unwrap();
        let decoded: Route = serde_json::from_value(written.clone()).unwrap();
        assert_eq!(serde_json::to_value(decoded).unwrap(), written);
    }
    for target in [
        OverrideTarget::Observation {
            market_data_key: "ois:USD.SOFR:5Y".into(),
        },
        OverrideTarget::CurveNode {
            curve_id: "D.OIS".into(),
            label: "5Y".into(),
        },
        OverrideTarget::CurveShift {
            curve_id: "D.OIS".into(),
        },
        OverrideTarget::BondLevel {
            instrument_id: BOND.into(),
        },
    ] {
        round_trips::<_, RouteTarget>(&target);
    }
    for reason in [
        OverrideReason::StaleSource,
        OverrideReason::SourceError,
        OverrideReason::Unquoted,
        OverrideReason::PriceVerification,
    ] {
        round_trips::<_, RouteReason>(&reason);
    }
    round_trips::<_, QuoteValue>(&OverrideValue {
        value: "99.875".into(),
        unit: "price_per100".into(),
    });
}
