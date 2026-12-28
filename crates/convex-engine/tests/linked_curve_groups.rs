//! Curve groups built on other groups' curves: each is its own capture, fitted to the bits
//! one group of all their curves gives, and replayed only with the builds it was fitted on.
#[path = "support/rates_fixtures.rs"]
mod rates;

use convex_core::contracts::*;
use convex_engine::calibration_replay::rebuild_captured_curves;
use convex_engine::curve_instances::*;
use convex_engine::market_data_sets::{SetCurves, SetCurvesError};
use convex_ports::calibration::SnapshotCalibration;
use convex_ports::curve_definition::*;
use convex_ports::linked_curve_groups::LinkedGroupError;
use convex_ports::market_data_keys::*;
use convex_ports::quote_event::QuoteUnit;
use convex_ports::reference_master::{MasterChange, MasterDefinition};
use convex_ports::reference_repository::{ReferenceCommand, ReferenceRepository};
use convex_ports::snapshot::{SharedCalibration, SnapshotCurveRecipe};
use rates::*;
use serde_json::{json, Value};

const MORNING: &str = "2026-10-07T10:00:00Z";
const NOON: &str = "2026-10-07T12:00:00Z";

/// `definitions` as group `group_id`, labelled `label` and built at `at` on `upstream`.
fn build(
    rates: &Rates,
    group_id: &str,
    definitions: Vec<CurveDefinition>,
    (label, at): (&str, &str),
    upstream: &[&CurveInstances],
) -> Result<CurveInstances, CurveInstanceError> {
    let build = GroupBuild {
        group_id: Some(group_id),
        label,
        at,
        held: &[],
    };
    let built = build.on(rates, definitions, &joined(upstream))?;
    Ok(built.instances)
}

fn eurusd_rates() -> Rates {
    let mut rates = Rates::new();
    with_eurusd(&mut rates);
    rates
}

/// `fit` with what says which build it is of cut out: each library key's version, which is
/// the build's label, and the instant the build read its fixings at.
fn without_build(mut fit: Value) -> Value {
    fn cut(value: &mut Value) {
        match value {
            Value::Object(members) => {
                if members.contains_key("id") {
                    members.remove("version");
                }
                members.remove("known_at");
                members.values_mut().for_each(cut);
            }
            Value::Array(items) => items.iter_mut().for_each(cut),
            _ => {}
        }
    }
    cut(&mut fit);
    fit
}

/// The paths at which `left` and `right` differ.
fn differences(left: &Value, right: &Value, path: &str) -> Vec<String> {
    match (left, right) {
        (Value::Object(a), Value::Object(b)) if a.keys().eq(b.keys()) => a
            .iter()
            .flat_map(|(name, value)| differences(value, &b[name], &format!("{path}.{name}")))
            .collect(),
        (Value::Array(a), Value::Array(b)) if a.len() == b.len() => (0..a.len())
            .flat_map(|i| differences(&a[i], &b[i], &format!("{path}.{i}")))
            .collect(),
        _ if left == right => vec![],
        _ => vec![format!("{path}: {left} != {right}")],
    }
}

fn replay(captures: &[SharedCalibration], recipes: &[SnapshotCurveRecipe]) -> Result<(), String> {
    let at = time(NOON);
    let rebuilt = rebuild_captured_curves(recipes, captures, at, at);
    rebuilt.map(drop).map_err(|error| error.to_string())
}

/// Three groups, the last on the first two's curves, each built under a label of its own and
/// the last two hours after the first, fit each curve to the bits one group gives.
#[test]
fn three_linked_groups_fit_the_bits_of_one() {
    let rates = eurusd_rates();
    let joint = build_group(&rates, eurusd_group()).unwrap();
    let [usd, eur, under_usd] = eurusd_groups().map(|(_, curves, _)| curves);
    let usd = build(&rates, "USD", usd, ("morning", MORNING), &[]).unwrap();
    let eur = build(&rates, "EUR", eur, ("later", NOON), &[]).unwrap();
    let linked = build(&rates, "EURUSD", under_usd, ("last", NOON), &[&usd, &eur]).unwrap();
    for (built, curve_id) in [(&usd, "D.OIS"), (&eur, "D.ESTR"), (&linked, "D.EURUSD")] {
        let [split, whole] = [built, &joint].map(|b| without_build(fitted(b, curve_id)));
        assert_eq!(differences(&split, &whole, curve_id), [""; 0]);
        assert_eq!(zero_rates(built, curve_id), zero_rates(&joint, curve_id));
    }
    // The capture holds its own curve and names the three it read, each as its build left it.
    let capture = only_capture(&linked);
    let pins: Vec<_> = capture.curves.iter().map(|p| p.curve_id.as_str()).collect();
    assert_eq!(pins, ["D.EURUSD"]);
    let read: Vec<_> = capture
        .upstream_curves
        .iter()
        .map(|read| (read.curve_id.as_str(), read.definition_version.as_str()))
        .collect();
    assert_eq!(
        read,
        [
            ("D.OIS", "morning"),
            ("P.ESTR", "later"),
            ("P.SOFR", "morning")
        ]
    );
    let dependencies = captured_recipe(&linked, "D.EURUSD").curve.dependencies;
    let named: Vec<_> = dependencies
        .iter()
        .map(|key| (key.id.as_str(), key.version.as_str()))
        .collect();
    assert_eq!(
        named,
        [
            ("D.OIS", "morning"),
            ("P.SOFR", "morning"),
            ("P.ESTR", "later")
        ]
    );
    // What it is expected to give lists no curve another group built.
    let expected = &capture.expected;
    assert_eq!(
        expected["build_order"],
        json!([{"id": "D.EURUSD", "version": "last"}])
    );
    assert_eq!(expected["calibrations"].as_array().unwrap().len(), 1);
    let described = expected["result"]["curves"].as_array().unwrap().iter();
    let described: Vec<_> = described
        .map(|curve| &curve["recipe"]["key"]["id"])
        .collect();
    assert_eq!(described, ["D.EURUSD"]);
    let repriced = expected["repricing"].as_array().unwrap();
    // Its two forwards and two basis swaps: the spot node is not repriced.
    assert_eq!(repriced.len(), 4);
    // A snapshot holds the captures in ID order, and rebuilds each curve once.
    let all = joined(&[&linked, &eur, &usd]);
    let rebuilt =
        rebuild_captured_curves(&all.recipes, &all.calibrations, time(NOON), time(NOON)).unwrap();
    let order: Vec<_> = rebuilt
        .build_order
        .iter()
        .map(|key| key.id.as_str())
        .collect();
    assert_eq!(rebuilt.curves.len(), 5);
    assert_eq!(order.len(), 5);
    assert_eq!(order.last(), Some(&"D.EURUSD"));
}

/// `D.GOV`, fitted to no quote but built from two zero rates, and `D.OIS` equal to it.
fn government_and_ois(rates: &mut Rates) -> [CurveDefinition; 2] {
    let nodes = [("t0", "0.03"), ("t50", "0.035")].map(|(point, zero)| {
        let kind = ObservableKind::CurveValue {
            curve_id: CurveId::new("D.GOV").unwrap(),
            measure: CurveValueMeasure::ZeroRate,
        };
        let years = ExactDecimal::parse(&point[1..]).unwrap();
        let schedule = Some(ObservableSchedule::ModelTime { years });
        let key = rates.quote(kind, schedule, None, QuoteUnit::DecimalRate, zero);
        NodeDefinition {
            date_rule: NodeDateRule::ModelTime,
            tolerance: None,
            ..calibrated_node(key.as_str(), point)
        }
    });
    let discount = json!({"kind": "Discount", "collateral_currency": "USD"});
    let government = rate_curve(
        "D.GOV",
        discount.clone(),
        CurveForm::Nodes,
        None,
        nodes.into(),
        &[],
    );
    let view = CurveForm::DiscountEquivalent {
        base: CurveId::new("D.GOV").unwrap(),
    };
    let ois = rate_curve("D.OIS", discount, view, None, vec![], &["D.GOV"]);
    [government, ois]
}

/// A curve is built on none that read a value after its own instant, native or calibrated.
#[test]
fn a_curve_is_not_built_on_one_that_read_a_later_value() {
    let mut rates = Rates::new();
    let [government, ois] = government_and_ois(&mut rates);
    let mut fitted = usd_group().swap_remove(2);
    fitted.depends_on = vec![CurveId::new("D.GOV").unwrap()];
    for value in rates.values.values_mut() {
        value.source_time = time(NOON);
    }
    let government = build(&rates, "GOV", vec![government], ("g", NOON), &[]).unwrap();
    for above in [ois, fitted] {
        let refused = build(&rates, "ABOVE", vec![above], ("a", MORNING), &[&government]);
        assert!(matches!(
            refused,
            Err(CurveInstanceError::Invalid(
                "a build reads no value later than its instant"
            ))
        ));
    }
}

/// A native curve on a native one, and a calibrated curve on that: three groups deep, the
/// capture names only the curve it reads, whose hash covers the one beneath.
#[test]
fn a_capture_reads_a_stored_recipe_with_the_recipes_beneath_it() {
    let mut rates = Rates::new();
    let [government, ois] = government_and_ois(&mut rates);
    let term = usd_group().swap_remove(2);

    let government = build(&rates, "GOV", vec![government], ("g", MORNING), &[]).unwrap();
    let ois = build(&rates, "OIS", vec![ois], ("o", MORNING), &[&government]).unwrap();
    assert_eq!(
        ois.recipes[0].recipe["dependencies"],
        json!([{"id": "D.GOV", "version": "g"}])
    );
    let beneath = [&government, &ois];
    let term = build(&rates, "TERM", vec![term], ("t", NOON), &beneath).unwrap();
    let capture = only_capture(&term);
    let [read] = capture.upstream_curves.as_slice() else {
        panic!("{:?}", capture.upstream_curves);
    };
    assert_eq!(
        (read.curve_id.as_str(), read.definition_version.as_str()),
        ("D.OIS", "o")
    );

    // A new revision of the curve two groups beneath, under its old label, changes the hash.
    let mut recipes = joined(&beneath).recipes;
    replay(&term.calibrations, &recipes).unwrap();
    recipes[0].version = Version::new(2).unwrap();
    let refused = replay(&term.calibrations, &recipes).unwrap_err();
    assert!(
        refused.contains("another build of a curve held with it"),
        "{refused}"
    );
}

/// A capture is replayed only with the builds it was fitted on: one that is missing, or built
/// again under the same label from another quote, is refused, whatever else is held.
#[test]
fn a_capture_is_refused_without_the_builds_it_was_fitted_on() {
    let mut rates = eurusd_rates();
    let [usd, eur, under_usd] = eurusd_groups().map(|(_, curves, _)| curves);
    let build = |rates: &Rates, id, definitions, on: &[&CurveInstances]| {
        build(rates, id, definitions, ("1", NOON), on).unwrap()
    };
    let first = build(&rates, "USD", usd.clone(), &[]);
    let eur = build(&rates, "EUR", eur, &[]);
    let linked = build(&rates, "EURUSD", under_usd, &[&first, &eur]);
    let replay = |captures: &[&CurveInstances]| replay(&joined(captures).calibrations, &[]);
    replay(&[&linked, &first, &eur]).unwrap();
    let refused = replay(&[&linked, &eur]).unwrap_err();
    assert!(refused.contains("a curve not held with it"), "{refused}");

    let two_years = MarketDataKey::new("ois:USD.SOFR:2Y").unwrap();
    let quote = rates.values.get_mut(&two_years).unwrap();
    quote.mid = Some(ExactDecimal::parse("0.0401").unwrap());
    let second = build(&rates, "USD", usd, &[]);
    let refused = replay(&[&linked, &second, &eur]).unwrap_err();
    assert!(
        refused.contains("another build of a curve held with it"),
        "{refused}"
    );

    // Names that no longer say what its recipes read, and captures read from each other.
    let changed = |change: &dyn Fn(&mut SnapshotCalibration)| {
        let mut capture = only_capture(&linked).clone();
        change(capture.make_mut());
        let held = [&first, &eur]
            .map(only_capture)
            .map(SharedCalibration::clone);
        self::replay(&[held.to_vec(), vec![capture]].concat(), &[]).unwrap_err()
    };
    let unnamed = changed(&|capture| drop(capture.upstream_curves.pop()));
    assert!(unnamed.contains("missing"), "{unnamed}");
    let mut circular = first.calibrations[0].clone();
    let read = |curve_id: &str| convex_ports::calibration::UpstreamCurve {
        curve_id: CurveId::new(curve_id).unwrap(),
        ..only_capture(&linked).upstream_curves[0].clone()
    };
    circular.make_mut().upstream_curves = vec![read("D.EURUSD")];
    let captures = [
        vec![circular],
        eur.calibrations.clone(),
        linked.calibrations.clone(),
    ];
    let refused = self::replay(&captures.concat(), &[]).unwrap_err();
    assert!(
        refused.contains("fitted on each other's curves"),
        "{refused}"
    );
}

/// A stored recipe cannot read a captured curve, so a native curve is built on no curve
/// another group's capture holds, and no group builds a curve it also reads.
#[test]
fn a_native_curve_is_not_built_on_another_groups_capture() {
    let rates = Rates::new();
    let mut usd = usd_group();
    usd.truncate(2);
    let built = build(&rates, "USD", usd.clone(), ("1", NOON), &[]).unwrap();
    let view = CurveForm::DiscountEquivalent {
        base: CurveId::new("D.OIS").unwrap(),
    };
    let discount = json!({"kind": "Discount", "collateral_currency": "USD"});
    let view = rate_curve("D.VIEW", discount, view, None, vec![], &["D.OIS"]);
    let refused = build(&rates, "VIEW", vec![view], ("1", NOON), &[&built]);
    assert!(matches!(
        refused,
        Err(CurveInstanceError::Unsupported {
            kind: "native curve over a calibrated curve",
            ..
        })
    ));
    let twice = build(&rates, "AGAIN", usd, ("1", NOON), &[&built]);
    assert!(matches!(
        twice,
        Err(CurveInstanceError::Invalid(
            "a build defines no curve another group built"
        ))
    ));
}

/// A frozen set builds its groups as they were linked when it was frozen. A group that has
/// since come to depend on one the set does not select is refused, naming it, until the set
/// selects it too; and so is one whose upstream group no longer defines a curve it reads.
#[tokio::test]
async fn a_frozen_set_builds_a_group_only_with_those_it_depends_on() {
    let mut rates = Rates::new();
    let [government, ois] = government_and_ois(&mut rates);
    let mut spare = government.clone();
    spare.curve_id = CurveId::new("D.SPARE").unwrap();
    let reference = convex_ext_file::MemoryReferenceRepository::default();
    let commit = |key: &'static str, changes: Vec<MasterChange>, at: &'static str| {
        let command = ReferenceCommand {
            idempotency_key: RequestId::new(key).unwrap(),
            changes: Vec::new(),
            master_changes: changes,
        };
        let reference = &reference;
        async move { reference.commit(&command, time(at)).await.unwrap() }
    };
    let change = |expected: Option<u64>, definition: MasterDefinition| MasterChange {
        expected_version: expected.map(|version| Version::new(version).unwrap()),
        definition,
    };
    let one_group = vec![("OIS", vec![government, ois, spare], &[][..])];
    let first = linked_first_versions(&rates, one_group);
    commit("one-group", first, "2026-10-01T00:00:00Z").await;
    let split = vec![
        change(None, curve_group("GOV", &["D.GOV"], &[])),
        change(Some(1), curve_group("OIS", &["D.OIS"], &["GOV"])),
    ];
    commit("split", split, "2026-10-07T13:00:00Z").await;
    let both = vec![change(Some(1), desk_set(&["OIS", "GOV"]))];
    commit("both", both, "2026-10-07T14:00:00Z").await;
    let emptied = vec![change(Some(1), curve_group("GOV", &["D.SPARE"], &[]))];
    commit("emptied", emptied, "2026-10-07T15:00:00Z").await;

    let built = |frozen_at: &'static str| {
        let (set, image) = frozen_desk_set(&rates, NOON, frozen_at);
        let reference = &reference;
        async move {
            let id = ReferenceDataId::new("OIS").unwrap();
            let curves = SetCurves::read(reference, &set, Version::FIRST, image, &id).await?;
            let built = curves.build(None).await?.instances;
            let ids = built.recipes.iter().map(|r| r.curve_id.to_string());
            Ok::<_, SetCurvesError>(ids.collect::<Vec<_>>())
        }
    };
    let as_one = built("2026-10-07T12:30:00Z").await.unwrap();
    assert_eq!(as_one, ["D.GOV", "D.OIS", "D.SPARE"]);
    let lacking = built("2026-10-07T13:30:00Z").await.unwrap_err();
    assert_eq!(
        lacking.to_string(),
        "the market data set does not select curve group GOV, which OIS depends on"
    );
    assert_eq!(
        built("2026-10-07T14:30:00Z").await.unwrap(),
        ["D.GOV", "D.OIS"]
    );
    assert!(matches!(
        built("2026-10-07T15:30:00Z").await,
        Err(SetCurvesError::Linked(
            LinkedGroupError::CurveNotNamed { .. }
        ))
    ));
}
