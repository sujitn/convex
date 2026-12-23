//! What the yield-yield references state alike: a fixed bullet, its dated swap's fixed leg and a
//! spread to a published unit.
use convex_analytics::spreads::{DatedSwapRate, FixedLegPeriod};
use convex_bonds::instruments::FixedRateBond;
use convex_bonds::traits::Bond;
use convex_bonds::types::CalendarId;
use convex_core::calendars::BusinessDayConvention;
use convex_core::daycounts::DayCountConvention;
use convex_core::types::{Currency, Date, Frequency, Price, Spread, SpreadType};
use rust_decimal::{prelude::ToPrimitive, Decimal};
use rust_decimal_macros::dec;
use serde_json::Value;

/// A spread is published to 0.0001 bp, so it is within half of that of the reference.
const HALF_A_PUBLISHED_UNIT: Decimal = dec!(0.00005000001);

fn text<'a>(row: &'a Value, key: &str) -> &'a str {
    row[key].as_str().unwrap()
}

fn date(text: &str) -> Date {
    Date::parse(text).unwrap()
}

fn day_count(name: &str) -> DayCountConvention {
    match name {
        "30/360 US" => DayCountConvention::Thirty360US,
        "30E/360" => DayCountConvention::Thirty360E,
        "ACT/360" => DayCountConvention::Act360,
        "ACT/365F" => DayCountConvention::Act365Fixed,
        "ACT/ACT ICMA" => DayCountConvention::ActActIcma,
        other => panic!("{other}"),
    }
}

fn frequency(periods: u64) -> Frequency {
    match periods {
        1 => Frequency::Annual,
        2 => Frequency::SemiAnnual,
        other => panic!("{other}"),
    }
}

/// A bond of the reference's terms in `currency`, paying on its unadjusted coupon dates as
/// theirs do.
pub fn bond(terms: &Value, coupon_rate: &str, currency: Currency) -> FixedRateBond {
    FixedRateBond::builder()
        .cusip_unchecked("YIELDYIELD")
        .coupon_rate(coupon_rate.parse().unwrap())
        .issue_date(date(text(terms, "issue_date")))
        .maturity(date(text(terms, "maturity_date")))
        .us_corporate()
        .currency(currency)
        .frequency(frequency(terms["frequency"].as_u64().unwrap()))
        .day_count(day_count(text(terms, "day_count")))
        .calendar(CalendarId::weekend_only())
        .business_day_convention(BusinessDayConvention::Unadjusted)
        .build()
        .unwrap()
}

pub fn clean_price(bond: &FixedRateBond, per_100: &str) -> Price {
    Price::new(per_100.parse().unwrap(), bond.currency())
}

/// The reference's own dated swap: its par rate on its fixed leg's adjusted `ends`.
pub fn dated_swap(
    start: Date,
    par_rate: f64,
    fixed_day_count: &str,
    ends: &[Value],
) -> DatedSwapRate {
    let fixed_day_count = day_count(fixed_day_count).to_day_count();
    let mut from = start;
    let periods = ends
        .iter()
        .map(|end| {
            let end = date(end.as_str().unwrap());
            let period = FixedLegPeriod {
                accrual_end: end,
                year_fraction: fixed_day_count.year_fraction(from, end).to_f64().unwrap(),
            };
            from = end;
            period
        })
        .collect();
    DatedSwapRate::new(start, par_rate, periods).unwrap()
}

/// `spread` is of `spread_type`, and the reference's `spread_bp` to a published unit.
pub fn assert_spread(case: &Value, spread: Spread, spread_type: SpreadType) {
    assert_eq!(spread.spread_type(), spread_type);
    let expected: Decimal = text(case, "spread_bp").parse().unwrap();
    assert!(
        (spread.as_bps() - expected).abs() <= HALF_A_PUBLISHED_UNIT,
        "{}: {} bp, reference {expected} bp",
        text(case, "id"),
        spread.as_bps()
    );
}
