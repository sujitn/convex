//! An inflation curve built from its definition, its index's published levels and a day's
//! swap quotes, against independently calculated levels, and what it refuses.
#[path = "support/rates_fixtures.rs"]
mod rates;

use std::collections::BTreeMap;

use convex_core::contracts::*;
use convex_core::ids::{Tenor, YearMonth};
use convex_core::Date;
use convex_curves::contracts::{
    CurveQuery, CurveRecipe, IndexObservation, MAX_OBSERVATION_LAG_MONTHS,
};
use convex_engine::curve_instances::*;
use convex_engine::curve_replay::rebuild_curve_recipes;
use convex_ports::curve_definition::{CurveDefinition, CurveForm};
use convex_ports::inflation_reference::*;
use convex_ports::market_data_keys::{MarketDataKey, ObservableKind, ObservableSchedule};
use convex_ports::quote_event::QuoteUnit;
use convex_ports::reference_master::*;
use rates::*;
use serde_json::{json, Value};

/// Largest relative gap from the independent levels.
const LEVEL_BOUND: f64 = 1e-10;

fn cases() -> Vec<Value> {
    let reference: Value = serde_json::from_str(include_str!(
        "../../convex-curves/tests/fixtures/inflation-curves.json"
    ))
    .unwrap();
    reference["cases"].as_array().unwrap().clone()
}

fn case(id: &str) -> Value {
    cases().into_iter().find(|case| case["id"] == id).unwrap()
}

fn number(value: &Value) -> f64 {
    value.as_str().unwrap().parse().unwrap()
}

fn month(text: &str) -> YearMonth {
    let (year, month) = text.split_once('-').unwrap();
    YearMonth::new(year.parse().unwrap(), month.parse().unwrap())
}

fn cpi() -> IndexId {
    IndexId::new("US.CPI").unwrap()
}

/// `month`'s level, published on the 10th of the next month.
fn published(month: YearMonth, level: &str) -> InflationIndexLevel {
    InflationIndexLevel {
        index_id: cpi(),
        month,
        level: ExactDecimal::parse(level).unwrap(),
        base_period: "1982-84=100".into(),
        effective: EffectiveInterval {
            from: time(&format!("{}-10T13:30:00Z", month.plus_months(1))),
            until: None,
        },
        provenance: provenance(),
    }
}

/// A CPI curve's definition, with the references and the quotes it is built from.
struct CpiCurve {
    rates: Rates,
    definition: CurveDefinition,
}

impl CpiCurve {
    /// `case`'s curve, its swaps quoted by tenor and starting on the reference date.
    fn of(case: &Value) -> Self {
        let mut curve = Self::without_swaps(
            serde_json::from_value(json!({
                "index_id": "US.CPI", "spot_lag_business_days": 0, "calendar": "USNY",
                "observation_lag_months": case["observation"]["lag_months"],
                "index_reading":
                    case["observation"]["reading"].as_str().unwrap().to_lowercase(),
            }))
            .unwrap(),
        );
        for (text, level) in case["published"].as_object().unwrap() {
            curve.publish(published(month(text), level.as_str().unwrap()));
        }
        for swap in case["swaps"].as_array().unwrap() {
            let months = swap["months"].as_u64().unwrap() as u32;
            curve.add_swap(Tenor::Months(months), swap["rate"].as_str().unwrap());
        }
        if let Some(factors) = case["seasonal_factors"].as_array() {
            curve.definition.construction["seasonal_factors"] =
                factors.iter().map(number).collect::<Vec<_>>().into();
        }
        curve
    }

    fn without_swaps(convention: InflationSwapConvention) -> Self {
        let mut curve = Self {
            rates: Rates::new(),
            definition: rate_curve(
                "I.CPI",
                json!({"kind": "Inflation", "index_id": "US.CPI"}),
                CurveForm::ZeroCouponInflationSwaps,
                None,
                vec![],
                &[],
            ),
        };
        for (field, value) in [
            ("representation", "IndexLevels"),
            ("interpolation", "LogLinear"),
            ("extrapolation", "None"),
            ("calibration", "Piecewise"),
        ] {
            curve.definition.construction[field] = value.into();
        }
        curve.put(MasterDefinition::InflationIndex(Box::new(
            InflationIndexDefinition {
                index_id: cpi(),
                currency: convex_core::Currency::USD,
                base_period: "1982-84=100".into(),
                publication_due_day: 15,
                effective: effective(),
                provenance: provenance(),
            },
        )));
        curve.put(MasterDefinition::Convention(Box::new(
            ConventionDefinition {
                convention_id: ReferenceDataId::new("USD-CPI-ZC").unwrap(),
                settings: ConventionSettings::InflationSwap(convention),
                effective: effective(),
                provenance: provenance(),
            },
        )));
        curve
    }

    fn put(&mut self, definition: MasterDefinition) {
        definition.validate().unwrap();
        let key = (definition.key(), Version::FIRST);
        self.rates.references.insert(key, definition);
    }

    fn publish(&mut self, level: InflationIndexLevel) {
        self.put(MasterDefinition::InflationIndexLevel(Box::new(level)));
    }

    fn withdraw(&mut self, month: YearMonth) {
        let key = MasterKey::InflationIndexLevel(InflationIndexMonth {
            index_id: cpi(),
            month,
        });
        self.rates
            .references
            .remove(&(key, Version::FIRST))
            .unwrap();
    }

    fn index_mut(&mut self) -> &mut InflationIndexDefinition {
        let key = (MasterKey::InflationIndex(cpi()), Version::FIRST);
        match self.rates.references.get_mut(&key) {
            Some(MasterDefinition::InflationIndex(index)) => index,
            _ => panic!("no index"),
        }
    }

    fn add_swap(&mut self, tenor: Tenor, rate: &str) -> MarketDataKey {
        self.add_scheduled(ObservableSchedule::Spot { tenor }, rate)
    }

    fn add_scheduled(&mut self, schedule: ObservableSchedule, rate: &str) -> MarketDataKey {
        let key = self.rates.quote(
            ObservableKind::InflationZeroCoupon { index_id: cpi() },
            Some(schedule),
            Some("USD-CPI-ZC"),
            QuoteUnit::DecimalRate,
            rate,
        );
        let label = format!("swap.{}", self.definition.nodes.len() + 1);
        let node = calibrated_node(key.as_str(), &label);
        self.definition.nodes.push(node);
        key
    }

    /// Admitted as a commit admits it, then built on `reference_date`.
    fn build_on(&self, reference_date: &str) -> Result<CurveInstances, CurveInstanceError> {
        self.definition.validate().unwrap();
        self.admit().unwrap();
        build_group_on(&self.rates, vec![self.definition.clone()], reference_date)
    }

    fn admit(&self) -> Result<Construction, convex_ports::reference_repository::ReferenceError> {
        admit_curve_definition(&self.definition, |key| Ok(&self.rates.observables[key]))
    }

    /// Why a commit refuses the definition.
    #[track_caller]
    fn refused(&self) -> String {
        self.admit().unwrap_err().to_string()
    }
}

fn levels(built: &CurveInstances) -> InflationCurveLevels {
    built
        .inflation_curve_levels(&CurveId::new("I.CPI").unwrap())
        .unwrap()
        .unwrap()
}

#[track_caller]
fn assert_level(actual: f64, expected: f64, what: &str) {
    let gap = (actual / expected - 1.0).abs();
    assert!(
        gap <= LEVEL_BOUND,
        "{what}: {actual} is {gap:e} from {expected}"
    );
}

#[test]
fn every_level_matches_the_independent_calculation() {
    for case in cases() {
        let id = case["id"].as_str().unwrap();
        let start = case["swaps"][0]["start"].as_str().unwrap();
        let built = CpiCurve::of(&case).build_on(start).unwrap();
        let curve = levels(&built);
        assert_eq!(curve.index_id, "US.CPI");
        assert_eq!(curve.reference_date, Date::parse(start).unwrap());

        let by_month: BTreeMap<_, _> = curve
            .levels
            .iter()
            .map(|level| (level.month, level))
            .collect();
        assert_eq!(
            by_month.len(),
            curve.levels.len(),
            "{id}: one level a month"
        );
        let last_published = month(case["last_published_month"].as_str().unwrap());
        for (text, expected) in case["levels"].as_object().unwrap() {
            let Some(level) = by_month.get(&month(text)) else {
                panic!("{id}: no level for {text}");
            };
            assert_level(level.level, number(expected), &format!("{id} {text}"));
            let status = if month(text) <= last_published {
                IndexLevelStatus::Published
            } else {
                IndexLevelStatus::Projected
            };
            assert_eq!(level.status, status, "{id} {text}");
        }

        // What a contract reads on a date, from the stored recipe.
        let recipe: CurveRecipe = serde_json::from_value(built.recipes[0].recipe.clone()).unwrap();
        let rebuilt = rebuild_curve_recipes(&built.recipes).unwrap();
        let rebuilt = rebuilt.curves.get(&recipe.key).unwrap();
        let observation: IndexObservation =
            serde_json::from_value(case["observation"].clone()).unwrap();
        for (text, expected) in case["reference_levels"].as_object().unwrap() {
            let date = Date::parse(text).unwrap();
            let read = rebuilt
                .query(&CurveQuery::ReferenceIndexLevel { date, observation })
                .unwrap();
            assert_level(read.value, number(expected), &format!("{id} on {text}"));
        }
    }
}

/// The start is two SIFMA business days on, past Christmas, and a maturity is the start's
/// day whole months later, even a Sunday.
#[test]
fn a_swap_starts_at_spot_and_its_maturity_is_not_adjusted() {
    let mut curve = CpiCurve::of(&case("monthly_lag_3"));
    curve.definition.nodes.clear();
    let key = (
        MasterKey::Convention(ReferenceDataId::new("USD-CPI-ZC").unwrap()),
        Version::FIRST,
    );
    let Some(MasterDefinition::Convention(convention)) = curve.rates.references.get_mut(&key)
    else {
        panic!("no convention");
    };
    let ConventionSettings::InflationSwap(swap) = &mut convention.settings else {
        panic!("not an inflation swap's");
    };
    swap.spot_lag_business_days = 2;
    curve.add_swap(Tenor::Years(5), "0.025");
    curve.add_scheduled(
        ObservableSchedule::Explicit {
            start: BusinessDate::parse("2026-12-24").unwrap(),
            end: BusinessDate::parse("2033-12-24").unwrap(),
        },
        "0.0248",
    );
    let built = curve.build_on("2026-12-23").unwrap();
    let swaps = &built.recipes[0].recipe["source"]["ZeroCouponInflationSwaps"]["swaps"];
    let dates = |swap: &Value| (swap["start_date"].clone(), swap["maturity_date"].clone());
    assert_eq!(dates(&swaps[0]), (json!("2026-12-28"), json!("2031-12-28")));
    assert_eq!(dates(&swaps[1]), (json!("2026-12-24"), json!("2033-12-24")));
}

/// A curve's record names its index and each level it read, and nothing else has a level.
#[test]
fn a_curve_names_the_index_and_levels_it_reads() {
    let built = CpiCurve::of(&case("monthly_lag_3"))
        .build_on("2026-12-17")
        .unwrap();
    let record = &built.recipes[0];
    let named: Vec<_> = record
        .input_versions
        .iter()
        .map(|input| (input.kind.as_str(), input.id.as_str()))
        .filter(|(kind, _)| kind.starts_with("inflation"))
        .collect();
    assert_eq!(
        named,
        [
            ("inflation_index", "US.CPI"),
            ("inflation_index_level", "US.CPI/2026-09"),
            ("inflation_index_level", "US.CPI/2026-10"),
            ("inflation_index_level", "US.CPI/2026-11"),
        ]
    );
    // The November level, out on 10 December, is later than the swaps' quotes.
    assert_eq!(record.source_time, time("2026-12-10T13:30:00Z"));

    let discount = build_group(&Rates::new(), usd_group()).unwrap();
    let curve_id = CurveId::new("P.SOFR").unwrap();
    assert_eq!(discount.inflation_curve_levels(&curve_id).unwrap(), None);
}

/// A curve is indicative from the day after its latest level was due until it is held. A
/// month that was never published lowers nothing once a later one is.
#[test]
fn a_level_due_but_not_held_makes_the_curve_indicative() {
    let mut curve = CpiCurve::of(&case("monthly_lag_3"));
    let quality = |curve: &CpiCurve, date| levels(&curve.build_on(date).unwrap()).quality;
    assert_eq!(quality(&curve, "2026-12-17"), DataQuality::Valid);

    // October's was due by 15 November, and November's by 15 December.
    curve.withdraw(YearMonth::new(2026, 10));
    assert_eq!(quality(&curve, "2026-12-17"), DataQuality::Valid);
    curve.withdraw(YearMonth::new(2026, 11));
    curve.publish(published(YearMonth::new(2026, 10), "330.250"));
    assert_eq!(quality(&curve, "2026-12-15"), DataQuality::Valid);
    assert_eq!(quality(&curve, "2026-12-16"), DataQuality::Indicative);
}

/// Nothing is estimated for a month with no level, and levels on two base periods are not
/// mixed.
#[test]
fn a_curve_without_the_levels_it_needs_is_refused() {
    let base = CpiCurve::of(&case("monthly_lag_3"));
    let refused = |change: &dyn Fn(&mut CpiCurve)| {
        let mut curve = CpiCurve::of(&case("monthly_lag_3"));
        change(&mut curve);
        curve.build_on("2026-12-17").unwrap_err().to_string()
    };
    base.build_on("2026-12-17").unwrap();
    // September is what a swap starting in December reads.
    let unpublished = refused(&|curve| curve.withdraw(YearMonth::new(2026, 9)));
    assert!(unpublished.contains("2026-09"), "{unpublished}");
    // The index is rebased, and one month is not restated.
    let rebased = refused(&|curve| {
        let mut level = published(YearMonth::new(2026, 11), "100.4");
        level.base_period = "2025=100".into();
        curve.publish(level);
    });
    assert_eq!(
        rebased,
        "US.CPI's level for 2026-11 is on base period 2025=100, and the index on 1982-84=100"
    );
    let unindexed = refused(&|curve| {
        let key = (MasterKey::InflationIndex(cpi()), Version::FIRST);
        curve.rates.references.remove(&key).unwrap();
    });
    assert!(unindexed.contains("index is in force"), "{unindexed}");
    let foreign = refused(&|curve| curve.index_mut().currency = convex_core::Currency::EUR);
    assert!(foreign.contains("curve's currency"), "{foreign}");
    let early = refused(&|curve| {
        let mut level = published(YearMonth::new(2026, 11), "329.900");
        level.effective.from = time("2026-12-18T13:30:00Z");
        curve.publish(level);
    });
    assert!(early.contains("no value later than its instant"), "{early}");
}

/// What a commit refuses before anything is built.
#[test]
fn an_inflation_curve_has_one_shape() {
    let good = || CpiCurve::of(&case("monthly_lag_3"));
    good().admit().unwrap();
    let changed = |field: &str, value: Value| {
        let mut curve = good();
        curve.definition.construction[field] = value;
        curve.refused()
    };
    for (field, value) in [
        ("representation", json!("DiscountFactors")),
        ("interpolation", json!("Linear")),
        ("extrapolation", json!("Flat")),
    ] {
        let refused = changed(field, value);
        assert!(refused.contains("holds index levels"), "{field}: {refused}");
    }
    assert!(changed("calibration", json!("Direct")).contains("piecewise"));
    let discount = json!({"kind": "Discount", "collateral_currency": "USD"});
    assert!(changed("role", discount.clone()).contains("build an inflation curve"));
    let other_index = json!({"kind": "Inflation", "index_id": "UK.RPI"});
    assert!(changed("role", other_index).contains("on its index"));
    let mut factors = vec![1.0; 12];
    factors[3] = 0.0;
    assert!(changed("seasonal_factors", json!(factors)).contains("above 0"));

    // Two swaps under two conventions.
    let mut mixed = good();
    let key = &mixed.definition.nodes[1].market_data_key;
    let swap = mixed.rates.observables.get_mut(key).unwrap();
    swap.convention.as_mut().unwrap().version = Version::new(2).unwrap();
    assert!(mixed.refused().contains("share one convention"));

    // Another form, under the inflation role or with seasonal factors.
    let mut deposits = deposit_curve();
    let admit = |definition: &CurveDefinition| {
        admit_curve_definition(definition, |key| {
            let years = if key.as_str().ends_with("1Y") { 1 } else { 2 };
            Ok(Box::leak(Box::new(deposit(years))))
        })
        .map(|_| ())
        .map_err(|error| error.to_string())
    };
    admit(&deposits).unwrap();
    deposits.construction["seasonal_factors"] = vec![1.0; 12].into();
    assert!(admit(&deposits)
        .unwrap_err()
        .contains("only an inflation curve"));
}

/// The ports crate states the library's bound, as it cannot name it.
#[test]
fn a_convention_and_the_library_take_the_same_longest_lag() {
    assert_eq!(
        convex_ports::inflation_reference::MAX_OBSERVATION_LAG_MONTHS,
        MAX_OBSERVATION_LAG_MONTHS
    );
}
