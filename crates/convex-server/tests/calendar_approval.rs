//! Calendar changes and their approval over the real router under required access: who may
//! propose and approve one, and when the generic reference routes take one directly.
#[path = "support/approval_routes.rs"]
mod approval_routes;
#[allow(dead_code)] // This suite uses the issuer and policy subset.
#[path = "support/access_fixture.rs"]
mod fixture;
#[path = "../../convex-engine/tests/support/runtime_setup.rs"]
mod support;

use axum::http::StatusCode;
use axum::Router;
use convex_core::contracts::RequestId;
use convex_engine::ports::reference_master::MasterChange;
use convex_engine::ports::reference_repository::ReferenceCommand;
use convex_engine::PricingEngineBuilder;
use convex_server::access::*;
use fixture::*;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::Arc;

const CALENDARS: &str = "/api/v1/reference/calendars";
const APPROVE: &str = "/api/v1/reference/calendars/approve";
const WITHDRAW: &str = "/api/v1/reference/calendars/withdraw";
const PROPOSALS: &str = "/api/v1/reference/calendars/proposals";
const TRANSACTIONS: &str = "/api/v1/reference/transactions";
const IMPORT: &str = "/api/v1/reference/import";
const MASTER_IMPORT: &str =
    include_str!("../../convex-ext-file/tests/fixtures/instrument-master.json");

struct Server {
    _issuer: IssuerFixture,
    setup: support::Setup,
    router: Router,
    access: Arc<AccessControl>,
    policy: PolicyDocument,
}

fn writer_roles() -> Vec<Role> {
    vec![Role::Reader, Role::ReferenceWriter]
}

/// One identity per token: the token is the subject's name.
async fn server() -> Server {
    let issuer = IssuerFixture::start().await;
    let writer = writer_roles();
    let operator = vec![Role::Reader, Role::Operator];
    let mut document = policy();
    let subjects = vec![
        ("writer-a", IdentityKind::Human, writer.clone()),
        ("writer-b", IdentityKind::Human, writer.clone()),
        ("writer-bot", IdentityKind::Service, writer),
        ("reader", IdentityKind::Human, vec![Role::Reader]),
        ("operator-a", IdentityKind::Human, operator.clone()),
        ("operator-b", IdentityKind::Human, operator),
    ];
    let data = [DataScope::Reference, DataScope::Configuration];
    // Each definition's provenance names its source.
    let resources = |sources: &str| {
        BTreeMap::from([
            (ResourceKind::Instrument, vec!["*".into()]),
            (ResourceKind::Source, vec![sources.into()]),
            (
                ResourceKind::Configuration,
                vec!["approval-policies".into()],
            ),
        ])
    };
    document.grants = approval_routes::grants(&issuer, subjects, &data, &resources("*"));
    // A writer and a reader granted the calendars' source alone, and a pair granted
    // another source.
    for (writer, reader, source) in [
        ("writer-fixture", "reader-fixture", "fixture"),
        ("writer-public", "reader-public", "public"),
    ] {
        let subjects = vec![
            (writer, IdentityKind::Human, writer_roles()),
            (reader, IdentityKind::Human, vec![Role::Reader]),
        ];
        let scoped = approval_routes::grants(&issuer, subjects, &data, &resources(source));
        document.grants.extend(scoped);
    }
    let access = AccessControl::new(issuer.verifier.clone(), document.clone()).unwrap();
    let setup = support::setup().await;
    let engine = PricingEngineBuilder::new()
        .with_storage(setup.storage.clone())
        .build()
        .unwrap();
    let router =
        convex_server::routes::create_router_with_access(Arc::new(engine), false, access.clone());
    Server {
        _issuer: issuer,
        setup,
        router,
        access,
        policy: document,
    }
}

impl Server {
    /// Grant `subject` the `public` source in place of the sources it held.
    fn revoke_sources(&self, subject: &str) {
        let mut revised = self.policy.clone();
        revised.version += 1;
        let grant = revised
            .grants
            .iter_mut()
            .find(|grant| grant.subject == subject)
            .unwrap();
        grant
            .resources
            .insert(ResourceKind::Source, vec!["public".into()]);
        self.access
            .replace_policy(self.policy.version, revised)
            .unwrap();
    }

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

    /// The open calendar proposals, read by `subject`.
    async fn proposals(&self, subject: &str) -> Vec<Value> {
        let (status, body) = self
            .call(subject, ("GET", PROPOSALS), "read", None, Value::Null)
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["proposals"].as_array().unwrap().clone()
    }

    /// A reference transaction of `master_changes` by `subject`, under `key`.
    async fn transaction(
        &self,
        subject: &str,
        key: &str,
        master_changes: Value,
    ) -> (StatusCode, Value) {
        let command =
            json!({"idempotency_key": key, "changes": [], "master_changes": master_changes});
        self.call(subject, ("POST", TRANSACTIONS), key, None, command)
            .await
    }

    /// Set the calendar rule: whether it `needs_second_subject`, and the `approver_identity`
    /// it admits. The policy is proposed by one operator over `policy_version` and approved
    /// by another at `proposal_version`.
    async fn set_calendar_rule(
        &self,
        needs_second_subject: bool,
        approver_identity: &str,
        policy_version: Option<u64>,
        proposal_version: u64,
    ) {
        let governs = json!({"governed_kind": "calendar", "scope": "reference_data"});
        let rule = json!({
            "proposer_role": "reference_writer", "approver_role": "reference_writer",
            "needs_second_subject": needs_second_subject, "approver_identity": approver_identity,
        });
        let policies = ("PUT", "/api/v1/approval-policies");
        let request = json!({"governs": governs, "rule": rule});
        let key = format!("rule-{needs_second_subject}-{approver_identity}");
        let (status, body) = self
            .call("operator-a", policies, &key, policy_version, request)
            .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let approve = ("POST", "/api/v1/approval-policies/approve");
        let key = format!("{key}-approved");
        let (status, body) = self
            .call("operator-b", approve, &key, Some(proposal_version), governs)
            .await;
        assert!(status.is_success(), "{status} {body}");
    }
}

/// A compiled calendar definition, `id`, covering this century.
fn calendar(id: &str) -> Value {
    json!({
        "calendar_id": id, "code": "sifma", "rule_version": "convex-calendar-v1",
        "coverage_from": "2000-01-01", "coverage_until": "2099-12-31",
        "effective": {"from": "2000-01-01T00:00:00Z", "until": null},
        "provenance": {"source": "fixture", "evidence_reference": "calendar-approval"},
    })
}

fn calendar_change(id: &str) -> Value {
    json!([{"expected_version": null, "definition": {"kind": "calendar", "definition": calendar(id)}}])
}

fn key(id: &str) -> Value {
    json!({"calendar_id": id})
}

#[tokio::test]
async fn a_calendar_change_waits_for_a_second_reference_writer() {
    let server = server().await;
    let put = ("PUT", CALENDARS);
    let approve = ("POST", APPROVE);
    let usny = calendar("USNY");

    let (status, body) = server
        .call("reader", put, "reader", None, usny.clone())
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (status, proposal) = server
        .call("writer-a", put, "propose", None, usny.clone())
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{proposal}");
    // A retry answers with the same proposal.
    let retried = server
        .call("writer-a", put, "propose", None, usny.clone())
        .await;
    assert_eq!(retried, (status, proposal));
    let open = server.proposals("reader").await;
    assert_eq!(open.len(), 1);
    // A writer or reader without a grant for the calendar's source may neither decide on
    // its proposal nor read it.
    let (status, body) = server
        .call("writer-public", approve, "public", Some(1), key("USNY"))
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let withdraw = ("POST", WITHDRAW);
    let (status, body) = server
        .call(
            "writer-public",
            withdraw,
            "public-withdraw",
            Some(1),
            key("USNY"),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (status, body) = server
        .call(
            "reader-public",
            ("GET", PROPOSALS),
            "read",
            None,
            Value::Null,
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(
        open[0]["definition"]["definition"]["change"]["definition"],
        usny
    );

    let (status, body) = server
        .call("writer-a", approve, "own", Some(1), key("USNY"))
        .await;
    assert_eq!(
        (status, &body["code"]),
        (StatusCode::FORBIDDEN, &json!("SELF_APPROVAL"))
    );
    let (status, body) = server
        .call("writer-bot", approve, "bot", Some(1), key("USNY"))
        .await;
    assert_eq!(
        (status, &body["code"]),
        (StatusCode::FORBIDDEN, &json!("APPROVER_NOT_HUMAN"))
    );
    let (status, committed) = server
        .call("writer-b", approve, "approved", Some(1), key("USNY"))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{committed}");
    // What commits is what was proposed, dates and provenance included.
    assert_eq!(committed["definition"]["definition"], usny);
    assert_eq!(committed["version"], 1);
    assert!(server.proposals("reader").await.is_empty());

    // A change to it is proposed against the version it replaces, and may be withdrawn.
    let mut longer = calendar("USNY");
    longer["coverage_until"] = json!("2100-12-31");
    let (status, body) = server
        .call("writer-a", put, "stale", None, longer.clone())
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let (status, body) = server
        .call("writer-a", put, "longer", Some(1), longer)
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    // Its proposal's third version: the first, closed when approved, then this one.
    let (status, body) = server
        .call(
            "writer-b",
            ("POST", WITHDRAW),
            "withdrawn",
            Some(3),
            key("USNY"),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["definition"]["definition"]["closed"]["outcome"],
        "withdrawn"
    );
    assert!(server.proposals("reader").await.is_empty());
}

#[tokio::test]
async fn a_grant_for_the_calendars_source_is_needed_and_enough_to_propose_read_and_decide() {
    let server = server().await;
    let put = ("PUT", CALENDARS);
    let (status, body) = server
        .call("writer-fixture", put, "propose", None, calendar("USNY"))
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(server.proposals("reader-fixture").await.len(), 1);
    let withdraw = ("POST", WITHDRAW);
    let (status, body) = server
        .call(
            "writer-fixture",
            withdraw,
            "withdrawn",
            Some(1),
            key("USNY"),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = server
        .call("writer-a", put, "again", None, calendar("USNY"))
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let approve = ("POST", APPROVE);
    let (status, body) = server
        .call("writer-fixture", approve, "approved", Some(3), key("USNY"))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    // A retry of either decision answers with the calendar, so it needs the source still.
    server.revoke_sources("writer-fixture");
    let (status, body) = server
        .call(
            "writer-fixture",
            withdraw,
            "withdrawn",
            Some(1),
            key("USNY"),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (status, body) = server
        .call("writer-fixture", approve, "approved", Some(3), key("USNY"))
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
}

#[tokio::test]
async fn a_proposal_is_outdated_once_its_calendar_changes() {
    let server = server().await;
    let (status, body) = server
        .call(
            "writer-a",
            ("PUT", CALENDARS),
            "propose",
            None,
            calendar("USNY"),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    // The operator's offline import writes the calendar meanwhile, outside approval.
    let change: Vec<MasterChange> = serde_json::from_value(calendar_change("USNY")).unwrap();
    let command = ReferenceCommand {
        idempotency_key: RequestId::new("offline").unwrap(),
        changes: vec![],
        master_changes: change,
    };
    let at = support::fixture::time("2025-06-01T00:00:00Z");
    server
        .setup
        .storage
        .bonds
        .commit(&command, at)
        .await
        .unwrap();

    let (status, body) = server
        .call("writer-b", ("POST", APPROVE), "late", Some(1), key("USNY"))
        .await;
    assert_eq!(
        (status, &body["code"]),
        (StatusCode::CONFLICT, &json!("PROPOSAL_OUTDATED"))
    );
}

#[tokio::test]
async fn the_generic_routes_take_a_calendar_only_where_its_rule_commits_it_at_once() {
    let server = server().await;
    let entity = json!([{"expected_version": null, "definition": {"kind": "entity", "definition": {
        "entity_id": "ISSUER-CALENDAR", "legal_name": "Fictional issuer", "parent": null,
        "country": "US", "effective": {"from": "2000-01-01T00:00:00Z", "until": null},
        "provenance": {"source": "fixture", "evidence_reference": "calendar-approval"},
    }}}]);
    // Under the default rule a calendar needs a second writer, so the generic routes refuse
    // it, and take any other change.
    let (status, body) = server
        .transaction("writer-a", "calendar", calendar_change("USNY"))
        .await;
    assert_eq!(
        (status, &body["code"]),
        (StatusCode::FORBIDDEN, &json!("APPROVAL_ROUTE_REQUIRED"))
    );
    let (status, body) = server
        .call(
            "writer-a",
            ("POST", IMPORT),
            "import",
            None,
            serde_json::from_str(MASTER_IMPORT).unwrap(),
        )
        .await;
    assert_eq!(
        (status, &body["code"]),
        (StatusCode::FORBIDDEN, &json!("APPROVAL_ROUTE_REQUIRED"))
    );
    let (status, body) = server.transaction("writer-a", "entity", entity).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // Under a one-step policy for people, a person commits a calendar directly and a
    // service is still sent to the calendar route.
    server.set_calendar_rule(false, "human", None, 1).await;
    let (status, body) = server
        .transaction("writer-bot", "calendar-by-service", calendar_change("USNY"))
        .await;
    assert_eq!(
        (status, &body["code"]),
        (StatusCode::FORBIDDEN, &json!("APPROVAL_ROUTE_REQUIRED"))
    );
    let (status, body) = server
        .transaction("writer-a", "calendar-by-person", calendar_change("USNY"))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // Under a one-step policy for any writer, a service commits one directly too, and the
    // calendar route commits at once.
    server.set_calendar_rule(false, "any", Some(1), 3).await;
    let (status, receipt) = server
        .transaction("writer-bot", "calendar-direct", calendar_change("GBLO"))
        .await;
    assert_eq!(status, StatusCode::OK, "{receipt}");
    let (status, body) = server
        .call(
            "writer-a",
            ("PUT", CALENDARS),
            "at-once",
            None,
            calendar("USLO"),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert!(server.proposals("reader").await.is_empty());

    // Once a second writer is needed again, a retry of a command already committed answers
    // as it first did, and a new one is refused.
    server.set_calendar_rule(true, "human", Some(2), 5).await;
    let retried = server
        .transaction("writer-bot", "calendar-direct", calendar_change("GBLO"))
        .await;
    assert_eq!(retried, (StatusCode::OK, receipt));
    let (status, body) = server
        .transaction("writer-bot", "calendar-after", calendar_change("CATO"))
        .await;
    assert_eq!(
        (status, &body["code"]),
        (StatusCode::FORBIDDEN, &json!("APPROVAL_ROUTE_REQUIRED"))
    );
}
