//! Curves fitted to SOFR futures, against `tests/scripts/futures_curve_reference.py`'s: the
//! same contracts and swaps, evaluated without this library.
use convex_analytics::{futures::AccrualDays, rate_calibration::*};
use convex_core::{
    calendars::USGovernmentCalendar,
    cashflows::{CashflowError, PaymentDateEntitlement},
    contracts::{ExactDecimal, IndexId, UtcTimestamp, Version},
    fixings::*,
    futures::FuturesSettlement,
    ids::Tenor,
    Date,
};
use convex_curves::contracts::*;
use convex_rates::{CalendarBinding, CashflowContext, LegCalendars, ReferencePin, SwapCalendars};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::BTreeMap;

/// Largest gap from the reference's zero rates: a millionth of a basis point.
const ZERO_RATE_BOUND: f64 = 1e-10;

#[derive(Deserialize)]
struct Reference {
    cases: Vec<Case>,
    refusals: Vec<Case>,
}
#[derive(Clone, Deserialize)]
struct Case {
    id: String,
    known_at: String,
    reference_date: String,
    published: BTreeMap<String, String>,
    #[serde(default)]
    carried: BTreeMap<String, CarriedRate>,
    /// The date a refused curve has no rate for.
    missing: Option<String>,
    nodes: Vec<Node>,
}
#[derive(Clone, Deserialize)]
struct CarriedRate {
    from: String,
}
#[derive(Clone, Deserialize)]
struct Node {
    date: String,
    zero_rate: Option<String>,
    #[serde(flatten)]
    instrument: Instrument,
}
#[derive(Clone, Deserialize)]
#[serde(untagged)]
enum Instrument {
    Future(FutureNode),
    Swap { swap: String, rate: String },
}
#[derive(Clone, Deserialize)]
struct FutureNode {
    contract: String,
    month: String,
    start: String,
    end: String,
    price: String,
    convexity: String,
    days: Option<AccrualDays>,
}

fn reference() -> Reference {
    serde_json::from_str(include_str!(
        "../../../tests/fixtures/curves/futures-curves.json"
    ))
    .unwrap()
}
fn case(id: &str) -> Case {
    let mut cases = reference().cases.into_iter();
    cases.find(|case| case.id == id).unwrap()
}
fn date(text: &str) -> Date {
    Date::parse(text).unwrap()
}
fn number(text: &str) -> f64 {
    text.parse().unwrap()
}
fn calendar_pin() -> ReferencePin {
    serde_json::from_value(json!({"id": "SOFR", "version": 1})).unwrap()
}
/// Each day's rate is published the next business day at 12:00 UTC.
fn publication(_: &IndexId, day: Date) -> Result<UtcTimestamp, CashflowError> {
    PublicationRule::new(1, 12 * 3600)?.expected_publication(&USGovernmentCalendar::new(), day)
}

impl Case {
    fn context(&self) -> RateCalibrationContext {
        let known_at = UtcTimestamp::parse(&self.known_at).unwrap();
        RateCalibrationContext {
            as_of: known_at,
            cashflows: CashflowContext {
                fixings: FixingContext {
                    valuation_date: date(&self.reference_date),
                    known_at,
                    unpublished: UnpublishedFixingPolicy::Forecast,
                    final_only: true,
                },
                on_payment: PaymentDateEntitlement::Include,
            },
        }
    }

    /// The rates held, and the one each awaited or late day is carried from.
    fn history(&self) -> FixingSeries {
        let known_at = self.context().as_of;
        let observation = |day: &str, rate: &str, published_at, status| FixingObservation {
            index_id: IndexId::new("USD.SOFR").unwrap(),
            observation_date: date(day),
            rate: ExactDecimal::parse(rate).unwrap().decimal(),
            published_at,
            known_at,
            revision: Version::new(1).unwrap(),
            status,
            source_id: "made-up".to_string().try_into().unwrap(),
        };
        let published = self.published.iter().map(|(day, rate)| {
            let published_at = publication(&IndexId::new("USD.SOFR").unwrap(), date(day));
            observation(day, rate, published_at.unwrap(), FixingStatus::Final)
        });
        let carried = self.carried.iter().map(|(day, carried)| {
            let from = date(&carried.from);
            let rate = &self.published[&carried.from];
            observation(day, rate, known_at, FixingStatus::Carried { from })
        });
        FixingSeries::new(published.chain(carried).collect()).unwrap()
    }

    /// The curve's recipe, fitted node by node.
    fn recipe(&self) -> RateCurveRecipe {
        let pillars: Vec<_> = self.nodes.iter().map(|node| &node.date).collect();
        let helpers: Vec<_> = self.nodes.iter().map(|node| self.helper(node)).collect();
        let ids: Vec<_> = helpers.iter().map(|helper| &helper["id"]).collect();
        serde_json::from_value(json!({
            "curve": {
                "key": {"id": "D.OIS", "version": "1"},
                "role": {"kind": "Discount", "collateral_currency": "USD"},
                "currency": "USD",
                "reference_date": self.reference_date,
                "time_basis": "Act365Fixed",
                "representation": {"ZeroRates": {"compounding": "Continuous"}},
                "interpolation": "Linear",
                "extrapolation": "None",
                "dependencies": [],
                "calibration": "Piecewise",
                "source": {"Helpers": ids},
            },
            "pillars": pillars,
            "helpers": helpers,
            "overnight_projection":
                {"key": {"id": "P.SOFR", "version": "1"}, "index_id": "USD.SOFR"},
            "bootstrap": {"lower_zero": -0.08, "upper_zero": 0.15, "max_iterations": 100},
            "overlap_policy": "Reject",
        }))
        .unwrap()
    }

    fn helper(&self, node: &Node) -> Value {
        let (id, terms, value, unit) = match &node.instrument {
            Instrument::Future(future) => (
                format!("{} {}", future.contract, future.month),
                future_terms(future),
                number(&future.price),
                "FuturePrice100MinusRate",
            ),
            Instrument::Swap { swap, rate } => (
                swap.clone(),
                swap_terms(date(&self.reference_date), &node.date, swap, rate),
                number(rate),
                "DecimalRate",
            ),
        };
        json!({
            "id": id,
            "pillar": node.date,
            "terms": terms,
            "quote": {"value": value, "unit": unit},
            "tolerance": if unit == "DecimalRate" { 1e-12 } else { 1e-10 },
        })
    }
}

fn future_terms(future: &FutureNode) -> Value {
    let FutureNode {
        contract,
        month,
        start,
        end,
        convexity,
        ..
    } = future;
    let id = format!("CME-{contract}-{month}");
    let is_compounded = contract == "SR3";
    json!({
        "kind": "rate_future",
        "contract": {
            "instrument_id": id,
            "stamp": {
                "id": id, "version": 1, "source": "made-up",
                "source_at": "2026-01-02T00:00:00Z", "available_at": "2026-01-02T00:00:00Z",
                "valid_until": "2040-01-01T00:00:00Z", "quality": "synthetic", "evidence": "a reference curve's",
            },
            "exchange": "CME",
            "product_code": contract,
            "contract_code": id,
            "contract_month":
                {"year": date(start).year(), "month": date(start).month()},
            "currency": "USD",
            "listed_from": "2026-01-02",
            "last_trade": date(end).add_days(-1).to_string(),
            "expiry": end,
            "currency_per_price_point": if is_compounded { "2500" } else { "4167" },
            "ticks": [{"from": "2026-01-02", "until": null, "increment": "0.0025"}],
            "daily_settlement": {
                "calendar": calendar_pin(), "time_zone": "America/Chicago",
                "cash_decimal_places": 2,
            },
            "settlement": {
                "kind": "rate",
                "final_settlement": end,
                "accrual": {
                    "kind": "overnight", "index": "USD.SOFR", "start": start, "end": end,
                    "calendar": calendar_pin(),
                    "averaging": if is_compounded { "compounded" } else { "arithmetic" },
                    "day_count": "Act360",
                },
                "convexity": {"kind": "not_admitted"},
            },
        },
        "projection_curve": {"id": "P.SOFR", "version": "1"},
        "convexity": convexity,
    })
}

/// An overnight swap from two business days on, whose last rate ends on `last`: annual
/// coupons, or one if it is shorter.
fn swap_terms(reference: Date, last: &str, tenor: &str, rate: &str) -> Value {
    let calendar = USGovernmentCalendar::new();
    let start = convex_core::calendars::checked::add_business_days(reference, 2, &calendar);
    let start = start.unwrap();
    let end = match Tenor::parse(tenor).unwrap() {
        Tenor::Weeks(weeks) => start.add_days(7 * i64::from(weeks)),
        Tenor::Years(years) => start.add_years(years as i32).unwrap(),
        other => panic!("no swap of {other}"),
    };
    let step = |value: &str| json!([{"start": start, "end": last, "value": value}]);
    let leg = json!({
        "schedule": {
            "start_date": start, "end_date": end, "frequency": "Annual",
            "stub_type": "ShortFirst", "end_of_month": false,
            "first_regular_date": null, "penultimate_date": null,
        },
        "dates": {
            "accrual_adjustment": "ModifiedFollowing", "payment_adjustment": "Following",
            "payment_delay": {"BusinessDays": 0}, "fixing_offset": null,
            "observation_offset": null, "ex_coupon": null,
        },
        "calendars": {"accrual": calendar_pin(), "payment": calendar_pin()},
        "day_count": "Act360",
        "notionals": step("1000000"),
        "rounding": "Unrounded",
        "negative_coupons": "Allow",
    });
    json!({
        "kind": "swap", "schema_version": 1, "trade_id": tenor, "version": 1,
        "currency": "USD", "side": "PayFixed", "effective_date": start, "maturity_date": end,
        "fixed": {"leg": leg, "rates": step(rate)},
        "floating": {
            "kind": "overnight", "leg": leg, "index_id": "USD.SOFR",
            "observation_calendar": calendar_pin(),
            "convention": {
                "lookback_business_days": 0, "observation_shift": false,
                "lockout_business_days": 0,
            },
            "profiles": {"spreads": step("0"), "gearings": step("1")},
            "projection_curve": {"id": "P.SOFR", "version": "1"},
            "fixing_policy": {"unpublished": "Forecast", "final_only": true},
        },
        "collateral": {
            "agreement": {"id": "CSA.USD", "version": 1}, "currency": "USD",
            "discount_curve": {"id": "D.OIS", "version": "1"},
        },
    })
}

fn fit(
    case: &Case,
    recipe: &RateCurveRecipe,
) -> Result<RateCurveBuildOutput, RateCalibrationError> {
    let (calendar, pin) = (USGovernmentCalendar::new(), calendar_pin());
    let binding = || CalendarBinding {
        pin: &pin,
        calendar: &calendar,
    };
    let leg = || LegCalendars {
        accrual: binding(),
        payment: binding(),
    };
    let resources: Vec<_> = recipe
        .helpers
        .iter()
        .map(|helper| match helper.terms {
            RateCalibrationTerms::RateFuture(_) => RateHelperResources::RateFuture(binding()),
            _ => RateHelperResources::Swap(SwapCalendars {
                fixed: leg(),
                floating: leg(),
                reset: None,
                fixing: None,
                observation: Some(binding()),
            }),
        })
        .collect();
    build_rate_curve_set(
        &[RateCurveBuildInput {
            recipe,
            resources: &resources,
        }],
        &CurveSet::new(),
        &case.history(),
        case.context(),
        FitNumericalControls::default(),
        publication,
    )
}

/// The same curve by least squares. A futures price moves a hundred times as far as a rate.
fn least_squares(mut recipe: RateCurveRecipe) -> RateCurveRecipe {
    recipe.bootstrap = None;
    recipe.curve.calibration = CalibrationMode::Global(GlobalFitSettings {
        max_iterations: 100,
        objective_tolerance: 1e-13,
        initial_zeros: vec![0.03; recipe.pillars.len()],
        lower_zero: -0.08,
        upper_zero: 0.15,
        quote_scales: recipe
            .helpers
            .iter()
            .map(|helper| match helper.quote.unit {
                QuoteUnit::FuturePrice100MinusRate => 100.0,
                _ => 1.0,
            })
            .collect(),
        weights: vec![1.0; recipe.helpers.len()],
    });
    recipe
}

fn assert_matches(case: &Case, built: &RateCurveBuildOutput, named: &str) {
    let [calibration] = &built.calibrations[..] else {
        panic!("{named}: one curve");
    };
    let (_, zero_rates) = calibration.curve.interpolation_grid().unwrap();
    let helpers = &calibration.repriced_helpers;
    assert_eq!(helpers.len(), case.nodes.len(), "{named}");
    for ((node, actual), helper) in case.nodes.iter().zip(&zero_rates[1..]).zip(helpers) {
        let named = format!("{named} at {}", node.date);
        let expected = number(node.zero_rate.as_ref().unwrap());
        assert!(
            (actual - expected).abs() <= ZERO_RATE_BOUND,
            "{named}: {actual} against {expected}"
        );
        let (Instrument::Future(future), RateHelperValuation::RateFuture(valued)) =
            (&node.instrument, helper)
        else {
            continue;
        };
        assert_eq!(valued.quote.value, number(&future.price), "{named}");
        assert_eq!(Some(valued.days), future.days, "{named}");
        // The node is where the contract's last rate ends.
        assert_eq!(valued.last_projected_end, Some(date(&node.date)), "{named}");
    }
}

#[test]
fn futures_and_swaps_fit_the_independent_curves() {
    let cases = reference().cases;
    assert_eq!(cases.len(), 15);
    for case in cases {
        let recipe = case.recipe();
        for (recipe, method) in [
            (recipe.clone(), "node by node"),
            (least_squares(recipe), "least squares"),
        ] {
            let named = format!("{} {method}", case.id);
            let built = fit(&case, &recipe).unwrap_or_else(|error| panic!("{named}: {error}"));
            assert_matches(&case, &built, &named);
        }
    }
}

#[test]
fn a_rate_neither_held_nor_carried_refuses_the_curve() {
    let mut late = case("a_late_rate");
    late.carried.clear();
    late.missing = Some("2026-10-06".into());
    for case in reference().refusals.into_iter().chain([late]) {
        let error = fit(&case, &case.recipe()).unwrap_err();
        let RateCalibrationError::Cashflow(CashflowError::MissingFixings(missing)) = &error else {
            panic!("{}: {error}", case.id);
        };
        let first = missing[0].observation_date.to_string();
        assert_eq!(Some(first), case.missing, "{}", case.id);
    }
}

/// The curve has one source for the adjustment: the helper's convexity.
#[test]
fn a_contract_with_an_adjustment_of_its_own_is_refused() {
    let case = case("quarters_with_convexity");
    let stated = json!([
        {"kind": "zero_assumption", "evidence": "stated"},
        {"kind": "supplied", "decimal_rate": "-0.000010",
         "model": {"id": "convexity", "version": 1}, "evidence": "stated"},
    ]);
    for policy in stated.as_array().unwrap() {
        let mut recipe = case.recipe();
        let RateCalibrationTerms::RateFuture(future) = &mut recipe.helpers[0].terms else {
            panic!("no future");
        };
        let FuturesSettlement::Rate { convexity, .. } = &mut future.contract.settlement else {
            panic!("no rate future");
        };
        *convexity = serde_json::from_value(policy.clone()).unwrap();
        let error = fit(&case, &recipe).unwrap_err().to_string();
        assert!(error.contains("no adjustment of its own"), "{error}");
    }
}

/// On a wide bracket a trial compounds to more than the ±1,000% any quote may state.
#[test]
fn a_trial_price_that_no_quote_may_state_does_not_stop_the_fit() {
    let case = case("five_years_of_quarters");
    let mut recipe = case.recipe();
    recipe.bootstrap.as_mut().unwrap().upper_zero = 0.30;
    assert_matches(&case, &fit(&case, &recipe).unwrap(), "a wide bracket");
}

/// A trial may put a contract's daily rates past 100%; those of the curve it ends on may not.
#[test]
fn a_fitted_rate_beyond_one_hundred_percent_is_refused() {
    let case = case("quarters_with_convexity");
    let fitted_to = |price: f64| {
        let mut recipe = case.recipe();
        recipe.helpers[3].quote.value = price;
        let bracket = recipe.bootstrap.as_mut().unwrap();
        (bracket.lower_zero, bracket.upper_zero) = (-1.0, 1.0);
        fit(&case, &recipe)
    };
    fitted_to(40.0).unwrap();
    let error = fitted_to(10.0).unwrap_err();
    assert!(
        matches!(error, RateCalibrationError::Futures(_))
            && error.to_string().contains("outside [-1,1]"),
        "{error}"
    );
}
