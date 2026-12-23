//! The cross-currency reference pack, `tests/scripts/cross_currency_reference.py`, and the
//! curves, calendars and terms built from it, beside the swap test support. Shared by the
//! pricing and calibration tests; no production code imports this.
#![allow(dead_code)]
use super::support::{bindings, d, Holidays};
use convex_core::calendars::{BusinessDayConvention, Calendar};
use convex_core::Date;
use convex_curves::contracts::{build_curve_set, CurveRecipe, CurveSet};
use convex_rates::basis::{BasisLegCalendars, BasisSwapCalendars};
use convex_rates::cross_currency::{CrossCurrencyBasisSwapTerms, FxForwardTerms, FxSpot};
use convex_rates::{
    CalendarBinding, FloatingLegTerms, LegCalendarPins, LegCalendars, ReferencePin, SwapCalendars,
    SwapTerms,
};
use serde_json::{json, Value};
use std::collections::BTreeMap;

pub fn reference() -> Value {
    serde_json::from_str(include_str!("../fixtures/cross-currency.json")).unwrap()
}

pub fn text<'a>(row: &'a Value, key: &str) -> &'a str {
    row[key].as_str().unwrap()
}

pub fn number(row: &Value, key: &str) -> f64 {
    text(row, key).parse().unwrap()
}

pub fn row<'a>(pack: &'a Value, table: &str, id: &str) -> &'a Value {
    pack[table]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"] == id)
        .unwrap()
}

/// Each currency's holidays, and each pair's joint calendar under the pin `BASE-QUOTE`.
pub struct Calendars(BTreeMap<String, Holidays>);

impl Calendars {
    pub fn new(pack: &Value) -> Self {
        let holidays = |currencies: &[&str]| {
            Holidays(
                currencies
                    .iter()
                    .flat_map(|c| pack["holidays"][c].as_array().unwrap())
                    .map(|day| d(day.as_str().unwrap()))
                    .collect(),
            )
        };
        let mut calendars = BTreeMap::new();
        for c in ["USD", "EUR", "JPY"] {
            calendars.insert(c.to_string(), holidays(&[c]));
        }
        for pair in ["EURUSD", "USDJPY"] {
            let [base, quote] = currencies(pair);
            calendars.insert(joint_pin(pair), holidays(&[base, quote]));
        }
        Self(calendars)
    }

    pub fn get(&self, pin: &str) -> &Holidays {
        &self.0[pin]
    }

    fn binding<'a>(&'a self, pin: &'a ReferencePin) -> CalendarBinding<'a> {
        CalendarBinding {
            pin,
            calendar: self.get(pin.id.as_str()),
        }
    }

    fn pins<'a>(&'a self, pins: &'a LegCalendarPins) -> LegCalendars<'a> {
        LegCalendars {
            accrual: self.binding(&pins.accrual),
            payment: self.binding(&pins.payment),
        }
    }

    pub fn floating<'a>(&'a self, terms: &'a FloatingLegTerms) -> BasisLegCalendars<'a> {
        let FloatingLegTerms::Overnight(overnight) = terms else {
            panic!("overnight legs only");
        };
        BasisLegCalendars {
            leg: self.pins(&terms.leg().calendars),
            reset: None,
            fixing: None,
            observation: Some(self.binding(&overnight.observation_calendar)),
        }
    }

    pub fn cross_currency<'a>(
        &'a self,
        terms: &'a CrossCurrencyBasisSwapTerms,
    ) -> BasisSwapCalendars<'a> {
        BasisSwapCalendars {
            pay: self.floating(&terms.pay.floating),
            receive: self.floating(&terms.receive.floating),
        }
    }

    pub fn swap<'a>(&'a self, terms: &'a SwapTerms) -> SwapCalendars<'a> {
        bindings(terms, &self.0)
    }
}

pub fn currencies(pair: &str) -> [&str; 2] {
    [&pair[..3], &pair[3..]]
}

pub fn joint_pin(pair: &str) -> String {
    currencies(pair).join("-")
}

/// A supplied curve of continuous zeros, linear on ACT/365F.
pub fn zero_curve(id: &str, currency: &str, role: Value, valuation: &str, nodes: Value) -> Value {
    json!({
        "key": { "id": id, "version": "v1" }, "role": role, "currency": currency,
        "reference_date": valuation, "time_basis": "Act365Fixed",
        "representation": { "ZeroRates": { "compounding": "Continuous" } },
        "interpolation": "Linear", "extrapolation": "None", "dependencies": [],
        "calibration": "Direct",
        "source": { "Nodes": nodes.as_array().unwrap().iter().map(|node| json!({
            "pillar": { "Date": node[0] },
            "quote": { "value": node[1].as_f64().unwrap_or_else(|| node[1].as_str().unwrap().parse().unwrap()),
                       "unit": "DecimalRate" },
        })).collect::<Vec<_>>() },
    })
}

pub fn discount(collateral: &str) -> Value {
    json!({ "kind": "Discount", "collateral_currency": collateral })
}

pub fn projection(index: &str) -> Value {
    json!({ "kind": "Projection", "index_id": index })
}

/// Every reference curve; an overnight index projecting on its discount curve has its own copy.
pub fn market_recipes(pack: &Value, valuation: &str) -> Vec<Value> {
    let market = pack["markets"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["valuation_date"] == valuation)
        .unwrap();
    let curve = |id: &str, nodes: &str, currency: &str, role: Value| {
        zero_curve(
            id,
            currency,
            role,
            valuation,
            market["curves"][nodes].clone(),
        )
    };
    vec![
        curve("usd_ois", "usd_ois", "USD", discount("USD")),
        curve("usd_ois.sofr", "usd_ois", "USD", projection("USD.SOFR")),
        curve(
            "sofr_projection",
            "sofr_projection",
            "USD",
            projection("USD.SOFR"),
        ),
        curve("eur_ois", "eur_ois", "EUR", projection("EUR.ESTR")),
        curve("eur_usd", "eur_usd", "EUR", discount("USD")),
        curve("jpy_ois", "jpy_ois", "JPY", projection("JPY.TONA")),
        curve("jpy_usd", "jpy_usd", "JPY", discount("USD")),
    ]
}

pub fn build_curves(recipes: Vec<Value>, supplied: &CurveSet) -> CurveSet {
    let recipes: Vec<CurveRecipe> = serde_json::from_value(Value::Array(recipes)).unwrap();
    build_curve_set(&recipes, supplied).unwrap().curves
}

pub fn curves(pack: &Value, valuation: &str) -> CurveSet {
    build_curves(market_recipes(pack, valuation), &CurveSet::new())
}

/// One value over a leg's adjusted accrual dates, its start and its end.
fn span([start, end]: [Date; 2], value: &str) -> Value {
    json!([{ "start": start, "end": end, "value": value }])
}

/// The unadjusted end a whole number of years after `start`.
fn years_after(start: Date, years: i64) -> Date {
    start.add_months(12 * years as i32).unwrap()
}

/// The fields of the leg both swap kinds share, and its adjusted accrual start and end: rolled
/// back from the unadjusted end with a short first period, Modified Following, paid the lag
/// after each end.
fn leg_terms(
    calendar: &str,
    calendars: &Calendars,
    start: Date,
    end: Date,
    frequency_months: u64,
    payment_lag: u64,
    day_count: &str,
) -> (Value, [Date; 2]) {
    let accrual = [start, end].map(|day| {
        calendars
            .get(calendar)
            .adjust(day, BusinessDayConvention::ModifiedFollowing)
            .unwrap()
    });
    let pin = json!({ "id": calendar, "version": 1 });
    let leg = json!({
        "schedule": {
            "start_date": start, "end_date": end,
            "frequency": match frequency_months { 12 => "Annual", _ => "Quarterly" },
            "stub_type": "ShortFirst", "end_of_month": false,
            "first_regular_date": null, "penultimate_date": null,
        },
        "dates": {
            "accrual_adjustment": "ModifiedFollowing", "payment_adjustment": "Following",
            "payment_delay": { "BusinessDays": payment_lag },
            "fixing_offset": null, "observation_offset": null, "ex_coupon": null,
        },
        "calendars": { "accrual": pin, "payment": pin },
        "day_count": day_count,
        "notionals": span(accrual, "1000000"),
        "rounding": "Unrounded", "negative_coupons": "Allow",
    });
    (leg, accrual)
}

fn day_count(pack: &Value, index: &str) -> &'static str {
    match text(&pack["indices"][index], "day_count") {
        "ACT/360" => "Act360",
        _ => "Act365Fixed",
    }
}

/// An overnight floating leg on an index, compounded in arrears with no lookback.
#[allow(clippy::too_many_arguments)]
pub fn overnight_leg(
    pack: &Value,
    calendars: &Calendars,
    calendar: &str,
    index: &str,
    projection_curve: &str,
    start: Date,
    end: Date,
    frequency_months: u64,
    payment_lag: u64,
) -> Value {
    let (leg, accrual) = leg_terms(
        calendar,
        calendars,
        start,
        end,
        frequency_months,
        payment_lag,
        day_count(pack, index),
    );
    json!({
        "kind": "overnight",
        "leg": leg,
        "index_id": index,
        "observation_calendar": { "id": text(&pack["indices"][index], "currency"), "version": 1 },
        "convention": {
            "lookback_business_days": 0, "observation_shift": false, "lockout_business_days": 0,
        },
        "profiles": { "spreads": span(accrual, "0"), "gearings": span(accrual, "1") },
        "projection_curve": { "id": projection_curve, "version": "v1" },
        "fixing_policy": { "unpublished": "Forecast", "final_only": true },
    })
}

/// A case of the pack's shape, for a whole number of years from spot: `spot_date`,
/// `tenor_years` and what [`swap_terms_between`] reads.
pub fn swap_terms(
    pack: &Value,
    calendars: &Calendars,
    case: &Value,
) -> CrossCurrencyBasisSwapTerms {
    let start = d(text(case, "spot_date"));
    let end = years_after(start, case["tenor_years"].as_i64().unwrap());
    swap_terms_between(pack, calendars, case, start, end)
}

/// The curve a leg's index projects on, from its `projection_curve`: a USD index projecting on
/// `usd_ois` reads its own copy.
pub fn projection_curve(leg: &Value) -> &str {
    match text(leg, "projection_curve") {
        "usd_ois" => "usd_ois.sofr",
        other => other,
    }
}

/// The curve a single-currency swap's cash is discounted on, from its `discount_curve`: a EUR
/// or JPY overnight curve's copy in [`recipes_with_own_discounts`].
pub fn own_discount_curve(swap: &Value) -> String {
    match text(swap, "discount_curve") {
        "usd_ois" => "usd_ois".to_owned(),
        other => format!("{other}.discount"),
    }
}

/// [`market_recipes`], with the EUR and JPY overnight curves as discount curves of their own
/// currency too.
pub fn recipes_with_own_discounts(pack: &Value, valuation: &str) -> Vec<Value> {
    let mut recipes = market_recipes(pack, valuation);
    for (curve, currency) in [("eur_ois", "EUR"), ("jpy_ois", "JPY")] {
        let mut own = recipes
            .iter()
            .find(|recipe| recipe["key"]["id"] == curve)
            .unwrap()
            .clone();
        own["key"]["id"] = json!(format!("{curve}.discount"));
        own["role"] = discount(currency);
        recipes.push(own);
    }
    recipes
}

/// A swap between two unadjusted dates, from a case's `pair`, `frequency_months`,
/// `payment_lag`, `quoted_leg` (a currency), `usd_notional` and, per currency, the leg's
/// `index`, `discount_curve` and `projection_curve`. The quoted leg is paid, as a basis is
/// paid over the other leg's index.
pub fn swap_terms_between(
    pack: &Value,
    calendars: &Calendars,
    case: &Value,
    start: Date,
    end: Date,
) -> CrossCurrencyBasisSwapTerms {
    let pair = text(case, "pair");
    let quoted = text(case, "quoted_leg");
    let [a, b] = currencies(pair);
    let other = if quoted == a { b } else { a };
    let leg = |currency: &str| {
        let spec = &case["legs"][currency];
        json!({
            "currency": currency,
            "floating": overnight_leg(
                pack, calendars, &joint_pin(pair), text(spec, "index"), projection_curve(spec), start, end,
                case["frequency_months"].as_u64().unwrap(), case["payment_lag"].as_u64().unwrap(),
            ),
            "discount_curve": { "id": text(spec, "discount_curve"), "version": "v1" },
            "notional": if currency == "USD" { text(case, "usd_notional") } else { "constant" },
        })
    };
    serde_json::from_value(json!({
        "schema_version": 1, "trade_id": case["id"], "version": 1,
        "effective_date": start,
        "maturity_date": end,
        "pay": leg(quoted),
        "receive": leg(other),
        "collateral": { "agreement": { "id": "CSA", "version": 1 }, "currency": "USD" },
    }))
    .unwrap()
}

/// A currency's overnight index swap: its index, curves and payment lag.
pub struct OvernightSwap<'a> {
    pub currency: &'a str,
    pub index: &'a str,
    pub discount_curve: &'a str,
    pub projection_curve: &'a str,
    pub payment_lag: u64,
}

/// A USD SOFR OIS at a fixed rate, discounted on `usd_ois` and projected on its own view.
pub fn ois_terms(
    pack: &Value,
    calendars: &Calendars,
    id: &str,
    start: Date,
    years: i64,
    rate: &str,
) -> SwapTerms {
    let sofr = OvernightSwap {
        currency: "USD",
        index: "USD.SOFR",
        discount_curve: "usd_ois",
        projection_curve: "usd_ois.sofr",
        payment_lag: 2,
    };
    let end = years_after(start, years);
    overnight_swap_terms(pack, calendars, id, &sofr, start, end, rate)
}

/// An overnight index swap between two unadjusted dates, both legs annual on its currency's
/// calendar and its index's day count.
pub fn overnight_swap_terms(
    pack: &Value,
    calendars: &Calendars,
    id: &str,
    swap: &OvernightSwap<'_>,
    start: Date,
    end: Date,
    rate: &str,
) -> SwapTerms {
    let currency = swap.currency;
    let (fixed, accrual) = leg_terms(
        currency,
        calendars,
        start,
        end,
        12,
        swap.payment_lag,
        day_count(pack, swap.index),
    );
    serde_json::from_value(json!({
        "schema_version": 1, "trade_id": id, "version": 1, "currency": currency,
        "side": "PayFixed", "effective_date": start, "maturity_date": end,
        "fixed": { "leg": fixed, "rates": span(accrual, rate) },
        "floating": overnight_leg(
            pack, calendars, currency, swap.index, swap.projection_curve, start, end, 12,
            swap.payment_lag,
        ),
        "collateral": {
            "agreement": { "id": "CSA", "version": 1 }, "currency": currency,
            "discount_curve": { "id": swap.discount_curve, "version": "v1" },
        },
    }))
    .unwrap()
}

/// An FX forward row's terms and spot, each currency discounted under USD collateral.
pub fn forward_terms(row: &Value) -> (FxForwardTerms, FxSpot) {
    let [base, quote] = currencies(text(row, "pair"));
    let curve = |c: &str| match c {
        "USD" => "usd_ois",
        "EUR" => "eur_usd",
        _ => "jpy_usd",
    };
    let terms = serde_json::from_value(json!({
        "base": base, "quote": quote,
        "spot_date": row["spot_date"], "delivery_date": row["delivery_date"],
        "points_scale": text(row, "points_scale").parse::<u32>().unwrap(),
        "base_discount_curve": { "id": curve(base), "version": "v1" },
        "quote_discount_curve": { "id": curve(quote), "version": "v1" },
    }))
    .unwrap();
    let spot = serde_json::from_value(json!({
        "base": base, "quote": quote, "rate": number(row, "spot"),
    }))
    .unwrap();
    (terms, spot)
}
