//! Floating rate notes through the runtime: stored terms pinning a rate-index resource, its
//! published fixings in the durable store, and stored discount and projection recipes,
//! valued by `convex::library` at the observed clean mid, or at the discount margin a
//! note's rule quotes it by.
#[path = "support/calendars.rs"]
mod calendars;
#[path = "support/configuration_setup.rs"]
mod configuration;
#[path = "support/products.rs"]
mod products;
#[path = "support/curve_replay.rs"]
mod recipes;
#[path = "support/subscription_source.rs"]
mod subscription_source;
use configuration::{measure, runtime::*};
use convex_core::{contracts::*, Date};
use convex_engine::{
    floating_valuation::*, level_pricing::QuotedInput, snapshot::RUNTIME_MEASURES, RuntimeInput,
    RuntimePhase,
};
use convex_ports::{
    fixing::{FixingRepository, PublishedFixing},
    quote_event::QuoteField,
    reference_repository::{ReferenceChange, ReferenceCommand},
    snapshot::SnapshotRepository,
};
use products::{convention, index, published, published_between, sofr_fixing};
use rust_decimal::Decimal;
use std::str::FromStr;
use subscription_source::SubscriptionSource;

/// Version 2 of BOND-001 is the note; configuration version 2 names the projection curve.
/// The plan requests every router measure and the discount margin, over stored recipes.
async fn frn_setup(fixings: Vec<PublishedFixing>, projection_role: bool) -> Setup {
    frn_setup_from(setup().await, fixings, projection_role).await
}

/// [`frn_setup`] over `setup`, whose BOND-001 is still the fixed bullet.
async fn frn_setup_from(
    setup: Setup,
    fixings: Vec<PublishedFixing>,
    projection_role: bool,
) -> Setup {
    let bond = products::frn(fixture::bond());
    let index = index(&bond);
    note_setup(setup, bond, index, fixings, projection_role).await
}

/// [`frn_setup_from`] with `bond` as the note, on `index`.
async fn note_setup(
    mut setup: Setup,
    bond: convex_ports::reference_data::BondReferenceData,
    index: convex_ports::reference_master::MasterChange,
    fixings: Vec<PublishedFixing>,
    projection_role: bool,
) -> Setup {
    setup
        .storage
        .bonds
        .commit(
            &ReferenceCommand {
                idempotency_key: RequestId::new("frn-terms").unwrap(),
                changes: vec![ReferenceChange::Update {
                    bond: Box::new(bond.clone()),
                    expected_version: fixture::version(1),
                }],
                master_changes: vec![convention(&bond), index],
            },
            fixture::time("2025-06-01T00:00:00Z"),
        )
        .await
        .unwrap();
    if !fixings.is_empty() {
        setup.fixings.publish(&fixings).await.unwrap();
    }
    let mut config = fixture::config();
    config.version = 2;
    config.analytics_curves.frn_reference_curve =
        projection_role.then(|| convex_core::ids::CurveId::new("USD-SOFR-PROJECTION"));
    setup.storage.configs.save(&config).await.unwrap();
    let plan = &mut setup.plan;
    plan.assembly.instruments[0].version = fixture::version(2);
    plan.assembly.configuration.version = fixture::version(2);
    plan.assembly.curves.clear();
    plan.assembly.curve_recipes = vec![
        recipes::record(recipes::recipe()),
        recipes::record(products::projection(recipes::recipe())),
    ];
    plan.assembly
        .required_curves
        .push(CurveId::new("USD-SOFR-PROJECTION").unwrap());
    plan.measures = RUNTIME_MEASURES
        .iter()
        .chain(["discount_margin_mid"].iter())
        .map(|m| MeasureId::new(*m).unwrap())
        .collect();
    setup
}
/// [`frn_setup`] with every fixing, the note quoted by its discount margin: a
/// `discount_margin` rule, and the plan reading the rule's field, `mid_spread`, holding
/// `margin`.
async fn margin_setup(margin: Decimal) -> Setup {
    let mut setup = frn_setup(published(), true).await;
    setup
        .storage
        .bonds
        .commit(
            &ReferenceCommand {
                idempotency_key: RequestId::new("frn-margin-rule").unwrap(),
                changes: vec![],
                master_changes: vec![products::pricing_rule(
                    "BOND-001",
                    serde_json::json!({"kind": "discount_margin"}),
                )],
            },
            fixture::time("2025-06-02T00:00:00Z"),
        )
        .await
        .unwrap();
    let plan = &mut setup.plan;
    products::quote_in(
        &mut plan.assembly.quotes[0],
        &mut plan.seed_events[0],
        QuoteField::MidSpread,
        margin,
    );
    setup
}

/// The note's discount and projection recipes.
fn note_recipes() -> [serde_json::Value; 2] {
    [recipes::recipe(), products::projection(recipes::recipe())]
}

/// A started captured runtime over `setup`'s plan, with its discount and projection
/// recipes stored and configuration version 2 activated.
async fn request_runtime(setup: &Setup) -> std::sync::Arc<convex_engine::PricingEngine> {
    configuration::request_runtime(setup, note_recipes().map(recipes::record).to_vec()).await
}

async fn run(setup: &Setup) -> Vec<convex_ports::runtime::PublishedValuation> {
    let engine = make_engine(
        setup,
        archive(setup),
        setup.plan.clone(),
        setup.store.clone(),
        RuntimeInput::Captured,
    );
    engine.start().await.unwrap();
    let published = engine.runtime_results();
    engine.shutdown().await.unwrap();
    published
}

#[tokio::test]
async fn a_stored_sofr_note_publishes_its_discount_margin_from_derived_fixings() {
    let setup = frn_setup(published(), true).await;
    let outcome = run(&setup).await;
    assert_eq!(outcome.len(), 1);
    let result = &outcome[0].result;
    assert_eq!(
        result.status(),
        ResultStatus::Complete,
        "{:?}",
        result.errors()
    );
    assert_eq!(
        result.provenance().model_version.as_str(),
        FLOATING_SNAPSHOT_MODEL
    );
    // The note answers only the plan measures its model publishes.
    let names: Vec<_> = result.results().keys().map(|m| m.as_str()).collect();
    let mut expected = FLOATING_MEASURES.to_vec();
    expected.sort_unstable();
    assert_eq!(names, expected);
    let value = |name: &str| {
        result.results()[&MeasureId::new(name).unwrap()]
            .value
            .clone()
    };
    let MeasureValue::Price(clean) = value("clean_price_mid") else {
        panic!("observed clean mid")
    };
    assert_eq!(clean.value().decimal(), Decimal::from_str("99.25").unwrap());
    let model = |name: &str| measure(result, name);
    assert!(matches!(
        value("discount_margin_mid"),
        MeasureValue::ModelBps(_)
    ));
    assert!(model("discount_margin_mid").is_finite());
    assert!(model("accrued_interest") > 0.0);
    // Its rate risk, from both curves moved together, and that over the dirty price. It
    // compounds in arrears, so the projected growth to each payment nearly offsets its
    // discounting: what is left is far smaller than the margin's CS01, and below par a
    // basis point up in both curves shrinks the annuity of a margin above the spread.
    let dv01 = model("dv01_mid");
    assert!(dv01.abs() < model("cs01_mid") / 10.0, "{dv01}");
    assert!(
        (model("effective_duration_mid") - dv01 * 1e4 / model("dirty_price_mid")).abs() < 1e-12
    );
    // The solve reprices the observed clean mid to its 1e-9 price tolerance.
    assert!((model("dirty_price_mid") - 99.25 - model("accrued_interest")).abs() < 1e-8);
    // The snapshot holds exactly the due observations, from the current period's
    // lookback to Thursday, each found in the store; Friday's own fixing is forecast.
    let snapshot = setup
        .snapshots
        .get(&result.provenance().snapshot_id)
        .await
        .unwrap()
        .unwrap();
    let fixings = &snapshot.content().fixings;
    assert!(fixings.iter().all(|f| f.fixing.is_some()));
    assert_eq!(
        fixings.first().unwrap().key.observation_date.date(),
        Date::parse("2026-07-13").unwrap()
    );
    assert_eq!(
        fixings.last().unwrap().key.observation_date.date(),
        Date::parse("2026-10-01").unwrap()
    );
    assert!(result
        .provenance()
        .input_versions
        .iter()
        .any(|v| v.kind.as_str() == "rate_index" && v.id.as_str() == "usd-sofr"));
}

/// On a curve the library's joint move refuses, a projection curve in annually
/// compounded zeros here, a note's rate risk fails with the library's reason and every
/// other measure publishes.
#[tokio::test]
async fn a_note_on_curves_the_joint_move_refuses_publishes_all_but_its_rate_risk() {
    let mut annual = products::projection(recipes::recipe());
    annual["source"] = serde_json::json!({"Nodes": annual["source"]["FlatForward"]["nodes"]});
    annual["representation"] = serde_json::json!({"ZeroRates":{"compounding":"Annual"}});
    annual["interpolation"] = "Linear".into();
    annual["extrapolation"] = "Flat".into();
    let mut setup = frn_setup(published(), true).await;
    setup.plan.assembly.curve_recipes[1] = recipes::record(annual);
    let outcome = run(&setup).await;
    let result = &outcome[0].result;
    assert_eq!(result.status(), ResultStatus::Partial);
    let failed: Vec<_> = result
        .errors()
        .iter()
        .map(|error| {
            assert_eq!(error.code(), ErrorCode::InvalidInput, "{error:?}");
            assert!(error.message().contains("continuous-zero"), "{error:?}");
            error.field().unwrap()
        })
        .collect();
    assert_eq!(failed, ["dv01_mid", "effective_duration_mid"]);
    let published: Vec<_> = result.results().keys().map(|m| m.as_str()).collect();
    let mut expected: Vec<_> = FLOATING_MEASURES
        .into_iter()
        .filter(|m| !failed.contains(m))
        .collect();
    expected.sort_unstable();
    assert_eq!(published, expected);
}

#[tokio::test]
async fn a_missing_due_fixing_or_projection_curve_publishes_the_reason() {
    // A due fixing absent from the store stays explicit, so the snapshot is incomplete,
    // and so are the note's own inputs.
    let mut fixings = published();
    fixings.retain(|f| f.key.observation_date.date() != Date::parse("2026-09-15").unwrap());
    let setup = frn_setup(fixings, true).await;
    let outcome = run(&setup).await;
    let result = &outcome[0].result;
    assert_eq!(result.status(), ResultStatus::Failed);
    assert_eq!(result.quality(), DataQuality::Invalid);
    let snapshot = setup
        .snapshots
        .get(&result.provenance().snapshot_id)
        .await
        .unwrap()
        .unwrap();
    assert!(snapshot.content().fixings.iter().any(|f| f.fixing.is_none()
        && f.key.observation_date.date() == Date::parse("2026-09-15").unwrap()));
    // Without the configuration's projection curve, every measure says so.
    let setup = frn_setup(published(), false).await;
    let outcome = run(&setup).await;
    let result = &outcome[0].result;
    assert_eq!(result.status(), ResultStatus::Failed);
    assert_eq!(result.errors().len(), FLOATING_MEASURES.len());
    for error in result.errors() {
        assert_eq!(error.code(), ErrorCode::UnsupportedConvention);
        assert!(
            error.message().contains("frn_reference_curve"),
            "{}",
            error.message()
        );
    }
}
#[tokio::test]
async fn plans_accept_the_discount_margin_and_still_refuse_measures_no_model_publishes() {
    let setup = frn_setup(published(), true).await;
    setup.plan.validate().unwrap();
    let mut unknown = setup.plan.clone();
    unknown
        .measures
        .push(MeasureId::new("yield_to_worst_mid").unwrap());
    assert!(unknown.validate().is_err());
}

/// A request-time valuation of the stored note at the stream's cutoff, settlement
/// and mark gives the stream's values, and with a due fixing missing from the store it
/// fails as the stream does.
#[tokio::test]
async fn a_request_time_note_valuation_matches_the_stream_and_fails_as_it_does() {
    let mut missing = published();
    missing.retain(|f| f.key.observation_date.date() != Date::parse("2026-09-15").unwrap());
    for (fixings, complete) in [(published(), true), (missing, false)] {
        let setup = frn_setup(fixings, true).await;
        let engine = request_runtime(&setup).await;
        let stream = engine.runtime_results()[0].result.clone();
        let valued =
            configuration::value_at(&engine, &stream, setup.plan.settlement_date, Some("99.25"))
                .await
                .unwrap();
        engine.shutdown().await.unwrap();
        let result = valued.result.envelope();
        assert_complete(result, complete);
        assert_eq!(result.status(), stream.status());
        assert_eq!(result.quality(), stream.quality());
        assert_eq!(result.results(), stream.results());
        assert_eq!(result.errors(), stream.errors());
        assert_eq!(valued.curves.len(), 2, "{:?}", valued.curves);
    }
}

/// A runtime settling on Friday 10 July is owed the coupon from 15 April, paid on the
/// 17th, though its cutoff is 2 October: its snapshot pins that coupon's fixings from 13
/// April, as its valuation reads them. With them published the note is valued; with
/// April's missing from the store the snapshot holds them missing, and the note is invalid.
#[tokio::test]
async fn a_runtime_settling_before_a_payment_pins_that_coupons_fixings() {
    let april = Date::parse("2026-04-13").unwrap();
    for (first, complete) in [("2026-04-01", true), ("2026-07-01", false)] {
        let mut setup = frn_setup(published_between(first, "2026-10-01"), true).await;
        setup.plan.settlement_date = BusinessDate::parse("2026-07-10").unwrap();
        // Curves from the settlement discount its payments.
        let recorded = setup.plan.assembly.as_of.datetime() - chrono::Duration::hours(1);
        let recorded = UtcTimestamp::from_datetime(recorded).unwrap();
        for record in &mut setup.plan.assembly.curve_recipes {
            recipes::start_on(record, "2026-07-10", recorded);
        }
        let outcome = run(&setup).await;
        let result = &outcome[0].result;
        assert_complete(result, complete);
        let snapshot = setup
            .snapshots
            .get(&result.provenance().snapshot_id)
            .await
            .unwrap()
            .unwrap();
        let held = snapshot
            .content()
            .fixings
            .iter()
            .find(|f| f.key.observation_date.date() == april)
            .unwrap();
        assert_eq!(held.fixing.is_some(), complete);
    }
}

/// A request settling on Friday 16 October is owed the coupon from 15 July, paid on Monday
/// the 19th, though its cutoff is the 20th: its snapshot pins that coupon's fixings from 13
/// July, as its valuation reads them. With them published the note is valued; with 13
/// July's missing from the store it is invalid.
#[tokio::test]
async fn a_request_settling_before_a_payment_pins_that_coupons_fixings() {
    let all = published_between("2026-07-01", "2026-10-19");
    let mut missing = all.clone();
    missing.retain(|f| f.key.observation_date.date() != Date::parse("2026-07-13").unwrap());
    for (fixings, complete) in [(all, true), (missing, false)] {
        let setup = frn_setup(fixings, true).await;
        let cutoffs = ["2026-10-20T15:00:00Z"];
        let results = valued_over_curves_from(&setup, "2026-10-16", "2026-10-16", &cutoffs).await;
        assert_complete(&results[0], complete);
    }
}

/// A Live note whose projection curve starts after its date carries, for each observation
/// awaiting publication, the latest fixing due, so its measures are indicative. Its result
/// expires at the index's next publication, when the fixing it carries moves, unless its
/// inputs, fresh for a day, expire first.
#[tokio::test]
async fn a_live_note_carrying_a_fixing_expires_when_its_carry_or_inputs_do() {
    for (now, expires_at) in [
        // On a Wednesday the carry ends first: Wednesday's fixing publishes Thursday.
        ("2026-10-14T15:00:00Z", "2026-10-15T13:00:00Z"),
        // On a Friday the inputs expire first: Friday's fixing publishes on Monday.
        ("2026-10-16T15:00:00Z", "2026-10-17T15:00:00Z"),
    ] {
        let now = fixture::time(now);
        let valued = value_live_carrying(now).await;
        let provenance = valued.result.provenance();
        // The runtime read its clock, not the wall's.
        for read in [provenance.valuation_time, provenance.calculated_at] {
            assert_eq!(read.datetime().date_naive(), now.datetime().date_naive());
        }
        assert_measure_quality(
            std::slice::from_ref(&valued.result),
            &[DataQuality::Indicative],
        );
        assert_eq!(valued.live_valid_until, Some(fixture::time(expires_at)));
    }
}

/// The note valued by a Live runtime whose clock starts at `now`, over curves that start
/// the next day, on one quote at `now`. Its quote and curves are fresh for a day.
async fn value_live_carrying(
    now: UtcTimestamp,
) -> std::sync::Arc<convex_ports::runtime::PublishedValuation> {
    use convex_core::calendars::{Calendar, SIFMACalendar};
    let today = Date::from(now.datetime().date_naive());
    let mut fixings = published_between("2026-07-01", &today.to_string());
    fixings.retain(|fixing| fixing.published_at <= now);
    let setup = frn_setup(fixings, true).await;
    let curves_start = today.add_days(1);
    let settlement =
        BusinessDate::try_from(SIFMACalendar::new().next_business_day(curves_start)).unwrap();
    let (engine, source) = live_note(&setup, now, &curves_start.to_string(), settlement).await;
    let mut updates = engine.subscribe_results();
    let stamp = now.datetime().timestamp_millis();
    source.send(fixture::event(1, stamp, stamp, "99.25"));
    let valued = tokio::time::timeout(std::time::Duration::from_secs(10), updates.recv())
        .await
        .unwrap()
        .unwrap();
    engine.shutdown().await.unwrap();
    valued
}

/// A started Live runtime over `setup`'s note settling on `settlement`, its clock starting at
/// `now` and its curves on `curves_start`, and the source of its quotes. Its quote and curves
/// are fresh for a day.
async fn live_note(
    setup: &Setup,
    now: UtcTimestamp,
    curves_start: &str,
    settlement: BusinessDate,
) -> (
    std::sync::Arc<convex_engine::PricingEngine>,
    std::sync::Arc<SubscriptionSource>,
) {
    let mut plan = setup.plan.clone();
    plan.mode = convex_ports::configuration::RuntimeMode::Live;
    plan.seed_events.clear();
    (plan.assembly.as_of, plan.assembly.known_at) = (now, now);
    plan.settlement_date = settlement;
    let fresh = 86_400_000;
    plan.assembly.quotes[0].max_age_ms = fresh;
    for record in &mut plan.assembly.curve_recipes {
        recipes::start_on(record, curves_start, now);
        record.max_age_ms = fresh;
    }
    let source = std::sync::Arc::new(SubscriptionSource::new());
    let engine = make_engine_on(
        std::sync::Arc::new(ShiftedClock::starting_at(now)),
        setup,
        archive(setup),
        plan,
        setup.store.clone(),
        RuntimeInput::Live(source.clone()),
    );
    engine.start().await.unwrap();
    (engine, source)
}

/// The note valued at request time at a clean mid of 99.25 for `settlement`, at each of
/// `cutoffs`, over discount and projection curves starting on `start`, recorded an hour
/// before the first cutoff.
async fn valued_over_curves_from(
    setup: &Setup,
    start: &str,
    settlement: &str,
    cutoffs: &[&str],
) -> Vec<ResultEnvelope> {
    let engine = request_runtime(setup).await;
    let recorded = fixture::time(cutoffs[0]).datetime() - chrono::Duration::hours(1);
    let recorded = UtcTimestamp::from_datetime(recorded).unwrap();
    for recipe in note_recipes() {
        let mut record = recipes::record(recipe);
        recipes::start_on(&mut record, start, recorded);
        record.version = fixture::version(8);
        setup.storage.curves.save_recipe(&record).await.unwrap();
    }
    let mut results = Vec::new();
    for cutoff in cutoffs {
        let valued = configuration::value_known_at(
            &engine,
            &InstrumentId::new(fixture::bond().instrument_id.as_str()).unwrap(),
            BusinessDate::try_from(Date::parse(settlement).unwrap()).unwrap(),
            fixture::time(cutoff),
            Some(QuotedInput::Price(Decimal::from_str("99.25").unwrap())),
        )
        .await
        .unwrap();
        assert!(valued
            .curves
            .iter()
            .all(|(_, version)| *version == fixture::version(8)));
        results.push(valued.result.envelope().clone());
    }
    engine.shutdown().await.unwrap();
    results
}

/// `result` complete with inputs of `Valid` quality when `is_complete`, else incomplete
/// with `Invalid` inputs.
fn assert_complete(result: &ResultEnvelope, is_complete: bool) {
    assert_eq!(
        result.status() == ResultStatus::Complete,
        is_complete,
        "{:?}",
        result.errors()
    );
    let quality = if is_complete {
        DataQuality::Valid
    } else {
        DataQuality::Invalid
    };
    assert_eq!(result.quality(), quality);
}

/// Each result complete with inputs of `Valid` quality, and its measures of quality
/// `measures`.
fn assert_measure_quality(results: &[ResultEnvelope], measures: &[DataQuality]) {
    for (result, quality) in results.iter().zip(measures) {
        assert_eq!(
            result.status(),
            ResultStatus::Complete,
            "{:?}",
            result.errors()
        );
        assert_eq!(result.quality(), DataQuality::Valid);
        assert!(result.results().values().all(|m| m.quality == *quality));
    }
}

/// Curves that start on Monday cannot forecast Friday's SOFR, due at 13:00 that day: until
/// it is held a request values the note on Thursday's, the latest due, and every measure is
/// indicative while the result keeps its inputs' quality. Friday's own fixing is read once it
/// is held, posted before its hour, at it or after it, and the measures are valid. The hour
/// alone moves nothing.
#[tokio::test]
async fn a_note_carries_the_latest_due_fixing_until_its_own_is_held() {
    let cutoffs = [
        "2026-10-05T12:30:00Z",
        "2026-10-05T12:59:59Z",
        "2026-10-05T13:00:00Z",
        "2026-10-05T13:20:00Z",
    ];
    for (posted_at, held_from) in [
        ("2026-10-05T12:30:00Z", 0),
        ("2026-10-05T13:00:00Z", 2),
        ("2026-10-05T13:20:00Z", 3),
    ] {
        let friday = sofr_fixing("2026-10-02", "0.044", posted_at);
        let setup = frn_setup(published().into_iter().chain([friday]).collect(), true).await;
        let results = valued_over_curves_from(&setup, "2026-10-05", "2026-10-06", &cutoffs).await;
        let (carried, held) = results.split_at(held_from);
        assert_measure_quality(carried, &[DataQuality::Indicative; 3]);
        assert_measure_quality(held, &[DataQuality::Valid; 4]);
        for results in [carried, held] {
            let first = results.first().map(ResultEnvelope::results);
            assert!(results.iter().all(|result| Some(result.results()) == first));
        }
        // Friday's own fixing, 10 bp over Thursday's, moves the margin solved from the price.
        let margin = |result| measure(result, "discount_margin_mid");
        assert!(carried
            .iter()
            .all(|result| margin(result) != margin(&held[0])));
    }
}

/// Friday's SOFR, never posted, is waited for until Monday's own falls due on Tuesday at
/// 13:00: from then the note fails on it, though Monday's is held.
#[tokio::test]
async fn a_note_fails_once_the_fixing_after_a_late_one_falls_due() {
    let monday = sofr_fixing("2026-10-05", "0.044", "2026-10-06T13:00:00Z");
    let setup = frn_setup(published().into_iter().chain([monday]).collect(), true).await;
    let cutoffs = ["2026-10-06T12:59:59Z", "2026-10-06T13:00:00Z"];
    let results = valued_over_curves_from(&setup, "2026-10-06", "2026-10-07", &cutoffs).await;
    assert_measure_quality(&results[..1], &[DataQuality::Indicative]);
    assert_complete(&results[1], false);
    let errors = results[1].errors();
    assert!(errors
        .iter()
        .all(|error| error.code() == ErrorCode::MissingMarketData));
}

/// A Live runtime lists the fixing its note waits for past its hour, and what the note is
/// valued on meanwhile, and no longer once it is held.
#[tokio::test]
async fn a_live_runtime_lists_a_late_fixing_until_it_is_held() {
    let now = fixture::time("2026-10-05T13:05:00Z");
    let setup = frn_setup(published(), true).await;
    let settlement = BusinessDate::parse("2026-10-06").unwrap();
    let (engine, source) = live_note(&setup, now, "2026-10-05", settlement).await;
    let mut updates = engine.subscribe_results();
    let mut value = async |sequence, received_at: &str| {
        let stamp = fixture::time(received_at).datetime().timestamp_millis();
        source.send(fixture::event(sequence, stamp, stamp, "99.25"));
        let update = tokio::time::timeout(std::time::Duration::from_secs(10), updates.recv());
        update.await.unwrap().unwrap().result.clone()
    };
    let late = value(1, "2026-10-05T13:05:00Z").await;
    assert_measure_quality(&[late], &[DataQuality::Indicative]);
    let health = engine.runtime_health();
    assert_eq!(health.phase, RuntimePhase::Ready);
    assert_eq!(
        serde_json::to_value(&health.late_fixings).unwrap(),
        serde_json::json!([{
            "index_id": "USD-SOFR",
            "observation_date": "2026-10-02",
            "due_at": "2026-10-05T13:00:00Z",
            "stand_in": {"carried": {"from": "2026-10-01"}},
        }])
    );

    let friday = sofr_fixing("2026-10-02", "0.044", "2026-10-05T13:05:00Z");
    setup.fixings.publish(&[friday]).await.unwrap();
    let held = value(2, "2026-10-05T13:05:01Z").await;
    assert_measure_quality(&[held], &[DataQuality::Valid]);
    assert_eq!(engine.runtime_health().late_fixings, []);
    engine.shutdown().await.unwrap();
}

/// A term note fixed a business day before each reset and published two business days
/// after the fixing: on Friday 16 October, before 13:00, the coupon from Thursday awaits
/// Wednesday's fixing, and curves starting on Friday cannot forecast a rate from Thursday.
/// It carries Tuesday's, which no coupon of the note reads, so the snapshot holds it only
/// for the carry; without it the note fails.
#[tokio::test]
async fn a_term_note_pins_the_fixing_it_carries() {
    let (bond, term) = term_note();
    let tuesday = sofr_fixing("2026-10-13", "0.043", "2026-10-15T13:00:00Z");
    let cutoffs = ["2026-10-16T12:59:59Z"];
    for (fixings, complete) in [(vec![tuesday], true), (vec![], false)] {
        let fixings = published().into_iter().chain(fixings).collect();
        let setup = note_setup(setup().await, bond.clone(), term.clone(), fixings, true).await;
        let results = valued_over_curves_from(&setup, "2026-10-16", "2026-10-20", &cutoffs).await;
        if complete {
            assert_measure_quality(&results, &[DataQuality::Indicative]);
        } else {
            assert_eq!(results[0].status(), ResultStatus::Failed);
            assert!(results[0]
                .errors()
                .iter()
                .all(|error| error.code() == ErrorCode::MissingMarketData));
        }
    }
}

/// The term note's own Wednesday fixing is read once it is known, though not yet due. A final
/// one, published early, ends the carry, so the snapshot does not pin Tuesday's; a preliminary
/// one does not, since the library values only final fixings, and it is not pinned.
#[tokio::test]
async fn a_known_final_fixing_ends_the_carry_and_a_preliminary_one_does_not() {
    let (bond, term) = term_note();
    let wednesday = sofr_fixing("2026-10-14", "0.044", "2026-10-16T12:00:00Z");
    let mut preliminary = wednesday.clone();
    preliminary.is_preliminary = true;
    let tuesday = sofr_fixing("2026-10-13", "0.043", "2026-10-15T13:00:00Z");
    for (own, is_carried) in [(wednesday.clone(), false), (preliminary, true)] {
        let fixings = published()
            .into_iter()
            .chain([own, tuesday.clone()])
            .collect();
        let setup = note_setup(setup().await, bond.clone(), term.clone(), fixings, true).await;
        let mut assembly = setup.plan.assembly.clone();
        let cutoff = fixture::time("2026-10-16T12:59:59Z");
        (assembly.as_of, assembly.known_at) = (cutoff, cutoff);
        assembly.settlement_date = Some(setup.plan.settlement_date);
        let recorded =
            UtcTimestamp::from_datetime(cutoff.datetime() - chrono::Duration::hours(1)).unwrap();
        for record in &mut assembly.curve_recipes {
            recipes::start_on(record, "2026-10-16", recorded);
        }
        let assembler = convex_engine::snapshot::SnapshotAssembler::new(
            setup.storage.bonds.clone(),
            setup.storage.configs.clone(),
            setup.fixings.clone(),
            setup.snapshots.clone(),
        );
        let snapshot = assembler.resolve(&assembly, &[]).await.unwrap();
        let held = |key| snapshot.content().fixings.iter().any(|f| &f.key == key);
        assert_eq!(held(&wednesday.key), !is_carried);
        assert_eq!(held(&tuesday.key), is_carried);
    }
}

/// A term note fixed a business day before each reset and published two business days
/// after the fixing, and its index.
fn term_note() -> (
    convex_ports::reference_data::BondReferenceData,
    convex_ports::reference_master::MasterChange,
) {
    let mut bond = products::frn(fixture::bond());
    bond.floating_terms.as_mut().unwrap().index =
        convex_core::ids::FloatingRateIndex::TermSofr(convex_core::ids::Tenor::Months(3));
    let mut term = index(&bond);
    let convex_ports::reference_master::MasterDefinition::RateIndex(index) = &mut term.definition
    else {
        panic!("a rate index")
    };
    index.kind = convex_ports::reference_master::RateIndexKind::Term;
    index.publication_lag_business_days = 2;
    index.conventions = convex_ports::reference_master::FloatingConventions {
        fixing_offset_business_days: Some(-1),
        ..Default::default()
    };
    (bond, term)
}

/// A stored note's entitled cash between two settlement dates, resolved from its pinned
/// version: none when no payment falls between them, and not projected across one, since
/// a floating coupon needs its fixings. The note pays 15 October 2026 two business days
/// late.
#[tokio::test]
async fn a_notes_entitled_cash_is_projected_only_when_no_payment_falls_between() {
    let setup = frn_setup(published(), true).await;
    let engine = request_runtime(&setup).await;
    let note = products::frn(fixture::bond());
    let calendars = [calendars::fixture_sifma()].into_iter().collect();
    let cash = |from: &str, to: &str| {
        engine.entitled_cash(
            fixture::version(2),
            &note,
            &calendars,
            Date::parse(from).unwrap(),
            Date::parse(to).unwrap(),
        )
    };
    assert_eq!(
        cash("2026-10-20", "2026-11-20").await.unwrap(),
        Some(Decimal::ZERO)
    );
    assert_eq!(cash("2026-10-06", "2026-10-20").await.unwrap(), None);
    // The payment date itself: a holder settling on it is not owed the coupon.
    assert_eq!(
        cash("2026-10-19", "2026-10-20").await.unwrap(),
        Some(Decimal::ZERO)
    );
    engine.shutdown().await.unwrap();
}

/// A note quoted by its discount margin is priced at it in Live: the margin solved from a
/// clean mid gives that mid back, with the same accrued and dirty price, and the margin
/// as quoted. A request at the stream's cutoff gives the stream's values from the margin,
/// and the margin back from the price. A margin out of range is refused by a request and
/// fails every measure in Live.
#[tokio::test]
async fn a_note_quoted_by_its_discount_margin_is_priced_at_it_in_live_and_at_request_time() {
    let by_price = run(&frn_setup(published(), true).await).await[0]
        .result
        .clone();
    let solved = measure(&by_price, "discount_margin_mid");
    let level = Decimal::from_f64_retain(solved).unwrap();
    let setup = margin_setup(level).await;
    let engine = request_runtime(&setup).await;
    let stream = engine.runtime_results()[0].result.clone();
    assert_eq!(
        stream.status(),
        ResultStatus::Complete,
        "{:?}",
        stream.errors()
    );
    assert_eq!(
        stream.provenance().model_version.as_str(),
        FLOATING_SNAPSHOT_MODEL
    );
    assert!((measure(&stream, "clean_price_mid") - 99.25).abs() < 1e-9);
    for name in ["dirty_price_mid", "accrued_interest"] {
        assert!(
            (measure(&stream, name) - measure(&by_price, name)).abs() < 1e-9,
            "{name}"
        );
    }
    assert_eq!(measure(&stream, "discount_margin_mid"), solved);

    let settlement = setup.plan.settlement_date;
    let at = |mark| configuration::value_quoted_at(&engine, &stream, settlement, Some(mark));
    let by_margin = at(QuotedInput::Level(level)).await.unwrap();
    assert_eq!(by_margin.result.envelope().results(), stream.results());
    let priced = at(QuotedInput::Price(Decimal::from_str("99.25").unwrap()))
        .await
        .unwrap();
    let priced = priced.result.envelope();
    assert!((measure(priced, "discount_margin_mid") - solved).abs() < 1e-9);
    // A request's margin out of range is refused before anything is valued.
    let refused = at(QuotedInput::Level(Decimal::from(6000)))
        .await
        .err()
        .unwrap();
    assert!(
        refused.to_string().contains("basis points of margin"),
        "{refused}"
    );
    engine.shutdown().await.unwrap();

    // A Live margin out of range fails every measure, saying why.
    let outcome = run(&margin_setup(Decimal::from(6000)).await).await;
    let result = &outcome[0].result;
    assert_eq!(result.status(), ResultStatus::Failed);
    assert_eq!(result.errors().len(), FLOATING_MEASURES.len());
    assert!(result.errors().iter().all(|error| {
        error.code() == ErrorCode::InvalidInput
            && error.message().contains("basis points of margin")
    }));
}

/// A note with no rule is quoted by price: a quote holding only a spread is not read as
/// its margin, and the note is not valued.
#[tokio::test]
async fn a_note_with_no_rule_is_not_valued_from_a_spread() {
    let mut setup = frn_setup(published(), true).await;
    let plan = &mut setup.plan;
    products::quote_in(
        &mut plan.assembly.quotes[0],
        &mut plan.seed_events[0],
        QuoteField::MidSpread,
        Decimal::from(51),
    );
    let outcome = run(&setup).await;
    let result = &outcome[0].result;
    assert_eq!(result.status(), ResultStatus::Failed);
    assert_eq!(result.errors().len(), FLOATING_MEASURES.len());
    assert!(result
        .errors()
        .iter()
        .all(|error| error.code() == ErrorCode::InvalidInput));
}

/// A rule committed while BOND-001 was a fixed bullet, naming a benchmark set, does not
/// price it once its terms are a floating rate note: each measure is refused, saying why.
#[tokio::test]
async fn a_rule_the_note_no_longer_takes_refuses_its_measures() {
    let setup = setup().await;
    let mut treasury = fixture::bond();
    treasury.instrument_id = convex_core::ids::InstrumentId::new("UST-10Y");
    treasury.issuer_type = convex_ports::reference_data::IssuerType::Sovereign;
    treasury.cusip = Some("91282CBB6".into());
    treasury.isin = None;
    let effective = serde_json::json!({"from": "2025-01-01T00:00:00Z", "until": null});
    let provenance = serde_json::json!({"source": "desk", "evidence_reference": "frn-test"});
    let master = |kind: &str, definition: serde_json::Value| {
        serde_json::from_value(serde_json::json!({
            "expected_version": null,
            "definition": {"kind": kind, "definition": definition},
        }))
        .unwrap()
    };
    setup
        .storage
        .bonds
        .commit(
            &ReferenceCommand {
                idempotency_key: RequestId::new("bullet-rule").unwrap(),
                changes: vec![ReferenceChange::Create {
                    bond: Box::new(treasury),
                }],
                master_changes: vec![
                    master(
                        "benchmark_set",
                        serde_json::json!({
                            "benchmark_set_id": "UST-10",
                            "currency": "USD",
                            "securities": [{"tenor": "10Y", "instrument_id": "UST-10Y", "version": 1}],
                            "effective": effective,
                            "provenance": provenance,
                        }),
                    ),
                    master(
                        "pricing_rule",
                        serde_json::json!({
                            "instrument_id": "BOND-001",
                            "method": {"kind": "price"},
                            "benchmark_set_id": "UST-10",
                            "effective": effective,
                            "provenance": provenance,
                        }),
                    ),
                ],
            },
            fixture::time("2025-03-01T00:00:00Z"),
        )
        .await
        .unwrap();
    let setup = frn_setup_from(setup, published(), true).await;
    let outcome = run(&setup).await;
    let result = &outcome[0].result;
    assert_eq!(result.status(), ResultStatus::Failed);
    assert!(result.errors().iter().all(|error| {
        error.code() == ErrorCode::InvalidInput && error.message().contains("only a fixed bullet")
    }));
}
