//! Calibrated curve instances: a group's calibrated definitions become the library's own
//! calibration input, fitted once and captured with its diagnostics for replay.
//!
//! Each node is a full instrument. Its dates come from its observable's schedule and
//! rates convention, and the terms no convention holds (notional, direction, rounding,
//! fixing eligibility, collateral agreement, term reset rules) are the definition's
//! declared fit settings. Nothing is inferred from a currency or an index name.

use std::collections::{BTreeMap, BTreeSet};

use convex::cash_calibration::{
    CashBootstrapSettings, CashCalibrationHelper, CashCurveRecipe, CashOverlapPolicy,
    RepoLoanHelper,
};
use convex::credit_calibration::CdsBootstrapSettings;
use convex::library::{
    CalendarInput, CalibrationContext, CalibrationInput, CashCalibrationInput, CashHelperCalendars,
    LibraryInputs, RateCalibrationInput,
};
use convex::rate_calibration::{
    DatedRateHelper, OvernightProjectionBinding, RateBootstrapSettings, RateCalibrationHelper,
    RateCalibrationTerms, RateCurveRecipe, RateOverlapPolicy,
};
use convex::rates::basis::{BasisQuotedLeg, BasisSwapTerms};
use convex::rates::{
    CashflowContext, CollateralTerms, FixedLegTerms, FixingPolicy, FloatingLegTerms,
    FloatingProfiles, LegCalendarPins, LegTerms, OvernightLegTerms, SwapSide, SwapTerms,
    TermLegTerms, TermRatePeriod, TermResetTerms,
};
use convex_core::calendars::BusinessDayConvention;
use convex_core::cashflows::{
    CashRounding, DateOffset, DateRules, DatedValue, NegativeCouponPolicy, OvernightConvention,
    PaymentDateEntitlement, ScheduleSpec, StubType,
};
use convex_core::contracts::{
    CurveId, ExactDecimal, IndexId, InputVersion, ReferenceDataId, TradeId, UtcTimestamp, Version,
};
use convex_core::fixings::{FixingContext, FixingRequirement, UnpublishedFixingPolicy};
use convex_core::Date;
use convex_curves::contracts::{
    CalibrationMode, CurveKey, CurvePoint, CurveRecipe, CurveRole, CurveSource,
    FitNumericalControls, MoneyMarketTerms,
};
use convex_ports::calibration::{CalibrationCurvePin, SnapshotCalibration};
use convex_ports::curve_definition::{CurveForm, NodeDateRule, NodeDefinition};
use convex_ports::market_data_keys::{ObservableDefinition, ObservableKind};
use convex_ports::reference_master::{
    BondCalendar, BondStub, LegConvention, LegRate, RateIndexDefinition, RateIndexKind,
    RatesConvention, ReferencePin,
};
use convex_ports::reference_repository::ReferenceError;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use super::construction::{invalid, DefinitionRole};
use super::{
    dates, first_version, input_versions, kept_after_clashes, key, latest_and_worst,
    library_recipe, resolve_nodes, retain_kept, tolerance, Construction, CurveInstanceError,
    InstanceRequest, Member, ResolvedNode,
};

/// Calendar days a holiday table reaches past the last instrument date, so payment
/// lags and fixing offsets stay inside it.
const CALENDAR_MARGIN_DAYS: i64 = 400;

/// Most publication decisions one capture holds: the library's calibration input holds
/// at most this many items in one collection.
const MAX_PUBLICATIONS: usize = 4_096;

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
    /// Which fixings the fit may read.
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
    /// An observation not yet due for publication.
    pub unpublished: UnpublishedFixingPolicy,
    /// Whether preliminary revisions are ineligible.
    pub final_only: bool,
    /// Cash due on the reference date.
    pub on_payment: PaymentDateEntitlement,
}

/// The terms of a calibrated curve's swaps that no rates convention holds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SwapHelperTerms {
    /// Each swap's notional, above 0.
    pub notional: ExactDecimal,
    /// The fixed rate's direction.
    pub side: SwapSide,
    /// Cash rounding after each coupon.
    pub rounding: CashRounding,
    /// Treatment of a negative coupon.
    pub negative_coupons: NegativeCouponPolicy,
    /// Floating-leg fixing eligibility.
    pub fixing_policy: FixingPolicy,
    /// The collateral agreement every swap is under.
    pub collateral_agreement: convex::rates::ReferencePin,
    /// Reset rules for each term rate index a swap pays.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub term_resets: Vec<TermResetSettings>,
}

/// One term rate index's reset rules.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TermResetSettings {
    /// The rate index resource.
    pub rate_index_id: ReferenceDataId,
    /// The index's tenor, in months.
    pub tenor_months: u32,
    /// Over which period each fixing's rate runs.
    pub rate_period: TermRatePeriod,
    /// Reset date adjustment.
    pub reset_adjustment: BusinessDayConvention,
    /// Fixing date adjustment, after the index's fixing offset.
    pub fixing_adjustment: BusinessDayConvention,
    /// The index tenor's end-of-month rule.
    pub index_end_of_month: bool,
    /// The index tenor's end adjustment.
    pub index_end_adjustment: BusinessDayConvention,
}

impl FitSettings {
    /// Admit the settings against their curve's construction: a piecewise fit, and only
    /// one, has its bracket; a swap's notional is above 0; and the family fits the role. A
    /// role the library cannot build yet is refused when built.
    pub(super) fn admit(&self, construction: &Construction) -> Result<(), ReferenceError> {
        let DefinitionRole::Library(role) = &construction.role else {
            return Ok(());
        };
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

/// A rate index's publication rule, on its pinned calendar.
#[derive(Clone, PartialEq)]
struct PublicationRule {
    calendar: convex::rates::ReferencePin,
    lag: i32,
    seconds: u32,
}

/// Every calendar a capture reads, by pin, with the code that implements it, and the
/// publication rule of every rate index its floating legs observe.
#[derive(Default)]
struct Calendars {
    codes: BTreeMap<(ReferenceDataId, Version), BondCalendar>,
    indices: BTreeMap<IndexId, PublicationRule>,
    last: Option<Date>,
}

impl Calendars {
    fn note(&mut self, pin: &ReferencePin, code: BondCalendar) -> Result<(), CurveInstanceError> {
        match self.codes.insert((pin.id.clone(), pin.version), code) {
            Some(held) if held != code => Err(CurveInstanceError::Invalid(
                "one calendar pin carries one code",
            )),
            _ => Ok(()),
        }
    }

    /// Record a rate index whose fixings a leg observes: its calendar and its
    /// publication rule.
    fn observe(&mut self, index: &RateIndexDefinition) -> Result<(), CurveInstanceError> {
        self.note(&index.calendar, index.calendar_code)?;
        let rule = PublicationRule {
            calendar: rates_pin(&index.calendar),
            lag: index.publication_lag_business_days as i32,
            seconds: index.publication_utc_seconds,
        };
        if self
            .indices
            .insert(index.index_id.clone(), rule.clone())
            .is_some_and(|held| held != rule)
        {
            return Err(CurveInstanceError::Invalid(
                "one index publishes by one rule in a capture",
            ));
        }
        Ok(())
    }

    fn reach(&mut self, date: Date) {
        self.last = Some(self.last.map_or(date, |last| last.max(date)));
    }

    /// The library's holiday table for each pin, over the capture's dates.
    fn tables(&self, reference_date: Date) -> Result<Vec<CalendarInput>, CurveInstanceError> {
        let end = self
            .last
            .unwrap_or(reference_date)
            .add_days(CALENDAR_MARGIN_DAYS);
        let start = reference_date.add_days(-CALENDAR_MARGIN_DAYS);
        self.codes
            .iter()
            .map(|((id, version), code)| {
                let calendar = dates::native_calendar(*code)?;
                let pin = convex::rates::ReferencePin {
                    id: id.clone(),
                    version: *version,
                };
                crate::optional_valuation::holiday_table(calendar.as_ref(), pin, start, end)
                    .map_err(|_| {
                        CurveInstanceError::Invalid("a calendar's weekends are Saturday and Sunday")
                    })
            })
            .collect()
    }
}

fn rates_pin(pin: &ReferencePin) -> convex::rates::ReferencePin {
    convex::rates::ReferencePin {
        id: pin.id.clone(),
        version: pin.version,
    }
}

/// Build the calibration capture of a build's calibrated members, over the native curves
/// the build wrote.
pub(super) fn build(
    members: &[Member<'_>],
    natives: &[convex_ports::snapshot::SnapshotCurveRecipe],
    request: InstanceRequest<'_>,
) -> Result<SnapshotCalibration, CurveInstanceError> {
    let curves: Vec<Calibrated<'_, '_>> = members
        .iter()
        .filter_map(|member| Some((member, member.construction.fit.as_ref()?)))
        .map(|(member, fit)| {
            Ok(Calibrated {
                member,
                role: member.construction.library_role()?.clone(),
                fit,
            })
        })
        .collect::<Result<_, CurveInstanceError>>()?;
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
        match curve.fit {
            FitSettings::Rates(fit) => {
                if history.replace(fit.history).is_some_and(|held| held != fit.history) {
                    return Err(CurveInstanceError::Invalid(
                        "one group's rate curves share their history policy",
                    ));
                }
                let projection = overnight_projection(curve, members)?;
                if let Some((projection, _)) = &projection {
                    pins.push((*projection).clone());
                }
                let (recipe, versions) =
                    rate_recipe(curve, fit, projection, members, nodes, &mut calendars, request)?;
                rates.push(RateCalibrationInput {
                    futures_calendar_stamps: vec![None; recipe.helpers.len()],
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
    // The native curves the capture embeds count towards its time and quality.
    let native_dependencies = native_inputs(&curves, &pins, natives)?;
    read.extend(
        native_dependencies
            .iter()
            .map(|(record, _)| (record.source_time, record.quality)),
    );
    pins.extend(
        native_dependencies
            .iter()
            .map(|(record, _)| record.curve_id.clone()),
    );
    let (source_time, quality) = latest_and_worst(read.into_iter()).ok_or(
        CurveInstanceError::Invalid("a calibrated curve reads a value"),
    )?;
    // The build's one instant, which a snapshot of its recipes and this capture is at.
    let as_of = natives
        .iter()
        .map(|record| record.source_time)
        .fold(source_time, UtcTimestamp::max);
    let known_at = request.stamp.recorded_at;
    let tables = calendars.tables(request.reference_date)?;
    let context = history.map(|history| CashflowContext {
        fixings: FixingContext {
            valuation_date: request.reference_date,
            known_at,
            unpublished: history.unpublished,
            final_only: history.final_only,
        },
        on_payment: history.on_payment,
    });
    let publications = match context {
        Some(context) => publications(&rates, &tables, &calendars, context)?,
        None => vec![],
    };
    let inputs = LibraryInputs {
        calendars: tables,
        helper_calendars: vec![],
        curves: native_dependencies
            .into_iter()
            .map(|(_, recipe)| recipe)
            .collect(),
        calibration: Some(Box::new(CalibrationInput {
            rates,
            credit: vec![],
            cash,
            rate_context: context.map(|cashflows| CalibrationContext { cashflows, as_of }),
            controls: controls.unwrap_or_default(),
        })),
        fixings: vec![],
        publications,
    };
    let mut seen = BTreeSet::new();
    let mut versions: Vec<InputVersion> = Vec::new();
    // Every curve in the capture names its definition, a fitted projection's included.
    for member in members.iter().filter(|m| pins.contains(m.curve_id())) {
        for version in input_versions(member.version, request)? {
            if seen.insert((version.kind.clone(), version.id.clone())) {
                versions.push(version);
            }
        }
    }
    let unsealed = SnapshotCalibration {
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
        inputs: serde_json::to_value(&inputs)?,
        expected: serde_json::json!({}),
    };
    crate::calibration_replay::capture_calibration(unsealed, as_of, known_at)
        .map_err(|error| CurveInstanceError::Calibration(Box::new(error)))
}

/// Every publication decision the rate curves' FRAs and swaps need: an FRA's one fixing,
/// and each swap's outstanding observations as the library lists them, on the capture's own holiday tables, and each index's
/// publication rule times them on the same tables.
fn publications(
    rates: &[RateCalibrationInput],
    tables: &[CalendarInput],
    calendars: &Calendars,
    context: CashflowContext,
) -> Result<Vec<FixingRequirement>, CurveInstanceError> {
    use convex::rates::basis::{BasisLegCalendars, BasisSwapCalendars};
    use convex::rates::{CalendarBinding, LegCalendars, SwapCalendars};
    let table = |pin: &convex::rates::ReferencePin| {
        tables
            .iter()
            .find(|table| &table.pin == pin)
            .ok_or(CurveInstanceError::Invalid(
                "every pinned calendar has a holiday table",
            ))
    };
    let binding =
        |pin: &convex::rates::ReferencePin| -> Result<CalendarBinding<'_>, CurveInstanceError> {
            let table = table(pin)?;
            Ok(CalendarBinding {
                pin: &table.pin,
                calendar: table,
            })
        };
    let leg_calendars = |pins: &LegCalendarPins| -> Result<LegCalendars<'_>, CurveInstanceError> {
        Ok(LegCalendars {
            accrual: binding(&pins.accrual)?,
            payment: binding(&pins.payment)?,
        })
    };
    let floating_calendars =
        |leg: &FloatingLegTerms| -> Result<BasisLegCalendars<'_>, CurveInstanceError> {
            Ok(match leg {
                FloatingLegTerms::Term(term) => BasisLegCalendars {
                    leg: leg_calendars(&term.leg.calendars)?,
                    reset: Some(binding(&term.resets.reset_calendar)?),
                    fixing: Some(binding(&term.resets.fixing_calendar)?),
                    observation: None,
                },
                FloatingLegTerms::Overnight(overnight) => BasisLegCalendars {
                    leg: leg_calendars(&overnight.leg.calendars)?,
                    reset: None,
                    fixing: None,
                    observation: Some(binding(&overnight.observation_calendar)?),
                },
            })
        };
    let rules: BTreeMap<&IndexId, (&CalendarInput, &PublicationRule)> = calendars
        .indices
        .iter()
        .map(|(index, rule)| Ok((index, (table(&rule.calendar)?, rule))))
        .collect::<Result<_, CurveInstanceError>>()?;
    let publication = |index: &IndexId, date: Date| {
        let (calendar, rule) = rules.get(index).ok_or_else(|| {
            convex_core::cashflows::CashflowError::InvalidTerms {
                field: "publication",
                reason: "an observation of an index no leg pays".into(),
            }
        })?;
        crate::floating_valuation::expected_publication(*calendar, date, rule.lag, rule.seconds)
    };
    let mut needed = BTreeMap::new();
    for rate in rates {
        for helper in &rate.recipe.helpers {
            let requirements = match &helper.terms {
                RateCalibrationTerms::Swap(terms) => {
                    let floating = floating_calendars(&terms.floating)?;
                    terms
                        .as_ref()
                        .clone()
                        .build(&SwapCalendars {
                            fixed: leg_calendars(&terms.fixed.leg.calendars)?,
                            floating: floating.leg,
                            reset: floating.reset,
                            fixing: floating.fixing,
                            observation: floating.observation,
                        })?
                        .fixing_requirements(context, publication)?
                }
                RateCalibrationTerms::BasisSwap { terms, .. } => terms
                    .as_ref()
                    .clone()
                    .build(&BasisSwapCalendars {
                        pay: floating_calendars(&terms.pay)?,
                        receive: floating_calendars(&terms.receive)?,
                    })?
                    .fixing_requirements(context, publication)?,
                RateCalibrationTerms::MoneyMarket(helper) => match &helper.terms {
                    MoneyMarketTerms::Fra {
                        index_id,
                        fixing_date,
                        ..
                    } => {
                        let index_id = IndexId::new(index_id.clone()).map_err(|_| {
                            CurveInstanceError::Invalid("an FRA names its rate index")
                        })?;
                        vec![FixingRequirement {
                            expected_publication: publication(&index_id, *fixing_date)
                                .map_err(convex::rates::SwapError::from)?,
                            index_id,
                            observation_date: *fixing_date,
                        }]
                    }
                    MoneyMarketTerms::Deposit { .. } => vec![],
                },
                RateCalibrationTerms::RateFuture(_) => vec![],
            };
            for requirement in requirements {
                needed.insert(
                    (requirement.index_id.clone(), requirement.observation_date),
                    requirement,
                );
            }
        }
    }
    if needed.len() > MAX_PUBLICATIONS {
        return Err(CurveInstanceError::Unsupported {
            kind: "calibrated curve observing more fixings than a capture holds",
            reason: "the library's calibration input holds at most 4,096 publication decisions, about 16 years of one overnight index's daily fixings",
        });
    }
    Ok(needed.into_values().collect())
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

/// The native curves the capture holds, as library recipes in the order the build wrote
/// them: those a calibrated curve depends on, and every native curve connected to one by
/// dependencies, since a stored recipe cannot read a curve held in a capture. The `fitted`
/// curves come from the fit itself.
fn native_inputs<'n>(
    curves: &[Calibrated<'_, '_>],
    fitted: &[CurveId],
    natives: &'n [convex_ports::snapshot::SnapshotCurveRecipe],
) -> Result<Vec<(&'n convex_ports::snapshot::SnapshotCurveRecipe, CurveRecipe)>, CurveInstanceError>
{
    let mut recipes = natives
        .iter()
        .map(|record| Ok((record, CurveRecipe::deserialize(&record.recipe)?)))
        .collect::<Result<Vec<_>, CurveInstanceError>>()?;
    let mut held: BTreeSet<String> = curves
        .iter()
        .flat_map(|curve| &curve.member.definition().depends_on)
        .filter(|id| !fitted.contains(id))
        .map(|id| id.as_str().to_owned())
        .collect();
    let mut before = 0;
    while held.len() != before {
        before = held.len();
        for (record, recipe) in &recipes {
            let dependencies = || recipe.dependencies.iter().map(|key| key.id.clone());
            if held.contains(record.curve_id.as_str())
                || dependencies().any(|id| held.contains(&id))
            {
                held.insert(record.curve_id.as_str().to_owned());
                held.extend(dependencies());
            }
        }
    }
    recipes.retain(|(record, _)| held.contains(record.curve_id.as_str()));
    Ok(recipes)
}

/// A rate curve's zero-basis overnight projection: the one group member of the
/// overnight projection form over it, with the index its projection role names.
fn overnight_projection<'m>(
    curve: &Calibrated<'_, '_>,
    members: &'m [Member<'_>],
) -> Result<Option<(&'m CurveId, String)>, CurveInstanceError> {
    let mut projections = members.iter().filter_map(|member| {
        match (&member.definition().form, &member.construction.role) {
            (
                CurveForm::OvernightProjection { discount },
                DefinitionRole::Library(CurveRole::Projection { index_id }),
            ) if discount == curve.member.curve_id() => Some((member, index_id.clone())),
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
    // The fit takes only the projection's index, and the rest from its discount curve.
    let methods = |member: &Member<'_>| {
        let construction = &member.construction;
        (
            member.definition().currency,
            construction.time_basis,
            construction.interpolation,
            construction.extrapolation,
        )
    };
    if methods(member) != methods(curve.member) {
        return Err(CurveInstanceError::Invalid(
            "an overnight projection has its discount curve's currency, time basis, interpolation and extrapolation",
        ));
    }
    Ok(Some((member.curve_id(), index_id)))
}

/// What every swap or basis swap node of a curve shares: its declared terms, the
/// discount curve it is collateralized on, and its instrument's convention and dates.
struct SwapSetup<'a> {
    swaps: &'a SwapHelperTerms,
    convention: &'a RatesConvention,
    instrument: dates::InstrumentDates,
    collateral: CollateralTerms,
}

fn swap_setup<'a>(
    fit: &'a RateFit,
    discount: &Option<CurveKey>,
    observable: &ObservableDefinition,
    currency: convex_core::Currency,
    request: InstanceRequest<'a>,
) -> Result<SwapSetup<'a>, CurveInstanceError> {
    let swaps = fit.swaps.as_ref().ok_or(CurveInstanceError::Invalid(
        "a curve with a swap node declares its swap terms",
    ))?;
    let discount = discount.clone().ok_or(CurveInstanceError::Invalid(
        "a swap is collateralized on a discount curve in its group",
    ))?;
    let convention = dates::convention(observable, request)?;
    let instrument = dates::instrument_dates(observable, convention, request)?;
    Ok(SwapSetup {
        swaps,
        convention,
        instrument,
        collateral: CollateralTerms {
            agreement: swaps.collateral_agreement.clone(),
            currency,
            discount_curve: discount,
        },
    })
}

/// A rate node's quote as a decimal rate, for a swap's fixed rate or a basis spread.
fn decimal_rate(node: &ResolvedNode<'_>) -> Result<Decimal, CurveInstanceError> {
    Decimal::from_f64_retain(node.quote.decimal_rate()?).ok_or(CurveInstanceError::Invalid(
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
        std::iter::once(&definition.curve_id)
            .chain(projection.as_ref().map(|(id, _)| *id))
            .chain(&definition.depends_on)
            .find(|id| {
                members.iter().any(|member| {
                    member.curve_id() == *id
                        && matches!(&member.construction.role, DefinitionRole::Library(role) if wanted(role))
                })
            })
            .map(|id| key(id, request.stamp))
    };
    let discount = reads(&|role| matches!(role, CurveRole::Discount { .. }));
    let project = |index: &RateIndexDefinition| {
        dates::in_currency(index, definition.currency)?;
        reads(&|role| matches!(role, CurveRole::Projection { index_id } if index_id == index.index_id.as_str()))
            .ok_or(CurveInstanceError::Invalid(
                "a floating leg's index is projected by its curve or one it depends on",
            ))
    };
    let mut nodes = nodes;
    let mut terms = Vec::with_capacity(nodes.len());
    for node in &mut nodes {
        let observable = node.observable;
        let (helper_terms, pillar) = match &observable.kind {
            ObservableKind::Deposit { .. } | ObservableKind::Fra { .. } => {
                let instrument = dates::money_market_terms(
                    observable,
                    request,
                    curve.member.construction.fra_settlement,
                    definition.currency,
                )?;
                calendars.note(&instrument.leg.calendar, instrument.leg.calendar_code)?;
                if let Some(index) = instrument.index {
                    calendars.observe(index)?;
                }
                let pillar = pillar_of(node.node, instrument.terms.period().1);
                calendars.reach(instrument.terms.period().1);
                (
                    RateCalibrationTerms::MoneyMarket(DatedRateHelper {
                        terms: instrument.terms,
                        curve: own.clone(),
                        calendar: rates_pin(&instrument.leg.calendar),
                    }),
                    pillar,
                )
            }
            ObservableKind::Ois { .. } | ObservableKind::Swap { .. } => {
                let setup = swap_setup(fit, &discount, observable, definition.currency, request)?;
                let [first, second] = setup.convention.legs.as_slice() else {
                    return Err(CurveInstanceError::Invalid(
                        "a swap's convention has two legs",
                    ));
                };
                let (fixed, floating) = match (&first.rate, &second.rate) {
                    (LegRate::Fixed, LegRate::Floating { .. }) => (first, second),
                    (LegRate::Floating { .. }, LegRate::Fixed) => (second, first),
                    _ => {
                        return Err(CurveInstanceError::Invalid(
                            "a swap's convention has a fixed and a floating leg",
                        ))
                    }
                };
                let instrument = setup.instrument;
                let last = last_payment(fixed, floating, instrument)?;
                let fixed = leg_terms(fixed, instrument, setup.swaps, calendars)?;
                calendars.reach(last);
                let swap = SwapTerms {
                    schema_version: 1,
                    trade_id: trade_id(node.node)?,
                    version: first_version()?,
                    currency: definition.currency,
                    side: setup.swaps.side,
                    effective_date: instrument.start,
                    maturity_date: instrument.end,
                    fixed: FixedLegTerms {
                        rates: profile(&fixed, decimal_rate(node)?),
                        leg: fixed,
                    },
                    floating: floating_terms(
                        floating,
                        instrument,
                        setup.swaps,
                        Decimal::ZERO,
                        calendars,
                        request,
                        &project,
                    )?,
                    collateral: setup.collateral,
                };
                (
                    RateCalibrationTerms::Swap(Box::new(swap)),
                    pillar_of(node.node, last),
                )
            }
            ObservableKind::TenorBasis {
                basis_rate_index_id,
                ..
            } => {
                let setup = swap_setup(fit, &discount, observable, definition.currency, request)?;
                let [pay, receive] = setup.convention.legs.as_slice() else {
                    return Err(CurveInstanceError::Invalid(
                        "a basis swap's convention has two legs",
                    ));
                };
                let pays_basis = |leg: &LegConvention| {
                    matches!(&leg.rate, LegRate::Floating { rate_index } if &rate_index.id == basis_rate_index_id)
                };
                let quoted_leg = match (pays_basis(pay), pays_basis(receive)) {
                    (true, false) => BasisQuotedLeg::Pay,
                    (false, true) => BasisQuotedLeg::Receive,
                    _ => {
                        return Err(CurveInstanceError::Invalid(
                            "one leg of a basis swap pays the basis index",
                        ))
                    }
                };
                let spread = decimal_rate(node)?;
                let instrument = setup.instrument;
                let mut leg = |convention: &LegConvention, quoted: BasisQuotedLeg| {
                    floating_terms(
                        convention,
                        instrument,
                        setup.swaps,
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
                let last = last_payment(pay, receive, instrument)?;
                calendars.reach(last);
                let basis = BasisSwapTerms {
                    schema_version: 1,
                    trade_id: trade_id(node.node)?,
                    version: first_version()?,
                    currency: definition.currency,
                    effective_date: instrument.start,
                    maturity_date: instrument.end,
                    pay: pay_leg,
                    receive: receive_leg,
                    collateral: setup.collateral,
                };
                (
                    RateCalibrationTerms::BasisSwap {
                        terms: Box::new(basis),
                        quoted_leg,
                    },
                    pillar_of(node.node, last),
                )
            }
            ObservableKind::OisFuture { .. } | ObservableKind::RateFuture { .. } => {
                return Err(CurveInstanceError::Unsupported {
                    kind: "rate future node",
                    reason: "a future's clearing rules, fixing history manifest and convexity source are held by no master yet",
                })
            }
            kind => return Err(unsupported_kind(kind)),
        };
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
            quote: node.quote,
            tolerance: tolerance(node.node)?,
        });
    }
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

/// A leg's accrual and payment rules.
fn date_rules(leg: &LegConvention) -> DateRules {
    DateRules {
        accrual_adjustment: leg.business_day_convention,
        payment_adjustment: leg.business_day_convention,
        payment_delay: DateOffset::BusinessDays(leg.payment_lag_business_days as i32),
        ..DateRules::default()
    }
}

/// The later of a swap's two last payments.
fn last_payment(
    one: &LegConvention,
    other: &LegConvention,
    instrument: dates::InstrumentDates,
) -> Result<Date, CurveInstanceError> {
    let paid = |leg: &LegConvention| {
        let calendar = dates::native_calendar(leg.calendar_code)?;
        date_rules(leg)
            .payment_date(instrument.end, calendar.as_ref())
            .map_err(|error| CurveInstanceError::Swap(error.into()))
    };
    Ok(paid(one)?.max(paid(other)?))
}

fn stub_type(stub: BondStub) -> StubType {
    match stub {
        BondStub::None => StubType::None,
        BondStub::ShortFirst => StubType::ShortFirst,
        BondStub::ShortLast => StubType::ShortLast,
        BondStub::LongFirst => StubType::LongFirst,
        BondStub::LongLast => StubType::LongLast,
    }
}

/// `value` over a leg's whole life.
fn profile(leg: &LegTerms, value: Decimal) -> Vec<DatedValue> {
    leg.notionals
        .iter()
        .map(|notional| DatedValue { value, ..*notional })
        .collect()
}

/// One leg's coupon terms, from its convention and the swap's declared terms.
fn leg_terms(
    leg: &LegConvention,
    instrument: dates::InstrumentDates,
    swaps: &SwapHelperTerms,
    calendars: &mut Calendars,
) -> Result<LegTerms, CurveInstanceError> {
    calendars.note(&leg.calendar, leg.calendar_code)?;
    let pin = rates_pin(&leg.calendar);
    let calendar = dates::native_calendar(leg.calendar_code)?;
    let adjusted = |date| {
        calendar
            .adjust(date, leg.business_day_convention)
            .map_err(dates::calendar_error)
    };
    Ok(LegTerms {
        schedule: ScheduleSpec {
            start_date: instrument.start,
            end_date: instrument.end,
            frequency: leg.frequency,
            stub_type: stub_type(leg.stub),
            end_of_month: leg.end_of_month,
            first_regular_date: None,
            penultimate_date: None,
        },
        dates: date_rules(leg),
        calendars: LegCalendarPins {
            accrual: pin.clone(),
            payment: pin,
        },
        day_count: leg.day_count,
        notionals: vec![DatedValue {
            start: adjusted(instrument.start)?,
            end: adjusted(instrument.end)?,
            value: swaps.notional.decimal(),
        }],
        rounding: swaps.rounding,
        negative_coupons: swaps.negative_coupons,
    })
}

/// A floating leg's terms: compounded overnight, or reset on a term index under its
/// declared reset rules, paying `spread`.
fn floating_terms(
    leg: &LegConvention,
    instrument: dates::InstrumentDates,
    swaps: &SwapHelperTerms,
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
    calendars.observe(index)?;
    let terms = leg_terms(leg, instrument, swaps, calendars)?;
    let profiles = FloatingProfiles {
        spreads: profile(&terms, spread),
        gearings: profile(&terms, Decimal::ONE),
    };
    let projection_curve = project(index)?;
    let index_calendar = rates_pin(&index.calendar);
    Ok(match index.kind {
        RateIndexKind::Overnight => FloatingLegTerms::Overnight(OvernightLegTerms {
            leg: terms,
            index_id: index.index_id.clone(),
            observation_calendar: index_calendar,
            convention: OvernightConvention {
                lookback_business_days: index.conventions.lookback_business_days.unwrap_or(0),
                observation_shift: index.conventions.observation_shift.unwrap_or(false),
                lockout_business_days: index.conventions.lockout_business_days.unwrap_or(0),
            },
            profiles,
            projection_curve,
            fixing_policy: swaps.fixing_policy,
        }),
        RateIndexKind::Term => {
            let resets = swaps
                .term_resets
                .iter()
                .find(|resets| resets.rate_index_id == index.rate_index_id)
                .ok_or(CurveInstanceError::Invalid(
                    "a term index's swaps declare its reset rules",
                ))?;
            let offset = index.conventions.fixing_offset_business_days.ok_or(
                CurveInstanceError::Invalid("a term index declares its fixing offset"),
            )?;
            let projection_day_count =
                index
                    .conventions
                    .projection_day_count
                    .ok_or(CurveInstanceError::Invalid(
                        "a term index declares its projection day count",
                    ))?;
            FloatingLegTerms::Term(TermLegTerms {
                resets: TermResetTerms {
                    index_id: index.index_id.clone(),
                    tenor_months: resets.tenor_months,
                    schedule: terms.schedule.clone(),
                    reset_calendar: index_calendar.clone(),
                    reset_adjustment: resets.reset_adjustment,
                    fixing_calendar: index_calendar,
                    fixing_offset: DateOffset::BusinessDays(offset),
                    fixing_adjustment: resets.fixing_adjustment,
                    rate_period: resets.rate_period,
                    index_end_of_month: resets.index_end_of_month,
                    index_end_adjustment: resets.index_end_adjustment,
                    projection_day_count,
                },
                leg: terms,
                profiles,
                projection_curve,
                fixing_policy: swaps.fixing_policy,
            })
        }
    })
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
        calendars.note(&leg.calendar, leg.calendar_code)?;
        calendars.reach(instrument.end);
        let pillar = pillar_of(node.node, instrument.end);
        node.pillar = Some(CurvePoint::Date(pillar));
        loans.push((leg, instrument, pillar));
    }
    let kept = kept_after_clashes(&nodes);
    let mut helpers = Vec::new();
    let mut helper_calendars = Vec::new();
    let mut pillars = Vec::new();
    for (node, (leg, instrument, pillar)) in
        retain_kept(nodes.into_iter().zip(loans).collect(), &kept)
    {
        pillars.push(pillar);
        helper_calendars.push(CashHelperCalendars::Repo {
            pin: rates_pin(&leg.calendar),
        });
        helpers.push(CashCalibrationHelper::Repo {
            input: RepoLoanHelper {
                id: node.node.label.as_str().to_owned(),
                quote_version: node.revision,
                collateral_id: collateral_id.clone(),
                calendar: rates_pin(&leg.calendar),
                start_date: instrument.start,
                end_date: instrument.end,
                day_count: leg.day_count,
                quote: node.quote,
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
        ObservableKind::CrossCurrencyBasis { .. }
        | ObservableKind::FxSpot { .. }
        | ObservableKind::FxSwapPoints { .. } => (
            "cross-currency node",
            "the library refuses cross-currency economics today",
        ),
        ObservableKind::InflationZeroCoupon { .. } | ObservableKind::InflationYearOnYear { .. } => (
            "inflation swap node",
            "the library has no inflation curve construction yet",
        ),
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
