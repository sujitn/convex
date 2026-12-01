//! Actual native compiled WASM export; wasm32/browser qualification is separate.
#[path = "../../../tests/fixtures/library/frn_rate_risk_contract.rs"]
mod contract;
#[test]
fn wasm_frn_rate_risk_preserves_native_values_and_errors() {
    for case in contract::cases() {
        contract::check(&case, &convex_wasm::library(&contract::request(&case)));
    }
}
