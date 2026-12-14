//! Make-whole call prices against `tests/scripts/make_whole_reference.py`, which works them out
//! from the terms of a prospectus.
use convex_bonds::instruments::{CallableBond, FixedRateBond, FixedRateBondBuilder};
use convex_bonds::traits::Bond;
use convex_bonds::types::{CallEntry, CallSchedule, CallType};
use convex_core::types::{Date, Frequency};
use rust_decimal::prelude::ToPrimitive;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use serde_json::Value;

fn reference() -> Value {
    serde_json::from_str(include_str!("fixtures/make-whole-prices.json")).unwrap()
}

fn date(text: &str) -> Date {
    Date::parse(text).unwrap()
}

fn text<'a>(row: &'a Value, key: &str) -> &'a str {
    row[key].as_str().unwrap()
}

fn number(row: &Value, key: &str) -> f64 {
    text(row, key).parse().unwrap()
}

fn make_whole_bond(terms: &Value, face: Decimal) -> CallableBond {
    let base = FixedRateBond::builder()
        .cusip_unchecked("MAKEWHOLE")
        .coupon_rate(text(terms, "coupon").parse::<Decimal>().unwrap() / dec!(100))
        .issue_date(date(text(terms, "issued")))
        .maturity(date(text(terms, "maturity")))
        .us_corporate()
        .face_value(face)
        .build()
        .unwrap();
    let mut calls = CallSchedule::make_whole(terms["spread_bps"].as_f64().unwrap());
    if let Some(first_call) = terms["first_call"].as_str() {
        calls = calls.with_entry(CallEntry::new(
            date(first_call),
            number(terms, "first_call_price"),
        ));
    }
    CallableBond::new(base, calls)
}

fn price(bond: &CallableBond, call_date: Date, treasury_rate: f64) -> f64 {
    bond.make_whole_call_price(call_date, treasury_rate)
        .unwrap()
        .to_f64()
        .unwrap()
}

#[test]
fn a_make_whole_price_is_the_prospectus_price_whatever_the_face() {
    let reference = reference();
    let cases = reference["cases"].as_array().unwrap();
    assert_eq!(cases.len(), 17);
    for case in cases {
        for face in [dec!(100), dec!(1000)] {
            let bond = make_whole_bond(&reference["bonds"][text(case, "bond")], face);
            let price = price(
                &bond,
                date(text(case, "call_date")),
                number(case, "treasury_rate"),
            );
            let expected = number(case, "price");
            assert!((price - expected).abs() < 1e-9, "{case}: {price}");
        }
    }
}

#[test]
fn a_first_call_at_maturity_is_no_call() {
    let reference = reference();
    let terms = &reference["bonds"]["no-par-call"];
    let with_call = |start| {
        let calls = CallSchedule::make_whole(25.0).with_entry(CallEntry::new(start, 100.0));
        CallableBond::new(make_whole_bond(terms, dec!(100)).base_bond().clone(), calls)
    };
    let maturity = date(text(terms, "maturity"));
    let call_date = date("2026-01-15");
    let no_call = price(&make_whole_bond(terms, dec!(100)), call_date, 0.03);
    assert_eq!(price(&with_call(maturity), call_date, 0.03), no_call);
    let two_years_early = price(&with_call(maturity.add_days(-730)), call_date, 0.03);
    assert!(two_years_early < no_call - 1.0, "{two_years_early}");
}

#[test]
fn a_make_whole_price_is_refused_where_the_issuer_has_no_such_call() {
    let reference = reference();
    let bond = make_whole_bond(&reference["bonds"]["ford-2028"], dec!(100));
    let maturity = bond.maturity().unwrap();
    assert!(bond.make_whole_call_price(maturity, 0.04).is_err());
    let call_date = date("2026-06-15");
    for rate in [f64::NAN, f64::INFINITY, -3.0] {
        assert!(bond.make_whole_call_price(call_date, rate).is_err());
    }
    let with_calls = |calls| CallableBond::new(bond.base_bond().clone(), calls);
    let par_call = CallEntry::new(date("2028-10-07"), 100.0);
    for calls in [
        // No make-whole spread.
        CallSchedule::new(CallType::ParCall).with_entry(par_call.clone()),
        // Protected from every call.
        CallSchedule::make_whole(35.0)
            .with_entry(par_call)
            .with_protection(date("2027-01-01")),
        // Its scheduled calls have ended.
        CallSchedule::make_whole(35.0).with_entry(
            CallEntry::new(date("2025-01-07"), 100.0).with_end_date(date("2026-01-07")),
        ),
    ] {
        assert!(with_calls(calls)
            .make_whole_call_price(call_date, 0.04)
            .is_err());
    }
}

fn five_percent_bond() -> FixedRateBondBuilder {
    FixedRateBond::builder()
        .cusip_unchecked("MAKEWHOLE")
        .coupon_percent(5.0)
        .issue_date(date("2025-01-15"))
        .maturity(date("2035-01-15"))
        .us_corporate()
}

fn price_at_25_bp(bond: FixedRateBondBuilder, call_date: &str, treasury_rate: f64) -> f64 {
    let bond = CallableBond::new(bond.build().unwrap(), CallSchedule::make_whole(25.0));
    price(&bond, date(call_date), treasury_rate)
}

/// At its own coupon rate a bond is worth 100 on a coupon date, so the floor does not hide a wrong
/// discount time here.
#[test]
fn a_bond_discounted_at_its_coupon_is_made_whole_at_par_in_any_coupon_day_count() {
    use convex_core::daycounts::DayCountConvention::{ActActIcma, Thirty360E, Thirty360US};
    for day_count in [ActActIcma, Thirty360E, Thirty360US] {
        for frequency in [Frequency::Annual, Frequency::SemiAnnual] {
            let bond = five_percent_bond()
                .day_count(day_count)
                .frequency(frequency);
            let price = price_at_25_bp(bond, "2026-01-15", 0.0475);
            assert!(
                (price - 100.0).abs() < 1e-9,
                "{day_count:?} {frequency:?}: {price}"
            );
        }
    }
}

/// The 31st is 16 days of 30/360 after the 15th, which leaves 164 of the 180 to the next coupon.
#[test]
fn a_month_end_is_discounted_over_the_days_that_have_not_accrued() {
    let coupons = |n: i32| 1.01625_f64.powf(-164.0 / 180.0 - f64::from(n));
    let value = (0..18).map(|n| 2.5 * coupons(n)).sum::<f64>() + 100.0 * coupons(17);
    let expected = value - 5.0 * 16.0 / 360.0;
    let price = price_at_25_bp(five_percent_bond(), "2026-01-31", 0.03);
    assert!((price - expected).abs() < 1e-9, "{price} {expected}");
}

/// The seller is paid a coupon gone ex-dividend, so neither the payments nor the accrued
/// interest count it. Only its few days' discount is lost.
#[test]
fn a_make_whole_price_hardly_moves_when_a_coupon_goes_ex_dividend() {
    let price = |days| {
        price_at_25_bp(
            five_percent_bond().ex_dividend_days(days),
            "2026-07-10",
            0.03,
        )
    };
    let (ex_dividend, with_coupon) = (price(7), price(0));
    assert!(
        (ex_dividend - with_coupon).abs() < 0.002,
        "{ex_dividend} against {with_coupon}"
    );
}

/// The coupons of 15 January and 15 July 2028 fall on Saturdays, and are paid on the Tuesday after
/// a holiday and on the Monday. The call on 16 January and the par call on 16 July fall before
/// those payments.
#[test]
fn a_weekend_or_holiday_that_delays_a_coupon_does_not_move_a_make_whole_price() {
    use convex_core::calendars::BusinessDayConvention::{Following, Unadjusted};
    let par_call = CallEntry::new(date("2028-07-16"), 100.0);
    for calls in [
        CallSchedule::make_whole(25.0),
        CallSchedule::make_whole(25.0).with_entry(par_call),
    ] {
        for call_date in ["2026-01-15", "2028-01-14", "2028-01-15", "2028-01-16"] {
            let price_under = |convention| {
                let base = five_percent_bond().business_day_convention(convention);
                let bond = CallableBond::new(base.build().unwrap(), calls.clone());
                price(&bond, date(call_date), 0.02)
            };
            let (delayed, on_time) = (price_under(Following), price_under(Unadjusted));
            assert!(
                (delayed - on_time).abs() < 1e-9,
                "{call_date}: {delayed} against {on_time}"
            );
        }
    }
}
