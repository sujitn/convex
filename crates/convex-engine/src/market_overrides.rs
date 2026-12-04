//! Market overrides in the Live runtime: the bond levels one market data set overrides.
//!
//! The runtime reads an override when a reference commit writes it, never on a tick. While
//! it is in force its bond is priced from it, whatever its source quotes; at its expiry the
//! source's own quote applies again.
#![forbid(unsafe_code)]

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use convex_core::contracts::{InstrumentId, UtcTimestamp};
use convex_ports::level_pricing::PricingMethod;
use convex_ports::market_data_set::{MarketDataSetId, SetPurpose};
use convex_ports::market_override::{
    AppliedOverride, MarketOverride, MarketOverrideKey, OverrideTarget,
};
use convex_ports::quote_event::{
    DataState, FieldObservation, FieldUpdate, QuoteChange, QuoteEvent, QuoteEventKind, QuoteField,
    QuoteKey, QuoteQuality, QuoteSnapshot,
};
use convex_ports::reference_master::{MasterDefinition, MasterKey, MasterRecord, ReferenceLookup};
use convex_ports::reference_repository::{ReferenceCommand, ReferenceError, ReferenceRepository};
use convex_ports::snapshot::QuoteRequirement;
use tokio::sync::broadcast::{
    error::{RecvError, TryRecvError},
    Receiver,
};

use crate::level_pricing::check_level;
use crate::ReferenceCommitNotice;

/// Check each bond level a command overrides, or proposes to, against the rule its bond is
/// quoted by. A level in another field would hide the bond's quote and price nothing. A
/// control set holds a verified price whatever the rule quotes, so its levels are not checked.
pub(crate) async fn admit_bond_levels(
    command: &ReferenceCommand,
    reference: &dyn ReferenceRepository,
) -> Result<(), ReferenceError> {
    // A desk's marks are all in one set, so it is read once.
    let mut is_control: HashMap<&MarketDataSetId, bool> = HashMap::new();
    for change in &command.master_changes {
        let MasterDefinition::MarketOverride(held) = change.definition.as_committed() else {
            continue;
        };
        let OverrideTarget::BondLevel { instrument_id } = &held.target else {
            continue;
        };
        if !is_control.contains_key(&held.set_id) {
            let set = MasterKey::MarketDataSet(held.set_id.clone());
            let set = reference.get_master(&set).await?;
            let control = matches!(set.map(|set| set.definition),
                Some(MasterDefinition::MarketDataSet(set)) if set.purpose == SetPurpose::Control);
            is_control.insert(&held.set_id, control);
        }
        if is_control[&held.set_id] {
            continue;
        }
        let lookup = ReferenceLookup {
            as_of: held.effective.from,
            known_at: held.effective.from,
        };
        let rule = reference
            .pricing_rule_for_valuation(&instrument_id.clone().into(), lookup)
            .await?;
        let Err(refusal) = check_quoted_level(held, rule.as_ref().map(|rule| &rule.method)) else {
            continue;
        };
        let replaced = MasterKey::MarketOverride(held.override_key());
        let replaced = reference.get_master(&replaced).await?;
        if !held.only_ends_sooner(replaced.as_ref()) {
            return Err(refusal);
        }
    }
    Ok(())
}

/// Check that a bond quoted by `method`, or by its price with none, takes `level`.
fn check_quoted_level(
    level: &MarketOverride,
    method: Option<&PricingMethod>,
) -> Result<(), ReferenceError> {
    let quoted = method.map_or(QuoteField::MidPrice, PricingMethod::quote_field);
    if level.level_field() != Some(quoted) {
        return Err(ReferenceError::InvalidInput(
            "a bond's level is overridden in the unit its pricing rule quotes",
        ));
    }
    if let Some(method) = method.filter(|method| method.is_level()) {
        check_level(method, level.value.value).map_err(|_| {
            ReferenceError::InvalidInput("an overridden level is outside its method's range")
        })?;
    }
    Ok(())
}

/// One bond's overridden level, as the quote it stands in for.
#[derive(Debug, Clone)]
pub(crate) struct LevelOverride {
    /// The override version applied, and its expiry.
    pub(crate) applied: AppliedOverride,
    /// When it was recorded; no snapshot that holds it is earlier.
    pub(crate) recorded_at: UtcTimestamp,
    /// The one field it sets.
    pub(crate) field: QuoteField,
    /// The quote it stands in for.
    pub(crate) image: QuoteSnapshot,
}

impl LevelOverride {
    /// `record`'s override as a manual quote on `key`; none once it has ended by `at`, or
    /// when it is not a bond's level.
    fn in_force(record: &MasterRecord, key: &QuoteKey, at: UtcTimestamp) -> Option<Self> {
        let MasterDefinition::MarketOverride(held) = &record.definition else {
            return None;
        };
        let until = held.effective.until.filter(|until| at < *until)?;
        let field = held.level_field()?;
        let at_ms = record.recorded_at.datetime().timestamp_millis();
        let sequence = record.version.get();
        let observation = FieldObservation {
            value: held.value.clone(),
            source_time_ms: at_ms,
            receive_time_ms: at_ms,
            sequence,
        };
        Some(Self {
            applied: AppliedOverride {
                set_id: held.set_id.clone(),
                version: record.version,
                expires_at: until,
            },
            recorded_at: record.recorded_at,
            field,
            image: QuoteSnapshot {
                watermark: image_event(held, key, field, at_ms, sequence),
                fields: [(field, observation)].into(),
                state: DataState::Manual,
            },
        })
    }
}

fn image_event(
    held: &MarketOverride,
    key: &QuoteKey,
    field: QuoteField,
    at_ms: i64,
    sequence: u64,
) -> QuoteEvent {
    QuoteEvent {
        schema_version: 1,
        key: key.clone(),
        binding_version: None,
        session: held.set_id.as_str().into(),
        sequence,
        source_time_ms: at_ms,
        receive_time_ms: at_ms,
        quality: QuoteQuality::Manual,
        entitled: true,
        entitlement_tags: Vec::new(),
        evidence_reference: None,
        event: QuoteEventKind::Image {
            fields: vec![QuoteChange {
                field,
                update: FieldUpdate::Set(held.value.clone()),
            }],
        },
    }
}

/// The bond levels one set overrides, for the bonds one Live plan quotes.
pub(crate) struct LevelOverrideReader {
    repository: Arc<dyn ReferenceRepository>,
    set_id: MarketDataSetId,
    /// Each bond's quote in the plan.
    quotes: HashMap<InstrumentId, QuoteKey>,
    commits: Receiver<ReferenceCommitNotice>,
}

impl LevelOverrideReader {
    /// Follow `set_id`'s overrides of the bonds `quotes` selects, from `commits` on.
    pub(crate) fn new(
        repository: Arc<dyn ReferenceRepository>,
        set_id: MarketDataSetId,
        quotes: &[QuoteRequirement],
        commits: Receiver<ReferenceCommitNotice>,
    ) -> Self {
        let quotes = quotes
            .iter()
            .filter_map(|quote| {
                let id = InstrumentId::new(quote.key.instrument_id.as_str()).ok()?;
                Some((id, quote.key.clone()))
            })
            .collect();
        Self {
            repository,
            set_id,
            quotes,
            commits,
        }
    }

    /// Every bond followed.
    pub(crate) fn bonds(&self) -> Vec<InstrumentId> {
        self.quotes.keys().cloned().collect()
    }

    /// The bonds whose overrides changed since the last call, waiting for the first: every
    /// bond when notices were missed. Marks made while one was priced are read together.
    pub(crate) async fn changed(&mut self) -> Vec<InstrumentId> {
        loop {
            let mut bonds = match self.commits.recv().await {
                Ok(keys) => self.written(&keys),
                Err(RecvError::Lagged(_)) => return self.bonds(),
                // The engine is being dropped, so nothing more will commit.
                Err(RecvError::Closed) => std::future::pending().await,
            };
            loop {
                match self.commits.try_recv() {
                    Ok(keys) => bonds.extend(self.written(&keys)),
                    Err(TryRecvError::Lagged(_)) => return self.bonds(),
                    Err(TryRecvError::Empty | TryRecvError::Closed) => break,
                }
            }
            if !bonds.is_empty() {
                return bonds.into_iter().collect();
            }
        }
    }

    fn written(&self, keys: &[MasterKey]) -> HashSet<InstrumentId> {
        keys.iter().filter_map(|key| self.bond(key)).collect()
    }

    fn bond(&self, key: &MasterKey) -> Option<InstrumentId> {
        match key {
            MasterKey::MarketOverride(MarketOverrideKey {
                set_id,
                target: OverrideTarget::BondLevel { instrument_id },
            }) if *set_id == self.set_id && self.quotes.contains_key(instrument_id) => {
                Some(instrument_id.clone())
            }
            _ => None,
        }
    }

    /// Each of `bonds`' quote key, with its override in force at `at`, if any.
    pub(crate) async fn read(
        &self,
        bonds: Vec<InstrumentId>,
        at: UtcTimestamp,
    ) -> Result<Vec<(QuoteKey, Option<LevelOverride>)>, ReferenceError> {
        let mut levels = Vec::with_capacity(bonds.len());
        for instrument_id in bonds {
            let Some(quote) = self.quotes.get(&instrument_id) else {
                continue;
            };
            let key = MasterKey::MarketOverride(MarketOverrideKey {
                set_id: self.set_id.clone(),
                target: OverrideTarget::BondLevel { instrument_id },
            });
            let record = self.repository.get_master(&key).await?;
            let held = record.and_then(|record| LevelOverride::in_force(&record, quote, at));
            levels.push((quote.clone(), held));
        }
        Ok(levels)
    }
}
