//! Key-rate bumping.
//!
//! A key-rate bump shifts the curve's continuous zero rates in a triangle: the whole shift at its
//! key tenor, falling linearly to nothing at the key tenors either side, and flat beyond the first
//! and last. The bumps of one ladder add up to a parallel shift.

use super::zero_shift::ZeroRateShift;

/// The default key-rate ladder of risk and of scenarios: the bill, note and bond maturities.
pub const STANDARD_KEY_RATE_TENORS: &[f64] =
    &[0.25, 0.5, 1.0, 2.0, 3.0, 5.0, 7.0, 10.0, 20.0, 30.0];

/// A key-rate bump at one tenor: a triangle that falls to nothing at its neighbours. Apply it with
/// [`ShiftedZeroCurve::new`](super::ShiftedZeroCurve::new).
///
/// ```
/// use convex_curves::bumping::KeyRateBump;
///
/// let five_year = KeyRateBump::new(5.0, 1.0);
/// assert_eq!(five_year.weight_at(5.0), 1.0);
/// assert_eq!(five_year.weight_at(4.0), 0.5);
/// assert_eq!(five_year.weight_at(7.0), 0.0);
/// ```
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct KeyRateBump {
    /// The key tenor (in years) where bump is centered.
    key_tenor: f64,
    /// Shift amount in basis points.
    shift_bps: f64,
    /// Left neighbor tenor (for triangular weight).
    left_tenor: Option<f64>,
    /// Right neighbor tenor (for triangular weight).
    right_tenor: Option<f64>,
}

impl KeyRateBump {
    /// Creates a new key-rate bump whose neighbors are those of `key_tenor` in
    /// [`STANDARD_KEY_RATE_TENORS`], whatever ladder it belongs to. The bumps of
    /// another ladder made this way leave gaps and do not add up to a parallel
    /// shift: use [`Self::custom_profile`] for them.
    ///
    /// # Arguments
    ///
    /// * `key_tenor` - The tenor (in years) at which to center the bump
    /// * `shift_bps` - Shift in basis points (1bp = 0.0001)
    #[must_use]
    pub fn new(key_tenor: f64, shift_bps: f64) -> Self {
        let (left, right) = Self::find_neighbors(key_tenor, STANDARD_KEY_RATE_TENORS);
        Self {
            key_tenor,
            shift_bps,
            left_tenor: left,
            right_tenor: right,
        }
    }

    /// Creates a key-rate bump with custom neighbor tenors.
    ///
    /// Use this when you have a non-standard set of key tenors.
    #[must_use]
    pub fn with_neighbors(
        key_tenor: f64,
        shift_bps: f64,
        left_tenor: Option<f64>,
        right_tenor: Option<f64>,
    ) -> Self {
        Self {
            key_tenor,
            shift_bps,
            left_tenor,
            right_tenor,
        }
    }

    /// Creates a set of standard key-rate bumps for a full profile.
    ///
    /// Returns one bump for each standard key tenor.
    #[must_use]
    pub fn standard_profile(shift_bps: f64) -> Vec<Self> {
        STANDARD_KEY_RATE_TENORS
            .iter()
            .map(|&t| Self::new(t, shift_bps))
            .collect()
    }

    /// Creates a set of key-rate bumps for custom tenors, each a triangle
    /// between its neighbors in `tenors`, which must be in increasing order.
    #[must_use]
    pub fn custom_profile(tenors: &[f64], shift_bps: f64) -> Vec<Self> {
        tenors
            .iter()
            .enumerate()
            .map(|(i, &t)| {
                let left = if i > 0 { Some(tenors[i - 1]) } else { None };
                let right = tenors.get(i + 1).copied();
                Self::with_neighbors(t, shift_bps, left, right)
            })
            .collect()
    }

    /// Returns the key tenor.
    #[must_use]
    pub fn key_tenor(&self) -> f64 {
        self.key_tenor
    }

    /// Returns the shift in basis points.
    #[must_use]
    pub fn shift_bps(&self) -> f64 {
        self.shift_bps
    }

    /// Returns the shift as a decimal.
    #[must_use]
    pub fn shift_decimal(&self) -> f64 {
        self.shift_bps / 10_000.0
    }

    /// Computes the triangular weight at a given tenor.
    ///
    /// The weight is:
    /// - 1.0 at the key tenor
    /// - Linearly decreasing to 0 at adjacent key tenors
    /// - 0 outside the range [left_neighbor, right_neighbor]
    ///
    /// The key tenor alone has the whole weight, however close its neighbours, so the bumps of one
    /// ladder never both take a tenor.
    #[must_use]
    pub fn weight_at(&self, t: f64) -> f64 {
        if t < self.key_tenor {
            // Left side of triangle
            match self.left_tenor {
                Some(left) if t >= left => {
                    // Linear interpolation from 0 at left to 1 at key
                    (t - left) / (self.key_tenor - left)
                }
                Some(left) if t < left => 0.0,
                // No left neighbor - flat from 0 to key_tenor (undefined for t < 0)
                None if t >= 0.0 => 1.0,
                None => 0.0,
                _ => 0.0,
            }
        } else {
            // Right side of triangle
            match self.right_tenor {
                Some(right) if t <= right => {
                    // Linear interpolation from 1 at key to 0 at right
                    (right - t) / (right - self.key_tenor)
                }
                Some(right) if t > right => 0.0,
                None => {
                    // No right neighbor - flat from key_tenor onwards
                    1.0
                }
                _ => 0.0,
            }
        }
    }

    /// Finds left and right neighbors for a tenor in a sorted list.
    fn find_neighbors(tenor: f64, key_tenors: &[f64]) -> (Option<f64>, Option<f64>) {
        let mut left = None;
        let mut right = None;

        for &kt in key_tenors {
            if kt < tenor {
                left = Some(kt);
            } else if kt > tenor && right.is_none() {
                right = Some(kt);
                break;
            }
        }

        (left, right)
    }
}

impl ZeroRateShift for KeyRateBump {
    fn shift_at(&self, t: f64) -> f64 {
        self.weight_at(t) * self.shift_bps / 10_000.0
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

    fn semiannual_curve() -> RateCurve<DiscreteCurve> {
        RateCurve::new(
            DiscreteCurve::new(
                Date::from_ymd(2024, 1, 1).unwrap(),
                vec![1.0, 2.0, 3.0, 5.0, 7.0, 10.0, 20.0, 30.0],
                vec![0.04, 0.042, 0.044, 0.046, 0.048, 0.05, 0.052, 0.054],
                ValueType::ZeroRate {
                    compounding: Compounding::SemiAnnual,
                    day_count: DayCountConvention::Act365Fixed,
                },
                InterpolationMethod::Linear,
            )
            .unwrap(),
        )
    }

    #[test]
    fn test_key_rate_bump_creation() {
        let bump = KeyRateBump::new(5.0, 1.0);
        assert_relative_eq!(bump.key_tenor(), 5.0);
        assert_relative_eq!(bump.shift_bps(), 1.0);
        assert_relative_eq!(bump.shift_decimal(), 0.0001);
    }

    #[test]
    fn test_weight_at_neighbors() {
        // 5Y has neighbors 3Y and 7Y in standard tenors
        let bump = KeyRateBump::new(5.0, 1.0);
        assert_eq!(bump.weight_at(5.0), 1.0);
        assert_relative_eq!(bump.weight_at(3.0), 0.0, epsilon = 1e-10);
        assert_relative_eq!(bump.weight_at(7.0), 0.0, epsilon = 1e-10);
        assert_relative_eq!(bump.weight_at(4.0), 0.5, epsilon = 1e-10);
        assert_relative_eq!(bump.weight_at(6.0), 0.5, epsilon = 1e-10);
        assert_eq!(bump.weight_at(1.0), 0.0);
        assert_eq!(bump.weight_at(15.0), 0.0);
    }

    /// The standard ladder runs from 7 to 10 to 20 years: no 15 or 25.
    #[test]
    fn a_standard_bump_at_ten_years_runs_to_seven_and_twenty() {
        let bump = KeyRateBump::new(10.0, 1.0);
        assert_eq!(bump.weight_at(7.0), 0.0);
        assert_eq!(bump.weight_at(15.0), 0.5);
        assert_eq!(bump.weight_at(20.0), 0.0);
    }

    #[test]
    fn the_first_and_last_bumps_are_flat_beyond_their_tenor() {
        let first = KeyRateBump::new(0.25, 1.0);
        assert_eq!(first.weight_at(0.0), 1.0);
        assert_eq!(first.weight_at(0.125), 1.0);
        let last = KeyRateBump::new(30.0, 1.0);
        assert_eq!(last.weight_at(30.0), 1.0);
        assert_eq!(last.weight_at(40.0), 1.0);
    }

    /// Of a ladder whose tenors are closer than any tolerance, each tenor still has one bump's
    /// whole weight and the other's none.
    #[test]
    fn close_key_tenors_do_not_both_take_a_tenor() {
        let tenors = [5.0, 5.0 + 5e-11];
        let ladder = KeyRateBump::custom_profile(&tenors, 1.0);
        for (i, &t) in tenors.iter().enumerate() {
            let weights: Vec<f64> = ladder.iter().map(|bump| bump.weight_at(t)).collect();
            let mut expected = [0.0; 2];
            expected[i] = 1.0;
            assert_eq!(weights, expected, "{t}");
        }
    }

    #[test]
    fn test_standard_profile() {
        let profile = KeyRateBump::standard_profile(1.0);
        let tenors: Vec<f64> = profile.iter().map(KeyRateBump::key_tenor).collect();
        assert_eq!(tenors, STANDARD_KEY_RATE_TENORS);
    }

    #[test]
    fn test_custom_profile() {
        let profile = KeyRateBump::custom_profile(&[1.0, 5.0, 10.0], 1.0);
        assert_eq!(
            profile,
            [
                KeyRateBump::with_neighbors(1.0, 1.0, None, Some(5.0)),
                KeyRateBump::with_neighbors(5.0, 1.0, Some(1.0), Some(10.0)),
                KeyRateBump::with_neighbors(10.0, 1.0, Some(5.0), None),
            ]
        );
    }

    /// The continuous zero rate moves by the triangle's share of the shift, on a curve of
    /// semiannual rates as on any other.
    #[test]
    fn a_key_rate_bump_moves_the_continuous_zero_rates_in_its_triangle() {
        let semiannual = semiannual_curve();
        let curve: &dyn RateCurveDyn = &semiannual;
        let bumped = ShiftedZeroCurve::new(curve, KeyRateBump::new(5.0, 100.0));
        for (t, share) in [(3.0, 0.0), (4.0, 0.5), (5.0, 1.0), (6.0, 0.5), (7.0, 0.0)] {
            let moved = bumped.zero_rate(t, Compounding::Continuous).unwrap()
                - curve.zero_rate(t, Compounding::Continuous).unwrap();
            assert_relative_eq!(moved, 0.01 * share, epsilon = 1e-12);
        }
    }

    #[test]
    fn a_standard_ladder_adds_up_to_a_parallel_shift() {
        let ladder = KeyRateBump::standard_profile(1.0);
        for t in [0.0, 0.1, 0.25, 1.5, 4.0, 10.0, 15.0, 25.0, 30.0, 50.0] {
            let total: f64 = ladder.iter().map(|bump| bump.shift_at(t)).sum();
            assert_relative_eq!(total, 0.0001, epsilon = 1e-15);
        }
    }
}
