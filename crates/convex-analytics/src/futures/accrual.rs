//! A rate contract's accrual window: the rates it reads, their weights and what they come to.

use super::*;
use convex_core::{
    calendars::Calendar,
    cashflows::{OvernightConvention, OvernightSchedule},
    contracts::{IndexId, UtcTimestamp},
    daycounts::DayCountConvention,
    fixings::{FixingRequirement, FixingResolution},
    types::Compounding,
};
use convex_curves::contracts::{CurvePoint, CurveQuery, CurveQueryValue};

/// One rate of a window, with the interval it is quoted for and the days it counts.
struct WindowRate {
    observation_date: Date,
    rate_start: Date,
    rate_end: Date,
    weight_start: Date,
    weight_end: Date,
    year_fraction: Decimal,
}

/// A rate contract's accrual window on a calendar.
pub(crate) struct AccrualWindow {
    index: IndexId,
    day_count: DayCountConvention,
    averaging: RateAveraging,
    /// The window's length on the contract's day count.
    pub year_fraction: Decimal,
    /// In date order.
    rates: Vec<WindowRate>,
}

/// The last rate a rate contract's window reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LastRate {
    /// The date it is observed.
    pub observation_date: Date,
    /// The date it runs to: the window's end, or the business day after one that is on a
    /// holiday or at a weekend.
    pub end: Date,
}

impl LastRate {
    /// The last rate of `accrual`'s window on `calendar`.
    pub fn of(accrual: &RateAccrual, calendar: &dyn Calendar) -> FuturesResult<Self> {
        let window = AccrualWindow::new(accrual, calendar)?;
        let last = window
            .rates
            .last()
            .ok_or_else(|| invalid("rate_window", "a window reads a rate"))?;
        Ok(Self {
            observation_date: last.observation_date,
            end: last.rate_end,
        })
    }
}

/// Calendar days of a window by where their rates come from.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct AccrualDays {
    /// Days on a published rate.
    pub published: i64,
    /// Days on an earlier date's rate, carried for one not yet held.
    pub carried: i64,
    /// Days on a rate read from the projection curve.
    pub projected: i64,
}

impl AccrualDays {
    /// Days whose rate no curve moves.
    pub fn known(&self) -> i64 {
        self.published + self.carried
    }
}

/// What a window's rates come to.
pub(crate) struct AccrualTotals {
    /// The compounded or averaged rate, annualized over the window.
    pub rate: Decimal,
    /// Product of the known compound factors, one for an average.
    pub known_factor: Decimal,
    /// Sum of the known rates' interest, zero for compounding.
    pub known_interest: Decimal,
    pub days: AccrualDays,
}

impl AccrualTotals {
    /// The totals of a whole window's `observations`, in date order.
    pub(super) fn of(
        observations: &[FuturesRateObservation],
        averaging: RateAveraging,
        year_fraction: Decimal,
    ) -> FuturesResult<Self> {
        let mut days = AccrualDays::default();
        let (mut factor, mut known_factor) = (Decimal::ONE, Decimal::ONE);
        let (mut interest, mut known_interest) = (Decimal::ZERO, Decimal::ZERO);
        for observation in observations {
            let rate_interest = arithmetic(
                observation
                    .decimal_rate
                    .decimal()
                    .checked_mul(observation.year_fraction.decimal()),
                "weighted_rate",
            )?;
            let term = arithmetic(Decimal::ONE.checked_add(rate_interest), "compound_factor")?;
            positive(term, "compound_factor")?;
            *match observation.origin {
                FuturesRateOrigin::Published { .. } => &mut days.published,
                FuturesRateOrigin::Carried { .. } => &mut days.carried,
                _ => &mut days.projected,
            } += observation
                .weight_start
                .days_between(&observation.weight_end);
            let is_known = !observation.origin.is_projected();
            match averaging {
                RateAveraging::Compounded => {
                    factor = arithmetic(factor.checked_mul(term), "compound_product")?;
                    if is_known {
                        known_factor = arithmetic(known_factor.checked_mul(term), "known_factor")?;
                    }
                }
                RateAveraging::Arithmetic => {
                    interest = arithmetic(interest.checked_add(rate_interest), "average")?;
                    if is_known {
                        known_interest = arithmetic(
                            known_interest.checked_add(rate_interest),
                            "known_interest",
                        )?;
                    }
                }
            }
        }
        let accrued = match averaging {
            RateAveraging::Compounded => factor - Decimal::ONE,
            RateAveraging::Arithmetic => interest,
        };
        Ok(Self {
            rate: arithmetic(accrued.checked_div(year_fraction), "annualized_rate")?,
            known_factor,
            known_interest,
            days,
        })
    }
}

impl AccrualWindow {
    pub(crate) fn new(accrual: &RateAccrual, calendar: &dyn Calendar) -> FuturesResult<Self> {
        let (start, end) = accrual.window();
        let (start, end) = (start.date(), end.date());
        let (day_count, averaging, rates) = match accrual {
            RateAccrual::Overnight {
                averaging,
                day_count,
                ..
            } => {
                let schedule = OvernightSchedule::generate(
                    start,
                    end,
                    *day_count,
                    calendar,
                    OvernightConvention {
                        lookback_business_days: 0,
                        observation_shift: false,
                        lockout_business_days: 0,
                    },
                )?;
                let rates = schedule
                    .observations()
                    .iter()
                    .map(|o| WindowRate {
                        observation_date: o.observation_date,
                        rate_start: o.observation_date,
                        rate_end: o.rate_end,
                        weight_start: o.weight_start,
                        weight_end: o.weight_end,
                        year_fraction: day_count
                            .to_day_count()
                            .year_fraction(o.weight_start, o.weight_end),
                    })
                    .collect();
                (*day_count, *averaging, rates)
            }
            RateAccrual::Term {
                fixing, day_count, ..
            } => {
                for date in [fixing.date(), start, end] {
                    if !calendar
                        .try_is_business_day(date)
                        .map_err(CashflowError::from)?
                    {
                        return Err(invalid(
                            "term_dates",
                            "actual fixing/value business dates required",
                        ));
                    }
                }
                let rate = WindowRate {
                    observation_date: fixing.date(),
                    rate_start: start,
                    rate_end: end,
                    weight_start: start,
                    weight_end: end,
                    year_fraction: day_count.to_day_count().year_fraction(start, end),
                };
                (*day_count, RateAveraging::Arithmetic, vec![rate])
            }
        };
        Ok(Self {
            index: accrual.index().clone(),
            day_count,
            averaging,
            year_fraction: day_count.to_day_count().year_fraction(start, end),
            rates,
        })
    }

    pub(crate) fn index(&self) -> &IndexId {
        &self.index
    }

    /// Every rate the window reads, with its publication time.
    pub(crate) fn requirements<P>(
        &self,
        mut publication: P,
    ) -> Result<Vec<FixingRequirement>, CashflowError>
    where
        P: FnMut(&IndexId, Date) -> Result<UtcTimestamp, CashflowError>,
    {
        self.rates
            .iter()
            .map(|r| {
                Ok(FixingRequirement {
                    index_id: self.index.clone(),
                    observation_date: r.observation_date,
                    expected_publication: publication(&self.index, r.observation_date)?,
                })
            })
            .collect()
    }

    /// Each rate of the window: the one `fixings`, the resolution of its requirements, holds, or
    /// `projected` of the interval it is quoted for.
    pub(crate) fn observations<P>(
        &self,
        fixings: &FixingResolution,
        mut projected: P,
    ) -> FuturesResult<Vec<FuturesRateObservation>>
    where
        P: FnMut(Date, Date) -> FuturesResult<Decimal>,
    {
        let rates = fixings.project(|requirement| {
            self.rates
                .binary_search_by_key(&requirement.observation_date, |r| r.observation_date)
                .map_err(|_| invalid("projection", "missing exact quotation interval"))
                .and_then(|i| projected(self.rates[i].rate_start, self.rates[i].rate_end))
                .map_err(|e| CashflowError::InvalidTerms {
                    field: "futures_projection",
                    reason: e.to_string(),
                })
        })?;
        if rates.len() != self.rates.len() {
            return Err(invalid("rate", "one rate per observation required"));
        }
        self.rates
            .iter()
            .zip(rates)
            .map(|(quoted, fixing)| {
                let origin = FuturesRateOrigin::from(fixing.origin);
                if !origin.is_projected() {
                    check_rate(fixing.rate, "fixing_rate")?;
                }
                Ok(FuturesRateObservation {
                    requirement: fixing.requirement,
                    rate_start: quoted.rate_start,
                    rate_end: quoted.rate_end,
                    weight_start: quoted.weight_start,
                    weight_end: quoted.weight_end,
                    year_fraction: ExactDecimal::new(quoted.year_fraction),
                    decimal_rate: ExactDecimal::new(fixing.rate),
                    origin,
                })
            })
            .collect()
    }

    /// What the window's `observations` come to.
    pub(crate) fn totals(
        &self,
        observations: &[FuturesRateObservation],
    ) -> FuturesResult<AccrualTotals> {
        AccrualTotals::of(observations, self.averaging, self.year_fraction)
    }

    /// `curve`'s simple forward over a rate's quotation interval, on the window's day count.
    pub(crate) fn forward(
        &self,
        curve: &BuiltCurve,
        start: Date,
        end: Date,
    ) -> FuturesResult<(Decimal, CurveQueryValue)> {
        let query = curve.query(&CurveQuery::ForwardRate {
            start: CurvePoint::Date(start),
            end: CurvePoint::Date(end),
            compounding: Compounding::Simple,
            day_count: self.day_count,
        })?;
        Ok((decimal(query.value)?, query))
    }
}

/// The price a futures rate is quoted at: 100 less the rate in percent.
pub(crate) fn price_of_rate(futures_rate: Decimal) -> FuturesResult<Decimal> {
    arithmetic(
        futures_rate
            .checked_mul(Decimal::from(100))
            .and_then(|r| Decimal::from(100).checked_sub(r)),
        "rate_price",
    )
}
