//! Curve instances: a group's curve definitions plus one set of resolved observations,
//! built into the records pricing already reads.
//!
//! A native curve (supplied values, a dated deposit and FRA chain, an inflation index's
//! levels, or a curve taken from another) becomes today's [`SnapshotCurveRecipe`], so the
//! curve store, replay and pricing read it unchanged. A calibrated curve, with every curve
//! connected to it by dependencies, becomes a calibration capture, which the snapshot that
//! uses it holds and replays. Each record names the definition, group and set versions
//! behind it. Units are never converted, and an exact decimal becomes a binary64 by the
//! correctly rounded parse of its own text.
#![forbid(unsafe_code)]
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod calibrated;
mod construction;
mod dates;
mod inflation;
mod node_inputs;

pub use calibrated::FitSettings;
use construction::library_unit;
pub use construction::{admit_curve_definition, Construction};
pub(crate) use inflation::level_keys;
pub use inflation::{IndexLevelStatus, InflationCurveLevels, MonthlyIndexLevel};
pub use node_inputs::{ConvexityInput, NodeInput, NodeOmission};
pub(crate) use node_inputs::{CurveInputs, NodePillars};

use std::collections::{BTreeMap, BTreeSet};

use convex_core::cashflows::CashflowError;
use convex_core::contracts::{
    BusinessDate, CurveId, DataQuality, ExactDecimal, IndexId, InputVersion, ModelId,
    ReferenceDataId, SourceId, UtcTimestamp, Version,
};
use convex_core::ids::YearMonth;
use convex_core::Date;
use convex_curves::contracts::{
    CurveContractError, CurveKey, CurveNode, CurvePoint, CurveRecipe, CurveSource, MarketQuote,
};
use convex_ports::curve_definition::{
    ClashDrop, CurveDefinition, CurveForm, CurveGroupDefinition, NodeDateRule, NodeDefinition,
    OriginPillar,
};
use convex_ports::fixing::{FixingKey, PublishedFixing};
use convex_ports::linked_curve_groups::captured_curves;
use convex_ports::market_data_keys::{
    MarketDataKey, ObservableDefinition, ObservableSchedule, ObservationSide,
};
use convex_ports::market_data_set::{OverrideVersion, ResolvedObservation};
use convex_ports::market_override::OverrideTarget;
use convex_ports::quote_event::QuoteUnit;
use convex_ports::reference_master::{
    ConventionSettings, LegRate, MasterDefinition, MasterKey, MasterRecord, ReferencePin,
};
use convex_ports::reference_repository::{ReferenceCommand, ReferenceError, ReferenceRepository};
use convex_ports::snapshot::{capture_of, SharedCalibration, SnapshotCurveRecipe};
use convex_ports::TraitError;
use rust_decimal::Decimal;
use serde::Serialize;

use crate::calibration_replay::CapturedCurves;
use crate::index_fixings::{FixingStandIn, LateFixing};
use inflation::InflationReferences;

/// Overrides, and records read by id, one curve reads together: its record names 256 inputs,
/// of which its definition, its group and its market data set are three.
pub const MAX_CURVE_OVERRIDES_AND_RECORDS: usize = 253;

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
    /// A published level is on another base period than its index.
    #[error("{index_id}'s level for {month} is on base period {base_period}, and the index on {index_base_period}")]
    MixedBasePeriods {
        /// The inflation index.
        index_id: IndexId,
        /// The level's month.
        month: YearMonth,
        /// The level's base period.
        base_period: String,
        /// The base period of the index's version in force.
        index_base_period: String,
    },
    /// Fixings an instrument observes are not held, and may be neither carried nor projected.
    #[error("no fixing is held of {}", listed(.missing))]
    MissingFixings {
        /// Those fixings, which refuse the build.
        missing: Vec<AwaitedFixing>,
        /// Each other fixing due and not held, which did not refuse it. Nothing stands in for
        /// one, since nothing is valued.
        also_late: Vec<AwaitedFixing>,
    },
    /// Fixings an instrument observes are held, and may not be used.
    #[error("no entitled fixing is held of {}", listed(.not_entitled))]
    FixingsNotEntitled {
        /// Those fixings, which refuse the build.
        not_entitled: Vec<AwaitedFixing>,
        /// Each fixing due and not held, as in [`MissingFixings`](Self::MissingFixings).
        also_late: Vec<AwaitedFixing>,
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
    /// The library refused a swap node's terms.
    #[error(transparent)]
    Swap(#[from] convex::rates::SwapError),
    /// The library refused a published fixing.
    #[error(transparent)]
    FixingRefused(#[from] CashflowError),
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

/// Each of `fixings`: its index and observation date.
fn listed(fixings: &[AwaitedFixing]) -> String {
    let listed: Vec<String> = fixings
        .iter()
        .map(|fixing| {
            let key = &fixing.key;
            format!("{} on {}", key.index_id, key.observation_date.date())
        })
        .collect();
    listed.join(", ")
}

impl From<convex::library::LibraryError> for CurveInstanceError {
    fn from(error: convex::library::LibraryError) -> Self {
        Self::Calibration(Box::new(error.into()))
    }
}

impl From<crate::convention_swap::SwapTermsError> for CurveInstanceError {
    fn from(error: crate::convention_swap::SwapTermsError) -> Self {
        match error {
            crate::convention_swap::SwapTermsError::Invalid(reason) => Self::Invalid(reason),
            crate::convention_swap::SwapTermsError::Unsupported { kind, reason } => {
                Self::Unsupported { kind, reason }
            }
            crate::convention_swap::SwapTermsError::Swap(error) => Self::Swap(error),
        }
    }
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

/// The stored records a group's curves are built from. A rate index may be in both maps, at
/// two versions: the one a convention pins, and the one in force for the futures that name it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GroupReferences {
    /// Each convention an observable pins, and each rate index a convention pins, at its pinned
    /// version.
    pub pinned: BTreeMap<(MasterKey, Version), MasterDefinition>,
    /// Each record named by id, at the version in force when it was read: calendars, inflation
    /// indices and their levels, and futures contracts and their rate indices. `None` where no
    /// version was: a build passes over a level not in force, and refuses for any other.
    pub by_id: BTreeMap<MasterKey, Option<MasterRecord>>,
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
    /// The overrides that apply to them, by target. The caller reads those in force.
    pub overrides: &'a BTreeMap<OverrideTarget, OverrideVersion>,
    /// The stored records they are built from.
    pub references: &'a GroupReferences,
    /// The curves other groups built that these may read.
    pub upstream: &'a CapturedCurves<'a>,
    /// The curves' reference date.
    pub reference_date: Date,
    /// The instant the curves are built for, on the reference date; no value read is later.
    /// A capture of rate curves replays only in a snapshot at this instant.
    pub as_of: UtcTimestamp,
    /// What every written record carries.
    pub stamp: &'a InstanceStamp,
}

impl<'a> InstanceRequest<'a> {
    /// The definition of `key`, which a node reads.
    fn observable(
        &self,
        key: &MarketDataKey,
    ) -> Result<&'a ObservableDefinition, CurveInstanceError> {
        self.observables.get(key).ok_or(CurveInstanceError::Invalid(
            "every key a node reads has its definition",
        ))
    }

    /// The override of `key`'s value, if any.
    fn key_override(&self, key: &MarketDataKey) -> Option<&'a OverrideVersion> {
        self.overrides.get(&OverrideTarget::Observation {
            market_data_key: key.clone(),
        })
    }

    /// The override `node` of `curve` reads in place of its key's value: its own, or its
    /// key's.
    fn node_override(
        &self,
        curve: &CurveDefinition,
        node: &NodeDefinition,
    ) -> Option<&'a OverrideVersion> {
        let of_node = OverrideTarget::CurveNode {
            curve_id: curve.curve_id.clone(),
            label: node.label.clone(),
        };
        self.overrides
            .get(&of_node)
            .or_else(|| self.key_override(&node.market_data_key))
    }

    /// The value of `key`: `held`, its override, else its observation on `side`. It is in its
    /// observable's unit, no later than the build's instant, and not invalid. None where no
    /// value is held.
    fn value(
        &self,
        key: &MarketDataKey,
        side: ObservationSide,
        held: Option<&OverrideVersion>,
    ) -> Result<Option<NodeValue>, CurveInstanceError> {
        let value = match held {
            Some(held) => Some(NodeValue::of_override(held, self.as_of)),
            None => self
                .observations
                .values
                .get(key)
                .and_then(|value| NodeValue::of_observation(value, side)),
        };
        let Some(value) = value else {
            return Ok(None);
        };
        if value.unit != self.observable(key)?.unit {
            return Err(CurveInstanceError::Invalid(
                "a value is in its observable's unit",
            ));
        }
        if value.source_time > self.as_of {
            return Err(CurveInstanceError::Invalid(LATER_VALUE));
        }
        if value.quality == DataQuality::Invalid {
            return Err(CurveInstanceError::Invalid(
                "an invalid value builds no curve",
            ));
        }
        Ok(Some(value))
    }

    /// What `node` of `curve` reads, with the node's declared spread and its curve's shift.
    fn read_node(
        &self,
        curve: &CurveDefinition,
        node: &'a NodeDefinition,
    ) -> Result<NodeReading<'a>, CurveInstanceError> {
        let key = &node.market_data_key;
        let observable = self.observable(key)?;
        let terms = dates::overnight_future(observable, *self)?;
        if terms.is_some_and(|terms| terms.has_ended(self.reference_date)) {
            return Ok(NodeReading::Ended);
        }
        let Some(mut value) = self.value(key, node.side, self.node_override(curve, node))? else {
            return Ok(NodeReading::Missing(key));
        };
        let mut future = None;
        if let Some(terms) = terms {
            let mut convexity = ExactDecimal::new(Decimal::ZERO);
            if let Some(key) = node.convexity_key() {
                let observed = self.value(key, ObservationSide::Mid, self.key_override(key))?;
                let Some(observed) = observed else {
                    return Ok(NodeReading::Missing(key));
                };
                convexity = observed.value;
                value.source_time = value.source_time.max(observed.source_time);
                value.quality = worse(value.quality, observed.quality);
            }
            future = Some(QuotedFuture { terms, convexity });
        }
        value.value = adjusted(node, observable, value.value, self.shift(curve))?;
        Ok(NodeReading::Read { value, future })
    }

    /// The shift of `curve`'s zero rates.
    fn shift(&self, curve: &CurveDefinition) -> Option<&'a OverrideVersion> {
        self.overrides.get(&OverrideTarget::CurveShift {
            curve_id: curve.curve_id.clone(),
        })
    }

    /// The library key of a curve one of the build's reads: the one its own group's build
    /// wrote, or this build's.
    fn key(&self, curve: &CurveId) -> CurveKey {
        match self.upstream.curve(curve) {
            Some(built) => built.recipe().key.clone(),
            None => key(curve, self.stamp),
        }
    }

    /// The resource `pin` names, of kind `key`.
    pub(crate) fn resource(
        &self,
        key: &MasterKey,
        pin: &ReferencePin,
    ) -> Result<&'a MasterDefinition, CurveInstanceError> {
        self.references
            .pinned
            .get(&(key.clone(), pin.version))
            .ok_or(CurveInstanceError::Invalid(
                "every pinned resource a build reads is supplied at its pinned version",
            ))
    }

    /// The record of `key`, named by id, at the version in force; none where none is.
    fn in_force(&self, key: &MasterKey) -> Option<&'a MasterRecord> {
        self.references.by_id.get(key)?.as_ref()
    }
}

/// What a build of one group, or of linked groups, wrote: each curve once, as a recipe or in
/// a capture.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct CurveInstances {
    /// Native curves, as curve store records, dependencies first.
    pub recipes: Vec<SnapshotCurveRecipe>,
    /// The capture of each group with calibrated curves, with the native curves connected to
    /// them, each after those it was fitted on. Its section holds the fit the build made.
    pub calibrations: Vec<SharedCalibration>,
}

impl CurveInstances {
    /// Add the curves of `other`, a group built after these.
    pub(crate) fn extend(&mut self, other: Self) {
        self.recipes.extend(other.recipes);
        self.calibrations.extend(other.calibrations);
    }

    /// Whether they hold `curve_id`, as a recipe or in a capture.
    pub(crate) fn holds(&self, curve_id: &CurveId) -> bool {
        (self.recipes.iter()).any(|record| record.curve_id == *curve_id)
            || capture_of(&self.calibrations, curve_id.as_str()).is_some()
    }

    /// Add each recipe and capture of `other` these do not hold.
    pub(crate) fn extend_missing(&mut self, other: Self) {
        extend_missing_records(&mut self.recipes, &other.recipes);
        for capture in other.calibrations {
            if !(self.calibrations.iter()).any(|held| held.graph_id == capture.graph_id) {
                self.calibrations.push(capture);
            }
        }
    }
}

/// Add to `records` each of `found` whose curve they do not hold: a snapshot holds a curve
/// once.
pub(crate) fn extend_missing_records<'a>(
    records: &mut Vec<SnapshotCurveRecipe>,
    found: impl IntoIterator<Item = &'a SnapshotCurveRecipe>,
) {
    for record in found {
        if !records.iter().any(|held| held.curve_id == record.curve_id) {
            records.push(record.clone());
        }
    }
}

/// A fixing by the curves' reference date with no revision a build may read: none is held, or
/// the one held is preliminary or not entitled.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct AwaitedFixing {
    /// The fixing.
    pub key: FixingKey,
    /// When its index publishes it.
    pub due_at: UtcTimestamp,
    /// Whether a preliminary revision of it is not taken.
    pub final_only: bool,
    /// What the build values its observation on meanwhile; none where it is refused.
    pub stand_in: Option<FixingStandIn>,
}

impl AwaitedFixing {
    /// Whether a build would read `fixing` for it.
    pub fn is_met_by(&self, fixing: &PublishedFixing) -> bool {
        fixing.key == self.key && fixing.entitled && !(self.final_only && fixing.is_preliminary)
    }

    /// Whether its index publishes it by `known_at`.
    pub(crate) fn is_due_by(&self, known_at: UtcTimestamp) -> bool {
        self.due_at <= known_at
    }

    /// The fixing as late, where it is due by `known_at`.
    pub(crate) fn late_at(&self, known_at: UtcTimestamp) -> Option<LateFixing> {
        self.is_due_by(known_at).then(|| LateFixing {
            index_id: self.key.index_id.clone(),
            observation_date: self.key.observation_date,
            due_at: self.due_at,
            stand_in: self.stand_in,
        })
    }
}

/// One build's curves, and the fixings they did without: their fit projects or carries each
/// one's rate until it is held.
#[derive(Debug, Clone, PartialEq)]
pub struct CurveBuild {
    /// The curves.
    pub instances: CurveInstances,
    /// The fixings, in index and date order.
    pub awaited_fixings: Vec<AwaitedFixing>,
}

/// A request's curves with everything they are built from but the published fixings, which
/// the caller reads by [`Self::fixing_keys`] as known at the request's cutoff.
pub struct PreparedCurves {
    recipes: Vec<SnapshotCurveRecipe>,
    calibration: Option<calibrated::UnfittedCapture>,
    /// Where their nodes are placed.
    pub(crate) pillars: NodePillars,
}

impl PreparedCurves {
    /// Each fixing the calibrated curves' instruments observe by the reference date, and each
    /// whose rate one of those may carry, once.
    pub fn fixing_keys(&self) -> Vec<FixingKey> {
        self.calibration
            .as_ref()
            .map_or_else(Vec::new, calibrated::UnfittedCapture::fixing_keys)
    }

    /// Build the curves from those of `fixings` the calibrated curves read. One that is due and
    /// not held is projected or carried, or refuses the build, by the definitions' history
    /// policy.
    pub fn build(self, fixings: &[PublishedFixing]) -> Result<CurveBuild, CurveInstanceError> {
        let (calibrations, awaited_fixings) = match self.calibration {
            Some(unfitted) => {
                let (capture, awaited) = unfitted.fit(fixings)?;
                (vec![capture], awaited)
            }
            None => (Vec::new(), Vec::new()),
        };
        crate::calibration_replay::check_captured_capacity(&self.recipes, &calibrations)?;
        Ok(CurveBuild {
            instances: CurveInstances {
                recipes: self.recipes,
                calibrations,
            },
            awaited_fixings,
        })
    }
}

/// One curve of a build: its definition version and its construction, decoded once.
struct Member<'a> {
    version: &'a DefinitionVersion,
    construction: Construction,
}

impl Member<'_> {
    fn definition(&self) -> &CurveDefinition {
        &self.version.definition
    }

    fn curve_id(&self) -> &CurveId {
        &self.version.definition.curve_id
    }
}

/// Build every curve the request defines, dependencies first, with no published fixing
/// held.
pub fn build_curve_instances(
    request: InstanceRequest<'_>,
) -> Result<CurveInstances, CurveInstanceError> {
    Ok(prepare_curve_instances(request)?.build(&[])?.instances)
}

/// Prepare every curve the request defines, dependencies first: the native curves are
/// built, and the calibrated ones are ready to fit.
pub fn prepare_curve_instances(
    request: InstanceRequest<'_>,
) -> Result<PreparedCurves, CurveInstanceError> {
    if request.upstream.source_time() > Some(request.as_of) {
        return Err(CurveInstanceError::Invalid(LATER_VALUE));
    }
    let members = build_order(request)?;
    let fitted = fitted_curves(&members);
    let mut recipes = Vec::new();
    let mut pillars = NodePillars::default();
    let mut read: BTreeMap<&CurveId, (UtcTimestamp, DataQuality)> = BTreeMap::new();
    for member in &members {
        let definition = member.definition();
        if fitted.contains(&definition.curve_id) {
            continue;
        }
        let is_captured = |id: &CurveId| {
            fitted.contains(id)
                || request.upstream.curve(id).is_some() && request.upstream.recipe(id).is_none()
        };
        if definition.depends_on.iter().any(is_captured) {
            return Err(CurveInstanceError::Unsupported {
                kind: "native curve over a calibrated curve",
                reason:
                    "a calibrated curve exists only in its capture, which no stored recipe reads",
            });
        }
        let role = member.construction.role.clone();
        let mut nodes = resolve_nodes(definition, request)?;
        let inflation = match definition.form {
            CurveForm::ZeroCouponInflationSwaps => {
                Some(InflationReferences::read(definition, &nodes, request)?)
            }
            _ => None,
        };
        let source = match &inflation {
            Some(references) => {
                references.source(member.construction.seasonal_factors, &mut nodes, request)?
            }
            None => native_source(member, &role, &mut nodes, request)?,
        };
        pillars.place(&definition.curve_id, &nodes);
        nodes.retain(|node| node.is_kept);
        let (source_time, quality) = latest_and_worst(
            nodes
                .iter()
                .map(|node| (node.source_time, node.quality))
                .chain(definition.depends_on.iter().filter_map(|id| {
                    let upstream = request.upstream.recipe(id);
                    let upstream = upstream.map(|record| (record.source_time, record.quality));
                    read.get(id).copied().or(upstream)
                }))
                .chain(inflation.iter().filter_map(InflationReferences::latest)),
        )
        .ok_or(CurveInstanceError::Invalid(NO_VALUE))?;
        read.insert(member.curve_id(), (source_time, quality));
        let recipe = library_recipe(member, role, source, request);
        let mut inputs = input_versions(member.version, request)?;
        if let Some(references) = &inflation {
            inputs.extend(references.input_versions()?);
        }
        let record = SnapshotCurveRecipe {
            schema_version: 1,
            curve_id: definition.curve_id.clone(),
            version: request.stamp.version,
            source_time,
            recorded_at: request.stamp.recorded_at,
            source: request.stamp.source.clone(),
            model_id: request.stamp.model_id.clone(),
            input_versions: inputs,
            quality,
            max_age_ms: request.stamp.max_age_ms,
            recipe: serde_json::to_value(&recipe)?,
        };
        record.validate()?;
        if record.source_time > record.recorded_at {
            return Err(CurveInstanceError::Invalid(
                "an instance is recorded no earlier than the values it reads",
            ));
        }
        recipes.push(record);
    }
    // The library builds the native graph whole, or refuses it.
    if !recipes.is_empty() {
        let upstream = request.upstream.curves();
        let rebuilt = crate::curve_replay::rebuild_curve_recipes_on(&recipes, upstream);
        rebuilt.map_err(|error| match error {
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
    let captured = captured_curves(members.iter().map(Member::definition));
    let (natives, recipes): (Vec<_>, Vec<_>) = recipes
        .into_iter()
        .partition(|record| captured.contains(&record.curve_id));
    let calibration = if fitted.is_empty() {
        None
    } else {
        Some(calibrated::prepare(
            &members,
            &natives,
            &mut pillars,
            request,
        )?)
    };
    Ok(PreparedCurves {
        recipes,
        calibration,
        pillars,
    })
}

/// The calibrated curves.
fn calibrated_curves<'m>(members: &'m [Member<'_>]) -> BTreeSet<&'m CurveId> {
    members
        .iter()
        .filter(|member| member.definition().form == CurveForm::Calibrated)
        .map(Member::curve_id)
        .collect()
}

/// The curves a fit solves: the calibrated ones, and the overnight projection fitted with
/// each calibrated discount curve.
fn fitted_curves<'m>(members: &'m [Member<'_>]) -> BTreeSet<&'m CurveId> {
    let mut fitted = calibrated_curves(members);
    let projections: Vec<&CurveId> = members
        .iter()
        .filter(|member| {
            matches!(&member.definition().form,
                CurveForm::OvernightProjection { discount } if fitted.contains(discount))
        })
        .map(Member::curve_id)
        .collect();
    fitted.extend(projections);
    fitted
}

/// The library key a build writes for `curve`.
fn key(curve: &CurveId, stamp: &InstanceStamp) -> CurveKey {
    CurveKey {
        id: curve.as_str().to_owned(),
        version: stamp.label.clone(),
    }
}

/// The library recipe of one member: its construction over the build's key, reference
/// date and dependencies, with `source`.
fn library_recipe(
    member: &Member<'_>,
    role: convex_curves::contracts::CurveRole,
    source: CurveSource,
    request: InstanceRequest<'_>,
) -> CurveRecipe {
    let definition = member.definition();
    CurveRecipe {
        key: key(&definition.curve_id, request.stamp),
        role,
        currency: definition.currency,
        reference_date: request.reference_date,
        time_basis: member.construction.time_basis,
        representation: member.construction.representation,
        interpolation: member.construction.interpolation,
        extrapolation: member.construction.extrapolation,
        dependencies: definition
            .depends_on
            .iter()
            .map(|id| request.key(id))
            .collect(),
        calibration: member.construction.calibration.clone(),
        source,
    }
}

/// The request's curves, each decoded once, in dependency order: each after every curve
/// it depends on. A dependency must be one of the request's curves or an upstream one, and
/// never both; and a group must hold all the request's.
fn build_order(request: InstanceRequest<'_>) -> Result<Vec<Member<'_>>, CurveInstanceError> {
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
    if by_id.keys().any(|id| request.upstream.curve(id).is_some()) {
        return Err(CurveInstanceError::Invalid(
            "a build defines no curve another group built",
        ));
    }
    if let Some((group, _)) = request.group {
        group.validate().map_err(refused)?;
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
        upstream: &CapturedCurves<'_>,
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
            if upstream.curve(dependency).is_some() {
                continue;
            }
            let dependency = by_id.get(dependency).ok_or(CurveInstanceError::Invalid(
                "a curve depends only on curves built with it, or by a group its own depends on",
            ))?;
            visit(dependency, upstream, by_id, placed, visiting, order)?;
        }
        visiting.remove(id);
        placed.insert(id);
        order.push(definition);
        Ok(())
    }
    for definition in request.definitions {
        visit(
            definition,
            request.upstream,
            &by_id,
            &mut placed,
            &mut visiting,
            &mut order,
        )?;
    }
    order
        .into_iter()
        .map(|version| {
            version.definition.validate().map_err(refused)?;
            let construction = admit_curve_definition(&version.definition, |key| {
                request
                    .observables
                    .get(key)
                    .ok_or(ReferenceError::InvalidInput(
                        "every key a node reads has its definition",
                    ))
            })
            .map_err(refused)?;
            Ok(Member {
                construction,
                version,
            })
        })
        .collect()
}

/// A definition's own refusal, as a build's.
fn refused(error: ReferenceError) -> CurveInstanceError {
    CurveInstanceError::Invalid(match error {
        ReferenceError::InvalidInput(reason) => reason,
        _ => "a build's definitions are admitted",
    })
}

/// A node with its pillar, its value in the observable's own unit, and when the value
/// was observed.
#[derive(Debug, Clone)]
struct ResolvedNode<'a> {
    node: &'a NodeDefinition,
    observable: &'a ObservableDefinition,
    /// Known from the node's rule, or from its instrument's terms once built.
    pillar: Option<CurvePoint>,
    /// Whether the clash policies keep it, once [`drop_clashes`] has applied them.
    is_kept: bool,
    /// The value with its declared spread and shift, in the observable's unit.
    value: f64,
    source_time: UtcTimestamp,
    quality: DataQuality,
    revision: Version,
    /// The contract an overnight index future quotes, and its convexity.
    future: Option<QuotedFuture<'a>>,
}

impl ResolvedNode<'_> {
    /// The value as the library quotes it. An FX spot has no library unit: it is no
    /// helper's quote, but its forwards' spot.
    fn quote(&self) -> Result<MarketQuote, CurveInstanceError> {
        let unit = library_unit(self.observable.unit)
            .ok_or_else(|| calibrated::unsupported_kind(&self.observable.kind))?;
        Ok(MarketQuote {
            value: self.value,
            unit,
        })
    }
}

/// What a build reads for one node.
enum NodeReading<'a> {
    /// The curve gives none of the rates its future's contract settles on, so it is left out,
    /// whatever is held of it.
    Ended,
    /// No value is held of this key, its quote's or its convexity's.
    Missing(&'a MarketDataKey),
    /// Its quote's value, and an overnight index future's contract. The value's time and
    /// quality count its convexity's.
    Read {
        value: NodeValue,
        future: Option<QuotedFuture<'a>>,
    },
}

/// An overnight index future a node quotes.
#[derive(Debug, Clone, Copy)]
struct QuotedFuture<'a> {
    terms: dates::OvernightFuture<'a>,
    /// Its futures rate less the forward rate.
    convexity: ExactDecimal,
}

/// The value one node reads, before its declared spread.
struct NodeValue {
    value: ExactDecimal,
    unit: QuoteUnit,
    source_time: UtcTimestamp,
    quality: DataQuality,
    revision: Version,
}

impl NodeValue {
    fn of_observation(read: &ResolvedObservation, side: ObservationSide) -> Option<Self> {
        Some(Self {
            value: read.side(side)?,
            unit: read.unit,
            source_time: read.source_time,
            quality: read.quality,
            revision: read.revision,
        })
    }

    /// An approved value, observed when it took effect. A control set's overrides are set
    /// after the close it copies, so one is observed no later than the build's instant.
    fn of_override(held: &OverrideVersion, as_of: UtcTimestamp) -> Self {
        Self {
            value: ExactDecimal::new(held.definition.value.value),
            unit: held.definition.value.unit,
            source_time: held.definition.effective.from.min(as_of),
            quality: DataQuality::Valid,
            revision: held.version,
        }
    }
}

/// A shift moves the zero rates or spreads a curve is supplied, and nothing is approximated
/// for one that is supplied something else.
fn unshifted() -> CurveInstanceError {
    CurveInstanceError::Unsupported {
        kind: "curve shift",
        reason: "only a curve supplied as zero rates or zero spreads is shifted",
    }
}

/// A shift's basis points in the unit of `observable`, one of the shifted curve's values.
fn shift_in_unit(
    shift: &OverrideVersion,
    observable: &ObservableDefinition,
) -> Result<ExactDecimal, CurveInstanceError> {
    let decimal_places = match observable.unit {
        QuoteUnit::DecimalRate => 4,
        QuoteUnit::PercentRate => 2,
        QuoteUnit::SpreadBasisPoints => 0,
        _ => return Err(unshifted()),
    };
    if !observable.kind.takes_parallel_shift() {
        return Err(unshifted());
    }
    let mut shift = shift.definition.value.value;
    shift
        .set_scale(shift.scale() + decimal_places)
        .map_err(|_| CurveInstanceError::Invalid("a shift has too many decimal places"))?;
    Ok(ExactDecimal::new(shift))
}

/// `value`, read for `node`, with the node's declared spread and its curve's `shift`, in the
/// unit of `observable`, its key's.
fn adjusted(
    node: &NodeDefinition,
    observable: &ObservableDefinition,
    value: ExactDecimal,
    shift: Option<&OverrideVersion>,
) -> Result<ExactDecimal, CurveInstanceError> {
    let shift = shift
        .map(|held| shift_in_unit(held, observable))
        .transpose()?;
    let mut added = node.declared_spread.into_iter().chain(shift);
    added.try_fold(value, |sum, added| {
        let sum = sum.decimal().checked_add(added.decimal());
        sum.map(ExactDecimal::new)
            .ok_or(CurveInstanceError::Invalid(
                "a declared spread or a shift overflows its value",
            ))
    })
}

/// Each node's value, and its pillar where its rule alone places it, without the optional
/// nodes that have no value or no convexity they are to read, and without each future, required
/// or not, whose contract has ended.
fn resolve_nodes<'a>(
    definition: &'a CurveDefinition,
    request: InstanceRequest<'a>,
) -> Result<Vec<ResolvedNode<'a>>, CurveInstanceError> {
    if request.shift(definition).is_some() && definition.nodes.is_empty() {
        return Err(unshifted());
    }
    let mut nodes = Vec::with_capacity(definition.nodes.len());
    for node in &definition.nodes {
        let observable = request.observable(&node.market_data_key)?;
        let (value, future) = match request.read_node(definition, node)? {
            NodeReading::Read { value, future } => (value, future),
            NodeReading::Missing(key) if node.required => {
                return Err(CurveInstanceError::Missing {
                    curve: definition.curve_id.clone(),
                    label: node.label.clone(),
                    market_data_key: key.clone(),
                });
            }
            NodeReading::Missing(_) | NodeReading::Ended => continue,
        };
        let pillar = match (&node.date_rule, &observable.schedule) {
            (NodeDateRule::Explicit { date }, _) => Some(CurvePoint::Date(date.date())),
            (NodeDateRule::ModelTime, Some(ObservableSchedule::ModelTime { years })) => {
                Some(CurvePoint::Tenor(binary64(*years)?))
            }
            // A dated instrument's pillar comes from its terms, built with them.
            _ => None,
        };
        nodes.push(ResolvedNode {
            node,
            observable,
            pillar,
            is_kept: true,
            value: binary64(value.value)?,
            source_time: value.source_time,
            quality: value.quality,
            revision: value.revision,
            future,
        });
    }
    Ok(nodes)
}

/// Why a curve whose value, or another curve's it is built on, was observed after the build's
/// instant is not built.
const LATER_VALUE: &str = "a build reads no value later than its instant";

/// Why a curve that reads no value of its own or of another curve's is not built.
const NO_VALUE: &str = "a curve reads at least one value, itself or through its dependencies";

/// The latest source time and worst quality of `read`, or none if it is empty.
fn latest_and_worst(
    read: impl Iterator<Item = (UtcTimestamp, DataQuality)>,
) -> Option<(UtcTimestamp, DataQuality)> {
    read.reduce(|(time, quality), (other_time, other_quality)| {
        (time.max(other_time), worse(quality, other_quality))
    })
}

/// The worse of two qualities, in the order a snapshot ranks its own: invalid, demo,
/// stale, delayed, indicative, then valid.
pub(crate) fn worse(one: DataQuality, other: DataQuality) -> DataQuality {
    let rank = |quality: DataQuality| match quality {
        DataQuality::Valid => 0,
        DataQuality::Indicative => 1,
        DataQuality::Delayed => 2,
        DataQuality::Stale => 3,
        DataQuality::Demo => 4,
        DataQuality::Invalid => 5,
    };
    if rank(other) > rank(one) {
        other
    } else {
        one
    }
}

/// Note which of `nodes` their clash policies keep: a node whose dated pillar falls within its
/// gap of another kept node drops itself or that node, in definition order.
fn drop_clashes(nodes: &mut [ResolvedNode<'_>]) {
    for index in 0..nodes.len() {
        let node = &nodes[index];
        let (Some(clash), Some(CurvePoint::Date(date))) = (node.node.clash, node.pillar) else {
            continue;
        };
        if !node.is_kept {
            continue;
        }
        for other in 0..nodes.len() {
            if other == index || !nodes[other].is_kept {
                continue;
            }
            let Some(CurvePoint::Date(near)) = nodes[other].pillar else {
                continue;
            };
            if date.days_between(&near).unsigned_abs() < u64::from(clash.min_gap_days) {
                match clash.drop {
                    ClashDrop::ThisNode => {
                        nodes[index].is_kept = false;
                        break;
                    }
                    ClashDrop::OtherNode => nodes[other].is_kept = false,
                }
            }
        }
    }
}

/// The native source a non-calibrated form builds from those of `nodes` the clash policies
/// keep, once each has its pillar.
fn native_source(
    member: &Member<'_>,
    role: &convex_curves::contracts::CurveRole,
    nodes: &mut [ResolvedNode<'_>],
    request: InstanceRequest<'_>,
) -> Result<CurveSource, CurveInstanceError> {
    let definition = member.definition();
    let base = |id: &CurveId| request.key(id);
    if definition.form == CurveForm::MoneyMarket {
        let mut helpers = Vec::with_capacity(nodes.len());
        for node in nodes.iter_mut() {
            let helper = dates::money_market_helper(node, member, request)?;
            node.pillar = Some(CurvePoint::Date(helper.terms.period().1));
            helpers.push(helper);
        }
        drop_clashes(nodes);
        let helpers = nodes.iter().zip(helpers);
        let kept = helpers.filter_map(|(node, helper)| node.is_kept.then_some(helper));
        return Ok(CurveSource::MoneyMarket(kept.collect()));
    }
    drop_clashes(nodes);
    let nodes: Vec<_> = nodes.iter().filter(|node| node.is_kept).collect();
    let mut grid = Vec::with_capacity(nodes.len() + 1);
    if let Some(origin) = &definition.origin {
        let unit = match member.construction.representation {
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
    for node in &nodes {
        grid.push(CurveNode {
            pillar: node.pillar.ok_or(CurveInstanceError::Invalid(
                "a supplied value sits at a model time or an explicit date",
            ))?,
            quote: node.quote()?,
        });
    }
    let source = match &definition.form {
        CurveForm::Nodes => CurveSource::Nodes(grid),
        CurveForm::FlatForward => CurveSource::FlatForward { nodes: grid },
        CurveForm::MonotoneConvex => CurveSource::MonotoneConvex { nodes: grid },
        CurveForm::PiecewiseConstant => CurveSource::PiecewiseConstant { nodes: grid },
        CurveForm::ZeroSpread { base: id } => {
            let [node] = nodes.as_slice() else {
                return Err(CurveInstanceError::Invalid(
                    "a zero spread curve holds one node",
                ));
            };
            CurveSource::ContinuousZeroSpread {
                base: base(id),
                spread: node.quote()?,
            }
        }
        CurveForm::DiscountEquivalent { base: id } => {
            CurveSource::DiscountEquivalent { base: base(id) }
        }
        CurveForm::OvernightProjection { discount } => {
            let convex_curves::contracts::CurveRole::Projection { index_id } = role else {
                return Err(CurveInstanceError::Invalid(
                    "an overnight projection is a projection curve",
                ));
            };
            CurveSource::OvernightProjection {
                discount: base(discount),
                index_id: index_id.clone(),
            }
        }
        CurveForm::MoneyMarket | CurveForm::ZeroCouponInflationSwaps | CurveForm::Calibrated => {
            return Err(CurveInstanceError::Invalid(
                "a curve of dated instruments is not built from supplied values",
            ))
        }
    };
    Ok(source)
}

/// One of a record's inputs: `version` of the `kind` resource `id`.
fn input_version(
    kind: &str,
    id: &str,
    version: Version,
) -> Result<InputVersion, CurveInstanceError> {
    let token = |text| {
        SourceId::new(text).map_err(|_| CurveInstanceError::Invalid("an input names a token"))
    };
    Ok(InputVersion {
        kind: token(kind)?,
        id: token(id)?,
        version,
    })
}

/// The versions behind one curve: its definition, group and set, and the records it reads by
/// id and overrides it reads.
fn input_versions(
    definition: &DefinitionVersion,
    request: InstanceRequest<'_>,
) -> Result<Vec<InputVersion>, CurveInstanceError> {
    let curve_id = definition.definition.curve_id.as_str();
    let mut inputs = vec![input_version(
        "curve_definition",
        curve_id,
        definition.version,
    )?];
    if let Some((group, version)) = request.group {
        let group_id = group.group_id.as_str();
        inputs.push(input_version("curve_group", group_id, version)?);
    }
    if let ObservationOrigin::Set {
        set_id,
        business_date,
        version,
    } = &request.observations.origin
    {
        let set = format!("{}/{}", set_id.as_str(), String::from(*business_date));
        inputs.push(input_version("dated_market_data_set", &set, *version)?);
    }
    let definition = &definition.definition;
    let mut read = overrides_and_records(definition, request)?;
    read.extend(request.shift(definition).map(override_input));
    if read.len() > MAX_CURVE_OVERRIDES_AND_RECORDS {
        return Err(CurveInstanceError::Invalid(
            "a curve reads at most 253 overrides and records named by id",
        ));
    }
    for ((kind, id), version) in read {
        inputs.push(input_version(kind, &id, version)?);
    }
    Ok(inputs)
}

/// An override as an input: its kind, ID and version.
fn override_input(held: &OverrideVersion) -> ((&'static str, String), Version) {
    let id = held.definition.override_key().input_id();
    (("market_override", id), held.version)
}

/// What the nodes of `definition` that have a value read beside their observations, by input
/// kind and ID: each override, and each record named by id at the version the build reads. The
/// records are the calendars the nodes' conventions name, those of the rate indices their legs
/// pay, and each future's contract, its rate index and that index's calendar.
fn overrides_and_records(
    definition: &CurveDefinition,
    request: InstanceRequest<'_>,
) -> Result<BTreeMap<(&'static str, String), Version>, CurveInstanceError> {
    let mut calendars = BTreeSet::new();
    let mut read = BTreeMap::new();
    for node in &definition.nodes {
        let NodeReading::Read { future, .. } = request.read_node(definition, node)? else {
            continue;
        };
        let convexity = node
            .convexity_key()
            .and_then(|key| request.key_override(key));
        let overrides = request.node_override(definition, node).into_iter();
        read.extend(overrides.chain(convexity).map(override_input));
        if let Some(QuotedFuture { terms, .. }) = future {
            let contract_id = terms.future.contract.instrument_id.to_string();
            let index_id = terms.index.rate_index_id.to_string();
            read.insert(("futures", contract_id), terms.future_version);
            read.insert(("rate_index", index_id), terms.index_version);
            calendars.insert(&terms.index.calendar_id);
        }
        let Some(pin) = &request.observable(&node.market_data_key)?.convention else {
            continue;
        };
        let resource = request.resource(&MasterKey::Convention(pin.id.clone()), pin)?;
        calendars.extend(resource.calendar_ids());
        let MasterDefinition::Convention(convention) = resource else {
            continue;
        };
        if let ConventionSettings::Rates(rates) = &convention.settings {
            for leg in &rates.legs {
                if let LegRate::Floating { rate_index } = &leg.rate {
                    calendars.insert(&dates::rate_index(rate_index, request)?.calendar_id);
                }
            }
        }
    }
    for calendar_id in calendars {
        let version = dates::calendar_read(calendar_id, request)?.version;
        let kind = crate::snapshot::CALENDAR_INPUT_KIND;
        read.insert((kind, calendar_id.to_string()), version);
    }
    Ok(read)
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

/// A repriced node's tolerance, in its observable's unit.
fn tolerance(node: &NodeDefinition) -> Result<f64, CurveInstanceError> {
    binary64(node.tolerance.ok_or(CurveInstanceError::Invalid(
        "a repriced node declares its tolerance",
    ))?)
}

/// The first version of a resource.
fn first_version() -> Result<Version, CurveInstanceError> {
    Version::new(1).map_err(|_| CurveInstanceError::Invalid("a version is positive"))
}

/// Admit each curve definition `command` writes, against its nodes' observables as the
/// command leaves them: those it writes, else their current stored versions. Each is read
/// once for the command. The commit then rechecks them in its own transaction.
pub async fn admit_curve_definitions(
    command: &ReferenceCommand,
    reference: &dyn ReferenceRepository,
) -> Result<(), ReferenceError> {
    let definitions: Vec<&CurveDefinition> = command
        .master_changes
        .iter()
        .filter_map(|change| match &change.definition {
            MasterDefinition::CurveDefinition(definition) => Some(definition.as_ref()),
            _ => None,
        })
        .collect();
    if definitions.is_empty() {
        return Ok(());
    }
    // The command's own bounds come first, so an oversized command reads nothing.
    command.validate()?;
    let mut observables: BTreeMap<&MarketDataKey, ObservableDefinition> = command
        .master_changes
        .iter()
        .filter_map(|change| match &change.definition {
            MasterDefinition::Observable(observable) => {
                Some((&observable.market_data_key, observable.as_ref().clone()))
            }
            _ => None,
        })
        .collect();
    let missing = ReferenceError::InvalidInput("a node's key has an observable definition");
    for definition in &definitions {
        for key in definition
            .nodes
            .iter()
            .flat_map(NodeDefinition::market_data_keys)
        {
            if observables.contains_key(key) {
                continue;
            }
            let record = reference
                .get_master(&MasterKey::Observable(key.clone()))
                .await?;
            let Some(MasterDefinition::Observable(observable)) =
                record.map(|record| record.definition)
            else {
                return Err(missing);
            };
            observables.insert(key, *observable);
        }
    }
    for definition in definitions {
        admit_curve_definition(definition, |key| {
            observables.get(key).ok_or(missing.clone())
        })?;
    }
    Ok(())
}
