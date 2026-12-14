//! The OAS calculator's prices against the closed form of
//! `tests/scripts/callable_bond_reference.py`, and where no reference is needed.
use convex_analytics::pricing::price_callable_from_mark;
use convex_analytics::risk::compute_callable_position_risk;
use convex_analytics::spreads::OASCalculator;
use convex_analytics::AnalyticsError;
use convex_bonds::instruments::{CallableBond, FixedRateBond};
use convex_bonds::options::HullWhite;
use convex_bonds::traits::Bond;
use convex_bonds::types::{CalendarId, CallEntry, CallSchedule, CallType};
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
    let base = FixedRateBond::builder()
        .cusip_unchecked("CALLABLE")
        .coupon_rate(dec!(0.05))
        .issue_date(date("2025-01-15"))
        .maturity(maturity)
        .us_corporate()
        .calendar(CalendarId::weekend_only())
        .business_day_convention(convention)
        .face_value(face)
        .build()
        .unwrap();
    CallableBond::new(base, calls)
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
fn a_bond_callable_once_is_at_its_closed_form_price_whatever_the_face() {
    let reference = reference();
    let model = || {
        HullWhite::new(
            number(&reference, "mean_reversion"),
            number(&reference, "volatility"),
        )
    };
    let cases = reference["cases"].as_array().unwrap();
    assert_eq!(cases.len(), 9);
    for case in cases {
        let field = |key: &str| date(case[key].as_str().unwrap());
        let settlement = field("settlement");
        let curve = act_365_curve(
            field("curve_date"),
            number(case, "rate"),
            number(case, "slope"),
        );
        let oas = number(case, "oas_bps") / 10_000.0;
        for face in [dec!(100), dec!(1000)] {
            let bond = callable(
                field("maturity"),
                BusinessDayConvention::Unadjusted,
                face,
                field("call_date"),
                number(case, "call_price"),
            );
            let years = settlement.days_between(&field("maturity")) as f64 / 365.0;
            for steps in [200, 1000] {
                // The tree's error falls with the length of its steps.
                let tolerance = 0.3 * years / steps as f64;
                let calculator = OASCalculator::new(model(), steps);
                let price = calculator
                    .price_with_oas(&bond, &curve, oas, settlement)
                    .unwrap();
                let option = calculator
                    .option_value(&bond, &curve, oas, settlement)
                    .unwrap();
                let id = &case["id"];
                let error = price - number(case, "callable_price");
                assert!(error.abs() < tolerance, "{id} {face} {steps}: {error}");
                let straight = price + option;
                assert!(
                    (straight - number(case, "straight_price")).abs() < 1e-8,
                    "{id} {face} straight: {straight}"
                );
            }
        }
    }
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
            .price_with_oas(&bond, &curve, 0.0075, settlement)
            .unwrap();
        let price = Decimal::from_f64(price).unwrap();
        let oas = calculator
            .calculate(&bond, price, &curve, settlement)
            .unwrap();
        assert_eq!(oas.as_bps(), dec!(75), "{maturity}");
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
