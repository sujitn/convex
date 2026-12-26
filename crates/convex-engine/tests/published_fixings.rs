//! The published rates a calibrated group's instruments observe by its reference date: read
//! once held, projected until they are due, and then as the group's history policy says.
#[path = "support/rates_fixtures.rs"]
mod rates;

use std::collections::{BTreeMap, BTreeSet};

use convex_core::contracts::{BusinessDate, DataQuality, ReferenceDataId, RequestId, Version};
use convex_core::fixings::ProjectionReason;
use convex_core::ids::Tenor;
use convex_engine::curve_instances::{AwaitedFixing, CurveBuild, CurveInstanceError};
use convex_engine::market_data_sets::{SetCurves, SetCurvesError};
use convex_ports::curve_definition::CurveDefinition;
use convex_ports::fixing::{FixingRepository, PublishedFixing};
use convex_ports::market_data_keys::{ObservableKind, ObservableSchedule};
use convex_ports::market_data_set::{DatedMarketDataSet, MarketDataSetImage};
use convex_ports::quote_event::QuoteUnit;
use convex_ports::reference_repository::{ReferenceCommand, ReferenceRepository};
use rates::*;
use serde::Deserialize;
use serde_json::json;

const NOON: u32 = 12 * 3_600;
/// A Wednesday, and instants before and after the day's term rates are due.
const DATE: &str = "2026-10-07";
const BEFORE: &str = "2026-10-07T10:00:00Z";
const AFTER: &str = "2026-10-07T14:00:00Z";
const TERM_RATES: [&str; 2] = ["USD.TERM3M", "USD.TERM6M"];
/// Largest gap from the independent zero rates: a thousandth of a basis point.
const ZERO_RATE_BOUND: f64 = 1e-7;

#[derive(Deserialize)]
struct Reference {
    cases: Vec<ReferenceCase>,
}

/// The zero rates of each curve at its pillars, on the term rates published.
#[derive(Deserialize)]
struct ReferenceCase {
    id: String,
    reference_date: String,
    observed_on: String,
    fixings: ReferenceFixings,
    zero_rates: BTreeMap<String, Vec<String>>,
}

#[derive(Deserialize)]
struct ReferenceFixings {
    term_3m: Option<String>,
    term_6m: Option<String>,
}

/// Term rates published at noon on the day they are observed.
fn same_day_rates() -> Rates {
    let mut rates = Rates::new();
    rates.publish_term_rates_same_day(NOON);
    rates
}

/// [`usd_group`], projecting a rate that is due until it is held.
fn until_held() -> Vec<CurveDefinition> {
    with_unpublished_policy(usd_group(), "ForecastUntilHeld")
}

/// Both term rates of `date`, a basis point over the group's deposits, published at noon.
fn held_on(date: &str) -> Vec<PublishedFixing> {
    let noon = format!("{date}T12:00:00Z");
    vec![
        fixing("USD.TERM3M", date, "0.0361", &noon),
        fixing("USD.TERM6M", date, "0.0376", &noon),
    ]
}

/// `fixings`, published and recorded at `at`.
fn published_at(mut fixings: Vec<PublishedFixing>, at: &str) -> Vec<PublishedFixing> {
    for fixing in &mut fixings {
        fixing.published_at = time(at);
        fixing.recorded_at = time(at);
    }
    fixings
}

fn quality(built: &CurveBuild) -> DataQuality {
    built.instances.calibration.as_ref().unwrap().quality
}

/// Each fixing the capture names, and its revision.
fn named_fixings(built: &CurveBuild) -> Vec<(String, u64)> {
    let capture = built.instances.calibration.as_ref().unwrap();
    let inputs = capture.input_versions.iter();
    inputs
        .filter(|input| input.kind.as_str() == "fixing")
        .map(|input| (input.id.to_string(), input.version.get()))
        .collect()
}

/// The zero rates of the group's fitted curves.
fn zeros(built: &CurveBuild) -> Vec<f64> {
    ["D.OIS", "P.3M", "P.6M"]
        .iter()
        .flat_map(|curve_id| zero_rates(&built.instances, curve_id))
        .collect()
}

/// Whether the capture's diagnostics give `reason` for a projected rate.
fn is_projected_for(built: &CurveBuild, reason: ProjectionReason) -> bool {
    let capture = built.instances.calibration.as_ref().unwrap();
    let origin = json!({"Projected": reason});
    capture.expected.to_string().contains(&origin.to_string())
}

fn indices(fixings: &[AwaitedFixing]) -> Vec<&str> {
    fixings.iter().map(|f| f.key.index_id.as_str()).collect()
}

/// The curves of each reference case match independent ones, with each published rate held
/// and the others projected. QuantLib gives the same on the weekday cases.
#[test]
fn a_curve_on_published_rates_has_the_independent_zero_rates() {
    let reference: Reference =
        serde_json::from_str(include_str!("fixtures/curve-published-fixings.json")).unwrap();
    let rates = same_day_rates();
    for case in reference.cases {
        let id = &case.id;
        let published = |index_id: &str, rate: Option<String>| {
            let noon = format!("{}T12:00:00Z", case.observed_on);
            rate.map(|rate| fixing(index_id, &case.observed_on, &rate, &noon))
        };
        let held: Vec<PublishedFixing> = [
            published("USD.TERM3M", case.fixings.term_3m),
            published("USD.TERM6M", case.fixings.term_6m),
        ]
        .into_iter()
        .flatten()
        .collect();
        let at = format!("{}T14:00:00Z", case.reference_date);
        let built = build_group_at(&rates, until_held(), &at, &held)
            .unwrap_or_else(|error| panic!("{id}: {error}"));
        assert_eq!(named_fixings(&built).len(), held.len(), "{id}");
        assert_eq!(case.zero_rates.len(), 3, "{id}");
        for (curve_id, expected) in &case.zero_rates {
            // The first is the reference date's.
            let zeros = &zero_rates(&built.instances, curve_id)[1..];
            assert_eq!(zeros.len(), expected.len(), "{id}: {curve_id}");
            for (zero, expected) in zeros.iter().zip(expected) {
                let gap = (zero - expected.parse::<f64>().unwrap()).abs();
                assert!(gap <= ZERO_RATE_BOUND, "{id}: {curve_id} {zero} {expected}");
            }
        }
    }
}

#[test]
fn a_rate_is_projected_until_it_is_due_and_read_once_held() {
    let rates = same_day_rates();
    let before = build_group_at(&rates, until_held(), BEFORE, &[]).unwrap();
    assert_eq!(quality(&before), DataQuality::Valid);
    assert_eq!(indices(&before.projected_fixings), TERM_RATES);
    let due_at = time("2026-10-07T12:00:00Z");
    assert!(before.projected_fixings.iter().all(|f| f.due_at == due_at));
    assert!(is_projected_for(
        &before,
        ProjectionReason::AwaitingPublication
    ));
    assert!(!is_projected_for(&before, ProjectionReason::NotHeld));

    // Due and not held, the same rates are projected and the curves are indicative.
    let late = build_group_at(&rates, until_held(), AFTER, &[]).unwrap();
    assert_eq!(quality(&late), DataQuality::Indicative);
    assert_eq!(late.projected_fixings, before.projected_fixings);
    assert!(is_projected_for(&late, ProjectionReason::NotHeld));
    assert_eq!(zeros(&late), zeros(&before));

    // Held, they are read: each is an input of the capture, named at its revision, and the
    // discount curve, which observes neither, does not move.
    let held = held_on(DATE);
    let after = build_group_at(&rates, until_held(), AFTER, &held).unwrap();
    assert_eq!(quality(&after), DataQuality::Valid);
    assert_eq!(after.projected_fixings, []);
    let named = [
        "USD.TERM3M/2026-10-07/official-fixings",
        "USD.TERM6M/2026-10-07/official-fixings",
    ];
    assert_eq!(named_fixings(&after), named.map(|id| (id.to_owned(), 1)));
    assert_eq!(captured_inputs(&after.instances).fixings.len(), 2);
    let moved = |curve_id: &str| {
        let [now, was] = [&after, &before].map(|built| zero_rates(&built.instances, curve_id));
        now != was
    };
    assert_eq!(["D.OIS", "P.3M", "P.6M"].map(moved), [false, true, true]);

    // A fixing no instrument observes is not read.
    let mut others = held.clone();
    others.extend(held_on("2026-10-06"));
    let with_others = build_group_at(&rates, until_held(), AFTER, &others).unwrap();
    assert_eq!(with_others, after);

    // One posted before it is due is used at once.
    let early = published_at(held, "2026-10-07T09:00:00Z");
    let built = build_group_at(&rates, until_held(), BEFORE, &early).unwrap();
    assert_eq!(built.projected_fixings, []);
    assert_eq!(zeros(&built), zeros(&after));
}

#[test]
fn a_rate_due_and_not_held_is_refused_unless_the_policy_projects_it() {
    let rates = same_day_rates();
    let forecast = build_group_at(&rates, usd_group(), BEFORE, &[]).unwrap();
    assert_eq!(captured_inputs(&forecast.instances).fixings, []);
    let refused = build_group_at(&rates, usd_group(), AFTER, &[]).unwrap_err();
    assert_eq!(
        refused.to_string(),
        "no fixing is held of USD.TERM3M on 2026-10-07, USD.TERM6M on 2026-10-07"
    );
    let one = &held_on(DATE)[..1];
    let refused = build_group_at(&rates, usd_group(), AFTER, one).unwrap_err();
    let CurveInstanceError::MissingFixings(missing) = refused else {
        panic!("{refused}");
    };
    assert_eq!(indices(&missing), ["USD.TERM6M"]);
    build_group_at(&rates, usd_group(), AFTER, &held_on(DATE)).unwrap();
}

/// A Saturday's curves start from Friday's spot, whose rates were observed on Friday: held,
/// they build; an earlier date's missing one is refused under either policy.
#[test]
fn a_weekend_reads_fridays_rates() {
    let rates = same_day_rates();
    let saturday = "2026-10-10T14:00:00Z";
    for group in [usd_group(), until_held()] {
        let refused = build_group_at(&rates, group.clone(), saturday, &[]).unwrap_err();
        assert!(
            refused.to_string().contains("USD.TERM3M on 2026-10-09"),
            "{refused}"
        );
        let built = build_group_at(&rates, group, saturday, &held_on("2026-10-09")).unwrap();
        assert_eq!(quality(&built), DataQuality::Valid);
        assert_eq!(named_fixings(&built).len(), 2);
    }
}

#[test]
fn a_preliminary_rate_is_read_only_where_the_policy_takes_one() {
    let rates = same_day_rates();
    let mut held = held_on(DATE);
    held[0].is_preliminary = true;
    let final_only = build_group_at(&rates, until_held(), AFTER, &held).unwrap();
    assert_eq!(indices(&final_only.projected_fixings), ["USD.TERM3M"]);
    assert!(!final_only.projected_fixings[0].is_met_by(&held[0]));
    assert_eq!(named_fixings(&final_only).len(), 1);
    assert_eq!(quality(&final_only), DataQuality::Indicative);

    let mut takes_preliminary = until_held();
    for definition in &mut takes_preliminary {
        if let Some(fit) = definition.construction.get_mut("fit") {
            fit["history"]["final_only"] = json!(false);
            fit["swaps"]["fixing_policy"]["final_only"] = json!(false);
        }
    }
    let read = build_group_at(&rates, takes_preliminary, AFTER, &held).unwrap();
    assert_eq!(read.projected_fixings, []);
    assert_eq!(named_fixings(&read).len(), 2);
    assert_eq!(quality(&read), DataQuality::Indicative);
}

#[test]
fn a_rate_the_holder_is_not_entitled_to_refuses_the_build() {
    let mut held = held_on(DATE);
    for fixing in &mut held {
        fixing.entitled = false;
    }
    let refused = build_group_at(&same_day_rates(), until_held(), AFTER, &held).unwrap_err();
    assert_eq!(
        refused.to_string(),
        "no entitled fixing is held of USD.TERM3M on 2026-10-07, USD.TERM6M on 2026-10-07"
    );
}

/// A swap helper reads the fixings its curve's fit does, so its policy is the fit's.
#[test]
fn a_swaps_fixing_policy_is_its_curves() {
    let refused = |field: &str, value: serde_json::Value| {
        let mut group = until_held();
        group[2].construction["fit"]["swaps"]["fixing_policy"][field] = value;
        build_group_at(&same_day_rates(), group, BEFORE, &[])
            .unwrap_err()
            .to_string()
    };
    let expected = "a swap helper's fixing policy is its curve's history policy";
    let unpublished = refused("unpublished", json!("Forecast"));
    assert!(unpublished.contains(expected), "{unpublished}");
    let final_only = refused("final_only", json!(false));
    assert!(final_only.contains(expected), "{final_only}");
}

/// A swap of one period pays its held rate whatever its curve is, so it fits no node of it.
#[test]
fn a_swap_whose_one_rate_is_held_fits_no_curve() {
    let mut rates = same_day_rates();
    let swap = rates.quote(
        ObservableKind::Swap {
            rate_index_id: ReferenceDataId::new("USD.TERM3M").unwrap(),
        },
        Some(ObservableSchedule::Spot {
            tenor: Tenor::Months(3),
        }),
        Some("USD-3M-IRS"),
        QuoteUnit::DecimalRate,
        "0.036",
    );
    let mut group = until_held();
    group.truncate(3);
    group[2].nodes[0] = calibrated_node(swap.as_str(), "3M");
    build_group_at(&rates, group.clone(), BEFORE, &[]).unwrap();
    build_group_at(&rates, group, AFTER, &held_on(DATE)).unwrap_err();
}

/// Two overnight swaps nine months into their year observe nearly 400 published rates between
/// them, and the capture names each.
#[test]
fn seasoned_overnight_swaps_read_every_rate_since_they_started() {
    let start = BusinessDate::parse("2026-01-07").unwrap();
    let today = BusinessDate::parse(DATE).unwrap().date();
    let mut rates = Rates::new();
    with_estr(&mut rates, &[1, 2]);
    let mut group = sofr_and_estr_group(&[1, 2]);
    let mut held = Vec::new();
    for (index_id, convention_id, curve) in [
        ("USD.SOFR", "USD-SOFR-OIS", 0),
        ("EUR.ESTR", "EUR-ESTR-OIS", 2),
    ] {
        let seasoned = rates.quote(
            ObservableKind::Ois {
                rate_index_id: ReferenceDataId::new(index_id).unwrap(),
            },
            Some(ObservableSchedule::Explicit {
                start,
                end: BusinessDate::parse("2027-01-07").unwrap(),
            }),
            Some(convention_id),
            QuoteUnit::DecimalRate,
            "0.036",
        );
        group[curve].nodes[0] = calibrated_node(seasoned.as_str(), "seasoned");
        held.extend((0..start.date().days_between(&today)).map(|days| {
            let observed = start.date().add_days(days);
            let published = format!("{}T08:00:00Z", observed.add_days(1));
            fixing(index_id, &observed.to_string(), "0.036", &published)
        }));
    }
    let built = build_group_at(&rates, group, AFTER, &held).unwrap();
    assert!(named_fixings(&built).len() > 256);
    assert_eq!(quality(&built), DataQuality::Valid);
}

/// Group `USD` of `definitions`, built from a set frozen at `frozen_at` on `rates` as
/// observed before the day's term rates are due, reading what it observes from `fixings`.
async fn build_frozen(
    rates: &Rates,
    definitions: Vec<CurveDefinition>,
    frozen_at: &str,
    fixings: Option<&dyn FixingRepository>,
) -> Result<CurveBuild, SetCurvesError> {
    let reference = convex_ext_file::MemoryReferenceRepository::default();
    let command = ReferenceCommand {
        idempotency_key: RequestId::new("usd").unwrap(),
        changes: Vec::new(),
        master_changes: first_versions(rates, definitions),
    };
    let committed_at = time("2026-10-01T00:00:00Z");
    reference.commit(&command, committed_at).await.unwrap();
    let set = DatedMarketDataSet {
        set_id: ReferenceDataId::new("DESK").unwrap(),
        business_date: BusinessDate::parse(DATE).unwrap(),
        image_id: serde_json::from_value(json!("0".repeat(64))).unwrap(),
        copied_from: None,
        frozen_by: None,
        frozen_at: time(frozen_at),
        signed_off_by: None,
        corrects: None,
        effective: serde_json::from_value(json!({"from": AFTER, "until": null})).unwrap(),
        provenance: provenance(),
    };
    let mut observations = rates.values.clone();
    for value in observations.values_mut() {
        value.source_time = time(BEFORE);
    }
    let image = MarketDataSetImage {
        levels: BTreeMap::new(),
        observations,
        missing: BTreeSet::new(),
        groups_not_in_force: BTreeSet::new(),
        overrides: Vec::new(),
    };
    let group_id = ReferenceDataId::new("USD").unwrap();
    let curves = SetCurves::read(&reference, &set, Version::FIRST, image, &group_id).await?;
    curves.build(fixings).await
}

/// A frozen set reads the fixings as they were known when it was frozen, so one recorded
/// later changes no build of it, and a set frozen then reads it.
#[tokio::test]
async fn a_frozen_set_builds_the_same_curves_whatever_is_published_later() {
    let rates = same_day_rates();
    let dir = tempfile::tempdir().unwrap();
    let storage = convex_ext_redb::open_redb_storage(dir.path().join("fixings.redb")).unwrap();
    let fixings = storage.fixings;
    let build = |frozen_at| build_frozen(&rates, until_held(), frozen_at, Some(fixings.as_ref()));

    let frozen_at = "2026-10-07T14:01:00Z";
    let first = build(frozen_at).await.unwrap();
    assert_eq!(quality(&first), DataQuality::Indicative);
    assert_eq!(indices(&first.projected_fixings), TERM_RATES);

    let late = published_at(held_on(DATE), "2026-10-07T14:05:00Z");
    fixings.publish(&late).await.unwrap();
    assert_eq!(build(frozen_at).await.unwrap(), first);
    let later = build("2026-10-07T14:06:00Z").await.unwrap();
    assert_eq!(quality(&later), DataQuality::Valid);
    assert_eq!(named_fixings(&later).len(), 2);
}

/// Only a group whose instruments observe a published rate needs the store they are held in:
/// swaps from spot observe no overnight rate yet.
#[tokio::test]
async fn a_group_that_observes_no_rate_builds_without_a_fixing_store() {
    let rates = same_day_rates();
    let mut overnight = until_held();
    overnight.truncate(2);
    let built = build_frozen(&rates, overnight, AFTER, None).await.unwrap();
    assert_eq!(quality(&built), DataQuality::Valid);

    let refused = build_frozen(&rates, until_held(), AFTER, None).await;
    assert!(matches!(
        refused,
        Err(SetCurvesError::FixingsUnavailable(_))
    ));
}
