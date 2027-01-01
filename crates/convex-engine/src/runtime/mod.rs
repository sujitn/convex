//! One bounded event-driven pricing lifecycle. See `RUNTIME.md` for acknowledgment and recovery.
#![forbid(unsafe_code)]

mod actor;
mod curve_builds;
mod live_curve_groups;
mod live_curves;
mod override_trial;
mod summary;
mod worker;
use crate::{
    calendars::ResolvedCalendars,
    context::NumericalSettings,
    snapshot::{SnapshotAssembler, SnapshotAssembly},
    CalculationGraph, EngineError, LateFixing,
};
use actor::Actor;
use convex_core::contracts::*;
use convex_ports::{
    fixing::FixingRepository,
    market_data::{QuoteEventSource, QuoteSource, StreamError, StreamReceiver},
    quote_event::QuoteEvent,
    runtime::{
        PublishedValuation, ResultPublisher, RuntimeCheckpoint, RuntimeStore, MAX_RUNTIME_EVENTS,
    },
    snapshot::{content_digest, MarketSnapshot, SnapshotRepository},
    TraitError,
};
pub(crate) use curve_builds::CurveBuilds;
pub use live_curve_groups::{
    CurveGroupStatus, CurveRates, LiveCurve, LiveCurveBuild, LiveCurveGroup, LiveCurveGroups,
    LiveCurveNode,
};
pub use override_trial::{BrokenCurveGroup, CurveGroupTrial, OverrideTrial};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, sync::Arc, time::Duration};
use thiserror::Error;
use tokio::sync::{broadcast, mpsc, oneshot, watch, Mutex};
pub(crate) use worker::accepted;

pub use convex_ports::configuration::RuntimeMode;

/// Instruments one runtime values at most: a Live one's. A Captured or Replay
/// runtime values at most 256 ([`RuntimeMode::max_instruments`]). A WebSocket session
/// can follow at most this many.
pub const MAX_RUNTIME_INSTRUMENTS: usize = RuntimeMode::Live.max_instruments();

/// Records the results broadcast holds: a tick that publishes every instrument, twice
/// over, overruns no reader that keeps up.
const RESULT_BROADCAST: usize = 2 * MAX_RUNTIME_INSTRUMENTS;

/// One page of a runtime's current results, in instrument ID order.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RuntimeResultsPage {
    /// The current record of each instrument on the page, shared with the runtime.
    pub results: Vec<Arc<PublishedValuation>>,
    /// The page's last instrument when more follow; the next page starts after it.
    pub next_after: Option<String>,
    /// More instruments follow this page.
    pub more: bool,
}

/// A bounded fixed-bullet universe over one exact quantitative configuration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimePlan {
    /// Application format.
    pub schema_version: u32,
    /// Durable checkpoint/publication namespace.
    pub runtime_id: SourceId,
    /// Explicit data-time profile.
    pub mode: RuntimeMode,
    /// Exact initial reference/configuration/curve pins and quote requirements.
    pub assembly: SnapshotAssembly,
    /// Initial captured trace. Replay obtains its trace only from its source; Live has none.
    pub seed_events: Vec<QuoteEvent>,
    /// Explicit settlement; change requires a new runtime identity/plan.
    pub settlement_date: BusinessDate,
    /// Composition-root build identity, retained in every context/result.
    pub build_id: ModelId,
    /// Supported fixed-bullet mid measures; unsupported measures fail setup.
    pub measures: Vec<MeasureId>,
    /// Existing compiled numerical policy and bump settings.
    pub numerical_settings: NumericalSettings,
}
impl RuntimePlan {
    /// Validate the operational slice without substituting terms, curves, units or models.
    pub fn validate(&self) -> Result<(), RuntimeError> {
        crate::calibration_replay::rebuild_captured_curves(
            &self.assembly.curve_recipes,
            &self.assembly.calibrations,
            self.assembly.as_of,
            self.assembly.known_at,
        )
        .map_err(TraitError::from)?;
        if self.schema_version != 1
            || self.assembly.generation.get() != 1
            || self.assembly.instruments.is_empty()
            || self.assembly.quotes.len() != self.assembly.instruments.len()
            || self.seed_events.len() > MAX_RUNTIME_EVENTS
            || self.measures.is_empty()
            || !self.assembly.fixings.is_empty()
            // Each snapshot request names the plan's settlement.
            || self.assembly.settlement_date.is_some()
            || self.numerical_settings.policy_id.as_str() != crate::snapshot::BOND_NUMERICAL_POLICY
            || self.numerical_settings.bump_bps.get() <= 0.0
            || self.numerical_settings.bump_bps.get() > 10000.0
            // Replay reads its trace from the source; Live takes market data only from its subscription.
            || (self.mode != RuntimeMode::Captured && !self.seed_events.is_empty())
        {
            return Err(RuntimeError::Configuration(
                "invalid/unsupported runtime plan",
            ));
        }
        if self.assembly.instruments.len() > self.mode.max_instruments() {
            return Err(RuntimeError::Configuration(
                if self.mode == RuntimeMode::Live {
                    "a Live runtime plan values at most 4,096 instruments"
                } else {
                    "a Captured or Replay runtime plan values at most 256 instruments"
                },
            ));
        }
        // Each instrument has one quote; as many quotes as instruments, so each quote
        // belongs to one instrument.
        let mut quotes = std::collections::BTreeMap::new();
        for quote in &self.assembly.quotes {
            if quote.quoted_by.is_some() {
                return Err(RuntimeError::Configuration(
                    "a runtime plan reads each quote by its bond's rule, never a quoting method of its own",
                ));
            }
            let count = quotes
                .entry(quote.key.instrument_id.as_str())
                .or_insert(0usize);
            *count = count.saturating_add(1);
        }
        let mut ids = std::collections::BTreeSet::new();
        for pin in &self.assembly.instruments {
            if !ids.insert(&pin.instrument_id) || quotes.get(pin.instrument_id.as_str()) != Some(&1)
            {
                return Err(RuntimeError::Configuration(
                    "one unique reference and selected quote source per instrument are required",
                ));
            }
        }
        // Each measure is published by at least one product model; duplicates are refused.
        let mut measures = std::collections::BTreeSet::new();
        for measure in &self.measures {
            if !measures.insert(measure)
                || !(measure.as_str() == crate::snapshot::G_SPREAD_MEASURE
                    || crate::snapshot::is_swap_measure(measure.as_str())
                    || crate::optional_valuation::PRODUCT_MODELS
                        .iter()
                        .any(|model| {
                            crate::optional_valuation::product_measures(model)
                                .contains(&measure.as_str())
                        }))
            {
                return Err(RuntimeError::Configuration(
                    "unsupported/duplicate runtime measure",
                ));
            }
        }
        for event in &self.seed_events {
            event.validate()?;
        }
        Ok(())
    }
    /// Construct the exact context used by runtime workers for this declared instrument.
    pub fn context(
        &self,
        snapshot: &MarketSnapshot,
        instrument: &InstrumentId,
    ) -> Result<crate::context::ValuationContext, RuntimeError> {
        self.validate()?;
        worker::context(
            self,
            snapshot,
            worker::plan_pin(self, instrument)?,
            &ResolvedCalendars::default(),
        )
    }
    /// [`RuntimePlan::context`] of one of this plan's pins, for a plan its caller has
    /// validated: neither the plan nor its pins are walked again. Calendars are resolved
    /// through `calendars`.
    pub(crate) fn validated_context(
        &self,
        snapshot: &MarketSnapshot,
        pin: &convex_ports::configuration::InstrumentPin,
        calendars: &ResolvedCalendars,
    ) -> Result<crate::context::ValuationContext, RuntimeError> {
        worker::context(self, snapshot, pin, calendars)
    }
    fn digest(&self) -> Result<String, RuntimeError> {
        self.validate()?;
        let bytes = serde_json::to_vec(self)
            .map_err(|_| RuntimeError::Configuration("plan serialization failed"))?;
        if bytes.len() > convex_ports::snapshot::MAX_SNAPSHOT_BYTES {
            return Err(RuntimeError::CapacityExceeded);
        }
        Ok(content_digest(b"convex.runtime-plan.v1\0", &bytes))
    }
}
/// Genuine data-input boundary; source ownership is transferred to the lifecycle exactly once.
pub enum RuntimeInput {
    /// Bounded, acknowledged `PricingEngine::submit_update` calls.
    Captured,
    /// Pull-based canonical source, such as `FileQuoteReplay`.
    Replay(Box<dyn QuoteEventSource>),
    /// Subscribed quote source, such as the server's HTTP quote ingress.
    Live(Arc<dyn QuoteSource>),
}
/// Runtime I/O dependencies. All pricing dependencies are resolved before CPU work begins.
pub struct RuntimeServices {
    /// Exact declared operating universe.
    pub plan: RuntimePlan,
    /// Immutable content-addressed input storage.
    pub snapshots: Arc<dyn SnapshotRepository>,
    /// Publication-aware fixings; this fixed-bullet slice requires no fixing keys.
    pub fixings: Arc<dyn FixingRepository>,
    /// Durable accepted-work and result/outbox storage.
    pub store: Arc<dyn RuntimeStore>,
    /// Canonical publication; failure remains undelivered in the checkpoint.
    pub publisher: Arc<dyn ResultPublisher>,
    /// Owned input path.
    pub input: RuntimeInput,
}
/// The time a runtime reads: a Live runtime's cutoffs, its deadlines and the moment it
/// stamps each result calculated at. The wall clock unless the engine is built with
/// another ([`crate::PricingEngineBuilder::with_runtime_clock`]), which must advance at
/// the wall clock's pace: the runtime waits for a deadline on a monotonic timer.
pub trait RuntimeClock: Send + Sync {
    /// The current time.
    fn now(&self) -> chrono::DateTime<chrono::Utc>;
}
/// The system's UTC clock.
#[derive(Debug, Default, Clone, Copy)]
pub struct WallClock;
impl RuntimeClock for WallClock {
    fn now(&self) -> chrono::DateTime<chrono::Utc> {
        chrono::Utc::now()
    }
}
/// `clock`'s time as a timestamp.
pub(super) fn time_of(clock: &dyn RuntimeClock) -> Result<UtcTimestamp, RuntimeError> {
    UtcTimestamp::from_datetime(clock.now()).map_err(|_| RuntimeError::Source)
}
/// Setup refusal when no plan measure is published by an instrument's own model.
pub(crate) const NO_APPLICABLE_MEASURE: &str =
    "no requested measure applies to this instrument's product";
/// Lifecycle failure classes contain no provider credentials or raw records.
#[derive(Debug, Clone, Error, PartialEq, Eq)]
pub enum RuntimeError {
    /// Invalid/unsupported configured capability.
    #[error("RUNTIME_CONFIGURATION: {0}")]
    Configuration(&'static str),
    /// Lifecycle does not permit the operation.
    #[error("RUNTIME_STATE: {0}")]
    State(&'static str),
    /// Bounded admission or retained state is full.
    #[error("RUNTIME_CAPACITY_EXCEEDED")]
    CapacityExceeded,
    /// Durable acceptance/recovery could not be verified.
    #[error("RUNTIME_STORAGE_UNAVAILABLE")]
    Storage,
    /// A published input/result has unsupported or corrupt lineage.
    #[error("RUNTIME_RECOVERY_CONFLICT")]
    RecoveryConflict,
    /// Output acknowledgment failed; retry the unchanged outbox after restart.
    #[error("RUNTIME_PUBLICATION_UNAVAILABLE")]
    Publication,
    /// Bounded I/O budget expired. Accepted work remains checkpointed.
    #[error("RUNTIME_DEADLINE_EXCEEDED")]
    Deadline,
    /// Worker join or graph commit failed.
    #[error("RUNTIME_WORKER_FAILED")]
    Worker,
    /// Live delivery lost continuity, or replay decode/prefix verification failed.
    #[error("RUNTIME_SOURCE_FAILED")]
    Source,
}
impl From<TraitError> for RuntimeError {
    fn from(value: TraitError) -> Self {
        match value {
            TraitError::CapacityExceeded => Self::CapacityExceeded,
            TraitError::Conflict(_) | TraitError::InvalidInput(_) | TraitError::Unsupported(_) => {
                Self::RecoveryConflict
            }
            _ => Self::Storage,
        }
    }
}
/// Explicit lifecycle phase; liveness, dependency readiness and data quality are distinct.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RuntimePhase {
    /// No lifecycle started.
    New,
    /// Verifying exact dependencies and restoring work.
    Starting,
    /// Dependencies restored, current context valid and outbox acknowledged.
    Ready,
    /// Dependencies restored, but required data is missing/nonvalid or delivery was lost.
    Degraded,
    /// Admission closed; draining accepted work and joined workers.
    Draining,
    /// All owned tasks have joined.
    Stopped,
    /// A typed failure stopped acceptance; checkpoint remains recoverable.
    Failed,
    /// Explicit idle demo with no production calculations.
    Demo,
}
/// Low-cardinality operator status. This is never strategy/execution readiness.
#[derive(Debug, Clone, Serialize)]
pub struct RuntimeHealth {
    /// Lifecycle state.
    pub phase: RuntimePhase,
    /// Only valid configured runtime data satisfies analytics readiness.
    pub ready: bool,
    /// Explicit operating data-time profile, absent in idle demo/unconfigured state.
    pub mode: Option<RuntimeMode>,
    /// Latest frozen snapshot data condition.
    pub quality: DataQuality,
    /// Current results that are not `Complete` with an accepted quality. Readiness needs
    /// one accepted result, not every one.
    pub failed_instruments: usize,
    /// Instruments the running plan values.
    pub configured_instruments: usize,
    /// Current results that are `Complete` with an accepted quality.
    pub valued_instruments: usize,
    /// Published input identity, when available.
    pub snapshot_id: Option<SnapshotId>,
    /// Restored/accepted target generation.
    pub generation: u64,
    /// Durable result revision; never resets on restart.
    pub revision: u64,
    /// Number of undelivered result records.
    pub pending_publications: usize,
    /// Rate fixings past their publication time and not held, which the curves the runtime
    /// builds, its floating rate notes or its configured swaps observe, by index and date.
    /// Only the Live runtime lists them, and readiness does not depend on them.
    pub late_fixings: Vec<LateFixing>,
    /// Finite replay reached its end. Historical context remains inspectable.
    pub replay_complete: bool,
    /// Stable failure classification without source text.
    pub failure: Option<String>,
    /// Configuration identity of the running plan.
    pub configuration_id: Option<SourceId>,
    /// Exact content version accepted by current work.
    pub configuration_version: Option<Version>,
    /// Active-pointer audit sequence accepted by current work, absent for older explicit plans.
    pub activation_revision: Option<Version>,
    /// Most recently requested durable selection; a mismatch closes readiness during application.
    pub desired_activation_revision: Option<Version>,
}
impl Default for RuntimeHealth {
    fn default() -> Self {
        Self {
            phase: RuntimePhase::New,
            ready: false,
            mode: None,
            quality: DataQuality::Invalid,
            failed_instruments: 0,
            configured_instruments: 0,
            valued_instruments: 0,
            snapshot_id: None,
            generation: 0,
            revision: 0,
            pending_publications: 0,
            late_fixings: Vec::new(),
            replay_complete: false,
            failure: None,
            configuration_id: None,
            configuration_version: None,
            activation_revision: None,
            desired_activation_revision: None,
        }
    }
}
/// Durable acceptance receipt; work may still be calculating after this is returned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcceptedUpdate {
    /// CAS revision proving accepted input persistence.
    pub checkpoint_revision: u64,
    /// Captured next generation.
    pub generation: Version,
    /// Atomic active selection pinned by this accepted work.
    pub activation_revision: Option<Version>,
}
struct QuoteCommand {
    event: QuoteEvent,
    as_of: UtcTimestamp,
    known_at: UtcTimestamp,
    reply: oneshot::Sender<Result<AcceptedUpdate, RuntimeError>>,
}
enum Command {
    /// Boxed: a Captured update already allocates its reply and checkpoints durably.
    Quote(Box<QuoteCommand>),
    RefreshConfiguration {
        at: UtcTimestamp,
        reply: oneshot::Sender<Result<AcceptedUpdate, RuntimeError>>,
    },
}
struct Lifecycle {
    services: Option<RuntimeServices>,
    commands: Option<mpsc::Sender<Command>>,
    stop: Option<watch::Sender<bool>>,
    task: Option<tokio::task::JoinHandle<Result<(), RuntimeError>>>,
    interactive_jobs: Vec<tokio::task::JoinHandle<()>>,
}
pub(crate) struct RuntimeController {
    lifecycle: Mutex<Lifecycle>,
    health: Arc<parking_lot::RwLock<RuntimeHealth>>,
    results: Arc<parking_lot::RwLock<Arc<[Arc<PublishedValuation>]>>>,
    /// The curve builds `results` were valued on, where the runtime builds curves.
    curve_builds: Arc<parking_lot::RwLock<Arc<CurveBuilds>>>,
    /// The plan's instruments in ID order, each with its place in the results table,
    /// which is in pin order.
    by_instrument: Box<[(String, usize)]>,
    /// Each planned bond's quote source, by instrument ID.
    quote_sources: BTreeMap<String, SourceId>,
    updates: broadcast::Sender<Arc<PublishedValuation>>,
    demo: bool,
    stopped: watch::Sender<bool>,
    build_id: Option<ModelId>,
    settlement_date: Option<BusinessDate>,
    configuration_id: Option<SourceId>,
    interactive_slots: Arc<tokio::sync::Semaphore>,
    clock: Arc<dyn RuntimeClock>,
}
/// The record of instrument `id`, which the plan pins at `place`. The table is in pin
/// order, as each tick's merge requires; a record found elsewhere is still the
/// instrument's.
fn record_of<'t>(
    table: &'t [Arc<PublishedValuation>],
    place: usize,
    id: &str,
) -> Option<&'t Arc<PublishedValuation>> {
    let values = |record: &&Arc<PublishedValuation>| {
        matches!(
            &record.result.provenance().subject,
            ValuationSubject::InstrumentVersion { instrument_id, .. }
                if instrument_id.as_str() == id
        )
    };
    table
        .get(place)
        .filter(values)
        .or_else(|| table.iter().find(values))
}
impl RuntimeController {
    pub(crate) fn new(
        services: Option<RuntimeServices>,
        demo: bool,
        concurrency: usize,
        clock: Arc<dyn RuntimeClock>,
    ) -> Self {
        let build_id = services.as_ref().map(|s| s.plan.build_id.clone());
        let settlement_date = services.as_ref().map(|s| s.plan.settlement_date);
        let configuration_id = services
            .as_ref()
            .map(|s| s.plan.assembly.configuration.id.clone());
        let mut by_instrument: Vec<(String, usize)> = services
            .as_ref()
            .map(|s| {
                s.plan
                    .assembly
                    .instruments
                    .iter()
                    .enumerate()
                    .map(|(at, pin)| (pin.instrument_id.as_str().to_owned(), at))
                    .collect()
            })
            .unwrap_or_default();
        by_instrument.sort_unstable();
        let quote_sources = services
            .iter()
            .flat_map(|s| &s.plan.assembly.quotes)
            .filter_map(|quote| {
                let source = SourceId::new(&quote.key.source).ok()?;
                Some((quote.key.instrument_id.as_str().to_owned(), source))
            })
            .collect();
        let (updates, _) = broadcast::channel(RESULT_BROADCAST);
        let (stopped, _) = watch::channel(false);
        Self {
            lifecycle: Mutex::new(Lifecycle {
                services,
                commands: None,
                stop: None,
                task: None,
                interactive_jobs: Vec::new(),
            }),
            health: Arc::new(parking_lot::RwLock::new(RuntimeHealth::default())),
            results: Arc::new(parking_lot::RwLock::new(Arc::default())),
            curve_builds: Arc::default(),
            by_instrument: by_instrument.into(),
            quote_sources,
            updates,
            demo,
            stopped,
            build_id,
            settlement_date,
            configuration_id,
            interactive_slots: Arc::new(tokio::sync::Semaphore::new(
                if (1..=64).contains(&concurrency) {
                    concurrency
                } else {
                    0
                },
            )),
            clock,
        }
    }
    pub(crate) async fn evaluate_context(
        &self,
        snapshot: MarketSnapshot,
        context: crate::context::ValuationContext,
        request: RequestId,
        calculated: UtcTimestamp,
    ) -> Result<crate::snapshot::SnapshotValuationResult, TraitError> {
        if self.build_id.as_ref() != Some(&context.spec().build_id) {
            return Err(TraitError::Unsupported(
                "requested build is not configured in this runtime",
            ));
        }
        context.validate_snapshot(&snapshot)?;
        let mut lifecycle = self.lifecycle.lock().await;
        if !matches!(
            self.health.read().phase,
            RuntimePhase::Ready | RuntimePhase::Degraded
        ) {
            return Err(TraitError::SourceNotAvailable(
                "runtime context admission is closed".into(),
            ));
        }
        let permit = self
            .interactive_slots
            .clone()
            .try_acquire_owned()
            .map_err(|_| TraitError::CapacityExceeded)?;
        lifecycle.interactive_jobs.retain(|job| !job.is_finished());
        let (completed, received) = oneshot::channel();
        lifecycle
            .interactive_jobs
            .push(tokio::task::spawn_blocking(move || {
                let _permit = permit;
                let result =
                    crate::snapshot::SnapshotValuator::new(context.spec().build_id.clone(), 1)
                        .and_then(|valuator| {
                            // A supplied context is valued only on Valid inputs.
                            worker::value(
                                &valuator,
                                worker::Input::Supplied(&snapshot),
                                &context,
                                crate::snapshot::valued_fixings(
                                    &snapshot,
                                    context.spec(),
                                    &valuator,
                                )
                                .as_ref(),
                                request,
                                calculated,
                                false,
                            )
                            .map_err(|_| {
                                TraitError::InvalidInput("invalid supplied runtime context")
                            })
                        });
                // A canceled HTTP request abandons its reply, not ownership of the bounded CPU job.
                let _ = completed.send(result);
            }));
        drop(lifecycle);
        received
            .await
            .map_err(|_| TraitError::SourceNotAvailable("runtime context worker failed".into()))?
    }
    pub(crate) fn subscribe_shutdown(&self) -> watch::Receiver<bool> {
        self.stopped.subscribe()
    }
    pub(crate) fn health(&self) -> RuntimeHealth {
        self.health.read().clone()
    }
    pub(crate) fn results(&self) -> Vec<PublishedValuation> {
        let results = self.results.read();
        results
            .iter()
            .map(|record| PublishedValuation::clone(record))
            .collect()
    }
    /// The current records of the listed instruments, in table order, all read from one
    /// table so that none is from a later tick than another. An instrument outside the
    /// plan, or not yet valued, has none.
    pub(crate) fn results_of<'a>(
        &self,
        instruments: impl IntoIterator<Item = &'a str>,
    ) -> Vec<Arc<PublishedValuation>> {
        let table = self.results.read().clone();
        if table.is_empty() {
            return Vec::new();
        }
        let mut places: Vec<(usize, &str)> = instruments
            .into_iter()
            .filter_map(|id| {
                let at = self
                    .by_instrument
                    .binary_search_by(|(held, _)| held.as_str().cmp(id))
                    .ok()?;
                let (id, place) = &self.by_instrument[at];
                Some((*place, id.as_str()))
            })
            .collect();
        places.sort_unstable();
        places.dedup();
        places
            .into_iter()
            .filter_map(|(place, id)| record_of(&table, place, id).cloned())
            .collect()
    }
    /// At most `limit` (at least one) current records, in instrument ID order, starting
    /// after the instrument `after`, which need not be in the plan. Before the first tick
    /// there are none.
    pub(crate) fn results_page(&self, after: Option<&str>, limit: usize) -> RuntimeResultsPage {
        let table = self.results.read().clone();
        let start = after.map_or(0, |after| {
            self.by_instrument
                .partition_point(|(id, _)| id.as_str() <= after)
        });
        let end = start
            .saturating_add(limit.max(1))
            .min(self.by_instrument.len());
        if table.is_empty() || start >= end {
            return RuntimeResultsPage {
                results: Vec::new(),
                next_after: None,
                more: false,
            };
        }
        let page = &self.by_instrument[start..end];
        let more = end < self.by_instrument.len();
        RuntimeResultsPage {
            results: page
                .iter()
                .filter_map(|(id, place)| record_of(&table, *place, id).cloned())
                .collect(),
            next_after: more.then(|| page[page.len() - 1].0.clone()),
            more,
        }
    }
    /// The curve builds the current results were valued on. Once the runtime has stopped
    /// nothing keeps them current, and each is missing.
    pub(crate) fn curve_builds(&self) -> Arc<CurveBuilds> {
        let builds = self.curve_builds.read().clone();
        let phase = self.health.read().phase;
        match phase {
            RuntimePhase::Draining | RuntimePhase::Stopped | RuntimePhase::Failed => {
                Arc::new(builds.stopped())
            }
            _ => builds,
        }
    }
    /// The time the runtime reads now.
    pub(crate) fn now(&self) -> Result<UtcTimestamp, RuntimeError> {
        time_of(self.clock.as_ref())
    }
    pub(crate) fn quote_sources(&self) -> &BTreeMap<String, SourceId> {
        &self.quote_sources
    }
    pub(crate) fn settlement_date(&self) -> Option<BusinessDate> {
        self.settlement_date
    }
    pub(crate) fn configuration_id(&self) -> Option<&SourceId> {
        self.configuration_id.as_ref()
    }
    pub(crate) fn subscribe(&self) -> broadcast::Receiver<Arc<PublishedValuation>> {
        self.updates.subscribe()
    }
    pub(crate) async fn start(&self, engine: &crate::PricingEngine) -> Result<(), EngineError> {
        let mut lifecycle = self.lifecycle.lock().await;
        if self.health.read().phase != RuntimePhase::New {
            return Err(RuntimeError::State("start requires a new engine instance").into());
        }
        if self.demo {
            let mut health = self.health.write();
            health.phase = RuntimePhase::Demo;
            health.quality = DataQuality::Demo;
            return Ok(());
        }
        self.health.write().phase = RuntimePhase::Starting;
        let Some(services) = lifecycle.services.take() else {
            self.fail(&RuntimeError::Configuration(
                "runtime services required; demo must be explicit",
            ));
            return Err(RuntimeError::Configuration(
                "runtime services required; demo must be explicit",
            )
            .into());
        };
        let started = Actor::restore(
            services,
            self.clock.clone(),
            engine,
            self.health.clone(),
            self.results.clone(),
            self.curve_builds.clone(),
            self.updates.clone(),
        )
        .await;
        let actor = match started {
            Ok(actor) => actor,
            Err(error) => {
                self.fail(&error);
                return Err(error.into());
            }
        };
        let (commands, rx) = mpsc::channel(128);
        let (stop, stop_rx) = watch::channel(false);
        lifecycle.commands = Some(commands);
        lifecycle.stop = Some(stop);
        lifecycle.task = Some(tokio::spawn(actor.run(rx, stop_rx)));
        Ok(())
    }
    fn fail(&self, error: &RuntimeError) {
        let mut health = self.health.write();
        health.phase = RuntimePhase::Failed;
        health.ready = false;
        health.failure = Some(error.to_string());
    }
    pub(crate) async fn submit(
        &self,
        event: QuoteEvent,
        as_of: UtcTimestamp,
        known_at: UtcTimestamp,
    ) -> Result<AcceptedUpdate, RuntimeError> {
        event.validate()?;
        let (reply, received) = oneshot::channel();
        {
            let lifecycle = self.lifecycle.lock().await;
            if !matches!(
                self.health.read().phase,
                RuntimePhase::Ready | RuntimePhase::Degraded
            ) || self.health.read().mode != Some(RuntimeMode::Captured)
            {
                return Err(RuntimeError::State("captured input admission is closed"));
            }
            let tx = lifecycle
                .commands
                .as_ref()
                .ok_or(RuntimeError::State("input admission is closed"))?;
            tx.try_send(Command::Quote(Box::new(QuoteCommand {
                event,
                as_of,
                known_at,
                reply,
            })))
            .map_err(|e| match e {
                mpsc::error::TrySendError::Full(_) => RuntimeError::CapacityExceeded,
                mpsc::error::TrySendError::Closed(_) => {
                    RuntimeError::State("input admission is closed")
                }
            })?;
        }
        received
            .await
            .map_err(|_| RuntimeError::State("input was not acknowledged; reconcile checkpoint"))?
    }
    pub(crate) async fn refresh_configuration(
        &self,
        record: &convex_ports::configuration::ActivationRecord,
    ) -> Result<AcceptedUpdate, RuntimeError> {
        let (reply, received) = oneshot::channel();
        {
            let lifecycle = self.lifecycle.lock().await;
            if !matches!(
                self.health.read().phase,
                RuntimePhase::Ready | RuntimePhase::Degraded
            ) {
                return Err(RuntimeError::State(
                    "configuration application requires an accepting runtime",
                ));
            }
            {
                let mut health = self.health.write();
                health.desired_activation_revision = Some(
                    health
                        .desired_activation_revision
                        .map_or(record.revision, |r| r.max(record.revision)),
                );
                if health.activation_revision != health.desired_activation_revision {
                    health.ready = false;
                    health.phase = RuntimePhase::Degraded;
                }
            }
            let tx = lifecycle
                .commands
                .as_ref()
                .ok_or(RuntimeError::State("configuration admission is closed"))?;
            tx.try_send(Command::RefreshConfiguration {
                at: record.command.activated_at,
                reply,
            })
            .map_err(|error| match error {
                mpsc::error::TrySendError::Full(_) => RuntimeError::CapacityExceeded,
                mpsc::error::TrySendError::Closed(_) => {
                    RuntimeError::State("configuration admission is closed")
                }
            })?;
        }
        received.await.map_err(|_| {
            RuntimeError::State(
                "configuration application was not acknowledged; reconcile checkpoint",
            )
        })?
    }
    pub(crate) async fn shutdown(&self) -> Result<(), EngineError> {
        let mut lifecycle = self.lifecycle.lock().await;
        if self.health.read().phase == RuntimePhase::Stopped {
            return Ok(());
        }
        {
            let mut health = self.health.write();
            health.phase = RuntimePhase::Draining;
            health.ready = false;
        }
        lifecycle.commands.take();
        if let Some(stop) = lifecycle.stop.take() {
            let _ = stop.send(true);
        }
        let mut failure = None;
        if let Some(task) = lifecycle.task.take() {
            match task.await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => failure = Some(error),
                Err(_) => failure = Some(RuntimeError::Worker),
            }
        }
        for job in lifecycle.interactive_jobs.drain(..) {
            if job.await.is_err() && failure.is_none() {
                failure = Some(RuntimeError::Worker);
            }
        }
        if let Some(error) = failure {
            self.fail(&error);
            self.stopped.send_replace(true);
            return Err(error.into());
        }
        self.health.write().phase = RuntimePhase::Stopped;
        self.stopped.send_replace(true);
        Ok(())
    }
}
impl Drop for RuntimeController {
    fn drop(&mut self) {
        // Drop is an emergency signal; callers must await shutdown to guarantee joining.
        if let Some(stop) = self.lifecycle.get_mut().stop.take() {
            let _ = stop.send(true);
        }
    }
}
/// The output of `future`; never, where there is none.
async fn or_never<F: std::future::Future>(future: Option<F>) -> F::Output {
    match future {
        Some(future) => future.await,
        None => std::future::pending().await,
    }
}
/// How long one read or write of a store may take.
pub(crate) const IO_BUDGET: Duration = Duration::from_secs(10);
async fn bounded<T>(
    future: impl std::future::Future<Output = Result<T, TraitError>>,
) -> Result<T, RuntimeError> {
    tokio::time::timeout(IO_BUDGET, future)
        .await
        .map_err(|_| RuntimeError::Deadline)?
        .map_err(Into::into)
}
