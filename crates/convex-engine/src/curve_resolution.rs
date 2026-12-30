//! Resolve the curves one request prices on at its cutoff: from the runtime's last builds,
//! for a request priced now, the curves it builds, and from the curve store every other.
//! Nothing here is cached.
#![forbid(unsafe_code)]
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;

use convex_core::contracts::{DataQuality, UtcTimestamp, Version};
use convex_core::ids::CurveId;
use convex_core::Currency;
use convex_curves::contracts::{CurveBuildOutput, CurveRecipe, CurveRole};
use convex_ports::configuration::{RuntimeMode, SnapshotAssembly};
use convex_ports::snapshot::{SharedCalibration, SnapshotCurveRecipe, MAX_SNAPSHOT_CURVES};
use convex_ports::storage::CurveStore;
use convex_ports::TraitError;

use crate::curve_builder::{curve_inputs_hash, BuiltCurve};
use crate::curve_instances::CurveInstances;
use crate::runtime::CurveBuilds;
use crate::telemetry::{observe_curve_build, CurvePath};

/// Why a request could not obtain a curve it needs. Nothing is substituted.
#[derive(Debug, Clone, thiserror::Error)]
pub enum CurveResolutionError {
    /// The request names no configuration and the runtime runs none.
    #[error("no valuation context: name an activated configuration")]
    NoConfiguration,
    /// The named configuration has no activation, so nothing approved it.
    #[error("configuration {0} has no activation")]
    NotActivated(convex_core::contracts::SourceId),
    /// The activated configuration does not apply to the instrument.
    #[error("configuration {0} does not apply to the instrument")]
    NotCovered(convex_core::contracts::SourceId),
    /// No revision recorded by the cutoff, or a named dependency version is absent.
    #[error("missing curve {0}")]
    Missing(CurveId),
    /// The revision at the cutoff is marked stale/invalid or outside its freshness budget.
    #[error("stale curve {0}")]
    Stale(CurveId),
    /// The runtime builds the curve from its market data set and holds no build a request
    /// can read: its group failed to build or left force, or the runtime stopped.
    #[error("the runtime has no current build of curve {0}, which its market data set defines")]
    NotBuilt(CurveId),
    /// A stored curve is built on a stored revision of a curve the runtime's market data set
    /// defines, which is not the runtime's value of that curve.
    #[error("stored curve {curve_id} is built on curve {built_on}, which the runtime's market data set defines")]
    StoredOnDefined {
        /// The stored curve.
        curve_id: CurveId,
        /// The curve the set defines.
        built_on: CurveId,
    },
    /// The curve exists but its role or currency does not fit the configured use.
    #[error("curve {0} does not fit its configured role or currency")]
    Role(CurveId),
    /// Storage, decoding, capacity or native build failure.
    #[error(transparent)]
    Port(#[from] TraitError),
}

/// The curves one request prices on, built: stored recipes, and the recipes and captures of
/// the runtime's last builds.
pub struct ResolvedCurves {
    records: Vec<SnapshotCurveRecipe>,
    calibrations: Vec<SharedCalibration>,
    built: CurveBuildOutput,
}

impl ResolvedCurves {
    /// Every consumed (curve, version) pin, roots and dependencies. A capture is fitted as
    /// one, so each of its curves is consumed.
    pub fn pins(&self) -> impl Iterator<Item = (&str, Version)> {
        let captured = self.calibrations.iter().flat_map(|capture| &capture.curves);
        self.records
            .iter()
            .map(|r| (r.curve_id.as_str(), r.version))
            .chain(captured.map(|pin| (pin.curve_id.as_str(), pin.version)))
    }

    /// Every consumed recipe record, stored ones first, roots before what they are built on.
    pub fn records(&self) -> &[SnapshotCurveRecipe] {
        &self.records
    }

    /// The captures of the fitted curves consumed.
    pub(crate) fn calibrations(&self) -> &[SharedCalibration] {
        &self.calibrations
    }

    /// The hash of the inputs `id` is built from ([`BuiltCurve::inputs_hash`]).
    pub(crate) fn inputs_hash(&self, id: &CurveId) -> Result<String, CurveResolutionError> {
        curve_inputs_hash(&self.records, &self.calibrations, id.as_str())?
            .ok_or_else(|| CurveResolutionError::Missing(id.clone()))
    }

    /// The recipe record consumed for `id`.
    pub fn record(&self, id: &CurveId) -> Result<&SnapshotCurveRecipe, CurveResolutionError> {
        self.records
            .iter()
            .find(|r| r.curve_id.as_str() == id.as_str())
            .ok_or_else(|| CurveResolutionError::Missing(id.clone()))
    }

    /// The native built curve for `id`, with its original recipe and diagnostics.
    pub fn native(
        &self,
        id: &CurveId,
    ) -> Result<&Arc<convex_curves::contracts::BuiltCurve>, CurveResolutionError> {
        let key = self
            .built
            .curves
            .keys()
            .find(|key| key.id == id.as_str())
            .ok_or_else(|| CurveResolutionError::Missing(id.clone()))?;
        self.built
            .curves
            .get(key)
            .map_err(|_| CurveResolutionError::Missing(id.clone()))
    }

    /// The native curves built, roots and dependencies.
    pub(crate) fn curve_set(&self) -> &convex_curves::contracts::CurveSet {
        &self.built.curves
    }

    /// The priceable representation of `id`.
    pub fn curve(&self, id: &CurveId) -> Result<BuiltCurve, CurveResolutionError> {
        let native = self.native(id)?.clone();
        BuiltCurve::from_held(&self.records, &self.calibrations, id.as_str(), native)?
            .ok_or_else(|| CurveResolutionError::Missing(id.clone()))
    }
}

/// Resolve `roots` at `known_at` from the store. Each root is the highest revision recorded by
/// the cutoff; each dependency is a revision whose native key is exactly the
/// one its recipe names, also recorded by the cutoff. Every consumed record must
/// be fresh at it.
pub async fn resolve_curves(
    store: &dyn CurveStore,
    roots: &[CurveId],
    known_at: UtcTimestamp,
) -> Result<ResolvedCurves, CurveResolutionError> {
    resolve_held(
        store,
        &CurveBuilds::default(),
        roots,
        known_at,
        &mut Vec::new(),
    )
    .await
}

/// [`resolve_curves`] for one request context, which reads each curve `builds` holds from
/// it, with every curve that one is built or fitted on. Nothing stands in for a curve the
/// runtime builds: it is refused where its group has no current build, and so is a stored
/// curve built on one the runtime's set defines, which no tick reads either. A curve `held`
/// already holds is taken from it, as a root or as a dependency, and each record read from
/// the store is added to it, a failed resolution's included. So every set the context
/// resolves prices a curve on the same revision. `held` holds at most
/// `MAX_SNAPSHOT_CURVES`.
pub(crate) async fn resolve_held(
    store: &dyn CurveStore,
    builds: &CurveBuilds,
    roots: &[CurveId],
    known_at: UtcTimestamp,
    held: &mut Vec<SnapshotCurveRecipe>,
) -> Result<ResolvedCurves, CurveResolutionError> {
    let mut stored_roots = Vec::with_capacity(roots.len());
    let mut built = CurveInstances::default();
    for id in roots {
        let curve_id = contract_id(id)?;
        if builds.is_stored(&curve_id) {
            stored_roots.push(id.clone());
            continue;
        }
        if built.holds(&curve_id) {
            continue;
        }
        let read = builds
            .built_with_dependencies(&curve_id, known_at)
            .ok_or_else(|| CurveResolutionError::NotBuilt(id.clone()))?;
        if !(read.recipes.iter()).all(|record| is_record_fresh(record, known_at))
            || !(read.calibrations.iter()).all(|capture| is_capture_fresh(capture, known_at))
        {
            return Err(CurveResolutionError::Stale(id.clone()));
        }
        built.extend_missing(read);
    }
    let mut records = gather(store, builds, &stored_roots, known_at, held)
        .await
        .map_err(|error| match error {
            Gather::Failed(error) => error,
            Gather::TooLarge => TraitError::CapacityExceeded.into(),
        })?;
    if let Some(stale) = records.iter().find(|r| !is_record_fresh(r, known_at)) {
        return Err(CurveResolutionError::Stale(stale.curve_id.clone().into()));
    }
    records.extend(built.recipes);
    let calibrations = built.calibrations;
    let started = std::time::Instant::now();
    let built = crate::calibration_replay::rebuild_captured_curves(
        &records,
        &calibrations,
        known_at,
        known_at,
    );
    observe_curve_build(CurvePath::Request, started);
    let built = built.map_err(TraitError::from)?;
    Ok(ResolvedCurves {
        records,
        calibrations,
        built,
    })
}

/// `id` as the snapshot contracts name a curve.
fn contract_id(id: &CurveId) -> Result<convex_core::contracts::CurveId, TraitError> {
    convex_core::contracts::CurveId::new(id.as_str())
        .map_err(|_| TraitError::InvalidInput("invalid curve ID"))
}

/// Whether a runtime reads its curves from the curve store at each snapshot's
/// cutoff: a Live assembly that pins no curve data. An assembly that pins
/// keeps its pins.
pub fn reads_stored_curves(mode: RuntimeMode, assembly: &SnapshotAssembly) -> bool {
    mode == RuntimeMode::Live
        && assembly.curves.is_empty()
        && assembly.curve_recipes.is_empty()
        && assembly.calibrations.is_empty()
}

/// The stored records a Live snapshot consumes for its `required` curves at
/// `known_at`. A gap is data, not a failure: a stale revision is kept, and the
/// snapshot's quality reports it stale. An incomplete, oversized or unbuildable graph
/// yields no records, so the snapshot reports every required curve missing. Only
/// curve-store failures are errors; the document bounds `required`.
pub async fn live_curve_records(
    store: &dyn CurveStore,
    required: &[convex_core::contracts::CurveId],
    known_at: UtcTimestamp,
) -> Result<Vec<SnapshotCurveRecipe>, TraitError> {
    let roots: Vec<_> = required
        .iter()
        .map(|id| CurveId::new(id.as_str()))
        .collect();
    let builds = CurveBuilds::default();
    match gather(store, &builds, &roots, known_at, &mut Vec::new()).await {
        Ok(records) => {
            let started = std::time::Instant::now();
            let built = crate::curve_replay::rebuild_curve_recipes(&records);
            observe_curve_build(CurvePath::Stream, started);
            Ok(if built.is_ok() { records } else { Vec::new() })
        }
        Err(Gather::Failed(CurveResolutionError::Port(error))) => Err(error),
        Err(Gather::TooLarge | Gather::Failed(_)) => Ok(Vec::new()),
    }
}

/// The curves a snapshot of `assembly` requires: the curves the assembly requires, then
/// each stored curve its records add as a dependency, each curve its captures fit with
/// them and each curve those were fitted on. A snapshot holds a curve only where it
/// requires it. The assembly keeps its configured curves, so each later read still finds a
/// dependency at the revision its dependant names.
pub fn snapshot_required_curves(
    assembly: &SnapshotAssembly,
) -> Vec<convex_core::contracts::CurveId> {
    let mut required = assembly.required_curves.clone();
    let records = assembly.curve_recipes.iter().map(|record| &record.curve_id);
    let captured = assembly.calibrations.iter().flat_map(|capture| {
        let pins = capture.curves.iter().map(|pin| &pin.curve_id);
        pins.chain(capture.upstream_curves.iter().map(|curve| &curve.curve_id))
    });
    for curve_id in records.chain(captured) {
        if !required.contains(curve_id) {
            required.push(curve_id.clone());
        }
    }
    required
}

/// Why gathering stopped.
enum Gather {
    /// A curve is absent at the cutoff, or the store failed.
    Failed(CurveResolutionError),
    /// The stored dependency closure holds more curves than one snapshot can.
    TooLarge,
}
impl From<CurveResolutionError> for Gather {
    fn from(error: CurveResolutionError) -> Self {
        Self::Failed(error)
    }
}
impl From<TraitError> for Gather {
    fn from(error: TraitError) -> Self {
        Self::Failed(error.into())
    }
}

/// Each root at the cutoff, then its dependency closure, all from the store; nothing is
/// checked for freshness or built. A curve built on one that `builds` does not leave stored
/// beneath it is refused. A curve `held` holds is taken from it, and each record read from the
/// store is added to it.
async fn gather(
    store: &dyn CurveStore,
    builds: &CurveBuilds,
    roots: &[CurveId],
    known_at: UtcTimestamp,
    held: &mut Vec<SnapshotCurveRecipe>,
) -> Result<Vec<SnapshotCurveRecipe>, Gather> {
    if roots.len() > MAX_SNAPSHOT_CURVES {
        return Err(TraitError::CapacityExceeded.into());
    }
    let mut records: Vec<SnapshotCurveRecipe> = Vec::new();
    for id in roots {
        if records.iter().any(|r| r.curve_id.as_str() == id.as_str()) {
            continue;
        }
        let record = match held_record(held, id) {
            Some(record) => record,
            None => {
                let record = store
                    .recipe_at(id, known_at)
                    .await?
                    .ok_or_else(|| CurveResolutionError::Missing(id.clone()))?;
                hold(held, &record)?;
                record
            }
        };
        records.push(record);
    }
    let mut next = 0;
    while next < records.len() {
        let dependencies: Vec<_> = records[next]
            .dependencies()
            .map(|(id, label)| (CurveId::new(id), label.map(str::to_owned)))
            .collect();
        for (id, label) in dependencies {
            let stored = &records[next].curve_id;
            if !builds.is_stored_beneath(stored, &contract_id(&id)?) {
                return Err(CurveResolutionError::StoredOnDefined {
                    curve_id: stored.clone().into(),
                    built_on: id,
                }
                .into());
            }
            if records.iter().any(|r| r.curve_id.as_str() == id.as_str()) {
                continue; // a different pinned version fails the native build below
            }
            if records.len() >= MAX_SNAPSHOT_CURVES {
                return Err(Gather::TooLarge);
            }
            let missing = || CurveResolutionError::Missing(id.clone());
            let label = label.ok_or_else(missing)?;
            let record = match held_record(held, &id) {
                // A held revision that is not `label` fails the native build, as above.
                Some(record) => record,
                None => {
                    let record = dependency_record(store, &id, &label, known_at)
                        .await?
                        .ok_or_else(missing)?;
                    hold(held, &record)?;
                    record
                }
            };
            records.push(record);
        }
        next += 1;
    }
    Ok(records)
}

/// The record `held` holds for `id`.
fn held_record(held: &[SnapshotCurveRecipe], id: &CurveId) -> Option<SnapshotCurveRecipe> {
    held.iter()
        .find(|r| r.curve_id.as_str() == id.as_str())
        .cloned()
}

/// Keep a record read from the store in `held`, within its bound.
fn hold(held: &mut Vec<SnapshotCurveRecipe>, record: &SnapshotCurveRecipe) -> Result<(), Gather> {
    if held.len() >= MAX_SNAPSHOT_CURVES {
        return Err(TraitError::CapacityExceeded.into());
    }
    held.push(record.clone());
    Ok(())
}

/// Pricing role admission shared with snapshot valuation: the configured
/// discount curve must discount in the instrument currency; other roles project.
pub(crate) fn pricing_role_matches(
    recipe: &CurveRecipe,
    discount: bool,
    currency: Currency,
) -> bool {
    let role = if discount {
        matches!(recipe.role, CurveRole::Discount { collateral_currency } if collateral_currency == currency)
    } else {
        matches!(recipe.role, CurveRole::Projection { .. })
    };
    role && recipe.currency == currency
}

/// Whether a curve of `quality`, built from values no later than `source_time` and recorded
/// at `recorded_at`, is priced on at `known_at`: the same freshness rule as current core
/// snapshot assembly, at one cutoff.
fn is_fresh(
    quality: DataQuality,
    source_time: UtcTimestamp,
    recorded_at: UtcTimestamp,
    max_age_ms: i64,
    known_at: UtcTimestamp,
) -> bool {
    let is_within = |at: UtcTimestamp| {
        let age_ms = (known_at.datetime() - at.datetime()).num_milliseconds();
        at <= known_at && age_ms <= max_age_ms
    };
    !matches!(quality, DataQuality::Invalid | DataQuality::Stale)
        && is_within(source_time)
        && is_within(recorded_at)
}

/// [`is_fresh`] of a recipe record.
fn is_record_fresh(record: &SnapshotCurveRecipe, known_at: UtcTimestamp) -> bool {
    is_fresh(
        record.quality,
        record.source_time,
        record.recorded_at,
        record.max_age_ms,
        known_at,
    )
}

/// [`is_fresh`] of a capture.
fn is_capture_fresh(capture: &SharedCalibration, known_at: UtcTimestamp) -> bool {
    is_fresh(
        capture.quality,
        capture.source_time,
        capture.recorded_at,
        capture.max_age_ms,
        known_at,
    )
}

/// The stored revision of `id` whose native key version is exactly `label`,
/// recorded by the cutoff. Two candidates are tried, nothing else is searched:
/// the revision numbered `label` when it is decimal, then the revision current
/// at the cutoff.
async fn dependency_record(
    store: &dyn CurveStore,
    id: &CurveId,
    label: &str,
    known_at: UtcTimestamp,
) -> Result<Option<SnapshotCurveRecipe>, TraitError> {
    let exact = |r: &SnapshotCurveRecipe| {
        r.recorded_at <= known_at
            && r.recipe.pointer("/key/version").and_then(|v| v.as_str()) == Some(label)
    };
    if let Some(version) = label.parse::<u64>().ok().and_then(|v| Version::new(v).ok()) {
        if let Some(record) = store.get_recipe(id, version).await?.filter(exact) {
            return Ok(Some(record));
        }
    }
    Ok(store.recipe_at(id, known_at).await?.filter(exact))
}
