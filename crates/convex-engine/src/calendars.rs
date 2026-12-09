//! A calendar as reference data holds it: a calendar this build compiles in, or a stored
//! holiday table, over the dates its definition covers.

use convex::library::CalendarInput;
use convex::rates::ReferencePin;
use convex_core::calendars::Calendar;
use convex_core::{ConvexError, ConvexResult, Date};

use crate::ports::reference_master::{CalendarDefinition, CalendarRules};

/// How a calendar decides its business days.
enum BusinessDays {
    /// A calendar this build compiles in.
    Compiled(Box<dyn Calendar>),
    /// A stored table, as the library reads it: a capture replays its dates on the same
    /// rule.
    Table(CalendarInput),
}

/// One calendar version, ready to take dates on. A date outside its coverage is refused.
pub(crate) struct ResolvedCalendar {
    pin: ReferencePin,
    business_days: BusinessDays,
    coverage_from: Date,
    coverage_until: Date,
}

impl ResolvedCalendar {
    /// `definition`, the calendar version `pin` names.
    pub(crate) fn new(
        pin: ReferencePin,
        definition: &CalendarDefinition,
    ) -> Result<Self, &'static str> {
        let business_days = match &definition.rules {
            CalendarRules::Compiled { code, .. } => BusinessDays::Compiled(
                crate::pricing_router::calendar_id(*code)
                    .try_to_calendar()
                    .map_err(|_| "a calendar is one this build implements")?,
            ),
            CalendarRules::Holidays {
                weekend_days,
                holidays,
            } => BusinessDays::Table(CalendarInput {
                pin: pin.clone(),
                holidays: holidays.iter().map(|day| day.date()).collect(),
                weekend_days: weekend_days
                    .iter()
                    .map(|day| day.days_from_monday())
                    .collect(),
            }),
        };
        Ok(Self {
            pin,
            business_days,
            coverage_from: definition.coverage_from.date(),
            coverage_until: definition.coverage_until.date(),
        })
    }

    /// The calendar version, as the library pins it.
    pub(crate) fn pin(&self) -> &ReferencePin {
        &self.pin
    }

    /// The library's holiday table from `start` to `end`, both inclusive, a window the
    /// caller has checked the calendar covers. A stored table lists its own holidays in the
    /// window with its own weekend days; a compiled calendar is read day by day, and its
    /// weekends must be Saturday and Sunday.
    pub(crate) fn holiday_table(
        &self,
        start: Date,
        end: Date,
    ) -> Result<CalendarInput, &'static str> {
        match &self.business_days {
            BusinessDays::Compiled(native) => crate::optional_valuation::holiday_table(
                native.as_ref(),
                self.pin.clone(),
                start,
                end,
            )
            .map_err(|_| "a compiled calendar's weekends are Saturday and Sunday"),
            BusinessDays::Table(table) => {
                let first = table.holidays.partition_point(|day| *day < start);
                let last = table.holidays.partition_point(|day| *day <= end);
                Ok(CalendarInput {
                    pin: table.pin.clone(),
                    holidays: table.holidays[first..last].to_vec(),
                    weekend_days: table.weekend_days.clone(),
                })
            }
        }
    }

    /// The rules that decide its business days.
    fn rules(&self) -> &dyn Calendar {
        match &self.business_days {
            BusinessDays::Compiled(native) => native.as_ref(),
            BusinessDays::Table(table) => table,
        }
    }
}

impl Calendar for ResolvedCalendar {
    fn name(&self) -> &'static str {
        self.rules().name()
    }

    fn is_business_day(&self, date: Date) -> bool {
        self.rules().is_business_day(date)
    }

    fn validate_date(&self, date: Date) -> ConvexResult<()> {
        if date < self.coverage_from || date > self.coverage_until {
            return Err(ConvexError::CalendarError {
                reason: format!("calendar {} does not cover {date}", self.pin.id),
            });
        }
        self.rules().validate_date(date)
    }
}
