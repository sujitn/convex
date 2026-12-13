//! The coupon accrual a fixed-coupon bond has left after a settlement date: its dates, year
//! fractions, payment dates and face outstanding.
use convex_bonds::instruments::{
    CallableBond, FixedRateBond, FixedRateBondBuilder, SinkingFundBond, SinkingFundPayment,
    SinkingFundSchedule, ZeroCouponBond,
};
use convex_bonds::traits::{AccrualPeriod, Bond};
use convex_bonds::types::{CalendarId, CallSchedule, CallType};
use convex_core::calendars::BusinessDayConvention;
use convex_core::daycounts::DayCountConvention;
use convex_core::types::{Currency, Date};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;

fn date(text: &str) -> Date {
    Date::parse(text).unwrap()
}

fn terms(issue: &str, maturity: &str) -> FixedRateBondBuilder {
    FixedRateBond::builder()
        .cusip_unchecked("ACCRUAL")
        .coupon_percent(4.0)
        .issue_date(date(issue))
        .maturity(date(maturity))
}

fn act_360() -> FixedRateBond {
    terms("2021-05-15", "2031-05-15")
        .us_corporate()
        .day_count(DayCountConvention::Act360)
        .build()
        .unwrap()
}

/// Sinks on a coupon date and between two, each a weekday.
fn sinker() -> SinkingFundBond {
    let schedule = SinkingFundSchedule::new()
        .with_payment(SinkingFundPayment::new(date("2028-05-15"), 25.0))
        .with_payment(SinkingFundPayment::with_price(
            date("2029-02-01"),
            30.0,
            101.0,
        ));
    SinkingFundBond::new(act_360(), schedule).unwrap()
}

fn year_fractions(bond: &dyn Bond, settlement: &str) -> Vec<Decimal> {
    let periods = bond.accrual_periods(date(settlement)).unwrap();
    periods.iter().map(|period| period.year_fraction).collect()
}

fn days(days: i64) -> Decimal {
    Decimal::from(days) / dec!(360)
}

#[test]
fn a_month_end_coupon_under_act_act_icma_is_a_half_year() {
    // 31 August to 28 February is 181 days, counted against itself.
    let bond = terms("2020-08-31", "2030-08-31")
        .us_treasury()
        .end_of_month(true)
        .build()
        .unwrap();
    assert_eq!(year_fractions(&bond, "2025-08-31"), vec![dec!(0.5); 10]);
}

#[test]
fn a_long_first_coupon_under_act_act_icma_is_split_at_its_regular_periods() {
    let bond = terms("2025-07-15", "2030-05-15")
        .dated_date(date("2025-07-15"))
        .first_coupon_date(date("2026-05-15"))
        .us_treasury()
        .build()
        .unwrap();
    // 123 days of the 184-day November period, then the whole May period.
    let to_november = |days: i64| Decimal::from(days) / Decimal::from(2 * 184);
    let fractions = year_fractions(&bond, "2025-07-15");
    assert_eq!(fractions[0], to_november(123) + dec!(0.5));
    assert!(fractions[1..].iter().all(|fraction| *fraction == dec!(0.5)));
    // From 1 October it is 45 of those days, then the May period.
    assert_eq!(
        year_fractions(&bond, "2025-10-01")[0],
        to_november(45) + dec!(0.5)
    );
}

#[test]
fn the_first_period_is_what_is_left_of_the_coupon_at_settlement() {
    let callable = CallableBond::new(act_360(), CallSchedule::new(CallType::American));
    let bonds: [&dyn Bond; 3] = [&act_360(), &sinker(), &callable];
    for bond in bonds {
        // 1 August to 15 November, then 15 November to 15 May.
        assert_eq!(
            year_fractions(bond, "2025-08-01")[..2],
            [days(106), days(181)]
        );
        // On a coupon date the period that ends there has nothing left.
        assert_eq!(year_fractions(bond, "2025-11-15")[0], days(181));
        assert_eq!(bond.accrual_periods(date("2031-05-15")).unwrap(), []);
    }
}

#[test]
fn a_bond_with_no_coupons_has_no_accrual_periods() {
    let zero = ZeroCouponBond::builder()
        .cusip_unchecked("ZERO")
        .issue_date(date("2025-01-15"))
        .maturity(date("2030-01-15"))
        .currency(Currency::USD)
        .build()
        .unwrap();
    assert!(zero.accrual_periods(date("2025-07-15")).is_err());
}

#[test]
fn a_sink_cuts_its_period_and_lowers_the_face_outstanding_from_its_date() {
    let periods = sinker().accrual_periods(date("2028-04-03")).unwrap();
    let expected = [
        ("2028-04-03", "2028-05-15", 42, dec!(100)),
        ("2028-05-15", "2028-11-15", 184, dec!(75)),
        ("2028-11-15", "2029-02-01", 78, dec!(75)),
        ("2029-02-01", "2029-05-15", 103, dec!(45)),
        ("2029-05-15", "2029-11-15", 184, dec!(45)),
    ];
    for (period, (start, end, length, outstanding_face)) in periods.iter().zip(expected) {
        let (start, end) = (date(start), date(end));
        assert_eq!(
            *period,
            AccrualPeriod {
                start,
                end,
                payment_date: end,
                year_fraction: days(length),
                outstanding_face,
            }
        );
    }
    assert!(act_360()
        .accrual_periods(date("2028-04-03"))
        .unwrap()
        .iter()
        .all(|period| period.outstanding_face == dec!(100)));
}

/// Sinks on two Saturdays: 20 November 2027, between coupons, and 15 January 2028, on one.
fn weekend_sinker(business_day_convention: BusinessDayConvention) -> SinkingFundBond {
    let base = terms("2021-01-15", "2031-01-15")
        .us_corporate()
        .day_count(DayCountConvention::Act360)
        .calendar(CalendarId::weekend_only())
        .business_day_convention(business_day_convention)
        .build()
        .unwrap();
    let schedule = SinkingFundSchedule::new()
        .with_payment(SinkingFundPayment::new(date("2027-11-20"), 20.0))
        .with_payment(SinkingFundPayment::new(date("2028-01-15"), 25.0));
    SinkingFundBond::new(base, schedule).unwrap()
}

/// A buyer settling on the Friday a Saturday coupon or sink is paid holds neither.
#[test]
fn a_weekend_coupon_or_sink_paid_by_settlement_on_the_friday_is_left_out() {
    let sinker = weekend_sinker(BusinessDayConvention::Preceding);
    // Settlement, then the first period: its dates, when it pays and the face outstanding.
    let rows = [
        (
            "2027-11-18",
            "2027-11-18",
            "2027-11-20",
            "2027-11-19",
            dec!(100),
        ),
        (
            "2027-11-19",
            "2027-11-19",
            "2028-01-15",
            "2028-01-14",
            dec!(80),
        ),
        (
            "2028-01-13",
            "2028-01-13",
            "2028-01-15",
            "2028-01-14",
            dec!(80),
        ),
        (
            "2028-01-14",
            "2028-01-15",
            "2028-07-15",
            "2028-07-14",
            dec!(55),
        ),
    ];
    for (settlement, start, end, payment_date, outstanding_face) in rows {
        let (start, end) = (date(start), date(end));
        assert_eq!(
            sinker.accrual_periods(date(settlement)).unwrap()[0],
            AccrualPeriod {
                start,
                end,
                payment_date: date(payment_date),
                year_fraction: days(start.days_between(&end)),
                outstanding_face,
            },
            "{settlement}"
        );
    }
}

/// Accrual stops on the coupon's or the sink's own date, and the cash waits for the Monday.
#[test]
fn a_weekend_coupon_or_sink_accrues_to_its_date_and_is_paid_on_the_monday() {
    let sinker = weekend_sinker(BusinessDayConvention::Following);
    let dates = |settlement| {
        let periods = sinker.accrual_periods(date(settlement)).unwrap();
        periods[..2]
            .iter()
            .map(|period| (period.start, period.end, period.payment_date))
            .collect::<Vec<_>>()
    };
    let expected = |rows: [[&str; 3]; 2]| {
        rows.map(|[start, end, paid]| (date(start), date(end), date(paid)))
            .to_vec()
    };
    assert_eq!(
        dates("2027-10-15"),
        expected([
            ["2027-10-15", "2027-11-20", "2027-11-22"],
            ["2027-11-20", "2028-01-15", "2028-01-17"],
        ])
    );
    // The Sunday between: the coupon is still owed, and has stopped accruing.
    assert_eq!(
        dates("2028-01-16"),
        expected([
            ["2028-01-16", "2028-07-15", "2028-07-17"],
            ["2028-07-15", "2029-01-15", "2029-01-15"],
        ])
    );
}
