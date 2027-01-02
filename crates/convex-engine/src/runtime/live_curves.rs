//! The curves a Live runtime builds from the observations of the market data set it reads.
//!
//! Each curve group the set selects that defines a curve the runtime requires, and each group
//! beneath one, is built from the values its fallback chain reads, each aged by the market data
//! rule in force for it, with the set's overrides of observations, nodes and curves applied. A
//! group is built again on its rebuild trigger, at the start of each UTC date, whenever a group
//! it depends on is, and whenever what it is built from changes: the set, the group and its
//! definitions, the rules or the overrides. A group whose build fails has no curves until it
//! builds again, and neither do those that depend on it, so only the bonds priced on them fail.
//! The curves are held in memory and never stored; a restart builds them again.
//!
//! Linked groups, those that depend on one another, are built in one job, each after those it
//! depends on, and land together, so none stands beside another build of a curve it reads. A
//! job that fits a calibrated group runs off the actor loop, one in flight at a time for the
//! same linked groups; ticks price on their last builds until it lands, and a job of a selection
//! read since is discarded. Each group has a capture of its own, so a tick in one leaves alone
//! the captures of those that do not depend on it. A capture is read only with every capture
//! beneath it, by a tick on the UTC date they were fitted, no earlier than their reads. A
//! runtime fits none once its settlement date has passed, since a capture's valuation date is
//! the date of the snapshot that reads it.
//!
//! A fit reads the published fixings its instruments observe by its date. A group built as
//! its inputs change is fitted again when a rate the fit projected falls due, and within a
//! minute of an overdue one being held.
#![forbid(unsafe_code)]
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use chrono::{DateTime, Days, NaiveTime, TimeDelta, Utc};
use convex_core::contracts::{CurveId, ReferenceDataId, SourceId, UtcTimestamp, Version};
use convex_core::Date;
use convex_ports::config::UpdateFrequency;
use convex_ports::configuration::SnapshotAssembly;
use convex_ports::fixing::{FixingKey, FixingRepository, PublishedFixing};
use convex_ports::linked_curve_groups::{order_linked_groups, LinkedGroupError};
use convex_ports::market_data_keys::MarketDataKey;
use convex_ports::market_data_rules::{ChainValues, ObservationNotice, ObservationSource};
use convex_ports::market_data_set::{MarketDataSetId, OverrideVersion};
use convex_ports::market_override::OverrideTarget;
use convex_ports::reference_master::{MasterDefinition, MasterKey, ReferenceLookup};
use convex_ports::reference_repository::{ReferenceError, ReferenceRepository};
use convex_ports::snapshot::{capture_of, SharedCalibration, SnapshotCurveRecipe};
use convex_ports::storage::CurveStore;
use convex_ports::TraitError;
use tokio::sync::broadcast::error::{RecvError, TryRecvError};
use tokio::sync::broadcast::Receiver;
use tokio::sync::mpsc;

use super::curve_builds::{
    add_with_dependencies, Built, CaptureOmission, CurveBuilds, CurveSource, GroupState,
};
use super::{or_never, RuntimeError, IO_BUDGET};
use crate::curve_instances::{
    extend_missing_records, AwaitedFixing, CurveInstanceError, CurveInstances, GroupReferences,
    InstanceStamp, ObservationOrigin, ResolvedObservations,
};
use crate::index_fixings::LateFixing;
use crate::market_data_sets::{
    defined_curves_stamp, overrides_in_force, read_fixings, ChainSelection, GroupBuild,
    GroupInForce, LinkedGroup, SetCurves, SetCurvesError,
};
use crate::snapshot::as_of_date;
use crate::ReferenceCommitNotice;

/// How long a read of what the groups are built from is trusted: a record that comes into or
/// out of force with no commit is seen within this time. A fixing a group awaits is looked for
/// at each read.
const SELECTION_REFRESH: TimeDelta = TimeDelta::seconds(60);
/// How long a read that failed waits before it is tried again.
const RETRY: TimeDelta = TimeDelta::seconds(1);

/// What the set's groups are built from at one instant.
#[derive(PartialEq)]
struct Selection {
    chains: ChainSelection,
    /// What each group the runtime builds reads, by group: those that define a curve it
    /// requires, and every group beneath them.
    references: BTreeMap<ReferenceDataId, Arc<GroupReferences>>,
    /// The set's overrides of the observables and curves its groups in force read, by target.
    overrides: BTreeMap<OverrideTarget, OverrideVersion>,
}

impl Selection {
    /// What `set_id` selects at `at`, for curves starting on `reference_date` of the groups
    /// that define one of `required` and those beneath them; none where the set is not in
    /// force.
    async fn read(
        reference: &dyn ReferenceRepository,
        set_id: &MarketDataSetId,
        at: UtcTimestamp,
        reference_date: Date,
        required: &BTreeSet<CurveId>,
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
        for (group_id, group) in groups_to_build(&chains.groups, required) {
            let read = group.references(reference, lookup, reference_date).await?;
            references.insert(group_id.clone(), Arc::new(read));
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

    /// Whether a record a group is built from names `key` by id.
    fn names_by_id(&self, key: &MasterKey) -> bool {
        let mut references = self.references.values();
        references.any(|references| references.by_id.contains_key(key))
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

/// The groups of `groups` a runtime that requires the curves `required` builds, by ID: those
/// that define one of them, and every group beneath those.
fn groups_to_build<'a>(
    groups: &'a BTreeMap<ReferenceDataId, Arc<GroupInForce>>,
    required: &BTreeSet<CurveId>,
) -> BTreeMap<&'a ReferenceDataId, &'a GroupInForce> {
    let is_required = |(_, group): &(&ReferenceDataId, &Arc<GroupInForce>)| {
        group.curve_ids().iter().any(|id| required.contains(id))
    };
    let mut built = BTreeMap::new();
    let mut pending: Vec<_> = groups.iter().filter(is_required).collect();
    while let Some((group_id, group)) = pending.pop() {
        if built.insert(group_id, group.as_ref()).is_none() {
            let beneath = group.depends_on().iter();
            pending.extend(beneath.filter_map(|id| groups.get_key_value(id)));
        }
    }
    built
}

/// Why a group no required curve came from has no curves once one does, until it is built.
const WAS_NOT_REQUIRED: &str =
    "no curve the configuration requires came from it until now, and it has not been built since";

/// One group the set selects.
struct Group {
    rebuild: UpdateFrequency,
    curves: BTreeSet<CurveId>,
    /// The groups whose curves its own read.
    depends_on: Vec<ReferenceDataId>,
    is_calibrated: bool,
    keys: BTreeSet<MarketDataKey>,
    /// Its last build.
    built: Option<Arc<Built>>,
    /// When it is built next; never, where only a change can ask for it.
    due: Option<UtcTimestamp>,
    /// The fixings its last build had no revision to read: each was due, or the build was
    /// refused for it. One held since asks for a build, where its trigger is a change.
    awaited_fixings: Vec<AwaitedFixing>,
    /// Not built under this selection: the runtime requires no curve of it or of a group that
    /// depends on it, or it cannot be built, itself or for a group beneath it. A tick reads
    /// its curves as missing. No value it reads asks for a build, and only a selection read
    /// again does.
    is_idle: bool,
}

impl Group {
    /// Refuse to build group `group_id`, for `reason`, until the selection is read again: a
    /// tick reads its curves as missing from `at`.
    fn refuse(&mut self, group_id: &ReferenceDataId, at: UtcTimestamp, reason: &str) {
        tracing::warn!("Live curve group {group_id} was not built: {reason}");
        self.built = Some(Arc::new(Built::refused(at, reason)));
        self.due = None;
        self.awaited_fixings.clear();
        self.is_idle = true;
    }

    /// Hold `build`, from `curves`, values read at `at` that go stale at `stale_at`, as its
    /// last build. A rate it projected before its publication was due asks for the next build
    /// when it is, as a value going stale does.
    fn hold(
        &mut self,
        build: GroupBuild,
        curves: &Arc<SetCurves>,
        at: UtcTimestamp,
        stale_at: Option<UtcTimestamp>,
    ) {
        let GroupBuild {
            group_id,
            pillars,
            outcome,
        } = build;
        let not_entitled = match &outcome {
            Err(SetCurvesError::Build(CurveInstanceError::FixingsNotEntitled {
                not_entitled,
                ..
            })) => not_entitled.clone(),
            _ => Vec::new(),
        };
        let built = Built::of(outcome, pillars, curves);
        if let Err(reason) = &built.outcome {
            tracing::warn!("Live curve group {group_id} was not built: {reason}");
        }
        let is_refused = built.outcome.is_err();
        let awaited = [&built.unheld_fixings[..], &not_entitled].concat();
        self.built = Some(Arc::new(built));
        let next_publication = awaited
            .iter()
            .map(|f| f.due_at)
            .filter(|due_at| *due_at > at);
        let moves_at = stale_at.into_iter().chain(next_publication).min();
        let next_build = self.next_build(at, moves_at);
        // A value that changed while it was built asks again, under its trigger, after this
        // build: a throttled group waits its interval from this read.
        if let Some(pending) = std::mem::replace(&mut self.due, next_build) {
            self.input_changed(pending);
        }
        self.awaited_fixings = match self.rebuild {
            UpdateFrequency::Immediate {} | UpdateFrequency::Throttled { .. } => {
                let is_awaited = |f: &AwaitedFixing| is_refused || f.is_due_by(at);
                awaited.into_iter().filter(is_awaited).collect()
            }
            _ => Vec::new(),
        };
    }

    /// The build it keeps while it is built again as `group`: its last, while the group
    /// defines the same curves on the same groups, and a capture only while it is still
    /// calibrated. A tick never reads a curve from the build of a group that no longer
    /// defines it, nor a capture a group no longer fits.
    fn kept_build(self, group: &GroupInForce) -> Option<Arc<Built>> {
        let curves: BTreeSet<_> = group.curve_ids().iter().cloned().collect();
        let depended_on = |ids: &[ReferenceDataId]| ids.iter().cloned().collect::<BTreeSet<_>>();
        if self.curves != curves || depended_on(&self.depends_on) != depended_on(group.depends_on())
        {
            return None;
        }
        self.built.filter(|built| {
            group.is_calibrated()
                || built
                    .curves()
                    .is_none_or(|instances| instances.calibrations.is_empty())
        })
    }

    /// A value it reads changed at `now`: an input-driven trigger asks for a build.
    fn input_changed(&mut self, now: UtcTimestamp) {
        if self.is_idle {
            return;
        }
        let at = match (&self.rebuild, &self.built) {
            (UpdateFrequency::Immediate {}, _) | (UpdateFrequency::Throttled { .. }, None) => now,
            (UpdateFrequency::Throttled { interval_ms }, Some(built)) => {
                now.max(after(built.at, millis(*interval_ms)))
            }
            _ => return,
        };
        self.due = Some(self.due.map_or(at, |due| due.min(at)));
    }

    /// When it is built next after a build at `at` whose first value goes stale, or first
    /// projected rate is published, at `moves_at`: at the next UTC date, on its trigger's
    /// schedule, and, for an input-driven trigger, then.
    fn next_build(&self, at: UtcTimestamp, moves_at: Option<UtcTimestamp>) -> Option<UtcTimestamp> {
        let scheduled = match &self.rebuild {
            UpdateFrequency::Immediate {} => moves_at,
            UpdateFrequency::Throttled { interval_ms } => {
                moves_at.map(|moves_at| moves_at.max(after(at, millis(*interval_ms))))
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

    /// Whether its last build, one that failed included, is of values read on UTC `date`.
    fn is_built_on(&self, date: Date) -> bool {
        let built = self.built.as_ref();
        built.is_some_and(|built| as_of_date(built.at) == date)
    }

    /// Whether a build is due at `now`.
    fn is_due(&self, now: UtcTimestamp) -> bool {
        self.due.is_some_and(|due| due <= now)
    }
}

/// What a job of linked groups was started for, which it lands with.
struct JobTicket {
    /// The selection it builds for, by [`LiveCurves::selection_epoch`].
    epoch: u64,
    /// The instant its values were read at.
    read_at: UtcTimestamp,
    /// Each group it builds, with the first instant after the read that a value of it goes
    /// stale. Neither they nor a group linked with one is built again until it lands.
    stale_at: BTreeMap<ReferenceDataId, Option<UtcTimestamp>>,
}

/// A job that landed: its ticket, and each group's build, or why it stopped.
pub(super) struct LandedJob {
    ticket: JobTicket,
    /// What its groups were built from.
    curves: Arc<SetCurves>,
    builds: Result<Vec<GroupBuild>, SetCurvesError>,
}

/// Why no calibrated group is fitted on values read on `read_date` by a runtime that
/// settles on `settlement_date`, if none is: a capture is valued on the date it is read,
/// which a runtime that settled before it cannot value on.
fn outlived_settlement(settlement_date: Date, read_date: Date) -> Option<String> {
    (settlement_date < read_date).then(|| {
        format!(
            "the runtime settles on {settlement_date}, before {read_date}, and a capture is \
             valued on the date it is read"
        )
    })
}

/// Build `curves` off the actor loop on what they read from `fixings`, and send what lands to
/// `sender`, a job that stopped included, so its groups are never left waiting for it.
fn spawn_job(
    curves: Arc<SetCurves>,
    fixings: Arc<dyn FixingRepository>,
    ticket: JobTicket,
    sender: mpsc::UnboundedSender<LandedJob>,
) {
    tokio::spawn(async move {
        let started = std::time::Instant::now();
        let builds = curves.build_each(Some(fixings.as_ref())).await;
        crate::telemetry::observe_curve_build(crate::telemetry::CurvePath::LiveFit, started);
        // A runtime that stopped has dropped the receiver; the builds are not needed.
        let _ = sender.send(LandedJob {
            ticket,
            curves,
            builds,
        });
    });
}

/// What a runtime asks of the curves it builds, fixed until it restarts.
pub(super) struct LiveCurvePlan {
    /// The market data set whose groups they are built from.
    pub set_id: MarketDataSetId,
    /// The curves its configuration requires: only the groups that define one, and those
    /// beneath them, are built.
    pub required: BTreeSet<CurveId>,
    /// The date the runtime's bonds settle on. A curve starts on the date it is read, or on
    /// this date where that is earlier: a runtime that runs past its settlement date still
    /// discounts from it.
    pub settlement_date: Date,
}

/// The curves the Live runtime builds from the set it reads.
pub(super) struct LiveCurves {
    reference: Arc<dyn ReferenceRepository>,
    /// Where every curve no group builds is read.
    store: Arc<dyn CurveStore>,
    plan: LiveCurvePlan,
    observations: Arc<dyn ObservationSource>,
    /// Where a calibrated group's published fixings are read.
    fixings: Arc<dyn FixingRepository>,
    selection: Option<Selection>,
    /// When the selection is read again: at once where none is set.
    reread_at: Option<UtcTimestamp>,
    groups: BTreeMap<ReferenceDataId, Group>,
    /// The groups it builds, those linked by what they depend on together, each after the
    /// groups it depends on.
    linked: Vec<Vec<ReferenceDataId>>,
    /// The curves of each group the set selects that left force: none is read until the
    /// group is in force and built again, even where a group in force builds it too.
    out_of_force: BTreeMap<ReferenceDataId, BTreeSet<CurveId>>,
    /// The version of the last build's curves.
    version: u64,
    /// How many selections read differed from the one before; a job started under an
    /// earlier count is discarded.
    selection_epoch: u64,
    /// The groups of each job that runs off the actor loop. Until it lands none linked with
    /// one of them is built again, though a change may make it due. Held apart from the
    /// groups, so a job outlives a selection read while it runs.
    in_job: BTreeSet<ReferenceDataId>,
    /// Where a job lands.
    job_sender: mpsc::UnboundedSender<LandedJob>,
    /// The latest instant a landed job's values were read at, until the next build values
    /// again at it.
    landed_at: Option<UtcTimestamp>,
    /// The builds the last tick read.
    last_read: Arc<CurveBuilds>,
}

impl LiveCurves {
    /// The curves `plan` asks for, and the signals they follow: changed observations,
    /// `commits`, the reference commits, and their own landed jobs.
    pub(super) fn new(
        reference: Arc<dyn ReferenceRepository>,
        store: Arc<dyn CurveStore>,
        observations: Arc<dyn ObservationSource>,
        fixings: Arc<dyn FixingRepository>,
        plan: LiveCurvePlan,
        commits: Receiver<ReferenceCommitNotice>,
    ) -> (Self, CurveSignals) {
        // A group is in at most one job in flight, so the channel holds at most as many jobs
        // as there are groups.
        let (job_sender, jobs) = mpsc::unbounded_channel();
        let signals = CurveSignals {
            observations: Some(observations.subscribe()),
            commits: Some(commits),
            jobs: Some(jobs),
        };
        let curves = Self {
            reference,
            store,
            plan,
            observations,
            fixings,
            selection: None,
            reread_at: None,
            groups: BTreeMap::new(),
            linked: Vec::new(),
            out_of_force: BTreeMap::new(),
            version: 0,
            selection_epoch: 0,
            in_job: BTreeSet::new(),
            job_sender,
            landed_at: None,
            last_read: Arc::default(),
        };
        (curves, signals)
    }

    /// When the first of `linked` groups is due; never, while a job builds one of them.
    fn due(&self, linked: &[ReferenceDataId]) -> Option<UtcTimestamp> {
        if linked.iter().any(|id| self.in_job.contains(id)) {
            return None;
        }
        let groups = linked.iter().filter_map(|id| self.groups.get(id));
        groups.filter_map(|group| group.due).min()
    }

    /// Read the selection again at the next build, as after a commit.
    pub(super) fn read_selection_now(&mut self) {
        self.reread_at = None;
    }

    /// The next instant a read or a build is due, at `now` or later: now, once a job landed.
    pub(super) fn next_due(&self, now: UtcTimestamp) -> UtcTimestamp {
        if self.landed_at.is_some() {
            return now;
        }
        let reread = self.reread_at.unwrap_or(now);
        self.linked
            .iter()
            .filter_map(|linked| self.due(linked))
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
            CurveSignal::Landed(job) => self.land(*job, now),
        }
    }

    /// Hold each build of `job`, which landed at `now`, as its group's last, where the
    /// selection it was started for is still read. Otherwise it is discarded, and its groups
    /// are built again, as the new selection made them due. A job that could not read the
    /// published fixings lands no group, since those built stand on each other, and is tried
    /// again; the last builds are kept meanwhile.
    fn land(&mut self, job: LandedJob, now: UtcTimestamp) {
        let LandedJob {
            ticket,
            curves,
            builds,
        } = job;
        // A group is in one job at most, so each was in this one.
        for group_id in ticket.stale_at.keys() {
            self.in_job.remove(group_id);
        }
        if ticket.epoch != self.selection_epoch {
            return;
        }
        let builds = match builds {
            Ok(builds) => builds,
            Err(error) => {
                for group_id in ticket.stale_at.keys() {
                    tracing::warn!("Live curve group {group_id} was not built: {error}");
                    if let Some(group) = self.groups.get_mut(group_id) {
                        group.due = Some(after(now, RETRY));
                    }
                }
                return;
            }
        };
        self.hold(builds, &curves, &ticket);
        self.landed_at = self.landed_at.max(Some(ticket.read_at));
    }

    /// Hold each of `builds`, which `ticket` built from `curves`, as its group's last.
    fn hold(&mut self, builds: Vec<GroupBuild>, curves: &Arc<SetCurves>, ticket: &JobTicket) {
        for build in builds {
            if let Some(group) = self.groups.get_mut(&build.group_id) {
                let stale_at = ticket.stale_at.get(&build.group_id).copied().flatten();
                group.hold(build, curves, ticket.read_at, stale_at);
            }
        }
    }

    /// The date curves read at `at` start on: its own, or the settlement date where that is
    /// earlier.
    fn reference_date(&self, at: UtcTimestamp) -> Date {
        as_of_date(at).min(self.plan.settlement_date)
    }

    /// Whether the groups may be built from a record under `key`. A group not in force may
    /// come into force with any curve or observable. What a group's records name by id is read
    /// at the version in force, so a commit of one is read at once, even where none was in
    /// force when the group was read.
    fn builds_from(&self, key: &MasterKey) -> bool {
        if let MasterKey::MarketDataSet(set_id) = key {
            return *set_id == self.plan.set_id;
        }
        let Some(selection) = &self.selection else {
            return false;
        };
        let chains = &selection.chains;
        let is_group_out = !chains.groups_not_in_force.is_empty();
        match key {
            MasterKey::MarketOverride(held) => {
                held.set_id == self.plan.set_id && chains.is_moved_by(&held.target)
            }
            MasterKey::CurveGroup(group_id) => {
                chains.groups.contains_key(group_id)
                    || chains.groups_not_in_force.contains(group_id)
            }
            MasterKey::CurveDefinition(curve_id) => is_group_out || chains.builds(curve_id),
            MasterKey::Observable(key) => is_group_out || chains.reads(key),
            MasterKey::MarketDataRule(selector) => chains.is_aged_by(selector),
            _ => selection.names_by_id(key),
        }
    }

    /// Read again what is due at `now`, and build each group due with those that depend on
    /// it: at once where all are native, and otherwise by a job off the actor loop. The
    /// instant to value again at: the latest instant the values were read at where a group was
    /// built or a job landed, as no curve built is recorded after it; else `now` where the
    /// selection changed; else none. A job that landed is valued on its own first where a
    /// build now could replace it.
    pub(super) async fn build_due(
        &mut self,
        now: UtcTimestamp,
    ) -> Result<Option<UtcTimestamp>, RuntimeError> {
        let landed_at = self.landed_at.take();
        let is_reread_due = self.reread_at.is_none_or(|at| at <= now);
        // A job that landed is valued at its read first where a build now could replace
        // it: a selection read again, or a build on a later UTC date, which may refuse its
        // group. What is due is built on the next call.
        if let Some(landed_at) = landed_at.filter(|landed_at| {
            is_reread_due || landed_at.datetime().date_naive() < now.datetime().date_naive()
        }) {
            return Ok(Some(landed_at));
        }
        let reselected_at = if is_reread_due {
            let is_changed = self.reread(now).await;
            self.note_held_fixings(now).await;
            is_changed.then_some(now)
        } else {
            None
        };
        let unchanged = landed_at.max(reselected_at);
        let Some(selection) = self.selection.as_ref() else {
            return Ok(unchanged);
        };
        let is_due = |linked: &&Vec<_>| self.due(linked).is_some_and(|due| due <= now);
        let due: Vec<Vec<ReferenceDataId>> = self.linked.iter().filter(is_due).cloned().collect();
        if due.is_empty() {
            return Ok(unchanged);
        }
        let read = match self
            .observations
            .read_chains(&selection.chains.chains, &selection.chains.rules)
        {
            Ok(read) => read,
            Err(error) => {
                tracing::warn!("Live curves could not read observations: {error}");
                for group_id in due.iter().flatten() {
                    if let Some(group) = self.groups.get_mut(group_id) {
                        if group.is_due(now) {
                            group.due = Some(after(now, RETRY));
                        }
                    }
                }
                return Ok(unchanged);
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
        let label = format!("{}/live/{}", self.plan.set_id, version.get());
        let stamp = defined_curves_stamp(&self.plan.set_id, label, version, read_at)
            .ok_or(RuntimeError::Configuration("a set ID is a source token"))?;
        let is_outlived = outlived_settlement(self.plan.settlement_date, as_of_date(read_at));
        let mut built_at = None;
        for linked in due {
            if let Some(reason) = &is_outlived {
                self.refuse_calibrated(&linked, read_at, reason);
                built_at = Some(read_at);
            }
            let Some((curves, ticket)) = self.prepare(&linked, &read, &stamp, now) else {
                continue;
            };
            let curves = Arc::new(curves);
            let is_native = |id: &ReferenceDataId| {
                self.groups
                    .get(id)
                    .is_some_and(|group| !group.is_calibrated)
            };
            if ticket.stale_at.keys().all(is_native) {
                self.hold(curves.build_native(), &curves, &ticket);
                built_at = Some(read_at);
            } else {
                self.in_job.extend(ticket.stale_at.keys().cloned());
                let fixings = self.fixings.clone();
                spawn_job(curves, fixings, ticket, self.job_sender.clone());
            }
        }
        Ok(unchanged.max(built_at))
    }

    /// What to build of the `linked` groups from `read`, at `now`, as `stamp` says: each one due, each whose
    /// last build is not of the read's UTC date, and each that depends on one of these. The
    /// others keep their last build, which those are built on; one whose last build failed
    /// has none, and takes them with it. None where nothing is to be built.
    fn prepare(
        &mut self,
        linked: &[ReferenceDataId],
        read: &ChainValues,
        stamp: &InstanceStamp,
        now: UtcTimestamp,
    ) -> Option<(SetCurves, JobTicket)> {
        let reference_date = self.reference_date(read.read_at);
        let selection = self.selection.as_ref()?;
        let mut groups = Vec::with_capacity(linked.len());
        let mut stale_at = BTreeMap::new();
        for group_id in linked {
            // A group is linked with the selection it is read from, so each is selected.
            let (Some(in_force), Some(references), Some(group)) = (
                selection.chains.groups.get(group_id),
                selection.references.get(group_id),
                self.groups.get_mut(group_id),
            ) else {
                continue;
            };
            if group.is_idle {
                continue;
            }
            let is_moved = group.is_due(now)
                || !group.is_built_on(as_of_date(read.read_at))
                || group.depends_on.iter().any(|id| stale_at.contains_key(id));
            let kept = if is_moved {
                group.due = None;
                group.awaited_fixings.clear();
                let first_stale = first_stale_after(&group.keys, &read.stale_at, read.read_at);
                stale_at.insert(group_id.clone(), first_stale);
                None
            } else {
                match group.built.as_ref().and_then(|built| built.curves()) {
                    Some(curves) => Some(curves.as_ref().clone()),
                    None => continue,
                }
            };
            groups.push(LinkedGroup {
                group: Arc::clone(in_force),
                references: Arc::clone(references),
                kept,
            });
        }
        if stale_at.is_empty() {
            return None;
        }
        // They are built from the values they read alone.
        let is_read = |key: &MarketDataKey| {
            let mut built = groups.iter().filter(|linked| linked.kept.is_none());
            built.any(|linked| linked.group.reads(key))
        };
        let observations = ResolvedObservations {
            origin: ObservationOrigin::LiveSnapshot,
            values: (read.observations.iter())
                .filter(|(key, _)| is_read(key))
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect(),
        };
        let curves = SetCurves::new(
            groups,
            observations,
            selection.overrides.clone(),
            reference_date,
            read.read_at,
            stamp.clone(),
        );
        let ticket = JobTicket {
            epoch: self.selection_epoch,
            read_at: read.read_at,
            stale_at,
        };
        Some((curves, ticket))
    }

    /// Refuse each calibrated group of `linked`, for `reason`, from `at`, and each group that
    /// depends on one.
    fn refuse_calibrated(&mut self, linked: &[ReferenceDataId], at: UtcTimestamp, reason: &str) {
        let mut refused: BTreeSet<&ReferenceDataId> = BTreeSet::new();
        for group_id in linked {
            let Some(group) = self.groups.get_mut(group_id).filter(|group| !group.is_idle) else {
                continue;
            };
            let beneath = group.depends_on.iter().find(|id| refused.contains(id));
            if group.is_calibrated {
                group.refuse(group_id, at, reason);
            } else if let Some(beneath) = beneath.cloned() {
                group.refuse(
                    group_id,
                    at,
                    &format!("curve group {beneath} was not built"),
                );
            } else {
                continue;
            }
            refused.insert(group_id);
        }
    }

    /// Read the selection at `now`. Where it changed, every group is built again. Whether it
    /// changed: a failed read is no change.
    async fn reread(&mut self, now: UtcTimestamp) -> bool {
        let reference_date = self.reference_date(now);
        let read = Selection::read(
            self.reference.as_ref(),
            &self.plan.set_id,
            now,
            reference_date,
            &self.plan.required,
        );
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
        self.select(selection, now)
    }

    /// Ask each group that awaits fixings for a build where one is held at `now`.
    async fn note_held_fixings(&mut self, now: UtcTimestamp) {
        for (group_id, group) in &mut self.groups {
            if group.awaited_fixings.is_empty() {
                continue;
            }
            let keys: Vec<FixingKey> = group
                .awaited_fixings
                .iter()
                .map(|awaited| awaited.key.clone())
                .collect();
            let held = match read_fixings(self.fixings.as_ref(), &keys, now).await {
                Ok(held) => held,
                Err(error) => {
                    tracing::warn!("Live curve group {group_id} could not read fixings: {error}");
                    continue;
                }
            };
            let is_newly_held = |(awaited, held): (&AwaitedFixing, &Option<PublishedFixing>)| {
                held.as_ref()
                    .is_some_and(|fixing| awaited.is_met_by(fixing))
            };
            if group.awaited_fixings.iter().zip(&held).any(is_newly_held) {
                group.awaited_fixings.clear();
                group.input_changed(now);
            }
        }
    }

    /// Take `selection`, read at `now`. Where it changed, every group the runtime builds is
    /// built again. Whether it changed.
    fn select(&mut self, selection: Option<Selection>, now: UtcTimestamp) -> bool {
        if selection == self.selection {
            return false;
        }
        self.selection_epoch = self.selection_epoch.wrapping_add(1);
        let mut groups = BTreeMap::new();
        let is_built = |group_id: &ReferenceDataId| {
            let built = selection.as_ref().map(|s| &s.references);
            built.is_some_and(|references| references.contains_key(group_id))
        };
        for (group_id, in_force) in selection.iter().flat_map(|s| &s.chains.groups) {
            let is_built = is_built(group_id);
            let previous = self.groups.remove(group_id);
            let built = if is_built {
                previous.and_then(|previous| previous.kept_build(in_force))
            } else {
                Some(Arc::new(Built::refused(now, WAS_NOT_REQUIRED)))
            };
            let group = Group {
                rebuild: in_force.rebuild().clone(),
                curves: in_force.curve_ids().iter().cloned().collect(),
                depends_on: in_force.depends_on().to_vec(),
                is_calibrated: in_force.is_calibrated(),
                keys: in_force.observed_keys().cloned().collect(),
                built,
                due: is_built.then_some(now),
                awaited_fixings: Vec::new(),
                is_idle: !is_built,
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
        self.link_groups(now);
        true
    }

    /// Link the groups the runtime builds by what they depend on, and refuse each that cannot
    /// be built, with every group that depends on it: one that breaks a rule on the groups it
    /// is built on ([`order_linked_groups`]), as where one is not selected or not in force; one
    /// that depends on a group of which another defines a curve too; and a calibrated one of
    /// which another does, whose capture would restore that curve, which a tick reads as
    /// missing. A refused group loses its last build at once, even while a job still builds it.
    fn link_groups(&mut self, now: UtcTimestamp) {
        let mut linked: Vec<Vec<ReferenceDataId>> = Vec::new();
        let mut refused = Vec::new();
        for (group_id, group) in self.groups.iter().filter(|(_, group)| !group.is_idle) {
            match self.ordered_beneath(group_id, group) {
                Ok(ordered) => {
                    // Those linked with a group of `ordered` are linked with one another now.
                    let shares = |other: &Vec<_>| other.iter().any(|id| ordered.contains(&id));
                    let (joined, apart): (Vec<_>, Vec<_>) = linked.into_iter().partition(shares);
                    let mut joined = joined.concat();
                    for id in ordered {
                        if !joined.contains(id) {
                            joined.push(id.clone());
                        }
                    }
                    linked = apart;
                    linked.push(joined);
                }
                Err(reason) => refused.push((group_id.clone(), reason)),
            }
        }
        self.linked = linked;
        for (group_id, reason) in refused {
            if let Some(group) = self.groups.get_mut(&group_id) {
                group.refuse(&group_id, now, &reason);
            }
        }
    }

    /// Every group beneath `group_id`'s `group`, each after those it depends on, and
    /// `group_id` last; or why the group cannot be built.
    fn ordered_beneath<'a>(
        &'a self,
        group_id: &'a ReferenceDataId,
        group: &Group,
    ) -> Result<Vec<&'a ReferenceDataId>, String> {
        let in_force = self.selection.as_ref().map(|s| &s.chains.groups);
        let defined = |id: &ReferenceDataId| Some(in_force?.get(id)?.defined());
        let ordered = order_linked_groups(group_id, defined).map_err(|error| match error {
            LinkedGroupError::Undefined(id) => {
                format!("it depends on curve group {id}, which the set does not select in force")
            }
            error => error.to_string(),
        })?;
        for id in &ordered {
            let is_beneath = *id != group_id;
            if !is_beneath && !group.is_calibrated {
                continue;
            }
            let curves = self.groups.get(*id).map(|group| &group.curves);
            let contested = curves
                .into_iter()
                .flatten()
                .find(|id| self.is_contested(id));
            if let Some(curve_id) = contested {
                return Err(if is_beneath {
                    format!(
                        "it depends on curve group {id}, and another group defines that one's \
                         curve {curve_id} too"
                    )
                } else {
                    format!("another group defines its curve {curve_id} too")
                });
            }
        }
        Ok(ordered)
    }

    /// Whether a tick reads `curve_id` as missing whatever is built: a group out of force
    /// defines it, or two groups do.
    fn is_contested(&self, curve_id: &CurveId) -> bool {
        self.out_of_force
            .values()
            .any(|curves| curves.contains(curve_id))
            || self
                .groups
                .values()
                .filter(|group| group.curves.contains(curve_id))
                .nth(1)
                .is_some()
    }

    /// Where a tick now reads each curve the groups define from.
    fn builds(&self) -> CurveBuilds {
        let built_for = self.selection.as_ref().map(|s| &s.references);
        let mut curve_sources = Vec::new();
        let mut groups = BTreeMap::new();
        for (group_id, group) in &self.groups {
            let is_required = built_for.is_none_or(|groups| groups.contains_key(group_id));
            let (state, source) = match &group.built {
                _ if !is_required => (GroupState::NotRequired, CurveSource::NotRequired),
                // Until its first build, a group's curves are read as stored.
                None => (GroupState::AwaitingFirstBuild, CurveSource::Stored),
                Some(built) => (GroupState::Built(Arc::clone(built)), built.source()),
            };
            groups.insert(group_id.clone(), state);
            curve_sources.extend(group.curves.iter().map(|id| (id, source.clone())));
        }
        let out_of_force = self.out_of_force.values().flatten();
        curve_sources.extend(out_of_force.map(|id| (id, CurveSource::Missing)));
        let mut sources = BTreeMap::new();
        for (curve_id, source) in curve_sources {
            (sources.entry(curve_id.clone()))
                .and_modify(|source| *source = CurveSource::Contested)
                .or_insert(source);
        }
        let out = self
            .selection
            .iter()
            .flat_map(|s| &s.chains.groups_not_in_force);
        groups.extend(out.map(|id| (id.clone(), GroupState::NotInForce)));
        CurveBuilds::new(self.plan.set_id.clone(), sources, groups)
    }

    /// The fixings the groups' last builds did without that are due by `known_at`.
    pub(super) fn late_fixings(
        &self,
        known_at: UtcTimestamp,
    ) -> impl Iterator<Item = LateFixing> + '_ {
        self.groups
            .values()
            .filter_map(|group| group.built.as_ref())
            .flat_map(move |built| built.late_fixings(known_at))
    }

    /// The builds the last tick read, which its results are valued on.
    pub(super) fn last_read(&self) -> Arc<CurveBuilds> {
        Arc::clone(&self.last_read)
    }

    /// Read the curves the tick of `request` requires into it, at its cutoffs, and log each
    /// capture ticks start to leave out.
    pub(super) async fn read_into(
        &mut self,
        request: &mut SnapshotAssembly,
    ) -> Result<(), TraitError> {
        let (as_of, known_at) = (request.as_of, request.known_at);
        let tick = self.read(&request.required_curves, as_of, known_at).await?;
        let builds = tick.assemble(request);
        for (group_id, reason) in &builds.omitted_captures {
            if self.last_read.omitted_captures.get(group_id) != Some(reason) {
                tracing::warn!("Live ticks leave out group {group_id}'s capture: {reason}");
            }
        }
        self.last_read = Arc::new(builds);
        Ok(())
    }

    /// The curves a tick at `as_of` that knows what was recorded by `known_at` reads for
    /// `required`: each built native curve with the curves it depends on; the capture of
    /// each fitted curve with every capture beneath it, where the tick may read them all; and
    /// from the store each curve no group builds, with the curves it depends on. A curve is
    /// read only where each curve it depends on is read from the same place, so a snapshot
    /// never holds one curve twice.
    async fn read(
        &self,
        required: &[CurveId],
        as_of: UtcTimestamp,
        known_at: UtcTimestamp,
    ) -> Result<TickCurves, TraitError> {
        let mut tick = TickCurves {
            builds: self.builds(),
            ..TickCurves::default()
        };
        let builds = &mut tick.builds;
        let mut stored = Vec::new();
        for id in required {
            match builds.source(id) {
                CurveSource::Stored => stored.push(id.clone()),
                CurveSource::Missing | CurveSource::Contested | CurveSource::NotRequired => {}
                CurveSource::Built(curves) => match capture_of(&curves.calibrations, id.as_str()) {
                    Some(capture) => {
                        // Each capture is read once, however many of its curves the tick reads.
                        let group_id = capture.graph_id.clone();
                        if tick.captures.contains_key(&group_id)
                            || builds.omitted_captures.contains_key(&group_id)
                        {
                            continue;
                        }
                        match builds.with_those_beneath(capture, as_of, known_at) {
                            Ok(curves) => {
                                tick.captures.insert(group_id, curves);
                            }
                            Err(omission) => {
                                builds.omitted_captures.insert(group_id, omission);
                            }
                        }
                    }
                    None => {
                        add_with_dependencies(&mut tick.recipes, id, |id| builds.built_recipe(id))
                    }
                },
            }
        }
        if !stored.is_empty() {
            let read =
                crate::curve_resolution::live_curve_records(self.store.as_ref(), &stored, known_at)
                    .await?;
            for id in &stored {
                add_with_dependencies(&mut tick.recipes, id, |id| match builds.source(id) {
                    CurveSource::Stored => read.iter().find(|record| record.curve_id == *id),
                    _ => None,
                });
            }
        }
        Ok(tick)
    }
}

/// The curves one tick reads: native records, and, for each group it reads a fitted curve of,
/// the group's capture with every capture and record beneath it, by group ID.
#[derive(Default)]
struct TickCurves {
    /// The builds they are read from, with the captures the tick leaves out.
    builds: CurveBuilds,
    recipes: Vec<SnapshotCurveRecipe>,
    captures: BTreeMap<SourceId, CurveInstances>,
}

impl TickCurves {
    /// Put them in `request`: the native records, and the captures the snapshot holds with
    /// every other curve `request` holds, each with those beneath it. Past the snapshot's
    /// bounds captures are left out whole: those no other read depends on first, the last by
    /// group ID before the others. The builds, with every capture left out and why.
    fn assemble(self, request: &mut SnapshotAssembly) -> CurveBuilds {
        let Self {
            mut builds,
            recipes,
            mut captures,
        } = self;
        let native = recipes.len();
        request.curve_recipes = recipes;
        loop {
            let records = &mut request.curve_recipes;
            records.truncate(native);
            extend_missing_records(records, captures.values().flat_map(|read| &read.recipes));
            let calibrations: BTreeMap<&SourceId, &SharedCalibration> = (captures.values())
                .flat_map(|read| &read.calibrations)
                .map(|capture| (&capture.graph_id, capture))
                .collect();
            request.calibrations = calibrations.into_values().cloned().collect();
            if crate::snapshot::is_within_curve_bounds(request) {
                break;
            }
            let is_read_by_another = |group_id: &SourceId| {
                captures.iter().any(|(reader, read)| {
                    let mut held = read.calibrations.iter();
                    reader != group_id && held.any(|capture| capture.graph_id == *group_id)
                })
            };
            let mut last_first = captures.keys().rev();
            let Some(last) = last_first.find(|id| !is_read_by_another(id)).cloned() else {
                break;
            };
            captures.remove(&last);
            let omitted = &mut builds.omitted_captures;
            omitted.insert(last, CaptureOmission::PastBounds);
        }
        let built = builds
            .groups
            .values()
            .filter_map(|state| state.built()?.curves());
        for capture in built.flat_map(|curves| &curves.calibrations) {
            let mut held = request.calibrations.iter();
            if !held.any(|held| held.graph_id == capture.graph_id) {
                let omission = builds.omitted_captures.entry(capture.graph_id.clone());
                omission.or_insert(CaptureOmission::Unread);
            }
        }
        for capture in &request.calibrations {
            observe_capture_age(capture, request.as_of);
        }
        builds
    }
}

fn observe_capture_age(capture: &SharedCalibration, as_of: UtcTimestamp) {
    let age = as_of.datetime() - capture.source_time.datetime();
    crate::telemetry::record(
        crate::telemetry::LIVE_CAPTURE_AGE_SECONDS,
        age.as_seconds_f64(),
    );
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
    /// A job of linked groups landed.
    Landed(Box<LandedJob>),
}

/// The notices the Live curves follow: changed observations, reference commits and landed
/// jobs. With none, it never gives a signal.
#[derive(Default)]
pub(super) struct CurveSignals {
    observations: Option<Receiver<ObservationNotice>>,
    commits: Option<Receiver<ReferenceCommitNotice>>,
    jobs: Option<mpsc::UnboundedReceiver<LandedJob>>,
}

impl CurveSignals {
    /// The next signal; never, once every sender is gone.
    pub(super) async fn next(&mut self) -> CurveSignal {
        loop {
            tokio::select! {
                notice = or_never(self.observations.as_mut().map(Receiver::recv)) => match notice {
                    Ok(keys) => return CurveSignal::Observations(keys),
                    Err(RecvError::Lagged(_)) => return CurveSignal::ObservationsLagged,
                    Err(RecvError::Closed) => self.observations = None,
                },
                commit = or_never(self.commits.as_mut().map(Receiver::recv)) => match commit {
                    Ok(keys) => return CurveSignal::Committed(keys),
                    Err(RecvError::Lagged(_)) => return CurveSignal::CommitsLagged,
                    Err(RecvError::Closed) => self.commits = None,
                },
                job = or_never(self.jobs.as_mut().map(mpsc::UnboundedReceiver::recv)) => match job {
                    Some(job) => return CurveSignal::Landed(Box::new(job)),
                    None => self.jobs = None,
                },
            }
        }
    }

    /// A signal already queued, without waiting. Commits come first: they are few, and one
    /// can retire a group whose curves a quote would otherwise still price on. Landed jobs
    /// come next, so a quote prices on them.
    pub(super) fn queued(&mut self) -> Option<CurveSignal> {
        if let Some(commits) = &mut self.commits {
            match commits.try_recv() {
                Ok(keys) => return Some(CurveSignal::Committed(keys)),
                Err(TryRecvError::Lagged(_)) => return Some(CurveSignal::CommitsLagged),
                Err(TryRecvError::Closed) => self.commits = None,
                Err(TryRecvError::Empty) => {}
            }
        }
        if let Some(jobs) = &mut self.jobs {
            match jobs.try_recv() {
                Ok(job) => return Some(CurveSignal::Landed(Box::new(job))),
                Err(mpsc::error::TryRecvError::Disconnected) => self.jobs = None,
                Err(mpsc::error::TryRecvError::Empty) => {}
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

// The library's calibration replay fixture, whose two-deposit graph a test fits.
#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
#[path = "../../../../tests/fixtures/library/calibration_replay.rs"]
mod calibration_fixture;

#[cfg(test)]
#[allow(clippy::unwrap_used)]
#[path = "../../../convex-ports/tests/support/inflation_resources.rs"]
mod inflation_fixture;

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
#[path = "../../tests/support/rates_fixtures.rs"]
mod rates_fixture;

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::inflation_fixture::{cpi_level, cpi_resources, usny, CPI_5Y, CPI_CURVE};
    use super::rates_fixture::{
        build_group_at, captured_inputs, commit_masters, curve_group, daily_sofr_fixings, desk_set,
        eurusd_group, eurusd_groups, fixing, in_force as override_in_force, linked_first_versions,
        money_market_curve, named_inputs, only_capture, rates_with_noon_sofr, second_version,
        sofr_and_estr_group, sofr_group, sr3_nodes, stamp, usd_group, with_eurusd,
        with_unpublished_policy, zero_rates, GroupOfCurves, Rates,
    };
    use super::*;
    use crate::curve_instances::{CurveBuild, NodeOmission};
    use crate::curve_resolution::CurveResolutionError;
    use crate::runtime::{
        CurveGroupStatus, LiveCurve, LiveCurveGroup, LiveCurveNode, OverrideTrial,
    };
    use convex_core::contracts::{
        BusinessDate, DataQuality, ExactDecimal, IndexId, ModelId, SourceId,
    };
    use convex_ports::curve_definition::{ClashDrop, ClashPolicy};
    use convex_ports::market_data_rules::RulesInForce;
    use convex_ports::market_override::MarketOverride;
    use convex_ports::quote_event::QuoteUnit;
    use convex_ports::reference_master::{MasterChange, RateIndexDefinition};

    fn time(text: &str) -> UtcTimestamp {
        UtcTimestamp::parse(text).unwrap()
    }

    fn group(rebuild: UpdateFrequency, curves: &[&str]) -> Group {
        Group {
            rebuild,
            curves: curves.iter().map(|id| CurveId::new(*id).unwrap()).collect(),
            depends_on: Vec::new(),
            is_calibrated: false,
            keys: BTreeSet::new(),
            built: None,
            due: None,
            awaited_fixings: Vec::new(),
            is_idle: false,
        }
    }

    /// A build at 10:00 of `recipes`, or one that failed where there are none.
    fn built(recipes: Option<Vec<SnapshotCurveRecipe>>) -> Arc<Built> {
        let curves = recipes.map(|recipes| CurveInstances {
            recipes,
            calibrations: vec![],
        });
        built_at(time("2026-12-07T10:00:00Z"), curves)
    }

    /// A build at `at` of `curves`, or one that failed where there are none.
    fn built_at(at: UtcTimestamp, curves: Option<CurveInstances>) -> Arc<Built> {
        Arc::new(Built {
            at,
            outcome: curves.map(Arc::new).ok_or_else(|| "it failed".to_owned()),
            unheld_fixings: vec![],
            inputs: None,
        })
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
            jobs: None,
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
        // A calibrated group the runtime cannot fit waits for the selection to change.
        let mut idle = group(UpdateFrequency::Immediate {}, &[]);
        idle.is_idle = true;
        idle.input_changed(now);
        assert_eq!(idle.due, None);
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

    /// What every read of the observations gives; with none, a read fails.
    struct Observations(Option<ChainValues>);

    /// The observations `observed`, read at `read_at`.
    fn read_values(
        read_at: UtcTimestamp,
        observed: BTreeMap<MarketDataKey, convex_ports::market_data_set::ResolvedObservation>,
    ) -> Observations {
        Observations(Some(ChainValues {
            read_at,
            observations: observed,
            missing: BTreeSet::new(),
            stale_at: BTreeMap::new(),
        }))
    }

    impl ObservationSource for Observations {
        fn read_chains(
            &self,
            _: &BTreeMap<MarketDataKey, convex_ports::market_data_rules::FallbackPolicy>,
            _: &RulesInForce,
        ) -> Result<ChainValues, TraitError> {
            self.0
                .clone()
                .ok_or_else(|| TraitError::SourceNotAvailable("no observations".into()))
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
        let (_dir, mut live) = live_curves(Date::from_ymd(2026, 12, 7).unwrap());
        let store = live.store.clone();
        for record in [record("D.OIS", 1, &[]), record("D.GOV", 1, &[])] {
            store.save_recipe(&record).await.unwrap();
        }
        let known_at = time("2026-12-07T11:00:00Z");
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
        let read = read_recipes(&live, &required, known_at).await;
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
        let read = read_recipes(&live, &required, known_at).await;
        assert_eq!(ids_of(&read), ["D.OIS", "D.GOV"]);
        assert_eq!(read[0].version, Version::new(2).unwrap());
        let read = read_recipes(&live, &ids(&["P.SOFR"]), known_at).await;
        assert_eq!(ids_of(&read), ["P.SOFR", "D.OIS"]);

        // A stored curve built on a built one would hold that curve twice, so it is not
        // read; a stored curve built on none is.
        store
            .save_recipe(&record("D.VIEW", 1, &["D.OIS"]))
            .await
            .unwrap();
        let read = read_recipes(&live, &ids(&["D.OIS", "D.VIEW", "D.GOV"]), known_at).await;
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
        let read = read_recipes(&live, &ids(&["D.GOV", "D.OIS"]), known_at).await;
        assert!(read.is_empty());
        live.out_of_force.clear();

        // A built curve built on one that two groups define is not read either.
        let twice = group(UpdateFrequency::Immediate {}, &["D.OIS"]);
        live.groups
            .insert(ReferenceDataId::new("TWICE").unwrap(), twice);
        let read = read_recipes(&live, &ids(&["P.SOFR", "D.GOV"]), known_at).await;
        assert_eq!(ids_of(&read), ["D.GOV"]);
    }

    /// The recipes a request that prices at `known_at` reads for `curve_ids` from `builds`
    /// and `live`'s store.
    async fn requested(
        live: &LiveCurves,
        builds: &CurveBuilds,
        curve_ids: &[&str],
        known_at: UtcTimestamp,
    ) -> Result<Vec<SnapshotCurveRecipe>, CurveResolutionError> {
        let roots: Vec<_> = curve_ids.iter().map(|&id| id.into()).collect();
        let store = live.store.as_ref();
        crate::curve_resolution::resolve_held(store, builds, &roots, known_at, &mut Vec::new())
            .await
            .map(|read| read.records().to_vec())
    }

    /// A request reads each curve a group builds as a tick does, with what it is built on, and
    /// is refused where no build is current, whatever the store holds.
    #[tokio::test]
    async fn a_request_reads_the_builds_a_tick_reads_and_no_stored_curve_in_their_place() {
        let (_dir, mut live) = live_curves(Date::from_ymd(2026, 12, 7).unwrap());
        let known_at = time("2026-12-07T11:00:00Z");
        let calibrated: [(&str, &[&str]); 1] = [("CHF", &["D.CHF", "P.CHF"])];
        let native: [(&str, &[&str]); 3] = [
            ("USD", &["D.OIS", "P.SOFR"]),
            ("GOV", &["D.GOV"]),
            ("ALSO", &["P.SOFR"]),
        ];
        assert!(live.select(Some(selection(&calibrated, &native[..2])), known_at));
        for record in [
            record("D.OIS", 1, &[]),
            record("D.GOV", 1, &[]),
            record("D.VIEW", 1, &["D.OIS"]),
            record("D.CHF", 1, &[]),
            record("P.CHF", 1, &["D.CHF"]),
            record("D.CHF.CSA", 1, &["D.CHF"]),
        ] {
            live.store.save_recipe(&record).await.unwrap();
        }
        let version_of = |read: Result<Vec<SnapshotCurveRecipe>, _>| read.unwrap()[0].version.get();
        // Until its group is built, a curve is read as stored.
        let builds = live.builds();
        assert_eq!(
            version_of(requested(&live, &builds, &["D.OIS"], known_at).await),
            1
        );

        let mut on_ois = record("P.SOFR", 2, &["D.OIS"]);
        let base = serde_json::json!({"id": "D.OIS", "version": "v2"});
        on_ois.recipe["dependencies"][0] = base.clone();
        on_ois.recipe["source"]["DiscountEquivalent"]["base"] = base;
        let usd_build = vec![record("D.OIS", 2, &[]), on_ois];
        live.groups.get_mut(&usd()).unwrap().built = Some(built(Some(usd_build)));
        let gov = ReferenceDataId::new("GOV").unwrap();
        live.groups.get_mut(&gov).unwrap().built = Some(built(None));
        let builds = live.builds();
        assert_eq!(
            version_of(requested(&live, &builds, &["D.OIS"], known_at).await),
            2
        );
        let read = requested(&live, &builds, &["P.SOFR"], known_at).await;
        assert_eq!(ids_of(&read.unwrap()), ["P.SOFR", "D.OIS"]);
        // One whose group failed to build is refused, though the store holds a revision.
        let failed = requested(&live, &builds, &["D.GOV"], known_at).await;
        assert!(
            matches!(failed, Err(CurveResolutionError::NotBuilt(id)) if id.as_str() == "D.GOV")
        );
        // The runtime does not build CHF, so a request that names a curve of it reads the store.
        assert_eq!(
            version_of(requested(&live, &builds, &["P.CHF"], known_at).await),
            1
        );
        // As in a tick, a curve no group defines is not read on the stored revision of one that
        // a group does, whether or not the runtime builds it.
        for (stored, defined) in [("D.VIEW", "D.OIS"), ("D.CHF.CSA", "D.CHF")] {
            // Nor where the request names both.
            for named in [&[stored][..], &[stored, defined], &[defined, stored]] {
                let refused = requested(&live, &builds, named, known_at).await;
                assert!(matches!(
                    refused,
                    Err(CurveResolutionError::StoredOnDefined { curve_id, built_on })
                        if curve_id.as_str() == stored && built_on.as_str() == defined
                ));
            }
        }
        // A build recorded after the cutoff, or over a day before it, is stale.
        for at in ["2026-12-07T09:59:59Z", "2026-12-08T10:00:01Z"] {
            let stale = requested(&live, &builds, &["D.OIS"], time(at)).await;
            assert!(matches!(stale, Err(CurveResolutionError::Stale(_))), "{at}");
        }
        // Once the runtime stops nothing keeps its builds current; the store still answers for
        // the curves it did not build.
        let stopped = builds.stopped();
        let refused = requested(&live, &stopped, &["D.OIS"], known_at).await;
        assert!(matches!(refused, Err(CurveResolutionError::NotBuilt(_))));
        assert_eq!(
            version_of(requested(&live, &stopped, &["D.CHF"], known_at).await),
            1
        );
        // A curve a second group of the set defines is ambiguous.
        assert!(live.select(Some(selection(&calibrated, &native)), known_at));
        let ambiguous = requested(&live, &live.builds(), &["P.SOFR"], known_at).await;
        assert!(matches!(ambiguous, Err(CurveResolutionError::NotBuilt(_))));
    }

    /// Live curves over no reference data and an empty curve store in a directory the
    /// caller holds, for bonds settling on `settlement`.
    /// They require [`REQUIRED`].
    fn live_curves(settlement: Date) -> (tempfile::TempDir, LiveCurves) {
        let (dir, live, _) = live_curves_and_signals(settlement);
        (dir, live)
    }

    /// [`live_curves`], and the signals they follow.
    fn live_curves_and_signals(settlement: Date) -> (tempfile::TempDir, LiveCurves, CurveSignals) {
        let dir = tempfile::tempdir().unwrap();
        let storage = convex_ext_redb::open_redb_storage(dir.path().join("curves.redb")).unwrap();
        let (live, signals) = LiveCurves::new(
            Arc::new(convex_ext_file::MemoryReferenceRepository::default()),
            storage.storage.curves.clone(),
            Arc::new(Observations(None)),
            storage.fixings,
            LiveCurvePlan {
                set_id: MarketDataSetId::new("DESK").unwrap(),
                required: ids(&REQUIRED).into_iter().collect(),
                settlement_date: settlement,
            },
            tokio::sync::broadcast::channel(1).1,
        );
        (dir, live, signals)
    }

    /// The records a tick at `known_at` reads for `required`.
    async fn read_recipes(
        live: &LiveCurves,
        required: &[CurveId],
        known_at: UtcTimestamp,
    ) -> Vec<SnapshotCurveRecipe> {
        live.read(required, known_at, known_at)
            .await
            .unwrap()
            .recipes
    }

    /// The curves the runtime of [`live_curves`] requires.
    const REQUIRED: [&str; 5] = ["D.OIS", "D.GOV", "USD-FIXTURE", "EUR-FIXTURE", CPI_CURVE];

    fn usd() -> ReferenceDataId {
        ReferenceDataId::new("USD").unwrap()
    }

    fn eur() -> ReferenceDataId {
        ReferenceDataId::new("EUR").unwrap()
    }

    /// Commit `changes` as `id` at `at`: what the runtime is told of it.
    async fn commit(
        reference: &dyn ReferenceRepository,
        id: &str,
        changes: Vec<MasterChange>,
        at: &str,
    ) -> CurveSignal {
        let committed = commit_masters(reference, id, changes, at).await;
        let records = committed.master_records.iter();
        CurveSignal::Committed(records.map(|record| record.definition.key()).collect())
    }

    /// Add `group` as `group_id`, linked with no other.
    fn add_group(live: &mut LiveCurves, group_id: ReferenceDataId, group: Group) {
        live.linked.push(vec![group_id.clone()]);
        live.groups.insert(group_id, group);
    }

    /// Whether `group_id` is due at `now` and in no job.
    fn is_due(live: &LiveCurves, group_id: &ReferenceDataId, now: UtcTimestamp) -> bool {
        let due = live.due(std::slice::from_ref(group_id));
        due.is_some_and(|due| due <= now)
    }

    /// What lands for group `group_id`'s fit, started under selection `epoch` on values
    /// read at `read_at`, none of which goes stale: `build`.
    fn landed_build(
        group_id: &ReferenceDataId,
        epoch: u64,
        read_at: UtcTimestamp,
        build: Result<CurveBuild, SetCurvesError>,
    ) -> CurveSignal {
        let builds = match build {
            // Fixings that cannot be read stop the whole job.
            Err(error @ SetCurvesError::FixingsUnavailable(_)) => Err(error),
            outcome => Ok(vec![GroupBuild {
                group_id: group_id.clone(),
                pillars: None,
                outcome,
            }]),
        };
        let observations = ResolvedObservations {
            origin: ObservationOrigin::LiveSnapshot,
            values: BTreeMap::new(),
        };
        let curves = SetCurves::new(
            Vec::new(),
            observations,
            BTreeMap::new(),
            as_of_date(read_at),
            read_at,
            stamp("DESK/live/1"),
        );
        CurveSignal::Landed(Box::new(LandedJob {
            ticket: JobTicket {
                epoch,
                read_at,
                stale_at: BTreeMap::from([(group_id.clone(), None)]),
            },
            curves: Arc::new(curves),
            builds,
        }))
    }

    /// [`landed_build`] of `curves`, which project no rate a fixing is awaited for.
    fn landed_fit(
        group_id: &ReferenceDataId,
        epoch: u64,
        read_at: UtcTimestamp,
        curves: CurveInstances,
    ) -> CurveSignal {
        let build = CurveBuild {
            instances: curves,
            awaited_fixings: Vec::new(),
        };
        landed_build(group_id, epoch, read_at, Ok(build))
    }

    /// Group `USD`'s fit, started under selection `epoch` on values read at `read_at`,
    /// landing with `D.OIS`.
    fn landed(epoch: u64, read_at: &str) -> CurveSignal {
        landed_fit(&usd(), epoch, time(read_at), overnight_curve())
    }

    fn overnight_curve() -> CurveInstances {
        CurveInstances {
            recipes: vec![record("D.OIS", 2, &[])],
            calibrations: vec![],
        }
    }

    /// The curves of a fit that holds only `capture`.
    fn captured(capture: &SharedCalibration) -> CurveInstances {
        CurveInstances {
            recipes: Vec::new(),
            calibrations: vec![capture.clone()],
        }
    }

    #[tokio::test]
    async fn a_landed_fit_is_its_groups_last_build_and_values_again_at_its_read() {
        let (_dir, mut live) = live_curves(Date::from_ymd(2026, 12, 7).unwrap());
        let changed_at = time("2026-12-07T10:00:00.200Z");
        let mut fitting = group(UpdateFrequency::Immediate {}, &["D.OIS"]);
        // A value it reads changed while it fits.
        fitting.input_changed(changed_at);
        add_group(&mut live, usd(), fitting);
        live.in_job.insert(usd());
        let reread_at = time("2026-12-07T10:01:00Z");
        live.reread_at = Some(reread_at);
        let now = time("2026-12-07T10:00:01Z");

        // While it fits, the group is neither due nor waited for.
        assert!(!is_due(&live, &usd(), now));
        assert_eq!(live.next_due(now), reread_at);

        live.note(landed(0, "2026-12-07T10:00:00.100Z"), now);
        assert!(live.in_job.is_empty());
        let landed = &live.groups[&usd()];
        let built = landed.built.as_ref().unwrap();
        assert_eq!(built.at, time("2026-12-07T10:00:00.100Z"));
        assert!(built.curves().is_some());
        // The change made while it fitted asks for the next build.
        assert_eq!(landed.due, Some(changed_at));
        assert_eq!(live.next_due(now), now);

        // The next build values again at the fit's read, once.
        let at = live.build_due(now).await.unwrap();
        assert_eq!(at, Some(time("2026-12-07T10:00:00.100Z")));
        assert_eq!(live.build_due(now).await.unwrap(), None);
    }

    const TERM_SOFR_DUE_AT: &str = "2026-12-07T11:05:00Z";

    /// Term SOFR observed on 7 December, published at 11:05 UTC that day.
    fn term_sofr() -> AwaitedFixing {
        AwaitedFixing {
            key: published(1, TERM_SOFR_DUE_AT, false).key,
            due_at: time(TERM_SOFR_DUE_AT),
            final_only: true,
            stand_in: Some(crate::FixingStandIn::Projected),
        }
    }

    /// Revision `version` of [`term_sofr`], recorded at `recorded_at`.
    fn published(version: u64, recorded_at: &str, is_preliminary: bool) -> PublishedFixing {
        PublishedFixing {
            version: Version::new(version).unwrap(),
            recorded_at: time(recorded_at),
            is_preliminary,
            ..fixing("USD.TERM3M", "2026-12-07", "0.036", TERM_SOFR_DUE_AT)
        }
    }

    /// `USD`, built on `rebuild`, with the fit read at `read_at` landed: `D.OIS`, projecting
    /// `projected`.
    fn landed_projecting(
        live: &mut LiveCurves,
        rebuild: UpdateFrequency,
        read_at: &str,
        projected: AwaitedFixing,
    ) {
        add_group(live, usd(), group(rebuild, &["D.OIS"]));
        live.in_job.insert(usd());
        let build = CurveBuild {
            instances: overnight_curve(),
            awaited_fixings: vec![projected],
        };
        let read_at = time(read_at);
        live.note(landed_build(&usd(), 0, read_at, Ok(build)), read_at);
    }

    #[tokio::test]
    async fn a_group_is_fitted_again_when_a_rate_it_projects_is_due() {
        use UpdateFrequency::{EndOfDay, Immediate, Throttled};
        let (_dir, mut live) = live_curves(Date::from_ymd(2026, 12, 7).unwrap());
        for (rebuild, read_at, due) in [
            (Immediate {}, "2026-12-07T11:00:00Z", "2026-12-07T11:05:00Z"),
            // A throttled group still waits its interval from the read.
            (
                Throttled {
                    interval_ms: 60_000,
                },
                "2026-12-07T11:00:00Z",
                "2026-12-07T11:05:00Z",
            ),
            (
                Throttled {
                    interval_ms: 60_000,
                },
                "2026-12-07T11:04:30Z",
                "2026-12-07T11:05:30Z",
            ),
            // One on a schedule reads what is held when it builds next.
            (
                EndOfDay {
                    utc_seconds: 75_600,
                },
                "2026-12-07T11:00:00Z",
                "2026-12-07T21:00:00Z",
            ),
        ] {
            landed_projecting(&mut live, rebuild.clone(), read_at, term_sofr());
            let group = &live.groups[&usd()];
            assert_eq!(group.due, Some(time(due)), "{rebuild:?} {read_at}");
            assert!(group.awaited_fixings.is_empty(), "{rebuild:?} {read_at}");
        }
    }

    #[tokio::test]
    async fn a_late_fixing_is_looked_for_each_minute_and_asks_for_one_fit_once_held() {
        let (_dir, mut live) = live_curves(Date::from_ymd(2026, 12, 7).unwrap());
        let midnight = Some(time("2026-12-08T00:00:00Z"));
        let read_at = "2026-12-07T11:05:00Z";
        landed_projecting(
            &mut live,
            UpdateFrequency::Immediate {},
            read_at,
            term_sofr(),
        );
        assert_eq!(live.groups[&usd()].due, midnight);

        // Each minute it is not held, nothing is built, and the curves are still read.
        let looked_at = time("2026-12-07T11:06:00Z");
        live.note_held_fixings(looked_at).await;
        assert_eq!(live.groups[&usd()].due, midnight);
        assert_eq!(live.groups[&usd()].awaited_fixings, [term_sofr()]);

        // It arrives: one fit, and it is looked for no more.
        let fixing = published(1, "2026-12-07T11:06:20Z", false);
        live.fixings.publish(&[fixing]).await.unwrap();
        live.note_held_fixings(looked_at).await;
        assert_eq!(live.groups[&usd()].due, midnight, "not recorded by then");
        let held_at = time("2026-12-07T11:07:00Z");
        live.note_held_fixings(held_at).await;
        assert_eq!(live.groups[&usd()].due, Some(held_at));
        assert!(live.groups[&usd()].awaited_fixings.is_empty());

        // A throttled group keeps its interval, and one on a schedule its schedule.
        for (rebuild, due) in [
            (
                UpdateFrequency::Throttled {
                    interval_ms: 300_000,
                },
                "2026-12-07T11:10:00Z",
            ),
            (
                UpdateFrequency::EndOfDay {
                    utc_seconds: 75_600,
                },
                "2026-12-07T21:00:00Z",
            ),
        ] {
            landed_projecting(&mut live, rebuild.clone(), read_at, term_sofr());
            live.note_held_fixings(held_at).await;
            assert_eq!(live.groups[&usd()].due, Some(time(due)), "{rebuild:?}");
        }
    }

    /// The day's own term rates are projected until they are due, projected again while they
    /// are late, on the same curves, and read by one fit within a minute of being posted. The
    /// group lists them while they are late.
    #[tokio::test]
    async fn a_group_follows_its_days_rates_through_their_publication() {
        let mut rates = Rates::new();
        rates.publish_term_rates_same_day(12 * 3_600);
        let curves = with_unpublished_policy(usd_group(), "ForecastUntilHeld");
        let groups = vec![("USD", curves, &[][..])];
        let settlement = Date::from_ymd(2026, 10, 7).unwrap();
        let mut quoted = QuotedLive::new(settlement, rates, groups, &REQUIRED).await;
        let read = |quoted: &QuotedLive| {
            let curves = quoted.curves(&usd()).unwrap();
            let quality = curves.calibrations[0].quality;
            let fixings = captured_inputs(curves).fixings.len();
            (quality, fixings, zero_rates(curves, "P.3M"))
        };

        let opened_at = time("2026-10-07T10:00:00Z");
        assert_eq!(quoted.build(opened_at).await, ["USD"]);
        let open = read(&quoted);
        assert_eq!((open.0, open.1), (DataQuality::Valid, 0));
        assert_eq!(
            quoted
                .live
                .build_due(time("2026-10-07T11:59:59Z"))
                .await
                .unwrap(),
            None
        );
        assert!(quoted.live.in_job.is_empty());

        let due_at = time("2026-10-07T12:00:00Z");
        assert_eq!(quoted.build(due_at).await, ["USD"]);
        assert_eq!(read(&quoted), open);
        assert_eq!(quoted.late_fixings("2026-10-07T11:59:59Z"), []);
        let projected = Some(crate::FixingStandIn::Projected);
        assert_eq!(
            quoted.late_fixings("2026-10-07T12:01:00Z"),
            ["USD.TERM3M", "USD.TERM6M"].map(|index_id| late(index_id, "2026-10-07", projected))
        );
        assert_eq!(
            quoted
                .live
                .build_due(time("2026-10-07T12:01:00Z"))
                .await
                .unwrap(),
            None
        );
        assert!(quoted.live.in_job.is_empty());

        let posted = ["USD.TERM3M", "USD.TERM6M"]
            .map(|index_id| fixing(index_id, "2026-10-07", "0.0361", "2026-10-07T12:01:30Z"));
        quoted.live.fixings.publish(&posted).await.unwrap();
        let read_at = time("2026-10-07T12:02:00Z");
        assert_eq!(quoted.build(read_at).await, ["USD"]);
        let settled = read(&quoted);
        assert_eq!((settled.0, settled.1), (DataQuality::Valid, 2));
        assert_ne!(settled.2, open.2);
        assert_eq!(quoted.late_fixings("2026-10-07T12:02:00Z"), []);
        assert_eq!(
            quoted
                .live
                .build_due(time("2026-10-07T12:03:00Z"))
                .await
                .unwrap(),
            None
        );
        assert!(quoted.live.in_job.is_empty());
    }

    /// A strip under way carries the day before's SOFR until noon and past it, and reads
    /// yesterday's within a minute of its being posted.
    #[tokio::test]
    async fn a_strip_follows_yesterdays_rate_through_its_publication() {
        let settlement = Date::from_ymd(2026, 10, 7).unwrap();
        let mut strip = QuotedLive::strip(settlement, rates_with_noon_sofr(), "2026-10-05").await;
        let read = |strip: &QuotedLive| {
            let curves = strip.curves(&usd()).unwrap();
            let fixings = captured_inputs(curves).fixings;
            let is_carried = fixings.iter().any(|fixing| fixing.is_carried());
            (curves.calibrations[0].quality, is_carried)
        };

        assert_eq!(strip.build(time("2026-10-07T10:00:00Z")).await, ["USD"]);
        assert_eq!(read(&strip), (DataQuality::Valid, true));
        let due_at = time("2026-10-07T12:00:00Z");
        assert_eq!(strip.live.groups[&usd()].due, Some(due_at));
        assert_eq!(strip.build(due_at).await, ["USD"]);
        assert_eq!(read(&strip), (DataQuality::Valid, true));

        let posted = fixing("USD.SOFR", "2026-10-06", "0.0372", "2026-10-07T12:01:30Z");
        strip.live.fixings.publish(&[posted]).await.unwrap();
        assert_eq!(strip.build(time("2026-10-07T12:02:00Z")).await, ["USD"]);
        assert_eq!(read(&strip), (DataQuality::Valid, false));
    }

    /// Monday's SOFR, due on Tuesday at noon, is still not held on Wednesday: a strip carries
    /// Friday's in its place until Tuesday's own falls due at noon. Then the strip is refused,
    /// and lists both with nothing in their place.
    #[tokio::test]
    async fn a_rate_still_late_when_the_next_falls_due_refuses_the_strip() {
        let settlement = Date::from_ymd(2026, 10, 7).unwrap();
        let mut strip = QuotedLive::strip(settlement, rates_with_noon_sofr(), "2026-10-02").await;
        let morning = "2026-10-07T10:00:00Z";
        assert_eq!(strip.build(time(morning)).await, ["USD"]);
        let quality = only_capture(strip.curves(&usd()).unwrap()).quality;
        assert_eq!(quality, DataQuality::Valid);
        let from = BusinessDate::parse("2026-10-02").unwrap();
        let carried = Some(crate::FixingStandIn::Carried { from });
        let monday = |stand_in| late("USD.SOFR", "2026-10-05", stand_in);
        assert_eq!(strip.late_fixings(morning), [monday(carried)]);

        let next_due = "2026-10-07T12:00:00Z";
        assert_eq!(strip.build(time(next_due)).await, ["USD"]);
        assert!(strip.curves(&usd()).is_none());
        let tuesday = late("USD.SOFR", "2026-10-06", None);
        assert_eq!(strip.late_fixings(next_due), [monday(None), tuesday]);
    }

    /// A refused strip lists Tuesday's late rate until it is held, though an earlier one could
    /// stand in for it. In the first case 1 October's rate refuses the strip, and is late too;
    /// in the second Monday's does, which is held but not entitled.
    #[tokio::test]
    async fn a_refused_strip_lists_each_late_rate() {
        let settlement = Date::from_ymd(2026, 10, 7).unwrap();
        let mut not_entitled = daily_sofr_fixings("2026-10-05", "2026-10-05");
        not_entitled[0].entitled = false;
        let after_a_gap = daily_sofr_fixings("2026-10-02", "2026-10-05");
        let thursday = late("USD.SOFR", "2026-10-01", None);
        for (held_to, then_held, late_throughout) in [
            ("2026-09-30", after_a_gap, vec![thursday]),
            ("2026-10-02", not_entitled, vec![]),
        ] {
            let mut strip = QuotedLive::strip(settlement, rates_with_noon_sofr(), held_to).await;
            strip.live.fixings.publish(&then_held).await.unwrap();
            let afternoon = "2026-10-07T14:00:00Z";
            assert_eq!(strip.build(time(afternoon)).await, ["USD"]);
            assert!(strip.curves(&usd()).is_none());
            let tuesday = late("USD.SOFR", "2026-10-06", None);
            let listed = [late_throughout.clone(), vec![tuesday]].concat();
            assert_eq!(strip.late_fixings(afternoon), listed);

            let posted = daily_sofr_fixings("2026-10-06", "2026-10-06");
            strip.live.fixings.publish(&posted).await.unwrap();
            let next_look = "2026-10-07T14:01:00Z";
            strip.live.note_held_fixings(time(next_look)).await;
            assert_eq!(strip.build(time(next_look)).await, ["USD"]);
            assert!(strip.curves(&usd()).is_none());
            assert_eq!(strip.late_fixings(next_look), late_throughout);
        }
    }

    /// Each record of `kind` the strip's last build names, and its version.
    fn strip_inputs(strip: &QuotedLive, kind: &str) -> Vec<(String, u64)> {
        named_inputs(strip.curves(&usd()).unwrap(), kind)
    }

    /// A strip rolls at midnight UTC with no new definition: its curve starts after the front
    /// contract's last rate, so it is built on the next alone, whatever is quoted of the front.
    #[tokio::test]
    async fn a_strip_rolls_to_the_next_contract_at_midnight() {
        let settlement = Date::from_ymd(2026, 12, 17).unwrap();
        let mut strip = QuotedLive::strip(settlement, rates_with_noon_sofr(), "2026-12-14").await;
        let [front, next] = ["CME-SR3-2026-09", "CME-SR3-2026-12"].map(|id| (id.to_owned(), 1));
        let evening = time("2026-12-15T23:59:30Z");
        assert_eq!(strip.build(evening).await, ["USD"]);
        assert_eq!(strip_inputs(&strip, "futures"), [front, next.clone()]);

        let midnight = time("2026-12-16T00:00:00Z");
        assert_eq!(strip.live.next_due(evening), midnight);
        let selected = strip.live.selection_epoch;
        let price = MarketDataKey::new("ois_future:USD.SOFR:imm.2026-09").unwrap();
        strip.rates.values.remove(&price).unwrap();
        assert_eq!(strip.build(midnight).await, ["USD"]);
        assert_eq!(strip_inputs(&strip, "futures"), [next]);
        assert_eq!(strip.live.selection_epoch, selected);
        let capture = only_capture(strip.curves(&usd()).unwrap());
        assert_eq!(capture.quality, DataQuality::Valid);
    }

    /// A strip is built again as soon as a contract, or the rate index its contracts name, is
    /// committed.
    #[tokio::test]
    async fn a_committed_contract_or_index_builds_its_strip_again() {
        let settlement = Date::from_ymd(2026, 10, 7).unwrap();
        let rates = rates_with_noon_sofr();
        let mut strip = QuotedLive::strip(settlement, rates, "2026-10-05").await;
        assert_eq!(strip.build(time("2026-10-07T10:00:00Z")).await, ["USD"]);
        let quality = |strip: &QuotedLive| only_capture(strip.curves(&usd()).unwrap()).quality;
        assert_eq!(quality(&strip), DataQuality::Valid);

        let [front, next] = ["CME-SR3-2026-09", "CME-SR3-2026-12"].map(str::to_owned);
        let key = MasterKey::Futures(next.clone().try_into().unwrap());
        let mut contract = strip.rates.references[&(key, Version::FIRST)].clone();
        if let MasterDefinition::Futures(future) = &mut contract {
            future.contract.stamp.version = Version::new(2).unwrap();
        }
        let revised = second_version(contract);
        let at = "2026-10-07T10:00:05Z";
        assert_eq!(
            strip.build_on_commit("contract", revised, at).await,
            ["USD"]
        );
        assert_eq!(strip_inputs(&strip, "futures"), [(front, 1), (next, 2)]);

        // Published at nine from now on, the rate it awaits is late.
        let at_nine = |index: &mut RateIndexDefinition| index.publication_utc_seconds = 9 * 3_600;
        let revised = strip.rates.second_rate_index("USD.SOFR", at_nine);
        let at = "2026-10-07T10:00:10Z";
        assert_eq!(strip.late_fixings(at), []);
        assert_eq!(strip.build_on_commit("index", revised, at).await, ["USD"]);
        assert_eq!(strip.late_fixings(at).len(), 1);
    }

    /// A rate index whose version ends after the runtime read it is built on as read, until
    /// the next read, within a minute.
    #[tokio::test]
    async fn an_index_that_ends_between_reads_is_built_on_until_the_next() {
        let settlement = Date::from_ymd(2026, 10, 7).unwrap();
        let rates = rates_with_noon_sofr();
        let mut strip = QuotedLive::strip(settlement, rates, "2026-10-05").await;
        let ending = strip.rates.second_rate_index("USD.SOFR", |index| {
            index.effective.until = Some(time("2026-10-07T10:00:30Z"));
        });
        let reference = strip.live.reference.as_ref();
        commit(reference, "index", vec![ending], "2026-10-02T00:00:00Z").await;
        let sofr_at = |version| [("USD.SOFR".to_owned(), version)];
        assert_eq!(strip.build(time("2026-10-07T10:00:00Z")).await, ["USD"]);
        assert_eq!(strip_inputs(&strip, "rate_index"), sofr_at(2));

        let ended = time("2026-10-07T10:00:45Z");
        strip.quote("ois_future:USD.SOFR:imm.2026-12", Some("96.4"), ended);
        assert_eq!(strip.build(ended).await, ["USD"]);
        assert_eq!(strip_inputs(&strip, "rate_index"), sofr_at(2));
        assert_eq!(strip.build(time("2026-10-07T10:01:00Z")).await, ["USD"]);
        assert_eq!(strip_inputs(&strip, "rate_index"), sofr_at(1));
    }

    #[tokio::test]
    async fn a_preliminary_fixing_the_fit_did_not_take_asks_for_no_other_fit() {
        let (_dir, mut live) = live_curves(Date::from_ymd(2026, 12, 7).unwrap());
        let midnight = Some(time("2026-12-08T00:00:00Z"));
        let preliminary = published(1, "2026-12-07T11:05:00Z", true);
        live.fixings.publish(&[preliminary]).await.unwrap();
        let read_at = "2026-12-07T11:05:30Z";
        landed_projecting(
            &mut live,
            UpdateFrequency::Immediate {},
            read_at,
            term_sofr(),
        );
        let held_at = time("2026-12-07T11:06:00Z");
        live.note_held_fixings(held_at).await;
        assert_eq!(live.groups[&usd()].due, midnight);

        // Nor does a revision of it that is preliminary too.
        let revised = published(2, "2026-12-07T11:05:45Z", true);
        live.fixings.publish(&[revised]).await.unwrap();
        live.note_held_fixings(held_at).await;
        assert_eq!(live.groups[&usd()].due, midnight);

        let settled = published(3, "2026-12-07T11:06:00Z", false);
        live.fixings.publish(&[settled]).await.unwrap();
        live.note_held_fixings(held_at).await;
        assert_eq!(live.groups[&usd()].due, Some(held_at));
    }

    #[tokio::test]
    async fn a_fit_refused_for_a_fixing_is_made_again_once_one_it_may_read_is_held() {
        let missing = || CurveInstanceError::MissingFixings {
            missing: vec![term_sofr()],
            also_late: vec![],
        };
        let not_entitled = || CurveInstanceError::FixingsNotEntitled {
            not_entitled: vec![term_sofr()],
            also_late: vec![],
        };
        for (refusal, read_at, held_at) in [
            (missing(), "2026-12-07T12:00:00Z", "2026-12-07T12:01:00Z"),
            (
                not_entitled(),
                "2026-12-07T12:00:00Z",
                "2026-12-07T12:01:00Z",
            ),
            // One posted before its hour refuses the fit then, and is replaced then too.
            (
                not_entitled(),
                "2026-12-07T11:00:00Z",
                "2026-12-07T11:01:00Z",
            ),
        ] {
            let (read_at, held_at) = (time(read_at), time(held_at));
            let (_dir, mut live) = live_curves(Date::from_ymd(2026, 12, 7).unwrap());
            add_group(
                &mut live,
                usd(),
                group(UpdateFrequency::Immediate {}, &["D.OIS"]),
            );
            live.in_job.insert(usd());
            live.note(
                landed_build(&usd(), 0, read_at, Err(refusal.into())),
                read_at,
            );
            assert!(live.groups[&usd()]
                .built
                .as_ref()
                .unwrap()
                .curves()
                .is_none());

            let revision = |version, entitled| PublishedFixing {
                published_at: read_at,
                recorded_at: read_at,
                entitled,
                ..published(version, TERM_SOFR_DUE_AT, false)
            };
            live.fixings.publish(&[revision(1, false)]).await.unwrap();
            live.note_held_fixings(held_at).await;
            assert_ne!(live.groups[&usd()].due, Some(held_at));

            live.fixings.publish(&[revision(2, true)]).await.unwrap();
            live.note_held_fixings(held_at).await;
            assert_eq!(live.groups[&usd()].due, Some(held_at));
        }
    }

    #[tokio::test]
    async fn a_fit_that_could_not_read_fixings_keeps_the_last_build_and_is_tried_again() {
        let (_dir, mut live) = live_curves(Date::from_ymd(2026, 12, 7).unwrap());
        let first_read_at = "2026-12-07T11:00:00Z";
        landed_projecting(
            &mut live,
            UpdateFrequency::Immediate {},
            first_read_at,
            term_sofr(),
        );
        live.landed_at = None;
        live.in_job.insert(usd());
        let unread = SetCurvesError::FixingsUnavailable(TraitError::DatabaseError("closed".into()));
        let now = time("2026-12-07T11:05:01Z");
        let read_at = time("2026-12-07T11:05:00Z");
        live.note(landed_build(&usd(), 0, read_at, Err(unread)), now);
        let group = &live.groups[&usd()];
        assert_eq!(group.built.as_ref().unwrap().at, time(first_read_at));
        assert_eq!(group.due, Some(time("2026-12-07T11:05:02Z")));
        assert_eq!(live.landed_at, None, "nothing is valued again");
        assert!(live.in_job.is_empty());
    }

    #[tokio::test]
    async fn a_fit_for_a_selection_read_since_is_discarded_and_its_group_fits_again() {
        let (_dir, mut live) = live_curves(Date::from_ymd(2026, 12, 7).unwrap());
        let reselected_at = time("2026-12-07T10:00:00.500Z");
        let mut fitting = group(UpdateFrequency::Immediate {}, &["D.OIS"]);
        // The selection read since made every group due, and counted itself.
        fitting.due = Some(reselected_at);
        add_group(&mut live, usd(), fitting);
        live.in_job.insert(usd());
        live.selection_epoch = 1;
        let now = time("2026-12-07T10:00:01Z");

        live.note(landed(0, "2026-12-07T10:00:00Z"), now);
        let group = &live.groups[&usd()];
        assert!(
            group.built.is_none(),
            "a fit of the old selection is not read"
        );
        assert!(
            is_due(&live, &usd(), now),
            "it fits again for the selection read"
        );
        assert_eq!(live.landed_at, None);
    }

    #[tokio::test]
    async fn a_calibrated_group_is_refused_while_another_group_defines_a_curve_of_it() {
        let (_dir, mut live) = live_curves(Date::from_ymd(2026, 12, 7).unwrap());
        let now = time("2026-12-07T11:00:00Z");
        let calibrated: [(&str, &[&str]); 2] = [("EUR", &["EUR-FIXTURE"]), ("USD", &["D.OIS"])];
        assert!(live.select(Some(selection(&calibrated, &[])), now));
        for group in live.groups.values_mut() {
            group.built = Some(built(Some(Vec::new())));
        }
        let is_fitted = |live: &LiveCurves, group_id: &ReferenceDataId| {
            let group = &live.groups[group_id];
            !group.is_idle && group.built.as_ref().unwrap().curves().is_some()
        };

        // Each keeps its last fit while no other group defines its curves.
        let selected = selection(&calibrated, &[("GOV", &["D.GOV"])]);
        assert!(live.select(Some(selected), now));
        assert!(is_fitted(&live, &eur()) && is_fitted(&live, &usd()));

        // A capture restores its curves, so a group whose curve another defines loses its
        // last fit and waits for the selection. The other keeps its own.
        let selected = selection(&calibrated, &[("TWICE", &["EUR-FIXTURE"])]);
        assert!(live.select(Some(selected), now));
        assert!(!is_fitted(&live, &eur()));
        assert_eq!(live.groups[&eur()].due, None);
        assert!(is_fitted(&live, &usd()));
        assert!(matches!(
            live.builds().source(&CurveId::new("EUR-FIXTURE").unwrap()),
            CurveSource::Contested
        ));
    }

    #[tokio::test]
    async fn only_a_group_that_defines_a_required_curve_is_built() {
        let (_dir, mut live) = live_curves(Date::from_ymd(2026, 12, 7).unwrap());
        let now = time("2026-12-07T11:00:00Z");
        let due = |live: &LiveCurves| -> Vec<String> {
            let due = live.groups.iter().filter(|(_, group)| group.is_due(now));
            due.map(|(group_id, _)| group_id.to_string()).collect()
        };
        // The runtime requires a curve of USD and GOV, and none of CHF or SWAP.
        let calibrated: [(&str, &[&str]); 2] = [("USD", &["D.OIS", "P.SOFR"]), ("CHF", &["D.CHF"])];
        let native: [(&str, &[&str]); 2] = [("GOV", &["D.GOV"]), ("SWAP", &["D.SWAP"])];
        assert!(live.select(Some(selection(&calibrated, &native)), now));
        assert_eq!(due(&live), ["GOV", "USD"]);
        // No value one of the others reads asks for its build.
        for group in live.groups.values_mut() {
            group.input_changed(now);
        }
        assert_eq!(due(&live), ["GOV", "USD"]);
        // A stored curve that depends on a curve of CHF is not read: the set defines that
        // curve, so its stored records are not the runtime's.
        let stored = [record("D.CHF", 1, &[]), record("D.CHF.CSA", 1, &["D.CHF"])];
        for record in stored {
            live.store.save_recipe(&record).await.unwrap();
        }
        let tick = live.read(&ids(&["D.CHF.CSA"]), now, now).await.unwrap();
        assert!(tick.recipes.is_empty());

        // A curve two groups define is missing though one of them is not built, and the
        // group fitted with it is refused.
        let native: [(&str, &[&str]); 2] = [("GOV", &["D.GOV"]), ("SWAP", &["P.SOFR"])];
        assert!(live.select(Some(selection(&calibrated, &native)), now));
        assert_eq!(due(&live), ["GOV"]);
        let [discount, contested] = ids(&["D.OIS", "P.SOFR"]).try_into().unwrap();
        let builds = live.builds();
        assert!(matches!(builds.source(&discount), CurveSource::Missing));
        assert!(matches!(builds.source(&contested), CurveSource::Contested));
    }

    #[tokio::test]
    async fn a_tick_reads_each_groups_last_fit_and_a_failed_group_leaves_the_others() {
        let (_dir, mut live) = live_curves(Date::from_ymd(2026, 10, 2).unwrap());
        let now = time("2026-10-02T15:30:00Z");
        let both: [(&str, &[&str]); 2] = [("USD", &["USD-FIXTURE"]), ("EUR", &["EUR-FIXTURE"])];
        assert!(live.select(Some(selection(&both, &[])), now));
        let epoch = live.selection_epoch;
        live.in_job = BTreeSet::from([eur(), usd()]);
        let usd_capture = deposit_capture();
        let eur_capture = deposit_capture_of("EUR", "EUR-FIXTURE");
        let read_at = usd_capture.source_time;
        let required = ids(&["USD-FIXTURE", "EUR-FIXTURE"]);
        let is_read = |tick: &TickCurves, captures: &[&SharedCalibration]| {
            let read = tick.captures.values().map(|read| &read.calibrations[0]);
            tick.captures.len() == captures.len()
                && (read.zip(captures)).all(|(held, fit)| held.ptr_eq(fit))
        };

        // USD lands first: a tick reads its capture while EUR still fits.
        live.note(
            landed_fit(&usd(), epoch, read_at, captured(&usd_capture)),
            now,
        );
        let tick = live.read(&required, now, now).await.unwrap();
        assert!(is_read(&tick, &[&usd_capture]));
        live.note(
            landed_fit(&eur(), epoch, read_at, captured(&eur_capture)),
            now,
        );
        let tick = live.read(&required, now, now).await.unwrap();
        assert!(is_read(&tick, &[&eur_capture, &usd_capture]));

        // A later EUR fit leaves USD's capture as it was, shared.
        live.in_job.insert(eur());
        let refitted = deposit_capture_of("EUR", "EUR-FIXTURE");
        live.note(landed_fit(&eur(), epoch, read_at, captured(&refitted)), now);
        let tick = live.read(&required, now, now).await.unwrap();
        assert!(is_read(&tick, &[&refitted, &usd_capture]));
        // So does one that fails: only EUR's curve is missing.
        live.in_job.insert(eur());
        let failed = Err(SetCurvesError::Stopped);
        live.note(landed_build(&eur(), epoch, read_at, failed), now);
        let tick = live.read(&required, now, now).await.unwrap();
        assert!(is_read(&tick, &[&usd_capture]));

        // A capture the tick may not read is left out, and the other is read. It is noted
        // while ticks leave it out.
        let mut later = deposit_capture_of("EUR", "EUR-FIXTURE");
        later.make_mut().recorded_at = time("2026-10-03T00:00:01Z");
        live.groups.get_mut(&eur()).unwrap().built = fitted_group(&["EUR-FIXTURE"], &later).built;
        let mut request = curve_request(0);
        request.required_curves = required.clone();
        live.read_into(&mut request).await.unwrap();
        assert_eq!(captured_groups(&request), ["USD"]);
        let unreadable = (SourceId::new("EUR").unwrap(), CaptureOmission::Unreadable);
        assert_eq!(
            live.last_read.omitted_captures,
            BTreeMap::from([unreadable])
        );
        live.groups.get_mut(&eur()).unwrap().built =
            fitted_group(&["EUR-FIXTURE"], &eur_capture).built;
        live.read_into(&mut request).await.unwrap();
        assert_eq!(captured_groups(&request), ["EUR", "USD"]);
        assert!(live.last_read.omitted_captures.is_empty());
    }

    #[test]
    fn a_runtime_fits_only_on_its_settlement_date() {
        let today = Date::from_ymd(2026, 12, 7).unwrap();
        assert_eq!(outlived_settlement(today, today), None);
        // A runtime that settled yesterday prices bonds on yesterday's curves, which a
        // capture valued today is not.
        let yesterday = Date::from_ymd(2026, 12, 6).unwrap();
        let reason = outlived_settlement(yesterday, today).unwrap();
        assert!(reason.contains("settles on 2026-12-06"), "{reason}");
    }

    /// A sealed capture of the two-deposit discount curve `USD-FIXTURE`, fitted at 15:00
    /// on 2 October 2026 as group `USD`.
    fn deposit_capture() -> SharedCalibration {
        deposit_capture_of("USD", "USD-FIXTURE")
    }

    /// [`deposit_capture`], its curve named `curve_id` and fitted as group `group_id`.
    fn deposit_capture_of(group_id: &str, curve_id: &str) -> SharedCalibration {
        let inputs = serde_json::to_string(&super::calibration_fixture::runtime_inputs())
            .unwrap()
            .replace("USD-FIXTURE", curve_id);
        let inputs = serde_json::from_str(&inputs).unwrap();
        let at = time("2026-10-02T15:00:00Z");
        let record = convex_ports::calibration::SnapshotCalibration {
            schema_version: 1,
            graph_id: SourceId::new(group_id).unwrap(),
            version: Version::new(1).unwrap(),
            source_time: at,
            recorded_at: at,
            source: SourceId::new("DESK").unwrap(),
            model_id: ModelId::new("curve-definitions-v1").unwrap(),
            input_versions: Vec::new(),
            quality: DataQuality::Valid,
            max_age_ms: 86_400_000,
            curves: vec![convex_ports::calibration::CalibrationCurvePin {
                curve_id: CurveId::new(curve_id).unwrap(),
                definition_version: "deposits.v1".into(),
                version: Version::new(1).unwrap(),
            }],
            upstream_curves: vec![],
            inputs,
            expected: serde_json::json!({}),
        };
        crate::calibration_replay::capture_calibration(record, at, at).unwrap()
    }

    /// A group defining `curves` whose last fit is `capture`.
    fn fitted_group(curves: &[&str], capture: &SharedCalibration) -> Group {
        let mut fitted = group(UpdateFrequency::Immediate {}, curves);
        fitted.built = Some(built_at(capture.source_time, Some(captured(capture))));
        fitted
    }

    #[test]
    fn a_group_keeps_its_build_for_the_same_curves_and_its_capture_while_calibrated() {
        let capture = deposit_capture();
        let both = ["USD-FIXTURE", "P.SOFR"];
        let fitted = || fitted_group(&both, &capture);
        let keeps = |group: Group, form: &str, curves: &[&str], reads: &[(&str, &str)]| {
            group
                .kept_build(&in_force("USD", form, curves, reads))
                .is_some()
        };
        assert!(keeps(fitted(), "calibrated", &both, &[]));
        // A group that drops a curve, that depends on another group now, or that becomes
        // native while its last fit still runs, keeps no capture: its curves are read as
        // stored until it is built again.
        assert!(!keeps(fitted(), "calibrated", &["USD-FIXTURE"], &[]));
        assert!(!keeps(fitted(), "calibrated", &both, &[("EUR", "D.ESTR")]));
        assert!(!keeps(fitted(), "nodes", &both, &[]));
        // A native build is read until a group that becomes calibrated lands its first fit.
        let mut native = group(UpdateFrequency::Immediate {}, &["USD-FIXTURE"]);
        native.built = Some(built(Some(Vec::new())));
        assert!(keeps(native, "calibrated", &["USD-FIXTURE"], &[]));
    }

    /// Group `group_id` in force: `curves` of `form`, the first reading each curve of `reads`,
    /// which comes after the group that defines it.
    fn in_force(
        group_id: &str,
        form: &str,
        curves: &[&str],
        reads: &[(&str, &str)],
    ) -> GroupInForce {
        let curves: Vec<_> = curves.iter().map(|curve_id| (*curve_id, form)).collect();
        in_force_of_forms(group_id, &curves, reads)
    }

    /// [`in_force`], with each curve's own form.
    fn in_force_of_forms(
        group_id: &str,
        curves: &[(&str, &str)],
        reads: &[(&str, &str)],
    ) -> GroupInForce {
        let effective = |mut definition: serde_json::Value| {
            definition["effective"] = serde_json::json!({"from": "2025-01-01T00:00:00Z"});
            definition["provenance"] =
                serde_json::json!({"source": "fixture", "evidence_reference": "live-curves"});
            definition
        };
        let (depends_on, read): (Vec<&str>, Vec<&str>) = reads.iter().copied().unzip();
        let mut read = Some(read);
        let definitions = curves.iter().map(|(curve_id, form)| {
            let definition = effective(serde_json::json!({
                "curve_id": curve_id, "currency": "USD", "form": {"kind": form},
                "construction": {}, "nodes": [], "depends_on": read.take().unwrap_or_default(),
            }));
            serde_json::from_value(definition).unwrap()
        });
        let definitions = definitions.collect();
        let curve_ids: Vec<&str> = curves.iter().map(|(curve_id, _)| *curve_id).collect();
        let group = effective(serde_json::json!({
            "group_id": group_id, "curves": curve_ids, "depends_on": depends_on,
        }));
        GroupInForce::of(serde_json::from_value(group).unwrap(), definitions)
    }

    /// A selection of the groups `calibrated` and `native`, each its ID and its curves, as
    /// read for [`REQUIRED`].
    fn selection(calibrated: &[(&str, &[&str])], native: &[(&str, &[&str])]) -> Selection {
        let calibrated = calibrated.iter().map(|group| (group, "calibrated"));
        let native = native.iter().map(|group| (group, "nodes"));
        let groups = calibrated
            .chain(native)
            .map(|((group_id, curves), form)| in_force(group_id, form, curves, &[]));
        selection_of(groups.collect())
    }

    /// A selection of `groups`, as read for [`REQUIRED`].
    fn selection_of(groups: Vec<GroupInForce>) -> Selection {
        let groups: BTreeMap<_, _> = groups
            .into_iter()
            .map(|group| (group.group_id().clone(), Arc::new(group)))
            .collect();
        let required = ids(&REQUIRED).into_iter().collect();
        let references = groups_to_build(&groups, &required).into_keys();
        let references = references.map(|id| (id.clone(), Arc::default())).collect();
        Selection {
            references,
            chains: ChainSelection {
                groups,
                groups_not_in_force: BTreeSet::new(),
                chains: BTreeMap::new(),
                conflicting: BTreeSet::new(),
                rules: RulesInForce::default(),
            },
            overrides: BTreeMap::new(),
        }
    }

    #[tokio::test]
    async fn a_group_that_turns_native_while_it_fits_leaves_the_fitted_groups_capture_to_ticks() {
        let (_dir, mut live) = live_curves(Date::from_ymd(2026, 10, 2).unwrap());
        let at = time("2026-10-02T15:30:00Z");
        let aaa = ReferenceDataId::new("AAA").unwrap();
        // USD has fitted USD-FIXTURE once and fits it again when the set changes.
        assert!(live.select(Some(selection(&[("USD", &["USD-FIXTURE"])], &[])), at));
        let usd_epoch = live.selection_epoch;
        let usd_capture = deposit_capture();
        live.groups.get_mut(&usd()).unwrap().built =
            fitted_group(&["USD-FIXTURE"], &usd_capture).built;
        live.in_job.insert(usd());

        // USD turns native, and AAA is fitted now.
        let changed = selection(&[("AAA", &["EUR-FIXTURE"])], &[("USD", &["USD-FIXTURE"])]);
        assert!(live.select(Some(changed), at));
        assert!(!live.groups[&aaa].is_idle);
        let aaa_capture = deposit_capture_of("AAA", "EUR-FIXTURE");
        let read_at = aaa_capture.source_time;
        let aaa_fit = landed_fit(&aaa, live.selection_epoch, read_at, captured(&aaa_capture));
        live.note(aaa_fit, at);

        // A tick reading USD's curve first reads it as stored, and AAA's from its capture.
        let required = ids(&["USD-FIXTURE", "EUR-FIXTURE"]);
        let tick = live.read(&required, at, at).await.unwrap();
        assert!(capture_read(&tick).ptr_eq(&aaa_capture));
        assert!(live.groups[&usd()].built.is_none());

        // USD's fit landing for the earlier selection changes neither.
        let stale = landed_fit(&usd(), usd_epoch, read_at, captured(&usd_capture));
        live.note(stale, at);
        let tick = live.read(&required, at, at).await.unwrap();
        assert!(capture_read(&tick).ptr_eq(&aaa_capture));
        assert!(live.groups[&usd()].built.is_none());
        assert!(live.in_job.is_empty());
    }

    #[tokio::test]
    async fn a_fit_landing_after_midnight_is_valued_at_its_read_before_the_next_date_refuses_it() {
        let (_dir, mut live) = live_curves(Date::from_ymd(2026, 12, 7).unwrap());
        let selected = selection(&[("USD", &["D.OIS"])], &[]);
        assert!(live.select(Some(selected), time("2026-12-07T23:00:00Z")));
        let now = time("2026-12-08T00:00:01Z");
        live.reread_at = Some(time("2026-12-08T01:00:00Z"));
        live.observations = Arc::new(read_values(now, BTreeMap::new()));
        live.in_job.insert(usd());
        let fit_read_at = time("2026-12-07T23:59:59Z");
        live.note(landed(live.selection_epoch, "2026-12-07T23:59:59Z"), now);
        let is_fitted = |live: &LiveCurves| {
            live.groups[&usd()]
                .built
                .as_ref()
                .unwrap()
                .curves()
                .is_some()
        };

        // The fit is valued first, at its read on 7 December.
        assert_eq!(live.build_due(now).await.unwrap(), Some(fit_read_at));
        assert!(is_fitted(&live));
        // Then the build on 8 December refuses the group: the runtime settled the day before.
        assert_eq!(live.build_due(now).await.unwrap(), Some(now));
        assert!(!is_fitted(&live));
    }

    fn eurusd() -> ReferenceDataId {
        ReferenceDataId::new("EURUSD").unwrap()
    }

    /// A late fixing's index and date, and what stands in for it.
    type ListedFixing = (String, String, Option<crate::FixingStandIn>);

    /// The fixing of `index_id` on `date` as a group lists it.
    fn late(index_id: &str, date: &str, stand_in: Option<crate::FixingStandIn>) -> ListedFixing {
        (index_id.to_owned(), date.to_owned(), stand_in)
    }

    /// Curve groups in a Live set, quoted at 09:55 on 7 October 2026.
    struct QuotedLive {
        _dir: tempfile::TempDir,
        live: LiveCurves,
        signals: CurveSignals,
        rates: Rates,
    }

    impl QuotedLive {
        /// [`eurusd_groups`], for a runtime that settles on `settlement` and requires the EUR
        /// curve under USD collateral alone.
        async fn linked(settlement: Date) -> Self {
            let mut rates = Rates::new();
            with_eurusd(&mut rates);
            Self::new(settlement, rates, eurusd_groups().into(), &["D.EURUSD"]).await
        }

        /// `groups` quoted at `rates`, for a runtime that settles on `settlement` and requires
        /// the curves `required`.
        async fn new(
            settlement: Date,
            mut rates: Rates,
            groups: Vec<GroupOfCurves>,
            required: &[&str],
        ) -> Self {
            let (dir, mut live, signals) = live_curves_and_signals(settlement);
            live.plan.required = ids(required).into_iter().collect();
            for value in rates.values.values_mut() {
                value.source_time = time("2026-10-07T09:55:00Z");
            }
            let changes = linked_first_versions(&rates, groups);
            let reference = live.reference.as_ref();
            commit(reference, "groups", changes, "2026-10-01T00:00:00Z").await;
            Self {
                _dir: dir,
                live,
                signals,
                rates,
            }
        }

        /// A runtime that settles on `settlement` and builds a SOFR curve on the two SR3 contracts
        /// from September 2026. It reads the SOFR index in `rates`, and holds each daily rate
        /// from the first contract's start to `held_to`.
        async fn strip(settlement: Date, mut rates: Rates, held_to: &str) -> Self {
            let curves = sofr_group(sr3_nodes(&mut rates, 2));
            let strip = Self::new(settlement, rates, vec![("USD", curves, &[])], &["D.OIS"]).await;
            let held = daily_sofr_fixings("2026-09-16", held_to);
            strip.live.fixings.publish(&held).await.unwrap();
            strip
        }

        /// Commit `change` as `id` at `at`, when nothing is due, and build what the runtime then
        /// asks for: the groups built.
        async fn build_on_commit(
            &mut self,
            id: &str,
            change: MasterChange,
            at: &str,
        ) -> Vec<String> {
            let now = time(at);
            assert!(self.live.next_due(now) > now);
            let committed = commit(self.live.reference.as_ref(), id, vec![change], at).await;
            self.live.note(committed, now);
            self.build(now).await
        }

        /// Quote `key` at `value`, or take its quote away, and tell the runtime at `now`.
        fn quote(&mut self, key: &str, value: Option<&str>, now: UtcTimestamp) {
            let key = MarketDataKey::new(key).unwrap();
            let mid = value.map(|v| convex_core::contracts::ExactDecimal::parse(v).unwrap());
            self.rates.values.get_mut(&key).unwrap().mid = mid;
            let notice = Arc::from([key]);
            self.live.note(CurveSignal::Observations(notice), now);
        }

        /// Start what is due at `now` on the quotes as they stand: the groups it builds.
        async fn start(&mut self, now: UtcTimestamp) -> Vec<String> {
            let mut quoted = self.rates.values.clone();
            quoted.retain(|_, value| value.mid.is_some());
            self.live.observations = Arc::new(read_values(now, quoted));
            assert_eq!(self.live.next_due(now), now);
            self.live.build_due(now).await.unwrap();
            let is_building = |(_, group): &(&ReferenceDataId, &Group)| group.due.is_none();
            let building = self.live.groups.iter().filter(is_building);
            building.map(|(group_id, _)| group_id.to_string()).collect()
        }

        /// The job in flight, once it is done.
        async fn job(&mut self) -> LandedJob {
            match self.signals.next().await {
                CurveSignal::Landed(job) => *job,
                _ => unreachable!("only a job signals"),
            }
        }

        /// Build what is due at `now`, and land it: the groups built.
        async fn build(&mut self, now: UtcTimestamp) -> Vec<String> {
            let built = self.start(now).await;
            let job = self.job().await;
            self.live.note(CurveSignal::Landed(Box::new(job)), now);
            assert_eq!(self.live.build_due(now).await.unwrap(), Some(now));
            built
        }

        /// [`Self::build_on_commit`] of the desk's override of `target` as `value`.
        async fn override_with(
            &mut self,
            target: OverrideTarget,
            value: &str,
            at: &str,
        ) -> Vec<String> {
            let change = first_override(desk_override(target, value));
            self.build_on_commit("override", change, at).await
        }

        /// `change`, an override no one has set, tried at `at`.
        async fn trial(&self, change: MarketOverride, at: &str) -> OverrideTrial {
            let reference = self.live.reference.as_ref();
            let fixings = Some(self.live.fixings.as_ref());
            let builds = Arc::new(self.live.builds());
            let trial = builds.trial(change, time(at), reference, fixings).await;
            trial.unwrap()
        }

        /// Group `group_id` of the view at `known_at`.
        fn group(&self, group_id: &ReferenceDataId, known_at: &str) -> LiveCurveGroup {
            let view = self.live.builds().live_curve_groups(time(known_at));
            let mut groups = view.groups.into_iter();
            groups
                .find(|group| group.curve_group_id == *group_id)
                .unwrap()
        }

        /// The late fixings the groups list at `known_at`.
        fn late_fixings(&self, known_at: &str) -> Vec<ListedFixing> {
            let late = self.live.late_fixings(time(known_at));
            late.map(|f| {
                let date = f.observation_date.date().to_string();
                (f.index_id.as_str().to_owned(), date, f.stand_in)
            })
            .collect()
        }

        fn curves(&self, group_id: &ReferenceDataId) -> Option<&CurveInstances> {
            let built = self.live.groups[group_id].built.as_ref()?;
            built.curves().map(Arc::as_ref)
        }

        /// The captures of `USD`, `EUR` and `EURUSD`.
        fn captures(&self) -> [Option<SharedCalibration>; 3] {
            [usd(), eur(), eurusd()]
                .map(|group_id| self.curves(&group_id).map(only_capture).cloned())
        }
    }

    fn curve<'a>(group: &'a LiveCurveGroup, curve_id: &str) -> &'a LiveCurve {
        let mut curves = group.curves.iter();
        curves
            .find(|curve| curve.curve_id.as_str() == curve_id)
            .unwrap()
    }

    /// Node `label` of `curve`.
    fn node<'a>(curve: &'a LiveCurve, label: &str) -> &'a LiveCurveNode {
        let mut nodes = curve.nodes.iter();
        nodes
            .find(|node| node.input.label.as_str() == label)
            .unwrap()
    }

    fn value(quote: Option<ExactDecimal>) -> f64 {
        quote.unwrap().to_model().unwrap().get()
    }

    /// The group's status as a reply gives it, and why.
    fn status(group: &LiveCurveGroup) -> (String, String) {
        let status = serde_json::to_value(&group.status).unwrap();
        let text = |name: &str| status[name].as_str().unwrap_or_default().to_owned();
        (text("status"), text("reason"))
    }

    /// Each curve of a fitted group shows its nodes' quotes, which the fit gives back, and its
    /// rates at each node and every quarter of a year, which agree with each other.
    #[tokio::test]
    async fn a_fitted_group_shows_its_quotes_and_its_rates() {
        let mut linked = QuotedLive::linked(Date::from_ymd(2026, 10, 7).unwrap()).await;
        let opened_at = "2026-10-07T10:00:00Z";
        linked.build(time(opened_at)).await;
        let view = linked.live.builds().live_curve_groups(time(opened_at));
        assert_eq!(view.set_id.as_ref().unwrap().as_str(), "DESK");
        let group_ids = view
            .groups
            .iter()
            .map(|group| group.curve_group_id.as_str());
        assert_eq!(group_ids.collect::<Vec<_>>(), ["EUR", "EURUSD", "USD"]);
        let mut repriced_count = 0;
        for group in &view.groups {
            assert_eq!(group.status, CurveGroupStatus::Built);
            assert_eq!(group.values_read_at, Some(time(opened_at)));
            let capture = only_capture(linked.curves(&group.curve_group_id).unwrap());
            for curve in &group.curves {
                let pin = capture.curve_pin(curve.curve_id.as_str()).unwrap();
                let built = curve.built.as_ref().unwrap();
                assert_eq!(built.version, pin.version);
                assert_eq!(built.quality, capture.quality);
                assert!(!curve.is_contested && curve.shift.is_none());

                let tenors: Vec<f64> = built.rates.iter().map(|rates| rates.tenor).collect();
                assert!(tenors.is_sorted_by(|a, b| a < b));
                assert!(
                    tenors.contains(&0.25) && tenors.contains(&1.0),
                    "{tenors:?}"
                );
                for rates in &built.rates {
                    let discounted = (-rates.zero_rate * rates.tenor).exp();
                    assert!((discounted - rates.discount_factor).abs() < 1e-12);
                }
                let at = |tenor| {
                    let mut rates = built.rates.iter();
                    rates.find(|rates| rates.tenor == tenor).unwrap()
                };
                let growth = at(0.5).discount_factor / at(0.75).discount_factor;
                let forward = at(0.5).forward_rate_3m.unwrap();
                assert!((forward - (growth - 1.0) / 0.25).abs() < 1e-12);

                for node in &curve.nodes {
                    let input = &node.input;
                    assert_eq!(input.omission, None);
                    assert_eq!(input.quote, input.observed.as_ref().unwrap().mid);
                    // A spot has no pillar of its own.
                    let Some(repriced) = node.repriced_quote else {
                        assert_eq!((input.label.as_str(), node.tenor), ("SPOT", None));
                        continue;
                    };
                    assert!((repriced - value(input.quote)).abs() < 1e-7);
                    assert!(node.pillar_date.is_some());
                    assert!(tenors.contains(&node.tenor.unwrap()));
                    repriced_count += 1;
                }
            }
        }
        // Three of each OIS curve, and the forwards and basis swaps of the one under USD.
        assert_eq!(repriced_count, 10);
    }

    /// A value the curve cannot be fitted on fails its group, and the ones built on it. Each
    /// still lists its instruments, the overridden one beside its source's value, until the
    /// next build that succeeds.
    #[tokio::test]
    async fn a_group_an_override_breaks_still_lists_its_instruments() {
        let mut linked = QuotedLive::linked(Date::from_ymd(2026, 10, 7).unwrap()).await;
        linked.build(time("2026-10-07T10:00:00Z")).await;
        // An override changes the selection, so every group is built again.
        let read_at = "2026-10-07T10:00:05Z";
        let built = linked.override_with(sofr("1Y"), "5", read_at).await;
        assert_eq!(built, ["EUR", "EURUSD", "USD"]);

        let group = linked.group(&usd(), read_at);
        let (state, reason) = status(&group);
        assert_eq!(state, "failed");
        assert!(
            reason.contains("curve D.OIS cannot be fitted to 1Y: no zero rate from"),
            "{reason}"
        );
        assert_eq!(group.values_read_at, Some(time(read_at)));
        let discount = curve(&group, "D.OIS");
        assert_eq!(discount.built, None);
        assert_eq!(discount.nodes.len(), 3);
        for LiveCurveNode {
            input,
            pillar_date,
            repriced_quote,
            ..
        } in &discount.nodes
        {
            let is_overridden = input.label.as_str() == "1Y";
            let own = input.observed.as_ref().unwrap().mid.unwrap();
            let held = input.override_in_force.as_ref();
            assert_eq!(held.is_some(), is_overridden);
            let read = held.map_or(own, |held| ExactDecimal::new(held.definition.value.value));
            assert_eq!(input.quote, Some(read));
            assert_eq!(read == own, !is_overridden);
            assert_eq!(input.omission, None);
            assert!(pillar_date.is_some() && repriced_quote.is_none());
        }
        // The group on it fails for it, and the one that is not keeps its curves.
        let above = linked.group(&eurusd(), read_at);
        let (state, reason) = status(&above);
        assert_eq!(state, "failed");
        assert!(reason.contains("USD"), "{reason}");
        assert_eq!(above.curves[0].nodes.len(), 5);
        assert_eq!(
            linked.group(&eur(), read_at).status,
            CurveGroupStatus::Built
        );

        // The override's interval ends at 21:00.
        let ended_at = "2026-10-07T21:00:00Z";
        for quote in linked.rates.values.values_mut() {
            quote.source_time = time("2026-10-07T20:59:00Z");
        }
        linked.build(time(ended_at)).await;
        let group = linked.group(&usd(), ended_at);
        assert_eq!(group.status, CurveGroupStatus::Built);
        let discount = curve(&group, "D.OIS");
        assert!(discount.built.is_some());
        assert_eq!(node(discount, "1Y").input.override_in_force, None);
    }

    /// The desk's override of `target` as the decimal rate `value`.
    fn desk_override(target: OverrideTarget, value: &str) -> MarketOverride {
        let (_, held) = override_in_force(target, value, QuoteUnit::DecimalRate);
        held.definition
    }

    /// `change`, the first override of its target.
    fn first_override(change: MarketOverride) -> MasterChange {
        MasterChange {
            expected_version: None,
            definition: MasterDefinition::MarketOverride(Box::new(change)),
        }
    }

    /// The SOFR swap of `tenor`'s rate.
    fn sofr(tenor: &str) -> OverrideTarget {
        let key = format!("ois:USD.SOFR:{tenor}");
        OverrideTarget::Observation {
            market_data_key: MarketDataKey::new(key).unwrap(),
        }
    }

    /// What each group of `trial` is without the override and with it, by ID.
    fn tried(trial: &OverrideTrial) -> Vec<(String, String, String)> {
        let groups = trial.groups();
        let state = |group: &LiveCurveGroup| status(group).0;
        let tried = groups.iter().map(|group| {
            let group_id = group.before.curve_group_id.to_string();
            (group_id, state(&group.before), state(&group.after))
        });
        tried.collect()
    }

    /// USD and EURUSD on it, each `before` without the override and `after` with it.
    fn both(before: &str, after: &str) -> [(String, String, String); 2] {
        ["USD", "EURUSD"].map(|id| (id.to_owned(), before.to_owned(), after.to_owned()))
    }

    /// Each curve's rates, by curve.
    fn drawn(group: &LiveCurveGroup) -> Vec<(CurveId, Vec<crate::CurveRates>)> {
        let curves = group.curves.iter();
        curves
            .map(|curve| (curve.curve_id.clone(), curve.built.clone().unwrap().rates))
            .collect()
    }

    /// A trial builds the groups an override moves, a group after the one it depends on, as the
    /// runtime builds them once it is set. Until then the runtime reads none of it.
    #[tokio::test]
    async fn a_trial_builds_what_the_override_would_and_the_runtime_reads_none_of_it() {
        let mut linked = QuotedLive::linked(Date::from_ymd(2026, 10, 7).unwrap()).await;
        let opened_at = "2026-10-07T10:00:00Z";
        linked.build(time(opened_at)).await;
        let open = [usd(), eurusd()].map(|group_id| linked.group(&group_id, opened_at));

        let trial = linked
            .trial(desk_override(sofr("1Y"), "0.05"), opened_at)
            .await;
        assert_eq!(trial.broken_group(), None);
        assert_eq!(
            tried(&trial),
            both("built", "built"),
            "EUR does not read it"
        );
        let groups = trial.groups();
        for (group, open) in groups.iter().zip(&open) {
            assert_eq!(group.before, *open);
            assert_ne!(drawn(&group.after), drawn(open));
        }
        let moved = node(curve(&groups[0].after, "D.OIS"), "1Y");
        let held = moved.input.override_in_force.as_ref().unwrap();
        assert_eq!(held.version, Version::FIRST);
        assert_eq!(value(moved.input.quote), 0.05);
        assert!((moved.repriced_quote.unwrap() - 0.05).abs() < 1e-7);
        for (group, open) in [usd(), eurusd()].iter().zip(&open) {
            assert_eq!(linked.group(group, opened_at), *open);
        }

        let set_at = "2026-10-07T10:00:05Z";
        linked.override_with(sofr("1Y"), "0.05", set_at).await;
        for group in groups {
            let set = linked.group(&group.after.curve_group_id, set_at);
            assert_eq!(drawn(&set), drawn(&group.after));
        }
    }

    /// Each group is tried on the values it read itself, where those linked were last built at
    /// different reads: an override at the value already read moves no curve of either.
    #[tokio::test]
    async fn a_trial_reads_what_each_groups_last_build_read() {
        let mut linked = QuotedLive::linked(Date::from_ymd(2026, 10, 7).unwrap()).await;
        let opened_at = "2026-10-07T10:00:00Z";
        linked.build(time(opened_at)).await;
        let fx_at = "2026-10-07T10:05:00Z";
        linked.quote("fx_spot:EURUSD", Some("1.11"), time(fx_at));
        assert_eq!(linked.build(time(fx_at)).await, ["EURUSD"]);

        let key = MarketDataKey::new("ois:USD.SOFR:1Y").unwrap();
        let read = linked.rates.values[&key].mid.as_ref().unwrap();
        let read = read.decimal().to_string();
        let trial = linked.trial(desk_override(sofr("1Y"), &read), fx_at).await;
        assert_eq!(tried(&trial), both("built", "built"));
        let groups = trial.groups();
        for (group, read_at) in groups.iter().zip([opened_at, fx_at]) {
            assert_eq!(drawn(&group.before), drawn(&group.after));
            assert_eq!(group.before.values_read_at, Some(time(read_at)));
            assert_eq!(group.after.values_read_at, Some(time(read_at)));
        }
    }

    /// An override that would take a group's curves away breaks it, and names the instrument
    /// the fit stopped at. One of a group that has none already breaks nothing, so that a
    /// broken curve can be repaired one value at a time.
    #[tokio::test]
    async fn an_override_breaks_only_a_group_that_is_built_without_it() {
        let mut linked = QuotedLive::linked(Date::from_ymd(2026, 10, 7).unwrap()).await;
        let opened_at = "2026-10-07T10:00:00Z";
        linked.build(time(opened_at)).await;
        let trial = linked
            .trial(desk_override(sofr("1Y"), "5"), opened_at)
            .await;
        let broken = trial.broken_group().unwrap();
        assert_eq!(broken.curve_group_id, usd());
        let reason = broken.to_string();
        assert!(
            reason.contains("curve D.OIS cannot be fitted to 1Y: no zero rate from"),
            "{reason}"
        );
        assert_eq!(tried(&trial), both("built", "failed"));
        let after = &trial.groups()[0].after;
        assert_eq!(curve(after, "D.OIS").nodes.len(), 3);

        // Two quotes go wrong: the first put right leaves the curve broken, and is taken.
        let broken_at = "2026-10-07T10:01:00Z";
        for tenor in ["1Y", "2Y"] {
            linked.quote(&format!("ois:USD.SOFR:{tenor}"), Some("5"), time(broken_at));
        }
        linked.build(time(broken_at)).await;
        let trial = linked
            .trial(desk_override(sofr("1Y"), "0.04"), broken_at)
            .await;
        assert_eq!(trial.broken_group(), None);
        assert_eq!(tried(&trial), both("failed", "failed"));

        // The second is tried with the first in force, though no build has read that one yet.
        let first = first_override(desk_override(sofr("1Y"), "0.04"));
        let reference = linked.live.reference.as_ref();
        commit(reference, "first", vec![first], broken_at).await;
        let trial = linked
            .trial(desk_override(sofr("2Y"), "0.04"), broken_at)
            .await;
        assert_eq!(tried(&trial), both("failed", "built"));
    }

    /// An override no curve the runtime built takes moves no group: one in another set, in
    /// another unit, of a node its curve does not have, of a curve that is not shifted, or of a
    /// group not built yet.
    #[tokio::test]
    async fn an_override_no_built_curve_takes_moves_no_group() {
        let mut linked = QuotedLive::linked(Date::from_ymd(2026, 10, 7).unwrap()).await;
        let opened_at = "2026-10-07T10:00:00Z";
        let node_of = |label: &str| OverrideTarget::CurveNode {
            curve_id: CurveId::new("D.OIS").unwrap(),
            label: ReferenceDataId::new(label).unwrap(),
        };
        let change = |target, unit| override_in_force(target, "0.04", unit).1.definition;
        let taken = change(node_of("1Y"), QuoteUnit::DecimalRate);
        let trial = linked.trial(taken.clone(), opened_at).await;
        assert_eq!(tried(&trial), [], "no group is built yet");

        linked.build(time(opened_at)).await;
        let trial = linked.trial(taken.clone(), opened_at).await;
        assert_eq!(tried(&trial).len(), 2);
        let shift = OverrideTarget::CurveShift {
            curve_id: CurveId::new("D.OIS").unwrap(),
        };
        let other_set = MarketOverride {
            set_id: ReferenceDataId::new("CONTROL").unwrap(),
            ..taken
        };
        for (untaken, why) in [
            (other_set, "another set"),
            (
                change(node_of("1Y"), QuoteUnit::PercentRate),
                "another unit",
            ),
            (
                change(node_of("3Y"), QuoteUnit::DecimalRate),
                "no such node",
            ),
            (change(shift, QuoteUnit::SpreadBasisPoints), "not shifted"),
        ] {
            let trial = linked.trial(untaken, opened_at).await;
            assert_eq!(tried(&trial), [], "{why}");
            assert_eq!(trial.broken_group(), None, "{why}");
        }
    }

    /// A required node with no value fails its group before any node is placed. The group
    /// names the node, and lists the others.
    #[tokio::test]
    async fn a_group_with_an_unusable_quote_names_it_and_lists_the_others() {
        let mut linked = QuotedLive::linked(Date::from_ymd(2026, 10, 7).unwrap()).await;
        let opened_at = "2026-10-07T10:00:00Z";
        linked.build(time(opened_at)).await;
        let key = "xccy_basis:EURUSD/EUR.ESTR:2Y";
        let now = "2026-10-07T10:00:05Z";
        linked.quote(key, None, time(now));
        assert_eq!(linked.build(time(now)).await, ["EURUSD"]);
        let group = linked.group(&eurusd(), now);
        let (state, reason) = status(&group);
        assert_eq!(state, "failed");
        assert!(reason.contains(key), "{reason}");
        let nodes = &group.curves[0].nodes;
        let omitted = nodes.iter().filter_map(|node| {
            let omission = node.input.omission.clone()?;
            Some((node.input.label.as_str(), omission))
        });
        let market_data_key = MarketDataKey::new(key).unwrap();
        let no_value = NodeOmission::NoValue { market_data_key };
        assert_eq!(omitted.collect::<Vec<_>>(), [("2Y", no_value)]);
        assert_eq!(nodes.len(), 5);
        assert!(nodes.iter().all(|node| node.pillar_date.is_none()));
        let quoted = nodes.iter().filter(|node| node.input.quote.is_some());
        assert_eq!(quoted.count(), 4);

        // So does one whose value may not be read.
        let now = "2026-10-07T10:00:10Z";
        linked.quote(key, Some("-10"), time(now));
        let held = linked
            .rates
            .values
            .get_mut(&MarketDataKey::new(key).unwrap());
        held.unwrap().quality = DataQuality::Invalid;
        linked.build(time(now)).await;
        let group = linked.group(&eurusd(), now);
        let (_, reason) = status(&group);
        let refused = node(&group.curves[0], "2Y");
        assert_eq!(
            refused.input.omission,
            Some(NodeOmission::Refused { reason })
        );
        assert!(refused.input.observed.is_some());
    }

    /// An optional node that has no value, and one too near another, are left out of the curve,
    /// each with its reason, and the value the clash left out is still shown.
    #[tokio::test]
    async fn a_curve_shows_why_it_left_each_node_out() {
        let mut curves = sofr_and_estr_group(&[1, 2, 5]);
        curves.truncate(2);
        let [_, two_year, five_year] = curves[0].nodes.as_mut_slice() else {
            unreachable!("three nodes")
        };
        two_year.clash = Some(ClashPolicy {
            min_gap_days: 400,
            drop: ClashDrop::ThisNode,
        });
        five_year.required = false;
        let market_data_key = five_year.market_data_key.clone();
        let mut rates = Rates::new();
        rates.values.get_mut(&market_data_key).unwrap().mid = None;
        let settlement = Date::from_ymd(2026, 10, 7).unwrap();
        let groups = vec![("USD", curves, &[][..])];
        let mut live = QuotedLive::new(settlement, rates, groups, &["D.OIS"]).await;
        let now = "2026-10-07T10:00:00Z";
        live.build(time(now)).await;

        let group = live.group(&usd(), now);
        assert_eq!(group.status, CurveGroupStatus::Built);
        let nodes = &group.curves[0].nodes;
        let omissions = nodes.iter().map(|node| node.input.omission.clone());
        let expected = [
            None,
            Some(NodeOmission::PillarClash),
            Some(NodeOmission::NoValue { market_data_key }),
        ];
        assert_eq!(omissions.collect::<Vec<_>>(), expected);
        let two_year = node(&group.curves[0], "2Y");
        assert!(two_year.input.observed.as_ref().unwrap().mid.is_some());
        assert_eq!(two_year.input.quote, None);
        assert_eq!(two_year.repriced_quote, None);
        assert!(two_year.pillar_date.is_some() && two_year.tenor.is_some());
    }

    /// A strip shows each contract's price beside the convexity it is adjusted by, and why it
    /// left a contract out.
    #[tokio::test]
    async fn a_strip_shows_its_convexities_and_the_contract_it_dropped() {
        let settlement = Date::from_ymd(2026, 12, 17).unwrap();
        let mut strip = QuotedLive::strip(settlement, rates_with_noon_sofr(), "2026-12-14").await;
        let evening = "2026-12-15T23:59:30Z";
        strip.build(time(evening)).await;
        let curves = strip.group(&usd(), evening).curves;
        for LiveCurveNode {
            input,
            repriced_quote,
            ..
        } in &curves[0].nodes
        {
            assert_eq!(input.omission, None);
            let convexity = input.convexity.as_ref().unwrap();
            let held = convexity.observed.as_ref().unwrap().mid.unwrap();
            assert_eq!(held, ExactDecimal::parse("0.00001").unwrap());
            assert_eq!(input.quote, ExactDecimal::parse("96.38").ok());
            assert!(
                (repriced_quote.unwrap() - 96.38).abs() < 1e-5,
                "{repriced_quote:?}"
            );
        }

        let midnight = "2026-12-16T00:00:00Z";
        strip.build(time(midnight)).await;
        let curves = strip.group(&usd(), midnight).curves;
        let omissions = curves[0].nodes.iter().map(|node| &node.input.omission);
        let expected = [&Some(NodeOmission::ContractEnded), &None];
        assert_eq!(omissions.collect::<Vec<_>>(), expected);
        assert_eq!(curves[0].nodes[0].repriced_quote, None);
    }

    /// A native curve that two groups define is built by each, and read from neither: each
    /// group shows it as contested, with what it read.
    #[tokio::test]
    async fn a_curve_two_groups_define_is_shown_as_contested() {
        let curve = money_market_curve();
        let curve_id = curve.curve_id.clone();
        let settlement = Date::from_ymd(2026, 10, 7).unwrap();
        let groups = vec![("USD", vec![curve], &[][..])];
        let required = [curve_id.as_str()];
        let mut rates = Rates::new();
        // The deposit starts where the curve does.
        for id in ["USD-3M-DEPOSIT", "USD-3M-FRA"] {
            rates.change(id, |convention| convention.spot_lag_business_days = 0);
        }
        let mut live = QuotedLive::new(settlement, rates, groups, &required).await;
        let first_at = "2026-10-07T10:00:00Z";
        live.start(time(first_at)).await;
        let group = live.group(&usd(), first_at);
        assert_eq!(group.status, CurveGroupStatus::Built);
        assert!(!group.curves[0].is_contested);
        assert!(group.curves[0].built.is_some());
        for node in &group.curves[0].nodes {
            let repriced = node.repriced_quote.unwrap();
            assert!((repriced - value(node.input.quote)).abs() < 1e-7);
            assert!(node.pillar_date.is_some() && node.tenor.is_some());
        }

        let twice = MasterChange {
            expected_version: None,
            definition: curve_group("TWICE", &required, &[]),
        };
        let selected = second_version(desk_set(&["TWICE", "USD"]));
        let at = "2026-10-07T10:00:05Z";
        let reference = live.live.reference.as_ref();
        let committed = commit(reference, "twice", vec![twice, selected], at).await;
        live.live.note(committed, time(at));
        live.start(time(at)).await;
        for group_id in ["TWICE", "USD"] {
            let group = live.group(&ReferenceDataId::new(group_id).unwrap(), at);
            let curve = &group.curves[0];
            assert!(curve.is_contested && curve.built.is_none(), "{group_id}");
            assert!(curve.nodes.iter().all(|node| node.input.quote.is_some()));
        }
    }

    /// A group none of whose curves is priced on says why.
    #[tokio::test]
    async fn a_group_no_result_reads_says_why() {
        let (_dir, mut live) = live_curves(Date::from_ymd(2026, 10, 2).unwrap());
        let now = time("2026-10-02T15:30:00Z");
        let calibrated: [(&str, &[&str]); 3] = [
            ("CHF", &["D.CHF"]),
            ("EUR", &["EUR-FIXTURE"]),
            ("USD", &["USD-FIXTURE"]),
        ];
        let mut selected = selection(&calibrated, &[]);
        let gbp = ReferenceDataId::new("GBP").unwrap();
        selected.chains.groups_not_in_force.insert(gbp);
        assert!(live.select(Some(selected), now));
        let mut late = deposit_capture_of("EUR", "EUR-FIXTURE");
        late.make_mut().recorded_at = time("2026-10-03T00:00:01Z");
        live.groups.get_mut(&eur()).unwrap().built = fitted_group(&["EUR-FIXTURE"], &late).built;
        let statuses = |builds: &CurveBuilds| {
            let view = builds.live_curve_groups(now);
            let groups = view.groups.iter().map(|group| {
                let is_built = group.curves.iter().any(|curve| curve.built.is_some());
                assert!(!is_built);
                format!("{} {}", group.curve_group_id, status(group).0)
            });
            groups.collect::<Vec<_>>()
        };
        let mut request = curve_request(0);
        request.required_curves = ids(&["EUR-FIXTURE"]);
        live.read_into(&mut request).await.unwrap();
        let read = live.last_read();
        assert_eq!(
            statuses(&read),
            [
                "CHF not_required",
                "EUR left_out",
                "GBP not_in_force",
                "USD awaiting_first_build"
            ]
        );
        // A stopped runtime builds no group it had yet to.
        assert_eq!(
            statuses(&read.stopped()),
            [
                "CHF not_required",
                "EUR runtime_stopped",
                "GBP not_in_force",
                "USD runtime_stopped"
            ]
        );
        // A runtime that builds no curve names no set.
        let none = CurveBuilds::default().live_curve_groups(now);
        assert_eq!((none.set_id, none.groups.len()), (None, 0));
    }

    /// Three linked groups fit the bits of one, in one job; a quote builds its own group and
    /// those on it, and leaves the other captures as they were, shared.
    #[tokio::test]
    async fn linked_groups_build_together_and_only_what_moved_is_built_again() {
        let mut linked = QuotedLive::linked(Date::from_ymd(2026, 10, 7).unwrap()).await;
        let opened_at = time("2026-10-07T10:00:00Z");
        assert_eq!(linked.build(opened_at).await, ["EUR", "EURUSD", "USD"]);
        let joint = |linked: &QuotedLive, at: &str| {
            build_group_at(&linked.rates, eurusd_group(), at, &[]).unwrap()
        };
        let assert_joint = |linked: &QuotedLive, at: &str| {
            let one = joint(linked, at).instances;
            for (group_id, curve_id) in
                [(usd(), "D.OIS"), (eur(), "D.ESTR"), (eurusd(), "D.EURUSD")]
            {
                let built = linked.curves(&group_id).unwrap();
                assert_eq!(zero_rates(built, curve_id), zero_rates(&one, curve_id));
            }
        };
        assert_joint(&linked, "2026-10-07T10:00:00Z");
        let [usd_open, eur_open, _] = linked.captures().map(Option::unwrap);

        // An FX quote builds the group that reads it alone.
        let fx_at = time("2026-10-07T10:05:00Z");
        linked.quote("fx_spot:EURUSD", Some("1.11"), fx_at);
        assert_eq!(linked.build(fx_at).await, ["EURUSD"]);
        assert_joint(&linked, "2026-10-07T10:05:00Z");
        let [usd_now, eur_now, _] = linked.captures().map(Option::unwrap);
        assert!(usd_now.ptr_eq(&usd_open) && eur_now.ptr_eq(&eur_open));

        // A USD quote builds USD, and EURUSD on it.
        let usd_at = time("2026-10-07T10:06:00Z");
        linked.quote("ois:USD.SOFR:2Y", Some("0.0401"), usd_at);
        assert_eq!(linked.build(usd_at).await, ["EURUSD", "USD"]);
        assert_joint(&linked, "2026-10-07T10:06:00Z");
        let [usd_now, eur_now, under_usd] = linked.captures().map(Option::unwrap);
        assert!(!usd_now.ptr_eq(&usd_open) && eur_now.ptr_eq(&eur_open));

        // A tick that requires the EURUSD curve alone reads the captures beneath it too.
        let mut request = curve_request(0);
        request.required_curves = ids(&["D.EURUSD"]);
        (request.as_of, request.known_at) = (usd_at, usd_at);
        linked.live.read_into(&mut request).await.unwrap();
        let read = &request.calibrations;
        assert!(read[0].ptr_eq(&eur_now) && read[1].ptr_eq(&under_usd) && read[2].ptr_eq(&usd_now));
        assert_eq!(read.len(), 3);
    }

    /// A group that fails takes those that depend on it with it, until it builds again; the
    /// others stand.
    #[tokio::test]
    async fn a_failed_group_takes_its_dependents_with_it_and_no_other() {
        let mut linked = QuotedLive::linked(Date::from_ymd(2026, 10, 7).unwrap()).await;
        linked.build(time("2026-10-07T10:00:00Z")).await;
        let [_, eur_open, _] = linked.captures().map(Option::unwrap);

        let gone_at = time("2026-10-07T10:01:00Z");
        linked.quote("ois:USD.SOFR:2Y", None, gone_at);
        assert_eq!(linked.build(gone_at).await, ["EURUSD", "USD"]);
        let [usd_now, eur_now, under_usd] = linked.captures();
        assert!(usd_now.is_none() && under_usd.is_none());
        assert!(eur_now.unwrap().ptr_eq(&eur_open));
        // A quote of the dependent alone does not build the failed group again.
        let fx_at = time("2026-10-07T10:02:00Z");
        linked.quote("fx_spot:EURUSD", Some("1.11"), fx_at);
        assert_eq!(linked.build(fx_at).await, ["EURUSD"]);
        assert!(linked.captures()[2].is_none());

        let back_at = time("2026-10-07T10:03:00Z");
        linked.quote("ois:USD.SOFR:2Y", Some("0.04"), back_at);
        assert_eq!(linked.build(back_at).await, ["EURUSD", "USD"]);
        assert!(linked.captures().iter().all(Option::is_some));
    }

    /// While a job runs, nothing linked with it starts. Where it cannot read the fixings it
    /// lands nothing: each group keeps its last build, and those it was building try again.
    #[tokio::test]
    async fn a_job_lands_whole_or_not_at_all() {
        let mut linked = QuotedLive::linked(Date::from_ymd(2026, 10, 7).unwrap()).await;
        linked.build(time("2026-10-07T10:00:00Z")).await;
        let open = linked.captures().map(Option::unwrap);
        let now = time("2026-10-07T10:01:00Z");
        linked.quote("ois:USD.SOFR:2Y", Some("0.0401"), now);
        linked.start(now).await;
        linked.quote("ois:EUR.ESTR:2Y", Some("0.021"), now);
        assert!(linked.live.next_due(now) > now, "one job at a time");

        let mut job = linked.job().await;
        let unread = TraitError::DatabaseError("closed".into());
        job.builds = Err(SetCurvesError::FixingsUnavailable(unread));
        linked.live.note(CurveSignal::Landed(Box::new(job)), now);
        for (kept, held) in open.iter().zip(linked.captures()) {
            assert!(held.unwrap().ptr_eq(kept));
        }
        assert_eq!(linked.live.landed_at, None);
        // EUR's quote came while the job ran, so it is due at once, and the others with it
        // or a second later.
        let due = |id: ReferenceDataId| linked.live.groups[&id].due;
        assert_eq!(due(eur()), Some(now));
        let retried_at = time("2026-10-07T10:01:01Z");
        assert_eq!(
            (due(usd()), due(eurusd())),
            (Some(retried_at), Some(retried_at))
        );
        assert_eq!(linked.build(retried_at).await, ["EUR", "EURUSD", "USD"]);
    }

    /// A job read before midnight is valued at its read first. Then a build on the new date
    /// builds every linked group again, one that is not due too: a tick reads no capture of
    /// another date.
    #[tokio::test]
    async fn linked_groups_are_built_again_together_on_the_next_date() {
        let mut linked = QuotedLive::linked(Date::from_ymd(2026, 10, 8).unwrap()).await;
        let read_at = time("2026-10-07T23:59:59Z");
        linked.start(read_at).await;
        let job = linked.job().await;
        let now = time("2026-10-08T00:00:01Z");
        linked.live.note(CurveSignal::Landed(Box::new(job)), now);
        assert_eq!(linked.live.build_due(now).await.unwrap(), Some(read_at));
        for group_id in [usd(), eur()] {
            linked.live.groups.get_mut(&group_id).unwrap().due = None;
        }
        linked.live.reread_at = Some(time("2026-10-08T01:00:00Z"));
        assert_eq!(linked.build(now).await, ["EUR", "EURUSD", "USD"]);
        let is_read_now = |capture: &SharedCalibration| capture.recorded_at == now;
        assert!(linked.captures().iter().flatten().all(is_read_now));
    }

    /// A tick reads a capture only with every build it was fitted on. One it cannot read so is
    /// left out alone.
    #[tokio::test]
    async fn a_tick_reads_a_capture_only_with_those_it_was_fitted_on() {
        let mut linked = QuotedLive::linked(Date::from_ymd(2026, 10, 7).unwrap()).await;
        let first_at = time("2026-10-07T10:00:00Z");
        linked.build(first_at).await;
        let now = time("2026-10-07T10:01:00Z");
        let required = ids(&["D.OIS", "D.ESTR", "D.EURUSD"]);
        let first_usd = linked.curves(&usd()).cloned();
        linked.quote("ois:USD.SOFR:2Y", Some("0.0401"), now);
        linked.build(now).await;
        let mut read = async |usd_curves: Option<CurveInstances>| {
            let group = linked.live.groups.get_mut(&usd()).unwrap();
            let at = group.built.as_ref().unwrap().at;
            group.built = Some(built_at(at, usd_curves));
            let tick = linked.live.read(&required, now, now).await.unwrap();
            let read: Vec<_> = tick.captures.keys().map(ToString::to_string).collect();
            let omitted = tick.builds.omitted_captures;
            (read, omitted.into_values().collect::<Vec<_>>())
        };
        // Beside the build before the one it was fitted on, and beside none.
        let (captures, omitted) = read(first_usd).await;
        assert_eq!(captures, ["EUR", "USD"]);
        assert_eq!(omitted, [CaptureOmission::Unreadable]);
        let (captures, omitted) = read(None).await;
        assert_eq!(captures, ["EUR"]);
        let unread = CurveId::new("P.SOFR").unwrap();
        assert_eq!(omitted, [CaptureOmission::UpstreamUnreadable(unread)]);
    }

    /// Past a snapshot's bounds a capture no other read depends on is left out first, though
    /// one others were fitted on comes after it by group ID; and with it those read for it
    /// alone.
    #[tokio::test]
    async fn past_the_bounds_a_capture_is_left_out_before_those_beneath_it() {
        let mut linked = QuotedLive::linked(Date::from_ymd(2026, 10, 7).unwrap()).await;
        let now = time("2026-10-07T10:00:00Z");
        linked.build(now).await;
        let max = convex_ports::snapshot::MAX_SNAPSHOT_CURVES;
        let assembled = async |required: &[&str], natives: usize| {
            let required = ids(required);
            let mut tick = linked.live.read(&required, now, now).await.unwrap();
            let natives = 0..natives;
            tick.recipes = natives.map(|i| record(&format!("N{i}"), 1, &[])).collect();
            let mut request = curve_request(0);
            let omitted = tick.assemble(&mut request).omitted_captures;
            let held: Vec<_> = captured_groups(&request)
                .into_iter()
                .map(str::to_owned)
                .collect();
            let omitted: Vec<_> = omitted.keys().map(ToString::to_string).collect();
            (held, omitted)
        };
        let groups = |ids: &[&str]| ids.iter().map(ToString::to_string).collect::<Vec<_>>();
        let every = ["D.OIS", "D.ESTR", "D.EURUSD"];
        // The three hold five curves: two, two and one.
        let all = groups(&["EUR", "EURUSD", "USD"]);
        assert_eq!(assembled(&every, max - 5).await, (all, vec![]));
        let (held, omitted) = assembled(&every, max - 4).await;
        assert_eq!(
            (held, omitted),
            (groups(&["EUR", "USD"]), groups(&["EURUSD"]))
        );
        let (held, omitted) = assembled(&every, max - 3).await;
        assert_eq!(
            (held, omitted),
            (groups(&["EUR"]), groups(&["EURUSD", "USD"]))
        );
        let (held, omitted) = assembled(&["D.ESTR", "D.EURUSD"], max - 4).await;
        assert_eq!(
            (held, omitted),
            (groups(&["EUR"]), groups(&["EURUSD", "USD"]))
        );
    }

    /// A group only others read is left out with them, whatever they are left out for.
    #[tokio::test]
    async fn a_group_is_left_out_with_the_last_group_that_reads_it() {
        let mut linked = QuotedLive::linked(Date::from_ymd(2026, 10, 7).unwrap()).await;
        let now = time("2026-10-07T10:00:00Z");
        linked.build(now).await;
        let on_both = ReferenceDataId::new("EURUSD").unwrap();
        let group = linked.live.groups.get_mut(&on_both).unwrap();
        group.built = Some(built_at(now, None));
        let omitted = async |required: &[&str]| {
            let tick = linked.live.read(&ids(required), now, now).await.unwrap();
            let builds = tick.assemble(&mut curve_request(0));
            let view = builds.live_curve_groups(now);
            let groups = view.groups.iter().map(|group| status(group).0);
            let statuses: Vec<_> = groups.collect();
            (statuses, builds.omitted_captures)
        };
        let unread = |group_id: &str| (SourceId::new(group_id).unwrap(), CaptureOmission::Unread);
        let (statuses, read) = omitted(&["D.EURUSD"]).await;
        assert_eq!(statuses, ["left_out", "failed", "left_out"]);
        assert_eq!(read, BTreeMap::from([unread("EUR"), unread("USD")]));
        let (statuses, read) = omitted(&["D.EURUSD", "D.OIS"]).await;
        assert_eq!(statuses, ["left_out", "failed", "built"]);
        assert_eq!(read, BTreeMap::from([unread("EUR")]));
    }

    /// The groups a runtime builds are those its curves come from and those beneath them. One
    /// whose dependencies cannot all be built is refused with every group on it, and the
    /// others stand.
    #[tokio::test]
    async fn a_group_is_refused_with_a_group_beneath_it() {
        let (_dir, mut live) = live_curves(Date::from_ymd(2026, 12, 7).unwrap());
        let now = time("2026-12-07T11:00:00Z");
        // The runtime requires D.OIS, D.GOV and EUR-FIXTURE.
        let base = || in_force("BASE", "calibrated", &["D.BASE"], &[]);
        let usd_on =
            |group_id, curve_id| in_force("USD", "calibrated", &["D.OIS"], &[(group_id, curve_id)]);
        let usd = || usd_on("BASE", "D.BASE");
        let eur = || in_force("EUR", "calibrated", &["EUR-FIXTURE"], &[("USD", "D.OIS")]);
        let gov = || in_force("GOV", "nodes", &["D.GOV"], &[]);
        let unread = || in_force("CHF", "calibrated", &["D.CHF"], &[("BASE", "D.BASE")]);
        let mut select = |groups: Vec<GroupInForce>, out_of_force: &[&str]| {
            let mut selection = selection_of(groups);
            for group_id in out_of_force {
                let group_id = ReferenceDataId::new(*group_id).unwrap();
                selection.chains.groups_not_in_force.insert(group_id);
            }
            assert!(live.select(Some(selection), now));
            let linked: Vec<Vec<String>> = live
                .linked
                .iter()
                .map(|linked| linked.iter().map(ToString::to_string).collect())
                .collect();
            let is_due = |(_, group): &(&ReferenceDataId, &Group)| group.is_due(now);
            let due: usize = live.groups.iter().filter(is_due).count();
            assert_eq!(due, linked.iter().flatten().count());
            linked
        };
        let linked = select(vec![base(), usd(), eur(), gov(), unread()], &[]);
        assert_eq!(linked, [vec!["GOV"], vec!["BASE", "USD", "EUR"]]);

        // Not selected, and selected but not in force.
        assert_eq!(select(vec![usd(), eur(), gov()], &[]), [["GOV"]]);
        assert_eq!(select(vec![usd(), eur(), gov()], &["BASE"]), [["GOV"]]);
        // Another group defines a curve of one beneath.
        let twice = in_force("TWICE", "nodes", &["D.BASE"], &[]);
        let contested = vec![base(), usd(), eur(), gov(), twice];
        assert_eq!(select(contested, &[]), [["GOV"]]);
        // One that reads a curve the group it names does not define.
        let misread = vec![base(), usd_on("BASE", "D.GONE"), eur(), gov()];
        assert_eq!(select(misread, &[]), [["BASE"], ["GOV"]]);
        // Two that depend on each other.
        let circular = vec![usd_on("EUR", "EUR-FIXTURE"), eur(), gov()];
        assert_eq!(select(circular, &[]), [["GOV"]]);
    }

    /// Once its settlement date has passed a runtime fits no calibrated group, nor builds a
    /// native one that depends on it, even where a native group beneath it is built.
    #[tokio::test]
    async fn a_runtime_past_its_settlement_builds_nothing_on_a_calibrated_group() {
        let (_dir, mut live) = live_curves(Date::from_ymd(2026, 12, 6).unwrap());
        let now = time("2026-12-07T11:00:00Z");
        let groups = vec![
            in_force("CSA", "nodes", &["D.CSA"], &[]),
            in_force_of_forms(
                "USD",
                &[("D.OIS", "calibrated"), ("D.BASE", "nodes")],
                &[("CSA", "D.CSA")],
            ),
            in_force("GOV", "nodes", &["D.GOV"], &[("USD", "D.BASE")]),
        ];
        assert!(live.select(Some(selection_of(groups)), now));
        live.reread_at = Some(time("2026-12-07T12:00:00Z"));
        live.observations = Arc::new(read_values(now, BTreeMap::new()));
        assert_eq!(live.build_due(now).await.unwrap(), Some(now));
        assert!(live.in_job.is_empty());
        let idle = live.groups.iter().filter(|(_, group)| group.is_idle);
        let idle: Vec<_> = idle.map(|(group_id, _)| group_id.as_str()).collect();
        assert_eq!(idle, ["GOV", "USD"]);
        assert!(live.groups.values().all(|group| group.built.is_some()));
    }

    /// A request for `required_count` curves, holding none.
    fn curve_request(required_count: usize) -> SnapshotAssembly {
        let required: Vec<String> = (0..required_count)
            .map(|index| format!("R{index}"))
            .collect();
        serde_json::from_value(serde_json::json!({
            "as_of": "2026-10-02T15:30:00Z", "known_at": "2026-10-02T15:30:00Z",
            "generation": 1, "configuration": {"id": "CONFIG", "version": 1},
            "instruments": [], "quotes": [], "fixings": [], "required_curves": required,
            "curves": [], "max_source_skew_ms": 0,
        }))
        .unwrap()
    }

    /// The one capture `tick` reads.
    fn capture_read(tick: &TickCurves) -> &SharedCalibration {
        assert_eq!(tick.captures.len(), 1);
        only_capture(tick.captures.values().next().unwrap())
    }

    /// `captures` as a tick reads them, each fitted on no other's curves.
    fn alone(captures: Vec<SharedCalibration>) -> BTreeMap<SourceId, CurveInstances> {
        captures
            .iter()
            .map(|capture| (capture.graph_id.clone(), captured(capture)))
            .collect()
    }

    /// The groups whose captures `request` holds.
    fn captured_groups(request: &SnapshotAssembly) -> Vec<&str> {
        let captures = request.calibrations.iter();
        captures.map(|capture| capture.graph_id.as_str()).collect()
    }

    /// Two groups' fits land before one valuation, of values read on two UTC dates. It values
    /// at the later read, so the earlier capture is left out, as every capture of the day
    /// before is, and its group is built again for the new date.
    #[tokio::test]
    async fn fits_read_on_two_dates_are_valued_on_the_later() {
        let (_dir, mut live) = live_curves(Date::from_ymd(2026, 10, 2).unwrap());
        let both: [(&str, &[&str]); 2] = [("USD", &["USD-FIXTURE"]), ("EUR", &["EUR-FIXTURE"])];
        let selected_at = time("2026-10-01T14:00:00Z");
        assert!(live.select(Some(selection(&both, &[])), selected_at));
        live.reread_at = Some(time("2026-10-03T00:00:00Z"));
        live.in_job = BTreeSet::from([eur(), usd()]);
        let later = deposit_capture();
        let mut earlier = deposit_capture_of("EUR", "EUR-FIXTURE");
        let read_at = time("2026-10-01T23:59:59Z");
        earlier.make_mut().source_time = read_at;
        earlier.make_mut().recorded_at = read_at;
        let landed_at = time("2026-10-02T15:00:01Z");
        for (group_id, capture) in [(usd(), &later), (eur(), &earlier)] {
            let fit = captured(capture);
            let landed = landed_fit(&group_id, live.selection_epoch, capture.recorded_at, fit);
            live.note(landed, landed_at);
        }
        assert!(live.groups[&eur()].is_due(landed_at));

        let valued_at = live.build_due(landed_at).await.unwrap().unwrap();
        assert_eq!(valued_at, later.recorded_at);
        let mut request = curve_request(0);
        request.required_curves = ids(&["USD-FIXTURE", "EUR-FIXTURE"]);
        (request.as_of, request.known_at) = (valued_at, valued_at);
        live.read_into(&mut request).await.unwrap();
        assert_eq!(captured_groups(&request), ["USD"]);
    }

    #[test]
    fn captures_past_a_snapshots_bounds_are_left_out_whole_the_last_group_first() {
        let captures = [
            deposit_capture_of("EUR", "EUR-FIXTURE"),
            deposit_capture_of("USD", "USD-FIXTURE"),
        ];
        let max = convex_ports::snapshot::MAX_SNAPSHOT_CURVES;
        let assembled = |natives: usize, required_count: usize| {
            let mut request = curve_request(required_count);
            let tick = TickCurves {
                recipes: (0..natives)
                    .map(|index| record(&format!("N{index}"), 1, &[]))
                    .collect(),
                captures: alone(captures.to_vec()),
                ..TickCurves::default()
            };
            let omitted = tick.assemble(&mut request).omitted_captures;
            assert_eq!(request.curve_recipes.len(), natives);
            assert_eq!(omitted.len() + request.calibrations.len(), captures.len());
            request
        };
        assert_eq!(captured_groups(&assembled(max - 2, 0)), ["EUR", "USD"]);
        // With one native curve more, the captures hold one more than a snapshot does.
        assert_eq!(captured_groups(&assembled(max - 1, 0)), ["EUR"]);
        assert!(assembled(max, 0).calibrations.is_empty());
        // Required curves count as well.
        assert_eq!(captured_groups(&assembled(0, max - 2)), ["EUR", "USD"]);
        assert_eq!(captured_groups(&assembled(0, max - 1)), ["EUR"]);
        assert!(assembled(0, max).calibrations.is_empty());
    }

    #[test]
    fn captures_past_the_bytes_of_a_stored_snapshot_are_left_out_the_last_group_first() {
        let sized = |group_id: &str, curve_id: &str, bytes: usize| {
            let mut capture = deposit_capture_of(group_id, curve_id);
            capture.make_mut().expected = serde_json::json!("x".repeat(bytes));
            capture
        };
        let half = convex_ports::snapshot::MAX_SNAPSHOT_BYTES / 2;
        let assembled = |usd_bytes: usize| {
            let mut request = curve_request(0);
            let captures = alone(vec![
                sized("EUR", "EUR-FIXTURE", half),
                sized("USD", "USD-FIXTURE", usd_bytes),
            ]);
            let tick = TickCurves {
                captures,
                ..TickCurves::default()
            };
            tick.assemble(&mut request);
            request
        };
        assert_eq!(captured_groups(&assembled(half / 2)), ["EUR", "USD"]);
        assert_eq!(captured_groups(&assembled(half)), ["EUR"]);
    }

    #[tokio::test]
    async fn a_tick_reads_a_capture_on_the_date_it_was_fitted_and_no_earlier_than_its_read() {
        let (_dir, mut live) = live_curves(Date::from_ymd(2026, 10, 2).unwrap());
        let capture = deposit_capture();
        add_group(&mut live, usd(), fitted_group(&["USD-FIXTURE"], &capture));
        let required = ids(&["USD-FIXTURE"]);

        let later = time("2026-10-02T15:30:00Z");
        let tick = live.read(&required, later, later).await.unwrap();
        assert!(tick.recipes.is_empty());
        let held = capture_read(&tick);
        // Every tick shares the section, and the fit made when it was sealed.
        assert!(held.ptr_eq(&capture));
        assert!(held
            .built::<crate::calibration_replay::FittedCalibration>()
            .is_some());

        for at in ["2026-10-02T14:59:59Z", "2026-10-03T00:00:00Z"] {
            let tick = live.read(&required, time(at), time(at)).await.unwrap();
            assert!(tick.captures.is_empty(), "{at}");
        }
    }

    #[tokio::test]
    async fn a_throttled_group_waits_its_interval_from_the_read_its_fit_landed_with() {
        let (_dir, mut live) = live_curves(Date::from_ymd(2026, 12, 7).unwrap());
        let mut fitting = group(
            UpdateFrequency::Throttled {
                interval_ms: 60_000,
            },
            &["D.OIS"],
        );
        fitting.built = Some(built(None));
        // A value changed while the fit read at 10:01 ran, a minute after the last build.
        fitting.input_changed(time("2026-12-07T10:01:00.200Z"));
        assert_eq!(fitting.due, Some(time("2026-12-07T10:01:00.200Z")));
        add_group(&mut live, usd(), fitting);
        live.in_job.insert(usd());

        live.note(
            landed(0, "2026-12-07T10:01:00Z"),
            time("2026-12-07T10:01:00.500Z"),
        );
        assert_eq!(live.groups[&usd()].due, Some(time("2026-12-07T10:02:00Z")));
    }

    /// A commit is followed where a group's records name its key by id, and not where they pin
    /// a version.
    #[tokio::test]
    async fn a_runtime_follows_the_records_its_groups_name_by_id() {
        let settlement = Date::from_ymd(2026, 10, 7).unwrap();
        let rates = rates_with_noon_sofr();
        let mut strip = QuotedLive::strip(settlement, rates, "2026-10-05").await;
        let swaps = vec![("USD", usd_group(), &[][..])];
        let mut swaps = QuotedLive::new(settlement, Rates::new(), swaps, &["D.OIS"]).await;
        for quoted in [&mut strip, &mut swaps] {
            assert!(quoted.live.reread(time("2026-10-07T10:00:00Z")).await);
        }
        let index = |id| MasterKey::RateIndex(ReferenceDataId::new(id).unwrap());
        let calendar = |id| MasterKey::Calendar(ReferenceDataId::new(id).unwrap());
        let contract = |id: &str| MasterKey::Futures(id.to_owned().try_into().unwrap());
        for (key, by_strip, by_swaps) in [
            (contract("CME-SR3-2026-12"), true, false),
            (contract("CME-SR3-2027-03"), false, false),
            (index("USD.SOFR"), true, false),
            (index("USD.TERM3M"), false, false),
            (calendar("USNY"), true, true),
            (calendar("TARGET"), false, false),
        ] {
            assert_eq!(strip.live.builds_from(&key), by_strip, "{key:?}");
            assert_eq!(swaps.live.builds_from(&key), by_swaps, "{key:?}");
        }
    }

    /// A strip refused while its rate index is not in force is built as soon as a version that
    /// is in force is committed.
    #[tokio::test]
    async fn an_index_that_comes_into_force_by_a_commit_builds_its_strip() {
        let settlement = Date::from_ymd(2026, 10, 7).unwrap();
        let mut rates = rates_with_noon_sofr();
        let in_force = rates.second_rate_index("USD.SOFR", |_| ());
        rates.rate_index_mut("USD.SOFR").effective.from = time("2026-10-08T00:00:00Z");
        let mut strip = QuotedLive::strip(settlement, rates, "2026-10-05").await;
        assert_eq!(strip.build(time("2026-10-07T10:00:00Z")).await, ["USD"]);
        assert!(strip.curves(&usd()).is_none());

        let at = "2026-10-07T10:00:05Z";
        assert_eq!(strip.build_on_commit("index", in_force, at).await, ["USD"]);
        let sofr = ("USD.SOFR".to_owned(), 2);
        assert_eq!(strip_inputs(&strip, "rate_index"), [sofr]);
    }

    /// An inflation curve builds again as soon as its index's next level is committed, and
    /// one of another index's asks for nothing.
    #[tokio::test]
    async fn a_committed_index_level_builds_its_curves_again() {
        let (_dir, mut live) = live_curves(Date::from_ymd(2026, 12, 17).unwrap());
        let reference = live.reference.clone();
        let commit = |id: &'static str, changes: Vec<serde_json::Value>, at: &'static str| {
            let changes = changes.into_iter();
            let changes = changes.map(|change| serde_json::from_value(change).unwrap());
            commit(reference.as_ref(), id, changes.collect(), at)
        };
        let mut resources = vec![usny()];
        resources.extend(cpi_resources("rates-feed", "monthly"));
        resources.push(cpi_level(2026, 9, "330", "2026-10-14T12:30:00Z"));
        resources.push(serde_json::json!({"expected_version": null, "definition": {
            "kind": "market_data_set", "definition": {
                "set_id": "DESK", "purpose": "live", "cutoff_utc_seconds": 0,
                "observations": [{"curve_group_id": "USD-CPI", "fallback":
                    {"sources": ["rates-feed"], "when_exhausted": "leave_missing"}}],
                "effective": {"from": "2025-01-01T00:00:00Z"},
                "provenance": {"source": "fixture", "evidence_reference": "live-curves"}}}}));
        commit("cpi", resources, "2026-12-01T00:00:00Z").await;
        let read_at = time("2026-12-17T12:00:00Z");
        let quote = convex_ports::market_data_set::ResolvedObservation {
            source: SourceId::new("rates-feed").unwrap(),
            unit: convex_ports::quote_event::QuoteUnit::DecimalRate,
            bid: None,
            ask: None,
            mid: Some(convex_core::contracts::ExactDecimal::parse("0.025").unwrap()),
            quality: DataQuality::Valid,
            source_time: read_at,
            revision: Version::FIRST,
        };
        let observed = BTreeMap::from([(MarketDataKey::new(CPI_5Y).unwrap(), quote)]);
        live.observations = Arc::new(read_values(read_at, observed));
        // The curve's quality, and its published levels.
        let published = |live: &LiveCurves| {
            let (_, group) = live.groups.first_key_value().unwrap();
            let curves = group.built.as_ref().unwrap().curves().unwrap();
            let curve = curves
                .inflation_curve_levels(&CurveId::new(CPI_CURVE).unwrap())
                .unwrap()
                .unwrap();
            let is_published = |level: &&crate::curve_instances::MonthlyIndexLevel| {
                level.status == crate::curve_instances::IndexLevelStatus::Published
            };
            let levels = curve.levels.iter().filter(is_published);
            (
                curve.quality,
                levels.map(|level| level.level).collect::<Vec<_>>(),
            )
        };
        assert_eq!(live.build_due(read_at).await.unwrap(), Some(read_at));
        assert_eq!(published(&live), (DataQuality::Indicative, vec![330.0]));
        // Its swap is shown where it matures, and a curve of index levels has no rates.
        let view = live.builds().live_curve_groups(read_at);
        let [LiveCurve { nodes, built, .. }] = view.groups[0].curves.as_slice() else {
            unreachable!("one curve")
        };
        let [LiveCurveNode {
            input, pillar_date, ..
        }] = nodes.as_slice()
        else {
            unreachable!("one swap")
        };
        assert_eq!(input.quote, ExactDecimal::parse("0.025").ok());
        assert_eq!(input.omission, None);
        assert!(pillar_date.is_some());
        assert_eq!(built.as_ref().unwrap().rates, []);

        // October's level is committed late, and November's as it is published.
        let levels = vec![
            cpi_level(2026, 10, "330.25", "2026-11-13T13:30:00Z"),
            cpi_level(2026, 11, "329.9", "2026-12-10T13:30:00Z"),
        ];
        let committed = commit("levels", levels, "2026-12-17T12:00:05Z").await;
        let now = time("2026-12-17T12:00:06Z");
        assert!(live.next_due(now) > now);
        let retail_prices = MasterKey::InflationIndex(IndexId::new("UK.RPI").unwrap());
        live.note(CurveSignal::Committed(Arc::from([retail_prices])), now);
        assert!(live.next_due(now) > now, "another index's");
        live.note(committed, now);
        assert_eq!(live.next_due(now), now);
        live.build_due(now).await.unwrap();
        assert_eq!(
            published(&live),
            (DataQuality::Valid, vec![330.0, 330.25, 329.9])
        );
    }
}
