//! Cross-currency yield-yield asset swap spreads against the independent reference
//! `tests/scripts/cross_currency_yield_yield_reference.py`: first from the reference's own dated
//! swap and basis, then from the two swaps the library prices on the same terms and curves.
#[path = "../../convex-rates/tests/support/cross_currency.rs"]
mod cross_currency_support;
#[path = "../../convex-rates/tests/support/mod.rs"]
mod support;
#[path = "support/yield_yield.rs"]
mod yield_yield_support;
use convex_analytics::spreads::{
    CrossCurrencyYieldYieldAssetSwap, DatedSwapRate, YieldYieldAssetSwap,
};
use convex_bonds::instruments::FixedRateBond;
use convex_core::calendars::Calendar;
use convex_core::cashflows::CashflowError;
use convex_core::contracts::{IndexId, UtcTimestamp};
use convex_core::fixings::FixingSeries;
use convex_core::types::{Price, Spread, SpreadType};
use convex_core::{Currency, Date};
use convex_curves::contracts::CurveSet;
use convex_rates::cross_currency::{
    price_cross_currency_basis_swap, CrossCurrencyBasisSwapValuation,
};
use convex_rates::pricing::{price_swap, SwapValuationInputs};
use cross_currency_support::*;
use rust_decimal_macros::dec;
use serde_json::{json, Value};
use support::{context, d as date, ts};

/// The reference's Decimal rates, to f64 rounding over the legs.
const RATE_BOUND: f64 = 1e-12;

fn reference() -> Value {
    serde_json::from_str(include_str!(
        "fixtures/cross-currency-yield-yield-spreads.json"
    ))
    .unwrap()
}

fn cases(pack: &Value) -> &[Value] {
    let cases = pack["cases"].as_array().unwrap();
    assert_eq!(cases.len(), 13);
    cases
}

fn currency(case: &Value, key: &str) -> Currency {
    serde_json::from_value(case[key].clone()).unwrap()
}

fn settlement(case: &Value) -> Date {
    date(text(case, "settlement"))
}

fn bond(case: &Value) -> FixedRateBond {
    yield_yield_support::bond(&case["bond"], text(&case["bond"], "coupon_rate"))
}

fn clean_price(case: &Value) -> Price {
    yield_yield_support::clean_price(&bond(case), text(case, "clean_price_paid"))
}

fn assert_spread(case: &Value, spread: Spread) {
    let spread_type = SpreadType::CrossCurrencyAssetSwapYieldYield;
    yield_yield_support::assert_spread(case, spread, spread_type);
}

/// The reference's own dated swap: its par rate on its fixed leg's adjusted dates, the first of
/// them its start.
fn reference_swap(case: &Value) -> DatedSwapRate {
    let dates = case["fixed_dates"].as_array().unwrap();
    yield_yield_support::dated_swap(
        date(dates[0].as_str().unwrap()),
        number(case, "par_rate"),
        text(&case["swap"], "day_count"),
        &dates[1..],
    )
}

/// The reference's curves, with each currency's own OIS curve as a discount curve too.
fn curves(pack: &Value, case: &Value) -> CurveSet {
    let valuation = text(case, "valuation_date");
    let mut recipes = market_recipes(pack, valuation);
    for (curve, currency) in [("eur_ois", "EUR"), ("jpy_ois", "JPY")] {
        let mut own = recipes
            .iter()
            .find(|recipe| recipe["key"]["id"] == curve)
            .unwrap()
            .clone();
        own["key"]["id"] = json!(format!("{curve}.discount"));
        own["role"] = discount(currency);
        recipes.push(own);
    }
    build_curves(recipes, &CurveSet::new())
}

/// An overnight rate is published at 08:00 on its index's next business day, so a rate observed
/// on the valuation date is forecast, as the reference forecasts it.
fn next_day_publication(
    calendars: &Calendars,
) -> impl FnMut(&IndexId, Date) -> Result<UtcTimestamp, CashflowError> + '_ {
    |index, observed| {
        let calendar = calendars.get(&index.as_str()[..3]);
        let published = calendar.add_business_days(observed, 1);
        Ok(ts(&format!("{published}T08:00:00Z")))
    }
}

/// The case's dated swap as `price_swap` values it.
fn priced_dated_swap(pack: &Value, calendars: &Calendars, case: &Value) -> DatedSwapRate {
    let swap = &case["swap"];
    let (discount_curve, projection_curve) = match text(swap, "discount_curve") {
        "usd_ois" if text(swap, "projection_curve") == "usd_ois" => ("usd_ois", "usd_ois.sofr"),
        "usd_ois" => ("usd_ois", text(swap, "projection_curve")),
        "eur_ois" => ("eur_ois.discount", "eur_ois"),
        _ => ("jpy_ois.discount", "jpy_ois"),
    };
    let terms = overnight_swap_terms(
        pack,
        calendars,
        text(case, "id"),
        &OvernightSwap {
            currency: text(case, "bond_currency"),
            index: text(swap, "index"),
            discount_curve,
            projection_curve,
            payment_lag: swap["payment_lag"].as_u64().unwrap(),
        },
        settlement(case),
        date(text(&case["bond"], "maturity_date")),
        "0",
    );
    let contract = terms.clone().build(&calendars.swap(&terms)).unwrap();
    let valuation = price_swap(
        &contract,
        &SwapValuationInputs {
            curves: &curves(pack, case),
            fixings: &FixingSeries::new(Vec::new()).unwrap(),
        },
        context(date(text(case, "valuation_date"))),
        next_day_publication(calendars),
    )
    .unwrap();
    DatedSwapRate::from_valuation(&valuation).unwrap()
}

/// The case's basis swap as the library values it, with `paid`'s leg paid.
fn priced_basis_swap(
    pack: &Value,
    calendars: &Calendars,
    case: &Value,
    paid: &str,
) -> CrossCurrencyBasisSwapValuation {
    let basis = &case["basis_swap"];
    let swap = json!({
        "id": case["id"], "pair": case["pair"], "usd_notional": case["usd_notional"],
        "quoted_leg": paid, "frequency_months": basis["frequency_months"],
        "payment_lag": basis["payment_lag"], "legs": basis["legs"],
    });
    let maturity = date(text(&case["bond"], "maturity_date"));
    let terms = swap_terms_between(pack, calendars, &swap, settlement(case), maturity);
    let contract = terms
        .clone()
        .build(&calendars.cross_currency(&terms))
        .unwrap();
    price_cross_currency_basis_swap(
        &contract,
        &SwapValuationInputs {
            curves: &curves(pack, case),
            fixings: &FixingSeries::new(Vec::new()).unwrap(),
        },
        context(date(text(case, "valuation_date"))),
        next_day_publication(calendars),
    )
    .unwrap()
}

#[test]
fn every_case_matches_the_reference_on_its_own_dated_swap_and_basis() {
    for case in cases(&reference()) {
        let (bond, settlement) = (bond(case), settlement(case));
        let swap = reference_swap(case);
        let basis = number(case, "funding_leg_basis_bp") / 1e4;
        let calculator = CrossCurrencyYieldYieldAssetSwap::new(&swap, basis).unwrap();
        assert_spread(
            case,
            calculator
                .calculate(&bond, clean_price(case), settlement)
                .unwrap(),
        );
        assert_spread(
            case,
            calculator
                .spread_at_yield(&bond, number(case, "bond_yield"), settlement)
                .unwrap(),
        );
    }
}

/// The two swaps start on the bond's settlement, or on the next day its own calendar is open:
/// the case that settles on a US holiday starts them on different days. Two cases settle on the
/// valuation date.
#[test]
fn every_case_matches_the_reference_on_the_swaps_the_library_prices() {
    let pack = reference();
    let calendars = Calendars::new(&pack);
    for case in cases(&pack) {
        let id = text(case, "id");
        let swap = priced_dated_swap(&pack, &calendars, case);
        let mut fixed = vec![swap.start().to_string()];
        fixed.extend(
            swap.fixed_periods()
                .iter()
                .map(|period| period.accrual_end.to_string()),
        );
        assert_eq!(json!(fixed), case["fixed_dates"], "{id}");
        let close = |actual: f64, expected: f64| {
            assert!(
                (actual - expected).abs() <= RATE_BOUND,
                "{id}: {actual} against {expected}"
            );
        };
        close(swap.par_rate(), number(case, "par_rate"));

        // Either leg may be the one paid: the funding leg is found by its currency.
        for paid in ["bond_currency", "funding_currency"] {
            let basis = priced_basis_swap(&pack, &calendars, case, text(case, paid));
            for leg in [&basis.pay, &basis.receive] {
                let coupons = &leg.coupons.cashflows;
                let mut accrual = vec![coupons[0].period.accrual_dates().0.to_string()];
                accrual.extend(
                    coupons
                        .iter()
                        .map(|coupon| coupon.period.accrual_dates().1.to_string()),
                );
                assert_eq!(json!(accrual), case["basis_dates"], "{id}");
            }
            let par_spread = |key: &str| {
                let spread = basis.par_spread(currency(case, key)).unwrap();
                spread.value().get()
            };
            let funding_leg_basis = par_spread("funding_currency");
            close(
                funding_leg_basis,
                number(case, "funding_leg_basis_bp") / 1e4,
            );
            close(
                par_spread("bond_currency"),
                number(case, "bond_leg_basis_bp") / 1e4,
            );
            assert_spread(
                case,
                CrossCurrencyYieldYieldAssetSwap::new(&swap, funding_leg_basis)
                    .unwrap()
                    .calculate(&bond(case), clean_price(case), settlement(case))
                    .unwrap(),
            );
        }
    }
}

#[test]
fn a_price_taken_from_a_spread_gives_that_spread_back() {
    for case in cases(&reference()) {
        let id = text(case, "id");
        let (bond, settlement) = (bond(case), settlement(case));
        let swap = reference_swap(case);
        let basis = number(case, "funding_leg_basis_bp") / 1e4;
        let calculator = CrossCurrencyYieldYieldAssetSwap::new(&swap, basis).unwrap();
        let paid = clean_price(case);
        let spread = calculator.calculate(&bond, paid, settlement).unwrap();
        let price = calculator.implied_price(&bond, spread, settlement).unwrap();
        assert!(
            // A spread rounded to 0.0001 bp moves the price by at most about 0.000005.
            (price.as_percentage() - paid.as_percentage()).abs() < dec!(0.00001),
            "{id}: {price:?}"
        );
        for bps in [dec!(-250), dec!(-0.0001), dec!(0), dec!(37.5), dec!(400)] {
            let spread = Spread::new(bps, SpreadType::CrossCurrencyAssetSwapYieldYield);
            let price = calculator.implied_price(&bond, spread, settlement).unwrap();
            assert_eq!(
                calculator.calculate(&bond, price, settlement).unwrap(),
                spread,
                "{id}"
            );
        }
    }
}

#[test]
fn a_bond_yielding_its_dated_swap_spreads_the_funding_legs_basis_alone() {
    let pack = reference();
    let at_the_swap = ["eur-into-usd-no-excess", "usd-into-eur-no-excess"];
    for id in at_the_swap {
        let case = row(&pack, "cases", id);
        let (bond, settlement) = (bond(case), settlement(case));
        let swap = reference_swap(case);
        let yield_yield = YieldYieldAssetSwap::new(&swap)
            .calculate(&bond, clean_price(case), settlement)
            .unwrap();
        assert!(yield_yield.is_zero(), "{id}: {yield_yield:?}");
        let basis_bps = number(case, "funding_leg_basis_bp");
        let spread = CrossCurrencyYieldYieldAssetSwap::new(&swap, basis_bps / 1e4)
            .unwrap()
            .calculate(&bond, clean_price(case), settlement)
            .unwrap();
        assert_eq!(
            spread.as_bps().to_string(),
            format!("{basis_bps:.4}"),
            "{id}"
        );
    }
}

#[test]
fn a_basis_that_is_not_finite_is_refused() {
    let pack = reference();
    let swap = reference_swap(&pack["cases"][0]);
    for basis in [f64::NAN, f64::INFINITY] {
        assert!(CrossCurrencyYieldYieldAssetSwap::new(&swap, basis).is_err());
    }
}
