//! Extension traits for specialized bond types.
//!
//! These traits extend the base `Bond` trait with specialized functionality
//! for different bond categories.

use convex_core::Date;
use rust_decimal::Decimal;

use super::Bond;
use crate::error::BondResult;
use crate::types::{CallSchedule, PutSchedule, RateIndex};

/// Extension trait for fixed coupon bonds.
///
/// Provides access to fixed coupon characteristics including rate and frequency.
///
/// # Example
///
/// ```rust,ignore
/// fn analyze_fixed_bond<B: FixedCouponBond>(bond: &B) {
///     println!("Coupon rate: {}%", bond.coupon_rate());
///     println!("Frequency: {} payments/year", bond.coupon_frequency());
/// }
/// ```
pub trait FixedCouponBond: Bond {
    /// Returns the annual coupon rate as a decimal (e.g., 0.05 for 5%).
    fn coupon_rate(&self) -> Decimal;

    /// Returns the number of coupon payments per year.
    fn coupon_frequency(&self) -> u32;

    /// Returns the coupon amount per period per unit of face.
    fn coupon_amount(&self) -> Decimal {
        let face = self.face_value();
        let rate = self.coupon_rate();
        let freq = Decimal::from(self.coupon_frequency());
        face * rate / freq
    }

    /// Returns the first coupon date.
    fn first_coupon_date(&self) -> Option<Date>;

    /// Returns the last coupon date before maturity.
    fn last_coupon_date(&self) -> Option<Date>;

    /// Returns true if this is an ex-dividend date (for markets with record dates).
    fn is_ex_dividend(&self, _settlement: Date) -> bool {
        false // Default implementation
    }
}

/// Extension trait for floating rate notes.
///
/// Provides access to floating rate characteristics including index and spread.
pub trait FloatingCouponBond: Bond {
    /// Returns the reference rate index.
    fn rate_index(&self) -> &RateIndex;

    /// Returns the spread over the reference rate in basis points.
    fn spread_bps(&self) -> Decimal;

    /// Returns the spread as a decimal (e.g., 0.0050 for 50 bps).
    fn spread(&self) -> Decimal {
        self.spread_bps() / Decimal::from(10000)
    }

    /// Returns the reset frequency (payments per year).
    fn reset_frequency(&self) -> u32;

    /// Returns the number of lookback days for the rate fixing.
    fn lookback_days(&self) -> u32 {
        0 // Default: no lookback
    }

    /// Returns the floor rate if any (as decimal).
    fn floor(&self) -> Option<Decimal> {
        None
    }

    /// Returns the cap rate if any (as decimal).
    fn cap(&self) -> Option<Decimal> {
        None
    }

    /// Calculates the coupon for the current period given the reference rate.
    fn current_coupon(&self, reference_rate: Decimal) -> Decimal {
        let mut rate = reference_rate + self.spread();

        // Apply floor
        if let Some(floor) = self.floor() {
            if rate < floor {
                rate = floor;
            }
        }

        // Apply cap
        if let Some(cap) = self.cap() {
            if rate > cap {
                rate = cap;
            }
        }

        let face = self.face_value();
        let freq = Decimal::from(self.reset_frequency());
        face * rate / freq
    }

    /// Returns the next reset date after the given date.
    fn next_reset_date(&self, after: Date) -> Option<Date>;

    /// Resolve the original reset lag against the actual supplied calendar.
    /// Calendar, work-bound and date failures propagate.
    fn fixing_date(&self, reset_date: Date) -> BondResult<Date>;
}

/// Extension trait for bonds with embedded options (callable/puttable).
///
/// Provides access to call and put schedules and option characteristics.
pub trait EmbeddedOptionBond: Bond {
    /// Returns the call schedule if the bond is callable.
    fn call_schedule(&self) -> Option<&CallSchedule>;

    /// Returns the put schedule if the bond is puttable.
    fn put_schedule(&self) -> Option<&PutSchedule>;

    /// Returns true if the bond is currently callable.
    fn is_callable_on(&self, date: Date) -> bool {
        self.call_schedule().is_some_and(|s| s.is_callable_on(date))
    }

    /// Returns true if the bond is currently puttable.
    fn is_puttable_on(&self, date: Date) -> bool {
        self.put_schedule().is_some_and(|s| s.is_puttable_on(date))
    }

    /// Returns the call price on the given date if callable.
    fn call_price_on(&self, date: Date) -> Option<f64> {
        self.call_schedule().and_then(|s| s.call_price_on(date))
    }

    /// Returns the put price on the given date if puttable.
    fn put_price_on(&self, date: Date) -> Option<f64> {
        self.put_schedule().and_then(|s| s.put_price_on(date))
    }

    /// Returns the first call date.
    fn first_call_date(&self) -> Option<Date> {
        self.call_schedule()
            .and_then(crate::types::CallSchedule::first_call_date)
    }

    /// Returns the first put date.
    fn first_put_date(&self) -> Option<Date> {
        self.put_schedule()
            .and_then(crate::types::PutSchedule::first_put_date)
    }

    /// Returns true if the bond has any optionality.
    fn has_optionality(&self) -> bool {
        self.call_schedule().is_some() || self.put_schedule().is_some()
    }

    /// Calculates yield-to-call for a given price.
    ///
    /// This is a placeholder; actual implementation requires numerical methods.
    fn yield_to_call(&self, _price: Decimal, _settlement: Date) -> Option<Decimal> {
        None // To be implemented by concrete types
    }

    /// Calculates yield-to-put for a given price.
    fn yield_to_put(&self, _price: Decimal, _settlement: Date) -> Option<Decimal> {
        None // To be implemented by concrete types
    }

    /// Calculates yield-to-worst (minimum of YTM, YTC, YTP).
    fn yield_to_worst(&self, _price: Decimal, _settlement: Date) -> Option<Decimal> {
        None // To be implemented by concrete types
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // These tests would require mock implementations of the traits.
    // For now, we test the default method implementations where possible.

    #[test]
    fn test_spread_conversion() {
        // Test that 50 bps = 0.0050
        let spread_bps = Decimal::from(50);
        let spread = spread_bps / Decimal::from(10000);
        assert_eq!(spread, Decimal::new(5, 3));
    }
}
