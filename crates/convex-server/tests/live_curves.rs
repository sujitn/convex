//! Curves a Live server builds from the observations of the market data set it reads: a
//! posted observation moves a bond's spread over the curve, and its result names the curve
//! version it read; a group that cannot be built leaves the others' bonds priced; a commit
//! of a curve's definition builds its group again; and once no group is in force, the bond
//! is valued again without its curve. A calibrated group is fitted off the runtime's loop,
//! and a bond prices on its capture; a holiday table approved for its calendar reaches the
//! curve, and so does the table's revision. A bond's own calendar approved as a holiday
//! table prices the bond, and the table's revision prices it from the instant it takes
//! effect. A runtime fits every calibrated group its curves come from, and a tick in one
//! leaves the others' captures and their bonds alone. A EUR curve under USD collateral is
//! fitted in the calibrated group, and fitted again when the EURUSD spot ticks. A group that
//! observes the day's own term rate is indicative until its fixing is posted, and its next
//! fit reads it. A request priced now, by any route, prices on the curves the runtime built,
//! native or fitted, and is refused where they cannot be built; one that names its cutoff
//! reads the store.
#[allow(dead_code)] // This suite grants through it, and calls a running server.
#[path = "support/approval_routes.rs"]
mod approval_routes;
#[path = "support/cross_currency_resources.rs"]
mod cross_currency_resources;
#[allow(dead_code)] // This suite uses the issuer and policy subset.
#[path = "support/access_fixture.rs"]
mod fixture;
#[path = "support/live_server.rs"]
mod live_server;
#[path = "../../convex-engine/tests/support/products.rs"]
mod products;
#[path = "../../convex-engine/tests/support/runtime_setup.rs"]
mod support;
#[path = "support/term_rate_resources.rs"]
mod term_rate_resources;

use convex_core::contracts::{InstrumentId, RequestId, Version};
use convex_engine::ports::{
    configuration::InstrumentPin,
    quote_event::{QuoteEvent, QuoteField},
    reference_data::BondReferenceData,
    reference_master::{CallStyle, SUPPORTED_BOND_CALENDAR_RULES},
    reference_repository::{ReferenceChange, ReferenceCommand},
};
use convex_engine::RuntimePlan;
use convex_server::access::identity::{AccessMode, AccessSettings, TlsBoundary};
use convex_server::access::*;
use convex_server::ServerConfig;
use cross_currency_resources::{
    eur_under_usd_resources, linked_eur_under_usd_resources, observable, quotes_with_spot,
    EUR_UNDER_USD, FX_SPOT, LINKED_GROUPS,
};
use live_server::{
    activate_client_tiers, built_curve_live_setup, calibrated_curve_live_setup,
    configured_curve_live_setup, master_change as change, number, stamp, Running, OVERRIDE_SET,
};
use reqwest::{Method, StatusCode};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::time::Duration;
use term_rate_resources::{published_rate, term_rate_resources, QUOTES, TERM_RATE};

const BOND: &str = "BOND-001";
const HOUR: Duration = Duration::from_secs(3_600);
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
    let is_bonds = result["provenance"]["subject"]["instrument_id"] == BOND;
    is_bonds.then(|| fixture_curve_version(result)).flatten()
}

/// The version of `USD-FIXTURE` that `result` names, whichever bond it values.
fn fixture_curve_version(result: &Value) -> Option<u64> {
    result["provenance"]["input_versions"]
        .as_array()?
        .iter()
        .find(|input| input["kind"] == "curve" && input["id"] == "USD-FIXTURE")?["version"]
        .as_u64()
}

/// What `read` finds first in a result of the bond over its curve at a version other than
/// `previous`, and that version.
async fn read_after<T>(
    server: &Running,
    previous: Option<u64>,
    read: impl Fn(&Value) -> Option<T>,
) -> (T, u64) {
    server
        .wait_for_result(|record| {
            let result = &record["result"];
            let version = curve_version(result).filter(|v| Some(*v) != previous)?;
            Some((read(result)?, version))
        })
        .await
}

/// The bond's first Z-spread over its curve at a version other than `previous`, and that
/// version.
async fn priced_after(server: &Running, previous: Option<u64>) -> (f64, u64) {
    read_after(server, previous, |result| {
        result["results"]["z_spread_mid"]["value"]["value"].as_f64()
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

    // `D.OTHER`'s node is never observed, so its group is never built; the bond's is.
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
        "expires_at": stamp(HOUR),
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
    let until = stamp(Duration::ZERO);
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

/// Group `group_id` of the curves the runtime builds, and the server's time.
async fn live_group(server: &Running, group_id: &str) -> (Value, String) {
    let path = "/api/v1/runtime/curves";
    let (status, reply) = server.send(Method::GET, path, None).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(reply["set_id"], OVERRIDE_SET, "{reply}");
    let mut groups = reply["groups"].as_array().unwrap().iter();
    let group = groups.find(|group| group["curve_group_id"] == group_id);
    let evaluated_at = reply["evaluated_at"].as_str().unwrap();
    (group.unwrap().clone(), evaluated_at.to_owned())
}

/// The route shows the curve the bond's result names, what each node read and the rates to
/// draw, and why a group has no curves; then a shift beside the values it moves.
#[tokio::test]
async fn the_route_shows_what_each_curve_is_built_from_and_its_rates() {
    let (_dir, config) = built_curve_live_setup().await;
    let server = Running::start(config).await;
    server.commit("live-curves", resources()).await;
    let prices = live_server::images(&[support::fixture::quote_requirement().key], 1, "99.25");
    let posted = server.post_quotes(prices).await;
    assert_eq!(posted.status(), StatusCode::ACCEPTED);
    let observed = [(ONE_YEAR, "0.04"), (TEN_YEAR, "0.05")];
    server.observe(SOURCE, 1, 0, &observed).await;
    let (_, version) = priced_after(&server, None).await;

    let (group, evaluated_at) = live_group(&server, "USD").await;
    assert_eq!(group["status"], "built", "{group}");
    assert!(group["values_read_at"].as_str().unwrap() <= evaluated_at.as_str());
    let curve = &group["curves"][0];
    assert_eq!(curve["curve_id"], "USD-FIXTURE");
    assert_eq!(curve["built"]["version"], version, "{curve}");
    assert_eq!(curve["built"]["quality"], "Valid");
    let nodes = curve["nodes"].as_array().unwrap();
    assert_eq!(nodes.len(), observed.len(), "{curve}");
    for (node, (key, value)) in nodes.iter().zip(observed) {
        assert_eq!(node["market_data_key"], key);
        assert_eq!(node["observed"]["source"], SOURCE);
        assert_eq!(node["observed"]["mid"], value);
        assert_eq!(node["quote"], value);
        assert_eq!(node["unit"], "decimal_rate");
        assert!(
            node["override"].is_null() && node["omission"].is_null(),
            "{node}"
        );
    }
    let rates = curve["built"]["rates"].as_array().unwrap();
    assert_eq!(rates.len(), 40, "every quarter of ten years");
    for (rates, (tenor, zero_rate)) in [&rates[3], &rates[39]]
        .into_iter()
        .zip([(1.0, 0.04), (10.0, 0.05)])
    {
        assert_eq!(rates["tenor"], tenor);
        assert!(
            (number(&rates["zero_rate"]) - zero_rate).abs() < 1e-12,
            "{rates}"
        );
        let discount = f64::exp(-zero_rate * tenor);
        assert!(
            (number(&rates["discount_factor"]) - discount).abs() < 1e-12,
            "{rates}"
        );
    }
    // `D.OTHER`'s one node is never observed: its group says so, and lists it.
    let (other, _) = live_group(&server, "OTHER").await;
    assert_eq!(other["status"], "failed", "{other}");
    assert!(other["reason"].as_str().unwrap().contains(OTHER), "{other}");
    let no_value = json!({"kind": "no_value", "market_data_key": OTHER});
    assert_eq!(other["curves"][0]["nodes"][0]["omission"], no_value);

    let shift = json!({
        "set_id": OVERRIDE_SET, "target": {"kind": "curve_shift", "curve_id": "USD-FIXTURE"},
        "value": {"value": "25", "unit": "spread_basis_points"},
        "reason": "price_verification", "note": "a desk shift", "expires_at": stamp(HOUR),
    });
    server.put("/api/v1/market/overrides", &shift).await;
    let (_, shifted_version) = priced_after(&server, Some(version)).await;
    let (group, _) = live_group(&server, "USD").await;
    let curve = &group["curves"][0];
    assert_eq!(curve["built"]["version"], shifted_version);
    assert_eq!(
        curve["shift"]["definition"]["value"]["value"], "25",
        "{curve}"
    );
    assert_eq!(curve["nodes"][0]["observed"]["mid"], "0.04");
    assert_eq!(curve["nodes"][0]["quote"], "0.0425");
    server.stop().await;
}

const OVERRIDES: &str = "/api/v1/market/overrides";
const PROPOSE: &str = "/api/v1/market/overrides/propose";
const TRIAL: &str = "/api/v1/market/overrides/trial";

/// Commit `resources`, which define the bond's fitted curve, and quote the bond on it, with no
/// OIS observed yet.
async fn commit_fitted_group(server: &Running, mut resources: Vec<Value>) {
    resources.push(set(1, &["USD"]));
    server.commit("calibrated-curves", resources).await;
    let prices = live_server::images(&[support::fixture::quote_requirement().key], 1, "99.25");
    let posted = server.post_quotes(prices).await;
    assert_eq!(posted.status(), StatusCode::ACCEPTED);
}

/// An override of the OIS `key` as `rate`, until an hour from now.
fn ois_override(key: &str, rate: &str) -> Value {
    json!({
        "set_id": OVERRIDE_SET, "target": {"kind": "observation", "market_data_key": key},
        "value": {"value": rate, "unit": "decimal_rate"},
        "reason": "source_error", "note": "the feed's rate is wrong", "expires_at": stamp(HOUR),
    })
}

/// Why no zero rate fits the curve to a 1Y OIS at 500%.
const UNFITTED: &str =
    "curve USD-FIXTURE cannot be fitted to 1Y: no zero rate from -0.08 to 0.15 gives its quote";

/// A trial shows the curves an override would move and sets nothing. One that leaves a built
/// group without curves is refused however it is submitted, and at approval, naming the
/// instrument; the routes' other checks answer as they do without a curve.
#[tokio::test]
async fn an_override_is_tried_on_the_live_curves_and_refused_where_it_breaks_one() {
    let (_dir, config) = calibrated_curve_live_setup().await;
    let server = Running::start(config).await;
    commit_fitted_group(&server, calibrated_resources()).await;
    let (one_year, _) = OIS[0];
    let try_rate = async |rate: &str| {
        let request = ois_override(one_year, rate);
        let (status, reply) = server.send(Method::POST, TRIAL, Some(&request)).await;
        assert_eq!(status, StatusCode::OK, "{reply}");
        reply
    };
    let assert_refused = |(status, body): (StatusCode, Value)| {
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(body["code"], "OVERRIDE_BREAKS_CURVE", "{body}");
        let why = body["error"].as_str().unwrap();
        assert!(why.contains(UNFITTED), "{why}");
    };

    // The group is not built yet, so there is nothing for a far-off rate to break.
    assert_eq!(try_rate("5").await["broken_group"], Value::Null);
    let broken = ois_override(one_year, "5");
    let (status, proposal) = server
        .send_with(Method::POST, PROPOSE, "open", None, Some(&broken))
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{proposal}");

    server.observe(SOURCE, 1, 0, &ois_at("0.034")).await;
    let (_, version) = priced_after(&server, None).await;
    let (open, _) = live_group(&server, "USD").await;

    // By the time it is approved it would break the curve: it stays open.
    let named = json!({"set_id": broken["set_id"], "target": broken["target"]});
    let close = async |action: &str| {
        let path = format!("{OVERRIDES}/{action}");
        server
            .send_with(Method::POST, &path, action, Some(1), Some(&named))
            .await
    };
    assert_refused(close("approve").await);
    let held = format!("{OVERRIDES}?set_id={OVERRIDE_SET}");
    let (_, listed) = server.send(Method::GET, &held, None).await;
    assert_eq!(listed["proposals"].as_array().unwrap().len(), 1, "{listed}");
    assert_eq!(listed["overrides"], json!([]));
    let (status, body) = close("withdraw").await;
    assert_eq!(status, StatusCode::OK, "{body}");

    for (method, path) in [(Method::PUT, OVERRIDES), (Method::POST, PROPOSE)] {
        let reply = server.send_with(method, path, "broken", None, Some(&broken));
        assert_refused(reply.await);
    }
    let trial = try_rate("5").await;
    assert_eq!(trial["broken_group"]["curve_group_id"], "USD", "{trial}");
    let group = &trial["groups"][0];
    assert_eq!(group["before"], open);
    assert_eq!(group["after"]["status"], "failed", "{trial}");

    // A rate the curve fits: shown, and not set.
    let trial = try_rate("0.05").await;
    assert_eq!(trial["broken_group"], Value::Null, "{trial}");
    assert_eq!(trial["groups"].as_array().unwrap().len(), 1);
    let group = &trial["groups"][0];
    assert_eq!(group["before"], open);
    let node = &group["after"]["curves"][0]["nodes"][0];
    assert_eq!(
        (&node["quote"], &node["observed"]["mid"]),
        (&json!("0.05"), &json!("0.034"))
    );
    assert_eq!(node["override"]["version"], 1, "{node}");
    assert_eq!(live_group(&server, "USD").await.0, open);

    // Set, it is the curve tried; a retry is the same answer, and it can be ended early.
    let fitted = ois_override(one_year, "0.05");
    let put = async |key: &str, version, body: &Value| {
        server
            .send_with(Method::PUT, OVERRIDES, key, version, Some(body))
            .await
    };
    let (status, set) = put("fitted", None, &fitted).await;
    assert_eq!(status, StatusCode::CREATED, "{set}");
    priced_after(&server, Some(version)).await;
    let (group_set, _) = live_group(&server, "USD").await;
    let rates = |group: &Value| group["curves"][0]["built"]["rates"].clone();
    assert_eq!(rates(&group_set), rates(&trial["groups"][0]["after"]));
    assert_eq!(
        put("fitted", None, &fitted).await,
        (StatusCode::CREATED, set)
    );
    let mut ended = fitted;
    ended["expires_at"] = json!(stamp(Duration::from_secs(60)));
    let (status, body) = put("ended", Some(1), &ended).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // What the routes refuse without a curve, they refuse with their own answer.
    let mut in_percent = ois_override("ois:USD.SOFR:2Y", "500");
    in_percent["value"]["unit"] = json!("percent_rate");
    let mut no_node = ois_override(one_year, "5");
    no_node["target"] = json!({"kind": "curve_node", "curve_id": "USD-FIXTURE", "label": "30Y"});
    for refused in [in_percent, no_node] {
        let (status, body) = put("refused", None, &refused).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    }
    // An invalid request is refused before its rate is tried.
    for (field, invalid) in [
        ("expires_at", stamp(31 * 24 * HOUR)),
        ("expires_at", "2026-01-01T00:00:00Z".to_owned()),
        ("note", " ".to_owned()),
    ] {
        let mut request = ois_override(one_year, "5");
        request[field] = json!(invalid);
        let tried = server.send(Method::POST, TRIAL, Some(&request)).await;
        for (status, body) in [tried, put("refused", Some(2), &request).await] {
            assert_eq!(status, StatusCode::BAD_REQUEST, "{field}: {body}");
            assert_eq!(body["code"], "INVALID_INPUT", "{field}: {body}");
        }
    }
    server.stop().await;
}

/// A refusal says what broke to a trader who may override the group's curves, and only that
/// something did to one who may override the observation alone.
#[tokio::test]
async fn a_refusal_names_a_curve_only_to_a_trader_who_may_override_it() {
    let (_dir, config) = calibrated_curve_live_setup().await;
    let (one_year, _) = OIS[0];
    let (_issuer, mut server) = with_grants(config, |issuer| {
        let mut grants = calendar_writers(issuer);
        grants.extend(every_grant(issuer, "curve-trader", &[Role::Trader]));
        let mut narrow = every_grant(issuer, "rate-trader", &[Role::Trader]);
        let observable = vec![one_year.to_owned()];
        narrow[0].resources = [(ResourceKind::Observable, observable)].into();
        grants.extend(narrow);
        grants
    })
    .await;
    let holidays = weekdays(chrono::NaiveDate::from_ymd_opt(1950, 1, 2).unwrap(), 1);
    approved(&server, &usny_table(&holidays), None, 1).await;
    server.client = client_of("writer-a");
    commit_fitted_group(&server, sofr_resources()).await;
    server.observe(SOURCE, 1, 0, &ois_at("0.034")).await;
    priced_after(&server, None).await;

    let broken = ois_override(one_year, "5");
    let put = (Method::PUT, OVERRIDES);
    for (trader, is_named) in [("curve-trader", true), ("rate-trader", false)] {
        let (status, body) = decide(&server, trader, put.clone(), trader, None, &broken).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{trader}: {body}");
        let why = body["error"].as_str().unwrap();
        assert_eq!(why.contains(UNFITTED), is_named, "{trader}: {why}");
        assert_eq!(why.contains("USD"), is_named, "{trader}: {why}");
    }
    server.stop().await;
}

/// The SIFMA calendar, the SOFR index and its OIS convention; for each OIS tenor in years its
/// observable and binding to [`SOURCE`]; the bond's curve fitted to them as group `USD`,
/// with the zero-basis SOFR projection fitted with it.
fn calibrated_resources() -> Vec<Value> {
    let usny = change(
        None,
        "calendar",
        json!({
            "calendar_id": "USNY", "code": "sifma", "rule_version": SUPPORTED_BOND_CALENDAR_RULES,
            "coverage_from": "1900-01-01", "coverage_until": "2100-12-31",
        }),
    );
    let mut changes = vec![usny];
    changes.extend(sofr_resources());
    changes
}

/// SOFR, its OIS convention and the OIS of [`OIS`], each reading the calendar USNY by id,
/// and the group of [`calibrated_group`].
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
    changes.extend(ois_observables(&OIS));
    changes.extend(calibrated_group("USD", "USD-FIXTURE", "P.SOFR", &OIS));
    changes
}

/// Each OIS of `swaps`, a key and its tenor in years, bound to [`SOURCE`].
fn ois_observables(swaps: &[(&str, u32)]) -> Vec<Value> {
    let ois = |(key, years): &(&str, u32)| {
        let kind = json!({"kind": "ois", "rate_index_id": "USD.SOFR"});
        let schedule = json!({"kind": "spot", "tenor": {"Years": years}});
        let observable = observable(key, kind, Some(schedule), "USD-SOFR-OIS", "decimal_rate");
        [observable, binding(key)]
    };
    swaps.iter().flat_map(ois).collect()
}

/// Group `group_id` of `discount_id`, fitted to `swaps`, each an OIS key and its tenor in
/// years, and the zero-basis SOFR projection `projection_id` fitted with it.
fn calibrated_group(
    group_id: &str,
    discount_id: &str,
    projection_id: &str,
    swaps: &[(&str, u32)],
) -> Vec<Value> {
    let nodes: Vec<Value> = swaps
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

/// The input versions of the bond's result over its curve at `version`.
async fn inputs_at(server: &Running, version: u64) -> Value {
    server
        .wait_for_result(|record| {
            let result = &record["result"];
            (curve_version(result) == Some(version))
                .then(|| result["provenance"]["input_versions"].clone())
        })
        .await
}

/// The input `id` of `kind` that `inputs` name, if any.
fn named_input<'a>(inputs: &'a Value, kind: &str, id: &str) -> Option<&'a Value> {
    inputs
        .as_array()
        .unwrap()
        .iter()
        .find(|input| input["kind"] == kind && input["id"] == id)
}

/// Whether `inputs` name the input `id` of `kind`.
fn is_named(inputs: &Value, kind: &str, id: &str) -> bool {
    named_input(inputs, kind, id).is_some()
}

#[tokio::test]
async fn a_calibrated_group_is_fitted_off_the_loop_and_a_bond_prices_on_its_capture() {
    let (_dir, config) = calibrated_curve_live_setup().await;
    let server = Running::start(config).await;
    commit_fitted_group(&server, calibrated_resources()).await;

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
    let inputs = inputs_at(&server, second_version).await;
    assert!(is_named(&inputs, "calibration", "USD"), "{inputs}");
    assert!(is_named(&inputs, "curve", "P.SOFR"), "{inputs}");

    // Each fit is timed on its path, and each tick records how old its capture is.
    let metrics = server.metrics().await;
    for name in [
        "convex_curve_build_seconds_count{path=\"live_fit\"}",
        "convex_live_capture_age_seconds_count",
    ] {
        assert!(metrics.lines().any(|line| line.starts_with(name)), "{name}");
    }

    // Once the set reads another calibrated group, of curves the runtime does not require,
    // the bond's group is fitted again and that one is not built.
    let mut other = calibrated_group("AAA", "D.AAA", "P.AAA", &OIS);
    other.push(set(2, &["AAA", "USD"]));
    server.commit("another-calibrated-group", other).await;
    let (_, third_version) = priced_after(&server, Some(second_version)).await;
    let inputs = inputs_at(&server, third_version).await;
    assert!(is_named(&inputs, "calibration", "USD"), "{inputs}");
    assert!(!is_named(&inputs, "calibration", "AAA"), "{inputs}");
    server.stop().await;
}

/// A runtime fits both calibrated groups its curves come from, each a capture of its own. A
/// tick of the second group's swap fits it alone: the bond, which reads the first, is not
/// valued again, and its next value reads the first group's capture beside the new one.
#[tokio::test]
async fn a_tick_in_one_calibrated_group_leaves_the_others_capture_and_bond_alone() {
    const THREE_YEAR: &str = "ois:USD.SOFR:3Y";
    let (_dir, config) = configured_curve_live_setup(
        Vec::new(),
        |pricing| pricing.analytics_curves.government_curve = Some("D.GOV".into()),
        &[],
    )
    .await;
    let server = Running::start(config).await;
    let mut resources = calibrated_resources();
    resources.extend(ois_observables(&[(THREE_YEAR, 3)]));
    resources.extend(calibrated_group(
        "GOV",
        "D.GOV",
        "P.GOV",
        &[(THREE_YEAR, 3)],
    ));
    resources.push(set(1, &["USD", "GOV"]));
    server.commit("two-calibrated-groups", resources).await;
    let prices = live_server::images(&[support::fixture::quote_requirement().key], 1, "99.25");
    assert_eq!(
        server.post_quotes(prices).await.status(),
        StatusCode::ACCEPTED
    );
    // The bond's result once it names both captures: its curve's version, and each capture's.
    let versions = |record: &Value| {
        let result = &record["result"];
        let inputs = &result["provenance"]["input_versions"];
        let capture = |group_id| named_input(inputs, "calibration", group_id)?["version"].as_u64();
        Some((curve_version(result)?, capture("USD")?, capture("GOV")?))
    };
    let at_quote = |sequence: u64| {
        move |record: &Value| {
            let is_priced_on = record["quote_input"]["observation"]["sequence"] == sequence;
            is_priced_on.then(|| versions(record)).flatten()
        }
    };

    // The second group is fitted first, so the first one's fit values the bond on both.
    let unfitted = server.runtime().await["snapshot_id"].clone();
    server.observe(SOURCE, 1, 0, &[(THREE_YEAR, "0.036")]).await;
    server
        .wait_for_runtime(|runtime| runtime["snapshot_id"] != unfitted)
        .await;
    server.observe(SOURCE, 2, 0, &ois_at("0.034")).await;
    let (curve, usd, gov) = server.wait_for_result(at_quote(1)).await;

    // The second group's swap ticks: a later snapshot holds its new capture, and no result
    // is made.
    let before = server.wait_ready().await;
    server.observe(SOURCE, 3, 0, &[(THREE_YEAR, "0.046")]).await;
    let after = server
        .wait_for_runtime(|runtime| runtime["snapshot_id"] != before["snapshot_id"])
        .await;
    assert_eq!(after["revision"], before["revision"]);

    // The bond's next value reads the first group's capture as it was, and the new one.
    let prices = live_server::images(&[support::fixture::quote_requirement().key], 2, "99.5");
    assert_eq!(
        server.post_quotes(prices).await.status(),
        StatusCode::ACCEPTED
    );
    let (later_curve, later_usd, later_gov) = server.wait_for_result(at_quote(2)).await;
    assert_eq!((later_curve, later_usd), (curve, usd));
    assert!(later_gov > gov, "{later_gov} {gov}");
    server.stop().await;
}

/// A EUR curve under USD collateral is fitted Live in the one calibrated group, beside the USD
/// curve the bond prices on. A tick of the EURUSD spot alone fits the group again: the bond's
/// result names the new capture, and its spread over the USD curve, which the spot does not
/// move, holds.
#[tokio::test]
async fn a_eur_curve_under_usd_collateral_is_fitted_live_and_again_on_a_spot_tick() {
    let (_dir, config) = calibrated_curve_live_setup().await;
    let server = Running::start(config).await;
    commit_fitted_group(
        &server,
        eur_under_usd_resources(SOURCE, "USD", "USD-FIXTURE"),
    )
    .await;

    server
        .observe_in_units(SOURCE, 1, 0, &quotes_with_spot("1.10"))
        .await;
    let (first_spread, first_version) = priced_after(&server, None).await;
    let inputs = inputs_at(&server, first_version).await;
    assert!(is_named(&inputs, "calibration", "USD"), "{inputs}");
    assert!(is_named(&inputs, "curve", EUR_UNDER_USD), "{inputs}");

    server
        .observe_in_units(SOURCE, 2, 0, &[(FX_SPOT, "1.12", "exchange_rate")])
        .await;
    let (second_spread, second_version) = priced_after(&server, Some(first_version)).await;
    assert!(second_version > first_version);
    assert!(
        (second_spread - first_spread).abs() < 1e-9,
        "{second_spread} {first_spread}"
    );
    // The bond's result names a later capture.
    let capture_version = |inputs: &Value| {
        named_input(inputs, "calibration", "USD")
            .and_then(|input| input["version"].as_u64())
            .expect("a live price names its group's capture")
    };
    let later = inputs_at(&server, second_version).await;
    assert!(
        capture_version(&later) > capture_version(&inputs),
        "{later}"
    );
    assert!(is_named(&later, "curve", EUR_UNDER_USD), "{later}");
    server.stop().await;
}

/// A group whose swap observes the day's own term rate is fitted while its fixing is late, and
/// the bond is as good as before it was due. The runtime's health lists the fixing until it is
/// posted through its route and the next fit reads it, and is ready throughout.
#[tokio::test]
async fn a_posted_fixing_is_read_by_the_next_live_fit() {
    let (_dir, config) = calibrated_curve_live_setup().await;
    let server = Running::start(config).await;
    commit_fitted_group(&server, term_rate_resources(SOURCE, "USD", "USD-FIXTURE")).await;
    let quality = |result: &Value| Some(result["quality"].clone());
    server.observe(SOURCE, 1, 0, &QUOTES).await;
    let (quality_before, version) = read_after(&server, None, quality).await;
    assert_eq!(quality_before, "Valid");
    let is_late = |runtime: &Value| runtime["late_fixings"] != json!([]);
    let runtime = server.wait_for_runtime(is_late).await;
    assert_eq!(runtime["ready"], true);
    let late = &runtime["late_fixings"][0];
    assert_eq!(late["index_id"], TERM_RATE);
    assert_eq!(late["stand_in"], "projected");

    let observed_on = late["observation_date"].as_str().unwrap();
    let published = published_rate(observed_on);
    let path = "/api/v1/analytics/fixings";
    let (status, body) = server.send(Method::POST, path, Some(&published)).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    server.observe(SOURCE, 2, 0, &QUOTES).await;
    let (quality_after, later) = read_after(&server, Some(version), quality).await;
    assert_eq!(quality_after, "Valid");
    assert!(later > version);
    let runtime = server.wait_for_runtime(|runtime| !is_late(runtime)).await;
    assert_eq!(runtime["ready"], true);
    server.stop().await;
}

/// A server whose bond is funded into EUR, on the curves of `resources`: its yield-yield
/// spread reads the USD curves, and its basis and cross-currency spread the EUR ones too.
/// The set reads `groups`, and the bond's price is posted.
async fn eur_funded_bond(resources: Vec<Value>, groups: &[&str]) -> (tempfile::TempDir, Running) {
    let (dir, config) = configured_curve_live_setup(
        resources,
        |pricing| {
            let collateral = json!({"id": "usd-csa", "version": 1});
            pricing.analytics_curves.swap_curve = Some("P.SOFR".into());
            pricing.dated_swap = serde_json::from_value(json!({
                "convention_id": "USD.SOFR-OIS", "collateral_agreement": collateral,
            }))
            .unwrap();
            pricing.cross_currency_basis = serde_json::from_value(json!({
                "convention_id": "EURUSD-XCCY", "collateral_agreement": collateral,
                "bond_discount_curve": "USD-FIXTURE", "funding_discount_curve": EUR_UNDER_USD,
                "funding_projection_curve": "P.ESTR",
            }))
            .unwrap();
        },
        &[
            "asw_yield_yield_mid",
            "xccy_asw_yield_yield_mid",
            "xccy_funding_leg_basis_mid",
        ],
    )
    .await;
    activate_client_tiers(&dir.path().join("inputs.redb"), json!([])).await;
    let server = Running::start(config).await;
    server.commit("read-the-groups", vec![set(1, groups)]).await;
    let prices = live_server::images(&[support::fixture::quote_requirement().key], 1, "99.25");
    assert_eq!(
        server.post_quotes(prices).await.status(),
        StatusCode::ACCEPTED
    );
    (dir, server)
}

/// The yield-yield spread, the basis and the cross-currency spread of [`eur_funded_bond`].
fn spreads(result: &Value) -> Option<(f64, f64, f64)> {
    let read = |name: &str| result["results"][name]["value"]["value"].as_f64();
    let basis = read("xccy_funding_leg_basis_mid")?;
    let spread = read("xccy_asw_yield_yield_mid")?;
    Some((read("asw_yield_yield_mid")?, basis, spread))
}

/// A bond funded into EUR reads the calibrated group's EUR curve in its basis swap alone. A
/// tick of the EURUSD spot moves the basis and the cross-currency spread together, and
/// leaves its yield-yield spread, on the USD curves, where it was.
#[tokio::test]
async fn a_spot_tick_moves_a_bonds_cross_currency_spread_and_not_its_yield_yield_one() {
    let resources = eur_under_usd_resources(SOURCE, "USD", "USD-FIXTURE");
    let (_dir, server) = eur_funded_bond(resources, &["USD"]).await;
    server
        .observe_in_units(SOURCE, 1, 0, &quotes_with_spot("1.10"))
        .await;
    let ((yield_yield, basis, spread), version) = read_after(&server, None, spreads).await;
    // The group's basis swaps are quoted at -10 and -12 basis points either side.
    assert!((-13.0..-9.0).contains(&basis), "{basis}");
    assert!((yield_yield + basis - spread).abs() < 2e-4);

    server
        .observe_in_units(SOURCE, 2, 0, &[(FX_SPOT, "1.30", "exchange_rate")])
        .await;
    let ((later_yield_yield, later_basis, later_spread), _) =
        read_after(&server, Some(version), spreads).await;
    assert!((later_yield_yield - yield_yield).abs() < 1e-9);
    let moved = later_basis - basis;
    assert!(moved.abs() > 1e-3, "{basis} to {later_basis}");
    assert!((later_spread - spread - moved).abs() < 2e-4);
    server.stop().await;
}

/// The bond's cross-currency spread on three linked groups: the EUR curve under USD
/// collateral in a group on the USD and the €STR ones. A tick of the EURUSD spot fits its own
/// group again and leaves the captures beneath it, which the bond's result names too, at
/// their versions. An indicative spot makes what reads that curve indicative, and leaves the
/// bond's other measures valid.
#[tokio::test]
async fn a_spot_tick_leaves_the_groups_beneath_a_bonds_eur_curve_alone() {
    let resources = linked_eur_under_usd_resources(SOURCE, "USD-FIXTURE");
    let (_dir, server) = eur_funded_bond(resources, &LINKED_GROUPS).await;
    let [usd, eur, under_usd] = LINKED_GROUPS;
    let captured = |result: &Value| {
        let inputs = &result["provenance"]["input_versions"];
        let version = |id| named_input(inputs, "calibration", id)?["version"].as_u64();
        Some([version(usd)?, version(eur)?, version(under_usd)?])
    };
    let qualities = |result: &Value| {
        let quality = |name: &str| result["results"][name]["quality"].clone();
        [
            quality("asw_yield_yield_mid"),
            quality("xccy_funding_leg_basis_mid"),
            quality("xccy_asw_yield_yield_mid"),
        ]
    };
    let read = |result: &Value| Some((spreads(result)?, captured(result)?, qualities(result)));

    server
        .observe_in_units(SOURCE, 1, 0, &quotes_with_spot("1.10"))
        .await;
    let ((spreads, versions, quality), _) = read_after(&server, None, read).await;
    assert_eq!(quality, ["Valid"; 3]);

    // `read_after` waits for a new version of the USD curve, which a spot tick does not make.
    let after_spot = |previous: u64| {
        let server = &server;
        async move {
            let pick = |record: &Value| {
                let read = read(&record["result"])?;
                (read.1[2] > previous).then_some(read)
            };
            server.wait_for_result(pick).await
        }
    };
    server
        .observe_in_units(SOURCE, 2, 0, &[(FX_SPOT, "1.30", "exchange_rate")])
        .await;
    let (moved, moved_versions, quality) = after_spot(versions[2]).await;
    assert_eq!(moved_versions[..2], versions[..2]);
    assert_eq!(quality, ["Valid"; 3]);
    assert_eq!(moved.0, spreads.0, "the USD measure reads the same capture");
    assert!((moved.1 - spreads.1).abs() > 1e-3);

    let spot = [(FX_SPOT, "1.30", "exchange_rate")];
    server
        .observe_at_quality(SOURCE, 3, 0, "indicative", &spot)
        .await;
    let (_, later_versions, quality) = after_spot(moved_versions[2]).await;
    assert_eq!(later_versions[..2], versions[..2]);
    assert_eq!(quality, ["Valid", "Indicative", "Indicative"]);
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

/// Calendar `calendar_id` as a stored table of `holidays`, covering `coverage_from` to
/// 2100, in force `from`.
fn calendar_table(
    calendar_id: &str,
    holidays: &[chrono::NaiveDate],
    coverage_from: &str,
    from: &str,
) -> Value {
    json!({
        "calendar_id": calendar_id, "weekend_days": ["saturday", "sunday"],
        "holidays": holidays, "coverage_from": coverage_from, "coverage_until": "2100-12-31",
        "effective": {"from": from, "until": null},
        "provenance": {"source": "fixture", "evidence_reference": "live-server"},
    })
}

/// USNY as a stored table of `holidays`, covering 1950 to 2100, in force from 2025.
fn usny_table(holidays: &[chrono::NaiveDate]) -> Value {
    calendar_table("USNY", holidays, "1950-01-01", "2025-01-01T00:00:00Z")
}

/// `count` weekdays from `from` on.
fn weekdays(from: chrono::NaiveDate, count: usize) -> Vec<chrono::NaiveDate> {
    use chrono::Datelike;
    from.iter_days()
        .filter(|day| day.weekday().num_days_from_monday() < 5)
        .take(count)
        .collect()
}

/// A Live server over `config` under required access, where `writer-a` and `writer-b` may
/// each write reference data and read results, so one proposes a calendar change and the
/// other approves it. The issuer must outlive the server.
async fn with_calendar_writers(config: ServerConfig) -> (fixture::IssuerFixture, Running) {
    with_grants(config, calendar_writers).await
}

fn calendar_writers(issuer: &fixture::IssuerFixture) -> Vec<Grant> {
    let writers = ["writer-a", "writer-b"].into_iter();
    writers
        .flat_map(|writer| every_grant(issuer, writer, &[Role::ReferenceWriter]))
        .collect()
}

/// `subject`'s grant of `roles`, and to read, on every resource.
fn every_grant(issuer: &fixture::IssuerFixture, subject: &str, roles: &[Role]) -> Vec<Grant> {
    let roles = [&[Role::Reader], roles].concat();
    let subjects = vec![(subject, IdentityKind::Human, roles)];
    let data = [DataScope::Reference, DataScope::Market, DataScope::Results];
    let every = [
        ResourceKind::Instrument,
        ResourceKind::Curve,
        ResourceKind::Source,
        ResourceKind::Observable,
    ]
    .map(|kind| (kind, vec!["*".to_owned()]));
    approval_routes::grants(issuer, subjects, &data, &BTreeMap::from(every))
}

/// A Live server over `config` under required access, whose callers hold `grants`. The issuer
/// must outlive the server.
async fn with_grants(
    mut config: ServerConfig,
    grants: impl FnOnce(&fixture::IssuerFixture) -> Vec<Grant>,
) -> (fixture::IssuerFixture, Running) {
    let issuer = fixture::IssuerFixture::start().await;
    let mut document = fixture::policy();
    document.grants = grants(&issuer);
    let policy_file = issuer.directory.path().join("policy.json");
    std::fs::write(&policy_file, serde_json::to_vec(&document).unwrap()).unwrap();
    config.access = AccessSettings {
        mode: AccessMode::Required,
        policy_file: Some(policy_file.to_str().unwrap().into()),
        introspection: Some(issuer.settings.clone()),
        cors_origins: vec![],
        tls_boundary: TlsBoundary::LocalOnly,
    };
    let server = Running::start(config).await;
    (issuer, server)
}

const CALENDARS: &str = "/api/v1/reference/calendars";
const APPROVE: &str = "/api/v1/reference/calendars/approve";

/// `subject`'s request to `path` under idempotency key `key`, replacing `version` where
/// one is named: its status and body.
async fn decide(
    server: &Running,
    subject: &str,
    (method, path): (Method, &str),
    key: &str,
    version: Option<u64>,
    body: &Value,
) -> (StatusCode, Value) {
    let mut request = client_of(subject)
        .request(method, format!("{}{path}", server.base))
        .header("idempotency-key", key)
        .json(body);
    if let Some(version) = version {
        request = request.header("if-match", format!("\"{version}\""));
    }
    let response = request.send().await.unwrap();
    let status = response.status();
    (status, response.json::<Value>().await.unwrap())
}

/// `calendar`, proposed by `writer-a` over `version` and approved by `writer-b` at its
/// proposal's `proposal_version`: the version committed.
async fn approved(
    server: &Running,
    calendar: &Value,
    version: Option<u64>,
    proposal_version: u64,
) -> u64 {
    let key = format!(
        "{}-{proposal_version}",
        calendar["calendar_id"].as_str().unwrap()
    );
    let (status, body) = decide(
        server,
        "writer-a",
        (Method::PUT, CALENDARS),
        &key,
        version,
        calendar,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let calendar_id = json!({"calendar_id": calendar["calendar_id"]});
    let approve = (Method::POST, APPROVE);
    let key = format!("{key}-approved");
    let (status, body) = decide(
        server,
        "writer-b",
        approve,
        &key,
        Some(proposal_version),
        &calendar_id,
    )
    .await;
    assert!(status.is_success(), "{status} {body}");
    body["version"].as_u64().unwrap()
}

#[tokio::test]
async fn an_approved_holiday_table_reaches_a_live_curve_and_so_does_its_revision() {
    let (_dir, config) = calibrated_curve_live_setup().await;
    let (_issuer, mut server) = with_calendar_writers(config).await;
    // The table at its bound: no holiday near today, so the curve's dates are weekdays.
    let first = weekdays(chrono::NaiveDate::from_ymd_opt(1950, 1, 2).unwrap(), 4096);
    assert_eq!(approved(&server, &usny_table(&first), None, 1).await, 1);

    server.client = client_of("writer-a");
    commit_fitted_group(&server, sofr_resources()).await;
    // A sloped curve, so a later start moves every pillar's rate whatever today's date.
    let sloped = [
        ("ois:USD.SOFR:1Y", "0.030"),
        ("ois:USD.SOFR:2Y", "0.034"),
        ("ois:USD.SOFR:5Y", "0.040"),
    ];
    server.observe(SOURCE, 1, 0, &sloped).await;
    let (first_spread, first_version) = priced_after(&server, None).await;
    // Grants on every curve, observable and source read the curves built, not the operator's.
    let (group, _) = live_group(&server, "USD").await;
    assert_eq!(group["status"], "built", "{group}");

    // Its revision closes the next five weekdays, so the OIS start later, and drops as many
    // of its earliest holidays: the curve is fitted again on it, with nothing else changed.
    let today = chrono::Utc::now().date_naive();
    let closed = weekdays(today.succ_opt().unwrap(), 5);
    let revised: Vec<_> = first[5..].iter().chain(&closed).copied().collect();
    assert_eq!(
        approved(&server, &usny_table(&revised), Some(1), 3).await,
        2
    );
    let (second_spread, second_version) = priced_after(&server, Some(first_version)).await;
    assert!(second_version > first_version);
    assert_ne!(second_spread, first_spread);
    server.stop().await;
}

/// The fixture bond's calendar as a stored table of `holidays`, covering 1900 to 2100 as its
/// compiled version does, in force `from`.
fn bond_calendar_table(holidays: &[chrono::NaiveDate], from: &str) -> Value {
    calendar_table("fixture-calendar", holidays, "1900-01-01", from)
}

/// The bond's first result valued on `version` of its calendar: its yield and the instant
/// it was valued at.
async fn valued_on_calendar(
    server: &Running,
    version: u64,
) -> (f64, chrono::DateTime<chrono::Utc>) {
    server
        .wait_for_result(|record| {
            let result = &record["result"];
            let provenance = &result["provenance"];
            let read = provenance["input_versions"]
                .as_array()?
                .iter()
                .find(|input| input["kind"] == "calendar" && input["id"] == "fixture-calendar")?;
            (read["version"].as_u64()? == version).then_some(())?;
            let ytm = result["results"]["ytm_mid"]["value"]["value"].as_f64()?;
            let valued_at = provenance["valuation_time"].as_str()?.parse().ok()?;
            Some((ytm, valued_at))
        })
        .await
}

#[tokio::test]
async fn a_bond_on_an_approved_holiday_table_is_priced_on_it_and_on_its_revision_from_its_start() {
    let (_dir, _, config) = live_server::live_setup().await;
    let (_issuer, mut server) = with_calendar_writers(config).await;
    server.client = client_of("writer-a");
    let prices = live_server::images(&[support::fixture::quote_requirement().key], 1, "99.25");
    assert_eq!(
        server.post_quotes(prices).await.status(),
        StatusCode::ACCEPTED
    );
    valued_on_calendar(&server, 1).await;

    // The bond's calendar becomes a table at its bound, none of its holidays in the bond's
    // life; the next tick reads it.
    let first = weekdays(chrono::NaiveDate::from_ymd_opt(1950, 1, 2).unwrap(), 4096);
    let table = bond_calendar_table(&first, "2025-01-01T00:00:00Z");
    assert_eq!(approved(&server, &table, Some(1), 1).await, 2);
    let (table_ytm, _) = valued_on_calendar(&server, 2).await;

    // A revision closing the bond's next coupon date, 15 January 2027, takes effect in two
    // seconds: the bond is valued again from then, with no quote since, and pays later.
    let from = (chrono::Utc::now() + chrono::TimeDelta::seconds(2))
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let coupon_date = chrono::NaiveDate::from_ymd_opt(2027, 1, 15).unwrap();
    let revised: Vec<_> = first[1..].iter().copied().chain([coupon_date]).collect();
    let revision = bond_calendar_table(&revised, &from);
    assert_eq!(approved(&server, &revision, Some(2), 3).await, 3);
    let (revised_ytm, valued_at) = valued_on_calendar(&server, 3).await;
    assert!(
        valued_at >= from.parse::<chrono::DateTime<chrono::Utc>>().unwrap(),
        "{valued_at} {from}"
    );
    assert_ne!(revised_ytm, table_ytm);
    server.stop().await;
}

/// A group's curves read a calendar named by id at their lookup: the version in force at its
/// instant and known by its cutoff, so a set frozen before a revision keeps the version it
/// read.
#[tokio::test]
async fn a_group_reads_its_calendar_at_the_lookup() {
    use convex_core::contracts::ReferenceDataId;
    use convex_core::Date;
    use convex_engine::market_data_sets::GroupInForce;
    use convex_engine::ports::reference_master::{MasterKey, ReferenceLookup};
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
    commit("usd-group", calibrated_resources(), "2025-06-01T00:00:00Z").await;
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
            let start = Date::from(lookup.as_of.datetime().date_naive());
            let references = group.references(repository, lookup, start).await.unwrap();
            let usny = MasterKey::Calendar(ReferenceDataId::new("USNY").unwrap());
            references.by_id[&usny].as_ref().unwrap().version
        }
    };
    let version = |v| Version::new(v).unwrap();
    // Before the revision starts, and once it has.
    let winter = "2025-12-01T00:00:00Z";
    assert_eq!(read(winter, winter).await, version(1));
    let summer = "2026-06-01T00:00:00Z";
    assert_eq!(read(summer, summer).await, version(2));
    // A cutoff before the revision was recorded, as a set frozen then reads.
    assert_eq!(read(summer, "2025-08-01T00:00:00Z").await, version(1));
}

/// Store the bond's curve at version 3, recorded now: 2% flat from `start`. No request priced
/// now may read it.
async fn store_curve(server: &Running, start: &str) {
    let now = stamp(Duration::ZERO);
    let rate = json!({"unit": "DecimalRate", "value": 0.02});
    let node = |date: &str| json!({"pillar": {"Date": date}, "quote": rate});
    let curve = json!({
        "schema_version": 1, "curve_id": "USD-FIXTURE", "version": 3,
        "source_time": now, "recorded_at": now, "source": "stored-marks",
        "model_id": "stored-marks-v1", "input_versions": [], "quality": "Valid",
        "max_age_ms": 600_000,
        "recipe": {
            "key": {"id": "USD-FIXTURE", "version": "3"},
            "reference_date": start, "currency": "USD", "time_basis": "Act360",
            "role": {"kind": "Discount", "collateral_currency": "USD"},
            "representation": {"ZeroRates": {"compounding": "Continuous"}},
            "interpolation": "FlatForward", "extrapolation": "FlatForward",
            "dependencies": [], "calibration": "Direct",
            "source": {"FlatForward": {"nodes": [node(start), node("2060-01-01")]}},
        },
    });
    let (status, body) = server
        .send(Method::POST, "/api/v1/curves", Some(&curve))
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
}

/// The fixture's bond with calls, at no notice, since these runtimes settle today and a call
/// whose notice has passed is not valued.
fn callable() -> BondReferenceData {
    let mut callable = products::callable(support::fixture::bond(), CallStyle::Bermudan);
    callable.instrument_id = convex_core::ids::InstrumentId::new(CALLABLE);
    callable.isin = Some("fixture-isin-call".into());
    callable.cusip = Some("fixture-cusip-call".into());
    let terms = callable.contractual_terms.as_mut().unwrap();
    terms.call_terms.as_mut().unwrap().notice_days = 0;
    callable
}

const CALLABLE: &str = "CALL-001";

/// Store [`callable`].
async fn store_callable(server: &Running) {
    let body = serde_json::to_value(callable()).unwrap();
    let (status, body) = server
        .send_with(Method::POST, "/api/v1/bonds", CALLABLE, None, Some(&body))
        .await;
    assert!(status.is_success(), "{status} {body}");
}

/// The fixture's bond paying 45 bp over the SOFR of [`sofr_resources`].
fn sofr_note() -> BondReferenceData {
    let mut note = products::frn_on(support::fixture::bond(), "USD.SOFR");
    note.instrument_id = convex_core::ids::InstrumentId::new(NOTE);
    note.isin = Some("fixture-isin-note".into());
    note.cusip = Some("fixture-cusip-note".into());
    note
}

const NOTE: &str = "FRN-001";

/// Add [`callable`] and [`sofr_note`] to the runtime of the server to start in `dir`: their
/// quotes at 99.25.
async fn add_callable_and_note(dir: &tempfile::TempDir) -> Vec<QuoteEvent> {
    let bonds = [callable(), sofr_note()];
    let create = |bond: &BondReferenceData| ReferenceChange::Create {
        bond: Box::new(bond.clone()),
    };
    let command = ReferenceCommand {
        idempotency_key: RequestId::new("callable-and-note").unwrap(),
        changes: bonds.iter().map(create).collect(),
        master_changes: vec![products::convention(&bonds[1])],
    };
    let database = dir.path().join("inputs.redb");
    let storage = convex_ext_redb::open_redb_storage(&database)
        .unwrap()
        .storage;
    let stored_at = support::fixture::time("2025-06-01T00:00:00Z");
    storage.bonds.commit(&command, stored_at).await.unwrap();

    let plan_path = dir.path().join("runtime.json");
    let mut plan: RuntimePlan =
        serde_json::from_slice(&std::fs::read(&plan_path).unwrap()).unwrap();
    let mut keys = Vec::new();
    for bond in bonds {
        plan.assembly.instruments.push(InstrumentPin {
            instrument_id: InstrumentId::new(bond.instrument_id.as_str()).unwrap(),
            version: Version::FIRST,
        });
        let mut quote = plan.assembly.quotes[0].clone();
        quote.key.instrument_id = bond.instrument_id;
        keys.push(quote.key.clone());
        plan.assembly.quotes.push(quote);
    }
    std::fs::write(&plan_path, serde_json::to_vec(&plan).unwrap()).unwrap();
    live_server::images(&keys, 1, "99.25")
}

/// Post every rate of the SOFR of [`sofr_resources`] published in the last 130 days.
async fn post_sofr(server: &Running) {
    use convex_core::calendars::{Calendar, SIFMACalendar};
    let calendar = SIFMACalendar::new();
    let now = stamp(Duration::ZERO);
    let today = convex_core::Date::parse(&now[..10]).unwrap();
    let days = (1..=130).rev().map(|back| today.add_days(-back));
    let published = days.filter_map(|day| {
        let published_on = calendar.add_business_days(day, 1);
        (calendar.is_business_day(day) && published_on <= today).then(|| {
            let mut fixing = published_rate(&day.to_string())[0].take();
            fixing["key"]["index_id"] = json!("USD.SOFR");
            fixing["published_at"] = json!(format!("{published_on}T00:00:00Z"));
            fixing
        })
    });
    let published: Value = published.collect();
    let path = "/api/v1/analytics/fixings";
    let (status, body) = server.send(Method::POST, path, Some(&published)).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
}

/// `GET` the quote of `instrument_id` at 99.25, settling on `settlement`, with `query`
/// appended: its status, the curve versions it names and its body.
async fn quote(
    server: &Running,
    instrument_id: &str,
    settlement: &str,
    query: &str,
) -> (StatusCode, String, Value) {
    let path = format!(
        "{}/api/v1/quotes/{instrument_id}?market_price=99.25&settlement_date={settlement}{query}",
        server.base
    );
    let response = server.client.get(path).send().await.unwrap();
    let status = response.status();
    let curves = response.headers().get("x-convex-curve-versions");
    let curves = curves
        .map_or("", |value| value.to_str().unwrap())
        .to_owned();
    (status, curves, response.json().await.unwrap())
}

/// The clean price the calculator gives `instrument_id` from `level` of `method`, settling on
/// `settlement`.
async fn calculated_price(
    server: &Running,
    instrument_id: &str,
    (method, level): (&str, f64),
    settlement: &str,
) -> f64 {
    let (method, level) = (json!({"kind": method}), level.to_string());
    let body = json!({"method": method, "level": level, "settlement_date": settlement});
    let path = format!("/api/v1/bonds/{instrument_id}/calculate");
    let (status, body) = server.send(Method::POST, &path, Some(&body)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    number(&body["clean_price_mid"])
}

/// The date the runtime of the server in `dir` settles on.
fn runtime_settlement(dir: &tempfile::TempDir) -> String {
    let plan = std::fs::read(dir.path().join("runtime.json")).unwrap();
    let plan: RuntimePlan = serde_json::from_slice(&plan).unwrap();
    plan.settlement_date.date().to_string()
}

/// Every route that prices a bond prices it, and a callable by its OAS, on the curve the bond's
/// Live result names, before and after an override of one of its nodes moves it. A request
/// that names its cutoff reads the stored revision, and once the curve can no longer be built
/// a request priced now is refused.
#[tokio::test]
async fn a_request_priced_now_reads_the_curve_the_runtime_built() {
    let (dir, config) = configured_curve_live_setup(
        Vec::new(),
        |pricing| {
            pricing.analytics_curves.government_curve = Some("D.OTHER".into());
            pricing.option_model = Some(products::option_model());
        },
        &["oas_mid"],
    )
    .await;
    let settlement = &runtime_settlement(&dir);
    activate_client_tiers(&dir.path().join("inputs.redb"), json!([])).await;
    let server = Running::start(config).await;
    store_curve(&server, settlement).await;
    store_callable(&server).await;
    server.commit("live-curves", resources()).await;
    let observed = [(ONE_YEAR, "0.04"), (TEN_YEAR, "0.04")];
    server.observe(SOURCE, 1, 0, &observed).await;
    // The curve is read once it is built, though Live has no price to value the bond on yet.
    let is_built = async {
        while !matches!(quote(&server, BOND, settlement, "").await,
            (StatusCode::OK, curves, _) if curves != "USD-FIXTURE@3")
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(10), is_built)
        .await
        .expect("no request read the build");
    server
        .post_all_quotes(&[live_server::image(1, "99.25")])
        .await;
    let (live_spread, first_version) = priced_after(&server, None).await;
    // What a request gives of each bond on the curve of the Live result `live`: the bond's
    // Z-spread, which is Live's, and the callable's OAS, which it returns.
    let as_live = async |(live_spread, version): (f64, u64)| {
        let mut levels = Vec::new();
        for (instrument_id, measure, method) in [
            (BOND, "z_spread_mid", "z_spread"),
            (CALLABLE, "oas_mid", "oas"),
        ] {
            let (status, curves, quote) = quote(&server, instrument_id, settlement, "").await;
            assert_eq!(status, StatusCode::OK, "{quote}");
            assert_eq!(curves, format!("USD-FIXTURE@{version}"));
            let level = number(&quote[measure]);
            let price = calculated_price(&server, instrument_id, (method, level), settlement).await;
            // A spread is given to a ten-thousandth of a basis point.
            assert!((price - 99.25).abs() < 1e-5, "{instrument_id}: {price}");
            levels.push(level);
        }
        assert!((levels[0] - live_spread).abs() < 1e-9, "{levels:?}");
        levels[1]
    };
    let oas = as_live((live_spread, first_version)).await;

    // The desk overrides the ten-year node: what Live and a request value move together.
    let node = json!({
        "set_id": OVERRIDE_SET,
        "target": {"kind": "observation", "market_data_key": TEN_YEAR},
        "value": {"value": "0.05", "unit": "decimal_rate"},
        "reason": "price_verification", "note": "the ten-year is off",
        "expires_at": stamp(HOUR),
    });
    server.put("/api/v1/market/overrides", &node).await;
    let moved = priced_after(&server, Some(first_version)).await;
    assert!(moved.0 < live_spread - 1.0, "{moved:?}");
    let moved_oas = as_live(moved).await;
    assert!(moved_oas < oas - 1.0, "{oas} to {moved_oas}");
    // So do a bond sent with its terms and a batch.
    let sent = json!({"bond": support::fixture::bond(), "market_price": "99.25"});
    let mut one = sent.clone();
    one["settlement_date"] = json!(settlement);
    let batch = json!({"bonds": [sent], "settlement_date": settlement});
    for (path, body) in [("/api/v1/quote", one), ("/api/v1/batch/price", batch)] {
        let (status, reply) = server.send(Method::POST, path, Some(&body)).await;
        assert_eq!(status, StatusCode::OK, "{reply}");
        let quote = reply["quotes"].get(0).unwrap_or(&reply);
        assert!(
            (number(&quote["z_spread_mid"]) - moved.0).abs() < 1e-9,
            "{reply}"
        );
        let read = json!([format!("USD-FIXTURE@{}", moved.1)]);
        assert_eq!(reply["context"]["curves"], read, "{path}");
    }

    // A named cutoff reads the store.
    let known_at = stamp(Duration::ZERO);
    let at_cutoff = format!("&known_at={known_at}");
    let (status, curves, stored) = quote(&server, BOND, settlement, &at_cutoff).await;
    assert_eq!(status, StatusCode::OK, "{stored}");
    assert_eq!(curves, "USD-FIXTURE@3");

    // Once the group leaves force its curve cannot be built. The stored revision does not
    // stand in for it.
    let until = stamp(Duration::ZERO);
    let is_bonds_group = |change: &Value| change["definition"]["definition"]["group_id"] == "USD";
    let mut retired = resources().into_iter().find(is_bonds_group).unwrap();
    retired["expected_version"] = json!(1);
    retired["definition"]["definition"]["effective"]["until"] = json!(until);
    server.commit("retired", vec![retired]).await;
    server
        .wait_for_result(|record| {
            let measures = &record["result"]["results"];
            measures["z_spread_mid"].is_null().then_some(())
        })
        .await;
    let (status, _, refused) = quote(&server, BOND, settlement, "").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");
    assert_eq!(refused["code"], "MISSING_INPUT");
    assert_eq!(
        refused["error"],
        "the runtime has no current build of curve USD-FIXTURE, which its market data set defines"
    );
    server.stop().await;
}

/// A quote of a bond on fitted curves, three linked groups' here, gives the spreads its Live
/// result has: each group's fit is read with those beneath it, and nothing is stored to read
/// in their place.
#[tokio::test]
async fn a_request_priced_now_reads_the_fits_of_linked_groups() {
    let resources = linked_eur_under_usd_resources(SOURCE, "USD-FIXTURE");
    let (dir, server) = eur_funded_bond(resources, &LINKED_GROUPS).await;
    server
        .observe_in_units(SOURCE, 1, 0, &quotes_with_spot("1.10"))
        .await;
    let ((yield_yield, basis, spread), version) = read_after(&server, None, spreads).await;
    let settlement = runtime_settlement(&dir);
    let (status, curves, quote) = quote(&server, BOND, &settlement, "").await;
    assert_eq!(status, StatusCode::OK, "{quote}");
    let fitted = format!("USD-FIXTURE@{version}");
    assert!(curves.contains(&fitted), "{curves}");
    for (measure, live) in [
        ("asw_yield_yield_mid", yield_yield),
        ("xccy_funding_leg_basis_mid", basis),
        ("xccy_asw_yield_yield_mid", spread),
    ] {
        let requested = number(&quote[measure]);
        assert!(
            (requested - live).abs() < 1e-9,
            "{measure}: {live} in Live, {requested}"
        );
    }
    server.stop().await;
}

/// A client's request on a bond quoted by its Z-spread is priced at its Live price, on the
/// fitted curve its Live result names.
#[tokio::test]
async fn a_clients_request_is_priced_on_the_fitted_curve() {
    let rule = json!({"instrument_id": BOND, "method": {"kind": "z_spread"}});
    let mut resources = calibrated_resources();
    resources.push(change(None, "pricing_rule", rule));
    let (dir, config) = configured_curve_live_setup(resources, |_| (), &[]).await;
    let settlement = &runtime_settlement(&dir);
    // The bond's quote is its spread.
    let plan_path = dir.path().join("runtime.json");
    let mut plan: RuntimePlan =
        serde_json::from_slice(&std::fs::read(&plan_path).unwrap()).unwrap();
    let mut spread = live_server::image(1, "0");
    products::quote_in(
        &mut plan.assembly.quotes[0],
        &mut spread,
        QuoteField::MidSpread,
        rust_decimal::Decimal::from(150),
    );
    std::fs::write(&plan_path, serde_json::to_vec(&plan).unwrap()).unwrap();
    let tiers = json!([{"client_tier": "1", "width_factor": "1"}]);
    activate_client_tiers(&dir.path().join("inputs.redb"), tiers).await;
    let server = Running::start(config).await;
    store_curve(&server, settlement).await;
    server
        .commit("read-the-group", vec![set(1, &["USD"])])
        .await;
    server.observe(SOURCE, 1, 0, &ois_at("0.04")).await;
    server.post_all_quotes(&[spread]).await;
    let read = |result: &Value| {
        let price = &result["results"]["clean_price_mid"]["value"]["value"];
        (!price.is_null()).then(|| number(price))
    };
    let (live_price, version) = read_after(&server, None, read).await;

    let book = json!({"currency": "USD", "positions": []});
    server.put("/api/v1/books/BOOK-IG", &book).await;
    let request = json!({"rfqs": [{
        "source_id": "venue-sim", "rfq_id": "RFQ-1", "client_id": "CLIENT-17",
        "client_tier": "1", "instrument_id": BOND, "side": "buy", "face": "1000000",
        "settlement_date": settlement, "book_id": "BOOK-IG",
        "deadline": stamp(Duration::from_secs(60)),
    }]});
    let (status, reply) = server
        .send(Method::POST, "/api/v1/rfqs", Some(&request))
        .await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    let rfq_key = reply["rfqs"][0]["rfq_key"].as_str().unwrap();
    let (_, rfq) = server
        .send(Method::GET, &format!("/api/v1/rfqs/{rfq_key}"), None)
        .await;
    let price = &rfq["records"][1]["auto_price"];
    assert!(
        (number(&price["clean_price_mid"]) - live_price).abs() < 1e-6,
        "{live_price} in Live, {price}"
    );
    let fitted_together = json!([
        {"curve_id": "P.SOFR", "version": version},
        {"curve_id": "USD-FIXTURE", "version": version},
    ]);
    assert_eq!(price["curves"], fitted_together, "{price}");
    server.stop().await;
}

/// Live values a callable and a floating rate note on the curves fitted together, and a request
/// for either gives the level of its Live result, on the same fit and not a stored revision.
#[tokio::test]
async fn a_callable_and_a_note_are_valued_on_the_fitted_curves_in_live_and_by_a_request() {
    let (dir, config) = configured_curve_live_setup(
        calibrated_resources(),
        |pricing| {
            pricing.option_model = Some(products::option_model());
            pricing.analytics_curves.frn_reference_curve = Some("P.SOFR".into());
        },
        &["oas_mid", "discount_margin_mid"],
    )
    .await;
    let settlement = &runtime_settlement(&dir);
    let quotes = add_callable_and_note(&dir).await;
    activate_client_tiers(&dir.path().join("inputs.redb"), json!([])).await;
    let server = Running::start(config).await;
    store_curve(&server, settlement).await;
    post_sofr(&server).await;
    server
        .commit("read-the-group", vec![set(1, &["USD"])])
        .await;
    server.observe(SOURCE, 1, 0, &ois_at("0.04")).await;
    server.post_all_quotes(&quotes).await;

    let mut levels = Vec::new();
    for (instrument_id, measure) in [(CALLABLE, "oas_mid"), (NOTE, "discount_margin_mid")] {
        // Only the bond that has the measure publishes it.
        let read = |record: &Value| {
            let result = &record["result"];
            let level = result["results"][measure]["value"]["value"].as_f64()?;
            Some((level, fixture_curve_version(result)?))
        };
        let (live, version) = server.wait_for_result(read).await;
        let (status, curves, quote) = quote(&server, instrument_id, settlement, "").await;
        assert_eq!(status, StatusCode::OK, "{quote}");
        assert_eq!(curves, format!("P.SOFR@{version},USD-FIXTURE@{version}"));
        let requested = number(&quote[measure]);
        assert!(
            (requested - live).abs() < 1e-9,
            "{instrument_id}: {live} in Live, {requested}"
        );
        levels.push(live);
    }
    let price = calculated_price(&server, CALLABLE, ("oas", levels[0]), settlement).await;
    assert!((price - 99.25).abs() < 1e-6, "{price}");
    // Below par, the note's margin is over the 45 bp it pays.
    assert!(levels[1] > 45.0, "{levels:?}");
    server.stop().await;
}
