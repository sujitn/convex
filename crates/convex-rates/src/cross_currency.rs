//! Cross-currency basis swaps and FX forwards on two currencies' curves under one collateral.
//!
//! Each leg of a cross-currency basis swap is a floating leg in its own currency, discounted on
//! its own curve under the swap's collateral. Principal is exchanged as CARR's terms date it: on
//! the start date and the maturity date, and on a resetting leg the change in its notional on
//! each roll date, its adjusted accrual start. Interest keeps its payment lag. Only the
//! collateral currency's leg may reset, to the other leg's notional at the FX forward for each
//! period's start; a reset on the other leg needs a model of the FX rate and its basis.
//!
//! The legs are compared at the start date, where their notionals are equal by construction,
//! so no FX rate is needed. Every value is per unit of the leg's starting notional.

use std::collections::BTreeMap;

use convex_core::{
    cashflows::{CashRounding, CashflowError},
    contracts::{FiniteF64, IndexId, ModelDecimalRate, TradeId, UtcTimestamp, Version},
    fixings::FixingRequirement,
    Currency, Date,
};
use convex_curves::contracts::{
    BuiltCurve, CurveKey, CurvePoint, CurveQuery, CurveQueryValue, CurveRecipe, CurveRole, CurveSet,
};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use crate::{
    basis::{BasisLegCalendars, BasisLegValuation, BasisSwapCalendars},
    date,
    floating_legs::{
        frozen_publications, leg_calendars, signed_leg, two_leg_requirements, zero_fixed_leg,
    },
    invalid,
    pricing::{
        consumed_curves, finite, model_rate, number, price_swap, spread_profiles, unrounded,
        SwapParQuotes, SwapValuation, SwapValuationInputs,
    },
    CashflowContext, CollateralTerms, FloatingLegTerms, ProjectionRequest, ReferencePin,
    SwapContract, SwapError, SwapSide, SwapTerms,
};

/// How a cross-currency leg's notional moves over its life.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum LegNotional {
    /// The starting notional throughout.
    Constant,
    /// Reset on each roll date to the other leg's notional at the FX forward for that date.
    ResetsToFxForward,
}

/// One floating leg of a cross-currency basis swap.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct CrossCurrencyLegTerms {
    /// The leg's cash currency.
    pub currency: Currency,
    /// Dates, index, spread and projection. Its notional profile is one constant starting
    /// notional, and every value is per unit of it.
    pub floating: FloatingLegTerms,
    /// This currency's cash discounted under the swap's collateral.
    pub discount_curve: CurveKey,
    /// Constant, or reset to the FX forward on the collateral currency's leg only.
    pub notional: LegNotional,
}

/// The collateral agreement of a cross-currency swap, in one of its legs' currencies.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct CrossCurrencyCollateral {
    /// Exact caller-resolved collateral agreement version.
    pub agreement: ReferencePin,
    /// The collateral currency: one of the two legs' currencies.
    pub currency: Currency,
}

/// A cross-currency basis swap: two floating legs in two currencies, with principal exchanged.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct CrossCurrencyBasisSwapTerms {
    /// Economic schema version, exactly 1.
    pub schema_version: u32,
    /// Actual caller-assigned trade identity.
    pub trade_id: TradeId,
    /// Immutable economic revision.
    pub version: Version,
    /// Shared unadjusted start date, when the starting notionals are exchanged.
    pub effective_date: Date,
    /// Shared unadjusted maturity, when the final notionals are returned.
    pub maturity_date: Date,
    /// The leg paid.
    pub pay: CrossCurrencyLegTerms,
    /// The leg received.
    pub receive: CrossCurrencyLegTerms,
    /// The agreement both legs are discounted under.
    pub collateral: CrossCurrencyCollateral,
}

/// Checked two-currency contract. Each leg is priced through the shared floating leg engine at
/// one unit of constant notional.
#[derive(Debug, Clone)]
pub struct CrossCurrencyBasisSwapContract {
    terms: CrossCurrencyBasisSwapTerms,
    pay: SwapContract,
    receive: SwapContract,
    start_date: Date,
}

impl CrossCurrencyBasisSwapTerms {
    /// Build both legs' schedules and reset or observation plans.
    pub fn build(
        self,
        calendars: &BasisSwapCalendars<'_>,
    ) -> Result<CrossCurrencyBasisSwapContract, SwapError> {
        if self.pay.currency == self.receive.currency {
            return Err(invalid(
                "currency",
                "a cross-currency swap's legs are in two currencies",
            ));
        }
        if self.collateral.currency != self.pay.currency
            && self.collateral.currency != self.receive.currency
        {
            return Err(invalid(
                "collateral",
                "the collateral currency must be one leg's",
            ));
        }
        for leg in [&self.pay, &self.receive] {
            if leg.notional == LegNotional::ResetsToFxForward
                && leg.currency != self.collateral.currency
            {
                return Err(SwapError::Unsupported {
                    feature: "notional reset",
                    reason: "only the collateral currency's leg resets without a model of the FX rate and its basis",
                });
            }
            if leg.floating.leg().rounding != CashRounding::Unrounded {
                return Err(SwapError::Unsupported {
                    feature: "rounded cross-currency cash",
                    reason: "each leg is valued per unit of its notional, and a resetting leg's notional is a forecast, so there is no cash amount to round",
                });
            }
            if !matches!(leg.floating.leg().notionals.as_slice(), [n] if n.value > Decimal::ZERO) {
                return Err(invalid(
                    "notional",
                    "a cross-currency leg states one constant positive starting notional",
                ));
            }
        }
        let pay = self.leg_contract(&self.pay, calendars.pay)?;
        let receive = self.leg_contract(&self.receive, calendars.receive)?;
        let start_date = first_accrual_start(&pay)?;
        if first_accrual_start(&receive)? != start_date {
            return Err(invalid(
                "effective_date",
                "both legs start accruing, and exchange their notionals, on one date",
            ));
        }
        Ok(CrossCurrencyBasisSwapContract {
            terms: self,
            pay,
            receive,
            start_date,
        })
    }

    // The leg at one unit of notional, under the swap's collateral and its own discount curve.
    fn leg_contract(
        &self,
        leg: &CrossCurrencyLegTerms,
        calendars: BasisLegCalendars<'_>,
    ) -> Result<SwapContract, SwapError> {
        let mut floating = leg.floating.clone();
        for notional in &mut floating.leg_mut().notionals {
            notional.value = Decimal::ONE;
        }
        SwapContract::new(
            SwapTerms {
                schema_version: self.schema_version,
                trade_id: self.trade_id.clone(),
                version: self.version,
                currency: leg.currency,
                side: SwapSide::PayFixed,
                effective_date: self.effective_date,
                maturity_date: self.maturity_date,
                fixed: zero_fixed_leg(&floating)?,
                floating,
                collateral: CollateralTerms {
                    agreement: self.collateral.agreement.clone(),
                    currency: self.collateral.currency,
                    discount_curve: leg.discount_curve.clone(),
                },
            },
            &leg_calendars(calendars),
        )
    }
}

fn first_accrual_start(leg: &SwapContract) -> Result<Date, SwapError> {
    leg.floating_coupons()
        .first()
        .map(|coupon| coupon.period().accrual_dates().0)
        .ok_or_else(|| invalid("schedule", "a leg without coupons"))
}

impl CrossCurrencyBasisSwapContract {
    /// Original two-leg economics.
    pub fn terms(&self) -> &CrossCurrencyBasisSwapTerms {
        &self.terms
    }

    /// The adjusted start date: both legs' first accrual start and notional exchange.
    pub fn start_date(&self) -> Date {
        self.start_date
    }

    /// Both legs' complete fixing requirements, before any curve is consulted.
    pub fn fixing_requirements<P>(
        &self,
        context: CashflowContext,
        publication: P,
    ) -> Result<Vec<FixingRequirement>, SwapError>
    where
        P: FnMut(&IndexId, Date) -> Result<UtcTimestamp, CashflowError>,
    {
        two_leg_requirements([&self.pay, &self.receive], context, publication)
    }

    /// The paid leg's observations by the valuation date, then the received leg's, each in
    /// date order ([`SwapContract::observed_requests`]).
    pub fn observed_requests<P>(
        &self,
        context: CashflowContext,
        mut publication: P,
    ) -> Result<Vec<ProjectionRequest>, SwapError>
    where
        P: FnMut(&IndexId, Date) -> Result<UtcTimestamp, CashflowError>,
    {
        let mut requests = self.pay.observed_requests(context, &mut publication)?;
        requests.extend(self.receive.observed_requests(context, &mut publication)?);
        Ok(requests)
    }
}

/// A resetting leg's notional for one period, per unit of its starting notional.
#[derive(Debug, Clone, Serialize)]
pub struct NotionalReset {
    /// The period's adjusted accrual start, when its notional is set.
    pub date: Date,
    /// The FX forward for the date over that for the start date:
    /// [P_other(date) / P_own(date)] / [P_other(start) / P_own(start)].
    pub factor: FiniteF64,
    /// The leg's own discount factor at the date.
    pub own_discount: CurveQueryValue,
    /// The other leg's discount factor at the date.
    pub other_discount: CurveQueryValue,
}

/// One principal exchange, per unit of the leg's starting notional.
#[derive(Debug, Clone, Serialize)]
pub struct PrincipalExchange {
    /// The exchange date: the start date, a roll date or the maturity date.
    pub date: Date,
    /// Signed amount: paid at the start and received at maturity on the received leg.
    pub amount: FiniteF64,
    /// Discount factor over the valuation date's on the leg's curve.
    pub discount_ratio: FiniteF64,
    /// The discount factor queried.
    pub query: CurveQueryValue,
}

/// One leg's value at the start date, its coupons and its principal exchanges.
#[derive(Debug, Clone, Serialize)]
pub struct CrossCurrencyLegValuation {
    /// The leg's cash currency.
    pub currency: Currency,
    /// Signed value at the start date per unit of starting notional, principal included: its
    /// coupons at their notional factors over the leg's discount factor at the start date.
    /// The paid leg's is negative.
    pub start_value: FiniteF64,
    /// Positive start-date value of one unit of decimal spread per unit of starting notional.
    pub spread_annuity: FiniteF64,
    /// A resetting leg's notional for each period; empty for a constant leg.
    pub notional_resets: Vec<NotionalReset>,
    /// Signed principal exchanges, netted on each date.
    pub principal: Vec<PrincipalExchange>,
    /// Coupons at one unit of constant notional: cash, rates, discounting and curves.
    pub coupons: BasisLegValuation,
}

/// Par spreads on either leg, or why there is none.
#[derive(Debug, Clone, Serialize)]
pub enum CrossCurrencyParQuotes {
    /// Allow-negative cash with positive spread exposure on both legs.
    Available {
        /// Uniform paid-leg decimal spread that makes the swap worth nothing.
        pay_spread: ModelDecimalRate,
        /// Uniform received-leg decimal spread that makes the swap worth nothing.
        receive_spread: ModelDecimalRate,
        /// Additive shift to every paid spread step that makes the swap worth nothing.
        pay_spread_shift: ModelDecimalRate,
        /// Additive shift to every received spread step that makes the swap worth nothing.
        receive_spread_shift: ModelDecimalRate,
    },
    /// No inverse for a leg that rejects negative coupons or has no spread exposure left.
    Unavailable {
        /// Why the analytic inverse does not apply.
        reason: &'static str,
    },
}

/// A cross-currency basis swap valued at its start date per unit of notional.
#[derive(Debug, Clone, Serialize)]
pub struct CrossCurrencyBasisSwapValuation {
    /// Original terms.
    pub terms: CrossCurrencyBasisSwapTerms,
    /// Supplied cash and history context.
    pub context: CashflowContext,
    /// The adjusted start date both legs are compared at.
    pub start_date: Date,
    /// The received leg's start value less the paid leg's, per unit of starting notional.
    pub start_value: FiniteF64,
    /// The leg paid.
    pub pay: CrossCurrencyLegValuation,
    /// The leg received.
    pub receive: CrossCurrencyLegValuation,
    /// Par spreads on either leg.
    pub par: CrossCurrencyParQuotes,
}

impl CrossCurrencyBasisSwapValuation {
    /// The uniform decimal spread on `currency`'s leg, paid or received, that makes the swap
    /// worth nothing.
    ///
    /// # Errors
    ///
    /// When neither leg pays `currency`, or the swap has no par spreads.
    pub fn par_spread(&self, currency: Currency) -> Result<ModelDecimalRate, SwapError> {
        let CrossCurrencyParQuotes::Available {
            pay_spread,
            receive_spread,
            ..
        } = &self.par
        else {
            return Err(SwapError::Unsupported {
                feature: "cross-currency par spread",
                reason: "a leg rejects negative coupons or has no spread exposure left",
            });
        };
        if currency == self.pay.currency {
            Ok(*pay_spread)
        } else if currency == self.receive.currency {
            Ok(*receive_spread)
        } else {
            Err(invalid("currency", "neither leg pays this currency"))
        }
    }
}

/// Value both legs at the start date. Publication times are frozen once per index and date,
/// and both histories are resolved before either leg is forecast. A swap that started before
/// the valuation date is refused: its value needs the FX rate its notionals were exchanged at.
pub fn price_cross_currency_basis_swap<P>(
    contract: &CrossCurrencyBasisSwapContract,
    inputs: &SwapValuationInputs<'_>,
    context: CashflowContext,
    publication: P,
) -> Result<CrossCurrencyBasisSwapValuation, SwapError>
where
    P: FnMut(&IndexId, Date) -> Result<UtcTimestamp, CashflowError>,
{
    if contract.start_date < context.fixings.valuation_date {
        return Err(SwapError::Unsupported {
            feature: "started cross-currency swap",
            reason: "its value needs the FX rate its notionals were exchanged at",
        });
    }
    let frozen = frozen_publications(
        [&contract.pay, &contract.receive],
        inputs,
        context,
        publication,
    )?;
    let terms = &contract.terms;
    let pay = LegParts::new(
        &terms.pay,
        price_swap(&contract.pay, inputs, context, &frozen)?,
        &terms.receive.discount_curve,
        contract.start_date,
        inputs.curves,
    )?;
    let receive = LegParts::new(
        &terms.receive,
        price_swap(&contract.receive, inputs, context, &frozen)?,
        &terms.pay.discount_curve,
        contract.start_date,
        inputs.curves,
    )?;
    // Each leg's own analytic inverse decides linearity; the reset factors are positive.
    let is_linear = |leg: &LegParts| {
        matches!(leg.coupons.par, SwapParQuotes::Available { .. }) && leg.annuity > 0.0
    };
    let net = receive.value - pay.value;
    let par = if is_linear(&pay) && is_linear(&receive) {
        CrossCurrencyParQuotes::Available {
            pay_spread: model_rate((net + pay.spread_value) / pay.annuity)?,
            receive_spread: model_rate((receive.spread_value - net) / receive.annuity)?,
            pay_spread_shift: model_rate(net / pay.annuity)?,
            receive_spread_shift: model_rate(-net / receive.annuity)?,
        }
    } else {
        CrossCurrencyParQuotes::Unavailable {
            reason: "requires Allow-negative cash and positive remaining exposure on both legs",
        }
    };
    Ok(CrossCurrencyBasisSwapValuation {
        terms: terms.clone(),
        context,
        start_date: contract.start_date,
        start_value: finite(net)?,
        pay: pay.valuation(&terms.pay, -1.0)?,
        receive: receive.valuation(&terms.receive, 1.0)?,
        par,
    })
}

// One leg's start-date value, received, with what it is made of.
struct LegParts {
    coupons: SwapValuation,
    value: f64,
    annuity: f64,
    spread_value: f64,
    resets: Vec<NotionalReset>,
    principal: Vec<PrincipalExchange>,
}

impl LegParts {
    fn new(
        leg: &CrossCurrencyLegTerms,
        coupons: SwapValuation,
        other_discount: &CurveKey,
        start: Date,
        curves: &CurveSet,
    ) -> Result<Self, SwapError> {
        let own = curves.get(&leg.discount_curve)?;
        let other = curves.get(other_discount)?;
        let anchor = coupons
            .valuation_discount
            .as_ref()
            .ok_or_else(|| invalid("discount_curve", "a leg with no remaining cash"))?
            .value;
        let start_ratio = discount(own, start)?.value / anchor;
        let fx_ratio = |day| -> Result<(f64, CurveQueryValue, CurveQueryValue), SwapError> {
            let (mine, theirs) = (discount(own, day)?, discount(other, day)?);
            Ok((theirs.value / mine.value, mine, theirs))
        };
        let resetting = leg.notional == LegNotional::ResetsToFxForward;
        let fx_start = if resetting { fx_ratio(start)?.0 } else { 1.0 };
        // The adapter's leg is at one unit of notional.
        let unit = coupons.cashflows.terms.floating.leg();
        let spreads = spread_profiles(unit, &leg.floating.profiles().spreads)?;
        let last = coupons.cashflows.floating.len().saturating_sub(1);
        let (mut value, mut annuity, mut spread_value) = (0.0, 0.0, 0.0);
        let (mut resets, mut principal) = (Vec::new(), Vec::new());
        let mut exchanges = BTreeMap::new();
        for (k, (cash, paid)) in coupons
            .cashflows
            .floating
            .iter()
            .zip(&coupons.floating)
            .enumerate()
        {
            let (accrual_start, accrual_end) = cash.period.accrual_dates();
            let factor = if resetting {
                let (ratio, own_discount, other_discount) = fx_ratio(accrual_start)?;
                let factor = ratio / fx_start;
                resets.push(NotionalReset {
                    date: accrual_start,
                    factor: finite(factor)?,
                    own_discount,
                    other_discount,
                });
                factor
            } else {
                1.0
            };
            if resetting || k == 0 {
                *exchanges.entry(accrual_start).or_insert(0.0) -= factor;
            }
            if resetting || k == last {
                *exchanges.entry(accrual_end).or_insert(0.0) += factor;
            }
            let ratio = paid.discount_ratio.get();
            value += factor * paid.present_value.value().get();
            annuity += factor * number(cash.year_fraction)? * ratio;
            let spread = spreads.coupon_amount(&cash.period, unrounded(unit, Decimal::ZERO))?;
            spread_value += factor * number(spread)? * ratio;
        }
        for (day, amount) in exchanges {
            if amount == 0.0 {
                continue;
            }
            let query = discount(own, day)?;
            let ratio = query.value / anchor;
            value += amount * ratio;
            principal.push(PrincipalExchange {
                date: day,
                amount: finite(amount)?,
                discount_ratio: finite(ratio)?,
                query,
            });
        }
        let to_start = |x: f64| Ok::<_, SwapError>(finite(x / start_ratio)?.get());
        Ok(Self {
            value: to_start(value)?,
            annuity: to_start(annuity)?,
            spread_value: to_start(spread_value)?,
            resets,
            principal,
            coupons,
        })
    }

    fn valuation(
        self,
        leg: &CrossCurrencyLegTerms,
        sign: f64,
    ) -> Result<CrossCurrencyLegValuation, SwapError> {
        let mut principal = self.principal;
        for exchange in &mut principal {
            exchange.amount = finite(exchange.amount.get() * sign)?;
        }
        Ok(CrossCurrencyLegValuation {
            currency: leg.currency,
            start_value: finite(self.value * sign)?,
            spread_annuity: finite(self.annuity)?,
            notional_resets: self.resets,
            principal,
            coupons: signed_leg(self.coupons, sign, leg.currency)?,
        })
    }
}

// The curve's discount factor, which it guarantees positive and finite.
fn discount(curve: &BuiltCurve, day: Date) -> Result<CurveQueryValue, SwapError> {
    Ok(curve.query(&CurveQuery::DiscountFactor {
        point: CurvePoint::Date(day),
    })?)
}

/// An FX spot rate: units of the quote currency per unit of the base.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct FxSpot {
    /// The pair's base currency.
    pub base: Currency,
    /// The pair's quote currency.
    pub quote: Currency,
    /// Positive units of the quote currency per unit of the base, for the spot date.
    pub rate: f64,
}

impl FxSpot {
    /// Check the spot is a positive finite rate of this pair.
    pub fn validate(&self, base: Currency, quote: Currency) -> Result<(), SwapError> {
        if (self.base, self.quote) != (base, quote) || !self.rate.is_finite() || self.rate <= 0.0 {
            return Err(invalid(
                "spot",
                "a positive finite rate for the forward's own pair",
            ));
        }
        Ok(())
    }
}

/// An FX forward from the spot date, quoted in points.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct FxForwardTerms {
    /// The pair's base currency.
    pub base: Currency,
    /// The pair's quote currency: the rate is units of it per unit of the base.
    pub quote: Currency,
    /// The spot date, from which the points run.
    pub spot_date: Date,
    /// The delivery date, after the spot date.
    pub delivery_date: Date,
    /// Points per unit of the rate: a power of ten, such as 10,000 for EURUSD.
    pub points_scale: u32,
    /// The base currency's cash discounted under the collateral.
    pub base_discount_curve: CurveKey,
    /// The quote currency's cash discounted under the same collateral.
    pub quote_discount_curve: CurveKey,
}

/// An FX forward's model points and the discount factors they read.
#[derive(Debug, Clone, Serialize)]
pub struct FxForwardValuation {
    /// Original terms.
    pub terms: FxForwardTerms,
    /// The spot rate the points run from.
    pub spot: FxSpot,
    /// F = S [P_base(T) / P_base(spot)] / [P_quote(T) / P_quote(spot)].
    pub forward: FiniteF64,
    /// (F - S) times the points scale.
    pub points: FiniteF64,
    /// The base currency's discount factors at the spot and delivery dates.
    pub base_discounts: [CurveQueryValue; 2],
    /// The quote currency's discount factors at the spot and delivery dates.
    pub quote_discounts: [CurveQueryValue; 2],
    /// Both discount curves and their dependencies.
    pub consumed_curves: Vec<CurveRecipe>,
}

const MAX_POINTS_SCALE_EXPONENT: u32 = 8;

impl FxForwardTerms {
    /// Check the pair, its dates and its points scale.
    pub fn validate(&self, valuation_date: Date) -> Result<(), SwapError> {
        date(self.spot_date)?;
        date(self.delivery_date)?;
        if self.base == self.quote {
            return Err(invalid(
                "pair",
                "an FX forward's base and quote currencies differ",
            ));
        }
        if self.spot_date < valuation_date || self.delivery_date <= self.spot_date {
            return Err(invalid(
                "delivery_date",
                "points run from a spot date on or after the valuation date to a later delivery; earlier dates need their own rules",
            ));
        }
        if !(0..=MAX_POINTS_SCALE_EXPONENT).any(|k| 10u32.pow(k) == self.points_scale) {
            return Err(invalid("points_scale", "a power of ten up to 10^8"));
        }
        Ok(())
    }
}

/// Model forward points under covered interest parity on two curves under one collateral.
pub fn price_fx_forward(
    terms: &FxForwardTerms,
    spot: &FxSpot,
    curves: &CurveSet,
    valuation_date: Date,
) -> Result<FxForwardValuation, SwapError> {
    terms.validate(valuation_date)?;
    spot.validate(terms.base, terms.quote)?;
    let base = curves.get(&terms.base_discount_curve)?;
    let quote = curves.get(&terms.quote_discount_curve)?;
    let collateral = |curve: &BuiltCurve, currency| match curve.recipe().role {
        CurveRole::Discount {
            collateral_currency,
        } if curve.recipe().currency == currency => Ok(collateral_currency),
        _ => Err(invalid(
            "discount_curve",
            "each currency's cash discounts on a discount curve in that currency",
        )),
    };
    if collateral(base, terms.base)? != collateral(quote, terms.quote)? {
        return Err(invalid(
            "discount_curve",
            "both currencies' cash discounted under one collateral",
        ));
    }
    let pair = |curve| -> Result<[CurveQueryValue; 2], SwapError> {
        Ok([
            discount(curve, terms.spot_date)?,
            discount(curve, terms.delivery_date)?,
        ])
    };
    let (base_discounts, quote_discounts) = (pair(base)?, pair(quote)?);
    let growth = |d: &[CurveQueryValue; 2]| d[1].value / d[0].value;
    let forward = spot.rate * growth(&base_discounts) / growth(&quote_discounts);
    let points = (forward - spot.rate) * f64::from(terms.points_scale);
    Ok(FxForwardValuation {
        terms: terms.clone(),
        spot: *spot,
        forward: finite(forward)?,
        points: finite(points)?,
        base_discounts,
        quote_discounts,
        consumed_curves: consumed_curves(
            curves,
            [&terms.base_discount_curve, &terms.quote_discount_curve].into_iter(),
        )?,
    })
}
