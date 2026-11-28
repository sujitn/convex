//! Core Bond trait definition.
//!
//! The `Bond` trait defines the common interface for all bond types.

use convex_core::types::Frequency;
use convex_core::{Currency, Date};
use rust_decimal::Decimal;

use crate::types::{BondIdentifiers, BondType, CalendarId};

/// Type of cash flow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CashFlowType {
    /// Interest/coupon payment
    Coupon,
    /// Principal payment (redemption or amortization)
    Principal,
    /// Combined coupon and principal payment
    CouponAndPrincipal,
    /// Fee payment
    Fee,
}

/// A single bond cash flow.
///
/// Represents a payment from the bond, including both the amount and timing.
#[derive(Debug, Clone)]
pub struct BondCashFlow {
    /// Payment date
    pub date: Date,
    /// Cash flow amount (absolute value)
    pub amount: Decimal,
    /// Type of cash flow
    pub flow_type: CashFlowType,
    /// Accrual start date (for coupons)
    pub accrual_start: Option<Date>,
    /// Accrual end date (for coupons)
    pub accrual_end: Option<Date>,
    /// Remaining factor (for amortizing bonds)
    pub factor: Decimal,
    /// Reference rate for floating rate instruments (projected or actual)
    pub reference_rate: Option<Decimal>,
    /// The coupon period's year fraction under the bond's day count; `None` where the
    /// bond records none.
    pub year_fraction: Option<Decimal>,
}

impl BondCashFlow {
    /// Creates a new coupon cash flow.
    #[must_use]
    pub fn coupon(date: Date, amount: Decimal) -> Self {
        Self {
            date,
            amount,
            flow_type: CashFlowType::Coupon,
            accrual_start: None,
            accrual_end: None,
            factor: Decimal::ONE,
            reference_rate: None,
            year_fraction: None,
        }
    }

    /// Creates a new principal cash flow.
    #[must_use]
    pub fn principal(date: Date, amount: Decimal) -> Self {
        Self {
            date,
            amount,
            flow_type: CashFlowType::Principal,
            accrual_start: None,
            accrual_end: None,
            factor: Decimal::ONE,
            reference_rate: None,
            year_fraction: None,
        }
    }

    /// Creates a combined coupon and principal cash flow.
    #[must_use]
    pub fn coupon_and_principal(date: Date, coupon: Decimal, principal: Decimal) -> Self {
        Self {
            date,
            amount: coupon + principal,
            flow_type: CashFlowType::CouponAndPrincipal,
            accrual_start: None,
            accrual_end: None,
            factor: Decimal::ONE,
            reference_rate: None,
            year_fraction: None,
        }
    }

    /// Sets the accrual period.
    #[must_use]
    pub fn with_accrual(mut self, start: Date, end: Date) -> Self {
        self.accrual_start = Some(start);
        self.accrual_end = Some(end);
        self
    }

    /// Sets the coupon period's year fraction under the bond's day count.
    #[must_use]
    pub fn with_year_fraction(mut self, fraction: Decimal) -> Self {
        self.year_fraction = Some(fraction);
        self
    }

    /// Sets the remaining factor.
    #[must_use]
    pub fn with_factor(mut self, factor: Decimal) -> Self {
        self.factor = factor;
        self
    }

    /// Sets the reference rate (for floating rate instruments).
    #[must_use]
    pub fn with_reference_rate(mut self, rate: Decimal) -> Self {
        self.reference_rate = Some(rate);
        self
    }

    /// Returns the factored amount (amount * factor).
    #[must_use]
    pub fn factored_amount(&self) -> Decimal {
        self.amount * self.factor
    }

    /// Returns true if this is a coupon payment.
    #[must_use]
    pub fn is_coupon(&self) -> bool {
        matches!(
            self.flow_type,
            CashFlowType::Coupon | CashFlowType::CouponAndPrincipal
        )
    }

    /// Returns true if this is a principal payment.
    #[must_use]
    pub fn is_principal(&self) -> bool {
        matches!(
            self.flow_type,
            CashFlowType::Principal | CashFlowType::CouponAndPrincipal
        )
    }
}

/// Core bond trait.
///
/// This trait defines the common interface that all bond types must implement.
/// It provides methods for accessing bond characteristics, generating cash flows,
/// and basic pricing.
///
/// # Design Principles
///
/// - **Interface Segregation**: Small, focused methods that can be implemented
///   efficiently for all bond types
/// - **Composability**: Extension traits add specialized behavior
/// - **Flexibility**: Works with both object-safe dyn dispatch and static dispatch
///
/// # Example
///
/// ```rust,ignore
/// use convex_bonds::traits::Bond;
///
/// fn print_bond_info(bond: &dyn Bond) {
///     println!("Bond: {:?}", bond.identifiers().primary_id());
///     println!("Maturity: {}", bond.maturity());
///     println!("Currency: {}", bond.currency());
/// }
/// ```
pub trait Bond {
    // ==================== Identity ====================

    /// Returns the bond's identifiers (ISIN, CUSIP, etc.).
    fn identifiers(&self) -> &BondIdentifiers;

    /// Returns the bond type classification.
    fn bond_type(&self) -> BondType;

    // ==================== Basic Terms ====================

    /// Returns the bond's currency.
    fn currency(&self) -> Currency;

    /// Returns the maturity date.
    ///
    /// For perpetual bonds, this returns None.
    fn maturity(&self) -> Option<Date>;

    /// Returns the issue date.
    fn issue_date(&self) -> Date;

    /// Returns the dated date (when interest starts accruing).
    ///
    /// This is typically the issue date but can differ.
    fn dated_date(&self) -> Date;

    /// Returns the face/par value per unit.
    fn face_value(&self) -> Decimal;

    /// Returns the coupon payment frequency.
    fn frequency(&self) -> Frequency;

    // ==================== Cash Flow Generation ====================

    /// Generates all cash flows from the given date forward.
    ///
    /// Returns a vector of cash flows sorted by payment date.
    fn cash_flows(&self, from: Date) -> Vec<BondCashFlow>;

    /// Fallible cash-flow route. Custom implementations must terminate; checked
    /// fixed bonds override this to propagate shared schedule/economic failures.
    fn try_cash_flows(&self, from: Date) -> crate::BondResult<Vec<BondCashFlow>> {
        let flows = self.cash_flows(from);
        if flows.len() > 4096 {
            return Err(crate::BondError::invalid_spec(
                "cash-flow capacity exceeded",
            ));
        }
        Ok(flows)
    }

    /// Validated future yield cash per100quote face, with immutable discount times.
    /// Fixed bonds retain their original schedule references. A strictly future
    /// zero-time payment stays in cash; raw numerical times cannot construct this value.
    fn yield_cash_flows(
        &self,
        settlement: Date,
        frequency: Frequency,
    ) -> crate::BondResult<crate::pricing::discount_time::PreparedDatedCash> {
        use rust_decimal::prelude::ToPrimitive;
        let face = self
            .face_value()
            .to_f64()
            .ok_or_else(|| crate::BondError::invalid_spec("invalid face"))?;
        if face <= 0.0 || frequency.is_zero() {
            return Err(crate::BondError::invalid_spec(
                "invalid face/yield frequency",
            ));
        }
        let flows = self.try_cash_flows(settlement)?;
        if flows.len() > convex_core::cashflows::MAX_SCHEDULE_PERIODS {
            return Err(crate::BondError::invalid_spec("cashflow bound"));
        }
        use std::str::FromStr;
        let dc = convex_core::daycounts::DayCountConvention::from_str(self.day_count_convention())
            .map_err(|e| crate::BondError::invalid_spec(e.to_string()))?;
        let mut result =
            crate::pricing::discount_time::prepare_bond_cash(&flows, settlement, dc, None)?;
        for (time, amount) in &mut result {
            *amount *= 100.0 / face;
            if !time.is_finite() || *time < 0.0 || !amount.is_finite() {
                return Err(crate::BondError::invalid_spec("invalid yield cashflow"));
            }
        }
        Ok(crate::pricing::discount_time::PreparedDatedCash::from_validated_dates(result))
    }

    /// Returns the next coupon date after the given date.
    fn next_coupon_date(&self, after: Date) -> Option<Date>;

    /// Returns the previous coupon date before the given date.
    fn previous_coupon_date(&self, before: Date) -> Option<Date>;

    // ==================== Accrued Interest ====================

    /// Calculates accrued interest as of the settlement date.
    ///
    /// Returns the accrued interest per unit of face value.
    fn accrued_interest(&self, settlement: Date) -> Decimal;

    /// Fallible accrued route; compatibility implementations retain their
    /// infallible preconditions, while checked fixed bonds propagate failures.
    fn try_accrued_interest(&self, settlement: Date) -> crate::BondResult<Decimal> {
        Ok(self.accrued_interest(settlement))
    }

    /// Returns the day count convention for accrual calculations.
    fn day_count_convention(&self) -> &str;

    // ==================== Calendar ====================

    /// Returns the payment calendar.
    fn calendar(&self) -> &CalendarId;

    // ==================== Redemption ====================

    /// Returns the redemption value per unit at maturity (typically 100).
    fn redemption_value(&self) -> Decimal {
        Decimal::ONE_HUNDRED
    }

    // ==================== Convenience ====================

    /// Returns true if the bond has matured as of the given date.
    fn has_matured(&self, as_of: Date) -> bool {
        match self.maturity() {
            Some(maturity) => as_of >= maturity,
            None => false, // Perpetual bonds never mature
        }
    }

    /// Returns true if this bond type requires a pricing model.
    fn requires_model(&self) -> bool {
        self.bond_type().requires_model()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn date(y: i32, m: u32, d: u32) -> Date {
        Date::from_ymd(y, m, d).unwrap()
    }

    #[test]
    fn test_cash_flow_type() {
        let coupon = BondCashFlow::coupon(date(2025, 6, 15), Decimal::new(25, 1));
        assert!(coupon.is_coupon());
        assert!(!coupon.is_principal());

        let principal = BondCashFlow::principal(date(2025, 6, 15), Decimal::ONE_HUNDRED);
        assert!(!principal.is_coupon());
        assert!(principal.is_principal());

        let combined = BondCashFlow::coupon_and_principal(
            date(2025, 6, 15),
            Decimal::new(25, 1),
            Decimal::ONE_HUNDRED,
        );
        assert!(combined.is_coupon());
        assert!(combined.is_principal());
    }

    #[test]
    fn test_factored_amount() {
        let cf = BondCashFlow::coupon(date(2025, 6, 15), Decimal::ONE_HUNDRED)
            .with_factor(Decimal::new(5, 1)); // 0.5 factor

        assert_eq!(cf.factored_amount(), Decimal::new(50, 0));
    }
}
