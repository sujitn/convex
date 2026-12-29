//! Actual product preparation/history preflight and native implied quotations.

use convex_core::Currency;
use convex_core::{
    cashflows::{CashRounding, NegativeCouponPolicy},
    contracts::ExactDecimal,
    fixings::{FixingResolution, FixingSeries, RateOrigin, MAX_FIXING_REQUIREMENTS},
    futures::{FuturesConvexityPolicy, FuturesSettlement, InstrumentPin},
    types::Compounding,
};
use convex_curves::contracts::*;
use convex_rates::{
    basis::{price_basis_swap, BasisParQuotes, BasisSwapContract},
    cross_currency::{
        price_cross_currency_basis_swap, price_fx_forward, CrossCurrencyBasisSwapContract,
        CrossCurrencyParQuotes, FxSpot,
    },
    pricing::{price_swap, SwapParQuotes, SwapValuationInputs},
    FloatingLegTerms, SwapContract,
};
use rust_decimal::{prelude::ToPrimitive, Decimal};

use super::*;
use crate::futures::{
    check_rate, number, price_of_rate, AccrualWindow, FuturesRateObservation, FuturesResult,
};

/// Whether a helper is priced for a solver's trial or for a result. A trial may put rates
/// beyond the limits a result keeps to.
#[derive(Clone, Copy)]
pub(super) enum Pricing {
    Trial,
    Final,
}
impl Pricing {
    /// A result's rates lie within ±100%.
    fn limit(self, value: Decimal, field: &'static str) -> FuturesResult<()> {
        match self {
            Self::Trial => Ok(()),
            Self::Final => check_rate(value, field),
        }
    }
}

pub(super) enum Product {
    MoneyMarket,
    Swap(Box<SwapContract>),
    /// With the window's fixings, which no trial moves.
    RateFuture(AccrualWindow, FixingResolution),
    BasisSwap(Box<BasisSwapContract>),
    CrossCurrencyBasisSwap(Box<CrossCurrencyBasisSwapContract>),
    /// From the recipe's spot.
    FxForward(FxSpot),
}
pub(super) struct PreparedHelper<'a> {
    pub helper: &'a RateCalibrationHelper,
    pub product: Product,
}
pub(super) struct Prepared<'a> {
    pub recipe: &'a RateCurveRecipe,
    pub helpers: Vec<PreparedHelper<'a>>,
}

// Decimal economic profiles and f64 native quotes have separate ingress paths.
// Require exact equality in either decimal-rate or original native units; the
// scale roundtrip can round once differently. No financial tolerance is used.
fn profile_matches_quote(value: Decimal, quote: MarketQuote) -> bool {
    // Parse the exact base-ten representation with correctly rounded f64 ingress;
    // Decimal::to_f64 divides floating limbs and can add another rounding step.
    value.to_string().parse::<f64>().is_ok_and(|rate| {
        quote.decimal_rate().is_ok_and(|q| rate == q)
            || quote.model_rate_quote(rate).is_ok_and(|q| q == quote)
    })
}

fn role_index(
    recipe: &RateCurveRecipe,
    key: &CurveKey,
    index: &str,
) -> Result<(), RateCalibrationError> {
    let fits = if key == &recipe.curve.key {
        matches!(&recipe.curve.role, CurveRole::Projection { index_id } if index_id == index)
    } else {
        recipe
            .overnight_projection
            .as_ref()
            .is_some_and(|p| key == &p.key && p.index_id == index)
    };
    if !fits {
        return Err(invalid(
            "projection",
            "exact fitted index role or explicitly named overnight view required",
        ));
    }
    Ok(())
}
fn swap_mapping(
    recipe: &RateCurveRecipe,
    terms: &convex_rates::SwapTerms,
) -> Result<(), RateCalibrationError> {
    if terms.currency != recipe.curve.currency {
        return Err(invalid("currency", "helper/curve mismatch"));
    }
    match &recipe.curve.role {
        CurveRole::Projection { .. } => role_index(
            recipe,
            terms.floating.projection_curve(),
            terms.floating.index_id().as_str(),
        ),
        CurveRole::Discount { .. } if terms.collateral.discount_curve == recipe.curve.key => {
            if !matches!(terms.floating, FloatingLegTerms::Overnight(_)) {
                return Err(unsupported("discount fitting with a swap requires full OIS and an explicit overnight projection view"));
            }
            role_index(
                recipe,
                terms.floating.projection_curve(),
                terms.floating.index_id().as_str(),
            )
        }
        _ => Err(invalid(
            "mapping",
            "helper must calibrate its declared fitted discount/index role",
        )),
    }
}

/// The fitted curve discounts its currency's cash under the other currency's collateral: the
/// side in the curve's currency discounts on it, the collateral currency's side on a supplied
/// curve. Returns that supplied curve and the collateral currency.
fn foreign_collateral_mapping<'t>(
    recipe: &RateCurveRecipe,
    sides: [(Currency, &'t CurveKey); 2],
) -> Result<(&'t CurveKey, Currency), RateCalibrationError> {
    let curve = &recipe.curve;
    let collateral = curve.foreign_collateral().ok_or_else(|| {
        unsupported(
            "cross-currency helpers fit only a discount curve under another currency's collateral",
        )
    })?;
    let [a, b] = sides;
    let ((own_currency, own_curve), (other_currency, other_curve)) = if a.0 == curve.currency {
        (a, b)
    } else {
        (b, a)
    };
    if own_currency != curve.currency
        || other_currency != collateral
        || own_curve != &curve.key
        || other_curve == &curve.key
    {
        return Err(invalid(
            "cross-currency mapping",
            "the curve's currency discounts on the fitted curve, its collateral's on a supplied curve",
        ));
    }
    Ok((other_curve, collateral))
}

/// The quoted leg's spread is the quote throughout, and both legs' cash is unrounded with
/// negative coupons allowed, so the quote inverts linearly.
fn is_linear_quoted_spread(
    quoted: &FloatingLegTerms,
    legs: [&FloatingLegTerms; 2],
    quote: MarketQuote,
) -> bool {
    let spreads = &quoted.profiles().spreads;
    !spreads.is_empty()
        && spreads
            .iter()
            .all(|v| profile_matches_quote(v.value, quote))
        && legs.iter().all(|l| {
            l.leg().rounding == CashRounding::Unrounded
                && l.leg().negative_coupons == NegativeCouponPolicy::Allow
        })
}

pub(super) fn prepare<'a, P>(
    input: &RateCurveBuildInput<'a>,
    history: &FixingSeries,
    context: RateCalibrationContext,
    publications: &mut Publications,
    missing: &mut Publications,
    callback: &mut P,
) -> Result<Prepared<'a>, RateCalibrationError>
where
    P: FnMut(&IndexId, Date) -> Result<UtcTimestamp, CashflowError>,
{
    let recipe = input.recipe;
    let mut dependencies = std::collections::BTreeSet::new();
    let mut helpers = Vec::new();
    let mut used_alias = false;
    for (helper, resource) in recipe.helpers.iter().zip(input.resources) {
        let mut requirements = Vec::new();
        let product = match (&helper.terms, resource) {
            (RateCalibrationTerms::MoneyMarket(t), RateHelperResources::MoneyMarket(calendar)) => {
                if calendar.pin != &t.calendar || !same_output(&t.curve, recipe) {
                    return Err(invalid(
                        "money market",
                        "exact supplied calendar and fitted curve mapping required",
                    ));
                }
                helper.quote.decimal_rate()?;
                let (start, end, dc) = t.terms.period();
                if start < recipe.curve.reference_date
                    || start >= end
                    || end <= context.cashflows.fixings.valuation_date
                    || end > helper.pillar
                    || !calendar
                        .calendar
                        .try_is_business_day(start)
                        .map_err(convex_core::cashflows::CashflowError::from)?
                    || !calendar
                        .calendar
                        .try_is_business_day(end)
                        .map_err(convex_core::cashflows::CashflowError::from)?
                {
                    return Err(invalid("money market dates", "actual business value/end dates, positive future life and sufficient pillar required"));
                }
                // Date-contextual day counts require a full coupon reference model.
                if !matches!(
                    dc,
                    convex_core::daycounts::DayCountConvention::Act360
                        | convex_core::daycounts::DayCountConvention::Act365Fixed
                        | convex_core::daycounts::DayCountConvention::ActActIsda
                        | convex_core::daycounts::DayCountConvention::Thirty360US
                        | convex_core::daycounts::DayCountConvention::Thirty360E
                ) {
                    return Err(unsupported(
                        "money-market quotation requires a context-free date day count",
                    ));
                }
                if let MoneyMarketTerms::Fra {
                    index_id,
                    fixing_date,
                    settlement_date,
                    settlement,
                    ..
                } = &t.terms
                {
                    role_index(recipe, &t.curve, index_id)?;
                    let expected = match settlement {
                        FraSettlement::AtStart => start,
                        FraSettlement::AtEnd => end,
                    };
                    if *fixing_date > start
                        || *settlement_date != expected
                        || !calendar
                            .calendar
                            .try_is_business_day(*fixing_date)
                            .map_err(convex_core::cashflows::CashflowError::from)?
                    {
                        return Err(invalid("FRA dates", "actual fixing before value date and settlement on its declared boundary required"));
                    }
                    let index = IndexId::new(index_id.clone())
                        .map_err(|e| invalid("FRA index", e.to_string()))?;
                    let expected_publication =
                        freeze(publications, &index, *fixing_date, callback)?;
                    requirements.push(FixingRequirement {
                        index_id: index,
                        observation_date: *fixing_date,
                        expected_publication,
                    });
                }
                dependencies.insert(t.curve.clone());
                Product::MoneyMarket
            }
            (RateCalibrationTerms::Swap(t), RateHelperResources::Swap(calendars)) => {
                swap_mapping(recipe, t)?;
                helper.quote.decimal_rate()?;
                if t.fixed.rates.is_empty()
                    || t.fixed
                        .rates
                        .iter()
                        .any(|v| !profile_matches_quote(v.value, helper.quote))
                    || t.fixed.leg.rounding != CashRounding::Unrounded
                    || t.floating.leg().rounding != CashRounding::Unrounded
                    || t.fixed.leg.negative_coupons != NegativeCouponPolicy::Allow
                    || t.floating.leg().negative_coupons != NegativeCouponPolicy::Allow
                {
                    return Err(unsupported("par-fixed helper requires its original uniform quote, unrounded Allow-negative leg cash"));
                }
                let contract = t.as_ref().clone().build(calendars)?;
                requirements = contract.fixing_requirements(context.cashflows, |i, d| {
                    freeze(publications, i, d, callback)
                })?;
                dependencies.insert(t.collateral.discount_curve.clone());
                dependencies.insert(t.floating.projection_curve().clone());
                Product::Swap(Box::new(contract))
            }
            (RateCalibrationTerms::RateFuture(t), RateHelperResources::RateFuture(calendar)) => {
                if helper.quote.unit != QuoteUnit::FuturePrice100MinusRate
                    || t.contract.currency != recipe.curve.currency
                {
                    return Err(invalid(
                        "future quote",
                        "native price points and exact cash currency required",
                    ));
                }
                t.contract
                    .validate()
                    .map_err(crate::futures::FuturesError::from)?;
                let FuturesSettlement::Rate {
                    accrual, convexity, ..
                } = &t.contract.settlement
                else {
                    return Err(unsupported(
                        "bond futures cannot calibrate a rate projection helper",
                    ));
                };
                if convexity != &FuturesConvexityPolicy::NotAdmitted {
                    return Err(invalid(
                        "future convexity",
                        "a helper's contract states no adjustment of its own: the helper's convexity is the curve's",
                    ));
                }
                check_rate(t.convexity.decimal(), "convexity")?;
                let end = accrual.window().1.date();
                if end <= context.cashflows.fixings.valuation_date || end > helper.pillar {
                    return Err(invalid("future pillar", "future economic end and all quotation horizons must fit the supplied pillar"));
                }
                role_index(recipe, &t.projection_curve, accrual.index().as_str())?;
                if calendar.pin.id != accrual.calendar().id {
                    return Err(invalid(
                        "future calendar",
                        "the calendar the contract names is required",
                    ));
                }
                let window = AccrualWindow::new(accrual, calendar.calendar)?;
                requirements = window.requirements(|i, d| freeze(publications, i, d, callback))?;
                dependencies.insert(t.projection_curve.clone());
                let fixings = history.resolve(&requirements, context.cashflows.fixings)?;
                Product::RateFuture(window, fixings)
            }
            (
                RateCalibrationTerms::BasisSwap {
                    terms: t,
                    quoted_leg,
                },
                RateHelperResources::BasisSwap(calendars),
            ) => {
                if t.currency != recipe.curve.currency
                    || t.collateral.discount_curve == recipe.curve.key
                    || !matches!(recipe.curve.role, CurveRole::Projection { .. })
                {
                    return Err(unsupported("tenor basis calibrates an independent projection against an external discount curve"));
                }
                let fitted = [&t.pay, &t.receive]
                    .into_iter()
                    .filter(|leg| leg.projection_curve() == &recipe.curve.key)
                    .collect::<Vec<_>>();
                if fitted.len() != 1 {
                    return Err(invalid(
                        "basis mapping",
                        "exactly one independently projected leg must use the fitted index",
                    ));
                }
                role_index(
                    recipe,
                    fitted[0].projection_curve(),
                    fitted[0].index_id().as_str(),
                )?;
                helper.quote.decimal_rate()?;
                let quoted = quoted_leg.select(&t.pay, &t.receive);
                if !is_linear_quoted_spread(quoted, [&t.pay, &t.receive], helper.quote) {
                    return Err(unsupported("basis helper requires original uniform quoted-leg spread and unrounded Allow-negative cash"));
                }
                let contract = t.as_ref().clone().build(calendars)?;
                requirements = contract.fixing_requirements(context.cashflows, |i, d| {
                    freeze(publications, i, d, callback)
                })?;
                for key in [
                    &t.collateral.discount_curve,
                    t.pay.projection_curve(),
                    t.receive.projection_curve(),
                ] {
                    dependencies.insert(key.clone());
                }
                Product::BasisSwap(Box::new(contract))
            }
            (
                RateCalibrationTerms::CrossCurrencyBasisSwap {
                    terms: t,
                    quoted_leg,
                },
                RateHelperResources::CrossCurrencyBasisSwap(calendars),
            ) => {
                let (supplied, collateral) = foreign_collateral_mapping(
                    recipe,
                    [&t.pay, &t.receive].map(|l| (l.currency, &l.discount_curve)),
                )?;
                if collateral != t.collateral.currency
                    || [&t.pay, &t.receive]
                        .iter()
                        .any(|l| l.floating.projection_curve() == &recipe.curve.key)
                {
                    return Err(invalid(
                        "cross-currency mapping",
                        "the swap's collateral is the curve's, and neither index projects on it",
                    ));
                }
                helper.quote.decimal_rate()?;
                let legs = [&t.pay.floating, &t.receive.floating];
                if !is_linear_quoted_spread(quoted_leg.select(legs[0], legs[1]), legs, helper.quote)
                {
                    return Err(unsupported("cross-currency helper requires original uniform quoted-leg spread and unrounded Allow-negative cash"));
                }
                let contract = t.as_ref().clone().build(calendars)?;
                if contract.start_date() <= context.cashflows.fixings.valuation_date {
                    return Err(unsupported(
                        "a cross-currency helper starts after the valuation date",
                    ));
                }
                requirements = contract.fixing_requirements(context.cashflows, |i, d| {
                    freeze(publications, i, d, callback)
                })?;
                for key in [
                    supplied,
                    t.pay.floating.projection_curve(),
                    t.receive.floating.projection_curve(),
                ] {
                    dependencies.insert(key.clone());
                }
                Product::CrossCurrencyBasisSwap(Box::new(contract))
            }
            (RateCalibrationTerms::FxForward(t), RateHelperResources::FxForward) => {
                if helper.quote.unit != QuoteUnit::FxForwardPoints {
                    return Err(invalid("quote.unit", "FX forwards are quoted in points"));
                }
                let (supplied, _) = foreign_collateral_mapping(
                    recipe,
                    [
                        (t.base, &t.base_discount_curve),
                        (t.quote, &t.quote_discount_curve),
                    ],
                )?;
                t.validate(context.cashflows.fixings.valuation_date)?;
                let spot = recipe
                    .fx_spot
                    .ok_or_else(|| invalid("fx_spot", "FX forwards run from the recipe's spot"))?;
                dependencies.insert(supplied.clone());
                Product::FxForward(spot)
            }
            _ => {
                return Err(invalid(
                    "resources",
                    "one exact product-matching calendar binding per original helper required",
                ))
            }
        };
        for chunk in requirements.chunks(MAX_FIXING_REQUIREMENTS) {
            for r in history.resolve(chunk, context.cashflows.fixings)?.missing() {
                missing.insert((r.index_id.clone(), r.observation_date), r.clone());
            }
        }
        used_alias |= recipe
            .overnight_projection
            .as_ref()
            .is_some_and(|p| dependencies.contains(&p.key));
        helpers.push(PreparedHelper { helper, product });
    }
    dependencies.remove(&recipe.curve.key);
    if let CalibrationMode::Ufr(settings) = &recipe.curve.calibration {
        dependencies.insert(settings.base.clone());
    }
    if let Some(p) = &recipe.overnight_projection {
        dependencies.remove(&p.key);
        if !used_alias {
            return Err(invalid(
                "overnight projection",
                "unused zero-basis assumption is not a consumed dependency",
            ));
        }
    }
    let declared: std::collections::BTreeSet<_> =
        recipe.curve.dependencies.iter().cloned().collect();
    if declared.len() != recipe.curve.dependencies.len() || declared != dependencies {
        return Err(invalid(
            "dependencies",
            "must exactly match all external helper discount/index versions",
        ));
    }
    Ok(Prepared { recipe, helpers })
}

/// A rate future's price at the rate its `observations` come to, and the convexity it is quoted
/// with.
fn rate_future_valuation(
    helper: &RateCalibrationHelper,
    terms: &RateFutureCalibrationTerms,
    window: &AccrualWindow,
    observations: &[FuturesRateObservation],
    pricing: Pricing,
) -> Result<RateFutureHelperValuation, RateCalibrationError> {
    let totals = window.totals(observations)?;
    let last_projected_end = observations
        .iter()
        .filter(|o| o.origin.is_projected())
        .map(|o| o.rate_end)
        .max();
    let convexity = if last_projected_end.is_some() {
        terms.convexity
    } else {
        ExactDecimal::new(Decimal::ZERO)
    };
    let futures_rate = totals.rate + convexity.decimal();
    pricing.limit(futures_rate, "futures_rate")?;
    let model = MarketQuote {
        value: number(price_of_rate(futures_rate)?)?,
        unit: helper.quote.unit,
    };
    model.validate()?;
    Ok(RateFutureHelperValuation {
        contract: InstrumentPin {
            id: terms.contract.instrument_id.clone(),
            version: terms.contract.stamp.version,
        },
        quote: helper.quote,
        model,
        convexity,
        days: totals.days,
        last_projected_end,
    })
}

pub(super) fn value(
    prepared: &PreparedHelper<'_>,
    curves: &CurveSet,
    history: &FixingSeries,
    context: RateCalibrationContext,
    publications: &Publications,
    evaluations: &mut usize,
    pricing: Pricing,
) -> Result<(MarketQuote, RateHelperValuation), RateCalibrationError> {
    if *evaluations >= MAX_RATE_PRICE_EVALUATIONS {
        return Err(CurveContractError::BoundExceeded("mixed rate helper valuations").into());
    }
    *evaluations += 1;
    let helper = prepared.helper;
    let quote = helper.quote;
    let pubtime = |i: &IndexId, d: Date| publication(publications, i, d);
    let (model, priced) = match (&prepared.product, &helper.terms) {
        (Product::MoneyMarket, RateCalibrationTerms::MoneyMarket(t)) => {
            let (start, end, dc) = t.terms.period();
            let mut origin = None;
            let mut query = None;
            let mut forecast = || -> Result<Decimal, CashflowError> {
                let q = curves
                    .get(&t.curve)
                    .and_then(|c| {
                        c.query(&CurveQuery::ForwardRate {
                            start: CurvePoint::Date(start),
                            end: CurvePoint::Date(end),
                            compounding: Compounding::Simple,
                            day_count: dc,
                        })
                    })
                    .map_err(|e| CashflowError::InvalidTerms {
                        field: "money-market projection",
                        reason: e.to_string(),
                    })?;
                let value = Decimal::from_f64_retain(q.value).ok_or(CashflowError::Arithmetic(
                    "money-market forecast conversion",
                ))?;
                if q.value != 0.0 && value.is_zero() {
                    return Err(CashflowError::Arithmetic("money-market forecast underflow"));
                }
                query = Some(q);
                Ok(value)
            };
            let rate = if let MoneyMarketTerms::Fra {
                index_id,
                fixing_date,
                ..
            } = &t.terms
            {
                let index = IndexId::new(index_id.clone())
                    .map_err(|e| invalid("FRA index", e.to_string()))?;
                let requirements = [FixingRequirement {
                    index_id: index.clone(),
                    observation_date: *fixing_date,
                    expected_publication: pubtime(&index, *fixing_date)?,
                }];
                let r = history
                    .resolve(&requirements, context.cashflows.fixings)?
                    .project(|_| forecast())?
                    .into_iter()
                    .next()
                    .ok_or_else(|| invalid("FRA fixing", "missing resolved observation"))?;
                origin = Some(r.origin);
                r.rate
                    .to_f64()
                    .ok_or_else(|| invalid("FRA quote", "Decimal conversion failed"))?
            } else {
                forecast()?
                    .to_f64()
                    .ok_or_else(|| invalid("deposit quote", "Decimal conversion failed"))?
            };
            let model = quote.model_rate_quote(rate)?;
            (
                model,
                RateHelperValuation::MoneyMarket(Box::new(DatedRateValuation {
                    terms: t.clone(),
                    model,
                    origin,
                    query,
                })),
            )
        }
        (Product::Swap(contract), RateCalibrationTerms::Swap(_)) => {
            let v = price_swap(
                contract,
                &SwapValuationInputs {
                    curves,
                    fixings: history,
                },
                context.cashflows,
                pubtime,
            )?;
            let SwapParQuotes::Available { fixed_rate, .. } = &v.par else {
                return Err(unsupported(
                    "swap helper has no remaining linear par exposure",
                ));
            };
            (
                quote.model_rate_quote(fixed_rate.value().get())?,
                RateHelperValuation::Swap(Box::new(v)),
            )
        }
        (Product::RateFuture(window, fixings), RateCalibrationTerms::RateFuture(t)) => {
            let curve = curves.get(&t.projection_curve)?;
            let observations = window.observations(fixings, |start, end| {
                let (forward, _) = window.forward(curve, start, end)?;
                pricing.limit(forward, "projection_rate")?;
                Ok(forward)
            })?;
            let v = rate_future_valuation(helper, t, window, &observations, pricing)?;
            (v.model, RateHelperValuation::RateFuture(Box::new(v)))
        }
        (Product::BasisSwap(contract), RateCalibrationTerms::BasisSwap { quoted_leg, .. }) => {
            let v = price_basis_swap(
                contract,
                &SwapValuationInputs {
                    curves,
                    fixings: history,
                },
                context.cashflows,
                pubtime,
            )?;
            let BasisParQuotes::Available {
                pay_spread,
                receive_spread,
                ..
            } = &v.par
            else {
                return Err(unsupported(
                    "basis helper has no remaining linear spread exposure",
                ));
            };
            let rate = quoted_leg.select(pay_spread, receive_spread);
            (
                quote.model_rate_quote(rate.value().get())?,
                RateHelperValuation::BasisSwap(Box::new(v)),
            )
        }
        (
            Product::CrossCurrencyBasisSwap(contract),
            RateCalibrationTerms::CrossCurrencyBasisSwap { quoted_leg, .. },
        ) => {
            let v = price_cross_currency_basis_swap(
                contract,
                &SwapValuationInputs {
                    curves,
                    fixings: history,
                },
                context.cashflows,
                pubtime,
            )?;
            let CrossCurrencyParQuotes::Available {
                pay_spread,
                receive_spread,
                ..
            } = &v.par
            else {
                return Err(unsupported(
                    "cross-currency helper has no remaining spread exposure",
                ));
            };
            let rate = quoted_leg.select(pay_spread, receive_spread);
            (
                quote.model_rate_quote(rate.value().get())?,
                RateHelperValuation::CrossCurrencyBasisSwap(Box::new(v)),
            )
        }
        (Product::FxForward(spot), RateCalibrationTerms::FxForward(t)) => {
            let v = price_fx_forward(t, spot, curves, context.cashflows.fixings.valuation_date)?;
            let model = MarketQuote {
                value: v.points.get(),
                unit: quote.unit,
            };
            model.validate()?;
            (model, RateHelperValuation::FxForward(Box::new(v)))
        }
        _ => return Err(invalid("prepared product", "inconsistent admitted helper")),
    };
    Ok((model, priced))
}

pub(super) fn horizon(
    v: &RateHelperValuation,
    helper: &RateCalibrationHelper,
    recipe: &RateCurveRecipe,
) -> Result<(), RateCalibrationError> {
    let mut latest = recipe.curve.reference_date;
    let mut rates = |uses: &[convex_rates::RateUse]| {
        for u in uses {
            if same_output(&u.request.projection_curve, recipe)
                && matches!(u.resolved.origin, RateOrigin::Projected { .. })
            {
                latest = latest.max(u.request.rate_end);
            }
        }
    };
    match v {
        RateHelperValuation::MoneyMarket(v) => {
            if v.query.is_some() {
                latest = latest.max(v.terms.terms.period().1);
            }
        }
        RateHelperValuation::Swap(v) => {
            rates(&v.cashflows.rates);
            for c in v.fixed.iter().chain(&v.floating) {
                if same_output(&c.query.curve, recipe) {
                    latest = latest.max(c.payment_date);
                }
            }
        }
        RateHelperValuation::RateFuture(v) => {
            latest = v.last_projected_end.map_or(latest, |end| latest.max(end))
        }
        RateHelperValuation::BasisSwap(v) => {
            rates(&v.pay.rates);
            rates(&v.receive.rates);
            for c in v.pay.discounted.iter().chain(&v.receive.discounted) {
                if same_output(&c.query.curve, recipe) {
                    latest = latest.max(c.payment_date);
                }
            }
        }
        RateHelperValuation::CrossCurrencyBasisSwap(v) => {
            rates(&v.pay.coupons.rates);
            rates(&v.receive.coupons.rates);
            for leg in [&v.pay, &v.receive] {
                let reads =
                    leg.coupons
                        .discounted
                        .iter()
                        .map(|c| (&c.query, c.payment_date))
                        .chain(leg.principal.iter().map(|p| (&p.query, p.date)))
                        .chain(leg.notional_resets.iter().flat_map(|r| {
                            [(&r.own_discount, r.date), (&r.other_discount, r.date)]
                        }));
                for (query, date) in reads {
                    if same_output(&query.curve, recipe) {
                        latest = latest.max(date);
                    }
                }
            }
        }
        RateHelperValuation::FxForward(v) => latest = latest.max(v.terms.delivery_date),
    }
    if latest > helper.pillar {
        return Err(invalid(
            "helper.pillar",
            format!(
                "{} queries fitted curve through {latest}, after {}",
                helper.id, helper.pillar
            ),
        ));
    }
    Ok(())
}
