//! Native valuation and rejection tests against separately computed fixtures.
mod support;
use convex_core::{
    cashflows::{CashRounding, CashflowError, OvernightConvention, PaymentDateEntitlement},
    contracts::{
        DataQuality, InputVersion, ModelId, Provenance, RequestId, SnapshotId, SourceId,
        ValuationSubject, Version,
    },
    fixings::{FixingObservation, FixingSeries, FixingStatus, RateOrigin},
};
use convex_curves::contracts::{build_curve_set, CurveContractError, CurveRecipe, CurveSet};
use convex_rates::{
    pricing::{forecast_from_curve, price_swap, SwapParQuotes, SwapValuation, SwapValuationInputs},
    results::{swap_pricing_capabilities, CurveVersionBinding, SwapCapabilityStatus},
    CouponEvidence, FloatingLegTerms, SwapError, SwapSide, SwapTerms,
};
use rust_decimal::{prelude::ToPrimitive, Decimal};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use support::*;

fn fixtures() -> Value {
    serde_json::from_str(include_str!("fixtures/valuation.json")).unwrap()
}
fn close(actual: f64, expected: &Value, bound: f64) {
    let expected = expected.as_str().unwrap().parse::<f64>().unwrap();
    assert!(
        (actual - expected).abs() <= bound,
        "{actual:.16e} vs {expected:.16e}, bound {bound}"
    );
}

#[test]
fn independent_seasoned_amortized_stub_holiday_and_negative_price_cash_accrued() {
    let fixture = fixtures();
    assert_eq!(fixture["certified"], false);
    assert_eq!(fixture["cases"].as_array().unwrap().len(), 20);
    for row in fixture["cases"].as_array().unwrap() {
        let source = case(row["source_case"].as_str().unwrap());
        let terms = terms(&source);
        let calendars = calendars(&source);
        let contract = build(&terms, &calendars);
        let curves: Vec<CurveRecipe> = serde_json::from_value(row["curves"].clone()).unwrap();
        let curves = if curves.is_empty() {
            CurveSet::new()
        } else {
            build_curve_set(&curves, &CurveSet::new()).unwrap().curves
        };
        let history = FixingSeries::new(
            serde_json::from_value::<Vec<FixingObservation>>(row["fixings"].clone()).unwrap(),
        )
        .unwrap();
        let ctx = context(d(row["valuation_date"].as_str().unwrap()));
        assert_eq!(
            ctx.fixings.known_at,
            serde_json::from_value(row["known_at"].clone()).unwrap()
        );
        let value = price_swap(
            &contract,
            &SwapValuationInputs {
                curves: &curves,
                fixings: &history,
            },
            ctx,
            publication,
        )
        .unwrap();
        let expected = &row["expected"];
        close(value.present_value.value().get(), &expected["pv"], 1e-7);
        close(
            value.fixed_present_value.value().get(),
            &expected["fixed_pv"],
            1e-7,
        );
        close(
            value.floating_present_value.value().get(),
            &expected["floating_pv"],
            1e-7,
        );
        for (accrued, key) in [
            (&value.fixed_accrued, "fixed_accrued"),
            (&value.floating_accrued, "floating_accrued"),
        ] {
            let amount = accrued;
            close(
                amount.value().decimal().to_f64().unwrap(),
                &expected[key],
                1e-7,
            );
        }
        for (cash, discounted, key) in [
            (&value.cashflows.fixed, &value.fixed, "fixed"),
            (&value.cashflows.floating, &value.floating, "floating"),
        ] {
            let rows = expected[key].as_array().unwrap();
            assert_eq!(cash.len(), rows.len(), "{}", row["id"]);
            for ((cash, pv), row) in cash.iter().zip(discounted).zip(rows) {
                assert_eq!(
                    pv.payment_date.to_string(),
                    row["payment"].as_str().unwrap()
                );
                close(cash.signed_amount.to_f64().unwrap(), &row["amount"], 1e-7);
                close(pv.discount_ratio.get(), &row["discount_ratio"], 1e-13);
                close(pv.present_value.value().get(), &row["pv"], 1e-7);
            }
        }
        if expected["par"].is_null() {
            assert!(matches!(value.par, SwapParQuotes::Unavailable { .. }));
            if value.cashflows.fixed.is_empty() && value.cashflows.floating.is_empty() {
                assert!(value.consumed_curves.is_empty());
            }
        } else {
            let SwapParQuotes::Available {
                fixed_rate,
                floating_spread,
                fixed_rate_shift,
                floating_spread_shift,
                fixed_annuity,
                floating_annuity,
            } = value.par
            else {
                panic!("par unavailable");
            };
            for (actual, key) in [
                (fixed_rate.value().get(), "fixed_rate"),
                (floating_spread.value().get(), "floating_spread"),
                (fixed_rate_shift.value().get(), "fixed_rate_shift"),
                (floating_spread_shift.value().get(), "floating_spread_shift"),
            ] {
                close(actual, &expected["par"][key], 1e-12);
            }
            close(
                fixed_annuity.value().get(),
                &expected["par"]["fixed_annuity"],
                1e-7,
            );
            close(
                floating_annuity.value().get(),
                &expected["par"]["floating_annuity"],
                1e-7,
            );
        }
    }
}

#[test]
fn par_quotes_cancel_pv_and_signed_payer_receiver_offset_with_steps() {
    for id in [
        "regular-eom",
        "amortized-stepped-multiple-resets",
        "ois-shift",
        "ois-lockout",
    ] {
        let case = case(id);
        let mut terms = terms(&case);
        terms.fixed.leg.rounding = CashRounding::Unrounded;
        match &mut terms.floating {
            FloatingLegTerms::Term(t) => t.leg.rounding = CashRounding::Unrounded,
            FloatingLegTerms::Overnight(t) => t.leg.rounding = CashRounding::Unrounded,
        };
        let calendars = calendars(&case);
        let ctx = context(d(if id.starts_with("ois") {
            "2024-04-07"
        } else {
            "2024-03-15"
        }));
        let contract = build(&terms, &calendars);
        let hist = history(&case, &contract, ctx);
        let curves = flat_curve(&terms, d("2023-10-01"), 0.02, 0.038);
        let inputs = SwapValuationInputs {
            curves: &curves,
            fixings: &hist,
        };
        let original = price_swap(&contract, &inputs, ctx, publication).unwrap();
        terms.side = SwapSide::ReceiveFixed;
        let opposite = price_swap(&build(&terms, &calendars), &inputs, ctx, publication).unwrap();
        assert_eq!(
            original.present_value.value().get(),
            -opposite.present_value.value().get()
        );
        assert_eq!(
            original.fixed_present_value.value().get(),
            -opposite.fixed_present_value.value().get()
        );
        assert_eq!(original.par, opposite.par);
        let SwapParQuotes::Available {
            fixed_rate,
            fixed_rate_shift,
            floating_spread,
            floating_spread_shift,
            ..
        } = original.par
        else {
            panic!("unrounded inverse expected");
        };
        for parallel in [false, true] {
            let mut par = terms.clone();
            for level in &mut par.fixed.rates {
                level.value = if parallel {
                    level.value + Decimal::from_f64_retain(fixed_rate_shift.value().get()).unwrap()
                } else {
                    Decimal::from_f64_retain(fixed_rate.value().get()).unwrap()
                };
            }
            assert!(
                price_swap(&build(&par, &calendars), &inputs, ctx, publication)
                    .unwrap()
                    .present_value
                    .value()
                    .get()
                    .abs()
                    < 1e-7
            );
            let spreads = match &mut par.floating {
                FloatingLegTerms::Term(t) => &mut t.profiles.spreads,
                FloatingLegTerms::Overnight(t) => &mut t.profiles.spreads,
            };
            for level in spreads {
                level.value = if parallel {
                    level.value
                        + Decimal::from_f64_retain(floating_spread_shift.value().get()).unwrap()
                } else {
                    Decimal::from_f64_retain(floating_spread.value().get()).unwrap()
                };
            }
            // Test spread inverse against the original fixed profile.
            par.fixed.rates.clone_from(&terms.fixed.rates);
            assert!(
                price_swap(&build(&par, &calendars), &inputs, ctx, publication)
                    .unwrap()
                    .present_value
                    .value()
                    .get()
                    .abs()
                    < 1e-7
            );
        }
    }
}

#[test]
fn known_history_is_curve_invariant_and_missing_history_precedes_market_queries() {
    let case = case("regular-eom");
    let terms = terms(&case);
    let calendars = calendars(&case);
    let contract = build(&terms, &calendars);
    let ctx = context(d("2024-03-15"));
    let history = history(&case, &contract, ctx);
    let curves = flat_curve(&terms, d("2023-10-01"), 0.02, 0.04);
    let bumped = flat_curve(&terms, d("2023-10-01"), 0.02, 0.09);
    let base = price_swap(
        &contract,
        &SwapValuationInputs {
            curves: &curves,
            fixings: &history,
        },
        ctx,
        publication,
    )
    .unwrap();
    let bump = price_swap(
        &contract,
        &SwapValuationInputs {
            curves: &bumped,
            fixings: &history,
        },
        ctx,
        publication,
    )
    .unwrap();
    for (a, b) in base.cashflows.rates.iter().zip(&bump.cashflows.rates) {
        if matches!(a.resolved.origin, RateOrigin::Published(_)) {
            assert_eq!(a, b);
        }
    }
    assert_ne!(base.floating_present_value, bump.floating_present_value);
    assert!(matches!(
        price_swap(
            &contract,
            &SwapValuationInputs {
                curves: &CurveSet::new(),
                fixings: &FixingSeries::new(vec![]).unwrap()
            },
            ctx,
            publication
        ),
        Err(SwapError::Cashflow(CashflowError::MissingFixings(_)))
    ));
}

#[test]
fn exact_projection_currency_role_version_and_discount_mapping_fail_closed() {
    let case = case("regular-eom");
    let terms = terms(&case);
    let calendars = calendars(&case);
    let contract = build(&terms, &calendars);
    let ctx = context(d("2024-01-15"));
    let history = FixingSeries::new(vec![]).unwrap();
    let fixture = fixtures();
    let row = &fixture["cases"][15];
    let base: Vec<CurveRecipe> = serde_json::from_value(row["curves"].clone()).unwrap();
    for change in [0, 1, 2, 3, 4] {
        let mut recipes = base.clone();
        match change {
            0 => recipes[1].key.version = "wrong".into(),
            1 => recipes[1].currency = convex_core::Currency::EUR,
            2 => {
                recipes[1].role = convex_curves::contracts::CurveRole::Discount {
                    collateral_currency: convex_core::Currency::USD,
                }
            }
            3 => {
                recipes[1].role = convex_curves::contracts::CurveRole::Projection {
                    index_id: "OTHER".into(),
                }
            }
            _ => {
                recipes[0].role = convex_curves::contracts::CurveRole::Projection {
                    index_id: "USD.TERM".into(),
                }
            }
        }
        let curves = build_curve_set(&recipes, &CurveSet::new()).unwrap().curves;
        assert!(price_swap(
            &contract,
            &SwapValuationInputs {
                curves: &curves,
                fixings: &history
            },
            ctx,
            publication
        )
        .is_err());
    }
    let curves = CurveSet::new();
    assert!(matches!(
        price_swap(
            &contract,
            &SwapValuationInputs {
                curves: &curves,
                fixings: &history
            },
            ctx,
            publication
        ),
        Err(SwapError::Curve(CurveContractError::MissingDependency(_)))
    ));
}

#[test]
fn rounded_cash_has_no_silent_analytic_par_inverse_and_payment_entitlement_is_explicit() {
    let case = case("regular-eom");
    let mut terms = terms(&case);
    let calendars = calendars(&case);
    terms.fixed.leg.rounding = CashRounding::NearestEven(2);
    let contract = build(&terms, &calendars);
    let ctx = context(d("2024-08-02"));
    let hist = history(&case, &contract, ctx);
    let curves = flat_curve(&terms, d("2023-10-01"), 0.03, 0.04);
    let inputs = SwapValuationInputs {
        curves: &curves,
        fixings: &hist,
    };
    let included = price_swap(&contract, &inputs, ctx, publication).unwrap();
    assert!(matches!(included.par, SwapParQuotes::Unavailable { .. }));
    assert_eq!(included.fixed[0].discount_ratio.get(), 1.0);
    let accrued = included.fixed_accrued;
    assert_eq!(
        accrued.value().decimal(),
        included.cashflows.fixed[0].signed_amount
    );
    let mut exclude = ctx;
    exclude.on_payment = PaymentDateEntitlement::Exclude;
    let excluded = price_swap(
        &contract,
        &SwapValuationInputs {
            curves: &CurveSet::new(),
            fixings: &FixingSeries::new(vec![]).unwrap(),
        },
        exclude,
        publication,
    )
    .unwrap();
    assert_eq!(excluded.present_value.value().get(), 0.0);
    assert!(excluded.valuation_discount.is_none());
    assert!(excluded.consumed_curves.is_empty());
}

#[test]
fn common_price_result_checks_trade_time_and_all_consumed_revisions() {
    let case = case("regular-eom");
    let terms = terms(&case);
    let calendars = calendars(&case);
    let contract = build(&terms, &calendars);
    let ctx = context(d("2024-03-15"));
    let hist = history(&case, &contract, ctx);
    let curves = flat_curve(&terms, d("2023-10-01"), 0.02, 0.04);
    let priced = price_swap(
        &contract,
        &SwapValuationInputs {
            curves: &curves,
            fixings: &hist,
        },
        ctx,
        publication,
    )
    .unwrap();
    let version = Version::new(1).unwrap();
    let mut inputs = BTreeMap::new();
    let mut add = |kind: &str, id: &str, revision: Version| {
        inputs.insert(
            (kind.to_owned(), id.to_owned()),
            InputVersion {
                kind: SourceId::new(kind).unwrap(),
                id: SourceId::new(id).unwrap(),
                version: revision,
            },
        );
    };
    for id in ["ACCRUAL", "PAYMENT", "RESET", "FIXING"] {
        add("calendar", id, version);
    }
    add("collateral", "CSA.USD", version);
    let bindings: Vec<_> = priced
        .consumed_curves
        .iter()
        .map(|curve| {
            add("curve", &curve.key.id, version);
            CurveVersionBinding {
                curve: curve.key.clone(),
                record_version: version,
            }
        })
        .collect();
    for rate in &priced.cashflows.rates {
        if let RateOrigin::Published(obs) = &rate.resolved.origin {
            add(
                "fixing",
                &format!("{}/{}", obs.index_id.as_str(), obs.observation_date),
                obs.revision,
            );
        }
    }
    let provenance = Provenance {
        subject: ValuationSubject::TradeVersion {
            trade_id: terms.trade_id.clone(),
            version: terms.version,
        },
        snapshot_id: SnapshotId::new("swap-test").unwrap(),
        configuration_version: version,
        valuation_time: ts("2024-03-15T12:00:00Z"),
        known_at: ctx.fixings.known_at,
        calculated_at: ts("2024-03-16T00:00:00Z"),
        model_version: ModelId::new("supplied-swap-v1").unwrap(),
        build_id: ModelId::new("test").unwrap(),
        input_versions: inputs.into_values().collect(),
    };
    let request = RequestId::new("test").unwrap();
    let result = priced
        .price_result(
            request.clone(),
            provenance.clone(),
            DataQuality::Indicative,
            &bindings,
        )
        .unwrap();
    assert_eq!(result.results().len(), 3);
    assert_eq!(result.quality(), DataQuality::Indicative);
    assert_eq!(result.provenance(), &provenance);
    let wire = serde_json::to_value(&result).unwrap();
    assert_eq!(
        wire["results"]["pv"]["value"]["value"],
        priced.present_value.value().get()
    );
    for change in 0..4 {
        let mut wrong = provenance.clone();
        match change {
            0 => wrong.known_at = ts("2024-03-14T23:59:59Z"),
            1 => wrong.valuation_time = ts("2024-03-14T12:00:00Z"),
            2 => {
                wrong.subject = ValuationSubject::TradeVersion {
                    trade_id: terms.trade_id.clone(),
                    version: Version::new(2).unwrap(),
                }
            }
            _ => wrong.input_versions.pop().map(|_| ()).unwrap(),
        };
        assert!(priced
            .price_result(request.clone(), wrong, DataQuality::Valid, &bindings)
            .is_err());
    }
    assert!(priced
        .price_result(request, provenance.clone(), DataQuality::Valid, &[])
        .is_err());

    // A carried rate's input is the one published for its date.
    let mut carried = priced.clone();
    let rates = carried.cashflows.rates.iter_mut();
    let mut published = rates.filter_map(|rate| match &mut rate.resolved.origin {
        RateOrigin::Published(observation) => Some(observation),
        RateOrigin::Projected(_) => None,
    });
    let observation = published.next().unwrap();
    let from = observation.observation_date.add_days(-1);
    observation.status = FixingStatus::Carried { from };
    let source = InputVersion {
        kind: SourceId::new("fixing").unwrap(),
        id: SourceId::new(format!("{}/{from}", observation.index_id.as_str())).unwrap(),
        version: observation.revision,
    };
    let result = |provenance: &Provenance| {
        let request = RequestId::new("test").unwrap();
        carried.price_result(request, provenance.clone(), DataQuality::Valid, &bindings)
    };
    assert!(result(&provenance).is_err());
    let mut with_source = provenance.clone();
    with_source.input_versions.push(source);
    result(&with_source).unwrap();

    let capabilities = swap_pricing_capabilities();
    assert!(capabilities
        .iter()
        .any(|c| c.operation == "pv" && c.status == SwapCapabilityStatus::Supported));
    assert!(capabilities
        .iter()
        .any(|c| c.operation == "quote_sensitivities"
            && c.status == SwapCapabilityStatus::Unsupported));
}

/// The `ois-holiday` swap over other dates, accrual adjustment and observation rules,
/// with that case's valuation curves.
fn overnight_swap(
    start: &str,
    end: &str,
    accrual_adjustment: &str,
    convention: OvernightConvention,
) -> (Value, SwapTerms, CurveSet) {
    let mut source = case("ois-holiday");
    let swap = &mut source["terms"];
    swap["effective_date"] = json!(start);
    swap["maturity_date"] = json!(end);
    swap["floating"]["convention"] = json!(convention);
    for leg in ["/fixed/leg", "/floating/leg"] {
        let leg = swap.pointer_mut(leg).unwrap();
        leg["schedule"]["start_date"] = json!(start);
        leg["schedule"]["end_date"] = json!(end);
        leg["schedule"]["frequency"] = json!("Quarterly");
        leg["schedule"]["end_of_month"] = json!(false);
        leg["dates"]["accrual_adjustment"] = json!(accrual_adjustment);
    }
    for profile in [
        "/fixed/leg/notionals/0",
        "/fixed/rates/0",
        "/floating/leg/notionals/0",
        "/floating/profiles/spreads/0",
        "/floating/profiles/gearings/0",
    ] {
        let entry = swap.pointer_mut(profile).unwrap();
        entry["start"] = json!(start);
        entry["end"] = json!(end);
    }
    let row = fixtures()["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["source_case"] == "ois-holiday")
        .unwrap()
        .clone();
    let curves: Vec<CurveRecipe> = serde_json::from_value(row["curves"].clone()).unwrap();
    let curves = build_curve_set(&curves, &CurveSet::new()).unwrap().curves;
    let swap = terms(&source);
    (source, swap, curves)
}

fn rules(lookback: u32, observation_shift: bool, lockout: u32) -> OvernightConvention {
    OvernightConvention {
        lookback_business_days: lookback,
        observation_shift,
        lockout_business_days: lockout,
    }
}

/// Each floating period's evidence is telescoped or daily, as `telescoped` says, and its
/// cash is the daily product's on the same curve.
fn assert_telescoped(
    (source, terms, curves): &(Value, SwapTerms, CurveSet),
    valuation: &str,
    telescoped: [bool; 4],
) -> SwapValuation {
    let contract = build(terms, &calendars(source));
    let ctx = context(d(valuation));
    let history = history(source, &contract, ctx);
    let inputs = SwapValuationInputs {
        curves,
        fixings: &history,
    };
    let value = price_swap(&contract, &inputs, ctx, publication).unwrap();
    let daily = contract
        .cashflows(ctx, &history, publication, |request| {
            forecast_from_curve(request, terms.currency, curves)
                .map(|(rate, _)| rate)
                .map_err(|error| CashflowError::InvalidTerms {
                    field: "projection",
                    reason: error.to_string(),
                })
        })
        .unwrap();
    let id = format!("{} at {valuation}", terms.effective_date);
    assert_eq!(value.cashflows.floating.len(), 4, "{id}");
    for ((coupon, daily), telescoped) in value
        .cashflows
        .floating
        .iter()
        .zip(&daily.floating)
        .zip(telescoped)
    {
        assert_eq!(
            matches!(coupon.evidence, CouponEvidence::TelescopedOvernight(_)),
            telescoped,
            "{id}: {:?}",
            coupon.period.accrual_dates()
        );
        assert!(matches!(daily.evidence, CouponEvidence::Overnight(_)));
        assert!(
            (coupon.amount - daily.amount).abs() < Decimal::new(1, 8),
            "{id}: {} against {}",
            coupon.amount,
            daily.amount
        );
    }
    value
}

#[test]
fn a_tiled_period_after_valuation_is_priced_from_two_curve_points() {
    for convention in [rules(0, false, 0), rules(2, true, 0)] {
        let swap = overnight_swap("2024-04-04", "2025-04-04", "ModifiedFollowing", convention);
        let value = assert_telescoped(&swap, "2024-03-28", [true; 4]);
        // One projection query a period, not one an observation day.
        assert_eq!(value.projection_queries.len(), 4);
        assert_eq!(value.cashflows.rates.len(), 4);
    }
}

#[test]
fn an_overnight_period_that_does_not_tile_or_has_begun_is_compounded_daily() {
    // A lookback without shift, and a lockout, never tile.
    for convention in [rules(2, false, 0), rules(0, false, 2)] {
        let swap = overnight_swap("2024-04-04", "2025-04-04", "ModifiedFollowing", convention);
        assert_telescoped(&swap, "2024-03-28", [false; 4]);
    }
    let plain = rules(0, false, 0);
    // Saturday 4 January 2025 bounds two unadjusted periods.
    let swap = overnight_swap("2024-04-04", "2025-04-04", "Unadjusted", plain);
    assert_telescoped(&swap, "2024-03-28", [true, true, false, false]);
    // Monday 8 April 2024 is a holiday on the observation calendar alone.
    let swap = overnight_swap("2024-04-08", "2025-04-08", "ModifiedFollowing", plain);
    assert_telescoped(&swap, "2024-03-28", [false, true, true, true]);
    // The period being observed, and one whose first observation is on the valuation date.
    let swap = overnight_swap("2024-04-04", "2025-04-04", "ModifiedFollowing", plain);
    assert_telescoped(&swap, "2024-04-10", [false, true, true, true]);
    assert_telescoped(&swap, "2024-04-04", [false, true, true, true]);
}
