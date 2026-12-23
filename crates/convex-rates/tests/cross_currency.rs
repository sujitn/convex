//! Cross-currency basis swaps and FX forwards against the independent reference
//! `tests/scripts/cross_currency_reference.py`, on its curves, holidays and dates.
#[path = "support/cross_currency.rs"]
mod cross_currency_support;
mod support;
use convex_core::cashflows::{CashRounding, CashflowError, NegativeCouponPolicy};
use convex_core::contracts::{IndexId, UtcTimestamp};
use convex_core::fixings::{FixingRequirement, FixingSeries};
use convex_core::{Currency, Date};
use convex_rates::cross_currency::{
    price_cross_currency_basis_swap, price_fx_forward, CrossCurrencyBasisSwapTerms,
    CrossCurrencyBasisSwapValuation, CrossCurrencyLegTerms, CrossCurrencyParQuotes, FxSpot,
    LegNotional,
};
use convex_rates::pricing::SwapValuationInputs;
use convex_rates::{FloatingLegTerms, LegTerms, SwapError};
use cross_currency_support::*;
use serde_json::{json, Value};
use support::{context, d as date, publication, ts};

/// The reference's Decimal values, to f64 rounding over a 30-year leg.
const BASIS_BOUND: f64 = 1e-12;
const POINTS_BOUND: f64 = 1e-8;

fn priced(
    pack: &Value,
    calendars: &Calendars,
    case: &Value,
    terms: CrossCurrencyBasisSwapTerms,
) -> Result<CrossCurrencyBasisSwapValuation, SwapError> {
    priced_on(
        pack,
        calendars,
        case,
        terms,
        date(text(case, "valuation_date")),
    )
}

/// Valued on a later date, on the case's curves.
fn priced_on(
    pack: &Value,
    calendars: &Calendars,
    case: &Value,
    terms: CrossCurrencyBasisSwapTerms,
    valuation: Date,
) -> Result<CrossCurrencyBasisSwapValuation, SwapError> {
    priced_publishing(pack, calendars, case, terms, valuation, publication)
}

/// Valued on a later date, with each fixing published when `publication` says and none held.
fn priced_publishing(
    pack: &Value,
    calendars: &Calendars,
    case: &Value,
    terms: CrossCurrencyBasisSwapTerms,
    valuation: Date,
    publication: impl FnMut(&IndexId, Date) -> Result<UtcTimestamp, CashflowError>,
) -> Result<CrossCurrencyBasisSwapValuation, SwapError> {
    let contract = terms.clone().build(&calendars.cross_currency(&terms))?;
    let curves = curves(pack, text(case, "valuation_date"));
    let fixings = FixingSeries::new(Vec::new()).unwrap();
    let inputs = SwapValuationInputs {
        curves: &curves,
        fixings: &fixings,
    };
    price_cross_currency_basis_swap(&contract, &inputs, context(valuation), publication)
}

#[test]
fn a_cross_currency_basis_swap_values_as_the_reference_at_its_start_date() {
    let pack = reference();
    let calendars = Calendars::new(&pack);
    let cases = pack["cross_currency_swaps"].as_array().unwrap();
    assert_eq!(cases.len(), 18);
    for case in cases {
        let id = text(case, "id");
        let v = priced(&pack, &calendars, case, swap_terms(&pack, &calendars, case)).unwrap();
        let CrossCurrencyParQuotes::Available { pay_spread, .. } = v.par else {
            panic!("{id}: no par basis");
        };
        let expected = number(case, "par_basis");
        assert!(
            (pay_spread.value().get() - expected).abs() <= BASIS_BOUND,
            "{id}: par basis {} against {expected}",
            pay_spread.value().get()
        );
        assert_eq!(v.start_date, date(text(case, "spot_date")), "{id}");
        for (leg, sign) in [(&v.pay, -1.0), (&v.receive, 1.0)] {
            let spec = &case["legs"][leg.currency.code()];
            let coupons = &leg.coupons.cashflows;
            let mut accrual = vec![coupons[0].period.accrual_dates().0.to_string()];
            accrual.extend(
                coupons
                    .iter()
                    .map(|c| c.period.accrual_dates().1.to_string()),
            );
            assert_eq!(json!(accrual), spec["accrual_dates"], "{id}");
            let paid: Vec<_> = coupons
                .iter()
                .map(|c| c.period.payment_date().to_string())
                .collect();
            assert_eq!(json!(paid), spec["payment_dates"], "{id}");
            let close = |actual: f64, key: &str| {
                assert!(
                    (actual - number(spec, key)).abs() <= BASIS_BOUND,
                    "{id} {key}: {actual}"
                );
            };
            close(leg.start_value.get() * sign, "value");
            close(leg.spread_annuity.get(), "annuity");
            let factors: Vec<f64> = spec["notional_factors"]
                .as_array()
                .unwrap()
                .iter()
                .map(|f| f.as_str().unwrap().parse().unwrap())
                .collect();
            if leg.notional_resets.is_empty() {
                assert!(factors.iter().all(|f| *f == 1.0), "{id}");
            } else {
                assert_eq!(leg.notional_resets.len(), factors.len(), "{id}");
                for (reset, factor) in leg.notional_resets.iter().zip(&factors) {
                    assert!((reset.factor.get() - factor).abs() <= BASIS_BOUND, "{id}");
                }
            }
        }
    }
}

#[test]
fn a_resetting_leg_exchanges_its_notional_change_on_each_roll_date() {
    let pack = reference();
    let calendars = Calendars::new(&pack);
    let case = row(&pack, "cross_currency_swaps", "eurusd.2y.resetting");
    let v = priced(&pack, &calendars, case, swap_terms(&pack, &calendars, case)).unwrap();
    // USD resets on the received leg: it pays its starting notional, then on each roll date
    // the change in its notional, and receives its last notional at maturity.
    let usd = &v.receive;
    let resets = &usd.notional_resets;
    assert_eq!(resets.len(), 8);
    assert_eq!(resets[0].factor.get(), 1.0);
    assert_eq!(usd.principal.len(), resets.len() + 1);
    assert_eq!(usd.principal[0].amount.get(), -1.0);
    for (k, exchange) in usd.principal[1..resets.len()].iter().enumerate() {
        let change = resets[k].factor.get() - resets[k + 1].factor.get();
        assert!((exchange.amount.get() - change).abs() < 1e-15);
    }
    let last = usd.principal.last().unwrap();
    assert_eq!(last.amount.get(), resets.last().unwrap().factor.get());
    // The constant EUR leg pays its notional at the start and receives it at maturity.
    let eur: Vec<_> = v.pay.principal.iter().map(|p| p.amount.get()).collect();
    assert_eq!(eur, [1.0, -1.0]);
}

#[test]
fn a_basis_quoted_on_either_leg_reprices_the_swap_to_nothing() {
    let pack = reference();
    let calendars = Calendars::new(&pack);
    for case in pack["cross_currency_swaps"].as_array().unwrap() {
        let terms = swap_terms(&pack, &calendars, case);
        let v = priced(&pack, &calendars, case, terms.clone()).unwrap();
        let CrossCurrencyParQuotes::Available {
            pay_spread,
            receive_spread,
            ..
        } = v.par
        else {
            panic!("no par basis");
        };
        let mut paid = terms.clone();
        paid.pay = terms_with_spread(&terms.pay, pay_spread.value().get());
        let mut received = terms.clone();
        received.receive = terms_with_spread(&terms.receive, receive_spread.value().get());
        for moved in [paid, received] {
            let again = priced(&pack, &calendars, case, moved).unwrap();
            assert!(
                again.start_value.get().abs() < 1e-14,
                "{}",
                text(case, "id")
            );
        }
    }
}

/// The leg's own cash terms.
fn leg_terms(leg: &mut CrossCurrencyLegTerms) -> &mut LegTerms {
    match &mut leg.floating {
        FloatingLegTerms::Overnight(t) => &mut t.leg,
        FloatingLegTerms::Term(t) => &mut t.leg,
    }
}

#[test]
fn a_leg_rejecting_negative_coupons_has_no_par_basis() {
    let pack = reference();
    let calendars = Calendars::new(&pack);
    let case = &pack["cross_currency_swaps"][0];
    let mut terms = swap_terms(&pack, &calendars, case);
    leg_terms(&mut terms.receive).negative_coupons = NegativeCouponPolicy::Reject;
    let v = priced(&pack, &calendars, case, terms).unwrap();
    assert!(matches!(v.par, CrossCurrencyParQuotes::Unavailable { .. }));
    assert!(v.par_spread(v.pay.currency).is_err());
}

#[test]
fn a_legs_par_spread_is_found_by_its_currency() {
    let pack = reference();
    let calendars = Calendars::new(&pack);
    let case = row(&pack, "cross_currency_swaps", "eurusd.2y.constant");
    let v = priced(&pack, &calendars, case, swap_terms(&pack, &calendars, case)).unwrap();
    let CrossCurrencyParQuotes::Available {
        pay_spread,
        receive_spread,
        ..
    } = v.par
    else {
        panic!("no par basis");
    };
    assert_eq!(v.par_spread(Currency::EUR).unwrap(), pay_spread);
    assert_eq!(v.par_spread(Currency::USD).unwrap(), receive_spread);
    assert!(v.par_spread(Currency::JPY).is_err());
}

/// Eight quarters on each of two legs, none started: one fixing a quarter, not one a day.
#[test]
fn a_swap_not_yet_started_asks_for_one_publication_a_period() {
    let pack = reference();
    let calendars = Calendars::new(&pack);
    let case = row(&pack, "cross_currency_swaps", "eurusd.2y.constant");
    let terms = swap_terms(&pack, &calendars, case);
    let valuation = date(text(case, "valuation_date"));
    let mut asked = Vec::new();
    priced_publishing(&pack, &calendars, case, terms, valuation, |index, at| {
        asked.push((index.clone(), at));
        publication(index, at)
    })
    .unwrap();
    assert_eq!(asked.len(), 16);
}

/// Asked for its observations by a date, a swap names those of its fixing requirements by
/// then, and lists no later one: before it starts none, on its start each leg's first, and
/// halfway through its second period every one so far.
#[test]
fn a_swaps_observations_by_a_date_are_its_requirements_up_to_it() {
    let pack = reference();
    let calendars = Calendars::new(&pack);
    for case in pack["cross_currency_swaps"].as_array().unwrap() {
        let id = text(case, "id");
        let terms = swap_terms(&pack, &calendars, case);
        let start = date(text(case, "spot_date"));
        let contract = terms
            .clone()
            .build(&calendars.cross_currency(&terms))
            .unwrap();
        for (valuation, is_observed) in [
            (date(text(case, "valuation_date")), false),
            (start, true),
            (start.add_days(1), true),
            (start.add_months(4).unwrap(), true),
        ] {
            let mut required = contract
                .fixing_requirements(context(valuation), publication)
                .unwrap();
            required.retain(|requirement| requirement.observation_date <= valuation);
            // Listed a leg at a time, where the requirements are in index order.
            let by_index = |requirement: &FixingRequirement| {
                (requirement.index_id.clone(), requirement.observation_date)
            };
            let mut asked = 0;
            let mut observed: Vec<_> = contract
                .observed_requests(context(valuation), |index, at| {
                    asked += 1;
                    publication(index, at)
                })
                .unwrap()
                .into_iter()
                .map(|request| request.requirement)
                .collect();
            observed.sort_by_key(by_index);
            required.sort_by_key(by_index);
            assert_eq!(observed, required, "{id} at {valuation}");
            assert_eq!(!observed.is_empty(), is_observed, "{id} at {valuation}");
            // Each day of a period begun, at most a year on two legs, and one for each later one.
            assert!(asked < 600, "{id} at {valuation}: {asked}");
        }
    }
}

/// On its start date a swap's notionals are being exchanged, so it needs no FX rate. The day's
/// own rate is forecast until it is due, and then it is required.
#[test]
fn a_swap_starting_on_the_valuation_date_is_valued() {
    let pack = reference();
    let calendars = Calendars::new(&pack);
    let case = row(&pack, "cross_currency_swaps", "eurusd.2y.resetting");
    let terms = swap_terms(&pack, &calendars, case);
    let start = date(text(case, "spot_date"));
    let next_day = |_: &IndexId, at: Date| Ok(ts(&format!("{}T08:00:00Z", at.add_days(1))));
    let v = priced_publishing(&pack, &calendars, case, terms.clone(), start, next_day).unwrap();
    assert_eq!(v.start_date, start);
    // The same curves price the same cash from the valuation date before.
    let CrossCurrencyParQuotes::Available { pay_spread, .. } = v.par else {
        panic!("no par basis");
    };
    let expected = number(case, "par_basis");
    assert!((pay_spread.value().get() - expected).abs() <= BASIS_BOUND);

    let due = priced_on(&pack, &calendars, case, terms, start).unwrap_err();
    assert!(matches!(
        due,
        SwapError::Cashflow(CashflowError::MissingFixings(missing)) if missing.len() == 2
    ));
}

fn terms_with_spread(leg: &CrossCurrencyLegTerms, spread: f64) -> CrossCurrencyLegTerms {
    let mut moved = serde_json::to_value(leg).unwrap();
    moved["floating"]["profiles"]["spreads"][0]["value"] = json!(spread.to_string());
    serde_json::from_value(moved).unwrap()
}

#[test]
fn a_reset_off_the_collateral_currency_rounded_cash_a_started_swap_and_one_currency_are_refused() {
    let pack = reference();
    let calendars = Calendars::new(&pack);
    let case = row(&pack, "cross_currency_swaps", "eurusd.2y.constant");
    let mut terms = swap_terms(&pack, &calendars, case);
    leg_terms(&mut terms.receive).rounding = CashRounding::NearestEven(2);
    assert!(matches!(
        terms.clone().build(&calendars.cross_currency(&terms)),
        Err(SwapError::Unsupported {
            feature: "rounded cross-currency cash",
            ..
        })
    ));

    let mut terms = swap_terms(&pack, &calendars, case);
    terms.pay.notional = LegNotional::ResetsToFxForward;
    let error = priced(&pack, &calendars, case, terms).unwrap_err();
    assert!(matches!(
        error,
        SwapError::Unsupported {
            feature: "notional reset",
            ..
        }
    ));

    let mut terms = swap_terms(&pack, &calendars, case);
    terms.collateral.currency = convex_core::Currency::JPY;
    assert!(priced(&pack, &calendars, case, terms)
        .unwrap_err()
        .to_string()
        .contains("collateral"));

    let mut terms = swap_terms(&pack, &calendars, case);
    terms.receive.currency = terms.pay.currency;
    assert!(priced(&pack, &calendars, case, terms)
        .unwrap_err()
        .to_string()
        .contains("two currencies"));

    // Valued the day after its notionals were exchanged.
    let error = priced_on(
        &pack,
        &calendars,
        case,
        swap_terms(&pack, &calendars, case),
        date("2026-12-22"),
    )
    .unwrap_err();
    assert!(matches!(
        error,
        SwapError::Unsupported {
            feature: "started cross-currency swap",
            ..
        }
    ));
}

#[test]
fn fx_forward_points_are_the_reference_covered_interest_parity_points() {
    let pack = reference();
    let rows = pack["fx_forwards"].as_array().unwrap();
    assert_eq!(rows.len(), 12);
    for row in rows {
        let (terms, spot) = forward_terms(row);
        let curves = curves(&pack, text(row, "valuation_date"));
        let valuation = date(text(row, "valuation_date"));
        let v = price_fx_forward(&terms, &spot, &curves, valuation).unwrap();
        let expected = number(row, "points");
        assert!(
            (v.points.get() - expected).abs() <= POINTS_BOUND,
            "{}: {} against {expected}",
            text(row, "id"),
            v.points.get()
        );
    }
}

#[test]
fn fx_forward_points_before_spot_another_pair_and_mixed_collateral_are_refused() {
    let pack = reference();
    let forward = &pack["fx_forwards"][0];
    let curves = curves(&pack, text(forward, "valuation_date"));
    let valuation = date(text(forward, "valuation_date"));
    let (terms, spot) = forward_terms(forward);

    let mut early = terms.clone();
    early.delivery_date = early.spot_date;
    assert!(price_fx_forward(&early, &spot, &curves, valuation).is_err());

    let mut scale = terms.clone();
    scale.points_scale = 250;
    assert!(price_fx_forward(&scale, &spot, &curves, valuation).is_err());

    let other = FxSpot {
        base: convex_core::Currency::USD,
        quote: convex_core::Currency::JPY,
        rate: 150.0,
    };
    assert!(price_fx_forward(&terms, &other, &curves, valuation).is_err());

    // EUR cash on a projection curve, not a discount curve.
    let mut projected = terms.clone();
    projected.base_discount_curve =
        serde_json::from_value(json!({ "id": "eur_ois", "version": "v1" })).unwrap();
    assert!(price_fx_forward(&projected, &spot, &curves, valuation)
        .unwrap_err()
        .to_string()
        .contains("a discount curve in that currency"));

    // EUR cash under EUR collateral against USD cash under USD collateral.
    let mut eur_collateral = market_recipes(&pack, text(forward, "valuation_date"))
        .into_iter()
        .find(|r| r["key"]["id"] == "eur_ois")
        .unwrap();
    eur_collateral["key"]["id"] = json!("eur_ois_discount");
    eur_collateral["role"] = discount("EUR");
    let with_eur_collateral = build_curves(vec![eur_collateral], &curves);
    let mut mixed = terms.clone();
    mixed.base_discount_curve =
        serde_json::from_value(json!({ "id": "eur_ois_discount", "version": "v1" })).unwrap();
    assert!(
        price_fx_forward(&mixed, &spot, &with_eur_collateral, valuation)
            .unwrap_err()
            .to_string()
            .contains("one collateral")
    );
}
