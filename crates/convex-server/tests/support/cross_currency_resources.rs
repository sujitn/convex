//! A EUR discount curve under USD collateral as reference master changes, and a day's quotes
//! for it: the USD and €STR OIS curves at 1, 2 and 5 years with their overnight projections,
//! and the EUR curve fitted from the EURUSD spot, two FX forwards and two resetting
//! €STR/SOFR basis swaps.
use crate::live_server::master_change as change;
use convex_engine::ports::reference_master::SUPPORTED_BOND_CALENDAR_RULES;
use serde_json::{json, Value};

/// The EURUSD spot's key.
pub const FX_SPOT: &str = "fx_spot:EURUSD";

/// The EUR curve under USD collateral.
pub const EUR_UNDER_USD: &str = "D.EURUSD";

/// The day's quotes of every key the group reads: each key, its mid and its unit.
const QUOTES: [(&str, &str, &str); 11] = [
    ("ois:USD.SOFR:1Y", "0.034", "decimal_rate"),
    ("ois:USD.SOFR:2Y", "0.034", "decimal_rate"),
    ("ois:USD.SOFR:5Y", "0.034", "decimal_rate"),
    ("ois:EUR.ESTR:1Y", "0.02", "decimal_rate"),
    ("ois:EUR.ESTR:2Y", "0.02", "decimal_rate"),
    ("ois:EUR.ESTR:5Y", "0.02", "decimal_rate"),
    (FX_SPOT, "1.10", "exchange_rate"),
    ("fx_points:EURUSD:6M", "70", "forward_points"),
    ("fx_points:EURUSD:1Y", "140", "forward_points"),
    (
        "xccy_basis:EURUSD/EUR.ESTR:2Y",
        "-10",
        "spread_basis_points",
    ),
    (
        "xccy_basis:EURUSD/EUR.ESTR:5Y",
        "-12",
        "spread_basis_points",
    ),
];

/// [`QUOTES`], with the FX spot at `spot`.
pub fn quotes_with_spot(spot: &'static str) -> Vec<(&'static str, &'static str, &'static str)> {
    QUOTES
        .iter()
        .map(|&(key, mid, unit)| (key, if key == FX_SPOT { spot } else { mid }, unit))
        .collect()
}

const OIS_YEARS: [u32; 3] = [1, 2, 5];

pub(crate) fn pin(id: &str) -> Value {
    json!({"id": id, "version": 1})
}

pub(crate) fn leg(rate: Value, frequency: &str, calendar: &str, payment_lag: u32) -> Value {
    json!({
        "rate": rate, "frequency": frequency, "day_count": "Act360",
        "business_day_convention": "ModifiedFollowing", "calendar": calendar,
        "payment_lag_business_days": payment_lag,
        "end_of_month": false, "stub": "short_first",
    })
}

pub(crate) fn floating(rate_index_id: &str) -> Value {
    json!({"kind": "floating", "rate_index": pin(rate_index_id)})
}

/// An overnight index of `currency` on `calendar`, its OIS convention, and its OIS at
/// [`OIS_YEARS`] bound to `source`.
pub(crate) fn overnight(
    rate_index_id: &str,
    currency: &str,
    calendar: &str,
    source: &str,
) -> Vec<Value> {
    let convention_id = format!("{rate_index_id}-OIS");
    let mut changes = vec![
        change(
            None,
            "rate_index",
            json!({
                "rate_index_id": rate_index_id, "index_id": rate_index_id, "currency": currency,
                "kind": "overnight", "fixing_source": "official-fixings", "calendar": calendar,
                "publication_lag_business_days": 1, "publication_utc_seconds": 0,
            }),
        ),
        change(
            None,
            "convention",
            json!({
                "convention_id": convention_id,
                "settings": {"rates": {"spot_lag_business_days": 2, "legs": [
                    leg(json!({"kind": "fixed"}), "Annual", calendar, 0),
                    leg(floating(rate_index_id), "Annual", calendar, 0),
                ]}},
            }),
        ),
    ];
    for years in OIS_YEARS {
        let key = format!("ois:{rate_index_id}:{years}Y");
        changes.push(observable(
            &key,
            json!({"kind": "ois", "rate_index_id": rate_index_id}),
            Some(json!({"kind": "spot", "tenor": {"Years": years}})),
            &convention_id,
            "decimal_rate",
        ));
        changes.push(binding(&key, source));
    }
    changes
}

pub(crate) fn observable(
    key: &str,
    kind: Value,
    schedule: Option<Value>,
    convention_id: &str,
    unit: &str,
) -> Value {
    let mut definition = json!({
        "market_data_key": key, "kind": kind, "convention": pin(convention_id),
        "unit": unit, "sides": "mid",
    });
    if let Some(schedule) = schedule {
        definition["schedule"] = schedule;
    }
    change(None, "observable", definition)
}

pub(crate) fn binding(key: &str, source: &str) -> Value {
    change(
        None,
        "source_binding",
        json!({
            "market_data_key": key, "source": source,
            "external": {"kind": "provider", "namespace": source, "value": key},
            "fields": {"mid": "MID"}, "scale": "1",
        }),
    )
}

/// A calibrated node of `key`; the FX spot takes no tolerance.
pub(crate) fn node(label: &str, key: &str) -> Value {
    let mut node = json!({
        "label": label, "market_data_key": key, "side": "mid",
        "date_rule": {"kind": "end_date"}, "required": true,
    });
    if key != FX_SPOT {
        node["tolerance"] = json!("0.0000001");
    }
    node
}

pub(crate) fn construction(role: Value, calibration: &str) -> Value {
    let mut construction = json!({
        "role": role, "time_basis": "Act365Fixed",
        "representation": {"ZeroRates": {"compounding": "Continuous"}},
        "interpolation": "Linear", "extrapolation": "Flat", "calibration": calibration,
    });
    if calibration == "Piecewise" {
        construction["fit"] = json!({"family": "rates",
            "bootstrap": {"lower_zero": -0.08, "upper_zero": 0.15, "max_iterations": 100},
            "overlap_policy": "Reject",
            "swaps": {"notional": "1000000", "side": "PayFixed", "rounding": "Unrounded",
                "negative_coupons": "Allow",
                "fixing_policy": {"unpublished": "Forecast", "final_only": true},
                "collateral_agreement": {"id": "CSA-USD", "version": 1}},
            "history": {"unpublished": "Forecast", "final_only": true, "on_payment": "Include"},
            "controls": {"jacobian_step": 1e-6, "minimum_singular_ratio": 1e-10,
                "svd_iterations": 1000}});
    }
    construction
}

/// An OIS discount curve of `currency`, collateralised in it and fitted to its index's OIS,
/// and that index's overnight projection.
pub(crate) fn ois_curves(
    discount_id: &str,
    projection_id: &str,
    rate_index_id: &str,
    currency: &str,
) -> Vec<Value> {
    let nodes: Vec<Value> = OIS_YEARS
        .iter()
        .map(|years| {
            node(
                &format!("{years}Y"),
                &format!("ois:{rate_index_id}:{years}Y"),
            )
        })
        .collect();
    vec![
        change(
            None,
            "curve_definition",
            json!({
                "curve_id": discount_id, "currency": currency, "form": {"kind": "calibrated"},
                "construction": construction(
                    json!({"kind": "Discount", "collateral_currency": currency}),
                    "Piecewise",
                ),
                "nodes": nodes, "depends_on": [],
            }),
        ),
        change(
            None,
            "curve_definition",
            json!({
                "curve_id": projection_id, "currency": currency,
                "form": {"kind": "overnight_projection", "discount": discount_id},
                "construction": construction(
                    json!({"kind": "Projection", "index_id": rate_index_id}),
                    "Direct",
                ),
                "nodes": [], "depends_on": [discount_id],
            }),
        ),
    ]
}

/// [`eur_under_usd_curves`] as group `group_id`.
pub fn eur_under_usd_resources(source: &str, group_id: &str, usd_discount_id: &str) -> Vec<Value> {
    let mut changes = eur_under_usd_curves(source, usd_discount_id);
    let curves = [usd_discount_id, "P.SOFR", "D.ESTR", "P.ESTR", EUR_UNDER_USD];
    changes.push(change(
        None,
        "curve_group",
        json!({"group_id": group_id, "curves": curves}),
    ));
    changes
}

/// The groups of [`linked_eur_under_usd_resources`].
pub const LINKED_GROUPS: [&str; 3] = ["USD", "EUR", "EURUSD"];

/// [`eur_under_usd_curves`] as [`LINKED_GROUPS`]: the USD curves, the €STR curves, and
/// [`EUR_UNDER_USD`] in a group that depends on both.
pub fn linked_eur_under_usd_resources(source: &str, usd_discount_id: &str) -> Vec<Value> {
    let mut changes = eur_under_usd_curves(source, usd_discount_id);
    let [usd, eur, under_usd] = LINKED_GROUPS;
    changes.extend(
        [
            json!({"group_id": usd, "curves": [usd_discount_id, "P.SOFR"]}),
            json!({"group_id": eur, "curves": ["D.ESTR", "P.ESTR"]}),
            json!({"group_id": under_usd, "curves": [EUR_UNDER_USD], "depends_on": [usd, eur]}),
        ]
        .map(|group| change(None, "curve_group", group)),
    );
    changes
}

/// Calendars USNY and TARGET, SOFR and €STR with their OIS, the EURUSD FX and basis swap
/// conventions and observables, each key bound to `source`, the USD OIS curve
/// `usd_discount_id`, both overnight projections, the €STR OIS curve and
/// [`EUR_UNDER_USD`].
fn eur_under_usd_curves(source: &str, usd_discount_id: &str) -> Vec<Value> {
    let mut changes = Vec::new();
    for (calendar_id, code) in [("USNY", "sifma"), ("TARGET", "target2")] {
        changes.push(change(
            None,
            "calendar",
            json!({
                "calendar_id": calendar_id, "code": code, "rule_version": SUPPORTED_BOND_CALENDAR_RULES,
                "coverage_from": "1900-01-01", "coverage_until": "2100-12-31",
            }),
        ));
    }
    changes.extend(overnight("USD.SOFR", "USD", "USNY", source));
    changes.extend(overnight("EUR.ESTR", "EUR", "TARGET", source));
    let resetting = |mut leg: Value| {
        leg["notional"] = json!("resets_to_fx_forward");
        leg
    };
    let pair = json!({"base": "EUR", "quote": "USD"});
    changes.push(change(
        None,
        "convention",
        json!({
            "convention_id": "EURUSD-FX",
            "settings": {"fx": {"pair": pair,
                "spot_lag_business_days": 2, "base_calendar": "TARGET",
                "quote_calendar": "USNY", "points_scale": 10000}},
        }),
    ));
    changes.push(change(
        None,
        "convention",
        json!({
            "convention_id": "EURUSD-XCCY",
            "settings": {"rates": {"spot_lag_business_days": 2, "legs": [
                leg(floating("EUR.ESTR"), "Quarterly", "USNY", 2),
                resetting(leg(floating("USD.SOFR"), "Quarterly", "USNY", 2)),
            ]}},
        }),
    ));
    let spot = |tenor: Value| Some(json!({"kind": "spot", "tenor": tenor}));
    changes.push(observable(
        FX_SPOT,
        json!({"kind": "fx_spot", "pair": pair}),
        None,
        "EURUSD-FX",
        "exchange_rate",
    ));
    for (key, tenor) in [
        ("fx_points:EURUSD:6M", json!({"Months": 6})),
        ("fx_points:EURUSD:1Y", json!({"Years": 1})),
    ] {
        changes.push(observable(
            key,
            json!({"kind": "fx_swap_points", "pair": pair}),
            spot(tenor),
            "EURUSD-FX",
            "forward_points",
        ));
    }
    for (key, years) in [
        ("xccy_basis:EURUSD/EUR.ESTR:2Y", 2),
        ("xccy_basis:EURUSD/EUR.ESTR:5Y", 5),
    ] {
        changes.push(observable(
            key,
            json!({"kind": "cross_currency_basis", "pair": pair, "rate_index_id": "EUR.ESTR"}),
            spot(json!({"Years": years})),
            "EURUSD-XCCY",
            "spread_basis_points",
        ));
    }
    for key in [
        FX_SPOT,
        "fx_points:EURUSD:6M",
        "fx_points:EURUSD:1Y",
        "xccy_basis:EURUSD/EUR.ESTR:2Y",
        "xccy_basis:EURUSD/EUR.ESTR:5Y",
    ] {
        changes.push(binding(key, source));
    }
    changes.extend(ois_curves(usd_discount_id, "P.SOFR", "USD.SOFR", "USD"));
    changes.extend(ois_curves("D.ESTR", "P.ESTR", "EUR.ESTR", "EUR"));
    let nodes = [
        node("SPOT", FX_SPOT),
        node("6M", "fx_points:EURUSD:6M"),
        node("1Y", "fx_points:EURUSD:1Y"),
        node("2Y", "xccy_basis:EURUSD/EUR.ESTR:2Y"),
        node("5Y", "xccy_basis:EURUSD/EUR.ESTR:5Y"),
    ];
    changes.push(change(
        None,
        "curve_definition",
        json!({
            "curve_id": EUR_UNDER_USD, "currency": "EUR", "form": {"kind": "calibrated"},
            "construction": construction(
                json!({"kind": "Discount", "collateral_currency": "USD"}),
                "Piecewise",
            ),
            "nodes": nodes, "depends_on": [usd_discount_id, "P.SOFR", "P.ESTR"],
        }),
    ));
    changes
}
