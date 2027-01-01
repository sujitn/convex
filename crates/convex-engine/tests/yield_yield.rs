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
use configuration::{failures, measure, quality_of, runtime::*};
use convex_core::{contracts::*, Date};
use convex_engine::{
    snapshot::{CROSS_CURRENCY_BASIS_MEASURES, RUNTIME_MEASURES, YIELD_YIELD_MEASURES},
    RuntimeInput,
};
use convex_ports::{
    fixing::{FixingRepository, PublishedFixing},
    reference_repository::ReferenceCommand,
    snapshot::{SnapshotCurveRecipe, SnapshotRepository},
    storage::BondPricingConfig,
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

/// Without Wednesday's fixing, once Thursday's is due, only the two measures read from the
/// swap fail, saying why, and the bond's quality is not judged on the swap's fixings.
#[tokio::test]
async fn a_missing_swap_fixing_fails_only_the_swaps_measures() {
    let wednesday = Date::parse("2026-09-30").unwrap();
    let mut fixings = published();
    fixings.retain(|f| f.key.observation_date.date() != wednesday);
    let result = run(&bullet_setup(fixings).await).await;
    assert_eq!(
        result.status(),
        ResultStatus::Partial,
        "{:?}",
        result.errors()
    );
    let failed = failures(&result);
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
    let failed = failures(&result);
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

/// Thursday's fixing falls due on Friday at 13:00. Before then, and while it is late, the swap
/// curve, starting Friday, cannot forecast a rate from Thursday: Wednesday's fixing stands in
/// for it, and the hour moves nothing. The spread and the swap's rate are then no better than
/// indicative, and the bond's other measures keep their own quality.
#[tokio::test]
async fn a_carried_swap_fixing_makes_the_swaps_measures_indicative() {
    let recorded = fixture::time("2026-10-02T12:30:00Z");
    let thursday = Date::parse("2026-10-01").unwrap();
    let mut late = published();
    late.retain(|f| f.key.observation_date.date() != thursday);
    let mut values = Vec::new();
    for (cutoff, fixings) in [
        ("2026-10-02T12:59:59Z", published()),
        ("2026-10-02T13:00:00Z", late.clone()),
        ("2026-10-02T13:20:00Z", late),
    ] {
        let cutoff = fixture::time(cutoff);
        let mut setup = bullet_setup(fixings).await;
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
        values.push(YIELD_YIELD_MEASURES.map(|name| measure(&result, name)));
    }
    assert!(values.iter().all(|value| value == &values[0]), "{values:?}");
}

/// Store on `setup` the records of a basis swap from USD into EUR beside its dated swap, and
/// name it in configuration version 3, which the plan then pins and this returns. Its
/// convention pays version `sofr_version` of the dated swap's index, of which there are two.
/// It reads `D.EURUSD` and `P.ESTR`, which are not stored.
async fn configure_basis(setup: &mut Setup, sofr_version: u64) -> BondPricingConfig {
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
    setup
        .storage
        .bonds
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
    config
}

/// The snapshot a runtime values holds the configured basis on the dated swap's index,
/// which moves no measure that is not read from it. When the convention in force then pays
/// another version of that index, the basis is left out and the dated swap kept.
#[tokio::test]
async fn a_snapshot_holds_the_configured_cross_currency_basis_beside_the_dated_swap() {
    let without = run(&bullet_setup(published()).await).await;
    for (sofr_version, is_held) in [(1, true), (2, false)] {
        let mut setup = bullet_setup(published()).await;
        configure_basis(&mut setup, sofr_version).await;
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

/// The two funding curves of [`configure_basis`], flat at 2% and 2.2%.
fn funding_curves() -> [SnapshotCurveRecipe; 2] {
    let flat = |curve_id: &str, role: Value, rate: f64| {
        let mut recipe = recipes::recipe();
        recipe["key"]["id"] = curve_id.into();
        recipe["currency"] = "EUR".into();
        recipe["role"] = role;
        fixture::set_flat_rate(&mut recipe, rate);
        recipes::record(recipe)
    };
    let discount = json!({"kind": "Discount", "collateral_currency": "USD"});
    let projection = json!({"kind": "Projection", "index_id": "EUR-ESTR"});
    [
        flat("D.EURUSD", discount, 0.022),
        flat("P.ESTR", projection, 0.02),
    ]
}

/// A runtime asked for the cross-currency measures publishes them beside the others, on the
/// two fixings of each index that its basis swap observes. With none of the funding index
/// published, only those two measures fail.
#[tokio::test]
async fn a_runtime_publishes_the_cross_currency_spread_beside_the_yield_yield_one() {
    let without = run(&bullet_setup(published()).await).await;
    for is_estr_published in [true, false] {
        let mut setup = bullet_setup(published()).await;
        configure_basis(&mut setup, 1).await;
        if is_estr_published {
            let estr: Vec<PublishedFixing> = published()
                .into_iter()
                .map(|mut fixing| {
                    fixing.key.index_id = IndexId::new("EUR-ESTR").unwrap();
                    fixing
                })
                .collect();
            setup.fixings.publish(&estr).await.unwrap();
        }
        let plan = &mut setup.plan;
        plan.assembly.curve_recipes.extend(funding_curves());
        plan.assembly
            .required_curves
            .extend(["D.EURUSD", "P.ESTR"].map(|id| CurveId::new(id).unwrap()));
        plan.measures
            .extend(CROSS_CURRENCY_BASIS_MEASURES.map(|m| MeasureId::new(m).unwrap()));
        let result = run(&setup).await;
        for (measure, value) in without.results() {
            assert_eq!(value, &result.results()[measure], "{measure:?}");
        }
        if is_estr_published {
            assert_eq!(
                result.status(),
                ResultStatus::Complete,
                "{:?}",
                result.errors()
            );
            let sum = measure(&result, "asw_yield_yield_mid")
                + measure(&result, "xccy_funding_leg_basis_mid");
            assert!((measure(&result, "xccy_asw_yield_yield_mid") - sum).abs() < 2e-4);
        } else {
            let failed = failures(&result);
            let code = ErrorCode::MissingMarketData;
            assert_eq!(failed, CROSS_CURRENCY_BASIS_MEASURES.map(|m| (m, code)));
        }
    }
}

/// A running engine prices both swaps of a request on the curves stored now. Each projection
/// curve is a view of another stored curve, and a new revision of that one, under the native
/// version the view names, gives the rates a new engine gives.
#[tokio::test]
async fn a_revised_curve_that_a_projection_is_built_on_reprices_a_requests_swaps() {
    use convex_engine::pricing_router::{CrossCurrencyBasisInput, DatedSwapInput};
    use convex_engine::{PricingEngine, PricingEngineBuilder};
    let mut setup = bullet_setup(published()).await;
    let config = configure_basis(&mut setup, 1).await;
    let [funding_discount, estr] = funding_curves();
    let [discount, sofr] = &setup.plan.assembly.curve_recipes[..2] else {
        panic!("the discount and the SOFR projection")
    };
    let [sofr, sofr_base] = fixture::built_on(sofr.clone(), "SOFR-BASE");
    let [estr, estr_base] = fixture::built_on(estr, "ESTR-BASE");
    for record in [
        discount,
        &funding_discount,
        &sofr,
        &sofr_base,
        &estr,
        &estr_base,
    ] {
        setup.storage.curves.save_recipe(record).await.unwrap();
    }
    configuration::activate_pricing(&setup, &config).await;
    let new_engine = || {
        let builder = PricingEngineBuilder::new().with_storage(setup.storage.clone());
        builder.build().unwrap()
    };
    let bond = fixture::bond();
    let settlement = Date::parse("2026-10-06").unwrap();
    let known_at = fixture::time("2026-10-02T15:00:00Z");
    let configuration_id = SourceId::new(&config.config_id).unwrap();
    // The dated swap's par rate and the basis.
    let swap_rates = async |engine: &PricingEngine| {
        let context = engine.request_context(
            Some(&configuration_id),
            convex_engine::RequestCutoff::stored_at(known_at),
        );
        let mut context = context.await.unwrap();
        let curves = context.curves_for(&bond).await.unwrap();
        let swap = engine.dated_swap(&mut context, &curves, &bond, settlement);
        let Some(DatedSwapInput::Priced { rate, .. }) = swap.await else {
            panic!("the dated swap is priced")
        };
        let basis = engine.cross_currency_basis(&mut context, &bond, settlement);
        let Some(CrossCurrencyBasisInput::Priced {
            funding_leg_basis, ..
        }) = basis.await
        else {
            panic!("the basis swap is priced")
        };
        [rate.par_rate(), funding_leg_basis]
    };
    let running = new_engine();
    let mut before = swap_rates(&running).await;
    for (moved, mut base) in [sofr_base, estr_base].into_iter().enumerate() {
        base.version = fixture::version(8);
        fixture::set_flat_rate(&mut base.recipe, 0.05);
        setup.storage.curves.save_recipe(&base).await.unwrap();
        let after = swap_rates(&running).await;
        assert_ne!(after[moved], before[moved]);
        assert_eq!(after, swap_rates(&new_engine()).await);
        before = after;
    }
}

/// At request time a funding curve that is not stored, or is stale, refuses the basis swap
/// and nothing else: the dated swap is priced on the curves the bond reads. With both
/// curves stored the basis swap is priced.
#[tokio::test]
async fn a_request_without_a_funding_curve_refuses_only_the_basis_swap() {
    use convex_engine::pricing_router::{CrossCurrencyBasisInput, DatedSwapInput};
    use convex_ports::level_pricing::PricingMethod;
    let mut setup = bullet_setup(published()).await;
    let config = configure_basis(&mut setup, 1).await;
    for recipe in &setup.plan.assembly.curve_recipes {
        setup.storage.curves.save_recipe(recipe).await.unwrap();
    }
    let engine = make_engine(
        &setup,
        archive(&setup),
        setup.plan.clone(),
        setup.store.clone(),
        RuntimeInput::Captured,
    );
    engine.start().await.unwrap();
    let known_at = engine.runtime_results()[0].result.provenance().known_at;
    configuration::activate_pricing(&setup, &config).await;
    let bond = fixture::bond();
    // Two business days on, neither index has observed a rate that is due.
    let settlement = Date::parse("2026-10-06").unwrap();
    let priced = || async {
        let mut context = engine
            .request_context(None, convex_engine::RequestCutoff::stored_at(known_at))
            .await
            .unwrap();
        let curves = context.curves_for(&bond).await.unwrap();
        let swap = engine
            .dated_swap(&mut context, &curves, &bond, settlement)
            .await
            .unwrap();
        assert!(matches!(swap, DatedSwapInput::Priced { .. }), "{swap:?}");
        engine
            .cross_currency_basis(&mut context, &bond, settlement)
            .await
            .unwrap()
    };
    let refused = |basis: CrossCurrencyBasisInput| match basis {
        CrossCurrencyBasisInput::Refused { code, message } => {
            assert!(message.contains("D.EURUSD"), "{message}");
            code
        }
        priced => panic!("{priced:?}"),
    };
    assert_eq!(refused(priced().await), ErrorCode::MissingMarketData);

    let [mut discount, projection] = funding_curves();
    setup.storage.curves.save_recipe(&projection).await.unwrap();
    let mut stale = discount.clone();
    stale.source_time = fixture::time("2026-10-02T14:00:00Z");
    stale.recorded_at = stale.source_time;
    setup.storage.curves.save_recipe(&stale).await.unwrap();
    assert_eq!(refused(priced().await), ErrorCode::StaleInput);

    discount.version = fixture::version(8);
    setup.storage.curves.save_recipe(&discount).await.unwrap();
    // A context shared by several levels lists each level's own curves.
    let mut context = engine
        .request_context(None, convex_engine::RequestCutoff::stored_at(known_at))
        .await
        .unwrap();
    context.curves_for(&bond).await.unwrap();
    let basis = engine
        .cross_currency_basis(&mut context, &bond, settlement)
        .await;
    assert!(matches!(
        basis,
        Some(CrossCurrencyBasisInput::Priced { .. })
    ));
    let listed = |method: PricingMethod| -> Vec<String> {
        let pins = context.level_pins(&method);
        pins.iter()
            .map(|(curve_id, _)| (*curve_id).into())
            .collect()
    };
    let bond_curves = listed(PricingMethod::ZSpread {});
    assert_eq!(bond_curves.len(), 2, "{bond_curves:?}");
    assert_eq!(listed(PricingMethod::AssetSwapYieldYield {}), bond_curves);
    let mut basis_curves = bond_curves;
    basis_curves.extend(["D.EURUSD", "P.ESTR"].map(String::from));
    assert_eq!(
        listed(PricingMethod::CrossCurrencyAssetSwapYieldYield {}),
        basis_curves
    );
    assert!(listed(PricingMethod::Yield {}).is_empty());
    match priced().await {
        CrossCurrencyBasisInput::Priced {
            funding_leg_basis,
            is_fixing_carried,
        } => {
            // EUR cash is discounted 20 bp over the €STR its leg pays.
            assert!(
                (0.0010..0.0030).contains(&funding_leg_basis),
                "{funding_leg_basis}"
            );
            assert!(!is_fixing_carried);
        }
        refused => panic!("{refused:?}"),
    }
    engine.shutdown().await.unwrap();
}
