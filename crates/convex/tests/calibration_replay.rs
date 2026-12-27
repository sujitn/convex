#[path = "../../../tests/fixtures/library/calibration_replay.rs"]
mod fixture;
use convex::library::*;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

#[test]
fn original_complete_calibration_operations_keep_native_results_and_failures() {
    let mut successes = 0;
    let mut failures = 0;
    for case in fixture::original_cases() {
        let original = decode_request(&case["request"].to_string()).unwrap();
        let LibraryOperation::Calibration { action, .. } = &original.operation else {
            panic!("wrong original owner")
        };
        let input = decode_calibration_inputs(&fixture::original_inputs(&case["request"])).unwrap();
        let result = CalibrationReplay::build(&input).and_then(|built| built.evaluate(action));
        let before = execute(&original).map(|v| v["data"].clone());
        assert_eq!(result, before, "{}", case["id"]);
        if result.is_ok() {
            successes += 1
        } else {
            failures += 1
        }
    }
    assert!(successes > 0 && failures > 0);
}
#[test]
fn strict_original_input_and_product_action_admission_remains_lossless() {
    let inputs = fixture::runtime_inputs();
    let parsed = decode_calibration_inputs(&inputs).unwrap();
    let built = CalibrationReplay::build(&parsed).unwrap();
    assert_eq!(
        built.diagnostics()["calibrations"][0]["recipe"]["helpers"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert_eq!(
        built.diagnostics()["calibrations"][0]["repriced_helpers"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert_eq!(
        built.diagnostics()["calibrations"][0]["solver"]["roots"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    for action in [
        r#"{"kind":"build","ignored_coupon":"0.1"}"#,
        r#"{"kind":"build","kind":"build"}"#,
    ] {
        assert!(decode_calibration_action(&parsed, action).is_err());
    }
    let mut unknown = inputs.clone();
    unknown["calibration"]["rates"][0]["recipe"]["helpers"][0]["terms"]["terms"]["unused_coupon"] =
        json!("0.1");
    assert!(decode_calibration_inputs(&unknown).is_err());
    let mut incomplete = inputs.clone();
    incomplete["calibration"] = Value::Null;
    assert!(decode_calibration_inputs(&incomplete).is_err());
    incomplete = inputs;
    incomplete["calibration"]["rates"] = json!([]);
    assert!(fixture::pure(&incomplete).is_err());
}

/// A graph fitted on curves another graph fitted has the fits one graph of both has. It
/// describes its own curves alone, and is refused without the others, as its risk is, naming
/// the curve that is missing.
#[test]
fn a_graph_fitted_on_another_graphs_curves_has_the_fits_of_one_graph() {
    let mut split = 0;
    for case in fixture::original_cases() {
        let Ok(input) = decode_calibration_inputs(&fixture::original_inputs(&case["request"]))
        else {
            continue;
        };
        let calibration = input.calibration.as_ref().unwrap();
        let is_rates_alone = calibration.credit.is_empty() && calibration.cash.is_empty();
        let keys: Vec<_> = calibration
            .rates
            .iter()
            .flat_map(|rate| {
                let projection = rate.recipe.overnight_projection.as_ref();
                [Some(&rate.recipe.curve.key), projection.map(|p| &p.key)]
            })
            .flatten()
            .collect();
        let is_downstream = |rate: &RateCalibrationInput| {
            let dependencies = &rate.recipe.curve.dependencies;
            dependencies.iter().any(|key| keys.contains(&key))
        };
        let (downstream, upstream): (Vec<_>, Vec<_>) =
            calibration.rates.iter().cloned().partition(is_downstream);
        let Ok(joint) = CalibrationReplay::build(&input) else {
            continue;
        };
        if !is_rates_alone || downstream.is_empty() {
            continue;
        }
        let of = |rates: Vec<RateCalibrationInput>| {
            let mut inputs = input.clone();
            inputs.calibration.as_mut().unwrap().rates = rates;
            inputs
        };
        let below = CalibrationReplay::build(&of(upstream)).unwrap();
        // Curves both graphs are supplied are the first graph's here.
        let mut above_inputs = of(downstream);
        above_inputs.curves.clear();
        let above = CalibrationReplay::build_on(&above_inputs, below.curves()).unwrap();
        let id = &case["id"];
        let fits = |replay: &CalibrationReplay| {
            replay.diagnostics()["calibrations"]
                .as_array()
                .unwrap()
                .clone()
        };
        let mut fitted = fits(&below);
        fitted.extend(fits(&above));
        let joint_fits = fits(&joint);
        assert_eq!(fitted.len(), joint_fits.len(), "{id}");
        assert!(fitted.iter().all(|fit| joint_fits.contains(fit)), "{id}");
        // The second graph's outputs name its own curves, and nothing twice.
        let ids = |replay: &CalibrationReplay| -> BTreeSet<String> {
            replay.curves().keys().map(|key| key.id.clone()).collect()
        };
        assert!(ids(&below).is_disjoint(&ids(&above)), "{id}");
        assert_eq!(&ids(&below) | &ids(&above), ids(&joint), "{id}");
        let order = above.diagnostics()["build_order"].as_array().unwrap();
        let order = order
            .iter()
            .map(|key| key["id"].as_str().unwrap().to_owned());
        assert_eq!(order.collect::<BTreeSet<_>>(), ids(&above), "{id}");
        let described = above.diagnostics()["result"].to_string();
        for upstream in ids(&below) {
            assert!(
                !described.contains(&format!("\"key\":{{\"id\":\"{upstream}\"")),
                "{id}"
            );
        }
        let missing = CalibrationReplay::build(&above_inputs).unwrap_err();
        let risk = above.evaluate(&CalibrationOperation::Build {}).unwrap_err();
        assert_eq!(risk, missing, "{id}");
        let names =
            |curve_id: &String| missing.message.contains(&format!("dependency {curve_id} "));
        assert!(ids(&below).iter().any(names), "{id}: {missing:?}");
        split += 1;
    }
    assert!(split > 0);
}

/// Remove each object's `publications` and `publication_rules`, keeping both, the rules as
/// `[]` when left out, by the object's path.
fn take_publications(value: &mut Value, path: &str, taken: &mut BTreeMap<String, (Value, Value)>) {
    match value {
        Value::Object(members) => {
            if let Some(decisions) = members.remove("publications") {
                let rules = members.remove("publication_rules").unwrap_or(json!([]));
                taken.insert(path.to_owned(), (decisions, rules));
            }
            for (key, member) in members.iter_mut() {
                take_publications(member, &format!("{path}.{key}"), taken);
            }
        }
        Value::Array(items) => {
            for (i, item) in items.iter_mut().enumerate() {
                take_publications(item, &format!("{path}.{i}"), taken);
            }
        }
        _ => {}
    }
}

fn run(request: &Value) -> LibraryResult<Value> {
    execute(&decode_request(&request.to_string())?).map(|mut result| result["data"].take())
}

/// A rule timing `index` one business day after each observation, on `calendar`.
fn next_day(index: &str, calendar: &str, utc_seconds: u32) -> Value {
    json!({"index_id":index,"calendar":{"id":calendar,"version":1},"lag_business_days":1,"utc_seconds":utc_seconds})
}

fn ruled(request: &Value, rules: &[Value]) -> Value {
    let mut request = request.clone();
    request["inputs"]["publications"] = json!([]);
    request["inputs"]["publication_rules"] = json!(rules);
    request
}

#[test]
fn an_index_timed_by_its_publication_rule_fits_and_values_as_by_its_decisions() {
    // The fixture's 3,003 decisions, holidays included, are each index's rule: one business
    // day on its fixing calendar, at 08:00 UTC.
    let rules =
        ["USD.SOFR", "USD.TERM3M", "USD.TERM6M"].map(|index| next_day(index, "FIXING", 28_800));
    let (mut compared, mut listed) = (0, false);
    for case in fixture::original_cases() {
        let request = &case["request"];
        if request["inputs"]["publications"]
            .as_array()
            .is_none_or(Vec::is_empty)
        {
            continue;
        }
        let (mut decided, mut timed) =
            (run(request).unwrap(), run(&ruled(request, &rules)).unwrap());
        let (mut decisions, mut reported) = (BTreeMap::new(), BTreeMap::new());
        take_publications(&mut decided, "", &mut decisions);
        take_publications(&mut timed, "", &mut reported);
        assert_eq!(timed, decided, "{}", case["id"]);
        // Each listing of the decisions read reports instead the rules of the indices read.
        let expected: BTreeMap<_, _> = decisions
            .iter()
            .map(|(path, (read, _))| {
                let indices: BTreeSet<&str> = read
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|d| d["index_id"].as_str().unwrap())
                    .collect();
                let rules_read: Vec<&Value> = rules
                    .iter()
                    .filter(|rule| indices.contains(rule["index_id"].as_str().unwrap()))
                    .collect();
                (path.clone(), (json!([]), json!(rules_read)))
            })
            .collect();
        assert_eq!(reported, expected, "{}", case["id"]);
        listed |= !decisions.is_empty();
        compared += 1;
    }
    assert_eq!(compared, 5);
    assert!(listed);
}

#[test]
fn an_index_is_timed_by_its_decisions_or_by_one_rule_on_a_supplied_table() {
    let case = fixture::original_cases()
        .into_iter()
        .find(|case| case["id"] == "calibration.mixed_rates")
        .unwrap();
    let request = &case["request"];
    let sofr = next_day("USD.SOFR", "FIXING", 28_800);
    let terms = [
        next_day("USD.TERM3M", "FIXING", 28_800),
        next_day("USD.TERM6M", "FIXING", 28_800),
    ];
    let with = |sofr: &[Value]| ruled(request, &[sofr, &terms].concat());
    let refused = |request: Value| run(&request).unwrap_err().message;
    assert!(run(&with(std::slice::from_ref(&sofr))).is_ok());
    // A rule for an index that also has decisions.
    let mut both = request.clone();
    both["inputs"]["publication_rules"] = json!([sofr]);
    assert!(refused(both).contains("an index is timed by its decisions or by one rule"));
    // Two rules for one index.
    assert!(refused(with(&[sofr.clone(), sofr.clone()]))
        .contains("an index is timed by its decisions or by one rule"));
    // A rule naming a table the bundle does not supply.
    let missing = refused(with(&[next_day("USD.SOFR", "MISSING", 28_800)]));
    assert!(missing.contains("calendar"), "{missing}");
    // A time of day past 23:59:59.
    let late = refused(with(&[next_day("USD.SOFR", "FIXING", 86_400)]));
    assert!(late.contains("time of day"), "{late}");
}
