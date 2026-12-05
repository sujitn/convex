#[path = "support/configuration_setup.rs"]
mod configuration;
#[path = "support/curve_replay.rs"]
mod recipes;
use configuration::runtime::*;
use convex_core::contracts::*;
use convex_engine::{configuration::ConfigurationError, snapshot::SnapshotAssembler, RuntimeInput};
use convex_ports::snapshot::{MarketSnapshot, SnapshotRepository};
use std::sync::Arc;

#[tokio::test]
async fn actual_runtime_capture_value_and_restart_retain_complete_recipe_lineage() {
    let mut setup = setup().await;
    setup.plan.assembly.curves.clear();
    setup.plan.assembly.curve_recipes = vec![recipes::record(recipes::recipe())];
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
    assert_eq!(
        snapshot.content().schema_version,
        convex_ports::snapshot::SNAPSHOT_SCHEMA
    );
    assert_eq!(
        snapshot.content().curve_recipes[0].recipe,
        recipes::recipe()
    );
    assert!(snapshot.content().curves.is_empty());
    let lineage = &retained[0].result.provenance().input_versions;
    assert!(lineage.iter().any(|v| v.kind.as_str() == "curve"
        && v.id.as_str() == "USD-FIXTURE"
        && v.version.get() == 7));
    // The result names the curve; the curve's record names what it was built from.
    let built_from = |lineage: &[InputVersion]| {
        lineage.iter().any(|v| {
            v.kind.as_str() == "fixture-definition"
                && v.id.as_str() == "original-terms"
                && v.version.get() == 17
        })
    };
    assert!(built_from(
        &snapshot.content().curve_recipes[0].input_versions
    ));
    assert!(!built_from(lineage));
    let context = setup
        .plan
        .context(&snapshot, &InstrumentId::new("BOND-001").unwrap())
        .unwrap();
    let replay = engine
        .evaluate_context(
            snapshot,
            context,
            retained[0].result.request_id().clone(),
            retained[0].result.provenance().calculated_at,
        )
        .await
        .unwrap();
    assert_eq!(replay.envelope(), &retained[0].result);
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
async fn actual_configuration_stage_activation_capture_and_pin_checks_keep_recipes() {
    let setup = setup().await;
    let service = configuration::cases(&setup);
    let mut staged = configuration::fixture::staged(1);
    staged.document.assembly.curves.clear();
    staged.document.assembly.curve_recipes = vec![recipes::record(recipes::recipe())];
    service
        .stage(&staged, &configuration::fixtures(&setup))
        .await
        .unwrap();
    service
        .activate(
            &configuration::fixture::activate(1, 0, "complete-recipe"),
            &configuration::fixtures(&setup),
        )
        .await
        .unwrap();
    let selected = service
        .active(&SourceId::new("CONFIG-RESTORE").unwrap())
        .await
        .unwrap()
        .unwrap();
    let request = selected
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
    let mut changed = snapshot.content().clone();
    changed.curve_recipes[0].recipe["source"]["FlatForward"]["nodes"][2]["quote"]["value"] =
        2.9.into();
    let changed = MarketSnapshot::new(changed).unwrap();
    assert!(matches!(
        service.verify_snapshot_selection(&changed).await,
        Err(ConfigurationError::Conflict)
    ));
    let mut bad = staged.document.clone();
    bad.assembly.curve_recipes[0].recipe["dependencies"] =
        serde_json::json!([{"id":"missing","version":"exact-v1"}]);
    let report = service
        .validate(&bad, &configuration::fixtures(&setup))
        .await
        .unwrap();
    assert!(!report.valid);
}

/// A Live document that pins no curve data reads its curves from the store:
/// each fixture values on the revision recorded by its own cutoff, and a supplied
/// snapshot must carry exactly the records the store resolves at its cutoff.
#[tokio::test]
async fn unpinned_live_documents_resolve_stored_curves_at_each_cutoff() {
    use convex_ports::configuration::{ProviderCapability, RuntimeMode};
    let setup = setup().await;
    let mut staged = configuration::fixture::staged(1);
    staged.document.runtime.mode = RuntimeMode::Live;
    staged.document.providers[0]
        .capabilities
        .push(ProviderCapability::LiveImages);
    staged.document.assembly.curves.clear();
    let base = configuration::cases(&setup);
    let mut capabilities = base.capabilities().clone();
    capabilities.providers = staged.document.providers.clone();
    let service = base.with_capabilities(capabilities);
    let fixtures = configuration::fixtures(&setup);
    // Nothing is stored yet, so the fixture's snapshot lacks its curve.
    let report = service.validate(&staged.document, &fixtures).await.unwrap();
    assert!(!report.valid);
    assert!(
        report
            .issues
            .iter()
            .any(|i| i.code == "INVALID_FIXTURE_INPUTS"),
        "{:?}",
        report.issues
    );
    setup
        .storage
        .curves
        .save_recipe(&recipes::record(recipes::recipe()))
        .await
        .unwrap();
    service.stage(&staged, &fixtures).await.unwrap();
    service
        .activate(
            &configuration::fixture::activate(1, 0, "live-stored-curves"),
            &fixtures,
        )
        .await
        .unwrap();
    let selected = service
        .active(&SourceId::new("CONFIG-RESTORE").unwrap())
        .await
        .unwrap()
        .unwrap();
    let mut request = selected
        .capture(time(0), time(0), Version::new(1).unwrap())
        .unwrap();
    assert!(request.curve_recipes.is_empty());
    let assembler = SnapshotAssembler::new(
        setup.storage.bonds.clone(),
        setup.storage.configs.clone(),
        Arc::new(convex_ext_file::JsonFixingRepository::empty()),
        setup.snapshots.clone(),
    );
    request.curve_recipes = vec![recipes::record(recipes::recipe())];
    let snapshot = assembler
        .resolve(&request, &setup.plan.seed_events)
        .await
        .unwrap();
    service.verify_snapshot_selection(&snapshot).await.unwrap();
    // A snapshot without the stored revision is not what this activation consumes.
    request.curve_recipes.clear();
    let bare = assembler
        .resolve(&request, &setup.plan.seed_events)
        .await
        .unwrap();
    assert!(matches!(
        service.verify_snapshot_selection(&bare).await,
        Err(ConfigurationError::Conflict)
    ));
}

/// A Live document whose configured curve is built from another stored curve: each read
/// brings the base curve, at the revision the configured curve names, and the snapshot
/// requires it, so the snapshot assembles and verifies.
#[tokio::test]
async fn a_stored_dependency_joins_every_live_snapshot_of_its_curve() {
    use convex_ports::configuration::{ProviderCapability, RuntimeMode};
    let setup = setup().await;
    let mut staged = configuration::fixture::staged(1);
    staged.document.runtime.mode = RuntimeMode::Live;
    staged.document.providers[0]
        .capabilities
        .push(ProviderCapability::LiveImages);
    staged.document.assembly.curves.clear();
    let base = configuration::cases(&setup);
    let mut capabilities = base.capabilities().clone();
    capabilities.providers = staged.document.providers.clone();
    let service = base.with_capabilities(capabilities);
    let fixtures = configuration::fixtures(&setup);
    let mut base_recipe = recipes::recipe();
    base_recipe["key"]["id"] = "base".into();
    let mut view = recipes::recipe();
    view["dependencies"] = serde_json::json!([base_recipe["key"]]);
    view["source"] = serde_json::json!({"DiscountEquivalent": {"base": base_recipe["key"]}});
    for recipe in [base_recipe, view] {
        setup
            .storage
            .curves
            .save_recipe(&recipes::record(recipe))
            .await
            .unwrap();
    }
    service.stage(&staged, &fixtures).await.unwrap();
    service
        .activate(
            &configuration::fixture::activate(1, 0, "live-stored-dependency"),
            &fixtures,
        )
        .await
        .unwrap();
    let selected = service
        .active(&SourceId::new("CONFIG-RESTORE").unwrap())
        .await
        .unwrap()
        .unwrap();
    let mut request = selected
        .capture(time(0), time(0), Version::new(1).unwrap())
        .unwrap();
    let configured: Vec<_> = request
        .required_curves
        .iter()
        .map(|id| id.as_str().to_owned())
        .collect();
    request.curve_recipes = convex_engine::curve_resolution::live_curve_records(
        setup.storage.curves.as_ref(),
        &request.required_curves,
        request.known_at,
    )
    .await
    .unwrap();
    assert_eq!(request.curve_recipes.len(), 2);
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
    let mut required: Vec<_> = snapshot
        .content()
        .required_curves
        .iter()
        .map(|id| id.as_str().to_owned())
        .collect();
    required.sort();
    let mut expected = configured;
    expected.push("base".into());
    expected.sort();
    assert_eq!(required, expected);
    service.verify_snapshot_selection(&snapshot).await.unwrap();
}
