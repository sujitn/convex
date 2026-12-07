//! Builder pattern for the pricing engine.

use std::sync::Arc;

use crate::ports::config::EngineConfig;
use crate::ports::storage::StorageAdapter;

use crate::error::EngineError;
use crate::PricingEngine;

/// Builder for constructing a [`PricingEngine`].
pub struct PricingEngineBuilder {
    config: Option<EngineConfig>,
    storage: Option<Arc<StorageAdapter>>,
    runtime: Option<crate::runtime::RuntimeServices>,
    configurations: Option<Arc<crate::configuration::ConfigurationUseCases>>,
    demo: bool,
    market_data_set_id: Option<convex_ports::market_data_set::MarketDataSetId>,
    observations: Option<Arc<dyn convex_ports::market_data_rules::ObservationSource>>,
    clock: Arc<dyn crate::runtime::RuntimeClock>,
}

impl PricingEngineBuilder {
    /// Create a new builder.
    pub fn new() -> Self {
        Self {
            config: None,
            storage: None,
            runtime: None,
            configurations: None,
            demo: false,
            market_data_set_id: None,
            observations: None,
            clock: Arc::new(crate::runtime::WallClock),
        }
    }

    /// Set the engine configuration.
    pub fn with_config(mut self, config: EngineConfig) -> Self {
        self.config = Some(config);
        self
    }

    /// Set the storage adapter.
    pub fn with_storage(mut self, storage: Arc<StorageAdapter>) -> Self {
        self.storage = Some(storage);
        self
    }

    /// The market data set the Live runtime reads: it prices its bonds from the set's
    /// overrides of their levels, and builds the curves the set's groups define. A runtime
    /// whose plan pins no curve needs an observation source to build them from.
    pub fn with_market_data_set_id(
        mut self,
        set_id: convex_ports::market_data_set::MarketDataSetId,
    ) -> Self {
        self.market_data_set_id = Some(set_id);
        self
    }

    /// Build the Live runtime's curves from these observations, through the fallback chains
    /// of the market data set it reads.
    pub fn with_observation_source(
        mut self,
        observations: Arc<dyn convex_ports::market_data_rules::ObservationSource>,
    ) -> Self {
        self.observations = Some(observations);
        self
    }

    /// The clock the runtime reads in place of the wall clock: a Live runtime's cutoffs,
    /// deadlines and calculation times follow it.
    pub fn with_runtime_clock(mut self, clock: Arc<dyn crate::runtime::RuntimeClock>) -> Self {
        self.clock = clock;
        self
    }

    /// Configure the sole event-driven pricing lifecycle and genuine I/O boundaries.
    pub fn with_runtime(mut self, services: crate::runtime::RuntimeServices) -> Self {
        self.runtime = Some(services);
        self
    }

    /// Enable audited application activation using capabilities of the actual adapter composition.
    pub fn with_configuration_use_cases(
        mut self,
        configurations: Arc<crate::configuration::ConfigurationUseCases>,
    ) -> Self {
        self.configurations = Some(configurations);
        self
    }

    /// Explicit idle demonstration mode. It performs no production pricing and is never ready.
    pub fn with_demo_mode(mut self) -> Self {
        self.demo = true;
        self
    }

    /// Build the pricing engine.
    pub fn build(self) -> Result<PricingEngine, EngineError> {
        let config = self.config.unwrap_or_default();

        let storage = self
            .storage
            .ok_or_else(|| EngineError::ConfigError("storage not configured".into()))?;

        if self.demo && self.runtime.is_some() {
            return Err(EngineError::ConfigError(
                "demo and configured runtime are mutually exclusive".into(),
            ));
        }
        if let Some(runtime) = &self.runtime {
            let plan = &runtime.plan;
            plan.validate()?;
            if self.market_data_set_id.is_some()
                && self.observations.is_none()
                && crate::curve_resolution::reads_stored_curves(plan.mode, &plan.assembly)
            {
                return Err(EngineError::ConfigError(
                    "a Live runtime that reads a market data set and pins no curve needs an \
                     observation source to build the set's curves from"
                        .into(),
                ));
            }
        }
        if !(1..=64).contains(&config.max_concurrent_calcs) {
            return Err(EngineError::ConfigError(
                "max_concurrent_calcs requires 1..=64".into(),
            ));
        }
        let request = self
            .runtime
            .as_ref()
            .map(|services| crate::request_valuation::RequestValuer::new(services, &storage));
        let mut engine = PricingEngine::new(config, storage);
        engine.configurations = self.configurations;
        engine.request = request;
        engine.market_data_set_id = self.market_data_set_id;
        engine.observations = self.observations;
        engine.runtime = crate::runtime::RuntimeController::new(
            self.runtime,
            self.demo,
            engine.config.max_concurrent_calcs,
            self.clock,
        );
        Ok(engine)
    }
}

impl Default for PricingEngineBuilder {
    fn default() -> Self {
        Self::new()
    }
}
