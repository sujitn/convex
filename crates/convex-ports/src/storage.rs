//! Storage traits for persistence.
//!
//! These traits define interfaces for storage backends:
//! Bond transactions use [`crate::reference_repository::ReferenceRepository`].
//! - [`CurveStore`]: Curve config and snapshot storage
//! - [`ConfigStore`]: Pricing configuration storage
//! - [`crate::configuration::ConfigurationRepository`]: Audited staged settings and scoped overrides
//! - [`AuditStore`]: Audit log storage
//! - [`MarketDataSetStore`]: Frozen market data sets' values
//!
//! Storage implementations are EXTENSIONS (e.g., redb, PostgreSQL, Redis).

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::error::TraitError;
use crate::market_data_set::MarketDataSetImage;
use crate::reference_data::BondReferenceData;
use crate::reference_master::ReferencePin;
use convex_core::calendars::BusinessDayConvention;
use convex_core::contracts::ReferenceDataId;
use convex_core::contracts::SnapshotId;
use convex_core::ids::*;

// =============================================================================
// PAGINATION
// =============================================================================

/// Pagination parameters.
#[derive(Debug, Clone, Default)]
pub struct Pagination {
    /// Number of items to skip
    pub offset: usize,
    /// Maximum items to return
    pub limit: usize,
}

impl Pagination {
    /// Create new pagination.
    pub fn new(offset: usize, limit: usize) -> Self {
        Self { offset, limit }
    }

    /// Validate the local query bound. A zero limit requests only the filtered total.
    pub fn validate(&self) -> Result<(), TraitError> {
        if self.limit > 1000 {
            return Err(TraitError::InvalidInput("page limit exceeds 1000"));
        }
        Ok(())
    }
}

/// Paginated result.
#[derive(Debug, Clone)]
pub struct Page<T> {
    /// Items in this page
    pub items: Vec<T>,
    /// Total number of items (across all pages)
    pub total: u64,
    /// Current offset
    pub offset: usize,
    /// Page size limit
    pub limit: usize,
}

impl<T> Page<T> {
    /// Check if there are more pages.
    pub fn has_more(&self) -> bool {
        (self.offset as u64).saturating_add(self.items.len() as u64) < self.total
    }
}

// =============================================================================
// PRICING SPEC TYPES
// =============================================================================

/// Which side of a market quote to use.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum QuoteSide {
    /// Bid price/yield (conservative for selling)
    Bid,
    /// Mid price/yield (standard mark-to-market)
    #[default]
    Mid,
    /// Ask price/yield (conservative for buying)
    Ask,
}

/// Reference for benchmark-based pricing.
///
/// Note: Curves don't have bid/ask internally - use curve ID convention
/// (e.g., "USD_GOVT_BID", "USD_GOVT_MID") to reference specific side.
/// Only `SpecificBond` has `side` since bond quotes have bid/ask.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum BenchmarkReference {
    /// Interpolated yield from government curve at bond's maturity.
    GovernmentCurve {
        /// Curve identifier.
        curve: CurveId,
    },

    /// Specific on-the-run tenor (e.g., 10Y OTR Treasury).
    OnTheRun {
        /// Curve identifier.
        curve: CurveId,
        /// Tenor for OTR lookup.
        tenor: Tenor,
    },

    /// Specific benchmark bond by identifier.
    SpecificBond {
        /// Security identifier.
        security_id: InstrumentId,
        /// Quote side to use.
        side: QuoteSide,
    },

    /// Interpolated swap rate from swap curve.
    SwapCurve {
        /// Curve identifier.
        curve: CurveId,
    },

    /// Explicit yield value (manual override).
    ExplicitYield {
        /// Yield as a percentage.
        yield_pct: f64,
    },
}

/// Specification for how to derive a bond's price.
///
/// This is the core configuration that determines the pricing methodology.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum PricingSpec {
    /// Use direct market quote.
    MarketQuote {
        /// Which side of the quote to use.
        side: QuoteSide,
    },

    /// Benchmark yield + spread → Price.
    /// Industry terms: "Matrix pricing", "Spread off benchmark".
    BenchmarkSpread {
        /// Reference benchmark for yield.
        benchmark: BenchmarkReference,
        /// Spread over benchmark in basis points.
        spread_bps: f64,
    },

    /// FRN: Reference rate + Discount Margin → Price.
    DiscountMargin {
        /// Reference rate curve.
        reference_curve: CurveId,
        /// Quoted margin in basis points.
        quoted_margin_bps: f64,
        /// Discount margin in basis points.
        discount_margin_bps: f64,
    },

    /// Z-spread over discount curve → Price.
    ZSpread {
        /// Discount curve for Z-spread calculation.
        discount_curve: CurveId,
        /// Z-spread in basis points.
        z_spread_bps: f64,
    },

    /// OAS for callable bonds → Price.
    OptionAdjusted {
        /// Discount curve for OAS calculation.
        discount_curve: CurveId,
        /// Volatility surface for option pricing.
        vol_surface: VolSurfaceId,
        /// OAS in basis points.
        oas_bps: f64,
        /// Mean reversion parameter for rate model.
        mean_reversion: Option<f64>,
        /// Number of tree steps for lattice model.
        tree_steps: Option<u32>,
    },

    /// Real yield for inflation-linked bonds (TIPS) → Price.
    RealYield {
        /// Real yield as a percentage.
        real_yield_pct: f64,
        /// Inflation curve for projections.
        inflation_curve: CurveId,
        /// Index ratio for accrual.
        index_ratio: rust_decimal::Decimal,
    },

    /// Auto-derive from market (system chooses based on available data).
    #[default]
    Auto,
}

/// Bid-ask spread configuration for model-priced bonds.
///
/// When pricing from a model (BenchmarkSpread, ZSpread, etc.),
/// this config determines how to generate bid/ask from the mid price.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BidAskSpreadConfig {
    /// Half-spread in basis points.
    /// bid = mid * (1 - half_spread/10000), ask = mid * (1 + half_spread/10000)
    pub half_spread_bps: f64,

    /// Asymmetric bid spread (overrides half_spread for bid side).
    pub bid_spread_bps: Option<f64>,

    /// Asymmetric ask spread (overrides half_spread for ask side).
    pub ask_spread_bps: Option<f64>,

    /// If true, use market bid-ask when available, fall back to config.
    pub prefer_market_spread: bool,
}

impl BidAskSpreadConfig {
    /// Create symmetric spread config.
    pub fn symmetric(half_spread_bps: f64) -> Self {
        Self {
            half_spread_bps,
            bid_spread_bps: None,
            ask_spread_bps: None,
            prefer_market_spread: true,
        }
    }

    /// Create asymmetric spread config.
    pub fn asymmetric(bid_spread_bps: f64, ask_spread_bps: f64) -> Self {
        Self {
            half_spread_bps: 0.0,
            bid_spread_bps: Some(bid_spread_bps),
            ask_spread_bps: Some(ask_spread_bps),
            prefer_market_spread: true,
        }
    }

    /// Get effective bid spread in bps.
    pub fn effective_bid_spread_bps(&self) -> f64 {
        self.bid_spread_bps.unwrap_or(self.half_spread_bps)
    }

    /// Get effective ask spread in bps.
    pub fn effective_ask_spread_bps(&self) -> f64 {
        self.ask_spread_bps.unwrap_or(self.half_spread_bps)
    }
}

/// Curves available for analytics calculations (spread calculations, etc.).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AnalyticsCurves {
    /// Discount curve for Z-spread calculation.
    pub discount_curve: CurveId,

    /// Government curve for G-spread calculation.
    pub government_curve: Option<CurveId>,

    /// Swap curve for I-spread / ASW calculation.
    pub swap_curve: Option<CurveId>,

    /// FRN reference rate curve (if different from discount).
    pub frn_reference_curve: Option<CurveId>,
}

impl Default for AnalyticsCurves {
    fn default() -> Self {
        Self {
            discount_curve: CurveId::new("USD_OIS"),
            government_curve: Some(CurveId::new("USD_GOVT")),
            swap_curve: Some(CurveId::new("USD_SWAP")),
            frn_reference_curve: None,
        }
    }
}

impl AnalyticsCurves {
    /// Create for USD.
    pub fn usd() -> Self {
        Self::default()
    }

    /// Create for EUR.
    pub fn eur() -> Self {
        Self {
            discount_curve: CurveId::new("EUR_ESTR"),
            government_curve: Some(CurveId::new("EUR_GOVT")),
            swap_curve: Some(CurveId::new("EUR_SWAP")),
            frn_reference_curve: None,
        }
    }

    /// Create for GBP.
    pub fn gbp() -> Self {
        Self {
            discount_curve: CurveId::new("GBP_SONIA"),
            government_curve: Some(CurveId::new("GBP_GILT")),
            swap_curve: Some(CurveId::new("GBP_SWAP")),
            frn_reference_curve: None,
        }
    }
}

// =============================================================================
// BOND STORE
// =============================================================================

/// Bond filter for storage queries and config matching.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BondFilter {
    // === Per-bond identifiers (highest priority) ===
    /// Match specific ISIN.
    pub isin: Option<String>,

    /// Match specific CUSIP.
    pub cusip: Option<String>,

    /// Match specific internal instrument ID.
    pub instrument_id: Option<InstrumentId>,

    // === Issuer/sector filters ===
    /// Issuer ID filter.
    pub issuer_id: Option<String>,

    /// Sector filter (e.g., "Financials", "Technology").
    pub sector: Option<String>,

    /// Country filter (ISO 3166-1 alpha-2).
    pub country: Option<String>,

    // === Bond characteristics ===
    /// Currency filter.
    pub currency: Option<convex_core::Currency>,

    /// Bond type filter.
    pub bond_type: Option<crate::reference_data::BondType>,

    /// Issuer type filter.
    pub issuer_type: Option<crate::reference_data::IssuerType>,

    /// Floating-rate classification filter.
    pub is_floating: Option<bool>,

    /// Inflation-linked classification filter.
    pub is_inflation_linked: Option<bool>,

    /// Is callable filter.
    pub is_callable: Option<bool>,

    // === Maturity filters ===
    /// Maturity from (inclusive).
    pub maturity_from: Option<convex_core::Date>,

    /// Maturity to (inclusive).
    pub maturity_to: Option<convex_core::Date>,

    // === Text search ===
    /// Text search (matches against name, ticker, etc.).
    pub text_search: Option<String>,
}

impl BondFilter {
    /// Create filter for a specific ISIN.
    pub fn by_isin(isin: impl Into<String>) -> Self {
        Self {
            isin: Some(isin.into()),
            ..Default::default()
        }
    }

    /// Create filter for a specific CUSIP.
    pub fn by_cusip(cusip: impl Into<String>) -> Self {
        Self {
            cusip: Some(cusip.into()),
            ..Default::default()
        }
    }

    /// Create filter for a specific instrument ID.
    pub fn by_instrument_id(id: InstrumentId) -> Self {
        Self {
            instrument_id: Some(id),
            ..Default::default()
        }
    }

    /// Create filter for currency.
    pub fn by_currency(currency: convex_core::Currency) -> Self {
        Self {
            currency: Some(currency),
            ..Default::default()
        }
    }

    /// Create filter for issuer type.
    pub fn by_issuer_type(issuer_type: crate::reference_data::IssuerType) -> Self {
        Self {
            issuer_type: Some(issuer_type),
            ..Default::default()
        }
    }

    /// Check if this filter matches a bond.
    pub fn matches(&self, bond: &BondReferenceData) -> bool {
        // ISIN match (exact)
        if let Some(ref isin) = self.isin {
            if bond.isin.as_ref() != Some(isin) {
                return false;
            }
        }

        // CUSIP match (exact)
        if let Some(ref cusip) = self.cusip {
            if bond.cusip.as_ref() != Some(cusip) {
                return false;
            }
        }

        // Instrument ID match
        if let Some(ref id) = self.instrument_id {
            if &bond.instrument_id != id {
                return false;
            }
        }

        // Currency match
        if let Some(currency) = self.currency {
            if bond.currency != currency {
                return false;
            }
        }

        // Issuer type match
        if let Some(issuer_type) = self.issuer_type {
            if bond.issuer_type != issuer_type {
                return false;
            }
        }

        // Bond type match
        if let Some(bond_type) = self.bond_type {
            if bond.bond_type != bond_type {
                return false;
            }
        }

        // Is callable match
        if let Some(is_callable) = self.is_callable {
            if bond.is_callable != is_callable {
                return false;
            }
        }

        if self
            .issuer_id
            .as_ref()
            .is_some_and(|id| id != &bond.issuer_id)
            || self.is_floating.is_some_and(|value| {
                value != (bond.bond_type == crate::reference_data::BondType::FloatingRate)
            })
            || self.is_inflation_linked.is_some_and(|value| {
                value != (bond.bond_type == crate::reference_data::BondType::InflationLinked)
            })
        {
            return false;
        }
        if let Some(query) = &self.text_search {
            let query = query.to_lowercase();
            if ![
                Some(bond.description.as_str()),
                Some(bond.issuer_name.as_str()),
                Some(bond.instrument_id.as_str()),
                bond.isin.as_deref(),
                bond.cusip.as_deref(),
            ]
            .into_iter()
            .flatten()
            .any(|value| value.to_lowercase().contains(&query))
            {
                return false;
            }
        }

        // Sector match
        if let Some(ref sector) = self.sector {
            if &bond.sector != sector {
                return false;
            }
        }

        // Country match
        if let Some(ref country) = self.country {
            if &bond.country_of_risk != country {
                return false;
            }
        }

        // Maturity range match: a perpetual matures after every date.
        if let Some(from) = self.maturity_from {
            if bond.maturity_date.is_some_and(|maturity| maturity < from) {
                return false;
            }
        }
        if let Some(to) = self.maturity_to {
            if bond.maturity_date.is_none_or(|maturity| maturity > to) {
                return false;
            }
        }

        true
    }

    /// Validate bounded query fields without silently dropping a supplied constraint.
    pub fn validate(&self) -> Result<(), &'static str> {
        if [
            &self.isin,
            &self.cusip,
            &self.issuer_id,
            &self.sector,
            &self.country,
            &self.text_search,
        ]
        .into_iter()
        .flatten()
        .any(|value| value.len() > 1024 || value.chars().any(char::is_control))
        {
            return Err("invalid or oversized reference filter");
        }
        if self
            .maturity_from
            .zip(self.maturity_to)
            .is_some_and(|(a, b)| a > b)
        {
            return Err("inverted maturity range");
        }
        Ok(())
    }

    /// Calculate specificity score (higher = more specific).
    /// Used to determine config priority.
    pub fn specificity(&self) -> u32 {
        let mut score = 0;

        // Per-bond identifiers (highest priority)
        if self.isin.is_some() {
            score += 1000;
        }
        if self.cusip.is_some() {
            score += 1000;
        }
        if self.instrument_id.is_some() {
            score += 1000;
        }

        // Issuer-level
        if self.issuer_id.is_some() {
            score += 100;
        }

        // Sector/country
        if self.sector.is_some() {
            score += 50;
        }
        if self.country.is_some() {
            score += 30;
        }

        // Bond characteristics
        if self.bond_type.is_some() {
            score += 20;
        }
        if self.issuer_type.is_some() {
            score += 20;
        }
        if self.is_callable.is_some() {
            score += 10;
        }
        if self.is_floating.is_some() {
            score += 10;
        }
        if self.is_inflation_linked.is_some() {
            score += 10;
        }

        // Currency
        if self.currency.is_some() {
            score += 10;
        }

        // Maturity range
        if self.maturity_from.is_some() {
            score += 5;
        }
        if self.maturity_to.is_some() {
            score += 5;
        }
        if self.text_search.is_some() {
            score += 5;
        }

        score
    }
}

// =============================================================================
// CURVE STORE
// =============================================================================

/// Bound on `CurveStore::recipe_heads` results, the curve listing page size.
pub const MAX_CURVE_LISTING: usize = 256;

/// Latest stored revision of one curve, for bounded management listings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CurveRecipeHead {
    /// Curve identity.
    pub curve_id: CurveId,
    /// Highest stored record revision.
    pub version: convex_core::contracts::Version,
    /// Recording time of that revision.
    pub recorded_at: convex_core::contracts::UtcTimestamp,
}

/// The single durable curve owner: immutable, versioned native curve recipes.
#[async_trait]
pub trait CurveStore: Send + Sync {
    /// Save one immutable complete native curve recipe. Same revision/different content
    /// conflicts. A new revision recorded before the curve's next lower stored version,
    /// or after its next higher one, conflicts too; equal times are allowed. The
    /// check is only against those two neighbours and does not re-check stored history,
    /// so recording times never decrease with version only in a history written wholly
    /// under this rule. An identical retry succeeds.
    async fn save_recipe(
        &self,
        _recipe: &crate::snapshot::SnapshotCurveRecipe,
    ) -> Result<(), TraitError> {
        Err(TraitError::Unsupported("complete curve recipe persistence"))
    }
    /// Retrieve this exact recipe revision, without a latest-version substitute.
    async fn get_recipe(
        &self,
        _id: &CurveId,
        _version: convex_core::contracts::Version,
    ) -> Result<Option<crate::snapshot::SnapshotCurveRecipe>, TraitError> {
        Err(TraitError::Unsupported("complete curve recipe persistence"))
    }
    /// Highest revision recorded at or before `known_at`. The caller supplies the
    /// cutoff and reports the returned version; there is no implicit latest.
    async fn recipe_at(
        &self,
        _id: &CurveId,
        _known_at: convex_core::contracts::UtcTimestamp,
    ) -> Result<Option<crate::snapshot::SnapshotCurveRecipe>, TraitError> {
        Err(TraitError::Unsupported("complete curve recipe persistence"))
    }
    /// Up to `limit` (at most [`MAX_CURVE_LISTING`]) curve heads in identity order,
    /// starting after `after` when given.
    async fn recipe_heads(
        &self,
        _after: Option<&CurveId>,
        _limit: usize,
    ) -> Result<Vec<CurveRecipeHead>, TraitError> {
        Err(TraitError::Unsupported("complete curve recipe persistence"))
    }
}

// =============================================================================
// CONFIG STORE
// =============================================================================

/// Bond pricing configuration.
///
/// Defines how to price bonds matching a specific filter.
/// Multiple configs can exist; the most specific filter wins (based on `specificity()`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BondPricingConfig {
    /// Config identifier
    pub config_id: String,
    /// Human-readable description
    pub description: String,
    /// Which bonds this config applies to
    pub applies_to: BondFilter,
    /// How to derive the price
    pub pricing_spec: PricingSpec,
    /// Bid/ask spread config for model-priced bonds
    pub bid_ask_spread: Option<BidAskSpreadConfig>,
    /// Curves for analytics calculations (spreads, duration, etc.)
    pub analytics_curves: AnalyticsCurves,
    /// Explicit HW1F assumption for callables; without it callables are refused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub option_model: Option<OptionModelAssumption>,
    /// The dated swap a fixed bullet's yield-yield asset swap spread is taken against,
    /// priced on the discount and swap curves; without it the spread is not published and a
    /// bond quoted by it is refused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dated_swap: Option<DatedSwapConfig>,
    /// The cross-currency basis swap a fixed bullet's cross-currency yield-yield asset swap
    /// spread adds to its yield-yield spread, so it needs a `dated_swap`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cross_currency_basis: Option<CrossCurrencyBasisConfig>,
    /// Explicit priority (higher wins); if None, uses filter specificity
    pub priority: Option<i32>,
    /// Is this config active
    pub active: bool,
    /// Positive immutable version. Save accepts current + 1, or an identical retained retry.
    pub version: u64,
    /// Created timestamp
    pub created_at: i64,
    /// Last updated timestamp
    pub updated_at: i64,
}

/// A labelled, constant one-factor Hull-White assumption, never a calibration result.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OptionModelAssumption {
    /// Mean reversion per year, in [0, 10].
    pub mean_reversion: f64,
    /// Short-rate volatility per square-root year, in [0, 1].
    pub volatility: f64,
    /// Why these parameters were chosen; retained in every callable result's model.
    pub reason: String,
}

/// A dated swap from a bond's settlement to its maturity, on a rates convention: what a
/// yield-yield asset swap spread is taken against. Its legs, dates, calendars and payment
/// lag are the convention's; its notional, rounding and negative coupons are fixed so its
/// par rate exists, and its fixings are read as a floating rate note's are.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DatedSwapConfig {
    /// The rates convention, read at the cutoff: two legs, one fixed and one floating on a
    /// rate index in the configuration's currency, which its swap curve projects.
    pub convention_id: ReferenceDataId,
    /// The collateral agreement the swap is under. No master holds agreements, so it is
    /// recorded, not checked.
    pub collateral_agreement: ReferencePin,
    /// For a term index, how it resets; none for an overnight index.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub term_resets: Option<DatedSwapResets>,
}

/// How a dated swap's term index resets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DatedSwapResets {
    /// The index's tenor, in months: 1 to 12.
    pub tenor_months: u32,
    /// Over which period each fixing's rate runs.
    pub rate_period: TermRatePeriod,
    /// Reset date adjustment.
    pub reset_adjustment: BusinessDayConvention,
    /// Fixing date adjustment, after the index's fixing offset.
    pub fixing_adjustment: BusinessDayConvention,
    /// The index tenor's end-of-month rule; false over a reset interval.
    pub index_end_of_month: bool,
    /// The index tenor's end adjustment; unadjusted over a reset interval.
    pub index_end_adjustment: BusinessDayConvention,
}

/// Over which period a term fixing's rate runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TermRatePeriod {
    /// The period it resets for, stub included.
    ResetInterval,
    /// The index's full tenor from the period's start, stub included.
    IndexTenor,
}

/// A cross-currency basis swap from a bond's settlement to its maturity, on a rates
/// convention: what brings a yield-yield asset swap spread into another currency, the
/// funding currency. One leg pays the dated swap's index in the bonds' currency, projected
/// on the configuration's swap curve, and the other an index in the funding currency. Each
/// leg's cash is discounted under one collateral currency, one of the two.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CrossCurrencyBasisConfig {
    /// The rates convention, read at the cutoff: two legs on one calendar, each floating on
    /// an overnight index. Its spot lag is not used.
    pub convention_id: ReferenceDataId,
    /// The collateral agreement the swap is under. No master holds agreements, so it is
    /// recorded, not checked.
    pub collateral_agreement: ReferencePin,
    /// Discounts the bonds' currency under the swap's collateral: usually the configuration's
    /// own discount curve when the collateral is in that currency.
    pub bond_discount_curve: CurveId,
    /// Discounts the funding currency under the swap's collateral.
    pub funding_discount_curve: CurveId,
    /// Projects the funding leg's index.
    pub funding_projection_curve: CurveId,
}

impl DatedSwapConfig {
    fn validate(&self) -> Result<(), TraitError> {
        let Some(resets) = &self.term_resets else {
            return Ok(());
        };
        if !(1..=12).contains(&resets.tenor_months) {
            return Err(TraitError::InvalidInput(
                "a dated swap's term index has a tenor of 1 to 12 months",
            ));
        }
        if resets.rate_period == TermRatePeriod::ResetInterval
            && (resets.index_end_of_month
                || resets.index_end_adjustment != BusinessDayConvention::Unadjusted)
        {
            return Err(TraitError::InvalidInput(
                "a term index fixed over its reset interval has no index-tenor rules: end of month false and an unadjusted end",
            ));
        }
        Ok(())
    }
}

impl BondPricingConfig {
    /// Calculate effective priority (explicit priority or filter specificity).
    pub fn effective_priority(&self) -> i32 {
        self.priority
            .unwrap_or_else(|| self.applies_to.specificity() as i32)
    }

    /// Every curve the configuration values bonds on, each once: its analytics curves, the
    /// discount curve first, then its cross-currency basis's.
    pub fn curve_ids(&self) -> Vec<&CurveId> {
        let analytics = &self.analytics_curves;
        let basis = self.cross_currency_basis.iter().flat_map(|basis| {
            [
                &basis.bond_discount_curve,
                &basis.funding_discount_curve,
                &basis.funding_projection_curve,
            ]
        });
        let mut curve_ids = Vec::new();
        for id in std::iter::once(&analytics.discount_curve)
            .chain(&analytics.government_curve)
            .chain(&analytics.swap_curve)
            .chain(&analytics.frn_reference_curve)
            .chain(basis)
        {
            if !curve_ids.contains(&id) {
                curve_ids.push(id);
            }
        }
        curve_ids
    }
}

/// Config version info.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConfigVersion {
    /// Version number
    pub version: u64,
    /// Timestamp
    pub timestamp: i64,
    /// Changed by
    pub changed_by: Option<String>,
    /// Change description
    pub change_description: Option<String>,
}

/// Pricing configuration storage.
#[async_trait]
pub trait ConfigStore: Send + Sync {
    /// Get config by ID.
    async fn get(&self, id: &str) -> Result<Option<BondPricingConfig>, TraitError>;

    /// Atomically save immutable content and make it current.
    ///
    /// New IDs start at version 1; updates use current version + 1. Identical retries
    /// of a retained version succeed without moving the current pointer backwards.
    /// A reused version with different content or a skipped version returns Conflict.
    async fn save(&self, config: &BondPricingConfig) -> Result<(), TraitError>;

    /// List all configs.
    async fn list(&self) -> Result<Vec<BondPricingConfig>, TraitError>;

    /// Delete config if the adapter supports a versioned deletion contract.
    /// The local redb adapter returns Unsupported; disable via a new inactive version.
    async fn delete(&self, id: &str) -> Result<bool, TraitError>;

    /// Get specific version of config.
    async fn get_version(
        &self,
        id: &str,
        version: u64,
    ) -> Result<Option<BondPricingConfig>, TraitError>;

    /// List all versions of a config.
    async fn list_versions(&self, id: &str) -> Result<Vec<ConfigVersion>, TraitError>;
}

// =============================================================================
// AUDIT STORE
// =============================================================================

/// Audit entry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AuditEntry {
    /// Entry ID
    pub id: u64,
    /// Timestamp
    pub timestamp: i64,
    /// Event type
    pub event_type: String,
    /// Entity type
    pub entity_type: String,
    /// Entity ID
    pub entity_id: String,
    /// User
    pub user: Option<String>,
    /// Action
    pub action: String,
    /// Details (JSON)
    pub details: Option<String>,
}

/// Audit filter.
#[derive(Debug, Clone, Default)]
pub struct AuditFilter {
    /// Event type filter
    pub event_type: Option<String>,
    /// Entity type filter
    pub entity_type: Option<String>,
    /// Entity ID filter
    pub entity_id: Option<String>,
    /// User filter
    pub user: Option<String>,
    /// From timestamp
    pub from: Option<i64>,
    /// To timestamp
    pub to: Option<i64>,
}

impl AuditFilter {
    /// Reject oversized constraints and inverted inclusive time ranges.
    pub fn validate(&self) -> Result<(), TraitError> {
        if [
            &self.event_type,
            &self.entity_type,
            &self.entity_id,
            &self.user,
        ]
        .into_iter()
        .flatten()
        .any(|v| v.len() > 1024 || v.chars().any(char::is_control))
        {
            return Err(TraitError::InvalidInput("invalid audit filter"));
        }
        if self.from.zip(self.to).is_some_and(|(from, to)| from > to) {
            return Err(TraitError::InvalidInput("inverted audit time range"));
        }
        Ok(())
    }

    /// Apply all supplied constraints with exact text matches and inclusive timestamps.
    pub fn matches(&self, entry: &AuditEntry) -> bool {
        self.event_type
            .as_ref()
            .is_none_or(|v| v == &entry.event_type)
            && self
                .entity_type
                .as_ref()
                .is_none_or(|v| v == &entry.entity_type)
            && self
                .entity_id
                .as_ref()
                .is_none_or(|v| v == &entry.entity_id)
            && self
                .user
                .as_ref()
                .is_none_or(|v| entry.user.as_ref() == Some(v))
            && self.from.is_none_or(|v| entry.timestamp >= v)
            && self.to.is_none_or(|v| entry.timestamp <= v)
    }
}

/// The most entries one [`AuditStore::append_all`] takes: a book's limit set holds at most
/// 64 limits, and the limit monitor writes one book's changes together.
pub const MAX_AUDIT_BATCH: usize = 64;

/// The most entries one [`AuditStore::entity_page`] returns, as [`Pagination`] bounds a
/// query's page.
pub const MAX_ENTITY_PAGE: usize = 1000;

/// One entity's entries after a cursor, from [`AuditStore::entity_page`].
#[derive(Debug, Clone, PartialEq)]
pub struct EntityPage {
    /// The entries, in ID order.
    pub entries: Vec<AuditEntry>,
    /// Whether the entity had entries after the last one returned when it was read.
    pub more: bool,
}

/// The most entries one pruning transaction removes, an [`AuditStore::prune`] among them.
pub const MAX_PRUNE_BATCH: usize = 4096;

/// The most IDs one [`AuditStore::prune`] keeps: each watched limit's latest record and
/// each record an acknowledgement in force names, 64 books of at most 64 limits each.
pub const MAX_PRUNE_KEEP: usize = 8192;

/// The most event types one [`AuditStore::prune`] removes.
pub const MAX_PRUNE_EVENT_TYPES: usize = 4;

/// The most entries one [`AuditStore::prune`] reads, removed or not, so a call's
/// transaction is bounded however many entries it passes over.
pub const MAX_PRUNE_READ: usize = 16_384;

/// One call of [`AuditStore::prune`]: remove entries of `event_types` older than `before`,
/// after the cursor `after`, except those `keep` names.
#[derive(Debug, Clone, Copy)]
pub struct AuditPrune<'a> {
    /// The event types removed, 1 to [`MAX_PRUNE_EVENT_TYPES`]; entries of any other type
    /// are passed over.
    pub event_types: &'a [&'a str],
    /// Unix milliseconds: an entry whose timestamp is below this is older than the period.
    pub before: i64,
    /// The walk starts after this ID: 0 for a pass's first call, then the last call's
    /// [`Pruned::next_after`].
    pub after: u64,
    /// IDs never removed, at most [`MAX_PRUNE_KEEP`].
    pub keep: &'a std::collections::BTreeSet<u64>,
    /// The most entries removed, at most [`MAX_PRUNE_BATCH`].
    pub max: usize,
}

impl AuditPrune<'_> {
    /// Refuse a call past its bounds or with an invalid event type.
    pub fn validate(&self) -> Result<(), TraitError> {
        if self.max == 0 || self.max > MAX_PRUNE_BATCH {
            return Err(TraitError::InvalidInput(
                "prune removes 1 to 4096 entries a call",
            ));
        }
        if self.keep.len() > MAX_PRUNE_KEEP {
            return Err(TraitError::InvalidInput("prune keeps at most 8192 IDs"));
        }
        if self.event_types.is_empty() || self.event_types.len() > MAX_PRUNE_EVENT_TYPES {
            return Err(TraitError::InvalidInput("prune removes 1 to 4 event types"));
        }
        if self.event_types.iter().any(|event_type| {
            event_type.is_empty()
                || event_type.len() > 1024
                || event_type.chars().any(char::is_control)
        }) {
            return Err(TraitError::InvalidInput("invalid audit event type"));
        }
        Ok(())
    }
}

/// What one [`AuditStore::prune`] call did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pruned {
    /// Entries removed.
    pub removed: usize,
    /// The last ID the walk passed, removed or not, or the call's `after` when it passed
    /// none; the pass's next call starts after it.
    pub next_after: u64,
    /// Whether the walk stopped at a bound ([`AuditPrune::max`] removals or
    /// [`MAX_PRUNE_READ`] reads), so entries older than `before` may remain after
    /// `next_after`. False when it reached an entry not older than `before`, or the log's
    /// last entry.
    pub more: bool,
}

/// Audit log storage. An entry never changes once written; only
/// [`prune`](AuditStore::prune) removes entries.
#[async_trait]
pub trait AuditStore: Send + Sync {
    /// Append an immutable entry; identical ID/content retries succeed, different content conflicts.
    async fn append(&self, entry: &AuditEntry) -> Result<(), TraitError>;

    /// Append up to [`MAX_AUDIT_BATCH`] entries in order, each as [`append`](Self::append)
    /// would: an entry already stored with identical content counts as written, and one
    /// with different content conflicts. This holds inside the batch too, so a repeated ID
    /// with identical content is written once. A store that can should write them in one
    /// transaction, all or nothing, and refuse the whole batch when any entry conflicts or
    /// the batch would pass its capacity; redb does.
    ///
    /// The default appends one at a time and is not atomic: it stops at the first failure,
    /// and the entries before it stay written.
    async fn append_all(&self, entries: &[AuditEntry]) -> Result<(), TraitError> {
        if entries.len() > MAX_AUDIT_BATCH {
            return Err(TraitError::InvalidInput("audit batch exceeds 64 entries"));
        }
        for entry in entries {
            self.append(entry).await?;
        }
        Ok(())
    }

    /// How many entries the log holds, in one read snapshot. The default counts through
    /// `query`, which may read every entry; redb reads the table's length.
    async fn entry_count(&self) -> Result<u64, TraitError> {
        Ok(self
            .query(&AuditFilter::default(), &Pagination::new(0, 0))
            .await?
            .total)
    }

    /// Query matches and their total in one read snapshot, ordered by entry ID.
    async fn query(
        &self,
        filter: &AuditFilter,
        pagination: &Pagination,
    ) -> Result<Page<AuditEntry>, TraitError>;

    /// Up to `limit` (at most [`MAX_ENTITY_PAGE`]) entries of one entity with IDs above
    /// `after`, in ID order, and whether it has more. A reader following new entries
    /// passes the last ID it has, so it never rereads what it has, and, since IDs are
    /// assigned in order by the store's one writer, never misses an entry.
    ///
    /// A store that can should read one entity's entries without reading the others';
    /// redb keeps an index by entity. The default scans through [`query`](Self::query), a
    /// page of 1,000 at a time, so each call reads every entry before the cursor.
    async fn entity_page(
        &self,
        entity_type: &str,
        entity_id: &str,
        after: u64,
        limit: usize,
    ) -> Result<EntityPage, TraitError> {
        if limit > MAX_ENTITY_PAGE {
            return Err(TraitError::InvalidInput("page limit exceeds 1000"));
        }
        let filter = AuditFilter {
            entity_type: Some(entity_type.to_owned()),
            entity_id: Some(entity_id.to_owned()),
            ..AuditFilter::default()
        };
        let mut page = EntityPage {
            entries: Vec::new(),
            more: false,
        };
        let mut offset = 0;
        loop {
            let read = self
                .query(&filter, &Pagination::new(offset, MAX_ENTITY_PAGE))
                .await?;
            let count = read.items.len();
            for entry in read.items.into_iter().filter(|entry| entry.id > after) {
                if page.entries.len() == limit {
                    page.more = true;
                    return Ok(page);
                }
                page.entries.push(entry);
            }
            if count < MAX_ENTITY_PAGE {
                return Ok(page);
            }
            offset += count;
        }
    }

    /// Up to `limit` (at most [`MAX_ENTITY_PAGE`]) entries with IDs below `before`, newest
    /// first. A reader walking back from the log's end passes the smallest ID it has, so it
    /// reads only as far back as it needs.
    ///
    /// A store ordered by ID should read the range below `before` backwards, in one read
    /// snapshot; redb does. The default reads every entry through [`query`](Self::query), a
    /// page at a time, each page its own snapshot: a prune between pages can shift the
    /// pages and leave entries out.
    async fn entries_before(
        &self,
        before: u64,
        limit: usize,
    ) -> Result<Vec<AuditEntry>, TraitError> {
        if limit > MAX_ENTITY_PAGE {
            return Err(TraitError::InvalidInput("page limit exceeds 1000"));
        }
        if limit == 0 {
            return Ok(Vec::new());
        }
        let all = AuditFilter::default();
        let mut below = std::collections::VecDeque::with_capacity(limit);
        let mut offset = 0;
        loop {
            let read = self
                .query(&all, &Pagination::new(offset, MAX_ENTITY_PAGE))
                .await?;
            let count = read.items.len();
            for entry in read.items.into_iter().filter(|entry| entry.id < before) {
                if below.len() == limit {
                    below.pop_front();
                }
                below.push_back(entry);
            }
            if count < MAX_ENTITY_PAGE {
                return Ok(below.into_iter().rev().collect());
            }
            offset += count;
        }
    }

    /// The largest entry ID in one read snapshot, or `None` when the log is empty: a
    /// writer that assigns IDs takes the next one from it at start. The default reads it
    /// through `query`; a store ordered by ID should read its last key instead.
    ///
    /// A page and its total come from one read snapshot, so the entry at `total - 1` of a
    /// page whose total is the one asked for is that snapshot's largest. An append between
    /// reads moves the total, and the default reads again, up to eight times.
    async fn last_id(&self) -> Result<Option<u64>, TraitError> {
        let all = AuditFilter::default();
        let mut total = self.query(&all, &Pagination::new(0, 0)).await?.total;
        for _ in 0..8 {
            let Some(last) = total.checked_sub(1) else {
                return Ok(None);
            };
            let offset = usize::try_from(last).map_err(|_| TraitError::CapacityExceeded)?;
            let page = self.query(&all, &Pagination::new(offset, 1)).await?;
            if page.total == total {
                return Ok(page.items.last().map(|entry| entry.id));
            }
            total = page.total;
        }
        Err(TraitError::Conflict(
            "the audit log grew on every read of its last entry",
        ))
    }

    /// Remove up to `prune.max` entries of `prune.event_type` older than `prune.before`,
    /// each with whatever indexes it, in one transaction, and say how far the walk
    /// went.
    ///
    /// The walk reads entries in ID order from `prune.after + 1`, and stops at the first
    /// entry, of any type, whose timestamp is not below `before`: the one writer assigns
    /// IDs in time order, so what follows is newer. It passes over entries of another type
    /// and those `keep` names, and never removes the log's last entry, of any type, so a
    /// writer that takes the next ID from [`last_id`](Self::last_id) never reuses one. It
    /// reads at most [`MAX_PRUNE_READ`] entries.
    ///
    /// A reader's cursor is an ID, so it reads across a removed range without error. The
    /// default refuses with [`TraitError::Unsupported`], so a store that cannot remove
    /// entries is never pruned.
    async fn prune(&self, prune: &AuditPrune<'_>) -> Result<Pruned, TraitError> {
        prune.validate()?;
        Err(TraitError::Unsupported("this audit store cannot prune"))
    }
}

// =============================================================================
// COMBINED STORAGE ADAPTER
// =============================================================================

use std::sync::Arc;

/// Combined storage adapter.
pub struct StorageAdapter {
    /// Bond store
    pub bonds: Arc<dyn crate::reference_repository::ReferenceRepository>,
    /// Curve store
    pub curves: Arc<dyn CurveStore>,
    /// Config store
    pub configs: Arc<dyn ConfigStore>,
    /// Staged application settings, atomic active pointer and append-only activation audit.
    pub configuration: Arc<dyn crate::configuration::ConfigurationRepository>,
    /// Audit store
    pub audit: Arc<dyn AuditStore>,
    /// Frozen market data sets' values.
    pub market_data_sets: Arc<dyn MarketDataSetStore>,
}

/// Frozen market data sets' values, each stored once under the digest of its content.
#[async_trait]
pub trait MarketDataSetStore: Send + Sync {
    /// Store `image` and return its identity.
    async fn save_image(&self, image: &MarketDataSetImage) -> Result<SnapshotId, TraitError>;

    /// The image stored as `id`; corruption is never absence.
    async fn image(&self, id: &SnapshotId) -> Result<Option<MarketDataSetImage>, TraitError>;
}

/// Validate persisted/replayed quantitative configuration without fetching current state.
pub fn validate_pricing_config(config: &BondPricingConfig) -> Result<(), TraitError> {
    let validate_id = |value: &str| {
        if value.is_empty() || value.len() > 128 || value.chars().any(char::is_control) {
            Err(TraitError::InvalidInput("invalid storage identity"))
        } else {
            Ok(())
        }
    };
    validate_id(&config.config_id)?;
    if config.version == 0
        || config.updated_at < config.created_at
        || config.description.len() > 4096
    {
        return Err(TraitError::InvalidInput(
            "invalid configuration version, time or description",
        ));
    }
    config
        .applies_to
        .validate()
        .map_err(TraitError::InvalidInput)?;
    for id in config.curve_ids() {
        validate_id(id.as_str())?;
    }
    if let Some(model) = &config.option_model {
        if !(0.0..=10.0).contains(&model.mean_reversion)
            || !(0.0..=1.0).contains(&model.volatility)
            || model.reason.trim().is_empty()
            || model.reason.len() > 8192
        {
            return Err(TraitError::InvalidInput(
                "option model needs mean reversion in [0,10], volatility in [0,1] and a reason",
            ));
        }
    }
    if let Some(dated_swap) = &config.dated_swap {
        if config.analytics_curves.swap_curve.is_none() {
            return Err(TraitError::InvalidInput(
                "a dated swap is projected on the configuration's swap curve",
            ));
        }
        dated_swap.validate()?;
    }
    if config.cross_currency_basis.is_some() && config.dated_swap.is_none() {
        return Err(TraitError::InvalidInput(
            "a cross-currency basis is added to a spread over the configuration's dated swap",
        ));
    }
    let valid = match &config.pricing_spec {
        PricingSpec::Auto | PricingSpec::MarketQuote { .. } => true,
        PricingSpec::BenchmarkSpread {
            benchmark,
            spread_bps,
        } => {
            let valid_benchmark = match benchmark {
                BenchmarkReference::ExplicitYield { yield_pct } => yield_pct.is_finite(),
                BenchmarkReference::GovernmentCurve { curve }
                | BenchmarkReference::SwapCurve { curve }
                | BenchmarkReference::OnTheRun { curve, .. } => validate_id(curve.as_str()).is_ok(),
                BenchmarkReference::SpecificBond { security_id, .. } => {
                    validate_id(security_id.as_str()).is_ok()
                }
            };
            valid_benchmark && spread_bps.is_finite()
        }
        PricingSpec::DiscountMargin {
            reference_curve,
            quoted_margin_bps,
            discount_margin_bps,
        } => {
            validate_id(reference_curve.as_str()).is_ok()
                && quoted_margin_bps.is_finite()
                && discount_margin_bps.is_finite()
        }
        PricingSpec::ZSpread {
            discount_curve,
            z_spread_bps,
        } => validate_id(discount_curve.as_str()).is_ok() && z_spread_bps.is_finite(),
        PricingSpec::OptionAdjusted {
            discount_curve,
            vol_surface,
            oas_bps,
            mean_reversion,
            tree_steps,
        } => {
            validate_id(discount_curve.as_str()).is_ok()
                && validate_id(vol_surface.as_str()).is_ok()
                && oas_bps.is_finite()
                && mean_reversion.is_none_or(|v| v.is_finite() && v >= 0.0)
                && tree_steps.is_none_or(|v| (1..=10000).contains(&v))
        }
        PricingSpec::RealYield {
            real_yield_pct,
            inflation_curve,
            index_ratio,
        } => {
            real_yield_pct.is_finite()
                && validate_id(inflation_curve.as_str()).is_ok()
                && index_ratio.is_sign_positive()
                && !index_ratio.is_zero()
        }
    };
    let valid_spread = config.bid_ask_spread.as_ref().is_none_or(|s| {
        [Some(s.half_spread_bps), s.bid_spread_bps, s.ask_spread_bps]
            .into_iter()
            .flatten()
            .all(|v| v.is_finite() && v >= 0.0)
    });
    if !valid || !valid_spread {
        return Err(TraitError::InvalidInput(
            "invalid configuration model inputs",
        ));
    }
    Ok(())
}
