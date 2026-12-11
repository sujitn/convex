//! A calendar as reference data holds it: a calendar this build compiles in, or a stored
//! holiday table, over the dates its definition covers.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use convex::library::CalendarInput;
use convex::rates::ReferencePin;
use convex_bonds::types::CalendarId;
use convex_core::calendars::Calendar;
use convex_core::contracts::{BusinessDate, ReferenceDataId, Version};
use convex_core::{ConvexError, ConvexResult, Date};

use crate::ports::reference_master::{
    BondCalendar, CalendarDefinition, CalendarRules, MasterDefinition, MasterRecord, Weekday,
};

/// How a calendar decides its business days.
enum BusinessDays {
    /// A calendar this build compiles in.
    Compiled(Box<dyn Calendar>),
    /// A stored table, as the library reads it: a capture replays its dates on the same
    /// rule.
    Table(CalendarInput),
}

/// One calendar version, ready to take dates on. A date outside its coverage is refused.
pub struct ResolvedCalendar {
    pin: ReferencePin,
    business_days: BusinessDays,
    weekend_days: Vec<Weekday>,
    coverage_from: Date,
    coverage_until: Date,
}

/// One calendar version's days off in one year, over the dates of the year it covers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct YearHolidays {
    /// The first date of the year it covers.
    pub from: BusinessDate,
    /// The last date of the year it covers.
    pub until: BusinessDate,
    /// The days of the week it closes.
    pub weekend_days: Vec<Weekday>,
    /// Its holidays from `from` to `until`, in date order.
    pub holidays: Vec<BusinessDate>,
}

/// Why a calendar version compiled to rules other than this build's is not taken.
pub(crate) const RULES_NOT_IMPLEMENTED: &str =
    "a calendar is compiled to the rules this build implements";

impl ResolvedCalendar {
    /// Version `version` of `definition`, ready to take dates on. Its compiled rules must be
    /// the ones this build implements: a revision to other rules is never taken on this
    /// build's.
    pub(crate) fn new(
        version: Version,
        definition: &CalendarDefinition,
    ) -> Result<Self, &'static str> {
        definition
            .ensure_rules_implemented()
            .map_err(|_| RULES_NOT_IMPLEMENTED)?;
        let pin = ReferencePin {
            id: definition.calendar_id.clone(),
            version,
        };
        let (business_days, weekend_days) = match &definition.rules {
            CalendarRules::Compiled { code, .. } => (
                BusinessDays::Compiled(
                    compiled_calendar(*code)
                        .try_to_calendar()
                        .map_err(|_| "a calendar is one this build implements")?,
                ),
                vec![Weekday::Saturday, Weekday::Sunday],
            ),
            CalendarRules::Holidays {
                weekend_days,
                holidays,
            } => (
                BusinessDays::Table(CalendarInput {
                    pin: pin.clone(),
                    holidays: holidays.iter().map(|day| day.date()).collect(),
                    weekend_days: weekend_days
                        .iter()
                        .map(|day| day.days_from_monday())
                        .collect(),
                }),
                weekend_days.clone(),
            ),
        };
        Ok(Self {
            pin,
            business_days,
            weekend_days,
            coverage_from: definition.coverage_from.date(),
            coverage_until: definition.coverage_until.date(),
        })
    }

    /// The calendar version `record` holds, ready to take dates on.
    pub fn of(record: &MasterRecord) -> Result<Self, &'static str> {
        let MasterDefinition::Calendar(definition) = &record.definition else {
            return Err("a calendar reference names a calendar");
        };
        Self::new(record.version, definition)
    }

    /// The calendar version, as the library pins it.
    pub fn pin(&self) -> &ReferencePin {
        &self.pin
    }

    /// The first date it covers.
    pub fn coverage_from(&self) -> Date {
        self.coverage_from
    }

    /// The last date it covers.
    pub fn coverage_until(&self) -> Date {
        self.coverage_until
    }

    /// Whether it covers every date from `start` to `end`.
    pub fn covers(&self, start: Date, end: Date) -> bool {
        self.coverage_from <= start && end <= self.coverage_until
    }

    /// Its weekend days and its holidays in `year`, over the dates of the year it covers: a
    /// stored table's holidays as listed and a compiled calendar's read day by day. `None`
    /// when it covers no date of the year. A compiled calendar whose holiday data does not
    /// reach the year is refused, never read as having none.
    pub fn holidays_in(&self, year: i32) -> Result<Option<YearHolidays>, &'static str> {
        let Ok(year_start) = Date::from_ymd(year, 1, 1) else {
            return Ok(None);
        };
        let from = year_start.max(self.coverage_from);
        let until = year_start.end_of_year().min(self.coverage_until);
        if from > until {
            return Ok(None);
        }
        for day in [from, until] {
            self.validate_date(day)
                .map_err(|_| "a calendar's holiday data does not reach the year")?;
        }
        let business_date = |day: Date| {
            BusinessDate::try_from(day).map_err(|_| "a calendar covers years 1 to 9999")
        };
        let holidays = self
            .holiday_table(from, until)?
            .holidays
            .into_iter()
            .filter(|day| (from..=until).contains(day))
            .map(business_date)
            .collect::<Result<_, _>>()?;
        Ok(Some(YearHolidays {
            from: business_date(from)?,
            until: business_date(until)?,
            weekend_days: self.weekend_days.clone(),
            holidays,
        }))
    }

    /// The library's holiday table for dates from `start` to `end`, both inclusive, a window
    /// it must cover. A stored table is passed whole, every holiday and its own weekend
    /// days, so a date walk that leaves the window reads the days the table closes; a
    /// compiled calendar is read day by day over the window, and its weekends must be
    /// Saturday and Sunday.
    pub(crate) fn holiday_table(
        &self,
        start: Date,
        end: Date,
    ) -> Result<CalendarInput, &'static str> {
        if !self.covers(start, end) {
            return Err("a calendar's coverage does not span the bond's life");
        }
        let native = match &self.business_days {
            BusinessDays::Compiled(native) => native.as_ref(),
            BusinessDays::Table(table) => return Ok(table.clone()),
        };
        let mut holidays = Vec::new();
        let mut date = start;
        while date <= end {
            let is_weekend = date.weekday().num_days_from_monday() >= 5;
            if is_weekend && native.is_business_day(date) {
                return Err("a compiled calendar's weekends are Saturday and Sunday");
            }
            if !is_weekend && !native.is_business_day(date) {
                holidays.push(date);
            }
            date = date.add_days(1);
        }
        Ok(CalendarInput {
            pin: self.pin.clone(),
            holidays,
            weekend_days: vec![5, 6],
        })
    }

    /// The rules that decide its business days.
    fn rules(&self) -> &dyn Calendar {
        match &self.business_days {
            BusinessDays::Compiled(native) => native.as_ref(),
            BusinessDays::Table(table) => table,
        }
    }
}

impl std::fmt::Debug for ResolvedCalendar {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResolvedCalendar")
            .field("pin", &self.pin)
            .field("coverage_from", &self.coverage_from)
            .field("coverage_until", &self.coverage_until)
            .finish_non_exhaustive()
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

/// The most calendar versions [`ResolvedCalendars`] holds; past it, it starts again.
const MAX_RESOLVED_CALENDARS: usize = 256;

/// Calendar versions resolved once and shared by every bond that reads one, across the
/// valuations of one valuator. A version is reused only for the definition it was resolved
/// from, so a snapshot from another store never takes another's calendar.
#[derive(Debug, Default)]
pub struct ResolvedCalendars(Mutex<HashMap<(ReferenceDataId, Version), CalendarEntry>>);

#[derive(Debug)]
struct CalendarEntry {
    definition: Arc<CalendarDefinition>,
    calendar: Arc<ResolvedCalendar>,
}

impl CalendarEntry {
    /// Whether it was resolved from `definition`: the same shared definition, as every bond
    /// read on one version holds, or an equal one.
    fn is_of(&self, definition: &Arc<CalendarDefinition>) -> bool {
        Arc::ptr_eq(&self.definition, definition) || self.definition == *definition
    }
}

impl ResolvedCalendars {
    /// The calendar version `record` holds, resolved on its first read.
    pub fn of(&self, record: &MasterRecord) -> Result<Arc<ResolvedCalendar>, &'static str> {
        let MasterDefinition::Calendar(definition) = &record.definition else {
            return Err("a calendar reference names a calendar");
        };
        let key = (definition.calendar_id.clone(), record.version);
        let mut held = self
            .0
            .lock()
            .map_err(|_| "the resolved calendars were poisoned")?;
        if let Some(entry) = held.get(&key).filter(|entry| entry.is_of(definition)) {
            return Ok(entry.calendar.clone());
        }
        let calendar = Arc::new(ResolvedCalendar::of(record)?);
        if held.len() >= MAX_RESOLVED_CALENDARS {
            held.clear();
        }
        held.insert(
            key,
            CalendarEntry {
                definition: definition.clone(),
                calendar: calendar.clone(),
            },
        );
        Ok(calendar)
    }
}

/// The calendar this build compiles in for `code`.
pub(crate) fn compiled_calendar(code: BondCalendar) -> CalendarId {
    match code {
        BondCalendar::WeekendsOnly => CalendarId::weekend_only(),
        BondCalendar::Sifma => CalendarId::sifma(),
        BondCalendar::Target2 => CalendarId::target2(),
    }
}

/// Calendar `calendar_id`, version 1, decided by `rules` from 1900 to 2100.
#[cfg(test)]
fn record_for_test(calendar_id: &str, rules: CalendarRules) -> MasterRecord {
    use crate::ports::reference_master::{EffectiveInterval, ReferenceProvenance};
    use convex_core::contracts::{BusinessDate, SchemaVersion, SourceId, UtcTimestamp};
    let definition = CalendarDefinition {
        calendar_id: ReferenceDataId::new(calendar_id).expect("calendar id"),
        rules,
        coverage_from: BusinessDate::parse("1900-01-01").expect("date"),
        coverage_until: BusinessDate::parse("2100-12-31").expect("date"),
        effective: EffectiveInterval {
            from: UtcTimestamp::parse("2000-01-01T00:00:00Z").expect("time"),
            until: None,
        },
        provenance: ReferenceProvenance {
            source: SourceId::new("fixture").expect("source"),
            evidence_reference: "fixture".into(),
        },
    };
    definition.validate().expect("calendar definition");
    MasterRecord {
        schema_version: SchemaVersion::V2,
        version: Version::FIRST,
        recorded_at: UtcTimestamp::parse("2000-01-01T00:00:00Z").expect("time"),
        definition: MasterDefinition::Calendar(std::sync::Arc::new(definition)),
    }
}

/// Compiled `code` as calendar `calendar_id`, version 1, covering 1900 to 2100.
#[cfg(test)]
fn compiled_record_for_test(calendar_id: &str, code: BondCalendar) -> MasterRecord {
    let rule_version = convex_core::contracts::ModelId::new(
        crate::ports::reference_master::SUPPORTED_BOND_CALENDAR_RULES,
    )
    .expect("rule version");
    record_for_test(calendar_id, CalendarRules::Compiled { code, rule_version })
}

/// Compiled `code` as calendar `calendar_id`, version 1, covering 1900 to 2100.
#[cfg(test)]
pub(crate) fn compiled_for_test(calendar_id: &str, code: BondCalendar) -> ResolvedCalendar {
    ResolvedCalendar::of(&compiled_record_for_test(calendar_id, code)).expect("compiled calendar")
}

/// SIFMA under the name the library compiles it by, `SIFMA`, so a lookup by a bond's label
/// would read compiled SIFMA: compiled, or stored as a table of the same holidays with each
/// of `added` closed too.
#[cfg(test)]
pub(crate) fn named_sifma(form: NamedSifma) -> MasterRecord {
    use crate::ports::reference_master::Weekday;
    use convex_core::contracts::BusinessDate;
    let compiled = compiled_record_for_test(CalendarId::SIFMA, BondCalendar::Sifma);
    let added = match form {
        NamedSifma::Compiled => return compiled,
        NamedSifma::Table => None,
        NamedSifma::TableClosing(day) => Some(day),
    };
    let MasterDefinition::Calendar(definition) = &compiled.definition else {
        unreachable!("a calendar record");
    };
    let listed = ResolvedCalendar::of(&compiled)
        .expect("compiled SIFMA")
        .holiday_table(
            definition.coverage_from.date(),
            definition.coverage_until.date(),
        )
        .expect("SIFMA's holidays");
    let mut holidays: Vec<BusinessDate> = listed
        .holidays
        .into_iter()
        .chain(added)
        .map(|day| BusinessDate::try_from(day).expect("holiday"))
        .collect();
    holidays.sort();
    let rules = CalendarRules::Holidays {
        weekend_days: vec![Weekday::Saturday, Weekday::Sunday],
        holidays,
    };
    record_for_test(CalendarId::SIFMA, rules)
}

/// `bond` naming calendar `SIFMA`, as its floating index does too.
#[cfg(test)]
pub(crate) fn naming_sifma(
    mut bond: crate::ports::reference_data::BondReferenceData,
) -> crate::ports::reference_data::BondReferenceData {
    let terms = bond.contractual_terms.as_mut().expect("contractual terms");
    terms.calendar_id = ReferenceDataId::new(CalendarId::SIFMA).expect("calendar id");
    bond
}

/// How [`named_sifma`] holds SIFMA.
#[cfg(test)]
#[derive(Clone, Copy)]
pub(crate) enum NamedSifma {
    /// The compiled calendar.
    Compiled,
    /// A stored table of its holidays.
    Table,
    /// A stored table of its holidays and one more.
    TableClosing(Date),
}

/// The guard that a product takes its dates from the calendar it is given, never from its
/// label: under [`named_sifma`], a table of SIFMA's holidays gives the payment dates
/// `payment_dates` lists on compiled SIFMA, and closing the first of them after `after`
/// moves that one payment to the next business day and nothing else.
#[cfg(test)]
pub(crate) fn assert_payment_dates_follow_named_sifma(
    after: Date,
    payment_dates: impl Fn(MasterRecord) -> Vec<Date>,
) {
    assert!(
        CalendarId::sifma().try_to_calendar().is_ok(),
        "the label resolves by name, so a surviving lookup would read compiled SIFMA"
    );
    let compiled = payment_dates(named_sifma(NamedSifma::Compiled));
    assert_eq!(payment_dates(named_sifma(NamedSifma::Table)), compiled);
    let closed = *compiled
        .iter()
        .find(|day| **day > after)
        .expect("a payment after settlement");
    let closing = named_sifma(NamedSifma::TableClosing(closed));
    let calendar = ResolvedCalendar::of(&closing).expect("SIFMA closing one more day");
    let moved_to = calendar.next_business_day(closed);
    let expected: Vec<Date> = compiled
        .iter()
        .map(|day| if *day == closed { moved_to } else { *day })
        .collect();
    assert_eq!(payment_dates(closing), expected, "closing {closed}");
}

/// Compiled SIFMA as the fixture bonds' calendar, `fixture-calendar`.
#[cfg(test)]
pub(crate) fn fixture_sifma() -> Arc<ResolvedCalendar> {
    static CALENDAR: std::sync::OnceLock<Arc<ResolvedCalendar>> = std::sync::OnceLock::new();
    CALENDAR
        .get_or_init(|| Arc::new(compiled_for_test("fixture-calendar", BondCalendar::Sifma)))
        .clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_compiled_calendar_reads_a_year_its_holiday_data_reaches_and_refuses_one_it_does_not() {
        let sifma = compiled_for_test("SIFMA-TEST", BondCalendar::Sifma);
        let year = sifma.holidays_in(2026).unwrap().expect("covered");
        let independence_day = BusinessDate::parse("2026-07-03").unwrap();
        assert!(year.holidays.contains(&independence_day));
        assert_eq!(year.weekend_days, [Weekday::Saturday, Weekday::Sunday]);
        // Covered by the definition, but before the compiled holiday data begins.
        assert!(sifma.holidays_in(1950).is_err());
        assert_eq!(sifma.holidays_in(2101).unwrap(), None);
    }
}
