//! Market data set definitions: the named sets of market inputs a desk and its control
//! function each own.
//!
//! A definition holds no value and no date, as a curve definition holds none. It says what
//! the set is for and when its business day ends.
#![forbid(unsafe_code)]

use convex_core::contracts::ReferenceDataId;
use serde::{Deserialize, Serialize};

use crate::reference_master::{EffectiveInterval, ReferenceProvenance};
use crate::reference_repository::ReferenceError;

/// A market data set's identity.
pub type MarketDataSetId = ReferenceDataId;

/// What a market data set is for, which decides who owns it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SetPurpose {
    /// Intraday pricing.
    Live,
    /// The desk's marks at the end of its day.
    DeskClose,
    /// Independently verified prices, which no desk role changes.
    Control,
    /// Named for configuration; a scenario moves a snapshot and takes no override.
    Scenario,
}

/// One market data set's definition.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MarketDataSetDefinition {
    /// The set.
    pub set_id: MarketDataSetId,
    /// What it is for. A set's purpose never changes.
    pub purpose: SetPurpose,
    /// When each weekday's business date ends, in seconds after midnight UTC.
    pub cutoff_utc_seconds: u32,
    /// Economic validity.
    pub effective: EffectiveInterval,
    /// Source evidence.
    pub provenance: ReferenceProvenance,
}

impl MarketDataSetDefinition {
    /// Validate the definition on its own: its cutoff is a time of day.
    pub fn validate(&self) -> Result<(), ReferenceError> {
        if self.cutoff_utc_seconds >= 86_400 {
            return Err(ReferenceError::InvalidInput(
                "a market data set's cutoff is a time of day",
            ));
        }
        Ok(())
    }
}
