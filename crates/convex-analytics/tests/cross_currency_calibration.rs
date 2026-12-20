//! Discount curves of one currency's cash under another's collateral, fitted from FX forwards
//! and cross-currency basis swaps, recover the curves their quotes were priced on.
#[path = "../../convex-rates/tests/support/cross_currency.rs"]
mod cross_currency_support;
#[path = "../../convex/examples/support/quote_fixture.rs"]
mod quote_support;
#[path = "../../convex-rates/tests/support/mod.rs"]
mod support;
use convex_analytics::quote_risk::{
    evaluate_quote_graph, prepare_quote_risk_graph, QuoteGraphScenario, QuoteRiskGraphInput,
    QuoteRiskKey, RateRiskCurveInput, RiskCoordinate, RiskResponse,
};
use convex_analytics::rate_calibration::*;
use convex_core::contracts::{QuoteType, RiskFactorKey, Version};
use convex_core::fixings::FixingSeries;
use convex_core::Date;
use convex_curves::contracts::{
    CalibrationMode, CurveKey, CurvePoint, CurveQuery, CurveRecipe, CurveSet, CurveSource,
    FitNumericalControls, GlobalFitSettings, MarketQuote, QuoteUnit,
};
use convex_rates::basis::BasisQuotedLeg;
use convex_rates::cross_currency::{
    price_cross_currency_basis_swap, price_fx_forward, CrossCurrencyBasisSwapTerms,
    CrossCurrencyParQuotes, FxForwardTerms,
};
use convex_rates::pricing::{price_swap, SwapParQuotes, SwapValuationInputs};
use convex_rates::SwapTerms;
use cross_currency_support::*;
use serde_json::{json, Map, Value};
use support::{context, d as date, publication};

const VALUATION: &str = "2026-12-17";
const SPOT: &str = "2026-12-21";
const RATE_TOLERANCE: f64 = 1e-10;
const POINTS_TOLERANCE: f64 = 1e-8;

fn key(id: &str) -> CurveKey {
    CurveKey {
        id: id.into(),
        version: "v1".into(),
    }
}

/// A helper before it is quoted.
#[derive(Clone)]
enum Product {
    Ois(Box<SwapTerms>),
    CrossCurrency(Box<CrossCurrencyBasisSwapTerms>),
    Forward(Box<FxForwardTerms>),
}

/// A swap of the pack's shape: the foreign leg on its overnight index, quoted; USD on SOFR.
fn swap_case(pair: &str, years: i64, usd_notional: &str) -> Value {
    let (foreign, index, projection, discount) = match pair {
        "EURUSD" => ("EUR", "EUR.ESTR", "eur_ois", "eur_usd"),
        _ => ("JPY", "JPY.TONA", "jpy_ois", "jpy_usd"),
    };
    let mut legs = Map::new();
    legs.insert(
        "USD".into(),
        json!({ "index": "USD.SOFR", "projection_curve": "usd_ois", "discount_curve": "usd_ois" }),
    );
    legs.insert(
        foreign.into(),
        json!({ "index": index, "projection_curve": projection, "discount_curve": discount }),
    );
    json!({
        "id": format!("{}.{years}y.{usd_notional}", pair.to_lowercase()),
        "pair": pair, "spot_date": SPOT, "tenor_years": years, "frequency_months": 3,
        "payment_lag": 2, "quoted_leg": foreign, "usd_notional": usd_notional, "legs": legs,
    })
}

struct Market {
    pack: Value,
    calendars: Calendars,
}

impl Market {
    fn new() -> Self {
        let pack = reference();
        let calendars = Calendars::new(&pack);
        Self { pack, calendars }
    }

    fn ois(&self, years: i64) -> (String, Product) {
        let id = format!("usd.ois.{years}y");
        let terms = ois_terms(&self.pack, &self.calendars, &id, date(SPOT), years, "0");
        (id, Product::Ois(Box::new(terms)))
    }

    fn swap(&self, pair: &str, years: i64, usd_notional: &str) -> (String, Product) {
        let case = swap_case(pair, years, usd_notional);
        let terms = swap_terms(&self.pack, &self.calendars, &case);
        (
            text(&case, "id").into(),
            Product::CrossCurrency(Box::new(terms)),
        )
    }

    fn forward(&self, id: &str) -> (String, Product) {
        (
            id.into(),
            Product::Forward(Box::new(
                forward_terms(row(&self.pack, "fx_forwards", id)).0,
            )),
        )
    }

    fn spot(&self, pair: &str) -> convex_rates::cross_currency::FxSpot {
        let id = format!("{}.1y", pair.to_lowercase());
        forward_terms(row(&self.pack, "fx_forwards", &id)).1
    }
}

fn rate_quote(value: f64) -> MarketQuote {
    MarketQuote {
        value,
        unit: QuoteUnit::DecimalRate,
    }
}

/// The f64's shortest decimal, which converts back to it exactly.
fn exact(value: f64) -> rust_decimal::Decimal {
    value.to_string().parse().unwrap()
}

impl Market {
    /// The product's quote on these curves, its last date, and its terms carrying the quote.
    fn quote(
        &self,
        product: &Product,
        curves: &CurveSet,
    ) -> (MarketQuote, Date, RateCalibrationTerms) {
        let fixings = FixingSeries::new(Vec::new()).unwrap();
        let inputs = SwapValuationInputs {
            curves,
            fixings: &fixings,
        };
        let at = context(date(VALUATION));
        match product {
            Product::Ois(t) => {
                let contract = t.clone().build(&self.calendars.swap(t)).unwrap();
                let v = price_swap(&contract, &inputs, at, publication).unwrap();
                let SwapParQuotes::Available { fixed_rate, .. } = v.par else {
                    panic!("no par rate");
                };
                let rate = fixed_rate.value().get();
                let last = v
                    .fixed
                    .iter()
                    .chain(&v.floating)
                    .map(|c| c.payment_date)
                    .max();
                let mut quoted = t.clone();
                for r in &mut quoted.fixed.rates {
                    r.value = exact(rate);
                }
                (
                    rate_quote(rate),
                    last.unwrap(),
                    RateCalibrationTerms::Swap(quoted),
                )
            }
            Product::CrossCurrency(t) => {
                let contract = t.clone().build(&self.calendars.cross_currency(t)).unwrap();
                let v =
                    price_cross_currency_basis_swap(&contract, &inputs, at, publication).unwrap();
                let CrossCurrencyParQuotes::Available { pay_spread, .. } = v.par else {
                    panic!("no par basis");
                };
                let spread = pay_spread.value().get();
                let last = [&v.pay, &v.receive]
                    .iter()
                    .flat_map(|l| l.coupons.discounted.iter().map(|c| c.payment_date))
                    .max();
                let mut quoted = serde_json::to_value(t).unwrap();
                quoted["pay"]["floating"]["profiles"]["spreads"][0]["value"] =
                    json!(exact(spread).to_string());
                (
                    rate_quote(spread),
                    last.unwrap(),
                    RateCalibrationTerms::CrossCurrencyBasisSwap {
                        terms: Box::new(serde_json::from_value(quoted).unwrap()),
                        quoted_leg: BasisQuotedLeg::Pay,
                    },
                )
            }
            Product::Forward(t) => {
                let spot = self.spot(&format!("{}{}", t.base.code(), t.quote.code()));
                let v = price_fx_forward(t, &spot, curves, date(VALUATION)).unwrap();
                let quote = MarketQuote {
                    value: v.points.get(),
                    unit: QuoteUnit::FxForwardPoints,
                };
                (
                    quote,
                    t.delivery_date,
                    RateCalibrationTerms::FxForward(t.clone()),
                )
            }
        }
    }
}

/// The pack's curve noded on the fit's pillars, and flat to the reference date as a fit is.
fn noded_on_pillars(pack: &CurveSet, recipe: &Value, pillars: &[Date]) -> (Value, Vec<f64>) {
    let curve = pack.get(&key(text(&recipe["key"], "id"))).unwrap();
    let zeros: Vec<f64> = pillars
        .iter()
        .map(|d| {
            curve
                .query(&CurveQuery::Raw {
                    point: CurvePoint::Date(*d),
                })
                .unwrap()
                .value
        })
        .collect();
    let nodes = std::iter::once(json!([VALUATION, zeros[0]]))
        .chain(pillars.iter().zip(&zeros).map(|(d, z)| json!([d, z])))
        .collect();
    let mut noded = recipe.clone();
    noded["source"] =
        zero_curve("x", "USD", discount("USD"), VALUATION, Value::Array(nodes))["source"].clone();
    (noded, zeros)
}

/// USD SOFR projected on the fitted USD curve, as the group publishes it.
fn sofr_view(usd: &Value) -> Value {
    let mut view = usd.clone();
    view["key"] = json!(key("usd_ois.sofr"));
    view["role"] = projection("USD.SOFR");
    view["dependencies"] = json!([key("usd_ois")]);
    view["source"] =
        json!({ "OvernightProjection": { "discount": key("usd_ois"), "index_id": "USD.SOFR" } });
    view
}

/// One curve the group fits, before its quotes are priced.
struct Plan {
    id: &'static str,
    products: Vec<(String, Product)>,
    dependencies: &'static [&'static str],
    pair: Option<&'static str>,
}

fn plans(market: &Market, fit_usd: bool) -> Vec<Plan> {
    let mut plans = Vec::new();
    if fit_usd {
        plans.push(Plan {
            id: "usd_ois",
            products: [1, 2, 3, 5, 7, 10, 12].map(|y| market.ois(y)).into(),
            dependencies: &[],
            pair: None,
        });
    }
    let mut eur: Vec<_> = ["eurusd.1m", "eurusd.3m", "eurusd.6m", "eurusd.1y"]
        .map(|id| market.forward(id))
        .into();
    eur.extend([
        market.swap("EURUSD", 2, "constant"),
        market.swap("EURUSD", 3, "resets_to_fx_forward"),
        market.swap("EURUSD", 5, "constant"),
        market.swap("EURUSD", 7, "resets_to_fx_forward"),
        market.swap("EURUSD", 10, "constant"),
    ]);
    plans.push(Plan {
        id: "eur_usd",
        products: eur,
        dependencies: &["usd_ois", "usd_ois.sofr", "eur_ois"],
        pair: Some("EURUSD"),
    });
    let mut jpy: Vec<_> = ["usdjpy.1m", "usdjpy.6m", "usdjpy.1y"]
        .map(|id| market.forward(id))
        .into();
    jpy.extend([
        market.swap("USDJPY", 2, "constant"),
        market.swap("USDJPY", 5, "resets_to_fx_forward"),
        market.swap("USDJPY", 10, "constant"),
    ]);
    plans.push(Plan {
        id: "jpy_usd",
        products: jpy,
        dependencies: &["usd_ois", "usd_ois.sofr", "jpy_ois"],
        pair: Some("USDJPY"),
    });
    plans
}

/// Fitted curves' recipes quoted on known curves, the supplied curves, and each fitted curve's
/// known zeros at its pillars.
struct Group {
    recipes: Vec<RateCurveRecipe>,
    supplied: CurveSet,
    known: Vec<(&'static str, Vec<f64>)>,
}

fn group(market: &Market, fit_usd: bool) -> Group {
    let pack_curves = curves(&market.pack, VALUATION);
    let pack_recipes = market_recipes(&market.pack, VALUATION);
    let recipe = |id: &str| pack_recipes.iter().find(|r| r["key"]["id"] == id).unwrap();
    let mut supplied: Vec<Value> = ["eur_ois", "jpy_ois"].map(|id| recipe(id).clone()).into();
    if !fit_usd {
        supplied.extend(["usd_ois", "usd_ois.sofr"].map(|id| recipe(id).clone()));
    }
    let plans = plans(market, fit_usd);
    let mut noded = Vec::new();
    let mut known = Vec::new();
    for plan in &plans {
        let mut pillars: Vec<Date> = plan
            .products
            .iter()
            .map(|(_, p)| market.quote(p, &pack_curves).1)
            .collect();
        pillars.sort();
        let (curve, zeros) = noded_on_pillars(&pack_curves, recipe(plan.id), &pillars);
        if plan.id == "usd_ois" {
            noded.push(sofr_view(&curve));
        }
        noded.push(curve);
        known.push((plan.id, zeros, pillars));
    }
    let truth = build_curves(
        supplied.iter().chain(&noded).cloned().collect(),
        &CurveSet::new(),
    );
    let mut recipes = Vec::new();
    for (plan, (id, _, pillars)) in plans.iter().zip(&known) {
        let helpers = plan
            .products
            .iter()
            .map(|(helper_id, product)| {
                let (quote, pillar, terms) = market.quote(product, &truth);
                RateCalibrationHelper {
                    id: helper_id.clone(),
                    pillar,
                    terms,
                    quote,
                    tolerance: match quote.unit {
                        QuoteUnit::FxForwardPoints => POINTS_TOLERANCE,
                        _ => RATE_TOLERANCE,
                    },
                }
            })
            .collect::<Vec<_>>();
        let mut curve: CurveRecipe = serde_json::from_value(recipe(id).clone()).unwrap();
        curve.dependencies = plan.dependencies.iter().map(|d| key(d)).collect();
        curve.calibration = CalibrationMode::Piecewise;
        curve.source = CurveSource::Helpers(helpers.iter().map(|h| h.id.clone()).collect());
        recipes.push(RateCurveRecipe {
            curve,
            pillars: pillars.clone(),
            helpers,
            overnight_projection: (*id == "usd_ois").then(|| OvernightProjectionBinding {
                key: key("usd_ois.sofr"),
                index_id: "USD.SOFR".into(),
            }),
            bootstrap: Some(RateBootstrapSettings {
                lower_zero: -0.08,
                upper_zero: 0.15,
                max_iterations: 100,
            }),
            overlap_policy: RateOverlapPolicy::Reject,
            fx_spot: plan.pair.map(|p| market.spot(p)),
        });
    }
    Group {
        recipes,
        supplied: build_curves(supplied, &CurveSet::new()),
        known: known
            .into_iter()
            .map(|(id, zeros, _)| (id, zeros))
            .collect(),
    }
}

fn helper_resources<'a>(
    market: &'a Market,
    recipe: &'a RateCurveRecipe,
) -> Vec<RateHelperResources<'a>> {
    recipe
        .helpers
        .iter()
        .map(|h| match &h.terms {
            RateCalibrationTerms::Swap(t) => RateHelperResources::Swap(market.calendars.swap(t)),
            RateCalibrationTerms::CrossCurrencyBasisSwap { terms, .. } => {
                RateHelperResources::CrossCurrencyBasisSwap(market.calendars.cross_currency(terms))
            }
            RateCalibrationTerms::FxForward(_) => RateHelperResources::FxForward,
            _ => unreachable!("no other helper is planned"),
        })
        .collect()
}

fn rate_context() -> RateCalibrationContext {
    RateCalibrationContext {
        cashflows: context(date(VALUATION)),
        as_of: serde_json::from_value(json!(format!("{VALUATION}T21:00:00Z"))).unwrap(),
    }
}

fn fit(
    market: &Market,
    recipes: &[RateCurveRecipe],
    supplied: &CurveSet,
) -> Result<RateCurveBuildOutput, RateCalibrationError> {
    let resources: Vec<_> = recipes
        .iter()
        .map(|r| helper_resources(market, r))
        .collect();
    let inputs: Vec<_> = recipes
        .iter()
        .zip(&resources)
        .map(|(recipe, resources)| RateCurveBuildInput { recipe, resources })
        .collect();
    build_rate_curve_set(
        &inputs,
        supplied,
        &FixingSeries::new(Vec::new()).unwrap(),
        rate_context(),
        FitNumericalControls::default(),
        publication,
    )
}

/// A global fit of the same pillars; forward points scale to a relative forward.
fn global(recipes: &mut [RateCurveRecipe]) {
    for r in recipes {
        let spot = r.fx_spot.map_or(1.0, |s| s.rate);
        r.bootstrap = None;
        r.curve.calibration = CalibrationMode::Global(GlobalFitSettings {
            max_iterations: 100,
            objective_tolerance: 1e-12,
            initial_zeros: vec![0.02; r.pillars.len()],
            lower_zero: -0.08,
            upper_zero: 0.15,
            quote_scales: r
                .helpers
                .iter()
                .map(|h| match &h.terms {
                    RateCalibrationTerms::FxForward(t) => f64::from(t.points_scale) * spot,
                    _ => 1.0,
                })
                .collect(),
            weights: vec![1.0; r.helpers.len()],
        });
    }
}

fn assert_recovered(output: &RateCurveBuildOutput, known: &[(&str, Vec<f64>)]) {
    for (id, zeros) in known {
        let c = output
            .calibrations
            .iter()
            .find(|c| c.recipe.curve.key.id == *id)
            .unwrap();
        let (_, fitted) = c.curve.interpolation_grid().unwrap();
        assert_eq!(fitted.len(), zeros.len() + 1, "{id}");
        for (k, (f, z)) in fitted[1..].iter().zip(zeros).enumerate() {
            assert!((f - z).abs() < 1e-9, "{id} pillar {k}: {f} against {z}");
        }
        for q in &c.curve.diagnostics().quotes {
            assert!(
                q.residual.abs() <= q.tolerance,
                "{id} {}: {}",
                q.helper_id,
                q.residual
            );
        }
    }
}

#[test]
fn curves_under_usd_collateral_recover_their_zeros_from_forwards_and_cross_currency_swaps() {
    let market = Market::new();
    let mut g = group(&market, false);
    assert_recovered(&fit(&market, &g.recipes, &g.supplied).unwrap(), &g.known);
    global(&mut g.recipes);
    assert_recovered(&fit(&market, &g.recipes, &g.supplied).unwrap(), &g.known);
}

#[test]
fn usd_ois_and_two_curves_under_its_collateral_fit_as_one_group() {
    let market = Market::new();
    let g = group(&market, true);
    let started = std::time::Instant::now();
    let output = fit(&market, &g.recipes, &g.supplied).unwrap();
    eprintln!("three-curve group fitted in {:?}", started.elapsed());
    assert_recovered(&output, &g.known);
    let order: Vec<_> = output.build_order.iter().map(|k| k.id.as_str()).collect();
    assert_eq!(order[..2], ["usd_ois", "usd_ois.sofr"]);
    assert_eq!(order.len(), 4);
}

/// The group fitting EUR cash under USD collateral, changed, is refused with this reason.
fn refused(change: impl FnOnce(&Market, &mut Group), reason: &str) {
    let market = Market::new();
    let mut g = group(&market, false);
    g.recipes.retain(|r| r.curve.key.id == "eur_usd");
    change(&market, &mut g);
    let error = fit(&market, &g.recipes, &g.supplied)
        .unwrap_err()
        .to_string();
    assert!(error.contains(reason), "{error}");
}

fn eur(g: &mut Group) -> &mut RateCurveRecipe {
    &mut g.recipes[0]
}

fn swap_at(g: &mut Group, k: usize) -> &mut CrossCurrencyBasisSwapTerms {
    match &mut eur(g).helpers[k].terms {
        RateCalibrationTerms::CrossCurrencyBasisSwap { terms, .. } => terms,
        _ => panic!("a cross-currency helper"),
    }
}

fn forward_at(g: &mut Group, k: usize) -> &mut FxForwardTerms {
    match &mut eur(g).helpers[k].terms {
        RateCalibrationTerms::FxForward(terms) => terms,
        _ => panic!("an FX forward helper"),
    }
}

#[test]
fn a_foreign_collateral_curve_fits_from_cross_currency_helpers_alone() {
    // An OIS among them.
    refused(
        |market, g| {
            let (id, Product::Ois(terms)) = market.ois(1) else {
                unreachable!()
            };
            let r = eur(g);
            r.helpers[0].id = id.clone();
            r.helpers[0].terms = RateCalibrationTerms::Swap(terms);
            r.helpers[0].quote = rate_quote(0.0);
            r.curve.source = CurveSource::Helpers(r.helpers.iter().map(|h| h.id.clone()).collect());
        },
        "alone",
    );
    // An index projected on it.
    refused(
        |_, g| {
            eur(g).overnight_projection = Some(OvernightProjectionBinding {
                key: key("eur_usd.estr"),
                index_id: "EUR.ESTR".into(),
            })
        },
        "another currency's collateral",
    );
    // A curve under its own currency's collateral.
    refused(
        |_, g| eur(g).curve.role = serde_json::from_value(discount("EUR")).unwrap(),
        "alone",
    );
}

#[test]
fn fx_forwards_run_from_one_positive_spot_of_their_pair() {
    refused(|_, g| eur(g).fx_spot = None, "fx_spot");
    refused(|m, g| eur(g).fx_spot = Some(m.spot("USDJPY")), "fx_spot");
    refused(
        |_, g| {
            let r = eur(g);
            r.fx_spot.as_mut().unwrap().rate = 0.0;
        },
        "fx_spot",
    );
    // A spot with no forwards to use it.
    refused(
        |_, g| {
            let r = eur(g);
            let forwards = 4;
            r.helpers.drain(..forwards);
            r.pillars.drain(..forwards);
            r.curve.source = CurveSource::Helpers(r.helpers.iter().map(|h| h.id.clone()).collect());
        },
        "fx_spot",
    );
}

#[test]
fn the_curve_discounts_its_own_currency_and_neither_index_projects_on_it() {
    // EUR discounted on USD's curve and USD on the fitted one.
    refused(
        |_, g| {
            let t = forward_at(g, 0);
            std::mem::swap(&mut t.base_discount_curve, &mut t.quote_discount_curve);
        },
        "cross-currency mapping",
    );
    refused(
        |_, g| swap_at(g, 4).receive.discount_curve = key("eur_usd"),
        "cross-currency mapping",
    );
    refused(
        |_, g| {
            let convex_rates::FloatingLegTerms::Overnight(leg) = &mut swap_at(g, 4).pay.floating
            else {
                unreachable!()
            };
            leg.projection_curve = key("eur_usd");
        },
        "neither index projects on it",
    );
    // A swap under EUR collateral fits no curve under USD's.
    refused(
        |_, g| swap_at(g, 4).collateral.currency = convex_core::Currency::EUR,
        "the swap's collateral is the curve's",
    );
}

#[test]
fn quotes_are_in_their_product_unit_and_swaps_start_after_valuation() {
    refused(
        |_, g| eur(g).helpers[0].quote = rate_quote(0.001),
        "quoted in points",
    );
    refused(
        |_, g| eur(g).helpers[4].quote.unit = QuoteUnit::FxForwardPoints,
        "rate unit",
    );
    refused(
        |market, g| {
            let mut case = swap_case("EURUSD", 2, "constant");
            case["spot_date"] = json!(VALUATION);
            let terms = swap_terms(&market.pack, &market.calendars, &case);
            *swap_at(g, 4) = terms;
            // Its spread is the quote.
            eur(g).helpers[4].quote = rate_quote(0.0);
        },
        "starts after the valuation date",
    );
}

#[test]
fn a_basis_quote_moves_its_curve_usd_quotes_move_both_and_forward_points_have_no_factor() {
    let market = Market::new();
    let g = group(&market, true);
    let resources: Vec<_> = g
        .recipes
        .iter()
        .map(|r| helper_resources(&market, r))
        .collect();
    let versions: Vec<_> = g
        .recipes
        .iter()
        .map(|r| vec![Version::new(1).unwrap(); r.helpers.len()])
        .collect();
    let inputs: Vec<_> = g
        .recipes
        .iter()
        .zip(&resources)
        .zip(&versions)
        .map(|((recipe, resources), quote_versions)| RateRiskCurveInput {
            build: RateCurveBuildInput { recipe, resources },
            quote_versions,
        })
        .collect();
    let history = FixingSeries::new(Vec::new()).unwrap();
    let graph = prepare_quote_risk_graph(
        QuoteRiskGraphInput {
            rates: &inputs,
            credit: &[],
            cash: &[],
            supplied: &g.supplied,
            history: &history,
            rate_context: Some(rate_context()),
            controls: FitNumericalControls::default(),
        },
        publication,
    )
    .unwrap();
    let bump = |curve: &str, helper: &str, q: QuoteType, tenor: &str| {
        let shared = quote_support::key(
            q,
            RiskCoordinate::Quote {
                curve: key(curve),
                helper_id: helper.into(),
                quote_version: Version::new(1).unwrap(),
            },
            QuoteUnit::DecimalRate,
            RiskResponse::RebuildDependents,
            tenor,
        )
        .unwrap();
        // The factor is in the curve's currency.
        let mut definition = shared.definition().clone();
        let mut factor = definition.factor.definition().clone();
        factor.currency = g
            .recipes
            .iter()
            .find(|r| r.curve.key.id == curve)
            .unwrap()
            .curve
            .currency;
        definition.factor = RiskFactorKey::new(factor).unwrap();
        evaluate_quote_graph(&graph, &QuoteRiskKey::new(definition).unwrap(), 0.0001)
    };
    let zeros = |curves: &CurveSet, id: &str| {
        curves
            .get(&key(id))
            .unwrap()
            .interpolation_grid()
            .unwrap()
            .1
            .to_vec()
    };
    let moved = |scenario: &QuoteGraphScenario| {
        ["usd_ois", "eur_usd", "jpy_usd"]
            .map(|id| zeros(&scenario.curves, id) != zeros(&graph.baseline().curves, id))
    };
    let basis = bump(
        "eur_usd",
        "eurusd.5y.constant",
        QuoteType::BasisSwapSpread,
        "5Y",
    )
    .unwrap();
    assert_eq!(moved(&basis), [false, true, false]);
    let usd = bump("usd_ois", "usd.ois.5y", QuoteType::OisParRate, "5Y").unwrap();
    assert_eq!(moved(&usd), [true, true, true]);
    let error = bump("eur_usd", "eurusd.6m", QuoteType::BasisSwapSpread, "6M").unwrap_err();
    assert!(
        error.to_string().contains("no quote risk factor"),
        "{error}"
    );
}
