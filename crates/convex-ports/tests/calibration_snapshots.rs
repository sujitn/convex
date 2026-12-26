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
    content.calibration = Some(capture.into());
    content
}
/// A snapshot holds a calibration capture hashed by its digest, and its wire form
/// verifies.
#[test]
fn a_snapshot_holds_a_calibration_hashed_by_its_digest() {
    let snapshot = MarketSnapshot::new(content(record())).unwrap();
    fixture::assert_identity(&snapshot);
    let wire = snapshot.canonical_bytes().unwrap();
    assert_eq!(
        serde_json::from_slice::<MarketSnapshot>(&wire).unwrap(),
        snapshot
    );
}

/// A snapshot with a capture keeps its id.
#[test]
fn a_captured_snapshot_keeps_its_id() {
    assert_eq!(
        MarketSnapshot::new(content(record()))
            .unwrap()
            .id()
            .as_str(),
        "sha256:8e5a62fa4c35e473608150c6bf946ae35e9531b42fcffb7099e1ed8e40dfcf71"
    );
}

/// A snapshot shares its capture's section, so the digest and what was built from it
/// are computed once; changing the capture drops both.
#[test]
fn a_shared_capture_keeps_its_digest_and_built_value_until_it_changes() {
    let c = content(record());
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
    assert!(MarketSnapshot::new(c.clone()).is_err());
    c.required_curves.push(CurveId::new("P.FITTED").unwrap());
    assert!(MarketSnapshot::new(c).is_ok());
}

#[test]
fn original_bounds_and_identity_pins_apply_to_the_whole_calibration() {
    let original = record();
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
/// A capture names at most so many inputs, the published fixings it reads among them.
#[test]
fn a_capture_names_a_bounded_number_of_inputs() {
    let input = |n: usize| InputVersion {
        kind: SourceId::new("fixing").unwrap(),
        id: SourceId::new(format!("USD.SOFR/{n}")).unwrap(),
        version: fixture::version(1),
    };
    let mut capture = record();
    capture.input_versions = (0..MAX_CALIBRATION_INPUTS).map(input).collect();
    capture.validate().unwrap();
    capture.input_versions.push(input(MAX_CALIBRATION_INPUTS));
    assert!(matches!(
        capture.validate(),
        Err(TraitError::CapacityExceeded)
    ));
}
#[test]
fn schema_metadata_time_resource_and_unknown_field_failures_stay_explicit() {
    let original = record();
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
