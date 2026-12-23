//! Pricing rules and benchmark sets: how a stored bond is quoted, and the
//! government securities a spread is quoted to.
//!
//! A bond's [`PricingRuleDefinition`] (`MasterKey::PricingRule`) names its method: a price,
//! a yield, a spread to one benchmark security, a Z-spread, a floating rate note's
//! discount margin, or a callable's OAS. A callable quoted by price or by its yield to
//! worst is valued on its workouts. The level itself is a quote, never stored. A rule may name a [`BenchmarkSetDefinition`]
//! (`MasterKey::BenchmarkSet`) by id, so an on-the-run roll is one commit to the set and
//! the version a valuation read is recorded with its result. A bond with no rule is
//! quoted by price. A rule may carry a two-way width in the unit it quotes, which a
//! request reads with the rule ([`RequestPricingRule`]) and a snapshot's pin leaves out.
//!
//! These are types, bounds and validation only. Turning a level into a price is the
//! engine's level stage, or the bond's own model for a callable or a floating rate note,
//! through the pure crates.
#![forbid(unsafe_code)]
#![deny(
    unused_must_use,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic
)]

use std::collections::BTreeSet;

use convex_core::contracts::{InstrumentId, ReferenceDataId, UtcTimestamp, Version};
use convex_core::futures::InstrumentPin;
use convex_core::types::{QuoteBasis, QuoteWidthError, WidthSchedule};
use convex_core::Currency;
use serde::{Deserialize, Serialize};

use crate::futures_reference::exact_bond;
use crate::quote_event::QuoteField;
use crate::reference_data::{BondReferenceData, BondType, IssuerType};
use crate::reference_master::{
    bond_at_commit, ensure_master_exists, is_mandatory_sinker, CallStyle, ConventionSettings,
    CrossCurrencyBasisLegs, EffectiveInterval, MasterDefinition, MasterKey, MasterRecord,
    RateIndexDefinition, RateIndexKind, RatesConvention, ReferencePin, ReferenceProvenance,
    SwapLegs,
};
use crate::reference_repository::{ReferenceCommit, ReferenceError, ReferenceRecord};

/// Securities in one benchmark set.
pub const MAX_BENCHMARK_SECURITIES: usize = 32;
/// The longest benchmark tenor, in months: 50 years.
pub const MAX_BENCHMARK_TENOR_MONTHS: u32 = 600;
/// Benchmark sets one snapshot holds.
pub const MAX_SNAPSHOT_BENCHMARK_SETS: usize = 64;
/// Call dates a callable valued on its workouts may have.
pub const MAX_WORKOUT_CALLS: usize = 128;

/// How a stored bond is quoted. For a fixed bullet, each method other than `price` is a
/// level that the level stage turns into a price before the bond's model values it. A
/// callable quoted by `price` or `yield` is valued on its workouts, from its price or its
/// yield to worst; with no rule, or an `oas` rule, it is valued on HW1F trees. A floating
/// rate note is valued from its price or its discount margin by its own model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum PricingMethod {
    /// A clean price per 100 face, as a bond with no rule is quoted.
    Price {},
    /// A street yield to maturity, at the bond's coupon frequency; for a callable, its
    /// yield to worst.
    Yield {},
    /// A spread, in basis points, to the yield of one security of the rule's benchmark
    /// set, named by its tenor, both yields compounded semi-annually: for a Treasury, its
    /// street yield. This is how USD investment grade is quoted.
    BenchmarkSpread {
        /// The tenor of the set's security, such as `10Y`.
        tenor: String,
    },
    /// A constant spread, in basis points, over the configuration's discount curve.
    ZSpread {},
    /// A par asset swap spread, in basis points, over the configuration's swap curve, for
    /// a fixed-coupon bond with no sinks.
    AssetSwapPar {},
    /// A proceeds (market) asset swap spread, in basis points, over the configuration's swap
    /// curve, for a fixed-coupon bond with no sinks: the swap's notional is the bond's dirty
    /// price.
    AssetSwapProceeds {},
    /// A yield-yield asset swap spread, in basis points, for a fixed-coupon bond with no
    /// sinks: its yield, on the fixed-leg basis of the configuration's dated swap to its
    /// maturity, less that swap's par rate on the configuration's discount and swap curves.
    AssetSwapYieldYield {},
    /// A cross-currency yield-yield asset swap spread, in basis points, for a fixed-coupon
    /// bond with no sinks: its [`Self::AssetSwapYieldYield`] spread and the par spread on the
    /// funding currency's leg of the configuration's cross-currency basis swap to its
    /// maturity.
    CrossCurrencyAssetSwapYieldYield {},
    /// A floating rate note's discount margin, in basis points: the constant spread over
    /// the frozen projection of its index (the configuration's `frn_reference_curve`),
    /// discounted on the configuration's discount curve.
    DiscountMargin {},
    /// A callable's option-adjusted spread, in basis points: the constant spread over the
    /// configuration's discount curve at which its HW1F trees price it.
    Oas {},
}

impl PricingMethod {
    /// Whether the method quotes a level (a yield or a spread) rather than a price.
    pub fn is_level(&self) -> bool {
        !matches!(self, Self::Price {})
    }

    /// The method's name on the wire, for refusals and provenance.
    pub fn name(&self) -> &'static str {
        match self {
            Self::Price {} => "price",
            Self::Yield {} => "yield",
            Self::BenchmarkSpread { .. } => "benchmark_spread",
            Self::ZSpread {} => "z_spread",
            Self::AssetSwapPar {} => "asset_swap_par",
            Self::AssetSwapProceeds {} => "asset_swap_proceeds",
            Self::AssetSwapYieldYield {} => "asset_swap_yield_yield",
            Self::CrossCurrencyAssetSwapYieldYield {} => "cross_currency_asset_swap_yield_yield",
            Self::DiscountMargin {} => "discount_margin",
            Self::Oas {} => "oas",
        }
    }

    /// The mid quote field a bond quoted this way is read from.
    pub fn quote_field(&self) -> QuoteField {
        match self {
            Self::Price {} => QuoteField::MidPrice,
            Self::Yield {} => QuoteField::MidYield,
            Self::BenchmarkSpread { .. }
            | Self::ZSpread {}
            | Self::AssetSwapPar {}
            | Self::AssetSwapProceeds {}
            | Self::AssetSwapYieldYield {}
            | Self::CrossCurrencyAssetSwapYieldYield {}
            | Self::DiscountMargin {}
            | Self::Oas {} => QuoteField::MidSpread,
        }
    }

    /// The quote field of the level a bond quoted this way is read from; none for a price.
    pub fn level_field(&self) -> Option<QuoteField> {
        self.is_level().then(|| self.quote_field())
    }

    /// Whether a quote declaring `fields` declares this method's level, so a bond quoted
    /// this way is read and judged by it.
    pub fn is_level_declared(&self, fields: &[QuoteField]) -> bool {
        self.level_field()
            .is_some_and(|field| fields.contains(&field))
    }

    /// Whether a rule quoting this way, against a benchmark set when `names_benchmark_set`,
    /// applies to `bond`: a fixed bullet or a sinking-fund bond ([`is_level_priced`]) by
    /// every method but a discount margin or an OAS, and an asset swap spread only a bullet;
    /// a perpetual by price or yield to worst,
    /// its G-spread over a set; any other bond by price with no set; a callable valued on
    /// its workouts by its yield to worst too; a floating rate note by its discount margin,
    /// and a callable the HW1F model values ([`is_oas_callable`]) by its OAS, each with no
    /// set.
    pub fn applies_to(&self, names_benchmark_set: bool, bond: &BondReferenceData) -> bool {
        match self {
            Self::Price {} => !names_benchmark_set || is_quoted_against_set(bond),
            Self::Yield {} => {
                is_quoted_against_set(bond) || (!names_benchmark_set && is_workout_callable(bond))
            }
            Self::BenchmarkSpread { .. } | Self::ZSpread {} => is_level_priced(bond),
            Self::AssetSwapPar {}
            | Self::AssetSwapProceeds {}
            | Self::AssetSwapYieldYield {}
            | Self::CrossCurrencyAssetSwapYieldYield {} => is_plain_bullet(bond),
            Self::DiscountMargin {} => {
                !names_benchmark_set && bond.bond_type == BondType::FloatingRate
            }
            Self::Oas {} => !names_benchmark_set && is_oas_callable(bond),
        }
    }

    /// What a bond quoted this way is quoted in: a price, a yield or a spread.
    pub fn quote_basis(&self) -> QuoteBasis {
        match self {
            Self::Price {} => QuoteBasis::Price,
            Self::Yield {} => QuoteBasis::Yield,
            Self::BenchmarkSpread { .. }
            | Self::ZSpread {}
            | Self::AssetSwapPar {}
            | Self::AssetSwapProceeds {}
            | Self::AssetSwapYieldYield {}
            | Self::CrossCurrencyAssetSwapYieldYield {}
            | Self::DiscountMargin {}
            | Self::Oas {} => QuoteBasis::Spread,
        }
    }

    /// The configured curves the level stage reads a level quoted this way over: the
    /// discount curve for a Z-spread, the swap curve for a par or proceeds asset swap
    /// spread, and both for a yield-yield spread, whose dated swap they price. The curves a
    /// cross-currency yield-yield spread's basis swap adds are the configuration's basis's.
    pub fn level_curves(&self) -> &'static [LevelCurve] {
        match self {
            Self::ZSpread {} => &[LevelCurve::Discount],
            Self::AssetSwapPar {} | Self::AssetSwapProceeds {} => &[LevelCurve::Swap],
            Self::AssetSwapYieldYield {} | Self::CrossCurrencyAssetSwapYieldYield {} => {
                &[LevelCurve::Discount, LevelCurve::Swap]
            }
            Self::Price {}
            | Self::Yield {}
            | Self::BenchmarkSpread { .. }
            | Self::DiscountMargin {}
            | Self::Oas {} => &[],
        }
    }

    /// Whether a level quoted this way reads curves.
    pub fn reads_curves(&self) -> bool {
        !self.level_curves().is_empty()
    }

    /// The curve a level quoted this way is a constant spread over: the discount curve
    /// for a Z-spread and the swap curve for a par or proceeds asset swap spread. A
    /// yield-yield spread is over none: it is taken against its dated swap's par rate, and a
    /// cross-currency one adds a par basis.
    pub fn spread_curve(&self) -> Option<LevelCurve> {
        match self {
            Self::ZSpread {} => Some(LevelCurve::Discount),
            Self::AssetSwapPar {} | Self::AssetSwapProceeds {} => Some(LevelCurve::Swap),
            Self::Price {}
            | Self::Yield {}
            | Self::BenchmarkSpread { .. }
            | Self::AssetSwapYieldYield {}
            | Self::CrossCurrencyAssetSwapYieldYield {}
            | Self::DiscountMargin {}
            | Self::Oas {} => None,
        }
    }

    /// Whether a level quoted this way is taken against the configuration's dated swap: a
    /// yield-yield spread, in the bond's currency or across currencies.
    pub fn is_over_dated_swap(&self) -> bool {
        match self {
            Self::AssetSwapYieldYield {} | Self::CrossCurrencyAssetSwapYieldYield {} => true,
            Self::Price {}
            | Self::Yield {}
            | Self::BenchmarkSpread { .. }
            | Self::ZSpread {}
            | Self::AssetSwapPar {}
            | Self::AssetSwapProceeds {}
            | Self::DiscountMargin {}
            | Self::Oas {} => false,
        }
    }

    /// Whether a level quoted this way adds the par spread on the funding leg of the
    /// configuration's cross-currency basis swap.
    pub fn is_over_cross_currency_basis(&self) -> bool {
        match self {
            Self::CrossCurrencyAssetSwapYieldYield {} => true,
            Self::Price {}
            | Self::Yield {}
            | Self::BenchmarkSpread { .. }
            | Self::ZSpread {}
            | Self::AssetSwapPar {}
            | Self::AssetSwapProceeds {}
            | Self::AssetSwapYieldYield {}
            | Self::DiscountMargin {}
            | Self::Oas {} => false,
        }
    }

    /// Validate the method with the set it is quoted against: a benchmark spread names
    /// its set and a well-formed tenor.
    fn validate(&self, benchmark_set_id: Option<&ReferenceDataId>) -> Result<(), ReferenceError> {
        match self {
            Self::BenchmarkSpread { tenor } => {
                if benchmark_set_id.is_none() {
                    return Err(invalid("a benchmark spread names its benchmark set"));
                }
                tenor_months(tenor).map(|_| ())
            }
            Self::Price {}
            | Self::Yield {}
            | Self::ZSpread {}
            | Self::AssetSwapPar {}
            | Self::AssetSwapProceeds {}
            | Self::AssetSwapYieldYield {}
            | Self::CrossCurrencyAssetSwapYieldYield {}
            | Self::DiscountMargin {}
            | Self::Oas {} => Ok(()),
        }
    }
}

/// A curve role of the configuration that a spread is quoted over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LevelCurve {
    /// Its discount curve.
    Discount,
    /// Its swap curve.
    Swap,
}

impl LevelCurve {
    /// This role's curve, of the configuration's two.
    pub fn of<T>(self, discount: Option<T>, swap: Option<T>) -> Option<T> {
        match self {
            Self::Discount => discount,
            Self::Swap => swap,
        }
    }
}

/// Where a G-spread reads the yield interpolated over its benchmark set's securities.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TenorBasis {
    /// At the bond's contractual maturity.
    #[default]
    Maturity,
    /// At the bond's average life from settlement, as a sinking-fund bond is usually read.
    AverageLife,
    /// At the call date a perpetual's yield to worst is quoted to.
    Workout,
}

impl TenorBasis {
    /// Whether this is the default, the bond's maturity, which a rule omits.
    pub fn is_maturity(&self) -> bool {
        *self == Self::Maturity
    }

    /// Whether a G-spread over a set at this basis reads a date `bond` has: a perpetual's
    /// at its workout, any other bond's at its maturity or average life. With no set, the
    /// basis is maturity and places nothing.
    fn applies_to(self, names_benchmark_set: bool, bond: &BondReferenceData) -> bool {
        !names_benchmark_set || (self == Self::Workout) == bond.is_perpetual()
    }

    /// Refuse a basis other than maturity on a rule that names no benchmark set: it places
    /// only the G-spread over that set.
    fn validate(self, benchmark_set_id: Option<&ReferenceDataId>) -> Result<(), ReferenceError> {
        if !self.is_maturity() && benchmark_set_id.is_none() {
            return Err(invalid(
                "a tenor basis places the G-spread over the rule's benchmark set, and the rule names none",
            ));
        }
        Ok(())
    }
}

/// How one stored bond is quoted. Versioned; changed rarely. The level a
/// trader moves is a quote, not part of the rule.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PricingRuleDefinition {
    /// The bond quoted; one rule an instrument.
    pub instrument_id: InstrumentId,
    /// How its level is quoted.
    pub method: PricingMethod,
    /// The benchmark set its spread is quoted to, and its G-spread is computed over.
    /// Named by id: the version in force at a valuation's cutoff is read and recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub benchmark_set_id: Option<ReferenceDataId>,
    /// Where the G-spread over the set reads its yield: at maturity, when omitted, at the
    /// bond's average life, or at a perpetual's workout.
    #[serde(default, skip_serializing_if = "TenorBasis::is_maturity")]
    pub tenor_basis: TenorBasis,
    /// The two-way width by trade size, in the unit the method quotes: price points or
    /// 32nds for a price, basis points for a yield or a spread. Applied at request time
    /// to a bond quoted in that unit; with none, a bond quoted by price takes the
    /// configuration's percent-of-price width and a level-quoted bond is quoted mid only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<WidthSchedule>,
    /// Validity; a bounded end retires the rule, and the bond is quoted by price again
    /// ([`NewestStarted`](crate::reference_master::VersionSelection::NewestStarted)).
    pub effective: EffectiveInterval,
    /// Source evidence.
    pub provenance: ReferenceProvenance,
}

impl PricingRuleDefinition {
    /// Whether the rule applies to `bond`: its method does
    /// ([`PricingMethod::applies_to`]), and a G-spread over its set reads a date the bond
    /// has.
    pub fn applies_to(&self, bond: &BondReferenceData) -> bool {
        rule_applies(
            &self.method,
            self.benchmark_set_id.as_ref(),
            self.tenor_basis,
            bond,
        )
    }

    /// Validate the rule on its own: a benchmark spread names its set and a well-formed
    /// tenor, and a width is a valid schedule in a unit the method quotes. Whether the
    /// bond takes the method and the width is checked against the stored bond.
    pub fn validate(&self) -> Result<(), ReferenceError> {
        self.method.validate(self.benchmark_set_id.as_ref())?;
        self.tenor_basis.validate(self.benchmark_set_id.as_ref())?;
        if let Some(width) = &self.width {
            width.validate().map_err(|error| invalid(error.reason()))?;
            if !width.unit.quotes(self.method.quote_basis()) {
                return Err(invalid(QuoteWidthError::UnitMismatch.reason()));
            }
        }
        Ok(())
    }
}

/// One government security of a benchmark set: the stored bond version it reads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BenchmarkSecurity {
    /// Its tenor, unique in the set: months or years such as `6M` or `10Y`.
    pub tenor: String,
    /// The stored bond.
    pub instrument_id: InstrumentId,
    /// The exact stored version read.
    pub version: Version,
}

/// A versioned set of government securities that spreads are quoted to. Rolling a
/// benchmark to a new issue is one commit of a new version. Spreads are quoted against US
/// Treasuries only, so a set is in USD.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BenchmarkSetDefinition {
    /// The set's identity, such as `UST-OTR`.
    pub benchmark_set_id: ReferenceDataId,
    /// The currency of every security in it.
    pub currency: Currency,
    /// 1 to [`MAX_BENCHMARK_SECURITIES`] securities, with unique tenors and instruments.
    pub securities: Vec<BenchmarkSecurity>,
    /// Validity; a bounded end retires the set
    /// ([`NewestStarted`](crate::reference_master::VersionSelection::NewestStarted)).
    pub effective: EffectiveInterval,
    /// Source evidence.
    pub provenance: ReferenceProvenance,
}

impl BenchmarkSetDefinition {
    /// Validate the set on its own: its size, and unique tenors and instruments, so `12M`
    /// and `1Y` are one tenor. That each security is a stored government bullet is checked
    /// against the stored bonds.
    pub fn validate(&self) -> Result<(), ReferenceError> {
        if self.currency != Currency::USD {
            return Err(invalid(
                "a benchmark set is in USD: spreads are quoted against Treasuries only",
            ));
        }
        validate_securities(&self.securities)
    }
}

/// A set's securities: 1 to [`MAX_BENCHMARK_SECURITIES`], with unique tenors (`12M` and
/// `1Y` are one) and instruments.
fn validate_securities(securities: &[BenchmarkSecurity]) -> Result<(), ReferenceError> {
    if securities.is_empty() {
        return Err(invalid("a benchmark set holds at least one security"));
    }
    if securities.len() > MAX_BENCHMARK_SECURITIES {
        return Err(invalid("a benchmark set holds at most 32 securities"));
    }
    let mut tenors = BTreeSet::new();
    let mut instruments = BTreeSet::new();
    for security in securities {
        if !tenors.insert(tenor_months(&security.tenor)?) {
            return Err(invalid("duplicate benchmark tenor"));
        }
        if !instruments.insert(security.instrument_id.as_str()) {
            return Err(invalid("duplicate benchmark security"));
        }
    }
    Ok(())
}

/// A bond's pricing rule in force at the cutoff a valuation resolved it at: what pricing
/// reads of it, pinned by its version. A snapshot carries it beside the bond's reference,
/// and each set it names once, in its benchmark sets, so a Live activation pins both with
/// the references. A pinned rule is not checked against its effective interval at later
/// cutoffs: it stays in force until the next activation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResolvedPricingRule {
    /// The rule's version in force.
    pub version: Version,
    /// When that version was recorded.
    pub recorded_at: UtcTimestamp,
    /// How the bond is quoted.
    pub method: PricingMethod,
    /// The set its spread is quoted to and its G-spread computed over.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub benchmark_set_id: Option<ReferenceDataId>,
    /// Where its G-spread reads the set's yield.
    #[serde(default, skip_serializing_if = "TenorBasis::is_maturity")]
    pub tenor_basis: TenorBasis,
}

impl TryFrom<&MasterRecord> for ResolvedPricingRule {
    type Error = ReferenceError;
    /// What pricing reads of a stored rule record.
    fn try_from(record: &MasterRecord) -> Result<Self, Self::Error> {
        let rule = rule_definition(record)?;
        Ok(Self {
            version: record.version,
            recorded_at: record.recorded_at,
            method: rule.method.clone(),
            benchmark_set_id: rule.benchmark_set_id.clone(),
            tenor_basis: rule.tenor_basis,
        })
    }
}

/// A stored rule version as a request reads it: the pin a snapshot holds, and the width
/// the pin leaves out, since Live publishes mid measures only and the version names it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestPricingRule {
    /// The rule's pin: its version, method and set.
    pub pin: ResolvedPricingRule,
    /// Its two-way width at that version.
    pub width: Option<WidthSchedule>,
}

impl TryFrom<&MasterRecord> for RequestPricingRule {
    type Error = ReferenceError;
    /// What a request reads of a stored rule record.
    fn try_from(record: &MasterRecord) -> Result<Self, Self::Error> {
        Ok(Self {
            pin: ResolvedPricingRule::try_from(record)?,
            width: rule_definition(record)?.width.clone(),
        })
    }
}

/// The rule a stored record holds.
fn rule_definition(record: &MasterRecord) -> Result<&PricingRuleDefinition, ReferenceError> {
    match &record.definition {
        MasterDefinition::PricingRule(rule) => Ok(rule),
        _ => Err(invalid("a resolved pricing rule is a pricing rule")),
    }
}

impl ResolvedPricingRule {
    /// Whether the rule applies to `bond`: its method does
    /// ([`PricingMethod::applies_to`]), and a G-spread over its set reads a date the bond
    /// has.
    pub fn applies_to(&self, bond: &BondReferenceData) -> bool {
        rule_applies(
            &self.method,
            self.benchmark_set_id.as_ref(),
            self.tenor_basis,
            bond,
        )
    }

    /// Check the rule on its own and against `known_at`, the cutoff it was resolved by.
    pub fn validate(&self, known_at: UtcTimestamp) -> Result<(), ReferenceError> {
        self.method.validate(self.benchmark_set_id.as_ref())?;
        self.tenor_basis.validate(self.benchmark_set_id.as_ref())?;
        if self.recorded_at > known_at {
            return Err(invalid("a resolved pricing rule is recorded by the cutoff"));
        }
        Ok(())
    }
}

/// A benchmark set in force at the cutoff a valuation resolved it at: what pricing reads of
/// it, pinned by its version. A snapshot holds each set its rules name once; a Live
/// activation pins it with the references. Its currency was checked when it was committed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResolvedBenchmarkSet {
    /// The set's identity.
    pub benchmark_set_id: ReferenceDataId,
    /// Its version in force.
    pub version: Version,
    /// When that version was recorded.
    pub recorded_at: UtcTimestamp,
    /// Its securities, in the set's order.
    pub securities: Vec<BenchmarkSecurity>,
}

impl TryFrom<&MasterRecord> for ResolvedBenchmarkSet {
    type Error = ReferenceError;
    /// What pricing reads of a stored set record.
    fn try_from(record: &MasterRecord) -> Result<Self, Self::Error> {
        let MasterDefinition::BenchmarkSet(set) = &record.definition else {
            return Err(invalid("a resolved benchmark set is a benchmark set"));
        };
        Ok(Self {
            benchmark_set_id: set.benchmark_set_id.clone(),
            version: record.version,
            recorded_at: record.recorded_at,
            securities: set.securities.clone(),
        })
    }
}

impl ResolvedBenchmarkSet {
    /// Check the set on its own and against `known_at`, the cutoff it was resolved by.
    pub fn validate(&self, known_at: UtcTimestamp) -> Result<(), ReferenceError> {
        validate_securities(&self.securities)?;
        if self.recorded_at > known_at {
            return Err(invalid(
                "a resolved benchmark set is recorded by the cutoff",
            ));
        }
        Ok(())
    }
}

/// A configuration's dated swap as resolved at a cutoff: its rates convention in force,
/// the rate index its floating leg pins, and each calendar in force that the legs and the
/// index name, once. A snapshot holds it beside the configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResolvedDatedSwap {
    /// The rates convention.
    pub convention: MasterRecord,
    /// The rate index its floating leg pins.
    pub rate_index: MasterRecord,
    /// The calendars its legs and its index name, each once.
    pub calendars: Vec<MasterRecord>,
}

/// A resolved dated swap's legs and rate index.
#[derive(Debug, Clone, Copy)]
pub struct DatedSwapTerms<'a> {
    /// Its two legs.
    pub legs: SwapLegs<'a>,
    /// The rate index the floating leg pins.
    pub rate_index: &'a RateIndexDefinition,
}

/// The rates convention `record` holds, as a swap's is.
pub(crate) fn rates_convention_of(
    record: &MasterRecord,
) -> Result<&RatesConvention, ReferenceError> {
    match &record.definition {
        MasterDefinition::Convention(convention) => match &convention.settings {
            ConventionSettings::Rates(rates) => Ok(rates),
            _ => Err(invalid("a swap's convention is a rates convention")),
        },
        _ => Err(invalid("a swap's convention is a convention")),
    }
}

/// The legs of the swap convention `record` holds: a rates convention of two legs, one
/// fixed and one floating.
pub fn swap_legs_of(record: &MasterRecord) -> Result<SwapLegs<'_>, ReferenceError> {
    rates_convention_of(record)?.swap_legs().map_err(invalid)
}

/// The rate index `record` holds, when it is the version `pin` names.
fn pinned_index<'r>(
    record: &'r MasterRecord,
    pin: &ReferencePin,
) -> Result<&'r RateIndexDefinition, ReferenceError> {
    let MasterDefinition::RateIndex(rate_index) = &record.definition else {
        return Err(invalid("a swap's floating leg pays a rate index"));
    };
    if rate_index.rate_index_id != pin.id || record.version != pin.version {
        return Err(invalid(
            "a swap holds the rate index version its floating leg pins",
        ));
    }
    Ok(rate_index)
}

/// Check a resolved swap's records: `calendars` are exactly the calendars `named`, each
/// once, in order of id, and they and `others` are recorded by `known_at`.
fn check_swap_records(
    others: &[&MasterRecord],
    calendars: &[MasterRecord],
    named: &BTreeSet<&ReferenceDataId>,
    known_at: UtcTimestamp,
) -> Result<(), ReferenceError> {
    let held = calendars
        .iter()
        .map(|record| match &record.definition {
            MasterDefinition::Calendar(calendar) => Ok(&calendar.calendar_id),
            _ => Err(invalid("a swap's calendar is a calendar")),
        })
        .collect::<Result<Vec<_>, _>>()?;
    if !held.iter().eq(named) {
        return Err(invalid(
            "a swap holds each calendar its legs and indices name, once, in order",
        ));
    }
    if others
        .iter()
        .copied()
        .chain(calendars)
        .any(|record| record.recorded_at > known_at)
    {
        return Err(invalid("a swap's records are recorded by the cutoff"));
    }
    Ok(())
}

impl ResolvedDatedSwap {
    /// Its legs and index: a rates convention of two legs, one fixed and one floating, and
    /// the version of the index that leg pins.
    pub fn terms(&self) -> Result<DatedSwapTerms<'_>, ReferenceError> {
        let legs = swap_legs_of(&self.convention)?;
        Ok(DatedSwapTerms {
            legs,
            rate_index: pinned_index(&self.rate_index, legs.rate_index())?,
        })
    }

    /// The calendar `calendar_id` it holds.
    pub fn calendar(&self, calendar_id: &ReferenceDataId) -> Option<&MasterRecord> {
        self.calendars.iter().find(|record| {
            matches!(&record.definition, MasterDefinition::Calendar(calendar) if &calendar.calendar_id == calendar_id)
        })
    }

    /// Check the records on their own and against `known_at`, the cutoff they were
    /// resolved by: the terms ([`Self::terms`]); exactly the calendars the legs and the index
    /// name, in order of id; each record recorded by the cutoff. They are pinned with the
    /// references, so their effective intervals are not compared with later cutoffs.
    pub fn validate(&self, known_at: UtcTimestamp) -> Result<(), ReferenceError> {
        check_swap_records(
            &[&self.convention, &self.rate_index],
            &self.calendars,
            &self.terms()?.calendar_ids(),
            known_at,
        )
    }
}

impl<'a> DatedSwapTerms<'a> {
    /// The calendars its legs and its index name, each once.
    pub(crate) fn calendar_ids(&self) -> BTreeSet<&'a ReferenceDataId> {
        BTreeSet::from([
            &self.legs.fixed.calendar_id,
            &self.legs.floating.calendar_id,
            &self.rate_index.calendar_id,
        ])
    }
}

/// A configuration's cross-currency basis swap as resolved at a cutoff: its rates convention
/// in force, the rate index each leg pins, and each calendar in force that the legs and the
/// indices name, once. A snapshot holds it beside the dated swap, whose index its leg in the
/// bonds' currency pays.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResolvedCrossCurrencyBasis {
    /// The rates convention.
    pub convention: MasterRecord,
    /// The rate index its leg in the bonds' currency pins: the dated swap's.
    pub bond_rate_index: MasterRecord,
    /// The rate index its leg in the funding currency pins.
    pub funding_rate_index: MasterRecord,
    /// The calendars its legs and its indices name, each once.
    pub calendars: Vec<MasterRecord>,
}

/// A resolved cross-currency basis swap's legs and rate indices.
#[derive(Debug, Clone, Copy)]
pub struct CrossCurrencyBasisTerms<'a> {
    /// Its two legs.
    pub legs: CrossCurrencyBasisLegs<'a>,
    /// The rate index the bond leg pins.
    pub bond_rate_index: &'a RateIndexDefinition,
    /// The rate index the funding leg pins.
    pub funding_rate_index: &'a RateIndexDefinition,
}

impl<'a> CrossCurrencyBasisTerms<'a> {
    /// The calendars its legs and its indices name, each once.
    pub(crate) fn calendar_ids(&self) -> BTreeSet<&'a ReferenceDataId> {
        BTreeSet::from([
            &self.legs.bond.calendar_id,
            &self.legs.funding.calendar_id,
            &self.bond_rate_index.calendar_id,
            &self.funding_rate_index.calendar_id,
        ])
    }
}

impl ResolvedCrossCurrencyBasis {
    /// Its legs and indices: a rates convention of two legs on one calendar, each floating on
    /// an overnight index, in two currencies.
    pub fn terms(&self) -> Result<CrossCurrencyBasisTerms<'_>, ReferenceError> {
        let MasterDefinition::RateIndex(index) = &self.bond_rate_index.definition else {
            return Err(invalid("a swap's floating leg pays a rate index"));
        };
        let bond_pin = ReferencePin {
            id: index.rate_index_id.clone(),
            version: self.bond_rate_index.version,
        };
        let legs = rates_convention_of(&self.convention)?
            .cross_currency_basis_legs(&bond_pin)
            .map_err(invalid)?;
        let terms = CrossCurrencyBasisTerms {
            legs,
            bond_rate_index: index,
            funding_rate_index: pinned_index(&self.funding_rate_index, legs.funding_rate_index)?,
        };
        let indices = [terms.bond_rate_index, terms.funding_rate_index];
        if indices.map(|index| index.kind) != [RateIndexKind::Overnight; 2] {
            return Err(invalid(
                "a cross-currency basis swap's legs pay overnight indices",
            ));
        }
        if terms.bond_rate_index.currency == terms.funding_rate_index.currency {
            return Err(invalid(
                "a cross-currency basis swap's legs are in two currencies",
            ));
        }
        Ok(terms)
    }

    /// Check the records on their own and against `known_at`, the cutoff they were
    /// resolved by, as [`ResolvedDatedSwap::validate`] does.
    pub fn validate(&self, known_at: UtcTimestamp) -> Result<(), ReferenceError> {
        check_swap_records(
            &[
                &self.convention,
                &self.bond_rate_index,
                &self.funding_rate_index,
            ],
            &self.calendars,
            &self.terms()?.calendar_ids(),
            known_at,
        )
    }
}

/// Check a commit's rules and sets against the bonds and sets they name, each as of the
/// commit: a rule's bond is stored, and the rule applies to it
/// ([`PricingMethod::applies_to`]); a named set exists; each
/// security of a set is a stored government fixed bullet in the set's currency. A rule
/// version that has ended by its commit is checked only for its bond's identity, not its
/// bond's current terms, so a rule can be ended after its bond is deleted or changed:
/// pricing checks the bond it prices when it prices it.
pub(crate) fn validate_level_pricing_links(
    commit: &ReferenceCommit,
    master: &mut impl FnMut(&MasterKey, Version) -> Result<MasterRecord, ReferenceError>,
    bond_current: &mut impl FnMut(
        &convex_core::ids::InstrumentId,
    ) -> Result<Option<ReferenceRecord>, ReferenceError>,
    bond_version: &mut impl FnMut(
        &convex_core::ids::InstrumentId,
        Version,
    ) -> Result<Option<ReferenceRecord>, ReferenceError>,
) -> Result<(), ReferenceError> {
    for record in &commit.master_records {
        match &record.definition {
            MasterDefinition::PricingRule(rule) => {
                if rule.effective.has_ended_by(commit.recorded_at) {
                    // The bond's first revision proves its identity, whatever it is now.
                    let first = InstrumentPin {
                        id: rule.instrument_id.clone(),
                        version: Version::new(1).map_err(|_| invalid("invalid version"))?,
                    };
                    match exact_bond(commit, &first, bond_version) {
                        Err(ReferenceError::InvalidInput(_)) => {
                            return Err(invalid("a pricing rule names a stored bond"));
                        }
                        result => result.map(|_| ())?,
                    }
                } else {
                    let id: convex_core::ids::InstrumentId = rule.instrument_id.clone().into();
                    let bond = bond_at_commit(commit, &id, bond_current)?
                        .ok_or(invalid("a pricing rule names a stored bond"))?;
                    if !rule.applies_to(&bond) {
                        return Err(invalid(RULE_DOES_NOT_APPLY));
                    }
                    if rule.width.is_some() && !is_quoted_two_way(&bond) {
                        return Err(invalid(WIDTH_NEEDS_TWO_WAY));
                    }
                }
                if let Some(set) = &rule.benchmark_set_id {
                    ensure_master_exists(commit, &MasterKey::BenchmarkSet(set.clone()), master)?;
                }
            }
            MasterDefinition::BenchmarkSet(set) => {
                for security in &set.securities {
                    let pin = InstrumentPin {
                        id: security.instrument_id.clone(),
                        version: security.version,
                    };
                    let bond = exact_bond(commit, &pin, bond_version)?;
                    if !is_benchmark_bond(&bond, set.currency) {
                        return Err(invalid(
                            "a benchmark security is a government fixed bullet in the set's currency",
                        ));
                    }
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// Why a rule does not apply to a bond ([`PricingMethod::applies_to`]).
pub const RULE_DOES_NOT_APPLY: &str = "only a fixed bullet or a sinking-fund bond is quoted by a spread, against a benchmark set only those or a perpetual by price or yield, by a yield only those or a callable valued on its workouts, by a discount margin only a floating rate note, and by an OAS only a callable with European or Bermudan fixed-price calls and no other embedded terms; a G-spread reads a perpetual at its workout and any other bond at its maturity or average life";

/// Whether a rule quoting by `method`, against `benchmark_set_id` when it names one, with
/// its G-spread at `tenor_basis`, applies to `bond`: the method applies
/// ([`PricingMethod::applies_to`]), and a G-spread over the set reads a date the bond has.
fn rule_applies(
    method: &PricingMethod,
    benchmark_set_id: Option<&ReferenceDataId>,
    tenor_basis: TenorBasis,
    bond: &BondReferenceData,
) -> bool {
    let names_benchmark_set = benchmark_set_id.is_some();
    method.applies_to(names_benchmark_set, bond)
        && tenor_basis.applies_to(names_benchmark_set, bond)
}

/// A bond a rule may quote against a benchmark set, its G-spread over it: a level-priced
/// bond ([`is_level_priced`]), or a perpetual.
pub fn is_quoted_against_set(bond: &BondReferenceData) -> bool {
    is_level_priced(bond) || bond.is_perpetual()
}

/// Why a callable is not valued on its workouts ([`is_workout_callable`]).
pub const NOT_A_WORKOUT_CALLABLE: &str = "a callable is valued on its workouts only with European or Bermudan fixed-price calls, at most 128, and no other embedded terms";

/// Why an OAS does not quote a bond ([`is_oas_callable`]).
pub const NOT_AN_OAS_CALLABLE: &str = "an OAS quotes only a callable the HW1F model values: European or Bermudan fixed-price calls, none make-whole, and no other embedded terms";

/// A fixed callable the HW1F model values by its OAS: European or Bermudan fixed-price
/// calls, none make-whole, and nothing beyond its calls
/// ([`BondReferenceData::has_terms_beyond_calls`]).
pub fn is_oas_callable(bond: &BondReferenceData) -> bool {
    bond.bond_type == BondType::FixedCallable
        && bond.is_callable
        && !bond.call_schedule.is_empty()
        && !bond.call_schedule.iter().any(|call| call.is_make_whole)
        && !bond.has_terms_beyond_calls()
        && bond
            .contractual_terms
            .as_ref()
            .and_then(|terms| terms.call_terms.as_ref())
            .is_some_and(|call| call.style != CallStyle::American)
}

/// A fixed callable the workout model values: one the HW1F model values
/// ([`is_oas_callable`]), with at most [`MAX_WORKOUT_CALLS`] calls.
pub fn is_workout_callable(bond: &BondReferenceData) -> bool {
    bond.call_schedule.len() <= MAX_WORKOUT_CALLS && is_oas_callable(bond)
}

/// A fixed-coupon bullet with no embedded terms.
pub fn is_plain_bullet(bond: &BondReferenceData) -> bool {
    bond.bond_type == BondType::FixedBullet && !bond.has_embedded_terms()
}

/// A bond the level stage prices from a yield or a spread and the router values on its
/// fixed cash: a plain fixed bullet, or a sinking-fund bond with mandatory sinks.
pub fn is_level_priced(bond: &BondReferenceData) -> bool {
    is_plain_bullet(bond) || is_mandatory_sinker(bond)
}

/// A fixed bullet or a zero with no embedded terms: what is quoted two-way, so what a
/// rule's width applies to. Callables, floating rate notes and sinking-fund bonds are
/// quoted mid only.
pub fn is_quoted_two_way(bond: &BondReferenceData) -> bool {
    matches!(bond.bond_type, BondType::FixedBullet | BondType::ZeroCoupon)
        && !bond.has_embedded_terms()
}

/// What the pricing router values: a bond quoted two-way, or a sinking-fund bond with
/// mandatory sinks, mid only.
pub fn is_router_valued(bond: &BondReferenceData) -> bool {
    is_quoted_two_way(bond) || is_mandatory_sinker(bond)
}

/// Why a sinking-fund bond has no two-way: it is quoted mid only.
pub const SINKER_MID_ONLY: &str = "a sinking-fund bond is quoted mid only";

/// Why a rule's width is refused for a bond: only a bond quoted two-way takes one.
pub const WIDTH_NEEDS_TWO_WAY: &str =
    "a width applies only to a fixed bullet or a zero, the bonds quoted two-way";

/// A security a benchmark set may hold: a sovereign's plain bullet in the set's currency.
fn is_benchmark_bond(bond: &BondReferenceData, currency: Currency) -> bool {
    is_plain_bullet(bond) && bond.issuer_type == IssuerType::Sovereign && bond.currency == currency
}

/// The months a tenor names: a whole number of months (`M`) or years (`Y`) with no
/// leading zero, from 1 month to [`MAX_BENCHMARK_TENOR_MONTHS`].
pub fn tenor_months(tenor: &str) -> Result<u32, ReferenceError> {
    let refused =
        || invalid("a benchmark tenor is months or years such as 6M or 10Y, at most 50 years");
    let (number, per) = match (tenor.strip_suffix('M'), tenor.strip_suffix('Y')) {
        (Some(number), _) => (number, 1),
        (_, Some(number)) => (number, 12),
        _ => return Err(refused()),
    };
    if number.is_empty()
        || number.len() > 3
        || number.starts_with('0')
        || !number.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(refused());
    }
    let months = number
        .parse::<u32>()
        .ok()
        .and_then(|n| n.checked_mul(per))
        .ok_or_else(refused)?;
    if months > MAX_BENCHMARK_TENOR_MONTHS {
        return Err(refused());
    }
    Ok(months)
}

fn invalid(reason: &'static str) -> ReferenceError {
    ReferenceError::InvalidInput(reason)
}
