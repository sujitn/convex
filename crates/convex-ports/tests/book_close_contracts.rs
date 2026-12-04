//! A book's close record: its wire form and what it refuses on its own.

use convex_ports::book_close::BookCloseDefinition;
use convex_ports::reference_master::{MasterDefinition, MasterKey, MasterKind};
use convex_ports::reference_repository::ReferenceError;
use serde_json::{json, Value};

fn record() -> Value {
    json!({
        "book_id": "DESK",
        "close_date": "2026-10-05",
        "basis": "desk_close",
        "taken_by": {"kind": "desk", "subject": "access:3f9a"},
        "book_version": 4,
        "currency": "USD",
        "settlement_date": "2026-10-06",
        "snapshot_ids": ["snapshot-1", "snapshot-2"],
        "curve_versions": [
            {"curve_id": "USD.SOFR", "version": 3},
            {"curve_id": "USD.SOFR", "version": 4},
            {"curve_id": "USD.UST", "version": 1},
        ],
        "positions": [
            {"instrument_id": "BOND-001", "quantity": "1000000", "unit": "face",
             "value": {"status": "valued", "instrument_version": 1,
                       "clean_price_mid": "99.25", "accrued_interest": "1.1956521739130434",
                       "risk": {"kind": "yield", "yield_type": "to_maturity", "yield_mid": "0.0512",
                                "spread": {"spread_type": "z_spread", "bps": "84.5"},
                                "dv01_mid": "0.0712", "cs01_mid": "0.0705",
                                "convexity_mid": "61.2"}}},
            {"instrument_id": "BOND-004", "quantity": "250000", "unit": "face",
             "value": {"status": "valued", "instrument_version": 2,
                       "clean_price_mid": "100.5", "accrued_interest": "0",
                       "risk": {"kind": "discount_margin", "discount_margin_mid": "62.5",
                                "cs01_mid": "0.0451"}}},
            {"instrument_id": "BOND-002", "quantity": "-25", "unit": "units",
             "value": {"status": "unvalued", "reason": {"code": "unsupported_quantity_unit"}}},
            {"instrument_id": "BOND-003", "quantity": "500000", "unit": "face",
             "value": {"status": "unvalued",
                       "reason": {"code": "quote_refused", "detail": "stale"}}},
        ],
        "effective": {"from": "2026-10-05T21:30:00Z", "until": null},
        "provenance": {"source": "book-close", "evidence_reference": "book-close:close-1"},
    })
}

fn definition(value: Value) -> BookCloseDefinition {
    serde_json::from_value(value).unwrap()
}

fn refused(value: Value) -> ReferenceError {
    MasterDefinition::BookClose(Box::new(definition(value)))
        .validate()
        .unwrap_err()
}

#[test]
fn a_close_round_trips_and_is_keyed_by_its_book() {
    let close = definition(record());
    assert_eq!(serde_json::to_value(&close).unwrap(), record());
    assert_eq!(close.taken_at(), close.effective.from);
    let master = MasterDefinition::BookClose(Box::new(close));
    master.validate().unwrap();
    let key = master.key();
    assert_eq!(key.kind(), MasterKind::BookClose);
    assert_eq!(key.storage_key(), "book_close/DESK");
    assert!(matches!(key, MasterKey::BookClose(_)));
    let mut scheduled = record();
    scheduled["taken_by"] = json!({"kind": "schedule"});
    MasterDefinition::BookClose(Box::new(definition(scheduled)))
        .validate()
        .unwrap();
}

/// A close pins the frozen set of its own date, and one without a pin is as it was.
#[test]
fn a_close_pins_a_set_of_its_own_date() {
    let mut pinned = record();
    pinned["market_data_set"] =
        json!({"set_id": "DESK-CLOSE", "business_date": "2026-10-05", "version": 2});
    let close = definition(pinned.clone());
    assert_eq!(serde_json::to_value(&close).unwrap(), pinned);
    MasterDefinition::BookClose(Box::new(close))
        .validate()
        .unwrap();
    pinned["market_data_set"]["business_date"] = json!("2026-10-06");
    assert_eq!(
        refused(pinned),
        ReferenceError::InvalidInput("a close pins a market data set of its own date")
    );
}

#[test]
fn a_close_refuses_unknown_fields() {
    let mut extra = record();
    extra["positions"][0]["value"]["dirty_price"] = json!("100.4456521739130434");
    assert!(serde_json::from_value::<BookCloseDefinition>(extra).is_err());
    let mut unknown = record();
    unknown["basis"] = json!("official");
    assert!(serde_json::from_value::<BookCloseDefinition>(unknown).is_err());
}

/// A close records each valued position's risk, in a yield or a discount margin, and the
/// curve versions its results read; a close without them does not read.
#[test]
fn a_close_requires_its_risk_and_curve_versions() {
    let mut no_risk = record();
    no_risk["positions"][0]["value"]
        .as_object_mut()
        .unwrap()
        .remove("risk");
    assert!(serde_json::from_value::<BookCloseDefinition>(no_risk).is_err());
    let mut no_curves = record();
    no_curves.as_object_mut().unwrap().remove("curve_versions");
    assert!(serde_json::from_value::<BookCloseDefinition>(no_curves).is_err());
    // A spread and a CS01 are each recorded only when the result quoted them.
    let mut no_spread = record();
    let risk = no_spread["positions"][0]["value"]["risk"]
        .as_object_mut()
        .unwrap();
    risk.remove("spread");
    risk.remove("cs01_mid");
    let close = definition(no_spread.clone());
    assert_eq!(serde_json::to_value(&close).unwrap(), no_spread);
    let mut other_spread = record();
    other_spread["positions"][0]["value"]["risk"]["spread"]["spread_type"] = json!("i_spread");
    assert!(serde_json::from_value::<BookCloseDefinition>(other_spread).is_err());
    // A yield to worst reads; a margin without its CS01, or another yield, does not.
    let mut to_worst = record();
    to_worst["positions"][0]["value"]["risk"]["yield_type"] = json!("to_worst");
    let close = definition(to_worst.clone());
    assert_eq!(serde_json::to_value(&close).unwrap(), to_worst);
    let mut no_margin_cs01 = record();
    no_margin_cs01["positions"][1]["value"]["risk"]
        .as_object_mut()
        .unwrap()
        .remove("cs01_mid");
    assert!(serde_json::from_value::<BookCloseDefinition>(no_margin_cs01).is_err());
    let mut to_call = record();
    to_call["positions"][0]["value"]["risk"]["yield_type"] = json!("to_call");
    assert!(serde_json::from_value::<BookCloseDefinition>(to_call).is_err());
}

#[test]
fn a_close_refuses_what_it_cannot_hold() {
    let cases = [
        (
            "none valued",
            "/positions",
            json!([{"instrument_id": "BOND-001", "quantity": "100", "unit": "face",
                    "value": {"status": "unvalued", "reason": {"code": "missing_result"}}}]),
        ),
        (
            "an instrument twice",
            "/positions/1/instrument_id",
            json!("BOND-001"),
        ),
        (
            "a negative dirty price",
            "/positions/0/value/accrued_interest",
            json!("-99.26"),
        ),
        (
            "a negative clean price",
            "/positions/0/value/clean_price_mid",
            json!("-0.01"),
        ),
        (
            "unsorted snapshots",
            "/snapshot_ids",
            json!(["snapshot-2", "snapshot-1"]),
        ),
        ("no snapshot", "/snapshot_ids", json!([])),
        (
            "a curve version twice",
            "/curve_versions/1",
            json!({"curve_id": "USD.SOFR", "version": 3}),
        ),
        (
            "unsorted curve versions",
            "/curve_versions/0/version",
            json!(5),
        ),
        (
            "a retirement",
            "/effective/until",
            json!("2026-10-06T00:00:00Z"),
        ),
        ("an unknown currency", "/currency", json!("XXZ")),
        (
            "a subject with a space",
            "/taken_by/subject",
            json!("a subject"),
        ),
        (
            "a long refusal",
            "/positions/3/value/reason/detail",
            json!("x".repeat(257)),
        ),
    ];
    for (case, pointer, replacement) in cases {
        let mut value = record();
        *value.pointer_mut(pointer).unwrap() = replacement;
        assert!(
            matches!(refused(value), ReferenceError::InvalidInput(_)),
            "{case}"
        );
    }
}
