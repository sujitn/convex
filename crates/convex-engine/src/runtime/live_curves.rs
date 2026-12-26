//! The curves a Live runtime builds from the observations of the market data set it reads.
//!
//! Each curve group the set selects that defines a curve the runtime requires is built from
//! the values its fallback chain reads, each aged by the market data rule in force for it,
//! with the set's overrides of observations, nodes and curves applied. A group is built again
//! on its rebuild trigger, at the start of each UTC date, and whenever what it is built from
//! changes: the set, the group and its definitions, the rules or the overrides. A group whose
//! build fails has no curves until it builds again, so only the bonds priced on them fail.
//! The curves are held in memory and never stored; a restart builds them again.
//!
//! A calibrated group is fitted off the actor loop, one fit of it in flight at a time; ticks
//! price on its last fit until the next lands, and a fit of a selection read since is
//! discarded. Each group is fitted on its own and has a capture of its own, so a tick in one
//! leaves the others' captures alone. A capture is read only by a tick on the UTC date it was
//! fitted, no earlier than its read. A runtime fits none once its settlement date has passed,
//! since a capture's valuation date is the date of the snapshot that reads it.
//!
//! A fit reads the published fixings its instruments observe by its date. A group built as
//! its inputs change is fitted again when a rate the fit projected falls due, and within a
//! minute of an overdue one being held.
#![forbid(unsafe_code)]
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use chrono::{DateTime, Days, NaiveTime, TimeDelta, Utc};
use convex_core::contracts::{CurveId, IndexId, ReferenceDataId, SourceId, UtcTimestamp, Version};
use convex_core::Date;
use convex_ports::config::UpdateFrequency;
use convex_ports::configuration::SnapshotAssembly;
use convex_ports::fixing::{FixingKey, FixingRepository, PublishedFixing};
use convex_ports::inflation_reference::InflationIndexMonth;
use convex_ports::market_data_keys::MarketDataKey;
use convex_ports::market_data_rules::{ObservationNotice, ObservationSource};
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

use super::{or_never, RuntimeError, IO_BUDGET};
use crate::curve_instances::{
    build_curve_instances, AwaitedFixing, CurveBuild, CurveInstanceError, CurveInstances,
    ObservationOrigin, ResolvedObservations,
};
use crate::market_data_sets::{
    defined_curves_stamp, overrides_in_force, read_fixings, ChainSelection, GroupReferences,
    SetCurves, SetCurvesError,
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
    /// What the observables of each group the runtime builds pin, by group: those that
    /// define a curve it requires.
    references: BTreeMap<ReferenceDataId, GroupReferences>,
    /// The set's overrides of the observables and curves its groups in force read, by target.
    overrides: BTreeMap<OverrideTarget, OverrideVersion>,
}

impl Selection {
    /// What `set_id` selects at `at`, for curves starting on `reference_date` of the groups
    /// that define one of `required`; none where the set is not in force.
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
        for (group_id, group) in &chains.groups {
            if !group.curve_ids().iter().any(|id| required.contains(id)) {
                continue;
            }
            let read = group.references(reference, lookup, reference_date).await?;
            references.insert(group_id.clone(), read);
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
    curves: Option<CurveInstances>,
}

/// One group the set selects.
struct Group {
    rebuild: UpdateFrequency,
    curves: BTreeSet<CurveId>,
    keys: BTreeSet<MarketDataKey>,
    built: Option<Built>,
    /// When it is built next; never, where only a change can ask for it.
    due: Option<UtcTimestamp>,
    /// The fixings its last build had no revision to read: each was due, or the build was
    /// refused for it. One held since asks for a build, where its trigger is a change.
    awaited_fixings: Vec<AwaitedFixing>,
    /// Not built under this selection: it defines no curve the runtime requires, or it is a
    /// calibrated group the runtime cannot fit. A tick reads its curves as missing. No value
    /// it reads asks for a build, and only a selection read again does.
    is_idle: bool,
}

impl Group {
    /// Refuse to build group `group_id`, for `reason`, until the selection is read again: a
    /// tick reads its curves as missing from `at`.
    fn refuse(&mut self, group_id: &ReferenceDataId, at: UtcTimestamp, reason: &str) {
        tracing::warn!("Live curve group {group_id} was not built: {reason}");
        self.built = Some(Built { at, curves: None });
        self.due = None;
        self.awaited_fixings.clear();
        self.is_idle = true;
    }

    /// Hold `build`, fitted on values read at `at` that go stale at `stale_at`, as its last
    /// build. A rate the fit projected before its publication was due asks for the next
    /// build when it is, as a value going stale does.
    fn fitted(
        &mut self,
        group_id: &ReferenceDataId,
        at: UtcTimestamp,
        stale_at: Option<UtcTimestamp>,
        build: Result<CurveBuild, SetCurvesError>,
    ) {
        let (curves, awaited) = match build {
            Ok(build) => (Some(build.instances), build.projected_fixings),
            Err(error) => {
                tracing::warn!("Live curve group {group_id} was not fitted: {error}");
                let refused_for = match error {
                    SetCurvesError::Build(
                        CurveInstanceError::MissingFixings(fixings)
                        | CurveInstanceError::FixingsNotEntitled(fixings),
                    ) => fixings,
                    _ => Vec::new(),
                };
                (None, refused_for)
            }
        };
        let is_refused = curves.is_none();
        self.built = Some(Built { at, curves });
        let next_publication = awaited
            .iter()
            .map(|f| f.due_at)
            .filter(|due_at| *due_at > at);
        let moves_at = stale_at.into_iter().chain(next_publication).min();
        let next_build = self.next_build(at, moves_at);
        // A value that changed while it fitted asks again, under its trigger, after this
        // build: a throttled group waits its interval from this read.
        if let Some(pending) = std::mem::replace(&mut self.due, next_build) {
            self.input_changed(pending);
        }
        self.awaited_fixings = match self.rebuild {
            UpdateFrequency::Immediate {} | UpdateFrequency::Throttled { .. } => {
                let is_awaited = |f: &AwaitedFixing| is_refused || f.due_at <= at;
                awaited.into_iter().filter(is_awaited).collect()
            }
            _ => Vec::new(),
        };
    }

    /// The build it keeps while it is built again as a group that defines `curves`, calibrated
    /// or not: its last, while it defines the same curves, and a capture only while it is
    /// still calibrated. A tick never reads a curve from the build of a group that no longer
    /// defines it, nor a capture a group no longer fits.
    fn kept_build(self, curves: &BTreeSet<CurveId>, is_calibrated: bool) -> Option<Built> {
        if self.curves != *curves {
            return None;
        }
        self.built.filter(|built| {
            is_calibrated
                || built
                    .curves
                    .as_ref()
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

    /// Whether a build is due at `now`.
    fn is_due(&self, now: UtcTimestamp) -> bool {
        self.due.is_some_and(|due| due <= now)
    }
}

/// What a fit was started for, which it lands with.
struct FitTicket {
    group_id: ReferenceDataId,
    /// The selection it was fitted for, by [`LiveCurves::selection_epoch`].
    epoch: u64,
    /// The instant its values were read at.
    read_at: UtcTimestamp,
    /// The first instant after the read that one of them goes stale.
    stale_at: Option<UtcTimestamp>,
}

/// A fit that landed: its ticket, and its curves or why it failed.
pub(super) struct LandedFit {
    ticket: FitTicket,
    build: Result<CurveBuild, SetCurvesError>,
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

/// Fit `group` off the actor loop on what it reads from `fixings`, and send what lands to
/// `sender`, a fit that stopped included, so its group is never left fitting.
fn spawn_fit(
    group: SetCurves,
    fixings: Arc<dyn FixingRepository>,
    ticket: FitTicket,
    sender: mpsc::UnboundedSender<LandedFit>,
) {
    tokio::spawn(async move {
        let started = std::time::Instant::now();
        let build = group.build(Some(fixings.as_ref())).await;
        crate::telemetry::observe_curve_build(crate::telemetry::CurvePath::LiveFit, started);
        // A runtime that stopped has dropped the receiver; the fit is not needed.
        let _ = sender.send(LandedFit { ticket, build });
    });
}

/// What a runtime asks of the curves it builds, fixed until it restarts.
pub(super) struct LiveCurvePlan {
    /// The market data set whose groups they are built from.
    pub set_id: MarketDataSetId,
    /// The curves its configuration requires: only the groups that define one are built.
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
    /// The curves of each group the set selects that left force: none is read until the
    /// group is in force and built again, even where a group in force builds it too.
    out_of_force: BTreeMap<ReferenceDataId, BTreeSet<CurveId>>,
    /// The version of the last build's curves.
    version: u64,
    /// How many selections read differed from the one before; a fit started under an
    /// earlier count is discarded.
    selection_epoch: u64,
    /// The groups whose fit runs off the actor loop, one each. Until it lands a group is
    /// not built again, though a change may make it due. Held apart from the groups, so a
    /// fit outlives a selection read while it runs.
    fitting: BTreeSet<ReferenceDataId>,
    /// Where a fit lands.
    fit_sender: mpsc::UnboundedSender<LandedFit>,
    /// The latest instant a landed fit's values were read at, until the next build values
    /// again at it.
    landed_at: Option<UtcTimestamp>,
    /// The captures the last tick left out, by group ID: each is logged when ticks start to
    /// leave it out, not at every tick.
    omitted_captures: BTreeMap<SourceId, CaptureOmission>,
}

impl LiveCurves {
    /// The curves `plan` asks for, and the signals they follow: changed observations,
    /// `commits`, the reference commits, and their own landed fits.
    pub(super) fn new(
        reference: Arc<dyn ReferenceRepository>,
        store: Arc<dyn CurveStore>,
        observations: Arc<dyn ObservationSource>,
        fixings: Arc<dyn FixingRepository>,
        plan: LiveCurvePlan,
        commits: Receiver<ReferenceCommitNotice>,
    ) -> (Self, CurveSignals) {
        // At most one fit is in flight for each group, so the channel holds at most as
        // many fits as there are groups.
        let (fit_sender, fits) = mpsc::unbounded_channel();
        let signals = CurveSignals {
            observations: Some(observations.subscribe()),
            commits: Some(commits),
            fits: Some(fits),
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
            out_of_force: BTreeMap::new(),
            version: 0,
            selection_epoch: 0,
            fitting: BTreeSet::new(),
            fit_sender,
            landed_at: None,
            omitted_captures: BTreeMap::new(),
        };
        (curves, signals)
    }

    /// Whether `group_id`'s `group` is due at `now`: one that is fitting builds once its fit
    /// lands.
    fn is_due(&self, group_id: &ReferenceDataId, group: &Group, now: UtcTimestamp) -> bool {
        group.is_due(now) && !self.fitting.contains(group_id)
    }

    /// Read the selection again at the next build, as after a commit.
    pub(super) fn read_selection_now(&mut self) {
        self.reread_at = None;
    }

    /// The next instant a read or a build is due, at `now` or later: now, once a fit landed.
    pub(super) fn next_due(&self, now: UtcTimestamp) -> UtcTimestamp {
        if self.landed_at.is_some() {
            return now;
        }
        let reread = self.reread_at.unwrap_or(now);
        self.groups
            .iter()
            .filter(|(group_id, _)| !self.fitting.contains(*group_id))
            .filter_map(|(_, group)| group.due)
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
            CurveSignal::Fitted(fit) => self.land(*fit, now),
        }
    }

    /// Hold `fit`, which landed at `now`, as its group's last build, where the selection it
    /// was fitted for is still read. Otherwise it is discarded, and its group builds again,
    /// as the new selection made it due. One that could not read the published fixings is
    /// tried again, and the last build is kept meanwhile.
    fn land(&mut self, fit: LandedFit, now: UtcTimestamp) {
        let LandedFit { ticket, build } = fit;
        // A group has one fit in flight at most, so this is that fit.
        self.fitting.remove(&ticket.group_id);
        let group = match self.groups.get_mut(&ticket.group_id) {
            Some(group) if ticket.epoch == self.selection_epoch => group,
            _ => return,
        };
        let group_id = &ticket.group_id;
        if let Err(error @ SetCurvesError::FixingsUnavailable(_)) = &build {
            tracing::warn!("Live curve group {group_id} was not fitted: {error}");
            group.due = Some(after(now, RETRY));
            return;
        }
        group.fitted(group_id, ticket.read_at, ticket.stale_at, build);
        self.landed_at = self.landed_at.max(Some(ticket.read_at));
    }

    /// The date curves read at `at` start on: its own, or the settlement date where that is
    /// earlier.
    fn reference_date(&self, at: UtcTimestamp) -> Date {
        as_of_date(at).min(self.plan.settlement_date)
    }

    /// Whether the groups may be built from a record under `key`. A group not in force may
    /// come into force with any curve or observable. A calendar or an inflation index a
    /// group's records name is read by id, and so are the index's levels, so a commit of one
    /// is read at once, even where none was in force when the group was read.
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
            MasterKey::Calendar(calendar_id) => selection
                .references
                .values()
                .any(|references| names_calendar(references, calendar_id)),
            MasterKey::InflationIndex(index_id)
            | MasterKey::InflationIndexLevel(InflationIndexMonth { index_id, .. }) => selection
                .references
                .values()
                .any(|references| names_inflation_index(references, index_id)),
            _ => false,
        }
    }

    /// Read again what is due at `now`, build each native group due and start a fit of each
    /// calibrated one. The instant to value again at: the latest instant the values were
    /// read at where a group was built or a fit landed, as no curve built is recorded after
    /// it; else `now` where the selection changed; else none. A fit that landed is valued on
    /// its own first where a build now could replace it.
    pub(super) async fn build_due(
        &mut self,
        now: UtcTimestamp,
    ) -> Result<Option<UtcTimestamp>, RuntimeError> {
        let landed_at = self.landed_at.take();
        let is_reread_due = self.reread_at.is_none_or(|at| at <= now);
        // A fit that landed is valued at its read first where a build now could replace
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
        if !self
            .groups
            .iter()
            .any(|(group_id, group)| self.is_due(group_id, group, now))
        {
            return Ok(unchanged);
        }
        let read = match self
            .observations
            .read_chains(&selection.chains.chains, &selection.chains.rules)
        {
            Ok(read) => read,
            Err(error) => {
                tracing::warn!("Live curves could not read observations: {error}");
                for (group_id, group) in self.groups.iter_mut() {
                    if group.is_due(now) && !self.fitting.contains(group_id) {
                        group.due = Some(after(now, RETRY));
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
        let read_date = as_of_date(read_at);
        let reference_date = self.reference_date(read_at);
        let values = ResolvedObservations {
            origin: ObservationOrigin::LiveSnapshot,
            values: read.observations,
        };
        let mut built_at = None;
        for (group_id, group) in self.groups.iter_mut() {
            if !group.is_due(now) || self.fitting.contains(group_id) {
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
            let stale_at = first_stale_after(&group.keys, &read.stale_at, read_at);
            let curves = if !in_force.is_calibrated() {
                group.due = group.next_build(read_at, stale_at);
                build_curve_instances(in_force.request(
                    references,
                    &values,
                    &selection.overrides,
                    reference_date,
                    read_at,
                    &stamp,
                ))
            } else if let Some(reason) = outlived_settlement(self.plan.settlement_date, read_date) {
                group.refuse(group_id, read_at, &reason);
                built_at = Some(read_at);
                continue;
            } else {
                // It is built when its fit lands, from the values it reads alone.
                let observations = ResolvedObservations {
                    origin: values.origin.clone(),
                    values: values
                        .values
                        .iter()
                        .filter(|(key, _)| in_force.reads(key))
                        .map(|(key, value)| (key.clone(), value.clone()))
                        .collect(),
                };
                let fit = SetCurves::new(
                    in_force.clone(),
                    references.clone(),
                    observations,
                    selection.overrides.clone(),
                    read_at,
                    stamp.clone(),
                );
                let ticket = FitTicket {
                    group_id: group_id.clone(),
                    epoch: self.selection_epoch,
                    read_at,
                    stale_at,
                };
                let fixings = self.fixings.clone();
                spawn_fit(fit, fixings, ticket, self.fit_sender.clone());
                self.fitting.insert(group_id.clone());
                group.due = None;
                group.awaited_fixings.clear();
                continue;
            };
            let curves = curves
                .inspect_err(|error| {
                    tracing::warn!("Live curve group {group_id} was not built: {error}");
                })
                .ok();
            group.built = Some(Built {
                at: read_at,
                curves,
            });
            built_at = Some(read_at);
        }
        Ok(unchanged.max(built_at))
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

    /// Take `selection`, read at `now`. Where it changed, every group that defines a required
    /// curve is built again. Whether it changed.
    fn select(&mut self, selection: Option<Selection>, now: UtcTimestamp) -> bool {
        if selection == self.selection {
            return false;
        }
        self.selection_epoch = self.selection_epoch.wrapping_add(1);
        let mut groups = BTreeMap::new();
        let mut fitted = Vec::new();
        let is_built = |group_id: &ReferenceDataId| {
            let built = selection.as_ref().map(|s| &s.references);
            built.is_some_and(|references| references.contains_key(group_id))
        };
        for (group_id, in_force) in selection.iter().flat_map(|s| &s.chains.groups) {
            let curves = in_force.curve_ids().iter().cloned().collect();
            let is_calibrated = in_force.is_calibrated();
            let is_built = is_built(group_id);
            let previous = self.groups.remove(group_id);
            let built = if is_built {
                previous.and_then(|previous| previous.kept_build(&curves, is_calibrated))
            } else {
                Some(Built {
                    at: now,
                    curves: None,
                })
            };
            let group = Group {
                rebuild: in_force.rebuild().clone(),
                curves,
                keys: in_force.observed_keys().cloned().collect(),
                built,
                due: is_built.then_some(now),
                awaited_fixings: Vec::new(),
                is_idle: !is_built,
            };
            groups.insert(group_id.clone(), group);
            if is_calibrated && is_built {
                fitted.push(group_id.clone());
            }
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
        self.refuse_contested(&fitted, now);
        true
    }

    /// Refuse each group of `fitted`, the calibrated groups the runtime builds, of which
    /// another group defines a curve too: its capture would restore that curve, which a tick
    /// reads as missing. A refused group loses its last fit at once, even while that fit
    /// still runs.
    fn refuse_contested(&mut self, fitted: &[ReferenceDataId], now: UtcTimestamp) {
        for group_id in fitted {
            let contested = self
                .groups
                .get(group_id)
                .and_then(|group| group.curves.iter().find(|id| self.is_contested(id)))
                .cloned();
            if let (Some(curve_id), Some(group)) = (contested, self.groups.get_mut(group_id)) {
                let reason = format!("another group defines its curve {curve_id} too");
                group.refuse(group_id, now, &reason);
            }
        }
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

    /// Where a tick reads `curve_id` from.
    fn source(&self, curve_id: &CurveId) -> CurveSource<'_> {
        if self.is_contested(curve_id) {
            return CurveSource::Missing;
        }
        let holder = self
            .groups
            .values()
            .find(|group| group.curves.contains(curve_id));
        match holder.map(|group| group.built.as_ref().map(|built| &built.curves)) {
            // Until its first build, a group's curves are read as stored.
            None | Some(None) => CurveSource::Stored,
            Some(Some(Some(curves))) => CurveSource::Built(curves),
            Some(Some(None)) => CurveSource::Missing,
        }
    }

    /// Read the curves the tick of `request` requires into it, at its cutoffs, and log each
    /// capture ticks start to leave out.
    pub(super) async fn read_into(
        &mut self,
        request: &mut SnapshotAssembly,
    ) -> Result<(), TraitError> {
        let (as_of, known_at) = (request.as_of, request.known_at);
        let tick = self.read(&request.required_curves, as_of, known_at).await?;
        let omitted = tick.assemble(request);
        for (group_id, reason) in &omitted {
            if self.omitted_captures.get(group_id) != Some(reason) {
                tracing::warn!(
                    "Live ticks leave out group {group_id}'s capture: {}",
                    reason.as_str()
                );
            }
        }
        self.omitted_captures = omitted;
        Ok(())
    }

    /// The curves a tick at `as_of` that knows what was recorded by `known_at` reads for
    /// `required`: each built native curve with the curves it depends on; the capture of
    /// each fitted curve, where the tick may read it; and from the store each curve no
    /// group builds, with the curves it depends on. A curve is read only where each curve it
    /// depends on is read from the same place, so a snapshot never holds one curve twice.
    async fn read(
        &self,
        required: &[CurveId],
        as_of: UtcTimestamp,
        known_at: UtcTimestamp,
    ) -> Result<TickCurves, TraitError> {
        let mut tick = TickCurves::default();
        let mut stored = Vec::new();
        // Each group's capture is read once, however many of its curves the tick reads.
        let mut captures = BTreeMap::new();
        for id in required {
            match self.source(id) {
                CurveSource::Stored => stored.push(id.clone()),
                CurveSource::Missing => {}
                CurveSource::Built(curves) => match capture_of(&curves.calibrations, id.as_str()) {
                    Some(capture) => {
                        captures.insert(&capture.graph_id, capture);
                    }
                    None => {
                        add_with_dependencies(&mut tick.recipes, id, |id| match self.source(id) {
                            CurveSource::Built(curves) => {
                                curves.recipes.iter().find(|record| record.curve_id == *id)
                            }
                            CurveSource::Stored | CurveSource::Missing => None,
                        })
                    }
                },
            }
        }
        for (group_id, capture) in captures {
            if is_readable(capture, as_of, known_at) {
                tick.calibrations.push(capture.clone());
            } else {
                tick.omitted
                    .insert(group_id.clone(), CaptureOmission::Unreadable);
            }
        }
        if !stored.is_empty() {
            let read =
                crate::curve_resolution::live_curve_records(self.store.as_ref(), &stored, known_at)
                    .await?;
            for id in &stored {
                add_with_dependencies(&mut tick.recipes, id, |id| match self.source(id) {
                    CurveSource::Stored => read.iter().find(|record| record.curve_id == *id),
                    CurveSource::Built(_) | CurveSource::Missing => None,
                });
            }
        }
        Ok(tick)
    }
}

/// The curves one tick reads: native records, and the capture of each group it reads a fitted
/// curve of, by group ID.
#[derive(Default)]
struct TickCurves {
    recipes: Vec<SnapshotCurveRecipe>,
    calibrations: Vec<SharedCalibration>,
    /// The captures it leaves out, by group ID.
    omitted: BTreeMap<SourceId, CaptureOmission>,
}

/// Why a tick leaves a group's capture out, so only the bonds priced on its curves fail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CaptureOmission {
    /// It was fitted on another UTC date than the tick's, or on values read after its cutoff.
    Unreadable,
    /// With it, the snapshot holds more than one may.
    PastBounds,
}

impl CaptureOmission {
    fn as_str(self) -> &'static str {
        match self {
            Self::Unreadable => "it was fitted on another UTC date, or on later values",
            Self::PastBounds => {
                "with it, a snapshot holds more curves, inputs or bytes than it may"
            }
        }
    }
}

impl TickCurves {
    /// Put them in `request`: the native records, and the captures the snapshot holds with
    /// every other curve `request` holds. Past the snapshot's bounds captures are left out
    /// whole, the last by group ID first. The captures left out.
    fn assemble(mut self, request: &mut SnapshotAssembly) -> BTreeMap<SourceId, CaptureOmission> {
        request.curve_recipes = self.recipes;
        request.calibrations = self.calibrations;
        while !crate::snapshot::is_within_curve_bounds(request) {
            let Some(capture) = request.calibrations.pop() else {
                break;
            };
            let group_id = capture.graph_id.clone();
            self.omitted.insert(group_id, CaptureOmission::PastBounds);
        }
        for capture in &request.calibrations {
            observe_capture_age(capture, request.as_of);
        }
        self.omitted
    }
}

/// Whether a tick at `as_of`, knowing what was recorded by `known_at`, may read `capture`:
/// on the UTC date its values were read, which a Live capture records, whatever curves it
/// fits, and no earlier than that read. Its fit is held by its section, so this compares
/// times only. One a tick may not read is left out, so only the bonds priced on its curves
/// fail, not the tick.
fn is_readable(capture: &SharedCalibration, as_of: UtcTimestamp, known_at: UtcTimestamp) -> bool {
    capture.recorded_at.datetime().date_naive() == as_of.datetime().date_naive()
        && crate::calibration_replay::replay_calibration(capture, as_of, known_at).is_ok()
}

fn observe_capture_age(capture: &SharedCalibration, as_of: UtcTimestamp) {
    let age = as_of.datetime() - capture.source_time.datetime();
    crate::telemetry::record(
        crate::telemetry::LIVE_CAPTURE_AGE_SECONDS,
        age.as_seconds_f64(),
    );
}

/// Add to `records` `root`'s record and those of every curve it depends on, each found by
/// `find`, where every one is found; otherwise add none.
fn add_with_dependencies<'a>(
    records: &mut Vec<SnapshotCurveRecipe>,
    root: &CurveId,
    find: impl Fn(&CurveId) -> Option<&'a SnapshotCurveRecipe>,
) {
    let by_id = |id: &str| find(&CurveId::new(id).ok()?);
    let Some(found) = find(root).and_then(|record| record.self_and_dependencies(by_id)) else {
        return;
    };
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
    Built(&'a CurveInstances),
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
    /// A calibrated group's fit landed.
    Fitted(Box<LandedFit>),
}

/// The notices the Live curves follow: changed observations, reference commits and landed
/// fits. With none, it never gives a signal.
#[derive(Default)]
pub(super) struct CurveSignals {
    observations: Option<Receiver<ObservationNotice>>,
    commits: Option<Receiver<ReferenceCommitNotice>>,
    fits: Option<mpsc::UnboundedReceiver<LandedFit>>,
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
                fit = or_never(self.fits.as_mut().map(mpsc::UnboundedReceiver::recv)) => match fit {
                    Some(fit) => return CurveSignal::Fitted(Box::new(fit)),
                    None => self.fits = None,
                },
            }
        }
    }

    /// A signal already queued, without waiting. Commits come first: they are few, and one
    /// can retire a group whose curves a quote would otherwise still price on. Landed fits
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
        if let Some(fits) = &mut self.fits {
            match fits.try_recv() {
                Ok(fit) => return Some(CurveSignal::Fitted(Box::new(fit))),
                Err(mpsc::error::TryRecvError::Disconnected) => self.fits = None,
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

/// Whether a record among a group's `references` names calendar `calendar_id`, whether or
/// not a version of it was in force when they were read.
fn names_calendar(references: &GroupReferences, calendar_id: &ReferenceDataId) -> bool {
    references
        .values()
        .flat_map(MasterDefinition::calendar_ids)
        .any(|named| named == calendar_id)
}

/// Whether a record among a group's `references` names inflation index `index_id`, whether
/// or not a version of it, or any of its levels, was in effect when they were read.
fn names_inflation_index(references: &GroupReferences, index_id: &IndexId) -> bool {
    references
        .values()
        .filter_map(MasterDefinition::inflation_index_id)
        .any(|named| named == index_id)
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
        captured_inputs, first_versions, fixing, usd_group, with_unpublished_policy, zero_rates,
        Rates,
    };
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
            awaited_fixings: Vec::new(),
            is_idle: false,
        }
    }

    fn built(recipes: Option<Vec<SnapshotCurveRecipe>>) -> Built {
        Built {
            at: time("2026-12-07T10:00:00Z"),
            curves: recipes.map(|recipes| CurveInstances {
                recipes,
                calibrations: vec![],
            }),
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
            fits: None,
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

    /// What lands for group `group_id`'s fit, started under selection `epoch` on values
    /// read at `read_at`, none of which goes stale: `build`.
    fn landed_build(
        group_id: &ReferenceDataId,
        epoch: u64,
        read_at: UtcTimestamp,
        build: Result<CurveBuild, SetCurvesError>,
    ) -> CurveSignal {
        CurveSignal::Fitted(Box::new(LandedFit {
            ticket: FitTicket {
                group_id: group_id.clone(),
                epoch,
                read_at,
                stale_at: None,
            },
            build,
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
            projected_fixings: Vec::new(),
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
        live.groups.insert(usd(), fitting);
        live.fitting.insert(usd());
        let reread_at = time("2026-12-07T10:01:00Z");
        live.reread_at = Some(reread_at);
        let now = time("2026-12-07T10:00:01Z");

        // While it fits, the group is neither due nor waited for.
        assert!(!live.is_due(&usd(), &live.groups[&usd()], now));
        assert_eq!(live.next_due(now), reread_at);

        live.note(landed(0, "2026-12-07T10:00:00.100Z"), now);
        assert!(live.fitting.is_empty());
        let landed = &live.groups[&usd()];
        let built = landed.built.as_ref().unwrap();
        assert_eq!(built.at, time("2026-12-07T10:00:00.100Z"));
        assert!(built.curves.is_some());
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
        live.groups.insert(usd(), group(rebuild, &["D.OIS"]));
        live.fitting.insert(usd());
        let build = CurveBuild {
            instances: overnight_curve(),
            projected_fixings: vec![projected],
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

    /// `USD`'s curves once the fit due at `now`, on `rates` as observed by then, has landed.
    async fn fitted_at<'a>(
        live: &'a mut LiveCurves,
        signals: &mut CurveSignals,
        rates: &Rates,
        now: UtcTimestamp,
    ) -> &'a CurveInstances {
        live.observations = Arc::new(read_values(now, rates.values.clone()));
        assert_eq!(live.next_due(now), now);
        live.build_due(now).await.unwrap();
        assert!(live.fitting.contains(&usd()), "a fit is due at {now:?}");
        live.note(signals.next().await, now);
        assert_eq!(live.build_due(now).await.unwrap(), Some(now));
        live.groups[&usd()]
            .built
            .as_ref()
            .unwrap()
            .curves
            .as_ref()
            .unwrap()
    }

    /// The day's own term rates are projected until they are due, projected again while they
    /// are late, on indicative curves, and read by one fit within a minute of being posted.
    #[tokio::test]
    async fn a_group_follows_its_days_rates_through_their_publication() {
        let (_dir, mut live, mut signals) =
            live_curves_and_signals(Date::from_ymd(2026, 10, 7).unwrap());
        let mut rates = Rates::new();
        rates.publish_term_rates_same_day(12 * 3_600);
        for value in rates.values.values_mut() {
            value.source_time = time("2026-10-07T09:55:00Z");
        }
        let command = convex_ports::reference_repository::ReferenceCommand {
            idempotency_key: convex_core::contracts::RequestId::new("usd").unwrap(),
            changes: Vec::new(),
            master_changes: first_versions(
                &rates,
                with_unpublished_policy(usd_group(), "ForecastUntilHeld"),
            ),
        };
        let committed_at = time("2026-10-01T00:00:00Z");
        live.reference.commit(&command, committed_at).await.unwrap();
        let read = |curves: &CurveInstances| {
            let quality = curves.calibrations[0].quality;
            let fixings = captured_inputs(curves).fixings.len();
            (quality, fixings, zero_rates(curves, "P.3M"))
        };

        let opened_at = time("2026-10-07T10:00:00Z");
        let open = read(fitted_at(&mut live, &mut signals, &rates, opened_at).await);
        assert_eq!((open.0, open.1), (DataQuality::Valid, 0));
        assert_eq!(
            live.build_due(time("2026-10-07T11:59:59Z")).await.unwrap(),
            None
        );
        assert!(live.fitting.is_empty());

        let due_at = time("2026-10-07T12:00:00Z");
        let late = read(fitted_at(&mut live, &mut signals, &rates, due_at).await);
        assert_eq!(late, (DataQuality::Indicative, 0, open.2));
        assert_eq!(
            live.build_due(time("2026-10-07T12:01:00Z")).await.unwrap(),
            None
        );
        assert!(live.fitting.is_empty());

        let posted = ["USD.TERM3M", "USD.TERM6M"]
            .map(|index_id| fixing(index_id, "2026-10-07", "0.0361", "2026-10-07T12:01:30Z"));
        live.fixings.publish(&posted).await.unwrap();
        let read_at = time("2026-10-07T12:02:00Z");
        let settled = read(fitted_at(&mut live, &mut signals, &rates, read_at).await);
        assert_eq!((settled.0, settled.1), (DataQuality::Valid, 2));
        assert_ne!(settled.2, late.2);
        assert_eq!(
            live.build_due(time("2026-10-07T12:03:00Z")).await.unwrap(),
            None
        );
        assert!(live.fitting.is_empty());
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
        let missing = || CurveInstanceError::MissingFixings(vec![term_sofr()]);
        let not_entitled = || CurveInstanceError::FixingsNotEntitled(vec![term_sofr()]);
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
            live.groups
                .insert(usd(), group(UpdateFrequency::Immediate {}, &["D.OIS"]));
            live.fitting.insert(usd());
            live.note(
                landed_build(&usd(), 0, read_at, Err(refusal.into())),
                read_at,
            );
            assert!(live.groups[&usd()].built.as_ref().unwrap().curves.is_none());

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
        live.fitting.insert(usd());
        let unread = SetCurvesError::FixingsUnavailable(TraitError::DatabaseError("closed".into()));
        let now = time("2026-12-07T11:05:01Z");
        let read_at = time("2026-12-07T11:05:00Z");
        live.note(landed_build(&usd(), 0, read_at, Err(unread)), now);
        let group = &live.groups[&usd()];
        assert_eq!(group.built.as_ref().unwrap().at, time(first_read_at));
        assert_eq!(group.due, Some(time("2026-12-07T11:05:02Z")));
        assert_eq!(live.landed_at, None, "nothing is valued again");
        assert!(live.fitting.is_empty());
    }

    #[tokio::test]
    async fn a_fit_for_a_selection_read_since_is_discarded_and_its_group_fits_again() {
        let (_dir, mut live) = live_curves(Date::from_ymd(2026, 12, 7).unwrap());
        let reselected_at = time("2026-12-07T10:00:00.500Z");
        let mut fitting = group(UpdateFrequency::Immediate {}, &["D.OIS"]);
        // The selection read since made every group due, and counted itself.
        fitting.due = Some(reselected_at);
        live.groups.insert(usd(), fitting);
        live.fitting.insert(usd());
        live.selection_epoch = 1;
        let now = time("2026-12-07T10:00:01Z");

        live.note(landed(0, "2026-12-07T10:00:00Z"), now);
        let group = &live.groups[&usd()];
        assert!(
            group.built.is_none(),
            "a fit of the old selection is not read"
        );
        assert!(
            live.is_due(&usd(), group, now),
            "it fits again for the selection read"
        );
        assert_eq!(live.landed_at, None);
    }

    #[tokio::test]
    async fn a_calibrated_group_is_refused_while_another_group_defines_a_curve_of_it() {
        let (_dir, mut live) = live_curves(Date::from_ymd(2026, 12, 7).unwrap());
        for (group_id, curve_id) in [(eur(), "D.ESTR"), (usd(), "D.OIS")] {
            let mut calibrated = group(UpdateFrequency::Immediate {}, &[curve_id]);
            calibrated.built = Some(built(Some(Vec::new())));
            live.groups.insert(group_id, calibrated);
        }
        let now = time("2026-12-07T11:00:00Z");
        let is_fitted = |live: &LiveCurves, group_id: &ReferenceDataId| {
            let group = &live.groups[group_id];
            !group.is_idle && group.built.as_ref().unwrap().curves.is_some()
        };
        let fitted = [eur(), usd()];

        // Each keeps its last fit while no other group defines its curves.
        live.refuse_contested(&fitted, now);
        assert!(is_fitted(&live, &eur()) && is_fitted(&live, &usd()));

        // A capture restores its curves, so a group whose curve another defines loses its
        // last fit and waits for the selection. The other keeps its own.
        let twice = group(UpdateFrequency::Immediate {}, &["D.ESTR"]);
        live.groups
            .insert(ReferenceDataId::new("TWICE").unwrap(), twice);
        live.refuse_contested(&fitted, now);
        assert!(!is_fitted(&live, &eur()));
        assert_eq!(live.groups[&eur()].due, None);
        assert!(is_fitted(&live, &usd()));
        assert!(matches!(
            live.source(&CurveId::new("D.ESTR").unwrap()),
            CurveSource::Missing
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
        for curve_id in ids(&["D.OIS", "P.SOFR"]) {
            assert!(matches!(live.source(&curve_id), CurveSource::Missing));
        }
    }

    #[tokio::test]
    async fn a_tick_reads_each_groups_last_fit_and_a_failed_group_leaves_the_others() {
        let (_dir, mut live) = live_curves(Date::from_ymd(2026, 10, 2).unwrap());
        let now = time("2026-10-02T15:30:00Z");
        let both: [(&str, &[&str]); 2] = [("USD", &["USD-FIXTURE"]), ("EUR", &["EUR-FIXTURE"])];
        assert!(live.select(Some(selection(&both, &[])), now));
        let epoch = live.selection_epoch;
        live.fitting = BTreeSet::from([eur(), usd()]);
        let usd_capture = deposit_capture();
        let eur_capture = deposit_capture_of("EUR", "EUR-FIXTURE");
        let read_at = usd_capture.source_time;
        let required = ids(&["USD-FIXTURE", "EUR-FIXTURE"]);
        let is_read = |tick: &TickCurves, captures: &[&SharedCalibration]| {
            tick.calibrations.len() == captures.len()
                && (tick.calibrations.iter().zip(captures)).all(|(held, fit)| held.ptr_eq(fit))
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
        live.fitting.insert(eur());
        let refitted = deposit_capture_of("EUR", "EUR-FIXTURE");
        live.note(landed_fit(&eur(), epoch, read_at, captured(&refitted)), now);
        let tick = live.read(&required, now, now).await.unwrap();
        assert!(is_read(&tick, &[&refitted, &usd_capture]));
        // So does one that fails: only EUR's curve is missing.
        live.fitting.insert(eur());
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
        assert_eq!(live.omitted_captures, BTreeMap::from([unreadable]));
        live.groups.get_mut(&eur()).unwrap().built =
            fitted_group(&["EUR-FIXTURE"], &eur_capture).built;
        live.read_into(&mut request).await.unwrap();
        assert_eq!(captured_groups(&request), ["EUR", "USD"]);
        assert!(live.omitted_captures.is_empty());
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
            inputs,
            expected: serde_json::json!({}),
        };
        crate::calibration_replay::capture_calibration(record, at, at).unwrap()
    }

    /// A group defining `curves` whose last fit is `capture`.
    fn fitted_group(curves: &[&str], capture: &SharedCalibration) -> Group {
        let mut fitted = group(UpdateFrequency::Immediate {}, curves);
        fitted.built = Some(Built {
            at: capture.source_time,
            curves: Some(captured(capture)),
        });
        fitted
    }

    #[test]
    fn a_group_keeps_its_build_for_the_same_curves_and_its_capture_while_calibrated() {
        let capture = deposit_capture();
        let curves = |curve_names: &[&str]| ids(curve_names).into_iter().collect::<BTreeSet<_>>();
        let both = ["USD-FIXTURE", "P.SOFR"];
        let fitted = || fitted_group(&both, &capture);
        assert!(fitted().kept_build(&curves(&both), true).is_some());
        // A group that drops a curve, or that becomes native while its last fit still runs,
        // keeps no capture: its curves are read as stored until it is built again.
        assert!(fitted()
            .kept_build(&curves(&["USD-FIXTURE"]), true)
            .is_none());
        assert!(fitted().kept_build(&curves(&both), false).is_none());
        // A native build is read until a group that becomes calibrated lands its first fit.
        let mut native = group(UpdateFrequency::Immediate {}, &["USD-FIXTURE"]);
        native.built = Some(built(Some(Vec::new())));
        assert!(native.kept_build(&curves(&["USD-FIXTURE"]), true).is_some());
    }

    /// A selection of the groups `calibrated` and `native`, each its ID and its curves, as
    /// read for [`REQUIRED`].
    fn selection(calibrated: &[(&str, &[&str])], native: &[(&str, &[&str])]) -> Selection {
        let effective = |mut definition: serde_json::Value| {
            definition["effective"] = serde_json::json!({"from": "2025-01-01T00:00:00Z"});
            definition["provenance"] =
                serde_json::json!({"source": "fixture", "evidence_reference": "live-curves"});
            definition
        };
        let in_force = |(group_id, curves): &(&str, &[&str]), form: &str| {
            let definitions = curves
                .iter()
                .map(|curve_id| {
                    serde_json::from_value(effective(serde_json::json!({
                        "curve_id": curve_id, "currency": "USD", "form": {"kind": form},
                        "construction": {}, "nodes": [], "depends_on": [],
                    })))
                    .unwrap()
                })
                .collect();
            let group = effective(serde_json::json!({"group_id": group_id, "curves": curves}));
            let group = serde_json::from_value(group).unwrap();
            (
                ReferenceDataId::new(*group_id).unwrap(),
                crate::market_data_sets::GroupInForce::of(group, definitions),
            )
        };
        let groups: BTreeMap<_, _> = calibrated
            .iter()
            .map(|group| in_force(group, "calibrated"))
            .chain(native.iter().map(|group| in_force(group, "nodes")))
            .collect();
        Selection {
            references: groups
                .iter()
                .filter(|(_, group)| {
                    let mut curve_ids = group.curve_ids().iter();
                    curve_ids.any(|id| REQUIRED.contains(&id.as_str()))
                })
                .map(|(group_id, _)| (group_id.clone(), BTreeMap::new()))
                .collect(),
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
        live.fitting.insert(usd());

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
        assert!(tick.calibrations[0].ptr_eq(&aaa_capture));
        assert!(live.groups[&usd()].built.is_none());

        // USD's fit landing for the earlier selection changes neither.
        let stale = landed_fit(&usd(), usd_epoch, read_at, captured(&usd_capture));
        live.note(stale, at);
        let tick = live.read(&required, at, at).await.unwrap();
        assert!(tick.calibrations[0].ptr_eq(&aaa_capture));
        assert!(live.groups[&usd()].built.is_none());
        assert!(live.fitting.is_empty());
    }

    #[tokio::test]
    async fn a_fit_landing_after_midnight_is_valued_at_its_read_before_the_next_date_refuses_it() {
        let (_dir, mut live) = live_curves(Date::from_ymd(2026, 12, 7).unwrap());
        let selected = selection(&[("USD", &["D.OIS"])], &[]);
        assert!(live.select(Some(selected), time("2026-12-07T23:00:00Z")));
        let now = time("2026-12-08T00:00:01Z");
        live.reread_at = Some(time("2026-12-08T01:00:00Z"));
        live.observations = Arc::new(read_values(now, BTreeMap::new()));
        live.fitting.insert(usd());
        let fit_read_at = time("2026-12-07T23:59:59Z");
        live.note(landed(live.selection_epoch, "2026-12-07T23:59:59Z"), now);
        let is_fitted =
            |live: &LiveCurves| live.groups[&usd()].built.as_ref().unwrap().curves.is_some();

        // The fit is valued first, at its read on 7 December.
        assert_eq!(live.build_due(now).await.unwrap(), Some(fit_read_at));
        assert!(is_fitted(&live));
        // Then the build on 8 December refuses the group: the runtime settled the day before.
        assert_eq!(live.build_due(now).await.unwrap(), Some(now));
        assert!(!is_fitted(&live));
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
        live.fitting = BTreeSet::from([eur(), usd()]);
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
                calibrations: captures.to_vec(),
                ..TickCurves::default()
            };
            let omitted = tick.assemble(&mut request);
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
            let calibrations = vec![
                sized("EUR", "EUR-FIXTURE", half),
                sized("USD", "USD-FIXTURE", usd_bytes),
            ];
            let tick = TickCurves {
                calibrations,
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
        live.groups
            .insert(usd(), fitted_group(&["USD-FIXTURE"], &capture));
        let required = ids(&["USD-FIXTURE"]);

        let later = time("2026-10-02T15:30:00Z");
        let tick = live.read(&required, later, later).await.unwrap();
        assert!(tick.recipes.is_empty());
        let held = &tick.calibrations[0];
        // Every tick shares the section, and the fit made when it was sealed.
        assert!(held.ptr_eq(&capture));
        assert!(held
            .built::<crate::calibration_replay::FittedCalibration>()
            .is_some());

        for at in ["2026-10-02T14:59:59Z", "2026-10-03T00:00:00Z"] {
            let tick = live.read(&required, time(at), time(at)).await.unwrap();
            assert!(tick.calibrations.is_empty(), "{at}");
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
        live.groups.insert(usd(), fitting);
        live.fitting.insert(usd());

        live.note(
            landed(0, "2026-12-07T10:01:00Z"),
            time("2026-12-07T10:01:00.500Z"),
        );
        assert_eq!(live.groups[&usd()].due, Some(time("2026-12-07T10:02:00Z")));
    }

    /// A group reads again on a commit to a calendar a record it reads names, though no
    /// version of the calendar was in force when it was read.
    #[test]
    fn a_group_reads_again_for_a_calendar_its_records_name() {
        use crate::floating_valuation::tests::{index, sofr};
        let index = index(sofr());
        let named = index.calendar_id.clone();
        let references: GroupReferences = BTreeMap::from([(
            (
                MasterKey::RateIndex(index.rate_index_id.clone()),
                Version::FIRST,
            ),
            MasterDefinition::RateIndex(Box::new(index)),
        )]);
        assert!(names_calendar(&references, &named));
        assert!(!names_calendar(
            &references,
            &ReferenceDataId::new("TARGET").unwrap()
        ));
    }

    /// An inflation curve builds again as soon as its index's next level is committed, and
    /// one of another index's asks for nothing.
    #[tokio::test]
    async fn a_committed_index_level_builds_its_curves_again() {
        let (_dir, mut live) = live_curves(Date::from_ymd(2026, 12, 17).unwrap());
        let reference = live.reference.clone();
        let commit = |id: &'static str, changes: Vec<serde_json::Value>, at: &'static str| {
            let reference = reference.clone();
            let command = convex_ports::reference_repository::ReferenceCommand {
                idempotency_key: convex_core::contracts::RequestId::new(id).unwrap(),
                changes: Vec::new(),
                master_changes: changes
                    .into_iter()
                    .map(|change| serde_json::from_value(change).unwrap())
                    .collect(),
            };
            async move {
                let committed = reference.commit(&command, time(at)).await.unwrap();
                let keys = committed.master_records.iter();
                keys.map(|record| record.definition.key())
                    .collect::<Vec<_>>()
            }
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
            let curves = group.built.as_ref().unwrap().curves.as_ref().unwrap();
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
        live.note(CurveSignal::Committed(Arc::from(committed)), now);
        assert_eq!(live.next_due(now), now);
        live.build_due(now).await.unwrap();
        assert_eq!(
            published(&live),
            (DataQuality::Valid, vec![330.0, 330.25, 329.9])
        );
    }
}
