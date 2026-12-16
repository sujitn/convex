//! Option-Adjusted Spread (OAS) calculator.
//!
//! OAS is the constant spread that, when added to the short rate at
//! every tree node, makes the model price equal the market price.
//!
//! Prices, call prices and put prices are per 100 of face, and discounting runs from settlement,
//! whatever the curve's date. A call or put pays its price and accrued interest, beside any
//! coupon due that day. A continuous [`CallType`](convex_bonds::types::CallType) or
//! [`PutType`](convex_bonds::types::PutType) is exercised on every layer of the tree it is open
//! on, and the others on the day each entry starts. The price is the buyer's, whose first day to
//! put the bond or have it called is the one after settlement, so an option open on the
//! settlement date alone is worth nothing. One open on maturity bounds the redemption.
//!
//! The approximations: a call at a make-whole price, which costs the issuer about what the bond
//! is worth, is never exercised, though the par call after it is. Notice is ignored, so each side
//! decides on the day, which matters most when the next call date falls within the notice. A put
//! that needs an event is refused.
//!
//! Use [`crate::optional_bond`] for declared model inputs, notice and exercise cash, and
//! numerical diagnostics.

use convex_math::portable;
use rust_decimal::prelude::ToPrimitive;
use rust_decimal::Decimal;

use convex_bonds::instruments::CallableBond;
use convex_bonds::options::{
    build_event_grid, ExercisePrices, HullWhite, ShortRateModel, TrinomialTree,
};
use convex_bonds::pricing::risk_math::{convexity_stencil, duration_stencil};
use convex_bonds::traits::{Bond, EmbeddedOptionBond};
use convex_bonds::types::{CallSchedule, PutSchedule};
use convex_core::types::{Date, Spread, SpreadType};
use convex_curves::RateCurveDyn;
use convex_curves::{Compounding, CurveResult};
use convex_math::solvers::{brent, SolverConfig};

use crate::error::{AnalyticsError, AnalyticsResult};
use crate::spreads::discounting::{discount_from_settlement, years_from};
use crate::spreads::{rounded_spread, ZSpreadCalculator};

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

/// The parallel shift a duration is taken over, per unit of the model's volatility. The tree's
/// price kinks wherever exercise moves from one node to the next, so a smaller shift measures the
/// kinks, and a larger one the curvature of the options. Both scale with the volatility: on the
/// default tree at 1% the nodes are 27 bp apart for a bond of 5 years and 67 bp for one of 30.
const DURATION_SHIFT_PER_VOLATILITY: f64 = 0.25;

/// The parallel shift a convexity is taken over, per unit of the model's volatility.
const CONVEXITY_SHIFT_PER_VOLATILITY: f64 = 0.5;

/// The largest OAS, either side of zero, that is searched for.
const MAX_OAS: f64 = 0.5;

/// What a bond pays at maturity per 100 of face, beside its last coupon.
const REDEMPTION: f64 = 100.0;

/// Prices at one OAS with the curve as it is and shifted up and down.
struct ShiftedPrices {
    base: f64,
    up: f64,
    down: f64,
}

/// A callable's effective duration and convexity at one OAS.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct EffectiveRisk {
    /// Effective duration, in years.
    pub duration: f64,
    /// Effective convexity.
    pub convexity: f64,
}

/// The OAS a callable's price implies, with its effective risk and option value there.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OasAnalytics {
    /// The OAS, to 0.0001 bp.
    pub oas: Spread,
    /// Effective duration, in years.
    pub effective_duration: f64,
    /// Effective convexity.
    pub effective_convexity: f64,
    /// The price without the bond's calls and puts less its price with them, per 100 of face.
    pub option_value: f64,
}

/// OAS calculator for callable and puttable bonds on a Hull-White trinomial tree.
pub struct OASCalculator {
    model: Box<dyn ShortRateModel>,
    tree_steps: usize,
}

/// A bond on its lattice: the cash and exercise prices of each layer, per 100 of face. Reused
/// across OAS evaluations.
struct BondTree {
    tree: TrinomialTree,
    cash: Vec<f64>,
    exercise: Vec<ExercisePrices>,
}

impl BondTree {
    fn price(&self, oas: f64) -> f64 {
        self.tree.price(oas, |i| self.cash[i], |i| self.exercise[i])
    }

    /// The OAS, to 0.0001 bp, at which the bond is worth `dirty_price` per 100 of face.
    fn oas_at_price(&self, dirty_price: Decimal) -> AnalyticsResult<Spread> {
        let target_price = dirty_price
            .to_f64()
            .ok_or_else(|| AnalyticsError::InvalidInput("dirty price conversion".into()))?;
        let objective = |oas: f64| self.price(oas) - target_price;

        // The price falls as the OAS rises.
        if objective(-MAX_OAS) < 0.0 || objective(MAX_OAS) > 0.0 {
            return Err(AnalyticsError::InvalidInput(format!(
                "no OAS within {} bp of zero gives a dirty price of {dirty_price}",
                MAX_OAS * 10_000.0
            )));
        }
        let cfg = SolverConfig::new(1e-8, 100);
        let result = brent(objective, -MAX_OAS, MAX_OAS, &cfg).map_err(|e| {
            AnalyticsError::SolverConvergenceFailed {
                solver: format!("OAS Brent: {e}"),
                iterations: cfg.max_iterations,
                residual: 0.0,
            }
        })?;
        rounded_spread(result.root * 10_000.0, SpreadType::OAS)
    }
}

/// The payments left after `settlement` if the bond is never called or put, per 100 of face.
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

/// The bond's price without its calls and puts, per 100 of face, at a Z-spread of `oas`.
fn straight_price(
    bond: &CallableBond,
    curve: &dyn RateCurveDyn,
    oas: f64,
    settlement: Date,
) -> AnalyticsResult<f64> {
    ZSpreadCalculator::new(curve).try_price_with_spread(bond.base_bond(), oas, settlement)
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

    /// The parallel shift a duration is taken over: a quarter of the model's volatility, so
    /// 25 bp at 1%.
    #[must_use]
    pub fn duration_shift(&self) -> f64 {
        DURATION_SHIFT_PER_VOLATILITY * self.volatility()
    }

    /// The parallel shift a convexity is taken over: half the model's volatility, so 50 bp at 1%.
    #[must_use]
    pub fn convexity_shift(&self) -> f64 {
        CONVEXITY_SHIFT_PER_VOLATILITY * self.volatility()
    }

    fn volatility(&self) -> f64 {
        self.model.volatility(0.0)
    }

    /// The OAS, to 0.0001 bp, at which the bond is worth `dirty_price` per 100 of face.
    ///
    /// # Errors
    ///
    /// Returns an error if no OAS within 5,000 bp of zero gives the price. A price well below a
    /// put a few days away needs a larger one.
    pub fn calculate(
        &self,
        bond: &CallableBond,
        dirty_price: Decimal,
        curve: &dyn RateCurveDyn,
        settlement: Date,
    ) -> AnalyticsResult<Spread> {
        // Tree depends only on curve+model — build once, Brent-solve OAS.
        self.bond_tree(bond, curve, settlement)?
            .oas_at_price(dirty_price)
    }

    /// The OAS at which the bond is worth `dirty_price` per 100 of face, with the effective
    /// duration, convexity and option value there. One unshifted tree gives the OAS, the price
    /// and the option value; the duration and convexity add a tree for each of their shifts.
    ///
    /// # Errors
    ///
    /// As [`Self::calculate`], or if a shifted price cannot be had.
    pub fn analytics_at_price(
        &self,
        bond: &CallableBond,
        dirty_price: Decimal,
        curve: &dyn RateCurveDyn,
        settlement: Date,
    ) -> AnalyticsResult<OasAnalytics> {
        let tree = self.bond_tree(bond, curve, settlement)?;
        let oas = tree.oas_at_price(dirty_price)?;
        let oas_decimal = oas.as_decimal_f64()?;
        let price = tree.price(oas_decimal);
        let risk = self.effective_risk_from(price, bond, curve, oas_decimal, settlement)?;
        Ok(OasAnalytics {
            oas,
            effective_duration: risk.duration,
            effective_convexity: risk.convexity,
            option_value: straight_price(bond, curve, oas_decimal, settlement)? - price,
        })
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
        Ok(self.bond_tree(bond, curve, settlement)?.price(oas))
    }

    fn bond_tree(
        &self,
        bond: &CallableBond,
        curve: &dyn RateCurveDyn,
        settlement: Date,
    ) -> AnalyticsResult<BondTree> {
        let volatility = self.volatility();
        if !(volatility.is_finite() && volatility > 0.0) {
            return Err(AnalyticsError::InvalidInput(format!(
                "a tree needs a volatility above zero (got {volatility})"
            )));
        }
        let maturity = bond.maturity().ok_or_else(|| {
            AnalyticsError::InvalidInput("Bond has no maturity (perpetual)".to_string())
        })?;

        if settlement >= maturity {
            return Err(AnalyticsError::InvalidSettlement {
                settlement: settlement.to_string(),
                maturity: maturity.to_string(),
            });
        }

        let calls = bond.call_schedule();
        let puts = bond.put_schedule();
        if puts.is_some_and(|puts| puts.put_type.is_triggered()) {
            return Err(AnalyticsError::InvalidInput(
                "the OAS of a put that needs an event is not supported".to_string(),
            ));
        }
        let cash = cash_per_100(bond, settlement)?;
        // The redemption, which can be paid on a business day either side of maturity.
        let last_payment = cash[cash.len() - 1].0;
        let events: Vec<Date> = cash
            .iter()
            .map(|(date, _)| *date)
            .chain(calls.into_iter().flat_map(CallSchedule::call_period_starts))
            .chain(puts.into_iter().flat_map(PutSchedule::put_period_starts))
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
        let tree = TrinomialTree::build_hull_white_on_grid(a, volatility, &times, &discounts);

        let mut cash_at = vec![0.0_f64; dates.len()];
        for (date, amount) in &cash {
            let layer = dates
                .binary_search(date)
                .map_err(|_| AnalyticsError::InvalidInput(format!("{date} is not on the tree")))?;
            cash_at[layer] += amount;
        }
        // An option open on maturity bounds the redemption, which the last layer pays.
        let at_maturity = ExercisePrices {
            call: bond.call_price_on(maturity),
            put: bond.put_price_on(maturity),
        };
        cash_at[dates.len() - 1] += at_maturity.holder_value(REDEMPTION) - REDEMPTION;

        // The tree adds a layer's cash after exercise, so a coupon paid on the day is the
        // holder's.
        let exercise = dates
            .iter()
            .map(|date| {
                let call = bond.call_price_on(*date);
                let put = bond.put_price_on(*date);
                if *date >= maturity || (call.is_none() && put.is_none()) {
                    return Ok(ExercisePrices::default());
                }
                let accrued = bond
                    .base_bond()
                    .accrued_interest_at_redemption(settlement, *date)?
                    .to_f64()
                    .ok_or_else(|| AnalyticsError::InvalidInput("accrued conversion".into()))?;
                Ok(ExercisePrices {
                    call: call.map(|price| price + accrued),
                    put: put.map(|price| price + accrued),
                })
            })
            .collect::<AnalyticsResult<Vec<_>>>()?;

        Ok(BondTree {
            tree,
            cash: cash_at,
            exercise,
        })
    }

    /// Effective duration: the slope of the price over a parallel shift of the curve's continuous
    /// zero rates of [`Self::duration_shift`] either way, at a constant OAS.
    pub fn effective_duration(
        &self,
        bond: &CallableBond,
        curve: &dyn RateCurveDyn,
        oas: f64,
        settlement: Date,
    ) -> AnalyticsResult<f64> {
        let base = self.price_with_oas(bond, curve, oas, settlement)?;
        self.duration_from(base, bond, curve, oas, settlement)
    }

    /// Effective convexity: the curvature of the price over a parallel shift of the curve's
    /// continuous zero rates of [`Self::convexity_shift`] either way, at a constant OAS.
    pub fn effective_convexity(
        &self,
        bond: &CallableBond,
        curve: &dyn RateCurveDyn,
        oas: f64,
        settlement: Date,
    ) -> AnalyticsResult<f64> {
        let base = self.price_with_oas(bond, curve, oas, settlement)?;
        self.convexity_from(base, bond, curve, oas, settlement)
    }

    /// Effective duration and convexity at one OAS, as [`Self::effective_duration`] and
    /// [`Self::effective_convexity`] give them, over one unshifted tree.
    pub fn effective_risk(
        &self,
        bond: &CallableBond,
        curve: &dyn RateCurveDyn,
        oas: f64,
        settlement: Date,
    ) -> AnalyticsResult<EffectiveRisk> {
        let base = self.price_with_oas(bond, curve, oas, settlement)?;
        self.effective_risk_from(base, bond, curve, oas, settlement)
    }

    fn effective_risk_from(
        &self,
        base: f64,
        bond: &CallableBond,
        curve: &dyn RateCurveDyn,
        oas: f64,
        settlement: Date,
    ) -> AnalyticsResult<EffectiveRisk> {
        Ok(EffectiveRisk {
            duration: self.duration_from(base, bond, curve, oas, settlement)?,
            convexity: self.convexity_from(base, bond, curve, oas, settlement)?,
        })
    }

    fn duration_from(
        &self,
        base: f64,
        bond: &CallableBond,
        curve: &dyn RateCurveDyn,
        oas: f64,
        settlement: Date,
    ) -> AnalyticsResult<f64> {
        let shift = self.duration_shift();
        let ShiftedPrices { base, up, down } =
            self.prices_across_shift(base, bond, curve, oas, settlement, shift)?;
        Ok(duration_stencil(up, down, base, shift)?)
    }

    fn convexity_from(
        &self,
        base: f64,
        bond: &CallableBond,
        curve: &dyn RateCurveDyn,
        oas: f64,
        settlement: Date,
    ) -> AnalyticsResult<f64> {
        let shift = self.convexity_shift();
        let ShiftedPrices { base, up, down } =
            self.prices_across_shift(base, bond, curve, oas, settlement, shift)?;
        Ok(convexity_stencil(up, down, base, shift)?)
    }

    /// The price at `base` and on the curve shifted `shift` either way, at one OAS.
    fn prices_across_shift(
        &self,
        base: f64,
        bond: &CallableBond,
        curve: &dyn RateCurveDyn,
        oas: f64,
        settlement: Date,
        shift: f64,
    ) -> AnalyticsResult<ShiftedPrices> {
        let price =
            |shift| self.price_with_oas(bond, &ShiftedCurve::new(curve, shift), oas, settlement);
        Ok(ShiftedPrices {
            base,
            up: price(shift)?,
            down: price(-shift)?,
        })
    }

    /// The price without the bond's calls and puts, less its price with them, at one OAS.
    /// Positive where the calls are worth more, and negative where the puts are.
    pub fn option_value(
        &self,
        bond: &CallableBond,
        curve: &dyn RateCurveDyn,
        oas: f64,
        settlement: Date,
    ) -> AnalyticsResult<f64> {
        let price = self.price_with_oas(bond, curve, oas, settlement)?;
        Ok(straight_price(bond, curve, oas, settlement)? - price)
    }

    /// OAS spread duration over a shift of the OAS of [`Self::duration_shift`] either way, the
    /// curve fixed. One tree gives the three prices.
    pub fn oas_duration(
        &self,
        bond: &CallableBond,
        curve: &dyn RateCurveDyn,
        oas: f64,
        settlement: Date,
    ) -> AnalyticsResult<f64> {
        let shift = self.duration_shift();
        let tree = self.bond_tree(bond, curve, settlement)?;
        let (up, down) = (tree.price(oas + shift), tree.price(oas - shift));
        Ok(duration_stencil(up, down, tree.price(oas), shift)?)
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

    /// The unshifted tree is built once for the OAS, its risk and its option value, and the
    /// figures are those of the calls made one by one.
    #[test]
    fn analytics_at_a_price_are_those_of_the_separate_calls() {
        let calc = OASCalculator::default_hull_white(0.01);
        let bond = create_callable_bond();
        let curve = create_flat_curve(0.05);
        let settlement = date(2024, 1, 17);
        let dirty_price = Decimal::new(101_25, 2);

        let analytics = calc
            .analytics_at_price(&bond, dirty_price, &curve, settlement)
            .unwrap();
        let oas = calc
            .calculate(&bond, dirty_price, &curve, settlement)
            .unwrap();
        let oas_decimal = oas.as_decimal_f64().unwrap();
        let separate = OasAnalytics {
            oas,
            effective_duration: calc
                .effective_duration(&bond, &curve, oas_decimal, settlement)
                .unwrap(),
            effective_convexity: calc
                .effective_convexity(&bond, &curve, oas_decimal, settlement)
                .unwrap(),
            option_value: calc
                .option_value(&bond, &curve, oas_decimal, settlement)
                .unwrap(),
        };
        assert_eq!(analytics, separate);
        assert_eq!(
            calc.effective_risk(&bond, &curve, oas_decimal, settlement)
                .unwrap(),
            EffectiveRisk {
                duration: separate.effective_duration,
                convexity: separate.effective_convexity,
            }
        );
    }

    #[test]
    fn a_tree_at_zero_volatility_is_an_error() {
        let calc = OASCalculator::default_hull_white(0.0);
        let price = calc.price_with_oas(
            &create_callable_bond(),
            &create_flat_curve(0.05),
            0.005,
            date(2024, 1, 17),
        );
        assert!(
            matches!(price, Err(AnalyticsError::InvalidInput(_))),
            "{price:?}"
        );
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
