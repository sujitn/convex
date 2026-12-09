//! Curves a Live server builds from the observations of the market data set it reads: a
//! posted observation moves a bond's spread over the curve, and its result names the curve
//! version it read; a group that cannot be built leaves the others' bonds priced; a commit
//! of a curve's definition builds its group again; and once no group is in force, the bond
//! is valued again without its curve. A calibrated group is fitted off the runtime's loop,
//! and a bond prices on its capture; a holiday table approved for its calendar reaches the
//! curve, and so does the table's revision.
#[allow(dead_code)] // This suite grants through it, and calls a running server.
#[path = "support/approval_routes.rs"]
mod approval_routes;
#[allow(dead_code)] // This suite uses the issuer and policy subset.
#[path = "support/access_fixture.rs"]
mod fixture;
#[path = "support/live_server.rs"]
mod live_server;
#[path = "../../convex-engine/tests/support/runtime_setup.rs"]
mod support;

use convex_server::access::identity::{AccessMode, AccessSettings, TlsBoundary};
use convex_server::access::*;
use live_server::{
    built_curve_live_setup, calibrated_curve_live_setup, master_change as change, Running,
    OVERRIDE_SET,
};
use reqwest::{Method, StatusCode};
use serde_json::{json, Value};
use std::collections::BTreeMap;

const BOND: &str = "BOND-001";
const SOURCE: &str = "rates-feed";
const ONE_YEAR: &str = "curve_value:USD-FIXTURE/zero_rate:t1";
const TEN_YEAR: &str = "curve_value:USD-FIXTURE/zero_rate:t10";
const OTHER: &str = "curve_value:D.OTHER/zero_rate:t5";
const ELSEWHERE: &str = "curve_value:D.ELSEWHERE/zero_rate:t2";

/// `curve_id`'s zero rates at each of `nodes`, all required, observed from [`SOURCE`], and
/// its group `group_id`.
fn group(group_id: &str, curve_id: &str, nodes: &[(&str, &str)]) -> Vec<Value> {
    let mut changes = Vec::new();
    for (key, years) in nodes {
        changes.push(change(
            None,
            "observable",
            json!({
                "market_data_key": key,
                "kind": {"kind": "curve_value", "curve_id": curve_id, "measure": "zero_rate"},
                "schedule": {"kind": "model_time", "years": years},
                "unit": "decimal_rate", "sides": "mid",
            }),
        ));
        changes.push(binding(key));
    }
    let nodes: Vec<Value> = nodes
        .iter()
        .map(|(key, years)| {
            json!({
                "label": format!("{years}Y"), "market_data_key": key, "side": "mid",
                "date_rule": {"kind": "model_time"}, "required": true,
            })
        })
        .collect();
    changes.push(change(
        None,
        "curve_definition",
        json!({
            "curve_id": curve_id, "currency": "USD", "form": {"kind": "nodes"},
            "construction": {
                "role": {"kind": "Discount", "collateral_currency": "USD"},
                "time_basis": "Act365Fixed",
                "representation": {"ZeroRates": {"compounding": "Continuous"}},
                "interpolation": "Linear", "extrapolation": "Flat",
                "calibration": "Direct",
            },
            "nodes": nodes,
            "depends_on": [],
        }),
    ));
    changes.push(change(
        None,
        "curve_group",
        json!({"group_id": group_id, "curves": [curve_id]}),
    ));
    changes
}

/// `key`'s mid, bound to [`SOURCE`] under its own name.
fn binding(key: &str) -> Value {
    change(
        None,
        "source_binding",
        json!({
            "market_data_key": key, "source": SOURCE,
            "external": {"kind": "provider", "namespace": SOURCE, "value": key},
            "fields": {"mid": "MID"}, "scale": "1",
        }),
    )
}

/// The bond's curve, built by `USD`, and `D.OTHER`, built by `OTHER`, whose one node is
/// never observed; the set reads both groups from [`SOURCE`].
fn resources() -> Vec<Value> {
    let mut changes = group("USD", "USD-FIXTURE", &[(ONE_YEAR, "1"), (TEN_YEAR, "10")]);
    changes.extend(group("OTHER", "D.OTHER", &[(OTHER, "5")]));
    changes.push(set(1, &["USD", "OTHER"]));
    changes
}

/// The version of the bond's curve that `result` names, if it is the bond's.
fn curve_version(result: &Value) -> Option<u64> {
    if result["provenance"]["subject"]["instrument_id"] != BOND {
        return None;
    }
    result["provenance"]["input_versions"]
        .as_array()?
        .iter()
        .find(|input| input["kind"] == "curve" && input["id"] == "USD-FIXTURE")?["version"]
        .as_u64()
}

/// The bond's first result over its curve at a version other than `previous`: its Z-spread
/// and the version it names.
async fn priced_after(server: &Running, previous: Option<u64>) -> (f64, u64) {
    server
        .wait_for_result(|record| {
            let result = &record["result"];
            let version = curve_version(result)?;
            let spread = result["results"]["z_spread_mid"]["value"]["value"].as_f64()?;
            (Some(version) != previous).then_some((spread, version))
        })
        .await
}

#[tokio::test]
async fn a_posted_observation_moves_the_bond_on_a_new_curve_version() {
    let (_dir, config) = built_curve_live_setup().await;
    let server = Running::start(config).await;
    server.commit("live-curves", resources()).await;
    let prices = live_server::images(&[support::fixture::quote_requirement().key], 1, "99.25");
    assert_eq!(
        server.post_quotes(prices).await.status(),
        StatusCode::ACCEPTED
    );

    // `OTHER`'s node is never observed, so it is never built; the bond's group is.
    let observed = [(ONE_YEAR, "0.04"), (TEN_YEAR, "0.04")];
    server.observe(SOURCE, 1, 0, &observed).await;
    let (first_spread, first_version) = priced_after(&server, None).await;
    let observed = [(ONE_YEAR, "0.05"), (TEN_YEAR, "0.05")];
    server.observe(SOURCE, 2, 0, &observed).await;
    let (second_spread, second_version) = priced_after(&server, Some(first_version)).await;

    // Each build is a version later than the last; at one price, higher rates narrow the
    // bond's spread over the curve.
    assert!(second_version > first_version);
    assert!(
        second_spread < first_spread,
        "{second_spread} {first_spread}"
    );

    // A commit of the bond's curve definition alone builds its group again.
    let mut redefined = group("USD", "USD-FIXTURE", &[(ONE_YEAR, "1"), (TEN_YEAR, "10")])
        .into_iter()
        .find(|change| change["definition"]["kind"] == "curve_definition")
        .unwrap();
    redefined["expected_version"] = json!(1);
    redefined["definition"]["definition"]["nodes"][0]["label"] = json!("ONE-YEAR");
    server.commit("redefined", vec![redefined]).await;
    let (_, third_version) = priced_after(&server, Some(second_version)).await;
    assert!(third_version > second_version);

    // An override of a curve no group builds asks for no build: a quote valued after it is
    // committed reads the same curve version.
    let elsewhere: Vec<Value> = group("ELSEWHERE", "D.ELSEWHERE", &[(ELSEWHERE, "2")])
        .into_iter()
        .filter(|change| change["definition"]["kind"] != "curve_group")
        .collect();
    server.commit("elsewhere-curve", elsewhere).await;
    let shift = json!({
        "set_id": OVERRIDE_SET, "target": {"kind": "curve_shift", "curve_id": "D.ELSEWHERE"},
        "value": {"value": "10", "unit": "spread_basis_points"},
        "reason": "price_verification", "note": "no group builds it",
        "expires_at": (chrono::Utc::now() + chrono::Duration::hours(1))
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
    });
    server.put("/api/v1/market/overrides", &shift).await;
    let prices = live_server::images(&[support::fixture::quote_requirement().key], 2, "99.5");
    assert_eq!(
        server.post_quotes(prices).await.status(),
        StatusCode::ACCEPTED
    );
    let version = server
        .wait_for_result(|record| {
            (record["quote_input"]["observation"]["sequence"] == 2)
                .then(|| curve_version(&record["result"]))
                .flatten()
        })
        .await;
    assert_eq!(version, third_version);

    // Once no group the set selects is in force, nothing builds, yet the bond is valued again
    // at once: its curve is not read.
    let until = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let retired: Vec<Value> = resources()
        .into_iter()
        .filter(|change| change["definition"]["kind"] == "curve_group")
        .map(|mut change| {
            change["expected_version"] = json!(1);
            change["definition"]["definition"]["effective"]["until"] = json!(until);
            change
        })
        .collect();
    assert_eq!(retired.len(), 2);
    server.commit("retired", retired).await;
    server
        .wait_for_result(|record| {
            let result = &record["result"];
            (result["provenance"]["subject"]["instrument_id"] == BOND
                && result["status"] != "Complete")
                .then_some(())
        })
        .await;
    server.stop().await;
}

/// The SIFMA calendar, the SOFR index and its OIS convention; for each OIS tenor in years its
/// observable and binding to [`SOURCE`]; the bond's curve fitted to them as group `USD`,
/// with the zero-basis SOFR projection fitted with it; and the set reading the group.
fn calibrated_resources() -> Vec<Value> {
    let usny = change(
        None,
        "calendar",
        json!({
            "calendar_id": "USNY", "code": "sifma", "rule_version": "convex-calendar-v1",
            "coverage_from": "1900-01-01", "coverage_until": "2100-12-31",
        }),
    );
    let mut changes = vec![usny];
    changes.extend(sofr_resources());
    changes
}

/// SOFR, its OIS convention and the OIS of [`OIS`], each reading the calendar USNY by id,
/// and the group of [`calibrated_group`] in the set.
fn sofr_resources() -> Vec<Value> {
    let pin = |id: &str| json!({"id": id, "version": 1});
    let leg = |rate: Value| {
        json!({
            "rate": rate, "frequency": "Annual", "day_count": "Act360",
            "business_day_convention": "ModifiedFollowing", "calendar": "USNY",
            "payment_lag_business_days": 0,
            "end_of_month": false, "stub": "short_first",
        })
    };
    let mut changes = vec![
        change(
            None,
            "rate_index",
            json!({
                "rate_index_id": "USD.SOFR", "index_id": "USD.SOFR", "currency": "USD",
                "kind": "overnight", "fixing_source": "official-fixings", "calendar": "USNY",
                "publication_lag_business_days": 1,
                "publication_utc_seconds": 0,
            }),
        ),
        change(
            None,
            "convention",
            json!({
                "convention_id": "USD-SOFR-OIS",
                "settings": {"rates": {"spot_lag_business_days": 2, "legs": [
                    leg(json!({"kind": "fixed"})),
                    leg(json!({"kind": "floating", "rate_index": pin("USD.SOFR")})),
                ]}},
            }),
        ),
    ];
    for (key, years) in OIS {
        changes.push(change(
            None,
            "observable",
            json!({
                "market_data_key": key,
                "kind": {"kind": "ois", "rate_index_id": "USD.SOFR"},
                "schedule": {"kind": "spot", "tenor": {"Years": years}},
                "convention": pin("USD-SOFR-OIS"),
                "unit": "decimal_rate", "sides": "mid",
            }),
        ));
        changes.push(binding(key));
    }
    changes.extend(calibrated_group("USD", "USD-FIXTURE", "P.SOFR"));
    changes.push(set(1, &["USD"]));
    changes
}

/// Group `group_id` of `discount_id`, fitted to [`OIS`], and the zero-basis SOFR projection
/// `projection_id` fitted with it.
fn calibrated_group(group_id: &str, discount_id: &str, projection_id: &str) -> Vec<Value> {
    let nodes: Vec<Value> = OIS
        .iter()
        .map(|(key, years)| {
            json!({
                "label": format!("{years}Y"), "market_data_key": key, "side": "mid",
                "date_rule": {"kind": "end_date"}, "tolerance": "0.0000001", "required": true,
            })
        })
        .collect();
    let construction = |role: Value| {
        json!({
            "role": role, "time_basis": "Act365Fixed",
            "representation": {"ZeroRates": {"compounding": "Continuous"}},
            "interpolation": "Linear", "extrapolation": "Flat",
        })
    };
    let mut discount = construction(json!({"kind": "Discount", "collateral_currency": "USD"}));
    discount["calibration"] = json!("Piecewise");
    discount["fit"] = json!({"family": "rates",
        "bootstrap": {"lower_zero": -0.08, "upper_zero": 0.15, "max_iterations": 100},
        "overlap_policy": "Reject",
        "swaps": {"notional": "1000000", "side": "PayFixed", "rounding": "Unrounded",
            "negative_coupons": "Allow",
            "fixing_policy": {"unpublished": "Forecast", "final_only": true},
            "collateral_agreement": {"id": "CSA-USD", "version": 1}},
        "history": {"unpublished": "Forecast", "final_only": true, "on_payment": "Include"},
        "controls": {"jacobian_step": 1e-6, "minimum_singular_ratio": 1e-10,
            "svd_iterations": 1000}});
    let mut projection = construction(json!({"kind": "Projection", "index_id": "USD.SOFR"}));
    projection["calibration"] = json!("Direct");
    vec![
        change(
            None,
            "curve_definition",
            json!({
                "curve_id": discount_id, "currency": "USD", "form": {"kind": "calibrated"},
                "construction": discount, "nodes": nodes, "depends_on": [],
            }),
        ),
        change(
            None,
            "curve_definition",
            json!({
                "curve_id": projection_id, "currency": "USD",
                "form": {"kind": "overnight_projection", "discount": discount_id},
                "construction": projection, "nodes": [], "depends_on": [discount_id],
            }),
        ),
        change(
            None,
            "curve_group",
            json!({"group_id": group_id, "curves": [discount_id, projection_id]}),
        ),
    ]
}

/// The set, over its version `expected_version`, reading `groups` from [`SOURCE`].
fn set(expected_version: u64, groups: &[&str]) -> Value {
    let chain = json!({"sources": [SOURCE], "when_exhausted": "leave_missing"});
    let observations: Vec<Value> = groups
        .iter()
        .map(|group_id| json!({"curve_group_id": group_id, "fallback": chain}))
        .collect();
    change(
        Some(expected_version),
        "market_data_set",
        json!({
            "set_id": OVERRIDE_SET, "purpose": "live", "cutoff_utc_seconds": 0,
            "observations": observations,
        }),
    )
}

/// The OIS the bond's calibrated curve is fitted to: each key and its tenor in years.
const OIS: [(&str, u32); 3] = [
    ("ois:USD.SOFR:1Y", 1),
    ("ois:USD.SOFR:2Y", 2),
    ("ois:USD.SOFR:5Y", 5),
];

/// Each OIS of [`OIS`] at `rate`.
fn ois_at(rate: &str) -> Vec<(&'static str, &str)> {
    OIS.iter().map(|(key, _)| (*key, rate)).collect()
}

#[tokio::test]
async fn a_calibrated_group_is_fitted_off_the_loop_and_a_bond_prices_on_its_capture() {
    let (_dir, config) = calibrated_curve_live_setup().await;
    let server = Running::start(config).await;
    server
        .commit("calibrated-curves", calibrated_resources())
        .await;
    let prices = live_server::images(&[support::fixture::quote_requirement().key], 1, "99.25");
    assert_eq!(
        server.post_quotes(prices).await.status(),
        StatusCode::ACCEPTED
    );

    server.observe(SOURCE, 1, 0, &ois_at("0.034")).await;
    let (first_spread, first_version) = priced_after(&server, None).await;
    server.observe(SOURCE, 2, 0, &ois_at("0.044")).await;
    let (second_spread, second_version) = priced_after(&server, Some(first_version)).await;

    // Each fit is a version later than the last; at one price, higher rates narrow the
    // bond's spread over the curve.
    assert!(second_version > first_version);
    assert!(
        second_spread < first_spread,
        "{second_spread} {first_spread}"
    );

    // The bond's result names the capture it priced on, and the fitted projection is in it.
    let inputs = server
        .wait_for_result(|record| {
            let result = &record["result"];
            (curve_version(result) == Some(second_version))
                .then(|| result["provenance"]["input_versions"].clone())
        })
        .await;
    let named = |kind: &str, id: &str| {
        inputs
            .as_array()
            .unwrap()
            .iter()
            .any(|input| input["kind"] == kind && input["id"] == id)
    };
    assert!(named("calibration", "USD"), "{inputs}");
    assert!(named("curve", "P.SOFR"), "{inputs}");

    // Each fit is timed on its path, and each tick records how old its capture is.
    let metrics = server.metrics().await;
    for name in [
        "convex_curve_build_seconds_count{path=\"live_fit\"}",
        "convex_live_capture_age_seconds_count",
    ] {
        assert!(metrics.lines().any(|line| line.starts_with(name)), "{name}");
    }

    // A runtime fits one calibrated group, the first by ID: once the set reads one that
    // sorts before the bond's, that one is fitted, and the bond is valued without its curve.
    let mut first = calibrated_group("AAA", "D.AAA", "P.AAA");
    first.push(set(2, &["AAA", "USD"]));
    server.commit("first-calibrated-group", first).await;
    server
        .wait_for_result(|record| {
            let result = &record["result"];
            (result["provenance"]["subject"]["instrument_id"] == BOND
                && result["status"] != "Complete")
                .then_some(())
        })
        .await;
    server.stop().await;
}

/// A client sending `subject`'s token, which is its name.
fn client_of(subject: &str) -> reqwest::Client {
    let mut headers = reqwest::header::HeaderMap::new();
    let token = format!("Bearer {subject}").parse().unwrap();
    headers.insert(reqwest::header::AUTHORIZATION, token);
    reqwest::Client::builder()
        .no_proxy()
        .default_headers(headers)
        .build()
        .unwrap()
}

/// USNY as a stored table of `holidays`, covering 1950 to 2100, in force from 2025.
fn usny_table(holidays: &[chrono::NaiveDate]) -> Value {
    json!({
        "calendar_id": "USNY", "weekend_days": ["saturday", "sunday"], "holidays": holidays,
        "coverage_from": "1950-01-01", "coverage_until": "2100-12-31",
        "effective": {"from": "2025-01-01T00:00:00Z", "until": null},
        "provenance": {"source": "fixture", "evidence_reference": "live-server"},
    })
}

/// `count` weekdays from `from` on.
fn weekdays(from: chrono::NaiveDate, count: usize) -> Vec<chrono::NaiveDate> {
    use chrono::Datelike;
    from.iter_days()
        .filter(|day| day.weekday().num_days_from_monday() < 5)
        .take(count)
        .collect()
}

#[tokio::test]
async fn an_approved_holiday_table_reaches_a_live_curve_and_so_does_its_revision() {
    let issuer = fixture::IssuerFixture::start().await;
    let mut document = fixture::policy();
    let roles = vec![Role::Reader, Role::ReferenceWriter];
    let subjects = vec![
        ("writer-a", IdentityKind::Human, roles.clone()),
        ("writer-b", IdentityKind::Human, roles),
    ];
    let data = [DataScope::Reference, DataScope::Market, DataScope::Results];
    let every = [
        ResourceKind::Instrument,
        ResourceKind::Curve,
        ResourceKind::Source,
        ResourceKind::Observable,
    ]
    .map(|kind| (kind, vec!["*".to_owned()]));
    document.grants = approval_routes::grants(&issuer, subjects, &data, &BTreeMap::from(every));
    let policy_file = issuer.directory.path().join("policy.json");
    std::fs::write(&policy_file, serde_json::to_vec(&document).unwrap()).unwrap();
    let (_dir, mut config) = calibrated_curve_live_setup().await;
    config.access = AccessSettings {
        mode: AccessMode::Required,
        policy_file: Some(policy_file.to_str().unwrap().into()),
        introspection: Some(issuer.settings.clone()),
        cors_origins: vec![],
        tls_boundary: TlsBoundary::LocalOnly,
    };
    let mut server = Running::start(config).await;
    // A calendar change is proposed by one writer and approved by another.
    let decide = |subject: &str, (method, path): (Method, &str), key: &str, version, body| {
        let mut request = client_of(subject)
            .request(method, format!("{}{path}", server.base))
            .header("idempotency-key", key)
            .json(body);
        if let Some(version) = version {
            request = request.header("if-match", format!("\"{version}\""));
        }
        async move {
            let response = request.send().await.unwrap();
            let status = response.status();
            (status, response.json::<Value>().await.unwrap())
        }
    };
    let put = (Method::PUT, "/api/v1/reference/calendars");
    let approve = || (Method::POST, "/api/v1/reference/calendars/approve");
    let usny = json!({"calendar_id": "USNY"});

    // The table at its bound: no holiday near today, so the curve's dates are weekdays.
    let first = weekdays(chrono::NaiveDate::from_ymd_opt(1950, 1, 2).unwrap(), 4096);
    let table = usny_table(&first);
    let (status, body) = decide("writer-a", put.clone(), "table", None, &table).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let (status, body) = decide("writer-b", approve(), "table-approved", Some(1), &usny).await;
    assert_eq!(
        (status, &body["version"]),
        (StatusCode::CREATED, &json!(1)),
        "{body}"
    );

    server.client = client_of("writer-a");
    server.commit("sofr-curves", sofr_resources()).await;
    let prices = live_server::images(&[support::fixture::quote_requirement().key], 1, "99.25");
    assert_eq!(
        server.post_quotes(prices).await.status(),
        StatusCode::ACCEPTED
    );
    server.observe(SOURCE, 1, 0, &ois_at("0.034")).await;
    let (first_spread, first_version) = priced_after(&server, None).await;

    // Its revision closes the next five weekdays, so the OIS start later, and drops as many
    // of its earliest holidays: the curve is fitted again on it, with nothing else changed.
    let today = chrono::Utc::now().date_naive();
    let closed = weekdays(today.succ_opt().unwrap(), 5);
    let revised: Vec<_> = first[5..].iter().chain(&closed).copied().collect();
    let revision = usny_table(&revised);
    let (status, body) = decide("writer-a", put, "revision", Some(1), &revision).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let (status, body) = decide("writer-b", approve(), "revision-approved", Some(3), &usny).await;
    assert_eq!(
        (status, &body["version"]),
        (StatusCode::OK, &json!(2)),
        "{body}"
    );
    let (second_spread, second_version) = priced_after(&server, Some(first_version)).await;
    assert!(second_version > first_version);
    assert_ne!(second_spread, first_spread);
    server.stop().await;
}

/// A group's curves read a calendar named by id at their lookup: the version in force at its
/// instant and known by its cutoff, so a set frozen before a revision keeps the version it
/// read.
#[tokio::test]
async fn a_group_reads_its_calendar_at_the_lookup() {
    use convex_core::contracts::{ReferenceDataId, RequestId, Version};
    use convex_engine::market_data_sets::GroupInForce;
    use convex_engine::ports::reference_master::{MasterKey, ReferenceLookup};
    use convex_engine::ports::reference_repository::ReferenceCommand;
    let setup = support::setup().await;
    let repository = setup.storage.bonds.as_ref();
    let commit = |key: &str, changes: Vec<Value>, at: &str| {
        let command = ReferenceCommand {
            idempotency_key: RequestId::new(key).unwrap(),
            changes: vec![],
            master_changes: changes
                .into_iter()
                .map(|change| serde_json::from_value(change).unwrap())
                .collect(),
        };
        let at = support::fixture::time(at);
        async move {
            repository.commit(&command, at).await.unwrap();
        }
    };
    // The group, without the set that reads it.
    let group = calibrated_resources()
        .into_iter()
        .filter(|change| change["definition"]["kind"] != "market_data_set")
        .collect();
    commit("usd-group", group, "2025-06-01T00:00:00Z").await;
    let mut revision = calibrated_resources().remove(0);
    let usny = &mut revision["definition"]["definition"];
    usny["coverage_from"] = json!("1850-01-01");
    usny["effective"]["from"] = json!("2026-01-01T00:00:00Z");
    revision["expected_version"] = json!(1);
    commit("usny-revised", vec![revision], "2025-09-01T00:00:00Z").await;

    let read = |as_of: &str, known_at: &str| {
        let lookup = ReferenceLookup {
            as_of: support::fixture::time(as_of),
            known_at: support::fixture::time(known_at),
        };
        async move {
            let id = ReferenceDataId::new("USD").unwrap();
            let group = GroupInForce::read(repository, &id, lookup)
                .await
                .unwrap()
                .unwrap();
            let references = group.references(repository, lookup).await.unwrap();
            let usny = MasterKey::Calendar(ReferenceDataId::new("USNY").unwrap());
            let read: Vec<Version> = references
                .keys()
                .filter(|(key, _)| *key == usny)
                .map(|(_, version)| *version)
                .collect();
            read
        }
    };
    let version = |v| vec![Version::new(v).unwrap()];
    // Before the revision starts, and once it has.
    let winter = "2025-12-01T00:00:00Z";
    assert_eq!(read(winter, winter).await, version(1));
    let summer = "2026-06-01T00:00:00Z";
    assert_eq!(read(summer, summer).await, version(2));
    // A cutoff before the revision was recorded, as a set frozen then reads.
    assert_eq!(read(summer, "2025-08-01T00:00:00Z").await, version(1));
}
