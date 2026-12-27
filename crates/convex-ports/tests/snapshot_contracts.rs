#[path = "support/snapshot_fixtures.rs"]
mod fixture;

use convex_core::contracts::*;
use convex_ports::level_pricing::{ResolvedCrossCurrencyBasis, ResolvedDatedSwap};
use convex_ports::reference_master::*;
use convex_ports::reference_repository::ReferenceError;
use convex_ports::storage::{CrossCurrencyBasisConfig, DatedSwapConfig};
use convex_ports::{fixing::select_fixing_at, snapshot::*};
use std::sync::Arc;

#[test]
fn model_values_roundtrip_bit_exactly_for_content_identity() {
    let mut state = 17_u64;
    for _ in 0..4096 {
        state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
        let value = f64::from_bits(0x3fb0000000000000 | (state & 0x000fffffffffffff));
        let finite = FiniteF64::new(value).unwrap();
        let wire = serde_json::to_vec(&finite).unwrap();
        let replay: FiniteF64 = serde_json::from_slice(&wire).unwrap();
        assert_eq!(finite.get().to_bits(), replay.get().to_bits());
    }
}

#[test]
fn canonical_content_identity_and_wire_validation_preserve_pins() {
    let snapshot = fixture::snapshot();
    let bytes = snapshot.canonical_bytes().unwrap();
    assert_eq!(
        serde_json::from_slice::<MarketSnapshot>(&bytes).unwrap(),
        snapshot
    );
    let original = snapshot.id().clone();
    let mut content = snapshot.content().clone();
    content.curves[0].points[0].continuous_zero = FiniteF64::new(-0.01).unwrap();
    assert_ne!(MarketSnapshot::new(content).unwrap().id(), &original);
    for field in ["generation", "quality", "snapshot_id"] {
        let mut wire: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        match field {
            "generation" => wire["content"][field] = 2.into(),
            "quality" => wire[field]["complete"] = false.into(),
            _ => {
                wire[field] =
                    "sha256:0000000000000000000000000000000000000000000000000000000000000000".into()
            }
        }
        assert!(serde_json::from_value::<MarketSnapshot>(wire).is_err());
    }
}

#[test]
fn exact_fixing_cutoffs_exclude_later_publications_receipts_and_revisions() {
    let initial = fixture::fixing(1, "2026-10-02T09:00:00Z", "2026-10-02T09:00:01Z", "-0.001");
    let revision = fixture::fixing(2, "2026-10-02T10:00:00Z", "2026-10-03T09:00:00Z", "0.041");
    let history = vec![revision.clone(), initial.clone()];
    assert!(select_fixing_at(
        &history,
        &fixture::fixing_key(),
        fixture::time("2026-10-02T09:00:00.999999999Z")
    )
    .unwrap()
    .is_none());
    assert_eq!(
        select_fixing_at(&history, &fixture::fixing_key(), initial.recorded_at).unwrap(),
        Some(initial.clone())
    );
    assert_eq!(
        select_fixing_at(
            &history,
            &fixture::fixing_key(),
            fixture::time("2026-10-03T08:59:59.999999999Z")
        )
        .unwrap(),
        Some(initial)
    );
    assert_eq!(
        select_fixing_at(&history, &fixture::fixing_key(), revision.recorded_at).unwrap(),
        Some(revision.clone())
    );
    assert!(select_fixing_at(
        &[revision.clone(), revision],
        &fixture::fixing_key(),
        fixture::time("2026-10-04T00:00:00Z")
    )
    .is_err());
}

#[test]
fn missing_gapped_stale_unentitled_inputs_cannot_pass_execution_data_policy() {
    let good = fixture::snapshot();
    assert!(good
        .require_execution_quality_at(fixture::time("2026-10-02T15:00:10Z"))
        .is_ok());
    assert!(good
        .require_execution_quality_at(fixture::time("2026-10-02T15:00:10.001Z"))
        .is_err());
    assert!(good
        .require_execution_quality_at(fixture::time("2026-10-02T15:00:10.000000001Z"))
        .is_err());
    for mutate in 0..6 {
        let mut content = fixture::content();
        match mutate {
            0 => content.quotes[0].make_mut().image = None,
            1 => {
                let quote = content.quotes[0].make_mut();
                quote.image.as_mut().unwrap().state = convex_ports::quote_event::DataState::Gap;
                quote.delivery_watermark.as_mut().unwrap().event =
                    convex_ports::quote_event::QuoteEventKind::Gap;
            }
            2 => content.fixings.push(SnapshotFixing {
                key: fixture::fixing_key(),
                fixing: None,
            }),
            3 => content.curves.clear(),
            4 => content.curves[0].quality = DataQuality::Demo,
            _ => {
                let quote = content.quotes[0].make_mut();
                quote.image.as_mut().unwrap().state =
                    convex_ports::quote_event::DataState::Unauthorized;
                quote.delivery_watermark.as_mut().unwrap().entitled = false;
            }
        }
        let snapshot = MarketSnapshot::new(content).unwrap();
        assert!(!snapshot.quality().issues.is_empty());
        assert!(snapshot
            .require_execution_quality_at(snapshot.content().as_of)
            .is_err());
    }
}

#[test]
fn unknown_later_known_resources_and_invalid_curves_are_rejected_before_publication() {
    for case in 0..6 {
        let mut content = fixture::content();
        match case {
            0 => {
                content.references.make_mut()[0].calendar.recorded_at =
                    fixture::time("2026-10-03T00:00:00Z")
            }
            1 => content.configuration.version = 0,
            2 => content.curves[0].points.swap(0, 1),
            3 => content.curves[0].points[1].tenor_years = content.curves[0].points[0].tenor_years,
            4 => content.curves[0].recorded_at = fixture::time("2026-10-03T00:00:00Z"),
            _ => content.quotes[0]
                .make_mut()
                .requirement
                .fields
                .push(convex_ports::quote_event::QuoteField::MidPrice),
        }
        assert!(MarketSnapshot::new(content).is_err());
    }
}

/// A shared section's checks that read no cutoff run once, each snapshot still
/// checks it at its own cutoff, and a change drops the checks.
#[test]
fn a_checked_reference_section_is_still_checked_at_each_cutoff_and_after_a_change() {
    let mut content = fixture::content();
    content.references.make_mut()[0].calendar.recorded_at = fixture::time("2026-10-02T12:00:00Z");
    let checked = MarketSnapshot::new(content.clone()).unwrap();

    // Before the calendar revision was recorded.
    let mut earlier = content.clone();
    earlier.as_of = fixture::time("2026-10-02T11:00:00Z");
    earlier.known_at = earlier.as_of;
    assert!(matches!(
        MarketSnapshot::new(earlier),
        Err(convex_ports::TraitError::InvalidInput(
            "invalid resolved snapshot reference"
        ))
    ));

    // A duplicate added in place, once the section is no longer shared.
    drop(checked);
    let duplicate = content.references[0].clone();
    content.references.make_mut().push(duplicate);
    assert!(matches!(
        MarketSnapshot::new(content),
        Err(convex_ports::TraitError::InvalidInput(
            "duplicate snapshot reference"
        ))
    ));
}

#[test]
fn snapshot_configuration_keeps_exact_decimals_under_workspace_feature_unification() {
    let mut content = fixture::content();
    let ratio = ExactDecimal::parse("1.1234567890123456789012345678").unwrap();
    content.configuration.pricing_spec = convex_ports::storage::PricingSpec::RealYield {
        real_yield_pct: 1.25,
        inflation_curve: "USD-FIXTURE".into(),
        index_ratio: ratio.decimal(),
    };
    let snapshot = MarketSnapshot::new(content).unwrap();
    let bytes = snapshot.canonical_bytes().unwrap();
    assert!(String::from_utf8(bytes.clone())
        .unwrap()
        .contains("\"index_ratio\":\"1.1234567890123456789012345678\""));
    assert_eq!(
        serde_json::from_slice::<MarketSnapshot>(&bytes).unwrap(),
        snapshot
    );
}

#[test]
fn instrument_lookups_find_each_reference_and_every_source_in_canonical_order() {
    let mut content = fixture::content();
    let reference = content.references[0].clone();
    let quote = SnapshotQuote::clone(&content.quotes[0]);
    content.references.make_mut().clear();
    content.quotes.clear();
    // Supplied out of order; one instrument has two sources.
    for (id, sources) in [
        ("BOND-003", &["feed-a"][..]),
        ("BOND-001", &["feed-b", "feed-a"][..]),
        ("BOND-002", &["feed-a"][..]),
    ] {
        let mut reference = reference.clone();
        reference.record.instrument_id = convex_core::ids::InstrumentId::new(id);
        if let Some(bond) = &mut reference.record.bond {
            bond.instrument_id = reference.record.instrument_id.clone();
        }
        content.references.make_mut().push(reference);
        for source in sources {
            let mut quote = quote.clone();
            quote.requirement.key.instrument_id = convex_core::ids::InstrumentId::new(id);
            quote.requirement.key.source = (*source).into();
            let key = quote.requirement.key.clone();
            for event in quote
                .delivery_watermark
                .iter_mut()
                .chain(quote.image.iter_mut().map(|image| &mut image.watermark))
            {
                event.key = key.clone();
            }
            content.quotes.push(quote.into());
        }
    }
    let snapshot = MarketSnapshot::new(content).unwrap();
    for id in ["BOND-001", "BOND-002", "BOND-003"] {
        assert_eq!(
            snapshot
                .reference(id)
                .unwrap()
                .record
                .instrument_id
                .as_str(),
            id
        );
    }
    let sources: Vec<_> = snapshot
        .quotes_for("BOND-001")
        .iter()
        .map(|q| q.requirement.key.source.as_str())
        .collect();
    assert_eq!(sources, ["feed-a", "feed-b"]);
    assert_eq!(snapshot.quotes_for("BOND-002").len(), 1);
    assert_eq!(
        snapshot.quotes_for("BOND-003")[0]
            .requirement
            .key
            .instrument_id
            .as_str(),
        "BOND-003"
    );
    for absent in ["BOND-000", "BOND-0015", "BOND-004"] {
        assert!(snapshot.reference(absent).is_none());
        assert!(snapshot.quotes_for(absent).is_empty());
    }
}

/// One instrument's quality reads its own quotes and the fixings and required curves its
/// valuation reads.
#[test]
fn instrument_quality_reads_only_that_instruments_inputs() {
    let mut content = fixture::content();
    // Observed 20 s before the other: past its 10 s age and the 1 s skew policy.
    fixture::add_bond(&mut content, "BOND-002", 20_000);
    content.fixings.push(SnapshotFixing {
        key: fixture::fixing_key(),
        fixing: None,
    });
    let snapshot = MarketSnapshot::new(content).unwrap();
    let reasons: Vec<_> = snapshot.quality().issues.iter().map(|i| i.reason).collect();
    assert_eq!(snapshot.quality().quality, DataQuality::Invalid);
    for reason in [
        SnapshotIssueKind::Stale,
        SnapshotIssueKind::SourceSkew,
        SnapshotIssueKind::MissingFixing,
    ] {
        assert!(reasons.contains(&reason), "{reasons:?}");
    }
    // A fixed-coupon bond reads no fixing; its own fresh quote and curve are valid.
    let fresh = snapshot.inputs("BOND-001", &["USD-FIXTURE"], &[]);
    assert!(fresh.fixings().is_empty());
    assert_eq!(fresh.quotes().count(), 1);
    assert_eq!(fresh.curves(), [&snapshot.content().required_curves[0]]);
    let quality = snapshot.quality_of(&fresh);
    assert!(quality.complete && quality.issues.is_empty());
    assert_eq!(quality.quality, DataQuality::Valid);
    let stale = snapshot.quality_of(&snapshot.inputs("BOND-002", &[], &[]));
    assert_eq!(stale.quality, DataQuality::Stale);
    assert_eq!(
        stale.issues,
        [SnapshotIssue {
            dependency: "quote:BOND-002:feed-a:MidPrice".into(),
            reason: SnapshotIssueKind::Stale,
        }]
    );
    assert_eq!(snapshot.inputs("BOND-404", &[], &[]).quotes().count(), 0);
    // A fixing counts only for a valuation that reads it, once however often it is
    // named; one the snapshot does not hold is missing, as one it holds missing is.
    let mut absent = fixture::fixing_key();
    absent.observation_date = BusinessDate::parse("2026-09-30").unwrap();
    let named = [absent.clone(), fixture::fixing_key(), absent.clone()];
    let reads = snapshot.inputs("BOND-001", &["USD-FIXTURE"], &named);
    assert_eq!(reads.fixings(), [&snapshot.content().fixings[0]]);
    assert_eq!(reads.unheld_fixings(), [absent]);
    let missing = snapshot.quality_of(&reads);
    assert!(!missing.complete);
    assert_eq!(missing.quality, DataQuality::Invalid);
    assert_eq!(
        missing.issues,
        ["2026-09-30", "2026-10-01"].map(|date| SnapshotIssue {
            dependency: format!("fixing:USD-SOFR:{date}:administrator"),
            reason: SnapshotIssueKind::MissingFixing,
        })
    );

    // A curve counts only for a valuation that reads it. A one-instrument set that reads
    // the stale curve gives the snapshot-wide answer; a curve no snapshot requires is
    // not judged.
    let mut content = fixture::content();
    let mut other = content.curves[0].clone();
    other.curve_id = CurveId::new("USD-OTHER").unwrap();
    content.required_curves.push(other.curve_id.clone());
    content.curves.push(other);
    let old = fixture::time("2026-10-02T14:59:00Z");
    content.curves[0].source_time = old;
    content.curves[0].recorded_at = old;
    let snapshot = MarketSnapshot::new(content).unwrap();
    assert_eq!(snapshot.quality().quality, DataQuality::Stale);
    let reads = snapshot.inputs("BOND-001", &["USD-FIXTURE", "USD-ABSENT"], &[]);
    assert_eq!(reads.curves(), [&snapshot.content().required_curves[0]]);
    assert_eq!(snapshot.quality_of(&reads), *snapshot.quality());
    for unread in [&["USD-OTHER"][..], &[]] {
        let quality = snapshot.quality_of(&snapshot.inputs("BOND-001", unread, &[]));
        assert!(quality.issues.is_empty(), "{unread:?}");
        assert_eq!(quality.quality, DataQuality::Valid);
    }
    assert_eq!(snapshot.curve_quality("USD-FIXTURE"), DataQuality::Stale);
    assert_eq!(snapshot.curve_quality("USD-OTHER"), DataQuality::Valid);
    assert_eq!(snapshot.curve_quality("USD-ABSENT"), DataQuality::Invalid);
}

/// A later snapshot keeps one instrument's result when its frame, reference, quotes,
/// read fixings and read curves are those of the snapshot before.
#[test]
fn an_instrument_reads_the_same_inputs_until_its_own_change() {
    let base = || {
        let mut content = fixture::content();
        fixture::add_bond(&mut content, "BOND-002", 0);
        let mut other = content.curves[0].clone();
        other.curve_id = CurveId::new("USD-OTHER").unwrap();
        content.required_curves.push(other.curve_id.clone());
        content.curves.push(other);
        content
    };
    let previous = MarketSnapshot::new(base()).unwrap();
    let id = previous.content().references[0]
        .record
        .instrument_id
        .clone();
    let id = id.as_str();
    // A field observed one millisecond earlier: another observation of the same quote.
    let observe = |quote: &mut SnapshotQuote| {
        for field in quote.image.as_mut().unwrap().fields.values_mut() {
            field.source_time_ms -= 1;
        }
    };
    let same = |content: SnapshotContent, curves: &[&str]| {
        let snapshot = MarketSnapshot::new(content).unwrap();
        (
            snapshot.same_frame(&previous),
            snapshot.same_inputs(&previous, id, curves, &[]),
        )
    };
    // Later the same day, with another generation: the same frame and inputs.
    let mut later = base();
    later.as_of = fixture::time("2026-10-02T23:59:00Z");
    later.known_at = later.as_of;
    later.generation = fixture::version(2);
    assert_eq!(same(later, &["USD-FIXTURE"]), (true, true));

    // Another instrument's quote and a curve this valuation does not read.
    let mut others = base();
    observe(others.quotes[1].make_mut());
    others.curves[1].version = fixture::version(2);
    assert_eq!(same(others.clone(), &["USD-FIXTURE"]), (true, true));
    assert_eq!(same(others, &["USD-FIXTURE", "USD-OTHER"]), (true, false));

    // Its own quote, its read curve and its reference.
    let mut quote = base();
    observe(quote.quotes[0].make_mut());
    assert_eq!(same(quote, &[]), (true, false));
    let mut curve = base();
    curve.curves[0].version = fixture::version(2);
    assert_eq!(same(curve.clone(), &[]), (true, true));
    assert_eq!(same(curve, &["USD-FIXTURE"]), (true, false));
    let mut reference = base();
    reference.references.make_mut()[0].record.version = fixture::version(2);
    assert_eq!(same(reference, &[]), (true, false));
    // A fixing, for a valuation that reads it.
    let mut fixing = base();
    fixing.fixings.push(SnapshotFixing {
        key: fixture::fixing_key(),
        fixing: None,
    });
    let fixing = MarketSnapshot::new(fixing).unwrap();
    assert!(fixing.same_inputs(&previous, id, &[], &[]));
    assert!(!fixing.same_inputs(&previous, id, &[], &[fixture::fixing_key()]));

    // A shared reference section is the same section; a copy made to change it is not.
    let mut shared = base();
    shared.references = previous.content().references.clone();
    assert!(shared.references.ptr_eq(&previous.content().references));
    assert_eq!(same(shared.clone(), &["USD-FIXTURE"]), (true, true));
    shared.references.make_mut()[0].record.version = fixture::version(2);
    assert!(!shared.references.ptr_eq(&previous.content().references));
    assert_eq!(same(shared, &[]), (true, false));

    // The frame: the next day, the skew policy and the configuration.
    let mut tomorrow = base();
    tomorrow.as_of = fixture::time("2026-10-03T00:00:00Z");
    tomorrow.known_at = tomorrow.as_of;
    assert_eq!(same(tomorrow, &[]), (false, true));
    let mut skew = base();
    skew.max_source_skew_ms = 2_000;
    assert!(!same(skew, &[]).0);
    let mut configuration = base();
    configuration.configuration.version += 1;
    assert!(!same(configuration, &[]).0);
}

/// The id is the sectioned layout, written independently; a change to the frame, a quote
/// or the references changes it. A section changed in place after its digest was
/// computed is hashed again.
#[test]
fn identity_is_the_sectioned_layout() {
    let mut content = fixture::content();
    fixture::add_bond(&mut content, "BOND-002", 0);
    let first = MarketSnapshot::new(content.clone()).unwrap();
    fixture::assert_identity(&first);
    let id = first.id().clone();

    let mut frame = content.clone();
    frame.max_source_skew_ms += 1;
    let frame = MarketSnapshot::new(frame).unwrap();
    fixture::assert_identity(&frame);
    assert_ne!(frame.id(), &id);

    let mut quote = content.clone();
    for field in quote.quotes[1]
        .make_mut()
        .image
        .as_mut()
        .unwrap()
        .fields
        .values_mut()
    {
        field.source_time_ms -= 1;
    }
    let quote = MarketSnapshot::new(quote).unwrap();
    fixture::assert_identity(&quote);
    assert_ne!(quote.id(), &id);
    assert!(quote
        .content()
        .references
        .ptr_eq(&first.content().references));

    // Only `content` holds the section now, so the change is made in place.
    drop((first, frame, quote));
    fixture::add_bond(&mut content, "BOND-003", 0);
    let grown = MarketSnapshot::new(content).unwrap();
    fixture::assert_identity(&grown);
    assert_ne!(grown.id(), &id);
}

/// Content and wire forms under any other schema are refused.
#[test]
fn other_schemas_are_refused() {
    let wire = fixture::snapshot().canonical_bytes().unwrap();
    let value: serde_json::Value = serde_json::from_slice(&wire).unwrap();
    for schema in [SNAPSHOT_SCHEMA - 1, SNAPSHOT_SCHEMA + 1] {
        let mut content = fixture::content();
        content.schema_version = schema;
        assert!(matches!(
            MarketSnapshot::new(content),
            Err(convex_ports::TraitError::InvalidInput(
                "unsupported snapshot schema"
            ))
        ));
        let mut stored = value.clone();
        stored["content"]["schema_version"] = schema.into();
        assert!(serde_json::from_value::<MarketSnapshot>(stored).is_err());
    }
}

/// Snapshots of one content share its quote entries, and so the entries' digests
/// and checks. A changed entry is checked and hashed again, even when it is changed in
/// place after both were computed: a change that breaks a check is refused, and one that
/// does not hashes to the independently written id. Fields supplied out of order are
/// sorted in their own entry; the other entries stay shared. Equal snapshots that share
/// an entry compare it by pointer, and the same quote in another entry is equal.
#[test]
fn quote_entries_are_shared_and_a_changed_entry_is_checked_and_hashed_again() {
    let mut content = fixture::content();
    fixture::add_bond(&mut content, "BOND-002", 0);
    let first = MarketSnapshot::new(content.clone()).unwrap();
    let second = MarketSnapshot::new(content.clone()).unwrap();
    assert_eq!(second.id(), first.id());
    let shared = |a: &MarketSnapshot, b: &MarketSnapshot| -> Vec<bool> {
        let quotes = a.content().quotes.iter().zip(&b.content().quotes);
        quotes.map(|(a, b)| a.ptr_eq(b)).collect()
    };
    assert_eq!(shared(&second, &first), [true, true]);
    let id = first.id().clone();

    // Only `content` holds the entries now, so each change is made in place.
    drop((first, second));
    let max_age_ms = content.quotes[1].requirement.max_age_ms;
    content.quotes[1].make_mut().requirement.max_age_ms = 0;
    assert!(MarketSnapshot::new(content.clone()).is_err());
    content.quotes[1].make_mut().requirement.max_age_ms = max_age_ms;
    assert_eq!(MarketSnapshot::new(content.clone()).unwrap().id(), &id);
    let image = content.quotes[1].make_mut().image.as_mut().unwrap();
    for field in image.fields.values_mut() {
        field.source_time_ms -= 1;
    }
    let changed = MarketSnapshot::new(content.clone()).unwrap();
    fixture::assert_identity(&changed);
    assert_ne!(changed.id(), &id);

    let mut unsorted = changed.content().clone();
    let fields = &mut unsorted.quotes[0].make_mut().requirement.fields;
    fields.push(convex_ports::quote_event::QuoteField::BidPrice);
    fields.sort();
    fields.reverse();
    let sorted = MarketSnapshot::new(unsorted).unwrap();
    assert!(sorted.content().quotes[0].requirement.fields.is_sorted());
    assert_eq!(shared(&sorted, &changed), [false, true]);
    fixture::assert_identity(&sorted);

    let copied = MarketSnapshot::new(SnapshotContent {
        quotes: changed
            .content()
            .quotes
            .iter()
            .map(|quote| SnapshotQuote::clone(quote).into())
            .collect(),
        ..changed.content().clone()
    })
    .unwrap();
    assert_eq!(shared(&copied, &changed), [false, false]);
    assert_eq!(copied, changed);
}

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

/// The snapshot of `content` at `time`, sharing its quote entries and references.
fn snapshot_at(content: &SnapshotContent, time: UtcTimestamp) -> MarketSnapshot {
    let mut content = content.clone();
    content.as_of = time;
    content.known_at = time;
    MarketSnapshot::new(content).unwrap()
}

/// Set every observation time of one quote's fields.
fn observe_fields(quote: &mut SnapshotQuote, source_ms: i64, receive_ms: i64) {
    for field in quote.image.as_mut().unwrap().fields.values_mut() {
        field.source_time_ms = source_ms;
        field.receive_time_ms = receive_ms;
    }
}

/// The same inputs keep their quality at every snapshot time in the
/// window `judge` returns. The window ends at the first millisecond in which one of
/// quality's time comparisons can turn: a quote field's source age, its receive age, or
/// a curve's age, whichever comes first. A time before the window's start is outside it,
/// and inputs with nothing time-bound have no end.
#[test]
fn a_quality_window_holds_until_one_of_its_time_comparisons_can_turn() {
    let as_of_ms = fixture::time("2026-10-02T15:00:00Z")
        .datetime()
        .timestamp_millis();
    let mut content = fixture::content();
    fixture::add_bond(&mut content, "BOND-002", 4_000);
    fixture::add_bond(&mut content, "BOND-003", 0);
    // BOND-002's source is older than its receipt, BOND-003's receipt older than its
    // source; each quote's age limit is 10 s. BOND-001 reads a curve 8 s old.
    observe_fields(
        content.quotes[1].make_mut(),
        as_of_ms - 4_000,
        as_of_ms - 1_000,
    );
    observe_fields(
        content.quotes[2].make_mut(),
        as_of_ms - 1_000,
        as_of_ms - 3_000,
    );
    let curve_time = fixture::time("2026-10-02T14:59:52Z");
    content.curves[0].source_time = curve_time;
    content.curves[0].recorded_at = curve_time;
    let snapshot = snapshot_at(&content, after_as_of(0, 0));
    for (instrument, curves, until) in [
        ("BOND-002", &[][..], as_of_ms + 6_000),
        ("BOND-003", &[][..], as_of_ms + 7_000),
        ("BOND-001", &["USD-FIXTURE"][..], as_of_ms + 2_000),
    ] {
        let (quality, window) = snapshot.judge(&snapshot.inputs(instrument, curves, &[]));
        assert_eq!(
            quality,
            snapshot.quality_of(&snapshot.inputs(instrument, curves, &[]))
        );
        assert_eq!(quality.quality, DataQuality::Valid, "{instrument}");
        assert_eq!(window.judged_at(), snapshot.content().as_of);
        assert_eq!(window.until_ms(), Some(until), "{instrument}");
        let quality_at = |time| {
            let later = snapshot_at(&content, time);
            let judged = later.quality_of(&later.inputs(instrument, curves, &[]));
            (later.within(&window), judged.quality)
        };
        let deadline = until - as_of_ms;
        // To the window's last nanosecond the quality holds.
        assert_eq!(
            quality_at(after_as_of(deadline - 1, 999_999)),
            (true, DataQuality::Valid)
        );
        // In the deadline's own millisecond it can turn, so that millisecond is outside
        // the window: still valid at its start, stale one nanosecond later.
        assert_eq!(
            quality_at(after_as_of(deadline, 0)),
            (false, DataQuality::Valid)
        );
        assert_eq!(
            quality_at(after_as_of(deadline, 1)),
            (false, DataQuality::Stale)
        );
    }

    // A quote ages once, with the earlier of its two times: the later one ends no window.
    let aged = snapshot_at(&content, after_as_of(7_001, 0));
    for instrument in ["BOND-002", "BOND-003"] {
        let (quality, window) = aged.judge(&aged.inputs(instrument, &[], &[]));
        assert_eq!(quality.quality, DataQuality::Stale, "{instrument}");
        assert_eq!(window.until_ms(), None, "{instrument}");
    }

    // Inputs with nothing time-bound hold at every later time, but not before.
    let later = snapshot_at(&content, after_as_of(1_000, 0));
    let (quality, window) = later.judge(&later.inputs("BOND-404", &[], &[]));
    assert_eq!(quality.quality, DataQuality::Valid);
    assert_eq!(window.until_ms(), None);
    assert!(snapshot_at(&content, after_as_of(28_800_000, 0)).within(&window));
    assert!(!snapshot.within(&window));
}

/// `changed_quotes` names the instruments whose quote entries a later
/// snapshot does not share, once each, while everything else a valuation reads is the
/// same. When anything else differs, the frame included, it names none, so every
/// instrument is compared.
#[test]
fn changed_quotes_names_the_unshared_entries_only_while_nothing_else_differs() {
    let mut content = fixture::content();
    fixture::add_bond(&mut content, "BOND-002", 0);
    fixture::add_bond(&mut content, "BOND-003", 0);
    let previous = MarketSnapshot::new(content).unwrap();
    let next = |change: &dyn Fn(&mut SnapshotContent)| {
        let mut content = previous.content().clone();
        content.generation = fixture::version(2);
        change(&mut content);
        MarketSnapshot::new(content)
            .unwrap()
            .changed_quotes(&previous)
            .map(|names| names.into_iter().map(str::to_owned).collect::<Vec<_>>())
    };
    assert_eq!(next(&|_| {}), Some(vec![]));
    // An equal quote in a new entry is named; so is each instrument whose entry changed.
    assert_eq!(
        next(&|content| content.quotes[1] = SnapshotQuote::clone(&content.quotes[1]).into()),
        Some(vec!["BOND-002".to_owned()])
    );
    assert_eq!(
        next(&|content| {
            for index in [2, 0] {
                let image = content.quotes[index].image.as_ref().unwrap();
                let observed = image.fields.values().next().unwrap().source_time_ms;
                observe_fields(content.quotes[index].make_mut(), observed - 1, observed);
            }
        }),
        Some(vec!["BOND-001".to_owned(), "BOND-003".to_owned()])
    );

    // Anything else: the frame (the next day, the skew policy, the configuration), the
    // reference section copied, a fixing, a curve, a required curve, or another quote key.
    let changes: [&dyn Fn(&mut SnapshotContent); 8] = [
        &|content| {
            content.as_of = fixture::time("2026-10-03T00:00:00Z");
            content.known_at = content.as_of;
        },
        &|content| content.max_source_skew_ms = 2_000,
        &|content| content.configuration.version += 1,
        &|content| content.references = SnapshotReferences::new(content.references.to_vec()),
        &|content| {
            content.fixings.push(SnapshotFixing {
                key: fixture::fixing_key(),
                fixing: None,
            })
        },
        &|content| content.curves[0].version = fixture::version(2),
        &|content| {
            let mut other = content.curves[0].clone();
            other.curve_id = CurveId::new("USD-OTHER").unwrap();
            content.required_curves.push(other.curve_id.clone());
            content.curves.push(other);
        },
        &|content| {
            let quote = content.quotes[2].make_mut();
            quote.requirement.key.source = "feed-b".into();
            for event in quote
                .delivery_watermark
                .iter_mut()
                .chain(quote.image.iter_mut().map(|image| &mut image.watermark))
            {
                event.key.source = "feed-b".into();
            }
        },
    ];
    for (index, change) in changes.into_iter().enumerate() {
        assert_eq!(next(change), None, "change {index}");
    }
}

/// Benchmark set `id`, recorded at `recorded_at`.
fn benchmark_set(id: &str, recorded_at: &str) -> convex_ports::level_pricing::ResolvedBenchmarkSet {
    serde_json::from_value(serde_json::json!({
        "benchmark_set_id": id,
        "version": 1,
        "recorded_at": recorded_at,
        "securities": [{"tenor": "10Y", "instrument_id": "UST-10Y", "version": 1}],
    }))
    .unwrap()
}

/// A snapshot holds each benchmark set once, in id order, each a set recorded by its
/// cutoff and at most 64 of them; with them it keeps its identity through the wire.
#[test]
fn a_snapshot_holds_each_benchmark_set_once_in_order() {
    let at = "2025-01-01T00:00:00Z";
    let mut content = fixture::content();
    content.benchmark_sets =
        vec![benchmark_set("UST-OTR", at), benchmark_set("UST-ALL", at)].into();
    let snapshot = MarketSnapshot::new(content.clone()).unwrap();
    let ids: Vec<_> = snapshot
        .content()
        .benchmark_sets
        .iter()
        .map(|set| set.benchmark_set_id.as_str())
        .collect();
    assert_eq!(ids, ["UST-ALL", "UST-OTR"]);
    let id = ReferenceDataId::new("UST-OTR").unwrap();
    assert_eq!(
        snapshot.benchmark_set(&id).map(|set| set.version),
        Some(fixture::version(1))
    );
    let bytes = snapshot.canonical_bytes().unwrap();
    assert_eq!(
        serde_json::from_slice::<MarketSnapshot>(&bytes).unwrap(),
        snapshot
    );
    assert_ne!(
        snapshot.id(),
        fixture::snapshot().id(),
        "the sets are part of the identity"
    );

    let refused = |sets: Vec<_>| {
        let mut content = content.clone();
        content.benchmark_sets = sets.into();
        MarketSnapshot::new(content).unwrap_err()
    };
    assert!(matches!(
        refused(vec![
            benchmark_set("UST-OTR", at),
            benchmark_set("UST-OTR", at)
        ]),
        convex_ports::TraitError::InvalidInput(_)
    ));
    let mut empty = benchmark_set("UST-OTR", at);
    empty.securities.clear();
    assert!(matches!(
        refused(vec![empty]),
        convex_ports::TraitError::InvalidInput(_)
    ));
    assert!(matches!(
        refused(vec![benchmark_set("UST-OTR", "2099-01-01T00:00:00Z")]),
        convex_ports::TraitError::InvalidInput(_)
    ));
    let too_many = (0..=convex_ports::level_pricing::MAX_SNAPSHOT_BENCHMARK_SETS)
        .map(|n| benchmark_set(&format!("UST-{n:03}"), at))
        .collect();
    assert!(matches!(
        refused(too_many),
        convex_ports::TraitError::CapacityExceeded
    ));
}

/// A manual quote of the level a bond's rule quotes it by is the desk's mark in the whole
/// snapshot's quality too, which configuration fixtures and the hedge gate read. A manual
/// quote of another field, or of a bond quoted by price, is indicative. A quote declaring
/// a price beside its rule's level is read, and judged, by the level.
#[test]
fn a_manual_level_is_the_desks_mark_in_the_whole_snapshot() {
    use convex_ports::level_pricing::{PricingMethod, ResolvedPricingRule};
    use convex_ports::quote_event::{DataState, QuoteField};
    let quality = |method: Option<PricingMethod>, fields: &[QuoteField]| {
        let mut content = fixture::content();
        let quote = content.quotes[0].make_mut();
        quote.requirement.fields = fields.to_vec();
        let image = quote.image.as_mut().unwrap();
        image.state = DataState::Manual;
        let price = image.fields.remove(&QuoteField::MidPrice).unwrap();
        for field in fields {
            let mut observation = price.clone();
            if *field != QuoteField::MidPrice {
                observation.value.value = "0.0512".parse().unwrap();
                observation.value.unit = field.unit();
            }
            image.fields.insert(*field, observation);
        }
        content.references.make_mut()[0].pricing_rule = method.map(|method| ResolvedPricingRule {
            version: fixture::version(1),
            recorded_at: fixture::time("2025-01-01T00:00:00Z"),
            method,
            benchmark_set_id: None,
            tenor_basis: Default::default(),
        });
        MarketSnapshot::new(content).unwrap().quality().quality
    };
    let by_yield = || Some(PricingMethod::Yield {});
    let by_oas = || Some(PricingMethod::Oas {});
    let (price, mid_yield, spread) = (
        QuoteField::MidPrice,
        QuoteField::MidYield,
        QuoteField::MidSpread,
    );
    assert_eq!(quality(None, &[price]), DataQuality::Indicative);
    assert_eq!(quality(by_yield(), &[mid_yield]), DataQuality::Valid);
    assert_eq!(quality(by_yield(), &[price]), DataQuality::Indicative);
    assert_eq!(quality(by_oas(), &[spread]), DataQuality::Valid);
    assert_eq!(quality(by_oas(), &[price, spread]), DataQuality::Valid);
    assert_eq!(quality(by_yield(), &[price, mid_yield]), DataQuality::Valid);
}

/// A quote's own quoting method is only an OAS, in the quote's one field, for a callable
/// the HW1F model values; a snapshot without one names none in its bytes.
#[test]
fn a_quotes_own_quoting_method_is_only_an_oas_for_a_callable() {
    use convex_ports::level_pricing::{PricingMethod, NOT_AN_OAS_CALLABLE};
    use convex_ports::quote_event::QuoteField;
    let refusal = |fields: &[QuoteField], quoted_by: Option<PricingMethod>| {
        let mut content = fixture::content();
        let requirement = &mut content.quotes[0].make_mut().requirement;
        requirement.fields = fields.to_vec();
        requirement.quoted_by = quoted_by;
        MarketSnapshot::new(content)
            .err()
            .map(|error| error.to_string())
    };
    let (price, spread) = (QuoteField::MidPrice, QuoteField::MidSpread);
    for (fields, method) in [
        (&[price][..], PricingMethod::Price {}),
        (&[spread][..], PricingMethod::DiscountMargin {}),
        (&[price, spread][..], PricingMethod::Oas {}),
    ] {
        let refused = refusal(fields, Some(method)).unwrap();
        assert!(
            refused.contains("only an OAS, in its one field"),
            "{refused}"
        );
    }
    // The fixture bond is a bullet.
    let refused = refusal(&[spread], Some(PricingMethod::Oas {})).unwrap();
    assert!(refused.contains(NOT_AN_OAS_CALLABLE), "{refused}");
    assert_eq!(refusal(&[spread], None), None);
    let bytes = fixture::snapshot().canonical_bytes().unwrap();
    assert!(!String::from_utf8(bytes).unwrap().contains("quoted_by"));
}

/// A snapshot writes each calendar its bonds read once, sorted by id and version, and each
/// bond names its calendars by pin. Its wire form reads back to the same snapshot, and a
/// section that lists a calendar twice, out of order or unread, or names one it does not
/// list, is refused, as is a section of bonds with their calendars in full.
#[test]
fn a_snapshot_writes_each_calendar_once() {
    let mut content = fixture::content();
    fixture::add_bond(&mut content, "BOND-002", 0);
    let snapshot = MarketSnapshot::new(content).unwrap();
    fixture::assert_identity(&snapshot);
    let wire = snapshot.canonical_bytes().unwrap();
    let value: serde_json::Value = serde_json::from_slice(&wire).unwrap();
    let references = &value["content"]["references"];
    assert_eq!(references["calendars"].as_array().unwrap().len(), 1);
    let calendar = &references["calendars"][0];
    let pin = serde_json::json!({
        "id": calendar["definition"]["definition"]["calendar_id"],
        "version": calendar["version"],
    });
    for bond in references["bonds"].as_array().unwrap() {
        assert_eq!(bond["calendar"], pin);
    }
    assert_eq!(
        serde_json::from_slice::<MarketSnapshot>(&wire).unwrap(),
        snapshot
    );
    let refused_for = |change: &dyn Fn(&mut serde_json::Value), reason: &str| {
        let mut changed = value.clone();
        change(&mut changed["content"]["references"]);
        let error = serde_json::from_value::<MarketSnapshot>(changed).unwrap_err();
        assert!(error.to_string().contains(reason), "{error}");
    };
    refused_for(
        &|references| {
            let calendar = references["calendars"][0].clone();
            references["calendars"]
                .as_array_mut()
                .unwrap()
                .push(calendar);
        },
        "a snapshot lists each calendar once, by id and version",
    );
    refused_for(
        &|references| {
            let mut other = references["calendars"][0].clone();
            other["definition"]["definition"]["calendar_id"] = "aaa-unread".into();
            references["calendars"]
                .as_array_mut()
                .unwrap()
                .insert(0, other);
        },
        "a snapshot lists only the calendars its bonds name",
    );
    refused_for(
        &|references| references["bonds"][0]["calendar"]["version"] = 2.into(),
        "a bond names a calendar the snapshot lists",
    );
    // Past its bounds, before any calendar is put in place: a table of one holiday too
    // many, and one bond too many.
    refused_for(
        &|references| {
            let definition = &mut references["calendars"][0]["definition"]["definition"];
            let calendar = definition.as_object_mut().unwrap();
            calendar.remove("code");
            calendar.remove("rule_version");
            calendar.insert("weekend_days".into(), serde_json::json!([]));
            let from = convex_core::Date::parse("2001-01-01").unwrap();
            let too_many = convex_ports::reference_master::MAX_CALENDAR_HOLIDAYS as i64 + 1;
            let holidays: Vec<String> = (0..too_many)
                .map(|day| from.add_days(day).to_string())
                .collect();
            calendar.insert("holidays".into(), serde_json::json!(holidays));
        },
        "a snapshot's calendars are within their bounds",
    );
    refused_for(
        &|references| {
            let bond = references["bonds"][0].clone();
            *references["bonds"].as_array_mut().unwrap() =
                vec![bond; MAX_LIVE_SNAPSHOT_INSTRUMENTS + 1];
        },
        "a snapshot holds at most 4,096 bonds",
    );
    // Each bond with its calendars in full: a list of records is not calendars and bonds.
    refused_for(
        &|references| {
            *references = serde_json::to_value(&*snapshot.content().references).unwrap();
        },
        "invalid type: map, expected a sequence",
    );
}

/// A configuration's annual SOFR OIS dated swap, resolved on the fixture bond's calendar.
fn dated_swap(content: &SnapshotContent) -> (DatedSwapConfig, ResolvedDatedSwap) {
    let calendar = content.references.iter().next().unwrap().calendar.clone();
    let MasterDefinition::Calendar(definition) = &calendar.definition else {
        panic!("the fixture bond names a calendar");
    };
    let calendar_id = definition.calendar_id.clone();
    let provenance = ReferenceProvenance {
        source: SourceId::new("fixture").unwrap(),
        evidence_reference: "fictional".into(),
    };
    let record = |definition| MasterRecord {
        schema_version: SchemaVersion::V2,
        version: fixture::version(1),
        recorded_at: fixture::time("2025-01-01T00:00:00Z"),
        definition,
    };
    let index_id = ReferenceDataId::new("usd-sofr").unwrap();
    let leg = |rate| LegConvention {
        rate,
        frequency: convex_core::types::Frequency::Annual,
        day_count: convex_core::daycounts::DayCountConvention::Act360,
        business_day_convention: convex_core::calendars::BusinessDayConvention::ModifiedFollowing,
        calendar_id: calendar_id.clone(),
        payment_lag_business_days: 2,
        end_of_month: false,
        stub: BondStub::None,
        notional: LegNotional::Constant,
    };
    let convention_id = ReferenceDataId::new("usd-sofr-ois").unwrap();
    let swap = convex_ports::level_pricing::ResolvedDatedSwap {
        convention: record(MasterDefinition::Convention(Box::new(
            ConventionDefinition {
                convention_id: convention_id.clone(),
                settings: ConventionSettings::Rates(RatesConvention {
                    spot_lag_business_days: 2,
                    legs: vec![
                        leg(LegRate::Fixed),
                        leg(LegRate::Floating {
                            rate_index: ReferencePin {
                                id: index_id.clone(),
                                version: fixture::version(1),
                            },
                        }),
                    ],
                }),
                effective: calendar.definition.effective(),
                provenance: provenance.clone(),
            },
        ))),
        rate_index: record(MasterDefinition::RateIndex(Box::new(RateIndexDefinition {
            rate_index_id: index_id,
            index_id: IndexId::new("USD-SOFR").unwrap(),
            currency: convex_core::Currency::USD,
            kind: RateIndexKind::Overnight,
            fixing_source: SourceId::new("fixture-administrator").unwrap(),
            calendar_id,
            publication_lag_business_days: 1,
            publication_utc_seconds: 13 * 3600,
            conventions: FloatingConventions::default(),
            effective: calendar.definition.effective(),
            provenance,
        }))),
        calendars: vec![calendar],
    };
    let config = convex_ports::storage::DatedSwapConfig {
        convention_id,
        collateral_agreement: ReferencePin {
            id: ReferenceDataId::new("usd-csa").unwrap(),
            version: fixture::version(1),
        },
        term_resets: None,
    };
    (config, swap)
}

/// A snapshot holds its configuration's dated swap in its content and its identity, and
/// both survive the wire; one on another convention than the configuration names, or with
/// a calendar its legs do not name, is refused.
#[test]
fn a_snapshot_holds_its_configurations_dated_swap() {
    let mut content = fixture::content();
    let (config, swap) = dated_swap(&content);
    content.configuration.analytics_curves.swap_curve = Some("P.SOFR".into());
    content.configuration.dated_swap = Some(config);
    content.dated_swap = Some(std::sync::Arc::new(swap.clone()));
    let snapshot = MarketSnapshot::new(content.clone()).unwrap();
    let bytes = snapshot.canonical_bytes().unwrap();
    let read = serde_json::from_slice::<MarketSnapshot>(&bytes).unwrap();
    assert_eq!(read, snapshot);
    assert_eq!(read.id(), snapshot.id());
    assert_eq!(read.content().dated_swap.as_deref(), Some(&swap));
    assert!(read.content().configuration.dated_swap.is_some());
    let mut without = content.clone();
    without.dated_swap = None;
    assert_ne!(
        MarketSnapshot::new(without).unwrap().id(),
        snapshot.id(),
        "the dated swap is part of the identity"
    );

    let refused = |content: SnapshotContent| MarketSnapshot::new(content).unwrap_err();
    let mut unnamed = content.clone();
    unnamed.configuration.dated_swap = None;
    assert!(matches!(
        refused(unnamed.clone()),
        convex_ports::TraitError::InvalidInput(_)
    ));
    // Derived from the snapshot, which shares its swap, it is refused as well.
    assert!(matches!(
        snapshot.next(unnamed),
        Err(convex_ports::TraitError::InvalidInput(_))
    ));
    let mut extra = swap.clone();
    extra.calendars.push(extra.calendars[0].clone());
    let mut doubled = content.clone();
    doubled.dated_swap = Some(std::sync::Arc::new(extra));
    assert!(matches!(
        refused(doubled),
        convex_ports::TraitError::InvalidInput(_)
    ));
}

/// A cross-currency basis into EUR on `swap`'s calendar: its USD leg pays `swap`'s index and
/// its EUR leg €STR, whose calendar is `swap`'s too.
fn cross_currency_basis(
    swap: &ResolvedDatedSwap,
) -> (CrossCurrencyBasisConfig, ResolvedCrossCurrencyBasis) {
    let MasterDefinition::RateIndex(sofr) = &swap.rate_index.definition else {
        panic!("the dated swap pays a rate index");
    };
    let mut estr = sofr.clone();
    estr.rate_index_id = ReferenceDataId::new("eur-estr").unwrap();
    estr.index_id = IndexId::new("EUR-ESTR").unwrap();
    estr.currency = convex_core::Currency::EUR;
    let estr_pin = ReferencePin {
        id: estr.rate_index_id.clone(),
        version: fixture::version(1),
    };
    let convention_id = ReferenceDataId::new("eurusd-xccy").unwrap();
    let mut convention = swap.convention.clone();
    let MasterDefinition::Convention(definition) = &mut convention.definition else {
        panic!("the dated swap is on a convention");
    };
    definition.convention_id = convention_id.clone();
    let ConventionSettings::Rates(rates) = &mut definition.settings else {
        panic!("the dated swap is on a rates convention");
    };
    rates.legs[0].rate = LegRate::Floating {
        rate_index: estr_pin,
    };
    rates.legs[1].notional = LegNotional::ResetsToFxForward;
    let basis = ResolvedCrossCurrencyBasis {
        convention,
        bond_rate_index: swap.rate_index.clone(),
        funding_rate_index: MasterRecord {
            definition: MasterDefinition::RateIndex(estr),
            ..swap.rate_index.clone()
        },
        calendars: swap.calendars.clone(),
    };
    let config = CrossCurrencyBasisConfig {
        convention_id,
        collateral_agreement: ReferencePin {
            id: ReferenceDataId::new("usd-csa").unwrap(),
            version: fixture::version(1),
        },
        bond_discount_curve: "D.OIS".into(),
        funding_discount_curve: "D.EURUSD".into(),
        funding_projection_curve: "P.ESTR".into(),
    };
    (config, basis)
}

/// A snapshot whose configuration names both swaps, holding both.
fn content_with_basis() -> SnapshotContent {
    let mut content = fixture::content();
    let (swap_config, swap) = dated_swap(&content);
    let (basis_config, basis) = cross_currency_basis(&swap);
    content.configuration.analytics_curves.swap_curve = Some("P.SOFR".into());
    content.configuration.dated_swap = Some(swap_config);
    content.configuration.cross_currency_basis = Some(basis_config);
    content.dated_swap = Some(Arc::new(swap));
    content.cross_currency_basis = Some(Arc::new(basis));
    content
}

/// The basis is written, read back and hashed with the snapshot. One left out, as when its
/// convention is not in force, is another snapshot, which a frame comparison tells apart.
#[test]
fn a_snapshot_holds_its_configurations_cross_currency_basis() {
    let content = content_with_basis();
    let snapshot = MarketSnapshot::new(content.clone()).unwrap();
    let read =
        serde_json::from_slice::<MarketSnapshot>(&snapshot.canonical_bytes().unwrap()).unwrap();
    assert_eq!(read, snapshot);
    assert_eq!(read.id(), snapshot.id());
    assert_eq!(
        read.content().cross_currency_basis,
        content.cross_currency_basis
    );
    assert!(snapshot.same_frame(&read));

    let mut without = content;
    without.cross_currency_basis = None;
    assert!(!snapshot.follows(&without));
    let without = MarketSnapshot::new(without).unwrap();
    assert_ne!(without.id(), snapshot.id());
    assert!(!snapshot.same_frame(&without));
}

/// A snapshot's basis is the one its configuration names, on the index of the dated swap
/// beside it. One derived from a snapshot holding it is checked against its own
/// configuration.
#[test]
fn a_snapshot_refuses_a_cross_currency_basis_its_configuration_or_dated_swap_does_not_match() {
    let content = content_with_basis();
    let snapshot = MarketSnapshot::new(content.clone()).unwrap();
    let refusal = |result: Result<MarketSnapshot, convex_ports::TraitError>| match result {
        Err(convex_ports::TraitError::InvalidInput(reason)) => reason,
        other => panic!("{:?}", other.map(|snapshot| snapshot.id().clone())),
    };
    let mut unnamed = content.clone();
    unnamed.configuration.cross_currency_basis = None;
    let not_named = "a snapshot's cross-currency basis is the one its configuration names";
    assert_eq!(refusal(MarketSnapshot::new(unnamed.clone())), not_named);
    assert_eq!(refusal(snapshot.next(unnamed)), not_named);

    let not_paid = "a snapshot's cross-currency basis pays its dated swap's index";
    let mut alone = content.clone();
    alone.dated_swap = None;
    assert_eq!(refusal(MarketSnapshot::new(alone)), not_paid);
    let mut elsewhere = content;
    let swap = Arc::make_mut(elsewhere.dated_swap.as_mut().unwrap());
    let MasterDefinition::RateIndex(index) = &mut swap.rate_index.definition else {
        panic!("the dated swap pays a rate index");
    };
    index.publication_lag_business_days = 2;
    assert_eq!(refusal(MarketSnapshot::new(elsewhere)), not_paid);
}

/// The terms no valuation prices, each refused by name.
#[test]
fn a_cross_currency_basis_floats_on_two_currencies_overnight_indices_on_one_calendar() {
    let (_, swap) = dated_swap(&fixture::content());
    let (_, basis) = cross_currency_basis(&swap);
    let known_at = fixture::time("2026-10-02T15:00:00Z");
    basis.validate(known_at).unwrap();
    let terms = basis.terms().unwrap();
    assert_eq!(
        (
            terms.bond_rate_index.currency,
            terms.funding_rate_index.currency
        ),
        (convex_core::Currency::USD, convex_core::Currency::EUR)
    );
    assert_eq!(terms.legs.bond.notional, LegNotional::ResetsToFxForward);
    assert_eq!(terms.legs.funding.notional, LegNotional::Constant);

    fn legs(basis: &mut ResolvedCrossCurrencyBasis) -> &mut Vec<LegConvention> {
        match &mut basis.convention.definition {
            MasterDefinition::Convention(convention) => match &mut convention.settings {
                ConventionSettings::Rates(rates) => &mut rates.legs,
                _ => panic!("a rates convention"),
            },
            _ => panic!("a convention"),
        }
    }
    fn funding_index(basis: &mut ResolvedCrossCurrencyBasis) -> &mut RateIndexDefinition {
        match &mut basis.funding_rate_index.definition {
            MasterDefinition::RateIndex(index) => index,
            _ => panic!("a rate index"),
        }
    }
    // The legs in the other order are the same swap.
    let mut reversed = basis.clone();
    legs(&mut reversed).reverse();
    assert_eq!(
        reversed.terms().unwrap().legs.funding,
        basis.terms().unwrap().legs.funding
    );

    type Change = fn(&mut ResolvedCrossCurrencyBasis);
    let refused: [(Change, &str); 10] = [
        (
            |basis| legs(basis).truncate(1),
            "a cross-currency basis swap's convention has two legs",
        ),
        (
            |basis| legs(basis)[0].rate = LegRate::Fixed,
            "a cross-currency basis swap's legs are floating",
        ),
        (
            |basis| legs(basis)[0].calendar_id = ReferenceDataId::new("target2").unwrap(),
            "a cross-currency basis swap's legs are on one calendar",
        ),
        (
            |basis| basis.bond_rate_index.version = fixture::version(2),
            "one leg of the cross-currency basis swap pays the dated swap's index, at the version that swap pins",
        ),
        (
            |basis| basis.funding_rate_index.version = fixture::version(2),
            "a swap holds the rate index version its floating leg pins",
        ),
        (
            |basis| funding_index(basis).kind = RateIndexKind::Term,
            "a cross-currency basis swap's legs pay overnight indices",
        ),
        (
            |basis| funding_index(basis).currency = convex_core::Currency::USD,
            "a cross-currency basis swap's legs are in two currencies",
        ),
        (
            |basis| basis.convention = basis.calendars[0].clone(),
            "a swap's convention is a convention",
        ),
        (
            |basis| funding_index(basis).calendar_id = ReferenceDataId::new("target2").unwrap(),
            "a swap holds each calendar its legs and indices name, once, in order",
        ),
        (
            |basis| basis.funding_rate_index.recorded_at = fixture::time("2026-10-02T15:00:01Z"),
            "a swap's records are recorded by the cutoff",
        ),
    ];
    for (change, reason) in refused {
        let mut basis = basis.clone();
        change(&mut basis);
        assert_eq!(
            basis.validate(known_at),
            Err(ReferenceError::InvalidInput(reason))
        );
    }
}
