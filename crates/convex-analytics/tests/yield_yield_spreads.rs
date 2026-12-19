//! Yield-yield asset swap spreads against the independent reference
//! `tests/scripts/yield_yield_reference.py`: first from the reference's own dated swap, then
//! from the swap `price_swap` values on the same terms, curves and fixings.
use convex_analytics::spreads::{DatedSwapRate, FixedLegPeriod, YieldYieldAssetSwap};
use convex_bonds::instruments::FixedRateBond;
use convex_bonds::traits::{Bond, BondAnalytics};
use convex_bonds::types::CalendarId;
use convex_core::calendars::{BusinessDayConvention, Calendar};
use convex_core::cashflows::{CashflowError, PaymentDateEntitlement};
use convex_core::contracts::{IndexId, UtcTimestamp};
use convex_core::daycounts::DayCountConvention;
use convex_core::fixings::{
    FixingContext, FixingObservation, FixingSeries, UnpublishedFixingPolicy,
};
use convex_core::types::{Date, Frequency, Price, Spread, SpreadType};
use convex_curves::contracts::{build_curve_set, CurveRecipe, CurveSet};
use convex_rates::pricing::{price_swap, SwapValuation, SwapValuationInputs};
use convex_rates::{
    CalendarBinding, CashflowContext, FloatingLegTerms, LegCalendarPins, LegCalendars,
    ReferencePin, SwapCalendars, SwapTerms,
};
use rust_decimal::{prelude::ToPrimitive, Decimal};
use rust_decimal_macros::dec;
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::str::FromStr;

/// A spread is published to 0.0001 bp, so it is within half of that of the reference.
const HALF_A_PUBLISHED_UNIT: Decimal = dec!(0.00005000001);

fn reference() -> Value {
    serde_json::from_str(include_str!("fixtures/yield-yield-spreads.json")).unwrap()
}

fn text<'a>(row: &'a Value, key: &str) -> &'a str {
    row[key].as_str().unwrap()
}

fn date(text: &str) -> Date {
    Date::parse(text).unwrap()
}

fn number(row: &Value, key: &str) -> f64 {
    text(row, key).parse().unwrap()
}

fn day_count(name: &str) -> DayCountConvention {
    match name {
        "30/360 US" => DayCountConvention::Thirty360US,
        "30E/360" => DayCountConvention::Thirty360E,
        "ACT/360" => DayCountConvention::Act360,
        "ACT/365F" => DayCountConvention::Act365Fixed,
        "ACT/ACT ICMA" => DayCountConvention::ActActIcma,
        other => panic!("{other}"),
    }
}

fn frequency(periods: u64) -> Frequency {
    match periods {
        1 => Frequency::Annual,
        2 => Frequency::SemiAnnual,
        other => panic!("{other}"),
    }
}

/// The case's bond, paying on its unadjusted coupon dates as the reference's does.
fn bond(case: &Value) -> FixedRateBond {
    let terms = &case["bond"];
    FixedRateBond::builder()
        .cusip_unchecked("YIELDYIELD")
        .coupon_rate(Decimal::from_str(text(case, "coupon_rate_paid")).unwrap())
        .issue_date(date(text(terms, "issue_date")))
        .maturity(date(text(terms, "maturity_date")))
        .us_corporate()
        .frequency(frequency(terms["frequency"].as_u64().unwrap()))
        .day_count(day_count(text(terms, "day_count")))
        .calendar(CalendarId::weekend_only())
        .business_day_convention(BusinessDayConvention::Unadjusted)
        .build()
        .unwrap()
}

fn clean_price(case: &Value) -> Price {
    let bond = bond(case);
    Price::new(
        Decimal::from_str(text(&case["bond"], "clean_price")).unwrap(),
        bond.currency(),
    )
}

/// The reference's own dated swap: its par rate on its fixed leg's adjusted dates.
fn reference_swap(case: &Value) -> DatedSwapRate {
    let settlement = date(text(case, "settlement"));
    let fixed_day_count = day_count(text(&case["swap"], "fixed_day_count")).to_day_count();
    let mut start = settlement;
    let periods = case["fixed_dates"]
        .as_array()
        .unwrap()
        .iter()
        .map(|end| {
            let end = date(end.as_str().unwrap());
            let period = FixedLegPeriod {
                accrual_end: end,
                year_fraction: fixed_day_count.year_fraction(start, end).to_f64().unwrap(),
            };
            start = end;
            period
        })
        .collect();
    DatedSwapRate::new(settlement, number(case, "par_rate"), periods).unwrap()
}

struct Holidays(BTreeSet<Date>);

impl Calendar for Holidays {
    fn name(&self) -> &'static str {
        "yield-yield reference calendar"
    }
    fn is_business_day(&self, at: Date) -> bool {
        !at.is_weekend() && !self.0.contains(&at)
    }
}

fn publication(_: &IndexId, at: Date) -> Result<UtcTimestamp, CashflowError> {
    Ok(serde_json::from_value(json!(format!("{at}T08:00:00Z"))).unwrap())
}

/// The case's swap as the reference describes it: from settlement to the bond's maturity,
/// rolled back from it with a short first period, each accrual date Modified Following and
/// each payment the lag after its adjusted end.
fn swap_terms(case: &Value) -> SwapTerms {
    let swap = &case["swap"];
    let currency = text(swap, "currency");
    let start = text(case, "settlement");
    let end = text(&case["bond"], "maturity_date");
    let calendar = json!({ "id": currency, "version": 1 });
    // Each profile covers the swap from its start to its adjusted end.
    let adjusted_end = case["fixed_dates"].as_array().unwrap().last().unwrap();
    let span = |value: &str| json!([{ "start": start, "end": adjusted_end, "value": value }]);
    let schedule = |periods: &str| {
        json!({
            "start_date": start, "end_date": end,
            "frequency": match periods { "1" => "Annual", _ => "SemiAnnual" },
            "stub_type": "ShortFirst", "end_of_month": false,
            "first_regular_date": null, "penultimate_date": null,
        })
    };
    let leg = |periods: &str, day_count: &str| {
        json!({
            "schedule": schedule(periods),
            "dates": {
                "accrual_adjustment": "ModifiedFollowing", "payment_adjustment": "Following",
                "payment_delay": { "BusinessDays": swap["payment_lag"] },
                "fixing_offset": null, "observation_offset": null, "ex_coupon": null,
            },
            "calendars": { "accrual": calendar, "payment": calendar },
            "day_count": match day_count {
                "ACT/360" => "Act360", "ACT/365F" => "Act365Fixed", _ => "Thirty360E",
            },
            "notionals": span("100"), "rounding": "Unrounded", "negative_coupons": "Allow",
        })
    };
    let periods = |key: &str| swap[key].to_string();
    let mut floating = json!({
        "leg": leg(&periods("floating_frequency"), text(swap, "floating_day_count")),
        "profiles": { "spreads": span("0"), "gearings": span("1") },
        "projection_curve": { "id": "PROJECTION", "version": "v1" },
        "fixing_policy": { "unpublished": "Forecast", "final_only": true },
    });
    let index_id = index_id(case);
    if text(swap, "kind") == "overnight" {
        floating["kind"] = json!("overnight");
        floating["index_id"] = json!(index_id);
        floating["observation_calendar"] = calendar.clone();
        floating["convention"] = json!({
            "lookback_business_days": 0, "observation_shift": false, "lockout_business_days": 0,
        });
    } else {
        let index_tenor = text(swap, "rate_period") == "index_tenor";
        floating["kind"] = json!("term");
        floating["resets"] = json!({
            "index_id": index_id, "tenor_months": swap["index_tenor_months"],
            "schedule": schedule(&periods("floating_frequency")),
            "reset_calendar": calendar, "reset_adjustment": "ModifiedFollowing",
            "fixing_calendar": calendar, "fixing_offset": { "BusinessDays": -2 },
            "fixing_adjustment": "Preceding",
            "rate_period": if index_tenor { "IndexTenor" } else { "ResetInterval" },
            "index_end_of_month": false,
            "index_end_adjustment": if index_tenor { "ModifiedFollowing" } else { "Unadjusted" },
            "projection_day_count": "Act360",
        });
    }
    serde_json::from_value(json!({
        "schema_version": 1, "trade_id": case["id"], "version": 1, "currency": currency,
        "side": "PayFixed", "effective_date": start, "maturity_date": end,
        "fixed": {
            "leg": leg(&periods("fixed_frequency"), text(swap, "fixed_day_count")),
            "rates": span("0.04"),
        },
        "floating": floating,
        "collateral": {
            "agreement": { "id": "CSA", "version": 1 }, "currency": currency,
            "discount_curve": { "id": "DISCOUNT", "version": "v1" },
        },
    }))
    .unwrap()
}

fn index_id(case: &Value) -> &'static str {
    match (text(&case["swap"], "currency"), text(&case["swap"], "kind")) {
        ("USD", _) => "USD.SOFR",
        ("GBP", _) => "GBP.SONIA",
        ("EUR", "overnight") => "EUR.ESTR",
        _ => "EUR.EURIBOR6M",
    }
}

fn curves(pack: &Value, case: &Value) -> CurveSet {
    let currency = text(&case["swap"], "currency");
    let recipe = |id: &str, role: Value, nodes: &Value| {
        json!({
            "key": { "id": id, "version": "v1" }, "role": role, "currency": currency,
            "reference_date": pack["valuation_date"], "time_basis": "Act365Fixed",
            "representation": { "ZeroRates": { "compounding": "Continuous" } },
            "interpolation": "Linear", "extrapolation": "None", "dependencies": [],
            "calibration": "Direct",
            "source": { "Nodes": nodes.as_array().unwrap().iter().map(|node| json!({
                "pillar": { "Date": node[0] },
                "quote": { "value": node[1].as_str().unwrap().parse::<f64>().unwrap(),
                           "unit": "DecimalRate" },
            })).collect::<Vec<_>>() },
        })
    };
    let recipes: Vec<CurveRecipe> = serde_json::from_value(json!([
        recipe(
            "DISCOUNT",
            json!({ "kind": "Discount", "collateral_currency": currency }),
            &pack["curves"]["discount"]
        ),
        recipe(
            "PROJECTION",
            json!({ "kind": "Projection", "index_id": index_id(case) }),
            &pack["curves"]["projection"]
        ),
    ]))
    .unwrap();
    build_curve_set(&recipes, &CurveSet::new()).unwrap().curves
}

/// The case's swap valued by `price_swap` on the reference's curves, holidays and fixings.
fn priced_swap(pack: &Value, case: &Value) -> SwapValuation {
    let terms = swap_terms(case);
    let currency = text(&case["swap"], "currency");
    let holidays = Holidays(
        pack["holidays"][currency]
            .as_array()
            .unwrap()
            .iter()
            .map(|day| date(day.as_str().unwrap()))
            .collect(),
    );
    fn bind<'a>(pin: &'a ReferencePin, holidays: &'a Holidays) -> CalendarBinding<'a> {
        CalendarBinding {
            pin,
            calendar: holidays,
        }
    }
    fn leg<'a>(pins: &'a LegCalendarPins, holidays: &'a Holidays) -> LegCalendars<'a> {
        LegCalendars {
            accrual: bind(&pins.accrual, holidays),
            payment: bind(&pins.payment, holidays),
        }
    }
    let (reset, fixing, observation) = match &terms.floating {
        FloatingLegTerms::Term(term) => (
            Some(bind(&term.resets.reset_calendar, &holidays)),
            Some(bind(&term.resets.fixing_calendar, &holidays)),
            None,
        ),
        FloatingLegTerms::Overnight(overnight) => (
            None,
            None,
            Some(bind(&overnight.observation_calendar, &holidays)),
        ),
    };
    let calendars = SwapCalendars {
        fixed: leg(&terms.fixed.leg.calendars, &holidays),
        floating: leg(&terms.floating.leg().calendars, &holidays),
        reset,
        fixing,
        observation,
    };
    let contract = terms.clone().build(&calendars).unwrap();
    let valuation = date(text(pack, "valuation_date"));
    let fixings = FixingSeries::new(
        case["fixings"]
            .as_object()
            .unwrap()
            .iter()
            .map(|(day, rate)| {
                serde_json::from_value::<FixingObservation>(json!({
                    "index_id": index_id(case), "observation_date": day, "rate": rate,
                    "published_at": format!("{day}T08:00:00Z"),
                    "known_at": format!("{day}T08:00:00Z"),
                    "revision": 1, "status": "Final", "source_id": "reference",
                }))
                .unwrap()
            })
            .collect(),
    )
    .unwrap();
    let context = CashflowContext {
        fixings: FixingContext {
            valuation_date: valuation,
            known_at: serde_json::from_value(json!(format!("{valuation}T23:59:59Z"))).unwrap(),
            unpublished: UnpublishedFixingPolicy::Forecast,
            final_only: true,
        },
        on_payment: PaymentDateEntitlement::Include,
    };
    let curves = curves(pack, case);
    let inputs = SwapValuationInputs {
        curves: &curves,
        fixings: &fixings,
    };
    price_swap(&contract, &inputs, context, publication).unwrap()
}

fn assert_spread(case: &Value, spread: Spread) {
    assert_eq!(spread.spread_type(), SpreadType::AssetSwapYieldYield);
    let expected = Decimal::from_str(text(case, "spread_bp")).unwrap();
    assert!(
        (spread.as_bps() - expected).abs() <= HALF_A_PUBLISHED_UNIT,
        "{}: {} bp, reference {expected} bp",
        text(case, "id"),
        spread.as_bps()
    );
}

#[test]
fn the_bond_yields_and_accrues_as_the_reference_does() {
    for case in reference()["cases"].as_array().unwrap() {
        let bond = bond(case);
        let settlement = date(text(case, "settlement"));
        let ytm = bond
            .yield_to_maturity(
                settlement,
                clean_price(case).as_percentage(),
                bond.frequency(),
            )
            .unwrap()
            .yield_value;
        assert!(
            (ytm - number(case, "bond_yield")).abs() < 1e-12,
            "{}",
            text(case, "id")
        );
        let accrued = bond
            .try_accrued_interest(settlement)
            .unwrap()
            .to_f64()
            .unwrap();
        assert!(
            (accrued - number(case, "accrued")).abs() < 1e-12,
            "{}",
            text(case, "id")
        );
    }
}

#[test]
fn every_case_matches_the_reference_on_its_own_dated_swap() {
    for case in reference()["cases"].as_array().unwrap() {
        let bond = bond(case);
        let settlement = date(text(case, "settlement"));
        let swap = reference_swap(case);
        let calculator = YieldYieldAssetSwap::new(&swap);
        let on_swap_basis = calculator
            .rate_on_swap_basis(&bond, number(case, "bond_yield"), settlement)
            .unwrap();
        assert!(
            (on_swap_basis - number(case, "yield_on_swap_basis")).abs() < 1e-13,
            "{}: {on_swap_basis}",
            text(case, "id")
        );
        assert_spread(
            case,
            calculator
                .calculate(&bond, clean_price(case), settlement)
                .unwrap(),
        );
    }
}

#[test]
fn every_case_matches_the_reference_on_the_swap_price_swap_values() {
    let pack = reference();
    for case in pack["cases"].as_array().unwrap() {
        let swap = DatedSwapRate::from_valuation(&priced_swap(&pack, case)).unwrap();
        let id = text(case, "id");
        assert!(
            (swap.par_rate() - number(case, "par_rate")).abs() < 1e-14,
            "{id}"
        );
        assert_eq!(swap.start(), date(text(case, "settlement")), "{id}");
        let ends: Vec<String> = swap
            .fixed_periods()
            .iter()
            .map(|period| period.accrual_end.to_string())
            .collect();
        let expected: Vec<&str> = case["fixed_dates"]
            .as_array()
            .unwrap()
            .iter()
            .map(|day| day.as_str().unwrap())
            .collect();
        assert_eq!(ends, expected, "{id}");
        assert_spread(
            case,
            YieldYieldAssetSwap::new(&swap)
                .calculate(
                    &bond(case),
                    clean_price(case),
                    date(text(case, "settlement")),
                )
                .unwrap(),
        );
    }
}

#[test]
fn a_price_taken_from_a_spread_gives_that_spread_back() {
    for case in reference()["cases"].as_array().unwrap() {
        let bond = bond(case);
        let settlement = date(text(case, "settlement"));
        let swap = reference_swap(case);
        let calculator = YieldYieldAssetSwap::new(&swap);
        let spread = calculator
            .calculate(&bond, clean_price(case), settlement)
            .unwrap();
        let price = calculator.implied_price(&bond, spread, settlement).unwrap();
        assert!(
            // A spread rounded to 0.0001 bp moves the price by at most about 0.000005.
            (price.as_percentage() - clean_price(case).as_percentage()).abs() < dec!(0.00001),
            "{}: {price:?}",
            text(case, "id")
        );
        for bps in [dec!(-250), dec!(-0.0001), dec!(0), dec!(37.5), dec!(400)] {
            let spread = Spread::new(bps, SpreadType::AssetSwapYieldYield);
            let price = calculator.implied_price(&bond, spread, settlement).unwrap();
            assert_eq!(
                calculator.calculate(&bond, price, settlement).unwrap(),
                spread,
                "{}",
                text(case, "id")
            );
        }
    }
}

#[test]
fn a_bond_paying_the_swaps_own_fixed_leg_at_par_reads_zero() {
    for case in reference()["cases"].as_array().unwrap() {
        if text(&case["bond"], "coupon_rate") != "par" {
            continue;
        }
        let swap = reference_swap(case);
        assert_eq!(
            YieldYieldAssetSwap::new(&swap)
                .calculate(
                    &bond(case),
                    clean_price(case),
                    date(text(case, "settlement"))
                )
                .unwrap()
                .as_bps(),
            Decimal::ZERO,
            "{}",
            text(case, "id")
        );
    }
}

/// Where the swap's calendar moves its start past the bond's settlement, the leg's par rate
/// on the flat yield runs from that start: (v(S) − v(T)) / Σ τ_i·v(e_i), worked by hand on
/// a 30/360 bond's yield of 5% and an annual ACT/360 leg from Monday 21 December 2026.
#[test]
fn a_swap_starting_after_settlement_is_discounted_from_its_start() {
    let pack = reference();
    let case = &pack["cases"][0];
    let settlement = date(text(case, "settlement"));
    let swap = DatedSwapRate::new(
        date("2026-12-21"),
        0.04,
        vec![
            FixedLegPeriod {
                accrual_end: date("2027-12-20"),
                year_fraction: 364.0 / 360.0,
            },
            FixedLegPeriod {
                accrual_end: date("2028-12-20"),
                year_fraction: 366.0 / 360.0,
            },
        ],
    )
    .unwrap();
    let on_swap_basis = YieldYieldAssetSwap::new(&swap)
        .rate_on_swap_basis(&bond(case), 0.05, settlement)
        .unwrap();
    assert!(
        (on_swap_basis - 0.049_862_053_860_503_1).abs() < 1e-15,
        "{on_swap_basis}"
    );
}

/// A spread whose yield sits near the lowest one an annual bond's yield allows, -100%, is
/// priced. On a three-month swap the rate at a yield of -70% is below -101%, so a search
/// starting a point either side of it would start below that lowest yield.
#[test]
fn a_spread_whose_yield_is_near_the_lowest_is_priced() {
    let pack = reference();
    let case = &pack["cases"][3];
    let settlement = date(text(case, "settlement"));
    let swap = DatedSwapRate::new(
        settlement,
        0.02,
        vec![FixedLegPeriod {
            accrual_end: date("2027-03-22"),
            year_fraction: 0.25,
        }],
    )
    .unwrap();
    let calculator = YieldYieldAssetSwap::new(&swap);
    let bond = bond(case);
    let on_swap_basis = calculator
        .rate_on_swap_basis(&bond, -0.7, settlement)
        .unwrap();
    assert!(on_swap_basis < -1.01, "{on_swap_basis}");
    let bps = Decimal::from_f64_retain((on_swap_basis - swap.par_rate()) * 1e4)
        .unwrap()
        .round_dp(4);
    // The bond's own yield solver does not reach -70%, so the price is checked by its
    // order: a wider spread is a higher yield and a lower price.
    let price = |bps| implied_clean_price(&calculator, &bond, settlement, bps);
    assert!(price(bps + dec!(1)) < price(bps), "{bps}");
}

/// A spread whose yield sits near the lowest one is priced on a forty-year annual leg too.
/// At that lowest yield the leg's last discount factor is past f64's range, so the par rate
/// is taken on factors relative to it.
#[test]
fn a_spread_whose_yield_is_near_the_lowest_is_priced_on_a_forty_year_leg() {
    let pack = reference();
    let case = &pack["cases"][3];
    let settlement = date(text(case, "settlement"));
    let periods = (1..=40)
        .map(|year| FixedLegPeriod {
            accrual_end: settlement.add_years(year).unwrap(),
            year_fraction: 1.0,
        })
        .collect();
    let swap = DatedSwapRate::new(settlement, 0.02, periods).unwrap();
    let calculator = YieldYieldAssetSwap::new(&swap);
    let bond = bond(case);
    let price = |bps| implied_clean_price(&calculator, &bond, settlement, bps);
    // -99% on the swap's basis, less its par rate of 2%.
    let (bps, wider) = (dec!(-10100), dec!(-10099));
    assert!(price(wider) < price(bps), "{bps}");
}

/// The clean price, in percent of face, at a yield-yield spread of `bps`.
fn implied_clean_price(
    calculator: &YieldYieldAssetSwap,
    bond: &FixedRateBond,
    settlement: Date,
    bps: Decimal,
) -> Decimal {
    calculator
        .implied_price(
            bond,
            Spread::new(bps, SpreadType::AssetSwapYieldYield),
            settlement,
        )
        .unwrap()
        .as_percentage()
}

#[test]
fn a_swap_starting_before_settlement_is_refused() {
    let pack = reference();
    let case = &pack["cases"][0];
    let settlement = date(text(case, "settlement"));
    let swap = reference_swap(case);
    let early = DatedSwapRate::new(
        settlement.add_days(-1),
        swap.par_rate(),
        swap.fixed_periods().to_vec(),
    )
    .unwrap();
    assert!(YieldYieldAssetSwap::new(&early)
        .calculate(&bond(case), clean_price(case), settlement)
        .is_err());
}

#[test]
fn a_fixed_leg_out_of_order_or_without_accrual_is_refused() {
    let start = date("2026-12-18");
    let period = |end: &str, year_fraction| FixedLegPeriod {
        accrual_end: date(end),
        year_fraction,
    };
    for periods in [
        vec![],
        vec![period("2026-12-18", 0.5)],
        vec![period("2027-12-18", 1.0), period("2027-06-18", 0.5)],
        vec![period("2027-12-18", 0.0)],
        vec![period("2027-12-18", f64::NAN)],
    ] {
        assert!(DatedSwapRate::new(start, 0.04, periods).is_err());
    }
    assert!(DatedSwapRate::new(start, f64::INFINITY, vec![period("2027-12-18", 1.0)]).is_err());
}

#[test]
fn the_level_route_refuses_a_yield_yield_mark_saying_why() {
    let pack = reference();
    let case = &pack["cases"][0];
    let mark = convex_core::types::Mark::Spread {
        value: Spread::new(dec!(69), SpreadType::AssetSwapYieldYield),
        benchmark: "dated swap".into(),
    };
    let refused = convex_analytics::pricing::price_from_mark(
        &bond(case),
        date(text(case, "settlement")),
        &mark,
        None,
        Frequency::SemiAnnual,
    )
    .unwrap_err();
    assert!(refused.to_string().contains("dated swap"), "{refused}");
}
