//! Frozen market data sets: the values one is frozen with, and the curves built from it.
//!
//! A desk close set holds what the Live runtime's results read, so the levels behind a book's
//! close can be read back. A control set copies a desk close and puts its own overrides in
//! place of the desk's levels. A frozen set's values never change and its definitions are
//! read as they were known when it was frozen, so a build from one version always gives the
//! same curves.
#![forbid(unsafe_code)]
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use convex_core::contracts::CurveId;
use convex_core::contracts::{
    DataQuality, ExactDecimal, InstrumentId, ModelId, ReferenceDataId, SourceId, UtcTimestamp,
    Version,
};
use convex_core::Date;
use convex_ports::config::UpdateFrequency;
use convex_ports::curve_definition::{CurveForm, CurveGroupDefinition};
use convex_ports::fixing::{FixingKey, FixingRepository, PublishedFixing};
use convex_ports::market_data_keys::{
    MarketDataKey, ObservableDefinition, ObservationKey, ObservationSide,
};
use convex_ports::market_data_rules::{
    FallbackExhaustion, FallbackPolicy, RuleSelector, RulesInForce, MAX_MARKET_DATA_RULES,
};
use convex_ports::market_data_set::{
    DatedMarketDataSet, FrozenLevel, MarketDataSetDefinition, MarketDataSetId, MarketDataSetImage,
    OverrideVersion, ResolvedObservation,
};
use convex_ports::market_override::{MarketOverrideKey, OverrideTarget};
use convex_ports::quote_event::{DataState, QuoteSnapshot};
use convex_ports::reference_master::{
    select_master_at, ConventionSettings, LegRate, MasterDefinition, MasterKey, MasterKind,
    MasterRecord, ReferenceLookup,
};
use convex_ports::reference_repository::{
    ReferenceCommand, ReferenceError, ReferenceRepository, MAX_REFERENCE_PAGE,
};
use convex_ports::runtime::PublishedValuation;
use convex_ports::TraitError;

use crate::curve_instances::{
    level_keys, prepare_curve_instances, CurveBuild, CurveInstanceError, DefinitionVersion,
    InstanceRequest, InstanceStamp, ObservationOrigin, PreparedCurves, ResolvedObservations,
};
use crate::runtime::IO_BUDGET;
use crate::snapshot::as_of_date;

/// The construction revision recorded with each curve built from definitions.
const DEFINED_CURVES_MODEL: &str = "curve-definitions-v1";
/// The freshness budget of a curve built from definitions: one day.
const DEFINED_CURVES_MAX_AGE_MS: i64 = 86_400_000;

/// The stamp of the curves `set_id`'s groups build at `version`, recorded at `recorded_at`
/// under `label`; none where the set ID is not a source token.
pub(crate) fn defined_curves_stamp(
    set_id: &MarketDataSetId,
    label: String,
    version: Version,
    recorded_at: UtcTimestamp,
) -> Option<InstanceStamp> {
    Some(InstanceStamp {
        label,
        version,
        recorded_at,
        source: SourceId::new(set_id.as_str()).ok()?,
        model_id: ModelId::new(DEFINED_CURVES_MODEL).ok()?,
        max_age_ms: DEFINED_CURVES_MAX_AGE_MS,
    })
}

/// Each resource a group's observables read: conventions and rate indices at their pinned
/// versions, and each calendar, inflation index and index level at the version in effect.
pub type GroupReferences = BTreeMap<(MasterKey, Version), MasterDefinition>;

/// One curve group in force at one lookup, with its curves and what they read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupInForce {
    group: CurveGroupDefinition,
    version: Version,
    definitions: Vec<DefinitionVersion>,
    observables: BTreeMap<MarketDataKey, ObservableDefinition>,
}

#[cfg(test)]
impl GroupInForce {
    /// Group `group` of `definitions`, each at version 1, whose curves read no observable.
    #[allow(clippy::unwrap_used)]
    pub(crate) fn of(
        group: CurveGroupDefinition,
        definitions: Vec<convex_ports::curve_definition::CurveDefinition>,
    ) -> Self {
        let version = Version::FIRST;
        Self {
            group,
            version,
            definitions: definitions
                .into_iter()
                .map(|definition| DefinitionVersion {
                    version,
                    definition,
                })
                .collect(),
            observables: BTreeMap::new(),
        }
    }
}

impl GroupInForce {
    /// Read `group_id` at `lookup`; none where the group, one of its curves or one of their
    /// observables is not in force.
    pub async fn read(
        reference: &dyn ReferenceRepository,
        group_id: &ReferenceDataId,
        lookup: ReferenceLookup,
    ) -> Result<Option<Self>, ReferenceError> {
        let key = MasterKey::CurveGroup(group_id.clone());
        let Some(record) = reference.get_master_at(&key, lookup).await? else {
            return Ok(None);
        };
        let MasterDefinition::CurveGroup(group) = record.definition else {
            return Ok(None);
        };
        let mut definitions = Vec::with_capacity(group.curves.len());
        let mut observables = BTreeMap::new();
        for curve_id in &group.curves {
            let key = MasterKey::CurveDefinition(curve_id.clone());
            let Some(curve) = reference.get_master_at(&key, lookup).await? else {
                return Ok(None);
            };
            let MasterDefinition::CurveDefinition(definition) = curve.definition else {
                return Ok(None);
            };
            for node in &definition.nodes {
                if observables.contains_key(&node.market_data_key) {
                    continue;
                }
                let key = MasterKey::Observable(node.market_data_key.clone());
                let record = reference.get_master_at(&key, lookup).await?;
                let Some(MasterDefinition::Observable(observable)) =
                    record.map(|record| record.definition)
                else {
                    return Ok(None);
                };
                observables.insert(node.market_data_key.clone(), *observable);
            }
            definitions.push(DefinitionVersion {
                version: curve.version,
                definition: *definition,
            });
        }
        Ok(Some(Self {
            group: *group,
            version: record.version,
            definitions,
            observables,
        }))
    }

    /// The keys its curves read whose values arrive as observations.
    pub fn observed_keys(&self) -> impl Iterator<Item = &MarketDataKey> {
        self.observables
            .iter()
            .filter(|(_, observable)| observable.kind.is_observed())
            .map(|(key, _)| key)
    }

    /// Whether one of its curves reads `key`.
    pub fn reads(&self, key: &MarketDataKey) -> bool {
        self.observables.contains_key(key)
    }

    /// Its curves.
    pub fn curve_ids(&self) -> &[CurveId] {
        &self.group.curves
    }

    /// When the Live runtime builds it again.
    pub fn rebuild(&self) -> &UpdateFrequency {
        &self.group.rebuild
    }

    /// Whether one of its curves is calibrated, so a build fits it.
    pub fn is_calibrated(&self) -> bool {
        self.definitions
            .iter()
            .any(|curve| curve.definition.form == CurveForm::Calibrated)
    }

    /// The build of its curves from `observations` at `as_of`, starting on
    /// `reference_date`, with `overrides` applied.
    pub(crate) fn request<'a>(
        &'a self,
        references: &'a GroupReferences,
        observations: &'a ResolvedObservations,
        overrides: &'a BTreeMap<OverrideTarget, OverrideVersion>,
        reference_date: Date,
        as_of: UtcTimestamp,
        stamp: &'a InstanceStamp,
    ) -> InstanceRequest<'a> {
        InstanceRequest {
            group: Some((&self.group, self.version)),
            definitions: &self.definitions,
            observables: &self.observables,
            observations,
            overrides,
            references,
            reference_date,
            as_of,
            stamp,
        }
    }

    /// Every convention its observables pin, with the rate indices each pins and the
    /// calendars and inflation index each names: an exact version as pinned, an id at the
    /// version in force at `lookup`, the group's own. With an inflation index come the
    /// levels in effect that a curve starting on `reference_date` may read. What is named by
    /// id and in force at no version is not read, so the build that needs it refuses.
    pub async fn references(
        &self,
        reference: &dyn ReferenceRepository,
        lookup: ReferenceLookup,
        reference_date: Date,
    ) -> Result<GroupReferences, ReferenceError> {
        let mut read = BTreeMap::new();
        let mut in_force = BTreeSet::new();
        let mut pinned: Vec<(MasterKey, Version)> = self
            .observables
            .values()
            .filter_map(|observable| observable.convention.as_ref())
            .map(|pin| (MasterKey::Convention(pin.id.clone()), pin.version))
            .collect();
        while let Some((key, version)) = pinned.pop() {
            if read.contains_key(&(key.clone(), version)) {
                continue;
            }
            let record = reference.get_master_version(&key, version).await?.ok_or(
                ReferenceError::InvalidInput("missing pinned reference resource"),
            )?;
            if let MasterDefinition::Convention(convention) = &record.definition {
                match &convention.settings {
                    ConventionSettings::Rates(rates) => {
                        for leg in &rates.legs {
                            if let LegRate::Floating { rate_index } = &leg.rate {
                                let key = MasterKey::RateIndex(rate_index.id.clone());
                                pinned.push((key, rate_index.version));
                            }
                        }
                    }
                    ConventionSettings::InflationSwap(swap) => {
                        in_force.insert(MasterKey::InflationIndex(swap.index_id.clone()));
                        in_force.extend(level_keys(swap, reference_date, lookup.as_of));
                    }
                    ConventionSettings::Fx(_) | ConventionSettings::Bond(_) => {}
                }
            }
            let calendar_ids = record.definition.calendar_ids().into_iter().cloned();
            in_force.extend(calendar_ids.map(MasterKey::Calendar));
            read.insert((key, version), record.definition);
        }
        for key in in_force {
            if let Some(record) = reference.get_master_at(&key, lookup).await? {
                read.insert((key, record.version), record.definition);
            }
        }
        Ok(read)
    }
}

/// What a set reads its observations through at one instant: each curve group it selects
/// that is in force, each key's fallback chain, and the rules each value is aged by.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChainSelection {
    /// The selected curve groups in force.
    pub groups: BTreeMap<ReferenceDataId, GroupInForce>,
    /// The selected curve groups not in force.
    pub groups_not_in_force: BTreeSet<ReferenceDataId>,
    /// Each observed key's fallback chain.
    pub chains: BTreeMap<MarketDataKey, FallbackPolicy>,
    /// The keys two curve groups select through different chains. No chain reads them.
    pub conflicting: BTreeSet<MarketDataKey>,
    /// The rules each value is aged by.
    pub rules: RulesInForce,
}

impl ChainSelection {
    /// What `set` selects at `at`.
    pub async fn read(
        reference: &dyn ReferenceRepository,
        set: &MarketDataSetDefinition,
        at: UtcTimestamp,
    ) -> Result<Self, ReferenceError> {
        let lookup = ReferenceLookup {
            as_of: at,
            known_at: at,
        };
        let mut groups = BTreeMap::new();
        let mut groups_not_in_force = BTreeSet::new();
        let mut chains = BTreeMap::new();
        let mut conflicting = BTreeSet::new();
        for selector in &set.observations {
            let group_id = &selector.curve_group_id;
            let Some(group) = GroupInForce::read(reference, group_id, lookup).await? else {
                groups_not_in_force.insert(group_id.clone());
                continue;
            };
            for key in group.observed_keys() {
                let other = chains.insert(key.clone(), selector.fallback.clone());
                if other.is_some_and(|other| other != selector.fallback) {
                    conflicting.insert(key.clone());
                }
            }
            groups.insert(group_id.clone(), group);
        }
        chains.retain(|key, _| !conflicting.contains(key));
        // A rule for an observable or a source no chain reads ages no value read.
        let mut rules = rules_in_force(reference, at).await?;
        rules.retain(|selector| is_aged_by(&chains, selector));
        Ok(Self {
            groups,
            groups_not_in_force,
            chains,
            conflicting,
            rules,
        })
    }

    /// Whether a rule under `selector` can age a value a chain reads.
    pub fn is_aged_by(&self, selector: &RuleSelector) -> bool {
        is_aged_by(&self.chains, selector)
    }

    /// Whether an override of `target` moves a value a group in force reads: an observable
    /// one of its curves reads, or one of its curves. A bond's level is the runtime's quote,
    /// not a curve's input.
    pub fn is_moved_by(&self, target: &OverrideTarget) -> bool {
        match target {
            OverrideTarget::Observation { market_data_key } => self.reads(market_data_key),
            OverrideTarget::CurveNode { curve_id, .. }
            | OverrideTarget::CurveShift { curve_id } => self.builds(curve_id),
            OverrideTarget::BondLevel { .. } => false,
        }
    }

    /// Whether a curve of a group in force reads `key`.
    pub fn reads(&self, key: &MarketDataKey) -> bool {
        self.groups.values().any(|group| group.reads(key))
    }

    /// Whether a group in force builds `curve_id`.
    pub fn builds(&self, curve_id: &CurveId) -> bool {
        self.groups
            .values()
            .any(|group| group.curve_ids().contains(curve_id))
    }
}

/// Whether a rule under `selector` can age a value one of `chains` reads: one of the
/// observable's own sources, or a source some chain reads.
fn is_aged_by(chains: &BTreeMap<MarketDataKey, FallbackPolicy>, selector: &RuleSelector) -> bool {
    let is_source = |chain: &FallbackPolicy| {
        selector
            .source
            .as_ref()
            .is_none_or(|source| chain.sources.contains(source))
    };
    match &selector.market_data_key {
        Some(key) => chains.get(key).is_some_and(is_source),
        None => selector.source.is_none() || chains.values().any(is_source),
    }
}

/// Every current record of `kind` whose identity starts with `prefix`.
pub async fn records_under(
    reference: &dyn ReferenceRepository,
    kind: MasterKind,
    prefix: &str,
) -> Result<Vec<MasterRecord>, ReferenceError> {
    let mut records = Vec::new();
    let mut after = prefix.to_owned();
    loop {
        let page = reference
            .list_masters(kind, Some(&after), MAX_REFERENCE_PAGE)
            .await?;
        let full = page.len() == MAX_REFERENCE_PAGE;
        for record in page {
            let identity = record.definition.key().page_cursor();
            match identity.filter(|identity| identity.starts_with(prefix)) {
                Some(identity) => after = identity,
                None => return Ok(records),
            }
            records.push(record);
        }
        if !full {
            return Ok(records);
        }
    }
}

/// Every override in force at `at` whose identity starts with `prefix`.
pub async fn override_records_in_force(
    reference: &dyn ReferenceRepository,
    prefix: &str,
    at: UtcTimestamp,
) -> Result<Vec<MasterRecord>, ReferenceError> {
    let mut records = records_under(reference, MasterKind::MarketOverride, prefix).await?;
    records.retain(|record| {
        matches!(&record.definition, MasterDefinition::MarketOverride(held)
            if !held.effective.has_ended_by(at))
    });
    Ok(records)
}

/// The market data rules in force at `at`.
pub async fn rules_in_force(
    reference: &dyn ReferenceRepository,
    at: UtcTimestamp,
) -> Result<RulesInForce, ReferenceError> {
    let lookup = ReferenceLookup {
        as_of: at,
        known_at: at,
    };
    let mut rules = Vec::new();
    for record in records_under(reference, MasterKind::MarketDataRule, "").await? {
        // Where the newest version is not yet known or started, an earlier one may be in force.
        let record = if record.is_selectable_at(lookup) {
            select_master_at([record], lookup)?
        } else {
            reference
                .get_master_at(&record.definition.key(), lookup)
                .await?
        };
        if let Some(MasterDefinition::MarketDataRule(rule)) = record.map(|record| record.definition)
        {
            rules.push(*rule);
        }
    }
    Ok(rules.into_iter().collect())
}

/// Every override of `set_id` that has not ended by `at`, in target order.
pub async fn overrides_in_force(
    reference: &dyn ReferenceRepository,
    set_id: &MarketDataSetId,
    at: UtcTimestamp,
) -> Result<Vec<OverrideVersion>, ReferenceError> {
    let prefix = MarketOverrideKey::set_prefix(set_id);
    let records = override_records_in_force(reference, &prefix, at).await?;
    let mut overrides: Vec<OverrideVersion> = records
        .into_iter()
        .filter_map(|record| match record.definition {
            MasterDefinition::MarketOverride(definition) => Some(OverrideVersion {
                version: record.version,
                definition: *definition,
            }),
            _ => None,
        })
        .collect();
    overrides.sort_by(|a, b| a.definition.target.cmp(&b.definition.target));
    Ok(overrides)
}

/// Each bond's level as its Live result read it, whatever came of the valuation. A bond whose
/// result read no quote has none.
pub fn levels_read(
    results: &[Arc<PublishedValuation>],
    sources: &BTreeMap<String, SourceId>,
) -> BTreeMap<InstrumentId, FrozenLevel> {
    results
        .iter()
        .filter_map(|published| {
            let quote = published.quote_input.clone()?;
            let convex_core::contracts::ValuationSubject::InstrumentVersion {
                instrument_id, ..
            } = &published.result.provenance().subject
            else {
                return None;
            };
            let level = FrozenLevel {
                source: sources.get(instrument_id.as_str()).cloned(),
                quote,
            };
            Some((instrument_id.clone(), level))
        })
        .collect()
}

/// One source's observation as a set holds it; none where its source holds no usable value.
pub fn resolve_observation(held: &QuoteSnapshot<ObservationKey>) -> Option<ResolvedObservation> {
    let quality = match held.state {
        DataState::Live => DataQuality::Valid,
        DataState::Delayed => DataQuality::Delayed,
        DataState::Indicative | DataState::Manual => DataQuality::Indicative,
        DataState::Stale => DataQuality::Stale,
        DataState::AwaitingImage
        | DataState::Gap
        | DataState::Invalid
        | DataState::Closed
        | DataState::Unauthorized
        | DataState::Incomplete => return None,
    };
    let side = |side: ObservationSide| {
        held.fields
            .get(&side)
            .map(|read| ExactDecimal::new(read.value.value))
    };
    let latest = held
        .fields
        .values()
        .max_by_key(|read| read.source_time_ms)?;
    let source_time = chrono::DateTime::from_timestamp_millis(latest.source_time_ms)
        .and_then(|time| UtcTimestamp::from_datetime(time).ok())?;
    Some(ResolvedObservation {
        source: held.watermark.key.source.clone(),
        unit: latest.value.unit,
        bid: side(ObservationSide::Bid),
        ask: side(ObservationSide::Ask),
        mid: side(ObservationSide::Mid),
        quality,
        source_time,
        revision: Version::new(held.watermark.sequence).ok()?,
    })
}

/// Refuse a command that would store more than [`MAX_MARKET_DATA_RULES`] rules, ended ones
/// included, as each read of observations reads every rule. A new version of a stored rule
/// adds none.
pub(crate) async fn admit_market_data_rules(
    command: &ReferenceCommand,
    reference: &dyn ReferenceRepository,
) -> Result<(), ReferenceError> {
    let added = command
        .master_changes
        .iter()
        .filter(|change| {
            change.expected_version.is_none()
                && matches!(change.definition, MasterDefinition::MarketDataRule(_))
        })
        .count();
    if added == 0 {
        return Ok(());
    }
    let mut stored = 0;
    let mut after: Option<String> = None;
    loop {
        let page = reference
            .list_masters(
                MasterKind::MarketDataRule,
                after.as_deref(),
                MAX_REFERENCE_PAGE,
            )
            .await?;
        stored += page.len();
        if stored + added > MAX_MARKET_DATA_RULES {
            return Err(ReferenceError::Conflict(
                "at most 4,096 market data rules are stored",
            ));
        }
        let Some(last) = page.last().filter(|_| page.len() == MAX_REFERENCE_PAGE) else {
            return Ok(());
        };
        after = Some(
            last.definition
                .key()
                .page_cursor()
                .ok_or(ReferenceError::Unsupported(
                    "a record without a page cursor",
                ))?,
        );
    }
}

/// One observable's value through `fallback`: the first source's value that is not stale,
/// else, where the chain takes a stale value, the first source's stale one. `held` reads one
/// source's value.
pub fn resolve_through(
    fallback: &FallbackPolicy,
    mut held: impl FnMut(&SourceId) -> Option<ResolvedObservation>,
) -> Option<ResolvedObservation> {
    let mut first_stale = None;
    for source in &fallback.sources {
        let Some(value) = held(source) else {
            continue;
        };
        if value.quality != DataQuality::Stale {
            return Some(value);
        }
        first_stale.get_or_insert(value);
    }
    match fallback.when_exhausted {
        FallbackExhaustion::LeaveMissing => None,
        FallbackExhaustion::TakeStale => first_stale,
    }
}

/// A control set's values: the desk close `copied`, with each bond level in `overrides` in
/// place of the desk's. The desk's own overrides of observations and curves are not copied.
pub fn control_image(
    copied: MarketDataSetImage,
    overrides: Vec<OverrideVersion>,
) -> MarketDataSetImage {
    let mut levels = copied.levels;
    for held in &overrides {
        let OverrideTarget::BondLevel { instrument_id } = &held.definition.target else {
            continue;
        };
        let set_at = held.definition.effective.from;
        let Some(quote) = held.definition.level_quote(held.version, set_at) else {
            continue;
        };
        let source = levels
            .remove(instrument_id)
            .and_then(|replaced| replaced.source);
        levels.insert(instrument_id.clone(), FrozenLevel { source, quote });
    }
    MarketDataSetImage {
        levels,
        overrides,
        ..copied
    }
}

/// Why a frozen set's curves were not built.
#[derive(Debug, thiserror::Error)]
pub enum SetCurvesError {
    /// The group, or something it reads, was not in force when the set was frozen.
    #[error("the curve group was not in force when the set was frozen")]
    NotInForce,
    /// The reference repository refused a read.
    #[error(transparent)]
    Reference(#[from] ReferenceError),
    /// The published fixings its instruments observe could not be read.
    #[error("the published fixings could not be read: {0}")]
    FixingsUnavailable(TraitError),
    /// The curves could not be built.
    #[error(transparent)]
    Build(#[from] CurveInstanceError),
    /// The build stopped before it finished.
    #[error("the build stopped before it finished")]
    Stopped,
}

/// One curve group, ready to build from one read of a set's values: a frozen version, or
/// a Live runtime's read.
#[derive(Debug)]
pub struct SetCurves {
    group: GroupInForce,
    references: GroupReferences,
    observations: ResolvedObservations,
    overrides: BTreeMap<OverrideTarget, OverrideVersion>,
    as_of: UtcTimestamp,
    stamp: InstanceStamp,
}

impl SetCurves {
    /// Read what `group_id` builds from `image`, the values of `version` of `set`.
    pub async fn read(
        reference: &dyn ReferenceRepository,
        set: &DatedMarketDataSet,
        version: Version,
        image: MarketDataSetImage,
        group_id: &ReferenceDataId,
    ) -> Result<Self, SetCurvesError> {
        let as_of = set.as_of();
        let lookup = ReferenceLookup {
            as_of,
            known_at: set.frozen_at,
        };
        let group = GroupInForce::read(reference, group_id, lookup)
            .await?
            .ok_or(SetCurvesError::NotInForce)?;
        let references = group
            .references(reference, lookup, as_of_date(as_of))
            .await?;
        let overrides = image
            .overrides
            .into_iter()
            .map(|held| (held.definition.target.clone(), held))
            .collect();
        let business_date = String::from(set.business_date);
        let label = format!("{}/{business_date}/{}", set.set_id, version.get());
        let stamp = defined_curves_stamp(&set.set_id, label, version, set.frozen_at)
            .ok_or(ReferenceError::Unavailable)?;
        Ok(Self {
            group,
            references,
            observations: ResolvedObservations {
                origin: ObservationOrigin::Set {
                    set_id: set.set_id.clone(),
                    business_date: set.business_date,
                    version,
                },
                values: image.observations,
            },
            overrides,
            as_of,
            stamp,
        })
    }

    /// `group` to build from `observations`, read at `as_of`, with `overrides` applied.
    pub(crate) fn new(
        group: GroupInForce,
        references: GroupReferences,
        observations: ResolvedObservations,
        overrides: BTreeMap<OverrideTarget, OverrideVersion>,
        as_of: UtcTimestamp,
        stamp: InstanceStamp,
    ) -> Self {
        Self {
            group,
            references,
            observations,
            overrides,
            as_of,
            stamp,
        }
    }

    /// Build the curves, starting on the date they are read at: prepare them, read once
    /// from `fixings` what their instruments observe, as known when the curves are
    /// recorded, and fit them. With no store, only curves whose instruments observe no
    /// fixing build. Preparing and fitting are blocking work, on the blocking pool.
    pub async fn build(
        self,
        fixings: Option<&dyn FixingRepository>,
    ) -> Result<CurveBuild, SetCurvesError> {
        let known_at = self.stamp.recorded_at;
        let prepared = on_blocking_pool(move || self.prepare()).await?;
        let keys = prepared.fixing_keys();
        let held = match fixings {
            _ if keys.is_empty() => Ok(Vec::new()),
            Some(fixings) => read_fixings(fixings, &keys, known_at).await,
            None => Err(TraitError::SourceNotAvailable(
                "no fixing store is configured".to_owned(),
            )),
        }
        .map_err(SetCurvesError::FixingsUnavailable)?;
        on_blocking_pool(move || {
            let held: Vec<PublishedFixing> = held.into_iter().flatten().collect();
            prepared.build(&held)
        })
        .await
    }

    fn prepare(&self) -> Result<PreparedCurves, CurveInstanceError> {
        prepare_curve_instances(self.group.request(
            &self.references,
            &self.observations,
            &self.overrides,
            as_of_date(self.as_of),
            self.as_of,
            &self.stamp,
        ))
    }
}

/// The fixing of each of `keys` known at `known_at`, read from `fixings` within
/// [`IO_BUDGET`].
pub(crate) async fn read_fixings(
    fixings: &dyn FixingRepository,
    keys: &[FixingKey],
    known_at: UtcTimestamp,
) -> Result<Vec<Option<PublishedFixing>>, TraitError> {
    let held = tokio::time::timeout(IO_BUDGET, fixings.get_many_at(keys, known_at))
        .await
        .unwrap_or_else(|_| {
            let reason = "the read ran out of time".to_owned();
            Err(TraitError::SourceNotAvailable(reason))
        })?;
    if held.len() != keys.len() {
        return Err(TraitError::Conflict(
            "the fixing store answered another number of keys",
        ));
    }
    Ok(held)
}

/// What `work` on a set's curves gives, run on the blocking pool.
pub async fn on_blocking_pool<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, CurveInstanceError> + Send + 'static,
) -> Result<T, SetCurvesError> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|_| SetCurvesError::Stopped)?
        .map_err(SetCurvesError::Build)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use serde_json::json;

    const KEY: &str = "curve_value:D.GOV/zero_rate:t5";

    /// The five-year zero rate as its source's board holds it in `state`.
    fn held(state: &str) -> QuoteSnapshot<ObservationKey> {
        let key = json!({"market_data_key": KEY, "source": "rates-feed"});
        serde_json::from_value(json!({
            "watermark": {
                "schema_version": 2, "key": key, "binding_version": 1,
                "session": "rates-feed/A", "sequence": 7, "source_time_ms": 1_000,
                "receive_time_ms": 2_000, "quality": "live", "entitled": true,
                "entitlement_tags": [], "evidence_reference": null, "event": {"kind": "heartbeat"},
            },
            "state": state,
            "fields": {"mid": {
                "value": {"value": "0.041", "unit": "decimal_rate"},
                "source_time_ms": 1_000, "receive_time_ms": 2_000, "sequence": 7,
            }},
        }))
        .unwrap()
    }

    /// A chain of three sources, the second holding nothing, read with `when_exhausted`.
    fn chain(when_exhausted: FallbackExhaustion) -> FallbackPolicy {
        let sources = ["primary", "backup", "last-resort"];
        FallbackPolicy {
            sources: sources.map(|source| SourceId::new(source).unwrap()).into(),
            when_exhausted,
        }
    }

    /// Each source's value in `states`, where the second holds nothing.
    fn reading(states: [&'static str; 2]) -> impl FnMut(&SourceId) -> Option<ResolvedObservation> {
        move |source| {
            let state = match source.as_str() {
                "primary" => states[0],
                "last-resort" => states[1],
                _ => return None,
            };
            let mut value = resolve_observation(&held(state))?;
            value.source = source.clone();
            Some(value)
        }
    }

    #[test]
    fn the_first_source_holding_a_value_that_is_not_stale_is_read() {
        use FallbackExhaustion::{LeaveMissing, TakeStale};
        for (when_exhausted, states, read) in [
            (TakeStale, ["live", "live"], Some("primary")),
            // A stale or unusable source falls through to the next holding a fresh value.
            (LeaveMissing, ["stale", "delayed"], Some("last-resort")),
            (LeaveMissing, ["gap", "delayed"], Some("last-resort")),
            // With none fresh, the first stale value is taken, or nothing.
            (TakeStale, ["stale", "stale"], Some("primary")),
            (TakeStale, ["gap", "stale"], Some("last-resort")),
            (LeaveMissing, ["stale", "stale"], None),
            (TakeStale, ["gap", "closed"], None),
        ] {
            let value = resolve_through(&chain(when_exhausted), reading(states));
            let source = value.map(|value| value.source.as_str().to_owned());
            assert_eq!(source.as_deref(), read, "{when_exhausted:?} {states:?}");
        }
    }

    #[test]
    fn only_a_usable_observation_is_frozen() {
        for (state, quality) in [
            ("live", DataQuality::Valid),
            ("delayed", DataQuality::Delayed),
            ("stale", DataQuality::Stale),
            ("manual", DataQuality::Indicative),
        ] {
            let frozen = resolve_observation(&held(state)).unwrap();
            assert_eq!(frozen.quality, quality, "{state}");
            assert_eq!(frozen.mid.unwrap().decimal().to_string(), "0.041");
            assert_eq!(frozen.revision.get(), 7);
        }
        for state in ["awaiting_image", "gap", "closed", "invalid", "unauthorized"] {
            assert_eq!(resolve_observation(&held(state)), None, "{state}");
        }
    }
}
