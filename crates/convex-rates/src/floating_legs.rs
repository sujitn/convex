//! Two floating legs priced through the shared leg engine, for basis and cross-currency swaps:
//! each leg as a swap with a zero fixed leg, their fixings frozen and resolved together.

use std::collections::BTreeMap;

use convex_core::{
    cashflows::{CashflowError, DatedValue},
    contracts::{ExactDecimal, IndexId, ModelMoney, Money, UtcTimestamp},
    fixings::{FixingRequirement, MAX_FIXING_REQUIREMENTS},
    Currency, Date,
};
use rust_decimal::Decimal;

use crate::{
    basis::{BasisLegCalendars, BasisLegValuation},
    invalid,
    pricing::{finite, SwapValuation, SwapValuationInputs},
    CashflowContext, FixedLegTerms, FloatingLegTerms, SwapCalendars, SwapContract, SwapError,
};

// The existing leg engine is housed in SwapContract. A private zero fixed coupon
// on that same leg's actual coverage provides its validation/annuity machinery.
// It is never a market input, actual cashflow or reported pricing leg.
// All economically nonzero cash comes unchanged from the shared floating engine.
pub(crate) fn zero_fixed_leg(leg: &FloatingLegTerms) -> Result<FixedLegTerms, SwapError> {
    let notionals = &leg.leg().notionals;
    let (Some(first), Some(last)) = (notionals.first(), notionals.last()) else {
        return Err(invalid("notional", "missing leg profile"));
    };
    Ok(FixedLegTerms {
        leg: leg.leg().clone(),
        rates: vec![DatedValue {
            start: first.start,
            end: last.end,
            value: Decimal::ZERO,
        }],
    })
}

/// A floating leg's resources as its adapter swap's: the fixed leg shares its dates.
pub(crate) fn leg_calendars(calendars: BasisLegCalendars<'_>) -> SwapCalendars<'_> {
    SwapCalendars {
        fixed: calendars.leg,
        floating: calendars.leg,
        reset: calendars.reset,
        fixing: calendars.fixing,
        observation: calendars.observation,
    }
}

/// Both legs' fixing requirements, one per index and date, with one publication time each.
pub(crate) fn two_leg_requirements<P>(
    [pay, receive]: [&SwapContract; 2],
    context: CashflowContext,
    mut publication: P,
) -> Result<Vec<FixingRequirement>, SwapError>
where
    P: FnMut(&IndexId, Date) -> Result<UtcTimestamp, CashflowError>,
{
    merged([
        pay.fixing_requirements(context, &mut publication)?,
        receive.fixing_requirements(context, &mut publication)?,
    ])
}

/// Two legs' requirements as one list in index and date order, a shared fixing once.
fn merged(legs: [Vec<FixingRequirement>; 2]) -> Result<Vec<FixingRequirement>, SwapError> {
    let mut requirements = BTreeMap::new();
    for r in legs.into_iter().flatten() {
        let key = (r.index_id.clone(), r.observation_date);
        if requirements.len() >= crate::MAX_SWAP_TERMS && !requirements.contains_key(&key) {
            return Err(CashflowError::BoundExceeded("two-leg fixing requirements").into());
        }
        if let Some(old) = requirements.insert(key, r.clone()) {
            if old != r {
                return Err(invalid(
                    "publication",
                    "the legs' publication times for one fixing differ",
                ));
            }
        }
    }
    Ok(requirements.into_values().collect())
}

/// Freeze the publication of each fixing `price_swap` asks for, once across both legs, and
/// resolve their history together before either leg is forecast. An overnight period priced
/// from two curve points asks for one, not one a day. Returns the frozen times' lookup.
pub(crate) fn frozen_publications<P>(
    [pay, receive]: [&SwapContract; 2],
    inputs: &SwapValuationInputs<'_>,
    context: CashflowContext,
    mut publication: P,
) -> Result<impl Fn(&IndexId, Date) -> Result<UtcTimestamp, CashflowError>, SwapError>
where
    P: FnMut(&IndexId, Date) -> Result<UtcTimestamp, CashflowError>,
{
    let mut publications = BTreeMap::new();
    let mut freeze = |index: &IndexId, at: Date| {
        if let Some(t) = publications.get(&(index.clone(), at)) {
            return Ok(*t);
        }
        let t = publication(index, at)?;
        publications.insert((index.clone(), at), t);
        Ok(t)
    };
    let requirements = merged([
        pay.priced_requirements(context, &mut freeze)?,
        receive.priced_requirements(context, &mut freeze)?,
    ])?;
    let mut missing = Vec::new();
    for chunk in requirements.chunks(MAX_FIXING_REQUIREMENTS) {
        missing.extend(
            inputs
                .fixings
                .resolve(chunk, context.fixings)?
                .missing()
                .iter()
                .cloned(),
        );
    }
    if !missing.is_empty() {
        return Err(CashflowError::MissingFixings(missing).into());
    }
    Ok(move |index: &IndexId, at: Date| {
        publications
            .get(&(index.clone(), at))
            .copied()
            .ok_or_else(|| CashflowError::InvalidTerms {
                field: "publication",
                reason: "no publication time was frozen for this fixing".into(),
            })
    })
}

/// A floating leg's valuation from its adapter swap's, signed for its side: the paid leg's
/// cash, discounted coupons, accrued and PV are negative.
pub(crate) fn signed_leg(
    mut v: SwapValuation,
    sign: f64,
    currency: Currency,
) -> Result<BasisLegValuation, SwapError> {
    let exact_sign = if sign < 0.0 {
        -Decimal::ONE
    } else {
        Decimal::ONE
    };
    for c in &mut v.cashflows.floating {
        c.signed_amount = c
            .signed_amount
            .checked_mul(exact_sign)
            .ok_or(CashflowError::Arithmetic("signed leg cash"))?;
    }
    for c in &mut v.floating {
        c.present_value = ModelMoney::new(finite(c.present_value.value().get() * sign)?, currency);
    }
    let accrued = v
        .floating_accrued
        .value()
        .decimal()
        .checked_mul(exact_sign)
        .ok_or(CashflowError::Arithmetic("signed leg accrued"))?;
    Ok(BasisLegValuation {
        present_value: ModelMoney::new(
            finite(v.floating_present_value.value().get() * sign)?,
            currency,
        ),
        accrued: Money::new(ExactDecimal::new(accrued), currency),
        cashflows: v.cashflows.floating,
        rates: v.cashflows.rates,
        discounted: v.floating,
        projection_queries: v.projection_queries,
        valuation_discount: v.valuation_discount,
        consumed_curves: v.consumed_curves,
    })
}
