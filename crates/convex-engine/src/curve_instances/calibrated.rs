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
    LibraryInputs, PublicationRuleInput, RateCalibrationInput,
};
use convex::rate_calibration::{
    DatedRateHelper, OvernightProjectionBinding, RateBootstrapSettings, RateCalibrationHelper,
    RateCalibrationTerms, RateCurveRecipe, RateOverlapPolicy,
};
use convex::rates::basis::{BasisQuotedLeg, BasisSwapTerms};
use convex::rates::cross_currency::{
    CrossCurrencyBasisSwapTerms, CrossCurrencyCollateral, CrossCurrencyLegTerms, FxForwardTerms,
    FxSpot, LegNotional as LibraryLegNotional,
};
use convex::rates::{
    CashflowContext, CollateralTerms, FixedLegTerms, FloatingLegTerms, LegTerms, SwapTerms,
};
use convex_core::calendars::Calendar;
use convex_core::cashflows::PaymentDateEntitlement;
use convex_core::contracts::{CurveId, IndexId, InputVersion, ReferenceDataId, TradeId, Version};
use convex_core::fixings::{FixingContext, UnpublishedFixingPolicy};
use convex_core::{Currency, Date};
use convex_curves::contracts::{
    CalibrationMode, CurveKey, CurvePoint, CurveRecipe, CurveRole, CurveSource,
    FitNumericalControls,
};
use convex_ports::calibration::{CalibrationCurvePin, SnapshotCalibration};
use convex_ports::curve_definition::{CurveForm, NodeDateRule, NodeDefinition};
use convex_ports::market_data_keys::{ObservableDefinition, ObservableKind, ObservableSchedule};
use convex_ports::reference_master::{
    LegConvention, LegNotional, LegRate, RateIndexDefinition, RatesConvention, SwapLegs,
};
use convex_ports::reference_repository::ReferenceError;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use crate::calendars::ResolvedCalendar;
use crate::convention_swap::{
    self, profile, stub_type, swap_legs, FloatingIndex, InstrumentDates, SwapHelperTerms,
};

use super::construction::{foreign_collateral, invalid, DefinitionRole};
use super::{
    dates, first_version, input_versions, kept_after_clashes, key, latest_and_worst,
    library_recipe, resolve_nodes, retain_kept, tolerance, Construction, CurveInstanceError,
    InstanceRequest, Member, ResolvedNode,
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

/// Every calendar a capture reads, and the publication rule of every rate index its
/// floating legs observe.
#[derive(Default)]
struct Calendars {
    read: BTreeSet<ReferenceDataId>,
    publication_rules: BTreeMap<IndexId, PublicationRuleInput>,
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
    /// publication rule. Return the index calendar's pin.
    fn observe(
        &mut self,
        index: &RateIndexDefinition,
        request: InstanceRequest<'_>,
    ) -> Result<convex::rates::ReferencePin, CurveInstanceError> {
        let calendar = self.note(&index.calendar_id, request)?.pin().clone();
        let rule = PublicationRuleInput {
            index_id: index.index_id.clone(),
            calendar: calendar.clone(),
            lag_business_days: index.publication_lag_business_days,
            utc_seconds: index.publication_utc_seconds,
        };
        if self
            .publication_rules
            .insert(index.index_id.clone(), rule.clone())
            .is_some_and(|held| held != rule)
        {
            return Err(CurveInstanceError::Invalid(
                "one index publishes by one rule in a capture",
            ));
        }
        Ok(calendar)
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

/// Build the calibration capture of a build's calibrated members, over the `natives` it
/// holds with them.
pub(super) fn build(
    members: &[Member<'_>],
    natives: &[convex_ports::snapshot::SnapshotCurveRecipe],
    request: InstanceRequest<'_>,
) -> Result<convex_ports::snapshot::SharedCalibration, CurveInstanceError> {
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
        publication_rules: calendars.publication_rules.into_values().collect(),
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
    crate::calibration_replay::capture_calibration(unsealed, request.as_of, known_at)
        .map_err(|error| CurveInstanceError::Calibration(Box::new(error)))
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
    instrument: InstrumentDates,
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
        let mut discounts = curves_where(definition.depends_on.iter(), members, |member| {
            member.definition().currency == collateral_currency
                && member.construction.role
                    == DefinitionRole::Library(CurveRole::Discount {
                        collateral_currency,
                    })
        });
        let (Some(collateral_discount), None) = (discounts.next(), discounts.next()) else {
            return Err(CurveInstanceError::Invalid(
                "a curve under another currency's collateral depends on one discount curve of that currency, collateralised in it",
            ));
        };
        Ok(Some(Self {
            currency: definition.currency,
            collateral_currency,
            own: key(&definition.curve_id, request.stamp),
            collateral_discount: key(collateral_discount, request.stamp),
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

/// The curves among `ids` whose group member `is_wanted`, in order.
fn curves_where<'i>(
    ids: impl Iterator<Item = &'i CurveId> + 'i,
    members: &'i [Member<'i>],
    is_wanted: impl Fn(&Member<'i>) -> bool + 'i,
) -> impl Iterator<Item = &'i CurveId> + 'i {
    ids.filter(move |id| {
        members
            .iter()
            .any(|member| member.curve_id() == *id && is_wanted(member))
    })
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
        curves_where(ids, members, |member| {
            matches!(&member.construction.role, DefinitionRole::Library(role) if wanted(role))
        })
        .next()
        .map(|id| key(id, request.stamp))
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
        curves_where(definition.depends_on.iter(), members, |member| {
            member.definition().currency == index.currency
                && matches!(&member.construction.role, DefinitionRole::Library(CurveRole::Projection { index_id }) if index_id == index.index_id.as_str())
        })
        .next()
        .map(|id| key(id, request.stamp))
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
                let calendar = calendars.note(&instrument.leg.calendar_id, request)?.pin().clone();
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
                let instrument = setup.instrument;
                let last = last_payment(fixed, floating, instrument, request)?;
                let fixed = leg_terms(fixed, instrument, setup.swaps, calendars, request)?;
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
                let last = last_payment(pay, receive, instrument, request)?;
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
                    last,
                )
            }
            ObservableKind::CrossCurrencyBasis { rate_index_id, .. } => {
                let curves = foreign_curves()?;
                let swaps = fit.swaps.as_ref().ok_or(CurveInstanceError::Invalid(
                    "a curve with a swap node declares its swap terms",
                ))?;
                let convention = dates::convention(observable, request)?;
                let instrument = dates::instrument_dates(observable, convention, request)?;
                // A spot schedule starts at spot by construction.
                let is_from_spot = matches!(observable.schedule, Some(ObservableSchedule::Spot { .. }))
                    || instrument.start == dates::spot_date(convention, request)?;
                if !is_from_spot {
                    return Err(CurveInstanceError::Unsupported {
                        kind: "forward-starting cross-currency basis swap",
                        reason: "no source fixes the FX rate between its notionals at a forward start",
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
                    let notional = match convention.notional {
                        LegNotional::Constant => LibraryLegNotional::Constant,
                        LegNotional::ResetsToFxForward
                            if currency == curves.collateral_currency =>
                        {
                            LibraryLegNotional::ResetsToFxForward
                        }
                        LegNotional::ResetsToFxForward => {
                            return Err(CurveInstanceError::Unsupported {
                                kind: "resetting leg outside the collateral currency",
                                reason: "its value moves with the basis against the collateral currency's rates, which no model here holds",
                            })
                        }
                    };
                    Ok(CrossCurrencyLegTerms {
                        currency,
                        floating: floating_terms(
                            convention,
                            instrument,
                            swaps,
                            if side == quoted_leg {
                                spread
                            } else {
                                Decimal::ZERO
                            },
                            calendars,
                            request,
                            &project_in_currency,
                        )?,
                        discount_curve: curves.discount(currency)?,
                        notional,
                    })
                };
                let pay_leg = leg(pay, BasisQuotedLeg::Pay)?;
                let receive_leg = leg(receive, BasisQuotedLeg::Receive)?;
                if pay_leg.currency == receive_leg.currency {
                    return Err(CurveInstanceError::Invalid(
                        "a cross-currency basis swap's legs are in two currencies",
                    ));
                }
                let last = last_payment(pay, receive, instrument, request)?;
                let swap = CrossCurrencyBasisSwapTerms {
                    schema_version: 1,
                    trade_id: trade_id(node.node)?,
                    version: first_version()?,
                    effective_date: instrument.start,
                    maturity_date: instrument.end,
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
                (RateCalibrationTerms::FxForward(Box::new(forward)), dates.end)
            }
            ObservableKind::OisFuture { .. } | ObservableKind::RateFuture { .. } => {
                return Err(CurveInstanceError::Unsupported {
                    kind: "rate future node",
                    reason: "a future's clearing rules, fixing history manifest and convexity source are held by no master yet",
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
    instrument: InstrumentDates,
    request: InstanceRequest<'_>,
) -> Result<Date, CurveInstanceError> {
    let paid = |leg: &LegConvention| -> Result<Date, CurveInstanceError> {
        let calendar = dates::resolved_calendar(&leg.calendar_id, request)?;
        Ok(convention_swap::last_payment(
            leg,
            &calendar,
            instrument,
            stub_type(leg.stub),
        )?)
    };
    Ok(paid(one)?.max(paid(other)?))
}

/// One leg's coupon terms, from its convention and the swap's declared terms.
fn leg_terms(
    leg: &LegConvention,
    instrument: InstrumentDates,
    swaps: &SwapHelperTerms,
    calendars: &mut Calendars,
    request: InstanceRequest<'_>,
) -> Result<LegTerms, CurveInstanceError> {
    let calendar = calendars.note(&leg.calendar_id, request)?;
    Ok(convention_swap::leg_terms(
        leg,
        &calendar,
        instrument,
        stub_type(leg.stub),
        swaps,
    )?)
}

/// A floating leg's terms: compounded overnight, or reset on a term index under its
/// declared reset rules, paying `spread`.
fn floating_terms(
    leg: &LegConvention,
    instrument: InstrumentDates,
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
    let index_calendar = calendars.observe(index, request)?;
    let terms = leg_terms(leg, instrument, swaps, calendars, request)?;
    let projection_curve = project(index)?;
    Ok(convention_swap::floating_terms(
        terms,
        FloatingIndex {
            index,
            calendar: index_calendar,
            projection_curve,
        },
        swaps,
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
