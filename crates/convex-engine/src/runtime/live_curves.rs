//! The curves a Live runtime builds from the observations of the market data set it reads.
//!
//! Each curve group the set selects is built from the values its fallback chain reads, each
//! aged by the market data rule in force for it, with the set's overrides of observations,
//! nodes and curves applied. A group is built again on its rebuild trigger, at the start of
//! each UTC date, and whenever what it is built from changes: the set, the group and its
//! definitions, the rules or the overrides. A group whose build fails has no curves until it
//! builds again, so only the bonds priced on them fail. The curves are held in memory and
//! never stored; a restart builds them again. A calibrated group is not built yet.
#![forbid(unsafe_code)]
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use chrono::{DateTime, Days, NaiveTime, TimeDelta, Utc};
use convex_core::contracts::{CurveId, ReferenceDataId, UtcTimestamp, Version};
use convex_core::Date;
use convex_ports::config::UpdateFrequency;
use convex_ports::market_data_keys::MarketDataKey;
use convex_ports::market_data_rules::{ObservationNotice, ObservationSource};
use convex_ports::market_data_set::{MarketDataSetId, OverrideVersion};
use convex_ports::market_override::OverrideTarget;
use convex_ports::reference_master::{MasterDefinition, MasterKey, ReferenceLookup};
use convex_ports::reference_repository::{ReferenceError, ReferenceRepository};
use convex_ports::snapshot::SnapshotCurveRecipe;
use convex_ports::storage::CurveStore;
use convex_ports::TraitError;
use tokio::sync::broadcast::error::{RecvError, TryRecvError};
use tokio::sync::broadcast::Receiver;

use super::{RuntimeError, IO_BUDGET};
use crate::curve_instances::{ObservationOrigin, ResolvedObservations};
use crate::market_data_sets::{
    defined_curves_stamp, overrides_in_force, ChainSelection, PinnedReferences,
};
use crate::ReferenceCommitNotice;

/// How long a read of what the groups are built from is trusted: a record that comes into or
/// out of force with no commit is seen within this time.
const SELECTION_REFRESH: TimeDelta = TimeDelta::seconds(60);
/// How long a read that failed waits before it is tried again.
const RETRY: TimeDelta = TimeDelta::seconds(1);

/// What the set's groups are built from at one instant.
#[derive(PartialEq)]
struct Selection {
    chains: ChainSelection,
    /// What each group's observables pin, by group.
    references: BTreeMap<ReferenceDataId, PinnedReferences>,
    /// The set's overrides of the observables and curves its groups in force read, by target.
    overrides: BTreeMap<OverrideTarget, OverrideVersion>,
}

impl Selection {
    /// What `set_id` selects at `at`; none where the set is not in force.
    async fn read(
        reference: &dyn ReferenceRepository,
        set_id: &MarketDataSetId,
        at: UtcTimestamp,
    ) -> Result<Option<Self>, ReferenceError> {
        let lookup = ReferenceLookup {
            as_of: at,
            known_at: at,
        };
        let key = MasterKey::MarketDataSet(set_id.clone());
        let Some(MasterDefinition::MarketDataSet(set)) = reference
            .get_master_at(&key, lookup)
            .await?
            .map(|record| record.definition)
        else {
            return Ok(None);
        };
        let chains = ChainSelection::read(reference, &set, at).await?;
        let mut references = BTreeMap::new();
        for (group_id, group) in &chains.groups {
            references.insert(group_id.clone(), group.references(reference).await?);
        }
        let overrides = overrides_in_force(reference, set_id, at)
            .await?
            .into_iter()
            .filter(|held| chains.is_moved_by(&held.definition.target))
            .map(|held| (held.definition.target.clone(), held))
            .collect();
        Ok(Some(Self {
            chains,
            references,
            overrides,
        }))
    }

    /// The first instant after `at` that an override comes into or out of force.
    fn next_override_change(&self, at: UtcTimestamp) -> Option<UtcTimestamp> {
        self.overrides
            .values()
            .flat_map(|held| {
                [
                    Some(held.definition.effective.from),
                    held.definition.effective.until,
                ]
            })
            .flatten()
            .filter(|time| *time > at)
            .min()
    }
}

/// One group's last build.
struct Built {
    /// The instant its values were read at.
    at: UtcTimestamp,
    /// Its curves; none where the build failed.
    curves: Option<Vec<SnapshotCurveRecipe>>,
}

/// One group the set selects.
struct Group {
    rebuild: UpdateFrequency,
    curves: BTreeSet<CurveId>,
    keys: BTreeSet<MarketDataKey>,
    built: Option<Built>,
    /// When it is built next; never, where only a change can ask for it.
    due: Option<UtcTimestamp>,
}

impl Group {
    /// A value it reads changed at `now`: an input-driven trigger asks for a build.
    fn input_changed(&mut self, now: UtcTimestamp) {
        let at = match (&self.rebuild, &self.built) {
            (UpdateFrequency::Immediate {}, _) | (UpdateFrequency::Throttled { .. }, None) => now,
            (UpdateFrequency::Throttled { interval_ms }, Some(built)) => {
                now.max(after(built.at, millis(*interval_ms)))
            }
            _ => return,
        };
        self.due = Some(self.due.map_or(at, |due| due.min(at)));
    }

    /// When it is built next after a build at `at` whose values go stale at `stale_at`: at
    /// the next UTC date, on its trigger's schedule, and, for an input-driven trigger, when a
    /// value it read goes stale.
    fn next_build(&self, at: UtcTimestamp, stale_at: Option<UtcTimestamp>) -> Option<UtcTimestamp> {
        let scheduled = match &self.rebuild {
            UpdateFrequency::Immediate {} => stale_at,
            UpdateFrequency::Throttled { interval_ms } => {
                stale_at.map(|stale_at| stale_at.max(after(at, millis(*interval_ms))))
            }
            UpdateFrequency::Interval { interval_ms } => Some(after(at, millis(*interval_ms))),
            UpdateFrequency::EndOfDay { utc_seconds } => next_time_of_day(at, *utc_seconds),
            UpdateFrequency::Scheduled { cron } => cron
                .after(&at.datetime())
                .next()
                .and_then(|time| UtcTimestamp::from_datetime(time).ok()),
            UpdateFrequency::OnDemand {} => None,
        };
        [next_date(at), scheduled].into_iter().flatten().min()
    }

    fn is_due(&self, now: UtcTimestamp) -> bool {
        self.due.is_some_and(|due| due <= now)
    }
}

/// The curves the Live runtime builds from the set it reads.
pub(super) struct LiveCurves {
    reference: Arc<dyn ReferenceRepository>,
    /// Where every curve no group builds is read.
    store: Arc<dyn CurveStore>,
    set_id: MarketDataSetId,
    /// The date the runtime's bonds settle on. A curve starts on the date it is read, or on
    /// this date where that is earlier: a runtime that runs past its settlement date still
    /// discounts from it.
    settlement_date: Date,
    observations: Arc<dyn ObservationSource>,
    selection: Option<Selection>,
    /// When the selection is read again: at once where none is set.
    reread_at: Option<UtcTimestamp>,
    groups: BTreeMap<ReferenceDataId, Group>,
    /// The curves of each group the set selects that left force: none is read until the
    /// group is in force and built again, even where a group in force builds it too.
    out_of_force: BTreeMap<ReferenceDataId, BTreeSet<CurveId>>,
    /// The version of the last build's curves.
    version: u64,
}

impl LiveCurves {
    pub(super) fn new(
        reference: Arc<dyn ReferenceRepository>,
        store: Arc<dyn CurveStore>,
        set_id: MarketDataSetId,
        settlement_date: Date,
        observations: Arc<dyn ObservationSource>,
    ) -> Self {
        Self {
            reference,
            store,
            set_id,
            settlement_date,
            observations,
            selection: None,
            reread_at: None,
            groups: BTreeMap::new(),
            out_of_force: BTreeMap::new(),
            version: 0,
        }
    }

    /// What the curves follow: changed observations, and `commits`, the reference commits.
    pub(super) fn signals(&self, commits: Receiver<ReferenceCommitNotice>) -> CurveSignals {
        CurveSignals {
            observations: Some(self.observations.subscribe()),
            commits: Some(commits),
        }
    }

    /// The next instant a read or a build is due, at `now` or later.
    pub(super) fn next_due(&self, now: UtcTimestamp) -> UtcTimestamp {
        let reread = self.reread_at.unwrap_or(now);
        self.groups
            .values()
            .filter_map(|group| group.due)
            .fold(reread, UtcTimestamp::min)
            .max(now)
    }

    /// Take `signal`, received at `now`, into account.
    pub(super) fn note(&mut self, signal: CurveSignal, now: UtcTimestamp) {
        match signal {
            CurveSignal::Observations(keys) => {
                for group in self.groups.values_mut() {
                    if keys.iter().any(|key| group.keys.contains(key)) {
                        group.input_changed(now);
                    }
                }
            }
            CurveSignal::ObservationsLagged => {
                for group in self.groups.values_mut() {
                    group.input_changed(now);
                }
            }
            CurveSignal::Committed(keys) => {
                if keys.iter().any(|key| self.builds_from(key)) {
                    self.reread_at = None;
                }
            }
            CurveSignal::CommitsLagged => self.reread_at = None,
        }
    }

    /// Whether the groups may be built from a record under `key`. A group not in force may
    /// come into force with any curve or observable.
    fn builds_from(&self, key: &MasterKey) -> bool {
        if let MasterKey::MarketDataSet(set_id) = key {
            return *set_id == self.set_id;
        }
        let Some(selection) = &self.selection else {
            return false;
        };
        let chains = &selection.chains;
        let is_group_out = !chains.groups_not_in_force.is_empty();
        match key {
            MasterKey::MarketOverride(held) => {
                held.set_id == self.set_id && chains.is_moved_by(&held.target)
            }
            MasterKey::CurveGroup(group_id) => {
                chains.groups.contains_key(group_id)
                    || chains.groups_not_in_force.contains(group_id)
            }
            MasterKey::CurveDefinition(curve_id) => is_group_out || chains.builds(curve_id),
            MasterKey::Observable(key) => is_group_out || chains.reads(key),
            MasterKey::MarketDataRule(selector) => chains.is_aged_by(selector),
            _ => false,
        }
    }

    /// Read again what is due at `now`, and build each group due. The instant to value again
    /// at: the instant the values were read at where a group was built, as no curve built is
    /// recorded after it; else `now` where the selection changed; else none.
    pub(super) async fn build_due(
        &mut self,
        now: UtcTimestamp,
    ) -> Result<Option<UtcTimestamp>, RuntimeError> {
        let reselected_at = match self.reread_at {
            Some(at) if at > now => None,
            _ => self.reread(now).await.then_some(now),
        };
        let Some(selection) = self.selection.as_ref() else {
            return Ok(reselected_at);
        };
        if !self.groups.values().any(|group| group.is_due(now)) {
            return Ok(reselected_at);
        }
        let read = match self
            .observations
            .read_chains(&selection.chains.chains, &selection.chains.rules)
        {
            Ok(read) => read,
            Err(error) => {
                tracing::warn!("Live curves could not read observations: {error}");
                for group in self.groups.values_mut().filter(|group| group.is_due(now)) {
                    group.due = Some(after(now, RETRY));
                }
                return Ok(reselected_at);
            }
        };
        let read_at = read.read_at;
        let read_at_ms = u64::try_from(read_at.datetime().timestamp_millis())
            .map_err(|_| RuntimeError::Configuration("observations read before 1970"))?;
        self.version = self
            .version
            .checked_add(1)
            .ok_or(RuntimeError::CapacityExceeded)?
            .max(read_at_ms);
        let version = Version::new(self.version).map_err(|_| RuntimeError::CapacityExceeded)?;
        let label = format!("{}/live/{}", self.set_id, version.get());
        let stamp = defined_curves_stamp(&self.set_id, label, version, read_at)
            .ok_or(RuntimeError::Configuration("a set ID is a source token"))?;
        let reference_date = Date::from(read_at.datetime().date_naive()).min(self.settlement_date);
        let values = ResolvedObservations {
            origin: ObservationOrigin::LiveSnapshot,
            values: read.observations,
        };
        for (group_id, group) in self.groups.iter_mut() {
            if !group.is_due(now) {
                continue;
            }
            // The groups are read with the selection, so each is selected; one that were not
            // would never be due again rather than be read again at once.
            let (Some(in_force), Some(references)) = (
                selection.chains.groups.get(group_id),
                selection.references.get(group_id),
            ) else {
                group.due = None;
                continue;
            };
            let curves = if in_force.is_calibrated() {
                Err("a calibrated group is not built in Live yet".to_owned())
            } else {
                in_force
                    .build(
                        references,
                        &values,
                        &selection.overrides,
                        reference_date,
                        read_at,
                        &stamp,
                    )
                    .map(|instances| instances.recipes)
                    .map_err(|error| error.to_string())
            };
            let curves = curves
                .inspect_err(|reason| {
                    tracing::warn!("Live curve group {group_id} was not built: {reason}");
                })
                .ok();
            let stale_at = first_stale_after(&group.keys, &read.stale_at, read_at);
            group.due = group.next_build(read_at, stale_at);
            group.built = Some(Built {
                at: read_at,
                curves,
            });
        }
        Ok(Some(read_at))
    }

    /// Read the selection at `now`. Where it changed, every group is built again. Whether it
    /// changed: a failed read is no change.
    async fn reread(&mut self, now: UtcTimestamp) -> bool {
        let read = Selection::read(self.reference.as_ref(), &self.set_id, now);
        let read = match tokio::time::timeout(IO_BUDGET, read).await {
            Ok(read) => read.map_err(|error| error.to_string()),
            Err(_) => Err("the read ran out of time".to_owned()),
        };
        let selection = match read {
            Ok(selection) => selection,
            Err(reason) => {
                tracing::warn!("Live curves could not read the market data set: {reason}");
                self.reread_at = Some(after(now, RETRY));
                return false;
            }
        };
        let refresh = after(now, SELECTION_REFRESH);
        self.reread_at = Some(
            selection
                .as_ref()
                .and_then(|selection| selection.next_override_change(now))
                .map_or(refresh, |change| change.min(refresh)),
        );
        if selection == self.selection {
            return false;
        }
        let mut groups = BTreeMap::new();
        for (group_id, in_force) in selection.iter().flat_map(|s| &s.chains.groups) {
            let built = self.groups.remove(group_id).and_then(|group| group.built);
            let group = Group {
                rebuild: in_force.rebuild().clone(),
                curves: in_force.curve_ids().iter().cloned().collect(),
                keys: in_force.observed_keys().cloned().collect(),
                built,
                due: Some(now),
            };
            groups.insert(group_id.clone(), group);
        }
        // A group the set still selects that leaves force cannot be built.
        let mut out_of_force = BTreeMap::new();
        for group_id in selection.iter().flat_map(|s| &s.chains.groups_not_in_force) {
            let curves = match self.groups.remove(group_id) {
                Some(group) => {
                    tracing::warn!("Live curve group {group_id} is not in force");
                    Some(group.curves)
                }
                None => self.out_of_force.remove(group_id),
            };
            if let Some(curves) = curves {
                out_of_force.insert(group_id.clone(), curves);
            }
        }
        self.groups = groups;
        self.out_of_force = out_of_force;
        self.selection = selection;
        true
    }

    /// Where a tick reads `curve_id` from.
    fn source(&self, curve_id: &CurveId) -> CurveSource<'_> {
        if self
            .out_of_force
            .values()
            .any(|curves| curves.contains(curve_id))
        {
            return CurveSource::Missing;
        }
        let mut holders = self
            .groups
            .values()
            .filter(|group| group.curves.contains(curve_id));
        match (holders.next(), holders.next()) {
            (None, _) => CurveSource::Stored,
            (Some(group), None) => match group.built.as_ref().map(|built| &built.curves) {
                // Until its first build, a group's curves are read as stored.
                None => CurveSource::Stored,
                Some(Some(curves)) => CurveSource::Built(curves),
                Some(None) => CurveSource::Missing,
            },
            (Some(_), Some(_)) => CurveSource::Missing,
        }
    }

    /// The curve records a tick reads for `required` at `known_at`: each built curve with
    /// the curves it depends on, and from the store each curve no group builds, with the
    /// curves it depends on. A curve is read only where each curve it depends on is read
    /// from the same place, so a snapshot never holds one curve twice.
    pub(super) async fn read(
        &self,
        required: &[CurveId],
        known_at: UtcTimestamp,
    ) -> Result<Vec<SnapshotCurveRecipe>, TraitError> {
        let mut records: Vec<SnapshotCurveRecipe> = Vec::new();
        let mut stored = Vec::new();
        for id in required {
            match self.source(id) {
                CurveSource::Stored => stored.push(id.clone()),
                CurveSource::Missing => {}
                CurveSource::Built(_) => {
                    add_with_dependencies(&mut records, id, |id| match self.source(id) {
                        CurveSource::Built(curves) => {
                            curves.iter().find(|record| record.curve_id == *id)
                        }
                        CurveSource::Stored | CurveSource::Missing => None,
                    });
                }
            }
        }
        if stored.is_empty() {
            return Ok(records);
        }
        let read =
            crate::curve_resolution::live_curve_records(self.store.as_ref(), &stored, known_at)
                .await?;
        for id in &stored {
            add_with_dependencies(&mut records, id, |id| match self.source(id) {
                CurveSource::Stored => read.iter().find(|record| record.curve_id == *id),
                CurveSource::Built(_) | CurveSource::Missing => None,
            });
        }
        Ok(records)
    }
}

/// Add to `records` `root`'s record and those of every curve it depends on, each found by
/// `find`, where every one is found; otherwise add none.
fn add_with_dependencies<'a>(
    records: &mut Vec<SnapshotCurveRecipe>,
    root: &CurveId,
    find: impl Fn(&CurveId) -> Option<&'a SnapshotCurveRecipe>,
) {
    let mut found: Vec<&SnapshotCurveRecipe> = Vec::new();
    let mut pending = vec![root.clone()];
    while let Some(next) = pending.pop() {
        if found.iter().any(|record| record.curve_id == next) {
            continue;
        }
        let Some(record) = find(&next) else {
            return;
        };
        pending.extend(
            crate::curve_resolution::dependencies(record)
                .into_iter()
                .filter_map(|(dependency, _)| CurveId::new(dependency.as_str()).ok()),
        );
        found.push(record);
    }
    for record in found {
        if !records.iter().any(|held| held.curve_id == record.curve_id) {
            records.push(record.clone());
        }
    }
}

/// Where a tick reads one curve from.
enum CurveSource<'a> {
    /// The store: no group defines it, or its one group has not been built yet.
    Stored,
    /// Its group's last build.
    Built(&'a [SnapshotCurveRecipe]),
    /// Nowhere: its group's last build failed, or two groups define it.
    Missing,
}

/// The first instant after `read_at` that one of `keys`' values goes stale, by each key's
/// `stale_at`. A value read stale already asks for nothing more.
fn first_stale_after(
    keys: &BTreeSet<MarketDataKey>,
    stale_at: &BTreeMap<MarketDataKey, UtcTimestamp>,
    read_at: UtcTimestamp,
) -> Option<UtcTimestamp> {
    keys.iter()
        .filter_map(|key| stale_at.get(key).copied())
        .filter(|at| *at > read_at)
        .min()
}

/// Why the Live curves should look again.
pub(super) enum CurveSignal {
    /// Values of these observables changed.
    Observations(ObservationNotice),
    /// Observation changes were missed: any value may have changed.
    ObservationsLagged,
    /// Records under these keys were committed.
    Committed(ReferenceCommitNotice),
    /// Commits were missed: any record may have changed.
    CommitsLagged,
}

/// The notices the Live curves follow: changed observations, and reference commits. With
/// neither, it never gives a signal.
#[derive(Default)]
pub(super) struct CurveSignals {
    observations: Option<Receiver<ObservationNotice>>,
    commits: Option<Receiver<ReferenceCommitNotice>>,
}

impl CurveSignals {
    /// The next signal; never, once both senders are gone.
    pub(super) async fn next(&mut self) -> CurveSignal {
        loop {
            tokio::select! {
                notice = recv(&mut self.observations) => match notice {
                    Ok(keys) => return CurveSignal::Observations(keys),
                    Err(RecvError::Lagged(_)) => return CurveSignal::ObservationsLagged,
                    Err(RecvError::Closed) => self.observations = None,
                },
                commit = recv(&mut self.commits) => match commit {
                    Ok(keys) => return CurveSignal::Committed(keys),
                    Err(RecvError::Lagged(_)) => return CurveSignal::CommitsLagged,
                    Err(RecvError::Closed) => self.commits = None,
                },
            }
        }
    }

    /// A signal already queued, without waiting. Commits come first: they are few, and one
    /// can retire a group whose curves a quote would otherwise still price on.
    pub(super) fn queued(&mut self) -> Option<CurveSignal> {
        if let Some(commits) = &mut self.commits {
            match commits.try_recv() {
                Ok(keys) => return Some(CurveSignal::Committed(keys)),
                Err(TryRecvError::Lagged(_)) => return Some(CurveSignal::CommitsLagged),
                Err(TryRecvError::Closed) => self.commits = None,
                Err(TryRecvError::Empty) => {}
            }
        }
        if let Some(observations) = &mut self.observations {
            match observations.try_recv() {
                Ok(keys) => return Some(CurveSignal::Observations(keys)),
                Err(TryRecvError::Lagged(_)) => return Some(CurveSignal::ObservationsLagged),
                Err(TryRecvError::Closed) => self.observations = None,
                Err(TryRecvError::Empty) => {}
            }
        }
        None
    }
}

/// The next message on `receiver`; never, once it is gone.
async fn recv<T: Clone>(receiver: &mut Option<Receiver<T>>) -> Result<T, RecvError> {
    match receiver {
        Some(receiver) => receiver.recv().await,
        None => std::future::pending().await,
    }
}

fn millis(ms: u64) -> TimeDelta {
    TimeDelta::milliseconds(i64::try_from(ms).unwrap_or(i64::MAX))
}

/// `time` plus `delta`, or `time` where that is past the last representable instant.
fn after(time: UtcTimestamp, delta: TimeDelta) -> UtcTimestamp {
    time.datetime()
        .checked_add_signed(delta)
        .and_then(|later| UtcTimestamp::from_datetime(later).ok())
        .unwrap_or(time)
}

/// The start of the UTC date after `time`'s.
fn next_date(time: UtcTimestamp) -> Option<UtcTimestamp> {
    let date = time
        .datetime()
        .date_naive()
        .checked_add_days(Days::new(1))?;
    UtcTimestamp::from_datetime(date.and_time(NaiveTime::MIN).and_utc()).ok()
}

/// The first instant after `time` at `utc_seconds` past a UTC midnight.
fn next_time_of_day(time: UtcTimestamp, utc_seconds: u32) -> Option<UtcTimestamp> {
    let of_day = NaiveTime::from_num_seconds_from_midnight_opt(utc_seconds, 0)?;
    let today: DateTime<Utc> = time.datetime().date_naive().and_time(of_day).and_utc();
    let next = if today > time.datetime() {
        today
    } else {
        today.checked_add_days(Days::new(1))?
    };
    UtcTimestamp::from_datetime(next).ok()
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use convex_core::contracts::{DataQuality, ModelId, SourceId};
    use convex_ports::market_data_rules::{ChainValues, RulesInForce};

    fn time(text: &str) -> UtcTimestamp {
        UtcTimestamp::parse(text).unwrap()
    }

    fn group(rebuild: UpdateFrequency, curves: &[&str]) -> Group {
        Group {
            rebuild,
            curves: curves.iter().map(|id| CurveId::new(*id).unwrap()).collect(),
            keys: BTreeSet::new(),
            built: None,
            due: None,
        }
    }

    fn built(curves: Option<Vec<SnapshotCurveRecipe>>) -> Built {
        Built {
            at: time("2026-12-07T10:00:00Z"),
            curves,
        }
    }

    /// The instant `rebuild` builds again after a build at 10:00 that goes stale at
    /// `stale_at`, when one is named.
    fn next(rebuild: UpdateFrequency, stale_at: Option<&str>) -> UtcTimestamp {
        group(rebuild, &[])
            .next_build(time("2026-12-07T10:00:00Z"), stale_at.map(time))
            .unwrap()
    }

    #[test]
    fn a_queued_commit_is_taken_ahead_of_observations_queued_before_it() {
        let (observed, observations) = tokio::sync::broadcast::channel(4);
        let (committed, commits) = tokio::sync::broadcast::channel(4);
        let mut signals = CurveSignals {
            observations: Some(observations),
            commits: Some(commits),
        };
        observed.send(Arc::from([])).unwrap();
        committed.send(Arc::from([])).unwrap();
        assert!(matches!(signals.queued(), Some(CurveSignal::Committed(_))));
        assert!(matches!(
            signals.queued(),
            Some(CurveSignal::Observations(_))
        ));
        assert!(signals.queued().is_none());
    }

    #[test]
    fn each_trigger_builds_again_on_its_schedule_and_at_the_next_date() {
        let midnight = time("2026-12-08T00:00:00Z");
        assert_eq!(next(UpdateFrequency::Immediate {}, None), midnight);
        assert_eq!(next(UpdateFrequency::OnDemand {}, None), midnight);
        let quarter_hour = UpdateFrequency::Interval {
            interval_ms: 900_000,
        };
        assert_eq!(next(quarter_hour, None), time("2026-12-07T10:15:00Z"));
        let evening = UpdateFrequency::EndOfDay {
            utc_seconds: 18 * 3600,
        };
        assert_eq!(next(evening, None), time("2026-12-07T18:00:00Z"));
        // A time of day already passed is tomorrow's, after the date's own build.
        let morning = UpdateFrequency::EndOfDay {
            utc_seconds: 8 * 3600,
        };
        assert_eq!(next(morning, None), midnight);
        let half_past = UpdateFrequency::Scheduled {
            cron: Box::new("0 30 * * * *".parse().unwrap()),
        };
        assert_eq!(next(half_past, None), time("2026-12-07T10:30:00Z"));
    }

    #[test]
    fn an_input_driven_trigger_builds_again_when_a_value_it_read_goes_stale() {
        let stale_at = Some("2026-12-07T10:00:30Z");
        assert_eq!(
            next(UpdateFrequency::Immediate {}, stale_at),
            time("2026-12-07T10:00:30Z")
        );
        // A throttled group waits out its interval even so.
        let minute = UpdateFrequency::Throttled {
            interval_ms: 60_000,
        };
        assert_eq!(next(minute, stale_at), time("2026-12-07T10:01:00Z"));
        // A scheduled group keeps to its schedule.
        let hourly = UpdateFrequency::Interval {
            interval_ms: 3_600_000,
        };
        assert_eq!(next(hourly, stale_at), time("2026-12-07T11:00:00Z"));
    }

    #[test]
    fn a_changed_value_asks_only_an_input_driven_trigger_for_a_build() {
        let now = time("2026-12-07T10:00:10Z");
        let mut immediate = group(UpdateFrequency::Immediate {}, &[]);
        immediate.input_changed(now);
        assert_eq!(immediate.due, Some(now));
        let mut throttled = group(
            UpdateFrequency::Throttled {
                interval_ms: 60_000,
            },
            &[],
        );
        throttled.input_changed(now);
        assert_eq!(throttled.due, Some(now), "never built, so built at once");
        throttled.built = Some(built(Some(Vec::new())));
        throttled.due = Some(time("2026-12-08T00:00:00Z"));
        throttled.input_changed(now);
        assert_eq!(throttled.due, Some(time("2026-12-07T10:01:00Z")));
        let mut interval = group(
            UpdateFrequency::Interval {
                interval_ms: 60_000,
            },
            &[],
        );
        interval.input_changed(now);
        assert_eq!(interval.due, None);
    }

    struct NoObservations;

    impl ObservationSource for NoObservations {
        fn read_chains(
            &self,
            _: &BTreeMap<MarketDataKey, convex_ports::market_data_rules::FallbackPolicy>,
            _: &RulesInForce,
        ) -> Result<ChainValues, TraitError> {
            Err(TraitError::SourceNotAvailable("no observations".into()))
        }

        fn subscribe(&self) -> Receiver<ObservationNotice> {
            tokio::sync::broadcast::channel(1).1
        }
    }

    /// A flat curve `curve_id` built on `dependencies`, at version `version`.
    fn record(curve_id: &str, version: u64, dependencies: &[&str]) -> SnapshotCurveRecipe {
        let keys: Vec<_> = dependencies
            .iter()
            .map(|id| serde_json::json!({"id": id, "version": "v1"}))
            .collect();
        let key = serde_json::json!({"id": curve_id, "version": format!("v{version}")});
        let mut recipe = serde_json::json!({
            "key": key, "reference_date": "2026-12-07", "currency": "USD",
            "time_basis": "Act360", "role": {"kind": "Discount", "collateral_currency": "USD"},
            "representation": {"ZeroRates": {"compounding": "Continuous"}},
            "interpolation": "FlatForward", "extrapolation": "FlatForward",
            "dependencies": keys, "calibration": "Direct",
            "source": {"FlatForward": {"nodes": [
                {"pillar": {"Date": "2026-12-07"}, "quote": {"unit": "DecimalRate", "value": 0.04}},
                {"pillar": {"Date": "2036-12-07"}, "quote": {"unit": "DecimalRate", "value": 0.04}},
            ]}},
        });
        if let Some(base) = keys.first() {
            recipe["source"] = serde_json::json!({"DiscountEquivalent": {"base": base}});
        }
        SnapshotCurveRecipe {
            schema_version: 1,
            curve_id: CurveId::new(curve_id).unwrap(),
            version: Version::new(version).unwrap(),
            source_time: time("2026-12-07T10:00:00Z"),
            recorded_at: time("2026-12-07T10:00:00Z"),
            source: SourceId::new("DESK").unwrap(),
            model_id: ModelId::new("curve-definitions-v1").unwrap(),
            input_versions: Vec::new(),
            quality: DataQuality::Valid,
            max_age_ms: 86_400_000,
            recipe,
        }
    }

    /// The curve IDs of `records`, in order.
    fn ids_of(records: &[SnapshotCurveRecipe]) -> Vec<&str> {
        records
            .iter()
            .map(|record| record.curve_id.as_str())
            .collect()
    }

    fn ids(ids: &[&str]) -> Vec<CurveId> {
        ids.iter().map(|id| CurveId::new(*id).unwrap()).collect()
    }

    #[tokio::test]
    async fn a_tick_reads_each_built_curve_with_its_dependencies_and_the_rest_as_stored() {
        let dir = tempfile::tempdir().unwrap();
        let storage = convex_ext_redb::open_redb_storage(dir.path().join("curves.redb")).unwrap();
        let store = storage.storage.curves.clone();
        for record in [record("D.OIS", 1, &[]), record("D.GOV", 1, &[])] {
            store.save_recipe(&record).await.unwrap();
        }
        let known_at = time("2026-12-07T11:00:00Z");
        let mut live = LiveCurves::new(
            Arc::new(convex_ext_file::MemoryReferenceRepository::default()),
            store.clone(),
            MarketDataSetId::new("DESK").unwrap(),
            Date::from_ymd(2026, 12, 7).unwrap(),
            Arc::new(NoObservations),
        );
        let usd = group(
            UpdateFrequency::Immediate {},
            &["P.SOFR", "D.OIS", "SHARED"],
        );
        let mut eur = group(UpdateFrequency::Immediate {}, &["D.ESTR"]);
        eur.built = Some(built(None));
        let also = group(UpdateFrequency::Immediate {}, &["SHARED"]);
        for (group_id, group) in [("USD", usd), ("EUR", eur), ("ALSO", also)] {
            live.groups
                .insert(ReferenceDataId::new(group_id).unwrap(), group);
        }
        let required = ids(&["D.OIS", "D.ESTR", "SHARED", "D.GOV"]);

        // Until its group is built, a curve is read as stored; a failed group's curve, and
        // one two groups define, have no record.
        let read = live.read(&required, known_at).await.unwrap();
        assert_eq!(ids_of(&read), ["D.OIS", "D.GOV"]);
        assert_eq!(read[0].version, Version::new(1).unwrap());

        // Once built, the group's curve is read as built, with the curve it is built on.
        let usd = live
            .groups
            .get_mut(&ReferenceDataId::new("USD").unwrap())
            .unwrap();
        usd.built = Some(built(Some(vec![
            record("D.OIS", 2, &[]),
            record("P.SOFR", 2, &["D.OIS"]),
        ])));
        let read = live.read(&required, known_at).await.unwrap();
        assert_eq!(ids_of(&read), ["D.OIS", "D.GOV"]);
        assert_eq!(read[0].version, Version::new(2).unwrap());
        let read = live.read(&ids(&["P.SOFR"]), known_at).await.unwrap();
        assert_eq!(ids_of(&read), ["P.SOFR", "D.OIS"]);

        // A stored curve built on a built one would hold that curve twice, so it is not
        // read; a stored curve built on none is.
        store
            .save_recipe(&record("D.VIEW", 1, &["D.OIS"]))
            .await
            .unwrap();
        let read = live
            .read(&ids(&["D.OIS", "D.VIEW", "D.GOV"]), known_at)
            .await
            .unwrap();
        assert_eq!(ids_of(&read), ["D.OIS", "D.GOV"]);

        // A curve of a group the set selects that left force is not read, even where a group
        // in force builds it too.
        live.out_of_force.insert(
            ReferenceDataId::new("GOV").unwrap(),
            BTreeSet::from([
                CurveId::new("D.GOV").unwrap(),
                CurveId::new("D.OIS").unwrap(),
            ]),
        );
        let read = live
            .read(&ids(&["D.GOV", "D.OIS"]), known_at)
            .await
            .unwrap();
        assert!(read.is_empty());
        live.out_of_force.clear();

        // A built curve built on one that two groups define is not read either.
        let twice = group(UpdateFrequency::Immediate {}, &["D.OIS"]);
        live.groups
            .insert(ReferenceDataId::new("TWICE").unwrap(), twice);
        let read = live
            .read(&ids(&["P.SOFR", "D.GOV"]), known_at)
            .await
            .unwrap();
        assert_eq!(ids_of(&read), ["D.GOV"]);
    }
}
