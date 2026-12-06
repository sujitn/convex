//! The single composition root. The executable and the acceptance tests both call
//! [`compose`], so there is never a second, test-only wiring of storage and engine.

use std::io::Read;
use std::sync::Arc;

use async_trait::async_trait;
use tracing::warn;

use convex_engine::ports::config::EngineConfig;
use convex_engine::ports::market_data_set::{MarketDataSetId, SetPurpose};
use convex_engine::ports::reference_master::{MasterDefinition, MasterKey};
use convex_engine::ports::runtime::{PublishedValuation, ResultPublisher};
use convex_engine::ports::snapshot::{MarketSnapshot, SnapshotRepository};
use convex_engine::ports::TraitError;
use convex_engine::{
    PricingEngine, PricingEngineBuilder, RuntimeInput, RuntimeMode, RuntimePlan, RuntimeServices,
};

use crate::desk_levels::DeskLevels;
use crate::market::QuoteIngress;
use crate::{ConfigError, Server, ServerConfig, ServerProfile, StartupError};

const MAX_PLAN_BYTES: u64 = 16 * 1024 * 1024;
const MAX_EXECUTABLE_BYTES: u64 = 1024 * 1024 * 1024;

type Cause = Box<dyn std::error::Error + Send + Sync>;

/// A composed, not yet started server. Call `engine.start()`, then serve.
pub struct Composition {
    /// HTTP/WebSocket server over the composed engine, access control and core workflow.
    pub server: Server,
    /// The composed engine; its runtime lifecycle has not started.
    pub engine: Arc<PricingEngine>,
}

/// Validate startup settings, open storage and compose the engine and server.
///
/// Nothing is started or bound. The caller owns the lifecycle: `engine.start()`,
/// then `server.start()` or `server.serve_until(..)`. Dropping a stopped
/// composition releases the storage file, so a second call on the same
/// `storage_path` reopens the same durable state.
pub async fn compose(config: ServerConfig) -> Result<Composition, StartupError> {
    config.validate_startup()?;
    // Before the first tick, so every stage timing is kept.
    crate::telemetry::install();
    let access = crate::access::AccessControl::from_settings(&config.access).await?;
    if access.is_local_development() {
        warn!("Explicit local development access: loopback API has no authentication");
    }
    if config.profile == ServerProfile::Demo {
        warn!("Demo profile enabled: all server output is demonstration data");
    }
    let plan = match config.profile {
        ServerProfile::Replay | ServerProfile::Live if config.runtime_plan.is_some() => {
            Some(read_plan(&config)?)
        }
        _ => None,
    };

    refuse_file_storage(&config.storage_path)?;
    let convex_ext_redb::RedbStorage {
        storage,
        runtime: runtime_store,
        fixings: core_fixings,
        snapshots,
        results,
    } = convex_ext_redb::open_redb_storage(&config.storage_path).map_err(stage("storage"))?;
    let storage = Arc::new(storage);
    let plan = match (plan, &config.configuration_id) {
        (None, Some(id)) => Some(active_plan(&config, &storage, id).await?),
        (plan, _) => plan,
    };
    let core = Arc::new(convex_engine::core_workflow::CoreWorkflow::new(
        storage.bonds.clone(),
        storage.curves.clone(),
        core_fixings.clone(),
        snapshots.clone(),
        runtime_store.clone(),
        core_build_id()?,
    ));

    // Posted observations, which a Live runtime builds its set's curves from.
    let observations = Arc::new(crate::observations::ObservationBoard::default());
    let builder = PricingEngineBuilder::new()
        .with_config(EngineConfig::default())
        .with_storage(storage.clone())
        .with_observation_source(observations.clone());
    // Desk levels and overrides are read by a Live runtime, so they need one.
    let live = plan
        .as_ref()
        .is_some_and(|plan| plan.mode == RuntimeMode::Live);
    for (field, set) in [
        ("desk_level_source", &config.desk_level_source),
        ("market_data_set_id", &config.market_data_set_id),
    ] {
        if set.is_some() && !live {
            return Err(ConfigError::Unsupported {
                field,
                reason: "only a Live runtime reads it",
            }
            .into());
        }
    }
    let (builder, ingress) = match plan {
        Some(plan) => {
            let durable = Durable {
                runtime: runtime_store,
                fixings: core_fixings,
                snapshots,
                results,
            };
            with_runtime(builder, &config, plan, &storage, durable).await?
        }
        None => (builder.with_demo_mode(), None),
    };
    let engine = Arc::new(builder.build()?);

    let mut server = Server::with_access_control(config, engine.clone(), access)
        .with_observation_board(observations)
        .with_core_workflow(core)
        .with_audit_records(storage.audit.clone());
    if let Some(ingress) = ingress {
        server = server.with_quote_ingress(ingress);
    }
    Ok(Composition { server, engine })
}

/// The bounded plan file, in the mode its profile names, for this executable.
fn read_plan(config: &ServerConfig) -> Result<RuntimePlan, StartupError> {
    let path = config
        .runtime_plan
        .as_ref()
        .ok_or(ConfigError::InvalidValue {
            field: "runtime_plan",
            expected: "bounded JSON runtime plan",
        })?;
    let mut bytes = Vec::new();
    std::fs::File::open(path)?
        .take(MAX_PLAN_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_PLAN_BYTES {
        return Err(convex_engine::EngineError::from(
            convex_engine::RuntimeError::CapacityExceeded,
        )
        .into());
    }
    let plan: RuntimePlan =
        serde_json::from_slice(&bytes).map_err(|_| ConfigError::InvalidValue {
            field: "runtime_plan",
            expected: "complete supported schema 1 plan",
        })?;
    checked(config, plan)
}

/// The plan of the stored active configuration, compiled and activated offline with
/// `convex-config`. Its assembly is stored, so every restart plans the same digest.
async fn active_plan(
    config: &ServerConfig,
    storage: &convex_engine::ports::storage::StorageAdapter,
    id: &str,
) -> Result<RuntimePlan, StartupError> {
    let id = convex_core::contracts::SourceId::new(id).map_err(stage("configuration_id"))?;
    let active = storage
        .configuration
        .active(&id)
        .await
        .map_err(stage("active_configuration"))?
        .ok_or_else(|| stage("active_configuration")("no active configuration for the id"))?;
    checked(
        config,
        convex_engine::configuration::plan(&active.staged.document, vec![]),
    )
}

/// A plan runs only in its profile's mode and under this executable's build identity.
/// Production and demo run a stored configuration live; demo output is labelled demo.
fn checked(config: &ServerConfig, plan: RuntimePlan) -> Result<RuntimePlan, StartupError> {
    let mode = match config.profile {
        ServerProfile::Live | ServerProfile::Demo | ServerProfile::Production => RuntimeMode::Live,
        _ => RuntimeMode::Replay,
    };
    if plan.mode != mode || plan.build_id.as_str() != crate::SERVER_BUILD_ID {
        return Err(
            convex_engine::EngineError::from(convex_engine::RuntimeError::Configuration(
                "runtime plan must select the profile mode and this executable build identity",
            ))
            .into(),
        );
    }
    Ok(plan)
}

/// Before redb held snapshots and replay results they were files beside the database.
/// Startup refuses rather than ignore them: remove them, or keep the earlier build.
fn refuse_file_storage(storage_path: &str) -> Result<(), StartupError> {
    for suffix in [".core-snapshots", ".snapshots", ".results.jsonl"] {
        let path = format!("{storage_path}{suffix}");
        if std::fs::symlink_metadata(&path).is_ok() {
            return Err(stage("file_storage")(format!(
                "{path} predates redb snapshot and result storage; remove it or keep the earlier build"
            )));
        }
    }
    Ok(())
}

/// The runtime's durable ports, all on the one redb database.
struct Durable {
    runtime: Arc<convex_ext_redb::RedbRuntimeStore>,
    /// Published fixings, read by floating rate notes' snapshots.
    fixings: Arc<convex_ext_redb::RedbFixingRepository>,
    snapshots: Arc<convex_ext_redb::RedbSnapshotRepository>,
    results: Arc<convex_ext_redb::RedbResultPublisher>,
}

/// The runtime over the durable ports, and in Live the HTTP quote ingress that feeds it.
async fn with_runtime(
    builder: PricingEngineBuilder,
    config: &ServerConfig,
    plan: RuntimePlan,
    storage: &convex_engine::ports::storage::StorageAdapter,
    durable: Durable,
) -> Result<(PricingEngineBuilder, Option<Arc<QuoteIngress>>), StartupError> {
    let live = plan.mode == RuntimeMode::Live;
    let market_data_set_id = match &config.market_data_set_id {
        Some(set_id) => Some(owned_market_data_set_id(storage, set_id).await?),
        None => None,
    };
    let desk_levels = config
        .desk_level_source
        .as_deref()
        .zip(market_data_set_id.clone())
        .map(|(source, set_id)| DeskLevels::from_plan(source, set_id, &plan.assembly.quotes))
        .transpose()
        .map_err(stage("desk_level_source"))?;
    // Live quotes arrive only through the HTTP ingress, scoped to the plan's quote keys;
    // the desk's level source only through the desk's route.
    let ingress = live.then(|| {
        let ingress = QuoteIngress::new(plan.assembly.quotes.iter().map(|q| q.key.clone()));
        Arc::new(match desk_levels {
            Some(desk) => ingress.with_desk_levels(desk),
            None => ingress,
        })
    });
    let snapshots: Arc<dyn SnapshotRepository> = if live {
        Arc::new(UnstoredSnapshots)
    } else {
        durable.snapshots
    };
    let fixings = durable.fixings;
    let sources = plan
        .assembly
        .quotes
        .iter()
        .map(|q| convex_core::contracts::SourceId::new(&q.key.source))
        .collect::<Result<Vec<_>, _>>()
        .map_err(stage("runtime_plan_sources"))?;
    let mut capabilities = if live {
        crate::configuration_admin::local_live_capabilities(sources)
    } else {
        crate::configuration_admin::local_replay_capabilities(sources)
    }
    .map_err(stage("configuration_capabilities"))?;
    // Every demo-profile output is labelled demo, so Demo-quality inputs may be valued.
    capabilities.demo = config.profile == ServerProfile::Demo;
    let cases = Arc::new(crate::configuration_admin::database_use_cases(
        storage,
        fixings.clone(),
        snapshots.clone(),
        capabilities,
    ));
    let mut builder = match market_data_set_id {
        Some(set_id) => builder.with_market_data_set_id(set_id),
        None => builder,
    };
    if let Some(active) = cases
        .active(&plan.assembly.configuration.id)
        .await
        .map_err(stage("active_configuration"))?
    {
        builder = builder.with_config(EngineConfig {
            max_concurrent_calcs: active.staged.document.process.max_concurrent_calcs,
            ..EngineConfig::default()
        });
    }
    let (publisher, input): (Arc<dyn ResultPublisher>, RuntimeInput) = match &ingress {
        Some(ingress) => (
            Arc::new(DisplayOnlyPublisher),
            RuntimeInput::Live(ingress.clone()),
        ),
        None => {
            let quotes = config
                .quotes_file
                .as_ref()
                .ok_or(ConfigError::InvalidValue {
                    field: "quotes_file",
                    expected: "canonical JSONL quote events",
                })?;
            let replay =
                convex_ext_file::FileQuoteReplay::open(quotes).map_err(stage("quote_replay"))?;
            (durable.results, RuntimeInput::Replay(Box::new(replay)))
        }
    };
    let builder = builder
        .with_configuration_use_cases(cases)
        .with_runtime(RuntimeServices {
            plan,
            snapshots,
            fixings,
            store: durable.runtime,
            publisher,
            input,
        });
    Ok((builder, ingress))
}

/// The configured market data set's ID, which must name one the desk owns: a control set's
/// prices are verified independently of the desk's, and a scenario takes no override.
async fn owned_market_data_set_id(
    storage: &convex_engine::ports::storage::StorageAdapter,
    set_id: &str,
) -> Result<MarketDataSetId, StartupError> {
    let set_id = MarketDataSetId::new(set_id).map_err(stage("market_data_set_id"))?;
    let set = storage
        .bonds
        .get_master(&MasterKey::MarketDataSet(set_id.clone()))
        .await
        .map_err(stage("market_data_set_id"))?;
    match set.map(|record| record.definition) {
        Some(MasterDefinition::MarketDataSet(set))
            if matches!(set.purpose, SetPurpose::Live | SetPurpose::DeskClose) =>
        {
            Ok(set_id)
        }
        _ => Err(stage("market_data_set_id")(
            "market_data_set_id names no live or desk close market data set",
        )),
    }
}

/// Live market snapshots are not stored. The Live runtime never publishes one, and
/// configuration validation only resolves snapshots, so nothing is ever found here.
struct UnstoredSnapshots;

#[async_trait]
impl SnapshotRepository for UnstoredSnapshots {
    async fn publish(&self, _: &MarketSnapshot) -> Result<(), TraitError> {
        Err(TraitError::Unsupported(
            "live market snapshots are not stored",
        ))
    }

    async fn get(
        &self,
        _: &convex_core::contracts::SnapshotId,
    ) -> Result<Option<MarketSnapshot>, TraitError> {
        Ok(None)
    }
}

/// Live results reach WebSocket subscribers and `/api/v1/runtime/results` only. They are
/// not archived: every tick of every instrument would grow the result archive.
struct DisplayOnlyPublisher;

#[async_trait]
impl ResultPublisher for DisplayOnlyPublisher {
    async fn publish(&self, _: &PublishedValuation) -> Result<(), TraitError> {
        Ok(())
    }
}

fn stage<E: Into<Cause>>(stage: &'static str) -> impl FnOnce(E) -> StartupError {
    move |error| StartupError::Composition {
        stage,
        source: error.into(),
    }
}

// Cache identities change with the actual executable, including local builds.
fn core_build_id() -> Result<convex_core::contracts::ModelId, StartupError> {
    use sha2::{Digest, Sha256};
    let mut file = std::fs::File::open(std::env::current_exe()?)?;
    if file.metadata()?.len() > MAX_EXECUTABLE_BYTES {
        return Err(stage("build_identity")(
            "executable exceeds core build identity bound",
        ));
    }
    let mut hash = Sha256::new();
    let mut chunk = [0u8; 65536];
    loop {
        let count = file.read(&mut chunk)?;
        if count == 0 {
            break;
        }
        hash.update(&chunk[..count]);
    }
    convex_core::contracts::ModelId::new(format!("sha256:{:x}", hash.finalize()))
        .map_err(stage("build_identity"))
}
