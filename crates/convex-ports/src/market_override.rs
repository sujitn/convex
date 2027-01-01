//! Market overrides: a value a person sets in place of an observed one, for one market
//! data set, until it expires.
//!
//! A set has one override of each target, so two never conflict: a later version replaces
//! the earlier one, and withdrawing or shortening an override is a version that ends
//! sooner. A desk's mark of a bond's level is an override of that bond in the desk's set.
#![forbid(unsafe_code)]

use convex_core::contracts::{
    CurveId, InstrumentId, ReferenceDataId, SourceId, UtcTimestamp, Version,
};
use serde::{Deserialize, Serialize};

use crate::curve_definition::{AtCommit, CurveDefinition};
use crate::limits::{free_text, lasts_at_most, subject};
use crate::market_data_keys::{MarketDataKey, ObservableDefinition};
use crate::market_data_set::{MarketDataSetId, SetPurpose};
use crate::quote_event::{FieldObservation, QuoteField, QuoteInput, QuoteUnit, QuoteValue};
use crate::reference_master::{
    bond_at_commit, EffectiveInterval, MasterDefinition, MasterKey, MasterRecord,
    ReferenceProvenance,
};
use crate::reference_repository::{ReferenceCommit, ReferenceError, ReferenceRecord};

/// The longest an override lasts, in seconds: thirty days.
pub const MAX_OVERRIDE_SECONDS: i64 = 30 * 24 * 60 * 60;
/// Bytes in an override's note.
pub const MAX_OVERRIDE_NOTE_BYTES: usize = 1024;

/// What an override replaces.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum OverrideTarget {
    /// Every side of one observable, wherever it is read.
    Observation {
        /// The observable.
        market_data_key: MarketDataKey,
    },
    /// One node of one curve; other curves reading the node's key are unchanged.
    CurveNode {
        /// The curve.
        curve_id: CurveId,
        /// The node's label.
        label: ReferenceDataId,
    },
    /// A parallel shift of one curve's zero rates, or of its zero spreads, in basis points.
    CurveShift {
        /// The curve.
        curve_id: CurveId,
    },
    /// One bond's level: its clean price, its yield or its spread, as its unit says.
    BondLevel {
        /// The bond.
        instrument_id: InstrumentId,
    },
}

/// One market data set's override of one target.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MarketOverrideKey {
    /// The set it applies to.
    pub set_id: MarketDataSetId,
    /// What it replaces.
    pub target: OverrideTarget,
}

impl MarketOverrideKey {
    /// The start of the identity of every override in `set_id`, to list them by.
    #[must_use]
    pub fn set_prefix(set_id: &MarketDataSetId) -> String {
        format!("{set_id}|")
    }

    /// The start of the identity of every bond's level in `set_id`, to list them by.
    #[must_use]
    pub fn bond_level_prefix(set_id: &MarketDataSetId) -> String {
        format!("{set_id}|bond_level|")
    }

    /// Its part of a storage key. `|` is outside the token grammar, so its parts cannot
    /// run together.
    pub(crate) fn storage_text(&self) -> String {
        self.parts().join("|")
    }

    /// The identity a curve built from the override records it by.
    #[must_use]
    pub fn input_id(&self) -> String {
        self.parts().join("/")
    }

    fn parts(&self) -> Vec<&str> {
        let set = self.set_id.as_str();
        match &self.target {
            OverrideTarget::Observation { market_data_key } => {
                vec![set, "observation", market_data_key.as_str()]
            }
            OverrideTarget::CurveNode { curve_id, label } => {
                vec![set, "curve_node", curve_id.as_str(), label.as_str()]
            }
            OverrideTarget::CurveShift { curve_id } => {
                vec![set, "curve_shift", curve_id.as_str()]
            }
            OverrideTarget::BondLevel { instrument_id } => {
                vec![set, "bond_level", instrument_id.as_str()]
            }
        }
    }
}

/// The override version a bond was priced from; its target is the bond's level.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppliedOverride {
    /// The set it applies to.
    pub set_id: MarketDataSetId,
    /// Its version.
    pub version: Version,
    /// When it stops applying. Until then its value is current, however long ago it was set.
    pub expires_at: UtcTimestamp,
}

/// The definitions an override's target is checked against.
pub trait TargetDefinitions {
    /// Curve `curve_id`, if it is one of them.
    fn curve(&mut self, curve_id: &CurveId) -> Result<Option<&CurveDefinition>, ReferenceError>;

    /// The observable of `key`, if it is one of them.
    fn observable(
        &mut self,
        key: &MarketDataKey,
    ) -> Result<Option<&ObservableDefinition>, ReferenceError>;
}

/// Why a value was overridden.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OverrideReason {
    /// The desk marks the level itself.
    DeskMark,
    /// The source has stopped updating.
    StaleSource,
    /// The source's value is wrong.
    SourceError,
    /// No source quotes it.
    Unquoted,
    /// Independent price verification found another value.
    PriceVerification,
}

/// A value set in place of an observed one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MarketOverride {
    /// The set it applies to.
    pub set_id: MarketDataSetId,
    /// What it replaces.
    pub target: OverrideTarget,
    /// The value, with its unit.
    pub value: QuoteValue,
    /// Why.
    pub reason: OverrideReason,
    /// More on why, 1 to 1,024 bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// Who proposed this version.
    pub proposed_by: String,
    /// Who approved it: the proposer where its approval policy needs no second subject.
    pub approved_by: String,
    /// The proposal version approved; absent where it committed in one step.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proposal_version: Option<Version>,
    /// From its commit until its required expiry.
    pub effective: EffectiveInterval,
    /// The request that committed it.
    pub provenance: ReferenceProvenance,
}

impl MarketOverride {
    /// Whether the desk marked the level itself.
    #[must_use]
    pub fn is_desk_mark(&self) -> bool {
        self.reason == OverrideReason::DeskMark
    }

    /// Its identity.
    #[must_use]
    pub fn override_key(&self) -> MarketOverrideKey {
        MarketOverrideKey {
            set_id: self.set_id.clone(),
            target: self.target.clone(),
        }
    }

    /// Whether it only ends the override it replaces sooner. That is allowed even where what
    /// it replaces has changed since, and would now refuse the value.
    #[must_use]
    pub fn only_ends_sooner(&self, replaced: Option<&MasterRecord>) -> bool {
        matches!(replaced.map(|record| &record.definition),
            Some(MasterDefinition::MarketOverride(earlier))
                if self.value == earlier.value && self.effective.until <= earlier.effective.until)
    }

    /// Validate the override on its own: what its request states ([`Self::validate_request`])
    /// and its subjects.
    pub fn validate(&self) -> Result<(), ReferenceError> {
        self.validate_request()?;
        subject(&self.proposed_by)?;
        subject(&self.approved_by)?;
        if self.proposal_version.is_none() && self.approved_by != self.proposed_by {
            return Err(invalid(
                "an override committed in one step is approved by its proposer",
            ));
        }
        Ok(())
    }

    /// Validate what a request for it states: its expiry, its note and its target.
    pub fn validate_request(&self) -> Result<(), ReferenceError> {
        let Some(until) = self.effective.until else {
            return Err(invalid("an override has an expiry"));
        };
        if !lasts_at_most(self.effective.from, until, MAX_OVERRIDE_SECONDS) {
            return Err(invalid(
                "an override expires after it is set, and at most thirty days after",
            ));
        }
        if self
            .note
            .as_ref()
            .is_some_and(|note| !free_text(note, MAX_OVERRIDE_NOTE_BYTES))
        {
            return Err(invalid("an override's note is 1 to 1,024 bytes of text"));
        }
        self.validate_target()
    }

    /// Validate what it replaces on its own: how long its name is and, for a bond's level or a
    /// curve's shift, its value's unit.
    fn validate_target(&self) -> Result<(), ReferenceError> {
        match &self.target {
            OverrideTarget::BondLevel { .. } if self.level_field().is_none() => Err(invalid(
                "a bond's level is a price per 100, a decimal yield or basis points",
            )),
            OverrideTarget::CurveShift { .. }
                if self.value.unit != QuoteUnit::SpreadBasisPoints =>
            {
                Err(invalid("a curve shift is in basis points"))
            }
            OverrideTarget::BondLevel { .. } => Ok(()),
            _ if SourceId::new(self.override_key().input_id()).is_err() => Err(invalid(
                "an override's set and target have at most 128 characters together",
            )),
            _ => Ok(()),
        }
    }

    /// Check that the observable or curve it replaces is one of `definitions`, and takes its
    /// value. A bond's level replaces neither.
    pub fn check_curve_target(
        &self,
        definitions: &mut impl TargetDefinitions,
    ) -> Result<(), ReferenceError> {
        match &self.target {
            OverrideTarget::Observation { market_data_key } => {
                let observable = definitions
                    .observable(market_data_key)?
                    .ok_or(invalid("an overridden observation has a definition"))?;
                self.check_unit(observable)
            }
            OverrideTarget::CurveNode { curve_id, label } => {
                let key = definitions
                    .curve(curve_id)?
                    .ok_or(invalid("an overridden node's curve is defined"))?
                    .nodes
                    .iter()
                    .find(|node| node.label == *label)
                    .map(|node| node.market_data_key.clone())
                    .ok_or(invalid("an overridden node is one of its curve's"))?;
                let observable = definitions
                    .observable(&key)?
                    .ok_or(invalid("a node's key has an observable definition"))?;
                self.check_unit(observable)
            }
            OverrideTarget::CurveShift { curve_id } => {
                let curve = definitions
                    .curve(curve_id)?
                    .ok_or(invalid("a shifted curve is defined"))?;
                let keys: Vec<_> = curve
                    .nodes
                    .iter()
                    .map(|node| node.market_data_key.clone())
                    .collect();
                let mut is_shiftable = !keys.is_empty();
                for key in &keys {
                    is_shiftable = is_shiftable
                        && definitions
                            .observable(key)?
                            .is_some_and(|observable| observable.kind.takes_parallel_shift());
                }
                if is_shiftable {
                    return Ok(());
                }
                Err(invalid(
                    "a shifted curve is supplied as zero rates or zero spreads",
                ))
            }
            OverrideTarget::BondLevel { .. } => Err(invalid("a bond's level is on no curve")),
        }
    }

    fn check_unit(&self, observable: &ObservableDefinition) -> Result<(), ReferenceError> {
        if self.value.unit == observable.unit {
            Ok(())
        } else {
            Err(invalid("an override is in its observable's unit"))
        }
    }

    /// The bond quote field a bond's level replaces; none for another target or unit.
    #[must_use]
    pub fn level_field(&self) -> Option<QuoteField> {
        if !matches!(self.target, OverrideTarget::BondLevel { .. }) {
            return None;
        }
        match self.value.unit {
            QuoteUnit::PricePer100 => Some(QuoteField::MidPrice),
            QuoteUnit::YieldDecimal => Some(QuoteField::MidYield),
            QuoteUnit::SpreadBasisPoints => Some(QuoteField::MidSpread),
            _ => None,
        }
    }

    /// The manual quote `version` of a bond's level stands in with, set at `set_at`; none for
    /// another target or unit.
    #[must_use]
    pub fn level_quote(&self, version: Version, set_at: UtcTimestamp) -> Option<QuoteInput> {
        let set_at_ms = set_at.datetime().timestamp_millis();
        Some(QuoteInput {
            field: self.level_field()?,
            observation: FieldObservation {
                value: self.value.clone(),
                source_time_ms: set_at_ms,
                receive_time_ms: set_at_ms,
                sequence: version.get(),
            },
            market_override: Some(AppliedOverride {
                set_id: self.set_id.clone(),
                version,
                expires_at: self.effective.until?,
            }),
        })
    }
}

fn invalid(reason: &'static str) -> ReferenceError {
    ReferenceError::InvalidInput(reason)
}

/// Check each override against what it names, at commit: its set takes overrides, its
/// target exists, and a value replacing an observation has that observable's unit.
pub(crate) fn validate_override_links(
    commit: &ReferenceCommit,
    current: impl FnMut(&MasterKey) -> Result<Option<MasterRecord>, ReferenceError>,
    bond_current: &mut impl FnMut(
        &convex_core::ids::InstrumentId,
    ) -> Result<Option<ReferenceRecord>, ReferenceError>,
) -> Result<(), ReferenceError> {
    let mut resources = AtCommit::new(commit, current);
    for record in &commit.master_records {
        let MasterDefinition::MarketOverride(value) = record.definition.as_committed() else {
            continue;
        };
        let purpose = resources
            .set_purpose(&value.set_id)?
            .filter(|purpose| *purpose != SetPurpose::Scenario)
            .ok_or_else(|| invalid("an override names a defined set that takes overrides"))?;
        // A mark commits under its own approval rule, so it is nothing but a mark.
        let is_markable = purpose != SetPurpose::Control
            && matches!(value.target, OverrideTarget::BondLevel { .. });
        if value.is_desk_mark() && !is_markable {
            return Err(invalid("the desk marks bonds' levels in its own sets"));
        }
        match check_target(value, commit, &mut resources, bond_current) {
            Err(ReferenceError::InvalidInput(reason)) => {
                let replaced =
                    resources.replaced(&MasterKey::MarketOverride(value.override_key()))?;
                if !value.only_ends_sooner(replaced.as_ref()) {
                    return Err(invalid(reason));
                }
            }
            checked => checked?,
        }
    }
    Ok(())
}

/// Check that what `value` replaces exists and takes its value.
fn check_target(
    value: &MarketOverride,
    commit: &ReferenceCommit,
    resources: &mut AtCommit<
        '_,
        impl FnMut(&MasterKey) -> Result<Option<MasterRecord>, ReferenceError>,
    >,
    bond_current: &mut impl FnMut(
        &convex_core::ids::InstrumentId,
    ) -> Result<Option<ReferenceRecord>, ReferenceError>,
) -> Result<(), ReferenceError> {
    match &value.target {
        OverrideTarget::BondLevel { instrument_id } => {
            let id = instrument_id.clone().into();
            bond_at_commit(commit, &id, bond_current)?
                .map(|_| ())
                .ok_or(invalid("an overridden bond is defined"))
        }
        _ => value.check_curve_target(resources),
    }
}
