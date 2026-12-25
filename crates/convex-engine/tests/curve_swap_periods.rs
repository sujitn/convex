//! The periods of the swaps a curve is fitted to: whole ones, on whatever day a tenor ends,
//! against independently dated swaps and independently solved zero rates.
#[path = "support/rates_fixtures.rs"]
mod rates;

use convex::rate_calibration::{RateCalibrationTerms, RateCurveRecipe};
use convex::rates::SwapTerms;
use convex_core::calendars::{Calendar, SIFMACalendar, Target2Calendar};
use convex_core::cashflows::CouponSchedule;
use convex_core::contracts::ReferenceDataId;
use convex_core::ids::Tenor;
use convex_core::Date;
use convex_ports::market_data_keys::{ObservableKind, ObservableSchedule};
use convex_ports::quote_event::QuoteUnit;
use convex_ports::reference_master::{BondStub, LegConvention};
use rates::*;
use serde::Deserialize;

/// Largest gap from the independent zero rates: a thousandth of a basis point.
const ZERO_RATE_BOUND: f64 = 1e-7;

#[derive(Deserialize)]
struct Reference {
    cases: Vec<ReferenceCase>,
}

#[derive(Deserialize)]
struct ReferenceCase {
    id: String,
    reference_date: String,
    end_of_month: bool,
    term_swaps: Vec<String>,
    curves: Vec<ReferenceCurve>,
}

#[derive(Deserialize)]
struct ReferenceCurve {
    id: String,
    swaps: Vec<ReferenceSwap>,
    zero_rates: Vec<String>,
}

#[derive(Deserialize)]
struct ReferenceSwap {
    tenor: String,
    end: String,
    accrual_dates: Vec<String>,
}

/// The 3M swaps beside [`Rates::new`]'s: 18 months from spot, and 2 years from 3 months on.
fn with_more_term_swaps(rates: &mut Rates) {
    use Tenor::{Months, Years};
    for (schedule, rate) in [
        (ObservableSchedule::Spot { tenor: Months(18) }, "0.0368"),
        (
            ObservableSchedule::ForwardStart {
                start: Months(3),
                tenor: Years(2),
            },
            "0.0372",
        ),
    ] {
        rates.quote(
            ObservableKind::Swap {
                rate_index_id: ReferenceDataId::new("USD.TERM3M").unwrap(),
            },
            Some(schedule),
            Some("USD-3M-IRS"),
            QuoteUnit::DecimalRate,
            rate,
        );
    }
}

/// Change each leg of the swaps [`usd_group`] is fitted to.
fn change_swap_legs(rates: &mut Rates, change: impl Fn(&mut LegConvention)) {
    for convention in ["USD-SOFR-OIS", "USD-3M-IRS", "USD-3M6M-BASIS"] {
        rates.change(convention, |swap| swap.legs.iter_mut().for_each(&change));
    }
}

/// The swap `recipe` fits at `tenor`, and its pillar.
fn swap_at<'a>(recipe: &'a RateCurveRecipe, tenor: &str) -> (&'a SwapTerms, Date) {
    let helper = recipe.helpers.iter().find(|helper| helper.id == tenor);
    let helper = helper.unwrap_or_else(|| panic!("no swap at {tenor}"));
    match &helper.terms {
        RateCalibrationTerms::Swap(swap) => (swap, helper.pillar),
        other => panic!("{tenor} is no swap: {other:?}"),
    }
}

/// The dates `swap`'s floating leg accrues between, in order.
fn accrual_dates(swap: &SwapTerms, calendar: &dyn Calendar) -> Vec<String> {
    let leg = swap.floating.leg();
    let schedule = CouponSchedule::generate(&leg.schedule, &leg.dates, calendar).unwrap();
    let periods = schedule.periods();
    std::iter::once(periods[0].accrual_dates().0)
        .chain(periods.iter().map(|period| period.accrual_dates().1))
        .map(|date| date.to_string())
        .collect()
}

/// Every reference case builds swaps with the independent periods, and curves with the
/// independent zero rates. QuantLib gives the same of both.
#[test]
fn a_curve_swap_has_whole_periods_whatever_day_its_tenor_ends_on() {
    let reference: Reference =
        serde_json::from_str(include_str!("fixtures/curve-swap-periods.json")).unwrap();
    for case in reference.cases {
        let id = &case.id;
        let mut rates = Rates::new();
        with_more_term_swaps(&mut rates);
        with_estr(&mut rates, &[1, 2, 5]);
        change_swap_legs(&mut rates, |leg| leg.end_of_month = case.end_of_month);
        let is_eur = case.curves[0].id == "D.ESTR";
        let (group, calendar): (_, Box<dyn Calendar>) = if is_eur {
            let estr = sofr_and_estr_group(&[1, 2, 5]).split_off(2);
            (estr, Box::new(Target2Calendar::new()))
        } else {
            let mut group = usd_group();
            group.truncate(3);
            // After the deposit and the FRA.
            group[2].nodes.truncate(2);
            group[2].nodes.extend(
                case.term_swaps
                    .iter()
                    .map(|tenor| calibrated_node(&format!("swap:USD.TERM3M:{tenor}"), tenor)),
            );
            (group, Box::new(SIFMACalendar::new()))
        };
        let built = build_group_on(&rates, group, &case.reference_date)
            .unwrap_or_else(|error| panic!("{id}: {error}"));

        for curve in &case.curves {
            let recipe = captured_recipe(&built, &curve.id);
            for expected in &curve.swaps {
                let named = format!("{id}: {} at {}", curve.id, expected.tenor);
                let (swap, pillar) = swap_at(&recipe, &expected.tenor);
                assert_eq!(swap.maturity_date.to_string(), expected.end, "{named}");
                let dates = accrual_dates(swap, calendar.as_ref());
                assert_eq!(dates, expected.accrual_dates, "{named}");
                assert_eq!(dates.last(), Some(&pillar.to_string()), "{named}");
            }
            // The first is the reference date's.
            let zeros = &zero_rates(&built, &curve.id)[1..];
            assert_eq!(zeros.len(), curve.zero_rates.len(), "{id}: {}", curve.id);
            for (zero, expected) in zeros.iter().zip(&curve.zero_rates) {
                let gap = (zero - expected.parse::<f64>().unwrap()).abs();
                assert!(
                    gap <= ZERO_RATE_BOUND,
                    "{id}: {} {zero} {expected}",
                    curve.id
                );
            }
        }
    }
}

/// Overnight, 3M and tenor basis swaps of whole years build on every weekday of a year,
/// though their conventions allow no irregular period.
#[test]
fn a_curve_builds_on_every_weekday_without_a_stub() {
    let mut rates = Rates::new();
    change_swap_legs(&mut rates, |leg| leg.stub = BondStub::None);
    let mut day = Date::parse("2026-10-07").unwrap();
    let end = day.add_years(1).unwrap();
    while day < end {
        if !day.is_weekend() {
            build_group_on(&rates, usd_group(), &day.to_string())
                .unwrap_or_else(|error| panic!("{day}: {error}"));
        }
        day = day.add_days(1);
    }
}

/// A start on a day its end's month does not have is not a whole number of periods before
/// the end. A convention without a stub refuses that swap, and one with a short first
/// period starts it with the days to the first date rolled back. Keeping to month ends
/// makes the periods whole from a month end, and from no other day.
#[test]
fn a_tenor_ending_in_a_shorter_month_needs_a_stub_or_month_ends() {
    let mut rates = Rates::new();
    with_more_term_swaps(&mut rates);
    let mut group = usd_group();
    group.truncate(3);
    group[2].nodes[2] = calibrated_node("swap:USD.TERM3M:18M", "18M");
    let mut build = |reference_date, stub, end_of_month| {
        change_swap_legs(&mut rates, |leg| {
            leg.stub = stub;
            leg.end_of_month = end_of_month;
        });
        build_group_on(&rates, group.clone(), reference_date)
    };
    // 18 months from Monday 30 and Tuesday 31 August 2027 both end on 28 February 2029.
    for (reference_date, end_of_month) in [
        ("2027-08-27", false),
        ("2027-08-26", false),
        ("2027-08-26", true),
    ] {
        let refusal = build(reference_date, BondStub::None, end_of_month)
            .unwrap_err()
            .to_string();
        assert!(
            refusal.contains("irregular boundary requires explicit stub terms"),
            "{reference_date}, end of month {end_of_month}: {refusal}"
        );
    }
    for (stub, end_of_month, first_dates) in [
        (
            BondStub::None,
            true,
            ["2027-08-31", "2027-11-30", "2028-02-29"],
        ),
        (
            BondStub::ShortFirst,
            false,
            ["2027-08-31", "2027-11-29", "2028-02-28"],
        ),
    ] {
        let built = build("2027-08-27", stub, end_of_month).unwrap();
        let recipe = captured_recipe(&built, "P.3M");
        let (swap, _) = swap_at(&recipe, "18M");
        assert_eq!(swap.effective_date.to_string(), "2027-08-31");
        assert_eq!(swap.maturity_date.to_string(), "2029-02-28");
        assert_eq!(accrual_dates(swap, &SIFMACalendar::new())[..3], first_dates);
    }
}
