//! The joint zero move of a discount and a projection curve, and a single node's move, on
//! flat-forward, piecewise-constant and monotone-convex curves: each moved curve keeps its
//! own source and method, so moving every node moves the curve by exactly the shift in
//! continuous zeros, between the nodes and in the tails, except where a monotone-convex
//! curve's nonnegative forward bound binds.
#[path = "../../convex/examples/support/quote_fixture.rs"]
mod support;
use convex_analytics::quote_risk::*;
use convex_core::{
    contracts::*, daycounts::DayCountConvention, fixings::FixingSeries, types::Compounding,
    Currency, Date,
};
use convex_curves::{contracts::*, ExtrapolationMethod, InterpolationMethod};

const SHIFT: f64 = 1e-4;
/// Between and on the nodes, before the first positive node and past the last.
const TENORS: [f64; 9] = [0.25, 0.5, 1.0, 1.5, 2.0, 3.0, 5.0, 7.5, 12.0];

#[derive(Debug, Clone, Copy, PartialEq)]
enum Shape {
    FlatForward,
    PiecewiseConstant,
    MonotoneConvex,
}

impl Shape {
    const ALL: [Shape; 3] = [
        Shape::FlatForward,
        Shape::PiecewiseConstant,
        Shape::MonotoneConvex,
    ];

    /// A rising continuous-zero curve in this shape. A flat-forward curve has an origin
    /// node equal to its first interval's zero; a monotone-convex curve has none.
    fn recipe(self, id: &str, role: CurveRole, spread: f64) -> CurveRecipe {
        let mut pillars = vec![(1.0, 0.030), (2.0, 0.032), (3.0, 0.035), (5.0, 0.040)];
        match self {
            Shape::FlatForward => pillars.insert(0, (0.0, 0.030)),
            Shape::PiecewiseConstant => pillars.insert(0, (0.5, 0.028)),
            Shape::MonotoneConvex => {}
        }
        let nodes = zero_nodes(
            pillars
                .into_iter()
                .map(|(tenor, zero)| (tenor, zero + spread)),
        );
        let (interpolation, extrapolation, source) = match self {
            Shape::FlatForward => (
                InterpolationMethod::FlatForward,
                ExtrapolationMethod::FlatForward,
                CurveSource::FlatForward { nodes },
            ),
            Shape::PiecewiseConstant => (
                InterpolationMethod::PiecewiseConstant,
                ExtrapolationMethod::Flat,
                CurveSource::PiecewiseConstant { nodes },
            ),
            Shape::MonotoneConvex => (
                InterpolationMethod::MonotoneConvex,
                ExtrapolationMethod::FlatForward,
                CurveSource::MonotoneConvex { nodes },
            ),
        };
        zero_recipe(id, role, interpolation, extrapolation, source)
    }
}

/// Continuous-zero nodes at `(tenor, zero)` pillars.
fn zero_nodes(pillars: impl IntoIterator<Item = (f64, f64)>) -> Vec<CurveNode> {
    pillars
        .into_iter()
        .map(|(tenor, zero)| CurveNode {
            pillar: CurvePoint::Tenor(tenor),
            quote: MarketQuote {
                value: zero,
                unit: QuoteUnit::DecimalRate,
            },
        })
        .collect()
}

fn zero_recipe(
    id: &str,
    role: CurveRole,
    interpolation: InterpolationMethod,
    extrapolation: ExtrapolationMethod,
    source: CurveSource,
) -> CurveRecipe {
    CurveRecipe {
        key: curve_key(id),
        role,
        currency: Currency::USD,
        reference_date: Date::parse("2026-10-02").unwrap(),
        time_basis: DayCountConvention::Act365Fixed,
        representation: CurveRepresentation::ZeroRates {
            compounding: Compounding::Continuous,
        },
        interpolation,
        extrapolation,
        dependencies: vec![],
        calibration: CalibrationMode::Direct,
        source,
    }
}

fn curve_key(id: &str) -> CurveKey {
    CurveKey {
        id: id.into(),
        version: "v1".into(),
    }
}

fn discount_role() -> CurveRole {
    CurveRole::Discount {
        collateral_currency: Currency::USD,
    }
}

fn projection_role() -> CurveRole {
    CurveRole::Projection {
        index_id: "USD.SUPPLIED.ON".into(),
    }
}

fn curves(recipes: &[CurveRecipe]) -> CurveSet {
    build_curve_set(recipes, &CurveSet::new()).unwrap().curves
}

fn joint_key() -> QuoteRiskKey {
    support::joint_key(&curve_key("discount"), &curve_key("projection")).unwrap()
}

fn node_key(curve: &str, node: usize) -> QuoteRiskKey {
    support::key(
        QuoteType::ZeroRate,
        RiskCoordinate::Zero {
            curve: curve_key(curve),
            node: Some(node),
        },
        QuoteUnit::DecimalRate,
        RiskResponse::FrozenCurves,
        "2Y",
    )
    .unwrap()
}

fn zero(curves: &CurveSet, id: &str, tenor: f64) -> f64 {
    curves
        .get(&curve_key(id))
        .unwrap()
        .query(&CurveQuery::ZeroRate {
            point: CurvePoint::Tenor(tenor),
            compounding: Compounding::Continuous,
            day_count: DayCountConvention::Act365Fixed,
        })
        .unwrap()
        .value
}

/// The grid zeros of `id`.
fn grid_zeros<'a>(curves: &'a CurveSet, id: &str) -> &'a [f64] {
    curves
        .get(&curve_key(id))
        .unwrap()
        .interpolation_grid()
        .unwrap()
        .1
}

/// Asserts the move kept `id`'s source kind, interpolation and extrapolation.
fn assert_same_shape(base: &CurveSet, moved: &CurveSet, id: &str) {
    let base = base.get(&curve_key(id)).unwrap().recipe();
    let moved = moved.get(&curve_key(id)).unwrap().recipe();
    assert_eq!(
        std::mem::discriminant(&moved.source),
        std::mem::discriminant(&base.source),
        "{id}: {:?}",
        moved.source
    );
    assert_eq!(moved.interpolation, base.interpolation, "{id}");
    assert_eq!(moved.extrapolation, base.extrapolation, "{id}");
}

#[test]
fn every_shape_moves_by_exactly_the_shift_everywhere_and_keeps_its_source() {
    for discount in Shape::ALL {
        for projection in Shape::ALL {
            let base = curves(&[
                discount.recipe("discount", discount_role(), 0.0),
                projection.recipe("projection", projection_role(), 0.004),
                discount.recipe("unrelated", discount_role(), 0.01),
            ]);
            for shift in [SHIFT, -SHIFT] {
                let moved = joint_zero_curves(&base, &joint_key(), shift).unwrap();
                for id in ["discount", "projection"] {
                    assert_same_shape(&base, &moved, id);
                    for tenor in TENORS {
                        let change = zero(&moved, id, tenor) - zero(&base, id, tenor);
                        assert!(
                            (change - shift).abs() <= 1e-15,
                            "{discount:?}/{projection:?} {id} at {tenor}: {change:e}"
                        );
                    }
                }
                for tenor in TENORS {
                    assert_eq!(
                        zero(&moved, "unrelated", tenor),
                        zero(&base, "unrelated", tenor)
                    );
                }
            }
        }
    }
}

/// Where a node's instantaneous forward sits at its bound, a moved monotone-convex curve
/// moves by the shift at its pillars but not between them, and a move that would make an
/// interval's forward negative is refused by the model.
#[test]
fn a_monotone_convex_curve_whose_forward_bound_binds_moves_only_at_its_pillars() {
    let steep = |first: f64| {
        zero_recipe(
            "discount",
            discount_role(),
            InterpolationMethod::MonotoneConvex,
            ExtrapolationMethod::Flat,
            CurveSource::MonotoneConvex {
                nodes: zero_nodes([(1.0, first), (2.0, 0.05)]),
            },
        )
    };
    let projection = Shape::MonotoneConvex.recipe("projection", projection_role(), 0.004);
    let base = curves(&[steep(0.001), projection.clone()]);
    let moved = joint_zero_curves(&base, &joint_key(), SHIFT).unwrap();
    assert_same_shape(&base, &moved, "discount");
    for pillar in [1.0, 2.0] {
        let change = zero(&moved, "discount", pillar) - zero(&base, "discount", pillar);
        assert!((change - SHIFT).abs() <= 1e-15, "{pillar}: {change:e}");
    }
    let between = zero(&moved, "discount", 0.5) - zero(&base, "discount", 0.5);
    assert!((between - SHIFT).abs() > SHIFT / 4.0, "{between:e}");

    let near_zero = curves(&[steep(0.00005), projection]);
    let refused = joint_zero_curves(&near_zero, &joint_key(), -SHIFT).unwrap_err();
    assert!(
        refused.to_string().contains("negative interval forward"),
        "{refused}"
    );
}

/// A single node's move keeps the source too: every other node stays, and a flat-forward
/// curve's origin, which must equal its first interval's zero, refuses a move of either.
#[test]
fn a_single_node_move_keeps_the_source_and_a_flat_forward_origin_refuses_one_side() {
    let supplied = curves(&[
        Shape::FlatForward.recipe("discount", discount_role(), 0.0),
        Shape::PiecewiseConstant.recipe("projection", projection_role(), 0.004),
    ]);
    let history = FixingSeries::new(vec![]).unwrap();
    let graph = prepare_quote_risk_graph(
        QuoteRiskGraphInput {
            rates: &[],
            credit: &[],
            cash: &[],
            supplied: &supplied,
            history: &history,
            rate_context: None,
            controls: FitNumericalControls::default(),
        },
        |_, _| unreachable!("no fixing is published for supplied curves"),
    )
    .unwrap();
    for (id, node) in [("discount", 3), ("projection", 1)] {
        let moved = evaluate_quote_graph(&graph, &node_key(id, node), SHIFT)
            .unwrap()
            .curves;
        assert_same_shape(&supplied, &moved, id);
        let expected: Vec<_> = grid_zeros(&supplied, id)
            .iter()
            .enumerate()
            .map(|(i, &zero)| if i == node { zero + SHIFT } else { zero })
            .collect();
        assert_eq!(grid_zeros(&moved, id), expected, "{id} node {node}");
    }
    for node in [0, 1] {
        let refused = evaluate_quote_graph(&graph, &node_key("discount", node), SHIFT).unwrap_err();
        assert!(refused.to_string().contains("origin"), "{refused}");
    }
}
