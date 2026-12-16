//! Shifts of a curve's continuous zero rates, by which effective risk and key-rate buckets are
//! taken whatever the curve's own compounding.

use convex_core::types::Date;
use convex_curves::bumping::KeyRateBump;
use convex_curves::contracts::MAX_CURVE_TENOR;
use convex_curves::{Compounding, CurveError, CurveResult, RateCurveDyn, ValueConverter};
use convex_math::portable;

/// A curve whose continuous zero rates are shifted by `shift` (decimal): at every tenor, or in a
/// key-rate bump's triangle. Its discount factors are the base curve's times
/// `exp(-shift · weight · t)`, so the base curve's interpolation is kept and no node is resampled.
pub(crate) struct ShiftedZeroCurve<'a> {
    base: &'a dyn RateCurveDyn,
    shift: f64,
    key_rate: Option<KeyRateBump>,
}

impl<'a> ShiftedZeroCurve<'a> {
    pub(crate) fn parallel(base: &'a dyn RateCurveDyn, shift: f64) -> Self {
        Self {
            base,
            shift,
            key_rate: None,
        }
    }

    /// The continuous zero rates shifted by `bump`'s shift, in its triangle. Only the bump's
    /// shape is taken from it, not the way [`KeyRateBump::apply`] shifts a curve.
    pub(crate) fn key_rate(base: &'a dyn RateCurveDyn, bump: KeyRateBump) -> Self {
        Self {
            base,
            shift: bump.shift_decimal(),
            key_rate: Some(bump),
        }
    }
}

impl RateCurveDyn for ShiftedZeroCurve<'_> {
    fn discount_factor(&self, t: f64) -> CurveResult<f64> {
        if !t.is_finite() || !(0.0..=MAX_CURVE_TENOR).contains(&t) {
            return Err(CurveError::invalid_value("shift time outside domain"));
        }
        let base = self.base.discount_factor(t)?;
        let weight = self.key_rate.map_or(1.0, |bump| bump.weight_at(t));
        if weight == 0.0 {
            return Ok(base);
        }
        let value = base * portable::exp(-self.shift * weight * t);
        if !value.is_finite() || value <= 0.0 {
            return Err(CurveError::invalid_value("invalid shifted DF"));
        }
        Ok(value)
    }

    fn zero_rate(&self, t: f64, compounding: Compounding) -> CurveResult<f64> {
        ValueConverter::df_to_zero(self.discount_factor(t)?, t, compounding)
    }

    fn forward_rate(&self, a: f64, b: f64) -> CurveResult<f64> {
        ValueConverter::forward_rate_from_dfs(
            self.discount_factor(a)?,
            self.discount_factor(b)?,
            a,
            b,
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
