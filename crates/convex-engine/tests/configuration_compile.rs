//! `assemble_from_repository` over real redb storage loaded from the showcase seed:
//! the compiled document pins what the repository held at the cutoff, and every
//! input it cannot pin is refused rather than defaulted.
use convex_core::contracts::*;
use convex_engine::configuration::{
    assemble_from_repository, ConfigurationCapabilities, ConfigurationError, PlanSelection,
};
use convex_ports::{
    configuration::*,
    reference_master::{BookDefinition, MasterChange, MasterDefinition, MasterKey},
    reference_repository::ReferenceCommand,
    snapshot::SnapshotCurveRecipe,
    storage::{BondPricingConfig, StorageAdapter},
};
use serde_json::{json, Value};

#[path = "../../convex-ports/tests/support/snapshot_fixtures.rs"]
mod fixture;
#[path = "support/products.rs"]
mod products;

/// Capture time of the seed: references, curves and pricing are recorded then.
const CAPTURE: &str = "2026-10-07T12:00:00Z";

fn seed() -> Value {
    let path =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../deploy/showcase/seed.json");
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

fn at(text: &str) -> UtcTimestamp {
    UtcTimestamp::parse(text).unwrap()
}

/// Seed references, curve recipes and the pricing configuration, plus one book.
async fn storage(dir: &tempfile::TempDir) -> (StorageAdapter, String) {
    let storage = convex_ext_redb::create_redb_storage(dir.path().join("inputs.redb")).unwrap();
    let seed = seed();
    for reference in seed["references"].as_array().unwrap() {
        let command: ReferenceCommand =
            serde_json::from_value(reference["command"].clone()).unwrap();
        storage
            .bonds
            .commit(&command, at(reference["recorded_at"].as_str().unwrap()))
            .await
            .unwrap();
    }
    for curve in seed["curves"].as_array().unwrap() {
        let recipe: SnapshotCurveRecipe = serde_json::from_value(curve.clone()).unwrap();
        storage.curves.save_recipe(&recipe).await.unwrap();
    }
    let pricing: BondPricingConfig =
        serde_json::from_value(seed["pricing_configs"][0].clone()).unwrap();
    storage.configs.save(&pricing).await.unwrap();
    let instrument = seed["references"][0]["command"]["changes"][0]["bond"]["instrument_id"]
        .as_str()
        .unwrap()
        .to_owned();
    book(
        &storage,
        "SHOWCASE-BOOK",
        &instrument,
        "2026-10-07T13:00:00Z",
    )
    .await;
    (storage, instrument)
}

async fn book(storage: &StorageAdapter, id: &str, instrument: &str, from: &str) {
    let definition: BookDefinition = serde_json::from_value(json!({
        "book_id": id,
        "owning_system": "test-bms",
        "name": null,
        "currency": null,
        "description": null,
        "effective": {"from": from, "until": null},
        "positions": [{
            "instrument_id": instrument,
            "quantity": "1000000",
            "unit": "face",
            "reference_version": null,
            "source_identifier": null,
            "sector": null,
            "rating": null
        }],
        "provenance": {"source": "test-bms", "evidence_reference": format!("test:{id}")}
    }))
    .unwrap();
    storage
        .bonds
        .commit(
            &ReferenceCommand {
                idempotency_key: RequestId::new(format!("book-{id}")).unwrap(),
                changes: vec![],
                master_changes: vec![MasterChange {
                    expected_version: None,
                    definition: MasterDefinition::Book(Box::new(definition)),
                }],
            },
            at(from),
        )
        .await
        .unwrap();
}

fn selection() -> PlanSelection {
    serde_json::from_value(json!({
        "schema_version": 1,
        "pricing_config": "SHOWCASE-USD",
        "books": ["SHOWCASE-BOOK"],
        "source": "showcase-feed",
        "fields": ["mid_price"],
        "quote_max_age_ms": 600_000,
        "max_source_skew_ms": 600_000,
        "as_of": "2026-10-07T14:00:00Z",
        "known_at": "2026-10-07T14:00:00Z",
        "mode": "live",
        "settlement_date": "2026-10-08",
        "measures": ["clean_price_mid"],
        "numerical_settings": {"policy_id": "convex-bond-router-v1", "bump_bps": 1.0},
        "max_concurrent_calcs": 4,
        "client_tiers": [{"client_tier": "1", "width_factor": "0.75"}]
    }))
    .unwrap()
}

fn capabilities(source: &str) -> ConfigurationCapabilities {
    capabilities_of(&[source])
}

/// A composition with a Live provider for each of `sources`.
fn capabilities_of(sources: &[&str]) -> ConfigurationCapabilities {
    ConfigurationCapabilities {
        build_id: ModelId::new("compile-test-build").unwrap(),
        storage: SourceId::new("redb-local").unwrap(),
        durable: true,
        atomic_activation: true,
        shared_writers: false,
        result_transport: SourceId::new("display-only").unwrap(),
        providers: sources
            .iter()
            .map(|source| ProviderBinding {
                source: SourceId::new(*source).unwrap(),
                capabilities: vec![
                    ProviderCapability::CanonicalQuotes,
                    ProviderCapability::LiveImages,
                ],
                credential: None,
            })
            .collect(),
        demo: false,
    }
}

async fn compile(
    storage: &StorageAdapter,
    selection: &PlanSelection,
    source: &str,
) -> Result<ConfigurationDocument, ConfigurationError> {
    compile_with(storage, selection, &capabilities(source)).await
}

async fn compile_with(
    storage: &StorageAdapter,
    selection: &PlanSelection,
    capabilities: &ConfigurationCapabilities,
) -> Result<ConfigurationDocument, ConfigurationError> {
    assemble_from_repository(
        selection,
        storage.bonds.as_ref(),
        storage.configs.as_ref(),
        storage.curves.as_ref(),
        capabilities,
    )
    .await
}

#[tokio::test]
async fn compiles_the_book_universe_with_exact_pins() {
    let dir = tempfile::tempdir().unwrap();
    let (storage, instrument) = storage(&dir).await;
    let document = compile(&storage, &selection(), "showcase-feed")
        .await
        .unwrap();
    assert_eq!(document.runtime.runtime_id.as_str(), "SHOWCASE-USD-v1");
    assert_eq!(document.runtime.mode, RuntimeMode::Live);
    assert_eq!(document.runtime.build_id.as_str(), "compile-test-build");
    assert_eq!(document.process.result_transport.as_str(), "display-only");
    assert_eq!(document.assembly.configuration.id.as_str(), "SHOWCASE-USD");
    assert_eq!(document.assembly.configuration.version.get(), 1);
    assert_eq!(document.assembly.instruments.len(), 1);
    assert_eq!(
        document.assembly.instruments[0].instrument_id.as_str(),
        instrument
    );
    assert_eq!(document.assembly.instruments[0].version.get(), 1);
    assert_eq!(document.assembly.quotes[0].key.source, "showcase-feed");
    let required: Vec<_> = document
        .assembly
        .required_curves
        .iter()
        .map(|id| id.as_str())
        .collect();
    assert_eq!(required, ["D.OIS", "P.SOFR"]);
    // Live names its curves and reads their revisions at each snapshot.
    assert!(document.assembly.curve_recipes.is_empty());
    // Replay pins the revisions current at the cutoff.
    let mut replay = selection();
    replay.mode = RuntimeMode::Replay;
    let mut replay_capabilities = capabilities("showcase-feed");
    replay_capabilities.providers[0]
        .capabilities
        .push(ProviderCapability::Replay);
    let pinned = assemble_from_repository(
        &replay,
        storage.bonds.as_ref(),
        storage.configs.as_ref(),
        storage.curves.as_ref(),
        &replay_capabilities,
    )
    .await
    .unwrap();
    let pins: Vec<_> = pinned
        .assembly
        .curve_recipes
        .iter()
        .map(|r| (r.curve_id.as_str(), r.version.get()))
        .collect();
    assert_eq!(pins, [("D.OIS", 1), ("P.SOFR", 1)]);
    // The same cutoff compiles the same document.
    let again = compile(&storage, &selection(), "showcase-feed")
        .await
        .unwrap();
    assert_eq!(again.digest().unwrap(), document.digest().unwrap());
}

/// The reason a compile was refused as invalid.
fn invalid(result: Result<ConfigurationDocument, ConfigurationError>) -> &'static str {
    match result {
        Err(ConfigurationError::Invalid(reason)) => reason,
        other => panic!("expected an invalid selection, got {other:?}"),
    }
}

#[tokio::test]
async fn refuses_inputs_it_cannot_pin() {
    let dir = tempfile::tempdir().unwrap();
    let (storage, instrument) = storage(&dir).await;

    // The book was recorded after this cutoff.
    let mut early = selection();
    early.as_of = at(CAPTURE);
    early.known_at = at(CAPTURE);
    assert_eq!(
        invalid(compile(&storage, &early, "showcase-feed").await),
        "book not found or not effective at the cutoff"
    );

    // A book that starts later is not effective at as_of.
    book(&storage, "LATER-BOOK", &instrument, "2026-10-07T13:30:00Z").await;
    let mut later = selection();
    later.books = vec![ReferenceDataId::new("LATER-BOOK").unwrap()];
    later.as_of = at("2026-10-07T13:15:00Z");
    assert_eq!(
        invalid(compile(&storage, &later, "showcase-feed").await),
        "book not found or not effective at the cutoff"
    );

    // A book retired before the cutoff is not found, though the version before it is open.
    book(
        &storage,
        "RETIRED-BOOK",
        &instrument,
        "2026-10-07T12:00:00Z",
    )
    .await;
    end_at(
        &storage,
        MasterKey::Book(ReferenceDataId::new("RETIRED-BOOK").unwrap()),
        "2026-10-07T13:00:00Z",
    )
    .await;
    let mut gone = selection();
    gone.books = vec![ReferenceDataId::new("RETIRED-BOOK").unwrap()];
    assert_eq!(
        invalid(compile(&storage, &gone, "showcase-feed").await),
        "book not found or not effective at the cutoff"
    );

    // Curves recorded at capture are past their one-day budget two days later.
    let mut stale = selection();
    stale.as_of = at("2026-10-09T14:00:00Z");
    stale.known_at = at("2026-10-09T14:00:00Z");
    assert_eq!(
        invalid(compile(&storage, &stale, "showcase-feed").await),
        "a configured curve has no fresh recipe of its role at the cutoff"
    );

    let mut unknown = selection();
    unknown.pricing_config = SourceId::new("NO-SUCH-CONFIG").unwrap();
    assert_eq!(
        invalid(compile(&storage, &unknown, "showcase-feed").await),
        "pricing configuration not found"
    );

    assert!(matches!(
        compile(&storage, &selection(), "other-feed").await,
        Err(ConfigurationError::Unsupported(_))
    ));

    let mut none = selection();
    none.books.clear();
    assert!(matches!(
        compile(&storage, &none, "showcase-feed").await,
        Err(ConfigurationError::Invalid(_))
    ));
}

/// Store `count` copies of the seed's bond, `WIDE-0000`..., and books of at most 1,000
/// positions holding them, `WIDE-BOOK-0`...; returns the books.
async fn wide(storage: &StorageAdapter, count: usize) -> Vec<ReferenceDataId> {
    let seed = seed();
    let template = seed["references"][0]["command"]["changes"][0].clone();
    let ids: Vec<String> = (0..count).map(|i| format!("WIDE-{i:04}")).collect();
    for (chunk, ids) in ids.chunks(256).enumerate() {
        let changes: Vec<Value> = ids
            .iter()
            .map(|id| {
                let mut change = template.clone();
                change["bond"]["instrument_id"] = json!(id);
                change["bond"]["isin"] = json!(format!("ISIN-{id}"));
                change
            })
            .collect();
        let command: ReferenceCommand = serde_json::from_value(json!({
            "idempotency_key": format!("wide-{chunk}"),
            "changes": changes,
            "master_changes": []
        }))
        .unwrap();
        storage.bonds.commit(&command, at(CAPTURE)).await.unwrap();
    }
    let mut books = Vec::new();
    for (n, ids) in ids.chunks(1000).enumerate() {
        let id = format!("WIDE-BOOK-{n}");
        let positions: Vec<Value> = ids
            .iter()
            .map(|instrument| {
                json!({
                    "instrument_id": instrument,
                    "quantity": "1000000",
                    "unit": "face",
                    "reference_version": null,
                    "source_identifier": null,
                    "sector": null,
                    "rating": null
                })
            })
            .collect();
        let definition: BookDefinition = serde_json::from_value(json!({
            "book_id": id,
            "owning_system": "test-bms",
            "name": null,
            "currency": null,
            "description": null,
            "effective": {"from": "2026-10-07T13:00:00Z", "until": null},
            "positions": positions,
            "provenance": {"source": "test-bms", "evidence_reference": format!("test:{id}")}
        }))
        .unwrap();
        storage
            .bonds
            .commit(
                &ReferenceCommand {
                    idempotency_key: RequestId::new(format!("book-{id}")).unwrap(),
                    changes: vec![],
                    master_changes: vec![MasterChange {
                        expected_version: None,
                        definition: MasterDefinition::Book(Box::new(definition)),
                    }],
                },
                at("2026-10-07T13:00:00Z"),
            )
            .await
            .unwrap();
        books.push(ReferenceDataId::new(id).unwrap());
    }
    books
}

/// Books holding 4,096 instruments compile to a Live document that validates; the
/// same books are refused as a Replay universe, past 256, and one more instrument is
/// refused as a Live one.
#[tokio::test]
async fn a_live_universe_compiles_up_to_4096_instruments_and_a_replay_one_up_to_256() {
    let dir = tempfile::tempdir().unwrap();
    let (storage, _) = storage(&dir).await;
    let books = wide(&storage, 4096).await;
    let mut live = selection();
    live.books = books.clone();
    let document = compile(&storage, &live, "showcase-feed").await.unwrap();
    assert_eq!(document.assembly.instruments.len(), 4096);
    assert_eq!(document.assembly.quotes.len(), 4096);
    document.validate().unwrap();

    let mut replay = live.clone();
    replay.mode = RuntimeMode::Replay;
    let mut replay_capabilities = capabilities("showcase-feed");
    replay_capabilities.providers[0]
        .capabilities
        .push(ProviderCapability::Replay);
    assert!(matches!(
        assemble_from_repository(
            &replay,
            storage.bonds.as_ref(),
            storage.configs.as_ref(),
            storage.curves.as_ref(),
            &replay_capabilities,
        )
        .await,
        Err(ConfigurationError::CapacityExceeded)
    ));

    let mut over = live;
    over.books
        .push(ReferenceDataId::new("SHOWCASE-BOOK").unwrap());
    assert!(matches!(
        compile(&storage, &over, "showcase-feed").await,
        Err(ConfigurationError::CapacityExceeded)
    ));
}

/// A Treasury: the seed's bond under `id` with a sovereign issuer, its own maturity and a
/// CUSIP.
fn treasury(id: &str, maturity: &str, cusip: &str) -> Value {
    let mut bond = seed()["references"][0]["command"]["changes"][0]["bond"].clone();
    bond["instrument_id"] = id.into();
    bond["issuer_type"] = "Sovereign".into();
    bond["maturity_date"] = maturity.into();
    bond["cusip"] = cusip.into();
    bond["isin"] = Value::Null;
    bond
}

/// Store the 2- and 10-year Treasuries (the seed's bond with a sovereign issuer), a
/// `UST-OTR` set of both, and a rule quoting the seed's bond `method` against it.
async fn level_desk(storage: &StorageAdapter, instrument: &str, method: Value) {
    let notes: Vec<Value> = [
        ("UST-2Y", "2028-01-15", "91282CAA9"),
        ("UST-10Y", "2035-01-15", "91282CBB6"),
    ]
    .into_iter()
    .map(|(id, maturity, cusip)| json!({"kind": "create", "bond": treasury(id, maturity, cusip)}))
    .collect();
    let effective = json!({"from": "2026-01-01T00:00:00Z", "until": null});
    let provenance = json!({"source": "desk", "evidence_reference": "compile-test"});
    let command: ReferenceCommand = serde_json::from_value(json!({
        "idempotency_key": "level-desk",
        "changes": notes,
        "master_changes": [
            {"expected_version": null, "definition": {"kind": "benchmark_set", "definition": {
                "benchmark_set_id": "UST-OTR",
                "currency": "USD",
                "securities": [
                    {"tenor": "2Y", "instrument_id": "UST-2Y", "version": 1},
                    {"tenor": "10Y", "instrument_id": "UST-10Y", "version": 1},
                ],
                "effective": effective,
                "provenance": provenance,
            }}},
            {"expected_version": null, "definition": {"kind": "pricing_rule", "definition": {
                "instrument_id": instrument,
                "method": method,
                "benchmark_set_id": "UST-OTR",
                "effective": effective,
                "provenance": provenance,
            }}},
        ],
    }))
    .unwrap();
    storage
        .bonds
        .commit(&command, at("2026-10-07T12:30:00Z"))
        .await
        .unwrap();
}

/// What a compiled quote reads: its instrument, source, fields and age.
fn quote_reads(document: &ConfigurationDocument) -> Vec<(String, String, Vec<String>, i64)> {
    document
        .assembly
        .quotes
        .iter()
        .map(|quote| {
            (
                quote.key.instrument_id.as_str().to_owned(),
                quote.key.source.clone(),
                quote
                    .fields
                    .iter()
                    .map(|field| {
                        serde_json::to_value(field)
                            .unwrap()
                            .as_str()
                            .unwrap()
                            .to_owned()
                    })
                    .collect(),
                quote.max_age_ms,
            )
        })
        .collect()
}

/// A book bond quoted as a spread over a benchmark set brings the set's Treasuries into
/// the universe at the versions the set pins, quoted by price, and reads its own spread
/// from the levels' source, as old as a trading day; without a levels source it reads its
/// spread from the selection's.
#[tokio::test]
async fn a_level_quoted_bond_brings_its_benchmarks_and_reads_its_level() {
    let dir = tempfile::tempdir().unwrap();
    let (storage, instrument) = storage(&dir).await;
    level_desk(
        &storage,
        &instrument,
        json!({"kind": "benchmark_spread", "tenor": "10Y"}),
    )
    .await;
    let mut desk = selection();
    desk.levels =
        Some(serde_json::from_value(json!({"source": "desk", "max_age_ms": 86_400_000})).unwrap());
    let document = compile_with(
        &storage,
        &desk,
        &capabilities_of(&["showcase-feed", "desk"]),
    )
    .await
    .unwrap();
    let pins: Vec<_> = document
        .assembly
        .instruments
        .iter()
        .map(|pin| (pin.instrument_id.as_str(), pin.version.get()))
        .collect();
    assert_eq!(
        pins,
        [(instrument.as_str(), 1), ("UST-10Y", 1), ("UST-2Y", 1)]
    );
    let feed = |id: &str| {
        (
            id.to_owned(),
            "showcase-feed".to_owned(),
            vec!["mid_price".to_owned()],
            600_000,
        )
    };
    assert_eq!(
        quote_reads(&document),
        [
            (
                instrument.clone(),
                "desk".to_owned(),
                vec!["mid_spread".to_owned()],
                86_400_000
            ),
            feed("UST-10Y"),
            feed("UST-2Y"),
        ]
    );
    assert_eq!(document.providers.len(), 2);

    let document = compile(&storage, &selection(), "showcase-feed")
        .await
        .unwrap();
    assert_eq!(
        quote_reads(&document)[0],
        (
            instrument.clone(),
            "showcase-feed".to_owned(),
            vec!["mid_spread".to_owned()],
            600_000
        )
    );
    assert_eq!(document.providers.len(), 1);
}

/// A callable quoted by its OAS reads its rule's field, `mid_spread`, as a note quoted by
/// its margin does.
#[tokio::test]
async fn a_callable_quoted_by_its_oas_reads_its_oas() {
    use convex_ports::{reference_master::CallStyle, reference_repository::ReferenceChange};
    let dir = tempfile::tempdir().unwrap();
    let (storage, instrument) = storage(&dir).await;
    let stored = storage
        .bonds
        .get(&instrument.clone().into())
        .await
        .unwrap()
        .unwrap();
    let command = ReferenceCommand {
        idempotency_key: RequestId::new("oas-callable").unwrap(),
        changes: vec![ReferenceChange::Update {
            bond: Box::new(products::callable(
                stored.bond.unwrap(),
                CallStyle::Bermudan,
            )),
            expected_version: stored.version,
        }],
        master_changes: vec![products::pricing_rule(&instrument, json!({"kind": "oas"}))],
    };
    storage
        .bonds
        .commit(&command, at("2026-10-07T12:30:00Z"))
        .await
        .unwrap();
    let document = compile(&storage, &selection(), "showcase-feed")
        .await
        .unwrap();
    assert_eq!(
        quote_reads(&document),
        [(
            instrument,
            "showcase-feed".to_owned(),
            vec!["mid_spread".to_owned()],
            600_000
        )]
    );
}

/// A bond quoted by an asset swap spread compiles only over a configured swap curve.
#[tokio::test]
async fn an_asset_swap_spread_needs_the_configured_swap_curve() {
    for kind in ["asset_swap_par", "asset_swap_proceeds"] {
        let dir = tempfile::tempdir().unwrap();
        let (storage, instrument) = storage(&dir).await;
        let rule = products::pricing_rule(&instrument, json!({"kind": kind}));
        let command = ReferenceCommand {
            idempotency_key: RequestId::new("asset-swap-rule").unwrap(),
            changes: vec![],
            master_changes: vec![rule],
        };
        storage
            .bonds
            .commit(&command, at("2026-10-07T12:30:00Z"))
            .await
            .unwrap();
        let document = compile(&storage, &selection(), "showcase-feed").await;
        assert_eq!(quote_reads(&document.unwrap())[0].2, ["mid_spread"]);

        let mut pricing: BondPricingConfig =
            serde_json::from_value(seed()["pricing_configs"][0].clone()).unwrap();
        pricing.analytics_curves.swap_curve = None;
        pricing.dated_swap = None;
        pricing.version += 1;
        storage.configs.save(&pricing).await.unwrap();
        assert_eq!(
            invalid(compile(&storage, &selection(), "showcase-feed").await),
            "a bond quoted by an asset swap spread needs the configuration's swap curve"
        );
    }
}

/// Why the showcase selection does not compile under `pricing`, saved as the next
/// version of its configuration.
async fn refused_under(storage: &StorageAdapter, pricing: &BondPricingConfig) -> &'static str {
    let mut pricing = pricing.clone();
    pricing.version += 1;
    storage.configs.save(&pricing).await.unwrap();
    invalid(compile(storage, &selection(), "showcase-feed").await)
}

/// A bond quoted by a yield-yield spread compiles only under a configured dated swap, and
/// a configured dated swap only on records in force and the curves of its index.
#[tokio::test]
async fn a_yield_yield_spread_needs_a_dated_swap_on_its_index() {
    let dir = tempfile::tempdir().unwrap();
    let (storage, instrument) = storage(&dir).await;
    let rule = products::pricing_rule(&instrument, json!({"kind": "asset_swap_yield_yield"}));
    let command = ReferenceCommand {
        idempotency_key: RequestId::new("yield-yield-rule").unwrap(),
        changes: vec![],
        master_changes: vec![rule],
    };
    storage
        .bonds
        .commit(&command, at("2026-10-07T12:30:00Z"))
        .await
        .unwrap();
    let document = compile(&storage, &selection(), "showcase-feed").await;
    assert_eq!(quote_reads(&document.unwrap())[0].2, ["mid_spread"]);

    let seeded: BondPricingConfig =
        serde_json::from_value(seed()["pricing_configs"][0].clone()).unwrap();
    let mut pricing = seeded.clone();
    pricing.dated_swap = None;
    assert_eq!(
        refused_under(&storage, &pricing).await,
        "a bond quoted by a yield-yield asset swap spread needs the configuration's dated swap"
    );

    // The swap curve projects another index.
    let mut pricing = seeded.clone();
    pricing.version += 1;
    pricing.analytics_curves.swap_curve = Some(convex_core::ids::CurveId::new("P.3M"));
    assert_eq!(
        refused_under(&storage, &pricing).await,
        "the swap curve projects the dated swap's index, in its currency"
    );
    // The discount curve is the swap's projection curve, which discounts nothing.
    let mut pricing = seeded.clone();
    pricing.version += 2;
    pricing.analytics_curves.discount_curve = convex_core::ids::CurveId::new("P.SOFR");
    assert_eq!(
        refused_under(&storage, &pricing).await,
        "the discount curve discounts the dated swap's currency, collateralized in it"
    );
    // No convention of its id is in force.
    let mut pricing = seeded.clone();
    pricing.version += 3;
    pricing.dated_swap.as_mut().unwrap().convention_id =
        ReferenceDataId::new("usd-sonia-ois").unwrap();
    assert_eq!(
        refused_under(&storage, &pricing).await,
        "the dated swap's convention, its index or a calendar is not in force at the cutoff"
    );
    // A bond convention, not a rates one.
    let mut pricing = seeded.clone();
    pricing.version += 4;
    pricing.dated_swap.as_mut().unwrap().convention_id =
        ReferenceDataId::new("convention-example").unwrap();
    assert_eq!(
        refused_under(&storage, &pricing).await,
        "the dated swap's convention, its index or a calendar is not in force at the cutoff"
    );
    // Reset rules on an overnight index.
    let mut pricing = seeded;
    pricing.version += 5;
    pricing.dated_swap.as_mut().unwrap().term_resets = Some(
        serde_json::from_value(json!({
            "tenor_months": 3,
            "rate_period": "ResetInterval",
            "reset_adjustment": "ModifiedFollowing",
            "fixing_adjustment": "Preceding",
            "index_end_of_month": false,
            "index_end_adjustment": "Unadjusted"
        }))
        .unwrap(),
    );
    assert_eq!(
        refused_under(&storage, &pricing).await,
        "a dated swap on an overnight index takes no reset rules"
    );
}

/// The records and curves a USD bond's basis into EUR reads beside the showcase's dated
/// swap: a €STR index, a second version of the SOFR index, basis conventions on the
/// showcase's calendar, and curves copied from the showcase's with another key, currency
/// and role.
async fn seed_basis_records(storage: &StorageAdapter) {
    let seed = seed();
    let commands = seed["references"].as_array().unwrap();
    let dated_swap_records = &commands
        .iter()
        .find(|command| command["command"]["idempotency_key"] == "showcase-dated-swap")
        .unwrap()["command"]["master_changes"];
    let sofr = &dated_swap_records[0]["definition"]["definition"];
    let ois = &dated_swap_records[1]["definition"]["definition"];
    let created = |kind: &str, definition: &Value| {
        json!({"expected_version": null,
            "definition": {"kind": kind, "definition": definition}})
    };
    let mut estr = sofr.clone();
    estr["rate_index_id"] = "eur-estr".into();
    estr["index_id"] = "EUR.ESTR".into();
    estr["currency"] = "EUR".into();
    let mut revised_sofr = sofr.clone();
    revised_sofr["publication_lag_business_days"] = 2.into();
    // A convention's two legs, each paying an index version, and the leg that resets.
    let basis = |convention_id: &str, legs: [(&str, u64); 2], resetting: Option<usize>| {
        let mut convention = ois.clone();
        convention["convention_id"] = convention_id.into();
        for (leg, (rate_index_id, version)) in legs.into_iter().enumerate() {
            let terms = &mut convention["settings"]["rates"]["legs"][leg];
            terms["rate"] = json!({"kind": "floating",
                "rate_index": {"id": rate_index_id, "version": version}});
            if resetting == Some(leg) {
                terms["notional"] = "resets_to_fx_forward".into();
            }
        }
        created("convention", &convention)
    };
    let (estr_leg, sofr_leg) = (("eur-estr", 1), ("usd-sofr", 1));
    let revised = json!({"expected_version": 1,
        "definition": {"kind": "rate_index", "definition": revised_sofr}});
    let command: ReferenceCommand = serde_json::from_value(json!({
        "idempotency_key": "basis-records", "changes": [],
        "master_changes": [
            created("rate_index", &estr),
            revised,
            basis("eurusd-xccy", [estr_leg, sofr_leg], None),
            basis("eurusd-xccy-usd-resets", [estr_leg, sofr_leg], Some(1)),
            basis("eurusd-xccy-revised-sofr", [estr_leg, ("usd-sofr", 2)], None),
        ],
    }))
    .unwrap();
    storage
        .bonds
        .commit(&command, at("2026-10-07T12:30:00Z"))
        .await
        .unwrap();

    let copy = |from: &str, id: &str, currency: &str, role: Value| {
        let curves = seed["curves"].as_array().unwrap();
        let source = curves.iter().find(|curve| curve["curve_id"] == from);
        let mut curve = source.unwrap().clone();
        curve["curve_id"] = id.into();
        curve["recipe"]["key"]["id"] = id.into();
        curve["recipe"]["currency"] = currency.into();
        curve["recipe"]["role"] = role;
        serde_json::from_value::<SnapshotCurveRecipe>(curve).unwrap()
    };
    let discount =
        |collateral: &str| json!({"kind": "Discount", "collateral_currency": collateral});
    for recipe in [
        copy("D.OIS", "D.ESTR", "EUR", discount("EUR")),
        copy("D.OIS", "D.EURUSD", "EUR", discount("USD")),
        copy("D.OIS", "D.USDEUR", "USD", discount("EUR")),
        copy("D.OIS", "D.EURGBP", "EUR", discount("GBP")),
        copy("D.OIS", "D.USDGBP", "USD", discount("GBP")),
        copy(
            "P.SOFR",
            "P.ESTR",
            "EUR",
            json!({"kind": "Projection", "index_id": "EUR.ESTR"}),
        ),
    ] {
        storage.curves.save_recipe(&recipe).await.unwrap();
    }
}

/// A cross-currency basis compiles under either leg's collateral and its curves join the
/// plan's required ones. One no valuation prices is refused, each reason by name.
#[tokio::test]
async fn a_cross_currency_basis_is_on_the_dated_swaps_index_under_one_legs_collateral() {
    type Basis = convex_ports::storage::CrossCurrencyBasisConfig;
    let dir = tempfile::tempdir().unwrap();
    let (storage, _) = storage(&dir).await;
    seed_basis_records(&storage).await;
    let mut pricing: BondPricingConfig =
        serde_json::from_value(seed()["pricing_configs"][0].clone()).unwrap();
    let under = |bond_discount: &str, funding_discount: &str| -> Basis {
        serde_json::from_value(json!({
            "convention_id": "eurusd-xccy",
            "collateral_agreement": {"id": "eurusd-csa", "version": 1},
            "bond_discount_curve": bond_discount,
            "funding_discount_curve": funding_discount,
            "funding_projection_curve": "P.ESTR"
        }))
        .unwrap()
    };
    let on = |convention_id: &str, basis: Basis| Basis {
        convention_id: ReferenceDataId::new(convention_id).unwrap(),
        ..basis
    };
    let usd_collateral = under("D.OIS", "D.EURUSD");
    let eur_collateral = under("D.USDEUR", "D.ESTR");

    for (basis, required) in [
        (
            usd_collateral.clone(),
            ["D.OIS", "P.SOFR", "D.EURUSD", "P.ESTR"].as_slice(),
        ),
        (
            on("eurusd-xccy-usd-resets", usd_collateral.clone()),
            &["D.OIS", "P.SOFR", "D.EURUSD", "P.ESTR"],
        ),
        (
            eur_collateral.clone(),
            &["D.OIS", "P.SOFR", "D.USDEUR", "D.ESTR", "P.ESTR"],
        ),
    ] {
        pricing.version += 1;
        pricing.cross_currency_basis = Some(basis);
        storage.configs.save(&pricing).await.unwrap();
        let document = compile(&storage, &selection(), "showcase-feed")
            .await
            .unwrap();
        assert_eq!(document.pricing, pricing);
        let curves = &document.assembly.required_curves;
        assert_eq!(
            curves.iter().map(|id| id.as_str()).collect::<Vec<_>>(),
            required
        );
    }

    let one_collateral = "the cross-currency basis's two discount curves are under one collateral currency, that of one of its legs";
    let own_currency =
        "the cross-currency basis's discount curves each discount their own leg's currency";
    let discounts =
        "the cross-currency basis's bond and funding discount curves are discount curves";
    let mut projected = usd_collateral.clone();
    projected.funding_projection_curve = "P.SOFR".into();
    for (basis, reason) in [
        (
            on("eurusd-libor", usd_collateral.clone()),
            "no version of the cross-currency basis's convention is in force",
        ),
        (
            on("convention-example", usd_collateral.clone()),
            "a swap's convention is a rates convention",
        ),
        (
            on("usd-sofr-ois", usd_collateral.clone()),
            "a cross-currency basis swap's legs are floating",
        ),
        (
            on("eurusd-xccy-revised-sofr", usd_collateral.clone()),
            "one leg of the cross-currency basis swap pays the dated swap's index, at the version that swap pins",
        ),
        (under("P.SOFR", "D.EURUSD"), discounts),
        (under("D.OIS", "P.ESTR"), discounts),
        (under("D.EURUSD", "D.OIS"), own_currency),
        (under("D.OIS", "D.ESTR"), one_collateral),
        (under("D.USDGBP", "D.EURGBP"), one_collateral),
        (
            on("eurusd-xccy-usd-resets", eur_collateral),
            "only the cross-currency basis's leg in its collateral currency resets its notional",
        ),
        (
            projected,
            "the cross-currency basis's funding projection curve projects its funding leg's index, in its currency",
        ),
        (
            under("D.OIS", "D.EURCHF"),
            "a configured curve has no fresh recipe of its role at the cutoff",
        ),
    ] {
        pricing.cross_currency_basis = Some(basis);
        assert_eq!(refused_under(&storage, &pricing).await, reason);
        pricing.version += 1;
    }
}

/// A bond quoted by a cross-currency yield-yield spread compiles only under a configured
/// cross-currency basis swap: the dated swap alone does not price it.
#[tokio::test]
async fn a_cross_currency_yield_yield_spread_needs_the_configured_basis_swap() {
    let dir = tempfile::tempdir().unwrap();
    let (storage, instrument) = storage(&dir).await;
    seed_basis_records(&storage).await;
    let method = json!({"kind": "cross_currency_asset_swap_yield_yield"});
    let command = ReferenceCommand {
        idempotency_key: RequestId::new("cross-currency-yield-yield-rule").unwrap(),
        changes: vec![],
        master_changes: vec![products::pricing_rule(&instrument, method)],
    };
    storage
        .bonds
        .commit(&command, at("2026-10-07T12:30:00Z"))
        .await
        .unwrap();
    let mut pricing: BondPricingConfig =
        serde_json::from_value(seed()["pricing_configs"][0].clone()).unwrap();
    assert!(pricing.dated_swap.is_some());
    pricing.cross_currency_basis = None;
    assert_eq!(
        refused_under(&storage, &pricing).await,
        "a bond quoted by a cross-currency yield-yield asset swap spread needs the configuration's cross-currency basis swap"
    );
    pricing.version += 2;
    pricing.cross_currency_basis = serde_json::from_value(json!({
        "convention_id": "eurusd-xccy",
        "collateral_agreement": {"id": "eurusd-csa", "version": 1},
        "bond_discount_curve": "D.OIS",
        "funding_discount_curve": "D.EURUSD",
        "funding_projection_curve": "P.ESTR"
    }))
    .unwrap();
    storage.configs.save(&pricing).await.unwrap();
    let document = compile(&storage, &selection(), "showcase-feed").await;
    assert_eq!(quote_reads(&document.unwrap())[0].2, ["mid_spread"]);
}

/// Benchmarks are quoted by price, at the versions their set pins, from a composed
/// provider; a compile that cannot give them that is refused.
#[tokio::test]
async fn a_level_quoted_universe_is_refused_when_its_benchmarks_cannot_be_priced() {
    let dir = tempfile::tempdir().unwrap();
    let (storage, instrument) = storage(&dir).await;
    level_desk(
        &storage,
        &instrument,
        json!({"kind": "benchmark_spread", "tenor": "10Y"}),
    )
    .await;
    let mut yields = selection();
    yields.fields = vec![serde_json::from_value(json!("mid_yield")).unwrap()];
    assert_eq!(
        invalid(compile(&storage, &yields, "showcase-feed").await),
        "benchmark securities are quoted by price: the selection's fields include mid_price"
    );

    let mut desk = selection();
    desk.levels =
        Some(serde_json::from_value(json!({"source": "desk", "max_age_ms": 86_400_000})).unwrap());
    assert!(matches!(
        compile(&storage, &desk, "showcase-feed").await,
        Err(ConfigurationError::Unsupported(_))
    ));

    // A book holds the 10-year at a later version than the set pins.
    let mut reopened = treasury("UST-10Y", "2035-01-15", "91282CBB6");
    reopened["description"] = "reopened".into();
    let command: ReferenceCommand = serde_json::from_value(json!({
        "idempotency_key": "reopen-10y",
        "changes": [{"kind": "update", "bond": reopened, "expected_version": 1}],
        "master_changes": [],
    }))
    .unwrap();
    storage
        .bonds
        .commit(&command, at("2026-10-07T12:45:00Z"))
        .await
        .unwrap();
    book(&storage, "TREASURY-BOOK", "UST-10Y", "2026-10-07T13:00:00Z").await;
    let mut both = selection();
    both.books
        .push(ReferenceDataId::new("TREASURY-BOOK").unwrap());
    assert_eq!(
        invalid(compile(&storage, &both, "showcase-feed").await),
        "a benchmark set pins another version of a book instrument"
    );

    // The rule now names a set that comes into force only after the cutoff.
    let later: ReferenceCommand = serde_json::from_value(json!({
        "idempotency_key": "later-set",
        "changes": [],
        "master_changes": [
            {"expected_version": null, "definition": {"kind": "benchmark_set", "definition": {
                "benchmark_set_id": "UST-LATER",
                "currency": "USD",
                "securities": [{"tenor": "10Y", "instrument_id": "UST-10Y", "version": 1}],
                "effective": {"from": "2026-12-01T00:00:00Z", "until": null},
                "provenance": {"source": "desk", "evidence_reference": "compile-test"},
            }}},
            {"expected_version": 1, "definition": {"kind": "pricing_rule", "definition": {
                "instrument_id": instrument,
                "method": {"kind": "benchmark_spread", "tenor": "10Y"},
                "benchmark_set_id": "UST-LATER",
                "effective": {"from": "2026-01-01T00:00:00Z", "until": null},
                "provenance": {"source": "desk", "evidence_reference": "compile-test"},
            }}},
        ],
    }))
    .unwrap();
    storage
        .bonds
        .commit(&later, at("2026-10-07T12:50:00Z"))
        .await
        .unwrap();
    assert_eq!(
        invalid(compile(&storage, &selection(), "showcase-feed").await),
        "a pricing rule names a benchmark set not in force at the cutoff"
    );
}

/// End a book's, rule's or set's current version at `until`, committed at the same time.
async fn end_at(storage: &StorageAdapter, key: MasterKey, until: &str) {
    let current = storage.bonds.get_master(&key).await.unwrap().unwrap();
    let mut definition = current.definition;
    let effective = match &mut definition {
        MasterDefinition::Book(book) => &mut book.effective,
        MasterDefinition::PricingRule(rule) => &mut rule.effective,
        MasterDefinition::BenchmarkSet(set) => &mut set.effective,
        _ => unreachable!("a book, a rule or a set"),
    };
    effective.until = Some(at(until));
    storage
        .bonds
        .commit(
            &ReferenceCommand {
                idempotency_key: RequestId::new(format!("end-{}", key.storage_key())).unwrap(),
                changes: vec![],
                master_changes: vec![MasterChange {
                    expected_version: Some(current.version),
                    definition,
                }],
            },
            at(until),
        )
        .await
        .unwrap();
}

/// A set ended before the cutoff is not in force, so a rule naming it is refused; a rule
/// ended before the cutoff is not in force, so its bond is quoted by price and brings no
/// benchmarks.
#[tokio::test]
async fn a_rule_or_set_ended_before_the_cutoff_is_not_in_force() {
    let dir = tempfile::tempdir().unwrap();
    let (storage, instrument) = storage(&dir).await;
    level_desk(
        &storage,
        &instrument,
        json!({"kind": "benchmark_spread", "tenor": "10Y"}),
    )
    .await;
    end_at(
        &storage,
        MasterKey::BenchmarkSet(ReferenceDataId::new("UST-OTR").unwrap()),
        "2026-10-07T12:40:00Z",
    )
    .await;
    assert_eq!(
        invalid(compile(&storage, &selection(), "showcase-feed").await),
        "a pricing rule names a benchmark set not in force at the cutoff"
    );
    end_at(
        &storage,
        MasterKey::PricingRule(InstrumentId::new(&instrument).unwrap()),
        "2026-10-07T12:50:00Z",
    )
    .await;
    let document = compile(&storage, &selection(), "showcase-feed")
        .await
        .unwrap();
    assert_eq!(
        quote_reads(&document),
        [(
            instrument.clone(),
            "showcase-feed".to_owned(),
            vec!["mid_price".to_owned()],
            600_000
        )]
    );
}

/// Two sets pinning one Treasury at different versions are refused: the universe values
/// one version, and the bonds quoted to the other could not be priced.
#[tokio::test]
async fn two_sets_pinning_one_security_at_different_versions_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let (storage, instrument) = storage(&dir).await;
    level_desk(
        &storage,
        &instrument,
        json!({"kind": "benchmark_spread", "tenor": "10Y"}),
    )
    .await;
    let mut reopened = treasury("UST-10Y", "2035-01-15", "91282CBB6");
    reopened["description"] = "reopened".into();
    let command: ReferenceCommand = serde_json::from_value(json!({
        "idempotency_key": "reopen-10y",
        "changes": [{"kind": "update", "bond": reopened, "expected_version": 1}],
        "master_changes": [],
    }))
    .unwrap();
    storage
        .bonds
        .commit(&command, at("2026-10-07T12:40:00Z"))
        .await
        .unwrap();
    let effective = json!({"from": "2026-01-01T00:00:00Z", "until": null});
    let provenance = json!({"source": "desk", "evidence_reference": "compile-test"});
    let command: ReferenceCommand = serde_json::from_value(json!({
        "idempotency_key": "new-set",
        "changes": [],
        "master_changes": [
            {"expected_version": null, "definition": {"kind": "benchmark_set", "definition": {
                "benchmark_set_id": "UST-NEW",
                "currency": "USD",
                "securities": [{"tenor": "10Y", "instrument_id": "UST-10Y", "version": 2}],
                "effective": effective,
                "provenance": provenance,
            }}},
            {"expected_version": null, "definition": {"kind": "pricing_rule", "definition": {
                "instrument_id": "UST-2Y",
                "method": {"kind": "price"},
                "benchmark_set_id": "UST-NEW",
                "effective": effective,
                "provenance": provenance,
            }}},
        ],
    }))
    .unwrap();
    storage
        .bonds
        .commit(&command, at("2026-10-07T12:45:00Z"))
        .await
        .unwrap();
    book(&storage, "TREASURY-BOOK", "UST-2Y", "2026-10-07T13:00:00Z").await;
    let mut both = selection();
    both.books
        .push(ReferenceDataId::new("TREASURY-BOOK").unwrap());
    match compile(&storage, &both, "showcase-feed").await {
        Err(ConfigurationError::Invalid(reason)) => assert_eq!(
            reason,
            "two benchmark sets pin different versions of one security"
        ),
        other => panic!("expected an invalid selection, got {other:?}"),
    }
}

/// A configured curve built from another stored curve brings that curve into every
/// snapshot of it: the document reads from its configured curves, each dependency at the
/// revision its dependant names, and a snapshot requires every curve it holds.
#[tokio::test]
async fn a_snapshot_requires_the_curves_its_configured_curves_are_built_from() {
    let dir = tempfile::tempdir().unwrap();
    let (storage, _) = storage(&dir).await;
    let seed = seed();
    let stored = |id: &str| -> SnapshotCurveRecipe {
        let curve = seed["curves"]
            .as_array()
            .unwrap()
            .iter()
            .find(|curve| curve["curve_id"] == id)
            .unwrap();
        serde_json::from_value(curve.clone()).unwrap()
    };
    // A collateral discount curve no configuration names, and a second SOFR revision
    // projected from it.
    let mut collateral = stored("D.OIS");
    collateral.curve_id = CurveId::new("D.CSA").unwrap();
    collateral.recipe["key"]["id"] = "D.CSA".into();
    storage.curves.save_recipe(&collateral).await.unwrap();
    let mut sofr = stored("P.SOFR");
    sofr.version = Version::new(2).unwrap();
    sofr.recipe["key"]["version"] = "2".into();
    sofr.recipe["representation"] = "DiscountFactors".into();
    sofr.recipe["interpolation"] = "LogLinear".into();
    sofr.recipe["dependencies"] = json!([collateral.recipe["key"]]);
    sofr.recipe["source"] = json!({"OvernightProjection": {"discount": collateral.recipe["key"], "index_id": "USD.SOFR"}});
    storage.curves.save_recipe(&sofr).await.unwrap();
    // A later revision of the collateral curve, which the SOFR revision does not name.
    let mut remarked = collateral.clone();
    remarked.version = Version::new(2).unwrap();
    remarked.recipe["key"]["version"] = "2".into();
    remarked.recorded_at = at("2026-10-07T12:30:00Z");
    storage.curves.save_recipe(&remarked).await.unwrap();

    let ids = |curves: &[CurveId]| -> Vec<String> {
        let mut ids: Vec<_> = curves.iter().map(|id| id.as_str().to_owned()).collect();
        ids.sort();
        ids
    };
    let held = |assembly: &SnapshotAssembly| {
        let mut content = fixture::content();
        content.curves.clear();
        content.as_of = assembly.as_of;
        content.known_at = assembly.known_at;
        content.required_curves =
            convex_engine::curve_resolution::snapshot_required_curves(assembly);
        content.curve_recipes = assembly.curve_recipes.clone();
        let versions: Vec<_> = content
            .curve_recipes
            .iter()
            .map(|r| (r.curve_id.as_str().to_owned(), r.version.get()))
            .collect();
        convex_ports::snapshot::MarketSnapshot::new(content).unwrap();
        versions
    };
    let mut replay = selection();
    replay.mode = RuntimeMode::Replay;
    let mut replay_capabilities = capabilities("showcase-feed");
    replay_capabilities.providers[0]
        .capabilities
        .push(ProviderCapability::Replay);
    let pinned = compile_with(&storage, &replay, &replay_capabilities)
        .await
        .unwrap();
    assert_eq!(ids(&pinned.assembly.required_curves), ["D.OIS", "P.SOFR"]);
    assert_eq!(
        held(&pinned.assembly),
        [
            ("D.OIS".into(), 1),
            ("P.SOFR".into(), 2),
            ("D.CSA".into(), 1)
        ]
    );
    // Live reads at each snapshot from its configured curves, and finds the collateral
    // curve at the revision the SOFR curve names, not its latest.
    let live = compile(&storage, &selection(), "showcase-feed")
        .await
        .unwrap();
    assert_eq!(ids(&live.assembly.required_curves), ["D.OIS", "P.SOFR"]);
    let mut read = live.assembly.clone();
    read.curve_recipes = convex_engine::curve_resolution::live_curve_records(
        storage.curves.as_ref(),
        &read.required_curves,
        read.known_at,
    )
    .await
    .unwrap();
    assert_eq!(
        held(&read),
        [
            ("D.OIS".into(), 1),
            ("P.SOFR".into(), 2),
            ("D.CSA".into(), 1)
        ]
    );
}
