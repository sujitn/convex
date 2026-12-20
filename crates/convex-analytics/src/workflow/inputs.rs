//! Actual supplied immutable resources and pre-valuation eligibility.
use super::*;
use convex_core::{
    calendars::Calendar,
    contracts::UtcTimestamp,
    fixings::{FixingContext, FixingSeries, PublicationRule, MAX_FIXING_REQUIREMENTS},
};
use convex_curves::contracts::CurveSet;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

/// Most indices one schedule times by a publication rule.
const MAX_PUBLICATION_RULES: usize = 256;

/// Explicit administrator publication schedule: a supplied decision for each observation,
/// or a supplied publication rule timing every observation of an index on the index's own
/// holiday table. One index is timed by one source. Construction admits no duplicate
/// index/date entry, even if its timestamps match. No calendar or clock is assumed.
#[derive(Debug, Clone)]
pub struct PublicationSchedule {
    decisions: BTreeMap<(IndexId, Date), UtcTimestamp>,
    rules: BTreeMap<IndexId, IndexPublication>,
}
/// An index's publication rule and the holiday table it counts business days on.
#[derive(Clone)]
struct IndexPublication {
    rule: PublicationRule,
    calendar: Arc<dyn Calendar>,
}
impl std::fmt::Debug for IndexPublication {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IndexPublication")
            .field("rule", &self.rule)
            .field("calendar", &self.calendar.name())
            .finish()
    }
}
impl PublicationSchedule {
    /// Validate and freeze up to65,536 actual administrator decisions.
    pub fn new(entries: Vec<FixingRequirement>) -> WorkflowResult<Self> {
        if entries.len() > 65_536 {
            return Err(invalid("publications", "at most65536 entries"));
        }
        let mut map = BTreeMap::new();
        for e in entries {
            if !(1..=9999).contains(&e.observation_date.year()) {
                return Err(invalid("publication date", "outside0001..9999"));
            }
            if map
                .insert((e.index_id, e.observation_date), e.expected_publication)
                .is_some()
            {
                return Err(invalid("publications", "duplicate index/date"));
            }
        }
        Ok(Self {
            decisions: map,
            rules: BTreeMap::new(),
        })
    }
    /// Time every observation of `index_id` by its administrator's `rule`, counting
    /// business days on the index's `calendar`, in place of a decision per observation.
    ///
    /// # Errors
    /// A second source for the index (a rule, or a supplied decision), or more than 256
    /// rules.
    pub fn with_rule(
        mut self,
        index_id: IndexId,
        rule: PublicationRule,
        calendar: Arc<dyn Calendar>,
    ) -> WorkflowResult<Self> {
        if self.rules.len() >= MAX_PUBLICATION_RULES {
            return Err(invalid("publication rules", "at most 256 indices"));
        }
        if self.rules.contains_key(&index_id) || self.decisions.keys().any(|(i, _)| *i == index_id)
        {
            return Err(invalid(
                "publication rules",
                "an index is timed by its decisions or by one rule",
            ));
        }
        self.rules
            .insert(index_id, IndexPublication { rule, calendar });
        Ok(self)
    }
    /// The index's supplied rule on its own holiday table, or the supplied decision, without
    /// a lookup outside this immutable bundle; `None` when neither times the observation.
    fn expected_publication(
        &self,
        index: &IndexId,
        date: Date,
    ) -> Result<Option<UtcTimestamp>, CashflowError> {
        if let Some(timed) = self.rules.get(index) {
            return timed
                .rule
                .expected_publication(timed.calendar.as_ref(), date)
                .map(Some);
        }
        Ok(self.decisions.get(&(index.clone(), date)).copied())
    }
    /// Exact supplied decision, or the index's supplied rule on its own holiday table.
    pub fn get(&self, index: &IndexId, date: Date) -> WorkflowResult<UtcTimestamp> {
        self.expected_publication(index, date)?
            .ok_or_else(|| missing_publication(index, date))
    }
    /// Callback for existing pure native APIs; wrapper routes retain typed
    /// missing-publication outcomes through `with_publications`.
    pub fn callback(
        &self,
    ) -> impl FnMut(&IndexId, Date) -> Result<UtcTimestamp, CashflowError> + '_ {
        |i, d| {
            self.expected_publication(i, d)?
                .ok_or_else(|| CashflowError::InvalidTerms {
                    field: "publication",
                    reason: missing_publication(i, d).to_string(),
                })
        }
    }
    /// Check a caller/native manifest against every exact declared timestamp.
    pub fn require(&self, requirements: &[FixingRequirement]) -> WorkflowResult<()> {
        for r in requirements {
            if self.get(&r.index_id, r.observation_date)? != r.expected_publication {
                return Err(invalid(
                    "publication",
                    "manifest differs from supplied administrator schedule",
                ));
            }
        }
        Ok(())
    }
}
fn missing_publication(index: &IndexId, date: Date) -> WorkflowError {
    WorkflowError::MissingInput(vec![MissingInput::Publication(index.clone(), date)])
}
pub(super) fn with_publications<T, E: Into<WorkflowError>>(
    schedule: &PublicationSchedule,
    f: impl FnOnce(
        &mut dyn FnMut(&IndexId, Date) -> Result<UtcTimestamp, CashflowError>,
    ) -> Result<T, E>,
) -> WorkflowResult<T> {
    let mut missing = Vec::new();
    let mut callback = |i: &IndexId, d: Date| match schedule.expected_publication(i, d)? {
        Some(v) => Ok(v),
        None => {
            missing.push(MissingInput::Publication(i.clone(), d));
            Err(CashflowError::InvalidTerms {
                field: "publication",
                reason: "actual administrator schedule entry missing".into(),
            })
        }
    };
    let result = f(&mut callback);
    if !missing.is_empty() {
        return Err(WorkflowError::MissingInput(missing));
    }
    result.map_err(Into::into)
}
/// All market values are resolved and immutable; no repository-handle inputs.
#[derive(Clone, Copy)]
pub struct SuppliedMarket<'a> {
    /// Exact checked curve values and native recipe/query diagnostics.
    pub curves: &'a CurveSet,
    /// Actual eligible history, including original revisions/publication times.
    pub fixings: &'a FixingSeries,
    /// Explicit administrator decisions for requested observation dates.
    pub publications: &'a PublicationSchedule,
}
/// Eligibility before forecasts. Unknown and projected inputs remain separate.
#[derive(Debug, Clone)]
pub struct FixingRequirements {
    /// Actual original requirements.
    pub required: Vec<FixingRequirement>,
    /// Absent due history; cannot be replaced by projection.
    pub missing: Vec<FixingRequirement>,
    /// Eligible future/unpublished forecast requests, with no fabricated rates.
    pub projected: Vec<FixingRequirement>,
}
/// Inspect all native requirements without creating synthetic forecast values.
pub fn inspect_fixing_requirements(
    requirements: &[FixingRequirement],
    history: &FixingSeries,
    context: FixingContext,
) -> WorkflowResult<FixingRequirements> {
    if requirements.len() > 65_536 {
        return Err(invalid("requirements", "at most65536 unique observations"));
    }
    let mut keys = BTreeSet::new();
    let mut missing = Vec::new();
    let mut projected = Vec::new();
    for r in requirements {
        if !keys.insert((r.index_id.clone(), r.observation_date)) {
            return Err(invalid("requirements", "duplicate observation"));
        }
    }
    for batch in requirements.chunks(MAX_FIXING_REQUIREMENTS) {
        let resolved = history.resolve(batch, context)?;
        missing.extend_from_slice(resolved.missing());
        projected.extend(resolved.projected_requirements().cloned());
    }
    Ok(FixingRequirements {
        required: requirements.to_vec(),
        missing,
        projected,
    })
}
pub(super) fn resolve_requirements(
    requirements: &[FixingRequirement],
    history: &FixingSeries,
    context: FixingContext,
) -> WorkflowResult<FixingRequirements> {
    let r = inspect_fixing_requirements(requirements, history, context)?;
    if !r.missing.is_empty() {
        return Err(WorkflowError::MissingInput(
            r.missing.into_iter().map(MissingInput::Fixing).collect(),
        ));
    }
    Ok(r)
}
/// Small closed construction entry point, preserving all original native terms.
/// Calendar identities are supplied by each native binding; no string selects a
/// provider or an unversioned convention preset.
pub enum ConstructionInput<'a> {
    /// Fixed/floating/stepped/optional full bond contract.
    Bond {
        /// Complete original terms.
        terms: &'a convex_bonds::contracts::BondTerms,
        /// Actual independent calendars.
        calendars: &'a convex_bonds::contracts::BondCalendars<'a>,
    },
    /// Full IRS/OIS economics.
    Swap {
        /// Complete original terms.
        terms: &'a convex_rates::SwapTerms,
        /// Exact native calendar bindings.
        calendars: &'a convex_rates::SwapCalendars<'a>,
    },
    /// Full single-name CDS economics.
    Cds {
        /// Complete original terms.
        terms: &'a convex_credit::CdsTerms,
        /// Exact premium/settlement calendars.
        calendars: &'a convex_credit::CdsCalendars<'a>,
    },
    /// Actual dated disjoint futures reference; baskets/history/pricing are separate.
    Future(&'a convex_core::futures::FuturesContract),
}
/// Actual checked native instrument, retaining its original economics.
#[derive(Debug, Clone)]
pub enum ConstructedInstrument {
    /// Bond schedules, profiles and principal validated by the native builder.
    Bond(Box<convex_bonds::contracts::BondContract>),
    /// Swap independent leg/reset schedules validated by the native builder.
    Swap(Box<convex_rates::SwapContract>),
    /// CDS premium/protection/document economics validated by the native builder.
    Cds(Box<convex_credit::CdsContract>),
    /// Complete validated exchange reference, without execution authority.
    Future(Box<convex_core::futures::FuturesContract>),
}
/// Construct using actual calendars and the original complete native validation.
pub fn construct(input: ConstructionInput<'_>) -> WorkflowResult<ConstructedInstrument> {
    Ok(match input {
        ConstructionInput::Bond { terms, calendars } => {
            ConstructedInstrument::Bond(Box::new(terms.clone().build_with_calendars(calendars)?))
        }
        ConstructionInput::Swap { terms, calendars } => {
            ConstructedInstrument::Swap(Box::new(terms.clone().build(calendars)?))
        }
        ConstructionInput::Cds { terms, calendars } => {
            ConstructedInstrument::Cds(Box::new(terms.clone().build(calendars)?))
        }
        ConstructionInput::Future(terms) => {
            terms
                .validate()
                .map_err(|e| invalid("futures terms", e.to_string()))?;
            ConstructedInstrument::Future(Box::new(terms.clone()))
        }
    })
}
