//! US CPI as reference master changes: the index, its zero-coupon swap convention, a 5-year
//! swap, and a curve of the two. Its levels are committed as they are published.
#![allow(dead_code)] // Suites use different subsets of these fixtures.
use convex_ports::reference_master::SUPPORTED_BOND_CALENDAR_RULES;
use serde_json::{json, Value};

/// The key of the 5-year zero-coupon swap.
pub const CPI_5Y: &str = "inflation_zc:US.CPI:5Y";
/// The curve of CPI levels.
pub const CPI_CURVE: &str = "I.CPI";
/// Its curve group.
pub const CPI_GROUP: &str = "USD-CPI";

/// A change writing `definition` of `kind`, in force from the instant `from`.
fn change(kind: &str, from: &str, mut definition: Value) -> Value {
    definition["effective"] = json!({"from": from, "until": null});
    definition["provenance"] = json!({"source": "fixture", "evidence_reference": "cpi"});
    json!({"expected_version": null, "definition": {"kind": kind, "definition": definition}})
}

/// SIFMA's calendar, as `USNY`.
pub fn usny() -> Value {
    change(
        "calendar",
        "2025-01-01T00:00:00Z",
        json!({
            "calendar_id": "USNY", "code": "sifma", "rule_version": SUPPORTED_BOND_CALENDAR_RULES,
            "coverage_from": "1900-01-01", "coverage_until": "2100-12-31",
        }),
    )
}

/// The level of month `month` of `year`, published at the instant `published`.
pub fn cpi_level(year: i32, month: u32, level: &str, published: &str) -> Value {
    change(
        "inflation_index_level",
        published,
        json!({
            "index_id": "US.CPI", "month": {"year": year, "month": month}, "level": level,
            "base_period": "1982-84=100",
        }),
    )
}

/// The index, due by the 15th; its swap convention, two business days to spot on `USNY` and
/// a three-month lag read as `index_reading`; the 5-year swap, bound to `source`; the curve;
/// and its group.
pub fn cpi_resources(source: &str, index_reading: &str) -> Vec<Value> {
    [
        (
            "inflation_index",
            json!({
                "index_id": "US.CPI", "currency": "USD", "base_period": "1982-84=100",
                "publication_due_day": 15,
            }),
        ),
        (
            "convention",
            json!({
                "convention_id": "USD-CPI-ZC",
                "settings": {"inflation_swap": {
                    "index_id": "US.CPI", "spot_lag_business_days": 2, "calendar": "USNY",
                    "observation_lag_months": 3, "index_reading": index_reading}},
            }),
        ),
        (
            "observable",
            json!({
                "market_data_key": CPI_5Y,
                "kind": {"kind": "inflation_zero_coupon", "index_id": "US.CPI"},
                "schedule": {"kind": "spot", "tenor": {"Years": 5}},
                "convention": {"id": "USD-CPI-ZC", "version": 1},
                "unit": "decimal_rate", "sides": "mid",
            }),
        ),
        (
            "source_binding",
            json!({
                "market_data_key": CPI_5Y, "source": source,
                "external": {"kind": "provider", "namespace": source, "value": CPI_5Y},
                "fields": {"mid": "MID"}, "scale": "1",
            }),
        ),
        (
            "curve_definition",
            json!({
                "curve_id": CPI_CURVE, "currency": "USD",
                "form": {"kind": "zero_coupon_inflation_swaps"},
                "construction": {
                    "role": {"kind": "Inflation", "index_id": "US.CPI"},
                    "time_basis": "Act365Fixed", "representation": "IndexLevels",
                    "interpolation": "LogLinear", "extrapolation": "None",
                    "calibration": "Piecewise",
                },
                "nodes": [{
                    "label": "5Y", "market_data_key": CPI_5Y, "side": "mid",
                    "date_rule": {"kind": "end_date"}, "tolerance": "0.0000001",
                    "required": true,
                }],
                "depends_on": [],
            }),
        ),
        (
            "curve_group",
            json!({"group_id": CPI_GROUP, "curves": [CPI_CURVE]}),
        ),
    ]
    .map(|(kind, definition)| change(kind, "2025-01-01T00:00:00Z", definition))
    .into()
}
