//! An inflation index's level by month, from its published levels and zero-coupon inflation
//! swaps.
//!
//! The curve holds the published levels and, after the last of them, a trend times each
//! calendar month's seasonal factor, taken over the last published month's. The trend starts
//! from the last published level. Its logarithm is linear in whole months, each the same length, from one node to
//! the next. Each swap fixes one node: the last month it reads at maturity.

use std::collections::BTreeSet;

use convex_core::{
    ids::YearMonth,
    types::{Compounding, Date},
};
use convex_math::{
    portable,
    solvers::{newton_raphson, SolverConfig},
};
use serde::{Deserialize, Serialize};

use super::{
    build::positive,
    inputs::{validate_date, validate_label, validate_tolerance},
    transformations::{log_accumulation, rate_from_log_accumulation},
    CalibrationMode, CurveContractError as Error, CurveContractResult as Result, CurveRecipe,
    CurveRepresentation, CurveSource, MarketQuote, QuoteRepricing, MAX_CURVE_INPUTS,
};
use crate::{ExtrapolationMethod, InterpolationMethod};

/// Longest observation lag, in months. The longest in use is an old index-linked gilt's, eight.
pub const MAX_OBSERVATION_LAG_MONTHS: u32 = 12;

/// Convergence of a node's solve, in the logarithm of the level its swap reads.
const LOG_LEVEL_TOLERANCE: f64 = 1e-14;
/// Most steps of a node's solve, which settles in a few from any start.
const MAX_NODE_ITERATIONS: u32 = 50;

/// How a contract reads an inflation index on a date.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct IndexObservation {
    /// Months from the month read to the date's own, at most [`MAX_OBSERVATION_LAG_MONTHS`].
    pub lag_months: u32,
    /// Whether it reads one month's level or two.
    pub reading: IndexReading,
}

/// Whether a contract reads one month's index level or interpolates between two.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub enum IndexReading {
    /// The level of the month the lag before the date's month, whatever the day.
    Monthly,
    /// That level moved towards the next month's by (d - 1) / n, on day d of a date's month of
    /// n days. On the 1st it is that level alone.
    Interpolated,
}

/// An inflation index's published level for a month.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct PublishedIndexLevel {
    /// The month the level is for, not the one it is published in.
    pub month: YearMonth,
    /// The level, on the same base period as every other in its curve.
    pub level: f64,
}

/// A zero-coupon inflation swap: at maturity it exchanges the index's growth since its start
/// for (1 + K)^n, with n its tenor in months over 12, never a day count.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct ZeroCouponInflationSwapHelper {
    /// Unique helper identity.
    pub id: String,
    /// Start date, on or after the curve's reference date. Each month read on it is published.
    pub start_date: Date,
    /// Maturity, whole months after the start and not moved off a weekend: the start's day of
    /// the month, or the month's last where it has no such day.
    pub maturity_date: Date,
    /// The annual rate K, in a rate unit.
    pub quote: MarketQuote,
    /// Absolute repricing tolerance in quote.unit.
    pub tolerance: f64,
}

impl ZeroCouponInflationSwapHelper {
    /// Check its own terms, and return its tenor in years: whole months over 12.
    fn tenor_years(&self, reference_date: Date) -> Result<f64> {
        validate_label(&self.id, "swap.id")?;
        validate_tolerance(self.tolerance)?;
        validate_date(self.start_date)?;
        validate_date(self.maturity_date)?;
        if self.start_date < reference_date {
            return Err(self.refused(
                "swap.start_date",
                "starts before the curve's reference date",
            ));
        }
        let months = YearMonth::of(self.maturity_date).months_since(YearMonth::of(self.start_date));
        let day = self
            .start_date
            .day()
            .min(self.maturity_date.days_in_month());
        if months <= 0 || self.maturity_date.day() != day {
            return Err(self.refused(
                "swap.maturity_date",
                "does not mature a whole number of months after its start",
            ));
        }
        Ok(months as f64 / 12.0)
    }

    fn refused(&self, field: &str, reason: impl std::fmt::Display) -> Error {
        Error::invalid(field, format!("{} {reason}", self.id))
    }
}

/// Where an inflation curve's projection starts, and the node each swap fixes.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct InflationCurveDiagnostics {
    /// The last month with a published level. Later months are projected.
    pub last_published_month: YearMonth,
    /// One node for each swap, in month order.
    pub nodes: Vec<InflationCurveNode>,
}

/// The month a zero-coupon inflation swap fixes: the last it reads at maturity.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct InflationCurveNode {
    /// The swap's identity.
    pub helper_id: String,
    /// The month.
    pub month: YearMonth,
    /// Its projected level, with its seasonal factor.
    pub level: f64,
}

/// The months a contract reads on a date: `first`, and `last` with its weight. Where it reads
/// one month they are the same, with a weight of 1.
#[derive(Debug, Clone, Copy)]
struct MonthsRead {
    first: YearMonth,
    last: YearMonth,
    last_weight: f64,
}

impl IndexObservation {
    fn months_read(self, date: Date) -> Result<MonthsRead> {
        validate_date(date)?;
        if self.lag_months > MAX_OBSERVATION_LAG_MONTHS {
            return Err(Error::invalid(
                "observation.lag_months",
                format!("must be at most {MAX_OBSERVATION_LAG_MONTHS}"),
            ));
        }
        let first = YearMonth::of(date).plus_months(-i64::from(self.lag_months));
        if self.reading == IndexReading::Monthly || date.day() == 1 {
            return Ok(MonthsRead {
                first,
                last: first,
                last_weight: 1.0,
            });
        }
        Ok(MonthsRead {
            first,
            last: first.plus_months(1),
            last_weight: f64::from(date.day() - 1) / f64::from(date.days_in_month()),
        })
    }
}

impl MonthsRead {
    /// The level read, given each month's.
    fn level(self, level: impl Fn(YearMonth) -> Result<f64>) -> Result<f64> {
        let first = level(self.first)?;
        if self.first == self.last {
            return Ok(first);
        }
        Ok(first + (level(self.last)? - first) * self.last_weight)
    }
}

/// The trend at a month: the index's level there without its seasonal factor.
#[derive(Debug, Clone, Copy, PartialEq)]
struct TrendPoint {
    month: YearMonth,
    level: f64,
}

/// The published levels, then the trend times the seasonal factors.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct IndexLevels {
    /// In month order, never empty.
    published: Vec<PublishedIndexLevel>,
    /// January to December, over the last published month's.
    seasonal_factors: [f64; 12],
    /// The last published month, then the month each swap fixes, in order.
    trend: Vec<TrendPoint>,
}

/// A built inflation curve's levels, with what its solve took and how its swaps reprice.
pub(super) struct SolvedIndexLevels {
    pub(super) levels: IndexLevels,
    pub(super) diagnostics: InflationCurveDiagnostics,
    pub(super) iterations: usize,
    pub(super) quotes: Vec<QuoteRepricing>,
}

/// The one recipe shape an inflation curve has, beside its role.
pub(super) fn validate_shape(recipe: &CurveRecipe) -> Result<()> {
    if recipe.representation != CurveRepresentation::IndexLevels
        || !matches!(recipe.source, CurveSource::ZeroCouponInflationSwaps { .. })
        || recipe.interpolation != InterpolationMethod::LogLinear
        || recipe.extrapolation != ExtrapolationMethod::None
        || recipe.calibration != CalibrationMode::Piecewise
    {
        return Err(Error::unsupported(
            "inflation curve",
            "requires IndexLevels from ZeroCouponInflationSwaps, LogLinear interpolation, no extrapolation and Piecewise calibration",
        ));
    }
    Ok(())
}

/// Solve each swap's node in order of maturity, then reprice every swap on the whole curve.
pub(super) fn solve(recipe: &CurveRecipe) -> Result<SolvedIndexLevels> {
    let CurveSource::ZeroCouponInflationSwaps {
        observation,
        published_levels,
        seasonal_factors,
        swaps,
    } = &recipe.source
    else {
        return Err(Error::invalid("source", "inflation swaps required"));
    };
    if swaps.is_empty() || swaps.len() > MAX_CURVE_INPUTS {
        return Err(Error::BoundExceeded("inflation swaps"));
    }
    let mut levels = IndexLevels::from_published(published_levels, *seasonal_factors)?;
    let mut ids = BTreeSet::new();
    let mut swaps = swaps
        .iter()
        .map(|swap| {
            if !ids.insert(&swap.id) {
                return Err(Error::invalid("swap.id", "duplicate helper identity"));
            }
            Ok((swap, swap.tenor_years(recipe.reference_date)?))
        })
        .collect::<Result<Vec<_>>>()?;
    swaps.sort_by_key(|(swap, _)| swap.maturity_date);
    let last_published_month = levels.last().month;
    let mut iterations = 0;
    let mut nodes = Vec::with_capacity(swaps.len());
    let mut quotes = Vec::with_capacity(swaps.len());
    for &(swap, years) in &swaps {
        iterations += levels.add_node(swap, years, *observation)?;
        let month = levels.last().month;
        nodes.push(InflationCurveNode {
            helper_id: swap.id.clone(),
            month,
            level: levels.level(month)?,
        });
    }
    for (swap, years) in swaps {
        quotes.push(levels.reprice(swap, years, *observation)?);
    }
    Ok(SolvedIndexLevels {
        levels,
        diagnostics: InflationCurveDiagnostics {
            last_published_month,
            nodes,
        },
        iterations,
        quotes,
    })
}

impl IndexLevels {
    /// The published levels alone, before any swap.
    fn from_published(
        published: &[PublishedIndexLevel],
        seasonal_factors: Option<[f64; 12]>,
    ) -> Result<Self> {
        if published.len() > MAX_CURVE_INPUTS {
            return Err(Error::BoundExceeded("published index levels"));
        }
        let refused = |reason: String| Error::invalid("published_levels", reason);
        let mut published = published.to_vec();
        published.sort_by_key(|published| published.month);
        for &PublishedIndexLevel { month, level } in &published {
            validate_month(month)?;
            if !(level > 0.0 && level <= 1e12) {
                return Err(refused(format!(
                    "{month}'s level must be positive and at most 1e12"
                )));
            }
        }
        if let Some(pair) = published
            .windows(2)
            .find(|pair| pair[0].month == pair[1].month)
        {
            return Err(refused(format!("{} has two levels", pair[0].month)));
        }
        let Some(&last) = published.last() else {
            return Err(refused("at least one published level required".into()));
        };
        let seasonal_factors = seasonal_factors.unwrap_or([1.0; 12]);
        if seasonal_factors
            .iter()
            .any(|factor| !factor.is_finite() || *factor <= 0.0)
        {
            return Err(Error::invalid(
                "seasonal_factors",
                "must be positive and finite",
            ));
        }
        // Only the factors' ratios matter, so whatever scale they come in, the trend starts from
        // the last published level.
        let last_published_factor = seasonal_factor(&seasonal_factors, last.month);
        Ok(Self {
            trend: vec![TrendPoint {
                month: last.month,
                level: last.level,
            }],
            published,
            seasonal_factors: seasonal_factors.map(|factor| factor / last_published_factor),
        })
    }

    /// The last month held.
    fn last(&self) -> TrendPoint {
        self.trend[self.trend.len() - 1]
    }

    fn published_level(&self, month: YearMonth) -> Option<f64> {
        self.published
            .binary_search_by_key(&month, |published| published.month)
            .ok()
            .map(|at| self.published[at].level)
    }

    /// The index's level for a month.
    pub(super) fn level(&self, month: YearMonth) -> Result<f64> {
        validate_month(month)?;
        let refused = |reason: &str| Error::invalid("index.month", format!("{month} {reason}"));
        let next = self.trend.partition_point(|point| point.month < month);
        if next == 0 {
            return self.published_level(month).ok_or_else(|| {
                refused(if month < self.published[0].month {
                    "is before the curve's first published level"
                } else {
                    "has no published level"
                })
            });
        }
        let Some(&after) = self.trend.get(next) else {
            return Err(refused("is after the curve's last node"));
        };
        let trend = if after.month == month {
            after.level
        } else {
            let before = self.trend[next - 1];
            let share = month.months_since(before.month) as f64
                / after.month.months_since(before.month) as f64;
            before.level * portable::exp(share * portable::log(after.level / before.level))
        };
        let level = trend * seasonal_factor(&self.seasonal_factors, month);
        positive(level, "index level")?;
        Ok(level)
    }

    /// The level a contract reads on a date.
    pub(super) fn reference_level(&self, date: Date, observation: IndexObservation) -> Result<f64> {
        observation
            .months_read(date)?
            .level(|month| self.level(month))
    }

    /// The level a swap reads at its start, where each month must be published.
    fn start_level(
        &self,
        swap: &ZeroCouponInflationSwapHelper,
        observation: IndexObservation,
    ) -> Result<f64> {
        observation.months_read(swap.start_date)?.level(|month| {
            self.published_level(month).ok_or_else(|| {
                swap.refused(
                    "swap.start_date",
                    format!("reads {month}, which has no published level"),
                )
            })
        })
    }

    /// Fix the last month a swap reads at maturity, and return the steps its solve took.
    fn add_node(
        &mut self,
        swap: &ZeroCouponInflationSwapHelper,
        years: f64,
        observation: IndexObservation,
    ) -> Result<usize> {
        let growth = portable::exp(log_accumulation(
            swap.quote.decimal_rate()?,
            years,
            Compounding::Annual,
        )?);
        let maturity_level = self.start_level(swap, observation)? * growth;
        positive(maturity_level, "index level at a swap's maturity")?;
        let read = observation.months_read(swap.maturity_date)?;
        let month = read.last;
        if month <= self.trend[0].month {
            return Err(swap.refused("swap.maturity_date", "reads only published months"));
        }
        if month == self.last().month {
            return Err(swap.refused(
                "swap.maturity_date",
                format!("fixes {month}, as another swap does"),
            ));
        }
        let (level, iterations) = self.solve_trend(read, maturity_level)?;
        if level <= 0.0 {
            return Err(swap.refused("swap.quote", format!("leaves {month} no positive level")));
        }
        self.trend.push(TrendPoint { month, level });
        Ok(iterations)
    }

    /// The trend at the last month read which brings the level read to `target`, and the
    /// steps it took. It is not positive where the first month alone is above the target.
    fn solve_trend(&self, read: MonthsRead, target: f64) -> Result<(f64, usize)> {
        let last_coefficient =
            read.last_weight * seasonal_factor(&self.seasonal_factors, read.last);
        if read.first == read.last {
            return Ok((target / last_coefficient, 0));
        }
        let first_weight = 1.0 - read.last_weight;
        let previous = self.last();
        if read.first <= previous.month {
            let rest = target - first_weight * self.level(read.first)?;
            return Ok((rest / last_coefficient, 0));
        }
        // Both months are on the trend, which grows by e^x from the previous node to the last
        // month read and by e^(share x) to the first. The logarithm of the level read is
        // increasing and convex in x, so Newton's method settles from any start.
        let share = read.first.months_since(previous.month) as f64
            / read.last.months_since(previous.month) as f64;
        let scale = previous.level / target;
        let first_coefficient =
            first_weight * seasonal_factor(&self.seasonal_factors, read.first) * scale;
        let last_coefficient = last_coefficient * scale;
        let terms = |x: f64| {
            (
                first_coefficient * portable::exp(share * x),
                last_coefficient * portable::exp(x),
            )
        };
        let solved = newton_raphson(
            |x| {
                let (first, last) = terms(x);
                portable::log(first + last)
            },
            |x| {
                let (first, last) = terms(x);
                (share * first + last) / (first + last)
            },
            0.0,
            &SolverConfig::new(LOG_LEVEL_TOLERANCE, MAX_NODE_ITERATIONS),
        )
        .map_err(|error| Error::Numerical(error.to_string()))?;
        Ok((
            previous.level * portable::exp(solved.root),
            solved.iterations as usize,
        ))
    }

    /// The swap's rate on the finished curve, refused outside its tolerance.
    fn reprice(
        &self,
        swap: &ZeroCouponInflationSwapHelper,
        years: f64,
        observation: IndexObservation,
    ) -> Result<QuoteRepricing> {
        let growth = self.reference_level(swap.maturity_date, observation)?
            / self.start_level(swap, observation)?;
        let rate = rate_from_log_accumulation(portable::log(growth), years, Compounding::Annual)?;
        let model = swap.quote.model_rate_quote(rate)?;
        let residual = model.value - swap.quote.value;
        if residual.abs() > swap.tolerance {
            return Err(Error::RepricingFailure {
                helper_id: swap.id.clone(),
                residual,
                tolerance: swap.tolerance,
            });
        }
        Ok(QuoteRepricing {
            helper_id: swap.id.clone(),
            pillar: swap.maturity_date,
            input: swap.quote,
            model,
            residual,
            tolerance: swap.tolerance,
        })
    }
}

/// A calendar month's seasonal factor. The month is a real one.
fn seasonal_factor(factors: &[f64; 12], month: YearMonth) -> f64 {
    factors[month.month as usize - 1]
}

fn validate_month(month: YearMonth) -> Result<()> {
    if !(1..=12).contains(&month.month) || !(1..=9999).contains(&month.year) {
        return Err(Error::invalid(
            "index.month",
            "must be a calendar month in years 0001..9999",
        ));
    }
    Ok(())
}
