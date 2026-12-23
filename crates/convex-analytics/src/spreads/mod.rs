//! Spread calculations for fixed income securities.
//!
//! This module provides various spread measures used in fixed income analysis:
//!
//! - **Z-Spread**: Zero-volatility spread over the spot curve
//! - **G-Spread**: Spread over government/treasury benchmark
//! - **I-Spread**: Spread over swap curve (interpolated)
//! - **OAS**: Option-adjusted spread for callable bonds
//! - **Discount Margin**: Spread for floating rate notes
//! - **ASW**: Asset swap spreads (par and proceeds)
//! - **Yield-yield ASW**: A bond's yield against a dated swap's par rate
//! - **Cross-currency yield-yield ASW**: The same, plus a cross-currency basis swap's par spread
//!
//! # Overview
//!
//! Each spread measure answers a different question:
//!
//! | Spread | Question | Use Case |
//! |--------|----------|----------|
//! | Z-Spread | What constant spread over spot rates prices the bond? | Relative value analysis |
//! | G-Spread | How much over government bonds? | Credit risk assessment |
//! | I-Spread | How much over swaps at maturity? | Quick benchmark |
//! | OAS | What spread after adjusting for embedded options? | Callable bond analysis |
//! | DM | What spread for floating rate notes? | FRN valuation |
//! | ASW | What spread in an asset swap package? | Swap-based hedging |
//! | Yield-yield ASW | How far is the bond's yield over a swap to its maturity? | Swap-relative value |
//! | Cross-currency yield-yield ASW | How far, once swapped into another currency? | Cross-currency relative value |

mod benchmark;
mod discount_margin;
mod discounting;
mod government_curve;
mod gspread;
mod ispread;
mod oas;
mod sovereign;
mod yield_yield;
mod zspread;

pub mod asw;

use convex_core::types::{Spread, SpreadType};
use rust_decimal::prelude::FromPrimitive;
use rust_decimal::Decimal;

use crate::error::{AnalyticsError, AnalyticsResult};

// Re-export main types and functions
pub use benchmark::{BenchmarkSpec, SecurityId};
pub use discount_margin::{simple_margin, z_discount_margin, DiscountMarginCalculator};
pub use government_curve::{GovernmentBenchmark, GovernmentCurve};
pub use gspread::{g_spread, g_spread_over, g_spread_with_benchmark, GSpreadCalculator};
pub use ispread::{i_spread, ISpreadCalculator};
pub use oas::{EffectiveRisk, OASCalculator, OasAnalytics};
pub use sovereign::{Sovereign, SupranationalIssuer};
pub use yield_yield::{
    CrossCurrencyYieldYieldAssetSwap, DatedSwapRate, FixedLegPeriod, YieldYieldAssetSwap,
};
pub use zspread::{z_spread, z_spread_from_curve, ZSpreadCalculator};

// Re-export ASW types
pub use asw::{ParParAssetSwap, ProceedsAssetSwap};

/// A solved spread to 0.0001 bp, which drops the solver's noise and still returns the price it was
/// solved from.
fn rounded_spread(bps: f64, spread_type: SpreadType) -> AnalyticsResult<Spread> {
    Decimal::from_f64((bps * 10_000.0).round() / 10_000.0)
        .map(|bps| Spread::new(bps, spread_type))
        .ok_or_else(|| AnalyticsError::InvalidInput(format!("{spread_type} is out of range")))
}
