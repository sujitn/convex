//! Full original product graphs at the application snapshot boundary. Pure
//! library owners perform all economics, calibration and risk calculations.
#![forbid(unsafe_code)]
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
use convex::library::{
    decode_calibration_inputs, CalibrationOperation, CalibrationReplay, LibraryError,
    LibraryErrorCode, LibraryInputs,
};
use convex_core::contracts::{SnapshotId, UtcTimestamp};
use convex_curves::contracts::{CurveBuildOutput, CurveKey};
use convex_ports::{
    calibration::SnapshotCalibration,
    snapshot::{
        MarketSnapshot, SharedCalibration, SnapshotCurveRecipe, MAX_SNAPSHOT_CURVES,
        MAX_SNAPSHOT_PILLARS,
    },
    TraitError,
};
use serde_json::Value;
use std::sync::Arc;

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
    valuation_dates: std::collections::BTreeSet<String>,
    /// The instant the rate curves were fitted at, if any are.
    rate_as_of: Option<UtcTimestamp>,
}

impl InputScope {
    fn of(json: &Value) -> Result<Self, CalibrationReplayError> {
        let mut scope = Self {
            latest_as_of: None,
            latest_known_at: None,
            valuation_dates: std::collections::BTreeSet::new(),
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

/// Fit `record`'s original complete inputs for a snapshot at `as_of` that knows what was
/// recorded by `known_at`, its rate curves fitted at the `instant` it allows, and match each
/// of its curve pins in the fit. The cutoffs refuse a request before the solver runs.
/// Retained fitted nodes never supply a graph.
fn fit(
    record: &SnapshotCalibration,
    as_of: UtcTimestamp,
    known_at: UtcTimestamp,
    instant: RateInstant,
) -> Result<Fit, CalibrationReplayError> {
    let inputs = decode_calibration_inputs(&record.inputs)?;
    let scope = InputScope::of_inputs(&inputs)?;
    check_cutoffs(record, &scope, as_of, known_at, instant)?;
    let replay = CalibrationReplay::build(&inputs)?;
    check_pins(record, &replay)?;
    let diagnostics = serde_json::from_slice(&serde_json::to_vec(replay.diagnostics())?)?;
    Ok(Fit {
        replay,
        scope,
        diagnostics,
    })
}

/// The fit of `capture`, read by a snapshot at `as_of` that knows what was recorded by
/// `known_at`, its rate curves fitted at the `instant` it allows. The section's fit is
/// reused where it was fitted from this capture. Otherwise the capture is checked, its
/// cutoffs before the solver runs, then fitted and its fit matched against what it expects.
fn fitted_at(
    capture: &SharedCalibration,
    as_of: UtcTimestamp,
    known_at: UtcTimestamp,
    instant: RateInstant,
) -> Result<Arc<FittedCalibration>, CalibrationReplayError> {
    let capture_digest = capture.digest()?;
    if let Some(fitted) = capture
        .built::<FittedCalibration>()
        .filter(|fitted| fitted.capture_digest == capture_digest)
    {
        check_cutoffs(capture, &fitted.scope, as_of, known_at, instant)?;
        return Ok(fitted);
    }
    capture.check()?;
    let fit = fit(capture, as_of, known_at, instant)?;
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
    mut record: SnapshotCalibration,
    as_of: UtcTimestamp,
    known_at: UtcTimestamp,
) -> Result<SharedCalibration, CalibrationReplayError> {
    if record.expected != serde_json::json!({}) {
        return Err(
            TraitError::Conflict("capture cannot replace existing expected calibration").into(),
        );
    }
    record.validate()?;
    let mut fit = fit(&record, as_of, known_at, RateInstant::Equal)?;
    record.expected = std::mem::take(&mut fit.diagnostics);
    let capture = SharedCalibration::new(record);
    capture.check()?;
    fit.keep(&capture)?;
    Ok(capture)
}

/// The fit of `capture`, read by a snapshot at `as_of` that knows what was recorded by
/// `known_at`. The rate curves may have been fitted earlier on the same UTC date, never
/// later.
pub fn replay_calibration(
    capture: &SharedCalibration,
    as_of: UtcTimestamp,
    known_at: UtcTimestamp,
) -> Result<Arc<FittedCalibration>, CalibrationReplayError> {
    fitted_at(capture, as_of, known_at, RateInstant::SameDate)
}
/// Refuse more curves or inputs than one snapshot holds.
pub(crate) fn check_captured_capacity(
    records: &[SnapshotCurveRecipe],
    calibration: Option<&SnapshotCalibration>,
) -> Result<(), TraitError> {
    let curves = records.len() + calibration.map_or(0, |c| c.curves.len());
    let inputs = records
        .iter()
        .map(SnapshotCurveRecipe::input_count)
        .sum::<usize>()
        + calibration.map_or(0, SnapshotCalibration::input_count);
    if curves > MAX_SNAPSHOT_CURVES || inputs > MAX_SNAPSHOT_PILLARS {
        return Err(TraitError::CapacityExceeded);
    }
    Ok(())
}
/// Reconstruct independent complete graphs, refusing identity collisions and
/// cross-boundary dependency substitution. Each graph owns its full inputs.
pub fn rebuild_captured_curves(
    records: &[SnapshotCurveRecipe],
    calibration: Option<&SharedCalibration>,
    as_of: UtcTimestamp,
    known_at: UtcTimestamp,
) -> Result<CurveBuildOutput, CalibrationReplayError> {
    check_captured_capacity(records, calibration.map(|c| &**c))?;
    let mut direct = crate::curve_replay::rebuild_curve_recipes(records)?;
    if let Some(record) = calibration {
        let fitted = replay_calibration(record, as_of, known_at)?;
        let built = fitted.replay();
        for key in built.curves().keys() {
            if direct.curves.keys().any(|k| k.id == key.id) {
                return Err(
                    TraitError::Conflict("duplicate captured native curve identity").into(),
                );
            }
        }
        // Keys are sorted by identity, not dependency. In particular a fitted
        // tail can sort before its original supplied base. Install the complete
        // already-validated native graph in bounded dependency order; neither
        // independent captured records nor a sampled cache may supply its pins.
        let mut pending: std::collections::BTreeSet<_> = built.curves().keys().cloned().collect();
        for _ in 0..built.curves().len() {
            let key = pending
                .iter()
                .find(|key| {
                    built.curves().get(key).is_ok_and(|curve| {
                        curve
                            .recipe()
                            .dependencies
                            .iter()
                            .all(|dependency| direct.curves.get(dependency).is_ok())
                    })
                })
                .cloned()
                .ok_or(TraitError::InvalidInput(
                    "captured native graph dependency order unresolved",
                ))?;
            pending.remove(&key);
            direct.curves = direct
                .curves
                .with_curve(
                    built
                        .curves()
                        .get(&key)
                        .map_err(|_| TraitError::InvalidInput("missing rebuilt curve"))?
                        .as_ref()
                        .clone(),
                )
                .map_err(crate::curve_replay::CurveReplayError::Native)?;
        }
        let order: Vec<CurveKey> =
            serde_json::from_value(built.diagnostics()["build_order"].clone())?;
        direct.build_order.extend(order);
    }
    Ok(direct)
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
/// Execute one original full calibration/product/risk operation on a verified
/// snapshot. Original curve/quote revisions, model/response and numerical guards
/// remain authoritative. This function grants no execution authorization.
pub fn replay_calibration_operation(
    snapshot: &MarketSnapshot,
    action: &CalibrationOperation,
) -> Result<Value, CalibrationReplayError> {
    snapshot.verify()?;
    let content = snapshot.content();
    // Verify every retained native graph, including independent records that
    // this action does not consume. No invalid snapshot receives a risk result.
    for curve in &content.curves {
        crate::BuiltCurve::from_snapshot(curve)?;
    }
    crate::curve_replay::rebuild_curve_recipes(&content.curve_recipes)?;
    let record = content
        .calibration
        .as_ref()
        .ok_or(TraitError::InvalidInput(
            "snapshot has no complete product calibration",
        ))?;
    check_snapshot_id(action, snapshot.id())?;
    InputScope::of(&serde_json::to_value(action)?)?.check(
        content.as_of,
        content.known_at,
        RateInstant::Equal,
    )?;
    let fitted = fitted_at(record, content.as_of, content.known_at, RateInstant::Equal)?;
    let result = fitted.replay().evaluate(action)?;
    Ok(
        serde_json::json!({"snapshot_id":snapshot.id(),"graph_id":record.graph_id,"graph_version":record.version,"model_id":record.model_id,"quality":snapshot.quality(),"curves":record.curves,"input_versions":record.input_versions,"result":result}),
    )
}
