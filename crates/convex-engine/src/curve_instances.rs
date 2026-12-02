//! Curve instances: a group's curve definitions plus one set of resolved observations,
//! built into the records pricing already reads.
//!
//! A native curve (supplied values, a dated deposit and FRA chain, or a curve taken from
//! another) becomes today's [`SnapshotCurveRecipe`], so the curve store, replay and
//! pricing read it unchanged. A calibrated curve becomes a calibration capture, which
//! the snapshot that uses it holds and replays. Each record names the definition, group
//! and set versions behind it. Units are never converted, and an exact decimal becomes a
//! binary64 by the correctly rounded parse of its own text.
#![forbid(unsafe_code)]
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod calibrated;
mod construction;
mod dates;

pub use calibrated::FitSettings;
pub use construction::{
    admit_curve_definition, library_unit, Construction, DefinitionRole, PendingCurveRole,
};

use std::collections::{BTreeMap, BTreeSet};

use convex_core::contracts::{
    BusinessDate, CurveId, DataQuality, ExactDecimal, InputVersion, ModelId, ReferenceDataId,
    SourceId, UtcTimestamp, Version,
};
use convex_core::Date;
use convex_curves::contracts::{
    CurveContractError, CurveKey, CurveNode, CurvePoint, CurveRecipe, CurveSource, MarketQuote,
};
use convex_ports::calibration::SnapshotCalibration;
use convex_ports::curve_definition::{
    ClashDrop, CurveDefinition, CurveForm, CurveGroupDefinition, NodeDateRule, NodeDefinition,
    OriginPillar,
};
use convex_ports::market_data_keys::{MarketDataKey, ObservableDefinition, ObservationSide};
use convex_ports::quote_event::QuoteUnit;
use convex_ports::reference_master::{MasterDefinition, MasterKey, ReferencePin};
use convex_ports::snapshot::SnapshotCurveRecipe;
use convex_ports::TraitError;

/// Why no instance was built. Nothing partial is returned.
#[derive(Debug, thiserror::Error)]
pub enum CurveInstanceError {
    /// The definitions, observables or observations are inconsistent.
    #[error("{0}")]
    Invalid(&'static str),
    /// A required node has no value.
    #[error("curve {curve} node {label} has no value for {market_data_key}")]
    Missing {
        /// The curve.
        curve: CurveId,
        /// The node's label.
        label: ReferenceDataId,
        /// The key it reads.
        market_data_key: MarketDataKey,
    },
    /// Accepted as configuration, but the library cannot build it. Nothing is
    /// approximated.
    #[error("{kind} is not built: {reason}")]
    Unsupported {
        /// What is refused.
        kind: &'static str,
        /// Why.
        reason: &'static str,
    },
    /// The library refused the built recipe.
    #[error(transparent)]
    Native(#[from] CurveContractError),
    /// The library refused the calibrated curves' fit.
    #[error(transparent)]
    Calibration(Box<crate::calibration_replay::CalibrationReplayError>),
    /// A built record failed its own bounds.
    #[error(transparent)]
    Record(#[from] TraitError),
    /// A library value did not encode.
    #[error(transparent)]
    Encoding(#[from] serde_json::Error),
}

/// Where an instance's values came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ObservationOrigin {
    /// One business date's version of a market data set.
    Set {
        /// The set.
        set_id: ReferenceDataId,
        /// Its business date.
        business_date: BusinessDate,
        /// The version read.
        version: Version,
    },
    /// The Live runtime's latest observations.
    LiveSnapshot,
    /// Values supplied directly, as a test supplies them.
    Supplied,
}

/// One key's value from the one source used for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedObservation {
    /// The source the value came from; a key's value is never composited.
    pub source: SourceId,
    /// The unit of every side, the observable's own.
    pub unit: QuoteUnit,
    /// Bid, if supplied.
    pub bid: Option<ExactDecimal>,
    /// Ask, if supplied.
    pub ask: Option<ExactDecimal>,
    /// Mid, if supplied.
    pub mid: Option<ExactDecimal>,
    /// The value's quality.
    pub quality: DataQuality,
    /// When the source observed it.
    pub source_time: UtcTimestamp,
    /// Its immutable revision, as its source numbers it.
    pub revision: Version,
}

impl ResolvedObservation {
    fn side(&self, side: ObservationSide) -> Option<ExactDecimal> {
        match side {
            ObservationSide::Bid => self.bid,
            ObservationSide::Ask => self.ask,
            ObservationSide::Mid => self.mid,
        }
    }
}

/// The values one build reads, keyed by market data key, and where they came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedObservations {
    /// Where they came from.
    pub origin: ObservationOrigin,
    /// One value per key.
    pub values: BTreeMap<MarketDataKey, ResolvedObservation>,
}

/// One curve definition version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DefinitionVersion {
    /// Its reference master version.
    pub version: Version,
    /// The definition.
    pub definition: CurveDefinition,
}

/// What every record one build writes carries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstanceStamp {
    /// The library key version of every curve the build writes, which its dependants
    /// name.
    pub label: String,
    /// The record version of every curve the build writes.
    pub version: Version,
    /// When the records are written; no earlier than any value they read.
    pub recorded_at: UtcTimestamp,
    /// The records' provenance.
    pub source: SourceId,
    /// The construction revision recorded with them.
    pub model_id: ModelId,
    /// Their freshness budget, 1 to 86,400,000 milliseconds.
    pub max_age_ms: i64,
}

/// One build: a group's definitions, their observables and the values they read.
#[derive(Debug, Clone, Copy)]
pub struct InstanceRequest<'a> {
    /// The group and its version, if the curves were defined as one.
    pub group: Option<(&'a CurveGroupDefinition, Version)>,
    /// Each curve's definition version.
    pub definitions: &'a [DefinitionVersion],
    /// The definition of every key a node reads.
    pub observables: &'a BTreeMap<MarketDataKey, ObservableDefinition>,
    /// The values read.
    pub observations: &'a ResolvedObservations,
    /// Each resource a definition or observable pins, at its pinned version: rates
    /// conventions, rate indices and calendars.
    pub references: &'a BTreeMap<(MasterKey, Version), MasterDefinition>,
    /// The curves' reference date.
    pub reference_date: Date,
    /// What every written record carries.
    pub stamp: &'a InstanceStamp,
}

impl<'a> InstanceRequest<'a> {
    /// The resource `pin` names, of kind `key`.
    pub(crate) fn resource(
        &self,
        key: &MasterKey,
        pin: &ReferencePin,
    ) -> Result<&'a MasterDefinition, CurveInstanceError> {
        self.references
            .get(&(key.clone(), pin.version))
            .ok_or(CurveInstanceError::Invalid(
                "every resource a build reads is supplied at its pinned version",
            ))
    }
}

/// What one build wrote.
#[derive(Debug, Clone, PartialEq)]
pub struct CurveInstances {
    /// Native curves, as curve store records, dependencies first.
    pub recipes: Vec<SnapshotCurveRecipe>,
    /// The calibrated curves' capture, if the group has any.
    pub calibration: Option<SnapshotCalibration>,
}

/// Build every curve the request defines, dependencies first.
pub fn build_curve_instances(
    request: InstanceRequest<'_>,
) -> Result<CurveInstances, CurveInstanceError> {
    let order = build_order(request)?;
    // A calibrated discount curve's overnight projection is fitted with it.
    let fitted: BTreeSet<&CurveId> = order
        .iter()
        .filter(|definition| definition.definition.form == CurveForm::Calibrated)
        .map(|definition| &definition.definition.curve_id)
        .collect();
    let mut recipes = Vec::new();
    let mut calibrated = Vec::new();
    let mut read: BTreeMap<&CurveId, (UtcTimestamp, DataQuality)> = BTreeMap::new();
    for definition in order {
        let construction = Construction::decode(&definition.definition)
            .map_err(|_| CurveInstanceError::Invalid("a curve's construction does not decode"))?;
        let role = construction.library_role()?.clone();
        match &definition.definition.form {
            CurveForm::Calibrated => {
                calibrated.push(definition);
                continue;
            }
            CurveForm::OvernightProjection { discount } if fitted.contains(discount) => continue,
            _ => {}
        }
        if definition
            .definition
            .depends_on
            .iter()
            .any(|dependency| fitted.contains(dependency))
        {
            return Err(CurveInstanceError::Unsupported {
                kind: "native curve over a calibrated curve",
                reason:
                    "a calibrated curve exists only in its capture, which no stored recipe reads",
            });
        }
        let mut nodes = resolve_nodes(&definition.definition, request)?;
        if definition.definition.form == CurveForm::MoneyMarket {
            for node in &mut nodes {
                let (terms, _) = dates::money_market_terms(
                    node.observable,
                    request,
                    construction.fra_settlement,
                )?;
                node.pillar = Some(CurvePoint::Date(dated_pillar(node.node, &terms)?));
            }
        }
        let nodes = drop_clashes(nodes);
        let (source_time, quality) = read_of(&nodes, &definition.definition.depends_on, &read)
            .ok_or(CurveInstanceError::Invalid(
                "a curve reads at least one value, itself or through its dependencies",
            ))?;
        read.insert(&definition.definition.curve_id, (source_time, quality));
        let recipe = CurveRecipe {
            key: key(&definition.definition.curve_id, request.stamp),
            role,
            currency: definition.definition.currency,
            reference_date: request.reference_date,
            time_basis: construction.time_basis,
            representation: construction.representation,
            interpolation: construction.interpolation,
            extrapolation: construction.extrapolation,
            dependencies: definition
                .definition
                .depends_on
                .iter()
                .map(|id| key(id, request.stamp))
                .collect(),
            calibration: construction.calibration.clone(),
            source: native_source(&definition.definition, &construction, nodes, request)?,
        };
        recipes.push(SnapshotCurveRecipe {
            schema_version: 1,
            curve_id: definition.definition.curve_id.clone(),
            version: request.stamp.version,
            source_time,
            recorded_at: request.stamp.recorded_at,
            source: request.stamp.source.clone(),
            model_id: request.stamp.model_id.clone(),
            input_versions: input_versions(definition, request)?,
            quality,
            max_age_ms: request.stamp.max_age_ms,
            recipe: serde_json::to_value(&recipe)?,
        });
    }
    for record in &recipes {
        record.validate()?;
        if record.source_time > record.recorded_at {
            return Err(CurveInstanceError::Invalid(
                "an instance is recorded no earlier than the values it reads",
            ));
        }
    }
    // The library builds the native graph whole, or refuses it.
    if !recipes.is_empty() {
        crate::curve_replay::rebuild_curve_recipes(&recipes).map_err(|error| match error {
            crate::curve_replay::CurveReplayError::Native(error) => {
                CurveInstanceError::Native(error)
            }
            crate::curve_replay::CurveReplayError::Record(error) => {
                CurveInstanceError::Record(error)
            }
            crate::curve_replay::CurveReplayError::Payload(error) => {
                CurveInstanceError::Encoding(error)
            }
            crate::curve_replay::CurveReplayError::Calibration(_) => {
                CurveInstanceError::Invalid("a native curve needs no calibration capture")
            }
        })?;
    }
    let calibration = if calibrated.is_empty() {
        None
    } else {
        Some(calibrated::build(&calibrated, &recipes, request)?)
    };
    Ok(CurveInstances {
        recipes,
        calibration,
    })
}

/// The library key a build writes for `curve`.
fn key(curve: &CurveId, stamp: &InstanceStamp) -> CurveKey {
    CurveKey {
        id: curve.as_str().to_owned(),
        version: stamp.label.clone(),
    }
}

/// The definitions in dependency order: each after every curve it depends on. A
/// dependency must be one of the request's curves, and a group must hold them all.
fn build_order<'a>(
    request: InstanceRequest<'a>,
) -> Result<Vec<&'a DefinitionVersion>, CurveInstanceError> {
    let by_id: BTreeMap<&CurveId, &DefinitionVersion> = request
        .definitions
        .iter()
        .map(|definition| (&definition.definition.curve_id, definition))
        .collect();
    if by_id.len() != request.definitions.len() {
        return Err(CurveInstanceError::Invalid(
            "a build defines each curve once",
        ));
    }
    if let Some((group, _)) = request.group {
        if group.curves.len() != by_id.len()
            || group.curves.iter().any(|id| !by_id.contains_key(id))
        {
            return Err(CurveInstanceError::Invalid(
                "a group's build defines exactly its curves",
            ));
        }
    }
    let mut order: Vec<&DefinitionVersion> = Vec::with_capacity(by_id.len());
    let mut placed: BTreeSet<&CurveId> = BTreeSet::new();
    let mut visiting: BTreeSet<&CurveId> = BTreeSet::new();
    fn visit<'a>(
        definition: &'a DefinitionVersion,
        by_id: &BTreeMap<&CurveId, &'a DefinitionVersion>,
        placed: &mut BTreeSet<&'a CurveId>,
        visiting: &mut BTreeSet<&'a CurveId>,
        order: &mut Vec<&'a DefinitionVersion>,
    ) -> Result<(), CurveInstanceError> {
        let id = &definition.definition.curve_id;
        if placed.contains(id) {
            return Ok(());
        }
        if !visiting.insert(id) {
            return Err(CurveInstanceError::Invalid(
                "a curve's dependencies never lead back to it",
            ));
        }
        for dependency in &definition.definition.depends_on {
            let dependency = by_id.get(dependency).ok_or(CurveInstanceError::Invalid(
                "a curve depends only on curves built with it",
            ))?;
            visit(dependency, by_id, placed, visiting, order)?;
        }
        visiting.remove(id);
        placed.insert(id);
        order.push(definition);
        Ok(())
    }
    for definition in request.definitions {
        visit(definition, &by_id, &mut placed, &mut visiting, &mut order)?;
    }
    Ok(order)
}

/// A node with its pillar, its value in the observable's own unit, and when the value
/// was observed.
#[derive(Debug, Clone)]
struct ResolvedNode<'a> {
    node: &'a NodeDefinition,
    observable: &'a ObservableDefinition,
    /// Known from the node's rule, or from its instrument's terms once built.
    pillar: Option<CurvePoint>,
    quote: MarketQuote,
    source_time: UtcTimestamp,
    quality: DataQuality,
    revision: Version,
}

/// Each node's value, and its pillar where its rule alone places it, without the optional
/// nodes that have no value.
fn resolve_nodes<'a>(
    definition: &'a CurveDefinition,
    request: InstanceRequest<'a>,
) -> Result<Vec<ResolvedNode<'a>>, CurveInstanceError> {
    let mut nodes = Vec::with_capacity(definition.nodes.len());
    for node in &definition.nodes {
        let observable =
            request
                .observables
                .get(&node.market_data_key)
                .ok_or(CurveInstanceError::Invalid(
                    "every key a node reads has its definition",
                ))?;
        let missing = || CurveInstanceError::Missing {
            curve: definition.curve_id.clone(),
            label: node.label.clone(),
            market_data_key: node.market_data_key.clone(),
        };
        let Some(value) = request.observations.values.get(&node.market_data_key) else {
            if node.required {
                return Err(missing());
            }
            continue;
        };
        if value.unit != observable.unit {
            return Err(CurveInstanceError::Invalid(
                "a value is in its observable's unit",
            ));
        }
        if value.quality == DataQuality::Invalid {
            return Err(CurveInstanceError::Invalid(
                "an invalid value builds no curve",
            ));
        }
        let Some(side) = value.side(node.side) else {
            if node.required {
                return Err(missing());
            }
            continue;
        };
        let side = match node.declared_spread {
            Some(spread) => side
                .decimal()
                .checked_add(spread.decimal())
                .map(ExactDecimal::new)
                .ok_or(CurveInstanceError::Invalid(
                    "a declared spread overflows its value",
                ))?,
            None => side,
        };
        let unit = library_unit(observable.unit).ok_or(CurveInstanceError::Invalid(
            "a node's unit is one a curve takes",
        ))?;
        let pillar = match &node.date_rule {
            NodeDateRule::ModelTime => match &observable.schedule {
                Some(convex_ports::market_data_keys::ObservableSchedule::ModelTime { years }) => {
                    Some(CurvePoint::Tenor(binary64(*years)?))
                }
                _ => {
                    return Err(CurveInstanceError::Invalid(
                        "a model-time node reads a curve value at a model time",
                    ))
                }
            },
            NodeDateRule::Explicit { date } => Some(CurvePoint::Date(date.date())),
            // A dated instrument's pillar comes from its terms, built with them.
            NodeDateRule::EndDate | NodeDateRule::LastFixing => None,
        };
        nodes.push(ResolvedNode {
            node,
            observable,
            pillar,
            quote: MarketQuote {
                value: binary64(side)?,
                unit,
            },
            source_time: value.source_time,
            quality: value.quality,
            revision: value.revision,
        });
    }
    Ok(nodes)
}

/// A dated money market node's pillar: its instrument's end, or an FRA's fixing date.
fn dated_pillar(
    node: &NodeDefinition,
    terms: &convex_curves::contracts::MoneyMarketTerms,
) -> Result<Date, CurveInstanceError> {
    use convex_curves::contracts::MoneyMarketTerms;
    Ok(match (&node.date_rule, terms) {
        (NodeDateRule::Explicit { date }, _) => date.date(),
        (NodeDateRule::LastFixing, MoneyMarketTerms::Fra { fixing_date, .. }) => *fixing_date,
        (NodeDateRule::EndDate, MoneyMarketTerms::Deposit { maturity_date, .. }) => *maturity_date,
        (NodeDateRule::EndDate, MoneyMarketTerms::Fra { end_date, .. }) => *end_date,
        _ => {
            return Err(CurveInstanceError::Invalid(
                "a money market node sits at its end date or its last fixing",
            ))
        }
    })
}

/// The latest source time and worst quality among a curve's values and its
/// dependencies', or none if it reads nothing.
fn read_of(
    nodes: &[ResolvedNode<'_>],
    depends_on: &[CurveId],
    read: &BTreeMap<&CurveId, (UtcTimestamp, DataQuality)>,
) -> Option<(UtcTimestamp, DataQuality)> {
    nodes
        .iter()
        .map(|node| (node.source_time, node.quality))
        .chain(depends_on.iter().filter_map(|id| read.get(id).copied()))
        .reduce(|(time, quality), (other_time, other_quality)| {
            (time.max(other_time), worse(quality, other_quality))
        })
}

/// The worse of two qualities.
fn worse(one: DataQuality, other: DataQuality) -> DataQuality {
    let rank = |quality: DataQuality| match quality {
        DataQuality::Valid => 0,
        DataQuality::Delayed => 1,
        DataQuality::Indicative => 2,
        DataQuality::Demo => 3,
        DataQuality::Stale => 4,
        DataQuality::Invalid => 5,
    };
    if rank(other) > rank(one) {
        other
    } else {
        one
    }
}

/// Drop the nodes clash policies name: a node whose dated pillar falls within its gap of
/// another kept node drops itself or that node, in definition order.
fn drop_clashes(nodes: Vec<ResolvedNode<'_>>) -> Vec<ResolvedNode<'_>> {
    let mut kept = vec![true; nodes.len()];
    for (index, node) in nodes.iter().enumerate() {
        let (Some(clash), Some(CurvePoint::Date(date))) = (node.node.clash, node.pillar) else {
            continue;
        };
        if !kept[index] {
            continue;
        }
        for (other, candidate) in nodes.iter().enumerate() {
            if other == index || !kept[other] {
                continue;
            }
            let Some(CurvePoint::Date(near)) = candidate.pillar else {
                continue;
            };
            if date.days_between(&near).unsigned_abs() < u64::from(clash.min_gap_days) {
                match clash.drop {
                    ClashDrop::ThisNode => {
                        kept[index] = false;
                        break;
                    }
                    ClashDrop::OtherNode => kept[other] = false,
                }
            }
        }
    }
    nodes
        .into_iter()
        .zip(kept)
        .filter_map(|(node, kept)| kept.then_some(node))
        .collect()
}

/// The native source a non-calibrated form builds from its resolved nodes.
fn native_source(
    definition: &CurveDefinition,
    construction: &Construction,
    nodes: Vec<ResolvedNode<'_>>,
    request: InstanceRequest<'_>,
) -> Result<CurveSource, CurveInstanceError> {
    let grid = |nodes: &[ResolvedNode<'_>]| -> Result<Vec<CurveNode>, CurveInstanceError> {
        let mut grid = Vec::with_capacity(nodes.len() + 1);
        if let Some(origin) = &definition.origin {
            let unit = match construction.representation {
                convex_curves::contracts::CurveRepresentation::DiscountFactors => {
                    convex_curves::contracts::QuoteUnit::DiscountFactor
                }
                _ => convex_curves::contracts::QuoteUnit::SurvivalProbability,
            };
            grid.push(CurveNode {
                pillar: match origin.pillar {
                    OriginPillar::ModelTime => CurvePoint::Tenor(0.0),
                    OriginPillar::ReferenceDate => CurvePoint::Date(request.reference_date),
                },
                quote: MarketQuote {
                    value: binary64(origin.value)?,
                    unit,
                },
            });
        }
        for node in nodes {
            grid.push(CurveNode {
                pillar: node.pillar.ok_or(CurveInstanceError::Invalid(
                    "a supplied value sits at a model time or an explicit date",
                ))?,
                quote: node.quote,
            });
        }
        Ok(grid)
    };
    let base = |id: &CurveId| key(id, request.stamp);
    Ok(match &definition.form {
        CurveForm::Nodes => CurveSource::Nodes(grid(&nodes)?),
        CurveForm::FlatForward => CurveSource::FlatForward {
            nodes: grid(&nodes)?,
        },
        CurveForm::MonotoneConvex => CurveSource::MonotoneConvex {
            nodes: grid(&nodes)?,
        },
        CurveForm::PiecewiseConstant => CurveSource::PiecewiseConstant {
            nodes: grid(&nodes)?,
        },
        CurveForm::MoneyMarket => CurveSource::MoneyMarket(
            nodes
                .iter()
                .map(|node| {
                    dates::money_market_helper(
                        node.node,
                        node.observable,
                        node.quote,
                        request,
                        construction.fra_settlement,
                    )
                })
                .collect::<Result<_, _>>()?,
        ),
        CurveForm::ZeroSpread { base: id } => {
            let [node] = nodes.as_slice() else {
                return Err(CurveInstanceError::Invalid(
                    "a zero spread curve holds one node",
                ));
            };
            CurveSource::ContinuousZeroSpread {
                base: base(id),
                spread: node.quote,
            }
        }
        CurveForm::DiscountEquivalent { base: id } => {
            CurveSource::DiscountEquivalent { base: base(id) }
        }
        CurveForm::OvernightProjection { discount } => {
            let index_id = match construction.library_role()? {
                convex_curves::contracts::CurveRole::Projection { index_id } => index_id.clone(),
                _ => {
                    return Err(CurveInstanceError::Invalid(
                        "an overnight projection is a projection curve",
                    ))
                }
            };
            CurveSource::OvernightProjection {
                discount: base(discount),
                index_id,
            }
        }
        CurveForm::Calibrated => {
            return Err(CurveInstanceError::Invalid(
                "a calibrated curve is captured, not stored as a recipe",
            ))
        }
    })
}

/// The definition, group and set versions behind one curve.
fn input_versions(
    definition: &DefinitionVersion,
    request: InstanceRequest<'_>,
) -> Result<Vec<InputVersion>, CurveInstanceError> {
    let id = |text: &str| {
        SourceId::new(text).map_err(|_| CurveInstanceError::Invalid("an input names a token"))
    };
    let mut inputs = vec![InputVersion {
        kind: id("curve_definition")?,
        id: id(definition.definition.curve_id.as_str())?,
        version: definition.version,
    }];
    if let Some((group, version)) = request.group {
        inputs.push(InputVersion {
            kind: id("curve_group")?,
            id: id(group.group_id.as_str())?,
            version,
        });
    }
    if let ObservationOrigin::Set {
        set_id,
        business_date,
        version,
    } = &request.observations.origin
    {
        inputs.push(InputVersion {
            kind: id("market_data_set")?,
            id: id(&format!(
                "{}/{}",
                set_id.as_str(),
                String::from(*business_date)
            ))?,
            version: *version,
        });
    }
    Ok(inputs)
}

/// An exact decimal's binary64 value: the correctly rounded parse of its own text.
fn binary64(value: ExactDecimal) -> Result<f64, CurveInstanceError> {
    value
        .decimal()
        .to_string()
        .parse::<f64>()
        .ok()
        .filter(|value| value.is_finite())
        .ok_or(CurveInstanceError::Invalid("a value is a finite number"))
}

/// Admit each curve definition `command` writes, against its nodes' observables: those
/// the command writes, or their first stored version, since a key's kind and schedule
/// never change. The commit then rechecks their existence in its own transaction.
pub async fn admit_curve_definitions(
    command: &convex_ports::reference_repository::ReferenceCommand,
    reference: &dyn convex_ports::reference_repository::ReferenceRepository,
) -> Result<(), convex_ports::reference_repository::ReferenceError> {
    use convex_ports::reference_repository::ReferenceError;
    let written: BTreeMap<&MarketDataKey, &ObservableDefinition> = command
        .master_changes
        .iter()
        .filter_map(|change| match &change.definition {
            MasterDefinition::Observable(observable) => {
                Some((&observable.market_data_key, observable.as_ref()))
            }
            _ => None,
        })
        .collect();
    let first = Version::new(1).map_err(|_| ReferenceError::InvalidInput("invalid version"))?;
    for change in &command.master_changes {
        let MasterDefinition::CurveDefinition(definition) = &change.definition else {
            continue;
        };
        let mut observables: BTreeMap<&MarketDataKey, ObservableDefinition> = BTreeMap::new();
        for node in &definition.nodes {
            if observables.contains_key(&node.market_data_key) {
                continue;
            }
            let observable = match written.get(&node.market_data_key) {
                Some(observable) => (*observable).clone(),
                None => match reference
                    .get_master_version(&MasterKey::Observable(node.market_data_key.clone()), first)
                    .await?
                    .map(|record| record.definition)
                {
                    Some(MasterDefinition::Observable(observable)) => *observable,
                    _ => {
                        return Err(ReferenceError::InvalidInput(
                            "missing pinned reference resource",
                        ))
                    }
                },
            };
            observables.insert(&node.market_data_key, observable);
        }
        admit_curve_definition(definition, |key| {
            observables
                .get(key)
                .cloned()
                .ok_or(ReferenceError::InvalidInput(
                    "missing pinned reference resource",
                ))
        })?;
    }
    Ok(())
}
