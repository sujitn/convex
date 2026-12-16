//! Shifts of a curve's continuous zero rates, by which effective risk and key-rate buckets are
//! taken whatever the curve's own compounding.

use convex_core::types::Date;
use convex_curves::{Compounding, CurveError, CurveResult, RateCurveDyn};
use convex_math::portable;

/// The longest tenor a shifted curve is read at, in years.
const MAX_TENOR: f64 = 150.0;

/// How a shift is spread across tenors.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum ShiftShape {
    /// The whole shift at every tenor.
    Parallel,
    /// The whole shift at `key_tenor`, falling to nothing at each neighbour, and flat to the
    /// curve's date or beyond the key where there is no neighbour on that side.
    KeyRate {
        left_tenor: Option<f64>,
        key_tenor: f64,
        right_tenor: Option<f64>,
    },
}

impl ShiftShape {
    /// The shape of a key-rate shift at each tenor of `ladder`, a triangle between its neighbours
    /// there, so that the shifts at every tenor add up to a parallel one.
    pub(crate) fn key_rates(ladder: &[f64]) -> impl Iterator<Item = Self> + '_ {
        ladder
            .iter()
            .enumerate()
            .map(|(index, &key_tenor)| Self::KeyRate {
                left_tenor: index.checked_sub(1).map(|left| ladder[left]),
                key_tenor,
                right_tenor: ladder.get(index + 1).copied(),
            })
    }

    /// The share of the shift at `tenor`.
    pub(crate) fn weight_at(&self, tenor: f64) -> f64 {
        let Self::KeyRate {
            left_tenor,
            key_tenor,
            right_tenor,
        } = *self
        else {
            return 1.0;
        };
        let (neighbour, is_left) = if tenor <= key_tenor {
            (left_tenor, true)
        } else {
            (right_tenor, false)
        };
        match neighbour {
            None => 1.0,
            Some(left) if is_left && tenor <= left => 0.0,
            Some(right) if !is_left && tenor >= right => 0.0,
            Some(neighbour) => (tenor - neighbour) / (key_tenor - neighbour),
        }
    }
}

/// A curve whose continuous zero rates are shifted by `shift` (decimal), shaped by `shape`. Its
/// discount factors are the base curve's times `exp(-shift · weight · t)`, so the base curve's
/// interpolation is kept and no node is resampled.
pub(crate) struct ShiftedZeroCurve<'a> {
    base: &'a dyn RateCurveDyn,
    shift: f64,
    shape: ShiftShape,
}

impl<'a> ShiftedZeroCurve<'a> {
    pub(crate) fn new(base: &'a dyn RateCurveDyn, shift: f64, shape: ShiftShape) -> Self {
        Self { base, shift, shape }
    }

    pub(crate) fn parallel(base: &'a dyn RateCurveDyn, shift: f64) -> Self {
        Self::new(base, shift, ShiftShape::Parallel)
    }
}

impl RateCurveDyn for ShiftedZeroCurve<'_> {
    fn discount_factor(&self, t: f64) -> CurveResult<f64> {
        if !t.is_finite() || !(0.0..=MAX_TENOR).contains(&t) {
            return Err(CurveError::invalid_value("shift time outside domain"));
        }
        let value = self.base.discount_factor(t)?
            * portable::exp(-self.shift * self.shape.weight_at(t) * t);
        if !value.is_finite() || value <= 0.0 {
            return Err(CurveError::invalid_value("invalid shifted DF"));
        }
        Ok(value)
    }

    fn zero_rate(&self, t: f64, compounding: Compounding) -> CurveResult<f64> {
        convex_curves::contracts::rate_from_discount(self.discount_factor(t)?, t, compounding)
            .map_err(|e| CurveError::invalid_value(e.to_string()))
    }

    fn forward_rate(&self, a: f64, b: f64) -> CurveResult<f64> {
        if b <= a {
            return Err(CurveError::invalid_value("invalid forward interval"));
        }
        Ok(portable::log(self.discount_factor(a)? / self.discount_factor(b)?) / (b - a))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_rate_shapes_add_up_to_a_parallel_shift() {
        let ladder = [2.0, 5.0, 10.0, 30.0];
        for tenor in [0.0, 1.0, 2.0, 3.5, 5.0, 7.0, 10.0, 20.0, 30.0, 45.0] {
            let total: f64 = ShiftShape::key_rates(&ladder)
                .map(|shape| shape.weight_at(tenor))
                .sum();
            assert!((total - 1.0).abs() < 1e-15, "{total} at {tenor}");
        }
    }

    #[test]
    fn a_key_rate_shape_falls_to_nothing_at_its_neighbours() {
        let shape = ShiftShape::KeyRate {
            left_tenor: Some(2.0),
            key_tenor: 5.0,
            right_tenor: Some(10.0),
        };
        let weights = [1.0, 2.0, 3.5, 5.0, 7.5, 10.0, 12.0].map(|t| shape.weight_at(t));
        assert_eq!(weights, [0.0, 0.0, 0.5, 1.0, 0.5, 0.0, 0.0]);
    }
}
