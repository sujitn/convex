//! The curve groups of the set a Live runtime reads, as its current results read them: what
//! each was built from, what came of it, and its rates to draw.
#![forbid(unsafe_code)]
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use convex_core::contracts::{CurveId, DataQuality, ReferenceDataId, UtcTimestamp, Version};
use convex_core::daycounts::DayCountConvention;
use convex_core::types::Compounding;
use convex_core::Date;
use convex_curves::contracts::{BuiltCurve, CurvePoint, CurveQuery};
use convex_ports::market_data_set::{MarketDataSetId, OverrideVersion};
use serde::Serialize;

use super::curve_builds::{Built, CurveBuilds, CurveSource, GroupState};
use crate::calibration_replay::CapturedCurves;
use crate::curve_instances::{CurveInputs, CurveInstances, NodeInput};
use crate::index_fixings::LateFixing;

/// The term of the forwards drawn, and the step between the tenors drawn beside the nodes, in
/// years of the curve's time basis: three months.
const QUARTER_YEAR: f64 = 0.25;

/// The curve groups of the market data set a Live runtime reads.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LiveCurveGroups {
    /// The set; none where the runtime builds no curve.
    pub set_id: Option<MarketDataSetId>,
    /// Each group the set selects, by ID.
    pub groups: Vec<LiveCurveGroup>,
}

/// One curve group, as the runtime's current results read it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LiveCurveGroup {
    /// The group.
    pub curve_group_id: ReferenceDataId,
    /// Whether its curves are priced on, and why not.
    #[serde(flatten)]
    pub status: CurveGroupStatus,
    /// When the values of its last build, one that failed included, were read.
    pub values_read_at: Option<UtcTimestamp>,
    /// The fixings its last build did without that are past their publication time.
    pub late_fixings: Vec<LateFixing>,
    /// Its curves; none where its last build was refused before a value was read for it, or it
    /// has none.
    pub curves: Vec<LiveCurve>,
}

/// Whether results are priced on a curve group.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum CurveGroupStatus {
    /// They are priced on its last build.
    Built,
    /// It was built, and no result is priced on it.
    LeftOut {
        /// Why.
        reason: String,
    },
    /// Its last build failed, and no result is priced on it.
    Failed {
        /// Why.
        reason: String,
    },
    /// It has not been built yet: results read its curves from the store.
    AwaitingFirstBuild,
    /// It is not built: the runtime's configuration requires none of its curves.
    NotRequired,
    /// It is not in force.
    NotInForce,
    /// The runtime has stopped: no curve it built is read, and it builds no more.
    RuntimeStopped,
}

/// One curve of a group: what it was built from, and what was built.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LiveCurve {
    /// The curve.
    pub curve_id: CurveId,
    /// Whether another group defines it too, so that no result reads it from either.
    pub is_contested: bool,
    /// The parallel shift in force of its zero rates or spreads.
    pub shift: Option<OverrideVersion>,
    /// Its nodes, in definition order.
    pub nodes: Vec<LiveCurveNode>,
    /// What was built; none where the group has no build that a request could read now, as just
    /// after midnight UTC until a fitted group is built again.
    pub built: Option<LiveCurveBuild>,
}

/// One node of a curve: what was read for it, and what the curve gives back.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LiveCurveNode {
    /// What was read.
    #[serde(flatten)]
    pub input: NodeInput,
    /// Its pillar's date, one a clash left out included; none for one at a model time.
    pub pillar_date: Option<Date>,
    /// Its pillar in years of the curve's time basis; none for a dated one of a curve that
    /// is not built.
    pub tenor: Option<f64>,
    /// Its instrument's quote repriced on the curve, in the observable's unit; none for a
    /// supplied value, which no instrument reprices.
    pub repriced_quote: Option<f64>,
}

/// One built curve.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LiveCurveBuild {
    /// The version the results name.
    pub version: Version,
    /// The worst quality of the values it was built from; of those its whole group read, where
    /// it was fitted.
    pub quality: DataQuality,
    /// What a year of its tenors and rates is.
    pub time_basis: DayCountConvention,
    /// Its rates at each node and at every quarter of a year up to its last node, where it gives
    /// one: none for a curve that discounts nothing.
    pub rates: Vec<CurveRates>,
}

/// A curve's rates at one tenor, as decimals.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct CurveRates {
    /// The tenor, in years of the curve's time basis.
    pub tenor: f64,
    /// The discount factor from the curve's reference date.
    pub discount_factor: f64,
    /// The continuously compounded zero rate.
    pub zero_rate: f64,
    /// The simple rate over the three months from the tenor; none where the curve does not
    /// reach their end.
    pub forward_rate_3m: Option<f64>,
}

impl CurveBuilds {
    /// The groups, with what a request that prices at `known_at` reads of them.
    pub(crate) fn live_curve_groups(&self, known_at: UtcTimestamp) -> LiveCurveGroups {
        let group_ids = self.groups.keys();
        let groups = group_ids.filter_map(|group_id| self.live_curve_group(group_id, known_at));
        LiveCurveGroups {
            set_id: self.set_id.clone(),
            groups: groups.collect(),
        }
    }

    /// `group_id`, if it is one of the groups, with what a request that prices at `known_at`
    /// reads of it.
    pub(super) fn live_curve_group(
        &self,
        group_id: &ReferenceDataId,
        known_at: UtcTimestamp,
    ) -> Option<LiveCurveGroup> {
        let state = self.groups.get(group_id)?;
        let built = state.built();
        let curves = built.map(|built| self.live_curves(group_id, built, known_at));
        let late_fixings = built.map(|built| built.late_fixings(known_at).collect());
        Some(LiveCurveGroup {
            curve_group_id: group_id.clone(),
            status: self.status(group_id, state),
            values_read_at: built.map(|built| built.at),
            late_fixings: late_fixings.unwrap_or_default(),
            curves: curves.unwrap_or_default(),
        })
    }

    fn status(&self, group_id: &ReferenceDataId, state: &GroupState) -> CurveGroupStatus {
        let built = match state {
            GroupState::Built(built) => built,
            GroupState::AwaitingFirstBuild => return CurveGroupStatus::AwaitingFirstBuild,
            GroupState::NotRequired => return CurveGroupStatus::NotRequired,
            GroupState::NotInForce => return CurveGroupStatus::NotInForce,
            GroupState::Stopped => return CurveGroupStatus::RuntimeStopped,
        };
        if let Err(reason) = &built.outcome {
            let reason = reason.clone();
            return CurveGroupStatus::Failed { reason };
        }
        // A capture is known by its group's ID.
        let mut omitted = self.omitted_captures.iter();
        match omitted.find(|(graph_id, _)| graph_id.as_str() == group_id.as_str()) {
            Some((_, omission)) => CurveGroupStatus::LeftOut {
                reason: omission.to_string(),
            },
            None => CurveGroupStatus::Built,
        }
    }

    /// `group_id`'s curves, whose last build is `built`, as a request at `known_at` reads them.
    fn live_curves(
        &self,
        group_id: &ReferenceDataId,
        built: &Built,
        known_at: UtcTimestamp,
    ) -> Vec<LiveCurve> {
        let inputs = built.curve_inputs(group_id);
        let mut held = CurveInstances::default();
        for CurveInputs { curve_id, .. } in &inputs {
            // A curve is read with every other its capture holds.
            if held.holds(curve_id) {
                continue;
            }
            if let Some(read) = self.built_with_dependencies(curve_id, known_at) {
                held.extend_missing(read);
            }
        }
        let curves = CapturedCurves::rebuild(&held.recipes, &held.calibrations, known_at, known_at)
            .inspect_err(|error| {
                tracing::warn!("Live curve group {group_id} could not be shown: {error}");
            })
            .ok();
        let curves = curves.as_ref();
        let live = inputs.into_iter().map(|inputs| {
            let is_contested = matches!(self.source(&inputs.curve_id), CurveSource::Contested);
            LiveCurve::new(inputs, curves, is_contested)
        });
        live.collect()
    }
}

impl LiveCurve {
    /// The curve that read `inputs`, built where it is one of `curves`.
    fn new(inputs: CurveInputs, curves: Option<&CapturedCurves<'_>>, is_contested: bool) -> Self {
        let CurveInputs {
            curve_id,
            shift,
            nodes,
        } = inputs;
        let curve = curves.and_then(|curves| curves.curve(&curve_id));
        let nodes = nodes.into_iter().map(|input| {
            let repriced = curve.and_then(|curve| {
                let mut quotes = curve.diagnostics().quotes.iter();
                quotes.find(|quote| quote.helper_id == input.label.as_str())
            });
            let (pillar_date, tenor) = match input.pillar {
                Some(CurvePoint::Date(date)) => {
                    let tenor = curve.and_then(|curve| curve.date_to_tenor(date).ok());
                    (Some(date), tenor)
                }
                Some(CurvePoint::Tenor(tenor)) => (None, Some(tenor)),
                None => (None, None),
            };
            LiveCurveNode {
                pillar_date,
                tenor,
                repriced_quote: repriced.map(|quote| quote.model.value),
                input,
            }
        });
        Self {
            is_contested,
            shift,
            nodes: nodes.collect(),
            built: curves.and_then(|curves| LiveCurveBuild::new(&curve_id, curves)),
            curve_id,
        }
    }
}

impl LiveCurveBuild {
    /// `curve_id` as built among `curves`; none where it is not.
    fn new(curve_id: &CurveId, curves: &CapturedCurves<'_>) -> Option<Self> {
        let curve = curves.curve(curve_id)?;
        let (version, quality) = match curves.recipe(curve_id) {
            Some(record) => (record.version, record.quality),
            None => {
                let (capture, pin) = curves.captured_pin(curve_id)?;
                (pin.version, capture.quality)
            }
        };
        Some(Self {
            version,
            quality,
            time_basis: curve.recipe().time_basis,
            rates: rates(curve),
        })
    }
}

/// `curve`'s rates at each node and at every quarter of a year up to its last node, less the
/// tenors it gives no zero rate at, as before its first node where it does not extrapolate.
fn rates(curve: &BuiltCurve) -> Vec<CurveRates> {
    let Ok(domain) = curve.domain() else {
        return Vec::new();
    };
    let quarters = (1..)
        .map(|quarter| f64::from(quarter) * QUARTER_YEAR)
        .take_while(|tenor| *tenor < domain.maximum_tenor);
    let pillars = curve.diagnostics().pillars.iter().copied();
    let mut tenors: Vec<f64> = quarters
        .chain(pillars.filter(|tenor| *tenor > 0.0))
        .collect();
    tenors.sort_by(f64::total_cmp);
    tenors.dedup();
    let value = |query| curve.query(&query).ok().map(|read| read.value);
    let day_count = curve.recipe().time_basis;
    let rates = tenors.into_iter().filter_map(|tenor| {
        let point = CurvePoint::Tenor(tenor);
        Some(CurveRates {
            tenor,
            discount_factor: value(CurveQuery::DiscountFactor { point })?,
            zero_rate: value(CurveQuery::ZeroRate {
                point,
                compounding: Compounding::Continuous,
                day_count,
            })?,
            forward_rate_3m: value(CurveQuery::ForwardRate {
                start: point,
                end: CurvePoint::Tenor(tenor + QUARTER_YEAR),
                compounding: Compounding::Simple,
                day_count,
            }),
        })
    });
    rates.collect()
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use convex_curves::contracts::{build_curve_set, CurveSet};

    #[test]
    fn a_curve_that_does_not_extrapolate_is_drawn_from_its_first_node() {
        let node = |years: f64, rate: f64| {
            serde_json::json!({
                "pillar": {"Tenor": years}, "quote": {"unit": "DecimalRate", "value": rate},
            })
        };
        let recipe = serde_json::json!({
            "key": {"id": "D", "version": "v1"}, "reference_date": "2026-12-07",
            "currency": "USD", "time_basis": "Act365Fixed",
            "role": {"kind": "Discount", "collateral_currency": "USD"},
            "representation": {"ZeroRates": {"compounding": "Continuous"}},
            "interpolation": "Linear", "extrapolation": "None",
            "dependencies": [], "calibration": "Direct",
            "source": {"Nodes": [node(1.0, 0.04), node(5.0, 0.05)]},
        });
        let recipe = serde_json::from_value(recipe).unwrap();
        let built = build_curve_set(&[recipe], &CurveSet::new()).unwrap();
        let rates = rates(built.curves.by_id("D").unwrap());
        assert_eq!(rates.len(), 17, "each quarter from 1Y to 5Y");
        assert_eq!((rates[0].tenor, rates[16].tenor), (1.0, 5.0));
        assert!(rates[..16].iter().all(|at| at.forward_rate_3m.is_some()));
        assert_eq!(rates[16].forward_rate_3m, None);
    }
}
