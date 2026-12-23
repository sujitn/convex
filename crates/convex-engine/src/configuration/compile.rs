//! Compile a configuration document from stored books, reference terms, one stored
//! pricing configuration and stored curve recipes, all read at one explicit cutoff.
//! Replay and Captured documents pin the recipes; Live documents name the curves only.
//! The result goes through the normal validate → stage → activate use cases.
//!
//! A book bond with a pricing rule is quoted by its rule's field, and each security of the
//! benchmark set its rule names joins the universe at the version the set pins, quoted by
//! price.
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::{BTreeMap, BTreeSet};

use convex_core::contracts::*;
use convex_curves::contracts::{CurveRecipe, CurveRole};
use convex_ports::{
    configuration::*,
    level_pricing::{
        LevelCurve, PricingMethod, ResolvedBenchmarkSet, ResolvedDatedSwap,
        MAX_SNAPSHOT_BENCHMARK_SETS,
    },
    quote_event::{QuoteField, QuoteKey},
    reference_master::{
        BookId, LegNotional, MasterDefinition, MasterKey, RateIndexDefinition, RateIndexKind,
        ReferenceLookup,
    },
    reference_repository::{CalendarReads, ReferenceError, ReferenceRepository},
    snapshot::QuoteRequirement,
    storage::{
        AnalyticsCurves, ConfigStore, CrossCurrencyBasisConfig, CurveStore, DatedSwapConfig,
    },
};
use serde::{Deserialize, Serialize};

use super::{io, ConfigurationCapabilities, ConfigurationError};
use crate::curve_resolution::{resolve_curves, CurveResolutionError, ResolvedCurves};

/// Books per compiled plan.
pub const MAX_PLAN_BOOKS: usize = 64;

/// What an operator chooses. Every other value is read from the repository at the
/// cutoff; nothing here has a default.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlanSelection {
    /// Contract version; only 1.
    pub schema_version: u32,
    /// Stored pricing configuration. Its latest version is the configuration identity.
    pub pricing_config: SourceId,
    /// Books whose live positions form the universe, 1 to 64.
    pub books: Vec<BookId>,
    /// Quote source for every instrument; it must be a composed provider.
    pub source: SourceId,
    /// Fields each quote image must carry.
    pub fields: Vec<QuoteField>,
    /// Quote freshness budget.
    pub quote_max_age_ms: i64,
    /// Largest allowed spread between quote source times.
    pub max_source_skew_ms: i64,
    /// Economic instant for books and reference terms.
    pub as_of: UtcTimestamp,
    /// Information cutoff for every stored read.
    pub known_at: UtcTimestamp,
    /// Runtime input mode.
    pub mode: RuntimeMode,
    /// Settlement date for every valuation.
    pub settlement_date: BusinessDate,
    /// Requested measures.
    pub measures: Vec<MeasureId>,
    /// Numerical policy and bump size.
    pub numerical_settings: NumericalSettings,
    /// Concurrent calculation limit.
    pub max_concurrent_calcs: usize,
    /// Where the quotes of bonds quoted by a level come from; absent, from `source`, as
    /// old as `quote_max_age_ms`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub levels: Option<LevelQuoteSource>,
    /// Each client tier's factor on the desk's width; empty, the desk takes no requests
    /// for quote.
    pub client_tiers: Vec<ClientTierWidth>,
}

/// The quote source of the bonds whose pricing rule quotes them by a level, such as a
/// desk's, and how old a level may be. Each such bond takes its one quote from this
/// source, with its rule's field.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LevelQuoteSource {
    /// The levels' source; it must be a composed provider.
    pub source: SourceId,
    /// Quote freshness budget for a level, such as a trading day for a desk's.
    pub max_age_ms: i64,
}

/// One instrument of a compiled universe, and the quote field its rule quotes it by, when
/// that is a level.
struct UniverseEntry {
    pin: InstrumentPin,
    level_field: Option<QuoteField>,
}

/// The benchmark sets one compile has read, each read once.
#[derive(Default)]
struct BenchmarkSets(BTreeSet<ReferenceDataId>);

impl BenchmarkSets {
    /// The set `id` in force at `lookup`, the first time it is named; none after. A set
    /// not in force is refused: a bond quoted to it could not be priced.
    async fn first_read(
        &mut self,
        references: &dyn ReferenceRepository,
        id: &ReferenceDataId,
        lookup: ReferenceLookup,
    ) -> Result<Option<ResolvedBenchmarkSet>, ConfigurationError> {
        if self.0.contains(id) {
            return Ok(None);
        }
        if self.0.len() >= MAX_SNAPSHOT_BENCHMARK_SETS {
            return Err(ConfigurationError::CapacityExceeded);
        }
        let set = references
            .benchmark_set_for_valuation(id, lookup)
            .await
            .map_err(reference_error)?
            .ok_or(ConfigurationError::Invalid(
                "a pricing rule names a benchmark set not in force at the cutoff",
            ))?;
        self.0.insert(id.clone());
        Ok(Some(set))
    }
}

/// Read the selection's inputs at its cutoff and return the document. The runtime
/// identity is `<pricing config>-v<version>`, so each compiled version is its own
/// runtime and keeps its own checkpoint.
pub async fn assemble_from_repository(
    selection: &PlanSelection,
    references: &dyn ReferenceRepository,
    configs: &dyn ConfigStore,
    curves: &dyn CurveStore,
    capabilities: &ConfigurationCapabilities,
) -> Result<ConfigurationDocument, ConfigurationError> {
    if selection.schema_version != 1
        || selection.books.is_empty()
        || selection.books.len() > MAX_PLAN_BOOKS
        || selection.known_at < selection.as_of
    {
        return Err(ConfigurationError::Invalid(
            "selection needs schema 1, 1 to 64 books and known_at at or after as_of",
        ));
    }
    let lookup = ReferenceLookup {
        as_of: selection.as_of,
        known_at: selection.known_at,
    };
    let pricing = io(configs.get(selection.pricing_config.as_str()))
        .await?
        .ok_or(ConfigurationError::Invalid(
            "pricing configuration not found",
        ))?;
    if !pricing.active || pricing.updated_at > selection.known_at.datetime().timestamp_millis() {
        return Err(ConfigurationError::Invalid(
            "pricing configuration is inactive or later than the cutoff",
        ));
    }
    let version = Version::new(pricing.version)
        .map_err(|_| ConfigurationError::Invalid("invalid pricing configuration version"))?;

    let mut universe = BTreeMap::new();
    for book_id in selection.books.iter().collect::<BTreeSet<_>>() {
        let record = references
            .get_master_at(&MasterKey::Book(book_id.clone()), lookup)
            .await
            .map_err(reference_error)?;
        // The lookup returns only a version recorded by known_at and effective at as_of.
        let Some(MasterDefinition::Book(book)) = record.map(|r| r.definition) else {
            return Err(ConfigurationError::Invalid(
                "book not found or not effective at the cutoff",
            ));
        };
        for position in &book.positions {
            universe.insert(
                position.instrument_id.as_str().to_owned(),
                position.instrument_id.clone(),
            );
        }
    }
    if universe.is_empty() {
        return Err(ConfigurationError::Invalid(
            "selected books hold no positions",
        ));
    }
    if universe.len() > selection.mode.max_instruments() {
        return Err(ConfigurationError::CapacityExceeded);
    }

    let mut pins = BTreeMap::new();
    let mut currencies = std::collections::HashSet::new();
    let mut sets = BenchmarkSets::default();
    let mut benchmarks = BTreeMap::new();
    for instrument_id in universe.into_values() {
        let key = instrument_id.clone().into();
        let record = references
            .get_at(&key, lookup)
            .await
            .map_err(reference_error)?;
        let Some((version, bond)) = record.and_then(|r| r.bond.map(|b| (r.version, b))) else {
            return Err(ConfigurationError::Invalid(
                "book instrument has no reference terms at the cutoff",
            ));
        };
        if !pricing.applies_to.matches(&bond) {
            return Err(ConfigurationError::Invalid(
                "pricing configuration does not apply to every book instrument",
            ));
        }
        let rule = references
            .pricing_rule_for_valuation(&key, lookup)
            .await
            .map_err(reference_error)?;
        let level_curves = rule
            .as_ref()
            .map_or(&[][..], |rule| rule.method.level_curves());
        if level_curves.contains(&LevelCurve::Swap) && pricing.analytics_curves.swap_curve.is_none()
        {
            return Err(ConfigurationError::Invalid(
                "a bond quoted by an asset swap spread needs the configuration's swap curve",
            ));
        }
        let method = rule.as_ref().map(|rule| &rule.method);
        if method == Some(&PricingMethod::CrossCurrencyAssetSwapYieldYield {})
            && pricing.cross_currency_basis.is_none()
        {
            return Err(ConfigurationError::Invalid(
                "a bond quoted by a cross-currency yield-yield asset swap spread needs the configuration's cross-currency basis swap",
            ));
        }
        if method == Some(&PricingMethod::AssetSwapYieldYield {}) && pricing.dated_swap.is_none() {
            return Err(ConfigurationError::Invalid(
                "a bond quoted by a yield-yield asset swap spread needs the configuration's dated swap",
            ));
        }
        currencies.insert(bond.currency);
        if let Some(id) = rule
            .as_ref()
            .and_then(|rule| rule.benchmark_set_id.as_ref())
        {
            if let Some(set) = sets.first_read(references, id, lookup).await? {
                for security in set.securities {
                    let version = security.version;
                    let held = benchmarks
                        .entry(security.instrument_id.as_str().to_owned())
                        .or_insert(security);
                    if held.version != version {
                        return Err(ConfigurationError::Invalid(
                            "two benchmark sets pin different versions of one security",
                        ));
                    }
                }
            }
        }
        pins.insert(
            instrument_id.as_str().to_owned(),
            UniverseEntry {
                pin: InstrumentPin {
                    instrument_id,
                    version,
                },
                level_field: rule.as_ref().and_then(|rule| rule.method.level_field()),
            },
        );
    }
    // Each benchmark is valued in Live, quoted by price, so its quotes are in every
    // snapshot and its dependents read its price.
    if !benchmarks.is_empty() && !selection.fields.contains(&QuoteField::MidPrice) {
        return Err(ConfigurationError::Invalid(
            "benchmark securities are quoted by price: the selection's fields include mid_price",
        ));
    }
    for (id, security) in benchmarks {
        let is_level_quoted = match pins.get(&id) {
            Some(held) if held.pin.version != security.version => {
                return Err(ConfigurationError::Invalid(
                    "a benchmark set pins another version of a book instrument",
                ))
            }
            Some(held) => held.level_field.is_some(),
            None => {
                let key = security.instrument_id.clone().into();
                let bond = references
                    .get_version(&key, security.version)
                    .await
                    .map_err(reference_error)?
                    .filter(|record| record.recorded_at <= selection.known_at)
                    .and_then(|record| record.bond)
                    .ok_or(ConfigurationError::Invalid(
                        "a benchmark security is not stored at its pinned version by the cutoff",
                    ))?;
                if !pricing.applies_to.matches(&bond) {
                    return Err(ConfigurationError::Invalid(
                        "pricing configuration does not apply to every benchmark security",
                    ));
                }
                let rule = references
                    .pricing_rule_for_valuation(&key, lookup)
                    .await
                    .map_err(reference_error)?;
                let is_level_quoted = rule.as_ref().is_some_and(|rule| rule.method.is_level());
                if !is_level_quoted {
                    pins.insert(
                        id,
                        UniverseEntry {
                            pin: InstrumentPin {
                                instrument_id: security.instrument_id,
                                version: security.version,
                            },
                            level_field: None,
                        },
                    );
                }
                is_level_quoted
            }
        };
        if is_level_quoted {
            return Err(ConfigurationError::Invalid(
                "a benchmark security is quoted by price, not by a level",
            ));
        }
    }
    if pins.len() > selection.mode.max_instruments() {
        return Err(ConfigurationError::CapacityExceeded);
    }

    let roles = &pricing.analytics_curves;
    let roots: Vec<_> = pricing.curve_ids().into_iter().cloned().collect();
    let resolved = resolve_curves(curves, &roots, selection.known_at)
        .await
        .map_err(curve_error)?;
    if let Some(dated_swap) = &pricing.dated_swap {
        let dated_swap = check_dated_swap(
            references,
            dated_swap,
            roles,
            &resolved,
            &currencies,
            lookup,
        )
        .await?;
        if let Some(basis) = &pricing.cross_currency_basis {
            check_cross_currency_basis(references, basis, &dated_swap, &resolved, lookup).await?;
        }
    }

    let mode_capability = match selection.mode {
        RuntimeMode::Live => ProviderCapability::LiveImages,
        RuntimeMode::Replay => ProviderCapability::Replay,
        RuntimeMode::Captured => ProviderCapability::CanonicalQuotes,
    };
    let provider = |source: &SourceId| {
        capabilities
            .providers
            .iter()
            .find(|p| &p.source == source && p.capabilities.contains(&mode_capability))
            .cloned()
            .ok_or(ConfigurationError::Unsupported(
                "quote source is not a composed provider for the selected mode",
            ))
    };
    let mut providers = vec![provider(&selection.source)?];
    let levels = selection.levels.as_ref();
    if let Some(levels) = levels.filter(|levels| levels.source != selection.source) {
        providers.push(provider(&levels.source)?);
    }
    // A bond quoted by a level reads its rule's field from the levels' source.
    let quotes = pins
        .values()
        .map(|pin| {
            let level_source = levels.filter(|_| pin.level_field.is_some());
            QuoteRequirement {
                key: QuoteKey {
                    instrument_id: pin.pin.instrument_id.clone().into(),
                    source: level_source
                        .map_or(&selection.source, |levels| &levels.source)
                        .as_str()
                        .to_owned(),
                },
                fields: pin
                    .level_field
                    .map_or_else(|| selection.fields.clone(), |field| vec![field]),
                max_age_ms: level_source
                    .map_or(selection.quote_max_age_ms, |levels| levels.max_age_ms),
                quoted_by: None,
            }
        })
        .collect();
    let instruments = pins.into_values().map(|pin| pin.pin).collect();
    let configuration = ConfigurationPin {
        id: selection.pricing_config.clone(),
        version,
    };
    let document = ConfigurationDocument {
        schema_version: 1,
        process: ProcessRequirements {
            storage: capabilities.storage.clone(),
            result_transport: capabilities.result_transport.clone(),
            max_concurrent_calcs: selection.max_concurrent_calcs,
            shared_writers: false,
        },
        providers,
        runtime: RuntimeSettings {
            runtime_id: SourceId::new(format!("{}-v{}", pricing.config_id, pricing.version))
                .map_err(|_| ConfigurationError::Invalid("invalid runtime identity"))?,
            mode: selection.mode,
            settlement_date: selection.settlement_date,
            build_id: capabilities.build_id.clone(),
            measures: selection.measures.clone(),
            numerical_settings: selection.numerical_settings.clone(),
        },
        assembly: SnapshotAssembly {
            as_of: selection.as_of,
            known_at: selection.known_at,
            generation: Version::new(1).map_err(|_| ConfigurationError::Storage)?,
            configuration,
            configuration_capture: None,
            instruments,
            quotes,
            fixings: vec![],
            settlement_date: None,
            required_curves: roots
                .iter()
                .map(|id| CurveId::new(id.as_str()))
                .collect::<Result<_, _>>()
                .map_err(|_| ConfigurationError::Invalid("invalid configured curve identity"))?,
            curves: vec![],
            // Live reads each configured curve's current revision at every snapshot;
            // the resolution above still refuses a curve missing or stale at the cutoff.
            curve_recipes: match selection.mode {
                RuntimeMode::Live => vec![],
                RuntimeMode::Replay | RuntimeMode::Captured => resolved.records().to_vec(),
            },
            calibration: None,
            max_source_skew_ms: selection.max_source_skew_ms,
        },
        pricing,
        overrides: vec![],
        client_tiers: selection.client_tiers.clone(),
    };
    document.validate()?;
    Ok(document)
}

/// The configuration's dated swap, checked against the records in force at `lookup` and the
/// curves `resolved` read: its convention has a fixed and a floating leg; the floating
/// leg's index is in every bond's currency in `currencies`, and a term index has reset
/// rules while an overnight one has none; the swap curve projects that index, and the
/// discount curve is in its currency.
async fn check_dated_swap(
    references: &dyn ReferenceRepository,
    dated_swap: &DatedSwapConfig,
    roles: &AnalyticsCurves,
    resolved: &ResolvedCurves,
    currencies: &std::collections::HashSet<convex_core::Currency>,
    lookup: ReferenceLookup,
) -> Result<ResolvedDatedSwap, ConfigurationError> {
    let read = references
        .dated_swap_reading(&dated_swap.convention_id, &mut CalendarReads::at(lookup))
        .await
        .map_err(|error| match error {
            ReferenceError::InvalidInput(_) | ReferenceError::NotFound => ConfigurationError::Invalid(
                "the dated swap's convention, its index or a calendar is not in force at the cutoff",
            ),
            other => reference_error(other),
        })?;
    read.validate(lookup.known_at).map_err(|_| {
        ConfigurationError::Invalid(
            "the dated swap's convention has two legs, one fixed and one floating on a rate index",
        )
    })?;
    let terms = read.terms().map_err(reference_error)?;
    let index = terms.rate_index;
    if currencies
        .iter()
        .any(|currency| *currency != index.currency)
    {
        return Err(ConfigurationError::Invalid(
            "the dated swap's index is in the currency of every bond the configuration prices",
        ));
    }
    match (index.kind, &dated_swap.term_resets) {
        (RateIndexKind::Term, None) => {
            return Err(ConfigurationError::Invalid(
                "a dated swap on a term index needs its reset rules",
            ))
        }
        (RateIndexKind::Overnight, Some(_)) => {
            return Err(ConfigurationError::Invalid(
                "a dated swap on an overnight index takes no reset rules",
            ))
        }
        _ => {}
    }
    let swap_curve = roles
        .swap_curve
        .as_ref()
        .ok_or(ConfigurationError::Invalid(
            "a dated swap needs the configuration's swap curve",
        ))?;
    // The swap is priced on these curves only as the swap pricer takes them.
    if !projects(recipe(resolved, swap_curve)?, index) {
        return Err(ConfigurationError::Invalid(
            "the swap curve projects the dated swap's index, in its currency",
        ));
    }
    if !crate::curve_resolution::pricing_role_matches(
        recipe(resolved, &roles.discount_curve)?,
        true,
        index.currency,
    ) {
        return Err(ConfigurationError::Invalid(
            "the discount curve discounts the dated swap's currency, collateralized in it",
        ));
    }
    Ok(read)
}

/// Check the configuration's cross-currency basis swap against the records in force at
/// `lookup` and the curves `resolved` read. Its convention has two legs on one calendar,
/// each floating on an overnight index; one pays exactly `dated_swap`'s index, which the
/// swap curve projects in every bond's currency, and the other an index in another
/// currency. The two discount curves each discount one leg's currency under one collateral
/// currency, one of the two; only that currency's leg may reset its notional; and the
/// funding projection curve projects the funding leg's index.
async fn check_cross_currency_basis(
    references: &dyn ReferenceRepository,
    basis: &CrossCurrencyBasisConfig,
    dated_swap: &ResolvedDatedSwap,
    resolved: &ResolvedCurves,
    lookup: ReferenceLookup,
) -> Result<(), ConfigurationError> {
    let refusal = |error| match error {
        ReferenceError::InvalidInput(reason) => ConfigurationError::Invalid(reason),
        other => reference_error(other),
    };
    let read = references
        .cross_currency_basis_reading(
            &basis.convention_id,
            dated_swap,
            &mut CalendarReads::at(lookup),
        )
        .await
        .map_err(refusal)?;
    read.validate(lookup.known_at).map_err(refusal)?;
    let terms = read.terms().map_err(refusal)?;
    let (bond, funding) = (terms.bond_rate_index, terms.funding_rate_index);
    let bond_discount = recipe(resolved, &basis.bond_discount_curve)?;
    let funding_discount = recipe(resolved, &basis.funding_discount_curve)?;
    let (
        CurveRole::Discount {
            collateral_currency,
        },
        CurveRole::Discount {
            collateral_currency: funding_collateral,
        },
    ) = (&bond_discount.role, &funding_discount.role)
    else {
        return Err(ConfigurationError::Invalid(
            "the cross-currency basis's bond and funding discount curves are discount curves",
        ));
    };
    if bond_discount.currency != bond.currency || funding_discount.currency != funding.currency {
        return Err(ConfigurationError::Invalid(
            "the cross-currency basis's discount curves each discount their own leg's currency",
        ));
    }
    if collateral_currency != funding_collateral
        || ![bond.currency, funding.currency].contains(collateral_currency)
    {
        return Err(ConfigurationError::Invalid(
            "the cross-currency basis's two discount curves are under one collateral currency, that of one of its legs",
        ));
    }
    if [(terms.legs.bond, bond), (terms.legs.funding, funding)]
        .iter()
        .any(|(leg, index)| {
            leg.notional == LegNotional::ResetsToFxForward && index.currency != *collateral_currency
        })
    {
        return Err(ConfigurationError::Invalid(
            "only the cross-currency basis's leg in its collateral currency resets its notional",
        ));
    }
    if !projects(recipe(resolved, &basis.funding_projection_curve)?, funding) {
        return Err(ConfigurationError::Invalid(
            "the cross-currency basis's funding projection curve projects its funding leg's index, in its currency",
        ));
    }
    Ok(())
}

/// The recipe `resolved` read for the configured curve `id`.
fn recipe<'c>(
    resolved: &'c ResolvedCurves,
    id: &convex_core::ids::CurveId,
) -> Result<&'c CurveRecipe, ConfigurationError> {
    resolved
        .native(id)
        .map(|curve| curve.recipe())
        .map_err(curve_error)
}

/// Whether `recipe` projects `index`, in the index's currency.
fn projects(recipe: &CurveRecipe, index: &RateIndexDefinition) -> bool {
    recipe.currency == index.currency
        && matches!(&recipe.role, CurveRole::Projection { index_id } if index_id == index.index_id.as_str())
}

fn reference_error(error: ReferenceError) -> ConfigurationError {
    match error {
        ReferenceError::CapacityExceeded => ConfigurationError::CapacityExceeded,
        ReferenceError::UnknownOutcome => ConfigurationError::UnknownOutcome,
        _ => ConfigurationError::Storage,
    }
}

fn curve_error(error: CurveResolutionError) -> ConfigurationError {
    match error {
        CurveResolutionError::Port(error) => error.into(),
        _ => ConfigurationError::Invalid(
            "a configured curve has no fresh recipe of its role at the cutoff",
        ),
    }
}
