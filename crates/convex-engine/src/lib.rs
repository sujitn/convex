//! # Convex Engine
//!
//! The reactive pricing engine for Convex.
//!
//! This crate provides:
//! - [`CalculationGraph`]: Dependency tracking and reactive recalculation
//! - [`PricingRouter`]: Model selection and batch pricing
//! - [`curve_resolution`]: Stored curve recipes resolved at an explicit cutoff
//! - [`EtfPricer`]: ETF iNAV calculation from holdings
//! - [`PortfolioAnalyzer`]: Portfolio-level risk aggregation
//! - [`PricingEngine`]: Main engine orchestrating all components
//! - [`snapshot::SnapshotAssembler`]: Exact immutable input capture and publication
//! - [`snapshot::SnapshotValuator`]: Supplied-context valuation with bounded complete-key caching
//!
//! Snapshot use cases create no scheduling loop. The graph admits supplied snapshot/context tickets;
//! the event-driven runtime owns authoritative snapshot valuation and publication. `SNAPSHOTS.md` and `GRAPH.md` document scope and migration.
//!
//! ## Architecture
//!
//! ```text
//! CurveStore ──┬─> curve_resolution ─> Curves
//!              │
//!              └─> CalculationGraph ─> PricingRouter ─┬─> BondQuotes
//!                                                     │
//!                                                     ├─> EtfPricer ─> ETF iNAV
//!                                                     │
//!                                                     └─> PortfolioAnalyzer ─> Risk
//! ```
//!
//! ## Usage
//!
//! ```ignore
//! let engine = PricingEngineBuilder::new()
//!     .with_storage(storage_adapter)
//!     .with_config(engine_config)
//!     .with_runtime(runtime_services)
//!     .build()?;
//!
//! engine.start().await?;
//! ```

#![warn(missing_docs)]
#![warn(clippy::all)]

#[cfg(test)]
#[path = "../../convex-ports/tests/support/reference_terms.rs"]
mod reference_terms;

#[cfg(test)]
#[path = "../tests/support/products.rs"]
mod products;

// The name the integration tests' support modules know this crate by.
#[cfg(test)]
extern crate self as convex_engine;

pub mod book_close;
pub mod builder;
pub mod calc_graph;
pub mod calendars;
pub mod calibration_replay;
mod configured_swap;
mod convention_swap;
pub mod core_workflow;
mod cross_currency_basis;
pub mod curve_builder;
pub mod curve_instances;
pub mod curve_replay;
pub mod curve_resolution;
mod dated_swap;
pub mod error;
pub mod etf_pricing;
pub mod floating_valuation;
mod index_fixings;
pub mod level_pricing;
pub mod limits;
pub mod market_data_sets;
pub mod market_ingestion;
mod market_overrides;
pub mod optional_valuation;
pub mod perpetual_valuation;
pub mod portfolio_analytics;
pub mod pricing_router;
pub mod request_valuation;
pub mod runtime;
pub mod snapshot;
pub mod telemetry;
pub mod workout_valuation;

pub mod cache;
pub mod configuration;
pub mod context;

// Re-exports
pub use builder::PricingEngineBuilder;
pub use calc_graph::{
    CalculationCompletion, CalculationFailure, CalculationGraph, CalculationTicket, CommitOutcome,
    GraphError, GraphLimits, NodeId, NodePhase, NodeRole, NodeSpec, NodeValue, ShardAssignment,
    ShardConfig, ShardStrategy,
};
pub use curve_builder::BuiltCurve;
pub use error::EngineError;
pub use etf_pricing::EtfPricer;
pub use index_fixings::{FixingStandIn, LateFixing};
pub use portfolio_analytics::{
    request_bond_quote, runtime_bond_quote, Portfolio, PortfolioAnalyzer, Position,
};
pub use pricing_router::{BatchPricingResult, PricingRouter};
pub use runtime::{
    AcceptedUpdate, BrokenCurveGroup, CurveGroupStatus, CurveGroupTrial, CurveRates, LiveCurve,
    LiveCurveBuild, LiveCurveGroup, LiveCurveGroups, LiveCurveNode, OverrideTrial, RuntimeClock,
    RuntimeError, RuntimeHealth, RuntimeInput, RuntimeMode, RuntimePhase, RuntimePlan,
    RuntimeResultsPage, RuntimeServices, WallClock, MAX_RUNTIME_INSTRUMENTS,
};

use std::sync::Arc;

use crate::ports::config::EngineConfig;
use crate::ports::storage::StorageAdapter;

/// Curves one bond prices on under a request's valuation context.
#[derive(Clone)]
pub struct PricingCurves {
    /// Configured discount curve.
    pub discount: BuiltCurve,
    /// Configured swap benchmark, when the configuration names one.
    pub benchmark: Option<BuiltCurve>,
    /// The native curves the two are built on, with their dependencies.
    resolved: Arc<curve_resolution::ResolvedCurves>,
}

impl std::fmt::Debug for PricingCurves {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PricingCurves")
            .field("discount", &self.discount)
            .field("benchmark", &self.benchmark)
            .finish_non_exhaustive()
    }
}

impl PricingCurves {
    /// The curve `method` quotes a level as a constant spread over, if any
    /// ([`ports::level_pricing::PricingMethod::spread_curve`]).
    pub fn spread_curve(
        &self,
        method: Option<&ports::level_pricing::PricingMethod>,
    ) -> Option<&BuiltCurve> {
        method?
            .spread_curve()?
            .of(Some(&self.discount), self.benchmark.as_ref())
    }
}

/// The most curve sets one request context resolves. Each set is the roots a product
/// path reads from the configuration's roles: a bullet's discount and swap curves, a
/// callable's discount curve, a note's discount and FRN reference curves, and the four curves
/// of a cross-currency basis swap.
const MAX_CURVE_SETS: usize = 4;

/// One curve set's resolution, kept by its context, failure included.
type CurveRead =
    Result<Arc<curve_resolution::ResolvedCurves>, curve_resolution::CurveResolutionError>;

/// The instant a request prices at, and what it reads there. One priced now
/// ([`PricingEngine::request_cutoff`]) takes the curves the runtime builds from the builds its
/// current results were valued on, all taken here at once.
#[derive(Debug, Clone)]
pub struct RequestCutoff {
    known_at: convex_core::contracts::UtcTimestamp,
    curve_builds: Arc<runtime::CurveBuilds>,
}

impl RequestCutoff {
    /// The cutoff of a request that names `known_at`: it reads every curve as stored then.
    pub fn stored_at(known_at: convex_core::contracts::UtcTimestamp) -> Self {
        Self {
            known_at,
            curve_builds: Arc::default(),
        }
    }

    /// The instant: the request reads nothing recorded later.
    pub fn known_at(&self) -> convex_core::contracts::UtcTimestamp {
        self.known_at
    }

    /// The curve groups the runtime builds, as its current results and this request read
    /// them: none for a cutoff that names an earlier instant. Sampling the curves is
    /// blocking work.
    pub fn live_curve_groups(&self) -> LiveCurveGroups {
        self.curve_builds.live_curve_groups(self.known_at)
    }
}

/// The approved valuation context of one request: an activated configuration's exact
/// pricing version, at the request cutoff. Each product path reads the curves it needs
/// at first use, and the context keeps every set it resolved, a failed one included, so
/// a request resolves each set once. It holds the runtime's builds its cutoff took and every
/// curve record it read from the store, and a later set takes a held curve from it, so a
/// request prices each curve on one revision. The government role is not consumed here, as
/// in snapshot valuation.
pub struct RequestContext {
    id: convex_core::contracts::SourceId,
    configuration_version: convex_core::contracts::Version,
    activation_revision: convex_core::contracts::Version,
    config: ports::storage::BondPricingConfig,
    client_tiers: Vec<ports::configuration::ClientTierWidth>,
    cutoff: RequestCutoff,
    curves: Arc<dyn ports::storage::CurveStore>,
    /// Each curve set read, by its roots, in first-use order.
    reads: Vec<(Vec<convex_core::ids::CurveId>, CurveRead)>,
    /// Every stored curve record a set read, the revision each later set prices.
    held: Vec<ports::snapshot::SnapshotCurveRecipe>,
    /// Each benchmark set a bond's rule named, as read at `known_at`, failures included.
    benchmark_sets: level_pricing::BenchmarkSetReads,
    /// The configuration's dated swap, as read at `known_at`, once one is.
    dated_swap: Option<Arc<ports::level_pricing::ResolvedDatedSwap>>,
    /// Its cross-currency basis swap, as read at `known_at`, once one is.
    cross_currency_basis: Option<Arc<ports::level_pricing::ResolvedCrossCurrencyBasis>>,
    /// What that swap's four curves, each held at one revision, are built from.
    basis_inputs: cross_currency_basis::BasisCurveInputs,
}

impl RequestContext {
    /// The reference cutoff: the request's `known_at`, as of the same instant.
    pub fn lookup(&self) -> ports::reference_master::ReferenceLookup {
        ports::reference_master::ReferenceLookup {
            as_of: self.cutoff.known_at,
            known_at: self.cutoff.known_at,
        }
    }

    /// The approved pricing configuration.
    pub fn config(&self) -> &ports::storage::BondPricingConfig {
        &self.config
    }

    /// Revision of the activation that approved the configuration.
    pub fn activation_revision(&self) -> convex_core::contracts::Version {
        self.activation_revision
    }

    /// The approved configuration's id.
    pub fn configuration_id(&self) -> &convex_core::contracts::SourceId {
        &self.id
    }

    /// The approved configuration's version.
    pub fn configuration_version(&self) -> convex_core::contracts::Version {
        self.configuration_version
    }

    /// The factor the approved configuration sets on the width for `tier`, if it lists
    /// the tier.
    pub fn width_factor(
        &self,
        tier: &ports::rfq::ClientTier,
    ) -> Option<convex_core::types::WidthFactor> {
        self.client_tiers
            .iter()
            .find(|entry| entry.client_tier == *tier)
            .map(|entry| entry.width_factor)
    }

    /// Every (curve, version) pin the request read, roots and dependencies, each once,
    /// in first-use order. A set that failed to resolve priced nothing and lists nothing.
    pub fn pins(&self) -> Vec<(&str, convex_core::contracts::Version)> {
        self.pins_of(|_| true)
    }

    /// The pins, among [`Self::pins`], of the curves a level quoted by `method` is priced
    /// on: the bond's discount and swap curves, and the cross-currency basis swap's when it
    /// is quoted over one. A context shared by several levels reads other sets too.
    pub fn level_pins(
        &self,
        method: &ports::level_pricing::PricingMethod,
    ) -> Vec<(&str, convex_core::contracts::Version)> {
        if !method.reads_curves() {
            return Vec::new();
        }
        let bond_curves = self.bond_curve_ids();
        let basis_curves = cross_currency_basis::BasisCurves::of(&self.config)
            .filter(|_| method.is_over_cross_currency_basis())
            .map(cross_currency_basis::BasisCurves::into_array);
        self.pins_of(|roots| {
            roots == bond_curves.as_slice()
                || basis_curves.is_some_and(|ids| roots.iter().map(|id| id.as_str()).eq(ids))
        })
    }

    /// The pins of the resolved sets whose roots `is_listed`, each once, in first-use order.
    fn pins_of(
        &self,
        is_listed: impl Fn(&[convex_core::ids::CurveId]) -> bool,
    ) -> Vec<(&str, convex_core::contracts::Version)> {
        let mut pins = Vec::new();
        for pin in self
            .reads
            .iter()
            .filter(|(roots, _)| is_listed(roots))
            .filter_map(|(_, read)| read.as_ref().ok())
            .flat_map(|resolved| resolved.pins())
        {
            if !pins.contains(&pin) {
                pins.push(pin);
            }
        }
        pins
    }

    /// The configuration's discount curve and swap benchmark, a dated bond's roots.
    fn bond_curve_ids(&self) -> Vec<convex_core::ids::CurveId> {
        let roles = &self.config.analytics_curves;
        std::iter::once(&roles.discount_curve)
            .chain(&roles.swap_curve)
            .cloned()
            .collect()
    }

    /// The curves `roots` name, with their dependencies, at the cutoff. A set is
    /// resolved at its first read and kept, failure included. A curve the runtime builds is
    /// taken from the builds the cutoff holds, and one an earlier set read from the context.
    pub(crate) async fn read(&mut self, roots: &[convex_core::ids::CurveId]) -> CurveRead {
        if let Some((_, read)) = self.reads.iter().find(|(set, _)| set.as_slice() == roots) {
            return read.clone();
        }
        if self.reads.len() >= MAX_CURVE_SETS {
            return Err(ports::TraitError::CapacityExceeded.into());
        }
        let read = curve_resolution::resolve_held(
            self.curves.as_ref(),
            &self.cutoff.curve_builds,
            roots,
            self.cutoff.known_at,
            &mut self.held,
        )
        .await
        .map(Arc::new);
        self.reads.push((roots.to_vec(), read.clone()));
        read
    }

    /// Curves for a bullet `bond`, which the configuration must cover: its discount
    /// curve and swap benchmark. Each curve must fit its role and the bond's currency.
    pub async fn curves_for(
        &mut self,
        bond: &ports::reference_data::BondReferenceData,
    ) -> Result<PricingCurves, curve_resolution::CurveResolutionError> {
        use curve_resolution::CurveResolutionError;
        if !self.config.applies_to.matches(bond) {
            return Err(CurveResolutionError::NotCovered(self.id.clone()));
        }
        let resolved = self.read(&self.bond_curve_ids()).await?;
        let checked = |id: &convex_core::ids::CurveId, discount: bool| {
            let native = resolved.native(id)?;
            if !curve_resolution::pricing_role_matches(native.recipe(), discount, bond.currency) {
                return Err(CurveResolutionError::Role(id.clone()));
            }
            resolved.curve(id)
        };
        let roles = &self.config.analytics_curves;
        Ok(PricingCurves {
            discount: checked(&roles.discount_curve, true)?,
            benchmark: roles
                .swap_curve
                .as_ref()
                .map(|id| checked(id, false))
                .transpose()?,
            resolved,
        })
    }
}

/// Why a configured swap reads no curve it is priced on.
fn curve_failure(error: curve_resolution::CurveResolutionError) -> optional_valuation::Failure {
    use convex_core::contracts::ErrorCode;
    use curve_resolution::CurveResolutionError;
    let code = match &error {
        CurveResolutionError::Stale(_) => ErrorCode::StaleInput,
        CurveResolutionError::Role(_) => ErrorCode::InvalidInput,
        _ => ErrorCode::MissingMarketData,
    };
    optional_valuation::failure(code, error.to_string())
}

/// The main pricing engine.
pub struct PricingEngine {
    /// Engine configuration
    config: EngineConfig,

    /// Calculation graph
    calc_graph: Arc<CalculationGraph>,

    /// Pricing router
    pricing_router: Arc<PricingRouter>,

    /// ETF pricer
    etf_pricer: Arc<EtfPricer>,

    /// Portfolio analyzer
    portfolio_analyzer: Arc<PortfolioAnalyzer>,

    /// Storage adapter, including the authoritative reference repository.
    storage: Arc<StorageAdapter>,

    /// Sole lifecycle and accepted-work owner.
    runtime: runtime::RuntimeController,
    configurations: Option<Arc<configuration::ConfigurationUseCases>>,
    /// Request-time valuation through the composed runtime; none without one.
    request: Option<request_valuation::RequestValuer>,
    /// The master keys of each committed reference command, for observers such as the
    /// limit monitor.
    commits: tokio::sync::broadcast::Sender<ReferenceCommitNotice>,
    /// The market data set the Live runtime reads its overrides and curve groups from.
    market_data_set_id: Option<ports::market_data_set::MarketDataSetId>,
    /// The observations the Live runtime builds its curves from.
    observations: Option<Arc<dyn ports::market_data_rules::ObservationSource>>,
    /// Benchmark yields shared by request-time level quotes.
    benchmark_yield_cache: level_pricing::BenchmarkYieldCache,
    /// The configured swaps request-time yield-yield spreads are taken against, each built
    /// once for each configuration and its records, with what it has priced.
    swaps: configured_swap::ConfiguredSwaps,
    /// Each calendar version request-time quotes read, resolved once and shared by them.
    calendars: calendars::ResolvedCalendars,
}

/// The master keys one reference commit wrote. A transient notice: a receiver that lags
/// rereads what it watches.
pub type ReferenceCommitNotice = Arc<[ports::reference_master::MasterKey]>;

/// Notices a slow observer may fall behind by before it must reread.
const COMMIT_NOTICES: usize = 64;

impl PricingEngine {
    /// Create a new pricing engine.
    pub fn new(config: EngineConfig, storage: Arc<StorageAdapter>) -> Self {
        let concurrency = config.max_concurrent_calcs;
        let calc_graph = Arc::new(CalculationGraph::new());
        let pricing_router = Arc::new(PricingRouter::new());
        let etf_pricer = Arc::new(EtfPricer::new());
        let portfolio_analyzer = Arc::new(PortfolioAnalyzer::new());

        Self {
            config,
            calc_graph,
            pricing_router,
            etf_pricer,
            portfolio_analyzer,
            storage,
            runtime: runtime::RuntimeController::new(
                None,
                false,
                concurrency,
                Arc::new(runtime::WallClock),
            ),
            configurations: None,
            request: None,
            commits: tokio::sync::broadcast::channel(COMMIT_NOTICES).0,
            market_data_set_id: None,
            observations: None,
            benchmark_yield_cache: Default::default(),
            swaps: Default::default(),
            calendars: Default::default(),
        }
    }

    /// The calendar version `record` holds, ready to take a bond's dates on, resolved once
    /// for every request that reads it.
    ///
    /// # Errors
    ///
    /// A record that is not a calendar, or one compiled to rules this build does not
    /// implement.
    pub fn resolved_calendar(
        &self,
        record: &ports::reference_master::MasterRecord,
    ) -> Result<Arc<calendars::ResolvedCalendar>, &'static str> {
        self.calendars.of(record)
    }

    /// The calendar versions request-time quotes read, each resolved once.
    pub fn calendars(&self) -> &calendars::ResolvedCalendars {
        &self.calendars
    }

    /// Start once, restoring exact dependencies and accepted work before readiness.
    pub async fn start(&self) -> Result<(), EngineError> {
        self.runtime.start(self).await
    }

    /// Close admission, drain accepted work, and join all owned tasks and workers.
    pub async fn shutdown(&self) -> Result<(), EngineError> {
        self.runtime.shutdown().await
    }

    /// Separate lifecycle/dependency/data status; never execution permission.
    pub fn runtime_health(&self) -> RuntimeHealth {
        self.runtime.health()
    }

    /// Shared configuration validation, staging and inspection use cases, when explicitly composed.
    pub fn configuration_use_cases(&self) -> Option<&Arc<configuration::ConfigurationUseCases>> {
        self.configurations.as_ref()
    }

    /// Validate/warm then atomically activate. A running runtime applies only a hot
    /// selection; a restart-required one stays committed and applies at the next start.
    /// A committed selection remains committed if runtime application is delayed or unavailable.
    pub async fn activate_configuration(
        &self,
        command: &ports::configuration::ActivationCommand,
        fixtures: &[configuration::ConfigurationFixture],
    ) -> Result<configuration::ConfigurationActivationOutcome, configuration::ConfigurationError>
    {
        self.apply_activation(self.composed_configurations()?, command, fixtures)
            .await
    }

    /// As [`Self::activate_configuration`], validating under the capabilities the next start
    /// composes for the staged document.
    pub async fn activate_configuration_with(
        &self,
        capabilities: configuration::ConfigurationCapabilities,
        command: &ports::configuration::ActivationCommand,
        fixtures: &[configuration::ConfigurationFixture],
    ) -> Result<configuration::ConfigurationActivationOutcome, configuration::ConfigurationError>
    {
        let cases = self
            .composed_configurations()?
            .with_capabilities(capabilities);
        self.apply_activation(&cases, command, fixtures).await
    }

    fn composed_configurations(
        &self,
    ) -> Result<&configuration::ConfigurationUseCases, configuration::ConfigurationError> {
        self.configurations
            .as_deref()
            .ok_or(configuration::ConfigurationError::Invalid(
                "configuration use cases are not composed",
            ))
    }

    async fn apply_activation(
        &self,
        cases: &configuration::ConfigurationUseCases,
        command: &ports::configuration::ActivationCommand,
        fixtures: &[configuration::ConfigurationFixture],
    ) -> Result<configuration::ConfigurationActivationOutcome, configuration::ConfigurationError>
    {
        let running = !matches!(
            self.runtime_health().phase,
            RuntimePhase::New | RuntimePhase::Stopped
        );
        let hot = command.mode == ports::configuration::ReloadClass::Hot;
        let activation = cases.activate(command, fixtures).await?;
        // Applied only when the runtime accepted this exact revision; a running runtime keeps
        // its selection when the active one needs a restart.
        let applied = if running && hot {
            self.runtime.refresh_configuration(&activation).await.ok()
        } else {
            None
        }
        .filter(|r| r.activation_revision == Some(activation.revision));
        // The commit stands either way; a runtime that did not accept it applies it at the
        // next start.
        Ok(configuration::ConfigurationActivationOutcome {
            restart_required: applied.is_none(),
            activation,
            accepted_generation: applied.as_ref().map(|r| r.generation),
            accepted_activation_revision: applied.and_then(|r| r.activation_revision),
        })
    }

    /// Observe joined shutdown so transport sessions can close promptly.
    pub fn subscribe_shutdown(&self) -> tokio::sync::watch::Receiver<bool> {
        self.runtime.subscribe_shutdown()
    }

    /// Canonical persisted result states with original last-good timestamps. Copies every
    /// record; a reader of some instruments uses [`Self::runtime_results_of`], and a
    /// reader of all of them pages with [`Self::runtime_results_page`].
    pub fn runtime_results(&self) -> Vec<ports::runtime::PublishedValuation> {
        self.runtime.results()
    }

    /// The current records of the listed instruments, shared and in the runtime's order,
    /// all from one table. An instrument outside the plan, or not yet valued, has none.
    pub fn runtime_results_of<'a>(
        &self,
        instruments: impl IntoIterator<Item = &'a str>,
    ) -> Vec<Arc<ports::runtime::PublishedValuation>> {
        self.runtime.results_of(instruments)
    }

    /// At most `limit` (at least one) current records in instrument ID order, after the
    /// instrument `after`. Pages are read at different times, so a reader keeps the newer
    /// record by `(runtime_id, revision)`.
    pub fn runtime_results_page(&self, after: Option<&str>, limit: usize) -> RuntimeResultsPage {
        self.runtime.results_page(after, limit)
    }

    /// The source each of the runtime plan's bonds is quoted from, by instrument ID.
    pub fn runtime_quote_sources(
        &self,
    ) -> &std::collections::BTreeMap<String, convex_core::contracts::SourceId> {
        self.runtime.quote_sources()
    }

    /// The market data set the Live runtime reads its overrides and curve groups from, if any.
    pub fn market_data_set_id(&self) -> Option<&ports::market_data_set::MarketDataSetId> {
        self.market_data_set_id.as_ref()
    }

    /// Settlement date of the composed runtime plan; every runtime result is valued for it.
    pub fn runtime_settlement_date(&self) -> Option<convex_core::contracts::BusinessDate> {
        self.runtime.settlement_date()
    }

    /// Transient display stream of shared records. Lag is explicit; resync through
    /// runtime_results_page or runtime_results_of.
    pub fn subscribe_results(
        &self,
    ) -> tokio::sync::broadcast::Receiver<Arc<ports::runtime::PublishedValuation>> {
        self.runtime.subscribe()
    }

    /// Admit a captured update only after its checkpoint is durable; overload fails explicitly.
    pub async fn submit_update(
        &self,
        event: ports::quote_event::QuoteEvent,
        as_of: convex_core::contracts::UtcTimestamp,
        known_at: convex_core::contracts::UtcTimestamp,
    ) -> Result<AcceptedUpdate, RuntimeError> {
        self.runtime.submit(event, as_of, known_at).await
    }

    /// Run a complete supplied context on the bounded interactive CPU budget; shutdown joins it.
    pub async fn evaluate_context(
        &self,
        snapshot: ports::snapshot::MarketSnapshot,
        context: context::ValuationContext,
        request: convex_core::contracts::RequestId,
        calculated_at: convex_core::contracts::UtcTimestamp,
    ) -> Result<snapshot::SnapshotValuationResult, ports::TraitError> {
        if snapshot.content().configuration_capture.is_some() {
            let cases = self
                .configurations
                .as_ref()
                .ok_or(ports::TraitError::Unsupported(
                    "supplied activation requires configuration composition",
                ))?;
            cases.verify_snapshot_selection(&snapshot).await.map_err(|_| ports::TraitError::Conflict("snapshot activation or effective policies differ from retained configuration"))?;
        }
        self.runtime
            .evaluate_context(snapshot, context, request, calculated_at)
            .await
    }

    /// Get the calculation graph.
    pub fn calc_graph(&self) -> &Arc<CalculationGraph> {
        &self.calc_graph
    }

    /// The single durable curve owner.
    pub fn curve_store(&self) -> &Arc<dyn ports::storage::CurveStore> {
        &self.storage.curves
    }

    /// Frozen market data sets' values.
    pub fn market_data_set_store(&self) -> &Arc<dyn ports::storage::MarketDataSetStore> {
        &self.storage.market_data_sets
    }

    /// The configuration a request prices under when it names none: the one the
    /// runtime runs. A server without a runtime has no default.
    pub fn default_valuation_configuration(&self) -> Option<&convex_core::contracts::SourceId> {
        self.runtime.configuration_id()
    }

    /// The cutoff of a request that names `known_at`, or of one priced now, which reads the
    /// curves the runtime builds as its current results do.
    ///
    /// # Errors
    ///
    /// The runtime's clock is outside the supported range.
    pub fn request_cutoff(
        &self,
        known_at: Option<convex_core::contracts::UtcTimestamp>,
    ) -> Result<RequestCutoff, RuntimeError> {
        if let Some(known_at) = known_at {
            return Ok(RequestCutoff::stored_at(known_at));
        }
        // The builds first, so that none is recorded after the cutoff; the clock may step back.
        let curve_builds = self.runtime.curve_builds();
        let now = self.runtime.now()?;
        Ok(RequestCutoff {
            known_at: curve_builds.recorded_at().map_or(now, |at| at.max(now)),
            curve_builds,
        })
    }

    /// Try `change`, an override no one has set, on the curves `cutoff` reads from the runtime:
    /// each group it moves is built with it, on the values its last build read and with the
    /// other overrides now in force. Nothing is stored and no result changes.
    ///
    /// # Errors
    ///
    /// The overrides in force or the published fixings could not be read. A group that cannot
    /// be built is no error: the trial says why.
    pub async fn trial_override(
        &self,
        cutoff: RequestCutoff,
        change: ports::market_override::MarketOverride,
    ) -> Result<OverrideTrial, market_data_sets::SetCurvesError> {
        let fixings = self.request.as_ref().map(|request| request.fixings());
        let reference = self.storage.bonds.as_ref();
        cutoff
            .curve_builds
            .trial(change, cutoff.known_at, reference, fixings)
            .await
    }

    /// The approved valuation context of a request at `cutoff`: the active
    /// selection of `configuration` (or of the default). Only an activation approves a
    /// configuration; a staged version never prices. The configuration is the one
    /// active now, and the cutoff governs the curve reads, which each product path
    /// makes at first use.
    pub async fn request_context(
        &self,
        configuration: Option<&convex_core::contracts::SourceId>,
        cutoff: RequestCutoff,
    ) -> Result<RequestContext, curve_resolution::CurveResolutionError> {
        let started = std::time::Instant::now();
        let context = self.resolve_request_context(configuration, cutoff).await;
        telemetry::observe(telemetry::REQUEST_CONTEXT_SECONDS, started);
        context
    }

    async fn resolve_request_context(
        &self,
        configuration: Option<&convex_core::contracts::SourceId>,
        cutoff: RequestCutoff,
    ) -> Result<RequestContext, curve_resolution::CurveResolutionError> {
        use curve_resolution::CurveResolutionError;
        let id = configuration
            .or(self.default_valuation_configuration())
            .ok_or(CurveResolutionError::NoConfiguration)?;
        let active = self
            .storage
            .configuration
            .active(id)
            .await?
            .ok_or_else(|| CurveResolutionError::NotActivated(id.clone()))?;
        Ok(RequestContext {
            id: id.clone(),
            configuration_version: active.activation.command.configuration_version,
            activation_revision: active.activation.revision,
            config: active.staged.document.pricing,
            client_tiers: active.staged.document.client_tiers,
            cutoff,
            curves: self.storage.curves.clone(),
            reads: Vec::new(),
            held: Vec::new(),
            benchmark_sets: level_pricing::BenchmarkSetReads::default(),
            dated_swap: None,
            cross_currency_basis: None,
            basis_inputs: Default::default(),
        })
    }

    /// Whether a composed runtime values callables and floating rate notes at request
    /// time.
    pub fn values_requests(&self) -> bool {
        self.request.is_some()
    }

    /// The stored reference that inline `bond` names, current at `known_at`, with its
    /// pricing rule. Callables and floating rate notes are valued on stored terms only,
    /// so inline terms must equal them.
    pub async fn stored_terms(
        &self,
        bond: &ports::reference_data::BondReferenceData,
        known_at: convex_core::contracts::UtcTimestamp,
    ) -> Result<
        ports::reference_master::ResolvedBondReference,
        request_valuation::RequestValuationError,
    > {
        let lookup = ports::reference_master::ReferenceLookup {
            as_of: known_at,
            known_at,
        };
        match self
            .reference_at_for_pricing(&bond.instrument_id, lookup)
            .await?
        {
            Some(resolved) if resolved.record.bond.as_ref() == Some(bond) => Ok(resolved),
            _ => Err(request_valuation::RequestValuationError::UnstoredTerms),
        }
    }

    /// The pricing rule of the stored bond inline `bond` names, at `context`'s cutoff,
    /// when its stored terms then equal the inline ones; none otherwise, and the bond is
    /// quoted by price. The rule is read first, so a bond with none reads nothing more;
    /// only the terms are compared, so inline terms that differ never need the stored
    /// version's resources to resolve.
    pub async fn rule_for_inline_terms(
        &self,
        context: &RequestContext,
        bond: &ports::reference_data::BondReferenceData,
    ) -> Result<
        Option<ports::level_pricing::RequestPricingRule>,
        ports::reference_repository::ReferenceError,
    > {
        // An id no stored bond can have names no stored rule.
        if convex_core::contracts::InstrumentId::new(bond.instrument_id.as_str()).is_err() {
            return Ok(None);
        }
        let repository = &self.storage.bonds;
        let lookup = context.lookup();
        let Some(rule) = repository
            .pricing_rule_for_request(&bond.instrument_id, lookup)
            .await?
        else {
            return Ok(None);
        };
        let stored = repository.get_at(&bond.instrument_id, lookup).await?;
        Ok(stored
            .is_some_and(|stored| stored.bond.as_ref() == Some(bond))
            .then_some(rule))
    }

    /// Value a stored callable or floating rate note at request time: an
    /// unpublished one-instrument snapshot under `context` at `known_at`, with `mark` as
    /// a labelled `request` quote, valued through [`Self::evaluate_context`] as the stream
    /// values a bond. The mark is a clean price, or the level of a bond whose model values
    /// its rule's level itself: a callable's yield to worst on its workouts, or a floating
    /// rate note's discount margin. Without a mark every measure fails
    /// `MISSING_MARKET_DATA`. Nothing is stored.
    pub async fn value_request(
        &self,
        context: &mut RequestContext,
        reference: &ports::reference_master::ResolvedBondReference,
        settlement_date: convex_core::contracts::BusinessDate,
        known_at: convex_core::contracts::UtcTimestamp,
        mark: Option<level_pricing::QuotedInput>,
    ) -> Result<request_valuation::RequestValuation, request_valuation::RequestValuationError> {
        use request_valuation::RequestValuationError;
        let valuer = self
            .request
            .as_ref()
            .ok_or(RequestValuationError::NoRuntime)?;
        let (snapshot, valuation, curves) = valuer
            .prepare(context, reference, settlement_date, known_at, mark)
            .await?;
        let invalid = |_| ports::TraitError::InvalidInput("invalid request identity");
        // As the stream names its valuations, by context.
        let request =
            convex_core::contracts::RequestId::new(format!("request-{}", valuation.cache_key()))
                .map_err(invalid)?;
        let calculated = convex_core::contracts::UtcTimestamp::from_datetime(chrono::Utc::now())
            .map_err(invalid)?
            .max(known_at);
        let result = self
            .evaluate_context(snapshot, valuation, request, calculated)
            .await?;
        Ok(request_valuation::RequestValuation { result, curves })
    }

    /// Get the pricing router.
    pub fn pricing_router(&self) -> &Arc<PricingRouter> {
        &self.pricing_router
    }

    /// Get the ETF pricer.
    pub fn etf_pricer(&self) -> &Arc<EtfPricer> {
        &self.etf_pricer
    }

    /// Get the portfolio analyzer.
    pub fn portfolio_analyzer(&self) -> &Arc<PortfolioAnalyzer> {
        &self.portfolio_analyzer
    }

    /// Get the engine configuration.
    pub fn config(&self) -> &EngineConfig {
        &self.config
    }

    /// The sole authoritative source for reference reads and mutations.
    pub fn reference_repository(
        &self,
    ) -> &Arc<dyn ports::reference_repository::ReferenceRepository> {
        &self.storage.bonds
    }

    /// Read full reference terms and the exact version consumed by a pricing request.
    pub async fn reference_for_pricing(
        &self,
        id: &convex_core::ids::InstrumentId,
    ) -> Result<
        Option<ports::reference_repository::ReferenceRecord>,
        ports::reference_repository::ReferenceError,
    > {
        let time = convex_core::contracts::UtcTimestamp::from_datetime(chrono::Utc::now())
            .map_err(|_| ports::reference_repository::ReferenceError::Unavailable)?;
        let lookup = ports::reference_master::ReferenceLookup {
            as_of: time,
            known_at: time,
        };
        Ok(self
            .reference_at_for_pricing(id, lookup)
            .await?
            .map(|resolved| resolved.record))
    }

    /// A stored bond's reference at `lookup`, resolved for valuation: its terms, their
    /// resources and its pricing rule's pin.
    pub async fn reference_at_for_pricing(
        &self,
        id: &convex_core::ids::InstrumentId,
        lookup: ports::reference_master::ReferenceLookup,
    ) -> Result<
        Option<ports::reference_master::ResolvedBondReference>,
        ports::reference_repository::ReferenceError,
    > {
        self.storage.bonds.for_valuation(id, lookup).await
    }

    /// The rule a stored bond's reference was resolved with, `pin`, as a request reads
    /// it: with its width, read at the pinned version.
    pub async fn pinned_rule_for_request(
        &self,
        instrument_id: &convex_core::ids::InstrumentId,
        pin: Option<ports::level_pricing::ResolvedPricingRule>,
    ) -> Result<
        Option<ports::level_pricing::RequestPricingRule>,
        ports::reference_repository::ReferenceError,
    > {
        match pin {
            None => Ok(None),
            Some(pin) => self
                .storage
                .bonds
                .pinned_pricing_rule_for_request(instrument_id, &pin)
                .await
                .map(Some),
        }
    }

    /// A bond's rule at request time, for every route that quotes a stored bond: `rule`
    /// is its pin and width, from [`Self::pinned_rule_for_request`] or
    /// [`Self::rule_for_inline_terms`], and the set it names is read at `context`'s
    /// cutoff, with each security's pinned terms and Live clean price mid. The context
    /// keeps each set it read, so a batch reads one set once. A rule that no longer
    /// applies to `bond`, one revised since the rule was committed, is refused before
    /// anything is read.
    pub async fn rule_in_force(
        &self,
        context: &mut RequestContext,
        bond: &ports::reference_data::BondReferenceData,
        rule: Option<ports::level_pricing::RequestPricingRule>,
    ) -> Result<Option<level_pricing::PricingRuleInForce>, level_pricing::LevelError> {
        let Some(ports::level_pricing::RequestPricingRule { pin: rule, width }) = rule else {
            return Ok(None);
        };
        if !rule.applies_to(bond) {
            return Err(level_pricing::LevelError::Refused(
                ports::level_pricing::RULE_DOES_NOT_APPLY.into(),
            ));
        }
        let benchmark_set = match &rule.benchmark_set_id {
            None => None,
            Some(id) => Some(match context.benchmark_sets.get(id) {
                Some(read) => read?,
                None => {
                    let read = self.benchmark_set_quotes(id, context.lookup()).await;
                    context.benchmark_sets.keep(id.clone(), read)?
                }
            }),
        };
        Ok(Some(level_pricing::PricingRuleInForce {
            rule,
            width,
            benchmark_set,
        }))
    }

    /// [`Self::rule_in_force`] for a route that quotes mid only, such as the calculator:
    /// from `pin`, the rule a stored bond's reference was resolved with, and the set it
    /// names. The rule's width is not read.
    pub async fn rule_in_force_mid_only(
        &self,
        context: &mut RequestContext,
        bond: &ports::reference_data::BondReferenceData,
        pin: Option<ports::level_pricing::ResolvedPricingRule>,
    ) -> Result<Option<level_pricing::PricingRuleInForce>, level_pricing::LevelError> {
        let rule = pin.map(|pin| ports::level_pricing::RequestPricingRule { pin, width: None });
        self.rule_in_force(context, bond, rule).await
    }

    /// The configuration's dated swap from `settlement` to `bond`'s maturity, priced at the
    /// context's cutoff on its discount and swap curves `curves`, from
    /// [`RequestContext::curves_for`], and on the index's fixings due by then, or why it is
    /// not. None when the configuration names no dated swap, or `bond` is not a plain
    /// bullet.
    pub async fn dated_swap(
        &self,
        context: &mut RequestContext,
        curves: &PricingCurves,
        bond: &ports::reference_data::BondReferenceData,
        settlement: convex_core::Date,
    ) -> Option<pricing_router::DatedSwapInput> {
        let maturity = bond.maturity_date?;
        context.config.dated_swap.as_ref()?;
        if !ports::level_pricing::is_plain_bullet(bond) {
            return None;
        }
        let priced = self
            .price_dated_swap(context, curves, maturity, settlement)
            .await;
        Some(pricing_router::DatedSwapInput::of(priced))
    }

    async fn price_dated_swap(
        &self,
        context: &mut RequestContext,
        curves: &PricingCurves,
        maturity: convex_core::Date,
        settlement: convex_core::Date,
    ) -> Result<dated_swap::PricedDatedSwap, optional_valuation::Failure> {
        let resolved = self.resolved_dated_swap(context).await?;
        let swap = self
            .swaps
            .dated_swaps
            .of(&context.config, Some(&resolved), &self.calendars)?;
        let projection = curves.benchmark.as_ref().ok_or_else(|| {
            optional_valuation::failure(
                convex_core::contracts::ErrorCode::MissingMarketData,
                "a dated swap needs the configuration's swap curve",
            )
        })?;
        let known_at = context.cutoff.known_at;
        let valuation_date = convex_core::Date::from(known_at.datetime().date_naive());
        let observed = swap.observed_by(settlement, maturity, valuation_date)?;
        let fixings = self
            .swap_fixings(&[observed], &curves.resolved, known_at)
            .await?;
        swap.par_rate(
            settlement,
            maturity,
            dated_swap::DatedSwapMarket {
                curves: curves.resolved.curve_set(),
                discount_inputs: &curves.discount.inputs_hash,
                projection_inputs: &projection.inputs_hash,
                fixings: &fixings,
                valuation_date,
                known_at,
            },
        )
    }

    /// The configuration's cross-currency basis swap from `settlement` to `bond`'s maturity,
    /// priced at the context's cutoff on its four curves and on both its indices' fixings due
    /// by then, or why it is not. Its curves are read as a set of their own, so one that is
    /// missing or stale refuses this swap and leaves the bond's price. None when the
    /// configuration names no basis swap, or `bond` is not a plain bullet.
    pub async fn cross_currency_basis(
        &self,
        context: &mut RequestContext,
        bond: &ports::reference_data::BondReferenceData,
        settlement: convex_core::Date,
    ) -> Option<pricing_router::CrossCurrencyBasisInput> {
        let maturity = bond.maturity_date?;
        context.config.cross_currency_basis.as_ref()?;
        if !ports::level_pricing::is_plain_bullet(bond) {
            return None;
        }
        let priced = self
            .price_cross_currency_basis(context, maturity, settlement)
            .await;
        Some(pricing_router::CrossCurrencyBasisInput::of(priced))
    }

    async fn price_cross_currency_basis(
        &self,
        context: &mut RequestContext,
        maturity: convex_core::Date,
        settlement: convex_core::Date,
    ) -> Result<cross_currency_basis::PricedCrossCurrencyBasis, optional_valuation::Failure> {
        use convex_core::ids::CurveId;
        let resolved = self.resolved_cross_currency_basis(context).await?;
        let basis = self.swaps.cross_currency_bases.of(
            &context.config,
            Some(&resolved),
            &self.calendars,
        )?;
        let curve_ids = cross_currency_basis::BasisCurves::of(&context.config)
            .ok_or_else(cross_currency_basis::not_named)?
            .try_map(|id| Ok::<_, optional_valuation::Failure>(CurveId::new(*id)))?;
        let curves = context
            .read(&curve_ids.into_array())
            .await
            .map_err(curve_failure)?;
        let inputs = context.basis_inputs.get_or_init(&context.config, |id| {
            curves.inputs_hash(&CurveId::new(id)).map_err(curve_failure)
        })?;
        let known_at = context.cutoff.known_at;
        let valuation_date = convex_core::Date::from(known_at.datetime().date_naive());
        let observed = basis.observed_by(settlement, maturity, valuation_date)?;
        let fixings = self
            .swap_fixings(&[observed.bond, observed.funding], &curves, known_at)
            .await?;
        basis.par_spread(
            settlement,
            maturity,
            cross_currency_basis::CrossCurrencyBasisMarket {
                curves: curves.curve_set(),
                inputs,
                fixings: &fixings,
                valuation_date,
                known_at,
            },
        )
    }

    /// The records of the configuration's dated swap at the context's cutoff, read once.
    async fn resolved_dated_swap(
        &self,
        context: &mut RequestContext,
    ) -> Result<Arc<ports::level_pricing::ResolvedDatedSwap>, optional_valuation::Failure> {
        use convex_core::contracts::ErrorCode;
        use optional_valuation::failure;
        if let Some(resolved) = &context.dated_swap {
            return Ok(resolved.clone());
        }
        let convention_id = context
            .config
            .dated_swap
            .as_ref()
            .map(|swap| swap.convention_id.clone())
            .ok_or_else(|| {
                failure(
                    ErrorCode::InvalidInput,
                    "the configuration names no dated swap",
                )
            })?;
        let mut calendars = ports::reference_repository::CalendarReads::at(context.lookup());
        let resolved = self
            .storage
            .bonds
            .dated_swap_reading(&convention_id, &mut calendars)
            .await
            .map_err(|e| failure(ErrorCode::MissingReference, format!("the dated swap: {e}")))?;
        let resolved = Arc::new(resolved);
        context.dated_swap = Some(resolved.clone());
        Ok(resolved)
    }

    /// The records of the configuration's cross-currency basis swap at the context's cutoff,
    /// beside those of the dated swap whose index one leg pays, read once.
    async fn resolved_cross_currency_basis(
        &self,
        context: &mut RequestContext,
    ) -> Result<Arc<ports::level_pricing::ResolvedCrossCurrencyBasis>, optional_valuation::Failure>
    {
        if let Some(resolved) = &context.cross_currency_basis {
            return Ok(resolved.clone());
        }
        let dated_swap = self.resolved_dated_swap(context).await?;
        let convention_id = context
            .config
            .cross_currency_basis
            .as_ref()
            .map(|basis| basis.convention_id.clone())
            .ok_or_else(cross_currency_basis::not_named)?;
        let mut calendars = ports::reference_repository::CalendarReads::at(context.lookup());
        let resolved = self
            .storage
            .bonds
            .cross_currency_basis_reading(&convention_id, &dated_swap, &mut calendars)
            .await
            .map_err(|e| {
                optional_valuation::failure(
                    convex_core::contracts::ErrorCode::MissingReference,
                    format!("the cross-currency basis swap: {e}"),
                )
            })?;
        let resolved = Arc::new(resolved);
        context.cross_currency_basis = Some(resolved.clone());
        Ok(resolved)
    }

    /// The fixings the swaps' `observed` read or miss at `known_at`, over their projection
    /// curves in `curves`.
    async fn swap_fixings(
        &self,
        observed: &[configured_swap::SwapFixings],
        curves: &curve_resolution::ResolvedCurves,
        known_at: convex_core::contracts::UtcTimestamp,
    ) -> Result<Vec<ports::snapshot::SnapshotFixing>, optional_valuation::Failure> {
        use convex_core::contracts::ErrorCode;
        use optional_valuation::failure;
        let mut observed_at = Vec::with_capacity(observed.len());
        for observed in observed {
            let projection = convex_core::ids::CurveId::new(observed.projection_curve());
            let start = curves
                .native(&projection)
                .map_err(curve_failure)?
                .recipe()
                .reference_date;
            observed_at.push(observed.observations().at(known_at, Some(start))?);
        }
        let Some(reader) = self.request.as_ref() else {
            // A swap whose observations are all projected needs no fixing.
            if observed_at.iter().all(|at| at.read_keys(&[]).is_empty()) {
                return Ok(Vec::new());
            }
            return Err(failure(
                ErrorCode::MissingMarketData,
                "a configured swap reads its indices' fixings, which only a runtime reads",
            ));
        };
        reader
            .read_observed(&observed_at, known_at)
            .await
            .map_err(|e| failure(ErrorCode::MissingMarketData, e.to_string()))
    }

    /// The level stage at request time under `in_force`, from [`Self::rule_in_force`],
    /// sharing each benchmark's solved yield with every request quoted to it. With no
    /// rule a price is taken as given.
    pub fn price_in_force(
        &self,
        bond: &ports::reference_data::BondReferenceData,
        calendar: &calendars::ResolvedCalendar,
        in_force: Option<&level_pricing::PricingRuleInForce>,
        input: level_pricing::QuotedInput,
        settlement: convex_core::Date,
        quoted_over: level_pricing::QuotedOver<'_>,
    ) -> Result<level_pricing::RulePricing, level_pricing::LevelError> {
        level_pricing::price_under_rule(
            bond,
            calendar,
            in_force,
            input,
            settlement,
            quoted_over,
            &self.benchmark_yield_cache,
        )
    }

    /// [`Self::price_in_force`] for a trade of `size`: the rule's width for its size,
    /// scaled by its client tier's factor. A size beyond the schedule's last bucket, or a
    /// scaled width past its unit's widest, is refused.
    #[allow(clippy::too_many_arguments)]
    pub fn price_for_trade(
        &self,
        bond: &ports::reference_data::BondReferenceData,
        calendar: &calendars::ResolvedCalendar,
        in_force: Option<&level_pricing::PricingRuleInForce>,
        input: level_pricing::QuotedInput,
        size: level_pricing::TradeSize,
        settlement: convex_core::Date,
        quoted_over: level_pricing::QuotedOver<'_>,
    ) -> Result<level_pricing::RulePricing, level_pricing::LevelError> {
        level_pricing::price_sized(
            bond,
            calendar,
            in_force,
            input,
            Some(size),
            settlement,
            quoted_over,
            &self.benchmark_yield_cache,
        )
    }

    /// The calculator's stage at request time: `level`, quoted by `method`, priced mid only
    /// against the set the bond's rule `in_force` names, as [`Self::rule_in_force`] read
    /// it, with the G-spread at the rule's tenor basis, sharing each benchmark's solved
    /// yield as [`Self::price_in_force`] does.
    #[allow(clippy::too_many_arguments)]
    pub fn price_by_method(
        &self,
        bond: &ports::reference_data::BondReferenceData,
        calendar: &calendars::ResolvedCalendar,
        in_force: Option<&level_pricing::PricingRuleInForce>,
        method: &ports::level_pricing::PricingMethod,
        level: rust_decimal::Decimal,
        settlement: convex_core::Date,
        quoted_over: level_pricing::QuotedOver<'_>,
    ) -> Result<level_pricing::RulePricing, level_pricing::LevelError> {
        level_pricing::price_by_method(
            bond,
            calendar,
            in_force,
            method,
            level,
            settlement,
            quoted_over,
            &self.benchmark_yield_cache,
        )
    }

    /// A perpetual's G-spread at its worst call over the set its rule `in_force` names, as
    /// [`Self::rule_in_force`] read it, sharing each benchmark's solved yield as
    /// [`Self::price_in_force`] does; none when the rule names no set.
    pub fn perpetual_g_spread(
        &self,
        bond: &ports::reference_data::BondReferenceData,
        in_force: Option<&level_pricing::PricingRuleInForce>,
        valuation: &perpetual_valuation::PerpetualValuation,
        settlement: convex_core::Date,
    ) -> Option<Result<rust_decimal::Decimal, level_pricing::LevelError>> {
        level_pricing::perpetual_g_spread_under_rule(
            bond,
            in_force,
            valuation,
            settlement,
            &self.benchmark_yield_cache,
        )
    }

    /// The benchmark set `id` in force at `lookup`, each security's pinned terms, the
    /// version of its calendar in force at `lookup`, and its Live clean price mid. A set not
    /// in force, a security not stored at its pinned version by the cutoff, one whose
    /// calendar has no usable version then, or one without a usable Live price refuses by
    /// name.
    async fn benchmark_set_quotes(
        &self,
        id: &convex_core::contracts::ReferenceDataId,
        lookup: ports::reference_master::ReferenceLookup,
    ) -> Result<level_pricing::BenchmarkSetQuotes, level_pricing::LevelError> {
        use convex_core::contracts::{DataQuality, ValuationSubject};
        use level_pricing::{BenchmarkQuote, BenchmarkSetQuotes, LevelError};
        let repository = &self.storage.bonds;
        let set = repository
            .benchmark_set_for_valuation(id, lookup)
            .await?
            .ok_or_else(|| {
                LevelError::Refused(format!(
                    "benchmark set {} is not in force at the cutoff",
                    id.as_str()
                ))
            })?;
        // One read of the Live table, so every security is from the same tick.
        let live = self.runtime_results_of(
            set.securities
                .iter()
                .map(|security| security.instrument_id.as_str()),
        );
        let accepts_demo = self
            .configuration_use_cases()
            .is_some_and(|cases| cases.accepts(DataQuality::Demo));
        let mut quotes = Vec::with_capacity(set.securities.len());
        let mut calendar_reads = ports::reference_repository::CalendarReads::at(lookup);
        for security in set.securities {
            let key: convex_core::ids::InstrumentId = security.instrument_id.clone().into();
            let bond = repository
                .get_version(&key, security.version)
                .await?
                .filter(|r| r.recorded_at <= lookup.known_at)
                .and_then(|r| r.bond)
                .ok_or_else(|| {
                    level_pricing::benchmark_unavailable(
                        &security,
                        "its pinned version is not stored at the cutoff",
                    )
                })?;
            let calendar_id = &bond
                .contractual_terms
                .as_ref()
                .ok_or_else(|| {
                    level_pricing::benchmark_unavailable(&security, "it has no contractual terms")
                })?
                .calendar_id;
            let calendar = repository
                .calendar_reading(calendar_id, &mut calendar_reads)
                .await
                .ok()
                .and_then(|record| self.calendars.of(&record).ok())
                .ok_or_else(|| {
                    level_pricing::benchmark_unavailable(
                        &security,
                        "no usable version of its calendar is in force at the cutoff",
                    )
                })?;
            let record = live.iter().find(|record| {
                matches!(
                    &record.result.provenance().subject,
                    ValuationSubject::InstrumentVersion { instrument_id, .. }
                        if instrument_id == &security.instrument_id
                )
            });
            let live_price = level_pricing::live_clean_price_mid(
                record.map(|record| record.as_ref()),
                &security,
                lookup.known_at,
                accepts_demo,
            )?;
            quotes.push(BenchmarkQuote {
                security,
                bond,
                calendar,
                clean_price_mid: live_price.clean_price_mid,
                snapshot_id: live_price.snapshot_id,
            });
        }
        Ok(BenchmarkSetQuotes {
            benchmark_set_id: set.benchmark_set_id,
            version: set.version,
            quotes,
        })
    }

    /// Validate inline terms and their exact resource pins before service pricing, and
    /// resolve the version of the calendar they name in force at `reads`' cutoff. Each
    /// calendar is read once across every bond resolved with `reads`.
    pub async fn resolve_inline_reference(
        &self,
        bond: &ports::reference_data::BondReferenceData,
        reads: &mut ports::reference_repository::CalendarReads,
    ) -> Result<Arc<calendars::ResolvedCalendar>, ports::reference_repository::ReferenceError> {
        let resources = self.storage.bonds.resources_reading(bond, reads).await?;
        self.calendars
            .of(&resources.calendar)
            .map_err(ports::reference_repository::ReferenceError::InvalidInput)
    }

    /// Commit a reference use case through the authoritative repository, then notify
    /// [`Self::subscribe_reference_commits`] of the master keys it wrote. A retried command
    /// notifies again. The command is admitted first ([`admit_reference_command`]).
    pub async fn commit_reference(
        &self,
        command: &ports::reference_repository::ReferenceCommand,
        recorded_at: convex_core::contracts::UtcTimestamp,
    ) -> Result<
        ports::reference_repository::ReferenceCommit,
        ports::reference_repository::ReferenceError,
    > {
        admit_reference_command(command, self.storage.bonds.as_ref()).await?;
        let receipt = self.storage.bonds.commit(command, recorded_at).await?;
        if !receipt.master_records.is_empty() {
            let keys: ReferenceCommitNotice = receipt
                .master_records
                .iter()
                .map(|record| record.definition.key())
                .collect();
            // No receiver is not an error: nothing observes commits.
            let _ = self.commits.send(keys);
        }
        Ok(receipt)
    }

    /// Master keys of each reference command committed through
    /// [`Self::commit_reference`] from now on. Lag is explicit: a lagging receiver rereads.
    pub fn subscribe_reference_commits(
        &self,
    ) -> tokio::sync::broadcast::Receiver<ReferenceCommitNotice> {
        self.commits.subscribe()
    }
}

/// Admit a reference command before any repository commits it: each perpetual it writes
/// must build as the library's perpetual, each curve definition must decode into the
/// library's construction and read keys it can use, each bond level it overrides must be one
/// its bond's rule quotes, and the market data rules it adds must stay within their bound.
/// Every writer that commits reference data calls this first.
pub async fn admit_reference_command(
    command: &ports::reference_repository::ReferenceCommand,
    reference: &dyn ports::reference_repository::ReferenceRepository,
) -> Result<(), ports::reference_repository::ReferenceError> {
    // A retry returns its receipt, or is refused if its payload differs.
    if reference
        .get_commit(&command.idempotency_key)
        .await?
        .is_some()
    {
        return Ok(());
    }
    let stored = stored_perpetual_calendars(command, reference).await?;
    perpetual_valuation::admit_perpetuals(command, |calendar_id, at| {
        match perpetual_valuation::written_calendar(command, calendar_id, at) {
            Some(written) => written.map(Some),
            None => Ok(stored
                .iter()
                .find(|held| &held.calendar_id == calendar_id && held.effective_from == at)
                .map(|held| held.calendar.clone())),
        }
    })?;
    market_overrides::admit_bond_levels(command, reference).await?;
    market_data_sets::admit_market_data_rules(command, reference).await?;
    curve_instances::admit_curve_definitions(command, reference).await
}

/// The stored version of a calendar a perpetual names, in force at its effective start.
struct StoredPerpetualCalendar {
    calendar_id: convex_core::contracts::ReferenceDataId,
    effective_from: convex_core::contracts::UtcTimestamp,
    calendar: std::sync::Arc<calendars::ResolvedCalendar>,
}

/// The stored version of each calendar a perpetual `command` writes names, in force at the
/// perpetual's effective start, for one the command does not write itself.
async fn stored_perpetual_calendars(
    command: &ports::reference_repository::ReferenceCommand,
    reference: &dyn ports::reference_repository::ReferenceRepository,
) -> Result<Vec<StoredPerpetualCalendar>, ports::reference_repository::ReferenceError> {
    use ports::reference_repository::{ReferenceChange, ReferenceError};
    let known_at = convex_core::contracts::UtcTimestamp::from_datetime(chrono::Utc::now())
        .map_err(|_| ReferenceError::Unavailable)?;
    let mut stored = Vec::new();
    for change in &command.changes {
        let (ReferenceChange::Create { bond } | ReferenceChange::Update { bond, .. }) = change
        else {
            continue;
        };
        let Some(terms) = bond
            .contractual_terms
            .as_ref()
            .filter(|_| bond.is_perpetual())
        else {
            continue;
        };
        let at = terms.effective.from;
        if perpetual_valuation::writes_calendar(command, &terms.calendar_id, at) {
            continue;
        }
        let lookup = ports::reference_master::ReferenceLookup {
            as_of: at,
            known_at,
        };
        let key = ports::reference_master::MasterKey::Calendar(terms.calendar_id.clone());
        if let Some(record) = reference.get_master_at(&key, lookup).await? {
            let calendar =
                calendars::ResolvedCalendar::of(&record).map_err(ReferenceError::InvalidInput)?;
            stored.push(StoredPerpetualCalendar {
                calendar_id: terms.calendar_id.clone(),
                effective_from: at,
                calendar: std::sync::Arc::new(calendar),
            });
        }
    }
    Ok(stored)
}

/// Hexagonal port traits, re-exported from the [`convex_ports`] crate so that
/// `convex_engine::ports::*` paths keep working while adapters depend only on
/// the lightweight ports crate (not the whole engine).
pub use convex_ports as ports;
