//! Curve definitions and curve groups.
//!
//! A curve definition holds no value and no date. Its nodes name market data keys, and
//! the values arrive separately, so one definition serves every business day. The
//! library's own construction vocabulary (role, time basis, representation,
//! interpolation, extrapolation and calibration settings) is carried as its JSON, which
//! the engine decodes strictly at commit and at build. Curves that depend on each other
//! are defined together in a group and built in dependency order.
#![forbid(unsafe_code)]

use convex_core::contracts::{BusinessDate, CurveId, ExactDecimal, ReferenceDataId, UtcTimestamp};
use convex_core::Currency;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

use crate::config::UpdateFrequency;
use crate::linked_curve_groups::{order_linked_groups, DefinedCurveGroup, LinkedGroupError};
use crate::market_data_keys::{
    CurveValueMeasure, MarketDataKey, ObservableDefinition, ObservableKind, ObservationSide,
};
use crate::market_data_set::{MarketDataSetId, SetPurpose};
use crate::market_override::TargetDefinitions;
use crate::reference_master::{
    EffectiveInterval, MasterDefinition, MasterKey, MasterRecord, ReferenceProvenance,
};
use crate::reference_repository::{ReferenceCommit, ReferenceError};

/// Most nodes one curve definition holds; the library's node bound.
pub const MAX_CURVE_NODES: usize = 1_024;
/// Most nodes a calibrated curve holds; the library's helper bound for a fit.
pub const MAX_CALIBRATED_NODES: usize = 128;
/// Most nodes an inflation curve holds.
pub const MAX_INFLATION_NODES: usize = 128;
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
    /// An inflation index's published levels, in effect when the curve is built, and
    /// zero-coupon inflation swaps, each fixing one later month's level.
    ZeroCouponInflationSwaps,
    /// Instruments the library calibrates as one graph: OIS, swaps, futures, basis swaps,
    /// CDS, bonds and repo. The fit is captured with the snapshot that uses it. A curve
    /// value, a fixing or a future's convexity is not such an instrument, and nor is an
    /// inflation swap.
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
            | Self::ZeroCouponInflationSwaps
            | Self::Calibrated => None,
        }
    }

    /// Whether each node is an instrument repriced to a tolerance.
    pub fn is_repriced(&self) -> bool {
        matches!(
            self,
            Self::MoneyMarket | Self::ZeroCouponInflationSwaps | Self::Calibrated
        )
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
            Self::ZeroCouponInflationSwaps => {
                matches!(kind, ObservableKind::InflationZeroCoupon { .. })
            }
            Self::Calibrated => !matches!(
                kind,
                ObservableKind::CurveValue { .. }
                    | ObservableKind::Fixing { .. }
                    | ObservableKind::FuturesConvexity { .. }
                    | ObservableKind::InflationZeroCoupon { .. }
                    | ObservableKind::InflationYearOnYear { .. }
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
            Self::ZeroCouponInflationSwaps => (1, MAX_INFLATION_NODES),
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

/// The convexity of an overnight index future's node: how far its futures rate is above the
/// forward rate the curve gives.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum NodeConvexity {
    /// None: the futures rate is taken as the forward.
    Zero {},
    /// The value of an observable, resolved as the node's quote is.
    Observed {
        /// The futures convexity observable of the node's own contract.
        market_data_key: MarketDataKey,
    },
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
    /// An overnight index future's convexity, which its node must state and no other may.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub convexity: Option<NodeConvexity>,
    /// A spread added to the value, in the observable's unit. An overnight index future takes
    /// none: its convexity is its one adjustment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub declared_spread: Option<ExactDecimal>,
    /// The absolute repricing tolerance, in the observable's unit. A repriced node
    /// requires it; a supplied value and an FX spot, which no helper reprices, take none.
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
    /// settings and an inflation curve's seasonal factors. The engine decodes it strictly.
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
        if self.nodes.len() < least || self.recipe_node_count() > most {
            return Err(invalid(match self.form {
                CurveForm::DiscountEquivalent { .. } | CurveForm::OvernightProjection { .. } => {
                    "a curve taken whole from another holds no nodes"
                }
                CurveForm::ZeroSpread { .. } => "a zero spread curve holds one node",
                CurveForm::Calibrated => "a calibrated curve holds 1 to 128 nodes",
                CurveForm::ZeroCouponInflationSwaps => "an inflation curve holds 1 to 128 nodes",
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

    /// The nodes its recipe holds: its own, and an origin.
    pub(crate) fn recipe_node_count(&self) -> usize {
        self.nodes.len() + usize::from(self.origin.is_some())
    }

    /// Check one of the curve's nodes against its observable's definition: the form reads
    /// its kind, the node takes a side it consumes, its own currency is the curve's, and
    /// the date rule fits it. A repriced node declares its tolerance. An overnight index
    /// future's sits where its contract's last rate ends and states its convexity, whose own
    /// observable [`ObservableDefinition::check_convexity_of`] checks.
    /// An FX spot is not repriced: it sits at its settlement, with no tolerance or clash, and
    /// supplies its forwards' spot.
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
        if matches!(observable.kind, ObservableKind::FxSpot { .. }) {
            if node.date_rule != NodeDateRule::EndDate
                || node.tolerance.is_some()
                || node.clash.is_some()
            {
                return Err(invalid(
                    "an FX spot node sits at its settlement, with no tolerance or clash",
                ));
            }
        } else if self.form.is_repriced() && node.tolerance.is_none() {
            return Err(invalid("a repriced node declares its tolerance"));
        }
        let is_future = matches!(observable.kind, ObservableKind::OisFuture { .. });
        if is_future != node.convexity.is_some() {
            return Err(invalid(
                "an overnight index future's node, and no other, states its convexity",
            ));
        }
        if is_future && node.date_rule != NodeDateRule::EndDate {
            return Err(invalid(
                "an overnight index future's node sits where its contract's last rate ends",
            ));
        }
        if is_future && node.declared_spread.is_some() {
            return Err(invalid(
                "an overnight index future's node takes no declared spread beside its convexity",
            ));
        }
        if !observable.sides.has(node.side) {
            return Err(invalid("a node takes a side its observable consumes"));
        }
        if observable
            .kind
            .currency()
            .is_some_and(|currency| currency != self.currency)
        {
            return Err(invalid(WRONG_CURRENCY));
        }
        if matches!(
            self.form,
            CurveForm::MoneyMarket | CurveForm::ZeroCouponInflationSwaps
        ) && node.date_rule != NodeDateRule::EndDate
        {
            // Its stored recipe has no pillar of its own: the library takes the maturity.
            return Err(invalid(
                "a money market or inflation curve's node sits at its instrument's end date",
            ));
        }
        // A repriced form reads only instruments, and every other form only curve values.
        let fits = match node.date_rule {
            NodeDateRule::ModelTime => !self.form.is_repriced(),
            NodeDateRule::EndDate => self.form.is_repriced(),
            NodeDateRule::Explicit { .. } => true,
        };
        if !fits {
            return Err(invalid(
                "a node's date rule fits its observable: model time for a curve value, an end date for an instrument",
            ));
        }
        Ok(())
    }
}

const WRONG_CURRENCY: &str = "a node's instrument is in its curve's currency";

impl NodeDefinition {
    /// The key its convexity is read from, where it is observed.
    pub fn convexity_key(&self) -> Option<&MarketDataKey> {
        match &self.convexity {
            Some(NodeConvexity::Observed { market_data_key }) => Some(market_data_key),
            Some(NodeConvexity::Zero {}) | None => None,
        }
    }

    /// Every key it reads a value of: its quote's, and its observed convexity's.
    pub fn market_data_keys(&self) -> impl Iterator<Item = &MarketDataKey> {
        std::iter::once(&self.market_data_key).chain(self.convexity_key())
    }

    fn validate(&self, repriced: bool) -> Result<(), ReferenceError> {
        match (repriced, &self.tolerance) {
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

/// Curves defined and built together, in dependency order. Every member's dependencies are
/// members too, or curves of a group this one depends on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CurveGroupDefinition {
    /// The group.
    pub group_id: ReferenceDataId,
    /// Its curves, 1 to 64, each named once.
    pub curves: Vec<CurveId>,
    /// The other groups whose curves its own read, each named once. Such a group is built
    /// first, and this one again whenever it is.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub depends_on: Vec<ReferenceDataId>,
    /// When the Live runtime builds its curves again: by default, on each change of a value
    /// they read.
    #[serde(default)]
    pub rebuild: UpdateFrequency,
    /// Economic validity.
    pub effective: EffectiveInterval,
    /// Source evidence.
    pub provenance: ReferenceProvenance,
}

impl CurveGroupDefinition {
    /// Validate the group on its own: 1 to 64 curves, each named once, the other groups it
    /// depends on, each named once, and its rebuild's bounds.
    pub fn validate(&self) -> Result<(), ReferenceError> {
        if self.curves.is_empty() || self.curves.len() > MAX_GROUP_CURVES {
            return Err(invalid("a curve group holds 1 to 64 curves"));
        }
        if self.curves.iter().collect::<BTreeSet<_>>().len() != self.curves.len() {
            return Err(invalid("a curve group names each curve once"));
        }
        // Each group beneath holds a curve, and they hold at most 64 with this one's.
        let depends_on: BTreeSet<_> = self.depends_on.iter().collect();
        if depends_on.len() != self.depends_on.len()
            || depends_on.contains(&self.group_id)
            || depends_on.len() >= MAX_GROUP_CURVES
        {
            return Err(invalid(
                "a curve group depends on fewer than 64 other groups, each named once",
            ));
        }
        self.rebuild
            .validate()
            .map_err(ReferenceError::InvalidInput)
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

impl<F> TargetDefinitions for AtCommit<'_, F>
where
    F: FnMut(&MasterKey) -> Result<Option<MasterRecord>, ReferenceError>,
{
    fn curve(&mut self, curve_id: &CurveId) -> Result<Option<&CurveDefinition>, ReferenceError> {
        Ok(
            match self.get(MasterKey::CurveDefinition(curve_id.clone()))? {
                Some(MasterDefinition::CurveDefinition(curve)) => Some(curve),
                _ => None,
            },
        )
    }

    fn observable(
        &mut self,
        key: &MarketDataKey,
    ) -> Result<Option<&ObservableDefinition>, ReferenceError> {
        Ok(match self.get(MasterKey::Observable(key.clone()))? {
            Some(MasterDefinition::Observable(observable)) => Some(observable),
            _ => None,
        })
    }
}

/// Master resources as a commit leaves them: the version it writes, else the current one
/// known by the commit's time. Each is read once.
pub(crate) struct AtCommit<'c, F> {
    recorded_at: UtcTimestamp,
    current: F,
    read: BTreeMap<MasterKey, Option<Cow<'c, MasterDefinition>>>,
}

impl<'c, F> AtCommit<'c, F>
where
    F: FnMut(&MasterKey) -> Result<Option<MasterRecord>, ReferenceError>,
{
    pub(crate) fn new(commit: &'c ReferenceCommit, current: F) -> Self {
        Self {
            recorded_at: commit.recorded_at,
            current,
            read: commit
                .master_records
                .iter()
                .map(|record| {
                    let definition = &record.definition;
                    (definition.key(), Some(Cow::Borrowed(definition)))
                })
                .collect(),
        }
    }

    pub(crate) fn get(
        &mut self,
        key: MasterKey,
    ) -> Result<Option<&MasterDefinition>, ReferenceError> {
        if !self.read.contains_key(&key) {
            let stored = (self.current)(&key)?
                .filter(|record| record.recorded_at <= self.recorded_at)
                .map(|record| Cow::Owned(record.definition));
            self.read.insert(key.clone(), stored);
        }
        Ok(self.read[&key].as_deref())
    }

    /// The stored record of `key`, which a commit writing `key` replaces.
    pub(crate) fn replaced(
        &mut self,
        key: &MasterKey,
    ) -> Result<Option<MasterRecord>, ReferenceError> {
        (self.current)(key)
    }

    /// The curve group `id`, if it is defined.
    pub(crate) fn curve_group(
        &mut self,
        id: &ReferenceDataId,
    ) -> Result<Option<&CurveGroupDefinition>, ReferenceError> {
        Ok(match self.get(MasterKey::CurveGroup(id.clone()))? {
            Some(MasterDefinition::CurveGroup(group)) => Some(group),
            _ => None,
        })
    }

    /// `group` and every defined group beneath it, by ID, each with its curves' definitions;
    /// refused past the groups that could hold what one snapshot can.
    fn linked_groups(
        &mut self,
        group: &CurveGroupDefinition,
    ) -> Result<
        BTreeMap<ReferenceDataId, (CurveGroupDefinition, Vec<CurveDefinition>)>,
        ReferenceError,
    > {
        let mut linked = BTreeMap::new();
        let mut pending = vec![group.group_id.clone()];
        while let Some(id) = pending.pop() {
            if linked.contains_key(&id) {
                continue;
            }
            if linked.len() >= MAX_GROUP_CURVES {
                return Err(LinkedGroupError::TooLarge.into());
            }
            let Some(group) = self.curve_group(&id)?.cloned() else {
                continue;
            };
            let mut curves = Vec::with_capacity(group.curves.len());
            for id in &group.curves {
                let curve = self.curve(id)?;
                curves.push(
                    curve
                        .ok_or(invalid("a curve group holds defined curves"))?
                        .clone(),
                );
            }
            pending.extend(group.depends_on.iter().cloned());
            linked.insert(id, (group, curves));
        }
        Ok(linked)
    }

    /// What the market data set `id` is for, if it is defined.
    pub(crate) fn set_purpose(
        &mut self,
        id: &MarketDataSetId,
    ) -> Result<Option<SetPurpose>, ReferenceError> {
        Ok(match self.get(MasterKey::MarketDataSet(id.clone()))? {
            Some(MasterDefinition::MarketDataSet(set)) => Some(set.purpose),
            _ => None,
        })
    }
}

/// Check curve definitions and groups against the resources they name, at commit.
/// - Each node's observable exists and passes [`CurveDefinition::check_node`], and its rate
///   or inflation indices are in the curve's currency, but for a cross-currency basis.
/// - The observable of each node's convexity exists and passes
///   [`ObservableDefinition::check_convexity_of`].
/// - Each dependency's definition exists, and following definitions from the curve never
///   returns to it within one group's size.
/// - Each group's curves exist, and the calibrated ones hold at most 128 nodes.
/// - Each group and those beneath it may be built on one another
///   ([`order_linked_groups`]).
pub(crate) fn validate_curve_links(
    commit: &ReferenceCommit,
    current: impl FnMut(&MasterKey) -> Result<Option<MasterRecord>, ReferenceError>,
) -> Result<(), ReferenceError> {
    if !commit.master_records.iter().any(|record| {
        matches!(
            record.definition,
            MasterDefinition::CurveDefinition(_) | MasterDefinition::CurveGroup(_)
        )
    }) {
        return Ok(());
    }
    let mut resources = AtCommit::new(commit, current);
    for record in &commit.master_records {
        match &record.definition {
            MasterDefinition::CurveDefinition(definition) => {
                for node in &definition.nodes {
                    let missing = invalid("a node's key has an observable definition");
                    let observable = resources
                        .observable(&node.market_data_key)?
                        .cloned()
                        .ok_or(missing.clone())?;
                    definition.check_node(node, &observable)?;
                    if let Some(key) = node.convexity_key() {
                        let convexity = resources.observable(key)?.ok_or(missing)?;
                        convexity.check_convexity_of(&observable)?;
                    }
                    let indices = match &observable.kind {
                        ObservableKind::CrossCurrencyBasis { .. } => vec![],
                        kind => kind.index_keys(),
                    };
                    for index in indices {
                        let currency = match resources.get(index)? {
                            Some(MasterDefinition::RateIndex(index)) => index.currency,
                            Some(MasterDefinition::InflationIndex(index)) => index.currency,
                            _ => return Err(invalid("a node's index is defined")),
                        };
                        if currency != definition.currency {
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
                    let curve = resources
                        .curve(&id)?
                        .ok_or(invalid("a curve depends on defined curves"))?;
                    pending.extend(curve.depends_on.iter().cloned());
                }
            }
            MasterDefinition::CurveGroup(group) => {
                let linked = resources.linked_groups(group)?;
                let defined = |id: &ReferenceDataId| {
                    let (group, curves) = linked.get(id)?;
                    Some(DefinedCurveGroup {
                        group,
                        curves: curves.iter().collect(),
                    })
                };
                order_linked_groups(&group.group_id, defined)?;
                // One capture holds every calibrated curve of the group.
                let own = linked.get(&group.group_id).into_iter();
                let calibrated = own
                    .flat_map(|(_, curves)| curves)
                    .filter(|curve| curve.form == CurveForm::Calibrated);
                if calibrated.map(|curve| curve.nodes.len()).sum::<usize>() > MAX_CALIBRATED_NODES {
                    return Err(invalid(
                        "a group's calibrated curves hold at most 128 nodes between them",
                    ));
                }
            }
            _ => {}
        }
    }
    Ok(())
}
