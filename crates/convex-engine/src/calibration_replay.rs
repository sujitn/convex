//! Full original product graphs at the application snapshot boundary. Pure
//! library owners perform all economics, calibration and risk calculations.
#![forbid(unsafe_code)]
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
use convex::library::{
    decode_calibration_inputs, CalibrationOperation, CalibrationReplay, LibraryError,
    LibraryErrorCode, LibraryInputs,
};
use convex_core::contracts::{CurveId, SnapshotId, SourceId, UtcTimestamp};
use convex_curves::contracts::{BuiltCurve, CurveBuildOutput, CurveKey, CurveSet};
use convex_ports::{
    calibration::{CalibrationCurvePin, SnapshotCalibration, UpstreamCurve},
    snapshot::{
        capture_of, is_within_curve_bounds, MarketSnapshot, SharedCalibration, SnapshotCurveRecipe,
    },
    TraitError,
};
use serde_json::Value;
use std::{collections::BTreeSet, sync::Arc};

use crate::curve_builder::curve_inputs_hash;

/// Lossless native failure at capture/replay; no partially accepted curve set.
#[derive(Debug, thiserror::Error)]
pub enum CalibrationReplayError {
    /// Original structural/identity/storage-boundary error.
    #[error(transparent)]
    Record(#[from] TraitError),
    /// Original complete library admission/calibration/product/risk diagnostic.
    #[error(transparent)]
    Native(#[from] LibraryError),
    /// Complete direct recipe dependency error.
    #[error(transparent)]
    Curve(#[from] crate::curve_replay::CurveReplayError),
    /// Native diagnostic serialization failure.
    #[error(transparent)]
    Payload(#[from] serde_json::Error),
}
impl From<CalibrationReplayError> for TraitError {
    fn from(error: CalibrationReplayError) -> Self {
        match error {
            CalibrationReplayError::Record(e) => e,
            CalibrationReplayError::Curve(e) => e.into(),
            CalibrationReplayError::Native(e) if e.code == LibraryErrorCode::ResourceLimit => {
                Self::CapacityExceeded
            }
            CalibrationReplayError::Native(e) if e.code == LibraryErrorCode::Unsupported => {
                Self::Unsupported("complete native calibration/risk model unsupported")
            }
            _ => Self::InvalidInput(
                "complete calibration replay rejected original inputs or captured output",
            ),
        }
    }
}
/// A capture's fit: its native curves, and the times and dates its inputs name that each
/// snapshot's cutoffs bound. A shared capture section holds one, built once
/// ([`replay_calibration`]); only this module makes one, once the capture passed its checks.
pub struct FittedCalibration {
    replay: CalibrationReplay,
    scope: InputScope,
    /// The digest of the capture it was fitted from: a section reuses only its own fit.
    capture_digest: String,
}

impl FittedCalibration {
    /// The fit's curves and diagnostics.
    pub fn replay(&self) -> &CalibrationReplay {
        &self.replay
    }
}

/// How a snapshot's instant must agree with the instant a capture fitted its rate curves at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RateInstant {
    /// The same instant: a risk operation values at the fit.
    Equal,
    /// The same UTC date and no later: a snapshot may price on a fit made earlier that day.
    SameDate,
}

/// The times and dates a capture's inputs, or an operation, name, gathered once: every
/// `as_of` is bounded by a snapshot's `as_of`, every `known_at` and `published_at` by its
/// `known_at`, and every `valuation_date` is its `as_of` date.
struct InputScope {
    latest_as_of: Option<UtcTimestamp>,
    latest_known_at: Option<UtcTimestamp>,
    valuation_dates: BTreeSet<String>,
    /// The instant the rate curves were fitted at, if any are.
    rate_as_of: Option<UtcTimestamp>,
}

impl InputScope {
    fn of(json: &Value) -> Result<Self, CalibrationReplayError> {
        let mut scope = Self {
            latest_as_of: None,
            latest_known_at: None,
            valuation_dates: BTreeSet::new(),
            rate_as_of: None,
        };
        let mut pending = vec![json];
        while let Some(value) = pending.pop() {
            match value {
                Value::Object(fields) => {
                    for name in ["known_at", "published_at", "as_of"] {
                        if let Some(value) = fields.get(name) {
                            let time = value
                                .as_str()
                                .and_then(|s| UtcTimestamp::parse(s).ok())
                                .ok_or(TraitError::InvalidInput(
                                    "invalid native calibration time",
                                ))?;
                            let latest = if name == "as_of" {
                                &mut scope.latest_as_of
                            } else {
                                &mut scope.latest_known_at
                            };
                            *latest = (*latest).max(Some(time));
                        }
                    }
                    if let Some(date) = fields.get("valuation_date") {
                        scope.valuation_dates.insert(
                            date.as_str()
                                .ok_or(TraitError::InvalidInput(
                                    "invalid native calibration valuation date",
                                ))?
                                .to_owned(),
                        );
                    }
                    pending.extend(fields.values());
                }
                Value::Array(items) => pending.extend(items),
                _ => {}
            }
        }
        Ok(scope)
    }

    fn of_inputs(inputs: &LibraryInputs) -> Result<Self, CalibrationReplayError> {
        let mut scope = Self::of(&serde_json::to_value(inputs)?)?;
        scope.rate_as_of = inputs
            .calibration
            .as_ref()
            .and_then(|c| c.rate_context.as_ref())
            .map(|c| c.as_of);
        Ok(scope)
    }

    /// Whether a snapshot at `as_of`, knowing what was recorded by `known_at`, may read
    /// what this scope covers, its rate fit's instant agreeing as `instant` asks.
    fn check(
        &self,
        as_of: UtcTimestamp,
        known_at: UtcTimestamp,
        instant: RateInstant,
    ) -> Result<(), CalibrationReplayError> {
        if self.latest_as_of > Some(as_of) || self.latest_known_at > Some(known_at) {
            return Err(TraitError::InvalidInput(
                "calibration input is later than captured cutoff",
            )
            .into());
        }
        let date = as_of.datetime().date_naive();
        let date_text = date.to_string();
        if self.valuation_dates.iter().any(|d| *d != date_text) {
            return Err(TraitError::InvalidInput(
                "calibration valuation date differs from snapshot",
            )
            .into());
        }
        let agrees = |rate: UtcTimestamp| match instant {
            RateInstant::Equal => rate == as_of,
            RateInstant::SameDate => rate <= as_of && rate.datetime().date_naive() == date,
        };
        if self.rate_as_of.is_some_and(|rate| !agrees(rate)) {
            return Err(TraitError::InvalidInput(
                "original rate calibration instant differs from snapshot",
            )
            .into());
        }
        Ok(())
    }
}

/// The curves of stored recipes and captures, built, on which another graph may be.
#[derive(Debug, Clone)]
pub struct CapturedCurves<'a> {
    recipes: &'a [SnapshotCurveRecipe],
    calibrations: &'a [SharedCalibration],
    built: CurveBuildOutput,
}

impl<'a> CapturedCurves<'a> {
    /// No curve: a graph that reads no other graph's needs none.
    pub fn none() -> Self {
        Self {
            recipes: &[],
            calibrations: &[],
            built: CurveBuildOutput {
                curves: CurveSet::new(),
                build_order: vec![],
            },
        }
    }

    /// Those of `recipes`, then of each of `calibrations` in dependency order, on the curves
    /// it was fitted on. A curve two of them give is refused, and so is a capture fitted on a
    /// curve that is absent, or that is held at another version or from other inputs.
    pub fn rebuild(
        recipes: &'a [SnapshotCurveRecipe],
        calibrations: &'a [SharedCalibration],
        as_of: UtcTimestamp,
        known_at: UtcTimestamp,
    ) -> Result<Self, CalibrationReplayError> {
        check_captured_capacity(recipes, calibrations)?;
        let mut captured = Self {
            built: crate::curve_replay::rebuild_curve_recipes(recipes)?,
            recipes,
            calibrations,
        };
        for capture in dependency_ordered(calibrations)? {
            let fitted = replay_calibration_on(capture, &captured, as_of, known_at)?;
            let replay = fitted.replay();
            let built = &mut captured.built;
            let curves = built.curves.with_curves(replay.curves());
            built.curves = curves.map_err(crate::curve_replay::CurveReplayError::Native)?;
            let order: Vec<CurveKey> =
                serde_json::from_value(replay.diagnostics()["build_order"].clone())?;
            built.build_order.extend(order);
        }
        Ok(captured)
    }

    /// The time of the latest value any of them was built from; `None` where there are none.
    pub(crate) fn source_time(&self) -> Option<UtcTimestamp> {
        let recipes = self.recipes.iter().map(|record| record.source_time);
        let captures = self.calibrations.iter().map(|capture| capture.source_time);
        recipes.chain(captures).max()
    }

    /// The built curves.
    pub fn curves(&self) -> &CurveSet {
        &self.built.curves
    }

    /// The built curve `curve_id`, whatever its version.
    pub(crate) fn curve(&self, curve_id: &CurveId) -> Option<&BuiltCurve> {
        self.built.curves.by_id(curve_id.as_str()).map(Arc::as_ref)
    }

    /// The stored recipe of curve `curve_id`; `None` for a captured curve.
    pub(crate) fn recipe(&self, curve_id: &CurveId) -> Option<&SnapshotCurveRecipe> {
        self.recipes
            .iter()
            .find(|record| record.curve_id == *curve_id)
    }

    /// The capture that fitted curve `curve_id`, and the curve's pin in it; `None` for one of a
    /// stored recipe.
    pub(crate) fn captured_pin(
        &self,
        curve_id: &CurveId,
    ) -> Option<(&'a SharedCalibration, &'a CalibrationCurvePin)> {
        crate::curve_builder::captured_pin(self.calibrations, curve_id.as_str())
    }

    /// What a capture fitted on curve `curve_id` records of it; `None` where it is not held.
    pub(crate) fn upstream_curve(
        &self,
        curve_id: &CurveId,
    ) -> Result<Option<UpstreamCurve>, TraitError> {
        upstream_curve(self.recipes, self.calibrations, curve_id)
    }

    /// The curves `record` was fitted on, each with those it is built on, where each is held
    /// as [`check_upstream`] asks.
    pub(crate) fn read_by(
        &self,
        record: &SnapshotCalibration,
    ) -> Result<CurveSet, CalibrationReplayError> {
        check_upstream(record, self.recipes, self.calibrations)?;
        let keys: Vec<CurveKey> = record
            .upstream_curves
            .iter()
            .map(|upstream| CurveKey {
                id: upstream.curve_id.as_str().into(),
                version: upstream.definition_version.clone(),
            })
            .collect();
        let curves = self.built.curves.closure_of(&keys);
        Ok(curves.map_err(crate::curve_replay::CurveReplayError::Native)?)
    }
}

/// What a capture fitted on curve `curve_id` records of it: its native definition version and
/// the hash of its inputs, as `recipes` or `calibrations` hold it; `None` where neither does.
fn upstream_curve(
    recipes: &[SnapshotCurveRecipe],
    calibrations: &[SharedCalibration],
    curve_id: &CurveId,
) -> Result<Option<UpstreamCurve>, TraitError> {
    let id = curve_id.as_str();
    let definition_version = match recipes.iter().find(|r| r.curve_id == *curve_id) {
        Some(record) => (record.recipe.pointer("/key/version")).and_then(Value::as_str),
        None => capture_of(calibrations, id)
            .and_then(|capture| capture.curve_pin(id))
            .map(|pin| pin.definition_version.as_str()),
    };
    let inputs_hash = curve_inputs_hash(recipes, calibrations, id)?;
    Ok(definition_version
        .zip(inputs_hash)
        .map(|(definition_version, inputs_hash)| UpstreamCurve {
            curve_id: curve_id.clone(),
            definition_version: definition_version.to_owned(),
            inputs_hash,
        }))
}

/// Refuse `record` where a curve it was fitted on is not among `recipes` and `calibrations`,
/// or is held at another version or from other inputs.
fn check_upstream(
    record: &SnapshotCalibration,
    recipes: &[SnapshotCurveRecipe],
    calibrations: &[SharedCalibration],
) -> Result<(), TraitError> {
    for upstream in &record.upstream_curves {
        let held = upstream_curve(recipes, calibrations, &upstream.curve_id)?;
        let held = held.ok_or(TraitError::InvalidInput(
            "a capture was fitted on a curve not held with it",
        ))?;
        if held != *upstream {
            return Err(TraitError::Conflict(
                "a capture was fitted on another build of a curve held with it",
            ));
        }
    }
    Ok(())
}

/// `record`'s curve pins and upstream curves are exactly those of the fit: each curve it
/// gives, and each curve of another graph that one of them reads.
fn check_pins(
    record: &SnapshotCalibration,
    built: &CalibrationReplay,
) -> Result<(), CalibrationReplayError> {
    if record.curves.len() != built.curves().len() {
        return Err(TraitError::InvalidInput(
            "calibration capture omits original output/dependency pins",
        )
        .into());
    }
    for pin in &record.curves {
        let key = CurveKey {
            id: pin.curve_id.as_str().into(),
            version: pin.definition_version.clone(),
        };
        built.curves().get(&key).map_err(|_| {
            TraitError::InvalidInput("captured calibration exact curve pin differs")
        })?;
    }
    let own = built.curves();
    let read: BTreeSet<&str> = (own.keys())
        .filter_map(|key| own.by_id(&key.id))
        .flat_map(|curve| &curve.recipe().dependencies)
        .map(|key| key.id.as_str())
        .filter(|id| own.by_id(id).is_none())
        .collect();
    let named = record.upstream_curves.iter().map(|c| c.curve_id.as_str());
    if read != named.collect() {
        return Err(TraitError::InvalidInput(
            "a capture names each curve of another graph its own curves read, and no other",
        )
        .into());
    }
    Ok(())
}

/// Whether `record` may be read by a snapshot at `as_of`, knowing what was recorded by
/// `known_at`.
fn check_cutoffs(
    record: &SnapshotCalibration,
    scope: &InputScope,
    as_of: UtcTimestamp,
    known_at: UtcTimestamp,
    instant: RateInstant,
) -> Result<(), CalibrationReplayError> {
    if record.source_time > as_of || record.recorded_at > known_at {
        return Err(TraitError::InvalidInput("calibration record outside captured times").into());
    }
    scope.check(as_of, known_at, instant)
}

/// What fitting one capture's inputs gives, before a section holds it.
struct Fit {
    replay: CalibrationReplay,
    scope: InputScope,
    /// The fit's diagnostics as JSON, which the capture expects.
    diagnostics: Value,
}

impl Fit {
    /// Keep it in `capture`'s section, bound to the capture's digest.
    fn keep(
        self,
        capture: &SharedCalibration,
    ) -> Result<Arc<FittedCalibration>, CalibrationReplayError> {
        let fitted = Arc::new(FittedCalibration {
            replay: self.replay,
            scope: self.scope,
            capture_digest: capture.digest()?,
        });
        // A section holding another capture's fit keeps it, and fits this one each time.
        capture.keep_built(fitted.clone());
        Ok(fitted)
    }
}

/// Fit `record`'s original complete inputs, on `upstream`, the curves of other graphs it names,
/// for a snapshot at `as_of` that knows what was recorded by `known_at`, its rate curves fitted
/// at the `instant` it allows, and match each of its curve pins in the fit. The cutoffs refuse a
/// request before the solver runs. Retained fitted nodes never supply a graph.
fn fit(
    record: &SnapshotCalibration,
    upstream: &CurveSet,
    as_of: UtcTimestamp,
    known_at: UtcTimestamp,
    instant: RateInstant,
) -> Result<Fit, CalibrationReplayError> {
    let inputs = decode_calibration_inputs(&record.inputs)?;
    let scope = InputScope::of_inputs(&inputs)?;
    check_cutoffs(record, &scope, as_of, known_at, instant)?;
    let replay = CalibrationReplay::build_on(&inputs, upstream)?;
    check_pins(record, &replay)?;
    let diagnostics = serde_json::from_slice(&serde_json::to_vec(replay.diagnostics())?)?;
    Ok(Fit {
        replay,
        scope,
        diagnostics,
    })
}

/// The fit `capture`'s section holds of it, where a snapshot at `as_of` that knows what was
/// recorded by `known_at` may read it, its rate curves fitted at the `instant` it allows;
/// `None` where the section holds no fit of this capture, whose digest covers what it says of
/// the curves it was fitted on.
fn kept_fit(
    capture: &SharedCalibration,
    as_of: UtcTimestamp,
    known_at: UtcTimestamp,
    instant: RateInstant,
) -> Result<Option<Arc<FittedCalibration>>, CalibrationReplayError> {
    let capture_digest = capture.digest()?;
    let kept = capture
        .built::<FittedCalibration>()
        .filter(|fitted| fitted.capture_digest == capture_digest);
    if let Some(fitted) = &kept {
        check_cutoffs(capture, &fitted.scope, as_of, known_at, instant)?;
    }
    Ok(kept)
}

/// Check that a snapshot at `as_of` that knows what was recorded by `known_at` may read each
/// of `calibrations` from the fit its section holds, on the curves it was fitted on, as
/// `recipes` and the others hold them. No curve is built: a capture whose section holds no
/// fit of it is refused, so a Live tick leaves it out and never fits it on its loop.
pub(crate) fn check_kept_fits(
    recipes: &[SnapshotCurveRecipe],
    calibrations: &[SharedCalibration],
    as_of: UtcTimestamp,
    known_at: UtcTimestamp,
) -> Result<(), CalibrationReplayError> {
    for capture in calibrations {
        check_upstream(capture, recipes, calibrations)?;
        kept_fit(capture, as_of, known_at, RateInstant::SameDate)?
            .ok_or(TraitError::InvalidInput("a capture's fit is not held"))?;
    }
    Ok(())
}

/// The fit of `capture`, read by a snapshot at `as_of` that knows what was recorded by
/// `known_at`, its rate curves fitted at the `instant` it allows. `upstream` must hold the
/// curves the capture was fitted on. The section's fit is reused where it holds one.
/// Otherwise the capture is checked, its cutoffs before the solver runs, then fitted and its
/// fit matched against what it expects.
fn fitted_at(
    capture: &SharedCalibration,
    upstream: &CapturedCurves,
    as_of: UtcTimestamp,
    known_at: UtcTimestamp,
    instant: RateInstant,
) -> Result<Arc<FittedCalibration>, CalibrationReplayError> {
    if let Some(fitted) = kept_fit(capture, as_of, known_at, instant)? {
        check_upstream(capture, upstream.recipes, upstream.calibrations)?;
        return Ok(fitted);
    }
    capture.check()?;
    let curves = upstream.read_by(capture)?;
    let fit = fit(capture, &curves, as_of, known_at, instant)?;
    if fit.diagnostics != capture.expected {
        return Err(
            TraitError::Conflict("original calibration output/diagnostic replay mismatch").into(),
        );
    }
    fit.keep(capture)
}

/// Seal a new capture with actual native output, fitted once: the section returned holds
/// the fit, its checks and its digest, so no snapshot checks, hashes or fits it again. All
/// metadata and pins are supplied; an existing expected output cannot be overwritten
/// through this constructor. The rate curves are fitted at `as_of`.
pub fn capture_calibration(
    record: SnapshotCalibration,
    as_of: UtcTimestamp,
    known_at: UtcTimestamp,
) -> Result<SharedCalibration, CalibrationReplayError> {
    let upstream = CapturedCurves::none().read_by(&record)?;
    capture_calibration_on(record, &upstream, as_of, known_at)
}

/// [`capture_calibration`] of a graph fitted on `upstream`, the curves of other graphs that
/// `record` names ([`CapturedCurves::read_by`]).
pub(crate) fn capture_calibration_on(
    mut record: SnapshotCalibration,
    upstream: &CurveSet,
    as_of: UtcTimestamp,
    known_at: UtcTimestamp,
) -> Result<SharedCalibration, CalibrationReplayError> {
    if record.expected != serde_json::json!({}) {
        return Err(
            TraitError::Conflict("capture cannot replace existing expected calibration").into(),
        );
    }
    record.validate()?;
    let mut fit = fit(&record, upstream, as_of, known_at, RateInstant::Equal)?;
    record.expected = std::mem::take(&mut fit.diagnostics);
    let capture = SharedCalibration::new(record);
    capture.check()?;
    fit.keep(&capture)?;
    Ok(capture)
}

/// The fit of `capture`, read by a snapshot at `as_of` that knows what was recorded by
/// `known_at`. The rate curves may have been fitted earlier on the same UTC date, never
/// later. A capture fitted on another graph's curves is refused: [`CapturedCurves::rebuild`]
/// replays it with them.
pub fn replay_calibration(
    capture: &SharedCalibration,
    as_of: UtcTimestamp,
    known_at: UtcTimestamp,
) -> Result<Arc<FittedCalibration>, CalibrationReplayError> {
    replay_calibration_on(capture, &CapturedCurves::none(), as_of, known_at)
}
/// [`replay_calibration`] of a capture fitted on curves of `upstream`.
pub(crate) fn replay_calibration_on(
    capture: &SharedCalibration,
    upstream: &CapturedCurves,
    as_of: UtcTimestamp,
    known_at: UtcTimestamp,
) -> Result<Arc<FittedCalibration>, CalibrationReplayError> {
    fitted_at(capture, upstream, as_of, known_at, RateInstant::SameDate)
}
/// Refuse more curves or inputs than one snapshot holds.
pub(crate) fn check_captured_capacity(
    records: &[SnapshotCurveRecipe],
    calibrations: &[SharedCalibration],
) -> Result<(), TraitError> {
    if !is_within_curve_bounds(0, &[], records, calibrations) {
        return Err(TraitError::CapacityExceeded);
    }
    Ok(())
}
/// `calibrations` in dependency order: each after the captures it was fitted on, and
/// otherwise as listed. A curve no recipe or capture gives is left for the capture's replay
/// to refuse; captures fitted on each other are refused here.
pub(crate) fn dependency_ordered(
    calibrations: &[SharedCalibration],
) -> Result<Vec<&SharedCalibration>, TraitError> {
    let mut pending: Vec<&SharedCalibration> = calibrations.iter().collect();
    let mut ordered = Vec::with_capacity(pending.len());
    while !pending.is_empty() {
        let is_ready = |capture: &SharedCalibration| {
            !(capture.upstream_curves.iter()).any(|upstream| {
                (pending.iter()).any(|held| held.curve_pin(upstream.curve_id.as_str()).is_some())
            })
        };
        let position = pending.iter().position(|capture| is_ready(capture));
        let position = position.ok_or(TraitError::InvalidInput(
            "calibrations are fitted on each other's curves",
        ))?;
        ordered.push(pending.remove(position));
    }
    Ok(ordered)
}
/// The curves of `records` and `calibrations` ([`CapturedCurves::rebuild`]).
pub fn rebuild_captured_curves(
    records: &[SnapshotCurveRecipe],
    calibrations: &[SharedCalibration],
    as_of: UtcTimestamp,
    known_at: UtcTimestamp,
) -> Result<CurveBuildOutput, CalibrationReplayError> {
    CapturedCurves::rebuild(records, calibrations, as_of, known_at).map(|captured| captured.built)
}
fn check_snapshot_id(action: &CalibrationOperation, id: &SnapshotId) -> Result<(), TraitError> {
    let claimed = match action {
        CalibrationOperation::ProductRisk { snapshot_id, .. }
        | CalibrationOperation::ProductScenario { snapshot_id, .. } => Some(snapshot_id),
        CalibrationOperation::ReconcileBuckets { input } => Some(&input.snapshot_id),
        _ => None,
    };
    if claimed.is_some_and(|claimed| claimed != id) {
        return Err(TraitError::Conflict(
            "risk operation claims a different snapshot",
        ));
    }
    Ok(())
}
/// Execute one original full calibration/product/risk operation on the capture of
/// `graph_id` in a verified snapshot. Original curve/quote revisions, model/response and
/// numerical guards remain authoritative. A capture fitted on another graph's curves is
/// refused: it does not hold their quotes, and its risk would leave them out. This function
/// grants no execution authorization.
pub fn replay_calibration_operation(
    snapshot: &MarketSnapshot,
    graph_id: &SourceId,
    action: &CalibrationOperation,
) -> Result<Value, CalibrationReplayError> {
    snapshot.verify()?;
    let content = snapshot.content();
    let record = content
        .calibrations
        .iter()
        .find(|capture| capture.graph_id == *graph_id)
        .ok_or(TraitError::InvalidInput(
            "snapshot has no product calibration of this graph",
        ))?;
    if !record.upstream_curves.is_empty() {
        return Err(TraitError::Unsupported(
            "risk on a calibration fitted on another graph's curves is not supported",
        )
        .into());
    }
    check_snapshot_id(action, snapshot.id())?;
    InputScope::of(&serde_json::to_value(action)?)?.check(
        content.as_of,
        content.known_at,
        RateInstant::Equal,
    )?;
    // Rebuild every curve the snapshot holds, those of captures this action does not
    // consume too. No invalid snapshot receives a risk result.
    crate::curve_replay::replay_snapshot_curves(snapshot)?;
    let fitted = fitted_at(
        record,
        &CapturedCurves::none(),
        content.as_of,
        content.known_at,
        RateInstant::Equal,
    )?;
    let result = fitted.replay().evaluate(action)?;
    Ok(
        serde_json::json!({"snapshot_id":snapshot.id(),"graph_id":record.graph_id,"graph_version":record.version,"model_id":record.model_id,"quality":snapshot.quality(),"curves":record.curves,"input_versions":record.input_versions,"result":result}),
    )
}
