//! Full fixed-cash workout quotations, separate from option valuation and events.
use super::*;
use convex_bonds::{
    contracts::{
        BondContract, BondProjection, BondTerms, ExerciseDates, ExerciseRight, ExerciseStyle,
        WorkoutProjection,
    },
    types::CalendarId,
};
use convex_core::{
    calendars::Calendar,
    cashflows::{settlement_date, PaymentDateEntitlement},
};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

/// Maximum examined future contractual exercise dates in one quotation.
pub const MAX_WORKOUT_DATES: u32 = 16_384;
/// Maximum reserved individual cash discount evaluations, including inverses.
pub const MAX_WORKOUT_CASH_EVALUATIONS: u64 = 67_108_864;

/// Full legal workout choice; a maturity date is not an arbitrary call date.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum WorkoutSelection {
    /// Original maturity cash, conditional on no early exercise.
    Maturity {},
    /// Exact original provision and permitted early exercise date.
    Exercise {
        /// Source index in the original full exercise terms.
        provision: u32,
        /// Exact contractual exercise date, not its later cash date.
        date: Date,
    },
}
/// Caller-supplied notice knowledge and policy, without a system clock.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum WorkoutNotice {
    /// No outstanding notice; new notice cannot precede this explicit date.
    Unnotified {
        /// Policy date, e.g. the caller's applicable day-after-trade rule.
        earliest_notice: Date,
    },
    /// A supplied timely original notice forces this redemption path.
    Notified {
        /// Exact original provision.
        provision: u32,
        /// Exact future contractual exercise date.
        exercise: Date,
        /// Actual supplied date the notice was issued.
        notice_date: Date,
    },
}
/// Quotation ownership, information origin and explicit purchase cash boundary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct WorkoutContext {
    /// Actual supplied information date, independent of purchase settlement.
    pub reference_date: Date,
    /// Original purchase trade date, checked under contractual settlement terms.
    pub trade_date: Date,
    /// Purchase settlement; every exercise must be strictly later.
    pub settlement: Date,
    /// Explicit ownership of same-day scheduled cash.
    pub on_payment: PaymentDateEntitlement,
    /// Original notice facts or future-notice policy.
    pub notice: WorkoutNotice,
}
/// All-date quotation bounds; native inverse controls are never relaxed.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct WorkoutSolveSettings {
    /// Original closed yield domain and native price/parameter/work tolerances.
    pub inverse: BondInverseSettings,
    /// Positive ceiling on examined future contractual exercise dates.
    pub max_dates: u32,
    /// Positive ceiling on reserved individual cash discount evaluations.
    pub max_cash_evaluations: u64,
}
impl WorkoutSolveSettings {
    pub(super) fn check_budgets(&self) -> WorkflowResult<()> {
        if self.max_dates == 0
            || self.max_dates > MAX_WORKOUT_DATES
            || self.max_cash_evaluations == 0
            || self.max_cash_evaluations > MAX_WORKOUT_CASH_EVALUATIONS
        {
            return Err(invalid(
                "workout.settings",
                "positive bounded contractual-date and cash-evaluation budgets required",
            ));
        }
        Ok(())
    }
    /// The cash discount evaluations `paths` inverses may take over at most `cash` cash
    /// flows each, reserved before any is solved.
    pub(super) fn reserve_cash_evaluations(
        &self,
        paths: usize,
        cash: usize,
    ) -> WorkflowResult<u64> {
        let reserved = (paths as u64)
            .checked_mul(cash as u64 + 2)
            .and_then(|n| n.checked_mul(u64::from(self.inverse.max_iterations) + 8))
            .ok_or(CashflowError::BoundExceeded("workout cash evaluations"))?;
        if reserved > self.max_cash_evaluations {
            return Err(CashflowError::BoundExceeded("workout cash evaluations").into());
        }
        Ok(reserved)
    }
}
/// Add the cash discount evaluations an inverse took to `total`.
pub(super) fn charge_cash_evaluations(
    total: &mut u64,
    inverse: &BondInverse,
) -> WorkflowResult<()> {
    *total = (inverse.valuation.cash.cashflows()?.len() as u64)
        .checked_mul(inverse.price_evaluations as u64)
        .and_then(|n| total.checked_add(n))
        .ok_or(CashflowError::BoundExceeded("workout cash evaluations"))?;
    Ok(())
}
/// Original exercise economics; complete scheduled source cash is retained once.
#[derive(Debug, Clone, Serialize)]
pub struct WorkoutCashDetails {
    /// Actual separate last notice, exercise and cash dates.
    pub dates: ExerciseDates,
    /// Call or put, retained independently from yield selection.
    pub right: ExerciseRight,
    /// Principal after same-day scheduled reductions, before early retirement.
    #[serde(serialize_with = "rust_decimal::serde::str::serialize")]
    pub outstanding_principal: Decimal,
    /// Unrounded contracted redemption price times remaining principal.
    #[serde(serialize_with = "rust_decimal::serde::str::serialize")]
    pub redemption: Decimal,
    /// Separate original partial coupon, zero for included-accrued terms.
    #[serde(serialize_with = "rust_decimal::serde::str::serialize")]
    pub accrued_cash: Decimal,
    /// Once-rounded early redemption cash, excluding delayed completed claims.
    #[serde(serialize_with = "rust_decimal::serde::str::serialize")]
    pub settlement_cash: Decimal,
}
/// Original native full-cash price or closed-domain yield inverse.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum WorkoutValue {
    /// Price at the caller's annualized dated-cash yield.
    Price(Box<BondValue>),
    /// Accepted original same-pricer inverse and final native residual.
    Yield(Box<BondInverse>),
}
/// Complete one-path conditional quotation, never an option price or event.
#[derive(Debug, Clone, Serialize)]
pub struct WorkoutQuotation {
    /// Full original contract, including all profiles and legal exercise terms.
    pub source: BondTerms,
    /// Original information/purchase/notice state.
    pub context: WorkoutContext,
    /// Exact source provision/date or original maturity.
    pub selection: WorkoutSelection,
    /// Original cash, entitlement and accrual before hypothetical early exercise.
    pub source_cash: BondProjection,
    /// Actual early redemption; absent for conditional maturity cash.
    pub exercise: Option<WorkoutCashDetails>,
    /// Original native price or inverse, including complete used workout cash.
    pub quotation: WorkoutValue,
}
pub(super) struct PreparedWorkout {
    pub(super) cash: PreparedBondCash,
    pub(super) source_cash: BondProjection,
    pub(super) exercise: Option<WorkoutCashDetails>,
}
/// Complete checked immutable native inputs; calendar identity is explicit.
pub struct WorkoutInputs<'a> {
    /// Original checked full bond contract.
    pub contract: &'a BondContract,
    /// Original information, purchase and notice state.
    pub context: &'a WorkoutContext,
    /// Exact original exercise-calendar identity and actual supplied calendar.
    pub exercise_calendar: (&'a CalendarId, &'a dyn Calendar),
    /// Original purchase settlement calendar identity and actual supplied data.
    pub purchase_calendar: (&'a CalendarId, &'a dyn Calendar),
}
pub(super) fn purchase(input: &WorkoutInputs<'_>) -> WorkflowResult<()> {
    check_purchase(
        input.contract.terms(),
        input.context,
        input.purchase_calendar,
    )
}
/// The trade settles at the settlement date under the bond's own lag and calendar.
pub(super) fn check_purchase(
    t: &BondTerms,
    c: &WorkoutContext,
    (calendar_id, calendar): (&CalendarId, &dyn Calendar),
) -> WorkflowResult<()> {
    if calendar_id != &t.calendars.payment
        || c.trade_date < t.issue_date
        || c.trade_date > c.settlement
        || !(1..=9999).contains(&c.trade_date.year())
    {
        return Err(invalid(
            "workout.purchase",
            "original purchase calendar and valid trade-to-settlement ordering required",
        ));
    }
    let expected = settlement_date(
        c.trade_date,
        t.settlement_lag,
        t.settlement_adjustment,
        calendar,
    )?;
    if expected != c.settlement {
        return Err(invalid(
            "workout.purchase",
            "supplied purchase settlement differs from original contractual lag/calendar",
        ));
    }
    Ok(())
}
pub(super) fn context(contract: &BondContract, c: &WorkoutContext) -> WorkflowResult<()> {
    if c.settlement >= contract.terms().schedule.end_date {
        return Err(invalid(
            "workout.context",
            "purchase settlement before contractual maturity required",
        ));
    }
    check_information(contract.terms(), c)
}
/// The information date lies between issue and settlement, and the notice facts or
/// policy are known at it.
pub(super) fn check_information(t: &BondTerms, c: &WorkoutContext) -> WorkflowResult<()> {
    if !(1..=9999).contains(&c.reference_date.year())
        || c.reference_date < t.issue_date
        || c.reference_date > c.settlement
    {
        return Err(invalid(
            "workout.context",
            "information date between issue and purchase settlement required",
        ));
    }
    match c.notice {
        WorkoutNotice::Unnotified { earliest_notice } => {
            if !(1..=9999).contains(&earliest_notice.year()) || earliest_notice < c.reference_date {
                return Err(invalid(
                    "workout.notice",
                    "explicit earliest new notice cannot precede information date",
                ));
            }
        }
        WorkoutNotice::Notified { notice_date, .. } => {
            if notice_date < t.issue_date || notice_date > c.reference_date {
                return Err(invalid(
                    "workout.notice",
                    "supplied actual notice must be known at information date and after issue",
                ));
            }
        }
    }
    Ok(())
}
pub(super) fn prepare(
    contract: &BondContract,
    c: &WorkoutContext,
    choice: &WorkoutSelection,
    calendar_id: &CalendarId,
    calendar: &dyn Calendar,
) -> WorkflowResult<PreparedWorkout> {
    context(contract, c)?;
    if calendar_id != &contract.terms().calendars.exercise {
        return Err(invalid(
            "workout.calendar",
            "exact original exercise calendar required",
        ));
    }
    match choice {
        WorkoutSelection::Maturity {} => {
            if matches!(c.notice, WorkoutNotice::Notified { .. }) {
                return Err(invalid(
                    "workout.selection",
                    "supplied notice forces its exact early redemption path",
                ));
            }
            let source_cash = contract.fixed_projection(c.settlement, c.on_payment)?;
            Ok(PreparedWorkout {
                cash: PreparedBondCash::workout(contract, c.settlement, source_cash.clone()),
                source_cash,
                exercise: None,
            })
        }
        WorkoutSelection::Exercise { provision, date } => {
            let WorkoutProjection {
                original,
                cash,
                dates,
                outstanding_principal,
                redemption,
                accrued_cash,
                settlement_cash,
            } = contract.fixed_workout_projection(
                c.settlement,
                c.on_payment,
                *provision as usize,
                *date,
                calendar_id,
                calendar,
            )?;
            match c.notice {
                WorkoutNotice::Unnotified { earliest_notice } if dates.notice < earliest_notice => {
                    return Err(invalid(
                        "workout.notice",
                        "required notice deadline precedes explicit earliest new notice",
                    ));
                }
                WorkoutNotice::Notified {
                    provision: p,
                    exercise,
                    notice_date,
                } if p != *provision || exercise != *date || notice_date > dates.notice => {
                    return Err(invalid(
                        "workout.notice",
                        "exact original provision/exercise and timely supplied notice required",
                    ));
                }
                _ => {}
            }
            let right = contract.terms().exercise[*provision as usize].right;
            Ok(PreparedWorkout {
                cash: PreparedBondCash::workout(contract, c.settlement, cash),
                source_cash: original,
                exercise: Some(WorkoutCashDetails {
                    dates,
                    right,
                    outstanding_principal,
                    redemption,
                    accrued_cash,
                    settlement_cash,
                }),
            })
        }
    }
}
fn output(
    contract: &BondContract,
    c: &WorkoutContext,
    choice: &WorkoutSelection,
    p: PreparedWorkout,
    v: WorkoutValue,
) -> WorkoutQuotation {
    WorkoutQuotation {
        source: contract.terms().clone(),
        context: c.clone(),
        selection: choice.clone(),
        source_cash: p.source_cash,
        exercise: p.exercise,
        quotation: v,
    }
}
/// Quote complete permitted workout cash at an explicit dated yield. Optional
/// model valuation and normal workflow plain-pricer restrictions are unchanged.
pub fn quote_workout_price(
    input: &WorkoutInputs<'_>,
    choice: &WorkoutSelection,
    convention: DatedYieldConvention,
    decimal_yield: f64,
) -> WorkflowResult<WorkoutQuotation> {
    purchase(input)?;
    let WorkoutInputs {
        contract,
        context: c,
        exercise_calendar: (calendar_id, calendar),
        ..
    } = input;
    let p = prepare(contract, c, choice, calendar_id, *calendar)?;
    let v = p.cash.price_yield(decimal_yield, convention)?;
    Ok(output(
        contract,
        c,
        choice,
        p,
        WorkoutValue::Price(Box::new(v)),
    ))
}
/// The dated-yield risk of one workout path at `decimal_yield`: the cash
/// [`quote_workout_price`] prices, under the same purchase, notice and calendar checks,
/// differentiated analytically. On the worst path at the yield to worst it is the risk to
/// worst on that path; a move that would change the worst is not seen.
pub fn quote_workout_yield_risk(
    input: &WorkoutInputs<'_>,
    choice: &WorkoutSelection,
    convention: DatedYieldConvention,
    decimal_yield: f64,
) -> WorkflowResult<BondYieldRisk> {
    purchase(input)?;
    let WorkoutInputs {
        contract,
        context: c,
        exercise_calendar: (calendar_id, calendar),
        ..
    } = input;
    prepare(contract, c, choice, calendar_id, *calendar)?
        .cash
        .yield_risk(decimal_yield, convention)
}
/// Invert the same complete workout cash under unchanged native quote bounds.
pub fn quote_workout_yield(
    input: &WorkoutInputs<'_>,
    choice: &WorkoutSelection,
    convention: DatedYieldConvention,
    target: BondPriceTarget,
    settings: BondInverseSettings,
) -> WorkflowResult<WorkoutQuotation> {
    purchase(input)?;
    let WorkoutInputs {
        contract,
        context: c,
        exercise_calendar: (calendar_id, calendar),
        ..
    } = input;
    let p = prepare(contract, c, choice, calendar_id, *calendar)?;
    let v = solve_bond_yield(&p.cash, convention, target, settings)?;
    Ok(output(
        contract,
        c,
        choice,
        p,
        WorkoutValue::Yield(Box::new(v)),
    ))
}
/// Compact per-path diagnostics. Full source terms/cash, convention, observed
/// target and inverse settings are retained once; no full path is discarded.
#[derive(Debug, Clone, Serialize)]
pub struct WorkoutYieldSummary {
    /// Exact source provision/date or conditional maturity.
    pub selection: WorkoutSelection,
    /// Actual early exercise cash and legal dates.
    pub exercise: Option<WorkoutCashDetails>,
    /// Annualized decimal yield under the common declared convention.
    pub decimal_yield: f64,
    /// Original signed native dirty-price residual.
    pub native_residual: f64,
    /// Original-face clean price, after original purchase accrual/rebate.
    pub clean_per100: f64,
    /// Repriced original-face dirty value, preserving observed target separately.
    pub dirty_per100: f64,
    /// Original purchase accrued/rebate, in original-face units.
    pub accrued_per100: f64,
    /// Actual original bounded solver iterations.
    pub iterations: u32,
    /// Actual original pricer evaluations.
    pub price_evaluations: usize,
}
/// Complete all-date conditional quotation; puts remain separate holder choices.
#[derive(Debug, Clone, Serialize)]
pub struct WorkoutWorstQuotation {
    /// Full original contracts/profiles/legal terms and original unpaid cash.
    pub selected: WorkoutQuotation,
    /// Declared common annualized dated-cash convention.
    pub convention: DatedYieldConvention,
    /// Unchanged observed clean/dirty original-face target.
    pub target: BondPriceTarget,
    /// Original inverse/domain/date/cash-work bounds actually enforced.
    pub settings: WorkoutSolveSettings,
    /// Maturity first, then original provision order and actual date order.
    pub quotes: Vec<WorkoutYieldSummary>,
    /// Minimum among issuer calls and maturity, or forced supplied notice path.
    /// Holder puts are reported in quotes and never lower this worst-call yield.
    pub selected_index: usize,
    /// True only when an already supplied timely notice forced one path.
    pub forced_by_notice: bool,
    /// Actual future contractual dates inspected, including notice exclusions.
    pub examined_dates: u32,
    /// Actual original pricer work across ALL quoted paths.
    pub price_evaluations: usize,
    /// Actual individual cash discount operations across every original inverse.
    pub cash_discount_evaluations: u64,
    /// Preflight conservative upper work reservation; no late relaxed retry.
    pub reserved_cash_evaluations: u64,
}
/// Enumerate every permitted future calendar date in continuous windows. A full
/// fixed-price call/put quote is not a model exercise prediction or Street quote.
/// Any resource, path, inverse or final residual failure returns no partial result.
pub fn quote_workout_worst(
    input: &WorkoutInputs<'_>,
    convention: DatedYieldConvention,
    target: BondPriceTarget,
    settings: WorkoutSolveSettings,
) -> WorkflowResult<WorkoutWorstQuotation> {
    purchase(input)?;
    let WorkoutInputs {
        contract,
        context: c,
        ..
    } = input;
    context(contract, c)?;
    settings.check_budgets()?;
    let (choices, examined, forced) = eligible_workout_paths(input, settings.max_dates)?;
    let original = contract.fixed_projection(c.settlement, c.on_payment)?;
    let reserved = settings.reserve_cash_evaluations(choices.len(), original.cashflows()?.len())?;
    let mut quotes = Vec::with_capacity(choices.len());
    let mut selected: Option<WorkoutQuotation> = None;
    let mut selected_index = 0;
    let mut selected_yield = f64::INFINITY;
    let mut evaluations = 0usize;
    let mut cash_evaluations = 0u64;
    for (i, choice) in choices.iter().enumerate() {
        let q = quote_workout_yield(input, choice, convention, target, settings.inverse)?;
        let WorkoutValue::Yield(inverse) = &q.quotation else {
            return Err(invalid("workout.quotation", "yield dispatch mismatch"));
        };
        evaluations = evaluations
            .checked_add(inverse.price_evaluations)
            .ok_or(CashflowError::BoundExceeded("workout evaluations"))?;
        charge_cash_evaluations(&mut cash_evaluations, inverse)?;
        quotes.push(WorkoutYieldSummary {
            selection: choice.clone(),
            exercise: q.exercise.clone(),
            decimal_yield: inverse.decimal_parameter,
            native_residual: inverse.native_residual,
            clean_per100: inverse.valuation.clean_per100,
            dirty_per100: inverse.valuation.dirty_per100,
            accrued_per100: inverse.valuation.accrued_per100,
            iterations: inverse.iterations,
            price_evaluations: inverse.price_evaluations,
        });
        if is_worst_candidate(forced, q.exercise.as_ref())
            && inverse.decimal_parameter < selected_yield
        {
            selected_yield = inverse.decimal_parameter;
            selected_index = i;
            selected = Some(q);
        }
    }
    if cash_evaluations > reserved {
        return Err(CashflowError::BoundExceeded("workout reserved cash evaluations").into());
    }
    Ok(WorkoutWorstQuotation {
        selected: selected.ok_or_else(|| {
            invalid(
                "workout.selection",
                "no complete eligible call or maturity quotation",
            )
        })?,
        convention,
        target,
        settings,
        quotes,
        selected_index,
        forced_by_notice: forced,
        examined_dates: examined,
        price_evaluations: evaluations,
        cash_discount_evaluations: cash_evaluations,
        reserved_cash_evaluations: reserved,
    })
}

/// One eligible path's price at the common yield.
#[derive(Debug, Clone, Serialize)]
pub struct WorkoutPriceSummary {
    /// Exact source provision/date or conditional maturity.
    pub selection: WorkoutSelection,
    /// Actual early exercise cash and legal dates.
    pub exercise: Option<WorkoutCashDetails>,
    /// Original-face clean price, after original purchase accrual/rebate.
    pub clean_per100: f64,
    /// Original-face dirty price.
    pub dirty_per100: f64,
    /// Original purchase accrued/rebate, in original-face units.
    pub accrued_per100: f64,
}
/// Every eligible path priced at one yield: the price to worst, which
/// [`quote_workout_worst`] inverts wherever it solves every path.
#[derive(Debug, Clone, Serialize)]
pub struct WorkoutPriceToWorst {
    /// Full original contracts/profiles/legal terms and the selected path's cash.
    pub selected: WorkoutQuotation,
    /// Declared common annualized dated-cash convention.
    pub convention: DatedYieldConvention,
    /// The common annualized decimal yield every path is priced at.
    pub decimal_yield: f64,
    /// Maturity first, then original provision order and actual date order.
    pub quotes: Vec<WorkoutPriceSummary>,
    /// Lowest price among issuer calls and maturity, or the forced supplied notice
    /// path. Holder puts are reported in quotes and never lower this price.
    pub selected_index: usize,
    /// True only when an already supplied timely notice forced one path.
    pub forced_by_notice: bool,
    /// Actual future contractual dates inspected, including notice exclusions.
    pub examined_dates: u32,
}
/// Price every eligible path at one dated yield and select the lowest issuer-call or
/// maturity price, the paths and order [`quote_workout_worst`] uses. Where that function
/// solves every path (each path's cash is one its inverse admits and its yield lies in the
/// inverse domain), each path's price falls as its yield rises, so the price selected here
/// quotes back through it at this yield, on the same path. Cash its inverse refuses, such
/// as signed coupons, is still priced here. Any path failure returns no partial result.
pub fn quote_workout_price_to_worst(
    input: &WorkoutInputs<'_>,
    convention: DatedYieldConvention,
    decimal_yield: f64,
    max_dates: u32,
) -> WorkflowResult<WorkoutPriceToWorst> {
    let (choices, examined, forced) = eligible_workout_paths(input, max_dates)?;
    let (calendar_id, calendar) = input.exercise_calendar;
    let mut quotes = Vec::with_capacity(choices.len());
    let mut selected = None;
    let mut selected_price = f64::INFINITY;
    // Each path is priced alone; only the selected one becomes a full quotation.
    for (i, choice) in choices.iter().enumerate() {
        let path = prepare(input.contract, input.context, choice, calendar_id, calendar)?;
        let value = path.cash.price_yield(decimal_yield, convention)?;
        quotes.push(WorkoutPriceSummary {
            selection: choice.clone(),
            exercise: path.exercise.clone(),
            clean_per100: value.clean_per100,
            dirty_per100: value.dirty_per100,
            accrued_per100: value.accrued_per100,
        });
        if is_worst_candidate(forced, path.exercise.as_ref()) && value.dirty_per100 < selected_price
        {
            selected_price = value.dirty_per100;
            selected = Some((i, path, value));
        }
    }
    let (selected_index, path, value) = selected.ok_or_else(|| {
        invalid(
            "workout.selection",
            "no complete eligible call or maturity quotation",
        )
    })?;
    Ok(WorkoutPriceToWorst {
        selected: output(
            input.contract,
            input.context,
            &choices[selected_index],
            path,
            WorkoutValue::Price(Box::new(value)),
        ),
        convention,
        decimal_yield,
        quotes,
        selected_index,
        forced_by_notice: forced,
        examined_dates: examined,
    })
}

/// Whether a path may set the worst: an issuer call or maturity, or any path a
/// supplied notice forces. A holder put is reported but never sets it.
pub(super) fn is_worst_candidate(
    forced_by_notice: bool,
    exercise: Option<&WorkoutCashDetails>,
) -> bool {
    forced_by_notice || exercise.is_none_or(|e| e.right == ExerciseRight::Call)
}

// Shared original all-date legal-path enumeration, without choosing a market
// meaning for the resulting measures. Purchase/context admission runs first.
pub(super) fn eligible_workout_paths(
    input: &WorkoutInputs<'_>,
    max_dates: u32,
) -> WorkflowResult<(Vec<WorkoutSelection>, u32, bool)> {
    purchase(input)?;
    let contract = input.contract;
    let c = input.context;
    context(contract, c)?;
    let (id, calendar) = input.exercise_calendar;
    if id != &contract.terms().calendars.exercise || max_dates == 0 || max_dates > MAX_WORKOUT_DATES
    {
        return Err(invalid(
            "workout.paths",
            "original exercise calendar and bounded positive date budget required",
        ));
    }
    let mut choices = Vec::new();
    let mut examined = 0u32;
    let mut visit = |i: usize, date: Date| -> WorkflowResult<()> {
        if date <= c.settlement || date >= contract.terms().schedule.end_date {
            return Ok(());
        }
        examined = examined
            .checked_add(1)
            .ok_or(CashflowError::BoundExceeded("workout dates"))?;
        if examined > max_dates {
            return Err(CashflowError::BoundExceeded("workout dates").into());
        }
        let t = &contract.terms().exercise[i];
        if t.protection_end.is_some_and(|end| date < end) {
            return Ok(());
        }
        let d = t.dates(date, calendar)?;
        if let WorkoutNotice::Unnotified { earliest_notice } = c.notice {
            if d.notice < earliest_notice {
                return Ok(());
            }
        }
        choices.push(WorkoutSelection::Exercise {
            provision: i as u32,
            date,
        });
        Ok(())
    };
    let forced = matches!(c.notice, WorkoutNotice::Notified { .. });
    if let WorkoutNotice::Notified {
        provision,
        exercise,
        ..
    } = c.notice
    {
        choices.push(WorkoutSelection::Exercise {
            provision,
            date: exercise,
        });
        examined = 1;
    } else {
        // Count actual candidate dates before any inverse; no coupon-date proxy.
        for (i, t) in contract.terms().exercise.iter().enumerate() {
            match &t.style {
                ExerciseStyle::European { date } => visit(i, *date)?,
                ExerciseStyle::Bermudan { dates } => {
                    for date in dates {
                        visit(i, *date)?;
                    }
                }
                ExerciseStyle::American { start, end } => {
                    let next = c
                        .settlement
                        .checked_add_days(1)
                        .map_err(|e| invalid("workout.date", e.to_string()))?;
                    let last = contract
                        .terms()
                        .schedule
                        .end_date
                        .checked_add_days(-1)
                        .map_err(|e| invalid("workout.date", e.to_string()))?;
                    let mut date = (*start).max(next);
                    let end = (*end).min(last);
                    while date <= end {
                        visit(i, date)?;
                        if date == end {
                            break;
                        }
                        date = date
                            .checked_add_days(1)
                            .map_err(|e| invalid("workout.date", e.to_string()))?;
                    }
                }
            }
        }
        choices.insert(0, WorkoutSelection::Maturity {});
    }
    Ok((choices, examined, forced))
}
