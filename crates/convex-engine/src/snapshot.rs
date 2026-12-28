//! Snapshot assembly and valuation use cases. All numerical inputs/time are supplied.
#![forbid(unsafe_code)]

use convex_core::contracts::*;
use convex_ports::{
    configuration::ConfigurationPin,
    fixing::{FixingKey, FixingRepository},
    level_pricing::{PricingMethod, MAX_SNAPSHOT_BENCHMARK_SETS, RULE_DOES_NOT_APPLY},
    quote_event::{QuoteEvent, QuoteField, QuoteInput, QuoteKey},
    reference_master::{MasterDefinition, MasterKey, ReferenceLookup, ResolvedBondReference},
    reference_repository::{CalendarReads, ReferenceRepository},
    snapshot::*,
    storage::{ConfigStore, PricingSpec},
    TraitError,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    sync::Arc,
};

use crate::{
    cache::ValuationCache,
    calendars::{ResolvedCalendar, ResolvedCalendars},
    configured_swap::{BuiltSwaps, ConfiguredSwaps, ResolvedSwaps, SwapFixings, SwapReads},
    context::*,
    cross_currency_basis::{BasisCurveInputs, BasisCurves, CrossCurrencyBasisMarket},
    floating_valuation::{FloatingNote, NoteFixings},
    index_fixings::FixingCarry,
    market_ingestion::{IngestionOutcome, IngestionPolicy, MarketDataAssembler},
    market_overrides::LevelOverride,
    optional_valuation::{failure, Failure},
    pricing_router::{CrossCurrencyBasisInput, DatedSwapInput, PricingInput, PricingRouter},
    BuiltCurve,
};

/// Compiled fixed-bullet numerical policy; existing solver tolerances/limits remain unchanged.
pub const BOND_NUMERICAL_POLICY: &str = "convex-bond-router-v1";
/// Quantitative model implemented by this application slice.
pub const BOND_SNAPSHOT_MODEL: &str = "convex-fixed-bullet-router-v1";
/// Measures this slice publishes, each read from the router's quote at the mid mark.
/// Key-rate measures follow the router's standard tenors and labels.
pub const RUNTIME_MEASURES: [&str; 26] = [
    "clean_price_mid",
    "dirty_price_mid",
    "accrued_interest",
    "ytm_mid",
    "modified_duration_mid",
    "convexity_mid",
    "dv01_mid",
    "z_spread_mid",
    "i_spread_mid",
    "asw_mid",
    "macaulay_duration_mid",
    "effective_duration_mid",
    "effective_convexity_mid",
    "spread_duration_mid",
    "pv01_mid",
    "cs01_mid",
    "krd_3m_mid",
    "krd_6m_mid",
    "krd_1y_mid",
    "krd_2y_mid",
    "krd_3y_mid",
    "krd_5y_mid",
    "krd_7y_mid",
    "krd_10y_mid",
    "krd_20y_mid",
    "krd_30y_mid",
];
/// The model a sinking-fund bond is valued under: the router, on its mandatory sinking
/// cash, per 100 original face.
pub const SINKING_FUND_SNAPSHOT_MODEL: &str = "convex-sinking-fund-router-v1";
/// A sinking-fund bond's factor at settlement: the fraction of its original face still to be
/// paid, by which a price per 100 current face becomes one per 100 original face.
pub const FACTOR_MEASURE: &str = "factor";
/// The measures a sinking-fund bond publishes: the router's, and its factor.
pub const SINKING_FUND_MEASURES: [&str; 27] = with_factor(RUNTIME_MEASURES);
/// The kind a result's provenance names each curve version it read under.
const CURVE_INPUT_KIND: &str = "curve";
/// The kind a result's provenance names each calendar version it took dates on by.
pub(crate) const CALENDAR_INPUT_KIND: &str = "calendar";
/// The spread to the benchmark set's interpolated yield, published only for a fixed bullet
/// or a sinking-fund bond whose pricing rule names a set it reads within.
pub const G_SPREAD_MEASURE: &str = "g_spread_mid";
/// The yield-yield asset swap spread, in basis points, and the par rate of the dated swap
/// it is taken against, a decimal as the yield is: published only for a plain bullet whose configuration
/// names a dated swap.
pub const YIELD_YIELD_MEASURES: [&str; 2] = ["asw_yield_yield_mid", "dated_swap_rate_mid"];
/// The cross-currency yield-yield asset swap spread, in basis points: the yield-yield spread
/// and the funding leg's basis. Published, with that basis, only for a plain bullet whose
/// configuration names a cross-currency basis swap.
pub const CROSS_CURRENCY_YIELD_YIELD_MEASURE: &str = "xccy_asw_yield_yield_mid";
/// The par spread, in basis points, on the funding currency's leg of that basis swap.
pub const FUNDING_LEG_BASIS_MEASURE: &str = "xccy_funding_leg_basis_mid";
/// The measures read from the configuration's cross-currency basis swap.
pub const CROSS_CURRENCY_BASIS_MEASURES: [&str; 2] = [
    CROSS_CURRENCY_YIELD_YIELD_MEASURE,
    FUNDING_LEG_BASIS_MEASURE,
];
/// Whether a runtime publishes `measure` for some bond: a measure of its fixed bullet or
/// sinking-fund slice, the G-spread, or a measure against a configured swap.
pub(crate) fn is_runtime_measure(measure: &str) -> bool {
    SINKING_FUND_MEASURES.contains(&measure)
        || measure == G_SPREAD_MEASURE
        || is_swap_measure(measure)
}
/// Whether `measure` is read against one of the configuration's swaps.
pub(crate) fn is_swap_measure(measure: &str) -> bool {
    YIELD_YIELD_MEASURES.contains(&measure) || CROSS_CURRENCY_BASIS_MEASURES.contains(&measure)
}
/// Whether `bond`'s valuation on `snapshot` publishes `measure`, one read against a
/// configured swap ([`is_swap_measure`]): a plain bullet's, when the configuration names
/// the swap.
pub(crate) fn is_swap_measure_published(
    snapshot: &MarketSnapshot,
    bond: &convex_ports::reference_data::BondReferenceData,
    measure: &str,
) -> bool {
    let configuration = &snapshot.content().configuration;
    let is_named = if CROSS_CURRENCY_BASIS_MEASURES.contains(&measure) {
        configuration.cross_currency_basis.is_some()
    } else {
        YIELD_YIELD_MEASURES.contains(&measure) && configuration.dated_swap.is_some()
    };
    is_named && convex_ports::level_pricing::is_plain_bullet(bond)
}
/// Which of the configuration's swaps any of `measures` is read from on `bond`, its quote
/// read by `method`: none for anything but a plain bullet, and every measure of a bond
/// quoted over a swap.
fn swap_reads(
    measures: &[MeasureId],
    bond: &convex_ports::reference_data::BondReferenceData,
    method: Option<&PricingMethod>,
) -> SwapReads {
    if !convex_ports::level_pricing::is_plain_bullet(bond) {
        return SwapReads::default();
    }
    let is_asked = |named: &[&str]| measures.iter().any(|m| named.contains(&m.as_str()));
    SwapReads {
        dated_swap: method.is_some_and(PricingMethod::is_over_dated_swap)
            || is_asked(&YIELD_YIELD_MEASURES)
            || is_asked(&[CROSS_CURRENCY_YIELD_YIELD_MEASURE]),
        cross_currency_basis: method.is_some_and(PricingMethod::is_over_cross_currency_basis)
            || is_asked(&CROSS_CURRENCY_BASIS_MEASURES),
    }
}
/// `content`'s configuration with the records its swaps resolved to.
fn resolved_swaps(content: &SnapshotContent) -> ResolvedSwaps<'_> {
    ResolvedSwaps {
        configuration: &content.configuration,
        dated_swap: content.dated_swap.as_ref(),
        cross_currency_basis: content.cross_currency_basis.as_ref(),
    }
}

/// `measures` and the factor.
const fn with_factor(measures: [&'static str; 26]) -> [&'static str; 27] {
    let mut all = [FACTOR_MEASURE; 27];
    let mut index = 0;
    while index < measures.len() {
        all[index] = measures[index];
        index += 1;
    }
    all
}
/// Measures read from curves: spreads and curve risk. The others read the mid quote's
/// own yield, so a plan that asks for none of these prices without curves.
fn curve_measure(measure: &str) -> bool {
    matches!(measure, "z_spread_mid" | "i_spread_mid" | "asw_mid")
        || is_swap_measure(measure)
        || curve_risk_measure(measure)
}
/// The configured curves one valuation is judged on: a callable's discount curve on HW1F trees,
/// a floating rate note's discount and reference curves, and another bond's discount and
/// swap curves when it asks for a spread or curve-risk measure, or the one its rule's
/// `method` prices a level over. A callable on its workouts reads
/// none. No snapshot valuation reads the government curve: a G-spread reads the
/// benchmark set's quotes. A cross-currency basis swap's other curves are followed, not
/// judged ([`CurveReads`]).
pub(crate) fn read_curve_ids<'c>(
    model: &str,
    measures: &[MeasureId],
    method: Option<&PricingMethod>,
    curves: &'c convex_ports::storage::AnalyticsCurves,
) -> Vec<&'c str> {
    let second = if model == crate::optional_valuation::OPTIONAL_SNAPSHOT_MODEL {
        None
    } else if model == crate::floating_valuation::FLOATING_SNAPSHOT_MODEL {
        curves.frn_reference_curve.as_ref()
    } else if measures.iter().any(|m| curve_measure(m.as_str())) {
        curves.swap_curve.as_ref()
    } else {
        // Only the curves the level stage reads the bond's level over, if any.
        return method
            .map_or(&[][..], PricingMethod::level_curves)
            .iter()
            .filter_map(|curve| curve.of(Some(&curves.discount_curve), curves.swap_curve.as_ref()))
            .map(|id| id.as_str())
            .collect();
    };
    std::iter::once(&curves.discount_curve)
        .chain(second)
        .map(|id| id.as_str())
        .collect()
}
/// The configured curves one valuation reads.
pub(crate) struct CurveReads<'s> {
    /// Those it is judged on ([`read_curve_ids`]).
    pub judged: Vec<&'s str>,
    /// Its cross-currency basis swap's others. A change to one values the bond again, and its
    /// quality marks only what is read from the swap ([`followed_quality`]). None for a
    /// valuation that does not read the swap.
    pub followed: Vec<&'s str>,
}
/// The configured curves a valuation for `spec` reads on `snapshot`.
pub(crate) fn curve_reads<'s>(
    snapshot: &'s MarketSnapshot,
    spec: &ValuationContextSpec,
) -> CurveReads<'s> {
    let configuration = &snapshot.content().configuration;
    let rule = match &spec.subject {
        ValuationSubject::InstrumentVersion { instrument_id, .. } => {
            snapshot.pricing_rule(instrument_id.as_str())
        }
        _ => None,
    };
    let judged = read_curve_ids(
        spec.model_id.as_str(),
        &spec.measures,
        rule.map(|rule| &rule.method),
        &configuration.analytics_curves,
    );
    let reads_basis =
        subject_swap_reads(snapshot, spec).is_some_and(|(_, reads)| reads.cross_currency_basis);
    let followed = BasisCurves::of(configuration)
        .filter(|_| reads_basis)
        .into_iter()
        .flat_map(BasisCurves::into_array)
        .filter(|id| !judged.contains(id))
        .collect();
    CurveReads { judged, followed }
}
/// The quality of the curves `followed` on `snapshot`, which what is read from the
/// cross-currency basis swap is no better than; or why it reads none of them: one is
/// missing, stale or invalid, or a demonstration's outside a `demo` composition. `Valid`
/// when it follows none.
pub(crate) fn followed_quality(
    snapshot: &MarketSnapshot,
    followed: &[&str],
    demo: bool,
) -> Result<DataQuality, Failure> {
    use convex_ports::snapshot::SnapshotIssueKind as K;
    let inputs = snapshot.curve_inputs(followed);
    if let Some(unheld) = followed
        .iter()
        .find(|id| !inputs.curves().iter().any(|held| held.as_str() == **id))
    {
        return Err(failure(
            ErrorCode::CalibrationFailed,
            format!("the cross-currency basis swap's curve {unheld} is not in the snapshot"),
        ));
    }
    let judged = snapshot.quality_of(&inputs);
    match judged.quality {
        DataQuality::Valid | DataQuality::Indicative | DataQuality::Delayed => {
            return Ok(judged.quality)
        }
        DataQuality::Demo if demo => return Ok(judged.quality),
        DataQuality::Demo | DataQuality::Stale | DataQuality::Invalid => {}
    }
    let refusing = judged
        .issues
        .iter()
        .find(|issue| !matches!(issue.reason, K::Indicative | K::Delayed));
    Err(failure(
        refusing.map_or(ErrorCode::MissingMarketData, |issue| {
            issue_code(issue.reason)
        }),
        format!(
            "the cross-currency basis swap's {} is not usable at the cutoff",
            refusing.map_or("curves", |issue| issue.dependency.as_str())
        ),
    ))
}
/// The code a measure fails with when `reason` keeps an input it reads from being used.
pub(crate) fn issue_code(reason: convex_ports::snapshot::SnapshotIssueKind) -> ErrorCode {
    use convex_ports::snapshot::SnapshotIssueKind as K;
    match reason {
        K::Stale => ErrorCode::StaleInput,
        K::Gap | K::Closed | K::AwaitingImage => ErrorCode::DataGap,
        K::Unauthorized => ErrorCode::EntitlementDenied,
        K::MissingCurve => ErrorCode::CalibrationFailed,
        _ => ErrorCode::MissingMarketData,
    }
}
/// The bond `spec` values on `snapshot`, and which configured swaps its valuation reads.
fn subject_swap_reads<'s>(
    snapshot: &'s MarketSnapshot,
    spec: &ValuationContextSpec,
) -> Option<(
    &'s convex_ports::reference_data::BondReferenceData,
    SwapReads,
)> {
    let ValuationSubject::InstrumentVersion { instrument_id, .. } = &spec.subject else {
        return None;
    };
    let reference = snapshot.reference(instrument_id.as_str())?;
    let bond = reference.record.bond.as_ref()?;
    // The method the valuation reads the bond's quote by: the request's, else its rule's.
    let method = match snapshot.quotes_for(instrument_id.as_str()) {
        [quote] => quote.requirement.quoted_method(reference.pricing_method()),
        _ => reference.pricing_method(),
    };
    Some((bond, swap_reads(&spec.measures, bond, method)))
}
/// The snapshot inputs one valuation context is judged on, with `fixings` the fixings its floating
/// rate note reads ([`fixing_reads`]).
pub(crate) fn valuation_inputs<'a>(
    snapshot: &'a MarketSnapshot,
    spec: &ValuationContextSpec,
    fixings: &[FixingKey],
) -> Result<convex_ports::snapshot::InputSet<'a>, TraitError> {
    let ValuationSubject::InstrumentVersion { instrument_id, .. } = &spec.subject else {
        return Err(TraitError::Unsupported("trade economics unavailable"));
    };
    let curves = curve_reads(snapshot, spec).judged;
    Ok(snapshot.inputs(instrument_id.as_str(), &curves, fixings))
}
/// Quality of the inputs one valuation context reads, never the whole snapshot's, with
/// `observed` the fixings it observes ([`valued_fixings`]). A configured swap's fixings, and
/// the curves a cross-currency basis swap adds, are not judged: one missing fails only the
/// swap's measures.
pub(crate) fn valuation_quality(
    snapshot: &MarketSnapshot,
    spec: &ValuationContextSpec,
    observed: Option<&ObservedFixings>,
) -> Result<convex_ports::snapshot::SnapshotQuality, TraitError> {
    // Only a note's fixings are judged.
    let reads = match observed {
        Some(note @ ObservedFixings::Note(_)) => fixing_reads(snapshot, Some(note)),
        _ => FixingReads::default(),
    };
    Ok(snapshot.quality_of(&valuation_inputs(snapshot, spec, reads.judged())?))
}
/// The fixings one valuation context observes, by the snapshot's date, on the calendars
/// `valuator` resolves: its floating rate note's, or, for a plain bullet valued against the
/// configuration's swaps, theirs to its maturity. None for any other subject.
pub(crate) fn valued_fixings(
    snapshot: &MarketSnapshot,
    spec: &ValuationContextSpec,
    valuator: &SnapshotValuator,
) -> Option<ObservedFixings> {
    let ValuationSubject::InstrumentVersion { instrument_id, .. } = &spec.subject else {
        return None;
    };
    let settlement = spec.settlement_date.date();
    if let Some(note) = note_fixings(
        snapshot,
        instrument_id.as_str(),
        settlement,
        &valuator.calendars,
    ) {
        return Some(ObservedFixings::Note(Box::new(note)));
    }
    let (bond, reads) = subject_swap_reads(snapshot, spec)?;
    let content = snapshot.content();
    let observed = valuator
        .swaps
        .built(resolved_swaps(content), reads, &valuator.calendars)
        .observed_by(settlement, bond.maturity_date?, as_of_date(content.as_of));
    (!observed.is_empty()).then_some(ObservedFixings::Swaps(observed))
}
/// The fixings one valuation observes: its floating rate note's, or those of each index of
/// the configured swaps its plain bullet is valued against.
#[cfg_attr(test, derive(Clone))]
pub(crate) enum ObservedFixings {
    Note(Box<NoteFixings>),
    Swaps(Vec<SwapFixings>),
}
/// Why each measure of one valuation context fails whatever its market data: the bond's
/// terms changed since its rule was committed so that the rule no longer applies, or it is
/// a callable beyond the plan's bound on HW1F trees.
pub(crate) fn valuation_refusal(
    snapshot: &MarketSnapshot,
    spec: &ValuationContextSpec,
) -> Option<(ErrorCode, &'static str)> {
    let ValuationSubject::InstrumentVersion { instrument_id, .. } = &spec.subject else {
        return None;
    };
    let instrument_id = instrument_id.as_str();
    if snapshot.reference(instrument_id)?.is_rule_misapplied() {
        Some((ErrorCode::InvalidInput, RULE_DOES_NOT_APPLY))
    } else if spec.model_id.as_str() == crate::optional_valuation::OPTIONAL_SNAPSHOT_MODEL
        && crate::optional_valuation::callables_beyond_bound(&snapshot.content().references)
            .any(|beyond| beyond == instrument_id)
    {
        Some((
            ErrorCode::SolverLimit,
            crate::optional_valuation::BEYOND_CALLABLE_BOUND,
        ))
    } else {
        None
    }
}
/// Measures read from the router's frozen-Z curve risk, which fails as one `curve_risk` field.
fn curve_risk_measure(measure: &str) -> bool {
    matches!(
        measure,
        "effective_duration_mid"
            | "effective_convexity_mid"
            | "spread_duration_mid"
            | "pv01_mid"
            | "cs01_mid"
    ) || (measure.starts_with("krd_") && RUNTIME_MEASURES.contains(&measure))
}

pub use convex_ports::configuration::{InstrumentPin, SnapshotAssembly};

/// Assemble then publish one complete immutable manifest. This creates no scheduler or background task.
#[derive(Clone)]
pub struct SnapshotAssembler {
    references: Arc<dyn ReferenceRepository>,
    configurations: Arc<dyn ConfigStore>,
    fixings: Arc<dyn FixingRepository>,
    snapshots: Arc<dyn SnapshotRepository>,
}
impl SnapshotAssembler {
    /// Genuine I/O boundaries; adapters choose their backend without entering pure pricing.
    pub fn new(
        references: Arc<dyn ReferenceRepository>,
        configurations: Arc<dyn ConfigStore>,
        fixings: Arc<dyn FixingRepository>,
        snapshots: Arc<dyn SnapshotRepository>,
    ) -> Self {
        Self {
            references,
            configurations,
            fixings,
            snapshots,
        }
    }
    /// Replay a bounded normalized event trace in recorded delivery order, filtering both cutoffs.
    /// No current/live source is queried. Invalid traces fail before publication.
    pub async fn assemble(
        &self,
        request: &SnapshotAssembly,
        events: &[QuoteEvent],
    ) -> Result<MarketSnapshot, TraitError> {
        let snapshot = self.resolve(request, events).await?;
        self.snapshots.publish(&snapshot).await?;
        Ok(snapshot)
    }
    /// Rebuild a committed checkpoint's snapshot `id` from its trace and publish it, as
    /// `assemble` does: an exact retry when it is stored, stored again when it is not.
    /// `None`, and nothing published, when the rebuild has another id.
    pub async fn restore(
        &self,
        request: &SnapshotAssembly,
        events: &[QuoteEvent],
        id: &SnapshotId,
    ) -> Result<Option<MarketSnapshot>, TraitError> {
        let snapshot = self.resolve(request, events).await?;
        if snapshot.id() != id {
            return Ok(None);
        }
        self.snapshots.publish(&snapshot).await?;
        Ok(Some(snapshot))
    }
    /// Resolve without publishing, within [`SnapshotBounds::Standard`].
    pub async fn resolve(
        &self,
        request: &SnapshotAssembly,
        events: &[QuoteEvent],
    ) -> Result<MarketSnapshot, TraitError> {
        let configuration = self.configuration(request).await?;
        self.resolve_with_configuration(request, events, configuration, SnapshotBounds::Standard)
            .await
    }
    async fn configuration(
        &self,
        request: &SnapshotAssembly,
    ) -> Result<convex_ports::storage::BondPricingConfig, TraitError> {
        self.configurations
            .get_version(
                request.configuration.id.as_str(),
                request.configuration.version.get(),
            )
            .await?
            .ok_or(TraitError::InvalidInput(
                "missing exact snapshot configuration",
            ))
    }
    /// Resolve supplied immutable quantitative content without staging or publishing it,
    /// within `bounds`: a dry run of a Live configuration resolves within the Live ones.
    /// The same reference, curve and quality checks govern actual assembly and dry runs.
    pub async fn resolve_with_configuration(
        &self,
        request: &SnapshotAssembly,
        events: &[QuoteEvent],
        configuration: convex_ports::storage::BondPricingConfig,
        bounds: SnapshotBounds,
    ) -> Result<MarketSnapshot, TraitError> {
        validate_request(request, events, bounds)?;
        let references = self.references(request, &configuration).await?;
        let capture = capture_ms(request);
        let selected: BTreeSet<_> = request
            .quotes
            .iter()
            .map(|requirement| {
                (
                    requirement.key.instrument_id.as_str(),
                    &requirement.key.source,
                )
            })
            .collect();
        let mut quotes = IngestedQuotes::new(bounds)?;
        for event in events {
            if event.source_time_ms > request.as_of.datetime().timestamp_millis()
                || event.receive_time_ms > request.known_at.datetime().timestamp_millis()
                || !selected.contains(&(event.key.instrument_id.as_str(), &event.key.source))
            {
                continue;
            }
            quotes.ingest(event.clone(), capture);
        }
        let quotes = quotes.quotes(&request.quotes, capture);
        self.build(request, configuration, references, quotes, bounds)
            .await
    }
    /// The pinned references `request` selects, each with its pricing rule in force, each
    /// benchmark set the rules name that is in force too, once, and the configuration's
    /// dated swap and cross-currency basis.
    async fn references(
        &self,
        request: &SnapshotAssembly,
        configuration: &convex_ports::storage::BondPricingConfig,
    ) -> Result<ResolvedReferences, TraitError> {
        if configuration.config_id != request.configuration.id.as_str()
            || configuration.version != request.configuration.version.get()
        {
            return Err(TraitError::Conflict(
                "configuration adapter returned another revision",
            ));
        }
        let lookup = ReferenceLookup {
            as_of: request.as_of,
            known_at: request.known_at,
        };
        let mut references = Vec::with_capacity(request.instruments.len());
        // Each calendar is read once at the cutoff, whatever the bonds naming it.
        let mut calendars = CalendarReads::at(lookup);
        for pin in &request.instruments {
            let id = convex_core::ids::InstrumentId::from(pin.instrument_id.clone());
            let record = self
                .references
                .get_version(&id, pin.version)
                .await
                .map_err(reference_error)?
                .ok_or(TraitError::InvalidInput(
                    "missing exact snapshot instrument",
                ))?;
            if record.instrument_id != id
                || record.version != pin.version
                || record.recorded_at > request.known_at
            {
                return Err(TraitError::Conflict(
                    "reference adapter returned another/later revision",
                ));
            }
            if record.bond.is_none() {
                return Err(TraitError::InvalidInput(
                    "snapshot reference is a tombstone",
                ));
            }
            let mut resolved = self
                .references
                .resolve_reading(record, &mut calendars)
                .await
                .map_err(reference_error)?;
            // The rule in force at the cutoff, pinned with the references.
            resolved.pricing_rule = self
                .references
                .pricing_rule_for_valuation(&id, lookup)
                .await
                .map_err(reference_error)?;
            references.push(resolved);
        }
        let named: BTreeSet<_> = references
            .iter()
            .filter_map(|reference| reference.pricing_rule.as_ref()?.benchmark_set_id.clone())
            .collect();
        if named.len() > MAX_SNAPSHOT_BENCHMARK_SETS {
            return Err(TraitError::CapacityExceeded);
        }
        let mut benchmark_sets = Vec::with_capacity(named.len());
        for id in named {
            // A set not in force is left out, and only the bonds quoted to it fail.
            if let Some(set) = self
                .references
                .benchmark_set_for_valuation(&id, lookup)
                .await
                .map_err(reference_error)?
            {
                benchmark_sets.push(set);
            }
        }
        let dated_swap = match &configuration.dated_swap {
            None => None,
            Some(config) => priceable_swap(
                self.references
                    .dated_swap_reading(&config.convention_id, &mut calendars)
                    .await,
            )?,
        };
        let cross_currency_basis = match (&configuration.cross_currency_basis, &dated_swap) {
            (Some(config), Some(dated_swap)) => priceable_swap(
                self.references
                    .cross_currency_basis_reading(&config.convention_id, dated_swap, &mut calendars)
                    .await,
            )?,
            _ => None,
        };
        Ok(ResolvedReferences {
            references: SnapshotReferences::new(references),
            benchmark_sets: benchmark_sets.into(),
            dated_swap,
            cross_currency_basis,
        })
    }
    /// Resolve the exact configuration and the pinned references `request` selects, at its
    /// cutoff, for reuse by later snapshots of the same selection. Only a Live
    /// runtime pins, so the request is within the Live bounds.
    pub(crate) async fn pin(&self, request: &SnapshotAssembly) -> Result<PinnedInputs, TraitError> {
        validate_frame(request, &[], SnapshotBounds::Live)?;
        validate_instruments(request)?;
        let configuration = self.configuration(request).await?;
        let references = self.references(request, &configuration).await?;
        let calendars = calendar_versions(&references);
        let lookup = ReferenceLookup {
            as_of: request.as_of,
            known_at: request.known_at,
        };
        let mut next_calendar_revision: Option<UtcTimestamp> = None;
        for (calendar_id, version) in &calendars {
            if let Some(from) = self.next_revision(calendar_id, *version, lookup).await? {
                next_calendar_revision =
                    Some(next_calendar_revision.map_or(from, |next| next.min(from)));
            }
        }
        Ok(PinnedInputs {
            activation: activation_revision(request),
            configuration_pin: request.configuration.clone(),
            instruments: request.instruments.clone(),
            configuration,
            references,
            calendars: calendars.into_keys().collect(),
            next_calendar_revision,
            notes: FixingReaders::default(),
            epoch: None,
            last: None,
        })
    }
    /// The first start of a version of `calendar_id` later than `version`, known at
    /// `lookup`: where a revision already committed takes effect. A calendar is revised,
    /// never ended, so each later version known starts after `lookup.as_of`.
    async fn next_revision(
        &self,
        calendar_id: &ReferenceDataId,
        version: Version,
        lookup: ReferenceLookup,
    ) -> Result<Option<UtcTimestamp>, TraitError> {
        let key = MasterKey::Calendar(calendar_id.clone());
        let mut held = self
            .references
            .get_master(&key)
            .await
            .map_err(reference_error)?;
        let mut next: Option<UtcTimestamp> = None;
        while let Some(record) = held.filter(|record| record.version > version) {
            if record.recorded_at <= lookup.known_at {
                let from = record.definition.effective().from;
                next = Some(next.map_or(from, |next| next.min(from)));
            }
            held = match Version::new(record.version.get() - 1) {
                Ok(earlier) if earlier > version => self
                    .references
                    .get_master_version(&key, earlier)
                    .await
                    .map_err(reference_error)?,
                _ => None,
            };
        }
        Ok(next)
    }
    /// When the newest version of each of `calendar_ids` was recorded: the latest of them.
    pub(crate) async fn latest_calendar_commit(
        &self,
        calendar_ids: impl IntoIterator<Item = &ReferenceDataId>,
    ) -> Result<Option<UtcTimestamp>, TraitError> {
        let mut latest = None;
        for calendar_id in calendar_ids {
            let newest = self
                .references
                .get_master(&MasterKey::Calendar(calendar_id.clone()))
                .await
                .map_err(reference_error)?;
            latest = latest.max(newest.map(|record| record.recorded_at));
        }
        Ok(latest)
    }
    /// Resolve over quote state the caller already ingested and inputs it pinned, without
    /// publishing. Live mode keeps both in memory; market data is not stored. Fixings are
    /// read at this request's cutoff. The quote entries that did not change since the
    /// last snapshot are shared with it.
    ///
    /// `epoch` names `request`'s selection. The caller changes it whenever the request's
    /// instruments, requirements, configuration or capture may have changed; otherwise
    /// only the request's cutoffs, generation and curve records change. Within
    /// one epoch, the instruments the pinned inputs were checked against are not compared
    /// again, and only the quote entries that may have changed are looked at.
    ///
    /// The snapshot is derived from the last one these inputs resolved, which is what
    /// `MarketSnapshot::new` would return for it. Its curves are not built here: the caller
    /// builds them to value on, by [`crate::curve_replay::BuiltSnapshot::build`], which
    /// fails if one cannot be built.
    pub(crate) async fn resolve_ingested(
        &self,
        request: &SnapshotAssembly,
        epoch: u64,
        pinned: &mut PinnedInputs,
        quotes: &mut IngestedQuotes,
    ) -> Result<Arc<MarketSnapshot>, TraitError> {
        // The instruments are distinct: `pin` checked them, and the pinned inputs serve
        // only the same instruments.
        validate_frame(request, &[], SnapshotBounds::Live)?;
        if !pinned.serves_epoch(request, epoch) {
            return Err(TraitError::Conflict(
                "pinned inputs belong to another selection",
            ));
        }
        let content = self
            .content(
                request,
                pinned.configuration.clone(),
                pinned.references.clone(),
                quotes.live_quotes(&request.quotes, epoch, capture_ms(request)),
                &mut pinned.notes,
            )
            .await?;
        let snapshot = Arc::new(match &pinned.last {
            Some(last) => last.next(content)?,
            None => MarketSnapshot::bounded(content, SnapshotBounds::Live)?,
        });
        pinned.last = Some(snapshot.clone());
        Ok(snapshot)
    }
    async fn build(
        &self,
        request: &SnapshotAssembly,
        configuration: convex_ports::storage::BondPricingConfig,
        references: ResolvedReferences,
        quotes: Vec<SharedQuote>,
        bounds: SnapshotBounds,
    ) -> Result<MarketSnapshot, TraitError> {
        MarketSnapshot::bounded(
            self.content(
                request,
                configuration,
                references,
                quotes,
                &mut FixingReaders::default(),
            )
            .await?,
            bounds,
        )
    }
    /// A snapshot's content: the request's frame, the given inputs and quote entries, and
    /// the fixings its references require, read at its cutoff. `notes` holds the floating
    /// rate notes of `resolved`'s references.
    async fn content(
        &self,
        request: &SnapshotAssembly,
        configuration: convex_ports::storage::BondPricingConfig,
        resolved: ResolvedReferences,
        quotes: Vec<SharedQuote>,
        notes: &mut FixingReaders,
    ) -> Result<SnapshotContent, TraitError> {
        let ResolvedReferences {
            references,
            benchmark_sets,
            dated_swap,
            cross_currency_basis,
        } = resolved;
        let swaps = ResolvedSwaps {
            configuration: &configuration,
            dated_swap: dated_swap.as_ref(),
            cross_currency_basis: cross_currency_basis.as_ref(),
        };
        let RequiredFixings { keys, carries } =
            required_fixings(request, swaps, &references, notes)?;
        let fixings = self
            .read_with_carries(keys, &carries, request.known_at)
            .await?;
        Ok(SnapshotContent {
            schema_version: SNAPSHOT_SCHEMA,
            as_of: request.as_of,
            known_at: request.known_at,
            generation: request.generation,
            configuration,
            configuration_capture: request.configuration_capture.clone(),
            references,
            quotes,
            fixings,
            required_curves: crate::curve_resolution::snapshot_required_curves(request),
            curves: request.curves.clone(),
            curve_recipes: request.curve_recipes.clone(),
            calibrations: request.calibrations.clone(),
            max_source_skew_ms: request.max_source_skew_ms,
            benchmark_sets,
            dated_swap,
            cross_currency_basis,
        })
    }

    /// `keys`' fixings known at `known_at`, then the fixing each of `carries` carries for
    /// a date they hold no final fixing of. Each carried one is its index's latest
    /// published by the cutoff, so none stands in for another carry's date.
    pub(crate) async fn read_with_carries(
        &self,
        keys: Vec<FixingKey>,
        carries: &[FixingCarry],
        known_at: UtcTimestamp,
    ) -> Result<Vec<SnapshotFixing>, TraitError> {
        let mut fixings = self.read_fixings(keys, known_at).await?;
        let carried: BTreeSet<FixingKey> = carries
            .iter()
            .filter_map(|carry| carry.carried_to_pin(&fixings).cloned())
            .collect();
        // The bound on the keys read leaves out the carried ones.
        if fixings.len() + carried.len() > convex_ports::snapshot::MAX_SNAPSHOT_FIXINGS {
            return Err(TraitError::CapacityExceeded);
        }
        if !carried.is_empty() {
            let carried = self
                .read_fixings(carried.into_iter().collect(), known_at)
                .await?;
            fixings.extend(carried);
        }
        Ok(fixings)
    }

    /// `keys`' fixings known at `known_at`, read together.
    async fn read_fixings(
        &self,
        keys: Vec<FixingKey>,
        known_at: UtcTimestamp,
    ) -> Result<Vec<SnapshotFixing>, TraitError> {
        let read = self.fixings.get_many_at(&keys, known_at).await?;
        if read.len() != keys.len() {
            return Err(TraitError::Conflict(
                "the fixing store answered another number of keys",
            ));
        }
        Ok(keys
            .into_iter()
            .zip(read)
            .map(|(key, fixing)| SnapshotFixing { key, fixing })
            .collect())
    }
}

/// A configured swap as `read`, or none when its records are not in force or give no swap a
/// valuation prices: then only what it prices fails.
fn priceable_swap<T>(
    read: Result<T, convex_ports::reference_repository::ReferenceError>,
) -> Result<Option<Arc<T>>, TraitError> {
    match read {
        Ok(swap) => Ok(Some(Arc::new(swap))),
        Err(convex_ports::reference_repository::ReferenceError::InvalidInput(_)) => Ok(None),
        Err(error) => Err(reference_error(error)),
    }
}

/// A selection's resolved references, the benchmark sets their rules name and the
/// configuration's swaps: what a Live activation pins.
#[derive(Clone)]
pub(crate) struct ResolvedReferences {
    references: SnapshotReferences,
    benchmark_sets: Arc<[convex_ports::level_pricing::ResolvedBenchmarkSet]>,
    dated_swap: Option<Arc<convex_ports::level_pricing::ResolvedDatedSwap>>,
    cross_currency_basis: Option<Arc<convex_ports::level_pricing::ResolvedCrossCurrencyBasis>>,
}

/// Quote state ingested once per event in delivery order. Replay rebuilds it from a
/// trace for each snapshot; Live keeps one instance for the life of the process.
pub(crate) struct IngestedQuotes {
    assembler: MarketDataAssembler,
    /// How long the assembler keeps an observation fresh. A key's state changes without
    /// an event of its own only as its observations age past it, or by a capacity overflow.
    stale_after_ms: i64,
    delivered: HashMap<QuoteKey, QuoteEvent>,
    /// The snapshot entry each selected key last resolved to, shared by every snapshot
    /// until it changes. At most one per requirement of the last request.
    entries: HashMap<QuoteKey, SharedQuote>,
    /// The keys an event changed since the last Live list, while there is one. Live admits
    /// only selected keys, so at most one per requirement.
    changed: HashSet<QuoteKey>,
    /// The last list a Live selection resolved, so the next looks only at what may have
    /// changed. None before the first, and after a capacity overflow.
    last: Option<LiveList>,
    /// The overrides standing in for their keys' quotes, and the first one's expiry.
    overrides: HashMap<QuoteKey, LevelOverride>,
    next_override_expiry: Option<UtcTimestamp>,
}

/// One Live selection's last entries, in snapshot order, and when each may next change
/// without an event of its own.
struct LiveList {
    epoch: u64,
    capture_ms: i64,
    /// By instrument, then source, as `MarketSnapshot::new` orders them, so the snapshot
    /// keeps each entry at its position and `MarketSnapshot::next` finds the rebuilt ones
    /// by position.
    quotes: Vec<SharedQuote>,
    /// Each position's index in the request's requirements.
    requirements: Vec<usize>,
    positions: HashMap<QuoteKey, usize>,
    /// Each position's next turn, if it has one ([`turn`]), and the same pairs ordered by
    /// time: at most one each per requirement.
    turns: Vec<Option<i64>>,
    due: BTreeSet<(i64, usize)>,
}

impl LiveList {
    /// The list of `quotes`, given in requirement order and resolved at `capture_ms`, or
    /// None when two requirements share a key; such a selection walks every requirement at
    /// every call.
    fn new(
        epoch: u64,
        capture_ms: i64,
        quotes: &[SharedQuote],
        stale_after_ms: i64,
    ) -> Option<Self> {
        let mut requirements: Vec<usize> = (0..quotes.len()).collect();
        requirements.sort_by(|&a, &b| {
            let (a, b) = (&quotes[a].requirement.key, &quotes[b].requirement.key);
            (a.instrument_id.as_str(), &a.source).cmp(&(b.instrument_id.as_str(), &b.source))
        });
        let mut list = Self {
            epoch,
            capture_ms,
            quotes: requirements.iter().map(|&i| quotes[i].clone()).collect(),
            requirements,
            positions: HashMap::with_capacity(quotes.len()),
            turns: vec![None; quotes.len()],
            due: BTreeSet::new(),
        };
        for position in 0..list.quotes.len() {
            let quote = list.quotes[position].clone();
            if list
                .positions
                .insert(quote.requirement.key.clone(), position)
                .is_some()
            {
                return None;
            }
            list.set(position, quote, capture_ms, stale_after_ms);
        }
        Some(list)
    }
    /// Put `quote`, resolved at `capture_ms`, at `position`, and queue its next turn.
    fn set(&mut self, position: usize, quote: SharedQuote, capture_ms: i64, stale_after_ms: i64) {
        if let Some(at) = self.turns[position].take() {
            self.due.remove(&(at, position));
        }
        if let Some(at) = turn(&quote, capture_ms, stale_after_ms) {
            self.turns[position] = Some(at);
            self.due.insert((at, position));
        }
        self.quotes[position] = quote;
    }
}

/// The first capture time after `capture_ms` at which the state of `quote`'s key may
/// differ from its image's without an event, by `effective_state`: when a field received
/// after the capture is no longer ahead of it, or when a field's observation first ages
/// past `stale_after_ms`. None without an image, and once a field has aged, since the
/// state then stays stale until an event. A turn may come early; it must never come late.
fn turn(quote: &SnapshotQuote, capture_ms: i64, stale_after_ms: i64) -> Option<i64> {
    let image = quote.image.as_ref()?;
    let mut turn: Option<i64> = None;
    for field in image.fields.values() {
        let aged = field
            .source_time_ms
            .min(field.receive_time_ms)
            .saturating_add(stale_after_ms)
            .saturating_add(1);
        if aged <= capture_ms {
            return None;
        }
        let next = if field.receive_time_ms > capture_ms {
            field.receive_time_ms.min(aged)
        } else {
            aged
        };
        turn = Some(turn.map_or(next, |at| at.min(next)));
    }
    turn
}

impl IngestedQuotes {
    /// Quote state for the keys of snapshots within `bounds`.
    pub(crate) fn new(bounds: SnapshotBounds) -> Result<Self, TraitError> {
        Self::with_policy(IngestionPolicy {
            max_keys: bounds.instruments(),
            stale_after_ms: 86_400_000,
            future_tolerance_ms: 0,
        })
    }
    fn with_policy(policy: IngestionPolicy) -> Result<Self, TraitError> {
        Ok(Self {
            assembler: MarketDataAssembler::new(policy)?,
            stale_after_ms: policy.stale_after_ms,
            delivered: HashMap::new(),
            entries: HashMap::new(),
            changed: HashSet::new(),
            last: None,
            overrides: HashMap::new(),
            next_override_expiry: None,
        })
    }
    /// Put each level in place of its key's quote, or let the quote apply again.
    pub(crate) fn set_overrides(
        &mut self,
        levels: impl IntoIterator<Item = (QuoteKey, Option<LevelOverride>)>,
    ) {
        for (key, level) in levels {
            let replaced = self.overrides.remove(&key).is_some();
            if level.is_none() && !replaced {
                continue;
            }
            if let Some(level) = level {
                self.overrides.insert(key.clone(), level);
            }
            self.entries.remove(&key);
            if self.last.is_some() {
                self.changed.insert(key);
            }
        }
        self.next_override_expiry = self
            .overrides
            .values()
            .map(|level| level.applied.expires_at)
            .min();
    }
    /// Let the quotes of overrides expired by `capture_ms` apply again.
    fn expire_overrides(&mut self, capture_ms: i64) {
        let expired = |at: UtcTimestamp| at.datetime().timestamp_millis() <= capture_ms;
        if !self.next_override_expiry.is_some_and(expired) {
            return;
        }
        let ended: Vec<_> = self
            .overrides
            .iter()
            .filter(|(_, level)| expired(level.applied.expires_at))
            .map(|(key, _)| (key.clone(), None))
            .collect();
        self.set_overrides(ended);
    }
    /// Apply one event at the capture time it was accepted under. A duplicate or
    /// out-of-order event changes neither its key's state nor its delivery, so its entry
    /// stands. Any other rebuilds its key's entry at the next snapshot; a full key set's
    /// transport gap blocks every key, so then every entry is.
    pub(crate) fn ingest(&mut self, event: QuoteEvent, capture_ms: i64) {
        let outcome = self.assembler.ingest(event.clone(), capture_ms);
        match outcome.outcome {
            IngestionOutcome::Duplicate | IngestionOutcome::OutOfOrder => return,
            IngestionOutcome::CapacityExceeded => {
                self.entries.clear();
                self.changed.clear();
                self.last = None;
            }
            _ => {
                self.entries.remove(&event.key);
                if self.last.is_some() {
                    self.changed.insert(event.key.clone());
                }
            }
        }
        self.delivered.insert(event.key.clone(), event);
    }
    /// Latest delivery and retained image for each requirement, aged at `capture_ms`. A
    /// key's entry is shared with the last snapshot unless the key ingested an event since,
    /// its requirement changed or its state at `capture_ms` differs (a day's staleness or
    /// a clock regression); only then is it built again, unchecked and unhashed. An entry
    /// holds its fields in the snapshot's order, so normalizing a snapshot copies none.
    fn quotes(&mut self, requirements: &[QuoteRequirement], capture_ms: i64) -> Vec<SharedQuote> {
        let quotes: Vec<_> = requirements
            .iter()
            .map(|requirement| self.resolve(requirement, capture_ms))
            .collect();
        // Keys the selection no longer holds are dropped, so at most one entry is kept for
        // each requirement.
        if self.entries.len() > requirements.len() {
            self.entries
                .retain(|key, _| requirements.iter().any(|r| &r.key == key));
        }
        quotes
    }
    /// What [`IngestedQuotes::quotes`] returns, in snapshot order, for a Live selection
    /// whose requirements do not change while `epoch` does not. Only the entries
    /// of keys that ingested an event since the last call, and of keys whose state may
    /// have turned with time, are looked at again; `quotes` would keep every other entry,
    /// so it is kept without a look. A new epoch, a capture earlier than the last or a
    /// capacity overflow walks every requirement, as `quotes` does. A selection with two
    /// requirements of one key keeps no list, so its entries come in requirement order.
    pub(crate) fn live_quotes(
        &mut self,
        requirements: &[QuoteRequirement],
        epoch: u64,
        capture_ms: i64,
    ) -> Vec<SharedQuote> {
        self.expire_overrides(capture_ms);
        let current = self.last.take().filter(|last| {
            last.epoch == epoch
                && capture_ms >= last.capture_ms
                && last.quotes.len() == requirements.len()
        });
        let Some(mut last) = current else {
            let quotes = self.quotes(requirements, capture_ms);
            self.changed.clear();
            self.last = LiveList::new(epoch, capture_ms, &quotes, self.stale_after_ms);
            return match &self.last {
                Some(last) => last.quotes.clone(),
                None => quotes,
            };
        };
        let mut looked: Vec<usize> = self
            .changed
            .drain()
            .filter_map(|key| last.positions.get(&key).copied())
            .collect();
        while let Some(&(at, position)) = last.due.first() {
            if at > capture_ms {
                break;
            }
            last.due.pop_first();
            last.turns[position] = None;
            looked.push(position);
        }
        looked.sort_unstable();
        looked.dedup();
        for position in looked {
            let requirement = &requirements[last.requirements[position]];
            let quote = self.resolve(requirement, capture_ms);
            last.set(position, quote, capture_ms, self.stale_after_ms);
        }
        last.capture_ms = capture_ms;
        let quotes = last.quotes.clone();
        self.last = Some(last);
        quotes
    }
    /// One requirement's entry at `capture_ms`: the kept one while it holds, else one built
    /// from the state, then kept.
    fn resolve(&mut self, requirement: &QuoteRequirement, capture_ms: i64) -> SharedQuote {
        let key = &requirement.key;
        let current = self.entries.get(key).filter(|entry| {
            // An entry from an override stands until the override changes.
            same_requirement(&entry.requirement, requirement)
                && (entry.market_override.is_some()
                    || entry.image.as_ref().is_none_or(|image| {
                        self.assembler.state(key, capture_ms) == Some(image.state)
                    }))
        });
        if let Some(entry) = current {
            return entry.clone();
        }
        let mut requirement = requirement.clone();
        requirement.fields.sort();
        // An override sets one field, so it stands in only for a quote of that field alone:
        // one quote's fields never come from two sources.
        let level = self
            .overrides
            .get(key)
            .filter(|level| requirement.fields == [level.field]);
        let entry = SharedQuote::new(match level {
            Some(level) => SnapshotQuote {
                delivery_watermark: Some(level.image.watermark.clone()),
                image: Some(level.image.clone()),
                market_override: Some(level.applied.clone()),
                requirement,
            },
            None => SnapshotQuote {
                delivery_watermark: self.delivered.get(key).cloned(),
                image: self.assembler.snapshot(key, capture_ms),
                market_override: None,
                requirement,
            },
        });
        self.entries.insert(key.clone(), entry.clone());
        entry
    }
}

/// Whether an entry's requirement, its fields sorted, is `requirement` with its fields in
/// any order. A configuration may list fields in any order; the snapshot sorts them.
fn same_requirement(entry: &QuoteRequirement, requirement: &QuoteRequirement) -> bool {
    entry.key == requirement.key
        && entry.max_age_ms == requirement.max_age_ms
        && if requirement.fields.is_sorted() {
            entry.fields == requirement.fields
        } else {
            same_fields(&entry.fields, &requirement.fields)
        }
}

/// Whether `fields` holds each field of `sorted` as often as `sorted` does, and nothing
/// else, without allocating. Lists longer than a quote's field limit, which the snapshot
/// refuses, are never the same, so the count stays bounded.
fn same_fields(sorted: &[QuoteField], fields: &[QuoteField]) -> bool {
    let count =
        |list: &[QuoteField], field: &QuoteField| list.iter().filter(|f| *f == field).count();
    sorted.len() == fields.len()
        && sorted.len() <= convex_ports::quote_event::MAX_QUOTE_FIELDS
        && sorted
            .iter()
            .all(|field| count(sorted, field) == count(fields, field))
}

/// The pricing configuration and pinned references of one selection, resolved once at
/// the cutoff of its first snapshot. Every record but a calendar is an exact pinned
/// version, so none changes while the selection holds; a calendar is read in force at the
/// cutoff, so a commit of one these inputs read, or a later version taking effect, makes
/// them pinned again. Each snapshot still checks them at its own cutoff
/// (`MarketSnapshot::new`). Every snapshot shares the one references section, so
/// its checks that read no cutoff and its digest are done once.
pub(crate) struct PinnedInputs {
    activation: Option<Version>,
    configuration_pin: ConfigurationPin,
    instruments: Vec<InstrumentPin>,
    configuration: convex_ports::storage::BondPricingConfig,
    references: ResolvedReferences,
    /// The calendars `references` read.
    calendars: BTreeSet<ReferenceDataId>,
    /// The first instant after the pin's cutoff that a later version of one of `calendars`,
    /// known at the pin, takes effect: these inputs serve no tick from then.
    next_calendar_revision: Option<UtcTimestamp>,
    /// The floating rate notes of `references`, by the date and settlement of the last
    /// snapshot these inputs resolved: each tick on that date reads the same ones.
    notes: FixingReaders,
    /// The Live selection epoch these inputs last served.
    epoch: Option<u64>,
    /// The last Live snapshot these inputs resolved; the next is derived from it.
    /// Any earlier snapshot serves, since `MarketSnapshot::next` compares
    /// what it shares with it.
    last: Option<Arc<MarketSnapshot>>,
}
impl PinnedInputs {
    /// Whether these inputs were resolved for `request`'s activation, configuration and
    /// instrument pins.
    pub(crate) fn serves(&self, request: &SnapshotAssembly) -> bool {
        self.activation == activation_revision(request)
            && self.configuration_pin == request.configuration
            && self.instruments == request.instruments
    }
    /// [`PinnedInputs::serves`] for a Live request of selection `epoch`. A request of the
    /// epoch these inputs last served has the same activation, configuration and pins, so
    /// it is not compared again.
    pub(crate) fn serves_epoch(&mut self, request: &SnapshotAssembly, epoch: u64) -> bool {
        if self.epoch == Some(epoch) {
            return true;
        }
        let serves = self.serves(request);
        if serves {
            self.epoch = Some(epoch);
        }
        serves
    }
    /// Whether a later version of a calendar these inputs read has taken effect by `as_of`.
    pub(crate) fn is_calendar_revised_by(&self, as_of: UtcTimestamp) -> bool {
        self.next_calendar_revision
            .is_some_and(|from| from <= as_of)
    }
    /// The first instant a later version of a calendar these inputs read takes effect.
    pub(crate) fn next_calendar_revision(&self) -> Option<UtcTimestamp> {
        self.next_calendar_revision
    }
    /// Whether these inputs read `calendar_id`.
    pub(crate) fn reads_calendar(&self, calendar_id: &ReferenceDataId) -> bool {
        self.calendars.contains(calendar_id)
    }
    /// Every calendar these inputs read.
    pub(crate) fn calendar_ids(&self) -> impl Iterator<Item = &ReferenceDataId> {
        self.calendars.iter()
    }
}

/// The calendars `resolved` read, each at its version: each bond's, each floating note's
/// index calendar, and those of the configuration's dated swap and cross-currency basis.
fn calendar_versions(resolved: &ResolvedReferences) -> BTreeMap<ReferenceDataId, Version> {
    resolved
        .references
        .iter()
        .flat_map(ResolvedBondReference::calendar_records)
        .chain(resolved.dated_swap.iter().flat_map(|swap| &swap.calendars))
        .chain(
            resolved
                .cross_currency_basis
                .iter()
                .flat_map(|basis| &basis.calendars),
        )
        .filter_map(|record| match &record.definition {
            MasterDefinition::Calendar(calendar) => {
                Some((calendar.calendar_id.clone(), record.version))
            }
            _ => None,
        })
        .collect()
}

fn activation_revision(request: &SnapshotAssembly) -> Option<Version> {
    request
        .configuration_capture
        .as_ref()
        .map(|capture| capture.activation.revision)
}

fn capture_ms(request: &SnapshotAssembly) -> i64 {
    request
        .as_of
        .max(request.known_at)
        .datetime()
        .timestamp_millis()
}

fn reference_error(error: convex_ports::reference_repository::ReferenceError) -> TraitError {
    use convex_ports::reference_repository::ReferenceError as E;
    match error {
        E::Unavailable => {
            TraitError::SourceNotAvailable("snapshot reference read unavailable".into())
        }
        E::CapacityExceeded => TraitError::CapacityExceeded,
        E::UnknownOutcome => TraitError::UnknownOutcome,
        E::Unsupported(reason) => TraitError::Unsupported(reason),
        _ => TraitError::InvalidInput("invalid/missing exact snapshot reference"),
    }
}

fn validate_request(
    request: &SnapshotAssembly,
    events: &[QuoteEvent],
    bounds: SnapshotBounds,
) -> Result<(), TraitError> {
    validate_frame(request, events, bounds)?;
    validate_curves(request)?;
    validate_instruments(request)?;
    let mut prior_receive = None;
    for event in events {
        event.validate()?;
        if prior_receive.is_some_and(|time| time > event.receive_time_ms) {
            return Err(TraitError::InvalidInput(
                "replay must retain recorded delivery order",
            ));
        }
        prior_receive = Some(event.receive_time_ms);
    }
    Ok(())
}

/// Whether `request`'s curves fit the snapshot made of it: the curves it holds, their
/// points and inputs, and the curves it requires, counting each curve record and capture
/// pin it adds. The counts come first, so the list it adds to is bounded.
pub(crate) fn is_within_curve_bounds(request: &SnapshotAssembly) -> bool {
    convex_ports::snapshot::is_within_curve_bounds(
        request.required_curves.len(),
        &request.curves,
        &request.curve_recipes,
        &request.calibrations,
    ) && crate::curve_resolution::snapshot_required_curves(request).len() <= MAX_SNAPSHOT_CURVES
}

/// Whether `request` with `events` is within `bounds` and names its settlement.
fn validate_frame(
    request: &SnapshotAssembly,
    events: &[QuoteEvent],
    bounds: SnapshotBounds,
) -> Result<(), TraitError> {
    if request.instruments.is_empty()
        || request.instruments.len() > bounds.instruments()
        || request.quotes.len() > bounds.instruments()
        || request.fixings.len() > MAX_SNAPSHOT_FIXINGS
        || !is_within_curve_bounds(request)
        || events.len() > 100_000
    {
        return Err(TraitError::CapacityExceeded);
    }
    settlement_date(request)?;
    Ok(())
}

/// Whether `request` names each instrument once.
fn validate_instruments(request: &SnapshotAssembly) -> Result<(), TraitError> {
    let mut ids = BTreeSet::new();
    for pin in &request.instruments {
        if !ids.insert(&pin.instrument_id) {
            return Err(TraitError::InvalidInput("duplicate requested reference"));
        }
    }
    Ok(())
}

/// Whether `request`'s curves build at its cutoffs.
fn validate_curves(request: &SnapshotAssembly) -> Result<(), TraitError> {
    crate::calibration_replay::rebuild_captured_curves(
        &request.curve_recipes,
        &request.calibrations,
        request.as_of,
        request.known_at,
    )
    .map_err(TraitError::from)?;
    for record in &request.curves {
        BuiltCurve::from_snapshot(record)?;
    }
    Ok(())
}

/// Checked application result. Its numeric envelope is the canonical `ResultEnvelope`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "ValuationResultWire", into = "ValuationResultWire")]
pub struct SnapshotValuationResult(ValuationResultWire);
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ValuationResultWire {
    cache_key: String,
    context: ValuationContext,
    envelope: ResultEnvelope,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    quote_input: Option<QuoteInput>,
}
impl SnapshotValuationResult {
    /// Validate exact context/provenance and complete requested coverage, including explicit
    /// failures. `quote_input` is the field of the bond's quote the result was valued from.
    pub fn new(
        context: ValuationContext,
        envelope: ResultEnvelope,
        quote_input: Option<QuoteInput>,
    ) -> Result<Self, TraitError> {
        let result = Self(ValuationResultWire {
            cache_key: context.cache_key().to_owned(),
            context,
            envelope,
            quote_input,
        });
        result.validate()?;
        Ok(result)
    }
    /// The quote field the result was valued from; none when it read no quote.
    pub fn quote_input(&self) -> Option<&QuoteInput> {
        self.0.quote_input.as_ref()
    }
    /// Full consumed context, including captured generation.
    pub fn context(&self) -> &ValuationContext {
        &self.0.context
    }
    /// Complete/partial/failed numeric results with original supplied calculation time.
    pub fn envelope(&self) -> &ResultEnvelope {
        &self.0.envelope
    }
    /// Complete-context digest, never a node ID or formatted input length.
    pub fn cache_key(&self) -> &str {
        &self.0.cache_key
    }
    /// Reject incompatible lineage, unrequested results and silent missing measures.
    pub fn validate(&self) -> Result<(), TraitError> {
        let spec = self.0.context.spec();
        let provenance = self.0.envelope.provenance();
        if self.0.cache_key != self.0.context.cache_key()
            || provenance.subject != spec.subject
            || provenance.snapshot_id != spec.snapshot_id
            || provenance.configuration_version != spec.configuration.version
            || provenance.valuation_time != spec.valuation_time
            || provenance.known_at != spec.known_at
            || provenance.model_version != spec.model_id
            || provenance.build_id != spec.build_id
        {
            return Err(TraitError::Conflict(
                "result lineage differs from valuation context",
            ));
        }
        let mut coverage: BTreeSet<&str> = self
            .0
            .envelope
            .results()
            .keys()
            .map(|id| id.as_str())
            .collect();
        for error in self.0.envelope.errors() {
            let field = error.field().ok_or(TraitError::InvalidInput(
                "result error must identify requested measure",
            ))?;
            if !coverage.insert(field) {
                return Err(TraitError::InvalidInput(
                    "duplicate success/failure measure",
                ));
            }
        }
        if coverage != spec.measures.iter().map(|id| id.as_str()).collect() {
            return Err(TraitError::InvalidInput(
                "result does not account for requested measures",
            ));
        }
        Ok(())
    }
}
impl TryFrom<ValuationResultWire> for SnapshotValuationResult {
    type Error = TraitError;
    fn try_from(value: ValuationResultWire) -> Result<Self, Self::Error> {
        let result = Self(value);
        result.validate()?;
        Ok(result)
    }
}
impl From<SnapshotValuationResult> for ValuationResultWire {
    fn from(value: SnapshotValuationResult) -> Self {
        value.0
    }
}

/// Snapshot valuation use case: existing router mathematics over resolved immutable values.
/// The owned runtime commits these results through captured snapshot/context graph tickets. This use case owns no scheduling loop.
pub struct SnapshotValuator {
    build_id: ModelId,
    cache: ValuationCache,
    /// Benchmark yields shared by the bonds quoted to them.
    benchmark_yield_cache: crate::level_pricing::BenchmarkYieldCache,
    /// Perpetuals' valuations, so a benchmark tick revalues only their G-spreads.
    perpetual_valuations: crate::perpetual_valuation::PerpetualValuationCache,
    /// Each calendar version the valued bonds read, resolved once and shared by them.
    calendars: ResolvedCalendars,
    /// The configuration's swaps the plain bullets are valued against, with what each has
    /// priced.
    swaps: ConfiguredSwaps,
}
/// A snapshot's curves as its valuations read them.
#[derive(Clone, Copy)]
struct ValuedCurves<'a> {
    built: &'a convex_curves::contracts::CurveBuildOutput,
    /// What its cross-currency basis swap's curves are built from.
    basis_inputs: &'a BasisCurveInputs,
}
impl SnapshotValuator {
    /// Composition root supplies actual build identity and an explicit bounded cache.
    pub fn new(build_id: ModelId, cache_capacity: usize) -> Result<Self, TraitError> {
        Ok(Self {
            build_id,
            cache: ValuationCache::new(cache_capacity)?,
            benchmark_yield_cache: Default::default(),
            perpetual_valuations: Default::default(),
            calendars: Default::default(),
            swaps: Default::default(),
        })
    }
    /// The calendar versions the valued bonds read, each resolved once.
    pub(crate) fn calendars(&self) -> &ResolvedCalendars {
        &self.calendars
    }
    /// Explicit administrative cache release; published snapshots/results remain unchanged.
    pub fn clear_cache(&self) {
        self.cache.clear();
    }
    /// Number of retained complete contexts, for capacity diagnostics.
    pub fn cache_len(&self) -> usize {
        self.cache.len()
    }
    /// Price the declared R0 mid measures. No reference/data/configuration/clock access occurs here.
    /// Cache hits preserve the original result; request correlation is supplied on the returned envelope.
    /// The cache is looked up before any build. A context names its snapshot by content digest,
    /// and every retained result was valued from that verified content, so a hit needs neither
    /// verification nor curves. A miss verifies the snapshot and builds its curves.
    pub fn value(
        &self,
        snapshot: &MarketSnapshot,
        context: &ValuationContext,
        request_id: RequestId,
        calculated_at: UtcTimestamp,
    ) -> Result<SnapshotValuationResult, TraitError> {
        self.value_composed(snapshot, context, request_id, calculated_at, true)
    }
    /// [`Self::value`] in a composition that is `demo` or not: outside one, nothing is read
    /// from a followed curve of demonstration data ([`followed_quality`]). The caller has
    /// judged the other inputs.
    pub(crate) fn value_composed(
        &self,
        snapshot: &MarketSnapshot,
        context: &ValuationContext,
        request_id: RequestId,
        calculated_at: UtcTimestamp,
        demo: bool,
    ) -> Result<SnapshotValuationResult, TraitError> {
        self.admit(snapshot, context, calculated_at)?;
        if let Some(cached) = self.cache.get(context)? {
            return rebound(context, &cached, request_id);
        }
        let started = std::time::Instant::now();
        let recipe_curves = crate::curve_replay::replay_snapshot_curves(snapshot);
        crate::telemetry::observe_curve_build(crate::telemetry::CurvePath::Valuation, started);
        let recipe_curves = recipe_curves.map_err(TraitError::from)?;
        let observed = valued_fixings(snapshot, context.spec(), self);
        let quality = valuation_quality(snapshot, context.spec(), observed.as_ref())?.quality;
        self.price(
            snapshot,
            ValuedCurves {
                built: &recipe_curves,
                basis_inputs: &BasisCurveInputs::default(),
            },
            context,
            request_id,
            calculated_at,
            quality,
            demo,
        )
    }
    /// [`Self::value`] over a snapshot verified and built once for its whole activation, so
    /// valuing each instrument neither re-hashes the snapshot nor rebuilds its curves. As
    /// there, demonstration data is read, and marks what is read from it `Demo`.
    pub fn value_built(
        &self,
        built: &crate::curve_replay::BuiltSnapshot,
        context: &ValuationContext,
        request_id: RequestId,
        calculated_at: UtcTimestamp,
    ) -> Result<SnapshotValuationResult, TraitError> {
        let observed = valued_fixings(built.snapshot(), context.spec(), self);
        let quality =
            valuation_quality(built.snapshot(), context.spec(), observed.as_ref())?.quality;
        self.value_built_judged(built, context, request_id, calculated_at, quality, true)
    }
    /// [`Self::value_built`] for a caller that already derived the instrument's quality,
    /// so one valuation derives it once, in a composition that is `demo` or not, as
    /// [`Self::value_composed`] is.
    pub(crate) fn value_built_judged(
        &self,
        built: &crate::curve_replay::BuiltSnapshot,
        context: &ValuationContext,
        request_id: RequestId,
        calculated_at: UtcTimestamp,
        quality: DataQuality,
        demo: bool,
    ) -> Result<SnapshotValuationResult, TraitError> {
        self.admit(built.snapshot(), context, calculated_at)?;
        if let Some(cached) = self.cache.get(context)? {
            return rebound(context, &cached, request_id);
        }
        self.price(
            built.snapshot(),
            ValuedCurves {
                built: built.curves(),
                basis_inputs: built.basis_inputs(),
            },
            context,
            request_id,
            calculated_at,
            quality,
            demo,
        )
    }
    /// The configuration's dated swap from `settlement` to `bond`'s maturity, priced on
    /// `curves` and `snapshot`'s fixings, or why it is not; none when the configuration
    /// names none. `discount` and `swap_curve` are the configuration's two curves.
    fn dated_swap_on(
        &self,
        snapshot: &MarketSnapshot,
        curves: &convex_curves::contracts::CurveBuildOutput,
        bond: &convex_ports::reference_data::BondReferenceData,
        settlement: convex_core::Date,
        discount: Option<&BuiltCurve>,
        swap_curve: Option<&BuiltCurve>,
    ) -> Option<DatedSwapInput> {
        let maturity = bond.maturity_date?;
        let content = snapshot.content();
        content.configuration.dated_swap.as_ref()?;
        let priced = self
            .swaps
            .dated_swaps
            .of(
                &content.configuration,
                content.dated_swap.as_ref(),
                &self.calendars,
            )
            .and_then(|swap| {
                let (Some(discount), Some(projection)) = (discount, swap_curve) else {
                    return Err(failure(
                        ErrorCode::MissingMarketData,
                        "a dated swap needs the configuration's discount and swap curves",
                    ));
                };
                swap.par_rate(
                    settlement,
                    maturity,
                    crate::dated_swap::DatedSwapMarket {
                        curves: &curves.curves,
                        discount_inputs: &discount.inputs_hash,
                        projection_inputs: &projection.inputs_hash,
                        fixings: &content.fixings,
                        valuation_date: as_of_date(content.as_of),
                        known_at: content.known_at,
                    },
                )
            });
        Some(DatedSwapInput::of(priced))
    }
    /// The configuration's cross-currency basis swap from `settlement` to `bond`'s maturity,
    /// priced on `curves` and `snapshot`'s fixings, or why it is not: `followed` when that is
    /// a curve it follows ([`followed_quality`]). None when the configuration names none.
    fn cross_currency_basis_on(
        &self,
        snapshot: &MarketSnapshot,
        curves: ValuedCurves<'_>,
        bond: &convex_ports::reference_data::BondReferenceData,
        settlement: convex_core::Date,
        followed: Result<DataQuality, Failure>,
    ) -> Option<CrossCurrencyBasisInput> {
        let maturity = bond.maturity_date?;
        let content = snapshot.content();
        content.configuration.cross_currency_basis.as_ref()?;
        let priced = followed.and_then(|_| {
            let basis = self.swaps.cross_currency_bases.of(
                &content.configuration,
                content.cross_currency_basis.as_ref(),
                &self.calendars,
            )?;
            basis.par_spread(
                settlement,
                maturity,
                CrossCurrencyBasisMarket {
                    curves: &curves.built.curves,
                    inputs: curves.basis_inputs.of(content)?,
                    fixings: &content.fixings,
                    valuation_date: as_of_date(content.as_of),
                    known_at: content.known_at,
                },
            )
        });
        Some(CrossCurrencyBasisInput::of(priced))
    }
    fn admit(
        &self,
        snapshot: &MarketSnapshot,
        context: &ValuationContext,
        calculated_at: UtcTimestamp,
    ) -> Result<(), TraitError> {
        context.validate_snapshot(snapshot)?;
        let spec = context.spec();
        if calculated_at < spec.known_at || calculated_at < spec.valuation_time {
            return Err(TraitError::InvalidInput(
                "calculation precedes supplied information/valuation time",
            ));
        }
        if spec.build_id != self.build_id
            || !crate::optional_valuation::PRODUCT_MODELS.contains(&spec.model_id.as_str())
            || spec.numerical_settings.policy_id.as_str() != BOND_NUMERICAL_POLICY
            || spec.scenario != ValuationScenario::Base
        {
            return Err(TraitError::Unsupported(
                "unsupported build/model/numerical/scenario policy",
            ));
        }
        Ok(())
    }
    #[allow(clippy::too_many_arguments)]
    fn price(
        &self,
        snapshot: &MarketSnapshot,
        curves: ValuedCurves<'_>,
        context: &ValuationContext,
        request_id: RequestId,
        calculated_at: UtcTimestamp,
        quality: DataQuality,
        demo: bool,
    ) -> Result<SnapshotValuationResult, TraitError> {
        let recipe_curves = curves.built;
        let spec = context.spec();
        let ValuationSubject::InstrumentVersion { instrument_id, .. } = &spec.subject else {
            return Err(TraitError::Unsupported("trade economics unavailable"));
        };
        let reference = snapshot
            .reference(instrument_id.as_str())
            .ok_or(TraitError::InvalidInput("missing pinned reference"))?;
        let bond = reference
            .record
            .bond
            .as_ref()
            .ok_or(TraitError::InvalidInput("tombstone reference"))?;
        if spec.reporting_currency != bond.currency {
            return Err(TraitError::Unsupported(
                "snapshot FX reporting conversion is not implemented",
            ));
        }
        let configuration = &snapshot.content().configuration;
        if !configuration.applies_to.matches(bond) {
            return Err(TraitError::InvalidInput(
                "configuration does not apply to pinned instrument",
            ));
        }
        let calendar = self
            .calendars
            .of(&reference.calendar)
            .map_err(TraitError::Unsupported)?;
        let selected = snapshot.quotes_for(instrument_id.as_str());
        if selected.len() != 1 {
            return Err(TraitError::InvalidInput(
                "pricing requires one explicitly selected quote source",
            ));
        }
        // A request may quote the bond by a method of its own, which the snapshot checked
        // quotes it.
        let requirement = &selected[0].requirement;
        let method = requirement.quoted_method(reference.pricing_method());
        if crate::optional_valuation::product_model(bond, method) != spec.model_id.as_str() {
            return Err(TraitError::Unsupported(
                "context model does not value the pinned product",
            ));
        }
        if !matches!(
            configuration.pricing_spec,
            PricingSpec::Auto
                | PricingSpec::MarketQuote {
                    side: convex_ports::storage::QuoteSide::Mid
                }
        ) {
            return Err(TraitError::Unsupported(
                "snapshot pricing currently requires observed clean marks",
            ));
        }
        let model = spec.model_id.as_str();
        // A bond refused whatever its market data fails each measure, saying why; the
        // runtime reports it ahead of the inputs' quality, and a request is refused before
        // it is valued.
        let refusal = valuation_refusal(snapshot, spec);
        // A bond is read from the field its rule quotes it by, or the request's method:
        // its level, or a price. A callable and a floating rate note value their level
        // themselves, and a price too, so when their quote declares no field of their
        // method's they are read from a price: a request may send one, and a Live plan
        // compiled before the rule moved to a level still carries one
        // ([`PricingMethod::is_level_declared`]).
        let declared = &requirement.fields;
        let price = PricingMethod::Price {};
        let read_by = method
            .filter(|method| {
                !crate::optional_valuation::values_own_level(model)
                    || method.is_level_declared(declared)
            })
            .unwrap_or(&price);
        let quoted_field = read_by.quote_field();
        if refusal.is_none() && !declared.contains(&quoted_field) {
            return Err(TraitError::InvalidInput(
                "mid valuation must declare the field the bond is quoted by",
            ));
        }
        // A refused bond reads no quote; any other reads its mark from this one field.
        let quote_input = selected[0]
            .image
            .as_ref()
            .filter(|_| refusal.is_none())
            .and_then(|quote| quote.fields.get(&quoted_field))
            .map(|observation| QuoteInput {
                field: quoted_field,
                observation: observation.clone(),
                market_override: selected[0].market_override.clone(),
            });
        let mark = quote_input
            .as_ref()
            .map(|input| input.observation.value.value);
        // Which of the configuration's swaps the valuation read, whose records its lineage
        // then names.
        let mut read_swaps = SwapReads::default();
        let (results, errors) = if let Some((code, reason)) = refusal {
            let errors = spec
                .measures
                .iter()
                .map(|measure| {
                    StructuredError::new(code, Some(measure.as_str().into()), reason, false)
                        .map_err(contract_error)
                })
                .collect::<Result<Vec<_>, _>>()?;
            (BTreeMap::new(), errors)
        } else if model == crate::optional_valuation::OPTIONAL_SNAPSHOT_MODEL {
            callable_measures(
                snapshot,
                spec,
                reference,
                &calendar,
                recipe_curves,
                read_by,
                mark,
                quality,
            )?
        } else if model == crate::workout_valuation::WORKOUT_SNAPSHOT_MODEL {
            workout_measures(spec, reference, calendar, read_by, mark, quality)?
        } else if model == crate::perpetual_valuation::PERPETUAL_SNAPSHOT_MODEL {
            perpetual_measures(
                snapshot, spec, reference, calendar, read_by, mark, quality, self,
            )?
        } else if model == crate::floating_valuation::FLOATING_SNAPSHOT_MODEL {
            floating_measures(
                snapshot,
                spec,
                reference,
                &self.calendars,
                recipe_curves,
                read_by,
                mark,
                quality,
            )?
        } else {
            let curve = |id: &convex_core::ids::CurveId| {
                if let Some(key) = recipe_curves
                    .curves
                    .keys()
                    .find(|key| key.id == id.as_str())
                {
                    let selected = recipe_curves
                        .curves
                        .get(key)
                        .map_err(|_| TraitError::InvalidInput("missing exact complete curve"))?;
                    if !crate::curve_resolution::pricing_role_matches(
                        selected.recipe(),
                        id == &configuration.analytics_curves.discount_curve,
                        bond.currency,
                    ) {
                        return Err(TraitError::InvalidInput(
                            "snapshot pricing curve role/currency mismatch",
                        ));
                    }
                    let records = &snapshot.content().curve_recipes;
                    if let Some(record) =
                        records.iter().find(|r| r.curve_id.as_str() == id.as_str())
                    {
                        return BuiltCurve::from_recipe(record, records, selected.clone())
                            .map(Some);
                    }
                    let (capture, pin) = capture_of(&snapshot.content().calibrations, id.as_str())
                        .and_then(|capture| Some((capture, capture.curve_pin(id.as_str())?)))
                        .ok_or(TraitError::InvalidInput("missing calibration curve pin"))?;
                    return BuiltCurve::from_calibration(capture, pin, selected.clone()).map(Some);
                }
                snapshot
                    .content()
                    .curves
                    .iter()
                    .find(|c| c.curve_id.as_str() == id.as_str())
                    .map(BuiltCurve::from_snapshot)
                    .transpose()
            };
            // Every runtime measure reads the mid quote, so bid and ask are not priced.
            // The configured curves are still resolved and checked, but reach the router
            // only when a spread or curve-risk measure is asked for.
            let discount = curve(&configuration.analytics_curves.discount_curve)?;
            let benchmark = configuration
                .analytics_curves
                .swap_curve
                .as_ref()
                .map(curve)
                .transpose()?
                .flatten();
            let reads_curves = spec.measures.iter().any(|m| curve_measure(m.as_str()));
            // A plain bullet asked for a measure against the configuration's swaps, or quoted
            // over them, reads them to its maturity, priced on the snapshot's fixings.
            let is_swap_measured = spec.measures.iter().any(|m| is_swap_measure(m.as_str()));
            let reads = swap_reads(&spec.measures, bond, Some(read_by));
            let dated_swap = reads
                .dated_swap
                .then(|| {
                    self.dated_swap_on(
                        snapshot,
                        recipe_curves,
                        bond,
                        spec.settlement_date.date(),
                        discount.as_ref(),
                        benchmark.as_ref(),
                    )
                })
                .flatten();
            // What the curves the basis swap follows leave the measures read from it: refused,
            // or no better than those curves.
            let followed = followed_quality(snapshot, &curve_reads(snapshot, spec).followed, demo);
            let cross_currency_basis = reads
                .cross_currency_basis
                .then(|| {
                    self.cross_currency_basis_on(
                        snapshot,
                        curves,
                        bond,
                        spec.settlement_date.date(),
                        followed.clone(),
                    )
                })
                .flatten();
            read_swaps = SwapReads {
                dated_swap: dated_swap.is_some(),
                cross_currency_basis: cross_currency_basis.is_some(),
            };
            // A measure read from a swap valued on a carried fixing is no better than
            // indicative until the swap's own falls due.
            let carried = |is_carried: bool| {
                if is_carried {
                    DataQuality::Indicative
                } else {
                    DataQuality::Valid
                }
            };
            let dated_swap_quality = carried(
                dated_swap
                    .as_ref()
                    .is_some_and(DatedSwapInput::is_fixing_carried),
            );
            let basis_quality = crate::curve_instances::worse(
                followed.unwrap_or(DataQuality::Invalid),
                carried(
                    cross_currency_basis
                        .as_ref()
                        .is_some_and(CrossCurrencyBasisInput::is_fixing_carried),
                ),
            );
            // The level stage turns the quote into the clean price the router values, from
            // the rule's level or, with no rule, a price (a sinking-fund bond's per 100
            // current face), and gives the set's securities for a G-spread asked of it.
            let quoted = mark;
            let staged = quoted.map(|quoted| {
                crate::level_pricing::price_in_snapshot(
                    snapshot,
                    reference,
                    &self.calendars,
                    quoted,
                    spec.settlement_date.date(),
                    crate::level_pricing::QuotedOver {
                        curve: read_by
                            .spread_curve()
                            .and_then(|curve| curve.of(discount.as_ref(), benchmark.as_ref())),
                        dated_swap: dated_swap.as_ref(),
                        cross_currency_basis: cross_currency_basis.as_ref(),
                    },
                    &self.benchmark_yield_cache,
                )
            });
            let g_spread = spec.measures.iter().any(|m| m.as_str() == G_SPREAD_MEASURE);
            let (market_price_mid, g_spread_set, refusal) = match staged {
                None => (None, None, None),
                Some(Ok(pricing)) => (
                    Some(pricing.clean_price_mid),
                    pricing.g_spread_set.filter(|_| g_spread),
                    None,
                ),
                Some(Err(error)) => (None, None, Some(error)),
            };
            let input = PricingInput {
                bond: bond.clone(),
                calendar,
                settlement_date: spec.settlement_date.date(),
                market_price_bid: None,
                market_price_mid,
                market_price_ask: None,
                discount_curve: discount.filter(|_| reads_curves),
                benchmark_curve: benchmark.filter(|_| reads_curves),
                g_spread_set,
                volatility: None,
                bid_ask_config: None,
                dated_swap: dated_swap.filter(|_| is_swap_measured),
                cross_currency_basis: cross_currency_basis.filter(|_| is_swap_measured),
            };
            let router = PricingRouter {
                bump_bps: spec.numerical_settings.bump_bps.get(),
            };
            let (priced, pricing_failed) = if input.market_price_mid.is_none() {
                (None, false)
            } else {
                match router.price_at(&input, calculated_at.datetime().timestamp_millis()) {
                    Ok(value) => (Some(value), false),
                    Err(_) => (None, true),
                }
            };
            let mut results = BTreeMap::new();
            let mut errors = Vec::new();
            for measure in &spec.measures {
                let value = priced
                    .as_ref()
                    .map(|output| snapshot_mid_value(output, measure.as_str()))
                    .transpose()?
                    .flatten();
                match value {
                    Some(value) => {
                        // Every measure of a bond quoted over a swap is read from it, else
                        // the swap's own.
                        let read_from =
                            swap_reads(std::slice::from_ref(measure), bond, Some(read_by));
                        let mut quality = quality;
                        if read_from.dated_swap {
                            quality = crate::curve_instances::worse(quality, dated_swap_quality);
                        }
                        if read_from.cross_currency_basis {
                            quality = crate::curve_instances::worse(quality, basis_quality);
                        }
                        results.insert(
                            measure.clone(),
                            MeasureResult {
                                value,
                                quality,
                                method: spec.model_id.clone(),
                                source_observation_id: None,
                            },
                        );
                    }
                    None => {
                        // The stage's refusal names what is missing, a benchmark by tenor.
                        if let Some(refusal) = &refusal {
                            errors.push(
                                StructuredError::new(
                                    refusal.error_code(),
                                    Some(measure.as_str().into()),
                                    refusal.to_string(),
                                    false,
                                )
                                .map_err(contract_error)?,
                            );
                            continue;
                        }
                        let supported = is_runtime_measure(measure.as_str());
                        // The router names the measures it could not produce; keep its code and reason.
                        let field = if curve_risk_measure(measure.as_str()) {
                            "curve_risk_mid"
                        } else {
                            measure.as_str()
                        };
                        let routed = priced.as_ref().and_then(|output| {
                            output
                                .measure_errors
                                .iter()
                                .find(|error| error.field() == Some(field))
                        });
                        if let Some(error) = routed {
                            errors.push(
                                StructuredError::new(
                                    error.code(),
                                    Some(measure.as_str().into()),
                                    error.message(),
                                    false,
                                )
                                .map_err(contract_error)?,
                            );
                            continue;
                        }
                        errors.push(StructuredError::new(if !supported { ErrorCode::InvalidInput } else if pricing_failed { ErrorCode::SolverLimit } else if input.market_price_mid.is_none() { ErrorCode::MissingMarketData } else { ErrorCode::SolverLimit }, Some(measure.as_str().into()), if supported { "Required mark or numerical calculation is unavailable; no value substituted" } else { "Requested measure is outside this snapshot valuation slice" }, false).map_err(contract_error)?);
                    }
                }
            }
            (results, errors)
        };
        let status = if results.is_empty() {
            ResultStatus::Failed
        } else if errors.is_empty() {
            ResultStatus::Complete
        } else {
            ResultStatus::Partial
        };
        let input_versions = consumed_versions(snapshot, reference, read_swaps)?;
        let envelope = ResultEnvelope::new(
            request_id.clone(),
            status,
            quality,
            results,
            errors,
            Provenance {
                subject: spec.subject.clone(),
                snapshot_id: snapshot.id().clone(),
                configuration_version: spec.configuration.version,
                valuation_time: spec.valuation_time,
                known_at: spec.known_at,
                calculated_at,
                model_version: spec.model_id.clone(),
                build_id: spec.build_id.clone(),
                input_versions,
            },
        )
        .map_err(contract_error)?;
        let result = SnapshotValuationResult::new(context.clone(), envelope, quote_input)?;
        let retained = self.cache.insert(result)?;
        rebound(context, &retained, request_id)
    }
}

/// A retained result with this request's correlation.
fn rebound(
    context: &ValuationContext,
    retained: &SnapshotValuationResult,
    request_id: RequestId,
) -> Result<SnapshotValuationResult, TraitError> {
    let envelope = retained.envelope();
    SnapshotValuationResult::new(
        context.clone(),
        ResultEnvelope::new(
            request_id,
            envelope.status(),
            envelope.quality(),
            envelope.results().clone(),
            envelope.errors().to_vec(),
            envelope.provenance().clone(),
        )
        .map_err(contract_error)?,
        retained.quote_input().cloned(),
    )
}

type Measures = (BTreeMap<MeasureId, MeasureResult>, Vec<StructuredError>);

/// Each requested measure from `value`, under the context's model and `quality`; a
/// measure `value` cannot give is reported with its code and reason.
fn model_measures(
    spec: &ValuationContextSpec,
    quality: DataQuality,
    value: impl Fn(&str) -> Result<MeasureValue, crate::optional_valuation::Failure>,
) -> Result<Measures, TraitError> {
    let mut results = BTreeMap::new();
    let mut errors = Vec::new();
    for measure in &spec.measures {
        match value(measure.as_str()) {
            Ok(value) => {
                results.insert(
                    measure.clone(),
                    MeasureResult {
                        value,
                        quality,
                        method: spec.model_id.clone(),
                        source_observation_id: None,
                    },
                );
            }
            Err(error) => errors.push(
                StructuredError::new(
                    error.code,
                    Some(measure.as_str().into()),
                    error.message,
                    false,
                )
                .map_err(contract_error)?,
            ),
        }
    }
    Ok((results, errors))
}

/// A callable's measures on its workouts, from its `mark` quoted by `method`: a clean
/// price, or a yield to worst. A plan measure the workout model does not publish never
/// reaches this context.
fn workout_measures(
    spec: &ValuationContextSpec,
    reference: &ResolvedBondReference,
    calendar: Arc<ResolvedCalendar>,
    method: &PricingMethod,
    mark: Option<rust_decimal::Decimal>,
    quality: DataQuality,
) -> Result<Measures, TraitError> {
    use crate::optional_valuation::Failure;
    let valued = valued_on_workouts(
        spec,
        reference,
        calendar,
        method,
        mark,
        crate::workout_valuation::value_on_workouts,
    )?;
    model_measures(spec, quality, |measure| {
        let valued = valued.as_ref().map_err(Failure::clone)?;
        if let Some(value) = to_worst_measure(measure, valued.to_worst()) {
            return value;
        }
        match measure {
            "years_to_worst_mid" => Ok(MeasureValue::ModelYears(ModelYears::new(finite_to_worst(
                valued.years_to_worst,
            )?))),
            _ => Err(outside_valuation_slice()),
        }
    })
}

/// A perpetual's measures on its workouts, from its `mark` quoted by `method`: a clean
/// price, or a yield to worst, each valuation solved once through `valuator`'s cache. Its
/// G-spread, asked only when its rule names a set the snapshot holds, reads that set at
/// the worst call, each security's yield solved once through the valuator's yields.
#[allow(clippy::too_many_arguments)]
fn perpetual_measures(
    snapshot: &MarketSnapshot,
    spec: &ValuationContextSpec,
    reference: &ResolvedBondReference,
    calendar: Arc<ResolvedCalendar>,
    method: &PricingMethod,
    mark: Option<rust_decimal::Decimal>,
    quality: DataQuality,
    valuator: &SnapshotValuator,
) -> Result<Measures, TraitError> {
    use crate::optional_valuation::{failure, level_failure, Failure};
    let valued = valued_on_workouts(
        spec,
        reference,
        calendar,
        method,
        mark,
        |_, calendar, settlement, quote| {
            valuator
                .perpetual_valuations
                .value(&reference.record, calendar, settlement, quote)
        },
    )?;
    model_measures(spec, quality, |measure| {
        let valued = valued.as_ref().map_err(Failure::clone)?;
        if let Some(value) = to_worst_measure(measure, valued.to_worst()) {
            return value;
        }
        match measure {
            G_SPREAD_MEASURE => {
                let spread = crate::level_pricing::perpetual_g_spread_in_snapshot(
                    snapshot,
                    reference,
                    &valuator.calendars,
                    valued,
                    spec.settlement_date.date(),
                    &valuator.benchmark_yield_cache,
                )
                .map_err(level_failure)?;
                let spread = ExactDecimal::new(spread)
                    .to_model()
                    .map_err(|error| failure(ErrorCode::InvalidInput, error.to_string()))?;
                Ok(MeasureValue::ModelBps(ModelBasisPoints::new(spread)))
            }
            _ => Err(outside_valuation_slice()),
        }
    })
}

/// A bond on its workouts valued by `value` from its `mark` quoted by `method`, at the
/// context's settlement: a missing mark, or a level its method does not quote it by, fails
/// each measure.
fn valued_on_workouts<V>(
    spec: &ValuationContextSpec,
    reference: &ResolvedBondReference,
    calendar: Arc<ResolvedCalendar>,
    method: &PricingMethod,
    mark: Option<rust_decimal::Decimal>,
    value: impl FnOnce(
        &convex_ports::reference_data::BondReferenceData,
        Arc<ResolvedCalendar>,
        convex_core::Date,
        crate::workout_valuation::WorkoutQuote,
    ) -> Result<V, crate::optional_valuation::Failure>,
) -> Result<Result<V, crate::optional_valuation::Failure>, TraitError> {
    use crate::optional_valuation::{failure, level_failure};
    let bond = reference
        .record
        .bond
        .as_ref()
        .ok_or(TraitError::InvalidInput("tombstone reference"))?;
    Ok(mark
        .ok_or_else(|| {
            failure(
                ErrorCode::MissingMarketData,
                "Required mid mark is unavailable",
            )
        })
        .and_then(|mark| {
            let quote = crate::workout_valuation::WorkoutQuote::quoted_by(method, mark)
                .map_err(level_failure)?;
            value(bond, calendar, spec.settlement_date.date(), quote)
        }))
}

/// The measures every valuation to worst publishes: the clean and dirty prices, accrued, the
/// yield to worst and the worst path's yield risk. None for another measure.
fn to_worst_measure(
    measure: &str,
    valued: crate::workout_valuation::ValuedToWorst,
) -> Option<Result<MeasureValue, crate::optional_valuation::Failure>> {
    let value = match measure {
        "clean_price_mid" => Ok(MeasureValue::Price(PricePer100::new(ExactDecimal::new(
            valued.clean_price,
        )))),
        "dirty_price_mid" => finite_to_worst(valued.dirty_price)
            .map(|price| MeasureValue::ModelPrice(ModelPricePer100::new(price))),
        "accrued_interest" => finite_to_worst(valued.accrued)
            .map(|price| MeasureValue::ModelPrice(ModelPricePer100::new(price))),
        "ytw_mid" => finite_to_worst(valued.yield_to_worst)
            .map(|rate| MeasureValue::ModelRate(ModelDecimalRate::new(rate))),
        "modified_duration_mid" => risk_to_worst(valued, |risk| risk.modified_duration)
            .map(|years| MeasureValue::ModelYears(ModelYears::new(years))),
        "convexity_mid" => risk_to_worst(valued, |risk| risk.convexity)
            .map(|years| MeasureValue::ModelYearsSquared(ModelYearsSquared::new(years))),
        "dv01_mid" => risk_to_worst(valued, |risk| risk.dv01_per100)
            .map(|price| MeasureValue::ModelPrice(ModelPricePer100::new(price))),
        _ => return None,
    };
    Some(value)
}

/// One of the worst path's risk measures, or why there is none.
fn risk_to_worst(
    valued: crate::workout_valuation::ValuedToWorst,
    measure: impl FnOnce(convex_analytics::workflow::BondYieldRisk) -> f64,
) -> Result<FiniteF64, crate::optional_valuation::Failure> {
    let risk = valued.risk.ok_or_else(|| {
        crate::optional_valuation::failure(
            ErrorCode::InvalidInput,
            "the library refused the worst path's yield risk",
        )
    })?;
    finite_to_worst(measure(risk))
}

fn finite_to_worst(value: f64) -> Result<FiniteF64, crate::optional_valuation::Failure> {
    FiniteF64::new(value).map_err(|_| {
        crate::optional_valuation::failure(ErrorCode::InvalidInput, "nonfinite measure to worst")
    })
}

fn outside_valuation_slice() -> crate::optional_valuation::Failure {
    crate::optional_valuation::failure(
        ErrorCode::InvalidInput,
        "Requested measure is outside this snapshot valuation slice",
    )
}

/// The fixings an assembly reads, and the carries that may add to them.
struct RequiredFixings {
    /// The plan's explicit fixings plus each floating rate note's observations that are due
    /// by the cutoff, derived from its built contract.
    keys: Vec<FixingKey>,
    /// The fixing each note carries over the configuration's projection curve, read only
    /// while one of its dates has no final fixing among those read.
    carries: Vec<FixingCarry>,
}

/// The settlement `request` is valued for, which every request names.
fn settlement_date(request: &SnapshotAssembly) -> Result<convex_core::Date, TraitError> {
    request
        .settlement_date
        .map(|settlement| settlement.date())
        .ok_or(TraitError::InvalidInput(
            "a snapshot request names the settlement it is valued for",
        ))
}

/// What reads fixings among one set of references, by one valuation date, for a holder
/// settling on one date: their floating rate notes, and the configuration's swaps to the
/// plain bullets' maturities. Assembly pins their fixings by them. A Live selection's
/// ticks on one date read the same ones, so they are built once for each date.
#[derive(Default)]
pub(crate) struct FixingReaders {
    /// The valuation date and settlement the notes are of.
    built_for: Option<(convex_core::Date, convex_core::Date)>,
    /// The calendar versions the notes and the swaps read, each resolved once.
    calendars: ResolvedCalendars,
    /// The floating references' notes, in reference order, leaving out any whose terms
    /// cannot be built.
    notes: Vec<NoteFixings>,
    /// The configuration's swaps.
    swaps: ConfiguredSwaps,
    /// The swaps' observations by the valuation date to the plain bullets' maturities, each
    /// set kept once, and the swaps, valuation date and settlement they are of.
    observed: Vec<SwapFixings>,
    observed_for: Option<(BuiltSwaps, convex_core::Date, convex_core::Date)>,
}

impl FixingReaders {
    /// `references`' floating notes by `as_of` for a holder settling on `settlement`, built
    /// again only for another date or settlement. The references are always the same set.
    pub(crate) fn of(
        &mut self,
        references: &SnapshotReferences,
        as_of: convex_core::Date,
        settlement: convex_core::Date,
    ) -> &[NoteFixings] {
        if self.built_for != Some((as_of, settlement)) {
            self.notes = references
                .floating()
                .filter_map(|reference| note_at(reference, as_of, settlement, &self.calendars))
                .collect();
            self.built_for = Some((as_of, settlement));
        }
        &self.notes
    }

    /// The observations by `as_of` of `swaps` to `references`' plain bullets' maturities, for
    /// a holder settling on `settlement`, each set kept once and built again only for other
    /// swaps, another date or settlement. A maturity a swap cannot be built to adds none.
    fn observed_by(
        &mut self,
        references: &SnapshotReferences,
        swaps: BuiltSwaps,
        as_of: convex_core::Date,
        settlement: convex_core::Date,
    ) -> &[SwapFixings] {
        let is_built = self
            .observed_for
            .as_ref()
            .is_some_and(|(built, date, settles)| {
                built.is_same(&swaps) && *date == as_of && *settles == settlement
            });
        if !is_built {
            let maturities: BTreeSet<convex_core::Date> = references
                .iter()
                .filter_map(|reference| reference.record.bond.as_ref())
                .filter(|bond| convex_ports::level_pricing::is_plain_bullet(bond))
                .filter_map(|bond| bond.maturity_date)
                .collect();
            // Every swap starts at the settlement, so what each observes by the valuation
            // date is almost always the same: a tick walks each set once, not each maturity.
            self.observed.clear();
            let built = maturities
                .into_iter()
                .flat_map(|maturity| swaps.observed_by(settlement, maturity, as_of));
            for fixings in built {
                if !self
                    .observed
                    .iter()
                    .any(|kept| kept.is_observed_alike(&fixings))
                {
                    self.observed.push(fixings);
                }
            }
            self.observed_for = Some((swaps, as_of, settlement));
        }
        &self.observed
    }
}

/// The fixings `request` reads for its floating rate notes, among `readers`, those of
/// `references`, and for the configuration's swaps `swaps` to each plain bullet's maturity.
/// A note or swap the adapter cannot build adds none; its valuation reports why.
fn required_fixings(
    request: &SnapshotAssembly,
    swaps: ResolvedSwaps<'_>,
    references: &SnapshotReferences,
    readers: &mut FixingReaders,
) -> Result<RequiredFixings, TraitError> {
    let curves = StoredCurves {
        recipes: &request.curve_recipes,
        calibrations: &request.calibrations,
    };
    let projection_start = curves.projection_start(swaps.configuration);
    // The observations of the coupons owed at the request's settlement, as the valuation
    // reads them.
    let as_of = as_of_date(request.as_of);
    let settlement = settlement_date(request)?;
    let mut keys = request.fixings.iter().cloned().collect::<BTreeSet<_>>();
    let mut carries = Vec::new();
    for note in readers.of(references, as_of, settlement) {
        if let Ok(due) = note.due_fixings(request.known_at) {
            keys.extend(due);
        }
        if let Ok(Some(carry)) = note.carry(request.known_at, projection_start) {
            carries.push(carry);
        }
        if keys.len() > convex_ports::snapshot::MAX_SNAPSHOT_FIXINGS {
            return Err(TraitError::CapacityExceeded);
        }
    }
    let swaps = readers
        .swaps
        .built(swaps, SwapReads::ALL, &readers.calendars);
    // Sets that differ may still carry alike: each carry is kept once.
    for observed in readers.observed_by(references, swaps, as_of, settlement) {
        if let Ok(due) = observed.due_fixings(request.known_at) {
            keys.extend(due);
        }
        let start = curves.start_of(observed.projection_curve());
        if let Ok(Some(carry)) = observed.carry(request.known_at, start) {
            if !carries.contains(&carry) {
                carries.push(carry);
            }
        }
        if keys.len() > convex_ports::snapshot::MAX_SNAPSHOT_FIXINGS {
            return Err(TraitError::CapacityExceeded);
        }
    }
    Ok(RequiredFixings {
        keys: keys.into_iter().collect(),
        carries,
    })
}

/// The floating rate note `instrument_id`'s observations by `snapshot`'s date, for a
/// holder settling on `settlement`, on the calendars `calendars` resolves; none for a bond
/// with a fixed coupon.
pub(crate) fn note_fixings(
    snapshot: &MarketSnapshot,
    instrument_id: &str,
    settlement: convex_core::Date,
    calendars: &ResolvedCalendars,
) -> Option<NoteFixings> {
    let reference = snapshot
        .reference(instrument_id)
        .filter(|reference| reference.floating.is_some())?;
    note_at(
        reference,
        as_of_date(snapshot.content().as_of),
        settlement,
        calendars,
    )
}

/// `reference`'s note and its observations by `as_of` for a holder settling on
/// `settlement`; none for a note whose terms cannot be built, which assembly pins no
/// fixing of.
fn note_at(
    reference: &ResolvedBondReference,
    as_of: convex_core::Date,
    settlement: convex_core::Date,
    calendars: &ResolvedCalendars,
) -> Option<NoteFixings> {
    FloatingNote::new(reference, calendars)
        .and_then(|note| NoteFixings::new(note, as_of, settlement))
        .ok()
}

/// The UTC date of `as_of`.
pub(crate) fn as_of_date(as_of: UtcTimestamp) -> convex_core::Date {
    convex_core::Date::from(as_of.datetime().date_naive())
}

/// `note`'s carry on `snapshot`, over the configuration's projection curve.
fn note_carry(snapshot: &MarketSnapshot, note: &NoteFixings) -> Option<FixingCarry> {
    let content = snapshot.content();
    note.carry(
        content.known_at,
        StoredCurves::of(content).projection_start(&content.configuration),
    )
    .ok()
    .flatten()
}

/// The fixings a valuation reads on one snapshot, and when the first carry among them ends.
#[derive(Default)]
#[cfg_attr(test, derive(Clone))]
pub(crate) struct FixingReads {
    /// Its index's fixings on the dates it has observed, and the one it carries: a floating
    /// rate note's ([`NoteFixings::read_fixings`]), or those of each index of the swaps it is
    /// valued against ([`SwapFixings::read_fixings`]). A fixing it both observed and carries
    /// is named for each, so that the list differs once it carries another.
    keys: Vec<FixingKey>,
    /// Whether they are judged with its other inputs, as a note's are. A configured swap's are
    /// followed, so a change values the bond again, and not judged.
    is_judged: bool,
    /// When its carry ends ([`FixingCarry::ends_at`]): the fixing it carries moves then,
    /// with no change to the snapshot. A Live result expires then, and is valued again. The
    /// carry is the one assembly found ([`required_fixings`]), from the same inputs.
    pub(crate) carry_ends_at: Option<UtcTimestamp>,
}

impl FixingReads {
    /// Every fixing it reads, judged or followed.
    pub(crate) fn keys(&self) -> &[FixingKey] {
        &self.keys
    }

    /// The fixings judged with its other inputs: a note's, and none of a configured swap's.
    pub(crate) fn judged(&self) -> &[FixingKey] {
        if self.is_judged {
            &self.keys
        } else {
            &[]
        }
    }
}

/// What a valuation observing `observed` reads on `snapshot`, from the fixings it holds;
/// nothing for a bond that observes none.
pub(crate) fn fixing_reads(
    snapshot: &MarketSnapshot,
    observed: Option<&ObservedFixings>,
) -> FixingReads {
    let content = snapshot.content();
    let fixings = &content.fixings;
    match observed {
        None => FixingReads::default(),
        Some(ObservedFixings::Note(note)) => {
            let carry = note_carry(snapshot, note);
            FixingReads {
                keys: note.read_fixings(content.known_at, carry.as_ref(), fixings),
                is_judged: true,
                carry_ends_at: carry.and_then(|carry| carry.ends_at(fixings)),
            }
        }
        Some(ObservedFixings::Swaps(swaps)) => {
            let curves = StoredCurves::of(content);
            let mut keys = Vec::new();
            let mut carry_ends_at = None;
            for swap in swaps {
                let start = curves.start_of(swap.projection_curve());
                let carry = swap.carry(content.known_at, start).ok().flatten();
                keys.extend(swap.read_fixings(content.known_at, carry.as_ref(), fixings));
                let ends_at = carry.and_then(|carry| carry.ends_at(fixings));
                carry_ends_at = carry_ends_at.into_iter().chain(ends_at).min();
            }
            FixingReads {
                keys,
                is_judged: false,
                carry_ends_at,
            }
        }
    }
}

/// The curve recipes and the calibrations one snapshot holds, or its assembly will.
#[derive(Clone, Copy)]
struct StoredCurves<'a> {
    recipes: &'a [convex_ports::snapshot::SnapshotCurveRecipe],
    calibrations: &'a [convex_ports::snapshot::SharedCalibration],
}

impl<'a> StoredCurves<'a> {
    fn of(content: &'a SnapshotContent) -> Self {
        Self {
            recipes: &content.curve_recipes,
            calibrations: &content.calibrations,
        }
    }

    /// Where curve `curve_id` starts: the reference date of its recipe, or of the one its
    /// capture fits it to. Read alone, since assembly decodes no recipe.
    fn start_of(&self, curve_id: &str) -> Option<convex_core::Date> {
        let stored = self
            .recipes
            .iter()
            .find(|record| record.curve_id.as_str() == curve_id)
            .map(|record| &record.recipe);
        let recipe = match stored {
            Some(recipe) => recipe,
            None => captured_recipe(capture_of(self.calibrations, curve_id)?, curve_id)?,
        };
        serde::Deserialize::deserialize(recipe.get("reference_date")?).ok()
    }

    /// Where `configuration`'s floating rate note projection curve starts.
    fn projection_start(
        &self,
        configuration: &convex_ports::storage::BondPricingConfig,
    ) -> Option<convex_core::Date> {
        let curve_id = configuration
            .analytics_curves
            .frn_reference_curve
            .as_ref()?;
        self.start_of(curve_id.as_str())
    }
}

/// The recipe `capture` holds of curve `curve_id`, or, for the overnight projection derived
/// from a curve it fits, of that curve, whose dates the projection takes.
fn captured_recipe<'c>(
    capture: &'c convex_ports::calibration::SnapshotCalibration,
    curve_id: &str,
) -> Option<&'c serde_json::Value> {
    let inputs = &capture.inputs;
    let is_of_curve = |keyed: Option<&serde_json::Value>| {
        let id = keyed.and_then(|keyed| keyed.get("key")?.get("id")?.as_str());
        id == Some(curve_id)
    };
    let fitted = ["rates", "cash"]
        .into_iter()
        .filter_map(|family| inputs.get("calibration")?.get(family)?.as_array())
        .flatten()
        .filter_map(|fit| fit.get("recipe"))
        .find(|recipe| {
            is_of_curve(recipe.get("curve")) || is_of_curve(recipe.get("overnight_projection"))
        })
        .and_then(|recipe| recipe.get("curve"));
    fitted.or_else(|| {
        let supplied = inputs.get("curves")?.as_array()?;
        supplied.iter().find(|recipe| is_of_curve(Some(recipe)))
    })
}

/// Floating rate note measures from `convex::library`, at its `mark` quoted by `method`:
/// a clean price, or a discount margin.
#[allow(clippy::too_many_arguments)]
fn floating_measures(
    snapshot: &MarketSnapshot,
    spec: &ValuationContextSpec,
    reference: &ResolvedBondReference,
    calendars: &ResolvedCalendars,
    recipe_curves: &convex_curves::contracts::CurveBuildOutput,
    method: &PricingMethod,
    mark: Option<rust_decimal::Decimal>,
    quality: DataQuality,
) -> Result<Measures, TraitError> {
    use crate::floating_valuation::FloatingQuote;
    use crate::optional_valuation::{failure, level_failure, Failure};
    let configuration = &snapshot.content().configuration;
    let bond = reference
        .record
        .bond
        .as_ref()
        .ok_or(TraitError::InvalidInput("tombstone reference"))?;
    let missing = || {
        failure(
            ErrorCode::MissingMarketData,
            "Required mid mark is unavailable",
        )
    };
    let valued = mark.ok_or_else(missing).and_then(|mark| {
        let quote = FloatingQuote::quoted_by(method, mark).map_err(level_failure)?;
        let note = FloatingNote::new(reference, calendars)?;
        // The library builds curves from recipes: the discount role must be a collateral
        // recipe and `frn_reference_curve` a projection recipe of the note's own index.
        let recipe = |id: &str, discount: bool| -> Result<convex_curves::contracts::CurveKey, Failure> {
            let unsupported = || {
                failure(
                    ErrorCode::UnsupportedConvention,
                    "floating rate notes need their discount and projection curves as stored curve recipes",
                )
            };
            if !snapshot
                .content()
                .curve_recipes
                .iter()
                .any(|r| r.curve_id.as_str() == id)
            {
                return Err(unsupported());
            }
            let key = recipe_curves
                .curves
                .keys()
                .find(|key| key.id == id)
                .ok_or_else(unsupported)?;
            let built = recipe_curves
                .curves
                .get(key)
                .map_err(|_| failure(ErrorCode::InvalidInput, "missing exact complete curve"))?;
            let role = crate::curve_resolution::pricing_role_matches(
                built.recipe(),
                discount,
                bond.currency,
            ) && (discount
                || matches!(
                    &built.recipe().role,
                    convex_curves::contracts::CurveRole::Projection { index_id }
                        if index_id.as_str() == note.index_id().as_str()
                ));
            if !role {
                return Err(failure(
                    ErrorCode::InvalidInput,
                    "snapshot pricing curve role/currency/index mismatch",
                ));
            }
            Ok(key.clone())
        };
        let discount = recipe(configuration.analytics_curves.discount_curve.as_str(), true)?;
        let projection = recipe(
            configuration
                .analytics_curves
                .frn_reference_curve
                .as_ref()
                .ok_or_else(|| {
                    failure(
                        ErrorCode::UnsupportedConvention,
                        "floating rate notes need the configuration's frn_reference_curve",
                    )
                })?
                .as_str(),
            false,
        )?;
        let recipes = snapshot
            .content()
            .curve_recipes
            .iter()
            .map(|r| serde_json::from_value(r.recipe.clone()))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| failure(ErrorCode::InvalidInput, "undecodable curve recipe"))?;
        crate::floating_valuation::value_floating(
            snapshot.id(),
            &note,
            &recipes,
            &discount,
            &projection,
            spec.settlement_date.date(),
            as_of_date(snapshot.content().as_of),
            snapshot.content().known_at,
            &snapshot.content().fixings,
            quote,
            &crate::floating_valuation::requested_risks(
                spec.measures.iter().map(|measure| measure.as_str()),
            ),
        )
    });
    let finite = |value: f64| {
        FiniteF64::new(value)
            .map_err(|_| failure(ErrorCode::InvalidInput, "nonfinite floating measure"))
    };
    // A note valued on a carried fixing is no better than indicative until its own falls
    // due; the envelope keeps its inputs' quality.
    let quality = match &valued {
        Ok(valued) if valued.is_fixing_carried => {
            crate::curve_instances::worse(quality, DataQuality::Indicative)
        }
        _ => quality,
    };
    model_measures(spec, quality, |measure| {
        let valued = valued.as_ref().map_err(Failure::clone)?;
        Ok(match measure {
            "clean_price_mid" => {
                MeasureValue::Price(PricePer100::new(ExactDecimal::new(valued.clean)))
            }
            "dirty_price_mid" => {
                MeasureValue::ModelPrice(ModelPricePer100::new(finite(valued.dirty)?))
            }
            "accrued_interest" => {
                MeasureValue::ModelPrice(ModelPricePer100::new(finite(valued.accrued)?))
            }
            // Over the frozen projection, discounted on the collateral curve.
            "discount_margin_mid" => {
                MeasureValue::ModelBps(ModelBasisPoints::new(finite(valued.discount_margin_bps)?))
            }
            "cs01_mid" => MeasureValue::ModelPrice(ModelPricePer100::new(finite(
                valued.margin_cs01.clone()?,
            )?)),
            // The CS01 times 10,000 over the dirty price: years.
            "spread_duration_mid" => MeasureValue::ModelYears(ModelYears::new(finite(
                valued.margin_cs01.clone()? * 1e4 / valued.dirty,
            )?)),
            // A basis point up in the discount and projection continuous zeros together, at
            // the margin, with every rate not yet published, other than a carried one,
            // projected again: the note has no yield, so its DV01 is its curves'.
            "dv01_mid" => {
                MeasureValue::ModelPrice(ModelPricePer100::new(finite(valued.rate_dv01.clone()?)?))
            }
            // The DV01 times 10,000 over the dirty price: years.
            "effective_duration_mid" => MeasureValue::ModelYears(ModelYears::new(finite(
                valued.rate_dv01.clone()? * 1e4 / valued.dirty,
            )?)),
            _ => {
                return Err(failure(
                    ErrorCode::InvalidInput,
                    "Requested measure is outside this snapshot valuation slice",
                ))
            }
        })
    })
}

/// Callable measures on HW1F trees from `convex::library`, at its `mark` quoted by
/// `method`: a clean price, or an OAS. A plan measure the optional model does not publish
/// never reaches this context.
#[allow(clippy::too_many_arguments)]
fn callable_measures(
    snapshot: &MarketSnapshot,
    spec: &ValuationContextSpec,
    reference: &ResolvedBondReference,
    calendar: &ResolvedCalendar,
    recipe_curves: &convex_curves::contracts::CurveBuildOutput,
    method: &PricingMethod,
    mark: Option<rust_decimal::Decimal>,
    quality: DataQuality,
) -> Result<Measures, TraitError> {
    use crate::optional_valuation::{
        self as optional, failure, level_failure, CallableQuote, Failure,
    };
    let configuration = &snapshot.content().configuration;
    let bond = reference
        .record
        .bond
        .as_ref()
        .ok_or(TraitError::InvalidInput("tombstone reference"))?;
    let missing = || {
        failure(
            ErrorCode::MissingMarketData,
            "Required mid mark is unavailable",
        )
    };
    let valued = mark.ok_or_else(missing).and_then(|mark| {
        let quote = CallableQuote::quoted_by(method, mark).map_err(level_failure)?;
        // The library builds curves from recipes, so the discount curve must be a stored recipe.
        let id = configuration.analytics_curves.discount_curve.as_str();
        let unsupported = || {
            failure(
                ErrorCode::UnsupportedConvention,
                "callables need the discount curve as a stored curve recipe",
            )
        };
        if !snapshot
            .content()
            .curve_recipes
            .iter()
            .any(|r| r.curve_id.as_str() == id)
        {
            return Err(unsupported());
        }
        let key = recipe_curves
            .curves
            .keys()
            .find(|key| key.id == id)
            .ok_or_else(unsupported)?;
        let built = recipe_curves
            .curves
            .get(key)
            .map_err(|_| failure(ErrorCode::InvalidInput, "missing exact complete curve"))?;
        if !crate::curve_resolution::pricing_role_matches(built.recipe(), true, bond.currency) {
            return Err(failure(
                ErrorCode::InvalidInput,
                "snapshot pricing curve role/currency mismatch",
            ));
        }
        let recipes = snapshot
            .content()
            .curve_recipes
            .iter()
            .map(|r| serde_json::from_value(r.recipe.clone()))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| failure(ErrorCode::InvalidInput, "undecodable curve recipe"))?;
        optional::value_callable(
            bond,
            calendar,
            &recipes,
            key,
            configuration,
            spec.settlement_date.date(),
            snapshot.content().known_at,
            quote,
        )
    });
    let finite = |value: f64| {
        FiniteF64::new(value)
            .map_err(|_| failure(ErrorCode::InvalidInput, "nonfinite callable measure"))
    };
    model_measures(spec, quality, |measure| {
        let valued = valued.as_ref().map_err(Failure::clone)?;
        let risk = || valued.risk.as_ref().map_err(Failure::clone);
        Ok(match measure {
            "clean_price_mid" => {
                MeasureValue::Price(PricePer100::new(ExactDecimal::new(valued.clean)))
            }
            "dirty_price_mid" => {
                MeasureValue::ModelPrice(ModelPricePer100::new(finite(valued.dirty)?))
            }
            "accrued_interest" => {
                MeasureValue::ModelPrice(ModelPricePer100::new(finite(valued.accrued)?))
            }
            "oas_mid" => {
                let oas_bps = valued.oas_bps.as_ref().map_err(Failure::clone)?;
                MeasureValue::ModelBps(ModelBasisPoints::new(finite(*oas_bps)?))
            }
            // Parallel discount shift with the OAS frozen.
            "effective_duration_mid" => {
                MeasureValue::ModelYears(ModelYears::new(finite(risk()?.duration)?))
            }
            "effective_convexity_mid" => {
                MeasureValue::ModelYearsSquared(ModelYearsSquared::new(finite(risk()?.convexity)?))
            }
            // Loss per 100 face for +1 bp of the discount curve.
            "pv01_mid" => MeasureValue::ModelPrice(ModelPricePer100::new(finite(risk()?.pv01)?)),
            _ => {
                return Err(failure(
                    ErrorCode::InvalidInput,
                    "Requested measure is outside this snapshot valuation slice",
                ))
            }
        })
    })
}

/// Each version of a curve a result read, as its `provenance` names them.
pub fn curve_versions(
    provenance: &Provenance,
) -> impl Iterator<Item = convex_ports::book_close::CurveVersion> + '_ {
    provenance
        .input_versions
        .iter()
        .filter(|input| input.kind.as_str() == CURVE_INPUT_KIND)
        .map(|input| convex_ports::book_close::CurveVersion {
            curve_id: input.id.clone(),
            version: input.version,
        })
}

/// Each version `reference`'s valuation on `snapshot` read, with the records of the
/// configuration's swaps in `swaps`.
pub(crate) fn consumed_versions(
    snapshot: &MarketSnapshot,
    reference: &ResolvedBondReference,
    swaps: SwapReads,
) -> Result<Vec<InputVersion>, TraitError> {
    let mut versions = Vec::new();
    let mut push = |kind: &str, id: &str, version| -> Result<(), TraitError> {
        versions.push(InputVersion {
            kind: SourceId::new(kind).map_err(contract_error)?,
            id: SourceId::new(id).map_err(contract_error)?,
            version,
        });
        Ok(())
    };
    push(
        "instrument",
        reference.record.instrument_id.as_str(),
        reference.record.version,
    )?;
    for record in [
        &reference.issuer,
        &reference.calendar,
        &reference.convention,
    ] {
        let (kind, id) = match &record.definition {
            convex_ports::reference_master::MasterDefinition::Entity(entity) => {
                ("entity", entity.entity_id.as_str())
            }
            convex_ports::reference_master::MasterDefinition::Calendar(calendar) => {
                (CALENDAR_INPUT_KIND, calendar.calendar_id.as_str())
            }
            convex_ports::reference_master::MasterDefinition::Convention(convention) => {
                ("convention", convention.convention_id.as_str())
            }
            _ => return Err(TraitError::InvalidInput("wrong reference resource")),
        };
        push(kind, id, record.version)?;
    }
    if let Some(floating) = &reference.floating {
        use convex_ports::reference_master::MasterDefinition as M;
        let (M::RateIndex(index), M::Calendar(calendar)) =
            (&floating.index.definition, &floating.calendar.definition)
        else {
            return Err(TraitError::InvalidInput(
                "wrong floating reference resource",
            ));
        };
        push(
            "rate_index",
            index.rate_index_id.as_str(),
            floating.index.version,
        )?;
        push(
            CALENDAR_INPUT_KIND,
            calendar.calendar_id.as_str(),
            floating.calendar.version,
        )?;
    }
    // Each configured swap read its convention, its indices and the calendars they name.
    let content = snapshot.content();
    let dated_swap = content.dated_swap.iter().filter(|_| swaps.dated_swap);
    let basis = content
        .cross_currency_basis
        .iter()
        .filter(|_| swaps.cross_currency_basis);
    let records = dated_swap
        .flat_map(|swap| {
            [&swap.convention, &swap.rate_index]
                .into_iter()
                .chain(&swap.calendars)
        })
        .chain(basis.flat_map(|basis| {
            [
                &basis.convention,
                &basis.bond_rate_index,
                &basis.funding_rate_index,
            ]
            .into_iter()
            .chain(&basis.calendars)
        }));
    for record in records {
        let (kind, id) = match &record.definition {
            MasterDefinition::Convention(convention) => {
                ("convention", convention.convention_id.as_str())
            }
            MasterDefinition::RateIndex(index) => ("rate_index", index.rate_index_id.as_str()),
            MasterDefinition::Calendar(calendar) => {
                (CALENDAR_INPUT_KIND, calendar.calendar_id.as_str())
            }
            _ => return Err(TraitError::InvalidInput("wrong swap resource")),
        };
        push(kind, id, record.version)?;
    }
    // A bond priced under a rule read the rule and its set; the set's version pins each
    // benchmark security's.
    if let Some(rule) = &reference.pricing_rule {
        push(
            "pricing_rule",
            reference.record.instrument_id.as_str(),
            rule.version,
        )?;
        if let Some(set) = rule
            .benchmark_set_id
            .as_ref()
            .and_then(|id| snapshot.benchmark_set(id))
        {
            push("benchmark_set", set.benchmark_set_id.as_str(), set.version)?;
            // Each benchmark security's yield was taken on its own calendar.
            for security in &set.securities {
                let Some(held) = crate::level_pricing::held_benchmark(snapshot, security) else {
                    continue;
                };
                if let convex_ports::reference_master::MasterDefinition::Calendar(calendar) =
                    &held.calendar.definition
                {
                    push(
                        CALENDAR_INPUT_KIND,
                        calendar.calendar_id.as_str(),
                        held.calendar.version,
                    )?;
                }
            }
        }
    }
    if let Some(capture) = &snapshot.content().configuration_capture {
        push(
            "configuration_activation",
            &snapshot.content().configuration.config_id,
            capture.activation.revision,
        )?;
        for override_ in &capture.applied_overrides {
            push(
                "policy_override",
                override_.id.as_str(),
                Version::new(snapshot.content().configuration.version).map_err(contract_error)?,
            )?;
        }
    }
    push(
        "configuration",
        &snapshot.content().configuration.config_id,
        Version::new(snapshot.content().configuration.version).map_err(contract_error)?,
    )?;
    for curve in &snapshot.content().curves {
        push(CURVE_INPUT_KIND, curve.curve_id.as_str(), curve.version)?;
    }
    for curve in &snapshot.content().curve_recipes {
        push(CURVE_INPUT_KIND, curve.curve_id.as_str(), curve.version)?;
    }
    for calibration in &snapshot.content().calibrations {
        push(
            "calibration",
            calibration.graph_id.as_str(),
            calibration.version,
        )?;
        for pin in &calibration.curves {
            push(CURVE_INPUT_KIND, pin.curve_id.as_str(), pin.version)?;
        }
    }
    // A curve is named by its version alone: its record names what it was built from, so a
    // result holds its own inputs however many each curve read.
    let mut exact = BTreeMap::new();
    for version in versions {
        let key = (version.kind.clone(), version.id.clone());
        if exact
            .insert(key, version.version)
            .is_some_and(|prior| prior != version.version)
        {
            return Err(TraitError::Conflict(
                "incompatible consumed input revisions",
            ));
        }
    }
    Ok(exact
        .into_iter()
        .map(|((kind, id), version)| InputVersion { kind, id, version })
        .collect())
}
fn contract_error(_: ContractError) -> TraitError {
    TraitError::InvalidInput("invalid canonical valuation value/lineage")
}

fn snapshot_mid_value(
    output: &convex_ports::output::BondQuoteOutput,
    measure: &str,
) -> Result<Option<MeasureValue>, TraitError> {
    let model =
        |value: rust_decimal::Decimal| ExactDecimal::new(value).to_model().map_err(contract_error);
    let years = |value: Option<rust_decimal::Decimal>| {
        value
            .map(|value| {
                model(value).map(|finite| MeasureValue::ModelYears(ModelYears::new(finite)))
            })
            .transpose()
    };
    let bps = |value: Option<rust_decimal::Decimal>| {
        value
            .map(|value| {
                model(value).map(|finite| MeasureValue::ModelBps(ModelBasisPoints::new(finite)))
            })
            .transpose()
    };
    let years_squared = |value: Option<rust_decimal::Decimal>| {
        value
            .map(|value| {
                model(value)
                    .map(|finite| MeasureValue::ModelYearsSquared(ModelYearsSquared::new(finite)))
            })
            .transpose()
    };
    let price = |value: Option<rust_decimal::Decimal>| {
        value
            .map(|value| {
                model(value).map(|finite| MeasureValue::ModelPrice(ModelPricePer100::new(finite)))
            })
            .transpose()
    };
    // Observed clean marks retain exact contract precision. Calculated outputs stay model values;
    // no hidden ledger/output rounding is performed to force an exact dirty-price decimal sum.
    match measure {
        "clean_price_mid" => Ok(output
            .clean_price_mid
            .map(|value| MeasureValue::Price(PricePer100::new(ExactDecimal::new(value))))),
        "dirty_price_mid" => match (output.clean_price_mid, output.accrued_interest) {
            (Some(clean), Some(accrued)) => {
                Ok(Some(MeasureValue::ModelPrice(ModelPricePer100::new(
                    FiniteF64::new(model(clean)?.get() + model(accrued)?.get())
                        .map_err(contract_error)?,
                ))))
            }
            _ => Ok(None),
        },
        "accrued_interest" => price(output.accrued_interest),
        FACTOR_MEASURE => Ok(output
            .factor
            .map(|factor| MeasureValue::Rate(DecimalRate::new(ExactDecimal::new(factor))))),
        "ytm_mid" => output
            .ytm_mid
            .map(|value| {
                model(value).map(|finite| MeasureValue::ModelRate(ModelDecimalRate::new(finite)))
            })
            .transpose(),
        "modified_duration_mid" => years(output.modified_duration),
        "convexity_mid" => years_squared(output.convexity),
        // Loss per 100 face for +1 bp of the bond's own quoted yield; not factor risk.
        "dv01_mid" => price(output.dv01),
        "z_spread_mid" => bps(output.z_spread_mid),
        "g_spread_mid" => bps(output.g_spread_mid),
        // Over the configuration's swap curve; absent without that role.
        "i_spread_mid" => bps(output.i_spread_mid),
        "asw_mid" => bps(output.asw_mid),
        "asw_yield_yield_mid" => bps(output.asw_yield_yield_mid),
        "dated_swap_rate_mid" => output
            .dated_swap_rate_mid
            .map(|value| {
                model(value).map(|finite| MeasureValue::ModelRate(ModelDecimalRate::new(finite)))
            })
            .transpose(),
        CROSS_CURRENCY_YIELD_YIELD_MEASURE => bps(output.xccy_asw_yield_yield_mid),
        FUNDING_LEG_BASIS_MEASURE => bps(output.xccy_funding_leg_basis_mid),
        "macaulay_duration_mid" => years(output.macaulay_duration),
        // Curve risk: central differences of the discount curve at the solved, frozen Z-spread.
        "effective_duration_mid" => years(output.effective_duration),
        "effective_convexity_mid" => years_squared(output.effective_convexity),
        "spread_duration_mid" => years(output.spread_duration),
        // Loss per 100 face for +1 bp in continuous zero rates, and in the Z-spread.
        "pv01_mid" => price(output.pv01),
        "cs01_mid" => price(output.cs01),
        // `krd_10y_mid` reads the router's "10Y" triangular zero duration.
        key if curve_risk_measure(key) => {
            let label = key
                .strip_prefix("krd_")
                .and_then(|key| key.strip_suffix("_mid"))
                .map(str::to_ascii_uppercase);
            years(output.key_rate_durations.as_ref().and_then(|durations| {
                durations
                    .iter()
                    .find(|(tenor, _)| Some(tenor) == label.as_ref())
                    .map(|(_, value)| *value)
            }))
        }
        _ => Ok(None),
    }
}

// The ports suites' configuration fixtures, with the snapshot ones they are made of.
#[cfg(test)]
#[allow(clippy::duplicate_mod)]
#[path = "../../convex-ports/tests/support/configuration_fixtures.rs"]
mod configuration_fixture;

#[cfg(test)]
mod tests {
    use super::*;
    use convex_ports::quote_event::{
        DataState, FieldUpdate, QuoteChange, QuoteEventKind, QuoteQuality, QuoteUnit, QuoteValue,
    };

    const START_MS: i64 = 1_790_000_000_000;
    const DAY_MS: i64 = 86_400_000;

    /// A callable on HW1F trees reads the discount curve whatever it is quoted by, so in
    /// Live a curve revision values it again from an OAS as from a price.
    #[test]
    fn a_callable_on_trees_reads_the_discount_curve_by_price_or_oas() {
        let curves = convex_ports::storage::AnalyticsCurves::default();
        let model = crate::optional_valuation::OPTIONAL_SNAPSHOT_MODEL;
        for method in [None, Some(PricingMethod::Oas {})] {
            assert_eq!(
                read_curve_ids(model, &[], method.as_ref(), &curves),
                [curves.discount_curve.as_str()]
            );
        }
    }

    /// A Live activation pins the calendars its configured swaps read with its bonds', so
    /// a revision of any of them is read again: here the €STR index's own, which no bond and
    /// no leg names.
    #[test]
    fn a_cross_currency_basis_calendar_is_pinned_with_the_references() {
        let dated_swap = crate::dated_swap::tests::resolved_swap();
        let mut target2 = dated_swap.calendars[0].clone();
        target2.version = Version::new(4).unwrap();
        let MasterDefinition::Calendar(calendar) = &mut target2.definition else {
            panic!("the dated swap holds a calendar");
        };
        Arc::make_mut(calendar).calendar_id = ReferenceDataId::new("target2").unwrap();
        let basis = convex_ports::level_pricing::ResolvedCrossCurrencyBasis {
            convention: dated_swap.convention.clone(),
            bond_rate_index: dated_swap.rate_index.clone(),
            funding_rate_index: dated_swap.rate_index.clone(),
            calendars: vec![dated_swap.calendars[0].clone(), target2],
        };
        let mut resolved = ResolvedReferences {
            references: SnapshotReferences::new(vec![]),
            benchmark_sets: Vec::new().into(),
            dated_swap: Some(Arc::new(dated_swap)),
            cross_currency_basis: None,
        };
        assert_eq!(calendar_versions(&resolved).len(), 1);
        resolved.cross_currency_basis = Some(Arc::new(basis));
        let pinned = calendar_versions(&resolved);
        assert_eq!(pinned.len(), 2);
        assert_eq!(pinned[&ReferenceDataId::new("target2").unwrap()].get(), 4);
    }

    /// Resolving a Live tick's snapshot builds no curve, since the tick builds them to value
    /// on. So a snapshot whose curves cannot be built is resolved, and refused where they are
    /// built, while a request that is assembled is refused before anything is published.
    #[tokio::test]
    async fn a_live_snapshot_is_resolved_without_building_its_curves() {
        use super::configuration_fixture::{document, snapshot as fixture};
        use convex_ports::reference_repository::{ReferenceChange, ReferenceCommand};
        let dir = tempfile::tempdir().unwrap();
        let stores = convex_ext_redb::open_redb_storage(dir.path().join("inputs.redb")).unwrap();
        let (bonds, configs) = (stores.storage.bonds, stores.storage.configs);
        let document = document(1);
        let bond = fixture::bond();
        let command = ReferenceCommand {
            idempotency_key: RequestId::new("seed").unwrap(),
            master_changes: fixture::reference_terms::resources(&bond),
            changes: vec![ReferenceChange::Create {
                bond: Box::new(bond),
            }],
        };
        let recorded = fixture::time("2025-01-01T00:00:00Z");
        bonds.commit(&command, recorded).await.unwrap();
        configs.save(&document.pricing).await.unwrap();
        let assembler = SnapshotAssembler::new(bonds, configs, stores.fixings, stores.snapshots);
        let mut request = document.assembly;
        request.settlement_date = Some(document.runtime.settlement_date);
        let mut pinned = assembler.pin(&request).await.unwrap();
        assembler.assemble(&request, &[]).await.unwrap();
        // The engine builds no flat-forward zero curve from a snapshot's record.
        request.curves[0].extrapolation = ZeroExtrapolation::FlatForward;
        let mut quotes = IngestedQuotes::new(SnapshotBounds::Live).unwrap();
        let snapshot = assembler
            .resolve_ingested(&request, 1, &mut pinned, &mut quotes)
            .await
            .unwrap();
        assert_eq!(snapshot.content().curves, request.curves);
        assert!(crate::curve_replay::BuiltSnapshot::build(snapshot).is_err());
        assert!(assembler.assemble(&request, &[]).await.is_err());
    }

    fn key(instrument: &str) -> QuoteKey {
        QuoteKey {
            instrument_id: convex_core::ids::InstrumentId::new(instrument),
            source: "feed-a".into(),
        }
    }

    fn requirement(instrument: &str) -> QuoteRequirement {
        QuoteRequirement {
            key: key(instrument),
            fields: vec![QuoteField::MidPrice],
            max_age_ms: 60_000,
            quoted_by: None,
        }
    }

    fn image(instrument: &str, sequence: u64, at_ms: i64) -> QuoteEvent {
        QuoteEvent {
            binding_version: None,
            schema_version: 1,
            key: key(instrument),
            session: "session-1".into(),
            sequence,
            source_time_ms: at_ms,
            receive_time_ms: at_ms,
            quality: QuoteQuality::Live,
            entitled: true,
            entitlement_tags: vec![],
            evidence_reference: None,
            event: QuoteEventKind::Image {
                fields: vec![QuoteChange {
                    field: QuoteField::MidPrice,
                    update: FieldUpdate::Set(QuoteValue {
                        value: rust_decimal::Decimal::new(9_925 + sequence as i64, 2),
                        unit: QuoteUnit::PricePer100,
                    }),
                }],
            },
        }
    }

    /// The entries `quotes` returns, and whether each is the one the previous call
    /// returned. Each must equal the quote built from the state without a cache, its
    /// fields in the snapshot's order.
    fn resolve(
        ingested: &mut IngestedQuotes,
        requirements: &[QuoteRequirement],
        capture_ms: i64,
        previous: &[SharedQuote],
    ) -> (Vec<SharedQuote>, Vec<bool>) {
        let quotes = ingested.quotes(requirements, capture_ms);
        for (quote, requirement) in quotes.iter().zip(requirements) {
            let mut requirement = requirement.clone();
            requirement.fields.sort();
            let uncached = SnapshotQuote {
                market_override: None,
                delivery_watermark: ingested.delivered.get(&requirement.key).cloned(),
                image: ingested.assembler.snapshot(&requirement.key, capture_ms),
                requirement,
            };
            assert_eq!(**quote, uncached);
        }
        let shared = quotes
            .iter()
            .map(|quote| previous.iter().any(|p| p.ptr_eq(quote)))
            .collect();
        (quotes, shared)
    }

    /// A Live tick shares every quote entry that did not change, so its digest
    /// and checks are kept. An entry is built again when its key ingests an event that
    /// is not a retry or out of order, its requirement changes, its state at the cutoff
    /// changes, or a full key set's transport gap blocks every key. A requirement whose
    /// fields are out of order is still shared. Keys the selection drops are forgotten.
    #[test]
    fn ingested_quotes_rebuild_only_the_entries_that_changed() {
        let mut ingested = IngestedQuotes::new(SnapshotBounds::Standard).unwrap();
        let mut requirements = vec![requirement("BOND-A"), requirement("BOND-B")];
        ingested.ingest(image("BOND-A", 1, START_MS), START_MS);
        ingested.ingest(image("BOND-B", 1, START_MS), START_MS);
        let (first, _) = resolve(&mut ingested, &requirements, START_MS, &[]);
        let (second, shared) = resolve(&mut ingested, &requirements, START_MS + 1, &first);
        assert_eq!(shared, [true, true]);

        // One key's event.
        ingested.ingest(image("BOND-A", 2, START_MS + 2), START_MS + 2);
        let (third, shared) = resolve(&mut ingested, &requirements, START_MS + 2, &second);
        assert_eq!(shared, [false, true]);

        // A retry of that event and an earlier one change nothing.
        ingested.ingest(image("BOND-A", 2, START_MS + 2), START_MS + 3);
        ingested.ingest(image("BOND-A", 1, START_MS), START_MS + 3);
        let (third, shared) = resolve(&mut ingested, &requirements, START_MS + 3, &third);
        assert_eq!(shared, [true, true]);

        // A day after B's observation, but not A's: B's state is stale.
        let later = START_MS + DAY_MS + 1;
        let (fourth, shared) = resolve(&mut ingested, &requirements, later, &third);
        assert_eq!(shared, [true, false]);
        assert_eq!(fourth[1].image.as_ref().unwrap().state, DataState::Stale);

        // B's requirement.
        requirements[1].max_age_ms = 30_000;
        let (fifth, shared) = resolve(&mut ingested, &requirements, later, &fourth);
        assert_eq!(shared, [true, false]);

        // B's fields out of order: built sorted once, then shared. Fields that sort to
        // another list are another requirement.
        requirements[1].fields = vec![QuoteField::MidPrice, QuoteField::BidPrice];
        let (sorted, shared) = resolve(&mut ingested, &requirements, later, &fifth);
        assert_eq!(shared, [true, false]);
        assert!(sorted[1].requirement.fields.is_sorted());
        let (again, shared) = resolve(&mut ingested, &requirements, later, &sorted);
        assert_eq!(shared, [true, true]);
        requirements[1].fields = vec![
            QuoteField::MidPrice,
            QuoteField::BidPrice,
            QuoteField::BidPrice,
        ];
        let (again, shared) = resolve(&mut ingested, &requirements, later, &again);
        assert_eq!(shared, [true, false]);
        requirements[1].fields = vec![
            QuoteField::MidPrice,
            QuoteField::MidPrice,
            QuoteField::BidPrice,
        ];
        let (fifth, shared) = resolve(&mut ingested, &requirements, later, &again);
        assert_eq!(shared, [true, false]);

        // A selection without B forgets B's entry.
        let (sixth, shared) = resolve(&mut ingested, &requirements[..1], later, &fifth);
        assert_eq!((shared, ingested.entries.len()), (vec![true], 1));

        // The key set is full: the next new key's gap blocks every key.
        for i in 0..MAX_SNAPSHOT_INSTRUMENTS {
            ingested.ingest(image(&format!("BOND-{i:03}"), 1, later), later);
        }
        let (gap, shared) = resolve(&mut ingested, &requirements[..1], later, &sixth);
        assert_eq!(shared, [false]);
        assert_eq!(gap[0].image.as_ref().unwrap().state, DataState::Gap);
    }

    /// A small deterministic generator, so every run follows the same script.
    struct Script(u64);
    impl Script {
        fn next(&mut self, bound: u64) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (self.0 >> 33) % bound
        }
        fn price(&mut self) -> FieldUpdate {
            FieldUpdate::Set(QuoteValue {
                value: rust_decimal::Decimal::new(9_900 + self.next(100) as i64, 2),
                unit: QuoteUnit::PricePer100,
            })
        }
    }

    fn event(
        instrument: &str,
        session: &str,
        sequence: u64,
        times: (i64, i64),
        kind: QuoteEventKind,
    ) -> QuoteEvent {
        let mut event = image(instrument, sequence, times.1);
        event.session = session.into();
        event.source_time_ms = times.0;
        event.event = kind;
        event
    }

    /// A Live selection's list, looking again only at the entries that may have
    /// changed, equals a full walk's at every capture, entry by entry, and shares exactly
    /// the entries the full walk shares, so the snapshots it makes are the same. The
    /// script mixes images, deltas, retries, earlier events, heartbeats, gaps, closures
    /// and resets; captures that hold, advance a little, pass every field's freshness, or
    /// fall below the latest receipts; a capacity overflow; and a new epoch with another
    /// requirement. The requirements are not in snapshot order, and the list is.
    ///
    /// Each tick's snapshot of the list, derived from the last one, is the
    /// snapshot `new` builds, value or error.
    #[test]
    fn live_quotes_equal_a_full_walk_at_every_capture() {
        let policy = IngestionPolicy {
            max_keys: 6,
            stale_after_ms: 1_000,
            future_tolerance_ms: 0,
        };
        let mut live = IngestedQuotes::with_policy(policy).unwrap();
        let mut full = IngestedQuotes::with_policy(policy).unwrap();
        let instruments = ["BOND-C", "BOND-A", "BOND-E", "BOND-B", "BOND-D"];
        let mut requirements: Vec<_> = instruments.iter().map(|i| requirement(i)).collect();
        let mut frame = super::configuration_fixture::snapshot::content();
        (frame.required_curves, frame.curves) = (Vec::new(), Vec::new());
        let reference = frame.references[0].clone();
        frame.references = SnapshotReferences::new(
            instruments
                .iter()
                .map(|id| {
                    let mut reference = reference.clone();
                    reference.record.instrument_id = convex_core::ids::InstrumentId::new(*id);
                    let bond = reference.record.bond.as_mut().unwrap();
                    bond.instrument_id = reference.record.instrument_id.clone();
                    reference
                })
                .collect(),
        );
        let mut snapshot: Option<MarketSnapshot> = None;
        let (mut derived, mut refused) = (0, 0);
        let mut script = Script(17);
        let mut sequences = [0u64; 5];
        let mut sessions = [0u32; 5];
        let mut sent: Vec<Option<QuoteEvent>> = vec![None; 5];
        let (mut capture, mut epoch) = (START_MS, 1);
        let (mut live_last, mut full_last) = (Vec::new(), Vec::new());
        let (mut looked_again, mut walked, mut stale, mut fresh) = (0, 0, 0, 0);
        for step in 0..4_000 {
            for _ in 0..script.next(4) {
                let k = script.next(5) as usize;
                let session = format!("session-{}", sessions[k]);
                let times = (capture - script.next(600) as i64, capture);
                let event = match script.next(10) {
                    0..=2 => {
                        sequences[k] += 1;
                        let mut fields = vec![QuoteChange {
                            field: QuoteField::MidPrice,
                            update: script.price(),
                        }];
                        if script.next(2) == 0 {
                            fields.push(QuoteChange {
                                field: QuoteField::BidPrice,
                                update: script.price(),
                            });
                        }
                        let kind = QuoteEventKind::Image { fields };
                        event(instruments[k], &session, sequences[k], times, kind)
                    }
                    3 | 4 => {
                        sequences[k] += 1;
                        let fields = vec![QuoteChange {
                            field: QuoteField::MidPrice,
                            update: script.price(),
                        }];
                        let kind = QuoteEventKind::Delta { fields };
                        event(instruments[k], &session, sequences[k], times, kind)
                    }
                    5 => match &sent[k] {
                        Some(retry) => retry.clone(),
                        None => continue,
                    },
                    6 => match &sent[k] {
                        Some(earlier) => {
                            let mut earlier = earlier.clone();
                            earlier.sequence = earlier.sequence.saturating_sub(1).max(1);
                            earlier
                        }
                        None => continue,
                    },
                    7 => {
                        let kind = QuoteEventKind::Heartbeat;
                        event(instruments[k], &session, sequences[k], times, kind)
                    }
                    8 => {
                        sequences[k] += 1;
                        let kind = if script.next(2) == 0 {
                            QuoteEventKind::Gap
                        } else {
                            QuoteEventKind::Closed
                        };
                        event(instruments[k], &session, sequences[k], times, kind)
                    }
                    _ => {
                        sessions[k] += 1;
                        sequences[k] = 0;
                        let session = format!("session-{}", sessions[k]);
                        event(instruments[k], &session, 0, times, QuoteEventKind::Reset)
                    }
                };
                sent[k] = Some(event.clone());
                live.ingest(event.clone(), capture);
                full.ingest(event, capture);
            }
            if step == 2_000 {
                // A sixth key fills the key set and a seventh overflows it.
                for (i, other) in ["BOND-X", "BOND-Y"].iter().enumerate() {
                    let event = image(other, i as u64 + 1, capture);
                    live.ingest(event.clone(), capture);
                    full.ingest(event, capture);
                }
            }
            if step == 3_000 {
                epoch += 1;
                requirements[2].max_age_ms = 30_000;
            }
            let list_capture = match script.next(12) {
                0 => capture,
                1 => capture + 1_000 + script.next(500) as i64,
                2 => capture - 1 - script.next(300) as i64,
                _ => capture + script.next(400) as i64,
            };
            capture = capture.max(list_capture);
            let incremental = live
                .last
                .as_ref()
                .is_some_and(|last| last.epoch == epoch && list_capture >= last.capture_ms);
            if incremental {
                looked_again += 1;
            } else {
                walked += 1;
            }
            let live_now = live.live_quotes(&requirements, epoch, list_capture);
            let mut full_now = full.quotes(&requirements, list_capture);
            full_now.sort_by(|a, b| {
                let (a, b) = (&a.requirement.key, &b.requirement.key);
                (a.instrument_id.as_str(), &a.source).cmp(&(b.instrument_id.as_str(), &b.source))
            });
            assert_eq!(live_now.len(), full_now.len());
            for (i, (now, walk)) in live_now.iter().zip(&full_now).enumerate() {
                assert_eq!(**now, **walk, "step {step}, position {i}");
                if let (Some(before), Some(walked_before)) = (live_last.get(i), full_last.get(i)) {
                    assert_eq!(
                        now.ptr_eq(before),
                        walk.ptr_eq(walked_before),
                        "sharing at step {step}, position {i}"
                    );
                }
                match walk.image.as_ref().map(|image| image.state) {
                    Some(DataState::Stale) => stale += 1,
                    Some(DataState::Live) => fresh += 1,
                    _ => {}
                }
            }
            let cutoff = UtcTimestamp::from_datetime(
                chrono::DateTime::from_timestamp_millis(list_capture).unwrap(),
            )
            .unwrap();
            let content = SnapshotContent {
                as_of: cutoff,
                known_at: cutoff,
                generation: Version::new(step + 1).unwrap(),
                quotes: live_now.clone(),
                ..frame.clone()
            };
            let built = MarketSnapshot::new(content.clone());
            if let Some(last) = &snapshot {
                match (last.follows(&content), &built) {
                    (true, Ok(_)) => derived += 1,
                    (true, Err(_)) => refused += 1,
                    _ => {}
                }
                let next = last.next(content);
                let id = |result: &Result<MarketSnapshot, TraitError>| {
                    format!("{:?}", result.as_ref().map(|s| s.id().clone()))
                };
                assert_eq!(id(&next), id(&built), "snapshot at step {step}");
                if let (Ok(next), Ok(built)) = (&next, &built) {
                    assert_eq!(next, built, "snapshot at step {step}");
                }
                if let Ok(next) = next {
                    snapshot = Some(next);
                }
            } else {
                snapshot = built.ok();
            }
            (live_last, full_last) = (live_now, full_now);
        }
        assert!(
            derived > 2_000 && refused > 100,
            "{derived} derived, {refused} refused"
        );
        assert!(looked_again > 3_000, "{looked_again} incremental lists");
        assert!(walked > 10, "{walked} full walks");
        assert!(
            stale > 1_000 && fresh > 1_000,
            "{stale} stale, {fresh} live"
        );
    }
}
