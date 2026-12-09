//! A store written by `main` before calendars became reference data
//! (`fixtures/store-from-main/`, whose README says how it was written). Every stored record
//! still decodes and writes back to its own bytes, its runtime checkpoint restores to the
//! snapshot it named, and the store prices and builds its curves as `main` did.
#[path = "../../convex-engine/tests/support/configuration_setup.rs"]
mod configuration;

use configuration::runtime::{archive, make_engine, Setup};
use convex_core::contracts::*;
use convex_engine::curve_instances::{InstanceStamp, ObservationOrigin, ResolvedObservations};
use convex_engine::market_data_sets::GroupInForce;
use convex_engine::runtime::RuntimePlan;
use convex_engine::RuntimeInput;
use convex_ports::market_data_keys::MarketDataKey;
use convex_ports::market_data_set::ResolvedObservation;
use convex_ports::reference_master::{MasterKind, MasterRecord, ReferenceLookup};
use convex_ports::reference_repository::{CommittedReferenceCommand, ReferenceRecord};
use convex_ports::snapshot::{MarketSnapshot, SnapshotRepository as _, SNAPSHOT_SCHEMA};
use redb::{Database, ReadableDatabase, ReadableTable, TableDefinition};
use serde::{de::DeserializeOwned, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

const FIXTURE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/store-from-main"
);

/// A copy of the store in a new directory: opening a store writes to it.
fn store() -> (tempfile::TempDir, PathBuf) {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("store.redb");
    std::fs::copy(Path::new(FIXTURE).join("store.redb"), &path).unwrap();
    (directory, path)
}

fn fixture<T: DeserializeOwned>(name: &str) -> T {
    serde_json::from_slice(&std::fs::read(Path::new(FIXTURE).join(name)).unwrap()).unwrap()
}

/// Each row of `table` decodes as `T` and writes back to the bytes stored; how many rows.
fn rows_keep_their_bytes<K: redb::Key + 'static, T: DeserializeOwned + Serialize>(
    database: &Database,
    table: TableDefinition<K, &[u8]>,
    mut each: impl FnMut(&T),
) -> usize {
    let read = database.begin_read().unwrap();
    let table = read.open_table(table).unwrap();
    let mut rows = 0;
    for row in table.iter().unwrap() {
        let (_, stored) = row.unwrap();
        let stored = stored.value();
        let decoded: T = serde_json::from_slice(stored).unwrap();
        assert_eq!(
            serde_json::to_vec(&decoded).unwrap(),
            stored,
            "{}",
            String::from_utf8_lossy(stored)
        );
        each(&decoded);
        rows += 1;
    }
    rows
}

#[test]
fn every_stored_record_decodes_and_writes_back_to_its_own_bytes() {
    let (_directory, path) = store();
    let database = Database::create(&path).unwrap();
    let mut kinds = BTreeMap::new();
    let mut count = |record: &MasterRecord| {
        *kinds.entry(record.definition.kind()).or_insert(0) += 1;
    };
    rows_keep_their_bytes(
        &database,
        TableDefinition::<(&str, u64), &[u8]>::new("reference_master_history_v2"),
        &mut count,
    );
    for kind in [
        MasterKind::Calendar,
        MasterKind::RateIndex,
        MasterKind::Convention,
        MasterKind::Observable,
        MasterKind::CurveDefinition,
        MasterKind::Proposal,
    ] {
        assert!(kinds.contains_key(&kind), "{kind:?}: {kinds:?}");
    }
    // The calendar's revision and the proposal it closed.
    assert_eq!(kinds[&MasterKind::Calendar], 2);
    assert_eq!(kinds[&MasterKind::Proposal], 2);
    rows_keep_their_bytes(
        &database,
        TableDefinition::<&str, &[u8]>::new("reference_master_current_v2"),
        |_: &MasterRecord| {},
    );
    let bonds = rows_keep_their_bytes(
        &database,
        TableDefinition::<(&str, u64), &[u8]>::new("reference_history_v2"),
        |_: &ReferenceRecord| {},
    );
    assert_eq!(bonds, 2);
    let commands = rows_keep_their_bytes(
        &database,
        TableDefinition::<&str, &[u8]>::new("reference_commits_v2"),
        |_: &CommittedReferenceCommand| {},
    );
    assert!(commands >= 5, "{commands}");
    let snapshots = rows_keep_their_bytes(
        &database,
        TableDefinition::<&str, &[u8]>::new("market_snapshots_v1"),
        |snapshot: &MarketSnapshot| assert_eq!(snapshot.content().schema_version, 5),
    );
    assert_eq!(snapshots, 1);
}

/// The store opened as `main`'s runtime test setup opened it, running `plan`.
fn opened(directory: tempfile::TempDir, path: &Path, plan: RuntimePlan) -> Setup {
    let convex_ext_redb::RedbStorage {
        storage,
        runtime: store,
        snapshots,
        results,
        fixings,
    } = convex_ext_redb::open_redb_storage(path).unwrap();
    Setup {
        dir: directory,
        storage: Arc::new(storage),
        store,
        snapshots,
        results,
        fixings,
        plan,
    }
}

/// Run the captured runtime over `setup`'s plan once; what it published.
async fn run(setup: &Setup) -> Value {
    let engine = make_engine(
        setup,
        archive(setup),
        setup.plan.clone(),
        setup.store.clone(),
        RuntimeInput::Captured,
    );
    engine.start().await.unwrap();
    let published = engine.runtime_results();
    engine.shutdown().await.unwrap();
    serde_json::to_value(published).unwrap()
}

/// The schema of the stored snapshot each published result names.
async fn snapshot_schemas(setup: &Setup, published: &Value) -> Vec<u32> {
    let mut schemas = Vec::new();
    for record in published.as_array().unwrap() {
        let id: SnapshotId =
            serde_json::from_value(record["result"]["snapshot_id"].clone()).unwrap();
        let snapshot = setup.snapshots.get(&id).await.unwrap().unwrap();
        schemas.push(snapshot.content().schema_version);
    }
    schemas
}

/// Each published result's measures.
fn measures(published: &Value) -> Vec<Value> {
    published
        .as_array()
        .unwrap()
        .iter()
        .map(|record| record["result"]["results"].clone())
        .collect()
}

#[tokio::test]
async fn its_checkpoint_restores_and_it_prices_as_main_did() {
    let (directory, path) = store();
    let expected: Value = fixture("expected.json");
    let setup = opened(directory, &path, fixture("plan.json"));
    // The committed checkpoint restores to the stored snapshot it names: built under the
    // current schema, its id differs, so restore retries the schema `main` wrote.
    let restarted = run(&setup).await;
    assert_eq!(restarted, expected["restarted"]);
    assert_eq!(SNAPSHOT_SCHEMA, 6);
    assert_eq!(snapshot_schemas(&setup, &restarted).await, [5]);
    // A runtime with no checkpoint values the note afresh, to the same measures.
    let mut fresh = setup.plan.clone();
    fresh.runtime_id = SourceId::new("runtime-afresh").unwrap();
    let setup = Setup {
        plan: fresh,
        ..setup
    };
    let afresh = run(&setup).await;
    assert_eq!(measures(&afresh), measures(&expected["published"]));
    assert_eq!(snapshot_schemas(&setup, &afresh).await, [SNAPSHOT_SCHEMA]);
}

/// The two deposits' values the curves were built from.
fn deposit_values() -> ResolvedObservations {
    let values = [(1, "0.02", 21), (2, "0.03", 22)]
        .into_iter()
        .map(|(years, value, revision)| {
            (
                MarketDataKey::new(format!("deposit:usd-sofr:{years}Y")).unwrap(),
                ResolvedObservation {
                    source: SourceId::new("rates-feed").unwrap(),
                    unit: convex_ports::quote_event::QuoteUnit::DecimalRate,
                    bid: None,
                    ask: None,
                    mid: Some(ExactDecimal::parse(value).unwrap()),
                    quality: DataQuality::Valid,
                    source_time: configuration::runtime::fixture::time("2026-10-02T15:00:00Z"),
                    revision: Version::new(revision).unwrap(),
                },
            )
        })
        .collect();
    ResolvedObservations {
        origin: ObservationOrigin::Supplied,
        values,
    }
}

/// `value` without the inputs each record names, which later builds may add to.
fn without_inputs(mut value: Value) -> Value {
    match &mut value {
        Value::Object(map) => {
            map.remove("input_versions");
            for item in map.values_mut() {
                *item = without_inputs(item.take());
            }
        }
        Value::Array(items) => {
            for item in items {
                *item = without_inputs(item.take());
            }
        }
        _ => {}
    }
    value
}

#[tokio::test]
async fn its_curves_build_as_main_built_them() {
    let (directory, path) = store();
    let expected: Value = fixture("expected.json");
    let setup = opened(directory, &path, fixture("plan.json"));
    let at = configuration::runtime::fixture::time("2026-10-02T15:00:00Z");
    let lookup = ReferenceLookup {
        as_of: at,
        known_at: at,
    };
    let stamp = InstanceStamp {
        label: "store-from-main.v1".into(),
        version: Version::new(7).unwrap(),
        recorded_at: at,
        source: SourceId::new("convex-curve-instances").unwrap(),
        model_id: ModelId::new("curve-definitions-v1").unwrap(),
        max_age_ms: 86_400_000,
    };
    for group_id in ["USD-DEPOSITS", "USD-MONEY-MARKET"] {
        let id = ReferenceDataId::new(group_id).unwrap();
        let group = GroupInForce::read(setup.storage.bonds.as_ref(), &id, lookup)
            .await
            .unwrap()
            .unwrap();
        let references = group
            .references(setup.storage.bonds.as_ref(), lookup)
            .await
            .unwrap();
        let built = group
            .build(
                &references,
                &deposit_values(),
                &BTreeMap::new(),
                convex_core::Date::parse("2026-10-02").unwrap(),
                at,
                &stamp,
            )
            .unwrap();
        assert_eq!(
            without_inputs(serde_json::to_value(&built).unwrap()),
            without_inputs(expected["curves"][group_id].clone()),
            "{group_id}"
        );
    }
}
