//! Discount Margin (DM) calculation for Floating Rate Notes.
//!
//! The discount margin is the spread over forward rates that, when added to
//! projected coupons and used for discounting, makes the present value of
//! an FRN's cash flows equal to its market price.
//!
//! Prices and call prices are per 100 of face. Projection and discounting run from settlement,
//! whatever the curves' dates, and a curve dated after settlement is refused.

use convex_math::portable;
use rust_decimal::prelude::*;
use rust_decimal::Decimal;

use convex_bonds::instruments::{CallableFloatingRateNote, FloatingRateNote};
use convex_bonds::traits::Bond;
use convex_core::types::{Date, Spread, SpreadType};
use convex_curves::curves::ForwardCurve;
use convex_curves::RateCurveDyn;
use convex_math::solvers::{brent, SolverConfig};

use crate::error::{AnalyticsError, AnalyticsResult};
use crate::spreads::discounting::{discount_from_settlement, years_from};

/// A payment per 100 of face, discounted to settlement on the curve alone.
struct DiscountedPayment {
    years_from_settlement: f64,
    value: f64,
}

/// The dirty price per 100 of face when the payments are discounted at a further `margin`.
fn price_at_margin(payments: &[DiscountedPayment], margin: f64) -> f64 {
    payments
        .iter()
        .map(|payment| payment.value * portable::exp(-margin * payment.years_from_settlement))
        .sum()
}

/// Discount Margin calculator for floating rate notes.
pub struct DiscountMarginCalculator<'a, C: RateCurveDyn + ?Sized> {
    forward_curve: &'a ForwardCurve,
    discount_curve: &'a C,
    config: SolverConfig,
    in_progress_coupon: Option<Box<dyn Fn(Date, Date) -> f64 + 'a>>,
}

impl<'a, C: RateCurveDyn + ?Sized> DiscountMarginCalculator<'a, C> {
    /// Build a calculator over the given forward and discount curves.
    #[must_use]
    pub fn new(forward_curve: &'a ForwardCurve, discount_curve: &'a C) -> Self {
        Self {
            forward_curve,
            discount_curve,
            config: SolverConfig::new(1e-10, 100),
            in_progress_coupon: None,
        }
    }

    /// Set the solver tolerance.
    #[must_use]
    pub fn with_tolerance(mut self, tolerance: f64) -> Self {
        self.config = SolverConfig::new(tolerance, self.config.max_iterations);
        self
    }

    /// Set the solver max iterations.
    #[must_use]
    pub fn with_max_iterations(mut self, max_iterations: u32) -> Self {
        self.config = SolverConfig::new(self.config.tolerance, max_iterations);
        self
    }

    /// Override the in-progress coupon amount for periods straddling
    /// settlement, given the dates it accrues between: the period's, or its
    /// start and a call date inside it. The default uses the FRN's
    /// `current_rate`, which only reflects the last reset; pass an ARRC
    /// compound-in-arrears closure here to drive in-progress coupons off
    /// real fixings + a projection curve.
    #[must_use]
    pub fn with_in_progress_coupon<F>(mut self, f: F) -> Self
    where
        F: Fn(Date, Date) -> f64 + 'a,
    {
        self.in_progress_coupon = Some(Box::new(f));
        self
    }

    /// Discount margin solving the FRN to `dirty_price`.
    pub fn calculate(
        &self,
        frn: &FloatingRateNote,
        dirty_price: Decimal,
        settlement: Date,
    ) -> AnalyticsResult<Spread> {
        self.calculate_to_workout(frn, dirty_price, settlement, frn.maturity_date(), 100.0)
    }

    /// Dirty price per 100 of face at the given DM, held to maturity.
    pub fn price_with_dm(
        &self,
        frn: &FloatingRateNote,
        dm: f64,
        settlement: Date,
    ) -> AnalyticsResult<f64> {
        let payments = self.payments_to_workout(frn, settlement, frn.maturity_date(), 100.0)?;
        Ok(price_at_margin(&payments, dm))
    }

    /// The coupons accrued from `settlement`'s period to `workout_date` and the redemption on it
    /// at `redemption_price`. A workout inside a coupon period pays that period's coupon up to
    /// the day.
    fn payments_to_workout(
        &self,
        frn: &FloatingRateNote,
        settlement: Date,
        workout_date: Date,
        redemption_price: f64,
    ) -> AnalyticsResult<Vec<DiscountedPayment>> {
        let maturity = frn.maturity_date();
        if settlement >= maturity {
            return Err(AnalyticsError::InvalidSettlement {
                settlement: settlement.to_string(),
                maturity: maturity.to_string(),
            });
        }
        if workout_date <= settlement || workout_date > maturity {
            return Err(invalid(
                "the workout date must be after settlement and not after maturity",
            ));
        }
        let discount = discount_from_settlement(self.discount_curve, settlement)?;
        let projection_curve = self.forward_curve.discount_curve().as_ref();
        let projection_discount = discount_from_settlement(projection_curve, settlement)?;
        let payment = |date: Date, amount_per_100: f64| -> AnalyticsResult<DiscountedPayment> {
            Ok(DiscountedPayment {
                years_from_settlement: years_from(settlement, date),
                value: amount_per_100 * discount(date)?,
            })
        };

        let day_count = frn.day_count().to_day_count();
        let per_100 = 100.0 / float(frn.face_value())?;
        let mut payments = Vec::new();
        for flow in frn.cash_flows(settlement) {
            let (Some(start), Some(end)) = (flow.accrual_start, flow.accrual_end) else {
                return Err(invalid("an FRN coupon has no accrual period"));
            };
            if start >= workout_date {
                break;
            }
            let accrued_to = end.min(workout_date);
            let year_fraction =
                |to: Date| float(day_count.period_year_fraction(start, to, start, end));
            let is_in_progress = start < settlement;
            let coupon_per_100 = match self.in_progress_coupon.as_deref() {
                Some(coupon) if is_in_progress => coupon(start, accrued_to) * per_100,
                _ => {
                    let index_rate = if is_in_progress {
                        frn.current_rate().unwrap_or_default()
                    } else {
                        // The simple forward rate on the bond's own day count: a different span
                        // would scale the projected coupon.
                        let growth = projection_discount(start)? / projection_discount(end)?;
                        Decimal::from_f64_retain((growth - 1.0) / year_fraction(end)?)
                            .ok_or_else(|| invalid("a projected index rate is not finite"))?
                    };
                    100.0 * float(frn.effective_rate(index_rate))? * year_fraction(accrued_to)?
                }
            };
            payments.push(payment(accrued_to, coupon_per_100)?);
        }
        if payments.is_empty() {
            return Err(invalid("the FRN has no coupon after settlement"));
        }
        payments.push(payment(workout_date, redemption_price)?);
        Ok(payments)
    }

    /// Minimum DM across DM-to-each-call (using each entry's call price)
    /// and plain DM-to-maturity. Returns `(dm, workout_date)`.
    pub fn discount_margin_to_worst(
        &self,
        cfrn: &CallableFloatingRateNote,
        dirty_price: Decimal,
        settlement: Date,
    ) -> AnalyticsResult<(Spread, Date)> {
        let frn = cfrn.base_frn();
        let mut worst = self.calculate(frn, dirty_price, settlement)?;
        let mut worst_date = frn.maturity_date();
        for call_date in cfrn.all_workout_dates(settlement) {
            let call_price = cfrn
                .call_price_on(call_date)
                .ok_or_else(|| invalid("the note is not callable on a workout date"))?;
            let margin =
                self.calculate_to_workout(frn, dirty_price, settlement, call_date, call_price)?;
            if margin.as_bps() < worst.as_bps() {
                worst = margin;
                worst_date = call_date;
            }
        }
        Ok((worst, worst_date))
    }

    /// Solves for the DM that prices the bond to `dirty_price` when it is
    /// redeemed on `workout_date` at `redemption_price` per 100 and the
    /// interest accrued to that day. Mirrors `CallableBond::yield_to_call_date` for FRNs.
    pub fn calculate_to_workout(
        &self,
        frn: &FloatingRateNote,
        dirty_price: Decimal,
        settlement: Date,
        workout_date: Date,
        redemption_price: f64,
    ) -> AnalyticsResult<Spread> {
        let target_price = float(dirty_price)?;
        if target_price <= 0.0 {
            return Err(invalid("the dirty price must be positive"));
        }
        let payments = self.payments_to_workout(frn, settlement, workout_date, redemption_price)?;
        let objective = |margin: f64| price_at_margin(&payments, margin) - target_price;

        // A premium lost or a discount earned within days of a call is a margin of any size.
        let (mut lowest, mut highest) = (-0.05, 0.20);
        while objective(lowest) < 0.0 && lowest > -MARGIN_LIMIT {
            lowest *= 2.0;
        }
        while objective(highest) > 0.0 && highest < MARGIN_LIMIT {
            highest *= 2.0;
        }
        let result = brent(objective, lowest, highest, &self.config).map_err(|_| {
            AnalyticsError::SolverConvergenceFailed {
                solver: "DM Brent".to_string(),
                iterations: self.config.max_iterations,
                residual: 0.0,
            }
        })?;
        let margin_bps = Decimal::from_f64_retain(result.root * 10_000.0)
            .ok_or_else(|| invalid("the discount margin is not finite"))?;
        Ok(Spread::new(margin_bps, SpreadType::DiscountMargin))
    }
}

/// Where the bracket stops widening, as a rate: ten points lost in the last day before a call is
/// about -35.
const MARGIN_LIMIT: f64 = 1_000.0;

fn invalid(reason: &str) -> AnalyticsError {
    AnalyticsError::InvalidInput(reason.to_string())
}

fn float(value: Decimal) -> AnalyticsResult<f64> {
    value
        .to_f64()
        .ok_or_else(|| invalid("an FRN term or price is out of range"))
}

/// Simple margin at a `dirty_price` per 100 of face (flat forward assumption).
pub fn simple_margin(
    frn: &FloatingRateNote,
    dirty_price: Decimal,
    current_index: Decimal,
    settlement: Date,
) -> Spread {
    let Some(maturity) = frn.maturity() else {
        return Spread::new(Decimal::ZERO, SpreadType::DiscountMargin);
    };

    let remaining_years = years_from(settlement, maturity);

    if remaining_years <= 0.0 || dirty_price <= Decimal::ZERO {
        return Spread::new(Decimal::ZERO, SpreadType::DiscountMargin);
    }

    let price = dirty_price;
    let quoted_spread = frn.spread_decimal();

    let coupon_rate = current_index + quoted_spread;

    let annual_coupon = Decimal::ONE_HUNDRED * coupon_rate;
    let current_yield = annual_coupon / price;

    let redemption_effect = (Decimal::ONE_HUNDRED - price)
        / (price * Decimal::from_f64_retain(remaining_years).unwrap_or(Decimal::ONE));

    let simple_margin = current_yield + redemption_effect - current_index;

    let margin_bps = (simple_margin * Decimal::from(10_000)).round();

    Spread::new(margin_bps, SpreadType::DiscountMargin)
}

/// Calculates the Z-DM (zero discount margin) for an FRN.
pub fn z_discount_margin<C: RateCurveDyn + ?Sized>(
    frn: &FloatingRateNote,
    dirty_price: Decimal,
    forward_curve: &ForwardCurve,
    discount_curve: &C,
    settlement: Date,
) -> AnalyticsResult<Spread> {
    DiscountMarginCalculator::new(forward_curve, discount_curve).calculate(
        frn,
        dirty_price,
        settlement,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use convex_bonds::types::RateIndex;
    use convex_curves::curves::DiscountCurveBuilder;
    use convex_curves::InterpolationMethod;
    use rust_decimal_macros::dec;
    use std::sync::Arc;

    fn date(y: i32, m: u32, d: u32) -> Date {
        Date::from_ymd(y, m, d).unwrap()
    }

    fn create_sample_frn() -> FloatingRateNote {
        FloatingRateNote::builder()
            .cusip_unchecked("TEST12345")
            .index(RateIndex::Sofr)
            .spread_bps(50)
            .face_value(dec!(100))
            .maturity(date(2027, 6, 15))
            .issue_date(date(2025, 6, 15))
            .corporate_sofr()
            .build()
            .unwrap()
    }

    fn create_sample_discount_curve() -> impl RateCurveDyn {
        DiscountCurveBuilder::new(date(2025, 6, 15))
            .add_pillar(0.25, 0.9875)
            .add_pillar(0.5, 0.975)
            .add_pillar(1.0, 0.95)
            .add_pillar(2.0, 0.90)
            .add_pillar(5.0, 0.78)
            .with_interpolation(InterpolationMethod::LogLinear)
            .with_extrapolation()
            .build()
            .unwrap()
    }

    fn create_sample_forward_curve(discount_curve: Arc<dyn RateCurveDyn>) -> ForwardCurve {
        ForwardCurve::from_months(discount_curve, 3)
    }

    #[test]
    fn test_calculator_creation() {
        let discount = create_sample_discount_curve();
        let discount_arc: Arc<dyn RateCurveDyn> = Arc::new(discount);
        let forward = create_sample_forward_curve(discount_arc.clone());

        let _calc = DiscountMarginCalculator::new(&forward, discount_arc.as_ref())
            .with_tolerance(1e-8)
            .with_max_iterations(50);
    }

    #[test]
    fn test_in_progress_coupon_override_is_applied() {
        // Settlement mid-period (between 2025-06-15 and 2025-09-15) so
        // there's exactly one in-progress flow. A constant override moves
        // the in-progress coupon to a known number; pricing at dm=0 should
        // reflect the change relative to the default.
        use std::cell::Cell;
        let discount = create_sample_discount_curve();
        let discount_arc: Arc<dyn RateCurveDyn> = Arc::new(discount);
        let forward = create_sample_forward_curve(discount_arc.clone());
        let frn = create_sample_frn();
        let settlement = date(2025, 8, 1);

        let baseline = DiscountMarginCalculator::new(&forward, discount_arc.as_ref())
            .price_with_dm(&frn, 0.0, settlement)
            .unwrap();

        let calls = Cell::new(0u32);
        let bumped = DiscountMarginCalculator::new(&forward, discount_arc.as_ref())
            .with_in_progress_coupon(|_start, _end| {
                calls.set(calls.get() + 1);
                5.0
            })
            .price_with_dm(&frn, 0.0, settlement)
            .unwrap();

        assert!(calls.get() >= 1, "override never invoked");
        assert!(
            (bumped - baseline).abs() > 1e-6,
            "override had no effect: baseline={baseline} bumped={bumped}"
        );
    }

    #[test]
    fn test_price_with_dm_par() {
        let discount = create_sample_discount_curve();
        let discount_arc: Arc<dyn RateCurveDyn> = Arc::new(discount);
        let forward = create_sample_forward_curve(discount_arc.clone());
        let frn = create_sample_frn();
        let settlement = date(2025, 6, 15);

        let calc = DiscountMarginCalculator::new(&forward, discount_arc.as_ref());

        let price_zero_dm = calc.price_with_dm(&frn, 0.0, settlement).unwrap();
        assert!(
            price_zero_dm > 90.0 && price_zero_dm < 110.0,
            "Price {} out of range",
            price_zero_dm
        );

        let price_50bps = calc.price_with_dm(&frn, 0.0050, settlement).unwrap();
        assert!(price_50bps < price_zero_dm, "Price with DM should be lower");
    }

    #[test]
    fn test_callable_frn_dm_to_worst_premium_bond() {
        // Premium-priced callable FRN: investor's worst case is being called
        // at par on the first call date — DM-to-call should be lower than
        // DM-to-maturity, and the chosen workout should be the first call.
        use convex_bonds::instruments::{CallableFloatingRateNote, FloatingRateNote};
        use convex_bonds::types::{CallEntry, CallSchedule, CallType, RateIndex};
        let discount = create_sample_discount_curve();
        let discount_arc: Arc<dyn RateCurveDyn> = Arc::new(discount);
        let forward = create_sample_forward_curve(discount_arc.clone());

        let frn = FloatingRateNote::builder()
            .cusip_unchecked("CFRNTEST1")
            .index(RateIndex::Sofr)
            .spread_bps(125)
            .face_value(dec!(100))
            .maturity(date(2030, 6, 15))
            .issue_date(date(2025, 6, 15))
            .corporate_sofr()
            .build()
            .unwrap();

        let schedule = CallSchedule::new(CallType::Bermudan)
            .with_entry(CallEntry::new(date(2027, 6, 15), 100.0))
            .with_entry(CallEntry::new(date(2028, 6, 15), 100.0));
        let cfrn = CallableFloatingRateNote::new(frn.clone(), schedule);

        let calc = DiscountMarginCalculator::new(&forward, discount_arc.as_ref());
        let settlement = date(2026, 6, 15);
        let dirty_price = dec!(101.0); // premium

        let dm_to_mat = calc.calculate(&frn, dirty_price, settlement).unwrap();
        let (dm_worst, worst_date) = calc
            .discount_margin_to_worst(&cfrn, dirty_price, settlement)
            .unwrap();

        // Premium bond → call shortens duration, DM-to-call < DM-to-maturity.
        assert!(
            dm_worst.as_bps() <= dm_to_mat.as_bps(),
            "DM-to-worst {} should be <= DM-to-maturity {}",
            dm_worst.as_bps(),
            dm_to_mat.as_bps()
        );
        // First call dates exist between 2027-06 and 2028-06; worst should be one of them.
        assert!(
            worst_date == date(2027, 6, 15) || worst_date == date(2028, 6, 15),
            "expected a call workout, got {worst_date}"
        );
    }

    #[test]
    fn test_callable_frn_dm_to_worst_discount_bond() {
        // Discount-priced callable FRN: investor expects to hold to maturity
        // (call is OTM for issuer), so DM-to-worst should equal DM-to-maturity
        // and the workout date should be the maturity itself.
        use convex_bonds::instruments::{CallableFloatingRateNote, FloatingRateNote};
        use convex_bonds::types::{CallEntry, CallSchedule, CallType, RateIndex};
        let discount = create_sample_discount_curve();
        let discount_arc: Arc<dyn RateCurveDyn> = Arc::new(discount);
        let forward = create_sample_forward_curve(discount_arc.clone());

        let frn = FloatingRateNote::builder()
            .cusip_unchecked("CFRNTEST2")
            .index(RateIndex::Sofr)
            .spread_bps(50)
            .face_value(dec!(100))
            .maturity(date(2030, 6, 15))
            .issue_date(date(2025, 6, 15))
            .corporate_sofr()
            .build()
            .unwrap();

        let maturity = frn.maturity().unwrap();
        let schedule = CallSchedule::new(CallType::Bermudan)
            .with_entry(CallEntry::new(date(2028, 6, 15), 100.0));
        let cfrn = CallableFloatingRateNote::new(frn.clone(), schedule);

        let calc = DiscountMarginCalculator::new(&forward, discount_arc.as_ref());
        let settlement = date(2026, 6, 15);
        let dirty_price = dec!(98.5);

        let dm_to_mat = calc.calculate(&frn, dirty_price, settlement).unwrap();
        let (dm_worst, worst_date) = calc
            .discount_margin_to_worst(&cfrn, dirty_price, settlement)
            .unwrap();

        // Discount bond → calling at par makes DM-to-call higher; min stays
        // on the maturity branch.
        assert_eq!(worst_date, maturity);
        assert!(
            (dm_worst.as_bps() - dm_to_mat.as_bps()).abs() <= Decimal::from(1),
            "expected DM-to-worst ≈ DM-to-maturity, got {} vs {}",
            dm_worst.as_bps(),
            dm_to_mat.as_bps()
        );
    }

    #[test]
    fn test_simple_margin() {
        let frn = create_sample_frn();
        let settlement = date(2025, 6, 15);
        let dirty_price = dec!(99.50);
        let current_index = dec!(0.0525);

        let margin = simple_margin(&frn, dirty_price, current_index, settlement);

        assert!(
            margin.as_bps() > Decimal::ZERO,
            "Margin should be positive for discount bond"
        );
    }

    #[test]
    fn test_simple_margin_par() {
        let frn = create_sample_frn();
        let settlement = date(2025, 6, 15);
        let dirty_price = dec!(100.0);
        let current_index = dec!(0.05);

        let margin = simple_margin(&frn, dirty_price, current_index, settlement);

        let margin_bps = margin.as_bps().to_f64().unwrap();
        assert!(
            (margin_bps - 50.0).abs() < 5.0,
            "At par, simple margin should be close to quoted spread: {} bps",
            margin_bps
        );
    }
}
