//! An inflation curve through the library's JSON request.

use serde_json::{json, Value};

/// A request over one curve: CPI from three published levels and two swaps.
fn request(operation: Value) -> Value {
    let swap = |id: &str, maturity: &str, rate: f64| {
        json!({"id": id, "start_date": "2026-12-17", "maturity_date": maturity,
            "quote": {"value": rate, "unit": "PercentRate"}, "tolerance": 1e-10})
    };
    let level =
        |month: u32, level: f64| json!({"month": {"year": 2026, "month": month}, "level": level});
    json!({
        "schema_version": 1,
        "inputs": {
            "calendars": [], "calibration": null, "fixings": [], "helper_calendars": [],
            "publications": [],
            "curves": [{
                "key": {"id": "I.CPI", "version": "1"},
                "role": {"kind": "Inflation", "index_id": "US.CPI"},
                "currency": "USD",
                "reference_date": "2026-12-15",
                "time_basis": "Act365Fixed",
                "representation": "IndexLevels",
                "interpolation": "LogLinear",
                "extrapolation": "None",
                "dependencies": [],
                "calibration": "Piecewise",
                "source": {"ZeroCouponInflationSwaps": {
                    "observation": {"lag_months": 3, "reading": "Monthly"},
                    "published_levels": [level(9, 330.0), level(10, 330.25), level(11, 329.9)],
                    "seasonal_factors": null,
                    "swaps": [swap("1Y", "2027-12-17", 2.65), swap("2Y", "2028-12-17", 2.55)],
                }},
            }],
        },
        "operation": operation,
    })
}

fn execute(operation: Value) -> Value {
    let input = request(operation);
    let typed = convex::library::decode_request(&input.to_string()).unwrap();
    assert_eq!(serde_json::to_value(&typed).unwrap(), input);
    serde_json::from_str(&convex::library::execute_json(&input.to_string())).unwrap()
}

fn query(query: Value) -> Value {
    let curve = json!({"id": "I.CPI", "version": "1"});
    execute(json!({"kind": "curve_query", "curve": curve, "query": query}))
}

#[test]
fn a_request_builds_the_curve_and_reads_a_month_and_a_date() {
    // One month fixes the first node in closed form: 330 (1 + 2.65%).
    for read in [
        json!({"kind": "IndexLevel", "month": {"year": 2027, "month": 9}}),
        json!({"kind": "ReferenceIndexLevel", "date": "2027-12-17",
            "observation": {"lag_months": 3, "reading": "Monthly"}}),
    ] {
        let value = &query(read)["result"]["data"];
        assert!((value["value"].as_f64().unwrap() - 338.745).abs() < 1e-10);
        assert_eq!(value["unit"], "IndexLevel");
        assert_eq!(value["extrapolated"], false);
    }

    let built = execute(json!({"kind": "curves"}));
    let curve = &built["result"]["data"]["curves"][0];
    let inflation = &curve["inflation"];
    assert_eq!(
        inflation["last_published_month"],
        json!({"year": 2026, "month": 11})
    );
    assert_eq!(inflation["nodes"][1]["helper_id"], "2Y");
    assert_eq!(
        inflation["nodes"][1]["month"],
        json!({"year": 2028, "month": 9})
    );
    assert_eq!(curve["diagnostics"]["quotes"][0]["helper_id"], "1Y");
    assert_eq!(curve["domain"]["status"], "unsupported");
    assert_eq!(curve["interpolation_grid"]["status"], "unsupported");
}

#[test]
fn a_request_for_a_discount_factor_or_a_model_time_is_refused() {
    let point = json!({"Date": "2027-12-17"});
    let time = json!({"kind": "date_to_tenor", "date": "2027-12-17"});
    let curve = json!({"id": "I.CPI", "version": "1"});
    for refused in [
        query(json!({"kind": "DiscountFactor", "point": point})),
        execute(json!({"kind": "curve_time", "curve": curve, "action": time})),
    ] {
        assert_eq!(refused["error"]["code"], "unsupported", "{refused}");
    }
}
