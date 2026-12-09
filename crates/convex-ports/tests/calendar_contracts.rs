//! A calendar is a compiled calendar or a stored holiday table, written flat, and a rate index
//! or rates leg names its calendar by id; a record stored before either keeps its bytes.
#![allow(clippy::unwrap_used)]

use convex_core::contracts::BusinessDate;
use convex_ports::reference_master::{
    CalendarDefinition, CalendarReference, CalendarRules, LegConvention, MasterDefinition,
    RateIndexDefinition, Weekday, MAX_CALENDAR_HOLIDAYS,
};
use convex_ports::reference_repository::ReferenceError;

const TAIL: &str = r#""coverage_from":"2026-01-01","coverage_until":"2027-12-31","effective":{"from":"2026-01-01T00:00:00Z","until":null},"provenance":{"source":"fixture","evidence_reference":"holiday-list"}}"#;

/// The calendar `rules` writes, as stored bytes.
fn calendar(rules: &str) -> String {
    format!(r#"{{"calendar_id":"usd-holidays",{rules},{TAIL}"#)
}

fn parse(text: &str) -> Result<CalendarDefinition, serde_json::Error> {
    serde_json::from_str(text)
}

fn date(text: &str) -> BusinessDate {
    BusinessDate::parse(text).unwrap()
}

#[test]
fn a_calendar_writes_back_to_the_bytes_it_was_stored_as() {
    let compiled = calendar(r#""code":"sifma","rule_version":"convex-calendar-v1""#);
    let held = parse(&compiled).unwrap();
    assert_eq!(
        held.compiled_code(),
        Some(convex_ports::reference_master::BondCalendar::Sifma)
    );
    assert_eq!(serde_json::to_string(&held).unwrap(), compiled);

    let table = calendar(
        r#""weekend_days":["saturday","sunday"],"holidays":["2026-01-01","2026-07-03","2026-12-25"]"#,
    );
    let held = parse(&table).unwrap();
    assert!(held.is_stored_table());
    assert_eq!(
        held.rules,
        CalendarRules::Holidays {
            weekend_days: vec![Weekday::Saturday, Weekday::Sunday],
            holidays: vec![date("2026-01-01"), date("2026-07-03"), date("2026-12-25")],
        }
    );
    assert_eq!(serde_json::to_string(&held).unwrap(), table);
    held.validate().unwrap();
}

#[test]
fn a_calendar_has_exactly_one_pair_of_rule_fields() {
    for rules in [
        r#""code":"sifma","rule_version":"convex-calendar-v1","weekend_days":[],"holidays":[]"#,
        r#""code":"sifma","weekend_days":[],"holidays":[]"#,
        r#""code":"sifma""#,
        r#""holidays":[]"#,
        r#""weekend_days":["saturday"],"holidays":[],"extra":1"#,
    ] {
        assert!(parse(&calendar(rules)).is_err(), "{rules}");
    }
    assert!(parse(&format!(r#"{{"calendar_id":"usd-holidays",{TAIL}"#)).is_err());
    assert!(parse(&calendar(r#""weekend_days":["funday"],"holidays":[]"#)).is_err());
}

#[test]
fn a_stored_table_lists_increasing_working_day_holidays_inside_its_coverage() {
    let table = |weekend_days: Vec<Weekday>, holidays: Vec<BusinessDate>| {
        let mut held = parse(&calendar(r#""weekend_days":[],"holidays":[]"#)).unwrap();
        held.rules = CalendarRules::Holidays {
            weekend_days,
            holidays,
        };
        held
    };
    let weekend = || vec![Weekday::Saturday, Weekday::Sunday];
    let invalid = |held: CalendarDefinition| {
        assert!(
            matches!(held.validate(), Err(ReferenceError::InvalidInput(_))),
            "{held:?}"
        );
    };
    table(weekend(), vec![date("2026-01-01"), date("2027-12-31")])
        .validate()
        .unwrap();
    // Out of order, repeated, outside coverage, on a weekend day.
    invalid(table(
        weekend(),
        vec![date("2026-07-03"), date("2026-01-01")],
    ));
    invalid(table(
        weekend(),
        vec![date("2026-01-01"), date("2026-01-01")],
    ));
    invalid(table(weekend(), vec![date("2025-12-31")]));
    invalid(table(weekend(), vec![date("2028-01-03")]));
    invalid(table(weekend(), vec![date("2026-01-03")]));
    // Weekend days are at most six, in week order.
    invalid(table(vec![Weekday::Sunday, Weekday::Saturday], vec![]));
    invalid(table(vec![Weekday::Saturday, Weekday::Saturday], vec![]));
    let every_day = vec![
        Weekday::Monday,
        Weekday::Tuesday,
        Weekday::Wednesday,
        Weekday::Thursday,
        Weekday::Friday,
        Weekday::Saturday,
        Weekday::Sunday,
    ];
    invalid(table(every_day, vec![]));
    table(vec![], vec![]).validate().unwrap();

    // At most 4,096 holidays: every day of a wide coverage with no weekend.
    let wide = |count: usize| {
        let start = convex_core::Date::parse("2000-01-01").unwrap();
        let mut held = table(
            vec![],
            (0..count)
                .map(|day| BusinessDate::try_from(start.add_days(day as i64)).unwrap())
                .collect(),
        );
        held.coverage_from = date("2000-01-01");
        held.coverage_until = date("2099-12-31");
        held
    };
    wide(MAX_CALENDAR_HOLIDAYS).validate().unwrap();
    assert!(matches!(
        wide(MAX_CALENDAR_HOLIDAYS + 1).validate(),
        Err(ReferenceError::CapacityExceeded)
    ));
    // A proposal checks the table it would commit.
    assert!(
        MasterDefinition::Calendar(Box::new(wide(MAX_CALENDAR_HOLIDAYS + 1)))
            .validate()
            .is_err()
    );
}

const INDEX_HEAD: &str = r#"{"rate_index_id":"usd-sofr","index_id":"USD-SOFR","currency":"USD","kind":"overnight","fixing_source":"fixture-administrator","#;
const INDEX_TAIL: &str = r#""publication_lag_business_days":1,"publication_utc_seconds":46800,"conventions":{},"effective":{"from":"2026-01-01T00:00:00Z","until":null},"provenance":{"source":"fixture","evidence_reference":"index"}}"#;

#[test]
fn an_index_names_its_calendar_by_id_or_as_it_was_stored() {
    let index = |calendar: &str| format!("{INDEX_HEAD}{calendar},{INDEX_TAIL}");
    let by_id = index(r#""calendar":"usd-holidays""#);
    let held: RateIndexDefinition = serde_json::from_str(&by_id).unwrap();
    assert!(
        matches!(held.calendar, CalendarReference::InForce(ref id) if id.as_str() == "usd-holidays")
    );
    assert_eq!(serde_json::to_string(&held).unwrap(), by_id);

    let stored = index(r#""calendar":{"id":"usd-holidays","version":3},"calendar_code":"sifma""#);
    let held: RateIndexDefinition = serde_json::from_str(&stored).unwrap();
    assert!(
        matches!(&held.calendar, CalendarReference::Exact { pin, .. } if pin.version.get() == 3)
    );
    assert_eq!(serde_json::to_string(&held).unwrap(), stored);

    for refused in [
        r#""calendar":"usd-holidays","calendar_code":"sifma""#,
        r#""calendar":{"id":"usd-holidays","version":3}"#,
    ] {
        assert!(serde_json::from_str::<RateIndexDefinition>(&index(refused)).is_err());
    }
}

#[test]
fn a_leg_names_its_calendar_by_id_or_as_it_was_stored() {
    let leg = |calendar: &str| {
        format!(
            r#"{{"rate":{{"kind":"fixed"}},"frequency":"Annual","day_count":"Act360","business_day_convention":"ModifiedFollowing",{calendar},"payment_lag_business_days":2,"end_of_month":false,"stub":"short_first"}}"#
        )
    };
    for written in [
        leg(r#""calendar":"usd-holidays""#),
        leg(r#""calendar":{"id":"usd-holidays","version":1},"calendar_code":"sifma""#),
    ] {
        let held: LegConvention = serde_json::from_str(&written).unwrap();
        assert_eq!(serde_json::to_string(&held).unwrap(), written);
    }
    assert!(serde_json::from_str::<LegConvention>(&leg(
        r#""calendar":"usd-holidays","calendar_code":"sifma""#
    ))
    .is_err());
}
