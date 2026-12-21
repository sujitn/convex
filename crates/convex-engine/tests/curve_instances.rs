//! A curve built from its definition and a set of supplied values is the stored recipe it
//! replaces: the same canonical recipe, and the same curve under every query.
#[path = "support/calendars.rs"]
mod calendar_support;
#[path = "support/calibration_replay.rs"]
mod calibration_support;
#[path = "../../convex-ports/tests/support/snapshot_fixtures.rs"]
mod fixture;
#[path = "support/rates_fixtures.rs"]
mod rates;
#[path = "support/curve_replay.rs"]
mod support;

use std::collections::BTreeMap;

use convex_core::contracts::*;
use convex_core::Date;
use convex_curves::contracts::*;
use convex_engine::curve_instances::*;
use convex_ports::curve_definition::*;
use convex_ports::market_data_keys::*;
use convex_ports::market_data_set::{OverrideVersion, ResolvedObservation};
use convex_ports::market_override::{MarketOverride, OverrideReason, OverrideTarget};
use convex_ports::quote_event::{QuoteUnit as PortsUnit, QuoteValue};
use convex_ports::reference_master::*;
use rates::*;
use serde_json::{json, Value};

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
            effective: effective(),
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
    admit_curve_definition(&definition, |key| Ok(&observables[key])).unwrap();
    Taken {
        definition,
        observables,
        values,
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
        overrides: &BTreeMap::new(),
        references: &BTreeMap::new(),
        reference_date: first.reference_date,
        as_of: stamp.recorded_at,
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
    assert_eq!(built, 1_676);
    assert_eq!(
        refused,
        BTreeMap::from([
            ("a UFR tail", 341),
            ("a delegated range", 24),
            ("a parametric model", 145),
            ("a rolled curve", 6),
            ("an expected library refusal", 352),
            ("segments", 19),
        ])
    );
}

#[test]
fn a_calibrated_curve_builds_the_inputs_its_capture_replays() {
    let definition = deposit_curve();
    definition.validate().unwrap();
    let observables: BTreeMap<_, _> = [deposit(1), deposit(2)]
        .into_iter()
        .map(|observable| (observable.market_data_key.clone(), observable))
        .collect();
    admit_curve_definition(&definition, |key| Ok(&observables[key])).unwrap();
    let references = [
        (1, deposit_convention()),
        (17, calendar("actual-calendar", BondCalendar::WeekendsOnly)),
    ]
    .into_iter()
    .map(|(version, definition)| {
        (
            (definition.key(), Version::new(version).unwrap()),
            definition,
        )
    })
    .collect();
    let observations = ResolvedObservations {
        origin: ObservationOrigin::Supplied,
        values: deposit_values(),
    };
    let stamp = stamp("deposits.v1");
    let instances = build_curve_instances(InstanceRequest {
        group: None,
        definitions: &[DefinitionVersion {
            version: Version::new(3).unwrap(),
            definition,
        }],
        observables: &observables,
        observations: &observations,
        overrides: &BTreeMap::new(),
        references: &references,
        reference_date: Date::parse("2026-10-02").unwrap(),
        as_of: stamp.recorded_at,
        stamp: &stamp,
    })
    .unwrap();
    assert!(instances.recipes.is_empty());
    let capture = instances.calibration.unwrap();
    // The very inputs the fixture captures, built from a definition and two values.
    assert_eq!(
        capture.inputs,
        calibration_support::native::runtime_inputs()
    );
    // Its lineage names the calendar its dates were taken on, at the version read.
    assert_eq!(
        capture.input_versions,
        [
            InputVersion {
                kind: SourceId::new("calendar").unwrap(),
                id: SourceId::new("actual-calendar").unwrap(),
                version: Version::new(17).unwrap(),
            },
            InputVersion {
                kind: SourceId::new("curve_definition").unwrap(),
                id: SourceId::new("USD-FIXTURE").unwrap(),
                version: Version::new(3).unwrap(),
            }
        ]
    );
    let at = capture.source_time;
    convex_engine::calibration_replay::replay_calibration(&capture, at, at).unwrap();
    let snapshot = convex_ports::snapshot::MarketSnapshot::new(calibration_support::content(
        fixture::content(),
        capture,
    ))
    .unwrap();
    let built = convex_engine::curve_replay::replay_snapshot_curves(&snapshot).unwrap();
    let curve = built
        .curves
        .get(&CurveKey {
            id: "USD-FIXTURE".into(),
            version: "deposits.v1".into(),
        })
        .unwrap();
    assert!(matches!(curve.recipe().source, CurveSource::Helpers(_)));
}

#[test]
fn a_multi_curve_rates_group_calibrates_from_its_definitions() {
    let rates = Rates::new();
    let definitions: Vec<DefinitionVersion> = usd_group()
        .into_iter()
        .map(|definition| {
            definition.validate().unwrap();
            admit_curve_definition(&definition, |key| Ok(&rates.observables[key])).unwrap();
            DefinitionVersion {
                version: Version::new(1).unwrap(),
                definition,
            }
        })
        .collect();
    let group = CurveGroupDefinition {
        group_id: ReferenceDataId::new("USD").unwrap(),
        curves: definitions
            .iter()
            .map(|definition| definition.definition.curve_id.clone())
            .collect(),
        rebuild: Default::default(),
        effective: effective(),
        provenance: provenance(),
    };
    let observations = ResolvedObservations {
        origin: ObservationOrigin::Set {
            set_id: ReferenceDataId::new("USD-CLOSE").unwrap(),
            business_date: BusinessDate::parse("2026-10-07").unwrap(),
            version: Version::new(4).unwrap(),
        },
        values: rates.values.clone(),
    };
    let stamp = InstanceStamp {
        recorded_at: time("2026-10-07T12:00:00Z"),
        ..stamp("2026-10-07.close")
    };
    let instances = build_curve_instances(InstanceRequest {
        group: Some((&group, Version::new(2).unwrap())),
        definitions: &definitions,
        observables: &rates.observables,
        observations: &observations,
        overrides: &BTreeMap::new(),
        references: &rates.references,
        reference_date: Date::parse("2026-10-07").unwrap(),
        as_of: stamp.recorded_at,
        stamp: &stamp,
    })
    .unwrap();
    assert!(instances.recipes.is_empty());
    let capture = instances.calibration.unwrap();
    let pinned: Vec<_> = capture
        .curves
        .iter()
        .map(|pin| pin.curve_id.as_str())
        .collect();
    // A capture is held in canonical order, its pins by curve ID and its inputs by kind
    // and ID.
    assert_eq!(pinned, ["D.OIS", "P.3M", "P.6M", "P.SOFR"]);
    let kinds: Vec<_> = capture
        .input_versions
        .iter()
        .map(|input| (input.kind.as_str(), input.id.as_str(), input.version.get()))
        .collect();
    for input in [
        ("curve_definition", "D.OIS", 1),
        ("curve_group", "USD", 2),
        ("dated_market_data_set", "USD-CLOSE/2026-10-07", 4),
    ] {
        assert!(kinds.contains(&input), "{input:?}");
    }
    // The fitted overnight projection's definition is an input too.
    assert!(kinds.contains(&("curve_definition", "P.SOFR", 1)));
    let at = capture.source_time;
    let replay = convex_engine::calibration_replay::replay_calibration(&capture, at, at).unwrap();
    // Each helper reprices to its tolerance: the fit's diagnostics hold every residual.
    let fits = capture.expected["calibrations"].as_array().unwrap();
    assert_eq!(fits.len(), 3);
    let helpers: usize = fits
        .iter()
        .map(|fit| fit["repriced_helpers"].as_array().unwrap().len())
        .sum();
    assert_eq!(helpers, 10);
    assert!(replay.replay().curves().len() >= 4);
}

#[test]
fn a_repo_curve_calibrates_from_repo_rates() {
    let mut rates = Rates::new();
    rates.references.insert(
        (
            MasterKey::Convention(ReferenceDataId::new("USD-GC-REPO").unwrap()),
            Version::new(1).unwrap(),
        ),
        MasterDefinition::Convention(Box::new(ConventionDefinition {
            convention_id: ReferenceDataId::new("USD-GC-REPO").unwrap(),
            settings: ConventionSettings::Rates(RatesConvention {
                spot_lag_business_days: 0,
                legs: vec![leg(
                    LegRate::Fixed,
                    convex_core::types::Frequency::Zero,
                    convex_core::daycounts::DayCountConvention::Act360,
                )],
            }),
            effective: effective(),
            provenance: provenance(),
        })),
    );
    let mut nodes = Vec::new();
    for (tenor, value) in [
        (convex_core::ids::Tenor::Weeks(1), "0.0351"),
        (convex_core::ids::Tenor::Months(1), "0.0353"),
        (convex_core::ids::Tenor::Months(3), "0.0356"),
    ] {
        let key = rates.quote(
            ObservableKind::RepoRate {
                collateral_id: ReferenceDataId::new("UST-GC").unwrap(),
                currency: convex_core::Currency::USD,
            },
            Some(ObservableSchedule::Spot { tenor }),
            Some("USD-GC-REPO"),
            PortsUnit::DecimalRate,
            value,
        );
        rates.values.get_mut(&key).unwrap().quality = DataQuality::Delayed;
        nodes.push(calibrated_node(
            key.as_str(),
            key.as_str().rsplit(':').next().unwrap(),
        ));
    }
    let mut repo = rate_curve(
        "R.UST-GC",
        json!({"kind": "Repo", "collateral_id": "UST-GC"}),
        CurveForm::Calibrated,
        None,
        nodes,
        &[],
    );
    repo.construction["calibration"] = json!("Piecewise");
    repo.construction["fit"] = json!({"family": "cash",
        "bootstrap": {"lower_parameter": -0.05, "upper_parameter": 0.15, "max_iterations": 100},
        "overlap": "Reject",
        "controls": controls()});
    admit_curve_definition(&repo, |key| Ok(&rates.observables[key])).unwrap();
    // The library fits a loan piecewise only at its maturity.
    let mut moved = repo.clone();
    moved.effective.until = Some(time("2026-12-31T00:00:00Z"));
    moved.nodes[0].date_rule = NodeDateRule::Explicit {
        date: BusinessDate::parse("2026-12-31").unwrap(),
    };
    assert_eq!(
        invalid(build_group(&rates, vec![moved])),
        "a piecewise repo curve's node sits at its loan's end date"
    );
    // A repo curve has no overnight projection, so a build refuses one over it.
    let mut projection = usd_group().remove(1);
    projection.form = CurveForm::OvernightProjection {
        discount: repo.curve_id.clone(),
    };
    projection.depends_on = vec![repo.curve_id.clone()];
    assert_eq!(
        invalid(build_group(&rates, vec![repo.clone(), projection])),
        "an overnight projection is over a discount curve"
    );
    let capture = build_group(&rates, vec![repo])
        .unwrap()
        .calibration
        .unwrap();
    assert_eq!(capture.quality, DataQuality::Delayed);
    let helpers = capture.inputs["calibration"]["cash"][0]["recipe"]["helpers"]
        .as_array()
        .unwrap();
    assert_eq!(helpers.len(), 3);
    assert_eq!(helpers[0]["kind"], "Repo");
    assert_eq!(helpers[0]["input"]["collateral_id"], "UST-GC");
}

/// The typed refusal of a build, for its kind.
fn unsupported(result: Result<CurveInstances, CurveInstanceError>) -> &'static str {
    match result {
        Err(CurveInstanceError::Unsupported { kind, .. }) => kind,
        other => panic!("expected an unsupported build, got {other:?}"),
    }
}

#[test]
fn what_the_library_cannot_build_is_refused_with_its_reason() {
    let rates = Rates::new();
    // A curve value curve whose role the library cannot name yet.
    let mut inflation = take(&support::recipe());
    inflation.definition.construction["role"] = json!({"kind": "Inflation", "index_id": "US.CPI"});
    admit_curve_definition(&inflation.definition, |key| Ok(&inflation.observables[key])).unwrap();
    let observations = ResolvedObservations {
        origin: ObservationOrigin::Supplied,
        values: inflation.values.clone(),
    };
    let stamp = stamp("1");
    let built = build_curve_instances(InstanceRequest {
        group: None,
        definitions: &[DefinitionVersion {
            version: Version::new(1).unwrap(),
            definition: inflation.definition.clone(),
        }],
        observables: &inflation.observables,
        observations: &observations,
        overrides: &BTreeMap::new(),
        references: &BTreeMap::new(),
        reference_date: Date::parse("2026-10-02").unwrap(),
        as_of: stamp.recorded_at,
        stamp: &stamp,
    });
    assert_eq!(unsupported(built), "inflation curve");

    // A native curve over a calibrated one: the calibrated curve exists only in its capture.
    // So does the overnight projection fitted with it.
    let mut group = usd_group();
    group.truncate(2);
    for base in ["D.OIS", "P.SOFR"] {
        let mut view = rate_curve(
            "D.VIEW",
            json!({"kind": "Discount", "collateral_currency": "USD"}),
            CurveForm::DiscountEquivalent {
                base: CurveId::new(base).unwrap(),
            },
            None,
            vec![],
            &[base],
        );
        view.construction["representation"] = json!("DiscountFactors");
        let curves = group.iter().cloned().chain([view]).collect();
        assert_eq!(
            unsupported(build_group(&rates, curves)),
            "native curve over a calibrated curve",
            "{base}"
        );
    }
}

/// The replay fixture's dated values as linear supplied nodes.
fn dated_nodes() -> Value {
    let mut recipe = support::recipe();
    recipe["source"] = json!({"Nodes": recipe["source"]["FlatForward"]["nodes"]});
    recipe["interpolation"] = json!("Linear");
    recipe["extrapolation"] = json!("None");
    recipe
}

fn nodes_of(instances: &CurveInstances) -> Vec<Value> {
    instances.recipes[0].recipe["source"]["Nodes"]
        .as_array()
        .unwrap()
        .clone()
}

#[test]
fn optional_nodes_clashes_spreads_and_qualities_shape_a_native_curve() {
    let taken = take(&dated_nodes());
    let stamp = stamp("supplied.recipe.v7");
    let build = |definition: &CurveDefinition,
                 values: &BTreeMap<MarketDataKey, ResolvedObservation>| {
        build_curve_instances(InstanceRequest {
            group: None,
            definitions: &[DefinitionVersion {
                version: Version::new(1).unwrap(),
                definition: definition.clone(),
            }],
            observables: &taken.observables,
            observations: &ResolvedObservations {
                origin: ObservationOrigin::Supplied,
                values: values.clone(),
            },
            overrides: &BTreeMap::new(),
            references: &BTreeMap::new(),
            reference_date: Date::parse("2026-10-02").unwrap(),
            as_of: stamp.recorded_at,
            stamp: &stamp,
        })
    };
    let key = |n: usize| taken.definition.nodes[n].market_data_key.clone();

    // An optional node without its value is left out; a required one builds nothing.
    let mut optional = taken.definition.clone();
    optional.nodes[1].required = false;
    let mut values = taken.values.clone();
    values.remove(&key(1));
    assert_eq!(nodes_of(&build(&optional, &values).unwrap()).len(), 2);
    assert!(matches!(
        build(&taken.definition, &values),
        Err(CurveInstanceError::Missing { label, .. }) if label.as_str() == "N1"
    ));

    // A declared spread is added in the value's own unit: 2.8 percent and 0.1 is 2.9.
    let mut spread = taken.definition.clone();
    spread.nodes[2].declared_spread = Some(ExactDecimal::parse("0.1").unwrap());
    let nodes = nodes_of(&build(&spread, &taken.values).unwrap());
    assert_eq!(
        nodes[2]["quote"],
        json!({"value": 2.9, "unit": "PercentRate"})
    );

    // The worst quality among the values is the curve's; an invalid one builds nothing.
    let mut delayed = taken.values.clone();
    delayed.get_mut(&key(0)).unwrap().quality = DataQuality::Delayed;
    assert_eq!(
        build(&taken.definition, &delayed).unwrap().recipes[0].quality,
        DataQuality::Delayed
    );
    let mut invalid = taken.values.clone();
    invalid.get_mut(&key(0)).unwrap().quality = DataQuality::Invalid;
    assert!(matches!(
        build(&taken.definition, &invalid),
        Err(CurveInstanceError::Invalid(
            "an invalid value builds no curve"
        ))
    ));

    // A node within another's clash gap drops itself, or the other.
    let mut clash = taken.definition.clone();
    clash.nodes[2].date_rule = NodeDateRule::Explicit {
        date: BusinessDate::parse("2027-10-05").unwrap(),
    };
    for (drop, kept) in [
        (ClashDrop::ThisNode, "2027-10-02"),
        (ClashDrop::OtherNode, "2027-10-05"),
    ] {
        clash.nodes[2].clash = Some(ClashPolicy {
            min_gap_days: 7,
            drop,
        });
        let nodes = nodes_of(&build(&clash, &taken.values).unwrap());
        assert_eq!(nodes.len(), 2, "{drop:?}");
        assert_eq!(nodes[1]["pillar"], json!({"Date": kept}), "{drop:?}");
    }
}

#[test]
fn admission_refuses_a_construction_its_nodes_cannot_build() {
    let taken = take(&support::recipe());
    let admit = |definition: &CurveDefinition| -> Result<(), &'static str> {
        admit_curve_definition(definition, |key| Ok(&taken.observables[key]))
            .map(drop)
            .map_err(|error| match error {
                convex_ports::reference_repository::ReferenceError::InvalidInput(reason) => reason,
                other => panic!("{other:?}"),
            })
    };
    let refused = |change: &dyn Fn(&mut CurveDefinition)| {
        let mut definition = taken.definition.clone();
        change(&mut definition);
        admit(&definition).unwrap_err()
    };
    admit(&taken.definition).unwrap();
    assert_eq!(
        refused(&|d| d.construction["ignored"] = json!(true)),
        "a curve's construction is the library's own fields"
    );
    assert_eq!(
        refused(&|d| d.construction["calibration"] = json!("Piecewise")),
        "a curve of supplied values is direct, a money market curve piecewise, and a calibrated curve fitted"
    );
    assert_eq!(
        refused(&|d| d.construction["representation"] = json!("DiscountFactors")),
        "a supplied curve value is the measure its curve's representation reads"
    );
    assert_eq!(
        refused(&|d| d.origin = Some(CurveOrigin {
            value: ExactDecimal::parse("1").unwrap(),
            pillar: OriginPillar::ReferenceDate,
        })),
        "an origin is a discount factor or survival probability of 1"
    );
    assert_eq!(
        refused(&|d| d.construction["fit"] = rate_fit()),
        "only a calibrated curve has fit settings"
    );
    let rates = Rates::new();
    let mut fra = usd_group().remove(2);
    fra.construction
        .as_object_mut()
        .unwrap()
        .remove("fra_settlement");
    assert_eq!(
        admit_curve_definition(&fra, |key| Ok(&rates.observables[key])),
        Err(
            convex_ports::reference_repository::ReferenceError::InvalidInput(
                "a curve with an FRA node declares the FRA settlement"
            )
        )
    );
    let mut wrong_family = usd_group().remove(0);
    wrong_family.construction["role"] = json!({"kind": "Repo", "collateral_id": "UST-GC"});
    assert!(admit_curve_definition(&wrong_family, |key| Ok(&rates.observables[key])).is_err());
}

/// Each instrument a definition can name but the library cannot build yet passes engine
/// admission under its curve's role, and is refused when built with the reason it waits on.
#[test]
fn each_unbuilt_instrument_is_admitted_and_refused_at_build_with_its_reason() {
    use convex_core::ids::{CurrencyPair, Tenor, YearMonth};
    let id = |text: &str| ReferenceDataId::new(text).unwrap();
    let spot = Some(ObservableSchedule::Spot {
        tenor: Tenor::Years(5),
    });
    let credit = json!({"family": "credit",
        "bootstrap": {"lower_hazard": 0.0, "upper_hazard": 1.0, "max_iterations": 100},
        "controls": controls()});
    let cash = json!({"family": "cash",
        "bootstrap": {"lower_parameter": -0.05, "upper_parameter": 0.15, "max_iterations": 100},
        "overlap": "Reject", "controls": controls()});
    let discount = json!({"kind": "Discount", "collateral_currency": "USD"});
    let cases = [
        (
            json!({"kind": "Credit", "entity_id": "ACME", "seniority": "senior_unsecured", "recovery": 0.4}),
            credit,
            ObservableKind::CdsParSpread {
                entity_id: EntityId::new("ACME").unwrap(),
                seniority: id("senior_unsecured"),
                currency: convex_core::Currency::USD,
            },
            spot.clone(),
            PortsUnit::SpreadBasisPoints,
            "CDS node",
        ),
        (
            json!({"kind": "Government", "benchmark_id": "UST"}),
            cash.clone(),
            ObservableKind::BondLevel {
                instrument_id: InstrumentId::new("UST-10Y").unwrap(),
                measure: LevelMeasure::Yield,
            },
            None,
            PortsUnit::YieldDecimal,
            "government or issuer spread curve of bond levels",
        ),
        (
            json!({"kind": "IssuerSpread", "entity_id": "ACME", "model_id": "issuer-basis-v1"}),
            cash,
            ObservableKind::BondLevel {
                instrument_id: InstrumentId::new("ACME-2031").unwrap(),
                measure: LevelMeasure::Spread(LevelSpread::Library(
                    convex_core::types::SpreadType::ZSpread,
                )),
            },
            None,
            PortsUnit::SpreadBasisPoints,
            "government or issuer spread curve of bond levels",
        ),
        (
            discount.clone(),
            rate_fit(),
            ObservableKind::RateFuture {
                rate_index_id: id("USD.TERM3M"),
                futures_id: InstrumentId::new("SR3H7").unwrap(),
            },
            Some(ObservableSchedule::Imm {
                contract: YearMonth::new(2027, 3),
            }),
            PortsUnit::FuturePrice100MinusRate,
            "rate future node",
        ),
        (
            discount.clone(),
            rate_fit(),
            ObservableKind::CrossCurrencyBasis {
                pair: CurrencyPair {
                    base: convex_core::Currency::EUR,
                    quote: convex_core::Currency::USD,
                },
                rate_index_id: id("USD.SOFR"),
            },
            spot.clone(),
            PortsUnit::SpreadBasisPoints,
            "cross-currency node",
        ),
        (
            discount.clone(),
            rate_fit(),
            ObservableKind::FxSpot {
                pair: CurrencyPair {
                    base: convex_core::Currency::EUR,
                    quote: convex_core::Currency::USD,
                },
            },
            None,
            PortsUnit::ExchangeRate,
            "cross-currency node",
        ),
        (
            discount.clone(),
            rate_fit(),
            ObservableKind::InflationZeroCoupon {
                index_id: IndexId::new("US.CPI").unwrap(),
            },
            spot.clone(),
            PortsUnit::DecimalRate,
            "inflation swap node",
        ),
        (
            json!({"kind": "Inflation", "index_id": "US.CPI"}),
            rate_fit(),
            ObservableKind::InflationZeroCoupon {
                index_id: IndexId::new("US.CPI").unwrap(),
            },
            spot.clone(),
            PortsUnit::DecimalRate,
            "inflation curve",
        ),
        (
            discount,
            rate_fit(),
            ObservableKind::Ois {
                rate_index_id: id("USD.SOFR"),
            },
            Some(ObservableSchedule::MeetingDated {
                meeting: BusinessDate::parse("2027-01-28").unwrap(),
            }),
            PortsUnit::DecimalRate,
            "meeting-dated observable",
        ),
    ];
    for (role, fit, kind, schedule, unit, refused) in cases {
        let mut rates = Rates::new();
        let convention = matches!(
            kind,
            ObservableKind::Ois { .. }
                | ObservableKind::CrossCurrencyBasis { .. }
                | ObservableKind::InflationZeroCoupon { .. }
        )
        .then_some("USD-SOFR-OIS");
        let key = rates.quote(kind, schedule, convention, unit, "1");
        let mut curve = rate_curve(
            "C.UNBUILT",
            role,
            CurveForm::Calibrated,
            Some(fit),
            vec![calibrated_node(key.as_str(), "5Y")],
            &[],
        );
        curve
            .construction
            .as_object_mut()
            .unwrap()
            .remove("fra_settlement");
        curve.validate().unwrap();
        admit_curve_definition(&curve, |key| Ok(&rates.observables[key]))
            .unwrap_or_else(|error| panic!("{refused}: {error:?}"));
        assert_eq!(unsupported(build_group(&rates, vec![curve])), refused);
    }
}

/// A projection curve's swaps are collateralized on the discount curve it depends on, even
/// when the group holds another discount curve listed first.
#[test]
fn swaps_are_collateralized_on_the_discount_curve_their_curve_depends_on() {
    let mut rates = Rates::new();
    let other = showcase(0, "D.ALT");
    rates.observables.extend(other.observables.clone());
    rates.values.extend(other.values.clone());
    let mut definitions = vec![other.definition];
    definitions.extend(usd_group());
    let built = build_group(&rates, definitions).unwrap();
    assert_eq!(built.recipes.len(), 1);
    let capture = built.calibration.unwrap();
    let projection = capture.inputs["calibration"]["rates"]
        .as_array()
        .unwrap()
        .iter()
        .find(|rate| rate["recipe"]["curve"]["key"]["id"] == "P.3M")
        .unwrap();
    let swap = projection["recipe"]["helpers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|helper| helper["terms"]["kind"] == "swap")
        .unwrap();
    assert_eq!(swap["terms"]["collateral"]["discount_curve"]["id"], "D.OIS");
}

/// The reason a build refuses its input.
fn invalid(result: Result<CurveInstances, CurveInstanceError>) -> &'static str {
    match result {
        Err(CurveInstanceError::Invalid(reason)) => reason,
        other => panic!("expected an invalid build, got {other:?}"),
    }
}

/// A showcase curve under another id, at the rates group's reference date.
fn showcase(index: usize, id: &str) -> Taken {
    let seed: Value =
        serde_json::from_str(include_str!("../../../deploy/showcase/seed.json")).unwrap();
    let mut recipe = seed["curves"][index]["recipe"].clone();
    recipe["key"]["id"] = id.into();
    recipe["reference_date"] = "2026-10-07".into();
    take(&recipe)
}

/// The builder checks what it is given: a group naming a curve twice is refused, and so is
/// a definition no engine admission has seen.
#[test]
fn a_build_refuses_a_malformed_group_and_an_unadmitted_definition() {
    let (one, two) = (showcase(0, "D.ONE"), showcase(0, "D.TWO"));
    let mut observables = one.observables.clone();
    observables.extend(two.observables.clone());
    let mut values = one.values.clone();
    values.extend(two.values.clone());
    let group = CurveGroupDefinition {
        group_id: ReferenceDataId::new("TWICE").unwrap(),
        curves: vec![one.definition.curve_id.clone(); 2],
        rebuild: Default::default(),
        effective: effective(),
        provenance: provenance(),
    };
    let definitions =
        [one.definition.clone(), two.definition].map(|definition| DefinitionVersion {
            version: Version::new(1).unwrap(),
            definition,
        });
    let built = build_curve_instances(InstanceRequest {
        group: Some((&group, Version::new(1).unwrap())),
        definitions: &definitions,
        observables: &observables,
        observations: &ResolvedObservations {
            origin: ObservationOrigin::Supplied,
            values,
        },
        overrides: &BTreeMap::new(),
        references: &BTreeMap::new(),
        reference_date: Date::parse("2026-10-07").unwrap(),
        as_of: time("2026-10-07T12:00:00Z"),
        stamp: &InstanceStamp {
            recorded_at: time("2026-10-07T12:00:00Z"),
            ..stamp("1")
        },
    });
    assert_eq!(invalid(built), "a curve group names each curve once");

    // Fit settings on a curve of supplied values, which no admission accepts.
    let mut rates = Rates::new();
    rates.observables.extend(one.observables);
    rates.values.extend(one.values);
    let mut unadmitted = one.definition;
    unadmitted.construction["fit"] = rate_fit();
    assert_eq!(
        invalid(build_group(&rates, vec![unadmitted])),
        "only a calibrated curve has fit settings"
    );
}

/// Every native form builds at the most nodes its definition allows.
#[test]
fn the_largest_definition_of_each_native_form_builds() {
    for (source, interpolation, origin) in [
        ("Nodes", "Linear", false),
        ("Nodes", "LogLinear", true),
        ("FlatForward", "FlatForward", false),
        ("MonotoneConvex", "MonotoneConvex", false),
        ("PiecewiseConstant", "PiecewiseConstant", false),
    ] {
        let mut recipe = support::recipe();
        recipe["interpolation"] = interpolation.into();
        recipe["extrapolation"] = "None".into();
        let unit = if origin {
            "DiscountFactor"
        } else {
            "DecimalRate"
        };
        if origin {
            recipe["representation"] = "DiscountFactors".into();
        }
        let nodes: Vec<Value> = (0..MAX_CURVE_NODES)
            .map(|n| {
                // A monotone convex curve's own pillars are all after its origin.
                let eighth = f64::from(n as u32 + u32::from(source == "MonotoneConvex")) / 8.0;
                let value = if origin {
                    1.0 - f64::from(n as u32) / 4096.0
                } else {
                    0.03
                };
                json!({"pillar": {"Tenor": eighth}, "quote": {"unit": unit, "value": value}})
            })
            .collect();
        recipe["source"] = if source == "Nodes" {
            json!({ "Nodes": nodes })
        } else {
            json!({ source: {"nodes": nodes} })
        };
        let instances = build(&[recipe]);
        assert_eq!(instances.recipes.len(), 1, "{source} {interpolation}");
    }
}

/// A capture's time and quality count the native curves it embeds.
#[test]
fn a_capture_is_as_late_and_as_poor_as_the_native_curves_it_embeds() {
    // The day before's values, built for the reference date.
    let mut rates = Rates::new();
    for value in rates.values.values_mut() {
        value.source_time = time("2026-10-06T11:00:00Z");
    }
    let mut native = showcase(0, "D.OIS");
    for value in native.values.values_mut() {
        value.source_time = time("2026-10-06T11:30:00Z");
        value.quality = DataQuality::Delayed;
    }
    rates.observables.extend(native.observables);
    rates.values.extend(native.values);
    // A native projection on the same discount curve goes into the capture with it.
    let mut projection = usd_group().remove(1);
    for method in ["time_basis", "interpolation", "extrapolation"] {
        projection.construction[method] = native.definition.construction[method].clone();
    }
    let group = vec![native.definition, projection, usd_group().remove(2)];
    let built = build_group(&rates, group).unwrap();
    assert!(built.recipes.is_empty());
    let capture = built.calibration.unwrap();
    assert_eq!(capture.source_time, time("2026-10-06T11:30:00Z"));
    assert_eq!(capture.quality, DataQuality::Delayed);
    let inputs: Vec<_> = capture
        .input_versions
        .iter()
        .map(|i| i.id.as_str())
        .collect();
    assert_eq!(inputs, ["USNY", "D.OIS", "P.3M", "P.SOFR"]);
}

/// A swap's pillar is its last payment, after the leg's adjustment and lag, and the fit's
/// grid is in date order however its nodes are listed.
#[test]
fn a_swap_sits_at_its_last_payment() {
    let pillars = |rates: &Rates, curve: CurveDefinition| {
        let group = vec![curve, usd_group().remove(1)];
        let capture = build_group(rates, group).unwrap().calibration.unwrap();
        capture.inputs["calibration"]["rates"][0]["recipe"]["pillars"].clone()
    };
    let mut rates = Rates::new();
    rates.change("USD-SOFR-OIS", |ois| {
        for leg in &mut ois.legs {
            leg.payment_lag_business_days = 2;
        }
    });
    let mut curve = usd_group().remove(0);
    curve.nodes.reverse();
    // 9 October 2027 is a Saturday and the Monday a SIFMA holiday, so a year ends on the
    // 12th and pays on the 14th.
    assert_eq!(pillars(&rates, curve.clone())[0], "2027-10-14");

    // Broken dates ending that Saturday accrue to Tuesday the 12th, and the lag counts from
    // there, as QuantLib pays, so the second business day after it is the 14th.
    let key = MarketDataKey::new("ois:USD.SOFR:1Y").unwrap();
    let broken = Some(ObservableSchedule::Explicit {
        start: BusinessDate::parse("2026-10-09").unwrap(),
        end: BusinessDate::parse("2027-10-09").unwrap(),
    });
    rates.observables.get_mut(&key).unwrap().schedule = broken.clone();
    assert_eq!(pillars(&rates, curve.clone())[0], "2027-10-14");

    // With no lag, a preceding leg pays on the business day before.
    let mut rates = Rates::new();
    rates.change("USD-SOFR-OIS", |ois| {
        for leg in &mut ois.legs {
            leg.business_day_convention = convex_core::calendars::BusinessDayConvention::Preceding;
        }
    });
    rates.observables.get_mut(&key).unwrap().schedule = broken;
    assert_eq!(pillars(&rates, curve)[0], "2027-10-08");
}

/// Two versions of one index that publish at different times cannot time one capture.
#[test]
fn one_index_publishes_by_one_rule_in_a_capture() {
    let mut rates = Rates::new();
    let second = Version::new(2).unwrap();
    let sofr = MasterKey::RateIndex(ReferenceDataId::new("USD.SOFR").unwrap());
    let mut index = rates.references[&(sofr.clone(), Version::new(1).unwrap())].clone();
    let MasterDefinition::RateIndex(later) = &mut index else {
        unreachable!()
    };
    later.publication_utc_seconds = 3_600;
    rates.references.insert((sofr, second), index);
    let convention = MasterKey::Convention(ReferenceDataId::new("USD-SOFR-OIS").unwrap());
    let mut other = rates.references[&(convention.clone(), Version::new(1).unwrap())].clone();
    if let MasterDefinition::Convention(definition) = &mut other {
        if let ConventionSettings::Rates(settings) = &mut definition.settings {
            settings.legs[1].rate = LegRate::Floating {
                rate_index: ReferencePin {
                    id: ReferenceDataId::new("USD.SOFR").unwrap(),
                    version: second,
                },
            };
        }
    }
    rates.references.insert((convention, second), other);
    let key = MarketDataKey::new("ois:USD.SOFR:2Y").unwrap();
    if let Some(pin) = &mut rates.observables.get_mut(&key).unwrap().convention {
        pin.version = second;
    }
    let mut group = usd_group();
    group.truncate(2);
    assert_eq!(
        invalid(build_group(&rates, group)),
        "one index publishes by one rule in a capture"
    );
}

/// A deposit and an FRA from its end build a stored money market curve that reprices both.
#[test]
fn a_money_market_curve_builds_from_a_deposit_and_an_fra() {
    let mut rates = Rates::new();
    // The chain starts at the reference date, where the library's curve does.
    for id in ["USD-3M-DEPOSIT", "USD-3M-FRA"] {
        rates.change(id, |convention| convention.spot_lag_business_days = 0);
    }
    let built = build_group(&rates, vec![money_market_curve()]).unwrap();
    assert!(built.calibration.is_none());
    let curves = convex_engine::curve_replay::rebuild_curve_recipes(&built.recipes).unwrap();
    let recipe: CurveRecipe = serde_json::from_value(built.recipes[0].recipe.clone()).unwrap();
    let quotes = &curves.curves.get(&recipe.key).unwrap().diagnostics().quotes;
    let repriced: Vec<_> = quotes
        .iter()
        .map(|q| (q.helper_id.as_str(), q.residual.abs() <= q.tolerance))
        .collect();
    assert_eq!(repriced, [("3M", true), ("3Mx6M", true)]);
}

/// Two fitted discount curves on one overnight index each project on their own.
#[test]
fn each_fitted_discount_curve_projects_on_its_own_overnight_projection() {
    let mut group = usd_group();
    group.truncate(2);
    let [mut discount, mut projection] = [group[0].clone(), group[1].clone()];
    discount.curve_id = CurveId::new("D.CSA").unwrap();
    projection.curve_id = CurveId::new("P.CSA").unwrap();
    projection.form = CurveForm::OvernightProjection {
        discount: discount.curve_id.clone(),
    };
    projection.depends_on = vec![discount.curve_id.clone()];
    group.extend([discount, projection]);
    let capture = build_group(&Rates::new(), group)
        .unwrap()
        .calibration
        .unwrap();
    let projected: Vec<_> = capture.inputs["calibration"]["rates"]
        .as_array()
        .unwrap()
        .iter()
        .map(|rate| {
            let swap = &rate["recipe"]["helpers"][0]["terms"];
            swap["floating"]["projection_curve"]["id"].as_str().unwrap()
        })
        .collect();
    assert_eq!(projected, ["P.SOFR", "P.CSA"]);
}

/// A curve of a deposit and an FRA, with no swap on its index, captures the FRA index's
/// publication rule, and its fit reports reading it.
#[test]
fn an_fra_captures_its_index_publication_rule_without_a_swap_on_its_index() {
    let mut group = usd_group();
    group.truncate(3);
    group[2].nodes.truncate(2);
    group[2].depends_on.clear();
    let capture = build_group(&Rates::new(), group)
        .unwrap()
        .calibration
        .unwrap();
    assert_eq!(capture.inputs["publications"], json!([]));
    let term = |rules: &Value| {
        rules
            .as_array()
            .unwrap()
            .iter()
            .find(|rule| rule["index_id"] == "USD.TERM3M")
            .cloned()
            .unwrap()
    };
    let rule = term(&capture.inputs["publication_rules"]);
    assert_eq!(rule["calendar"]["id"], "USNY");
    assert_eq!(rule["lag_business_days"], 1);
    assert_eq!(rule["utc_seconds"], 0);
    assert_eq!(term(&capture.expected["publication_rules"]), rule);
}

/// A fitted discount curve's overnight projection inherits the curve's methods, so a build
/// refuses one that declares others.
#[test]
fn a_fitted_overnight_projection_declares_its_discount_curves_methods() {
    for (field, other) in [
        ("time_basis", "Act360"),
        ("interpolation", "CubicSpline"),
        ("extrapolation", "None"),
        ("representation", "DiscountFactors"),
    ] {
        let mut group = usd_group();
        group.truncate(2);
        group[1].construction[field] = other.into();
        assert_eq!(
            invalid(build_group(&Rates::new(), group)),
            "a fitted overnight projection has its discount curve's currency, time basis, representation, interpolation and extrapolation",
            "{field}"
        );
    }
}

/// A build reads each convention's pinned index, whatever the index's current version says.
#[test]
fn a_build_refuses_a_pinned_index_in_another_currency() {
    let mut group = usd_group();
    group.truncate(3);
    for (id, curves) in [
        ("USD.SOFR", group.clone()),
        ("USD.TERM3M", group),
        ("USD.TERM3M", vec![money_market_curve()]),
    ] {
        let mut rates = Rates::new();
        let key = MasterKey::RateIndex(ReferenceDataId::new(id).unwrap());
        let index = rates.references.get_mut(&(key, Version::new(1).unwrap()));
        let Some(MasterDefinition::RateIndex(index)) = index else {
            panic!("no rate index {id}");
        };
        index.currency = convex_core::Currency::EUR;
        assert_eq!(
            invalid(build_group(&rates, curves)),
            "a rate index is in its curve's currency",
            "{id}"
        );
    }
}

/// A build takes no date from a pinned calendar that the calendar does not cover.
#[test]
fn a_build_refuses_dates_its_pinned_calendar_does_not_cover() {
    const INSTRUMENT: &str = "an instrument date falls outside its calendar";
    const CAPTURE: &str = "a capture's calendars cover its dates and 400 days either side";
    let mut group = usd_group();
    group.truncate(2);
    // The instruments start on 2026-10-09.
    for (from, until, curves, refused) in [
        ("2026-10-09", "2100-12-31", group.clone(), INSTRUMENT),
        ("2026-10-08", "2100-12-31", group.clone(), CAPTURE),
        ("1900-01-01", "2026-12-31", group, INSTRUMENT),
        (
            "1900-01-01",
            "2026-12-31",
            vec![money_market_curve()],
            INSTRUMENT,
        ),
    ] {
        let mut rates = Rates::new();
        cover(&mut rates, "USNY", from, until);
        assert_eq!(
            invalid(build_group(&rates, curves)),
            refused,
            "{from} to {until}"
        );
    }

    // An FRA fixes on its index's own calendar.
    let mut rates = Rates::new();
    rates.references.insert(
        (
            MasterKey::Calendar(ReferenceDataId::new("FIXING").unwrap()),
            Version::new(1).unwrap(),
        ),
        calendar("FIXING", BondCalendar::Sifma),
    );
    let key = MasterKey::RateIndex(ReferenceDataId::new("USD.TERM3M").unwrap());
    let index = rates.references.get_mut(&(key, Version::new(1).unwrap()));
    let Some(MasterDefinition::RateIndex(index)) = index else {
        panic!("no rate index");
    };
    index.calendar_id = ReferenceDataId::new("FIXING").unwrap();
    cover(&mut rates, "FIXING", "2027-06-30", "2100-12-31");
    assert_eq!(
        invalid(build_group(&rates, vec![money_market_curve()])),
        INSTRUMENT
    );
}

/// Give a supplied calendar other coverage.
fn cover(rates: &mut Rates, id: &str, from: &str, until: &str) {
    let held = rates.calendar_mut(id);
    held.coverage_from = BusinessDate::parse(from).unwrap();
    held.coverage_until = BusinessDate::parse(until).unwrap();
}

/// An optional node whose side has no value is left out, whatever the quality of the sides
/// the observation does have.
#[test]
fn an_optional_node_without_its_side_is_left_out_whatever_the_quality() {
    let mut rates = Rates::new();
    let mut group = usd_group();
    group.truncate(2);
    let node = group[0].nodes.last_mut().unwrap();
    node.required = false;
    node.side = ObservationSide::Bid;
    let observable = rates.observables.get_mut(&node.market_data_key).unwrap();
    observable.sides = SuppliedSides::BidAsk;
    let value = rates.values.get_mut(&node.market_data_key).unwrap();
    value.ask = value.mid.take();
    value.quality = DataQuality::Invalid;
    let capture = build_group(&rates, group).unwrap().calibration.unwrap();
    let helpers = &capture.inputs["calibration"]["rates"][0]["recipe"]["helpers"];
    assert_eq!(helpers.as_array().unwrap().len(), 2);
}

/// A retried command returns its receipt, even once a later observable would refuse it.
#[tokio::test]
async fn a_retried_definition_returns_its_receipt_after_its_observable_changes() {
    use convex_ports::reference_repository::{ReferenceCommand, ReferenceRepository};
    let repository = convex_ext_file::MemoryReferenceRepository::default();
    let rates = Rates::new();
    let mut curve = usd_group().remove(0);
    for node in &mut curve.nodes {
        node.side = ObservationSide::Bid;
    }
    let command = |key: &str, changes: Vec<MasterChange>| ReferenceCommand {
        idempotency_key: RequestId::new(key).unwrap(),
        changes: vec![],
        master_changes: changes,
    };
    let observables = |version: Option<u64>, sides| -> Vec<MasterChange> {
        curve
            .nodes
            .iter()
            .map(|node| MasterChange {
                expected_version: version.map(|version| Version::new(version).unwrap()),
                definition: MasterDefinition::Observable(Box::new(ObservableDefinition {
                    sides,
                    ..rates.observables[&node.market_data_key].clone()
                })),
            })
            .collect()
    };
    let at = time("2026-10-07T12:00:00Z");
    let define = command(
        "define",
        vec![MasterChange {
            expected_version: None,
            definition: MasterDefinition::CurveDefinition(Box::new(curve.clone())),
        }],
    );
    let mut resources = observables(None, SuppliedSides::BidAsk);
    resources.extend(rates.references.values().map(|definition| MasterChange {
        expected_version: None,
        definition: definition.clone(),
    }));
    let keys = command("keys", resources);
    repository.commit(&keys, at).await.unwrap();
    convex_engine::admit_reference_command(&define, &repository)
        .await
        .unwrap();
    let receipt = repository.commit(&define, at).await.unwrap();

    let mids = command("mids", observables(Some(1), SuppliedSides::Mid));
    repository.commit(&mids, at).await.unwrap();
    convex_engine::admit_reference_command(&define, &repository)
        .await
        .unwrap();
    assert_eq!(repository.commit(&define, at).await.unwrap(), receipt);
    // A new command is still refused.
    let again = ReferenceCommand {
        idempotency_key: RequestId::new("again").unwrap(),
        ..define
    };
    assert!(convex_engine::admit_reference_command(&again, &repository)
        .await
        .is_err());
}

/// The desk's override of `target`, from the morning of 7 October 2026 until `until`.
fn in_force(
    target: OverrideTarget,
    value: &str,
    unit: PortsUnit,
) -> (OverrideTarget, OverrideVersion) {
    let definition = MarketOverride {
        set_id: ReferenceDataId::new("DESK").unwrap(),
        target: target.clone(),
        value: QuoteValue {
            value: value.parse().unwrap(),
            unit,
        },
        reason: OverrideReason::SourceError,
        note: None,
        proposed_by: "trader-a".into(),
        approved_by: "trader-b".into(),
        proposal_version: Some(Version::new(1).unwrap()),
        effective: EffectiveInterval {
            from: time("2026-10-07T09:00:00Z"),
            until: Some(time("2026-10-07T21:00:00Z")),
        },
        provenance: provenance(),
    };
    definition.validate().unwrap();
    let version = Version::new(4).unwrap();
    (
        target,
        OverrideVersion {
            version,
            definition,
        },
    )
}

/// A build reads an override in force in place of the value it overrides, shifts a curve
/// supplied as zero rates, and names each override it read.
#[test]
fn overrides_in_force_replace_values_and_shift_zero_rates() {
    let one = showcase(1, "P.ONE");
    let instant = time("2026-10-07T12:00:00Z");
    let definition = [DefinitionVersion {
        version: Version::new(1).unwrap(),
        definition: one.definition.clone(),
    }];
    let observations = ResolvedObservations {
        origin: ObservationOrigin::Supplied,
        values: one.values.clone(),
    };
    let build = |curve: &Taken,
                 definitions: &[DefinitionVersion],
                 observations: &ResolvedObservations,
                 applied: &[(OverrideTarget, &str, PortsUnit)]| {
        let overrides = applied
            .iter()
            .map(|(target, value, unit)| in_force(target.clone(), value, *unit))
            .collect();
        build_curve_instances(InstanceRequest {
            group: None,
            definitions,
            observables: &curve.observables,
            observations,
            overrides: &overrides,
            references: &BTreeMap::new(),
            reference_date: Date::parse("2026-10-07").unwrap(),
            as_of: instant,
            stamp: &InstanceStamp {
                recorded_at: instant,
                ..stamp("1")
            },
        })
    };
    let curve_id = one.definition.curve_id.clone();
    let nodes = &one.definition.nodes;
    let applied = [
        (
            OverrideTarget::CurveNode {
                curve_id: curve_id.clone(),
                label: nodes[0].label.clone(),
            },
            "0.05",
            PortsUnit::DecimalRate,
        ),
        (
            OverrideTarget::Observation {
                market_data_key: nodes[1].market_data_key.clone(),
            },
            "0.045",
            PortsUnit::DecimalRate,
        ),
        (
            OverrideTarget::CurveShift {
                curve_id: curve_id.clone(),
            },
            "10",
            PortsUnit::SpreadBasisPoints,
        ),
    ];
    let values = |built: &CurveInstances| -> Vec<f64> {
        built.recipes[0].recipe["source"]["Nodes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|node| node["quote"]["value"].as_f64().unwrap())
            .collect()
    };
    let read = |built: &CurveInstances| -> Vec<String> {
        let inputs = built.recipes[0].input_versions.iter();
        inputs
            .filter(|input| input.kind.as_str() == "market_override")
            .map(|input| input.id.to_string())
            .collect()
    };
    let built = build(&one, &definition, &observations, &applied).unwrap();
    assert_eq!(values(&built), [0.051, 0.046]);
    assert_eq!(
        read(&built),
        [
            "DESK/curve_node/P.ONE/N0".to_owned(),
            "DESK/curve_shift/P.ONE".to_owned(),
            format!("DESK/observation/{}", nodes[1].market_data_key.as_str()),
        ]
    );

    // Discount factors are not shifted.
    let factors = showcase(0, "P.ONE");
    let definition = [DefinitionVersion {
        version: Version::new(1).unwrap(),
        definition: factors.definition.clone(),
    }];
    let observations = ResolvedObservations {
        origin: ObservationOrigin::Supplied,
        values: factors.values.clone(),
    };
    let refused = build(&factors, &definition, &observations, &applied[2..]);
    assert!(matches!(
        refused,
        Err(CurveInstanceError::Unsupported {
            kind: "curve shift",
            ..
        })
    ));
}

/// A curve's record names every override it reads beside its definition, its group and its
/// market data set.
#[test]
fn a_curve_reads_as_many_overrides_as_its_record_names() {
    let mut recipe = support::recipe();
    recipe["interpolation"] = "Linear".into();
    recipe["extrapolation"] = "None".into();
    let nodes: Vec<Value> = (0..=MAX_CURVE_OVERRIDES_AND_CALENDARS as u32)
        .map(|n| {
            let quote = json!({"unit": "DecimalRate", "value": 0.03});
            json!({"pillar": {"Tenor": f64::from(n) / 8.0}, "quote": quote})
        })
        .collect();
    recipe["source"] = json!({ "Nodes": nodes });
    let curve = take(&recipe);
    let curve_id = curve.definition.curve_id.clone();
    let definitions = [DefinitionVersion {
        version: Version::new(1).unwrap(),
        definition: curve.definition.clone(),
    }];
    let group = CurveGroupDefinition {
        group_id: ReferenceDataId::new("USD").unwrap(),
        curves: vec![curve_id.clone()],
        rebuild: Default::default(),
        effective: effective(),
        provenance: provenance(),
    };
    let observations = ResolvedObservations {
        origin: ObservationOrigin::Set {
            set_id: ReferenceDataId::new("USD-CLOSE").unwrap(),
            business_date: BusinessDate::parse("2026-10-07").unwrap(),
            version: Version::new(4).unwrap(),
        },
        values: curve.values.clone(),
    };
    let stamp = InstanceStamp {
        recorded_at: time("2026-10-07T12:00:00Z"),
        ..stamp("1")
    };
    let build = |overridden: usize| {
        let overrides = curve.definition.nodes[..overridden]
            .iter()
            .map(|node| {
                let target = OverrideTarget::CurveNode {
                    curve_id: curve_id.clone(),
                    label: node.label.clone(),
                };
                in_force(target, "0.04", PortsUnit::DecimalRate)
            })
            .collect();
        build_curve_instances(InstanceRequest {
            group: Some((&group, Version::new(2).unwrap())),
            definitions: &definitions,
            observables: &curve.observables,
            observations: &observations,
            overrides: &overrides,
            references: &BTreeMap::new(),
            reference_date: Date::parse("2026-10-07").unwrap(),
            as_of: stamp.recorded_at,
            stamp: &stamp,
        })
    };
    let built = build(MAX_CURVE_OVERRIDES_AND_CALENDARS).unwrap();
    assert_eq!(built.recipes[0].input_versions.len(), 256);
    assert_eq!(
        invalid(build(MAX_CURVE_OVERRIDES_AND_CALENDARS + 1)),
        "a curve reads at most 253 overrides and calendars"
    );
}

/// Replace USNY with a stored table listing compiled SIFMA's closures on working days over
/// the dates it covers.
fn store_sifma_as_a_table(rates: &mut Rates) {
    let held = rates.calendar_mut("USNY");
    *held = calendar_support::as_table(held);
}

/// A stored table of compiled SIFMA's holidays builds what compiled SIFMA builds: the same
/// dates, recipes and capture, but for the capture's holiday tables. The stored table is
/// passed whole, and over the window compiled SIFMA is read on, it lists the same holidays.
#[test]
fn a_stored_sifma_table_builds_what_compiled_sifma_builds() {
    for (curves, spot_lag) in [(usd_group(), 2), (vec![money_market_curve()], 0)] {
        let rates = || {
            let mut rates = Rates::new();
            cover(&mut rates, "USNY", "2000-01-01", "2100-12-31");
            for id in ["USD-3M-DEPOSIT", "USD-3M-FRA"] {
                rates.change(id, |convention| {
                    convention.spot_lag_business_days = spot_lag
                });
            }
            rates
        };
        let compiled = rates();
        let mut stored = rates();
        store_sifma_as_a_table(&mut stored);
        let (compiled, mut stored) = (
            build_group(&compiled, curves.clone()).unwrap(),
            build_group(&stored, curves).unwrap(),
        );
        // A money-market curve is native, and has no capture.
        if let (Some(table_capture), Some(window_capture)) =
            (&mut stored.calibration, &compiled.calibration)
        {
            let windows = window_capture.inputs["calendars"].as_array().unwrap();
            let tables = table_capture.make_mut().inputs["calendars"]
                .as_array_mut()
                .unwrap();
            for (table, window) in tables.iter_mut().zip(windows) {
                let held = table["holidays"].as_array().unwrap();
                let read = window["holidays"].as_array().unwrap();
                assert!(held.len() > read.len());
                assert!(held.windows(read.len()).any(|days| days == read.as_slice()));
                table["holidays"] = window["holidays"].clone();
            }
        }
        assert_eq!(stored, compiled);
    }
}

/// A calendar is refused when its revision is compiled to rules this build does not
/// implement, so no build takes a revision's dates on another rule set.
#[test]
fn a_calendar_is_compiled_to_the_rules_this_build_implements() {
    let mut rates = Rates::new();
    rates.calendar_mut("USNY").rules = CalendarRules::Compiled {
        code: BondCalendar::Sifma,
        rule_version: ModelId::new("convex-calendar-v2").unwrap(),
    };
    assert_eq!(
        unsupported(build_group(&rates, usd_group())),
        "calendar rule version"
    );
}

/// An optional node without a value is left out of the lineage too: the calendars its
/// convention names are not read, so one the build is not supplied does not refuse it.
#[test]
fn an_optional_node_without_a_value_reads_no_calendar() {
    let mut rates = Rates::new();
    rates.change("USD-3M-FRA", |convention| {
        for leg in &mut convention.legs {
            leg.calendar_id = ReferenceDataId::new("UNHELD").unwrap();
        }
    });
    let mut group = usd_group();
    assert_eq!(
        invalid(build_group(&rates, group.clone())),
        "every calendar a build reads is supplied"
    );
    let fra = MarketDataKey::new("fra:USD.TERM3M:3M3M").unwrap();
    let node = group
        .iter_mut()
        .flat_map(|curve| &mut curve.nodes)
        .find(|node| node.market_data_key == fra)
        .unwrap();
    node.required = false;
    rates.values.remove(&fra);
    let capture = build_group(&rates, group).unwrap().calibration.unwrap();
    let calendars: Vec<&str> = capture
        .input_versions
        .iter()
        .filter(|input| input.kind.as_str() == "calendar")
        .map(|input| input.id.as_str())
        .collect();
    assert_eq!(calendars, ["USNY"]);
}

/// A build reads one revision of each calendar.
#[test]
fn a_build_reads_one_revision_of_each_calendar() {
    let mut two = Rates::new();
    two.references.insert(
        (
            MasterKey::Calendar(ReferenceDataId::new("USNY").unwrap()),
            Version::new(2).unwrap(),
        ),
        calendar("USNY", BondCalendar::Sifma),
    );
    assert_eq!(
        invalid(build_group(&two, usd_group())),
        "a build reads one revision of each calendar"
    );
}

/// Each helper of a calibrated build and the pillar it reprices at.
fn pillars(built: &CurveInstances) -> Vec<(String, String)> {
    let capture = serde_json::to_value(&built.calibration).unwrap();
    capture["expected"]["repricing"]
        .as_array()
        .unwrap()
        .iter()
        .map(|repriced| {
            let text = |field: &str| repriced[field].as_str().unwrap().to_owned();
            (text("helper_id"), text("pillar"))
        })
        .collect()
}

/// One holiday added to the table moves exactly the pillars that fell on it, each to the
/// next business day.
#[test]
fn a_holiday_added_to_a_table_moves_the_pillars_on_it() {
    let mut rates = Rates::new();
    cover(&mut rates, "USNY", "2000-01-01", "2100-12-31");
    store_sifma_as_a_table(&mut rates);
    let before = pillars(&build_group(&rates, usd_group()).unwrap());
    let closed = Date::parse(&before[0].1).unwrap();
    let CalendarRules::Holidays { holidays, .. } = &mut rates.calendar_mut("USNY").rules else {
        panic!("not a table");
    };
    let holiday = BusinessDate::try_from(closed).unwrap();
    let at = holidays.partition_point(|held| *held < holiday);
    holidays.insert(at, holiday);
    let after = pillars(&build_group(&rates, usd_group()).unwrap());
    let next = closed.add_days(1).to_string();
    let moved: Vec<_> = before
        .iter()
        .map(|(helper, pillar)| {
            let pillar = if *pillar == closed.to_string() {
                &next
            } else {
                pillar
            };
            (helper.clone(), pillar.clone())
        })
        .collect();
    assert!(moved != before);
    assert_eq!(after, moved);
}

/// The OIS tenors, in years, of the 30-year SOFR and €STR group.
const LONG_GROUP_YEARS: [u32; 4] = [1, 2, 5, 30];

/// €STR's index, calendar and OIS convention, and its OIS quotes at the long group's
/// tenors.
fn with_estr(rates: &mut Rates) {
    use convex_core::daycounts::DayCountConvention::Act360;
    use convex_core::types::Frequency::Annual;
    let mut put = |key: MasterKey, definition: MasterDefinition| {
        rates
            .references
            .insert((key, Version::new(1).unwrap()), definition);
    };
    put(
        MasterKey::Calendar(ReferenceDataId::new("TARGET").unwrap()),
        calendar("TARGET", BondCalendar::Target2),
    );
    put(
        MasterKey::RateIndex(ReferenceDataId::new("EUR.ESTR").unwrap()),
        MasterDefinition::RateIndex(Box::new(RateIndexDefinition {
            rate_index_id: ReferenceDataId::new("EUR.ESTR").unwrap(),
            index_id: IndexId::new("EUR.ESTR").unwrap(),
            currency: convex_core::Currency::EUR,
            kind: RateIndexKind::Overnight,
            fixing_source: SourceId::new("official-fixings").unwrap(),
            calendar_id: ReferenceDataId::new("TARGET").unwrap(),
            publication_lag_business_days: 1,
            publication_utc_seconds: 7 * 3_600,
            conventions: FloatingConventions::default(),
            effective: effective(),
            provenance: provenance(),
        })),
    );
    let on_target = |mut leg: LegConvention| {
        leg.calendar_id = ReferenceDataId::new("TARGET").unwrap();
        leg
    };
    put(
        MasterKey::Convention(ReferenceDataId::new("EUR-ESTR-OIS").unwrap()),
        MasterDefinition::Convention(Box::new(ConventionDefinition {
            convention_id: ReferenceDataId::new("EUR-ESTR-OIS").unwrap(),
            settings: ConventionSettings::Rates(RatesConvention {
                spot_lag_business_days: 2,
                legs: vec![
                    on_target(leg(LegRate::Fixed, Annual, Act360)),
                    on_target(leg(floating("EUR.ESTR"), Annual, Act360)),
                ],
            }),
            effective: effective(),
            provenance: provenance(),
        })),
    );
    for year in LONG_GROUP_YEARS {
        rates.quote(
            ObservableKind::Ois {
                rate_index_id: ReferenceDataId::new("EUR.ESTR").unwrap(),
            },
            Some(ObservableSchedule::Spot {
                tenor: convex_core::ids::Tenor::Years(year),
            }),
            Some("EUR-ESTR-OIS"),
            PortsUnit::DecimalRate,
            "0.02",
        );
    }
}

/// A SOFR discount curve and its projection, and a €STR discount curve and its
/// projection, each to 30 years.
fn sofr_and_estr_group() -> Vec<CurveDefinition> {
    let years = LONG_GROUP_YEARS;
    let mut group = usd_group();
    group.truncate(2);
    group[0].nodes = years
        .iter()
        .map(|y| calibrated_node(&format!("ois:USD.SOFR:{y}Y"), &format!("{y}Y")))
        .collect();
    let mut discount = rate_curve(
        "D.ESTR",
        json!({"kind": "Discount", "collateral_currency": "EUR"}),
        CurveForm::Calibrated,
        Some(rate_fit()),
        years
            .iter()
            .map(|y| calibrated_node(&format!("ois:EUR.ESTR:{y}Y"), &format!("{y}Y")))
            .collect(),
        &[],
    );
    discount.currency = convex_core::Currency::EUR;
    let mut projection = rate_curve(
        "P.ESTR",
        json!({"kind": "Projection", "index_id": "EUR.ESTR"}),
        CurveForm::OvernightProjection {
            discount: CurveId::new("D.ESTR").unwrap(),
        },
        None,
        vec![],
        &["D.ESTR"],
    );
    projection.currency = convex_core::Currency::EUR;
    group.extend([discount, projection]);
    group
}

/// A group of SOFR and €STR curves to 30 years builds and replays. Its fit reads some
/// 15,000 daily fixings, and its capture holds each index's publication rule, not a
/// decision for each.
#[test]
fn a_thirty_year_sofr_and_estr_group_builds_and_replays() {
    let mut rates = Rates::new();
    rates.quote(
        ObservableKind::Ois {
            rate_index_id: ReferenceDataId::new("USD.SOFR").unwrap(),
        },
        Some(ObservableSchedule::Spot {
            tenor: convex_core::ids::Tenor::Years(30),
        }),
        Some("USD-SOFR-OIS"),
        PortsUnit::DecimalRate,
        "0.036",
    );
    with_estr(&mut rates);
    let capture = build_group(&rates, sofr_and_estr_group())
        .unwrap()
        .calibration
        .unwrap();
    assert_eq!(capture.inputs["publications"], json!([]));
    let rules = &capture.inputs["publication_rules"];
    let indices: Vec<&str> = rules
        .as_array()
        .unwrap()
        .iter()
        .map(|rule| rule["index_id"].as_str().unwrap())
        .collect();
    assert_eq!(indices, ["EUR.ESTR", "USD.SOFR"]);
    assert_eq!(capture.expected["publications"], json!([]));
    assert_eq!(&capture.expected["publication_rules"], rules);
}
