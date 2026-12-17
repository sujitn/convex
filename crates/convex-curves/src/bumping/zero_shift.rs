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
pub trait ZeroRateShift: Send + Sync {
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

impl<S: ZeroRateShift> RateCurveDyn for ShiftedZeroCurve<'_, S> {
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
        if t != 0.0 {
            return ValueConverter::df_to_zero(self.discount_factor(t)?, t, compounding);
        }
        // At the origin the rate is the base curve's limit plus the shift there. A simple rate has
        // the continuous limit, and a periodic rate's conversion does not depend on the horizon.
        let continuous =
            self.base.zero_rate(0.0, Compounding::Continuous)? + self.shift.shift_at(0.0);
        match compounding {
            Compounding::Continuous | Compounding::Simple => Ok(continuous),
            _ => ValueConverter::convert_compounding(
                continuous,
                1.0,
                Compounding::Continuous,
                compounding,
            ),
        }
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

    /// The base curve's instantaneous forward plus the slope of `shift(t) · t`. The slope is taken
    /// from the shift alone, which is defined at every tenor, so the curve is never asked beyond
    /// its end.
    fn instantaneous_forward(&self, t: f64) -> CurveResult<f64> {
        const STEP: f64 = 1e-5;
        let base = self.base.instantaneous_forward(t)?;
        let carried = |t: f64| self.shift.shift_at(t) * t;
        let forward = base + (carried(t + STEP) - carried(t)) / STEP;
        if !forward.is_finite() {
            return Err(CurveError::invalid_value(
                "a shifted instantaneous forward must be finite",
            ));
        }
        Ok(forward)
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bumping::ParallelBump;
    use crate::curves::DiscreteCurve;
    use crate::{ExtrapolationMethod, InterpolationMethod, RateCurve, ValueType};
    use approx::assert_relative_eq;
    use convex_core::daycounts::DayCountConvention;

    fn zero_curve(compounding: Compounding) -> RateCurve<DiscreteCurve> {
        RateCurve::new(
            DiscreteCurve::new(
                Date::from_ymd(2024, 1, 1).unwrap(),
                vec![1.0, 2.0, 5.0, 10.0],
                vec![0.04, 0.045, 0.05, 0.055],
                ValueType::ZeroRate {
                    compounding,
                    day_count: DayCountConvention::Act365Fixed,
                },
                InterpolationMethod::Linear,
            )
            .unwrap(),
        )
    }

    fn discount_curve() -> RateCurve<DiscreteCurve> {
        RateCurve::new(
            DiscreteCurve::new(
                Date::from_ymd(2024, 1, 1).unwrap(),
                vec![1.0, 2.0, 5.0, 10.0],
                vec![0.9608, 0.9139, 0.7788, 0.5769],
                ValueType::DiscountFactor,
                InterpolationMethod::LogLinear,
            )
            .unwrap(),
        )
    }

    /// The continuous zero rate moves by the shift at every tenor, whatever the curve's value kind
    /// and compounding, so one curve has one shifted curve however its rates are quoted. The
    /// shifted curve never looks at the shift's shape, so a parallel shift stands for any.
    #[test]
    fn a_shift_moves_every_continuous_zero_rate_by_itself() {
        let curves: [&dyn RateCurveDyn; 3] = [
            &zero_curve(Compounding::Continuous),
            &zero_curve(Compounding::SemiAnnual),
            &discount_curve(),
        ];
        for curve in curves {
            for bump_bps in [10.0, -10.0, 0.0] {
                let bumped = ShiftedZeroCurve::new(curve, ParallelBump::new(bump_bps));
                for t in [0.5, 1.0, 3.0, 7.5, 10.0] {
                    let moved = bumped.zero_rate(t, Compounding::Continuous).unwrap()
                        - curve.zero_rate(t, Compounding::Continuous).unwrap();
                    assert_relative_eq!(moved, bump_bps / 10_000.0, epsilon = 1e-12);
                }
                assert_eq!(bumped.reference_date(), curve.reference_date());
                assert_eq!(bumped.max_date(), curve.max_date());
            }
        }
    }

    /// At the origin the shifted zero rate is the base curve's limit plus the shift, in any
    /// compounding.
    #[test]
    fn the_zero_rate_at_the_origin_is_the_base_limit_plus_the_shift() {
        let curve = RateCurve::new(
            DiscreteCurve::new(
                Date::from_ymd(2024, 1, 1).unwrap(),
                vec![0.0, 1.0],
                vec![0.04, 0.04],
                ValueType::ZeroRate {
                    compounding: Compounding::Continuous,
                    day_count: DayCountConvention::Act365Fixed,
                },
                InterpolationMethod::Linear,
            )
            .unwrap(),
        );
        let base: &dyn RateCurveDyn = &curve;
        for compounding in [
            Compounding::Continuous,
            Compounding::Simple,
            Compounding::SemiAnnual,
        ] {
            let unmoved = ShiftedZeroCurve::new(base, ParallelBump::new(0.0));
            assert_eq!(
                unmoved.zero_rate(0.0, compounding).unwrap(),
                base.zero_rate(0.0, compounding).unwrap()
            );
        }
        let up = ShiftedZeroCurve::new(base, ParallelBump::new(10.0));
        assert_relative_eq!(
            up.zero_rate(0.0, Compounding::Continuous).unwrap(),
            0.041,
            epsilon = 1e-15
        );
        assert_relative_eq!(
            up.zero_rate(0.0, Compounding::SemiAnnual).unwrap(),
            2.0 * ((0.041_f64 / 2.0).exp() - 1.0),
            epsilon = 1e-15
        );
    }

    /// At the curve's last tenor, with no extrapolation, the shifted instantaneous forward is the
    /// base curve's plus the shift, not a refusal for asking beyond the curve.
    #[test]
    fn the_instantaneous_forward_at_the_last_tenor_stays_on_the_curve() {
        let curve = RateCurve::new(
            DiscreteCurve::with_extrapolation(
                Date::from_ymd(2024, 1, 1).unwrap(),
                vec![1.0, 10.0],
                vec![0.04, 0.05],
                ValueType::ZeroRate {
                    compounding: Compounding::Continuous,
                    day_count: DayCountConvention::Act365Fixed,
                },
                InterpolationMethod::Linear,
                ExtrapolationMethod::None,
            )
            .unwrap(),
        );
        let base: &dyn RateCurveDyn = &curve;
        let forward = base.instantaneous_forward(10.0).unwrap();
        let unmoved = ShiftedZeroCurve::new(base, ParallelBump::new(0.0));
        assert_eq!(unmoved.instantaneous_forward(10.0).unwrap(), forward);
        let up = ShiftedZeroCurve::new(base, ParallelBump::new(10.0));
        assert_relative_eq!(
            up.instantaneous_forward(10.0).unwrap(),
            forward + 0.001,
            epsilon = 1e-9
        );
    }

    #[test]
    fn a_bump_of_nothing_leaves_the_discount_factors() {
        let discount = discount_curve();
        let curve: &dyn RateCurveDyn = &discount;
        let unmoved = ShiftedZeroCurve::new(curve, ParallelBump::new(0.0));
        for t in [0.5, 2.0, 10.0] {
            assert_eq!(
                unmoved.discount_factor(t).unwrap(),
                curve.discount_factor(t).unwrap()
            );
        }
    }

    #[test]
    fn a_shifted_curve_refuses_a_negative_or_non_finite_time() {
        let curve = discount_curve();
        let bumped = ShiftedZeroCurve::new(&curve, ParallelBump::new(1.0));
        for t in [-1.0, f64::NAN, f64::INFINITY] {
            assert!(bumped.discount_factor(t).is_err(), "{t}");
        }
    }
}
