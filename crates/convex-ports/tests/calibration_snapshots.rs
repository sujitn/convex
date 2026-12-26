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
    content.calibrations = vec![capture.into()];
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
        "sha256:2a3da617bbb97b5f631357adf58775153c2f2e4e6d2986bd95494f6328f56a12"
    );
}

/// A capture of graph `graph_id` that holds curve `curve_id` alone.
fn record_of(graph_id: &str, curve_id: &str) -> SnapshotCalibration {
    let mut capture = record();
    capture.graph_id = SourceId::new(graph_id).unwrap();
    capture.curves[0].curve_id = CurveId::new(curve_id).unwrap();
    capture
}

/// Content that holds `captures`, in the order given, and requires each curve they pin.
fn content_of(captures: Vec<SnapshotCalibration>) -> SnapshotContent {
    let mut content = fixture::content();
    content.curves.clear();
    let pinned = captures.iter().flat_map(|capture| &capture.curves);
    let required: std::collections::BTreeSet<_> = pinned.map(|pin| pin.curve_id.clone()).collect();
    content.required_curves = required.into_iter().collect();
    content.calibrations = captures.into_iter().map(Into::into).collect();
    content
}

/// A snapshot holds one capture for each graph, in graph ID order however they are given,
/// and hashes how many there are and each one's digest.
#[test]
fn a_snapshot_holds_a_capture_for_each_graph_in_graph_id_order() {
    let usd = || record_of("USD", "USD-FIXTURE");
    let eur = || record_of("EUR", "EUR-FIXTURE");
    let snapshot = MarketSnapshot::new(content_of(vec![usd(), eur()])).unwrap();
    let held = &snapshot.content().calibrations;
    let graphs: Vec<_> = held.iter().map(|c| c.graph_id.as_str()).collect();
    assert_eq!(graphs, ["EUR", "USD"]);
    fixture::assert_identity(&snapshot);
    let ordered = MarketSnapshot::new(content_of(vec![eur(), usd()])).unwrap();
    assert_eq!(ordered.id(), snapshot.id());
    let wire = snapshot.canonical_bytes().unwrap();
    let read: MarketSnapshot = serde_json::from_slice(&wire).unwrap();
    assert_eq!(read, snapshot);
    // Each curve is judged on the capture that holds it.
    let mut stale = eur();
    stale.quality = DataQuality::Stale;
    let snapshot = MarketSnapshot::new(content_of(vec![usd(), stale])).unwrap();
    assert_eq!(snapshot.curve_quality("EUR-FIXTURE"), DataQuality::Stale);
    assert_eq!(snapshot.curve_quality("USD-FIXTURE"), DataQuality::Valid);
}

/// A graph is captured once, and a curve is held by one capture.
#[test]
fn a_snapshot_refuses_two_captures_of_one_graph_or_one_curve() {
    let refused = |second: SnapshotCalibration| {
        let captures = vec![record_of("USD", "USD-FIXTURE"), second];
        match MarketSnapshot::new(content_of(captures)) {
            Err(TraitError::InvalidInput(reason)) => reason,
            other => panic!("{other:?}"),
        }
    };
    assert_eq!(
        refused(record_of("USD", "EUR-FIXTURE")),
        "duplicate calibration graph"
    );
    assert_eq!(
        refused(record_of("EUR", "USD-FIXTURE")),
        "duplicate/unrequested calibration curve"
    );
}

/// The captures share the snapshot's bounds on curves and on inputs, and hash at most
/// [`MAX_SNAPSHOT_BYTES`] together whatever snapshot holds them.
#[test]
fn a_snapshots_bounds_count_every_capture() {
    let curves = |count: usize| -> Vec<SnapshotCalibration> {
        (0..count)
            .map(|n| record_of(&format!("G{n}"), &format!("C{n}")))
            .collect()
    };
    assert!(MarketSnapshot::new(content_of(curves(MAX_SNAPSHOT_CURVES))).is_ok());
    assert!(matches!(
        MarketSnapshot::new(content_of(curves(MAX_SNAPSHOT_CURVES + 1))),
        Err(TraitError::CapacityExceeded)
    ));
    let with_inputs = |graph_id: &str, count: usize| {
        let mut capture = record_of(graph_id, graph_id);
        capture.inputs["curves"] = json!([{"source": {"Nodes": vec![json!({}); count]}}]);
        capture
    };
    let half = MAX_SNAPSHOT_PILLARS / 2;
    let captures = |last: usize| vec![with_inputs("A", half), with_inputs("B", last)];
    assert!(MarketSnapshot::new(content_of(captures(half))).is_ok());
    assert!(matches!(
        MarketSnapshot::new(content_of(captures(half + 1))),
        Err(TraitError::CapacityExceeded)
    ));

    let hashed = |capture: &SnapshotCalibration| serde_json::to_vec(capture).unwrap().len();
    let sized = |graph_id: &str, bytes: usize| -> SharedCalibration {
        let mut capture = record_of(graph_id, graph_id);
        capture.expected = json!("");
        capture.expected = json!("x".repeat(bytes - hashed(&capture)));
        capture.into()
    };
    let half = MAX_SNAPSHOT_BYTES / 2;
    let is_held = |last| is_within_curve_bounds(0, &[], &[], &[sized("A", half), sized("B", last)]);
    assert!(is_held(half));
    assert!(!is_held(half + 1));
}

/// A snapshot shares its capture's section, so the digest and what was built from it
/// are computed once; changing the capture drops both.
#[test]
fn a_shared_capture_keeps_its_digest_and_built_value_until_it_changes() {
    let c = content(record());
    let section = c.calibrations[0].clone();
    assert_eq!(*section.keep_built(std::sync::Arc::new(7_u8)), 7);
    let snapshot = MarketSnapshot::new(c).unwrap();
    let held = &snapshot.content().calibrations[0];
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
