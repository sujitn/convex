//! Curves a Live server builds from the observations of the market data set it reads: a
//! posted observation moves a bond's spread over the curve, and its result names the curve
//! version it read; a group that cannot be built leaves the others' bonds priced.
#[path = "support/live_server.rs"]
mod live_server;
#[path = "../../convex-engine/tests/support/runtime_setup.rs"]
mod support;

use live_server::{built_curve_live_setup, Running, OVERRIDE_SET};
use reqwest::{Method, StatusCode};
use serde_json::{json, Value};
use std::time::Duration;
use support::fixture;

const BOND: &str = "BOND-001";
const SOURCE: &str = "rates-feed";
const ONE_YEAR: &str = "curve_value:USD-FIXTURE/zero_rate:t1";
const TEN_YEAR: &str = "curve_value:USD-FIXTURE/zero_rate:t10";
const OTHER: &str = "curve_value:D.OTHER/zero_rate:t5";

fn change(expected: Option<u64>, kind: &str, mut definition: Value) -> Value {
    definition["effective"] = json!({"from": "2025-01-01T00:00:00Z", "until": null});
    definition["provenance"] = json!({"source": "desk", "evidence_reference": "live-curves"});
    json!({"expected_version": expected, "definition": {"kind": kind, "definition": definition}})
}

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

/// Post [`SOURCE`]'s image of each key at its rate, observed now, as `sequence`.
async fn observe(server: &Running, sequence: u64, rates: &[(&str, &str)]) {
    let events: Vec<Value> = rates
        .iter()
        .map(|(key, rate)| {
            json!({
                "schema_version": 2,
                "key": {"market_data_key": key, "source": SOURCE},
                "binding_version": 1, "session": format!("{SOURCE}/A"), "sequence": sequence,
                "source_time_ms": chrono::Utc::now().timestamp_millis(),
                "receive_time_ms": 0, "quality": "live", "entitled": true,
                "entitlement_tags": [], "evidence_reference": null,
                "event": {"kind": "image", "fields": [{"field": "mid", "update":
                    {"action": "set", "value": {"value": rate, "unit": "decimal_rate"}}}]},
            })
        })
        .collect();
    let body = json!({ "events": events });
    let path = "/api/v1/market/observations";
    let (status, body) = server.send(Method::POST, path, Some(&body)).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
}

/// The bond's first result over its curve at a version other than `previous`: its Z-spread
/// and the version it names.
async fn priced_after(server: &Running, previous: Option<u64>) -> (f64, u64) {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let (_, page) = server
                .send(Method::GET, "/api/v1/runtime/results", None)
                .await;
            let priced = page["results"]
                .as_array()
                .unwrap()
                .iter()
                .find_map(|record| {
                    let result = &record["result"];
                    if result["provenance"]["subject"]["instrument_id"] != BOND {
                        return None;
                    }
                    let spread = result["results"]["z_spread_mid"]["value"]["value"].as_f64()?;
                    let version = result["provenance"]["input_versions"]
                        .as_array()?
                        .iter()
                        .find(|input| input["kind"] == "curve" && input["id"] == "USD-FIXTURE")?
                        ["version"]
                        .as_u64()?;
                    (Some(version) != previous).then_some((spread, version))
                });
            if let Some(priced) = priced {
                return priced;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn a_posted_observation_moves_the_bond_on_a_new_curve_version() {
    let (_dir, config) = built_curve_live_setup().await;
    let server = Running::start(config).await;
    let transaction = json!({
        "idempotency_key": "live-curves", "changes": [], "master_changes": resources(),
    });
    let path = "/api/v1/reference/transactions";
    let (status, body) = server
        .send_with(Method::POST, path, "live-curves", None, Some(&transaction))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let prices = live_server::images(&[fixture::quote_requirement().key], 1, "99.25");
    assert_eq!(
        server.post_quotes(prices).await.status(),
        StatusCode::ACCEPTED
    );

    // `OTHER`'s node is never observed, so it is never built; the bond's group is.
    observe(&server, 1, &[(ONE_YEAR, "0.04"), (TEN_YEAR, "0.04")]).await;
    let (first_spread, first_version) = priced_after(&server, None).await;
    observe(&server, 2, &[(ONE_YEAR, "0.05"), (TEN_YEAR, "0.05")]).await;
    let (second_spread, second_version) = priced_after(&server, Some(first_version)).await;

    // Each build is a version later than the last; at one price, higher rates narrow the
    // bond's spread over the curve.
    assert!(second_version > first_version);
    assert!(
        second_spread < first_spread,
        "{second_spread} {first_spread}"
    );
    server.stop().await;
}
