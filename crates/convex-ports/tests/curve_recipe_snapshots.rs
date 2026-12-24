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

/// Records of `VIEW`, built on `MIDDLE`, built on `BASE`, and of `OTHER`, built on `BASE` too.
fn chain() -> Vec<SnapshotCurveRecipe> {
    [
        ("VIEW", Some("MIDDLE")),
        ("MIDDLE", Some("BASE")),
        ("BASE", None),
        ("OTHER", Some("BASE")),
    ]
    .map(|(id, dependency)| {
        let mut record = record();
        record.curve_id = CurveId::new(id).unwrap();
        record.recipe["key"]["id"] = id.into();
        record.recipe["dependencies"] = dependency
            .iter()
            .map(|id| serde_json::json!({"id": id, "version": "v1"}))
            .collect();
        record
    })
    .to_vec()
}

/// A valuation reads the curves its own are built on, however far down, each once and in
/// snapshot order, and no other. The lowest one lowers its quality when it is invalid or too
/// old, and ends the window that quality holds in.
#[test]
fn a_lower_curve_lowers_quality_and_ends_its_window() {
    let read = |curves: &[&str]| -> Vec<String> {
        let snapshot = MarketSnapshot::new(content(chain())).unwrap();
        let inputs = snapshot.inputs("BOND-001", curves, &[]);
        inputs.curves().iter().map(|id| id.to_string()).collect()
    };
    assert_eq!(read(&["VIEW"]), ["BASE", "MIDDLE", "VIEW"]);
    assert_eq!(
        read(&["VIEW", "OTHER"]),
        ["BASE", "MIDDLE", "OTHER", "VIEW"]
    );

    let over_base = |change: &dyn Fn(&mut SnapshotCurveRecipe)| {
        let mut records = chain();
        change(&mut records[2]);
        MarketSnapshot::new(content(records)).unwrap()
    };
    let judged =
        |snapshot: &MarketSnapshot| snapshot.judge(&snapshot.inputs("BOND-001", &["VIEW"], &[]));
    let issue = |reason| SnapshotIssue {
        dependency: "curve:BASE".into(),
        reason,
    };
    let invalid = over_base(&|base| base.quality = DataQuality::Invalid);
    let (quality, _) = judged(&invalid);
    assert_eq!(quality.quality, DataQuality::Invalid);
    assert_eq!(quality.issues, [issue(SnapshotIssueKind::Invalid)]);
    assert_eq!(invalid.curve_quality("VIEW"), DataQuality::Invalid);

    let stale = over_base(&|base| base.source_time = fixture::time("2026-10-02T14:59:49Z"));
    let (quality, _) = judged(&stale);
    assert_eq!(quality.quality, DataQuality::Stale);
    assert_eq!(quality.issues, [issue(SnapshotIssueKind::Stale)]);

    // Five seconds old of ten: the others and the quote are as old as the snapshot.
    let ageing = over_base(&|base| base.source_time = fixture::time("2026-10-02T14:59:55Z"));
    let (quality, window) = judged(&ageing);
    assert_eq!(quality.quality, DataQuality::Valid);
    let deadline = fixture::time("2026-10-02T15:00:05Z").datetime();
    assert_eq!(window.until_ms(), Some(deadline.timestamp_millis()));
}

/// Curves built on each other, or on one the snapshot does not hold, are refused when they
/// are built, so judging them only has to end.
#[test]
fn judging_a_curve_ends_whatever_its_recipe_names() {
    let mut records = chain();
    records[2].recipe["dependencies"] = serde_json::json!([{"id": "VIEW", "version": "v1"}]);
    let cyclic = MarketSnapshot::new(content(records)).unwrap();
    assert_eq!(cyclic.inputs("BOND-001", &["VIEW"], &[]).curves().len(), 3);
    let without_base = MarketSnapshot::new(content(chain()[..2].to_vec())).unwrap();
    let inputs = without_base.inputs("BOND-001", &["VIEW"], &[]);
    assert_eq!(inputs.curves().len(), 2);
}

/// A curve the snapshot requires and does not hold is missing for a valuation above it, and
/// hides nothing about the curves between.
#[test]
fn a_missing_lower_curve_is_reported_with_the_curves_above_it() {
    let mut without_base = content(chain());
    without_base.curve_recipes.remove(2);
    without_base.curve_recipes[1].quality = DataQuality::Stale;
    let snapshot = MarketSnapshot::new(without_base).unwrap();
    let quality = snapshot.quality_of(&snapshot.inputs("BOND-001", &["VIEW"], &[]));
    assert_eq!(
        (quality.complete, quality.quality),
        (false, DataQuality::Invalid)
    );
    let issue = |dependency: &str, reason| SnapshotIssue {
        dependency: dependency.into(),
        reason,
    };
    assert_eq!(
        quality.issues,
        [
            issue("curve:BASE", SnapshotIssueKind::MissingCurve),
            issue("curve:MIDDLE", SnapshotIssueKind::Stale),
        ]
    );
}

#[test]
fn record_and_aggregate_bounds_are_shared_with_original_zero_records() {
    let mut r = record();
    r.recipe["source"]["Nodes"] = serde_json::json!(vec![serde_json::json!({}); 4096]);
    assert_eq!(r.input_count(), 4096);
    assert!(MarketSnapshot::new(content(vec![r.clone()])).is_ok());
    let mut inflation = record();
    inflation.recipe["source"] = serde_json::json!({"ZeroCouponInflationSwaps":
        {"published_levels": [{}, {}, {}], "swaps": [{}, {}], "seasonal_factors": [1.0, 1.0]}});
    assert_eq!(inflation.input_count(), 5);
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
fn a_revised_lower_curve_is_another_input() {
    let records = chain();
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
