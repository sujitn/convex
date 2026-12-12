//! Par and proceeds asset swap spreads against the independent reference
//! `tests/scripts/asset_swap_reference.py`, and their prices.
use convex_analytics::spreads::{ParParAssetSwap, ProceedsAssetSwap};
use convex_analytics::AnalyticsResult;
use convex_bonds::instruments::{
    FixedRateBond, SinkingFundBond, SinkingFundPayment, SinkingFundSchedule,
};
use convex_bonds::traits::{Bond, FixedCouponBond};
use convex_bonds::types::CalendarId;
use convex_core::calendars::BusinessDayConvention;
use convex_core::daycounts::DayCountConvention;
use convex_core::types::{Currency, Date, Price, Spread, SpreadType};
use convex_curves::curves::DiscountCurveBuilder;
use convex_curves::{RateCurveDyn, ZeroCurve};
use rust_decimal::{prelude::ToPrimitive, Decimal};
use rust_decimal_macros::dec;
use serde_json::Value;
use std::str::FromStr;

/// A spread is published to 0.0001 bp, so it is within half of that of the reference.
const HALF_A_PUBLISHED_UNIT: Decimal = dec!(0.00005000001);

fn reference() -> Value {
    serde_json::from_str(include_str!("fixtures/asset-swap-spreads.json")).unwrap()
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

fn swap_curve(pack: &Value) -> ZeroCurve {
    let rate = decimal(&pack["curve"], "continuous_rate").to_f64().unwrap();
    (1..=10)
        .fold(
            DiscountCurveBuilder::new(date(text(&pack["curve"], "reference_date")))
                .add_pillar(0.0, 1.0),
            |curve, year| curve.add_pillar(f64::from(year), (-rate * f64::from(year)).exp()),
        )
        .build()
        .unwrap()
}

fn bullet(pack: &Value, case: &Value, face: Decimal) -> FixedRateBond {
    let day_count = match text(case, "day_count") {
        "30/360 US" => DayCountConvention::Thirty360US,
        "ACT/360" => DayCountConvention::Act360,
        "ACT/ACT ICMA" => DayCountConvention::ActActIcma,
        other => panic!("{other}"),
    };
    let bond = FixedRateBond::builder()
        .cusip_unchecked("ASSETSWAP")
        .coupon_rate(decimal(case, "coupon_rate"))
        .issue_date(date(text(pack, "issue_date")))
        .maturity(date(text(pack, "maturity_date")))
        .us_corporate()
        .day_count(day_count)
        .calendar(CalendarId::weekend_only())
        .business_day_convention(if case["is_paid_on_weekdays"].as_bool().unwrap() {
            BusinessDayConvention::Following
        } else {
            BusinessDayConvention::Unadjusted
        })
        .face_value(face)
        .redemption_value(decimal(case, "redemption") * face / Decimal::ONE_HUNDRED);
    if case["is_ex_dividend"].as_bool().unwrap() {
        bond.ex_dividend_days(7).build().unwrap()
    } else {
        bond.build().unwrap()
    }
}

fn sinks(case: &Value) -> SinkingFundSchedule {
    case["sinks"]
        .as_array()
        .unwrap()
        .iter()
        .fold(SinkingFundSchedule::new(), |schedule, sink| {
            schedule.with_payment(SinkingFundPayment::with_price(
                date(text(sink, "date")),
                decimal(sink, "face").to_f64().unwrap(),
                decimal(sink, "price").to_f64().unwrap(),
            ))
        })
}

fn spreads<B: Bond + FixedCouponBond>(
    bond: &B,
    curve: &dyn RateCurveDyn,
    clean_price: Decimal,
    settlement: Date,
) -> AnalyticsResult<(Spread, Spread)> {
    let clean_price = Price::new(clean_price, Currency::USD);
    Ok((
        ParParAssetSwap::new(curve).calculate(bond, clean_price, settlement)?,
        ProceedsAssetSwap::new(curve).calculate(bond, clean_price, settlement)?,
    ))
}

fn check_case<B: Bond + FixedCouponBond>(bond: &B, curve: &dyn RateCurveDyn, case: &Value) {
    let id = text(case, "id");
    let settlement = date(text(case, "settlement"));
    let clean_price = decimal(case, "clean_price");
    let (par, proceeds) = spreads(bond, curve, clean_price, settlement).unwrap();
    assert_eq!(par.spread_type(), SpreadType::AssetSwapPar);
    assert_eq!(proceeds.spread_type(), SpreadType::AssetSwapProceeds);
    for (spread, key) in [(par, "par_bp"), (proceeds, "proceeds_bp")] {
        let expected = decimal(case, key);
        assert!(
            (spread.as_bps() - expected).abs() <= HALF_A_PUBLISHED_UNIT,
            "{id} {key}: {} against {expected}",
            spread.as_bps()
        );
    }
    // Half of 0.0001 bp over an annuity under five is under 0.000003 of a price point.
    let prices = [
        ParParAssetSwap::new(curve).implied_price(bond, par, settlement),
        ProceedsAssetSwap::new(curve).implied_price(bond, proceeds, settlement),
    ];
    for price in prices {
        let price = price.unwrap().as_percentage();
        assert!(
            (price - clean_price).abs() < dec!(0.000003),
            "{id}: {price}"
        );
    }
}

#[test]
fn both_spreads_match_the_reference_and_price_back() {
    let pack = reference();
    let curve = swap_curve(&pack);
    let cases = pack["cases"].as_array().unwrap();
    for case in cases {
        let bond = bullet(&pack, case, dec!(100));
        if case["sinks"].as_array().unwrap().is_empty() {
            check_case(&bond, &curve, case);
        } else {
            check_case(
                &SinkingFundBond::new(bond, sinks(case)).unwrap(),
                &curve,
                case,
            );
        }
    }
    assert_eq!(cases.len(), 48);
}

/// The reference's bullet of 5% on ACT/360, half way through a coupon period.
fn part_period_case(pack: &Value) -> &Value {
    pack["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|case| text(case, "id") == "bullet-2025-04-15-ACT/360")
        .unwrap()
}

#[test]
fn the_face_does_not_change_a_spread() {
    let pack = reference();
    let case = part_period_case(&pack);
    check_case(&bullet(&pack, case, dec!(1000)), &swap_curve(&pack), case);
}

#[test]
fn a_spread_does_not_jump_over_a_coupon_date() {
    let pack = reference();
    let curve = swap_curve(&pack);
    let bond = bullet(&pack, part_period_case(&pack), dec!(100));
    let at = |settlement| spreads(&bond, &curve, dec!(97.5), date(settlement)).unwrap();
    let (par_before, proceeds_before) = at("2025-07-14");
    let (par_after, proceeds_after) = at("2025-07-15");
    for (before, after) in [(par_before, par_after), (proceeds_before, proceeds_after)] {
        let jump = (after.as_bps() - before.as_bps()).abs();
        assert!(jump < dec!(5), "{before} then {after}");
    }
}

#[test]
fn a_level_prices_to_a_bond_that_quotes_it() {
    let pack = reference();
    let curve = swap_curve(&pack);
    let bond = bullet(&pack, part_period_case(&pack), dec!(100));
    let settlement = date("2025-04-15");
    for level in [dec!(-250), dec!(0), dec!(125.5), dec!(900)] {
        let par = ParParAssetSwap::new(&curve);
        let price = par
            .implied_price(
                &bond,
                Spread::new(level, SpreadType::AssetSwapPar),
                settlement,
            )
            .unwrap();
        let quoted = par.calculate(&bond, price, settlement).unwrap();
        assert_eq!(quoted.as_bps(), level);
        let proceeds = ProceedsAssetSwap::new(&curve);
        let price = proceeds
            .implied_price(
                &bond,
                Spread::new(level, SpreadType::AssetSwapProceeds),
                settlement,
            )
            .unwrap();
        let quoted = proceeds.calculate(&bond, price, settlement).unwrap();
        assert_eq!(quoted.as_bps(), level);
    }
}

#[test]
fn a_price_or_level_with_no_proceeds_asset_swap_is_refused() {
    let pack = reference();
    let curve = swap_curve(&pack);
    let bond = bullet(&pack, part_period_case(&pack), dec!(100));
    let settlement = date("2025-04-15");
    let proceeds = ProceedsAssetSwap::new(&curve);
    // Accrued is 1.25, so the dirty price is zero.
    let refused = proceeds
        .calculate(&bond, Price::new(dec!(-1.25), Currency::USD), settlement)
        .unwrap_err();
    assert!(
        refused.to_string().contains("positive dirty price"),
        "{refused}"
    );
    // The annuity is 4.35, so the notional's value falls to nothing near -2,300 bp.
    let level = Spread::new(dec!(-3000), SpreadType::AssetSwapProceeds);
    let refused = proceeds
        .implied_price(&bond, level, settlement)
        .unwrap_err();
    assert!(
        refused.to_string().contains("no positive price"),
        "{refused}"
    );
}

#[test]
fn a_settlement_outside_the_bonds_life_is_refused() {
    let pack = reference();
    let curve = swap_curve(&pack);
    let bond = bullet(&pack, part_period_case(&pack), dec!(100));
    for settlement in ["2020-01-14", "2030-01-15", "2030-06-15"] {
        let refused = spreads(&bond, &curve, dec!(100), date(settlement)).unwrap_err();
        assert!(refused.to_string().contains(settlement), "{refused}");
    }
}
