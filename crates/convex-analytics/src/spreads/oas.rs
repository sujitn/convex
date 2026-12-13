//! Option-Adjusted Spread (OAS) calculator.
//!
//! OAS is the constant spread that, when added to the short rate at
//! every tree node, makes the model price equal the market price.
//!
//! Prices and call prices are per 100 of face, and discounting runs from settlement, whatever
//! the curve's date. A call pays its price and accrued interest, beside any coupon due that
//! day. The approximations: a call is exercised only on a payment date or where a call entry
//! starts, whatever the [`CallType`](convex_bonds::types::CallType); notice and puts are
//! ignored; the solved OAS is rounded to a whole basis point.
//!
//! Use [`crate::optional_bond`] for declared model inputs, notice and exercise cash, puts,
//! fractional OAS and numerical diagnostics.

use convex_math::portable;
use rust_decimal::prelude::ToPrimitive;
use rust_decimal::Decimal;

use convex_bonds::instruments::CallableBond;
use convex_bonds::options::{build_event_grid, HullWhite, ShortRateModel, TrinomialTree};
use convex_bonds::traits::{Bond, EmbeddedOptionBond};
use convex_core::types::{Date, Spread, SpreadType};
use convex_curves::RateCurveDyn;
use convex_curves::{Compounding, CurveResult};
use convex_math::solvers::{brent, SolverConfig};

use crate::error::{AnalyticsError, AnalyticsResult};
use crate::spreads::ZSpreadCalculator;

/// A wrapper curve that applies a parallel shift to all rates.
struct ShiftedCurve<'a> {
    base: &'a dyn RateCurveDyn,
    shift: f64,
}

impl<'a> ShiftedCurve<'a> {
    fn new(base: &'a dyn RateCurveDyn, shift: f64) -> Self {
        Self { base, shift }
    }
}

impl RateCurveDyn for ShiftedCurve<'_> {
    fn discount_factor(&self, t: f64) -> CurveResult<f64> {
        let base_df = self.base.discount_factor(t)?;

        if t <= 0.0 {
            return Ok(base_df);
        }

        let base_rate = -portable::log(base_df) / t;
        let shifted_rate = base_rate + self.shift;
        let shifted_df = portable::exp(-shifted_rate * t);

        Ok(shifted_df)
    }

    fn reference_date(&self) -> Date {
        self.base.reference_date()
    }

    fn date_to_tenor(&self, date: Date) -> CurveResult<f64> {
        self.base.date_to_tenor(date)
    }

    fn max_date(&self) -> Date {
        self.base.max_date()
    }

    fn zero_rate(&self, t: f64, compounding: Compounding) -> CurveResult<f64> {
        let base_rate = self.base.zero_rate(t, compounding)?;
        Ok(base_rate + self.shift)
    }

    fn forward_rate(&self, t1: f64, t2: f64) -> CurveResult<f64> {
        let base_fwd = self.base.forward_rate(t1, t2)?;
        Ok(base_fwd + self.shift)
    }

    fn instantaneous_forward(&self, t: f64) -> CurveResult<f64> {
        let base_inst_fwd = self.base.instantaneous_forward(t)?;
        Ok(base_inst_fwd + self.shift)
    }
}

/// OAS calculator for callable bonds on a Hull-White trinomial tree.
pub struct OASCalculator {
    model: Box<dyn ShortRateModel>,
    tree_steps: usize,
}

/// Cached lattice + per-layer payoffs per 100 of face. Reused across OAS evaluations.
struct TreeContext {
    tree: TrinomialTree,
    step_amount: Vec<f64>,
    step_call: Vec<Option<f64>>,
}

/// Years of 365 days from settlement, the tree's time axis.
fn years_from(settlement: Date, date: Date) -> f64 {
    settlement.days_between(&date) as f64 / 365.0
}

/// The payments left after `settlement` if the bond is never called, per 100 of face.
fn cash_per_100(bond: &CallableBond, settlement: Date) -> AnalyticsResult<Vec<(Date, f64)>> {
    let base_bond = bond.base_bond();
    let cash: Vec<_> = base_bond
        .try_cash_flows(settlement)?
        .iter()
        .map(|flow| {
            (flow.amount * Decimal::ONE_HUNDRED / base_bond.face_value())
                .to_f64()
                .map(|amount| (flow.date, amount))
                .ok_or_else(|| AnalyticsError::InvalidInput("cash flow conversion".into()))
        })
        .collect::<AnalyticsResult<_>>()?;
    if cash.is_empty() {
        return Err(AnalyticsError::InvalidInput(
            "no cash flows after settlement".into(),
        ));
    }
    Ok(cash)
}

/// The curve's discount factor from `settlement`, not its reference date, to a later date.
fn discount_from_settlement(
    curve: &dyn RateCurveDyn,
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

/// The dates of the tree's layers from settlement to the last payment: every event, and about
/// `steps` in all.
fn layer_dates(settlement: Date, last_payment: Date, events: &[Date], steps: usize) -> Vec<Date> {
    let event_times: Vec<f64> = events
        .iter()
        .map(|date| years_from(settlement, *date))
        .collect();
    let mut dates: Vec<Date> =
        build_event_grid(years_from(settlement, last_payment), &event_times, steps)
            .iter()
            .map(|years| settlement.add_days((years * 365.0).round() as i64))
            .collect();
    dates.dedup();
    dates
}

impl OASCalculator {
    /// Creates a new OAS calculator.
    ///
    /// # Arguments
    ///
    /// * `model` - Short rate model (Hull-White, BDT, etc.)
    /// * `tree_steps` - Number of time steps (more = more accurate, slower)
    pub fn new<M: ShortRateModel + 'static>(model: M, tree_steps: usize) -> Self {
        Self {
            model: Box::new(model),
            tree_steps: tree_steps.max(10),
        }
    }

    /// Default Hull-White: 3% mean reversion, 200 tree steps.
    #[must_use]
    pub fn default_hull_white(volatility: f64) -> Self {
        Self::new(HullWhite::new(0.03, volatility), 200)
    }

    /// Creates a calculator with high precision settings.
    #[must_use]
    pub fn high_precision(volatility: f64) -> Self {
        Self::new(HullWhite::new(0.03, volatility), 500)
    }

    /// Returns the number of tree steps.
    #[must_use]
    pub fn tree_steps(&self) -> usize {
        self.tree_steps
    }

    /// Calculates OAS for a callable bond.
    ///
    /// # Arguments
    ///
    /// * `bond` - The callable bond
    /// * `dirty_price` - Market dirty price
    /// * `curve` - Interest rate curve
    /// * `settlement` - Settlement date
    ///
    /// # Returns
    ///
    /// OAS spread in basis points.
    pub fn calculate(
        &self,
        bond: &CallableBond,
        dirty_price: Decimal,
        curve: &dyn RateCurveDyn,
        settlement: Date,
    ) -> AnalyticsResult<Spread> {
        let target_price = dirty_price.to_f64().unwrap_or(100.0);

        // Tree depends only on curve+model — build once, Brent-solve OAS.
        let ctx = self.build_tree_context(bond, curve, settlement)?;
        let objective = |oas: f64| {
            self.price_on_tree(&ctx, oas)
                .map(|p| p - target_price)
                .unwrap_or(f64::NAN)
        };

        // Premium callables can need deeply negative OAS; widen the low side.
        let cfg = SolverConfig::new(1e-8, 100);
        let mut low = -0.05;
        let high = 0.10;
        let f_high = objective(high);
        let mut f_low = objective(low);
        while f_low.is_finite() && f_high.is_finite() && f_low * f_high > 0.0 && low > -0.50 {
            low -= 0.05;
            f_low = objective(low);
        }
        let result = brent(objective, low, high, &cfg).map_err(|e| {
            AnalyticsError::SolverConvergenceFailed {
                solver: format!("OAS Brent: {e}"),
                iterations: cfg.max_iterations,
                residual: 0.0,
            }
        })?;

        let oas_bps = result.root * 10000.0;
        Ok(Spread::new(
            Decimal::from_f64_retain(oas_bps.round()).unwrap_or(Decimal::ZERO),
            SpreadType::OAS,
        ))
    }

    /// Price on an event-aligned HW1F trinomial tree. Rebuilds the tree
    /// per call; root-solving should go through `calculate`.
    pub fn price_with_oas(
        &self,
        bond: &CallableBond,
        curve: &dyn RateCurveDyn,
        oas: f64,
        settlement: Date,
    ) -> AnalyticsResult<f64> {
        let ctx = self.build_tree_context(bond, curve, settlement)?;
        self.price_on_tree(&ctx, oas)
    }

    fn build_tree_context(
        &self,
        bond: &CallableBond,
        curve: &dyn RateCurveDyn,
        settlement: Date,
    ) -> AnalyticsResult<TreeContext> {
        let maturity = bond.maturity().ok_or_else(|| {
            AnalyticsError::InvalidInput("Bond has no maturity (perpetual)".to_string())
        })?;

        if settlement >= maturity {
            return Err(AnalyticsError::InvalidSettlement {
                settlement: settlement.to_string(),
                maturity: maturity.to_string(),
            });
        }

        let call_schedule = bond
            .call_schedule()
            .ok_or_else(|| AnalyticsError::InvalidInput("Bond has no call schedule".to_string()))?;
        let cash = cash_per_100(bond, settlement)?;
        // The redemption, which can be paid on a business day either side of maturity.
        let last_payment = cash[cash.len() - 1].0;
        let call_starts = call_schedule.entries.iter().map(|entry| entry.start_date);
        let events: Vec<Date> = cash
            .iter()
            .map(|(date, _)| *date)
            .chain(call_starts)
            .filter(|date| *date > settlement && *date < last_payment)
            .collect();
        let dates = layer_dates(settlement, last_payment, &events, self.tree_steps);
        let times: Vec<f64> = dates
            .iter()
            .map(|date| years_from(settlement, *date))
            .collect();

        let discount = discount_from_settlement(curve, settlement)?;
        let discounts = dates
            .iter()
            .map(|date| discount(*date))
            .collect::<AnalyticsResult<Vec<_>>>()?;

        let a = self.model.mean_reversion();
        let sigma = self.model.volatility(0.0);
        let tree = TrinomialTree::build_hull_white_on_grid(a, sigma, &times, &discounts);

        let layer_of = |date: Date| {
            dates
                .binary_search(&date)
                .map_err(|_| AnalyticsError::InvalidInput(format!("{date} is not on the tree")))
        };

        let mut step_amount = vec![0.0_f64; dates.len()];
        for (date, amount) in &cash {
            step_amount[layer_of(*date)?] += amount;
        }
        // The tree adds a layer's cash after its cap, so a coupon paid on the call date is the
        // holder's.
        let mut step_call: Vec<Option<f64>> = vec![None; dates.len()];
        for date in events {
            if let Some(call_price) = call_schedule.call_price_on(date) {
                let accrued = bond
                    .try_accrued_interest(date)?
                    .to_f64()
                    .ok_or_else(|| AnalyticsError::InvalidInput("accrued conversion".into()))?;
                step_call[layer_of(date)?] = Some(call_price + accrued);
            }
        }

        Ok(TreeContext {
            tree,
            step_amount,
            step_call,
        })
    }

    fn price_on_tree(&self, ctx: &TreeContext, oas: f64) -> AnalyticsResult<f64> {
        Ok(ctx
            .tree
            .price(oas, |i| ctx.step_amount[i], |i| ctx.step_call[i]))
    }

    /// Calculates effective duration using OAS.
    pub fn effective_duration(
        &self,
        bond: &CallableBond,
        curve: &dyn RateCurveDyn,
        oas: f64,
        settlement: Date,
    ) -> AnalyticsResult<f64> {
        let shift = 0.0001;

        let price = self.price_with_oas(bond, curve, oas, settlement)?;

        let curve_up = ShiftedCurve::new(curve, shift);
        let curve_down = ShiftedCurve::new(curve, -shift);

        let price_up = self.price_with_oas(bond, &curve_up, oas, settlement)?;
        let price_down = self.price_with_oas(bond, &curve_down, oas, settlement)?;

        if price.abs() < 1e-10 {
            return Err(AnalyticsError::InvalidInput("Price is zero".to_string()));
        }

        Ok((price_down - price_up) / (2.0 * price * shift))
    }

    /// Calculates effective convexity using OAS.
    pub fn effective_convexity(
        &self,
        bond: &CallableBond,
        curve: &dyn RateCurveDyn,
        oas: f64,
        settlement: Date,
    ) -> AnalyticsResult<f64> {
        let shift = 0.0001;

        let price = self.price_with_oas(bond, curve, oas, settlement)?;

        let curve_up = ShiftedCurve::new(curve, shift);
        let curve_down = ShiftedCurve::new(curve, -shift);

        let price_up = self.price_with_oas(bond, &curve_up, oas, settlement)?;
        let price_down = self.price_with_oas(bond, &curve_down, oas, settlement)?;

        if price.abs() < 1e-10 {
            return Err(AnalyticsError::InvalidInput("Price is zero".to_string()));
        }

        Ok((price_down + price_up - 2.0 * price) / (price * shift * shift))
    }

    /// Bullet PV at the same OAS minus the callable model price.
    pub fn option_value(
        &self,
        bond: &CallableBond,
        curve: &dyn RateCurveDyn,
        oas: f64,
        settlement: Date,
    ) -> AnalyticsResult<f64> {
        let callable_price = self.price_with_oas(bond, curve, oas, settlement)?;
        let straight_price = ZSpreadCalculator::new(curve).try_price_with_spread(
            bond.base_bond(),
            oas,
            settlement,
        )?;
        Ok(straight_price - callable_price)
    }

    /// OAS spread duration. Curve fixed, OAS shifts — tree reused across the 3 prices.
    pub fn oas_duration(
        &self,
        bond: &CallableBond,
        curve: &dyn RateCurveDyn,
        oas: f64,
        settlement: Date,
    ) -> AnalyticsResult<f64> {
        let shift = 0.0001;
        let ctx = self.build_tree_context(bond, curve, settlement)?;

        let price = self.price_on_tree(&ctx, oas)?;
        let price_up = self.price_on_tree(&ctx, oas + shift)?;
        let price_down = self.price_on_tree(&ctx, oas - shift)?;

        if price.abs() < 1e-10 {
            return Err(AnalyticsError::InvalidInput("Price is zero".to_string()));
        }

        Ok(-(price_up - price_down) / (2.0 * price * shift))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use convex_bonds::instruments::FixedRateBond;
    use convex_bonds::types::{CallEntry, CallSchedule, CallType};
    use convex_curves::curves::DiscountCurveBuilder;
    use rust_decimal_macros::dec;

    fn date(y: i32, m: u32, d: u32) -> Date {
        Date::from_ymd(y, m, d).unwrap()
    }

    fn create_flat_curve(rate: f64) -> impl RateCurveDyn {
        let ref_date = date(2024, 1, 15);
        // Start from t=0 with df=1 to ensure correct zero rate calculations
        // for very short tenors (avoids extrapolation issues with df->zero conversion)
        DiscountCurveBuilder::new(ref_date)
            .add_zero_rate(0.0001, rate) // Near-zero anchor point
            .add_zero_rate(0.01, rate)
            .add_zero_rate(0.25, rate)
            .add_zero_rate(0.5, rate)
            .add_zero_rate(1.0, rate)
            .add_zero_rate(2.0, rate)
            .add_zero_rate(5.0, rate)
            .add_zero_rate(10.0, rate)
            .with_extrapolation()
            .build()
            .unwrap()
    }

    fn create_callable_bond() -> CallableBond {
        let base = FixedRateBond::builder()
            .cusip_unchecked("123456789")
            .coupon_percent(5.0)
            .maturity(date(2029, 1, 15))
            .issue_date(date(2020, 1, 15))
            .us_corporate()
            .build()
            .unwrap();

        let call_schedule = CallSchedule::new(CallType::American)
            .with_entry(CallEntry::new(date(2025, 1, 15), 102.0))
            .with_entry(CallEntry::new(date(2027, 1, 15), 101.0))
            .with_entry(CallEntry::new(date(2028, 1, 15), 100.0));

        CallableBond::new(base, call_schedule)
    }

    #[test]
    fn test_calculator_creation() {
        let calc = OASCalculator::default_hull_white(0.01);
        assert_eq!(calc.tree_steps(), 200);
    }

    #[test]
    fn test_high_precision() {
        let calc = OASCalculator::high_precision(0.01);
        assert_eq!(calc.tree_steps(), 500);
    }

    #[test]
    fn test_price_with_zero_oas() {
        let calc = OASCalculator::new(HullWhite::new(0.03, 0.01), 50);
        let bond = create_callable_bond();
        let curve = create_flat_curve(0.05);
        let settlement = date(2024, 1, 17);

        let price = calc.price_with_oas(&bond, &curve, 0.0, settlement);
        assert!(price.is_ok());
        let p = price.unwrap();

        assert!(
            p > 70.0 && p < 130.0,
            "Price {} is out of reasonable range",
            p
        );
    }

    #[test]
    fn test_price_increases_with_negative_oas() {
        let calc = OASCalculator::new(HullWhite::new(0.03, 0.01), 50);
        let bond = create_callable_bond();
        let curve = create_flat_curve(0.05);
        let settlement = date(2024, 1, 17);

        let price_0 = calc.price_with_oas(&bond, &curve, 0.0, settlement).unwrap();
        let price_neg = calc
            .price_with_oas(&bond, &curve, -0.01, settlement)
            .unwrap();

        assert!(
            price_neg > price_0,
            "Price with negative OAS should be higher"
        );
    }

    #[test]
    fn test_effective_duration() {
        let calc = OASCalculator::new(HullWhite::new(0.03, 0.01), 50);
        let bond = create_callable_bond();
        let curve = create_flat_curve(0.05);
        let settlement = date(2024, 1, 17);

        let duration = calc.effective_duration(&bond, &curve, 0.005, settlement);
        assert!(duration.is_ok());

        let dur = duration.unwrap();
        assert!(dur > 0.0 && dur < 15.0, "Duration {} is out of range", dur);
    }

    #[test]
    fn test_settlement_after_maturity() {
        let calc = OASCalculator::default_hull_white(0.01);
        let bond = create_callable_bond();
        let curve = create_flat_curve(0.05);
        let settlement = date(2030, 1, 15);

        let result = calc.calculate(&bond, dec!(100), &curve, settlement);
        assert!(result.is_err());
    }
}
