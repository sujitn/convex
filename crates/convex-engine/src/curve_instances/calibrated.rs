//! Calibrated curve instances: a group's calibrated definitions become the library's own
//! calibration input, fitted once and captured with its diagnostics for replay.
//!
//! Each node is a full instrument. Its dates come from its observable's schedule and
//! rates convention, and the terms no convention holds (notional, direction, rounding,
//! which fixings may be read, collateral agreement, term reset rules) are the definition's
//! declared fit settings. Nothing is inferred from a currency or an index name.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use convex::cash_calibration::{
    CashBootstrapSettings, CashCalibrationHelper, CashCurveRecipe, CashOverlapPolicy,
    RepoLoanHelper,
};
use convex::credit_calibration::CdsBootstrapSettings;
use convex::library::{
    observed_calibration_fixings, CalendarInput, CalibrationContext, CalibrationInput,
    CashCalibrationInput, CashHelperCalendars, LibraryInputs, PublicationRuleInput,
    RateCalibrationInput,
};
use convex::rate_calibration::{
    DatedRateHelper, OvernightProjectionBinding, RateBootstrapSettings, RateCalibrationHelper,
    RateCalibrationTerms, RateCurveRecipe, RateFutureCalibrationTerms, RateOverlapPolicy,
};
use convex::rates::basis::{BasisQuotedLeg, BasisSwapTerms};
use convex::rates::cross_currency::{
    CrossCurrencyBasisSwapTerms, CrossCurrencyCollateral, FxForwardTerms, FxSpot,
};
use convex::rates::{
    CashflowContext, CollateralTerms, FixedLegTerms, FixingPolicy, FloatingLegTerms, LegTerms,
    SwapTerms,
};
use convex_core::calendars::Calendar;
use convex_core::cashflows::PaymentDateEntitlement;
use convex_core::contracts::{
    BusinessDate, CurveId, DataQuality, IndexId, InputVersion, ReferenceDataId, SourceId, TradeId,
    UtcTimestamp, Version,
};
use convex_core::fixings::{
    FixingContext, FixingRequirement, FixingSeries, FixingStatus, UnpublishedFixingPolicy,
};
use convex_core::{Currency, Date};
use convex_curves::contracts::{
    CalibrationMode, CurveKey, CurvePoint, CurveRecipe, CurveRole, CurveSet, CurveSource,
    FitNumericalControls,
};
use convex_ports::calibration::{CalibrationCurvePin, SnapshotCalibration};
use convex_ports::curve_definition::{CurveForm, NodeDateRule, NodeDefinition};
use convex_ports::fixing::{FixingKey, PublishedFixing};
use convex_ports::market_data_keys::{ObservableDefinition, ObservableKind, ObservableSchedule};
use convex_ports::reference_master::{
    LegConvention, LegRate, RateIndexDefinition, RateIndexKind, RatesConvention, SwapLegs,
};
use convex_ports::reference_repository::ReferenceError;
use convex_ports::snapshot::{SharedCalibration, SnapshotCurveRecipe};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use crate::calendars::ResolvedCalendar;
use crate::calibration_replay::capture_calibration_on;
use crate::convention_swap::{
    self, profile, stub_type, swap_legs, FloatingIndex, SwapHelperTerms, UnadjustedDates,
};
use crate::core_workflow::fixing_observation;
use crate::index_fixings::{carried_to, IndexFixings};
use crate::snapshot::as_of_date;

use super::construction::{foreign_collateral, invalid};
use super::{
    dates, first_version, input_version, input_versions, kept_after_clashes, key, latest_and_worst,
    library_recipe, resolve_nodes, retain_kept, tolerance, worse, AwaitedFixing, Construction,
    CurveInstanceError, InstanceRequest, Member, ResolvedNode,
};

/// Calendar days a holiday table reaches past the last instrument date, so payment
/// lags and fixing offsets stay inside it.
const CALENDAR_MARGIN_DAYS: i64 = 400;

/// A calibrated curve's fit settings, by the library family that fits it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "family", rename_all = "snake_case", deny_unknown_fields)]
pub enum FitSettings {
    /// Deposits, FRAs, OIS, swaps and tenor basis swaps, fitted as a rate curve.
    Rates(RateFit),
    /// Single-name CDS, fitted as a survival curve.
    Credit(CreditFit),
    /// Repo loans, fitted as a repo curve.
    Cash(CashFit),
}

/// A rate curve's fit.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RateFit {
    /// The root bracket of a piecewise fit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bootstrap: Option<RateBootstrapSettings>,
    /// Whether two helpers may share a pillar.
    pub overlap_policy: RateOverlapPolicy,
    /// The terms of every swap and basis swap node.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub swaps: Option<SwapHelperTerms>,
    /// Which fixings the fit and its swaps may read.
    pub history: HistoryPolicy,
    /// The fit's numerical controls.
    pub controls: FitNumericalControls,
}

/// A survival curve's fit.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreditFit {
    /// The root bracket of a piecewise fit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bootstrap: Option<CdsBootstrapSettings>,
    /// The fit's numerical controls.
    pub controls: FitNumericalControls,
}

/// A repo curve's fit.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CashFit {
    /// The root bracket of a piecewise fit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bootstrap: Option<CashBootstrapSettings>,
    /// Whether two helpers may share a pillar.
    pub overlap: CashOverlapPolicy,
    /// The fit's numerical controls.
    pub controls: FitNumericalControls,
}

/// Which fixings a rate fit may read, and whether cash due on the reference date counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HistoryPolicy {
    /// An observation by the reference date whose rate is not held.
    pub unpublished: UnpublishedFixingPolicy,
    /// Whether preliminary revisions are ineligible.
    pub final_only: bool,
    /// Cash due on the reference date.
    pub on_payment: PaymentDateEntitlement,
}

impl HistoryPolicy {
    /// Which fixings a swap of the fit may read: those the fit may.
    fn fixing_policy(self) -> FixingPolicy {
        FixingPolicy {
            unpublished: self.unpublished,
            final_only: self.final_only,
        }
    }
}

impl RateFit {
    /// The terms the curve's swap nodes share.
    fn swap_terms(&self) -> Result<&SwapHelperTerms, CurveInstanceError> {
        self.swaps.as_ref().ok_or(CurveInstanceError::Invalid(
            "a curve with a swap node declares its swap terms",
        ))
    }
}

impl FitSettings {
    /// Admit the settings against their curve's construction: a piecewise fit, and only
    /// one, has its bracket; a swap's notional is above 0; and the family fits the role.
    pub(super) fn admit(&self, construction: &Construction) -> Result<(), ReferenceError> {
        let role = &construction.role;
        let bracketed = match self {
            Self::Rates(fit) => fit.bootstrap.is_some(),
            Self::Credit(fit) => fit.bootstrap.is_some(),
            Self::Cash(fit) => fit.bootstrap.is_some(),
        };
        if bracketed != matches!(construction.calibration, CalibrationMode::Piecewise) {
            return Err(invalid("a piecewise fit, and only one, has a bracket"));
        }
        if let Self::Rates(RateFit {
            swaps: Some(swaps), ..
        }) = self
        {
            if swaps.notional.decimal() <= Decimal::ZERO {
                return Err(invalid("a swap helper's notional is above 0"));
            }
        }
        let fits = match self {
            Self::Rates(_) => matches!(
                role,
                CurveRole::Discount { .. } | CurveRole::Projection { .. }
            ),
            Self::Credit(_) => matches!(role, CurveRole::Credit { .. }),
            Self::Cash(_) => matches!(
                role,
                CurveRole::Repo { .. }
                    | CurveRole::Government { .. }
                    | CurveRole::IssuerSpread { .. }
            ),
        };
        if !fits {
            return Err(invalid(
                "a rate fit is a discount or projection curve, a credit fit a credit curve, and a cash fit a repo, government or issuer spread curve",
            ));
        }
        Ok(())
    }

    /// The fit's numerical controls.
    fn controls(&self) -> &FitNumericalControls {
        match self {
            Self::Rates(fit) => &fit.controls,
            Self::Credit(fit) => &fit.controls,
            Self::Cash(fit) => &fit.controls,
        }
    }
}

/// One calibrated curve: its member, its library role and its fit.
struct Calibrated<'m, 'a> {
    member: &'m Member<'a>,
    role: CurveRole,
    fit: &'m FitSettings,
}

/// Where and when a rate index's fixings are published.
#[derive(Clone, PartialEq)]
struct IndexPublication {
    rule: PublicationRuleInput,
    source: SourceId,
}

/// Every calendar a capture reads, and the publication of every rate index its floating
/// legs observe.
#[derive(Default)]
struct Calendars {
    read: BTreeSet<ReferenceDataId>,
    publications: BTreeMap<IndexId, IndexPublication>,
    /// The fixings of each overnight index observed.
    overnight: BTreeMap<IndexId, IndexFixings>,
    last: Option<Date>,
}

impl Calendars {
    /// Record calendar `calendar_id`, and return it, ready to take dates on.
    fn note(
        &mut self,
        calendar_id: &ReferenceDataId,
        request: InstanceRequest<'_>,
    ) -> Result<ResolvedCalendar, CurveInstanceError> {
        let calendar = dates::resolved_calendar(calendar_id, request)?;
        self.read.insert(calendar.pin().id.clone());
        Ok(calendar)
    }

    /// Record a rate index whose fixings a leg observes: its calendar and its
    /// publication. Return the index calendar's pin.
    fn observe(
        &mut self,
        index: &RateIndexDefinition,
        request: InstanceRequest<'_>,
    ) -> Result<convex::rates::ReferencePin, CurveInstanceError> {
        let calendar = self.note(&index.calendar_id, request)?;
        let pin = calendar.pin().clone();
        if index.kind == RateIndexKind::Overnight {
            let fixings = IndexFixings::new(index, Arc::new(calendar))?;
            self.overnight.insert(index.index_id.clone(), fixings);
        }
        let publication = IndexPublication {
            rule: PublicationRuleInput {
                index_id: index.index_id.clone(),
                calendar: pin.clone(),
                lag_business_days: index.publication_lag_business_days,
                utc_seconds: index.publication_utc_seconds,
            },
            source: index.fixing_source.clone(),
        };
        if self
            .publications
            .insert(index.index_id.clone(), publication.clone())
            .is_some_and(|held| held != publication)
        {
            return Err(CurveInstanceError::Invalid(
                "one index publishes by one rule, from one source, in a capture",
            ));
        }
        Ok(pin)
    }

    /// The fixing that meets `requirement`, from its index's source.
    fn fixing_for(
        &self,
        requirement: FixingRequirement,
    ) -> Result<ObservedFixing, CurveInstanceError> {
        let publication =
            self.publications
                .get(&requirement.index_id)
                .ok_or(CurveInstanceError::Invalid(
                    "a floating leg's index is one its calendars observe",
                ))?;
        let observation_date = BusinessDate::try_from(requirement.observation_date)
            .map_err(|_| CurveInstanceError::Invalid("a fixing is observed on a business date"))?;
        Ok(ObservedFixing {
            key: FixingKey {
                index_id: requirement.index_id.clone(),
                observation_date,
                source: publication.source.clone(),
            },
            requirement,
        })
    }

    /// What the overnight rates `observed` from before the curves start are carried from in
    /// `context`, by index: a curve cannot project a date before its own. Only an index with
    /// one no earlier than its latest due has any to carry, and none does where the history
    /// policy forecasts nothing.
    fn carries(
        &self,
        observed: &[ObservedFixing],
        context: FixingContext,
    ) -> Result<BTreeMap<IndexId, RateCarry>, CurveInstanceError> {
        let mut carries = BTreeMap::new();
        if context.unpublished == UnpublishedFixingPolicy::RequirePublished {
            return Ok(carries);
        }
        let known_on = as_of_date(context.known_at);
        for (index_id, fixings) in &self.overnight {
            let uncovered =
                |_| CurveInstanceError::Invalid("an index's calendar covers its latest fixing due");
            let latest_due_before = |date: Date| -> Result<ObservedFixing, CurveInstanceError> {
                let observation_date = fixings
                    .latest_due_before(date, context.known_at)
                    .map_err(uncovered)?;
                self.fixing_for(FixingRequirement {
                    index_id: index_id.clone(),
                    observation_date,
                    expected_publication: fixings.publication(index_id, observation_date)?,
                })
            };
            let next = (fixings.first_on_or_after(context.valuation_date)).map_err(uncovered)?;
            let latest_due = latest_due_before(next.min(known_on).add_days(1))?;
            let while_late = match context.unpublished {
                UnpublishedFixingPolicy::ForecastUntilHeld => {
                    let latest_date = latest_due.requirement.observation_date;
                    Some(latest_due_before(latest_date)?)
                }
                UnpublishedFixingPolicy::Forecast | UnpublishedFixingPolicy::RequirePublished => {
                    None
                }
            };
            let carry = RateCarry {
                latest_due,
                while_late,
            };
            let is_needed = observed.iter().any(|fixing| {
                fixing.requirement.index_id == *index_id
                    && carry.stands_in_for(fixing, context.valuation_date)
            });
            if is_needed {
                carries.insert(index_id.clone(), carry);
            }
        }
        Ok(carries)
    }

    fn reach(&mut self, date: Date) {
        self.last = Some(self.last.map_or(date, |last| last.max(date)));
    }

    /// The library's holiday table for each pin, over the capture's dates.
    fn tables(
        &self,
        request: InstanceRequest<'_>,
    ) -> Result<Vec<CalendarInput>, CurveInstanceError> {
        let reference_date = request.reference_date;
        let end = self
            .last
            .unwrap_or(reference_date)
            .add_days(CALENDAR_MARGIN_DAYS);
        let start = reference_date.add_days(-CALENDAR_MARGIN_DAYS);
        if start > end {
            return Err(CurveInstanceError::Invalid(
                "a capture's last date is no earlier than 800 days before its reference date",
            ));
        }
        self.read
            .iter()
            .map(|id| {
                let calendar = dates::resolved_calendar(id, request)?;
                if calendar.validate_date(start).is_err() || calendar.validate_date(end).is_err() {
                    return Err(CurveInstanceError::Invalid(
                        "a capture's calendars cover its dates and 400 days either side",
                    ));
                }
                calendar
                    .holiday_table(start, end)
                    .map_err(CurveInstanceError::Invalid)
            })
            .collect()
    }
}

/// One fixing a capture's helpers observe by its reference date, or carry a rate from.
struct ObservedFixing {
    key: FixingKey,
    requirement: FixingRequirement,
}

/// What an overnight index's observations from before the curves start are carried from until
/// their own fixings are held: the latest rate due, and where that is late, the one before it.
struct RateCarry {
    /// The index's latest fixing due by the build's instant, of those up to its first on or
    /// after the curves' date.
    latest_due: ObservedFixing,
    /// The fixing before it, where the history policy waits for a late one.
    while_late: Option<ObservedFixing>,
}

impl RateCarry {
    /// The fixings it may carry a rate from, the latest first.
    fn sources(&self) -> impl Iterator<Item = &ObservedFixing> {
        std::iter::once(&self.latest_due).chain(&self.while_late)
    }

    /// Whether it stands in for `observed`, which is not held, on a curve starting on
    /// `reference_date`. Once the index's next fixing is due, an earlier one is missing.
    fn stands_in_for(&self, observed: &ObservedFixing, reference_date: Date) -> bool {
        let date = observed.requirement.observation_date;
        self.latest_due.requirement.observation_date <= date && date < reference_date
    }
}

/// A capture whose curves are not fitted yet: all but the published fixings its helpers
/// observe.
pub(super) struct UnfittedCapture {
    /// The capture, its inputs and fit still to come.
    record: SnapshotCalibration,
    /// Its inputs, without fixings.
    inputs: LibraryInputs,
    /// The curves of other groups its own read, as it names them.
    upstream: CurveSet,
    /// The instant its rate curves are fitted at.
    as_of: UtcTimestamp,
    /// Each fixing its helpers observe by the reference date, in index and date order.
    observed: Vec<ObservedFixing>,
    /// What those of each overnight index from before the reference date are carried from.
    carries: BTreeMap<IndexId, RateCarry>,
}

impl UnfittedCapture {
    /// Each fixing its helpers observe by the reference date, and each whose rate one of those
    /// may carry, once.
    pub(super) fn fixing_keys(&self) -> Vec<FixingKey> {
        let sources = self.carries.values().flat_map(RateCarry::sources);
        let read: BTreeSet<&FixingKey> = (self.observed.iter().chain(sources))
            .map(|fixing| &fixing.key)
            .collect();
        read.into_iter().cloned().collect()
    }

    /// Fit it on those of `fixings` it reads, and list the fixings whose rates it projects or
    /// carries until they are held.
    pub(super) fn fit(
        mut self,
        fixings: &[PublishedFixing],
    ) -> Result<(SharedCalibration, Vec<AwaitedFixing>), CurveInstanceError> {
        let awaited = self.resolve_fixings(fixings)?;
        self.record.inputs = serde_json::to_value(&self.inputs)?;
        let known_at = self.record.recorded_at;
        let capture = capture_calibration_on(self.record, &self.upstream, self.as_of, known_at)
            .map_err(|error| CurveInstanceError::Calibration(Box::new(error)))?;
        Ok((capture, awaited))
    }

    /// Put each of `fixings` its fit reads in its inputs, named among its versions, with each
    /// rate it carries, and list those it awaits. One it reads that is preliminary, and one
    /// that is due and not held, makes its quality no better than indicative. A rate carried
    /// for one not yet due does not.
    fn resolve_fixings(
        &mut self,
        fixings: &[PublishedFixing],
    ) -> Result<Vec<AwaitedFixing>, CurveInstanceError> {
        let rate_context = (self.inputs.calibration.as_ref())
            .and_then(|calibration| calibration.rate_context.as_ref());
        let Some(context) = rate_context.map(|context| context.cashflows.fixings) else {
            return Ok(Vec::new());
        };
        let keys: BTreeSet<FixingKey> = self.fixing_keys().into_iter().collect();
        let held: BTreeMap<&FixingKey, &PublishedFixing> = (fixings.iter())
            .filter(|fixing| keys.contains(&fixing.key))
            .map(|fixing| (&fixing.key, fixing))
            .collect();
        let history = FixingSeries::new(held.values().map(|f| fixing_observation(f)).collect())?;
        let resolve = |fixing: &ObservedFixing| {
            history.resolve(std::slice::from_ref(&fixing.requirement), context)
        };
        let awaiting = |fixing: &ObservedFixing| AwaitedFixing {
            key: fixing.key.clone(),
            due_at: fixing.requirement.expected_publication,
            final_only: context.final_only,
        };
        // Each rate the fit reads, published or carried, by the fixing it is the rate of.
        let mut rates = BTreeMap::new();
        let mut awaited = BTreeSet::new();
        let mut missing = BTreeSet::new();
        for observed in &self.observed {
            let resolution = resolve(observed)?;
            if let Some(rate) = resolution.published().next() {
                rates.insert(&observed.key, (observed, rate.clone()));
                continue;
            }
            let carry = (self.carries.get(&observed.requirement.index_id))
                .filter(|carry| carry.stands_in_for(observed, context.valuation_date));
            let Some(carry) = carry else {
                let unheld = match resolution.missing() {
                    [] => &mut awaited,
                    _ => &mut missing,
                };
                unheld.insert(awaiting(observed));
                continue;
            };
            awaited.insert(awaiting(observed));
            let mut source = None;
            for fixing in carry.sources() {
                if let Some(rate) = resolve(fixing)?.published().next() {
                    source = Some((fixing, rate.clone()));
                    break;
                }
                awaited.insert(awaiting(fixing));
            }
            let Some((source, rate)) = source else {
                missing.extend(carry.sources().map(awaiting));
                continue;
            };
            let date = observed.requirement.observation_date;
            let carried = carried_to(date, &rate, context.known_at);
            rates.insert(&observed.key, (observed, carried));
            rates.insert(&source.key, (source, rate));
        }
        if !missing.is_empty() {
            let missing = missing.into_iter().collect();
            return Err(CurveInstanceError::MissingFixings(missing));
        }
        let published = || rates.values().filter(|(_, rate)| !rate.is_carried());
        let not_entitled: Vec<AwaitedFixing> = published()
            .filter(|(fixing, _)| !held[&fixing.key].entitled)
            .map(|(fixing, _)| awaiting(fixing))
            .collect();
        if !not_entitled.is_empty() {
            return Err(CurveInstanceError::FixingsNotEntitled(not_entitled));
        }
        let is_preliminary = published().any(|(_, rate)| rate.status == FixingStatus::Preliminary);
        let is_late = (awaited.iter()).any(|fixing| fixing.due_at <= context.known_at);
        if is_preliminary || is_late {
            self.record.quality = worse(self.record.quality, DataQuality::Indicative);
        }
        for (fixing, rate) in published() {
            let input = input_version("fixing", &fixing.key.input_id(), rate.revision)?;
            self.record.input_versions.push(input);
        }
        self.inputs.fixings = rates.into_values().map(|(_, rate)| rate).collect();
        Ok(awaited.into_iter().collect())
    }
}

/// Prepare the calibration capture of a build's calibrated members, over the `natives` it
/// holds with them.
pub(super) fn prepare(
    members: &[Member<'_>],
    natives: &[SnapshotCurveRecipe],
    request: InstanceRequest<'_>,
) -> Result<UnfittedCapture, CurveInstanceError> {
    let curves: Vec<Calibrated<'_, '_>> = members
        .iter()
        .filter_map(|member| Some((member, member.construction.fit.as_ref()?)))
        .map(|(member, fit)| Calibrated {
            member,
            role: member.construction.role.clone(),
            fit,
        })
        .collect();
    let mut calendars = Calendars::default();
    let mut rates = Vec::new();
    let mut cash = Vec::new();
    let mut controls: Option<FitNumericalControls> = None;
    let mut history: Option<HistoryPolicy> = None;
    let mut read = Vec::new();
    let mut pins = Vec::new();
    for curve in &curves {
        let nodes = resolve_nodes(curve.member.definition(), request)?;
        read.extend(nodes.iter().map(|node| (node.source_time, node.quality)));
        let fit_controls = *curve.fit.controls();
        if controls
            .replace(fit_controls)
            .is_some_and(|held| held != fit_controls)
        {
            return Err(CurveInstanceError::Invalid(
                "one group's calibrated curves share their numerical controls",
            ));
        }
        pins.push(curve.member.curve_id().clone());
        let projection = overnight_projection(curve, members)?;
        if let Some((projection, _)) = &projection {
            pins.push((*projection).clone());
        }
        match curve.fit {
            FitSettings::Rates(fit) => {
                if history.replace(fit.history).is_some_and(|held| held != fit.history) {
                    return Err(CurveInstanceError::Invalid(
                        "one group's rate curves share their history policy",
                    ));
                }
                let (recipe, versions) =
                    rate_recipe(curve, fit, projection, members, nodes, &mut calendars, request)?;
                rates.push(RateCalibrationInput {
                    recipe,
                    quote_versions: versions,
                });
            }
            FitSettings::Credit(_) => {
                return Err(CurveInstanceError::Unsupported {
                    kind: "CDS node",
                    reason: "a CDS's dates and terms come from a CDS convention, which the convention master does not hold yet",
                })
            }
            FitSettings::Cash(fit) => {
                cash.push(cash_recipe(curve, fit, nodes, &mut calendars, request)?);
            }
        }
    }
    // The native curves the capture holds count towards its time and quality.
    read.extend(
        natives
            .iter()
            .map(|record| (record.source_time, record.quality)),
    );
    pins.extend(natives.iter().map(|record| record.curve_id.clone()));
    let (source_time, quality) = latest_and_worst(read.into_iter()).ok_or(
        CurveInstanceError::Invalid("a calibrated curve reads a value"),
    )?;
    let known_at = request.stamp.recorded_at;
    let tables = calendars.tables(request)?;
    let context = history.map(|history| CashflowContext {
        fixings: FixingContext {
            valuation_date: request.reference_date,
            known_at,
            unpublished: history.unpublished,
            final_only: history.final_only,
        },
        on_payment: history.on_payment,
    });
    let inputs = LibraryInputs {
        calendars: tables,
        helper_calendars: vec![],
        curves: natives
            .iter()
            .map(|record| CurveRecipe::deserialize(&record.recipe))
            .collect::<Result<_, _>>()?,
        calibration: Some(Box::new(CalibrationInput {
            rates,
            credit: vec![],
            cash,
            rate_context: context.map(|cashflows| CalibrationContext {
                cashflows,
                as_of: request.as_of,
            }),
            controls: controls.unwrap_or_default(),
        })),
        fixings: vec![],
        publications: vec![],
        publication_rules: calendars
            .publications
            .values()
            .map(|publication| publication.rule.clone())
            .collect(),
    };
    let observed: Vec<ObservedFixing> =
        observed_calibration_fixings(&inputs, request.upstream.curves())?
            .into_iter()
            .map(|requirement| calendars.fixing_for(requirement))
            .collect::<Result<_, _>>()?;
    let carries = match context {
        Some(context) => calendars.carries(&observed, context.fixings)?,
        None => BTreeMap::new(),
    };
    let mut seen = BTreeSet::new();
    let mut versions: Vec<InputVersion> = Vec::new();
    let mut upstream = BTreeMap::new();
    // Every curve in the capture names its definition, a fitted projection's included.
    for member in members.iter().filter(|m| pins.contains(m.curve_id())) {
        for id in &member.definition().depends_on {
            if let Some(read) = request.upstream.upstream_curve(id)? {
                upstream.insert(id, read);
            }
        }
        for version in input_versions(member.version, request)? {
            if seen.insert((version.kind.clone(), version.id.clone())) {
                versions.push(version);
            }
        }
    }
    let record = SnapshotCalibration {
        schema_version: 1,
        graph_id: graph_id(request)?,
        version: request.stamp.version,
        source_time,
        recorded_at: known_at,
        source: request.stamp.source.clone(),
        model_id: request.stamp.model_id.clone(),
        input_versions: versions,
        quality,
        max_age_ms: request.stamp.max_age_ms,
        curves: pins
            .into_iter()
            .map(|curve_id| CalibrationCurvePin {
                curve_id,
                definition_version: request.stamp.label.clone(),
                version: request.stamp.version,
            })
            .collect(),
        upstream_curves: upstream.into_values().collect(),
        inputs: serde_json::Value::Null,
        expected: serde_json::json!({}),
    };
    let upstream = (request.upstream.read_by(&record))
        .map_err(|error| CurveInstanceError::Calibration(Box::new(error)))?;
    Ok(UnfittedCapture {
        record,
        inputs,
        upstream,
        as_of: request.as_of,
        observed,
        carries,
    })
}

/// The capture's graph identity: its group's, or the curves'.
fn graph_id(
    request: InstanceRequest<'_>,
) -> Result<convex_core::contracts::SourceId, CurveInstanceError> {
    let text = match request.group {
        Some((group, _)) => group.group_id.as_str().to_owned(),
        None => "curves".to_owned(),
    };
    convex_core::contracts::SourceId::new(text)
        .map_err(|_| CurveInstanceError::Invalid("a graph names a token"))
}

/// A rate curve's zero-basis overnight projection: the one group member of the
/// overnight projection form over it, with the index its projection role names.
fn overnight_projection<'m>(
    curve: &Calibrated<'_, '_>,
    members: &'m [Member<'_>],
) -> Result<Option<(&'m CurveId, String)>, CurveInstanceError> {
    let mut projections = members.iter().filter_map(|member| {
        match (&member.definition().form, &member.construction.role) {
            (CurveForm::OvernightProjection { discount }, CurveRole::Projection { index_id })
                if discount == curve.member.curve_id() =>
            {
                Some((member, index_id.clone()))
            }
            _ => None,
        }
    });
    let Some((member, index_id)) = projections.next() else {
        return Ok(None);
    };
    if projections.next().is_some() {
        return Err(CurveInstanceError::Invalid(
            "a fitted discount curve has at most one overnight projection",
        ));
    }
    if !matches!(curve.role, CurveRole::Discount { .. }) {
        return Err(CurveInstanceError::Invalid(
            "an overnight projection is over a discount curve",
        ));
    }
    // The fit takes only the projection's index, and the rest from its discount curve.
    let methods = |member: &Member<'_>| {
        let construction = &member.construction;
        (
            member.definition().currency,
            construction.time_basis,
            construction.representation,
            construction.interpolation,
            construction.extrapolation,
        )
    };
    if methods(member) != methods(curve.member) {
        return Err(CurveInstanceError::Invalid(
            "a fitted overnight projection has its discount curve's currency, time basis, representation, interpolation and extrapolation",
        ));
    }
    Ok(Some((member.curve_id(), index_id)))
}

/// What every swap or basis swap node of a curve shares: its declared terms, the
/// discount curve it is collateralized on, and its instrument's convention and dates.
struct SwapSetup<'a> {
    swaps: &'a SwapHelperTerms,
    convention: &'a RatesConvention,
    swap_dates: UnadjustedDates,
    collateral: CollateralTerms,
}

fn swap_setup<'a>(
    fit: &'a RateFit,
    discount: &Option<CurveKey>,
    observable: &ObservableDefinition,
    currency: convex_core::Currency,
    request: InstanceRequest<'a>,
) -> Result<SwapSetup<'a>, CurveInstanceError> {
    let swaps = fit.swap_terms()?;
    let discount = discount.clone().ok_or(CurveInstanceError::Invalid(
        "a swap is collateralized on a discount curve its curve is, or depends on",
    ))?;
    let convention = dates::convention(observable, request)?;
    let swap_dates = dates::swap_dates(observable, convention, request)?;
    Ok(SwapSetup {
        swaps,
        convention,
        swap_dates,
        collateral: CollateralTerms {
            agreement: swaps.collateral_agreement.clone(),
            currency,
            discount_curve: discount,
        },
    })
}

/// The curves a discount curve under another currency's collateral prices its helpers on,
/// chosen by currency and collateral: itself for its own currency's cash, and the one
/// curve it depends on that discounts the collateral currency's cash in that currency.
struct CrossCurrencyCurves {
    currency: Currency,
    collateral_currency: Currency,
    own: CurveKey,
    collateral_discount: CurveKey,
}

impl CrossCurrencyCurves {
    /// The curves of `curve`, or `None` for a curve collateralised in its own currency.
    fn of(
        curve: &Calibrated<'_, '_>,
        members: &[Member<'_>],
        request: InstanceRequest<'_>,
    ) -> Result<Option<Self>, CurveInstanceError> {
        let definition = curve.member.definition();
        let Some(collateral_currency) = foreign_collateral(&curve.member.construction, definition)
        else {
            return Ok(None);
        };
        let is_collateral_discount = |currency: Currency, role: &CurveRole| {
            currency == collateral_currency
                && *role
                    == CurveRole::Discount {
                        collateral_currency,
                    }
        };
        let mut discounts = keys_where(
            definition.depends_on.iter(),
            members,
            request,
            is_collateral_discount,
        );
        let (Some(collateral_discount), None) = (discounts.next(), discounts.next()) else {
            return Err(CurveInstanceError::Invalid(
                "a curve under another currency's collateral depends on one discount curve of that currency, collateralised in it",
            ));
        };
        Ok(Some(Self {
            currency: definition.currency,
            collateral_currency,
            own: key(&definition.curve_id, request.stamp),
            collateral_discount,
        }))
    }

    /// The curve `currency`'s cash is discounted on under the collateral.
    fn discount(&self, currency: Currency) -> Result<CurveKey, CurveInstanceError> {
        if currency == self.currency {
            Ok(self.own.clone())
        } else if currency == self.collateral_currency {
            Ok(self.collateral_discount.clone())
        } else {
            Err(CurveInstanceError::Invalid(
                "a cross-currency leg is in its curve's currency or its collateral's",
            ))
        }
    }
}

/// The library keys of the curves among `ids` whose currency and role are wanted, in order:
/// each a member of the build or a curve another group built.
fn keys_where<'i>(
    ids: impl Iterator<Item = &'i CurveId> + 'i,
    members: &'i [Member<'i>],
    request: InstanceRequest<'i>,
    is_wanted: impl Fn(Currency, &CurveRole) -> bool + 'i,
) -> impl Iterator<Item = CurveKey> + 'i {
    ids.filter(move |id| {
        let member = members.iter().find(|member| member.curve_id() == *id);
        match (member, request.upstream.curve(id)) {
            (Some(member), _) => is_wanted(member.definition().currency, &member.construction.role),
            (None, Some(built)) => is_wanted(built.recipe().currency, &built.recipe().role),
            (None, None) => false,
        }
    })
    .map(move |id| request.key(id))
}

/// A two-leg basis convention's legs and the one its quote's spread is on: the leg paying
/// `spread_index_id`. `refusal` names the convention when no one leg pays it.
fn basis_legs<'c>(
    convention: &'c RatesConvention,
    spread_index_id: &ReferenceDataId,
    refusal: &'static str,
) -> Result<(&'c LegConvention, &'c LegConvention, BasisQuotedLeg), CurveInstanceError> {
    let [pay, receive] = convention.legs.as_slice() else {
        return Err(CurveInstanceError::Invalid(
            "a basis swap's convention has two legs",
        ));
    };
    let pays_spread = |leg: &LegConvention| matches!(&leg.rate, LegRate::Floating { rate_index } if &rate_index.id == spread_index_id);
    let quoted_leg = match (pays_spread(pay), pays_spread(receive)) {
        (true, false) => BasisQuotedLeg::Pay,
        (false, true) => BasisQuotedLeg::Receive,
        _ => return Err(CurveInstanceError::Invalid(refusal)),
    };
    Ok((pay, receive, quoted_leg))
}

/// A rate node's quote as a decimal rate, for a swap's fixed rate or a basis spread.
fn decimal_rate(node: &ResolvedNode<'_>) -> Result<Decimal, CurveInstanceError> {
    Decimal::from_f64_retain(node.quote()?.decimal_rate()?).ok_or(CurveInstanceError::Invalid(
        "a rate quote is a finite decimal",
    ))
}

/// A rate curve's recipe and the revision of each helper's value.
fn rate_recipe(
    curve: &Calibrated<'_, '_>,
    fit: &RateFit,
    projection: Option<(&CurveId, String)>,
    members: &[Member<'_>],
    nodes: Vec<ResolvedNode<'_>>,
    calendars: &mut Calendars,
    request: InstanceRequest<'_>,
) -> Result<(RateCurveRecipe, Vec<Version>), CurveInstanceError> {
    let definition = curve.member.definition();
    let own = key(&definition.curve_id, request.stamp);
    // What the curve's instruments read: itself, its own overnight projection, then the
    // curves it depends on, whichever of them first has the role.
    let reads = |wanted: &dyn Fn(&CurveRole) -> bool| {
        let ids = std::iter::once(&definition.curve_id)
            .chain(projection.as_ref().map(|(id, _)| *id))
            .chain(&definition.depends_on);
        keys_where(ids, members, request, |_, role| wanted(role)).next()
    };
    let discount = reads(&|role| matches!(role, CurveRole::Discount { .. }));
    let project = |index: &RateIndexDefinition| {
        dates::check_index_currency(index, definition.currency)?;
        reads(&|role| matches!(role, CurveRole::Projection { index_id } if index_id == index.index_id.as_str()))
            .ok_or(CurveInstanceError::Invalid(
                "a floating leg's index is projected by its curve or one it depends on",
            ))
    };
    let cross_currency = CrossCurrencyCurves::of(curve, members, request)?;
    let foreign_curves = || {
        cross_currency.as_ref().ok_or(CurveInstanceError::Invalid(
            "FX and cross-currency nodes fit a curve under another currency's collateral",
        ))
    };
    // A cross-currency leg's index is projected by a curve this one depends on, in the
    // index's currency.
    let project_in_currency = |index: &RateIndexDefinition| {
        keys_where(definition.depends_on.iter(), members, request, |currency, role| {
            currency == index.currency
                && matches!(role, CurveRole::Projection { index_id } if index_id == index.index_id.as_str())
        })
        .next()
            .ok_or(CurveInstanceError::Invalid(
                "a cross-currency leg's index is projected in its currency by a curve its curve depends on",
            ))
    };
    // An FX spot is no helper: it is the spot its curve's forwards run from, dated by its
    // convention, which admission makes theirs.
    let mut spots = Vec::new();
    let mut nodes = nodes;
    nodes.retain(|node| match &node.observable.kind {
        ObservableKind::FxSpot { pair } => {
            let spot = FxSpot {
                base: pair.base,
                quote: pair.quote,
                rate: node.value,
            };
            spots.push((spot, node.observable));
            false
        }
        _ => true,
    });
    let (fx_spot, fx_dating) = match spots.as_slice() {
        [(spot, observable)] => {
            let fx = dates::fx_convention(observable, request)?;
            let base = calendars.note(&fx.base_calendar_id, request)?;
            let quote = calendars.note(&fx.quote_calendar_id, request)?;
            let dating = dates::FxDating::new(fx, base, quote, request.reference_date)?;
            (Some(*spot), Some(dating))
        }
        _ => (None, None),
    };
    let mut terms = Vec::with_capacity(nodes.len());
    for node in &mut nodes {
        let observable = node.observable;
        // Each arm gives its helper and its last date, which the capture's calendars cover
        // and the node's pillar is taken from.
        let (helper_terms, last_date) = match &observable.kind {
            ObservableKind::Deposit { .. } | ObservableKind::Fra { .. } => {
                let instrument = dates::money_market_terms(observable, curve.member, request)?;
                let calendar = calendars
                    .note(&instrument.leg.calendar_id, request)?
                    .pin()
                    .clone();
                if let Some(index) = instrument.index {
                    calendars.observe(index, request)?;
                }
                let end = instrument.terms.period().1;
                (
                    RateCalibrationTerms::MoneyMarket(DatedRateHelper {
                        terms: instrument.terms,
                        curve: own.clone(),
                        calendar,
                    }),
                    end,
                )
            }
            ObservableKind::Ois { .. } | ObservableKind::Swap { .. } => {
                let setup = swap_setup(fit, &discount, observable, definition.currency, request)?;
                let SwapLegs { fixed, floating } = swap_legs(setup.convention)?;
                let swap_dates = setup.swap_dates;
                let last = last_payment(fixed, floating, swap_dates, request)?;
                let fixed = leg_terms(fixed, swap_dates, setup.swaps, calendars, request)?;
                let swap = SwapTerms {
                    schema_version: 1,
                    trade_id: trade_id(node.node)?,
                    version: first_version()?,
                    currency: definition.currency,
                    side: setup.swaps.side,
                    effective_date: swap_dates.start,
                    maturity_date: swap_dates.end,
                    fixed: FixedLegTerms {
                        rates: profile(&fixed, decimal_rate(node)?),
                        leg: fixed,
                    },
                    floating: floating_terms(
                        floating,
                        swap_dates,
                        fit,
                        Decimal::ZERO,
                        calendars,
                        request,
                        &project,
                    )?,
                    collateral: setup.collateral,
                };
                (RateCalibrationTerms::Swap(Box::new(swap)), last)
            }
            ObservableKind::TenorBasis {
                basis_rate_index_id,
                ..
            } => {
                let setup = swap_setup(fit, &discount, observable, definition.currency, request)?;
                let (pay, receive, quoted_leg) = basis_legs(
                    setup.convention,
                    basis_rate_index_id,
                    "one leg of a basis swap pays the basis index",
                )?;
                let spread = decimal_rate(node)?;
                let swap_dates = setup.swap_dates;
                let mut leg = |convention: &LegConvention, quoted: BasisQuotedLeg| {
                    floating_terms(
                        convention,
                        swap_dates,
                        fit,
                        if quoted == quoted_leg {
                            spread
                        } else {
                            Decimal::ZERO
                        },
                        calendars,
                        request,
                        &project,
                    )
                };
                let pay_leg = leg(pay, BasisQuotedLeg::Pay)?;
                let receive_leg = leg(receive, BasisQuotedLeg::Receive)?;
                let last = last_payment(pay, receive, swap_dates, request)?;
                let basis = BasisSwapTerms {
                    schema_version: 1,
                    trade_id: trade_id(node.node)?,
                    version: first_version()?,
                    currency: definition.currency,
                    effective_date: swap_dates.start,
                    maturity_date: swap_dates.end,
                    pay: pay_leg,
                    receive: receive_leg,
                    collateral: setup.collateral,
                };
                (
                    RateCalibrationTerms::BasisSwap {
                        terms: Box::new(basis),
                        quoted_leg,
                    },
                    last,
                )
            }
            ObservableKind::CrossCurrencyBasis { rate_index_id, .. } => {
                let curves = foreign_curves()?;
                let swaps = fit.swap_terms()?;
                let convention = dates::convention(observable, request)?;
                let swap_dates = dates::swap_dates(observable, convention, request)?;
                // A spot schedule starts at spot by construction.
                let is_from_spot =
                    matches!(observable.schedule, Some(ObservableSchedule::Spot { .. }))
                        || swap_dates.start == dates::spot_date(convention, request)?;
                if !is_from_spot {
                    return Err(CurveInstanceError::Unsupported {
                        kind: "forward-starting cross-currency basis swap",
                        reason:
                            "no source fixes the FX rate between its notionals at a forward start",
                    });
                }
                let (pay, receive, quoted_leg) = basis_legs(
                    convention,
                    rate_index_id,
                    "one leg of a cross-currency basis swap pays its spread index",
                )?;
                let spread = decimal_rate(node)?;
                let mut leg = |convention: &LegConvention, side: BasisQuotedLeg| {
                    let LegRate::Floating { rate_index } = &convention.rate else {
                        return Err(CurveInstanceError::Invalid(
                            "a cross-currency basis swap's legs are floating",
                        ));
                    };
                    let currency = dates::rate_index(rate_index, request)?.currency;
                    let floating = floating_terms(
                        convention,
                        swap_dates,
                        fit,
                        if side == quoted_leg {
                            spread
                        } else {
                            Decimal::ZERO
                        },
                        calendars,
                        request,
                        &project_in_currency,
                    )?;
                    Ok::<_, CurveInstanceError>(convention_swap::cross_currency_leg(
                        convention.notional,
                        floating,
                        currency,
                        curves.discount(currency)?,
                        curves.collateral_currency,
                    )?)
                };
                let pay_leg = leg(pay, BasisQuotedLeg::Pay)?;
                let receive_leg = leg(receive, BasisQuotedLeg::Receive)?;
                if pay_leg.currency == receive_leg.currency {
                    return Err(CurveInstanceError::Invalid(
                        "a cross-currency basis swap's legs are in two currencies",
                    ));
                }
                // Each leg's notional is out between that leg's own accrual dates.
                if pay_leg.floating.leg().notionals != receive_leg.floating.leg().notionals {
                    return Err(CurveInstanceError::Invalid(
                        "a cross-currency basis swap exchanges both notionals on the same dates",
                    ));
                }
                let last = last_payment(pay, receive, swap_dates, request)?;
                let swap = CrossCurrencyBasisSwapTerms {
                    schema_version: 1,
                    trade_id: trade_id(node.node)?,
                    version: first_version()?,
                    effective_date: swap_dates.start,
                    maturity_date: swap_dates.end,
                    pay: pay_leg,
                    receive: receive_leg,
                    collateral: CrossCurrencyCollateral {
                        agreement: swaps.collateral_agreement.clone(),
                        currency: curves.collateral_currency,
                    },
                };
                (
                    RateCalibrationTerms::CrossCurrencyBasisSwap {
                        terms: Box::new(swap),
                        quoted_leg,
                    },
                    last,
                )
            }
            ObservableKind::FxSwapPoints { pair } => {
                let curves = foreign_curves()?;
                let fx = dates::fx_convention(observable, request)?;
                let dates = fx_dating
                    .as_ref()
                    .ok_or(CurveInstanceError::Invalid(
                        "a curve's FX forwards run from its one FX spot",
                    ))?
                    .dates(observable)?;
                let forward = FxForwardTerms {
                    base: pair.base,
                    quote: pair.quote,
                    spot_date: dates.start,
                    delivery_date: dates.end,
                    points_scale: fx.points_scale,
                    base_discount_curve: curves.discount(pair.base)?,
                    quote_discount_curve: curves.discount(pair.quote)?,
                };
                (
                    RateCalibrationTerms::FxForward(Box::new(forward)),
                    dates.end,
                )
            }
            ObservableKind::OisFuture { .. } => {
                let quoted = node.future.ok_or(CurveInstanceError::Invalid(
                    "an overnight index future names its contract",
                ))?;
                let dates::OvernightFuture {
                    future,
                    index,
                    last_rate,
                    ..
                } = quoted.terms;
                calendars.observe(index, request)?;
                let terms = RateFutureCalibrationTerms {
                    contract: future.contract.clone(),
                    projection_curve: project(index)?,
                    convexity: quoted.convexity,
                };
                (
                    RateCalibrationTerms::RateFuture(Box::new(terms)),
                    last_rate.end,
                )
            }
            ObservableKind::RateFuture { .. } => {
                return Err(CurveInstanceError::Unsupported {
                    kind: "term rate future node",
                    reason: "a term rate future ends on its fixing date, before its rate's own period starts, and no node is placed for one yet",
                })
            }
            kind => return Err(unsupported_kind(kind)),
        };
        calendars.reach(last_date);
        let pillar = pillar_of(node.node, last_date);
        node.pillar = Some(CurvePoint::Date(pillar));
        terms.push((helper_terms, pillar));
    }
    let kept = kept_after_clashes(&nodes);
    let mut helpers = Vec::new();
    let mut versions = Vec::new();
    for (node, (terms, pillar)) in retain_kept(nodes.into_iter().zip(terms).collect(), &kept) {
        versions.push(node.revision);
        helpers.push(RateCalibrationHelper {
            id: node.node.label.as_str().to_owned(),
            pillar,
            terms,
            quote: node.quote()?,
            tolerance: tolerance(node.node)?,
        });
    }
    // The spot is the recipe's exactly when a forward is fitted.
    let has_forward = helpers
        .iter()
        .any(|helper| matches!(helper.terms, RateCalibrationTerms::FxForward(_)));
    let fx_spot = fx_spot.filter(|_| has_forward);
    let recipe = RateCurveRecipe {
        curve: library_recipe(
            curve.member,
            curve.role.clone(),
            CurveSource::Helpers(helpers.iter().map(|helper| helper.id.clone()).collect()),
            request,
        ),
        pillars: increasing(helpers.iter().map(|helper| helper.pillar)),
        helpers,
        overnight_projection: projection.map(|(id, index_id)| OvernightProjectionBinding {
            key: key(id, request.stamp),
            index_id,
        }),
        bootstrap: fit.bootstrap,
        overlap_policy: fit.overlap_policy,
        fx_spot,
    };
    Ok((recipe, versions))
}

/// The fit's grid: each pillar once, in date order, whatever order the nodes are listed in.
fn increasing(pillars: impl IntoIterator<Item = Date>) -> Vec<Date> {
    pillars
        .into_iter()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// A node's pillar: its explicit date, or its instrument's `last`.
fn pillar_of(node: &NodeDefinition, last: Date) -> Date {
    match &node.date_rule {
        NodeDateRule::Explicit { date } => date.date(),
        _ => last,
    }
}

/// A helper's trade identity: its node's label.
fn trade_id(node: &NodeDefinition) -> Result<TradeId, CurveInstanceError> {
    TradeId::new(node.label.as_str())
        .map_err(|_| CurveInstanceError::Invalid("a node's label is a trade identity"))
}

/// The later of a swap's two last payments, read from each leg's generated
/// schedule, so a pillar pays when the swap does.
fn last_payment(
    one: &LegConvention,
    other: &LegConvention,
    swap_dates: UnadjustedDates,
    request: InstanceRequest<'_>,
) -> Result<Date, CurveInstanceError> {
    let paid = |leg: &LegConvention| -> Result<Date, CurveInstanceError> {
        let calendar = dates::resolved_calendar(&leg.calendar_id, request)?;
        Ok(convention_swap::last_payment(
            leg,
            &calendar,
            swap_dates,
            stub_type(leg.stub),
        )?)
    };
    Ok(paid(one)?.max(paid(other)?))
}

/// One leg's coupon terms, from its convention and the swap's declared terms.
fn leg_terms(
    leg: &LegConvention,
    swap_dates: UnadjustedDates,
    swaps: &SwapHelperTerms,
    calendars: &mut Calendars,
    request: InstanceRequest<'_>,
) -> Result<LegTerms, CurveInstanceError> {
    let calendar = calendars.note(&leg.calendar_id, request)?;
    Ok(convention_swap::leg_terms(
        leg,
        &calendar,
        swap_dates,
        stub_type(leg.stub),
        swaps,
    )?)
}

/// A floating leg's terms: compounded overnight, or reset on a term index under its
/// declared reset rules, paying `spread`, on the fixings `fit` may read.
fn floating_terms(
    leg: &LegConvention,
    swap_dates: UnadjustedDates,
    fit: &RateFit,
    spread: Decimal,
    calendars: &mut Calendars,
    request: InstanceRequest<'_>,
    project: &dyn Fn(&RateIndexDefinition) -> Result<CurveKey, CurveInstanceError>,
) -> Result<FloatingLegTerms, CurveInstanceError> {
    let LegRate::Floating { rate_index } = &leg.rate else {
        return Err(CurveInstanceError::Invalid(
            "a floating leg pays a rate index",
        ));
    };
    let index = dates::rate_index(rate_index, request)?;
    let index_calendar = calendars.observe(index, request)?;
    let swaps = fit.swap_terms()?;
    let terms = leg_terms(leg, swap_dates, swaps, calendars, request)?;
    let projection_curve = project(index)?;
    Ok(convention_swap::floating_terms(
        terms,
        FloatingIndex {
            index,
            calendar: index_calendar,
            projection_curve,
        },
        &swaps.term_resets,
        fit.history.fixing_policy(),
        spread,
    )?)
}

/// A repo curve's recipe.
fn cash_recipe(
    curve: &Calibrated<'_, '_>,
    fit: &CashFit,
    nodes: Vec<ResolvedNode<'_>>,
    calendars: &mut Calendars,
    request: InstanceRequest<'_>,
) -> Result<CashCalibrationInput, CurveInstanceError> {
    let CurveRole::Repo { collateral_id } = &curve.role else {
        return Err(CurveInstanceError::Unsupported {
            kind: "government or issuer spread curve of bond levels",
            reason: "bond-level nodes are not yet built into cash helpers from their bonds",
        });
    };
    let mut nodes = nodes;
    let mut loans = Vec::with_capacity(nodes.len());
    for node in &mut nodes {
        let ObservableKind::RepoRate {
            collateral_id: collateral,
            ..
        } = &node.observable.kind
        else {
            return Err(unsupported_kind(&node.observable.kind));
        };
        if collateral.as_str() != collateral_id {
            return Err(CurveInstanceError::Invalid(
                "a repo node's collateral is its curve's",
            ));
        }
        let convention = dates::convention(node.observable, request)?;
        let leg = dates::first_leg(convention)?;
        let instrument = dates::instrument_dates(node.observable, convention, request)?;
        let calendar = calendars.note(&leg.calendar_id, request)?.pin().clone();
        calendars.reach(instrument.end);
        let pillar = pillar_of(node.node, instrument.end);
        node.pillar = Some(CurvePoint::Date(pillar));
        loans.push((leg, calendar, instrument, pillar));
    }
    let kept = kept_after_clashes(&nodes);
    let mut helpers = Vec::new();
    let mut helper_calendars = Vec::new();
    let mut pillars = Vec::new();
    for (node, (leg, calendar, instrument, pillar)) in
        retain_kept(nodes.into_iter().zip(loans).collect(), &kept)
    {
        pillars.push(pillar);
        helper_calendars.push(CashHelperCalendars::Repo {
            pin: calendar.clone(),
        });
        helpers.push(CashCalibrationHelper::Repo {
            input: RepoLoanHelper {
                id: node.node.label.as_str().to_owned(),
                quote_version: node.revision,
                collateral_id: collateral_id.clone(),
                calendar,
                start_date: instrument.start,
                end_date: instrument.end,
                day_count: leg.day_count,
                quote: node.quote()?,
                tolerance: tolerance(node.node)?,
            },
        });
    }
    Ok(CashCalibrationInput {
        recipe: CashCurveRecipe {
            curve: library_recipe(
                curve.member,
                curve.role.clone(),
                CurveSource::Helpers(
                    helpers
                        .iter()
                        .map(|helper| helper.id().to_owned())
                        .collect(),
                ),
                request,
            ),
            pillars: increasing(pillars),
            helpers,
            bootstrap: fit.bootstrap,
            basis_model: None,
            overlap: fit.overlap,
        },
        calendars: helper_calendars,
    })
}

/// The typed refusal for a node kind no calibration builds yet.
pub(super) fn unsupported_kind(kind: &ObservableKind) -> CurveInstanceError {
    let (kind, reason) = match kind {
        ObservableKind::CdsParSpread { .. } | ObservableKind::CdsUpfront { .. } => (
            "CDS node",
            "a CDS's dates and terms come from a CDS convention, which the convention master does not hold yet",
        ),
        ObservableKind::BondLevel { .. } => (
            "bond-level node",
            "bond-level nodes are not yet built into cash helpers from their bonds",
        ),
        _ => (
            "node",
            "its kind is not one this curve's fit family calibrates",
        ),
    };
    CurveInstanceError::Unsupported { kind, reason }
}
