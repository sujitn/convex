//! A plain bullet's cross-currency yield-yield asset swap spread in a frozen snapshot: the
//! configuration's dated swap and cross-currency basis swap, on stored records, curves and
//! calendars, against the independent reference
//! `tests/scripts/cross_currency_yield_yield_reference.py`.
#[path = "support/configuration_setup.rs"]
mod configuration;
#[path = "../../convex-rates/tests/support/cross_currency.rs"]
mod cross_currency_support;
#[path = "support/curve_replay.rs"]
mod recipes;
#[path = "../../convex-rates/tests/support/mod.rs"]
mod support;

use std::sync::Arc;

use configuration::measure;
use configuration::runtime::fixture;
use convex_core::contracts::*;
use convex_core::{ids::CurveId as LibraryCurveId, Currency, Date};
use convex_engine::context::{ValuationContext, ValuationContextSpec, ValuationScenario};
use convex_engine::snapshot::{
    SnapshotValuator, BOND_NUMERICAL_POLICY, CROSS_CURRENCY_BASIS_MEASURES,
    CROSS_CURRENCY_YIELD_YIELD_MEASURE, FUNDING_LEG_BASIS_MEASURE, RUNTIME_MEASURES,
    YIELD_YIELD_MEASURES,
};
use convex_ports::configuration::{ConfigurationPin, NumericalSettings};
use convex_ports::level_pricing::{
    PricingMethod, ResolvedCrossCurrencyBasis, ResolvedDatedSwap, ResolvedPricingRule,
};
use convex_ports::quote_event::{QuoteField, QuoteUnit};
use convex_ports::reference_master::{MasterDefinition, MasterRecord};
use convex_ports::snapshot::{
    MarketSnapshot, SnapshotContent, SnapshotCurveRecipe, SnapshotFixing,
};
use cross_currency_support::{currencies, discount, joint_pin, market_recipes, number, row, text};
use rust_decimal::Decimal;
use serde_json::{json, Value};

const BOND: &str = "BOND-001";

fn reference() -> Value {
    serde_json::from_str(include_str!(
        "../../convex-analytics/tests/fixtures/cross-currency-yield-yield-spreads.json"
    ))
    .unwrap()
}

fn date(text: &str) -> Date {
    Date::parse(text).unwrap()
}

fn pin(id: &str) -> Value {
    json!({"id": id, "version": 1})
}

/// Version 1 of the master `definition` of `kind`, in force from 2000.
fn record(kind: &str, mut definition: Value) -> MasterRecord {
    definition["effective"] = json!({"from": "2000-01-01T00:00:00Z", "until": null});
    definition["provenance"] = json!({"source": "reference", "evidence_reference": "yield-yield"});
    MasterRecord {
        schema_version: SchemaVersion::V2,
        version: Version::FIRST,
        recorded_at: fixture::time("2025-01-01T00:00:00Z"),
        definition: serde_json::from_value::<MasterDefinition>(
            json!({"kind": kind, "definition": definition}),
        )
        .unwrap(),
    }
}

/// The holidays of `centres`, currencies of the pack, as the stored table `calendar_id`.
fn calendar(pack: &Value, calendar_id: &str, centres: &[&str]) -> MasterRecord {
    let holidays: std::collections::BTreeSet<&str> = centres
        .iter()
        .flat_map(|centre| pack["holidays"][centre].as_array().unwrap())
        .map(|day| day.as_str().unwrap())
        .filter(|day| date(day).is_weekday())
        .collect();
    record(
        "calendar",
        json!({
            "calendar_id": calendar_id, "weekend_days": ["saturday", "sunday"],
            "holidays": holidays, "coverage_from": "2026-01-01", "coverage_until": "2063-12-31",
        }),
    )
}

/// The pack's overnight index `id`, on its own currency's calendar, published at 08:00 the
/// next day that is open.
fn overnight_index(pack: &Value, id: &str) -> MasterRecord {
    let currency = text(&pack["indices"][id], "currency");
    record(
        "rate_index",
        json!({
            "rate_index_id": id, "index_id": id, "currency": currency, "kind": "overnight",
            "fixing_source": "administrator", "calendar": currency,
            "publication_lag_business_days": 1, "publication_utc_seconds": 28_800,
        }),
    )
}

fn day_count(pack: &Value, index: &str) -> &'static str {
    match text(&pack["indices"][index], "day_count") {
        "ACT/360" => "Act360",
        _ => "Act365Fixed",
    }
}

/// A rates convention of `legs`.
fn convention(convention_id: &str, legs: [Value; 2]) -> MasterRecord {
    record(
        "convention",
        json!({
            "convention_id": convention_id,
            "settings": {"rates": {"spot_lag_business_days": 2, "legs": legs}},
        }),
    )
}

/// The case's dated swap and its cross-currency basis swap, as records.
fn swaps(pack: &Value, case: &Value) -> (ResolvedDatedSwap, ResolvedCrossCurrencyBasis) {
    let leg = |rate: Value, frequency: &str, index: &str, calendar: &str, payment_lag: &Value| {
        json!({
            "rate": rate, "frequency": frequency, "day_count": day_count(pack, index),
            "business_day_convention": "ModifiedFollowing", "calendar": calendar,
            "payment_lag_business_days": payment_lag, "end_of_month": false, "stub": "none",
        })
    };
    let floating = |index: &str| json!({"kind": "floating", "rate_index": pin(index)});
    let (swap, basis) = (&case["swap"], &case["basis_swap"]);
    let bond_currency = text(case, "bond_currency");
    let bond_index = text(swap, "index");
    let dated = |rate| {
        leg(
            rate,
            "Annual",
            bond_index,
            bond_currency,
            &swap["payment_lag"],
        )
    };
    let [base, quote] = currencies(text(case, "pair"));
    let joint = joint_pin(text(case, "pair"));
    let basis_leg = |currency: &str| {
        let index = text(&basis["legs"][currency], "index");
        let mut leg = leg(
            floating(index),
            "Quarterly",
            index,
            &joint,
            &basis["payment_lag"],
        );
        if currency == "USD" {
            leg["notional"] = case["usd_notional"].clone();
        }
        leg
    };
    let own = calendar(pack, bond_currency, &[bond_currency]);
    let funding_currency = text(case, "funding_currency");
    let funding_index = text(&basis["legs"][funding_currency], "index");
    let rate_index = overnight_index(pack, bond_index);
    let dated_swap = ResolvedDatedSwap {
        convention: convention(
            "dated-swap",
            [dated(json!({"kind": "fixed"})), dated(floating(bond_index))],
        ),
        rate_index: rate_index.clone(),
        calendars: vec![own.clone()],
    };
    let mut calendars = vec![
        calendar(pack, &joint, &[base, quote]),
        own,
        calendar(pack, funding_currency, &[funding_currency]),
    ];
    calendars.sort_by_key(|record| match &record.definition {
        MasterDefinition::Calendar(calendar) => calendar.calendar_id.clone(),
        _ => unreachable!("a calendar"),
    });
    let basis_swap = ResolvedCrossCurrencyBasis {
        convention: convention("basis-swap", [basis_leg(base), basis_leg(quote)]),
        bond_rate_index: rate_index,
        funding_rate_index: overnight_index(pack, funding_index),
        calendars,
    };
    (dated_swap, basis_swap)
}

/// The case's bond, priced at `clean_price_paid` on its valuation date's 15:00 UTC, with its
/// swaps and the pack's curves: a snapshot of what the reference prices.
fn content(pack: &Value, case: &Value) -> SnapshotContent {
    let at = fixture::time(&format!("{}T15:00:00Z", text(case, "valuation_date")));
    let bond_currency: Currency = serde_json::from_value(case["bond_currency"].clone()).unwrap();
    let terms = &case["bond"];
    let mut bond = fixture::bond();
    bond.currency = bond_currency;
    bond.issue_date = date(text(terms, "issue_date"));
    bond.maturity_date = Some(date(text(terms, "maturity_date")));
    bond.coupon_rate = Some(text(terms, "coupon_rate").parse().unwrap());
    bond.frequency = terms["frequency"].as_u64().unwrap() as u32;
    bond.day_count = text(terms, "day_count").into();
    let mut contract = fixture::reference_terms::terms(&bond);
    // The reference's coupons are paid on their unadjusted dates.
    contract.settings.business_day_convention =
        convex_core::calendars::BusinessDayConvention::Unadjusted;
    bond.contractual_terms = Some(contract);
    let mut content = fixture::content();
    (content.as_of, content.known_at) = (at, at);
    let recorded = |definition| MasterRecord {
        schema_version: SchemaVersion::V2,
        version: Version::FIRST,
        recorded_at: fixture::time("2025-01-01T00:00:00Z"),
        definition,
    };
    let [issuer, calendar, bond_convention] = fixture::reference_terms::resources(&bond)
        .try_into()
        .map(|changes: [_; 3]| {
            changes.map(|change: convex_ports::reference_master::MasterChange| {
                recorded(change.definition)
            })
        })
        .unwrap();
    let held = &mut content.references.make_mut()[0];
    (held.issuer, held.calendar, held.convention) = (issuer, calendar, bond_convention);
    held.record.bond = Some(bond);

    let mut curves = market_recipes(pack, text(case, "valuation_date"));
    // Each currency's overnight curve, as the curve its bonds are discounted on too.
    for (curve, currency) in [("eur_ois", "EUR"), ("jpy_ois", "JPY")] {
        let mut own = curves
            .iter()
            .find(|recipe| recipe["key"]["id"] == curve)
            .unwrap()
            .clone();
        own["key"]["id"] = json!(format!("{curve}.discount"));
        own["role"] = discount(currency);
        curves.push(own);
    }
    content.curves.clear();
    content.curve_recipes = curves
        .into_iter()
        .map(|recipe| {
            let mut record = recipes::record(recipe);
            (record.source_time, record.recorded_at) = (at, at);
            record
        })
        .collect();
    content.required_curves = content
        .curve_recipes
        .iter()
        .map(|record| record.curve_id.clone())
        .collect();

    let projection = |spec: &Value| match text(spec, "projection_curve") {
        "usd_ois" => "usd_ois.sofr".to_owned(),
        other => other.to_owned(),
    };
    let (bond_leg, funding_leg) = (
        &case["basis_swap"]["legs"][text(case, "bond_currency")],
        &case["basis_swap"]["legs"][text(case, "funding_currency")],
    );
    let own_discount = match text(&case["swap"], "discount_curve") {
        "usd_ois" => "usd_ois".to_owned(),
        other => format!("{other}.discount"),
    };
    let collateral = json!(pin("CSA"));
    let configuration = &mut content.configuration;
    configuration.applies_to.currency = Some(bond_currency);
    configuration.analytics_curves.discount_curve = LibraryCurveId::new(own_discount);
    configuration.analytics_curves.swap_curve =
        Some(LibraryCurveId::new(projection(&case["swap"])));
    configuration.dated_swap = serde_json::from_value(json!({
        "convention_id": "dated-swap", "collateral_agreement": collateral,
    }))
    .unwrap();
    configuration.cross_currency_basis = serde_json::from_value(json!({
        "convention_id": "basis-swap", "collateral_agreement": collateral,
        "bond_discount_curve": bond_leg["discount_curve"],
        "funding_discount_curve": funding_leg["discount_curve"],
        "funding_projection_curve": projection(funding_leg),
    }))
    .unwrap();
    let (dated_swap, basis_swap) = swaps(pack, case);
    content.dated_swap = Some(Arc::new(dated_swap));
    content.cross_currency_basis = Some(Arc::new(basis_swap));
    let paid = text(case, "clean_price_paid").parse().unwrap();
    quote(&mut content, QuoteField::MidPrice, paid);
    content
}

/// The bond's one quote, observed at the cutoff: `value` in `field`.
fn quote(content: &mut SnapshotContent, field: QuoteField, value: Decimal) {
    let at = content.as_of.datetime().timestamp_millis();
    let quote = content.quotes[0].make_mut();
    quote.requirement.fields = vec![field];
    let image = quote.image.as_mut().unwrap();
    let mut held = image.fields.pop_first().unwrap().1;
    held.value.value = value;
    held.value.unit = field.unit();
    (held.source_time_ms, held.receive_time_ms) = (at, at);
    image.fields = [(field, held)].into();
    for event in [
        &mut image.watermark,
        quote.delivery_watermark.as_mut().unwrap(),
    ] {
        *event = fixture::event(1, at, at, "100");
    }
    assert_ne!(field.unit(), QuoteUnit::DecimalRate);
}

/// The bond settling on `settlement`, valued for every router measure and each against the
/// configured swaps.
fn valued(content: SnapshotContent, settlement: Date) -> ResultEnvelope {
    let snapshot = MarketSnapshot::new(content).unwrap();
    let content = snapshot.content();
    let build_id = ModelId::new("cross-currency-yield-yield").unwrap();
    let context = ValuationContext::new(ValuationContextSpec {
        snapshot_id: snapshot.id().clone(),
        generation: content.generation,
        subject: ValuationSubject::InstrumentVersion {
            instrument_id: InstrumentId::new(BOND).unwrap(),
            version: Version::FIRST,
        },
        valuation_time: content.as_of,
        known_at: content.known_at,
        settlement_date: BusinessDate::try_from(settlement).unwrap(),
        configuration: ConfigurationPin {
            id: SourceId::new(&content.configuration.config_id).unwrap(),
            version: Version::new(content.configuration.version).unwrap(),
        },
        model_id: ModelId::new(convex_engine::snapshot::BOND_SNAPSHOT_MODEL).unwrap(),
        build_id: build_id.clone(),
        reporting_currency: content.configuration.applies_to.currency.unwrap(),
        fixing_known_at: content.known_at,
        scenario: ValuationScenario::Base,
        numerical_settings: NumericalSettings {
            policy_id: ModelId::new(BOND_NUMERICAL_POLICY).unwrap(),
            bump_bps: FiniteF64::new(10.0).unwrap(),
        },
        measures: RUNTIME_MEASURES
            .iter()
            .chain(&YIELD_YIELD_MEASURES)
            .chain(&CROSS_CURRENCY_BASIS_MEASURES)
            .map(|measure| MeasureId::new(*measure).unwrap())
            .collect(),
    })
    .unwrap();
    SnapshotValuator::new(build_id, 1)
        .unwrap()
        .value(
            &snapshot,
            &context,
            RequestId::new("yield-yield").unwrap(),
            content.known_at,
        )
        .unwrap()
        .envelope()
        .clone()
}

fn settlement(case: &Value) -> Date {
    date(text(case, "settlement"))
}

/// Each case's spread, funding leg basis, dated swap rate and yield-yield spread are the
/// reference's, whichever currency the bond pays and funds in, settling two days on, on the
/// valuation date, or on a day one centre is closed.
#[test]
fn every_case_publishes_the_references_spread() {
    let pack = reference();
    for case in pack["cases"].as_array().unwrap() {
        let id = text(case, "id");
        let result = valued(content(&pack, case), settlement(case));
        assert_eq!(
            result.status(),
            ResultStatus::Complete,
            "{id}: {:?}",
            result.errors()
        );
        for (name, expected) in [
            (CROSS_CURRENCY_YIELD_YIELD_MEASURE, "spread_bp"),
            (FUNDING_LEG_BASIS_MEASURE, "funding_leg_basis_bp"),
            ("asw_yield_yield_mid", "yield_yield_bp"),
        ] {
            let (published, expected) = (measure(&result, name), number(case, expected));
            assert!(
                (published - expected).abs() < 5.1e-5,
                "{id} {name}: {published} against {expected}"
            );
        }
        let par_rate = measure(&result, "dated_swap_rate_mid");
        assert!((par_rate - number(case, "par_rate")).abs() < 1e-12, "{id}");
    }
}

/// The bond of `case` quoted at `level` by the cross-currency yield-yield spread, in basis
/// points, under a rule naming it.
fn quoted_at(pack: &Value, case: &Value, level: Decimal) -> SnapshotContent {
    let mut content = content(pack, case);
    content.references.make_mut()[0].pricing_rule = Some(ResolvedPricingRule {
        version: Version::FIRST,
        recorded_at: fixture::time("2025-01-01T00:00:00Z"),
        method: PricingMethod::CrossCurrencyAssetSwapYieldYield {},
        benchmark_set_id: None,
        tenor_basis: Default::default(),
    });
    quote(&mut content, QuoteField::MidSpread, level);
    content
}

/// A bond quoted by its spread is priced where its price publishes that spread: at a
/// reference case's published spread, its clean price is the one the reference paid.
#[test]
fn a_bond_quoted_by_the_spread_is_priced_back_to_the_references_price() {
    let pack = reference();
    for case in pack["cases"].as_array().unwrap() {
        let id = text(case, "id");
        let level = text(case, "spread_bp")
            .parse::<Decimal>()
            .unwrap()
            .round_dp(4);
        let result = valued(quoted_at(&pack, case, level), settlement(case));
        assert_eq!(
            result.status(),
            ResultStatus::Complete,
            "{id}: {:?}",
            result.errors()
        );
        let clean = measure(&result, "clean_price_mid");
        // 0.0001 bp moves a price by at most about 0.00001.
        assert!(
            (clean - number(case, "clean_price_paid")).abs() < 1e-5,
            "{id}: {clean}"
        );
        let published = measure(&result, CROSS_CURRENCY_YIELD_YIELD_MEASURE);
        assert_eq!(format!("{published:.4}"), format!("{level:.4}"), "{id}");
    }
}

/// The case a USD bond is funded into EUR in, whose basis swap reads four curves: `usd_ois`,
/// on which the bond is discounted too, `usd_ois.sofr`, its swap curve, and `eur_usd` and
/// `eur_ois`, which only the basis swap reads.
fn usd_into_eur(pack: &Value) -> Value {
    row(pack, "cases", "usd-into-eur-resetting").clone()
}

/// The two curves of [`usd_into_eur`] that only its basis swap reads.
const FUNDING_CURVES: [&str; 2] = ["eur_usd", "eur_ois"];

fn curve_mut<'a>(content: &'a mut SnapshotContent, curve_id: &str) -> &'a mut SnapshotCurveRecipe {
    content
        .curve_recipes
        .iter_mut()
        .find(|record| record.curve_id.as_str() == curve_id)
        .unwrap()
}

fn quality_of(result: &ResultEnvelope, name: &str) -> DataQuality {
    result.results()[&MeasureId::new(name).unwrap()].quality
}

/// Each failed measure and why, in the result's order.
fn failures(result: &ResultEnvelope) -> Vec<(&str, ErrorCode)> {
    result
        .errors()
        .iter()
        .map(|error| (error.field().unwrap(), error.code()))
        .collect()
}

/// A funding curve too old for its limit, or invalid, fails the two measures read from it,
/// saying why, and no other: the bond is not judged on it.
#[test]
fn a_funding_curve_that_is_not_usable_fails_only_the_measures_read_from_it() {
    let pack = reference();
    let case = usd_into_eur(&pack);
    let sound = valued(content(&pack, &case), settlement(&case));
    for curve_id in FUNDING_CURVES {
        for (is_stale, code) in [
            (true, ErrorCode::StaleInput),
            (false, ErrorCode::MissingMarketData),
        ] {
            let mut content = content(&pack, &case);
            let record = curve_mut(&mut content, curve_id);
            if is_stale {
                record.source_time = fixture::time("2026-12-17T14:00:00Z");
                record.recorded_at = record.source_time;
            } else {
                record.quality = DataQuality::Invalid;
            }
            let result = valued(content, settlement(&case));
            assert_eq!(result.status(), ResultStatus::Partial, "{curve_id}");
            let failed = CROSS_CURRENCY_BASIS_MEASURES.map(|measure| (measure, code));
            assert_eq!(failures(&result), failed, "{curve_id}");
            assert_eq!(result.quality(), sound.quality(), "{curve_id}");
            for (measure, value) in result.results() {
                assert_eq!(value, &sound.results()[measure], "{curve_id}");
            }
            assert_eq!(result.results().len() + 2, sound.results().len());
        }
    }
}

/// A funding curve of lower quality marks only the measures read from it. A bond quoted by the
/// spread is priced from it, so every one of its measures is marked, and one it cannot use
/// fails them all.
#[test]
fn a_funding_curves_quality_marks_what_is_read_from_it() {
    let pack = reference();
    let case = usd_into_eur(&pack);
    let mut by_price = content(&pack, &case);
    curve_mut(&mut by_price, "eur_usd").quality = DataQuality::Indicative;
    let result = valued(by_price, settlement(&case));
    assert_eq!(result.status(), ResultStatus::Complete);
    for (measure, value) in result.results() {
        let is_read_from_it = CROSS_CURRENCY_BASIS_MEASURES.contains(&measure.as_str());
        let expected = if is_read_from_it {
            DataQuality::Indicative
        } else {
            DataQuality::Valid
        };
        assert_eq!(value.quality, expected, "{measure:?}");
    }

    let level = Decimal::from(85);
    let mut by_spread = quoted_at(&pack, &case, level);
    curve_mut(&mut by_spread, "eur_usd").quality = DataQuality::Indicative;
    let result = valued(by_spread, settlement(&case));
    assert_eq!(result.status(), ResultStatus::Complete);
    for (measure, value) in result.results() {
        assert_eq!(value.quality, DataQuality::Indicative, "{measure:?}");
    }

    let mut by_spread = quoted_at(&pack, &case, level);
    let record = curve_mut(&mut by_spread, "eur_usd");
    record.source_time = fixture::time("2026-12-17T14:00:00Z");
    record.recorded_at = record.source_time;
    let result = valued(by_spread, settlement(&case));
    assert_eq!(result.status(), ResultStatus::Failed);
    let codes: std::collections::BTreeSet<_> = result
        .errors()
        .iter()
        .map(|error| format!("{:?}", error.code()))
        .collect();
    assert_eq!(codes.into_iter().collect::<Vec<_>>(), ["StaleInput"]);
}

/// The result names the basis swap's convention, both indices, the three calendars and its
/// four curves.
#[test]
fn the_result_names_what_the_spread_was_read_from() {
    let pack = reference();
    let case = usd_into_eur(&pack);
    let result = valued(content(&pack, &case), settlement(&case));
    let read: Vec<_> = result
        .provenance()
        .input_versions
        .iter()
        .map(|input| (input.kind.as_str(), input.id.as_str()))
        .collect();
    for named in [
        ("convention", "dated-swap"),
        ("convention", "basis-swap"),
        ("rate_index", "USD.SOFR"),
        ("rate_index", "EUR.ESTR"),
        ("calendar", "EUR-USD"),
        ("calendar", "EUR"),
        ("calendar", "USD"),
        ("curve", "usd_ois"),
        ("curve", "usd_ois.sofr"),
        ("curve", "eur_usd"),
        ("curve", "eur_ois"),
    ] {
        assert_eq!(
            read.iter().filter(|input| **input == named).count(),
            1,
            "{named:?} in {read:?}"
        );
    }
}

/// [`usd_into_eur`] settling on the valuation date, its €STR observed two days back, so that
/// its first funding coupon's first two rates are fixed: with `fixings` of €STR held, at `cutoff`.
fn looking_back(pack: &Value, cutoff: &str, fixings: &[(&str, bool)]) -> SnapshotContent {
    let mut case = usd_into_eur(pack);
    case["settlement"] = case["valuation_date"].clone();
    let mut content = content(pack, &case);
    let mut basis =
        ResolvedCrossCurrencyBasis::clone(content.cross_currency_basis.as_ref().unwrap());
    let MasterDefinition::RateIndex(estr) = &mut basis.funding_rate_index.definition else {
        panic!("the funding leg pays a rate index");
    };
    estr.conventions.lookback_business_days = Some(2);
    content.cross_currency_basis = Some(Arc::new(basis));
    let at = fixture::time(cutoff);
    (content.as_of, content.known_at) = (at, at);
    for record in &mut content.curve_recipes {
        (record.source_time, record.recorded_at) = (at, at);
    }
    content.fixings = fixings
        .iter()
        .map(|&(observed, entitled)| {
            let published = fixture::time(&format!("{}T08:00:00Z", date(observed).add_days(1)));
            let mut fixing =
                fixture::fixing(1, "2026-12-16T08:00:00Z", "2026-12-16T08:00:00Z", "0.0195");
            fixing.key.index_id = IndexId::new("EUR.ESTR").unwrap();
            fixing.key.source = SourceId::new("administrator").unwrap();
            fixing.key.observation_date = BusinessDate::parse(observed).unwrap();
            (fixing.published_at, fixing.recorded_at) = (published, published);
            fixing.entitled = entitled;
            SnapshotFixing {
                key: fixing.key.clone(),
                fixing: Some(fixing),
            }
        })
        .collect();
    let paid = text(&case, "clean_price_paid").parse().unwrap();
    quote(&mut content, QuoteField::MidPrice, paid);
    content
}

/// Each leg reads its own index's fixings: €STR's for Tuesday and Wednesday are due on
/// Thursday morning. One missing or not entitled fails only the measures read from the basis
/// swap. Before Wednesday's is due, Tuesday's stands in for it, and those two measures are
/// indicative.
#[test]
fn a_basis_leg_reads_and_carries_its_own_indexs_fixings() {
    let pack = reference();
    let case = usd_into_eur(&pack);
    let on = date(text(&case, "valuation_date"));
    let (tuesday, wednesday) = ("2026-12-15", "2026-12-16");
    let afternoon = "2026-12-17T15:00:00Z";
    let both = [(tuesday, true), (wednesday, true)];
    let result = valued(looking_back(&pack, afternoon, &both), on);
    assert_eq!(
        result.status(),
        ResultStatus::Complete,
        "{:?}",
        result.errors()
    );
    for measure in CROSS_CURRENCY_BASIS_MEASURES {
        assert_eq!(quality_of(&result, measure), DataQuality::Valid);
    }
    for (fixings, code) in [
        ([(tuesday, true)].as_slice(), ErrorCode::MissingMarketData),
        (
            &[(tuesday, true), (wednesday, false)],
            ErrorCode::EntitlementDenied,
        ),
    ] {
        let result = valued(looking_back(&pack, afternoon, fixings), on);
        let failed = CROSS_CURRENCY_BASIS_MEASURES.map(|measure| (measure, code));
        assert_eq!(failures(&result), failed);
    }
    let result = valued(
        looking_back(&pack, "2026-12-17T07:59:59Z", &[(tuesday, true)]),
        on,
    );
    assert_eq!(
        result.status(),
        ResultStatus::Complete,
        "{:?}",
        result.errors()
    );
    for (measure, value) in result.results() {
        let is_carried = CROSS_CURRENCY_BASIS_MEASURES.contains(&measure.as_str());
        let expected = if is_carried {
            DataQuality::Indicative
        } else {
            DataQuality::Valid
        };
        assert_eq!(value.quality, expected, "{measure:?}");
    }
}
