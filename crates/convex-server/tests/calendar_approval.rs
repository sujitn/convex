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
use convex_engine::ports::reference_master::{MasterChange, SUPPORTED_BOND_CALENDAR_RULES};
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
    let access = AccessControl::new(issuer.verifier.clone(), document).unwrap();
    let setup = support::setup().await;
    let engine = PricingEngineBuilder::new()
        .with_storage(setup.storage.clone())
        .build()
        .unwrap();
    let router = convex_server::routes::create_router_with_access(Arc::new(engine), false, access);
    Server {
        _issuer: issuer,
        setup,
        router,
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
        "calendar_id": id, "code": "sifma", "rule_version": SUPPORTED_BOND_CALENDAR_RULES,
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
async fn a_grant_for_the_calendars_source_alone_is_enough_to_propose_read_and_decide() {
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

/// The path of the masters `route` reading the resource `key` names, with `pairs` after it.
fn masters_path(route: &str, key: &Value, pairs: &[(&str, u64)]) -> String {
    let base = format!("http://server/api/v1/reference/masters/{route}");
    let mut url = reqwest::Url::parse(&base).unwrap();
    let mut query = url.query_pairs_mut();
    query.append_pair("key", &key.to_string());
    for (name, value) in pairs {
        query.append_pair(name, &value.to_string());
    }
    drop(query);
    format!("{}?{}", url.path(), url.query().unwrap())
}

impl Server {
    /// Write `master_changes` outside approval, as an operator's offline import does.
    async fn commit_offline(&self, key: &str, master_changes: Value) {
        let command = ReferenceCommand {
            idempotency_key: RequestId::new(key).unwrap(),
            changes: vec![],
            master_changes: serde_json::from_value(master_changes).unwrap(),
        };
        let at = support::fixture::time("2025-06-01T00:00:00Z");
        self.setup.storage.bonds.commit(&command, at).await.unwrap();
    }

    async fn read(&self, subject: &str, path: &str) -> (StatusCode, Value) {
        self.call(subject, ("GET", path), "read", None, Value::Null)
            .await
    }

    async fn holidays(
        &self,
        subject: &str,
        calendar_id: &str,
        version: u64,
        year: i32,
    ) -> (StatusCode, Value) {
        let path = format!(
            "/api/v1/reference/calendars/holidays?calendar_id={calendar_id}&version={version}&year={year}"
        );
        self.read(subject, &path).await
    }
}

#[tokio::test]
async fn a_calendar_reads_its_record_its_versions_and_its_holidays_as_pricing_reads_them() {
    let server = server().await;
    server
        .commit_offline("usny-1", calendar_change("USNY"))
        .await;
    // Each revision covers more dates, as a calendar revision must.
    let revision = |expected: u64, definition: &Value| json!([{"expected_version": expected, "definition": {"kind": "calendar", "definition": definition}}]);
    let mut wider = calendar("USNY");
    wider["coverage_until"] = json!("2100-12-31");
    server.commit_offline("usny-2", revision(1, &wider)).await;
    wider["coverage_from"] = json!("1960-01-01");
    server.commit_offline("usny-3", revision(2, &wider)).await;

    // A listed calendar's key names it to its history, which pages oldest first.
    let (status, listed) = server
        .read("reader", "/api/v1/reference/masters/calendar")
        .await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    let key = &listed["items"][0]["key"];
    assert_eq!(key, &json!({"kind": "calendar", "id": "USNY"}));
    let history =
        |from: u64, limit: u64| masters_path("versions", key, &[("from", from), ("limit", limit)]);
    let (status, first) = server.read("reader", &history(1, 2)).await;
    assert_eq!(status, StatusCode::OK, "{first}");
    let versions = |page: &Value| -> Vec<u64> {
        page["versions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v["version"].as_u64().unwrap())
            .collect()
    };
    assert_eq!(
        (versions(&first), &first["next_from"]),
        (vec![1, 2], &json!(3))
    );
    assert_eq!(first["key"], *key);
    let (_, last) = server.read("reader", &history(3, 2)).await;
    assert_eq!(
        (versions(&last), &last["next_from"]),
        (vec![3], &Value::Null)
    );
    assert_eq!(
        last["versions"][0]["definition"],
        listed["items"][0]["definition"]
    );
    // Its record route reads the current version as the listing gives it, or the version
    // named.
    let record = |pairs: &[(&str, u64)]| masters_path("record", key, pairs);
    let (status, current) = server.read("reader", &record(&[])).await;
    assert_eq!(status, StatusCode::OK, "{current}");
    assert_eq!(current, listed["items"][0]);
    let (status, oldest) = server.read("reader", &record(&[("version", 1)])).await;
    assert_eq!(status, StatusCode::OK, "{oldest}");
    assert_eq!(oldest["key"], *key);
    assert_eq!(oldest["version"], 1);
    assert_eq!(oldest["definition"], first["versions"][0]["definition"]);
    let (status, body) = server.read("reader", &record(&[("version", 4)])).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

    // A key names a listed kind and a resource that exists, and a page holds at most 100.
    for (key, status) in [
        (
            json!({"kind": "book", "id": "BOOK-1"}),
            StatusCode::BAD_REQUEST,
        ),
        (json!({"kind": "calendar"}), StatusCode::BAD_REQUEST),
        (
            json!({"kind": "calendar", "id": "NONE"}),
            StatusCode::NOT_FOUND,
        ),
    ] {
        for route in ["versions", "record"] {
            let (refused, body) = server.read("reader", &masters_path(route, &key, &[])).await;
            assert_eq!(refused, status, "{route} {key}: {body}");
        }
    }
    let (status, body) = server.read("reader", &history(1, 101)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    // A page from past the last version answers as a missing resource does.
    let (status, body) = server.read("reader", &history(4, 2)).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

    // A compiled calendar and a stored table of the same holidays read the same, inside
    // the table's coverage, which starts mid-2025.
    let (status, compiled) = server.holidays("reader", "USNY", 1, 2026).await;
    assert_eq!(status, StatusCode::OK, "{compiled}");
    let days = |reply: &Value| reply["holidays"].as_array().unwrap().clone();
    for day in ["2026-07-03", "2026-11-26", "2026-12-25"] {
        assert!(days(&compiled).contains(&json!(day)), "{day}: {compiled}");
    }
    let (_, compiled_2025) = server.holidays("reader", "USNY", 1, 2025).await;
    let second_half: Vec<Value> = days(&compiled_2025)
        .into_iter()
        .filter(|day| day.as_str().unwrap() >= "2025-07-01")
        .collect();
    let mut table = calendar("USNY-TABLE");
    let object = table.as_object_mut().unwrap();
    object.remove("code");
    object.remove("rule_version");
    object.insert("weekend_days".into(), json!(["saturday", "sunday"]));
    object.insert(
        "holidays".into(),
        json!([second_half.clone(), days(&compiled)].concat()),
    );
    object.insert("coverage_from".into(), json!("2025-07-01"));
    object.insert("coverage_until".into(), json!("2026-12-31"));
    let change = json!([{"expected_version": null, "definition": {"kind": "calendar", "definition": table}}]);
    server.commit_offline("table", change).await;
    let (status, stored) = server.holidays("reader", "USNY-TABLE", 1, 2026).await;
    assert_eq!(status, StatusCode::OK, "{stored}");
    for field in ["year", "from", "until", "weekend_days", "holidays"] {
        assert_eq!(stored[field], compiled[field], "{field}");
    }
    assert_eq!(compiled["weekend_days"], json!(["saturday", "sunday"]));
    // The year its coverage starts in is read from that date; a year it does not cover is
    // refused, as is a version that does not exist.
    let (_, partial) = server.holidays("reader", "USNY-TABLE", 1, 2025).await;
    assert_eq!(
        (&partial["from"], &partial["until"]),
        (&json!("2025-07-01"), &json!("2025-12-31"))
    );
    assert_eq!(days(&partial), second_half);
    let (status, body) = server.holidays("reader", "USNY-TABLE", 1, 2027).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let (status, body) = server.holidays("reader", "USNY", 9, 2026).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    // Version 3 covers 1965, but the compiled holiday data starts in 1970.
    let (status, body) = server.holidays("reader", "USNY", 3, 1965).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");

    // Each needs the source the calendar names, and an identity.
    for subject in ["reader-fixture", "reader-public", "nobody"] {
        let expected = match subject {
            "reader-fixture" => StatusCode::OK,
            "reader-public" => StatusCode::FORBIDDEN,
            _ => StatusCode::UNAUTHORIZED,
        };
        let (status, body) = server.read(subject, &history(1, 2)).await;
        assert_eq!(status, expected, "{subject} history: {body}");
        let (status, body) = server.read(subject, &record(&[])).await;
        assert_eq!(status, expected, "{subject} record: {body}");
        let (status, body) = server.holidays(subject, "USNY", 1, 2026).await;
        assert_eq!(status, expected, "{subject} holidays: {body}");
    }
}
