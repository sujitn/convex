//! Market data keys, observable definitions and source bindings.
//!
//! Convex owns one key per observable. A key names what is observed (its kind, subject and
//! schedule), never who supplies it: a provider's identifier, field names and scale live
//! only in a [`SourceBinding`] for one source. A key is the canonical rendering of its
//! definition's identity, so two definitions of the same observable cannot coexist under
//! two names. Roll, stub and business-day rules come from the convention master and are
//! never inferred. A definition holds no value and no date of observation: values arrive
//! as schema 2 quote events naming the binding version they were normalized with.
#![forbid(unsafe_code)]

use convex_core::contracts::{
    BusinessDate, CurveId, EntityId, ExactDecimal, IndexId, InstrumentId, ReferenceDataId, SourceId,
};
use convex_core::futures::{FuturesConvexityPolicy, FuturesSettlement, RateAccrual};
use convex_core::ids::{CurrencyPair, Tenor, YearMonth};
use convex_core::types::SpreadType;
use convex_core::Currency;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::fmt;

use crate::curve_definition::AtCommit;
use crate::futures_reference::FuturesDefinition;
use crate::quote_event::QuoteUnit;
use crate::reference_master::{
    EffectiveInterval, ExternalIdentifier, MasterDefinition, MasterKey, MasterRecord,
    RateIndexDefinition, RateIndexKind, ReferencePin, ReferenceProvenance,
};
use crate::reference_repository::ReferenceError;

/// Longest market data key, in bytes; the reference token grammar's own bound.
pub const MAX_MARKET_DATA_KEY_BYTES: usize = 128;
/// Longest provider field name, in bytes.
pub const MAX_PROVIDER_FIELD_BYTES: usize = 64;
/// Longest tenor, schedule or model time an observable may name, in years.
pub const MAX_OBSERVABLE_YEARS: u32 = 150;
/// Largest scale a binding may apply to a provider value.
const MAX_BINDING_SCALE: Decimal = Decimal::from_parts(1_000_000, 0, 0, false, 0);

/// Convex's identity of one observable, such as `ois:USD.SOFR:5Y`.
///
/// It is the canonical rendering of the definition it names
/// ([`ObservableDefinition::canonical_key`]): `kind:subject[:schedule][:qualifier]`,
/// whose subject parts are separated by `/`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct MarketDataKey(ReferenceDataId);

impl MarketDataKey {
    /// Validate a key's token grammar (1–128 ASCII characters, `[A-Za-z0-9_.:/-]`).
    pub fn new(value: impl Into<String>) -> Result<Self, ReferenceError> {
        ReferenceDataId::new(value)
            .map(Self)
            .map_err(|_| ReferenceError::InvalidInput("invalid market data key"))
    }

    /// The exact key text.
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

impl fmt::Display for MarketDataKey {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// One source's quotes of one observable: the identity of its binding, and of its events.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ObservationKey {
    /// The observable.
    pub market_data_key: MarketDataKey,
    /// The source supplying it; sources are never composited.
    pub source: SourceId,
}

/// A bond level's measure: what the quoted number is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LevelMeasure {
    /// Clean price per 100 face.
    Price,
    /// Yield to the bond's own workout, as a decimal.
    Yield,
    /// A spread of the named type, in basis points.
    Spread(SpreadType),
}

/// A curve value an upstream curve system publishes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CurveValueMeasure {
    /// A zero rate.
    ZeroRate,
    /// A discount factor.
    DiscountFactor,
    /// A survival probability.
    SurvivalProbability,
    /// A zero spread over a base curve.
    ZeroSpread,
}

/// What an observable is, with the identities its key renders.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ObservableKind {
    /// A deposit rate on a rate index.
    Deposit {
        /// The rate index resource.
        rate_index_id: ReferenceDataId,
    },
    /// An overnight indexed swap rate.
    Ois {
        /// The overnight index resource.
        rate_index_id: ReferenceDataId,
    },
    /// An overnight index future's price.
    OisFuture {
        /// The overnight index resource.
        rate_index_id: ReferenceDataId,
        /// The listed contract.
        futures_id: InstrumentId,
    },
    /// How far an overnight index future's rate is above the forward rate over its window.
    FuturesConvexity {
        /// The overnight index resource.
        rate_index_id: ReferenceDataId,
        /// The listed contract.
        futures_id: InstrumentId,
    },
    /// An interest rate swap's par rate.
    Swap {
        /// The floating leg's rate index resource.
        rate_index_id: ReferenceDataId,
    },
    /// A forward rate agreement's rate.
    Fra {
        /// The rate index resource.
        rate_index_id: ReferenceDataId,
    },
    /// A term rate future's price.
    RateFuture {
        /// The rate index resource.
        rate_index_id: ReferenceDataId,
        /// The listed contract.
        futures_id: InstrumentId,
    },
    /// A same-currency tenor basis spread, paid on the basis index.
    TenorBasis {
        /// The reference leg's rate index resource.
        rate_index_id: ReferenceDataId,
        /// The leg that pays the spread.
        basis_rate_index_id: ReferenceDataId,
    },
    /// A cross-currency basis spread on one leg's index.
    CrossCurrencyBasis {
        /// The currency pair.
        pair: CurrencyPair,
        /// The rate index resource of the leg that pays the spread.
        rate_index_id: ReferenceDataId,
    },
    /// A repo rate for one collateral class.
    RepoRate {
        /// The collateral class.
        collateral_id: ReferenceDataId,
        /// The cash currency.
        currency: Currency,
    },
    /// An FX spot rate, in quote currency per unit of base.
    FxSpot {
        /// The currency pair.
        pair: CurrencyPair,
    },
    /// FX swap points over spot.
    FxSwapPoints {
        /// The currency pair.
        pair: CurrencyPair,
    },
    /// A single-name CDS par spread.
    CdsParSpread {
        /// The reference entity.
        entity_id: EntityId,
        /// The seniority label, as a credit curve role names it.
        seniority: ReferenceDataId,
        /// The premium currency.
        currency: Currency,
    },
    /// A single-name CDS upfront over a standard running coupon.
    CdsUpfront {
        /// The reference entity.
        entity_id: EntityId,
        /// The seniority label, as a credit curve role names it.
        seniority: ReferenceDataId,
        /// The premium currency.
        currency: Currency,
        /// The standard running coupon, in basis points.
        running_coupon_bps: u32,
    },
    /// A zero-coupon inflation swap rate.
    InflationZeroCoupon {
        /// The inflation index.
        index_id: IndexId,
    },
    /// A year-on-year inflation swap rate.
    InflationYearOnYear {
        /// The inflation index.
        index_id: IndexId,
    },
    /// A bond's quoted level. Its values are the bond's own quotes; none arrive as
    /// observations.
    BondLevel {
        /// The bond.
        instrument_id: InstrumentId,
        /// What the level is.
        measure: LevelMeasure,
    },
    /// A rate index's fixing. Its values are published fixings; none arrive as
    /// observations.
    Fixing {
        /// The fixing index.
        index_id: IndexId,
    },
    /// A value an upstream curve system publishes for one curve.
    CurveValue {
        /// The curve.
        curve_id: CurveId,
        /// What the value is.
        measure: CurveValueMeasure,
    },
}

/// When an observable's instrument starts and ends. Dates come from the convention
/// master's rules at build; a key never infers them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ObservableSchedule {
    /// Starting at spot, for a tenor.
    Spot {
        /// Tenor from spot.
        tenor: Tenor,
    },
    /// Starting a tenor after spot, for a tenor: 1Y1Y.
    ForwardStart {
        /// Start, after spot.
        start: Tenor,
        /// Tenor from the start.
        tenor: Tenor,
    },
    /// A listed contract month.
    Imm {
        /// Contract year and month.
        contract: YearMonth,
    },
    /// From a policy meeting's effective date to the next.
    MeetingDated {
        /// The meeting date.
        meeting: BusinessDate,
    },
    /// Explicit dates, for broken-dated swaps, stubs and one-off marks. A key with these
    /// ends at maturity: its definition's interval does.
    Explicit {
        /// Start date.
        start: BusinessDate,
        /// End date, after the start.
        end: BusinessDate,
    },
    /// A model time on the curve's own time basis, for a curve value.
    ModelTime {
        /// Years, from 0 to 150.
        years: ExactDecimal,
    },
}

/// The sides a definition consumes, or a binding supplies.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SuppliedSides {
    /// A mid only.
    Mid,
    /// A bid and an ask.
    BidAsk,
    /// A bid, an ask and a mid.
    BidAskMid,
}

impl SuppliedSides {
    /// Whether a side is among these.
    pub fn has(self, side: ObservationSide) -> bool {
        match side {
            ObservationSide::Mid => matches!(self, Self::Mid | Self::BidAskMid),
            ObservationSide::Bid | ObservationSide::Ask => {
                matches!(self, Self::BidAsk | Self::BidAskMid)
            }
        }
    }
}

/// One side of an observation's quote.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ObservationSide {
    /// Bid.
    Bid,
    /// Ask.
    Ask,
    /// Mid.
    Mid,
}

/// Convex's definition of one observable: its key, what it is, when its instrument runs,
/// its convention, its unit and the sides it consumes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ObservableDefinition {
    /// The key, which must render from this definition's own fields.
    pub market_data_key: MarketDataKey,
    /// What is observed. A key's kind never changes from one version to the next.
    pub kind: ObservableKind,
    /// When its instrument runs; absent for a spot rate, a bond level or a fixing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schedule: Option<ObservableSchedule>,
    /// Convention resource, required by every kind whose dates come from one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub convention: Option<ReferencePin>,
    /// Distinguishes a non-standard convention on the same subject and schedule.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub qualifier: Option<ReferenceDataId>,
    /// Unit of every value, which a binding's scale produces.
    pub unit: QuoteUnit,
    /// Sides consumed.
    pub sides: SuppliedSides,
    /// Economic validity; an explicit-dated key's ends at its maturity.
    pub effective: EffectiveInterval,
    /// Source evidence.
    pub provenance: ReferenceProvenance,
}

/// The schedule forms a kind accepts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScheduleForm {
    None,
    Spot,
    ForwardStart,
    Imm,
    MeetingDated,
    Explicit,
    ModelTime,
}

impl ObservableSchedule {
    fn form(&self) -> ScheduleForm {
        match self {
            Self::Spot { .. } => ScheduleForm::Spot,
            Self::ForwardStart { .. } => ScheduleForm::ForwardStart,
            Self::Imm { .. } => ScheduleForm::Imm,
            Self::MeetingDated { .. } => ScheduleForm::MeetingDated,
            Self::Explicit { .. } => ScheduleForm::Explicit,
            Self::ModelTime { .. } => ScheduleForm::ModelTime,
        }
    }

    /// Bounds: positive tenors within 150 years, a real contract month, ordered dates.
    pub fn validate(&self) -> Result<(), ReferenceError> {
        match self {
            Self::Spot { tenor } => validate_tenor(tenor),
            Self::ForwardStart { start, tenor } => {
                validate_tenor(start)?;
                validate_tenor(tenor)
            }
            Self::Imm { contract } => {
                if !is_supported_month(*contract) {
                    return Err(invalid("an IMM contract is a month of 1900 to 2200"));
                }
                Ok(())
            }
            Self::MeetingDated { .. } => Ok(()),
            Self::Explicit { start, end } => {
                if end.date() <= start.date()
                    || start.date().days_between(&end.date())
                        > i64::from(MAX_OBSERVABLE_YEARS) * 366
                {
                    return Err(invalid(
                        "explicit dates end after they start, within 150 years",
                    ));
                }
                Ok(())
            }
            Self::ModelTime { years } => {
                let years = years.decimal();
                if years.is_sign_negative() || years > Decimal::from(MAX_OBSERVABLE_YEARS) {
                    return Err(invalid("a model time is 0 to 150 years"));
                }
                Ok(())
            }
        }
    }

    /// The schedule's part of a key.
    fn render(&self) -> String {
        match self {
            Self::Spot { tenor } => tenor.to_string(),
            Self::ForwardStart { start, tenor } => format!("{start}{tenor}"),
            Self::Imm { contract } => format!("imm.{contract}"),
            Self::MeetingDated { meeting } => format!("mtg.{}", String::from(*meeting)),
            Self::Explicit { start, end } => {
                format!("{}.{}", String::from(*start), String::from(*end))
            }
            Self::ModelTime { years } => format!("t{}", years.decimal().normalize()),
        }
    }
}

/// Whether `month` is a calendar month of 1900 to 2200.
pub(crate) fn is_supported_month(month: YearMonth) -> bool {
    (1..=12).contains(&month.month) && (1900..=2200).contains(&month.year)
}

fn validate_tenor(tenor: &Tenor) -> Result<(), ReferenceError> {
    let (count, most) = match tenor {
        Tenor::Days(n) => (*n, MAX_OBSERVABLE_YEARS * 366),
        Tenor::Weeks(n) => (*n, MAX_OBSERVABLE_YEARS * 53),
        Tenor::Months(n) => (*n, MAX_OBSERVABLE_YEARS * 12),
        Tenor::Years(n) => (*n, MAX_OBSERVABLE_YEARS),
    };
    if count == 0 || count > most {
        return Err(invalid("a tenor is positive and at most 150 years"));
    }
    Ok(())
}

impl ObservableKind {
    /// The kind's part of a key.
    fn token(&self) -> &'static str {
        match self {
            Self::Deposit { .. } => "deposit",
            Self::Ois { .. } => "ois",
            Self::OisFuture { .. } => "ois_future",
            Self::FuturesConvexity { .. } => "futures_convexity",
            Self::Swap { .. } => "swap",
            Self::Fra { .. } => "fra",
            Self::RateFuture { .. } => "rate_future",
            Self::TenorBasis { .. } => "tenor_basis",
            Self::CrossCurrencyBasis { .. } => "xccy_basis",
            Self::RepoRate { .. } => "repo",
            Self::FxSpot { .. } => "fx_spot",
            Self::FxSwapPoints { .. } => "fx_points",
            Self::CdsParSpread { .. } => "cds_spread",
            Self::CdsUpfront { .. } => "cds_upfront",
            Self::InflationZeroCoupon { .. } => "inflation_zc",
            Self::InflationYearOnYear { .. } => "inflation_yoy",
            Self::BondLevel { .. } => "bond",
            Self::Fixing { .. } => "fixing",
            Self::CurveValue { .. } => "curve_value",
        }
    }

    /// The subject's parts of a key, in order.
    fn subject(&self) -> Vec<String> {
        fn pair(pair: &CurrencyPair) -> String {
            format!("{}{}", pair.base, pair.quote)
        }
        match self {
            Self::Deposit { rate_index_id }
            | Self::Ois { rate_index_id }
            | Self::OisFuture { rate_index_id, .. }
            | Self::FuturesConvexity { rate_index_id, .. }
            | Self::Swap { rate_index_id }
            | Self::Fra { rate_index_id }
            | Self::RateFuture { rate_index_id, .. } => vec![rate_index_id.to_string()],
            Self::TenorBasis {
                rate_index_id,
                basis_rate_index_id,
            } => vec![rate_index_id.to_string(), basis_rate_index_id.to_string()],
            Self::CrossCurrencyBasis {
                pair: currencies,
                rate_index_id,
            } => vec![pair(currencies), rate_index_id.to_string()],
            Self::RepoRate {
                collateral_id,
                currency,
            } => vec![collateral_id.to_string(), currency.to_string()],
            Self::FxSpot { pair: currencies } | Self::FxSwapPoints { pair: currencies } => {
                vec![pair(currencies)]
            }
            Self::CdsParSpread {
                entity_id,
                seniority,
                currency,
            } => vec![
                entity_id.to_string(),
                seniority.to_string(),
                currency.to_string(),
            ],
            Self::CdsUpfront {
                entity_id,
                seniority,
                currency,
                running_coupon_bps,
            } => vec![
                entity_id.to_string(),
                seniority.to_string(),
                currency.to_string(),
                format!("{running_coupon_bps}bp"),
            ],
            Self::InflationZeroCoupon { index_id }
            | Self::InflationYearOnYear { index_id }
            | Self::Fixing { index_id } => vec![index_id.to_string()],
            Self::BondLevel {
                instrument_id,
                measure,
            } => vec![instrument_id.to_string(), measure.token().into()],
            Self::CurveValue { curve_id, measure } => {
                vec![curve_id.to_string(), measure.token().into()]
            }
        }
    }

    /// The schedule forms this kind accepts.
    fn schedules(&self) -> &'static [ScheduleForm] {
        use ScheduleForm as S;
        match self {
            Self::Deposit { .. }
            | Self::RepoRate { .. }
            | Self::FxSwapPoints { .. }
            | Self::CdsParSpread { .. }
            | Self::CdsUpfront { .. }
            | Self::InflationZeroCoupon { .. }
            | Self::InflationYearOnYear { .. } => &[S::Spot, S::Explicit],
            Self::Ois { .. } => &[S::Spot, S::ForwardStart, S::MeetingDated, S::Explicit],
            Self::OisFuture { .. } | Self::FuturesConvexity { .. } | Self::RateFuture { .. } => {
                &[S::Imm]
            }
            Self::Swap { .. } | Self::TenorBasis { .. } | Self::CrossCurrencyBasis { .. } => {
                &[S::Spot, S::ForwardStart, S::Explicit]
            }
            Self::Fra { .. } => &[S::ForwardStart, S::Explicit],
            Self::FxSpot { .. } | Self::BondLevel { .. } | Self::Fixing { .. } => &[S::None],
            Self::CurveValue { .. } => &[S::ModelTime],
        }
    }

    /// The units this kind's values may take.
    fn units(&self) -> &'static [QuoteUnit] {
        use QuoteUnit as U;
        const RATE: &[QuoteUnit] = &[U::DecimalRate, U::PercentRate];
        match self {
            Self::Deposit { .. }
            | Self::Ois { .. }
            | Self::Swap { .. }
            | Self::Fra { .. }
            | Self::RepoRate { .. }
            | Self::InflationZeroCoupon { .. }
            | Self::InflationYearOnYear { .. }
            | Self::Fixing { .. } => RATE,
            Self::OisFuture { .. } | Self::RateFuture { .. } => &[U::FuturePrice100MinusRate],
            Self::FuturesConvexity { .. } => &[U::DecimalRate],
            Self::TenorBasis { .. }
            | Self::CrossCurrencyBasis { .. }
            | Self::CdsParSpread { .. } => &[U::SpreadBasisPoints],
            Self::CdsUpfront { .. } => &[U::UpfrontFraction],
            Self::FxSpot { .. } => &[U::ExchangeRate],
            Self::FxSwapPoints { .. } => &[U::ForwardPoints],
            Self::BondLevel { measure, .. } => match measure {
                LevelMeasure::Price => &[U::PricePer100],
                LevelMeasure::Yield => &[U::YieldDecimal],
                LevelMeasure::Spread(_) => &[U::SpreadBasisPoints],
            },
            Self::CurveValue { measure, .. } => match measure {
                CurveValueMeasure::ZeroRate => RATE,
                CurveValueMeasure::DiscountFactor => &[U::DiscountFactor],
                CurveValueMeasure::SurvivalProbability => &[U::SurvivalProbability],
                CurveValueMeasure::ZeroSpread => {
                    &[U::DecimalRate, U::PercentRate, U::SpreadBasisPoints]
                }
            },
        }
    }

    /// Whether a parallel shift moves its value: a curve's zero rate or zero spread.
    #[must_use]
    pub fn takes_parallel_shift(&self) -> bool {
        matches!(
            self,
            Self::CurveValue {
                measure: CurveValueMeasure::ZeroRate | CurveValueMeasure::ZeroSpread,
                ..
            }
        )
    }

    /// The sides this kind's values may be supplied on: a curve value, a fixing or a future's
    /// convexity is a mid.
    fn sides(&self) -> &'static [SuppliedSides] {
        use SuppliedSides as S;
        match self {
            Self::CurveValue { .. } | Self::Fixing { .. } | Self::FuturesConvexity { .. } => {
                &[S::Mid]
            }
            Self::Deposit { .. }
            | Self::Ois { .. }
            | Self::OisFuture { .. }
            | Self::Swap { .. }
            | Self::Fra { .. }
            | Self::RateFuture { .. }
            | Self::TenorBasis { .. }
            | Self::CrossCurrencyBasis { .. }
            | Self::RepoRate { .. }
            | Self::FxSpot { .. }
            | Self::FxSwapPoints { .. }
            | Self::CdsParSpread { .. }
            | Self::CdsUpfront { .. }
            | Self::InflationZeroCoupon { .. }
            | Self::InflationYearOnYear { .. }
            | Self::BondLevel { .. } => &[S::Mid, S::BidAsk, S::BidAskMid],
        }
    }

    /// The convention this kind's dates come from: a rates convention of one leg for a
    /// deposit, FRA or repo and two for a swap or a basis swap, an FX convention for an FX
    /// spot or forward, an inflation swap convention for an inflation swap, and `None` for a
    /// kind that takes no convention.
    fn required_convention(&self) -> Option<RequiredConvention<'_>> {
        match self {
            Self::Deposit { .. } | Self::Fra { .. } | Self::RepoRate { .. } => {
                Some(RequiredConvention::Rates { legs: 1 })
            }
            Self::Ois { .. }
            | Self::Swap { .. }
            | Self::TenorBasis { .. }
            | Self::CrossCurrencyBasis { .. } => Some(RequiredConvention::Rates { legs: 2 }),
            Self::InflationZeroCoupon { index_id } | Self::InflationYearOnYear { index_id } => {
                Some(RequiredConvention::InflationSwap { index_id })
            }
            Self::FxSpot { pair } | Self::FxSwapPoints { pair } => {
                Some(RequiredConvention::Fx { pair })
            }
            Self::OisFuture { .. }
            | Self::FuturesConvexity { .. }
            | Self::RateFuture { .. }
            | Self::CdsParSpread { .. }
            | Self::CdsUpfront { .. }
            | Self::BondLevel { .. }
            | Self::Fixing { .. }
            | Self::CurveValue { .. } => None,
        }
    }

    /// The one currency this kind's own identity names, if it names one.
    pub(crate) fn currency(&self) -> Option<Currency> {
        match self {
            Self::RepoRate { currency, .. }
            | Self::CdsParSpread { currency, .. }
            | Self::CdsUpfront { currency, .. } => Some(*currency),
            Self::Deposit { .. }
            | Self::Ois { .. }
            | Self::OisFuture { .. }
            | Self::FuturesConvexity { .. }
            | Self::Swap { .. }
            | Self::Fra { .. }
            | Self::RateFuture { .. }
            | Self::TenorBasis { .. }
            | Self::CrossCurrencyBasis { .. }
            | Self::FxSpot { .. }
            | Self::FxSwapPoints { .. }
            | Self::InflationZeroCoupon { .. }
            | Self::InflationYearOnYear { .. }
            | Self::BondLevel { .. }
            | Self::Fixing { .. }
            | Self::CurveValue { .. } => None,
        }
    }

    /// The rate index resources this kind names.
    pub(crate) fn rate_indices(&self) -> Vec<&ReferenceDataId> {
        match self {
            Self::Deposit { rate_index_id }
            | Self::Ois { rate_index_id }
            | Self::OisFuture { rate_index_id, .. }
            | Self::FuturesConvexity { rate_index_id, .. }
            | Self::Swap { rate_index_id }
            | Self::Fra { rate_index_id }
            | Self::RateFuture { rate_index_id, .. }
            | Self::CrossCurrencyBasis { rate_index_id, .. } => vec![rate_index_id],
            Self::TenorBasis {
                rate_index_id,
                basis_rate_index_id,
            } => vec![rate_index_id, basis_rate_index_id],
            Self::RepoRate { .. }
            | Self::FxSpot { .. }
            | Self::FxSwapPoints { .. }
            | Self::CdsParSpread { .. }
            | Self::CdsUpfront { .. }
            | Self::InflationZeroCoupon { .. }
            | Self::InflationYearOnYear { .. }
            | Self::BondLevel { .. }
            | Self::Fixing { .. }
            | Self::CurveValue { .. } => Vec::new(),
        }
    }

    /// The rate or inflation indices this kind names, as reference records.
    pub(crate) fn index_keys(&self) -> Vec<MasterKey> {
        match self {
            Self::InflationZeroCoupon { index_id } | Self::InflationYearOnYear { index_id } => {
                vec![MasterKey::InflationIndex(index_id.clone())]
            }
            _ => self
                .rate_indices()
                .into_iter()
                .map(|id| MasterKey::RateIndex(id.clone()))
                .collect(),
        }
    }

    /// Whether this kind's values arrive as observation events. A bond level's are the
    /// bond's own quotes and a fixing's are published fixings.
    pub fn is_observed(&self) -> bool {
        !matches!(self, Self::BondLevel { .. } | Self::Fixing { .. })
    }

    fn validate(&self) -> Result<(), ReferenceError> {
        match self {
            Self::CrossCurrencyBasis { pair, .. }
            | Self::FxSpot { pair }
            | Self::FxSwapPoints { pair } => check_currency_pair(pair),
            Self::CdsUpfront {
                running_coupon_bps, ..
            } if *running_coupon_bps == 0 || *running_coupon_bps > 10_000 => {
                Err(invalid("a running coupon is 1 to 10,000 basis points"))
            }
            Self::TenorBasis {
                rate_index_id,
                basis_rate_index_id,
            } if rate_index_id == basis_rate_index_id => {
                Err(invalid("a tenor basis names two rate indices"))
            }
            _ => Ok(()),
        }
    }
}

impl LevelMeasure {
    fn token(self) -> &'static str {
        match self {
            Self::Price => "price",
            Self::Yield => "yield",
            Self::Spread(spread) => match spread {
                SpreadType::ZSpread => "z_spread",
                SpreadType::GSpread => "g_spread",
                SpreadType::ISpread => "i_spread",
                SpreadType::AssetSwapPar => "asw_par",
                SpreadType::AssetSwapProceeds => "asw_proceeds",
                SpreadType::AssetSwapYieldYield => "asw_yield_yield",
                SpreadType::CrossCurrencyAssetSwapYieldYield => "xccy_asw_yield_yield",
                SpreadType::OAS => "oas",
                SpreadType::Credit => "credit",
                SpreadType::DiscountMargin => "discount_margin",
            },
        }
    }
}

impl CurveValueMeasure {
    fn token(self) -> &'static str {
        match self {
            Self::ZeroRate => "zero_rate",
            Self::DiscountFactor => "discount_factor",
            Self::SurvivalProbability => "survival_probability",
            Self::ZeroSpread => "zero_spread",
        }
    }
}

impl ObservableDefinition {
    /// The key this definition's own fields render: `kind:subject[:schedule][:qualifier]`.
    /// An identity in it may hold neither `:` nor `/`, which separate its parts.
    pub fn canonical_key(&self) -> Result<String, ReferenceError> {
        let subject = self.kind.subject();
        let qualifier = self.qualifier.as_ref().map(ReferenceDataId::as_str);
        if subject
            .iter()
            .map(String::as_str)
            .chain(qualifier)
            .any(|part| part.contains([':', '/']))
        {
            return Err(invalid(
                "an identity in a market data key holds neither ':' nor '/'",
            ));
        }
        let mut parts = vec![self.kind.token().to_owned(), subject.join("/")];
        if let Some(schedule) = &self.schedule {
            parts.push(schedule.render());
        }
        parts.extend(qualifier.map(str::to_owned));
        let key = parts.join(":");
        if key.len() > MAX_MARKET_DATA_KEY_BYTES {
            return Err(invalid("a market data key is at most 128 bytes"));
        }
        Ok(key)
    }

    /// Validate the definition on its own: the key renders from it, and its kind accepts
    /// its schedule, unit, sides and convention.
    pub fn validate(&self) -> Result<(), ReferenceError> {
        self.kind.validate()?;
        let form = self
            .schedule
            .as_ref()
            .map_or(ScheduleForm::None, ObservableSchedule::form);
        if !self.kind.schedules().contains(&form) {
            return Err(invalid("the observable's kind does not take this schedule"));
        }
        if let Some(schedule) = &self.schedule {
            schedule.validate()?;
        }
        if let (
            Some(RequiredConvention::InflationSwap { .. }),
            Some(ObservableSchedule::Spot {
                tenor: Tenor::Days(_) | Tenor::Weeks(_),
            }),
        ) = (self.kind.required_convention(), &self.schedule)
        {
            return Err(invalid("an inflation swap's tenor is in months or years"));
        }
        if let Some(ObservableSchedule::Explicit { end, .. }) = &self.schedule {
            let maturity = end
                .date()
                .as_naive_date()
                .and_time(Default::default())
                .and_utc();
            if !self
                .effective
                .until
                .is_some_and(|until| until.datetime() <= maturity)
            {
                return Err(invalid(
                    "an explicit-dated key's interval ends by the start of its end date",
                ));
            }
        }
        if self.effective.until.is_some()
            && matches!(
                self.kind,
                ObservableKind::OisFuture { .. } | ObservableKind::FuturesConvexity { .. }
            )
        {
            return Err(invalid(
                "an overnight index future and its convexity have no end date",
            ));
        }
        if self.canonical_key()? != self.market_data_key.as_str() {
            return Err(invalid(
                "a market data key is the canonical rendering of its definition",
            ));
        }
        if !self.kind.units().contains(&self.unit) {
            return Err(invalid("the observable's kind does not take this unit"));
        }
        if !self.kind.sides().contains(&self.sides) {
            return Err(invalid(
                "a curve value, a fixing or a future's convexity is a mid",
            ));
        }
        match (self.kind.required_convention(), &self.convention) {
            (Some(RequiredConvention::Rates { .. }), None) => {
                Err(invalid("the observable's kind requires a rates convention"))
            }
            (Some(RequiredConvention::Fx { .. }), None) => {
                Err(invalid("an FX spot or forward requires an FX convention"))
            }
            (Some(RequiredConvention::InflationSwap { .. }), None) => Err(invalid(
                "an inflation swap requires an inflation swap convention",
            )),
            (None, Some(_)) => Err(invalid("the observable's kind takes no convention")),
            _ => Ok(()),
        }
    }

    /// Check an overnight index future or its convexity against the contract it names and its
    /// rate index: the contract settles on that overnight index over the key's month, in its
    /// currency and on its calendar, and adjusts for no convexity of its own. The contract
    /// states no end date, as the observable does not: one would take every curve of a group
    /// that reads it out of force that day.
    pub fn check_overnight_contract(
        &self,
        future: &FuturesDefinition,
        index: &RateIndexDefinition,
    ) -> Result<(), ReferenceError> {
        let contract = &future.contract;
        let FuturesSettlement::Rate {
            accrual, convexity, ..
        } = &contract.settlement
        else {
            return Err(invalid(NOT_AN_OVERNIGHT_FUTURE));
        };
        if !matches!(accrual, RateAccrual::Overnight { .. })
            || index.kind != RateIndexKind::Overnight
        {
            return Err(invalid(NOT_AN_OVERNIGHT_FUTURE));
        }
        if *accrual.index() != index.index_id {
            return Err(invalid("a future's contract settles on its key's index"));
        }
        let month = contract.contract_month;
        if !matches!(&self.schedule, Some(ObservableSchedule::Imm { contract })
            if (contract.year, contract.month) == (month.year, month.month))
        {
            return Err(invalid("a future's contract is of its key's month"));
        }
        if contract.currency != index.currency {
            return Err(invalid("a future's contract is in its index's currency"));
        }
        if accrual.calendar().id != index.calendar_id {
            return Err(invalid(
                "a future's contract accrues on its index's calendar",
            ));
        }
        if *convexity != FuturesConvexityPolicy::NotAdmitted {
            return Err(invalid(
                "a curve's future has no convexity adjustment in its contract",
            ));
        }
        if future.effective.until.is_some() {
            return Err(invalid("a curve's futures contract has no end date"));
        }
        Ok(())
    }

    /// Check that this, which a node reads its convexity from, is the convexity of `future`,
    /// the overnight index future the node quotes: on its index, its listed contract and its
    /// month. What the contract is checked for with the one then holds for the other.
    pub fn check_convexity_of(&self, future: &Self) -> Result<(), ReferenceError> {
        match (&self.kind, &future.kind) {
            (
                ObservableKind::FuturesConvexity {
                    rate_index_id,
                    futures_id,
                },
                ObservableKind::OisFuture {
                    rate_index_id: quoted_index_id,
                    futures_id: quoted_id,
                },
            ) if rate_index_id == quoted_index_id
                && futures_id == quoted_id
                && self.schedule == future.schedule =>
            {
                Ok(())
            }
            _ => Err(invalid(
                "a node's convexity is that of the contract it quotes",
            )),
        }
    }
}

const NOT_AN_OVERNIGHT_FUTURE: &str =
    "an overnight index future's contract settles on an overnight rate index";

/// A provider's field name, such as one side's column in its feed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ProviderField(String);

impl ProviderField {
    /// Validate a field name: 1 to 64 visible ASCII characters, without spaces.
    pub fn new(value: impl Into<String>) -> Result<Self, ReferenceError> {
        let field = Self(value.into());
        field.validate()?;
        Ok(field)
    }

    /// The exact field name.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    fn validate(&self) -> Result<(), ReferenceError> {
        if self.0.is_empty()
            || self.0.len() > MAX_PROVIDER_FIELD_BYTES
            || !self.0.bytes().all(|b| b.is_ascii_graphic())
        {
            return Err(invalid(
                "a provider field is 1 to 64 visible ASCII characters",
            ));
        }
        Ok(())
    }
}

/// The provider's field for each side it supplies.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderFields {
    /// The bid's field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bid: Option<ProviderField>,
    /// The ask's field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ask: Option<ProviderField>,
    /// The mid's field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mid: Option<ProviderField>,
}

impl ProviderFields {
    /// Whether the provider supplies a side.
    pub fn has(&self, side: ObservationSide) -> bool {
        match side {
            ObservationSide::Bid => self.bid.is_some(),
            ObservationSide::Ask => self.ask.is_some(),
            ObservationSide::Mid => self.mid.is_some(),
        }
    }
}

/// How one source's quotes of one observable are read: the provider's identifier, its
/// field for each side, and the exact scale that turns its value into the definition's
/// unit. The connector applies it; each event names the version it applied.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SourceBinding {
    /// The observable.
    pub market_data_key: MarketDataKey,
    /// The source.
    pub source: SourceId,
    /// The provider's identifier of the instrument.
    pub external: ExternalIdentifier,
    /// The provider's field for each side.
    pub fields: ProviderFields,
    /// Exact multiplier from the provider's value to the definition's unit, such as 0.01
    /// for a percent quoted as a decimal rate.
    pub scale: ExactDecimal,
    /// Economic validity.
    pub effective: EffectiveInterval,
    /// Source evidence.
    pub provenance: ReferenceProvenance,
}

impl SourceBinding {
    /// The (key, source) pair this binding reads.
    pub fn observation_key(&self) -> ObservationKey {
        ObservationKey {
            market_data_key: self.market_data_key.clone(),
            source: self.source.clone(),
        }
    }

    /// Validate the binding on its own: a field for some side, a positive bounded scale.
    pub fn validate(&self) -> Result<(), ReferenceError> {
        self.external.validate()?;
        let fields: Vec<_> = [&self.fields.bid, &self.fields.ask, &self.fields.mid]
            .into_iter()
            .flatten()
            .collect();
        if fields.is_empty() {
            return Err(invalid("a binding names a provider field for some side"));
        }
        for field in fields {
            field.validate()?;
        }
        let scale = self.scale.decimal();
        if scale <= Decimal::ZERO || scale > MAX_BINDING_SCALE {
            return Err(invalid(
                "a binding's scale is above 0 and at most 1,000,000",
            ));
        }
        Ok(())
    }
}

fn invalid(reason: &'static str) -> ReferenceError {
    ReferenceError::InvalidInput(reason)
}

/// The convention an observable kind's dates come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RequiredConvention<'k> {
    /// A rates convention of this many legs.
    Rates { legs: usize },
    /// The convention of this FX pair.
    Fx { pair: &'k CurrencyPair },
    /// An inflation swap convention on this index.
    InflationSwap { index_id: &'k IndexId },
}

/// Refuse a pair whose base and quote are one currency.
pub(crate) fn check_currency_pair(pair: &CurrencyPair) -> Result<(), ReferenceError> {
    if pair.base == pair.quote {
        return Err(invalid("a currency pair names two currencies"));
    }
    Ok(())
}

/// A cross-currency basis swap leg's rate index.
fn floating_index(
    leg: &crate::reference_master::LegConvention,
) -> Result<&crate::reference_master::ReferencePin, ReferenceError> {
    match &leg.rate {
        crate::reference_master::LegRate::Floating { rate_index } => Ok(rate_index),
        crate::reference_master::LegRate::Fixed => {
            Err(invalid("a cross-currency basis swap's legs are floating"))
        }
    }
}

/// Check a cross-currency basis swap's convention: two floating legs, one paying the
/// spread index and the other an index in the pair's other currency.
fn check_cross_currency_legs(
    rates: &crate::reference_master::RatesConvention,
    pair: &CurrencyPair,
    spread_index_id: &ReferenceDataId,
    resource: &mut impl FnMut(
        &crate::reference_master::MasterKey,
        convex_core::contracts::Version,
    ) -> Result<crate::reference_master::MasterRecord, ReferenceError>,
) -> Result<(), ReferenceError> {
    // The caller has checked the convention's two legs.
    let [one, other] = rates.legs.as_slice() else {
        return Err(invalid("a cross-currency basis swap has two legs"));
    };
    let (one, other) = (floating_index(one)?, floating_index(other)?);
    if (&one.id == spread_index_id) == (&other.id == spread_index_id) {
        return Err(invalid(
            "one leg of a cross-currency basis swap pays its spread index",
        ));
    }
    let mut currency = |pin: &crate::reference_master::ReferencePin| match resource(
        &MasterKey::RateIndex(pin.id.clone()),
        pin.version,
    )?
    .definition
    {
        MasterDefinition::RateIndex(index) => Ok(index.currency),
        _ => Err(invalid("a floating leg pins a rate index resource")),
    };
    let currencies = (currency(one)?, currency(other)?);
    if currencies != (pair.base, pair.quote) && currencies != (pair.quote, pair.base) {
        return Err(invalid(
            "a cross-currency basis swap's legs pay an index in each of its pair's currencies",
        ));
    }
    Ok(())
}

/// Check market data definitions against the resources they name, at commit:
/// - an observable's rate indices, listed contract, entity and bond exist, and an overnight
///   index future's contract fits it ([`ObservableDefinition::check_overnight_contract`]);
/// - an FX spot or forward's convention is an FX convention of its pair, and an inflation
///   swap's an inflation swap convention on its index;
/// - any other observable's convention is a rates convention of the kind's leg count,
///   whose floating legs pay one of the kind's rate indices, but for a cross-currency
///   basis swap's, whose two floating legs pay an index in each of the pair's currencies;
/// - only a cross-currency basis swap's convention resets a leg's notional;
/// - a convention's indices and an index level's index exist;
/// - a binding's observable exists.
pub(crate) fn validate_market_data_links(
    commit: &crate::reference_repository::ReferenceCommit,
    current: impl FnMut(&MasterKey) -> Result<Option<MasterRecord>, ReferenceError>,
    resource: &mut impl FnMut(
        &crate::reference_master::MasterKey,
        convex_core::contracts::Version,
    ) -> Result<crate::reference_master::MasterRecord, ReferenceError>,
    bond_current: &mut impl FnMut(
        &convex_core::ids::InstrumentId,
    ) -> Result<
        Option<crate::reference_repository::ReferenceRecord>,
        ReferenceError,
    >,
) -> Result<(), ReferenceError> {
    use crate::reference_master::{
        bond_at_commit, ensure_master_exists, ensure_rate_index, ConventionSettings, LegRate,
    };
    let mut resources = AtCommit::new(commit, current);
    for record in &commit.master_records {
        if let Some(index_id) = record.definition.inflation_index_id() {
            let index = MasterKey::InflationIndex(index_id.clone());
            ensure_master_exists(commit, &index, resource)?;
        }
        match &record.definition {
            MasterDefinition::Observable(observable) => {
                let indices = observable.kind.rate_indices();
                for index in observable.kind.index_keys() {
                    ensure_master_exists(commit, &index, resource)?;
                }
                match &observable.kind {
                    ObservableKind::OisFuture {
                        rate_index_id,
                        futures_id,
                    }
                    | ObservableKind::FuturesConvexity {
                        rate_index_id,
                        futures_id,
                    } => {
                        let future = MasterKey::Futures(futures_id.clone());
                        let Some(MasterDefinition::Futures(future)) =
                            resources.get(future)?.cloned()
                        else {
                            return Err(invalid("a future's listed contract is defined"));
                        };
                        let index = MasterKey::RateIndex(rate_index_id.clone());
                        let Some(MasterDefinition::RateIndex(index)) = resources.get(index)? else {
                            return Err(invalid("a future's rate index is defined"));
                        };
                        observable.check_overnight_contract(&future, index)?;
                    }
                    ObservableKind::RateFuture { futures_id, .. } => {
                        ensure_master_exists(
                            commit,
                            &MasterKey::Futures(futures_id.clone()),
                            resource,
                        )?;
                    }
                    ObservableKind::CdsParSpread { entity_id, .. }
                    | ObservableKind::CdsUpfront { entity_id, .. } => {
                        ensure_master_exists(
                            commit,
                            &MasterKey::Entity(entity_id.clone()),
                            resource,
                        )?;
                    }
                    ObservableKind::BondLevel { instrument_id, .. } => {
                        let id: convex_core::ids::InstrumentId = instrument_id.clone().into();
                        if bond_at_commit(commit, &id, bond_current)?.is_none() {
                            return Err(invalid("a bond level names a stored bond"));
                        }
                    }
                    ObservableKind::Deposit { .. }
                    | ObservableKind::Ois { .. }
                    | ObservableKind::Swap { .. }
                    | ObservableKind::Fra { .. }
                    | ObservableKind::TenorBasis { .. }
                    | ObservableKind::CrossCurrencyBasis { .. }
                    | ObservableKind::RepoRate { .. }
                    | ObservableKind::FxSpot { .. }
                    | ObservableKind::FxSwapPoints { .. }
                    | ObservableKind::InflationZeroCoupon { .. }
                    | ObservableKind::InflationYearOnYear { .. }
                    | ObservableKind::Fixing { .. }
                    | ObservableKind::CurveValue { .. } => {}
                }
                if let Some(pin) = &observable.convention {
                    let convention = resource(&MasterKey::Convention(pin.id.clone()), pin.version)?;
                    let MasterDefinition::Convention(convention) = convention.definition else {
                        return Err(invalid(
                            "an observable's convention is a convention resource",
                        ));
                    };
                    match (&convention.settings, observable.kind.required_convention()) {
                        (ConventionSettings::Fx(fx), Some(RequiredConvention::Fx { pair })) => {
                            if *pair != fx.pair {
                                return Err(invalid(
                                    "an FX spot or forward's pair is its convention's",
                                ));
                            }
                        }
                        (_, Some(RequiredConvention::Fx { .. })) => {
                            return Err(invalid(
                                "an FX spot or forward's convention is an FX convention",
                            ))
                        }
                        (
                            ConventionSettings::InflationSwap(swap),
                            Some(RequiredConvention::InflationSwap { index_id }),
                        ) => {
                            if *index_id != swap.index_id {
                                return Err(invalid(
                                    "an inflation swap's index is its convention's",
                                ));
                            }
                        }
                        (_, Some(RequiredConvention::InflationSwap { .. })) => {
                            return Err(invalid(
                                "an inflation swap's convention is an inflation swap convention",
                            ))
                        }
                        (
                            ConventionSettings::Rates(rates),
                            Some(RequiredConvention::Rates { legs }),
                        ) => {
                            if rates.legs.len() != legs {
                                return Err(invalid(
                                    "a deposit, FRA or repo convention has one leg, and every other two",
                                ));
                            }
                            if let ObservableKind::CrossCurrencyBasis {
                                pair,
                                rate_index_id,
                            } = &observable.kind
                            {
                                check_cross_currency_legs(rates, pair, rate_index_id, resource)?;
                            } else if rates.is_resetting() {
                                return Err(invalid(
                                    "only a cross-currency basis swap's leg resets its notional",
                                ));
                            } else if rates.legs.iter().any(|leg| {
                                matches!(&leg.rate, LegRate::Floating { rate_index } if !indices.contains(&&rate_index.id))
                            }) {
                                return Err(invalid(
                                    "a floating leg pays one of the observable's rate indices",
                                ));
                            }
                        }
                        _ => {
                            return Err(invalid("an observable's convention is a rates convention"))
                        }
                    }
                }
            }
            MasterDefinition::Convention(convention) => {
                let ConventionSettings::Rates(rates) = &convention.settings else {
                    continue;
                };
                for leg in &rates.legs {
                    if let LegRate::Floating { rate_index } = &leg.rate {
                        ensure_rate_index(
                            rate_index,
                            resource,
                            "a floating leg pins a rate index resource",
                        )?;
                    }
                }
            }
            MasterDefinition::SourceBinding(binding) => {
                ensure_master_exists(
                    commit,
                    &MasterKey::Observable(binding.market_data_key.clone()),
                    resource,
                )?;
            }
            _ => {}
        }
    }
    Ok(())
}
