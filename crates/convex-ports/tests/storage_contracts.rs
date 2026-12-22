use convex_ports::error::TraitError;
use convex_ports::storage::{BondPricingConfig, Page, Pagination};

#[test]
fn pagination_is_bounded_and_does_not_overflow() {
    assert!(Pagination::new(usize::MAX, 0).validate().is_ok());
    assert!(Pagination::new(0, 1000).validate().is_ok());
    assert!(matches!(
        Pagination::new(0, 1001).validate(),
        Err(TraitError::InvalidInput(_))
    ));
    let page = Page {
        items: vec![1, 2],
        total: 5,
        offset: usize::MAX,
        limit: 2,
    };
    assert!(!page.has_more());
    assert!(Page::<()> {
        items: vec![],
        total: 5,
        offset: 0,
        limit: 0
    }
    .has_more());
}

#[test]
fn configuration_unknown_fields_fail_at_each_nested_boundary() {
    let fixture: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/pricing_config.json")).unwrap();
    for pointer in [
        "",
        "/applies_to",
        "/pricing_spec/MarketQuote",
        "/bid_ask_spread",
        "/analytics_curves",
    ] {
        let mut value = fixture.clone();
        value
            .pointer_mut(pointer)
            .unwrap()
            .as_object_mut()
            .unwrap()
            .insert("unknown_config_setting".into(), serde_json::json!(true));
        assert!(
            serde_json::from_value::<BondPricingConfig>(value).is_err(),
            "unknown setting accepted in {pointer}"
        );
    }
}

#[test]
fn an_option_model_is_an_explicit_bounded_assumption_omitted_when_absent() {
    let fixture: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/pricing_config.json")).unwrap();
    let mut config: BondPricingConfig = serde_json::from_value(fixture).unwrap();
    assert!(serde_json::to_value(&config)
        .unwrap()
        .get("option_model")
        .is_none());
    convex_ports::storage::validate_pricing_config(&config).unwrap();
    let assumption = convex_ports::storage::OptionModelAssumption {
        mean_reversion: 0.03,
        volatility: 0.01,
        reason: "explicit desk assumption".into(),
    };
    config.option_model = Some(assumption.clone());
    convex_ports::storage::validate_pricing_config(&config).unwrap();
    let changes: [fn(&mut convex_ports::storage::OptionModelAssumption); 5] = [
        |m| m.mean_reversion = -0.01,
        |m| m.mean_reversion = 10.5,
        |m| m.volatility = f64::NAN,
        |m| m.volatility = 1.5,
        |m| m.reason = " ".into(),
    ];
    for change in changes {
        let mut model = assumption.clone();
        change(&mut model);
        config.option_model = Some(model);
        assert!(matches!(
            convex_ports::storage::validate_pricing_config(&config),
            Err(TraitError::InvalidInput(_))
        ));
    }
}

/// A configuration naming a dated swap and a cross-currency basis beside it.
fn config_with_basis() -> BondPricingConfig {
    let mut config: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/pricing_config.json")).unwrap();
    let agreement = serde_json::json!({"id": "usd-csa", "version": 1});
    config["analytics_curves"] = serde_json::json!({
        "discount_curve": "D.OIS", "government_curve": null,
        "swap_curve": "P.SOFR", "frn_reference_curve": "P.SOFR"
    });
    config["dated_swap"] =
        serde_json::json!({"convention_id": "usd-sofr-ois", "collateral_agreement": agreement});
    config["cross_currency_basis"] = serde_json::json!({
        "convention_id": "eurusd-xccy", "collateral_agreement": agreement,
        "bond_discount_curve": "D.OIS", "funding_discount_curve": "D.EURUSD",
        "funding_projection_curve": "P.ESTR"
    });
    serde_json::from_value(config).unwrap()
}

/// A basis is added to a spread over the dated swap, so it is refused without one; each of
/// its curves is one the configuration names, listed once.
#[test]
fn a_cross_currency_basis_needs_a_dated_swap_and_names_curves_of_its_own() {
    let config = config_with_basis();
    convex_ports::storage::validate_pricing_config(&config).unwrap();
    let curve_ids: Vec<_> = config.curve_ids().iter().map(|id| id.as_str()).collect();
    assert_eq!(curve_ids, ["D.OIS", "P.SOFR", "D.EURUSD", "P.ESTR"]);
    let wire = serde_json::to_value(&config).unwrap();
    assert_eq!(
        serde_json::from_value::<BondPricingConfig>(wire).unwrap(),
        config
    );

    let refusal =
        |config: &BondPricingConfig| match convex_ports::storage::validate_pricing_config(config) {
            Err(TraitError::InvalidInput(reason)) => reason,
            other => panic!("{other:?}"),
        };
    let mut alone = config.clone();
    alone.dated_swap = None;
    assert_eq!(
        refusal(&alone),
        "a cross-currency basis is added to a spread over the configuration's dated swap"
    );
    let mut unnamed = config.clone();
    let basis = unnamed.cross_currency_basis.as_mut().unwrap();
    basis.funding_discount_curve = "".into();
    assert_eq!(refusal(&unnamed), "invalid storage identity");

    let mut without = config;
    without.cross_currency_basis = None;
    assert!(serde_json::to_value(&without)
        .unwrap()
        .get("cross_currency_basis")
        .is_none());
}

/// The published schema admits exactly the basis's settings, under the pricing
/// configuration.
#[test]
fn the_configuration_schema_holds_the_cross_currency_basis() {
    let schema = convex_ports::configuration_schema::configuration_schema();
    let definition = |name: &str| schema["$defs"][name]["properties"].as_object().unwrap();
    assert!(definition("pricing").contains_key("cross_currency_basis"));
    let wire = serde_json::to_value(config_with_basis().cross_currency_basis).unwrap();
    let written: Vec<_> = wire.as_object().unwrap().keys().collect();
    let admitted: Vec<_> = definition("cross_currency_basis").keys().collect();
    assert_eq!(admitted, written);
}
