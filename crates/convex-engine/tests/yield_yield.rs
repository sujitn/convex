//! A plain bullet's yield-yield asset swap spread through the runtime: the configuration's
//! dated swap, a SOFR OIS on stored records, priced from settlement to the bond's maturity
//! on the stored discount and projection recipes and on the index's published fixings.
#[path = "support/calendars.rs"]
mod calendars;
#[path = "support/configuration_setup.rs"]
mod configuration;
#[path = "support/products.rs"]
mod products;
#[path = "support/curve_replay.rs"]
mod recipes;
use configuration::{measure, runtime::*};
use convex_core::{contracts::*, Date};
use convex_engine::{
    snapshot::{RUNTIME_MEASURES, YIELD_YIELD_MEASURES},
    RuntimeInput,
};
use convex_ports::{
    fixing::{FixingRepository, PublishedFixing},
    reference_repository::ReferenceCommand,
    snapshot::SnapshotRepository,
};
use products::published;
use serde_json::{json, Value};

/// The fixed bullet BOND-001 under configuration version 2, which names the SOFR
/// projection as its swap curve and an annual SOFR OIS on the bond's calendar as its dated
/// swap. The plan settles on its cutoff's date, Friday 2 October, so the swap's first
/// observations, two business days back, are due; it requests every router measure and
/// the two yield-yield ones, over stored recipes, with `fixings` published.
async fn bullet_setup(fixings: Vec<PublishedFixing>) -> Setup {
    let mut setup = setup().await;
    let bond = fixture::bond();
    let calendar = &bond.contractual_terms.as_ref().unwrap().calendar_id;
    let leg = |rate: Value| {
        json!({"rate": rate, "frequency": "Annual", "day_count": "Act360",
            "business_day_convention": "ModifiedFollowing", "calendar": calendar,
            "payment_lag_business_days": 2, "end_of_month": false, "stub": "none"})
    };
    let ois = serde_json::from_value(json!({"expected_version": null, "definition": {
    "kind": "convention", "definition": {
        "convention_id": "usd-sofr-ois",
        "settings": {"rates": {"spot_lag_business_days": 2, "legs": [
            leg(json!({"kind": "fixed"})),
            leg(json!({"kind": "floating", "rate_index": {"id": "usd-sofr", "version": 1}})),
        ]}},
        "effective": {"from": "2025-01-01T00:00:00Z", "until": null},
        "provenance": {"source": "fictional-fixture", "evidence_reference": "dated-swap"},
    }}}))
    .unwrap();
    setup
        .storage
        .bonds
        .commit(
            &ReferenceCommand {
                idempotency_key: RequestId::new("dated-swap-records").unwrap(),
                changes: vec![],
                master_changes: vec![products::index(&bond), ois],
            },
            fixture::time("2025-06-01T00:00:00Z"),
        )
        .await
        .unwrap();
    setup.fixings.publish(&fixings).await.unwrap();
    let mut config = fixture::config();
    config.version = 2;
    config.analytics_curves.swap_curve =
        Some(convex_core::ids::CurveId::new("USD-SOFR-PROJECTION"));
    config.dated_swap = serde_json::from_value(json!({
        "convention_id": "usd-sofr-ois",
        "collateral_agreement": {"id": "usd-csa", "version": 1},
    }))
    .unwrap();
    setup.storage.configs.save(&config).await.unwrap();
    let plan = &mut setup.plan;
    plan.settlement_date = BusinessDate::parse("2026-10-02").unwrap();
    plan.assembly.configuration.version = fixture::version(2);
    plan.assembly.curves.clear();
    plan.assembly.curve_recipes = vec![
        recipes::record(recipes::recipe()),
        recipes::record(products::projection(recipes::recipe())),
    ];
    plan.assembly
        .required_curves
        .push(CurveId::new("USD-SOFR-PROJECTION").unwrap());
    plan.measures = RUNTIME_MEASURES
        .iter()
        .chain(YIELD_YIELD_MEASURES.iter())
        .map(|m| MeasureId::new(*m).unwrap())
        .collect();
    setup
}

async fn run(setup: &Setup) -> ResultEnvelope {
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
    assert_eq!(published.len(), 1);
    published[0].result.clone()
}

fn quality_of(result: &ResultEnvelope, name: &str) -> DataQuality {
    result.results()[&MeasureId::new(name).unwrap()].quality
}

/// The swap reads Wednesday's and Thursday's fixings, due by the cutoff, and forecasts
/// Friday's on the projection curve. The spread and the swap's rate are published beside
/// the bond's other measures, and the result names the swap's convention and index.
#[tokio::test]
async fn a_bullet_publishes_its_yield_yield_spread_against_the_dated_swap() {
    let result = run(&bullet_setup(published()).await).await;
    assert_eq!(
        result.status(),
        ResultStatus::Complete,
        "{:?}",
        result.errors()
    );
    let spread = measure(&result, "asw_yield_yield_mid");
    let swap_rate = measure(&result, "dated_swap_rate_mid");
    let ytm = measure(&result, "ytm_mid");
    assert!(swap_rate > 0.0 && swap_rate < 0.1, "{swap_rate}");
    assert!(
        (spread - (ytm - swap_rate) * 10_000.0).abs() < 25.0,
        "{spread}"
    );
    for name in YIELD_YIELD_MEASURES {
        assert_eq!(
            quality_of(&result, name),
            quality_of(&result, "ytm_mid"),
            "{name}"
        );
    }
    let read: Vec<_> = result
        .provenance()
        .input_versions
        .iter()
        .map(|input| (input.kind.as_str(), input.id.as_str()))
        .collect();
    assert!(read.contains(&("convention", "usd-sofr-ois")), "{read:?}");
    assert!(read.contains(&("rate_index", "usd-sofr")), "{read:?}");
}

/// Without Thursday's fixing, due by the cutoff, only the two measures read from the swap
/// fail, saying why, and the bond's quality is not judged on the swap's fixings.
#[tokio::test]
async fn a_missing_swap_fixing_fails_only_the_swaps_measures() {
    let thursday = Date::parse("2026-10-01").unwrap();
    let mut fixings = published();
    fixings.retain(|f| f.key.observation_date.date() != thursday);
    let result = run(&bullet_setup(fixings).await).await;
    assert_eq!(
        result.status(),
        ResultStatus::Partial,
        "{:?}",
        result.errors()
    );
    let failed: Vec<_> = result
        .errors()
        .iter()
        .map(|error| (error.field().unwrap(), error.code()))
        .collect();
    assert_eq!(
        failed,
        [
            ("asw_yield_yield_mid", ErrorCode::MissingMarketData),
            ("dated_swap_rate_mid", ErrorCode::MissingMarketData),
        ]
    );
    assert!(result
        .results()
        .contains_key(&MeasureId::new("ytm_mid").unwrap()));
    assert_ne!(result.quality(), DataQuality::Invalid);
}

/// Thursday's fixing held but not entitled refuses the swap: its fixings are not judged, so
/// no quality would mark it. Only the two measures read from the swap fail, and the bond's
/// own measures stand.
#[tokio::test]
async fn an_unentitled_swap_fixing_fails_only_the_swaps_measures() {
    let thursday = Date::parse("2026-10-01").unwrap();
    let mut fixings = published();
    for fixing in &mut fixings {
        if fixing.key.observation_date.date() == thursday {
            fixing.entitled = false;
        }
    }
    let result = run(&bullet_setup(fixings).await).await;
    let failed: Vec<_> = result
        .errors()
        .iter()
        .map(|error| (error.field().unwrap(), error.code()))
        .collect();
    assert_eq!(
        failed,
        [
            ("asw_yield_yield_mid", ErrorCode::EntitlementDenied),
            ("dated_swap_rate_mid", ErrorCode::EntitlementDenied),
        ]
    );
    assert!(result
        .results()
        .contains_key(&MeasureId::new("ytm_mid").unwrap()));
}

/// At 12:59:59 on Friday Thursday's fixing is not yet published, and the swap curve,
/// starting Friday, cannot forecast a rate from Thursday: Wednesday's fixing, the latest
/// due, stands in for it. The spread and the swap's rate are then no better than
/// indicative, and the bond's other measures keep their own quality.
#[tokio::test]
async fn a_carried_swap_fixing_makes_the_swaps_measures_indicative() {
    let mut setup = bullet_setup(published()).await;
    let cutoff = fixture::time("2026-10-02T12:59:59Z");
    let recorded = fixture::time("2026-10-02T11:59:59Z");
    let plan = &mut setup.plan;
    (plan.assembly.as_of, plan.assembly.known_at) = (cutoff, cutoff);
    for record in &mut plan.assembly.curve_recipes {
        recipes::start_on(record, "2026-10-02", recorded);
    }
    let ms = cutoff.datetime().timestamp_millis() - 1_000;
    plan.seed_events = vec![fixture::event(1, ms, ms, "99.5")];
    let result = run(&setup).await;
    assert_eq!(
        result.status(),
        ResultStatus::Complete,
        "{:?}",
        result.errors()
    );
    for name in YIELD_YIELD_MEASURES {
        assert_eq!(quality_of(&result, name), DataQuality::Indicative, "{name}");
    }
    assert_eq!(quality_of(&result, "ytm_mid"), result.quality());
    assert_ne!(result.quality(), DataQuality::Indicative);
}

/// The snapshot a runtime values holds the configured basis on the dated swap's index,
/// which moves no measure. When the convention in force then pays another version of that
/// index, the basis is left out and the dated swap kept.
#[tokio::test]
async fn a_snapshot_holds_the_configured_cross_currency_basis_beside_the_dated_swap() {
    let without = run(&bullet_setup(published()).await).await;
    for (sofr_version, is_held) in [(1, true), (2, false)] {
        let mut setup = bullet_setup(published()).await;
        let bonds = &setup.storage.bonds;
        let bond = fixture::bond();
        let sofr = products::index(&bond);
        let mut estr = serde_json::to_value(&sofr).unwrap();
        let index = &mut estr["definition"]["definition"];
        index["rate_index_id"] = "eur-estr".into();
        index["index_id"] = "EUR-ESTR".into();
        index["currency"] = "EUR".into();
        let mut revised = serde_json::to_value(&sofr).unwrap();
        revised["expected_version"] = 1.into();
        let leg = |rate_index_id: &str, version: u64| {
            json!({"rate": {"kind": "floating",
                    "rate_index": {"id": rate_index_id, "version": version}},
                "frequency": "Quarterly", "day_count": "Act360",
                "business_day_convention": "ModifiedFollowing",
                "calendar": bond.contractual_terms.as_ref().unwrap().calendar_id,
                "payment_lag_business_days": 2, "end_of_month": false, "stub": "none"})
        };
        let command: ReferenceCommand = serde_json::from_value(json!({
            "idempotency_key": "basis-records", "changes": [],
            "master_changes": [estr, revised, {"expected_version": null, "definition": {
                "kind": "convention", "definition": {
                    "convention_id": "eurusd-xccy",
                    "settings": {"rates": {"spot_lag_business_days": 2,
                        "legs": [leg("eur-estr", 1), leg("usd-sofr", sofr_version)]}},
                    "effective": {"from": "2025-01-01T00:00:00Z", "until": null},
                    "provenance": {"source": "fictional-fixture",
                        "evidence_reference": "cross-currency-basis"},
                }}}],
        }))
        .unwrap();
        bonds
            .commit(&command, fixture::time("2025-07-01T00:00:00Z"))
            .await
            .unwrap();
        let configs = &setup.storage.configs;
        let id = setup.plan.assembly.configuration.id.as_str();
        let mut config = configs.get(id).await.unwrap().unwrap();
        config.version = 3;
        config.cross_currency_basis = serde_json::from_value(json!({
            "convention_id": "eurusd-xccy",
            "collateral_agreement": {"id": "eurusd-csa", "version": 1},
            "bond_discount_curve": config.analytics_curves.discount_curve,
            "funding_discount_curve": "D.EURUSD",
            "funding_projection_curve": "P.ESTR",
        }))
        .unwrap();
        configs.save(&config).await.unwrap();
        setup.plan.assembly.configuration.version = fixture::version(3);

        let result = run(&setup).await;
        assert_eq!(result.status(), ResultStatus::Complete);
        assert_eq!(result.results(), without.results());
        let snapshot_id = &result.provenance().snapshot_id;
        let snapshot = setup.snapshots.get(snapshot_id).await.unwrap().unwrap();
        let content = snapshot.content();
        assert!(content.dated_swap.is_some());
        let currencies = content.cross_currency_basis.as_ref().map(|basis| {
            let terms = basis.terms().unwrap();
            (
                terms.bond_rate_index.currency,
                terms.funding_rate_index.currency,
            )
        });
        let held = is_held.then_some((convex_core::Currency::USD, convex_core::Currency::EUR));
        assert_eq!(currencies, held);
    }
}
