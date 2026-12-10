//! Floating rate notes through `convex::library::execute`: the frozen-projection discount
//! margin at a clean price, or the price at a discount margin. Each coupon mechanic comes
//! from the bond's explicit
//! terms, then its rate index's declared conventions, then the bond's own fields; a value
//! none of them supplies is refused with the field's name. Nothing is defaulted in code.
#![forbid(unsafe_code)]
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use crate::calendars::{ResolvedCalendar, ResolvedCalendars};
use crate::level_pricing::{check_level, LevelError};
use crate::optional_valuation::{failure, library_failure, to_f64, Failure};
use crate::ports::{
    fixing::FixingKey,
    level_pricing::PricingMethod,
    reference_data::{BondReferenceData, BondType},
    reference_master::{
        BondContractTerms, MasterDefinition, MasterRecord, RateIndexKind, ResolvedBondReference,
    },
    reference_repository::ReferenceRecord,
    snapshot::SnapshotFixing,
};
use crate::pricing_router::PricingRouter;
use convex::library::{
    execute, BondCalendarPins, BondInput, BondMethod, BondOperation, BondReferenceRole,
    CalendarInput, LibraryInputs, LibraryOperation, LibraryRequest, LIBRARY_SCHEMA_VERSION,
};
use convex_analytics::quote_risk::{
    QuoteRiskDefinition, QuoteRiskKey, QuoteRiskSettings, QuoteRiskUnit, RiskCoordinate,
    RiskPosition, RiskQuantityUnit, RiskResponse, RiskTolerance,
};
use convex_analytics::workflow::{BondInverseSettings, BondPriceTarget};
use convex_bonds::contracts::{
    BondCalendars, BondContract, BondContractError, BondCoupon, BondProfiles,
    BondProjectionContext, BondTerms, OvernightRateTerms, TermRateTerms,
};
use convex_bonds::types::CalendarId;
use convex_core::{
    calendars::checked::add_business_days,
    cashflows::{CashflowError, DateOffset, OvernightConvention, PaymentDateEntitlement},
    contracts::{
        BusinessDate, CurveId, ErrorCode, ExactDecimal, FactorDefinition, FactorFamily,
        FactorTarget, FactorTenor, IndexId, InstrumentId, ModelId, QuoteType, ReferenceDataId,
        RiskBasis, RiskFactorKey, SnapshotId, SourceId, UtcTimestamp, Version,
    },
    fixings::{
        FixingContext, FixingObservation, FixingRequirement, FixingStatus, UnpublishedFixingPolicy,
    },
    Date,
};
use convex_curves::contracts::{CurveKey, CurveRecipe, QuoteUnit};
use rust_decimal::Decimal;
use serde_json::Value;
use std::sync::Arc;

/// Quantitative model for floating rate notes: the library's frozen-projection DM inverse.
pub const FLOATING_SNAPSHOT_MODEL: &str = "convex-floating-dm-v1";
/// Measures a floating rate note publishes, each from the solved discount margin: its
/// prices, the margin, the margin's risk, and its rate risk.
pub const FLOATING_MEASURES: [&str; 8] = [
    "clean_price_mid",
    "dirty_price_mid",
    "accrued_interest",
    "discount_margin_mid",
    "cs01_mid",
    "spread_duration_mid",
    "dv01_mid",
    "effective_duration_mid",
];

// The repository's qualified floating DM inverse controls
// (`tests/fixtures/library/floating-workout-qualified.json`).
const DM_SOLVE: BondInverseSettings = BondInverseSettings {
    lower: -0.5,
    upper: 0.5,
    price_tolerance: 1e-9,
    parameter_tolerance: 1e-13,
    max_iterations: 128,
};
/// Holiday tables cover the bond's life plus this margin on each side, enough for 30
/// business days of lookback, fixing offset or payment lag.
const CALENDAR_MARGIN_DAYS: i64 = 92;

/// A floating rate note's native terms, with the calendars and publication rule they use.
#[cfg_attr(test, derive(Clone))]
pub(crate) struct FloatingNote {
    instrument_id: InstrumentId,
    terms: BondTerms,
    pins: BondCalendarPins,
    payment: CalendarInput,
    index: CalendarInput,
    index_id: IndexId,
    fixing_source: SourceId,
    publication_lag: i32,
    publication_seconds: u32,
}

/// What a floating rate note is valued from.
#[derive(Debug, Clone, Copy)]
pub(crate) enum FloatingQuote {
    /// A clean price per 100 face.
    CleanPrice(Decimal),
    /// A discount margin, in basis points.
    DiscountMarginBps(Decimal),
}

impl FloatingQuote {
    /// `level` as `method` quotes a floating rate note: a clean price, or a discount
    /// margin within the range a rule's margin takes.
    pub(crate) fn quoted_by(method: &PricingMethod, level: Decimal) -> Result<Self, LevelError> {
        match method {
            PricingMethod::Price {} => Ok(Self::CleanPrice(level)),
            PricingMethod::DiscountMargin {} => {
                check_level(method, level)?;
                Ok(Self::DiscountMarginBps(level))
            }
            PricingMethod::Yield {}
            | PricingMethod::ZSpread {}
            | PricingMethod::AssetSwapPar {}
            | PricingMethod::BenchmarkSpread { .. }
            | PricingMethod::Oas {} => Err(LevelError::Refused(format!(
                "a floating rate note is valued from a price or a discount margin, not a {}",
                method.name()
            ))),
        }
    }
}

/// A risk of a floating rate note, which the library computes at its margin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FloatingRisk {
    /// The margin's CS01, for `cs01_mid` and `spread_duration_mid`.
    Margin,
    /// The rate DV01, for `dv01_mid` and `effective_duration_mid`.
    Rate,
}

impl FloatingRisk {
    /// The risk `measure` reads, if any.
    fn of(measure: &str) -> Option<Self> {
        match measure {
            "cs01_mid" | "spread_duration_mid" => Some(Self::Margin),
            "dv01_mid" | "effective_duration_mid" => Some(Self::Rate),
            _ => None,
        }
    }
}

/// The risks `measures` ask of a floating rate note, each once, the margin's first.
pub(crate) fn requested_risks<'a>(
    measures: impl IntoIterator<Item = &'a str>,
) -> Vec<FloatingRisk> {
    let asked: Vec<_> = measures.into_iter().filter_map(FloatingRisk::of).collect();
    [FloatingRisk::Margin, FloatingRisk::Rate]
        .into_iter()
        .filter(|risk| asked.contains(risk))
        .collect()
}

/// One floating rate note valued at its quote.
pub(crate) struct FloatingValuation {
    /// Clean price per 100 face: the quoted price, or the model's at the quoted margin.
    pub clean: Decimal,
    /// Model dirty price per 100 face at the margin.
    pub dirty: f64,
    /// Model accrued per 100 face, from the known and forecast fixings.
    pub accrued: f64,
    /// Unrounded basis points over the frozen projection, discounted on the collateral curve.
    pub discount_margin_bps: f64,
    /// Loss per 100 face for a basis point up in the margin, holding the frozen projection:
    /// the margin is to a floater what a Z-spread is to a fixed bond. Why there is none:
    /// the library refused it, or it was not asked for.
    pub margin_cs01: Result<f64, Failure>,
    /// Loss per 100 face for a basis point up in the note's discount and projection
    /// continuous zeros together, at the unchanged margin, with every rate not yet
    /// published, other than a carried one, projected again. Why there is none: the
    /// library refused it, or it was not asked for.
    pub rate_dv01: Result<f64, Failure>,
    /// Whether an observation awaiting publication was valued on the fixing a
    /// [`FixingCarry`] carries.
    pub is_fixing_carried: bool,
}

/// The fixing a note carries for its observations awaiting publication whose rates start
/// before its projection curve does. The library forecasts an unpublished observation from
/// that curve, which refuses a date before its start, so each one is valued on the index's
/// latest fixing due instead, as ISDA values a SOFR not yet published on the last one that
/// was, until its own falls due.
pub(crate) struct FixingCarry {
    /// The index's latest fixing due by the cutoff.
    carried: FixingKey,
    /// When the index's next observation falls due: the latest due moves to it then,
    /// whether it is held early or awaited, and whether it is the note's or not.
    carried_until: UtcTimestamp,
    /// The observations awaiting publication it may stand in for.
    awaiting: Vec<FixingRequirement>,
}

impl FixingCarry {
    /// The observations it stands in for: those `fixings` hold no final fixing of, as the
    /// library values only final ones.
    fn stands_in_for<'a>(
        &'a self,
        fixings: &'a [SnapshotFixing],
    ) -> impl Iterator<Item = &'a FixingRequirement> + 'a {
        self.awaiting.iter().filter(move |awaited| {
            !fixings.iter().any(|f| {
                f.key.index_id == self.carried.index_id
                    && f.key.source == self.carried.source
                    && f.key.observation_date.date() == awaited.observation_date
                    && f.fixing.as_ref().is_some_and(|f| !f.is_preliminary)
            })
        })
    }

    /// When the carry over `fixings` ends, while it stands in for an observation: when the
    /// index's observation after the one carried falls due.
    pub(crate) fn ends_at(&self, fixings: &[SnapshotFixing]) -> Option<UtcTimestamp> {
        self.carried_fixing(fixings)?;
        Some(self.carried_until)
    }

    /// The carried fixing, while it stands in for a date over `fixings`.
    pub(crate) fn carried_fixing(&self, fixings: &[SnapshotFixing]) -> Option<&FixingKey> {
        self.stands_in_for(fixings)
            .next()
            .is_some()
            .then_some(&self.carried)
    }

    /// The carried fixing a snapshot holding `fixings` must pin too: it stands in for a
    /// date there, and is not among them.
    pub(crate) fn carried_to_pin(&self, fixings: &[SnapshotFixing]) -> Option<&FixingKey> {
        self.carried_fixing(fixings)
            .filter(|carried| !fixings.iter().any(|f| &f.key == *carried))
    }
}

/// A floating rate note's observations by one valuation date of the coupons a holder
/// settling on one date is owed, with their expected publications: what its snapshots on
/// that date pin and read its fixings by. A Live frame's snapshots share the date and the
/// note's reference, and a runtime its settlement.
#[cfg_attr(test, derive(Clone))]
pub(crate) struct NoteFixings {
    note: FloatingNote,
    as_of: Date,
    /// Its requirements observed by the valuation date; later ones are forecast.
    requirements: Vec<FixingRequirement>,
}

impl NoteFixings {
    pub(crate) fn new(note: FloatingNote, as_of: Date, settlement: Date) -> Result<Self, Failure> {
        let mut requirements = note.requirements(settlement)?;
        requirements.retain(|r| r.observation_date <= as_of);
        Ok(Self {
            note,
            as_of,
            requirements,
        })
    }

    /// The fixings a snapshot at `known_at` must hold: observed by the valuation date and
    /// due for publication by `known_at`. Later observations are forecast from the
    /// projection, or carried ([`Self::carry`]).
    pub(crate) fn due_fixings(&self, known_at: UtcTimestamp) -> Result<Vec<FixingKey>, Failure> {
        self.requirements
            .iter()
            .filter(|r| r.expected_publication <= known_at)
            .map(|r| self.note.fixing_key(r.observation_date))
            .collect()
    }

    /// The carry of a snapshot at `known_at` over a projection curve starting on
    /// `projection_start`, if any. Valuation carries the same fixing, the index's latest
    /// due by the cutoff, from whichever date awaiting publication it starts.
    pub(crate) fn carry(
        &self,
        known_at: UtcTimestamp,
        projection_start: Option<Date>,
    ) -> Result<Option<FixingCarry>, Failure> {
        self.note
            .carry(&self.requirements, self.as_of, known_at, projection_start)
    }

    /// The fixings a valuation on a snapshot at `known_at` holding `fixings` reads, with
    /// `carry` its carry over them ([`Self::carry`]): the index's on each date observed by
    /// the valuation date that is due by `known_at` or held before it is, and the one it
    /// carries while that stands in for a date. Another note's fixings on the same index
    /// are not read. A snapshot assembled for the valuation holds every one, so one it does
    /// not hold is missing.
    pub(crate) fn read_fixings(
        &self,
        known_at: UtcTimestamp,
        carry: Option<&FixingCarry>,
        fixings: &[SnapshotFixing],
    ) -> Vec<FixingKey> {
        let is_held = |key: &FixingKey| fixings.iter().any(|f| &f.key == key);
        self.requirements
            .iter()
            .filter_map(|r| {
                let key = self.note.fixing_key(r.observation_date).ok()?;
                (r.expected_publication <= known_at || is_held(&key)).then_some(key)
            })
            .chain(
                carry
                    .and_then(|carry| carry.carried_fixing(fixings))
                    .cloned(),
            )
            .collect()
    }
}

impl FloatingNote {
    /// Build the note from its pinned reference: the bullet schedule with an overnight or
    /// term coupon, the bond calendar for payments and the index calendar for fixings, each
    /// resolved through `calendars`.
    pub(crate) fn new(
        reference: &ResolvedBondReference,
        calendars: &ResolvedCalendars,
    ) -> Result<Self, Failure> {
        let invalid = |reason: &str| failure(ErrorCode::InvalidInput, reason);
        let resolved = reference
            .floating
            .as_ref()
            .ok_or_else(|| invalid("missing pinned rate index"))?;
        let read = reference
            .calendar_records()
            .map(|record| calendars.of(record).map_err(invalid))
            .collect::<Result<Vec<_>, _>>()?;
        Self::on_calendars(&reference.record, &resolved.index, |calendar_id| {
            read.iter()
                .find(|calendar| &calendar.pin().id == calendar_id)
                .map(Arc::as_ref)
        })
    }

    /// Build the note from one instrument version and its pinned rate `index`, on the
    /// calendars `calendar` gives by id: the bond's for payments and the index's for
    /// fixings.
    pub(crate) fn on_calendars<'c>(
        record: &ReferenceRecord,
        index: &MasterRecord,
        calendar: impl Fn(&ReferenceDataId) -> Option<&'c ResolvedCalendar>,
    ) -> Result<Self, Failure> {
        let unsupported = |reason: String| failure(ErrorCode::UnsupportedConvention, reason);
        let invalid = |reason: String| failure(ErrorCode::InvalidInput, reason);
        let bond = record
            .bond
            .as_ref()
            .ok_or_else(|| invalid("tombstone reference".into()))?;
        let terms = bond.contractual_terms.as_ref().ok_or_else(|| {
            unsupported("floating rate note needs complete contractual terms".into())
        })?;
        let mechanics = terms.floating_mechanics.as_ref().ok_or_else(|| {
            unsupported("floating rate note needs floating mechanics pinning its rate index".into())
        })?;
        let floating = bond
            .floating_terms
            .as_ref()
            .filter(|_| bond.bond_type == BondType::FloatingRate)
            .ok_or_else(|| unsupported("only floating rate notes have floating coupons".into()))?;
        if floating.cap.is_some() || floating.floor.is_some() {
            return Err(unsupported(
                "floating caps and floors need an option model".into(),
            ));
        }
        let MasterDefinition::RateIndex(index) = &index.definition else {
            return Err(invalid("wrong rate index resources".into()));
        };
        let read = |calendar_id| {
            calendar(calendar_id)
                .ok_or_else(|| invalid(format!("no version of calendar {calendar_id} is read")))
        };
        let bond_calendar = read(&terms.calendar_id)?;
        let index_calendar = read(&index.calendar_id)?;
        let own = &mechanics.overrides;
        let declared = &index.conventions;
        let mut native = native_terms(bond, terms, floating.spread, bond_calendar, index_calendar)?;
        native.coupon = match index.kind {
            RateIndexKind::Overnight => {
                let convention = OvernightConvention {
                    lookback_business_days: required(
                        own.lookback_business_days
                            .or(declared.lookback_business_days),
                        "lookback",
                    )?,
                    observation_shift: required(
                        own.observation_shift.or(declared.observation_shift),
                        "observation shift",
                    )?,
                    lockout_business_days: required(
                        own.lockout_business_days.or(declared.lockout_business_days),
                        "lockout",
                    )?,
                };
                if convention.observation_shift {
                    return Err(unsupported(
                        "observation-shifted accrual needs an explicit accrual cutoff the reference terms do not carry".into(),
                    ));
                }
                BondCoupon::Overnight(OvernightRateTerms {
                    index_id: index.index_id.clone(),
                    convention,
                })
            }
            RateIndexKind::Term => {
                if floating.reset_frequency != bond.frequency {
                    return Err(unsupported(
                        "term resets that differ from the coupon frequency need their own schedule"
                            .into(),
                    ));
                }
                let fixing_offset = required(
                    own.fixing_offset_business_days
                        .or(declared.fixing_offset_business_days),
                    "fixing offset",
                )?;
                // The index's quotation basis, else the bond's own accrual basis.
                let projection_day_count = own
                    .projection_day_count
                    .or(declared.projection_day_count)
                    .unwrap_or(terms.settings.day_count);
                // Resets follow the coupon periods, adjusted like the bond's payments.
                BondCoupon::Term(TermRateTerms {
                    index_id: index.index_id.clone(),
                    resets: native.schedule.clone(),
                    reset_adjustment: terms.settings.business_day_convention,
                    fixing_offset: DateOffset::BusinessDays(fixing_offset),
                    projection_day_count,
                })
            }
        };
        let (payment, index_table) = holiday_tables(
            terms,
            native.schedule.end_date,
            bond_calendar,
            index_calendar,
        )?;
        Ok(Self {
            instrument_id: InstrumentId::new(record.instrument_id.as_str())
                .map_err(|error| invalid(error.to_string()))?,
            pins: BondCalendarPins {
                payment: payment.pin.clone(),
                reset: index_table.pin.clone(),
                observation: index_table.pin.clone(),
                exercise: payment.pin.clone(),
            },
            terms: native,
            payment,
            index: index_table,
            index_id: index.index_id.clone(),
            fixing_source: index.fixing_source.clone(),
            publication_lag: index.publication_lag_business_days as i32,
            publication_seconds: index.publication_utc_seconds,
        })
    }

    /// The administrator's expected publication of one observation: the rate index's
    /// business-day lag on its calendar, at its UTC time of day.
    fn publication(&self, index: &IndexId, date: Date) -> Result<UtcTimestamp, CashflowError> {
        let error = |reason: &str| CashflowError::InvalidTerms {
            field: "publication",
            reason: reason.into(),
        };
        if index != &self.index_id {
            return Err(error("observation of another index"));
        }
        expected_publication(
            &self.index,
            date,
            self.publication_lag,
            self.publication_seconds,
        )
    }

    /// The note's contract, built with its own calendars.
    fn contract(&self) -> Result<BondContract, BondContractError> {
        self.terms.clone().build_with_calendars(&BondCalendars {
            payment: &self.payment,
            reset: &self.index,
            observation: &self.index,
            exercise: &self.payment,
        })
    }

    /// The cash per 100 face a holder settling at `from` is owed and one settling at `to`
    /// is not, from the note's own contract and calendars; `Unsupported` when a coupon
    /// falls between the two dates, since a floating coupon needs its fixings.
    pub(crate) fn entitled_cash(&self, from: Date, to: Date) -> Result<Decimal, BondContractError> {
        self.contract()?.entitled_cash(from, to)
    }

    /// Every unpaid fixing at `settlement`, each with its expected publication.
    pub(crate) fn requirements(&self, settlement: Date) -> Result<Vec<FixingRequirement>, Failure> {
        let invalid = |e: String| failure(ErrorCode::InvalidInput, e);
        self.contract()
            .map_err(|e| invalid(e.to_string()))?
            .fixing_requirements(
                settlement,
                PaymentDateEntitlement::Exclude,
                |index, date| self.publication(index, date),
            )
            .map_err(|e| invalid(e.to_string()))
    }

    /// The carry `requirements` need, valued on `valuation_date` at `known_at` over a
    /// projection curve starting on `projection_start`, if any: for each requirement
    /// observed by the valuation date and the cutoff's UTC date, due after the cutoff,
    /// whose rate starts before the curve. A term coupon's rate starts at its reset, which
    /// its fixing date may follow; an overnight rate on its observation date.
    fn carry(
        &self,
        requirements: &[FixingRequirement],
        valuation_date: Date,
        known_at: UtcTimestamp,
        projection_start: Option<Date>,
    ) -> Result<Option<FixingCarry>, Failure> {
        let Some(projection_start) = projection_start else {
            return Ok(None);
        };
        let invalid = |e: String| failure(ErrorCode::InvalidInput, e);
        // A stand-in is published at the cutoff, so it is never observed after its date.
        let observed_by = valuation_date.min(Date::from(known_at.datetime().date_naive()));
        let unpublished = requirements
            .iter()
            .filter(|r| r.observation_date <= observed_by && r.expected_publication > known_at)
            .cloned();
        let awaiting: Vec<FixingRequirement> = match self.terms.coupon {
            BondCoupon::Term(_) => {
                let unpublished: Vec<FixingRequirement> = unpublished.collect();
                if unpublished.is_empty() {
                    return Ok(None);
                }
                let contract = self.contract().map_err(|e| invalid(e.to_string()))?;
                let rate_start = |date: Date| {
                    contract
                        .term_reset_slices()
                        .find(|(_, _, _, request)| request.observation_date == date)
                        .map_or(date, |(_, _, _, request)| request.rate_start)
                };
                unpublished
                    .into_iter()
                    .filter(|r| rate_start(r.observation_date) < projection_start)
                    .collect()
            }
            _ => unpublished
                .filter(|r| r.observation_date < projection_start)
                .collect(),
        };
        let Some(earliest) = awaiting.iter().map(|r| r.observation_date).min() else {
            return Ok(None);
        };
        let carried = self.latest_due_before(earliest, known_at)?;
        let next =
            add_business_days(carried, 1, &self.index).map_err(|e| invalid(e.to_string()))?;
        Ok(Some(FixingCarry {
            carried: self.fixing_key(carried)?,
            carried_until: self
                .publication(&self.index_id, next)
                .map_err(|e| invalid(e.to_string()))?,
            awaiting,
        }))
    }

    /// The index's latest observation before `date` due for publication by `known_at`,
    /// where `date` is observed by the cutoff's UTC date: an observation its publication
    /// lag and one more business days before `date` is due the business day before it, so
    /// the walk back ends by then.
    fn latest_due_before(&self, date: Date, known_at: UtcTimestamp) -> Result<Date, Failure> {
        let invalid = |e: String| failure(ErrorCode::InvalidInput, e);
        let mut observation = date;
        for _ in 0..=self.publication_lag {
            observation = add_business_days(observation, -1, &self.index)
                .map_err(|e| invalid(e.to_string()))?;
            let published = self
                .publication(&self.index_id, observation)
                .map_err(|e| invalid(e.to_string()))?;
            if published <= known_at {
                return Ok(observation);
            }
        }
        Err(invalid(
            "no fixing of the index is due by the cutoff".into(),
        ))
    }

    /// The library's fixing for each date `carry` stands in for over `fixings`: the carried
    /// fixing's rate, published and known at `known_at`. The library values a fixing it is
    /// given as published, so it values those dates on the carried rate rather than
    /// forecasting them. The carried fixing missing, or preliminary, fails the note, as a
    /// due fixing missing does.
    fn stand_ins(
        carry: &FixingCarry,
        fixings: &[SnapshotFixing],
        known_at: UtcTimestamp,
    ) -> Result<Vec<FixingObservation>, Failure> {
        let mut dates = carry.stands_in_for(fixings).peekable();
        if dates.peek().is_none() {
            return Ok(Vec::new());
        }
        let carried = fixings
            .iter()
            .find(|f| f.key == carry.carried)
            .and_then(|f| f.fixing.as_ref())
            .filter(|f| !f.is_preliminary)
            .map(crate::core_workflow::fixing_observation)
            .ok_or_else(|| {
                failure(
                    ErrorCode::MissingMarketData,
                    format!(
                        "the index's final fixing of {}, carried for an observation awaiting \
                         publication before the projection curve starts, is unavailable",
                        carry.carried.observation_date.date()
                    ),
                )
            })?;
        Ok(dates
            .map(|awaited| FixingObservation {
                observation_date: awaited.observation_date,
                published_at: known_at,
                known_at,
                ..carried.clone()
            })
            .collect())
    }

    /// The index's fixing observed on `date`, from its fixing source.
    fn fixing_key(&self, date: Date) -> Result<FixingKey, Failure> {
        Ok(FixingKey {
            index_id: self.index_id.clone(),
            observation_date: BusinessDate::try_from(date)
                .map_err(|_| failure(ErrorCode::InvalidInput, "invalid observation date"))?,
            source: self.fixing_source.clone(),
        })
    }

    /// The index identity a projection curve must carry for this note.
    pub(crate) fn index_id(&self) -> &IndexId {
        &self.index_id
    }
}

/// A mechanic from the bond's terms or its index's declarations, else refused by name.
fn required<T>(value: Option<T>, field: &str) -> Result<T, Failure> {
    value.ok_or_else(|| {
        failure(
            ErrorCode::UnsupportedConvention,
            format!(
                "floating {field} is neither in the bond's terms nor declared by its rate index"
            ),
        )
    })
}

/// The bullet's own schedule and dates on `bond_calendar`, with a constant spread over
/// gearing 1 on the face notional, the contractual payment lag and the index calendar. The
/// caller sets the coupon.
fn native_terms(
    bond: &BondReferenceData,
    terms: &BondContractTerms,
    spread_bps: Decimal,
    bond_calendar: &ResolvedCalendar,
    index_calendar: &ResolvedCalendar,
) -> Result<BondTerms, Failure> {
    let invalid = |reason: String| failure(ErrorCode::InvalidInput, reason);
    let mut fixed = bond.clone();
    fixed.coupon_rate = Some(Decimal::ZERO);
    let mut native = PricingRouter { bump_bps: 1.0 }
        .to_fixed_rate_bond(&fixed, bond_calendar)
        .map_err(|e| invalid(e.to_string()))?
        .contract_terms()
        .map_err(|e| invalid(e.to_string()))?;
    let period = native
        .profiles
        .coupon
        .first()
        .ok_or_else(|| invalid("empty coupon schedule".into()))?;
    let (start, end) = (period.start, period.end);
    let spread = spread_bps
        .checked_div(Decimal::from(10_000))
        .ok_or_else(|| invalid("unrepresentable floating spread".into()))?;
    native.profiles = BondProfiles::constant(
        start,
        end,
        Decimal::ZERO,
        spread,
        Decimal::ONE,
        bond.face_value,
    );
    native.dates.payment_delay = DateOffset::BusinessDays(terms.payment_lag as i32);
    let index = CalendarId::new(index_calendar.pin().id.as_str());
    native.calendars.reset = index.clone();
    native.calendars.observation = index;
    Ok(native)
}

/// Holiday tables for the bond's and the index's calendars over the bond's life.
fn holiday_tables(
    terms: &BondContractTerms,
    maturity: Date,
    bond: &ResolvedCalendar,
    index: &ResolvedCalendar,
) -> Result<(CalendarInput, CalendarInput), Failure> {
    let start = terms.dated_date.date().add_days(-CALENDAR_MARGIN_DAYS);
    let end = maturity.add_days(CALENDAR_MARGIN_DAYS);
    let table = |calendar: &ResolvedCalendar| {
        calendar
            .holiday_table(start, end)
            .map_err(|reason| failure(ErrorCode::UnsupportedConvention, reason))
    };
    let payment = table(bond)?;
    // A note whose index reads its own calendar takes the one table for both.
    let index = if index.pin() == bond.pin() {
        payment.clone()
    } else {
        table(index)?
    };
    Ok((payment, index))
}

/// Value one floating rate note at `quote`: from a clean price, the discount margin over
/// `projection`, discounted on the collateral curve `discount`, that reprices it; from a
/// discount margin, the price at that margin over the same curves. Each risk `requested`
/// is the library's quote risk at the margin, in `snapshot_id`, all in one request with
/// the price at a quoted margin, or in one more after a price's margin is solved. A risk
/// refused there fails its own measures alone: each risk is asked alone ([`risks_at`]),
/// and the price on its own when none of them prices the note.
#[allow(clippy::too_many_arguments)]
pub(crate) fn value_floating(
    snapshot_id: &SnapshotId,
    note: &FloatingNote,
    recipes: &[CurveRecipe],
    discount: &CurveKey,
    projection: &CurveKey,
    settlement: Date,
    valuation_date: Date,
    known_at: UtcTimestamp,
    fixings: &[SnapshotFixing],
    quote: FloatingQuote,
    requested: &[FloatingRisk],
) -> Result<FloatingValuation, Failure> {
    let invalid = |reason: &str| failure(ErrorCode::InvalidInput, reason);
    let at_margin = |decimal_spread| BondMethod::DiscountSpread {
        curve: discount.clone(),
        role: BondReferenceRole::Collateral {},
        decimal_spread,
    };
    let requirements = note.requirements(settlement)?;
    let mut observations: Vec<FixingObservation> = fixings
        .iter()
        .filter_map(|selected| selected.fixing.as_ref())
        .filter(|f| f.key.index_id == note.index_id && f.key.source == note.fixing_source)
        .map(crate::core_workflow::fixing_observation)
        // The library values only final fixings, and a preliminary one could compete with
        // a stand-in.
        .filter(|f| f.status == FixingStatus::Final)
        .collect();
    let projection_start = recipes
        .iter()
        .find(|recipe| &recipe.key == projection)
        .map(|recipe| recipe.reference_date);
    let stand_ins = match note.carry(&requirements, valuation_date, known_at, projection_start)? {
        Some(carry) => FloatingNote::stand_ins(&carry, fixings, known_at)?,
        None => Vec::new(),
    };
    let is_fixing_carried = !stand_ins.is_empty();
    observations.extend(stand_ins);
    let mut calendars = vec![note.payment.clone()];
    if note.index.pin != note.payment.pin {
        calendars.push(note.index.clone());
    }
    let mut request = LibraryRequest {
        schema_version: LIBRARY_SCHEMA_VERSION,
        inputs: LibraryInputs {
            calendars,
            helper_calendars: vec![],
            curves: recipes.to_vec(),
            calibration: None,
            fixings: observations,
            publications: requirements,
        },
        operation: LibraryOperation::Bond {
            bond: Box::new(BondInput {
                terms: note.terms.clone(),
                calendars: note.pins.clone(),
            }),
            context: BondProjectionContext {
                settlement,
                on_payment: PaymentDateEntitlement::Exclude,
                fixing: FixingContext {
                    valuation_date,
                    known_at,
                    unpublished: UnpublishedFixingPolicy::Forecast,
                    final_only: true,
                },
                overnight_accrual_cutoffs: vec![],
            },
            projection: Some(projection.clone()),
            // At the quote: the margin solved from a clean price, or the price at a margin.
            action: match quote {
                FloatingQuote::CleanPrice(clean) => BondOperation::SpreadInverse {
                    target: BondPriceTarget::Clean(to_f64(clean, "clean price")?),
                    curve: discount.clone(),
                    role: BondReferenceRole::Collateral {},
                    settings: DM_SOLVE,
                },
                FloatingQuote::DiscountMarginBps(margin) => BondOperation::Price {
                    method: at_margin(to_f64(margin, "discount margin")? * 1e-4),
                },
            },
        },
    };
    // Each risk's key; one that cannot be built fails that risk alone.
    let mut margin_cs01 = Err(invalid("no measure asks for the margin's risk"));
    let mut rate_dv01 = Err(invalid("no measure asks for the note's rate risk"));
    let (mut risks, mut keys) = (Vec::new(), Vec::new());
    for &risk in requested {
        let key = match risk {
            FloatingRisk::Margin => margin_key(note),
            FloatingRisk::Rate => rate_key(note.terms.currency, discount, projection),
        };
        match (key, risk) {
            (Ok(key), _) => {
                risks.push(risk);
                keys.push(key);
            }
            (Err(refused), FloatingRisk::Margin) => margin_cs01 = Err(refused),
            (Err(refused), FloatingRisk::Rate) => rate_dv01 = Err(refused),
        }
    }
    let (clean, dirty, accrued, discount_margin_bps, losses) = match quote {
        FloatingQuote::CleanPrice(clean) => {
            let solved = execute(&request).map_err(library_failure)?;
            let margin = number(&solved, "/data/decimal_parameter")?;
            let (_, losses) = risks_at(
                &mut request,
                |keys| price_with_quote_risk(note, snapshot_id, at_margin(margin), keys),
                &keys,
            );
            (
                clean,
                number(&solved, "/data/valuation/dirty_per100")?,
                number(&solved, "/data/valuation/accrued_per100")?,
                margin * 1e4,
                losses,
            )
        }
        FloatingQuote::DiscountMarginBps(margin) => {
            let margin_bps = to_f64(margin, "discount margin")?;
            let method = at_margin(margin_bps * 1e-4);
            let (priced, losses) = risks_at(
                &mut request,
                |keys| price_with_quote_risk(note, snapshot_id, method.clone(), keys),
                &keys,
            );
            let priced = match priced {
                Some(priced) => priced,
                None => run(&mut request, BondOperation::Price { method })?,
            };
            (
                Decimal::from_f64_retain(number(&priced, "/data/clean_per100")?)
                    .ok_or_else(|| invalid("the price at the margin is not finite"))?,
                number(&priced, "/data/dirty_per100")?,
                number(&priced, "/data/accrued_per100")?,
                margin_bps,
                losses,
            )
        }
    };
    for (risk, loss) in risks.into_iter().zip(losses) {
        match risk {
            FloatingRisk::Margin => margin_cs01 = loss,
            FloatingRisk::Rate => rate_dv01 = loss,
        }
    }
    Ok(FloatingValuation {
        clean,
        dirty,
        accrued,
        discount_margin_bps,
        margin_cs01,
        rate_dv01,
        is_fixing_carried,
    })
}

/// `request` with `action`, executed.
fn run(request: &mut LibraryRequest, action: BondOperation) -> Result<Value, Failure> {
    if let LibraryOperation::Bond { action: slot, .. } = &mut request.operation {
        *slot = action;
    }
    execute(request).map_err(library_failure)
}

/// The finite number at `pointer` in a library response.
fn number(response: &Value, pointer: &str) -> Result<f64, Failure> {
    response
        .pointer(pointer)
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite())
        .ok_or_else(|| failure(ErrorCode::InvalidInput, "incomplete library response"))
}

/// The loss per 100 face to each of `keys`, in order, with a response that priced the note
/// at the margin, if any: one request by `with_risks`. When the library refuses it, each
/// key is asked alone, except that the last key's refusal is the request's when every
/// other key prices alone.
fn risks_at(
    request: &mut LibraryRequest,
    with_risks: impl Fn(Vec<QuoteRiskKey>) -> Result<BondOperation, Failure>,
    keys: &[QuoteRiskKey],
) -> (Option<Value>, Vec<Result<f64, Failure>>) {
    // Minus each reported change: the loss for a basis point up.
    let loss = |response: &Value, index: usize| {
        number(response, &format!("/data/risks/{index}/value")).map(|value| -value)
    };
    let Some((last, others)) = keys.split_last() else {
        return (None, vec![]);
    };
    let mut ask =
        |keys: Vec<QuoteRiskKey>| with_risks(keys).and_then(|action| run(request, action));
    let refused = match ask(keys.to_vec()) {
        Ok(response) => {
            let losses = (0..keys.len()).map(|i| loss(&response, i)).collect();
            return (Some(response), losses);
        }
        Err(refused) => refused,
    };
    let mut priced = None;
    let mut alone = |key: &QuoteRiskKey| {
        let response = ask(vec![key.clone()]);
        let loss = response
            .as_ref()
            .map_err(Failure::clone)
            .and_then(|r| loss(r, 0));
        priced = priced.take().or(response.ok());
        loss
    };
    let mut losses: Vec<_> = others.iter().map(&mut alone).collect();
    let last_loss = if losses.iter().all(Result::is_ok) {
        Err(refused)
    } else {
        alone(last)
    };
    losses.push(last_loss);
    (priced, losses)
}

/// The price at `method`'s margin with the risk to each of `keys`, for 100 face of the
/// note's whole face: each a central 1bp difference checked against the half step.
fn price_with_quote_risk(
    note: &FloatingNote,
    snapshot_id: &SnapshotId,
    method: BondMethod,
    keys: Vec<QuoteRiskKey>,
) -> Result<BondOperation, Failure> {
    let first = Version::new(1).map_err(invalid_key)?;
    Ok(BondOperation::PriceWithQuoteRisk {
        method,
        keys,
        position: RiskPosition {
            quantity: ExactDecimal::new(Decimal::ONE_HUNDRED),
            reference_quantity: ExactDecimal::new(note.terms.face_value),
            quantity_unit: RiskQuantityUnit::Notional,
            currency: note.terms.currency,
        },
        snapshot_id: snapshot_id.clone(),
        settings: QuoteRiskSettings {
            bump: 1e-4,
            stability: RiskTolerance {
                absolute: 1e-6,
                relative: 1e-4,
            },
            policy_version: first,
        },
    })
}

/// The margin's key: a basis point in the note's own margin, as a raw credit-spread quote
/// with the curves frozen.
fn margin_key(note: &FloatingNote) -> Result<QuoteRiskKey, Failure> {
    note_key(
        FactorFamily::CreditSpread,
        FactorTarget::Instrument {
            instrument_id: note.instrument_id.clone(),
        },
        note.terms.currency,
        "spot",
        QuoteType::ZSpread,
        RiskBasis::RawQuote,
        note.instrument_id.as_str(),
    )
}

/// The rates' key: a basis point in the continuous zeros of the note's `discount` and
/// `projection` curves together.
fn rate_key(
    currency: convex_core::Currency,
    discount: &CurveKey,
    projection: &CurveKey,
) -> Result<QuoteRiskKey, Failure> {
    let curve_id = |key: &CurveKey| CurveId::new(key.id.as_str()).map_err(invalid_key);
    note_key(
        FactorFamily::InterestRate,
        FactorTarget::CurvePair {
            discount_curve_id: curve_id(discount)?,
            discount_curve_version: discount.version.clone(),
            projection_curve_id: curve_id(projection)?,
            projection_curve_version: projection.version.clone(),
        },
        currency,
        "parallel",
        QuoteType::JointZeroRate,
        RiskBasis::ZeroNode,
        "joint_zero",
    )
}

/// A key on the note's model per basis point of a decimal rate, curves frozen, whose raw
/// coordinate is `input_id`.
fn note_key(
    family: FactorFamily,
    target: FactorTarget,
    currency: convex_core::Currency,
    tenor: &str,
    quote_type: QuoteType,
    basis: RiskBasis,
    input_id: &str,
) -> Result<QuoteRiskKey, Failure> {
    let first = Version::new(1).map_err(invalid_key)?;
    let factor = RiskFactorKey::new(FactorDefinition {
        family,
        target,
        currency,
        tenor: FactorTenor::new(tenor).map_err(invalid_key)?,
        quote_type,
        basis,
        convention_version: first,
        model_version: ModelId::new(FLOATING_SNAPSHOT_MODEL).map_err(invalid_key)?,
    })
    .map_err(invalid_key)?;
    QuoteRiskKey::new(QuoteRiskDefinition {
        factor,
        coordinate: RiskCoordinate::Raw {
            input_id: input_id.to_owned(),
            version: first,
        },
        native_unit: QuoteUnit::DecimalRate,
        response: RiskResponse::FrozenCurves,
        unit: QuoteRiskUnit::CurrencyPerBp,
    })
    .map_err(invalid_key)
}

fn invalid_key(error: impl std::fmt::Display) -> Failure {
    failure(ErrorCode::InvalidInput, error.to_string())
}

// The ports suites' snapshot fixtures, as the worker's tests load them.
/// A rate index administrator's expected publication of one observation: `lag` business
/// days after `date` on the index's `calendar`, at `seconds` after midnight UTC.
pub(crate) fn expected_publication(
    calendar: &dyn convex_core::calendars::Calendar,
    date: Date,
    lag: i32,
    seconds: u32,
) -> Result<UtcTimestamp, CashflowError> {
    let error = |reason: &str| CashflowError::InvalidTerms {
        field: "publication",
        reason: reason.into(),
    };
    let day =
        add_business_days(date, lag, calendar).map_err(|e| CashflowError::Date(e.to_string()))?;
    let at = day
        .as_naive_date()
        .and_hms_opt(seconds / 3600, seconds / 60 % 60, seconds % 60)
        .ok_or_else(|| error("invalid publication time"))?
        .and_utc();
    UtcTimestamp::from_datetime(at).map_err(|_| error("publication outside the timestamp range"))
}

#[cfg(test)]
#[allow(
    clippy::duplicate_mod,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic
)]
#[path = "../../convex-ports/tests/support/snapshot_fixtures.rs"]
mod snapshot_fixture;

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
pub(crate) mod tests {
    use super::*;
    use crate::ports::{
        fixing::PublishedFixing,
        reference_data::FloatingRateTerms,
        reference_master::{
            FloatingConventions, FloatingMechanics, MasterRecord, RateIndexDefinition,
            ReferencePin, ResolvedFloating,
        },
        reference_repository::ReferenceRecord,
    };
    use convex_analytics::workflow::{
        solve_bond_spread, BondDiscountRole, PreparedBondCash, PublicationSchedule, SuppliedMarket,
    };
    use convex_core::{
        contracts::{DecimalRate, ExactDecimal, SchemaVersion, Version},
        fixings::FixingSeries,
        ids::FloatingRateIndex,
    };
    use convex_curves::contracts::{build_curve_set, CurveSet};
    use rust_decimal::prelude::ToPrimitive;
    use std::str::FromStr;

    const AS_OF: &str = "2026-10-02";
    const SETTLEMENT: &str = "2026-10-06";
    const KNOWN_AT: &str = "2026-10-02T15:00:00Z";

    fn record(definition: MasterDefinition) -> MasterRecord {
        MasterRecord {
            schema_version: SchemaVersion::V2,
            version: Version::new(1).unwrap(),
            recorded_at: UtcTimestamp::parse("2025-01-01T00:00:00Z").unwrap(),
            definition,
        }
    }
    /// Fictional quarterly SOFR note: 45 bp over the index, paying two business days late.
    pub(crate) fn frn() -> BondReferenceData {
        let mut bond: BondReferenceData = serde_json::from_str(include_str!(
            "../../convex-ports/tests/fixtures/reference_bond.json"
        ))
        .unwrap();
        bond.bond_type = BondType::FloatingRate;
        bond.coupon_rate = None;
        bond.frequency = 4;
        bond.day_count = "ACT/360".into();
        bond.floating_terms = Some(FloatingRateTerms {
            index: FloatingRateIndex::Sofr,
            spread: Decimal::from(45),
            reset_frequency: 4,
            cap: None,
            floor: None,
        });
        let terms = bond.contractual_terms.as_mut().unwrap();
        terms.settings.day_count = convex_core::daycounts::DayCountConvention::Act360;
        terms.payment_lag = 2;
        terms.floating_mechanics = Some(FloatingMechanics {
            index: ReferencePin {
                id: ReferenceDataId::new("usd-sofr").unwrap(),
                version: Version::new(1).unwrap(),
            },
            overrides: FloatingConventions::default(),
        });
        bond
    }
    /// Fictional administrator rule: published one index business day later, 13:00 UTC.
    pub(crate) fn index(conventions: FloatingConventions) -> RateIndexDefinition {
        let terms = frn().contractual_terms.unwrap();
        RateIndexDefinition {
            rate_index_id: ReferenceDataId::new("usd-sofr").unwrap(),
            index_id: IndexId::new("USD-SOFR").unwrap(),
            currency: convex_core::Currency::USD,
            kind: RateIndexKind::Overnight,
            fixing_source: SourceId::new("fixture-administrator").unwrap(),
            calendar_id: terms.calendar_id.clone(),
            publication_lag_business_days: 1,
            publication_utc_seconds: 13 * 3600,
            conventions,
            effective: terms.effective,
            provenance: terms.provenance,
        }
    }
    pub(crate) fn sofr() -> FloatingConventions {
        FloatingConventions {
            lookback_business_days: Some(2),
            observation_shift: Some(false),
            lockout_business_days: Some(0),
            ..FloatingConventions::default()
        }
    }
    pub(crate) fn reference(
        bond: BondReferenceData,
        index: RateIndexDefinition,
    ) -> ResolvedBondReference {
        let resources = crate::reference_terms::resources(&bond)
            .into_iter()
            .map(|change| record(change.definition))
            .collect::<Vec<_>>();
        ResolvedBondReference {
            record: ReferenceRecord {
                schema_version: SchemaVersion::V2,
                instrument_id: bond.instrument_id.clone(),
                version: Version::new(1).unwrap(),
                recorded_at: UtcTimestamp::parse("2025-01-01T00:00:00Z").unwrap(),
                bond: Some(bond),
            },
            issuer: resources[0].clone(),
            calendar: resources[1].clone(),
            convention: resources[2].clone(),
            floating: Some(ResolvedFloating {
                index: record(MasterDefinition::RateIndex(Box::new(index))),
                calendar: resources[1].clone(),
            }),
            pricing_rule: None,
        }
    }
    fn curve(id: &str, role: serde_json::Value, rate: f64) -> CurveRecipe {
        zero_curve(id, role, rate, "Continuous")
    }
    fn zero_curve(id: &str, role: serde_json::Value, rate: f64, compounding: &str) -> CurveRecipe {
        serde_json::from_value(serde_json::json!({
            "key":{"id":id,"version":"supplied.recipe.v1"},
            "reference_date":AS_OF, "currency":"USD", "time_basis":"Act365Fixed",
            "role":role, "representation":{"ZeroRates":{"compounding":compounding}},
            "interpolation":"Linear", "extrapolation":"Flat", "dependencies":[],
            "calibration":"Direct", "source":{"Nodes":[
                {"pillar":{"Tenor":0.0},"quote":{"unit":"DecimalRate","value":rate}},
                {"pillar":{"Tenor":50.0},"quote":{"unit":"DecimalRate","value":rate}}
            ]}
        }))
        .unwrap()
    }
    fn curves() -> Vec<CurveRecipe> {
        curves_moved(0.0)
    }
    /// The test curves with both continuous zeros moved by `shift`.
    fn curves_moved(shift: f64) -> Vec<CurveRecipe> {
        vec![
            curve(
                "USD-OIS",
                serde_json::json!({"kind":"Discount","collateral_currency":"USD"}),
                0.039 + shift,
            ),
            curve(
                "USD-SOFR-PROJECTION",
                serde_json::json!({"kind":"Projection","index_id":"USD-SOFR"}),
                0.040 + shift,
            ),
        ]
    }
    fn date(text: &str) -> Date {
        Date::parse(text).unwrap()
    }
    /// The test curves, starting on `start`.
    fn curves_from(start: Date) -> Vec<CurveRecipe> {
        let mut recipes = curves();
        for recipe in &mut recipes {
            recipe.reference_date = start;
        }
        recipes
    }
    /// The note's final fixing of `date` at `rate`, published and recorded at `at`.
    fn fixing_of(note: &FloatingNote, date: Date, rate: &str, at: UtcTimestamp) -> SnapshotFixing {
        let key = note.fixing_key(date).unwrap();
        SnapshotFixing {
            fixing: Some(PublishedFixing {
                schema_version: 1,
                key: key.clone(),
                version: Version::new(1).unwrap(),
                rate: DecimalRate::new(ExactDecimal::new(Decimal::from_str(rate).unwrap())),
                published_at: at,
                recorded_at: at,
                is_preliminary: false,
                entitled: true,
                evidence_reference: "fictional".into(),
            }),
            key,
        }
    }
    /// Every fixing a snapshot at `as_of` holds over a projection curve starting on
    /// `projection_start`, at 4.30%, published and recorded on the rule's schedule.
    fn due_at(
        note: &FloatingNote,
        as_of: Date,
        known_at: UtcTimestamp,
        projection_start: Option<Date>,
    ) -> Vec<SnapshotFixing> {
        let fixing = |key: &FixingKey| {
            let date = key.observation_date.date();
            let at = note.publication(&note.index_id, date).unwrap();
            fixing_of(note, date, "0.043", at)
        };
        let note_fixings = NoteFixings::new(note.clone(), as_of, as_of).unwrap();
        let keys = note_fixings.due_fixings(known_at).unwrap();
        let mut fixings: Vec<_> = keys.iter().map(fixing).collect();
        let carry = note_fixings.carry(known_at, projection_start).unwrap();
        if let Some(key) = carry
            .as_ref()
            .and_then(|carry| carry.carried_to_pin(&fixings))
        {
            fixings.push(fixing(key));
        }
        fixings
    }
    /// Every due observation at the fixture's cutoff.
    fn fixings(note: &FloatingNote) -> Vec<SnapshotFixing> {
        due_at(
            note,
            date(AS_OF),
            UtcTimestamp::parse(KNOWN_AT).unwrap(),
            None,
        )
    }
    /// The note at a 50 bp margin over the test curves starting on `start`, settling on
    /// `settlement`, valued on `valuation_date` at `known_at`.
    fn value_over(
        note: &FloatingNote,
        start: Date,
        (settlement, valuation_date, known_at): (Date, Date, UtcTimestamp),
        fixings: &[SnapshotFixing],
    ) -> Result<FloatingValuation, Failure> {
        value_at(
            &curves_from(start),
            note,
            (settlement, valuation_date, known_at),
            fixings,
            FloatingQuote::DiscountMarginBps(Decimal::from(50)),
            &[FloatingRisk::Margin, FloatingRisk::Rate],
        )
    }
    fn value(
        note: &FloatingNote,
        fixings: &[SnapshotFixing],
        quote: FloatingQuote,
    ) -> Result<FloatingValuation, Failure> {
        value_on(
            &curves(),
            note,
            fixings,
            quote,
            &[FloatingRisk::Margin, FloatingRisk::Rate],
        )
    }
    fn value_on(
        recipes: &[CurveRecipe],
        note: &FloatingNote,
        fixings: &[SnapshotFixing],
        quote: FloatingQuote,
        requested: &[FloatingRisk],
    ) -> Result<FloatingValuation, Failure> {
        let cutoff = (
            date(SETTLEMENT),
            date(AS_OF),
            UtcTimestamp::parse(KNOWN_AT).unwrap(),
        );
        value_at(recipes, note, cutoff, fixings, quote, requested)
    }
    /// The note over `recipes`, the first discounting and the second projecting, settling
    /// on `settlement`, valued on `valuation_date` at `known_at`.
    fn value_at(
        recipes: &[CurveRecipe],
        note: &FloatingNote,
        (settlement, valuation_date, known_at): (Date, Date, UtcTimestamp),
        fixings: &[SnapshotFixing],
        quote: FloatingQuote,
        requested: &[FloatingRisk],
    ) -> Result<FloatingValuation, Failure> {
        value_floating(
            &SnapshotId::new("floating-test").unwrap(),
            note,
            recipes,
            &recipes[0].key,
            &recipes[1].key,
            settlement,
            valuation_date,
            known_at,
            fixings,
            quote,
            requested,
        )
    }
    fn quote(
        note: &FloatingNote,
        fixings: &[SnapshotFixing],
        clean: &str,
    ) -> Result<FloatingValuation, Failure> {
        value(
            note,
            fixings,
            FloatingQuote::CleanPrice(Decimal::from_str(clean).unwrap()),
        )
    }
    fn at_margin(
        note: &FloatingNote,
        fixings: &[SnapshotFixing],
        bps: Decimal,
    ) -> FloatingValuation {
        value(note, fixings, FloatingQuote::DiscountMarginBps(bps)).unwrap()
    }

    /// A floating rate note takes its payment dates from the calendar it is given, not from
    /// the name it and its index hold.
    #[test]
    fn a_note_pays_on_the_calendar_it_is_given() {
        use crate::calendars::{assert_payment_dates_follow_named_sifma, naming_sifma};
        let bond = naming_sifma(frn());
        let mut definition = index(sofr());
        definition.calendar_id = bond.contractual_terms.as_ref().unwrap().calendar_id.clone();
        assert_payment_dates_follow_named_sifma(date(SETTLEMENT), |record| {
            let mut reference = reference(bond.clone(), definition.clone());
            reference.calendar = record.clone();
            reference.floating.as_mut().unwrap().calendar = record;
            let note = FloatingNote::new(&reference, &Default::default()).unwrap();
            let contract = note.contract().unwrap();
            contract
                .periods()
                .map(|period| period.payment_date())
                .collect()
        });
    }

    /// A coupon is owed until its delayed payment date, so the cash between two
    /// settlements needs a fixing only when that date falls between them.
    #[test]
    fn a_notes_cash_needs_a_fixing_only_when_a_payment_falls_between() {
        let note =
            FloatingNote::new(&reference(frn(), index(sofr())), &Default::default()).unwrap();
        let date = |text: &str| Date::parse(text).unwrap();
        let cash = |from: &str, to: &str| note.entitled_cash(date(from), date(to));
        assert_eq!(cash("2026-10-01", "2026-10-14").unwrap(), Decimal::ZERO);
        // The period ends on 15 October and pays two business days later, on the 19th.
        assert_eq!(cash("2026-10-14", "2026-10-16").unwrap(), Decimal::ZERO);
        for (from, to) in [("2026-10-16", "2026-10-19"), ("2026-10-14", "2026-10-20")] {
            assert!(
                matches!(
                    cash(from, to),
                    Err(convex_bonds::contracts::BondContractError::Unsupported { .. })
                ),
                "{from} to {to}"
            );
        }
    }

    /// The price at a note's margin is the price the margin was solved from, with the same
    /// accrued and dirty price, and the margin is published as quoted.
    #[test]
    fn a_note_priced_at_its_discount_margin_returns_the_price_it_was_solved_from() {
        let note =
            FloatingNote::new(&reference(frn(), index(sofr())), &Default::default()).unwrap();
        let fixings = fixings(&note);
        for clean in ["98.00", "100.10", "101.50"] {
            let solved = quote(&note, &fixings, clean).unwrap();
            let level = Decimal::from_f64_retain(solved.discount_margin_bps).unwrap();
            let priced = at_margin(&note, &fixings, level);
            let clean = Decimal::from_str(clean).unwrap();
            assert!(
                (priced.clean - clean).abs() < Decimal::new(1, 9),
                "{}",
                priced.clean
            );
            assert!((priced.dirty - solved.dirty).abs() < 1e-9);
            assert_eq!(priced.accrued, solved.accrued);
            assert_eq!(priced.discount_margin_bps, solved.discount_margin_bps);
        }
        // A wider margin is a lower price.
        let wide = at_margin(&note, &fixings, Decimal::from(150));
        let tight = at_margin(&note, &fixings, Decimal::from(25));
        assert!(wide.clean < tight.clean);
    }

    /// The margin's CS01 is the price's change a basis point either side of the margin.
    #[test]
    fn a_notes_margin_cs01_is_its_price_a_basis_point_either_side() {
        let note =
            FloatingNote::new(&reference(frn(), index(sofr())), &Default::default()).unwrap();
        let fixings = fixings(&note);
        let solved = quote(&note, &fixings, "99.40").unwrap();
        let cs01 = solved.margin_cs01.unwrap();
        let margin = Decimal::from_f64_retain(solved.discount_margin_bps).unwrap();
        let down = at_margin(&note, &fixings, margin - Decimal::ONE).dirty;
        let up = at_margin(&note, &fixings, margin + Decimal::ONE).dirty;
        assert!((cs01 - (down - up) / 2.0).abs() < 1e-9, "{cs01}");
        assert!(cs01 > 0.0);
    }

    /// The rate DV01 is the dirty price's change a basis point either side of both curves'
    /// continuous zeros, at the margin, with every rate not yet published projected again.
    /// The note compounds in arrears and pays two days after its period ends, so the
    /// projected growth to each payment nearly offsets its discounting: the rate DV01 is a
    /// small fraction of the margin's CS01, of either sign.
    #[test]
    fn a_notes_rate_dv01_is_its_price_a_basis_point_either_side_of_both_curves() {
        let note =
            FloatingNote::new(&reference(frn(), index(sofr())), &Default::default()).unwrap();
        let fixings = fixings(&note);
        let solved = quote(&note, &fixings, "99.40").unwrap();
        let margin = Decimal::from_f64_retain(solved.discount_margin_bps).unwrap();
        let dirty = |shift: f64| {
            value_on(
                &curves_moved(shift),
                &note,
                &fixings,
                FloatingQuote::DiscountMarginBps(margin),
                &[],
            )
            .unwrap()
            .dirty
        };
        let dv01 = solved.rate_dv01.unwrap();
        assert!(
            (dv01 - (dirty(-1e-4) - dirty(1e-4)) / 2.0).abs() < 1e-9,
            "{dv01}"
        );
        let cs01 = solved.margin_cs01.unwrap();
        assert!(dv01.abs() < cs01 / 10.0, "{dv01} against {cs01}");
        // Priced at its margin, the note carries the same risks.
        let priced = at_margin(&note, &fixings, margin);
        assert!((priced.rate_dv01.unwrap() - dv01).abs() < 1e-9);
        assert!((priced.margin_cs01.unwrap() - cs01).abs() < 1e-9);
    }

    /// A rate risk the library refuses fails only its own measures: the price, the margin
    /// and the margin's CS01 are those of a note asked for no rate risk. Here the
    /// projection curve is in annually compounded zeros, which the joint move does not
    /// shift.
    #[test]
    fn a_refused_rate_risk_leaves_the_price_and_the_margins_risk() {
        let note =
            FloatingNote::new(&reference(frn(), index(sofr())), &Default::default()).unwrap();
        let fixings = fixings(&note);
        let mut recipes = curves();
        recipes[1] = zero_curve(
            "USD-SOFR-PROJECTION",
            serde_json::json!({"kind":"Projection","index_id":"USD-SOFR"}),
            0.040,
            "Annual",
        );
        let margin = || FloatingQuote::DiscountMarginBps(Decimal::from(48));
        let price = || FloatingQuote::CleanPrice(Decimal::from_str("99.40").unwrap());
        for quote in [margin(), price()] {
            let both = [FloatingRisk::Margin, FloatingRisk::Rate];
            let valued = value_on(&recipes, &note, &fixings, quote, &both).unwrap();
            let alone =
                value_on(&recipes, &note, &fixings, quote, &[FloatingRisk::Margin]).unwrap();
            let refused = valued.rate_dv01.unwrap_err();
            assert_eq!(refused.code, ErrorCode::InvalidInput, "{}", refused.message);
            assert!(
                refused.message.contains("continuous-zero"),
                "{}",
                refused.message
            );
            assert_eq!(valued.clean, alone.clean);
            assert_eq!(valued.dirty, alone.dirty);
            assert_eq!(valued.accrued, alone.accrued);
            assert_eq!(valued.discount_margin_bps, alone.discount_margin_bps);
            assert_eq!(valued.margin_cs01.unwrap(), alone.margin_cs01.unwrap());
            // Asked for the rate risk alone, the refusal is the same.
            let rate = value_on(&recipes, &note, &fixings, quote, &[FloatingRisk::Rate]).unwrap();
            assert_eq!(rate.rate_dv01.unwrap_err().message, refused.message);
            assert!(rate.margin_cs01.is_err());
        }
    }

    /// The margin's risk is asked for by `cs01_mid` or `spread_duration_mid`, the rates' by
    /// `dv01_mid` or `effective_duration_mid`, each once.
    #[test]
    fn measures_ask_for_a_notes_risks_each_once() {
        let asked = |measures: &[&str]| requested_risks(measures.iter().copied());
        assert_eq!(asked(&["clean_price_mid", "discount_margin_mid"]), []);
        assert_eq!(
            asked(&["spread_duration_mid", "cs01_mid"]),
            [FloatingRisk::Margin]
        );
        assert_eq!(asked(&["effective_duration_mid"]), [FloatingRisk::Rate]);
        assert_eq!(
            asked(&["dv01_mid", "cs01_mid", "effective_duration_mid"]),
            [FloatingRisk::Margin, FloatingRisk::Rate]
        );
    }

    /// A note is quoted by a price or by a margin in range; the range lies inside the
    /// margin inverse's domain, so a priced margin always solves back.
    #[test]
    fn a_note_is_quoted_by_a_price_or_a_discount_margin_in_range() {
        use crate::level_pricing::DISCOUNT_MARGIN_LEVEL_RANGE_BPS as RANGE;
        let margin = PricingMethod::DiscountMargin {};
        assert!(matches!(
            FloatingQuote::quoted_by(&PricingMethod::Price {}, Decimal::from(99)),
            Ok(FloatingQuote::CleanPrice(_))
        ));
        for level in [*RANGE.start(), Decimal::from(51), *RANGE.end()] {
            assert!(matches!(
                FloatingQuote::quoted_by(&margin, level),
                Ok(FloatingQuote::DiscountMarginBps(quoted)) if quoted == level
            ));
        }
        for level in [RANGE.start() - Decimal::ONE, RANGE.end() + Decimal::ONE] {
            let refused = FloatingQuote::quoted_by(&margin, level).unwrap_err();
            assert!(
                refused.to_string().contains("basis points of margin"),
                "{refused}"
            );
        }
        for method in [PricingMethod::Yield {}, PricingMethod::ZSpread {}] {
            let refused = FloatingQuote::quoted_by(&method, Decimal::from(51)).unwrap_err();
            assert!(matches!(refused, LevelError::Refused(_)), "{refused}");
        }
        // At either end of the range, the price at the margin solves back to it.
        let note =
            FloatingNote::new(&reference(frn(), index(sofr())), &Default::default()).unwrap();
        let fixings = fixings(&note);
        for level in [*RANGE.start(), *RANGE.end()] {
            let priced = at_margin(&note, &fixings, level);
            let solved = quote(&note, &fixings, &priced.clean.to_string()).unwrap();
            assert!(
                (solved.discount_margin_bps - level.to_f64().unwrap()).abs() < 1e-6,
                "{level}: {}",
                solved.discount_margin_bps
            );
        }
    }

    #[test]
    fn the_library_request_matches_the_native_workflow_on_named_calendars() {
        let note =
            FloatingNote::new(&reference(frn(), index(sofr())), &Default::default()).unwrap();
        let fixings = fixings(&note);
        let ours = quote(&note, &fixings, "100.10").unwrap();
        // The same terms on the named SIFMA calendar, rule and curves, without the library.
        let sifma = convex_bonds::types::CalendarId::sifma()
            .try_to_calendar()
            .unwrap();
        let contract = note
            .terms
            .clone()
            .build_with_calendars(&BondCalendars {
                payment: sifma.as_ref(),
                reset: sifma.as_ref(),
                observation: sifma.as_ref(),
                exercise: sifma.as_ref(),
            })
            .unwrap();
        let publications = contract
            .fixing_requirements(
                date(SETTLEMENT),
                PaymentDateEntitlement::Exclude,
                |_, observed| {
                    let day = sifma.add_business_days(observed, 1);
                    Ok(UtcTimestamp::parse(&format!("{day}T13:00:00Z")).unwrap())
                },
            )
            .unwrap();
        let recipes = curves();
        let built = build_curve_set(&recipes, &CurveSet::new()).unwrap().curves;
        let history = FixingSeries::new(
            fixings
                .iter()
                .map(|f| crate::core_workflow::fixing_observation(f.fixing.as_ref().unwrap()))
                .collect(),
        )
        .unwrap();
        let schedule = PublicationSchedule::new(publications).unwrap();
        let context = BondProjectionContext {
            settlement: date(SETTLEMENT),
            on_payment: PaymentDateEntitlement::Exclude,
            fixing: FixingContext {
                valuation_date: date(AS_OF),
                known_at: UtcTimestamp::parse(KNOWN_AT).unwrap(),
                unpublished: UnpublishedFixingPolicy::Forecast,
                final_only: true,
            },
            overnight_accrual_cutoffs: vec![],
        };
        let cash = PreparedBondCash::floating(
            &contract,
            &context,
            &SuppliedMarket {
                curves: &built,
                fixings: &history,
                publications: &schedule,
            },
            Some(&recipes[1].key),
        )
        .unwrap();
        let native = solve_bond_spread(
            &cash,
            built.get(&recipes[0].key).unwrap().as_ref(),
            BondDiscountRole::Collateral,
            BondPriceTarget::Clean(100.10),
            DM_SOLVE,
        )
        .unwrap();
        assert!((ours.discount_margin_bps - native.decimal_parameter * 1e4).abs() < 1e-9);
        assert!((ours.dirty - native.valuation.dirty_per100).abs() < 1e-12);
        assert!((ours.accrued - native.valuation.accrued_per100).abs() < 1e-12);
        // The 45 bp margin plus the 10 bp projection-over-discount basis, less the 0.10
        // premium spread over the remaining life.
        assert!(
            (45.0..55.0).contains(&ours.discount_margin_bps),
            "{}",
            ours.discount_margin_bps
        );
    }

    #[test]
    fn mechanics_come_from_the_bond_then_the_index_and_missing_ones_are_named() {
        // The bond's own lookback overrides the index's.
        let mut bond = frn();
        let terms = bond.contractual_terms.as_mut().unwrap();
        terms
            .floating_mechanics
            .as_mut()
            .unwrap()
            .overrides
            .lookback_business_days = Some(5);
        let note = FloatingNote::new(&reference(bond, index(sofr())), &Default::default()).unwrap();
        let BondCoupon::Overnight(coupon) = &note.terms.coupon else {
            panic!("overnight coupon")
        };
        assert_eq!(coupon.convention.lookback_business_days, 5);
        assert_eq!(coupon.convention.lockout_business_days, 0);
        // Neither the bond nor its index declares a lockout.
        let declared = FloatingConventions {
            lockout_business_days: None,
            ..sofr()
        };
        let error = FloatingNote::new(&reference(frn(), index(declared)), &Default::default())
            .err()
            .unwrap();
        assert_eq!(error.code, ErrorCode::UnsupportedConvention);
        assert!(
            error.message.contains("floating lockout"),
            "{}",
            error.message
        );
        // Observation shift and caps are refused with their reasons.
        let shifted = FloatingConventions {
            observation_shift: Some(true),
            ..sofr()
        };
        let error = FloatingNote::new(&reference(frn(), index(shifted)), &Default::default())
            .err()
            .unwrap();
        assert!(
            error.message.contains("observation-shifted"),
            "{}",
            error.message
        );
        let mut capped = frn();
        capped.floating_terms.as_mut().unwrap().cap = Some(Decimal::from_str("0.08").unwrap());
        let error = FloatingNote::new(&reference(capped, index(sofr())), &Default::default())
            .err()
            .unwrap();
        assert!(
            error.message.contains("caps and floors"),
            "{}",
            error.message
        );
    }

    #[test]
    fn due_fixings_follow_the_publication_rule_and_missing_ones_fail_the_note() {
        let note =
            FloatingNote::new(&reference(frn(), index(sofr())), &Default::default()).unwrap();
        let known_at = UtcTimestamp::parse(KNOWN_AT).unwrap();
        let due = NoteFixings::new(note.clone(), date(AS_OF), date(AS_OF))
            .unwrap()
            .due_fixings(known_at)
            .unwrap();
        // Thursday is published Friday 13:00, before the 15:00 cutoff. Friday itself is
        // not due until Monday, so it is forecast.
        assert_eq!(
            due.last().unwrap().observation_date.date(),
            date("2026-10-01")
        );
        assert!(due
            .iter()
            .all(|k| k.source.as_str() == "fixture-administrator"));
        // The current period from 15 July, looked back two business days.
        assert_eq!(
            due.first().unwrap().observation_date.date(),
            date("2026-07-13")
        );
        let mut fixings = fixings(&note);
        fixings.pop();
        let error = quote(&note, &fixings, "100.10").err().unwrap();
        assert_eq!(
            error.code,
            ErrorCode::MissingMarketData,
            "{}",
            error.message
        );
    }

    /// The missing and the unentitled fixings among those a valuation of `id` settling on
    /// `settlement` reads on `snapshot`.
    fn fixing_issues(
        snapshot: &convex_ports::snapshot::MarketSnapshot,
        id: &str,
        settlement: Date,
    ) -> (usize, usize) {
        use convex_ports::snapshot::SnapshotIssueKind;
        let note = crate::snapshot::note_fixings(
            snapshot,
            id,
            settlement,
            &crate::calendars::ResolvedCalendars::default(),
        );
        let keys = crate::snapshot::fixing_reads(snapshot, note.as_ref()).keys;
        let quality = snapshot.quality_of(&snapshot.inputs(id, &[], &keys));
        let count = |kind| quality.issues.iter().filter(|i| i.reason == kind).count();
        (
            count(SnapshotIssueKind::MissingFixing),
            count(SnapshotIssueKind::Unauthorized),
        )
    }

    /// Notes on one index read only the fixings they observe. A second note, looking back
    /// five business days, observes dates the first does not: their fixings missing, or
    /// one on another index, fail the snapshot and the second note but not the first. The
    /// first's own fixing missing fails it, and one it holds before it falls due is read.
    #[test]
    fn a_note_reads_only_the_fixings_it_observes() {
        use convex_ports::snapshot::{MarketSnapshot, SnapshotReferences};
        let known_at = UtcTimestamp::parse(KNOWN_AT).unwrap();
        let first = reference(frn(), index(sofr()));
        let mut bond = frn();
        bond.instrument_id = convex_core::ids::InstrumentId::new("BOND-002");
        let terms = bond.contractual_terms.as_mut().unwrap();
        terms.floating_mechanics.as_mut().unwrap().overrides = FloatingConventions {
            lookback_business_days: Some(5),
            ..sofr()
        };
        let second = reference(bond, index(sofr()));
        let note = FloatingNote::new(&first, &Default::default()).unwrap();
        let held = fixings(&note);
        let second_only: Vec<FixingKey> =
            fixings(&FloatingNote::new(&second, &Default::default()).unwrap())
                .into_iter()
                .map(|f| f.key)
                .filter(|key| !held.iter().any(|f| &f.key == key))
                .collect();
        assert!(!second_only.is_empty());
        let mut other_index = held[0].key.clone();
        other_index.index_id = IndexId::new("EUR-ESTR").unwrap();
        let mut content = super::snapshot_fixture::content();
        content.schema_version = convex_ports::snapshot::SNAPSHOT_SCHEMA;
        content.references = SnapshotReferences::new(vec![first, second]);
        (content.as_of, content.known_at) = (known_at, known_at);
        content.fixings = held
            .iter()
            .cloned()
            .chain(
                second_only
                    .iter()
                    .chain([&other_index])
                    .map(|key| SnapshotFixing {
                        key: key.clone(),
                        fixing: None,
                    }),
            )
            .collect();
        let issues = |content: &convex_ports::snapshot::SnapshotContent, id: &str| {
            let snapshot = MarketSnapshot::new(content.clone()).unwrap();
            fixing_issues(&snapshot, id, date(SETTLEMENT))
        };
        let snapshot = MarketSnapshot::new(content.clone()).unwrap();
        assert!(!snapshot.quality().complete);
        assert_eq!(issues(&content, "BOND-001"), (0, 0));
        assert_eq!(issues(&content, "BOND-002"), (second_only.len(), 0));
        let mut missing = content.clone();
        missing.fixings[held.len() - 1].fixing = None;
        assert_eq!(issues(&missing, "BOND-001"), (1, 0));
        // Friday's fixing, published early and not entitled.
        let mut early = fixing_of(&note, date(AS_OF), "0.043", known_at);
        early.fixing.as_mut().unwrap().entitled = false;
        content.fixings.push(early);
        assert_eq!(issues(&content, "BOND-001"), (0, 1));
    }

    /// A holder settling before a coupon's payment is owed it, so a valuation settling
    /// then reads that coupon's fixings even on a later date; one settling after does not.
    #[test]
    fn a_note_settling_before_a_payment_reads_that_coupons_fixings() {
        let note =
            FloatingNote::new(&reference(frn(), index(sofr())), &Default::default()).unwrap();
        // The coupon from 15 July is paid on Monday 19 October.
        let as_of = date("2026-10-20");
        let known_at = UtcTimestamp::parse("2026-10-20T15:00:00Z").unwrap();
        let reads_july = |settlement| {
            NoteFixings::new(note.clone(), as_of, settlement)
                .unwrap()
                .read_fixings(known_at, None, &[])
                .iter()
                .any(|key| key.observation_date.date() == date("2026-07-13"))
        };
        assert!(reads_july(date("2026-10-16")));
        assert!(!reads_july(as_of));
    }

    /// A snapshot holds the fixings of the coupons owed at the settlement it was assembled
    /// for. Valued for a holder settling before a payment, a snapshot assembled for one
    /// settling after it does not hold the paid coupon's fixings, which the valuation
    /// reads: they are missing.
    #[test]
    fn a_snapshot_assembled_for_another_settlement_misses_the_fixings_it_does_not_hold() {
        use convex_ports::snapshot::{MarketSnapshot, SnapshotReferences};
        let note =
            FloatingNote::new(&reference(frn(), index(sofr())), &Default::default()).unwrap();
        // The coupon from 15 July is paid on Monday 19 October.
        let (as_of, before) = (date("2026-10-20"), date("2026-10-16"));
        let known_at = UtcTimestamp::parse("2026-10-20T15:00:00Z").unwrap();
        let due = |settlement| {
            NoteFixings::new(note.clone(), as_of, settlement)
                .unwrap()
                .due_fixings(known_at)
                .unwrap()
        };
        let held = due(as_of);
        let unheld = due(before)
            .into_iter()
            .filter(|key| !held.contains(key))
            .count();
        assert!(unheld > 0);
        let mut content = super::snapshot_fixture::content();
        content.schema_version = convex_ports::snapshot::SNAPSHOT_SCHEMA;
        content.references = SnapshotReferences::new(vec![reference(frn(), index(sofr()))]);
        (content.as_of, content.known_at) = (known_at, known_at);
        content.fixings = held
            .iter()
            .map(|key| fixing_of(&note, key.observation_date.date(), "0.043", known_at))
            .collect();
        let snapshot = MarketSnapshot::new(content).unwrap();
        assert_eq!(fixing_issues(&snapshot, "BOND-001", as_of), (0, 0));
        assert_eq!(fixing_issues(&snapshot, "BOND-001", before), (unheld, 0));
    }

    /// Assembly builds a set's floating notes once for each valuation date and settlement,
    /// and again for another: a later date observes its own date, and an earlier settlement
    /// the coupon paid since.
    #[test]
    fn floating_notes_are_built_again_for_another_date_or_settlement() {
        use convex_ports::snapshot::SnapshotReferences;
        let references = SnapshotReferences::new(vec![reference(frn(), index(sofr()))]);
        let late = UtcTimestamp::parse("2026-10-30T00:00:00Z").unwrap();
        let mut notes = crate::snapshot::FloatingNotes::default();
        let mut observes = |as_of, settlement, observed| {
            notes.of(&references, date(as_of), date(settlement))[0]
                .due_fixings(late)
                .unwrap()
                .iter()
                .any(|key| key.observation_date.date() == date(observed))
        };
        // The coupon from 15 July is paid on Monday 19 October.
        assert!(!observes("2026-10-19", "2026-10-21", "2026-10-20"));
        assert!(observes("2026-10-20", "2026-10-21", "2026-10-20"));
        assert!(!observes("2026-10-20", "2026-10-21", "2026-07-13"));
        assert!(observes("2026-10-20", "2026-10-16", "2026-07-13"));
        assert!(!observes("2026-10-19", "2026-10-21", "2026-10-20"));
    }

    /// A holder settling on 20 October, after the coupon paid on the 19th, valued on
    /// Tuesday 13 October, the first observation of the coupon it is owed, over a curve
    /// from the 14th: Friday 9 October's fixing, the paid coupon's and due at 13:00 after
    /// the Columbus Day holiday, is none of the note's. Until then the note carries
    /// Thursday's, the latest due, and from then Friday's: the carry ends at 13:00, not
    /// when the awaited Tuesday's falls due a day later.
    #[test]
    fn a_carry_ends_when_the_index_observation_after_the_carried_one_falls_due() {
        let note =
            FloatingNote::new(&reference(frn(), index(sofr())), &Default::default()).unwrap();
        let observations = NoteFixings::new(note, date("2026-10-13"), date("2026-10-20")).unwrap();
        let time = |text: &str| UtcTimestamp::parse(text).unwrap();
        let carry_at = |known_at| {
            observations
                .carry(known_at, Some(date("2026-10-14")))
                .unwrap()
                .unwrap()
        };
        let morning = carry_at(time("2026-10-13T12:00:00Z"));
        assert_eq!(morning.carried.observation_date.date(), date("2026-10-08"));
        let friday_due = time("2026-10-13T13:00:00Z");
        assert_eq!(morning.ends_at(&[]), Some(friday_due));
        let just_before = time("2026-10-13T12:59:59.999999999Z");
        assert_eq!(carry_at(just_before).carried, morning.carried);
        let afternoon = carry_at(friday_due);
        assert_eq!(
            afternoon.carried.observation_date.date(),
            date("2026-10-09")
        );
        assert_eq!(afternoon.ends_at(&[]), Some(time("2026-10-14T13:00:00Z")));
    }

    /// A checked section's cutoff checks, read from its bounds, read a floating
    /// note's rate index and index calendar as a new section's full checks do. The index
    /// is recorded a second after the fixture's cutoff and ends a minute after it.
    #[test]
    fn a_floating_notes_index_bounds_the_cutoffs_its_snapshots_pass() {
        let time = |text: &str| UtcTimestamp::parse(text).unwrap();
        let mut reference = reference(frn(), index(sofr()));
        let floating = reference.floating.as_mut().unwrap();
        floating.index.recorded_at = time("2026-10-02T15:00:01Z");
        if let MasterDefinition::RateIndex(index) = &mut floating.index.definition {
            index.effective.until = Some(time("2026-10-02T15:01:00Z"));
        }
        let mut content = super::snapshot_fixture::content();
        content.schema_version = convex_ports::snapshot::SNAPSHOT_SCHEMA;
        content.references = convex_ports::snapshot::SnapshotReferences::new(vec![reference]);
        (content.as_of, content.known_at) =
            (time("2026-10-02T15:00:02Z"), time("2026-10-02T15:00:02Z"));
        let checked = convex_ports::snapshot::MarketSnapshot::new(content.clone()).unwrap();
        for (as_of, known_at, passes) in [
            (
                "2026-10-02T15:00:02Z",
                "2026-10-02T15:00:00.999999999Z",
                false,
            ),
            ("2026-10-02T15:00:02Z", "2026-10-02T15:00:01Z", true),
            (
                "2026-10-02T15:00:02Z",
                "2026-10-02T15:00:01.000000001Z",
                true,
            ),
            (
                "2026-10-02T15:00:59.999999999Z",
                "2026-10-02T15:00:30Z",
                true,
            ),
            ("2026-10-02T15:01:00Z", "2026-10-02T15:00:30Z", false),
            (
                "2026-10-02T15:01:00.000000001Z",
                "2026-10-02T15:00:30Z",
                false,
            ),
        ] {
            let mut content = content.clone();
            (content.as_of, content.known_at) = (time(as_of), time(known_at));
            let shared = convex_ports::snapshot::MarketSnapshot::new(content.clone())
                .map(|s| s.id().clone());
            content.references =
                convex_ports::snapshot::SnapshotReferences::new(content.references.to_vec());
            let fresh =
                convex_ports::snapshot::MarketSnapshot::new(content).map(|s| s.id().clone());
            assert_eq!(
                format!("{shared:?}"),
                format!("{fresh:?}"),
                "{as_of}, {known_at}"
            );
            assert_eq!(shared.is_ok(), passes, "{as_of}, {known_at}");
        }
        drop(checked);
    }

    /// Over projection curves that start on Saturday, Friday's SOFR, published on Monday,
    /// cannot be forecast: it is valued on Thursday's, the latest due, exactly as if
    /// Thursday's rate had been published for Friday, and whether or not a preliminary
    /// Friday is held. Curves starting on Friday forecast it. Thursday's fixing missing or
    /// preliminary fails the note.
    #[test]
    fn an_observation_awaiting_publication_before_the_projection_starts_carries_the_latest_due_fixing(
    ) {
        let note =
            FloatingNote::new(&reference(frn(), index(sofr())), &Default::default()).unwrap();
        let (thursday, friday, saturday) =
            (date("2026-10-01"), date("2026-10-02"), date("2026-10-03"));
        let known_at = UtcTimestamp::parse("2026-10-03T10:00:00Z").unwrap();
        // Thursday is due anyway, so carrying it pins nothing more.
        let due = due_at(&note, saturday, known_at, Some(saturday));
        assert_eq!(due, due_at(&note, saturday, known_at, None));
        assert_eq!(due.last().unwrap().key.observation_date.date(), thursday);
        let mut fixings = due;
        let published_thursday = note.publication(&note.index_id, thursday).unwrap();
        *fixings.last_mut().unwrap() = fixing_of(&note, thursday, "0.042", published_thursday);
        let cutoff = (date(SETTLEMENT), saturday, known_at);
        let value = |start, fixings: &[_]| value_over(&note, start, cutoff, fixings);
        let carried = value(saturday, &fixings).unwrap();
        assert!(carried.is_fixing_carried);
        let mut held = fixings.clone();
        held.push(fixing_of(&note, friday, "0.042", known_at));
        let published = value(saturday, &held).unwrap();
        assert!(!published.is_fixing_carried);
        // The carry ends when Friday's fixing falls due, unless a final one is held.
        let carry = NoteFixings::new(note.clone(), saturday, cutoff.0)
            .unwrap()
            .carry(known_at, Some(saturday))
            .unwrap()
            .unwrap();
        let friday_due = note.publication(&note.index_id, friday).unwrap();
        assert_eq!(carry.ends_at(&fixings), Some(friday_due));
        assert_eq!(carry.ends_at(&held), None);
        assert_eq!(
            (published.clean, published.dirty, published.accrued),
            (carried.clean, carried.dirty, carried.accrued)
        );
        assert_eq!(published.rate_dv01.unwrap(), carried.rate_dv01.unwrap());
        // The library values only final fixings, so a preliminary Friday is still carried.
        let mut preliminary_friday = fixings.clone();
        let mut friday_fixing = fixing_of(&note, friday, "0.050", known_at);
        friday_fixing.fixing.as_mut().unwrap().is_preliminary = true;
        preliminary_friday.push(friday_fixing);
        let still_carried = value(saturday, &preliminary_friday).unwrap();
        assert!(still_carried.is_fixing_carried);
        assert_eq!(still_carried.dirty, carried.dirty);
        let forecast = value(friday, &fixings).unwrap();
        assert!(!forecast.is_fixing_carried);
        assert_ne!(forecast.dirty, carried.dirty);

        let mut preliminary = fixings.clone();
        let thursday_fixing = preliminary.last_mut().unwrap().fixing.as_mut().unwrap();
        thursday_fixing.is_preliminary = true;
        fixings.pop();
        for fixings in [fixings, preliminary] {
            let error = value(saturday, &fixings).err().unwrap();
            assert_eq!(error.code, ErrorCode::MissingMarketData);
            assert!(error.message.contains("2026-10-01"), "{}", error.message);
        }
    }

    /// A term coupon's rate starts at its reset, so its fixing awaiting publication is
    /// carried over curves starting after the reset, whether the fixing comes before the
    /// reset or after it; and only then is the latest due fixing pinned, since the
    /// previous coupon's rate is the note's only other. On Friday morning the coupon from
    /// Thursday 15 October awaits its fixing: one business day before the reset and
    /// published two later, or one after it and published one later.
    #[test]
    fn a_term_coupon_carries_only_when_its_reset_starts_before_the_projection() {
        let (reset, friday) = (date("2026-10-15"), date("2026-10-16"));
        let known_at = UtcTimestamp::parse("2026-10-16T10:00:00Z").unwrap();
        for (offset, lag, fixing, carried) in [
            (-1, 2, "2026-10-14", "2026-10-13"),
            (1, 1, "2026-10-16", "2026-10-14"),
        ] {
            let mut index = index(FloatingConventions {
                fixing_offset_business_days: Some(offset),
                ..FloatingConventions::default()
            });
            index.kind = RateIndexKind::Term;
            index.publication_lag_business_days = lag;
            let note = FloatingNote::new(&reference(frn(), index), &Default::default()).unwrap();
            let unpinned = due_at(&note, friday, known_at, None);
            assert_eq!(due_at(&note, friday, known_at, Some(reset)), unpinned);
            let pinned = due_at(&note, friday, known_at, Some(friday));
            assert_eq!(pinned.len(), unpinned.len() + 1);
            assert_eq!(
                pinned.last().unwrap().key.observation_date.date(),
                date(carried)
            );
            let cutoff = (date("2026-10-20"), friday, known_at);
            let value = |start, fixings: &[_]| value_over(&note, start, cutoff, fixings);
            assert!(!value(reset, &unpinned).unwrap().is_fixing_carried);
            let carried = value(friday, &pinned).unwrap();
            assert!(carried.is_fixing_carried);
            let mut held = pinned.clone();
            held.push(fixing_of(&note, date(fixing), "0.043", known_at));
            let published = value(friday, &held).unwrap();
            assert!(!published.is_fixing_carried);
            assert_eq!(published.dirty, carried.dirty);
            // Its valuation reads the carried fixing only while it stands in.
            let note_fixings = NoteFixings::new(note.clone(), friday, cutoff.0).unwrap();
            let carry = note_fixings.carry(known_at, Some(friday)).unwrap();
            let reads = |fixings: &[SnapshotFixing]| {
                note_fixings.read_fixings(known_at, carry.as_ref(), fixings)
            };
            let carried_key = &pinned.last().unwrap().key;
            assert!(reads(&pinned).contains(carried_key));
            assert!(!reads(&held).contains(carried_key));
            let error = value(friday, &unpinned).err().unwrap();
            assert_eq!(error.code, ErrorCode::MissingMarketData);
        }
    }
}
