//! An observable's instrument dates, from its schedule and its rates convention. Nothing
//! is inferred from a currency or an index name: the spot lag, adjustment, end-of-month
//! rule and calendars are the convention's, and an index's fixing offset is its own.

use convex_core::calendars::checked::add_business_days;
use convex_core::calendars::Calendar;
use convex_core::contracts::{ReferenceDataId, Version};
use convex_core::ids::Tenor;
use convex_core::{ConvexError, Currency, Date};
use convex_curves::contracts::{FraSettlement, MoneyMarketHelper, MoneyMarketTerms};
use convex_ports::market_data_keys::{ObservableDefinition, ObservableKind, ObservableSchedule};
use convex_ports::reference_master::{
    CalendarDefinition, CalendarReference, ConventionSettings, LegConvention, LegRate,
    MasterDefinition, MasterKey, RateIndexDefinition, RatesConvention, ReferencePin,
};

use crate::calendars::ResolvedCalendar;

use super::{tolerance, CurveInstanceError, InstanceRequest, Member, ResolvedNode};

/// A rates instrument's start and end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct InstrumentDates {
    /// Accrual start.
    pub start: Date,
    /// Accrual end, adjusted.
    pub end: Date,
}

/// The observable's rates convention, at its pinned version.
pub(super) fn convention<'a>(
    observable: &ObservableDefinition,
    request: InstanceRequest<'a>,
) -> Result<&'a RatesConvention, CurveInstanceError> {
    let pin = observable
        .convention
        .as_ref()
        .ok_or(CurveInstanceError::Invalid(
            "a dated instrument has a rates convention",
        ))?;
    match request.resource(&MasterKey::Convention(pin.id.clone()), pin)? {
        MasterDefinition::Convention(convention) => match &convention.settings {
            ConventionSettings::Rates(rates) => Ok(rates),
            ConventionSettings::Bond(_) => Err(CurveInstanceError::Invalid(
                "an observable's convention is a rates convention",
            )),
        },
        _ => Err(CurveInstanceError::Invalid(
            "an observable's convention is a convention resource",
        )),
    }
}

/// A rate index at its pinned version.
pub(super) fn rate_index<'a>(
    pin: &ReferencePin,
    request: InstanceRequest<'a>,
) -> Result<&'a RateIndexDefinition, CurveInstanceError> {
    match request.resource(&MasterKey::RateIndex(pin.id.clone()), pin)? {
        MasterDefinition::RateIndex(index) => Ok(index),
        _ => Err(CurveInstanceError::Invalid(
            "a floating leg pins a rate index",
        )),
    }
}

/// The one version of calendar `calendar_id` the build reads. A build reads one revision of
/// each calendar, so a calendar named by id reads it, and an exact pin must name it.
pub(super) fn calendar_read<'a>(
    calendar_id: &ReferenceDataId,
    request: InstanceRequest<'a>,
) -> Result<(Version, &'a CalendarDefinition), CurveInstanceError> {
    let key = MasterKey::Calendar(calendar_id.clone());
    let mut held = request
        .references
        .range((key.clone(), Version::FIRST)..)
        .take_while(|((held, _), _)| *held == key);
    let ((_, version), definition) = held.next().ok_or(CurveInstanceError::Invalid(
        "every calendar a build reads is supplied",
    ))?;
    if held.next().is_some() {
        return Err(CurveInstanceError::Invalid(
            "a build reads one revision of each calendar",
        ));
    }
    match definition {
        MasterDefinition::Calendar(definition) => Ok((*version, definition)),
        _ => Err(CurveInstanceError::Invalid(
            "a calendar reference names a calendar",
        )),
    }
}

/// Calendar `calendar_id`, at the version the build reads, ready to take dates on.
pub(super) fn calendar_by_id(
    calendar_id: &ReferenceDataId,
    request: InstanceRequest<'_>,
) -> Result<ResolvedCalendar, CurveInstanceError> {
    let (version, definition) = calendar_read(calendar_id, request)?;
    ready(calendar_id, version, definition)
}

/// The calendar `reference` names, ready to take dates on. A calendar stored as an exact
/// pin is the compiled calendar it declared. A calendar named by id is the version in
/// force, whose compiled rules must be the ones this build implements: a revision to other
/// rules is never taken on this build's.
pub(super) fn resolved_calendar(
    reference: &CalendarReference,
    request: InstanceRequest<'_>,
) -> Result<ResolvedCalendar, CurveInstanceError> {
    let (version, definition) = calendar_read(reference.calendar_id(), request)?;
    if !reference.is_read_as(version, definition) {
        return Err(CurveInstanceError::Invalid(
            "a pinned calendar carries its declared code",
        ));
    }
    if reference.is_named_by_id() && definition.ensure_rules_implemented().is_err() {
        return Err(CurveInstanceError::Unsupported {
            kind: "calendar rule version",
            reason: "a calendar named by id is compiled to the rules this build implements",
        });
    }
    ready(reference.calendar_id(), version, definition)
}

/// `version` of calendar `calendar_id`, ready to take dates on.
fn ready(
    calendar_id: &ReferenceDataId,
    version: Version,
    definition: &CalendarDefinition,
) -> Result<ResolvedCalendar, CurveInstanceError> {
    let pin = convex::rates::ReferencePin {
        id: calendar_id.clone(),
        version,
    };
    ResolvedCalendar::new(pin, definition).map_err(CurveInstanceError::Invalid)
}

/// A rates convention's first leg, whose calendar its spot lag counts on.
pub(super) fn first_leg(
    convention: &RatesConvention,
) -> Result<&LegConvention, CurveInstanceError> {
    convention
        .legs
        .first()
        .ok_or(CurveInstanceError::Invalid("a rates convention has a leg"))
}

/// A calendar failure while taking an instrument's dates.
pub(super) fn calendar_error(_: ConvexError) -> CurveInstanceError {
    CurveInstanceError::Invalid("an instrument date falls outside its calendar")
}

/// `date` plus `tenor`, rolled to month end when `end_of_month` holds and `date` is one,
/// then adjusted on `calendar`.
fn add_tenor(
    date: Date,
    tenor: &Tenor,
    leg: &LegConvention,
    calendar: &dyn Calendar,
) -> Result<Date, CurveInstanceError> {
    let unadjusted = match tenor {
        Tenor::Days(days) => date.checked_add_days(i64::from(*days)),
        Tenor::Weeks(weeks) => date.checked_add_days(7 * i64::from(*weeks)),
        Tenor::Months(months) => date.add_months(*months as i32),
        Tenor::Years(years) => date.add_years(*years as i32),
    }
    .map_err(calendar_error)?;
    let rolled = match tenor {
        Tenor::Months(_) | Tenor::Years(_) if leg.end_of_month && date.is_end_of_month() => {
            unadjusted.end_of_month()
        }
        _ => unadjusted,
    };
    calendar
        .adjust(rolled, leg.business_day_convention)
        .map_err(calendar_error)
}

/// The instrument's start and end, from the reference date, the convention's spot lag on
/// its first leg's calendar, and the observable's schedule.
pub(super) fn instrument_dates(
    observable: &ObservableDefinition,
    convention: &RatesConvention,
    request: InstanceRequest<'_>,
) -> Result<InstrumentDates, CurveInstanceError> {
    let leg = first_leg(convention)?;
    let calendar = resolved_calendar(&leg.calendar, request)?;
    let spot = || {
        add_business_days(
            request.reference_date,
            convention.spot_lag_business_days as i32,
            &calendar,
        )
        .map_err(calendar_error)
    };
    let dates = match &observable.schedule {
        Some(ObservableSchedule::Spot { tenor }) => {
            let start = spot()?;
            InstrumentDates {
                start,
                end: add_tenor(start, tenor, leg, &calendar)?,
            }
        }
        Some(ObservableSchedule::ForwardStart { start, tenor }) => {
            let start = add_tenor(spot()?, start, leg, &calendar)?;
            InstrumentDates {
                start,
                end: add_tenor(start, tenor, leg, &calendar)?,
            }
        }
        Some(ObservableSchedule::Explicit { start, end }) => InstrumentDates {
            start: start.date(),
            end: end.date(),
        },
        Some(ObservableSchedule::MeetingDated { .. }) => {
            return Err(CurveInstanceError::Unsupported {
                kind: "meeting-dated observable",
                reason: "its end is the next policy meeting, and no master holds the meeting dates",
            })
        }
        Some(ObservableSchedule::Imm { .. })
        | Some(ObservableSchedule::ModelTime { .. })
        | None => {
            return Err(CurveInstanceError::Invalid(
                "a dated rates instrument has a spot, forward-start or explicit schedule",
            ))
        }
    };
    if dates.end <= dates.start {
        return Err(CurveInstanceError::Invalid(
            "an instrument ends after it starts",
        ));
    }
    Ok(dates)
}

/// Refuse a rate index in another currency. A commit checks each index's current version,
/// and a build the version its convention pins.
pub(super) fn check_index_currency(
    index: &RateIndexDefinition,
    currency: Currency,
) -> Result<(), CurveInstanceError> {
    if index.currency != currency {
        return Err(CurveInstanceError::Invalid(
            "a rate index is in its curve's currency",
        ));
    }
    Ok(())
}

/// A deposit or an FRA: its dated terms, the leg they follow and an FRA's index.
pub(super) struct MoneyMarketInstrument<'a> {
    /// The dated terms.
    pub terms: MoneyMarketTerms,
    /// The convention's one leg.
    pub leg: &'a LegConvention,
    /// An FRA's rate index.
    pub index: Option<&'a RateIndexDefinition>,
}

/// A deposit's or an FRA's dated terms, from its convention and schedule.
pub(super) fn money_market_terms<'a>(
    observable: &ObservableDefinition,
    member: &Member<'_>,
    request: InstanceRequest<'a>,
) -> Result<MoneyMarketInstrument<'a>, CurveInstanceError> {
    let convention = convention(observable, request)?;
    let leg = first_leg(convention)?;
    let dates = instrument_dates(observable, convention, request)?;
    let (terms, index) = match &observable.kind {
        ObservableKind::Deposit { .. } => (
            MoneyMarketTerms::Deposit {
                start_date: dates.start,
                maturity_date: dates.end,
                day_count: leg.day_count,
            },
            None,
        ),
        ObservableKind::Fra { .. } => {
            let LegRate::Floating { rate_index: pin } = &leg.rate else {
                return Err(CurveInstanceError::Invalid(
                    "an FRA's convention leg is floating on its index",
                ));
            };
            let index = rate_index(pin, request)?;
            check_index_currency(index, member.definition().currency)?;
            let offset = index.conventions.fixing_offset_business_days.ok_or(
                CurveInstanceError::Invalid("an FRA's index declares its fixing offset"),
            )?;
            let index_calendar = resolved_calendar(&index.calendar, request)?;
            let settlement =
                member
                    .construction
                    .fra_settlement
                    .ok_or(CurveInstanceError::Invalid(
                        "a curve with an FRA node declares the FRA settlement",
                    ))?;
            (
                MoneyMarketTerms::Fra {
                    index_id: index.index_id.as_str().to_owned(),
                    fixing_date: add_business_days(dates.start, offset, &index_calendar)
                        .map_err(calendar_error)?,
                    start_date: dates.start,
                    end_date: dates.end,
                    settlement_date: match settlement {
                        FraSettlement::AtStart => dates.start,
                        FraSettlement::AtEnd => dates.end,
                    },
                    settlement,
                    day_count: leg.day_count,
                },
                Some(index),
            )
        }
        _ => {
            return Err(CurveInstanceError::Invalid(
                "a money market node reads a deposit or an FRA",
            ))
        }
    };
    Ok(MoneyMarketInstrument { terms, leg, index })
}

/// A money market node's helper: its dated terms, its value and its tolerance.
pub(super) fn money_market_helper(
    node: &ResolvedNode<'_>,
    member: &Member<'_>,
    request: InstanceRequest<'_>,
) -> Result<MoneyMarketHelper, CurveInstanceError> {
    Ok(MoneyMarketHelper {
        id: node.node.label.as_str().to_owned(),
        terms: money_market_terms(node.observable, member, request)?.terms,
        quote: node.quote,
        tolerance: tolerance(node.node)?,
    })
}
