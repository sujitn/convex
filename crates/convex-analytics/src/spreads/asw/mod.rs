//! Asset Swap Spread (ASW) calculations.
//!
//! This module provides asset swap spread calculations commonly used in fixed income:
//!
//! - **Par-Par ASW**: Exchange bond at par, spread compensates for price difference
//! - **Proceeds ASW**: Swap notional equals bond market value
//! - **Market Value ASW**: Similar to proceeds with different conventions

mod par_par;
mod proceeds;

pub use par_par::ParParAssetSwap;
pub use proceeds::ProceedsAssetSwap;

use convex_bonds::traits::BondCashFlow;
use convex_core::types::Frequency;
use rust_decimal::prelude::ToPrimitive;
use serde::{Deserialize, Serialize};

/// A coupon period's year fraction: the one its bond's schedule counts it with, or else
/// the nominal `1 / frequency`.
pub(crate) fn coupon_year_fraction(cf: &BondCashFlow, frequency: Frequency) -> f64 {
    cf.year_fraction
        .and_then(|fraction| fraction.to_f64())
        .filter(|fraction| *fraction > 0.0)
        .unwrap_or_else(|| 1.0 / f64::from(frequency.periods_per_year()))
}

/// Asset swap spread types.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum ASWType {
    /// Par-par asset swap: exchange bond at par, spread compensates.
    #[default]
    ParPar,

    /// Market value asset swap: notional equals market value of bond.
    MarketValue,

    /// Proceeds asset swap: swap notional equals bond proceeds.
    Proceeds,
}

impl ASWType {
    /// Returns the description of this asset swap type.
    #[must_use]
    pub fn description(&self) -> &'static str {
        match self {
            Self::ParPar => "Par-Par Asset Swap",
            Self::MarketValue => "Market Value Asset Swap",
            Self::Proceeds => "Proceeds Asset Swap",
        }
    }

    /// Returns true if this type uses par notional.
    #[must_use]
    pub fn uses_par_notional(&self) -> bool {
        matches!(self, Self::ParPar)
    }

    /// Returns true if this type uses market value notional.
    #[must_use]
    pub fn uses_market_notional(&self) -> bool {
        matches!(self, Self::MarketValue | Self::Proceeds)
    }
}

impl std::fmt::Display for ASWType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.description())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use convex_bonds::instruments::FixedRateBond;
    use convex_bonds::traits::Bond;
    use convex_core::types::Date;
    use rust_decimal::Decimal;
    use rust_decimal_macros::dec;

    fn day(year: i32, month: u32, day: u32) -> Date {
        Date::from_ymd(year, month, day).unwrap()
    }

    /// Each coupon's year fraction as the asset swap times it, from `settlement` on.
    fn coupon_fractions(bond: &FixedRateBond, settlement: Date) -> Vec<f64> {
        bond.cash_flows(settlement)
            .iter()
            .filter(|cf| cf.is_coupon())
            .map(|cf| coupon_year_fraction(cf, bond.frequency()))
            .collect()
    }

    #[test]
    fn a_coupon_is_timed_by_the_fraction_its_bond_carries_or_else_the_nominal_one() {
        let flow = BondCashFlow::coupon(day(2026, 5, 15), Decimal::ONE)
            .with_accrual(day(2026, 2, 12), day(2026, 5, 15));
        let carried = flow.clone().with_year_fraction(dec!(0.25));
        assert_eq!(coupon_year_fraction(&carried, Frequency::SemiAnnual), 0.25);
        assert_eq!(coupon_year_fraction(&flow, Frequency::SemiAnnual), 0.5);
    }

    #[test]
    fn a_month_end_coupon_under_act_act_icma_is_a_half_year() {
        // Aug 31 to Feb 28 is 181 days; counted against Aug 28 to Feb 28 it was 181/368.
        let bond = FixedRateBond::builder()
            .cusip_unchecked("EOM")
            .coupon_percent(4.0)
            .maturity(day(2030, 8, 31))
            .issue_date(day(2020, 8, 31))
            .us_treasury()
            .end_of_month(true)
            .build()
            .unwrap();
        let fractions = coupon_fractions(&bond, day(2025, 8, 1));
        assert_eq!(fractions.len(), 11);
        for fraction in fractions {
            assert!((fraction - 0.5).abs() < 1e-15, "{fraction}");
        }
    }

    #[test]
    fn a_long_first_coupon_under_act_act_icma_is_split_at_its_regular_periods() {
        // Jul 15 2025 to May 15 2026 on a May/November grid: 123 days of the 184-day
        // November period, then the whole May period.
        let bond = FixedRateBond::builder()
            .cusip_unchecked("LONG")
            .coupon_percent(4.0)
            .maturity(day(2030, 5, 15))
            .issue_date(day(2025, 7, 15))
            .dated_date(day(2025, 7, 15))
            .first_coupon_date(day(2026, 5, 15))
            .us_treasury()
            .build()
            .unwrap();
        let fractions = coupon_fractions(&bond, day(2025, 8, 1));
        let expected = 123.0 / (2.0 * 184.0) + 0.5;
        assert!(
            (fractions[0] - expected).abs() < 1e-15,
            "{} against {expected}",
            fractions[0]
        );
        assert!(fractions[1..]
            .iter()
            .all(|fraction| (fraction - 0.5).abs() < 1e-15));
    }

    #[test]
    fn a_sinker_coupon_is_timed_by_its_base_bonds_fraction() {
        use convex_bonds::instruments::{SinkingFundBond, SinkingFundPayment, SinkingFundSchedule};
        let base = FixedRateBond::builder()
            .cusip_unchecked("S360")
            .coupon_percent(4.0)
            .maturity(day(2031, 5, 15))
            .issue_date(day(2021, 5, 15))
            .us_corporate()
            .day_count(convex_core::daycounts::DayCountConvention::Act360)
            .build()
            .unwrap();
        let schedule = SinkingFundSchedule::new()
            .with_payment(SinkingFundPayment::new(day(2028, 5, 15), 25.0));
        let sinker = SinkingFundBond::new(base, schedule).unwrap();
        let fractions: Vec<f64> = sinker
            .try_cash_flows(day(2025, 8, 1))
            .unwrap()
            .iter()
            .filter(|cf| cf.is_coupon())
            .map(|cf| coupon_year_fraction(cf, sinker.frequency()))
            .collect();
        // May 15 to Nov 15, then Nov 15 to May 15, as the swap times them.
        assert!(
            (fractions[0] - 184.0 / 360.0).abs() < 1e-15,
            "{}",
            fractions[0]
        );
        assert!(
            (fractions[1] - 181.0 / 360.0).abs() < 1e-15,
            "{}",
            fractions[1]
        );
    }

    #[test]
    fn an_act_360_coupon_is_its_actual_days_over_360() {
        let bond = FixedRateBond::builder()
            .cusip_unchecked("A360")
            .coupon_percent(4.0)
            .maturity(day(2031, 5, 15))
            .issue_date(day(2021, 5, 15))
            .us_corporate()
            .day_count(convex_core::daycounts::DayCountConvention::Act360)
            .build()
            .unwrap();
        let fractions = coupon_fractions(&bond, day(2025, 8, 1));
        // May 15 to Nov 15, then Nov 15 to May 15.
        assert!(
            (fractions[0] - 184.0 / 360.0).abs() < 1e-15,
            "{}",
            fractions[0]
        );
        assert!(
            (fractions[1] - 181.0 / 360.0).abs() < 1e-15,
            "{}",
            fractions[1]
        );
    }

    #[test]
    fn test_asw_type_description() {
        assert_eq!(ASWType::ParPar.description(), "Par-Par Asset Swap");
        assert_eq!(
            ASWType::MarketValue.description(),
            "Market Value Asset Swap"
        );
        assert_eq!(ASWType::Proceeds.description(), "Proceeds Asset Swap");
    }

    #[test]
    fn test_asw_type_notional() {
        assert!(ASWType::ParPar.uses_par_notional());
        assert!(!ASWType::ParPar.uses_market_notional());

        assert!(!ASWType::MarketValue.uses_par_notional());
        assert!(ASWType::MarketValue.uses_market_notional());

        assert!(!ASWType::Proceeds.uses_par_notional());
        assert!(ASWType::Proceeds.uses_market_notional());
    }

    #[test]
    fn test_asw_type_display() {
        assert_eq!(format!("{}", ASWType::ParPar), "Par-Par Asset Swap");
    }

    #[test]
    fn test_asw_type_default() {
        assert_eq!(ASWType::default(), ASWType::ParPar);
    }
}
