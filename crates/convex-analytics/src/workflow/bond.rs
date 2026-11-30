//! Full dated entitled cash yield/Z/discount-margin prices and checked inverses.
use super::*;
use convex_bonds::contracts::{
    BondContract, BondCoupon, BondProjection, BondProjectionContext, BondProjectionPolicy,
};
use convex_bonds::pricing::dated_cash::dated_discount;
use convex_core::{
    cashflows::PaymentDateEntitlement, contracts::ModelMoney, daycounts::DayCountConvention,
    types::Compounding, Currency,
};
use convex_curves::contracts::{
    discount_from_rate, year_fraction, BuiltCurve, CurvePoint, CurveQuery, CurveRole,
};
use convex_math::portable;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

/// Explicit dated-cash yield convention. This is not an inferred Street yield.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct DatedYieldConvention {
    /// Actual context-free settlement-to-payment basis; use PreparedIcmaQuotation for ICMA.
    pub day_count: DayCountConvention,
    /// Annualized yield compounding.
    pub compounding: Compounding,
}
/// Explicit reference role; government benchmark and collateral are distinct.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub enum BondDiscountRole {
    /// Same-currency collateral discounting.
    Collateral,
    /// Exact supplied government benchmark identity.
    Government(String),
}
/// Full native cash prepared from a checked supplied contract. Private state
/// prevents caller-created cash/accrued/face inconsistencies.
#[derive(Debug, Clone)]
pub struct PreparedBondCash {
    contract: BondContract,
    settlement: Date,
    projection: BondProjection,
}
/// Model price with original-face units and exact native projection.
#[derive(Debug, Clone, serde::Serialize)]
pub struct BondValue {
    /// Absolute unrounded entitled-cash PV at settlement.
    pub present_value: ModelMoney,
    /// Clean per100 ORIGINAL face.
    pub clean_per100: f64,
    /// Dirty per100 ORIGINAL face.
    pub dirty_per100: f64,
    /// Actual accrued/rebate per100 ORIGINAL face.
    pub accrued_per100: f64,
    /// Full cash, outstanding principal and original known/forecast evidence.
    pub cash: BondProjection,
    /// Quote/model representation actually used.
    pub basis: BondValueBasis,
}
/// Fixed cash's dated-yield risk per 100 original face at one yield.
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize)]
pub struct BondYieldRisk {
    /// Dirty price per 100 original face at the yield.
    pub dirty_per100: f64,
    /// Minus the dirty price's first derivative in the yield, over the dirty price.
    pub modified_duration: f64,
    /// The dirty price's second derivative in the yield, over the dirty price.
    pub convexity: f64,
    /// Loss per 100 original face for a basis point up in the yield, to first order.
    pub dv01_per100: f64,
}
/// A dirty price per 100 and its first two derivatives in the yield.
#[derive(Debug, Clone, Copy)]
pub(super) struct YieldDerivatives {
    pub(super) dirty_per100: f64,
    pub(super) first_derivative: f64,
    pub(super) second_derivative: f64,
}
impl YieldDerivatives {
    pub(super) fn risk(self) -> WorkflowResult<BondYieldRisk> {
        let Self {
            dirty_per100,
            first_derivative: first,
            second_derivative: second,
        } = self;
        if dirty_per100 <= 0.0 {
            return Err(invalid("yield risk", "positive dirty price required"));
        }
        Ok(BondYieldRisk {
            dirty_per100,
            modified_duration: finite(-first / dirty_per100, "modified duration")?,
            convexity: finite(second / dirty_per100, "convexity")?,
            dv01_per100: finite(-first * 1e-4, "DV01")?,
        })
    }
}
/// Observed representation and discount-spread semantics retained separately.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub enum BondValueBasis {
    /// Full fixed cash at an explicit dated yield.
    DatedYield {
        /// Annualized decimal rate.
        decimal_rate: f64,
        /// Explicit quotation convention.
        convention: DatedYieldConvention,
    },
    /// Full original fixed cash at explicitly supplied contextual ICMA time.
    ContextualIcma {
        /// Original annual decimal quotation rate.
        decimal_rate: f64,
        /// Exact versioned quotation and work policy used.
        convention: super::IcmaYieldConvention,
        /// Original supplied full economic reference mesh, without inference.
        reference_context: super::IcmaReferenceContext,
    },
    /// Complete cash on an exact reference curve plus a continuous annual spread.
    DiscountSpread {
        /// Exact original curve revision.
        curve: CurveKey,
        /// Collateral/government role.
        role: BondDiscountRole,
        /// Fractional annual Z or frozen-projection DM.
        decimal_spread: f64,
        /// True for floating cash, holding forecasts fixed.
        discount_margin: bool,
    },
}
impl PreparedBondCash {
    // Only checked native workout composition can supply hypothetical cash.
    // Kept private to workflow; no caller-created cached state is admitted.
    pub(super) fn workout(
        contract: &BondContract,
        settlement: Date,
        projection: BondProjection,
    ) -> Self {
        Self {
            contract: contract.clone(),
            settlement,
            projection,
        }
    }
    /// Prepare actual fixed/stepped/amortizing/bill/zero cash and entitlement.
    pub fn fixed(
        contract: &BondContract,
        settlement: Date,
        on_payment: PaymentDateEntitlement,
    ) -> WorkflowResult<Self> {
        contract.require_plain_valuation()?;
        Ok(Self {
            contract: contract.clone(),
            settlement,
            projection: contract.fixed_projection(settlement, on_payment)?,
        })
    }
    /// Prepare all floating cash with eligible history and separate exact index
    /// projection. Missing due history fails before any forecast.
    pub fn floating(
        contract: &BondContract,
        context: &BondProjectionContext,
        market: &SuppliedMarket<'_>,
        projection: Option<&CurveKey>,
    ) -> WorkflowResult<Self> {
        contract.require_plain_valuation()?;
        if matches!(contract.terms().coupon, BondCoupon::Fixed) {
            return Err(WorkflowError::NotApplicable(
                "floating preparation requires an actual term or overnight coupon",
            ));
        }
        let mut forecast = |request: &convex_bonds::contracts::ProjectionRequest| {
            let key =
                projection.ok_or_else(|| convex_core::cashflows::CashflowError::InvalidTerms {
                    field: "projection",
                    reason: "missing supplied projection source".into(),
                })?;
            let curve = market.curves.get(key).map_err(|e| {
                convex_core::cashflows::CashflowError::InvalidTerms {
                    field: "projection",
                    reason: e.to_string(),
                }
            })?;
            crate::bond_contract::project_from_curve(request, contract.terms().currency, curve)
        };
        let requirements = with_publications(market.publications, |p| {
            contract.fixing_requirements(context.settlement, context.on_payment, p)
        })?;
        market.publications.require(&requirements)?;
        let resolution = resolve_requirements(&requirements, market.fixings, context.fixing)?;
        if !resolution.projected.is_empty() {
            let key =
                projection.ok_or(WorkflowError::MissingInput(vec![MissingInput::Projection]))?;
            market.curves.get(key)?;
        }
        let projection = contract.project(
            context,
            market.fixings,
            market.publications.callback(),
            BondProjectionPolicy::Supplied(&mut forecast),
        )?;
        Ok(Self {
            contract: contract.clone(),
            settlement: context.settlement,
            projection,
        })
    }
    /// Complete original checked economics.
    pub fn contract(&self) -> &BondContract {
        &self.contract
    }
    /// Actual settlement boundary.
    pub fn settlement(&self) -> Date {
        self.settlement
    }
    /// Full native expected cash. Projection is not recorded payment.
    pub fn cashflows(&self) -> &BondProjection {
        &self.projection
    }
    /// Exact original face used by monetary quantity scaling.
    pub fn face_value(&self) -> Decimal {
        self.contract.terms().face_value
    }
    /// Actual currency from contract terms.
    pub fn currency(&self) -> Currency {
        self.contract.terms().currency
    }
    pub(super) fn fixed_yield(&self) -> WorkflowResult<()> {
        if !matches!(self.contract.terms().coupon, BondCoupon::Fixed) {
            return Err(WorkflowError::NotApplicable("floating cash has no contractual bond yield; use frozen-projection discount margin"));
        }
        Ok(())
    }
    pub(super) fn monotone(&self) -> WorkflowResult<bool> {
        let flows = self.projection.cashflows()?;
        if flows.iter().any(|c| c.amount < Decimal::ZERO) {
            return Err(WorkflowError::Unsupported(
                "mixed-sign cash needs a complete multiple-root inverse model",
            ));
        }
        Ok(flows
            .iter()
            .any(|c| c.date > self.settlement && c.amount > Decimal::ZERO))
    }
    pub(super) fn price(
        &self,
        mut discount: impl FnMut(Date) -> WorkflowResult<f64>,
        basis: BondValueBasis,
    ) -> WorkflowResult<BondValue> {
        let number = |v: Decimal| decimal_to_f64(v, "cash");
        let mut pv = 0.0;
        for cash in self.projection.cashflows()? {
            let df = discount(cash.date)?;
            if df <= 0.0 {
                return Err(invalid("discount", "positive finite factor required"));
            }
            pv = finite(
                pv + number(cash.amount)? * finite(df, "discount")?,
                "bond PV",
            )?;
        }
        let face = number(self.face_value())?;
        let accrued = finite(number(self.projection.accrued)? / face * 100.0, "accrued")?;
        let dirty = finite(pv / face * 100.0, "dirty price")?;
        Ok(BondValue {
            present_value: crate::quote_risk::risk_reference_pv(pv, self.currency())?,
            clean_per100: finite(dirty - accrued, "clean price")?,
            dirty_per100: dirty,
            accrued_per100: accrued,
            cash: self.projection.clone(),
            basis,
        })
    }
    /// Full actual fixed-cash quotation, including separate principal steps.
    pub fn price_yield(
        &self,
        decimal_rate: f64,
        convention: DatedYieldConvention,
    ) -> WorkflowResult<BondValue> {
        self.check_dated_yield(decimal_rate)?;
        self.price(
            |date| {
                let t = self.yield_years(date, convention.day_count)?;
                Ok(discount_from_rate(decimal_rate, t, convention.compounding)?)
            },
            BondValueBasis::DatedYield {
                decimal_rate,
                convention,
            },
        )
    }
    /// The same cash's dated-yield risk at `decimal_rate`: [`Self::price_yield`]'s dirty
    /// price and its analytic first and second derivatives in the yield, each payment
    /// discounted on the same times by convex-bonds' `dated_discount`.
    pub fn yield_risk(
        &self,
        decimal_rate: f64,
        convention: DatedYieldConvention,
    ) -> WorkflowResult<BondYieldRisk> {
        self.yield_derivatives(decimal_rate, convention)?.risk()
    }
    pub(super) fn yield_derivatives(
        &self,
        decimal_rate: f64,
        convention: DatedYieldConvention,
    ) -> WorkflowResult<YieldDerivatives> {
        self.check_dated_yield(decimal_rate)?;
        let (mut present_value, mut first, mut second) = (0.0, 0.0, 0.0);
        for cash in self.projection.cashflows()? {
            let amount = decimal_to_f64(cash.amount, "cash")?;
            let t = self.yield_years(cash.date, convention.day_count)?;
            let discount = dated_discount(decimal_rate, t, convention.compounding)
                .map_err(|e| invalid("yield risk", e.to_string()))?;
            present_value = finite(present_value + amount * discount.factor, "bond PV")?;
            first = finite(
                first + amount * discount.first_derivative,
                "first derivative",
            )?;
            second = finite(
                second + amount * discount.second_derivative,
                "second derivative",
            )?;
        }
        let per100 = 100.0 / decimal_to_f64(self.face_value(), "face")?;
        Ok(YieldDerivatives {
            dirty_per100: finite(present_value * per100, "dirty price")?,
            first_derivative: finite(first * per100, "first derivative")?,
            second_derivative: finite(second * per100, "second derivative")?,
        })
    }
    /// Fixed cash, and a finite annual decimal yield within +/-10.
    fn check_dated_yield(&self, decimal_rate: f64) -> WorkflowResult<()> {
        self.fixed_yield()?;
        if !decimal_rate.is_finite() || decimal_rate.abs() > 10.0 {
            return Err(invalid(
                "yield",
                "finite annual decimal rate within +/-10 required",
            ));
        }
        Ok(())
    }
    /// Years from settlement to a payment under a dated yield's day count; none on the
    /// settlement date.
    fn yield_years(&self, date: Date, day_count: DayCountConvention) -> WorkflowResult<f64> {
        if date == self.settlement {
            Ok(0.0)
        } else {
            Ok(year_fraction(self.settlement, date, day_count)?)
        }
    }
    /// Z-spread for fixed cash; frozen-projection discount margin for floating
    /// cash. ACT/365F continuous spread uses the actual settlement horizon.
    pub fn price_spread(
        &self,
        reference: &BuiltCurve,
        role: BondDiscountRole,
        decimal_spread: f64,
    ) -> WorkflowResult<BondValue> {
        if !decimal_spread.is_finite() || decimal_spread.abs() > 1.0 {
            return Err(invalid(
                "spread",
                "finite fractional annual spread within +/-1 required",
            ));
        }
        let matches = match (&role, &reference.recipe().role) {
            (
                BondDiscountRole::Collateral,
                CurveRole::Discount {
                    collateral_currency,
                },
            ) => *collateral_currency == self.currency(),
            (BondDiscountRole::Government(expected), CurveRole::Government { benchmark_id }) => {
                expected == benchmark_id
            }
            _ => false,
        };
        if !matches || reference.recipe().currency != self.currency() {
            return Err(invalid(
                "bond reference",
                "exact currency and financial role required",
            ));
        }
        let df = |date| {
            Ok::<_, WorkflowError>(
                reference
                    .query(&CurveQuery::DiscountFactor {
                        point: CurvePoint::Date(date),
                    })?
                    .value,
            )
        };
        let anchor = df(self.settlement)?;
        self.price(
            |date| {
                let t = if date == self.settlement {
                    0.0
                } else {
                    year_fraction(self.settlement, date, DayCountConvention::Act365Fixed)?
                };
                finite(
                    df(date)? / anchor * portable::exp(-decimal_spread * t),
                    "spread discount",
                )
            },
            BondValueBasis::DiscountSpread {
                curve: reference.recipe().key.clone(),
                role,
                decimal_spread,
                discount_margin: !matches!(self.contract.terms().coupon, BondCoupon::Fixed),
            },
        )
    }
}
