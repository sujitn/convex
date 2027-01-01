//! Immutable supplied fixing history with publication, receipt and revision cutoffs.

#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use crate::{
    calendars::{
        checked::{add_business_days, MAX_BUSINESS_DAY_OFFSET},
        Calendar,
    },
    cashflows::{validate_date, CashflowError},
    contracts::{IndexId, SourceId, UtcTimestamp, Version},
    Date,
};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Maximum supplied fixing revisions, across all indices and dates.
pub const MAX_FIXING_OBSERVATIONS: usize = 65_536;
/// Maximum fixing requirements in one resolution request.
pub const MAX_FIXING_REQUIREMENTS: usize = 4096;

/// Administrator status supplied by the caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub enum FixingStatus {
    /// Available for policies allowing provisional values.
    Preliminary,
    /// Final published value, including final corrections.
    Final,
    /// No rate of this date is held: the rate of `from`, an earlier date, stands in for it.
    Carried {
        /// The date the rate was published for.
        from: Date,
    },
}

/// One supplied revision. Rates are annualized decimals, never percent quotes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct FixingObservation {
    /// Provider-neutral index identity.
    pub index_id: IndexId,
    /// Value/observation date, distinct from publication date.
    pub observation_date: Date,
    /// Annualized decimal rate; negative rates are valid within ±10.
    #[serde(with = "crate::contracts::decimal_serde")]
    #[cfg_attr(
        feature = "schemars",
        schemars(schema_with = "crate::contracts::decimal_serde::schema")
    )]
    pub rate: Decimal,
    /// Actual administrator publication instant, or the instant a carried rate stands in from.
    pub published_at: UtcTimestamp,
    /// Instant the information became available to this information set.
    pub known_at: UtcTimestamp,
    /// Positive revision, strictly increasing per index/date. A carried rate keeps the one it was
    /// published at.
    pub revision: Version,
    /// Preliminary or final administrator status, or the earlier date the rate is carried from.
    pub status: FixingStatus,
    /// Selected source; resolving competing sources is an application decision.
    pub source_id: SourceId,
}

impl FixingObservation {
    /// The date the rate was published for: an earlier one where it is carried.
    pub fn published_for(&self) -> Date {
        match self.status {
            FixingStatus::Carried { from } => from,
            FixingStatus::Preliminary | FixingStatus::Final => self.observation_date,
        }
    }

    /// Whether an earlier date's rate stands in for this one's.
    pub fn is_carried(&self) -> bool {
        matches!(self.status, FixingStatus::Carried { .. })
    }
}

/// A required observation and its contractual expected publication instant.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct FixingRequirement {
    /// Exact required index.
    pub index_id: IndexId,
    /// Observation date, not publication date.
    pub observation_date: Date,
    /// Supplied publication calendar/time expectation. No timezone is inferred.
    pub expected_publication: UtcTimestamp,
}

/// An index administrator's publication rule: each observation is published a fixed
/// number of business days after its date, on the index's calendar, at a fixed time of
/// day in UTC.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PublicationRule {
    lag_business_days: u32,
    utc_seconds: u32,
}

impl PublicationRule {
    /// A rule publishing `lag_business_days` business days after the observation date, at
    /// `utc_seconds` after midnight UTC.
    ///
    /// # Errors
    /// A lag beyond the checked business-day offset, or a time of day past 23:59:59.
    pub fn new(lag_business_days: u32, utc_seconds: u32) -> Result<Self, CashflowError> {
        if lag_business_days > MAX_BUSINESS_DAY_OFFSET.unsigned_abs() {
            return Err(CashflowError::terms(
                "publication rule",
                "lag exceeds 366 business days",
            ));
        }
        if utc_seconds >= 86_400 {
            return Err(CashflowError::terms(
                "publication rule",
                "time of day past 23:59:59",
            ));
        }
        Ok(Self {
            lag_business_days,
            utc_seconds,
        })
    }

    /// Business days from an observation to its publication.
    pub fn lag_business_days(&self) -> u32 {
        self.lag_business_days
    }

    /// Seconds after midnight UTC at which an observation is published.
    pub fn utc_seconds(&self) -> u32 {
        self.utc_seconds
    }

    /// The expected publication of the observation on `observation_date`, counting
    /// business days on the index's `calendar`.
    ///
    /// # Errors
    /// A calendar that cannot count the lag, or a publication outside the timestamp range.
    pub fn expected_publication<C: Calendar + ?Sized>(
        &self,
        calendar: &C,
        observation_date: Date,
    ) -> Result<UtcTimestamp, CashflowError> {
        let out_of_range =
            || CashflowError::terms("publication", "publication outside the timestamp range");
        // The lag is at most the checked offset, so it fits an `i32`.
        let day = add_business_days(observation_date, self.lag_business_days as i32, calendar)?;
        let time = chrono::NaiveTime::from_num_seconds_from_midnight_opt(self.utc_seconds, 0)
            .ok_or_else(out_of_range)?;
        UtcTimestamp::from_datetime(day.as_naive_date().and_time(time).and_utc())
            .map_err(|_| out_of_range())
    }
}

/// Explicit treatment of an observation by the valuation date whose rate is not held.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub enum UnpublishedFixingPolicy {
    /// Forecast one not yet due for publication, retaining an AwaitingPublication origin
    /// distinct from future dates. One that is due and not held is missing.
    Forecast,
    /// [`Self::Forecast`], and also forecast the valuation date's own observation from its
    /// publication time until it is held, with a NotHeld origin. An earlier date's is
    /// missing.
    ForecastUntilHeld,
    /// Return the requirement as missing; do not invoke a curve.
    RequirePublished,
}

/// All time and admissibility policy supplied by the valuation caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct FixingContext {
    /// Future observation dates are projected, even in a restated history.
    pub valuation_date: Date,
    /// Both publication and receipt must be on or before this instant.
    pub known_at: UtcTimestamp,
    /// Explicit unpublished-observation policy.
    pub unpublished: UnpublishedFixingPolicy,
    /// Reject preliminary observations when true.
    pub final_only: bool,
}

impl FixingContext {
    /// Why an observation by the valuation date that is not held may be forecast, if it may.
    /// None where it is missing.
    pub fn forecast_reason(&self, requirement: &FixingRequirement) -> Option<ProjectionReason> {
        use UnpublishedFixingPolicy::{Forecast, ForecastUntilHeld, RequirePublished};
        let is_due = requirement.expected_publication <= self.known_at;
        match self.unpublished {
            Forecast | ForecastUntilHeld if !is_due => Some(ProjectionReason::AwaitingPublication),
            ForecastUntilHeld if requirement.observation_date == self.valuation_date => {
                Some(ProjectionReason::NotHeld)
            }
            Forecast | ForecastUntilHeld | RequirePublished => None,
        }
    }
}

/// Reason a curve may be used. Missing history of an earlier date is never one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub enum ProjectionReason {
    /// The observation date is after valuation date.
    FutureObservation,
    /// A past observation is not yet due for publication under explicit policy.
    AwaitingPublication,
    /// The valuation date's observation is due and not held, under explicit policy.
    NotHeld,
}

/// Provenance of a consumed or projected rate.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub enum RateOrigin {
    /// Exact published revision, or carried rate, retained in an immutable result.
    Published(FixingObservation),
    /// Explicit permitted forecast.
    Projected(ProjectionReason),
}

/// One resolved rate, preserving requirement and origin.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ResolvedRate {
    /// Original required observation and due time.
    pub requirement: FixingRequirement,
    /// Annualized decimal rate.
    #[serde(serialize_with = "rust_decimal::serde::str::serialize")]
    pub rate: Decimal,
    /// Known revision or reason for forecast.
    pub origin: RateOrigin,
}

#[derive(Debug, Clone)]
enum Selection {
    Published(FixingObservation),
    Project(ProjectionReason),
    Missing,
}

/// Resolution before valuation; inspect missing inputs before invoking projection.
#[derive(Debug, Clone)]
pub struct FixingResolution {
    selected: Vec<(FixingRequirement, Selection)>,
    missing: Vec<FixingRequirement>,
}

impl FixingResolution {
    /// Complete list of absent published/required observations, in request order.
    pub fn missing(&self) -> &[FixingRequirement] {
        &self.missing
    }
    /// The published revisions selected, in request order.
    pub fn published(&self) -> impl Iterator<Item = &FixingObservation> {
        self.selected
            .iter()
            .filter_map(|(_, selection)| match selection {
                Selection::Published(observation) => Some(observation),
                Selection::Project(_) | Selection::Missing => None,
            })
    }
    /// Permitted forecasts, without creating placeholder rate values. This
    /// inspects eligibility only; missing history must still be supplied.
    pub fn projected_requirements(&self) -> impl Iterator<Item = &FixingRequirement> {
        self.selected.iter().filter_map(|(requirement, selection)| {
            matches!(selection, Selection::Project(_)).then_some(requirement)
        })
    }
    /// Forecast only permitted observations. All missing history fails before any
    /// callback runs. Projection errors propagate without rate-to-zero fallback.
    pub fn project<F>(&self, mut forecast: F) -> Result<Vec<ResolvedRate>, CashflowError>
    where
        F: FnMut(&FixingRequirement) -> Result<Decimal, CashflowError>,
    {
        if !self.missing.is_empty() {
            return Err(CashflowError::MissingFixings(self.missing.clone()));
        }
        self.selected
            .iter()
            .map(|(requirement, selection)| {
                let (rate, origin) = match selection {
                    Selection::Published(observation) => {
                        (observation.rate, RateOrigin::Published(observation.clone()))
                    }
                    Selection::Project(reason) => {
                        (forecast(requirement)?, RateOrigin::Projected(*reason))
                    }
                    Selection::Missing => {
                        return Err(CashflowError::MissingFixings(vec![requirement.clone()]))
                    }
                };
                validate_rate(rate)?;
                Ok(ResolvedRate {
                    requirement: requirement.clone(),
                    rate,
                    origin,
                })
            })
            .collect()
    }
}

/// Validated immutable history. Construction admits unordered input, but never
/// duplicate revisions, competing sources or backward revision timestamps.
#[derive(Debug, Clone, Default)]
pub struct FixingSeries {
    history: BTreeMap<(IndexId, Date), Vec<FixingObservation>>,
}

impl FixingSeries {
    /// Validate supplied observations once; no repository or mutable global state.
    pub fn new(observations: Vec<FixingObservation>) -> Result<Self, CashflowError> {
        if observations.len() > MAX_FIXING_OBSERVATIONS {
            return Err(CashflowError::BoundExceeded("fixing history"));
        }
        let mut history: BTreeMap<(IndexId, Date), Vec<FixingObservation>> = BTreeMap::new();
        for observation in observations {
            validate_date(observation.observation_date)?;
            validate_rate(observation.rate)?;
            if observation.known_at < observation.published_at
                || observation.published_at.datetime().date_naive()
                    < observation.observation_date.as_naive_date()
            {
                return Err(CashflowError::terms(
                    "fixing_times",
                    "receipt precedes publication or publication precedes observation date",
                ));
            }
            if observation.is_carried()
                && observation.published_for() >= observation.observation_date
            {
                return Err(CashflowError::terms(
                    "fixing_status",
                    "a rate is carried from an earlier date",
                ));
            }
            history
                .entry((observation.index_id.clone(), observation.observation_date))
                .or_default()
                .push(observation);
        }
        for revisions in history.values_mut() {
            revisions.sort_by_key(|observation| observation.revision);
            for pair in revisions.windows(2) {
                if pair[0].revision == pair[1].revision
                    || pair[0].source_id != pair[1].source_id
                    || pair[1].published_at < pair[0].published_at
                    || pair[1].known_at < pair[0].known_at
                    || (pair[0].status == FixingStatus::Final
                        && pair[1].status == FixingStatus::Preliminary)
                    || pair.iter().any(FixingObservation::is_carried)
                {
                    return Err(CashflowError::terms(
                        "fixing_revisions",
                        "duplicate, competing source, inconsistent revision order/status or a published rate beside a carried one",
                    ));
                }
            }
        }
        Ok(Self { history })
    }

    fn latest_eligible(
        &self,
        key: &(IndexId, Date),
        context: FixingContext,
    ) -> Option<&FixingObservation> {
        self.history.get(key)?.iter().rev().find(|observation| {
            observation.published_at <= context.known_at
                && observation.known_at <= context.known_at
                && (!context.final_only || observation.status != FixingStatus::Preliminary)
        })
    }

    /// A carried rate is the one its earlier date itself resolves to.
    fn check_carried(
        &self,
        observation: &FixingObservation,
        context: FixingContext,
    ) -> Result<(), CashflowError> {
        if !observation.is_carried() {
            return Ok(());
        }
        let from = (observation.index_id.clone(), observation.published_for());
        let is_current = self.latest_eligible(&from, context).is_some_and(|source| {
            !source.is_carried()
                && source.revision == observation.revision
                && source.rate == observation.rate
                && source.source_id == observation.source_id
        });
        if is_current {
            Ok(())
        } else {
            Err(CashflowError::terms(
                "fixing_status",
                "a carried rate is not the latest one held for the date it is from",
            ))
        }
    }

    /// Resolve a unique list with caller-supplied expected publication times.
    /// The highest eligible revision wins; future publications/receipts never leak.
    pub fn resolve(
        &self,
        requirements: &[FixingRequirement],
        context: FixingContext,
    ) -> Result<FixingResolution, CashflowError> {
        validate_date(context.valuation_date)?;
        if requirements.len() > MAX_FIXING_REQUIREMENTS {
            return Err(CashflowError::BoundExceeded("fixing requirements"));
        }
        let mut keys = BTreeSet::new();
        let mut selected = Vec::with_capacity(requirements.len());
        let mut missing = Vec::new();
        for requirement in requirements {
            validate_date(requirement.observation_date)?;
            if requirement.expected_publication.datetime().date_naive()
                < requirement.observation_date.as_naive_date()
            {
                return Err(CashflowError::terms(
                    "publication",
                    "expected publication before observation date",
                ));
            }
            let key = (requirement.index_id.clone(), requirement.observation_date);
            if !keys.insert(key.clone()) {
                return Err(CashflowError::terms("requirements", "duplicate index/date"));
            }
            let selection = if requirement.observation_date > context.valuation_date {
                Selection::Project(ProjectionReason::FutureObservation)
            } else if let Some(observation) = self.latest_eligible(&key, context) {
                self.check_carried(observation, context)?;
                Selection::Published(observation.clone())
            } else if let Some(reason) = context.forecast_reason(requirement) {
                Selection::Project(reason)
            } else {
                missing.push(requirement.clone());
                Selection::Missing
            };
            selected.push((requirement.clone(), selection));
        }
        Ok(FixingResolution { selected, missing })
    }
}

pub(crate) fn validate_rate(rate: Decimal) -> Result<(), CashflowError> {
    if rate < Decimal::from(-10) || rate > Decimal::from(10) {
        return Err(CashflowError::terms(
            "rate",
            "annualized decimal rate outside ±10",
        ));
    }
    Ok(())
}
