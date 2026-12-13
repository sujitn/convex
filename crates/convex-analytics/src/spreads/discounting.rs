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
    let discount_to = move |date: Date| -> AnalyticsResult<f64> {
        let factor = curve.discount_factor(curve.date_to_tenor(date)?)?;
        if factor.is_finite() && factor > 0.0 {
            Ok(factor)
        } else {
            Err(AnalyticsError::CurveError(format!(
                "discount factor {factor} on {date}"
            )))
        }
    };
    let to_settlement = discount_to(settlement)?;
    Ok(move |date: Date| Ok(discount_to(date)? / to_settlement))
}
