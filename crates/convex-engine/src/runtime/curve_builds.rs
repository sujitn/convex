//! The last build of each curve group a Live runtime builds, as one tick reads it. The
//! runtime hands it to the requests priced beside that tick's results, so a request prices
//! a curve on the values the results were valued on.
#![forbid(unsafe_code)]
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeMap;
use std::sync::Arc;

use convex_core::contracts::{CurveId, ReferenceDataId, SourceId, UtcTimestamp};
use convex_ports::market_data_set::MarketDataSetId;
use convex_ports::snapshot::{capture_of, SharedCalibration, SnapshotCurveRecipe};

use crate::calibration_replay::check_kept_fits;
use crate::curve_instances::{
    extend_missing_records, AwaitedFixing, CurveBuild, CurveInputs, CurveInstanceError,
    CurveInstances, NodePillars,
};
use crate::index_fixings::LateFixing;
use crate::market_data_sets::{SetCurves, SetCurvesError};

/// One group's last build.
#[derive(Debug)]
pub(super) struct Built {
    /// The instant its values were read at.
    pub(super) at: UtcTimestamp,
    /// Its curves, or why it has none.
    pub(super) outcome: Result<Arc<CurveInstances>, String>,
    /// The fixings it did without: not held, and observed by its instruments or passed over
    /// for the one they carry.
    pub(super) unheld_fixings: Vec<AwaitedFixing>,
    /// What it was built from; none where it was refused before any value was read for it.
    pub(super) inputs: Option<BuildInputs>,
}

/// What one group was built from, in a build of linked groups.
#[derive(Debug)]
pub(super) struct BuildInputs {
    /// The linked groups, and the values they read.
    pub(super) set_curves: Arc<SetCurves>,
    /// Where the group placed the nodes it read; none where it failed before that.
    pub(super) pillars: Option<NodePillars>,
}

impl Built {
    /// What came of a build of one of the groups of `set_curves`, which placed its nodes at
    /// `pillars`.
    pub(super) fn of(
        outcome: Result<CurveBuild, SetCurvesError>,
        pillars: Option<NodePillars>,
        set_curves: &Arc<SetCurves>,
    ) -> Self {
        let (outcome, unheld_fixings) = match outcome {
            Ok(build) => (Ok(Arc::new(build.instances)), build.awaited_fixings),
            Err(error) => {
                let reason = error.to_string();
                let unheld = match error {
                    SetCurvesError::Build(CurveInstanceError::MissingFixings {
                        missing,
                        also_late,
                    }) => [missing, also_late].concat(),
                    SetCurvesError::Build(CurveInstanceError::FixingsNotEntitled {
                        also_late,
                        ..
                    }) => also_late,
                    _ => Vec::new(),
                };
                (Err(reason), unheld)
            }
        };
        Self {
            at: set_curves.read_at(),
            outcome,
            unheld_fixings,
            inputs: Some(BuildInputs {
                set_curves: Arc::clone(set_curves),
                pillars,
            }),
        }
    }

    /// A build refused at `at` for `reason`, before any value was read for it.
    pub(super) fn refused(at: UtcTimestamp, reason: &str) -> Self {
        Self {
            at,
            outcome: Err(reason.to_owned()),
            unheld_fixings: Vec::new(),
            inputs: None,
        }
    }

    /// Its curves; none where the build failed.
    pub(super) fn curves(&self) -> Option<&Arc<CurveInstances>> {
        self.outcome.as_ref().ok()
    }

    /// Where its group's curves are read from.
    pub(super) fn source(&self) -> CurveSource {
        let curves = self.curves().cloned();
        curves.map_or(CurveSource::Missing, CurveSource::Built)
    }

    /// The fixings it did without that are due by `known_at`.
    pub(super) fn late_fixings(
        &self,
        known_at: UtcTimestamp,
    ) -> impl Iterator<Item = LateFixing> + '_ {
        let unheld = self.unheld_fixings.iter();
        unheld.filter_map(move |fixing| fixing.late_at(known_at))
    }

    /// What each curve of `group_id`, its group, read; none where no value was.
    pub(super) fn curve_inputs(&self, group_id: &ReferenceDataId) -> Vec<CurveInputs> {
        let inputs = self.inputs.as_ref();
        inputs.map_or_else(Vec::new, |inputs| {
            let pillars = inputs.pillars.as_ref();
            inputs.set_curves.curve_inputs(group_id, pillars)
        })
    }
}

/// One group the set selects, as a tick finds it.
#[derive(Debug, Clone)]
pub(super) enum GroupState {
    /// Its last build, one that failed included.
    Built(Arc<Built>),
    /// Not built yet: its curves are read as stored.
    AwaitingFirstBuild,
    /// Not built: the runtime's configuration requires none of its curves.
    NotRequired,
    /// Not in force.
    NotInForce,
    /// The runtime has stopped: no build of it is read, and it is not built again.
    Stopped,
}

impl GroupState {
    /// Its last build, if it has one.
    pub(super) fn built(&self) -> Option<&Built> {
        match self {
            Self::Built(built) => Some(built),
            _ => None,
        }
    }
}

/// Where one curve is read from.
#[derive(Debug, Clone)]
pub(crate) enum CurveSource {
    /// The store: no group defines it, or its one group has not been built yet.
    Stored,
    /// Its group's last build.
    Built(Arc<CurveInstances>),
    /// Nowhere: its group's last build failed, or its group left force.
    Missing,
    /// Nowhere: two groups define it.
    Contested,
    /// Its group is one the runtime does not build. A tick reads it as missing; a request may
    /// name a curve the runtime does not require, and reads it from the store.
    NotRequired,
}

/// The groups, and where a tick reads their curves from.
#[derive(Debug, Clone, Default)]
pub(crate) struct CurveBuilds {
    /// The set that selects the groups; none where the runtime builds no curve.
    pub(super) set_id: Option<MarketDataSetId>,
    /// Where each curve the groups define is read from; every other is read from the store.
    sources: BTreeMap<CurveId, CurveSource>,
    pub(super) groups: BTreeMap<ReferenceDataId, GroupState>,
    /// The captures the tick left out, by group ID.
    pub(super) omitted_captures: BTreeMap<SourceId, CaptureOmission>,
}

impl CurveBuilds {
    pub(super) fn new(
        set_id: MarketDataSetId,
        sources: BTreeMap<CurveId, CurveSource>,
        groups: BTreeMap<ReferenceDataId, GroupState>,
    ) -> Self {
        Self {
            set_id: Some(set_id),
            sources,
            groups,
            omitted_captures: BTreeMap::new(),
        }
    }

    /// Read `built`, a build of `group_id`, in place of the group's last.
    pub(super) fn replace(&mut self, group_id: ReferenceDataId, built: Built) {
        let inputs = built.inputs.as_ref();
        let curve_ids = inputs.map_or(&[][..], |read| read.set_curves.group_curve_ids(&group_id));
        for curve_id in curve_ids {
            match self.sources.get_mut(curve_id) {
                // A curve two groups define is read from neither, whatever is built.
                Some(CurveSource::Contested) | None => {}
                Some(source) => *source = built.source(),
            }
        }
        let state = GroupState::Built(Arc::new(built));
        self.groups.insert(group_id, state);
    }

    /// Where a tick reads `curve_id` from.
    pub(super) fn source(&self, curve_id: &CurveId) -> &CurveSource {
        self.sources.get(curve_id).unwrap_or(&CurveSource::Stored)
    }

    /// Whether a request that names `curve_id` reads it from the store.
    pub(crate) fn is_stored(&self, curve_id: &CurveId) -> bool {
        matches!(
            self.source(curve_id),
            CurveSource::Stored | CurveSource::NotRequired
        )
    }

    /// Whether `curve_id`, read from the store, is read with the stored revision of `base` it is
    /// built on. As in a tick, a curve no group defines is not read on one a group defines; one
    /// of a group the runtime does not build is read whole from the store.
    pub(crate) fn is_stored_beneath(&self, curve_id: &CurveId, base: &CurveId) -> bool {
        match self.source(base) {
            CurveSource::Stored => true,
            CurveSource::NotRequired => matches!(self.source(curve_id), CurveSource::NotRequired),
            CurveSource::Built(_) | CurveSource::Missing | CurveSource::Contested => false,
        }
    }

    /// These builds once the runtime that keeps them current has stopped: each curve it built
    /// is missing.
    pub(super) fn stopped(&self) -> Self {
        let sources = self.sources.iter().map(|(curve_id, source)| {
            let source = match source {
                CurveSource::Built(_) => CurveSource::Missing,
                source => source.clone(),
            };
            (curve_id.clone(), source)
        });
        let groups = self.groups.iter().map(|(group_id, state)| {
            let state = match state {
                GroupState::NotRequired | GroupState::NotInForce => state.clone(),
                _ => GroupState::Stopped,
            };
            (group_id.clone(), state)
        });
        Self {
            set_id: self.set_id.clone(),
            sources: sources.collect(),
            groups: groups.collect(),
            omitted_captures: BTreeMap::new(),
        }
    }

    /// When the latest of them was recorded; `None` where none is held.
    pub(crate) fn recorded_at(&self) -> Option<UtcTimestamp> {
        let built = self.sources.values().filter_map(|source| match source {
            CurveSource::Built(curves) => Some(curves),
            _ => None,
        });
        built
            .flat_map(|curves| {
                let recipes = curves.recipes.iter().map(|record| record.recorded_at);
                let captures = curves.calibrations.iter().map(|held| held.recorded_at);
                recipes.chain(captures)
            })
            .max()
    }

    /// `curve_id` as last built, with every curve it is built or fitted on, for a request that
    /// prices at `known_at`; `None` where a tick then would read none.
    pub(crate) fn built_with_dependencies(
        &self,
        curve_id: &CurveId,
        known_at: UtcTimestamp,
    ) -> Option<CurveInstances> {
        let CurveSource::Built(curves) = self.source(curve_id) else {
            return None;
        };
        if let Some(capture) = capture_of(&curves.calibrations, curve_id.as_str()) {
            return self.with_those_beneath(capture, known_at, known_at).ok();
        }
        let mut recipes = Vec::new();
        add_with_dependencies(&mut recipes, curve_id, |id| self.built_recipe(id));
        (!recipes.is_empty()).then_some(CurveInstances {
            recipes,
            calibrations: Vec::new(),
        })
    }

    /// The record of native curve `curve_id` in its group's last build, if it has one.
    pub(super) fn built_recipe(&self, curve_id: &CurveId) -> Option<&SnapshotCurveRecipe> {
        match self.source(curve_id) {
            CurveSource::Built(curves) => {
                (curves.recipes.iter()).find(|record| record.curve_id == *curve_id)
            }
            _ => None,
        }
    }

    /// `capture` with every curve beneath it, where a tick at `as_of` that knows what was
    /// recorded by `known_at` may read them all, each as `capture` was fitted on it. One it
    /// may not read is left out, so only the bonds priced on its curves fail, not the tick.
    pub(super) fn with_those_beneath(
        &self,
        capture: &SharedCalibration,
        as_of: UtcTimestamp,
        known_at: UtcTimestamp,
    ) -> Result<CurveInstances, CaptureOmission> {
        if !is_of_date(capture, as_of) {
            return Err(CaptureOmission::Unreadable);
        }
        let mut read = CurveInstances {
            recipes: Vec::new(),
            calibrations: vec![capture.clone()],
        };
        let mut pending: Vec<&CurveId> = upstream_ids(capture).collect();
        while let Some(id) = pending.pop() {
            let missing = || CaptureOmission::UpstreamUnreadable(id.clone());
            let CurveSource::Built(curves) = self.source(id) else {
                return Err(missing());
            };
            let Some(held) = capture_of(&curves.calibrations, id.as_str()) else {
                add_with_dependencies(&mut read.recipes, id, |id| self.built_recipe(id));
                continue;
            };
            let mut captures = read.calibrations.iter();
            if captures.any(|capture| capture.graph_id == held.graph_id) {
                continue;
            }
            if !is_of_date(held, as_of) {
                return Err(missing());
            }
            read.calibrations.push(held.clone());
            pending.extend(upstream_ids(held));
        }
        match check_kept_fits(&read.recipes, &read.calibrations, as_of, known_at) {
            Ok(()) => Ok(read),
            Err(_) => Err(CaptureOmission::Unreadable),
        }
    }
}

/// Why a tick leaves a group's capture out, so only the bonds priced on its curves fail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum CaptureOmission {
    /// It was fitted on another UTC date than the tick's, on values read after its cutoff, or
    /// on another build of a curve than the one held.
    Unreadable,
    /// The tick cannot read this curve of another group, which it was fitted on.
    UpstreamUnreadable(CurveId),
    /// With it, the snapshot holds more than one may.
    PastBounds,
    /// The configuration requires none of its curves, and the tick reads no group fitted on them.
    Unread,
}

impl std::fmt::Display for CaptureOmission {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unreadable => f.write_str(
                "it was fitted on another UTC date, on later values, or on another build of a \
                 curve it reads",
            ),
            Self::UpstreamUnreadable(curve_id) => {
                write!(
                    f,
                    "it was fitted on curve {curve_id}, which the tick cannot read"
                )
            }
            Self::PastBounds => {
                f.write_str("with it, a snapshot holds more curves, inputs or bytes than it may")
            }
            Self::Unread => f.write_str(
                "the configuration requires none of its curves, and the tick reads no group \
                 fitted on them",
            ),
        }
    }
}

/// Whether `capture`'s values were read on `as_of`'s UTC date, which a Live capture records,
/// whatever curves it fits: a tick reads none of another date.
fn is_of_date(capture: &SharedCalibration, as_of: UtcTimestamp) -> bool {
    capture.recorded_at.datetime().date_naive() == as_of.datetime().date_naive()
}

/// The curves of other groups `capture` was fitted on.
fn upstream_ids(capture: &SharedCalibration) -> impl Iterator<Item = &CurveId> {
    (capture.upstream_curves.iter()).map(|upstream| &upstream.curve_id)
}

/// Add to `records` `root`'s record and those of every curve it depends on, each found by
/// `find`, where every one is found; otherwise add none.
pub(super) fn add_with_dependencies<'a>(
    records: &mut Vec<SnapshotCurveRecipe>,
    root: &CurveId,
    find: impl Fn(&CurveId) -> Option<&'a SnapshotCurveRecipe>,
) {
    let by_id = |id: &str| find(&CurveId::new(id).ok()?);
    let Some(found) = find(root).and_then(|record| record.self_and_dependencies(by_id)) else {
        return;
    };
    extend_missing_records(records, found);
}
