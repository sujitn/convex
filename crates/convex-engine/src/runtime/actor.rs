//! Single writer for accepted events, exact dependency recovery, result/outbox state and input health.
use super::live_curves::{CurveSignal, CurveSignals};
use super::*;
use crate::market_overrides::LevelOverrideReader;
use convex_core::contracts::InstrumentId;
/// Revisions and generations reserved per durable Live write.
const LIVE_RESERVATION: u64 = 1 << 20;
/// Live quotes one tick admits: the capacity of the server's HTTP ingress queue.
const LIVE_BATCH_EVENTS: usize = 1024;
/// Curve signals taken in one turn: enough for any burst of notices, yet a stream of them
/// never holds back a command or quote.
const CURVE_SIGNALS_PER_TURN: usize = 256;
/// Live market state lives only in this process; ticks and snapshots are not stored.
/// Storage holds counter ceilings reserved ahead of use, so a restarted process
/// continues above every revision and generation it may already have published.
struct LiveState {
    quotes: crate::snapshot::IngestedQuotes,
    last_receive_ms: Option<i64>,
    reserved: RuntimeCheckpoint,
    /// The selection's configuration and references, resolved once per activation.
    pinned: Option<crate::snapshot::PinnedInputs>,
    /// The tick's request, kept from tick to tick while its selection holds.
    request: Option<LiveRequest>,
    /// Counts the requests captured; it names the selection of the one kept.
    epoch: u64,
    /// When the newest version of a calendar the pinned inputs read was recorded, after
    /// they were pinned: the first tick known by then pins them again.
    calendar_committed_at: Option<UtcTimestamp>,
}
/// A Live tick's request and what it was captured for. While the selection is the same, a
/// tick changes only the request's cutoffs, generation and curve records, so it is not
/// captured again, and its 4,096 pins and requirements are not copied.
struct LiveRequest {
    selection: Selection,
    request: SnapshotAssembly,
}
/// What a Live request's instruments, requirements and capture depend on besides its
/// cutoffs: the activation selected, whether it is in force at the cutoff, and which of
/// its overrides apply. An override sets its key's age limit while it applies, and the
/// capture lists only those that apply.
#[derive(PartialEq)]
struct Selection {
    activation: Option<Version>,
    in_force: bool,
    applying: Vec<bool>,
}
pub(super) struct Actor {
    services: RuntimeServices,
    /// The time the runtime reads ([`super::RuntimeClock`]).
    clock: Arc<dyn super::RuntimeClock>,
    assembler: SnapshotAssembler,
    graph: Arc<CalculationGraph>,
    valuator: Arc<crate::snapshot::SnapshotValuator>,
    concurrency: usize,
    checkpoint: RuntimeCheckpoint,
    live: Option<StreamReceiver<QuoteEvent>>,
    health: Arc<parking_lot::RwLock<RuntimeHealth>>,
    results: Arc<parking_lot::RwLock<Arc<[Arc<PublishedValuation>]>>>,
    updates: broadcast::Sender<Arc<PublishedValuation>>,
    live_source: Option<Arc<dyn convex_ports::market_data::QuoteSource>>,
    data_deadline: Option<tokio::time::Instant>,
    needs_images: std::collections::HashSet<convex_ports::quote_event::QuoteKey>,
    /// The plan's selected quote keys, so `accept` checks a quote without a plan scan.
    quote_keys: std::collections::HashSet<convex_ports::quote_event::QuoteKey>,
    configurations: Option<Arc<crate::configuration::ConfigurationUseCases>>,
    baseline_pricing: convex_ports::storage::BondPricingConfig,
    selected: Option<convex_ports::configuration::ActiveConfiguration>,
    live_state: Option<LiveState>,
    /// The last Live tick's snapshot and qualities; the next tick values only the pins
    /// whose inputs changed. None at start, after a delivery loss and on refresh.
    baseline: Option<worker::Baseline>,
    /// What the deadline and health read from the results, kept up by the ticks that
    /// change them. It applies only while it describes the checkpoint's results.
    summary: Option<super::summary::ResultSummary>,
    /// A Live plan that pins no curve data reads its curves here at each snapshot's
    /// cutoff: the store request-time pricing reads.
    stored_curves: Option<Arc<dyn convex_ports::storage::CurveStore>>,
    /// The bond levels a market data set overrides; the input loop follows them.
    overrides: Option<LevelOverrideReader>,
    /// The curves built from the observations of the market data set the runtime reads, in
    /// place of the stored curves its groups define.
    live_curves: Option<super::live_curves::LiveCurves>,
    /// What the Live curves follow; the input loop holds it.
    curve_signals: CurveSignals,
    /// The reference commits a Live runtime follows for the calendars its bonds read; the
    /// input loop holds it.
    reference_commits: Option<broadcast::Receiver<crate::ReferenceCommitNotice>>,
}
impl Actor {
    /// The runtime clock's time.
    fn now(&self) -> Result<UtcTimestamp, RuntimeError> {
        super::time_of(self.clock.as_ref())
    }
    /// The monotonic instant at which the runtime clock reads `time`; now, for a time
    /// passed.
    fn instant_at(&self, time: UtcTimestamp) -> tokio::time::Instant {
        let delta = time
            .datetime()
            .signed_duration_since(self.clock.now())
            .to_std()
            .unwrap_or(Duration::ZERO);
        tokio::time::Instant::now() + delta
    }
    pub(super) async fn restore(
        services: RuntimeServices,
        clock: Arc<dyn super::RuntimeClock>,
        engine: &crate::PricingEngine,
        health: Arc<parking_lot::RwLock<RuntimeHealth>>,
        results: Arc<parking_lot::RwLock<Arc<[Arc<PublishedValuation>]>>>,
        updates: broadcast::Sender<Arc<PublishedValuation>>,
    ) -> Result<Self, RuntimeError> {
        let digest = services.plan.digest()?;
        // Each snapshot holds a capture in canonical order. Put the plan's in that order
        // once, after its digest, so every tick shares one section and the fit it holds.
        let mut services = services;
        if let Some(calibration) = &mut services.plan.assembly.calibration {
            calibration.normalize();
        }
        let input_matches = matches!(
            (&services.input, services.plan.mode),
            (RuntimeInput::Captured, RuntimeMode::Captured)
                | (RuntimeInput::Replay(_), RuntimeMode::Replay)
                | (RuntimeInput::Live(_), RuntimeMode::Live)
        );
        if !input_matches
            || !(1..=64).contains(&engine.config.max_concurrent_calcs)
            || engine.calc_graph.node_count() != 0
            || engine.config.sharding.enabled
        {
            return Err(RuntimeError::Configuration(
                "runtime input/worker/graph/sharding configuration is unsupported",
            ));
        }
        let loaded = bounded(services.store.load(&services.plan.runtime_id)).await?;
        let absent = loaded.is_none();
        let mut checkpoint = loaded.unwrap_or_else(|| RuntimeCheckpoint {
            schema_version: 1,
            runtime_id: services.plan.runtime_id.clone(),
            revision: 1,
            plan_digest: digest.clone(),
            configuration_activation: None,
            generation: services.plan.assembly.generation,
            as_of: services.plan.assembly.as_of,
            known_at: services.plan.assembly.known_at,
            events: services.plan.seed_events.clone(),
            snapshot_id: None,
            pending: true,
            result_revision: 0,
            results: Arc::default(),
            outbox: Arc::default(),
            delivery_lost: false,
        });
        checkpoint.validate()?;
        if checkpoint.plan_digest != digest || checkpoint.runtime_id != services.plan.runtime_id {
            return Err(RuntimeError::RecoveryConflict);
        }
        let configurations = engine.configurations.clone();
        let baseline_pricing = bounded(engine.storage.configs.get_version(
            services.plan.assembly.configuration.id.as_str(),
            services.plan.assembly.configuration.version.get(),
        ))
        .await?
        .ok_or(RuntimeError::Configuration(
            "missing exact configured pricing version",
        ))?;
        let selected = match (&configurations, &checkpoint.configuration_activation) {
            (Some(cases), Some(record)) => Some(
                cases
                    .selection(record)
                    .await
                    .map_err(|_| RuntimeError::RecoveryConflict)?,
            ),
            (Some(cases), None) if absent => cases
                .active(&services.plan.assembly.configuration.id)
                .await
                .map_err(|_| RuntimeError::Storage)?,
            (None, Some(_)) => {
                return Err(RuntimeError::Configuration(
                    "restored activation requires explicit capability composition",
                ))
            }
            _ => None,
        };
        if configurations.is_none()
            && bounded(
                engine
                    .storage
                    .configuration
                    .active(&services.plan.assembly.configuration.id),
            )
            .await?
            .is_some()
        {
            return Err(RuntimeError::Configuration(
                "active configuration requires explicit capability composition",
            ));
        }
        if absent && services.plan.mode == RuntimeMode::Live {
            // Live values at the current time: a new runtime starts there, after the plan
            // cutoff, and never before the activation that selected the plan even if the
            // clock has stepped back since.
            let now = super::time_of(clock.as_ref())?;
            let start = selected
                .as_ref()
                .map_or(now, |s| now.max(s.activation.command.activated_at));
            checkpoint.as_of = checkpoint.as_of.max(start);
            checkpoint.known_at = checkpoint.known_at.max(start);
        }
        if let (Some(cases), Some(selected)) = (&configurations, &selected) {
            cases
                .compatible_runtime(
                    &services.plan,
                    &baseline_pricing,
                    engine.config.max_concurrent_calcs,
                    selected,
                )
                .map_err(|_| {
                    RuntimeError::Configuration(
                        "selected configuration requires another runtime plan/process",
                    )
                })?;
            selected.capture(checkpoint.as_of, checkpoint.known_at, checkpoint.generation)?;
            checkpoint.configuration_activation = Some(selected.activation.clone());
        }
        if absent {
            bounded(services.store.checkpoint(0, &checkpoint)).await?;
        }
        let live_state = if services.plan.mode == RuntimeMode::Live {
            let reserved = checkpoint.clone();
            if !absent {
                // Nothing stored describes the market. Recalculate from no quotes, above the
                // ceilings. A restart is a fresh start, even after a delivery loss.
                checkpoint.delivery_lost = false;
                checkpoint.events.clear();
                checkpoint.results = Arc::default();
                checkpoint.outbox = Arc::default();
                checkpoint.snapshot_id = None;
                checkpoint.pending = true;
                checkpoint.generation = Version::new(
                    checkpoint
                        .generation
                        .get()
                        .checked_add(1)
                        .ok_or(RuntimeError::CapacityExceeded)?,
                )
                .map_err(|_| RuntimeError::CapacityExceeded)?;
            }
            Some(LiveState {
                quotes: crate::snapshot::IngestedQuotes::new(
                    convex_ports::snapshot::SnapshotBounds::Live,
                )?,
                last_receive_ms: None,
                reserved,
                pinned: None,
                request: None,
                epoch: 0,
                calendar_committed_at: None,
            })
        } else {
            None
        };
        let reference_commits = live_state
            .is_some()
            .then(|| engine.subscribe_reference_commits());
        let stored_curves = crate::curve_resolution::reads_stored_curves(
            services.plan.mode,
            &services.plan.assembly,
        )
        .then(|| engine.storage.curves.clone());
        let assembler = SnapshotAssembler::new(
            engine.storage.bonds.clone(),
            engine.storage.configs.clone(),
            services.fixings.clone(),
            services.snapshots.clone(),
        );
        // A Live runtime that reads stored curves builds those its set's groups define.
        let (live_curves, curve_signals) = match (
            &stored_curves,
            &engine.market_data_set_id,
            &engine.observations,
        ) {
            (Some(store), Some(set_id), Some(observations)) => {
                let (curves, signals) = super::live_curves::LiveCurves::new(
                    engine.storage.bonds.clone(),
                    store.clone(),
                    set_id.clone(),
                    services.plan.settlement_date.date(),
                    observations.clone(),
                    engine.subscribe_reference_commits(),
                );
                (Some(curves), signals)
            }
            _ => (None, CurveSignals::default()),
        };
        let overrides = engine.market_data_set_id.clone().map(|set_id| {
            LevelOverrideReader::new(
                engine.storage.bonds.clone(),
                set_id,
                &services.plan.assembly.quotes,
                engine.subscribe_reference_commits(),
            )
        });
        let live_source = match &services.input {
            RuntimeInput::Live(source) => Some(source.clone()),
            _ => None,
        };
        let needs_images = if live_source.is_some() {
            services
                .plan
                .assembly
                .quotes
                .iter()
                .map(|q| q.key.clone())
                .collect()
        } else {
            Default::default()
        };
        let quote_keys = services
            .plan
            .assembly
            .quotes
            .iter()
            .map(|q| q.key.clone())
            .collect();
        // The cache holds one snapshot's contexts, one an instrument.
        let mut actor = Self {
            valuator: Arc::new(crate::snapshot::SnapshotValuator::new(
                services.plan.build_id.clone(),
                services.plan.assembly.instruments.len(),
            )?),
            services,
            clock,
            assembler,
            graph: engine.calc_graph.clone(),
            concurrency: engine.config.max_concurrent_calcs,
            checkpoint,
            live: None,
            live_source,
            data_deadline: None,
            health,
            results,
            updates,
            needs_images,
            quote_keys,
            configurations,
            baseline_pricing,
            selected,
            live_state,
            baseline: None,
            summary: None,
            stored_curves,
            overrides,
            live_curves,
            curve_signals,
            reference_commits,
        };
        // Reopen replay from the beginning, verify its accepted prefix, and only then continue.
        if let RuntimeInput::Replay(source) = &mut actor.services.input {
            for expected in &actor.checkpoint.events {
                let actual = tokio::time::timeout(IO_BUDGET, source.next_event())
                    .await
                    .map_err(|_| RuntimeError::Deadline)?
                    .map_err(|_| RuntimeError::Source)?;
                if actual != *expected {
                    return Err(RuntimeError::RecoveryConflict);
                }
            }
        }
        actor.restore_dependencies().await?;
        actor.flush_outbox().await?;
        if let Some(cases) = &actor.configurations {
            if let Some(current) = cases
                .active(&actor.services.plan.assembly.configuration.id)
                .await
                .map_err(|_| RuntimeError::Storage)?
            {
                // At start the active selection must fit the composed plan; only a running
                // runtime defers a selection that needs a restart.
                cases
                    .compatible_runtime(
                        &actor.services.plan,
                        &actor.baseline_pricing,
                        actor.concurrency,
                        &current,
                    )
                    .map_err(|_| {
                        RuntimeError::Configuration(
                            "selected configuration requires restart with a compatible process/plan",
                        )
                    })?;
                actor.health.write().desired_activation_revision =
                    Some(current.activation.revision);
                if actor.checkpoint.configuration_activation.as_ref() != Some(&current.activation) {
                    actor
                        .refresh_configuration(current.activation.command.activated_at)
                        .await?;
                    actor.process().await?;
                }
            }
        }
        if let Some(source) = &actor.live_source {
            let ids: Vec<_> = actor
                .services
                .plan
                .assembly
                .instruments
                .iter()
                .map(|p| convex_core::ids::InstrumentId::from(p.instrument_id.clone()))
                .collect();
            actor.live = Some(bounded(source.subscribe(&ids)).await?);
        }
        if let Some(overrides) = actor.overrides.take() {
            actor.apply_overrides(&overrides, overrides.bonds()).await?;
            actor.overrides = Some(overrides);
        }
        actor.refresh_health();
        Ok(actor)
    }
    /// The snapshot request at the checkpoint's cutoffs, for the plan's settlement: a
    /// selection's capture names its runtime's, which the plan's must equal.
    fn request(&self) -> Result<SnapshotAssembly, RuntimeError> {
        if let Some(selected) = &self.selected {
            return selected
                .capture(
                    self.checkpoint.as_of,
                    self.checkpoint.known_at,
                    self.checkpoint.generation,
                )
                .map_err(Into::into);
        }
        let mut request = self.services.plan.assembly.clone();
        request.generation = self.checkpoint.generation;
        request.as_of = self.checkpoint.as_of;
        request.known_at = self.checkpoint.known_at;
        request.settlement_date = Some(self.services.plan.settlement_date);
        Ok(request)
    }
    async fn save(&mut self, mut next: RuntimeCheckpoint) -> Result<(), RuntimeError> {
        let Some(reserve) = self.live_state.as_ref().map(|live| {
            next.result_revision > live.reserved.result_revision
                || next.generation > live.reserved.generation
                || next.configuration_activation != live.reserved.configuration_activation
        }) else {
            self.checkpoint = self.commit(next).await?;
            return Ok(());
        };
        next.revision = self.checkpoint.revision;
        if reserve {
            let image = self.commit(reservation(&next)?).await?;
            next.revision = image.revision;
            if let Some(live) = self.live_state.as_mut() {
                live.reserved = image;
            }
        }
        self.checkpoint = next;
        Ok(())
    }
    async fn commit(
        &mut self,
        mut image: RuntimeCheckpoint,
    ) -> Result<RuntimeCheckpoint, RuntimeError> {
        image.revision = self
            .checkpoint
            .revision
            .checked_add(1)
            .ok_or(RuntimeError::CapacityExceeded)?;
        let saved = bounded(
            self.services
                .store
                .checkpoint(self.checkpoint.revision, &image),
        )
        .await;
        // Timeout/unknown outcome may have committed; reconcile exact content before accepting or retrying.
        if let Err(error) = saved {
            if bounded(self.services.store.load(&image.runtime_id))
                .await?
                .as_ref()
                != Some(&image)
            {
                return Err(error);
            }
        }
        Ok(image)
    }
    /// Live resolves held quotes without storing a snapshot; other modes publish one from the trace.
    async fn snapshot(&mut self) -> Result<Arc<MarketSnapshot>, RuntimeError> {
        let started = std::time::Instant::now();
        let snapshot = self.resolve_snapshot().await;
        crate::telemetry::observe(crate::telemetry::SNAPSHOT_ASSEMBLE_SECONDS, started);
        snapshot
    }
    async fn resolve_snapshot(&mut self) -> Result<Arc<MarketSnapshot>, RuntimeError> {
        if self.live_state.is_none() {
            let mut request = self.request()?;
            read_curves(
                self.stored_curves.as_ref(),
                self.live_curves.as_ref(),
                &mut request,
            )
            .await?;
            let snapshot =
                bounded(self.assembler.assemble(&request, &self.checkpoint.events)).await?;
            return Ok(Arc::new(snapshot));
        }
        self.keep_live_request()?;
        let Some(LiveState {
            quotes,
            pinned,
            request: Some(LiveRequest { request, .. }),
            epoch,
            calendar_committed_at,
            ..
        }) = self.live_state.as_mut()
        else {
            return Err(RuntimeError::State("live request unavailable"));
        };
        read_curves(
            self.stored_curves.as_ref(),
            self.live_curves.as_ref(),
            request,
        )
        .await?;
        // A calendar the inputs read was committed by this tick's cutoff, or a later version
        // of one has taken effect: they are pinned again at the tick's cutoffs, and every
        // bond is valued again on them.
        let is_calendar_committed = calendar_committed_at.is_some_and(|at| at <= request.known_at);
        let is_calendar_revised = is_calendar_committed
            || pinned
                .as_ref()
                .is_some_and(|inputs| inputs.is_calendar_revised_by(request.as_of));
        if is_calendar_committed {
            *calendar_committed_at = None;
        }
        if is_calendar_revised {
            *pinned = None;
            self.baseline = None;
        }
        let kept = pinned
            .take()
            .and_then(|mut inputs| inputs.serves_epoch(request, *epoch).then_some(inputs));
        let mut inputs = match kept {
            Some(inputs) => inputs,
            // A refresh or restart selects another activation and re-resolves.
            None => bounded(self.assembler.pin(request)).await?,
        };
        let snapshot =
            bounded(
                self.assembler
                    .resolve_ingested(request, *epoch, &mut inputs, quotes),
            )
            .await;
        *pinned = Some(inputs);
        snapshot
    }
    /// Bring the kept Live request to this tick: captured again, under a new epoch, when its
    /// selection differs at the tick's cutoffs, else given the tick's cutoffs and
    /// generation. Either way it is what `request` returns, but for the curve records the
    /// tick reads.
    fn keep_live_request(&mut self) -> Result<(), RuntimeError> {
        let (as_of, known_at) = (self.checkpoint.as_of, self.checkpoint.known_at);
        let selection = match &self.selected {
            None => Selection {
                activation: None,
                in_force: true,
                applying: Vec::new(),
            },
            Some(selected) => Selection {
                activation: Some(selected.activation.revision),
                in_force: selected.activation.command.activated_at <= known_at,
                applying: selected
                    .staged
                    .document
                    .overrides
                    .iter()
                    .map(|o| o.applies_at(as_of, known_at))
                    .collect(),
            },
        };
        let kept = self
            .live_state
            .as_ref()
            .and_then(|live| live.request.as_ref())
            .is_some_and(|kept| kept.selection == selection);
        let generation = self.checkpoint.generation;
        if kept {
            if let Some(LiveRequest { request, .. }) = self
                .live_state
                .as_mut()
                .and_then(|live| live.request.as_mut())
            {
                request.as_of = as_of;
                request.known_at = known_at;
                request.generation = generation;
            }
            return Ok(());
        }
        let request = self.request()?;
        let live = self
            .live_state
            .as_mut()
            .ok_or(RuntimeError::State("live request unavailable"))?;
        live.epoch = live
            .epoch
            .checked_add(1)
            .ok_or(RuntimeError::CapacityExceeded)?;
        live.request = Some(LiveRequest { selection, request });
        Ok(())
    }
    async fn restore_dependencies(&mut self) -> Result<(), RuntimeError> {
        let snapshot = match self.checkpoint.snapshot_id.clone() {
            // A committed checkpoint keeps the schema its snapshot was stored under.
            Some(id) if !self.checkpoint.pending => {
                let request = self.request()?;
                bounded(
                    self.assembler
                        .restore(&request, &self.checkpoint.events, &id),
                )
                .await?
                .map(Arc::new)
                .ok_or(RuntimeError::RecoveryConflict)?
            }
            _ => self.snapshot().await?,
        };
        if !self.checkpoint.pending && self.checkpoint.snapshot_id.as_ref() != Some(snapshot.id()) {
            return Err(RuntimeError::RecoveryConflict);
        }
        if !self.checkpoint.pending {
            let id = self
                .checkpoint
                .snapshot_id
                .as_ref()
                .ok_or(RuntimeError::RecoveryConflict)?;
            if bounded(self.services.snapshots.get(id)).await?.as_ref() != Some(snapshot.as_ref()) {
                return Err(RuntimeError::RecoveryConflict);
            }
        }
        let mut retained = std::collections::BTreeMap::new();
        for record in self.checkpoint.results.iter() {
            if let Some(good) = &record.last_good {
                if good.provenance().snapshot_id != *snapshot.id() {
                    let old = bounded(self.services.snapshots.get(&good.provenance().snapshot_id))
                        .await?
                        .ok_or(RuntimeError::RecoveryConflict)?;
                    if old.content().generation >= snapshot.content().generation {
                        return Err(RuntimeError::RecoveryConflict);
                    }
                    retained
                        .entry(old.content().generation)
                        .or_insert_with(|| (Arc::new(old), Vec::new()))
                        .1
                        .push(good.clone());
                }
            }
        }
        for (_, (old, records)) in retained {
            worker::activate(&self.graph, &self.services.plan, old.clone())?;
            for good in records {
                worker::restore_good(
                    &self.graph,
                    &self.services.plan,
                    &old,
                    &good,
                    self.valuator.calendars(),
                )?;
            }
        }
        if self.checkpoint.pending {
            self.value(snapshot.clone()).await?;
        } else {
            worker::activate(&self.graph, &self.services.plan, snapshot.clone())?;
            worker::restore_results(
                &self.graph,
                &self.services.plan,
                &snapshot,
                &self.checkpoint.results,
                self.valuator.calendars(),
            )?;
        }
        self.set_deadline(&snapshot);
        *self.results.write() = self.checkpoint.results.clone();
        Ok(())
    }
    async fn accept(
        &mut self,
        event: QuoteEvent,
        as_of: UtcTimestamp,
        known_at: UtcTimestamp,
    ) -> Result<AcceptedUpdate, RuntimeError> {
        event
            .validate()
            .map_err(|_| RuntimeError::Configuration("invalid normalized event"))?;
        // A Live tick admits every queued quote before it values, so its generation
        // is still pending; in other modes pending work means recovery is due.
        if (self.checkpoint.pending && self.services.plan.mode != RuntimeMode::Live)
            || !self.checkpoint.outbox.is_empty()
        {
            return Err(RuntimeError::State("prior accepted work requires recovery"));
        }
        if !self.quote_keys.contains(&event.key)
            || as_of < self.checkpoint.as_of
            || known_at < self.checkpoint.known_at
            || event.source_time_ms > as_of.datetime().timestamp_millis()
            || event.receive_time_ms > known_at.datetime().timestamp_millis()
            || self
                .last_receive_ms()
                .is_some_and(|v| v > event.receive_time_ms)
        {
            return Err(RuntimeError::Configuration(
                "event/cutoff differs from declared ordered input universe",
            ));
        }
        if self.live_state.is_none() && self.checkpoint.events.len() == MAX_RUNTIME_EVENTS {
            return Err(RuntimeError::CapacityExceeded);
        }
        let mut next = self.checkpoint.clone();
        // Live keeps the selection it holds until a refresh or restart applies another;
        // the other modes read the active selection at each event.
        let reread = self.live_state.is_none();
        let selected = if reread {
            self.current_configuration().await?
        } else {
            None
        };
        if let Some(selected) = &selected {
            selected.capture(as_of, known_at, next.generation)?;
            next.configuration_activation = Some(selected.activation.clone());
        }
        next.generation = Version::new(
            next.generation
                .get()
                .checked_add(1)
                .ok_or(RuntimeError::CapacityExceeded)?,
        )
        .map_err(|_| RuntimeError::CapacityExceeded)?;
        next.as_of = as_of;
        next.known_at = known_at;
        if self.live_state.is_none() {
            next.events.push(event.clone());
        }
        next.pending = true;
        if matches!(
            event.event,
            convex_ports::quote_event::QuoteEventKind::Image { .. }
        ) {
            self.needs_images.remove(&event.key);
        }
        if self.needs_images.is_empty() {
            next.delivery_lost = false;
        }
        self.save(next).await?;
        if let Some(live) = self.live_state.as_mut() {
            live.last_receive_ms = Some(event.receive_time_ms);
            live.quotes
                .ingest(event, as_of.max(known_at).datetime().timestamp_millis());
        }
        if reread {
            self.selected = selected;
        }
        {
            let mut health = self.health.write();
            health.ready = false;
            health.phase = RuntimePhase::Degraded;
            health.generation = self.checkpoint.generation.get();
        }
        Ok(AcceptedUpdate {
            checkpoint_revision: self.checkpoint.revision,
            generation: self.checkpoint.generation,
            activation_revision: self
                .checkpoint
                .configuration_activation
                .as_ref()
                .map(|a| a.revision),
        })
    }
    fn last_receive_ms(&self) -> Option<i64> {
        match &self.live_state {
            Some(live) => live.last_receive_ms,
            None => self.checkpoint.events.last().map(|e| e.receive_time_ms),
        }
    }
    async fn process(&mut self) -> Result<(), RuntimeError> {
        let snapshot = self.snapshot().await?;
        self.value(snapshot).await?;
        self.flush_outbox().await?;
        self.refresh_health();
        Ok(())
    }
    /// Value every pin, or in Live only the pins whose inputs changed since the last
    /// tick. The other Live pins keep their records and publish nothing.
    async fn value(&mut self, snapshot: Arc<MarketSnapshot>) -> Result<(), RuntimeError> {
        let plan = &self.services.plan;
        if self.live_state.is_none() {
            let all: Vec<_> = (0..plan.assembly.instruments.len()).collect();
            let built = worker::activate(&self.graph, plan, snapshot)?;
            return self.calculate(built, &all).await;
        }
        let previous = self.baseline.take();
        let rebinding = previous.is_some();
        let (selected, baseline) = worker::changed(
            plan,
            &snapshot,
            previous,
            &self.checkpoint.results,
            self.valuator.calendars(),
        )?;
        let built = if rebinding {
            worker::rebind(&self.graph, plan, snapshot, &selected)?
        } else {
            worker::activate(&self.graph, plan, snapshot)?
        };
        self.calculate(built, &selected).await?;
        self.baseline = Some(baseline);
        Ok(())
    }
    async fn calculate(
        &mut self,
        built: Arc<crate::curve_replay::BuiltSnapshot>,
        selected: &[usize],
    ) -> Result<(), RuntimeError> {
        let snapshot = built.snapshot().clone();
        let started = std::time::Instant::now();
        let produced = worker::calculate(
            &self.graph,
            &self.valuator,
            &self.services.plan,
            built,
            &self.checkpoint,
            selected,
            self.concurrency,
            self.demo(),
            self.clock.as_ref(),
        )
        .await;
        crate::telemetry::observe(crate::telemetry::CALCULATE_SECONDS, started);
        let produced: Arc<[Arc<PublishedValuation>]> = produced?.into();
        let previous = self.checkpoint.results.clone();
        let mut next = self.checkpoint.clone();
        next.result_revision = produced.last().map_or(next.result_revision, |p| p.revision);
        // A Live tick that values some pins merges their records into the kept ones,
        // which are not re-stamped; only the new records are published. Records are
        // shared, so the merge copies pointers and a tick that values none keeps its
        // results.
        if selected.len() == self.services.plan.assembly.instruments.len() {
            next.results = produced.clone();
        } else if !selected.is_empty() {
            let mut results = next.results.to_vec();
            for (&index, record) in selected.iter().zip(produced.iter()) {
                *results
                    .get_mut(index)
                    .ok_or(RuntimeError::RecoveryConflict)? = record.clone();
            }
            next.results = results.into();
        }
        next.outbox = produced;
        next.pending = false;
        next.snapshot_id = Some(snapshot.id().clone());
        self.save(next).await?;
        let results = self.checkpoint.results.clone();
        self.summary = Some(match self.summary.take() {
            Some(summary) if selected.len() < previous.len() => {
                summary.advance(&previous, results, selected)
            }
            _ => super::summary::ResultSummary::new(results, self.demo()),
        });
        self.set_deadline(&snapshot);
        *self.results.write() = self.checkpoint.results.clone();
        Ok(())
    }
    async fn flush_outbox(&mut self) -> Result<(), RuntimeError> {
        // Whole bounded batch retains its original delivery keys on retry; consumers deduplicate.
        for record in self.checkpoint.outbox.iter() {
            let started = std::time::Instant::now();
            let published =
                tokio::time::timeout(IO_BUDGET, self.services.publisher.publish(record)).await;
            crate::telemetry::observe(crate::telemetry::PUBLISH_SECONDS, started);
            published
                .map_err(|_| RuntimeError::Deadline)?
                .map_err(|_| RuntimeError::Publication)?;
        }
        if !self.checkpoint.outbox.is_empty() {
            let delivered = self.checkpoint.outbox.clone();
            let mut next = self.checkpoint.clone();
            next.outbox = Arc::default();
            self.save(next).await?;
            self.refresh_health();
            for record in delivered.iter() {
                let _ = self.updates.send(record.clone());
            }
        }
        Ok(())
    }
    /// Live arms the earliest expiry among the results it accepts, and the first applied
    /// override's expiry. A refused result's past expiry is never armed, so a stale
    /// instrument cannot re-run the tick; an accepted one the clock has already passed
    /// re-runs it once.
    fn set_deadline(&mut self, snapshot: &MarketSnapshot) {
        self.data_deadline = None;
        if self.services.plan.mode != RuntimeMode::Live {
            return;
        }
        let data = self
            .result_view()
            .expiry
            .map(|expiry| self.instant_at(expiry) + Duration::from_nanos(1));
        let overrides = snapshot
            .content()
            .configuration_capture
            .as_ref()
            .and_then(|capture| capture.applied_overrides.iter().map(|o| o.expires_at).min())
            .map(|expiry| self.instant_at(expiry));
        let levels = self
            .live_state
            .as_ref()
            .and_then(|live| live.quotes.next_override_expiry())
            .map(|expiry| self.instant_at(expiry));
        self.data_deadline = data.into_iter().chain(overrides).chain(levels).min();
    }
    /// Put the overrides in force for `bonds` in place of their quotes, and value them.
    async fn apply_overrides(
        &mut self,
        overrides: &LevelOverrideReader,
        bonds: Vec<InstrumentId>,
    ) -> Result<(), RuntimeError> {
        let now = self.now()?;
        let read = tokio::time::timeout(IO_BUDGET, overrides.read(bonds, now))
            .await
            .map_err(|_| RuntimeError::Deadline)?
            .map_err(|_| RuntimeError::Storage)?;
        let Some(live) = self.live_state.as_mut() else {
            return Err(RuntimeError::State("overrides apply only in Live"));
        };
        // A snapshot holds nothing recorded after it, even when the clock steps back.
        let recorded = read.iter().filter_map(|(_, level)| level.as_ref());
        let at = recorded.fold(now, |at, level| at.max(level.recorded_at));
        live.quotes.set_overrides(read);
        self.revalue(at).await
    }
    /// Take `first` and the curve signals already queued, at most [`CURVE_SIGNALS_PER_TURN`] of
    /// them, into account: a burst of notices asks for one build.
    fn note_curve_signals(
        &mut self,
        first: Option<CurveSignal>,
        signals: &mut CurveSignals,
    ) -> Result<(), RuntimeError> {
        let now = self.now()?;
        let Some(curves) = self.live_curves.as_mut() else {
            return Ok(());
        };
        let queued = std::iter::from_fn(|| signals.queued()).take(CURVE_SIGNALS_PER_TURN);
        for signal in first.into_iter().chain(queued) {
            curves.note(signal, now);
        }
        Ok(())
    }
    /// Take the curve signals already queued into account and run the build they make due, so
    /// a command or quote values on current curves. Each input does this first, and the
    /// signals are bounded, so neither notices nor inputs hold the other back.
    async fn catch_up_curves(&mut self, signals: &mut CurveSignals) -> Result<(), RuntimeError> {
        self.note_curve_signals(None, signals)?;
        self.build_curves().await
    }
    /// Build the Live curves due now, and value again where the curves a tick reads changed:
    /// at the instant their values were read, or now where only the selection changed.
    async fn build_curves(&mut self) -> Result<(), RuntimeError> {
        let now = self.now()?;
        let Some(curves) = self.live_curves.as_mut() else {
            return Ok(());
        };
        match curves.build_due(now).await? {
            Some(revalue_at) => self.revalue(revalue_at).await,
            None => Ok(()),
        }
    }
    /// Take the reference commits already queued into account, so a command or quote values
    /// on the calendars they wrote.
    async fn catch_up_calendars(
        &mut self,
        commits: &mut Option<broadcast::Receiver<crate::ReferenceCommitNotice>>,
    ) -> Result<(), RuntimeError> {
        let Some(receiver) = commits.as_mut() else {
            return Ok(());
        };
        let mut written = Vec::new();
        loop {
            match receiver.try_recv() {
                Ok(keys) => written.extend(keys.iter().cloned()),
                Err(broadcast::error::TryRecvError::Lagged(_)) => {
                    return self.note_calendar_commits(None).await
                }
                Err(broadcast::error::TryRecvError::Empty) => break,
                Err(broadcast::error::TryRecvError::Closed) => {
                    *commits = None;
                    break;
                }
            }
        }
        if written.is_empty() {
            return Ok(());
        }
        self.note_calendar_commits(Some(&written)).await
    }
    /// Commits of master records `keys`, or any, when commits were missed. Where one wrote
    /// a calendar the pinned inputs read, value again at least as late as the commit, on
    /// inputs pinned again.
    async fn note_calendar_commits(
        &mut self,
        keys: Option<&[convex_ports::reference_master::MasterKey]>,
    ) -> Result<(), RuntimeError> {
        use convex_ports::reference_master::MasterKey;
        let Some(pinned) = self
            .live_state
            .as_ref()
            .and_then(|live| live.pinned.as_ref())
        else {
            // Nothing is pinned yet: the first pin reads at its own cutoffs.
            return Ok(());
        };
        let calendar_ids: Vec<ReferenceDataId> = match keys {
            Some(keys) => keys
                .iter()
                .filter_map(|key| match key {
                    MasterKey::Calendar(calendar_id) if pinned.reads_calendar(calendar_id) => {
                        Some(calendar_id.clone())
                    }
                    _ => None,
                })
                .collect(),
            None => pinned.calendar_ids().cloned().collect(),
        };
        if calendar_ids.is_empty() {
            return Ok(());
        }
        let now = self.now()?;
        let at = bounded(self.assembler.latest_calendar_commit(&calendar_ids))
            .await?
            .map_or(now, |recorded| recorded.max(now));
        if let Some(live) = self.live_state.as_mut() {
            live.calendar_committed_at = live.calendar_committed_at.max(Some(at));
        }
        self.revalue(at).await
    }
    /// A later version of a calendar the pinned inputs read takes effect `from`: value again
    /// from then, on inputs pinned again, and on curves whose selection is read again then.
    async fn take_calendar_revision(&mut self, from: UtcTimestamp) -> Result<(), RuntimeError> {
        let at = from.max(self.now()?);
        if let Some(curves) = self.live_curves.as_mut() {
            curves.read_selection_now();
            if let Some(revalue_at) = curves.build_due(at).await? {
                return self.revalue(revalue_at.max(at)).await;
            }
        }
        self.revalue(at).await
    }
    async fn expire_data(&mut self) -> Result<(), RuntimeError> {
        self.revalue(self.now()?).await
    }
    /// Value again at `now`, with no new quote.
    async fn revalue(&mut self, now: UtcTimestamp) -> Result<(), RuntimeError> {
        let mut next = self.checkpoint.clone();
        next.as_of = next.as_of.max(now);
        next.known_at = next.known_at.max(now);
        next.generation = Version::new(
            next.generation
                .get()
                .checked_add(1)
                .ok_or(RuntimeError::CapacityExceeded)?,
        )
        .map_err(|_| RuntimeError::CapacityExceeded)?;
        next.pending = true;
        self.save(next).await?;
        self.process().await
    }
    async fn lose_delivery(&mut self) -> Result<(), RuntimeError> {
        // Every record is replaced, so the next tick values every pin.
        self.baseline = None;
        let now = self.now()?;
        let mut next = self.checkpoint.clone();
        next.delivery_lost = true;
        let mut records = Vec::with_capacity(next.results.len());
        for prior in next.results.iter() {
            next.result_revision = next
                .result_revision
                .checked_add(1)
                .ok_or(RuntimeError::CapacityExceeded)?;
            records.push(Arc::new(worker::lost_record(
                prior,
                next.result_revision,
                now,
            )?));
        }
        let records: Arc<[Arc<PublishedValuation>]> = records.into();
        next.results = records.clone();
        next.outbox = records;
        self.save(next).await?;
        *self.results.write() = self.checkpoint.results.clone();
        self.refresh_health();
        self.flush_outbox().await
    }
    /// An explicit demonstration composition values and serves Demo-quality inputs.
    fn demo(&self) -> bool {
        self.configurations
            .as_ref()
            .is_some_and(|cases| cases.accepts(DataQuality::Demo))
    }
    /// What the deadline and health read from the results: kept up by the ticks while the
    /// summary describes them, else every record walked.
    fn result_view(&self) -> super::summary::ResultView {
        let demo = self.demo();
        match &self.summary {
            Some(summary) if summary.describes(&self.checkpoint.results, demo) => {
                let view = summary.view();
                // Every test build checks the summary against the walk at each read.
                debug_assert_eq!(
                    view,
                    super::summary::ResultView::walk(&self.checkpoint.results, demo)
                );
                view
            }
            _ => super::summary::ResultView::walk(&self.checkpoint.results, demo),
        }
    }
    fn refresh_health(&self) {
        let expired = self
            .data_deadline
            .is_some_and(|deadline| tokio::time::Instant::now() >= deadline);
        let view = self.result_view();
        // The first refused quality, else Demo if any result is Demo.
        let quality = if expired {
            DataQuality::Stale
        } else {
            view.quality
        };
        // Readiness needs one accepted result, not every one.
        let accepted = view.accepted;
        let mut health = self.health.write();
        let accepted_activation = self
            .checkpoint
            .configuration_activation
            .as_ref()
            .map(|a| a.revision);
        let ready = accepted > 0
            && !self.checkpoint.delivery_lost
            && self.checkpoint.outbox.is_empty()
            && !self.checkpoint.pending
            && health
                .desired_activation_revision
                .is_none_or(|r| Some(r) == accepted_activation);
        if health.phase != RuntimePhase::Draining {
            health.phase = if ready {
                RuntimePhase::Ready
            } else {
                RuntimePhase::Degraded
            };
            health.ready = ready;
        }
        health.mode = Some(self.services.plan.mode);
        health.configuration_id = Some(self.services.plan.assembly.configuration.id.clone());
        health.quality = quality;
        health.failed_instruments = self.checkpoint.results.len() - accepted;
        health.configured_instruments = self.services.plan.assembly.instruments.len();
        health.valued_instruments = accepted;
        health.snapshot_id = self.checkpoint.snapshot_id.clone();
        health.generation = self.checkpoint.generation.get();
        health.revision = self.checkpoint.result_revision;
        health.pending_publications = self.checkpoint.outbox.len();
        health.configuration_version = Some(
            self.checkpoint
                .configuration_activation
                .as_ref()
                .map_or(self.services.plan.assembly.configuration.version, |a| {
                    a.command.configuration_version
                }),
        );
        health.activation_revision = accepted_activation;
    }
    /// Cutoffs for one source event. Live values at the wall clock, which can step back
    /// between ticks; the cutoff never does.
    fn cutoffs(&self, event: &QuoteEvent) -> Result<(UtcTimestamp, UtcTimestamp), RuntimeError> {
        let stamp = |ms| {
            UtcTimestamp::from_datetime(
                chrono::DateTime::from_timestamp_millis(ms).ok_or(RuntimeError::Source)?,
            )
            .map_err(|_| RuntimeError::Source)
        };
        let (mut as_of, mut known_at) = (
            self.checkpoint.as_of.max(stamp(event.source_time_ms)?),
            self.checkpoint.known_at.max(stamp(event.receive_time_ms)?),
        );
        if self.services.plan.mode == RuntimeMode::Live {
            let now = self.now()?;
            (as_of, known_at) = (as_of.max(now), known_at.max(now));
        }
        Ok((as_of, known_at))
    }
    /// Live conflation: quotes already queued join the accepted quote's tick, up to
    /// `LIVE_BATCH_EVENTS` in all, the accepted one included, so a full ingress queue
    /// fits in one tick and a quote waits for at most the running tick and its own.
    /// Each is still validated and admitted in order. Replay and Captured value every event.
    async fn conflate(&mut self) -> Result<(), RuntimeError> {
        if self.services.plan.mode != RuntimeMode::Live {
            return Ok(());
        }
        for _ in 1..LIVE_BATCH_EVENTS {
            match self.live.as_mut().and_then(StreamReceiver::try_recv) {
                None => break,
                Some(Ok(event)) => {
                    let (as_of, known_at) = self.cutoffs(&event)?;
                    self.accept(event, as_of, known_at).await?;
                }
                Some(Err(_)) => {
                    self.lose_delivery().await?;
                    return Err(RuntimeError::Source);
                }
            }
        }
        Ok(())
    }
    async fn next_event(&mut self) -> Result<QuoteEvent, StreamError> {
        match &mut self.services.input {
            RuntimeInput::Replay(source) => source.next_event().await,
            RuntimeInput::Live(_) => match self.live.as_mut() {
                Some(source) => source.recv().await,
                None => Err(StreamError::Closed),
            },
            RuntimeInput::Captured => std::future::pending().await,
        }
    }
    pub(super) async fn run(
        mut self,
        mut rx: mpsc::Receiver<Command>,
        mut stop: watch::Receiver<bool>,
    ) -> Result<(), RuntimeError> {
        let mut outcome = self.run_inputs(&mut rx, &mut stop).await;
        if let Some(source) = &self.live_source {
            let ids: Vec<_> = self
                .services
                .plan
                .assembly
                .instruments
                .iter()
                .map(|p| convex_core::ids::InstrumentId::from(p.instrument_id.clone()))
                .collect();
            if let Err(error) = bounded(source.unsubscribe(&ids)).await {
                if outcome.is_ok() {
                    outcome = Err(error);
                }
            }
        }
        if let Err(error) = &outcome {
            if let Err(fence) = self.graph.suspend_market_delivery() {
                tracing::error!("Runtime graph suspension failed: {fence}");
            }
            let mut health = self.health.write();
            health.phase = RuntimePhase::Failed;
            health.ready = false;
            health.failure = Some(error.to_string());
            health.pending_publications = self.checkpoint.outbox.len();
        }
        rx.close();
        while let Ok(command) = rx.try_recv() {
            let reply = match command {
                Command::Quote(quote) => quote.reply,
                Command::RefreshConfiguration { reply, .. } => reply,
            };
            let _ = reply.send(Err(RuntimeError::State(
                "input not accepted before runtime failure",
            )));
        }
        outcome
    }
    async fn run_inputs(
        &mut self,
        rx: &mut mpsc::Receiver<Command>,
        stop: &mut watch::Receiver<bool>,
    ) -> Result<(), RuntimeError> {
        let mut source_finished = false;
        let mut overrides = self.overrides.take();
        let mut curve_signals = std::mem::take(&mut self.curve_signals);
        let mut reference_commits = self.reference_commits.take();
        loop {
            let deadline = self
                .data_deadline
                .unwrap_or_else(|| tokio::time::Instant::now() + Duration::from_secs(86400));
            let curves_due = match &self.live_curves {
                Some(curves) => Some(self.instant_at(curves.next_due(self.now()?))),
                None => None,
            };
            let calendar_revision = self
                .live_state
                .as_ref()
                .and_then(|live| live.pinned.as_ref()?.next_calendar_revision());
            let calendar_revision_due = calendar_revision.map(|at| self.instant_at(at));
            tokio::select! {
                biased;
                changed = stop.changed() => {
                    if changed.is_err() || *stop.borrow() {
                        rx.close();
                        while let Some(command) = rx.recv().await { self.process_command(command).await?; }
                        self.flush_outbox().await?;
                        return Ok(());
                    }
                }
                // A due build runs before the next command or quote values on the old curves.
                _ = or_never(curves_due.map(tokio::time::sleep_until)) => { self.build_curves().await?; }
                _ = or_never(calendar_revision_due.map(tokio::time::sleep_until)) => {
                    if let Some(from) = calendar_revision { self.take_calendar_revision(from).await?; }
                }
                command = rx.recv() => match command {
                    Some(command) => {
                        self.catch_up_curves(&mut curve_signals).await?;
                        self.catch_up_calendars(&mut reference_commits).await?;
                        self.process_command(command).await?;
                    }
                    None => { self.flush_outbox().await?; return Ok(()); }
                },
                _ = tokio::time::sleep_until(deadline), if self.data_deadline.is_some() => { self.expire_data().await?; }
                bonds = or_never(overrides.as_mut().map(LevelOverrideReader::changed)) => {
                    if let Some(overrides) = &overrides { self.apply_overrides(overrides, bonds).await?; }
                }
                event = self.next_event(), if !source_finished => {
                    match event {
                        Ok(event) => {
                            self.catch_up_curves(&mut curve_signals).await?;
                            self.catch_up_calendars(&mut reference_commits).await?;
                            let (as_of, known_at) = self.cutoffs(&event)?;
                            self.accept(event, as_of, known_at).await?;
                            self.conflate().await?;
                            self.process().await?;
                        }
                        Err(StreamError::Closed) if self.services.plan.mode == RuntimeMode::Replay => { source_finished = true; self.health.write().replay_complete = true; }
                        Err(_) => {
                            self.lose_delivery().await?;
                            return Err(RuntimeError::Source);
                        }
                    }
                }
                signal = curve_signals.next() => { self.note_curve_signals(Some(signal), &mut curve_signals)?; }
                commit = or_never(reference_commits.as_mut().map(broadcast::Receiver::recv)) => match commit {
                    Ok(keys) => self.note_calendar_commits(Some(&keys)).await?,
                    Err(broadcast::error::RecvError::Lagged(_)) => self.note_calendar_commits(None).await?,
                    // The engine is being dropped, so nothing more will commit.
                    Err(broadcast::error::RecvError::Closed) => reference_commits = None,
                },
            }
        }
    }
    async fn process_command(&mut self, command: Command) -> Result<(), RuntimeError> {
        if let Command::RefreshConfiguration { at, reply } = command {
            let previous = self.checkpoint.generation;
            match self.refresh_configuration(at).await {
                Ok(receipt) => {
                    let changed = receipt.generation != previous;
                    let _ = reply.send(Ok(receipt));
                    if changed {
                        self.process().await?;
                    }
                }
                Err(error @ (RuntimeError::Configuration(_) | RuntimeError::CapacityExceeded)) => {
                    let _ = reply.send(Err(error));
                }
                Err(error) => {
                    let _ = reply.send(Err(error.clone()));
                    return Err(error);
                }
            }
            return Ok(());
        }
        let Command::Quote(command) = command else {
            return Err(RuntimeError::Worker);
        };
        match self
            .accept(command.event, command.as_of, command.known_at)
            .await
        {
            Ok(receipt) => {
                let _ = command.reply.send(Ok(receipt));
                self.process().await
            }
            Err(error @ (RuntimeError::Configuration(_) | RuntimeError::CapacityExceeded)) => {
                let _ = command.reply.send(Err(error));
                Ok(())
            }
            Err(error) => {
                let _ = command.reply.send(Err(error.clone()));
                Err(error)
            }
        }
    }
    async fn current_configuration(
        &mut self,
    ) -> Result<Option<convex_ports::configuration::ActiveConfiguration>, RuntimeError> {
        let Some(cases) = &self.configurations else {
            return Ok(None);
        };
        let selected = cases
            .active(&self.services.plan.assembly.configuration.id)
            .await
            .map_err(|_| RuntimeError::Storage)?;
        if let Some(selected) = &selected {
            if cases
                .compatible_runtime(
                    &self.services.plan,
                    &self.baseline_pricing,
                    self.concurrency,
                    selected,
                )
                .is_err()
            {
                // A restart-required activation commits while the runtime runs and applies
                // at the next start; until then the runtime keeps the selection it accepted,
                // or none when it started unselected, and readiness targets that selection.
                // The accepted content is already held in memory; storage is read only if
                // the held selection is not the checkpoint's.
                let accepted = match (&self.checkpoint.configuration_activation, &self.selected) {
                    (None, _) => None,
                    (Some(activation), Some(held)) if held.activation == *activation => {
                        Some(held.clone())
                    }
                    (Some(_), _) => Some(self.accepted_configuration().await?),
                };
                self.health.write().desired_activation_revision =
                    accepted.as_ref().map(|a| a.activation.revision);
                return Ok(accepted);
            }
            if self
                .checkpoint
                .configuration_activation
                .as_ref()
                .is_some_and(|p| p.revision > selected.activation.revision)
            {
                return Err(RuntimeError::RecoveryConflict);
            }
        } else if self.checkpoint.configuration_activation.is_some() {
            return Err(RuntimeError::RecoveryConflict);
        }
        Ok(selected)
    }
    /// The exact content of the activation this runtime accepted, when it still fits the
    /// running process and plan.
    async fn accepted_configuration(
        &mut self,
    ) -> Result<convex_ports::configuration::ActiveConfiguration, RuntimeError> {
        let refused = RuntimeError::Configuration(
            "selected configuration requires restart with a compatible process/plan",
        );
        let (Some(cases), Some(activation)) = (
            &self.configurations,
            &self.checkpoint.configuration_activation,
        ) else {
            return Err(refused);
        };
        let staged = cases
            .get_version(
                &activation.command.id,
                activation.command.configuration_version,
            )
            .await
            .map_err(|_| RuntimeError::Storage)?
            .ok_or(refused.clone())?;
        let accepted = convex_ports::configuration::ActiveConfiguration {
            activation: activation.clone(),
            staged,
        };
        cases
            .compatible_runtime(
                &self.services.plan,
                &self.baseline_pricing,
                self.concurrency,
                &accepted,
            )
            .map_err(|_| refused)?;
        Ok(accepted)
    }
    async fn refresh_configuration(
        &mut self,
        at: UtcTimestamp,
    ) -> Result<AcceptedUpdate, RuntimeError> {
        let selected = self
            .current_configuration()
            .await?
            .ok_or(RuntimeError::Configuration("no active configuration"))?;
        if self.checkpoint.pending || !self.checkpoint.outbox.is_empty() {
            return Err(RuntimeError::State("prior accepted work requires recovery"));
        }
        if self.checkpoint.configuration_activation.as_ref() == Some(&selected.activation) {
            return Ok(AcceptedUpdate {
                checkpoint_revision: self.checkpoint.revision,
                generation: self.checkpoint.generation,
                activation_revision: Some(selected.activation.revision),
            });
        }
        let mut next = self.checkpoint.clone();
        next.generation = Version::new(
            next.generation
                .get()
                .checked_add(1)
                .ok_or(RuntimeError::CapacityExceeded)?,
        )
        .map_err(|_| RuntimeError::CapacityExceeded)?;
        let at = at.max(selected.activation.command.activated_at);
        next.as_of = next.as_of.max(at);
        next.known_at = next.known_at.max(at);
        selected.capture(next.as_of, next.known_at, next.generation)?;
        next.configuration_activation = Some(selected.activation.clone());
        next.pending = true;
        self.save(next).await?;
        self.selected = Some(selected);
        // A new activation re-pins its inputs, so the next tick values every pin.
        self.baseline = None;
        self.health.write().ready = false;
        Ok(AcceptedUpdate {
            checkpoint_revision: self.checkpoint.revision,
            generation: self.checkpoint.generation,
            activation_revision: self
                .checkpoint
                .configuration_activation
                .as_ref()
                .map(|a| a.revision),
        })
    }
}
/// Read the curves of a plan that pins none at `request`'s cutoffs: those the Live curves
/// build or fit, and the others from `store`.
async fn read_curves(
    store: Option<&Arc<dyn convex_ports::storage::CurveStore>>,
    live: Option<&super::live_curves::LiveCurves>,
    request: &mut SnapshotAssembly,
) -> Result<(), RuntimeError> {
    let (required, as_of, known_at) = (&request.required_curves, request.as_of, request.known_at);
    // A re-marked curve reaches the stream at the next tick or data deadline.
    match (live, store) {
        (Some(live), _) => {
            let tick = bounded(live.read(required, as_of, known_at)).await?;
            tick.assemble(request);
        }
        (None, Some(store)) => {
            request.curve_recipes = bounded(crate::curve_resolution::live_curve_records(
                store.as_ref(),
                required,
                known_at,
            ))
            .await?;
        }
        (None, None) => {}
    }
    Ok(())
}
/// Stored Live image: counters a block ahead of use, without market state or results.
/// It never stores a delivery loss: a restart is a fresh start.
fn reservation(next: &RuntimeCheckpoint) -> Result<RuntimeCheckpoint, RuntimeError> {
    let mut image = next.clone();
    image.delivery_lost = false;
    image.events.clear();
    image.results = Arc::default();
    image.outbox = Arc::default();
    image.snapshot_id = None;
    image.pending = true;
    image.result_revision = next
        .result_revision
        .checked_add(LIVE_RESERVATION)
        .ok_or(RuntimeError::CapacityExceeded)?;
    image.generation = Version::new(
        next.generation
            .get()
            .checked_add(LIVE_RESERVATION)
            .ok_or(RuntimeError::CapacityExceeded)?,
    )
    .map_err(|_| RuntimeError::CapacityExceeded)?;
    Ok(image)
}
