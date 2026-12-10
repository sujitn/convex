#[path = "support/snapshot_fixtures.rs"]
mod fixture;
use convex_core::contracts::*;
use convex_ports::{calibration::*, snapshot::*, TraitError};
use serde_json::json;
fn record() -> SnapshotCalibration {
    SnapshotCalibration {
        schema_version: 1,
        graph_id: SourceId::new("graph").unwrap(),
        version: fixture::version(11),
        source_time: fixture::time("2026-10-02T15:00:00Z"),
        recorded_at: fixture::time("2026-10-02T15:00:00Z"),
        source: SourceId::new("original").unwrap(),
        model_id: ModelId::new("model").unwrap(),
        input_versions: vec![],
        quality: DataQuality::Valid,
        max_age_ms: 10_000,
        curves: vec![CalibrationCurvePin {
            curve_id: CurveId::new("USD-FIXTURE").unwrap(),
            definition_version: "original.v1".into(),
            version: fixture::version(7),
        }],
        inputs: json!({"curves":[],"calibration":{"rates":[],"credit":[],"cash":[]}}),
        expected: json!({}),
    }
}
fn content(capture: SnapshotCalibration) -> SnapshotContent {
    let mut content = fixture::content();
    content.curves.clear();
    content.schema_version = 3;
    content.calibration = Some(capture.into());
    content
}
/// A schema-3 identity is SHA-256 over the content's plain serialization.
#[test]
fn calibration_identity_is_the_hash_of_the_plain_content_bytes() {
    fixture::assert_plain_identity(&MarketSnapshot::new(content(record())).unwrap());
}

/// Schemas 4–6 hold a calibration under the sectioned identity, schemas 5 and 6 hashing it
/// by its digest, and the wire form of each verifies.
#[test]
fn the_sectioned_schemas_hold_a_calibration() {
    for schema in [4, 5, SNAPSHOT_SCHEMA] {
        let mut c = content(record());
        c.schema_version = schema;
        let snapshot = MarketSnapshot::new(c).unwrap();
        fixture::assert_sectioned_identity(&snapshot);
        let wire = snapshot.canonical_bytes().unwrap();
        assert_eq!(
            serde_json::from_slice::<MarketSnapshot>(&wire).unwrap(),
            snapshot
        );
    }
}

/// Schema 5 leaves schema 4's identity as it was: these schema 4 contents keep their ids.
#[test]
fn schema_four_ids_are_unchanged_by_schema_five() {
    let mut plain = fixture::content();
    plain.schema_version = 4;
    assert_eq!(
        MarketSnapshot::new(plain).unwrap().id().as_str(),
        "sha256:99dea9658c55cf504db007e95367d8b98b2bf81efb42ee17f6c913432b974fbf"
    );
    let mut captured = content(record());
    captured.schema_version = 4;
    assert_eq!(
        MarketSnapshot::new(captured).unwrap().id().as_str(),
        "sha256:a279cb5c0689fd1ec089a9e4ef645ab341bc521c4bb10dfe10822cf3b8b2a56e"
    );
}

/// A snapshot shares its capture's section, so the digest and what was built from it
/// are computed once; changing the capture drops both.
#[test]
fn a_shared_capture_keeps_its_digest_and_built_value_until_it_changes() {
    let mut c = content(record());
    c.schema_version = SNAPSHOT_SCHEMA;
    let section = c.calibration.clone().unwrap();
    assert_eq!(*section.keep_built(std::sync::Arc::new(7_u8)), 7);
    let snapshot = MarketSnapshot::new(c).unwrap();
    let held = snapshot.content().calibration.as_ref().unwrap();
    assert!(held.ptr_eq(&section));
    assert_eq!(held.built::<u8>().as_deref(), Some(&7));
    // Another type is not what was kept.
    assert!(held.built::<u16>().is_none());
    let mut changed = section.clone();
    changed.make_mut().max_age_ms = 20_000;
    assert!(!changed.ptr_eq(&section));
    assert!(changed.built::<u8>().is_none());
    assert_ne!(changed.digest().unwrap(), section.digest().unwrap());
    // A capture in canonical order keeps its section when normalized; one read out of
    // order is copied into order.
    let mut normalized = section.clone();
    normalized.normalize();
    assert!(normalized.ptr_eq(&section));
    let mut wire = serde_json::to_value(&*section).unwrap();
    let pin = wire["curves"][0].clone();
    let mut later = pin.clone();
    later["curve_id"] = json!("A.EARLIER");
    wire["curves"] = json!([pin, later]);
    let mut out_of_order: SharedCalibration = serde_json::from_value(wire).unwrap();
    let read = out_of_order.clone();
    out_of_order.normalize();
    assert!(!out_of_order.ptr_eq(&read));
    assert_eq!(out_of_order.curves[0].curve_id.as_str(), "A.EARLIER");
}

/// A snapshot requires each curve its capture pins, as it does each recipe's.
#[test]
fn a_snapshot_requires_each_curve_its_capture_pins() {
    let mut capture = record();
    capture.curves.push(CalibrationCurvePin {
        curve_id: CurveId::new("P.FITTED").unwrap(),
        definition_version: "original.v1".into(),
        version: fixture::version(7),
    });
    let mut c = content(capture);
    c.schema_version = SNAPSHOT_SCHEMA;
    assert!(MarketSnapshot::new(c.clone()).is_err());
    c.required_curves.push(CurveId::new("P.FITTED").unwrap());
    assert!(MarketSnapshot::new(c).is_ok());
}

#[test]
fn original_bounds_and_identity_pins_apply_to_the_whole_calibration() {
    let original = record();
    let snapshot = MarketSnapshot::new(content(original.clone())).unwrap();
    assert_eq!(snapshot.content().schema_version, 3);
    let mut c = original.clone();
    c.curves.push(c.curves[0].clone());
    assert!(c.validate().is_err());
    let mut c = original.clone();
    c.curves[0].definition_version = " ".into();
    assert!(c.validate().is_err());
    let mut c = original.clone();
    c.inputs["curves"] = json!([{"source":{"Nodes":vec![json!({});4096]}}]);
    assert!(c.validate().is_ok());
    let mut content = content(c);
    content.curve_recipes = vec![SnapshotCurveRecipe {
        schema_version: 1,
        curve_id: CurveId::new("other").unwrap(),
        version: fixture::version(8),
        source_time: original.source_time,
        recorded_at: original.recorded_at,
        source: original.source,
        model_id: original.model_id,
        input_versions: vec![],
        quality: DataQuality::Valid,
        max_age_ms: 10_000,
        recipe: json!({"key":{"id":"other"},"source":{"Nodes":[{}]}}),
    }];
    assert!(matches!(
        MarketSnapshot::new(content),
        Err(TraitError::CapacityExceeded)
    ));
}
#[test]
fn schema_metadata_time_resource_and_unknown_field_failures_stay_explicit() {
    let original = record();
    let mut c = content(original.clone());
    c.schema_version = 2;
    assert!(MarketSnapshot::new(c).is_err());
    let mut c = original.clone();
    c.schema_version = 2;
    assert!(c.validate().is_err());
    let mut c = original.clone();
    c.recorded_at = fixture::time("2026-10-02T15:00:00.000000001Z");
    assert!(MarketSnapshot::new(content(c)).is_err());
    let mut c = original.clone();
    c.inputs["ignored_text"] = json!("a".repeat(8193));
    assert!(matches!(c.validate(), Err(TraitError::CapacityExceeded)));
    let mut c = original.clone();
    let mut deep = json!({});
    for _ in 0..65 {
        deep = json!([deep]);
    }
    c.expected["deep"] = deep;
    assert!(matches!(c.validate(), Err(TraitError::CapacityExceeded)));
    let mut value = serde_json::to_value(original).unwrap();
    value["silent_default"] = json!(1);
    assert!(serde_json::from_value::<SnapshotCalibration>(value).is_err());
}
