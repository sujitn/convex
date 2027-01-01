//! What a build read for each node of its curves, and why it left a node out. It is worked out
//! from what the build read, by the rules the build reads by, and never refuses: a build that
//! failed still shows its instruments.

use std::collections::BTreeMap;

use convex_core::contracts::{CurveId, ExactDecimal, ReferenceDataId};
use convex_curves::contracts::CurvePoint;
use convex_ports::curve_definition::{CurveDefinition, NodeDefinition};
use convex_ports::market_data_keys::{MarketDataKey, ObservationSide};
use convex_ports::market_data_set::{OverrideVersion, ResolvedObservation};
use convex_ports::quote_event::QuoteUnit;
use serde::Serialize;

use super::{InstanceRequest, NodeReading, ResolvedNode};

/// What a build read for one curve.
#[derive(Debug)]
pub(crate) struct CurveInputs {
    pub(crate) curve_id: CurveId,
    /// The parallel shift in force of its zero rates or spreads.
    pub(crate) shift: Option<OverrideVersion>,
    /// Its nodes, in definition order.
    pub(crate) nodes: Vec<NodeInput>,
}

/// What a build read for one node, an instrument or a supplied value.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct NodeInput {
    /// The node's label, unique within the curve.
    pub label: ReferenceDataId,
    /// The observable it reads.
    pub market_data_key: MarketDataKey,
    /// The side it reads.
    pub side: ObservationSide,
    /// The observable's unit, which its values are in.
    pub unit: Option<QuoteUnit>,
    /// What the observable's source holds, an overridden node's included.
    pub observed: Option<ResolvedObservation>,
    /// The override read in place of it: the node's own, or its observable's.
    #[serde(rename = "override")]
    pub override_in_force: Option<OverrideVersion>,
    /// The observed convexity an overnight index future's price is adjusted by.
    pub convexity: Option<ConvexityInput>,
    /// The value the curve is built on, with the node's declared spread and its curve's
    /// shift; none where the node is left out.
    pub quote: Option<ExactDecimal>,
    /// Where the curve places it, one a clash left out included; none where it was not read, or
    /// the build failed before it placed its nodes.
    #[serde(skip)]
    pub(crate) pillar: Option<CurvePoint>,
    /// Why it is left out.
    pub omission: Option<NodeOmission>,
}

/// What a build read for the convexity of one overnight index future.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ConvexityInput {
    /// The observable it reads.
    pub market_data_key: MarketDataKey,
    /// What its source holds.
    pub observed: Option<ResolvedObservation>,
    /// The override read in place of it.
    #[serde(rename = "override")]
    pub override_in_force: Option<OverrideVersion>,
}

/// Why a build leaves a node out.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum NodeOmission {
    /// The future's contract settles on no rate the curve gives.
    ContractEnded,
    /// No value is held of this observable. A curve that requires the node is not built.
    NoValue {
        /// The node's observable, or its convexity's.
        market_data_key: MarketDataKey,
    },
    /// Another node's pillar is within the clash policy's gap of its own.
    PillarClash,
    /// Its value may not be read, and its curve is not built.
    Refused {
        /// Why.
        reason: String,
    },
}

/// Where a build placed the nodes it read.
#[derive(Debug, Clone, Default)]
pub(crate) struct NodePillars {
    by_curve: BTreeMap<CurveId, BTreeMap<ReferenceDataId, PlacedNode>>,
}

#[derive(Debug, Clone, Copy)]
struct PlacedNode {
    pillar: CurvePoint,
    /// Whether the clash policies keep it.
    is_kept: bool,
}

impl NodePillars {
    /// Add each of `nodes`, those of `curve_id`, that has a pillar.
    pub(super) fn place(&mut self, curve_id: &CurveId, nodes: &[ResolvedNode<'_>]) {
        let placed = nodes.iter().filter_map(|resolved| {
            let placed = PlacedNode {
                pillar: resolved.pillar?,
                is_kept: resolved.is_kept,
            };
            Some((resolved.node.label.clone(), placed))
        });
        self.by_curve.insert(curve_id.clone(), placed.collect());
    }

    fn get(&self, curve_id: &CurveId, label: &ReferenceDataId) -> Option<PlacedNode> {
        self.by_curve.get(curve_id)?.get(label).copied()
    }
}

impl InstanceRequest<'_> {
    /// What each curve reads for its nodes, and why each node left out is. `pillars` is where
    /// the build placed them; none where it failed before that.
    pub(crate) fn curve_inputs(&self, pillars: Option<&NodePillars>) -> Vec<CurveInputs> {
        let inputs = self.definitions.iter().map(|version| {
            let curve = &version.definition;
            let nodes = curve.nodes.iter();
            CurveInputs {
                curve_id: curve.curve_id.clone(),
                shift: self.shift(curve).cloned(),
                nodes: nodes
                    .map(|node| self.node_input(curve, node, pillars))
                    .collect(),
            }
        });
        inputs.collect()
    }

    fn node_input(
        &self,
        curve: &CurveDefinition,
        node: &NodeDefinition,
        pillars: Option<&NodePillars>,
    ) -> NodeInput {
        let observed = |key: &MarketDataKey| self.observations.values.get(key).cloned();
        let observable = self.observables.get(&node.market_data_key);
        let convexity = node.convexity_key().map(|key| ConvexityInput {
            market_data_key: key.clone(),
            observed: observed(key),
            override_in_force: self.key_override(key).cloned(),
        });
        let placed = pillars.and_then(|pillars| pillars.get(&curve.curve_id, &node.label));
        let quote = match placed {
            Some(PlacedNode { is_kept: false, .. }) => Err(NodeOmission::PillarClash),
            _ => self.node_quote(curve, node),
        };
        NodeInput {
            label: node.label.clone(),
            market_data_key: node.market_data_key.clone(),
            side: node.side,
            unit: observable.map(|observable| observable.unit),
            observed: observed(&node.market_data_key),
            override_in_force: self.node_override(curve, node).cloned(),
            convexity,
            pillar: placed.map(|placed| placed.pillar),
            omission: quote.as_ref().err().cloned(),
            quote: quote.ok(),
        }
    }

    /// The value `node` of `curve` is read at, or why none is.
    fn node_quote(
        &self,
        curve: &CurveDefinition,
        node: &NodeDefinition,
    ) -> Result<ExactDecimal, NodeOmission> {
        match self.read_node(curve, node) {
            Ok(NodeReading::Read { value, .. }) => Ok(value.value),
            Ok(NodeReading::Ended) => Err(NodeOmission::ContractEnded),
            Ok(NodeReading::Missing(key)) => Err(NodeOmission::NoValue {
                market_data_key: key.clone(),
            }),
            Err(error) => Err(NodeOmission::Refused {
                reason: error.to_string(),
            }),
        }
    }
}
