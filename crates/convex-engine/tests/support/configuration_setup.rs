#![allow(dead_code)]
#[path = "runtime_setup.rs"]
pub mod runtime;
use convex_core::contracts::*;
use convex_engine::{
    configuration::*, PricingEngine, PricingEngineBuilder, RuntimeInput, RuntimeServices,
};
use convex_ext_file::*;
pub use runtime::configuration_fixture as fixture;
pub use runtime::{time, Setup};
use std::sync::Arc;

pub fn cases(setup: &Setup) -> Arc<ConfigurationUseCases> {
    cases_in(setup, false)
}
/// [`cases`], in a demonstration composition when `demo` says so.
pub fn cases_in(setup: &Setup, demo: bool) -> Arc<ConfigurationUseCases> {
    let document = fixture::document(1);
    Arc::new(ConfigurationUseCases::new(
        setup.storage.configuration.clone(),
        setup.storage.bonds.clone(),
        setup.storage.configs.clone(),
        setup.storage.curves.clone(),
        Arc::new(JsonFixingRepository::empty()),
        setup.snapshots.clone(),
        ConfigurationCapabilities {
            build_id: document.runtime.build_id,
            storage: document.process.storage,
            durable: true,
            atomic_activation: true,
            shared_writers: false,
            result_transport: document.process.result_transport,
            providers: document.providers,
            demo,
        },
    ))
}
pub fn fixtures(setup: &Setup) -> Vec<ConfigurationFixture> {
    vec![ConfigurationFixture {
        id: SourceId::new("bond-mid-regression").unwrap(),
        as_of: time(0),
        known_at: time(0),
        events: setup.plan.seed_events.clone(),
        expected: vec![ExpectedConfigurationMeasure {
            instrument_id: InstrumentId::new("BOND-001").unwrap(),
            measure: MeasureId::new("clean_price_mid").unwrap(),
            value: FiniteF64::new(99.25).unwrap(),
            tolerance: FiniteF64::new(0.0).unwrap(),
        }],
    }]
}
pub fn engine(setup: &Setup, cases: Arc<ConfigurationUseCases>) -> Arc<PricingEngine> {
    engine_on(setup, cases, setup.snapshots.clone())
}
/// [`engine`], with the runtime publishing its snapshots to `snapshots`.
pub fn engine_on(
    setup: &Setup,
    cases: Arc<ConfigurationUseCases>,
    snapshots: Arc<dyn convex_ports::snapshot::SnapshotRepository>,
) -> Arc<PricingEngine> {
    Arc::new(
        PricingEngineBuilder::new()
            .with_storage(setup.storage.clone())
            .with_configuration_use_cases(cases)
            .with_runtime(RuntimeServices {
                plan: setup.plan.clone(),
                snapshots,
                fixings: Arc::new(JsonFixingRepository::empty()),
                store: setup.store.clone(),
                publisher: runtime::archive(setup),
                input: RuntimeInput::Captured,
            })
            .build()
            .unwrap(),
    )
}
/// A started captured runtime over `setup`'s plan, with `recipes` stored and
/// configuration version 2 activated, so it also values requests.
pub async fn request_runtime(
    setup: &Setup,
    recipes: Vec<convex_ports::snapshot::SnapshotCurveRecipe>,
) -> Arc<PricingEngine> {
    for recipe in &recipes {
        setup.storage.curves.save_recipe(recipe).await.unwrap();
    }
    let config = setup
        .storage
        .configs
        .get_version("CONFIG-RESTORE", 2)
        .await
        .unwrap()
        .unwrap();
    let engine = runtime::make_engine(
        setup,
        runtime::archive(setup),
        setup.plan.clone(),
        setup.store.clone(),
        RuntimeInput::Captured,
    );
    engine.start().await.unwrap();
    // A runtime without configuration use cases starts only with nothing activated.
    activate_pricing(setup, &config).await;
    engine
}
/// A published measure's value as a float.
pub fn measure(result: &ResultEnvelope, name: &str) -> f64 {
    match &result.results()[&MeasureId::new(name).unwrap()].value {
        MeasureValue::Price(v) => v.value().decimal().try_into().unwrap(),
        MeasureValue::ModelPrice(v) => v.value().get(),
        MeasureValue::ModelBps(v) => v.value().get(),
        MeasureValue::ModelRate(v) => v.value().get(),
        MeasureValue::ModelYears(v) => v.value().get(),
        MeasureValue::ModelYearsSquared(v) => v.value().get(),
        other => panic!("{name}: {other:?}"),
    }
}
/// A published measure's quality.
pub fn quality_of(result: &ResultEnvelope, name: &str) -> DataQuality {
    result.results()[&MeasureId::new(name).unwrap()].quality
}
/// Each failed measure and why, in the result's order.
pub fn failures(result: &ResultEnvelope) -> Vec<(&str, ErrorCode)> {
    result
        .errors()
        .iter()
        .map(|error| (error.field().unwrap(), error.code()))
        .collect()
}
/// BOND-001 of the frozen `snapshot`, settling on `settlement` and valued for `measures`.
pub fn valued(
    snapshot: &convex_ports::snapshot::MarketSnapshot,
    settlement: BusinessDate,
    measures: impl IntoIterator<Item = &'static str>,
) -> ResultEnvelope {
    use convex_engine::context::{ValuationContext, ValuationContextSpec, ValuationScenario};
    use convex_engine::snapshot::{SnapshotValuator, BOND_NUMERICAL_POLICY, BOND_SNAPSHOT_MODEL};
    use convex_ports::configuration::{ConfigurationPin, NumericalSettings};
    let content = snapshot.content();
    let build_id = ModelId::new("frozen-valuation").unwrap();
    let instrument_id = InstrumentId::new("BOND-001").unwrap();
    let bond = snapshot.reference(instrument_id.as_str()).unwrap();
    let context = ValuationContext::new(ValuationContextSpec {
        snapshot_id: snapshot.id().clone(),
        generation: content.generation,
        reporting_currency: bond.record.bond.as_ref().unwrap().currency,
        subject: ValuationSubject::InstrumentVersion {
            instrument_id,
            version: Version::FIRST,
        },
        valuation_time: content.as_of,
        known_at: content.known_at,
        settlement_date: settlement,
        configuration: ConfigurationPin {
            id: SourceId::new(&content.configuration.config_id).unwrap(),
            version: Version::new(content.configuration.version).unwrap(),
        },
        model_id: ModelId::new(BOND_SNAPSHOT_MODEL).unwrap(),
        build_id: build_id.clone(),
        fixing_known_at: content.known_at,
        scenario: ValuationScenario::Base,
        numerical_settings: NumericalSettings {
            policy_id: ModelId::new(BOND_NUMERICAL_POLICY).unwrap(),
            bump_bps: FiniteF64::new(10.0).unwrap(),
        },
        measures: measures
            .into_iter()
            .map(|measure| MeasureId::new(measure).unwrap())
            .collect(),
    })
    .unwrap();
    SnapshotValuator::new(build_id, 1)
        .unwrap()
        .value(
            snapshot,
            &context,
            RequestId::new("frozen-valuation").unwrap(),
            content.known_at,
        )
        .unwrap()
        .envelope()
        .clone()
}
/// A yield-priced bond's DV01 is its modified duration times its dirty price over 10,000,
/// so a book's DV01 over its net value is its value-weighted modified duration.
pub fn assert_dv01_is_duration_times_dirty(result: &ResultEnvelope) {
    let duration = measure(result, "modified_duration_mid");
    let implied = measure(result, "dv01_mid") * 1e4 / measure(result, "dirty_price_mid");
    assert!(
        (implied - duration).abs() <= duration * 1e-12,
        "{implied} vs {duration}"
    );
}
/// Stage `config` in a fixture document and activate it, as an operator approves a
/// configuration, so request-time pricing resolves it.
pub async fn activate_pricing(setup: &Setup, config: &convex_ports::storage::BondPricingConfig) {
    let mut staged = fixture::staged(config.version);
    staged.document.pricing = config.clone();
    staged.document.assembly.configuration.version = Version::new(config.version).unwrap();
    setup.storage.configuration.stage(&staged).await.unwrap();
    setup
        .storage
        .configuration
        .activate(&fixture::activate(config.version, 0, "request-time"))
        .await
        .unwrap();
}
/// Value the instrument of a stream result at request time, at its cutoff and
/// `settlement`, with `mark` as a clean price, under the runtime's configuration.
pub async fn value_at(
    engine: &PricingEngine,
    stream: &ResultEnvelope,
    settlement: BusinessDate,
    mark: Option<&str>,
) -> Result<
    convex_engine::request_valuation::RequestValuation,
    convex_engine::request_valuation::RequestValuationError,
> {
    let mark =
        mark.map(|mid| convex_engine::level_pricing::QuotedInput::Price(mid.parse().unwrap()));
    value_quoted_at(engine, stream, settlement, mark).await
}
/// [`value_at`] with `mark` as quoted: a clean price or a level.
pub async fn value_quoted_at(
    engine: &PricingEngine,
    stream: &ResultEnvelope,
    settlement: BusinessDate,
    mark: Option<convex_engine::level_pricing::QuotedInput>,
) -> Result<
    convex_engine::request_valuation::RequestValuation,
    convex_engine::request_valuation::RequestValuationError,
> {
    let ValuationSubject::InstrumentVersion { instrument_id, .. } = &stream.provenance().subject
    else {
        panic!("instrument valuation")
    };
    let known_at = stream.provenance().known_at;
    value_known_at(engine, instrument_id, settlement, known_at, mark).await
}
/// Value `instrument_id` at request time at `known_at` and `settlement`, with `mark` as
/// quoted, under the runtime's configuration.
pub async fn value_known_at(
    engine: &PricingEngine,
    instrument_id: &InstrumentId,
    settlement: BusinessDate,
    known_at: UtcTimestamp,
    mark: Option<convex_engine::level_pricing::QuotedInput>,
) -> Result<
    convex_engine::request_valuation::RequestValuation,
    convex_engine::request_valuation::RequestValuationError,
> {
    let mut context = engine
        .request_context(None, convex_engine::RequestCutoff::stored_at(known_at))
        .await
        .unwrap();
    let reference = engine
        .reference_at_for_pricing(
            &instrument_id.clone().into(),
            convex_ports::reference_master::ReferenceLookup {
                as_of: known_at,
                known_at,
            },
        )
        .await
        .unwrap()
        .unwrap();
    engine
        .value_request(&mut context, &reference, settlement, known_at, mark)
        .await
}
