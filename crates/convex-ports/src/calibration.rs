//! Bounded complete product-calibration capture. Native financial validation
//! belongs to the pure library, called by the engine before numerical use.
#![forbid(unsafe_code)]
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
use crate::{
    snapshot::{
        SnapshotCurveRecipe, MAX_SNAPSHOT_CURVES, MAX_SNAPSHOT_FIXINGS, MAX_SNAPSHOT_PILLARS,
    },
    TraitError,
};
use convex_core::contracts::*;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeSet;

/// Most input revisions one capture names in all, its published fixings among them: a
/// snapshot's bound on fixings, and 256 more.
pub const MAX_CALIBRATION_INPUTS: usize = 256 + MAX_SNAPSHOT_FIXINGS;

/// Original native key and separately supplied immutable capture revision.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CalibrationCurvePin {
    /// Exact original native identity.
    pub curve_id: CurveId,
    /// Exact opaque native definition revision, never inferred from record revision.
    pub definition_version: String,
    /// Caller-supplied positive immutable capture revision for this curve.
    pub version: Version,
}
/// A curve a capture was fitted on that another graph, or a stored recipe, builds.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpstreamCurve {
    /// The curve.
    pub curve_id: CurveId,
    /// The native definition revision it was read at, which its own build labelled it with.
    pub definition_version: String,
    /// What it was built from: the hash of its capture and pin, or of its recipe and every
    /// recipe that one is built on.
    pub inputs_hash: String,
}
/// One entire original product graph; independent supplied dependencies are
/// inside `inputs`, with one exact pin per resulting curve, including views. Curves other
/// graphs build are named in `upstream_curves`, and the graph is rebuilt only with them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SnapshotCalibration {
    /// Complete capture payload format, currently 1.
    pub schema_version: u32,
    /// Caller-supplied graph identity.
    pub graph_id: SourceId,
    /// Immutable graph capture revision.
    pub version: Version,
    /// Original source time, no refresh on replay.
    pub source_time: UtcTimestamp,
    /// Original recording/publication time.
    pub recorded_at: UtcTimestamp,
    /// Provider-neutral provenance.
    pub source: SourceId,
    /// Original graph/model policy revision.
    pub model_id: ModelId,
    /// All original caller-supplied numeric definition revisions.
    pub input_versions: Vec<InputVersion>,
    /// Supplied graph quality; native fit success is not a certificate.
    pub quality: DataQuality,
    /// Conservative age budget for every retained curve/dependency.
    pub max_age_ms: i64,
    /// Explicit native/capture pins for every supplied, fitted and view curve.
    pub curves: Vec<CalibrationCurvePin>,
    /// Each curve of another graph or a stored recipe that its own curves read; not written
    /// when there is none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub upstream_curves: Vec<UpstreamCurve>,
    /// Full original strict `LibraryInputs`, including its complete calibration.
    pub inputs: Value,
    /// Original actual native fitted curves, full helper valuations and all
    /// residual/solver/rank/work/publication diagnostics. Never decoded as a cache.
    pub expected: Value,
}
impl SnapshotCalibration {
    /// Structural integrity only; rebuild/compare through the original native owner.
    pub fn validate(&self) -> Result<(), TraitError> {
        if self.schema_version != 1
            || self.source_time > self.recorded_at
            || !(1..=86_400_000).contains(&self.max_age_ms)
            || self.curves.is_empty()
            || self.curves.len() > MAX_SNAPSHOT_CURVES
            || !self.inputs.is_object()
            || !self.inputs.get("calibration").is_some_and(Value::is_object)
            || !self.expected.is_object()
        {
            return Err(TraitError::InvalidInput(
                "invalid complete calibration capture",
            ));
        }
        if self.input_versions.len() > MAX_CALIBRATION_INPUTS {
            return Err(TraitError::CapacityExceeded);
        }
        validate_payload(&self.inputs, 32_768)?;
        validate_payload(&self.expected, 262_144)?;
        let mut ids = BTreeSet::new();
        for pin in &self.curves {
            crate::quote_event::validate_text(&pin.definition_version, 128)?;
            if !ids.insert(&pin.curve_id) {
                return Err(TraitError::InvalidInput("duplicate calibration curve pin"));
            }
        }
        if self.upstream_curves.len() > MAX_SNAPSHOT_CURVES {
            return Err(TraitError::CapacityExceeded);
        }
        for upstream in &self.upstream_curves {
            crate::quote_event::validate_text(&upstream.definition_version, 128)?;
            crate::quote_event::validate_text(&upstream.inputs_hash, 128)?;
            if !ids.insert(&upstream.curve_id) {
                return Err(TraitError::InvalidInput(
                    "a capture names each upstream curve once, and none of its own",
                ));
            }
        }
        let mut inputs = BTreeSet::new();
        for pin in &self.input_versions {
            if !inputs.insert((&pin.kind, &pin.id)) {
                return Err(TraitError::InvalidInput(
                    "duplicate calibration input revision",
                ));
            }
        }
        if self.input_count() > MAX_SNAPSHOT_PILLARS {
            return Err(TraitError::CapacityExceeded);
        }
        Ok(())
    }
    /// Original direct source inputs plus full product helpers, sharing the
    /// existing snapshot budget; no allowance per family or output reset.
    pub fn input_count(&self) -> usize {
        let direct = self
            .inputs
            .get("curves")
            .and_then(Value::as_array)
            .map_or(0, |curves| {
                curves
                    .iter()
                    .map(SnapshotCurveRecipe::recipe_input_count)
                    .sum()
            });
        direct
            + ["rates", "credit", "cash"]
                .iter()
                .filter_map(|kind| {
                    self.inputs
                        .pointer(&format!("/calibration/{kind}"))
                        .and_then(Value::as_array)
                })
                .flatten()
                .filter_map(|r| {
                    r.get("recipe")
                        .unwrap_or(r)
                        .get("helpers")
                        .and_then(Value::as_array)
                })
                .map(Vec::len)
                .sum::<usize>()
    }
    /// Its pin of curve `curve_id`, if it holds the curve.
    pub fn curve_pin(&self, curve_id: &str) -> Option<&CalibrationCurvePin> {
        self.curves
            .iter()
            .find(|pin| pin.curve_id.as_str() == curve_id)
    }
    /// Whether the metadata is in canonical order, as [`SnapshotCalibration::normalize`]
    /// leaves it.
    pub(crate) fn is_normalized(&self) -> bool {
        self.curves.is_sorted_by_key(pin_order)
            && self.upstream_curves.is_sorted_by_key(upstream_order)
            && self.input_versions.is_sorted_by_key(input_order)
    }
    /// Canonical metadata order; original native input arrays remain untouched.
    pub fn normalize(&mut self) {
        self.curves.sort_by(|a, b| pin_order(a).cmp(pin_order(b)));
        self.upstream_curves
            .sort_by(|a, b| upstream_order(a).cmp(upstream_order(b)));
        self.input_versions
            .sort_by(|a, b| input_order(a).cmp(&input_order(b)));
    }
}
/// A capture's curve pins are held by curve ID.
fn pin_order(pin: &CalibrationCurvePin) -> &CurveId {
    &pin.curve_id
}

/// A capture's upstream curves are held by curve ID.
fn upstream_order(upstream: &UpstreamCurve) -> &CurveId {
    &upstream.curve_id
}

/// A capture's input versions are held by kind, then ID.
fn input_order(input: &InputVersion) -> (&SourceId, &SourceId) {
    (&input.kind, &input.id)
}

fn validate_payload(root: &Value, limit: usize) -> Result<(), TraitError> {
    let mut pending = vec![(root, 0)];
    let mut visited = 0;
    while let Some((value, depth)) = pending.pop() {
        visited += 1;
        if visited > limit || depth > 64 {
            return Err(TraitError::CapacityExceeded);
        }
        match value {
            Value::Array(items) => {
                if items.len() > 4096 {
                    return Err(TraitError::CapacityExceeded);
                }
                pending.extend(items.iter().map(|v| (v, depth + 1)));
            }
            Value::Object(items) => {
                if items.len() > 4096 || items.keys().any(|k| k.len() > 8192) {
                    return Err(TraitError::CapacityExceeded);
                }
                pending.extend(items.values().map(|v| (v, depth + 1)));
            }
            Value::String(text) if text.len() > 8192 => return Err(TraitError::CapacityExceeded),
            _ => {}
        }
    }
    Ok(())
}
