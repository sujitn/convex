//! A curve definition's construction, decoded strictly into the library's vocabulary, and
//! its admission at commit.

use convex_core::daycounts::DayCountConvention;
use convex_curves::contracts::{CalibrationMode, CurveRepresentation, CurveRole, FraSettlement};
use convex_curves::{ExtrapolationMethod, InterpolationMethod};
use convex_ports::curve_definition::{CurveDefinition, CurveForm, NodeDateRule};
use convex_ports::market_data_keys::{CurveValueMeasure, ObservableDefinition, ObservableKind};
use convex_ports::quote_event::QuoteUnit;
use convex_ports::reference_repository::ReferenceError;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use super::calibrated::FitSettings;

/// A definition's curve role: one the library builds, or one a desk can already name
/// but the library cannot build yet.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum DefinitionRole {
    /// A role the library builds.
    Library(CurveRole),
    /// A role the library does not build yet.
    Pending(PendingCurveRole),
}

/// Curve roles a definition may name before the library builds them. Each is written as
/// the library's variant will be, so stored definitions do not change when it arrives.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", deny_unknown_fields)]
pub enum PendingCurveRole {
    /// An inflation index curve.
    Inflation {
        /// The inflation index.
        index_id: String,
    },
}

/// A curve definition's construction: the library recipe's own fields, without its key,
/// reference date, values and dependencies, which an instance supplies.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Construction {
    /// Semantic role.
    pub role: DefinitionRole,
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

    /// The library role, or a typed refusal for one it cannot build yet.
    pub fn library_role(&self) -> Result<&CurveRole, super::CurveInstanceError> {
        match &self.role {
            DefinitionRole::Library(role) => Ok(role),
            DefinitionRole::Pending(PendingCurveRole::Inflation { .. }) => {
                Err(super::CurveInstanceError::Unsupported {
                    kind: "inflation curve",
                    reason: "the library has no inflation curve role or construction yet",
                })
            }
        }
    }
}

/// The library unit a ports unit maps to, or none for a unit no curve takes.
pub fn library_unit(unit: QuoteUnit) -> Option<convex_curves::contracts::QuoteUnit> {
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
        QuoteUnit::FaceAmount
        | QuoteUnit::ForwardPoints
        | QuoteUnit::ExchangeRate
        | QuoteUnit::IndexLevel => None,
    }
}

/// The curve value measure a supplied-value representation reads.
pub(super) fn measure_of(representation: CurveRepresentation) -> Option<CurveValueMeasure> {
    match representation {
        CurveRepresentation::DiscountFactors => Some(CurveValueMeasure::DiscountFactor),
        CurveRepresentation::ZeroRates { .. } => Some(CurveValueMeasure::ZeroRate),
        CurveRepresentation::SurvivalProbabilities => Some(CurveValueMeasure::SurvivalProbability),
        CurveRepresentation::IssuerSpreads => Some(CurveValueMeasure::ZeroSpread),
        CurveRepresentation::HazardRates => None,
    }
}

/// Admit one curve definition against its nodes' observables, before it is committed:
/// - its construction decodes into the library's fields;
/// - its form takes its calibration mode, and only a calibrated curve has fit settings;
/// - an overnight projection is a projection curve;
/// - an origin is a discount factor or survival probability of 1;
/// - each supplied curve value is the measure its representation reads;
/// - an FRA curve declares its settlement, and a fit suits its role;
/// - a piecewise repo curve's node sits at its loan's end date, where the library fits it.
///
/// A role, an instrument or a unit the library cannot build yet is admitted, and refused
/// when built. Returns the decoded construction, which a build uses. The build admits each
/// definition again, since the offline file importer does not and an observable it reads
/// may have changed.
pub fn admit_curve_definition<'o>(
    definition: &CurveDefinition,
    mut observable: impl FnMut(
        &convex_ports::market_data_keys::MarketDataKey,
    ) -> Result<&'o ObservableDefinition, ReferenceError>,
) -> Result<Construction, ReferenceError> {
    let construction = Construction::decode(definition)?;
    let direct = matches!(construction.calibration, CalibrationMode::Direct);
    let calibration_fits = match &definition.form {
        CurveForm::MoneyMarket => matches!(construction.calibration, CalibrationMode::Piecewise),
        CurveForm::Calibrated => !direct,
        _ => direct,
    };
    if !calibration_fits {
        return Err(invalid(
            "a curve of supplied values is direct, a money market curve piecewise, and a calibrated curve fitted",
        ));
    }
    if construction.fit.is_some() != (definition.form == CurveForm::Calibrated) {
        return Err(invalid("only a calibrated curve has fit settings"));
    }
    if matches!(definition.form, CurveForm::OvernightProjection { .. })
        && !matches!(
            construction.role,
            DefinitionRole::Library(CurveRole::Projection { .. })
        )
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
    for node in &definition.nodes {
        let observable = observable(&node.market_data_key)?;
        definition.check_node(node, observable)?;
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
    if let Some(fit) = &construction.fit {
        fit.admit(&construction)?;
    }
    Ok(construction)
}

pub(super) fn invalid(reason: &'static str) -> ReferenceError {
    ReferenceError::InvalidInput(reason)
}
