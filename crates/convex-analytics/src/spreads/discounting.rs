//! Time and discounting measured from settlement, whatever the curve's own date.

use convex_core::types::Date;
use convex_curves::RateCurveDyn;

use crate::error::{AnalyticsError, AnalyticsResult};

/// Years of 365 days from settlement.
pub(super) fn years_from(settlement: Date, date: Date) -> f64 {
    settlement.days_between(&date) as f64 / 365.0
}

/// The curve's discount factor from `settlement`, not its reference date, to a later date.
pub(super) fn discount_from_settlement<C: RateCurveDyn + ?Sized>(
    curve: &C,
    settlement: Date,
) -> AnalyticsResult<impl Fn(Date) -> AnalyticsResult<f64> + '_> {
    let from_curve_date = move |date: Date| curve.discount_factor(curve.date_to_tenor(date)?);
    let to_settlement = checked_discount_factor(from_curve_date(settlement)?, settlement)?;
    Ok(move |date: Date| checked_discount_factor(from_curve_date(date)? / to_settlement, date))
}

fn checked_discount_factor(factor: f64, date: Date) -> AnalyticsResult<f64> {
    if factor.is_finite() && factor > 0.0 {
        Ok(factor)
    } else {
        Err(AnalyticsError::CurveError(format!(
            "discount factor {factor} on {date}"
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use convex_core::types::Compounding;
    use convex_curves::CurveResult;

    /// Worth next to nothing on its own date and one from then on.
    struct BrokenCurve {
        reference_date: Date,
    }

    impl RateCurveDyn for BrokenCurve {
        fn discount_factor(&self, t: f64) -> CurveResult<f64> {
            Ok(if t > 0.0 { 1.0 } else { 1e-310 })
        }
        fn zero_rate(&self, _: f64, _: Compounding) -> CurveResult<f64> {
            unimplemented!()
        }
        fn forward_rate(&self, _: f64, _: f64) -> CurveResult<f64> {
            unimplemented!()
        }
        fn instantaneous_forward(&self, _: f64) -> CurveResult<f64> {
            unimplemented!()
        }
        fn reference_date(&self) -> Date {
            self.reference_date
        }
        fn max_date(&self) -> Date {
            self.reference_date.add_days(365)
        }
    }

    #[test]
    fn a_discount_factor_too_large_to_hold_is_refused() {
        let settlement = Date::from_ymd(2026, 6, 15).unwrap();
        let curve = BrokenCurve {
            reference_date: settlement,
        };
        let discount = discount_from_settlement(&curve, settlement).unwrap();
        assert!(matches!(
            discount(settlement.add_days(90)),
            Err(AnalyticsError::CurveError(_))
        ));
    }
}
