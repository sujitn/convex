//! Curve bumping for sensitivity and scenario analysis.
//!
//! Every bump shifts the curve's continuous zero rates, whatever the curve's own value kind and
//! compounding, so one curve has one risk and one scenario however its rates are quoted:
//!
//! - [`ParallelBump`]: one shift at every tenor (DV01, effective duration)
//! - [`KeyRateBump`]: a shift in a triangle between its neighbours (key-rate buckets)
//! - [`Scenario`]: bumps added together (stress testing)
//!
//! [`ShiftedZeroCurve`] applies any of them, or any other [`ZeroRateShift`], to a curve without
//! copying it: its discount factor at `t` is the base curve's times `exp(-shift(t) · t)`.
//!
//! ```
//! use convex_curves::bumping::{KeyRateBump, Scenario, ScenarioBump, ShiftedZeroCurve};
//! use convex_curves::{Compounding, DiscreteCurve, InterpolationMethod, RateCurve, RateCurveDyn};
//! use convex_curves::ValueType;
//! use convex_core::daycounts::DayCountConvention;
//! use convex_core::types::Date;
//!
//! let curve = RateCurve::new(
//!     DiscreteCurve::new(
//!         Date::from_ymd(2025, 1, 15).unwrap(),
//!         vec![1.0, 5.0, 10.0, 30.0],
//!         vec![0.040, 0.042, 0.044, 0.046],
//!         ValueType::ZeroRate {
//!             compounding: Compounding::SemiAnnual,
//!             day_count: DayCountConvention::Act365Fixed,
//!         },
//!         InterpolationMethod::Linear,
//!     )
//!     .unwrap(),
//! );
//!
//! // The 5-year key-rate bucket's curve, and a steepening scenario.
//! let five_year = ShiftedZeroCurve::new(&curve, KeyRateBump::new(5.0, 1.0));
//! let steeper = Scenario::new("steeper").with_bump(ScenarioBump::steepener(10.0, 10.0, 5.0));
//! let stressed = ShiftedZeroCurve::new(&curve, &steeper);
//! assert!(five_year.discount_factor(5.0).unwrap() < curve.discount_factor_at_tenor(5.0).unwrap());
//! assert!(stressed.discount_factor(1.0).unwrap() > curve.discount_factor_at_tenor(1.0).unwrap());
//! ```

mod key_rate;
mod parallel;
mod scenario;
mod zero_shift;

pub use key_rate::{KeyRateBump, STANDARD_KEY_RATE_TENORS};
pub use parallel::ParallelBump;
pub use scenario::{presets, Scenario, ScenarioBump};
pub use zero_shift::{ShiftedZeroCurve, ZeroRateShift};
