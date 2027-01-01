//! A rate index's fixings as curves and products read them: when each observation falls due
//! for publication, the fixing it is read by, and the earlier rate it is valued on until its
//! own is held. What may be carried, and until when, is one rule ([`RateCarry`]) for a
//! calibrated curve, a floating rate note, a dated swap and each leg of a cross-currency basis
//! swap. A curve carries overnight rates only.
#![forbid(unsafe_code)]
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::Arc;

use convex::rates::FixingPolicy;
use convex_core::{
    calendars::{
        checked::{add_business_days, business_day_on_or_after},
        Calendar,
    },
    cashflows::CashflowError,
    contracts::{BusinessDate, ErrorCode, IndexId, SourceId, UtcTimestamp},
    error::ConvexError,
    fixings::{
        FixingContext, FixingObservation, FixingRequirement, FixingStatus, PublicationRule,
        UnpublishedFixingPolicy,
    },
    Date,
};
use serde::Serialize;

use crate::optional_valuation::{failure, Failure};
use crate::ports::{
    fixing::{FixingKey, PublishedFixing},
    reference_master::RateIndexDefinition,
    snapshot::SnapshotFixing,
};
use crate::snapshot::as_of_date;

/// How a floating rate note and a configured swap read their indices' fixings: final ones
/// only, and an observation not held forecast, on the valuation date until it is held.
pub(crate) const PRODUCT_FIXING_POLICY: FixingPolicy = FixingPolicy {
    unpublished: UnpublishedFixingPolicy::ForecastUntilHeld,
    final_only: true,
};

/// The context a product valued on `valuation_date` at `known_at` resolves its fixings in.
pub(crate) fn product_fixing_context(
    valuation_date: Date,
    known_at: UtcTimestamp,
) -> FixingContext {
    FixingContext {
        valuation_date,
        known_at,
        unpublished: PRODUCT_FIXING_POLICY.unpublished,
        final_only: PRODUCT_FIXING_POLICY.final_only,
    }
}

/// A rate index's publication rule on its own calendar, and the source its fixings are read
/// from.
#[derive(Clone)]
pub(crate) struct IndexFixings {
    index_id: IndexId,
    fixing_source: SourceId,
    /// The index's calendar.
    calendar: Arc<dyn Calendar>,
    rule: PublicationRule,
}

impl IndexFixings {
    pub(crate) fn new(
        index: &RateIndexDefinition,
        calendar: Arc<dyn Calendar>,
    ) -> Result<Self, CashflowError> {
        Ok(Self {
            index_id: index.index_id.clone(),
            fixing_source: index.fixing_source.clone(),
            calendar,
            rule: PublicationRule::new(
                index.publication_lag_business_days,
                index.publication_utc_seconds,
            )?,
        })
    }

    /// Whether `other` times and reads the same index alike, on one shared calendar.
    fn is_same(&self, other: &Self) -> bool {
        (&self.index_id, &self.fixing_source, self.rule)
            == (&other.index_id, &other.fixing_source, other.rule)
            && Arc::ptr_eq(&self.calendar, &other.calendar)
    }

    /// The index's identity.
    pub(crate) fn index_id(&self) -> &IndexId {
        &self.index_id
    }

    /// The administrator's expected publication of one observation: the rate index's
    /// business-day lag on its calendar, at its UTC time of day.
    pub(crate) fn publication(
        &self,
        index: &IndexId,
        date: Date,
    ) -> Result<UtcTimestamp, CashflowError> {
        if index != &self.index_id {
            return Err(CashflowError::InvalidTerms {
                field: "publication",
                reason: "observation of another index".into(),
            });
        }
        self.rule.expected_publication(self.calendar.as_ref(), date)
    }

    /// Whether `key` is a fixing of the index, from its fixing source.
    pub(crate) fn is_of_index(&self, key: &FixingKey) -> bool {
        key.index_id == self.index_id && key.source == self.fixing_source
    }

    /// The index's fixing observed on `date`, from its fixing source.
    pub(crate) fn fixing_key(&self, date: Date) -> Result<FixingKey, Failure> {
        Ok(FixingKey {
            index_id: self.index_id.clone(),
            observation_date: BusinessDate::try_from(date)
                .map_err(|_| failure(ErrorCode::InvalidInput, "invalid observation date"))?,
            source: self.fixing_source.clone(),
        })
    }

    /// The index's observation on `date`, and when it is expected.
    fn requirement(&self, date: Date) -> Result<FixingRequirement, Failure> {
        Ok(FixingRequirement {
            index_id: self.index_id.clone(),
            observation_date: date,
            expected_publication: self
                .publication(&self.index_id, date)
                .map_err(|e| failure(ErrorCode::InvalidInput, e.to_string()))?,
        })
    }

    /// The rates the index's observations are carried from in `context`, over a projection
    /// curve starting on `projection_start`. None where its history policy values nothing that
    /// is not published.
    pub(crate) fn rate_carry(
        &self,
        context: FixingContext,
        projection_start: Date,
    ) -> Result<Option<RateCarry>, Failure> {
        let is_late_carried = match context.unpublished {
            UnpublishedFixingPolicy::RequirePublished => return Ok(None),
            UnpublishedFixingPolicy::Forecast => false,
            UnpublishedFixingPolicy::ForecastUntilHeld => true,
        };
        let calendar = self.calendar.as_ref();
        let invalid = |e: ConvexError| failure(ErrorCode::InvalidInput, e.to_string());
        let next = business_day_on_or_after(context.valuation_date, calendar).map_err(invalid)?;
        let last = next.min(as_of_date(context.known_at));
        let latest_due = self.latest_due_before(last.add_days(1), context.known_at)?;
        let beside = |days| {
            let date = add_business_days(latest_due, days, calendar).map_err(invalid)?;
            self.requirement(date)
        };
        let ends_at = beside(1)?.expected_publication;
        let is_carried_while_late = is_late_carried && context.known_at < ends_at;
        Ok(Some(RateCarry {
            context,
            projection_start,
            latest_due: self.requirement(latest_due)?,
            while_late: is_carried_while_late.then(|| beside(-1)).transpose()?,
            ends_at,
        }))
    }

    /// The index's latest observation before `date` due for publication by `known_at`,
    /// where `date` is no later than the day after the cutoff's UTC date. An observation its
    /// publication lag and one more business days before the cutoff's date is due before that
    /// date starts, so the walk back ends by then.
    fn latest_due_before(&self, date: Date, known_at: UtcTimestamp) -> Result<Date, Failure> {
        let invalid = |e: String| failure(ErrorCode::InvalidInput, e);
        let mut observation = date;
        for _ in 0..=self.rule.lag_business_days() + 1 {
            observation = add_business_days(observation, -1, self.calendar.as_ref())
                .map_err(|e| invalid(e.to_string()))?;
            let published = self
                .publication(&self.index_id, observation)
                .map_err(|e| invalid(e.to_string()))?;
            if published <= known_at {
                return Ok(observation);
            }
        }
        Err(invalid(
            "no fixing of the index is due by the cutoff".into(),
        ))
    }
}

/// What an index's observations whose own fixings are not held are valued on at one cutoff,
/// where no curve can project them: the latest rate due, as ISDA values a SOFR not yet
/// published on the last one that was, and while that one is late, the one before it.
pub(crate) struct RateCarry {
    context: FixingContext,
    /// Where the projection curve starts.
    projection_start: Date,
    /// The index's latest observation due by the cutoff, of those up to its first on or after
    /// the valuation date.
    latest_due: FixingRequirement,
    /// The observation before it, where the history policy waits for a late fixing. None once
    /// the carry has ended, as it may have where the valuation date is before the cutoff's date.
    while_late: Option<FixingRequirement>,
    /// When the index's next observation falls due: the latest due moves to it then, whether
    /// or not it is held.
    ends_at: UtcTimestamp,
}

impl RateCarry {
    /// The observations it may carry the rate of, the latest first.
    pub(crate) fn sources(&self) -> impl Iterator<Item = &FixingRequirement> {
        std::iter::once(&self.latest_due).chain(&self.while_late)
    }

    /// Whether it stands in for `observation`, of a rate from `rate_start`, whose own fixing is
    /// not held: one observed by the valuation date that the projection curve cannot give, since
    /// its rate starts before the curve does, or that may not be forecast, since it is late and
    /// from before the valuation date. Once the index's next observation is due, an earlier one
    /// is missing. It stands in from the cutoff, so for no observation after its date.
    pub(crate) fn stands_in_for(&self, observation: &FixingRequirement, rate_start: Date) -> bool {
        let observed_by = (self.context.valuation_date).min(as_of_date(self.context.known_at));
        (self.latest_due.observation_date..=observed_by).contains(&observation.observation_date)
            && (rate_start < self.projection_start
                || self.context.forecast_reason(observation).is_none())
    }
}

/// `published`'s rate carried to `date`, a later observation of its index whose own rate is
/// not held at `known_at`.
pub(crate) fn carried_to(
    date: Date,
    published: &FixingObservation,
    known_at: UtcTimestamp,
) -> FixingObservation {
    FixingObservation {
        observation_date: date,
        published_at: known_at,
        known_at,
        status: FixingStatus::Carried {
            from: published.observation_date,
        },
        ..published.clone()
    }
}

/// One observation of an index, and the start of the rate it fixes: an overnight rate's is its
/// own date, and a term coupon's its reset, which its fixing date may follow.
#[derive(Clone, PartialEq)]
pub(crate) struct RateObservation {
    pub(crate) requirement: FixingRequirement,
    pub(crate) rate_start: Date,
}

/// What a floating rate note, or one configured swap, observes of one index by one valuation
/// date: what its valuations on that date read the index's fixings by. Later observations are
/// forecast. Those of several notes can be taken together ([`IndexObservations::merged`]).
#[derive(Clone)]
pub(crate) struct IndexObservations {
    index: Arc<IndexFixings>,
    valuation_date: Date,
    observed: Arc<[RateObservation]>,
}

impl IndexObservations {
    /// Those of `observations` of `index` observed by `valuation_date`.
    pub(crate) fn new(
        index: Arc<IndexFixings>,
        valuation_date: Date,
        observations: impl IntoIterator<Item = RateObservation>,
    ) -> Self {
        Self {
            index,
            valuation_date,
            observed: observations
                .into_iter()
                .filter(|o| o.requirement.observation_date <= valuation_date)
                .collect(),
        }
    }

    /// `observations` of one valuation date, with those of one index taken together, each rate
    /// once: between them they read what `observations` do.
    pub(crate) fn merged(observations: impl IntoIterator<Item = Self>) -> Vec<Self> {
        let mut merged: Vec<(Self, BTreeMap<_, RateObservation>)> = Vec::new();
        for of_one in observations {
            let rates = of_one.observed.iter().map(|observation| {
                let observed_on = observation.requirement.observation_date;
                ((observed_on, observation.rate_start), observation.clone())
            });
            let of_index = |(kept, _): &&mut (Self, _)| kept.index.is_same(&of_one.index);
            match merged.iter_mut().find(of_index) {
                Some((_, kept)) => kept.extend(rates),
                None => {
                    let rates = rates.collect();
                    merged.push((of_one, rates));
                }
            }
        }
        let of_rates = |(of_one, rates): (Self, BTreeMap<_, _>)| Self {
            observed: rates.into_values().collect(),
            ..of_one
        };
        merged.into_iter().map(of_rates).collect()
    }

    /// The index's observations, in the order the product observes them.
    pub(crate) fn requirements(&self) -> impl Iterator<Item = &FixingRequirement> {
        self.observed.iter().map(|o| &o.requirement)
    }

    /// Whether `other`, of the same index and valuation date, observes the same rates.
    pub(crate) fn is_observed_alike(&self, other: &Self) -> bool {
        self.observed == other.observed
    }

    /// How a valuation at `known_at` over a projection curve starting on `projection_start`
    /// reads them. Without such a curve nothing is carried.
    pub(crate) fn at(
        &self,
        known_at: UtcTimestamp,
        projection_start: Option<Date>,
    ) -> Result<ObservationsAt<'_>, Failure> {
        let context = product_fixing_context(self.valuation_date, known_at);
        let carry = match projection_start {
            Some(start) if !self.observed.is_empty() => self.index.rate_carry(context, start)?,
            _ => None,
        };
        Ok(ObservationsAt {
            observations: self,
            context,
            carry,
        })
    }
}

/// One index's observations as a valuation at one cutoff reads them.
pub(crate) struct ObservationsAt<'a> {
    observations: &'a IndexObservations,
    context: FixingContext,
    /// Its carry, over a projection curve.
    carry: Option<RateCarry>,
}

/// What one observation is valued on.
#[derive(Clone, Copy, PartialEq)]
enum ValuedOn {
    /// Its own final fixing.
    OwnFixing,
    /// An earlier observation's rate, the carry's.
    CarriedRate,
    /// The projection curve.
    Projection,
    /// Nothing: it is due and not held, so the valuation is refused.
    Nothing,
}

impl ObservationsAt<'_> {
    /// The observations its carry may carry the rate of, the latest first.
    fn sources(&self) -> impl Iterator<Item = &FixingRequirement> {
        self.carry.iter().flat_map(RateCarry::sources)
    }

    /// Every fixing it may read: each observation's own, held early or due, and those its
    /// carry may carry the rate of.
    pub(crate) fn candidate_keys(&self) -> Result<Vec<FixingKey>, Failure> {
        self.observations
            .requirements()
            .chain(self.sources())
            .map(|r| self.observations.index.fixing_key(r.observation_date))
            .collect()
    }

    /// The index's final fixings among `fixings`, by observation date. The library values only
    /// final ones.
    fn held<'f>(&self, fixings: &'f [SnapshotFixing]) -> BTreeMap<Date, &'f PublishedFixing> {
        fixings
            .iter()
            .filter_map(|selected| selected.fixing.as_ref())
            .filter(|f| self.observations.index.is_of_index(&f.key) && !f.is_preliminary)
            .map(|f| (f.key.observation_date.date(), f))
            .collect()
    }

    /// Each observation, and what it is valued on with `held` the fixings held.
    fn valued_on<'s>(
        &'s self,
        held: &'s BTreeMap<Date, &PublishedFixing>,
    ) -> impl Iterator<Item = (&'s FixingRequirement, ValuedOn)> {
        self.observations.observed.iter().map(|observation| {
            let requirement = &observation.requirement;
            let valued_on = if held.contains_key(&requirement.observation_date) {
                ValuedOn::OwnFixing
            } else if (self.carry.as_ref())
                .is_some_and(|carry| carry.stands_in_for(requirement, observation.rate_start))
            {
                ValuedOn::CarriedRate
            } else if self.context.forecast_reason(requirement).is_some() {
                ValuedOn::Projection
            } else {
                ValuedOn::Nothing
            };
            (requirement, valued_on)
        })
    }

    /// Whether any observation is valued on a carried rate with `held` the fixings held.
    fn is_any_carried(&self, held: &BTreeMap<Date, &PublishedFixing>) -> bool {
        self.valued_on(held)
            .any(|(_, on)| on == ValuedOn::CarriedRate)
    }

    /// The fixing among `held` its carry carries the rate of: the first of its sources held.
    fn carried<'f>(
        &self,
        held: &BTreeMap<Date, &'f PublishedFixing>,
    ) -> Option<&'f PublishedFixing> {
        self.sources()
            .find_map(|source| held.get(&source.observation_date).copied())
    }

    /// The fixings a valuation on a snapshot holding `fixings` reads, or misses: each
    /// observation's own while it is held, or due and neither carried nor projected, and the
    /// one an observation is carried from, each source where none is held. A snapshot
    /// assembled for the valuation holds every one it reads, so one it does not hold is
    /// missing. A fixing both observed and carried is named twice, so that the list differs
    /// once another is carried.
    pub(crate) fn read_keys(&self, fixings: &[SnapshotFixing]) -> Vec<FixingKey> {
        let held = self.held(fixings);
        let index = &self.observations.index;
        let own = self
            .valued_on(&held)
            .filter(|(_, on)| matches!(on, ValuedOn::OwnFixing | ValuedOn::Nothing))
            .filter_map(|(requirement, _)| index.fixing_key(requirement.observation_date).ok());
        let mut keys: Vec<FixingKey> = own.collect();
        if self.is_any_carried(&held) {
            match self.carried(&held) {
                Some(carried) => keys.push(carried.key.clone()),
                None => keys.extend(
                    self.sources()
                        .filter_map(|r| index.fixing_key(r.observation_date).ok()),
                ),
            }
        }
        keys
    }

    /// When what it reads on `fixings` next moves by the time alone: when a carry ends, or an
    /// observation from before the valuation date that it projects falls due.
    pub(crate) fn moves_at(&self, fixings: &[SnapshotFixing]) -> Option<UtcTimestamp> {
        let held = self.held(fixings);
        let valuation_date = self.observations.valuation_date;
        self.valued_on(&held)
            .filter_map(|(requirement, on)| match on {
                ValuedOn::CarriedRate => self.carry.as_ref().map(|carry| carry.ends_at),
                ValuedOn::Projection if requirement.observation_date < valuation_date => {
                    Some(requirement.expected_publication)
                }
                _ => None,
            })
            .min()
    }

    /// The library's fixings of the index among `fixings`, with the carried rate of each
    /// observation valued on one, which says it is carried. The library values a carried rate
    /// as it does a published one, so it does not forecast those observations. No source of a
    /// carried rate held fails the valuation, as a due fixing missing does.
    pub(crate) fn library_fixings(
        &self,
        fixings: &[SnapshotFixing],
    ) -> Result<Vec<FixingObservation>, Failure> {
        let held = self.held(fixings);
        let observations = held
            .values()
            .map(|f| crate::core_workflow::fixing_observation(f));
        let mut observations: Vec<FixingObservation> = observations.collect();
        let mut carried_dates = self
            .valued_on(&held)
            .filter(|(_, on)| *on == ValuedOn::CarriedRate)
            .map(|(requirement, _)| requirement.observation_date)
            .peekable();
        let Some(first) = carried_dates.peek() else {
            return Ok(observations);
        };
        let carried = self.carried(&held).ok_or_else(|| {
            let dates: Vec<String> =
                (self.sources().map(|r| r.observation_date.to_string())).collect();
            failure(
                ErrorCode::MissingMarketData,
                format!(
                    "no final fixing of {} is held of {}, so none is carried for the \
                     observation of {first}",
                    self.observations.index.index_id,
                    dates.join(" or "),
                ),
            )
        })?;
        let carried = crate::core_workflow::fixing_observation(carried);
        let known_at = self.context.known_at;
        observations.extend(carried_dates.map(|date| carried_to(date, &carried, known_at)));
        Ok(observations)
    }

    /// Each fixing due and not held among `fixings` that a valuation observes, or would carry
    /// the rate of, and what stands in for it.
    pub(crate) fn late_fixings(&self, fixings: &[SnapshotFixing]) -> BTreeSet<LateFixing> {
        let held = self.held(fixings);
        let carried_from = (self.carried(&held)).map(|f| FixingStandIn::Carried {
            from: f.key.observation_date,
        });
        let mut unheld: Vec<(&FixingRequirement, Option<FixingStandIn>)> = self
            .valued_on(&held)
            .filter_map(|(requirement, on)| match on {
                ValuedOn::OwnFixing => None,
                ValuedOn::CarriedRate => Some((requirement, carried_from)),
                ValuedOn::Projection => Some((requirement, Some(FixingStandIn::Projected))),
                ValuedOn::Nothing => Some((requirement, None)),
            })
            .collect();
        if self.is_any_carried(&held) {
            let passed_over =
                (self.sources()).take_while(|r| !held.contains_key(&r.observation_date));
            unheld.extend(passed_over.map(|source| (source, carried_from)));
        }
        unheld
            .into_iter()
            .filter(|(requirement, _)| requirement.expected_publication <= self.context.known_at)
            .filter_map(|(requirement, stand_in)| {
                Some(LateFixing {
                    index_id: requirement.index_id.clone(),
                    observation_date: BusinessDate::try_from(requirement.observation_date).ok()?,
                    due_at: requirement.expected_publication,
                    stand_in,
                })
            })
            .collect()
    }
}

/// What an observation whose own fixing is not held is valued on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FixingStandIn {
    /// An earlier observation's rate.
    Carried {
        /// The observation date of the rate carried.
        from: BusinessDate,
    },
    /// The rate its projection curve gives.
    Projected,
}

/// A rate fixing that is due and not held.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct LateFixing {
    /// The rate index.
    pub index_id: IndexId,
    /// The date the rate is observed on.
    pub observation_date: BusinessDate,
    /// When its administrator was expected to publish it.
    pub due_at: UtcTimestamp,
    /// What values an observation of it meanwhile; none where what observes it is refused.
    pub stand_in: Option<FixingStandIn>,
}

impl fmt::Display for LateFixing {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (index_id, date) = (&self.index_id, self.observation_date.date());
        write!(
            f,
            "the {index_id} fixing of {date}, due at {}, is not held: ",
            self.due_at.datetime()
        )?;
        match self.stand_in {
            Some(FixingStandIn::Carried { from }) => {
                write!(f, "the fixing of {} stands in for it", from.date())
            }
            Some(FixingStandIn::Projected) => f.write_str("the projection curve stands in for it"),
            None => f.write_str("what observes it is not valued"),
        }
    }
}
