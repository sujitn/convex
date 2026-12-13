//! Asset swap spreads of a fixed-coupon bond.
//!
//! An asset swap buyer takes the bond and swaps its cash for a floating rate plus the asset
//! swap spread. The two types differ in the swap's notional:
//!
//! - **Par** ([`ParParAssetSwap`]): the notional is the bond's face, and par less its dirty
//!   price is settled up front.
//! - **Proceeds**, or market ([`ProceedsAssetSwap`]): the notional is the bond's dirty
//!   price, nothing is settled up front, and the notionals are exchanged at maturity.
//!
//! Both are read from one valuation over one swap curve, which projects the floating leg and
//! discounts it. That leg accrues as the bond does ([`Bond::accrual_periods`]): from
//! settlement, on the bond's day count and the face then outstanding, paid when the bond
//! pays. A coupon gone ex-dividend is not the buyer's, so it is not swapped.

mod par_par;
mod proceeds;

pub use par_par::ParParAssetSwap;
pub use proceeds::ProceedsAssetSwap;

use convex_bonds::traits::Bond;
use convex_core::cashflows::MAX_SCHEDULE_PERIODS;
use convex_core::types::{Currency, Date, Price, Spread, SpreadType};
use convex_curves::RateCurveDyn;
use rust_decimal::prelude::{FromPrimitive, ToPrimitive};
use rust_decimal::Decimal;

use crate::error::{AnalyticsError, AnalyticsResult};

/// A bond's cash and the floating leg it is swapped for, valued at settlement on the swap
/// curve per 100 of the bond's original face.
struct AssetSwapPackage {
    /// The value of the cash a holder settling that day is owed.
    bond_value: f64,
    /// The value of a spread of 1% a year on the floating leg at par notional.
    annuity: f64,
    /// The face still to be repaid at settlement, which the dirty price pays for.
    unpaid_face: f64,
    accrued: Decimal,
    currency: Currency,
}

impl AssetSwapPackage {
    fn new<B: Bond + ?Sized>(
        bond: &B,
        swap_curve: &dyn RateCurveDyn,
        settlement: Date,
    ) -> AnalyticsResult<Self> {
        let maturity = bond
            .maturity()
            .ok_or_else(|| invalid("an asset swap needs a maturity, and a perpetual has none"))?;
        if settlement < bond.issue_date() || settlement >= maturity {
            return Err(AnalyticsError::InvalidSettlement {
                settlement: settlement.to_string(),
                maturity: maturity.to_string(),
            });
        }
        let cash_flows = bond.try_cash_flows(settlement)?;
        let accrual_periods = bond.accrual_periods(settlement)?;
        if accrual_periods.is_empty() {
            return Err(invalid("the bond has no coupon left to swap"));
        }
        if cash_flows.len().max(accrual_periods.len()) > MAX_SCHEDULE_PERIODS {
            return Err(invalid(
                "the bond has too many cash flows for an asset swap",
            ));
        }

        let discount = |date: Date| -> AnalyticsResult<f64> {
            let value = swap_curve.discount_factor(swap_curve.date_to_tenor(date)?)?;
            if value.is_finite() && value > 0.0 {
                Ok(value)
            } else {
                Err(invalid("the swap curve's discount factor is not positive"))
            }
        };
        let settlement_discount = discount(settlement)?;
        let per_100 = 100.0 / float(bond.face_value())?;

        let mut bond_value = 0.0;
        for flow in &cash_flows {
            bond_value +=
                float(flow.amount)? * per_100 * discount(flow.date)? / settlement_discount;
        }
        let mut annuity = 0.0;
        for period in &accrual_periods {
            annuity += float(period.outstanding_face)? * per_100 / 100.0
                * float(period.year_fraction)?
                * discount(period.payment_date)?
                / settlement_discount;
        }
        if !bond_value.is_finite() || !annuity.is_finite() || annuity <= 0.0 {
            return Err(invalid("the bond has no floating leg to swap into"));
        }
        Ok(Self {
            bond_value,
            annuity,
            unpaid_face: float(bond.unpaid_principal(settlement))? * per_100,
            accrued: bond.try_accrued_interest(settlement)?,
            currency: bond.currency(),
        })
    }

    /// The par asset swap spread at `clean_price`.
    fn par_spread(&self, clean_price: Price) -> AnalyticsResult<Spread> {
        spread(
            self.par_spread_bps(self.dirty_price(clean_price)?),
            SpreadType::AssetSwapPar,
        )
    }

    /// The proceeds asset swap spread at `clean_price`: the par spread times the face still
    /// to be repaid over the dirty price, as the notional is the dirty price.
    fn proceeds_spread(&self, clean_price: Price) -> AnalyticsResult<Spread> {
        let dirty = self.dirty_price(clean_price)?;
        if dirty <= 0.0 {
            return Err(invalid(
                "a proceeds asset swap needs a positive dirty price",
            ));
        }
        spread(
            self.par_spread_bps(dirty) * self.unpaid_face / dirty,
            SpreadType::AssetSwapProceeds,
        )
    }

    /// The clean price whose par asset swap spread is `spread`.
    fn price_from_par_spread(&self, spread: Spread) -> AnalyticsResult<Price> {
        let spread_pct = float(spread.as_bps())? / 100.0;
        self.clean_price(self.bond_value - spread_pct * self.annuity)
    }

    /// The clean price whose proceeds asset swap spread is `spread`.
    fn price_from_proceeds_spread(&self, spread: Spread) -> AnalyticsResult<Price> {
        // With V the bond's value, A the annuity, F the face unpaid and P the dirty price,
        // spread_pct = (V - P) / A * F / P.
        let spread_pct = float(spread.as_bps())? / 100.0;
        let value_over_dirty = 1.0 + spread_pct * self.annuity / self.unpaid_face;
        if value_over_dirty <= 0.0 {
            return Err(invalid(
                "no positive price gives a proceeds asset swap spread this negative",
            ));
        }
        self.clean_price(self.bond_value / value_over_dirty)
    }

    fn par_spread_bps(&self, dirty_price: f64) -> f64 {
        (self.bond_value - dirty_price) / self.annuity * 100.0
    }

    fn dirty_price(&self, clean_price: Price) -> AnalyticsResult<f64> {
        float(clean_price.as_percentage() + self.accrued)
    }

    fn clean_price(&self, dirty_price: f64) -> AnalyticsResult<Price> {
        let dirty = Decimal::from_f64_retain(dirty_price)
            .ok_or_else(|| invalid("the asset swap price is out of range"))?;
        Ok(Price::new(dirty - self.accrued, self.currency))
    }
}

/// A spread to 0.0001 bp, as the Z-spread is, so a price taken from it returns it.
fn spread(bps: f64, spread_type: SpreadType) -> AnalyticsResult<Spread> {
    Decimal::from_f64((bps * 10_000.0).round() / 10_000.0)
        .map(|bps| Spread::new(bps, spread_type))
        .ok_or_else(|| invalid("the asset swap spread is out of range"))
}

fn float(value: Decimal) -> AnalyticsResult<f64> {
    value
        .to_f64()
        .ok_or_else(|| invalid("a bond term is out of range"))
}

fn invalid(reason: &str) -> AnalyticsError {
    AnalyticsError::InvalidInput(reason.into())
}
