//! Provider-neutral reference definitions and deterministic history selection.
//! This module owns no clock, runtime, database or pricing implementation.

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::str::FromStr;

use convex_core::calendars::BusinessDayConvention;
use convex_core::contracts::{
    BusinessDate, CurveId, EntityId, ExactDecimal, IndexId, InstrumentId, ReferenceDataId,
    SchemaVersion, SourceId, UtcTimestamp, Version,
};
use convex_core::daycounts::DayCountConvention;
use serde::{Deserialize, Serialize};

use crate::approval::{ApprovalPolicyDefinition, ApprovalPolicyKey, ProposalDefinition};
pub use crate::calendar::{CalendarDefinition, CalendarRules, Weekday, MAX_CALENDAR_HOLIDAYS};
use crate::curve_definition::{CurveDefinition, CurveGroupDefinition};
use crate::inflation_reference::{
    InflationIndexDefinition, InflationIndexLevel, InflationIndexMonth, InflationSwapConvention,
};
use crate::market_data_keys::{MarketDataKey, ObservableDefinition, ObservationKey, SourceBinding};
use crate::market_data_rules::{MarketDataRule, RuleSelector};
use crate::market_data_set::{
    DatedMarketDataSet, DatedSetKey, MarketDataSetDefinition, MarketDataSetId,
};
use crate::market_override::{MarketOverride, MarketOverrideKey};
use crate::reference_data::{BondReferenceData, BondType};
use crate::reference_repository::{ReferenceError, ReferenceRecord, MAX_REFERENCE_VERSIONS};

/// Currently dispatched compiled calendar rule family. Bump when its semantics change.
pub const SUPPORTED_BOND_CALENDAR_RULES: &str = "convex-calendar-v2";

/// Economic time and information cutoff; both are supplied, never inferred from now().
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReferenceLookup {
    /// Economic instant being reconstructed.
    pub as_of: UtcTimestamp,
    /// Latest information permitted in the reconstruction.
    pub known_at: UtcTimestamp,
}

/// Half-open economic validity interval [from, until).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EffectiveInterval {
    /// Inclusive economic start.
    pub from: UtcTimestamp,
    /// Exclusive economic end, or unbounded.
    pub until: Option<UtcTimestamp>,
}

impl EffectiveInterval {
    /// Reject reversed or empty validity intervals.
    pub fn validate(self) -> Result<(), ReferenceError> {
        if self.until.is_some_and(|end| end <= self.from) {
            return Err(ReferenceError::InvalidInput("invalid effective interval"));
        }
        Ok(())
    }
    /// Test exact boundary inclusion without changing precision.
    pub fn contains(self, time: UtcTimestamp) -> bool {
        time >= self.from && self.until.is_none_or(|end| time < end)
    }
    /// Whether the interval has an end at or before `time`.
    pub fn has_ended_by(self, time: UtcTimestamp) -> bool {
        self.until.is_some_and(|end| end <= time)
    }
}

/// Permitted evidence reference; no vendor SDK or raw licensed payload is required.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReferenceProvenance {
    /// Provider-neutral producing source.
    pub source: SourceId,
    /// Bounded retained evidence location or permitted hash.
    pub evidence_reference: String,
}

/// The closed set of calendars the current bond builder actually dispatches.
/// Additional/custom/joint calendars require their own implementation and fixtures.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BondCalendar {
    /// Saturday/Sunday weekends and no holidays, explicitly chosen.
    WeekendsOnly,
    /// Existing SIFMA holiday implementation.
    Sifma,
    /// Existing TARGET2 holiday implementation.
    Target2,
}

/// Explicit irregular-period policy. Current service admission supports none and short first stubs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BondStub {
    /// No irregular period.
    None,
    /// Explicit short first period.
    ShortFirst,
    /// Explicit short last period.
    ShortLast,
    /// Long first period; currently refused rather than shortened silently.
    LongFirst,
    /// Long last period; currently refused rather than shortened silently.
    LongLast,
}

/// Exact resource pin; zero never means current.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReferencePin {
    /// Internal resource identity.
    pub id: ReferenceDataId,
    /// Exact immutable version.
    pub version: Version,
}

/// Exact entity pin for issuer/parent relationships.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EntityPin {
    /// Internal entity identity.
    pub entity_id: EntityId,
    /// Exact immutable attributes version.
    pub version: Version,
}

/// Explicit supported scheduling/settlement settings; none are inferred from currency.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BondConvention {
    /// Unambiguous day-count variant, checked against the v1 label.
    pub day_count: DayCountConvention,
    /// Payment date adjustment in the current shared schedule implementation.
    pub business_day_convention: BusinessDayConvention,
    /// End-of-month schedule policy.
    pub end_of_month: bool,
    /// Settlement lag, bounded at ten business days.
    pub settlement_days: u32,
    /// Calendar-day ex-coupon period, zero explicitly means no exclusion.
    pub ex_coupon_days: u32,
}

impl BondConvention {
    /// Validate supported resource bounds; convention certification is separate.
    pub fn validate(&self) -> Result<(), ReferenceError> {
        if self.settlement_days > 10 || self.ex_coupon_days > 30 {
            return Err(ReferenceError::InvalidInput(
                "invalid settlement/ex-coupon lag",
            ));
        }
        Ok(())
    }
}

/// Complete additional R0 terms omitted by the earlier reference contract.
/// First coupon/frequency/face/currency remain explicit on BondReferenceData.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BondContractTerms {
    /// Economic validity of this terms version.
    pub effective: EffectiveInterval,
    /// Contractual accrual start, independent of issue date.
    pub dated_date: BusinessDate,
    /// Optional back-stub boundary.
    pub penultimate_coupon_date: Option<BusinessDate>,
    /// Explicit supported stub policy, checked against supplied boundary dates.
    pub stub: BondStub,
    /// Payment delay in business days; zero is the currently supported path.
    pub payment_lag: u32,
    /// Contractual final redemption amount in face units.
    pub redemption_value: ExactDecimal,
    /// Exact issuer attributes version, matching issuer_id.
    pub issuer: EntityPin,
    /// The calendar of the bond's business days, read at the cutoff: a revision reaches the
    /// bond from its effective start.
    #[serde(rename = "calendar")]
    pub calendar_id: ReferenceDataId,
    /// Exact convention resource version.
    pub convention: ReferencePin,
    /// Explicit contractual settings, verified against the pinned resource.
    pub settings: BondConvention,
    /// Terms evidence, separate from recording time.
    pub provenance: ReferenceProvenance,
    /// Exercise mechanics of the bond's `call_schedule`; a callable is valued only with them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_terms: Option<CallTerms>,
    /// Coupon mechanics of a floating rate note; an FRN is valued only with them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub floating_mechanics: Option<FloatingMechanics>,
    /// A sinking-fund bond's mandatory sinks, in date order; empty for every other bond.
    /// A bond is sinkable exactly when it has some.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sinking_schedule: Vec<ScheduledSink>,
    /// A perpetual's recurring calls; absent for every dated bond. A bond has these
    /// exactly when it has no maturity date.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub perpetual: Option<PerpetualTerms>,
}

/// The most sinks a sinking-fund schedule holds.
pub const MAX_SINKS: usize = 1_024;

/// One mandatory sink: the original face it retires on its date, and the price paid.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScheduledSink {
    /// The contractual date the face is retired.
    pub date: BusinessDate,
    /// Face retired, per 100 of original face.
    pub amount: ExactDecimal,
    /// Price paid, per 100 of the face retired; par when omitted.
    #[serde(default = "par")]
    pub price: ExactDecimal,
}

fn par() -> ExactDecimal {
    ExactDecimal::new(rust_decimal::Decimal::ONE_HUNDRED)
}

/// A perpetual's issuer calls: on its first call date and at every interval after it, each
/// at one price and on notice. Its fixed coupon is paid for ever until a call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PerpetualTerms {
    /// The first call date, on which the stated coupon schedule ends.
    pub first_call_date: BusinessDate,
    /// Months between call dates, a whole number of coupon periods.
    pub call_interval_months: u32,
    /// The price of every call, per 100 face.
    pub call_price: ExactDecimal,
    /// Calendar days of notice before each call, at most 366.
    pub notice_days: u32,
}

/// How a scheduled call may be exercised.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CallStyle {
    /// Any day from each call date until the next one, or maturity.
    American,
    /// Only on each listed call date.
    European,
    /// Only on the listed call dates, as one discrete exercise set.
    Bermudan,
}

/// Contractual call mechanics that the call schedule entries do not carry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CallTerms {
    /// Exercise style of every scheduled call.
    pub style: CallStyle,
    /// Calendar days of notice before each exercise, at most 366.
    pub notice_days: u32,
}

/// How a rate index publishes its fixings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RateIndexKind {
    /// One fixing per index business day, compounded over each coupon period.
    Overnight,
    /// One fixing per reset period, for the index's own tenor.
    Term,
}

/// Floating coupon conventions. Every field is optional: a bond's own value overrides its
/// index's, and a value that neither declares is refused when the bond is valued.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FloatingConventions {
    /// Overnight: index business days the observation period lags the accrual period.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lookback_business_days: Option<u32>,
    /// Overnight: weights follow the observation period rather than the accrual period.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observation_shift: Option<bool>,
    /// Overnight: final index business days that repeat the last fixing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lockout_business_days: Option<u32>,
    /// Term: signed index business days from each reset start to its fixing date.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fixing_offset_business_days: Option<i32>,
    /// Term: day count of the index's forward quotation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub projection_day_count: Option<DayCountConvention>,
}

impl FloatingConventions {
    /// Bounds, and no field of the other index kind.
    pub fn validate(&self, kind: Option<RateIndexKind>) -> Result<(), ReferenceError> {
        if self.lookback_business_days.is_some_and(|days| days > 30)
            || self.lockout_business_days.is_some_and(|days| days > 30)
            || self
                .fixing_offset_business_days
                .is_some_and(|days| !(-30..=30).contains(&days))
        {
            return Err(ReferenceError::InvalidInput(
                "floating conventions allow at most 30 business days",
            ));
        }
        let overnight = self.lookback_business_days.is_some()
            || self.observation_shift.is_some()
            || self.lockout_business_days.is_some();
        let term =
            self.fixing_offset_business_days.is_some() || self.projection_day_count.is_some();
        match kind {
            Some(RateIndexKind::Overnight) if term => Err(ReferenceError::InvalidInput(
                "an overnight index has no fixing offset or projection day count",
            )),
            Some(RateIndexKind::Term) if overnight => Err(ReferenceError::InvalidInput(
                "a term index has no lookback, observation shift or lockout",
            )),
            None if overnight && term => Err(ReferenceError::InvalidInput(
                "floating conventions mix overnight and term fields",
            )),
            _ => Ok(()),
        }
    }
}

/// A floating rate note's coupon mechanics: its exact rate-index resource and any
/// contractual values that override the index's declared conventions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FloatingMechanics {
    /// Exact rate-index resource version.
    pub index: ReferencePin,
    /// This bond's own conventions, each overriding the index's.
    #[serde(default)]
    pub overrides: FloatingConventions,
}

/// Versioned rate index: provider-neutral identity, the fixing source to read, the
/// administrator's publication rule and the conventions its bonds usually follow.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RateIndexDefinition {
    /// Internal resource identity.
    pub rate_index_id: ReferenceDataId,
    /// Index identity of its fixings and of projection curve roles.
    pub index_id: IndexId,
    /// Currency of the index.
    pub currency: convex_core::Currency,
    /// Overnight or term fixings.
    pub kind: RateIndexKind,
    /// Fixing source whose published revisions are read.
    pub fixing_source: SourceId,
    /// The calendar of the index's business days, read at the cutoff: a revision reaches the
    /// index from its effective start.
    #[serde(rename = "calendar")]
    pub calendar_id: ReferenceDataId,
    /// Index business days from an observation date to its publication, at most 10.
    pub publication_lag_business_days: u32,
    /// UTC time of day of each publication, in seconds after midnight.
    pub publication_utc_seconds: u32,
    /// Conventions this index's bonds follow unless their own terms say otherwise.
    #[serde(default)]
    pub conventions: FloatingConventions,
    /// Economic validity.
    pub effective: EffectiveInterval,
    /// Source evidence.
    pub provenance: ReferenceProvenance,
}

/// Versioned legal/issuer/reference entity attributes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EntityDefinition {
    /// Internal entity identity.
    pub entity_id: EntityId,
    /// Full supplied legal name.
    pub legal_name: String,
    /// Optional exact parent attributes pin.
    pub parent: Option<EntityPin>,
    /// Explicit jurisdiction/country label, not a currency fallback.
    pub country: String,
    /// Economic validity.
    pub effective: EffectiveInterval,
    /// Source evidence.
    pub provenance: ReferenceProvenance,
}

/// Versioned, explicit convention pack. It supplies no silent defaults.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConventionDefinition {
    /// Internal convention identity.
    pub convention_id: ReferenceDataId,
    /// Complete supported settings.
    pub settings: ConventionSettings,
    /// Economic validity.
    pub effective: EffectiveInterval,
    /// Source evidence.
    pub provenance: ReferenceProvenance,
}

/// A convention pack's settings: a bond's, a rates instrument's, an FX pair's or an
/// inflation swap's. A bond's are written bare; a rates instrument's under `rates`, an FX
/// pair's under `fx`, and an inflation swap's under `inflation_swap`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ConventionSettings {
    /// Rates instrument legs and spot lag.
    Rates(RatesConvention),
    /// An FX pair's spot lag, calendars and forward points' scale.
    Fx(FxConvention),
    /// An inflation swap's spot lag, and how it reads its index.
    InflationSwap(InflationSwapConvention),
    /// Bond schedule and settlement settings.
    #[serde(untagged)]
    Bond(BondConvention),
}

impl ConventionSettings {
    /// Validate supported resource bounds; convention certification is separate.
    pub fn validate(&self) -> Result<(), ReferenceError> {
        match self {
            Self::Bond(settings) => settings.validate(),
            Self::Rates(settings) => settings.validate(),
            Self::Fx(settings) => settings.validate(),
            Self::InflationSwap(settings) => settings.validate(),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RatesSettings {
    rates: RatesConvention,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FxSettings {
    fx: FxConvention,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InflationSwapSettings {
    inflation_swap: InflationSwapConvention,
}

impl<'de> Deserialize<'de> for ConventionSettings {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::Error;
        let value = serde_json::Value::deserialize(deserializer)?;
        let is_tagged = |tag: &str| {
            value
                .as_object()
                .is_some_and(|object| object.len() == 1 && object.contains_key(tag))
        };
        if is_tagged("rates") {
            serde_json::from_value::<RatesSettings>(value)
                .map(|settings| Self::Rates(settings.rates))
        } else if is_tagged("fx") {
            serde_json::from_value::<FxSettings>(value).map(|settings| Self::Fx(settings.fx))
        } else if is_tagged("inflation_swap") {
            serde_json::from_value::<InflationSwapSettings>(value)
                .map(|settings| Self::InflationSwap(settings.inflation_swap))
        } else {
            serde_json::from_value(value).map(Self::Bond)
        }
        .map_err(D::Error::custom)
    }
}

/// The largest forward points' scale: 10^8 points to one unit of the rate.
pub const MAX_FX_POINTS_SCALE: u32 = 100_000_000;

/// An FX pair's conventions. Spot is the spot lag counted in days that are business days
/// on both calendars, and a forward's points are its rate less spot, times the scale.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FxConvention {
    /// The pair it dates and scales, in its quoted order: an FX spot or forward on it is of
    /// this pair.
    pub pair: convex_core::ids::CurrencyPair,
    /// Business days on both calendars from trade date to spot; at most 5.
    pub spot_lag_business_days: u32,
    /// The base currency's calendar, read at the cutoff.
    #[serde(rename = "base_calendar")]
    pub base_calendar_id: ReferenceDataId,
    /// The quote currency's calendar, read at the cutoff.
    #[serde(rename = "quote_calendar")]
    pub quote_calendar_id: ReferenceDataId,
    /// Points per unit of the rate: a power of ten up to 10^8, such as 10,000 for EURUSD
    /// and 100 for USDJPY.
    pub points_scale: u32,
}

impl FxConvention {
    /// A pair of two currencies, a spot lag of at most 5 days, and a points scale that is a
    /// power of ten up to 10^8.
    pub fn validate(&self) -> Result<(), ReferenceError> {
        crate::market_data_keys::check_currency_pair(&self.pair)?;
        if self.spot_lag_business_days > 5 {
            return Err(ReferenceError::InvalidInput(
                "an FX spot lag is at most 5 business days",
            ));
        }
        let is_power_of_ten =
            (0..=MAX_FX_POINTS_SCALE.ilog10()).any(|e| 10u32.pow(e) == self.points_scale);
        if !is_power_of_ten {
            return Err(ReferenceError::InvalidInput(
                "an FX points scale is a power of ten up to 10^8",
            ));
        }
        Ok(())
    }
}

/// The most legs a rates convention has: two, for a swap or a basis swap.
pub const MAX_CONVENTION_LEGS: usize = 2;

/// A rates instrument's conventions: its legs and its spot lag. An observable's dates come
/// from these rules and its own schedule; none is inferred from its currency or index.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RatesConvention {
    /// Business days from trade date to start, on the first leg's calendar; at most 5.
    pub spot_lag_business_days: u32,
    /// One leg for a deposit, FRA or repo; two for a swap or a basis swap.
    pub legs: Vec<LegConvention>,
}

/// A swap convention's fixed and floating legs.
#[derive(Debug, Clone, Copy)]
pub struct SwapLegs<'a> {
    /// The leg paying the fixed rate.
    pub fixed: &'a LegConvention,
    /// The leg paying a rate index.
    pub floating: &'a LegConvention,
}

impl SwapLegs<'_> {
    /// The rate index the floating leg pins.
    pub fn rate_index(&self) -> &ReferencePin {
        match &self.floating.rate {
            LegRate::Floating { rate_index } => rate_index,
            LegRate::Fixed => unreachable!("a swap's floating leg pays a rate index"),
        }
    }
}

/// A cross-currency basis swap convention's legs, by the bond it funds.
#[derive(Debug, Clone, Copy)]
pub struct CrossCurrencyBasisLegs<'a> {
    /// The leg in the bond's currency.
    pub bond: &'a LegConvention,
    /// The leg in the funding currency.
    pub funding: &'a LegConvention,
    /// The rate index the funding leg pins.
    pub funding_rate_index: &'a ReferencePin,
}

impl RatesConvention {
    /// Its two legs as a swap's, one fixed and one floating, in either order.
    pub fn swap_legs(&self) -> Result<SwapLegs<'_>, &'static str> {
        let [first, second] = self.legs.as_slice() else {
            return Err("a swap's convention has two legs");
        };
        match (&first.rate, &second.rate) {
            (LegRate::Fixed, LegRate::Floating { .. }) => Ok(SwapLegs {
                fixed: first,
                floating: second,
            }),
            (LegRate::Floating { .. }, LegRate::Fixed) => Ok(SwapLegs {
                fixed: second,
                floating: first,
            }),
            _ => Err("a swap's convention has a fixed and a floating leg"),
        }
    }

    /// Its two legs as a cross-currency basis swap's, in either order: floating, on one
    /// calendar, the bond's paying exactly `bond_rate_index` and the other another index.
    pub fn cross_currency_basis_legs(
        &self,
        bond_rate_index: &ReferencePin,
    ) -> Result<CrossCurrencyBasisLegs<'_>, &'static str> {
        let [first, second] = self.legs.as_slice() else {
            return Err("a cross-currency basis swap's convention has two legs");
        };
        let (LegRate::Floating { rate_index: one }, LegRate::Floating { rate_index: other }) =
            (&first.rate, &second.rate)
        else {
            return Err("a cross-currency basis swap's legs are floating");
        };
        if first.calendar_id != second.calendar_id {
            return Err("a cross-currency basis swap's legs are on one calendar");
        }
        match (one == bond_rate_index, other == bond_rate_index) {
            (true, false) => Ok(CrossCurrencyBasisLegs {
                bond: first,
                funding: second,
                funding_rate_index: other,
            }),
            (false, true) => Ok(CrossCurrencyBasisLegs {
                bond: second,
                funding: first,
                funding_rate_index: one,
            }),
            _ => Err(
                "one leg of the cross-currency basis swap pays the dated swap's index, at the version that swap pins",
            ),
        }
    }

    /// Whether a leg's notional resets to the FX forward, as only a cross-currency swap's
    /// may.
    pub fn is_resetting(&self) -> bool {
        self.legs
            .iter()
            .any(|leg| leg.notional == LegNotional::ResetsToFxForward)
    }

    /// One or two legs, a spot lag of at most 5 and a payment lag of at most 10 days. A
    /// resetting notional is on one floating leg of two floating legs.
    pub fn validate(&self) -> Result<(), ReferenceError> {
        if self.legs.is_empty() || self.legs.len() > MAX_CONVENTION_LEGS {
            return Err(ReferenceError::InvalidInput(
                "a rates convention has one or two legs",
            ));
        }
        let resetting = self
            .legs
            .iter()
            .filter(|leg| leg.notional == LegNotional::ResetsToFxForward)
            .count();
        let is_floating = |leg: &LegConvention| matches!(leg.rate, LegRate::Floating { .. });
        if resetting > 1
            || (resetting == 1 && (self.legs.len() != 2 || !self.legs.iter().all(is_floating)))
        {
            return Err(ReferenceError::InvalidInput(
                "a resetting notional is on one leg of a two-leg floating convention",
            ));
        }
        if self.spot_lag_business_days > 5
            || self
                .legs
                .iter()
                .any(|leg| leg.payment_lag_business_days > 10)
        {
            return Err(ReferenceError::InvalidInput(
                "a spot lag is at most 5 business days, and a payment lag at most 10",
            ));
        }
        Ok(())
    }
}

/// What a leg pays.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum LegRate {
    /// The quoted fixed rate.
    Fixed,
    /// A rate index's fixings, under the index's declared conventions.
    Floating {
        /// Exact rate-index resource version.
        rate_index: ReferencePin,
    },
}

/// One leg's schedule, accrual and payment rules.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LegConvention {
    /// What the leg pays.
    pub rate: LegRate,
    /// Coupon frequency.
    pub frequency: convex_core::types::Frequency,
    /// Accrual day count.
    pub day_count: DayCountConvention,
    /// Accrual and payment date adjustment.
    pub business_day_convention: BusinessDayConvention,
    /// The calendar its dates are adjusted on, read at the cutoff.
    #[serde(rename = "calendar")]
    pub calendar_id: ReferenceDataId,
    /// Business days from accrual end to payment, at most 10.
    pub payment_lag_business_days: u32,
    /// End-of-month roll policy.
    pub end_of_month: bool,
    /// Irregular-period policy.
    pub stub: BondStub,
    /// Constant, or reset to the FX forward on a cross-currency swap's leg; omitted when
    /// constant.
    #[serde(default, skip_serializing_if = "LegNotional::is_constant")]
    pub notional: LegNotional,
}

/// A leg's notional over its life.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LegNotional {
    /// The starting notional throughout.
    #[default]
    Constant,
    /// Reset on each roll date to the other leg's notional at the FX forward for that
    /// date: a cross-currency swap's leg in its collateral currency.
    ResetsToFxForward,
}

impl LegNotional {
    /// Whether the notional stays at its start.
    pub fn is_constant(&self) -> bool {
        *self == Self::Constant
    }
}

/// External identity namespace. Provider identifiers retain an explicit namespace.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ExternalIdentifier {
    /// ISIN, treated as bounded opaque input; format/check digits are not certified here.
    Isin {
        /// Supplied identifier.
        value: String,
    },
    /// CUSIP.
    Cusip {
        /// Supplied identifier.
        value: String,
    },
    /// LEI for entities.
    Lei {
        /// Supplied identifier.
        value: String,
    },
    /// Provider-specific identifier such as a RIC, FIGI or reference batch key.
    Provider {
        /// Explicit provider/namespace identity.
        namespace: SourceId,
        /// Supplied identifier, without case folding.
        value: String,
    },
}

impl ExternalIdentifier {
    /// Check size and content without guessing case normalization or check digits.
    pub fn validate(&self) -> Result<(), ReferenceError> {
        let value = match self {
            Self::Isin { value }
            | Self::Cusip { value }
            | Self::Lei { value }
            | Self::Provider { value, .. } => value,
        };
        bounded_text(value, 128)
    }
}

/// Stable internal target, independent of provider symbol changes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ReferenceTarget {
    /// Instrument identity; valuation selects an effective/known version separately.
    Instrument {
        /// Internal instrument.
        instrument_id: InstrumentId,
    },
    /// Listed future identity, with exact master revisions selected independently.
    Futures {
        /// Internal exchange instrument identity.
        instrument_id: InstrumentId,
    },
    /// Entity identity.
    Entity {
        /// Internal entity.
        entity_id: EntityId,
    },
}

/// One mapping assertion interval. A remap closes this interval and adds another mapping ID.
/// Later versions replace the entire assertion at known_at, including its interval.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IdentifierMapping {
    /// Internal assertion identity, retained through corrections/withdrawal.
    pub mapping_id: ReferenceDataId,
    /// Explicit namespace and symbol.
    pub identifier: ExternalIdentifier,
    /// Internal target; None withdraws a bad assertion while preserving history.
    pub target: Option<ReferenceTarget>,
    /// Validity of this assertion, independent of recording time.
    pub effective: EffectiveInterval,
    /// Source evidence.
    pub provenance: ReferenceProvenance,
}

/// Internal book identity; the same token grammar as every other reference identity.
pub type BookId = ReferenceDataId;

/// Maximum positions in one book snapshot.
///
/// A committed book is serialized four times in one redb transaction (current,
/// history, retained command and retained receipt), against the 8 MiB atomic
/// transaction budget. One row is at most about 0.9 KiB (instrument 128 B, source
/// identifier ~300 B, quantity 59 B, two 64 B classifications, framing), so 1,000
/// rows are at most ~0.9 MiB per copy and ~3.6 MiB per transaction. The bound also
/// stays below the 1,024 distinct-identity ceiling the HTTP access layer applies when
/// it scopes a request or response to instruments, so entitlement checks never
/// have to be skipped for a large book.
pub const MAX_BOOK_POSITIONS: usize = 1_000;

/// How a position quantity is denominated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuantityUnit {
    /// Face (notional) amount in the instrument currency.
    Face,
    /// Number of units/securities.
    Units,
}

/// One position. The instrument is always a resolved internal identity; an external
/// identifier it was resolved from is retained only as evidence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BookPosition {
    /// Resolved internal instrument.
    pub instrument_id: InstrumentId,
    /// Signed quantity; negative is short.
    pub quantity: ExactDecimal,
    /// Denomination of the quantity.
    pub unit: QuantityUnit,
    /// Optional exact instrument version the owning system priced against.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reference_version: Option<Version>,
    /// External identifier the owning system supplied, kept for audit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_identifier: Option<ExternalIdentifier>,
    /// Supplied sector classification.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sector: Option<String>,
    /// Supplied credit rating label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rating: Option<String>,
}

/// Versioned position snapshot owned by one external system.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BookDefinition {
    /// Internal book identity.
    pub book_id: BookId,
    /// System of record that supplies the snapshots.
    pub owning_system: SourceId,
    /// Optional display name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Optional reporting currency code.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub currency: Option<String>,
    /// Optional description.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Validity of this snapshot; a bounded end retires the book.
    pub effective: EffectiveInterval,
    /// Complete positions, unique by instrument.
    pub positions: Vec<BookPosition>,
    /// Source evidence.
    pub provenance: ReferenceProvenance,
}

impl BookDefinition {
    /// Whether this version retires the book: its interval is closed. A commit never
    /// closes it later than its own time, so a closed interval has always ended. A retired
    /// book is not valued, checked or monitored; a new snapshot revives it.
    pub fn is_retired(&self) -> bool {
        self.effective.until.is_some()
    }

    /// The book's reporting currency, when it names a known one.
    pub fn reporting_currency(&self) -> Option<convex_core::Currency> {
        self.currency
            .as_deref()
            .and_then(convex_core::Currency::from_code)
    }

    /// Validate bounds and uniqueness independently of backend state.
    pub fn validate(&self) -> Result<(), ReferenceError> {
        if self.positions.len() > MAX_BOOK_POSITIONS {
            return Err(ReferenceError::CapacityExceeded);
        }
        for text in [&self.name, &self.description].into_iter().flatten() {
            bounded_text(text, 1024)?;
        }
        if let Some(code) = &self.currency {
            if convex_core::Currency::from_code(code).is_none() {
                return Err(ReferenceError::InvalidInput("unknown book currency"));
            }
        }
        let mut seen = BTreeSet::new();
        for position in &self.positions {
            if !seen.insert(position.instrument_id.as_str()) {
                return Err(ReferenceError::InvalidInput("duplicate instrument in book"));
            }
            position.validate()?;
        }
        Ok(())
    }
}

impl BookPosition {
    /// Validate bounded evidence and classification text.
    pub fn validate(&self) -> Result<(), ReferenceError> {
        if let Some(identifier) = &self.source_identifier {
            identifier.validate()?;
        }
        for text in [&self.sector, &self.rating].into_iter().flatten() {
            bounded_text(text, 64)?;
        }
        Ok(())
    }
}

/// Typed master key. Same text in different resource kinds is a different key.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    content = "id",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum MasterKey {
    /// Complete issuer/security/default scope.
    IssuerScope(ReferenceDataId),
    /// Full versioned native core calculation definitions.
    Calculation(ReferenceDataId),
    /// Entity key.
    Entity(EntityId),
    /// Calendar key.
    Calendar(ReferenceDataId),
    /// Convention key.
    Convention(ReferenceDataId),
    /// Mapping assertion key.
    Identifier(ReferenceDataId),
    /// Dated exchange futures contract.
    Futures(InstrumentId),
    /// Eligible physical-delivery securities/CF revision.
    Basket(ReferenceDataId),
    /// Actual cash hedge candidates and their market/eligibility inputs.
    CashUniverse(ReferenceDataId),
    /// Position snapshot owned by an external book management system.
    Book(BookId),
    /// Rate index publication rule and declared conventions.
    RateIndex(ReferenceDataId),
    /// Inflation index base period and publication day.
    InflationIndex(IndexId),
    /// An inflation index's published level for one month.
    InflationIndexLevel(InflationIndexMonth),
    /// A book's approved limits.
    LimitSet(BookId),
    /// A proposed change to a book's limits, awaiting a second subject.
    LimitProposal(BookId),
    /// A book's acknowledgements of breached or unknown limits.
    LimitAcknowledgements(BookId),
    /// A book's desk closes.
    BookClose(BookId),
    /// How a stored bond is quoted.
    PricingRule(InstrumentId),
    /// Government securities that spreads are quoted to.
    BenchmarkSet(ReferenceDataId),
    /// One observable's definition.
    Observable(MarketDataKey),
    /// How one source's quotes of one observable are read.
    SourceBinding(ObservationKey),
    /// One curve's definition.
    CurveDefinition(CurveId),
    /// Curves defined and built together.
    CurveGroup(ReferenceDataId),
    /// One market data set's definition.
    MarketDataSet(MarketDataSetId),
    /// One business date of one market data set.
    DatedMarketDataSet(DatedSetKey),
    /// One set's override of one target.
    MarketOverride(MarketOverrideKey),
    /// Who proposes and approves one kind and scope of change.
    ApprovalPolicy(ApprovalPolicyKey),
    /// A proposed change to one resource, awaiting approval.
    Proposal(Box<MasterKey>),
    /// The rule one selector's observations are held to.
    MarketDataRule(RuleSelector),
}

/// The kind of a master resource, named as its storage-key prefix.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MasterKind {
    /// Issuer/security/default scopes.
    IssuerScope,
    /// Native core calculation definitions.
    Calculation,
    /// Entities.
    Entity,
    /// Calendars.
    Calendar,
    /// Conventions.
    Convention,
    /// Mapping assertions.
    Identifier,
    /// Exchange futures contracts.
    Futures,
    /// Deliverable baskets.
    Basket,
    /// Cash hedge universes.
    CashUniverse,
    /// Book position snapshots.
    Book,
    /// Rate indices.
    RateIndex,
    /// Inflation indices.
    InflationIndex,
    /// Published inflation index levels.
    InflationIndexLevel,
    /// Book limit sets.
    LimitSet,
    /// Proposed book limit changes.
    LimitProposal,
    /// Book limit acknowledgements.
    LimitAcknowledgements,
    /// Book desk closes.
    BookClose,
    /// Bond pricing rules.
    PricingRule,
    /// Benchmark sets.
    BenchmarkSet,
    /// Observable definitions.
    Observable,
    /// Source bindings.
    SourceBinding,
    /// Curve definitions.
    CurveDefinition,
    /// Curve groups.
    CurveGroup,
    /// Market data sets.
    MarketDataSet,
    /// Market data sets frozen for one business date.
    DatedMarketDataSet,
    /// Market overrides.
    MarketOverride,
    /// Approval policies.
    ApprovalPolicy,
    /// Proposed changes.
    Proposal,
    /// Market data rules.
    MarketDataRule,
}

/// How a dated read chooses among one resource's versions known at the cutoff. The version
/// chosen is in force only if its own interval holds the instant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VersionSelection {
    /// The newest assertion, whatever its interval.
    NewestKnown,
    /// The newest version started by the instant. A version replaces every earlier one
    /// from its start, so one with an end date retires the resource from that end, and one
    /// recorded later for a past interval ends every version after it.
    NewestStarted,
    /// The newest version whose interval holds the instant.
    NewestHolding,
}

impl MasterKind {
    /// How a dated read selects among this kind's versions.
    pub fn version_selection(self) -> VersionSelection {
        match self {
            Self::Identifier | Self::DatedMarketDataSet => VersionSelection::NewestKnown,
            Self::Book
            | Self::PricingRule
            | Self::BenchmarkSet
            | Self::Observable
            | Self::SourceBinding
            | Self::CurveDefinition
            | Self::CurveGroup
            | Self::MarketDataSet
            | Self::MarketOverride
            | Self::ApprovalPolicy
            | Self::MarketDataRule
            | Self::InflationIndexLevel => VersionSelection::NewestStarted,
            Self::IssuerScope
            | Self::Calculation
            | Self::Entity
            | Self::Calendar
            | Self::Convention
            | Self::Futures
            | Self::Basket
            | Self::CashUniverse
            | Self::RateIndex
            | Self::InflationIndex
            | Self::LimitSet
            | Self::LimitProposal
            | Self::LimitAcknowledgements
            | Self::BookClose
            | Self::Proposal => VersionSelection::NewestHolding,
        }
    }

    /// Storage-key prefix shared by every resource of this kind.
    pub fn prefix(self) -> &'static str {
        match self {
            Self::IssuerScope => "issuer_scope",
            Self::Calculation => "calculation",
            Self::Entity => "entity",
            Self::Calendar => "calendar",
            Self::Convention => "convention",
            Self::Identifier => "identifier",
            Self::Futures => "futures",
            Self::Basket => "basket",
            Self::CashUniverse => "cash_universe",
            Self::Book => "book",
            Self::RateIndex => "rate_index",
            Self::InflationIndex => "inflation_index",
            Self::InflationIndexLevel => "inflation_index_level",
            Self::LimitSet => "limit_set",
            Self::LimitProposal => "limit_proposal",
            Self::LimitAcknowledgements => "limit_acknowledgements",
            Self::BookClose => "book_close",
            Self::PricingRule => "pricing_rule",
            Self::BenchmarkSet => "benchmark_set",
            Self::Observable => "observable",
            Self::SourceBinding => "source_binding",
            Self::CurveDefinition => "curve_definition",
            Self::CurveGroup => "curve_group",
            Self::MarketDataSet => "market_data_set",
            Self::DatedMarketDataSet => "dated_market_data_set",
            Self::MarketOverride => "market_override",
            Self::ApprovalPolicy => "approval_policy",
            Self::Proposal => "proposal",
            Self::MarketDataRule => "market_data_rule",
        }
    }
}

impl From<MarketOverrideKey> for MasterKey {
    fn from(key: MarketOverrideKey) -> Self {
        Self::MarketOverride(key)
    }
}

impl From<ApprovalPolicyKey> for MasterKey {
    fn from(key: ApprovalPolicyKey) -> Self {
        Self::ApprovalPolicy(key)
    }
}

impl MasterKey {
    /// The resource kind.
    pub fn kind(&self) -> MasterKind {
        match self {
            Self::IssuerScope(_) => MasterKind::IssuerScope,
            Self::Calculation(_) => MasterKind::Calculation,
            Self::Entity(_) => MasterKind::Entity,
            Self::Calendar(_) => MasterKind::Calendar,
            Self::Convention(_) => MasterKind::Convention,
            Self::Identifier(_) => MasterKind::Identifier,
            Self::Futures(_) => MasterKind::Futures,
            Self::Basket(_) => MasterKind::Basket,
            Self::CashUniverse(_) => MasterKind::CashUniverse,
            Self::Book(_) => MasterKind::Book,
            Self::RateIndex(_) => MasterKind::RateIndex,
            Self::InflationIndex(_) => MasterKind::InflationIndex,
            Self::InflationIndexLevel(_) => MasterKind::InflationIndexLevel,
            Self::LimitSet(_) => MasterKind::LimitSet,
            Self::LimitProposal(_) => MasterKind::LimitProposal,
            Self::LimitAcknowledgements(_) => MasterKind::LimitAcknowledgements,
            Self::BookClose(_) => MasterKind::BookClose,
            Self::PricingRule(_) => MasterKind::PricingRule,
            Self::BenchmarkSet(_) => MasterKind::BenchmarkSet,
            Self::Observable(_) => MasterKind::Observable,
            Self::SourceBinding(_) => MasterKind::SourceBinding,
            Self::CurveDefinition(_) => MasterKind::CurveDefinition,
            Self::CurveGroup(_) => MasterKind::CurveGroup,
            Self::MarketDataSet(_) => MasterKind::MarketDataSet,
            Self::DatedMarketDataSet(_) => MasterKind::DatedMarketDataSet,
            Self::MarketOverride(_) => MasterKind::MarketOverride,
            Self::ApprovalPolicy(_) => MasterKind::ApprovalPolicy,
            Self::Proposal(_) => MasterKind::Proposal,
            Self::MarketDataRule(_) => MasterKind::MarketDataRule,
        }
    }

    /// Its identity within its kind: the storage key without the kind, which
    /// `list_masters` pages after.
    pub fn page_cursor(&self) -> Option<String> {
        let key = self.storage_key();
        key.split_once('/').map(|(_, identity)| identity.to_owned())
    }

    /// Stable storage key; not a query language or vendor ID.
    pub fn storage_key(&self) -> String {
        match self {
            Self::IssuerScope(id) => format!("issuer_scope/{}", id.as_str()),
            Self::Calculation(id) => format!("calculation/{}", id.as_str()),
            Self::Entity(id) => format!("entity/{}", id.as_str()),
            Self::Calendar(id) => format!("calendar/{}", id.as_str()),
            Self::Convention(id) => format!("convention/{}", id.as_str()),
            Self::Identifier(id) => format!("identifier/{}", id.as_str()),
            Self::Futures(id) => format!("futures/{}", id.as_str()),
            Self::Basket(id) => format!("basket/{}", id.as_str()),
            Self::CashUniverse(id) => format!("cash_universe/{}", id.as_str()),
            Self::Book(id) => format!("book/{}", id.as_str()),
            Self::RateIndex(id) => format!("rate_index/{}", id.as_str()),
            Self::InflationIndex(id) => format!("inflation_index/{}", id.as_str()),
            Self::InflationIndexLevel(key) => {
                format!("inflation_index_level/{}", key.storage_text())
            }
            Self::LimitSet(id) => format!("limit_set/{}", id.as_str()),
            Self::LimitProposal(id) => format!("limit_proposal/{}", id.as_str()),
            Self::LimitAcknowledgements(id) => {
                format!("limit_acknowledgements/{}", id.as_str())
            }
            Self::BookClose(id) => format!("book_close/{}", id.as_str()),
            Self::PricingRule(id) => format!("pricing_rule/{}", id.as_str()),
            Self::BenchmarkSet(id) => format!("benchmark_set/{}", id.as_str()),
            Self::Observable(key) => format!("observable/{}", key.as_str()),
            // `|` is outside the token grammar, so the pair's two parts cannot run together.
            Self::SourceBinding(key) => format!(
                "source_binding/{}|{}",
                key.market_data_key.as_str(),
                key.source.as_str()
            ),
            Self::CurveDefinition(id) => format!("curve_definition/{}", id.as_str()),
            Self::CurveGroup(id) => format!("curve_group/{}", id.as_str()),
            Self::MarketDataSet(id) => format!("market_data_set/{}", id.as_str()),
            Self::DatedMarketDataSet(key) => {
                format!("dated_market_data_set/{}", key.storage_text())
            }
            Self::MarketOverride(key) => format!("market_override/{}", key.storage_text()),
            Self::ApprovalPolicy(key) => format!("approval_policy/{}", key.storage_text()),
            Self::Proposal(target) => format!("proposal/{}", target.storage_key()),
            Self::MarketDataRule(selector) => {
                format!("market_data_rule/{}", selector.storage_text())
            }
        }
    }
}

/// Initial closed set of reference resources. Instrument terms stay in ReferenceRecord.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    content = "definition",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum MasterDefinition {
    /// Explicit issuer mappings and actual default notices.
    IssuerScope(Box<crate::issuer_reference::IssuerScopeDefinition>),
    /// Full native core contracts/settings, with market values resolved separately.
    Calculation(Box<crate::core_workflow::CoreDefinition>),
    /// Entity attributes.
    Entity(Box<EntityDefinition>),
    /// Calendar rules dispatch. Shared, so every bond resolved on one version holds one
    /// table.
    Calendar(std::sync::Arc<CalendarDefinition>),
    /// Product convention pack.
    Convention(Box<ConventionDefinition>),
    /// External mapping assertion.
    Identifier(Box<IdentifierMapping>),
    /// Full dated exchange contract; no instrument-family inference.
    Futures(Box<crate::futures_reference::FuturesDefinition>),
    /// Eligible securities and published conversion factors.
    Basket(Box<crate::futures_reference::BasketDefinition>),
    /// Exact cash hedge input universe.
    CashUniverse(Box<crate::futures_reference::CashUniverseDefinition>),
    /// Complete position snapshot; omission never means merge with an older snapshot.
    Book(Box<BookDefinition>),
    /// Rate index publication rule and declared conventions.
    RateIndex(Box<RateIndexDefinition>),
    /// Inflation index base period and publication day.
    InflationIndex(Box<InflationIndexDefinition>),
    /// An inflation index's published level for one month.
    InflationIndexLevel(Box<InflationIndexLevel>),
    /// A book's approved limits; written only through the book limit routes.
    LimitSet(Box<crate::limits::LimitSetDefinition>),
    /// A proposed change to a book's limits; written only through the book limit routes.
    LimitProposal(Box<crate::limits::LimitProposalDefinition>),
    /// A book's limit acknowledgements; written only through the book limit routes.
    LimitAcknowledgements(Box<crate::limits::LimitAcknowledgementsDefinition>),
    /// A book's desk closes; written only through the book close routes and schedule.
    BookClose(Box<crate::book_close::BookCloseDefinition>),
    /// How a stored bond is quoted.
    PricingRule(Box<crate::level_pricing::PricingRuleDefinition>),
    /// Government securities that spreads are quoted to.
    BenchmarkSet(Box<crate::level_pricing::BenchmarkSetDefinition>),
    /// One observable's definition.
    Observable(Box<ObservableDefinition>),
    /// How one source's quotes of one observable are read.
    SourceBinding(Box<SourceBinding>),
    /// One curve's definition.
    CurveDefinition(Box<CurveDefinition>),
    /// Curves defined and built together.
    CurveGroup(Box<CurveGroupDefinition>),
    /// One market data set's definition.
    MarketDataSet(Box<MarketDataSetDefinition>),
    /// One business date's frozen values; written only through the set and close routes.
    DatedMarketDataSet(Box<DatedMarketDataSet>),
    /// A value set in place of an observed one; written only through the override routes.
    MarketOverride(Box<MarketOverride>),
    /// Who proposes and approves one kind and scope of change.
    ApprovalPolicy(Box<ApprovalPolicyDefinition>),
    /// A proposed change; written only through the routes of the resource it changes.
    Proposal(Box<ProposalDefinition>),
    /// The rule one selector's observations are held to.
    MarketDataRule(Box<MarketDataRule>),
}

impl MasterDefinition {
    /// What committing this leads to: the change an open proposal would commit, so it is
    /// checked when it is proposed, and any other definition itself.
    #[must_use]
    pub fn as_committed(&self) -> &Self {
        match self {
            Self::Proposal(proposal) if proposal.is_open() => &proposal.change,
            definition => definition,
        }
    }

    /// The resource kind.
    pub fn kind(&self) -> MasterKind {
        match self {
            Self::IssuerScope(_) => MasterKind::IssuerScope,
            Self::Calculation(_) => MasterKind::Calculation,
            Self::Entity(_) => MasterKind::Entity,
            Self::Calendar(_) => MasterKind::Calendar,
            Self::Convention(_) => MasterKind::Convention,
            Self::Identifier(_) => MasterKind::Identifier,
            Self::Futures(_) => MasterKind::Futures,
            Self::Basket(_) => MasterKind::Basket,
            Self::CashUniverse(_) => MasterKind::CashUniverse,
            Self::Book(_) => MasterKind::Book,
            Self::RateIndex(_) => MasterKind::RateIndex,
            Self::InflationIndex(_) => MasterKind::InflationIndex,
            Self::InflationIndexLevel(_) => MasterKind::InflationIndexLevel,
            Self::LimitSet(_) => MasterKind::LimitSet,
            Self::LimitProposal(_) => MasterKind::LimitProposal,
            Self::LimitAcknowledgements(_) => MasterKind::LimitAcknowledgements,
            Self::BookClose(_) => MasterKind::BookClose,
            Self::PricingRule(_) => MasterKind::PricingRule,
            Self::BenchmarkSet(_) => MasterKind::BenchmarkSet,
            Self::Observable(_) => MasterKind::Observable,
            Self::SourceBinding(_) => MasterKind::SourceBinding,
            Self::CurveDefinition(_) => MasterKind::CurveDefinition,
            Self::CurveGroup(_) => MasterKind::CurveGroup,
            Self::MarketDataSet(_) => MasterKind::MarketDataSet,
            Self::DatedMarketDataSet(_) => MasterKind::DatedMarketDataSet,
            Self::MarketOverride(_) => MasterKind::MarketOverride,
            Self::ApprovalPolicy(_) => MasterKind::ApprovalPolicy,
            Self::Proposal(_) => MasterKind::Proposal,
            Self::MarketDataRule(_) => MasterKind::MarketDataRule,
        }
    }
    /// Typed internal identity.
    pub fn key(&self) -> MasterKey {
        match self {
            Self::IssuerScope(v) => MasterKey::IssuerScope(v.id.clone()),
            Self::Calculation(v) => MasterKey::Calculation(v.id.clone()),
            Self::Entity(v) => MasterKey::Entity(v.entity_id.clone()),
            Self::Calendar(v) => MasterKey::Calendar(v.calendar_id.clone()),
            Self::Convention(v) => MasterKey::Convention(v.convention_id.clone()),
            Self::Identifier(v) => MasterKey::Identifier(v.mapping_id.clone()),
            Self::Futures(v) => MasterKey::Futures(v.contract.instrument_id.clone()),
            Self::Basket(v) => MasterKey::Basket(v.basket.stamp.id.clone()),
            Self::CashUniverse(v) => MasterKey::CashUniverse(v.universe.stamp.id.clone()),
            Self::Book(v) => MasterKey::Book(v.book_id.clone()),
            Self::RateIndex(v) => MasterKey::RateIndex(v.rate_index_id.clone()),
            Self::InflationIndex(v) => MasterKey::InflationIndex(v.index_id.clone()),
            Self::InflationIndexLevel(v) => MasterKey::InflationIndexLevel(v.index_month()),
            Self::LimitSet(v) => MasterKey::LimitSet(v.book_id.clone()),
            Self::LimitProposal(v) => MasterKey::LimitProposal(v.book_id.clone()),
            Self::LimitAcknowledgements(v) => MasterKey::LimitAcknowledgements(v.book_id.clone()),
            Self::BookClose(v) => MasterKey::BookClose(v.book_id.clone()),
            Self::PricingRule(v) => MasterKey::PricingRule(v.instrument_id.clone()),
            Self::BenchmarkSet(v) => MasterKey::BenchmarkSet(v.benchmark_set_id.clone()),
            Self::Observable(v) => MasterKey::Observable(v.market_data_key.clone()),
            Self::SourceBinding(v) => MasterKey::SourceBinding(v.observation_key()),
            Self::CurveDefinition(v) => MasterKey::CurveDefinition(v.curve_id.clone()),
            Self::CurveGroup(v) => MasterKey::CurveGroup(v.group_id.clone()),
            Self::MarketDataSet(v) => MasterKey::MarketDataSet(v.set_id.clone()),
            Self::DatedMarketDataSet(v) => MasterKey::DatedMarketDataSet(v.dated_key()),
            Self::MarketOverride(v) => MasterKey::MarketOverride(v.override_key()),
            Self::ApprovalPolicy(v) => MasterKey::ApprovalPolicy(v.governs),
            Self::Proposal(v) => MasterKey::Proposal(Box::new(v.target())),
            Self::MarketDataRule(v) => MasterKey::MarketDataRule(v.selector.clone()),
        }
    }
    /// Economic validity.
    pub fn effective(&self) -> EffectiveInterval {
        match self {
            Self::IssuerScope(v) => v.effective,
            Self::Calculation(v) => v.effective,
            Self::Entity(v) => v.effective,
            Self::Calendar(v) => v.effective,
            Self::Convention(v) => v.effective,
            Self::Identifier(v) => v.effective,
            Self::Futures(v) => v.effective,
            Self::Basket(v) => v.effective,
            Self::CashUniverse(v) => v.effective,
            Self::Book(v) => v.effective,
            Self::RateIndex(v) => v.effective,
            Self::InflationIndex(v) => v.effective,
            Self::InflationIndexLevel(v) => v.effective,
            Self::LimitSet(v) => v.effective,
            Self::LimitProposal(v) => v.effective,
            Self::LimitAcknowledgements(v) => v.effective,
            Self::BookClose(v) => v.effective,
            Self::PricingRule(v) => v.effective,
            Self::BenchmarkSet(v) => v.effective,
            Self::Observable(v) => v.effective,
            Self::SourceBinding(v) => v.effective,
            Self::CurveDefinition(v) => v.effective,
            Self::CurveGroup(v) => v.effective,
            Self::MarketDataSet(v) => v.effective,
            Self::DatedMarketDataSet(v) => v.effective,
            Self::MarketOverride(v) => v.effective,
            Self::ApprovalPolicy(v) => v.effective,
            Self::Proposal(v) => v.effective,
            Self::MarketDataRule(v) => v.effective,
        }
    }
    /// Validate complete bounded fields, independently of backend state.
    pub fn validate(&self) -> Result<(), ReferenceError> {
        self.effective().validate()?;
        let provenance = match self {
            Self::IssuerScope(v) => {
                v.validate(None)?;
                &v.provenance
            }
            Self::Calculation(v) => {
                v.validate()?;
                &v.provenance
            }
            Self::Entity(v) => {
                bounded_text(&v.legal_name, 1024)?;
                bounded_text(&v.country, 128)?;
                if v.parent
                    .as_ref()
                    .is_some_and(|p| p.entity_id == v.entity_id)
                {
                    return Err(ReferenceError::InvalidInput("entity cannot parent itself"));
                }
                &v.provenance
            }
            Self::Calendar(v) => {
                v.validate()?;
                &v.provenance
            }
            Self::Convention(v) => {
                v.settings.validate()?;
                &v.provenance
            }
            Self::Identifier(v) => {
                v.identifier.validate()?;
                &v.provenance
            }
            Self::Futures(v) => {
                v.contract
                    .validate()
                    .map_err(|e| ReferenceError::InvalidInput(e.reason))?;
                &v.provenance
            }
            Self::Basket(v) => {
                v.basket
                    .validate()
                    .map_err(|e| ReferenceError::InvalidInput(e.reason))?;
                &v.provenance
            }
            Self::CashUniverse(v) => {
                v.universe
                    .validate()
                    .map_err(|e| ReferenceError::InvalidInput(e.reason))?;
                &v.provenance
            }
            Self::Book(v) => {
                v.validate()?;
                &v.provenance
            }
            Self::RateIndex(v) => {
                if v.publication_lag_business_days > 10 || v.publication_utc_seconds >= 86_400 {
                    return Err(ReferenceError::InvalidInput(
                        "publication lag is at most 10 business days, at a time of day",
                    ));
                }
                v.conventions.validate(Some(v.kind))?;
                &v.provenance
            }
            Self::InflationIndex(v) => {
                v.validate()?;
                &v.provenance
            }
            Self::InflationIndexLevel(v) => {
                v.validate()?;
                &v.provenance
            }
            Self::LimitSet(v) => {
                v.validate()?;
                &v.provenance
            }
            Self::LimitProposal(v) => {
                v.validate()?;
                &v.provenance
            }
            Self::LimitAcknowledgements(v) => {
                v.validate()?;
                &v.provenance
            }
            Self::BookClose(v) => {
                v.validate()?;
                &v.provenance
            }
            Self::PricingRule(v) => {
                v.validate()?;
                &v.provenance
            }
            Self::BenchmarkSet(v) => {
                v.validate()?;
                &v.provenance
            }
            Self::Observable(v) => {
                v.validate()?;
                &v.provenance
            }
            Self::SourceBinding(v) => {
                v.validate()?;
                &v.provenance
            }
            Self::CurveDefinition(v) => {
                v.validate()?;
                &v.provenance
            }
            Self::CurveGroup(v) => {
                v.validate()?;
                &v.provenance
            }
            Self::MarketDataSet(v) => {
                v.validate()?;
                &v.provenance
            }
            Self::DatedMarketDataSet(v) => {
                v.validate()?;
                &v.provenance
            }
            Self::MarketOverride(v) => {
                v.validate()?;
                &v.provenance
            }
            Self::ApprovalPolicy(v) => {
                v.validate()?;
                &v.provenance
            }
            Self::Proposal(v) => {
                v.validate()?;
                &v.provenance
            }
            Self::MarketDataRule(v) => {
                v.validate()?;
                &v.provenance
            }
        };
        bounded_text(&provenance.evidence_reference, 512)
    }

    /// Supplied source stamp for the closed futures/cash resource set.
    pub fn futures_stamp(&self) -> Option<&convex_core::futures::ReferenceStamp> {
        match self {
            Self::Futures(v) => Some(&v.contract.stamp),
            Self::Basket(v) => Some(&v.basket.stamp),
            Self::CashUniverse(v) => Some(&v.universe.stamp),
            _ => None,
        }
    }
}

/// Create or replace a complete definition by compare-and-set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MasterChange {
    /// None requires a never-used key; Some requires that exact current version.
    pub expected_version: Option<Version>,
    /// Complete definition; omission never means merge with old attributes.
    pub definition: MasterDefinition,
}

/// Immutable resource record with economic and recorded time kept separately.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MasterRecord {
    /// Persisted contract version.
    pub schema_version: SchemaVersion,
    /// Positive monotonic version per typed key.
    pub version: Version,
    /// Application-supplied commit time.
    pub recorded_at: UtcTimestamp,
    /// Full immutable definition.
    pub definition: MasterDefinition,
}

impl MasterRecord {
    /// Whether `lookup` may select this version: known by its cutoff and admitted by its
    /// kind's [`VersionSelection`] at its instant. The newest such version is selected.
    #[must_use]
    pub fn is_selectable_at(&self, lookup: ReferenceLookup) -> bool {
        if self.recorded_at > lookup.known_at {
            return false;
        }
        let effective = self.definition.effective();
        match self.definition.kind().version_selection() {
            VersionSelection::NewestKnown => true,
            VersionSelection::NewestStarted => effective.from <= lookup.as_of,
            VersionSelection::NewestHolding => effective.contains(lookup.as_of),
        }
    }
}

/// Resolution identifies the assertion and target version, including entity mappings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IdentifierResolution {
    /// Exact historical mapping assertion consumed.
    pub mapping: MasterRecord,
    /// Stable internal target.
    pub target: ReferenceTarget,
    /// Effective/known-at target version.
    pub target_version: Version,
}

/// Fully resolved resources for a service valuation. No repository enters pure pricing.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResolvedBondReference {
    /// Pinned bond terms version.
    pub record: ReferenceRecord,
    /// Pinned issuer attributes.
    pub issuer: MasterRecord,
    /// The version of the calendar the bond names in force at the cutoff.
    pub calendar: MasterRecord,
    /// Pinned convention pack.
    pub convention: MasterRecord,
    /// A floating rate note's pinned rate index and its calendar in force at the cutoff.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub floating: Option<ResolvedFloating>,
    /// The bond's pricing rule in force at the cutoff; none for a bond quoted by price.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pricing_rule: Option<crate::level_pricing::ResolvedPricingRule>,
}

impl ResolvedBondReference {
    /// How the bond is quoted under its pinned rule; none when it has no rule.
    pub fn pricing_method(&self) -> Option<&crate::level_pricing::PricingMethod> {
        self.pricing_rule.as_ref().map(|rule| &rule.method)
    }

    /// Whether its pinned rule no longer applies to its terms
    /// ([`crate::level_pricing::ResolvedPricingRule::applies_to`]): a bond revised after its
    /// rule was committed, since a revision does not check the rule in force.
    pub fn is_rule_misapplied(&self) -> bool {
        match (&self.pricing_rule, &self.record.bond) {
            (Some(rule), Some(bond)) => !rule.applies_to(bond),
            _ => false,
        }
    }

    /// The calendar versions it reads: the bond's, then a floating rate note's index's.
    pub fn calendar_records(&self) -> impl Iterator<Item = &MasterRecord> {
        std::iter::once(&self.calendar)
            .chain(self.floating.as_ref().map(|floating| &floating.calendar))
    }
}

/// The resources a floating rate note's coupons depend on, beyond its own.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResolvedFloating {
    /// Pinned rate index.
    pub index: MasterRecord,
    /// The version of the calendar the index names in force at the cutoff.
    pub calendar: MasterRecord,
}

/// Validate complete contract fields before pricing, with no model substitutions.
pub fn validate_valuation_terms(bond: &BondReferenceData) -> Result<(), ReferenceError> {
    let terms = bond
        .contractual_terms
        .as_ref()
        .ok_or(ReferenceError::InvalidInput(
            "complete contractual terms required; migrate reference data",
        ))?;
    terms.effective.validate()?;
    terms.settings.validate()?;
    match terms.stub {
        BondStub::None
            if bond.first_coupon_date.is_none() && terms.penultimate_coupon_date.is_none() => {}
        BondStub::ShortFirst
            if bond.first_coupon_date.is_some() && terms.penultimate_coupon_date.is_none() => {}
        BondStub::ShortLast => {
            return Err(ReferenceError::Unsupported(
                "short last stubs require completed shared schedule support",
            ))
        }
        BondStub::LongFirst | BondStub::LongLast => {
            return Err(ReferenceError::Unsupported(
                "long stubs require completed shared schedule support",
            ))
        }
        _ => {
            return Err(ReferenceError::InvalidInput(
                "stub policy conflicts with coupon boundaries",
            ))
        }
    }
    if bond.bond_type == BondType::FloatingRate {
        if terms.payment_lag > 30 {
            return Err(ReferenceError::InvalidInput(
                "payment lag is at most 30 business days",
            ));
        }
    } else if terms.payment_lag != 0 {
        return Err(ReferenceError::Unsupported(
            "reference pricing payment lag is not implemented",
        ));
    }
    bounded_text(&terms.provenance.evidence_reference, 512)?;
    let end = stated_schedule_end(bond, terms)?;
    if terms.dated_date.date() >= end
        || terms.redemption_value.decimal() <= rust_decimal::Decimal::ZERO
        || terms.issuer.entity_id.as_str() != bond.issuer_id
        || terms
            .penultimate_coupon_date
            .is_some_and(|d| d.date() <= terms.dated_date.date() || d.date() >= end)
        || bond
            .first_coupon_date
            .is_some_and(|d| d <= terms.dated_date.date() || d > end)
        || (bond
            .first_coupon_date
            .zip(terms.penultimate_coupon_date)
            .is_some_and(|(a, b)| a >= b.date()))
    {
        return Err(ReferenceError::InvalidInput(
            "inconsistent contractual dates/redemption/issuer",
        ));
    }
    let day_count = DayCountConvention::from_str(&bond.day_count)
        .map_err(|_| ReferenceError::InvalidInput("unknown day-count convention"))?;
    if day_count != terms.settings.day_count {
        return Err(ReferenceError::InvalidInput(
            "day-count label conflicts with contractual convention",
        ));
    }
    if ![1, 2, 4, 12].contains(&bond.frequency) {
        return Err(ReferenceError::Unsupported(
            "unsupported reference pricing frequency",
        ));
    }
    validate_sinking_schedule(bond, terms, end)?;
    if let Some(perpetual) = &terms.perpetual {
        validate_perpetual(bond, terms, perpetual)?;
    }
    if bond.bond_type == BondType::FixedBullet || bond.is_sinkable || bond.is_perpetual() {
        validate_bullet_boundaries(bond, terms, end)?;
    }
    if let Some(call) = &terms.call_terms {
        validate_call_terms(bond, terms, call, end)?;
    }
    if let Some(mechanics) = &terms.floating_mechanics {
        if bond.bond_type != BondType::FloatingRate || bond.floating_terms.is_none() {
            return Err(ReferenceError::InvalidInput(
                "floating mechanics require a floating rate note with floating terms",
            ));
        }
        mechanics.overrides.validate(None)?;
    }
    Ok(())
}

/// The end of the stated coupon schedule: a dated bond's maturity, or a perpetual's first
/// call. A bond has a maturity date or perpetual terms, exactly one, and perpetual terms
/// only as a perpetual.
fn stated_schedule_end(
    bond: &BondReferenceData,
    terms: &BondContractTerms,
) -> Result<convex_core::Date, ReferenceError> {
    let is_one_redemption = bond.maturity_date.is_some() != terms.perpetual.is_some()
        && bond.is_perpetual() == terms.perpetual.is_some();
    bond.schedule_end()
        .filter(|_| is_one_redemption)
        .ok_or(ReferenceError::InvalidInput(
            "a dated bond has a maturity date, and a perpetual has perpetual terms and none",
        ))
}

/// A perpetual the service values: a positive fixed coupon under 30/360 US or 30E/360,
/// redeemed only by its calls, each at a price above 0 and at most 1,000 on at most 366
/// days' notice, every whole number of coupon periods up to 150 years. Its first call falls
/// on a day every month has, or on month end with `end_of_month`, so dates rolled from it
/// never clamp. It has no call schedule or call terms, and no put, sinks, floating or
/// inflation terms. The library's own admission, run when the bond is committed, also
/// holds each regular period to 1/f year.
fn validate_perpetual(
    bond: &BondReferenceData,
    terms: &BondContractTerms,
    perpetual: &PerpetualTerms,
) -> Result<(), ReferenceError> {
    use rust_decimal::Decimal;
    if !bond.is_callable
        || !bond.call_schedule.is_empty()
        || terms.call_terms.is_some()
        || bond.has_terms_beyond_calls()
    {
        return Err(ReferenceError::InvalidInput(
            "a perpetual is callable through its perpetual terms only, with no call schedule or call terms, and no put, sinks, floating or inflation terms",
        ));
    }
    if !matches!(
        terms.settings.day_count,
        DayCountConvention::Thirty360US | DayCountConvention::Thirty360E
    ) {
        return Err(ReferenceError::InvalidInput(
            "a perpetual's day count is 30/360 US or 30E/360",
        ));
    }
    if bond.coupon_rate.is_none_or(|rate| rate <= Decimal::ZERO)
        || terms.redemption_value.decimal() != bond.face_value
    {
        return Err(ReferenceError::InvalidInput(
            "a perpetual pays a positive fixed coupon, and its redemption value is its face",
        ));
    }
    let period = 12 / bond.frequency;
    let interval = perpetual.call_interval_months;
    let price = perpetual.call_price.decimal();
    if interval == 0
        || !interval.is_multiple_of(period)
        || interval > 150 * 12
        || price <= Decimal::ZERO
        || price > Decimal::ONE_THOUSAND
        || perpetual.notice_days > 366
    {
        return Err(ReferenceError::InvalidInput(
            "a perpetual's calls recur every whole number of coupon periods up to 150 years, each at a price above 0 and at most 1,000 on at most 366 days' notice",
        ));
    }
    let first_call = perpetual.first_call_date.date();
    let is_regular_roll = if terms.settings.end_of_month {
        first_call.is_end_of_month() || first_call.day() <= 27
    } else {
        first_call.day() <= 28
    };
    if !is_regular_roll {
        return Err(ReferenceError::InvalidInput(
            "a perpetual's first call falls on a day every month has, or on month end with end_of_month",
        ));
    }
    Ok(())
}

/// Explicit call mechanics belong only to a callable with a dated, priced schedule.
fn validate_call_terms(
    bond: &BondReferenceData,
    terms: &BondContractTerms,
    call: &CallTerms,
    end: convex_core::Date,
) -> Result<(), ReferenceError> {
    if bond.bond_type != BondType::FixedCallable || !bond.is_callable {
        return Err(ReferenceError::InvalidInput(
            "call terms require a fixed callable bond",
        ));
    }
    if bond.call_schedule.iter().any(|entry| entry.is_make_whole) {
        return Err(ReferenceError::Unsupported(
            "make-whole calls need their own terms and model",
        ));
    }
    if call.notice_days > 366
        || bond.call_schedule.is_empty()
        || bond
            .call_schedule
            .windows(2)
            .any(|pair| pair[0].call_date >= pair[1].call_date)
        || bond.call_schedule.iter().any(|entry| {
            entry.call_date <= terms.dated_date.date()
                || entry.call_date > end
                || entry.call_price <= rust_decimal::Decimal::ZERO
        })
    {
        return Err(ReferenceError::InvalidInput(
            "call schedule needs sorted unique dates inside the bond's life, positive prices and at most 366 notice days",
        ));
    }
    Ok(())
}

/// A sinking schedule exists exactly when the bond is sinkable, and only on an amortizing
/// fixed-coupon bond with no other embedded terms. Its sinks fall on increasing dates after
/// issue and accrual start and no later than maturity. Each retires a positive face at a
/// price above zero and at most 1,000. Together they retire at most the original face, and
/// all of it only when the last sink is on maturity. Each amount and price has at most 15
/// significant digits, so the library's binary schedule holds it exactly.
fn validate_sinking_schedule(
    bond: &BondReferenceData,
    terms: &BondContractTerms,
    end: convex_core::Date,
) -> Result<(), ReferenceError> {
    use rust_decimal::Decimal;
    let sinks = &terms.sinking_schedule;
    if bond.is_sinkable == sinks.is_empty() {
        return Err(ReferenceError::InvalidInput(
            "a bond is sinkable exactly when its terms hold a sinking schedule",
        ));
    }
    if sinks.is_empty() {
        return Ok(());
    }
    if !is_mandatory_sinker(bond) {
        return Err(ReferenceError::InvalidInput(
            "a sinking schedule belongs to an amortizing fixed-coupon bond with no calls, puts, floating or inflation terms",
        ));
    }
    if sinks.len() > MAX_SINKS {
        return Err(ReferenceError::InvalidInput(
            "a sinking schedule holds at most 1,024 sinks",
        ));
    }
    let mut previous = terms.dated_date.date().max(bond.issue_date);
    let mut retired = Decimal::ZERO;
    for sink in sinks {
        let (amount, price) = (sink.amount.decimal(), sink.price.decimal());
        if sink.date.date() <= previous
            || sink.date.date() > end
            || amount <= Decimal::ZERO
            || price <= Decimal::ZERO
            || price > Decimal::ONE_THOUSAND
            || !is_exact_in_binary(amount)
            || !is_exact_in_binary(price)
        {
            return Err(ReferenceError::InvalidInput(
                "each sink needs a later date after issue and up to maturity, a positive amount and a price above 0 and at most 1,000, each with at most 15 significant digits",
            ));
        }
        retired = retired
            .checked_add(amount)
            .ok_or(ReferenceError::InvalidInput("sink amounts overflow"))?;
        previous = sink.date.date();
    }
    if retired > Decimal::ONE_HUNDRED || (retired == Decimal::ONE_HUNDRED && previous != end) {
        return Err(ReferenceError::InvalidInput(
            "the sinks retire at most the original face, and all of it only with a sink on maturity",
        ));
    }
    Ok(())
}

/// Whether `value` reads back exactly from the binary float the library's sinking schedule
/// holds it in.
fn is_exact_in_binary(value: rust_decimal::Decimal) -> bool {
    use rust_decimal::prelude::ToPrimitive;
    value
        .to_f64()
        .and_then(|binary| rust_decimal::Decimal::try_from(binary).ok())
        == Some(value)
}

/// A sinking-fund bond the service values: an amortizing fixed-coupon bond whose only
/// embedded terms are its mandatory sinks.
pub fn is_mandatory_sinker(bond: &BondReferenceData) -> bool {
    bond.bond_type == BondType::Amortizing
        && bond.is_sinkable
        && bond
            .contractual_terms
            .as_ref()
            .is_some_and(|terms| !terms.sinking_schedule.is_empty())
        && !bond.has_terms_beyond_sinks()
}

/// The coupon boundaries step regularly from the first coupon date to `end`, the stated
/// schedule's: a maturity, or a perpetual's first call.
fn validate_bullet_boundaries(
    bond: &BondReferenceData,
    terms: &BondContractTerms,
    end: convex_core::Date,
) -> Result<(), ReferenceError> {
    let months = (12 / bond.frequency) as i32;
    let first = bond.first_coupon_date.unwrap_or(terms.dated_date.date());
    if bond.first_coupon_date.is_some() {
        let mut regular = terms
            .dated_date
            .date()
            .add_months(months)
            .map_err(|_| ReferenceError::InvalidInput("coupon date outside calendar range"))?;
        if terms.settings.end_of_month && terms.dated_date.date().is_end_of_month() {
            regular = regular.end_of_month();
        }
        if first > regular {
            return Err(ReferenceError::Unsupported(
                "long first coupon period is not supported",
            ));
        }
    }
    let mut date = first;
    for step in 0..=1200 {
        if date == end {
            return Ok(());
        }
        if step == 1200 {
            return Err(ReferenceError::CapacityExceeded);
        }
        if date > end {
            return Err(ReferenceError::InvalidInput(
                "coupon boundaries imply an undeclared stub",
            ));
        }
        date = date
            .add_months(months)
            .map_err(|_| ReferenceError::InvalidInput("coupon date outside calendar range"))?;
        if terms.settings.end_of_month && first.is_end_of_month() {
            date = date.end_of_month();
        }
    }
    Err(ReferenceError::CapacityExceeded)
}

/// Require matching immutable resources known by the cutoff, before production valuation.
pub fn validate_resolved_bond(
    reference: &ResolvedBondReference,
    lookup: ReferenceLookup,
) -> Result<(), ReferenceError> {
    let bond = reference
        .record
        .bond
        .as_ref()
        .ok_or(ReferenceError::NotFound)?;
    if reference.record.recorded_at > lookup.known_at {
        return Err(ReferenceError::NotFound);
    }
    validate_service_resources(
        bond,
        &reference.issuer,
        &reference.calendar,
        &reference.convention,
        lookup,
    )?;
    match (is_valued_floating(bond), &reference.floating) {
        (true, Some(floating)) => validate_floating_resources(bond, floating, lookup)?,
        (false, None) => {}
        _ => {
            return Err(ReferenceError::InvalidInput(
                "floating resources belong exactly to a floating rate note",
            ))
        }
    }
    reference
        .pricing_rule
        .as_ref()
        .map_or(Ok(()), |rule| rule.validate(lookup.known_at))
}

/// The checks of [`validate_resolved_bond`] that read `lookup`: the record was recorded
/// by its cutoff, its terms are effective at its instant, and so is every resource,
/// each recorded by the cutoff. Every other check reads the reference alone, so a
/// reference that passed [`validate_resolved_bond`] at one lookup passes it at another
/// exactly when it passes this.
pub fn validate_resolved_bond_at(
    reference: &ResolvedBondReference,
    lookup: ReferenceLookup,
) -> Result<(), ReferenceError> {
    let terms = reference
        .record
        .bond
        .as_ref()
        .ok_or(ReferenceError::NotFound)?
        .contractual_terms
        .as_ref()
        .ok_or(ReferenceError::InvalidInput("missing terms"))?;
    if reference.record.recorded_at > lookup.known_at || !terms.effective.contains(lookup.as_of) {
        return Err(ReferenceError::NotFound);
    }
    let floating = reference
        .floating
        .iter()
        .flat_map(|floating| [&floating.index, &floating.calendar]);
    [
        &reference.issuer,
        &reference.calendar,
        &reference.convention,
    ]
    .into_iter()
    .chain(floating)
    .try_for_each(|record| resource_in_scope(record, lookup))?;
    // A rule is pinned until the next activation; only its recording is compared with
    // the cutoff.
    if reference
        .pricing_rule
        .as_ref()
        .is_some_and(|rule| rule.recorded_at > lookup.known_at)
    {
        return Err(ReferenceError::InvalidInput(
            "reference resource outside effective/known-at scope",
        ));
    }
    Ok(())
}

/// A resource record known by the lookup's cutoff and effective at its instant.
fn resource_in_scope(record: &MasterRecord, lookup: ReferenceLookup) -> Result<(), ReferenceError> {
    if record.recorded_at > lookup.known_at || !record.definition.effective().contains(lookup.as_of)
    {
        return Err(ReferenceError::InvalidInput(
            "reference resource outside effective/known-at scope",
        ));
    }
    Ok(())
}

/// A floating rate note the service values: floating terms without a cap or floor, and
/// explicit mechanics pinning its rate index.
pub fn is_valued_floating(bond: &BondReferenceData) -> bool {
    bond.bond_type == BondType::FloatingRate
        && bond
            .floating_terms
            .as_ref()
            .is_some_and(|f| f.cap.is_none() && f.floor.is_none())
        && bond
            .contractual_terms
            .as_ref()
            .is_some_and(|t| t.floating_mechanics.is_some())
}

/// Check a floating rate note's pinned rate index and index calendar against its terms.
pub fn validate_floating_resources(
    bond: &BondReferenceData,
    floating: &ResolvedFloating,
    lookup: ReferenceLookup,
) -> Result<(), ReferenceError> {
    let contract = bond
        .contractual_terms
        .as_ref()
        .ok_or(ReferenceError::InvalidInput("missing terms"))?;
    let mechanics = contract
        .floating_mechanics
        .as_ref()
        .ok_or(ReferenceError::InvalidInput("missing floating mechanics"))?;
    let terms = bond
        .floating_terms
        .as_ref()
        .ok_or(ReferenceError::InvalidInput("missing floating terms"))?;
    for record in [&floating.index, &floating.calendar] {
        record.definition.validate()?;
        resource_in_scope(record, lookup)?;
    }
    let (MasterDefinition::RateIndex(index), MasterDefinition::Calendar(calendar)) =
        (&floating.index.definition, &floating.calendar.definition)
    else {
        return Err(ReferenceError::InvalidInput(
            "pinned floating resources conflict with terms",
        ));
    };
    if index.rate_index_id != mechanics.index.id
        || floating.index.version != mechanics.index.version
        || index.calendar_id != calendar.calendar_id
        || index.currency != bond.currency
    {
        return Err(ReferenceError::InvalidInput(
            "pinned floating resources conflict with terms",
        ));
    }
    calendar.ensure_rules_implemented()?;
    use convex_core::ids::FloatingRateIndex as I;
    let kind = match terms.index {
        I::Sofr | I::Estr | I::Sonia => Some(RateIndexKind::Overnight),
        I::Euribor(_) | I::TermSofr(_) => Some(RateIndexKind::Term),
        I::Other(_) => None,
    };
    if kind.is_some_and(|kind| kind != index.kind) {
        return Err(ReferenceError::InvalidInput(
            "the bond's index and its rate-index resource differ in kind",
        ));
    }
    mechanics.overrides.validate(Some(index.kind))
}

/// Check caller-supplied terms against exact resolved service resources.
pub fn validate_service_resources(
    bond: &BondReferenceData,
    issuer: &MasterRecord,
    calendar: &MasterRecord,
    convention: &MasterRecord,
    lookup: ReferenceLookup,
) -> Result<(), ReferenceError> {
    crate::reference_repository::validate_bond_reference(bond)?;
    let terms = bond
        .contractual_terms
        .as_ref()
        .ok_or(ReferenceError::InvalidInput("missing terms"))?;
    // Expanded families require their complete contractual models in subsequent tasks.
    // A fixed callable is admitted only with its explicit call mechanics, a floating rate
    // note only with its rate index and no cap or floor, which need an option model, a
    // sinking-fund bond only with mandatory sinks, and a perpetual only with its terms.
    let callable = bond.bond_type == BondType::FixedCallable && terms.call_terms.is_some();
    let floating = is_valued_floating(bond);
    let sinker = is_mandatory_sinker(bond);
    let perpetual = bond.is_perpetual();
    if !(callable
        || floating
        || sinker
        || perpetual
        || matches!(bond.bond_type, BondType::FixedBullet | BondType::ZeroCoupon))
        || (!callable && !perpetual && (bond.is_callable || !bond.call_schedule.is_empty()))
        || bond.is_putable
        || (!sinker && bond.is_sinkable)
        || (!floating && bond.floating_terms.is_some())
        || bond.inflation_index.is_some()
        || bond.inflation_base_index.is_some()
        || bond.has_deflation_floor
    {
        return Err(ReferenceError::Unsupported(
            "service reference valuation supports nominal fixed bullets, zeros, callables with explicit call terms, uncapped floating rate notes with a rate index, sinking-fund bonds with mandatory sinks and fixed-coupon callable perpetuals",
        ));
    }
    if !terms.effective.contains(lookup.as_of) {
        return Err(ReferenceError::NotFound);
    }
    for record in [issuer, calendar, convention] {
        record.definition.validate()?;
        resource_in_scope(record, lookup)?;
    }
    if let MasterDefinition::Calendar(definition) = &calendar.definition {
        definition.ensure_rules_implemented()?;
    }
    validate_resource_pins(bond, issuer, calendar, convention)
}

/// Refuse a calendar write that would end a calendar, or narrow it: a version is
/// open-ended, and a revision covers every date the version it replaces (`previous`) covers.
fn admit_calendar_write(
    definition: &MasterDefinition,
    previous: Option<&MasterRecord>,
) -> Result<(), ReferenceError> {
    let MasterDefinition::Calendar(calendar) = definition else {
        return Ok(());
    };
    if calendar.effective.until.is_some() {
        return Err(ReferenceError::InvalidInput(
            "a calendar version is open-ended: a calendar is revised, never ended",
        ));
    }
    if let Some(MasterDefinition::Calendar(held)) = previous.map(|r| &r.definition) {
        if !calendar.covers(held.coverage_from, held.coverage_until) {
            return Err(ReferenceError::InvalidInput(
                "a calendar revision covers every date the version it replaces covers",
            ));
        }
    }
    Ok(())
}

/// Plan bounded compare-and-set master changes; adapters commit the resulting receipt atomically.
pub fn plan_master_changes(
    changes: &[MasterChange],
    recorded_at: UtcTimestamp,
    mut current: impl FnMut(&MasterKey) -> Result<Option<MasterRecord>, ReferenceError>,
) -> Result<Vec<MasterRecord>, ReferenceError> {
    if changes.len() > crate::reference_repository::MAX_REFERENCE_CHANGES {
        return Err(ReferenceError::CapacityExceeded);
    }
    let mut keys = BTreeSet::new();
    let mut records = Vec::with_capacity(changes.len());
    for change in changes {
        change.definition.validate()?;
        let key = change.definition.key();
        if !keys.insert(key.clone()) {
            return Err(ReferenceError::InvalidInput(
                "duplicate master key in command",
            ));
        }
        let previous = current(&key)?;
        admit_calendar_write(&change.definition, previous.as_ref())?;
        if let MasterDefinition::Proposal(proposal) = &change.definition {
            if proposal.is_open() {
                admit_calendar_write(&proposal.change, current(&proposal.target())?.as_ref())?;
            }
        }
        if let MasterDefinition::IssuerScope(scope) = &change.definition {
            scope.validate(Some(recorded_at))?;
            if let Some(MasterRecord {
                definition: MasterDefinition::IssuerScope(old),
                ..
            }) = &previous
            {
                scope.directory.preserves(&old.directory).map_err(|_| {
                    ReferenceError::InvalidInput(
                        "issuer mappings/default facts cannot be removed or reassigned",
                    )
                })?;
            }
        }
        let number = match (change.expected_version, previous) {
            (None, None) => 1,
            (Some(expected), Some(previous)) if expected == previous.version => {
                if recorded_at < previous.recorded_at {
                    return Err(ReferenceError::InvalidInput(
                        "recording time cannot move backwards",
                    ));
                }
                // The key renders all of an observable's kind but a future's listed contract,
                // so a later version keeps the kind whole.
                if let (MasterDefinition::Observable(next), MasterDefinition::Observable(held)) =
                    (&change.definition, &previous.definition)
                {
                    if next.kind != held.kind {
                        return Err(ReferenceError::InvalidInput(
                            "an observable keeps its kind and listed contract across versions",
                        ));
                    }
                }
                if let (
                    MasterDefinition::MarketDataSet(next),
                    MasterDefinition::MarketDataSet(held),
                ) = (&change.definition, &previous.definition)
                {
                    if next.purpose != held.purpose {
                        return Err(ReferenceError::InvalidInput(
                            "a market data set keeps its purpose across versions",
                        ));
                    }
                }
                previous
                    .version
                    .get()
                    .checked_add(1)
                    .ok_or(ReferenceError::CapacityExceeded)?
            }
            _ => {
                return Err(ReferenceError::Conflict(
                    "master expected version differs from current",
                ))
            }
        };
        records.push(MasterRecord {
            schema_version: SchemaVersion::V2,
            version: Version::new(number).map_err(|_| ReferenceError::CapacityExceeded)?,
            recorded_at,
            definition: change.definition.clone(),
        });
        if let Some(stamp) = change.definition.futures_stamp() {
            if stamp.version.get() != number || stamp.available_at > recorded_at {
                return Err(ReferenceError::InvalidInput(
                    "supplied futures resource version/availability conflicts with committed revision",
                ));
            }
        }
    }
    Ok(records)
}

/// Validate cross-resource integrity against planned versions and one backend transaction.
/// Referenced versions must already be known or be committed in this same command.
pub fn validate_reference_links(
    commit: &crate::reference_repository::ReferenceCommit,
    mut bond_current: impl FnMut(
        &convex_core::ids::InstrumentId,
    ) -> Result<Option<ReferenceRecord>, ReferenceError>,
    mut master_version: impl FnMut(&MasterKey, Version) -> Result<Option<MasterRecord>, ReferenceError>,
    mut master_current: impl FnMut(&MasterKey) -> Result<Option<MasterRecord>, ReferenceError>,
    mut bond_version: impl FnMut(
        &convex_core::ids::InstrumentId,
        Version,
    ) -> Result<Option<ReferenceRecord>, ReferenceError>,
) -> Result<(), ReferenceError> {
    let mut resource =
        |key: &MasterKey, version: Version| -> Result<MasterRecord, ReferenceError> {
            let record = commit
                .master_records
                .iter()
                .find(|r| r.definition.key() == *key && r.version == version)
                .cloned()
                .map(|r| Ok(Some(r)))
                .unwrap_or_else(|| master_version(key, version))?
                .ok_or(ReferenceError::InvalidInput(
                    "missing pinned reference resource",
                ))?;
            if record.recorded_at > commit.recorded_at {
                return Err(ReferenceError::InvalidInput(
                    "reference resource is not yet known",
                ));
            }
            Ok(record)
        };
    for record in &commit.records {
        let Some(bond) = &record.bond else {
            continue;
        };
        let terms = bond
            .contractual_terms
            .as_ref()
            .ok_or(ReferenceError::InvalidInput("missing contractual terms"))?;
        let issuer = resource(
            &MasterKey::Entity(terms.issuer.entity_id.clone()),
            terms.issuer.version,
        )?;
        // The version in force from the bond's effective start, known at commit, is the one
        // its coverage is checked against; valuation checks the version it reads again.
        let calendar = crate::calendar::calendar_in_force(
            commit,
            &MasterKey::Calendar(terms.calendar_id.clone()),
            terms.effective.from,
            &mut master_current,
            &mut resource,
        )?
        .ok_or(ReferenceError::InvalidInput(
            "a calendar named by id is in force from the record's effective start",
        ))?;
        let convention = resource(
            &MasterKey::Convention(terms.convention.id.clone()),
            terms.convention.version,
        )?;
        // Admission supports storage of expanded bond terms, while service valuation
        // has the stricter product/model gate in validate_resolved_bond.
        validate_resource_pins(bond, &issuer, &calendar, &convention)?;
        if let Some(floating) = &terms.floating_mechanics {
            ensure_rate_index(
                &floating.index,
                &mut resource,
                "a floating rate note pins a rate index resource",
            )?;
        }
    }
    for record in &commit.master_records {
        match &record.definition {
            MasterDefinition::IssuerScope(scope) => {
                for issuer in &scope.directory.issuers {
                    let value =
                        resource(&MasterKey::Entity(issuer.entity_id.clone()), issuer.version)?;
                    if !matches!(value.definition,MasterDefinition::Entity(ref e) if e.entity_id==issuer.entity_id
                    && e.effective.contains(scope.effective.from)
                    && match (scope.effective.until,e.effective.until) {
                        (_,None)=>true,
                        (Some(a),Some(b))=>a<=b,
                        (None,Some(_))=>false,
                    }) {
                        return Err(ReferenceError::InvalidInput(
                            "exact effective issuer entity attributes required",
                        ));
                    }
                }
            }
            MasterDefinition::Calculation(definition) => {
                if let Some(pin) =
                    crate::issuer_reference::issuer_scope_pin(&definition.reference_inputs)?
                {
                    let value = resource(&MasterKey::IssuerScope(pin.id), pin.version)?;
                    if !matches!(value.definition, MasterDefinition::IssuerScope(_)) {
                        return Err(ReferenceError::InvalidInput(
                            "exact issuer scope resource required",
                        ));
                    }
                }
            }
            MasterDefinition::Book(book) => {
                // A book is retired from a commit, never scheduled to retire later, so a
                // closed interval has ended by the time it is read.
                if book.is_retired() && !book.effective.has_ended_by(commit.recorded_at) {
                    return Err(ReferenceError::InvalidInput(
                        "a book's interval ends no later than the commit that closes it",
                    ));
                }
                // Pinned rows must name an instrument version that already exists.
                for position in &book.positions {
                    let Some(version) = position.reference_version else {
                        continue;
                    };
                    let id: convex_core::ids::InstrumentId = position.instrument_id.clone().into();
                    let known = commit
                        .records
                        .iter()
                        .find(|r| r.instrument_id == id && r.version == version)
                        .cloned()
                        .map(|r| Ok(Some(r)))
                        .unwrap_or_else(|| bond_version(&id, version))?;
                    if known.is_none_or(|r| r.bond.is_none() || r.recorded_at > commit.recorded_at)
                    {
                        return Err(ReferenceError::InvalidInput(
                            "book position pins a missing instrument version",
                        ));
                    }
                }
            }
            MasterDefinition::Entity(entity) => {
                let mut parent = entity.parent.clone();
                let mut seen = BTreeSet::from([entity.entity_id.clone()]);
                while let Some(pin) = parent {
                    if seen.len() >= 128 || !seen.insert(pin.entity_id.clone()) {
                        return Err(ReferenceError::InvalidInput(
                            "cyclic or excessively deep entity hierarchy",
                        ));
                    }
                    let record = resource(&MasterKey::Entity(pin.entity_id), pin.version)?;
                    let MasterDefinition::Entity(definition) = record.definition else {
                        return Err(ReferenceError::InvalidInput("invalid parent resource kind"));
                    };
                    parent = definition.parent;
                }
            }
            MasterDefinition::Identifier(mapping) => {
                match &mapping.target {
                    Some(ReferenceTarget::Instrument { instrument_id }) => {
                        let id: convex_core::ids::InstrumentId = instrument_id.clone().into();
                        if bond_at_commit(commit, &id, &mut bond_current)?.is_none() {
                            return Err(ReferenceError::InvalidInput(
                                "mapping target instrument is missing",
                            ));
                        }
                    }
                    Some(ReferenceTarget::Entity { entity_id }) => {
                        // Entity targets bind stable identity; attributes are resolved at query time.
                        ensure_master_exists(
                            commit,
                            &MasterKey::Entity(entity_id.clone()),
                            &mut resource,
                        )?;
                    }
                    Some(ReferenceTarget::Futures { instrument_id }) => {
                        ensure_master_exists(
                            commit,
                            &MasterKey::Futures(instrument_id.clone()),
                            &mut resource,
                        )?;
                    }
                    None => {}
                }
            }
            _ => {}
        }
    }
    crate::market_data_keys::validate_market_data_links(
        commit,
        &mut master_current,
        &mut resource,
        &mut bond_current,
    )?;
    crate::calendar::validate_calendar_links(commit, &mut master_current, &mut resource)?;
    crate::curve_definition::validate_curve_links(commit, &mut master_current)?;
    crate::market_override::validate_override_links(
        commit,
        &mut master_current,
        &mut bond_current,
    )?;
    crate::market_data_set::validate_set_links(commit, &mut master_current, &mut resource)?;
    crate::market_data_rules::validate_rule_links(commit, &mut master_current)?;
    crate::futures_reference::validate_futures_links(commit, &mut resource, &mut bond_version)?;
    crate::level_pricing::validate_level_pricing_links(
        commit,
        &mut resource,
        &mut bond_current,
        &mut bond_version,
    )?;
    Ok(())
}

/// The bond `id` names as of `commit`: its record in the commit, else its current stored
/// record, if that was recorded by the commit's time.
pub(crate) fn bond_at_commit(
    commit: &crate::reference_repository::ReferenceCommit,
    id: &convex_core::ids::InstrumentId,
    bond_current: &mut impl FnMut(
        &convex_core::ids::InstrumentId,
    ) -> Result<Option<ReferenceRecord>, ReferenceError>,
) -> Result<Option<BondReferenceData>, ReferenceError> {
    let record = match commit.records.iter().find(|r| &r.instrument_id == id) {
        Some(record) => Some(record.clone()),
        None => bond_current(id)?,
    };
    Ok(record
        .filter(|r| r.recorded_at <= commit.recorded_at)
        .and_then(|r| r.bond))
}

/// Refuse a reference to a resource that neither `commit` nor the store holds. Version 1
/// establishes the never-reused identity.
pub(crate) fn ensure_master_exists(
    commit: &crate::reference_repository::ReferenceCommit,
    key: &MasterKey,
    resource: &mut impl FnMut(&MasterKey, Version) -> Result<MasterRecord, ReferenceError>,
) -> Result<(), ReferenceError> {
    if commit
        .master_records
        .iter()
        .any(|r| r.definition.key() == *key)
    {
        return Ok(());
    }
    resource(key, Version::FIRST).map(|_| ())
}

/// Refuse a pin that does not resolve to a rate index, with `reason`.
pub(crate) fn ensure_rate_index(
    pin: &ReferencePin,
    resource: &mut impl FnMut(&MasterKey, Version) -> Result<MasterRecord, ReferenceError>,
    reason: &'static str,
) -> Result<(), ReferenceError> {
    let index = resource(&MasterKey::RateIndex(pin.id.clone()), pin.version)?;
    if matches!(index.definition, MasterDefinition::RateIndex(_)) {
        Ok(())
    } else {
        Err(ReferenceError::InvalidInput(reason))
    }
}

fn validate_resource_pins(
    bond: &BondReferenceData,
    issuer: &MasterRecord,
    calendar: &MasterRecord,
    convention: &MasterRecord,
) -> Result<(), ReferenceError> {
    let terms = bond
        .contractual_terms
        .as_ref()
        .ok_or(ReferenceError::InvalidInput("missing contractual terms"))?;
    match (
        &issuer.definition,
        &calendar.definition,
        &convention.definition,
    ) {
        (
            MasterDefinition::Entity(entity),
            MasterDefinition::Calendar(cal),
            MasterDefinition::Convention(conv),
        ) if entity.entity_id == terms.issuer.entity_id
            && issuer.version == terms.issuer.version
            && cal.calendar_id == terms.calendar_id
            && cal.coverage_from <= terms.dated_date
            && bond
                .schedule_end()
                .is_some_and(|end| cal.coverage_until.date() >= end)
            && conv.convention_id == terms.convention.id
            && convention.version == terms.convention.version
            && matches!(&conv.settings, ConventionSettings::Bond(settings) if *settings == terms.settings) =>
        {
            Ok(())
        }
        _ => Err(ReferenceError::InvalidInput(
            "pinned reference resources conflict with terms",
        )),
    }
}

/// Select a bond version known by cutoff and applicable at economic time.
/// Tombstones supersede all earlier versions from their recorded time onward.
pub fn select_bond_at(
    records: impl IntoIterator<Item = ReferenceRecord>,
    lookup: ReferenceLookup,
) -> Result<Option<ReferenceRecord>, ReferenceError> {
    let mut selected: Option<ReferenceRecord> = None;
    for (n, record) in records.into_iter().enumerate() {
        if n >= MAX_REFERENCE_VERSIONS {
            return Err(ReferenceError::CapacityExceeded);
        }
        if record.recorded_at > lookup.known_at {
            continue;
        }
        let applicable = record
            .bond
            .as_ref()
            .map(|b| {
                b.contractual_terms
                    .as_ref()
                    .map(|t| t.effective.contains(lookup.as_of))
                    .unwrap_or(lookup.as_of >= record.recorded_at)
            })
            .unwrap_or(lookup.as_of >= record.recorded_at);
        if applicable
            && selected
                .as_ref()
                .is_none_or(|old| record.version > old.version)
        {
            selected = Some(record);
        }
    }
    Ok(selected.filter(|r| r.bond.is_some()))
}

/// Select resource history: the newest version known at the cutoff that its kind's
/// [`VersionSelection`] admits, if that version's interval holds `as_of`.
pub fn select_master_at(
    records: impl IntoIterator<Item = MasterRecord>,
    lookup: ReferenceLookup,
) -> Result<Option<MasterRecord>, ReferenceError> {
    let mut selected: Option<MasterRecord> = None;
    for (n, record) in records.into_iter().enumerate() {
        if n >= MAX_REFERENCE_VERSIONS {
            return Err(ReferenceError::CapacityExceeded);
        }
        if record.is_selectable_at(lookup)
            && selected
                .as_ref()
                .is_none_or(|old| record.version > old.version)
        {
            selected = Some(record);
        }
    }
    Ok(selected.filter(|r| r.definition.effective().contains(lookup.as_of)))
}

/// Resolve mapping history from one read snapshot, refusing every multiple assertion match.
pub fn select_mapping_at(
    records: impl IntoIterator<Item = MasterRecord>,
    identifier: &ExternalIdentifier,
    lookup: ReferenceLookup,
) -> Result<Option<MasterRecord>, ReferenceError> {
    identifier.validate()?;
    let mut latest: BTreeMap<MasterKey, MasterRecord> = BTreeMap::new();
    for (n, record) in records.into_iter().enumerate() {
        if n >= MAX_REFERENCE_VERSIONS {
            return Err(ReferenceError::CapacityExceeded);
        }
        if record.recorded_at > lookup.known_at
            || !matches!(record.definition, MasterDefinition::Identifier(_))
        {
            continue;
        }
        let key = record.definition.key();
        if latest.get(&key).is_none_or(|r| record.version > r.version) {
            latest.insert(key, record);
        }
        if latest.len() > crate::reference_repository::MAX_REFERENCE_RECORDS {
            return Err(ReferenceError::CapacityExceeded);
        }
    }
    let mut found = None;
    for record in latest.into_values() {
        if let MasterDefinition::Identifier(mapping) = &record.definition {
            if mapping.identifier == *identifier
                && mapping.effective.contains(lookup.as_of)
                && mapping.target.is_some()
            {
                if found.is_some() {
                    return Err(ReferenceError::AmbiguousIdentifier);
                }
                found = Some(record);
            }
        }
    }
    Ok(found)
}

pub(crate) fn bounded_text(value: &str, limit: usize) -> Result<(), ReferenceError> {
    if value.trim().is_empty() || value.len() > limit || value.chars().any(char::is_control) {
        return Err(ReferenceError::InvalidInput(
            "invalid or oversized reference text",
        ));
    }
    Ok(())
}
