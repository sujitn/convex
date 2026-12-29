//! Every bond product and curve valued from fixed inputs, its numbers held as an
//! expected-results baseline, so a change to where a bond, rate index or rates leg reads its
//! calendar must reproduce them bit for bit. Each case compares its values with its fixture
//! under `tests/fixtures/calendar-baseline/`, key by key, and names the first that differs.
//! With `CONVEX_RECORD_CALENDAR_BASELINE=1` each case writes its fixture instead.
//!
//! The cases run twice, once per [`CalendarForm`]: on compiled calendars, which record the
//! fixtures, and on stored tables listing the same holidays, which must give every value
//! bit for bit.
//!
//! A fixture holds plain values only: an f64 as its round-trip `Debug` text, a decimal as its
//! `Display` text, a date in ISO form, and a status or error code by name. It holds no id,
//! timestamp, digest or stored record, so it outlives a change to the wire form of the terms
//! that produce its values.
#[path = "configuration_setup.rs"]
mod configuration;
#[path = "cross_currency_bond.rs"]
mod cross_currency_bond;
#[path = "level_rules.rs"]
mod level_rules;
#[path = "products.rs"]
mod products;
#[path = "rates_fixtures.rs"]
mod rates;
#[path = "curve_replay.rs"]
mod recipes;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Debug;
use std::path::PathBuf;
use std::sync::Arc;

use configuration::runtime::*;
use convex::portfolio::pnl_explain::{HoldingRisk, YieldNow};
use convex_analytics::workflow::PerpetualWorkout;
use convex_core::contracts::*;
use convex_core::Date;
use convex_engine::book_close::{
    explain_holdings, holdings_since_close, position_value, CurrentPosition, PricedQuote,
    QuotedBond,
};
use convex_engine::calendars::ResolvedCalendar;
use convex_engine::level_pricing::PricingRuleInForce;
use convex_engine::level_pricing::{
    perpetual_g_spread_under_rule, price_by_method, price_under_rule, BenchmarkYieldCache,
    QuotedInput, QuotedOver,
};
use convex_engine::perpetual_valuation::{calculate_perpetual, PERPETUAL_MEASURES};
use convex_engine::ports::book_close::{
    BookCloseDefinition, CloseBasis, CloseTaker, ClosedPosition,
};
use convex_engine::ports::level_pricing::{PricingMethod, TenorBasis};
use convex_engine::ports::output::BondQuoteOutput;
use convex_engine::ports::reference_data::{BondReferenceData, BondType, IssuerType};
use convex_engine::ports::reference_master::{
    CallStyle, EffectiveInterval, MasterChange, MasterDefinition, QuantityUnit, ReferenceLookup,
    ReferenceProvenance, ResolvedBondReference,
};
use convex_engine::ports::reference_repository::{ReferenceChange, ReferenceCommand};
use convex_engine::pricing_router::{PricingInput, PricingRouter};
use convex_engine::snapshot::{
    CROSS_CURRENCY_BASIS_MEASURES, RUNTIME_MEASURES, SINKING_FUND_MEASURES, YIELD_YIELD_MEASURES,
};
use convex_engine::workout_valuation::{calculate_on_workouts, Redemption, WORKOUT_MEASURES};
use convex_engine::{PricingEngine, RuntimeInput};
use convex_ports::configuration::InstrumentPin;
use convex_ports::fixing::{FixingRepository, PublishedFixing};
use convex_ports::quote_event::QuoteField;
use convex_ports::storage::OptionModelAssumption;
use level_rules::calendars;
use level_rules::{corporate, government_note, rule_in_force, BENCHMARK_CLEAN_PRICE};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use serde_json::{json, Value};

/// Set to `1` to write each case's fixture rather than compare with it.
const RECORD: &str = "CONVEX_RECORD_CALENDAR_BASELINE";

/// How the bonds' and curves' calendars are held.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum CalendarForm {
    /// Compiled rules, as `main` held them. Only this form records the fixtures.
    Compiled,
    /// Stored tables listing the holidays the compiled rules give, over the same coverage.
    Table,
}

/// The calendar a fixture `bond` names, in the run's form.
fn calendar_of(bond: &BondReferenceData) -> Arc<ResolvedCalendar> {
    match crate::CALENDAR_FORM {
        CalendarForm::Compiled => calendars::fixture_calendar_of(bond),
        CalendarForm::Table => calendars::fixture_table_of(bond),
    }
}

/// The fixture bonds' calendar, `fixture-calendar`, in the run's form.
fn bond_calendar() -> Arc<ResolvedCalendar> {
    calendar_of(&fixture::bond())
}

/// `definition` in the run's form.
fn in_form(definition: MasterDefinition) -> MasterDefinition {
    match (crate::CALENDAR_FORM, definition) {
        (CalendarForm::Table, MasterDefinition::Calendar(calendar)) => {
            MasterDefinition::Calendar(std::sync::Arc::new(calendars::as_table(&calendar)))
        }
        (_, definition) => definition,
    }
}

/// `in_force` with each benchmark security's calendar in the run's form.
fn rule_in_form(mut in_force: PricingRuleInForce) -> PricingRuleInForce {
    if let Some(set) = &mut in_force.benchmark_set {
        for quote in &mut Arc::make_mut(set).quotes {
            quote.calendar = calendar_of(&quote.bond);
        }
    }
    in_force
}

/// The runtime fixture's store, with the fixture calendar revised to the run's form.
async fn baseline_setup() -> Setup {
    let setup = setup().await;
    if crate::CALENDAR_FORM == CalendarForm::Table {
        calendars::revise_fixture_calendar(
            setup.storage.bonds.as_ref(),
            "baseline-calendar-table",
            fixture::time("2025-01-01T00:00:01Z"),
            calendars::as_table,
        )
        .await;
    }
    setup
}

/// One case's values by measure or label, each as the text its fixture holds.
#[derive(Default)]
struct Values(BTreeMap<String, String>);

impl Values {
    fn put(&mut self, key: impl Into<String>, value: String) {
        let key = key.into();
        if let Some(earlier) = self.0.insert(key.clone(), value) {
            panic!("{key} is recorded twice, first as {earlier}");
        }
    }

    fn float(&mut self, key: impl Into<String>, value: f64) {
        self.put(key, format!("{value:?}"));
    }

    fn decimal(&mut self, key: impl Into<String>, value: Decimal) {
        self.put(key, value.to_string());
    }

    fn optional_decimal(&mut self, key: impl Into<String>, value: Option<Decimal>) {
        let text = value.map_or_else(|| "none".to_owned(), |value| value.to_string());
        self.put(key, text);
    }

    fn date(&mut self, key: impl Into<String>, value: Date) {
        self.put(key, value.to_string());
    }

    /// A status, quality or error code, by its name.
    fn name(&mut self, key: impl Into<String>, value: impl Debug) {
        self.put(key, format!("{value:?}"));
    }
}

/// Compare `values` with `case`'s fixture key by key, or write the fixture when recording.
fn check(case: &str, values: Values) {
    assert!(!values.0.is_empty(), "{case} records nothing");
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/calendar-baseline")
        .join(format!("{case}.json"));
    if crate::CALENDAR_FORM == CalendarForm::Compiled
        && std::env::var(RECORD).is_ok_and(|flag| flag == "1")
    {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let text = serde_json::to_string_pretty(&values.0).unwrap();
        std::fs::write(&path, text + "\n").unwrap();
        return;
    }
    let text = std::fs::read_to_string(&path).unwrap_or_else(|error| {
        panic!(
            "{case}: no baseline at {}: {error}; record it with {RECORD}=1",
            path.display()
        )
    });
    let baseline: BTreeMap<String, String> = serde_json::from_str(&text).unwrap();
    let keys: BTreeSet<&String> = baseline.keys().chain(values.0.keys()).collect();
    let shown = |value: Option<&String>| value.map_or("absent", String::as_str).to_owned();
    for key in keys {
        let (expected, actual) = (baseline.get(key), values.0.get(key));
        assert!(
            expected == actual,
            "{case}: {key} is {} where the baseline holds {}",
            shown(actual),
            shown(expected)
        );
    }
}

/// `result`'s status and quality, each measure it publishes and each failed measure's error
/// code, under `prefix`.
fn record_result(values: &mut Values, prefix: &str, result: &ResultEnvelope) {
    values.name(format!("{prefix}status"), result.status());
    values.name(format!("{prefix}quality"), result.quality());
    for (measure, published) in result.results() {
        let key = format!("{prefix}{}", measure.as_str());
        match &published.value {
            MeasureValue::Money(value) => values.decimal(key, value.value().decimal()),
            MeasureValue::Price(value) => values.decimal(key, value.value().decimal()),
            MeasureValue::Rate(value) => values.decimal(key, value.value().decimal()),
            MeasureValue::Bps(value) => values.decimal(key, value.value().decimal()),
            MeasureValue::ModelMoney(value) => values.float(key, value.value().get()),
            MeasureValue::ModelPrice(value) => values.float(key, value.value().get()),
            MeasureValue::ModelRate(value) => values.float(key, value.value().get()),
            MeasureValue::ModelBps(value) => values.float(key, value.value().get()),
            MeasureValue::ModelYears(value) => values.float(key, value.value().get()),
            MeasureValue::ModelYearsSquared(value) => values.float(key, value.value().get()),
            MeasureValue::Risk(_) => panic!("{key}: a structured risk is not a plain number"),
        }
    }
    for (n, error) in result.errors().iter().enumerate() {
        let field = error.field().map_or_else(|| n.to_string(), str::to_owned);
        values.name(format!("{prefix}error.{field}"), error.code());
    }
}

/// Each measure `quote` holds, under `prefix`. Its timestamp, source and pricing spec are
/// not values.
fn record_quote(values: &mut Values, prefix: &str, quote: &BondQuoteOutput) {
    for (name, value) in [
        ("clean_price_bid", quote.clean_price_bid),
        ("clean_price_mid", quote.clean_price_mid),
        ("clean_price_ask", quote.clean_price_ask),
        ("accrued_interest", quote.accrued_interest),
        ("factor", quote.factor),
        ("ytm_bid", quote.ytm_bid),
        ("ytm_mid", quote.ytm_mid),
        ("ytm_ask", quote.ytm_ask),
        ("ytw", quote.ytw),
        ("ytc", quote.ytc),
        ("z_spread_bid", quote.z_spread_bid),
        ("z_spread_mid", quote.z_spread_mid),
        ("z_spread_ask", quote.z_spread_ask),
        ("i_spread_bid", quote.i_spread_bid),
        ("i_spread_mid", quote.i_spread_mid),
        ("i_spread_ask", quote.i_spread_ask),
        ("g_spread_bid", quote.g_spread_bid),
        ("g_spread_mid", quote.g_spread_mid),
        ("g_spread_ask", quote.g_spread_ask),
        ("asw_bid", quote.asw_bid),
        ("asw_mid", quote.asw_mid),
        ("asw_ask", quote.asw_ask),
        ("oas_bid", quote.oas_bid),
        ("oas_mid", quote.oas_mid),
        ("oas_ask", quote.oas_ask),
        ("discount_margin_bid", quote.discount_margin_bid),
        ("discount_margin_mid", quote.discount_margin_mid),
        ("discount_margin_ask", quote.discount_margin_ask),
        ("simple_margin_bid", quote.simple_margin_bid),
        ("simple_margin_mid", quote.simple_margin_mid),
        ("simple_margin_ask", quote.simple_margin_ask),
        ("modified_duration", quote.modified_duration),
        ("macaulay_duration", quote.macaulay_duration),
        ("effective_duration", quote.effective_duration),
        ("spread_duration", quote.spread_duration),
        ("convexity", quote.convexity),
        ("effective_convexity", quote.effective_convexity),
        ("dv01", quote.dv01),
        ("pv01", quote.pv01),
        ("cs01", quote.cs01),
        ("zero_pv01_signed", quote.zero_pv01_signed),
        ("z_pv01_signed", quote.z_pv01_signed),
    ] {
        if let Some(value) = value {
            values.decimal(format!("{prefix}{name}"), value);
        }
    }
    for (tenor, duration) in quote.key_rate_durations.iter().flatten() {
        values.decimal(format!("{prefix}krd_{tenor}"), *duration);
    }
    for (n, error) in quote.measure_errors.iter().enumerate() {
        let field = error.field().map_or_else(|| n.to_string(), str::to_owned);
        values.name(format!("{prefix}error.{field}"), error.code());
    }
}

fn date(text: &str) -> Date {
    Date::parse(text).unwrap()
}

fn business_date(text: &str) -> BusinessDate {
    BusinessDate::parse(text).unwrap()
}

/// The fixture bond as a zero: no coupon, redeemed at par on 15 January 2030, unadjusted,
/// under a convention pack of its own.
fn zero(mut bond: BondReferenceData) -> BondReferenceData {
    bond.bond_type = BondType::ZeroCoupon;
    bond.coupon_rate = None;
    let terms = bond.contractual_terms.as_mut().unwrap();
    terms.settings.business_day_convention =
        convex_core::calendars::BusinessDayConvention::Unadjusted;
    terms.convention.id = ReferenceDataId::new("fixture-convention-zero").unwrap();
    bond
}

/// The router's quote of `bond` at `settlement` from `clean_price_mid`, over the level
/// stage's USD curve as its discount and benchmark curve.
fn router_quote(
    bond: &BondReferenceData,
    settlement: Date,
    clean_price_mid: Decimal,
) -> BondQuoteOutput {
    let curve = level_rules::curve(settlement);
    let input = PricingInput::with_mid_price(
        bond.clone(),
        calendar_of(bond),
        settlement,
        Some(clean_price_mid),
        Some(curve.clone()),
        Some(curve),
        None,
        None,
    );
    PricingRouter::new().price(&input).unwrap()
}

/// The fixture's settlement date, and dates either side of its coupons that roll: Monday 18
/// January 2027 is a SIFMA holiday, 15 January 2028 a Saturday and the Monday after it a
/// SIFMA holiday, 15 July 2028 a Saturday, 15 January 2029 a SIFMA holiday Monday and 15
/// July 2029 a Sunday.
const ROLLED_SETTLEMENTS: [&str; 8] = [
    "2026-10-06",
    "2027-01-15",
    "2027-01-19",
    "2028-01-14",
    "2028-01-18",
    "2028-01-19",
    "2029-01-16",
    "2029-07-16",
];

/// The sinking-fund reference pack: its bond, quotes and entitled cash.
fn sinking_fund_pack() -> Value {
    serde_json::from_str(include_str!("../fixtures/sinking-fund-quotes.json")).unwrap()
}

fn pack_decimal(value: &Value) -> Decimal {
    value.as_str().unwrap().parse().unwrap()
}

/// The 2- and 10-year government notes of the `UST-OTR` set, with their tenors.
fn benchmark_notes() -> [(BondReferenceData, &'static str); 2] {
    [
        (
            government_note("UST-2Y", "2028-01-15", "0.035", "91282CAA9"),
            "2Y",
        ),
        (
            government_note("UST-10Y", "2035-01-15", "0.04125", "91282CBB6"),
            "10Y",
        ),
    ]
}

#[test]
fn a_fixed_bullet_priced_by_the_router() {
    let mut values = Values::default();
    for settlement in ROLLED_SETTLEMENTS {
        let quote = router_quote(&fixture::bond(), date(settlement), dec!(99.25));
        record_quote(&mut values, &format!("{settlement}."), &quote);
    }
    check("router_fixed_bullet", values);
}

#[test]
fn a_sinking_fund_bond_priced_by_the_router() {
    let bond = products::sinker(corporate("SINKER", "2032-03-15", "0.06"));
    let mut values = Values::default();
    for case in sinking_fund_pack()["quotes"].as_array().unwrap() {
        let settlement = case["settlement"].as_str().unwrap();
        let quote = router_quote(
            &bond,
            date(settlement),
            pack_decimal(&case["clean_price_mid"]),
        );
        record_quote(&mut values, &format!("{settlement}."), &quote);
    }
    check("router_sinking_fund", values);
}

#[test]
fn a_zero_priced_by_the_router() {
    let bond = zero(fixture::bond());
    let mut values = Values::default();
    for settlement in ["2026-10-06", "2029-01-16", "2030-01-14"] {
        let quote = router_quote(&bond, date(settlement), dec!(84.5));
        record_quote(&mut values, &format!("{settlement}."), &quote);
    }
    check("router_zero", values);
}

/// A corporate bullet priced from a level by each method over the `UST-OTR` set, as the
/// calculator prices it, and its G-spread over the set; a sinking-fund bond priced under a
/// rule whose G-spread reads the set at its average life or its maturity; a zero from a
/// price.
#[test]
fn levels_priced_by_the_level_stage_with_their_g_spreads() {
    let settlement = date(level_rules::SETTLEMENT);
    let discount = level_rules::curve(settlement);
    let notes = benchmark_notes();
    let yields = BenchmarkYieldCache::default();
    let mut values = Values::default();
    for (note, tenor) in &notes {
        let quote = router_quote(note, settlement, BENCHMARK_CLEAN_PRICE);
        values.optional_decimal(format!("benchmark.{tenor}.ytm_mid"), quote.ytm_mid);
    }
    let bullet = corporate("CORP", "2030-01-15", "0.05375");
    let set = rule_in_form(rule_in_force(json!({"kind": "price"}), &notes));
    for (label, method, level) in [
        ("price", json!({"kind": "price"}), dec!(98)),
        ("yield", json!({"kind": "yield"}), dec!(0.0612)),
        ("z_spread", json!({"kind": "z_spread"}), dec!(150)),
        (
            "benchmark_spread",
            json!({"kind": "benchmark_spread", "tenor": "10Y"}),
            dec!(125),
        ),
        (
            "asset_swap_par",
            json!({"kind": "asset_swap_par"}),
            dec!(125),
        ),
    ] {
        let method: PricingMethod = serde_json::from_value(method).unwrap();
        let mut pricing = price_by_method(
            &bullet,
            &bond_calendar(),
            Some(&set),
            &method,
            level,
            settlement,
            QuotedOver::curve(Some(&discount)),
            &yields,
        )
        .unwrap();
        let prefix = format!("bullet.{label}.");
        values.decimal(format!("{prefix}clean_price_mid"), pricing.clean_price_mid);
        if let Some(benchmark) = &pricing.benchmark {
            values.float(format!("{prefix}benchmark_ytm"), benchmark.ytm);
        }
        let input = PricingInput::with_mid_price(
            bullet.clone(),
            bond_calendar(),
            settlement,
            Some(pricing.clean_price_mid),
            Some(discount.clone()),
            Some(discount.clone()),
            pricing.g_spread_set.take(),
            None,
        );
        let quote = PricingRouter::new().price(&input).unwrap();
        values.optional_decimal(format!("{prefix}g_spread_mid"), quote.g_spread_mid);
        values.optional_decimal(format!("{prefix}ytm_mid"), quote.ytm_mid);
    }

    let sinker = products::sinker(corporate("SINKER", "2032-03-15", "0.06"));
    let pack = sinking_fund_pack();
    for case in pack["quotes"].as_array().unwrap() {
        let on = case["settlement"].as_str().unwrap();
        for (label, basis) in [
            ("average_life", TenorBasis::AverageLife),
            ("maturity", TenorBasis::Maturity),
        ] {
            let mut in_force = rule_in_form(rule_in_force(json!({"kind": "price"}), &notes));
            in_force.rule.tenor_basis = basis;
            let mut pricing = price_under_rule(
                &sinker,
                &bond_calendar(),
                Some(&in_force),
                QuotedInput::Price(pack_decimal(&case["clean_price_per_current_face"])),
                date(on),
                QuotedOver::default(),
                &BenchmarkYieldCache::default(),
            )
            .unwrap();
            let prefix = format!("sinker.{on}.{label}.");
            values.decimal(format!("{prefix}clean_price_mid"), pricing.clean_price_mid);
            values.optional_decimal(format!("{prefix}factor"), pricing.factor);
            if let Some(refused) = pricing.g_spread_refused {
                values.put(format!("{prefix}g_spread_refused"), refused.to_owned());
            }
            let input = PricingInput::with_mid_price(
                sinker.clone(),
                bond_calendar(),
                date(on),
                Some(pricing.clean_price_mid),
                Some(level_rules::curve(date(on))),
                None,
                pricing.g_spread_set.take(),
                None,
            );
            let quote = PricingRouter::new().price(&input).unwrap();
            values.optional_decimal(format!("{prefix}g_spread_mid"), quote.g_spread_mid);
        }
    }

    let by_price = price_by_method(
        &zero(corporate("ZERO", "2030-01-15", "0.05375")),
        &bond_calendar(),
        None,
        &PricingMethod::Price {},
        dec!(84.5),
        settlement,
        QuotedOver::curve(Some(&discount)),
        &yields,
    )
    .unwrap();
    values.decimal("zero.price.clean_price_mid", by_price.clean_price_mid);
    check("level_pricing", values);
}

/// The records a started captured runtime publishes, by instrument.
fn published(engine: &PricingEngine) -> BTreeMap<String, ResultEnvelope> {
    engine
        .runtime_results()
        .into_iter()
        .map(|record| {
            let ValuationSubject::InstrumentVersion { instrument_id, .. } =
                &record.result.provenance().subject
            else {
                panic!("an instrument valuation")
            };
            (instrument_id.as_str().to_owned(), record.result.clone())
        })
        .collect()
}

/// A started captured runtime over `setup`'s plan.
async fn started(setup: &Setup) -> Arc<PricingEngine> {
    let engine = make_engine(
        setup,
        archive(setup),
        setup.plan.clone(),
        setup.store.clone(),
        RuntimeInput::Captured,
    );
    engine.start().await.unwrap();
    engine
}

/// Activate configuration `version` as stored, so the runtime values requests under it.
async fn activate(setup: &Setup, version: u64) {
    let config = setup
        .storage
        .configs
        .get_version("CONFIG-RESTORE", version)
        .await
        .unwrap()
        .unwrap();
    configuration::activate_pricing(setup, &config).await;
}

/// BOND-001's stored reference as a request at the fixture's cutoff resolves it.
async fn stored_reference(engine: &PricingEngine) -> ResolvedBondReference {
    let cutoff = fixture::time("2026-10-02T15:00:00Z");
    engine
        .reference_at_for_pricing(
            &fixture::bond().instrument_id,
            ReferenceLookup {
                as_of: cutoff,
                known_at: cutoff,
            },
        )
        .await
        .unwrap()
        .unwrap()
}

/// Commit version 2 of BOND-001 as `bond`, with `master_changes`.
async fn update_bond(setup: &Setup, bond: BondReferenceData, master_changes: Vec<MasterChange>) {
    setup
        .storage
        .bonds
        .commit(
            &ReferenceCommand {
                idempotency_key: RequestId::new("baseline-terms").unwrap(),
                changes: vec![ReferenceChange::Update {
                    bond: Box::new(bond),
                    expected_version: fixture::version(1),
                }],
                master_changes: master_changes
                    .into_iter()
                    .map(|change| MasterChange {
                        definition: in_form(change.definition),
                        ..change
                    })
                    .collect(),
            },
            fixture::time("2025-06-01T00:00:00Z"),
        )
        .await
        .unwrap();
}

/// BOND-001 quoted by `method` from 2025-06-02.
async fn commit_rule(setup: &Setup, method: Value) {
    setup
        .storage
        .bonds
        .commit(
            &ReferenceCommand {
                idempotency_key: RequestId::new("baseline-rule").unwrap(),
                changes: vec![],
                master_changes: vec![products::pricing_rule("BOND-001", method)],
            },
            fixture::time("2025-06-02T00:00:00Z"),
        )
        .await
        .unwrap();
}

/// The plan's measures.
fn measures<'a>(names: impl IntoIterator<Item = &'a &'static str>) -> Vec<MeasureId> {
    names
        .into_iter()
        .map(|name| MeasureId::new(*name).unwrap())
        .collect()
}

/// The fixture bullet under configuration version 2, whose discount curve is its swap curve
/// too, so the runtime publishes every measure.
#[tokio::test]
async fn a_fixed_bullet_valued_by_the_runtime() {
    let mut setup = baseline_setup().await;
    let mut config = fixture::config();
    config.analytics_curves.swap_curve = Some(config.analytics_curves.discount_curve.clone());
    config.version = 2;
    setup.storage.configs.save(&config).await.unwrap();
    setup.plan.assembly.configuration.version = fixture::version(2);
    setup.plan.measures = measures(&RUNTIME_MEASURES);
    let engine = started(&setup).await;
    let mut values = Values::default();
    record_result(&mut values, "", &published(&engine)["BOND-001"]);
    engine.shutdown().await.unwrap();
    check("runtime_fixed_bullet", values);
}

/// The fixture bond as a zero, valued by the runtime as the bullet is.
#[tokio::test]
async fn a_zero_valued_by_the_runtime() {
    let mut setup = baseline_setup().await;
    let bond = zero(fixture::bond());
    let convention = vec![products::convention(&bond)];
    update_bond(&setup, bond, convention).await;
    let mut config = fixture::config();
    config.analytics_curves.swap_curve = Some(config.analytics_curves.discount_curve.clone());
    config.version = 2;
    setup.storage.configs.save(&config).await.unwrap();
    let plan = &mut setup.plan;
    plan.assembly.instruments[0].version = fixture::version(2);
    plan.assembly.configuration.version = fixture::version(2);
    plan.measures = measures(&RUNTIME_MEASURES);
    let engine = started(&setup).await;
    let mut values = Values::default();
    record_result(&mut values, "", &published(&engine)["BOND-001"]);
    engine.shutdown().await.unwrap();
    check("runtime_zero", values);
}

/// The sinking-fund reference bond and a 2- and 10-year Treasury, each valued from its
/// price: the sinker at 99.5 per 100 current face, the notes at 99.50 and 98.25. The
/// sinker's rule reads its G-spread over the notes at its average life.
#[tokio::test]
async fn a_sinking_fund_bond_valued_by_the_runtime() {
    let mut setup = baseline_setup().await;
    let mut sinker = fixture::bond();
    sinker.instrument_id = convex_core::ids::InstrumentId::new("SINKER");
    sinker.isin = Some("fixture-isin-sinker".into());
    sinker.cusip = Some("fixture-cusip-sinker".into());
    let sinker = products::sinker(sinker);
    let treasury = |id: &str, maturity: &str, coupon: &str, cusip: &str| {
        let mut bond = fixture::bond();
        bond.instrument_id = convex_core::ids::InstrumentId::new(id);
        bond.isin = None;
        bond.cusip = Some(cusip.into());
        bond.issuer_type = IssuerType::Sovereign;
        bond.maturity_date = Some(date(maturity));
        bond.coupon_rate = Some(coupon.parse().unwrap());
        bond.day_count = "ACT/ACT ICMA".into();
        bond.contractual_terms = Some(fixture::reference_terms::terms(&bond));
        bond
    };
    let notes = [
        treasury("UST-2Y", "2028-01-15", "0.035", "91282CAA9"),
        treasury("UST-10Y", "2035-01-15", "0.04125", "91282CBB6"),
    ];
    let master = |kind: &str, definition: Value| -> MasterChange {
        serde_json::from_value(json!({
            "expected_version": null,
            "definition": {"kind": kind, "definition": definition},
        }))
        .unwrap()
    };
    let effective = json!({"from": "2025-01-01T00:00:00Z", "until": null});
    let provenance = json!({"source": "desk", "evidence_reference": "sinking-fund-test"});
    let mut master_changes = vec![products::convention(&sinker)];
    master_changes.extend(
        fixture::reference_terms::resources(&notes[0])
            .into_iter()
            .filter(|change| matches!(change.definition, MasterDefinition::Convention(_))),
    );
    master_changes.push(master(
        "benchmark_set",
        json!({
            "benchmark_set_id": "UST-OTR",
            "currency": "USD",
            "securities": [
                {"tenor": "2Y", "instrument_id": "UST-2Y", "version": 1},
                {"tenor": "10Y", "instrument_id": "UST-10Y", "version": 1},
            ],
            "effective": effective,
            "provenance": provenance,
        }),
    ));
    let commit = |key: &str, changes, master_changes| ReferenceCommand {
        idempotency_key: RequestId::new(key).unwrap(),
        changes,
        master_changes,
    };
    let at = fixture::time("2025-06-01T00:00:00Z");
    let created: Vec<ReferenceChange> = std::iter::once(&sinker)
        .chain(&notes)
        .map(|bond| ReferenceChange::Create {
            bond: Box::new(bond.clone()),
        })
        .collect();
    let bonds = &setup.storage.bonds;
    bonds
        .commit(&commit("sinking-fund-desk", created, master_changes), at)
        .await
        .unwrap();
    let rule = master(
        "pricing_rule",
        json!({
            "instrument_id": "SINKER",
            "method": {"kind": "price"},
            "benchmark_set_id": "UST-OTR",
            "tenor_basis": "average_life",
            "effective": effective,
            "provenance": provenance,
        }),
    );
    bonds
        .commit(&commit("sinking-fund-rule", vec![], vec![rule]), at)
        .await
        .unwrap();
    let record = recipes::record(recipes::recipe());
    setup.storage.curves.save_recipe(&record).await.unwrap();
    let plan = &mut setup.plan;
    plan.assembly.curves.clear();
    plan.assembly.curve_recipes = vec![record];
    for (id, price) in [
        ("SINKER", "99.5"),
        ("UST-2Y", "99.50"),
        ("UST-10Y", "98.25"),
    ] {
        plan.assembly.instruments.push(InstrumentPin {
            instrument_id: InstrumentId::new(id).unwrap(),
            version: fixture::version(1),
        });
        let mut quote = plan.assembly.quotes[0].clone();
        quote.key.instrument_id = convex_core::ids::InstrumentId::new(id);
        plan.assembly.quotes.push(quote);
        let mut event = fixture::event(1, 0, 0, price);
        event.source_time_ms = plan.seed_events[0].source_time_ms;
        event.receive_time_ms = plan.seed_events[0].receive_time_ms;
        event.key.instrument_id = convex_core::ids::InstrumentId::new(id);
        plan.seed_events.push(event);
    }
    plan.measures = measures(SINKING_FUND_MEASURES.iter().chain(&["g_spread_mid"]));
    let engine = started(&setup).await;
    let results = published(&engine);
    engine.shutdown().await.unwrap();
    let mut values = Values::default();
    for (id, label) in [
        ("SINKER", "sinker"),
        ("UST-2Y", "treasury_2y"),
        ("UST-10Y", "treasury_10y"),
    ] {
        record_result(&mut values, &format!("{label}."), &results[id]);
    }
    check("runtime_sinking_fund", values);
}

/// Version 2 of BOND-001 is the fixture callable under call `style`; configuration version
/// 2 carries the HW1F assumption. The plan asks for the router measures and `oas_mid`, over
/// the stored discount recipe.
async fn callable_setup(style: CallStyle) -> Setup {
    let mut setup = baseline_setup().await;
    update_bond(&setup, products::callable(fixture::bond(), style), vec![]).await;
    let mut config = fixture::config();
    config.version = 2;
    config.option_model = Some(OptionModelAssumption {
        mean_reversion: 0.03,
        volatility: 0.01,
        reason: "fictional fixture assumption".into(),
    });
    setup.storage.configs.save(&config).await.unwrap();
    let plan = &mut setup.plan;
    plan.assembly.instruments[0].version = fixture::version(2);
    plan.assembly.configuration.version = fixture::version(2);
    plan.assembly.curves.clear();
    plan.assembly.curve_recipes = vec![recipes::record(recipes::recipe())];
    plan.measures = measures(RUNTIME_MEASURES.iter().chain(&["oas_mid"]));
    setup
}

/// A started runtime over `setup`'s plan with its discount recipe stored and configuration
/// version 2 activated, so it values requests too.
async fn callable_runtime(setup: &Setup) -> Arc<PricingEngine> {
    configuration::request_runtime(setup, vec![recipes::record(recipes::recipe())]).await
}

/// A Bermudan callable on HW1F trees from its clean mid, in Live and at request time, and at
/// request time from an OAS of 50 bp.
#[tokio::test]
async fn a_bermudan_callable_valued_on_hw1f_trees() {
    let setup = callable_setup(CallStyle::Bermudan).await;
    let engine = callable_runtime(&setup).await;
    let stream = published(&engine).remove("BOND-001").unwrap();
    let mut values = Values::default();
    record_result(&mut values, "live.", &stream);
    let mark = QuotedInput::Price(dec!(99.25));
    let at = setup.plan.settlement_date;
    let valued = configuration::value_quoted_at(&engine, &stream, at, Some(mark))
        .await
        .unwrap();
    record_result(&mut values, "request.", valued.result.envelope());
    let by_oas =
        configuration::value_quoted_at(&engine, &stream, at, Some(QuotedInput::Oas(dec!(50))))
            .await
            .unwrap();
    record_result(&mut values, "request.oas_50.", by_oas.result.envelope());
    engine.shutdown().await.unwrap();
    check("callable_hw1f", values);
}

/// A Bermudan callable under an `oas` rule, its quote holding an OAS of 50 bp and a price,
/// in Live, and at request time from that OAS and from the price Live gives.
#[tokio::test]
async fn a_bermudan_callable_under_an_oas_rule() {
    let mut setup = callable_setup(CallStyle::Bermudan).await;
    let plan = &mut setup.plan;
    products::also_quote_in(
        &mut plan.assembly.quotes[0],
        &mut plan.seed_events[0],
        QuoteField::MidSpread,
        Decimal::from(50),
    );
    commit_rule(&setup, json!({"kind": "oas"})).await;
    let engine = callable_runtime(&setup).await;
    let stream = published(&engine).remove("BOND-001").unwrap();
    let mut values = Values::default();
    record_result(&mut values, "live.", &stream);
    let MeasureValue::Price(clean) =
        &stream.results()[&MeasureId::new("clean_price_mid").unwrap()].value
    else {
        panic!("a clean price")
    };
    let at = setup.plan.settlement_date;
    for (label, mark) in [
        ("request.by_oas.", QuotedInput::Level(dec!(50))),
        (
            "request.by_price.",
            QuotedInput::Price(clean.value().decimal()),
        ),
    ] {
        let valued = configuration::value_quoted_at(&engine, &stream, at, Some(mark))
            .await
            .unwrap();
        record_result(&mut values, label, valued.result.envelope());
    }
    engine.shutdown().await.unwrap();
    check("callable_hw1f_oas_rule", values);
}

/// Version 2 of BOND-001 is the fixture callable quoted by `method` under a pricing rule,
/// its quote holding `mark` in `field`, with no option model.
async fn workout_setup(method: Value, field: QuoteField, mark: Decimal) -> Setup {
    let mut setup = baseline_setup().await;
    let callable = products::callable(fixture::bond(), CallStyle::Bermudan);
    let rule = products::pricing_rule("BOND-001", method);
    update_bond(&setup, callable, vec![rule]).await;
    let plan = &mut setup.plan;
    plan.assembly.instruments[0].version = fixture::version(2);
    products::quote_in(
        &mut plan.assembly.quotes[0],
        &mut plan.seed_events[0],
        field,
        mark,
    );
    plan.measures = measures(&WORKOUT_MEASURES);
    setup
}

/// A callable on its workouts quoted by `method` at `mark`: in Live, at request time from
/// the same mark, and as the calculator lists each workout.
async fn callable_on_workouts(case: &str, method: Value, field: QuoteField, mark: Decimal) {
    let setup = workout_setup(method.clone(), field, mark).await;
    let engine = started(&setup).await;
    activate(&setup, 1).await;
    let stream = published(&engine).remove("BOND-001").unwrap();
    let mut values = Values::default();
    record_result(&mut values, "live.", &stream);
    let at = setup.plan.settlement_date;
    let quoted = match field {
        QuoteField::MidPrice => QuotedInput::Price(mark),
        _ => QuotedInput::Level(mark),
    };
    let valued = configuration::value_quoted_at(&engine, &stream, at, Some(quoted))
        .await
        .unwrap();
    record_result(&mut values, "request.", valued.result.envelope());
    let reference = stored_reference(&engine).await;
    engine.shutdown().await.unwrap();
    let method: PricingMethod = serde_json::from_value(method).unwrap();
    let calculation =
        calculate_on_workouts(&reference, &Default::default(), &method, mark, at.date()).unwrap();
    let valuation = &calculation.valuation;
    values.decimal("calculation.clean_price", valuation.clean_price);
    values.float("calculation.dirty_price", valuation.dirty_price);
    values.float("calculation.accrued", valuation.accrued);
    values.float("calculation.yield_to_worst", valuation.yield_to_worst);
    values.float("calculation.years_to_worst", valuation.years_to_worst);
    if let Some(risk) = valuation.risk_to_worst {
        values.float("calculation.modified_duration", risk.modified_duration);
        values.float("calculation.convexity", risk.convexity);
        values.float("calculation.dv01", risk.dv01_per100);
    }
    let workouts = calculation.workouts.iter().chain([&calculation.worst]);
    for (n, workout) in workouts.enumerate() {
        let prefix = if n == calculation.workouts.len() {
            "calculation.worst.".to_owned()
        } else {
            format!("calculation.workout.{n}.")
        };
        values.date(format!("{prefix}date"), workout.date);
        values.float(format!("{prefix}yield"), workout.decimal_yield);
        match workout.redemption {
            Redemption::Maturity => values.put(format!("{prefix}redemption"), "maturity".into()),
            Redemption::Call { call_price } => {
                values.decimal(format!("{prefix}call_price"), call_price)
            }
        }
    }
    check(case, values);
}

#[tokio::test]
async fn a_callable_quoted_by_price_on_its_workouts() {
    callable_on_workouts(
        "callable_workouts_by_price",
        json!({"kind": "price"}),
        QuoteField::MidPrice,
        dec!(99.25),
    )
    .await;
}

#[tokio::test]
async fn a_callable_quoted_by_yield_to_worst_on_its_workouts() {
    callable_on_workouts(
        "callable_workouts_by_yield",
        json!({"kind": "yield"}),
        QuoteField::MidYield,
        dec!(0.045),
    )
    .await;
}

/// Version 2 of BOND-001 is the fixture perpetual, quoted by `method` under a pricing rule,
/// on a weekends-only calendar and convention pack of its own, its quote holding `mark` in
/// `field`.
async fn perpetual_setup(method: Value, field: QuoteField, mark: Decimal) -> Setup {
    let mut setup = baseline_setup().await;
    let bond = products::perpetual(fixture::bond());
    // The issuer is stored already.
    let mut master_changes =
        fixture::reference_terms::resources_on(&bond, products::PERPETUAL_CALENDAR).split_off(1);
    master_changes.push(products::pricing_rule("BOND-001", method));
    update_bond(&setup, bond, master_changes).await;
    let plan = &mut setup.plan;
    plan.assembly.instruments[0].version = fixture::version(2);
    products::quote_in(
        &mut plan.assembly.quotes[0],
        &mut plan.seed_events[0],
        field,
        mark,
    );
    plan.measures = measures(&PERPETUAL_MEASURES);
    setup
}

/// A perpetual's path: its call date, or the perpetuity.
fn workout(path: PerpetualWorkout) -> String {
    match path {
        PerpetualWorkout::Call { date } => date.to_string(),
        PerpetualWorkout::Perpetuity => "perpetuity".to_owned(),
    }
}

/// A perpetual quoted by `method` at `mark`: in Live, at request time from the same mark,
/// as the calculator lists each path, and its G-spread over the `UST-OTR` set at the worst.
async fn perpetual_on_workouts(case: &str, method: Value, field: QuoteField, mark: Decimal) {
    let setup = perpetual_setup(method.clone(), field, mark).await;
    let engine = started(&setup).await;
    activate(&setup, 1).await;
    let stream = published(&engine).remove("BOND-001").unwrap();
    let mut values = Values::default();
    record_result(&mut values, "live.", &stream);
    let at = setup.plan.settlement_date;
    let quoted = match field {
        QuoteField::MidPrice => QuotedInput::Price(mark),
        _ => QuotedInput::Level(mark),
    };
    let valued = configuration::value_quoted_at(&engine, &stream, at, Some(quoted))
        .await
        .unwrap();
    record_result(&mut values, "request.", valued.result.envelope());
    let reference = stored_reference(&engine).await;
    engine.shutdown().await.unwrap();
    let method: PricingMethod = serde_json::from_value(method).unwrap();
    let calculation =
        calculate_perpetual(&reference, &Default::default(), &method, mark, at.date()).unwrap();
    let valuation = &calculation.valuation;
    values.decimal("calculation.clean_price", valuation.clean_price);
    values.float("calculation.dirty_price", valuation.dirty_price);
    values.float("calculation.accrued", valuation.accrued);
    values.float("calculation.yield_to_worst", valuation.yield_to_worst);
    values.put("calculation.worst", workout(valuation.worst));
    if let Some(risk) = valuation.risk_to_worst {
        values.float("calculation.modified_duration", risk.modified_duration);
        values.float("calculation.convexity", risk.convexity);
        values.float("calculation.dv01", risk.dv01_per100);
    }
    values.date("calculation.horizon", calculation.horizon);
    values.decimal("calculation.call_price", calculation.call_price);
    for (n, path) in calculation.paths.iter().enumerate() {
        values.put(
            format!("calculation.path.{n:03}.workout"),
            workout(path.workout),
        );
        values.float(format!("calculation.path.{n:03}.yield"), path.decimal_yield);
    }
    let mut in_force = rule_in_form(rule_in_force(json!({"kind": "yield"}), &benchmark_notes()));
    in_force.rule.tenor_basis = TenorBasis::Workout;
    let bond = reference.record.bond.as_ref().unwrap();
    let g_spread = perpetual_g_spread_under_rule(
        bond,
        Some(&in_force),
        valuation,
        at.date(),
        &BenchmarkYieldCache::default(),
    )
    .unwrap()
    .unwrap();
    values.decimal("g_spread_at_worst", g_spread);
    check(case, values);
}

#[tokio::test]
async fn a_perpetual_quoted_by_price() {
    perpetual_on_workouts(
        "perpetual_by_price",
        json!({"kind": "price"}),
        QuoteField::MidPrice,
        dec!(92.5),
    )
    .await;
}

#[tokio::test]
async fn a_perpetual_quoted_by_yield_to_worst() {
    perpetual_on_workouts(
        "perpetual_by_yield",
        json!({"kind": "yield"}),
        QuoteField::MidYield,
        dec!(0.055),
    )
    .await;
}

/// Version 2 of BOND-001 is the quarterly SOFR note on its rate index, with `fixings`
/// published; configuration version 2 names its projection curve. The plan asks for every
/// router measure and the discount margin, over stored discount and projection recipes.
async fn frn_setup(fixings: Vec<PublishedFixing>) -> Setup {
    let mut setup = baseline_setup().await;
    let bond = products::frn(fixture::bond());
    let master_changes = vec![products::convention(&bond), products::index(&bond)];
    update_bond(&setup, bond, master_changes).await;
    setup.fixings.publish(&fixings).await.unwrap();
    let mut config = fixture::config();
    config.version = 2;
    config.analytics_curves.frn_reference_curve =
        Some(convex_core::ids::CurveId::new("USD-SOFR-PROJECTION"));
    setup.storage.configs.save(&config).await.unwrap();
    let plan = &mut setup.plan;
    plan.assembly.instruments[0].version = fixture::version(2);
    plan.assembly.configuration.version = fixture::version(2);
    plan.assembly.curves.clear();
    plan.assembly.curve_recipes = note_recipes().map(recipes::record).to_vec();
    plan.assembly
        .required_curves
        .push(CurveId::new("USD-SOFR-PROJECTION").unwrap());
    plan.measures = measures(RUNTIME_MEASURES.iter().chain(&["discount_margin_mid"]));
    setup
}

/// The note's discount and projection recipes.
fn note_recipes() -> [Value; 2] {
    [recipes::recipe(), products::projection(recipes::recipe())]
}

/// A started runtime over `setup`'s plan with the note's recipes stored and configuration
/// version 2 activated.
async fn note_runtime(setup: &Setup) -> Arc<PricingEngine> {
    configuration::request_runtime(setup, note_recipes().map(recipes::record).to_vec()).await
}

/// The SOFR note at its clean mid of 99.25, with every fixing from 1 July: in Live, at
/// request time, and its entitled cash between settlement dates with and without a payment
/// between them.
#[tokio::test]
async fn a_floating_rate_note_on_its_index_fixings_and_projection() {
    let setup = frn_setup(products::published()).await;
    let engine = note_runtime(&setup).await;
    let stream = published(&engine).remove("BOND-001").unwrap();
    let mut values = Values::default();
    record_result(&mut values, "live.", &stream);
    let valued =
        configuration::value_at(&engine, &stream, setup.plan.settlement_date, Some("99.25"))
            .await
            .unwrap();
    record_result(&mut values, "request.", valued.result.envelope());
    let note = products::frn(fixture::bond());
    let calendars = [bond_calendar()].into_iter().collect();
    for (from, to) in [
        ("2026-10-06", "2026-10-20"),
        ("2026-10-19", "2026-10-20"),
        ("2026-10-20", "2026-11-20"),
        ("2027-01-15", "2027-01-19"),
        ("2027-01-19", "2027-01-20"),
    ] {
        let cash = engine
            .entitled_cash(fixture::version(2), &note, &calendars, date(from), date(to))
            .await
            .unwrap();
        values.optional_decimal(format!("entitled_cash.{from}.{to}"), cash);
    }
    engine.shutdown().await.unwrap();
    check("frn", values);
}

/// The SOFR note in Live settling on Friday 10 July, owed the coupon from 15 April paid on
/// the 17th, so its snapshot pins that coupon's fixings from 13 April, over curves starting
/// on the settlement date.
#[tokio::test]
async fn a_floating_rate_note_settling_before_a_payment_in_live() {
    let mut setup = frn_setup(products::published_between("2026-04-01", "2026-10-01")).await;
    setup.plan.settlement_date = business_date("2026-07-10");
    let recorded = setup.plan.assembly.as_of.datetime() - chrono::Duration::hours(1);
    let recorded = UtcTimestamp::from_datetime(recorded).unwrap();
    for record in &mut setup.plan.assembly.curve_recipes {
        recipes::start_on(record, "2026-07-10", recorded);
    }
    let engine = started(&setup).await;
    let mut values = Values::default();
    record_result(&mut values, "", &published(&engine)["BOND-001"]);
    engine.shutdown().await.unwrap();
    check("frn_settling_before_a_payment", values);
}

/// The SOFR note at request time settling on Friday 16 October, owed the coupon from 15
/// July paid on Monday the 19th, at a cutoff on the 20th, over curves starting on the 16th.
#[tokio::test]
async fn a_floating_rate_note_requested_settling_before_a_payment() {
    let setup = frn_setup(products::published_between("2026-07-01", "2026-10-19")).await;
    let engine = note_runtime(&setup).await;
    let cutoff = fixture::time("2026-10-20T15:00:00Z");
    let recorded =
        UtcTimestamp::from_datetime(cutoff.datetime() - chrono::Duration::hours(1)).unwrap();
    for recipe in note_recipes() {
        let mut record = recipes::record(recipe);
        recipes::start_on(&mut record, "2026-10-16", recorded);
        record.version = fixture::version(8);
        setup.storage.curves.save_recipe(&record).await.unwrap();
    }
    let valued = configuration::value_known_at(
        &engine,
        &InstrumentId::new("BOND-001").unwrap(),
        business_date("2026-10-16"),
        cutoff,
        Some(QuotedInput::Price(dec!(99.25))),
    )
    .await
    .unwrap();
    engine.shutdown().await.unwrap();
    let mut values = Values::default();
    record_result(&mut values, "", valued.result.envelope());
    check("frn_requested_settling_before_a_payment", values);
}

/// A desk close of one position, valued from `at_close`.
fn close_of(instrument_id: &InstrumentId, at_close: &BondQuoteOutput) -> BookCloseDefinition {
    let value = position_value(
        instrument_id,
        QuantityUnit::Face,
        Some(PricedQuote {
            quote: at_close,
            instrument_version: Version::new(1).unwrap(),
        }),
        convex_core::Currency::USD,
    );
    BookCloseDefinition {
        book_id: ReferenceDataId::new("DESK").unwrap(),
        close_date: business_date("2026-10-05"),
        basis: CloseBasis::DeskClose,
        taken_by: CloseTaker::Schedule {},
        book_version: Version::new(1).unwrap(),
        currency: "USD".into(),
        settlement_date: business_date("2026-10-06"),
        snapshot_ids: vec![SnapshotId::new("snapshot-1").unwrap()],
        market_data_set: None,
        curve_versions: vec![],
        positions: vec![ClosedPosition {
            instrument_id: instrument_id.clone(),
            quantity: ExactDecimal::new(dec!(1000)),
            unit: QuantityUnit::Face,
            value,
        }],
        effective: EffectiveInterval {
            from: fixture::time("2026-10-05T21:30:00Z"),
            until: None,
        },
        provenance: ReferenceProvenance {
            source: SourceId::new("book-close").unwrap(),
            evidence_reference: "book-close:baseline".into(),
        },
    }
}

/// The dirty price at `settlement` on the yield to maturity `bond` closed at, quoted at
/// `clean_price_mid` on 6 October 2026, as the P&L explain rolls it.
fn rolled_price(bond: &BondReferenceData, clean_price_mid: Decimal, settlement: &str) -> Decimal {
    let at_close = router_quote(bond, date("2026-10-06"), clean_price_mid);
    let held = InstrumentId::new("HELD").unwrap();
    let close = close_of(&held, &at_close);
    let now_value = close.positions[0].value.clone();
    let calendars = [calendar_of(bond)].into_iter().collect();
    let now = [CurrentPosition {
        instrument_id: &held,
        quantity: dec!(1000),
        value: &now_value,
        quoted: Some(QuotedBond {
            quote: &at_close,
            bond,
            calendars: &calendars,
        }),
    }];
    let holdings = holdings_since_close(&close, &now).unwrap();
    let explained = explain_holdings(&close, &now, holdings, date(settlement));
    let Some(HoldingRisk::Yield {
        now: Some(YieldNow {
            rolled_dirty_price: Some(rolled),
            ..
        }),
        ..
    }) = explained[0].risk
    else {
        panic!("a rolled price: {:?}", explained[0].risk)
    };
    rolled
}

/// The cash a holder settling at the first date is owed and one settling at the second is
/// not, for each product the engine projects it for, over periods holding the coupons that
/// roll and the sinker's own sinks, and the dirty price a close's yield to maturity rolls
/// to.
#[tokio::test]
async fn book_close_entitled_cash_and_rolled_prices() {
    let setup = baseline_setup().await;
    let engine = make_engine(
        &setup,
        archive(&setup),
        setup.plan.clone(),
        setup.store.clone(),
        RuntimeInput::Captured,
    );
    let bonds = [
        ("bullet", fixture::bond()),
        (
            "callable",
            products::callable(fixture::bond(), CallStyle::Bermudan),
        ),
        (
            "sinker",
            products::sinker(corporate("SINKER", "2032-03-15", "0.06")),
        ),
        ("perpetual", products::perpetual(fixture::bond())),
        ("zero", zero(fixture::bond())),
    ];
    let windows = [
        ("2026-03-01", "2026-03-20"),
        ("2026-10-06", "2027-01-19"),
        ("2027-07-14", "2027-07-16"),
        ("2027-08-20", "2027-12-01"),
        ("2028-01-14", "2028-01-17"),
        ("2028-01-14", "2028-01-18"),
        ("2028-01-14", "2028-01-19"),
        ("2028-07-14", "2028-07-17"),
        ("2028-07-14", "2028-07-18"),
        ("2029-01-12", "2029-01-16"),
        ("2029-01-12", "2029-01-17"),
        ("2029-07-13", "2029-07-16"),
        ("2029-07-13", "2029-07-17"),
        ("2029-12-31", "2030-01-16"),
        ("2030-01-01", "2030-08-01"),
    ];
    let mut values = Values::default();
    for (label, bond) in &bonds {
        let calendars = [calendar_of(bond)].into_iter().collect();
        for (from, to) in windows {
            let cash = engine
                .entitled_cash(
                    Version::new(1).unwrap(),
                    bond,
                    &calendars,
                    date(from),
                    date(to),
                )
                .await
                .unwrap();
            values.optional_decimal(format!("entitled_cash.{label}.{from}.{to}"), cash);
        }
    }
    for (label, bond, clean_price_mid) in [
        ("bullet", fixture::bond(), dec!(99.25)),
        (
            "sinker",
            products::sinker(corporate("SINKER", "2032-03-15", "0.06")),
            dec!(79.6),
        ),
        ("zero", zero(fixture::bond()), dec!(84.5)),
    ] {
        for settlement in ["2027-01-19", "2028-01-18", "2028-01-19", "2029-01-16"] {
            values.decimal(
                format!("rolled_price.{label}.{settlement}"),
                rolled_price(&bond, clean_price_mid, settlement),
            );
        }
    }
    check("book_close", values);
}

/// The fixture bond funded into EUR, its curves and its basis swap's read from one calibrated
/// group's capture.
#[tokio::test]
async fn a_bond_funded_into_eur_valued_on_a_captured_group() {
    let rates = curves::eurusd_rates();
    let built = rates::build_group_on(&rates, rates::eurusd_group(), "2026-10-02").unwrap();
    let capture = rates::only_capture(&built).clone();
    let mut setup = baseline_setup().await;
    cross_currency_bond::fund_bond_into_eur(&mut setup, &rates, capture).await;
    setup.plan.measures = measures(
        RUNTIME_MEASURES
            .iter()
            .chain(&YIELD_YIELD_MEASURES)
            .chain(&CROSS_CURRENCY_BASIS_MEASURES),
    );
    let engine = started(&setup).await;
    let mut values = Values::default();
    record_result(&mut values, "", &published(&engine)["BOND-001"]);
    engine.shutdown().await.unwrap();
    check("runtime_funded_into_eur", values);
}

/// Curves built from their definitions: a native money-market curve, and calibrated
/// curves on a weekends-only calendar and on SIFMA.
mod curves {
    use std::collections::BTreeMap;

    use convex_core::contracts::*;
    use convex_core::Date;
    use convex_curves::contracts::*;
    use convex_engine::curve_instances::*;
    use convex_ports::curve_definition::*;
    use convex_ports::reference_master::*;

    use super::rates::*;
    use super::{check, Values};

    /// Each built curve's model-time pillars with its discount factor and continuous zero
    /// rate at each, and each helper it reprices with its pillar date, model quote and
    /// discount factor there, keyed by curve id.
    fn record_curves(values: &mut Values, built: &CurveBuildOutput) {
        for key in built.curves.keys() {
            let curve = built.curves.get(key).unwrap();
            let basis = curve.recipe().time_basis;
            let at = |query: CurveQuery| curve.query(&query).unwrap().value;
            let discount_factor = |point| at(CurveQuery::DiscountFactor { point });
            let zero_rate = |point| {
                at(CurveQuery::ZeroRate {
                    point,
                    compounding: convex_core::types::Compounding::Continuous,
                    day_count: basis,
                })
            };
            let id = &key.id;
            let diagnostics = curve.diagnostics();
            for (n, years) in diagnostics.pillars.iter().enumerate() {
                let point = CurvePoint::Tenor(*years);
                let prefix = format!("{id}.pillar.{n:02}.");
                values.float(format!("{prefix}years"), *years);
                values.float(format!("{prefix}discount_factor"), discount_factor(point));
                if *years > 0.0 {
                    values.float(format!("{prefix}zero_rate"), zero_rate(point));
                }
            }
            for quote in &diagnostics.quotes {
                let prefix = format!("{id}.helper.{}.", quote.helper_id);
                let point = CurvePoint::Date(quote.pillar);
                values.date(format!("{prefix}pillar"), quote.pillar);
                values.float(format!("{prefix}model_quote"), quote.model.value);
                values.float(format!("{prefix}discount_factor"), discount_factor(point));
            }
        }
    }

    /// The multi-curve resources with each calendar in the run's form.
    pub fn rates() -> Rates {
        put_in_form(Rates::new())
    }

    /// [`rates`] with the EURUSD resources and quotes.
    pub fn eurusd_rates() -> Rates {
        let mut rates = Rates::new();
        with_eurusd(&mut rates);
        put_in_form(rates)
    }

    fn put_in_form(mut rates: Rates) -> Rates {
        for definition in rates.references.values_mut() {
            *definition = super::in_form(definition.clone());
        }
        rates
    }

    /// [`build_group`] as a snapshot rebuilds it from its capture.
    fn rebuilt_group(rates: &Rates, definitions: Vec<CurveDefinition>) -> CurveBuildOutput {
        let built = build_group(rates, definitions).unwrap();
        let at = time("2026-10-07T12:00:00Z");
        convex_engine::calibration_replay::rebuild_captured_curves(
            &built.recipes,
            &built.calibrations,
            at,
            at,
        )
        .unwrap()
    }

    /// The two-deposit discount curve on a weekends-only calendar, calibrated and replayed
    /// from its capture.
    #[test]
    fn a_calibrated_deposit_curve_on_a_weekends_only_calendar() {
        let definition = deposit_curve();
        let observables: BTreeMap<_, _> = [deposit(1), deposit(2)]
            .into_iter()
            .map(|observable| (observable.market_data_key.clone(), observable))
            .collect();
        let references = [
            (1, deposit_convention()),
            (
                17,
                super::in_form(calendar("actual-calendar", BondCalendar::WeekendsOnly)),
            ),
        ]
        .into_iter()
        .map(|(version, definition)| {
            (
                (definition.key(), Version::new(version).unwrap()),
                definition,
            )
        })
        .collect();
        let observations = ResolvedObservations {
            origin: ObservationOrigin::Supplied,
            values: deposit_values(),
        };
        let stamp = stamp("deposits.v1");
        let instances = build_curve_instances(InstanceRequest {
            upstream: &convex_engine::calibration_replay::CapturedCurves::none(),
            group: None,
            definitions: &[DefinitionVersion {
                version: Version::new(3).unwrap(),
                definition,
            }],
            observables: &observables,
            observations: &observations,
            overrides: &BTreeMap::new(),
            references: &group_references(references),
            reference_date: Date::parse("2026-10-02").unwrap(),
            as_of: stamp.recorded_at,
            stamp: &stamp,
        })
        .unwrap();
        let at = stamp.recorded_at;
        let built = convex_engine::calibration_replay::rebuild_captured_curves(
            &instances.recipes,
            &instances.calibrations,
            at,
            at,
        )
        .unwrap();
        let mut values = Values::default();
        record_curves(&mut values, &built);
        check("curve_calibrated_deposits", values);
    }

    /// The 3M projection as a native money-market curve of a deposit and an FRA from its
    /// end, starting on its reference date.
    #[test]
    fn a_money_market_curve_on_sifma() {
        let mut rates = rates();
        for id in ["USD-3M-DEPOSIT", "USD-3M-FRA"] {
            rates.change(id, |convention| convention.spot_lag_business_days = 0);
        }
        let mut values = Values::default();
        record_curves(
            &mut values,
            &rebuilt_group(&rates, vec![money_market_curve()]),
        );
        check("curve_money_market", values);
    }

    /// The USD multi-curve group on SIFMA: an OIS discount curve, its overnight projection,
    /// and the 3M and 6M projections fitted over it.
    #[test]
    fn a_calibrated_multi_curve_group_on_sifma() {
        let mut values = Values::default();
        record_curves(&mut values, &rebuilt_group(&rates(), usd_group()));
        check("curve_calibrated_usd_group", values);
    }

    /// The USD and EUR OIS curves with their overnight projections, and EUR under USD
    /// collateral fitted over them from FX forwards and basis swaps.
    #[test]
    fn a_calibrated_eurusd_group_on_target_and_usny() {
        let mut values = Values::default();
        record_curves(&mut values, &rebuilt_group(&eurusd_rates(), eurusd_group()));
        check("curve_calibrated_eurusd_group", values);
    }
}
