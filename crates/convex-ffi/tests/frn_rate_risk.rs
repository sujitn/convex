#[path = "../../../tests/fixtures/library/frn_rate_risk_contract.rs"]
mod contract;
#[test]
fn c_abi_frn_rate_risk_matches_native_and_independent_references() {
    for case in contract::cases() {
        let request = std::ffi::CString::new(contract::request(&case)).unwrap();
        let pointer = unsafe { convex_ffi::convex_library(request.as_ptr()) };
        assert!(!pointer.is_null());
        let text = unsafe { std::ffi::CStr::from_ptr(pointer) }
            .to_str()
            .unwrap()
            .to_owned();
        contract::check(&case, &text);
        unsafe { convex_ffi::convex_string_free(pointer) };
    }
}
