#[path = "support/configuration_setup.rs"]
mod configuration;
#[path = "support/calibration_replay.rs"]
mod replay;
#[path = "support/subscription_source.rs"]
mod subscription_source;
use configuration::runtime::*;
use convex_core::contracts::*;
use convex_engine::calibration_replay::{capture_calibration, FittedCalibration};
use convex_engine::{
    snapshot::SnapshotAssembler, RuntimeClock, RuntimeError, RuntimeInput, RuntimeMode,
    RuntimePhase,
};
use convex_ports::configuration::StagedConfiguration;
use convex_ports::snapshot::{MarketSnapshot, SharedCalibration, SnapshotRepository};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[tokio::test]
async fn full_original_product_graph_is_used_by_actual_runtime_and_restart() {
    let mut setup = setup().await;
    setup.plan.assembly.curves.clear();
    setup.plan.assembly.calibrations = vec![replay::runtime_capture()];
    let engine = make_engine(
        &setup,
        archive(&setup),
        setup.plan.clone(),
        setup.store.clone(),
        RuntimeInput::Captured,
    );
    engine.start().await.unwrap();
    assert!(engine.runtime_health().ready);
    let retained = engine.runtime_results();
    assert_eq!(retained.len(), 1);
    assert_eq!(retained[0].result.status(), ResultStatus::Complete);
    let snapshot = setup
        .snapshots
        .get(&retained[0].result.provenance().snapshot_id)
        .await
        .unwrap()
        .unwrap();
    assert!(snapshot.content().curve_recipes.is_empty() && snapshot.content().curves.is_empty());
    assert_eq!(
        snapshot.content().calibrations[0].inputs,
        replay::native::runtime_inputs()
    );
    let names = |lineage: &[InputVersion], kind: &str, id: &str, version: u64| {
        lineage
            .iter()
            .any(|p| p.kind.as_str() == kind && p.id.as_str() == id && p.version.get() == version)
    };
    let lineage = &retained[0].result.provenance().input_versions;
    assert!(names(
        lineage,
        "calibration",
        "fictional-complete-graph",
        11
    ));
    assert!(names(lineage, "curve", "USD-FIXTURE", 7));
    // The result names the capture; the capture names what it was built from.
    let capture = &snapshot.content().calibrations[0];
    assert!(names(
        &capture.input_versions,
        "calendar",
        "actual-calendar",
        17
    ));
    assert!(!names(lineage, "calendar", "actual-calendar", 17));
    engine.shutdown().await.unwrap();
    let reopened = make_engine(
        &setup,
        archive(&setup),
        setup.plan.clone(),
        setup.store.clone(),
        RuntimeInput::Captured,
    );
    reopened.start().await.unwrap();
    assert!(reopened.runtime_health().ready);
    assert_eq!(reopened.runtime_results(), retained);
    reopened.shutdown().await.unwrap();
}
#[tokio::test]
async fn real_configuration_stage_activation_and_snapshot_selection_retain_complete_capture() {
    let setup = setup().await;
    let service = configuration::cases(&setup);
    let mut staged = configuration::fixture::staged(1);
    staged.document.assembly.curves.clear();
    staged.document.assembly.calibrations = vec![replay::runtime_capture()];
    service
        .stage(&staged, &configuration::fixtures(&setup))
        .await
        .unwrap();
    service
        .activate(
            &configuration::fixture::activate(1, 0, "full-calibration"),
            &configuration::fixtures(&setup),
        )
        .await
        .unwrap();
    let active = service
        .active(&SourceId::new("CONFIG-RESTORE").unwrap())
        .await
        .unwrap()
        .unwrap();
    let request = active
        .capture(time(0), time(0), Version::new(1).unwrap())
        .unwrap();
    let assembler = SnapshotAssembler::new(
        setup.storage.bonds.clone(),
        setup.storage.configs.clone(),
        Arc::new(convex_ext_file::JsonFixingRepository::empty()),
        setup.snapshots.clone(),
    );
    let snapshot = assembler
        .resolve(&request, &setup.plan.seed_events)
        .await
        .unwrap();
    service.verify_snapshot_selection(&snapshot).await.unwrap();
    let mut invalid = staged.document.clone();
    invalid.assembly.calibrations[0].make_mut().expected["repricing"] = serde_json::json!([]);
    assert!(
        !service
            .validate(&invalid, &configuration::fixtures(&setup))
            .await
            .unwrap()
            .valid
    );
    let mut changed = snapshot.content().clone();
    changed.calibrations[0].make_mut().version = Version::new(12).unwrap();
    assert!(service
        .verify_snapshot_selection(&convex_ports::snapshot::MarketSnapshot::new(changed).unwrap())
        .await
        .is_err());
}
/// A configuration may list its captures in any order: it starts the runtime planned from
/// it, and listing them in another order applies hot.
#[tokio::test]
async fn a_configuration_starts_its_runtime_whatever_order_it_lists_its_captures_in() {
    let mut setup = setup().await;
    let service = configuration::cases(&setup);
    let fixtures = configuration::fixtures(&setup);
    let eur = replay::deposit_capture("EUR", "EUR-FIXTURE");
    let usd = replay::deposit_capture("USD", "USD-FIXTURE");
    let listed = |version, captures: [&SharedCalibration; 2]| {
        let mut staged = configuration::fixture::staged(version);
        let assembly = &mut staged.document.assembly;
        assembly.curves.clear();
        assembly.required_curves = ["EUR-FIXTURE", "USD-FIXTURE"]
            .map(|curve_id| CurveId::new(curve_id).unwrap())
            .to_vec();
        assembly.calibrations = captures.map(Clone::clone).to_vec();
        staged
    };
    let first = listed(1, [&usd, &eur]);
    service.stage(&first, &fixtures).await.unwrap();
    service
        .activate(&configuration::fixture::activate(1, 0, "listed"), &fixtures)
        .await
        .unwrap();
    let seed_events = setup.plan.seed_events.clone();
    setup.plan = convex_engine::configuration::plan(&first.document, seed_events);
    let engine = configuration::engine(&setup, service.clone());
    engine.start().await.unwrap();
    assert!(engine.runtime_health().ready);

    let second = listed(2, [&eur, &usd]);
    service.stage(&second, &fixtures).await.unwrap();
    let mut updates = engine.subscribe_results();
    let relisted = configuration::fixture::activate(2, 1, "relisted");
    let outcome = engine
        .activate_configuration(&relisted, &fixtures)
        .await
        .unwrap();
    assert!(!outcome.restart_required);
    let update = tokio::time::timeout(Duration::from_secs(5), updates.recv());
    let result = &update.await.unwrap().unwrap().result;
    assert_eq!(result.status(), ResultStatus::Complete);
    assert_eq!(result.provenance().configuration_version.get(), 2);
    engine.shutdown().await.unwrap();
}

/// Keeps each published snapshot in memory, so a test can tell whether two share a capture.
struct PublishedSnapshots {
    stored: Arc<dyn SnapshotRepository>,
    published: Mutex<Vec<MarketSnapshot>>,
}
#[async_trait::async_trait]
impl SnapshotRepository for PublishedSnapshots {
    async fn publish(&self, snapshot: &MarketSnapshot) -> Result<(), convex_ports::TraitError> {
        self.published.lock().unwrap().push(snapshot.clone());
        self.stored.publish(snapshot).await
    }
    async fn get(
        &self,
        id: &SnapshotId,
    ) -> Result<Option<MarketSnapshot>, convex_ports::TraitError> {
        self.stored.get(id).await
    }
}

/// Configuration `version`, holding a capture that lists its input versions out of the order
/// a snapshot holds them in.
fn calibrated(version: u64) -> StagedConfiguration {
    let at = time(0);
    let mut capture = replay::unsealed(replay::native::runtime_inputs(), at);
    let mut other = capture.input_versions[0].clone();
    other.id = SourceId::new("another-calendar").unwrap();
    capture.input_versions.push(other);
    let mut wire = serde_json::to_value(capture_calibration(capture, at, at).unwrap()).unwrap();
    wire["input_versions"].as_array_mut().unwrap().reverse();
    let mut staged = configuration::fixture::staged(version);
    staged.document.assembly.curves.clear();
    staged.document.assembly.calibrations = vec![serde_json::from_value(wire).unwrap()];
    staged
}

/// A Captured runtime reads the active configuration at each event, and values every
/// configuration it accepts on its plan's captures, so none is fitted again: neither at an
/// event, nor for a configuration activated without the runtime, which the next event reads.
#[tokio::test]
async fn every_event_values_on_the_fits_the_plan_holds() {
    let mut setup = setup().await;
    let service = configuration::cases(&setup);
    let fixtures = configuration::fixtures(&setup);
    let first = calibrated(1);
    service.stage(&first, &fixtures).await.unwrap();
    let activate = configuration::fixture::activate(1, 0, "calibrated");
    service.activate(&activate, &fixtures).await.unwrap();
    let seed_events = setup.plan.seed_events.clone();
    setup.plan = convex_engine::configuration::plan(&first.document, seed_events);
    let snapshots = Arc::new(PublishedSnapshots {
        stored: setup.snapshots.clone(),
        published: Mutex::default(),
    });
    let engine = configuration::engine_on(&setup, service.clone(), snapshots.clone());
    engine.start().await.unwrap();
    let mut updates = engine.subscribe_results();
    let mut quoted = async |sequence: u64| {
        let at = time(sequence as i64);
        let quote = event(sequence, sequence as i64, "99.25");
        engine.submit_update(quote, at, at).await.unwrap();
        let update = tokio::time::timeout(Duration::from_secs(5), updates.recv());
        let result = &update.await.unwrap().unwrap().result;
        assert_eq!(result.status(), ResultStatus::Complete);
        result.provenance().configuration_version.get()
    };
    assert_eq!([quoted(2).await, quoted(3).await], [1, 1]);
    service.stage(&calibrated(2), &fixtures).await.unwrap();
    let activate = configuration::fixture::activate(2, 1, "calibrated-again");
    service.activate(&activate, &fixtures).await.unwrap();
    assert_eq!(quoted(4).await, 2);
    engine.shutdown().await.unwrap();
    let published = snapshots.published.lock().unwrap();
    let captures: Vec<_> = (published.iter())
        .map(|snapshot| &snapshot.content().calibrations[0])
        .collect();
    assert_eq!(captures.len(), 4);
    assert!(captures.iter().all(|capture| capture.ptr_eq(captures[0])));
}

/// A runtime checks a selection's curves on its plan's captures, which are the same ones, so
/// the selection's own are not fitted.
#[tokio::test]
async fn a_selection_is_checked_on_the_fits_the_plan_holds() {
    let setup = setup().await;
    let service = configuration::cases(&setup);
    let fixtures = configuration::fixtures(&setup);
    let staged = calibrated(1);
    service.stage(&staged, &fixtures).await.unwrap();
    let activate = configuration::fixture::activate(1, 0, "calibrated");
    service.activate(&activate, &fixtures).await.unwrap();
    let id = SourceId::new("CONFIG-RESTORE").unwrap();
    let selected = service.active(&id).await.unwrap().unwrap();
    let plan = convex_engine::configuration::plan(&staged.document, vec![]);
    let concurrency = staged.document.process.max_concurrent_calcs;
    service
        .compatible_runtime(&plan, &staged.document.pricing, concurrency, &selected)
        .unwrap();
    let own = &selected.staged.document.assembly.calibrations[0];
    assert!(own.built::<FittedCalibration>().is_none());
}

/// A clock that reads what it was last set to.
struct SetClock(Mutex<UtcTimestamp>);
impl RuntimeClock for SetClock {
    fn now(&self) -> chrono::DateTime<chrono::Utc> {
        self.0.lock().unwrap().datetime()
    }
}

/// A capture is read on the UTC date it was fitted on. A Live runtime that pins one stops at
/// its first tick of the next date, before it values on it.
#[tokio::test]
async fn a_live_runtime_stops_where_its_pinned_capture_is_of_an_earlier_date() {
    let mut setup = setup().await;
    let clock = Arc::new(SetClock(Mutex::new(time(0))));
    setup.plan.mode = RuntimeMode::Live;
    setup.plan.seed_events.clear();
    setup.plan.assembly.curves.clear();
    setup.plan.assembly.calibrations = vec![replay::runtime_capture()];
    let source = Arc::new(subscription_source::SubscriptionSource::new());
    let engine = make_engine_on(
        clock.clone(),
        &setup,
        display_only(),
        setup.plan.clone(),
        setup.store.clone(),
        RuntimeInput::Live(source.clone()),
    );
    engine.start().await.unwrap();
    let mut updates = engine.subscribe_results();
    let quote = |sequence| {
        let stamp = clock.now().timestamp_millis();
        source.send(fixture::event(sequence, stamp, stamp, "99.25"));
    };
    quote(1);
    let update = tokio::time::timeout(Duration::from_secs(5), updates.recv());
    assert_eq!(
        update.await.unwrap().unwrap().result.status(),
        ResultStatus::Complete
    );
    *clock.0.lock().unwrap() = replay::timestamp("2026-10-03T00:00:00Z");
    quote(2);
    let stopped = async {
        while engine.runtime_health().phase != RuntimePhase::Failed {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(5), stopped)
        .await
        .unwrap();
    assert_eq!(
        engine.runtime_health().failure,
        Some(RuntimeError::RecoveryConflict.to_string())
    );
    assert!(updates.try_recv().is_err());
    assert!(engine.shutdown().await.is_err());
}
