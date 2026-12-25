//! A swap's terms from a rates convention: each leg's schedule, date rules, calendars and
//! coupon terms, and its floating leg's index terms.
//!
//! Calibration builds its swap helpers with it, and a pricing configuration's dated swap
//! and cross-currency basis swap their swaps to each bond's maturity. The caller reads the convention's calendars and rate
//! index; nothing here reads a master. The terms no rates convention holds (notional,
//! direction, rounding, fixing eligibility, collateral agreement, term reset rules) are the
//! caller's [`SwapHelperTerms`].

use convex::rates::cross_currency::{CrossCurrencyLegTerms, LegNotional as LibraryLegNotional};
use convex::rates::{
    FixingPolicy, FloatingLegTerms, FloatingProfiles, LegCalendarPins, LegTerms, OvernightLegTerms,
    ReferencePin, SwapError, SwapSide, TermLegTerms, TermRatePeriod, TermResetTerms,
};
use convex_core::calendars::{BusinessDayConvention, Calendar};
use convex_core::cashflows::{
    CashRounding, CouponSchedule, DateOffset, DateRules, DatedValue, NegativeCouponPolicy,
    OvernightConvention, ScheduleSpec, StubType,
};
use convex_core::contracts::{ExactDecimal, ReferenceDataId};
use convex_core::{Currency, Date};
use convex_curves::contracts::CurveKey;
use convex_ports::reference_master::{
    BondStub, LegConvention, LegNotional, RateIndexDefinition, RateIndexKind, RatesConvention,
    SwapLegs,
};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use crate::calendars::ResolvedCalendar;

/// A swap's terms that no rates convention holds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SwapHelperTerms {
    /// Each swap's notional, above 0.
    pub notional: ExactDecimal,
    /// The fixed rate's direction.
    pub side: SwapSide,
    /// Cash rounding after each coupon.
    pub rounding: CashRounding,
    /// Treatment of a negative coupon.
    pub negative_coupons: NegativeCouponPolicy,
    /// Floating-leg fixing eligibility.
    pub fixing_policy: FixingPolicy,
    /// The collateral agreement every swap is under.
    pub collateral_agreement: ReferencePin,
    /// Reset rules for each term rate index a swap pays.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub term_resets: Vec<TermResetSettings>,
}

/// One term rate index's reset rules.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TermResetSettings {
    /// The rate index resource.
    pub rate_index_id: ReferenceDataId,
    /// The index's tenor, in months.
    pub tenor_months: u32,
    /// Over which period each fixing's rate runs.
    pub rate_period: TermRatePeriod,
    /// Reset date adjustment.
    pub reset_adjustment: BusinessDayConvention,
    /// Fixing date adjustment, after the index's fixing offset.
    pub fixing_adjustment: BusinessDayConvention,
    /// The index tenor's end-of-month rule.
    pub index_end_of_month: bool,
    /// The index tenor's end adjustment.
    pub index_end_adjustment: BusinessDayConvention,
}

/// A refusal while taking a swap's terms from its convention.
#[derive(Debug)]
pub(crate) enum SwapTermsError {
    /// The convention or the declared terms cannot make the swap.
    Invalid(&'static str),
    /// The swap needs what no model here holds.
    Unsupported {
        /// What is not priced.
        kind: &'static str,
        /// Why.
        reason: &'static str,
    },
    /// A leg's schedule cannot be generated.
    Swap(SwapError),
}

/// A swap's start and end, before each leg adjusts them on its own calendar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct UnadjustedDates {
    /// Accrual start.
    pub start: Date,
    /// Accrual end, which the periods roll back from.
    pub end: Date,
    /// Whether a leg with the end-of-month rule keeps its periods to month ends, where `end`
    /// is one.
    pub keeps_month_end: bool,
}

impl UnadjustedDates {
    /// A swap between two given dates, such as settlement and a bond's maturity.
    pub(crate) fn between(start: Date, end: Date) -> Self {
        Self {
            start,
            end,
            keeps_month_end: true,
        }
    }
}

/// The convention's two legs, one fixed and one floating, in either order.
pub(crate) fn swap_legs(convention: &RatesConvention) -> Result<SwapLegs<'_>, SwapTermsError> {
    convention.swap_legs().map_err(SwapTermsError::Invalid)
}

/// The schedule stub a convention's leg declares.
pub(crate) fn stub_type(stub: BondStub) -> StubType {
    match stub {
        BondStub::None => StubType::None,
        BondStub::ShortFirst => StubType::ShortFirst,
        BondStub::ShortLast => StubType::ShortLast,
        BondStub::LongFirst => StubType::LongFirst,
        BondStub::LongLast => StubType::LongLast,
    }
}

/// A leg's accrual and payment rules.
fn date_rules(leg: &LegConvention) -> DateRules {
    DateRules {
        accrual_adjustment: leg.business_day_convention,
        payment_adjustment: leg.business_day_convention,
        payment_delay: DateOffset::BusinessDays(leg.payment_lag_business_days as i32),
        ..DateRules::default()
    }
}

/// A leg's coupon schedule over the swap's dates, with `stub` for an irregular period.
fn leg_schedule(leg: &LegConvention, swap_dates: UnadjustedDates, stub: StubType) -> ScheduleSpec {
    ScheduleSpec {
        start_date: swap_dates.start,
        end_date: swap_dates.end,
        frequency: leg.frequency,
        stub_type: stub,
        end_of_month: leg.end_of_month && swap_dates.keeps_month_end,
        first_regular_date: None,
        penultimate_date: None,
    }
}

/// A leg's last payment, read from its generated schedule on `calendar`, its own.
pub(crate) fn last_payment(
    leg: &LegConvention,
    calendar: &ResolvedCalendar,
    swap_dates: UnadjustedDates,
    stub: StubType,
) -> Result<Date, SwapTermsError> {
    CouponSchedule::generate(
        &leg_schedule(leg, swap_dates, stub),
        &date_rules(leg),
        calendar,
    )
    .map_err(|error| SwapTermsError::Swap(error.into()))?
    .periods()
    .last()
    .map(|period| period.payment_date())
    .ok_or(SwapTermsError::Invalid("a swap's leg has a coupon"))
}

/// `value` over a leg's whole life.
pub(crate) fn profile(leg: &LegTerms, value: Decimal) -> Vec<DatedValue> {
    leg.notionals
        .iter()
        .map(|notional| DatedValue { value, ..*notional })
        .collect()
}

/// One leg's coupon terms on `calendar`, its own, from its convention and the swap's
/// declared terms.
pub(crate) fn leg_terms(
    leg: &LegConvention,
    calendar: &ResolvedCalendar,
    swap_dates: UnadjustedDates,
    stub: StubType,
    swaps: &SwapHelperTerms,
) -> Result<LegTerms, SwapTermsError> {
    let pin = calendar.pin().clone();
    let adjusted = |date| {
        calendar
            .adjust(date, leg.business_day_convention)
            .map_err(|_| SwapTermsError::Invalid("an instrument date falls outside its calendar"))
    };
    Ok(LegTerms {
        schedule: leg_schedule(leg, swap_dates, stub),
        dates: date_rules(leg),
        calendars: LegCalendarPins {
            accrual: pin.clone(),
            payment: pin,
        },
        day_count: leg.day_count,
        notionals: vec![DatedValue {
            start: adjusted(swap_dates.start)?,
            end: adjusted(swap_dates.end)?,
            value: swaps.notional.decimal(),
        }],
        rounding: swaps.rounding,
        negative_coupons: swaps.negative_coupons,
    })
}

/// A floating leg's index: its definition, the pin of the calendar it is observed or fixed
/// on, and the curve that projects it.
pub(crate) struct FloatingIndex<'a> {
    pub index: &'a RateIndexDefinition,
    pub calendar: ReferencePin,
    pub projection_curve: CurveKey,
}

/// A floating leg's terms over `terms`, its coupon terms: compounded overnight, or reset on
/// a term index under its declared reset rules, paying `spread`.
pub(crate) fn floating_terms(
    terms: LegTerms,
    index: FloatingIndex<'_>,
    swaps: &SwapHelperTerms,
    spread: Decimal,
) -> Result<FloatingLegTerms, SwapTermsError> {
    let FloatingIndex {
        index,
        calendar: index_calendar,
        projection_curve,
    } = index;
    let profiles = FloatingProfiles {
        spreads: profile(&terms, spread),
        gearings: profile(&terms, Decimal::ONE),
    };
    Ok(match index.kind {
        RateIndexKind::Overnight => FloatingLegTerms::Overnight(OvernightLegTerms {
            leg: terms,
            index_id: index.index_id.clone(),
            observation_calendar: index_calendar,
            convention: OvernightConvention {
                lookback_business_days: index.conventions.lookback_business_days.unwrap_or(0),
                observation_shift: index.conventions.observation_shift.unwrap_or(false),
                lockout_business_days: index.conventions.lockout_business_days.unwrap_or(0),
            },
            profiles,
            projection_curve,
            fixing_policy: swaps.fixing_policy,
        }),
        RateIndexKind::Term => {
            let resets = swaps
                .term_resets
                .iter()
                .find(|resets| resets.rate_index_id == index.rate_index_id)
                .ok_or(SwapTermsError::Invalid(
                    "a term index's swaps declare its reset rules",
                ))?;
            let offset =
                index
                    .conventions
                    .fixing_offset_business_days
                    .ok_or(SwapTermsError::Invalid(
                        "a term index declares its fixing offset",
                    ))?;
            let projection_day_count =
                index
                    .conventions
                    .projection_day_count
                    .ok_or(SwapTermsError::Invalid(
                        "a term index declares its projection day count",
                    ))?;
            FloatingLegTerms::Term(TermLegTerms {
                resets: TermResetTerms {
                    index_id: index.index_id.clone(),
                    tenor_months: resets.tenor_months,
                    schedule: terms.schedule.clone(),
                    reset_calendar: index_calendar.clone(),
                    reset_adjustment: resets.reset_adjustment,
                    fixing_calendar: index_calendar,
                    fixing_offset: DateOffset::BusinessDays(offset),
                    fixing_adjustment: resets.fixing_adjustment,
                    rate_period: resets.rate_period,
                    index_end_of_month: resets.index_end_of_month,
                    index_end_adjustment: resets.index_end_adjustment,
                    projection_day_count,
                },
                leg: terms,
                profiles,
                projection_curve,
                fixing_policy: swaps.fixing_policy,
            })
        }
    })
}

/// A cross-currency basis swap's leg: `floating` in `currency`, whose cash `discount_curve`
/// discounts under the swap's collateral. `notional` is its convention's: constant, or reset
/// to the FX forward, on the leg in `collateral_currency` only.
pub(crate) fn cross_currency_leg(
    notional: LegNotional,
    floating: FloatingLegTerms,
    currency: Currency,
    discount_curve: CurveKey,
    collateral_currency: Currency,
) -> Result<CrossCurrencyLegTerms, SwapTermsError> {
    let notional = match notional {
        LegNotional::Constant => LibraryLegNotional::Constant,
        LegNotional::ResetsToFxForward if currency == collateral_currency => {
            LibraryLegNotional::ResetsToFxForward
        }
        LegNotional::ResetsToFxForward => {
            return Err(SwapTermsError::Unsupported {
                kind: "resetting leg outside the collateral currency",
                reason: "its value moves with the basis against the collateral currency's rates, which no model here holds",
            })
        }
    };
    Ok(CrossCurrencyLegTerms {
        currency,
        floating,
        discount_curve,
        notional,
    })
}
