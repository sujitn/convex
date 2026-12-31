//! Frozen-input CPU work and checked graph commit. No repository/provider reads in workers.
use super::{RuntimeError, RuntimePlan, NO_APPLICABLE_MEASURE};
use crate::{
    calendars::ResolvedCalendars,
    context::*,
    curve_replay::BuiltSnapshot,
    optional_valuation::{callables_beyond_bound, product_measures, product_model},
    snapshot::{FixingReads, ObservedFixings, SnapshotValuationResult, SnapshotValuator},
    CalculationGraph, CommitOutcome, NodeId, NodeSpec, NodeValue,
};
use convex_core::contracts::*;
use convex_ports::{
    configuration::InstrumentPin,
    runtime::{PublishedValuation, RuntimeCheckpoint},
    snapshot::{
        capture_of, InputSet, MarketSnapshot, QualityWindow, SnapshotQuality, SnapshotReferences,
    },
    TraitError,
};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    ops::Bound,
    sync::Arc,
};

/// The context of one of the plan's own pins; the snapshot must hold that revision. A
/// G-spread's read point is taken on the bond's calendar, resolved through `calendars`.
pub(super) fn context(
    plan: &RuntimePlan,
    snapshot: &MarketSnapshot,
    pin: &InstrumentPin,
    calendars: &ResolvedCalendars,
) -> Result<ValuationContext, RuntimeError> {
    let instrument = &pin.instrument_id;
    let reference = snapshot
        .reference(instrument.as_str())
        .filter(|reference| reference.record.version == pin.version)
        .ok_or(RuntimeError::RecoveryConflict)?;
    let bond = reference
        .record
        .bond
        .as_ref()
        .ok_or(RuntimeError::RecoveryConflict)?;
    // Each instrument requests only the plan measures its own model publishes, a G-spread
    // only when it is priced against a benchmark set it reads within, and a measure against
    // a configured swap only for a plain bullet whose configuration names the swap.
    let model = product_model(bond, reference.pricing_method());
    let measures: Vec<_> = plan
        .measures
        .iter()
        .filter(|measure| {
            product_measures(model).contains(&measure.as_str())
                || crate::snapshot::is_swap_measure_published(snapshot, bond, measure.as_str())
                || (measure.as_str() == crate::snapshot::G_SPREAD_MEASURE
                    && crate::level_pricing::is_g_spread_published(
                        snapshot,
                        reference,
                        calendars,
                        plan.settlement_date.date(),
                    ))
        })
        .cloned()
        .collect();
    if measures.is_empty() {
        return Err(RuntimeError::Configuration(NO_APPLICABLE_MEASURE));
    }
    let context = ValuationContext::new(ValuationContextSpec {
        snapshot_id: snapshot.id().clone(),
        generation: snapshot.content().generation,
        subject: ValuationSubject::InstrumentVersion {
            instrument_id: instrument.clone(),
            version: reference.record.version,
        },
        valuation_time: snapshot.content().as_of,
        known_at: snapshot.content().known_at,
        settlement_date: plan.settlement_date,
        configuration: ConfigurationPin {
            id: SourceId::new(&snapshot.content().configuration.config_id)
                .map_err(|_| RuntimeError::RecoveryConflict)?,
            version: Version::new(snapshot.content().configuration.version)
                .map_err(|_| RuntimeError::RecoveryConflict)?,
        },
        model_id: ModelId::new(model)
            .map_err(|_| RuntimeError::Configuration("invalid compiled model identity"))?,
        build_id: plan.build_id.clone(),
        reporting_currency: bond.currency,
        fixing_known_at: snapshot.content().known_at,
        scenario: ValuationScenario::Base,
        numerical_settings: plan.numerical_settings.clone(),
        measures,
    })?;
    context.validate_snapshot(snapshot)?;
    Ok(context)
}
/// The plan's pin for one instrument, for callers that start from an id rather than the plan.
pub(super) fn plan_pin<'a>(
    plan: &'a RuntimePlan,
    instrument: &InstrumentId,
) -> Result<&'a InstrumentPin, RuntimeError> {
    plan.assembly
        .instruments
        .iter()
        .find(|pin| pin.instrument_id == *instrument)
        .ok_or(RuntimeError::RecoveryConflict)
}
/// Build the snapshot's curves once; the activation's valuations share them.
pub(super) fn activate(
    graph: &CalculationGraph,
    plan: &RuntimePlan,
    snapshot: Arc<MarketSnapshot>,
) -> Result<Arc<BuiltSnapshot>, RuntimeError> {
    // Each context contains the complete validated manifest. No mutable compatibility roots are admitted.
    let nodes = plan
        .assembly
        .instruments
        .iter()
        .map(|pin| {
            NodeSpec::calculation(
                NodeId::BondPrice {
                    instrument_id: pin.instrument_id.clone().into(),
                },
                vec![],
            )
        })
        .collect();
    let built = Arc::new(BuiltSnapshot::build(snapshot).map_err(TraitError::from)?);
    graph
        .activate_built(nodes, &built)
        .map_err(|_| RuntimeError::Worker)?;
    Ok(built)
}
/// Bind a Live tick's snapshot, built once, and reset only the pins it values;
/// every other pin keeps its committed result.
pub(super) fn rebind(
    graph: &CalculationGraph,
    plan: &RuntimePlan,
    snapshot: Arc<MarketSnapshot>,
    selected: &[usize],
) -> Result<Arc<BuiltSnapshot>, RuntimeError> {
    let revalue: Vec<_> = selected
        .iter()
        .map(|&index| NodeId::BondPrice {
            instrument_id: plan.assembly.instruments[index]
                .instrument_id
                .clone()
                .into(),
        })
        .collect();
    let built = Arc::new(BuiltSnapshot::build(snapshot).map_err(TraitError::from)?);
    graph
        .rebind_built(&built, &revalue)
        .map_err(|_| RuntimeError::Worker)?;
    Ok(built)
}
/// What a Live tick keeps for the next one: its snapshot, what each pin reads, and
/// each pin's derived quality with the window it holds in and the fixings it read when last
/// judged, by plan index.
#[cfg_attr(test, derive(Clone))]
pub(super) struct Baseline {
    snapshot: Arc<MarketSnapshot>,
    reads: Reads,
    qualities: Vec<PinQuality>,
    windows: Vec<QualityWindow>,
    /// The fixings a floating note reads move with the cutoff, from one held fixing to
    /// another when its carry ends, or to the same one carried until later. So a pin's are
    /// compared with those it last read, not only by value.
    fixings: Vec<FixingReads>,
    /// When each pin's fixings next move by the time alone, by plan index and ordered by that
    /// time, so a tick finds the pins whose fixings moved without walking every pin.
    fixing_moves: BTreeSet<(UtcTimestamp, usize)>,
    /// The windows, by plan index, ordered by the millisecond each ends at and by the
    /// time each was judged at, so a tick finds the pins whose window it left without
    /// walking every window.
    ends: BTreeSet<(i64, usize)>,
    starts: BTreeSet<(UtcTimestamp, usize)>,
}
/// One pin's derived quality.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PinQuality {
    /// Of the inputs it is judged on.
    judged: SnapshotQuality,
    /// Of the curves it follows, which marks only what is read from them; none when it
    /// follows none.
    followed: Option<SnapshotQuality>,
}
/// What one pin's valuation reads while the frame and the pinned reference section hold:
/// its curves, from its model, the plan's measures and the configured curves, and the
/// observations of a floating note or of a plain bullet's configured swaps, which the
/// fixings it reads at each snapshot's cutoff follow from.
#[cfg_attr(test, derive(Clone))]
struct PinReads {
    /// The curves it is judged on.
    judged_curves: Vec<String>,
    /// The curves it follows ([`crate::snapshot::CurveReads`]).
    followed_curves: Vec<String>,
    observed: Option<ObservedFixings>,
}
/// What each pin's valuation reads, by plan index. With them, the plan indices sorted by
/// instrument id, so an instrument whose quotes changed finds its pin, and each pin's
/// dependents: the pins priced against it as a benchmark, whose inputs hold its quotes.
/// The section pins each rule, so the dependents are found again only when it changes, at
/// each activation.
#[cfg_attr(test, derive(Clone))]
struct Reads {
    by_pin: Vec<PinReads>,
    by_instrument: Vec<usize>,
    dependents: Vec<Vec<usize>>,
}
impl Reads {
    /// Each pin's context is built once here, so a pin that `context` refuses is refused
    /// here too.
    fn new(
        plan: &RuntimePlan,
        snapshot: &MarketSnapshot,
        valuator: &SnapshotValuator,
    ) -> Result<Self, RuntimeError> {
        let named = |curves: Vec<&str>| curves.into_iter().map(str::to_owned).collect();
        let by_pin = plan
            .assembly
            .instruments
            .iter()
            .map(|pin| {
                let ctx = context(plan, snapshot, pin, valuator.calendars())?;
                let spec = ctx.spec();
                let curves = crate::snapshot::curve_reads(snapshot, spec);
                Ok(PinReads {
                    judged_curves: named(curves.judged),
                    followed_curves: named(curves.followed),
                    observed: crate::snapshot::valued_fixings(snapshot, spec, valuator),
                })
            })
            .collect::<Result<_, RuntimeError>>()?;
        let mut reads = Self::with_pins(&plan.assembly.instruments, by_pin);
        reads.index_dependents(&plan.assembly.instruments, snapshot);
        Ok(reads)
    }
    /// `by_pin[i]` is what pin `i` reads.
    fn with_pins(pins: &[InstrumentPin], by_pin: Vec<PinReads>) -> Self {
        let mut by_instrument: Vec<usize> = (0..pins.len()).collect();
        by_instrument.sort_unstable_by(|&a, &b| {
            pins[a]
                .instrument_id
                .as_str()
                .cmp(pins[b].instrument_id.as_str())
        });
        Self {
            dependents: vec![Vec::new(); pins.len()],
            by_pin,
            by_instrument,
        }
    }
    /// `curves[i]` names the curves pin `i` reads; no pin is a floating note.
    #[cfg(test)]
    fn with_curves(pins: &[InstrumentPin], curves: Vec<Vec<String>>) -> Self {
        let by_pin = curves
            .into_iter()
            .map(|curves| PinReads {
                judged_curves: curves,
                followed_curves: Vec::new(),
                observed: None,
            })
            .collect();
        Self::with_pins(pins, by_pin)
    }
    /// Index each benchmark pin's dependents from the rules `snapshot`'s references pin, in
    /// plan order; a set's securities are distinct, so each dependent once. A benchmark
    /// the plan does not pin has none: the dependent's valuation refuses it by tenor.
    fn index_dependents(&mut self, pins: &[InstrumentPin], snapshot: &MarketSnapshot) {
        for (dependent, pin) in pins.iter().enumerate() {
            let Some(rule) = snapshot.pricing_rule(pin.instrument_id.as_str()) else {
                continue;
            };
            for security in snapshot.benchmark_securities(rule).unwrap_or_default() {
                if let Some(benchmark) = self.pin(pins, security.instrument_id.as_str()) {
                    self.dependents[benchmark].push(dependent);
                }
            }
        }
    }
    /// The plan index of `instrument`'s pin. A plan pins each instrument once and selects
    /// one quote for each pin (`RuntimePlan::validate`), and an activation keeps the plan's
    /// instruments and quote keys, so every snapshot quote names a pin.
    fn pin(&self, pins: &[InstrumentPin], instrument: &str) -> Option<usize> {
        self.by_instrument
            .binary_search_by(|&index| pins[index].instrument_id.as_str().cmp(instrument))
            .ok()
            .map(|found| self.by_instrument[found])
    }
    /// Every curve pin `index` reads, judged or followed.
    fn curves(&self, index: usize) -> Vec<&str> {
        let pin = &self.by_pin[index];
        pin.judged_curves
            .iter()
            .chain(&pin.followed_curves)
            .map(String::as_str)
            .collect()
    }
    /// Pin `index`'s quality on `snapshot`, with `fixings` the ones it reads there, and the
    /// window it holds in: a followed curve that ages leaves it as a judged input does.
    fn judge(
        &self,
        index: usize,
        instrument: &str,
        snapshot: &MarketSnapshot,
        fixings: &FixingReads,
    ) -> (PinQuality, QualityWindow) {
        fn named(curves: &[String]) -> Vec<&str> {
            curves.iter().map(String::as_str).collect()
        }
        let pin = &self.by_pin[index];
        let (judged, window) = snapshot.judge(&snapshot.inputs(
            instrument,
            &named(&pin.judged_curves),
            fixings.judged(),
        ));
        if pin.followed_curves.is_empty() {
            let followed = None;
            return (PinQuality { judged, followed }, window);
        }
        let (followed, follows) =
            snapshot.judge(&snapshot.curve_inputs(&named(&pin.followed_curves)));
        let followed = Some(followed);
        (PinQuality { judged, followed }, window.shared_with(follows))
    }
    fn fixings(&self, index: usize, snapshot: &MarketSnapshot) -> FixingReads {
        crate::snapshot::fixing_reads(snapshot, self.by_pin[index].observed.as_ref())
    }
}
impl Baseline {
    /// A frame's first tick: every pin is judged, and every pin is valued.
    fn first(
        snapshot: &Arc<MarketSnapshot>,
        pins: &[InstrumentPin],
        reads: Reads,
    ) -> Result<Self, RuntimeError> {
        if reads.by_pin.len() != pins.len() {
            return Err(RuntimeError::RecoveryConflict);
        }
        let fixings: Vec<FixingReads> = (0..pins.len())
            .map(|index| reads.fixings(index, snapshot))
            .collect();
        let (qualities, windows): (_, Vec<QualityWindow>) = pins
            .iter()
            .zip(&fixings)
            .enumerate()
            .map(|(index, (pin, fixings))| {
                reads.judge(index, pin.instrument_id.as_str(), snapshot, fixings)
            })
            .unzip();
        let fixing_moves = fixings
            .iter()
            .enumerate()
            .filter_map(|(index, fixings)| Some((fixings.moves_at?, index)))
            .collect();
        let mut baseline = Self {
            snapshot: snapshot.clone(),
            reads,
            qualities,
            windows: Vec::new(),
            fixings,
            fixing_moves,
            ends: BTreeSet::new(),
            starts: BTreeSet::new(),
        };
        for window in windows {
            baseline.index(baseline.windows.len(), &window);
            baseline.windows.push(window);
        }
        Ok(baseline)
    }
    /// Order pin `index`'s `window` by its end and by when it was judged.
    fn index(&mut self, index: usize, window: &QualityWindow) {
        if let Some(until) = window.until_ms() {
            self.ends.insert((until, index));
        }
        self.starts.insert((window.judged_at(), index));
    }
    /// Give pin `index` its new `window`, ordered in place of its last one.
    fn set_window(&mut self, index: usize, window: QualityWindow) -> Result<(), RuntimeError> {
        let last = self
            .windows
            .get_mut(index)
            .ok_or(RuntimeError::RecoveryConflict)?;
        if *last == window {
            return Ok(());
        }
        let last = std::mem::replace(last, window);
        if let Some(until) = last.until_ms() {
            self.ends.remove(&(until, index));
        }
        self.starts.remove(&(last.judged_at(), index));
        self.index(index, &window);
        Ok(())
    }
    /// Give pin `index` the fixings it now reads, ordered by when they next move
    /// in place of its last.
    fn set_fixings(&mut self, index: usize, fixings: FixingReads) -> Result<(), RuntimeError> {
        let last = self
            .fixings
            .get_mut(index)
            .ok_or(RuntimeError::RecoveryConflict)?;
        if last.moves_at != fixings.moves_at {
            if let Some(at) = last.moves_at {
                self.fixing_moves.remove(&(at, index));
            }
            if let Some(at) = fixings.moves_at {
                self.fixing_moves.insert((at, index));
            }
        }
        *last = fixings;
        Ok(())
    }
    /// The pins whose window `snapshot`'s time has left, as `MarketSnapshot::within` judges
    /// it: their window ends by that millisecond, or was judged after it. Each is named
    /// once, by plan index.
    fn left(&self, snapshot: &MarketSnapshot) -> BTreeSet<usize> {
        let now = snapshot.quality_time();
        let ended = self
            .ends
            .range(..=(now.datetime().timestamp_millis(), usize::MAX))
            .map(|&(_, index)| index);
        let later = self
            .starts
            .range((Bound::Excluded((now, usize::MAX)), Bound::Unbounded))
            .map(|&(_, index)| index);
        ended
            .chain(later)
            .filter(|&index| {
                self.windows
                    .get(index)
                    .is_none_or(|window| !snapshot.within(window))
            })
            .collect()
    }
    /// When the inputs next change by themselves: a quote, a level override or a curve ages, a
    /// fixing read moves, or a configuration override expires. What has aged changes no further, so
    /// it is not waited for again. `None` when time alone changes nothing.
    pub(super) fn next_change(&self) -> Option<UtcTimestamp> {
        // A window ends in the millisecond its quality may turn, and has turned by the next.
        let turned_by = self
            .ends
            .first()
            .and_then(|&(until, _)| timestamp(until.saturating_add(1)));
        let next_fixing_move = self.fixing_moves.first().map(|&(at, _)| at);
        let capture = self.snapshot.content().configuration_capture.iter();
        let overrides_expire_at = capture
            .flat_map(|capture| &capture.applied_overrides)
            .map(|applied| applied.expires_at);
        turned_by
            .into_iter()
            .chain(next_fixing_move)
            .chain(overrides_expire_at)
            .min()
    }
    /// The pins whose fixings moved by `snapshot`'s cutoff, by plan index.
    fn fixings_moved(&self, snapshot: &MarketSnapshot) -> BTreeSet<usize> {
        self.fixing_moves
            .range(..=(snapshot.content().known_at, usize::MAX))
            .map(|&(_, index)| index)
            .collect()
    }
    /// Move to `snapshot`, which shares this baseline's frame, and select the pins
    /// it values. With `listed`, the instruments whose quotes changed by
    /// [`MarketSnapshot::changed_quotes`], only their pins, the pins whose quality window
    /// the snapshot's time has left and the pins whose fixings moved by its cutoff are judged.
    /// Without it, every pin is. A new reference section judges every pin. A judged pin is
    /// valued when its inputs, its quality, the fixings it reads or the time they next move,
    /// when its result expires, differ, or when it is a callable that moved across the HW1F
    /// bound ([`moved_across_callable_bound`]). It keeps the new quality, window and fixings.
    /// `check` runs on every judged pin first. Returns the pins to value, by plan index in
    /// plan order.
    fn advance(
        &mut self,
        snapshot: &Arc<MarketSnapshot>,
        pins: &[InstrumentPin],
        listed: Option<Vec<&str>>,
        check: impl Fn(usize) -> Result<(), RuntimeError>,
    ) -> Result<Vec<usize>, RuntimeError> {
        let count = pins.len();
        if self.reads.by_pin.len() != count
            || self.qualities.len() != count
            || self.windows.len() != count
            || self.fixings.len() != count
        {
            return Err(RuntimeError::RecoveryConflict);
        }
        let (previous, now) = (
            &self.snapshot.content().references,
            &snapshot.content().references,
        );
        let same_section = previous.ptr_eq(now);
        let moved = if same_section {
            BTreeSet::new()
        } else {
            moved_across_callable_bound(pins, previous, now)
        };
        // In plan order: every pin, or the listed ones and those whose window was left or
        // whose fixings moved.
        let judged: Vec<usize> = match listed.filter(|_| same_section) {
            None => (0..count).collect(),
            Some(instruments) => {
                let mut judge = self.left(snapshot);
                // Every test build checks the ordered windows against every window.
                debug_assert!(self
                    .windows
                    .iter()
                    .enumerate()
                    .filter(|(_, window)| !snapshot.within(window))
                    .map(|(index, _)| index)
                    .eq(judge.iter().copied()));
                judge.extend(self.fixings_moved(snapshot));
                for instrument in instruments {
                    let pin = self
                        .reads
                        .pin(pins, instrument)
                        .ok_or(RuntimeError::RecoveryConflict)?;
                    judge.insert(pin);
                    // A benchmark's quotes are its dependents' inputs too.
                    judge.extend(self.reads.dependents[pin].iter().copied());
                }
                judge.into_iter().collect()
            }
        };
        let mut valued = Vec::new();
        for index in judged {
            let pin = pins.get(index).ok_or(RuntimeError::RecoveryConflict)?;
            check(index)?;
            let instrument = pin.instrument_id.as_str();
            let curves = self.reads.curves(index);
            let fixings = self.reads.fixings(index, snapshot);
            let (quality, window) = self.reads.judge(index, instrument, snapshot, &fixings);
            if self.qualities[index] != quality
                || moved.contains(&index)
                || self.fixings[index] != fixings
                || !snapshot.same_inputs(&self.snapshot, instrument, &curves, fixings.keys())
            {
                valued.push(index);
            }
            self.qualities[index] = quality;
            self.set_fixings(index, fixings)?;
            self.set_window(index, window)?;
        }
        self.snapshot = snapshot.clone();
        Ok(valued)
    }
}
/// The pins a Live tick values, by plan index, and the baseline for the next tick.
/// Without a baseline, or when the frame changed, every pin is valued. With one,
/// a pin is valued when its own inputs or its derived quality differ; quality depends on
/// time, so a quote that ages out counts. Only the pins whose quotes changed, or whose
/// quality window the snapshot's time has left, are judged, unless something else a
/// valuation reads changed; then every pin is. `results[i]` must be pin `i`'s
/// record. The baseline's reads are reused while the frame and the reference section
/// hold. An error ends the runtime, so the baseline is taken, not borrowed.
pub(super) fn changed(
    plan: &RuntimePlan,
    snapshot: &Arc<MarketSnapshot>,
    baseline: Option<Baseline>,
    results: &[Arc<PublishedValuation>],
    valuator: &SnapshotValuator,
) -> Result<(Vec<usize>, Baseline), RuntimeError> {
    let pins = &plan.assembly.instruments;
    let Some(mut baseline) = baseline.filter(|baseline| snapshot.same_frame(&baseline.snapshot))
    else {
        let baseline = Baseline::first(snapshot, pins, Reads::new(plan, snapshot, valuator)?)?;
        return Ok(((0..pins.len()).collect(), baseline));
    };
    if results.len() != pins.len() {
        return Err(RuntimeError::RecoveryConflict);
    }
    let references = &baseline.snapshot.content().references;
    if !references.ptr_eq(&snapshot.content().references) {
        baseline.reads = Reads::new(plan, snapshot, valuator)?;
    }
    let listed = snapshot.changed_quotes(&baseline.snapshot);
    let selected = baseline.advance(snapshot, pins, listed, |index| {
        let pin = &pins[index];
        if subject_key(&results[index].result.provenance().subject)
            == Some((pin.instrument_id.as_str(), pin.version.get()))
        {
            Ok(())
        } else {
            Err(RuntimeError::RecoveryConflict)
        }
    })?;
    Ok((selected, baseline))
}
/// The pins, by plan index, of the callables that moved across the HW1F bound from the
/// `previous` reference section to `now`. Whether a callable is beyond the bound turns on
/// the other callables' terms and rules too, so one that moved is valued though its own
/// inputs held.
fn moved_across_callable_bound(
    pins: &[InstrumentPin],
    previous: &SnapshotReferences,
    now: &SnapshotReferences,
) -> BTreeSet<usize> {
    let before: BTreeSet<&str> = callables_beyond_bound(previous).collect();
    let after: BTreeSet<&str> = callables_beyond_bound(now).collect();
    pins.iter()
        .enumerate()
        .filter(|(_, pin)| {
            let id = pin.instrument_id.as_str();
            before.contains(id) != after.contains(id)
        })
        .map(|(index, _)| index)
        .collect()
}
fn failed(
    context: &ValuationContext,
    snapshot: &MarketSnapshot,
    request: RequestId,
    calculated: UtcTimestamp,
    quality: DataQuality,
    code: ErrorCode,
    reason: &'static str,
) -> Result<SnapshotValuationResult, RuntimeError> {
    let spec = context.spec();
    let errors = spec
        .measures
        .iter()
        .map(|measure| {
            StructuredError::new(code, Some(measure.as_str().to_string()), reason, false)
        })
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| RuntimeError::Worker)?;
    let ValuationSubject::InstrumentVersion { instrument_id, .. } = &spec.subject else {
        return Err(RuntimeError::RecoveryConflict);
    };
    let reference = snapshot
        .reference(instrument_id.as_str())
        .ok_or(RuntimeError::RecoveryConflict)?;
    let input_versions =
        crate::snapshot::consumed_versions(snapshot, reference, Default::default())?;
    let envelope = ResultEnvelope::new(
        request,
        ResultStatus::Failed,
        quality,
        BTreeMap::new(),
        errors,
        Provenance {
            subject: spec.subject.clone(),
            snapshot_id: spec.snapshot_id.clone(),
            configuration_version: spec.configuration.version,
            valuation_time: spec.valuation_time,
            known_at: spec.known_at,
            calculated_at: calculated,
            model_version: spec.model_id.clone(),
            build_id: spec.build_id.clone(),
            input_versions,
        },
    )
    .map_err(|_| RuntimeError::Worker)?;
    Ok(SnapshotValuationResult::new(
        context.clone(),
        envelope,
        None,
    )?)
}
const UNAVAILABLE: &str =
    "Required runtime inputs or valuation are unavailable; no value substituted";
fn quality_error(quality: &SnapshotQuality) -> ErrorCode {
    quality
        .issues
        .first()
        .map_or(ErrorCode::MissingMarketData, |issue| {
            crate::snapshot::issue_code(issue.reason)
        })
}
/// `Valid`, or `Demo` in an explicit demonstration composition.
pub(crate) fn accepted(quality: DataQuality, demo: bool) -> bool {
    quality == DataQuality::Valid || (demo && quality == DataQuality::Demo)
}
/// What one valuation reads: the activation's snapshot, verified and built once, or a
/// supplied snapshot whose curves are built only on a cache miss.
#[derive(Clone, Copy)]
pub(super) enum Input<'a> {
    Built(&'a BuiltSnapshot),
    Supplied(&'a MarketSnapshot),
}
/// Value `context` on `input`, with `observed` the fixings it observes
/// ([`crate::snapshot::valued_fixings`]).
pub(super) fn value(
    valuator: &SnapshotValuator,
    input: Input<'_>,
    context: &ValuationContext,
    observed: Option<&ObservedFixings>,
    request: RequestId,
    calculated: UtcTimestamp,
    demo: bool,
) -> Result<SnapshotValuationResult, RuntimeError> {
    let snapshot = match input {
        Input::Built(built) => built.snapshot().as_ref(),
        Input::Supplied(snapshot) => snapshot,
    };
    context.validate_snapshot(snapshot)?;
    if calculated < context.spec().valuation_time
        || calculated < context.spec().known_at
        || !crate::optional_valuation::PRODUCT_MODELS.contains(&context.spec().model_id.as_str())
        || context.spec().numerical_settings.policy_id.as_str()
            != crate::snapshot::BOND_NUMERICAL_POLICY
        || context.spec().scenario != ValuationScenario::Base
    {
        return Err(RuntimeError::Configuration(
            "unsupported context/time/model policy",
        ));
    }
    // Each instrument is judged only on the inputs its own valuation reads. A refusal that
    // holds whatever the market data is reported ahead of them.
    let quality = crate::snapshot::valuation_quality(snapshot, context.spec(), observed)?;
    if let Some((code, reason)) = crate::snapshot::valuation_refusal(snapshot, context.spec()) {
        failed(
            context,
            snapshot,
            request,
            calculated,
            quality.quality,
            code,
            reason,
        )
    } else if !accepted(quality.quality, demo) {
        let code = quality_error(&quality);
        failed(
            context,
            snapshot,
            request,
            calculated,
            quality.quality,
            code,
            UNAVAILABLE,
        )
    } else {
        let valued = match input {
            Input::Built(built) => valuator.value_built_judged(
                built,
                context,
                request.clone(),
                calculated,
                quality.quality,
                demo,
            ),
            Input::Supplied(snapshot) => {
                valuator.value_composed(snapshot, context, request.clone(), calculated, demo)
            }
        };
        match valued {
            Ok(result) => Ok(result),
            Err(error) => failed(
                context,
                snapshot,
                request,
                calculated,
                quality.quality,
                match error {
                    TraitError::Unsupported(_) => ErrorCode::UnsupportedConvention,
                    TraitError::Conflict(_) => ErrorCode::VersionConflict,
                    _ => ErrorCode::InvalidInput,
                },
                UNAVAILABLE,
            ),
        }
    }
}
/// Value the `selected` pins (plan indices, ascending) and return their records in that
/// order. A Live tick selects only the pins whose inputs changed.
#[allow(clippy::too_many_arguments)]
pub(super) async fn calculate(
    graph: &Arc<CalculationGraph>,
    valuator: &Arc<SnapshotValuator>,
    plan: &RuntimePlan,
    built: Arc<BuiltSnapshot>,
    checkpoint: &RuntimeCheckpoint,
    selected: &[usize],
    concurrency: usize,
    demo: bool,
    clock: &dyn super::RuntimeClock,
) -> Result<Vec<Arc<PublishedValuation>>, RuntimeError> {
    let snapshot = built.snapshot();
    checkpoint
        .result_revision
        .checked_add(selected.len() as u64)
        .ok_or(RuntimeError::CapacityExceeded)?;
    let live = plan.mode == super::RuntimeMode::Live;
    let pins = &plan.assembly.instruments;
    // At most `concurrency` blocking jobs run at once. Each joined job is committed and
    // the next prepared at once, so no job waits for a slower one. Tickets stay
    // here by position in `selected`, so a panicked job's attempt is still cancelled.
    let mut tickets = Vec::with_capacity(selected.len());
    let mut valued = vec![None; selected.len()];
    let mut jobs = tokio::task::JoinSet::new();
    let mut failure = None;
    loop {
        while failure.is_none() && jobs.len() < concurrency && tickets.len() < selected.len() {
            let index = tickets.len();
            let preparation = (|| {
                let pin = pins.get(selected[index]).ok_or(RuntimeError::Worker)?;
                let ctx = context(plan, snapshot, pin, valuator.calendars())?;
                let request = RequestId::new(format!(
                    "valuation-{}-{}",
                    ctx.cache_key(),
                    checkpoint.generation.get()
                ))
                .map_err(|_| RuntimeError::Worker)?;
                let calculated = UtcTimestamp::from_datetime(clock.now())
                    .map_err(|_| RuntimeError::Worker)?
                    .max(snapshot.content().as_of)
                    .max(snapshot.content().known_at);
                let node = NodeId::BondPrice {
                    instrument_id: pin.instrument_id.clone().into(),
                };
                let ticket = graph
                    .begin_valuation(&node, ctx.clone())
                    .map_err(|_| RuntimeError::Worker)?;
                Ok::<_, RuntimeError>((ticket, ctx, request, calculated))
            })();
            let (ticket, ctx, request, calculated) = match preparation {
                Ok(prepared) => prepared,
                Err(error) => {
                    failure = Some(error);
                    break;
                }
            };
            tickets.push(Some(ticket));
            let valuator = valuator.clone();
            let built = built.clone();
            jobs.spawn_blocking(move || {
                let started = std::time::Instant::now();
                let snapshot = built.snapshot();
                let observed = crate::snapshot::valued_fixings(snapshot, ctx.spec(), &valuator);
                let result = value(
                    &valuator,
                    Input::Built(&built),
                    &ctx,
                    observed.as_ref(),
                    request,
                    calculated,
                    demo,
                );
                crate::telemetry::observe(crate::telemetry::VALUATION_SECONDS, started);
                let result = result.and_then(|result| {
                    let until = if live {
                        live_expiry(snapshot, &ctx, observed.as_ref())?
                    } else {
                        None
                    };
                    Ok((result, until))
                });
                (index, result)
            });
        }
        // Never return with a job unjoined, including on panic or commit failure.
        let Some(joined) = jobs.join_next().await else {
            break;
        };
        let Ok((index, result)) = joined else {
            failure.get_or_insert(RuntimeError::Worker);
            continue;
        };
        let Some(ticket) = tickets.get_mut(index).and_then(Option::take) else {
            failure.get_or_insert(RuntimeError::Worker);
            continue;
        };
        match result {
            Ok((result, until)) => {
                // The graph and the published record share one result.
                let result = Arc::new(result);
                let committed =
                    graph.commit_result(&ticket, Ok(NodeValue::Valuation(result.clone())));
                if matches!(committed, Ok(CommitOutcome::Committed { .. })) {
                    valued[index] = Some((result, until));
                } else {
                    graph.cancel_attempt(&ticket);
                    failure.get_or_insert(RuntimeError::Worker);
                }
            }
            Err(error) => {
                graph.cancel_attempt(&ticket);
                failure.get_or_insert(error);
            }
        }
    }
    // Only a panicked job leaves its ticket here.
    for ticket in tickets.iter().flatten() {
        graph.cancel_attempt(ticket);
    }
    if let Some(error) = failure {
        return Err(error);
    }
    // Revisions follow plan order, never completion order.
    let mut produced = Vec::with_capacity(selected.len());
    let mut revision = checkpoint.result_revision;
    let mut prior = None;
    for valued in valued {
        let (result, live_valid_until) = valued.ok_or(RuntimeError::Worker)?;
        revision = revision
            .checked_add(1)
            .ok_or(RuntimeError::CapacityExceeded)?;
        let last_good = if result.envelope().status() == ResultStatus::Complete
            && accepted(result.envelope().quality(), demo)
        {
            Some(result.envelope().clone())
        } else {
            subject_key(&result.envelope().provenance().subject)
                .and_then(|key| {
                    prior
                        .get_or_insert_with(|| by_subject(&checkpoint.results))
                        .get(&key)
                        .copied()
                })
                .and_then(|r| r.last_good.clone())
        };
        let retained_quality = last_good.as_ref().map(|good| {
            if good == result.envelope() {
                good.quality()
            } else {
                DataQuality::Stale
            }
        });
        produced.push(Arc::new(PublishedValuation {
            runtime_id: plan.runtime_id.clone(),
            revision,
            generation: checkpoint.generation,
            context_key: result.cache_key().into(),
            live_valid_until,
            result: result.envelope().clone(),
            quote_input: result.quote_input().cloned(),
            last_good,
            retained_quality,
        }));
    }
    Ok(produced)
}
/// Prior results by valued instrument revision, built at most once per tick.
fn by_subject(results: &[Arc<PublishedValuation>]) -> HashMap<(&str, u64), &PublishedValuation> {
    let mut index = HashMap::with_capacity(results.len());
    for record in results {
        if let Some(key) = subject_key(&record.result.provenance().subject) {
            index.entry(key).or_insert(record.as_ref());
        }
    }
    index
}
fn subject_key(subject: &ValuationSubject) -> Option<(&str, u64)> {
    match subject {
        ValuationSubject::InstrumentVersion {
            instrument_id,
            version,
        } => Some((instrument_id.as_str(), version.get())),
        _ => None,
    }
}
pub(super) fn restore_results(
    graph: &CalculationGraph,
    plan: &RuntimePlan,
    snapshot: &MarketSnapshot,
    records: &[Arc<PublishedValuation>],
    calendars: &ResolvedCalendars,
) -> Result<(), RuntimeError> {
    // Indexed once, so a restart is linear in the pins. Each pin owns exactly one
    // record: one record per subject, and as many records as pins.
    let index = by_subject(records);
    if records.len() != plan.assembly.instruments.len() || index.len() != records.len() {
        return Err(RuntimeError::RecoveryConflict);
    }
    for pin in &plan.assembly.instruments {
        let ctx = context(plan, snapshot, pin, calendars)?;
        let record = index
            .get(&(pin.instrument_id.as_str(), pin.version.get()))
            .ok_or(RuntimeError::RecoveryConflict)?;
        if record.generation != snapshot.content().generation
            || record.context_key != ctx.cache_key()
        {
            return Err(RuntimeError::RecoveryConflict);
        }
        let result = SnapshotValuationResult::new(
            ctx.clone(),
            record.result.clone(),
            record.quote_input.clone(),
        )?;
        let node = NodeId::BondPrice {
            instrument_id: pin.instrument_id.clone().into(),
        };
        let ticket = graph
            .begin_valuation(&node, ctx)
            .map_err(|_| RuntimeError::Worker)?;
        if !matches!(
            graph.commit_result(&ticket, Ok(NodeValue::Valuation(Arc::new(result)))),
            Ok(CommitOutcome::Committed { .. })
        ) {
            return Err(RuntimeError::RecoveryConflict);
        }
    }
    Ok(())
}

/// The instant `ms` milliseconds after the Unix epoch, or `None` past the last one a
/// timestamp holds.
fn timestamp(ms: i64) -> Option<UtcTimestamp> {
    chrono::DateTime::from_timestamp_millis(ms).and_then(|at| UtcTimestamp::from_datetime(at).ok())
}

/// When a Live record of `context` valued on `snapshot` expires: when its own instrument's
/// inputs stop being fresh ([`expiry`]), when the quality of the curves it follows may turn,
/// or when the fixings its note or a configured swap reads move. A curve it follows that is
/// stale already has no turn left, so what was valued without it does not expire for it.
fn live_expiry(
    snapshot: &MarketSnapshot,
    context: &ValuationContext,
    observed: Option<&ObservedFixings>,
) -> Result<Option<UtcTimestamp>, RuntimeError> {
    let fixings = crate::snapshot::fixing_reads(snapshot, observed);
    let inputs = crate::snapshot::valuation_inputs(snapshot, context.spec(), fixings.judged())?;
    let followed = crate::snapshot::curve_reads(snapshot, context.spec()).followed;
    let (_, follows) = snapshot.judge(&snapshot.curve_inputs(&followed));
    let turns_at = follows.until_ms().and_then(timestamp);
    Ok(expiry(snapshot, &inputs)?
        .into_iter()
        .chain(fixings.moves_at)
        .chain(turns_at)
        .min())
}

/// When one instrument's inputs stop being fresh: its quote fields, the overrides on its
/// quote keys, and the curves or captures it reads.
pub(super) fn expiry(
    snapshot: &MarketSnapshot,
    inputs: &InputSet<'_>,
) -> Result<Option<UtcTimestamp>, RuntimeError> {
    let content = snapshot.content();
    let after = |time: UtcTimestamp, max_age_ms: i64| {
        let deadline = time
            .datetime()
            .checked_add_signed(chrono::Duration::milliseconds(max_age_ms))
            .ok_or(RuntimeError::Configuration("curve deadline overflow"))?;
        UtcTimestamp::from_datetime(deadline)
            .map_err(|_| RuntimeError::Configuration("curve deadline overflow"))
    };
    let mut deadlines = Vec::new();
    if let Some(capture) = &content.configuration_capture {
        deadlines.extend(
            capture
                .applied_overrides
                .iter()
                .filter(|o| inputs.quotes().any(|q| q.requirement.key == o.scope))
                .map(|o| o.expires_at),
        );
    }
    for &id in inputs.curves() {
        if let Some(curve) = content.curves.iter().find(|c| &c.curve_id == id) {
            deadlines.push(after(curve.source_time, curve.max_age_ms)?);
        } else if let Some(curve) = content.curve_recipes.iter().find(|c| &c.curve_id == id) {
            deadlines.push(after(curve.source_time, curve.max_age_ms)?);
        } else if let Some(capture) = capture_of(&content.calibrations, id.as_str()) {
            deadlines.push(after(capture.source_time, capture.max_age_ms)?);
        }
    }
    for quote in inputs.quotes() {
        if let Some(applied) = &quote.market_override {
            deadlines.push(applied.expires_at);
        } else if let Some(image) = &quote.image {
            for field in &quote.requirement.fields {
                if let Some(value) = image.fields.get(field) {
                    let ages_at = value
                        .source_time_ms
                        .min(value.receive_time_ms)
                        .checked_add(quote.requirement.max_age_ms)
                        .and_then(timestamp)
                        .ok_or(RuntimeError::Configuration("quote deadline overflow"))?;
                    deadlines.push(ages_at);
                }
            }
        }
    }
    Ok(deadlines.into_iter().min())
}
pub(super) fn restore_good(
    graph: &CalculationGraph,
    plan: &RuntimePlan,
    snapshot: &MarketSnapshot,
    envelope: &ResultEnvelope,
    calendars: &ResolvedCalendars,
) -> Result<(), RuntimeError> {
    let ValuationSubject::InstrumentVersion { instrument_id, .. } = &envelope.provenance().subject
    else {
        return Err(RuntimeError::RecoveryConflict);
    };
    let ctx = context(plan, snapshot, plan_pin(plan, instrument_id)?, calendars)?;
    let node = NodeId::BondPrice {
        instrument_id: instrument_id.clone().into(),
    };
    // The last good result is kept as an envelope alone, so it carries no quote.
    let result = SnapshotValuationResult::new(ctx.clone(), envelope.clone(), None)?;
    if envelope.status() != ResultStatus::Complete || envelope.quality() != DataQuality::Valid {
        return Err(RuntimeError::RecoveryConflict);
    }
    let ticket = graph
        .begin_valuation(&node, ctx)
        .map_err(|_| RuntimeError::RecoveryConflict)?;
    if !matches!(
        graph.commit_result(&ticket, Ok(NodeValue::Valuation(Arc::new(result)))),
        Ok(CommitOutcome::Committed { .. })
    ) {
        return Err(RuntimeError::RecoveryConflict);
    }
    Ok(())
}
pub(super) fn lost_record(
    prior: &PublishedValuation,
    revision: u64,
    now: UtcTimestamp,
) -> Result<PublishedValuation, RuntimeError> {
    let errors = prior
        .result
        .results()
        .keys()
        .map(|m| m.as_str().to_string())
        .chain(
            prior
                .result
                .errors()
                .iter()
                .filter_map(|e| e.field().map(str::to_string)),
        )
        .map(|field| {
            StructuredError::new(
                ErrorCode::DataGap,
                Some(field),
                "Delivery continuity lost; last good is stale and requires a new verified image",
                true,
            )
        })
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| RuntimeError::Worker)?;
    let mut provenance = prior.result.provenance().clone();
    provenance.calculated_at = now.max(provenance.calculated_at);
    let result = ResultEnvelope::new(
        prior.result.request_id().clone(),
        ResultStatus::Failed,
        DataQuality::Stale,
        BTreeMap::new(),
        errors,
        provenance,
    )
    .map_err(|_| RuntimeError::Worker)?;
    Ok(PublishedValuation {
        revision,
        result,
        quote_input: None,
        retained_quality: prior.last_good.as_ref().map(|_| DataQuality::Stale),
        ..prior.clone()
    })
}

// The ports suites' snapshot fixtures, which load the reference terms the crate's own
// tests load too.
#[cfg(test)]
#[allow(clippy::duplicate_mod)]
#[path = "../../../convex-ports/tests/support/snapshot_fixtures.rs"]
mod fixture;

#[cfg(test)]
mod tests {
    use super::*;
    use convex_ports::snapshot::{
        SnapshotContent, SnapshotCurveRecipe, SnapshotFixing, SnapshotQuote, SnapshotReferences,
    };

    /// The fixture's day, `ms` milliseconds and `nanos` nanoseconds after its 15:00 as-of.
    fn after_as_of(ms: i64, nanos: i64) -> UtcTimestamp {
        let total = (15 * 3_600_000 + ms) * 1_000_000 + nanos;
        let (seconds, nanos) = (total / 1_000_000_000, total % 1_000_000_000);
        UtcTimestamp::parse(&format!(
            "2026-10-02T{:02}:{:02}:{:02}.{nanos:09}Z",
            seconds / 3_600,
            seconds / 60 % 60,
            seconds % 60
        ))
        .unwrap()
    }

    /// One quote observed again at `ms` after the as-of.
    fn observe(quote: &mut SnapshotQuote, ms: i64) {
        let at = after_as_of(ms, 0).datetime().timestamp_millis();
        let image = quote.image.as_mut().unwrap();
        image.watermark.sequence += 1;
        image.watermark.source_time_ms = at;
        image.watermark.receive_time_ms = at;
        quote.delivery_watermark = Some(image.watermark.clone());
        for field in image.fields.values_mut() {
            field.source_time_ms = at;
            field.receive_time_ms = at;
            field.sequence = image.watermark.sequence;
        }
    }

    /// Under a new reference section a Live tick values each callable that moved across
    /// the HW1F bound, the ninth on trees by instrument id, as well as each pin whose own
    /// inputs changed: a callable moves when its own rule ends, and when another's does.
    /// A callable quoted by price is on its workouts and not counted, nor is one whose rule
    /// no longer applies. The plan's order is not the snapshot's.
    #[test]
    fn a_callable_that_moves_across_the_bound_is_valued_though_its_own_inputs_held() {
        let bound = crate::optional_valuation::MAX_RUNTIME_CALLABLES;
        let mut content = fixture::content();
        for index in 0..=bound {
            fixture::add_bond(&mut content, &format!("CALLABLE-{index}"), 0);
        }
        for reference in content.references.make_mut().iter_mut().skip(1) {
            reference.record.bond = reference.record.bond.take().map(|bond| {
                crate::products::callable(bond, convex_ports::reference_master::CallStyle::Bermudan)
            });
        }
        let pins = reversed_pins(&content);
        // The section with the listed callables, after BOND-001, quoted by price.
        let priced = |content: &SnapshotContent, callables: &[usize]| {
            let mut content = content.clone();
            let references = content.references.make_mut().iter_mut().skip(1);
            for (index, reference) in references.enumerate() {
                reference.pricing_rule = callables.contains(&index).then(|| {
                    convex_ports::level_pricing::ResolvedPricingRule {
                        method: convex_ports::level_pricing::PricingMethod::Price {},
                        benchmark_set_id: None,
                        ..spread_rule()
                    }
                });
            }
            Arc::new(MarketSnapshot::new(content).unwrap())
        };
        let first = priced(&content, &[bound]);
        let reads = Reads::with_curves(&pins, vec![vec![]; pins.len()]);
        let mut baseline = Baseline::first(&first, &pins, reads).unwrap();
        let mut tick = |callables: &[usize]| {
            let snapshot = priced(baseline.snapshot.content(), callables);
            let listed = snapshot.changed_quotes(&baseline.snapshot);
            baseline
                .advance(&snapshot, &pins, listed, |_| Ok(()))
                .unwrap()
                .iter()
                .map(|&index| pins[index].instrument_id.as_str().to_owned())
                .collect::<Vec<_>>()
        };
        let ninth = format!("CALLABLE-{bound}");
        // Its price rule ended, the ninth is on trees, beyond the bound.
        assert_eq!(tick(&[]), [ninth.as_str()]);
        // Quoted by price again, the ninth is on its workouts.
        assert_eq!(tick(&[bound]), [ninth.as_str()]);
        // CALLABLE-2's rule starts and the ninth's ends: both are valued for their own
        // rules, and nothing is beyond the bound.
        assert_eq!(tick(&[2]), [ninth.as_str(), "CALLABLE-2"]);
        // CALLABLE-2's rule ends: the ninth moves beyond the bound, though its own
        // reference is the same.
        assert_eq!(tick(&[]), [ninth.as_str(), "CALLABLE-2"]);
        // A copy of the same section moves nothing.
        assert!(tick(&[]).is_empty());
        // A callable whose rule no longer applies fails before a tree runs, so it is not
        // counted: with all nine on trees, CALLABLE-2 under a Z-spread rule leaves the ninth
        // within the bound.
        let mut misapplied = priced(&content, &[]).content().clone();
        misapplied.references.make_mut()[3].pricing_rule =
            Some(convex_ports::level_pricing::ResolvedPricingRule {
                method: convex_ports::level_pricing::PricingMethod::ZSpread {},
                benchmark_set_id: None,
                ..spread_rule()
            });
        let misapplied = MarketSnapshot::new(misapplied).unwrap();
        let references = &misapplied.content().references;
        assert!(references[3].is_rule_misapplied());
        assert!(callables_beyond_bound(references).next().is_none());
    }

    /// A pin for each of `content`'s references, in the reverse of the snapshot's order.
    fn reversed_pins(content: &SnapshotContent) -> Vec<InstrumentPin> {
        let mut pins: Vec<InstrumentPin> = content
            .references
            .iter()
            .map(|reference| InstrumentPin {
                instrument_id: InstrumentId::new(reference.record.instrument_id.as_str()).unwrap(),
                version: reference.record.version,
            })
            .collect();
        pins.reverse();
        pins
    }

    /// A rule quoting its bond as a spread over the 2-year of the `UST-OTR` set.
    fn spread_rule() -> convex_ports::level_pricing::ResolvedPricingRule {
        convex_ports::level_pricing::ResolvedPricingRule {
            version: fixture::version(1),
            recorded_at: fixture::time("2025-01-01T00:00:00Z"),
            method: convex_ports::level_pricing::PricingMethod::BenchmarkSpread {
                tenor: "2Y".into(),
            },
            benchmark_set_id: Some(ReferenceDataId::new("UST-OTR").unwrap()),
            tenor_basis: Default::default(),
        }
    }

    /// The `UST-OTR` set, holding `benchmark` at version 1 as its 2-year.
    fn set_of(benchmark: &str) -> convex_ports::level_pricing::ResolvedBenchmarkSet {
        serde_json::from_value(serde_json::json!({
            "benchmark_set_id": "UST-OTR",
            "version": 1,
            "recorded_at": "2025-01-01T00:00:00Z",
            "securities": [{"tenor": "2Y", "instrument_id": benchmark, "version": 1}],
        }))
        .unwrap()
    }

    /// A Live tick that judges only the pins whose quotes changed, their dependents and
    /// the pins whose quality window it left values exactly the pins that judging every
    /// pin values, with the same qualities. Covered: no change, a quote, a quote's age
    /// reaching its limit and passing it, a curve's age passing its limit, a benchmark's
    /// quote and its age, a fixing, a copied and a changed reference section, and a time
    /// before the last tick's. The plan's order is not the snapshot's.
    #[test]
    fn a_tick_that_judges_only_the_changed_pins_values_what_judging_every_pin_does() {
        let mut content = fixture::content();
        fixture::add_bond(&mut content, "BOND-002", 2_000);
        fixture::add_bond(&mut content, "BOND-003", 0);
        // BOND-001 is quoted as a spread over BOND-002.
        content.references.make_mut()[0].pricing_rule = Some(spread_rule());
        content.benchmark_sets = vec![set_of("BOND-002")].into();
        // BOND-001 reads the curve, 5 s old; each age limit is 10 s.
        let curve_time = fixture::time("2026-10-02T14:59:55Z");
        content.curves[0].source_time = curve_time;
        content.curves[0].recorded_at = curve_time;
        let pins = reversed_pins(&content);
        let curves = pins
            .iter()
            .map(|pin| match pin.instrument_id.as_str() {
                "BOND-001" => vec!["USD-FIXTURE".to_owned()],
                _ => vec![],
            })
            .collect();
        let mut reads = Reads::with_curves(&pins, curves);
        let first = Arc::new(MarketSnapshot::new(content).unwrap());
        reads.index_dependents(&pins, &first);
        let mut baseline = Baseline::first(&first, &pins, reads).unwrap();
        let mut generation = 1;
        let mut tick = |ms: i64, nanos: i64, change: &dyn Fn(&mut SnapshotContent)| {
            let mut content = baseline.snapshot.content().clone();
            generation += 1;
            content.generation = fixture::version(generation);
            content.as_of = after_as_of(ms, nanos);
            content.known_at = content.as_of;
            change(&mut content);
            let snapshot = Arc::new(MarketSnapshot::new(content).unwrap());
            assert!(snapshot.same_frame(&baseline.snapshot));
            let listed = snapshot.changed_quotes(&baseline.snapshot);
            let gated = listed.is_some();
            let mut every = baseline.clone();
            let all = every.advance(&snapshot, &pins, None, |_| Ok(())).unwrap();
            let some = baseline
                .advance(&snapshot, &pins, listed, |_| Ok(()))
                .unwrap();
            assert_eq!(some, all, "at {ms} ms");
            assert_eq!(baseline.qualities, every.qualities, "at {ms} ms");
            let valued: Vec<_> = some
                .iter()
                .map(|&index| pins[index].instrument_id.as_str().to_owned())
                .collect();
            (gated, valued)
        };
        let names = |names: &[&str]| names.iter().map(|n| (*n).to_owned()).collect::<Vec<_>>();
        // BOND-003 is index 2 in the snapshot; the plan lists it first.
        assert_eq!(tick(1_000, 0, &|_| {}), (true, names(&[])));
        assert_eq!(
            tick(1_500, 0, &|content| observe(
                content.quotes[2].make_mut(),
                1_500
            )),
            (true, names(&["BOND-003"]))
        );
        // The curve read by BOND-001 reaches its age limit at 5 s.
        assert_eq!(tick(5_000, 0, &|_| {}), (true, names(&[])));
        assert_eq!(tick(5_000, 1, &|_| {}), (true, names(&["BOND-001"])));
        // BOND-002's quote, observed 2 s before the as-of, reaches its limit at 8 s, and
        // makes BOND-001, quoted over it, stale too.
        assert_eq!(tick(8_000, 0, &|_| {}), (true, names(&[])));
        assert_eq!(
            tick(8_000, 1, &|_| {}),
            (true, names(&["BOND-002", "BOND-001"]))
        );
        // Anything but a quote: every pin is judged.
        assert_eq!(
            tick(8_100, 0, &|content| content.fixings.push(SnapshotFixing {
                key: fixture::fixing_key(),
                fixing: None,
            })),
            (false, names(&[]))
        );
        assert_eq!(
            tick(8_200, 0, &|content| {
                content.references = SnapshotReferences::new(content.references.to_vec())
            }),
            (false, names(&[]))
        );
        assert_eq!(
            tick(8_300, 0, &|content| {
                content.references.make_mut()[2].record.version = fixture::version(2)
            }),
            (false, names(&["BOND-003"]))
        );
        // A time before the last tick's leaves every window, so every pin is judged.
        assert_eq!(tick(8_250, 0, &|_| {}), (true, names(&[])));
        assert_eq!(
            tick(9_000, 0, &|content| observe(
                content.quotes[1].make_mut(),
                9_000
            )),
            (true, names(&["BOND-002", "BOND-001"]))
        );
    }

    /// Friday afternoon's SOFR market: a flat 4% projection curve from Saturday 2026-10-03,
    /// Wednesday's and Thursday's fixings, no quote and a discount curve fresh for a day, so
    /// a bond's quality holds through the afternoon. Returns the projection curve's id.
    fn friday_sofr_market(content: &mut SnapshotContent) -> convex_core::ids::CurveId {
        use fixture::time;
        content.quotes.clear();
        content.curves[0].max_age_ms = 86_400_000;
        content.fixings = vec![
            sofr_fixing("2026-09-30", "0.042"),
            sofr_fixing("2026-10-01", "0.044"),
        ];
        let projection = CurveId::new("USD-SOFR-PROJECTION").unwrap();
        content.required_curves.push(projection.clone());
        content.curve_recipes = vec![SnapshotCurveRecipe {
            schema_version: 1,
            curve_id: projection.clone(),
            version: fixture::version(1),
            source_time: time("2026-10-02T14:00:00Z"),
            recorded_at: time("2026-10-02T14:00:00Z"),
            source: SourceId::new("DESK").unwrap(),
            model_id: ModelId::new("curve-definitions-v1").unwrap(),
            input_versions: Vec::new(),
            quality: DataQuality::Valid,
            max_age_ms: 86_400_000,
            recipe: serde_json::json!({
                "key": {"id": "USD-SOFR-PROJECTION", "version": "v1"},
                "reference_date": "2026-10-03", "currency": "USD", "time_basis": "Act360",
                "role": {"kind": "Projection", "index_id": "USD-SOFR"},
                "representation": {"ZeroRates": {"compounding": "Continuous"}},
                "interpolation": "FlatForward", "extrapolation": "FlatForward",
                "dependencies": [], "calibration": "Direct",
                "source": {"FlatForward": {"nodes": [
                    {"pillar": {"Date": "2026-10-03"},
                     "quote": {"unit": "DecimalRate", "value": 0.04}},
                    {"pillar": {"Date": "2036-10-03"},
                     "quote": {"unit": "DecimalRate", "value": 0.04}},
                ]}},
            }),
        }];
        convex_core::ids::CurveId::new(projection.as_str())
    }

    /// The SOFR fixing for `observed`, published at 14:00 on Friday 2026-10-02.
    fn sofr_fixing(observed: &str, rate: &str) -> SnapshotFixing {
        let mut fixing = fixture::fixing(1, "2026-10-02T14:00:00Z", "2026-10-02T14:00:00Z", rate);
        fixing.key.observation_date = BusinessDate::parse(observed).unwrap();
        fixing.key.source = SourceId::new("fixture-administrator").unwrap();
        SnapshotFixing {
            key: fixing.key.clone(),
            fixing: Some(fixing),
        }
    }

    /// A Live plan over `content`'s instruments, settling on Friday 2026-10-02 and computing
    /// `measures`.
    fn live_plan(
        content: &SnapshotContent,
        pins: &[InstrumentPin],
        measures: &[&str],
    ) -> RuntimePlan {
        RuntimePlan {
            schema_version: 1,
            runtime_id: SourceId::new("runtime-test").unwrap(),
            mode: convex_ports::configuration::RuntimeMode::Live,
            assembly: convex_ports::configuration::SnapshotAssembly {
                as_of: content.as_of,
                known_at: content.known_at,
                generation: content.generation,
                configuration: convex_ports::configuration::ConfigurationPin {
                    id: SourceId::new(&content.configuration.config_id).unwrap(),
                    version: fixture::version(content.configuration.version),
                },
                configuration_capture: None,
                instruments: pins.to_vec(),
                quotes: Vec::new(),
                fixings: Vec::new(),
                settlement_date: None,
                required_curves: content.required_curves.clone(),
                curves: Vec::new(),
                curve_recipes: content.curve_recipes.clone(),
                calibrations: vec![],
                max_source_skew_ms: 1_000,
            },
            seed_events: Vec::new(),
            settlement_date: BusinessDate::parse("2026-10-02").unwrap(),
            build_id: ModelId::new("runtime-fixture-build").unwrap(),
            measures: measures
                .iter()
                .map(|&measure| MeasureId::new(measure).unwrap())
                .collect(),
            numerical_settings: convex_ports::configuration::NumericalSettings {
                policy_id: ModelId::new(crate::snapshot::BOND_NUMERICAL_POLICY).unwrap(),
                bump_bps: FiniteF64::new(10.0).unwrap(),
            },
        }
    }

    /// Moves `baseline` to `at` with nothing else changed, as generation `generation`, and
    /// returns the pins it values. Judging only the changed pins values what judging every
    /// pin does.
    fn tick_by_time(
        baseline: &mut Baseline,
        pins: &[InstrumentPin],
        at: UtcTimestamp,
        generation: u64,
    ) -> Vec<usize> {
        let mut content = baseline.snapshot.content().clone();
        content.generation = fixture::version(generation);
        (content.as_of, content.known_at) = (at, at);
        let snapshot = Arc::new(MarketSnapshot::new(content).unwrap());
        let listed = snapshot.changed_quotes(&baseline.snapshot);
        assert_eq!(listed, Some(Vec::new()));
        let mut every = baseline.clone();
        let all = every.advance(&snapshot, pins, None, |_| Ok(())).unwrap();
        let some = baseline
            .advance(&snapshot, pins, listed, |_| Ok(()))
            .unwrap();
        assert_eq!(some, all, "at {at:?}");
        assert_eq!(baseline.qualities, every.qualities, "at {at:?}");
        some
    }

    /// `content` with each of Wednesday's and Thursday's fixings held, and with Thursday's not,
    /// so that Wednesday's is still carried once Thursday's is late.
    fn with_and_without_thursday(content: SnapshotContent) -> [Arc<MarketSnapshot>; 2] {
        let mut without = content.clone();
        without.fixings[1].fixing = None;
        [content, without].map(|content| Arc::new(MarketSnapshot::new(content).unwrap()))
    }

    /// `plan`'s one bond, carrying for Friday's fixing Wednesday's until Thursday's falls
    /// due at 16:00, has its result expire then, and that is the next change; the tick at
    /// that time values it again, as judging every pin does, and no tick before or after does.
    fn assert_valued_again_when_thursday_falls_due(
        plan: &RuntimePlan,
        first: &Arc<MarketSnapshot>,
        pins: &[InstrumentPin],
        reads: Reads,
    ) {
        use fixture::time;
        let thursday_due = time("2026-10-02T16:00:00Z");
        let valued = context(plan, first, &pins[0], &Default::default()).unwrap();
        let observed = reads.by_pin[0].observed.as_ref();
        assert_eq!(
            live_expiry(first, &valued, observed).unwrap(),
            Some(thursday_due)
        );
        let mut baseline = Baseline::first(first, pins, reads).unwrap();
        assert_eq!(baseline.next_change(), Some(thursday_due));
        let mut tick = |at, generation| {
            let valued = tick_by_time(&mut baseline, pins, at, generation);
            (valued, baseline.next_change())
        };
        let just_before = time("2026-10-02T15:59:59.999999999Z");
        assert_eq!(tick(just_before, 2), (vec![], Some(thursday_due)));
        let (valued, next_change) = tick(thursday_due, 3);
        assert_eq!(valued, vec![0]);
        assert!(next_change > Some(thursday_due), "{next_change:?}");
        let later = time("2026-10-02T16:45:00Z");
        assert_eq!(tick(later, 4), (vec![], next_change));
    }

    /// A floating note is valued again when the fixings it reads move with only the time,
    /// though each fixing it holds is unchanged. On Friday afternoon over a projection
    /// curve from Saturday, it carries for Friday's fixing the latest one due: Wednesday's
    /// until Thursday's falls due at 16:00, though Thursday's was published early. Its
    /// result expires then, and the tick at that time judges and values it, as judging
    /// every pin does. It does too where Thursday's is late and Wednesday's is still carried:
    /// there only the carry's end moves, and with it the result's expiry.
    #[test]
    fn a_note_whose_carry_moves_is_valued_again() {
        use crate::floating_valuation::tests::{frn, index, reference, sofr};
        let mut sofr_index = index(sofr());
        sofr_index.publication_utc_seconds = 16 * 3_600;
        let note = reference(frn(), sofr_index);
        let mut content = fixture::content();
        content.references = SnapshotReferences::new(vec![note]);
        content.configuration.analytics_curves.frn_reference_curve =
            Some(friday_sofr_market(&mut content));
        for first in with_and_without_thursday(content) {
            let pins = reversed_pins(first.content());
            let plan = live_plan(first.content(), &pins, &["clean_price_mid"]);
            let valuator = SnapshotValuator::new(plan.build_id.clone(), 1).unwrap();
            let reads = Reads::new(&plan, &first, &valuator).unwrap();
            assert_valued_again_when_thursday_falls_due(&plan, &first, &pins, reads);
        }
    }

    /// A fixed bullet whose yield-yield measures are asked is valued again when the fixings
    /// its dated swap reads move, as a note is. Settling on Friday, the swap observes
    /// Wednesday, Thursday and Friday; over a swap curve from Saturday it carries the
    /// latest fixing due for Thursday's and Friday's, Wednesday's until Thursday's falls
    /// due at 16:00. The tick at that time values it, as judging every pin does, and no
    /// other tick does, whether or not Thursday's is held by then.
    #[test]
    fn a_bullet_whose_dated_swap_fixing_moves_is_valued_again() {
        let mut content = fixture::content();
        let mut swap = crate::dated_swap::tests::resolved_swap();
        if let convex_ports::reference_master::MasterDefinition::RateIndex(index) =
            &mut swap.rate_index.definition
        {
            index.publication_utc_seconds = 16 * 3_600;
        }
        content.configuration.analytics_curves.swap_curve = Some(friday_sofr_market(&mut content));
        content.configuration.dated_swap = crate::dated_swap::tests::configuration().dated_swap;
        content.dated_swap = Some(Arc::new(swap));
        let measures = [
            "clean_price_mid",
            "asw_yield_yield_mid",
            "dated_swap_rate_mid",
        ];
        for first in with_and_without_thursday(content) {
            let pins = reversed_pins(first.content());
            let plan = live_plan(first.content(), &pins, &measures);
            let valuator = SnapshotValuator::new(plan.build_id.clone(), 1).unwrap();
            let reads = Reads::new(&plan, &first, &valuator).unwrap();
            assert!(matches!(
                reads.by_pin[0].observed,
                Some(ObservedFixings::Swaps(_))
            ));
            assert_valued_again_when_thursday_falls_due(&plan, &first, &pins, reads);
        }
    }

    /// [`fixture::content`]'s bond, asked for its price and its cross-currency spread, over
    /// a basis swap whose funding curves are 5 s old and fresh for 10 s.
    fn bullet_over_a_basis_swap() -> (Arc<MarketSnapshot>, Vec<InstrumentPin>, RuntimePlan, Reads) {
        let mut content = fixture::content();
        content.configuration.analytics_curves.swap_curve = Some(friday_sofr_market(&mut content));
        let sofr = content.curve_recipes[0].clone();
        let recorded = fixture::time("2026-10-02T14:59:55Z");
        for (curve_id, role) in [
            (
                "D.EURUSD",
                serde_json::json!({"kind": "Discount", "collateral_currency": "USD"}),
            ),
            (
                "P.ESTR",
                serde_json::json!({"kind": "Projection", "index_id": "EUR-ESTR"}),
            ),
            // Held in the snapshot, and read by nothing.
            (
                "D.OTHER",
                serde_json::json!({"kind": "Discount", "collateral_currency": "EUR"}),
            ),
        ] {
            let mut record = sofr.clone();
            record.curve_id = CurveId::new(curve_id).unwrap();
            record.recipe["key"]["id"] = curve_id.into();
            record.recipe["currency"] = "EUR".into();
            record.recipe["role"] = role;
            (record.source_time, record.recorded_at) = (recorded, recorded);
            record.max_age_ms = 10_000;
            content.required_curves.push(record.curve_id.clone());
            content.curve_recipes.push(record);
        }
        let configured = crate::cross_currency_basis::tests::configuration();
        content.configuration.dated_swap = configured.dated_swap;
        content.configuration.cross_currency_basis = configured.cross_currency_basis;
        content
            .configuration
            .cross_currency_basis
            .as_mut()
            .unwrap()
            .bond_discount_curve = "USD-FIXTURE".into();
        content.dated_swap = Some(Arc::new(crate::dated_swap::tests::resolved_swap()));
        content.cross_currency_basis = Some(Arc::new(
            crate::cross_currency_basis::tests::resolved_basis(),
        ));
        let first = Arc::new(MarketSnapshot::new(content).unwrap());
        let pins = reversed_pins(first.content());
        let plan = live_plan(
            first.content(),
            &pins,
            &[
                "clean_price_mid",
                "xccy_asw_yield_yield_mid",
                "xccy_funding_leg_basis_mid",
            ],
        );
        let valuator = SnapshotValuator::new(plan.build_id.clone(), 1).unwrap();
        let reads = Reads::new(&plan, &first, &valuator).unwrap();
        (first, pins, plan, reads)
    }

    /// A curve only a bond's basis swap reads is followed: a later version of it values the
    /// bond again, though the bond is not judged on it. Another curve's does not.
    #[test]
    fn a_bond_is_valued_again_when_a_curve_its_basis_swap_follows_moves() {
        let (first, pins, _, reads) = bullet_over_a_basis_swap();
        let pin = &reads.by_pin[0];
        assert_eq!(pin.judged_curves, ["USD-FIXTURE", "USD-SOFR-PROJECTION"]);
        assert_eq!(pin.followed_curves, ["D.EURUSD", "P.ESTR"]);
        for (curve_id, valued) in [
            ("D.EURUSD", vec![0]),
            ("P.ESTR", vec![0]),
            ("USD-SOFR-PROJECTION", vec![0]),
            ("D.OTHER", vec![]),
        ] {
            let mut baseline = Baseline::first(&first, &pins, reads.clone()).unwrap();
            let mut content = first.content().clone();
            content.generation = fixture::version(2);
            curve_mut(&mut content, curve_id).version = fixture::version(2);
            let snapshot = Arc::new(MarketSnapshot::new(content).unwrap());
            let listed = snapshot.changed_quotes(&first);
            let advanced = baseline.advance(&snapshot, &pins, listed, |_| Ok(()));
            assert_eq!(advanced.unwrap(), valued, "{curve_id}");
        }
    }

    fn curve_mut<'a>(
        content: &'a mut SnapshotContent,
        curve_id: &str,
    ) -> &'a mut SnapshotCurveRecipe {
        let mut records = content.curve_recipes.iter_mut();
        records
            .find(|record| record.curve_id.as_str() == curve_id)
            .unwrap()
    }

    /// Build `curve_id` on a new curve `base_id` that holds what it held, and return the new
    /// curve's record.
    fn put_on_base<'a>(
        content: &'a mut SnapshotContent,
        curve_id: &str,
        base_id: &str,
    ) -> &'a mut SnapshotCurveRecipe {
        let curve = curve_mut(content, curve_id);
        let [view, base] = fixture::built_on(curve.clone(), base_id);
        *curve = view;
        content.required_curves.push(base.curve_id.clone());
        content.curve_recipes.push(base);
        curve_mut(content, base_id)
    }

    /// A projection curve built on another curve moves when that one does, though its own
    /// record is unchanged: a new revision under the native version it names values the bond
    /// again, and both swaps are priced on it, not kept from before.
    #[test]
    fn a_revised_curve_that_a_swap_curve_is_built_on_reprices_the_swap() {
        let (over_flat_curves, pins, mut plan, _) = bullet_over_a_basis_swap();
        let mut content = over_flat_curves.content().clone();
        content.quotes = fixture::content().quotes;
        let mut estr = content.fixings.clone();
        for held in &mut estr {
            held.key.index_id = convex_core::contracts::IndexId::new("EUR-ESTR").unwrap();
            held.fixing.as_mut().unwrap().key = held.key.clone();
        }
        content.fixings.extend(estr);
        // The swaps are priced from Friday, on a discount curve with a recipe.
        content.curves.clear();
        let mut discount = curve_mut(&mut content, "D.EURUSD").clone();
        discount.curve_id = CurveId::new("USD-FIXTURE").unwrap();
        discount.recipe["key"]["id"] = "USD-FIXTURE".into();
        discount.recipe["currency"] = "USD".into();
        content.curve_recipes.push(discount);
        for record in &mut content.curve_recipes {
            record.recipe["reference_date"] = "2026-10-02".into();
            record.recipe["source"]["FlatForward"]["nodes"][0]["pillar"]["Date"] =
                "2026-10-02".into();
        }
        let base_ids = ["SOFR-BASE", "ESTR-BASE"];
        for (curve_id, base_id) in ["USD-SOFR-PROJECTION", "P.ESTR"].into_iter().zip(base_ids) {
            put_on_base(&mut content, curve_id, base_id);
        }
        let measures = ["dated_swap_rate_mid", "xccy_funding_leg_basis_mid"]
            .map(|measure| MeasureId::new(measure).unwrap());
        plan.measures = measures.to_vec();
        let first = Arc::new(MarketSnapshot::new(content).unwrap());
        let new_valuator = || SnapshotValuator::new(plan.build_id.clone(), 1).unwrap();
        let swap_rates = |valuator: &SnapshotValuator, snapshot: &MarketSnapshot| {
            let context = context(&plan, snapshot, &pins[0], &Default::default()).unwrap();
            let request = RequestId::new("swap-rates").unwrap();
            let known_at = snapshot.content().known_at;
            let result = valuator.value(snapshot, &context, request, known_at);
            let result = result.unwrap();
            let result = result.envelope();
            assert!(result.errors().is_empty(), "{:?}", result.errors());
            measures
                .each_ref()
                .map(|measure| result.results()[measure].value.clone())
        };
        let running = new_valuator();
        let reads = Reads::new(&plan, &first, &running).unwrap();
        let before = swap_rates(&running, &first);
        for (moved, base_id) in base_ids.into_iter().enumerate() {
            let mut content = first.content().clone();
            content.generation = fixture::version(2);
            let base = curve_mut(&mut content, base_id);
            base.version = fixture::version(2);
            fixture::set_flat_rate(&mut base.recipe, 0.05);
            let snapshot = Arc::new(MarketSnapshot::new(content).unwrap());
            let after = swap_rates(&running, &snapshot);
            assert_ne!(after[moved], before[moved], "{base_id}");
            assert_eq!(after, swap_rates(&new_valuator(), &snapshot), "{base_id}");
            let mut baseline = Baseline::first(&first, &pins, reads.clone()).unwrap();
            let listed = snapshot.changed_quotes(&first);
            let advanced = baseline.advance(&snapshot, &pins, listed, |_| Ok(()));
            assert_eq!(advanced.unwrap(), [0], "{base_id}");
        }
    }

    /// Demonstration curves are read in a demonstration composition and refused outside one,
    /// as a bond's own are. A curve the snapshot does not hold is refused in either.
    #[test]
    fn a_followed_demonstration_curve_is_read_only_in_a_demonstration() {
        use crate::snapshot::followed_quality;
        let (first, ..) = bullet_over_a_basis_swap();
        let followed = ["D.EURUSD", "P.ESTR"];
        let quality = |snapshot: &MarketSnapshot, followed: &[&str], demo| {
            followed_quality(snapshot, followed, demo).map_err(|refusal| refusal.code)
        };
        assert_eq!(quality(&first, &[], false), Ok(DataQuality::Valid));
        assert_eq!(quality(&first, &followed, false), Ok(DataQuality::Valid));
        let mut content = first.content().clone();
        for record in &mut content.curve_recipes {
            if record.curve_id.as_str() == "P.ESTR" {
                record.quality = DataQuality::Demo;
            }
        }
        let snapshot = MarketSnapshot::new(content).unwrap();
        assert_eq!(quality(&snapshot, &followed, true), Ok(DataQuality::Demo));
        assert_eq!(
            quality(&snapshot, &followed, false),
            Err(ErrorCode::MissingMarketData)
        );
        for demo in [true, false] {
            assert_eq!(
                quality(&snapshot, &["D.EURUSD", "P.TONA"], demo),
                Err(ErrorCode::CalibrationFailed)
            );
        }
    }

    /// A followed curve that ages past its limit leaves the bond's window: the tick just
    /// after it values the bond again, as judging every pin does, and none before does. Its
    /// result expires at the limit. The bond's own quality holds throughout.
    #[test]
    fn a_bond_is_valued_again_when_a_curve_its_basis_swap_follows_goes_stale() {
        let (first, pins, plan, reads) = bullet_over_a_basis_swap();
        let limit = fixture::time("2026-10-02T15:00:05Z");
        let valued = context(&plan, &first, &pins[0], &Default::default()).unwrap();
        let observed = reads.by_pin[0].observed.as_ref();
        assert_eq!(live_expiry(&first, &valued, observed).unwrap(), Some(limit));
        let mut baseline = Baseline::first(&first, &pins, reads).unwrap();
        let judged = baseline.qualities[0].judged.clone();
        assert_eq!(
            tick_by_time(&mut baseline, &pins, limit, 2),
            Vec::<usize>::new()
        );
        let after = fixture::time("2026-10-02T15:00:05.001Z");
        assert_eq!(tick_by_time(&mut baseline, &pins, after, 3), vec![0]);
        assert_eq!(baseline.qualities[0].judged, judged);
        let followed = baseline.qualities[0].followed.as_ref().unwrap();
        assert_eq!(followed.quality, DataQuality::Stale);
        let later = fixture::time("2026-10-02T15:00:06Z");
        assert_eq!(
            tick_by_time(&mut baseline, &pins, later, 4),
            Vec::<usize>::new()
        );
    }

    /// A followed curve's window ends at the start of the millisecond it ages in, and the next
    /// change is the end of it. A tick inside that millisecond and before the curve ages keeps
    /// the bond's record and still waits for that change; a tick then values the bond again.
    #[test]
    fn a_followed_curve_ages_within_the_millisecond_its_window_ends_in() {
        use fixture::time;
        let (over_flat_curves, pins, plan, reads) = bullet_over_a_basis_swap();
        let mut content = over_flat_curves.content().clone();
        let followed = curve_mut(&mut content, "P.ESTR");
        followed.source_time = time("2026-10-02T14:59:54.000900Z");
        let first = Arc::new(MarketSnapshot::new(content).unwrap());
        let valued = context(&plan, &first, &pins[0], &Default::default()).unwrap();
        let expiry = live_expiry(&first, &valued, reads.by_pin[0].observed.as_ref()).unwrap();
        assert_eq!(expiry, Some(after_as_of(4_000, 0)));

        let mut baseline = Baseline::first(&first, &pins, reads).unwrap();
        let aged = after_as_of(4_001, 0);
        assert_eq!(baseline.next_change(), Some(aged));
        let within = after_as_of(4_000, 500_000);
        let kept = tick_by_time(&mut baseline, &pins, within, 2);
        assert_eq!((kept, baseline.next_change()), (vec![], Some(aged)));
        assert_eq!(tick_by_time(&mut baseline, &pins, aged, 3), vec![0]);
        assert_eq!(baseline.next_change(), Some(after_as_of(5_001, 0)));
    }

    /// A demonstration accepts a bond on a demonstration curve that has aged. A curve its
    /// basis swap follows ages later, and that is the next change.
    #[test]
    fn a_curve_that_ages_after_another_is_the_next_change() {
        let (over_flat_curves, pins, _, reads) = bullet_over_a_basis_swap();
        let mut content = over_flat_curves.content().clone();
        let as_of = content.as_of;
        let judged = &mut content.curves[0];
        (judged.quality, judged.max_age_ms) = (DataQuality::Demo, 3_000);
        (judged.source_time, judged.recorded_at) = (as_of, as_of);
        let first = Arc::new(MarketSnapshot::new(content).unwrap());
        let mut baseline = Baseline::first(&first, &pins, reads).unwrap();
        let aged = after_as_of(3_001, 0);
        assert_eq!(baseline.next_change(), Some(aged));
        assert_eq!(tick_by_time(&mut baseline, &pins, aged, 2), vec![0]);
        assert_eq!(baseline.qualities[0].judged.quality, DataQuality::Demo);
        assert_eq!(baseline.next_change(), Some(after_as_of(5_001, 0)));
    }

    /// A curve beneath one a bond's basis swap follows is followed too: when it is not good
    /// the swap is refused, and the bond's own quality stands. The result expires with it.
    #[test]
    fn a_curve_beneath_a_followed_one_is_followed() {
        use crate::snapshot::followed_quality;
        let (over_flat_curves, pins, plan, reads) = bullet_over_a_basis_swap();
        let mut content = over_flat_curves.content().clone();
        put_on_base(&mut content, "P.ESTR", "ESTR-BASE").max_age_ms = 7_000;
        let snapshot = MarketSnapshot::new(content.clone()).unwrap();
        let valued = context(&plan, &snapshot, &pins[0], &Default::default()).unwrap();
        let observed = reads.by_pin[0].observed.as_ref();
        assert_eq!(
            live_expiry(&snapshot, &valued, observed).unwrap(),
            Some(fixture::time("2026-10-02T15:00:02Z"))
        );
        let followed = ["D.EURUSD", "P.ESTR"];
        let quality = followed_quality(&snapshot, &followed, false).map_err(|r| r.code);
        assert_eq!(quality, Ok(DataQuality::Valid));

        curve_mut(&mut content, "ESTR-BASE").quality = DataQuality::Invalid;
        let snapshot = MarketSnapshot::new(content).unwrap();
        let quality = followed_quality(&snapshot, &followed, false).map_err(|r| r.code);
        assert_eq!(quality, Err(ErrorCode::MissingMarketData));
        let own = crate::snapshot::valuation_quality(&snapshot, valued.spec(), observed);
        assert_eq!(own.unwrap().quality, DataQuality::Valid);
    }

    /// A bond whose swap curve is built on another curve is judged on that one too. Its
    /// result expires when the lower curve does, the tick at which that one ages out values
    /// it again, and it is then refused as stale. A lower curve that is not valid refuses it
    /// from the start, but for a demonstration curve in a demonstration composition.
    #[test]
    fn a_bond_is_judged_on_the_curve_its_swap_curve_is_built_on() {
        use fixture::time;
        let mut content = fixture::content();
        let swap_curve = friday_sofr_market(&mut content);
        content.quotes = fixture::content().quotes;
        let base = put_on_base(&mut content, swap_curve.as_str(), "SOFR-BASE");
        // Half its ten seconds are left, and the quote has all of its own.
        (base.source_time, base.max_age_ms) = (time("2026-10-02T14:59:55Z"), 10_000);
        base.recorded_at = base.source_time;
        content.configuration.analytics_curves.swap_curve = Some(swap_curve);
        let pins = reversed_pins(&content);
        let plan = live_plan(&content, &pins, &["i_spread_mid"]);
        let valuator = SnapshotValuator::new(plan.build_id.clone(), 1).unwrap();
        let valued = |snapshot: &MarketSnapshot, demo: bool| {
            let context = context(&plan, snapshot, &pins[0], &Default::default()).unwrap();
            let calculated = snapshot.content().known_at;
            let request = RequestId::new("judged-on-the-base").unwrap();
            let input = Input::Supplied(snapshot);
            let result = value(&valuator, input, &context, None, request, calculated, demo);
            let result = result.unwrap().envelope().clone();
            let error = result.errors().first().map(|error| error.code());
            (result.status(), result.quality(), error)
        };
        let deadline = time("2026-10-02T15:00:05Z");
        let (complete, failed) = (ResultStatus::Complete, ResultStatus::Failed);
        let first = Arc::new(MarketSnapshot::new(content).unwrap());
        assert_eq!(valued(&first, false), (complete, DataQuality::Valid, None));
        let context = context(&plan, &first, &pins[0], &Default::default()).unwrap();
        let expiry = live_expiry(&first, &context, None).unwrap();
        assert_eq!(expiry, Some(deadline));

        let reads = Reads::new(&plan, &first, &valuator).unwrap();
        let mut baseline = Baseline::first(&first, &pins, reads).unwrap();
        let mut tick = |at, generation| tick_by_time(&mut baseline, &pins, at, generation);
        assert_eq!(tick(deadline, 2), Vec::<usize>::new());
        assert_eq!(tick(time("2026-10-02T15:00:05.001Z"), 3), vec![0]);
        assert_eq!(
            valued(&baseline.snapshot, false),
            (failed, DataQuality::Stale, Some(ErrorCode::StaleInput))
        );

        for (quality, demo, expected) in [
            (DataQuality::Invalid, false, failed),
            (DataQuality::Invalid, true, failed),
            (DataQuality::Indicative, false, failed),
            (DataQuality::Demo, false, failed),
            (DataQuality::Demo, true, complete),
        ] {
            let mut content = first.content().clone();
            curve_mut(&mut content, "SOFR-BASE").quality = quality;
            let (status, judged, _) = valued(&MarketSnapshot::new(content).unwrap(), demo);
            assert_eq!((status, judged), (expected, quality), "demo {demo}");
        }
    }
}
