//! Shifts of a curve's continuous zero rates.
//!
//! Every bump shifts the continuous zero rates, whatever the curve's own value kind and
//! compounding, so one curve has one risk and one scenario however its rates are quoted.

use convex_core::types::{Compounding, Date};
use convex_math::portable;

use crate::conversion::ValueConverter;
use crate::error::{CurveError, CurveResult};
use crate::wrappers::RateCurveDyn;

/// A shift of a curve's continuous zero rates by tenor.
pub trait ZeroRateShift: Sync {
    /// The shift at `t` years, in decimal (0.0001 is 1 bp).
    fn shift_at(&self, t: f64) -> f64;
}

impl<S: ZeroRateShift + ?Sized> ZeroRateShift for &S {
    fn shift_at(&self, t: f64) -> f64 {
        (**self).shift_at(t)
    }
}

/// A curve whose continuous zero rates are shifted: its discount factor at `t` is the base
/// curve's times `exp(-shift(t) · t)`. The base curve's interpolation, extrapolation and refusals
/// are kept, and no node is resampled.
///
/// ```
/// use convex_curves::bumping::{ParallelBump, ShiftedZeroCurve};
/// use convex_curves::{Compounding, DiscreteCurve, InterpolationMethod, RateCurve, RateCurveDyn};
/// use convex_curves::ValueType;
/// use convex_core::daycounts::DayCountConvention;
/// use convex_core::types::Date;
///
/// let curve = RateCurve::new(
///     DiscreteCurve::new(
///         Date::from_ymd(2025, 1, 15).unwrap(),
///         vec![1.0, 10.0],
///         vec![0.04, 0.04],
///         ValueType::ZeroRate {
///             compounding: Compounding::SemiAnnual,
///             day_count: DayCountConvention::Act365Fixed,
///         },
///         InterpolationMethod::Linear,
///     )
///     .unwrap(),
/// );
/// let up = ShiftedZeroCurve::new(&curve, ParallelBump::new(1.0));
/// let shift = up.zero_rate(5.0, Compounding::Continuous).unwrap()
///     - curve.zero_rate_at_tenor(5.0, Compounding::Continuous).unwrap();
/// assert!((shift - 0.0001).abs() < 1e-12);
/// ```
pub struct ShiftedZeroCurve<'a, S> {
    base: &'a dyn RateCurveDyn,
    shift: S,
}

impl<'a, S: ZeroRateShift> ShiftedZeroCurve<'a, S> {
    /// `base` with its continuous zero rates shifted by `shift`.
    #[must_use]
    pub fn new(base: &'a dyn RateCurveDyn, shift: S) -> Self {
        Self { base, shift }
    }
}

impl<S: ZeroRateShift + Send> RateCurveDyn for ShiftedZeroCurve<'_, S> {
    fn discount_factor(&self, t: f64) -> CurveResult<f64> {
        if !t.is_finite() || t < 0.0 {
            return Err(CurveError::invalid_value(
                "a shifted curve's time must be finite and not negative",
            ));
        }
        let base = self.base.discount_factor(t)?;
        let shift = self.shift.shift_at(t);
        if shift == 0.0 {
            return Ok(base);
        }
        let value = base * portable::exp(-shift * t);
        if !value.is_finite() || value <= 0.0 {
            return Err(CurveError::invalid_value(
                "a shifted discount factor must be positive and finite",
            ));
        }
        Ok(value)
    }

    fn zero_rate(&self, t: f64, compounding: Compounding) -> CurveResult<f64> {
        ValueConverter::df_to_zero(self.discount_factor(t)?, t, compounding)
    }

    fn forward_rate(&self, t1: f64, t2: f64) -> CurveResult<f64> {
        ValueConverter::forward_rate_from_dfs(
            self.discount_factor(t1)?,
            self.discount_factor(t2)?,
            t1,
            t2,
            Compounding::Continuous,
        )
    }

    fn instantaneous_forward(&self, t: f64) -> CurveResult<f64> {
        self.forward_rate(t, t + 1e-5)
    }

    fn reference_date(&self) -> Date {
        self.base.reference_date()
    }

    fn max_date(&self) -> Date {
        self.base.max_date()
    }

    fn date_to_tenor(&self, date: Date) -> CurveResult<f64> {
        self.base.date_to_tenor(date)
    }
}
