//! A USD bond funded into EUR, on the curves of `rates_fixtures.rs`'s EURUSD group. An
//! including test names that file `rates` and `configuration_setup.rs` `configuration`.
use convex_core::contracts::*;
use convex_ports::reference_master::*;
use convex_ports::reference_repository::ReferenceCommand;
use convex_ports::snapshot::SharedCalibration;
use serde_json::json;

use super::configuration::runtime::{fixture, Setup};
use super::rates::Rates;

/// Name the SOFR OIS and the EURUSD basis swap of `with_eurusd` in `configuration`, on the
/// curves of `eurusd_group`: a USD bond's, funded into EUR under USD collateral.
pub fn fund_into_eur(configuration: &mut convex_ports::storage::BondPricingConfig) {
    let collateral = json!({"id": "CSA", "version": 1});
    configuration.analytics_curves.discount_curve = "D.OIS".into();
    configuration.analytics_curves.swap_curve = Some("P.SOFR".into());
    configuration.dated_swap = serde_json::from_value(json!({
        "convention_id": "USD-SOFR-OIS", "collateral_agreement": collateral,
    }))
    .unwrap();
    configuration.cross_currency_basis = serde_json::from_value(json!({
        "convention_id": "EURUSD-XCCY", "collateral_agreement": collateral,
        "bond_discount_curve": "D.OIS", "funding_discount_curve": "D.EURUSD",
        "funding_projection_curve": "P.ESTR",
    }))
    .unwrap();
}

/// Value `setup`'s bond on `capture`, funded into EUR ([`fund_into_eur`]) and settling on the
/// date its curves start, Friday 2 October 2026, with `rates`' reference records stored.
pub async fn fund_bond_into_eur(setup: &mut Setup, rates: &Rates, capture: SharedCalibration) {
    let command = ReferenceCommand {
        idempotency_key: RequestId::new("calibrated-basis-records").unwrap(),
        changes: vec![],
        master_changes: rates
            .references
            .values()
            .map(|definition| MasterChange {
                expected_version: None,
                definition: definition.clone(),
            })
            .collect(),
    };
    setup
        .storage
        .bonds
        .commit(&command, fixture::time("2025-06-01T00:00:00Z"))
        .await
        .unwrap();
    let mut config = fixture::config();
    config.version = 2;
    fund_into_eur(&mut config);
    setup.storage.configs.save(&config).await.unwrap();
    let plan = &mut setup.plan;
    plan.settlement_date = BusinessDate::parse("2026-10-02").unwrap();
    plan.assembly.configuration.version = fixture::version(2);
    plan.assembly.curves.clear();
    plan.assembly.required_curves = capture
        .curves
        .iter()
        .map(|pin| pin.curve_id.clone())
        .collect();
    plan.assembly.calibrations = vec![capture];
}
