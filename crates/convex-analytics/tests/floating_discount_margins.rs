//! Discount margins to maturity and to a call, on curves where the answer is known.
use std::sync::Arc;

use convex_analytics::spreads::{simple_margin, DiscountMarginCalculator};
use convex_analytics::AnalyticsError;
use convex_bonds::instruments::{CallableFloatingRateNote, FloatingRateNote};
use convex_bonds::types::{CallEntry, CallSchedule, CallType, RateIndex};
use convex_core::daycounts::DayCountConvention;
use convex_core::types::{Compounding, Date};
use convex_curves::curves::ForwardCurve;
use convex_curves::{DiscreteCurve, InterpolationMethod, RateCurve, RateCurveDyn, ValueType};
use rust_decimal::prelude::ToPrimitive;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;

const SETTLEMENT: &str = "2026-06-15";

fn date(text: &str) -> Date {
    Date::parse(text).unwrap()
}

/// 4% continuous on years of 365 days, held on tenors of `day_count`.
fn flat_curve(reference_date: Date, day_count: DayCountConvention) -> Arc<dyn RateCurveDyn> {
    let rate = 0.04 * f64::from(day_count.nominal_days_per_year()) / 365.0;
    let zero_rates = ValueType::ZeroRate {
        compounding: Compounding::Continuous,
        day_count,
    };
    Arc::new(RateCurve::new(
        DiscreteCurve::new(
            reference_date,
            vec![0.25, 30.0],
            vec![rate, rate],
            zero_rates,
            InterpolationMethod::Linear,
        )
        .unwrap(),
    ))
}

/// A quarterly note whose coupon period starts on the settlement date.
fn note(spread_bps: i32, face: Decimal) -> FloatingRateNote {
    FloatingRateNote::builder()
        .cusip_unchecked("FLOATER")
        .index(RateIndex::Sofr)
        .spread_bps(spread_bps)
        .face_value(face)
        .issue_date(date("2025-06-15"))
        .maturity(date("2030-06-15"))
        .corporate_sofr()
        .build()
        .unwrap()
}

fn margin_to_call(
    curve: &Arc<dyn RateCurveDyn>,
    note: &FloatingRateNote,
    dirty_price: Decimal,
    call_date: &str,
) -> f64 {
    let forward = ForwardCurve::from_months(curve.clone(), 3);
    let margin = DiscountMarginCalculator::new(&forward, curve.as_ref())
        .calculate_to_workout(note, dirty_price, date(SETTLEMENT), date(call_date), 100.0)
        .unwrap();
    margin.as_bps().to_f64().unwrap()
}

/// A note paying the index alone is worth par on a reset date, whenever it is repaid. Inside a
/// period it is paid the period's rate for the days run, simple interest that is about a tenth
/// of a cent from the curve's growth over them.
#[test]
fn a_flat_note_at_par_has_no_margin_to_any_workout() {
    let curve = flat_curve(date(SETTLEMENT), DayCountConvention::Act365Fixed);
    for workout in [
        "2026-07-30", // inside the first period
        "2027-06-15",
        "2027-08-01",
        "2028-11-03",
        "2030-06-15",
    ] {
        let margin = margin_to_call(&curve, &note(0, dec!(100)), dec!(100), workout);
        let years = date(SETTLEMENT).days_between(&date(workout)) as f64 / 365.0;
        let price_difference = margin / 100.0 * years;
        assert!(price_difference.abs() < 0.0015, "{margin} bp to {workout}");
    }
}

#[test]
fn the_margin_is_the_same_whatever_the_curves_day_count_and_date_and_the_notes_face() {
    let expected = margin_to_call(
        &flat_curve(date(SETTLEMENT), DayCountConvention::Act365Fixed),
        &note(50, dec!(100)),
        dec!(99),
        "2028-11-03",
    );
    assert!(expected > 50.0 && expected < 150.0, "{expected}");
    for (reference_date, day_count, face) in [
        (SETTLEMENT, DayCountConvention::Act360, dec!(100)),
        ("2026-01-15", DayCountConvention::Act365Fixed, dec!(100)),
        (SETTLEMENT, DayCountConvention::Act365Fixed, dec!(1000)),
    ] {
        let curve = flat_curve(date(reference_date), day_count);
        let margin = margin_to_call(&curve, &note(50, face), dec!(99), "2028-11-03");
        assert!(
            (margin - expected).abs() < 1e-5,
            "{reference_date} {day_count:?} {face}: {margin} against {expected}"
        );
    }
    let simple = |face| simple_margin(&note(50, face), dec!(99), dec!(0.04), date(SETTLEMENT));
    assert_eq!(simple(dec!(1000)), simple(dec!(100)));
}

#[test]
fn a_curve_dated_after_settlement_is_refused() {
    let settlement = date(SETTLEMENT);
    let current = flat_curve(settlement, DayCountConvention::Act365Fixed);
    let later = flat_curve(settlement.add_days(1), DayCountConvention::Act365Fixed);
    for (projection, discount) in [(&later, &current), (&current, &later)] {
        let forward = ForwardCurve::from_months(projection.clone(), 3);
        let calculator = DiscountMarginCalculator::new(&forward, discount.as_ref());
        for error in [
            calculator
                .calculate(&note(50, dec!(100)), dec!(99), settlement)
                .unwrap_err(),
            calculator
                .price_with_dm(&note(50, dec!(100)), 0.0, settlement)
                .unwrap_err(),
        ] {
            assert!(matches!(error, AnalyticsError::CurveError(_)), "{error}");
        }
    }
}

/// A premium lost within days is a margin far below the usual range, and it is the worst.
#[test]
fn a_premium_is_worst_at_a_call_days_away() {
    let settlement = date(SETTLEMENT);
    let curve = flat_curve(settlement, DayCountConvention::Act365Fixed);
    let forward = ForwardCurve::from_months(curve.clone(), 3);
    let calculator = DiscountMarginCalculator::new(&forward, curve.as_ref());
    let calls =
        CallSchedule::new(CallType::American).with_entry(CallEntry::new(date("2026-06-18"), 100.0));
    let callable = CallableFloatingRateNote::new(note(50, dec!(100)), calls);
    let (margin, workout_date) = calculator
        .discount_margin_to_worst(&callable, dec!(101), settlement)
        .unwrap();
    assert_eq!(workout_date, date("2026-06-18"));
    // Three days' coupon at about 4.5% against a point lost.
    let three_days = 3.0 / 365.0;
    let expected = -(101.0_f64 / (100.0 + 0.5 * 3.0 / 360.0)).ln() / three_days * 10_000.0;
    let margin = margin.as_bps().to_f64().unwrap();
    assert!(
        (margin - expected).abs() < 2.0,
        "{margin} against {expected}"
    );
}
