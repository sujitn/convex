//! Fixed-rate bond.

use once_cell::sync::OnceCell;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use convex_core::calendars::{BusinessDayConvention, Calendar};
use convex_core::cashflows::PrincipalCashflow;
use convex_core::daycounts::DayCountConvention;
use convex_core::types::{Currency, Date, Frequency};

use crate::cashflows::{Schedule, ScheduleConfig, StubType};
use crate::conventions::{self, BondConventions};
use crate::error::{BondError, BondResult, IdentifierError};
use crate::traits::{AccrualPeriod, Bond, BondCashFlow, FixedCouponBond};
use crate::types::{BondIdentifiers, BondType, CalendarId, Cusip};

/// Fixed-rate bond. Checked construction validates and caches the schedule.
/// The infallible with_conventions convenience retains its existing preconditions.
#[derive(Debug, Clone)]
pub struct FixedRateBond {
    // Identification
    identifiers: BondIdentifiers,

    // Terms
    coupon_rate: Decimal,
    maturity: Date,
    issue_date: Date,
    dated_date: Date,
    first_coupon_date: Option<Date>,
    penultimate_coupon_date: Option<Date>,

    // Conventions
    frequency: Frequency,
    day_count: DayCountConvention,
    settlement_days: u32,
    calendar: CalendarId,
    business_day_convention: BusinessDayConvention,
    end_of_month: bool,

    // Currency
    currency: Currency,

    // Amounts
    face_value: Decimal,
    redemption_value: Decimal,

    // Ex-dividend
    ex_dividend_days: Option<u32>,
    ex_coupon_rule: Option<convex_core::cashflows::ExCouponRule>,

    // Classification
    bond_type: BondType,

    // Cached schedule (lazy initialization)
    #[allow(clippy::type_complexity)]
    schedule: OnceCell<Schedule>,
}

impl FixedRateBond {
    /// Creates a new builder for fixed rate bonds.
    #[must_use]
    pub fn builder() -> FixedRateBondBuilder {
        FixedRateBondBuilder::default()
    }

    /// Creates a fixed rate bond with explicit conventions.
    ///
    /// # Arguments
    ///
    /// * `identifiers` - Bond identifiers
    /// * `coupon_rate` - Annual coupon rate as decimal (0.05 for 5%)
    /// * `maturity` - Maturity date
    /// * `issue_date` - Issue date
    /// * `conventions` - Market conventions
    /// * `currency` - Bond currency
    #[must_use]
    pub fn with_conventions(
        identifiers: BondIdentifiers,
        coupon_rate: Decimal,
        maturity: Date,
        issue_date: Date,
        conventions: &BondConventions,
        currency: Currency,
    ) -> Self {
        Self {
            identifiers,
            coupon_rate,
            maturity,
            issue_date,
            dated_date: issue_date,
            first_coupon_date: None,
            penultimate_coupon_date: None,
            frequency: conventions.frequency(),
            day_count: conventions.day_count(),
            settlement_days: conventions.settlement_days(),
            calendar: conventions.calendar().clone(),
            business_day_convention: conventions.business_day_convention(),
            end_of_month: conventions.end_of_month(),
            currency,
            face_value: Decimal::ONE_HUNDRED,
            redemption_value: Decimal::ONE_HUNDRED,
            ex_dividend_days: conventions.ex_dividend_days(),
            ex_coupon_rule: None,
            bond_type: BondType::FixedRateCorporate,
            schedule: OnceCell::new(),
        }
    }

    /// Returns the annual coupon rate as a decimal.
    #[must_use]
    pub fn coupon_rate_decimal(&self) -> Decimal {
        self.coupon_rate
    }

    /// Returns the annual coupon amount per unit of face value.
    #[must_use]
    pub fn annual_coupon(&self) -> Decimal {
        self.face_value * self.coupon_rate
    }

    /// Returns the coupon amount per period per unit of face value.
    #[must_use]
    pub fn coupon_per_period(&self) -> Decimal {
        let periods = self.frequency.periods_per_year();
        if periods == 0 {
            Decimal::ZERO
        } else {
            self.annual_coupon() / Decimal::from(periods)
        }
    }

    /// Returns the day count convention.
    #[must_use]
    pub fn day_count(&self) -> DayCountConvention {
        self.day_count
    }

    /// Returns the payment frequency.
    #[must_use]
    pub fn frequency(&self) -> Frequency {
        self.frequency
    }

    /// Returns the settlement days (T+n).
    #[must_use]
    pub fn settlement_days(&self) -> u32 {
        self.settlement_days
    }

    /// Returns the ex-dividend days if applicable.
    #[must_use]
    pub fn ex_dividend_days(&self) -> Option<u32> {
        self.ex_dividend_days
    }

    /// Complete checked supplied terms, ready for independent dated profiles.
    /// Existing quote methods retain their established per-100 conventions.
    pub fn contract_terms(
        &self,
    ) -> Result<crate::contracts::BondTerms, crate::contracts::BondContractError> {
        use crate::contracts::{
            BondCalendarIds, BondCoupon, BondProfiles, BondRedemption, BondTerms,
        };
        use convex_core::cashflows::{
            CashRounding, CouponPrincipal, DateOffset, DateRules, ExCouponAccrual,
            ExCouponBoundary, ExCouponRule, ExDateAnchor, NegativeCouponPolicy, ScheduleSpec,
        };
        let periods = self.try_schedule()?.coupon_periods();
        let start = periods
            .first()
            .ok_or_else(|| BondError::invalid_spec("empty schedule"))?
            .accrual_dates()
            .0;
        let end = periods
            .last()
            .ok_or_else(|| BondError::invalid_spec("empty schedule"))?
            .accrual_dates()
            .1;
        let redemption_multiplier = self.redemption_value.checked_div(self.face_value).ok_or(
            convex_core::cashflows::CashflowError::Arithmetic("redemption ratio"),
        )?;
        Ok(BondTerms {
            schema_version: 1,
            currency: self.currency,
            issue_date: self.issue_date,
            face_value: self.face_value,
            schedule: ScheduleSpec {
                start_date: self.dated_date,
                end_date: self.maturity,
                frequency: self.frequency,
                stub_type: if self.penultimate_coupon_date.is_some()
                    && self.first_coupon_date.is_none()
                {
                    StubType::ShortLast
                } else {
                    StubType::ShortFirst
                },
                end_of_month: self.end_of_month,
                first_regular_date: self.first_coupon_date,
                penultimate_date: self.penultimate_coupon_date,
            },
            dates: DateRules {
                payment_adjustment: self.business_day_convention,
                ex_coupon: self.ex_coupon_rule.or_else(|| {
                    self.ex_dividend_days.map(|days| ExCouponRule {
                        offset: DateOffset::BusinessDays(-(days as i32)),
                        anchor: ExDateAnchor::ContractualEnd,
                        boundary: ExCouponBoundary::OnDate,
                    })
                }),
                ..DateRules::default()
            },
            calendars: BondCalendarIds::single(self.calendar.clone()),
            settlement_lag: DateOffset::BusinessDays(self.settlement_days as i32),
            settlement_adjustment: self.business_day_convention,
            day_count: self.day_count,
            profiles: BondProfiles::constant(
                start,
                end,
                self.coupon_rate,
                Decimal::ZERO,
                Decimal::ZERO,
                self.face_value,
            ),
            coupon: BondCoupon::Fixed,
            coupon_principal: CouponPrincipal::AccrualProfile,
            redemption_multiplier,
            principal_prices: vec![],
            rounding: CashRounding::Unrounded,
            negative_coupons: NegativeCouponPolicy::Allow,
            ex_coupon_accrual: ExCouponAccrual::SubtractCoupon,
            exercise: vec![],
            redemption: BondRedemption::Dated,
        })
    }

    /// Extend this bond with actual independently dated coupon/principal terms.
    /// Quotes for the result use its actual cashflows, never this flat coupon.
    pub fn with_profiles(
        &self,
        profiles: crate::contracts::BondProfiles,
    ) -> Result<crate::contracts::BondContract, crate::contracts::BondContractError> {
        let mut terms = self.contract_terms()?;
        terms.profiles = profiles;
        terms.build()
    }

    /// Compose an explicitly dated amortization schedule without averaged factors.
    pub fn with_amortization(
        &self,
        schedule: &crate::types::AmortizationSchedule,
    ) -> Result<crate::contracts::BondContract, crate::contracts::BondContractError> {
        let mut terms = self.contract_terms()?;
        terms.profiles.notional = schedule
            .notional_profile(
                terms.schedule.start_date,
                terms.schedule.end_date,
                terms.face_value,
            )?
            .entries()
            .to_vec();
        terms.build()
    }

    /// Gets or generates the payment schedule.
    ///
    /// The schedule is lazily computed and cached for performance.
    ///
    /// Uses backward generation from maturity to ensure correct regular coupon dates
    /// regardless of the `dated_date`.
    pub(crate) fn schedule(&self) -> &Schedule {
        // Infallible compatibility trait: checked constructors have populated
        // this cell already. Direct infallible construction requires valid terms.
        self.try_schedule().expect("Schedule generation failed")
    }

    /// Resolve the shared schedule with typed validation failure instead of panic.
    /// Checked builders/deserialization call this before accepting the bond.
    pub fn try_schedule(&self) -> BondResult<&Schedule> {
        self.check_economic_bounds()?;
        self.schedule
            .get_or_try_init(|| Schedule::generate(self.schedule_config()))
    }

    /// The shared schedule on `calendar`, which stands for the calendar the bond names.
    fn try_schedule_with_calendar(&self, calendar: &dyn Calendar) -> BondResult<&Schedule> {
        self.check_economic_bounds()?;
        self.schedule
            .get_or_try_init(|| Schedule::generate_with_calendar(self.schedule_config(), calendar))
    }

    fn check_economic_bounds(&self) -> BondResult<()> {
        if self.face_value <= Decimal::ZERO
            || self.face_value > Decimal::from(1_000_000_000_000_000_000_i64)
            || self.coupon_rate < Decimal::ZERO
            || self.coupon_rate > Decimal::TEN
            || self.redemption_value <= Decimal::ZERO
            || self.redemption_value > self.face_value * Decimal::TEN
            || self.settlement_days > 366
            || self.ex_dividend_days.is_some_and(|v| v > 366)
        {
            return Err(BondError::invalid_spec(
                "invalid fixed bond economic bounds",
            ));
        }
        Ok(())
    }

    /// The schedule's configuration. Generation from maturity backward keeps the regular
    /// coupon dates whatever the `dated_date`.
    fn schedule_config(&self) -> ScheduleConfig {
        // Determine stub type based on whether we have explicit first/penultimate dates
        let stub_type = if self.first_coupon_date.is_some() {
            StubType::ShortFirst
        } else if self.penultimate_coupon_date.is_some() {
            StubType::ShortLast
        } else {
            // Default: generate backward from maturity (no explicit stub)
            StubType::None
        };

        let config = ScheduleConfig::new(self.dated_date, self.maturity, self.frequency)
            .with_calendar(self.calendar.clone())
            .with_business_day_convention(self.business_day_convention)
            .with_end_of_month(self.end_of_month)
            .with_stub_type(stub_type);

        let config = if let Some(first) = self.first_coupon_date {
            config.with_first_regular_date(first)
        } else {
            config
        };

        let config = if let Some(penult) = self.penultimate_coupon_date {
            config.with_penultimate_date(penult)
        } else {
            config
        };

        match self.ex_coupon_rule.or_else(|| {
            self.ex_dividend_days
                .map(|days| convex_core::cashflows::ExCouponRule {
                    offset: convex_core::cashflows::DateOffset::BusinessDays(-(days as i32)),
                    anchor: convex_core::cashflows::ExDateAnchor::ContractualEnd,
                    boundary: convex_core::cashflows::ExCouponBoundary::OnDate,
                })
        }) {
            Some(rule) => config.with_ex_coupon(rule),
            None => config,
        }
    }

    /// Checked accrued per 100 face, using actual validated coupon periods.
    /// Payment-date cash is excluded. Ex-coupon accrual rebates the full coupon.
    pub fn try_accrued_interest(&self, settlement: Date) -> BondResult<Decimal> {
        self.accrued_interest_at_redemption(settlement, settlement)
    }

    /// The interest per 100 of face paid with an early redemption on `redemption_date` to a
    /// buyer who settled on `settlement`: the interest accrued to the day, less the whole coupon
    /// if it was already ex-coupon at settlement and so is paid to the seller.
    pub fn accrued_interest_at_redemption(
        &self,
        settlement: Date,
        redemption_date: Date,
    ) -> BondResult<Decimal> {
        let mut accrued = Decimal::ZERO;
        if self.frequency.is_zero() {
            return Ok(accrued);
        }
        for period in self.try_schedule()?.coupon_periods() {
            let (start, end) = period.accrual_dates();
            if redemption_date <= start || redemption_date >= period.payment_date() {
                continue;
            }
            let elapsed = period
                .year_fraction(start, redemption_date.min(end), self.day_count)
                .map_err(|e| BondError::invalid_spec(e.to_string()))?;
            let fraction = if period.is_ex_coupon(settlement) {
                let full = period
                    .year_fraction(start, end, self.day_count)
                    .map_err(|e| BondError::invalid_spec(e.to_string()))?;
                elapsed.checked_sub(full)
            } else {
                Some(elapsed)
            }
            .ok_or_else(|| BondError::invalid_spec("accrual overflow"))?;
            let amount = self
                .coupon_rate
                .checked_mul(Decimal::ONE_HUNDRED)
                .and_then(|v| v.checked_mul(fraction))
                .ok_or_else(|| BondError::invalid_spec("accrued overflow"))?;
            accrued = accrued
                .checked_add(amount)
                .ok_or_else(|| BondError::invalid_spec("accrued overflow"))?;
        }
        Ok(accrued)
    }

    /// Checked actual cash amounts. Ex-coupon exclusion never removes principal.
    pub fn try_cash_flows(&self, from: Date) -> BondResult<Vec<BondCashFlow>> {
        let mut flows = Vec::new();
        let periods = self.try_schedule()?.coupon_periods();
        for (i, period) in periods.iter().enumerate() {
            if period.payment_date() <= from {
                continue;
            }
            let (start, end) = period.accrual_dates();
            let coupon = if self.frequency.is_zero() || period.is_ex_coupon(from) {
                Decimal::ZERO
            } else {
                let fraction = period
                    .year_fraction(start, end, self.day_count)
                    .map_err(|e| BondError::invalid_spec(e.to_string()))?;
                self.face_value
                    .checked_mul(self.coupon_rate)
                    .and_then(|v| v.checked_mul(fraction))
                    .ok_or_else(|| BondError::invalid_spec("coupon overflow"))?
            };
            let principal = if i + 1 == periods.len() {
                self.redemption_value
            } else {
                Decimal::ZERO
            };
            let amount = coupon
                .checked_add(principal)
                .ok_or_else(|| BondError::invalid_spec("cashflow overflow"))?;
            // Retain a zero ex-coupon entry for the yield time grid.
            let mut flow =
                BondCashFlow::coupon(period.payment_date(), amount).with_accrual(start, end);
            if !principal.is_zero() {
                flow.flow_type = crate::traits::CashFlowType::CouponAndPrincipal;
            }
            flows.push(flow);
        }
        Ok(flows)
    }

    /// The [`Bond::accrual_periods`] of this bond with `sinks`, in date order.
    pub(crate) fn accrual_periods_between_sinks(
        &self,
        settlement: Date,
        sinks: &[PrincipalCashflow],
    ) -> BondResult<Vec<AccrualPeriod>> {
        if self.frequency.is_zero() {
            return Err(BondError::invalid_spec("the bond pays no coupon"));
        }
        let mut accrual_periods = Vec::new();
        for period in self.try_schedule()?.coupon_periods() {
            // Already paid, so not the buyer's: a weekend coupon can be paid on the Friday,
            // before its period ends.
            if period.payment_date() <= settlement {
                continue;
            }
            let (period_start, period_end) = period.accrual_dates();
            let mut start = period_start.max(settlement);
            while start < period_end {
                let (repaid, left) = sinks.split_at(sinks.partition_point(|sink| {
                    sink.effective_date <= start || sink.payment_date <= settlement
                }));
                let (end, payment_date) = match left.first() {
                    Some(sink) if sink.effective_date < period_end => {
                        (sink.effective_date, sink.payment_date)
                    }
                    _ => (period_end, period.payment_date()),
                };
                accrual_periods.push(AccrualPeriod {
                    start,
                    end,
                    payment_date,
                    year_fraction: period
                        .year_fraction(start, end, self.day_count)
                        .map_err(|e| BondError::invalid_spec(e.to_string()))?,
                    outstanding_face: repaid
                        .last()
                        .map_or(self.face_value, |sink| sink.principal.after),
                });
                start = end;
            }
        }
        Ok(accrual_periods)
    }

    /// Prepare original entitled cash on this bond's coupon schedule.
    /// Principal between coupons does not reset the coupon discount clock.
    pub(crate) fn prepare_yield_cash(
        &self,
        settlement: Date,
        frequency: Frequency,
        cash: &[BondCashFlow],
    ) -> BondResult<crate::pricing::discount_time::PreparedDatedCash> {
        use rust_decimal::prelude::ToPrimitive;
        crate::traits::require_before_maturity(settlement, Some(self.maturity))?;
        if frequency.is_zero() {
            return Err(BondError::invalid_spec("zero yield frequency"));
        }
        if cash.is_empty() || cash.len() > convex_core::cashflows::MAX_SCHEDULE_PERIODS {
            return Err(BondError::invalid_spec(
                "bounded sorted future cash required",
            ));
        }
        // The bond's own cash is never after its last payment, which only ICMA's coupon
        // periods run past.
        let last_payment = self
            .try_schedule()?
            .coupon_periods()
            .last()
            .map(|period| period.payment_date());
        if self.day_count != DayCountConvention::ActActIcma
            && cash.last().map(|flow| flow.date) > last_payment
        {
            return Err(BondError::invalid_spec("no future yield cash"));
        }
        let dates: Vec<Date> = cash.iter().map(|flow| flow.date).collect();
        let times = self.yield_discount_times(settlement, &dates)?;
        let prepared = cash
            .iter()
            .zip(times)
            .map(|(flow, time)| {
                let amount = flow
                    .amount
                    .checked_div(self.face_value)
                    .and_then(|v| v.checked_mul(Decimal::ONE_HUNDRED))
                    .ok_or_else(|| BondError::invalid_spec("cashflow normalization overflow"))?
                    .to_f64()
                    .filter(|amount| amount.is_finite())
                    .ok_or_else(|| BondError::invalid_spec("cashflow conversion"))?;
                Ok((time, amount))
            })
            .collect::<BondResult<Vec<_>>>()?;
        Ok(crate::pricing::discount_time::PreparedDatedCash::from_validated_dates(prepared))
    }

    /// The time, in years from `settlement`, by which this bond's yield discounts a payment
    /// on each of `dates`: the clock [`Bond::yield_cash_flows`] prices the bond's own cash
    /// on, so a payment on a coupon date is discounted exactly as the bond's coupon is.
    ///
    /// An ACT/ACT ICMA bond counts coupon periods, which run on past maturity by whole
    /// periods. Any other day count is summed period by period from each period's start,
    /// which keeps 30/360's month-end rules; past the last payment, the last period's clock
    /// runs on.
    ///
    /// # Errors
    ///
    /// When settlement is not before maturity, or `dates` are not sorted, after settlement
    /// and at most [`MAX_SCHEDULE_PERIODS`](convex_core::cashflows::MAX_SCHEDULE_PERIODS).
    pub fn yield_discount_times(&self, settlement: Date, dates: &[Date]) -> BondResult<Vec<f64>> {
        use crate::pricing::discount_time::{interval, DatedYieldCash, DiscountTimeBasis};
        use rust_decimal::prelude::ToPrimitive;
        crate::traits::require_before_maturity(settlement, Some(self.maturity))?;
        let schedule = self.try_schedule()?;
        if dates.is_empty()
            || dates.len() > convex_core::cashflows::MAX_SCHEDULE_PERIODS
            || dates.windows(2).any(|pair| pair[0] > pair[1])
        {
            return Err(BondError::invalid_spec(
                "bounded sorted future dates required",
            ));
        }
        if self.day_count == DayCountConvention::ActActIcma {
            let last = dates[dates.len() - 1];
            let spec = schedule.spec();
            let reference_periods = convex_core::cashflows::generate_icma_reference_periods(
                spec,
                spec.start_date.min(settlement),
                spec.end_date.max(last),
            )
            .map_err(|error| BondError::invalid_spec(error.to_string()))?;
            let unit: Vec<_> = dates
                .iter()
                .map(|&date| DatedYieldCash {
                    date,
                    amount: convex_core::contracts::ExactDecimal::new(Decimal::ONE),
                })
                .collect();
            let timed = crate::pricing::discount_time::prepare_dated_cash(
                &unit,
                settlement,
                &DiscountTimeBasis::Icma {
                    schedule: spec.clone(),
                    reference_periods,
                },
            )?;
            return Ok(timed.into_iter().map(|(time, _)| time).collect());
        }
        let fraction = |a: Date, b: Date| self.day_count.to_day_count().year_fraction(a, b);
        let overflow = || BondError::invalid_spec("yield time overflow");
        let mut times = Vec::with_capacity(dates.len());
        // The time at `last`, which is settlement or the latest payment, and the start of
        // the period it fell in.
        let mut time = Decimal::ZERO;
        let mut last = settlement;
        let mut last_start = settlement;
        let mut remaining = dates;
        let mut push = |time: Decimal, start: Date, elapsed: Decimal, date: Date| {
            interval(settlement, date, false)?;
            // Subtraction preserves non-additive 30/360 boundary rules.
            let offset = fraction(start, date)
                .checked_sub(elapsed)
                .ok_or_else(overflow)?;
            let at = time.checked_add(offset).ok_or_else(overflow)?;
            if at < Decimal::ZERO {
                return Err(BondError::invalid_spec("negative yield time"));
            }
            times.push(
                at.to_f64()
                    .ok_or_else(|| BondError::invalid_spec("yield time conversion"))?,
            );
            Ok(())
        };
        for period in schedule.coupon_periods() {
            let payment = period.payment_date();
            if payment <= settlement {
                continue;
            }
            interval(settlement, payment, false)?;
            let (start, _) = period.accrual_dates();
            let elapsed = fraction(start, last);
            let within = remaining.partition_point(|date| *date <= payment);
            for &date in &remaining[..within] {
                push(time, start, elapsed, date)?;
            }
            remaining = &remaining[within..];
            time = time
                .checked_add(
                    fraction(start, payment)
                        .checked_sub(elapsed)
                        .ok_or_else(overflow)?,
                )
                .ok_or_else(overflow)?;
            last = payment;
            last_start = start;
        }
        if last == settlement {
            return Err(BondError::invalid_spec("no future yield cash"));
        }
        let elapsed = fraction(last_start, last);
        for &date in remaining {
            push(time, last_start, elapsed, date)?;
        }
        Ok(times)
    }
}

// Implement the Bond trait from traits/bond.rs
impl Bond for FixedRateBond {
    fn try_cash_flows(&self, from: Date) -> BondResult<Vec<BondCashFlow>> {
        FixedRateBond::try_cash_flows(self, from)
    }

    fn try_accrued_interest(&self, settlement: Date) -> BondResult<Decimal> {
        FixedRateBond::try_accrued_interest(self, settlement)
    }
    fn identifiers(&self) -> &BondIdentifiers {
        &self.identifiers
    }

    fn bond_type(&self) -> BondType {
        self.bond_type
    }

    fn currency(&self) -> Currency {
        self.currency
    }

    fn maturity(&self) -> Option<Date> {
        Some(self.maturity)
    }

    fn issue_date(&self) -> Date {
        self.issue_date
    }

    fn dated_date(&self) -> Date {
        self.dated_date
    }

    fn face_value(&self) -> Decimal {
        self.face_value
    }

    fn frequency(&self) -> Frequency {
        self.frequency
    }

    fn cash_flows(&self, from: Date) -> Vec<BondCashFlow> {
        self.try_cash_flows(from)
            .expect("checked fixed bond cashflows")
    }

    fn yield_cash_flows(
        &self,
        settlement: Date,
        frequency: Frequency,
    ) -> BondResult<crate::pricing::discount_time::PreparedDatedCash> {
        self.prepare_yield_cash(settlement, frequency, &self.try_cash_flows(settlement)?)
    }

    fn next_coupon_date(&self, after: Date) -> Option<Date> {
        let schedule = self.schedule();
        schedule.dates().iter().find(|&&d| d > after).copied()
    }

    fn previous_coupon_date(&self, before: Date) -> Option<Date> {
        let schedule = self.schedule();
        schedule
            .dates()
            .iter()
            .rev()
            .find(|&&d| d < before)
            .copied()
    }

    fn accrued_interest(&self, settlement: Date) -> Decimal {
        self.try_accrued_interest(settlement)
            .expect("checked fixed bond accrued")
    }

    fn accrual_periods(&self, settlement: Date) -> BondResult<Vec<AccrualPeriod>> {
        self.accrual_periods_between_sinks(settlement, &[])
    }

    fn day_count_convention(&self) -> &str {
        match self.day_count {
            DayCountConvention::Act360 => "ACT/360",
            DayCountConvention::Act365Fixed => "ACT/365F",
            DayCountConvention::Act365Leap => "ACT/365L",
            DayCountConvention::ActActIsda => "ACT/ACT ISDA",
            DayCountConvention::ActActIcma => "ACT/ACT ICMA",
            DayCountConvention::ActActAfb => "ACT/ACT AFB",
            DayCountConvention::Thirty360US => "30/360 US",
            DayCountConvention::Thirty360E => "30E/360",
            DayCountConvention::Thirty360EIsda => "30E/360 ISDA",
            DayCountConvention::Thirty360German => "30/360 German",
        }
    }

    fn calendar(&self) -> &CalendarId {
        &self.calendar
    }

    fn redemption_value(&self) -> Decimal {
        self.redemption_value
    }
}

// Implement FixedCouponBond trait
impl FixedCouponBond for FixedRateBond {
    fn coupon_rate(&self) -> Decimal {
        self.coupon_rate
    }

    fn coupon_frequency(&self) -> u32 {
        self.frequency.periods_per_year()
    }

    fn first_coupon_date(&self) -> Option<Date> {
        self.first_coupon_date.or_else(|| {
            let schedule = self.schedule();
            schedule.dates().get(1).copied()
        })
    }

    fn last_coupon_date(&self) -> Option<Date> {
        let schedule = self.schedule();
        let dates = schedule.dates();
        if dates.len() >= 2 {
            dates.get(dates.len() - 2).copied()
        } else {
            None
        }
    }

    fn is_ex_dividend(&self, settlement: Date) -> bool {
        self.schedule()
            .coupon_periods()
            .iter()
            .any(|p| p.payment_date() > settlement && p.is_ex_coupon(settlement))
    }
}

/// Builder for `FixedRateBond`.
///
/// Provides a fluent API for constructing fixed rate bonds with proper
/// validation and convention support.
#[derive(Debug, Clone, Default)]
pub struct FixedRateBondBuilder {
    identifiers: Option<BondIdentifiers>,
    coupon_rate: Option<Decimal>,
    maturity: Option<Date>,
    issue_date: Option<Date>,
    dated_date: Option<Date>,
    first_coupon_date: Option<Date>,
    penultimate_coupon_date: Option<Date>,
    frequency: Option<Frequency>,
    day_count: Option<DayCountConvention>,
    settlement_days: Option<u32>,
    calendar: Option<CalendarId>,
    business_day_convention: Option<BusinessDayConvention>,
    end_of_month: Option<bool>,
    currency: Option<Currency>,
    face_value: Option<Decimal>,
    redemption_value: Option<Decimal>,
    ex_dividend_days: Option<u32>,
    ex_coupon_rule: Option<convex_core::cashflows::ExCouponRule>,
    bond_type: Option<BondType>,
}

impl FixedRateBondBuilder {
    /// Creates a new builder with default values.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets the bond identifiers.
    #[must_use]
    pub fn identifiers(mut self, ids: BondIdentifiers) -> Self {
        self.identifiers = Some(ids);
        self
    }

    /// Sets the CUSIP identifier.
    ///
    /// # Errors
    ///
    /// Returns an error if the CUSIP is invalid.
    pub fn cusip(mut self, cusip: &str) -> Result<Self, IdentifierError> {
        let cusip = Cusip::new(cusip)?;
        self.identifiers = Some(BondIdentifiers::new().with_cusip(cusip));
        Ok(self)
    }

    /// Sets the CUSIP without validation.
    #[must_use]
    pub fn cusip_unchecked(mut self, cusip: &str) -> Self {
        let cusip = Cusip::new_unchecked(cusip);
        self.identifiers = Some(BondIdentifiers::new().with_cusip(cusip));
        self
    }

    /// Sets the coupon rate as a decimal (0.05 for 5%).
    #[must_use]
    pub fn coupon_rate(mut self, rate: Decimal) -> Self {
        self.coupon_rate = Some(rate);
        self
    }

    /// Sets the coupon rate as a percentage (5.0 for 5%).
    #[must_use]
    pub fn coupon_percent(mut self, percent: f64) -> Self {
        self.coupon_rate = Some(Decimal::try_from(percent / 100.0).unwrap_or(Decimal::ZERO));
        self
    }

    /// Sets the maturity date.
    #[must_use]
    pub fn maturity(mut self, date: Date) -> Self {
        self.maturity = Some(date);
        self
    }

    /// Sets the issue date.
    #[must_use]
    pub fn issue_date(mut self, date: Date) -> Self {
        self.issue_date = Some(date);
        self
    }

    /// Sets the dated date (interest accrual start).
    #[must_use]
    pub fn dated_date(mut self, date: Date) -> Self {
        self.dated_date = Some(date);
        self
    }

    /// Sets the first coupon date (for odd first coupon).
    #[must_use]
    pub fn first_coupon_date(mut self, date: Date) -> Self {
        self.first_coupon_date = Some(date);
        self
    }

    /// Sets the penultimate coupon date (for odd last coupon).
    #[must_use]
    pub fn penultimate_coupon_date(mut self, date: Date) -> Self {
        self.penultimate_coupon_date = Some(date);
        self
    }

    /// Sets the payment frequency.
    #[must_use]
    pub fn frequency(mut self, freq: Frequency) -> Self {
        self.frequency = Some(freq);
        self
    }

    /// Sets the day count convention.
    #[must_use]
    pub fn day_count(mut self, dc: DayCountConvention) -> Self {
        self.day_count = Some(dc);
        self
    }

    /// Sets the settlement days (T+n).
    #[must_use]
    pub fn settlement_days(mut self, days: u32) -> Self {
        self.settlement_days = Some(days);
        self
    }

    /// Sets the calendar for business day adjustments.
    #[must_use]
    pub fn calendar(mut self, cal: CalendarId) -> Self {
        self.calendar = Some(cal);
        self
    }

    /// Sets the business day convention.
    #[must_use]
    pub fn business_day_convention(mut self, convention: BusinessDayConvention) -> Self {
        self.business_day_convention = Some(convention);
        self
    }

    /// Sets the end-of-month rule.
    #[must_use]
    pub fn end_of_month(mut self, eom: bool) -> Self {
        self.end_of_month = Some(eom);
        self
    }

    /// Sets the currency.
    #[must_use]
    pub fn currency(mut self, currency: Currency) -> Self {
        self.currency = Some(currency);
        self
    }

    /// Sets the face value (default: 100).
    #[must_use]
    pub fn face_value(mut self, value: Decimal) -> Self {
        self.face_value = Some(value);
        self
    }

    /// Sets the redemption value, in the same units as the face (default: the face).
    #[must_use]
    pub fn redemption_value(mut self, value: Decimal) -> Self {
        self.redemption_value = Some(value);
        self
    }

    /// Sets the ex-dividend days.
    #[must_use]
    pub fn ex_dividend_days(mut self, days: u32) -> Self {
        self.ex_dividend_days = Some(days);
        self
    }

    /// Applies US Corporate bond conventions.
    ///
    /// - Day count: 30/360 US
    /// - Frequency: Semi-annual
    /// - Settlement: T+2
    /// - Calendar: SIFMA
    #[must_use]
    pub fn us_corporate(mut self) -> Self {
        let conv = conventions::us_corporate::investment_grade();
        self.frequency = Some(conv.frequency());
        self.day_count = Some(conv.day_count());
        self.settlement_days = Some(conv.settlement_days());
        self.calendar = Some(conv.calendar().clone());
        self.business_day_convention = Some(conv.business_day_convention());
        self.end_of_month = Some(conv.end_of_month());
        self.currency = Some(Currency::USD);
        self.bond_type = Some(BondType::FixedRateCorporate);
        self
    }

    /// Applies US Treasury note/bond conventions.
    ///
    /// - Day count: ACT/ACT ICMA
    /// - Frequency: Semi-annual
    /// - Settlement: T+1
    /// - Calendar: US Government
    #[must_use]
    pub fn us_treasury(mut self) -> Self {
        let conv = conventions::us_treasury::note_bond();
        self.frequency = Some(conv.frequency());
        self.day_count = Some(conv.day_count());
        self.settlement_days = Some(conv.settlement_days());
        self.calendar = Some(conv.calendar().clone());
        self.business_day_convention = Some(conv.business_day_convention());
        self.end_of_month = Some(conv.end_of_month());
        self.currency = Some(Currency::USD);
        self.bond_type = Some(BondType::TreasuryNote);
        self
    }

    /// Applies UK Gilt conventions.
    ///
    /// - Day count: ACT/ACT ICMA
    /// - Frequency: Semi-annual
    /// - Settlement: T+1
    /// - Ex-dividend: 7 business days
    #[must_use]
    pub fn uk_gilt(mut self) -> Self {
        let conv = conventions::uk_gilt::conventional();
        self.frequency = Some(conv.frequency());
        self.day_count = Some(conv.day_count());
        self.settlement_days = Some(conv.settlement_days());
        self.calendar = Some(conv.calendar().clone());
        self.business_day_convention = Some(conv.business_day_convention());
        self.end_of_month = Some(conv.end_of_month());
        self.ex_dividend_days = conv.ex_dividend_days();
        self.currency = Some(Currency::GBP);
        self.bond_type = Some(BondType::Gilt);
        self
    }

    /// Applies German Bund conventions.
    ///
    /// - Day count: ACT/ACT ICMA
    /// - Frequency: Annual
    /// - Settlement: T+2
    /// - Calendar: TARGET2
    #[must_use]
    pub fn german_bund(mut self) -> Self {
        let conv = conventions::german_bund::bund();
        self.frequency = Some(conv.frequency());
        self.day_count = Some(conv.day_count());
        self.settlement_days = Some(conv.settlement_days());
        self.calendar = Some(conv.calendar().clone());
        self.business_day_convention = Some(conv.business_day_convention());
        self.end_of_month = Some(conv.end_of_month());
        self.currency = Some(Currency::EUR);
        self.bond_type = Some(BondType::Bund);
        self
    }

    /// Set explicit ex-coupon offset, anchor and boundary semantics.
    #[must_use]
    pub fn ex_coupon_rule(mut self, rule: convex_core::cashflows::ExCouponRule) -> Self {
        self.ex_coupon_rule = Some(rule);
        self
    }

    /// Applies conventions from a `BondConventions` object.
    #[must_use]
    pub fn with_conventions(mut self, conv: &BondConventions) -> Self {
        self.frequency = Some(conv.frequency());
        self.day_count = Some(conv.day_count());
        self.settlement_days = Some(conv.settlement_days());
        self.calendar = Some(conv.calendar().clone());
        self.business_day_convention = Some(conv.business_day_convention());
        self.end_of_month = Some(conv.end_of_month());
        self.ex_dividend_days = conv.ex_dividend_days();
        self
    }

    /// Builds the `FixedRateBond`, its schedule on the calendar it names.
    ///
    /// # Errors
    ///
    /// Returns an error if required fields are missing or values are invalid.
    pub fn build(self) -> BondResult<FixedRateBond> {
        let bond = self.assemble()?;
        bond.try_schedule()?;
        Ok(bond)
    }

    /// Builds the `FixedRateBond`, its schedule on `calendar`, which the caller resolved for
    /// the calendar the bond names: the name is never looked up.
    ///
    /// # Errors
    ///
    /// Returns an error if required fields are missing or values are invalid.
    pub fn build_with_calendar(self, calendar: &dyn Calendar) -> BondResult<FixedRateBond> {
        let bond = self.assemble()?;
        bond.try_schedule_with_calendar(calendar)?;
        Ok(bond)
    }

    /// The bond, its schedule not yet generated.
    fn assemble(self) -> BondResult<FixedRateBond> {
        let identifiers = self
            .identifiers
            .ok_or_else(|| BondError::missing_field("identifiers"))?;
        let coupon_rate = self
            .coupon_rate
            .ok_or_else(|| BondError::missing_field("coupon_rate"))?;
        let maturity = self
            .maturity
            .ok_or_else(|| BondError::missing_field("maturity"))?;
        let issue_date = self
            .issue_date
            .ok_or_else(|| BondError::missing_field("issue_date"))?;

        // Validate
        if maturity <= issue_date {
            return Err(BondError::invalid_spec("maturity must be after issue_date"));
        }
        if coupon_rate < Decimal::ZERO {
            return Err(BondError::invalid_spec("coupon_rate cannot be negative"));
        }

        let face = self.face_value.unwrap_or(Decimal::ONE_HUNDRED);
        let redemption = self.redemption_value.unwrap_or(face);
        if face <= Decimal::ZERO
            || face > Decimal::from(1_000_000_000_000_000_000_i64)
            || redemption <= Decimal::ZERO
            || redemption > face * Decimal::TEN
            || coupon_rate > Decimal::TEN
            || self.ex_dividend_days.is_some_and(|v| v > 366)
        {
            return Err(BondError::invalid_spec(
                "invalid face/redemption/coupon/ex-coupon bounds",
            ));
        }
        let dated_date = self.dated_date.unwrap_or(issue_date);

        let bond = FixedRateBond {
            identifiers,
            coupon_rate,
            maturity,
            issue_date,
            dated_date,
            first_coupon_date: self.first_coupon_date,
            penultimate_coupon_date: self.penultimate_coupon_date,
            frequency: self.frequency.unwrap_or(Frequency::SemiAnnual),
            day_count: self.day_count.unwrap_or(DayCountConvention::Thirty360US),
            settlement_days: self.settlement_days.unwrap_or(2),
            calendar: self.calendar.unwrap_or_else(CalendarId::sifma),
            business_day_convention: self
                .business_day_convention
                .unwrap_or(BusinessDayConvention::Following),
            end_of_month: self.end_of_month.unwrap_or(true),
            currency: self.currency.unwrap_or(Currency::USD),
            face_value: face,
            redemption_value: redemption,
            ex_dividend_days: self.ex_dividend_days,
            ex_coupon_rule: self.ex_coupon_rule,
            bond_type: self.bond_type.unwrap_or(BondType::FixedRateCorporate),
            schedule: OnceCell::new(),
        };
        Ok(bond)
    }
}

/// Helper function to convert `DayCountConvention` to string for serialization.
fn day_count_to_string(dc: &DayCountConvention) -> &'static str {
    match dc {
        DayCountConvention::Act360 => "Act360",
        DayCountConvention::Act365Fixed => "Act365Fixed",
        DayCountConvention::Act365Leap => "Act365Leap",
        DayCountConvention::ActActIsda => "ActActIsda",
        DayCountConvention::ActActIcma => "ActActIcma",
        DayCountConvention::ActActAfb => "ActActAfb",
        DayCountConvention::Thirty360US => "Thirty360US",
        DayCountConvention::Thirty360E => "Thirty360E",
        DayCountConvention::Thirty360EIsda => "Thirty360EIsda",
        DayCountConvention::Thirty360German => "Thirty360German",
    }
}

// Implement Serialize manually to skip the OnceCell and handle DayCountConvention
impl Serialize for FixedRateBond {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        use serde::ser::SerializeStruct;
        let mut state = serializer.serialize_struct("FixedRateBond", 19)?;
        state.serialize_field("identifiers", &self.identifiers)?;
        state.serialize_field("coupon_rate", &self.coupon_rate)?;
        state.serialize_field("maturity", &self.maturity)?;
        state.serialize_field("issue_date", &self.issue_date)?;
        state.serialize_field("dated_date", &self.dated_date)?;
        state.serialize_field("first_coupon_date", &self.first_coupon_date)?;
        state.serialize_field("penultimate_coupon_date", &self.penultimate_coupon_date)?;
        state.serialize_field("frequency", &self.frequency)?;
        state.serialize_field("day_count", &day_count_to_string(&self.day_count))?;
        state.serialize_field("settlement_days", &self.settlement_days)?;
        state.serialize_field("calendar", &self.calendar)?;
        state.serialize_field("business_day_convention", &self.business_day_convention)?;
        state.serialize_field("end_of_month", &self.end_of_month)?;
        state.serialize_field("currency", &self.currency)?;
        state.serialize_field("face_value", &self.face_value)?;
        state.serialize_field("redemption_value", &self.redemption_value)?;
        state.serialize_field("ex_dividend_days", &self.ex_dividend_days)?;
        state.serialize_field("ex_coupon_rule", &self.ex_coupon_rule)?;
        state.serialize_field("bond_type", &self.bond_type)?;
        state.end()
    }
}

// Implement Deserialize manually to initialize the OnceCell and handle DayCountConvention
impl<'de> Deserialize<'de> for FixedRateBond {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct FixedRateBondData {
            identifiers: BondIdentifiers,
            coupon_rate: Decimal,
            maturity: Date,
            issue_date: Date,
            dated_date: Date,
            first_coupon_date: Option<Date>,
            penultimate_coupon_date: Option<Date>,
            frequency: Frequency,
            day_count: String,
            settlement_days: u32,
            calendar: CalendarId,
            business_day_convention: BusinessDayConvention,
            end_of_month: bool,
            currency: Currency,
            face_value: Decimal,
            redemption_value: Decimal,
            ex_dividend_days: Option<u32>,
            #[serde(default)]
            ex_coupon_rule: Option<convex_core::cashflows::ExCouponRule>,
            bond_type: BondType,
        }

        let data = FixedRateBondData::deserialize(deserializer)?;
        let bond = FixedRateBond {
            identifiers: data.identifiers,
            coupon_rate: data.coupon_rate,
            maturity: data.maturity,
            issue_date: data.issue_date,
            dated_date: data.dated_date,
            first_coupon_date: data.first_coupon_date,
            penultimate_coupon_date: data.penultimate_coupon_date,
            frequency: data.frequency,
            day_count: data.day_count.parse().map_err(serde::de::Error::custom)?,
            settlement_days: data.settlement_days,
            calendar: data.calendar,
            business_day_convention: data.business_day_convention,
            end_of_month: data.end_of_month,
            currency: data.currency,
            face_value: data.face_value,
            redemption_value: data.redemption_value,
            ex_dividend_days: data.ex_dividend_days,
            ex_coupon_rule: data.ex_coupon_rule,
            bond_type: data.bond_type,
            schedule: OnceCell::new(),
        };
        bond.try_schedule().map_err(serde::de::Error::custom)?;
        Ok(bond)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;

    /// Helper to create a date.
    fn date(y: i32, m: u32, d: u32) -> Date {
        Date::from_ymd(y, m, d).unwrap()
    }

    #[test]
    fn a_bond_redeems_at_its_face_unless_told_otherwise() {
        let builder = FixedRateBond::builder()
            .cusip_unchecked("REDEEMED")
            .coupon_rate(dec!(0.05))
            .maturity(date(2035, 1, 15))
            .issue_date(date(2025, 1, 15))
            .us_corporate()
            .face_value(dec!(1000));
        let last_payment = |builder: FixedRateBondBuilder| {
            let flows = builder.build().unwrap().cash_flows(date(2025, 4, 15));
            flows.last().unwrap().amount
        };
        assert_eq!(last_payment(builder.clone()), dec!(1025));
        assert_eq!(
            last_payment(builder.redemption_value(dec!(1020))),
            dec!(1045)
        );
    }

    /// The yield's clock at any date is the clock its own cash is priced on, and runs on past
    /// maturity: by the last period's day count, or for ICMA by whole coupon periods.
    #[test]
    fn the_yield_clock_at_the_bonds_cash_dates_is_its_own_and_runs_on_past_maturity() {
        let settlement = date(2026, 12, 18);
        for (day_count, past_maturity) in [
            // 30/360 from Sunday 15 June 2031 to Monday the 16th.
            (DayCountConvention::Thirty360US, 1.0 / 360.0),
            // One day of the coupon period from 15 June to 15 December 2031, 183 days long,
            // at two periods a year.
            (DayCountConvention::ActActIcma, 1.0 / 183.0 / 2.0),
        ] {
            let bond = FixedRateBond::builder()
                .cusip_unchecked("YIELDCLOCK")
                .coupon_rate(dec!(0.045))
                .maturity(date(2031, 6, 15))
                .issue_date(date(2021, 6, 15))
                .us_corporate()
                .day_count(day_count)
                .business_day_convention(BusinessDayConvention::Unadjusted)
                .build()
                .unwrap();
            let own = bond
                .yield_cash_flows(settlement, Frequency::SemiAnnual)
                .unwrap();
            let dates: Vec<Date> = bond
                .try_cash_flows(settlement)
                .unwrap()
                .iter()
                .map(|flow| flow.date)
                .collect();
            let times = bond.yield_discount_times(settlement, &dates).unwrap();
            assert_eq!(
                times,
                own.discount_cash()
                    .iter()
                    .map(|(time, _)| *time)
                    .collect::<Vec<_>>()
            );
            let beyond = bond
                .yield_discount_times(settlement, &[date(2031, 6, 15), date(2031, 6, 16)])
                .unwrap();
            assert!(
                (beyond[1] - beyond[0] - past_maturity).abs() < 1e-15,
                "{day_count:?}"
            );
            assert!(bond
                .yield_discount_times(settlement, &[date(2031, 6, 16), date(2031, 6, 15)])
                .is_err());
            assert!(bond
                .yield_discount_times(settlement, &[settlement])
                .is_err());
        }
    }

    /// A settlement on or after maturity leaves no cash to yield, and is refused as such, not as
    /// a schedule with no cash in it.
    #[test]
    fn a_settlement_on_or_after_maturity_is_refused_as_one() {
        let bond = FixedRateBond::builder()
            .cusip_unchecked("MATURED")
            .coupon_rate(dec!(0.05))
            .maturity(date(2035, 1, 15))
            .issue_date(date(2025, 1, 15))
            .us_corporate()
            .build()
            .unwrap();
        for settlement in [date(2035, 1, 15), date(2035, 6, 15)] {
            assert!(matches!(
                bond.yield_cash_flows(settlement, Frequency::SemiAnnual),
                Err(BondError::SettlementAfterMaturity { .. })
            ));
        }
        assert!(bond
            .yield_cash_flows(date(2034, 12, 15), Frequency::SemiAnnual)
            .is_ok());
    }

    #[test]
    fn test_fixed_rate_bond_builder() {
        let bond = FixedRateBond::builder()
            .cusip_unchecked("097023AH7")
            .coupon_percent(7.5)
            .maturity(date(2025, 6, 15))
            .issue_date(date(2005, 5, 31))
            .us_corporate()
            .build()
            .unwrap();

        assert_eq!(bond.coupon_rate(), dec!(0.075));
        assert_eq!(bond.coupon_frequency(), 2);
        assert_eq!(bond.frequency(), Frequency::SemiAnnual);
        assert_eq!(bond.day_count(), DayCountConvention::Thirty360US);
        assert_eq!(bond.settlement_days(), 2);
    }

    #[test]
    fn test_coupon_per_period() {
        let bond = FixedRateBond::builder()
            .cusip_unchecked("TEST12345")
            .coupon_percent(5.0)
            .maturity(date(2030, 6, 15))
            .issue_date(date(2020, 6, 15))
            .frequency(Frequency::SemiAnnual)
            .face_value(dec!(100))
            .build()
            .unwrap();

        // 5% annual coupon, semi-annual = 2.50 per period
        assert_eq!(bond.coupon_per_period(), dec!(2.5));
    }

    #[test]
    fn test_cash_flows() {
        let bond = FixedRateBond::builder()
            .cusip_unchecked("TEST12345")
            .coupon_percent(5.0)
            .maturity(date(2025, 6, 15))
            .issue_date(date(2020, 6, 15))
            .frequency(Frequency::SemiAnnual)
            .build()
            .unwrap();

        let settlement = date(2024, 1, 1);
        let flows = bond.cash_flows(settlement);

        // Should have remaining coupon payments plus final
        assert!(!flows.is_empty());

        // Last flow should include principal
        let last = flows.last().unwrap();
        assert!(last.is_principal());

        // All flows should have accrual periods
        for flow in &flows {
            assert!(flow.accrual_start.is_some());
            assert!(flow.accrual_end.is_some());
        }
    }

    /// Boeing 7.5% 06/15/2025 - Bloomberg YAS validation
    ///
    /// Settlement: 04/29/2020
    /// Last coupon: 12/15/2019
    /// Next coupon: 06/15/2020
    ///
    /// 30/360 US calculation:
    /// Dec 15 to Apr 29:
    /// - Dec: 15 days (15 to 30)
    /// - Jan: 30 days
    /// - Feb: 30 days
    /// - Mar: 30 days
    /// - Apr: 29 days
    ///
    /// Total: 134 days
    ///
    /// Period: Dec 15 to Jun 15 = 180 days (30/360)
    /// Coupon per period = 100 * 0.075 / 2 = 3.75
    /// Accrued = 3.75 * 134/180 = 2.791667 per $100 face
    /// Accrued = 27,916.67 per $1M face
    #[test]
    fn test_boeing_bond_accrued() {
        let bond = FixedRateBond::builder()
            .cusip_unchecked("097023AH7")
            .coupon_percent(7.5)
            .maturity(date(2025, 6, 15))
            .issue_date(date(2005, 5, 31))
            .us_corporate()
            .build()
            .unwrap();

        let settlement = date(2020, 4, 29);
        let accrued_per_100 = bond.accrued_interest(settlement);

        // Expected: 3.75 * 134/180 = 2.7916666...
        // With some tolerance for rounding
        assert!(
            accrued_per_100 > dec!(2.79) && accrued_per_100 < dec!(2.80),
            "Accrued per $100 = {} (expected ~2.79166)",
            accrued_per_100
        );

        // Per $1M face value (10,000 units of $100)
        let accrued_per_1m = accrued_per_100 * Decimal::from(10_000);
        assert!(
            accrued_per_1m > dec!(27900) && accrued_per_1m < dec!(28000),
            "Accrued per $1M = {} (expected ~27916.67)",
            accrued_per_1m
        );
    }

    #[test]
    fn test_us_treasury_conventions() {
        let bond = FixedRateBond::builder()
            .cusip_unchecked("912828Z229")
            .coupon_percent(2.5)
            .maturity(date(2030, 5, 15))
            .issue_date(date(2020, 5, 15))
            .us_treasury()
            .build()
            .unwrap();

        assert_eq!(bond.day_count(), DayCountConvention::ActActIcma);
        assert_eq!(bond.settlement_days(), 1);
        assert_eq!(bond.bond_type(), BondType::TreasuryNote);
    }

    #[test]
    fn an_ex_coupon_flow_is_kept_at_nothing_and_its_period_still_accrues() {
        let bond = FixedRateBond::builder()
            .cusip_unchecked("GILT00002")
            .coupon_percent(4.0)
            .maturity(date(2030, 1, 15))
            .issue_date(date(2020, 1, 15))
            .uk_gilt()
            .build()
            .unwrap();
        // Three business days before the January coupon: inside the gilt's ex-coupon period.
        let flows = bond.cash_flows(date(2025, 1, 10));
        assert_eq!(
            (flows[0].date, flows[0].amount),
            (date(2025, 1, 15), Decimal::ZERO)
        );
        let periods = bond.accrual_periods(date(2025, 1, 10)).unwrap();
        assert_eq!(periods.len(), flows.len());
        assert_eq!(
            (periods[0].start, periods[0].payment_date),
            (date(2025, 1, 10), flows[0].date)
        );
    }

    #[test]
    fn test_uk_gilt_conventions() {
        let bond = FixedRateBond::builder()
            .cusip_unchecked("GILT00001")
            .coupon_percent(4.0)
            .maturity(date(2030, 1, 15))
            .issue_date(date(2020, 1, 15))
            .uk_gilt()
            .build()
            .unwrap();

        assert_eq!(bond.day_count(), DayCountConvention::ActActIcma);
        assert_eq!(bond.ex_dividend_days(), Some(7));
        assert_eq!(bond.currency(), Currency::GBP);
    }

    #[test]
    fn test_missing_fields() {
        let result = FixedRateBond::builder().build();
        assert!(result.is_err());

        let result = FixedRateBond::builder()
            .cusip_unchecked("TEST")
            .coupon_percent(5.0)
            .build();
        assert!(result.is_err()); // Missing maturity
    }

    #[test]
    fn test_invalid_coupon_rate() {
        let result = FixedRateBond::builder()
            .cusip_unchecked("TEST12345")
            .coupon_rate(dec!(-0.05))
            .maturity(date(2030, 1, 1))
            .issue_date(date(2020, 1, 1))
            .build();

        assert!(result.is_err());
    }

    #[test]
    fn test_invalid_dates() {
        let result = FixedRateBond::builder()
            .cusip_unchecked("TEST12345")
            .coupon_percent(5.0)
            .maturity(date(2020, 1, 1))
            .issue_date(date(2025, 1, 1)) // Issue after maturity
            .build();

        assert!(result.is_err());
    }

    #[test]
    fn test_bond_trait_methods() {
        let bond = FixedRateBond::builder()
            .cusip_unchecked("TEST12345")
            .coupon_percent(5.0)
            .maturity(date(2030, 6, 15))
            .issue_date(date(2020, 6, 15))
            .build()
            .unwrap();

        assert_eq!(bond.maturity(), Some(date(2030, 6, 15)));
        assert_eq!(bond.issue_date(), date(2020, 6, 15));
        assert_eq!(bond.face_value(), Decimal::ONE_HUNDRED);
        assert_eq!(bond.redemption_value(), Decimal::ONE_HUNDRED);
        assert!(!bond.has_matured(date(2025, 1, 1)));
        assert!(bond.has_matured(date(2031, 1, 1)));
    }

    #[test]
    fn test_next_previous_coupon_dates() {
        let bond = FixedRateBond::builder()
            .cusip_unchecked("TEST12345")
            .coupon_percent(5.0)
            .maturity(date(2025, 6, 15))
            .issue_date(date(2020, 6, 15))
            .frequency(Frequency::SemiAnnual)
            .build()
            .unwrap();

        let settlement = date(2024, 3, 1);

        // Next coupon should be Jun 15, 2024
        let next = bond.next_coupon_date(settlement);
        assert!(next.is_some());

        // Previous coupon should be Dec 15, 2023
        let prev = bond.previous_coupon_date(settlement);
        assert!(prev.is_some());
    }

    /// Test accrued interest for annual bond with short first coupon period.
    ///
    /// Bond: 3.375% annual coupon
    /// Issue date: Sep 10, 2025
    /// Maturity: Mar 10, 2032
    /// First coupon: Mar 10, 2026 (only 6 months from issue - short first stub)
    ///
    /// For a regular annual bond, the period coupon is 3.375.
    /// But for this short first period (6 months instead of 12), the first
    /// coupon should be prorated to ~1.6875.
    ///
    /// Settlement: Dec 8, 2025
    /// Days accrued (30/360): Sep 10 to Dec 8 = 88 days
    /// Reference period (regular annual): 360 days
    /// Accrued = 3.375 * 88 / 360 = 0.825 (approximately)
    #[test]
    fn test_short_first_coupon_accrued() {
        // Annual bond with short first coupon (6 months instead of 12)
        let bond = FixedRateBond::builder()
            .cusip_unchecked("SHORTFIRST")
            .coupon_percent(3.375)
            .maturity(date(2032, 3, 10))
            .issue_date(date(2025, 9, 10))
            .frequency(Frequency::Annual)
            .day_count(DayCountConvention::Thirty360US)
            .build()
            .unwrap();

        let settlement = date(2025, 12, 8);
        let accrued = bond.accrued_interest(settlement);

        // The short first period should be detected (6 months vs 12 months regular)
        // Accrued should be calculated on the prorated coupon
        // Regular period = 360 days (30/360 annual)
        // Accrued days = 88 (Sep 10 to Dec 8)
        // Expected accrued ≈ 3.375 * 88/360 = 0.825

        // Allow some tolerance for day count conventions
        assert!(
            accrued > dec!(0.8) && accrued < dec!(0.9),
            "Accrued = {} (expected ~0.825 for short first coupon)",
            accrued
        );

        // Compare with a regular semi-annual bond with same dates (should match closely)
        let semi_bond = FixedRateBond::builder()
            .cusip_unchecked("SEMIANNUAL")
            .coupon_percent(3.375)
            .maturity(date(2032, 3, 10))
            .issue_date(date(2025, 9, 10))
            .frequency(Frequency::SemiAnnual)
            .day_count(DayCountConvention::Thirty360US)
            .build()
            .unwrap();

        let semi_accrued = semi_bond.accrued_interest(settlement);

        // The annual bond with short first should have similar accrued to semi-annual
        // since both have a 6-month first period
        let diff = (accrued - semi_accrued).abs();
        assert!(
            diff < dec!(0.1),
            "Annual short first ({}) should be close to semi-annual ({}), diff = {}",
            accrued,
            semi_accrued,
            diff
        );
    }

    /// Test accrued interest for annual bond with LONG first coupon period.
    ///
    /// Bond: 5% annual coupon
    /// Issue date: Jan 15, 2025
    /// Maturity: Sep 15, 2030
    /// First coupon: Sep 15, 2026 (20 months from issue - long first stub)
    ///
    /// For a regular annual bond, the period coupon is 5.0.
    /// For this long first period (~20 months), the first coupon is larger than regular.
    #[test]
    fn test_long_first_coupon_accrued() {
        // Annual bond with long first coupon (20 months instead of 12)
        let bond = FixedRateBond::builder()
            .cusip_unchecked("LONGFIRST")
            .coupon_percent(5.0)
            .maturity(date(2030, 9, 15))
            .issue_date(date(2025, 1, 15))
            .frequency(Frequency::Annual)
            .day_count(DayCountConvention::Thirty360US)
            .build()
            .unwrap();

        // Settlement 6 months into the long first period
        let settlement = date(2025, 7, 15);
        let accrued = bond.accrued_interest(settlement);

        // Accrued should be calculated proportionally to the reference period
        // 6 months into a 20-month period
        // Using year fraction approach: accrued = 5.0 * (6/12) = 2.5 approximately
        // (Reference period is 12 months for annual)
        println!("Long first accrued: {}", accrued);

        // Allow reasonable range
        assert!(
            accrued > dec!(2.0) && accrued < dec!(3.0),
            "Accrued = {} (expected ~2.5 for 6 months into long first)",
            accrued
        );
    }

    /// Test that regular bonds (no stub) still work correctly.
    ///
    /// Bond: 4% semi-annual coupon
    /// Issue date: Jun 15, 2020
    /// Maturity: Jun 15, 2030
    /// Regular schedule with no stubs
    #[test]
    fn test_regular_bond_no_stub() {
        let bond = FixedRateBond::builder()
            .cusip_unchecked("REGULAR01")
            .coupon_percent(4.0)
            .maturity(date(2030, 6, 15))
            .issue_date(date(2020, 6, 15))
            .frequency(Frequency::SemiAnnual)
            .day_count(DayCountConvention::Thirty360US)
            .build()
            .unwrap();

        // Settlement 3 months into a regular period
        let settlement = date(2025, 9, 15);
        let accrued = bond.accrued_interest(settlement);

        // Semi-annual coupon = 4% / 2 = 2% = 2.0 per period
        // 3 months of 6 months = 50%
        // Accrued = 2.0 * 0.5 = 1.0
        println!("Regular bond accrued: {}", accrued);

        assert!(
            accrued > dec!(0.9) && accrued < dec!(1.1),
            "Accrued = {} (expected ~1.0 for regular bond)",
            accrued
        );

        // Verify cash flows are all regular (2.0 per period)
        use crate::traits::CashFlowType;
        let flows = bond.cash_flows(date(2025, 1, 1));
        let coupon_flows: Vec<_> = flows
            .iter()
            .filter(|cf| cf.flow_type == CashFlowType::Coupon)
            .collect();

        for cf in &coupon_flows {
            let diff = (cf.amount - dec!(2.0)).abs();
            assert!(
                diff < dec!(0.01),
                "Regular coupon should be 2.0, got {}",
                cf.amount
            );
        }
    }

    /// Test short first coupon for semi-annual bond.
    ///
    /// Bond: 6% semi-annual coupon
    /// Issue date: Apr 15, 2025
    /// Maturity: Jul 15, 2030
    /// First coupon: Jul 15, 2025 (3 months - short first stub)
    #[test]
    fn test_short_first_coupon_semiannual() {
        let bond = FixedRateBond::builder()
            .cusip_unchecked("SHORTSEMI")
            .coupon_percent(6.0)
            .maturity(date(2030, 7, 15))
            .issue_date(date(2025, 4, 15))
            .frequency(Frequency::SemiAnnual)
            .day_count(DayCountConvention::Thirty360US)
            .build()
            .unwrap();

        // Settlement 2 months into the short first period
        let settlement = date(2025, 6, 15);
        let accrued = bond.accrued_interest(settlement);

        // Short first period: Apr 15 to Jul 15 = 3 months (vs regular 6 months)
        // 2 months accrued in 3-month period, proportional to 12-month reference
        // Accrued = 6% * (2/12) = 1.0 approximately
        println!("Short semi-annual accrued: {}", accrued);

        assert!(
            accrued > dec!(0.9) && accrued < dec!(1.2),
            "Accrued = {} (expected ~1.0 for short first semi-annual)",
            accrued
        );

        // Verify first cash flow is prorated
        let flows = bond.cash_flows(date(2025, 4, 15));
        let first_coupon = flows.first().unwrap();
        // First coupon should be ~1.5 (half of regular 3.0 for 3 months)
        println!("First coupon amount: {}", first_coupon.amount);

        assert!(
            first_coupon.amount > dec!(1.0) && first_coupon.amount < dec!(2.0),
            "First short stub coupon should be ~1.5, got {}",
            first_coupon.amount
        );
    }

    /// Test that cash flows are correctly generated for short first stub.
    #[test]
    fn test_cash_flows_short_first_stub() {
        // Annual bond: Sep 10, 2025 to Mar 10, 2032
        // First coupon Mar 10, 2026 (6 months - short stub)
        // Subsequent coupons are regular (12 months each)
        let bond = FixedRateBond::builder()
            .cusip_unchecked("CFTEST001")
            .coupon_percent(3.375)
            .maturity(date(2032, 3, 10))
            .issue_date(date(2025, 9, 10))
            .frequency(Frequency::Annual)
            .day_count(DayCountConvention::Thirty360US)
            .build()
            .unwrap();

        let flows = bond.cash_flows(date(2025, 9, 10));
        println!("Cash flows:");
        for cf in &flows {
            println!("  {} - {} ({:?})", cf.date, cf.amount, cf.flow_type);
        }

        // Should have 7 cash flows:
        // Mar 2026 (short stub ~1.69), Mar 2027-2031 (regular 3.375 each), Mar 2032 (3.375 + 100)
        assert_eq!(flows.len(), 7, "Expected 7 cash flows");

        // First coupon should be prorated (~half of 3.375)
        let first_coupon = &flows[0];
        assert!(
            first_coupon.amount > dec!(1.5) && first_coupon.amount < dec!(2.0),
            "First coupon should be ~1.69 (6-month stub), got {}",
            first_coupon.amount
        );

        // Second through sixth coupons should be regular (3.375)
        for (i, cf) in flows.iter().enumerate().skip(1).take(5) {
            let diff = (cf.amount - dec!(3.375)).abs();
            assert!(
                diff < dec!(0.01),
                "Coupon {} should be 3.375, got {}",
                i + 1,
                cf.amount
            );
        }

        // Final cash flow should be coupon + principal
        let final_cf = flows.last().unwrap();
        assert!(
            final_cf.amount > dec!(103) && final_cf.amount < dec!(104),
            "Final cash flow should be ~103.375, got {}",
            final_cf.amount
        );
    }

    /// Test quarterly bond with short first stub.
    #[test]
    fn test_quarterly_short_first() {
        // Quarterly bond with 1-month first stub
        let bond = FixedRateBond::builder()
            .cusip_unchecked("QUARTERLY")
            .coupon_percent(4.0)
            .maturity(date(2027, 3, 15))
            .issue_date(date(2025, 2, 15))
            .frequency(Frequency::Quarterly)
            .day_count(DayCountConvention::Thirty360US)
            .build()
            .unwrap();

        // First coupon Mar 15, 2025 (1 month from Feb 15)
        // Regular quarterly coupon = 4% / 4 = 1.0
        let flows = bond.cash_flows(date(2025, 2, 15));

        // First coupon should be ~0.333 (1 month of 3-month period)
        let first_coupon = &flows[0];
        println!("Quarterly first coupon: {}", first_coupon.amount);

        assert!(
            first_coupon.amount > dec!(0.2) && first_coupon.amount < dec!(0.5),
            "First quarterly stub should be ~0.33, got {}",
            first_coupon.amount
        );

        // Settlement halfway through first period
        let settlement = date(2025, 3, 1);
        let accrued = bond.accrued_interest(settlement);
        println!("Quarterly accrued (14 days): {}", accrued);

        // Should be proportional to reference period
        assert!(
            accrued > dec!(0.1) && accrued < dec!(0.2),
            "Accrued should be ~0.15, got {}",
            accrued
        );
    }
}
