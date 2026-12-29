//! Curve definitions validate their nodes, forms and dependencies on their own, and keep
//! their wire form.
use convex_core::contracts::*;
use convex_ports::curve_definition::*;
use convex_ports::linked_curve_groups::*;
use convex_ports::market_data_keys::{
    MarketDataKey, ObservableKind, ObservableSchedule, ObservationSide,
};
use convex_ports::reference_master::*;
use convex_ports::reference_repository::ReferenceError;
use serde_json::json;

fn time(value: &str) -> UtcTimestamp {
    UtcTimestamp::parse(value).unwrap()
}

fn node(label: &str, key: &str) -> NodeDefinition {
    NodeDefinition {
        label: ReferenceDataId::new(label).unwrap(),
        market_data_key: MarketDataKey::new(key).unwrap(),
        side: ObservationSide::Mid,
        date_rule: NodeDateRule::ModelTime,
        clash: None,
        convexity: None,
        declared_spread: None,
        tolerance: None,
        required: true,
    }
}

fn discount_curve() -> CurveDefinition {
    CurveDefinition {
        curve_id: CurveId::new("D.OIS").unwrap(),
        currency: convex_core::Currency::USD,
        construction: json!({
            "role": {"kind": "Discount", "collateral_currency": "USD"},
            "time_basis": "Act365Fixed", "representation": "DiscountFactors",
            "interpolation": "LogLinear", "extrapolation": "None", "calibration": "Direct"}),
        form: CurveForm::Nodes,
        origin: Some(CurveOrigin {
            value: ExactDecimal::parse("1").unwrap(),
            pillar: OriginPillar::ModelTime,
        }),
        nodes: vec![node("50Y", "curve_value:D.OIS/discount_factor:t50")],
        depends_on: vec![],
        effective: EffectiveInterval {
            from: time("2026-01-01T00:00:00Z"),
            until: None,
        },
        provenance: ReferenceProvenance {
            source: SourceId::new("desk").unwrap(),
            evidence_reference: "curves".into(),
        },
    }
}

/// An observable of `kind` on `schedule`, quoted as a mid.
fn observable(
    kind: convex_ports::market_data_keys::ObservableKind,
    schedule: Option<convex_ports::market_data_keys::ObservableSchedule>,
) -> convex_ports::market_data_keys::ObservableDefinition {
    convex_ports::market_data_keys::ObservableDefinition {
        market_data_key: MarketDataKey::new("any").unwrap(),
        kind,
        schedule,
        convention: None,
        qualifier: None,
        unit: convex_ports::quote_event::QuoteUnit::DecimalRate,
        sides: convex_ports::market_data_keys::SuppliedSides::Mid,
        effective: discount_curve().effective,
        provenance: discount_curve().provenance,
    }
}

fn refused(definition: &CurveDefinition) -> &'static str {
    match definition.validate() {
        Err(ReferenceError::InvalidInput(reason)) => reason,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

#[test]
fn a_definition_keeps_its_wire_form() {
    let definition = discount_curve();
    let wire = serde_json::to_value(MasterDefinition::CurveDefinition(Box::new(
        definition.clone(),
    )))
    .unwrap();
    assert_eq!(
        wire,
        json!({"kind": "curve_definition", "definition": {
            "curve_id": "D.OIS", "currency": "USD",
            "construction": {
                "role": {"kind": "Discount", "collateral_currency": "USD"},
                "time_basis": "Act365Fixed", "representation": "DiscountFactors",
                "interpolation": "LogLinear", "extrapolation": "None", "calibration": "Direct"},
            "form": {"kind": "nodes"},
            "origin": {"value": "1", "pillar": "model_time"},
            "nodes": [{"label": "50Y", "market_data_key": "curve_value:D.OIS/discount_factor:t50",
                       "side": "mid", "date_rule": {"kind": "model_time"}, "required": true}],
            "depends_on": [],
            "effective": {"from": "2026-01-01T00:00:00Z", "until": null},
            "provenance": {"source": "desk", "evidence_reference": "curves"}}})
    );
    let back: MasterDefinition = serde_json::from_value(wire).unwrap();
    assert_eq!(
        back,
        MasterDefinition::CurveDefinition(Box::new(definition))
    );
    assert_eq!(
        back.key().storage_key(),
        "curve_definition/D.OIS",
        "a definition is keyed by its curve"
    );
    assert_eq!(
        MasterKind::CurveDefinition.version_selection(),
        VersionSelection::NewestStarted
    );
    assert_eq!(
        MasterKind::CurveGroup.version_selection(),
        VersionSelection::NewestStarted
    );
    // An unknown field or form is refused, never defaulted.
    let mut unknown = serde_json::to_value(discount_curve()).unwrap();
    unknown["nodes"][0]["weight"] = json!(1);
    assert!(serde_json::from_value::<CurveDefinition>(unknown).is_err());
    let mut form = serde_json::to_value(discount_curve()).unwrap();
    form["form"] = json!({"kind": "parametric"});
    assert!(serde_json::from_value::<CurveDefinition>(form).is_err());
}

#[test]
fn nodes_forms_and_dependencies_are_checked_on_their_own() {
    discount_curve().validate().unwrap();

    let mut many = discount_curve();
    many.nodes = (0..=MAX_CURVE_NODES)
        .map(|n| {
            node(
                &format!("N{n}"),
                &format!("curve_value:D.OIS/discount_factor:t{n}"),
            )
        })
        .collect();
    assert_eq!(
        refused(&many),
        "a curve holds 1 to 1,024 nodes, counting its origin"
    );
    // The origin takes one of the library's 1,024 places.
    many.nodes.pop();
    assert_eq!(
        refused(&many),
        "a curve holds 1 to 1,024 nodes, counting its origin"
    );
    many.origin = None;
    many.validate().unwrap();
    // The library adds a deposit and FRA chain's origin, so the chain leaves it a place.
    many.form = CurveForm::MoneyMarket;
    for node in &mut many.nodes {
        node.date_rule = NodeDateRule::EndDate;
        node.tolerance = Some(ExactDecimal::parse("0.0000001").unwrap());
    }
    assert_eq!(
        refused(&many),
        "a curve holds 1 to 1,024 nodes, counting its origin"
    );
    many.nodes.pop();
    many.validate().unwrap();

    let mut empty = discount_curve();
    empty.nodes.clear();
    assert_eq!(
        refused(&empty),
        "a curve holds 1 to 1,024 nodes, counting its origin"
    );

    let mut twice = discount_curve();
    twice.nodes.push(twice.nodes[0].clone());
    assert_eq!(refused(&twice), "a node's label is unique within its curve");

    // A repriced node declares its tolerance, once its observable shows it is an
    // instrument; a supplied value takes none.
    let mut calibrated = discount_curve();
    calibrated.origin = None;
    calibrated.form = CurveForm::Calibrated;
    calibrated.nodes[0].date_rule = NodeDateRule::EndDate;
    calibrated.validate().unwrap();
    let ois = observable(
        ObservableKind::Ois {
            rate_index_id: ReferenceDataId::new("USD.SOFR").unwrap(),
        },
        Some(ObservableSchedule::Spot {
            tenor: convex_core::ids::Tenor::Years(5),
        }),
    );
    assert_eq!(
        calibrated.check_node(&calibrated.nodes[0], &ois),
        Err(ReferenceError::InvalidInput(
            "a repriced node declares its tolerance"
        ))
    );
    calibrated.nodes[0].tolerance = Some(ExactDecimal::parse("0").unwrap());
    assert_eq!(refused(&calibrated), "a node's tolerance is above 0");
    calibrated.nodes[0].tolerance = Some(ExactDecimal::parse("0.000000000001").unwrap());
    calibrated.validate().unwrap();
    calibrated.nodes = (0..=MAX_CALIBRATED_NODES)
        .map(|n| NodeDefinition {
            tolerance: Some(ExactDecimal::parse("0.000000000001").unwrap()),
            ..node(&format!("N{n}"), "ois:USD.SOFR:5Y")
        })
        .collect();
    assert_eq!(
        refused(&calibrated),
        "a calibrated curve holds 1 to 128 nodes"
    );
    let mut supplied = discount_curve();
    supplied.nodes[0].tolerance = Some(ExactDecimal::parse("0.1").unwrap());
    assert_eq!(
        refused(&supplied),
        "a supplied value takes no repricing tolerance"
    );

    let mut clash = discount_curve();
    clash.nodes[0].clash = Some(ClashPolicy {
        min_gap_days: 0,
        drop: ClashDrop::ThisNode,
    });
    assert_eq!(refused(&clash), "a clash gap is 1 to 3,660 days");

    // Only supplied nodes declare an origin.
    let mut origin = discount_curve();
    origin.form = CurveForm::FlatForward;
    assert_eq!(
        refused(&origin),
        "only a curve of supplied nodes declares its origin"
    );

    // A curve taken whole from another holds no nodes and names its base.
    let base = CurveId::new("P.SOFR").unwrap();
    let mut view = discount_curve();
    view.origin = None;
    view.form = CurveForm::DiscountEquivalent { base: base.clone() };
    assert_eq!(
        refused(&view),
        "a curve taken whole from another holds no nodes"
    );
    view.nodes.clear();
    assert_eq!(
        refused(&view),
        "a curve depends on exactly the curve it is built from, and on none if it is built from its own nodes"
    );
    view.depends_on = vec![base.clone()];
    view.validate().unwrap();
    view.depends_on = vec![base.clone(), base];
    assert_eq!(
        refused(&view),
        "a curve depends on other curves, each named once"
    );
    view.depends_on = vec![view.curve_id.clone()];
    assert_eq!(
        refused(&view),
        "a curve depends on other curves, each named once"
    );

    // A node at an explicit date ends the definition by the end of that date.
    let mut dated = discount_curve();
    dated.nodes[0].date_rule = NodeDateRule::Explicit {
        date: BusinessDate::parse("2027-10-02").unwrap(),
    };
    assert_eq!(
        refused(&dated),
        "a definition with a node at an explicit date ends by the end of that date"
    );
    dated.effective.until = Some(time("2027-10-03T00:00:01Z"));
    assert!(dated.validate().is_err());
    dated.effective.until = Some(time("2027-10-03T00:00:00Z"));
    dated.validate().unwrap();

    let mut construction = discount_curve();
    construction.construction = json!(["Direct"]);
    assert_eq!(
        refused(&construction),
        "a curve's construction is a JSON object"
    );
    let mut deep = json!(1);
    for _ in 0..16 {
        deep = json!({ "a": deep });
    }
    construction.construction = deep;
    assert_eq!(
        refused(&construction),
        "a curve's construction is at most 64 KiB and 16 levels deep"
    );
}

#[test]
fn a_group_names_one_to_sixty_four_curves_once() {
    let group = |count: usize| CurveGroupDefinition {
        group_id: ReferenceDataId::new("USD").unwrap(),
        curves: (0..count)
            .map(|n| CurveId::new(format!("C{n}")).unwrap())
            .collect(),
        depends_on: vec![],
        rebuild: Default::default(),
        effective: EffectiveInterval {
            from: time("2026-01-01T00:00:00Z"),
            until: None,
        },
        provenance: ReferenceProvenance {
            source: SourceId::new("desk").unwrap(),
            evidence_reference: "groups".into(),
        },
    };
    group(1).validate().unwrap();
    group(MAX_GROUP_CURVES).validate().unwrap();
    assert!(group(0).validate().is_err());
    assert!(group(MAX_GROUP_CURVES + 1).validate().is_err());
    let mut twice = group(2);
    twice.curves[1] = twice.curves[0].clone();
    assert!(twice.validate().is_err());
}

/// A chain of `count` groups, each of 16 curves of `nodes` nodes and an origin, whose first
/// reads the one before it.
fn chain_of_groups(
    count: usize,
    nodes: usize,
) -> Vec<(CurveGroupDefinition, Vec<CurveDefinition>)> {
    let curve_id = |group: usize, n: usize| CurveId::new(format!("C{group}.{n}")).unwrap();
    let group_id = |group: usize| ReferenceDataId::new(format!("G{group}")).unwrap();
    let curve = discount_curve();
    let of = |group: usize| {
        let curves: Vec<CurveDefinition> = (0..16)
            .map(|n| CurveDefinition {
                curve_id: curve_id(group, n),
                nodes: vec![curve.nodes[0].clone(); nodes],
                depends_on: (n == 0 && group > 0)
                    .then(|| curve_id(group - 1, 0))
                    .into_iter()
                    .collect(),
                ..curve.clone()
            })
            .collect();
        let group = CurveGroupDefinition {
            group_id: group_id(group),
            curves: curves.iter().map(|curve| curve.curve_id.clone()).collect(),
            depends_on: group.checked_sub(1).map(group_id).into_iter().collect(),
            rebuild: Default::default(),
            effective: curve.effective,
            provenance: curve.provenance.clone(),
        };
        (group, curves)
    };
    (0..count).map(of).collect()
}

/// A group is built with those beneath it, so together they hold what one snapshot may: 64
/// curves, and 4,096 nodes with each curve's origin.
#[test]
fn a_group_and_those_beneath_it_hold_what_a_snapshot_may() {
    let checked = |count: usize, nodes: usize| {
        let groups = chain_of_groups(count, nodes);
        let defined = |id: &ReferenceDataId| {
            let (group, curves) = groups.iter().find(|(group, _)| group.group_id == *id)?;
            Some(DefinedCurveGroup {
                group,
                curves: curves.iter().collect(),
            })
        };
        let (last, _) = groups.last().unwrap();
        order_linked_groups(&last.group_id, defined).map(|ordered| ordered.len())
    };
    assert_eq!(checked(4, 63), Ok(4));
    assert_eq!(checked(4, 64), Err(LinkedGroupError::TooLarge));
    assert_eq!(checked(5, 1), Err(LinkedGroupError::TooLarge));
}

/// Groups are ordered each after those it depends on, however they are linked, and a group
/// written on none leaves the field out.
#[test]
fn linked_groups_are_ordered_after_those_they_depend_on() {
    let id = |id: &str| ReferenceDataId::new(id).unwrap();
    let ids = |ids: &[&str]| ids.iter().map(|name| id(name)).collect::<Vec<_>>();
    let ordered = |root: &str, links: &[(&str, &[&str])]| {
        let links: Vec<_> = links.iter().map(|(of, on)| (id(of), ids(on))).collect();
        let depends_on = |of: &ReferenceDataId| {
            let link = links.iter().find(|(id, _)| id == of);
            link.map(|(_, on)| on.as_slice())
        };
        let root = id(root);
        let ordered = dependency_ordered_groups(&root, depends_on)?;
        Ok(ordered
            .into_iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>())
    };
    let shared: [(&str, &[&str]); 4] =
        [("D", &["B", "C"]), ("C", &["A"]), ("B", &["A"]), ("A", &[])];
    assert_eq!(ordered("D", &shared).unwrap(), ["A", "B", "C", "D"]);
    assert_eq!(ordered("B", &shared).unwrap(), ["A", "B"]);
    assert_eq!(
        ordered("B", &[("B", &["A"])]),
        Err(LinkedGroupError::Undefined(id("A")))
    );
    assert_eq!(
        ordered("C", &[("C", &["B"]), ("B", &["A"]), ("A", &["B"])]),
        Err(LinkedGroupError::Cycle(id("B")))
    );
    let [(alone, _), (linked, _)] = chain_of_groups(2, 1).try_into().unwrap();
    let depends_on = |group: &CurveGroupDefinition| {
        let wire = serde_json::to_value(group).unwrap();
        wire.get("depends_on").cloned()
    };
    assert_eq!(depends_on(&alone), None);
    assert_eq!(depends_on(&linked), Some(json!(["G0"])));
}

/// A group's rebuild is read typed: an interval in milliseconds, a time of day in seconds
/// and a parsed cron schedule. An unknown field, an unparsable schedule or an interval out of
/// bounds is refused, and a group stored without one rebuilds on each change.
#[test]
fn a_group_rebuilds_on_a_typed_trigger() {
    use convex_ports::config::UpdateFrequency;
    let group = |rebuild: Option<serde_json::Value>| {
        let mut group = json!({
            "group_id": "USD", "curves": ["D.OIS"],
            "effective": {"from": "2026-01-01T00:00:00Z", "until": null},
            "provenance": {"source": "desk", "evidence_reference": "groups"},
        });
        if let Some(rebuild) = rebuild {
            group["rebuild"] = rebuild;
        }
        serde_json::from_value::<CurveGroupDefinition>(group)
    };
    assert_eq!(group(None).unwrap().rebuild, UpdateFrequency::Immediate {});
    let throttled = group(Some(json!({"kind": "throttled", "interval_ms": 500}))).unwrap();
    assert_eq!(
        throttled.rebuild,
        UpdateFrequency::Throttled { interval_ms: 500 }
    );
    let scheduled = group(Some(json!({"kind": "scheduled", "cron": "0 */5 * * * *"}))).unwrap();
    let UpdateFrequency::Scheduled { cron } = &scheduled.rebuild else {
        panic!("{:?}", scheduled.rebuild);
    };
    assert_eq!(cron.source(), "0 */5 * * * *");
    // The schedule is written as it was read.
    assert_eq!(
        serde_json::to_value(&scheduled.rebuild).unwrap(),
        json!({"kind": "scheduled", "cron": "0 */5 * * * *"})
    );
    for refused in [
        json!({"kind": "immediate", "interval_ms": 500}),
        json!({"kind": "throttled", "interval_ms": 500, "jitter_ms": 10}),
        json!({"kind": "scheduled", "cron": "every five minutes"}),
        json!({"kind": "end_of_day", "time": "16:00:00"}),
    ] {
        assert!(group(Some(refused.clone())).is_err(), "{refused}");
    }
    for (rebuild, reason) in [
        (
            json!({"kind": "interval", "interval_ms": 0}),
            "an update interval is 1 to 86,400,000 milliseconds",
        ),
        (
            json!({"kind": "end_of_day", "utc_seconds": 86_400}),
            "an end-of-day update is at a time of day",
        ),
    ] {
        let group = group(Some(rebuild)).unwrap();
        assert_eq!(
            group.validate().unwrap_err(),
            ReferenceError::InvalidInput(reason)
        );
    }
}

/// Every instrument kind a calibrated curve reads takes a node at its end date; a curve
/// value, a fixing or a future's convexity is not an instrument.
#[test]
fn a_calibrated_node_reads_any_instrument_at_its_end_date() {
    use convex_core::ids::{CurrencyPair, Tenor, YearMonth};
    use convex_ports::market_data_keys::*;
    let id = |text: &str| ReferenceDataId::new(text).unwrap();
    let spot = Some(ObservableSchedule::Spot {
        tenor: Tenor::Years(5),
    });
    let pair = CurrencyPair {
        base: convex_core::Currency::EUR,
        quote: convex_core::Currency::USD,
    };
    let kinds = [
        (
            ObservableKind::Deposit {
                rate_index_id: id("USD.TERM3M"),
            },
            spot.clone(),
        ),
        (
            ObservableKind::Ois {
                rate_index_id: id("USD.SOFR"),
            },
            spot.clone(),
        ),
        (
            ObservableKind::OisFuture {
                rate_index_id: id("USD.SOFR"),
                futures_id: InstrumentId::new("SR1").unwrap(),
            },
            Some(ObservableSchedule::Imm {
                contract: YearMonth::new(2027, 3),
            }),
        ),
        (
            ObservableKind::Swap {
                rate_index_id: id("USD.TERM3M"),
            },
            spot.clone(),
        ),
        (
            ObservableKind::Fra {
                rate_index_id: id("USD.TERM3M"),
            },
            Some(ObservableSchedule::ForwardStart {
                start: Tenor::Months(3),
                tenor: Tenor::Months(3),
            }),
        ),
        (
            ObservableKind::RateFuture {
                rate_index_id: id("USD.TERM3M"),
                futures_id: InstrumentId::new("SR3").unwrap(),
            },
            Some(ObservableSchedule::Imm {
                contract: YearMonth::new(2027, 3),
            }),
        ),
        (
            ObservableKind::TenorBasis {
                rate_index_id: id("USD.TERM3M"),
                basis_rate_index_id: id("USD.TERM6M"),
            },
            spot.clone(),
        ),
        (
            ObservableKind::CrossCurrencyBasis {
                pair: pair.clone(),
                rate_index_id: id("EUR.ESTR"),
            },
            spot.clone(),
        ),
        (
            ObservableKind::RepoRate {
                collateral_id: id("UST-GC"),
                currency: convex_core::Currency::USD,
            },
            spot.clone(),
        ),
        (
            ObservableKind::FxSwapPoints { pair: pair.clone() },
            spot.clone(),
        ),
        (
            ObservableKind::CdsParSpread {
                entity_id: EntityId::new("ACME").unwrap(),
                seniority: id("senior_unsecured"),
                currency: convex_core::Currency::USD,
            },
            spot.clone(),
        ),
        (
            ObservableKind::CdsUpfront {
                entity_id: EntityId::new("ACME").unwrap(),
                seniority: id("senior_unsecured"),
                currency: convex_core::Currency::USD,
                running_coupon_bps: 100,
            },
            spot.clone(),
        ),
        (
            ObservableKind::BondLevel {
                instrument_id: InstrumentId::new("UST-10Y").unwrap(),
                measure: LevelMeasure::Yield,
            },
            None,
        ),
    ];
    let mut curve = discount_curve();
    curve.form = CurveForm::Calibrated;
    let mut end_date = node("5Y", "any");
    end_date.date_rule = NodeDateRule::EndDate;
    end_date.tolerance = Some(ExactDecimal::parse("0.0000001").unwrap());
    for (kind, schedule) in kinds {
        let is_overnight_future = matches!(kind, ObservableKind::OisFuture { .. });
        let node = NodeDefinition {
            convexity: is_overnight_future.then_some(NodeConvexity::Zero {}),
            ..end_date.clone()
        };
        curve
            .check_node(&node, &observable(kind.clone(), schedule))
            .unwrap_or_else(|error| panic!("{kind:?}: {error:?}"));
    }
    // An FX spot reprices nothing: it sits at its settlement, with no tolerance or clash,
    // and supplies its forwards' spot.
    let spot_rate = observable(ObservableKind::FxSpot { pair }, None);
    let mut at_spot = node("SPOT", "any");
    at_spot.date_rule = NodeDateRule::EndDate;
    curve.check_node(&at_spot, &spot_rate).unwrap();
    let refused_spot = |node: &NodeDefinition| {
        assert_eq!(
            curve.check_node(node, &spot_rate),
            Err(ReferenceError::InvalidInput(
                "an FX spot node sits at its settlement, with no tolerance or clash"
            ))
        );
    };
    refused_spot(&end_date);
    refused_spot(&NodeDefinition {
        clash: Some(ClashPolicy {
            min_gap_days: 1,
            drop: ClashDrop::ThisNode,
        }),
        ..at_spot.clone()
    });
    refused_spot(&NodeDefinition {
        date_rule: NodeDateRule::Explicit {
            date: BusinessDate::parse("2027-01-04").unwrap(),
        },
        ..at_spot
    });
    let mut model_time = node("50Y", "any");
    model_time.date_rule = NodeDateRule::ModelTime;
    for kind in [
        ObservableKind::CurveValue {
            curve_id: CurveId::new("D.OIS").unwrap(),
            measure: CurveValueMeasure::ZeroRate,
        },
        ObservableKind::Fixing {
            index_id: IndexId::new("USD.SOFR").unwrap(),
        },
        ObservableKind::FuturesConvexity {
            rate_index_id: id("USD.SOFR"),
            futures_id: InstrumentId::new("SR1").unwrap(),
        },
    ] {
        assert!(curve
            .check_node(&model_time, &observable(kind, None))
            .is_err());
    }
    // An inflation curve takes zero-coupon inflation swaps, which no other form does, at
    // their maturities.
    let cpi = || IndexId::new("US.CPI").unwrap();
    let zero_coupon = observable(
        ObservableKind::InflationZeroCoupon { index_id: cpi() },
        spot.clone(),
    );
    let year_on_year = observable(
        ObservableKind::InflationYearOnYear { index_id: cpi() },
        spot,
    );
    assert!(curve.check_node(&end_date, &zero_coupon).is_err());
    assert!(curve.check_node(&end_date, &year_on_year).is_err());
    curve.form = CurveForm::ZeroCouponInflationSwaps;
    curve.check_node(&end_date, &zero_coupon).unwrap();
    assert!(curve.check_node(&end_date, &year_on_year).is_err());
    let off_maturity = NodeDefinition {
        date_rule: NodeDateRule::Explicit {
            date: BusinessDate::parse("2027-01-04").unwrap(),
        },
        ..end_date
    };
    assert_eq!(
        curve.check_node(&off_maturity, &zero_coupon),
        Err(ReferenceError::InvalidInput(
            "a money market or inflation curve's node sits at its instrument's end date"
        ))
    );
}

/// An overnight index future's node, and no other, states its convexity, zero or a key's
/// value, and takes no spread beside it. It sits where its contract's last rate ends.
#[test]
fn an_overnight_future_node_states_its_convexity() {
    use convex_core::ids::{Tenor, YearMonth};
    use convex_ports::market_data_keys::*;
    let rate_index_id = ReferenceDataId::new("USD.SOFR").unwrap();
    let contract = Some(ObservableSchedule::Imm {
        contract: YearMonth::new(2027, 3),
    });
    let future = ObservableKind::OisFuture {
        rate_index_id: rate_index_id.clone(),
        futures_id: InstrumentId::new("SR3H7").unwrap(),
    };
    let future = observable(future, contract);
    let tenor = Tenor::Years(5);
    let ois = observable(
        ObservableKind::Ois { rate_index_id },
        Some(ObservableSchedule::Spot { tenor }),
    );
    let mut curve = discount_curve();
    curve.form = CurveForm::Calibrated;
    let refusal = |node: &NodeDefinition, observable| match curve.check_node(node, observable) {
        Err(ReferenceError::InvalidInput(reason)) => reason,
        other => panic!("expected a refusal, got {other:?}"),
    };
    let mut stated = node("SR3H7", "any");
    stated.date_rule = NodeDateRule::EndDate;
    stated.tolerance = Some(ExactDecimal::parse("0.0000000001").unwrap());
    let states_it = "an overnight index future's node, and no other, states its convexity";
    assert_eq!(refusal(&stated, &future), states_it);
    curve.check_node(&stated, &ois).unwrap();
    for (convexity, wire) in [
        (NodeConvexity::Zero {}, json!({"kind": "zero"})),
        (
            NodeConvexity::Observed {
                market_data_key: MarketDataKey::new("futures_convexity:USD.SOFR:imm.2027-03")
                    .unwrap(),
            },
            json!({"kind": "observed",
                   "market_data_key": "futures_convexity:USD.SOFR:imm.2027-03"}),
        ),
    ] {
        stated.convexity = Some(convexity);
        curve.check_node(&stated, &future).unwrap();
        assert_eq!(refusal(&stated, &ois), states_it);
        assert_eq!(serde_json::to_value(&stated).unwrap()["convexity"], wire);
        assert_eq!(
            serde_json::from_value::<NodeDefinition>(json!(stated)).unwrap(),
            stated
        );
    }
    let dated = NodeDefinition {
        date_rule: NodeDateRule::Explicit {
            date: BusinessDate::parse("2027-06-17").unwrap(),
        },
        ..stated.clone()
    };
    assert_eq!(
        refusal(&dated, &future),
        "an overnight index future's node sits where its contract's last rate ends"
    );
    stated.declared_spread = Some(ExactDecimal::parse("0.01").unwrap());
    assert_eq!(
        refusal(&stated, &future),
        "an overnight index future's node takes no declared spread beside its convexity"
    );
}

/// A node's instrument is in its curve's currency, and a money market node sits at its
/// instrument's end, which is all its stored recipe can say.
#[test]
fn a_node_fits_its_curves_currency_and_form() {
    use convex_core::ids::Tenor;
    use convex_ports::market_data_keys::*;
    let spot = || {
        Some(ObservableSchedule::Spot {
            tenor: Tenor::Months(3),
        })
    };
    let repo = |currency| {
        observable(
            ObservableKind::RepoRate {
                collateral_id: ReferenceDataId::new("GC").unwrap(),
                currency,
            },
            spot(),
        )
    };
    let mut curve = discount_curve();
    curve.form = CurveForm::Calibrated;
    let mut at_end = node("3M", "any");
    at_end.date_rule = NodeDateRule::EndDate;
    at_end.tolerance = Some(ExactDecimal::parse("0.0000001").unwrap());
    curve
        .check_node(&at_end, &repo(convex_core::Currency::USD))
        .unwrap();
    assert!(curve
        .check_node(&at_end, &repo(convex_core::Currency::EUR))
        .is_err());

    let deposit = observable(
        ObservableKind::Deposit {
            rate_index_id: ReferenceDataId::new("USD.TERM3M").unwrap(),
        },
        spot(),
    );
    curve.form = CurveForm::MoneyMarket;
    curve.check_node(&at_end, &deposit).unwrap();
    let mut dated = at_end;
    dated.date_rule = NodeDateRule::Explicit {
        date: BusinessDate::parse("2026-06-30").unwrap(),
    };
    assert!(curve.check_node(&dated, &deposit).is_err());
}
