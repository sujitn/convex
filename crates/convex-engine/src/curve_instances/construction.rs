//! A curve definition's construction, decoded strictly into the library's vocabulary, and
//! its admission at commit.

use convex_core::calendars::checked::MAX_BUSINESS_DAY_OFFSET;
use convex_core::daycounts::DayCountConvention;
use convex_core::ids::Tenor;
use convex_curves::contracts::{CalibrationMode, CurveRepresentation, CurveRole, FraSettlement};
use convex_curves::{ExtrapolationMethod, InterpolationMethod};
use convex_ports::curve_definition::{CurveDefinition, CurveForm, NodeDateRule};
use convex_ports::market_data_keys::{
    CurveValueMeasure, ObservableDefinition, ObservableKind, ObservableSchedule,
};
use convex_ports::quote_event::QuoteUnit;
use convex_ports::reference_repository::ReferenceError;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use super::calibrated::FitSettings;

/// A curve definition's construction: the library recipe's own fields, without its key,
/// reference date, values and dependencies, which an instance supplies.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Construction {
    /// Semantic role.
    pub role: CurveRole,
    /// Date-to-model-time basis.
    pub time_basis: DayCountConvention,
    /// What the curve's values are.
    pub representation: CurveRepresentation,
    /// Interpolation between pillars.
    pub interpolation: InterpolationMethod,
    /// Extension beyond the pillars.
    pub extrapolation: ExtrapolationMethod,
    /// Construction or calibration mode.
    pub calibration: CalibrationMode,
    /// An inflation curve's factor for each calendar month, January to December. Only their
    /// ratios matter, and a curve without them has no seasonality.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seasonal_factors: Option<[f64; 12]>,
    /// How an FRA node settles, for a curve with one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fra_settlement: Option<FraSettlement>,
    /// A calibrated curve's fit settings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fit: Option<FitSettings>,
}

impl Construction {
    /// Decode a definition's construction, refusing any unknown or missing field.
    pub fn decode(definition: &CurveDefinition) -> Result<Self, ReferenceError> {
        Self::deserialize(&definition.construction).map_err(|_| {
            ReferenceError::InvalidInput("a curve's construction is the library's own fields")
        })
    }
}

/// The library unit a ports unit maps to, or none for a unit no curve takes.
pub(super) fn library_unit(unit: QuoteUnit) -> Option<convex_curves::contracts::QuoteUnit> {
    use convex_curves::contracts::QuoteUnit as Library;
    match unit {
        QuoteUnit::PricePer100 => Some(Library::PricePer100),
        QuoteUnit::YieldDecimal | QuoteUnit::DecimalRate => Some(Library::DecimalRate),
        QuoteUnit::PercentRate => Some(Library::PercentRate),
        QuoteUnit::SpreadBasisPoints => Some(Library::BasisPoints),
        QuoteUnit::FuturePrice100MinusRate => Some(Library::FuturePrice100MinusRate),
        QuoteUnit::UpfrontFraction => Some(Library::UpfrontFraction),
        QuoteUnit::DiscountFactor => Some(Library::DiscountFactor),
        QuoteUnit::SurvivalProbability => Some(Library::SurvivalProbability),
        QuoteUnit::ForwardPoints => Some(Library::FxForwardPoints),
        QuoteUnit::FaceAmount | QuoteUnit::ExchangeRate => None,
    }
}

/// The curve value measure a supplied-value representation reads.
pub(super) fn measure_of(representation: CurveRepresentation) -> Option<CurveValueMeasure> {
    match representation {
        CurveRepresentation::DiscountFactors => Some(CurveValueMeasure::DiscountFactor),
        CurveRepresentation::ZeroRates { .. } => Some(CurveValueMeasure::ZeroRate),
        CurveRepresentation::SurvivalProbabilities => Some(CurveValueMeasure::SurvivalProbability),
        CurveRepresentation::IssuerSpreads => Some(CurveValueMeasure::ZeroSpread),
        CurveRepresentation::HazardRates | CurveRepresentation::IndexLevels => None,
    }
}

/// Admit one curve definition against its nodes' observables, before it is committed:
/// - its construction decodes into the library's fields;
/// - its form takes its calibration mode, and only a calibrated curve has fit settings;
/// - an overnight projection is a projection curve;
/// - an inflation curve, and only one, is built from zero-coupon inflation swaps. It holds
///   index levels, log-linear and not extrapolated, its seasonal factors are above 0, and its
///   nodes are swaps on its index under one convention;
/// - an origin is a discount factor or survival probability of 1;
/// - each supplied curve value is the measure its representation reads;
/// - an overnight index future's node states its convexity, zero or an observable's of the
///   same contract;
/// - an FRA curve declares its settlement, and a fit suits its role;
/// - a piecewise repo curve's node sits at its loan's end date, where the library fits it;
/// - FX and cross-currency nodes fit only a discount curve under another currency's
///   collateral, which no other node fits. Each pairs the curve's currency with its
///   collateral's, and a curve with FX forwards has one FX spot, of their convention and
///   so of their pair. A forward's tenor of days is at most 366 business days.
///
/// An instrument or a unit the library cannot build yet is admitted, and refused when
/// built. Returns the decoded construction, which a build uses.
/// The build admits each definition again, since the offline file importer does not and an
/// observable it reads may have changed.
pub fn admit_curve_definition<'o>(
    definition: &CurveDefinition,
    mut definition_of: impl FnMut(
        &convex_ports::market_data_keys::MarketDataKey,
    ) -> Result<&'o ObservableDefinition, ReferenceError>,
) -> Result<Construction, ReferenceError> {
    let construction = Construction::decode(definition)?;
    let direct = matches!(construction.calibration, CalibrationMode::Direct);
    let calibration_fits = match &definition.form {
        CurveForm::MoneyMarket | CurveForm::ZeroCouponInflationSwaps => {
            matches!(construction.calibration, CalibrationMode::Piecewise)
        }
        CurveForm::Calibrated => !direct,
        _ => direct,
    };
    if !calibration_fits {
        return Err(invalid(
            "a curve of supplied values is direct, a money market or inflation curve piecewise, and a calibrated curve fitted",
        ));
    }
    if construction.fit.is_some() != (definition.form == CurveForm::Calibrated) {
        return Err(invalid("only a calibrated curve has fit settings"));
    }
    if matches!(definition.form, CurveForm::OvernightProjection { .. })
        && !matches!(construction.role, CurveRole::Projection { .. })
    {
        return Err(invalid("an overnight projection is a projection curve"));
    }
    if let Some(origin) = &definition.origin {
        if !matches!(
            construction.representation,
            CurveRepresentation::DiscountFactors | CurveRepresentation::SurvivalProbabilities
        ) || origin.value.decimal() != Decimal::ONE
        {
            return Err(invalid(
                "an origin is a discount factor or survival probability of 1",
            ));
        }
    }
    let measure = measure_of(construction.representation);
    let mut observables = Vec::with_capacity(definition.nodes.len());
    for node in &definition.nodes {
        let observable = definition_of(&node.market_data_key)?;
        observables.push(observable);
        definition.check_node(node, observable)?;
        if let Some(key) = node.convexity_key() {
            definition_of(key)?.check_convexity_of(observable)?;
        }
        // A zero spread curve's one node is a zero spread, as its form already requires.
        if let ObservableKind::CurveValue {
            measure: supplied, ..
        } = &observable.kind
        {
            if !matches!(definition.form, CurveForm::ZeroSpread { .. })
                && Some(*supplied) != measure
            {
                return Err(invalid(
                    "a supplied curve value is the measure its curve's representation reads",
                ));
            }
        }
        if matches!(observable.kind, ObservableKind::RepoRate { .. })
            && matches!(construction.calibration, CalibrationMode::Piecewise)
            && node.date_rule != NodeDateRule::EndDate
        {
            return Err(invalid(
                "a piecewise repo curve's node sits at its loan's end date",
            ));
        }
        if matches!(observable.kind, ObservableKind::Fra { .. })
            && construction.fra_settlement.is_none()
        {
            return Err(invalid(
                "a curve with an FRA node declares the FRA settlement",
            ));
        }
    }
    if definition.form == CurveForm::Calibrated {
        admit_cross_currency_nodes(definition, &construction, &observables)?;
    }
    admit_inflation_curve(definition, &construction, &observables)?;
    if let Some(fit) = &construction.fit {
        fit.admit(&construction)?;
    }
    Ok(construction)
}

/// The collateral currency of a discount curve collateralised in another currency.
pub(super) fn foreign_collateral(
    construction: &Construction,
    definition: &CurveDefinition,
) -> Option<convex_core::Currency> {
    match construction.role {
        CurveRole::Discount {
            collateral_currency,
        } if collateral_currency != definition.currency => Some(collateral_currency),
        _ => None,
    }
}

/// Admit a calibrated curve's FX and cross-currency nodes: they fit only a discount curve
/// under another currency's collateral, and no other node fits it. Each node's pair is the
/// curve's currency and its collateral's. FX forwards run from the curve's one FX spot,
/// under its convention, which a commit ties to their pair, and a curve without forwards
/// has no spot. A forward's tenor of days counts at most 366 business days, the most a
/// calendar steps. `observables` are its nodes', in order.
fn admit_cross_currency_nodes(
    definition: &CurveDefinition,
    construction: &Construction,
    observables: &[&ObservableDefinition],
) -> Result<(), ReferenceError> {
    let collateral = foreign_collateral(construction, definition);
    let mut spots = Vec::new();
    let mut forwards = Vec::new();
    for &observable in observables {
        let pair = match &observable.kind {
            ObservableKind::FxSpot { pair } => {
                spots.push(observable);
                pair
            }
            ObservableKind::FxSwapPoints { pair } => {
                if matches!(
                    &observable.schedule,
                    Some(ObservableSchedule::Spot { tenor: Tenor::Days(days) })
                        if *days > MAX_BUSINESS_DAY_OFFSET.unsigned_abs()
                ) {
                    return Err(invalid(
                        "an FX forward's tenor of days is at most 366 business days",
                    ));
                }
                forwards.push(observable);
                pair
            }
            ObservableKind::CrossCurrencyBasis { pair, .. } => pair,
            _ if collateral.is_some() => {
                return Err(invalid(
                    "a curve under another currency's collateral is fitted only from FX and cross-currency nodes",
                ))
            }
            _ => continue,
        };
        let Some(collateral) = collateral else {
            return Err(invalid(
                "FX and cross-currency nodes fit only a discount curve under another currency's collateral",
            ));
        };
        let pairs = |one, other| (pair.base, pair.quote) == (one, other);
        if !pairs(definition.currency, collateral) && !pairs(collateral, definition.currency) {
            return Err(invalid(
                "an FX or cross-currency node pairs its curve's currency with its collateral's",
            ));
        }
    }
    match (spots.as_slice(), forwards.is_empty()) {
        ([], true) => Ok(()),
        ([spot], false) => {
            if forwards
                .iter()
                .any(|forward| forward.convention != spot.convention)
            {
                return Err(invalid("an FX forward's convention is its spot's"));
            }
            Ok(())
        }
        _ => Err(invalid(
            "a curve with FX forwards has one FX spot, and a curve without them none",
        )),
    }
}

/// Admit an inflation curve: only the form of zero-coupon inflation swaps builds one, and it
/// builds no other curve. The curve holds index levels, log-linear and not extrapolated, and
/// only it has seasonal factors, each above 0. Each node is a swap on the curve's index, and
/// all name one convention, so all read the index alike. `observables` are its nodes', in
/// order.
fn admit_inflation_curve(
    definition: &CurveDefinition,
    construction: &Construction,
    observables: &[&ObservableDefinition],
) -> Result<(), ReferenceError> {
    let is_of_swaps = definition.form == CurveForm::ZeroCouponInflationSwaps;
    let index_id = match &construction.role {
        CurveRole::Inflation { index_id } if is_of_swaps => index_id,
        CurveRole::Inflation { .. } => {
            return Err(invalid(
                "an inflation curve is built from zero-coupon inflation swaps",
            ))
        }
        _ if is_of_swaps => {
            return Err(invalid(
                "zero-coupon inflation swaps build an inflation curve",
            ))
        }
        _ if construction.seasonal_factors.is_some() => {
            return Err(invalid("only an inflation curve has seasonal factors"))
        }
        _ => return Ok(()),
    };
    if construction.representation != CurveRepresentation::IndexLevels
        || construction.interpolation != InterpolationMethod::LogLinear
        || construction.extrapolation != ExtrapolationMethod::None
    {
        return Err(invalid(
            "an inflation curve holds index levels, log-linear and not extrapolated",
        ));
    }
    if construction
        .seasonal_factors
        .iter()
        .flatten()
        .any(|factor| *factor <= 0.0)
    {
        return Err(invalid("a seasonal factor is above 0"));
    }
    let is_on_index = |observable: &&ObservableDefinition| {
        matches!(&observable.kind, ObservableKind::InflationZeroCoupon { index_id: swap_index_id }
            if swap_index_id.as_str() == index_id)
    };
    if !observables.iter().all(is_on_index) {
        return Err(invalid("an inflation curve's swaps are on its index"));
    }
    if observables
        .windows(2)
        .any(|pair| pair[0].convention != pair[1].convention)
    {
        return Err(invalid("an inflation curve's swaps share one convention"));
    }
    Ok(())
}

pub(super) fn invalid(reason: &'static str) -> ReferenceError {
    ReferenceError::InvalidInput(reason)
}
