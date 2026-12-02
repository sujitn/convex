//! A curve built from its definition and a set of supplied values is the stored recipe it
//! replaces: the same canonical recipe, and the same curve under every query.
#[path = "../../convex-ports/tests/support/snapshot_fixtures.rs"]
mod fixture;
#[path = "support/curve_replay.rs"]
mod support;

use std::collections::BTreeMap;

use convex_core::contracts::*;
use convex_core::Date;
use convex_curves::contracts::*;
use convex_engine::curve_instances::*;
use convex_ports::curve_definition::*;
use convex_ports::market_data_keys::*;
use convex_ports::quote_event::QuoteUnit as PortsUnit;
use convex_ports::reference_master::*;
use serde_json::{json, Value};

fn time(value: &str) -> UtcTimestamp {
    UtcTimestamp::parse(value).unwrap()
}

fn provenance() -> ReferenceProvenance {
    ReferenceProvenance {
        source: SourceId::new("fixture").unwrap(),
        evidence_reference: "golden".into(),
    }
}

fn ports_unit(unit: QuoteUnit) -> PortsUnit {
    match unit {
        QuoteUnit::DecimalRate => PortsUnit::DecimalRate,
        QuoteUnit::PercentRate => PortsUnit::PercentRate,
        QuoteUnit::BasisPoints => PortsUnit::SpreadBasisPoints,
        QuoteUnit::DiscountFactor => PortsUnit::DiscountFactor,
        QuoteUnit::SurvivalProbability => PortsUnit::SurvivalProbability,
        other => panic!("no curve value takes {other:?}"),
    }
}

fn measure(representation: CurveRepresentation) -> (CurveValueMeasure, &'static str) {
    match representation {
        CurveRepresentation::DiscountFactors => {
            (CurveValueMeasure::DiscountFactor, "discount_factor")
        }
        CurveRepresentation::ZeroRates { .. } => (CurveValueMeasure::ZeroRate, "zero_rate"),
        CurveRepresentation::SurvivalProbabilities => (
            CurveValueMeasure::SurvivalProbability,
            "survival_probability",
        ),
        CurveRepresentation::IssuerSpreads => (CurveValueMeasure::ZeroSpread, "zero_spread"),
        CurveRepresentation::HazardRates => panic!("no curve value is a hazard rate"),
    }
}

/// An exact decimal holding a binary64's shortest round-trip text.
fn exact(value: f64) -> ExactDecimal {
    ExactDecimal::parse(&format!("{value}")).unwrap()
}

/// One stored recipe, taken apart into what a desk would configure: a definition, one
/// curve value key per node, and that day's values.
struct Taken {
    definition: CurveDefinition,
    observables: BTreeMap<MarketDataKey, ObservableDefinition>,
    values: BTreeMap<MarketDataKey, ResolvedObservation>,
}

/// Take a supplied-value recipe apart. A model-time pillar reads a key at that model
/// time. A dated pillar reads the upstream system's pillar `t{n}`, its n-th, placed on
/// the explicit date it is published for. A discount factor or survival probability of
/// 1 at time zero is the definition's origin.
fn take(recipe: &Value) -> Taken {
    let parsed: CurveRecipe = serde_json::from_value(recipe.clone()).unwrap();
    let curve = parsed.key.id.clone();
    let (measure, token) = match parsed.source {
        CurveSource::ContinuousZeroSpread { .. } => (CurveValueMeasure::ZeroSpread, "zero_spread"),
        _ => measure(parsed.representation),
    };
    let (form, nodes) = match &parsed.source {
        CurveSource::Nodes(nodes) => (CurveForm::Nodes, nodes.clone()),
        CurveSource::FlatForward { nodes } => (CurveForm::FlatForward, nodes.clone()),
        CurveSource::MonotoneConvex { nodes } => (CurveForm::MonotoneConvex, nodes.clone()),
        CurveSource::PiecewiseConstant { nodes } => (CurveForm::PiecewiseConstant, nodes.clone()),
        CurveSource::DiscountEquivalent { base } => (
            CurveForm::DiscountEquivalent {
                base: CurveId::new(&base.id).unwrap(),
            },
            vec![],
        ),
        CurveSource::OvernightProjection { discount, .. } => (
            CurveForm::OvernightProjection {
                discount: CurveId::new(&discount.id).unwrap(),
            },
            vec![],
        ),
        CurveSource::ContinuousZeroSpread { base, spread } => (
            CurveForm::ZeroSpread {
                base: CurveId::new(&base.id).unwrap(),
            },
            vec![CurveNode {
                pillar: CurvePoint::Tenor(0.0),
                quote: *spread,
            }],
        ),
        other => panic!("not a supplied-value fixture: {other:?}"),
    };
    let mut nodes = nodes.into_iter().peekable();
    let origin = match nodes.peek() {
        Some(CurveNode {
            pillar: CurvePoint::Tenor(t),
            quote,
        }) if *t == 0.0
            && quote.value == 1.0
            && matches!(
                quote.unit,
                QuoteUnit::DiscountFactor | QuoteUnit::SurvivalProbability
            ) =>
        {
            nodes.next();
            Some(CurveOrigin {
                value: ExactDecimal::parse("1").unwrap(),
                pillar: OriginPillar::ModelTime,
            })
        }
        _ => None,
    };
    let mut observables = BTreeMap::new();
    let mut values = BTreeMap::new();
    let mut definition_nodes = Vec::new();
    let mut ends: Option<Date> = None;
    for (n, node) in nodes.enumerate() {
        let (years, date_rule) = match node.pillar {
            CurvePoint::Tenor(t) => (exact(t), NodeDateRule::ModelTime),
            CurvePoint::Date(date) => {
                ends = Some(ends.map_or(date, |end| end.min(date)));
                (
                    ExactDecimal::parse(&n.to_string()).unwrap(),
                    NodeDateRule::Explicit {
                        date: BusinessDate::parse(&date.to_string()).unwrap(),
                    },
                )
            }
        };
        let key = MarketDataKey::new(format!(
            "curve_value:{curve}/{token}:t{}",
            years.decimal().normalize()
        ))
        .unwrap();
        let unit = ports_unit(node.quote.unit);
        let observable = ObservableDefinition {
            market_data_key: key.clone(),
            kind: ObservableKind::CurveValue {
                curve_id: CurveId::new(&curve).unwrap(),
                measure,
            },
            schedule: Some(ObservableSchedule::ModelTime { years }),
            convention: None,
            qualifier: None,
            unit,
            sides: SuppliedSides::Mid,
            effective: EffectiveInterval {
                from: time("2000-01-01T00:00:00Z"),
                until: None,
            },
            provenance: provenance(),
        };
        observable.validate().unwrap();
        observables.insert(key.clone(), observable);
        values.insert(
            key.clone(),
            ResolvedObservation {
                source: SourceId::new("upstream-curves").unwrap(),
                unit,
                bid: None,
                ask: None,
                mid: Some(exact(node.quote.value)),
                quality: DataQuality::Valid,
                source_time: time("2026-10-02T15:00:00Z"),
                revision: Version::new(1).unwrap(),
            },
        );
        definition_nodes.push(NodeDefinition {
            label: ReferenceDataId::new(format!("N{n}")).unwrap(),
            market_data_key: key,
            side: ObservationSide::Mid,
            date_rule,
            clash: None,
            declared_spread: None,
            tolerance: None,
            required: true,
        });
    }
    let construction = json!({
        "role": recipe["role"], "time_basis": recipe["time_basis"],
        "representation": recipe["representation"], "interpolation": recipe["interpolation"],
        "extrapolation": recipe["extrapolation"], "calibration": recipe["calibration"]});
    let definition = CurveDefinition {
        curve_id: CurveId::new(&curve).unwrap(),
        currency: parsed.currency,
        construction,
        form,
        origin,
        nodes: definition_nodes,
        depends_on: parsed
            .dependencies
            .iter()
            .map(|key| CurveId::new(&key.id).unwrap())
            .collect(),
        effective: EffectiveInterval {
            from: time("2000-01-01T00:00:00Z"),
            // A node at an explicit date ends the definition by that day's end.
            until: ends.map(|date| time(&format!("{}T00:00:00Z", date.add_days(1)))),
        },
        provenance: provenance(),
    };
    definition.validate().unwrap();
    admit_curve_definition(&definition, |key| Ok(observables[key].clone())).unwrap();
    Taken {
        definition,
        observables,
        values,
    }
}

fn stamp(label: &str) -> InstanceStamp {
    InstanceStamp {
        label: label.into(),
        version: Version::new(7).unwrap(),
        recorded_at: time("2026-10-02T15:00:00Z"),
        source: SourceId::new("convex-curve-instances").unwrap(),
        model_id: ModelId::new("curve-definitions-v1").unwrap(),
        max_age_ms: 86_400_000,
    }
}

/// Build one group of fixture recipes from their definitions and values.
fn build(recipes: &[Value]) -> CurveInstances {
    let taken: Vec<Taken> = recipes.iter().map(take).collect();
    let definitions: Vec<DefinitionVersion> = taken
        .iter()
        .map(|taken| DefinitionVersion {
            version: Version::new(1).unwrap(),
            definition: taken.definition.clone(),
        })
        .collect();
    let observables = taken
        .iter()
        .flat_map(|taken| taken.observables.clone())
        .collect();
    let observations = ResolvedObservations {
        origin: ObservationOrigin::Supplied,
        values: taken
            .iter()
            .flat_map(|taken| taken.values.clone())
            .collect(),
    };
    let first: CurveRecipe = serde_json::from_value(recipes[0].clone()).unwrap();
    let stamp = stamp(&first.key.version);
    build_curve_instances(InstanceRequest {
        group: None,
        definitions: &definitions,
        observables: &observables,
        observations: &observations,
        references: &BTreeMap::new(),
        reference_date: first.reference_date,
        stamp: &stamp,
    })
    .unwrap()
}

/// The fixture's canonical form: parsed into the library's recipe and written again, so
/// `0` and `0.0` spell one pillar.
fn canonical(recipe: &Value) -> Value {
    serde_json::to_value(serde_json::from_value::<CurveRecipe>(recipe.clone()).unwrap()).unwrap()
}

/// Every query a curve answers at its pillars and their midpoints, as text, so a refusal
/// must match too.
fn queries(set: &CurveSet, recipe: &CurveRecipe) -> Vec<String> {
    let curve = set.get(&recipe.key).unwrap();
    let mut points = Vec::new();
    let pillars: Vec<CurvePoint> = match &recipe.source {
        CurveSource::Nodes(nodes)
        | CurveSource::FlatForward { nodes }
        | CurveSource::MonotoneConvex { nodes }
        | CurveSource::PiecewiseConstant { nodes } => nodes.iter().map(|n| n.pillar).collect(),
        _ => vec![CurvePoint::Tenor(0.5), CurvePoint::Tenor(1.0)],
    };
    for pair in pillars.windows(2) {
        points.push(pair[0]);
        if let (CurvePoint::Tenor(a), CurvePoint::Tenor(b)) = (pair[0], pair[1]) {
            points.push(CurvePoint::Tenor((a + b) / 2.0));
        }
        if let (CurvePoint::Date(a), CurvePoint::Date(b)) = (pair[0], pair[1]) {
            points.push(CurvePoint::Date(a.add_days(a.days_between(&b) / 2)));
        }
    }
    points.extend(pillars.last().copied());
    points
        .into_iter()
        .flat_map(|point| {
            [
                CurveQuery::Raw { point },
                CurveQuery::DiscountFactor { point },
                CurveQuery::ZeroRate {
                    point,
                    compounding: convex_core::types::Compounding::Continuous,
                    day_count: recipe.time_basis,
                },
            ]
        })
        .map(|query| format!("{:?}", curve.query(&query)))
        .collect()
}

/// Each fixture group built from definitions equals its stored recipes: the same
/// canonical recipe, and the same answer to every query.
fn assert_golden(recipes: &[Value]) {
    let instances = build(recipes);
    assert!(instances.calibration.is_none());
    let original: Vec<CurveRecipe> = recipes
        .iter()
        .map(|recipe| serde_json::from_value(recipe.clone()).unwrap())
        .collect();
    let direct = build_curve_set(&original, &CurveSet::new()).unwrap();
    let rebuilt = convex_engine::curve_replay::rebuild_curve_recipes(&instances.recipes).unwrap();
    for (recipe, value) in original.iter().zip(recipes) {
        let record = instances
            .recipes
            .iter()
            .find(|record| record.curve_id.as_str() == recipe.key.id)
            .unwrap();
        assert_eq!(record.recipe, canonical(value), "{}", recipe.key.id);
        assert_eq!(
            queries(&rebuilt.curves, recipe),
            queries(&direct.curves, recipe),
            "{}",
            recipe.key.id
        );
        // The record names the definition it was built from, and nothing it did not read.
        assert_eq!(
            record.input_versions,
            [InputVersion {
                kind: SourceId::new("curve_definition").unwrap(),
                id: SourceId::new(&recipe.key.id).unwrap(),
                version: Version::new(1).unwrap(),
            }]
        );
    }
}

#[test]
fn the_showcase_curves_build_from_their_definitions() {
    let seed: Value =
        serde_json::from_str(include_str!("../../../deploy/showcase/seed.json")).unwrap();
    let curves = seed["curves"].as_array().unwrap();
    assert_eq!(curves.len(), 6);
    for curve in curves {
        assert_golden(&[curve["recipe"].clone()]);
    }
}

#[test]
fn the_replay_fixture_and_its_discount_view_build_from_their_definitions() {
    // Mixed percent and decimal values keep their own units.
    assert_golden(&[support::recipe()]);
    let mut base = support::recipe();
    base["key"]["id"] = "base".into();
    let mut derived = support::recipe();
    derived["dependencies"] = json!([base["key"]]);
    derived["source"] = json!({"DiscountEquivalent": {"base": base["key"]}});
    assert_golden(&[derived, base]);
}

/// Whether a definition expresses `recipe`'s source, and every value is an exact decimal.
fn expressible(recipe: &Value) -> Result<(), &'static str> {
    let parsed: CurveRecipe = serde_json::from_value(recipe.clone()).map_err(|_| "not a recipe")?;
    let nodes = match &parsed.source {
        CurveSource::Nodes(nodes)
        | CurveSource::FlatForward { nodes }
        | CurveSource::MonotoneConvex { nodes }
        | CurveSource::PiecewiseConstant { nodes } => nodes.clone(),
        CurveSource::ContinuousZeroSpread { spread, .. } => vec![CurveNode {
            pillar: CurvePoint::Tenor(0.0),
            quote: *spread,
        }],
        CurveSource::DiscountEquivalent { .. } | CurveSource::OvernightProjection { .. } => {
            vec![]
        }
        CurveSource::UfrConvergence { .. } => return Err("a UFR tail"),
        CurveSource::Parametric { .. } => return Err("a parametric model"),
        CurveSource::Delegated { .. } => return Err("a delegated range"),
        CurveSource::Segmented { .. } => return Err("segments"),
        CurveSource::Rolled { .. } => return Err("a rolled curve"),
        CurveSource::MoneyMarket(_) | CurveSource::Helpers(_) => return Err("instruments"),
    };
    if matches!(parsed.representation, CurveRepresentation::HazardRates) {
        return Err("hazard rates");
    }
    for node in &nodes {
        if let CurvePoint::Tenor(t) = node.pillar {
            ExactDecimal::parse(&format!("{t}")).map_err(|_| "an inexact value")?;
        }
        ExactDecimal::parse(&format!("{}", node.quote.value)).map_err(|_| "an inexact value")?;
        if !matches!(
            node.quote.unit,
            QuoteUnit::DecimalRate
                | QuoteUnit::PercentRate
                | QuoteUnit::BasisPoints
                | QuoteUnit::DiscountFactor
                | QuoteUnit::SurvivalProbability
        ) {
            return Err("a unit no curve value takes");
        }
    }
    Ok(())
}

/// Every successful case of the library's curve pack whose sources a definition
/// expresses builds from its definitions to the same recipes and queries. The rest are
/// counted by the reason a definition does not express them.
#[test]
fn every_expressible_curve_pack_case_builds_from_its_definitions() {
    let mut built = 0;
    let mut refused: BTreeMap<&'static str, usize> = BTreeMap::new();
    for case in support::cases() {
        if !case["expected_error"].is_null() {
            *refused.entry("an expected library refusal").or_default() += 1;
            continue;
        }
        let recipes = case["request"]["inputs"]["curves"].as_array().unwrap();
        if let Some(reason) = recipes.iter().find_map(|recipe| expressible(recipe).err()) {
            *refused.entry(reason).or_default() += 1;
            continue;
        }
        assert_golden(recipes);
        built += 1;
    }
    assert_eq!(built, 1_673);
    assert_eq!(
        refused,
        BTreeMap::from([
            ("a UFR tail", 341),
            ("a delegated range", 24),
            ("a parametric model", 145),
            ("a rolled curve", 6),
            ("an expected library refusal", 355),
            ("segments", 19),
        ])
    );
}
