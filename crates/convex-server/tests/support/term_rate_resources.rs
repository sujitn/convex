//! A USD 3M curve whose swap pays first the day's own term rate, as reference master changes,
//! with the day's quotes and that rate's fixing. The rate is due from midnight UTC. Every day
//! is a business day of its calendar, so a suite builds the same curve on any day of the week.
use crate::cross_currency_resources::{
    binding, construction, floating, leg, node, observable, ois_curves, overnight,
};
use crate::live_server::master_change as change;
use convex_core::contracts::*;
use convex_engine::ports::fixing::{FixingKey, PublishedFixing};
use serde_json::{json, Value};

const TERM_RATE: &str = "USD.TERM3M";
const EVERY_DAY: &str = "EVERY-DAY";
const DEPOSIT: &str = "deposit:USD.TERM3M:3M";
const SWAP: &str = "swap:USD.TERM3M:2Y";

/// The day's quotes of every key the group reads.
pub const QUOTES: [(&str, &str); 5] = [
    ("ois:USD.SOFR:1Y", "0.034"),
    ("ois:USD.SOFR:2Y", "0.034"),
    ("ois:USD.SOFR:5Y", "0.034"),
    (DEPOSIT, "0.036"),
    (SWAP, "0.037"),
];

/// SOFR and the 3M term rate with their conventions and instruments, each key bound to
/// `source`, and group `group_id`: the SOFR OIS curve `discount_id`, its projection and the 3M
/// curve. The group projects the day's own term rate until its fixing is held.
pub fn term_rate_resources(source: &str, group_id: &str, discount_id: &str) -> Vec<Value> {
    let mut changes = vec![change(
        None,
        "calendar",
        json!({
            "calendar_id": EVERY_DAY, "weekend_days": [], "holidays": [],
            "coverage_from": "1950-01-01", "coverage_until": "2100-12-31",
        }),
    )];
    changes.extend(overnight("USD.SOFR", "USD", EVERY_DAY, source));
    changes.push(change(
        None,
        "rate_index",
        json!({
            "rate_index_id": TERM_RATE, "index_id": TERM_RATE, "currency": "USD",
            "kind": "term", "fixing_source": "official-fixings", "calendar": EVERY_DAY,
            "publication_lag_business_days": 0, "publication_utc_seconds": 0,
            "conventions": {"fixing_offset_business_days": -2, "projection_day_count": "Act360"},
        }),
    ));
    let fixed = |frequency| leg(json!({"kind": "fixed"}), frequency, EVERY_DAY, 0);
    let quarterly = leg(floating(TERM_RATE), "Quarterly", EVERY_DAY, 0);
    for (convention_id, legs) in [
        ("USD-3M-DEPOSIT", vec![fixed("Zero")]),
        ("USD-3M-IRS", vec![fixed("SemiAnnual"), quarterly]),
    ] {
        changes.push(change(
            None,
            "convention",
            json!({
                "convention_id": convention_id,
                "settings": {"rates": {"spot_lag_business_days": 2, "legs": legs}},
            }),
        ));
    }
    for (key, kind, tenor, convention_id) in [
        (DEPOSIT, "deposit", json!({"Months": 3}), "USD-3M-DEPOSIT"),
        (SWAP, "swap", json!({"Years": 2}), "USD-3M-IRS"),
    ] {
        changes.push(observable(
            key,
            json!({"kind": kind, "rate_index_id": TERM_RATE}),
            Some(json!({"kind": "spot", "tenor": tenor})),
            convention_id,
            "decimal_rate",
        ));
        changes.push(binding(key, source));
    }
    let mut term = construction(
        json!({"kind": "Projection", "index_id": TERM_RATE}),
        "Piecewise",
    );
    term["fit"]["swaps"]["term_resets"] = json!([{
        "rate_index_id": TERM_RATE, "tenor_months": 3, "rate_period": "ResetInterval",
        "reset_adjustment": "ModifiedFollowing", "fixing_adjustment": "Unadjusted",
        "index_end_of_month": false, "index_end_adjustment": "Unadjusted",
    }]);
    changes.extend(ois_curves(discount_id, "P.SOFR", "USD.SOFR", "USD"));
    changes.push(change(
        None,
        "curve_definition",
        json!({
            "curve_id": "P.3M", "currency": "USD", "form": {"kind": "calibrated"},
            "construction": term, "nodes": [node("3M", DEPOSIT), node("2Y", SWAP)],
            "depends_on": [discount_id],
        }),
    ));
    for change in &mut changes {
        if let Some(fit) = change.pointer_mut("/definition/definition/construction/fit") {
            fit["history"]["unpublished"] = json!("ForecastUntilHeld");
            fit["swaps"]["fixing_policy"]["unpublished"] = json!("ForecastUntilHeld");
        }
    }
    changes.push(change(
        None,
        "curve_group",
        json!({"group_id": group_id, "curves": [discount_id, "P.SOFR", "P.3M"]}),
    ));
    changes
}

/// The term rate of `date` at 3.61%, published and recorded now, as its route takes it.
pub fn published_rate(date: &str) -> Value {
    let now = UtcTimestamp::from_datetime(chrono::Utc::now()).unwrap();
    let fixing = PublishedFixing {
        schema_version: 1,
        key: FixingKey {
            index_id: IndexId::new(TERM_RATE).unwrap(),
            observation_date: BusinessDate::parse(date).unwrap(),
            source: SourceId::new("official-fixings").unwrap(),
        },
        version: Version::FIRST,
        rate: DecimalRate::new(ExactDecimal::parse("0.0361").unwrap()),
        published_at: now,
        recorded_at: now,
        is_preliminary: false,
        entitled: true,
        evidence_reference: "fixture".into(),
    };
    json!([fixing])
}
