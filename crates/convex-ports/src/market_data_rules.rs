//! Market data rules: how old an observation may be before it is stale, and the sources a set
//! falls back through.
//!
//! A rule selects observations by observable, by source, by both, or by neither, which selects
//! every observation. Each selector has one rule, so two rules never compete for one
//! observation: the most specific rule selecting it applies. That is the rule for its
//! observable and source, else its observable's, else its source's, else the rule for every
//! observation.
#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use convex_core::contracts::{SourceId, UtcTimestamp};
use serde::{Deserialize, Serialize};

use crate::curve_definition::AtCommit;
use crate::market_data_keys::{MarketDataKey, ObservationKey};
use crate::market_data_set::ResolvedObservation;
use crate::market_override::TargetDefinitions;
use crate::reference_master::{
    EffectiveInterval, MasterDefinition, MasterKey, MasterRecord, ReferenceProvenance,
};
use crate::reference_repository::{ReferenceCommit, ReferenceError};
use crate::TraitError;

/// Longest age limit a rule sets, in milliseconds: one day, the limit where no rule applies.
pub const MAX_RULE_AGE_MS: i64 = 86_400_000;
/// Most rules stored, ended ones included. Each read of observations reads every rule, so a
/// commit that would store more is refused.
pub const MAX_MARKET_DATA_RULES: usize = 4_096;
/// Most sources one fallback chain names.
pub const MAX_FALLBACK_SOURCES: usize = 8;

/// The observations a rule applies to.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuleSelector {
    /// One observable; every observable where absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub market_data_key: Option<MarketDataKey>,
    /// One source; every source where absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<SourceId>,
}

impl RuleSelector {
    /// Its part of a storage key. `*` and `|` are outside the token grammar, so `*` names no
    /// observable or source and the parts cannot run together.
    pub(crate) fn storage_text(&self) -> String {
        let key = self
            .market_data_key
            .as_ref()
            .map_or("*", MarketDataKey::as_str);
        let source = self.source.as_ref().map_or("*", SourceId::as_str);
        format!("{key}|{source}")
    }

    /// The selectors that select `key`, most specific first.
    fn selecting(key: &ObservationKey) -> [Self; 4] {
        let selector = |market_data_key: bool, source: bool| Self {
            market_data_key: market_data_key.then(|| key.market_data_key.clone()),
            source: source.then(|| key.source.clone()),
        };
        [
            selector(true, true),
            selector(true, false),
            selector(false, true),
            selector(false, false),
        ]
    }
}

/// The rule one selector's observations are held to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MarketDataRule {
    /// The observations it applies to.
    pub selector: RuleSelector,
    /// How old a value may be, by its source time and its receipt, before it is stale:
    /// 1 to 86,400,000 milliseconds.
    pub max_age_ms: i64,
    /// Economic validity.
    pub effective: EffectiveInterval,
    /// Source evidence.
    pub provenance: ReferenceProvenance,
}

impl MarketDataRule {
    /// Validate the rule on its own: its age limit is at most a day.
    pub fn validate(&self) -> Result<(), ReferenceError> {
        if !(1..=MAX_RULE_AGE_MS).contains(&self.max_age_ms) {
            return Err(invalid(
                "a rule's age limit is 1 to 86,400,000 milliseconds",
            ));
        }
        Ok(())
    }
}

/// The age limits of the rules in force at one instant, by selector.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RulesInForce {
    max_ages_ms: BTreeMap<RuleSelector, i64>,
}

impl FromIterator<MarketDataRule> for RulesInForce {
    fn from_iter<I: IntoIterator<Item = MarketDataRule>>(rules: I) -> Self {
        let max_ages_ms = rules
            .into_iter()
            .map(|rule| (rule.selector, rule.max_age_ms))
            .collect();
        Self { max_ages_ms }
    }
}

impl RulesInForce {
    /// How old `key`'s values may be before they are stale: the limit of the most specific
    /// rule selecting them, else [`MAX_RULE_AGE_MS`].
    #[must_use]
    pub fn max_age_ms(&self, key: &ObservationKey) -> i64 {
        if self.max_ages_ms.is_empty() {
            return MAX_RULE_AGE_MS;
        }
        RuleSelector::selecting(key)
            .iter()
            .find_map(|selector| self.max_ages_ms.get(selector).copied())
            .unwrap_or(MAX_RULE_AGE_MS)
    }

    /// Keep only the rules whose selector `keep` accepts.
    pub fn retain(&mut self, mut keep: impl FnMut(&RuleSelector) -> bool) {
        self.max_ages_ms.retain(|selector, _| keep(selector));
    }
}

/// The sources a set reads an observable from, in order of preference.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FallbackPolicy {
    /// 1 to 8 sources, each named once. The first holding a value that is not stale is read.
    pub sources: Vec<SourceId>,
    /// What an observable takes when no source holds a value that is not stale.
    pub when_exhausted: FallbackExhaustion,
}

impl FallbackPolicy {
    /// Validate the chain: 1 to 8 sources, each named once.
    pub fn validate(&self) -> Result<(), ReferenceError> {
        if self.sources.is_empty() || self.sources.len() > MAX_FALLBACK_SOURCES {
            return Err(invalid("a fallback chain names 1 to 8 sources"));
        }
        if self.sources.iter().collect::<BTreeSet<_>>().len() != self.sources.len() {
            return Err(invalid("a fallback chain names each source once"));
        }
        Ok(())
    }
}

/// What an observable takes when every source in its chain is stale or holds nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FallbackExhaustion {
    /// No value: the observable is missing.
    LeaveMissing,
    /// The stale value of the first source holding one, marked stale.
    TakeStale,
}

/// Check each rule against what it names, at commit: a rule for one observable names one that
/// is defined and whose values arrive as observations.
pub(crate) fn validate_rule_links(
    commit: &ReferenceCommit,
    current: impl FnMut(&MasterKey) -> Result<Option<MasterRecord>, ReferenceError>,
) -> Result<(), ReferenceError> {
    let mut resources = AtCommit::new(commit, current);
    for record in &commit.master_records {
        let MasterDefinition::MarketDataRule(rule) = &record.definition else {
            continue;
        };
        let Some(key) = &rule.selector.market_data_key else {
            continue;
        };
        let observable = resources
            .observable(key)?
            .ok_or(invalid("a rule's observable is defined"))?;
        // A bond's quotes and a fixing have their own freshness limits.
        if !observable.kind.is_observed() {
            return Err(invalid(
                "a rule applies to an observable whose values arrive as observations",
            ));
        }
    }
    Ok(())
}

fn invalid(reason: &'static str) -> ReferenceError {
    ReferenceError::InvalidInput(reason)
}

/// What fallback chains read at one instant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChainValues {
    /// The instant each value was aged at. No value read was received after it.
    pub read_at: UtcTimestamp,
    /// Each key's value, where its chain gave one.
    pub observations: BTreeMap<MarketDataKey, ResolvedObservation>,
    /// The keys whose chain gave none.
    pub missing: BTreeSet<MarketDataKey>,
    /// The first instant each value read goes stale under its rule: when any one of its
    /// fields is older than the rule allows. A value read stale has its own past instant.
    pub stale_at: BTreeMap<MarketDataKey, UtcTimestamp>,
}

/// The observables whose held values changed, in one admitted batch.
pub type ObservationNotice = Arc<[MarketDataKey]>;

/// The observations held in memory: each source's last value of each observable. Curves
/// built from definitions read their values here.
pub trait ObservationSource: Send + Sync {
    /// Each key's value through its chain in `chains`, each source's aged by its rule in
    /// `rules`, all at one instant, so no value read was received after it.
    fn read_chains(
        &self,
        chains: &BTreeMap<MarketDataKey, FallbackPolicy>,
        rules: &RulesInForce,
    ) -> Result<ChainValues, TraitError>;

    /// A notice of each batch that changes a held value, from now on. A receiver that falls
    /// behind is told it lagged, and must read every key again.
    fn subscribe(&self) -> tokio::sync::broadcast::Receiver<ObservationNotice>;
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use convex_core::contracts::UtcTimestamp;

    const KEY: &str = "curve_value:D.OIS/zero_rate:t5";

    fn rule(
        market_data_key: Option<&str>,
        source: Option<&str>,
        max_age_ms: i64,
    ) -> MarketDataRule {
        MarketDataRule {
            selector: RuleSelector {
                market_data_key: market_data_key.map(|key| MarketDataKey::new(key).unwrap()),
                source: source.map(|source| SourceId::new(source).unwrap()),
            },
            max_age_ms,
            effective: EffectiveInterval {
                from: UtcTimestamp::parse("2026-01-01T00:00:00Z").unwrap(),
                until: None,
            },
            provenance: ReferenceProvenance {
                source: SourceId::new("fixture").unwrap(),
                evidence_reference: "fixture".into(),
            },
        }
    }

    fn observation(source: &str) -> ObservationKey {
        ObservationKey {
            market_data_key: MarketDataKey::new(KEY).unwrap(),
            source: SourceId::new(source).unwrap(),
        }
    }

    #[test]
    fn the_most_specific_rule_applies() {
        let age = |rules: &[MarketDataRule], source: &str| {
            let rules: RulesInForce = rules.iter().cloned().collect();
            rules.max_age_ms(&observation(source))
        };
        assert_eq!(age(&[], "feed"), MAX_RULE_AGE_MS);
        let mut rules = vec![rule(None, None, 4_000)];
        assert_eq!(age(&rules, "feed"), 4_000);
        rules.push(rule(None, Some("feed"), 3_000));
        assert_eq!(age(&rules, "feed"), 3_000);
        // An observable's rule applies before its source's, and may be looser.
        rules.push(rule(Some(KEY), None, 2_000));
        rules.push(rule(None, Some("other"), 1_000));
        assert_eq!(age(&rules, "feed"), 2_000);
        assert_eq!(age(&rules, "other"), 2_000);
        rules.push(rule(Some(KEY), Some("feed"), 5_000));
        assert_eq!(age(&rules, "feed"), 5_000);
        assert_eq!(age(&rules, "other"), 2_000);
    }

    #[test]
    fn a_fallback_chain_names_one_to_eight_sources_once() {
        let chain = |sources: &[&str]| FallbackPolicy {
            sources: sources.iter().map(|s| SourceId::new(*s).unwrap()).collect(),
            when_exhausted: FallbackExhaustion::LeaveMissing,
        };
        assert!(chain(&["a"]).validate().is_ok());
        assert!(chain(&["a", "b", "c", "d", "e", "f", "g", "h"])
            .validate()
            .is_ok());
        for refused in [
            &[][..],
            &["a", "a"],
            &["a", "b", "c", "d", "e", "f", "g", "h", "i"],
        ] {
            assert!(chain(refused).validate().is_err(), "{refused:?}");
        }
    }

    #[test]
    fn a_selector_is_stored_with_a_wildcard_for_each_part_it_leaves_out() {
        assert_eq!(rule(None, None, 1).selector.storage_text(), "*|*");
        assert_eq!(
            rule(Some(KEY), Some("feed"), 1).selector.storage_text(),
            format!("{KEY}|feed")
        );
    }
}
