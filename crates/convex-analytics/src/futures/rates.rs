//! Actual overnight/term windows, publication-aware projection and frozen risk.

use super::*;
use convex_core::{
    contracts::{IndexId, SourceId, UtcTimestamp, Version},
    fixings::{
        FixingContext, FixingObservation, FixingRequirement, FixingSeries, FixingStatus,
        ProjectionReason, RateOrigin, UnpublishedFixingPolicy,
    },
};
use convex_curves::contracts::{CurveQueryValue, CurveRole};
use std::collections::BTreeMap;

/// Contract-specific fixing revision treatment; no inferred administrator default.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum FuturesFixingSelection {
    /// Latest eligible revision at the supplied information cutoff.
    LatestEligible,
    /// First publication, as specified for CME final SOFR settlement.
    /// Revision1 must be supplied; a correction cannot stand in for it.
    FirstPublished,
}

/// Immutable checked history. The full supplied history is validated before
/// selecting first revisions; no global fixing date or mutable index registry.
#[derive(Debug, Clone)]
pub struct FuturesFixings {
    series: FixingSeries,
    selection: FuturesFixingSelection,
}
impl FuturesFixings {
    /// Validate all revisions and construct the explicitly selected history.
    pub fn new(
        observations: Vec<FixingObservation>,
        selection: FuturesFixingSelection,
    ) -> FuturesResult<Self> {
        if observations.len() > convex_core::fixings::MAX_FIXING_OBSERVATIONS {
            return Err(CashflowError::BoundExceeded("futures fixing history").into());
        }
        let complete = FixingSeries::new(observations.clone())?;
        let series = if selection == FuturesFixingSelection::FirstPublished {
            let mut first = BTreeMap::<(IndexId, Date), FixingObservation>::new();
            for observation in observations {
                let key = (observation.index_id.clone(), observation.observation_date);
                if first
                    .get(&key)
                    .is_none_or(|old| observation.revision < old.revision)
                {
                    first.insert(key, observation);
                }
            }
            if first.values().any(|o| o.revision.get() != 1) {
                return Err(invalid(
                    "fixing_revision",
                    "first publication requires original revision1",
                ));
            }
            FixingSeries::new(first.into_values().collect())?
        } else {
            complete
        };
        Ok(Self { series, selection })
    }
    /// Actual immutable revision policy retained by every valuation.
    pub const fn selection(&self) -> FuturesFixingSelection {
        self.selection
    }
}

/// Complete resolved inputs; a fully fixed contract needs no projection curve
/// or convexity assumption. Forecasts require both explicit admission and source.
pub struct RateFuturesInputs<'a> {
    /// Actual dated exchange contract and exact observation/value window.
    pub contract: &'a FuturesContract,
    /// Exact fixing/value calendar and quality.
    pub calendar: FuturesCalendar<'a>,
    /// Explicit final-rate rounding and normal-futures clearing rules.
    pub clearing: &'a FuturesClearingRules,
    /// Original or latest fixing revisions, as explicitly selected.
    pub fixings: &'a FuturesFixings,
    /// Actual history-manifest source/quality, including synthetic example history.
    pub fixing_stamp: &'a ReferenceStamp,
    /// Exact index/currency projection dependency; never substituted from discount.
    pub projection: Option<FuturesCurve<'a>>,
    /// Mandatory matching source stamp for Supplied convexity when projecting.
    pub convexity_model: Option<&'a ReferenceStamp>,
    /// Economic instant and information cutoff.
    pub context: EligibilityContext,
    /// Explicit treatment before expected publication; due missing history fails.
    pub unpublished: UnpublishedFixingPolicy,
    /// Whether preliminary published rates are inadmissible.
    pub final_only: bool,
}

/// Retained publication or explicit forecast meaning, without lossy rate JSON.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum FuturesRateOrigin {
    /// Exact administrator/source revision actually consumed.
    Published {
        /// Original immutable revision.
        revision: Version,
        /// Actual producing source.
        source: SourceId,
        /// Administrator publication instant.
        published_at: UtcTimestamp,
        /// Receipt/information availability instant.
        known_at: UtcTimestamp,
    },
    /// An earlier date's rate, carried for one not yet held.
    Carried {
        /// The date the rate was published for.
        from: Date,
        /// Actual producing source.
        source: SourceId,
        /// Instant the rate stands in from.
        known_at: UtcTimestamp,
    },
    /// Observation after economic date.
    FutureProjection {},
    /// Past/today observation not yet due, under explicit forecast policy.
    AwaitingPublication {},
    /// Today's observation, due and not held, under explicit forecast policy.
    NotHeld {},
}
impl FuturesRateOrigin {
    /// The source of a known rate, none for one read from a curve.
    pub fn source(&self) -> Option<&SourceId> {
        match self {
            Self::Published { source, .. } | Self::Carried { source, .. } => Some(source),
            Self::FutureProjection {} | Self::AwaitingPublication {} | Self::NotHeld {} => None,
        }
    }

    /// Whether the rate was read from a curve.
    pub fn is_projected(&self) -> bool {
        self.source().is_none()
    }
}
impl From<RateOrigin> for FuturesRateOrigin {
    fn from(origin: RateOrigin) -> Self {
        match origin {
            RateOrigin::Published(o) => match o.status {
                FixingStatus::Carried { from } => Self::Carried {
                    from,
                    source: o.source_id,
                    known_at: o.known_at,
                },
                FixingStatus::Preliminary | FixingStatus::Final => Self::Published {
                    revision: o.revision,
                    source: o.source_id,
                    published_at: o.published_at,
                    known_at: o.known_at,
                },
            },
            RateOrigin::Projected(ProjectionReason::FutureObservation) => Self::FutureProjection {},
            RateOrigin::Projected(ProjectionReason::AwaitingPublication) => {
                Self::AwaitingPublication {}
            }
            RateOrigin::Projected(ProjectionReason::NotHeld) => Self::NotHeld {},
        }
    }
}

/// One actual weighted rate. Holiday tails and clipped month starts stay exact.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct FuturesRateObservation {
    /// Exact observation and expected publication time.
    pub requirement: FixingRequirement,
    /// Actual full rate quotation interval start.
    pub rate_start: Date,
    /// Actual full rate quotation interval end, including weekends/holidays.
    pub rate_end: Date,
    /// Actual included accrual weight start, which may be inside a holiday.
    pub weight_start: Date,
    /// Exclusive actual included accrual weight end.
    pub weight_end: Date,
    /// Actual ACT/360 or ACT/365F weight.
    pub year_fraction: ExactDecimal,
    /// Annualized decimal rate, unchanged for known observations under risk.
    pub decimal_rate: ExactDecimal,
    /// Exact publication revision or permitted projection reason.
    pub origin: FuturesRateOrigin,
}

/// Complete indicative rate quote; model price and possible final settlement
/// are distinct, and no discounted FRA PV is substituted for a futures mark.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct RateFuturesValuation {
    /// Exact actual contract revision.
    pub contract: InstrumentPin,
    /// Arithmetic/compound window annualized equivalent before adjustment.
    pub curve_equivalent_decimal_rate: ExactDecimal,
    /// Futures rate after the declared futures-to-forward adjustment is inverted.
    pub quoted_decimal_rate: ExactDecimal,
    /// Unrounded model index points; order ticks and final precision are separate.
    pub model_price_points: ExactDecimal,
    /// Final-rate-rounded price when all observations are published, otherwise None.
    /// This expected exchange result is not an actual posted settlement.
    pub expected_final_price_points: Option<ExactDecimal>,
    /// Published and carried calendar-day weights (all-or-none for a term fixing).
    pub known_days: i64,
    /// Remaining projected weights, distinct from elapsed calendar days.
    pub projected_days: i64,
    /// Contractual annualization period.
    pub period_year_fraction: ExactDecimal,
    /// Product of known compound factors; 1 for arithmetic/term aggregation.
    pub known_factor: ExactDecimal,
    /// Known arithmetic interest sum; 0 for the compounded aggregation.
    pub known_interest: ExactDecimal,
    /// Actual quote-level additive futures-to-forward adjustment applied; frozen
    /// under risk and zero once fully fixed. No automatic time proration is inferred.
    pub applied_forward_adjustment: ExactDecimal,
    /// Original explicit policy, including NotAdmitted for a fully fixed payoff.
    pub convexity: FuturesConvexityPolicy,
    /// Actual administrator revision-selection policy.
    pub fixing_selection: FuturesFixingSelection,
    /// Exact rates, windows and original known/forecast origins.
    pub observations: Vec<FuturesRateObservation>,
    /// Actually consumed forward queries, retaining curve versions/conventions.
    pub projection_queries: Vec<CurveQueryValue>,
    /// Exact source data admission; result is always indicative.
    pub inputs: FuturesInputReport,
}

fn accrual(contract: &FuturesContract) -> FuturesResult<(&RateAccrual, &FuturesConvexityPolicy)> {
    let FuturesSettlement::Rate {
        accrual, convexity, ..
    } = &contract.settlement
    else {
        return Err(invalid(
            "rate_future",
            "bond futures cannot use rate observation analytics",
        ));
    };
    Ok((accrual, convexity))
}
/// Discover every actual contracted requirement before supplying a forecast.
pub fn rate_futures_requirements<P>(
    inputs: &RateFuturesInputs<'_>,
    publication: P,
) -> FuturesResult<Vec<FixingRequirement>>
where
    P: FnMut(&IndexId, Date) -> Result<UtcTimestamp, CashflowError>,
{
    let mut report = contract_report(inputs.contract, None, inputs.context)?;
    let (accrual, _) = accrual(inputs.contract)?;
    inputs.calendar.check(accrual.calendar(), &mut report)?;
    Ok(AccrualWindow::new(accrual, inputs.calendar.calendar)?.requirements(publication)?)
}

/// Price the exact known/unfixed window, applying the explicit quote adjustment
/// only while forecasts remain. Missing due history fails before curve access.
pub fn price_rate_future<P>(
    inputs: &RateFuturesInputs<'_>,
    publication: P,
) -> FuturesResult<RateFuturesValuation>
where
    P: FnMut(&IndexId, Date) -> Result<UtcTimestamp, CashflowError>,
{
    price_rate_future_bumped(inputs, publication, Decimal::ZERO)
}

fn price_rate_future_bumped<P>(
    inputs: &RateFuturesInputs<'_>,
    publication: P,
    bump: Decimal,
) -> FuturesResult<RateFuturesValuation>
where
    P: FnMut(&IndexId, Date) -> Result<UtcTimestamp, CashflowError>,
{
    let mut report = contract_report(inputs.contract, None, inputs.context)?;
    inputs.clearing.check(inputs.contract, &mut report)?;
    if inputs.clearing.fixing_selection != Some(inputs.fixings.selection) {
        return Err(invalid(
            "fixing_selection",
            "history must use the exact declared clearing revision rule",
        ));
    }
    report.add(inputs.fixing_stamp)?;
    let (terms, convexity) = accrual(inputs.contract)?;
    inputs.calendar.check(terms.calendar(), &mut report)?;
    let window = AccrualWindow::new(terms, inputs.calendar.calendar)?;
    let fixings = inputs.fixings.series.resolve(
        &window.requirements(publication)?,
        FixingContext {
            valuation_date: date(inputs.context),
            known_at: inputs.context.known_at,
            unpublished: inputs.unpublished,
            final_only: inputs.final_only,
        },
    )?;
    let mut queries = Vec::new();
    let observations = window.observations(&fixings, |start, end| {
        let projection = inputs
            .projection
            .ok_or_else(|| invalid("projection", "missing exact index projection source"))?;
        projection.check(&mut report)?;
        let recipe = projection.curve.recipe();
        if recipe.currency != inputs.contract.currency
            || !matches!(&recipe.role, CurveRole::Projection { index_id } if index_id == window.index().as_str())
        {
            return Err(invalid(
                "projection",
                "actual currency/index projection role required",
            ));
        }
        let (forward, query) = window.forward(projection.curve, start, end)?;
        let forecast = arithmetic(forward.checked_add(bump), "projection_bump")?;
        check_rate(forecast, "projection_rate")?;
        queries.push(query);
        Ok(forecast)
    })?;
    if observations
        .iter()
        .filter_map(|o| o.origin.source())
        .any(|source| *source != inputs.fixing_stamp.source)
    {
        return Err(invalid(
            "fixing_source",
            "published rate source differs from the supplied history manifest",
        ));
    }
    let totals = window.totals(&observations)?;
    let adjustment = if totals.days.projected == 0 {
        Decimal::ZERO
    } else {
        match convexity {
            FuturesConvexityPolicy::NotAdmitted => {
                return Err(invalid(
                    "convexity",
                    "forecast rate future requires an explicit adjustment policy",
                ))
            }
            FuturesConvexityPolicy::ZeroAssumption { .. } => Decimal::ZERO,
            FuturesConvexityPolicy::Supplied {
                decimal_rate,
                model,
                ..
            } => {
                let stamp = inputs.convexity_model.ok_or_else(|| {
                    invalid("convexity", "missing actual adjustment model source")
                })?;
                if stamp.id != model.id || stamp.version != model.version {
                    return Err(invalid(
                        "convexity",
                        "exact adjustment model version required",
                    ));
                }
                report.add(stamp)?;
                decimal_rate.decimal()
            }
        }
    };
    let quoted = arithmetic(totals.rate.checked_sub(adjustment), "futures_rate")?;
    check_rate(quoted, "futures_rate")?;
    let price = price_of_rate(quoted)?;
    // A carried rate is not the one the exchange settles on.
    let final_price = if totals.days.projected == 0 && totals.days.carried == 0 {
        Some(ExactDecimal::new(inputs.clearing.final_price(quoted)?))
    } else {
        None
    };
    report.finish();
    Ok(RateFuturesValuation {
        contract: InstrumentPin {
            id: inputs.contract.instrument_id.clone(),
            version: inputs.contract.stamp.version,
        },
        curve_equivalent_decimal_rate: ExactDecimal::new(totals.rate),
        quoted_decimal_rate: ExactDecimal::new(quoted),
        model_price_points: ExactDecimal::new(price),
        expected_final_price_points: final_price,
        known_days: totals.days.known(),
        projected_days: totals.days.projected,
        period_year_fraction: ExactDecimal::new(window.year_fraction),
        known_factor: ExactDecimal::new(totals.known_factor),
        known_interest: ExactDecimal::new(totals.known_interest),
        applied_forward_adjustment: ExactDecimal::new(adjustment),
        convexity: convexity.clone(),
        fixing_selection: inputs.fixings.selection,
        observations,
        projection_queries: queries,
        inputs: report,
    })
}

/// Signed expected mark change for +1bp in every remaining simple forward,
/// with known rates and quote-level convexity held fixed. This is a raw
/// projection diagnostic, not recalibrated market-quote PV01 or discount risk.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct RateFuturesRisk {
    /// Base original price/fixings/versions.
    pub base: RateFuturesValuation,
    /// Signed position in integer contracts.
    pub contracts: i64,
    /// Actual central simple-forward bump in decimal annualized rate.
    pub bump_decimal_rate: ExactDecimal,
    /// Signed currency change normalized to a +1bp simple-forward move.
    pub currency_per_forward_bp: Money,
    /// Repriced unrounded index points for +bump.
    pub up_price_points: ExactDecimal,
    /// Repriced unrounded index points for -bump.
    pub down_price_points: ExactDecimal,
    /// `remaining_simple_forwards_frozen_fixings_and_convexity`.
    pub basis: String,
}
/// Actual bump/reprice on the shared valuation, including all unfixed holiday
/// weights. Fully fixed contracts have zero remaining projection exposure.
pub fn rate_futures_risk<P>(
    inputs: &RateFuturesInputs<'_>,
    publication: P,
    contracts: i64,
    bump_decimal_rate: ExactDecimal,
) -> FuturesResult<RateFuturesRisk>
where
    P: FnMut(&IndexId, Date) -> Result<UtcTimestamp, CashflowError> + Clone,
{
    let n = count(contracts, true)?;
    let bump = bump_decimal_rate.decimal();
    if bump < Decimal::new(1, 8) || bump > Decimal::new(5, 2) {
        return Err(invalid("risk_bump", "decimal bump must be in[1e-8,0.05]"));
    }
    let base = price_rate_future(inputs, publication.clone())?;
    let up = price_rate_future_bumped(inputs, publication.clone(), bump)?;
    let down = price_rate_future_bumped(inputs, publication, -bump)?;
    if up.observations.len() != base.observations.len()
        || down.observations.len() != base.observations.len()
        || up
            .observations
            .iter()
            .chain(&down.observations)
            .zip(base.observations.iter().cycle())
            .any(|(u, b)| {
                u.requirement != b.requirement
                    || u.origin != b.origin
                    || (!b.origin.is_projected() && u != b)
            })
    {
        return Err(invalid(
            "risk_history",
            "publication callback changed frozen history across risk scenarios",
        ));
    }
    let value = arithmetic(
        up.model_price_points
            .decimal()
            .checked_sub(down.model_price_points.decimal())
            .and_then(|v| v.checked_mul(inputs.contract.currency_per_price_point.decimal()))
            .and_then(|v| v.checked_mul(n))
            .and_then(|v| v.checked_mul(Decimal::new(1, 4)))
            .and_then(|v| v.checked_div(Decimal::from(2) * bump)),
        "forward_risk",
    )?;
    Ok(RateFuturesRisk {
        base,
        contracts,
        bump_decimal_rate,
        currency_per_forward_bp: money(value, inputs.contract.currency),
        up_price_points: up.model_price_points,
        down_price_points: down.model_price_points,
        basis: "remaining_simple_forwards_frozen_fixings_and_convexity".into(),
    })
}

/// Invert a full quoted price into the equivalent SIMPLE accumulation rate over
/// only the unfixed weights. For compounding this is the residual product rate,
/// not an assumed constant daily forward. The result is absent if already fixed.
pub fn remaining_rate_from_price(
    contract: &FuturesContract,
    valuation: &RateFuturesValuation,
    price_points: ExactDecimal,
) -> FuturesResult<Option<ExactDecimal>> {
    contract.validate()?;
    if valuation.contract.id != contract.instrument_id
        || valuation.contract.version != contract.stamp.version
    {
        return Err(invalid(
            "remaining_rate",
            "exact original contract valuation required",
        ));
    }
    let (terms, _) = accrual(contract)?;
    validate_snapshot(contract, valuation)?;
    let target = arithmetic(
        contract
            .rate_from_price(price_points)?
            .decimal()
            .checked_add(valuation.applied_forward_adjustment.decimal()),
        "remaining_rate",
    )?;
    if valuation.projected_days == 0 {
        if (target - valuation.curve_equivalent_decimal_rate.decimal()).abs() > Decimal::new(1, 12)
        {
            return Err(invalid(
                "remaining_rate",
                "fully fixed payoff cannot fit a different unrounded quote",
            ));
        }
        return Ok(None);
    }
    let remaining = valuation
        .observations
        .iter()
        .filter(|o| o.origin.is_projected())
        .try_fold(Decimal::ZERO, |v, o| {
            arithmetic(
                v.checked_add(o.year_fraction.decimal()),
                "remaining_fraction",
            )
        })?;
    positive(remaining, "remaining_fraction")?;
    let interest = arithmetic(
        target.checked_mul(valuation.period_year_fraction.decimal()),
        "implied_interest",
    )?;
    let residual = if matches!(
        terms,
        RateAccrual::Overnight {
            averaging: RateAveraging::Compounded,
            ..
        }
    ) {
        let total = arithmetic(Decimal::ONE.checked_add(interest), "implied_factor")?;
        positive(total, "implied_factor")?;
        arithmetic(
            total
                .checked_div(valuation.known_factor.decimal())
                .and_then(|v| v.checked_sub(Decimal::ONE)),
            "remaining_factor",
        )?
    } else {
        arithmetic(
            interest.checked_sub(valuation.known_interest.decimal()),
            "remaining_interest",
        )?
    };
    Ok(Some(ExactDecimal::new(arithmetic(
        residual.checked_div(remaining),
        "remaining_rate",
    )?)))
}

// Results are serializable diagnostics, so an inverse must check its economic
// aggregates again rather than trust arbitrary deserialized cached fields.
fn validate_snapshot(contract: &FuturesContract, v: &RateFuturesValuation) -> FuturesResult<()> {
    let (terms, policy) = accrual(contract)?;
    let (day_count, averaging) = match terms {
        RateAccrual::Overnight {
            day_count,
            averaging,
            ..
        } => (day_count.to_day_count(), *averaging),
        RateAccrual::Term { day_count, .. } => {
            (day_count.to_day_count(), RateAveraging::Arithmetic)
        }
    };
    let (start, end) = terms.window();
    let (start, end) = (start.date(), end.date());
    if v.observations.is_empty()
        || v.observations.len() > convex_core::cashflows::MAX_SCHEDULE_PERIODS
        || &v.convexity != policy
    {
        return Err(invalid(
            "remaining_rate",
            "bounded original observations and convexity policy required",
        ));
    }
    let mut cursor = start;
    for o in &v.observations {
        if o.weight_start != cursor
            || o.weight_end <= cursor
            || o.weight_end > end
            || o.requirement.index_id != *terms.index()
            || o.rate_start > o.weight_start
            || o.rate_end < o.weight_end
            || o.year_fraction.decimal() != day_count.year_fraction(o.weight_start, o.weight_end)
        {
            return Err(invalid(
                "remaining_rate",
                "original contiguous weighted intervals required",
            ));
        }
        match terms {
            RateAccrual::Term { fixing, .. }
                if v.observations.len() != 1
                    || o.requirement.observation_date != fixing.date()
                    || o.rate_start != start
                    || o.rate_end != end =>
            {
                return Err(invalid(
                    "remaining_rate",
                    "original term fixing/value interval required",
                ))
            }
            RateAccrual::Overnight { .. } if o.rate_start != o.requirement.observation_date => {
                return Err(invalid(
                    "remaining_rate",
                    "original overnight quotation interval required",
                ))
            }
            _ => (),
        }
        cursor = o.weight_end;
        check_rate(o.decimal_rate.decimal(), "remaining_rate")?;
        let observed = o.requirement.observation_date;
        let eligible = match &o.origin {
            FuturesRateOrigin::Published {
                revision,
                published_at,
                known_at,
                ..
            } => {
                known_at >= published_at
                    && *known_at <= v.inputs.context.known_at
                    && (v.fixing_selection != FuturesFixingSelection::FirstPublished
                        || revision.get() == 1)
            }
            FuturesRateOrigin::Carried { from, known_at, .. } => {
                *from < observed && *known_at <= v.inputs.context.known_at
            }
            _ => true,
        };
        if !eligible || (!o.origin.is_projected() && observed > date(v.inputs.context)) {
            return Err(invalid("remaining_rate", "ineligible original publication"));
        }
    }
    let year_fraction = day_count.year_fraction(start, end);
    let totals = AccrualTotals::of(&v.observations, averaging, year_fraction)?;
    let adjustment = if totals.days.projected == 0 {
        Decimal::ZERO
    } else {
        match policy {
            FuturesConvexityPolicy::Supplied { decimal_rate, .. } => decimal_rate.decimal(),
            FuturesConvexityPolicy::ZeroAssumption { .. } => Decimal::ZERO,
            FuturesConvexityPolicy::NotAdmitted => {
                return Err(invalid("remaining_rate", "forecast not admitted"))
            }
        }
    };
    let quoted = arithmetic(totals.rate.checked_sub(adjustment), "remaining_rate")?;
    let price = price_of_rate(quoted)?;
    if cursor != end
        || totals.days.known() != v.known_days
        || totals.days.projected != v.projected_days
        || year_fraction != v.period_year_fraction.decimal()
        || totals.known_factor != v.known_factor.decimal()
        || totals.known_interest != v.known_interest.decimal()
        || totals.rate != v.curve_equivalent_decimal_rate.decimal()
        || quoted != v.quoted_decimal_rate.decimal()
        || price != v.model_price_points.decimal()
        || adjustment != v.applied_forward_adjustment.decimal()
    {
        return Err(invalid(
            "remaining_rate",
            "inconsistent cached valuation aggregates",
        ));
    }
    Ok(())
}
