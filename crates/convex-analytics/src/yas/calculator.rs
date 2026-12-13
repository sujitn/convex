//! Supplied fixed-bond yield, spread, risk and invoice diagnostics.
//!
//! Actual supported measures require their original pricing and convention context.
//! Historical supplied comparison targets do not establish vendor/model certification.
//!
//! # Historical supplied diagnostic example (unapproved)
//!
//! Boeing 7.5% 06/15/2025 (CUSIP: 097023AH7)
//! Settlement: 04/29/2020, Price: 110.503
//!
//! | Metric          | Bloomberg | Target Tolerance |
//! |-----------------|-----------|------------------|
//! | Street YTM      | 4.905895% | +/-0.0001%       |
//! | G-Spread        | 448.5 bps | +/-0.5 bps       |
//! | Z-Spread        | 444.7 bps | +/-1.0 bps       |
//! | Mod Duration    | 4.209     | +/-0.001         |
//! | Convexity       | 0.219     | +/-0.001         |

use super::invoice::{calculate_proceeds, SettlementInvoice};
use crate::error::{AnalyticsError, AnalyticsResult};
use crate::functions;
use crate::risk::{convexity::Convexity, duration::Duration, BondRiskMetrics, DV01};
use crate::spreads::{ParParAssetSwap, ZSpreadCalculator};
use crate::yields::{current_yield_from_amount, simple_yield};

use chrono::NaiveDate;
use convex_bonds::traits::{BondCashFlow, FixedCouponBond};
use convex_core::types::{Date, Frequency, Price, Spread, SpreadType};
use convex_curves::curves::ZeroCurve;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use std::sync::Arc;

/// Supported supplied-input diagnostic results, with explicit spread/risk types.
/// This is not a declaration of vendor or market-convention equivalence.
#[derive(Debug, Clone)]
pub struct YASResult {
    // ===== Yield Metrics =====
    /// Street convention yield-to-maturity (standard market quote)
    pub ytm: Decimal,

    /// Current yield: the annual coupon on the unpaid face over the clean price, in percent
    pub current_yield: Decimal,

    /// Simple yield in percent: `(C + (F - P) / L) / P`, with C the annual coupon on the unpaid
    /// face F, P the clean price and L the average life of F in years. A redemption or sink
    /// above or below par counts as par.
    pub simple_yield: Decimal,

    // ===== Spread Metrics =====
    /// G-Spread (yield - interpolated government yield)
    pub g_spread: Spread,

    /// Z-spread over the spot curve from settlement, as [`ZSpreadCalculator`] gives it
    pub z_spread: Spread,

    /// Benchmark spread (yield - nearest on-the-run tenor rate)
    pub benchmark_spread: Spread,

    /// Benchmark tenor used for benchmark spread (e.g., "5Y", "10Y")
    pub benchmark_tenor: String,

    /// Par asset swap spread over the swap curve, or over the spot curve when none is set
    pub asw_spread: Option<Spread>,

    /// Option-adjusted spread (for callable/putable bonds)
    pub oas: Option<Spread>,

    // ===== Risk Metrics =====
    /// Quoted-yield risk from the same dated bond owner and quote frequency as YTM.
    pub risk: BondRiskMetrics,

    // ===== Settlement Invoice =====
    /// Settlement calculation details
    pub invoice: SettlementInvoice,
}

impl YASResult {
    /// Returns the modified duration for quick access.
    #[must_use]
    pub fn modified_duration(&self) -> Decimal {
        self.risk.modified_duration.years()
    }

    /// Returns the convexity for quick access.
    #[must_use]
    pub fn convexity(&self) -> Decimal {
        self.risk.convexity.value()
    }

    /// Returns the DV01 per 100 face for quick access.
    #[must_use]
    pub fn dv01(&self) -> Decimal {
        self.risk.dv01_per_100.value()
    }

    /// Validates against Bloomberg reference values.
    ///
    /// Returns a vector of validation failures (empty if all pass).
    #[must_use]
    pub fn validate_bloomberg(&self, reference: &BloombergReference) -> Vec<ValidationFailure> {
        let mut failures = Vec::new();

        // YTM validation
        let ytm_diff = (self.ytm - reference.ytm).abs();
        if ytm_diff > reference.ytm_tolerance {
            failures.push(ValidationFailure {
                metric: "YTM".to_string(),
                expected: reference.ytm,
                actual: self.ytm,
                tolerance: reference.ytm_tolerance,
            });
        }

        // G-Spread validation
        let g_diff = (self.g_spread.as_bps() - reference.g_spread_bps).abs();
        if g_diff > reference.spread_tolerance_bps {
            failures.push(ValidationFailure {
                metric: "G-Spread".to_string(),
                expected: reference.g_spread_bps,
                actual: self.g_spread.as_bps(),
                tolerance: reference.spread_tolerance_bps,
            });
        }

        // Z-Spread validation
        let z_diff = (self.z_spread.as_bps() - reference.z_spread_bps).abs();
        if z_diff > reference.z_spread_tolerance_bps {
            failures.push(ValidationFailure {
                metric: "Z-Spread".to_string(),
                expected: reference.z_spread_bps,
                actual: self.z_spread.as_bps(),
                tolerance: reference.z_spread_tolerance_bps,
            });
        }

        // Modified Duration validation
        let dur_diff = (self.modified_duration() - reference.modified_duration).abs();
        if dur_diff > reference.duration_tolerance {
            failures.push(ValidationFailure {
                metric: "Modified Duration".to_string(),
                expected: reference.modified_duration,
                actual: self.modified_duration(),
                tolerance: reference.duration_tolerance,
            });
        }

        // Convexity validation
        let conv_diff = (self.convexity() - reference.convexity).abs();
        if conv_diff > reference.convexity_tolerance {
            failures.push(ValidationFailure {
                metric: "Convexity".to_string(),
                expected: reference.convexity,
                actual: self.convexity(),
                tolerance: reference.convexity_tolerance,
            });
        }

        failures
    }
}

impl std::fmt::Display for YASResult {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        writeln!(
            f,
            "============================================================"
        )?;
        writeln!(
            f,
            "                    YAS ANALYSIS                            "
        )?;
        writeln!(
            f,
            "============================================================"
        )?;
        writeln!(
            f,
            " YIELDS                                                     "
        )?;
        writeln!(f, "   Street Convention:  {:>10.6}%", self.ytm)?;
        writeln!(f, "   Current Yield:      {:>10.3}%", self.current_yield)?;
        writeln!(f, "   Simple Yield:       {:>10.3}%", self.simple_yield)?;
        writeln!(
            f,
            "------------------------------------------------------------"
        )?;
        writeln!(
            f,
            " SPREADS                                                    "
        )?;
        writeln!(
            f,
            "   G-Spread:           {:>10.1} bps",
            self.g_spread.as_bps()
        )?;
        writeln!(
            f,
            "   Benchmark Spread:   {:>10.1} bps  ({:>3})",
            self.benchmark_spread.as_bps(),
            self.benchmark_tenor
        )?;
        writeln!(
            f,
            "   Z-Spread:           {:>10.1} bps",
            self.z_spread.as_bps()
        )?;
        if let Some(asw) = &self.asw_spread {
            writeln!(f, "   ASW Spread:         {:>10.1} bps", asw.as_bps())?;
        }
        if let Some(oas) = &self.oas {
            writeln!(f, "   OAS:                {:>10.1} bps", oas.as_bps())?;
        }
        writeln!(
            f,
            "------------------------------------------------------------"
        )?;
        writeln!(
            f,
            " RISK METRICS                                               "
        )?;
        writeln!(
            f,
            "   Macaulay Duration:  {:>10.3}",
            self.risk.macaulay_duration.years()
        )?;
        writeln!(
            f,
            "   Modified Duration:  {:>10.3}",
            self.modified_duration()
        )?;
        writeln!(f, "   Convexity:          {:>10.3}", self.convexity())?;
        writeln!(f, "   DV01 (per $100):    ${:>9.4}", self.dv01())?;
        writeln!(
            f,
            "------------------------------------------------------------"
        )?;
        writeln!(
            f,
            " SETTLEMENT                                                 "
        )?;
        writeln!(f, "   Date:               {}", self.invoice.settlement_date)?;
        writeln!(
            f,
            "   Clean Price:        {:>10.6}%",
            self.invoice.clean_price
        )?;
        writeln!(
            f,
            "   Accrued Interest:   {:>10.6}%",
            self.invoice.accrued_interest
        )?;
        writeln!(
            f,
            "   Dirty Price:        {:>10.6}%",
            self.invoice.dirty_price
        )?;
        writeln!(
            f,
            "============================================================"
        )?;
        Ok(())
    }
}

/// Bloomberg reference values for validation.
#[derive(Debug, Clone)]
pub struct BloombergReference {
    /// Expected YTM
    pub ytm: Decimal,
    /// YTM tolerance (e.g., 0.0001 for +/-0.0001%)
    pub ytm_tolerance: Decimal,
    /// Expected G-spread in basis points
    pub g_spread_bps: Decimal,
    /// Spread tolerance in basis points
    pub spread_tolerance_bps: Decimal,
    /// Expected Z-spread in basis points
    pub z_spread_bps: Decimal,
    /// Z-spread tolerance in basis points
    pub z_spread_tolerance_bps: Decimal,
    /// Expected modified duration
    pub modified_duration: Decimal,
    /// Duration tolerance
    pub duration_tolerance: Decimal,
    /// Expected convexity
    pub convexity: Decimal,
    /// Convexity tolerance
    pub convexity_tolerance: Decimal,
}

impl BloombergReference {
    /// Boeing 7.5% 06/15/2025 reference values (Settlement: 04/29/2020, Price: 110.503)
    #[must_use]
    pub fn boeing_2025() -> Self {
        Self {
            ytm: dec!(4.905895),
            ytm_tolerance: dec!(0.0001),
            g_spread_bps: dec!(448.5),
            spread_tolerance_bps: dec!(0.5),
            z_spread_bps: dec!(444.7),
            z_spread_tolerance_bps: dec!(1.0),
            modified_duration: dec!(4.209),
            duration_tolerance: dec!(0.001),
            convexity: dec!(0.219),
            convexity_tolerance: dec!(0.001),
        }
    }
}

/// Validation failure information.
#[derive(Debug, Clone)]
pub struct ValidationFailure {
    /// Name of the metric that failed
    pub metric: String,
    /// Expected value
    pub expected: Decimal,
    /// Actual computed value
    pub actual: Decimal,
    /// Allowed tolerance
    pub tolerance: Decimal,
}

impl std::fmt::Display for ValidationFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}: expected {} +/- {}, got {} (diff: {})",
            self.metric,
            self.expected,
            self.tolerance,
            self.actual,
            (self.expected - self.actual).abs()
        )
    }
}

/// Compute supported supplied fixed-bond diagnostics.
/// Missing economic context remains an error; no full vendor equivalence is implied.
pub struct YASCalculator<'a> {
    /// Government/benchmark curve for G-spread
    govt_curve: &'a ZeroCurve,
    /// Swap curve for the par asset swap spread (the spot curve when none)
    swap_curve: Option<&'a ZeroCurve>,
    /// Spot curve for Z-spread
    spot_curve: &'a ZeroCurve,
    /// Compounding frequency (default: 2 for semi-annual)
    frequency: u32,
}

impl std::fmt::Debug for YASCalculator<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("YASCalculator")
            .field("frequency", &self.frequency)
            .finish_non_exhaustive()
    }
}

impl<'a> YASCalculator<'a> {
    /// Creates a new YAS calculator with a single curve for all spread calculations.
    ///
    /// # Arguments
    ///
    /// * `curve` - The ZeroCurve to use for both G-spread and Z-spread calculations
    #[must_use]
    pub fn new(curve: &'a ZeroCurve) -> Self {
        Self {
            govt_curve: curve,
            swap_curve: None,
            spot_curve: curve,
            frequency: 2,
        }
    }

    /// Creates a calculator with separate government and spot curves.
    ///
    /// # Arguments
    ///
    /// * `govt_curve` - Government curve for G-spread interpolation
    /// * `spot_curve` - Spot curve for Z-spread calculation
    #[must_use]
    pub fn with_curves(govt_curve: &'a ZeroCurve, spot_curve: &'a ZeroCurve) -> Self {
        Self {
            govt_curve,
            swap_curve: None,
            spot_curve,
            frequency: 2,
        }
    }

    /// Sets the swap curve the par asset swap spread is over.
    #[must_use]
    pub fn with_swap_curve(mut self, swap_curve: &'a ZeroCurve) -> Self {
        self.swap_curve = Some(swap_curve);
        self
    }

    /// Sets the compounding frequency.
    #[must_use]
    pub fn with_frequency(mut self, frequency: u32) -> Self {
        self.frequency = frequency;
        self
    }

    /// Standard on-the-run Treasury tenors by currency.
    /// USD Treasury tenors
    const USD_TENORS: [(f64, &'static str); 10] = [
        (0.25, "3M"),
        (0.5, "6M"),
        (1.0, "1Y"),
        (2.0, "2Y"),
        (3.0, "3Y"),
        (5.0, "5Y"),
        (7.0, "7Y"),
        (10.0, "10Y"),
        (20.0, "20Y"),
        (30.0, "30Y"),
    ];

    /// EUR (German Bund) tenors
    const EUR_TENORS: [(f64, &'static str); 4] =
        [(2.0, "2Y"), (5.0, "5Y"), (10.0, "10Y"), (30.0, "30Y")];

    /// GBP (UK Gilt) tenors
    const GBP_TENORS: [(f64, &'static str); 5] = [
        (2.0, "2Y"),
        (5.0, "5Y"),
        (10.0, "10Y"),
        (30.0, "30Y"),
        (50.0, "50Y"),
    ];

    /// JPY (Japanese Government Bond) tenors
    const JPY_TENORS: [(f64, &'static str); 6] = [
        (2.0, "2Y"),
        (5.0, "5Y"),
        (10.0, "10Y"),
        (20.0, "20Y"),
        (30.0, "30Y"),
        (40.0, "40Y"),
    ];

    /// AUD (Australian Government Bond) tenors
    const AUD_TENORS: [(f64, &'static str); 4] =
        [(3.0, "3Y"), (5.0, "5Y"), (10.0, "10Y"), (30.0, "30Y")];

    /// CAD (Canadian Government Bond) tenors
    const CAD_TENORS: [(f64, &'static str); 5] = [
        (2.0, "2Y"),
        (5.0, "5Y"),
        (10.0, "10Y"),
        (20.0, "20Y"),
        (30.0, "30Y"),
    ];

    /// Finds the nearest standard on-the-run tenor for a given years to maturity.
    fn nearest_on_the_run_tenor(
        years_to_maturity: f64,
        currency: convex_core::Currency,
    ) -> (f64, &'static str) {
        let tenors: &[(f64, &'static str)] = match currency {
            convex_core::Currency::USD => &Self::USD_TENORS,
            convex_core::Currency::EUR => &Self::EUR_TENORS,
            convex_core::Currency::GBP => &Self::GBP_TENORS,
            convex_core::Currency::JPY => &Self::JPY_TENORS,
            convex_core::Currency::AUD | convex_core::Currency::NZD => &Self::AUD_TENORS,
            convex_core::Currency::CAD => &Self::CAD_TENORS,
            convex_core::Currency::CHF => &Self::EUR_TENORS,
            _ => &Self::USD_TENORS,
        };

        let mut best_tenor = tenors[0];
        let mut min_diff = (years_to_maturity - best_tenor.0).abs();

        for tenor in tenors {
            let diff = (years_to_maturity - tenor.0).abs();
            if diff < min_diff {
                min_diff = diff;
                best_tenor = *tenor;
            }
        }

        best_tenor
    }

    /// Performs a complete YAS analysis on a bond.
    ///
    /// # Arguments
    ///
    /// * `bond` - The fixed-coupon bond to analyze
    /// * `settlement` - Settlement date
    /// * `clean_price` - Clean price per 100 of original face (e.g., 110.503)
    ///
    /// # Returns
    ///
    /// Complete YAS result with yields, spreads, risk metrics, and settlement invoice
    ///
    /// # Errors
    ///
    /// Returns an error if any calculation fails.
    pub fn analyze(
        &self,
        bond: &dyn FixedCouponBond,
        settlement: NaiveDate,
        clean_price: Decimal,
    ) -> AnalyticsResult<YASResult> {
        let settlement_date: Date = settlement.into();
        let quote_frequency = match self.frequency {
            1 => Frequency::Annual,
            2 => Frequency::SemiAnnual,
            4 => Frequency::Quarterly,
            12 => Frequency::Monthly,
            _ => {
                return Err(AnalyticsError::InvalidInput(
                    "YAS quote frequency must be 1, 2, 4 or 12".into(),
                ));
            }
        };
        let maturity = bond
            .maturity()
            .ok_or_else(|| AnalyticsError::InvalidInput("bond has no maturity".into()))?;
        if settlement_date < bond.issue_date() || settlement_date >= maturity {
            return Err(AnalyticsError::InvalidSettlement {
                settlement: settlement_date.to_string(),
                maturity: maturity.to_string(),
            });
        }

        let cash_flows = bond.try_cash_flows(settlement_date)?;
        let last_payment_date = cash_flows
            .last()
            .ok_or_else(|| AnalyticsError::InvalidInput("bond has no cash flows".into()))?
            .date;

        let accrued_decimal = bond.try_accrued_interest(settlement_date)?;
        let dirty_price = clean_price
            .checked_add(accrued_decimal)
            .ok_or_else(|| AnalyticsError::InvalidInput("dirty price overflow".into()))?;
        let dirty_price_f64 = dirty_price
            .to_string()
            .parse::<f64>()
            .map_err(|_| AnalyticsError::InvalidInput("invalid dirty price".to_string()))?;

        let ytm_f64 =
            functions::yield_to_maturity(bond, settlement_date, clean_price, quote_frequency)?
                .yield_value;
        let ytm = checked_decimal(ytm_f64)?
            .checked_mul(Decimal::ONE_HUNDRED)
            .ok_or_else(|| AnalyticsError::InvalidInput("YTM percent overflow".into()))?;

        // Per 100 of original face, as the price is.
        let unpaid_face = bond
            .unpaid_principal(settlement_date)
            .checked_mul(Decimal::ONE_HUNDRED)
            .and_then(|face| face.checked_div(bond.face_value()))
            .ok_or_else(|| AnalyticsError::InvalidInput("unpaid face overflow".into()))?;
        let annual_coupon = bond
            .coupon_rate()
            .checked_mul(unpaid_face)
            .ok_or_else(|| AnalyticsError::InvalidInput("annual coupon overflow".into()))?;
        let current = current_yield_from_amount(annual_coupon, clean_price)?;
        let average_life = bond
            .average_life(settlement_date)
            .map_err(|error| AnalyticsError::BondError(error.to_string()))?;
        let simple = simple_yield(
            annual_coupon,
            clean_price,
            unpaid_face,
            average_life.years(),
        )?;

        let benchmark_rate_f64 = self
            .govt_curve
            .zero_rate(last_payment_date, convex_curves::Compounding::SemiAnnual)
            .map_err(|e| AnalyticsError::CurveError(format!("benchmark rate: {e}")))?;
        let benchmark_rate = Decimal::from_f64_retain(benchmark_rate_f64).unwrap_or(Decimal::ZERO);
        let benchmark_pct = benchmark_rate * Decimal::ONE_HUNDRED;
        let g_spread_bps = (ytm - benchmark_pct) * Decimal::ONE_HUNDRED;
        let g_spread_value = Spread::new(g_spread_bps, SpreadType::GSpread);

        let years_to_mat_f64 = settlement_date.days_between(&last_payment_date) as f64 / 365.25;
        let bond_currency = bond.currency();
        let (benchmark_tenor_years, benchmark_tenor_label) =
            Self::nearest_on_the_run_tenor(years_to_mat_f64, bond_currency);
        let benchmark_days = (benchmark_tenor_years * 365.25) as i64;
        let benchmark_date = settlement_date.add_days(benchmark_days);
        let benchmark_tenor_rate = self
            .govt_curve
            .zero_rate(benchmark_date, convex_curves::Compounding::SemiAnnual)
            .map(|r| Decimal::from_f64_retain(r).unwrap_or(Decimal::ZERO))
            .unwrap_or(benchmark_rate);
        let benchmark_tenor_pct = benchmark_tenor_rate * Decimal::ONE_HUNDRED;
        let benchmark_spread_bps = (ytm - benchmark_tenor_pct) * Decimal::ONE_HUNDRED;
        let benchmark_spread_value = Spread::new(benchmark_spread_bps, SpreadType::GSpread);

        let z_spread_value = ZSpreadCalculator::new(self.spot_curve).calculate(
            bond,
            dirty_price,
            settlement_date,
        )?;

        let asw_spread_value = ParParAssetSwap::new(self.swap_curve.unwrap_or(self.spot_curve))
            .calculate(
                bond,
                Price::new(clean_price, bond_currency),
                settlement_date,
            )
            .ok();

        let macaulay = checked_decimal(functions::macaulay_duration(
            bond,
            settlement_date,
            ytm_f64,
            quote_frequency,
        )?)?;
        let modified = checked_decimal(functions::modified_duration(
            bond,
            settlement_date,
            ytm_f64,
            quote_frequency,
        )?)?;
        let convexity = checked_decimal(functions::convexity(
            bond,
            settlement_date,
            ytm_f64,
            quote_frequency,
        )?)?;
        let dv01_per_100 = checked_decimal(functions::dv01(
            bond,
            settlement_date,
            ytm_f64,
            dirty_price_f64,
            quote_frequency,
        )?)?;
        let dv01 = calculate_proceeds(bond.face_value(), dv01_per_100, Decimal::ZERO)
            .map_err(|error| AnalyticsError::CalculationFailed(error.to_string()))?;
        let risk = BondRiskMetrics {
            macaulay_duration: Duration::new(macaulay),
            modified_duration: Duration::new(modified),
            convexity: Convexity::new(convexity),
            dv01_per_100: DV01::new(dv01_per_100),
            dv01: DV01::new(dv01),
        };

        let face_value = bond.face_value();
        let accrued_days = self.calculate_accrued_days(&cash_flows, settlement_date);

        let invoice = SettlementInvoice::builder()
            .settlement_date(settlement)
            .clean_price(clean_price)
            .accrued_interest(accrued_decimal)
            .accrued_days(accrued_days)
            .face_value(face_value)
            .build()
            .map_err(|e| AnalyticsError::InvalidInput(e.to_string()))?;

        Ok(YASResult {
            ytm,
            current_yield: current,
            simple_yield: simple,
            g_spread: g_spread_value,
            benchmark_spread: benchmark_spread_value,
            benchmark_tenor: benchmark_tenor_label.to_string(),
            z_spread: z_spread_value,
            asw_spread: asw_spread_value,
            oas: None,
            risk,
            invoice,
        })
    }

    /// Calculates accrued days from last coupon. A sink may be paid before the next coupon, and
    /// accrues nothing.
    fn calculate_accrued_days(&self, cash_flows: &[BondCashFlow], settlement: Date) -> i32 {
        cash_flows
            .iter()
            .find_map(|flow| flow.accrual_start)
            .map_or(0, |start| start.days_between(&settlement) as i32)
    }
}

fn checked_decimal(value: f64) -> AnalyticsResult<Decimal> {
    let decimal = Decimal::from_f64_retain(value).ok_or_else(|| {
        AnalyticsError::CalculationFailed("unrepresentable YAS yield/risk measure".into())
    })?;
    if value != 0.0 && decimal.is_zero() {
        return Err(AnalyticsError::CalculationFailed(
            "YAS yield/risk measure underflow".into(),
        ));
    }
    Ok(decimal)
}

/// Batch YAS Calculator for parallel processing of multiple bonds.
#[cfg(feature = "parallel")]
pub struct BatchYASCalculator<'a> {
    calculator: YASCalculator<'a>,
}

#[cfg(feature = "parallel")]
impl<'a> BatchYASCalculator<'a> {
    /// Creates a new batch calculator.
    #[must_use]
    pub fn new(curve: &'a ZeroCurve) -> Self {
        Self {
            calculator: YASCalculator::new(curve),
        }
    }

    /// Creates a batch calculator with separate curves.
    #[must_use]
    pub fn with_curves(govt_curve: &'a ZeroCurve, spot_curve: &'a ZeroCurve) -> Self {
        Self {
            calculator: YASCalculator::with_curves(govt_curve, spot_curve),
        }
    }

    /// Analyzes a batch of bonds in parallel.
    pub fn analyze_batch(
        &self,
        bonds: &[Arc<dyn FixedCouponBond + Send + Sync>],
        settlement: NaiveDate,
        prices: &[Decimal],
    ) -> Vec<AnalyticsResult<YASResult>> {
        use rayon::prelude::*;

        bonds
            .par_iter()
            .zip(prices.par_iter())
            .map(|(bond, price)| self.calculator.analyze(bond.as_ref(), settlement, *price))
            .collect()
    }
}

/// Batch YAS Calculator (non-parallel fallback).
#[cfg(not(feature = "parallel"))]
pub struct BatchYASCalculator<'a> {
    calculator: YASCalculator<'a>,
}

#[cfg(not(feature = "parallel"))]
impl<'a> BatchYASCalculator<'a> {
    /// Creates a new batch calculator.
    #[must_use]
    pub fn new(curve: &'a ZeroCurve) -> Self {
        Self {
            calculator: YASCalculator::new(curve),
        }
    }

    /// Creates a batch calculator with separate curves.
    #[must_use]
    pub fn with_curves(govt_curve: &'a ZeroCurve, spot_curve: &'a ZeroCurve) -> Self {
        Self {
            calculator: YASCalculator::with_curves(govt_curve, spot_curve),
        }
    }

    /// Analyzes a batch of bonds sequentially.
    pub fn analyze_batch(
        &self,
        bonds: &[Arc<dyn FixedCouponBond + Send + Sync>],
        settlement: NaiveDate,
        prices: &[Decimal],
    ) -> Vec<AnalyticsResult<YASResult>> {
        bonds
            .iter()
            .zip(prices.iter())
            .map(|(bond, price)| self.calculator.analyze(bond.as_ref(), settlement, *price))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use convex_bonds::traits::Bond;
    use convex_curves::curves::{DiscountCurveBuilder, ZeroCurveBuilder};
    use convex_curves::InterpolationMethod;
    use rust_decimal_macros::dec;

    fn date(y: i32, m: u32, d: u32) -> convex_core::types::Date {
        convex_core::types::Date::from_ymd(y, m, d).unwrap()
    }

    fn create_test_curve() -> ZeroCurve {
        ZeroCurveBuilder::new()
            .reference_date(date(2020, 4, 29))
            .add_rate(date(2020, 7, 29), dec!(0.005))
            .add_rate(date(2020, 10, 29), dec!(0.006))
            .add_rate(date(2021, 4, 29), dec!(0.008))
            .add_rate(date(2022, 4, 29), dec!(0.012))
            .add_rate(date(2023, 4, 29), dec!(0.015))
            .add_rate(date(2025, 4, 29), dec!(0.020))
            .add_rate(date(2030, 4, 29), dec!(0.025))
            .interpolation(InterpolationMethod::Linear)
            .build()
            .unwrap()
    }

    fn create_test_bond() -> convex_bonds::FixedRateBond {
        use convex_core::daycounts::DayCountConvention;
        use convex_core::types::Frequency;

        convex_bonds::FixedRateBond::builder()
            .cusip_unchecked("097023AH7")
            .face_value(dec!(100))
            .coupon_rate(dec!(0.075))
            .maturity(date(2025, 6, 15))
            .issue_date(date(1995, 6, 15))
            .day_count(DayCountConvention::Thirty360US)
            .frequency(Frequency::SemiAnnual)
            .build()
            .unwrap()
    }

    #[test]
    fn test_yas_calculator_basic() {
        let curve = create_test_curve();
        let calculator = YASCalculator::new(&curve);

        let bond = create_test_bond();
        let settlement = NaiveDate::from_ymd_opt(2020, 4, 29).unwrap();

        let result = calculator.analyze(&bond, settlement, dec!(110.503));

        assert!(result.is_ok());
        let yas = result.unwrap();

        assert!(yas.ytm > Decimal::ZERO, "YTM should be positive");
        assert!(
            yas.g_spread.as_bps() != Decimal::ZERO,
            "G-spread should be calculated"
        );
        assert!(
            yas.modified_duration() > Decimal::ZERO,
            "Duration should be positive"
        );
    }

    #[test]
    fn test_yas_result_display() {
        let curve = create_test_curve();
        let calculator = YASCalculator::new(&curve);

        let bond = create_test_bond();
        let settlement = NaiveDate::from_ymd_opt(2020, 4, 29).unwrap();

        let result = calculator
            .analyze(&bond, settlement, dec!(110.503))
            .unwrap();

        let display = format!("{}", result);
        assert!(display.contains("YAS ANALYSIS"));
        assert!(display.contains("YIELDS"));
        assert!(display.contains("SPREADS"));
        assert!(display.contains("RISK METRICS"));
    }

    #[test]
    fn test_bloomberg_reference() {
        let reference = BloombergReference::boeing_2025();

        assert_eq!(reference.ytm, dec!(4.905895));
        assert_eq!(reference.g_spread_bps, dec!(448.5));
        assert_eq!(reference.z_spread_bps, dec!(444.7));
        assert_eq!(reference.modified_duration, dec!(4.209));
        assert_eq!(reference.convexity, dec!(0.219));
    }

    #[test]
    fn test_validation_failure_display() {
        let failure = ValidationFailure {
            metric: "YTM".to_string(),
            expected: dec!(4.905895),
            actual: dec!(4.906000),
            tolerance: dec!(0.0001),
        };

        let display = format!("{}", failure);
        assert!(display.contains("YTM"));
        assert!(display.contains("4.905895"));
    }

    #[test]
    fn test_yas_result_accessors() {
        let curve = create_test_curve();
        let calculator = YASCalculator::new(&curve);

        let bond = create_test_bond();
        let settlement = NaiveDate::from_ymd_opt(2020, 4, 29).unwrap();

        let result = calculator
            .analyze(&bond, settlement, dec!(110.503))
            .unwrap();

        assert_eq!(
            result.modified_duration(),
            result.risk.modified_duration.years()
        );
        assert_eq!(result.convexity(), result.risk.convexity.value());
        assert_eq!(result.dv01(), result.risk.dv01_per_100.value());
    }

    #[test]
    fn test_with_frequency() {
        let curve = create_test_curve();
        let calculator = YASCalculator::new(&curve).with_frequency(4);

        let bond = create_test_bond();
        let settlement = NaiveDate::from_ymd_opt(2020, 4, 29).unwrap();

        let result = calculator.analyze(&bond, settlement, dec!(110.503));
        assert!(result.is_ok());
    }

    #[test]
    fn test_invoice_calculation() {
        let curve = create_test_curve();
        let calculator = YASCalculator::new(&curve);

        let bond = create_test_bond();
        let settlement = NaiveDate::from_ymd_opt(2020, 4, 29).unwrap();

        let result = calculator
            .analyze(&bond, settlement, dec!(110.503))
            .unwrap();

        assert_eq!(result.invoice.clean_price, dec!(110.503));
        assert!(result.invoice.accrued_interest >= Decimal::ZERO);
        assert!(result.invoice.dirty_price > result.invoice.clean_price);
    }

    #[test]
    fn the_asset_swap_spread_is_the_par_one_over_the_swap_curve() {
        let spot = create_test_curve();
        let swap = DiscountCurveBuilder::new(spot.reference_date())
            .add_pillar(0.0, 1.0)
            .add_pillar(10.0, (-0.02f64 * 10.0).exp())
            .build()
            .unwrap();
        let bond = create_test_bond();
        let settlement = NaiveDate::from_ymd_opt(2020, 4, 29).unwrap();
        let par = |curve| {
            ParParAssetSwap::new(curve)
                .calculate(
                    &bond,
                    Price::new(dec!(110.503), bond.currency()),
                    settlement.into(),
                )
                .unwrap()
        };
        let asw = |calculator: YASCalculator<'_>| {
            calculator
                .analyze(&bond, settlement, dec!(110.503))
                .unwrap()
                .asw_spread
                .unwrap()
        };
        assert_eq!(asw(YASCalculator::new(&spot)), par(&spot));
        assert_eq!(
            asw(YASCalculator::new(&spot).with_swap_curve(&swap)),
            par(&swap)
        );
        // A 7.5% coupon at a premium is paid away in the swap, as the Z-spread shows.
        let result = YASCalculator::new(&spot)
            .analyze(&bond, settlement, dec!(110.503))
            .unwrap();
        let z_spread = result.z_spread.as_bps();
        let gap = par(&spot).as_bps() - z_spread;
        assert!(gap.abs() < z_spread / dec!(10), "{gap} from {z_spread}");
    }
}
