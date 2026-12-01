#[path = "../../../tests/fixtures/library/frn_rate_risk_contract.rs"]
mod contract;

#[test]
fn a_notes_price_margin_risk_and_rate_risk_match_independent_references() {
    assert_eq!(contract::run()["cases"].as_array().unwrap().len(), 14);
}
