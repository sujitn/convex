//! The OAS calculator's prices against the closed form of
//! `tests/scripts/callable_bond_reference.py`, and where no reference is needed.
use convex_analytics::pricing::price_callable_from_mark;
use convex_analytics::risk::compute_callable_position_risk;
use convex_analytics::spreads::{OASCalculator, ZSpreadCalculator};
use convex_analytics::AnalyticsError;
use convex_bonds::instruments::{CallableBond, FixedRateBond};
use convex_bonds::options::HullWhite;
use convex_bonds::traits::Bond;
use convex_bonds::types::{
    CalendarId, CallEntry, CallSchedule, CallType, PutEntry, PutSchedule, PutType,
};
use convex_core::calendars::BusinessDayConvention;
use convex_core::daycounts::DayCountConvention;
use convex_core::types::{Compounding, Date, Frequency, Mark, Spread, SpreadType};
use convex_curves::{DiscreteCurve, InterpolationMethod, RateCurve, ValueType};
use rust_decimal::prelude::{FromPrimitive, ToPrimitive};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use serde_json::Value;

fn reference() -> Value {
    serde_json::from_str(include_str!("fixtures/callable-bond-prices.json")).unwrap()
}

fn date(text: &str) -> Date {
    Date::parse(text).unwrap()
}

fn number(row: &Value, key: &str) -> f64 {
    row[key].as_f64().unwrap()
}

/// The reference's Hull-White model for one of its cases.
fn model(reference: &Value, case: &Value) -> HullWhite {
    HullWhite::new(
        number(reference, "mean_reversion"),
        number(case, "volatility"),
    )
}

/// One case of the reference: the terms its bond is priced on, and the day it is exercised.
struct ReferenceCase {
    settlement: Date,
    maturity: Date,
    curve: RateCurve<DiscreteCurve>,
    oas: f64,
    exercise_date: Date,
    exercise_price: f64,
}

impl ReferenceCase {
    fn new(row: &Value) -> Self {
        let field = |key: &str| date(row[key].as_str().unwrap());
        Self {
            settlement: field("settlement"),
            maturity: field("maturity"),
            curve: act_365_curve(
                field("curve_date"),
                number(row, "rate"),
                number(row, "slope"),
            ),
            oas: number(row, "oas_bps") / 10_000.0,
            exercise_date: field("exercise_date"),
            exercise_price: number(row, "exercise_price"),
        }
    }

    /// The case's bond of `face`, callable and then puttable on the exercise date alone, each
    /// with the prefix of its reference fields.
    fn bonds(&self, face: Decimal) -> [(&'static str, CallableBond); 2] {
        let (day, price) = (self.exercise_date, self.exercise_price);
        let unadjusted = BusinessDayConvention::Unadjusted;
        [
            (
                "callable",
                callable(self.maturity, unadjusted, face, day, price),
            ),
            (
                "puttable",
                puttable(self.maturity, face, put_on(PutType::European, day, price)),
            ),
        ]
    }
}

/// A continuous zero rate of `rate + slope * t`, t in years of 365 days, held on tenors of
/// `day_count`.
fn linear_zero_curve(
    reference_date: Date,
    day_count: DayCountConvention,
    rate: f64,
    slope: f64,
) -> RateCurve<DiscreteCurve> {
    let years_of_365 = f64::from(day_count.nominal_days_per_year()) / 365.0;
    let tenors = vec![0.0, 60.0];
    let zero_rates = tenors
        .iter()
        .map(|t| (rate + slope * t * years_of_365) * years_of_365)
        .collect();
    let value_type = ValueType::ZeroRate {
        compounding: Compounding::Continuous,
        day_count,
    };
    RateCurve::new(
        DiscreteCurve::new(
            reference_date,
            tenors,
            zero_rates,
            value_type,
            InterpolationMethod::Linear,
        )
        .unwrap(),
    )
}

fn act_365_curve(reference_date: Date, rate: f64, slope: f64) -> RateCurve<DiscreteCurve> {
    linear_zero_curve(reference_date, DayCountConvention::Act365Fixed, rate, slope)
}

/// The reference's 5% bond, of `face`, callable on `call_date` alone.
fn callable(
    maturity: Date,
    convention: BusinessDayConvention,
    face: Decimal,
    call_date: Date,
    call_price: f64,
) -> CallableBond {
    let calls =
        CallSchedule::new(CallType::European).with_entry(CallEntry::new(call_date, call_price));
    bond_with_calls(maturity, convention, face, calls)
}

fn bond_with_calls(
    maturity: Date,
    convention: BusinessDayConvention,
    face: Decimal,
    calls: CallSchedule,
) -> CallableBond {
    CallableBond::new(five_percent_bond(maturity, convention, face), calls)
}

fn five_percent_bond(
    maturity: Date,
    convention: BusinessDayConvention,
    face: Decimal,
) -> FixedRateBond {
    FixedRateBond::builder()
        .cusip_unchecked("CALLABLE")
        .coupon_rate(dec!(0.05))
        .issue_date(date("2025-01-15"))
        .maturity(maturity)
        .us_corporate()
        .calendar(CalendarId::weekend_only())
        .business_day_convention(convention)
        .face_value(face)
        .build()
        .unwrap()
}

/// The reference's 5% bond, of `face`, puttable and not callable.
fn puttable(maturity: Date, face: Decimal, puts: PutSchedule) -> CallableBond {
    let base = five_percent_bond(maturity, BusinessDayConvention::Unadjusted, face);
    CallableBond::new_putable(base, puts)
}

fn put_on(put_type: PutType, put_date: Date, price: f64) -> PutSchedule {
    PutSchedule::new(put_type).with_entry(PutEntry::new(put_date, price))
}

fn ten_year(face: Decimal) -> CallableBond {
    callable(
        date("2035-01-15"),
        BusinessDayConvention::Unadjusted,
        face,
        date("2030-01-15"),
        100.0,
    )
}

#[test]
fn a_bond_exercised_once_is_at_its_closed_form_price_whatever_the_face() {
    let reference = reference();
    let rows = reference["cases"].as_array().unwrap();
    assert_eq!(rows.len(), 14);
    for row in rows {
        let case = ReferenceCase::new(row);
        let years = case.settlement.days_between(&case.maturity) as f64 / 365.0;
        for face in [dec!(100), dec!(1000)] {
            for (kind, bond) in case.bonds(face) {
                for steps in [200, 1000] {
                    // The tree's error falls with the length of its steps, and rises with the
                    // volatility.
                    let tolerance = 0.3 * years / steps as f64 * number(row, "volatility") / 0.01;
                    let calculator = OASCalculator::new(model(&reference, row), steps);
                    let price = calculator
                        .price_with_oas(&bond, &case.curve, case.oas, case.settlement)
                        .unwrap();
                    let option = calculator
                        .option_value(&bond, &case.curve, case.oas, case.settlement)
                        .unwrap();
                    let id = format!("{} {face} {steps} {kind}", row["id"]);
                    let error = price - number(row, &format!("{kind}_price"));
                    assert!(error.abs() < tolerance, "{id}: {error}");
                    let straight = price + option;
                    assert!(
                        (straight - number(row, "straight_price")).abs() < 1e-8,
                        "{id} straight: {straight}"
                    );
                }
            }
        }
    }
}

/// The tree's price kinks wherever exercise moves from one node to the next, and the nodes are
/// spaced in proportion to the volatility, so a duration or convexity taken over a shift much
/// smaller than the volatility measures the kinks. Fixed shifts fail the cases at 0.5% and 2%.
#[test]
fn an_effective_duration_and_convexity_are_the_closed_forms() {
    let reference = reference();
    for row in reference["cases"].as_array().unwrap() {
        let case = ReferenceCase::new(row);
        let calculator = OASCalculator::new(model(&reference, row), 200);
        for (kind, bond) in case.bonds(dec!(100)) {
            let id = format!("{} {kind}", row["id"]);
            let duration = calculator
                .effective_duration(&bond, &case.curve, case.oas, case.settlement)
                .unwrap();
            let reference_duration = number(row, &format!("{kind}_duration"));
            let error = duration / reference_duration - 1.0;
            assert!(
                error.abs() < 0.005,
                "{id} duration: {duration} against {reference_duration}"
            );
            let convexity = calculator
                .effective_convexity(&bond, &case.curve, case.oas, case.settlement)
                .unwrap();
            let reference_convexity = number(row, &format!("{kind}_convexity"));
            let error = convexity - reference_convexity;
            assert!(
                error.abs() < 10.0,
                "{id} convexity: {convexity} against {reference_convexity}"
            );
        }
    }
}

/// The same 4% bond and Hull-White model in QuantLib 1.40, whose OAS differ by at most 0.14 bp
/// between 200 and 1,500 steps.
#[test]
fn a_puttable_bonds_oas_is_quantlibs() {
    let settlement = date("2025-04-15");
    let curve = act_365_curve(settlement, 0.04, 0.0);
    let base = || {
        FixedRateBond::builder()
            .cusip_unchecked("PUTTABLE")
            .coupon_rate(dec!(0.04))
            .issue_date(date("2025-01-15"))
            .maturity(date("2035-01-15"))
            .us_corporate()
            .build()
            .unwrap()
    };
    let put_in_2028 = |price| put_on(PutType::Bermudan, date("2028-01-15"), price);
    let put_yearly = put_in_2028(100.0)
        .with_entry(PutEntry::new(date("2027-01-15"), 100.0))
        .with_entry(PutEntry::new(date("2029-01-15"), 100.0));
    let called_yearly = ["2030", "2031", "2032", "2033", "2034"]
        .iter()
        .fold(CallSchedule::new(CallType::Bermudan), |calls, year| {
            calls.with_entry(CallEntry::new(date(&format!("{year}-01-15")), 100.0))
        });
    for (bond, quantlib_oas, quantlib_convexity) in [
        (
            CallableBond::new_putable(base(), put_in_2028(100.0)),
            166.85,
            85.6,
        ),
        (CallableBond::new_putable(base(), put_yearly), 241.41, 46.9),
        (
            CallableBond::new(base(), called_yearly).with_put_schedule(put_in_2028(98.0)),
            100.44,
            62.5,
        ),
    ] {
        let accrued = bond.try_accrued_interest(settlement).unwrap();
        let calculator = OASCalculator::default_hull_white(0.01);
        let oas = calculator
            .calculate(&bond, dec!(96) + accrued, &curve, settlement)
            .unwrap()
            .as_bps()
            .to_f64()
            .unwrap();
        assert!(
            (oas - quantlib_oas).abs() < 0.3,
            "{oas} against {quantlib_oas}"
        );
        let convexity = calculator
            .effective_convexity(&bond, &curve, oas / 10_000.0, settlement)
            .unwrap();
        assert!(
            (convexity / quantlib_convexity - 1.0).abs() < 0.1,
            "{convexity} against {quantlib_convexity}"
        );
    }
}

#[test]
fn a_bond_called_or_put_at_one_price_on_one_day_matures_that_day() {
    let settlement = date("2025-04-15");
    let curve = act_365_curve(settlement, 0.04, 0.002);
    let exercise_date = date("2030-01-15");
    let unadjusted = BusinessDayConvention::Unadjusted;
    let bond =
        ten_year(dec!(100)).with_put_schedule(put_on(PutType::European, exercise_date, 100.0));
    let matures_then = five_percent_bond(exercise_date, unadjusted, dec!(100));
    for oas in [-0.01, 0.0, 0.03] {
        let price = OASCalculator::default_hull_white(0.01)
            .price_with_oas(&bond, &curve, oas, settlement)
            .unwrap();
        let expected = ZSpreadCalculator::new(&curve)
            .try_price_with_spread(&matures_then, oas, settlement)
            .unwrap();
        assert!((price - expected).abs() < 1e-8, "{oas}: {price} {expected}");
    }
}

#[test]
fn the_more_days_a_put_can_be_exercised_the_more_the_bond_is_worth() {
    let settlement = date("2025-04-15");
    let curve = act_365_curve(settlement, 0.06, 0.0);
    let price = |put_type: PutType| {
        let puts = put_on(put_type, date("2026-07-15"), 99.0);
        let bond = puttable(date("2030-01-15"), dec!(100), puts);
        OASCalculator::default_hull_white(0.01).price_with_oas(&bond, &curve, 0.0, settlement)
    };
    let once = price(PutType::European).unwrap();
    assert_eq!(price(PutType::Bermudan).unwrap(), once);
    let any_day = price(PutType::American).unwrap();
    assert!(any_day > once + 0.05, "{any_day} against {once}");
    for triggered in [PutType::ChangeOfControl, PutType::DeathPut] {
        let error = price(triggered).unwrap_err();
        assert!(matches!(error, AnalyticsError::InvalidInput(_)), "{error}");
    }
}

/// QuantLib 1.40 drops an option dated on settlement too, and has one a day later worth par.
#[test]
fn an_option_open_on_the_settlement_date_alone_is_worth_nothing() {
    let settlement = date("2025-04-15");
    let maturity = date("2035-01-15");
    let unadjusted = BusinessDayConvention::Unadjusted;
    let calculator = OASCalculator::default_hull_white(0.01);
    for (rate, is_put) in [(0.08, true), (0.01, false)] {
        let curve = act_365_curve(settlement, rate, 0.0);
        let exercised_on = |day| {
            if is_put {
                puttable(maturity, dec!(100), put_on(PutType::European, day, 100.0))
            } else {
                callable(maturity, unadjusted, dec!(100), day, 100.0)
            }
        };
        let option_value = |day| {
            calculator
                .option_value(&exercised_on(day), &curve, 0.0, settlement)
                .unwrap()
        };
        let on_settlement = option_value(settlement);
        assert!(on_settlement.abs() < 1e-8, "{rate}: {on_settlement}");
        let next_day = date("2025-04-16");
        let bond = exercised_on(next_day);
        let price = calculator
            .price_with_oas(&bond, &curve, 0.0, settlement)
            .unwrap();
        let par = 100.0
            + bond
                .try_accrued_interest(next_day)
                .unwrap()
                .to_f64()
                .unwrap();
        assert!((price - par).abs() < 0.03, "{rate}: {price} against {par}");
    }
}

#[test]
fn an_option_on_maturity_changes_the_redemption() {
    let settlement = date("2025-04-15");
    let curve = act_365_curve(settlement, 0.04, 0.0);
    let calculator = OASCalculator::default_hull_white(0.01);
    // On a business day, and on a Monday redemption two days after a Saturday maturity.
    for (maturity, paid) in [("2035-01-15", "2035-01-15"), ("2033-01-15", "2033-01-17")] {
        let (maturity, paid) = (date(maturity), date(paid));
        let following = BusinessDayConvention::Following;
        let base = || five_percent_bond(maturity, following, dec!(100));
        let put_at =
            |price| CallableBond::new_putable(base(), put_on(PutType::European, maturity, price));
        let called_at = |price| callable(maturity, following, dec!(100), maturity, price);
        let years = settlement.days_between(&paid) as f64 / 365.0;
        for (bond, redemption) in [
            (put_at(105.0), 105.0),
            (put_at(95.0), 100.0),
            (called_at(95.0), 95.0),
            (called_at(105.0), 100.0),
        ] {
            let option_value = calculator
                .option_value(&bond, &curve, 0.01, settlement)
                .unwrap();
            let expected = (100.0 - redemption) * (-0.05 * years).exp();
            assert!(
                (option_value - expected).abs() < 1e-8,
                "{maturity} {redemption}: {option_value} against {expected}"
            );
        }
    }
}

/// Puttable at par in 30 days, so at 97 the holder earns about 3% in that time.
#[test]
fn a_price_below_a_put_days_away_has_a_large_oas_or_none() {
    let settlement = date("2025-06-15");
    let curve = act_365_curve(settlement, 0.04, 0.0);
    let puts = put_on(PutType::European, date("2025-07-15"), 100.0);
    let bond = puttable(date("2035-01-15"), dec!(100), puts);
    let calculator = OASCalculator::default_hull_white(0.01);
    let oas = |clean: Decimal| {
        let dirty = clean + bond.try_accrued_interest(settlement).unwrap();
        calculator.calculate(&bond, dirty, &curve, settlement)
    };
    let at_97 = oas(dec!(97)).unwrap().as_bps().to_f64().unwrap();
    let paid = 97.0 + 5.0 * 150.0 / 360.0;
    let expected = ((102.5_f64 / paid).ln() * 365.0 / 30.0 - 0.04) * 10_000.0;
    assert!(
        (at_97 - expected).abs() < 1e-3,
        "{at_97} against {expected}"
    );
    let error = oas(dec!(90)).unwrap_err().to_string();
    assert!(error.contains("5000 bp"), "{error}");
}

/// Maturing on Saturday 15 January 2028, so the redemption is paid on the Friday or the
/// Monday.
#[test]
fn a_call_never_worth_exercising_leaves_the_straight_price() {
    let settlement = date("2025-04-15");
    let curve = act_365_curve(date("2025-01-15"), 0.04, 0.004);
    for convention in [
        BusinessDayConvention::Unadjusted,
        BusinessDayConvention::Preceding,
        BusinessDayConvention::Following,
    ] {
        let maturity = date("2028-01-15");
        let bond = callable(maturity, convention, dec!(100), date("2027-01-15"), 1000.0);
        let option = OASCalculator::default_hull_white(0.01)
            .option_value(&bond, &curve, 0.01, settlement)
            .unwrap();
        assert!(option.abs() < 1e-8, "{convention:?}: {option}");
    }
}

/// Called at 80 on a coupon date, which is certain: the holder has the coupon before it, that
/// day's coupon and 80.
#[test]
fn a_bond_called_on_a_coupon_date_pays_that_coupon() {
    let settlement = date("2025-04-15");
    let call_date = date("2026-01-15");
    let bond = callable(
        date("2035-01-15"),
        BusinessDayConvention::Unadjusted,
        dec!(100),
        call_date,
        80.0,
    );
    let price = OASCalculator::default_hull_white(0.005)
        .price_with_oas(
            &bond,
            &act_365_curve(settlement, 0.04, 0.0),
            0.0,
            settlement,
        )
        .unwrap();
    let discount = |day: Date| (-0.04 * settlement.days_between(&day) as f64 / 365.0).exp();
    let expected = 2.5 * discount(date("2025-07-15")) + 82.5 * discount(call_date);
    assert!(
        (price - expected).abs() < 1e-8,
        "{price} against {expected}"
    );
}

/// At next to no volatility the issuer calls on the day that costs least. The curve's forward
/// rate falls through the 5% coupon in April 2027, between coupon dates, and one case steps
/// its price down between them.
#[test]
fn an_american_call_is_exercised_on_the_cheapest_day() {
    let settlement = date("2025-04-15");
    let (rate, slope) = (0.08, -0.0075);
    let curve = act_365_curve(settlement, rate, slope);
    let maturity = date("2030-01-15");
    for convention in [
        BusinessDayConvention::Unadjusted,
        BusinessDayConvention::Following,
    ] {
        for entries in [
            vec![(date("2026-01-15"), 100.0)],
            vec![(date("2026-01-15"), 103.0), (date("2028-03-01"), 100.0)],
        ] {
            let calls = entries.iter().fold(
                CallSchedule::new(CallType::American),
                |calls, (start, price)| calls.with_entry(CallEntry::new(*start, *price)),
            );
            let bond = bond_with_calls(maturity, convention, dec!(100), calls);
            let discount = |day: Date| {
                let t = settlement.days_between(&day) as f64 / 365.0;
                (-(rate + slope * t) * t).exp()
            };
            let cash = bond.base_bond().cash_flows(settlement);
            let paid_by = |day: Date| -> f64 {
                cash.iter()
                    .filter(|flow| flow.date <= day)
                    .map(|flow| flow.amount.to_f64().unwrap() * discount(flow.date))
                    .sum()
            };
            let called_on = |day: Date| {
                let (_, price) = entries.iter().rfind(|(start, _)| *start <= day).unwrap();
                let accrued = bond.accrued_interest(day).to_f64().unwrap();
                paid_by(day) + (price + accrued) * discount(day)
            };
            let days = entries[0].0.days_between(&maturity);
            let cheapest_call = (0..days)
                .map(|n| entries[0].0.add_days(n))
                .min_by(|a, b| called_on(*a).total_cmp(&called_on(*b)))
                .unwrap();
            let held = paid_by(maturity.add_days(7));
            assert!(called_on(cheapest_call) < held - 0.5);

            // More steps than days, so every day is a layer.
            let price = OASCalculator::new(HullWhite::new(0.03, 1e-7), 2000)
                .price_with_oas(&bond, &curve, 0.0, settlement)
                .unwrap();
            let expected = called_on(cheapest_call);
            assert!(
                (price - expected).abs() < 1e-4,
                "{convention:?} on {cheapest_call}: {price} against {expected}"
            );
        }
    }
}

/// The holder bought every coupon, so a call after one goes ex-dividend pays the same as if it
/// had not.
#[test]
fn an_ex_dividend_period_does_not_change_the_price_of_a_bond_bought_before_it() {
    let settlement = date("2025-04-15");
    let curve = act_365_curve(settlement, 0.04, 0.0);
    let price = |ex_dividend_days| {
        let base = FixedRateBond::builder()
            .cusip_unchecked("CALLABLE")
            .coupon_rate(dec!(0.05))
            .issue_date(date("2025-01-15"))
            .maturity(date("2030-01-15"))
            .us_corporate()
            .ex_dividend_days(ex_dividend_days)
            .build()
            .unwrap();
        let calls = CallSchedule::new(CallType::American)
            .with_entry(CallEntry::new(date("2026-01-15"), 100.0));
        OASCalculator::new(HullWhite::new(0.03, 0.01), 500)
            .price_with_oas(&CallableBond::new(base, calls), &curve, 0.0, settlement)
            .unwrap()
    };
    let (with_period, without) = (price(10), price(0));
    assert!(
        (with_period - without).abs() < 1e-9,
        "{with_period} against {without}"
    );
}

/// A make-whole call costs the issuer about what the bond is worth, so only the par call that
/// follows it counts.
#[test]
fn a_make_whole_bond_is_worth_what_its_par_call_leaves() {
    let settlement = date("2025-04-15");
    let curve = act_365_curve(settlement, 0.04, 0.0);
    let option_value = |calls: CallSchedule| {
        let maturity = date("2035-01-15");
        let bond = bond_with_calls(
            maturity,
            BusinessDayConvention::Unadjusted,
            dec!(100),
            calls,
        );
        OASCalculator::default_hull_white(0.01)
            .option_value(&bond, &curve, 0.0, settlement)
            .unwrap()
    };
    let par_call = CallEntry::new(date("2034-07-15"), 100.0);
    let after_make_whole =
        option_value(CallSchedule::make_whole(25.0).with_entry(par_call.clone()));
    let alone = option_value(CallSchedule::new(CallType::ParCall).with_entry(par_call));
    assert_eq!(after_make_whole, alone);
    assert!(alone > 0.1, "{alone}");
    let never_at_par = option_value(CallSchedule::make_whole(25.0));
    assert!(never_at_par.abs() < 1e-9, "{never_at_par}");
}

/// Maturing on Saturday 15 January 2028 and paid on the Monday.
#[test]
fn the_more_days_a_call_can_be_exercised_the_less_the_bond_is_worth() {
    let settlement = date("2025-04-15");
    let curve = act_365_curve(settlement, 0.04, 0.0);
    let price = |call_type: CallType| {
        let calls =
            CallSchedule::new(call_type).with_entry(CallEntry::new(date("2026-07-15"), 100.0));
        let maturity = date("2028-01-15");
        let bond = bond_with_calls(maturity, BusinessDayConvention::Following, dec!(100), calls);
        OASCalculator::default_hull_white(0.01)
            .price_with_oas(&bond, &curve, 0.0, settlement)
            .unwrap()
    };
    let once = price(CallType::European);
    assert_eq!(price(CallType::Bermudan), once);
    let any_day = price(CallType::American);
    assert_eq!(price(CallType::ParCall), any_day);
    assert!(any_day < once - 0.05, "{any_day} against {once}");
    assert!(any_day > once - 1.0, "{any_day} against {once}");
}

#[test]
fn the_oas_is_the_one_the_price_was_taken_at() {
    let settlement = date("2025-04-15");
    let curve = act_365_curve(settlement, 0.04, 0.0);
    let calculator = OASCalculator::default_hull_white(0.01);
    for (maturity, call_date) in [("2035-01-15", "2030-01-15"), ("2055-01-15", "2035-01-15")] {
        let bond = callable(
            date(maturity),
            BusinessDayConvention::Unadjusted,
            dec!(1000),
            date(call_date),
            100.0,
        );
        let price = calculator
            .price_with_oas(&bond, &curve, 0.007_512_34, settlement)
            .unwrap();
        let price = Decimal::from_f64(price).unwrap();
        let oas = calculator
            .calculate(&bond, price, &curve, settlement)
            .unwrap();
        assert_eq!(oas.as_bps(), dec!(75.1234), "{maturity}");
    }
}

/// The tree's price kinks wherever exercise moves from one node to the next, a few tens of basis
/// points apart, so a convexity taken over less is noise.
#[test]
fn an_effective_convexity_is_the_one_a_finer_tree_gives() {
    let settlement = date("2025-04-15");
    let curve = act_365_curve(settlement, 0.04, 0.0);
    for (maturity, call_date, style) in [
        ("2030-01-15", "2026-03-01", CallType::American),
        ("2035-01-15", "2028-01-15", CallType::American),
        ("2035-01-15", "2028-01-15", CallType::European),
        ("2055-01-15", "2030-01-15", CallType::American),
    ] {
        let calls = CallSchedule::new(style).with_entry(CallEntry::new(date(call_date), 100.0));
        let bond = bond_with_calls(
            date(maturity),
            BusinessDayConvention::Unadjusted,
            dec!(100),
            calls,
        );
        let convexity = |steps: usize| {
            OASCalculator::new(HullWhite::new(0.03, 0.01), steps)
                .effective_convexity(&bond, &curve, 0.005, settlement)
                .unwrap()
        };
        let (at_200, at_1000) = (convexity(200), convexity(1000));
        assert!(
            (at_200 / at_1000 - 1.0).abs() < 0.15,
            "{maturity} {style:?}: {at_200} against {at_1000}"
        );
    }
}

#[test]
fn a_price_and_its_risk_at_an_oas_are_the_same_whatever_the_face() {
    let settlement = date("2025-04-15");
    let curve = act_365_curve(settlement, 0.04, 0.0);
    let mark = Mark::Spread {
        value: Spread::new(dec!(75), SpreadType::OAS),
        benchmark: "USD.SOFR".into(),
    };
    let quotes = |face: Decimal| {
        let bond = ten_year(face);
        let frequency = Frequency::SemiAnnual;
        let price = price_callable_from_mark(
            &bond,
            settlement,
            &mark,
            Some(&curve),
            frequency,
            Some(0.01),
        )
        .unwrap();
        let risk = compute_callable_position_risk(
            &bond,
            settlement,
            &mark,
            dec!(1_000_000),
            &curve,
            "USD.SOFR",
            None,
            None,
            None,
            0.01,
        )
        .unwrap();
        let mut quotes = vec![
            price.clean_price_per_100,
            price.accrued_per_100,
            price.ytm_decimal,
            risk.clean_price_per_100,
            risk.modified_duration_years,
            risk.macaulay_duration_years,
            risk.dv01,
        ];
        quotes.extend(risk.key_rate_buckets.iter().map(|b| b.partial_dv01));
        quotes
    };
    let per_100 = quotes(dec!(100));
    assert!(per_100[0] > 95.0 && per_100[0] < 100.0, "{per_100:?}");
    for (at_100, at_1000) in per_100.iter().zip(quotes(dec!(1000))) {
        assert!(
            (at_1000 - at_100).abs() < 1e-5,
            "{at_1000} against {at_100}"
        );
    }
}

#[test]
fn the_same_discount_factors_give_the_same_price_whatever_the_curves_day_count() {
    let settlement = date("2025-04-15");
    let bond = ten_year(dec!(100));
    let price = |day_count: DayCountConvention| {
        let curve = linear_zero_curve(date("2025-01-15"), day_count, 0.04, 0.002);
        OASCalculator::default_hull_white(0.01)
            .price_with_oas(&bond, &curve, 0.01, settlement)
            .unwrap()
    };
    let difference = price(DayCountConvention::Act360) - price(DayCountConvention::Act365Fixed);
    assert!(difference.abs() < 1e-9, "{difference}");
}

#[test]
fn a_curve_dated_after_settlement_is_refused() {
    let settlement = date("2025-04-15");
    let bond = ten_year(dec!(100));
    let calculator = OASCalculator::default_hull_white(0.01);
    let later = act_365_curve(settlement.add_days(1), 0.04, 0.0);
    for result in [
        calculator.price_with_oas(&bond, &later, 0.0, settlement),
        calculator.option_value(&bond, &later, 0.0, settlement),
    ] {
        let error = result.unwrap_err();
        assert!(matches!(error, AnalyticsError::CurveError(_)), "{error}");
    }
}
