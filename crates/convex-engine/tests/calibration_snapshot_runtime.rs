#[path = "support/configuration_setup.rs"]
mod configuration;
#[path = "support/calibration_replay.rs"]
mod replay;
use configuration::runtime::*;
use convex_core::contracts::*;
use convex_engine::{snapshot::SnapshotAssembler, RuntimeInput};
use convex_ports::snapshot::{SharedCalibration, SnapshotRepository};
use std::sync::Arc;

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
    let update = tokio::time::timeout(std::time::Duration::from_secs(5), updates.recv());
    let result = &update.await.unwrap().unwrap().result;
    assert_eq!(result.status(), ResultStatus::Complete);
    assert_eq!(result.provenance().configuration_version.get(), 2);
    engine.shutdown().await.unwrap();
}
