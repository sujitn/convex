//! A bond's average life: the time to each repayment of its principal, weighted by the face
//! each retires.

use convex_core::Date;
use convex_math::decimal::BoundedDecimal;
use rust_decimal::Decimal;

use super::{invalid, BondContract, BondContractError};

/// Days in a year on the average life's time axis, ACT/365 fixed: the axis supplied
/// government yields are interpolated on.
const DAYS_PER_YEAR: i64 = 365;

/// A bond's average life from a settlement date, in years of 365 days, as
/// [`BondContract::average_life`] gives it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AverageLife {
    settlement: Date,
    years: Decimal,
}

impl AverageLife {
    /// The settlement date it is measured from.
    #[must_use]
    pub fn settlement(&self) -> Date {
        self.settlement
    }

    /// Years of 365 days from settlement.
    #[must_use]
    pub fn years(&self) -> Decimal {
        self.years
    }
}

impl BondContract {
    /// The average life of the [`unpaid principal`](Self::unpaid_principal) at
    /// `settlement`: the face each repayment still to come retires, times the days from
    /// settlement to its contractual date, summed and divided by 365 times that principal.
    /// The date is not the business day it pays, so a bullet's average life is the time to
    /// its maturity date. A repayment past its date and not yet paid counts at zero days. The
    /// time is exact until one final nearest/even rounding to a `Decimal`.
    ///
    /// It reads the principal, not its cash: a sink priced above par retires the same face
    /// as one at par. Calls and puts are not exercised; the life is that of the scheduled
    /// principal.
    ///
    /// # Errors
    ///
    /// An invalid-terms error when `settlement` is before issue, when no principal is left to
    /// be paid after it (from maturity, or once the final redemption is paid), or when an
    /// amount exceeds what the exact sums hold.
    pub fn average_life(&self, settlement: Date) -> Result<AverageLife, BondContractError> {
        self.check_settlement(settlement)?;
        let unpaid = self.unpaid_principal(settlement);
        if unpaid <= Decimal::ZERO {
            return Err(invalid(
                "settlement",
                "no principal is left to be paid after it",
            ));
        }
        let overflow = |_| invalid("average_life", "exceeds what the exact sums hold");
        let last_paid = self
            .last_paid_principal(settlement)
            .map(|change| change.effective_date);
        let notional = self.profiles.notional();
        let mut weighted_days = BoundedDecimal::zero();
        for change_date in notional
            .entries()
            .iter()
            .map(|entry| entry.end)
            .filter(|end| last_paid.is_none_or(|paid| *end > paid))
        {
            let retired =
                BoundedDecimal::decimal(notional.principal_change(change_date)?.repayment);
            let days = Decimal::from(settlement.days_between(&change_date).max(0));
            weighted_days
                .add(&retired.multiply(days).map_err(overflow)?)
                .map_err(overflow)?;
        }
        let year_face = BoundedDecimal::decimal(unpaid)
            .multiply(Decimal::from(DAYS_PER_YEAR))
            .map_err(overflow)?;
        Ok(AverageLife {
            settlement,
            years: weighted_days.ratio(&year_face).map_err(overflow)?,
        })
    }
}
