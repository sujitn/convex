//! A discount curve for one currency's cash under another currency's collateral: fitted
//! from an FX spot, FX forwards and cross-currency basis swaps, admitted only where its
//! collateral is foreign, and refused where its instruments need what no source supplies.
//! Nothing discounts a bond's cash on it, in a request or in a snapshot; a USD bond's
//! cross-currency basis swap into EUR reads it.
#[path = "support/configuration_setup.rs"]
mod configuration;
#[path = "support/rates_fixtures.rs"]
mod rates;
#[path = "support/curve_replay.rs"]
mod recipes;

use configuration::runtime;
use convex::library::LibraryInputs;
use convex::rate_calibration::{RateCalibrationTerms, RateCurveRecipe};
use convex::rates::cross_currency::LegNotional as LibraryLegNotional;
use convex_core::contracts::*;
use convex_core::ids::{CurrencyPair, Tenor};
use convex_core::{Currency, Date};
use convex_curves::contracts::CurveKey;
use convex_engine::curve_instances::*;
use convex_ports::curve_definition::*;
use convex_ports::market_data_keys::*;
use convex_ports::quote_event::QuoteUnit as PortsUnit;
use convex_ports::reference_master::*;
use convex_ports::reference_repository::ReferenceError;
use rates::*;
use runtime::fixture;
use serde_json::{json, Value};

/// The library inputs a group's capture holds.
fn captured_inputs(built: &CurveInstances) -> LibraryInputs {
    let capture = built
        .calibration
        .as_ref()
        .expect("a calibrated group is captured");
    serde_json::from_value(capture.inputs.clone()).unwrap()
}

/// The captured recipe of `curve_id`.
fn captured_recipe(built: &CurveInstances, curve_id: &str) -> RateCurveRecipe {
    captured_inputs(built)
        .calibration
        .expect("a capture holds its calibration")
        .rates
        .into_iter()
        .map(|input| input.recipe)
        .find(|recipe| recipe.curve.key.id == curve_id)
        .unwrap_or_else(|| panic!("no recipe of {curve_id}"))
}

/// The fit of `curve_id` in the capture's diagnostics.
fn fitted(built: &CurveInstances, curve_id: &str) -> Value {
    let capture = built.calibration.as_ref().unwrap();
    capture.expected["calibrations"]
        .as_array()
        .unwrap()
        .iter()
        .find(|fit| fit["curve"]["diagnostics"]["curve"]["id"] == curve_id)
        .unwrap_or_else(|| panic!("no fit of {curve_id}"))
        .clone()
}

/// The fitted zero rates of `curve_id`, one at each pillar.
fn zero_rates(built: &CurveInstances, curve_id: &str) -> Vec<f64> {
    fitted(built, curve_id)["curve"]["interpolation_grid"]["values"]
        .as_array()
        .unwrap()
        .iter()
        .map(|value| value.as_f64().unwrap())
        .collect()
}

fn date(text: &str) -> Date {
    Date::parse(text).unwrap()
}

/// Quote `points` on `pair` for `tenor` from spot, under FX convention `convention_id`.
fn fx_points(
    rates: &mut Rates,
    pair: CurrencyPair,
    tenor: Tenor,
    convention_id: &str,
    points: &str,
) -> MarketDataKey {
    rates.quote(
        ObservableKind::FxSwapPoints { pair },
        Some(ObservableSchedule::Spot { tenor }),
        Some(convention_id),
        PortsUnit::ForwardPoints,
        points,
    )
}

/// A EUR discount curve under USD collateral is fitted from a spot, two FX forwards and
/// two resetting €STR/SOFR basis swaps, each repriced within its tolerance, and replays.
/// Each instrument reads its curves by currency and collateral: EUR cash on the fitted
/// curve, USD cash on the USD OIS curve, and each index on its own projection.
#[test]
fn a_eur_curve_under_usd_collateral_is_fitted_from_fx_forwards_and_basis_swaps() {
    let mut rates = Rates::new();
    with_eurusd(&mut rates);
    for definition in eurusd_group() {
        definition.validate().unwrap();
        admit_curve_definition(&definition, |key| Ok(&rates.observables[key])).unwrap();
    }
    // Whatever builds, a snapshot rebuilds: `build_group` replays the capture.
    let built = build_group(&rates, eurusd_group()).unwrap();
    let recipe = captured_recipe(&built, "D.EURUSD");
    let key = |id: &str| CurveKey {
        id: id.into(),
        version: "1".into(),
    };
    assert_eq!(
        recipe
            .fx_spot
            .map(|spot| (spot.base, spot.quote, spot.rate)),
        Some((Currency::EUR, Currency::USD, 1.10))
    );
    assert_eq!(
        recipe.curve.dependencies,
        [key("D.OIS"), key("P.SOFR"), key("P.ESTR")]
    );
    let mut forwards = Vec::new();
    let mut swaps = Vec::new();
    for helper in &recipe.helpers {
        match &helper.terms {
            RateCalibrationTerms::FxForward(forward) => forwards.push(forward.clone()),
            RateCalibrationTerms::CrossCurrencyBasisSwap { terms, quoted_leg } => {
                swaps.push((terms.clone(), *quoted_leg))
            }
            other => panic!("{other:?}"),
        }
    }
    // Spot is two days open in both centres; 1Y falls on a Saturday, and its Monday is a
    // US holiday.
    let dated: Vec<_> = forwards
        .iter()
        .map(|forward| (forward.spot_date, forward.delivery_date))
        .collect();
    assert_eq!(
        dated,
        [
            (date("2026-10-09"), date("2027-04-09")),
            (date("2026-10-09"), date("2027-10-12")),
        ]
    );
    for forward in &forwards {
        assert_eq!(forward.points_scale, 10_000);
        assert_eq!(forward.base_discount_curve, key("D.EURUSD"));
        assert_eq!(forward.quote_discount_curve, key("D.OIS"));
    }
    assert_eq!(swaps.len(), 2);
    for (swap, quoted_leg) in &swaps {
        assert_eq!(*quoted_leg, convex::rates::basis::BasisQuotedLeg::Pay);
        assert_eq!(swap.effective_date, date("2026-10-09"));
        assert_eq!(swap.collateral.currency, Currency::USD);
        let legs = [&swap.pay, &swap.receive].map(|leg| {
            (
                leg.currency,
                leg.discount_curve.id.as_str(),
                leg.floating.projection_curve().id.as_str(),
                leg.notional,
            )
        });
        assert_eq!(
            legs,
            [
                (
                    Currency::EUR,
                    "D.EURUSD",
                    "P.ESTR",
                    LibraryLegNotional::Constant
                ),
                (
                    Currency::USD,
                    "D.OIS",
                    "P.SOFR",
                    LibraryLegNotional::ResetsToFxForward
                ),
            ]
        );
    }
    // Every helper reprices within its tolerance.
    let quotes = fitted(&built, "D.EURUSD")["curve"]["diagnostics"]["quotes"].clone();
    let repriced: Vec<_> = quotes
        .as_array()
        .unwrap()
        .iter()
        .map(|quote| {
            assert!(quote["residual"].as_f64().unwrap().abs() <= 1e-7, "{quote}");
            quote["helper_id"].as_str().unwrap().to_owned()
        })
        .collect();
    assert_eq!(repriced, ["6M", "1Y", "2Y", "5Y"]);
    // The capture names both FX calendars among its inputs.
    let calendars: Vec<_> = built
        .calibration
        .as_ref()
        .unwrap()
        .input_versions
        .iter()
        .filter(|input| input.kind.as_str() == "calendar")
        .map(|input| input.id.as_str())
        .collect();
    assert!(calendars.contains(&"TARGET") && calendars.contains(&"USNY"));
}

/// The swap's legs may be listed in either order: paying €STR or receiving it, the par
/// spread on the €STR leg is the same, and so is the curve.
#[test]
fn a_basis_swap_fits_the_same_curve_whichever_leg_it_pays() {
    let mut rates = Rates::new();
    with_eurusd(&mut rates);
    let paid = zero_rates(&build_group(&rates, eurusd_group()).unwrap(), "D.EURUSD");
    rates.change("EURUSD-XCCY", |convention| convention.legs.reverse());
    let received = build_group(&rates, eurusd_group()).unwrap();
    let swap = captured_recipe(&received, "D.EURUSD")
        .helpers
        .into_iter()
        .find_map(|helper| match helper.terms {
            RateCalibrationTerms::CrossCurrencyBasisSwap { quoted_leg, .. } => Some(quoted_leg),
            _ => None,
        });
    assert_eq!(swap, Some(convex::rates::basis::BasisQuotedLeg::Receive));
    for (one, other) in paid.iter().zip(zero_rates(&received, "D.EURUSD")) {
        assert!((one - other).abs() < 1e-10, "{one} {other}");
    }
}

/// Spot counts days open in both centres: on a Friday before Columbus Day, TARGET alone
/// would give Tuesday, but New York is shut on Monday, so spot is Wednesday. From a spot on
/// its month's last business day, a forward delivers on its month's last business day.
#[test]
fn fx_spot_counts_days_open_in_both_centres_and_a_month_end_spot_delivers_at_month_end() {
    let mut rates = Rates::new();
    with_eurusd(&mut rates);
    let key = fx_points(
        &mut rates,
        CurrencyPair::eurusd(),
        Tenor::Months(2),
        "EURUSD-FX",
        "25",
    );
    let mut group = eurusd_group();
    group[4]
        .nodes
        .insert(1, calibrated_node(key.as_str(), "2M"));
    let dates = |reference_date: &str| -> Vec<(Date, Date)> {
        let built = build_group_on(&rates, group.clone(), reference_date).unwrap();
        captured_recipe(&built, "D.EURUSD")
            .helpers
            .into_iter()
            .filter_map(|helper| match helper.terms {
                RateCalibrationTerms::FxForward(forward) => {
                    Some((forward.spot_date, forward.delivery_date))
                }
                _ => None,
            })
            .collect()
    };
    assert_eq!(dates("2026-10-09")[0].0, date("2026-10-14"));
    // Friday 30 October is October's last business day; 30 December is not December's.
    assert_eq!(
        dates("2026-10-28"),
        [
            (date("2026-10-30"), date("2026-12-31")),
            (date("2026-10-30"), date("2027-04-30")),
            (date("2026-10-30"), date("2027-10-29")),
        ]
    );
}

/// A JPY curve under USD collateral is fitted from USDJPY forwards alone, quoted per 100,
/// with its currency on the pair's quote side. It reads the USD OIS curve only, and takes
/// no delivery date from an FX calendar that does not cover it.
#[test]
fn a_curve_on_the_quote_side_is_fitted_from_fx_forwards_alone() {
    let mut rates = Rates::new();
    rates.references.insert(
        (
            MasterKey::Calendar(ReferenceDataId::new("JPTO").unwrap()),
            Version::FIRST,
        ),
        calendar("JPTO", BondCalendar::WeekendsOnly),
    );
    rates.references.insert(
        (
            MasterKey::Convention(ReferenceDataId::new("USDJPY-FX").unwrap()),
            Version::FIRST,
        ),
        MasterDefinition::Convention(Box::new(ConventionDefinition {
            convention_id: ReferenceDataId::new("USDJPY-FX").unwrap(),
            settings: ConventionSettings::Fx(FxConvention {
                pair: CurrencyPair::usdjpy(),
                spot_lag_business_days: 2,
                base_calendar_id: ReferenceDataId::new("USNY").unwrap(),
                quote_calendar_id: ReferenceDataId::new("JPTO").unwrap(),
                points_scale: 100,
            }),
            effective: effective(),
            provenance: provenance(),
        })),
    );
    let spot = rates.quote(
        ObservableKind::FxSpot {
            pair: CurrencyPair::usdjpy(),
        },
        None,
        Some("USDJPY-FX"),
        PortsUnit::ExchangeRate,
        "150",
    );
    let mut nodes = vec![spot_node(spot.as_str())];
    for (tenor, label, points) in [
        (Tenor::Months(6), "6M", "-225"),
        (Tenor::Years(1), "1Y", "-450"),
    ] {
        let key = fx_points(
            &mut rates,
            CurrencyPair::usdjpy(),
            tenor,
            "USDJPY-FX",
            points,
        );
        nodes.push(calibrated_node(key.as_str(), label));
    }
    let group_of = |nodes| {
        let mut jpy = rate_curve(
            "D.JPYUSD",
            json!({"kind": "Discount", "collateral_currency": "USD"}),
            CurveForm::Calibrated,
            Some(rate_fit()),
            nodes,
            &["D.OIS"],
        );
        jpy.currency = Currency::JPY;
        let mut group = usd_group();
        group.truncate(2);
        group.push(jpy);
        group
    };
    let group = group_of(nodes.clone());
    let built = build_group(&rates, group.clone()).unwrap();
    let recipe = captured_recipe(&built, "D.JPYUSD");
    let RateCalibrationTerms::FxForward(forward) = &recipe.helpers[0].terms else {
        panic!("{:?}", recipe.helpers[0].terms)
    };
    assert_eq!(forward.base_discount_curve.id, "D.OIS");
    assert_eq!(forward.quote_discount_curve.id, "D.JPYUSD");
    // JPY rates below USD rates: forward points are negative, and JPY zeros sit below.
    assert!(zero_rates(&built, "D.JPYUSD")
        .iter()
        .all(|rate| *rate < 0.03));
    // Only the FX convention reads JPTO, and the capture holds its holiday table.
    assert!(captured_inputs(&built)
        .calendars
        .iter()
        .any(|table| table.pin.id.as_str() == "JPTO"));

    // A 7Y forward delivers last: JPTO covers it, but not 400 days on.
    let seven_years = fx_points(
        &mut rates,
        CurrencyPair::usdjpy(),
        Tenor::Years(7),
        "USDJPY-FX",
        "-2840",
    );
    let mut long = nodes;
    long.push(calibrated_node(seven_years.as_str(), "7Y"));
    let long = group_of(long);
    build_group(&rates, long.clone()).unwrap();
    rates.calendar_mut("JPTO").coverage_until = BusinessDate::parse("2033-12-31").unwrap();
    assert!(matches!(
        build_group(&rates, long),
        Err(CurveInstanceError::Invalid(
            "a capture's calendars cover its dates and 400 days either side"
        ))
    ));
    // The 1Y forward delivers past JPTO's coverage.
    rates.calendar_mut("JPTO").coverage_until = BusinessDate::parse("2027-06-30").unwrap();
    assert!(matches!(
        build_group(&rates, group),
        Err(CurveInstanceError::Invalid(
            "an instrument date falls outside its calendar"
        ))
    ));
}

/// FX and cross-currency nodes fit only a discount curve under another currency's
/// collateral, and no other node fits it. Each pairs the curve's currency with its
/// collateral's, and forwards run from the curve's one spot, under its convention.
#[test]
fn fx_and_cross_currency_nodes_fit_only_a_curve_under_foreign_collateral() {
    let mut rates = Rates::new();
    with_eurusd(&mut rates);
    let refused = |definition: &CurveDefinition, rates: &Rates, reason: &'static str| {
        assert_eq!(
            admit_curve_definition(definition, |key| Ok(&rates.observables[key])).err(),
            Some(ReferenceError::InvalidInput(reason))
        );
    };
    let mut usd = usd_group().remove(0);
    usd.nodes
        .push(calibrated_node("fx_points:EURUSD:1Y", "FX1Y"));
    refused(
        &usd,
        &rates,
        "FX and cross-currency nodes fit only a discount curve under another currency's collateral",
    );
    let with_nodes = |nodes: Vec<NodeDefinition>| CurveDefinition {
        nodes,
        ..eur_under_usd()
    };
    let mut nodes = eur_under_usd().nodes;
    nodes.push(calibrated_node("ois:EUR.ESTR:5Y", "OIS5Y"));
    refused(
        &with_nodes(nodes),
        &rates,
        "a curve under another currency's collateral is fitted only from FX and cross-currency nodes",
    );
    let gbpusd = fx_points(
        &mut rates,
        CurrencyPair::gbpusd(),
        Tenor::Years(1),
        "EURUSD-FX",
        "90",
    );
    let mut nodes = eur_under_usd().nodes;
    nodes.push(calibrated_node(gbpusd.as_str(), "GBP1Y"));
    refused(
        &with_nodes(nodes),
        &rates,
        "an FX or cross-currency node pairs its curve's currency with its collateral's",
    );
    let spot_rule = "a curve with FX forwards has one FX spot, and a curve without them none";
    let mut nodes = eur_under_usd().nodes;
    nodes.remove(0);
    refused(&with_nodes(nodes), &rates, spot_rule);
    let mut nodes = eur_under_usd().nodes;
    nodes.drain(1..3);
    refused(&with_nodes(nodes), &rates, spot_rule);
    let mut other = rates.clone();
    other.copy_convention("EURUSD-FX", "EURUSD-FX-NY");
    let ny = fx_points(
        &mut other,
        CurrencyPair::eurusd(),
        Tenor::Months(9),
        "EURUSD-FX-NY",
        "105",
    );
    let mut nodes = eur_under_usd().nodes;
    nodes.push(calibrated_node(ny.as_str(), "9M"));
    refused(
        &with_nodes(nodes),
        &other,
        "an FX forward's convention is its spot's",
    );
    // A tenor of days counts business days on both calendars, at most 366 of them.
    let in_days = |rates: &mut Rates, days| {
        let key = fx_points(
            rates,
            CurrencyPair::eurusd(),
            Tenor::Days(days),
            "EURUSD-FX",
            "120",
        );
        let mut nodes = eur_under_usd().nodes;
        nodes.push(calibrated_node(key.as_str(), "D"));
        with_nodes(nodes)
    };
    let longest = in_days(&mut rates, 366);
    admit_curve_definition(&longest, |key| Ok(&rates.observables[key])).unwrap();
    let too_long = in_days(&mut rates, 367);
    refused(
        &too_long,
        &rates,
        "an FX forward's tenor of days is at most 366 business days",
    );
    // A curve of basis swaps alone needs no spot.
    let mut nodes = eur_under_usd().nodes;
    nodes.drain(0..3);
    admit_curve_definition(&with_nodes(nodes), |key| Ok(&rates.observables[key])).unwrap();
}

/// What a foreign-collateral curve's instruments need but no source supplies is refused
/// when built: a resetting leg outside the collateral currency, a forward-starting basis
/// swap, FX points not from spot, and a forward without its spot. So is a curve that does
/// not depend on exactly the curves its instruments read.
#[test]
fn a_foreign_collateral_curve_refuses_what_no_source_fixes() {
    let unsupported = |result: Result<CurveInstances, CurveInstanceError>, kind: &str| match result
    {
        Err(CurveInstanceError::Unsupported { kind: refused, .. }) => {
            assert_eq!(refused, kind)
        }
        other => panic!("{kind}: {other:?}"),
    };
    let invalid = |result: Result<CurveInstances, CurveInstanceError>, reason: &str| match result {
        Err(CurveInstanceError::Invalid(refused)) => assert_eq!(refused, reason),
        other => panic!("{reason}: {other:?}"),
    };
    let mut base = Rates::new();
    with_eurusd(&mut base);

    let mut rates = base.clone();
    rates.change("EURUSD-XCCY", |convention| {
        convention.legs[0].notional = LegNotional::ResetsToFxForward;
        convention.legs[1].notional = LegNotional::Constant;
    });
    unsupported(
        build_group(&rates, eurusd_group()),
        "resetting leg outside the collateral currency",
    );

    let mut rates = base.clone();
    let forward_start = rates.quote(
        ObservableKind::CrossCurrencyBasis {
            pair: CurrencyPair::eurusd(),
            rate_index_id: ReferenceDataId::new("EUR.ESTR").unwrap(),
        },
        Some(ObservableSchedule::ForwardStart {
            start: Tenor::Years(1),
            tenor: Tenor::Years(2),
        }),
        Some("EURUSD-XCCY"),
        PortsUnit::SpreadBasisPoints,
        "-11",
    );
    let mut group = eurusd_group();
    group[4]
        .nodes
        .push(calibrated_node(forward_start.as_str(), "1Yx3Y"));
    unsupported(
        build_group(&rates, group),
        "forward-starting cross-currency basis swap",
    );

    let mut rates = base.clone();
    let before_spot = rates.quote(
        ObservableKind::FxSwapPoints {
            pair: CurrencyPair::eurusd(),
        },
        Some(ObservableSchedule::Explicit {
            start: BusinessDate::parse("2026-10-08").unwrap(),
            end: BusinessDate::parse("2026-10-09").unwrap(),
        }),
        Some("EURUSD-FX"),
        PortsUnit::ForwardPoints,
        "0.4",
    );
    let mut group = eurusd_group();
    group[4]
        .nodes
        .push(calibrated_node(before_spot.as_str(), "TN"));
    unsupported(
        build_group(&rates, group),
        "FX points from before or after spot",
    );

    let mut rates = base.clone();
    rates
        .values
        .remove(&MarketDataKey::new("fx_spot:EURUSD").unwrap());
    let mut group = eurusd_group();
    group[4].nodes[0].required = false;
    invalid(
        build_group(&rates, group),
        "a curve's FX forwards run from its one FX spot",
    );

    let depending_on = |ids: &[&str]| {
        let mut group = eurusd_group();
        group[4].depends_on = ids.iter().map(|id| CurveId::new(*id).unwrap()).collect();
        build_group(&base, group)
    };
    invalid(
        depending_on(&["P.SOFR", "P.ESTR"]),
        "a curve under another currency's collateral depends on one discount curve of that currency, collateralised in it",
    );
    invalid(
        depending_on(&["D.OIS", "P.SOFR"]),
        "a cross-currency leg's index is projected in its currency by a curve its curve depends on",
    );
    // The library takes a recipe only whose dependencies are exactly what it reads.
    match depending_on(&["D.OIS", "P.SOFR", "P.ESTR", "D.ESTR"]) {
        Err(error @ CurveInstanceError::Calibration(_)) => assert!(
            error
                .to_string()
                .contains("dependencies: must exactly match all external helper"),
            "{error}"
        ),
        other => panic!("{other:?}"),
    }
}

/// Nothing discounts a bond's cash on a curve under another currency's collateral. A EUR
/// bond valued in a snapshot whose capture holds both EUR curves is refused on the EUR curve
/// under USD collateral, and is valued on the €STR curve, collateralised in EUR.
#[tokio::test]
async fn a_eur_bond_is_not_discounted_on_a_curve_under_usd_collateral() {
    use convex_engine::context::{ValuationContext, ValuationContextSpec};
    use convex_engine::snapshot::SnapshotValuator;
    use convex_engine::RuntimeInput;
    use convex_ports::snapshot::{MarketSnapshot, SnapshotRepository};
    let mut rates = Rates::new();
    with_eurusd(&mut rates);
    let capture = build_group_on(&rates, eurusd_group(), "2026-10-02")
        .unwrap()
        .calibration
        .unwrap();
    let setup = runtime::setup().await;
    let engine = runtime::make_engine(
        &setup,
        runtime::archive(&setup),
        setup.plan.clone(),
        setup.store.clone(),
        RuntimeInput::Captured,
    );
    engine.start().await.unwrap();
    let published = engine.runtime_results();
    engine.shutdown().await.unwrap();
    let provenance = published[0].result.provenance();
    let stored = setup
        .snapshots
        .get(&provenance.snapshot_id)
        .await
        .unwrap()
        .unwrap();
    let base = setup
        .plan
        .context(&stored, &InstrumentId::new("BOND-001").unwrap())
        .unwrap();
    let valued_on = |discount_curve: &str| {
        let mut content = stored.content().clone();
        content.references.make_mut()[0]
            .record
            .bond
            .as_mut()
            .unwrap()
            .currency = Currency::EUR;
        content.configuration.applies_to.currency = Some(Currency::EUR);
        content.configuration.analytics_curves.discount_curve =
            convex_core::ids::CurveId::new(discount_curve);
        content.curves.clear();
        content.curve_recipes.clear();
        content.required_curves = capture
            .curves
            .iter()
            .map(|pin| pin.curve_id.clone())
            .collect();
        content.calibration = Some(capture.clone());
        let snapshot = MarketSnapshot::new(content).unwrap();
        let context = ValuationContext::new(ValuationContextSpec {
            snapshot_id: snapshot.id().clone(),
            reporting_currency: Currency::EUR,
            ..base.spec().clone()
        })
        .unwrap();
        SnapshotValuator::new(context.spec().build_id.clone(), 1)
            .unwrap()
            .value(
                &snapshot,
                &context,
                RequestId::new("cross-currency").unwrap(),
                provenance.calculated_at,
            )
            .map(|valued| valued.envelope().clone())
    };
    let on_estr = valued_on("D.ESTR").unwrap();
    assert_eq!(
        on_estr.status(),
        ResultStatus::Complete,
        "{:?}",
        on_estr.errors()
    );
    match valued_on("D.EURUSD") {
        Err(convex_ports::TraitError::InvalidInput(reason)) => {
            assert_eq!(reason, "snapshot pricing curve role/currency mismatch")
        }
        other => panic!("{:?}", other.map(|valued| valued.status())),
    }
}

/// Name the SOFR OIS and the EURUSD basis swap of [`with_eurusd`] in `configuration`, on the
/// curves of [`eurusd_group`]: a USD bond's, funded into EUR under USD collateral.
fn fund_into_eur(configuration: &mut convex_ports::storage::BondPricingConfig) {
    let collateral = json!({"id": "CSA", "version": 1});
    configuration.analytics_curves.discount_curve = "D.OIS".into();
    configuration.analytics_curves.swap_curve = Some("P.SOFR".into());
    configuration.dated_swap = serde_json::from_value(json!({
        "convention_id": "USD-SOFR-OIS", "collateral_agreement": collateral,
    }))
    .unwrap();
    configuration.cross_currency_basis = serde_json::from_value(json!({
        "convention_id": "EURUSD-XCCY", "collateral_agreement": collateral,
        "bond_discount_curve": "D.OIS", "funding_discount_curve": "D.EURUSD",
        "funding_projection_curve": "P.ESTR",
    }))
    .unwrap();
}

/// A USD bond funded into EUR reads its basis swap's four curves from the capture: settling
/// at the curves' spot and maturing where a basis swap is quoted, its funding leg's basis is
/// that quote. Its spread is its yield-yield spread and the quote, and the result names the
/// capture and the curves in it.
#[tokio::test]
async fn a_usd_bonds_funding_leg_basis_is_the_quote_its_curve_is_fitted_to() {
    use convex_engine::context::{ValuationContext, ValuationContextSpec};
    use convex_engine::snapshot::{
        SnapshotValuator, CROSS_CURRENCY_BASIS_MEASURES, YIELD_YIELD_MEASURES,
    };
    use convex_ports::level_pricing::{ResolvedCrossCurrencyBasis, ResolvedDatedSwap};
    use convex_ports::snapshot::MarketSnapshot;
    let mut rates = Rates::new();
    with_eurusd(&mut rates);
    let capture = build_group_on(&rates, eurusd_group(), "2026-10-02")
        .unwrap()
        .calibration
        .unwrap();
    let held = |key: MasterKey| MasterRecord {
        schema_version: SchemaVersion::V2,
        version: Version::FIRST,
        recorded_at: fixture::time("2025-01-01T00:00:00Z"),
        definition: rates.references[&(key, Version::FIRST)].clone(),
    };
    let id = |id: &str| ReferenceDataId::new(id).unwrap();
    let sofr = held(MasterKey::RateIndex(id("USD.SOFR")));
    let usny = held(MasterKey::Calendar(id("USNY")));
    let dated_swap = ResolvedDatedSwap {
        convention: held(MasterKey::Convention(id("USD-SOFR-OIS"))),
        rate_index: sofr.clone(),
        calendars: vec![usny.clone()],
    };
    let basis = ResolvedCrossCurrencyBasis {
        convention: held(MasterKey::Convention(id("EURUSD-XCCY"))),
        bond_rate_index: sofr,
        funding_rate_index: held(MasterKey::RateIndex(id("EUR.ESTR"))),
        calendars: vec![held(MasterKey::Calendar(id("TARGET"))), usny],
    };
    let valued_to = |maturity: &str| {
        let mut content = fixture::content();
        let bond = content.references.make_mut()[0]
            .record
            .bond
            .as_mut()
            .unwrap();
        bond.issue_date = date("2021-10-06");
        bond.maturity_date = Some(date(maturity));
        bond.contractual_terms.as_mut().unwrap().dated_date =
            BusinessDate::parse("2021-10-06").unwrap();
        fund_into_eur(&mut content.configuration);
        content.dated_swap = Some(std::sync::Arc::new(dated_swap.clone()));
        content.cross_currency_basis = Some(std::sync::Arc::new(basis.clone()));
        content.curves.clear();
        content.required_curves = capture
            .curves
            .iter()
            .map(|pin| pin.curve_id.clone())
            .collect();
        content.calibration = Some(capture.clone());
        let snapshot = MarketSnapshot::new(content).unwrap();
        let content = snapshot.content();
        let build_id = ModelId::new("cross-currency-basis").unwrap();
        let context = ValuationContext::new(ValuationContextSpec {
            snapshot_id: snapshot.id().clone(),
            generation: content.generation,
            subject: serde_json::from_value(json!({
                "kind": "instrument_version", "instrument_id": "BOND-001", "version": 1,
            }))
            .unwrap(),
            valuation_time: content.as_of,
            known_at: content.known_at,
            // Two days open in New York and on TARGET after Friday 2 October.
            settlement_date: BusinessDate::parse("2026-10-06").unwrap(),
            configuration: convex_ports::configuration::ConfigurationPin {
                id: SourceId::new(&content.configuration.config_id).unwrap(),
                version: Version::new(content.configuration.version).unwrap(),
            },
            model_id: ModelId::new(convex_engine::snapshot::BOND_SNAPSHOT_MODEL).unwrap(),
            build_id: build_id.clone(),
            reporting_currency: Currency::USD,
            fixing_known_at: content.known_at,
            scenario: convex_engine::context::ValuationScenario::Base,
            numerical_settings: convex_ports::configuration::NumericalSettings {
                policy_id: ModelId::new(convex_engine::snapshot::BOND_NUMERICAL_POLICY).unwrap(),
                bump_bps: FiniteF64::new(10.0).unwrap(),
            },
            measures: CROSS_CURRENCY_BASIS_MEASURES
                .iter()
                .chain(&YIELD_YIELD_MEASURES)
                .map(|measure| MeasureId::new(*measure).unwrap())
                .collect(),
        })
        .unwrap();
        SnapshotValuator::new(build_id, 1)
            .unwrap()
            .value(
                &snapshot,
                &context,
                RequestId::new("calibrated-basis").unwrap(),
                content.known_at,
            )
            .unwrap()
            .envelope()
            .clone()
    };
    for (maturity, quoted) in [("2028-10-06", -10.0), ("2031-10-06", -12.0)] {
        let result = valued_to(maturity);
        assert_eq!(
            result.status(),
            ResultStatus::Complete,
            "{:?}",
            result.errors()
        );
        let read = |measure: &str| configuration::measure(&result, measure);
        // The fit reprices each quote to a tenth of its node's tolerance or better.
        let basis = read("xccy_funding_leg_basis_mid");
        assert!((basis - quoted).abs() < 1e-3, "{maturity}: {basis}");
        let sum = read("asw_yield_yield_mid") + basis;
        assert!((read("xccy_asw_yield_yield_mid") - sum).abs() < 2e-4);
        let inputs = &result.provenance().input_versions;
        let is_named = |kind: &str| inputs.iter().any(|input| input.kind.as_str() == kind);
        assert!(is_named("calibration"), "{inputs:?}");
        for curve_id in ["D.OIS", "P.SOFR", "D.EURUSD", "P.ESTR"] {
            assert!(
                inputs
                    .iter()
                    .any(|input| input.kind.as_str() == "curve" && input.id.as_str() == curve_id),
                "{curve_id} in {inputs:?}"
            );
        }
    }
}

/// A runtime's snapshot over a calibrated group holds the fixing each swap carries, and only
/// what is read from the swap that carries one is indicative: €STR is read by the basis swap
/// alone, SOFR by both.
#[tokio::test]
async fn a_fixing_awaited_before_a_calibrated_projection_starts_is_carried() {
    use convex_engine::snapshot::{CROSS_CURRENCY_BASIS_MEASURES, YIELD_YIELD_MEASURES};
    for (index_id, yield_yield) in [
        ("EUR.ESTR", DataQuality::Valid),
        ("USD.SOFR", DataQuality::Indicative),
    ] {
        let result = valued_awaiting_a_fixing_of(index_id).await;
        let errors = result.errors();
        assert_eq!(
            result.status(),
            ResultStatus::Complete,
            "{index_id}: {errors:?}"
        );
        for (measures, expected) in [
            (CROSS_CURRENCY_BASIS_MEASURES, DataQuality::Indicative),
            (YIELD_YIELD_MEASURES, yield_yield),
        ] {
            for measure in measures {
                let read = &result.results()[&MeasureId::new(measure).unwrap()];
                assert_eq!(read.quality, expected, "{index_id}: {measure}");
            }
        }
    }
}

/// A USD bond funded into EUR, valued on [`eurusd_group`] at 15:00 on Friday 2 October 2026.
/// `index_id` is observed a day back and published at 16:00 the next day, so the rate for
/// Thursday, before the group's projection curves start, awaits its fixing: Wednesday's, due
/// on Thursday, stands in for it. A projection curve is derived from the discount curve the
/// group fits, and starts where that one does.
async fn valued_awaiting_a_fixing_of(index_id: &str) -> ResultEnvelope {
    use convex_engine::snapshot::{CROSS_CURRENCY_BASIS_MEASURES, YIELD_YIELD_MEASURES};
    use convex_ports::fixing::FixingRepository;
    use convex_ports::reference_repository::ReferenceCommand;
    let mut rates = Rates::new();
    with_eurusd(&mut rates);
    let capture = build_group_on(&rates, eurusd_group(), "2026-10-02")
        .unwrap()
        .calibration
        .unwrap();
    let key = MasterKey::RateIndex(ReferenceDataId::new(index_id).unwrap());
    let Some(MasterDefinition::RateIndex(index)) = rates.references.get_mut(&(key, Version::FIRST))
    else {
        panic!("the fixtures hold {index_id}");
    };
    index.conventions.lookback_business_days = Some(1);
    index.publication_utc_seconds = 16 * 3_600;

    let mut setup = runtime::setup().await;
    let command = ReferenceCommand {
        idempotency_key: RequestId::new("calibrated-basis-records").unwrap(),
        changes: vec![],
        master_changes: rates
            .references
            .values()
            .map(|definition| MasterChange {
                expected_version: None,
                definition: definition.clone(),
            })
            .collect(),
    };
    let committed_at = fixture::time("2025-06-01T00:00:00Z");
    setup
        .storage
        .bonds
        .commit(&command, committed_at)
        .await
        .unwrap();
    let mut wednesday =
        fixture::fixing(1, "2026-10-01T16:00:00Z", "2026-10-01T16:00:00Z", "0.0193");
    wednesday.key.index_id = IndexId::new(index_id).unwrap();
    wednesday.key.observation_date = BusinessDate::parse("2026-09-30").unwrap();
    wednesday.key.source = SourceId::new("official-fixings").unwrap();
    setup.fixings.publish(&[wednesday]).await.unwrap();

    let mut config = fixture::config();
    config.version = 2;
    fund_into_eur(&mut config);
    setup.storage.configs.save(&config).await.unwrap();
    let plan = &mut setup.plan;
    plan.settlement_date = BusinessDate::parse("2026-10-02").unwrap();
    plan.assembly.configuration.version = fixture::version(2);
    plan.assembly.curves.clear();
    plan.assembly.required_curves = capture
        .curves
        .iter()
        .map(|pin| pin.curve_id.clone())
        .collect();
    plan.assembly.calibration = Some(capture);
    plan.measures = CROSS_CURRENCY_BASIS_MEASURES
        .iter()
        .chain(&YIELD_YIELD_MEASURES)
        .map(|measure| MeasureId::new(*measure).unwrap())
        .collect();
    let engine = runtime::make_engine(
        &setup,
        runtime::archive(&setup),
        setup.plan.clone(),
        setup.store.clone(),
        convex_engine::RuntimeInput::Captured,
    );
    engine.start().await.unwrap();
    let result = engine.runtime_results()[0].result.clone();
    engine.shutdown().await.unwrap();
    result
}

/// A request context's read of a EUR bond's curves, under a configuration naming
/// `discount_curve`, with two stored EUR curves alike but for their collateral: `D.EURUSD`
/// under USD collateral and `D.ESTR` under EUR collateral.
async fn eur_bond_curves_on(
    discount_curve: &str,
) -> Result<(), convex_engine::curve_resolution::CurveResolutionError> {
    let setup = runtime::setup().await;
    let eur_curve = |curve_id: &str, collateral_currency: &str| {
        let mut recipe = recipes::recipe();
        recipe["key"]["id"] = curve_id.into();
        recipe["currency"] = "EUR".into();
        recipe["role"]["collateral_currency"] = collateral_currency.into();
        recipes::record(recipe)
    };
    for record in [eur_curve("D.EURUSD", "USD"), eur_curve("D.ESTR", "EUR")] {
        setup.storage.curves.save_recipe(&record).await.unwrap();
    }
    let engine = runtime::make_engine(
        &setup,
        runtime::archive(&setup),
        setup.plan.clone(),
        setup.store.clone(),
        convex_engine::RuntimeInput::Captured,
    );
    engine.start().await.unwrap();
    let known_at = engine.runtime_results()[0].result.provenance().known_at;
    let mut config = fixture::config();
    config.version = 2;
    config.applies_to.currency = Some(Currency::EUR);
    config.analytics_curves.discount_curve = convex_core::ids::CurveId::new(discount_curve);
    setup.storage.configs.save(&config).await.unwrap();
    configuration::activate_pricing(&setup, &config).await;
    let mut bond = fixture::bond();
    bond.currency = Currency::EUR;
    let mut context = engine.request_context(None, known_at).await.unwrap();
    let read = context.curves_for(&bond).await.map(|_| ());
    engine.shutdown().await.unwrap();
    read
}

/// A request prices a EUR bond only on a discount curve collateralised in EUR: the
/// configuration naming the curve under USD collateral is refused for that curve's role, and
/// the one naming the curve under EUR collateral is read.
#[tokio::test]
async fn a_request_refuses_a_discount_curve_under_another_currencys_collateral() {
    use convex_engine::curve_resolution::CurveResolutionError;
    match eur_bond_curves_on("D.EURUSD").await {
        Err(CurveResolutionError::Role(curve_id)) => assert_eq!(curve_id.as_str(), "D.EURUSD"),
        other => panic!("{other:?}"),
    }
    eur_bond_curves_on("D.ESTR").await.unwrap();
}
