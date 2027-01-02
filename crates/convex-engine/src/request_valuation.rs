//! Request-time valuation of callables and floating rate notes: one
//! unpublished snapshot of one stored instrument, with the request's mark as a labelled
//! `request` quote, valued by the runtime as the stream values a bond. The mark is a
//! clean price, or the level the bond's rule quotes when its model values it: a
//! callable's yield to worst on its workouts or its OAS on HW1F trees, or a floating rate
//! note's discount margin. A bond whose rule no longer applies to its terms is refused.
#![forbid(unsafe_code)]
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use convex_core::contracts::{
    BusinessDate, CurveId, InstrumentId, MeasureId, ModelId, UtcTimestamp, ValuationSubject,
    Version,
};
use convex_ports::{
    configuration::{ConfigurationPin, InstrumentPin, NumericalSettings, SnapshotAssembly},
    fixing::{FixingKey, FixingRepository},
    level_pricing::{is_oas_callable, PricingMethod, NOT_AN_OAS_CALLABLE, RULE_DOES_NOT_APPLY},
    quote_event::{
        FieldUpdate, QuoteChange, QuoteEvent, QuoteEventKind, QuoteField, QuoteKey, QuoteQuality,
        QuoteValue,
    },
    reference_master::ResolvedBondReference,
    reference_repository::ReferenceError,
    snapshot::{MarketSnapshot, QuoteRequirement, SnapshotFixing},
    storage::StorageAdapter,
    TraitError,
};

use crate::context::{ValuationContext, ValuationContextSpec, ValuationScenario};
use crate::curve_resolution::CurveResolutionError;
use crate::index_fixings::ObservationsAt;
use crate::level_pricing::{check_level, LevelError, QuotedInput};
use crate::optional_valuation::{product_measures, product_model, values_own_level};
use crate::runtime::RuntimeServices;
use crate::snapshot::{read_curve_ids, SnapshotAssembler, SnapshotValuationResult};
use crate::RequestContext;
use rust_decimal::Decimal;

/// Quote source and session of a request's mark.
pub const REQUEST_SOURCE: &str = "request";

/// What the composed runtime fixes for every request it values: its measures, numerical
/// settings and build, and its plan's explicit fixings and source skew.
pub(crate) struct RequestValuer {
    assembler: SnapshotAssembler,
    measures: Vec<MeasureId>,
    numerical_settings: NumericalSettings,
    build_id: ModelId,
    fixings: Vec<FixingKey>,
    max_source_skew_ms: i64,
}

/// One request-time valuation and the unpublished snapshot it read.
pub struct RequestValuation {
    /// The runtime's valuation of the request context.
    pub result: SnapshotValuationResult,
    /// Every consumed (curve, version) pin, roots and dependencies.
    pub curves: Vec<(String, Version)>,
}

/// Why a request-time valuation was refused. Nothing is substituted.
#[derive(Debug, thiserror::Error)]
pub enum RequestValuationError {
    /// No runtime is composed, so nothing values callables and floating rate notes.
    #[error(
        "this server runs no runtime; callables and floating rate notes are valued through one"
    )]
    NoRuntime,
    /// Inline terms that are not the stored terms at the cutoff.
    #[error("callables and floating rate notes price stored terms: store these terms, or send the ones stored at the cutoff")]
    UnstoredTerms,
    /// A level out of its method's range, or for a bond its rule quotes by price.
    #[error(transparent)]
    Level(#[from] LevelError),
    /// The stored reference could not be read.
    #[error(transparent)]
    Reference(#[from] ReferenceError),
    /// A curve the valuation reads is missing, stale or does not fit its role.
    #[error(transparent)]
    Curves(#[from] CurveResolutionError),
    /// Assembly, admission or valuation failed.
    #[error(transparent)]
    Port(#[from] TraitError),
}

impl RequestValuer {
    /// The runtime's settings; references and configurations come from `storage`.
    pub(crate) fn new(services: &RuntimeServices, storage: &StorageAdapter) -> Self {
        let plan = &services.plan;
        Self {
            assembler: SnapshotAssembler::new(
                storage.bonds.clone(),
                storage.configs.clone(),
                services.fixings.clone(),
                services.snapshots.clone(),
            ),
            measures: plan.measures.clone(),
            numerical_settings: plan.numerical_settings.clone(),
            build_id: plan.build_id.clone(),
            fixings: plan.assembly.fixings.clone(),
            max_source_skew_ms: plan.assembly.max_source_skew_ms,
        }
    }

    /// The published fixings the runtime reads.
    pub(crate) fn fixings(&self) -> &dyn FixingRepository {
        self.assembler.fixings()
    }

    /// The fixings each of `observed` reads or misses at `known_at`, as a snapshot reads them
    /// ([`SnapshotAssembler::read_observed`]).
    pub(crate) async fn read_observed(
        &self,
        observed: &[ObservationsAt<'_>],
        known_at: UtcTimestamp,
    ) -> Result<Vec<SnapshotFixing>, TraitError> {
        self.assembler.read_observed(&[], observed, known_at).await
    }

    /// The one-instrument snapshot of `reference` at `known_at` and its context. The
    /// curves are the ones the product's valuation reads, read through `context` at its
    /// cutoff. A missing or stale one refuses the request as it does for bullets; a
    /// curve the product does not read refuses nothing. A level `mark` is in the field of
    /// the bond's rule, and only a bond whose model values its own level takes one: a
    /// callable's yield to worst on its workouts or its OAS on HW1F trees, or a floating
    /// rate note's discount margin. An OAS `mark` takes any callable the HW1F model values
    /// onto its trees, whatever its rule.
    pub(crate) async fn prepare(
        &self,
        context: &mut RequestContext,
        reference: &ResolvedBondReference,
        settlement_date: BusinessDate,
        known_at: UtcTimestamp,
        mark: Option<QuotedInput>,
    ) -> Result<(MarketSnapshot, ValuationContext, Vec<(String, Version)>), RequestValuationError>
    {
        // A bond revised since its rule was committed so that the rule no longer applies is
        // refused before anything is valued; Live fails each of its measures instead.
        if reference.is_rule_misapplied() {
            return Err(TraitError::InvalidInput(RULE_DOES_NOT_APPLY).into());
        }
        let rule_method = reference.pricing_method();
        let reference = &reference.record;
        let bond = reference
            .bond
            .as_ref()
            .ok_or(TraitError::InvalidInput("the stored reference is deleted"))?;
        // An OAS for a callable its rule quotes otherwise is the request's own method,
        // which its quote records; under an `oas` rule it is the rule's level.
        let quoted_by = match mark {
            Some(QuotedInput::Oas(_)) if rule_method != Some(&PricingMethod::Oas {}) => {
                if !is_oas_callable(bond) {
                    return Err(LevelError::Refused(NOT_AN_OAS_CALLABLE.into()).into());
                }
                Some(PricingMethod::Oas {})
            }
            _ => None,
        };
        let method = quoted_by.as_ref().or(rule_method);
        // The context reads its curves at its own cutoff, so the snapshot must share it.
        if known_at != context.cutoff.known_at {
            return Err(
                TraitError::InvalidInput("a request values at its context's cutoff").into(),
            );
        }
        let config = context.config();
        if !config.applies_to.matches(bond) {
            return Err(CurveResolutionError::NotCovered(context.id.clone()).into());
        }
        let model = product_model(bond, method);
        // A level out of its method's range is refused here, as the level stage
        // refuses a bullet's, not valued into a result whose every measure fails.
        let field = match mark {
            Some(QuotedInput::Level(level) | QuotedInput::Oas(level)) => {
                let method = method.filter(|_| values_own_level(model)).ok_or(
                    TraitError::InvalidInput(
                        "a level is valued at request time only as a callable's or perpetual's yield to worst, a callable's OAS, or a floating rate note's discount margin",
                    ),
                )?;
                check_level(method, level)?;
                method.quote_field()
            }
            _ => QuoteField::MidPrice,
        };
        // The runtime measure set for the product, as `worker::context` selects it.
        let measures: Vec<_> = self
            .measures
            .iter()
            .filter(|measure| product_measures(model).contains(&measure.as_str()))
            .cloned()
            .collect();
        if measures.is_empty() {
            return Err(TraitError::Unsupported(
                "the runtime requests no measure this product publishes",
            )
            .into());
        }
        // No product this path values reads a curve for its rule's level beyond those its
        // model reads: a bullet's level is priced before the router, a callable's yield to
        // worst reads no curve, and a callable's OAS and a note's margin read the curves
        // their price does.
        let roots: Vec<_> = read_curve_ids(model, &measures, None, &config.analytics_curves)
            .into_iter()
            .map(convex_core::ids::CurveId::new)
            .collect();
        let invalid = |_| TraitError::InvalidInput("invalid request identity");
        let configuration = ConfigurationPin {
            id: context.id.clone(),
            version: Version::new(config.version).map_err(invalid)?,
        };
        let curves = context.read(&roots).await?;
        let key = QuoteKey {
            instrument_id: reference.instrument_id.clone(),
            source: REQUEST_SOURCE.into(),
        };
        let instrument_id = InstrumentId::new(reference.instrument_id.as_str()).map_err(invalid)?;
        let assembly = SnapshotAssembly {
            as_of: known_at,
            known_at,
            generation: Version::new(1).map_err(invalid)?,
            configuration: configuration.clone(),
            // The snapshot narrows the selection to one instrument and a request quote,
            // so it does not claim the activation's selection.
            configuration_capture: None,
            instruments: vec![InstrumentPin {
                instrument_id: instrument_id.clone(),
                version: reference.version,
            }],
            // The mark is stamped at the cutoff, so it is never older than one millisecond.
            quotes: vec![QuoteRequirement {
                key: key.clone(),
                fields: vec![field],
                max_age_ms: 1,
                quoted_by: quoted_by.clone(),
            }],
            fixings: self.fixings.clone(),
            settlement_date: Some(settlement_date),
            required_curves: roots
                .iter()
                .map(|id| CurveId::new(id.as_str()))
                .collect::<Result<_, _>>()
                .map_err(invalid)?,
            curves: vec![],
            curve_recipes: curves.records().to_vec(),
            calibrations: curves.calibrations().to_vec(),
            max_source_skew_ms: self.max_source_skew_ms,
        };
        let events: Vec<_> = mark
            .map(|mark| {
                let (QuotedInput::Price(value)
                | QuotedInput::Level(value)
                | QuotedInput::Oas(value)) = mark;
                request_mark(key, field, value, known_at)
            })
            .into_iter()
            .collect();
        let snapshot = self.assembler.resolve(&assembly, &events).await?;
        let valuation = ValuationContext::new(ValuationContextSpec {
            snapshot_id: snapshot.id().clone(),
            generation: snapshot.content().generation,
            subject: ValuationSubject::InstrumentVersion {
                instrument_id,
                version: reference.version,
            },
            valuation_time: known_at,
            known_at,
            settlement_date,
            configuration,
            model_id: ModelId::new(model).map_err(invalid)?,
            build_id: self.build_id.clone(),
            reporting_currency: bond.currency,
            fixing_known_at: known_at,
            scenario: ValuationScenario::Base,
            numerical_settings: self.numerical_settings.clone(),
            measures,
        })?;
        let pins = curves
            .pins()
            .map(|(id, version)| (id.to_owned(), version))
            .collect();
        Ok((snapshot, valuation, pins))
    }
}

/// The request's mark as one image of `field` observed at the cutoff. It is classed
/// live: the runtime values only valid inputs, and a manual observation classes as
/// indicative. Its source and session name it a request mark.
fn request_mark(
    key: QuoteKey,
    field: QuoteField,
    value: Decimal,
    known_at: UtcTimestamp,
) -> QuoteEvent {
    let at = known_at.datetime().timestamp_millis();
    QuoteEvent {
        binding_version: None,
        schema_version: 1,
        key,
        session: REQUEST_SOURCE.into(),
        sequence: 1,
        source_time_ms: at,
        receive_time_ms: at,
        quality: QuoteQuality::Live,
        entitled: true,
        entitlement_tags: vec![],
        evidence_reference: None,
        event: QuoteEventKind::Image {
            fields: vec![QuoteChange {
                field,
                update: FieldUpdate::Set(QuoteValue {
                    value,
                    unit: field.unit(),
                }),
            }],
        },
    }
}
