//! Calendars as reference data: a calendar this build compiles in, or a stored holiday table,
//! and how a rate index or a rates leg names the calendar its dates fall on.

use convex_core::contracts::{BusinessDate, ModelId, ReferenceDataId, UtcTimestamp, Version};
use serde::ser::SerializeStruct;
use serde::{Deserialize, Serialize, Serializer};

use crate::reference_master::{
    BondCalendar, ConventionSettings, EffectiveInterval, MasterDefinition, MasterKey, MasterRecord,
    ReferenceLookup, ReferencePin, ReferenceProvenance, SUPPORTED_BOND_CALENDAR_RULES,
};
use crate::reference_repository::{ReferenceCommit, ReferenceError};

/// The most holidays a stored table lists, which is the most the library takes.
pub const MAX_CALENDAR_HOLIDAYS: usize = 4_096;

/// A day of the week.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Weekday {
    /// Monday.
    Monday,
    /// Tuesday.
    Tuesday,
    /// Wednesday.
    Wednesday,
    /// Thursday.
    Thursday,
    /// Friday.
    Friday,
    /// Saturday.
    Saturday,
    /// Sunday.
    Sunday,
}

impl Weekday {
    /// Days after Monday, as the library numbers a weekend day.
    pub fn days_from_monday(self) -> u8 {
        self as u8
    }

    /// The day of the week `date` falls on.
    pub fn of(date: BusinessDate) -> Self {
        match date.date().weekday().num_days_from_monday() {
            0 => Self::Monday,
            1 => Self::Tuesday,
            2 => Self::Wednesday,
            3 => Self::Thursday,
            4 => Self::Friday,
            5 => Self::Saturday,
            _ => Self::Sunday,
        }
    }
}

/// How a calendar decides which days are business days.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CalendarRules {
    /// A calendar this build compiles in, under the rules of `rule_version`.
    Compiled {
        /// The compiled calendar.
        code: BondCalendar,
        /// The version of its holiday rules.
        rule_version: ModelId,
    },
    /// A stored holiday table, complete over the calendar's coverage.
    Holidays {
        /// The days every week that are not business days, in week order.
        weekend_days: Vec<Weekday>,
        /// Every other day that is not a business day, in date order.
        holidays: Vec<BusinessDate>,
    },
}

/// Versioned calendar: its rules and the dates they cover.
///
/// A compiled calendar is written as it always was, with `code` and `rule_version` beside the
/// other fields. A stored table writes `weekend_days` and `holidays` in their place, so a
/// calendar recorded before stored tables existed reads and writes back to the same bytes.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(try_from = "CalendarWire")]
pub struct CalendarDefinition {
    /// Internal calendar identity.
    pub calendar_id: ReferenceDataId,
    /// How its business days are decided.
    pub rules: CalendarRules,
    /// First supported date, inclusive.
    pub coverage_from: BusinessDate,
    /// Last supported date, inclusive.
    pub coverage_until: BusinessDate,
    /// Economic validity.
    pub effective: EffectiveInterval,
    /// Source evidence: the source of a stored table's holidays.
    pub provenance: ReferenceProvenance,
}

impl CalendarDefinition {
    /// The calendar it compiles in, or none for a stored table.
    pub fn compiled_code(&self) -> Option<BondCalendar> {
        match self.rules {
            CalendarRules::Compiled { code, .. } => Some(code),
            CalendarRules::Holidays { .. } => None,
        }
    }

    /// Whether its business days come from a stored holiday table.
    pub fn is_stored_table(&self) -> bool {
        matches!(self.rules, CalendarRules::Holidays { .. })
    }

    /// Whether it covers every date from `from` to `until`, both inclusive.
    pub fn covers(&self, from: BusinessDate, until: BusinessDate) -> bool {
        self.coverage_from <= from && until <= self.coverage_until
    }

    /// Refuse compiled rules of a version this build does not implement: an older pin is
    /// never replayed through a changed implementation. A stored table has no rule version.
    pub fn ensure_rules_implemented(&self) -> Result<(), ReferenceError> {
        match &self.rules {
            CalendarRules::Compiled { rule_version, .. }
                if rule_version.as_str() != SUPPORTED_BOND_CALENDAR_RULES =>
            {
                Err(ReferenceError::Unsupported(
                    "calendar rule version is not implemented by this build",
                ))
            }
            _ => Ok(()),
        }
    }

    /// Coverage runs forwards. A stored table lists at most 4,096 holidays, strictly
    /// increasing, inside its coverage and on working days, and at most six weekend days in
    /// week order.
    pub fn validate(&self) -> Result<(), ReferenceError> {
        if self.coverage_from >= self.coverage_until {
            return Err(ReferenceError::InvalidInput("invalid calendar coverage"));
        }
        let CalendarRules::Holidays {
            weekend_days,
            holidays,
        } = &self.rules
        else {
            return Ok(());
        };
        if weekend_days.len() > 6 || !weekend_days.is_sorted_by(|a, b| a < b) {
            return Err(ReferenceError::InvalidInput(
                "a calendar's weekend days are at most six, in week order",
            ));
        }
        if holidays.len() > MAX_CALENDAR_HOLIDAYS {
            return Err(ReferenceError::CapacityExceeded);
        }
        if !holidays.is_sorted_by(|a, b| a < b)
            || holidays
                .iter()
                .any(|day| !self.covers(*day, *day) || weekend_days.contains(&Weekday::of(*day)))
        {
            return Err(ReferenceError::InvalidInput(
                "a calendar's holidays are increasing working days inside its coverage",
            ));
        }
        Ok(())
    }
}

impl Serialize for CalendarDefinition {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut out = serializer.serialize_struct("CalendarDefinition", 7)?;
        out.serialize_field("calendar_id", &self.calendar_id)?;
        match &self.rules {
            CalendarRules::Compiled { code, rule_version } => {
                out.serialize_field("code", code)?;
                out.serialize_field("rule_version", rule_version)?;
            }
            CalendarRules::Holidays {
                weekend_days,
                holidays,
            } => {
                out.serialize_field("weekend_days", weekend_days)?;
                out.serialize_field("holidays", holidays)?;
            }
        }
        out.serialize_field("coverage_from", &self.coverage_from)?;
        out.serialize_field("coverage_until", &self.coverage_until)?;
        out.serialize_field("effective", &self.effective)?;
        out.serialize_field("provenance", &self.provenance)?;
        out.end()
    }
}

/// A calendar as written: one of the two pairs of rule fields.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CalendarWire {
    calendar_id: ReferenceDataId,
    code: Option<BondCalendar>,
    rule_version: Option<ModelId>,
    weekend_days: Option<Vec<Weekday>>,
    holidays: Option<Vec<BusinessDate>>,
    coverage_from: BusinessDate,
    coverage_until: BusinessDate,
    effective: EffectiveInterval,
    provenance: ReferenceProvenance,
}

impl TryFrom<CalendarWire> for CalendarDefinition {
    type Error = &'static str;

    fn try_from(wire: CalendarWire) -> Result<Self, Self::Error> {
        let rules = match (
            wire.code,
            wire.rule_version,
            wire.weekend_days,
            wire.holidays,
        ) {
            (Some(code), Some(rule_version), None, None) => {
                CalendarRules::Compiled { code, rule_version }
            }
            (None, None, Some(weekend_days), Some(holidays)) => CalendarRules::Holidays {
                weekend_days,
                holidays,
            },
            _ => return Err(
                "a calendar has either `code` and `rule_version`, or `weekend_days` and `holidays`",
            ),
        };
        Ok(Self {
            calendar_id: wire.calendar_id,
            rules,
            coverage_from: wire.coverage_from,
            coverage_until: wire.coverage_until,
            effective: wire.effective,
            provenance: wire.provenance,
        })
    }
}

/// How a rate index or a rates leg names the calendar its dates fall on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CalendarReference {
    /// The calendar by id: the version in force at the cutoff is read, so a revision reaches
    /// every record naming it from the revision's effective start.
    InForce(ReferenceDataId),
    /// An exact version, checked against the code it declares. Records stored before
    /// calendars were read at the cutoff name theirs so, and keep that meaning until they
    /// are rewritten; a new record names its calendar by id.
    Exact {
        /// The exact calendar version.
        pin: ReferencePin,
        /// The compiled calendar the record declared that version to be.
        code: BondCalendar,
    },
}

impl CalendarReference {
    /// The calendar named.
    pub fn calendar_id(&self) -> &ReferenceDataId {
        match self {
            Self::InForce(id) => id,
            Self::Exact { pin, .. } => &pin.id,
        }
    }

    /// Whether it names its calendar by id, as every new record does.
    pub fn is_named_by_id(&self) -> bool {
        matches!(self, Self::InForce(_))
    }

    /// Whether `version` of `calendar` is what it reads: the calendar it names, and for an
    /// exact version, that version, the compiled calendar it declared.
    pub fn is_read_as(&self, version: Version, calendar: &CalendarDefinition) -> bool {
        calendar.calendar_id == *self.calendar_id()
            && match self {
                Self::InForce(_) => true,
                Self::Exact { pin, code } => {
                    version == pin.version && calendar.compiled_code() == Some(*code)
                }
            }
    }

    /// The reference as written: `calendar` and, for an exact version, `calendar_code`.
    pub(crate) fn into_fields(self) -> (CalendarField, Option<BondCalendar>) {
        match self {
            Self::InForce(id) => (CalendarField::Id(id), None),
            Self::Exact { pin, code } => (CalendarField::Pin(pin), Some(code)),
        }
    }

    /// The reference `calendar` and `calendar_code` write: an id alone, or an exact version
    /// with its code.
    pub(crate) fn from_fields(
        calendar: CalendarField,
        code: Option<BondCalendar>,
    ) -> Result<Self, &'static str> {
        match (calendar, code) {
            (CalendarField::Id(id), None) => Ok(Self::InForce(id)),
            (CalendarField::Pin(pin), Some(code)) => Ok(Self::Exact { pin, code }),
            _ => Err("a calendar is named by its id alone, or by an exact version with its calendar_code"),
        }
    }
}

impl MasterDefinition {
    /// The calendars it names: a rate index's, and each rates leg's.
    pub fn calendar_references(&self) -> Vec<&CalendarReference> {
        match self {
            Self::RateIndex(index) => vec![&index.calendar],
            Self::Convention(convention) => match &convention.settings {
                ConventionSettings::Rates(rates) => {
                    rates.legs.iter().map(|leg| &leg.calendar).collect()
                }
                ConventionSettings::Bond(_) => Vec::new(),
            },
            _ => Vec::new(),
        }
    }
}

/// Refuse a record in `commit` that names a calendar by id where no version of it, in
/// `commit` or stored, is in force at the record's effective start. `current` reads a
/// stored calendar's newest version, `resource` an exact one.
pub(crate) fn validate_calendar_links(
    commit: &ReferenceCommit,
    current: &mut impl FnMut(&MasterKey) -> Result<Option<MasterRecord>, ReferenceError>,
    resource: &mut impl FnMut(&MasterKey, Version) -> Result<MasterRecord, ReferenceError>,
) -> Result<(), ReferenceError> {
    for record in &commit.master_records {
        let start = record.definition.effective().from;
        for reference in record.definition.calendar_references() {
            if let CalendarReference::InForce(calendar_id) = reference {
                let key = MasterKey::Calendar(calendar_id.clone());
                if !is_in_force(commit, &key, start, current, resource)? {
                    return Err(ReferenceError::InvalidInput(
                        "a calendar named by id is in force from the record's effective start",
                    ));
                }
            }
        }
    }
    Ok(())
}

/// Whether a version of calendar `key`, in `commit` or stored, is in force at `at`.
fn is_in_force(
    commit: &ReferenceCommit,
    key: &MasterKey,
    at: UtcTimestamp,
    current: &mut impl FnMut(&MasterKey) -> Result<Option<MasterRecord>, ReferenceError>,
    resource: &mut impl FnMut(&MasterKey, Version) -> Result<MasterRecord, ReferenceError>,
) -> Result<bool, ReferenceError> {
    let lookup = ReferenceLookup {
        as_of: at,
        known_at: commit.recorded_at,
    };
    let in_force = |record: &MasterRecord| record.is_selectable_at(lookup);
    if commit
        .master_records
        .iter()
        .any(|record| record.definition.key() == *key && in_force(record))
    {
        return Ok(true);
    }
    let Some(newest) = current(key)? else {
        return Ok(false);
    };
    if in_force(&newest) {
        return Ok(true);
    }
    // A calendar is usually in force through its newest version; an older one may start
    // earlier.
    for version in (1..newest.version.get()).rev() {
        let version =
            Version::new(version).map_err(|_| ReferenceError::InvalidInput("invalid version"))?;
        if in_force(&resource(key, version)?) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// A record's `calendar` field as written: an id, or an exact version.
#[derive(Serialize, Deserialize)]
#[serde(untagged)]
pub(crate) enum CalendarField {
    /// The calendar's id.
    Id(ReferenceDataId),
    /// An exact calendar version.
    Pin(ReferencePin),
}
