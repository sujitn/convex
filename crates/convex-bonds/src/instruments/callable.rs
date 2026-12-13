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
use crate::instruments::FixedRateBond;
use crate::traits::{AccrualPeriod, Bond, BondCashFlow, EmbeddedOptionBond, FixedCouponBond};
use crate::types::{BondIdentifiers, BondType, CalendarId, CallSchedule, CallType, PutSchedule};

/// A callable bond wrapping a fixed rate bond with call/put schedules.
///
/// Callable bonds give the issuer the right to redeem the bond prior to maturity.
/// This implementation supports:
/// - American-style (continuous) calls
/// - Bermudan-style (periodic) calls
/// - European-style (single date) calls
/// - Make-whole calls (treasury + spread)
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

    /// Creates a put-only bond (no call schedule). Use [`Self::with_put_schedule`]
    /// to attach the put schedule. Avoids having to fabricate an empty
    /// `CallSchedule` and rely on its "no entries → not callable" invariant.
    #[must_use]
    pub fn new_putable(base: FixedRateBond) -> Self {
        Self {
            base,
            call_schedule: None,
            put_schedule: None,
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

        let call_price = self
            .call_schedule
            .as_ref()
            .and_then(|s| s.call_price_on(call_date))
            .ok_or_else(|| BondError::invalid_spec("bond is not callable on the specified date"))?;

        // Generate cash flows to call date
        let call_price = Decimal::from_f64_retain(call_price).unwrap_or(Decimal::ONE_HUNDRED);
        let flows = self.cash_per_100_to_workout(settlement, call_date, call_price);

        // Solve for yield
        self.solve_yield(&flows, clean_price, settlement)
    }

    /// Calculates yield to first call date.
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
            .first_call_date()
            .ok_or_else(|| BondError::invalid_spec("bond has no call dates after settlement"))?;

        if first_call <= settlement {
            // Find next call date after settlement
            if let Some(next_call) = self.next_call_date_after(settlement) {
                return self.yield_to_call_date(clean_price, settlement, next_call);
            }
            return Err(BondError::invalid_spec("no call dates after settlement"));
        }

        self.yield_to_call_date(clean_price, settlement, first_call)
    }

    /// Calculates yield to maturity for the base bond.
    pub fn yield_to_maturity(&self, clean_price: Decimal, settlement: Date) -> BondResult<Decimal> {
        let maturity = self.base.maturity().unwrap();
        let flows = self.cash_per_100_to_workout(settlement, maturity, self.redemption_per_100());
        self.solve_yield(&flows, clean_price, settlement)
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
        let maturity = self.base.maturity().unwrap();
        let mut workout_dates = self.all_workout_dates(settlement, maturity);
        workout_dates.push(maturity);

        let mut worst_yield = Decimal::new(99999, 2); // Start with large value
        let mut worst_date = maturity;

        for date in workout_dates {
            let yield_result = if date == maturity {
                self.yield_to_maturity(clean_price, settlement)
            } else {
                self.yield_to_call_date(clean_price, settlement, date)
            };

            if let Ok(y) = yield_result {
                if y < worst_yield {
                    worst_yield = y;
                    worst_date = date;
                }
            }
        }

        if worst_yield > Decimal::new(999, 1) {
            return Err(BondError::YieldConvergenceFailed { iterations: 100 });
        }

        Ok((worst_yield, worst_date))
    }

    /// Calculates the make-whole call price.
    ///
    /// Make-whole price = PV of remaining cash flows at Treasury + spread, per 100 of face.
    /// Discount time uses the bond's own day count, matching US-corp 424B2
    /// convention (e.g. 30/360 US for AAPL/MSFT/Verizon/Ford). Frequency
    /// matches the bond's coupon frequency.
    ///
    /// # Arguments
    ///
    /// * `call_date` - Date of call exercise
    /// * `treasury_rate` - Current treasury rate for the relevant tenor
    pub fn make_whole_call_price(
        &self,
        call_date: Date,
        treasury_rate: f64,
    ) -> BondResult<Decimal> {
        let call_schedule = self
            .call_schedule
            .as_ref()
            .ok_or_else(|| BondError::invalid_spec("bond has no call schedule"))?;
        let spread_bps = call_schedule.make_whole_spread.unwrap_or(0.0);
        let discount_rate = treasury_rate + spread_bps / 10000.0;

        let maturity = self.base.maturity().unwrap();
        let flows = self.cash_per_100_to_workout(call_date, maturity, self.redemption_per_100());

        let mut pv = 0.0;
        let freq = f64::from(self.base.frequency().periods_per_year());
        let dc = self.base.day_count().to_day_count();

        for flow in flows {
            let t = dc
                .year_fraction(call_date, flow.date)
                .to_f64()
                .unwrap_or(0.0);
            let df = 1.0 / portable::pow(1.0 + discount_rate / freq, freq * t);
            let amount = flow.amount.to_string().parse::<f64>().unwrap_or(0.0);
            pv += amount * df;
        }

        // Apply floor if specified
        let floor = call_schedule
            .entries
            .first()
            .map_or(100.0, |e| e.call_price);

        Ok(Decimal::from_f64_retain(pv.max(floor)).unwrap_or(Decimal::ONE_HUNDRED))
    }

    /// Returns all call dates between settlement and maturity.
    ///
    /// For American-style calls, returns coupon dates as potential workout dates.
    /// For Bermudan/European, returns the specific call dates.
    #[must_use]
    pub fn all_workout_dates(&self, settlement: Date, maturity: Date) -> Vec<Date> {
        let mut dates = Vec::new();

        let Some(call_schedule) = self.call_schedule.as_ref() else {
            return dates;
        };

        for entry in &call_schedule.entries {
            // Check protection period
            if let Some(protection_end) = call_schedule.protection_end {
                if entry.start_date < protection_end {
                    continue;
                }
            }

            let start = entry.start_date.max(settlement);
            let end = entry.end_date.unwrap_or(maturity).min(maturity);

            // Skip if start is at or after end, or if entry start date is before/equal to settlement
            if start >= end || entry.start_date <= settlement {
                continue;
            }

            match call_schedule.call_type {
                CallType::American | CallType::MakeWhole | CallType::ParCall => {
                    // For continuous exercise, use coupon dates as workout points
                    if let Some(coupon_date) = self.base.next_coupon_date(start) {
                        let mut current = coupon_date;
                        while current <= end {
                            if current > settlement {
                                dates.push(current);
                            }
                            if let Some(next) = self.base.next_coupon_date(current) {
                                if next <= current {
                                    break;
                                }
                                current = next;
                            } else {
                                break;
                            }
                        }
                    }
                }
                CallType::European | CallType::Bermudan => {
                    // Use the specific entry date
                    if entry.start_date > settlement {
                        dates.push(entry.start_date);
                    }
                }
                CallType::Mandatory => {
                    // Mandatory calls treated like single date
                    if entry.start_date > settlement {
                        dates.push(entry.start_date);
                    }
                }
            }
        }

        dates.sort();
        dates.dedup();
        dates
    }

    /// Returns the next call date after the given date.
    #[must_use]
    pub fn next_call_date_after(&self, date: Date) -> Option<Date> {
        self.all_workout_dates(date, self.base.maturity()?)
            .into_iter()
            .find(|&d| d > date)
    }

    /// The base bond's redemption per 100 of face, as call prices are.
    fn redemption_per_100(&self) -> Decimal {
        self.base.redemption_value() * Decimal::ONE_HUNDRED / self.base.face_value()
    }

    /// The payments to `workout_date` if the bond is repaid on it at `redemption`, all per 100
    /// of face.
    fn cash_per_100_to_workout(
        &self,
        settlement: Date,
        workout_date: Date,
        redemption: Decimal,
    ) -> Vec<BondCashFlow> {
        let mut flows = self.base.cash_flows(settlement);

        // Remove flows after workout date
        flows.retain(|cf| cf.date <= workout_date);
        for flow in &mut flows {
            flow.amount = flow.amount * Decimal::ONE_HUNDRED / self.base.face_value();
        }

        match flows.last_mut() {
            Some(last) if last.date == workout_date => {
                if last.is_principal() {
                    last.amount -= self.redemption_per_100();
                }
                last.amount += redemption;
            }
            _ if workout_date > settlement => {
                flows.push(BondCashFlow::principal(workout_date, redemption));
            }
            _ => {}
        }

        flows
    }

    /// Solves for yield given cash flows and target price.
    fn solve_yield(
        &self,
        flows: &[BondCashFlow],
        clean_price: Decimal,
        settlement: Date,
    ) -> BondResult<Decimal> {
        let accrued = self.base.accrued_interest(settlement);
        let target_dirty = clean_price + accrued;
        let target = target_dirty.to_string().parse::<f64>().unwrap_or(100.0);

        let freq = f64::from(self.base.frequency().periods_per_year());
        let coupon_rate = self
            .base
            .coupon_rate()
            .to_string()
            .parse::<f64>()
            .unwrap_or(0.05);
        let initial_guess = coupon_rate;

        // Collect flow data for closures
        let flow_data: Vec<(f64, f64)> = flows
            .iter()
            .map(|cf| {
                let t = settlement.days_between(&cf.date) as f64 / 365.0;
                let amount = cf.amount.to_string().parse::<f64>().unwrap_or(0.0);
                (t, amount)
            })
            .collect();

        let objective = |y: f64| {
            let mut pv = 0.0;
            for &(t, amount) in &flow_data {
                let df = 1.0 / portable::pow(1.0 + y / freq, freq * t);
                pv += amount * df;
            }
            pv - target
        };

        let derivative = |y: f64| {
            let mut dpv = 0.0;
            for &(t, amount) in &flow_data {
                let df = 1.0 / portable::pow(1.0 + y / freq, freq * t);
                dpv += amount * (-t) * df / (1.0 + y / freq);
            }
            dpv
        };

        let config = SolverConfig::new(1e-10, 100);
        let result = newton_raphson(objective, derivative, initial_guess, &config)
            .map_err(|_| BondError::YieldConvergenceFailed { iterations: 100 })?;

        Ok(Decimal::from_f64_retain(result.root).unwrap_or(Decimal::ZERO))
    }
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

    fn yield_to_put(&self, price: Decimal, settlement: Date) -> Option<Decimal> {
        let put_schedule = self.put_schedule.as_ref()?;
        let first_put = put_schedule.first_put_date()?;
        let put_price = put_schedule.first_put_price()?;

        if first_put <= settlement {
            return None;
        }

        let put_price = Decimal::from_f64_retain(put_price).unwrap_or(Decimal::ONE_HUNDRED);
        let flows = self.cash_per_100_to_workout(settlement, first_put, put_price);
        self.solve_yield(&flows, price, settlement).ok()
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
    use crate::types::{CallEntry, PutEntry, PutType};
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

        let dates = callable.all_workout_dates(settlement, date(2030, 6, 15));

        // Should have workout dates on coupon dates after first call
        assert!(!dates.is_empty());
        assert!(dates.iter().all(|d| *d > settlement));
        assert!(dates.iter().all(|d| *d >= date(2025, 6, 15)));
    }

    #[test]
    fn test_make_whole_bond() {
        let base = create_base_bond();
        let call_schedule = CallSchedule::make_whole(25.0) // T+25 bps
            .with_entry(CallEntry::new(date(2022, 6, 15), 100.0));

        let callable = CallableBond::new(base, call_schedule);

        assert!(callable.is_make_whole());
        assert_eq!(callable.make_whole_spread(), Some(25.0));
        assert_eq!(callable.bond_type(), BondType::MakeWholeCallable);

        // Test make-whole price calculation
        let mw_price = callable.make_whole_call_price(date(2025, 6, 15), 0.045);
        assert!(mw_price.is_ok());
        let price = mw_price.unwrap();
        // Price should be above par (positive coupon with low rates)
        assert!(price >= Decimal::ONE_HUNDRED);
    }

    #[test]
    fn yields_and_the_make_whole_price_are_the_same_whatever_the_face() {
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
                CallSchedule::make_whole(25.0).with_entry(CallEntry::new(date(2026, 6, 15), 102.0)),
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
                callable.make_whole_call_price(settlement, 0.03).unwrap(),
                callable.make_whole_call_price(settlement, 0.09).unwrap(),
            ]
        };
        let per_100 = quotes(dec!(100));
        assert!(per_100[..4]
            .iter()
            .all(|y| *y > dec!(0.04) && *y < dec!(0.08)));
        assert!(per_100[4] > dec!(107) && per_100[4] < dec!(110));
        // At 9.25% the payments are worth less than the first call's price.
        assert_eq!(per_100[5], dec!(102));
        assert_eq!(quotes(dec!(1000)), per_100);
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
        let bond = CallableBond::new_putable(base).with_put_schedule(put_schedule);

        assert_eq!(bond.bond_type(), BondType::Puttable);
        assert_eq!(bond.call_type(), None);
        assert!(!bond.is_make_whole());
        assert_eq!(bond.make_whole_spread(), None);

        // Workout dates should be empty (no calls).
        let dates = bond.all_workout_dates(date(2024, 1, 1), date(2030, 6, 15));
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
