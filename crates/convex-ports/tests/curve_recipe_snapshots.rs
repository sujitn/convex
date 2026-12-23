#[path = "support/snapshot_fixtures.rs"]
mod fixture;
use convex_core::contracts::*;
use convex_ports::{snapshot::*, TraitError};

fn record() -> SnapshotCurveRecipe {
    SnapshotCurveRecipe {
        schema_version: 1,
        curve_id: CurveId::new("USD-FIXTURE").unwrap(),
        version: fixture::version(7),
        source_time: fixture::time("2026-10-02T15:00:00Z"),
        recorded_at: fixture::time("2026-10-02T15:00:00Z"),
        source: SourceId::new("fixture-source").unwrap(),
        model_id: ModelId::new("fixture-model").unwrap(),
        input_versions: vec![],
        quality: DataQuality::Valid,
        max_age_ms: 10_000,
        recipe: serde_json::json!({"key":{"id":"USD-FIXTURE","version":"actual-string-version"},"source":{"Nodes":[{},{}]}}),
    }
}
fn content(records: Vec<SnapshotCurveRecipe>) -> SnapshotContent {
    let mut c = fixture::content();
    c.curves.clear();
    c.required_curves = records.iter().map(|r| r.curve_id.clone()).collect();
    c.curve_recipes = records;
    c
}

/// A snapshot holds recipes in its frame, and its wire form verifies.
#[test]
fn a_snapshot_holds_recipes() {
    let snapshot = MarketSnapshot::new(content(vec![record()])).unwrap();
    fixture::assert_identity(&snapshot);
    let wire = snapshot.canonical_bytes().unwrap();
    assert_eq!(
        serde_json::from_slice::<MarketSnapshot>(&wire).unwrap(),
        snapshot
    );
}

#[test]
fn record_and_aggregate_bounds_are_shared_with_original_zero_records() {
    let mut r = record();
    r.recipe["source"]["Nodes"] = serde_json::json!(vec![serde_json::json!({}); 4096]);
    assert_eq!(r.input_count(), 4096);
    assert!(MarketSnapshot::new(content(vec![r.clone()])).is_ok());
    let mut extra = record();
    extra.curve_id = CurveId::new("other").unwrap();
    extra.recipe["key"]["id"] = "other".into();
    assert!(matches!(
        MarketSnapshot::new(content(vec![r, extra])),
        Err(TraitError::CapacityExceeded)
    ));
    let records: Vec<_> = (0..64)
        .map(|i| {
            let mut r = record();
            let id = format!("curve.{i}");
            r.curve_id = CurveId::new(&id).unwrap();
            r.recipe["key"]["id"] = id.into();
            r
        })
        .collect();
    let accepted = MarketSnapshot::new(content(records.clone())).unwrap();
    assert_eq!(accepted.content().curve_recipes.len(), 64);
    let mut too_many = content(records);
    too_many.curves.push(fixture::curve());
    assert!(matches!(
        MarketSnapshot::new(too_many),
        Err(TraitError::CapacityExceeded)
    ));
    let mut deep = record();
    let mut payload = serde_json::Value::Null;
    for _ in 0..65 {
        payload = serde_json::json!([payload]);
    }
    deep.recipe["nested"] = payload;
    assert!(matches!(deep.validate(), Err(TraitError::CapacityExceeded)));
    let mut long = record();
    long.recipe["text"] = "a".repeat(8193).into();
    assert!(matches!(long.validate(), Err(TraitError::CapacityExceeded)));
}

/// Content without recipes leaves them out of its wire form, and a recipe record's own
/// schema is checked.
#[test]
fn content_without_recipes_leaves_them_out_and_a_record_schema_is_checked() {
    let zero_curve = fixture::snapshot();
    let wire: serde_json::Value =
        serde_json::from_slice(&zero_curve.canonical_bytes().unwrap()).unwrap();
    assert!(wire["content"].get("curve_recipes").is_none());
    let mut invalid = content(vec![record()]);
    invalid.curve_recipes[0].schema_version = 0;
    assert!(MarketSnapshot::new(invalid).is_err());
}

/// A valuation reads the curves its own are built on: a later revision of one, under the
/// native version its dependant names, is another input, however far down it is. A revision of
/// an unrelated curve is not.
#[test]
fn a_valuation_reads_the_curves_its_own_are_built_on() {
    let built_on = |id: &str, dependencies: &[&str]| {
        let keys = dependencies.iter();
        let keys: Vec<_> = keys
            .map(|id| serde_json::json!({"id": id, "version": "v1"}))
            .collect();
        let mut record = record();
        record.curve_id = CurveId::new(id).unwrap();
        record.recipe["key"]["id"] = id.into();
        record.recipe["dependencies"] = keys.into();
        record
    };
    let records = [
        built_on("VIEW", &["MIDDLE"]),
        built_on("MIDDLE", &["BASE"]),
        built_on("BASE", &[]),
        built_on("OTHER", &["BASE"]),
    ];
    let previous = MarketSnapshot::new(content(records.to_vec())).unwrap();
    for (revised, is_same) in [(0, false), (1, false), (2, false), (3, true)] {
        let mut records = records.clone();
        records[revised].version = fixture::version(8);
        let snapshot = MarketSnapshot::new(content(records.to_vec())).unwrap();
        let same = snapshot.same_inputs(&previous, "BOND-001", &["VIEW"], &[]);
        assert_eq!(same, is_same, "{}", records[revised].curve_id);
    }

    let held = |id: &str| records.iter().find(|held| held.curve_id.as_str() == id);
    let view = records[0].self_and_dependencies(held).unwrap();
    let view: Vec<_> = view.iter().map(|record| record.curve_id.as_str()).collect();
    assert_eq!(view, ["VIEW", "MIDDLE", "BASE"]);
    let without_base = |id: &str| held(id).filter(|_| id != "BASE");
    assert!(records[0].self_and_dependencies(without_base).is_none());
}
