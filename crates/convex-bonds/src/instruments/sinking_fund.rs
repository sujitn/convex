//! Sinking fund bond implementation.
//!
//! Provides sinking fund bonds with:
//! - Scheduled mandatory principal redemptions
//! - Average life
//! - Factor-adjusted cash flows

use rust_decimal::Decimal;

use convex_core::types::{Currency, Date, Frequency};

use crate::contracts::{AverageLife, BondCalendars, BondContract, BondContractError, BondTerms};
use crate::error::{BondError, BondResult};
use crate::instruments::FixedRateBond;
use crate::traits::{AmortizingBond, Bond, BondCashFlow, FixedCouponBond};
use crate::types::{AmortizationSchedule, AmortizationType, BondIdentifiers, BondType, CalendarId};

/// A single sinking fund payment.
///
/// Represents a mandatory redemption where the issuer must retire
/// a specified amount of bonds at the sinking fund price.
#[derive(Debug, Clone, PartialEq)]
pub struct SinkingFundPayment {
    /// Date of the sinking fund payment
    pub date: Date,
    /// Par amount to be retired (as percentage of original face)
    pub amount_pct: f64,
    /// Price paid for redemption (percentage of par, usually 100)
    pub price: f64,
}

impl SinkingFundPayment {
    /// Creates a new sinking fund payment.
    #[must_use]
    pub fn new(date: Date, amount_pct: f64) -> Self {
        Self {
            date,
            amount_pct,
            price: 100.0, // Par redemption by default
        }
    }

    /// Creates a sinking fund payment with custom price.
    #[must_use]
    pub fn with_price(date: Date, amount_pct: f64, price: f64) -> Self {
        Self {
            date,
            amount_pct,
            price,
        }
    }

    /// Returns the amount as a decimal fraction.
    #[must_use]
    pub fn amount_decimal(&self) -> f64 {
        self.amount_pct / 100.0
    }
}

/// Sinking fund schedule defining mandatory redemptions.
///
/// A sinking fund requires the issuer to periodically retire
/// a portion of the outstanding bonds, reducing credit risk
/// over time.
///
/// # Example
///
/// ```rust,ignore
/// use convex_bonds::instruments::SinkingFundSchedule;
///
/// // 20% annual sinking fund starting year 5
/// let schedule = SinkingFundSchedule::new()
///     .with_payment(SinkingFundPayment::new(date!(2025-06-15), 20.0))
///     .with_payment(SinkingFundPayment::new(date!(2026-06-15), 20.0))
///     .with_payment(SinkingFundPayment::new(date!(2027-06-15), 20.0))
///     .with_payment(SinkingFundPayment::new(date!(2028-06-15), 20.0));
/// ```
#[derive(Debug, Clone, Default)]
pub struct SinkingFundSchedule {
    /// Individual sinking fund payments
    payments: Vec<SinkingFundPayment>,
}

impl SinkingFundSchedule {
    /// Creates a new empty sinking fund schedule.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a schedule from a vector of payments.
    #[must_use]
    pub fn from_payments(payments: Vec<SinkingFundPayment>) -> Self {
        Self { payments }
    }

    /// Adds a payment to the schedule.
    #[must_use]
    pub fn with_payment(mut self, payment: SinkingFundPayment) -> Self {
        self.payments.push(payment);
        self
    }

    /// Returns remaining principal after sinking fund payments.
    ///
    /// # Arguments
    ///
    /// * `settlement` - Date to calculate remaining principal as of
    ///
    /// # Returns
    ///
    /// Remaining principal as a percentage of original face (0.0 to 100.0)
    #[must_use]
    pub fn remaining_principal_pct(&self, settlement: Date) -> f64 {
        let retired: f64 = self
            .payments
            .iter()
            .filter(|p| p.date <= settlement)
            .map(|p| p.amount_pct)
            .sum();

        (100.0 - retired).max(0.0)
    }

    /// Returns the factor (remaining / original) as of a date.
    #[must_use]
    pub fn factor(&self, settlement: Date) -> f64 {
        self.remaining_principal_pct(settlement) / 100.0
    }

    /// Returns all payment dates after settlement.
    #[must_use]
    pub fn payment_dates_from(&self, settlement: Date) -> Vec<Date> {
        self.payments
            .iter()
            .filter(|p| p.date > settlement)
            .map(|p| p.date)
            .collect()
    }

    /// Returns total percentage to be sunk.
    #[must_use]
    pub fn total_sinking_pct(&self) -> f64 {
        self.payments.iter().map(|p| p.amount_pct).sum()
    }

    /// Converts to an `AmortizationSchedule` for use with standard calculations.
    #[must_use]
    pub fn to_amortization_schedule(&self) -> AmortizationSchedule {
        let mut schedule = AmortizationSchedule::new(AmortizationType::SinkingFund);
        for payment in &self.payments {
            schedule = schedule.with_entry(crate::types::AmortizationEntry::new(
                payment.date,
                payment.amount_pct,
            ));
        }
        schedule.compute_remaining_factors();
        schedule
    }

    /// Sorts payments by date.
    pub fn sort_payments(&mut self) {
        self.payments.sort_by_key(|p| p.date);
    }
}

/// A sinking fund bond wrapping a fixed rate bond with mandatory redemptions.
///
/// Sinking fund bonds have scheduled principal repayments that reduce
/// the outstanding amount over time, providing credit protection to holders.
///
/// # Features
///
/// - Factor-adjusted cash flows based on remaining principal
/// - Average life calculation
/// - Yield-to-average-life calculation
///
/// # Performance
///
/// - Average life: < 500ns
/// - Factor calculation: < 100ns
/// - Cash flow generation: < 2μs
///
/// # Example
///
/// ```rust,ignore
/// use convex_bonds::instruments::{SinkingFundBond, SinkingFundSchedule, SinkingFundPayment};
///
/// let schedule = SinkingFundSchedule::new()
///     .with_payment(SinkingFundPayment::new(date!(2025-06-15), 25.0))
///     .with_payment(SinkingFundPayment::new(date!(2026-06-15), 25.0))
///     .with_payment(SinkingFundPayment::new(date!(2027-06-15), 25.0))
///     .with_payment(SinkingFundPayment::new(date!(2028-06-15), 25.0));
///
/// let sf_bond = SinkingFundBond::new(base_bond, schedule)?;
///
/// // Get current factor
/// let factor = sf_bond.factor(settlement);
///
/// // Average life
/// let average_life = sf_bond.average_life(settlement)?;
/// ```
#[derive(Debug, Clone)]
pub struct SinkingFundBond {
    /// Underlying fixed-rate bond
    base: FixedRateBond,
    /// Sinking fund schedule
    sinking_schedule: SinkingFundSchedule,
    /// Original face value (for factor calculations)
    original_face: Decimal,
    /// Cached amortization schedule
    amortization: AmortizationSchedule,
    /// The checked contract its schedule composes into
    contract: Box<BondContract>,
}

impl SinkingFundBond {
    /// A sinking fund bond whose schedule composes into a checked contract, so its
    /// cash flows and accrued interest can always be projected.
    ///
    /// # Errors
    ///
    /// Sinks unsorted or repeated, outside the bond's life, of no amount or over 100% of
    /// the face, or retiring more than the face; or the base bond's own contract errors.
    pub fn new(
        base: FixedRateBond,
        sinking_schedule: SinkingFundSchedule,
    ) -> Result<Self, BondContractError> {
        let contract = sinking_terms(&base, &sinking_schedule)?.build()?;
        Ok(Self::of_contract(base, sinking_schedule, contract))
    }

    /// [`SinkingFundBond::new`], its contract built on `calendars`, which the caller
    /// resolved for the calendars the base bond names: no name is looked up.
    ///
    /// # Errors
    ///
    /// As [`SinkingFundBond::new`].
    pub fn with_calendars(
        base: FixedRateBond,
        sinking_schedule: SinkingFundSchedule,
        calendars: &BondCalendars<'_>,
    ) -> Result<Self, BondContractError> {
        let contract = sinking_terms(&base, &sinking_schedule)?.build_with_calendars(calendars)?;
        Ok(Self::of_contract(base, sinking_schedule, contract))
    }

    fn of_contract(
        base: FixedRateBond,
        sinking_schedule: SinkingFundSchedule,
        contract: BondContract,
    ) -> Self {
        let contract = Box::new(contract);
        Self {
            original_face: base.face_value(),
            amortization: sinking_schedule.to_amortization_schedule(),
            base,
            sinking_schedule,
            contract,
        }
    }

    /// Returns a reference to the underlying bond.
    #[must_use]
    pub fn base_bond(&self) -> &FixedRateBond {
        &self.base
    }

    /// Returns a reference to the sinking fund schedule.
    #[must_use]
    pub fn sinking_schedule(&self) -> &SinkingFundSchedule {
        &self.sinking_schedule
    }

    /// Returns the original face value.
    #[must_use]
    pub fn original_face(&self) -> Decimal {
        self.original_face
    }

    /// The checked contract: its dated sinking cash over the shared core.
    #[must_use]
    pub fn contract(&self) -> &BondContract {
        &self.contract
    }

    /// Returns the current factor (remaining principal / original).
    #[must_use]
    pub fn current_factor(&self, settlement: Date) -> f64 {
        self.sinking_schedule.factor(settlement)
    }

    /// The average life from `settlement` of its mandatory sinking cash, as
    /// [`BondContract::average_life`] reads it.
    ///
    /// # Errors
    ///
    /// As that average life.
    pub fn average_life(&self, settlement: Date) -> Result<AverageLife, BondContractError> {
        self.contract.average_life(settlement)
    }

    /// Returns the remaining principal at settlement.
    #[must_use]
    pub fn remaining_principal(&self, settlement: Date) -> Decimal {
        let factor = Decimal::try_from(self.current_factor(settlement)).unwrap_or(Decimal::ONE);
        self.original_face * factor
    }
}

/// The base bond's terms with its mandatory sinks: the complete dated sinking cash,
/// repayments between coupon dates included.
fn sinking_terms(
    base: &FixedRateBond,
    schedule: &SinkingFundSchedule,
) -> Result<BondTerms, BondContractError> {
    use crate::contracts::PrincipalPrice;
    use convex_core::cashflows::{CashflowError, DatedValue, MAX_SCHEDULE_PERIODS};
    let mut terms = base.contract_terms()?;
    let payments = &schedule.payments;
    if payments.len() > MAX_SCHEDULE_PERIODS || payments.windows(2).any(|p| p[0].date >= p[1].date)
    {
        return Err(crate::contracts::invalid(
            "sinking_schedule",
            "requires bounded sorted unique dates",
        ));
    }
    let mut start = terms.schedule.start_date;
    let mut remaining = terms.face_value;
    let mut profile = Vec::new();
    for payment in payments {
        if payment.date <= start
            || payment.date > terms.schedule.end_date
            || !payment.amount_pct.is_finite()
            || payment.amount_pct <= 0.0
            || payment.amount_pct > 100.0
            || !payment.price.is_finite()
            || payment.price < 0.0
            || payment.price > 1000.0
        {
            return Err(crate::contracts::invalid(
                "sinking_schedule",
                "invalid dates/amount/price",
            ));
        }
        let pct = Decimal::try_from(payment.amount_pct)
            .map_err(|_| crate::contracts::invalid("sink.amount", "not Decimal"))?;
        let multiplier = Decimal::try_from(payment.price)
            .map_err(|_| crate::contracts::invalid("sink.price", "not Decimal"))?
            .checked_div(Decimal::ONE_HUNDRED)
            .ok_or(CashflowError::Arithmetic("sink price"))?;
        let retired = terms
            .face_value
            .checked_mul(pct)
            .and_then(|x| x.checked_div(Decimal::ONE_HUNDRED))
            .ok_or(CashflowError::Arithmetic("sink amount"))?;
        if retired > remaining {
            return Err(crate::contracts::invalid(
                "sinking_schedule",
                "repayments exceed original principal",
            ));
        }
        profile.push(DatedValue {
            start,
            end: payment.date,
            value: remaining,
        });
        terms.principal_prices.push(PrincipalPrice {
            effective_date: payment.date,
            multiplier,
            amount: if payment.date == terms.schedule.end_date {
                Some(retired)
            } else {
                None
            },
        });
        remaining = remaining
            .checked_sub(retired)
            .ok_or(CashflowError::Arithmetic("sink remaining"))?;
        start = payment.date;
    }
    if start < terms.schedule.end_date {
        profile.push(DatedValue {
            start,
            end: terms.schedule.end_date,
            value: remaining,
        });
    }
    if !profile.is_empty() {
        terms.profiles.notional = profile;
    }
    Ok(terms)
}

// Implement Bond trait
impl Bond for SinkingFundBond {
    fn yield_cash_flows(
        &self,
        settlement: Date,
        frequency: Frequency,
    ) -> BondResult<crate::pricing::discount_time::PreparedDatedCash> {
        self.base
            .prepare_yield_cash(settlement, frequency, &self.try_cash_flows(settlement)?)
    }

    fn try_cash_flows(&self, from: Date) -> BondResult<Vec<BondCashFlow>> {
        let mut flows = self
            .contract
            .fixed_projection(
                from,
                convex_core::cashflows::PaymentDateEntitlement::Exclude,
            )
            .and_then(|cash| cash.cashflows())
            .map_err(|e| BondError::invalid_spec(e.to_string()))?;
        // Each coupon period's year fraction, as the base bond's schedule counts it.
        let fractions: std::collections::BTreeMap<_, _> = self
            .base
            .try_cash_flows(from)?
            .into_iter()
            .filter_map(|cf| Some(((cf.accrual_start?, cf.accrual_end?), cf.year_fraction?)))
            .collect();
        for flow in flows.iter_mut().filter(|flow| flow.is_coupon()) {
            if let (Some(start), Some(end)) = (flow.accrual_start, flow.accrual_end) {
                flow.year_fraction = fractions.get(&(start, end)).copied();
            }
        }
        Ok(flows)
    }

    fn try_accrued_interest(&self, settlement: Date) -> BondResult<Decimal> {
        let cash = self
            .contract
            .fixed_projection(
                settlement,
                convex_core::cashflows::PaymentDateEntitlement::Exclude,
            )
            .map_err(|e| BondError::invalid_spec(e.to_string()))?;
        cash.accrued
            .checked_div(self.original_face)
            .and_then(|x| x.checked_mul(Decimal::ONE_HUNDRED))
            .ok_or_else(|| BondError::invalid_spec("accrued normalization overflow"))
    }
    fn identifiers(&self) -> &BondIdentifiers {
        self.base.identifiers()
    }

    fn bond_type(&self) -> BondType {
        BondType::SinkingFund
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
        self.original_face
    }

    fn frequency(&self) -> Frequency {
        self.base.frequency()
    }

    /// [`Self::try_cash_flows`], for a schedule [`SinkingFundBond::new`] has checked.
    ///
    /// # Panics
    ///
    /// When `try_cash_flows` refuses, as for a settlement before the issue date.
    fn cash_flows(&self, settlement: Date) -> Vec<BondCashFlow> {
        self.try_cash_flows(settlement)
            .expect("checked sinking fund bond cashflows")
    }

    fn next_coupon_date(&self, after: Date) -> Option<Date> {
        self.base.next_coupon_date(after)
    }

    fn previous_coupon_date(&self, before: Date) -> Option<Date> {
        self.base.previous_coupon_date(before)
    }

    /// [`Self::try_accrued_interest`], for a schedule [`SinkingFundBond::new`] has checked.
    ///
    /// # Panics
    ///
    /// When `try_accrued_interest` refuses, as for a settlement before the issue date.
    fn accrued_interest(&self, settlement: Date) -> Decimal {
        self.try_accrued_interest(settlement)
            .expect("checked sinking fund bond accrued")
    }

    fn day_count_convention(&self) -> &str {
        self.base.day_count_convention()
    }

    fn calendar(&self) -> &CalendarId {
        self.base.calendar()
    }

    fn redemption_value(&self) -> Decimal {
        // Final redemption is remaining principal at maturity
        let maturity = self.base.maturity().unwrap();
        self.remaining_principal(maturity)
    }
}

// Implement FixedCouponBond
impl FixedCouponBond for SinkingFundBond {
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

// Implement AmortizingBond
impl AmortizingBond for SinkingFundBond {
    fn amortization_schedule(&self) -> &AmortizationSchedule {
        &self.amortization
    }

    fn factor(&self, as_of: Date) -> f64 {
        self.current_factor(as_of)
    }

    fn outstanding_principal(&self, as_of: Date) -> Decimal {
        self.remaining_principal(as_of)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::instruments::FixedRateBond;
    use rust_decimal_macros::dec;

    fn date(y: i32, m: u32, d: u32) -> Date {
        Date::from_ymd(y, m, d).unwrap()
    }

    fn create_base_bond() -> FixedRateBond {
        FixedRateBond::builder()
            .cusip_unchecked("123456789")
            .coupon_percent(6.0)
            .maturity(date(2029, 6, 15))
            .issue_date(date(2019, 6, 15))
            .us_corporate()
            .build()
            .unwrap()
    }

    fn create_sinking_schedule() -> SinkingFundSchedule {
        SinkingFundSchedule::new()
            .with_payment(SinkingFundPayment::new(date(2025, 6, 15), 20.0))
            .with_payment(SinkingFundPayment::new(date(2026, 6, 15), 20.0))
            .with_payment(SinkingFundPayment::new(date(2027, 6, 15), 20.0))
            .with_payment(SinkingFundPayment::new(date(2028, 6, 15), 20.0))
    }

    #[test]
    fn test_sinking_fund_payment() {
        let payment = SinkingFundPayment::new(date(2025, 6, 15), 25.0);
        assert!((payment.amount_decimal() - 0.25).abs() < 1e-10);
        assert!((payment.price - 100.0).abs() < 1e-10);

        let custom = SinkingFundPayment::with_price(date(2025, 6, 15), 25.0, 102.0);
        assert!((custom.price - 102.0).abs() < 1e-10);
    }

    #[test]
    fn test_sinking_fund_schedule_factor() {
        let schedule = create_sinking_schedule();

        // Before any payments
        let factor = schedule.factor(date(2024, 1, 1));
        assert!((factor - 1.0).abs() < 0.001);

        // After first payment (20% retired)
        let factor = schedule.factor(date(2025, 7, 1));
        assert!((factor - 0.80).abs() < 0.001);

        // After two payments (40% retired)
        let factor = schedule.factor(date(2026, 7, 1));
        assert!((factor - 0.60).abs() < 0.001);

        // After all payments (80% retired, 20% remains)
        let factor = schedule.factor(date(2028, 7, 1));
        assert!((factor - 0.20).abs() < 0.001);
    }

    #[test]
    fn test_sinking_fund_to_amortization() {
        let schedule = create_sinking_schedule();
        let amort = schedule.to_amortization_schedule();

        assert_eq!(amort.amort_type, AmortizationType::SinkingFund);
        assert_eq!(amort.entries.len(), 4);
        assert!((amort.total_principal_pct() - 80.0).abs() < 0.001);
    }

    #[test]
    fn test_sinking_fund_bond_creation() {
        let base = create_base_bond();
        let schedule = create_sinking_schedule();
        let sf_bond = SinkingFundBond::new(base, schedule).unwrap();

        assert_eq!(sf_bond.bond_type(), BondType::SinkingFund);
        assert_eq!(sf_bond.original_face(), dec!(100));
    }

    #[test]
    fn test_sinking_fund_bond_factor() {
        let base = create_base_bond();
        let schedule = create_sinking_schedule();
        let sf_bond = SinkingFundBond::new(base, schedule).unwrap();

        let settlement = date(2025, 7, 1);
        let factor = sf_bond.current_factor(settlement);

        // After first 20% payment
        assert!((factor - 0.80).abs() < 0.001);

        let remaining = sf_bond.remaining_principal(settlement);
        assert_eq!(remaining, dec!(80));
    }

    #[test]
    fn test_sinking_fund_accrued_interest() {
        let base = create_base_bond();
        let schedule = create_sinking_schedule();
        let sf_bond = SinkingFundBond::new(base, schedule).unwrap();

        // Before any sinking fund payments
        let settlement1 = date(2024, 9, 15);
        let accrued1 = sf_bond.accrued_interest(settlement1);

        // After first 20% payment (factor = 0.80)
        let settlement2 = date(2025, 9, 15);
        let accrued2 = sf_bond.accrued_interest(settlement2);

        // Accrued should be proportionally less after sinking fund payment
        // (approximately 80% of original, but dates differ so not exact)
        assert!(accrued2 < accrued1 || accrued1 == Decimal::ZERO);
    }

    #[test]
    fn test_sinking_fund_cash_flows() {
        let base = create_base_bond();
        let schedule = create_sinking_schedule();
        let sf_bond = SinkingFundBond::new(base, schedule).unwrap();

        let settlement = date(2024, 7, 1);
        let flows = sf_bond.cash_flows(settlement);

        // Should have multiple cash flows
        assert!(!flows.is_empty());

        // Should have sinking fund principal payments
        let principal_flows: Vec<_> = flows
            .iter()
            .filter(|cf| cf.flow_type == crate::traits::CashFlowType::Principal)
            .collect();
        assert!(!principal_flows.is_empty());
    }

    #[test]
    fn test_amortizing_bond_trait() {
        let base = create_base_bond();
        let schedule = create_sinking_schedule();
        let sf_bond = SinkingFundBond::new(base, schedule).unwrap();

        let settlement = date(2025, 7, 1);

        // Test AmortizingBond trait methods
        let factor = sf_bond.factor(settlement);
        assert!((factor - 0.80).abs() < 0.001);

        let outstanding = sf_bond.outstanding_principal(settlement);
        assert_eq!(outstanding, dec!(80));

        let next_principal = sf_bond.next_principal_date(settlement);
        assert_eq!(next_principal, Some(date(2026, 6, 15)));
    }

    #[test]
    fn a_checked_sinker_projects_from_issue_to_after_maturity_and_refuses_before_issue() {
        let sinker = SinkingFundBond::new(create_base_bond(), create_sinking_schedule()).unwrap();
        for settlement in [
            date(2019, 6, 15),
            date(2028, 7, 1),
            date(2029, 6, 15),
            date(2030, 1, 1),
        ] {
            assert!(sinker.try_cash_flows(settlement).is_ok(), "{settlement}");
            assert!(
                sinker.try_accrued_interest(settlement).is_ok(),
                "{settlement}"
            );
        }
        // 16 days of 6% on 30/360, on the 20% outstanding after the last sink.
        let accrued = dec!(6) * dec!(16) / dec!(360) * dec!(0.2);
        assert!((sinker.accrued_interest(date(2028, 7, 1)) - accrued).abs() < dec!(1e-20));
        assert!(sinker.cash_flows(date(2029, 6, 15)).is_empty());
        assert!(sinker.try_cash_flows(date(2019, 1, 1)).is_err());
        assert!(sinker.try_accrued_interest(date(2019, 1, 1)).is_err());
    }

    #[test]
    fn test_total_sinking_pct() {
        let schedule = create_sinking_schedule();
        assert!((schedule.total_sinking_pct() - 80.0).abs() < 0.001);

        // Full sinking
        let full = SinkingFundSchedule::new()
            .with_payment(SinkingFundPayment::new(date(2025, 6, 15), 50.0))
            .with_payment(SinkingFundPayment::new(date(2026, 6, 15), 50.0));
        assert!((full.total_sinking_pct() - 100.0).abs() < 0.001);
    }

    #[test]
    fn a_sinker_coupon_is_its_base_coupon_on_the_face_outstanding() {
        // ACT/360 with a short first coupon, Feb 12 to Jun 15 2025: 123 days, not a half
        // year. Jun 15 2025 is a Sunday, so it is paid on the Monday.
        let base = FixedRateBond::builder()
            .cusip_unchecked("SINK_STUB")
            .coupon_percent(6.0)
            .maturity(date(2030, 6, 15))
            .issue_date(date(2025, 2, 12))
            .dated_date(date(2025, 2, 12))
            .first_coupon_date(date(2025, 6, 15))
            .us_corporate()
            .day_count(convex_core::daycounts::DayCountConvention::Act360)
            .build()
            .unwrap();
        let base_flows = base.cash_flows(date(2025, 3, 1));
        let schedule = SinkingFundSchedule::new()
            .with_payment(SinkingFundPayment::new(date(2027, 6, 15), 20.0))
            .with_payment(SinkingFundPayment::new(date(2029, 12, 15), 20.0));
        let flows = SinkingFundBond::new(base, schedule)
            .unwrap()
            .cash_flows(date(2025, 3, 1));
        let paid_on = |day: Date, is_coupon: bool| {
            flows
                .iter()
                .find(|flow| flow.date == day && flow.is_coupon() == is_coupon)
                .map(|flow| flow.amount)
                .unwrap()
        };
        let base_coupon = |day: Date| {
            base_flows
                .iter()
                .find(|flow| flow.date == day)
                .unwrap()
                .amount
        };
        let is_close = |left: Decimal, right: Decimal| (left - right).abs() < dec!(1e-20);
        let first = date(2025, 6, 16);
        assert!(is_close(
            paid_on(first, true),
            dec!(6) * dec!(123) / dec!(360)
        ));
        // After the first 20% sink, each coupon is the base coupon on the 80% outstanding.
        let later = date(2027, 12, 15);
        assert!(is_close(
            paid_on(later, true),
            base_coupon(later) * dec!(0.8)
        ));
        // Dec 15 2029 is a Saturday: its sink is paid with that coupon, on the Monday.
        assert_eq!(paid_on(date(2029, 12, 17), false), dec!(20));
        // Jun 15 2030, maturity, is a Saturday: its coupon on the 60% left, and the 60%, are
        // paid on the Monday.
        let redemption = date(2030, 6, 17);
        let last_coupon = base_coupon(redemption) - dec!(100);
        assert!(is_close(paid_on(redemption, true), last_coupon * dec!(0.6)));
        assert_eq!(paid_on(redemption, false), dec!(60));
    }

    #[test]
    fn an_ex_coupon_sinker_coupon_is_not_paid() {
        let base = FixedRateBond::builder()
            .cusip_unchecked("SINK_GILT")
            .coupon_percent(4.0)
            .maturity(date(2030, 1, 15))
            .issue_date(date(2020, 1, 15))
            .uk_gilt()
            .build()
            .unwrap();
        let schedule = SinkingFundSchedule::new()
            .with_payment(SinkingFundPayment::new(date(2027, 1, 15), 20.0));
        // Three business days before the January coupon, inside the gilt's ex-coupon period.
        let flows = SinkingFundBond::new(base, schedule)
            .unwrap()
            .cash_flows(date(2025, 1, 10));
        assert!(!flows
            .iter()
            .any(|flow| flow.date == date(2025, 1, 15) && flow.is_coupon()));
        assert!(flows
            .iter()
            .any(|flow| flow.date == date(2025, 7, 15) && flow.is_coupon()));
    }

    /// Regression: sink-date coupon uses pre-paydown factor.
    #[test]
    fn test_sinker_coupon_uses_pre_paydown_factor() {
        use convex_core::calendars::BusinessDayConvention;
        use convex_core::daycounts::DayCountConvention;
        use convex_core::{Currency, Date};
        use rust_decimal::Decimal;
        use rust_decimal_macros::dec;

        let issue = Date::from_ymd(2020, 12, 15).unwrap();
        let maturity = Date::from_ymd(2030, 12, 15).unwrap();
        let base = FixedRateBond::builder()
            .cusip_unchecked("SINK_TEST")
            .coupon_rate(dec!(0.05))
            .issue_date(issue)
            .maturity(maturity)
            .frequency(Frequency::SemiAnnual)
            .day_count(DayCountConvention::Thirty360US)
            .currency(Currency::USD)
            .face_value(dec!(100))
            .calendar(crate::types::CalendarId::new(""))
            .business_day_convention(BusinessDayConvention::Unadjusted)
            .build()
            .unwrap();
        let schedule = SinkingFundSchedule::new()
            .with_payment(SinkingFundPayment::new(date(2026, 12, 15), 20.0))
            .with_payment(SinkingFundPayment::new(date(2027, 12, 15), 20.0))
            .with_payment(SinkingFundPayment::new(date(2028, 12, 15), 20.0))
            .with_payment(SinkingFundPayment::new(date(2029, 12, 15), 20.0))
            .with_payment(SinkingFundPayment::new(date(2030, 12, 15), 20.0));
        let bond = SinkingFundBond::new(base, schedule).unwrap();

        let flows = bond.cash_flows(date(2025, 12, 31));

        let mat_coupon = flows
            .iter()
            .find(|cf| cf.date == maturity && cf.is_coupon())
            .expect("maturity coupon missing");
        assert!((mat_coupon.amount - dec!(0.5)).abs() < dec!(0.0001));

        let coupon_total: Decimal = flows
            .iter()
            .filter(|cf| cf.is_coupon())
            .map(|cf| cf.amount)
            .sum();
        assert!((coupon_total - dec!(15.0)).abs() < dec!(0.001));
    }
}
