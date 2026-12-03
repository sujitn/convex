//! Curve definitions and curve groups.
//!
//! A curve definition holds no value and no date. Its nodes name market data keys, and
//! the values arrive separately, so one definition serves every business day. The
//! library's own construction vocabulary (role, time basis, representation,
//! interpolation, extrapolation and calibration settings) is carried as its JSON, which
//! the engine decodes strictly at commit and at build. Curves that depend on each other
//! are defined together in a group and built in dependency order.
#![forbid(unsafe_code)]

use convex_core::contracts::{BusinessDate, CurveId, ExactDecimal, ReferenceDataId};
use convex_core::Currency;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

use crate::market_data_keys::{
    CurveValueMeasure, MarketDataKey, ObservableDefinition, ObservableKind, ObservableSchedule,
    ObservationSide,
};
use crate::reference_master::{EffectiveInterval, ReferenceProvenance};
use crate::reference_repository::ReferenceError;

/// Most nodes one curve definition holds; the library's node bound.
pub const MAX_CURVE_NODES: usize = 1_024;
/// Most nodes a calibrated curve holds; the library's helper bound for a fit.
pub const MAX_CALIBRATED_NODES: usize = 128;
/// Most curves one group holds, so a group fits one snapshot and one calibration graph.
pub const MAX_GROUP_CURVES: usize = 64;
/// Most nodes across one group's curves; the snapshot's pillar total.
pub const MAX_GROUP_NODES: usize = 4_096;
/// Longest serialized construction, in bytes.
pub const MAX_CONSTRUCTION_BYTES: usize = 65_536;
/// Deepest nesting of a construction's JSON.
const MAX_CONSTRUCTION_DEPTH: usize = 16;
/// Widest gap a clash policy may require between two nodes, in days.
const MAX_CLASH_GAP_DAYS: u16 = 3_660;

/// How a definition's nodes form its curve.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum CurveForm {
    /// One supplied curve value per node, interpolated as the construction says.
    Nodes,
    /// Supplied zero rates, integrated as flat forwards between nodes.
    FlatForward,
    /// Supplied zero rates under the monotone convex (Hagan–West) model.
    MonotoneConvex,
    /// Supplied zero rates, each held constant up to its node.
    PiecewiseConstant,
    /// Dated deposits and FRAs, bootstrapped exactly within the curve's own recipe.
    MoneyMarket,
    /// Instruments the library calibrates as one graph: OIS, swaps, futures, basis swaps,
    /// CDS, bonds and repo. The fit is captured with the snapshot that uses it. A curve
    /// value or a fixing is not an instrument.
    Calibrated,
    /// A continuous zero spread over a base curve; the one node is the spread.
    ZeroSpread {
        /// The base curve, among `depends_on`.
        base: CurveId,
    },
    /// The base curve's discount function, in this definition's representation.
    DiscountEquivalent {
        /// The base curve, among `depends_on`.
        base: CurveId,
    },
    /// An overnight index projected from a same-currency discount curve with zero basis.
    /// The index is the projection role's own.
    OvernightProjection {
        /// The discount curve, among `depends_on`.
        discount: CurveId,
    },
}

impl CurveForm {
    /// The curve another curve's values are taken from, if any.
    pub fn base(&self) -> Option<&CurveId> {
        match self {
            Self::ZeroSpread { base } | Self::DiscountEquivalent { base } => Some(base),
            Self::OvernightProjection { discount } => Some(discount),
            Self::Nodes
            | Self::FlatForward
            | Self::MonotoneConvex
            | Self::PiecewiseConstant
            | Self::MoneyMarket
            | Self::Calibrated => None,
        }
    }

    /// Whether each node is an instrument repriced to a tolerance.
    pub fn is_repriced(&self) -> bool {
        matches!(self, Self::MoneyMarket | Self::Calibrated)
    }

    /// Whether a node of this form may read an observable of `kind`.
    pub fn accepts(&self, kind: &ObservableKind) -> bool {
        match self {
            Self::Nodes | Self::FlatForward | Self::MonotoneConvex | Self::PiecewiseConstant => {
                matches!(kind, ObservableKind::CurveValue { .. })
            }
            Self::ZeroSpread { .. } => matches!(
                kind,
                ObservableKind::CurveValue {
                    measure: CurveValueMeasure::ZeroSpread,
                    ..
                }
            ),
            Self::MoneyMarket => {
                matches!(
                    kind,
                    ObservableKind::Deposit { .. } | ObservableKind::Fra { .. }
                )
            }
            Self::Calibrated => !matches!(
                kind,
                ObservableKind::CurveValue { .. } | ObservableKind::Fixing { .. }
            ),
            Self::DiscountEquivalent { .. } | Self::OvernightProjection { .. } => false,
        }
    }

    /// How many nodes the form takes: a range, inclusive. A deposit and FRA chain leaves
    /// one for the origin the library adds.
    fn node_count(&self) -> (usize, usize) {
        match self {
            Self::DiscountEquivalent { .. } | Self::OvernightProjection { .. } => (0, 0),
            Self::ZeroSpread { .. } => (1, 1),
            Self::Calibrated => (1, MAX_CALIBRATED_NODES),
            Self::Nodes | Self::FlatForward | Self::MonotoneConvex | Self::PiecewiseConstant => {
                (1, MAX_CURVE_NODES)
            }
            Self::MoneyMarket => (1, MAX_CURVE_NODES - 1),
        }
    }
}

/// Where a node's pillar sits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum NodeDateRule {
    /// At the instrument's end date: from its schedule and convention, a bond's maturity,
    /// or an FX spot's settlement.
    EndDate,
    /// At the instrument's last fixing date: an FRA's or a future's.
    LastFixing,
    /// At an explicit date. The definition then serves only while that date is ahead.
    Explicit {
        /// The pillar date.
        date: BusinessDate,
    },
    /// At the curve value's model time, on the curve's own time basis.
    ModelTime,
}

/// Which of two nodes closer than a minimum gap is dropped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClashDrop {
    /// This node is dropped.
    ThisNode,
    /// The other node is dropped.
    OtherNode,
}

/// What happens when this node's pillar falls within a minimum gap of another's.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClashPolicy {
    /// Fewest calendar days allowed between the two pillars, 1 to 3,660.
    pub min_gap_days: u16,
    /// Which node is dropped when they are closer.
    pub drop: ClashDrop,
}

/// One node of a curve definition: the key whose value it takes and where it sits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NodeDefinition {
    /// The sensitivity bucket, unique within the curve.
    pub label: ReferenceDataId,
    /// The observable whose value the node takes.
    pub market_data_key: MarketDataKey,
    /// The side of its quote taken.
    pub side: ObservationSide,
    /// Where the pillar sits.
    pub date_rule: NodeDateRule,
    /// What happens when another node's pillar is too close.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clash: Option<ClashPolicy>,
    /// A spread added to the value, in the observable's unit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub declared_spread: Option<ExactDecimal>,
    /// The absolute repricing tolerance, in the observable's unit. A repriced node
    /// requires it; a supplied value takes none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tolerance: Option<ExactDecimal>,
    /// Whether the curve cannot be built without this node's value. An optional node
    /// without a value is left out.
    pub required: bool,
}

/// Where a curve's definitional origin value sits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OriginPillar {
    /// At model time zero.
    ModelTime,
    /// At the curve's reference date.
    ReferenceDate,
}

/// A curve's value at its origin, such as a discount factor of 1. It is part of the
/// definition, never market data, and must equal what the representation requires.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CurveOrigin {
    /// The value.
    pub value: ExactDecimal,
    /// Where it sits.
    pub pillar: OriginPillar,
}

/// Convex's definition of one curve: what it is, how it is constructed, and the keys its
/// nodes read. It holds no value and no date.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CurveDefinition {
    /// The curve.
    pub curve_id: CurveId,
    /// Currency of its economic inputs.
    pub currency: Currency,
    /// The library's construction, as its JSON: `role`, `time_basis`, `representation`,
    /// `interpolation`, `extrapolation` and `calibration`, plus a calibrated curve's fit
    /// settings. The engine decodes it strictly.
    pub construction: serde_json::Value,
    /// How the nodes form the curve.
    pub form: CurveForm,
    /// The definitional value at the origin, for a curve of supplied discount factors
    /// or survival probabilities.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<CurveOrigin>,
    /// Nodes, in order.
    pub nodes: Vec<NodeDefinition>,
    /// Curves this one is built from, by identity, all in its group.
    pub depends_on: Vec<CurveId>,
    /// Economic validity; a node at an explicit date ends it by that date.
    pub effective: EffectiveInterval,
    /// Source evidence.
    pub provenance: ReferenceProvenance,
}

impl CurveDefinition {
    /// Validate the definition on its own: node counts and labels, repricing tolerances,
    /// dependencies and the construction's size.
    pub fn validate(&self) -> Result<(), ReferenceError> {
        if !self.construction.is_object() {
            return Err(invalid("a curve's construction is a JSON object"));
        }
        // The size is counted as it is written, and writing stops past the bound.
        let mut size = BoundedSize(0);
        let within = json_depth(&self.construction) <= MAX_CONSTRUCTION_DEPTH
            && serde_json::to_writer(&mut size, &self.construction).is_ok();
        if !within {
            return Err(invalid(
                "a curve's construction is at most 64 KiB and 16 levels deep",
            ));
        }
        if self.origin.is_some() && self.form != CurveForm::Nodes {
            return Err(invalid(
                "only a curve of supplied nodes declares its origin",
            ));
        }
        let (least, most) = self.form.node_count();
        if self.nodes.len() < least || self.nodes.len() + usize::from(self.origin.is_some()) > most
        {
            return Err(invalid(match self.form {
                CurveForm::DiscountEquivalent { .. } | CurveForm::OvernightProjection { .. } => {
                    "a curve taken whole from another holds no nodes"
                }
                CurveForm::ZeroSpread { .. } => "a zero spread curve holds one node",
                CurveForm::Calibrated => "a calibrated curve holds 1 to 128 nodes",
                _ => "a curve holds 1 to 1,024 nodes, counting its origin",
            }));
        }
        let mut labels = BTreeSet::new();
        for node in &self.nodes {
            if !labels.insert(&node.label) {
                return Err(invalid("a node's label is unique within its curve"));
            }
            node.validate(self.form.is_repriced())?;
            if let NodeDateRule::Explicit { date } = &node.date_rule {
                // A pillar at the reference date is the curve's origin; after it, a past one.
                let end = date
                    .date()
                    .as_naive_date()
                    .succ_opt()
                    .map(|next| next.and_time(Default::default()).and_utc());
                if !matches!((self.effective.until, end), (Some(until), Some(end)) if until.datetime() <= end)
                {
                    return Err(invalid(
                        "a definition with a node at an explicit date ends by the end of that date",
                    ));
                }
            }
        }
        let mut dependencies = BTreeSet::new();
        for dependency in &self.depends_on {
            if dependency == &self.curve_id || !dependencies.insert(dependency) {
                return Err(invalid("a curve depends on other curves, each named once"));
            }
        }
        if dependencies.len() >= MAX_GROUP_CURVES {
            return Err(invalid(
                "a curve depends on fewer curves than a group holds",
            ));
        }
        // The library takes a native curve's dependencies to be exactly what it reads.
        if self.form != CurveForm::Calibrated && !self.depends_on.iter().eq(self.form.base()) {
            return Err(invalid(
                "a curve depends on exactly the curve it is built from, and on none if it is built from its own nodes",
            ));
        }
        Ok(())
    }

    /// Check one of the curve's nodes against its observable's definition: the form reads
    /// its kind, the node takes a side it consumes, its own currency is the curve's, and
    /// the date rule fits it.
    pub fn check_node(
        &self,
        node: &NodeDefinition,
        observable: &ObservableDefinition,
    ) -> Result<(), ReferenceError> {
        if !self.form.accepts(&observable.kind) {
            return Err(invalid(
                "a node's observable is a kind its curve's form reads",
            ));
        }
        if !observable.sides.has(node.side) {
            return Err(invalid("a node takes a side its observable consumes"));
        }
        if matches!(
            observable.kind,
            ObservableKind::RepoRate { currency, .. }
                | ObservableKind::CdsParSpread { currency, .. }
                | ObservableKind::CdsUpfront { currency, .. }
                if currency != self.currency
        ) {
            return Err(invalid(WRONG_CURRENCY));
        }
        if self.form == CurveForm::MoneyMarket && node.date_rule != NodeDateRule::EndDate {
            // Its stored recipe has no pillar of its own: the library takes the maturity.
            return Err(invalid(
                "a money market curve's node sits at its instrument's end date",
            ));
        }
        let schedule = observable.schedule.as_ref();
        let fits = match node.date_rule {
            NodeDateRule::ModelTime => {
                matches!(schedule, Some(ObservableSchedule::ModelTime { .. }))
            }
            NodeDateRule::EndDate => match schedule {
                Some(schedule) => !matches!(schedule, ObservableSchedule::ModelTime { .. }),
                // An unscheduled instrument still ends: a bond at maturity, a spot at
                // settlement.
                None => matches!(
                    observable.kind,
                    ObservableKind::BondLevel { .. } | ObservableKind::FxSpot { .. }
                ),
            },
            NodeDateRule::LastFixing => matches!(
                observable.kind,
                ObservableKind::Fra { .. }
                    | ObservableKind::RateFuture { .. }
                    | ObservableKind::OisFuture { .. }
            ),
            NodeDateRule::Explicit { .. } => true,
        };
        if !fits {
            return Err(invalid(
                "a node's date rule fits its observable: model time for a curve value, an end date for an instrument, a last fixing for an FRA or a future",
            ));
        }
        Ok(())
    }
}

const WRONG_CURRENCY: &str = "a node's instrument is in its curve's currency";

impl NodeDefinition {
    fn validate(&self, repriced: bool) -> Result<(), ReferenceError> {
        match (repriced, &self.tolerance) {
            (true, None) => {
                return Err(invalid("a repriced node declares its tolerance"));
            }
            (false, Some(_)) => {
                return Err(invalid("a supplied value takes no repricing tolerance"));
            }
            (true, Some(tolerance)) if tolerance.decimal() <= Decimal::ZERO => {
                return Err(invalid("a node's tolerance is above 0"));
            }
            _ => {}
        }
        if self
            .clash
            .is_some_and(|clash| clash.min_gap_days == 0 || clash.min_gap_days > MAX_CLASH_GAP_DAYS)
        {
            return Err(invalid("a clash gap is 1 to 3,660 days"));
        }
        Ok(())
    }
}

/// Curves defined and built together, in dependency order. Every member's dependencies
/// are members too.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CurveGroupDefinition {
    /// The group.
    pub group_id: ReferenceDataId,
    /// Its curves, 1 to 64, each named once.
    pub curves: Vec<CurveId>,
    /// Economic validity.
    pub effective: EffectiveInterval,
    /// Source evidence.
    pub provenance: ReferenceProvenance,
}

impl CurveGroupDefinition {
    /// Validate the group on its own: 1 to 64 curves, each named once.
    pub fn validate(&self) -> Result<(), ReferenceError> {
        if self.curves.is_empty() || self.curves.len() > MAX_GROUP_CURVES {
            return Err(invalid("a curve group holds 1 to 64 curves"));
        }
        if self.curves.iter().collect::<BTreeSet<_>>().len() != self.curves.len() {
            return Err(invalid("a curve group names each curve once"));
        }
        Ok(())
    }
}

/// A writer that counts bytes and refuses any past the construction bound.
struct BoundedSize(usize);

impl std::io::Write for BoundedSize {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0 += bytes.len();
        if self.0 > MAX_CONSTRUCTION_BYTES {
            return Err(std::io::ErrorKind::FileTooLarge.into());
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn json_depth(value: &serde_json::Value) -> usize {
    let mut deepest = 0;
    let mut pending = vec![(value, 1)];
    while let Some((value, depth)) = pending.pop() {
        deepest = deepest.max(depth);
        if depth > MAX_CONSTRUCTION_DEPTH {
            break;
        }
        match value {
            serde_json::Value::Array(items) => {
                pending.extend(items.iter().map(|item| (item, depth + 1)));
            }
            serde_json::Value::Object(items) => {
                pending.extend(items.values().map(|item| (item, depth + 1)));
            }
            _ => {}
        }
    }
    deepest
}

fn invalid(reason: &'static str) -> ReferenceError {
    ReferenceError::InvalidInput(reason)
}

/// Check curve definitions and groups against the resources they name, at commit. Each
/// resource is read as this command leaves it: its version in the commit, else the
/// current stored one.
/// - Each node's observable exists and passes [`CurveDefinition::check_node`], and its
///   rate indices are in the curve's currency, but for a cross-currency basis.
/// - Each dependency's definition exists, and following definitions from the curve never
///   returns to it within one group's size.
/// - Each group's curves exist, depend only on members, and hold at most 4,096 nodes.
///
/// Each resource is read once a commit.
pub(crate) fn validate_curve_links(
    commit: &crate::reference_repository::ReferenceCommit,
    current: &mut impl FnMut(
        &crate::reference_master::MasterKey,
    )
        -> Result<Option<crate::reference_master::MasterRecord>, ReferenceError>,
) -> Result<(), ReferenceError> {
    use crate::reference_master::{MasterDefinition, MasterKey};
    if !commit.master_records.iter().any(|record| {
        matches!(
            record.definition,
            MasterDefinition::CurveDefinition(_) | MasterDefinition::CurveGroup(_)
        )
    }) {
        return Ok(());
    }
    let written: BTreeMap<MasterKey, &MasterDefinition> = commit
        .master_records
        .iter()
        .map(|record| (record.definition.key(), &record.definition))
        .collect();
    let mut latest = |key: &MasterKey| -> Result<Option<MasterDefinition>, ReferenceError> {
        Ok(match written.get(key) {
            Some(definition) => Some((*definition).clone()),
            None => current(key)?.map(|record| record.definition),
        })
    };
    // Each curve's dependencies and node count.
    let mut curves: BTreeMap<CurveId, Option<(Vec<CurveId>, usize)>> = BTreeMap::new();
    let mut observables: BTreeMap<MarketDataKey, ObservableDefinition> = BTreeMap::new();
    let mut currencies: BTreeMap<ReferenceDataId, Currency> = BTreeMap::new();
    for record in &commit.master_records {
        match &record.definition {
            MasterDefinition::CurveDefinition(definition) => {
                for node in &definition.nodes {
                    if !observables.contains_key(&node.market_data_key) {
                        let key = MasterKey::Observable(node.market_data_key.clone());
                        let Some(MasterDefinition::Observable(observable)) = latest(&key)? else {
                            return Err(invalid("a node's key has an observable definition"));
                        };
                        observables.insert(node.market_data_key.clone(), *observable);
                    }
                    let observable = &observables[&node.market_data_key];
                    definition.check_node(node, observable)?;
                    if matches!(observable.kind, ObservableKind::CrossCurrencyBasis { .. }) {
                        continue;
                    }
                    for id in observable.kind.rate_indices() {
                        if !currencies.contains_key(id) {
                            let Some(MasterDefinition::RateIndex(index)) =
                                latest(&MasterKey::RateIndex(id.clone()))?
                            else {
                                return Err(invalid("a node's rate index is defined"));
                            };
                            currencies.insert(id.clone(), index.currency);
                        }
                        if currencies[id] != definition.currency {
                            return Err(invalid(WRONG_CURRENCY));
                        }
                    }
                }
                let mut reached = BTreeSet::new();
                let mut pending = definition.depends_on.clone();
                while let Some(id) = pending.pop() {
                    if id == definition.curve_id {
                        return Err(invalid("a curve's dependencies never lead back to it"));
                    }
                    if !reached.insert(id.clone()) {
                        continue;
                    }
                    if reached.len() >= MAX_GROUP_CURVES {
                        return Err(invalid("a curve's dependencies fit within one group"));
                    }
                    let Some((depends_on, _)) = shape(&id, &mut curves, &mut latest)? else {
                        return Err(invalid("a curve depends on defined curves"));
                    };
                    pending.extend(depends_on);
                }
            }
            MasterDefinition::CurveGroup(group) => {
                let members: BTreeSet<_> = group.curves.iter().collect();
                let mut nodes = 0;
                for id in &group.curves {
                    let (depends_on, count) = shape(id, &mut curves, &mut latest)?
                        .ok_or(invalid("a curve group holds defined curves"))?;
                    if depends_on
                        .iter()
                        .any(|dependency| !members.contains(dependency))
                    {
                        return Err(invalid("a group's curves depend only on its members"));
                    }
                    nodes += count;
                }
                if nodes > MAX_GROUP_NODES {
                    return Err(invalid("a curve group holds at most 4,096 nodes"));
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// A curve's dependencies and node count, read once into `curves`.
fn shape(
    id: &CurveId,
    curves: &mut BTreeMap<CurveId, Option<(Vec<CurveId>, usize)>>,
    latest: &mut impl FnMut(
        &crate::reference_master::MasterKey,
    )
        -> Result<Option<crate::reference_master::MasterDefinition>, ReferenceError>,
) -> Result<Option<(Vec<CurveId>, usize)>, ReferenceError> {
    use crate::reference_master::{MasterDefinition, MasterKey};
    if let Some(known) = curves.get(id) {
        return Ok(known.clone());
    }
    let known = match latest(&MasterKey::CurveDefinition(id.clone()))? {
        Some(MasterDefinition::CurveDefinition(curve)) => {
            Some((curve.depends_on, curve.nodes.len()))
        }
        _ => None,
    };
    curves.insert(id.clone(), known.clone());
    Ok(known)
}
