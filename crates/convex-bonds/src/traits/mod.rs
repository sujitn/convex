//! Core bond traits and extensions.
//!
//! This module defines the trait hierarchy for bonds:
//!
//! - [`Bond`]: Base trait for all bonds
//! - [`BondAnalytics`]: Blanket implementations for common analytics
//! - [`FixedCouponBond`]: Extension for fixed rate bonds
//! - [`FloatingCouponBond`]: Extension for floating rate bonds
//! - [`EmbeddedOptionBond`]: Extension for callable/puttable bonds
//! - [`InflationLinkedBond`]: Extension for inflation-linked bonds

mod analytics;
mod bond;
mod extensions;

pub use analytics::BondAnalytics;
pub(crate) use bond::require_before_maturity;
pub use bond::{AccrualPeriod, Bond, BondCashFlow, CashFlowType};
pub use extensions::{
    EmbeddedOptionBond, FixedCouponBond, FloatingCouponBond, InflationLinkedBond,
};
