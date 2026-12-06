//! Curves a Live server builds from the observations of the market data set it reads: a
//! posted observation moves a bond's spread over the curve, and its result names the curve
//! version it read; a group that cannot be built leaves the others' bonds priced; a commit
//! of a curve's definition builds its group again; and once no group is in force, the bond
//! is valued again without its curve. A calibrated group is fitted off the runtime's loop,
//! and a bond prices on its capture.
#[path = "support/live_server.rs"]
mod live_server;
#[path = "../../convex-engine/tests/support/runtime_setup.rs"]
mod support;

use live_server::{
    built_curve_live_setup, calibrated_curve_live_setup, master_change as change, Running,
    OVERRIDE_SET,
};
use reqwest::StatusCode;
use serde_json::{json, Value};
use support::fixture;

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
    let prices = live_server::images(&[fixture::quote_requirement().key], 1, "99.25");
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
    let prices = live_server::images(&[fixture::quote_requirement().key], 2, "99.5");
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
    let pin = |id: &str| json!({"id": id, "version": 1});
    let leg = |rate: Value| {
        json!({
            "rate": rate, "frequency": "Annual", "day_count": "Act360",
            "business_day_convention": "ModifiedFollowing", "calendar": pin("USNY"),
            "calendar_code": "sifma", "payment_lag_business_days": 0,
            "end_of_month": false, "stub": "short_first",
        })
    };
    let mut changes = vec![
        change(
            None,
            "calendar",
            json!({
                "calendar_id": "USNY", "code": "sifma", "rule_version": "convex-calendar-v1",
                "coverage_from": "1900-01-01", "coverage_until": "2100-12-31",
            }),
        ),
        change(
            None,
            "rate_index",
            json!({
                "rate_index_id": "USD.SOFR", "index_id": "USD.SOFR", "currency": "USD",
                "kind": "overnight", "fixing_source": "official-fixings", "calendar": pin("USNY"),
                "calendar_code": "sifma", "publication_lag_business_days": 1,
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
    let prices = live_server::images(&[fixture::quote_requirement().key], 1, "99.25");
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
