//! Parallel (uniform) curve bumping.
//!
//! A parallel bump shifts the curve's continuous zero rates by one amount at every tenor, as for
//! DV01 and effective duration.

use super::zero_shift::ZeroRateShift;

/// A parallel shift of a curve's continuous zero rates. Apply it with
/// [`ShiftedZeroCurve::new`](super::ShiftedZeroCurve::new).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ParallelBump {
    /// The shift in decimal (0.0001 is 1 bp).
    shift_decimal: f64,
}

impl ParallelBump {
    /// A parallel bump of `shift_bps` basis points.
    ///
    /// ```
    /// use convex_curves::bumping::ParallelBump;
    ///
    /// assert_eq!(ParallelBump::new(25.0).shift_decimal(), 0.0025);
    /// ```
    #[must_use]
    pub fn new(shift_bps: f64) -> Self {
        Self::from_decimal(shift_bps / 10_000.0)
    }

    /// A parallel bump of `shift_decimal` (0.0001 is 1 bp).
    #[must_use]
    pub fn from_decimal(shift_decimal: f64) -> Self {
        Self { shift_decimal }
    }

    /// Returns the shift in basis points.
    #[must_use]
    pub fn shift_bps(&self) -> f64 {
        self.shift_decimal * 10_000.0
    }

    /// Returns the shift as a decimal (0.0001 = 1bp).
    #[must_use]
    pub fn shift_decimal(&self) -> f64 {
        self.shift_decimal
    }
}

impl ZeroRateShift for ParallelBump {
    fn shift_at(&self, _t: f64) -> f64 {
        self.shift_decimal
    }
}

#[cfg(test)]
mod tests {
    use super::super::ShiftedZeroCurve;
    use super::*;
    use crate::curves::DiscreteCurve;
    use crate::{InterpolationMethod, RateCurve, RateCurveDyn, ValueType};
    use approx::assert_relative_eq;
    use convex_core::daycounts::DayCountConvention;
    use convex_core::types::{Compounding, Date};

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

    #[test]
    fn a_bump_in_basis_points_is_its_decimal_shift() {
        let bump = ParallelBump::new(25.0);
        assert_relative_eq!(bump.shift_bps(), 25.0);
        assert_relative_eq!(bump.shift_decimal(), 0.0025);
        assert_eq!(bump.shift_at(0.5), bump.shift_at(30.0));
    }

    /// The continuous zero rate moves by the shift at every tenor, whatever the curve's value kind
    /// and compounding.
    #[test]
    fn a_parallel_bump_moves_every_continuous_zero_rate_by_its_shift() {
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
