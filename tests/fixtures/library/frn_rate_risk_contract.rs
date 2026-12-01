//! A floating rate note's price, margin risk and rate risk against independent references.
#![allow(dead_code)]
#[path = "../packed.rs"]
#[allow(clippy::duplicate_mod)]
mod packed;
use serde_json::{json, Value};

pub fn cases() -> Vec<Value> {
    serde_json::from_str::<Value>(packed::text("tests/fixtures/library/frn-rate-risk.json"))
        .unwrap()["cases"]
        .as_array()
        .unwrap()
        .clone()
}

pub fn request(case: &Value) -> String {
    case["request"].to_string()
}

fn native(request: &str) -> Value {
    match convex::library::decode_request(request).and_then(|r| convex::library::execute(&r)) {
        Ok(result) => json!({"ok":"true", "schema_version":1, "result":result}),
        Err(error) => json!({"ok":"false", "schema_version":1, "error":error}),
    }
}

fn number(value: &Value) -> f64 {
    value.as_str().unwrap().parse().unwrap()
}

fn bounded(actual: &Value, expected: &Value, bound: &Value, label: String) {
    let value = actual.as_f64().unwrap();
    let expected = number(expected);
    assert!(
        value.is_finite() && (value - expected).abs() <= number(bound),
        "{label}: {value} vs {expected}"
    );
}

/// A risk's central value and half-step value against the reference's.
fn risk(actual: &Value, reference: &Value, name: &str, id: &Value) {
    let bound = &reference["risk_absolute_bound"];
    bounded(
        &actual["value"],
        &reference[name],
        bound,
        format!("{id} {name}"),
    );
    bounded(
        &actual["half_value"],
        &reference[&format!("{name}_half")],
        bound,
        format!("{id} {name} half step"),
    );
    bounded(
        &actual["base_pv"],
        &reference["dirty_per100"],
        &reference["price_absolute_bound"],
        format!("{id} {name} base"),
    );
}

pub fn check(case: &Value, text: &str) {
    let actual: Value = serde_json::from_str(text).unwrap();
    assert_eq!(
        actual,
        native(&request(case)),
        "{} native envelope",
        case["id"]
    );
    let id = &case["id"];
    if !case["expected_error"].is_null() {
        assert_eq!(actual["ok"], "false", "{id} {actual}");
        assert_eq!(actual["error"]["code"], case["expected_error"], "{id}");
        assert_eq!(
            actual["error"]["details"]["field"], case["expected"]["field"],
            "{id} {actual}"
        );
        return;
    }
    assert_eq!(actual["ok"], "true", "{id} {actual}");
    let data = &actual["result"]["data"];
    let reference = &case["expected"];
    let action = &case["request"]["operation"]["action"];
    let dv01 = if action["kind"] == "quote_risk" {
        risk(data, reference, "dv01", id);
        data["value"].as_f64().unwrap()
    } else {
        assert_eq!(action["kind"], "price_with_quote_risk");
        for field in ["dirty_per100", "clean_per100", "accrued_per100"] {
            bounded(
                &data[field],
                &reference[field],
                &reference["price_absolute_bound"],
                format!("{id} {field}"),
            );
        }
        let risks = data["risks"].as_array().unwrap();
        assert_eq!(risks.len(), 2, "{id}");
        risk(&risks[0], reference, "cs01", id);
        risk(&risks[1], reference, "dv01", id);
        // The margin's risk is what quote_risk returns for its key alone.
        let mut alone = case["request"].clone();
        alone["operation"]["action"] = json!({
            "kind": "quote_risk", "method": action["method"], "key": action["keys"][0],
            "position": action["position"], "snapshot_id": action["snapshot_id"],
            "settings": action["settings"]});
        assert_eq!(
            native(&alone.to_string())["result"]["data"],
            risks[0],
            "{id} margin risk alone"
        );
        risks[1]["value"].as_f64().unwrap()
    };
    // A rate fixed in advance carries about its dirty price times the time to its next
    // payment; one compounded in arrears carries only its margin's annuity and its lag.
    let fixed_rate_dv01 =
        number(&reference["dirty_per100"]) * number(&reference["years_to_next_payment"]) * 1e-4;
    let coupon = &case["request"]["operation"]["bond"]["terms"]["coupon"]["kind"];
    let ratio = -dv01 / fixed_rate_dv01;
    match coupon.as_str().unwrap() {
        "term" => assert!((0.98..1.02).contains(&ratio), "{id} {ratio}"),
        "overnight" => assert!((0.0..0.1).contains(&ratio), "{id} {ratio}"),
        other => panic!("{id}: undeclared coupon {other}"),
    }
}

pub fn run() -> Value {
    let rows: Vec<_> = cases()
        .into_iter()
        .map(|case| {
            let text = convex::library::execute_json(&request(&case));
            check(&case, &text);
            json!({"id": case["id"], "expected_error": case["expected_error"]})
        })
        .collect();
    json!({"schema_version": 1, "status": "passed", "cases": rows, "certified": false})
}
