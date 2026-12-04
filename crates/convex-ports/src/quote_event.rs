//! Normalized quote events. Schema 1 carries a bond's quote, keyed by instrument and
//! source; schema 2 carries a rates-family observation, keyed by market data key and
//! source and naming the binding version it was normalized with. Sequences are per key
//! and session. Times are UTC Unix milliseconds; decimals are lossless strings on this
//! wire.

#![forbid(unsafe_code)]

use std::fmt::Debug;
use std::hash::Hash;

use async_trait::async_trait;
use convex_core::contracts::Version;
use convex_core::ids::InstrumentId;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use crate::market_data_keys::{MarketDataKey, ObservationKey, ObservationSide};
use crate::market_override::AppliedOverride;
use crate::{market_data::StreamError, TraitError};

/// Maximum fields in one image or delta.
pub const MAX_QUOTE_FIELDS: usize = 12;

/// Ordering and source-selection key. Sources are never silently composited.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuoteKey {
    /// Internal instrument identity.
    pub instrument_id: InstrumentId,
    /// Provider-neutral source identity.
    pub source: String,
}

/// Source classification, independent of recovery and freshness state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuoteQuality {
    /// Real-time observation.
    Live,
    /// Delayed observation.
    Delayed,
    /// Non-executable indicative observation.
    Indicative,
    /// Operator-supplied observation.
    Manual,
}

/// Explicit field units; no implicit price/yield/spread/rate conversion.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuoteUnit {
    /// Bond clean price per 100 face.
    PricePer100,
    /// Yield as a decimal, e.g. 0.04.
    YieldDecimal,
    /// Spread in basis points, e.g. 125.
    SpreadBasisPoints,
    /// Size in face amount, not lots.
    FaceAmount,
    /// Rate as a decimal, e.g. 0.0341.
    DecimalRate,
    /// Rate in percent, e.g. 3.41.
    PercentRate,
    /// A rate future's price, 100 less its rate in percent.
    FuturePrice100MinusRate,
    /// A CDS upfront as a fraction of notional.
    UpfrontFraction,
    /// FX swap points, in the pair's quoted pip scale.
    ForwardPoints,
    /// Units of quote currency per unit of base.
    ExchangeRate,
    /// An index level, such as an inflation index.
    IndexLevel,
    /// A discount factor.
    DiscountFactor,
    /// A survival probability.
    SurvivalProbability,
}

/// Supported bond quote fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuoteField {
    /// Bid clean price.
    BidPrice,
    /// Ask clean price.
    AskPrice,
    /// Supplied mid clean price.
    MidPrice,
    /// Last clean price.
    LastPrice,
    /// Bid yield.
    BidYield,
    /// Ask yield.
    AskYield,
    /// Supplied mid yield.
    MidYield,
    /// Bid spread.
    BidSpread,
    /// Ask spread.
    AskSpread,
    /// Supplied mid spread.
    MidSpread,
    /// Bid face amount.
    BidSize,
    /// Ask face amount.
    AskSize,
}

impl QuoteField {
    /// Only unit admitted for this schema's field.
    pub fn unit(self) -> QuoteUnit {
        match self {
            Self::BidPrice | Self::AskPrice | Self::MidPrice | Self::LastPrice => {
                QuoteUnit::PricePer100
            }
            Self::BidYield | Self::AskYield | Self::MidYield => QuoteUnit::YieldDecimal,
            Self::BidSpread | Self::AskSpread | Self::MidSpread => QuoteUnit::SpreadBasisPoints,
            Self::BidSize | Self::AskSize => QuoteUnit::FaceAmount,
        }
    }
}

/// A value at declared contract precision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuoteValue {
    /// Exact value. Numeric JSON tokens are rejected.
    #[serde(with = "decimal_string")]
    pub value: Decimal,
    /// Declared unit.
    pub unit: QuoteUnit,
}

/// A partial update distinguishes omission from deletion.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "action",
    content = "value",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum FieldUpdate {
    /// Retain the prior field and its original timestamp.
    Unchanged,
    /// Replace the field with a supplied value.
    Set(QuoteValue),
    /// Remove only this field.
    Clear,
}

/// One field instruction. Duplicate fields in an event are invalid.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuoteChange<F = QuoteField> {
    /// Field to change.
    pub field: F,
    /// Explicit operation.
    pub update: FieldUpdate,
}

/// Observable vendor-neutral control and data messages.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum QuoteEventKind<F = QuoteField> {
    /// Complete image; omitted fields are absent. Only Set instructions are allowed.
    Image {
        /// Image fields.
        fields: Vec<QuoteChange<F>>,
    },
    /// Delta; omitted and Unchanged fields retain their original observations.
    Delta {
        /// Field instructions.
        fields: Vec<QuoteChange<F>>,
    },
    /// Explicit session change; requires a new image before any fresh output.
    Reset,
    /// Liveness only. Must repeat the current data sequence; never refreshes fields.
    Heartbeat,
    /// Provider explicitly reports loss; an image is required.
    Gap,
    /// Source ends delivery for this key.
    Closed,
    /// Provider reports a bounded error code; an image is required for recovery.
    Error {
        /// Provider-neutral diagnostic code.
        code: String,
    },
}

/// What a quote event is keyed by, and the fields and schema that key carries.
pub trait QuoteSubject: Clone + PartialEq + Eq + Hash + Debug {
    /// The field family of this key's events.
    type Field: Copy + Ord + Eq + Debug;
    /// What one source's quotes are of; a key adds the source.
    type Subject: Clone + Eq + Hash;
    /// The only schema version that carries this key.
    const SCHEMA_VERSION: u32;
    /// Whether this key's events name the binding version they were normalized with.
    const NAMES_BINDING: bool;
    /// Validate the key's text.
    fn validate(&self) -> Result<(), TraitError>;
    /// What this key quotes.
    fn subject(&self) -> &Self::Subject;
    /// The only unit a field admits, when the schema fixes one. An observation's unit is
    /// its definition's, checked where the definition is read.
    fn fixed_unit(field: Self::Field) -> Option<QuoteUnit>;
    /// Whether a field holds a size rather than a usable level.
    fn is_size(field: Self::Field) -> bool;
    /// The bid and ask a quote must not cross.
    fn bid_ask() -> (Self::Field, Self::Field);
}

impl QuoteSubject for QuoteKey {
    type Field = QuoteField;
    type Subject = InstrumentId;
    const SCHEMA_VERSION: u32 = 1;
    const NAMES_BINDING: bool = false;

    fn validate(&self) -> Result<(), TraitError> {
        validate_text(self.instrument_id.as_str(), 128)?;
        validate_text(&self.source, 128)
    }

    fn subject(&self) -> &InstrumentId {
        &self.instrument_id
    }

    fn fixed_unit(field: QuoteField) -> Option<QuoteUnit> {
        Some(field.unit())
    }

    fn is_size(field: QuoteField) -> bool {
        matches!(field, QuoteField::BidSize | QuoteField::AskSize)
    }

    fn bid_ask() -> (QuoteField, QuoteField) {
        (QuoteField::BidPrice, QuoteField::AskPrice)
    }
}

impl QuoteSubject for ObservationKey {
    type Field = ObservationSide;
    type Subject = MarketDataKey;
    const SCHEMA_VERSION: u32 = 2;
    const NAMES_BINDING: bool = true;

    /// The key's identities validate as they are read.
    fn validate(&self) -> Result<(), TraitError> {
        Ok(())
    }

    fn subject(&self) -> &MarketDataKey {
        &self.market_data_key
    }

    fn fixed_unit(_: ObservationSide) -> Option<QuoteUnit> {
        None
    }

    fn is_size(_: ObservationSide) -> bool {
        false
    }

    fn bid_ask() -> (ObservationSide, ObservationSide) {
        (ObservationSide::Bid, ObservationSide::Ask)
    }
}

/// A rates-family observation: a schema 2 event keyed by market data key and source.
pub type ObservationEvent = QuoteEvent<ObservationKey>;

/// Normalized envelope: schema 1 for a bond's quote, schema 2 for an observation. Data
/// sequence starts at 1; reset uses 0.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    deny_unknown_fields,
    bound(
        serialize = "K: Serialize, K::Field: Serialize",
        deserialize = "K: Deserialize<'de>, K::Field: Deserialize<'de>"
    )
)]
pub struct QuoteEvent<K: QuoteSubject = QuoteKey> {
    /// Contract version: 1 for a bond's quote, 2 for an observation.
    pub schema_version: u32,
    /// Ordering/source key.
    pub key: K,
    /// The source binding version an observation was normalized with; absent on schema 1.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binding_version: Option<Version>,
    /// Source connection/session identity.
    pub session: String,
    /// Per-key data sequence; controls carry the last observed sequence.
    pub sequence: u64,
    /// Original source observation time.
    pub source_time_ms: i64,
    /// Recorded receipt time, preserved in replay.
    pub receive_time_ms: i64,
    /// Delivery classification.
    pub quality: QuoteQuality,
    /// Whether consumption is permitted by the supplying adapter.
    pub entitled: bool,
    /// Opaque entitlement labels, retained for downstream policy.
    pub entitlement_tags: Vec<String>,
    /// Optional permitted hash/reference to raw evidence, never raw licensed payload.
    pub evidence_reference: Option<String>,
    /// Data/control content.
    pub event: QuoteEventKind<K::Field>,
}

impl<K: QuoteSubject> QuoteEvent<K> {
    /// Validate structure, resource bounds and field units. Temporal policy is applied by the assembler.
    pub fn validate(&self) -> Result<(), TraitError> {
        if self.schema_version != K::SCHEMA_VERSION {
            return Err(TraitError::InvalidInput("unsupported quote event schema"));
        }
        if self.binding_version.is_some() != K::NAMES_BINDING {
            return Err(TraitError::InvalidInput(
                "an observation names its binding version, and a bond quote none",
            ));
        }
        self.key.validate()?;
        validate_text(&self.session, 128)?;
        if self.source_time_ms < 0 || self.receive_time_ms < 0 {
            return Err(TraitError::InvalidInput("negative market timestamp"));
        }
        if self.entitlement_tags.len() > 16 {
            return Err(TraitError::CapacityExceeded);
        }
        for tag in &self.entitlement_tags {
            validate_text(tag, 128)?;
        }
        if let Some(reference) = &self.evidence_reference {
            validate_text(reference, 512)?;
        }
        match &self.event {
            QuoteEventKind::Image { fields } | QuoteEventKind::Delta { fields } => {
                if self.sequence == 0 || fields.len() > MAX_QUOTE_FIELDS {
                    return Err(TraitError::InvalidInput(
                        "invalid quote sequence or field count",
                    ));
                }
                let mut seen = std::collections::BTreeSet::new();
                for change in fields {
                    if !seen.insert(change.field) {
                        return Err(TraitError::InvalidInput("duplicate quote field"));
                    }
                    if matches!(self.event, QuoteEventKind::Image { .. })
                        && !matches!(change.update, FieldUpdate::Set(_))
                    {
                        return Err(TraitError::InvalidInput("image requires Set fields"));
                    }
                    if let FieldUpdate::Set(value) = &change.update {
                        if K::fixed_unit(change.field).is_some_and(|unit| unit != value.unit)
                            || (value.unit == QuoteUnit::FaceAmount && value.value < Decimal::ZERO)
                        {
                            return Err(TraitError::InvalidInput(
                                "wrong quote unit or negative size",
                            ));
                        }
                    }
                }
            }
            QuoteEventKind::Reset if self.sequence != 0 => {
                return Err(TraitError::InvalidInput("reset sequence must be zero"))
            }
            QuoteEventKind::Error { code } => validate_text(code, 128)?,
            _ => {}
        }
        Ok(())
    }
}

/// Validate bounded identifiers and diagnostic text.
pub fn validate_text(value: &str, maximum: usize) -> Result<(), TraitError> {
    if value.is_empty()
        || value.len() > maximum
        || value.trim() != value
        || value.chars().any(char::is_control)
    {
        return Err(TraitError::InvalidInput("invalid market identifier/text"));
    }
    Ok(())
}

/// Pull delivery for deterministic replay. EOF is Closed; invalid records are Failure.
#[async_trait]
pub trait QuoteEventSource: Send {
    /// Read one event; no hidden task, buffering queue or wall-clock scheduling.
    async fn next_event(&mut self) -> Result<QuoteEvent, StreamError>;
}

mod decimal_string {
    use rust_decimal::Decimal;
    use serde::{Deserialize, Deserializer, Serializer};
    pub fn serialize<S: Serializer>(value: &Decimal, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&value.to_string())
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Decimal, D::Error> {
        let value = String::deserialize(deserializer)?;
        Decimal::from_str_exact(&value).map_err(serde::de::Error::custom)
    }
}

/// Recovery and usability of retained observations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DataState {
    /// A complete image has not arrived.
    AwaitingImage,
    /// Complete, timely real-time delivery.
    Live,
    /// Source reports delay.
    Delayed,
    /// Source reports indicative data.
    Indicative,
    /// Operator supplied data.
    Manual,
    /// At least one retained field exceeds the configured source/receipt age.
    Stale,
    /// Delivery lost data; no deltas are admitted until an image.
    Gap,
    /// Invalid input quarantined; an image is required.
    Invalid,
    /// Delivery closed; an image is required before reopening.
    Closed,
    /// Consumption entitlement was revoked.
    Unauthorized,
    /// Valid image/delta with no usable price, yield or spread.
    Incomplete,
}

/// One field's original observation. Partial updates never refresh untouched fields.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FieldObservation {
    /// Exact value and unit.
    pub value: QuoteValue,
    /// Original source time, UTC Unix milliseconds.
    pub source_time_ms: i64,
    /// Original receipt time, UTC Unix milliseconds.
    pub receive_time_ms: i64,
    /// Sequence that supplied this field.
    pub sequence: u64,
}

/// The field of its quote a valuation read the bond's mark from, as observed: the level
/// under a rule that quotes the bond by one, else its price. A Live result carries it, as
/// Live keeps no snapshot: the bond's own quote, not the curves or benchmarks it also read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuoteInput {
    /// The field read.
    pub field: QuoteField,
    /// Its value, exact with its unit, its source and receipt times, and its sequence.
    pub observation: FieldObservation,
    /// The override the value came from: a manual quote in place of the source's own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub market_override: Option<AppliedOverride>,
}

/// Last retained quote with explicit status. Only Live is admitted to the current graph.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    deny_unknown_fields,
    bound(
        serialize = "K: Serialize, K::Field: Serialize",
        deserialize = "K: Deserialize<'de>, K::Field: Deserialize<'de>"
    )
)]
pub struct QuoteSnapshot<K: QuoteSubject = QuoteKey> {
    /// Complete source/session/version/entitlement provenance of the last accepted data event.
    pub watermark: QuoteEvent<K>,
    /// Assembled fields with their individual ages.
    #[serde(deserialize_with = "deserialize_observations")]
    pub fields: std::collections::BTreeMap<K::Field, FieldObservation>,
    /// Current recovery/freshness status.
    pub state: DataState,
}

fn deserialize_observations<'de, D: serde::Deserializer<'de>, F: Deserialize<'de> + Ord>(
    deserializer: D,
) -> Result<std::collections::BTreeMap<F, FieldObservation>, D::Error> {
    struct Visitor<F>(std::marker::PhantomData<F>);
    impl<'de, F: Deserialize<'de> + Ord> serde::de::Visitor<'de> for Visitor<F> {
        type Value = std::collections::BTreeMap<F, FieldObservation>;
        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("at most 12 unique field observations")
        }
        fn visit_map<A: serde::de::MapAccess<'de>>(
            self,
            mut map: A,
        ) -> Result<Self::Value, A::Error> {
            let mut fields = std::collections::BTreeMap::new();
            while let Some((key, value)) = map.next_entry()? {
                if fields.len() == MAX_QUOTE_FIELDS || fields.insert(key, value).is_some() {
                    return Err(serde::de::Error::custom(
                        "duplicate/oversized field observations",
                    ));
                }
            }
            Ok(fields)
        }
    }
    deserializer.deserialize_map(Visitor(std::marker::PhantomData))
}
