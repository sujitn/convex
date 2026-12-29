//! An observable's instrument dates, from its schedule and its rates convention. Nothing
//! is inferred from a currency or an index name: the spot lag, adjustment, end-of-month
//! rule and calendars are the convention's, and an index's fixing offset is its own.

use convex::futures::LastRate;
use convex_core::calendars::checked::add_business_days;
use convex_core::calendars::{BusinessDayConvention, Calendar, JointCalendar};
use convex_core::contracts::{ReferenceDataId, Version};
use convex_core::futures::FuturesSettlement;
use convex_core::ids::Tenor;
use convex_core::{ConvexError, Currency, Date};
use convex_curves::contracts::{FraSettlement, MoneyMarketHelper, MoneyMarketTerms};
use convex_ports::futures_reference::FuturesDefinition;
use convex_ports::inflation_reference::InflationSwapConvention;
use convex_ports::market_data_keys::{ObservableDefinition, ObservableKind, ObservableSchedule};
use convex_ports::reference_master::{
    CalendarDefinition, ConventionSettings, FxConvention, LegConvention, LegRate, MasterDefinition,
    MasterKey, RateIndexDefinition, RatesConvention, ReferencePin,
};

use crate::calendars::ResolvedCalendar;
use crate::convention_swap::UnadjustedDates;

use super::{refused, tolerance, CurveInstanceError, InstanceRequest, Member, ResolvedNode};

/// An instrument's start and end, on the days it starts and ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct InstrumentDates {
    pub start: Date,
    pub end: Date,
}

/// The observable's convention settings, at its pinned version.
fn convention_settings<'a>(
    observable: &ObservableDefinition,
    request: InstanceRequest<'a>,
) -> Result<&'a ConventionSettings, CurveInstanceError> {
    let pin = observable
        .convention
        .as_ref()
        .ok_or(CurveInstanceError::Invalid(
            "a dated instrument has a convention",
        ))?;
    match request.resource(&MasterKey::Convention(pin.id.clone()), pin)? {
        MasterDefinition::Convention(convention) => Ok(&convention.settings),
        _ => Err(CurveInstanceError::Invalid(
            "an observable's convention is a convention resource",
        )),
    }
}

/// The observable's rates convention, at its pinned version.
pub(super) fn convention<'a>(
    observable: &ObservableDefinition,
    request: InstanceRequest<'a>,
) -> Result<&'a RatesConvention, CurveInstanceError> {
    match convention_settings(observable, request)? {
        ConventionSettings::Rates(rates) => Ok(rates),
        _ => Err(CurveInstanceError::Invalid(
            "an observable's convention is a rates convention",
        )),
    }
}

/// An FX spot's or forward's convention, at its pinned version.
pub(super) fn fx_convention<'a>(
    observable: &ObservableDefinition,
    request: InstanceRequest<'a>,
) -> Result<&'a FxConvention, CurveInstanceError> {
    match convention_settings(observable, request)? {
        ConventionSettings::Fx(fx) => Ok(fx),
        _ => Err(CurveInstanceError::Invalid(
            "an FX observable's convention is an FX convention",
        )),
    }
}

/// An inflation swap's convention, at its pinned version.
pub(super) fn inflation_swap_convention<'a>(
    observable: &ObservableDefinition,
    request: InstanceRequest<'a>,
) -> Result<&'a InflationSwapConvention, CurveInstanceError> {
    match convention_settings(observable, request)? {
        ConventionSettings::InflationSwap(swap) => Ok(swap),
        _ => Err(CurveInstanceError::Invalid(
            "an inflation swap's convention is an inflation swap convention",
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

/// Rate index `rate_index_id`, named by id, at the version in force at the build's instant:
/// the newest supplied that is in effect then. A convention may pin another beside it.
fn rate_index_in_force<'a>(
    rate_index_id: &ReferenceDataId,
    request: InstanceRequest<'a>,
) -> Result<(Version, &'a RateIndexDefinition), CurveInstanceError> {
    supplied_versions(&MasterKey::RateIndex(rate_index_id.clone()), request)
        .filter_map(|(version, definition)| match definition {
            MasterDefinition::RateIndex(index) => Some((version, index.as_ref())),
            _ => None,
        })
        .filter(|(_, index)| index.effective.contains(request.as_of))
        .last()
        .ok_or(CurveInstanceError::Invalid(
            "every rate index a build reads is supplied",
        ))
}

/// The listed contract an overnight index future names, and its rate index: each named by id,
/// at the version the build reads.
#[derive(Debug, Clone, Copy)]
pub(super) struct OvernightFuture<'a> {
    pub future: &'a FuturesDefinition,
    pub future_version: Version,
    pub index: &'a RateIndexDefinition,
    pub index_version: Version,
    /// The last rate the contract settles on.
    pub last_rate: LastRate,
}

impl OvernightFuture<'_> {
    /// Whether a curve starting on `reference_date` gives none of the rates the contract
    /// settles on: the last is observed before it. Its window has then ended, or has only days
    /// off left.
    pub(super) fn has_ended(&self, reference_date: Date) -> bool {
        self.last_rate.observation_date < reference_date
    }
}

/// The contract and rate index of `observable`, checked against it as its commit checked
/// them, since each may have been revised; none where it is no overnight index future.
pub(super) fn overnight_future<'a>(
    observable: &ObservableDefinition,
    request: InstanceRequest<'a>,
) -> Result<Option<OvernightFuture<'a>>, CurveInstanceError> {
    let ObservableKind::OisFuture {
        rate_index_id,
        futures_id,
    } = &observable.kind
    else {
        return Ok(None);
    };
    let supplied = read_by_id(&MasterKey::Futures(futures_id.clone()), request)?;
    let Some((future_version, MasterDefinition::Futures(future))) = supplied else {
        return Err(CurveInstanceError::Invalid(
            "every futures contract a build reads is supplied",
        ));
    };
    let (index_version, index) = rate_index_in_force(rate_index_id, request)?;
    observable
        .check_overnight_contract(future, index)
        .map_err(refused)?;
    let FuturesSettlement::Rate { accrual, .. } = &future.contract.settlement else {
        return Err(CurveInstanceError::Invalid(
            "a rate future settles on a rate",
        ));
    };
    let calendar = resolved_calendar(&index.calendar_id, request)?;
    let last_rate = LastRate::of(accrual, &calendar).map_err(|_| {
        CurveInstanceError::Invalid("a future's rates lie within its index's calendar")
    })?;
    Ok(Some(OvernightFuture {
        future,
        future_version,
        index,
        index_version,
        last_rate,
    }))
}

/// The record `key`, named by id, at the one version the build reads: the one in effect at
/// its cutoff. None where the build is supplied none.
pub(super) fn read_by_id<'a>(
    key: &MasterKey,
    request: InstanceRequest<'a>,
) -> Result<Option<(Version, &'a MasterDefinition)>, CurveInstanceError> {
    let mut supplied = supplied_versions(key, request);
    let read = supplied.next();
    if supplied.next().is_some() {
        return Err(CurveInstanceError::Invalid(
            "a build reads one version of each record named by id",
        ));
    }
    Ok(read)
}

/// Each version of the record `key` the build is supplied, the oldest first.
fn supplied_versions<'a, 'k>(
    key: &'k MasterKey,
    request: InstanceRequest<'a>,
) -> impl Iterator<Item = (Version, &'a MasterDefinition)> + use<'a, 'k> {
    (request.references)
        .range((key.clone(), Version::FIRST)..)
        .take_while(move |((held, _), _)| held == key)
        .map(|((_, version), definition)| (*version, definition))
}

/// Calendar `calendar_id` at the version the build reads.
pub(super) fn calendar_read<'a>(
    calendar_id: &ReferenceDataId,
    request: InstanceRequest<'a>,
) -> Result<(Version, &'a CalendarDefinition), CurveInstanceError> {
    let key = MasterKey::Calendar(calendar_id.clone());
    let (version, definition) = read_by_id(&key, request)?.ok_or(CurveInstanceError::Invalid(
        "every calendar a build reads is supplied",
    ))?;
    match definition {
        MasterDefinition::Calendar(definition) => Ok((version, definition)),
        _ => Err(CurveInstanceError::Invalid(
            "a calendar reference names a calendar",
        )),
    }
}

/// Calendar `calendar_id`, at the version the build reads, ready to take dates on. Its
/// compiled rules must be the ones this build implements: a revision to other rules is
/// never taken on this build's.
pub(super) fn resolved_calendar(
    calendar_id: &ReferenceDataId,
    request: InstanceRequest<'_>,
) -> Result<ResolvedCalendar, CurveInstanceError> {
    let (version, definition) = calendar_read(calendar_id, request)?;
    ResolvedCalendar::new(version, definition).map_err(|reason| match reason {
        crate::calendars::RULES_NOT_IMPLEMENTED => CurveInstanceError::Unsupported {
            kind: "calendar rule version",
            reason,
        },
        reason => CurveInstanceError::Invalid(reason),
    })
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

/// `tenor` from `start`, before its end is adjusted. From a month's last day, a leg with the
/// end-of-month rule ends on one and keeps its periods to them. From any other day a month-end
/// end is a coincidence: keeping to month ends would leave a first period of a few days.
fn tenor_dates(
    start: Date,
    tenor: &Tenor,
    leg: &LegConvention,
) -> Result<UnadjustedDates, CurveInstanceError> {
    let keeps_month_end = start.is_end_of_month();
    let end = match tenor {
        Tenor::Days(days) => start.checked_add_days(i64::from(*days)),
        Tenor::Weeks(weeks) => start.checked_add_days(7 * i64::from(*weeks)),
        Tenor::Months(months) => start.add_months(*months as i32),
        Tenor::Years(years) => start.add_years(*years as i32),
    }
    .map_err(calendar_error)?;
    let end = match tenor {
        Tenor::Months(_) | Tenor::Years(_) if leg.end_of_month && keeps_month_end => {
            end.end_of_month()
        }
        _ => end,
    };
    Ok(UnadjustedDates {
        start,
        end,
        keeps_month_end,
    })
}

/// A rates convention's spot date: its spot lag from the reference date, on its first
/// leg's calendar.
pub(super) fn spot_date(
    convention: &RatesConvention,
    request: InstanceRequest<'_>,
) -> Result<Date, CurveInstanceError> {
    let calendar = resolved_calendar(&first_leg(convention)?.calendar_id, request)?;
    spot_on(
        request.reference_date,
        convention.spot_lag_business_days,
        &calendar,
    )
}

/// The spot date `spot_lag` business days of `calendar` after `reference_date`.
pub(super) fn spot_on(
    reference_date: Date,
    spot_lag: u32,
    calendar: &(impl Calendar + ?Sized),
) -> Result<Date, CurveInstanceError> {
    add_business_days(reference_date, spot_lag as i32, calendar).map_err(calendar_error)
}

/// An instrument's dates as its schedule gives them, and its end on the day it falls.
struct ScheduledDates {
    unadjusted: UnadjustedDates,
    /// A tenor's end, adjusted on the convention's first leg; an explicit end as given.
    end: Date,
}

/// The instrument's dates from the reference date, the convention's spot lag on its first
/// leg's calendar, and the observable's schedule. An end its calendar does not cover, or
/// adjusted back to the start, is refused.
fn scheduled_dates(
    observable: &ObservableDefinition,
    convention: &RatesConvention,
    request: InstanceRequest<'_>,
) -> Result<ScheduledDates, CurveInstanceError> {
    let leg = first_leg(convention)?;
    let calendar = resolved_calendar(&leg.calendar_id, request)?;
    let spot = || {
        spot_on(
            request.reference_date,
            convention.spot_lag_business_days,
            &calendar,
        )
    };
    let after = |start: Date, tenor: &Tenor| {
        let unadjusted = tenor_dates(start, tenor, leg)?;
        Ok::<_, CurveInstanceError>(ScheduledDates {
            unadjusted,
            end: calendar
                .adjust(unadjusted.end, leg.business_day_convention)
                .map_err(calendar_error)?,
        })
    };
    let dates = match &observable.schedule {
        Some(ObservableSchedule::Spot { tenor }) => after(spot()?, tenor)?,
        Some(ObservableSchedule::ForwardStart { start, tenor }) => {
            after(after(spot()?, start)?.end, tenor)?
        }
        Some(ObservableSchedule::Explicit { start, end }) => ScheduledDates {
            unadjusted: UnadjustedDates::between(start.date(), end.date()),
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
    if dates.end <= dates.unadjusted.start {
        return Err(CurveInstanceError::Invalid(
            "an instrument ends after it starts",
        ));
    }
    Ok(dates)
}

/// A deposit's, an FRA's or a repo loan's start and end, on the days they fall.
pub(super) fn instrument_dates(
    observable: &ObservableDefinition,
    convention: &RatesConvention,
    request: InstanceRequest<'_>,
) -> Result<InstrumentDates, CurveInstanceError> {
    let dates = scheduled_dates(observable, convention, request)?;
    Ok(InstrumentDates {
        start: dates.unadjusted.start,
        end: dates.end,
    })
}

/// A swap's dates. A tenor's end is not adjusted, so that the periods rolled back from it
/// reach the start whole; each leg adjusts its own dates.
pub(super) fn swap_dates(
    observable: &ObservableDefinition,
    convention: &RatesConvention,
    request: InstanceRequest<'_>,
) -> Result<UnadjustedDates, CurveInstanceError> {
    Ok(scheduled_dates(observable, convention, request)?.unadjusted)
}

/// An FX convention's spot, from which a curve's forwards are dated on both its calendars.
/// Spot is the spot lag from the reference date, counting only days that are business days
/// on both calendars.
pub(super) struct FxDating {
    calendars: JointCalendar,
    spot: Date,
    is_month_end: bool,
}

impl FxDating {
    /// The dating of convention `fx` on its `base` and `quote` calendars, from
    /// `reference_date`.
    pub(super) fn new(
        fx: &FxConvention,
        base: ResolvedCalendar,
        quote: ResolvedCalendar,
        reference_date: Date,
    ) -> Result<Self, CurveInstanceError> {
        let calendars = JointCalendar::new(vec![Box::new(base), Box::new(quote)]);
        let spot = spot_on(reference_date, fx.spot_lag_business_days, &calendars)?;
        let is_month_end = calendars
            .adjust(spot, BusinessDayConvention::EndOfMonth)
            .map_err(calendar_error)?
            == spot;
        Ok(Self {
            calendars,
            spot,
            is_month_end,
        })
    }

    /// A forward's spot and delivery dates. A spot schedule runs its tenor from spot on
    /// both calendars: days are business days, and weeks, months and years are calendar
    /// periods adjusted modified following, kept at the month's last business day from a
    /// spot on its month's last. An explicit schedule gives both dates, and starts at spot:
    /// points from before spot are refused.
    pub(super) fn dates(
        &self,
        observable: &ObservableDefinition,
    ) -> Result<InstrumentDates, CurveInstanceError> {
        use BusinessDayConvention::{EndOfMonth, ModifiedFollowing};
        let (calendars, spot) = (&self.calendars, self.spot);
        let after_months = |months: i32| {
            let rule = if self.is_month_end {
                EndOfMonth
            } else {
                ModifiedFollowing
            };
            calendars.adjust(spot.add_months(months)?, rule)
        };
        let dates = match &observable.schedule {
            Some(ObservableSchedule::Spot { tenor }) => {
                let end = match tenor {
                    Tenor::Days(days) => add_business_days(spot, *days as i32, calendars),
                    Tenor::Weeks(weeks) => spot
                        .checked_add_days(7 * i64::from(*weeks))
                        .and_then(|date| calendars.adjust(date, ModifiedFollowing)),
                    Tenor::Months(months) => after_months(*months as i32),
                    Tenor::Years(years) => after_months(12 * *years as i32),
                }
                .map_err(calendar_error)?;
                InstrumentDates { start: spot, end }
            }
            Some(ObservableSchedule::Explicit { start, end }) if start.date() == spot => {
                InstrumentDates {
                    start: spot,
                    end: end.date(),
                }
            }
            Some(ObservableSchedule::Explicit { .. }) => {
                return Err(CurveInstanceError::Unsupported {
                    kind: "FX points from before or after spot",
                    reason: "FX points run from spot; earlier and forward-forward points need their own sign and date rules",
                })
            }
            _ => {
                return Err(CurveInstanceError::Invalid(
                    "FX points have a spot or explicit schedule",
                ))
            }
        };
        if dates.end <= dates.start {
            return Err(CurveInstanceError::Invalid(
                "an FX forward delivers after spot",
            ));
        }
        Ok(dates)
    }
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
            let index_calendar = resolved_calendar(&index.calendar_id, request)?;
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
        quote: node.quote()?,
        tolerance: tolerance(node.node)?,
    })
}
