//! The calendars the fixture bonds name, compiled or stored as tables, resolved as the
//! engine reads them.
#![allow(dead_code)] // Suites use different subsets of these calendars.

use std::sync::Arc;

use convex_core::contracts::{
    BusinessDate, ModelId, ReferenceDataId, RequestId, SchemaVersion, UtcTimestamp, Version,
};
use convex_engine::calendars::ResolvedCalendar;
use convex_ports::reference_master::{
    BondCalendar, CalendarDefinition, CalendarRules, EffectiveInterval, MasterChange,
    MasterDefinition, MasterKey, MasterRecord, ReferenceProvenance, Weekday,
    SUPPORTED_BOND_CALENDAR_RULES,
};
use convex_ports::reference_repository::{ReferenceCommand, ReferenceRepository};

/// Revise the fixture bonds' calendar held in `bonds` to `revise` of its version held,
/// committed at `at` under `idempotency_key`.
pub async fn revise_fixture_calendar(
    bonds: &dyn ReferenceRepository,
    idempotency_key: &str,
    at: UtcTimestamp,
    revise: impl FnOnce(&CalendarDefinition) -> CalendarDefinition,
) {
    let key = MasterKey::Calendar(ReferenceDataId::new("fixture-calendar").unwrap());
    let held = bonds.get_master(&key).await.unwrap().unwrap();
    let MasterDefinition::Calendar(definition) = &held.definition else {
        panic!("the fixture calendar")
    };
    let command = ReferenceCommand {
        idempotency_key: RequestId::new(idempotency_key).unwrap(),
        changes: vec![],
        master_changes: vec![MasterChange {
            expected_version: Some(held.version),
            definition: MasterDefinition::Calendar(Arc::new(revise(definition))),
        }],
    };
    bonds.commit(&command, at).await.unwrap();
}

/// Version 1 of calendar `calendar_id`, compiled to `code` and covering 1900 to 2100.
pub fn compiled(calendar_id: &str, code: BondCalendar) -> Arc<ResolvedCalendar> {
    resolved(compiled_definition(calendar_id, code))
}

/// Version 1 of calendar `calendar_id`, a stored table listing the holidays `code` compiles
/// to from 1900 to 2100.
pub fn table(calendar_id: &str, code: BondCalendar) -> Arc<ResolvedCalendar> {
    resolved(as_table(&compiled_definition(calendar_id, code)))
}

/// `definition` with its compiled rules stored as the table of the same dates over its
/// coverage: Saturday and Sunday its weekend, and each other day the rules close listed.
/// A table is returned as it is.
pub fn as_table(definition: &CalendarDefinition) -> CalendarDefinition {
    let CalendarRules::Compiled { code, .. } = &definition.rules else {
        return definition.clone();
    };
    let rules = compiled(definition.calendar_id.as_str(), *code);
    let (from, until) = (
        definition.coverage_from.date(),
        definition.coverage_until.date(),
    );
    let mut holidays = Vec::new();
    let mut day = from;
    while day <= until {
        if day.is_weekday() && !convex_core::calendars::Calendar::is_business_day(&*rules, day) {
            holidays.push(BusinessDate::try_from(day).unwrap());
        }
        day = day.add_days(1);
    }
    let table = CalendarDefinition {
        rules: CalendarRules::Holidays {
            weekend_days: vec![Weekday::Saturday, Weekday::Sunday],
            holidays,
        },
        ..definition.clone()
    };
    table.validate().unwrap();
    table
}

fn resolved(definition: CalendarDefinition) -> Arc<ResolvedCalendar> {
    let record = MasterRecord {
        schema_version: SchemaVersion::V2,
        version: Version::FIRST,
        recorded_at: UtcTimestamp::parse("2000-01-01T00:00:00Z").unwrap(),
        definition: MasterDefinition::Calendar(std::sync::Arc::new(definition)),
    };
    Arc::new(ResolvedCalendar::of(&record).unwrap())
}

fn compiled_definition(calendar_id: &str, code: BondCalendar) -> CalendarDefinition {
    CalendarDefinition {
        calendar_id: convex_core::contracts::ReferenceDataId::new(calendar_id).unwrap(),
        rules: CalendarRules::Compiled {
            code,
            rule_version: ModelId::new(SUPPORTED_BOND_CALENDAR_RULES).unwrap(),
        },
        coverage_from: BusinessDate::parse("1900-01-01").unwrap(),
        coverage_until: BusinessDate::parse("2100-12-31").unwrap(),
        effective: EffectiveInterval {
            from: UtcTimestamp::parse("2000-01-01T00:00:00Z").unwrap(),
            until: None,
        },
        provenance: ReferenceProvenance {
            source: convex_core::contracts::SourceId::new("fixture").unwrap(),
            evidence_reference: "fixture".into(),
        },
    }
}

/// The fixture bonds' calendar, `fixture-calendar`, compiled SIFMA.
pub fn fixture_sifma() -> Arc<ResolvedCalendar> {
    compiled("fixture-calendar", BondCalendar::Sifma)
}

/// The fixture perpetual's own calendar, `fixture-calendar-weekends`, weekends only.
pub fn fixture_weekends() -> Arc<ResolvedCalendar> {
    compiled("fixture-calendar-weekends", BondCalendar::WeekendsOnly)
}

/// The compiled calendar a fixture `bond` names: the perpetual's weekends-only calendar, else
/// SIFMA.
pub fn fixture_calendar_of(
    bond: &convex_ports::reference_data::BondReferenceData,
) -> Arc<ResolvedCalendar> {
    let terms = bond.contractual_terms.as_ref().unwrap();
    if terms.calendar_id.as_str() == "fixture-calendar-weekends" {
        fixture_weekends()
    } else {
        fixture_sifma()
    }
}

/// [`fixture_calendar_of`] stored as a table listing the same holidays.
pub fn fixture_table_of(
    bond: &convex_ports::reference_data::BondReferenceData,
) -> Arc<ResolvedCalendar> {
    let terms = bond.contractual_terms.as_ref().unwrap();
    if terms.calendar_id.as_str() == "fixture-calendar-weekends" {
        table("fixture-calendar-weekends", BondCalendar::WeekendsOnly)
    } else {
        table("fixture-calendar", BondCalendar::Sifma)
    }
}
