//! Scenario analysis with multiple curve bumps.
//!
//! Scenarios combine multiple bump types (parallel, key-rate, twist, etc.)
//! to model stress tests and market scenarios.
//!
//! # Example
//!
//! ```rust,ignore
//! use convex_curves::bumping::{Scenario, ScenarioBump, ShiftedZeroCurve};
//!
//! let scenario = Scenario::new("Rates +100bp, Credit +50bp")
//!     .with_bump(ScenarioBump::parallel(100.0))
//!     .with_bump(ScenarioBump::credit_spread(50.0));
//!
//! let stressed = ShiftedZeroCurve::new(&curve, &scenario);
//! ```

use std::sync::Arc;

use super::key_rate::{KeyRateBump, STANDARD_KEY_RATE_TENORS};
use super::zero_shift::ZeroRateShift;

/// A single bump component within a scenario.
#[derive(Clone)]
pub enum ScenarioBump {
    /// Parallel (uniform) shift across all tenors.
    Parallel {
        /// Shift in basis points.
        shift_bps: f64,
    },

    /// Steepener: short rates down, long rates up.
    Steepener {
        /// Downward shift at short end (in bps, positive = rates down).
        short_shift_bps: f64,
        /// Upward shift at long end (in bps, positive = rates up).
        long_shift_bps: f64,
        /// Pivot tenor where shift is zero (years).
        pivot_tenor: f64,
    },

    /// Flattener: short rates up, long rates down.
    Flattener {
        /// Upward shift at short end (in bps).
        short_shift_bps: f64,
        /// Downward shift at long end (in bps).
        long_shift_bps: f64,
        /// Pivot tenor where shift is zero (years).
        pivot_tenor: f64,
    },

    /// Key-rate bump at a specific tenor: a triangle that falls to nothing at its neighbours. In
    /// a [`Scenario`] they are the scenario's other key-rate tenors, and beyond its first and last
    /// the [`STANDARD_KEY_RATE_TENORS`]; alone, the standard tenors.
    KeyRate {
        /// Key tenor (years).
        tenor: f64,
        /// Shift in basis points.
        shift_bps: f64,
    },

    /// Credit spread widening/tightening.
    CreditSpread {
        /// Shift in basis points.
        shift_bps: f64,
    },

    /// Custom bump function.
    Custom {
        /// Name of the custom bump.
        name: String,
        /// Function that computes shift at each tenor.
        shift_fn: Arc<dyn Fn(f64) -> f64 + Send + Sync>,
    },
}

impl std::fmt::Debug for ScenarioBump {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ScenarioBump::Parallel { shift_bps } => f
                .debug_struct("Parallel")
                .field("shift_bps", shift_bps)
                .finish(),
            ScenarioBump::Steepener {
                short_shift_bps,
                long_shift_bps,
                pivot_tenor,
            } => f
                .debug_struct("Steepener")
                .field("short_shift_bps", short_shift_bps)
                .field("long_shift_bps", long_shift_bps)
                .field("pivot_tenor", pivot_tenor)
                .finish(),
            ScenarioBump::Flattener {
                short_shift_bps,
                long_shift_bps,
                pivot_tenor,
            } => f
                .debug_struct("Flattener")
                .field("short_shift_bps", short_shift_bps)
                .field("long_shift_bps", long_shift_bps)
                .field("pivot_tenor", pivot_tenor)
                .finish(),
            ScenarioBump::KeyRate { tenor, shift_bps } => f
                .debug_struct("KeyRate")
                .field("tenor", tenor)
                .field("shift_bps", shift_bps)
                .finish(),
            ScenarioBump::CreditSpread { shift_bps } => f
                .debug_struct("CreditSpread")
                .field("shift_bps", shift_bps)
                .finish(),
            ScenarioBump::Custom { name, .. } => f
                .debug_struct("Custom")
                .field("name", name)
                .finish_non_exhaustive(),
        }
    }
}

impl ScenarioBump {
    /// Creates a parallel shift bump.
    #[must_use]
    pub fn parallel(shift_bps: f64) -> Self {
        ScenarioBump::Parallel { shift_bps }
    }

    /// Creates a steepener bump.
    ///
    /// Short rates decrease, long rates increase.
    ///
    /// # Arguments
    ///
    /// * `short_shift_bps` - Downward shift at short end (positive = rates down)
    /// * `long_shift_bps` - Upward shift at long end (positive = rates up)
    /// * `pivot_tenor` - Tenor where shift is zero
    #[must_use]
    pub fn steepener(short_shift_bps: f64, long_shift_bps: f64, pivot_tenor: f64) -> Self {
        ScenarioBump::Steepener {
            short_shift_bps,
            long_shift_bps,
            pivot_tenor,
        }
    }

    /// Creates a flattener bump.
    ///
    /// Short rates increase, long rates decrease.
    #[must_use]
    pub fn flattener(short_shift_bps: f64, long_shift_bps: f64, pivot_tenor: f64) -> Self {
        ScenarioBump::Flattener {
            short_shift_bps,
            long_shift_bps,
            pivot_tenor,
        }
    }

    /// Creates a key-rate bump at `tenor`, shaped by its neighbours as
    /// [`ScenarioBump::KeyRate`] says.
    #[must_use]
    pub fn key_rate(tenor: f64, shift_bps: f64) -> Self {
        ScenarioBump::KeyRate { tenor, shift_bps }
    }

    /// Creates a credit spread bump.
    #[must_use]
    pub fn credit_spread(shift_bps: f64) -> Self {
        ScenarioBump::CreditSpread { shift_bps }
    }

    /// Creates a custom bump with a user-defined function.
    #[must_use]
    pub fn custom<F>(name: impl Into<String>, shift_fn: F) -> Self
    where
        F: Fn(f64) -> f64 + Send + Sync + 'static,
    {
        ScenarioBump::Custom {
            name: name.into(),
            shift_fn: Arc::new(shift_fn),
        }
    }

    /// Computes the shift at a given tenor, of this bump alone.
    pub fn shift_at(&self, t: f64) -> f64 {
        match self {
            ScenarioBump::Parallel { shift_bps } => shift_bps / 10_000.0,

            ScenarioBump::Steepener {
                short_shift_bps,
                long_shift_bps,
                pivot_tenor,
            } => {
                // Linear interpolation from -short_shift at t=0 to +long_shift at t=30
                // Zero at pivot
                let shift = if t < *pivot_tenor {
                    // Below pivot: negative shift (rates down)
                    -short_shift_bps * (1.0 - t / pivot_tenor)
                } else {
                    // Above pivot: positive shift (rates up)
                    // Scale so that shift reaches long_shift_bps at 30Y
                    let remaining = 30.0 - pivot_tenor;
                    if remaining > 0.0 {
                        long_shift_bps * ((t - pivot_tenor) / remaining).min(1.0)
                    } else {
                        *long_shift_bps
                    }
                };
                shift / 10_000.0
            }

            ScenarioBump::Flattener {
                short_shift_bps,
                long_shift_bps,
                pivot_tenor,
            } => {
                // Opposite of steepener
                let shift = if t < *pivot_tenor {
                    // Below pivot: positive shift (rates up)
                    short_shift_bps * (1.0 - t / pivot_tenor)
                } else {
                    // Above pivot: negative shift (rates down)
                    let remaining = 30.0 - pivot_tenor;
                    if remaining > 0.0 {
                        -long_shift_bps * ((t - pivot_tenor) / remaining).min(1.0)
                    } else {
                        -long_shift_bps
                    }
                };
                shift / 10_000.0
            }

            ScenarioBump::KeyRate { tenor, shift_bps } => {
                KeyRateBump::new(*tenor, *shift_bps).shift_at(t)
            }

            ScenarioBump::CreditSpread { shift_bps } => shift_bps / 10_000.0,

            ScenarioBump::Custom { shift_fn, .. } => shift_fn(t),
        }
    }

    /// Returns a description of this bump.
    #[must_use]
    pub fn description(&self) -> String {
        match self {
            ScenarioBump::Parallel { shift_bps } => {
                format!(
                    "Parallel {}{:.0}bp",
                    if *shift_bps >= 0.0 { "+" } else { "" },
                    shift_bps
                )
            }
            ScenarioBump::Steepener {
                short_shift_bps,
                long_shift_bps,
                pivot_tenor,
            } => {
                format!(
                    "Steepener -{:.0}bp/{:.0}Y/+{:.0}bp",
                    short_shift_bps, pivot_tenor, long_shift_bps
                )
            }
            ScenarioBump::Flattener {
                short_shift_bps,
                long_shift_bps,
                pivot_tenor,
            } => {
                format!(
                    "Flattener +{:.0}bp/{:.0}Y/-{:.0}bp",
                    short_shift_bps, pivot_tenor, long_shift_bps
                )
            }
            ScenarioBump::KeyRate { tenor, shift_bps } => {
                format!(
                    "KR{:.0}Y {}{:.0}bp",
                    tenor,
                    if *shift_bps >= 0.0 { "+" } else { "" },
                    shift_bps
                )
            }
            ScenarioBump::CreditSpread { shift_bps } => {
                format!(
                    "Credit {}{:.0}bp",
                    if *shift_bps >= 0.0 { "+" } else { "" },
                    shift_bps
                )
            }
            ScenarioBump::Custom { name, .. } => name.clone(),
        }
    }
}

/// A scenario consisting of multiple bumps, applied with
/// [`ShiftedZeroCurve::new`](super::ShiftedZeroCurve::new).
///
/// Bumps are applied additively, a key-rate bump's triangle running to the scenario's other
/// key-rate tenors.
#[derive(Debug, Clone)]
pub struct Scenario {
    /// Name of the scenario.
    name: String,
    /// Bumps to apply.
    bumps: Vec<ScenarioBump>,
    /// The key-rate bumps, each with its neighbours among the others, found as the bumps are
    /// added.
    key_rates: Vec<KeyRateBump>,
}

impl Scenario {
    /// Creates a new scenario with the given name.
    #[must_use]
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            bumps: Vec::new(),
            key_rates: Vec::new(),
        }
    }

    /// Adds a bump to the scenario.
    #[must_use]
    pub fn with_bump(self, bump: ScenarioBump) -> Self {
        self.with_bumps([bump])
    }

    /// Adds multiple bumps to the scenario.
    #[must_use]
    pub fn with_bumps(mut self, bumps: impl IntoIterator<Item = ScenarioBump>) -> Self {
        self.bumps.extend(bumps);
        self.key_rates = key_rates_among(&self.bumps);
        self
    }

    /// Returns the scenario name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Returns the bumps in this scenario.
    #[must_use]
    pub fn bumps(&self) -> &[ScenarioBump] {
        &self.bumps
    }

    /// Computes the total shift at a given tenor. A key-rate bump's neighbours are the
    /// scenario's other key-rate tenors, whatever order the bumps were added in.
    #[must_use]
    pub fn total_shift_at(&self, t: f64) -> f64 {
        let others: f64 = self
            .bumps
            .iter()
            .filter(|bump| !matches!(bump, ScenarioBump::KeyRate { .. }))
            .map(|bump| bump.shift_at(t))
            .sum();
        others
            + self
                .key_rates
                .iter()
                .map(|bump| bump.shift_at(t))
                .sum::<f64>()
    }

    /// Returns a description of all bumps in this scenario.
    #[must_use]
    pub fn description(&self) -> String {
        if self.bumps.is_empty() {
            format!("{}: (no bumps)", self.name)
        } else {
            let bump_descs: Vec<_> = self.bumps.iter().map(|b| b.description()).collect();
            format!("{}: {}", self.name, bump_descs.join(", "))
        }
    }
}

impl ZeroRateShift for Scenario {
    fn shift_at(&self, t: f64) -> f64 {
        self.total_shift_at(t)
    }
}

/// The key-rate bumps among `bumps`, each falling to nothing at the nearest other key-rate tenor
/// either side, or failing one, the nearest standard tenor. Bumps at one tenor share their
/// neighbours, and so add.
fn key_rates_among(bumps: &[ScenarioBump]) -> Vec<KeyRateBump> {
    let key_tenors: Vec<f64> = bumps
        .iter()
        .filter_map(|bump| match bump {
            ScenarioBump::KeyRate { tenor, .. } => Some(*tenor),
            _ => None,
        })
        .collect();
    let nearest = |tenors: &[f64], is_on_side: &dyn Fn(f64) -> bool, pick: fn(f64, f64) -> f64| {
        tenors
            .iter()
            .copied()
            .filter(|&k| is_on_side(k))
            .reduce(pick)
    };
    bumps
        .iter()
        .filter_map(|bump| match *bump {
            ScenarioBump::KeyRate { tenor, shift_bps } => {
                let (below, above) = (|k: f64| k < tenor, |k: f64| k > tenor);
                let left = nearest(&key_tenors, &below, f64::max)
                    .or_else(|| nearest(STANDARD_KEY_RATE_TENORS, &below, f64::max));
                let right = nearest(&key_tenors, &above, f64::min)
                    .or_else(|| nearest(STANDARD_KEY_RATE_TENORS, &above, f64::min));
                Some(KeyRateBump::with_neighbors(tenor, shift_bps, left, right))
            }
            _ => None,
        })
        .collect()
}

/// Pre-built common scenarios.
pub mod presets {
    use super::*;

    /// Parallel up 100bp scenario.
    #[must_use]
    pub fn parallel_up_100bp() -> Scenario {
        Scenario::new("Parallel +100bp").with_bump(ScenarioBump::parallel(100.0))
    }

    /// Parallel down 100bp scenario.
    #[must_use]
    pub fn parallel_down_100bp() -> Scenario {
        Scenario::new("Parallel -100bp").with_bump(ScenarioBump::parallel(-100.0))
    }

    /// Parallel up 50bp scenario.
    #[must_use]
    pub fn parallel_up_50bp() -> Scenario {
        Scenario::new("Parallel +50bp").with_bump(ScenarioBump::parallel(50.0))
    }

    /// Parallel down 50bp scenario.
    #[must_use]
    pub fn parallel_down_50bp() -> Scenario {
        Scenario::new("Parallel -50bp").with_bump(ScenarioBump::parallel(-50.0))
    }

    /// Steepener: short rates -25bp, long rates +25bp, pivot at 5Y.
    #[must_use]
    pub fn steepener_50bp() -> Scenario {
        Scenario::new("Steepener 50bp").with_bump(ScenarioBump::steepener(25.0, 25.0, 5.0))
    }

    /// Flattener: short rates +25bp, long rates -25bp, pivot at 5Y.
    #[must_use]
    pub fn flattener_50bp() -> Scenario {
        Scenario::new("Flattener 50bp").with_bump(ScenarioBump::flattener(25.0, 25.0, 5.0))
    }

    /// Credit widening 50bp.
    #[must_use]
    pub fn credit_widening_50bp() -> Scenario {
        Scenario::new("Credit +50bp").with_bump(ScenarioBump::credit_spread(50.0))
    }

    /// Credit tightening 50bp.
    #[must_use]
    pub fn credit_tightening_50bp() -> Scenario {
        Scenario::new("Credit -50bp").with_bump(ScenarioBump::credit_spread(-50.0))
    }

    /// Combined rates up + credit widening (flight to quality reverse).
    #[must_use]
    pub fn rates_up_credit_wide() -> Scenario {
        Scenario::new("Rates +100bp, Credit +50bp")
            .with_bump(ScenarioBump::parallel(100.0))
            .with_bump(ScenarioBump::credit_spread(50.0))
    }

    /// Combined rates down + credit tightening (risk-on).
    #[must_use]
    pub fn rates_down_credit_tight() -> Scenario {
        Scenario::new("Rates -100bp, Credit -50bp")
            .with_bump(ScenarioBump::parallel(-100.0))
            .with_bump(ScenarioBump::credit_spread(-50.0))
    }

    /// Standard regulatory scenarios for stress testing.
    #[must_use]
    pub fn regulatory_scenarios() -> Vec<Scenario> {
        vec![
            parallel_up_100bp(),
            parallel_down_100bp(),
            steepener_50bp(),
            flattener_50bp(),
            credit_widening_50bp(),
        ]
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

    /// One curve, its rates quoted continuously, semiannually and annually.
    fn one_curve_quoted_three_ways() -> [RateCurve<DiscreteCurve>; 3] {
        let tenors = vec![1.0, 2.0, 5.0, 10.0, 20.0, 30.0];
        let continuous = [0.04, 0.042, 0.046, 0.05, 0.052, 0.054];
        let quoted = |compounding, rate: fn(f64) -> f64| {
            RateCurve::new(
                DiscreteCurve::new(
                    Date::from_ymd(2024, 1, 1).unwrap(),
                    tenors.clone(),
                    continuous.iter().map(|&r| rate(r)).collect(),
                    ValueType::ZeroRate {
                        compounding,
                        day_count: DayCountConvention::Act365Fixed,
                    },
                    InterpolationMethod::LogLinear,
                )
                .unwrap(),
            )
        };
        [
            quoted(Compounding::Continuous, |r| r),
            quoted(Compounding::SemiAnnual, |r| 2.0 * ((r / 2.0).exp() - 1.0)),
            quoted(Compounding::Annual, |r| r.exp() - 1.0),
        ]
    }

    #[test]
    fn test_parallel_bump() {
        let bump = ScenarioBump::parallel(100.0);
        assert_relative_eq!(bump.shift_at(5.0), 0.01, epsilon = 1e-10);
        assert_relative_eq!(bump.shift_at(10.0), 0.01, epsilon = 1e-10);
    }

    #[test]
    fn test_steepener() {
        let bump = ScenarioBump::steepener(50.0, 50.0, 10.0);

        // At t=0: -50bp
        assert_relative_eq!(bump.shift_at(0.0), -0.005, epsilon = 1e-10);

        // At pivot (10Y): 0
        assert_relative_eq!(bump.shift_at(10.0), 0.0, epsilon = 1e-10);

        // At 30Y: +50bp
        assert_relative_eq!(bump.shift_at(30.0), 0.005, epsilon = 1e-10);
    }

    #[test]
    fn test_flattener() {
        let bump = ScenarioBump::flattener(50.0, 50.0, 10.0);

        // At t=0: +50bp
        assert_relative_eq!(bump.shift_at(0.0), 0.005, epsilon = 1e-10);

        // At pivot (10Y): 0
        assert_relative_eq!(bump.shift_at(10.0), 0.0, epsilon = 1e-10);

        // At 30Y: -50bp
        assert_relative_eq!(bump.shift_at(30.0), -0.005, epsilon = 1e-10);
    }

    #[test]
    fn test_key_rate_bump() {
        let bump = ScenarioBump::key_rate(5.0, 100.0);

        // At key tenor
        assert_relative_eq!(bump.shift_at(5.0), 0.01, epsilon = 1e-10);

        // At neighbors
        assert_relative_eq!(bump.shift_at(3.0), 0.0, epsilon = 1e-10);
        assert_relative_eq!(bump.shift_at(7.0), 0.0, epsilon = 1e-10);
    }

    /// A key-rate bump alone falls to nothing at its neighbours among the standard tenors.
    #[test]
    fn a_lone_key_rate_bump_runs_to_the_standard_tenors() {
        let bump = ScenarioBump::key_rate(5.0, 10.0);
        let alone = Scenario::new("5y").with_bump(bump.clone());
        let tenors = [2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0];
        assert_eq!(
            tenors.map(|t| alone.total_shift_at(t)),
            [0.0, 0.0, 0.0005, 0.001, 0.0005, 0.0, 0.0]
        );
        assert_eq!(
            tenors.map(|t| bump.shift_at(t)),
            tenors.map(|t| alone.total_shift_at(t))
        );
    }

    /// Key-rate bumps take their neighbours from each other, so bumps of one size at 2, 5 and 10
    /// years shift every tenor between them by that size, falling to nothing at the standard
    /// tenors beyond them, 1 and 20 years.
    #[test]
    fn key_rate_bumps_run_to_each_other() {
        let scenario = Scenario::new("2/5/10")
            .with_bumps([2.0, 5.0, 10.0].map(|tenor| ScenarioBump::key_rate(tenor, 10.0)));
        for t in [2.0, 3.0, 4.0, 7.0, 10.0] {
            assert_relative_eq!(scenario.total_shift_at(t), 0.001, epsilon = 1e-15);
        }
        assert_relative_eq!(scenario.total_shift_at(1.5), 0.0005, epsilon = 1e-15);
        assert_relative_eq!(scenario.total_shift_at(15.0), 0.0005, epsilon = 1e-15);
        for t in [0.5, 1.0, 20.0, 25.0] {
            assert_eq!(scenario.total_shift_at(t), 0.0, "at {t}");
        }
    }

    /// A lone +1 bp bump at a standard tenor is that tenor's key-rate bucket's shift, so a
    /// scenario at a tenor moves the price by its bucket.
    #[test]
    fn a_lone_bump_at_a_standard_tenor_is_its_buckets_shift() {
        let ladder = KeyRateBump::custom_profile(STANDARD_KEY_RATE_TENORS, 1.0);
        for bucket in ladder {
            let scenario = Scenario::new("one tenor")
                .with_bump(ScenarioBump::key_rate(bucket.key_tenor(), 1.0));
            for t in [
                0.0, 0.3, 0.75, 1.5, 4.0, 6.0, 8.5, 12.0, 15.0, 25.0, 30.0, 45.0,
            ] {
                assert_eq!(
                    scenario.total_shift_at(t),
                    bucket.shift_at(t),
                    "{bucket:?} at {t}"
                );
            }
        }
    }

    /// The scenario shifts the continuous zero rates, so one curve has one stressed curve however
    /// its rates are quoted: at its nodes, where the three quotings are one curve.
    #[test]
    fn a_scenario_does_not_depend_on_how_its_curve_is_quoted() {
        let scenario = Scenario::new("mixed")
            .with_bump(ScenarioBump::steepener(-10.0, 15.0, 5.0))
            .with_bumps([2.0, 10.0].map(|tenor| ScenarioBump::key_rate(tenor, 25.0)));
        let stressed = one_curve_quoted_three_ways().map(|curve| {
            let shifted = ShiftedZeroCurve::new(&curve, &scenario);
            [1.0, 2.0, 5.0, 10.0, 20.0, 30.0].map(|t| shifted.discount_factor(t).unwrap())
        });
        for other in &stressed[1..] {
            for (a, b) in stressed[0].iter().zip(other) {
                assert_relative_eq!(a, b, max_relative = 1e-12);
            }
        }
    }

    /// Bumps of one size at every standard tenor are a parallel shift of that size.
    #[test]
    fn key_rate_bumps_at_every_standard_tenor_are_a_parallel_shift() {
        let ladder = Scenario::new("ladder").with_bumps(
            STANDARD_KEY_RATE_TENORS
                .iter()
                .map(|&tenor| ScenarioBump::key_rate(tenor, 10.0)),
        );
        let parallel = Scenario::new("parallel").with_bump(ScenarioBump::parallel(10.0));
        let [curve, ..] = one_curve_quoted_three_ways();
        for t in [0.1, 1.0, 2.5, 4.0, 12.0, 22.5, 30.0, 40.0] {
            assert_relative_eq!(
                ladder.total_shift_at(t),
                parallel.total_shift_at(t),
                epsilon = 1e-15
            );
            assert_relative_eq!(
                ShiftedZeroCurve::new(&curve, &ladder)
                    .discount_factor(t)
                    .unwrap(),
                ShiftedZeroCurve::new(&curve, &parallel)
                    .discount_factor(t)
                    .unwrap(),
                max_relative = 1e-14
            );
        }
    }

    /// A bump of nothing is a neighbour too, so it holds its tenor still; two bumps at one tenor
    /// add; and the order the bumps come in does not matter.
    #[test]
    fn key_rate_neighbours_count_a_bump_of_nothing_and_ignore_order() {
        let pinned = [(2.0, 10.0), (5.0, 0.0), (10.0, 10.0)];
        let scenario = |bumps: &[(f64, f64)]| {
            Scenario::new("key rates").with_bumps(
                bumps
                    .iter()
                    .map(|&(tenor, shift_bps)| ScenarioBump::key_rate(tenor, shift_bps)),
            )
        };
        let forward = scenario(&pinned);
        assert_eq!(forward.total_shift_at(5.0), 0.0);
        assert_relative_eq!(forward.total_shift_at(3.5), 0.0005, epsilon = 1e-15);
        let mut reversed = pinned;
        reversed.reverse();
        let reversed = scenario(&reversed);
        for t in [1.0, 2.5, 3.5, 5.0, 7.5, 12.0] {
            assert_relative_eq!(
                forward.total_shift_at(t),
                reversed.total_shift_at(t),
                epsilon = 1e-18
            );
        }
        let doubled = scenario(&[(5.0, 10.0), (10.0, 10.0), (5.0, 10.0)]);
        assert_relative_eq!(doubled.total_shift_at(5.0), 0.002, epsilon = 1e-15);
    }

    #[test]
    fn test_scenario_creation() {
        let scenario = Scenario::new("Test Scenario")
            .with_bump(ScenarioBump::parallel(50.0))
            .with_bump(ScenarioBump::credit_spread(25.0));

        assert_eq!(scenario.name(), "Test Scenario");
        assert_eq!(scenario.bumps().len(), 2);
    }

    #[test]
    fn test_scenario_total_shift() {
        let scenario = Scenario::new("Combined")
            .with_bump(ScenarioBump::parallel(50.0))
            .with_bump(ScenarioBump::parallel(25.0));

        // Total should be 75bp at all tenors
        assert_relative_eq!(scenario.total_shift_at(5.0), 0.0075, epsilon = 1e-10);
        assert_relative_eq!(scenario.total_shift_at(10.0), 0.0075, epsilon = 1e-10);
    }

    #[test]
    fn test_preset_parallel_up() {
        let scenario = presets::parallel_up_100bp();
        assert_eq!(scenario.name(), "Parallel +100bp");
        assert_relative_eq!(scenario.total_shift_at(5.0), 0.01, epsilon = 1e-10);
    }

    #[test]
    fn test_preset_steepener() {
        let scenario = presets::steepener_50bp();

        // Short end should be down
        assert!(scenario.total_shift_at(1.0) < 0.0);

        // At pivot should be near zero
        assert!(scenario.total_shift_at(5.0).abs() < 0.0001);

        // Long end should be up
        assert!(scenario.total_shift_at(30.0) > 0.0);
    }

    #[test]
    fn test_preset_flattener() {
        let scenario = presets::flattener_50bp();

        // Short end should be up
        assert!(scenario.total_shift_at(1.0) > 0.0);

        // At pivot should be near zero
        assert!(scenario.total_shift_at(5.0).abs() < 0.0001);

        // Long end should be down
        assert!(scenario.total_shift_at(30.0) < 0.0);
    }

    #[test]
    fn test_regulatory_scenarios() {
        let scenarios = presets::regulatory_scenarios();
        assert_eq!(scenarios.len(), 5);
    }

    #[test]
    fn test_scenario_description() {
        let scenario = Scenario::new("Test")
            .with_bump(ScenarioBump::parallel(100.0))
            .with_bump(ScenarioBump::credit_spread(50.0));

        let desc = scenario.description();
        assert!(desc.contains("Test"));
        assert!(desc.contains("Parallel"));
        assert!(desc.contains("Credit"));
    }

    #[test]
    fn test_custom_bump() {
        let bump = ScenarioBump::custom("Hump", |t: f64| {
            // Hump centered at 5Y
            let peak: f64 = 0.01; // 100bp
            let width: f64 = 3.0;
            peak * (-(t - 5.0).powi(2) / (2.0 * width.powi(2))).exp()
        });

        // Peak at 5Y
        let shift_5y = bump.shift_at(5.0);
        assert_relative_eq!(shift_5y, 0.01, epsilon = 1e-10);

        // Lower at other tenors
        let shift_short = bump.shift_at(1.0);
        let shift_long = bump.shift_at(10.0);
        assert!(shift_short < shift_5y);
        assert!(shift_long < shift_5y);
    }
}
