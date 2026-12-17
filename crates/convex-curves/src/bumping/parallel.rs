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
    use super::*;
    use approx::assert_relative_eq;

    #[test]
    fn a_bump_in_basis_points_is_its_decimal_shift() {
        let bump = ParallelBump::new(25.0);
        assert_relative_eq!(bump.shift_bps(), 25.0);
        assert_relative_eq!(bump.shift_decimal(), 0.0025);
        assert_eq!(bump.shift_at(0.5), bump.shift_at(30.0));
    }
}
