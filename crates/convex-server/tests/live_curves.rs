//! Curves a Live server builds from the observations of the market data set it reads: a
//! posted observation moves a bond's spread over the curve, and its result names the curve
//! version it read; a group that cannot be built leaves the others' bonds priced; a commit
//! of a curve's definition builds its group again; and once no group is in force, the bond
//! is valued again without its curve.
#[path = "support/live_server.rs"]
mod live_server;
#[path = "../../convex-engine/tests/support/runtime_setup.rs"]
mod support;

use live_server::{built_curve_live_setup, master_change as change, Running, OVERRIDE_SET};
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
        changes.push(change(
            None,
            "source_binding",
            json!({
                "market_data_key": key, "source": SOURCE,
                "external": {"kind": "provider", "namespace": SOURCE, "value": key},
                "fields": {"mid": "MID"}, "scale": "1",
            }),
        ));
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

/// The bond's curve, built by `USD`, and `D.OTHER`, built by `OTHER`, whose one node is
/// never observed; the set reads both groups from [`SOURCE`].
fn resources() -> Vec<Value> {
    let mut changes = group("USD", "USD-FIXTURE", &[(ONE_YEAR, "1"), (TEN_YEAR, "10")]);
    changes.extend(group("OTHER", "D.OTHER", &[(OTHER, "5")]));
    let chain = json!({"sources": [SOURCE], "when_exhausted": "leave_missing"});
    changes.push(change(
        Some(1),
        "market_data_set",
        json!({
            "set_id": OVERRIDE_SET, "purpose": "live", "cutoff_utc_seconds": 0,
            "observations": [
                {"curve_group_id": "USD", "fallback": chain},
                {"curve_group_id": "OTHER", "fallback": chain},
            ],
        }),
    ));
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
