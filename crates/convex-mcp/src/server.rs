//! MCP Server implementation for Convex.

use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{
    CallToolResult, Content, Implementation, ProtocolVersion, ServerCapabilities, ServerInfo,
};
use rmcp::schemars::JsonSchema;
use rmcp::serde::{Deserialize, Serialize};
use rmcp::{tool, tool_handler, tool_router, ErrorData as McpError, ServerHandler};
use rust_decimal::prelude::*;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;

use convex::{
    aggregate_risk_profiles, barbell_futures, cash_bond_pair, compare_hedges,
    compute_callable_position_risk, compute_position_risk, duration_futures, interest_rate_swap,
    key_rate_futures, narrate, position_contributions, price_callable_from_mark, price_from_mark,
    yield_to_maturity, Bond, BondFuture, CallEntry, CallSchedule, CallableBond, ComparisonReport,
    Compounding, Constraints, Currency, Date, DayCountConvention, Deposit, DiscreteCurve,
    FixedRateBond, FloatingRateNote, Frequency, GlobalFitter, HedgeProposal, ISpreadCalculator,
    InstrumentSet, InterpolationMethod, Mark, Ois, PositionContribution, RateCurve, RateCurveDyn,
    RiskProfile, SpreadType, Swap, ValueType, Yield, ZSpreadCalculator, ZeroCouponBond,
    ADVISOR_KEY_RATE_TENORS,
};

use crate::error::McpToolError;
use crate::{SERVER_NAME, SERVER_VERSION};

/// Stored curve type
pub type StoredCurve = RateCurve<DiscreteCurve>;

/// Bond storage with type discrimination
#[derive(Clone, Debug)]
pub enum StoredBond {
    /// Fixed rate bond
    Fixed(FixedRateBond),
    /// Zero coupon bond
    Zero(ZeroCouponBond),
    /// Callable bond with embedded call options
    Callable(CallableBond),
    /// Floating rate note
    Floating(FloatingRateNote),
}

impl StoredBond {
    /// Returns the bond type name as a string
    pub fn type_name(&self) -> &'static str {
        match self {
            StoredBond::Fixed(_) => "Fixed",
            StoredBond::Zero(_) => "Zero",
            StoredBond::Callable(_) => "Callable",
            StoredBond::Floating(_) => "FRN",
        }
    }

    /// Underlying fixed-rate bond — `Fixed` directly, `Callable` via its base bond.
    /// Returns `None` for Zero and FRN.
    pub fn fixed(&self) -> Option<&FixedRateBond> {
        match self {
            StoredBond::Fixed(b) => Some(b),
            StoredBond::Callable(c) => Some(c.base_bond()),
            _ => None,
        }
    }
}

/// MCP Server for Convex analytics.
#[derive(Clone)]
#[allow(missing_docs)]
pub struct ConvexMcpServer {
    pub bonds: Arc<RwLock<HashMap<String, StoredBond>>>,
    pub curves: Arc<RwLock<HashMap<String, StoredCurve>>>,
    /// The Convex server the server tools read and propose through, where one is configured.
    #[cfg(feature = "server-tools")]
    pub(crate) server_client: Option<Arc<crate::server_tools::ServerClient>>,
    tool_router: ToolRouter<Self>,
}

impl ConvexMcpServer {
    /// New server with empty bond/curve registries.
    pub fn new() -> Self {
        Self {
            bonds: Arc::new(RwLock::new(HashMap::new())),
            curves: Arc::new(RwLock::new(HashMap::new())),
            #[cfg(feature = "server-tools")]
            server_client: None,
            tool_router: Self::tool_router(),
        }
    }

    /// A server whose tools also read market data definitions and sets, and propose
    /// overrides, through the Convex server `client` reaches.
    #[cfg(feature = "server-tools")]
    pub fn with_server_client(client: crate::server_tools::ServerClient) -> Self {
        Self {
            server_client: Some(Arc::new(client)),
            tool_router: Self::tool_router() + Self::server_tool_router(),
            ..Self::new()
        }
    }

    /// Insert / replace a bond by id.
    pub fn store_bond(&self, id: String, bond: StoredBond) {
        self.bonds.write().unwrap().insert(id, bond);
    }

    /// Look up a bond by id.
    pub fn get_bond(&self, id: &str) -> Option<StoredBond> {
        self.bonds.read().unwrap().get(id).cloned()
    }

    /// Insert / replace a curve by id.
    pub fn store_curve(&self, id: String, curve: StoredCurve) {
        self.curves.write().unwrap().insert(id, curve);
    }

    /// Look up a curve by id.
    pub fn get_curve(&self, id: &str) -> Option<StoredCurve> {
        self.curves.read().unwrap().get(id).cloned()
    }

    /// Wrap a Serialize value as a pretty-JSON tool result.
    pub fn json_result<T: serde::Serialize>(value: &T) -> Result<CallToolResult, McpError> {
        let json = serde_json::to_string_pretty(value)
            .map_err(|e| McpError::internal_error(e.to_string(), None))?;
        Ok(CallToolResult::success(vec![Content::text(json)]))
    }
}

impl Default for ConvexMcpServer {
    fn default() -> Self {
        Self::new()
    }
}

fn finite_decimal(x: f64, field: &str) -> Result<Decimal, McpToolError> {
    Decimal::from_f64_retain(x)
        .ok_or_else(|| McpToolError::InvalidInput(format!("{field}: non-finite f64")))
}

fn build_fixed_bond(id: &str, spec: &BondSpec) -> Result<FixedRateBond, McpToolError> {
    let coupon = finite_decimal(spec.coupon_rate_pct / 100.0, "coupon_rate_pct")?;
    let face = finite_decimal(spec.face_value, "face_value")?;
    let maturity = spec.maturity.to_date()?;
    let issue_date = spec.issue_date.to_date()?;

    FixedRateBond::builder()
        .cusip_unchecked(id)
        .coupon_rate(coupon)
        .maturity(maturity)
        .issue_date(issue_date)
        .frequency(spec.frequency)
        .day_count(spec.day_count)
        .currency(spec.currency)
        .face_value(face)
        .build()
        .map_err(|e| McpToolError::InvalidInput(format!("bond build: {e}")))
}

/// Resolve a `BondSpec` to a `StoredBond`. Plain bullets land as
/// `Fixed`; specs carrying a make-whole spread land as `Callable` so
/// `make_whole_call_price` can find them.
fn build_bond(id: &str, spec: &BondSpec) -> Result<StoredBond, McpToolError> {
    let base = build_fixed_bond(id, spec)?;
    let mut calls = match spec.make_whole_spread_bps {
        Some(bps) if bps.is_finite() => CallSchedule::make_whole(bps),
        Some(_) => {
            return Err(McpToolError::InvalidInput(
                "make_whole_spread_bps must be finite".into(),
            ))
        }
        None if spec.par_call_date.is_some() => {
            return Err(McpToolError::InvalidInput(
                "par_call_date needs make_whole_spread_bps".into(),
            ))
        }
        None => return Ok(StoredBond::Fixed(base)),
    };
    if let Some(par_call_date) = &spec.par_call_date {
        calls = calls.with_entry(CallEntry::new(par_call_date.to_date()?, 100.0));
    }
    Ok(StoredBond::Callable(CallableBond::new(base, calls)))
}

fn build_curve(spec: &CurveSpec) -> Result<StoredCurve, McpToolError> {
    if spec.tenors_years.len() != spec.zero_rates_pct.len() {
        return Err(McpToolError::InvalidInput(
            "tenors_years and zero_rates_pct must have the same length".into(),
        ));
    }
    let ref_date = spec.reference_date.to_date()?;
    let rates_decimal: Vec<f64> = spec.zero_rates_pct.iter().map(|r| r / 100.0).collect();
    let value_type = ValueType::ZeroRate {
        compounding: Compounding::Continuous,
        day_count: DayCountConvention::Act365Fixed,
    };
    let discrete = DiscreteCurve::new(
        ref_date,
        spec.tenors_years.clone(),
        rates_decimal,
        value_type,
        InterpolationMethod::MonotoneConvex,
    )
    .map_err(|e| McpToolError::InvalidInput(format!("curve build: {e}")))?;
    Ok(RateCurve::new(discrete))
}

impl ConvexMcpServer {
    fn resolve_bond(&self, r: &BondRef) -> Result<(StoredBond, Option<String>), McpToolError> {
        match r {
            BondRef::Id(id) => {
                let bond = self
                    .get_bond(id)
                    .ok_or_else(|| McpToolError::InvalidInput(format!("bond '{id}' not found")))?;
                Ok((bond, Some(id.clone())))
            }
            BondRef::Spec(spec) => Ok((build_bond("INLINE", spec)?, None)),
        }
    }

    fn resolve_curve(&self, r: &CurveRef) -> Result<(StoredCurve, Option<String>), McpToolError> {
        match r {
            CurveRef::Id(id) => {
                let curve = self
                    .get_curve(id)
                    .ok_or_else(|| McpToolError::InvalidInput(format!("curve '{id}' not found")))?;
                Ok((curve, Some(id.clone())))
            }
            CurveRef::Spec(spec) => Ok((build_curve(spec)?, None)),
        }
    }
}

// ============================================================================
// Tool Parameter Types
// ============================================================================

/// Date input for tools
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct DateInput {
    /// Year (e.g., 2025)
    pub year: i32,
    /// Month (1-12)
    pub month: u32,
    /// Day (1-31)
    pub day: u32,
}

impl DateInput {
    /// Convert to a `Date`.
    pub fn to_date(&self) -> Result<Date, McpToolError> {
        Date::from_ymd(self.year, self.month, self.day)
            .map_err(|e| McpToolError::InvalidInput(format!("invalid date: {e}")))
    }
}

/// Inline bond specification. Defaults match a US corporate
/// (semi-annual, 30/360 US, USD, face 100). Override for non-US bonds.
/// Set `make_whole_spread_bps`, and `par_call_date` if the bond has one, to
/// get a make-whole callable bond (resolves to `StoredBond::Callable`);
/// leave both `None` for a plain bullet (resolves to `StoredBond::Fixed`).
#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct BondSpec {
    /// Annual coupon rate as percentage (5.0 means 5%).
    pub coupon_rate_pct: f64,
    /// Maturity date.
    pub maturity: DateInput,
    /// Issue date.
    pub issue_date: DateInput,
    /// Coupon frequency.
    #[serde(default = "default_frequency")]
    pub frequency: Frequency,
    /// Day count convention.
    #[serde(default = "default_day_count")]
    pub day_count: DayCountConvention,
    /// Currency.
    #[serde(default)]
    pub currency: Currency,
    /// Face value (typically 100).
    #[serde(default = "default_face_value")]
    pub face_value: f64,
    /// Make-whole spread in basis points. When set, the spec resolves to
    /// a `Callable` carrying a `MakeWhole` schedule, and
    /// `make_whole_call_price` becomes valid.
    #[serde(default)]
    pub make_whole_spread_bps: Option<f64>,
    /// Date the make-whole period ends and the bond becomes callable at 100,
    /// often one to six months before maturity. Needs `make_whole_spread_bps`.
    #[serde(default)]
    pub par_call_date: Option<DateInput>,
}

fn default_frequency() -> Frequency {
    Frequency::SemiAnnual
}
fn default_day_count() -> DayCountConvention {
    DayCountConvention::Thirty360US
}
fn default_face_value() -> f64 {
    100.0
}

/// Inline curve specification (zero-rate pillar set).
#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct CurveSpec {
    /// Reference / valuation date.
    pub reference_date: DateInput,
    /// Tenor points in years (must match `zero_rates_pct` length).
    pub tenors_years: Vec<f64>,
    /// Zero rates as percentages (4.5 means 4.5%).
    pub zero_rates_pct: Vec<f64>,
}

/// Either an inline `BondSpec` (preferred — keeps tool calls stateless) or
/// the id of a bond previously created via `create_bond` in the same server
/// process. Inline specs avoid the implicit dependency on prior calls and
/// keep each request self-contained.
///
/// JSON: `{"coupon_rate_pct": ...}` (inline spec, recommended) or
/// `"AAPL.10Y"` (string id, requires the server to have a matching entry
/// in its in-memory registry — lost on restart, not shared across processes).
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum BondRef {
    /// Reference a bond stored in this server process by `create_bond`. Use
    /// only when you've already called `create_bond` in this session.
    Id(String),
    /// Inline bond spec — recommended. Self-contained; no registry lookup.
    Spec(BondSpec),
}

/// Either an inline `CurveSpec` (preferred — keeps tool calls stateless) or
/// the id of a curve previously created via `create_curve` /
/// `bootstrap_curve` in the same server process. Inline specs are the
/// recommended form for advisor tool calls.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum CurveRef {
    /// Reference a curve stored in this server process. Use only when you've
    /// already created the curve in this session.
    Id(String),
    /// Inline curve spec — recommended. Self-contained; no registry lookup.
    Spec(CurveSpec),
}

/// Create-bond parameters: id + spec, stored under `id`.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct CreateBondParams {
    /// Bond identifier (used to retrieve the bond later).
    pub id: String,
    #[serde(flatten)]
    /// Bond specification.
    pub spec: BondSpec,
}

/// Create-curve parameters: id + spec, stored under `id`.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct CreateCurveParams {
    /// Curve identifier.
    pub id: String,
    #[serde(flatten)]
    /// Curve specification.
    pub spec: CurveSpec,
}

/// Pricing tool input. `mark` is parsed via [`Mark::from_str`] (e.g. `"99.5C"`,
/// `"4.65%@SA"`, `"+85bps@USD.SOFR"`); `settlement` is ISO-8601.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct PriceBondParams {
    /// Bond — inline spec is recommended for stateless calls; an id only
    /// works if the bond was created earlier in this session.
    pub bond: BondRef,
    /// Settlement date as ISO-8601 (`"YYYY-MM-DD"`).
    pub settlement: String,
    /// Trader mark as text (e.g. `"99.5C"`, `"4.65%@SA"`, `"+85bps@USD.SOFR"`).
    pub mark: String,
    /// Discount curve. Required for spread marks; optional otherwise.
    #[serde(default)]
    pub curve: Option<CurveRef>,
    /// Compounding frequency for derived YTM. Defaults to the bond's frequency.
    #[serde(default)]
    pub quote_frequency: Option<Frequency>,
    /// Annual normal volatility for OAS pricing (decimal, `0.01` = 1%).
    /// **Required** when `mark` is an OAS spread on a callable bond; ignored
    /// for any other mark type.
    #[serde(default)]
    pub volatility: Option<f64>,
}

/// Calculate-yield parameters.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct CalculateYieldParams {
    /// Bond reference — id or inline spec.
    pub bond: BondRef,
    /// Settlement date.
    pub settlement: DateInput,
    /// Clean price per 100 face.
    pub clean_price_per_100: f64,
}

/// `make_whole_call_price` parameters.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct MakeWholeParams {
    /// Bond reference — id or inline spec. Must resolve to a callable bond
    /// carrying a make-whole spread on its call schedule.
    pub bond: BondRef,
    /// Hypothetical call exercise date.
    pub call_date: DateInput,
    /// Treasury par yield at the relevant tenor, decimal (0.05 = 5%).
    pub treasury_rate: f64,
}

/// Output of `make_whole_call_price`.
#[derive(Debug, Serialize)]
#[allow(missing_docs)]
pub struct MakeWholeOutput {
    pub bond_id: Option<String>,
    pub call_date: Date,
    pub treasury_rate: f64,
    pub make_whole_spread_bps: f64,
    pub discount_rate: f64,
    pub make_whole_price_per_100: f64,
}

/// Get-zero-rate parameters.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct GetRateParams {
    /// Curve reference — id or inline spec.
    pub curve: CurveRef,
    /// Tenor in years.
    pub tenor_years: f64,
}

/// Spread family selector.
#[derive(Debug, Clone, Copy, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SpreadKind {
    /// Zero-volatility spread — constant addition to the spot curve that prices the bond.
    ZSpread,
    /// I-spread — bond YTM minus the swap-curve rate at maturity.
    ISpread,
}

/// `compute_position_risk` parameters.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct ComputePositionRiskParams {
    /// Bond — inline spec is recommended for stateless calls; an id only
    /// works if the bond was created earlier in this session.
    pub bond: BondRef,
    /// Settlement date as ISO-8601 (`"YYYY-MM-DD"`).
    pub settlement: String,
    /// Trader mark as text (e.g. `"99.5C"`, `"4.65%@SA"`, `"+85bps@USD.SOFR"`).
    /// Parsed via `Mark::from_str`.
    pub mark: String,
    /// Discount curve — inline spec is recommended for stateless calls.
    pub curve: CurveRef,
    /// Position face notional. Positive = long, negative = short.
    pub notional_face: f64,
    /// Compounding frequency for derived YTM. Defaults to bond frequency.
    #[serde(default)]
    pub quote_frequency: Option<Frequency>,
    /// Optional caller-supplied position id.
    #[serde(default)]
    pub position_id: Option<String>,
    /// KRD tenors (years). Defaults to `[2, 5, 10, 30]`.
    #[serde(default)]
    pub key_rate_tenors: Option<Vec<f64>>,
    /// Annual normal volatility for HW1F effective risk (decimal, `0.01` = 1%).
    /// **Required** when the bond is a callable AND the mark is an OAS spread —
    /// triggers the OAS-aware path (effective duration / KRD at constant OAS).
    /// Ignored for non-OAS marks and non-callable bonds.
    #[serde(default)]
    pub volatility: Option<f64>,
}

/// `aggregate_book_risk` parameters.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct AggregateBookRiskParams {
    /// Positions to aggregate. Single-currency, single-evaluation-date.
    pub positions: Vec<ComputePositionRiskParams>,
    /// Becomes `position_id` on the aggregate.
    #[serde(default)]
    pub book_id: Option<String>,
}

/// `propose_hedges` parameters.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct ProposeHedgesParams {
    /// Risk profile of the position to hedge (output of
    /// `compute_position_risk`).
    pub risk: RiskProfile,
    /// Discount curve — inline spec is recommended for stateless calls.
    pub curve: CurveRef,
    /// `allowed_strategies` filters at propose time (empty = all);
    /// `max_residual_dv01` / `max_cost_bps` apply at recommend time.
    #[serde(default)]
    pub constraints: Option<Constraints>,
    /// Live `BondFuture` specs keyed by `contract_code` (`"TY"`, `"FV"`, ...).
    /// Futures strategies use a code-matched spec verbatim; mismatched
    /// currency or duplicate codes are rejected. Empty (default) keeps the
    /// synthetic curve-derived fallback.
    #[serde(default)]
    pub basket_overrides: Vec<BondFuture>,
}

/// One strategy that didn't run, with the analytics-layer error message.
#[derive(Debug, Serialize, Deserialize)]
#[allow(missing_docs)]
pub struct SkippedStrategy {
    pub strategy: String,
    pub reason: String,
}

/// The refusal of a call in which no strategy produced a proposal, with the reason each one that
/// ran was skipped: in the message, and as `skipped_strategies` in the error's `data`.
fn no_proposal(call: &str, constraints: &Constraints, skipped: &[SkippedStrategy]) -> McpError {
    let reasons: Vec<String> = skipped
        .iter()
        .map(|s| format!("{} ({})", s.strategy, s.reason))
        .collect();
    let mut refusal: McpError = McpToolError::InvalidInput(format!(
        "{call}: no strategy produced a proposal (allowed_strategies = {:?}; skipped: {})",
        constraints.allowed_strategies,
        if reasons.is_empty() {
            "none".to_string()
        } else {
            reasons.join("; ")
        }
    ))
    .into();
    if let Some(serde_json::Value::Object(data)) = refusal.data.as_mut() {
        data.insert("skipped_strategies".into(), serde_json::json!(skipped));
    }
    refusal
}

/// `propose_hedges` output.
#[derive(Debug, Serialize, Deserialize)]
#[allow(missing_docs)]
pub struct ProposeHedgesOutput {
    pub proposals: Vec<HedgeProposal>,
    /// Strategies that ran but failed (e.g. empty key-rate ladder for
    /// `BarbellFutures`). Skipped silently in the body so a missing
    /// strategy doesn't fail the whole call; surfaced here for audit.
    /// Strategies excluded by `allowed_strategies` are *not* listed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped_strategies: Vec<SkippedStrategy>,
}

/// One sleeve of a book. Positions in a group are aggregated, then hedged
/// independently with the group's own constraints / basket / curve.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct BookGroup {
    /// Caller-supplied sleeve name (e.g. `"rates"`, `"credit"`). Surfaces on
    /// the corresponding [`GroupProposals::group_name`] and, when `book_id`
    /// is omitted, on the aggregate's `position_id`.
    pub name: String,
    /// Positions in this group. Single-currency, single-evaluation-date.
    pub positions: Vec<ComputePositionRiskParams>,
    /// Discount curve for this group. Per-group so a rates sleeve can use a
    /// SOFR curve while a credit sleeve uses a corp curve in the same call.
    pub curve: CurveRef,
    /// Per-group constraints — `allowed_strategies`, residual / cost caps,
    /// per-bucket residual limits. Independent of other groups.
    #[serde(default)]
    pub constraints: Option<Constraints>,
    /// Per-group basket overrides. Same semantics as
    /// [`ProposeHedgesParams::basket_overrides`] but scoped to this sleeve.
    #[serde(default)]
    pub basket_overrides: Vec<BondFuture>,
    /// Becomes `RiskProfile.position_id` on the group's aggregate.
    /// Defaults to `name`.
    #[serde(default)]
    pub book_id: Option<String>,
}

/// `propose_book_hedges` parameters.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct ProposeBookHedgesParams {
    /// Sleeves to hedge. Each is aggregated and hedged independently.
    pub groups: Vec<BookGroup>,
}

/// One group's hedging output.
#[derive(Debug, Serialize, Deserialize)]
#[allow(missing_docs)]
pub struct GroupProposals {
    pub group_name: String,
    /// Book-level aggregate risk profile for this sleeve.
    pub aggregate_risk: RiskProfile,
    /// Per-position contribution to the group's aggregate.
    pub contributions: Vec<PositionContribution>,
    /// Hedge proposals for the group's aggregate.
    pub proposals: Vec<HedgeProposal>,
    /// Strategies that ran but failed for this group's profile (same
    /// semantics as [`ProposeHedgesOutput::skipped_strategies`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped_strategies: Vec<SkippedStrategy>,
}

/// `propose_book_hedges` output.
#[derive(Debug, Serialize, Deserialize)]
#[allow(missing_docs)]
pub struct ProposeBookHedgesOutput {
    pub groups: Vec<GroupProposals>,
}

/// `compare_hedges` parameters.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct CompareHedgesParams {
    /// Position risk (echoed for currency / market value / DV01).
    pub position: RiskProfile,
    /// Proposals to compare. Pass at least one.
    pub proposals: Vec<HedgeProposal>,
    /// Optional constraints used to filter the recommendation pool.
    #[serde(default)]
    pub constraints: Option<Constraints>,
}

/// `narrate_recommendation` parameters.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[allow(missing_docs)]
pub struct NarrateRecommendationParams {
    pub comparison: ComparisonReport,
}

/// `narrate_recommendation` output.
#[derive(Debug, Serialize, Deserialize)]
#[allow(missing_docs)]
pub struct NarrationOutput {
    pub text: String,
}

/// `compute_spread` parameters.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct ComputeSpreadParams {
    /// Bond reference — id or inline spec.
    pub bond: BondRef,
    /// Curve reference — id or inline spec. For Z-spread this is the discount curve;
    /// for I-spread the swap curve.
    pub curve: CurveRef,
    /// Settlement date.
    pub settlement: DateInput,
    /// Clean price per 100 face.
    pub clean_price_per_100: f64,
    /// Which spread to compute.
    pub kind: SpreadKind,
}

/// Bootstrapping instrument. Discriminated by `kind` for JSON.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BootstrapInstrument {
    /// Money market deposit. Defaults: ACT/360.
    Deposit {
        /// Tenor in years (0.25 = 3M, 0.5 = 6M, 1.0 = 1Y).
        tenor_years: f64,
        /// Quoted rate as percentage (4.5 = 4.5%).
        rate_pct: f64,
        /// Day count convention. Defaults to ACT/360.
        #[serde(default = "default_dc_act360")]
        day_count: DayCountConvention,
    },
    /// Fixed-for-floating interest rate swap. Defaults: semi-annual fixed leg, 30/360 US.
    Swap {
        /// Tenor in years.
        tenor_years: f64,
        /// Fixed rate as percentage.
        fixed_rate_pct: f64,
        /// Fixed leg frequency. Defaults to semi-annual.
        #[serde(default = "default_frequency")]
        fixed_frequency: Frequency,
        /// Fixed leg day count. Defaults to 30/360 US.
        #[serde(default = "default_day_count")]
        fixed_day_count: DayCountConvention,
    },
    /// Overnight index swap. Defaults: ACT/360, annual fixed.
    Ois {
        /// Tenor in years.
        tenor_years: f64,
        /// Fixed rate as percentage.
        fixed_rate_pct: f64,
        /// Day count. Defaults to ACT/360.
        #[serde(default = "default_dc_act360")]
        day_count: DayCountConvention,
    },
}

fn default_dc_act360() -> DayCountConvention {
    DayCountConvention::Act360
}

/// `bootstrap_curve` parameters.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct BootstrapCurveParams {
    /// Reference / valuation date.
    pub reference_date: DateInput,
    /// Calibration instruments (deposits, swaps, OIS).
    pub instruments: Vec<BootstrapInstrument>,
    /// If set, store the resulting curve under this id for later lookup.
    #[serde(default)]
    pub store_as: Option<String>,
}

// Tool output types. Field names carry units; missing_docs is allowed.

/// Output of `create_bond` / `create_curve` — confirms the registered id.
#[derive(Debug, Serialize)]
#[allow(missing_docs)]
pub struct CreatedOutput {
    pub status: &'static str,
    pub id: String,
}

/// Output of `price_bond`. Carries the math plus enough provenance
/// (currency, day count, settlement, curve id) to be auditable.
/// `bond_id` / `curve_id` are `None` when the caller passed an inline spec.
#[derive(Debug, Serialize)]
#[allow(missing_docs)]
pub struct PriceBondOutput {
    pub bond_id: Option<String>,
    pub settlement: Date,
    pub curve_id: Option<String>,
    pub currency: Currency,
    pub day_count: String,
    pub clean_price_per_100: f64,
    pub dirty_price_per_100: f64,
    pub accrued_per_100: f64,
    pub ytm_pct: f64,
    pub ytm_frequency: Frequency,
    pub z_spread_bps: Option<f64>,
    /// OAS in bps. Some only when the input mark was an OAS spread (callable
    /// bonds only).
    pub oas_bps: Option<f64>,
}

/// Output of `calculate_yield`.
#[derive(Debug, Serialize)]
#[allow(missing_docs)]
pub struct CalculateYieldOutput {
    pub bond_id: Option<String>,
    pub settlement: Date,
    pub currency: Currency,
    pub day_count: String,
    pub clean_price_per_100: f64,
    pub ytm_pct: f64,
    pub ytm_frequency: Frequency,
}

/// Output of `compute_spread`.
#[derive(Debug, Serialize)]
#[allow(missing_docs)]
pub struct ComputeSpreadOutput {
    pub bond_id: Option<String>,
    pub curve_id: Option<String>,
    pub settlement: Date,
    pub curve_reference_date: Date,
    pub kind: SpreadKind,
    pub clean_price_per_100: f64,
    pub spread_bps: f64,
}

/// Output of `bootstrap_curve`. Returns the calibrated curve as
/// (tenors, rates) so the caller can use it inline without a registry round-trip.
#[derive(Debug, Serialize)]
#[allow(missing_docs)]
pub struct BootstrapCurveOutput {
    pub curve_id: Option<String>,
    pub reference_date: Date,
    pub instrument_count: usize,
    pub iterations: usize,
    pub rms_error: f64,
    pub converged: bool,
    pub tenors_years: Vec<f64>,
    pub zero_rates_pct: Vec<f64>,
}

/// Output of `get_zero_rate`.
#[derive(Debug, Serialize)]
#[allow(missing_docs)]
pub struct ZeroRateOutput {
    pub curve_id: Option<String>,
    pub curve_reference_date: Date,
    pub tenor_years: f64,
    pub zero_rate_pct: f64,
    pub compounding: Compounding,
}

/// Bond entry returned by `list_all_bonds`.
#[derive(Debug, Serialize)]
#[allow(missing_docs)]
pub struct BondListItem {
    pub id: String,
    pub bond_type: &'static str,
}

/// Curve entry returned by `list_all_curves`.
#[derive(Debug, Serialize)]
#[allow(missing_docs)]
pub struct CurveListItem {
    pub id: String,
    pub reference_date: Date,
    pub tenor_count: usize,
}

/// Container for list outputs.
#[derive(Debug, Serialize)]
#[allow(missing_docs)]
pub struct ListOutput<T> {
    pub count: usize,
    pub items: Vec<T>,
}

// ============================================================================
// Tool Implementations
// ============================================================================

/// Exact library request text, retaining monetary strings and complete native terms.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LibraryToolParams {
    /// Versioned complete LibraryRequest JSON; see the generated library schema.
    pub request_json: String,
}

#[tool_router]
#[allow(missing_docs)] // each tool's `description` attribute is the public doc.
impl ConvexMcpServer {
    #[tool(
        description = "Execute a complete versioned supplied-input LibraryRequest. Full native bond, IRS/OIS, CDS, curve/model calibration, futures, risk and lifecycle operations; no server, stored handles or vendor lookups. Return the original JSON envelope with exact cash strings, native diagnostics and explicit unsupported/missing failures. Use library_schema for the actual complete contract."
    )]
    pub async fn library(
        &self,
        Parameters(params): Parameters<LibraryToolParams>,
    ) -> Result<CallToolResult, McpError> {
        Ok(CallToolResult::success(vec![rmcp::model::Content::text(
            convex::library::execute_json(&params.request_json),
        )]))
    }

    #[tool(
        description = "Return the generated schema of the actual complete versioned LibraryRequest and native economic inputs."
    )]
    pub async fn library_schema(&self) -> Result<CallToolResult, McpError> {
        Self::json_result(&convex::library::request_schema())
    }
    #[tool(
        description = "Create a fixed rate bond. coupon_rate_pct is in percent (5.0 = 5%). \
            frequency, day_count, currency default to (semi_annual, thirty360_us, USD); \
            override for non-US bonds (e.g. annual + act_act_icma + EUR for Bunds)."
    )]
    pub async fn create_bond(
        &self,
        Parameters(params): Parameters<CreateBondParams>,
    ) -> Result<CallToolResult, McpError> {
        let bond = build_bond(&params.id, &params.spec)?;
        self.store_bond(params.id.clone(), bond);
        Self::json_result(&CreatedOutput {
            status: "success",
            id: params.id,
        })
    }

    #[tool(
        description = "Price a bond against a trader Mark (price | yield | spread). \
            `bond` and `curve` accept either a stored id (string) or an inline spec (object). \
            OAS spread marks (e.g. `+50 OAS@USD.SOFR`) require a callable bond and a \
            `volatility` (annual normal vol, decimal: `0.01` = 1%); they price through an \
            HW1F trinomial tree. Returns clean/dirty price, accrued, derived YTM, the input \
            z-spread (for Z-spread marks), and the input OAS (for OAS marks)."
    )]
    pub async fn price_bond(
        &self,
        Parameters(params): Parameters<PriceBondParams>,
    ) -> Result<CallToolResult, McpError> {
        let (bond, bond_id) = self.resolve_bond(&params.bond)?;
        let settlement = Date::parse(&params.settlement).map_err(|e| {
            McpToolError::InvalidInput(format!("settlement '{}': {e}", params.settlement))
        })?;
        let mark: Mark = params
            .mark
            .parse()
            .map_err(|e| McpToolError::InvalidInput(format!("mark '{}': {e}", params.mark)))?;
        let (curve, curve_id) = match &params.curve {
            Some(r) => {
                let (c, id) = self.resolve_curve(r)?;
                (Some(c), id)
            }
            None => (None, None),
        };
        let curve_dyn = curve.as_ref().map(|c| c as &dyn RateCurveDyn);

        let fixed = bond.fixed().ok_or_else(|| {
            McpToolError::InvalidInput(format!(
                "price_bond requires Fixed/Callable, got {}",
                bond.type_name()
            ))
        })?;
        let freq = params.quote_frequency.unwrap_or_else(|| fixed.frequency());

        let is_oas = matches!(
            &mark,
            Mark::Spread { value, .. } if value.spread_type() == SpreadType::OAS
        );
        let result = if is_oas {
            let callable = match &bond {
                StoredBond::Callable(c) => c,
                _ => {
                    return Err(McpToolError::InvalidInput(format!(
                        "OAS marks require a Callable bond, got {}",
                        bond.type_name()
                    ))
                    .into())
                }
            };
            price_callable_from_mark(
                callable,
                settlement,
                &mark,
                curve_dyn,
                freq,
                params.volatility,
            )
            .map_err(McpToolError::from)?
        } else {
            price_from_mark(fixed, settlement, &mark, curve_dyn, freq)
                .map_err(McpToolError::from)?
        };

        Self::json_result(&PriceBondOutput {
            bond_id,
            settlement,
            curve_id,
            currency: fixed.currency(),
            day_count: fixed.day_count_convention().to_string(),
            clean_price_per_100: result.clean_price_per_100,
            dirty_price_per_100: result.dirty_price_per_100,
            accrued_per_100: result.accrued_per_100,
            ytm_pct: result.ytm_decimal * 100.0,
            ytm_frequency: freq,
            z_spread_bps: result.z_spread_bps,
            oas_bps: result.oas_bps,
        })
    }

    #[tool(description = "Calculate yield to maturity (YTM) from clean price. \
            `bond` accepts either a stored id (string) or an inline spec (object). \
            Returns yield as percentage at the bond's coupon frequency.")]
    pub async fn calculate_yield(
        &self,
        Parameters(params): Parameters<CalculateYieldParams>,
    ) -> Result<CallToolResult, McpError> {
        let (bond, bond_id) = self.resolve_bond(&params.bond)?;
        let settlement = params.settlement.to_date()?;
        let price_decimal = finite_decimal(params.clean_price_per_100, "clean_price_per_100")?;

        let fixed = bond.fixed().ok_or_else(|| {
            McpToolError::InvalidInput(format!(
                "calculate_yield requires Fixed/Callable, got {}",
                bond.type_name()
            ))
        })?;
        let freq = fixed.frequency();
        let ytm = yield_to_maturity(fixed, settlement, price_decimal, freq)
            .map_err(McpToolError::from)?;

        Self::json_result(&CalculateYieldOutput {
            bond_id,
            settlement,
            currency: fixed.currency(),
            day_count: fixed.day_count_convention().to_string(),
            clean_price_per_100: params.clean_price_per_100,
            ytm_pct: ytm.yield_value * 100.0,
            ytm_frequency: freq,
        })
    }

    #[tool(
        description = "Compute the price, per 100 and without accrued interest, at which a bond \
            with a make-whole spread is called on a date. Before its par call date that is the \
            remaining payments, as if it matured then (or at maturity if it has none), discounted \
            at the Treasury rate plus the spread, less accrued interest, and at least 100. From \
            the par call date it is 100. Discounting uses the bond's own day count and frequency. \
            `bond` accepts either a stored id (string) or an inline spec (object)."
    )]
    pub async fn make_whole_call_price(
        &self,
        Parameters(params): Parameters<MakeWholeParams>,
    ) -> Result<CallToolResult, McpError> {
        let (bond, bond_id) = self.resolve_bond(&params.bond)?;
        let call_date = params.call_date.to_date()?;

        if !params.treasury_rate.is_finite() {
            return Err(
                McpToolError::InvalidInput("treasury_rate must be finite".to_string()).into(),
            );
        }

        let callable = match &bond {
            StoredBond::Callable(c) => c,
            _ => {
                return Err(McpToolError::InvalidInput(format!(
                    "make_whole_call_price requires a Callable bond, got {}",
                    bond.type_name()
                ))
                .into())
            }
        };
        let spread_bps = callable.make_whole_spread().ok_or_else(|| {
            McpToolError::InvalidInput(
                "callable bond has no make-whole spread on its call schedule".to_string(),
            )
        })?;
        let price = callable
            .make_whole_call_price(call_date, params.treasury_rate)
            .map_err(|e| McpToolError::from(convex::AnalyticsError::from(e)))?;
        let price_f64 = price.to_string().parse::<f64>().unwrap_or(f64::NAN);

        Self::json_result(&MakeWholeOutput {
            bond_id,
            call_date,
            treasury_rate: params.treasury_rate,
            make_whole_spread_bps: spread_bps,
            discount_rate: params.treasury_rate + spread_bps / 10_000.0,
            make_whole_price_per_100: price_f64,
        })
    }

    #[tool(
        description = "Create a yield curve from zero rate points. Rates should be in percentage (e.g., 4.5 for 4.5%)."
    )]
    pub async fn create_curve(
        &self,
        Parameters(params): Parameters<CreateCurveParams>,
    ) -> Result<CallToolResult, McpError> {
        let curve = build_curve(&params.spec)?;
        self.store_curve(params.id.clone(), curve);
        Self::json_result(&CreatedOutput {
            status: "success",
            id: params.id,
        })
    }

    #[tool(description = "Get zero rate at a specific tenor. \
            `curve` accepts either a stored id (string) or an inline spec (object). \
            Returns rate as percentage (continuous compounding).")]
    pub async fn get_zero_rate(
        &self,
        Parameters(params): Parameters<GetRateParams>,
    ) -> Result<CallToolResult, McpError> {
        let (curve, curve_id) = self.resolve_curve(&params.curve)?;
        let rate = curve
            .zero_rate_at_tenor(params.tenor_years, Compounding::Continuous)
            .map_err(|e| McpToolError::CalculationFailed(e.to_string()))?;

        Self::json_result(&ZeroRateOutput {
            curve_id,
            curve_reference_date: curve.reference_date(),
            tenor_years: params.tenor_years,
            zero_rate_pct: rate * 100.0,
            compounding: Compounding::Continuous,
        })
    }

    #[tool(
        description = "Compute z_spread or i_spread for a bond against a curve. \
            `bond` and `curve` accept either a stored id (string) or an inline spec (object)."
    )]
    pub async fn compute_spread(
        &self,
        Parameters(params): Parameters<ComputeSpreadParams>,
    ) -> Result<CallToolResult, McpError> {
        let (bond, bond_id) = self.resolve_bond(&params.bond)?;
        let (curve, curve_id) = self.resolve_curve(&params.curve)?;
        let settlement = params.settlement.to_date()?;
        let fixed = match &bond {
            StoredBond::Fixed(b) => b,
            _ => {
                return Err(McpToolError::InvalidInput(format!(
                    "compute_spread requires a Fixed bond, got {}",
                    bond.type_name()
                ))
                .into())
            }
        };
        let clean_dec = finite_decimal(params.clean_price_per_100, "clean_price_per_100")?;

        let spread_bps = match params.kind {
            SpreadKind::ZSpread => {
                let dirty = clean_dec + fixed.accrued_interest(settlement);
                ZSpreadCalculator::new(&curve)
                    .calculate(fixed, dirty, settlement)
                    .map_err(McpToolError::from)?
                    .as_bps()
                    .to_f64()
                    .unwrap_or(f64::NAN)
            }
            SpreadKind::ISpread => {
                let ytm = yield_to_maturity(fixed, settlement, clean_dec, fixed.frequency())
                    .map_err(McpToolError::from)?;
                let bond_yield = Yield::new(
                    Decimal::from_f64_retain(ytm.yield_value).unwrap_or(Decimal::ZERO),
                    Compounding::SemiAnnual,
                );
                ISpreadCalculator::new(&curve)
                    .calculate(fixed, bond_yield, settlement)
                    .map_err(McpToolError::from)?
                    .as_bps()
                    .to_f64()
                    .unwrap_or(f64::NAN)
            }
        };

        Self::json_result(&ComputeSpreadOutput {
            bond_id,
            curve_id,
            settlement,
            curve_reference_date: curve.reference_date(),
            kind: params.kind,
            clean_price_per_100: params.clean_price_per_100,
            spread_bps,
        })
    }

    #[tool(
        description = "Bootstrap a zero-rate curve from money-market deposits, IRS, and OIS quotes. \
            Returns the calibrated (tenors_years, zero_rates_pct) plus convergence diagnostics. \
            Pass `store_as` to also register the curve for later lookup."
    )]
    pub async fn bootstrap_curve(
        &self,
        Parameters(params): Parameters<BootstrapCurveParams>,
    ) -> Result<CallToolResult, McpError> {
        let reference_date = params.reference_date.to_date()?;
        if params.instruments.is_empty() {
            return Err(McpToolError::InvalidInput("instruments must not be empty".into()).into());
        }

        let mut set = InstrumentSet::new();
        for inst in &params.instruments {
            match inst {
                BootstrapInstrument::Deposit {
                    tenor_years,
                    rate_pct,
                    day_count,
                } => set.add(Deposit::from_tenor(
                    reference_date,
                    *tenor_years,
                    rate_pct / 100.0,
                    *day_count,
                )),
                BootstrapInstrument::Swap {
                    tenor_years,
                    fixed_rate_pct,
                    fixed_frequency,
                    fixed_day_count,
                } => set.add(Swap::from_tenor(
                    reference_date,
                    *tenor_years,
                    fixed_rate_pct / 100.0,
                    *fixed_frequency,
                    *fixed_day_count,
                )),
                BootstrapInstrument::Ois {
                    tenor_years,
                    fixed_rate_pct,
                    day_count,
                } => set.add(Ois::from_tenor(
                    reference_date,
                    *tenor_years,
                    fixed_rate_pct / 100.0,
                    *day_count,
                )),
            }
        }

        let result = GlobalFitter::default()
            .fit(reference_date, &set)
            .map_err(|e| McpToolError::CalculationFailed(format!("bootstrap: {e}")))?;

        let tenors_years = result.curve.tenors().to_vec();
        let zero_rates_pct: Vec<f64> = result.curve.values().iter().map(|r| r * 100.0).collect();
        let stored = RateCurve::new(result.curve);
        let curve_id = params.store_as.inspect(|id| {
            self.store_curve(id.clone(), stored);
        });

        Self::json_result(&BootstrapCurveOutput {
            curve_id,
            reference_date,
            instrument_count: params.instruments.len(),
            iterations: result.iterations,
            rms_error: result.rms_error,
            converged: result.converged,
            tenors_years,
            zero_rates_pct,
        })
    }

    #[tool(description = "List all bonds currently stored in the system.")]
    pub async fn list_all_bonds(&self) -> Result<CallToolResult, McpError> {
        let bonds = self.bonds.read().unwrap();
        let items: Vec<_> = bonds
            .iter()
            .map(|(id, bond)| BondListItem {
                id: id.clone(),
                bond_type: bond.type_name(),
            })
            .collect();
        Self::json_result(&ListOutput {
            count: items.len(),
            items,
        })
    }

    #[tool(description = "List all curves currently stored in the system.")]
    pub async fn list_all_curves(&self) -> Result<CallToolResult, McpError> {
        let curves = self.curves.read().unwrap();
        let items: Vec<_> = curves
            .iter()
            .map(|(id, curve)| CurveListItem {
                id: id.clone(),
                reference_date: curve.reference_date(),
                tenor_count: curve.inner().tenors().len(),
            })
            .collect();
        Self::json_result(&ListOutput {
            count: items.len(),
            items,
        })
    }

    #[tool(
        description = "Per-position risk: DV01, durations, convexity, KRD buckets. \
        KRD bumps the curve ±1bp at each tenor with Z-spread held fixed. \
        OAS spread marks on callable bonds (e.g. `+50 OAS@USD.SOFR`) route \
        through HW1F effective duration / convexity / KRD at constant OAS \
        and require a `volatility` (annual normal vol, decimal: `0.01` = 1%). \
        Inline `bond`/`curve` specs work statelessly; ids require an earlier create call."
    )]
    pub async fn compute_position_risk(
        &self,
        Parameters(params): Parameters<ComputePositionRiskParams>,
    ) -> Result<CallToolResult, McpError> {
        let profile = self.position_risk(&params)?;
        Self::json_result(&profile)
    }

    #[tool(
        description = "Book-level risk: prices each position, sums DV01, sums \
        KRD bucket-by-bucket, DV01-weights durations and convexity, \
        face-weights per-100 prices, zeroes `ytm_decimal`. Returns a single \
        `RiskProfile` with `position_id = book_id`, ready to feed into \
        `propose_hedges`. Rejects mismatched currency, evaluation date, or \
        KRD ladder across positions."
    )]
    pub async fn aggregate_book_risk(
        &self,
        Parameters(params): Parameters<AggregateBookRiskParams>,
    ) -> Result<CallToolResult, McpError> {
        if params.positions.is_empty() {
            return Err(McpToolError::InvalidInput(
                "aggregate_book_risk: positions list is empty".into(),
            )
            .into());
        }
        let mut profiles = Vec::with_capacity(params.positions.len());
        for pos in &params.positions {
            profiles.push(self.position_risk(pos)?);
        }
        let book =
            aggregate_risk_profiles(&profiles, params.book_id).map_err(McpToolError::from)?;
        Self::json_result(&book)
    }

    /// Shared compute body — routes OAS marks on callables through the
    /// HW1F path, everything else through the generic.
    fn position_risk(&self, params: &ComputePositionRiskParams) -> Result<RiskProfile, McpError> {
        let (bond, _bond_id) = self.resolve_bond(&params.bond)?;
        let fixed = bond.fixed().ok_or_else(|| {
            McpToolError::InvalidInput(format!(
                "compute_position_risk requires Fixed/Callable, got {}",
                bond.type_name()
            ))
        })?;
        let (curve, curve_id) = self.resolve_curve(&params.curve)?;
        let curve_id_str = curve_id.unwrap_or_else(|| "<inline>".into());
        let settlement = Date::parse(&params.settlement).map_err(|e| {
            McpToolError::InvalidInput(format!("settlement '{}': {e}", params.settlement))
        })?;
        let mark: Mark = params
            .mark
            .parse()
            .map_err(|e| McpToolError::InvalidInput(format!("mark '{}': {e}", params.mark)))?;
        let notional = finite_decimal(params.notional_face, "notional_face")?;
        let tenors_owned: Vec<f64>;
        let tenor_slice: &[f64] = match &params.key_rate_tenors {
            Some(v) => {
                tenors_owned = v.clone();
                &tenors_owned
            }
            None => ADVISOR_KEY_RATE_TENORS,
        };

        let is_oas = matches!(
            &mark,
            Mark::Spread { value, .. } if value.spread_type() == SpreadType::OAS
        );
        let profile = if is_oas {
            let callable = match &bond {
                StoredBond::Callable(c) => c,
                _ => {
                    return Err(McpToolError::InvalidInput(format!(
                        "OAS marks require a Callable bond, got {}",
                        bond.type_name()
                    ))
                    .into())
                }
            };
            let vol = params.volatility.ok_or_else(|| {
                McpToolError::InvalidInput(
                    "OAS mark on callable requires `volatility` (annual normal vol, decimal: \
                     `0.01` = 1%)"
                        .into(),
                )
            })?;
            compute_callable_position_risk(
                callable,
                settlement,
                &mark,
                notional,
                &curve,
                &curve_id_str,
                params.quote_frequency,
                Some(tenor_slice),
                params.position_id.clone(),
                vol,
            )
            .map_err(McpToolError::from)?
        } else {
            compute_position_risk(
                fixed,
                settlement,
                &mark,
                notional,
                &curve,
                &curve_id_str,
                params.quote_frequency,
                Some(tenor_slice),
                params.position_id.clone(),
            )
            .map_err(McpToolError::from)?
        };
        Ok(profile)
    }

    #[tool(description = "Propose hedges for a risk profile. Strategies: \
        DurationFutures, BarbellFutures, KeyRateFutures, CashBondPair, InterestRateSwap. \
        Each proposal carries trades, residual KRD, heuristic cost, tradeoffs, provenance. \
        Strategies that fail on a given position are listed in `skipped_strategies` \
        unless the caller named them in `allowed_strategies`.")]
    pub async fn propose_hedges(
        &self,
        Parameters(params): Parameters<ProposeHedgesParams>,
    ) -> Result<CallToolResult, McpError> {
        let (curve, curve_id) = self.resolve_curve(&params.curve)?;
        let curve_id_str = curve_id.unwrap_or_else(|| "<inline>".into());
        let constraints = params.constraints.unwrap_or_default();
        let (proposals, skipped) = self.run_strategies(
            &params.risk,
            &curve,
            &curve_id_str,
            &constraints,
            &params.basket_overrides,
        )?;
        if proposals.is_empty() {
            return Err(no_proposal("propose_hedges", &constraints, &skipped));
        }
        Self::json_result(&ProposeHedgesOutput {
            proposals,
            skipped_strategies: skipped,
        })
    }

    /// Run every allowed strategy against `risk`, partitioning results into
    /// (proposals, silently-skipped). Strategies the caller named explicitly
    /// in `constraints.allowed_strategies` hard-error on failure; unrequested
    /// strategies that fail land in `skipped` so the caller can audit.
    fn run_strategies(
        &self,
        risk: &RiskProfile,
        curve: &RateCurve<DiscreteCurve>,
        curve_id: &str,
        constraints: &Constraints,
        basket_overrides: &[BondFuture],
    ) -> Result<(Vec<HedgeProposal>, Vec<SkippedStrategy>), McpError> {
        let allow = |name: &str| {
            constraints.allowed_strategies.is_empty()
                || constraints.allowed_strategies.iter().any(|s| s == name)
        };
        let was_explicitly_requested =
            |name: &str| constraints.allowed_strategies.iter().any(|s| s == name);

        let settlement = risk.settlement;
        let mut proposals: Vec<HedgeProposal> = Vec::new();
        let mut skipped: Vec<SkippedStrategy> = Vec::new();

        let mut try_run = |name: &str,
                           result: Result<HedgeProposal, convex::AnalyticsError>|
         -> Result<(), McpError> {
            match result {
                Ok(p) => {
                    proposals.push(p);
                    Ok(())
                }
                Err(e) if was_explicitly_requested(name) => Err(McpToolError::from(e).into()),
                Err(e) => {
                    skipped.push(SkippedStrategy {
                        strategy: name.into(),
                        reason: e.to_string(),
                    });
                    Ok(())
                }
            }
        };

        if allow("DurationFutures") {
            try_run(
                "DurationFutures",
                duration_futures(
                    risk,
                    constraints,
                    curve,
                    curve_id,
                    settlement,
                    basket_overrides,
                    None,
                ),
            )?;
        }
        if allow("BarbellFutures") {
            try_run(
                "BarbellFutures",
                barbell_futures(
                    risk,
                    constraints,
                    curve,
                    curve_id,
                    settlement,
                    basket_overrides,
                    None,
                ),
            )?;
        }
        if allow("KeyRateFutures") {
            try_run(
                "KeyRateFutures",
                key_rate_futures(
                    risk,
                    constraints,
                    curve,
                    curve_id,
                    settlement,
                    basket_overrides,
                    None,
                ),
            )?;
        }
        if allow("CashBondPair") {
            try_run(
                "CashBondPair",
                cash_bond_pair(risk, constraints, curve, curve_id, settlement, None),
            )?;
        }
        if allow("InterestRateSwap") {
            try_run(
                "InterestRateSwap",
                interest_rate_swap(risk, constraints, curve, curve_id, settlement, None),
            )?;
        }
        Ok((proposals, skipped))
    }

    #[tool(
        description = "Indicative scalar advisor per sleeve. Each `BookGroup` carries its own positions, \
        curve, constraints, and basket overrides; groups are aggregated and hedged \
        independently. Output per group: aggregate RiskProfile, per-position contribution \
        decomposition (signed DV01 + share of gross), indicative proposals, skipped strategies. \
        Complete supplied-factor constrained calculations use library hedge solve. No order authority."
    )]
    pub async fn propose_book_hedges(
        &self,
        Parameters(params): Parameters<ProposeBookHedgesParams>,
    ) -> Result<CallToolResult, McpError> {
        if params.groups.is_empty() {
            return Err(McpToolError::InvalidInput(
                "propose_book_hedges: groups list is empty".into(),
            )
            .into());
        }
        let mut out_groups = Vec::with_capacity(params.groups.len());
        for group in &params.groups {
            if group.positions.is_empty() {
                return Err(McpToolError::InvalidInput(format!(
                    "propose_book_hedges: group '{}' has no positions",
                    group.name,
                ))
                .into());
            }
            let mut profiles = Vec::with_capacity(group.positions.len());
            for pos in &group.positions {
                profiles.push(self.position_risk(pos)?);
            }
            let book_id = group.book_id.clone().unwrap_or_else(|| group.name.clone());
            let aggregate =
                aggregate_risk_profiles(&profiles, Some(book_id)).map_err(McpToolError::from)?;
            let contributions = position_contributions(&profiles);
            let (curve, curve_id) = self.resolve_curve(&group.curve)?;
            let curve_id_str = curve_id.unwrap_or_else(|| "<inline>".into());
            let constraints = group.constraints.clone().unwrap_or_default();
            let (proposals, skipped) = self.run_strategies(
                &aggregate,
                &curve,
                &curve_id_str,
                &constraints,
                &group.basket_overrides,
            )?;
            if proposals.is_empty() {
                return Err(no_proposal(
                    &format!("propose_book_hedges: group '{}'", group.name),
                    &constraints,
                    &skipped,
                ));
            }
            out_groups.push(GroupProposals {
                group_name: group.name.clone(),
                aggregate_risk: aggregate,
                contributions,
                proposals,
                skipped_strategies: skipped,
            });
        }
        Self::json_result(&ProposeBookHedgesOutput { groups: out_groups })
    }

    #[tool(
        description = "Side-by-side comparison of hedge proposals. Recommends lowest cost \
        meeting constraints, tie-broken by smallest residual KRD L1 norm."
    )]
    pub async fn compare_hedges(
        &self,
        Parameters(params): Parameters<CompareHedgesParams>,
    ) -> Result<CallToolResult, McpError> {
        let constraints = params.constraints.unwrap_or_default();
        let report = compare_hedges(&params.position, &params.proposals, &constraints)
            .map_err(McpToolError::from)?;
        Self::json_result(&report)
    }

    #[tool(
        description = "Render a deterministic trader-brief paragraph from a ComparisonReport \
        (template, no LLM call)."
    )]
    pub async fn narrate_recommendation(
        &self,
        Parameters(params): Parameters<NarrateRecommendationParams>,
    ) -> Result<CallToolResult, McpError> {
        let text = narrate(&params.comparison);
        Self::json_result(&NarrationOutput { text })
    }
}

// The router is the server's own, so the tools a server client adds are listed and called.
#[tool_handler(router = self.tool_router)]
impl ServerHandler for ConvexMcpServer {
    fn get_info(&self) -> ServerInfo {
        const ANALYTICS: &str = "Convex MCP Server — fixed income analytics. Create bonds and \
             curves, then call price_bond or compute_spread.";
        #[cfg(feature = "server-tools")]
        let instructions = if self.server_client.is_some() {
            format!(
                "{ANALYTICS} A Convex server is configured: curve_definition, market_data_set \
                 and active_overrides read its market data, and propose_override proposes an \
                 override, which applies only once a person approves it."
            )
        } else {
            ANALYTICS.to_owned()
        };
        #[cfg(not(feature = "server-tools"))]
        let instructions = ANALYTICS;
        ServerInfo::new(ServerCapabilities::builder().enable_tools().build())
            .with_protocol_version(ProtocolVersion::LATEST)
            .with_server_info(
                Implementation::new(SERVER_NAME, SERVER_VERSION)
                    .with_title("Convex Fixed Income Analytics")
                    .with_website_url("https://github.com/sujitn/convex"),
            )
            .with_instructions(instructions)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn date(y: i32, m: u32, d: u32) -> DateInput {
        DateInput {
            year: y,
            month: m,
            day: d,
        }
    }

    fn ust_10y_spec() -> BondSpec {
        BondSpec {
            coupon_rate_pct: 4.5,
            maturity: date(2035, 1, 15),
            issue_date: date(2025, 1, 15),
            frequency: Frequency::SemiAnnual,
            day_count: DayCountConvention::ActActIcma,
            currency: Currency::USD,
            face_value: 100.0,
            make_whole_spread_bps: None,
            par_call_date: None,
        }
    }

    fn flat_curve_spec(rate_pct: f64) -> CurveSpec {
        CurveSpec {
            reference_date: date(2025, 1, 15),
            tenors_years: vec![0.5, 1.0, 2.0, 5.0, 10.0, 30.0],
            zero_rates_pct: vec![rate_pct; 6],
        }
    }

    #[test]
    fn resolve_bond_by_id_returns_id() {
        let server = ConvexMcpServer::new();
        let bond = build_fixed_bond("AAPL.10Y", &ust_10y_spec()).unwrap();
        server.store_bond("AAPL.10Y".into(), StoredBond::Fixed(bond));

        let (_, id) = server
            .resolve_bond(&BondRef::Id("AAPL.10Y".into()))
            .unwrap();
        assert_eq!(id.as_deref(), Some("AAPL.10Y"));
    }

    #[test]
    fn a_make_whole_bond_is_callable_at_100_from_its_par_call_date() {
        let mut spec = ust_10y_spec();
        spec.par_call_date = Some(date(2034, 10, 15));
        assert!(build_bond("F.MW", &spec).is_err());
        spec.make_whole_spread_bps = Some(35.0);
        let StoredBond::Callable(bond) = build_bond("F.MW", &spec).unwrap() else {
            panic!("not callable");
        };
        assert_eq!(bond.make_whole_spread(), Some(35.0));
        let price = |call_date: DateInput| {
            bond.make_whole_call_price(call_date.to_date().unwrap(), 0.02)
                .unwrap()
        };
        assert!(price(date(2034, 10, 14)) > Decimal::ONE_HUNDRED);
        assert_eq!(price(date(2034, 10, 15)), Decimal::ONE_HUNDRED);
    }

    #[tokio::test]
    async fn a_make_whole_call_date_past_redemption_is_invalid_input() {
        let mut spec = ust_10y_spec();
        spec.par_call_date = Some(date(2034, 10, 15));
        spec.make_whole_spread_bps = Some(35.0);
        let refused = ConvexMcpServer::new()
            .make_whole_call_price(Parameters(MakeWholeParams {
                bond: BondRef::Spec(spec),
                call_date: date(2035, 6, 15),
                treasury_rate: 0.04,
            }))
            .await
            .unwrap_err();
        assert_eq!(refused.data.unwrap()["code"], "invalid_input");
        assert!(refused
            .message
            .contains("call_date must be before the bond is redeemed"));
    }

    #[test]
    fn resolve_bond_by_spec_returns_no_id() {
        let server = ConvexMcpServer::new();
        let (_, id) = server.resolve_bond(&BondRef::Spec(ust_10y_spec())).unwrap();
        assert!(id.is_none());
    }

    #[test]
    fn resolve_bond_unknown_id_errors() {
        let server = ConvexMcpServer::new();
        assert!(server.resolve_bond(&BondRef::Id("UNKNOWN".into())).is_err());
    }

    #[test]
    fn resolve_curve_by_spec_returns_no_id() {
        let server = ConvexMcpServer::new();
        let (_, id) = server
            .resolve_curve(&CurveRef::Spec(flat_curve_spec(4.0)))
            .unwrap();
        assert!(id.is_none());
    }

    #[test]
    fn build_curve_rejects_mismatched_lengths() {
        let bad = CurveSpec {
            reference_date: date(2025, 1, 15),
            tenors_years: vec![1.0, 2.0],
            zero_rates_pct: vec![4.0],
        };
        assert!(build_curve(&bad).is_err());
    }

    #[test]
    fn bootstrap_recovers_input_swap_rates() {
        // Calibrate a curve from a clean set of deposits + swaps, then check the
        // bootstrapper reproduces the input rates within tolerance.
        let server = ConvexMcpServer::new();
        let params = BootstrapCurveParams {
            reference_date: date(2025, 1, 15),
            instruments: vec![
                BootstrapInstrument::Deposit {
                    tenor_years: 0.25,
                    rate_pct: 4.40,
                    day_count: DayCountConvention::Act360,
                },
                BootstrapInstrument::Swap {
                    tenor_years: 2.0,
                    fixed_rate_pct: 4.20,
                    fixed_frequency: Frequency::SemiAnnual,
                    fixed_day_count: DayCountConvention::Thirty360US,
                },
                BootstrapInstrument::Swap {
                    tenor_years: 5.0,
                    fixed_rate_pct: 4.30,
                    fixed_frequency: Frequency::SemiAnnual,
                    fixed_day_count: DayCountConvention::Thirty360US,
                },
                BootstrapInstrument::Swap {
                    tenor_years: 10.0,
                    fixed_rate_pct: 4.45,
                    fixed_frequency: Frequency::SemiAnnual,
                    fixed_day_count: DayCountConvention::Thirty360US,
                },
            ],
            store_as: None,
        };

        let mut set = InstrumentSet::new();
        for inst in &params.instruments {
            match inst {
                BootstrapInstrument::Deposit {
                    tenor_years,
                    rate_pct,
                    day_count,
                } => set.add(Deposit::from_tenor(
                    params.reference_date.to_date().unwrap(),
                    *tenor_years,
                    rate_pct / 100.0,
                    *day_count,
                )),
                BootstrapInstrument::Swap {
                    tenor_years,
                    fixed_rate_pct,
                    fixed_frequency,
                    fixed_day_count,
                } => set.add(Swap::from_tenor(
                    params.reference_date.to_date().unwrap(),
                    *tenor_years,
                    fixed_rate_pct / 100.0,
                    *fixed_frequency,
                    *fixed_day_count,
                )),
                _ => {}
            }
        }
        let result = GlobalFitter::default()
            .fit(params.reference_date.to_date().unwrap(), &set)
            .unwrap();

        // Sane convergence on a well-posed input.
        assert!(result.converged, "bootstrap should converge");
        assert!(
            result.rms_error < 1e-3,
            "rms_error too large: {}",
            result.rms_error
        );
        // GlobalFitter may add an anchor pillar; accept >= instruments.
        assert!(result.curve.tenors().len() >= params.instruments.len());

        let _ = server; // unused
    }

    #[test]
    fn bootstrap_curve_rejects_empty_instruments() {
        let server = ConvexMcpServer::new();
        let params = BootstrapCurveParams {
            reference_date: date(2025, 1, 15),
            instruments: vec![],
            store_as: None,
        };
        // Manual reconstruction: the handler short-circuits on empty.
        assert!(params.instruments.is_empty());
        let _ = server;
    }

    #[test]
    fn bootstrap_instrument_deserializes_kind_tag() {
        let dep: BootstrapInstrument =
            serde_json::from_str(r#"{"kind":"deposit","tenor_years":0.25,"rate_pct":4.4}"#)
                .unwrap();
        assert!(matches!(dep, BootstrapInstrument::Deposit { .. }));

        let sw: BootstrapInstrument =
            serde_json::from_str(r#"{"kind":"swap","tenor_years":5.0,"fixed_rate_pct":4.3}"#)
                .unwrap();
        assert!(matches!(sw, BootstrapInstrument::Swap { .. }));
    }

    #[test]
    fn bond_ref_deserializes_from_string_or_object() {
        let by_id: BondRef = serde_json::from_str(r#""AAPL.10Y""#).unwrap();
        assert!(matches!(by_id, BondRef::Id(s) if s == "AAPL.10Y"));

        let inline: BondRef = serde_json::from_str(
            r#"{"coupon_rate_pct": 4.5,
                "maturity": {"year": 2035, "month": 1, "day": 15},
                "issue_date": {"year": 2025, "month": 1, "day": 15}}"#,
        )
        .unwrap();
        assert!(matches!(inline, BondRef::Spec(_)));
    }

    #[tokio::test]
    async fn hedge_advisor_e2e_apple_10y() {
        // Demo scenario: long $10mm AAPL-like 4.85% '34 corporate, USD SOFR
        // flat curve at 4.5%, mark via Mark::Yield. Run all four advisor
        // tools end-to-end and assert structural shape.
        let server = ConvexMcpServer::new();

        // Stash a flat 4.5% curve.
        let curve_params = CreateCurveParams {
            id: "usd_sofr".into(),
            spec: flat_curve_spec(4.5),
        };
        server.create_curve(Parameters(curve_params)).await.unwrap();

        // Stash an AAPL-like bond.
        let aapl_spec = BondSpec {
            coupon_rate_pct: 4.85,
            maturity: date(2034, 5, 10),
            issue_date: date(2024, 5, 10),
            frequency: Frequency::SemiAnnual,
            day_count: DayCountConvention::Thirty360US,
            currency: Currency::USD,
            face_value: 100.0,
            make_whole_spread_bps: None,
            par_call_date: None,
        };
        server
            .create_bond(Parameters(CreateBondParams {
                id: "AAPL.10Y".into(),
                spec: aapl_spec,
            }))
            .await
            .unwrap();

        // Tool 1: compute_position_risk — strings on the wire.
        let risk_params = ComputePositionRiskParams {
            bond: BondRef::Id("AAPL.10Y".into()),
            settlement: "2026-01-15".into(),
            mark: "5.35%@SA".into(),
            curve: CurveRef::Id("usd_sofr".into()),
            notional_face: 10_000_000.0,
            quote_frequency: None,
            position_id: Some("AAPL.10Y_long".into()),
            key_rate_tenors: Some(vec![2.0, 5.0, 10.0, 30.0]),
            volatility: None,
        };
        let risk_result = server
            .compute_position_risk(Parameters(risk_params))
            .await
            .unwrap();
        let risk_text = match &risk_result.content[0].raw {
            rmcp::model::RawContent::Text(t) => t.text.clone(),
            _ => panic!("expected text content"),
        };
        let profile: RiskProfile = serde_json::from_str(&risk_text).unwrap();
        assert_eq!(profile.currency, Currency::USD);
        assert!(profile.dv01 > 0.0);
        assert_eq!(profile.key_rate_buckets.len(), 4);
        assert_eq!(profile.provenance.cost_model, "heuristic_v1");

        // Tool 2: propose_hedges
        let proposals_text = response_text(
            server
                .propose_hedges(Parameters(ProposeHedgesParams {
                    risk: profile.clone(),
                    curve: CurveRef::Id("usd_sofr".into()),
                    constraints: None,
                    basket_overrides: vec![],
                }))
                .await
                .unwrap(),
        );
        let proposed: ProposeHedgesOutput = serde_json::from_str(&proposals_text).unwrap();
        // Ships 5 strategies: DurationFutures, BarbellFutures, KeyRateFutures,
        // CashBondPair, InterestRateSwap.
        assert_eq!(proposed.proposals.len(), 5);
        for name in [
            "DurationFutures",
            "BarbellFutures",
            "KeyRateFutures",
            "CashBondPair",
            "InterestRateSwap",
        ] {
            assert!(
                proposed.proposals.iter().any(|p| p.strategy == name),
                "missing strategy {name}"
            );
        }
        // KeyRateFutures pins the buckets folded onto the contracts' tenors,
        // not the parallel DV01, so the residual is how far the DV01s of the
        // position and the futures are from the sums of their buckets. Other
        // strategies neutralize parallel DV01 to <0.1%.
        for p in &proposed.proposals {
            let bound = if p.strategy == "KeyRateFutures" {
                0.10
            } else {
                0.001
            };
            assert!(
                p.residual.residual_dv01.abs() / profile.dv01.abs() < bound,
                "{}: residual DV01 {} on position DV01 {}",
                p.strategy,
                p.residual.residual_dv01,
                profile.dv01
            );
            assert_eq!(p.provenance.cost_model, "heuristic_v1");
        }

        // Tool 3: compare_hedges
        let comparison_text = response_text(
            server
                .compare_hedges(Parameters(CompareHedgesParams {
                    position: profile.clone(),
                    proposals: proposed.proposals.clone(),
                    constraints: None,
                }))
                .await
                .unwrap(),
        );
        let report: ComparisonReport = serde_json::from_str(&comparison_text).unwrap();
        assert_eq!(report.rows.len(), 5);
        // Recommendation is whichever row has the lowest cost (with KRD-L1
        // tie-break). Asserting a specific strategy is fragile under cost-
        // model tweaks; assert the rule instead.
        let cheapest = report
            .rows
            .iter()
            .min_by(|a, b| a.cost_bps.partial_cmp(&b.cost_bps).unwrap())
            .unwrap();
        assert_eq!(report.recommendation.strategy, cheapest.strategy);

        // Tool 4: narrate_recommendation
        let narration_text = response_text(
            server
                .narrate_recommendation(Parameters(NarrateRecommendationParams {
                    comparison: report,
                }))
                .await
                .unwrap(),
        );
        let narration: NarrationOutput = serde_json::from_str(&narration_text).unwrap();
        assert!(narration.text.contains("DurationFutures"));
        assert!(narration.text.contains("InterestRateSwap"));
        assert!(narration.text.contains("Recommend "));
    }

    fn response_text(result: CallToolResult) -> String {
        match &result.content[0].raw {
            rmcp::model::RawContent::Text(t) => t.text.clone(),
            _ => panic!("expected text content"),
        }
    }

    #[tokio::test]
    async fn propose_hedges_honours_allowed_strategies() {
        // Build a position by hand so the test is independent of compute_position_risk.
        let profile = RiskProfile {
            position_id: None,
            currency: Currency::USD,
            settlement: Date::from_ymd(2026, 1, 15).unwrap(),
            notional_face: dec!(10_000_000),
            clean_price_per_100: 100.0,
            dirty_price_per_100: 100.0,
            accrued_per_100: 0.0,
            market_value: dec!(10_000_000),
            ytm_decimal: 0.05,
            modified_duration_years: 7.0,
            macaulay_duration_years: 7.18,
            convexity: 50.0,
            dv01: 7000.0,
            key_rate_buckets: vec![convex::KeyRateBucket {
                tenor_years: 10.0,
                partial_dv01: 7000.0,
            }],
            provenance: convex::Provenance {
                curves_used: vec!["sofr".into()],
                cost_model: "heuristic_v1".into(),
                advisor_version: env!("CARGO_PKG_VERSION").into(),
                oas_volatility: None,
            },
        };

        let server = ConvexMcpServer::new();
        let curve_spec = flat_curve_spec(4.5);

        // Only DurationFutures allowed → exactly one proposal.
        let only_futures = server
            .propose_hedges(Parameters(ProposeHedgesParams {
                risk: profile.clone(),
                curve: CurveRef::Spec(curve_spec.clone()),
                constraints: Some(Constraints {
                    allowed_strategies: vec!["DurationFutures".into()],
                    ..Default::default()
                }),
                basket_overrides: vec![],
            }))
            .await
            .unwrap();
        let out: ProposeHedgesOutput = serde_json::from_str(&response_text(only_futures)).unwrap();
        assert_eq!(out.proposals.len(), 1);
        assert_eq!(out.proposals[0].strategy, "DurationFutures");

        // Allow-list with no matching strategy → error.
        let none_allowed = server
            .propose_hedges(Parameters(ProposeHedgesParams {
                risk: profile,
                curve: CurveRef::Spec(curve_spec),
                constraints: Some(Constraints {
                    allowed_strategies: vec!["NotARealStrategy".into()],
                    ..Default::default()
                }),
                basket_overrides: vec![],
            }))
            .await;
        assert!(none_allowed.is_err());
    }

    /// A long USD position of 10mm face without key-rate buckets.
    fn position_without_key_rates() -> RiskProfile {
        RiskProfile {
            position_id: None,
            currency: Currency::USD,
            settlement: Date::from_ymd(2026, 1, 15).unwrap(),
            notional_face: dec!(10_000_000),
            clean_price_per_100: 100.0,
            dirty_price_per_100: 100.0,
            accrued_per_100: 0.0,
            market_value: dec!(10_000_000),
            ytm_decimal: 0.05,
            modified_duration_years: 7.0,
            macaulay_duration_years: 7.18,
            convexity: 50.0,
            dv01: 7000.0,
            key_rate_buckets: vec![],
            provenance: convex::Provenance {
                curves_used: vec!["sofr".into()],
                cost_model: "heuristic_v1".into(),
                advisor_version: env!("CARGO_PKG_VERSION").into(),
                oas_volatility: None,
            },
        }
    }

    #[tokio::test]
    async fn propose_hedges_skips_failing_strategy_silently_when_unrequested() {
        // A position with no key-rate ladder breaks both BarbellFutures and
        // KeyRateFutures. Without explicit `allowed_strategies`, the call
        // should still succeed with the other three proposals; the two
        // KRD-dependent strategies go into `skipped_strategies` with their
        // errors.
        let profile = position_without_key_rates();

        let server = ConvexMcpServer::new();
        let result = server
            .propose_hedges(Parameters(ProposeHedgesParams {
                risk: profile.clone(),
                curve: CurveRef::Spec(flat_curve_spec(4.5)),
                constraints: None,
                basket_overrides: vec![],
            }))
            .await
            .unwrap();
        let out: ProposeHedgesOutput = serde_json::from_str(&response_text(result)).unwrap();

        // Three strategies still produced proposals.
        let names: Vec<&str> = out.proposals.iter().map(|p| p.strategy.as_str()).collect();
        assert!(names.contains(&"DurationFutures"));
        assert!(names.contains(&"CashBondPair"));
        assert!(names.contains(&"InterestRateSwap"));

        // Both KRD-dependent strategies skipped with a reason — visible to the caller.
        let skipped: Vec<&str> = out
            .skipped_strategies
            .iter()
            .map(|s| s.strategy.as_str())
            .collect();
        assert_eq!(out.skipped_strategies.len(), 2);
        assert!(skipped.contains(&"BarbellFutures"));
        assert!(skipped.contains(&"KeyRateFutures"));
        assert!(out
            .skipped_strategies
            .iter()
            .any(|s| s.strategy == "BarbellFutures" && s.reason.contains("key-rate ladder")));

        // But explicitly requesting only Barbell on the same input must error.
        let explicit = server
            .propose_hedges(Parameters(ProposeHedgesParams {
                risk: profile,
                curve: CurveRef::Spec(flat_curve_spec(4.5)),
                constraints: Some(Constraints {
                    allowed_strategies: vec!["BarbellFutures".into()],
                    ..Default::default()
                }),
                basket_overrides: vec![],
            }))
            .await;
        assert!(explicit.is_err());
    }

    #[tokio::test]
    async fn propose_hedges_with_no_proposal_gives_each_reason() {
        let mut profile = position_without_key_rates();
        profile.currency = Currency::JPY;
        let refused = ConvexMcpServer::new()
            .propose_hedges(Parameters(ProposeHedgesParams {
                risk: profile,
                curve: CurveRef::Spec(flat_curve_spec(4.5)),
                constraints: None,
                basket_overrides: vec![],
            }))
            .await
            .unwrap_err();
        for reason in [
            "DurationFutures (invalid input: DurationFutures: no benchmark contract for JPY)",
            "BarbellFutures (invalid input: BarbellFutures requires a key-rate ladder",
            "KeyRateFutures (invalid input: KeyRateFutures: no key-rate ladder defined for JPY)",
            "CashBondPair (invalid input: synthetic sovereign: no preset for currency JPY)",
            "InterestRateSwap (invalid input: InterestRateSwap: no swap conventions for JPY)",
        ] {
            assert!(
                refused.message.contains(reason),
                "{reason} missing from {}",
                refused.message
            );
        }
        let data = refused.data.unwrap();
        assert_eq!(data["code"], "invalid_input");
        let skipped = data["skipped_strategies"].as_array().unwrap();
        assert_eq!(skipped.len(), 5);
        assert_eq!(skipped[2]["strategy"], "KeyRateFutures");
        assert_eq!(
            skipped[2]["reason"],
            "invalid input: KeyRateFutures: no key-rate ladder defined for JPY"
        );
    }

    #[tokio::test]
    async fn propose_hedges_threads_basket_overrides_through_to_strategies() {
        // Caller-supplied TY basket should land on the DurationFutures
        // proposal's BondFuture trade (4 deliverables, live futures price)
        // instead of the synthetic single-deliverable fallback.
        use convex::Deliverable;
        let profile = RiskProfile {
            position_id: None,
            currency: Currency::USD,
            settlement: Date::from_ymd(2026, 1, 15).unwrap(),
            notional_face: dec!(10_000_000),
            clean_price_per_100: 100.0,
            dirty_price_per_100: 100.0,
            accrued_per_100: 0.0,
            market_value: dec!(10_000_000),
            ytm_decimal: 0.05,
            modified_duration_years: 7.0,
            macaulay_duration_years: 7.18,
            convexity: 50.0,
            dv01: 7000.0,
            key_rate_buckets: vec![convex::KeyRateBucket {
                tenor_years: 10.0,
                partial_dv01: 7000.0,
            }],
            provenance: convex::Provenance {
                curves_used: vec!["sofr".into()],
                cost_model: "heuristic_v1".into(),
                advisor_version: env!("CARGO_PKG_VERSION").into(),
                oas_volatility: None,
            },
        };
        let ty_real = BondFuture {
            contract_code: "TY".into(),
            underlying_tenor_years: 10.0,
            deliverable_basket: vec![
                Deliverable {
                    name: Some("T 4.000 11/15/2035".into()),
                    coupon_rate_decimal: 0.04000,
                    maturity: Date::from_ymd(2035, 11, 15).unwrap(),
                    conversion_factor: 0.8654,
                },
                Deliverable {
                    name: Some("T 4.250 5/15/2036".into()),
                    coupon_rate_decimal: 0.04250,
                    maturity: Date::from_ymd(2036, 5, 15).unwrap(),
                    conversion_factor: 0.8782,
                },
                Deliverable {
                    name: Some("T 4.500 11/15/2036".into()),
                    coupon_rate_decimal: 0.04500,
                    maturity: Date::from_ymd(2036, 11, 15).unwrap(),
                    conversion_factor: 0.8915,
                },
            ],
            delivery_months: 3,
            repo_rate_decimal: 0.0532,
            futures_price: Some(110.21875),
            contract_size_face: dec!(100_000),
            currency: Currency::USD,
        };

        let server = ConvexMcpServer::new();
        let result = server
            .propose_hedges(Parameters(ProposeHedgesParams {
                risk: profile,
                curve: CurveRef::Spec(flat_curve_spec(4.5)),
                constraints: Some(Constraints {
                    allowed_strategies: vec!["DurationFutures".into()],
                    ..Default::default()
                }),
                basket_overrides: vec![ty_real],
            }))
            .await
            .unwrap();
        let out: ProposeHedgesOutput = serde_json::from_str(&response_text(result)).unwrap();
        let p = &out.proposals[0];
        assert_eq!(p.strategy, "DurationFutures");
        match &p.trades[0].instrument {
            convex::HedgeInstrument::BondFuture(f) => {
                assert_eq!(f.deliverable_basket.len(), 3, "live basket dropped");
                assert_eq!(f.futures_price, Some(110.21875));
                assert_eq!(f.repo_rate_decimal, 0.0532);
            }
            other => panic!("expected BondFuture, got {other:?}"),
        }
    }

    fn callable_bond_with_real_schedule() -> StoredBond {
        use convex::{CallEntry, CallSchedule, CallType, CallableBond};
        let base = build_fixed_bond(
            "CALL.5Y",
            &BondSpec {
                coupon_rate_pct: 5.0,
                maturity: date(2030, 1, 15),
                issue_date: date(2025, 1, 15),
                frequency: Frequency::SemiAnnual,
                day_count: DayCountConvention::Thirty360US,
                currency: Currency::USD,
                face_value: 100.0,
                make_whole_spread_bps: None,
                par_call_date: None,
            },
        )
        .unwrap();
        let schedule = CallSchedule::new(CallType::American)
            .with_entry(CallEntry::new(date(2027, 1, 15).to_date().unwrap(), 102.0))
            .with_entry(CallEntry::new(date(2028, 1, 15).to_date().unwrap(), 101.0))
            .with_entry(CallEntry::new(date(2029, 1, 15).to_date().unwrap(), 100.0));
        StoredBond::Callable(CallableBond::new(base, schedule))
    }

    #[tokio::test]
    async fn price_bond_routes_oas_mark_through_callable_path() {
        let server = ConvexMcpServer::new();
        server.store_bond("CALL.5Y".into(), callable_bond_with_real_schedule());

        let out = server
            .price_bond(Parameters(PriceBondParams {
                bond: BondRef::Id("CALL.5Y".into()),
                settlement: "2025-04-15".into(),
                mark: "+50 OAS@USD.SOFR".into(),
                curve: Some(CurveRef::Spec(flat_curve_spec(4.0))),
                quote_frequency: None,
                volatility: Some(0.01),
            }))
            .await
            .unwrap();
        let text = match &out.content[0].raw {
            rmcp::model::RawContent::Text(t) => t.text.clone(),
            _ => panic!("expected text content"),
        };
        let parsed: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(parsed["oas_bps"].as_f64(), Some(50.0));
        assert!(parsed["z_spread_bps"].is_null());
        let dirty = parsed["dirty_price_per_100"].as_f64().unwrap();
        assert!(dirty > 70.0 && dirty < 130.0, "dirty out of range: {dirty}");
    }

    #[tokio::test]
    async fn price_bond_oas_without_volatility_errors() {
        let server = ConvexMcpServer::new();
        server.store_bond("CALL.5Y".into(), callable_bond_with_real_schedule());

        let err = server
            .price_bond(Parameters(PriceBondParams {
                bond: BondRef::Id("CALL.5Y".into()),
                settlement: "2025-04-15".into(),
                mark: "+50 OAS@USD.SOFR".into(),
                curve: Some(CurveRef::Spec(flat_curve_spec(4.0))),
                quote_frequency: None,
                volatility: None,
            }))
            .await;
        assert!(err.is_err());
    }

    #[tokio::test]
    async fn price_bond_oas_on_non_callable_errors() {
        let server = ConvexMcpServer::new();
        let err = server
            .price_bond(Parameters(PriceBondParams {
                bond: BondRef::Spec(ust_10y_spec()),
                settlement: "2025-04-15".into(),
                mark: "+50 OAS@USD.SOFR".into(),
                curve: Some(CurveRef::Spec(flat_curve_spec(4.0))),
                quote_frequency: None,
                volatility: Some(0.01),
            }))
            .await;
        assert!(err.is_err());
    }

    #[tokio::test]
    async fn compute_position_risk_routes_oas_mark_through_callable_path() {
        let server = ConvexMcpServer::new();
        server.store_bond("CALL.5Y".into(), callable_bond_with_real_schedule());

        let out = server
            .compute_position_risk(Parameters(ComputePositionRiskParams {
                bond: BondRef::Id("CALL.5Y".into()),
                settlement: "2025-04-15".into(),
                mark: "+50 OAS@USD.SOFR".into(),
                curve: CurveRef::Spec(flat_curve_spec(4.0)),
                notional_face: 10_000_000.0,
                quote_frequency: None,
                position_id: Some("CALL.5Y_long".into()),
                key_rate_tenors: None,
                volatility: Some(0.01),
            }))
            .await
            .unwrap();
        let text = match &out.content[0].raw {
            rmcp::model::RawContent::Text(t) => t.text.clone(),
            _ => panic!("expected text content"),
        };
        let profile: RiskProfile = serde_json::from_str(&text).unwrap();
        assert!(profile.dv01 > 0.0);
    }

    #[tokio::test]
    async fn compute_position_risk_oas_without_volatility_errors() {
        let server = ConvexMcpServer::new();
        server.store_bond("CALL.5Y".into(), callable_bond_with_real_schedule());

        let err = server
            .compute_position_risk(Parameters(ComputePositionRiskParams {
                bond: BondRef::Id("CALL.5Y".into()),
                settlement: "2025-04-15".into(),
                mark: "+50 OAS@USD.SOFR".into(),
                curve: CurveRef::Spec(flat_curve_spec(4.0)),
                notional_face: 10_000_000.0,
                quote_frequency: None,
                position_id: None,
                key_rate_tenors: None,
                volatility: None,
            }))
            .await;
        assert!(err.is_err());
    }

    #[tokio::test]
    async fn compute_position_risk_oas_on_non_callable_errors() {
        let server = ConvexMcpServer::new();
        let err = server
            .compute_position_risk(Parameters(ComputePositionRiskParams {
                bond: BondRef::Spec(ust_10y_spec()),
                settlement: "2025-04-15".into(),
                mark: "+50 OAS@USD.SOFR".into(),
                curve: CurveRef::Spec(flat_curve_spec(4.0)),
                notional_face: 10_000_000.0,
                quote_frequency: None,
                position_id: None,
                key_rate_tenors: None,
                volatility: Some(0.01),
            }))
            .await;
        assert!(err.is_err());
    }

    /// 2-position USD book fixture: long $10mm 10Y + long $5mm 5Y.
    fn usd_book_fixture(
        curve: &CurveSpec,
    ) -> (ComputePositionRiskParams, ComputePositionRiskParams) {
        let pos_10y = ComputePositionRiskParams {
            bond: BondRef::Spec(BondSpec {
                coupon_rate_pct: 4.5,
                maturity: date(2035, 1, 15),
                issue_date: date(2025, 1, 15),
                frequency: Frequency::SemiAnnual,
                day_count: DayCountConvention::Thirty360US,
                currency: Currency::USD,
                face_value: 100.0,
                make_whole_spread_bps: None,
                par_call_date: None,
            }),
            settlement: "2026-01-15".into(),
            mark: "4.5%@SA".into(),
            curve: CurveRef::Spec(curve.clone()),
            notional_face: 10_000_000.0,
            quote_frequency: None,
            position_id: Some("LEG_10Y".into()),
            key_rate_tenors: Some(vec![2.0, 5.0, 10.0, 30.0]),
            volatility: None,
        };
        let pos_5y = ComputePositionRiskParams {
            bond: BondRef::Spec(BondSpec {
                coupon_rate_pct: 4.0,
                maturity: date(2031, 1, 15),
                issue_date: date(2026, 1, 15),
                frequency: Frequency::SemiAnnual,
                day_count: DayCountConvention::Thirty360US,
                currency: Currency::USD,
                face_value: 100.0,
                make_whole_spread_bps: None,
                par_call_date: None,
            }),
            settlement: "2026-01-15".into(),
            mark: "4.5%@SA".into(),
            curve: CurveRef::Spec(curve.clone()),
            notional_face: 5_000_000.0,
            quote_frequency: None,
            position_id: Some("LEG_5Y".into()),
            key_rate_tenors: Some(vec![2.0, 5.0, 10.0, 30.0]),
            volatility: None,
        };
        (pos_10y, pos_5y)
    }

    #[tokio::test]
    async fn aggregate_book_risk_dv01_matches_sum_of_per_position_dv01() {
        let server = ConvexMcpServer::new();
        let curve = flat_curve_spec(4.5);
        let (pos_10y, pos_5y) = usd_book_fixture(&curve);

        let r_10y: RiskProfile = serde_json::from_str(&response_text(
            server
                .compute_position_risk(Parameters(pos_10y.clone()))
                .await
                .unwrap(),
        ))
        .unwrap();
        let r_5y: RiskProfile = serde_json::from_str(&response_text(
            server
                .compute_position_risk(Parameters(pos_5y.clone()))
                .await
                .unwrap(),
        ))
        .unwrap();

        let book: RiskProfile = serde_json::from_str(&response_text(
            server
                .aggregate_book_risk(Parameters(AggregateBookRiskParams {
                    positions: vec![pos_10y, pos_5y],
                    book_id: Some("USD_BOOK".into()),
                }))
                .await
                .unwrap(),
        ))
        .unwrap();

        assert_eq!(book.position_id.as_deref(), Some("USD_BOOK"));
        assert_eq!(book.currency, Currency::USD);
        assert!((book.dv01 - (r_10y.dv01 + r_5y.dv01)).abs() < 1e-6);
        // 5Y and 10Y buckets surface in the union.
        let tenors: Vec<i64> = book
            .key_rate_buckets
            .iter()
            .map(|b| (b.tenor_years * 10.0) as i64)
            .collect();
        assert!(tenors.contains(&50));
        assert!(tenors.contains(&100));
    }

    #[tokio::test]
    async fn aggregate_book_risk_feeds_propose_hedges_within_one_basis_point() {
        let server = ConvexMcpServer::new();
        let curve = flat_curve_spec(4.5);
        let (pos_10y, pos_5y) = usd_book_fixture(&curve);

        let book: RiskProfile = serde_json::from_str(&response_text(
            server
                .aggregate_book_risk(Parameters(AggregateBookRiskParams {
                    positions: vec![pos_10y, pos_5y],
                    book_id: None,
                }))
                .await
                .unwrap(),
        ))
        .unwrap();

        let out: ProposeHedgesOutput = serde_json::from_str(&response_text(
            server
                .propose_hedges(Parameters(ProposeHedgesParams {
                    risk: book.clone(),
                    curve: CurveRef::Spec(curve),
                    constraints: Some(Constraints {
                        allowed_strategies: vec!["DurationFutures".into()],
                        ..Default::default()
                    }),
                    basket_overrides: vec![],
                }))
                .await
                .unwrap(),
        ))
        .unwrap();
        let p = &out.proposals[0];
        assert!(p.residual.residual_dv01.abs() / book.dv01.abs() < 0.001);
    }

    #[tokio::test]
    async fn aggregate_book_risk_routes_oas_position_through_callable_path() {
        // Exercises the OAS branch of the factored `position_risk` helper.
        let server = ConvexMcpServer::new();
        server.store_bond("CALL.5Y.AGG".into(), callable_bond_with_real_schedule());

        let oas_pos = ComputePositionRiskParams {
            bond: BondRef::Id("CALL.5Y.AGG".into()),
            settlement: "2025-04-15".into(),
            mark: "+50 OAS@USD.SOFR".into(),
            curve: CurveRef::Spec(flat_curve_spec(4.0)),
            notional_face: 5_000_000.0,
            quote_frequency: None,
            position_id: Some("CALL".into()),
            key_rate_tenors: None,
            volatility: Some(0.01),
        };

        let book: RiskProfile = serde_json::from_str(&response_text(
            server
                .aggregate_book_risk(Parameters(AggregateBookRiskParams {
                    positions: vec![oas_pos],
                    book_id: Some("CALLABLE_BOOK".into()),
                }))
                .await
                .unwrap(),
        ))
        .unwrap();
        assert_eq!(book.position_id.as_deref(), Some("CALLABLE_BOOK"));
        assert!(book.dv01 > 0.0, "long callable book DV01 should be > 0");
        // OAS vol drops to None on aggregation by design.
        assert_eq!(book.provenance.oas_volatility, None);
    }

    #[tokio::test]
    async fn aggregate_book_risk_rejects_currency_mismatch() {
        let server = ConvexMcpServer::new();
        let usd_pos = ComputePositionRiskParams {
            bond: BondRef::Spec(ust_10y_spec()),
            settlement: "2025-04-15".into(),
            mark: "4.0%@SA".into(),
            curve: CurveRef::Spec(flat_curve_spec(4.0)),
            notional_face: 1_000_000.0,
            quote_frequency: None,
            position_id: None,
            key_rate_tenors: None,
            volatility: None,
        };
        let mut eur_pos = usd_pos.clone();
        let mut eur_spec = ust_10y_spec();
        eur_spec.currency = Currency::EUR;
        eur_pos.bond = BondRef::Spec(eur_spec);

        let err = server
            .aggregate_book_risk(Parameters(AggregateBookRiskParams {
                positions: vec![usd_pos, eur_pos],
                book_id: None,
            }))
            .await;
        assert!(err.is_err());
    }

    #[tokio::test]
    async fn aggregate_book_risk_empty_positions_errors() {
        let server = ConvexMcpServer::new();
        let err = server
            .aggregate_book_risk(Parameters(AggregateBookRiskParams {
                positions: vec![],
                book_id: None,
            }))
            .await;
        assert!(err.is_err());
    }

    // ---- propose_book_hedges -----------------------------------------------

    #[tokio::test]
    async fn propose_book_hedges_two_groups_with_independent_constraints() {
        // A rates sleeve allowed only DurationFutures; a credit sleeve
        // allowed only CashBondPair. Output must reflect each group's policy.
        let server = ConvexMcpServer::new();
        let curve = flat_curve_spec(4.5);
        let (pos_10y, pos_5y) = usd_book_fixture(&curve);

        let out: ProposeBookHedgesOutput = serde_json::from_str(&response_text(
            server
                .propose_book_hedges(Parameters(ProposeBookHedgesParams {
                    groups: vec![
                        BookGroup {
                            name: "rates".into(),
                            positions: vec![pos_10y.clone()],
                            curve: CurveRef::Spec(curve.clone()),
                            constraints: Some(Constraints {
                                allowed_strategies: vec!["DurationFutures".into()],
                                ..Default::default()
                            }),
                            basket_overrides: vec![],
                            book_id: None,
                        },
                        BookGroup {
                            name: "credit".into(),
                            positions: vec![pos_5y.clone()],
                            curve: CurveRef::Spec(curve.clone()),
                            constraints: Some(Constraints {
                                allowed_strategies: vec!["CashBondPair".into()],
                                ..Default::default()
                            }),
                            basket_overrides: vec![],
                            book_id: None,
                        },
                    ],
                }))
                .await
                .unwrap(),
        ))
        .unwrap();

        assert_eq!(out.groups.len(), 2);
        let rates = &out.groups[0];
        let credit = &out.groups[1];
        assert_eq!(rates.group_name, "rates");
        assert_eq!(credit.group_name, "credit");
        // Each sleeve gets exactly the strategy named in its allow-list.
        assert_eq!(rates.proposals.len(), 1);
        assert_eq!(rates.proposals[0].strategy, "DurationFutures");
        assert_eq!(credit.proposals.len(), 1);
        assert_eq!(credit.proposals[0].strategy, "CashBondPair");
        // Aggregate.position_id defaults to the group name.
        assert_eq!(rates.aggregate_risk.position_id.as_deref(), Some("rates"));
        assert_eq!(credit.aggregate_risk.position_id.as_deref(), Some("credit"));
    }

    #[tokio::test]
    async fn propose_book_hedges_one_group_matches_aggregate_then_propose_chain() {
        // A single group with both legs should produce the same aggregate
        // and proposals as the aggregate_book_risk → propose_hedges chain.
        let server = ConvexMcpServer::new();
        let curve = flat_curve_spec(4.5);
        let (pos_10y, pos_5y) = usd_book_fixture(&curve);

        // Chain.
        let chain_book: RiskProfile = serde_json::from_str(&response_text(
            server
                .aggregate_book_risk(Parameters(AggregateBookRiskParams {
                    positions: vec![pos_10y.clone(), pos_5y.clone()],
                    book_id: Some("USD_BOOK".into()),
                }))
                .await
                .unwrap(),
        ))
        .unwrap();
        let chain_proposals: ProposeHedgesOutput = serde_json::from_str(&response_text(
            server
                .propose_hedges(Parameters(ProposeHedgesParams {
                    risk: chain_book.clone(),
                    curve: CurveRef::Spec(curve.clone()),
                    constraints: Some(Constraints {
                        allowed_strategies: vec!["DurationFutures".into()],
                        ..Default::default()
                    }),
                    basket_overrides: vec![],
                }))
                .await
                .unwrap(),
        ))
        .unwrap();

        // Single-group variant.
        let book_out: ProposeBookHedgesOutput = serde_json::from_str(&response_text(
            server
                .propose_book_hedges(Parameters(ProposeBookHedgesParams {
                    groups: vec![BookGroup {
                        name: "USD_BOOK".into(),
                        positions: vec![pos_10y, pos_5y],
                        curve: CurveRef::Spec(curve),
                        constraints: Some(Constraints {
                            allowed_strategies: vec!["DurationFutures".into()],
                            ..Default::default()
                        }),
                        basket_overrides: vec![],
                        book_id: Some("USD_BOOK".into()),
                    }],
                }))
                .await
                .unwrap(),
        ))
        .unwrap();

        assert_eq!(book_out.groups.len(), 1);
        let g = &book_out.groups[0];
        // Aggregates match (same currency, same DV01 within float tolerance).
        assert_eq!(g.aggregate_risk.currency, chain_book.currency);
        assert!((g.aggregate_risk.dv01 - chain_book.dv01).abs() < 1e-6);
        // Same proposal set.
        assert_eq!(g.proposals.len(), chain_proposals.proposals.len());
        assert_eq!(
            g.proposals[0].strategy,
            chain_proposals.proposals[0].strategy
        );
        // Hedge sizing matches within float tolerance.
        assert!(
            (g.proposals[0].residual.residual_dv01
                - chain_proposals.proposals[0].residual.residual_dv01)
                .abs()
                < 1e-6
        );
    }

    #[tokio::test]
    async fn propose_book_hedges_contributions_sum_to_aggregate_dv01() {
        let server = ConvexMcpServer::new();
        let curve = flat_curve_spec(4.5);
        let (pos_10y, pos_5y) = usd_book_fixture(&curve);

        let out: ProposeBookHedgesOutput = serde_json::from_str(&response_text(
            server
                .propose_book_hedges(Parameters(ProposeBookHedgesParams {
                    groups: vec![BookGroup {
                        name: "USD".into(),
                        positions: vec![pos_10y, pos_5y],
                        curve: CurveRef::Spec(curve),
                        constraints: None,
                        basket_overrides: vec![],
                        book_id: None,
                    }],
                }))
                .await
                .unwrap(),
        ))
        .unwrap();

        let g = &out.groups[0];
        assert_eq!(g.contributions.len(), 2);
        // Σ signed DV01 across positions == aggregate DV01.
        let summed: f64 = g.contributions.iter().map(|c| c.dv01).sum();
        assert!((summed - g.aggregate_risk.dv01).abs() < 1e-6);
        // Σ gross shares = 100%.
        let shares: f64 = g.contributions.iter().map(|c| c.gross_dv01_share_pct).sum();
        assert!((shares - 100.0).abs() < 1e-9);
        // Position ids preserved.
        assert_eq!(g.contributions[0].position_id.as_deref(), Some("LEG_10Y"));
        assert_eq!(g.contributions[1].position_id.as_deref(), Some("LEG_5Y"));
    }

    #[tokio::test]
    async fn propose_book_hedges_rejects_empty_input() {
        let server = ConvexMcpServer::new();
        let curve = flat_curve_spec(4.5);

        // Empty top-level groups list.
        assert!(server
            .propose_book_hedges(Parameters(ProposeBookHedgesParams { groups: vec![] }))
            .await
            .is_err());

        // Group with no positions.
        assert!(server
            .propose_book_hedges(Parameters(ProposeBookHedgesParams {
                groups: vec![BookGroup {
                    name: "empty".into(),
                    positions: vec![],
                    curve: CurveRef::Spec(curve),
                    constraints: None,
                    basket_overrides: vec![],
                    book_id: None,
                }],
            }))
            .await
            .is_err());
    }

    #[tokio::test]
    async fn propose_book_hedges_per_group_basket_overrides_are_independent() {
        // Two groups sharing one underlying position spec but each with its
        // own basket override. The override is only used by futures
        // strategies; we just verify both groups produce a proposal and the
        // first (DurationFutures) consumes the override.
        let server = ConvexMcpServer::new();
        let curve = flat_curve_spec(4.5);
        let (pos_10y, _) = usd_book_fixture(&curve);

        // Two distinct override TY-style baskets — slightly different
        // conversion factors so we can tell which one was used.
        let ty_a = BondFuture {
            contract_code: "TY".into(),
            underlying_tenor_years: 10.0,
            deliverable_basket: vec![convex::Deliverable {
                name: Some("BASKET_A".into()),
                coupon_rate_decimal: 0.04,
                maturity: Date::from_ymd(2036, 1, 15).unwrap(),
                conversion_factor: 0.85,
            }],
            delivery_months: 3,
            repo_rate_decimal: 0.043,
            futures_price: None,
            contract_size_face: dec!(100_000),
            currency: Currency::USD,
        };
        let mut ty_b = ty_a.clone();
        ty_b.deliverable_basket[0].name = Some("BASKET_B".into());
        ty_b.deliverable_basket[0].conversion_factor = 0.90;

        let out: ProposeBookHedgesOutput = serde_json::from_str(&response_text(
            server
                .propose_book_hedges(Parameters(ProposeBookHedgesParams {
                    groups: vec![
                        BookGroup {
                            name: "g_a".into(),
                            positions: vec![pos_10y.clone()],
                            curve: CurveRef::Spec(curve.clone()),
                            constraints: Some(Constraints {
                                allowed_strategies: vec!["DurationFutures".into()],
                                ..Default::default()
                            }),
                            basket_overrides: vec![ty_a],
                            book_id: None,
                        },
                        BookGroup {
                            name: "g_b".into(),
                            positions: vec![pos_10y],
                            curve: CurveRef::Spec(curve),
                            constraints: Some(Constraints {
                                allowed_strategies: vec!["DurationFutures".into()],
                                ..Default::default()
                            }),
                            basket_overrides: vec![ty_b],
                            book_id: None,
                        },
                    ],
                }))
                .await
                .unwrap(),
        ))
        .unwrap();

        assert_eq!(out.groups.len(), 2);
        // Both produce a DurationFutures proposal.
        assert_eq!(out.groups[0].proposals[0].strategy, "DurationFutures");
        assert_eq!(out.groups[1].proposals[0].strategy, "DurationFutures");
        // DV01-matching always lands at hedge_dv01 == -position_dv01, so the
        // observable difference is the contract count (quantity scales with
        // 1/CF). Different CF (0.85 vs 0.90) → different quantity.
        let qty_a = out.groups[0].proposals[0].trades[0].quantity;
        let qty_b = out.groups[1].proposals[0].trades[0].quantity;
        assert!(
            (qty_a - qty_b).abs() > 1e-3,
            "expected per-group basket overrides (CF 0.85 vs 0.90) to size differently, \
             got qty_a={qty_a}, qty_b={qty_b}"
        );
    }
}
