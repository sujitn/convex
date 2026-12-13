//! The current and simple yields of the YAS analysis against the independent reference
//! `tests/scripts/yas_yield_reference.py`, and its Z-spread against the library's.
use convex_analytics::spreads::ZSpreadCalculator;
use convex_analytics::yas::{YASCalculator, YASResult};
use convex_analytics::{AnalyticsError, AnalyticsResult};
use convex_bonds::instruments::{
    FixedRateBond, SinkingFundBond, SinkingFundPayment, SinkingFundSchedule,
};
use convex_bonds::traits::{Bond, FixedCouponBond};
use convex_bonds::types::CalendarId;
use convex_core::calendars::BusinessDayConvention;
use convex_core::daycounts::DayCountConvention;
use convex_core::types::{Date, Frequency};
use convex_curves::{curves::ZeroCurveBuilder, ZeroCurve};
use rust_decimal::{prelude::ToPrimitive, Decimal};
use rust_decimal_macros::dec;
use serde_json::Value;
use std::str::FromStr;

/// The reference's yields are written to 15 decimal places of a percent.
const HALF_A_WRITTEN_UNIT: Decimal = dec!(0.0000000000000005);

fn reference() -> Value {
    serde_json::from_str(include_str!("fixtures/yas-yields.json")).unwrap()
}

fn text<'a>(row: &'a Value, key: &str) -> &'a str {
    row[key].as_str().unwrap()
}

fn date(text: &str) -> Date {
    Date::parse(text).unwrap()
}

fn decimal(row: &Value, key: &str) -> Decimal {
    Decimal::from_str(text(row, key)).unwrap()
}

fn case<'a>(pack: &'a Value, id: &str) -> &'a Value {
    let cases = pack["cases"].as_array().unwrap();
    cases.iter().find(|case| text(case, "id") == id).unwrap()
}

/// The reference's bullet, of `face`, on the terms `case` varies.
fn bullet(pack: &Value, case: &Value, face: Decimal) -> FixedRateBond {
    let day_count = match text(case, "day_count") {
        "30/360 US" => DayCountConvention::Thirty360US,
        "ACT/365F" => DayCountConvention::Act365Fixed,
        other => panic!("{other}"),
    };
    let mut builder = FixedRateBond::builder()
        .cusip_unchecked("YAS-YIELDS")
        .coupon_rate(decimal(pack, "coupon_rate"))
        .frequency(Frequency::SemiAnnual)
        .issue_date(date(text(pack, "issue_date")))
        .maturity(date(text(pack, "maturity_date")))
        .day_count(day_count)
        .calendar(CalendarId::weekend_only())
        .business_day_convention(
            serde_json::from_value(case["business_day_convention"].clone()).unwrap(),
        )
        .face_value(face);
    if case["is_ex_dividend"].as_bool().unwrap() {
        builder = builder.ex_dividend_days(7);
    }
    builder.build().unwrap()
}

fn sinking_fund(pack: &Value, case: &Value, face: Decimal) -> SinkingFundBond {
    let sinks = pack["sinks"].as_array().unwrap();
    let schedule = sinks
        .iter()
        .fold(SinkingFundSchedule::new(), |schedule, sink| {
            schedule.with_payment(SinkingFundPayment::new(
                date(text(sink, "date")),
                decimal(sink, "face").to_f64().unwrap(),
            ))
        });
    SinkingFundBond::new(bullet(pack, case, face), schedule).unwrap()
}

fn bond(pack: &Value, case: &Value, face: Decimal) -> Box<dyn FixedCouponBond> {
    if case["is_sinking_fund"].as_bool().unwrap() {
        Box::new(sinking_fund(pack, case, face))
    } else {
        Box::new(bullet(pack, case, face))
    }
}

/// Flat at 4%, so the forward discount factors from settlement do not depend on its date.
fn curve(reference_date: Date) -> ZeroCurve {
    (1..=10)
        .fold(
            ZeroCurveBuilder::new().reference_date(reference_date),
            |curve, year| curve.add_rate(reference_date.add_years(year).unwrap(), dec!(0.04)),
        )
        .build()
        .unwrap()
}

fn analyze(
    bond: &dyn FixedCouponBond,
    curve_date: Date,
    settlement: Date,
    clean_price: Decimal,
) -> AnalyticsResult<YASResult> {
    YASCalculator::new(&curve(curve_date)).analyze(bond, settlement.into(), clean_price)
}

#[test]
fn both_yields_are_the_references_whatever_the_face() {
    let pack = reference();
    let cases = pack["cases"].as_array().unwrap();
    assert_eq!(cases.len(), 12);
    for case in cases {
        let settlement = date(text(case, "settlement"));
        for face in [dec!(100), dec!(1000000)] {
            let bond = bond(&pack, case, face);
            assert_eq!(
                bond.unpaid_principal(settlement),
                decimal(case, "unpaid_face") * face / dec!(100)
            );
            let result =
                analyze(&*bond, settlement, settlement, decimal(case, "clean_price")).unwrap();
            for (actual, key) in [
                (result.current_yield, "current_yield_pct"),
                (result.simple_yield, "simple_yield_pct"),
            ] {
                let expected = decimal(case, key);
                assert!(
                    (actual - expected).abs() <= HALF_A_WRITTEN_UNIT,
                    "{} {key} of {face}: {actual} against {expected}",
                    text(case, "id")
                );
            }
        }
    }
}

/// Over the first sink, due on Sunday 15 June 2025, and the second, on a Monday.
#[test]
fn a_sinking_fund_bond_at_par_yields_its_coupon_on_any_settlement() {
    let pack = reference();
    for convention in [
        BusinessDayConvention::Unadjusted,
        BusinessDayConvention::Preceding,
        BusinessDayConvention::Following,
    ] {
        let mut terms = case(&pack, "sinker-partly-repaid").clone();
        terms["business_day_convention"] = serde_json::to_value(convention).unwrap();
        let bond = sinking_fund(&pack, &terms, dec!(100));
        for around in ["2025-06-15", "2026-06-15"] {
            for day in -5..=5 {
                let settlement = date(around).add_days(day);
                let par = bond.unpaid_principal(settlement);
                let result = analyze(&bond, settlement, settlement, par).unwrap();
                assert_eq!(result.current_yield, dec!(6), "{convention:?} {settlement}");
                assert_eq!(result.simple_yield, dec!(6), "{convention:?} {settlement}");
            }
        }
    }
}

/// Settling on 15 August 2026, with a sink due a month later and a coupon in December.
#[test]
fn accrued_days_run_from_the_last_coupon_when_a_sink_is_paid_first() {
    let pack = reference();
    let base = bullet(&pack, case(&pack, "bullet-on-act-365"), dec!(100));
    let sink = SinkingFundPayment::new(date("2026-09-15"), 20.0);
    let bond = SinkingFundBond::new(base, SinkingFundSchedule::new().with_payment(sink)).unwrap();
    let settlement = date("2026-08-15");
    let result = analyze(&bond, settlement, settlement, dec!(95)).unwrap();
    assert_eq!(result.invoice.accrued_days, 61);
}

#[test]
fn the_z_spread_is_the_librarys_from_settlement_whatever_the_face() {
    let pack = reference();
    for id in ["bullet-at-a-discount", "sinker-partly-repaid"] {
        let case = case(&pack, id);
        let settlement = date(text(case, "settlement"));
        let clean_price = decimal(case, "clean_price");
        let bond_of_100 = bond(&pack, case, dec!(100));
        let expected = ZSpreadCalculator::new(&curve(settlement))
            .calculate(
                &*bond_of_100,
                clean_price + bond_of_100.accrued_interest(settlement),
                settlement,
            )
            .unwrap();
        for face in [dec!(100), dec!(120), dec!(1000)] {
            for curve_date in [settlement, date("2026-06-15")] {
                let bond = bond(&pack, case, face);
                let result = analyze(&*bond, curve_date, settlement, clean_price).unwrap();
                assert_eq!(
                    result.z_spread, expected,
                    "{id} of {face}, curve {curve_date}"
                );
            }
        }
    }
}

/// The bullet matures on Saturday 15 June 2030. Paid on the Friday, it has nothing left to pay
/// a buyer settling that day.
#[test]
fn a_bond_settling_once_it_is_paid_is_refused() {
    let pack = reference();
    let mut terms = case(&pack, "bullet-at-a-discount").clone();
    terms["business_day_convention"] = "Preceding".into();
    let bond = bullet(&pack, &terms, dec!(100));
    let friday = date("2030-06-14");
    assert_eq!(
        bond.average_life(friday).unwrap().years(),
        dec!(1) / dec!(365)
    );
    let contract = bond.contract_terms().unwrap().build().unwrap();
    assert!(contract.average_life(friday).is_err());
    assert!(analyze(&bond, friday, friday, dec!(100)).is_err());
}

#[test]
fn a_curve_dated_after_settlement_is_refused() {
    let pack = reference();
    let case = case(&pack, "bullet-at-a-discount");
    let settlement = date(text(case, "settlement"));
    let bond = bullet(&pack, case, dec!(100));
    let error = analyze(&bond, settlement.add_days(1), settlement, dec!(95)).unwrap_err();
    assert!(matches!(error, AnalyticsError::CurveError(_)), "{error}");
}
