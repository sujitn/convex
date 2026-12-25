//! Rates-family observations over the routes.
//!
//! An observable, its rates convention and its source binding are master resources,
//! committed through the reference routes. `POST /api/v1/market/observations` then admits
//! schema 2 events on the bound source, assembled with the bond quotes' sequencing rules,
//! and `GET` reads each source's last value back.
#[path = "../../convex-engine/tests/support/runtime_setup.rs"]
mod support;

use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use convex_engine::ports::reference_master::SUPPORTED_BOND_CALENDAR_RULES;
use convex_engine::{PricingEngine, RuntimeInput};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use std::sync::Arc;
use tower::ServiceExt;

const KEY: &str = "ois:USD.SOFR:5Y";

async fn call(
    router: &axum::Router,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut request = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json");
    if let Some(key) = body.as_ref().and_then(|b| b["idempotency_key"].as_str()) {
        request = request.header("idempotency-key", key);
    }
    let request = match body {
        Some(body) => request.body(Body::from(serde_json::to_vec(&body).unwrap())),
        None => request.body(Body::empty()),
    }
    .unwrap();
    let response = router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

fn provenance() -> Value {
    json!({"source": "fixture", "evidence_reference": "observations-test"})
}

fn effective() -> Value {
    json!({"from": "2026-01-01T00:00:00Z", "until": null})
}

/// Commit `changes` in one reference transaction.
async fn commit(
    router: &axum::Router,
    key: &str,
    changes: impl serde::Serialize,
) -> (StatusCode, Value) {
    let body = json!({"idempotency_key": key, "changes": [], "master_changes": changes});
    call(router, "POST", "/api/v1/reference/transactions", Some(body)).await
}

fn create(kind: &str, definition: Value) -> Value {
    json!({"expected_version": null, "definition": {"kind": kind, "definition": definition}})
}

/// A calendar, the SOFR rate index, a two-leg OIS convention, the 5Y OIS observable and
/// its binding to `rates-feed`, which supplies a bid and an ask.
fn rates_resources() -> Value {
    let pin = |id: &str| json!({"id": id, "version": 1});
    let leg = |rate: Value| {
        json!({
            "rate": rate, "frequency": "Annual", "day_count": "Act360",
            "business_day_convention": "ModifiedFollowing", "calendar": "USNY",
            "payment_lag_business_days": 2,
            "end_of_month": false, "stub": "short_first"
        })
    };
    json!([
        create(
            "calendar",
            json!({
                "calendar_id": "USNY", "code": "sifma", "rule_version": SUPPORTED_BOND_CALENDAR_RULES,
                "coverage_from": "1900-01-01", "coverage_until": "2100-12-31",
                "effective": effective(), "provenance": provenance()
            })
        ),
        create(
            "rate_index",
            json!({
                "rate_index_id": "USD.SOFR", "index_id": "USD.SOFR", "currency": "USD",
                "kind": "overnight", "fixing_source": "official-fixings", "calendar": "USNY",
                "publication_lag_business_days": 1,
                "publication_utc_seconds": 0, "effective": effective(), "provenance": provenance()
            })
        ),
        create(
            "convention",
            json!({
                "convention_id": "USD-SOFR-OIS",
                "settings": {"rates": {"spot_lag_business_days": 2, "legs": [
                    leg(json!({"kind": "fixed"})),
                    leg(json!({"kind": "floating", "rate_index": pin("USD.SOFR")}))
                ]}},
                "effective": effective(), "provenance": provenance()
            })
        ),
        create(
            "observable",
            json!({
                "market_data_key": KEY,
                "kind": {"kind": "ois", "rate_index_id": "USD.SOFR"},
                "schedule": {"kind": "spot", "tenor": {"Years": 5}},
                "convention": pin("USD-SOFR-OIS"),
                "unit": "decimal_rate", "sides": "bid_ask",
                "effective": effective(), "provenance": provenance()
            })
        ),
        create(
            "source_binding",
            json!({
                "market_data_key": KEY, "source": "rates-feed",
                "external": {"kind": "provider", "namespace": "rates-feed", "value": "SOFR-OIS-5Y"},
                "fields": {"bid": "BID", "ask": "ASK"}, "scale": "0.01",
                "effective": effective(), "provenance": provenance()
            })
        ),
    ])
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// An image of the 5Y OIS on `rates-feed` at `sequence`, a second before now.
fn image(sequence: u64, bid: &str, ask: &str) -> Value {
    json!({
        "schema_version": 2,
        "key": {"market_data_key": KEY, "source": "rates-feed"},
        "binding_version": 1,
        "session": "rates-feed/A",
        "sequence": sequence,
        "source_time_ms": now_ms() - 1_000,
        "receive_time_ms": 0,
        "quality": "live",
        "entitled": true,
        "entitlement_tags": [],
        "evidence_reference": null,
        "event": {"kind": "image", "fields": [
            {"field": "bid", "update": {"action": "set", "value": {"value": bid, "unit": "decimal_rate"}}},
            {"field": "ask", "update": {"action": "set", "value": {"value": ask, "unit": "decimal_rate"}}}
        ]}
    })
}

async fn observe(router: &axum::Router, events: Vec<Value>) -> (StatusCode, Value) {
    call(
        router,
        "POST",
        "/api/v1/market/observations",
        Some(json!({"events": events})),
    )
    .await
}

fn outcomes(body: &Value) -> Vec<String> {
    body["outcomes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|outcome| outcome["outcome"].as_str().unwrap().to_owned())
        .collect()
}

fn codes(body: &Value) -> Vec<String> {
    body["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["code"].as_str().unwrap().to_owned())
        .collect()
}

async fn router() -> (support::Setup, axum::Router) {
    let setup = support::setup().await;
    let engine: Arc<PricingEngine> = support::make_engine(
        &setup,
        support::archive(&setup),
        setup.plan.clone(),
        setup.store.clone(),
        RuntimeInput::Captured,
    );
    let router = convex_server::routes::create_router_with_access(
        engine,
        false,
        convex_server::access::AccessControl::local_development(),
    );
    let (status, body) = commit(&router, "rates-resources", rates_resources()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    (setup, router)
}

/// A bound source's image is assembled and read back; its exact repeat is a duplicate
/// and an older sequence changes nothing, as the stream adapter documents.
#[tokio::test]
async fn an_observation_is_assembled_and_a_repeat_or_older_sequence_changes_nothing() {
    let (_setup, router) = router().await;
    let first = image(1, "0.0341", "0.0343");
    let (status, body) = observe(&router, vec![first.clone()]).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(outcomes(&body), ["applied"]);
    assert_eq!(body["outcomes"][0]["state"], "live");

    let (status, body) = observe(&router, vec![first]).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(outcomes(&body), ["duplicate"]);

    let (_, body) = observe(&router, vec![image(3, "0.0344", "0.0346")]).await;
    assert_eq!(outcomes(&body), ["applied"]);
    let (_, body) = observe(&router, vec![image(2, "0.0300", "0.0302")]).await;
    assert_eq!(outcomes(&body), ["out_of_order"]);

    let (status, body) = call(
        &router,
        "GET",
        &format!("/api/v1/market/observations?market_data_key={KEY}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let observations = body["observations"].as_array().unwrap();
    assert_eq!(observations.len(), 1, "{body}");
    assert_eq!(observations[0]["watermark"]["sequence"], 3);
    assert_eq!(observations[0]["fields"]["bid"]["value"]["value"], "0.0344");
    assert_eq!(observations[0]["state"], "live");

    // A crossed image is assembled as invalid and blocks the key until the next image.
    let (_, body) = observe(&router, vec![image(4, "0.0350", "0.0349")]).await;
    assert_eq!(outcomes(&body), ["invalid"]);
}

/// A value older than its rule's age limit is stale, in a post's outcome and in a read; a
/// source the rule does not select keeps the one-day limit.
#[tokio::test]
async fn a_value_older_than_its_rules_age_limit_is_stale() {
    let (_setup, router) = router().await;
    let rule = create(
        "market_data_rule",
        json!({
            "selector": {"market_data_key": KEY, "source": "rates-feed"},
            "max_age_ms": 500,
            "effective": effective(), "provenance": provenance()
        }),
    );
    let (status, body) = commit(&router, "rule", vec![rule]).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // The image was observed a second ago.
    let (status, body) = observe(&router, vec![image(1, "0.0341", "0.0343")]).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(outcomes(&body), ["applied"]);
    assert_eq!(body["outcomes"][0]["state"], "stale");
    let path = format!("/api/v1/market/observations?market_data_key={KEY}");
    let (status, body) = call(&router, "GET", &path, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["observations"][0]["state"], "stale", "{body}");
}

/// Each read of observations reads every rule, so a commit storing more than 4,096 is
/// refused. A new version of a stored rule adds none.
#[tokio::test]
async fn a_commit_storing_more_than_4096_rules_is_refused() {
    let (_setup, router) = router().await;
    let rule = |expected_version: Option<u64>, n: usize| {
        json!({"expected_version": expected_version, "definition": {"kind": "market_data_rule",
            "definition": {"selector": {"source": format!("feed-{n:04}")}, "max_age_ms": 500,
                "effective": effective(), "provenance": provenance()}}})
    };
    for batch in 0..16 {
        let rules: Vec<_> = (batch * 256..(batch + 1) * 256)
            .map(|n| rule(None, n))
            .collect();
        let (status, body) = commit(&router, &format!("rules-{batch}"), rules).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    let (status, body) = commit(&router, "one-more", vec![rule(None, 4_096)]).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let (status, body) = commit(&router, "a-new-version", vec![rule(Some(1), 0)]).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

/// Admission refuses the whole batch for any event it cannot read: no definition, no
/// binding at its version, the wrong unit, a side the binding does not supply, or a
/// source time after receipt. Nothing of a refused batch is assembled.
#[tokio::test]
async fn a_batch_with_any_unadmitted_event_admits_nothing() {
    let (_setup, router) = router().await;
    let mut unknown = image(1, "0.0341", "0.0343");
    unknown["key"]["market_data_key"] = json!("ois:USD.SOFR:7Y");
    let mut unbound = image(1, "0.0341", "0.0343");
    unbound["binding_version"] = json!(2);
    let mut other_source = image(1, "0.0341", "0.0343");
    other_source["key"]["source"] = json!("other-feed");
    let mut percent = image(1, "3.41", "3.43");
    percent["event"]["fields"][0]["update"]["value"]["unit"] = json!("percent_rate");
    let mut mid = image(1, "0.0341", "0.0343");
    mid["event"]["fields"][0]["field"] = json!("mid");
    let mut future = image(1, "0.0341", "0.0343");
    future["source_time_ms"] = json!(now_ms() + 600_000);
    let mut bond = image(1, "0.0341", "0.0343");
    bond["schema_version"] = json!(1);
    for (event, code) in [
        (unknown, "UNKNOWN_KEY"),
        (unbound, "UNBOUND_SOURCE"),
        (other_source, "UNBOUND_SOURCE"),
        (percent, "WRONG_UNIT"),
        (mid, "UNSUPPLIED_SIDE"),
        (future, "FUTURE_SOURCE_TIME"),
        (bond, "INVALID_EVENT"),
    ] {
        let (status, body) = observe(&router, vec![image(1, "0.0341", "0.0343"), event]).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{code}: {body}");
        assert_eq!(body["code"], "OBSERVATIONS_REJECTED");
        assert_eq!(codes(&body), [code], "{body}");
        assert_eq!(body["rows"][0]["index"], 1);
    }
    let (_, body) = call(
        &router,
        "GET",
        &format!("/api/v1/market/observations?market_data_key={KEY}"),
        None,
    )
    .await;
    assert_eq!(body["observations"], json!([]), "{body}");

    let (status, _) = observe(&router, vec![]).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = call(
        &router,
        "GET",
        "/api/v1/market/observations?market_data_key=not%20a%20key",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

/// A curve definition over the keys commits through the reference route; one whose
/// construction the library cannot read, or whose node its form cannot read, commits
/// nothing.
#[tokio::test]
async fn a_curve_definition_commits_only_when_admitted() {
    let (_setup, router) = router().await;
    let curve_value = |years: &str| {
        create(
            "observable",
            json!({
                "market_data_key": format!("curve_value:D.OIS/zero_rate:t{years}"),
                "kind": {"kind": "curve_value", "curve_id": "D.OIS", "measure": "zero_rate"},
                "schedule": {"kind": "model_time", "years": years},
                "unit": "decimal_rate", "sides": "mid",
                "effective": effective(), "provenance": provenance()
            }),
        )
    };
    let node = |label: &str, key: &str, side: &str, tolerance: Option<&str>| {
        let mut node = json!({"label": label, "market_data_key": key, "side": side,
            "date_rule": {"kind": if key.starts_with("curve_value") { "model_time" } else { "end_date" }},
            "required": true});
        if let Some(tolerance) = tolerance {
            node["tolerance"] = json!(tolerance);
        }
        node
    };
    let definition = |id: &str, construction: Value, form: &str, nodes: Vec<Value>| {
        create(
            "curve_definition",
            json!({
                "curve_id": id, "currency": "USD", "construction": construction,
                "form": {"kind": form}, "nodes": nodes, "depends_on": [],
                "effective": effective(), "provenance": provenance()
            }),
        )
    };
    let direct = json!({"role": {"kind": "Discount", "collateral_currency": "USD"},
        "time_basis": "Act365Fixed", "representation": {"ZeroRates": {"compounding": "Continuous"}},
        "interpolation": "Linear", "extrapolation": "None", "calibration": "Direct"});
    let supplied = vec![
        node("0Y", "curve_value:D.OIS/zero_rate:t0", "mid", None),
        node("50Y", "curve_value:D.OIS/zero_rate:t50", "mid", None),
    ];
    let (status, body) = commit(
        &router,
        "curve-keys",
        vec![
            curve_value("0"),
            curve_value("50"),
            definition("D.OIS", direct.clone(), "nodes", supplied.clone()),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // Engine admission: an unknown construction field is refused, not ignored.
    let mut unknown = direct.clone();
    unknown["weights"] = json!([1]);
    let (status, body) = commit(
        &router,
        "unknown-construction",
        vec![definition("D.OTHER", unknown, "nodes", supplied)],
    )
    .await;
    assert!(status.is_client_error(), "{status}: {body}");
    // Reference master: a supplied-value form cannot read an OIS rate.
    let (status, body) = commit(
        &router,
        "wrong-kind",
        vec![definition(
            "D.OTHER",
            direct.clone(),
            "nodes",
            vec![node("5Y", KEY, "bid", None)],
        )],
    )
    .await;
    assert!(status.is_client_error(), "{status}: {body}");

    // A calibrated OIS curve with its fit is admitted.
    let mut calibrated = direct;
    calibrated["calibration"] = json!("Piecewise");
    calibrated["fit"] = json!({"family": "rates",
        "bootstrap": {"lower_zero": -0.08, "upper_zero": 0.15, "max_iterations": 100},
        "overlap_policy": "Reject",
        "swaps": {"notional": "1000000", "side": "PayFixed", "rounding": "Unrounded",
            "negative_coupons": "Allow",
            "fixing_policy": {"unpublished": "Forecast", "final_only": true},
            "collateral_agreement": {"id": "CSA-USD", "version": 1}},
        "history": {"unpublished": "Forecast", "final_only": true, "on_payment": "Include"},
        "controls": {"jacobian_step": 1e-6, "minimum_singular_ratio": 1e-10, "svd_iterations": 1000}});
    let (status, body) = commit(
        &router,
        "calibrated",
        vec![definition(
            "D.FIT",
            calibrated,
            "calibrated",
            vec![node("5Y", KEY, "bid", Some("0.0000001"))],
        )],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = call(
        &router,
        "GET",
        "/api/v1/reference/masters/curve_definition",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let curves: Vec<_> = body["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| {
            item["definition"]["definition"]["curve_id"]
                .as_str()
                .unwrap()
        })
        .collect();
    assert_eq!(curves, ["D.FIT", "D.OIS"]);
}
