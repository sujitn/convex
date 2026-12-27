//! Curve groups built on other groups' curves: the order they are built in, and the rules
//! between them, checked when a group is committed and again when its set is read to build it,
//! since a group or curve beneath it may have changed since.
#![forbid(unsafe_code)]
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::{BTreeMap, BTreeSet};

use convex_core::contracts::{CurveId, ReferenceDataId};

use crate::curve_definition::{
    CurveDefinition, CurveForm, CurveGroupDefinition, MAX_GROUP_CURVES, MAX_GROUP_NODES,
};
use crate::reference_repository::ReferenceError;

/// A curve group with its curves' definitions.
#[derive(Debug, Clone)]
pub struct DefinedCurveGroup<'a> {
    /// The group.
    pub group: &'a CurveGroupDefinition,
    /// Each of its curves.
    pub curves: Vec<&'a CurveDefinition>,
}

/// Why a curve group cannot be built on the groups it depends on.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LinkedGroupError {
    /// A group depended on is not defined.
    #[error("curve group {0} is not defined, and a group depends on it")]
    Undefined(ReferenceDataId),
    /// A group's dependencies lead back to it.
    #[error("curve group {0}'s dependencies lead back to it")]
    Cycle(ReferenceDataId),
    /// A curve reads one that neither its group nor a group its group names defines.
    #[error("curve {curve_id} reads {upstream_id}, which neither its group nor a group its group depends on defines")]
    CurveNotNamed {
        /// The curve.
        curve_id: CurveId,
        /// The curve it reads.
        upstream_id: CurveId,
    },
    /// A native curve reads one that exists only in another group's capture.
    #[error("native curve {curve_id} reads {upstream_id}, which only a calibration capture of another group holds")]
    NativeOverCaptured {
        /// The native curve.
        curve_id: CurveId,
        /// The captured curve.
        upstream_id: CurveId,
    },
    /// A group is depended on and none of its curves is read.
    #[error("curve group {0} is depended on, and none of its curves is read")]
    NotRead(ReferenceDataId),
    /// Two of the linked groups define one curve.
    #[error("two linked curve groups define curve {0}")]
    DefinedTwice(CurveId),
    /// The linked groups hold more than one snapshot can.
    #[error(
        "a curve group and those beneath it hold at most {MAX_GROUP_CURVES} curves and {MAX_GROUP_NODES} nodes"
    )]
    TooLarge,
    /// A group beneath breaks one of these rules.
    #[error("it depends on curve group {group_id}: {reason}")]
    Beneath {
        /// The group beneath.
        group_id: ReferenceDataId,
        /// The rule it breaks.
        reason: Box<LinkedGroupError>,
    },
}

impl From<LinkedGroupError> for ReferenceError {
    fn from(error: LinkedGroupError) -> Self {
        Self::InvalidInput(match error {
            LinkedGroupError::Undefined(_) => "a curve group depends on defined groups",
            LinkedGroupError::Cycle(_) => "a curve group's dependencies never lead back to it",
            LinkedGroupError::CurveNotNamed { .. } => {
                "a group's curves depend only on its members and the curves of groups it names"
            }
            LinkedGroupError::NativeOverCaptured { .. } => {
                "a native curve depends on no curve another group's calibration capture holds"
            }
            LinkedGroupError::NotRead(_) => {
                "a curve group depends only on groups whose curves its own read"
            }
            LinkedGroupError::DefinedTwice(_) => "linked curve groups define each curve once",
            LinkedGroupError::TooLarge => {
                "a curve group and those beneath it hold at most 64 curves and 4,096 nodes"
            }
            LinkedGroupError::Beneath { .. } => {
                "a curve group depends only on groups that can themselves be built"
            }
        })
    }
}

/// `group_id` and every group beneath it, each after the groups it depends on, so `group_id`
/// is last. `depends_on` gives the groups one depends on, `None` where it is not defined.
pub fn dependency_ordered_groups<'a>(
    group_id: &'a ReferenceDataId,
    depends_on: impl Fn(&ReferenceDataId) -> Option<&'a [ReferenceDataId]>,
) -> Result<Vec<&'a ReferenceDataId>, LinkedGroupError> {
    let read = |id: &ReferenceDataId| {
        depends_on(id).ok_or_else(|| LinkedGroupError::Undefined(id.clone()))
    };
    let mut ordered = Vec::new();
    // The path from `group_id` to the group being placed, each with those it still waits for.
    let mut path = vec![(group_id, read(group_id)?.iter())];
    while let Some((id, waits_for)) = path.last_mut() {
        let id = *id;
        let Some(next) = waits_for.next() else {
            ordered.push(id);
            path.pop();
            continue;
        };
        if ordered.contains(&next) {
            continue;
        }
        if path.iter().any(|(id, _)| *id == next) {
            return Err(LinkedGroupError::Cycle(next.clone()));
        }
        // Each group holds a curve, so as many groups as one may hold curves is the bound.
        if ordered.len() + path.len() >= MAX_GROUP_CURVES {
            return Err(LinkedGroupError::TooLarge);
        }
        path.push((next, read(next)?.iter()));
    }
    Ok(ordered)
}

/// [`dependency_ordered_groups`], where `group_id` and every group beneath it may be built on
/// those beneath:
/// - each of its curves reads its members, and the curves of groups it names itself;
/// - a native curve reads no curve that another group's capture holds, as a stored recipe
///   cannot;
/// - one of its curves reads each group it names;
/// - no two of them define one curve, and together they hold what one snapshot can.
///
/// `defined` gives a group with its curves, `None` where it is not defined.
pub fn order_linked_groups<'a>(
    group_id: &'a ReferenceDataId,
    defined: impl Fn(&ReferenceDataId) -> Option<DefinedCurveGroup<'a>>,
) -> Result<Vec<&'a ReferenceDataId>, LinkedGroupError> {
    let depends_on = |id: &ReferenceDataId| Some(defined(id)?.group.depends_on.as_slice());
    let ordered = dependency_ordered_groups(group_id, depends_on)?;
    for id in &ordered {
        let beneath = dependency_ordered_groups(id, depends_on)?;
        let mut linked: Vec<_> = beneath.into_iter().filter_map(&defined).collect();
        let Some(group) = linked.pop() else { continue };
        check_linked_group(&group, &linked).map_err(|reason| match *id == group_id {
            true => reason,
            false => LinkedGroupError::Beneath {
                group_id: (*id).clone(),
                reason: Box::new(reason),
            },
        })?;
    }
    Ok(ordered)
}

/// Check what `group` reads of the groups `beneath` it, which are every group it depends on,
/// directly or through another, by the rules of [`order_linked_groups`].
fn check_linked_group(
    group: &DefinedCurveGroup<'_>,
    beneath: &[DefinedCurveGroup<'_>],
) -> Result<(), LinkedGroupError> {
    let linked = || beneath.iter().chain([group]);
    let mut defined = BTreeSet::new();
    let mut nodes = 0;
    for curve in linked().flat_map(|linked| &linked.curves) {
        if !defined.insert(&curve.curve_id) {
            return Err(LinkedGroupError::DefinedTwice(curve.curve_id.clone()));
        }
        nodes += curve.recipe_node_count();
    }
    if defined.len() > MAX_GROUP_CURVES || nodes > MAX_GROUP_NODES {
        return Err(LinkedGroupError::TooLarge);
    }
    let own: BTreeSet<&CurveId> = group.curves.iter().map(|curve| &curve.curve_id).collect();
    let mut readable = BTreeMap::new();
    let mut captured = BTreeSet::new();
    for id in &group.group.depends_on {
        let named = beneath.iter().find(|beneath| beneath.group.group_id == *id);
        let named = named.ok_or_else(|| LinkedGroupError::Undefined(id.clone()))?;
        readable.extend(named.curves.iter().map(|curve| (&curve.curve_id, id)));
        captured.extend(captured_curves(named.curves.iter().copied()));
    }
    let mut read = BTreeSet::new();
    for curve in &group.curves {
        for upstream_id in curve.depends_on.iter().filter(|id| !own.contains(id)) {
            let named = readable.get(upstream_id);
            read.insert(*named.ok_or_else(|| LinkedGroupError::CurveNotNamed {
                curve_id: curve.curve_id.clone(),
                upstream_id: upstream_id.clone(),
            })?);
            if curve.form != CurveForm::Calibrated && captured.contains(upstream_id) {
                return Err(LinkedGroupError::NativeOverCaptured {
                    curve_id: curve.curve_id.clone(),
                    upstream_id: upstream_id.clone(),
                });
            }
        }
    }
    match (group.group.depends_on.iter()).find(|id| !read.contains(id)) {
        Some(id) => Err(LinkedGroupError::NotRead(id.clone())),
        None => Ok(()),
    }
}

/// Which of one group's `curves` its calibration capture holds: the calibrated ones, and
/// every curve of the group connected to one by dependencies, since a stored recipe cannot
/// read a captured curve.
pub fn captured_curves<'d>(
    curves: impl Iterator<Item = &'d CurveDefinition> + Clone,
) -> BTreeSet<&'d CurveId> {
    let own: BTreeSet<&CurveId> = curves.clone().map(|curve| &curve.curve_id).collect();
    let mut captured: BTreeSet<&CurveId> = curves
        .clone()
        .filter(|curve| curve.form == CurveForm::Calibrated)
        .map(|curve| &curve.curve_id)
        .collect();
    loop {
        let found = captured.len();
        for curve in curves.clone() {
            let members = || curve.depends_on.iter().filter(|id| own.contains(id));
            if captured.contains(&curve.curve_id) || members().any(|id| captured.contains(id)) {
                captured.insert(&curve.curve_id);
                captured.extend(members());
            }
        }
        if captured.len() == found {
            return captured;
        }
    }
}
