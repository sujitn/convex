//! Inflation curves against independently calculated index levels, and what they refuse.

use convex_core::{ids::YearMonth, types::Date};
use convex_curves::contracts::*;
use serde_json::{json, Value};
use std::sync::Arc;

/// Largest relative gap from the independent levels.
const LEVEL_BOUND: f64 = 1e-13;

fn reference() -> Value {
    serde_json::from_str(include_str!("fixtures/inflation-curves.json")).unwrap()
}

fn case(id: &str) -> Value {
    let reference = reference();
    let cases = reference["cases"].as_array().unwrap();
    cases.iter().find(|case| case["id"] == id).unwrap().clone()
}

fn number(value: &Value) -> f64 {
    value.as_str().unwrap().parse().unwrap()
}

fn month(text: &str) -> YearMonth {
    let (year, month) = text.split_once('-').unwrap();
    YearMonth::new(year.parse().unwrap(), month.parse().unwrap())
}

fn date(text: &str) -> Date {
    Date::parse(text).unwrap()
}

fn observation(case: &Value) -> IndexObservation {
    serde_json::from_value(case["observation"].clone()).unwrap()
}

/// A case's recipe, written as JSON. Its reference date is its first swap's start.
fn recipe_json(case: &Value) -> Value {
    let swaps = case["swaps"].as_array().unwrap();
    json!({
        "key": {"id": "I.CPI", "version": "1"},
        "role": {"kind": "Inflation", "index_id": "CPI"},
        "currency": "USD",
        "reference_date": swaps[0]["start"],
        "time_basis": "Act365Fixed",
        "representation": "IndexLevels",
        "interpolation": "LogLinear",
        "extrapolation": "None",
        "dependencies": [],
        "calibration": "Piecewise",
        "source": {"ZeroCouponInflationSwaps": {
            "observation": case["observation"],
            "published_levels": case["published"].as_object().unwrap().iter()
                .map(|(text, level)| json!({"month": month(text), "level": number(level)}))
                .collect::<Vec<_>>(),
            "seasonal_factors": case["seasonal_factors"].as_array()
                .map(|factors| factors.iter().map(number).collect::<Vec<_>>()),
            "swaps": swaps.iter().map(|swap| json!({
                "id": format!("{} to {}", swap["start"].as_str().unwrap(), swap["maturity"].as_str().unwrap()),
                "start_date": swap["start"],
                "maturity_date": swap["maturity"],
                "quote": {"value": number(&swap["rate"]), "unit": "DecimalRate"},
                "tolerance": 1e-12,
            })).collect::<Vec<_>>(),
        }},
    })
}

fn build_json(recipe: &Value) -> CurveContractResult<Arc<BuiltCurve>> {
    let recipe: CurveRecipe = serde_json::from_value(recipe.clone()).unwrap();
    let built = build_curve_set(std::slice::from_ref(&recipe), &CurveSet::new())?;
    Ok(Arc::clone(built.curves.get(&recipe.key)?))
}

fn build(case: &Value) -> Arc<BuiltCurve> {
    build_json(&recipe_json(case)).unwrap()
}

fn level(curve: &BuiltCurve, month: YearMonth) -> f64 {
    let value = curve.query(&CurveQuery::IndexLevel { month }).unwrap();
    assert_eq!(value.unit, CurveQueryUnit::IndexLevel);
    assert_eq!(value.curve, curve.recipe().key);
    assert!(!value.extrapolated && value.day_count.is_none() && value.compounding.is_none());
    value.value
}

fn reference_level(curve: &BuiltCurve, date: Date, observation: IndexObservation) -> f64 {
    let query = CurveQuery::ReferenceIndexLevel { date, observation };
    let value = curve.query(&query).unwrap();
    assert_eq!(value.unit, CurveQueryUnit::IndexLevel);
    value.value
}

#[track_caller]
fn assert_level(actual: f64, expected: &Value, what: &str) {
    let expected = number(expected);
    let gap = (actual / expected - 1.0).abs();
    assert!(
        gap <= LEVEL_BOUND,
        "{what}: {actual} is {gap:e} from {expected}"
    );
}

/// The error, as `field: reason` or `unsupported capability: reason`.
#[track_caller]
fn refusal<T>(result: CurveContractResult<T>) -> String {
    match result {
        Err(error) => error.to_string(),
        Ok(_) => panic!("not refused"),
    }
}

#[test]
fn every_level_matches_the_independent_calculation() {
    for case in reference()["cases"].as_array().unwrap() {
        let id = case["id"].as_str().unwrap();
        let curve = build(case);
        let observation = observation(case);
        for (text, expected) in case["levels"].as_object().unwrap() {
            assert_level(
                level(&curve, month(text)),
                expected,
                &format!("{id} {text}"),
            );
        }
        for (text, expected) in case["reference_levels"].as_object().unwrap() {
            let actual = reference_level(&curve, date(text), observation);
            assert_level(actual, expected, &format!("{id} on {text}"));
        }
        for (text, published) in case["published"].as_object().unwrap() {
            assert_eq!(level(&curve, month(text)), number(published), "{id} {text}");
        }
        let diagnostics = curve.inflation_diagnostics().unwrap();
        assert_eq!(
            diagnostics.last_published_month,
            month(case["last_published_month"].as_str().unwrap()),
            "{id}"
        );
        let swaps = case["swaps"].as_array().unwrap();
        assert_eq!(diagnostics.nodes.len(), swaps.len(), "{id}");
        let quotes = &curve.diagnostics().quotes;
        assert_eq!(quotes.len(), swaps.len(), "{id}");
        for ((swap, node), quote) in swaps.iter().zip(&diagnostics.nodes).zip(quotes) {
            let (start, maturity) = (
                date(swap["start"].as_str().unwrap()),
                date(swap["maturity"].as_str().unwrap()),
            );
            let what = format!("{id} to {maturity}");
            assert_eq!(
                node.month,
                month(swap["node_month"].as_str().unwrap()),
                "{what}"
            );
            assert_eq!(node.level, level(&curve, node.month), "{what}");
            assert_eq!(node.helper_id, quote.helper_id, "{what}");
            assert_eq!(quote.pillar, maturity, "{what}");
            assert!(quote.residual.abs() <= quote.tolerance, "{what}");
            let start_level = reference_level(&curve, start, observation);
            let maturity_level = reference_level(&curve, maturity, observation);
            assert_level(start_level, &swap["start_level"], &what);
            assert_level(maturity_level, &swap["maturity_level"], &what);
        }
        assert!(curve.diagnostics().pillars.is_empty(), "{id}");
    }
}

#[test]
fn only_the_ratios_of_the_seasonal_factors_matter() {
    for id in ["monthly_seasonal", "interpolated_seasonal"] {
        let case = case(id);
        for scale in [1e-307, 100.0, 1e300] {
            let mut recipe = recipe_json(&case);
            let factors = recipe
                .pointer_mut("/source/ZeroCouponInflationSwaps/seasonal_factors")
                .unwrap();
            for factor in factors.as_array_mut().unwrap() {
                *factor = json!(factor.as_f64().unwrap() * scale);
            }
            let curve = build_json(&recipe).unwrap();
            for (text, expected) in case["levels"].as_object().unwrap() {
                let what = format!("{id} {text}, factors times {scale:e}");
                assert_level(level(&curve, month(text)), expected, &what);
            }
        }
    }
}

#[test]
fn each_refused_curve_and_month_says_why() {
    let reference = reference();
    let curves = reference["refusals"]["curves"].as_array().unwrap();
    let expected = [
        (
            "starts_after_the_last_published_level",
            "swap.start_date: 2027-03-17 to 2028-03-17 reads 2026-12, which has no published level",
        ),
        (
            "starts_on_a_month_without_its_second_level",
            "swap.start_date: 2026-12-17 to 2027-12-17 reads 2026-10, which has no published level",
        ),
        (
            "starts_on_an_unpublished_month",
            "swap.start_date: 2026-12-17 to 2027-12-17 reads 2026-10, which has no published level",
        ),
        (
            "reads_only_published_months",
            "swap.maturity_date: 2026-12-17 to 2027-02-17 reads only published months",
        ),
        (
            "leaves_no_positive_level",
            "swap.quote: 2026-12-02 to 2027-02-02 leaves 2026-12 no positive level",
        ),
        (
            "leaves_no_positive_level_after_a_node",
            "swap.quote: 2026-12-02 to 2028-01-02 leaves 2027-11 no positive level",
        ),
        (
            "two_swaps_with_one_node_month",
            "swap.maturity_date: 2026-12-18 to 2027-12-18 fixes 2027-09, as another swap does",
        ),
        (
            "dates_not_whole_months_apart",
            "swap.maturity_date: 2026-12-17 to 2027-12-20 does not mature a whole number of months after its start",
        ),
    ];
    assert_eq!(curves.len(), expected.len());
    for (case, (id, reason)) in curves.iter().zip(expected) {
        assert_eq!(case["id"], id);
        assert_eq!(refusal(build_json(&recipe_json(case))), reason, "{id}");
    }

    let months = reference["refusals"]["months"].as_array().unwrap();
    let expected = [
        "index.month: 2026-08 is before the curve's first published level",
        "index.month: 2056-10 is after the curve's last node",
        "index.month: 2026-10 has no published level",
    ];
    assert_eq!(months.len(), expected.len());
    for (row, reason) in months.iter().zip(expected) {
        let curve = build(&case(row["case"].as_str().unwrap()));
        let query = CurveQuery::IndexLevel {
            month: month(row["month"].as_str().unwrap()),
        };
        assert_eq!(refusal(curve.query(&query)), reason);
    }
}

#[test]
fn an_input_outside_its_domain_is_refused() {
    let recipe = recipe_json(&case("interpolated_lag_3"));
    build_json(&recipe).unwrap();
    let refused = |pointer: &str, value: Value| {
        let mut changed = recipe.clone();
        *changed.pointer_mut(pointer).unwrap() = value;
        refusal(build_json(&changed))
    };
    let source = |path: &str| format!("/source/ZeroCouponInflationSwaps/{path}");
    let published = recipe["source"]["ZeroCouponInflationSwaps"]["published_levels"].clone();
    let mut twice = published.as_array().unwrap().clone();
    twice.push(published[0].clone());
    let mut seasonal = [1.0; 12];
    seasonal[7] = 0.0;
    for (path, value, reason) in [
        (
            "published_levels",
            json!([]),
            "published_levels: at least one published level required",
        ),
        (
            "published_levels",
            json!(twice),
            "published_levels: 2026-09 has two levels",
        ),
        (
            "published_levels/1/level",
            json!(0.0),
            "published_levels: 2026-10's level must be positive and at most 1e12",
        ),
        (
            "published_levels/1/month/month",
            json!(13),
            "index.month: must be a calendar month in years 0001..9999",
        ),
        (
            "seasonal_factors",
            json!(seasonal),
            "seasonal_factors: must be positive and finite",
        ),
        (
            "observation/lag_months",
            json!(13),
            "observation.lag_months: must be at most 12",
        ),
        (
            "swaps",
            json!([]),
            "resource bound exceeded: inflation swaps",
        ),
        (
            "swaps/1/id",
            recipe["source"]["ZeroCouponInflationSwaps"]["swaps"][0]["id"].clone(),
            "swap.id: duplicate helper identity",
        ),
        (
            "swaps/0/start_date",
            json!("2026-12-16"),
            "swap.start_date: 2026-12-17 to 2027-12-17 starts before the curve's reference date",
        ),
        (
            "swaps/0/quote",
            json!({"value": 100.0, "unit": "PricePer100"}),
            "quote.unit: an annualized rate unit is required",
        ),
        (
            "swaps/0/quote/value",
            json!(-1.0),
            "numerical failure: periodic compounding base must be positive and finite",
        ),
        (
            "swaps/0/tolerance",
            json!(0.0),
            "tolerance: must be finite and positive in the native quote unit",
        ),
    ] {
        assert_eq!(refused(&source(path), value), reason, "{path}");
    }

    // One shape builds an inflation curve, and its source and values build no other.
    let shape = "unsupported inflation curve: requires IndexLevels from ZeroCouponInflationSwaps, LogLinear interpolation, no extrapolation and Piecewise calibration";
    let incompatible = "representation: incompatible with curve role";
    for (pointer, value, reason) in [
        ("/interpolation", json!("Linear"), shape),
        ("/extrapolation", json!("Flat"), shape),
        ("/calibration", json!("Direct"), shape),
        ("/source", json!({"Nodes": []}), shape),
        ("/representation", json!("DiscountFactors"), incompatible),
        (
            "/representation",
            json!({"ZeroRates": {"compounding": "Continuous"}}),
            incompatible,
        ),
        (
            "/role",
            json!({"kind": "Discount", "collateral_currency": "USD"}),
            incompatible,
        ),
    ] {
        assert_eq!(refused(pointer, value), reason, "{pointer}");
    }
    let mut discount = recipe.clone();
    discount["role"] = json!({"kind": "Discount", "collateral_currency": "USD"});
    discount["representation"] = json!("DiscountFactors");
    assert_eq!(refusal(build_json(&discount)), shape);
    let mut role = recipe.clone();
    role["role"]["index_id"] = json!("");
    assert!(refusal(build_json(&role)).starts_with("index_id: "));
}

/// A direct rate curve on the case's date and time basis.
fn rate_recipe() -> CurveRecipe {
    serde_json::from_value(json!({
        "key": {"id": "D.OIS", "version": "1"},
        "role": {"kind": "Discount", "collateral_currency": "USD"},
        "currency": "USD",
        "reference_date": "2026-12-17",
        "time_basis": "Act365Fixed",
        "representation": "DiscountFactors",
        "interpolation": "LogLinear",
        "extrapolation": "None",
        "dependencies": [],
        "calibration": "Direct",
        "source": {"Nodes": [
            {"pillar": {"Tenor": 0.0}, "quote": {"value": 1.0, "unit": "DiscountFactor"}},
            {"pillar": {"Tenor": 5.0}, "quote": {"value": 0.85, "unit": "DiscountFactor"}},
        ]},
    }))
    .unwrap()
}

#[test]
fn an_inflation_curve_has_no_model_time_and_a_rate_curve_no_index_level() {
    let case = case("monthly_lag_3");
    let curve = build(&case);
    let model_time = json!([
        {"kind": "Raw", "point": {"Tenor": 1.0}},
        {"kind": "DiscountFactor", "point": {"Date": "2027-12-17"}},
        {"kind": "DiscountRatio", "start": {"Tenor": 1.0}, "end": {"Tenor": 2.0}},
        {"kind": "ZeroRate", "point": {"Tenor": 1.0},
            "compounding": "Annual", "day_count": "Act365Fixed"},
        {"kind": "ForwardRate", "start": {"Tenor": 1.0}, "end": {"Tenor": 2.0},
            "compounding": "Annual", "day_count": "Act365Fixed"},
        {"kind": "InstantaneousForward", "point": {"Tenor": 1.0}},
        {"kind": "FlatForwardRate", "point": {"Tenor": 1.0}, "side": "Left"},
        {"kind": "MonotoneConvexForward", "point": {"Tenor": 1.0}, "side": "Right"},
        {"kind": "UfrForward", "point": {"Tenor": 1.0}},
        {"kind": "UfrJoinedForward", "point": {"Tenor": 1.0}, "side": "Left"},
        {"kind": "SurvivalProbability", "point": {"Tenor": 1.0}},
        {"kind": "DefaultProbability", "start": {"Tenor": 1.0}, "end": {"Tenor": 2.0},
            "conditional": false},
        {"kind": "HazardRate", "point": {"Tenor": 1.0}, "side": "Left"},
    ]);
    let refused = "unsupported model time: an inflation curve is by month: query IndexLevel or ReferenceIndexLevel";
    for query in model_time.as_array().unwrap() {
        let typed: CurveQuery = serde_json::from_value(query.clone()).unwrap();
        assert_eq!(refusal(curve.query(&typed)), refused, "{query}");
    }
    assert_eq!(refusal(curve.domain()), refused);
    assert_eq!(refusal(curve.date_to_tenor(date("2027-12-17"))), refused);
    let to_date = curve.tenor_to_date(1.0, TenorRounding::Nearest);
    assert_eq!(refusal(to_date), refused);
    assert_eq!(
        refusal(curve.interpolation_grid()),
        "unsupported interpolation grid: an inflation curve's nodes are months, not model times"
    );

    let rates = build_curve_set(&[rate_recipe()], &CurveSet::new()).unwrap();
    let rates = rates.curves.get(&rate_recipe().key).unwrap();
    assert!(rates.inflation_diagnostics().is_none());
    for query in [
        CurveQuery::IndexLevel {
            month: YearMonth::new(2027, 9),
        },
        CurveQuery::ReferenceIndexLevel {
            date: date("2027-12-17"),
            observation: observation(&case),
        },
    ] {
        assert_eq!(
            refusal(rates.query(&query)),
            "unsupported index level: requires an inflation curve"
        );
    }
}

#[test]
fn no_curve_is_derived_from_an_inflation_curve() {
    let base = recipe_json(&case("monthly_lag_3"));
    let supplied = build_curve_set(
        &[serde_json::from_value(base.clone()).unwrap()],
        &CurveSet::new(),
    )
    .unwrap()
    .curves;
    let refused = |changes: &Value| {
        let mut derived = base.clone();
        derived["key"]["id"] = json!("DERIVED");
        derived["dependencies"] = json!([base["key"]]);
        derived["calibration"] = json!("Direct");
        for (field, value) in changes.as_object().unwrap() {
            derived[field] = value.clone();
        }
        let recipe = serde_json::from_value(derived).unwrap();
        refusal(build_curve_set(&[recipe], &supplied))
    };
    let key = &base["key"];
    let zero_rates = json!({"ZeroRates": {"compounding": "Continuous"}});
    let discount = json!({"kind": "Discount", "collateral_currency": "USD"});
    // Each source as the rate curve it builds over a rate curve.
    for (changes, reason) in [
        (
            json!({"role": discount, "representation": zero_rates,
                "source": {"ContinuousZeroSpread":
                    {"base": key, "spread": {"value": 0.01, "unit": "DecimalRate"}}}}),
            "base: ",
        ),
        (
            json!({"role": discount, "representation": "DiscountFactors",
                "source": {"DiscountEquivalent": {"base": key}}}),
            "curve view: ",
        ),
        (
            json!({"role": discount, "representation": "DiscountFactors",
                "source": {"Rolled": {"base": key, "policy": "StickyForward"}}}),
            "curve view: ",
        ),
        (
            json!({"role": {"kind": "Projection", "index_id": "CPI"},
                "representation": "DiscountFactors",
                "source": {"OvernightProjection": {"discount": key, "index_id": "CPI"}}}),
            "overnight projection: ",
        ),
        (
            json!({"role": discount, "representation": "DiscountFactors",
                "interpolation": "Delegated",
                "source": {"Delegated": {"base": key, "fallback": "Strict",
                    "range": {"start": {"Tenor": 0.0}, "end": {"Tenor": 1.0}}}}}),
            "structured dependency: ",
        ),
        (
            json!({"role": discount, "representation": "DiscountFactors",
                "interpolation": "Segmented",
                "source": {"Segmented": {"join_tolerance": 1e-9, "segments": [{"base": key,
                    "start": {"Tenor": 0.0}, "end": {"Tenor": 1.0}, "fallback": "Strict"}]}}}),
            "structured dependency: ",
        ),
        (
            json!({"role": discount, "representation": zero_rates,
                "interpolation": "FlatForward",
                "extrapolation": {"UfrConvergence": {"ufr": 0.03, "alpha": 0.1}},
                "source": {"UfrConvergence":
                    {"base": key, "last_liquid_point": {"Tenor": 1.0}}}}),
            "ufr.base: ",
        ),
    ] {
        let actual = refused(&changes);
        assert!(
            actual.starts_with(reason),
            "{}: {actual}",
            changes["source"]
        );
    }
}

#[test]
fn the_recipe_round_trips_and_the_order_of_its_inputs_does_not_matter() {
    let json = recipe_json(&case("interpolated_seasonal"));
    let curve = build_json(&json).unwrap();
    assert_eq!(serde_json::to_value(curve.recipe()).unwrap(), json);
    assert_eq!(
        serde_json::to_value(CurveRole::Inflation {
            index_id: "US.CPI".into()
        })
        .unwrap(),
        json!({"kind": "Inflation", "index_id": "US.CPI"})
    );
    assert!(curve
        .same_valuation_state(&build_json(&json).unwrap())
        .unwrap());

    let mut reversed = json.clone();
    for list in ["published_levels", "swaps"] {
        reversed["source"]["ZeroCouponInflationSwaps"][list]
            .as_array_mut()
            .unwrap()
            .reverse();
    }
    let reversed = build_json(&reversed).unwrap();
    assert_eq!(
        reversed.inflation_diagnostics(),
        curve.inflation_diagnostics()
    );
    assert_eq!(reversed.diagnostics(), curve.diagnostics());

    let mut other = json;
    other["source"]["ZeroCouponInflationSwaps"]["published_levels"][2]["level"] = json!(329.901);
    assert!(!curve
        .same_valuation_state(&build_json(&other).unwrap())
        .unwrap());
}

#[test]
fn a_swap_reprices_in_its_own_unit_within_its_tolerance() {
    let mut json = recipe_json(&case("interpolated_lag_3"));
    let first = "/source/ZeroCouponInflationSwaps/swaps/0";
    *json.pointer_mut(&format!("{first}/quote")).unwrap() =
        json!({"value": 2.65, "unit": "PercentRate"});
    let curve = build_json(&json).unwrap();
    let quote = &curve.diagnostics().quotes[0];
    assert_eq!(quote.input.unit, QuoteUnit::PercentRate);
    assert_eq!(quote.model.unit, QuoteUnit::PercentRate);
    let decimal = build(&case("interpolated_lag_3"));
    let node = |curve: &BuiltCurve| curve.inflation_diagnostics().unwrap().nodes[0].level;
    assert!((node(&curve) / node(&decimal) - 1.0).abs() <= LEVEL_BOUND);

    // No rounding error is inside a tolerance this small.
    let refused = (0..6).any(|swap| {
        let mut json = json.clone();
        json["source"]["ZeroCouponInflationSwaps"]["swaps"][swap]["tolerance"] = json!(1e-300);
        matches!(
            build_json(&json),
            Err(CurveContractError::RepricingFailure { tolerance, .. }) if tolerance == 1e-300
        )
    });
    assert!(refused);
}
