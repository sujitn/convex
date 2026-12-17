//! End-to-end FFI smoke tests.
//!
//! Goes through the same code paths an Excel call would: build a JSON
//! `BondSpec`, call `convex_bond_from_json`, build a JSON `PricingRequest`
//! with a textual mark, call `convex_price`, parse the envelope.

use std::ffi::{CStr, CString};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{json, Value};

/// Per-build unique id. The FFI registry evicts any prior object sharing a
/// name (spreadsheet-cell semantics), so tests that reused a fixed CUSIP would
/// evict each other's handles when run in parallel. A unique id per build
/// keeps every test's handles independent.
static SEQ: AtomicU64 = AtomicU64::new(0);
fn uid(prefix: &str) -> String {
    format!("{prefix}{:07}", SEQ.fetch_add(1, Ordering::SeqCst))
}

unsafe fn rpc(f: unsafe extern "C" fn(*const i8) -> *mut i8, req: &str) -> Value {
    let req_c = CString::new(req).unwrap();
    let resp_ptr = f(req_c.as_ptr());
    assert!(!resp_ptr.is_null(), "FFI returned null pointer");
    let resp = CStr::from_ptr(resp_ptr).to_string_lossy().into_owned();
    convex_ffi::convex_string_free(resp_ptr);
    serde_json::from_str(&resp).unwrap_or_else(|e| panic!("invalid JSON {resp:?}: {e}"))
}

unsafe fn build_handle(spec: Value) -> u64 {
    let s = CString::new(spec.to_string()).unwrap();
    let handle = convex_ffi::convex_bond_from_json(s.as_ptr());
    if handle == convex_ffi::INVALID_HANDLE {
        let err_ptr = convex_ffi::convex_last_error();
        let err = if err_ptr.is_null() {
            "<no error message>".to_string()
        } else {
            CStr::from_ptr(err_ptr).to_string_lossy().into_owned()
        };
        panic!("bond_from_json failed: {err}");
    }
    handle
}

fn fixed_rate_5pct() -> Value {
    json!({
        "type": "fixed_rate",
        "cusip": uid("FX"),
        "coupon_rate": 0.05,
        "frequency": "SemiAnnual",
        "maturity": "2035-01-15",
        "issue": "2025-01-15",
        "day_count": "Thirty360US",
        "currency": "USD",
        "face_value": 100
    })
}

#[test]
fn build_fixed_rate_bond_with_free_form_name() {
    // 8-char id like "FIXED-5Y" routes to BondIdentifier::name (not CUSIP, not ISIN).
    // Regression: the bond's own `identifiers` invariant has to be satisfied
    // even when the user passed a name only — this used to error with
    // "Missing required field: identifiers".
    unsafe {
        let spec = json!({
            "type": "fixed_rate",
            "name": "FIXED-5Y",
            "coupon_rate": 0.045,
            "frequency": "SemiAnnual",
            "maturity": "2030-01-15",
            "issue":    "2025-01-15",
            "day_count": "Thirty360US",
            "currency": "USD",
            "face_value": 100,
        });
        let h = build_handle(spec);
        assert!(h >= 100, "handle = {h}");
    }
}

#[test]
fn build_fixed_rate_bond_returns_handle() {
    unsafe {
        let h = build_handle(fixed_rate_5pct());
        assert!(h >= 100, "handle should be ≥100 (got {h})");
    }
}

#[test]
fn price_with_clean_text_mark() {
    unsafe {
        let bond = build_handle(fixed_rate_5pct());
        let req = json!({
            "bond": bond,
            "settlement": "2025-04-15",
            "mark": "99.5C",
            "quote_frequency": "SemiAnnual"
        });
        let resp = rpc(convex_ffi::convex_price, &req.to_string());
        assert_eq!(resp["ok"], "true", "response: {resp}");
        let r = &resp["result"];
        let clean = r["clean_price"].as_f64().unwrap();
        let dirty = r["dirty_price"].as_f64().unwrap();
        let accrued = r["accrued"].as_f64().unwrap();
        let ytm = r["ytm_decimal"].as_f64().unwrap();
        assert!((clean - 99.5).abs() < 1e-9, "clean = {clean}");
        assert!((dirty - clean - accrued).abs() < 1e-9);
        assert!(ytm > 0.04 && ytm < 0.06, "ytm = {ytm}");
    }
}

#[test]
fn price_with_yield_text_mark_inverts() {
    unsafe {
        let bond = build_handle(fixed_rate_5pct());
        // Step 1: price from clean = 99.5
        let r1 = rpc(
            convex_ffi::convex_price,
            &json!({
                "bond": bond,
                "settlement": "2025-04-15",
                "mark": "99.5C",
                "quote_frequency": "SemiAnnual"
            })
            .to_string(),
        );
        let ytm1 = r1["result"]["ytm_decimal"].as_f64().unwrap();

        // Step 2: feed that yield back as a yield mark
        let yield_pct = format!("{:.6}%", ytm1 * 100.0);
        let r2 = rpc(
            convex_ffi::convex_price,
            &json!({
                "bond": bond,
                "settlement": "2025-04-15",
                "mark": yield_pct,
                "quote_frequency": "SemiAnnual"
            })
            .to_string(),
        );
        let clean2 = r2["result"]["clean_price"].as_f64().unwrap();
        assert!((clean2 - 99.5).abs() < 1e-4, "clean2 = {clean2}");
    }
}

#[test]
fn risk_metrics_are_present() {
    unsafe {
        let bond = build_handle(fixed_rate_5pct());
        let resp = rpc(
            convex_ffi::convex_risk,
            &json!({
                "bond": bond,
                "settlement": "2025-04-15",
                "mark": "99.5C",
                "quote_frequency": "SemiAnnual"
            })
            .to_string(),
        );
        assert_eq!(resp["ok"], "true", "response: {resp}");
        let r = &resp["result"];
        assert!(r["modified_duration"].as_f64().unwrap() > 0.0);
        assert!(r["macaulay_duration"].as_f64().unwrap() > 0.0);
        assert!(r["dv01"].as_f64().unwrap() > 0.0);
    }
}

#[test]
fn cashflows_are_returned() {
    unsafe {
        let bond = build_handle(fixed_rate_5pct());
        let resp = rpc(
            convex_ffi::convex_cashflows,
            &json!({"bond": bond, "settlement": "2025-04-15"}).to_string(),
        );
        assert_eq!(resp["ok"], "true");
        let flows = resp["result"]["flows"].as_array().unwrap();
        assert!(
            flows.len() >= 19,
            "expected ≥19 semi-annual flows, got {}",
            flows.len()
        );
    }
}

#[test]
fn invalid_handle_returns_error_envelope() {
    unsafe {
        let resp = rpc(
            convex_ffi::convex_price,
            &json!({
                "bond": 99999u64,
                "settlement": "2025-04-15",
                "mark": "99.5C"
            })
            .to_string(),
        );
        assert_eq!(resp["ok"], "false");
        assert_eq!(resp["error"]["code"], "invalid_handle");
    }
}

#[test]
fn schema_introspection() {
    unsafe {
        let name = CString::new("PricingRequest").unwrap();
        let ptr = convex_ffi::convex_schema(name.as_ptr());
        assert!(!ptr.is_null());
        let resp = CStr::from_ptr(ptr).to_string_lossy().into_owned();
        convex_ffi::convex_string_free(ptr);
        let v: Value = serde_json::from_str(&resp).unwrap();
        assert_eq!(v["ok"], "true");
        // `result` is the schema object (it parses as JSON before reaching us).
        assert_eq!(v["result"]["title"], "PricingRequest");
    }
}

unsafe fn build_curve(spec: Value) -> u64 {
    let s = CString::new(spec.to_string()).unwrap();
    let h = convex_ffi::convex_curve_from_json(s.as_ptr());
    if h == convex_ffi::INVALID_HANDLE {
        let err_ptr = convex_ffi::convex_last_error();
        let err = if err_ptr.is_null() {
            "<no error>".to_string()
        } else {
            CStr::from_ptr(err_ptr).to_string_lossy().into_owned()
        };
        panic!("curve_from_json failed: {err}");
    }
    h
}

fn flat_curve(rate: f64) -> Value {
    json!({
        "type": "discrete",
        "ref_date": "2025-01-15",
        "tenors": [0.5, 1.0, 2.0, 5.0, 10.0, 30.0],
        "values": [rate, rate, rate, rate, rate, rate],
        "value_kind": "zero_rate",
        "interpolation": "linear",
        "day_count": "Act365Fixed",
        "compounding": "Continuous"
    })
}

#[test]
fn z_spread_returns_bps_and_dv01() {
    unsafe {
        let bond = build_handle(fixed_rate_5pct());
        let curve = build_curve(flat_curve(0.04));
        let resp = rpc(
            convex_ffi::convex_spread,
            &json!({
                "bond": bond,
                "curve": curve,
                "settlement": "2025-04-15",
                "mark": "99.5C",
                "spread_type": "ZSpread",
            })
            .to_string(),
        );
        assert_eq!(resp["ok"], "true", "response: {resp}");
        let r = &resp["result"];
        let bps = r["spread_bps"].as_f64().unwrap();
        assert!(bps.abs() < 500.0, "z bps = {bps}");
        assert!(r["spread_dv01"].as_f64().is_some());
    }
}

#[test]
fn i_spread_works_against_swap_curve() {
    unsafe {
        let bond = build_handle(fixed_rate_5pct());
        let curve = build_curve(flat_curve(0.04));
        let resp = rpc(
            convex_ffi::convex_spread,
            &json!({
                "bond": bond,
                "curve": curve,
                "settlement": "2025-04-15",
                "mark": "99.5C",
                "spread_type": "ISpread",
            })
            .to_string(),
        );
        assert_eq!(resp["ok"], "true", "response: {resp}");
        assert!(resp["result"]["spread_bps"].as_f64().is_some());
    }
}

#[test]
fn g_spread_requires_separate_gov_curve() {
    unsafe {
        let bond = build_handle(fixed_rate_5pct());
        let swap = build_curve(flat_curve(0.04));
        // Without params.government we should refuse rather than fabricate.
        let no_govt = rpc(
            convex_ffi::convex_spread,
            &json!({
                "bond": bond, "curve": swap, "settlement": "2025-04-15",
                "mark": "99.5C", "spread_type": "GSpread",
            })
            .to_string(),
        );
        assert_eq!(no_govt["ok"], "false");
        assert_eq!(no_govt["error"]["field"], "params.government");

        // With a separate gov curve at 3.5%, G-spread on a bond priced
        // against the 4% swap curve should be roughly +50bps.
        let benchmark = convex_analytics::spreads::GovernmentBenchmark::with_cusip_unchecked(
            convex_analytics::spreads::Sovereign::UST,
            convex_bonds::types::Tenor::Y10,
            "SUPPLIED-US",
            convex_core::Date::from_ymd(2035, 1, 15).unwrap(),
            rust_decimal::Decimal::from_f64_retain(0.035).unwrap(),
            convex_core::types::Yield::new(
                rust_decimal::Decimal::from_f64_retain(0.035).unwrap(),
                convex_core::types::Compounding::SemiAnnual,
            ),
        );
        let resp = rpc(
            convex_ffi::convex_spread,
            &json!({
                "bond": bond, "curve": swap, "settlement": "2025-04-15",
                "mark": "99.5C", "spread_type": "GSpread",
                "params": {"government": {"reference_date":"2025-01-15","sovereign":"UST","benchmarks":[benchmark]}},
            })
            .to_string(),
        );
        assert_eq!(resp["ok"], "true", "{resp}");
        let bps = resp["result"]["spread_bps"].as_f64().unwrap();
        assert!(bps > 0.0 && bps.is_finite(), "g-spread bps = {bps}");
    }
}

#[test]
fn a_proceeds_asset_swap_spread_is_the_par_one_on_the_dirty_price() {
    unsafe {
        let bond = build_handle(fixed_rate_5pct());
        let curve = build_curve(flat_curve(0.04));
        let mark = json!({"bond": bond, "settlement": "2025-04-15", "mark": "90C"});
        let dirty = rpc(convex_ffi::convex_price, &mark.to_string())["result"]["dirty_price"]
            .as_f64()
            .unwrap();
        let spread = |spread_type: &str| {
            let mut request = mark.clone();
            request["curve"] = json!(curve);
            request["spread_type"] = json!(spread_type);
            let resp = rpc(convex_ffi::convex_spread, &request.to_string());
            assert_eq!(resp["ok"], "true", "response: {resp}");
            resp["result"]["spread_bps"].as_f64().unwrap()
        };
        let par = spread("AssetSwapPar");
        // By hand: the cash on its SIFMA payment dates at 4%, less 91.25, over the annuity.
        assert!((par - 220.5072).abs() < 1e-3, "{par}");
        let proceeds = spread("AssetSwapProceeds");
        assert!(
            (proceeds - par * 100.0 / dirty).abs() < 1e-4,
            "{proceeds} against {par} at {dirty}"
        );
    }
}

fn zero_coupon_5y() -> Value {
    json!({
        "type": "zero_coupon",
        "cusip": uid("ZC"),
        "maturity": "2030-01-15",
        "issue": "2025-01-15",
        "compounding": "SemiAnnual",
        "day_count": "Act365Fixed"
    })
}

#[test]
fn zero_price_yield_round_trip() {
    unsafe {
        let bond = build_handle(zero_coupon_5y());
        let r1 = rpc(
            convex_ffi::convex_price,
            &json!({"bond": bond, "settlement": "2025-04-15", "mark": "85"}).to_string(),
        );
        assert_eq!(r1["ok"], "true", "{r1}");
        let ytm = r1["result"]["ytm_decimal"].as_f64().unwrap();
        assert!(ytm > 0.0 && ytm < 0.10);

        let yield_pct = format!("{:.6}%", ytm * 100.0);
        let r2 = rpc(
            convex_ffi::convex_price,
            &json!({"bond": bond, "settlement": "2025-04-15", "mark": yield_pct}).to_string(),
        );
        let p = r2["result"]["clean_price"].as_f64().unwrap();
        assert!((p - 85.0).abs() < 1e-3);
    }
}

#[test]
fn zero_risk_closed_form() {
    unsafe {
        let bond = build_handle(zero_coupon_5y());
        let r = rpc(
            convex_ffi::convex_risk,
            &json!({"bond": bond, "settlement": "2025-04-15", "mark": "85"}).to_string(),
        );
        assert_eq!(r["ok"], "true", "{r}");
        let mac = r["result"]["macaulay_duration"].as_f64().unwrap();
        // From 2025-04-15 to 2030-01-15 ≈ 4.75 years.
        assert!((mac - 4.75).abs() < 0.05, "macaulay = {mac}");
    }
}

fn frn_5y() -> Value {
    json!({
        "type": "floating_rate",
        "cusip": uid("FRN"),
        "spread_bps": 75,
        "maturity": "2030-01-15",
        "issue": "2025-01-15",
        "rate_index": "sofr",
        "frequency": "Quarterly",
        "day_count": "Act360"
    })
}

#[test]
fn frn_price_with_clean_mark() {
    unsafe {
        let bond = build_handle(frn_5y());
        let r = rpc(
            convex_ffi::convex_price,
            &json!({"bond": bond, "settlement": "2025-04-15", "mark": "100"}).to_string(),
        );
        assert_eq!(r["ok"], "false", "{r}");
        assert_eq!(r["error"]["field"], "fixings");
        assert!(r["error"]["message"]
            .as_str()
            .unwrap()
            .contains("fixing history"));
    }
}

#[test]
fn frn_yield_mark_rejected() {
    unsafe {
        let bond = build_handle(frn_5y());
        let r = rpc(
            convex_ffi::convex_price,
            &json!({"bond": bond, "settlement": "2025-04-15", "mark": "5%"}).to_string(),
        );
        assert_eq!(r["ok"], "false");
    }
}

fn sinking_fund_10y() -> Value {
    json!({
        "type": "sinking_fund",
        "cusip": "TESTSF010",
        "coupon_rate": 0.05,
        "frequency": "SemiAnnual",
        "maturity": "2035-01-15",
        "issue": "2025-01-15",
        "day_count": "Thirty360US",
        "schedule": [
            {"date": "2031-01-15", "amount": 20.0, "price": 100.0},
            {"date": "2032-01-15", "amount": 20.0, "price": 100.0},
            {"date": "2033-01-15", "amount": 20.0, "price": 100.0},
            {"date": "2034-01-15", "amount": 20.0, "price": 100.0}
        ]
    })
}

#[test]
fn sinking_fund_builds_and_prices() {
    unsafe {
        let bond = build_handle(sinking_fund_10y());
        let r = rpc(
            convex_ffi::convex_price,
            &json!({"bond": bond, "settlement": "2025-04-15", "mark": "99.5C"}).to_string(),
        );
        assert_eq!(r["ok"], "true", "{r}");
        assert!(r["result"]["ytm_decimal"].as_f64().unwrap() > 0.0);
    }
}

#[test]
fn a_sinking_fund_its_contract_cannot_build_is_refused() {
    // Sinks out of date order, and one of nothing: the checked contract refuses both.
    for schedule in [
        json!([{"date": "2032-01-15", "amount": 20.0, "price": 100.0},
               {"date": "2031-01-15", "amount": 20.0, "price": 100.0}]),
        json!([{"date": "2031-01-15", "amount": 0.0, "price": 100.0}]),
    ] {
        let mut spec = sinking_fund_10y();
        spec["schedule"] = schedule;
        let s = CString::new(spec.to_string()).unwrap();
        unsafe {
            assert_eq!(
                convex_ffi::convex_bond_from_json(s.as_ptr()),
                convex_ffi::INVALID_HANDLE
            );
            let error = CStr::from_ptr(convex_ffi::convex_last_error()).to_string_lossy();
            assert!(error.contains("SinkingFundBond schedule error"), "{error}");
        }
    }
}

#[test]
fn a_sinkers_cash_flows_settled_before_issue_are_refused_not_a_panic() {
    unsafe {
        let bond = build_handle(sinking_fund_10y());
        let flows = |settlement: &str| {
            rpc(
                convex_ffi::convex_cashflows,
                &json!({"bond": bond, "settlement": settlement}).to_string(),
            )
        };
        let issued = flows("2025-04-15");
        assert_eq!(issued["ok"], "true", "{issued}");
        let before = flows("2024-12-31");
        assert_eq!(before["ok"], "false", "{before}");
        // Invalid input, where a contained panic would have the code "panic".
        assert_eq!(before["error"]["code"], "invalid_input", "{before}");
    }
}

#[test]
fn krd_returns_one_entry_per_tenor() {
    unsafe {
        let bond = build_handle(fixed_rate_5pct());
        let curve = build_curve(flat_curve(0.04));
        let resp = rpc(
            convex_ffi::convex_risk,
            &json!({
                "bond": bond,
                "curve": curve,
                "settlement": "2025-04-15",
                "mark": "99.5C",
                "key_rate_tenors": [2.0, 5.0, 10.0]
            })
            .to_string(),
        );
        assert_eq!(resp["ok"], "true", "{resp}");
        let kr = resp["result"]["key_rates"].as_array().unwrap();
        assert_eq!(kr.len(), 3);
        for (i, expect_tenor) in [2.0_f64, 5.0, 10.0].iter().enumerate() {
            let t = kr[i]["tenor"].as_f64().unwrap();
            assert!((t - expect_tenor).abs() < 1e-9, "tenor[{i}] = {t}");
            let d = kr[i]["duration"].as_f64().unwrap();
            assert!(d.is_finite(), "krd[{i}] not finite");
        }
        // Sum of KRDs should approximately equal modified duration.
        let sum_krd: f64 = kr.iter().map(|e| e["duration"].as_f64().unwrap()).sum();
        let mod_dur = resp["result"]["modified_duration"].as_f64().unwrap();
        // Loose bound — KRDs only cover 2/5/10 of the term structure here.
        assert!(
            sum_krd > 0.0 && sum_krd < mod_dur * 2.0,
            "sum_krd={sum_krd}, mod_dur={mod_dur}"
        );
    }
}

#[test]
fn cashflow_kinds_are_stable_strings() {
    unsafe {
        let bond = build_handle(fixed_rate_5pct());
        let resp = rpc(
            convex_ffi::convex_cashflows,
            &json!({"bond": bond, "settlement": "2025-04-15"}).to_string(),
        );
        let flows = resp["result"]["flows"].as_array().unwrap();
        for cf in flows {
            let kind = cf["kind"].as_str().unwrap();
            assert!(
                matches!(
                    kind,
                    "coupon" | "redemption" | "coupon-and-redemption" | "fee"
                ),
                "unexpected kind {kind}"
            );
        }
    }
}

#[test]
fn make_whole_round_trip() {
    // MW callable bond mirroring Ford 6.798% '28: T+35bps MW spread, par
    // call 1 month before maturity, semi-annual 30/360 US.
    unsafe {
        let spec = json!({
            "type": "callable",
            "name": "MWBOND01",
            "coupon_rate": 0.06798,
            "frequency": "SemiAnnual",
            "maturity": "2028-11-07",
            "issue":    "2023-11-07",
            "day_count": "Thirty360US",
            "currency": "USD",
            "face_value": 100,
            "call_style": "make_whole",
            "make_whole_spread_bps": 35.0,
            "call_schedule": [
                {"date": "2028-10-07", "price": 100.0}
            ]
        });
        let bond = build_handle(spec);

        // The prospectus price: the payments to the par call date, less accrued interest.
        let request = json!({"bond": bond, "call_date": "2026-10-15", "treasury_rate": 0.04});
        let response = rpc(convex_ffi::convex_make_whole, &request.to_string());
        assert_eq!(response["ok"], "true", "{response}");
        for (field, expected) in [
            ("price", 104.592274179617),
            ("discount_rate", 0.0435),
            ("spread_bps", 35.0),
        ] {
            let value = response["result"][field].as_f64().unwrap();
            assert!((value - expected).abs() < 1e-9, "{field}: {response}");
        }
    }
}

fn ok_result(
    entry: unsafe extern "C" fn(*const std::ffi::c_char) -> *mut std::ffi::c_char,
    request: &Value,
) -> Value {
    let response = unsafe { rpc(entry, &request.to_string()) };
    assert_eq!(response["ok"], "true", "{request}: {response}");
    response["result"].clone()
}

#[test]
fn a_callables_oas_and_make_whole_price_are_the_same_whatever_the_face() {
    let callable = |face: f64, style: &str, maturity: &str| {
        let spec = json!({
            "type": "callable",
            "name": uid("FACE"),
            "coupon_rate": 0.05,
            "frequency": "SemiAnnual",
            "maturity": maturity,
            "issue": "2025-01-15",
            "day_count": "Thirty360US",
            "currency": "USD",
            "face_value": face,
            "call_style": style,
            "make_whole_spread_bps": 25.0,
            "call_schedule": [{"date": "2030-01-15", "price": 100.0}]
        });
        unsafe { build_handle(spec) }
    };
    let curve = unsafe { build_curve(flat_curve(0.04)) };
    for maturity in ["2032-01-15", "2035-01-15", "2055-01-15"] {
        let spread = |face: f64| {
            ok_result(
                convex_ffi::convex_spread,
                &json!({
                    "bond": callable(face, "american", maturity),
                    "curve": curve,
                    "settlement": "2025-04-15",
                    "mark": "99.5C",
                    "spread_type": "OAS",
                    "params": {"volatility": 0.01}
                }),
            )
        };
        let per_100 = spread(100.0);
        let oas = per_100["spread_bps"].as_f64().unwrap();
        assert!(oas.abs() < 100.0, "{maturity}: {per_100}");
        assert!(per_100["option_value"].as_f64().unwrap() > 0.0, "{per_100}");
        let per_1000 = spread(1000.0);
        for (field, value) in per_100.as_object().unwrap() {
            if let Some(value) = value.as_f64() {
                let other = per_1000[field].as_f64().unwrap();
                // A convexity is a second difference, which magnifies rounding.
                assert!(
                    (other - value).abs() < 1e-3,
                    "{maturity} {field}: {value} {other}"
                );
            }
        }
    }
    let make_whole = |face: f64, treasury_rate: f64| {
        ok_result(
            convex_ffi::convex_make_whole,
            &json!({
                "bond": callable(face, "make_whole", "2035-01-15"),
                "call_date": "2026-01-15",
                "treasury_rate": treasury_rate
            }),
        )["price"]
            .as_f64()
            .unwrap()
    };
    for treasury_rate in [0.03, 0.04, 0.06] {
        let per_100 = make_whole(100.0, treasury_rate);
        assert!((100.0..120.0).contains(&per_100), "{per_100}");
        assert!((make_whole(1000.0, treasury_rate) - per_100).abs() < 1e-9);
    }
}

/// The par call is worth 7 bp here: with the make-whole call alone the OAS is 50.
#[test]
fn a_make_whole_bonds_oas_exercises_its_par_call() {
    let oas = |call_schedule: Value| unsafe {
        let bond = build_handle(json!({
            "type": "callable",
            "name": uid("MWOAS"),
            "coupon_rate": 0.06798,
            "frequency": "SemiAnnual",
            "maturity": "2028-11-07",
            "issue": "2023-11-07",
            "day_count": "Thirty360US",
            "currency": "USD",
            "call_style": "make_whole",
            "make_whole_spread_bps": 35.0,
            "call_schedule": call_schedule
        }));
        let mut curve = flat_curve(0.04);
        curve["ref_date"] = json!("2026-06-15");
        let request = json!({
            "bond": bond,
            "curve": build_curve(curve),
            "settlement": "2026-06-15",
            "mark": "105C",
            "spread_type": "OAS",
            "params": {"volatility": 0.01}
        });
        let response = rpc(convex_ffi::convex_spread, &request.to_string());
        response["result"]["spread_bps"]
            .as_f64()
            .unwrap_or_else(|| panic!("{response}"))
    };
    assert_eq!(oas(json!([{"date": "2028-10-07", "price": 100.0}])), 43.542);
    assert_eq!(oas(json!([])), 50.4804);
}

#[test]
fn an_oas_and_the_risk_at_it_have_one_duration_and_convexity() {
    unsafe {
        let bond = build_handle(json!({
            "type": "callable",
            "name": uid("OASRISK"),
            "coupon_rate": 0.05,
            "frequency": "SemiAnnual",
            "maturity": "2035-01-15",
            "issue": "2025-01-15",
            "day_count": "Thirty360US",
            "currency": "USD",
            "call_schedule": [{"date": "2030-01-15", "price": 100.0}]
        }));
        let mut curve = flat_curve(0.04);
        curve["compounding"] = json!("SemiAnnual");
        let curve = build_curve(curve);
        let spread = rpc(
            convex_ffi::convex_spread,
            &json!({
                "bond": bond,
                "curve": curve,
                "settlement": "2025-04-15",
                "mark": "99.5C",
                "spread_type": "OAS",
                "params": {"volatility": 0.01}
            })
            .to_string(),
        );
        let field = |response: &Value, name: &str| {
            response["result"][name]
                .as_f64()
                .unwrap_or_else(|| panic!("{name}: {response}"))
        };
        let risk = rpc(
            convex_ffi::convex_risk_profile,
            &json!({
                "bond": bond,
                "curve": curve,
                "settlement": "2025-04-15",
                "mark": format!("{} OAS@USD.SOFR", field(&spread, "spread_bps")),
                "notional_face": 1_000_000.0,
                "volatility": 0.01
            })
            .to_string(),
        );
        for (effective, position) in [
            ("effective_duration", "modified_duration_years"),
            ("effective_convexity", "convexity"),
        ] {
            let (a, b) = (field(&spread, effective), field(&risk, position));
            assert!((a - b).abs() < 1e-9, "{effective}: {a} against {b}");
        }
    }
}

/// A 4% bond of 2035, callable at par in 2030 and puttable at par in 2028 if asked.
unsafe fn four_percent_bond(is_callable: bool, is_puttable: bool) -> u64 {
    let mut spec = fixed_rate_5pct();
    spec["type"] = json!("callable");
    spec["name"] = json!(uid("PUT"));
    spec["coupon_rate"] = json!(0.04);
    if is_callable {
        spec["call_schedule"] = json!([{"date": "2030-01-15", "price": 100.0}]);
    }
    if is_puttable {
        spec["put_schedule"] = json!([{"date": "2028-01-15", "price": 100.0}]);
    }
    build_handle(spec)
}

/// A callable's tree needs a volatility above zero. Zero panicked in the tree.
#[test]
fn a_callable_at_a_volatility_of_zero_or_less_is_refused() {
    let (bond, curve) = unsafe {
        (
            four_percent_bond(true, false),
            build_curve(flat_curve(0.04)),
        )
    };
    // Zero is refused in dispatch, and below zero at ingress.
    for volatility in [0.0, -0.01] {
        let spread = json!({
            "bond": bond,
            "curve": curve,
            "settlement": "2025-04-15",
            "mark": "96C",
            "spread_type": "OAS",
            "params": {"volatility": volatility}
        });
        let risk = json!({
            "bond": bond,
            "curve": curve,
            "settlement": "2025-04-15",
            "mark": "50 OAS@USD.SOFR",
            "notional_face": 1_000_000.0,
            "volatility": volatility
        });
        for (entry, request, field) in [
            (
                convex_ffi::convex_spread as unsafe extern "C" fn(*const i8) -> *mut i8,
                spread,
                "params.volatility",
            ),
            (convex_ffi::convex_risk_profile, risk, "volatility"),
        ] {
            assert_refused(unsafe { rpc(entry, &request.to_string()) }, field);
        }
    }
}

#[test]
fn a_key_rate_ladder_out_of_order_or_out_of_range_is_refused() {
    let (bond, curve) = unsafe {
        (
            build_handle(fixed_rate_5pct()),
            build_curve(flat_curve(0.04)),
        )
    };
    // Out of order, and at 150 years, are refused in dispatch; beyond 150 years, and beyond 64
    // tenors, at ingress.
    let sixty_five_tenors: Vec<f64> = (1..=65).map(f64::from).collect();
    for tenors in [
        json!([5.0, 2.0, 10.0]),
        json!([2.0, 150.0]),
        json!([2.0, 151.0]),
        json!(sixty_five_tenors),
    ] {
        let risk = json!({
            "bond": bond,
            "curve": curve,
            "settlement": "2025-04-15",
            "mark": "99.5C",
            "key_rate_tenors": tenors
        });
        let mut profile = risk.clone();
        profile["notional_face"] = json!(1_000_000.0);
        for (entry, request) in [
            (
                convex_ffi::convex_risk as unsafe extern "C" fn(*const i8) -> *mut i8,
                risk,
            ),
            (convex_ffi::convex_risk_profile, profile),
        ] {
            assert_refused(
                unsafe { rpc(entry, &request.to_string()) },
                "key_rate_tenors",
            );
        }
    }

    let mut position = unsafe { build_position_profile() };
    position["key_rate_buckets"]
        .as_array_mut()
        .unwrap()
        .reverse();
    let hedge = json!({
        "strategy": "key_rate_futures",
        "position": position,
        "curve": curve,
        "curve_id": "USD.SOFR",
        "settlement": "2025-04-15"
    });
    assert_refused(
        unsafe { rpc(convex_ffi::convex_hedge, &hedge.to_string()) },
        "position.key_rate_buckets",
    );
}

/// A C ABI entry point: a JSON request in, a JSON envelope out.
type Entry = unsafe extern "C" fn(*const i8) -> *mut i8;

/// A KeyRateFutures hedge request for `position` on the curve under handle `curve`.
fn key_rate_futures_request(position: &Value, curve: u64) -> Value {
    json!({
        "strategy": "key_rate_futures",
        "position": position,
        "curve": curve,
        "curve_id": "USD.SOFR",
        "settlement": "2025-04-15"
    })
}

/// An error the analytics put down to the caller's input is `invalid_input`, as MCP has it, not
/// an `analytics` failure.
#[test]
fn an_analytics_refusal_of_the_input_is_invalid_input() {
    let (bond, curve) = unsafe {
        (
            build_handle(fixed_rate_5pct()),
            build_curve(flat_curve(0.04)),
        )
    };
    let make_whole = unsafe {
        build_handle(json!({
            "type": "callable",
            "name": uid("MW"),
            "coupon_rate": 0.06798,
            "frequency": "SemiAnnual",
            "maturity": "2028-11-07",
            "issue": "2023-11-07",
            "day_count": "Thirty360US",
            "currency": "USD",
            "face_value": 100,
            "call_style": "make_whole",
            "make_whole_spread_bps": 35.0,
            "call_schedule": [{"date": "2028-10-07", "price": 100.0}]
        }))
    };
    let mut position = unsafe { build_position_profile() };
    position["currency"] = json!("JPY");
    let refusals: [(Entry, Value, &str); 4] = [
        (
            convex_ffi::convex_risk,
            json!({"bond": bond, "settlement": "2035-06-15", "mark": "99.5C"}),
            "settlement 2035-06-15 must be before maturity 2035-01-15",
        ),
        (
            convex_ffi::convex_hedge,
            key_rate_futures_request(&position, curve),
            "KeyRateFutures: no key-rate ladder defined for JPY",
        ),
        (
            convex_ffi::convex_price,
            json!({"bond": bond, "settlement": "2025-04-15", "mark": "-5C"}),
            "dirty price must be positive",
        ),
        (
            convex_ffi::convex_make_whole,
            json!({"bond": make_whole, "call_date": "2029-10-15", "treasury_rate": 0.04}),
            "call_date must be before the bond is redeemed",
        ),
    ];
    for (entry, request, reason) in refusals {
        let response = unsafe { rpc(entry, &request.to_string()) };
        assert_eq!(response["error"]["code"], "invalid_input", "{response}");
        let message = response["error"]["message"].as_str().unwrap();
        assert!(message.contains(reason), "{response}");
    }
}

/// Asserts that `response` refuses its request as invalid input on `field`.
fn assert_refused(response: Value, field: &str) {
    assert_eq!(response["ok"], "false", "{response}");
    assert_eq!(response["error"]["code"], "invalid_input", "{response}");
    assert_eq!(response["error"]["field"], field, "{response}");
}

/// QuantLib 1.40 gives an OAS of 166.85 bp and a duration of 3.21. With the put ignored they were
/// 46 bp and 8.1.
#[test]
fn a_put_raises_the_oas_and_shortens_the_bond() {
    let curve = unsafe { build_curve(flat_curve(0.04)) };
    let spread = |is_callable, is_puttable| {
        let result = ok_result(
            convex_ffi::convex_spread,
            &json!({
                "bond": unsafe { four_percent_bond(is_callable, is_puttable) },
                "curve": curve,
                "settlement": "2025-04-15",
                "mark": "96C",
                "spread_type": "OAS",
                "params": {"volatility": 0.01}
            }),
        );
        ["spread_bps", "effective_duration", "option_value"]
            .map(|field| result[field].as_f64().unwrap())
    };
    let [puttable, duration, option_value] = spread(false, true);
    assert!((puttable - 166.85).abs() < 0.3, "{puttable}");
    assert!((duration - 3.21).abs() < 0.1, "{duration}");
    assert!(option_value < -5.0, "{option_value}");

    let [callable, ..] = spread(true, false);
    let [both, ..] = spread(true, true);
    assert!(
        callable < both && both < puttable,
        "{callable} {both} {puttable}"
    );
}

#[test]
fn a_put_changes_only_the_oas_and_the_risk_at_it() {
    let curve = unsafe { build_curve(flat_curve(0.04)) };
    let callable = unsafe { four_percent_bond(true, false) };
    let puttable = unsafe { four_percent_bond(true, true) };
    let quote = |bond: u64, mark: &str| json!({"bond": bond, "curve": curve, "settlement": "2025-04-15", "mark": mark});
    let risk_at = |bond: u64, mark: &str| {
        let mut request = quote(bond, mark);
        request["notional_face"] = json!(1_000_000.0);
        request["volatility"] = json!(0.01);
        ok_result(convex_ffi::convex_risk_profile, &request)
    };
    let without_the_put = |bond: u64| {
        let mut z_spread = quote(bond, "96C");
        z_spread["spread_type"] = json!("ZSpread");
        [
            ok_result(convex_ffi::convex_price, &quote(bond, "96C")),
            ok_result(convex_ffi::convex_risk, &quote(bond, "96C")),
            ok_result(convex_ffi::convex_yas, &quote(bond, "96C")),
            ok_result(convex_ffi::convex_spread, &z_spread),
            ok_result(
                convex_ffi::convex_cashflows,
                &json!({"bond": bond, "settlement": "2025-04-15"}),
            ),
            risk_at(bond, "96C"),
        ]
    };
    assert_eq!(without_the_put(callable), without_the_put(puttable));

    let duration = |bond| {
        risk_at(bond, "50 OAS@USD.SOFR")["modified_duration_years"]
            .as_f64()
            .unwrap()
    };
    assert!(duration(puttable) < duration(callable) - 1.0);
}

#[test]
fn a_put_with_an_end_date_is_refused() {
    let mut spec = fixed_rate_5pct();
    spec["type"] = json!("callable");
    spec["put_schedule"] =
        json!([{"date": "2028-01-15", "price": 100.0, "end_date": "2028-07-15"}]);
    let spec = CString::new(spec.to_string()).unwrap();
    unsafe {
        assert_eq!(convex_ffi::convex_bond_from_json(spec.as_ptr()), 0);
        let error = CStr::from_ptr(convex_ffi::convex_last_error()).to_string_lossy();
        assert!(error.contains("end_date"), "{error}");
    }
}

#[test]
fn a_make_whole_spread_applies_before_the_first_call_of_any_style() {
    unsafe {
        let bond = build_handle(json!({
            "type": "callable",
            "name": uid("MWAMER"),
            "coupon_rate": 0.07,
            "frequency": "SemiAnnual",
            "maturity": "2033-01-15",
            "issue": "2025-01-15",
            "day_count": "Thirty360US",
            "currency": "USD",
            "call_style": "american",
            "make_whole_spread_bps": 50.0,
            "call_schedule": [{"date": "2028-01-15", "price": 103.5}]
        }));
        for (call_date, expected) in [("2026-04-15", 107.390367485854), ("2028-02-01", 103.5)] {
            let request = json!({"bond": bond, "call_date": call_date, "treasury_rate": 0.04});
            let response = rpc(convex_ffi::convex_make_whole, &request.to_string());
            let price = response["result"]["price"].as_f64().unwrap();
            assert!((price - expected).abs() < 1e-9, "{call_date}: {response}");
        }
    }
}

#[test]
fn a_callable_with_no_call_or_put_or_a_make_whole_one_with_no_spread_is_refused() {
    let call = json!([{"date": "2034-07-15", "price": 100.0}]);
    for (style, calls, reason) in [
        (
            "american",
            json!([]),
            "needs a call_schedule or put_schedule entry",
        ),
        ("make_whole", call, "needs make_whole_spread_bps"),
    ] {
        let spec = json!({
            "type": "callable",
            "name": uid("NOCALL"),
            "coupon_rate": 0.05,
            "frequency": "SemiAnnual",
            "maturity": "2035-01-15",
            "issue": "2025-01-15",
            "day_count": "Thirty360US",
            "currency": "USD",
            "call_style": style,
            "call_schedule": calls
        });
        let spec = CString::new(spec.to_string()).unwrap();
        unsafe {
            assert_eq!(convex_ffi::convex_bond_from_json(spec.as_ptr()), 0);
            let error = convex_ffi::convex_last_error();
            let error = std::ffi::CStr::from_ptr(error).to_str().unwrap();
            assert!(error.contains(reason), "{error}");
        }
    }
}

#[test]
fn make_whole_rejects_non_make_whole_bond() {
    // A callable with no MW spread should error cleanly, not silently return 100.
    unsafe {
        let spec = json!({
            "type": "callable",
            "name": "PARCALL01",
            "coupon_rate": 0.05,
            "frequency": "SemiAnnual",
            "maturity": "2030-01-15",
            "issue":    "2025-01-15",
            "day_count": "Thirty360US",
            "currency": "USD",
            "face_value": 100,
            "call_style": "american",
            "call_schedule": [
                {"date": "2027-01-15", "price": 102.0}
            ]
        });
        let bond = build_handle(spec);
        let req = json!({
            "bond": bond,
            "call_date": "2027-01-15",
            "treasury_rate": 0.04
        });
        let resp = rpc(convex_ffi::convex_make_whole, &req.to_string());
        assert_eq!(resp["ok"], "false", "expected error envelope: {resp}");
        assert_eq!(resp["error"]["code"], "invalid_input");
    }
}

#[test]
fn make_whole_schema_lookup() {
    unsafe {
        for name in ["MakeWholeRequest", "MakeWholeResponse"] {
            let c = CString::new(name).unwrap();
            let ptr = convex_ffi::convex_schema(c.as_ptr());
            assert!(!ptr.is_null());
            let resp = CStr::from_ptr(ptr).to_string_lossy().into_owned();
            convex_ffi::convex_string_free(ptr);
            let v: Value = serde_json::from_str(&resp).unwrap();
            assert_eq!(v["ok"], "true", "{name}: {v}");
            assert_eq!(v["result"]["title"], name);
        }
    }
}

#[test]
fn mark_parse_round_trip() {
    unsafe {
        let text = CString::new("+125bps@USD.SOFR").unwrap();
        let ptr = convex_ffi::convex_mark_parse(text.as_ptr());
        assert!(!ptr.is_null());
        let resp = CStr::from_ptr(ptr).to_string_lossy().into_owned();
        convex_ffi::convex_string_free(ptr);
        let v: Value = serde_json::from_str(&resp).unwrap();
        assert_eq!(v["ok"], "true");
        assert_eq!(v["result"]["mark"], "spread");
        assert_eq!(v["result"]["benchmark"], "USD.SOFR");
    }
}

// ---- hedge advisor -------------------------------------------------------

/// Build a $10mm fixed-rate position and return its `RiskProfile` JSON.
unsafe fn build_position_profile() -> Value {
    let bond = build_handle(fixed_rate_5pct());
    let curve = build_curve(flat_curve(0.04));
    let resp = rpc(
        convex_ffi::convex_risk_profile,
        &json!({
            "bond": bond,
            "settlement": "2025-04-15",
            "mark": "99.5C",
            "notional_face": 10_000_000.0,
            "curve": curve,
            "curve_id": "USD.SOFR",
            // Pin the advisor's 4-tenor ladder so KRD buckets are deterministic.
            "key_rate_tenors": [2.0, 5.0, 10.0, 30.0]
        })
        .to_string(),
    );
    assert_eq!(resp["ok"], "true", "risk_profile: {resp}");
    resp["result"].clone()
}

#[test]
fn risk_profile_has_dv01_and_buckets() {
    unsafe {
        let p = build_position_profile();
        let dv01 = p["dv01"].as_f64().unwrap();
        let md = p["modified_duration_years"].as_f64().unwrap();
        assert!(dv01.abs() > 0.0, "dv01 should be non-zero: {p}");
        assert!(md > 0.0 && md < 30.0, "modified duration = {md}");
        // The pinned ladder [2,5,10,30] → four buckets.
        let buckets = p["key_rate_buckets"].as_array().unwrap();
        assert_eq!(buckets.len(), 4, "expected 4 key-rate buckets: {p}");
        // The market value of a ~par $10mm position is on the order of $10mm.
        let mv = p["market_value"].as_f64().unwrap();
        assert!(mv > 9_000_000.0 && mv < 11_000_000.0, "market_value = {mv}");
    }
}

#[test]
fn duration_futures_proposes_a_hedge() {
    unsafe {
        let position = build_position_profile();
        let curve = build_curve(flat_curve(0.04));
        let resp = rpc(
            convex_ffi::convex_hedge,
            &json!({
                "strategy": "duration_futures",
                "position": position,
                "curve": curve,
                "curve_id": "USD.SOFR",
                "settlement": "2025-04-15"
            })
            .to_string(),
        );
        assert_eq!(resp["ok"], "true", "hedge: {resp}");
        let proposal = &resp["result"];
        let strategy = proposal["strategy"].as_str().unwrap();
        assert!(
            strategy.to_lowercase().contains("duration"),
            "strategy label = {strategy}"
        );
        let trades = proposal["trades"].as_array().unwrap();
        assert!(
            !trades.is_empty(),
            "expected at least one trade: {proposal}"
        );
        // A duration hedge should shrink |residual DV01| well below the
        // position's own DV01.
        let pos_dv01 = position["dv01"].as_f64().unwrap().abs();
        let residual = proposal["residual"]["residual_dv01"]
            .as_f64()
            .unwrap()
            .abs();
        assert!(
            residual < pos_dv01,
            "residual {residual} should be < position dv01 {pos_dv01}"
        );
    }
}

#[test]
fn compare_ranks_proposals_and_narrates() {
    unsafe {
        let position = build_position_profile();
        let curve = build_curve(flat_curve(0.04));

        // Two candidate strategies.
        let mut proposals = Vec::new();
        for strategy in ["duration_futures", "interest_rate_swap"] {
            let r = rpc(
                convex_ffi::convex_hedge,
                &json!({
                    "strategy": strategy,
                    "position": position,
                    "curve": curve,
                    "curve_id": "USD.SOFR",
                    "settlement": "2025-04-15"
                })
                .to_string(),
            );
            assert_eq!(r["ok"], "true", "{strategy}: {r}");
            proposals.push(r["result"].clone());
        }

        let resp = rpc(
            convex_ffi::convex_compare,
            &json!({
                "position": position,
                "proposals": proposals,
                "narrate": true
            })
            .to_string(),
        );
        assert_eq!(resp["ok"], "true", "compare: {resp}");
        let result = &resp["result"];
        let rows = result["report"]["rows"].as_array().unwrap();
        assert_eq!(rows.len(), 2, "one row per proposal: {result}");
        // A recommendation must point at a valid row.
        let idx = result["report"]["recommendation"]["row_index"]
            .as_u64()
            .unwrap();
        assert!((idx as usize) < rows.len());
        // Narrative requested → present and non-empty.
        let narrative = result["narrative"].as_str().unwrap();
        assert!(!narrative.is_empty(), "narrative should be non-empty");
    }
}

#[test]
fn callable_position_risk_requires_volatility() {
    unsafe {
        // A callable bond with no volatility → clear invalid_input error.
        let callable = build_handle(json!({
            "type": "callable",
            "cusip": uid("CALL"),
            "coupon_rate": 0.05,
            "frequency": "SemiAnnual",
            "maturity": "2035-01-15",
            "issue": "2025-01-15",
            "day_count": "Thirty360US",
            "currency": "USD",
            "face_value": 100,
            "call_schedule": [{"date": "2030-01-15", "price": 100.0}],
            "call_style": "american"
        }));
        let curve = build_curve(flat_curve(0.04));
        let resp = rpc(
            convex_ffi::convex_risk_profile,
            &json!({
                "bond": callable,
                "settlement": "2025-04-15",
                "mark": "99.5C",
                "notional_face": 10_000_000.0,
                "curve": curve
            })
            .to_string(),
        );
        assert_eq!(resp["ok"], "false", "expected error: {resp}");
        assert_eq!(resp["error"]["code"], "invalid_input");
        assert_eq!(resp["error"]["field"], "volatility");
    }
}

// Regression: two cells referencing the SAME security must not evict each
// other. `registry_key` (the owning cell) scopes the registry slot, so a
// shared CUSIP no longer aliases handles — the Excel "random data on recalc"
// bug. Parallel-safe: unique keys, no clear_all, no global-count assertions.
#[test]
fn registry_key_scopes_eviction_per_cell() {
    unsafe {
        let key_a = uid("cell");
        let key_b = uid("cell");
        let spec = |rk: &str| {
            json!({
                "type": "fixed_rate",
                "cusip": "DUP000000",            // same security in both cells
                "registry_key": rk,              // distinct owning cell
                "coupon_rate": 0.05,
                "frequency": "SemiAnnual",
                "maturity": "2035-01-15",
                "issue": "2025-01-15",
                "day_count": "Thirty360US",
                "currency": "USD",
                "face_value": 100
            })
        };
        let req =
            |h: u64| json!({"bond": h, "settlement": "2025-04-15", "mark": "99.5C"}).to_string();

        let a = build_handle(spec(&key_a));
        let b = build_handle(spec(&key_b));
        assert_ne!(a, b);

        // Same CUSIP, different cells → neither evicted the other.
        assert_eq!(rpc(convex_ffi::convex_price, &req(a))["ok"], "true");
        assert_eq!(rpc(convex_ffi::convex_price, &req(b))["ok"], "true");

        // Rebuilding cell A with an UNCHANGED spec is idempotent: same handle
        // back — Excel dependents see no change. (The matching "no generation
        // bump" property is asserted in registry.rs's serialized unit tests;
        // this integration test runs in parallel with others that legitimately
        // bump the global generation, so it can't be asserted here.)
        let a_same = build_handle(spec(&key_a));
        assert_eq!(a_same, a, "unchanged rebuild must reuse the handle");

        // Rebuilding cell A with an EDITED spec (different coupon) evicts only
        // A's prior object and mints a new handle; B survives.
        let mut edited = spec(&key_a);
        edited["coupon_rate"] = json!(0.06);
        let a2 = build_handle(edited);
        assert_ne!(a2, a);
        assert_eq!(
            rpc(convex_ffi::convex_price, &req(a))["ok"],
            "false",
            "A's old handle must be evicted by its own cell's edited rebuild"
        );
        assert_eq!(
            rpc(convex_ffi::convex_price, &req(b))["ok"],
            "true",
            "B untouched"
        );
        assert_eq!(rpc(convex_ffi::convex_price, &req(a2))["ok"], "true");
    }
}

// CX.SCENARIO backing verb: whole ladder in one call, Z held fixed.
#[test]
fn scenario_ladder_reprices_under_bumps() {
    unsafe {
        let h = build_handle(fixed_rate_5pct());
        let curve_spec = json!({
            "type": "discrete",
            "name": uid("SCNCRV."),
            "ref_date": "2025-01-15",
            "tenors": [0.5, 1.0, 2.0, 5.0, 10.0, 30.0],
            "values": [0.04, 0.04, 0.04, 0.04, 0.04, 0.04],
            "value_kind": "zero_rate",
            "interpolation": "linear",
            "day_count": "Act365Fixed",
            "compounding": "Continuous"
        });
        let cs = CString::new(curve_spec.to_string()).unwrap();
        let ch = convex_ffi::convex_curve_from_json(cs.as_ptr());
        assert_ne!(ch, convex_ffi::INVALID_HANDLE);

        let req = json!({
            "bond": h,
            "curve": ch,
            "settlement": "2025-04-15",
            "mark": "99.5C",
            "scenarios": [
                {"name": "-50bp", "bumps": [{"kind": "parallel", "shift_bps": -50.0}]},
                {"name": "base",  "bumps": [{"kind": "parallel", "shift_bps": 0.0}]},
                {"name": "+50bp", "bumps": [{"kind": "parallel", "shift_bps": 50.0}]},
                {"name": "steep", "bumps": [{"kind": "steepener", "short_shift_bps": 25.0, "long_shift_bps": 25.0}]}
            ]
        })
        .to_string();
        let resp = rpc(convex_ffi::convex_scenario, &req);
        assert_eq!(resp["ok"], "true", "resp: {resp}");
        let r = &resp["result"];
        assert!((r["base_clean"].as_f64().unwrap() - 99.5).abs() < 1e-9);
        let rows = r["rows"].as_array().unwrap();
        assert_eq!(rows.len(), 4);
        let down = rows[0]["clean_price"].as_f64().unwrap();
        let base = rows[1]["clean_price"].as_f64().unwrap();
        let up = rows[2]["clean_price"].as_f64().unwrap();
        // Rates down → price up; zero shift reproduces the base price.
        assert!(down > base, "down {down} vs base {base}");
        assert!(up < base, "up {up} vs base {base}");
        assert!(
            (base - 99.5).abs() < 1e-6,
            "zero-shift row must match base, got {base}"
        );
        assert!((rows[1]["delta_clean"].as_f64().unwrap()).abs() < 1e-6);
    }
}

/// A scenario shifts the curve's continuous zero rates, so one curve's scenario prices do not
/// depend on how its rates are quoted. They shifted the rates in their own compounding.
#[test]
fn a_scenario_does_not_depend_on_how_its_curve_is_quoted() {
    let bond = unsafe { build_handle(fixed_rate_5pct()) };
    let growth: f64 = 1.0 + 0.05 / 2.0;
    let quotings = [
        ("Continuous", 2.0 * growth.ln()),
        ("SemiAnnual", 0.05),
        ("Annual", growth * growth - 1.0),
    ];
    let scenarios = json!([
        {"bumps": [{"kind": "parallel", "shift_bps": 50.0}]},
        {"bumps": [{"kind": "key_rate", "tenor": 5.0, "shift_bps": 25.0}]},
        {"bumps": [{"kind": "steepener", "short_shift_bps": 25.0, "long_shift_bps": 25.0, "pivot_tenor": 5.0}]}
    ]);
    let prices = quotings.map(|(compounding, rate)| {
        let curve = unsafe {
            build_curve(json!({
                "type": "discrete",
                "ref_date": "2025-01-15",
                "tenors": [0.5, 1.0, 2.0, 5.0, 10.0, 30.0],
                "values": [rate, rate, rate, rate, rate, rate],
                "value_kind": "zero_rate",
                "interpolation": "linear",
                "day_count": "Act365Fixed",
                "compounding": compounding
            }))
        };
        let result = ok_result(
            convex_ffi::convex_scenario,
            &json!({
                "bond": bond,
                "curve": curve,
                "settlement": "2025-04-15",
                "mark": "99.5C",
                "scenarios": scenarios
            }),
        );
        result["rows"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["dirty_price"].as_f64().unwrap())
            .collect::<Vec<_>>()
    });
    for (quoting, other) in quotings.iter().zip(&prices).skip(1) {
        for (expected, price) in prices[0].iter().zip(other) {
            assert!(
                (price / expected - 1.0).abs() < 1e-12,
                "{quoting:?}: {price} against {expected}"
            );
        }
    }
}

// A G-spread mark must price against the supplied government curve, not the
// spot curve (the quote's benchmark is the govt curve).
// CX.YAS backing verb: one call returns yields, spreads, risk and invoice.
#[test]
fn yas_returns_supported_analysis_in_one_call() {
    unsafe {
        let h = build_handle(fixed_rate_5pct());
        let curve_spec = json!({
            "type": "discrete",
            "name": uid("YASCRV."),
            "ref_date": "2025-01-15",
            "tenors": [0.25, 0.5, 1.0, 2.0, 5.0, 10.0, 30.0],
            "values": [0.040, 0.040, 0.041, 0.042, 0.043, 0.044, 0.045],
            "value_kind": "zero_rate",
            "interpolation": "linear",
            "day_count": "Act365Fixed",
            "compounding": "Continuous"
        });
        let cs = CString::new(curve_spec.to_string()).unwrap();
        let ch = convex_ffi::convex_curve_from_json(cs.as_ptr());
        assert_ne!(ch, convex_ffi::INVALID_HANDLE);

        let req = json!({
            "bond": h,
            "settlement": "2025-04-15",
            "mark": "99.5C",
            "curve": ch
        })
        .to_string();
        let resp = rpc(convex_ffi::convex_yas, &req);
        assert_eq!(resp["ok"], "true", "resp: {resp}");
        let r = &resp["result"];
        assert!((r["clean_price"].as_f64().unwrap() - 99.5).abs() < 1e-9);
        let ytm = r["ytm_pct"].as_f64().unwrap();
        assert!(ytm > 4.0 && ytm < 6.5, "ytm_pct = {ytm}");
        assert!(r["z_spread_bps"].as_f64().unwrap().is_finite());
        for field in ["g_spread_bps", "benchmark_spread_bps", "benchmark_tenor"] {
            assert!(r.get(field).is_none(), "removed proxy emitted: {field}");
        }
        assert!(r["modified_duration"].as_f64().unwrap() > 0.0);
        assert!(r["dv01_per_100"].as_f64().unwrap() > 0.0);
        assert!(r["settlement_amount"].as_f64().unwrap() > 0.0);
    }
}

/// The YAS analysis of the bond `spec` at a clean price per 100 of original face.
unsafe fn yas(spec: Value, settlement: &str, clean_price: f64) -> Value {
    let request = json!({
        "bond": build_handle(spec),
        "settlement": settlement,
        "mark": format!("{clean_price}C"),
        "curve": build_curve(flat_curve(0.04)),
    });
    let response = rpc(convex_ffi::convex_yas, &request.to_string());
    assert_eq!(response["ok"], "true", "{response}");
    response["result"].clone()
}

#[test]
fn a_yas_analysis_per_100_does_not_depend_on_the_face() {
    let of_face = |face: u32| {
        let mut spec = fixed_rate_5pct();
        spec["face_value"] = json!(face);
        unsafe { yas(spec, "2025-04-15", 99.5) }
    };
    let (of_100, of_1000) = (of_face(100), of_face(1000));
    for field in [
        "ytm_pct",
        "current_yield_pct",
        "simple_yield_pct",
        "z_spread_bps",
        "modified_duration",
        "dv01_per_100",
    ] {
        assert_eq!(of_100[field], of_1000[field], "{field}");
    }
}

#[test]
fn a_partly_repaid_sinking_fund_at_par_yields_its_coupon() {
    // 20 of 100 sank in January 2031, so par is 80 per 100 of original face.
    let result = unsafe { yas(sinking_fund_10y(), "2031-06-16", 80.0) };
    for field in ["current_yield_pct", "simple_yield_pct"] {
        let yield_pct = result[field].as_f64().unwrap();
        assert!((yield_pct - 5.0).abs() < 1e-12, "{field} {yield_pct}");
    }
}

// Ticker-style referencing: a request may name a bond by CUSIP (or a curve by
// its name) instead of a numeric handle; dispatch resolves it via the alias
// table. Unknown names come back as invalid_handle.
#[test]
fn requests_resolve_ticker_references() {
    unsafe {
        let cusip = uid("TCK");
        let curve_name = uid("CRV.");
        let bond = json!({
            "type": "fixed_rate",
            "cusip": cusip,
            "registry_key": uid("cell"),
            "coupon_rate": 0.05,
            "frequency": "SemiAnnual",
            "maturity": "2035-01-15",
            "issue": "2025-01-15",
            "day_count": "Thirty360US",
            "currency": "USD",
            "face_value": 100
        });
        let _bh = build_handle(bond);
        let curve_spec = json!({
            "type": "discrete",
            "name": curve_name,
            "registry_key": uid("cell"),
            "ref_date": "2025-01-15",
            "tenors": [0.5, 1.0, 5.0, 10.0, 30.0],
            "values": [0.04, 0.04, 0.04, 0.04, 0.04],
            "value_kind": "zero_rate",
            "interpolation": "linear",
            "day_count": "Act365Fixed",
            "compounding": "Continuous"
        });
        let cs = CString::new(curve_spec.to_string()).unwrap();
        let ch = convex_ffi::convex_curve_from_json(cs.as_ptr());
        assert_ne!(ch, convex_ffi::INVALID_HANDLE);

        // Price by CUSIP string instead of a handle.
        let req = json!({
            "bond": cusip,
            "settlement": "2025-04-15",
            "mark": "99.5C"
        })
        .to_string();
        let resp = rpc(convex_ffi::convex_price, &req);
        assert_eq!(resp["ok"], "true", "resp: {resp}");

        // Spread with both references as strings.
        let req = json!({
            "bond": cusip,
            "curve": curve_name,
            "settlement": "2025-04-15",
            "mark": "99.5C",
            "spread_type": "ZSpread"
        })
        .to_string();
        let resp = rpc(convex_ffi::convex_spread, &req);
        assert_eq!(resp["ok"], "true", "resp: {resp}");

        // Unknown ticker → invalid_handle.
        let req = json!({
            "bond": "NO_SUCH_BOND_XYZ",
            "settlement": "2025-04-15",
            "mark": "99.5C"
        })
        .to_string();
        let resp = rpc(convex_ffi::convex_price, &req);
        assert_eq!(resp["ok"], "false");
        assert_eq!(resp["error"]["code"], "invalid_handle");
    }
}

// Field order must not affect the idempotency hash: the content hash is over
// the canonicalized (key-sorted) JSON value, not the raw request bytes. Send
// raw strings straight to the FFI so no client-side re-serialization hides
// an ordering bug.
#[test]
fn idempotency_hash_ignores_json_field_order() {
    unsafe {
        let key = uid("cell");
        let spec_a = format!(
            "{{\"type\":\"fixed_rate\",\"registry_key\":\"{key}\",\"coupon_rate\":0.05,\
             \"frequency\":\"SemiAnnual\",\"maturity\":\"2035-01-15\",\"issue\":\"2025-01-15\",\
             \"day_count\":\"Thirty360US\",\"currency\":\"USD\",\"face_value\":100.0}}"
        );
        let spec_b = format!(
            "{{\"face_value\":100.0,\"currency\":\"USD\",\"day_count\":\"Thirty360US\",\
             \"issue\":\"2025-01-15\",\"maturity\":\"2035-01-15\",\"frequency\":\"SemiAnnual\",\
             \"coupon_rate\":0.05,\"registry_key\":\"{key}\",\"type\":\"fixed_rate\"}}"
        );
        let a = CString::new(spec_a).unwrap();
        let b = CString::new(spec_b).unwrap();
        let h1 = convex_ffi::convex_bond_from_json(a.as_ptr());
        let h2 = convex_ffi::convex_bond_from_json(b.as_ptr());
        assert_ne!(h1, convex_ffi::INVALID_HANDLE);
        assert_eq!(h1, h2, "reordered fields must hash identically");
        convex_ffi::convex_release(h1);
    }
}

/// A request that fails to decode names the field refused, as a dotted path. Within a scenario
/// bump, whose `kind` chooses its fields, the path stops at the bump.
#[test]
fn a_request_that_fails_to_decode_names_the_field() {
    let (bond, curve) = unsafe {
        (
            build_handle(fixed_rate_5pct()),
            build_curve(flat_curve(0.04)),
        )
    };
    let position = unsafe { build_position_profile() };
    let mut bad_bucket = position.clone();
    bad_bucket["key_rate_buckets"][1]["tenor_years"] = json!("x");
    let mut no_dv01 = position.clone();
    no_dv01.as_object_mut().unwrap().remove("dv01");
    let scenario = |bump: Value| {
        json!({
            "bond": bond,
            "curve": curve,
            "settlement": "2025-04-15",
            "mark": "99.5C",
            "scenarios": [{"bumps": [bump]}]
        })
    };
    let refusals: [(Entry, Value, &str); 7] = [
        (
            convex_ffi::convex_risk,
            json!({"bond": bond, "settlement": "2025-04-15", "mark": "99.5C", "spot": 1}),
            "spot",
        ),
        (
            convex_ffi::convex_risk,
            json!({"bond": bond, "mark": "99.5C"}),
            "settlement",
        ),
        (
            convex_ffi::convex_risk,
            json!({"bond": bond, "settlement": 5, "mark": "99.5C"}),
            "settlement",
        ),
        (
            convex_ffi::convex_hedge,
            key_rate_futures_request(&bad_bucket, curve),
            "position.key_rate_buckets.tenor_years",
        ),
        (
            convex_ffi::convex_hedge,
            key_rate_futures_request(&no_dv01, curve),
            "position.dv01",
        ),
        (
            convex_ffi::convex_scenario,
            scenario(json!({"kind": "twist", "shift_bps": 1})),
            "scenarios.bumps.kind",
        ),
        (
            convex_ffi::convex_scenario,
            scenario(json!({"kind": "parallel", "shift_bps": "x"})),
            "scenarios.bumps",
        ),
    ];
    for (entry, request, field) in refusals {
        assert_refused(unsafe { rpc(entry, &request.to_string()) }, field);
    }

    let mut no_dv01_proposal = json!({"position": position, "proposals": [{}]});
    no_dv01_proposal["position"]
        .as_object_mut()
        .unwrap()
        .remove("dv01");
    assert_refused(
        unsafe { rpc(convex_ffi::convex_compare, &no_dv01_proposal.to_string()) },
        "position.dv01",
    );
    let compare = json!({"position": position, "proposals": []}).to_string();
    for malformed in [&compare[..compare.len() - 1], &format!("{compare} 1")] {
        let response = unsafe { rpc(convex_ffi::convex_compare, malformed) };
        assert_eq!(response["error"]["code"], "invalid_input", "{response}");
    }
}
