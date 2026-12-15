//! Trinomial tree for HW1F, on the lattice of QL's `TreeCallableFixedRateBondEngine`
//! (Brigo-Mercurio §3.7). Supports non-uniform time grids so events land on layers exactly.

use convex_math::portable;

/// The three nodes of the next layer a node branches to, `k + 1`, `k` and `k - 1`, and their
/// probabilities.
#[derive(Debug, Clone, Copy)]
struct Branching {
    k: i32,
    pu: f64,
    pm: f64,
    pd: f64,
}

/// Branching from `(j, dx_in)` at layer i to layer i+1 (spacing `dx_out`),
/// with mean-reversion factor `m = exp(-a·dt[i])`. `k` is the node nearest the mean, so the
/// mean is within half a node of it and no probability is negative.
#[allow(clippy::manual_midpoint)] // polynomial probability formulas, not midpoints
fn branching_at(j: i32, m: f64, dx_in: f64, dx_out: f64) -> Branching {
    let mean = j as f64 * (dx_in / dx_out) * m;
    let k = mean.round() as i32;
    let eta = mean - k as f64;
    Branching {
        k,
        pu: 1.0 / 6.0 + (eta * eta + eta) / 2.0,
        pm: 2.0 / 3.0 - eta * eta,
        pd: 1.0 / 6.0 + (eta * eta - eta) / 2.0,
    }
}

/// Non-uniform grid hitting every `mandatory` time exactly, padded with
/// roughly `desired_steps` intermediate points. Mirrors QL's
/// `TimeGrid(begin, end, steps, mandatoryTimes)`.
#[must_use]
pub fn build_event_grid(end: f64, mandatory: &[f64], desired_steps: usize) -> Vec<f64> {
    assert!(end > 0.0, "grid endpoint must be positive");
    assert!(desired_steps >= 1, "grid must have at least one step");

    let tol = end * 1e-12;
    let mut sorted: Vec<f64> = mandatory
        .iter()
        .copied()
        .filter(|&t| t > tol && t < end - tol)
        .collect();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap());
    sorted.dedup_by(|a, b| (*a - *b).abs() < tol);

    let mut anchors = Vec::with_capacity(sorted.len() + 2);
    anchors.push(0.0);
    anchors.extend(sorted);
    anchors.push(end);

    let dt_target = end / desired_steps as f64;
    let mut grid = Vec::with_capacity(desired_steps + anchors.len());
    grid.push(0.0);
    for w in anchors.windows(2) {
        let span = w[1] - w[0];
        let n_sub = ((span / dt_target).ceil() as usize).max(1);
        let sub_dt = span / n_sub as f64;
        for k in 1..=n_sub {
            grid.push(w[0] + sub_dt * k as f64);
        }
    }
    *grid.last_mut().unwrap() = end;
    grid
}

/// The dirty prices (clean plus accrued) a bond can be redeemed at on one layer, by the issuer
/// calling it or the holder putting it.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ExercisePrices {
    pub call: Option<f64>,
    pub put: Option<f64>,
}

impl ExercisePrices {
    /// The holder's value where the bond is worth `unexercised` if neither side acts. If the put
    /// price is above the call price, the holder gets the put.
    #[must_use]
    pub fn holder_value(self, unexercised: f64) -> f64 {
        let called = self.call.map_or(unexercised, |call| unexercised.min(call));
        self.put.map_or(called, |put| called.max(put))
    }
}

#[derive(Debug, Clone)]
pub struct TrinomialTree {
    pub steps: usize,
    /// Length of each step in years. Length steps.
    dt: Vec<f64>,
    /// j-spacing at layer i+1: √3 standard deviations of the short rate over `dt[i]`, which are
    /// `σ·√((1 − exp(−2a·dt[i])) / 2a)` each. Length steps+1.
    dx: Vec<f64>,
    /// Layer i has the nodes `-half_widths[i]..=half_widths[i]`: every node its layer before
    /// branches to. Length steps+1.
    half_widths: Vec<i32>,
    /// `m[i] = exp(-a·dt[i])`. Length steps.
    m: Vec<f64>,
    /// Arrow-Debreu fitting shift; `alpha[i]` reprices the discount factor to layer i+1.
    alpha: Vec<f64>,
}

/// The index of node 0 in a row wide enough for every layer.
fn centre_of(half_widths: &[i32]) -> i32 {
    half_widths.iter().copied().max().unwrap_or(0)
}

impl TrinomialTree {
    /// Uniform grid with `steps` intervals over `[0, maturity]`.
    #[must_use]
    pub fn build_hull_white<F>(
        zero_rates: F,
        a: f64,
        sigma: f64,
        maturity: f64,
        steps: usize,
    ) -> Self
    where
        F: Fn(f64) -> f64,
    {
        assert!(steps > 0, "trinomial tree needs at least 1 step");
        let times: Vec<f64> = (0..=steps)
            .map(|i| maturity * i as f64 / steps as f64)
            .collect();
        let discounts: Vec<f64> = times
            .iter()
            .map(|&t| portable::exp(-zero_rates(t) * t))
            .collect();
        Self::build_hull_white_on_grid(a, sigma, &times, &discounts)
    }

    /// Strictly-increasing grid starting at 0, and the discount factor to each of its times.
    /// Use with `build_event_grid` to align cashflow and call dates onto layers exactly.
    #[must_use]
    pub fn build_hull_white_on_grid(a: f64, sigma: f64, times: &[f64], discounts: &[f64]) -> Self {
        assert!(a > 0.0, "Hull-White mean reversion must be positive");
        assert!(sigma > 0.0, "Hull-White volatility must be positive");
        assert!(times.len() >= 2, "time grid needs at least 2 points");
        assert!(times[0].abs() < 1e-12, "time grid must start at 0");
        assert_eq!(times.len(), discounts.len(), "one discount factor a time");

        let steps = times.len() - 1;
        let mut dt = Vec::with_capacity(steps);
        let mut dx = Vec::with_capacity(steps + 1);
        let mut m = Vec::with_capacity(steps);

        for i in 0..steps {
            let d = times[i + 1] - times[i];
            assert!(d > 0.0, "time grid must be strictly increasing");
            dt.push(d);
            m.push(portable::exp(-a * d));
        }
        // dx[0] is never used in arithmetic that affects results (j=0 at the
        // root); set it equal to dx[1] so branching_at can divide unconditionally.
        let spacing =
            |d: f64| sigma * (3.0 * (1.0 - portable::exp(-2.0 * a * d)) / (2.0 * a)).sqrt();
        dx.push(spacing(dt[0]));
        dx.extend(dt.iter().map(|&d| spacing(d)));

        // The outermost node branches furthest, so it sets the next layer's width. Mean
        // reversion bounds the width on a uniform grid; a shorter step has closer nodes, and
        // more of them.
        let mut half_widths = Vec::with_capacity(steps + 1);
        half_widths.push(0);
        for i in 0..steps {
            half_widths.push(branching_at(half_widths[i], m[i], dx[i], dx[i + 1]).k + 1);
        }
        let centre = centre_of(&half_widths);

        // Forward induction with Arrow-Debreu prices Q[i][j+centre].
        let row_len = (2 * centre + 1) as usize;
        let mut alpha = vec![0.0f64; steps];
        let mut q = vec![0.0f64; row_len];
        q[centre as usize] = 1.0;
        let mut q_next = vec![0.0f64; row_len];

        for (i, alpha_i) in alpha.iter_mut().enumerate() {
            let nodes = -half_widths[i]..=half_widths[i];
            let dx_i = dx[i];
            let dt_i = dt[i];

            // exp(-α[i]·dt[i]) · Σ_j Q[i][j] · exp(-x_j·dt[i]) = D(t_{i+1})
            let mut numer = 0.0f64;
            for j in nodes.clone() {
                numer += q[(j + centre) as usize] * portable::exp(-(j as f64 * dx_i) * dt_i);
            }
            *alpha_i = portable::log((numer / discounts[i + 1]).max(1e-300)) / dt_i;

            // Propagate Q[i] → Q[i+1].
            q_next.fill(0.0);
            for j in nodes {
                let br = branching_at(j, m[i], dx_i, dx[i + 1]);
                let weight =
                    q[(j + centre) as usize] * portable::exp(-(*alpha_i + j as f64 * dx_i) * dt_i);
                let child = (br.k + centre) as usize;
                q_next[child + 1] += weight * br.pu;
                q_next[child] += weight * br.pm;
                q_next[child - 1] += weight * br.pd;
            }
            std::mem::swap(&mut q, &mut q_next);
        }

        Self {
            steps,
            dt,
            dx,
            half_widths,
            m,
            alpha,
        }
    }

    /// Backward-induction PV. `cashflow_at(i)` is added at layer i after
    /// exercise at `exercise_at(i)`: the prices bound the continuation, not
    /// the post-coupon dirty value (matches QL `CouponAdjustment::post`
    /// semantics). The first and last layers are not exercised. `oas`
    /// shifts the short rate before discounting.
    #[must_use]
    pub fn price<C, E>(&self, oas: f64, mut cashflow_at: C, mut exercise_at: E) -> f64
    where
        C: FnMut(usize) -> f64,
        E: FnMut(usize) -> ExercisePrices,
    {
        let centre = centre_of(&self.half_widths);
        let row_len = (2 * centre + 1) as usize;
        let n = self.steps;

        let terminal = cashflow_at(n);
        let mut values = vec![terminal; row_len];
        let mut new_values = vec![0.0f64; row_len];

        for i in (0..n).rev() {
            let dx_i = self.dx[i];
            let dx_next = self.dx[i + 1];
            let dt_i = self.dt[i];
            let m_i = self.m[i];
            let exercise = if i > 0 {
                exercise_at(i)
            } else {
                ExercisePrices::default()
            };
            let cf_i = cashflow_at(i);
            for j in -self.half_widths[i]..=self.half_widths[i] {
                let br = branching_at(j, m_i, dx_i, dx_next);
                let r = self.alpha[i] + j as f64 * dx_i + oas;
                let df = portable::exp(-r * dt_i);
                let child = (br.k + centre) as usize;
                let cont = df
                    * (br.pu * values[child + 1]
                        + br.pm * values[child]
                        + br.pd * values[child - 1]);
                new_values[(j + centre) as usize] = exercise.holder_value(cont) + cf_i;
            }
            std::mem::swap(&mut values, &mut new_values);
        }

        values[centre as usize]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NO_EXERCISE: ExercisePrices = ExercisePrices {
        call: None,
        put: None,
    };
    const CALLED_AT_PAR: ExercisePrices = ExercisePrices {
        call: Some(100.0),
        put: None,
    };

    fn flat(rate: f64) -> impl Fn(f64) -> f64 {
        move |_t: f64| rate
    }

    #[test]
    fn flat_curve_zero_coupon_recovers_discount() {
        let tree = TrinomialTree::build_hull_white(flat(0.05), 0.03, 0.01, 1.0, 50);
        let n = tree.steps;
        let pv = tree.price(0.0, |i| if i == n { 100.0 } else { 0.0 }, |_| NO_EXERCISE);
        assert!((pv - 100.0_f64 * (-0.05_f64).exp()).abs() < 5e-6);
    }

    #[test]
    fn upward_curve_zero_coupon_recovers_discount() {
        let zero = |t: f64| 0.03 + 0.01 * t;
        let tree = TrinomialTree::build_hull_white(zero, 0.03, 0.008, 5.0, 60);
        let n = tree.steps;
        let pv = tree.price(0.0, |i| if i == n { 100.0 } else { 0.0 }, |_| NO_EXERCISE);
        assert!((pv - 100.0_f64 * (-zero(5.0) * 5.0).exp()).abs() < 5e-5);
    }

    #[test]
    fn intermediate_step_recovers_curve() {
        let zero = |t: f64| 0.04 - 0.001 * t;
        let tree = TrinomialTree::build_hull_white(zero, 0.05, 0.012, 5.0, 100);
        let half = tree.steps / 2;
        let pv = tree.price(
            0.0,
            |i| if i == half { 100.0 } else { 0.0 },
            |_| NO_EXERCISE,
        );
        let t_half = tree.dt.iter().take(half).sum::<f64>();
        assert!((pv - 100.0_f64 * (-zero(t_half) * t_half).exp()).abs() < 1e-3);
    }

    #[test]
    fn oas_shifts_price_consistently() {
        let tree = TrinomialTree::build_hull_white(flat(0.04), 0.03, 0.01, 5.0, 60);
        let n = tree.steps;
        let pv0 = tree.price(0.0, |i| if i == n { 100.0 } else { 0.0 }, |_| NO_EXERCISE);
        let pv100 = tree.price(0.01, |i| if i == n { 100.0 } else { 0.0 }, |_| NO_EXERCISE);
        // 100bp OAS over 5Y: ratio ≈ exp(-0.01 · 5) = exp(-0.05).
        let ratio = pv100 / pv0;
        assert!((ratio - (-0.01_f64 * 5.0).exp()).abs() < 1e-3);
    }

    #[test]
    fn callable_clips_holder_value() {
        let tree = TrinomialTree::build_hull_white(flat(0.02), 0.03, 0.01, 5.0, 60);
        let n = tree.steps;
        let coupon = 4.0_f64 / n as f64;
        let cf = |i: usize| {
            if i == n {
                100.0 + coupon
            } else if i > 0 {
                coupon
            } else {
                0.0
            }
        };
        let pv_uncalled = tree.price(0.0, cf, |_| NO_EXERCISE);
        let pv_called = tree.price(0.0, cf, |_| CALLED_AT_PAR);
        assert!(pv_called <= pv_uncalled);
    }

    #[test]
    fn coupon_on_call_date_is_received() {
        // Mid-layer coupon coincides with a binding cap of 100. Holder value
        // ≈ disc · (cap + coupon), not disc · cap (the pre-fix forfeit).
        let tree = TrinomialTree::build_hull_white(flat(0.02), 0.03, 0.01, 1.0, 50);
        let n = tree.steps;
        let mid = n / 2;
        let cf = |i: usize| match i {
            i if i == n => 105.0,
            i if i == mid => 3.0,
            _ => 0.0,
        };
        let pv_open = tree.price(0.0, cf, |_| NO_EXERCISE);
        let pv_call = tree.price(
            0.0,
            cf,
            |i| if i == mid { CALLED_AT_PAR } else { NO_EXERCISE },
        );
        let receive = (-0.02_f64 * 0.5).exp() * 103.0;
        let forfeit = (-0.02_f64 * 0.5).exp() * 100.0;
        assert!(pv_call < pv_open);
        assert!((pv_call - receive).abs() < (pv_call - forfeit).abs());
    }

    #[test]
    fn event_grid_hits_mandatory_times_exactly() {
        let mandatory = vec![0.42, 1.234, 2.7];
        let grid = build_event_grid(5.0, &mandatory, 60);
        assert!((grid[0]).abs() < 1e-12);
        assert!((grid.last().copied().unwrap() - 5.0).abs() < 1e-12);
        for m in &mandatory {
            assert!(grid.iter().any(|t| (t - m).abs() < 1e-12));
        }
        for w in grid.windows(2) {
            assert!(w[1] > w[0]);
        }
        assert!(grid.len() >= 60);
    }

    #[test]
    fn non_uniform_grid_recovers_discount() {
        let zero = |t: f64| 0.03 + 0.005 * t;
        let times = build_event_grid(4.0, &[0.71, 1.55, 2.31, 3.07], 80);
        let discounts: Vec<f64> = times.iter().map(|&t| (-zero(t) * t).exp()).collect();
        let tree = TrinomialTree::build_hull_white_on_grid(0.03, 0.008, &times, &discounts);
        let n = tree.steps;
        let pv = tree.price(0.0, |i| if i == n { 100.0 } else { 0.0 }, |_| NO_EXERCISE);
        assert!((pv - 100.0_f64 * (-zero(4.0) * 4.0).exp()).abs() < 1e-4);
    }

    #[test]
    fn every_branch_has_the_mean_and_variance_of_the_short_rate() {
        // A step as long as the one before it, and steps 30 times longer and shorter.
        for spacing_ratio in [1.0, 30.0_f64.sqrt(), 30.0_f64.sqrt().recip()] {
            for j in -200..=200 {
                let br = branching_at(j, 0.999, spacing_ratio, 1.0);
                let nodes = [(br.k + 1, br.pu), (br.k, br.pm), (br.k - 1, br.pd)];
                assert!(nodes.iter().all(|(_, p)| (0.0..=1.0).contains(p)), "{br:?}");
                let expect = |value: &dyn Fn(f64) -> f64| -> f64 {
                    nodes.iter().map(|(k, p)| p * value(f64::from(*k))).sum()
                };
                let mean = f64::from(j) * spacing_ratio * 0.999;
                assert!((expect(&|_| 1.0) - 1.0).abs() < 1e-12, "{br:?}");
                assert!((expect(&|x| x) - mean).abs() < 1e-9, "{br:?}");
                let variance = expect(&|x| (x - mean).powi(2));
                assert!((variance - 1.0 / 3.0).abs() < 1e-9, "{br:?}");
            }
        }
    }

    #[test]
    fn steps_of_any_length_recover_the_discount_factors() {
        // Thirty years of semiannual coupons, each the day after a call date.
        let events: Vec<f64> = (1..60)
            .flat_map(|half| [half as f64 / 2.0 - 1.0 / 365.0, half as f64 / 2.0])
            .collect();
        for steps in [20, 200, 1000] {
            let times = build_event_grid(30.0, &events, steps);
            let discounts: Vec<f64> = times.iter().map(|t| (-0.04 * t).exp()).collect();
            let tree = TrinomialTree::build_hull_white_on_grid(0.03, 0.01, &times, &discounts);
            for layer in (1..=tree.steps).step_by(tree.steps / 10) {
                let paid_at = |i| if i == layer { 1.0 } else { 0.0 };
                let price = tree.price(0.0, paid_at, |_| NO_EXERCISE);
                let error = price - discounts[layer];
                assert!(error.abs() < 1e-10, "{steps} {layer}: {error}");
            }
        }
    }
}
