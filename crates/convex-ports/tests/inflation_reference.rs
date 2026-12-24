//! Inflation indices, their published levels and swap conventions, each checked on its own.
use convex_core::contracts::*;
use convex_core::ids::YearMonth;
use convex_ports::inflation_reference::*;
use convex_ports::reference_master::*;
use convex_ports::reference_repository::ReferenceError;
use serde_json::{json, Value};

#[path = "support/inflation_resources.rs"]
mod inflation_resources;
use inflation_resources::{cpi_level, cpi_resources};

fn time(value: &str) -> UtcTimestamp {
    UtcTimestamp::parse(value).unwrap()
}

fn effective(from: &str) -> Value {
    json!({"from": from, "until": null})
}

/// The CPI resource of `kind`.
fn cpi(kind: &str) -> Value {
    cpi_resources("rates-feed", "interpolated")
        .into_iter()
        .map(|mut change| change["definition"].take())
        .find(|definition| definition["kind"] == kind)
        .unwrap()
}

fn index() -> Value {
    cpi("inflation_index")
}

fn level() -> Value {
    cpi_level(2026, 9, "330.000", "2026-10-14T12:30:00Z")["definition"].take()
}

fn convention() -> Value {
    cpi("convention")
}

fn decoded(value: &Value) -> MasterDefinition {
    serde_json::from_value(value.clone()).unwrap()
}

/// `value` with one field of its definition replaced.
fn with(mut value: Value, pointer: &str, field: Value) -> Value {
    *value
        .pointer_mut(&format!("/definition/{pointer}"))
        .unwrap() = field;
    value
}

#[track_caller]
fn refused(value: Value) -> &'static str {
    match decoded(&value).validate() {
        Err(ReferenceError::InvalidInput(reason)) => reason,
        other => panic!("not refused: {other:?}"),
    }
}

#[test]
fn each_record_reads_and_writes_the_same_json() {
    for value in [index(), level(), convention()] {
        let definition = decoded(&value);
        definition.validate().unwrap();
        assert_eq!(serde_json::to_value(&definition).unwrap(), value);
    }
}

#[test]
fn a_level_is_keyed_by_its_index_and_month() {
    let key = decoded(&level()).key();
    let expected = MasterKey::InflationIndexLevel(InflationIndexMonth {
        index_id: IndexId::new("US.CPI").unwrap(),
        month: YearMonth::new(2026, 9),
    });
    assert_eq!(key, expected);
    assert_eq!(key.storage_key(), "inflation_index_level/US.CPI|2026-09");
    assert_eq!(
        decoded(&index()).key().storage_key(),
        "inflation_index/US.CPI"
    );
}

#[test]
fn a_level_is_positive_and_published_after_its_month() {
    for (pointer, value, reason) in [
        ("level", json!("0"), "above 0"),
        ("level", json!("-330"), "above 0"),
        ("level", json!("1000000000000.1"), "at most 10^12"),
        ("month", json!({"year": 2026, "month": 13}), "1900 to 2200"),
        ("month", json!({"year": 1899, "month": 12}), "1900 to 2200"),
        // Not before October.
        (
            "effective",
            effective("2026-09-30T23:59:59Z"),
            "after its month has ended",
        ),
    ] {
        let refused = refused(with(level(), pointer, value.clone()));
        assert!(refused.contains(reason), "{pointer} {value}: {refused}");
    }
    for (pointer, value) in [
        ("level", json!("1000000000000")),
        ("effective", effective("2026-10-01T00:00:00Z")),
    ] {
        decoded(&with(level(), pointer, value)).validate().unwrap();
    }
    assert!(decoded(&with(level(), "base_period", json!("")))
        .validate()
        .is_err());
}

#[test]
fn an_index_and_a_convention_stay_in_their_bounds() {
    for day in [0, 32] {
        assert!(refused(with(index(), "publication_due_day", json!(day))).contains("1 to 31"));
    }
    for (field, value) in [
        ("spot_lag_business_days", 6),
        ("observation_lag_months", 13),
    ] {
        let pointer = format!("settings/inflation_swap/{field}");
        assert!(refused(with(convention(), &pointer, json!(value))).contains("at most"));
    }
    // A misspelled setting is refused, not read as another kind of convention.
    let misspelled = with(
        convention(),
        "settings",
        json!({"inflation_swap": {"index_id": "US.CPI"}}),
    );
    let error = serde_json::from_value::<MasterDefinition>(misspelled).unwrap_err();
    assert!(
        error.to_string().contains("spot_lag_business_days"),
        "{error}"
    );
}

/// A month's level is due by the index's day of the next month, or that month's last day.
#[test]
fn the_latest_due_month_follows_the_publication_day() {
    let latest = |day: u32, date: &str| {
        let MasterDefinition::InflationIndex(index) =
            decoded(&with(index(), "publication_due_day", json!(day)))
        else {
            unreachable!()
        };
        let date = convex_core::Date::from(time(date).datetime().date_naive());
        index.latest_due_month(date).to_string()
    };
    for (day, date, month) in [
        (15, "2026-12-15T00:00:00Z", "2026-10"),
        (15, "2026-12-16T00:00:00Z", "2026-11"),
        (15, "2027-01-16T00:00:00Z", "2026-12"),
        (31, "2027-02-28T00:00:00Z", "2026-12"),
        (31, "2027-03-01T00:00:00Z", "2027-01"),
        (1, "2027-03-01T00:00:00Z", "2027-01"),
        (1, "2027-03-02T00:00:00Z", "2027-02"),
    ] {
        assert_eq!(latest(day, date), month, "due on day {day}, read on {date}");
    }
}
