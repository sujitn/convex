//! Market data sets: the named sets of market inputs a desk and its control function each
//! own.
//!
//! A definition holds no value and no date, as a curve definition holds none. It says what
//! the set is for, when its business day ends and which observations it holds. One business
//! date's values are frozen as a [`DatedMarketDataSet`]: a small versioned record naming one
//! immutable [`MarketDataSetImage`], which holds the values.
#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet};

use convex_core::contracts::{
    BusinessDate, DataQuality, ExactDecimal, InstrumentId, ReferenceDataId, SnapshotId, SourceId,
    UtcTimestamp, Version,
};
use serde::{Deserialize, Serialize};

use crate::curve_definition::AtCommit;
use crate::error::TraitError;
use crate::limits::subject;
use crate::market_data_keys::{MarketDataKey, ObservationSide};
use crate::market_data_rules::FallbackPolicy;
use crate::market_override::MarketOverride;
use crate::quote_event::{QuoteInput, QuoteUnit};
use crate::reference_master::{
    EffectiveInterval, MasterDefinition, MasterKey, MasterRecord, ReferenceProvenance,
};
use crate::reference_repository::{ReferenceCommit, ReferenceError};
use crate::snapshot::{content_digest, MAX_SNAPSHOT_BYTES};

/// Most values one frozen set holds: its bonds' levels, its observations and its overrides.
pub const MAX_SET_VALUES: usize = 16_384;
/// Longest ID of a set. A curve built from a frozen set is labelled with the set's ID, its date
/// and its version, in at most 128 characters.
pub const MAX_SET_ID_CHARACTERS: usize = 96;
/// Most curve groups whose observations one set holds.
pub const MAX_SET_CURVE_GROUPS: usize = 64;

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

impl SetPurpose {
    /// Whether a business date's values of such a set are frozen. A live set is never
    /// final, and a scenario moves a snapshot.
    #[must_use]
    pub const fn is_frozen_daily(self) -> bool {
        matches!(self, Self::DeskClose | Self::Control)
    }
}

/// The observations a set holds: every key one group's curves read, each from the first
/// source in a fallback chain holding a value that is not stale.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ObservationSelector {
    /// The curve group.
    pub curve_group_id: ReferenceDataId,
    /// The sources read, in order of preference. A source not in the chain is never read.
    pub fallback: FallbackPolicy,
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
    /// The observations it holds, besides its bonds' levels.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub observations: Vec<ObservationSelector>,
    /// Economic validity.
    pub effective: EffectiveInterval,
    /// Source evidence.
    pub provenance: ReferenceProvenance,
}

impl MarketDataSetDefinition {
    /// The curve groups it selects.
    pub fn curve_group_ids(&self) -> BTreeSet<&ReferenceDataId> {
        let selectors = self.observations.iter();
        selectors.map(|selector| &selector.curve_group_id).collect()
    }

    /// Validate the definition on its own: its ID leaves room for a date and a version, its
    /// cutoff is a time of day, it names each curve group once, and each fallback chain is
    /// valid.
    pub fn validate(&self) -> Result<(), ReferenceError> {
        if self.set_id.as_str().len() > MAX_SET_ID_CHARACTERS {
            return Err(invalid("a market data set's ID has at most 96 characters"));
        }
        if self.cutoff_utc_seconds >= 86_400 {
            return Err(ReferenceError::InvalidInput(
                "a market data set's cutoff is a time of day",
            ));
        }
        if self.observations.len() > MAX_SET_CURVE_GROUPS {
            return Err(ReferenceError::CapacityExceeded);
        }
        if self.curve_group_ids().len() != self.observations.len() {
            return Err(invalid("a market data set names each curve group once"));
        }
        for selector in &self.observations {
            selector.fallback.validate()?;
        }
        Ok(())
    }
}

/// One business date of one set.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DatedSetKey {
    /// The set.
    pub set_id: MarketDataSetId,
    /// Its business date, in UTC.
    pub business_date: BusinessDate,
}

impl DatedSetKey {
    /// Its part of a storage key. `|` is outside the token grammar.
    pub(crate) fn storage_text(&self) -> String {
        format!("{}|{}", self.set_id, String::from(self.business_date))
    }
}

/// One version of one business date of a set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DatedSetPin {
    /// The set.
    pub set_id: MarketDataSetId,
    /// Its business date.
    pub business_date: BusinessDate,
    /// The version.
    pub version: Version,
}

impl DatedSetPin {
    /// The record the pin is a version of.
    #[must_use]
    pub fn master_key(&self) -> MasterKey {
        MasterKey::DatedMarketDataSet(DatedSetKey {
            set_id: self.set_id.clone(),
            business_date: self.business_date,
        })
    }
}

/// One business date's frozen values of one set. Freezing again, or signing off, is a later
/// version; every version's image stays readable.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DatedMarketDataSet {
    /// The set.
    pub set_id: MarketDataSetId,
    /// Its business date: the UTC date its values are at.
    pub business_date: BusinessDate,
    /// The values.
    pub image_id: SnapshotId,
    /// The frozen set the values were copied from; absent where they were read live.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub copied_from: Option<DatedSetPin>,
    /// Who froze it; absent where the weekday close schedule did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frozen_by: Option<String>,
    /// When it was frozen, with the overrides then in force.
    pub frozen_at: UtcTimestamp,
    /// Who signed it off; absent until then.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signed_off_by: Option<String>,
    /// The signed-off version these values replace.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub corrects: Option<Version>,
    /// From the instant the values are at; a date's set is never retired.
    pub effective: EffectiveInterval,
    /// The request, or the schedule, that wrote this version.
    pub provenance: ReferenceProvenance,
}

impl DatedMarketDataSet {
    /// Its identity.
    #[must_use]
    pub fn dated_key(&self) -> DatedSetKey {
        DatedSetKey {
            set_id: self.set_id.clone(),
            business_date: self.business_date,
        }
    }

    /// The instant its values are at.
    #[must_use]
    pub fn as_of(&self) -> UtcTimestamp {
        self.effective.from
    }

    /// Validate the record on its own: its values are at its business date, it was frozen no
    /// earlier than they are at, and its subjects are bounded.
    pub fn validate(&self) -> Result<(), ReferenceError> {
        if self.effective.until.is_some() {
            return Err(invalid("a date's market data set is not retired"));
        }
        let date = convex_core::Date::from(self.as_of().datetime().date_naive());
        if self.business_date.date() != date {
            return Err(invalid("a set's values are at its own business date"));
        }
        if self.frozen_at < self.as_of() {
            return Err(invalid("a set is frozen no earlier than its values are at"));
        }
        if let Some(copied) = &self.copied_from {
            if copied.set_id == self.set_id || copied.business_date != self.business_date {
                return Err(invalid("a set copies another set of its own business date"));
            }
        }
        for recorded in self.frozen_by.iter().chain(&self.signed_off_by) {
            subject(recorded)?;
        }
        Ok(())
    }

    /// Whether this signs off `held`, which is not signed off, and changes nothing else.
    fn only_signs_off(&self, held: &MasterDefinition) -> bool {
        let MasterDefinition::DatedMarketDataSet(held) = held else {
            return false;
        };
        let unsigned = Self {
            signed_off_by: None,
            provenance: held.provenance.clone(),
            ..self.clone()
        };
        unsigned == **held
    }
}

/// One key's value from the one source used for it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResolvedObservation {
    /// The source the value came from; a key's value is never composited.
    pub source: SourceId,
    /// The unit of every side, the observable's own.
    pub unit: QuoteUnit,
    /// Bid, if supplied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bid: Option<ExactDecimal>,
    /// Ask, if supplied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ask: Option<ExactDecimal>,
    /// Mid, if supplied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mid: Option<ExactDecimal>,
    /// The value's quality.
    pub quality: DataQuality,
    /// When the source observed it.
    pub source_time: UtcTimestamp,
    /// Its immutable revision, as its source numbers it.
    pub revision: Version,
}

impl ResolvedObservation {
    /// The value of one side, if supplied.
    #[must_use]
    pub fn side(&self, side: ObservationSide) -> Option<ExactDecimal> {
        match side {
            ObservationSide::Bid => self.bid,
            ObservationSide::Ask => self.ask,
            ObservationSide::Mid => self.mid,
        }
    }
}

/// One market override version.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OverrideVersion {
    /// Its reference master version.
    pub version: Version,
    /// The override.
    pub definition: MarketOverride,
}

/// One bond's level, as its Live result read it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FrozenLevel {
    /// The source the bond is quoted from; an override stands in for its quote. Absent
    /// where only an override gives its level.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<SourceId>,
    /// The field read, its value, and the override it came from, if any.
    pub quote: QuoteInput,
}

/// A frozen set's values. Its identity is a digest of its canonical JSON, so equal values
/// are stored once. It keeps its own copy of each override, whose history is pruned.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MarketDataSetImage {
    /// Each bond's level.
    pub levels: BTreeMap<InstrumentId, FrozenLevel>,
    /// Each selected key's value.
    pub observations: BTreeMap<MarketDataKey, ResolvedObservation>,
    /// The selected keys with no value: no source in the key's chain held one it could use,
    /// or two curve groups select the key through different chains.
    pub missing: BTreeSet<MarketDataKey>,
    /// The selected curve groups not in force, none of whose observations are held.
    pub groups_not_in_force: BTreeSet<ReferenceDataId>,
    /// The set's own overrides in force when it was frozen, ordered by target.
    pub overrides: Vec<OverrideVersion>,
}

impl MarketDataSetImage {
    /// Its canonical JSON, within [`MAX_SET_VALUES`] and [`MAX_SNAPSHOT_BYTES`].
    pub fn canonical_bytes(&self) -> Result<Vec<u8>, TraitError> {
        let values = [
            self.levels.len(),
            self.observations.len(),
            self.missing.len(),
            self.overrides.len(),
        ];
        if values.iter().sum::<usize>() > MAX_SET_VALUES {
            return Err(TraitError::CapacityExceeded);
        }
        let is_ordered = self
            .overrides
            .windows(2)
            .all(|pair| pair[0].definition.target < pair[1].definition.target);
        if !is_ordered {
            return Err(TraitError::InvalidInput(
                "a frozen set holds one override of each target, ordered by target",
            ));
        }
        let bytes = serde_json::to_vec(self)
            .map_err(|error| TraitError::SerializationError(error.to_string()))?;
        if bytes.len() > MAX_SNAPSHOT_BYTES {
            return Err(TraitError::CapacityExceeded);
        }
        Ok(bytes)
    }

    /// The identity of `canonical`, an image's canonical JSON.
    pub fn id_of(canonical: &[u8]) -> Result<SnapshotId, TraitError> {
        let digest = content_digest(b"convex.market-data-set.v1\0", canonical);
        SnapshotId::new(format!("sha256:{digest}"))
            .map_err(|_| TraitError::InvalidInput("invalid image identity"))
    }
}

fn invalid(reason: &'static str) -> ReferenceError {
    ReferenceError::InvalidInput(reason)
}

/// Check each set against what it names, at commit: a definition's curve groups exist, and it
/// names every group they depend on; a dated set's definition is frozen daily, a copy's
/// original is a stored desk close, and so is the set a book's close pins.
pub(crate) fn validate_set_links(
    commit: &ReferenceCommit,
    current: impl FnMut(&MasterKey) -> Result<Option<MasterRecord>, ReferenceError>,
    mut resource: impl FnMut(&MasterKey, Version) -> Result<MasterRecord, ReferenceError>,
) -> Result<(), ReferenceError> {
    let mut resources = AtCommit::new(commit, current);
    for record in &commit.master_records {
        match &record.definition {
            MasterDefinition::MarketDataSet(set) => {
                let selected = set.curve_group_ids();
                for group_id in &selected {
                    let group = resources
                        .curve_group(group_id)?
                        .ok_or(invalid("a market data set's curve group is defined"))?;
                    if group.depends_on.iter().any(|id| !selected.contains(id)) {
                        return Err(invalid(
                            "a market data set selects every group its curve groups depend on",
                        ));
                    }
                }
            }
            MasterDefinition::DatedMarketDataSet(dated) => {
                let purpose = resources.set_purpose(&dated.set_id)?;
                if !purpose.is_some_and(SetPurpose::is_frozen_daily) {
                    return Err(invalid("only a desk close or control set is frozen"));
                }
                if dated.signed_off_by.is_some() {
                    let replaced = resources.replaced(&record.definition.key())?;
                    if !replaced.is_some_and(|held| dated.only_signs_off(&held.definition)) {
                        return Err(invalid(
                            "a sign-off changes nothing else about the frozen set it signs",
                        ));
                    }
                }
                // The desk's values are its own; a control set verifies the desk's.
                if dated.copied_from.is_some() != (purpose == Some(SetPurpose::Control)) {
                    return Err(invalid(
                        "a control set copies a desk close, and no other set does",
                    ));
                }
                let Some(copied) = &dated.copied_from else {
                    continue;
                };
                if resources.set_purpose(&copied.set_id)? != Some(SetPurpose::DeskClose) {
                    return Err(invalid("a control set copies a desk close"));
                }
                resource(&copied.master_key(), copied.version)?;
            }
            MasterDefinition::BookClose(close) => {
                let Some(pin) = &close.market_data_set else {
                    continue;
                };
                if resources.set_purpose(&pin.set_id)? != Some(SetPurpose::DeskClose) {
                    return Err(invalid("a book's close pins a desk close"));
                }
                resource(&pin.master_key(), pin.version)?;
            }
            _ => {}
        }
    }
    Ok(())
}
