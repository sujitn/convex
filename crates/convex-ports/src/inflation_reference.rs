//! Inflation indices, their published levels and the conventions of the swaps on them.
//!
//! An index has one level a month, published in a later one. A level is a record of its own,
//! in effect from its publication, so a read at an instant finds the levels out by then. The
//! lag a contract reads an index with, and whether it interpolates, belong to the contract:
//! a swap's are its convention's.
#![forbid(unsafe_code)]

use convex_core::contracts::{ExactDecimal, IndexId, ReferenceDataId};
use convex_core::ids::YearMonth;
use convex_core::{Currency, Date};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use crate::market_data_keys::is_supported_month;
use crate::reference_master::{
    bounded_text, ConventionSettings, EffectiveInterval, MasterDefinition, ReferenceProvenance,
};
use crate::reference_repository::ReferenceError;

/// Longest base period, in bytes.
const MAX_BASE_PERIOD_BYTES: usize = 32;
/// Highest index level.
const MAX_INDEX_LEVEL: u64 = 1_000_000_000_000;
/// Longest lag a swap reads its index with, in months.
pub const MAX_OBSERVATION_LAG_MONTHS: u32 = 12;

/// An inflation index: its currency, the base period its levels are on, and when a month's
/// level is due. A rebasing is a new version, in force from when the new levels are.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InflationIndexDefinition {
    /// The index.
    pub index_id: IndexId,
    /// Currency of the prices it measures.
    pub currency: Currency,
    /// The period its levels are measured from, such as `2025=100`.
    pub base_period: String,
    /// The day of the next month by which a month's level is published, 1 to 31; in a
    /// shorter month, its last day.
    pub publication_due_day: u32,
    /// Economic validity.
    pub effective: EffectiveInterval,
    /// Source evidence.
    pub provenance: ReferenceProvenance,
}

impl InflationIndexDefinition {
    /// Validate the definition on its own.
    pub fn validate(&self) -> Result<(), ReferenceError> {
        bounded_text(&self.base_period, MAX_BASE_PERIOD_BYTES)?;
        if !(1..=31).contains(&self.publication_due_day) {
            return Err(invalid(
                "an inflation index's publication due day is 1 to 31",
            ));
        }
        Ok(())
    }

    /// The latest month whose level is due on `date`: its due day has passed.
    pub fn latest_due_month(&self, date: Date) -> YearMonth {
        let months_behind = if date.day() > self.publication_due_day {
            1
        } else {
            2
        };
        YearMonth::of(date).plus_months(-months_behind)
    }
}

/// One month of one inflation index: the identity of its level.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InflationIndexMonth {
    /// The index.
    pub index_id: IndexId,
    /// The month the level is for, not the one it is published in.
    pub month: YearMonth,
}

impl InflationIndexMonth {
    /// Its part of a storage key: an index's months list in order. `|` is outside the
    /// identity grammar, so the two parts cannot run together.
    pub(crate) fn storage_text(&self) -> String {
        format!("{}|{}", self.index_id, self.month)
    }

    /// The identity a curve built from the level records it by.
    pub fn input_id(&self) -> String {
        format!("{}/{}", self.index_id, self.month)
    }
}

/// An inflation index's published level for one month, in effect from its publication. A
/// revision that contracts settle on is a new version, in effect from its own.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InflationIndexLevel {
    /// The index.
    pub index_id: IndexId,
    /// The month the level is for, not the one it is published in.
    pub month: YearMonth,
    /// The level.
    pub level: ExactDecimal,
    /// The period it is measured from, which a curve requires to be its index's.
    pub base_period: String,
    /// Validity from its publication, which is after its month has ended.
    pub effective: EffectiveInterval,
    /// Source evidence.
    pub provenance: ReferenceProvenance,
}

impl InflationIndexLevel {
    /// The month of the index the level is for.
    pub fn index_month(&self) -> InflationIndexMonth {
        InflationIndexMonth {
            index_id: self.index_id.clone(),
            month: self.month,
        }
    }

    /// Validate the level on its own.
    pub fn validate(&self) -> Result<(), ReferenceError> {
        bounded_text(&self.base_period, MAX_BASE_PERIOD_BYTES)?;
        if !is_supported_month(self.month) {
            return Err(invalid("an index level's month is one of 1900 to 2200"));
        }
        let level = self.level.decimal();
        if level <= Decimal::ZERO || level > Decimal::from(MAX_INDEX_LEVEL) {
            return Err(invalid("an index level is above 0 and at most 10^12"));
        }
        let published = Date::from(self.effective.from.datetime().date_naive());
        if YearMonth::of(published) <= self.month {
            return Err(invalid(
                "an index level is in effect from its publication, after its month has ended",
            ));
        }
        Ok(())
    }
}

/// Whether a contract reads one month's index level or interpolates between two.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IndexReading {
    /// The level of the month the lag before a date's month, whatever the day.
    Monthly,
    /// That level moved towards the next month's by the date's day of the month.
    Interpolated,
}

/// An inflation swap's conventions: when it starts, and how it reads its index.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InflationSwapConvention {
    /// The index, read at the cutoff.
    pub index_id: IndexId,
    /// Business days from trade date to start; at most 5.
    pub spot_lag_business_days: u32,
    /// The calendar the spot lag counts on, read at the cutoff. A maturity is not adjusted.
    #[serde(rename = "calendar")]
    pub calendar_id: ReferenceDataId,
    /// Months from the month read to the date's own; at most 12.
    pub observation_lag_months: u32,
    /// Whether it reads one month's level or two.
    pub index_reading: IndexReading,
}

impl InflationSwapConvention {
    /// A spot lag of at most 5 business days, and an observation lag of at most 12 months.
    pub fn validate(&self) -> Result<(), ReferenceError> {
        if self.spot_lag_business_days > 5
            || self.observation_lag_months > MAX_OBSERVATION_LAG_MONTHS
        {
            return Err(invalid(
                "an inflation swap's spot lag is at most 5 business days, and its observation lag at most 12 months",
            ));
        }
        Ok(())
    }
}

impl MasterDefinition {
    /// The inflation index it names by id: an inflation swap convention's, or a level's.
    pub fn inflation_index_id(&self) -> Option<&IndexId> {
        match self {
            Self::InflationIndexLevel(level) => Some(&level.index_id),
            Self::Convention(convention) => match &convention.settings {
                ConventionSettings::InflationSwap(swap) => Some(&swap.index_id),
                _ => None,
            },
            _ => None,
        }
    }
}

fn invalid(reason: &'static str) -> ReferenceError {
    ReferenceError::InvalidInput(reason)
}
