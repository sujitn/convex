//! Callable bond implementation.
//!
//! Provides callable bonds with:
//! - Call schedule with step-down prices
//! - Optional put schedule
//! - Yield to call (YTC) calculation
//! - Yield to worst (YTW) calculation
//! - Make-whole call price calculation

use convex_core::types::{Currency, Date, Frequency};
use convex_math::portable;
use convex_math::solvers::{newton_raphson, SolverConfig};
use rust_decimal::prelude::ToPrimitive;
use rust_decimal::Decimal;

use crate::error::{BondError, BondResult};
use crate::instruments::{Compounding, FixedRateBond};
use crate::pricing::yield_cash::{value_dated_cash, CashYieldCompounding};
use crate::pricing::zero::from_continuous;
use crate::traits::{AccrualPeriod, Bond, BondCashFlow, EmbeddedOptionBond, FixedCouponBond};
use crate::types::{BondIdentifiers, BondType, CalendarId, CallSchedule, CallType, PutSchedule};

/// A callable bond wrapping a fixed rate bond with call/put schedules.
///
/// Callable bonds give the issuer the right to redeem the bond prior to maturity.
/// This implementation supports:
/// - American-style (continuous) calls
/// - Bermudan-style (periodic) calls
/// - European-style (single date) calls
/// - Make-whole calls (treasury + spread), up to the first scheduled call
/// - Step-down call schedules
///
/// # Performance
///
/// - YTC calculation: < 5μs
/// - YTW calculation: < 50μs
/// - Call date enumeration: < 1μs
///
/// # Example
///
/// ```rust,ignore
/// use convex_bonds::instruments::{CallableBond, FixedRateBond};
/// use convex_bonds::types::{CallSchedule, CallType, CallEntry};
///
/// // Create underlying bond
/// let base = FixedRateBond::builder()
///     .cusip_unchecked("123456789")
///     .coupon_percent(5.0)
///     .maturity(date!(2030-06-15))
///     .issue_date(date!(2020-06-15))
///     .us_corporate()
///     .build()?;
///
/// // Add call schedule
/// let call_schedule = CallSchedule::new(CallType::American)
///     .with_entry(CallEntry::new(date!(2025-06-15), 102.0))
///     .with_entry(CallEntry::new(date!(2027-06-15), 101.0))
///     .with_entry(CallEntry::new(date!(2028-06-15), 100.0));
///
/// let callable = CallableBond::new(base, call_schedule);
///
/// // Calculate yields
/// let ytc = callable.yield_to_first_call(dec!(101.5), settlement)?;
/// let ytw = callable.yield_to_worst(dec!(101.5), settlement)?;
/// ```
#[derive(Debug, Clone)]
pub struct CallableBond {
    /// Underlying fixed-rate bond
    base: FixedRateBond,
    /// Optional call schedule. `None` means the bond carries only a put
    /// schedule (put-only); a call_schedule of `Some(_)` may still be a
    /// callable+puttable when `put_schedule` is also `Some(_)`.
    call_schedule: Option<CallSchedule>,
    /// Optional put schedule
    put_schedule: Option<PutSchedule>,
}

impl CallableBond {
    /// Creates a new callable bond with the given base bond and call schedule.
    #[must_use]
    pub fn new(base: FixedRateBond, call_schedule: CallSchedule) -> Self {
        Self {
            base,
            call_schedule: Some(call_schedule),
            put_schedule: None,
        }
    }

    /// Creates a bond that is puttable and not callable.
    #[must_use]
    pub fn new_putable(base: FixedRateBond, put_schedule: PutSchedule) -> Self {
        Self {
            base,
            call_schedule: None,
            put_schedule: Some(put_schedule),
        }
    }

    /// Creates a builder for callable bonds.
    #[must_use]
    pub fn builder() -> CallableBondBuilder {
        CallableBondBuilder::default()
    }

    /// Adds a put schedule to the callable bond.
    #[must_use]
    pub fn with_put_schedule(mut self, put_schedule: PutSchedule) -> Self {
        self.put_schedule = Some(put_schedule);
        self
    }

    /// Returns a reference to the underlying bond.
    #[must_use]
    pub fn base_bond(&self) -> &FixedRateBond {
        &self.base
    }

    /// Complete checked fixed-price call/put terms. Unsupported triggers or
    /// make-whole inputs fail instead of becoming ordinary fixed-price calls.
    pub fn contract_terms(
        &self,
    ) -> Result<crate::contracts::BondTerms, crate::contracts::BondContractError> {
        let terms = self.exercise_terms()?;
        // Validate before exporting terms; reconstruction runs these checks again.
        terms.clone().build()?;
        Ok(terms)
    }

    /// [`CallableBond::contract_terms`], validated on `calendars`, which the caller
    /// resolved for the calendars the bond names: no name is looked up.
    pub fn contract_terms_with_calendars(
        &self,
        calendars: &crate::contracts::BondCalendars<'_>,
    ) -> Result<crate::contracts::BondTerms, crate::contracts::BondContractError> {
        let terms = self.exercise_terms()?;
        terms.clone().build_with_calendars(calendars)?;
        Ok(terms)
    }

    /// The base bond's terms with its calls and puts, not yet validated as a contract.
    fn exercise_terms(
        &self,
    ) -> Result<crate::contracts::BondTerms, crate::contracts::BondContractError> {
        let mut terms = self.base.contract_terms()?;
        if let Some(schedule) = &self.call_schedule {
            terms.exercise.extend(crate::contracts::call_terms(
                schedule,
                terms.schedule.end_date,
            )?);
        }
        if let Some(schedule) = &self.put_schedule {
            terms.exercise.extend(crate::contracts::put_terms(
                schedule,
                terms.schedule.end_date,
            )?);
        }
        if terms.exercise.is_empty() {
            return Err(crate::contracts::invalid(
                "exercise",
                "optional bond needs exercise terms",
            ));
        }
        Ok(terms)
    }

    /// Returns the call type, or `None` for put-only bonds.
    #[must_use]
    pub fn call_type(&self) -> Option<CallType> {
        self.call_schedule.as_ref().map(|s| s.call_type)
    }

    /// Returns true if this is a make-whole call bond.
    #[must_use]
    pub fn is_make_whole(&self) -> bool {
        matches!(
            self.call_schedule.as_ref().map(|s| s.call_type),
            Some(CallType::MakeWhole)
        )
    }

    /// Returns the make-whole spread in basis points.
    #[must_use]
    pub fn make_whole_spread(&self) -> Option<f64> {
        self.call_schedule.as_ref()?.make_whole_spread
    }

    /// Calculates yield to a specific call date.
    ///
    /// # Arguments
    ///
    /// * `clean_price` - Market clean price (percentage of par)
    /// * `settlement` - Settlement date
    /// * `call_date` - Call date to calculate yield to
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - Call date is before settlement
    /// - Bond is not callable on the given date
    /// - Yield calculation fails to converge
    pub fn yield_to_call_date(
        &self,
        clean_price: Decimal,
        settlement: Date,
        call_date: Date,
    ) -> BondResult<Decimal> {
        if call_date <= settlement {
            return Err(BondError::invalid_spec(
                "call_date must be after settlement",
            ));
        }

        let payments = self.payments_to_call(settlement, call_date)?;
        self.yield_at_price(&payments, clean_price, settlement)
    }

    /// Calculates yield to the first workout date after settlement.
    ///
    /// # Arguments
    ///
    /// * `clean_price` - Market clean price (percentage of par)
    /// * `settlement` - Settlement date
    pub fn yield_to_first_call(
        &self,
        clean_price: Decimal,
        settlement: Date,
    ) -> BondResult<Decimal> {
        let first_call = self
            .next_call_date_after(settlement)
            .ok_or_else(|| BondError::invalid_spec("bond has no call dates after settlement"))?;
        self.yield_to_call_date(clean_price, settlement, first_call)
    }

    /// Calculates yield to maturity for the base bond.
    pub fn yield_to_maturity(&self, clean_price: Decimal, settlement: Date) -> BondResult<Decimal> {
        self.yield_at_price(&self.cash_per_100(settlement), clean_price, settlement)
    }

    /// Calculates yield to worst - the minimum yield across all exercise dates.
    ///
    /// Returns the yield and the corresponding workout date.
    ///
    /// # Arguments
    ///
    /// * `clean_price` - Market clean price (percentage of par)
    /// * `settlement` - Settlement date
    pub fn yield_to_worst_with_date(
        &self,
        clean_price: Decimal,
        settlement: Date,
    ) -> BondResult<(Decimal, Date)> {
        let dirty_price = self.dirty_price(clean_price, settlement)?;
        let payments = timed_payments(settlement, &self.cash_per_100(settlement))?;
        let mut worst_rate = self.rate_at_price(&payments, dirty_price)?;
        let mut worst_date = self.base.maturity().unwrap();
        for call_date in self.all_workout_dates(settlement) {
            // Only a call whose payments are worth less than the price at the worst rate so far
            // is worse. The rest are not solved: a discount repaid within days is a yield too
            // large to hold.
            let payments =
                timed_payments(settlement, &self.payments_to_call(settlement, call_date)?)?;
            if price_at_rate(&payments, worst_rate) < dirty_price {
                worst_rate = self.rate_at_price(&payments, dirty_price)?;
                worst_date = call_date;
            }
        }
        Ok((self.yield_at_rate(worst_rate)?, worst_date))
    }

    /// The price per 100 of face, without accrued interest, at which the issuer can call the bond
    /// on `call_date`.
    ///
    /// Before the first scheduled call that is the make-whole price: the remaining payments as if
    /// the bond were redeemed at that call, discounted at `treasury_rate` plus the make-whole
    /// spread, less accrued interest, and at least 100. A bond with no scheduled call is taken to
    /// maturity. From the first scheduled call, its price applies.
    ///
    /// The discount rate compounds at the coupon frequency, over time in the bond's day count. The
    /// price is not rounded, though a prospectus may round it.
    ///
    /// # Errors
    ///
    /// Returns an error if the bond has no make-whole spread, cannot be called on `call_date`, or
    /// its payments cannot be discounted at the rate.
    pub fn make_whole_call_price(
        &self,
        call_date: Date,
        treasury_rate: f64,
    ) -> BondResult<Decimal> {
        let calls = self
            .call_schedule
            .as_ref()
            .ok_or_else(|| BondError::invalid_spec("bond has no call schedule"))?;
        let spread_bps = calls
            .make_whole_spread
            .ok_or_else(|| BondError::invalid_spec("bond has no make-whole spread"))?;
        let redemption = self.redemption_date();
        if call_date >= redemption || calls.protection_end.is_some_and(|end| call_date < end) {
            return Err(BondError::invalid_spec(
                "call_date must be before the bond is redeemed and not in its call protection",
            ));
        }
        let payments = match calls.first_call_date().filter(|date| *date < redemption) {
            Some(first_call) if first_call <= call_date => {
                let call_price = calls.call_price_on(call_date).ok_or_else(|| {
                    BondError::invalid_spec(
                        "the make-whole period has ended and the bond is not callable on call_date",
                    )
                })?;
                return decimal_price(call_price);
            }
            Some(first_call) => self.payments_to_call(call_date, first_call)?,
            None => self.cash_per_100(call_date),
        };
        let present_value =
            self.present_value(&payments, call_date, treasury_rate + spread_bps / 10_000.0)?;
        let price = present_value - number(self.base.try_accrued_interest(call_date)?)?;
        decimal_price(price.max(100.0))
    }

    /// The payments' value on `date` at a rate compounded at the coupon frequency, over time in
    /// the bond's day count. A payment a weekend or holiday moves is discounted from its
    /// scheduled day, and one already due is not discounted.
    fn present_value(&self, payments: &[BondCashFlow], date: Date, rate: f64) -> BondResult<f64> {
        let cash = payments
            .iter()
            .map(|payment| {
                let years = self.coupon_years(date, scheduled_date(payment).max(date))?;
                Ok((years, number(payment.amount)?))
            })
            .collect::<BondResult<Vec<_>>>()?;
        let frequency = f64::from(self.base.frequency().periods_per_year());
        value_dated_cash(&cash, rate, CashYieldCompounding::Periodic { frequency })
            .map(|(present_value, _)| present_value)
    }

    /// The years between two dates in the bond's day count, coupon period by coupon period. The
    /// rest of a period is the whole less what has accrued, so a 30/360 month end counts once.
    fn coupon_years(&self, start: Date, end: Date) -> BondResult<f64> {
        let mut years = Decimal::ZERO;
        for period in self.base.schedule().coupon_periods() {
            let (period_start, period_end) = period.accrual_dates();
            let accrued_years = |date: Date| {
                period
                    .year_fraction(
                        period_start,
                        date.clamp(period_start, period_end),
                        self.base.day_count(),
                    )
                    .map_err(|e| BondError::invalid_spec(e.to_string()))
            };
            years += accrued_years(end)? - accrued_years(start)?;
        }
        number(years)
    }

    /// The call dates after `settlement` and before redemption that a yield is taken to: the
    /// first day of each call period and, if the bond is callable on any day, the coupon dates
    /// in it and its last day, unless the next day is in another. A make-whole call is not one, as
    /// its price is not fixed ahead.
    #[must_use]
    pub fn all_workout_dates(&self, settlement: Date) -> Vec<Date> {
        self.call_schedule.as_ref().map_or_else(Vec::new, |calls| {
            let coupon_dates = self.base.schedule().dates();
            calls.workout_dates(settlement, self.redemption_date(), coupon_dates)
        })
    }

    /// Returns the next workout date after the given date. Inside a call period that is the next
    /// coupon date, or the period's last day, though the bond can be called sooner.
    #[must_use]
    pub fn next_call_date_after(&self, date: Date) -> Option<Date> {
        self.all_workout_dates(date).into_iter().next()
    }

    /// The day the bond is repaid if it is never called: its maturity, or the business day before
    /// it if a weekend or holiday brings the payment forward.
    fn redemption_date(&self) -> Date {
        let maturity = self.base.maturity().unwrap();
        let coupon_dates = self.base.schedule().dates();
        coupon_dates
            .last()
            .map_or(maturity, |last| maturity.min(*last))
    }

    /// The payments after `settlement` if the bond runs to maturity, per 100 of face.
    fn cash_per_100(&self, settlement: Date) -> Vec<BondCashFlow> {
        let mut flows = self.base.cash_flows(settlement);
        for flow in &mut flows {
            flow.amount = flow.amount * Decimal::ONE_HUNDRED / self.base.face_value();
        }
        flows
    }

    /// The payments after `settlement` if the bond is called on `call_date`.
    fn payments_to_call(&self, settlement: Date, call_date: Date) -> BondResult<Vec<BondCashFlow>> {
        let call_price = self
            .call_price_on(call_date)
            .ok_or_else(|| BondError::invalid_spec("bond is not callable on the specified date"))?;
        self.payments_to_workout(settlement, call_date, call_price)
    }

    /// The payments after `settlement` if the bond is called or put on `workout_date`. The
    /// redemption price is paid with the interest accrued to that day. A coupon due by then but
    /// delayed by a weekend or holiday is paid that day too.
    fn payments_to_workout(
        &self,
        settlement: Date,
        workout_date: Date,
        redemption_price: f64,
    ) -> BondResult<Vec<BondCashFlow>> {
        if workout_date >= self.redemption_date() {
            return Err(BondError::invalid_spec(
                "the bond is redeemed by the workout date",
            ));
        }
        let mut redemption_amount = decimal_price(redemption_price)?
            + self
                .base
                .accrued_interest_at_redemption(settlement, workout_date)?;
        let mut flows = self.cash_per_100(settlement);
        flows.retain(|flow| flow.date <= workout_date || scheduled_date(flow) <= workout_date);
        for coupon in flows.iter_mut().filter(|flow| flow.date > workout_date) {
            // Accrued interest counts a delayed coupon until it is paid.
            redemption_amount -= coupon.amount;
            coupon.date = workout_date;
        }
        flows.push(BondCashFlow::principal(workout_date, redemption_amount));
        Ok(flows)
    }

    fn dirty_price(&self, clean_price: Decimal, settlement: Date) -> BondResult<f64> {
        number(clean_price + self.base.try_accrued_interest(settlement)?)
    }

    fn yield_at_price(
        &self,
        payments: &[BondCashFlow],
        clean_price: Decimal,
        settlement: Date,
    ) -> BondResult<Decimal> {
        let payments = timed_payments(settlement, payments)?;
        let dirty_price = self.dirty_price(clean_price, settlement)?;
        self.yield_at_rate(self.rate_at_price(&payments, dirty_price)?)
    }

    /// The continuous rate at a dirty price. Newton's steps on the yield itself go past -100% a
    /// period, the lowest there is, when a premium is lost within days; this rate has no lowest.
    fn rate_at_price(&self, payments: &[TimedPayment], dirty_price: f64) -> BondResult<f64> {
        let slope_at_rate = |rate: f64| {
            payments
                .iter()
                .map(|payment| {
                    -payment.years * payment.amount * portable::exp(-rate * payment.years)
                })
                .sum()
        };
        newton_raphson(
            |rate| price_at_rate(payments, rate) - dirty_price,
            slope_at_rate,
            number(self.base.coupon_rate())?,
            &SolverConfig::new(1e-10, 100),
        )
        .map(|solved| solved.root)
        .map_err(|_| BondError::YieldConvergenceFailed { iterations: 100 })
    }

    /// The yield, compounded at the coupon frequency, equal to a continuous rate.
    fn yield_at_rate(&self, rate: f64) -> BondResult<Decimal> {
        let compounding = match self.base.frequency() {
            Frequency::Annual => Compounding::Annual,
            Frequency::SemiAnnual => Compounding::SemiAnnual,
            Frequency::Quarterly => Compounding::Quarterly,
            Frequency::Monthly => Compounding::Monthly,
            Frequency::Zero => {
                return Err(BondError::invalid_spec(
                    "a bond with no coupon has no frequency to compound its yield at",
                ))
            }
        };
        from_continuous(rate, compounding)
    }
}

/// A payment per 100 of face, in years of 365 days from settlement.
struct TimedPayment {
    years: f64,
    amount: f64,
}

fn timed_payments(settlement: Date, flows: &[BondCashFlow]) -> BondResult<Vec<TimedPayment>> {
    if flows.is_empty() {
        return Err(BondError::invalid_spec(
            "the bond has no payment after settlement",
        ));
    }
    flows
        .iter()
        .map(|flow| {
            Ok(TimedPayment {
                years: settlement.days_between(&flow.date) as f64 / 365.0,
                amount: number(flow.amount)?,
            })
        })
        .collect()
}

fn price_at_rate(payments: &[TimedPayment], rate: f64) -> f64 {
    payments
        .iter()
        .map(|payment| payment.amount * portable::exp(-rate * payment.years))
        .sum()
}

/// The day a payment is due before a weekend or holiday moves it.
fn scheduled_date(payment: &BondCashFlow) -> Date {
    payment.accrual_end.unwrap_or(payment.date)
}

fn decimal_price(price: f64) -> BondResult<Decimal> {
    Decimal::from_f64_retain(price)
        .ok_or_else(|| BondError::invalid_spec("a call or put price is out of range"))
}

fn number(value: Decimal) -> BondResult<f64> {
    value
        .to_f64()
        .ok_or_else(|| BondError::invalid_spec("a price, payment or yield is out of range"))
}

// Implement Bond trait by delegating to base bond
impl Bond for CallableBond {
    fn identifiers(&self) -> &BondIdentifiers {
        self.base.identifiers()
    }

    fn bond_type(&self) -> BondType {
        match (
            self.call_schedule.as_ref().map(|s| s.call_type),
            self.put_schedule.is_some(),
        ) {
            (Some(_), true) => BondType::CallableAndPuttable,
            (Some(CallType::MakeWhole), false) => BondType::MakeWholeCallable,
            (Some(_), false) => BondType::Callable,
            (None, true) => BondType::Puttable,
            // Pure base bond — shouldn't happen via the public constructors but
            // fall back to the underlying type rather than misclassify.
            (None, false) => self.base.bond_type(),
        }
    }

    fn currency(&self) -> Currency {
        self.base.currency()
    }

    fn maturity(&self) -> Option<Date> {
        self.base.maturity()
    }

    fn issue_date(&self) -> Date {
        self.base.issue_date()
    }

    fn dated_date(&self) -> Date {
        self.base.dated_date()
    }

    fn face_value(&self) -> Decimal {
        self.base.face_value()
    }

    fn frequency(&self) -> Frequency {
        self.base.frequency()
    }

    fn cash_flows(&self, from: Date) -> Vec<BondCashFlow> {
        self.base.cash_flows(from)
    }

    fn try_cash_flows(&self, from: Date) -> BondResult<Vec<BondCashFlow>> {
        self.base.try_cash_flows(from)
    }

    fn try_accrued_interest(&self, settlement: Date) -> BondResult<Decimal> {
        self.base.try_accrued_interest(settlement)
    }

    fn accrual_periods(&self, settlement: Date) -> BondResult<Vec<AccrualPeriod>> {
        self.base.accrual_periods(settlement)
    }

    fn next_coupon_date(&self, after: Date) -> Option<Date> {
        self.base.next_coupon_date(after)
    }

    fn previous_coupon_date(&self, before: Date) -> Option<Date> {
        self.base.previous_coupon_date(before)
    }

    fn accrued_interest(&self, settlement: Date) -> Decimal {
        self.base.accrued_interest(settlement)
    }

    fn day_count_convention(&self) -> &str {
        self.base.day_count_convention()
    }

    fn calendar(&self) -> &CalendarId {
        self.base.calendar()
    }

    fn redemption_value(&self) -> Decimal {
        self.base.redemption_value()
    }
}

// Implement FixedCouponBond by delegating
impl FixedCouponBond for CallableBond {
    fn coupon_rate(&self) -> Decimal {
        self.base.coupon_rate()
    }

    fn coupon_frequency(&self) -> u32 {
        self.base.coupon_frequency()
    }

    fn first_coupon_date(&self) -> Option<Date> {
        self.base.first_coupon_date()
    }

    fn last_coupon_date(&self) -> Option<Date> {
        self.base.last_coupon_date()
    }

    fn is_ex_dividend(&self, settlement: Date) -> bool {
        self.base.is_ex_dividend(settlement)
    }
}

// Implement EmbeddedOptionBond trait
impl EmbeddedOptionBond for CallableBond {
    fn call_schedule(&self) -> Option<&CallSchedule> {
        self.call_schedule.as_ref()
    }

    fn put_schedule(&self) -> Option<&PutSchedule> {
        self.put_schedule.as_ref()
    }

    fn yield_to_call(&self, price: Decimal, settlement: Date) -> Option<Decimal> {
        self.yield_to_first_call(price, settlement).ok()
    }

    /// To the first put date after settlement on which a put period starts, so not to a put
    /// already open. There is none to a put on maturity.
    fn yield_to_put(&self, price: Decimal, settlement: Date) -> Option<Decimal> {
        let put_schedule = self.put_schedule.as_ref()?;
        let next_put = put_schedule
            .put_period_starts()
            .filter(|date| *date > settlement)
            .min()?;
        let put_price = put_schedule.put_price_on(next_put)?;

        self.payments_to_workout(settlement, next_put, put_price)
            .and_then(|payments| self.yield_at_price(&payments, price, settlement))
            .ok()
    }

    fn yield_to_worst(&self, price: Decimal, settlement: Date) -> Option<Decimal> {
        self.yield_to_worst_with_date(price, settlement)
            .ok()
            .map(|(y, _)| y)
    }
}

/// Builder for `CallableBond`.
#[derive(Debug, Clone, Default)]
pub struct CallableBondBuilder {
    base: Option<FixedRateBond>,
    call_schedule: Option<CallSchedule>,
    put_schedule: Option<PutSchedule>,
}

impl CallableBondBuilder {
    /// Sets the base fixed rate bond.
    #[must_use]
    pub fn base_bond(mut self, bond: FixedRateBond) -> Self {
        self.base = Some(bond);
        self
    }

    /// Sets the call schedule.
    #[must_use]
    pub fn call_schedule(mut self, schedule: CallSchedule) -> Self {
        self.call_schedule = Some(schedule);
        self
    }

    /// Sets an optional put schedule.
    #[must_use]
    pub fn put_schedule(mut self, schedule: PutSchedule) -> Self {
        self.put_schedule = Some(schedule);
        self
    }

    /// Builds the `CallableBond`.
    ///
    /// # Errors
    ///
    /// Returns an error if base bond or call schedule is not set.
    pub fn build(self) -> BondResult<CallableBond> {
        let base = self
            .base
            .ok_or_else(|| BondError::missing_field("base_bond"))?;
        let call_schedule = self
            .call_schedule
            .ok_or_else(|| BondError::missing_field("call_schedule"))?;

        let mut bond = CallableBond::new(base, call_schedule);

        if let Some(put) = self.put_schedule {
            bond = bond.with_put_schedule(put);
        }

        Ok(bond)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::instruments::FixedRateBondBuilder;
    use crate::types::{CallEntry, PutEntry, PutType};
    use convex_core::calendars::BusinessDayConvention;
    use rust_decimal_macros::dec;

    fn date(y: i32, m: u32, d: u32) -> Date {
        Date::from_ymd(y, m, d).unwrap()
    }

    fn create_base_bond() -> FixedRateBond {
        FixedRateBond::builder()
            .cusip_unchecked("123456789")
            .coupon_percent(5.0)
            .maturity(date(2030, 6, 15))
            .issue_date(date(2020, 6, 15))
            .us_corporate()
            .build()
            .unwrap()
    }

    #[test]
    fn test_callable_bond_creation() {
        let base = create_base_bond();
        let call_schedule = CallSchedule::new(CallType::American)
            .with_entry(CallEntry::new(date(2025, 6, 15), 102.0))
            .with_entry(CallEntry::new(date(2027, 6, 15), 101.0))
            .with_entry(CallEntry::new(date(2028, 6, 15), 100.0));

        let callable = CallableBond::new(base, call_schedule);

        assert!(callable.has_optionality()); // From EmbeddedOptionBond trait
        assert_eq!(callable.bond_type(), BondType::Callable);
        assert_eq!(callable.call_type(), Some(CallType::American));
    }

    #[test]
    fn test_call_schedule_methods() {
        let base = create_base_bond();
        let call_schedule = CallSchedule::new(CallType::American)
            .with_entry(CallEntry::new(date(2025, 6, 15), 102.0));

        let callable = CallableBond::new(base, call_schedule);

        assert!(callable.is_callable_on(date(2025, 7, 1)));
        assert!(!callable.is_callable_on(date(2024, 7, 1)));
        assert_eq!(callable.call_price_on(date(2025, 7, 1)), Some(102.0));
        assert_eq!(callable.first_call_date(), Some(date(2025, 6, 15)));
    }

    #[test]
    fn test_callable_puttable() {
        let base = create_base_bond();
        let call_schedule = CallSchedule::new(CallType::American)
            .with_entry(CallEntry::new(date(2025, 6, 15), 102.0));
        let put_schedule =
            PutSchedule::new(PutType::European).with_entry(PutEntry::new(date(2026, 6, 15), 100.0));

        let bond = CallableBond::builder()
            .base_bond(base)
            .call_schedule(call_schedule)
            .put_schedule(put_schedule)
            .build()
            .unwrap();

        assert_eq!(bond.bond_type(), BondType::CallableAndPuttable);
        assert!(bond.is_puttable_on(date(2026, 6, 15)));
        assert_eq!(bond.first_put_date(), Some(date(2026, 6, 15)));
    }

    #[test]
    fn test_yield_to_call() {
        let base = create_base_bond();
        let call_schedule = CallSchedule::new(CallType::American)
            .with_entry(CallEntry::new(date(2025, 6, 15), 102.0));

        let callable = CallableBond::new(base, call_schedule);
        let settlement = date(2024, 1, 15);

        // At par, YTC should be higher than coupon due to premium redemption
        let ytc = callable.yield_to_first_call(dec!(100), settlement);
        assert!(ytc.is_ok());
        let ytc_val = ytc.unwrap();
        assert!(ytc_val > dec!(0.04) && ytc_val < dec!(0.10));
    }

    #[test]
    fn test_yield_to_maturity() {
        let base = create_base_bond();
        let call_schedule = CallSchedule::new(CallType::American)
            .with_entry(CallEntry::new(date(2025, 6, 15), 102.0));

        let callable = CallableBond::new(base, call_schedule);
        let settlement = date(2024, 1, 15);

        let ytm = callable.yield_to_maturity(dec!(100), settlement);
        assert!(ytm.is_ok());
        let ytm_val = ytm.unwrap();
        // At par, YTM should be close to coupon rate
        assert!(ytm_val > dec!(0.04) && ytm_val < dec!(0.06));
    }

    #[test]
    fn test_yield_to_worst() {
        let base = create_base_bond();
        let call_schedule = CallSchedule::new(CallType::American)
            .with_entry(CallEntry::new(date(2025, 6, 15), 100.0)); // Par call

        let callable = CallableBond::new(base, call_schedule);
        let settlement = date(2024, 1, 15);

        // With premium price and par call, YTW should be lower than YTM
        let ytw_result = callable.yield_to_worst_with_date(dec!(105), settlement);
        assert!(ytw_result.is_ok());
        let (ytw, worst_date) = ytw_result.unwrap();

        // YTW date should be the call date, not maturity (bond trades at premium)
        assert!(worst_date < date(2030, 6, 15));
        assert!(ytw > Decimal::ZERO);
    }

    #[test]
    fn test_workout_dates() {
        let base = create_base_bond();
        let call_schedule = CallSchedule::new(CallType::American)
            .with_entry(CallEntry::new(date(2025, 6, 15), 102.0));

        let callable = CallableBond::new(base, call_schedule);
        let settlement = date(2024, 1, 15);

        let dates = callable.all_workout_dates(settlement);

        // Should have workout dates on coupon dates after first call
        assert!(!dates.is_empty());
        assert!(dates.iter().all(|d| *d > settlement));
        assert!(dates.iter().all(|d| *d >= date(2025, 6, 15)));
    }

    #[test]
    fn test_make_whole_bond() {
        let base = create_base_bond();
        let call_schedule = CallSchedule::make_whole(25.0) // T+25 bps
            .with_entry(CallEntry::new(date(2030, 3, 15), 100.0));

        let callable = CallableBond::new(base, call_schedule);

        assert!(callable.is_make_whole());
        assert_eq!(callable.make_whole_spread(), Some(25.0));
        assert_eq!(callable.bond_type(), BondType::MakeWholeCallable);
    }

    #[test]
    fn yields_are_the_same_whatever_the_face() {
        let quotes = |face: Decimal| {
            let base = FixedRateBond::builder()
                .cusip_unchecked("097023AH7")
                .coupon_percent(5.0)
                .maturity(date(2030, 6, 15))
                .issue_date(date(2020, 6, 15))
                .face_value(face)
                .redemption_value(face * dec!(1.01))
                .us_corporate()
                .build()
                .unwrap();
            let callable = CallableBond::new(
                base,
                CallSchedule::new(CallType::American)
                    .with_entry(CallEntry::new(date(2026, 6, 15), 102.0)),
            )
            .with_put_schedule(
                PutSchedule::new(PutType::European)
                    .with_entry(PutEntry::new(date(2027, 6, 15), 99.0)),
            );
            let (settlement, price) = (date(2025, 1, 15), dec!(99.5));
            [
                callable.yield_to_maturity(price, settlement).unwrap(),
                callable.yield_to_first_call(price, settlement).unwrap(),
                callable.yield_to_put(price, settlement).unwrap(),
                callable.yield_to_worst(price, settlement).unwrap(),
            ]
        };
        let per_100 = quotes(dec!(100));
        assert!(per_100.iter().all(|y| *y > dec!(0.04) && *y < dec!(0.08)));
        assert_eq!(quotes(dec!(1000)), per_100);
    }

    /// A 5% bond paying on 15 January and July.
    fn five_percent_bond(
        maturity: Date,
        convention: BusinessDayConvention,
    ) -> FixedRateBondBuilder {
        FixedRateBond::builder()
            .cusip_unchecked("097023AH7")
            .coupon_percent(5.0)
            .issue_date(date(2025, 1, 15))
            .maturity(maturity)
            .us_corporate()
            .business_day_convention(convention)
    }

    /// The 5% bond callable at par.
    fn par_callable(
        maturity: Date,
        convention: BusinessDayConvention,
        call_type: CallType,
        call_start: Date,
    ) -> CallableBond {
        let base = five_percent_bond(maturity, convention).build().unwrap();
        let calls = CallSchedule::new(call_type).with_entry(CallEntry::new(call_start, 100.0));
        CallableBond::new(base, calls)
    }

    #[test]
    fn a_par_bond_yields_its_coupon_to_any_workout() {
        use BusinessDayConvention::{Following, Preceding, Unadjusted};
        // Saturday 15 January 2028 is a coupon date, and 15 June 2028 is inside a period. The
        // bond matures on Saturday 15 January 2033.
        for convention in [Unadjusted, Following, Preceding] {
            for call_date in [date(2028, 1, 15), date(2028, 6, 15)] {
                let maturity = date(2033, 1, 15);
                let callable = par_callable(maturity, convention, CallType::European, call_date);
                let settlement = date(2025, 1, 15);
                for to_workout in [
                    callable.yield_to_first_call(dec!(100), settlement).unwrap(),
                    callable.yield_to_maturity(dec!(100), settlement).unwrap(),
                ] {
                    assert!(
                        (to_workout - dec!(0.05)).abs() < dec!(0.0001),
                        "{convention:?}, {call_date}: {to_workout}"
                    );
                }
            }
        }
    }

    #[test]
    fn the_worst_call_of_a_premium_bond_is_the_first_one_left() {
        let maturity = date(2035, 1, 15);
        let call_start = date(2028, 3, 1);
        let worst = |call_type, settlement| {
            par_callable(
                maturity,
                BusinessDayConvention::Unadjusted,
                call_type,
                call_start,
            )
            .yield_to_worst_with_date(dec!(110), settlement)
            .unwrap()
        };
        // Before the call period, its first day, whatever the style.
        let before = date(2027, 2, 1);
        assert_eq!(worst(CallType::American, before).1, call_start);
        assert_eq!(
            worst(CallType::American, before),
            worst(CallType::European, before)
        );
        // Inside it, the next coupon date; a single call has gone.
        let inside = date(2029, 2, 1);
        assert_eq!(worst(CallType::American, inside).1, date(2029, 7, 15));
        assert_eq!(worst(CallType::European, inside).1, maturity);
    }

    #[test]
    fn a_bond_repaid_before_a_weekend_maturity_has_a_yield_to_worst() {
        let maturity = date(2033, 1, 15);
        let callable = par_callable(
            maturity,
            BusinessDayConvention::Preceding,
            CallType::American,
            date(2028, 1, 15),
        );
        let settlement = date(2025, 4, 15);
        let last_call = callable.all_workout_dates(settlement).pop();
        assert_eq!(last_call, Some(date(2032, 7, 15)));
        let (_, worst_date) = callable
            .yield_to_worst_with_date(dec!(90), settlement)
            .unwrap();
        assert_eq!(worst_date, maturity);
    }

    #[test]
    fn the_worst_yield_is_found_the_day_before_a_call() {
        let maturity = date(2035, 1, 15);
        let callable = par_callable(
            maturity,
            BusinessDayConvention::Unadjusted,
            CallType::American,
            date(2028, 1, 18),
        );
        let worst = |price| {
            callable
                .yield_to_worst_with_date(price, date(2028, 1, 17))
                .unwrap()
        };
        // Ten points or more lost overnight: close to -200%, the lowest semiannual yield, and
        // at 130 closer than a float holds.
        for price in [dec!(110), dec!(130)] {
            let (premium_yield, premium_date) = worst(price);
            assert_eq!(premium_date, date(2028, 1, 18));
            assert!(
                premium_yield > dec!(-2) && premium_yield < dec!(-1.99),
                "{premium_yield}"
            );
        }
        // Forty points gained overnight is not the worst.
        assert_eq!(worst(dec!(60)).1, maturity);
    }

    /// The July 2028 coupon goes ex-dividend on the 6th, and the bond is called on the 10th.
    #[test]
    fn a_call_after_the_ex_dividend_date_pays_the_holder_the_interest_accrued() {
        let call_date = date(2028, 7, 10);
        let yield_to_call = |ex_dividend_days, settlement| {
            let base = five_percent_bond(date(2033, 1, 15), BusinessDayConvention::Unadjusted)
                .ex_dividend_days(ex_dividend_days)
                .build()
                .unwrap();
            assert_eq!(base.is_ex_dividend(call_date), ex_dividend_days > 0);
            let calls =
                CallSchedule::new(CallType::European).with_entry(CallEntry::new(call_date, 100.0));
            CallableBond::new(base, calls)
                .yield_to_first_call(dec!(100), settlement)
                .unwrap()
        };
        // Bought with the coupon, so nothing is lost by its going ex-dividend.
        let before = date(2025, 1, 15);
        assert_eq!(yield_to_call(7, before), yield_to_call(0, before));
        // Bought without it: the seller keeps it, and the buyer earns three days of a 360-day
        // year at 5%.
        let without_coupon = yield_to_call(7, date(2028, 7, 7));
        assert!(
            (without_coupon - dec!(0.05)).abs() < dec!(0.002),
            "{without_coupon}"
        );
    }

    #[test]
    fn a_call_period_that_ends_before_the_next_coupon_is_worked_out_to_its_last_day() {
        let last_day = date(2028, 6, 9);
        let callable = |call_type| {
            let base = five_percent_bond(date(2033, 1, 15), BusinessDayConvention::Unadjusted)
                .build()
                .unwrap();
            let calls = CallSchedule::new(call_type)
                .with_entry(CallEntry::new(date(2028, 6, 1), 100.0).with_end_date(last_day));
            CallableBond::new(base, calls)
        };
        let settlement = date(2028, 6, 5);
        let american = callable(CallType::American);
        assert_eq!(american.all_workout_dates(settlement), vec![last_day]);
        let (_, worst_date) = american
            .yield_to_worst_with_date(dec!(101), settlement)
            .unwrap();
        assert_eq!(worst_date, last_day);
        assert!(american.all_workout_dates(last_day).is_empty());
        assert!(callable(CallType::European)
            .all_workout_dates(settlement)
            .is_empty());
    }

    #[test]
    fn a_bond_with_no_payment_left_has_no_yield() {
        let maturity = date(2035, 1, 15);
        let callable = par_callable(
            maturity,
            BusinessDayConvention::Unadjusted,
            CallType::American,
            date(2028, 1, 15),
        );
        assert!(callable.yield_to_maturity(dec!(100), maturity).is_err());
        assert!(callable.yield_to_worst(dec!(100), maturity).is_none());
    }

    /// Its par call, six months before maturity, is a workout. A make-whole call is not, as its
    /// price is not fixed ahead.
    #[test]
    fn the_worst_call_of_a_make_whole_bond_is_its_par_call() {
        let maturity = date(2035, 1, 15);
        let par_call = date(2034, 7, 15);
        let callable = |call_type, call_start| {
            let convention = BusinessDayConvention::Unadjusted;
            par_callable(maturity, convention, call_type, call_start)
        };
        let settlement = date(2026, 2, 1);
        let make_whole = callable(CallType::MakeWhole, par_call);
        assert_eq!(make_whole.call_price_on(settlement), None);
        assert_eq!(make_whole.all_workout_dates(settlement), vec![par_call]);
        let worst = make_whole
            .yield_to_worst_with_date(dec!(110), settlement)
            .unwrap();
        assert_eq!(worst.1, par_call);
        assert_eq!(
            worst,
            callable(CallType::ParCall, par_call)
                .yield_to_worst_with_date(dec!(110), settlement)
                .unwrap()
        );
    }

    /// Maturing on Saturday 15 January 2033, and paid then, on the Monday or on the Friday.
    #[test]
    fn a_make_whole_price_keeps_the_last_coupon_of_a_bond_maturing_on_a_weekend() {
        use BusinessDayConvention::{Following, Preceding, Unadjusted};
        let bond = |convention| {
            let base = five_percent_bond(date(2033, 1, 15), convention)
                .build()
                .unwrap();
            CallableBond::new(base, CallSchedule::make_whole(0.0))
        };
        let price = |convention| {
            bond(convention)
                .make_whole_call_price(date(2026, 1, 15), 0.0425)
                .unwrap()
        };
        for convention in [Following, Preceding] {
            let difference = price(convention) - price(Unadjusted);
            assert!(
                difference.abs() < dec!(0.05),
                "{convention:?}: {difference}"
            );
        }
        assert!(bond(Preceding)
            .make_whole_call_price(date(2033, 1, 14), 0.0425)
            .is_err());
    }

    #[test]
    fn the_first_call_after_protection_is_the_next_one_of_its_style() {
        let first_call = |call_type| {
            let calls = CallSchedule::new(call_type)
                .with_entry(CallEntry::new(date(2026, 6, 15), 102.0))
                .with_entry(CallEntry::new(date(2027, 6, 15), 101.0))
                .with_protection(date(2027, 1, 15));
            (calls.first_call_date(), calls.first_call_price())
        };
        let protection_end = Some(date(2027, 1, 15));
        assert_eq!(
            first_call(CallType::American),
            (protection_end, Some(102.0))
        );
        let second_entry = Some(date(2027, 6, 15));
        assert_eq!(first_call(CallType::Bermudan), (second_entry, Some(101.0)));
        assert_eq!(
            first_call(CallType::MakeWhole),
            (protection_end, Some(102.0))
        );
    }

    #[test]
    fn a_single_call_is_not_exercised_on_a_later_day() {
        let callable = par_callable(
            date(2035, 1, 15),
            BusinessDayConvention::Unadjusted,
            CallType::European,
            date(2028, 1, 15),
        );
        let settlement = date(2025, 4, 15);
        assert!(callable
            .yield_to_call_date(dec!(100), settlement, date(2028, 7, 15))
            .is_err());
    }

    #[test]
    fn test_step_down_schedule() {
        let base = create_base_bond();
        let call_schedule = CallSchedule::new(CallType::American)
            .with_entry(CallEntry::new(date(2025, 6, 15), 103.0).with_end_date(date(2026, 6, 14)))
            .with_entry(CallEntry::new(date(2026, 6, 15), 102.0).with_end_date(date(2027, 6, 14)))
            .with_entry(CallEntry::new(date(2027, 6, 15), 101.0).with_end_date(date(2028, 6, 14)))
            .with_entry(CallEntry::new(date(2028, 6, 15), 100.0));

        let callable = CallableBond::new(base, call_schedule);

        // Check step-down prices
        assert_eq!(callable.call_price_on(date(2025, 7, 1)), Some(103.0));
        assert_eq!(callable.call_price_on(date(2026, 7, 1)), Some(102.0));
        assert_eq!(callable.call_price_on(date(2027, 7, 1)), Some(101.0));
        assert_eq!(callable.call_price_on(date(2028, 7, 1)), Some(100.0));
    }

    #[test]
    fn test_protection_period() {
        let base = create_base_bond();
        let call_schedule = CallSchedule::new(CallType::American)
            .with_protection(date(2025, 6, 15)) // 5-year call protection
            .with_entry(CallEntry::new(date(2022, 6, 15), 100.0)); // Entry before protection

        let callable = CallableBond::new(base, call_schedule);

        // Should not be callable during protection period
        assert!(!callable.is_callable_on(date(2024, 1, 1)));
        // Should be callable after protection ends
        assert!(callable.is_callable_on(date(2025, 7, 1)));
    }

    #[test]
    fn test_callable_cash_flows() {
        let base = create_base_bond();
        let call_schedule = CallSchedule::new(CallType::American)
            .with_entry(CallEntry::new(date(2025, 6, 15), 102.0));

        let callable = CallableBond::new(base, call_schedule);
        let settlement = date(2024, 1, 15);

        // Cash flows should be same as base bond
        let flows = callable.cash_flows(settlement);
        let base_flows = callable.base_bond().cash_flows(settlement);

        assert_eq!(flows.len(), base_flows.len());
    }

    #[test]
    fn test_putable_only_bond() {
        // Bond with a put schedule but no call schedule. Constructed via
        // new_putable so we don't rely on the empty-CallSchedule "no entries
        // → not callable" invariant.
        use crate::types::{PutEntry, PutType};
        let base = create_base_bond();
        let put_schedule = PutSchedule::new(PutType::Bermudan)
            .with_entry(PutEntry::new(date(2025, 6, 15), 100.0))
            .with_entry(PutEntry::new(date(2026, 6, 15), 100.0));
        let bond = CallableBond::new_putable(base, put_schedule);

        assert_eq!(bond.bond_type(), BondType::Puttable);
        assert_eq!(bond.call_type(), None);
        assert!(!bond.is_make_whole());
        assert_eq!(bond.make_whole_spread(), None);

        // Workout dates should be empty (no calls).
        let dates = bond.all_workout_dates(date(2024, 1, 1));
        assert!(dates.is_empty());

        // Calling YTC paths must fail cleanly rather than silently returning
        // wrong numbers.
        let ytc = bond.yield_to_first_call(dec!(100.0), date(2024, 1, 1));
        assert!(ytc.is_err());

        // EmbeddedOptionBond surface: call_schedule is None, put_schedule is Some.
        assert!(bond.call_schedule().is_none());
        assert!(bond.put_schedule().is_some());

        // YTP and YTW still work via the put schedule.
        let ytp = bond.yield_to_put(dec!(101.0), date(2024, 1, 1));
        assert!(ytp.is_some(), "YTP must solve for a put-only bond");

        // Once the first put has passed, the yield is to the next.
        let after_first = date(2025, 9, 15);
        let to_second = bond
            .payments_to_workout(after_first, date(2026, 6, 15), 100.0)
            .and_then(|payments| bond.yield_at_price(&payments, dec!(101.0), after_first));
        assert_eq!(
            bond.yield_to_put(dec!(101.0), after_first),
            Some(to_second.unwrap())
        );
        assert_eq!(bond.yield_to_put(dec!(101.0), date(2026, 6, 15)), None);
        let ytw = bond.yield_to_worst(dec!(101.0), date(2024, 1, 1));
        assert!(ytw.is_some(), "YTW must solve for a put-only bond");
    }

    #[test]
    fn test_builder_validation() {
        // Missing base bond
        let result = CallableBond::builder()
            .call_schedule(CallSchedule::new(CallType::American))
            .build();
        assert!(result.is_err());

        // Missing call schedule
        let result = CallableBond::builder()
            .base_bond(create_base_bond())
            .build();
        assert!(result.is_err());
    }

    /// Test yield calculations for annual callable bond with short first coupon.
    ///
    /// Bond: 3.375% annual coupon
    /// Issue date: Sep 10, 2025
    /// Maturity: Mar 10, 2032
    /// Call date: Mar 10, 2031 at par (100)
    /// Clean price: 99.498
    ///
    /// Expected (from Bloomberg):
    /// - Accrued interest: ~0.84 (short first coupon)
    /// - YTW: ~3.48% (yield to maturity, not call)
    /// - YTC: ~3.66% (yield to call is higher, so YTW should be YTM)
    #[test]
    fn test_annual_callable_bond_ytw() {
        use convex_core::daycounts::DayCountConvention;
        use convex_core::types::Frequency;

        // Create annual bond with short first coupon
        let base = FixedRateBond::builder()
            .cusip_unchecked("ANNUAL001")
            .coupon_percent(3.375)
            .maturity(date(2032, 3, 10))
            .issue_date(date(2025, 9, 10))
            .frequency(Frequency::Annual)
            .day_count(DayCountConvention::Thirty360US)
            .build()
            .unwrap();

        // Add call schedule at par on Mar 10, 2031
        let call_schedule = CallSchedule::new(CallType::European)
            .with_entry(CallEntry::new(date(2031, 3, 10), 100.0));

        let callable = CallableBond::new(base, call_schedule);
        let settlement = date(2025, 12, 8);
        let clean_price = dec!(99.498);

        // Test accrued interest (should be ~0.82-0.84 for short first coupon)
        let accrued = callable.accrued_interest(settlement);
        println!("Accrued interest: {}", accrued);
        assert!(
            accrued > dec!(0.7) && accrued < dec!(0.95),
            "Accrued = {} (expected ~0.82-0.84)",
            accrued
        );

        // Test YTM
        let ytm_result = callable.yield_to_maturity(clean_price, settlement);
        assert!(
            ytm_result.is_ok(),
            "YTM calculation failed: {:?}",
            ytm_result
        );
        let ytm = ytm_result.unwrap();
        println!("YTM: {}%", ytm * dec!(100));

        // Test YTC
        let ytc_result = callable.yield_to_first_call(clean_price, settlement);
        assert!(
            ytc_result.is_ok(),
            "YTC calculation failed: {:?}",
            ytc_result
        );
        let ytc = ytc_result.unwrap();
        println!("YTC: {}%", ytc * dec!(100));

        // Test YTW
        let ytw_result = callable.yield_to_worst_with_date(clean_price, settlement);
        assert!(
            ytw_result.is_ok(),
            "YTW calculation failed: {:?}",
            ytw_result
        );
        let (ytw, workout_date) = ytw_result.unwrap();
        println!("YTW: {}% (workout date: {})", ytw * dec!(100), workout_date);

        // Since price is at slight discount (99.498 < 100), YTM should be slightly above coupon
        // and YTC should be higher than YTM (call at par accelerates discount recovery)
        // So YTW should equal YTM (the minimum)
        assert!(
            ytw == ytm || (ytw - ytm).abs() < dec!(0.0001),
            "YTW ({}) should equal YTM ({}) since price < 100",
            ytw,
            ytm
        );

        // Workout date should be maturity for discount bond
        assert_eq!(
            workout_date,
            date(2032, 3, 10),
            "Workout date should be maturity for discount bond"
        );
    }
}
