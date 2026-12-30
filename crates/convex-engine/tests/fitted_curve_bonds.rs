//! A floating rate note and a callable quoted on HW1F trees, valued by the runtime on a SOFR
//! curve fitted to a swap, futures and longer swaps: the independent values of
//! `tests/scripts/fitted_curve_bond_reference.py`.
#[path = "support/configuration_setup.rs"]
mod configuration;
#[path = "support/products.rs"]
mod products;
#[path = "support/rates_fixtures.rs"]
mod rates;

use std::collections::BTreeMap;

use configuration::{measure, runtime};
use convex_core::contracts::*;
use convex_core::daycounts::DayCountConvention;
use convex_core::Date;
use convex_engine::floating_valuation::{FLOATING_MEASURES, FLOATING_SNAPSHOT_MODEL};
use convex_engine::optional_valuation::{OPTIONAL_MEASURES, OPTIONAL_SNAPSHOT_MODEL};
use convex_engine::RuntimeInput;
use convex_ports::fixing::{FixingRepository, PublishedFixing};
use convex_ports::quote_event::QuoteField;
use convex_ports::reference_data::{BondReferenceData, CallScheduleEntry};
use convex_ports::reference_master::{CallStyle, MasterChange, MasterDefinition};
use convex_ports::reference_repository::{ReferenceChange, ReferenceCommand};
use rates::{sofr_fixing_at, sofr_group, Rates, SofrInstrument};
use runtime::fixture;
use rust_decimal::Decimal;
use serde::Deserialize;

/// The script's values, per 100 of face.
#[derive(Deserialize)]
struct Reference {
    known_at: String,
    settlement: String,
    nodes: Vec<SofrInstrument>,
    notes: Vec<Note>,
    callable: Callable,
}

#[derive(Deserialize)]
struct Note {
    id: String,
    /// The time of day, in UTC, each rate is published on the next business day.
    publication: String,
    is_fixing_carried: bool,
    published: BTreeMap<String, String>,
    margin_bps: String,
    clean: String,
    dirty: String,
    accrued: String,
    cs01: String,
    dv01: String,
}

#[derive(Deserialize)]
struct Callable {
    oas_bps: f64,
    exercise_date: String,
    clean: f64,
    dirty: f64,
    accrued: f64,
    duration: f64,
    convexity: f64,
    pv01: f64,
}

fn reference() -> Reference {
    serde_json::from_str(include_str!("fixtures/fitted-curve-bonds.json")).unwrap()
}

impl Note {
    /// SOFR published at this case's time, and the rates of it published by then.
    fn sofr(&self) -> (Rates, Vec<PublishedFixing>) {
        let mut rates = Rates::new();
        let hour: u32 = self.publication[..2].parse().unwrap();
        rates.rate_index_mut("USD.SOFR").publication_utc_seconds = hour * 3_600;
        let published = self.published.iter();
        let published = published.map(|(date, rate)| sofr_fixing_at(date, rate, &self.publication));
        (rates, published.collect())
    }
}

/// `bond` at a clean price of `clean`, valued by a captured runtime for `measures` on
/// `reference`'s curve as fitted on `case`'s rates: `D.OIS`, with its projection `P.SOFR`.
async fn valued_on_fitted_curve(
    reference: &Reference,
    case: &Note,
    bond: BondReferenceData,
    clean: Decimal,
    measures: &[&str],
) -> ResultEnvelope {
    let (mut rates, published) = case.sofr();
    let nodes = reference.nodes.iter().map(|node| node.node(&mut rates));
    let group = sofr_group(nodes.collect());
    let built = rates::build_group_at(&rates, group, &reference.known_at, &published).unwrap();
    let capture = rates::only_capture(&built.instances).clone();

    let mut setup = runtime::setup().await;
    // What a note reads of the records the curve is fitted from: its index and its calendar.
    let records = rates.references.values().filter(|definition| {
        matches!(
            definition,
            MasterDefinition::RateIndex(_) | MasterDefinition::Calendar(_)
        )
    });
    let records = records.map(|definition| MasterChange {
        expected_version: None,
        definition: definition.clone(),
    });
    let command = ReferenceCommand {
        idempotency_key: RequestId::new("bond-and-curve-records").unwrap(),
        changes: vec![ReferenceChange::Update {
            bond: Box::new(bond.clone()),
            expected_version: fixture::version(1),
        }],
        master_changes: records.chain([products::convention(&bond)]).collect(),
    };
    let stored_at = fixture::time("2025-06-01T00:00:00Z");
    let bonds = &setup.storage.bonds;
    bonds.commit(&command, stored_at).await.unwrap();
    setup.fixings.publish(&published).await.unwrap();
    let mut config = fixture::config();
    config.version = 2;
    config.analytics_curves.discount_curve = "D.OIS".into();
    config.analytics_curves.frn_reference_curve = Some("P.SOFR".into());
    config.option_model = Some(products::option_model());
    setup.storage.configs.save(&config).await.unwrap();

    let plan = &mut setup.plan;
    plan.settlement_date = BusinessDate::parse(&reference.settlement).unwrap();
    plan.assembly.instruments[0].version = fixture::version(2);
    plan.assembly.configuration.version = fixture::version(2);
    plan.assembly.curves.clear();
    let curves = capture.curves.iter();
    plan.assembly.required_curves = curves.map(|pin| pin.curve_id.clone()).collect();
    plan.assembly.calibrations = vec![capture];
    let measures = measures.iter();
    plan.measures = measures.map(|m| MeasureId::new(*m).unwrap()).collect();
    products::quote_in(
        &mut plan.assembly.quotes[0],
        &mut plan.seed_events[0],
        QuoteField::MidPrice,
        clean,
    );
    let engine = runtime::make_engine(
        &setup,
        runtime::archive(&setup),
        setup.plan.clone(),
        setup.store.clone(),
        RuntimeInput::Captured,
    );
    engine.start().await.unwrap();
    let result = engine.runtime_results()[0].result.clone();
    engine.shutdown().await.unwrap();
    let errors = result.errors();
    assert_eq!(result.status(), ResultStatus::Complete, "{errors:?}");
    result
}

/// `result` was valued under `model`, and names the capture and both curves fitted in it.
fn assert_valued_on_capture(result: &ResultEnvelope, model: &str) {
    let provenance = result.provenance();
    assert_eq!(provenance.model_version.as_str(), model);
    let named = |kind: &str| -> Vec<&str> {
        let inputs = provenance.input_versions.iter();
        let named = inputs.filter(|input| input.kind.as_str() == kind);
        named.map(|input| input.id.as_str()).collect()
    };
    assert_eq!(named("calibration").len(), 1);
    assert_eq!(named("curve"), ["D.OIS", "P.SOFR"]);
}

/// A note's margin, prices and both risks on a fitted curve are the script's. One valued
/// before a rate is published, on a curve fitted before it too, carries the rate before it and
/// is no better than indicative.
#[tokio::test]
async fn a_note_on_a_fitted_curve_has_the_independent_margin_and_risk() {
    let reference = reference();
    for case in &reference.notes {
        let id = &case.id;
        let note = products::frn_on(fixture::bond(), "USD.SOFR");
        let clean = Decimal::from_str_exact(&case.clean).unwrap();
        let result =
            valued_on_fitted_curve(&reference, case, note, clean, &FLOATING_MEASURES).await;
        assert_valued_on_capture(&result, FLOATING_SNAPSHOT_MODEL);
        for (name, expected, bound) in [
            ("discount_margin_mid", &case.margin_bps, 1e-6),
            ("dirty_price_mid", &case.dirty, 1e-8),
            ("accrued_interest", &case.accrued, 1e-10),
            ("cs01_mid", &case.cs01, 1e-10),
            ("dv01_mid", &case.dv01, 1e-10),
        ] {
            let expected: f64 = expected.parse().unwrap();
            let valued = measure(&result, name);
            assert!(
                (valued - expected).abs() < bound,
                "{id} {name}: {valued} against {expected}"
            );
        }
        let quality = if case.is_fixing_carried {
            DataQuality::Indicative
        } else {
            DataQuality::Valid
        };
        let margin_quality = configuration::quality_of(&result, "discount_margin_mid");
        assert_eq!(margin_quality, quality, "{id}");
    }
}

/// The 5% semiannual bond of `tests/scripts/callable_bond_reference.py`, to 15 January 2030
/// and callable at par on `exercise_date` alone, without notice.
fn callable_on(exercise_date: &str) -> BondReferenceData {
    let mut bond = products::callable(fixture::bond(), CallStyle::European);
    bond.issue_date = Date::parse("2025-01-15").unwrap();
    bond.coupon_rate = Some(Decimal::new(5, 2));
    bond.day_count = "30/360 US".into();
    bond.call_schedule = vec![CallScheduleEntry {
        call_date: Date::parse(exercise_date).unwrap(),
        call_price: Decimal::ONE_HUNDRED,
        is_make_whole: false,
    }];
    let terms = bond.contractual_terms.as_mut().unwrap();
    terms.dated_date = BusinessDate::parse("2025-01-15").unwrap();
    terms.call_terms.as_mut().unwrap().notice_days = 0;
    terms.settings.day_count = DayCountConvention::Thirty360US;
    terms.settings.business_day_convention =
        convex_core::calendars::BusinessDayConvention::Unadjusted;
    terms.convention.id = ReferenceDataId::new("fixture-convention-30-360").unwrap();
    bond
}

/// A callable's OAS and effective risk on a fitted curve are the closed form's, as closely as
/// its trees price: a 0.05 bp OAS is under 0.001 of price, and they converge to 0.004.
#[tokio::test]
async fn a_callable_on_a_fitted_curve_has_the_independent_oas_and_risk() {
    let reference = reference();
    let expected = &reference.callable;
    let bond = callable_on(&expected.exercise_date);
    let clean = Decimal::from_f64_retain(expected.clean).unwrap();
    let case = &reference.notes[0];
    let result = valued_on_fitted_curve(&reference, case, bond, clean, &OPTIONAL_MEASURES).await;
    assert_valued_on_capture(&result, OPTIONAL_SNAPSHOT_MODEL);
    for (name, expected, bound) in [
        ("oas_mid", expected.oas_bps, 0.05),
        ("dirty_price_mid", expected.dirty, 1e-9),
        ("accrued_interest", expected.accrued, 1e-9),
        ("effective_duration_mid", expected.duration, 1e-3),
        ("effective_convexity_mid", expected.convexity, 0.25),
        ("pv01_mid", expected.pv01, 1e-5),
    ] {
        let valued = measure(&result, name);
        assert!(
            (valued - expected).abs() < bound,
            "{name}: {valued} against {expected}"
        );
    }
}
