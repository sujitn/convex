//! Yield-yield asset swap spread of a fixed-coupon bond against a dated swap.
//!
//! The swap runs from the bond's settlement to its maturity on a stated rates convention,
//! and its par rate is priced on the swap's own projection and discount curves
//! ([`price_swap`](convex_rates::pricing::price_swap)). The bond's street yield is put on
//! the swap's fixed-leg basis as that leg's par rate on the yield as a flat curve:
//!
//! ```text
//! y_s = (v(S) − v(T)) / Σ τ_i · v(e_i),    v(d) = (1 + y/f)^(−f · t(d))
//! ```
//!
//! with S the leg's start, e_i its adjusted accrual ends, τ_i its accrual fractions and T
//! its end; f is the bond's coupon frequency and t(d) the time the bond's yield discounts a
//! payment on d by ([`FixedRateBond::yield_discount_times`]). The leg starts on the bond's
//! settlement, so v(S) is 1 unless the swap's calendar moved its start.
//!
//! The spread is y_s less the swap's par rate. Both are par rates of one dated schedule,
//! one on the bond's flat yield and one on the swap's curves, so neither a compounding
//! conversion nor a ratio of day counts is needed, and a bond paying the swap's own fixed
//! leg at par reads zero.

use convex_bonds::traits::{Bond, BondAnalytics};
use convex_bonds::FixedRateBond;
use convex_core::cashflows::MAX_SCHEDULE_PERIODS;
use convex_core::types::{Date, Frequency, Price, Spread, SpreadType};
use convex_math::portable;
use convex_math::solvers::{brent, SolverConfig};
use convex_rates::pricing::{SwapParQuotes, SwapValuation};
use rust_decimal::prelude::ToPrimitive;
use rust_decimal::Decimal;

use super::rounded_spread;
use crate::error::{AnalyticsError, AnalyticsResult};

/// One period of a dated swap's fixed leg, as the conversion reads it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FixedLegPeriod {
    /// The period's accrual end, adjusted on the leg's calendar.
    pub accrual_end: Date,
    /// The period's accrual fraction on the leg's day count.
    pub year_fraction: f64,
}

/// A dated swap's par rate, with the fixed leg it is a rate on.
#[derive(Debug, Clone, PartialEq)]
pub struct DatedSwapRate {
    start: Date,
    par_rate: f64,
    fixed_periods: Vec<FixedLegPeriod>,
}

impl DatedSwapRate {
    /// A par rate on the fixed leg that accrues from `start` over `fixed_periods`.
    ///
    /// # Errors
    ///
    /// When the rate is not finite, or the periods are empty, more than
    /// [`MAX_SCHEDULE_PERIODS`], not in order after `start`, or have a fraction that is not
    /// positive.
    pub fn new(
        start: Date,
        par_rate: f64,
        fixed_periods: Vec<FixedLegPeriod>,
    ) -> AnalyticsResult<Self> {
        if !par_rate.is_finite() {
            return Err(invalid("the dated swap's par rate is not finite"));
        }
        if fixed_periods.is_empty() || fixed_periods.len() > MAX_SCHEDULE_PERIODS {
            return Err(invalid("a dated swap's fixed leg has 1 to 4,096 periods"));
        }
        let mut previous = start;
        for period in &fixed_periods {
            if period.accrual_end <= previous {
                return Err(invalid(
                    "a dated swap's fixed periods end in order, after its start",
                ));
            }
            if !(period.year_fraction.is_finite() && period.year_fraction > 0.0) {
                return Err(invalid(
                    "a dated swap's fixed period accrues a positive fraction",
                ));
            }
            previous = period.accrual_end;
        }
        Ok(Self {
            start,
            par_rate,
            fixed_periods,
        })
    }

    /// The par rate and fixed leg of a swap [`price_swap`](convex_rates::pricing::price_swap)
    /// valued: every fixed coupon it expects, each on its adjusted accrual dates.
    ///
    /// # Errors
    ///
    /// When the valuation has no par rate, or its fixed leg is refused by
    /// [`new`](Self::new).
    pub fn from_valuation(valuation: &SwapValuation) -> AnalyticsResult<Self> {
        let par_rate = match &valuation.par {
            SwapParQuotes::Available { fixed_rate, .. } => fixed_rate.value().get(),
            SwapParQuotes::Unavailable { reason } => {
                return Err(invalid(&format!(
                    "the dated swap has no par rate: {reason}"
                )))
            }
        };
        let fixed = &valuation.cashflows.fixed;
        let (start, _) = fixed
            .first()
            .ok_or_else(|| invalid("the dated swap has no fixed coupon"))?
            .period
            .accrual_dates();
        let periods = fixed
            .iter()
            .map(|coupon| {
                Ok(FixedLegPeriod {
                    accrual_end: coupon.period.accrual_dates().1,
                    year_fraction: float(coupon.year_fraction)?,
                })
            })
            .collect::<AnalyticsResult<Vec<_>>>()?;
        Self::new(start, par_rate, periods)
    }

    /// The day the fixed leg starts to accrue.
    #[must_use]
    pub fn start(&self) -> Date {
        self.start
    }

    /// The par fixed rate, as a decimal.
    #[must_use]
    pub fn par_rate(&self) -> f64 {
        self.par_rate
    }

    /// The fixed leg's periods, in order.
    #[must_use]
    pub fn fixed_periods(&self) -> &[FixedLegPeriod] {
        &self.fixed_periods
    }
}

/// Yield-yield asset swap spread calculator.
#[derive(Debug, Clone, Copy)]
pub struct YieldYieldAssetSwap<'a> {
    swap: &'a DatedSwapRate,
}

impl<'a> YieldYieldAssetSwap<'a> {
    /// A calculator against `swap`, which starts on the bond's settlement.
    #[must_use]
    pub fn new(swap: &'a DatedSwapRate) -> Self {
        Self { swap }
    }

    /// The yield-yield spread of `bond` at `clean_price`, to 0.0001 bp: its street yield at
    /// its coupon frequency, on the swap's fixed-leg basis, less the swap's par rate.
    ///
    /// # Errors
    ///
    /// When the bond pays no coupon, settlement is not before maturity, the swap starts
    /// before settlement, or the yield cannot be solved.
    pub fn calculate(
        &self,
        bond: &FixedRateBond,
        clean_price: Price,
        settlement: Date,
    ) -> AnalyticsResult<Spread> {
        let basis = FlatYieldBasis::new(bond, self.swap, settlement)?;
        let ytm = bond
            .yield_to_maturity(
                settlement,
                clean_price.as_percentage(),
                basis.coupon_frequency,
            )?
            .yield_value;
        self.spread_from(&basis, ytm)
    }

    /// The yield-yield spread of `bond` at its street yield `ytm`, a decimal compounded at
    /// its coupon frequency.
    ///
    /// # Errors
    ///
    /// As [`calculate`](Self::calculate).
    pub fn spread_at_yield(
        &self,
        bond: &FixedRateBond,
        ytm: f64,
        settlement: Date,
    ) -> AnalyticsResult<Spread> {
        self.spread_from(&FlatYieldBasis::new(bond, self.swap, settlement)?, ytm)
    }

    /// The bond's street yield `ytm` on the swap's fixed-leg basis: that leg's par rate on
    /// the yield as a flat curve.
    ///
    /// # Errors
    ///
    /// As [`calculate`](Self::calculate).
    pub fn rate_on_swap_basis(
        &self,
        bond: &FixedRateBond,
        ytm: f64,
        settlement: Date,
    ) -> AnalyticsResult<f64> {
        FlatYieldBasis::new(bond, self.swap, settlement)?.par_rate(ytm)
    }

    /// The clean price at which [`calculate`](Self::calculate) gives `spread`: the yield
    /// whose rate on the swap's basis is the par rate plus the spread, solved to 1e-14, then
    /// the price at that yield.
    ///
    /// # Errors
    ///
    /// As [`calculate`](Self::calculate), or when no yield gives the spread.
    pub fn implied_price(
        &self,
        bond: &FixedRateBond,
        spread: Spread,
        settlement: Date,
    ) -> AnalyticsResult<Price> {
        let basis = FlatYieldBasis::new(bond, self.swap, settlement)?;
        let target = self.swap.par_rate + spread.as_decimal_f64()?;
        let ytm = basis.yield_at(target)?;
        let clean = bond.clean_price_from_yield(settlement, ytm, basis.coupon_frequency)?;
        let clean = Decimal::from_f64_retain(clean)
            .ok_or_else(|| invalid("the yield-yield price is out of range"))?;
        Ok(Price::new(clean, bond.currency()))
    }

    fn spread_from(&self, basis: &FlatYieldBasis, ytm: f64) -> AnalyticsResult<Spread> {
        rounded_spread(
            (basis.par_rate(ytm)? - self.swap.par_rate) * 10_000.0,
            SpreadType::AssetSwapYieldYield,
        )
    }
}

/// The bond's yield clock at the dated swap's fixed-leg dates.
struct FlatYieldBasis<'a> {
    coupon_frequency: Frequency,
    /// Compounding periods a year.
    periods_per_year: f64,
    /// The yield's time to the leg's start; zero when it starts on settlement.
    start_time: f64,
    /// The yield's time to each period's accrual end.
    end_times: Vec<f64>,
    periods: &'a [FixedLegPeriod],
}

impl<'a> FlatYieldBasis<'a> {
    fn new(
        bond: &FixedRateBond,
        swap: &'a DatedSwapRate,
        settlement: Date,
    ) -> AnalyticsResult<Self> {
        let coupon_frequency = bond.frequency();
        if coupon_frequency.is_zero() {
            return Err(invalid(
                "a yield-yield spread is taken on a coupon-paying bond's yield",
            ));
        }
        if swap.start < settlement {
            return Err(invalid(
                "the dated swap starts on the bond's settlement, not before it",
            ));
        }
        let mut dates = Vec::with_capacity(swap.fixed_periods.len() + 1);
        if swap.start > settlement {
            dates.push(swap.start);
        }
        dates.extend(swap.fixed_periods.iter().map(|period| period.accrual_end));
        let mut times = bond.yield_discount_times(settlement, &dates)?;
        let start_time = if swap.start > settlement {
            times.remove(0)
        } else {
            0.0
        };
        Ok(Self {
            coupon_frequency,
            periods_per_year: f64::from(coupon_frequency.periods_per_year()),
            start_time,
            end_times: times,
            periods: &swap.fixed_periods,
        })
    }

    /// The fixed leg's par rate discounted at `ytm` as a flat curve.
    fn par_rate(&self, ytm: f64) -> AnalyticsResult<f64> {
        let growth = 1.0 + ytm / self.periods_per_year;
        if !(growth.is_finite() && growth > 0.0) {
            return Err(invalid(
                "the yield discounts no payment: one plus a period's yield is not positive",
            ));
        }
        // The rate is a ratio of discount factors, so each is taken relative to the largest:
        // none overflows on a yield near the lowest, where they grow with time.
        let end = self.end_times[self.end_times.len() - 1];
        let relative_to = if growth < 1.0 { end } else { self.start_time };
        let discount =
            |time: f64| portable::pow(growth, self.periods_per_year * (relative_to - time));
        let annuity: f64 = self
            .periods
            .iter()
            .zip(&self.end_times)
            .map(|(period, &time)| period.year_fraction * discount(time))
            .sum();
        let rate = (discount(self.start_time) - discount(end)) / annuity;
        if rate.is_finite() {
            Ok(rate)
        } else {
            Err(invalid(
                "the fixed leg's annuity on the bond's yield is not positive",
            ))
        }
    }

    /// The yield whose par rate on this basis is `target`. The par rate rises with the
    /// yield, so the search widens a bracket around `target` until it holds the root.
    fn yield_at(&self, target: f64) -> AnalyticsResult<f64> {
        let lowest = -self.periods_per_year + 1e-9;
        let objective = |ytm: f64| self.par_rate(ytm).map_or(f64::NAN, |rate| rate - target);
        let mut low = (target - 0.01).max(lowest);
        let mut high = low + 0.02;
        for _ in 0..64 {
            if objective(low) <= 0.0 {
                break;
            }
            low = (low - 2.0 * (high - low)).max(lowest);
        }
        for _ in 0..64 {
            if objective(high) >= 0.0 {
                break;
            }
            high += 2.0 * (high - low);
        }
        if !(objective(low) <= 0.0 && objective(high) >= 0.0) {
            return Err(invalid("no yield gives this yield-yield spread"));
        }
        let config = SolverConfig {
            tolerance: 1e-14,
            max_iterations: 200,
        };
        brent(objective, low, high, &config)
            .map(|result| result.root)
            .map_err(|_| AnalyticsError::SolverConvergenceFailed {
                solver: "yield-yield Brent".to_string(),
                iterations: config.max_iterations,
                residual: 0.0,
            })
    }
}

fn float(value: Decimal) -> AnalyticsResult<f64> {
    value
        .to_f64()
        .ok_or_else(|| invalid("a dated swap term is out of range"))
}

fn invalid(reason: &str) -> AnalyticsError {
    AnalyticsError::InvalidInput(reason.into())
}
