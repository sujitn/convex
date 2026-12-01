//! A floating rate note's price, margin risk and rate risk against independent references.
#![allow(dead_code)]
#[path = "contract.rs"]
mod original;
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
    original::request(case)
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
    original::check(case, text);
    let actual: Value = serde_json::from_str(text).unwrap();
    let id = &case["id"];
    if !case["expected_error"].is_null() {
        assert_eq!(
            actual["error"]["details"]["field"], case["expected"]["field"],
            "{id} {actual}"
        );
        return;
    }
    let data = &actual["result"]["data"];
    let reference = &case["expected"];
    let operation = &case["request"]["operation"];
    let action = &operation["action"];
    let dv01 = if action["kind"] == "price_with_quote_risk" {
        for field in ["dirty_per100", "clean_per100", "accrued_per100"] {
            bounded(
                &data[field],
                &reference[field],
                &reference["price_absolute_bound"],
                format!("{id} {field}"),
            );
        }
        // The present value is in currency at the original face, not per 100.
        let scale = number(&operation["bond"]["terms"]["face_value"]) / 100.0;
        bounded(
            &json!(data["present_value"]["value"].as_f64().unwrap() / scale),
            &reference["dirty_per100"],
            &reference["price_absolute_bound"],
            format!("{id} present_value"),
        );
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
            original::native(&alone.to_string())["result"]["data"],
            risks[0],
            "{id} margin risk alone"
        );
        risks[1]["value"].as_f64().unwrap()
    } else {
        // `quote_risk`, or the calibration graph's `product_risk`, for the joint key alone.
        risk(data, reference, "dv01", id);
        data["value"].as_f64().unwrap()
    };
    let bond = match operation["kind"].as_str().unwrap() {
        "calibration" => &action["product"]["bond"],
        _ => &operation["bond"],
    };
    // A rate fixed in advance carries about its dirty price times the time to its next
    // payment; one compounded in arrears carries only its margin's annuity and its lag.
    let fixed_rate_dv01 =
        number(&reference["dirty_per100"]) * number(&reference["years_to_next_payment"]) * 1e-4;
    let coupon = &bond["terms"]["coupon"]["kind"];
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
