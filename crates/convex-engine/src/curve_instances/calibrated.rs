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
use convex_core::calendars::checked::add_business_days;
use convex_core::calendars::BusinessDayConvention;
use convex_core::cashflows::{
    CashRounding, DateOffset, DateRules, DatedValue, NegativeCouponPolicy, OvernightConvention,
    PaymentDateEntitlement, ScheduleSpec, StubType,
};
use convex_core::contracts::{
    CurveId, ExactDecimal, IndexId, InputVersion, ReferenceDataId, TradeId, UtcTimestamp,
};
use convex_core::fixings::{FixingContext, UnpublishedFixingPolicy};
use convex_core::Date;
use convex_curves::contracts::{
    CurveKey, CurveRecipe, CurveRole, CurveSource, FitNumericalControls, MoneyMarketTerms,
};
use convex_ports::calibration::{CalibrationCurvePin, SnapshotCalibration};
use convex_ports::curve_definition::{CurveDefinition, CurveForm, NodeDateRule};
use convex_ports::market_data_keys::ObservableKind;
use convex_ports::reference_master::{
    BondCalendar, BondStub, LegConvention, LegRate, RateIndexDefinition, RateIndexKind,
    RatesConvention, ReferencePin,
};
use convex_ports::reference_repository::ReferenceError;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use super::{
    binary64, dates, drop_clashes, input_versions, key, resolve_nodes, Construction,
    CurveInstanceError, DefinitionVersion, InstanceRequest, ResolvedNode,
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
    /// A fitted discount curve's zero-basis overnight projection: a group member of the
    /// overnight projection form over this curve.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overnight_projection: Option<CurveId>,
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
    /// Admit the settings against their curve: the family fits its role, a piecewise
    /// fit has its bracket, and a notional is above 0.
    pub(super) fn admit(&self, definition: &CurveDefinition) -> Result<(), ReferenceError> {
        let construction = Construction::decode(definition)?;
        let role = match &construction.role {
            super::DefinitionRole::Library(role) => Some(role),
            super::DefinitionRole::Pending(_) => None,
        };
        let piecewise = matches!(
            construction.calibration,
            convex_curves::contracts::CalibrationMode::Piecewise
        );
        let fits = match (self, role) {
            (_, None) => true,
            (Self::Rates(fit), Some(role)) => {
                if fit.bootstrap.is_some() != piecewise {
                    return Err(invalid("a piecewise fit, and only one, has a bracket"));
                }
                if fit
                    .swaps
                    .as_ref()
                    .is_some_and(|swaps| swaps.notional.decimal() <= Decimal::ZERO)
                {
                    return Err(invalid("a swap helper's notional is above 0"));
                }
                matches!(
                    role,
                    CurveRole::Discount { .. } | CurveRole::Projection { .. }
                )
            }
            (Self::Credit(fit), Some(role)) => {
                if fit.bootstrap.is_some() != piecewise {
                    return Err(invalid("a piecewise fit, and only one, has a bracket"));
                }
                matches!(role, CurveRole::Credit { .. })
            }
            (Self::Cash(fit), Some(role)) => {
                if fit.bootstrap.is_some() != piecewise {
                    return Err(invalid("a piecewise fit, and only one, has a bracket"));
                }
                matches!(role, CurveRole::Repo { .. } | CurveRole::Government { .. })
            }
        };
        if !fits {
            return Err(invalid(
                "a rate fit is a discount or projection curve, a credit fit a credit curve, and a cash fit a repo or government curve",
            ));
        }
        Ok(())
    }
}

fn invalid(reason: &'static str) -> ReferenceError {
    ReferenceError::InvalidInput(reason)
}

/// One calibrated curve, decoded with its fit.
struct Calibrated<'a> {
    definition: &'a DefinitionVersion,
    construction: Construction,
    role: CurveRole,
}

/// Most publication decisions one capture holds: the library's calibration input holds
/// at most this many items in one collection.
const MAX_PUBLICATIONS: usize = 4_096;

/// Every calendar a capture reads, by pin, with the code that implements it, and every
/// rate index its floating legs observe.
#[derive(Default)]
struct Calendars {
    codes: BTreeMap<(ReferenceDataId, u64), BondCalendar>,
    indices: BTreeMap<IndexId, (BondCalendar, u32, u32)>,
    last: Option<Date>,
}

impl Calendars {
    fn note(&mut self, pin: &ReferencePin, code: BondCalendar) -> Result<(), CurveInstanceError> {
        match self.codes.insert((pin.id.clone(), pin.version.get()), code) {
            Some(held) if held != code => Err(CurveInstanceError::Invalid(
                "one calendar pin carries one code",
            )),
            _ => Ok(()),
        }
    }

    /// Record a rate index whose fixings a leg observes, with its publication rule.
    fn observe(&mut self, index: &RateIndexDefinition) {
        self.indices.insert(
            index.index_id.clone(),
            (
                index.calendar_code,
                index.publication_lag_business_days,
                index.publication_utc_seconds,
            ),
        );
    }

    /// An observed index's expected publication of one observation: its administrator's
    /// business-day lag on its calendar, at its time of day.
    fn publication(
        &self,
        index_id: &IndexId,
        date: Date,
    ) -> Result<UtcTimestamp, convex_core::cashflows::CashflowError> {
        let error = |reason: &'static str| convex_core::cashflows::CashflowError::InvalidTerms {
            field: "publication",
            reason: reason.into(),
        };
        let (code, lag, seconds) = self
            .indices
            .get(index_id)
            .ok_or_else(|| error("an observation of an index no leg pays"))?;
        let calendar = crate::pricing_router::calendar_id(*code)
            .try_to_calendar()
            .map_err(|_| error("an index calendar this build does not implement"))?;
        let day = add_business_days(date, *lag as i32, calendar.as_ref())
            .map_err(|_| error("a publication outside its calendar"))?;
        let at = day
            .as_naive_date()
            .and_hms_opt(seconds / 3600, seconds / 60 % 60, seconds % 60)
            .ok_or_else(|| error("an invalid publication time"))?
            .and_utc();
        UtcTimestamp::from_datetime(at).map_err(|_| error("a publication outside time"))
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
                let calendar = crate::pricing_router::calendar_id(*code)
                    .try_to_calendar()
                    .map_err(|_| {
                        CurveInstanceError::Invalid("a calendar is one this build implements")
                    })?;
                let pin = convex::rates::ReferencePin {
                    id: id.clone(),
                    version: convex_core::contracts::Version::new(*version)
                        .map_err(|_| CurveInstanceError::Invalid("a calendar pin has a version"))?,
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

/// Build the calibration capture of a group's calibrated curves, over the native curves
/// this build wrote.
pub(super) fn build(
    definitions: &[&DefinitionVersion],
    natives: &[convex_ports::snapshot::SnapshotCurveRecipe],
    request: InstanceRequest<'_>,
) -> Result<SnapshotCalibration, CurveInstanceError> {
    let curves: Vec<Calibrated<'_>> = definitions
        .iter()
        .map(|definition| {
            let construction = Construction::decode(&definition.definition).map_err(|_| {
                CurveInstanceError::Invalid("a curve's construction does not decode")
            })?;
            let role = construction.library_role()?.clone();
            Ok(Calibrated {
                definition,
                construction,
                role,
            })
        })
        .collect::<Result<_, CurveInstanceError>>()?;
    let mut calendars = Calendars::default();
    let mut rates = Vec::new();
    let mut cash = Vec::new();
    let mut controls: Option<FitNumericalControls> = None;
    let mut history: Option<HistoryPolicy> = None;
    let mut nodes_read = Vec::new();
    let mut pins = Vec::new();
    for curve in &curves {
        let definition = &curve.definition.definition;
        let nodes = resolve_nodes(definition, request)?;
        let fit = curve
            .construction
            .fit
            .as_ref()
            .ok_or(CurveInstanceError::Invalid(
                "a calibrated curve has fit settings",
            ))?;
        let fit_controls = match fit {
            FitSettings::Rates(fit) => &fit.controls,
            FitSettings::Credit(fit) => &fit.controls,
            FitSettings::Cash(fit) => &fit.controls,
        };
        if controls
            .replace(fit_controls.clone())
            .is_some_and(|held| &held != fit_controls)
        {
            return Err(CurveInstanceError::Invalid(
                "one group's calibrated curves share their numerical controls",
            ));
        }
        pins.push(definition.curve_id.clone());
        match fit {
            FitSettings::Rates(fit) => {
                if history.replace(fit.history).is_some_and(|held| held != fit.history) {
                    return Err(CurveInstanceError::Invalid(
                        "one group's rate curves share their history policy",
                    ));
                }
                if let Some(projection) = &fit.overnight_projection {
                    pins.push(projection.clone());
                }
                let (recipe, versions) =
                    rate_recipe(curve, fit, &curves, nodes.clone(), &mut calendars, request)?;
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
                cash.push(cash_recipe(curve, fit, nodes.clone(), &mut calendars, request)?);
            }
        }
        nodes_read.extend(
            nodes
                .into_iter()
                .map(|node| (node.source_time, node.quality)),
        );
    }
    let (source_time, quality) = nodes_read
        .into_iter()
        .reduce(|(time, quality), (other_time, other_quality)| {
            (time.max(other_time), super::worse(quality, other_quality))
        })
        .ok_or(CurveInstanceError::Invalid(
            "a calibrated curve reads a value",
        ))?;
    let known_at = request.stamp.recorded_at;
    let native_dependencies = native_inputs(&curves, natives)?;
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
    let mut inputs = LibraryInputs {
        calendars: tables,
        helper_calendars: vec![],
        curves: native_dependencies
            .iter()
            .map(|record| serde_json::from_value(record.recipe.clone()))
            .collect::<Result<Vec<CurveRecipe>, _>>()?,
        calibration: Some(Box::new(CalibrationInput {
            rates,
            credit: vec![],
            cash,
            rate_context: context.map(|cashflows| CalibrationContext {
                cashflows,
                as_of: source_time,
            }),
            controls: controls.unwrap_or_default(),
        })),
        fixings: vec![],
        publications: vec![],
    };
    inputs.publications = publications;
    let mut input_versions_seen = BTreeSet::new();
    let mut versions: Vec<InputVersion> = Vec::new();
    for curve in &curves {
        for version in input_versions(curve.definition, request)? {
            if input_versions_seen.insert((version.kind.clone(), version.id.clone())) {
                versions.push(version);
            }
        }
    }
    pins.extend(
        native_dependencies
            .iter()
            .map(|record| record.curve_id.clone()),
    );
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
    crate::calibration_replay::capture_calibration(unsealed, source_time, known_at)
        .map_err(|error| CurveInstanceError::Calibration(Box::new(error)))
}

/// Every publication decision the rate curves' swaps need: the library lists each
/// swap's outstanding observations, on the capture's own holiday tables, and each index's
/// publication rule times them.
fn publications(
    rates: &[RateCalibrationInput],
    tables: &[CalendarInput],
    calendars: &Calendars,
    context: CashflowContext,
) -> Result<Vec<convex_core::fixings::FixingRequirement>, CurveInstanceError> {
    use convex::rates::basis::{BasisLegCalendars, BasisSwapCalendars};
    use convex::rates::{CalendarBinding, LegCalendars, SwapCalendars};
    let binding =
        |pin: &convex::rates::ReferencePin| -> Result<CalendarBinding<'_>, CurveInstanceError> {
            let table = tables.iter().find(|table| &table.pin == pin).ok_or(
                CurveInstanceError::Invalid("every pinned calendar has a holiday table"),
            )?;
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
    let refused = |_| CurveInstanceError::Invalid("the library refused a swap helper's terms");
    let mut needed = BTreeMap::new();
    for rate in rates {
        for helper in &rate.recipe.helpers {
            let requirements = match &helper.terms {
                RateCalibrationTerms::Swap(terms) => {
                    let floating = floating_calendars(&terms.floating)?;
                    let contract = terms
                        .as_ref()
                        .clone()
                        .build(&SwapCalendars {
                            fixed: leg_calendars(&terms.fixed.leg.calendars)?,
                            floating: floating.leg,
                            reset: floating.reset,
                            fixing: floating.fixing,
                            observation: floating.observation,
                        })
                        .map_err(refused)?;
                    contract
                        .fixing_requirements(context, |index, date| {
                            calendars.publication(index, date)
                        })
                        .map_err(refused)?
                }
                RateCalibrationTerms::BasisSwap { terms, .. } => {
                    let contract = terms
                        .as_ref()
                        .clone()
                        .build(&BasisSwapCalendars {
                            pay: floating_calendars(&terms.pay)?,
                            receive: floating_calendars(&terms.receive)?,
                        })
                        .map_err(refused)?;
                    contract
                        .fixing_requirements(context, |index, date| {
                            calendars.publication(index, date)
                        })
                        .map_err(refused)?
                }
                RateCalibrationTerms::MoneyMarket(_) | RateCalibrationTerms::RateFuture(_) => {
                    vec![]
                }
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

/// The native curves a calibrated curve depends on, each with its own dependencies.
fn native_inputs<'a>(
    curves: &[Calibrated<'_>],
    natives: &'a [convex_ports::snapshot::SnapshotCurveRecipe],
) -> Result<Vec<&'a convex_ports::snapshot::SnapshotCurveRecipe>, CurveInstanceError> {
    let calibrated: BTreeSet<&CurveId> = curves
        .iter()
        .map(|curve| &curve.definition.definition.curve_id)
        .collect();
    let mut wanted: Vec<CurveId> = curves
        .iter()
        .flat_map(|curve| curve.definition.definition.depends_on.iter().cloned())
        .filter(|id| !calibrated.contains(id))
        .collect();
    let mut chosen = BTreeSet::new();
    while let Some(id) = wanted.pop() {
        if !chosen.insert(id.clone()) {
            continue;
        }
        let record = natives.iter().find(|record| record.curve_id == id).ok_or(
            CurveInstanceError::Invalid("a calibrated curve depends on curves built with it"),
        )?;
        let recipe: CurveRecipe = serde_json::from_value(record.recipe.clone())?;
        wanted.extend(
            recipe
                .dependencies
                .iter()
                .filter_map(|dependency| CurveId::new(&dependency.id).ok()),
        );
    }
    Ok(natives
        .iter()
        .filter(|record| chosen.contains(&record.curve_id))
        .collect())
}

/// The library curve recipe a calibrated definition fits, over its helpers.
fn curve_recipe(
    curve: &Calibrated<'_>,
    helpers: Vec<String>,
    request: InstanceRequest<'_>,
) -> CurveRecipe {
    let definition = &curve.definition.definition;
    CurveRecipe {
        key: key(&definition.curve_id, request.stamp),
        role: curve.role.clone(),
        currency: definition.currency,
        reference_date: request.reference_date,
        time_basis: curve.construction.time_basis,
        representation: curve.construction.representation,
        interpolation: curve.construction.interpolation,
        extrapolation: curve.construction.extrapolation,
        dependencies: definition
            .depends_on
            .iter()
            .map(|id| key(id, request.stamp))
            .collect(),
        calibration: curve.construction.calibration.clone(),
        source: CurveSource::Helpers(helpers),
    }
}

/// The group curve that projects `index`, if any.
fn projection_curve<'a>(curves: &'a [Calibrated<'_>], index: &IndexId) -> Option<&'a CurveId> {
    curves.iter().find_map(|curve| match &curve.role {
        CurveRole::Projection { index_id } if index_id == index.as_str() => {
            Some(&curve.definition.definition.curve_id)
        }
        _ => None,
    })
}

/// A rate curve's recipe and the revision of each helper's value.
fn rate_recipe(
    curve: &Calibrated<'_>,
    fit: &RateFit,
    curves: &[Calibrated<'_>],
    nodes: Vec<ResolvedNode<'_>>,
    calendars: &mut Calendars,
    request: InstanceRequest<'_>,
) -> Result<(RateCurveRecipe, Vec<convex_core::contracts::Version>), CurveInstanceError> {
    let definition = &curve.definition.definition;
    let own = key(&definition.curve_id, request.stamp);
    // The discount curve every swap is collateralized on: this one, or a dependency.
    let discount = match &curve.role {
        CurveRole::Discount { .. } => Some(own.clone()),
        _ => definition
            .depends_on
            .iter()
            .find(|id| {
                curves.iter().any(|other| {
                    &other.definition.definition.curve_id == *id
                        && matches!(other.role, CurveRole::Discount { .. })
                })
            })
            .map(|id| key(id, request.stamp)),
    };
    let overnight = fit
        .overnight_projection
        .as_ref()
        .map(|id| key(id, request.stamp));
    // A floating leg projects its index on the group's projection curve of that index,
    // or on this discount curve's own overnight projection.
    let projection = |index: &RateIndexDefinition| -> Result<CurveKey, CurveInstanceError> {
        match projection_curve(curves, &index.index_id) {
            Some(id) => Ok(key(id, request.stamp)),
            None => overnight.clone().ok_or(CurveInstanceError::Invalid(
                "a floating leg's index has a projection curve in its group",
            )),
        }
    };
    let mut built = Vec::with_capacity(nodes.len());
    for mut node in nodes {
        let observable = node.observable;
        let (terms, last) = match &observable.kind {
            ObservableKind::Deposit { .. } | ObservableKind::Fra { .. } => {
                let (terms, calendar) = dates::money_market_terms(
                    observable,
                    request,
                    curve.construction.fra_settlement,
                )?;
                let convention = dates::convention(observable, request)?;
                let leg = first_leg(convention)?;
                calendars.note(&calendar, leg.calendar_code)?;
                if let MoneyMarketTerms::Fra { .. } = terms {
                    note_index_calendar(leg, calendars, request)?;
                }
                let (start, end, _) = terms.period();
                let pillar = match (&node.node.date_rule, &terms) {
                    (NodeDateRule::Explicit { date }, _) => date.date(),
                    (NodeDateRule::LastFixing, MoneyMarketTerms::Fra { fixing_date, .. }) => {
                        *fixing_date
                    }
                    (NodeDateRule::EndDate, _) => end,
                    _ => {
                        return Err(CurveInstanceError::Invalid(
                            "a money market node sits at its end date or its last fixing",
                        ))
                    }
                };
                calendars.reach(end.max(start));
                (
                    RateCalibrationTerms::MoneyMarket(DatedRateHelper {
                        terms,
                        curve: own.clone(),
                        calendar: rates_pin(&calendar),
                    }),
                    pillar,
                )
            }
            ObservableKind::Ois { .. } | ObservableKind::Swap { .. } => {
                let swaps = fit.swaps.as_ref().ok_or(CurveInstanceError::Invalid(
                    "a curve with a swap node declares its swap terms",
                ))?;
                let discount = discount.clone().ok_or(CurveInstanceError::Invalid(
                    "a swap is collateralized on a discount curve in its group",
                ))?;
                let convention = dates::convention(observable, request)?;
                let instrument = dates::instrument_dates(observable, convention, request)?;
                let [fixed, floating] = convention.legs.as_slice() else {
                    return Err(CurveInstanceError::Invalid("a swap's convention has two legs"));
                };
                let (fixed, floating) = match (&fixed.rate, &floating.rate) {
                    (LegRate::Fixed, LegRate::Floating { .. }) => (fixed, floating),
                    (LegRate::Floating { .. }, LegRate::Fixed) => (floating, fixed),
                    _ => {
                        return Err(CurveInstanceError::Invalid(
                            "a swap's convention has a fixed and a floating leg",
                        ))
                    }
                };
                let rate = Decimal::from_f64_retain(node.quote.decimal_rate()?).ok_or(
                    CurveInstanceError::Invalid("a swap rate is a finite decimal"),
                )?;
                let fixed_leg = leg_terms(fixed, instrument, swaps, calendars)?;
                let floating_leg =
                    floating_terms(floating, instrument, swaps, Decimal::ZERO, calendars, request, &projection)?;
                let last = last_payment(&[fixed, floating], instrument)?;
                calendars.reach(last);
                let terms = SwapTerms {
                    schema_version: 1,
                    trade_id: trade_id(node.node)?,
                    version: convex_core::contracts::Version::new(1)
                        .map_err(|_| CurveInstanceError::Invalid("a version is positive"))?,
                    currency: definition.currency,
                    side: swaps.side,
                    effective_date: instrument.start,
                    maturity_date: instrument.end,
                    fixed: FixedLegTerms {
                        rates: vec![DatedValue {
                            start: instrument.start,
                            end: instrument.end,
                            value: rate,
                        }],
                        leg: fixed_leg,
                    },
                    floating: floating_leg,
                    collateral: CollateralTerms {
                        agreement: swaps.collateral_agreement.clone(),
                        currency: definition.currency,
                        discount_curve: discount,
                    },
                };
                (
                    RateCalibrationTerms::Swap(Box::new(terms)),
                    pillar_of(&node, last)?,
                )
            }
            ObservableKind::TenorBasis {
                basis_rate_index_id,
                ..
            } => {
                let swaps = fit.swaps.as_ref().ok_or(CurveInstanceError::Invalid(
                    "a curve with a basis swap node declares its swap terms",
                ))?;
                let discount = discount.clone().ok_or(CurveInstanceError::Invalid(
                    "a basis swap is collateralized on a discount curve in its group",
                ))?;
                let convention = dates::convention(observable, request)?;
                let instrument = dates::instrument_dates(observable, convention, request)?;
                let [pay, receive] = convention.legs.as_slice() else {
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
                let spread = Decimal::from_f64_retain(node.quote.decimal_rate()?).ok_or(
                    CurveInstanceError::Invalid("a basis spread is a finite decimal"),
                )?;
                let spread_of = |quoted: bool| if quoted { spread } else { Decimal::ZERO };
                let pay_leg = floating_terms(
                    pay,
                    instrument,
                    swaps,
                    spread_of(quoted_leg == BasisQuotedLeg::Pay),
                    calendars,
                    request,
                    &projection,
                )?;
                let receive_leg = floating_terms(
                    receive,
                    instrument,
                    swaps,
                    spread_of(quoted_leg == BasisQuotedLeg::Receive),
                    calendars,
                    request,
                    &projection,
                )?;
                let last = last_payment(&[pay, receive], instrument)?;
                calendars.reach(last);
                let terms = BasisSwapTerms {
                    schema_version: 1,
                    trade_id: trade_id(node.node)?,
                    version: convex_core::contracts::Version::new(1)
                        .map_err(|_| CurveInstanceError::Invalid("a version is positive"))?,
                    currency: definition.currency,
                    effective_date: instrument.start,
                    maturity_date: instrument.end,
                    pay: pay_leg,
                    receive: receive_leg,
                    collateral: CollateralTerms {
                        agreement: swaps.collateral_agreement.clone(),
                        currency: definition.currency,
                        discount_curve: discount,
                    },
                };
                (
                    RateCalibrationTerms::BasisSwap {
                        terms: Box::new(terms),
                        quoted_leg,
                    },
                    pillar_of(&node, last)?,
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
        node.pillar = Some(convex_curves::contracts::CurvePoint::Date(last));
        built.push((node, terms));
    }
    let kept = drop_clashes(built.iter().map(|(node, _)| node.clone()).collect());
    let kept_labels: BTreeSet<_> = kept.iter().map(|node| &node.node.label).collect();
    let mut helpers = Vec::new();
    let mut versions = Vec::new();
    for (node, terms) in built {
        if !kept_labels.contains(&node.node.label) {
            continue;
        }
        let Some(convex_curves::contracts::CurvePoint::Date(pillar)) = node.pillar else {
            return Err(CurveInstanceError::Invalid(
                "a calibrated node sits at a date",
            ));
        };
        versions.push(node.revision);
        helpers.push(RateCalibrationHelper {
            id: node.node.label.as_str().to_owned(),
            pillar,
            terms,
            quote: node.quote,
            tolerance: tolerance(&node)?,
        });
    }
    let recipe = RateCurveRecipe {
        curve: curve_recipe(
            curve,
            helpers.iter().map(|helper| helper.id.clone()).collect(),
            request,
        ),
        pillars: helpers.iter().map(|helper| helper.pillar).collect(),
        helpers,
        overnight_projection: match (
            &fit.overnight_projection,
            overnight_index(fit, &definition.curve_id, request)?,
        ) {
            (Some(id), Some(index_id)) => Some(OvernightProjectionBinding {
                key: key(id, request.stamp),
                index_id,
            }),
            _ => None,
        },
        bootstrap: fit.bootstrap,
        overlap_policy: fit.overlap_policy,
    };
    Ok((recipe, versions))
}

/// The index a fit's overnight projection projects: the role of the group member it
/// names, an overnight projection over `discount`.
fn overnight_index(
    fit: &RateFit,
    discount: &CurveId,
    request: InstanceRequest<'_>,
) -> Result<Option<String>, CurveInstanceError> {
    let Some(id) = &fit.overnight_projection else {
        return Ok(None);
    };
    let member = request
        .definitions
        .iter()
        .find(|definition| &definition.definition.curve_id == id)
        .filter(|definition| {
            matches!(&definition.definition.form, CurveForm::OvernightProjection { discount: base } if base == discount)
        })
        .ok_or(CurveInstanceError::Invalid(
            "a fit's overnight projection is a group member projected from its curve",
        ))?;
    let construction = Construction::decode(&member.definition)
        .map_err(|_| CurveInstanceError::Invalid("a curve's construction does not decode"))?;
    match construction.library_role()? {
        CurveRole::Projection { index_id } => Ok(Some(index_id.clone())),
        _ => Err(CurveInstanceError::Invalid(
            "an overnight projection is a projection curve",
        )),
    }
}

fn first_leg(convention: &RatesConvention) -> Result<&LegConvention, CurveInstanceError> {
    convention
        .legs
        .first()
        .ok_or(CurveInstanceError::Invalid("a rates convention has a leg"))
}

/// Record an FRA's index calendar.
fn note_index_calendar(
    leg: &LegConvention,
    calendars: &mut Calendars,
    request: InstanceRequest<'_>,
) -> Result<(), CurveInstanceError> {
    if let LegRate::Floating { rate_index } = &leg.rate {
        let index = dates::rate_index(rate_index, request)?;
        calendars.note(&index.calendar, index.calendar_code)?;
        calendars.observe(index);
    }
    Ok(())
}

/// A node's pillar: its explicit date, or its instrument's last payment.
fn pillar_of(node: &ResolvedNode<'_>, last: Date) -> Result<Date, CurveInstanceError> {
    match &node.node.date_rule {
        NodeDateRule::Explicit { date } => Ok(date.date()),
        NodeDateRule::EndDate => Ok(last),
        _ => Err(CurveInstanceError::Invalid(
            "a swap node sits at its end date or an explicit date",
        )),
    }
}

/// A helper's trade identity: its node's label.
fn trade_id(
    node: &convex_ports::curve_definition::NodeDefinition,
) -> Result<TradeId, CurveInstanceError> {
    TradeId::new(node.label.as_str())
        .map_err(|_| CurveInstanceError::Invalid("a node's label is a trade identity"))
}

fn tolerance(node: &ResolvedNode<'_>) -> Result<f64, CurveInstanceError> {
    binary64(node.node.tolerance.ok_or(CurveInstanceError::Invalid(
        "a repriced node declares its tolerance",
    ))?)
}

/// The latest payment of a swap's legs: each leg's adjusted end, delayed by its payment
/// lag on its calendar.
fn last_payment(
    legs: &[&LegConvention],
    instrument: dates::InstrumentDates,
) -> Result<Date, CurveInstanceError> {
    let mut last = instrument.end;
    for leg in legs {
        let calendar = dates::leg_calendar(leg)?;
        let end = calendar
            .adjust(instrument.end, leg.business_day_convention)
            .map_err(|_| {
                CurveInstanceError::Invalid("an instrument date falls outside its calendar")
            })?;
        let paid = add_business_days(end, leg.payment_lag_business_days as i32, calendar.as_ref())
            .map_err(|_| {
                CurveInstanceError::Invalid("an instrument date falls outside its calendar")
            })?;
        last = last.max(paid);
    }
    Ok(last)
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

/// One leg's coupon terms, from its convention and the swap's declared terms.
fn leg_terms(
    leg: &LegConvention,
    instrument: dates::InstrumentDates,
    swaps: &SwapHelperTerms,
    calendars: &mut Calendars,
) -> Result<LegTerms, CurveInstanceError> {
    calendars.note(&leg.calendar, leg.calendar_code)?;
    let pin = rates_pin(&leg.calendar);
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
        dates: DateRules {
            accrual_adjustment: leg.business_day_convention,
            payment_adjustment: leg.business_day_convention,
            payment_delay: DateOffset::BusinessDays(leg.payment_lag_business_days as i32),
            fixing_offset: None,
            observation_offset: None,
            ex_coupon: None,
        },
        calendars: LegCalendarPins {
            accrual: pin.clone(),
            payment: pin,
        },
        day_count: leg.day_count,
        notionals: vec![DatedValue {
            start: instrument.start,
            end: instrument.end,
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
    projection: &dyn Fn(&RateIndexDefinition) -> Result<CurveKey, CurveInstanceError>,
) -> Result<FloatingLegTerms, CurveInstanceError> {
    let LegRate::Floating { rate_index } = &leg.rate else {
        return Err(CurveInstanceError::Invalid(
            "a floating leg pays a rate index",
        ));
    };
    let index = dates::rate_index(rate_index, request)?;
    calendars.note(&index.calendar, index.calendar_code)?;
    calendars.observe(index);
    let terms = leg_terms(leg, instrument, swaps, calendars)?;
    let profiles = FloatingProfiles {
        spreads: vec![DatedValue {
            start: instrument.start,
            end: instrument.end,
            value: spread,
        }],
        gearings: vec![DatedValue {
            start: instrument.start,
            end: instrument.end,
            value: Decimal::ONE,
        }],
    };
    let projection_curve = projection(index)?;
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
    curve: &Calibrated<'_>,
    fit: &CashFit,
    nodes: Vec<ResolvedNode<'_>>,
    calendars: &mut Calendars,
    request: InstanceRequest<'_>,
) -> Result<CashCalibrationInput, CurveInstanceError> {
    let CurveRole::Repo { collateral_id } = &curve.role else {
        return Err(CurveInstanceError::Unsupported {
            kind: "government curve of bond levels",
            reason: "bond-level nodes are not yet built into cash helpers from their bonds",
        });
    };
    let mut built = Vec::with_capacity(nodes.len());
    for mut node in nodes {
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
        let leg = first_leg(convention)?;
        let instrument = dates::instrument_dates(node.observable, convention, request)?;
        calendars.note(&leg.calendar, leg.calendar_code)?;
        calendars.reach(instrument.end);
        let pillar = match &node.node.date_rule {
            NodeDateRule::Explicit { date } => date.date(),
            NodeDateRule::EndDate => instrument.end,
            _ => {
                return Err(CurveInstanceError::Invalid(
                    "a repo node sits at its end date or an explicit date",
                ))
            }
        };
        node.pillar = Some(convex_curves::contracts::CurvePoint::Date(pillar));
        built.push((node, leg, instrument));
    }
    let kept = drop_clashes(built.iter().map(|(node, _, _)| node.clone()).collect());
    let kept_labels: BTreeSet<_> = kept.iter().map(|node| &node.node.label).collect();
    let mut helpers = Vec::new();
    let mut helper_calendars = Vec::new();
    let mut pillars = Vec::new();
    for (node, leg, instrument) in built {
        if !kept_labels.contains(&node.node.label) {
            continue;
        }
        if let Some(convex_curves::contracts::CurvePoint::Date(pillar)) = node.pillar {
            pillars.push(pillar);
        }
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
                tolerance: tolerance(&node)?,
            },
        });
    }
    Ok(CashCalibrationInput {
        recipe: CashCurveRecipe {
            curve: curve_recipe(
                curve,
                helpers
                    .iter()
                    .map(|helper| helper.id().to_owned())
                    .collect(),
                request,
            ),
            pillars,
            helpers,
            bootstrap: fit.bootstrap,
            basis_model: None,
            overlap: fit.overlap,
        },
        calendars: helper_calendars,
    })
}

/// The typed refusal for a node kind no calibration builds yet.
fn unsupported_kind(kind: &ObservableKind) -> CurveInstanceError {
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
        ObservableKind::Fixing { .. } => (
            "fixing node",
            "a fixing is calibration history, not a curve instrument",
        ),
        _ => (
            "node",
            "its kind is not one this curve's fit family calibrates",
        ),
    };
    CurveInstanceError::Unsupported { kind, reason }
}
