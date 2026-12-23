//! The level stage: a stored fixed bullet or sinking-fund bond quoted by a yield or a
//! spread is priced from its level, and the bond's model then values that price as it
//! values any other. A sinking-fund bond's price is quoted per 100 current face and valued
//! per 100 original face: a quoted price is multiplied by its factor at settlement
//! ([`per_original_face`]).
//!
//! The stage adds no formula. It selects the mark a rule names and the benchmark
//! securities a spread is quoted to, and the price comes from
//! `convex_analytics::bond_quote::price_from_level`, the definitions the router publishes,
//! so a yield or Z-spread priced here is the one the router reports back. A benchmark
//! spread is over the one security its tenor names; the router's G-spread is over the
//! whole set. A benchmark security's yield is its street yield at its clean price mid:
//! in a snapshot, from its quote in that snapshot ([`price_in_snapshot`]); at request
//! time, from the Live runtime's record of it, since quotes are not stored
//! ([`live_clean_price_mid`]). At request time a rule's width widens what it quotes, and
//! each side is priced as the mid is ([`BidAsk`]); Live publishes mid measures only. The
//! calculator prices a level by any method, mid only, against the set the rule names
//! ([`price_by_method`]).
#![forbid(unsafe_code)]
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use convex_analytics::{
    bond_quote::{
        government_curve, price_from_level, BenchmarkTenor, BondCurves, GSpreadBenchmark,
    },
    dto::GovernmentCurveSpec,
    spreads::{
        CrossCurrencyYieldYieldAssetSwap, DatedSwapRate, GovernmentBenchmark, GovernmentCurve,
        ParParAssetSwap, ProceedsAssetSwap, SecurityId, Sovereign, YieldYieldAssetSwap,
    },
};
use convex_bonds::prelude::{Bond, FixedRateBond};
use convex_bonds::types::Tenor;
use convex_core::{
    contracts::{
        ErrorCode, InstrumentId, MeasureValue, ReferenceDataId, SnapshotId, UtcTimestamp,
        ValuationSubject, Version,
    },
    types::{
        Compounding, Mark, PriceKind, QuoteWidth, QuoteWidthError, Spread, SpreadType, WidthFactor,
        WidthSchedule, Yield,
    },
    Currency, Date,
};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use std::collections::HashMap;
use std::ops::RangeInclusive;
use std::sync::{Arc, Mutex};

use crate::calendars::{ResolvedCalendar, ResolvedCalendars};
use crate::curve_builder::BuiltCurve;
use crate::perpetual_valuation::PerpetualValuation;
use crate::ports::{
    level_pricing::{
        is_level_priced, is_plain_bullet, is_quoted_two_way, tenor_months, BenchmarkSecurity,
        PricingMethod, ResolvedPricingRule, TenorBasis, WIDTH_NEEDS_TWO_WAY,
    },
    quote_event::{QuoteField, QuoteInput},
    reference_data::BondReferenceData,
    reference_master::{is_mandatory_sinker, ResolvedBondReference},
    runtime::PublishedValuation,
    snapshot::MarketSnapshot,
    storage::BidAskSpreadConfig,
};
use crate::pricing_router::{
    with_fixed_cash, CrossCurrencyBasisInput, DatedSwapInput, FixedCashBond, GSpreadSet,
    PricingInput, PricingRouter,
};
use crate::runtime::accepted;
use convex_analytics::workflow::PerpetualWorkout;

/// Why a rule that quotes a level or names a benchmark set does not price a bond.
const NOT_LEVEL_PRICED: &str =
    "only a fixed bullet or a sinking-fund bond is priced from a level or against a benchmark set";
/// The stage's model id, recorded beside a level-priced result.
pub const LEVEL_PRICE_MODEL: &str = "convex-level-price-v1";
/// A yield level is a decimal from -10% to 100%. A yield sent in percent (6.12 for
/// 6.12%) is outside it and refused, not priced at 612%.
const YIELD_LEVEL_RANGE: RangeInclusive<Decimal> = dec!(-0.1)..=dec!(1);
/// A spread level is from -2,000 to 20,000 basis points.
const SPREAD_LEVEL_RANGE_BPS: RangeInclusive<Decimal> = dec!(-2000)..=dec!(20000);
/// A discount margin is from -2,000 to 5,000 basis points, within the margin inverse's
/// ±5,000 bp domain, so the price at a margin solves back to it.
pub(crate) const DISCOUNT_MARGIN_LEVEL_RANGE_BPS: RangeInclusive<Decimal> =
    dec!(-2000)..=dec!(5000);
/// An OAS is from -500 to 5,000 basis points, the bracket of the OAS inverse
/// (`optional_valuation`'s `OAS_SOLVE`), so the price at an OAS solves back to it.
pub(crate) const OAS_LEVEL_RANGE_BPS: RangeInclusive<Decimal> = dec!(-500)..=dec!(5000);
/// Benchmark yields a [`BenchmarkYieldCache`] keeps; it starts again when full.
const MAX_SOLVED_YIELDS: usize = 4_096;

/// Why a level was not priced. Nothing is substituted.
#[derive(Debug, Clone, thiserror::Error)]
pub enum LevelError {
    /// The request or the stored rule is not one the stage prices.
    #[error("{0}")]
    Refused(String),
    /// A benchmark security has no usable Live price. The message names it by its tenor
    /// in the set, not its instrument: a caller may be entitled to the bond and not to
    /// the benchmarks, and a refusal is not checked against entitlements.
    #[error("the {tenor} benchmark has no usable Live price: {reason}")]
    BenchmarkUnavailable {
        /// The security's tenor in the set.
        tenor: String,
        /// The security's instrument, for the engine's callers and logs; not in the
        /// message.
        instrument_id: InstrumentId,
        /// Why its Live record cannot be read.
        reason: &'static str,
    },
    /// The bond's terms or conventions are ones the model does not value.
    #[error("{0}")]
    Unsupported(String),
    /// The pure crates could not price the level.
    #[error("the level could not be priced: {0}")]
    Analytics(String),
    /// A rule, set or security could not be read.
    #[error(transparent)]
    Reference(#[from] crate::ports::reference_repository::ReferenceError),
    /// A swap a yield-yield level is quoted over, the dated swap or the cross-currency basis
    /// swap, is not priced.
    #[error("{message}")]
    SwapRefused {
        /// Why, as the swap's own measures fail.
        code: ErrorCode,
        /// What could not be read or priced.
        message: String,
    },
}

impl LevelError {
    /// The canonical code a valuation records for this refusal.
    pub fn error_code(&self) -> ErrorCode {
        match self {
            Self::Refused(_) | Self::Reference(_) => ErrorCode::InvalidInput,
            Self::BenchmarkUnavailable { .. } => ErrorCode::MissingMarketData,
            Self::Unsupported(_) => ErrorCode::UnsupportedConvention,
            Self::Analytics(_) => ErrorCode::SolverLimit,
            Self::SwapRefused { code, .. } => *code,
        }
    }
}

/// One security of a benchmark set as the stage read it.
#[derive(Debug, Clone)]
pub struct BenchmarkQuote {
    /// The set's entry: its tenor, instrument and pinned version.
    pub security: BenchmarkSecurity,
    /// Its terms at that version.
    pub bond: BondReferenceData,
    /// The calendar its terms name, at the version read for it.
    pub calendar: Arc<ResolvedCalendar>,
    /// Its clean price mid in the Live record read.
    pub clean_price_mid: Decimal,
    /// The Live snapshot that record valued.
    pub snapshot_id: SnapshotId,
}

/// A benchmark set in force and each of its securities as read, in the set's order.
#[derive(Debug, Clone)]
pub struct BenchmarkSetQuotes {
    /// The set's id.
    pub benchmark_set_id: ReferenceDataId,
    /// Its version in force.
    pub version: Version,
    /// Each security, in the set's order.
    pub quotes: Vec<BenchmarkQuote>,
}

/// A bond's pricing rule, as pinned with its reference, its width at that version, and,
/// when it names one, its benchmark set as read at the same cutoff.
#[derive(Debug, Clone)]
pub struct PricingRuleInForce {
    /// The rule's pin: its version, method and set.
    pub rule: ResolvedPricingRule,
    /// The rule's two-way width at the pinned version. It is read at request time and not
    /// pinned, since Live publishes mid measures only, and not read for a route that
    /// quotes mid only.
    pub width: Option<WidthSchedule>,
    /// The set the rule names, as read; shared by every bond of one request quoted to it.
    pub benchmark_set: Option<Arc<BenchmarkSetQuotes>>,
}

/// The benchmark sets one request has read, by id, failures included, so a batch reads
/// each set and its securities' Live prices once. It holds at most one entry for each
/// bond the request prices.
#[derive(Debug, Default)]
pub(crate) struct BenchmarkSetReads(
    HashMap<ReferenceDataId, Result<Arc<BenchmarkSetQuotes>, LevelError>>,
);

impl BenchmarkSetReads {
    /// The set `id` as this request read it, if it has.
    pub(crate) fn get(
        &self,
        id: &ReferenceDataId,
    ) -> Option<Result<Arc<BenchmarkSetQuotes>, LevelError>> {
        self.0.get(id).cloned()
    }

    /// Keep what reading `id` gave, and return it.
    pub(crate) fn keep(
        &mut self,
        id: ReferenceDataId,
        read: Result<BenchmarkSetQuotes, LevelError>,
    ) -> Result<Arc<BenchmarkSetQuotes>, LevelError> {
        let read = read.map(Arc::new);
        self.0.insert(id, read.clone());
        read
    }
}

/// A security's clean price mid in its Live record, and the snapshot that record valued.
#[derive(Debug, Clone)]
pub struct LivePrice {
    /// The clean price mid.
    pub clean_price_mid: Decimal,
    /// The Live snapshot valued.
    pub snapshot_id: SnapshotId,
}

/// The clean price mid of a benchmark security in its Live record, read at `known_at`.
/// The record must value the version the set pins, be no newer than the cutoff, still be
/// live, be of a quality the books accept from Live results (`Valid`, or `Demo` when the
/// configuration accepts demonstration data), and carry a clean price: a partial result
/// carrying one is used, and a failed result carries none.
pub fn live_clean_price_mid(
    record: Option<&PublishedValuation>,
    security: &BenchmarkSecurity,
    known_at: UtcTimestamp,
    accepts_demo: bool,
) -> Result<LivePrice, LevelError> {
    live_price(
        record,
        &security.instrument_id,
        security.version,
        known_at,
        accepts_demo,
    )
    .map_err(|reason| benchmark_unavailable(security, reason))
}

/// The clean price mid in a bond's Live record, read at `known_at` as
/// [`live_clean_price_mid`] reads a benchmark's. The refusal says why.
pub fn live_price(
    record: Option<&PublishedValuation>,
    instrument_id: &InstrumentId,
    version: Version,
    known_at: UtcTimestamp,
    accepts_demo: bool,
) -> Result<LivePrice, &'static str> {
    let record = live_record(record, instrument_id, version, known_at, accepts_demo)?;
    let envelope = &record.result;
    let clean_price_mid = envelope
        .results()
        .iter()
        .find(|(measure, _)| measure.as_str() == "clean_price_mid")
        .and_then(|(_, result)| match &result.value {
            MeasureValue::Price(price) => Some(price.value().decimal()),
            _ => None,
        })
        .ok_or("its Live record has no clean price")?;
    Ok(LivePrice {
        clean_price_mid,
        snapshot_id: envelope.snapshot_id().clone(),
    })
}

/// The quote a bond's Live record was valued from, read at `known_at` as
/// [`live_clean_price_mid`] reads a benchmark's: the record must value `version`, be no
/// newer than the cutoff, still be live and be of an accepted quality. A record valued
/// from no quote, such as a refused bond's, has none. The refusal says why.
pub fn live_quote_input<'a>(
    record: Option<&'a PublishedValuation>,
    instrument_id: &InstrumentId,
    version: Version,
    known_at: UtcTimestamp,
    accepts_demo: bool,
) -> Result<&'a QuoteInput, &'static str> {
    live_record(record, instrument_id, version, known_at, accepts_demo)?
        .quote_input
        .as_ref()
        .ok_or("its Live record was valued from no quote")
}

/// `record` as the Live record of `instrument_id` at `version` read at `known_at`, or why
/// it cannot be read so.
fn live_record<'a>(
    record: Option<&'a PublishedValuation>,
    instrument_id: &InstrumentId,
    version: Version,
    known_at: UtcTimestamp,
    accepts_demo: bool,
) -> Result<&'a PublishedValuation, &'static str> {
    let record = record.ok_or("the Live runtime does not value it")?;
    let envelope = &record.result;
    let provenance = envelope.provenance();
    match &provenance.subject {
        ValuationSubject::InstrumentVersion {
            instrument_id: valued,
            version: valued_version,
        } if valued == instrument_id && *valued_version == version => {}
        _ => return Err("the Live runtime values another version of it"),
    }
    if provenance.known_at > known_at {
        return Err("its Live price is newer than the cutoff, and Live prices are not stored");
    }
    if !accepted(envelope.quality(), accepts_demo)
        || record
            .live_valid_until
            .is_some_and(|until| until <= known_at)
    {
        return Err("its Live price is stale or not accepted");
    }
    Ok(record)
}

/// What a request quotes: a clean price, a level in the rule's unit (a decimal yield, or
/// basis points of spread), or an OAS whatever the rule quotes.
#[derive(Debug, Clone, Copy)]
pub enum QuotedInput {
    /// A clean price per 100 face.
    Price(Decimal),
    /// A level in the rule's unit.
    Level(Decimal),
    /// An OAS in basis points for a callable the HW1F model values, whatever its rule
    /// quotes it by, or none.
    Oas(Decimal),
}

impl QuotedInput {
    /// `value` as a bond quoted by `method` quotes it: a level, or a price.
    pub fn quoted_by(method: &PricingMethod, value: Decimal) -> Self {
        if method.is_level() {
            Self::Level(value)
        } else {
            Self::Price(value)
        }
    }
}

/// The yield of the benchmark a spread was quoted to: the yield the spread is added to.
#[derive(Debug, Clone)]
pub struct BenchmarkYield {
    /// Its tenor, as the set labels it.
    pub tenor: String,
    /// Its instrument.
    pub instrument_id: InstrumentId,
    /// Its yield to maturity at the request's settlement, compounded semi-annually, as
    /// a decimal: its street yield for a semi-annual Treasury, converted for a security
    /// paying at another frequency.
    pub ytm: f64,
}

/// The two-way a quote carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BidAsk {
    /// The configuration's percent-of-price width: a bond quoted two-way by price whose
    /// rule, if it has one, sets no width. A bond quoted mid only takes none.
    ConfigurationWidth,
    /// The rule's width, applied to what the rule quotes.
    RuleWidth(TwoWay),
    /// No two-way: a level-quoted bond whose rule sets no width, or one sent a price.
    MidOnly,
}

impl BidAsk {
    /// Give the router's `input` this two-way, and only it: the rule's sides as its bid
    /// and ask prices, `configured` (the configuration's percent-of-price width) for a
    /// bond quoted two-way, or neither. Any bid, ask or width the input held is replaced.
    pub fn apply(self, input: &mut PricingInput, configured: Option<&BidAskSpreadConfig>) {
        let (bid, ask, width) = match self {
            Self::ConfigurationWidth => (
                None,
                None,
                configured
                    .filter(|_| is_quoted_two_way(&input.bond))
                    .cloned(),
            ),
            Self::RuleWidth(two_way) => (
                Some(two_way.clean_price_bid),
                Some(two_way.clean_price_ask),
                None,
            ),
            Self::MidOnly => (None, None, None),
        };
        input.market_price_bid = bid;
        input.market_price_ask = ask;
        input.bid_ask_config = width;
    }
}

/// A two-way at a rule's width: each side's level in the rule's unit (a clean price, a
/// decimal yield or basis points of spread) and the clean price it gives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TwoWay {
    /// The width applied: the first size bucket's for a request, which carries no trade
    /// size; for a trade, its size bucket's scaled by its client's tier.
    pub width: QuoteWidth,
    /// The bid's level.
    pub bid_level: Decimal,
    /// The ask's level.
    pub ask_level: Decimal,
    /// The bid's clean price.
    pub clean_price_bid: Decimal,
    /// The ask's clean price.
    pub clean_price_ask: Decimal,
}

/// The clean price a quoted input gives under the bond's rule, and what the bond's model
/// reads beside it.
pub struct RulePricing {
    /// The clean price mid the model values.
    pub clean_price_mid: Decimal,
    /// The two-way the quote carries.
    pub bid_ask: BidAsk,
    /// The set's securities, for the G-spread, and where it reads them, when the rule
    /// names a set and the G-spread reads it within the set's maturities.
    pub g_spread_set: Option<GSpreadSet>,
    /// Why no G-spread is published although the rule names a set.
    pub g_spread_refused: Option<&'static str>,
    /// The benchmark a spread was quoted to.
    pub benchmark: Option<BenchmarkYield>,
    /// A sinking-fund bond's factor at settlement, by which its quoted price per 100
    /// current face became the clean price per 100 original face.
    pub factor: Option<Decimal>,
}

impl RulePricing {
    /// `clean_price`, per 100 original face, per 100 current face: over a sinking-fund
    /// bond's factor, and as given for any other bond.
    pub fn per_current_face(&self, clean_price: Decimal) -> Result<Decimal, LevelError> {
        match self.factor {
            Some(factor) => clean_price
                .checked_div(factor)
                .map(|price| price.normalize())
                .ok_or_else(|| refused("the price per current face overflows")),
            None => Ok(clean_price),
        }
    }
}

/// Each benchmark security's street yield, solved once for each settlement and clean
/// price mid and shared by every bond quoted to it: a benchmark tick re-solves each of its
/// securities once, however many bonds it reprices. The engine keeps one for request-time
/// quotes, and each runtime's valuator one for its ticks.
/// It holds at most 4,096 yields and starts again when full.
#[derive(Debug, Default)]
pub struct BenchmarkYieldCache {
    solved: Mutex<HashMap<SolvedYieldKey, Yield>>,
}

/// What a benchmark's street yield depends on.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct SolvedYieldKey {
    instrument_id: InstrumentId,
    version: Version,
    /// The bond version fixes the calendar it names; the version read of it may change.
    calendar_version: Version,
    settlement: Date,
    clean_price_mid: Decimal,
}

impl BenchmarkYieldCache {
    /// `benchmark`'s street yield at `settlement`, at its own coupon frequency.
    fn street_yield(
        &self,
        benchmark: &BenchmarkInput<'_>,
        settlement: Date,
    ) -> Result<Yield, LevelError> {
        let key = SolvedYieldKey {
            instrument_id: benchmark.security.instrument_id.clone(),
            version: benchmark.security.version,
            calendar_version: benchmark.calendar.pin().version,
            settlement,
            clean_price_mid: benchmark.clean_price_mid,
        };
        // A poisoned lock only loses the shared yields; each is solved again.
        if let Some(solved) = self
            .solved
            .lock()
            .ok()
            .and_then(|solved| solved.get(&key).copied())
        {
            return Ok(solved);
        }
        let fixed = fixed_rate_bond(benchmark.bond, benchmark.calendar.as_ref())?;
        let frequency = fixed.frequency();
        let ytm = convex_analytics::functions::yield_to_maturity(
            &fixed,
            settlement,
            benchmark.clean_price_mid,
            frequency,
        )
        .map_err(analytics_error)?
        .yield_value;
        let rate = Decimal::from_f64_retain(ytm)
            .ok_or_else(|| LevelError::Analytics("a benchmark yield is not finite".into()))?;
        let solved = Yield::new(rate, Compounding::from(frequency));
        if let Ok(mut yields) = self.solved.lock() {
            if yields.len() >= MAX_SOLVED_YIELDS {
                yields.clear();
            }
            yields.insert(key, solved);
        }
        Ok(solved)
    }
}

/// What a level is quoted over: the configured curve a constant spread is over, or the
/// dated swap a yield-yield asset swap spread is taken against, with the basis swap a
/// cross-currency one adds, each priced to the bond's maturity at its settlement. A method
/// reading none of them takes none.
#[derive(Debug, Clone, Copy, Default)]
pub struct QuotedOver<'a> {
    /// The curve of the method's [`PricingMethod::spread_curve`].
    pub curve: Option<&'a BuiltCurve>,
    /// The configuration's dated swap from the bond's settlement to its maturity, or why it
    /// could not be priced.
    pub dated_swap: Option<&'a DatedSwapInput>,
    /// The configuration's cross-currency basis swap over the same dates, or why it could
    /// not be priced.
    pub cross_currency_basis: Option<&'a CrossCurrencyBasisInput>,
}

impl<'a> QuotedOver<'a> {
    /// A spread over `curve`.
    pub fn curve(curve: Option<&'a BuiltCurve>) -> Self {
        Self {
            curve,
            ..Self::default()
        }
    }

    /// The dated swap a yield-yield level is taken against, or why it is refused.
    fn dated_swap_rate(&self) -> Result<&'a DatedSwapRate, LevelError> {
        match self.dated_swap {
            Some(DatedSwapInput::Priced { rate, .. }) => Ok(rate),
            Some(DatedSwapInput::Refused { code, message }) => Err(LevelError::SwapRefused {
                code: *code,
                message: message.clone(),
            }),
            None => Err(refused(
                "a yield-yield asset swap spread needs the configuration's dated swap",
            )),
        }
    }

    /// The par spread, a decimal, on the basis swap's funding leg that a cross-currency
    /// yield-yield level adds, or why it is refused.
    fn funding_leg_basis(&self) -> Result<f64, LevelError> {
        match self.cross_currency_basis {
            Some(CrossCurrencyBasisInput::Priced {
                funding_leg_basis, ..
            }) => Ok(*funding_leg_basis),
            Some(CrossCurrencyBasisInput::Refused { code, message }) => {
                Err(LevelError::SwapRefused {
                    code: *code,
                    message: message.clone(),
                })
            }
            None => Err(refused(
                "a cross-currency yield-yield asset swap spread needs the configuration's cross-currency basis swap",
            )),
        }
    }
}

/// Price `input` for `bond` under its rule, if it has one. With no rule the bond is quoted
/// by price, and a price is taken as given; under a rule a level is priced through
/// `price_from_level`. `quoted_over` is what the rule's method reads a level over: a
/// configured curve ([`PricingMethod::spread_curve`]), or the configuration's swaps to the
/// bond's maturity. A level or a set on anything but a fixed bullet is refused.
pub fn price_under_rule(
    bond: &BondReferenceData,
    calendar: &ResolvedCalendar,
    in_force: Option<&PricingRuleInForce>,
    input: QuotedInput,
    settlement: Date,
    quoted_over: QuotedOver<'_>,
    yields: &BenchmarkYieldCache,
) -> Result<RulePricing, LevelError> {
    price_sized(
        bond,
        calendar,
        in_force,
        input,
        None,
        settlement,
        quoted_over,
        yields,
    )
}

/// A trade's size and its client's tier: the size picks the bucket of the rule's width
/// schedule, and the tier's factor scales that bucket's width.
#[derive(Debug, Clone, Copy)]
pub struct TradeSize {
    /// The face amount traded.
    pub face: Decimal,
    /// The client tier's factor on the width.
    pub width_factor: WidthFactor,
}

/// The stage under `in_force` for a trade of `size`, or for a request with none, which
/// takes the first bucket's width. For a trade, a size beyond the schedule's last bucket,
/// or a scaled width past its unit's widest, is refused.
#[allow(clippy::too_many_arguments)]
pub(crate) fn price_sized(
    bond: &BondReferenceData,
    calendar: &ResolvedCalendar,
    in_force: Option<&PricingRuleInForce>,
    input: QuotedInput,
    size: Option<TradeSize>,
    settlement: Date,
    quoted_over: QuotedOver<'_>,
    yields: &BenchmarkYieldCache,
) -> Result<RulePricing, LevelError> {
    let Some(in_force) = in_force else {
        return price_without_rule(bond, calendar, input, settlement);
    };
    let width = in_force
        .width
        .as_ref()
        .map(|schedule| match size {
            None => schedule.width_for(None),
            Some(size) => schedule
                .width_for(Some(size.face))
                .and_then(|width| width.scaled(size.width_factor)),
        })
        .transpose()
        .map_err(width_refused)?;
    let method = &in_force.rule.method;
    let benchmarks = in_force.benchmark_set.as_deref().map(benchmark_inputs);
    let pricing = price_with_rule(
        bond,
        calendar,
        method,
        width,
        benchmarks.as_deref(),
        in_force.rule.tenor_basis,
        input,
        settlement,
        quoted_over,
        yields,
    )?;
    // A bond quoted by price whose rule sets no width takes the configuration's width, as
    // a bond with no rule does.
    if !method.is_level() && in_force.width.is_none() {
        return Ok(RulePricing {
            bid_ask: BidAsk::ConfigurationWidth,
            ..pricing
        });
    }
    Ok(pricing)
}

/// Price `level`, quoted by `method` whatever the bond's rule quotes, for the calculator:
/// mid only, since no width is applied. The set the bond's rule `in_force` names is as
/// read: a benchmark spread is to one of its securities, and the G-spread is over it, at
/// the rule's tenor basis. With none, every method but a benchmark spread is priced.
#[allow(clippy::too_many_arguments)]
pub fn price_by_method(
    bond: &BondReferenceData,
    calendar: &ResolvedCalendar,
    in_force: Option<&PricingRuleInForce>,
    method: &PricingMethod,
    level: Decimal,
    settlement: Date,
    quoted_over: QuotedOver<'_>,
    yields: &BenchmarkYieldCache,
) -> Result<RulePricing, LevelError> {
    let benchmarks = in_force
        .and_then(|in_force| in_force.benchmark_set.as_deref())
        .map(benchmark_inputs);
    price_with_rule(
        bond,
        calendar,
        method,
        None,
        benchmarks.as_deref(),
        in_force.map_or(TenorBasis::Maturity, |in_force| in_force.rule.tenor_basis),
        QuotedInput::quoted_by(method, level),
        settlement,
        quoted_over,
        yields,
    )
}

/// Each security of a set as read, borrowed for the stage.
fn benchmark_inputs(set: &BenchmarkSetQuotes) -> Vec<BenchmarkInput<'_>> {
    set.quotes
        .iter()
        .map(|quote| BenchmarkInput {
            security: &quote.security,
            bond: &quote.bond,
            calendar: quote.calendar.clone(),
            clean_price_mid: quote.clean_price_mid,
        })
        .collect()
}

/// [`price_under_rule`] for the bond `reference` resolves in `snapshot`, under the rule the
/// snapshot pins for it: `quoted` is the bond's quote in the rule's field, a level or a
/// price as the rule's method quotes it. Each benchmark security's clean price mid is its
/// quote in the same snapshot, so every bond a Live tick values reads one price for each
/// benchmark. A set the snapshot does not hold is refused by its id; a security it does
/// not hold at its pinned version, or holds no mid price for, by its tenor.
pub fn price_in_snapshot(
    snapshot: &MarketSnapshot,
    reference: &ResolvedBondReference,
    calendars: &ResolvedCalendars,
    quoted: Decimal,
    settlement: Date,
    quoted_over: QuotedOver<'_>,
    yields: &BenchmarkYieldCache,
) -> Result<RulePricing, LevelError> {
    let bond = reference
        .record
        .bond
        .as_ref()
        .ok_or_else(|| refused("the bond's reference is a tombstone"))?;
    let calendar = calendars.of(&reference.calendar).map_err(refused)?;
    let Some(rule) = reference.pricing_rule.as_ref() else {
        return price_without_rule(bond, &calendar, QuotedInput::Price(quoted), settlement);
    };
    let benchmarks = match &rule.benchmark_set_id {
        None => None,
        Some(id) => Some(snapshot_benchmarks(snapshot, calendars, rule, id)?),
    };
    // Live publishes mid measures only, so no width is read or applied.
    price_with_rule(
        bond,
        &calendar,
        &rule.method,
        None,
        benchmarks.as_deref(),
        rule.tenor_basis,
        QuotedInput::quoted_by(&rule.method, quoted),
        settlement,
        quoted_over,
        yields,
    )
}

/// Each security of the set `id` that `rule` names, as `snapshot` holds it. A set the
/// snapshot does not hold is refused by its id.
fn snapshot_benchmarks<'a>(
    snapshot: &'a MarketSnapshot,
    calendars: &ResolvedCalendars,
    rule: &ResolvedPricingRule,
    id: &ReferenceDataId,
) -> Result<Vec<BenchmarkInput<'a>>, LevelError> {
    snapshot
        .benchmark_securities(rule)
        .ok_or_else(|| {
            refused(format!(
                "benchmark set {} is not in force at the cutoff",
                id.as_str()
            ))
        })?
        .iter()
        .map(|security| snapshot_benchmark(snapshot, calendars, security))
        .collect()
}

/// A benchmark security's reference as `snapshot` holds it, at the version its set pins.
pub(crate) fn held_benchmark<'a>(
    snapshot: &'a MarketSnapshot,
    security: &BenchmarkSecurity,
) -> Option<&'a ResolvedBondReference> {
    snapshot
        .reference(security.instrument_id.as_str())
        .filter(|reference| {
            reference.record.version == security.version && reference.record.bond.is_some()
        })
}

/// A benchmark security as `snapshot` holds it: its terms at the version the set pins,
/// and the mid price of its quote.
fn snapshot_benchmark<'a>(
    snapshot: &'a MarketSnapshot,
    calendars: &ResolvedCalendars,
    security: &'a BenchmarkSecurity,
) -> Result<BenchmarkInput<'a>, LevelError> {
    let unavailable = |reason| benchmark_unavailable(security, reason);
    let (reference, bond) = held_benchmark(snapshot, security)
        .and_then(|reference| Some((reference, reference.record.bond.as_ref()?)))
        .ok_or_else(|| unavailable("the runtime does not value its pinned version"))?;
    let calendar = calendars.of(&reference.calendar).map_err(refused)?;
    let clean_price_mid = snapshot
        .quotes_for(security.instrument_id.as_str())
        .iter()
        .find_map(|quote| {
            let field = quote.image.as_ref()?.fields.get(&QuoteField::MidPrice)?;
            Some(field.value.value)
        })
        .ok_or_else(|| unavailable("its quote has no mid price"))?;
    Ok(BenchmarkInput {
        security,
        bond,
        calendar,
        clean_price_mid,
    })
}

/// A bond with no rule is quoted by price, at the configuration's width.
fn price_without_rule(
    bond: &BondReferenceData,
    calendar: &ResolvedCalendar,
    input: QuotedInput,
    settlement: Date,
) -> Result<RulePricing, LevelError> {
    match input {
        QuotedInput::Price(price) => {
            let factor = sinking_fund_factor(bond, calendar, settlement)?;
            Ok(RulePricing {
                clean_price_mid: at_factor(price, factor)?,
                bid_ask: BidAsk::ConfigurationWidth,
                g_spread_set: None,
                g_spread_refused: None,
                benchmark: None,
                factor,
            })
        }
        QuotedInput::Level(_) => Err(refused(
            "this bond has no pricing rule in force for its terms, so it is quoted by price; send market_price",
        )),
        QuotedInput::Oas(_) => Err(refused(crate::ports::level_pricing::NOT_AN_OAS_CALLABLE)),
    }
}

/// The stage under a rule quoting `bond` by `method` with `width`, with the securities
/// of the set it names as read, when it names one. The width widens what the rule
/// quotes: a level for a level-quoted bond, a price for one quoted by price. With no
/// width, and for a price sent for a level-quoted bond, the pricing is mid only.
#[allow(clippy::too_many_arguments)]
fn price_with_rule(
    bond: &BondReferenceData,
    calendar: &ResolvedCalendar,
    method: &PricingMethod,
    width: Option<QuoteWidth>,
    benchmarks: Option<&[BenchmarkInput<'_>]>,
    tenor_basis: TenorBasis,
    input: QuotedInput,
    settlement: Date,
    quoted_over: QuotedOver<'_>,
    yields: &BenchmarkYieldCache,
) -> Result<RulePricing, LevelError> {
    if (method.is_level() || benchmarks.is_some()) && !is_level_priced(bond) {
        return Err(refused(NOT_LEVEL_PRICED));
    }
    if width.is_some() && !is_quoted_two_way(bond) {
        return Err(refused(WIDTH_NEEDS_TWO_WAY));
    }
    let factor = sinking_fund_factor(bond, calendar, settlement)?;
    let benchmarks = match benchmarks {
        Some(set) => Some(price_benchmarks(set, settlement, yields)?),
        None => None,
    };
    let (clean_price_mid, benchmark, bid_ask) = match input {
        QuotedInput::Oas(_) => {
            return Err(refused(crate::ports::level_pricing::NOT_AN_OAS_CALLABLE))
        }
        QuotedInput::Price(price) => {
            let price = at_factor(price, factor)?;
            // A price sent for a level-quoted bond is mid only.
            let bid_ask = match width.filter(|_| !method.is_level()) {
                Some(width) => {
                    let mid = Mark::Price {
                        value: price,
                        kind: PriceKind::Clean,
                    };
                    BidAsk::RuleWidth(two_way_at(width, &mid, |side| Ok(side.level()))?)
                }
                None => BidAsk::MidOnly,
            };
            (price, None, bid_ask)
        }
        QuotedInput::Level(level) => {
            let (clean, benchmark, two_way) = level_to_clean_price(
                bond,
                calendar,
                method,
                level,
                width,
                settlement,
                quoted_over,
                benchmarks.as_deref(),
            )?;
            (
                clean,
                benchmark,
                two_way.map_or(BidAsk::MidOnly, BidAsk::RuleWidth),
            )
        }
    };
    let (g_spread_set, g_spread_refused) = match benchmarks {
        Some(all) => {
            let read = g_spread_read(bond, calendar, tenor_basis, settlement)?;
            match g_spread_set(all, read, tenor_basis, settlement, bond.currency)? {
                Ok(set) => (Some(set), None),
                Err(reason) => (None, Some(reason)),
            }
        }
        None => (None, None),
    };
    Ok(RulePricing {
        clean_price_mid,
        bid_ask,
        g_spread_set,
        g_spread_refused,
        benchmark,
        factor,
    })
}

/// The two-way `width` gives around `mid`, each side's clean price from `clean_price`.
fn two_way_at(
    width: QuoteWidth,
    mid: &Mark,
    clean_price: impl Fn(&Mark) -> Result<Decimal, LevelError>,
) -> Result<TwoWay, LevelError> {
    let sides = width.two_way(mid).map_err(width_refused)?;
    Ok(TwoWay {
        width,
        bid_level: sides.bid.level(),
        ask_level: sides.ask.level(),
        clean_price_bid: clean_price(&sides.bid)?,
        clean_price_ask: clean_price(&sides.ask)?,
    })
}

/// The clean price a level gives under `method`, the benchmark a spread named, and, at
/// `width`, the two-way: each side's level priced as the mid is.
#[allow(clippy::too_many_arguments)]
fn level_to_clean_price(
    bond: &BondReferenceData,
    calendar: &ResolvedCalendar,
    method: &PricingMethod,
    level: Decimal,
    width: Option<QuoteWidth>,
    settlement: Date,
    quoted_over: QuotedOver<'_>,
    benchmarks: Option<&[PricedBenchmark<'_>]>,
) -> Result<(Decimal, Option<BenchmarkYield>, Option<TwoWay>), LevelError> {
    // The level is checked before the bond is built.
    check_level(method, level)?;
    let fixed = fixed_cash_bond(bond, calendar)?;
    let frequency = with_fixed_cash!(&fixed, bond => bond.frequency());
    let spread = |kind| Mark::Spread {
        value: Spread::new(level, kind),
        benchmark: method.name().into(),
    };
    let single_benchmark;
    let (mark, curves, benchmark) = match method {
        PricingMethod::Price {} => return Err(quoted_by_price()),
        PricingMethod::DiscountMargin {} => {
            return Err(refused(
                "a discount margin quotes only a floating rate note",
            ))
        }
        PricingMethod::Oas {} => return Err(refused("an OAS quotes only a callable")),
        PricingMethod::AssetSwapYieldYield {}
        | PricingMethod::CrossCurrencyAssetSwapYieldYield {} => {
            if !is_plain_bullet(bond) {
                return Err(refused(
                    "an asset swap spread quotes only a fixed-coupon bond with no sinks",
                ));
            }
            let FixedCashBond::Bullet(bullet) = &fixed else {
                return Err(refused(
                    "an asset swap spread quotes only a fixed-coupon bond with no sinks",
                ));
            };
            let swap = quoted_over.dated_swap_rate()?;
            let is_cross_currency = method == &PricingMethod::CrossCurrencyAssetSwapYieldYield {};
            let (kind, basis) = if is_cross_currency {
                (
                    SpreadType::CrossCurrencyAssetSwapYieldYield,
                    Some(quoted_over.funding_leg_basis()?),
                )
            } else {
                (SpreadType::AssetSwapYieldYield, None)
            };
            let priced = |mark: &Mark| {
                let Mark::Spread { value, .. } = mark else {
                    return Err(refused("a yield-yield level is a spread"));
                };
                match basis {
                    None => {
                        YieldYieldAssetSwap::new(swap).implied_price(bullet, *value, settlement)
                    }
                    Some(basis) => CrossCurrencyYieldYieldAssetSwap::new(swap, basis)
                        .and_then(|against| against.implied_price(bullet, *value, settlement)),
                }
                .map(|price| price.as_percentage())
                .map_err(analytics_error)
            };
            let mark = spread(kind);
            let clean = priced(&mark)?;
            let two_way = width
                .map(|width| two_way_at(width, &mark, priced))
                .transpose()?;
            return Ok((clean, None, two_way));
        }
        PricingMethod::Yield {} => (
            Mark::Yield {
                value: level,
                frequency,
            },
            BondCurves::default(),
            None,
        ),
        PricingMethod::ZSpread {} => {
            let discount = quoted_over
                .curve
                .ok_or_else(|| refused("a Z-spread needs the configuration's discount curve"))?;
            (
                spread(SpreadType::ZSpread),
                BondCurves {
                    discount: Some(discount),
                    ..Default::default()
                },
                None,
            )
        }
        PricingMethod::AssetSwapPar {} | PricingMethod::AssetSwapProceeds {} => {
            if !is_plain_bullet(bond) {
                return Err(refused(
                    "an asset swap spread quotes only a fixed-coupon bond with no sinks",
                ));
            }
            let swap = quoted_over.curve.ok_or_else(|| {
                refused("an asset swap spread needs the configuration's swap curve")
            })?;
            let spread_type = if matches!(method, PricingMethod::AssetSwapPar {}) {
                SpreadType::AssetSwapPar
            } else {
                SpreadType::AssetSwapProceeds
            };
            (
                spread(spread_type),
                BondCurves {
                    swap: Some(swap),
                    ..Default::default()
                },
                None,
            )
        }
        PricingMethod::BenchmarkSpread { tenor } => {
            // By months, so a rule's `1Y` finds a set's `12M`, as the set's validation
            // treats them as one tenor.
            let months = tenor_months(tenor).map_err(|e| refused(e.to_string()))?;
            let quoted_to = benchmarks
                .ok_or_else(|| {
                    refused(
                        "a benchmark spread is to the benchmark set the bond's pricing rule names, and it names none",
                    )
                })?
                .iter()
                .find(|b| b.months == months)
                .ok_or_else(|| refused(format!("the benchmark set has no {tenor} security")))?;
            single_benchmark = benchmark_curve(
                vec![quoted_to.government_benchmark.clone()],
                settlement,
                bond.currency,
            )?;
            let government = GSpreadBenchmark {
                curve: &single_benchmark,
                tenor: BenchmarkTenor::Maturity,
            };
            // The yield `price_from_level` adds the spread to, so the one reported is the
            // one applied.
            let ytm =
                with_fixed_cash!(&fixed, bond => government.benchmark_yield(bond, settlement))
                    .map_err(analytics_error)?
                    .value()
                    .as_f64();
            (
                spread(SpreadType::GSpread),
                BondCurves {
                    government: Some(government),
                    ..Default::default()
                },
                Some(BenchmarkYield {
                    tenor: quoted_to.security.tenor.clone(),
                    instrument_id: quoted_to.security.instrument_id.clone(),
                    ytm,
                }),
            )
        }
    };
    let clean_price = |mark: &Mark| {
        // The library's level route prices no asset swap spread; its own inverses do.
        if let (Mark::Spread { value, .. }, Some(swap)) = (mark, curves.swap) {
            let priced = with_fixed_cash!(&fixed, bond => match value.spread_type() {
                SpreadType::AssetSwapPar => {
                    Some(ParParAssetSwap::new(swap).implied_price(bond, *value, settlement))
                }
                SpreadType::AssetSwapProceeds => {
                    Some(ProceedsAssetSwap::new(swap).implied_price(bond, *value, settlement))
                }
                _ => None,
            });
            if let Some(priced) = priced {
                return Ok(priced.map_err(analytics_error)?.as_percentage());
            }
        }
        let priced = with_fixed_cash!(&fixed, bond => price_from_level(
            bond, settlement, mark, frequency, &curves,
        ))
        .map_err(analytics_error)?;
        Decimal::from_f64_retain(priced.clean_price_per_100)
            .ok_or_else(|| LevelError::Analytics("the level's price is not finite".into()))
    };
    let clean = clean_price(&mark)?;
    let two_way = width
        .map(|width| two_way_at(width, &mark, clean_price))
        .transpose()?;
    Ok((clean, benchmark, two_way))
}

/// Refuse a level outside its method's range: a yield sent in percent, or a spread in
/// decimal, is refused rather than priced. A price is not a level, and is refused too.
pub fn check_level(method: &PricingMethod, level: Decimal) -> Result<(), LevelError> {
    let (range, unit) = match method {
        PricingMethod::Price {} => return Err(quoted_by_price()),
        PricingMethod::Yield {} => (YIELD_LEVEL_RANGE, "a decimal yield"),
        PricingMethod::ZSpread {}
        | PricingMethod::AssetSwapPar {}
        | PricingMethod::AssetSwapProceeds {}
        | PricingMethod::AssetSwapYieldYield {}
        | PricingMethod::CrossCurrencyAssetSwapYieldYield {}
        | PricingMethod::BenchmarkSpread { .. } => {
            (SPREAD_LEVEL_RANGE_BPS, "basis points of spread")
        }
        PricingMethod::DiscountMargin {} => {
            (DISCOUNT_MARGIN_LEVEL_RANGE_BPS, "basis points of margin")
        }
        PricingMethod::Oas {} => (OAS_LEVEL_RANGE_BPS, "basis points of OAS"),
    };
    if range.contains(&level) {
        Ok(())
    } else {
        Err(refused(format!(
            "a {} level is {unit} from {} to {}",
            method.name(),
            range.start(),
            range.end()
        )))
    }
}

/// The bond as the router builds it, on `calendar`.
fn fixed_rate_bond(
    bond: &BondReferenceData,
    calendar: &ResolvedCalendar,
) -> Result<FixedRateBond, LevelError> {
    PricingRouter::new()
        .to_fixed_rate_bond(bond, calendar)
        .map_err(analytics_error)
}

/// The bond as the router values it, on `calendar`: a bullet, or a sinking-fund bond on
/// its sinks.
fn fixed_cash_bond(
    bond: &BondReferenceData,
    calendar: &ResolvedCalendar,
) -> Result<FixedCashBond, LevelError> {
    PricingRouter::new()
        .to_fixed_cash_bond(bond, calendar)
        .map_err(analytics_error)
}

/// A clean price per 100 face as the router values it: for a sinking-fund bond, its price
/// per 100 current face times its factor at `settlement`, per 100 original face; for any
/// other bond, the price as given.
pub fn per_original_face(
    bond: &BondReferenceData,
    calendar: &ResolvedCalendar,
    clean_price: Decimal,
    settlement: Date,
) -> Result<Decimal, LevelError> {
    at_factor(
        clean_price,
        sinking_fund_factor(bond, calendar, settlement)?,
    )
}

/// `clean_price` times `factor`, when there is one.
fn at_factor(clean_price: Decimal, factor: Option<Decimal>) -> Result<Decimal, LevelError> {
    match factor {
        Some(factor) => clean_price
            .checked_mul(factor)
            .map(|price| price.normalize())
            .ok_or_else(|| refused("the price per original face overflows")),
        None => Ok(clean_price),
    }
}

/// A sinking-fund bond's factor at `settlement`: the fraction of its original face still to
/// be paid to a buyer settling then. None for any other bond.
fn sinking_fund_factor(
    bond: &BondReferenceData,
    calendar: &ResolvedCalendar,
    settlement: Date,
) -> Result<Option<Decimal>, LevelError> {
    if !is_mandatory_sinker(bond) {
        return Ok(None);
    }
    fixed_cash_bond(bond, calendar)?
        .factor(settlement)
        .map_err(analytics_error)
}

/// Where a G-spread reads the benchmark set, from settlement.
struct GSpreadRead {
    /// The tenor the router reads the set at.
    tenor: BenchmarkTenor,
    /// Its days from settlement: to maturity, or the average life's days of 365.
    days: Decimal,
}

/// Where a G-spread at `basis` reads the benchmark set from `settlement`: at the bond's
/// maturity, or at its average life.
fn g_spread_read(
    bond: &BondReferenceData,
    calendar: &ResolvedCalendar,
    basis: TenorBasis,
    settlement: Date,
) -> Result<GSpreadRead, LevelError> {
    match basis {
        TenorBasis::Maturity => {
            let maturity = bond
                .maturity_date
                .ok_or_else(|| refused("a perpetual has no maturity to read a G-spread at"))?;
            Ok(GSpreadRead {
                tenor: BenchmarkTenor::Maturity,
                days: Decimal::from(settlement.days_between(&maturity)),
            })
        }
        TenorBasis::AverageLife => {
            let average_life = fixed_cash_bond(bond, calendar)?
                .average_life(settlement, calendar)
                .map_err(analytics_error)?;
            Ok(GSpreadRead {
                tenor: BenchmarkTenor::AverageLife(average_life),
                days: average_life
                    .years()
                    .checked_mul(Decimal::from(365))
                    .ok_or_else(|| refused("the average life overflows"))?,
            })
        }
        TenorBasis::Workout => Err(refused(
            "a G-spread at a workout reads a perpetual's worst call, which its model values",
        )),
    }
}

/// The set's curve and where a G-spread at `basis` reads it, `read`; why none is published
/// when it reads outside the set's maturities, so that it never extrapolates.
fn g_spread_set(
    priced: Vec<PricedBenchmark<'_>>,
    read: GSpreadRead,
    basis: TenorBasis,
    settlement: Date,
    currency: Currency,
) -> Result<Result<GSpreadSet, &'static str>, LevelError> {
    if !reads_within(
        read.days,
        settlement,
        priced.iter().map(|b| b.government_benchmark.maturity),
    ) {
        return Ok(Err(outside_set_reason(basis)));
    }
    let curve = benchmark_curve(
        priced.into_iter().map(|b| b.government_benchmark).collect(),
        settlement,
        currency,
    )?;
    Ok(Ok(GSpreadSet {
        curve,
        tenor: read.tenor,
    }))
}

/// Why no G-spread is published: it reads outside the set's maturities.
fn outside_set_reason(basis: TenorBasis) -> &'static str {
    match basis {
        TenorBasis::Maturity => "the bond matures outside its benchmark set's maturities",
        TenorBasis::Workout => "a G-spread at a workout reads the nearest end of its set",
        TenorBasis::AverageLife => {
            "the bond's average life ends outside its benchmark set's maturities"
        }
    }
}

fn quoted_by_price() -> LevelError {
    refused("this bond is quoted by price; send market_price, not a level")
}

/// A benchmark security of a set with no usable Live price, and why.
pub(crate) fn benchmark_unavailable(
    security: &BenchmarkSecurity,
    reason: &'static str,
) -> LevelError {
    LevelError::BenchmarkUnavailable {
        tenor: security.tenor.clone(),
        instrument_id: security.instrument_id.clone(),
        reason,
    }
}

fn width_refused(error: QuoteWidthError) -> LevelError {
    refused(error.reason())
}

fn refused(reason: impl Into<String>) -> LevelError {
    LevelError::Refused(reason.into())
}

fn analytics_error(error: impl std::fmt::Display) -> LevelError {
    LevelError::Analytics(error.to_string())
}

/// One benchmark security as the stage reads it: its entry in the set, its terms at the
/// version the set pins, and its clean price mid, borrowed from a rule in force or from a
/// snapshot.
struct BenchmarkInput<'a> {
    security: &'a BenchmarkSecurity,
    bond: &'a BondReferenceData,
    calendar: Arc<ResolvedCalendar>,
    clean_price_mid: Decimal,
}

/// A benchmark security priced for one valuation: its entry in the set, its tenor in
/// months and the pure crate's record of it, which carries its street yield.
struct PricedBenchmark<'a> {
    security: &'a BenchmarkSecurity,
    months: u32,
    government_benchmark: GovernmentBenchmark,
}

/// Each security of a set with its street yield at `settlement`, from its clean price mid,
/// solved once for each price through `yields`. Each is a sovereign plain bullet in USD,
/// checked when the set was committed at the version it pins.
fn price_benchmarks<'a>(
    inputs: &[BenchmarkInput<'a>],
    settlement: Date,
    yields: &BenchmarkYieldCache,
) -> Result<Vec<PricedBenchmark<'a>>, LevelError> {
    inputs
        .iter()
        .map(|input| {
            let bond = input.bond;
            let street_yield = yields.street_yield(input, settlement)?;
            let security_id = bond
                .cusip
                .as_deref()
                .and_then(|c| SecurityId::cusip(c).ok())
                .or_else(|| bond.isin.as_deref().and_then(|i| SecurityId::isin(i).ok()))
                .ok_or_else(|| {
                    refused(format!(
                        "the {} benchmark has no valid CUSIP or ISIN",
                        input.security.tenor
                    ))
                })?;
            let months = tenor_months(&input.security.tenor).map_err(|e| refused(e.to_string()))?;
            Ok(PricedBenchmark {
                security: input.security,
                months,
                government_benchmark: GovernmentBenchmark::new(
                    Sovereign::UST,
                    Tenor::Custom(months),
                    security_id,
                    bond.maturity_date.ok_or_else(|| {
                        refused(format!(
                            "the {} benchmark has no maturity",
                            input.security.tenor
                        ))
                    })?,
                    bond.coupon_rate.unwrap_or(Decimal::ZERO),
                    street_yield,
                )
                .with_price(input.clean_price_mid),
            })
        })
        .collect()
}

/// The pure crate's validated curve of actual securities.
fn benchmark_curve(
    benchmarks: Vec<GovernmentBenchmark>,
    settlement: Date,
    currency: Currency,
) -> Result<GovernmentCurve, LevelError> {
    let spec = GovernmentCurveSpec {
        reference_date: settlement,
        sovereign: Sovereign::UST,
        benchmarks,
    };
    government_curve(&spec, settlement, currency).map_err(analytics_error)
}

/// Whether a G-spread read `read_days` after `settlement` lies within a set's
/// `maturities`, so it interpolates and never extrapolates.
fn reads_within(
    read_days: Decimal,
    settlement: Date,
    maturities: impl Iterator<Item = Date>,
) -> bool {
    let range = maturities.fold(None, |range: Option<(Date, Date)>, date| match range {
        None => Some((date, date)),
        Some((first, last)) => Some((first.min(date), last.max(date))),
    });
    let days = |date: Date| Decimal::from(settlement.days_between(&date));
    range.is_some_and(|(first, last)| days(first) <= read_days && read_days <= days(last))
}

/// Whether a valuation of the bond `reference` resolves in `snapshot`, settling on
/// `settlement`, publishes a G-spread: its rule applies to it and names a set the snapshot
/// holds, with every security at its pinned version (a fixed bullet, a sinking-fund bond or
/// a perpetual). At maturity or average life the G-spread also reads within their
/// maturities; at a perpetual's workout, the valuation reads its worst call. Otherwise
/// `g_spread_mid` is not asked of it, so its result stays complete.
pub fn is_g_spread_published(
    snapshot: &MarketSnapshot,
    reference: &ResolvedBondReference,
    calendars: &ResolvedCalendars,
    settlement: Date,
) -> bool {
    let (Some(bond), Some(rule)) = (&reference.record.bond, &reference.pricing_rule) else {
        return false;
    };
    if rule.benchmark_set_id.is_none() || !rule.applies_to(bond) {
        return false;
    }
    let maturities = snapshot.benchmark_securities(rule).and_then(|securities| {
        securities
            .iter()
            .map(|security| {
                held_benchmark(snapshot, security)
                    .and_then(|held| held.record.bond.as_ref()?.maturity_date)
            })
            .collect::<Option<Vec<_>>>()
    });
    // The set is looked up before the bond is built for an average life.
    // A workout's read point is the valuation's worst call, which only the valuation gives.
    maturities.is_some_and(|maturities| {
        rule.tenor_basis == TenorBasis::Workout
            || calendars.of(&reference.calendar).is_ok_and(|calendar| {
                g_spread_read(bond, &calendar, rule.tenor_basis, settlement)
                    .is_ok_and(|read| reads_within(read.days, settlement, maturities.into_iter()))
            })
    })
}

/// A perpetual's G-spread in `snapshot`, over the set its rule names there, each
/// security at its quote's mid price ([`perpetual_g_spread`]).
pub(crate) fn perpetual_g_spread_in_snapshot(
    snapshot: &MarketSnapshot,
    reference: &ResolvedBondReference,
    calendars: &ResolvedCalendars,
    valuation: &PerpetualValuation,
    settlement: Date,
    yields: &BenchmarkYieldCache,
) -> Result<Decimal, LevelError> {
    let bond = reference
        .record
        .bond
        .as_ref()
        .ok_or_else(|| refused("the bond's reference is a tombstone"))?;
    let (rule, id) = reference
        .pricing_rule
        .as_ref()
        .and_then(|rule| Some((rule, rule.benchmark_set_id.as_ref()?)))
        .ok_or_else(|| refused(NO_BENCHMARK_SET))?;
    let benchmarks = snapshot_benchmarks(snapshot, calendars, rule, id)?;
    perpetual_g_spread(&benchmarks, bond, valuation, settlement, yields)
}

/// A perpetual's G-spread over the set its rule `in_force` names, as read, for the
/// calculator: its yield to worst over the set read where the worst is, in whole basis
/// points (the nearest end of the set for a call outside it, the longest security for the
/// perpetuity); none when the rule names no set.
pub fn perpetual_g_spread_under_rule(
    bond: &BondReferenceData,
    in_force: Option<&PricingRuleInForce>,
    valuation: &PerpetualValuation,
    settlement: Date,
    yields: &BenchmarkYieldCache,
) -> Option<Result<Decimal, LevelError>> {
    let set = in_force.and_then(|in_force| in_force.benchmark_set.as_deref())?;
    Some(perpetual_g_spread(
        &benchmark_inputs(set),
        bond,
        valuation,
        settlement,
        yields,
    ))
}

/// Why a perpetual has no G-spread: its rule names no set the valuation holds.
const NO_BENCHMARK_SET: &str = "a perpetual's G-spread is over its rule's benchmark set";

/// A perpetual's G-spread, in whole basis points: its yield to worst over the set's yield
/// read where the worst is ([`BenchmarkTenor::Workout`]). A call inside the set's
/// maturities reads there, and one outside them reads the nearest end. The perpetuity
/// reads the longest security: its spread over the long bond. So a perpetual whose rule
/// names a set always has one.
fn perpetual_g_spread(
    benchmarks: &[BenchmarkInput<'_>],
    bond: &BondReferenceData,
    valuation: &PerpetualValuation,
    settlement: Date,
    yields: &BenchmarkYieldCache,
) -> Result<Decimal, LevelError> {
    let priced = price_benchmarks(benchmarks, settlement, yields)?;
    // Outside the set's maturities the curve reads its nearest end, flat.
    let read_at = match valuation.worst {
        PerpetualWorkout::Call { date } => date,
        PerpetualWorkout::Perpetuity => priced
            .iter()
            .map(|b| b.government_benchmark.maturity)
            .max()
            .ok_or_else(|| refused("the benchmark set holds no security"))?,
    };
    let curve = benchmark_curve(
        priced.into_iter().map(|b| b.government_benchmark).collect(),
        settlement,
        bond.currency,
    )?;
    let compounding = Compounding::try_from_periods_per_year(bond.frequency)
        .ok_or_else(|| refused("unsupported coupon frequency"))?;
    let yield_to_worst = Decimal::from_f64_retain(valuation.yield_to_worst)
        .ok_or_else(|| refused("the yield to worst is not finite"))?;
    let spread = GSpreadBenchmark {
        curve: &curve,
        tenor: BenchmarkTenor::Workout(read_at),
    }
    .workout_spread(
        bond.currency,
        settlement,
        Yield::new(yield_to_worst, compounding),
    )
    .map_err(analytics_error)?;
    Ok(spread.as_bps())
}
