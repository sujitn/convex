//! A group's curves fitted to SOFR futures: each contract by its own terms, its convexity as
//! market data, and the rates from before the curves start held, or carried until they are.
#[path = "support/rates_fixtures.rs"]
mod rates;

use std::collections::BTreeMap;

use convex_core::calendars::{checked::add_business_days, USGovernmentCalendar};
use convex_core::contracts::{BusinessDate, DataQuality, ExactDecimal, ReferenceDataId, Version};
use convex_core::ids::Tenor;
use convex_core::Date;
use convex_engine::curve_instances::{AwaitedFixing, CurveBuild, CurveInstanceError};
use convex_ports::curve_definition::{
    ClashDrop, ClashPolicy, CurveDefinition, NodeConvexity, NodeDefinition,
};
use convex_ports::fixing::{FixingRepository, PublishedFixing};
use convex_ports::market_data_keys::{MarketDataKey, ObservableKind, ObservableSchedule};
use convex_ports::market_override::OverrideTarget;
use convex_ports::quote_event::QuoteUnit;
use convex_ports::reference_master::{MasterDefinition, MasterKey, RateIndexDefinition};
use rates::*;
use serde::Deserialize;
use serde_json::{json, Value};

const NOON: u32 = 12 * 3_600;
/// Largest gap from the reference's zero rates: a millionth of a basis point.
const ZERO_RATE_BOUND: f64 = 1e-10;

/// `tests/scripts/futures_curve_reference.py`'s curves.
#[derive(Deserialize)]
struct Reference {
    cases: Vec<Case>,
    refusals: Vec<Case>,
}

#[derive(Deserialize)]
struct Case {
    id: String,
    known_at: String,
    published: BTreeMap<String, String>,
    #[serde(default)]
    carried: BTreeMap<String, CarriedRate>,
    /// The first date a refused curve has no rate for.
    missing: Option<String>,
    nodes: Vec<Node>,
}

#[derive(Deserialize)]
struct CarriedRate {
    from: String,
    is_late: bool,
}

#[derive(Deserialize)]
struct Node {
    zero_rate: Option<String>,
    #[serde(flatten)]
    instrument: Instrument,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Instrument {
    Future {
        contract: String,
        start: String,
        end: String,
        price: String,
        convexity: String,
        days: Option<Value>,
    },
    Swap {
        swap: String,
        rate: String,
    },
}

fn reference() -> Reference {
    let json = include_str!("../../../tests/fixtures/curves/futures-curves.json");
    serde_json::from_str(json).unwrap()
}

/// SOFR published at noon UTC the next business day.
fn noon_rates() -> Rates {
    let mut rates = Rates::new();
    rates.rate_index_mut("USD.SOFR").publication_utc_seconds = NOON;
    rates
}

/// SOFR observed on `date`, published when it is due.
fn sofr(date: &str, rate: &str) -> PublishedFixing {
    let observed = Date::parse(date).unwrap();
    let published = add_business_days(observed, 1, &USGovernmentCalendar::new()).unwrap();
    fixing("USD.SOFR", date, rate, &format!("{published}T12:00:00Z"))
}

/// The SOFR discount curve on `nodes`, with its zero-basis projection, waiting for a late rate
/// under `ForecastUntilHeld`.
fn sofr_group(nodes: Vec<NodeDefinition>) -> Vec<CurveDefinition> {
    let mut group = usd_group();
    group.truncate(2);
    group[0].nodes = nodes;
    with_unpublished_policy(group, "ForecastUntilHeld")
}

impl Case {
    /// The curve's nodes, their instruments defined and quoted in `rates`.
    fn nodes(&self, rates: &mut Rates) -> Vec<NodeDefinition> {
        let nodes = self.nodes.iter().map(|node| {
            let (mut node, tolerance) = match &node.instrument {
                Instrument::Future {
                    contract,
                    start,
                    end,
                    price,
                    convexity,
                    ..
                } => {
                    let future = SofrFuture {
                        product: contract,
                        start,
                        end,
                        price,
                        convexity,
                    };
                    (rates.sofr_future(&future), "0.0000000001")
                }
                Instrument::Swap { swap, rate } => (ois(rates, swap, rate), "0.000000000001"),
            };
            node.tolerance = Some(ExactDecimal::parse(tolerance).unwrap());
            node
        });
        nodes.collect()
    }

    fn build(&self) -> Result<CurveBuild, CurveInstanceError> {
        let mut rates = noon_rates();
        let group = sofr_group(self.nodes(&mut rates));
        let held: Vec<_> = (self.published.iter())
            .map(|(date, rate)| sofr(date, rate))
            .collect();
        build_group_at(&rates, group, &self.known_at, &held)
    }
}

/// The node of the SOFR swap of `tenor` from spot, quoted at `rate`.
fn ois(rates: &mut Rates, tenor: &str, rate: &str) -> NodeDefinition {
    let kind = ObservableKind::Ois {
        rate_index_id: ReferenceDataId::new("USD.SOFR").unwrap(),
    };
    let schedule = ObservableSchedule::Spot {
        tenor: Tenor::parse(tenor).unwrap(),
    };
    let unit = QuoteUnit::DecimalRate;
    let key = rates.quote(kind, Some(schedule), Some("USD-SOFR-OIS"), unit, rate);
    calibrated_node(key.as_str(), tenor)
}

/// The capture's carried rates: each date's, and the date it is from.
fn carried(built: &CurveBuild) -> Vec<(String, String)> {
    let fixings = captured_inputs(&built.instances).fixings;
    let carried = fixings.iter().filter(|fixing| fixing.is_carried());
    carried
        .map(|fixing| {
            let dates = [fixing.observation_date, fixing.published_for()];
            let [date, from] = dates.map(|date| date.to_string());
            (date, from)
        })
        .collect()
}

/// Each curve matches the independent one, on the rates published alone: which are carried,
/// from which date, and how many days each kind of rate counts is the engine's to find.
#[test]
fn futures_and_swaps_fit_the_independent_curves() {
    let cases = reference().cases;
    assert_eq!(cases.len(), 15);
    for case in cases {
        let id = &case.id;
        let built = case.build().unwrap_or_else(|error| panic!("{id}: {error}"));
        // The first is the reference date's.
        let zeros = &zero_rates(&built.instances, "D.OIS")[1..];
        let helpers = &fitted(&built.instances, "D.OIS")["repriced_helpers"];
        assert_eq!(zeros.len(), case.nodes.len(), "{id}");
        for (index, (node, zero)) in case.nodes.iter().zip(zeros).enumerate() {
            let expected: f64 = node.zero_rate.as_ref().unwrap().parse().unwrap();
            let gap = (zero - expected).abs();
            assert!(gap <= ZERO_RATE_BOUND, "{id}: {zero} against {expected}");
            if let Instrument::Future { days, .. } = &node.instrument {
                let valued = &helpers[index]["valuation"];
                assert_eq!(Some(&valued["days"]), days.as_ref(), "{id}");
            }
        }
        let expected: Vec<_> = (case.carried.iter())
            .map(|(date, carried)| (date.clone(), carried.from.clone()))
            .collect();
        assert_eq!(carried(&built), expected, "{id}");
        let is_late = case.carried.values().any(|carried| carried.is_late);
        let expected = match is_late {
            true => DataQuality::Indicative,
            false => DataQuality::Valid,
        };
        assert_eq!(quality(&built), expected, "{id}");
    }
}

/// Once a day's rate falls due, a late one before it refuses the curve, whether or not the
/// day's is held.
#[test]
fn a_late_rate_refuses_the_curve_once_the_next_is_due() {
    for case in reference().refusals {
        let Err(CurveInstanceError::MissingFixings(missing)) = case.build() else {
            panic!("{}", case.id);
        };
        let first = missing[0].key.observation_date.date().to_string();
        assert_eq!(Some(first), case.missing, "{}", case.id);
    }
}

/// SR3 windows from September 2026: each ends where the next starts.
const QUARTERS: [&str; 10] = [
    "2026-09-16",
    "2026-12-16",
    "2027-03-17",
    "2027-06-16",
    "2027-09-15",
    "2027-12-15",
    "2028-03-15",
    "2028-06-21",
    "2028-09-20",
    "2028-12-20",
];
/// The convexity of the contract from September 2026.
const FRONT_CONVEXITY: &str = "futures_convexity:USD.SOFR:imm.2026-09";
const MORNING: &str = "2026-10-07T10:00:00Z";
const AFTERNOON: &str = "2026-10-07T14:00:00Z";

/// The nodes of the first `count` SR3 contracts, each at 96.38 with 0.1 bp of convexity.
fn quarters(rates: &mut Rates, count: usize) -> Vec<NodeDefinition> {
    let windows = QUARTERS.windows(2).take(count);
    windows
        .map(|window| {
            rates.sofr_future(&SofrFuture {
                product: "SR3",
                start: window[0],
                end: window[1],
                price: "96.38",
                convexity: "0.00001",
            })
        })
        .collect()
}

/// SOFR at 3.6% on each business day from `from` to `to`.
fn published(from: &str, to: &str) -> Vec<PublishedFixing> {
    let calendar = USGovernmentCalendar::new();
    let to = Date::parse(to).unwrap();
    let mut day = Date::parse(from).unwrap();
    let mut fixings = Vec::new();
    while day <= to {
        fixings.push(sofr(&day.to_string(), "0.036"));
        day = add_business_days(day, 1, &calendar).unwrap();
    }
    fixings
}

/// The contracts the capture names.
fn contracts(built: &CurveBuild) -> Vec<String> {
    let futures = named_inputs(built, "futures").into_iter();
    futures.map(|(contract, _)| contract).collect()
}

/// A strip builds at 10:00 and 14:00 UTC on every day of a year, weekends and holidays
/// included, from one definition. A contract is left out from its window's end, or from the
/// days off before it, and near its end where the 1W swap stands in for it.
#[test]
fn a_strip_builds_on_every_day_of_a_year() {
    let mut rates = noon_rates();
    let clash = ClashPolicy {
        min_gap_days: 10,
        drop: ClashDrop::ThisNode,
    };
    let quarterly = quarters(&mut rates, 9).into_iter().map(|node| {
        let clash = Some(clash);
        NodeDefinition { clash, ..node }
    });
    let quarterly: Vec<_> = quarterly.collect();
    let quarterly = [vec![ois(&mut rates, "1W", "0.036")], quarterly].concat();
    let first = Date::parse("2026-10-01").unwrap();
    let months: Vec<_> = (0..15).map(|n| first.add_months(n).unwrap()).collect();
    let monthly: Vec<_> = months
        .windows(2)
        .map(|window| {
            rates.sofr_future(&SofrFuture {
                product: "SR1",
                start: &window[0].to_string(),
                end: &window[1].to_string(),
                price: "96.4",
                convexity: "0",
            })
        })
        .collect();
    let strips = [
        (
            sofr_group(quarterly),
            QUARTERS.map(|end| Date::parse(end).unwrap())[1..].to_vec(),
        ),
        (sofr_group(monthly), months[1..].to_vec()),
    ];
    let fixings = published("2026-09-01", "2027-10-01");
    let calendar = USGovernmentCalendar::new();
    let check = |date: Date| {
        for (strip, ends) in &strips {
            for hour in [10, 14] {
                let at = format!("{date}T{hour}:00:00Z");
                let held: Vec<_> = (fixings.iter())
                    .filter(|fixing| fixing.published_at <= time(&at))
                    .cloned()
                    .collect();
                let built = build_group_at(&rates, strip.clone(), &at, &held)
                    .unwrap_or_else(|error| panic!("{at}: {error}"));
                assert_eq!(quality(&built), DataQuality::Valid, "{at}");
                let last_rate = |end: &Date| add_business_days(*end, -1, &calendar).unwrap();
                let running = ends.iter().filter(|end| last_rate(end) >= date).count();
                assert_eq!(contracts(&built).len(), running, "{at}");
            }
        }
    };
    let days: Vec<_> = (0..365).map(|n| first.add_days(n)).collect();
    std::thread::scope(|scope| {
        for days in days.chunks(days.len().div_ceil(8)) {
            scope.spawn(move || days.iter().copied().for_each(check));
        }
    });
}

/// A rate awaited in the morning is carried under either policy, at no cost to the curve's
/// quality. Late, it is carried only under `ForecastUntilHeld`, on an indicative curve. Held,
/// it is read, and names the curve's new rate.
#[test]
fn an_awaited_rate_is_carried_until_it_is_held() {
    let mut rates = noon_rates();
    let until_held = sofr_group(quarters(&mut rates, 2));
    let forecast = with_unpublished_policy(until_held.clone(), "Forecast");
    let mut held = published("2026-09-16", "2026-10-05");
    let yesterday = [("2026-10-06".to_owned(), "2026-10-05".to_owned())];

    let build = |group: &[CurveDefinition], at, held: &[PublishedFixing]| {
        build_group_at(&rates, group.to_vec(), at, held)
    };
    let awaited = build(&forecast, MORNING, &held).unwrap();
    assert_eq!(quality(&awaited), DataQuality::Valid);
    assert_eq!(carried(&awaited), yesterday);
    // The curve's own date's rate is projected, and awaited too.
    let due = |fixing: &AwaitedFixing| {
        (
            fixing.key.observation_date.date().to_string(),
            fixing.due_at,
        )
    };
    let awaited_on =
        |built: &CurveBuild| -> Vec<_> { built.awaited_fixings.iter().map(due).collect() };
    let todays = ("2026-10-07".to_owned(), time("2026-10-08T12:00:00Z"));
    let yesterdays = ("2026-10-06".to_owned(), time("2026-10-07T12:00:00Z"));
    assert_eq!(awaited_on(&awaited), [yesterdays, todays.clone()]);
    // Both policies fit the same curve.
    let same = build(&until_held, MORNING, &held).unwrap();
    assert_eq!(
        zero_rates(&same.instances, "D.OIS"),
        zero_rates(&awaited.instances, "D.OIS")
    );

    let refused = build(&forecast, AFTERNOON, &held).unwrap_err();
    assert_eq!(
        refused.to_string(),
        "no fixing is held of USD.SOFR on 2026-10-06"
    );
    let late = build(&until_held, AFTERNOON, &held).unwrap();
    assert_eq!(quality(&late), DataQuality::Indicative);
    assert_eq!(carried(&late), yesterday);
    assert_eq!(late.awaited_fixings, awaited.awaited_fixings);

    held.push(sofr("2026-10-06", "0.0372"));
    for group in [&forecast, &until_held] {
        let posted = build(group, AFTERNOON, &held).unwrap();
        assert_eq!(quality(&posted), DataQuality::Valid);
        assert_eq!(carried(&posted), []);
        assert_eq!(awaited_on(&posted), std::slice::from_ref(&todays));
        assert_ne!(
            zero_rates(&posted.instances, "D.OIS"),
            zero_rates(&late.instances, "D.OIS")
        );
    }

    let strict = with_unpublished_policy(until_held.clone(), "RequirePublished");
    build(&strict, MORNING, &held[..held.len() - 1]).unwrap_err();
}

/// A carried rate is one the curve may read: a preliminary one only where the policy takes it,
/// and never one the holder is not entitled to.
#[test]
fn a_carried_rate_is_one_the_curve_may_read() {
    let mut rates = noon_rates();
    let group = sofr_group(quarters(&mut rates, 2));
    let mut held = published("2026-09-16", "2026-10-05");
    held.last_mut().unwrap().is_preliminary = true;
    // Only final rates are read: Monday's is late, and Friday's stands in for it too.
    let final_only = build_group_at(&rates, group.clone(), MORNING, &held).unwrap();
    assert_eq!(quality(&final_only), DataQuality::Indicative);
    let from_friday = |date: &str| (date.to_owned(), "2026-10-02".to_owned());
    let dates = ["2026-10-05", "2026-10-06"];
    assert_eq!(carried(&final_only), dates.map(from_friday));
    assert_eq!(final_only.awaited_fixings.len(), 3);

    let mut takes_preliminary = group.clone();
    takes_preliminary[0].construction["fit"]["history"]["final_only"] = json!(false);
    let read = build_group_at(&rates, takes_preliminary, MORNING, &held).unwrap();
    assert_eq!(quality(&read), DataQuality::Indicative);
    assert_eq!(carried(&read), [("2026-10-06".into(), "2026-10-05".into())]);

    let last = held.last_mut().unwrap();
    (last.is_preliminary, last.entitled) = (false, false);
    let refused = build_group_at(&rates, group, MORNING, &held).unwrap_err();
    assert_eq!(
        refused.to_string(),
        "no entitled fixing is held of USD.SOFR on 2026-10-05"
    );
}

/// The carry is the fit's: an overnight swap that started yesterday builds on it too, from the
/// day before it started.
#[test]
fn an_overnight_swap_under_way_reads_a_carried_rate() {
    let mut rates = noon_rates();
    let kind = ObservableKind::Ois {
        rate_index_id: ReferenceDataId::new("USD.SOFR").unwrap(),
    };
    let schedule = ObservableSchedule::Explicit {
        start: BusinessDate::parse("2026-10-06").unwrap(),
        end: BusinessDate::parse("2027-10-06").unwrap(),
    };
    let unit = QuoteUnit::DecimalRate;
    let swap = rates.quote(kind, Some(schedule), Some("USD-SOFR-OIS"), unit, "0.036");
    let group = sofr_group(vec![calibrated_node(swap.as_str(), "1Y")]);
    let held = [sofr("2026-10-05", "0.036")];
    let built = build_group_at(&rates, group.clone(), MORNING, &held).unwrap();
    assert_eq!(
        carried(&built),
        [("2026-10-06".into(), "2026-10-05".into())]
    );
    let monday = "USD.SOFR/2026-10-05/official-fixings".to_owned();
    assert_eq!(named_inputs(&built, "fixing"), [(monday, 1)]);
    // Monday's, which no instrument observes, is late: Friday's is carried until it is held.
    let friday = [sofr("2026-10-02", "0.0355")];
    let late = build_group_at(&rates, group.clone(), MORNING, &friday).unwrap();
    assert_eq!(quality(&late), DataQuality::Indicative);
    assert_eq!(carried(&late), [("2026-10-06".into(), "2026-10-02".into())]);
    let awaited = late.awaited_fixings.iter();
    let awaited: Vec<_> = awaited.map(|fixing| fixing.key.observation_date).collect();
    let dates = ["2026-10-05", "2026-10-06", "2026-10-07"];
    assert_eq!(
        awaited,
        dates.map(|date| BusinessDate::parse(date).unwrap())
    );
    // With none to carry, the one it would carry is missing.
    let refused = build_group_at(&rates, group, MORNING, &[]).unwrap_err();
    assert_eq!(
        refused.to_string(),
        "no fixing is held of USD.SOFR on 2026-10-02, USD.SOFR on 2026-10-05"
    );
}

/// A node's convexity is a value like its quote: without it the node has none, and its time
/// and quality are the curve's.
#[test]
fn a_convexity_counts_as_its_nodes_quote_does() {
    let mut rates = noon_rates();
    let mut group = sofr_group(quarters(&mut rates, 2));
    let held = published("2026-09-16", "2026-10-06");
    let key = MarketDataKey::new(FRONT_CONVEXITY).unwrap();
    let build = |rates: &Rates, group: &[CurveDefinition]| {
        build_group_at(rates, group.to_vec(), AFTERNOON, &held)
    };
    let with_convexity = build(&rates, &group).unwrap();

    // The build checks again whose convexity a node reads.
    let mut other = group.clone();
    other[0].nodes[0].convexity = other[0].nodes[1].convexity.clone();
    let refused = build(&rates, &other).unwrap_err();
    assert_eq!(
        refused.to_string(),
        "a node's convexity is that of the contract it quotes"
    );

    let mut older = rates.clone();
    for value in older.values.values_mut() {
        value.source_time = time("2026-10-07T09:00:00Z");
    }
    let convexity = older.values.get_mut(&key).unwrap();
    convexity.source_time = time("2026-10-07T09:30:00Z");
    convexity.quality = DataQuality::Stale;
    let built = build(&older, &group).unwrap();
    assert_eq!(quality(&built), DataQuality::Stale);
    let capture = only_capture(&built.instances);
    assert_eq!(capture.source_time, time("2026-10-07T09:30:00Z"));

    let mut without = rates.clone();
    without.values.remove(&key);
    let refused = build(&without, &group).unwrap_err();
    assert_eq!(
        refused.to_string(),
        format!("curve D.OIS node SR3-2026-09 has no value for {FRONT_CONVEXITY}")
    );
    group[0].nodes[0].required = false;
    let built = build(&without, &group).unwrap();
    assert_eq!(contracts(&built), ["CME-SR3-2026-12"]);

    // Taken as zero, it is asked for of no source, and the forwards are higher.
    for node in &mut group[0].nodes {
        node.convexity = Some(NodeConvexity::Zero {});
    }
    without
        .values
        .retain(|key, _| !key.as_str().starts_with("futures_convexity"));
    let at_zero = build(&without, &group).unwrap();
    let first_zero = |built: &CurveBuild| zero_rates(&built.instances, "D.OIS")[1];
    assert!(first_zero(&at_zero) > first_zero(&with_convexity));
}

/// A contract whose rates are all from before the curve starts is left out, required or not,
/// before its price is asked for.
#[test]
fn an_ended_contract_is_left_out_whatever_is_held_of_it() {
    let mut rates = noon_rates();
    let group = sofr_group(quarters(&mut rates, 2));
    rates
        .values
        .retain(|key, _| !key.as_str().ends_with("imm.2026-09"));
    let held = published("2026-09-16", "2026-12-15");
    let refused = build_group_at(&rates, group.clone(), "2026-12-15T10:00:00Z", &held);
    assert!(matches!(refused, Err(CurveInstanceError::Missing { .. })));
    let built = build_group_at(&rates, group, "2026-12-16T10:00:00Z", &held).unwrap();
    assert_eq!(contracts(&built), ["CME-SR3-2026-12"]);
    // Its capture names what it read by id: the contract kept, its index and that calendar.
    let first = |id: &str| vec![(id.to_owned(), 1)];
    assert_eq!(named_inputs(&built, "rate_index"), first("USD.SOFR"));
    assert_eq!(named_inputs(&built, "calendar"), first("USNY"));
}

/// The build checks a future's contract as its commit did, since either record may have been
/// revised, and a group's curves would go with an end date on either.
#[test]
fn a_revised_contract_is_checked_again() {
    let mut rates = noon_rates();
    let group = sofr_group(quarters(&mut rates, 1));
    let key = MasterKey::Futures("CME-SR3-2026-09".to_owned().try_into().unwrap());
    let key = (key, Version::FIRST);
    let contract = serde_json::to_value(&rates.references[&key]).unwrap();
    let held = published("2026-09-16", "2026-10-06");
    let refusal = |rates: &Rates| {
        let refused = build_group_at(rates, group.clone(), AFTERNOON, &held);
        refused.unwrap_err().to_string()
    };
    let accrual = "/definition/contract/settlement/accrual";
    for (path, value, reason) in [
        (
            format!("{accrual}/calendar/id"),
            json!("CME"),
            "a future's contract accrues on its index's calendar",
        ),
        (
            "/definition/contract/currency".into(),
            json!("EUR"),
            "a future's contract is in its index's currency",
        ),
        (
            "/definition/effective/until".into(),
            json!("2026-12-16T00:00:00Z"),
            "a curve's futures contract has no end date",
        ),
    ] {
        let mut revised = contract.clone();
        *revised.pointer_mut(&path).unwrap() = value;
        let revised: MasterDefinition = serde_json::from_value(revised).unwrap();
        let mut rates = rates.clone();
        rates.references.insert(key.clone(), revised);
        assert_eq!(refusal(&rates), reason);
    }
    rates.references.remove(&key);
    assert_eq!(
        refusal(&rates),
        "every futures contract a build reads is supplied"
    );
}

/// A frozen set reads the rates as they were known when it was frozen: one frozen while a
/// rate was late carries the one before it however often it is built, and one frozen once it
/// was posted reads it. It reads an override of a convexity too.
#[tokio::test]
async fn a_frozen_set_carries_the_same_rate_whatever_is_published_later() {
    let mut rates = noon_rates();
    let group = sofr_group(quarters(&mut rates, 2));
    let dir = tempfile::tempdir().unwrap();
    let storage = convex_ext_redb::open_redb_storage(dir.path().join("fixings.redb")).unwrap();
    let fixings = storage.fixings;
    let held = published("2026-09-16", "2026-10-05");
    fixings.publish(&held).await.unwrap();
    let build = |frozen_at, overrides| {
        let at = (AFTERNOON, frozen_at);
        build_frozen(&rates, group.clone(), at, overrides, Some(fixings.as_ref()))
    };

    let frozen_at = "2026-10-07T14:01:00Z";
    let first = build(frozen_at, vec![]).await.unwrap();
    assert_eq!(quality(&first), DataQuality::Indicative);
    assert_eq!(
        carried(&first),
        [("2026-10-06".into(), "2026-10-05".into())]
    );

    // Frozen once the next rate was due, it carries no longer.
    let refused = build("2026-10-08T12:00:00Z", vec![]).await.unwrap_err();
    assert_eq!(
        refused.to_string(),
        "no fixing is held of USD.SOFR on 2026-10-06"
    );

    let late = fixing("USD.SOFR", "2026-10-06", "0.0372", "2026-10-07T14:05:00Z");
    fixings.publish(&[late]).await.unwrap();
    assert_eq!(build(frozen_at, vec![]).await.unwrap(), first);
    let later = build("2026-10-07T14:06:00Z", vec![]).await.unwrap();
    assert_eq!(quality(&later), DataQuality::Valid);
    assert_eq!(carried(&later), []);

    let target = OverrideTarget::Observation {
        market_data_key: MarketDataKey::new(FRONT_CONVEXITY).unwrap(),
    };
    let (_, wider) = in_force(target, "0.0001", QuoteUnit::DecimalRate);
    let overridden = build("2026-10-07T14:06:00Z", vec![wider]).await.unwrap();
    assert_eq!(named_inputs(&overridden, "market_override").len(), 1);
    // The forward is as much lower as the convexity is higher.
    let first_zero = |built: &CurveBuild| zero_rates(&built.instances, "D.OIS")[1];
    assert!(first_zero(&overridden) < first_zero(&later) - 0.00008);
}

/// A curve starting on a holiday carries a late rate until the next one's is due too, and that
/// one is observed after the curve starts.
#[tokio::test]
async fn a_curve_from_a_holiday_carries_a_late_rate_until_the_next_is_due() {
    let mut rates = noon_rates();
    let group = sofr_group(quarters(&mut rates, 2));
    let dir = tempfile::tempdir().unwrap();
    let storage = convex_ext_redb::open_redb_storage(dir.path().join("fixings.redb")).unwrap();
    let fixings = storage.fixings;
    let held = published("2026-09-16", "2026-10-08");
    fixings.publish(&held).await.unwrap();
    let build = |frozen_at| {
        let at = ("2026-10-12T14:00:00Z", frozen_at);
        build_frozen(&rates, group.clone(), at, vec![], Some(fixings.as_ref()))
    };
    // Friday's rate is due on Tuesday, and Tuesday's on Wednesday.
    let from_thursday = [("2026-10-09".to_owned(), "2026-10-08".to_owned())];
    for (frozen_at, expected) in [
        ("2026-10-12T14:01:00Z", DataQuality::Valid),
        ("2026-10-13T12:01:00Z", DataQuality::Indicative),
    ] {
        let built = build(frozen_at).await.unwrap();
        assert_eq!(quality(&built), expected);
        assert_eq!(carried(&built), from_thursday);
    }
    let refused = build("2026-10-14T12:01:00Z").await.unwrap_err();
    assert_eq!(
        refused.to_string(),
        "no fixing is held of USD.SOFR on 2026-10-09"
    );
}

/// A future's rate index is the version in force at the build's instant, whichever version a
/// swap's convention pins, and one index publishes by one rule in a fit.
#[test]
fn a_futures_index_is_read_in_force_beside_the_one_a_convention_pins() {
    let mut rates = noon_rates();
    let nodes = [
        vec![ois(&mut rates, "1W", "0.036")],
        quarters(&mut rates, 2),
    ]
    .concat();
    let group = sofr_group(nodes);
    let held = published("2026-09-16", "2026-10-06");
    let mut revise = |change: fn(&mut RateIndexDefinition)| {
        rates.revise_rate_index("USD.SOFR", change);
        build_group_at(&rates, group.clone(), AFTERNOON, &held)
    };
    let version_read = |built: &CurveBuild| {
        let sofr = named_inputs(built, "rate_index");
        sofr.into_iter()
            .map(|(_, version)| version)
            .collect::<Vec<_>>()
    };
    let built = revise(|index| index.provenance.evidence_reference = "revised".into()).unwrap();
    assert_eq!(version_read(&built), [2]);
    let later = revise(|index| index.effective.from = time("2026-10-08T00:00:00Z")).unwrap();
    assert_eq!(version_read(&later), [1]);
    let refused = revise(|index| index.publication_utc_seconds = 0).unwrap_err();
    assert_eq!(
        refused.to_string(),
        "one index publishes by one rule, from one source, in a capture"
    );
}
