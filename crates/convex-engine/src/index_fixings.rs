//! A rate index's fixings as a product reads them from a snapshot: when each observation
//! falls due for publication, the fixing it is read by, and the fixing a product carries
//! for an observation awaiting publication before its projection curve starts. A floating
//! rate note, a dated swap and each leg of a cross-currency basis swap read their index's
//! fixings this way. A calibrated curve carries its overnight indices' by its own rule, which
//! allows a late one.
#![forbid(unsafe_code)]
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;

use convex_core::{
    calendars::{checked::add_business_days, Calendar},
    cashflows::CashflowError,
    contracts::{BusinessDate, ErrorCode, IndexId, SourceId, UtcTimestamp},
    fixings::{FixingObservation, FixingRequirement, FixingStatus, PublicationRule},
    Date,
};

use crate::optional_valuation::{failure, Failure};
use crate::ports::{
    fixing::FixingKey, reference_master::RateIndexDefinition, snapshot::SnapshotFixing,
};

/// A rate index's fixings as a product reads them: its publication rule on its own
/// calendar, and the source its fixings are read from.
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

    /// The fixings a snapshot at `known_at` must hold of `requirements`: those due for
    /// publication by `known_at`.
    pub(crate) fn due(
        &self,
        requirements: &[FixingRequirement],
        known_at: UtcTimestamp,
    ) -> Result<Vec<FixingKey>, Failure> {
        requirements
            .iter()
            .filter(|r| r.expected_publication <= known_at)
            .map(|r| self.fixing_key(r.observation_date))
            .collect()
    }

    /// The fixings a valuation on a snapshot at `known_at` holding `fixings` reads of
    /// `requirements`, with `carry` its carry over them: the index's on each date that is due
    /// by `known_at` or held before it is, and the one it carries while that stands in for a
    /// date. A snapshot assembled for the valuation holds every one, so one it does not hold
    /// is missing.
    pub(crate) fn read(
        &self,
        requirements: &[FixingRequirement],
        known_at: UtcTimestamp,
        carry: Option<&FixingCarry>,
        fixings: &[SnapshotFixing],
    ) -> Vec<FixingKey> {
        let is_held = |key: &FixingKey| fixings.iter().any(|f| &f.key == key);
        requirements
            .iter()
            .filter_map(|r| {
                let key = self.fixing_key(r.observation_date).ok()?;
                (r.expected_publication <= known_at || is_held(&key)).then_some(key)
            })
            .chain(
                carry
                    .and_then(|carry| carry.carried_fixing(fixings))
                    .cloned(),
            )
            .collect()
    }

    /// The carry for `awaiting`, observations awaiting publication at `known_at` whose rates
    /// start before the projection curve does: the index's latest fixing due before the
    /// earliest of them, until its next observation falls due. None when nothing awaits.
    pub(crate) fn carry(
        &self,
        awaiting: Vec<FixingRequirement>,
        known_at: UtcTimestamp,
    ) -> Result<Option<FixingCarry>, Failure> {
        let invalid = |e: String| failure(ErrorCode::InvalidInput, e);
        let Some(earliest) = awaiting.iter().map(|r| r.observation_date).min() else {
            return Ok(None);
        };
        let carried = self.latest_due_before(earliest, known_at)?;
        let next = add_business_days(carried, 1, self.calendar.as_ref())
            .map_err(|e| invalid(e.to_string()))?;
        Ok(Some(FixingCarry {
            carried: self.fixing_key(carried)?,
            carried_until: self
                .publication(&self.index_id, next)
                .map_err(|e| invalid(e.to_string()))?,
            awaiting,
        }))
    }

    /// The index's first observation on or after `date`.
    pub(crate) fn first_on_or_after(&self, date: Date) -> Result<Date, Failure> {
        add_business_days(date.add_days(-1), 1, self.calendar.as_ref())
            .map_err(|e| failure(ErrorCode::InvalidInput, e.to_string()))
    }

    /// The index's latest observation before `date` due for publication by `known_at`,
    /// where `date` is no later than the day after the cutoff's UTC date. An observation its
    /// publication lag and one more business days before the cutoff's date is due before that
    /// date starts, so the walk back ends by then.
    pub(crate) fn latest_due_before(
        &self,
        date: Date,
        known_at: UtcTimestamp,
    ) -> Result<Date, Failure> {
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

    /// The library's fixings of the index among `fixings`, with `carry`'s stand-ins at
    /// `known_at`, and whether a stand-in is among them. The library values only final
    /// fixings, and a preliminary one could compete with a stand-in.
    pub(crate) fn observations(
        &self,
        fixings: &[SnapshotFixing],
        carry: Option<&FixingCarry>,
        known_at: UtcTimestamp,
    ) -> Result<(Vec<FixingObservation>, bool), Failure> {
        let mut observations: Vec<FixingObservation> = fixings
            .iter()
            .filter_map(|selected| selected.fixing.as_ref())
            .filter(|f| self.is_of_index(&f.key))
            .map(crate::core_workflow::fixing_observation)
            .filter(|f| f.status == FixingStatus::Final)
            .collect();
        let stand_ins = match carry {
            Some(carry) => carry.stand_ins(fixings, known_at)?,
            None => Vec::new(),
        };
        let is_fixing_carried = !stand_ins.is_empty();
        observations.extend(stand_ins);
        Ok((observations, is_fixing_carried))
    }
}

/// Whether `requirement` awaits publication at `known_at` in a valuation on
/// `valuation_date`: observed by that date and the cutoff's UTC date, and due after the
/// cutoff. A stand-in is published at the cutoff, so it is never observed after its date.
pub(crate) fn is_awaiting_publication(
    requirement: &FixingRequirement,
    valuation_date: Date,
    known_at: UtcTimestamp,
) -> bool {
    let observed_by = valuation_date.min(Date::from(known_at.datetime().date_naive()));
    requirement.observation_date <= observed_by && requirement.expected_publication > known_at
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

/// The fixing a product carries for its index's observations awaiting publication whose
/// rates start before its projection curve does. The library forecasts an unpublished observation from
/// that curve, which refuses a date before its start, so each one is valued on the index's
/// latest fixing due instead, as ISDA values a SOFR not yet published on the last one that
/// was, until its own falls due.
#[derive(PartialEq)]
pub(crate) struct FixingCarry {
    /// The index's latest fixing due by the cutoff.
    pub(crate) carried: FixingKey,
    /// When the index's next observation falls due: the latest due moves to it then,
    /// whether it is held early or awaited, and whether it is the note's or not.
    carried_until: UtcTimestamp,
    /// The observations awaiting publication it may stand in for.
    awaiting: Vec<FixingRequirement>,
}

impl FixingCarry {
    /// The observations it stands in for: those `fixings` hold no final fixing of, as the
    /// library values only final ones.
    fn stands_in_for<'a>(
        &'a self,
        fixings: &'a [SnapshotFixing],
    ) -> impl Iterator<Item = &'a FixingRequirement> + 'a {
        self.awaiting.iter().filter(move |awaited| {
            !fixings.iter().any(|f| {
                f.key.index_id == self.carried.index_id
                    && f.key.source == self.carried.source
                    && f.key.observation_date.date() == awaited.observation_date
                    && f.fixing.as_ref().is_some_and(|f| !f.is_preliminary)
            })
        })
    }

    /// When the carry over `fixings` ends, while it stands in for an observation: when the
    /// index's observation after the one carried falls due.
    pub(crate) fn ends_at(&self, fixings: &[SnapshotFixing]) -> Option<UtcTimestamp> {
        self.carried_fixing(fixings)?;
        Some(self.carried_until)
    }

    /// The carried fixing, while it stands in for a date over `fixings`.
    pub(crate) fn carried_fixing(&self, fixings: &[SnapshotFixing]) -> Option<&FixingKey> {
        self.stands_in_for(fixings)
            .next()
            .is_some()
            .then_some(&self.carried)
    }

    /// The carried fixing a snapshot holding `fixings` must pin too: it stands in for a
    /// date there, and is not among them.
    pub(crate) fn carried_to_pin(&self, fixings: &[SnapshotFixing]) -> Option<&FixingKey> {
        self.carried_fixing(fixings)
            .filter(|carried| !fixings.iter().any(|f| &f.key == *carried))
    }

    /// The library's fixing for each date it stands in for over `fixings`: the carried
    /// fixing's rate, known at `known_at` and named as carried. The library values a carried
    /// rate as it does a published one, so it does not forecast those dates. The carried
    /// fixing missing, or preliminary, fails the valuation, as a due fixing missing does.
    fn stand_ins(
        &self,
        fixings: &[SnapshotFixing],
        known_at: UtcTimestamp,
    ) -> Result<Vec<FixingObservation>, Failure> {
        let mut dates = self.stands_in_for(fixings).peekable();
        if dates.peek().is_none() {
            return Ok(Vec::new());
        }
        let carried = fixings
            .iter()
            .find(|f| f.key == self.carried)
            .and_then(|f| f.fixing.as_ref())
            .filter(|f| !f.is_preliminary)
            .map(crate::core_workflow::fixing_observation)
            .ok_or_else(|| {
                failure(
                    ErrorCode::MissingMarketData,
                    format!(
                        "the index's final fixing of {}, carried for an observation awaiting \
                         publication before the projection curve starts, is unavailable",
                        self.carried.observation_date.date()
                    ),
                )
            })?;
        Ok(dates
            .map(|awaited| carried_to(awaited.observation_date, &carried, known_at))
            .collect())
    }
}
