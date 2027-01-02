//! An override tried on the curves a Live runtime builds, before anyone sets it: the groups it
//! moves, built with it on the values their last builds read. The runtime reads nothing a trial
//! builds, and no result is priced on it.
#![forbid(unsafe_code)]
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeMap;
use std::sync::Arc;

use convex_core::contracts::{CurveId, ReferenceDataId, UtcTimestamp, Version};
use convex_ports::fixing::FixingRepository;
use convex_ports::linked_curve_groups::dependency_ordered_groups;
use convex_ports::market_data_set::OverrideVersion;
use convex_ports::market_override::{MarketOverride, OverrideTarget};
use convex_ports::reference_master::MasterKey;
use convex_ports::reference_repository::{ReferenceError, ReferenceRepository};
use serde::Serialize;

use super::curve_builds::{Built, CurveBuilds};
use super::live_curve_groups::LiveCurveGroup;
use crate::market_data_sets::{overrides_in_force, LinkedGroup, SetCurves, SetCurvesError};

/// The curve groups one override moves, built with it.
#[derive(Debug)]
pub struct OverrideTrial {
    /// The groups, each after those it depends on.
    group_ids: Vec<ReferenceDataId>,
    /// The builds the runtime's current results read.
    before: Arc<CurveBuilds>,
    /// The same, with the groups built on the override.
    after: Arc<CurveBuilds>,
    /// The instant both are shown at.
    known_at: UtcTimestamp,
}

/// One curve group an override moves, without it and with it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CurveGroupTrial {
    /// As its last build left it.
    pub before: LiveCurveGroup,
    /// Built on the same values with the override.
    pub after: LiveCurveGroup,
}

/// A curve group its last build gave curves, and an override would leave without any.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, thiserror::Error)]
#[error("with this override curve group {curve_group_id} is not built: {reason}")]
pub struct BrokenCurveGroup {
    /// The group.
    pub curve_group_id: ReferenceDataId,
    /// Its curves.
    pub curve_ids: Vec<CurveId>,
    /// Why, naming the instrument its fit stopped at where one did.
    pub reason: String,
}

impl OverrideTrial {
    /// The group the override breaks: the first, by what each depends on, that its last build gave
    /// curves and the trial did not. None where a group had none already, so a broken curve can
    /// be repaired one value at a time.
    pub fn broken_group(&self) -> Option<BrokenCurveGroup> {
        self.group_ids.iter().find_map(|group_id| {
            self.before.groups.get(group_id)?.built()?.curves()?;
            let after = self.after.groups.get(group_id)?.built()?;
            let reason = after.outcome.as_ref().err()?;
            let curves = &after.inputs.as_ref()?.set_curves;
            Some(BrokenCurveGroup {
                curve_group_id: group_id.clone(),
                curve_ids: curves.group_curve_ids(group_id).to_vec(),
                reason: reason.clone(),
            })
        })
    }

    /// Each group it moves, without it and with it; none where no curve the runtime built takes
    /// it. Sampling the curves is blocking work.
    pub fn groups(&self) -> Vec<CurveGroupTrial> {
        let shown = self.group_ids.iter().filter_map(|group_id| {
            Some(CurveGroupTrial {
                before: self.before.live_curve_group(group_id, self.known_at)?,
                after: self.after.live_curve_group(group_id, self.known_at)?,
            })
        });
        shown.collect()
    }
}

impl CurveBuilds {
    /// `change`, an override no one has set, tried at `known_at` on these builds with the other
    /// overrides of its set then in force. Each group it moves is built on the values its own
    /// last build read, and on the groups beneath it as the trial leaves them.
    pub(crate) async fn trial(
        self: Arc<Self>,
        change: MarketOverride,
        known_at: UtcTimestamp,
        reference: &dyn ReferenceRepository,
        fixings: Option<&dyn FixingRepository>,
    ) -> Result<OverrideTrial, SetCurvesError> {
        let mut trial = OverrideTrial {
            group_ids: self.moved_by(&change),
            after: Arc::clone(&self),
            before: self,
            known_at,
        };
        if trial.group_ids.is_empty() {
            return Ok(trial);
        }
        let key = MasterKey::MarketOverride(change.override_key());
        let current = reference.get_master(&key).await?;
        let version = Version::new(current.map_or(1, |record| record.version.get() + 1))
            .map_err(|_| ReferenceError::Unavailable)?;
        let in_force = overrides_in_force(reference, &change.set_id, known_at).await?;
        let tried = OverrideVersion {
            version,
            definition: change,
        };
        // No curve reads a bond's level.
        let is_read = |held: &OverrideVersion| {
            !matches!(held.definition.target, OverrideTarget::BondLevel { .. })
        };
        let overrides: BTreeMap<_, _> = (in_force.into_iter().filter(is_read))
            .chain([tried])
            .map(|held| (held.definition.target.clone(), held))
            .collect();
        for group_id in &trial.group_ids {
            let Some(curves) = trial.after.rebuild_of(group_id, overrides.clone()) else {
                continue;
            };
            let curves = Arc::new(curves);
            for build in curves.build_each(fixings).await? {
                let built = Built::of(build.outcome, build.pillars, &curves);
                Arc::make_mut(&mut trial.after).replace(build.group_id, built);
            }
        }
        Ok(trial)
    }

    /// The groups `change` moves, each after those it depends on: those with a curve that takes
    /// it, and every group that depends on one. None of a set the runtime does not read.
    fn moved_by(&self, change: &MarketOverride) -> Vec<ReferenceDataId> {
        let mut moved: Vec<ReferenceDataId> = Vec::new();
        if self.set_id.as_ref() != Some(&change.set_id) {
            return moved;
        }
        for group_id in self.groups.keys().flat_map(|id| self.with_those_linked(id)) {
            let is_moved = self.last_linked(group_id).is_some_and(|linked| {
                let mut beneath = linked.group.depends_on().iter();
                linked.group.takes(change) || beneath.any(|id| moved.contains(id))
            });
            if is_moved && !moved.contains(group_id) {
                moved.push(group_id.clone());
            }
        }
        moved
    }

    /// `group_id` to build again with `overrides`, on the values its last build read and the
    /// groups beneath it as last built; none where it was not built from any.
    fn rebuild_of(
        &self,
        group_id: &ReferenceDataId,
        overrides: BTreeMap<OverrideTarget, OverrideVersion>,
    ) -> Option<SetCurves> {
        let linked = self.with_those_linked(group_id).into_iter();
        let groups = linked.filter_map(|id| {
            let linked = self.last_linked(id)?;
            let kept = match id == group_id {
                true => None,
                // One whose last build failed is no group to build on.
                false => Some(self.groups.get(id)?.built()?.curves()?.as_ref().clone()),
            };
            Some(LinkedGroup {
                group: Arc::clone(&linked.group),
                references: Arc::clone(&linked.references),
                kept,
            })
        });
        let read = &self.groups.get(group_id)?.built()?.inputs.as_ref()?;
        Some(read.set_curves.with_overrides(groups.collect(), overrides))
    }

    /// `group_id` and every group beneath it, each after those it depends on; none where one of
    /// them has no last build that read values.
    fn with_those_linked<'a>(&'a self, group_id: &'a ReferenceDataId) -> Vec<&'a ReferenceDataId> {
        let depends_on =
            |id: &ReferenceDataId| self.last_linked(id).map(|linked| linked.group.depends_on());
        dependency_ordered_groups(group_id, depends_on).unwrap_or_default()
    }

    /// `group_id` as its last build read it; none where it has none that read values.
    fn last_linked(&self, group_id: &ReferenceDataId) -> Option<&LinkedGroup> {
        let inputs = self.groups.get(group_id)?.built()?.inputs.as_ref()?;
        inputs.set_curves.linked_group(group_id)
    }
}
