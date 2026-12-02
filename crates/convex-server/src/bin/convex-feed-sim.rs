//! A synthetic market for a desk demo. Once a tick it moves credit spreads, and every tenth
//! tick Treasury yields and the curves with them; it posts each priced bond's new mid as a
//! quote, shifts each desk mark by the same moves, and publishes each SOFR fixing once it
//! falls due.
//!
//! ```text
//! convex-feed-sim --server http://127.0.0.1:8080 --feed feed.json [--interval-ms 1000] \
//!     [--seed 7] [--ticks 0]
//! ```
//!
//! The market is two mean-reverting random walks in basis points: rates, and credit
//! correlated with it. Credit is posted each tick; rates every tenth, when each curve the
//! feed file names is posted as a new revision moved in parallel by the rates move since the
//! open (a discount factor at tenor `t` by `exp(-move * t)`, a rate by the move), so a
//! bond's spread over the curve moves with credit, not rates. Moving rates every tenth tick,
//! not each, keeps the store to one revision of a curve in ten ticks. A priced bond's mid is
//! its opening price moved by its modified duration times the rates move plus its credit
//! beta times the credit move, posted as a `live` image on the feed's source. A desk mark is
//! read back and moved by the tick's change (a spread by its credit beta times the credit
//! change; a yield by the rates change and its credit beta times the credit change), so a
//! trader's own mark is kept and moves with the market. A fixing for each SIFMA business day is published as its rate index
//! says, the business days later and the hour (UTC) the feed file gives. `--ticks` stops
//! after that many; 0 runs until stopped. Each stdout line is one JSON event: `started`,
//! `moved` each minute of ticks, `fixing`, and `stopped`.
//!
//! Under required access the identity, whose token is read from `CONVEX_SIM_TOKEN`, needs
//! to post quotes on the feed's source, mark the desk's levels, write curves, and publish
//! fixings.
#![forbid(unsafe_code)]

#[path = "simulation/draws.rs"]
#[allow(dead_code)] // The feed draws normals only.
mod draws;
#[path = "simulation/server_client.rs"]
#[allow(dead_code)] // The feed takes no list argument and opens no stream.
mod server_client;

use std::collections::HashMap;
use std::process::ExitCode;
use std::time::Duration;

use chrono::{NaiveDate, TimeZone, Utc};
use convex_core::calendars::{Calendar, SIFMACalendar};
use convex_core::contracts::{
    BusinessDate, DecimalRate, ExactDecimal, IndexId, SourceId, UtcTimestamp, Version,
};
use convex_core::ids::InstrumentId;
use convex_core::Date;
use convex_curves::contracts::{CurvePoint, CurveRecipe, CurveSource, MarketQuote, QuoteUnit};
use convex_engine::ports::fixing::{FixingKey, PublishedFixing};
use convex_engine::ports::quote_event::{
    FieldUpdate, QuoteChange, QuoteEvent, QuoteEventKind, QuoteField, QuoteKey, QuoteQuality,
    QuoteValue,
};
use convex_engine::ports::snapshot::SnapshotCurveRecipe;
use draws::Draws;
use reqwest::{Method, StatusCode};
use rust_decimal::prelude::FromPrimitive;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_json::json;
use server_client::{send_until_answered, Arguments, ServerClient};
use tokio::time::MissedTickBehavior;

/// A tick's rates move, one standard deviation, in basis points.
const RATES_VOLATILITY_BP: f64 = 0.35;
/// A tick's credit move, one standard deviation, in basis points.
const CREDIT_VOLATILITY_BP: f64 = 0.25;
/// How credit moves with rates: spreads widen a little as yields fall.
const CORRELATION: f64 = -0.3;
/// The share of its distance from the open each walk gives back a tick.
const REVERSION: f64 = 0.01;
/// Ticks between rates moves, each of which posts a revision of each curve.
const RATES_EVERY_TICKS: u64 = 10;
/// Ticks between `moved` events at the default interval: one a minute.
const REPORT_EVERY: u64 = 60;
/// Quote events one post carries, as the server takes them.
const MAX_QUOTE_BATCH: usize = 256;

/// The feed's instruments, as the demo's seed writes them.
#[derive(Deserialize)]
struct FeedPlan {
    /// The source its quotes are posted on.
    source: String,
    /// The desk's source, whose marks it moves.
    level_source: String,
    prices: Vec<PricedBond>,
    levels: Vec<MarkedBond>,
    /// The curves the rates move shifts, as the seed recorded them.
    curves: Vec<SnapshotCurveRecipe>,
    fixings: FixingPlan,
}

/// A bond quoted by price.
#[derive(Deserialize)]
struct PricedBond {
    instrument_id: String,
    /// Its opening clean price mid.
    price: Decimal,
    modified_duration: f64,
    /// Its price's move in credit spread per basis point of the market's.
    credit_beta: f64,
}

/// A bond the desk marks.
#[derive(Deserialize)]
struct MarkedBond {
    instrument_id: String,
    field: MarkField,
    credit_beta: f64,
}

/// What a desk mark is: a spread in basis points, or a decimal yield.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum MarkField {
    MidSpread,
    MidYield,
}

/// The index whose fixings are published, when, and the last already published.
#[derive(Deserialize)]
struct FixingPlan {
    index_id: IndexId,
    source: SourceId,
    rate: Decimal,
    last_observation: Date,
    publication_lag_business_days: i32,
    publication_hour_utc: u32,
}

/// Rates and credit, each in basis points: where the market stands from the open, or a
/// move.
#[derive(Debug, Default, Clone, Copy)]
struct RatesAndCredit {
    rates: f64,
    credit: f64,
}

impl RatesAndCredit {
    /// The move from `earlier` to this level.
    fn since(self, earlier: Self) -> Self {
        Self {
            rates: self.rates - earlier.rates,
            credit: self.credit - earlier.credit,
        }
    }
}

/// A curve the rates move shifts: its recipe at the open, and the revision last posted.
struct MovedCurve {
    open_recipe: CurveRecipe,
    posted: SnapshotCurveRecipe,
}

impl MovedCurve {
    /// `open`, refused unless its recipe is a grid of discount factors or rates at tenors,
    /// which a parallel move shifts.
    fn new(open: SnapshotCurveRecipe) -> Result<Self, String> {
        let open_recipe = CurveRecipe::deserialize(&open.recipe)
            .map_err(|error| format!("curve {} is not a recipe: {error}", open.curve_id))?;
        moved_recipe(&open_recipe, 0.0)
            .map_err(|error| format!("curve {}: {error}", open.curve_id))?;
        Ok(Self {
            open_recipe,
            posted: open,
        })
    }

    /// The revision after the one last posted, recorded at `at`, its recipe moved `rates_bp`
    /// from the open.
    fn revision(&self, rates_bp: f64, at: UtcTimestamp) -> Result<SnapshotCurveRecipe, String> {
        Ok(SnapshotCurveRecipe {
            version: Version::new(self.posted.version.get() + 1)
                .map_err(|error| error.to_string())?,
            source_time: at,
            recorded_at: at,
            recipe: serde_json::to_value(moved_recipe(&self.open_recipe, rates_bp)?)
                .map_err(|error| error.to_string())?,
            ..self.posted.clone()
        })
    }
}

/// Where the market stands from the open.
#[derive(Default)]
struct Market {
    level: RatesAndCredit,
}

impl Market {
    /// Move one tick.
    fn step(&mut self, draws: &mut Draws) {
        let (rates, other) = (draws.normal(), draws.normal());
        let credit = CORRELATION * rates + (1.0 - CORRELATION * CORRELATION).sqrt() * other;
        self.level.rates += RATES_VOLATILITY_BP * rates - REVERSION * self.level.rates;
        self.level.credit += CREDIT_VOLATILITY_BP * credit - REVERSION * self.level.credit;
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    match run().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("convex-feed-sim: {error}");
            ExitCode::FAILURE
        }
    }
}

async fn run() -> Result<(), String> {
    let arguments = Arguments::parse(&["server", "feed", "interval-ms", "seed", "ticks"])?;
    let server = ServerClient::new(arguments.required("server")?)?;
    let plan: FeedPlan = serde_json::from_slice(
        &std::fs::read(arguments.required("feed")?)
            .map_err(|error| format!("the feed plan could not be read: {error}"))?,
    )
    .map_err(|error| format!("the feed plan is not valid: {error}"))?;
    let interval = Duration::from_millis(arguments.optional("interval-ms", 1000)?);
    let mut draws = Draws(arguments.optional("seed", 7)?);
    let ticks: u64 = arguments.optional("ticks", 0)?;
    let session = format!("feed-{}", Utc::now().timestamp_millis());
    let mut market = Market::default();
    let mut curves = plan
        .curves
        .iter()
        .cloned()
        .map(MovedCurve::new)
        .collect::<Result<Vec<_>, _>>()?;
    // The level last posted: credit each tick, rates each tenth.
    let mut posted = RatesAndCredit::default();
    let mut last_fixing = plan.fixings.last_observation;
    println!(
        "{}",
        json!({"event": "started", "session": session, "prices": plan.prices.len(),
               "levels": plan.levels.len()})
    );
    let mut timer = tokio::time::interval(interval);
    // Each tick posts absolute levels, so a tick missed after a stall needs no catch-up.
    timer.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut tick = 0;
    while ticks == 0 || tick < ticks {
        timer.tick().await;
        tick += 1;
        market.step(&mut draws);
        let is_rates_tick = tick % RATES_EVERY_TICKS == 0;
        let level = RatesAndCredit {
            rates: if is_rates_tick {
                market.level.rates
            } else {
                posted.rates
            },
            ..market.level
        };
        let moved = level.since(posted);
        posted = level;
        // The marks are read first, so the curves, the prices and the moved marks are posted
        // back to back and the runtime values a tick's moves together.
        let marks = read_marks(&server).await?;
        if is_rates_tick {
            post_curves(&server, &mut curves, level.rates).await?;
        }
        post_prices(&server, &plan, &session, tick, level).await?;
        move_marks(&server, &plan, &marks, moved).await?;
        last_fixing = publish_due_fixings(&server, &plan.fixings, last_fixing).await?;
        if tick % REPORT_EVERY == 0 {
            println!(
                "{}",
                json!({"event": "moved", "tick": tick, "rates_bp": posted.rates,
                       "credit_bp": posted.credit})
            );
        }
    }
    println!("{}", json!({"event": "stopped", "ticks": tick}));
    Ok(())
}

/// Post each priced bond's mid at the market's `level`: its opening price moved by its
/// modified duration over the rates and credit moves since the open, at most 256 a post.
async fn post_prices(
    server: &ServerClient,
    plan: &FeedPlan,
    session: &str,
    sequence: u64,
    level: RatesAndCredit,
) -> Result<(), String> {
    let now = Utc::now().timestamp_millis();
    let events = plan
        .prices
        .iter()
        .map(|bond| {
            Ok(QuoteEvent {
                binding_version: None,
                schema_version: 1,
                key: QuoteKey {
                    instrument_id: InstrumentId::new(&bond.instrument_id),
                    source: plan.source.clone(),
                },
                session: session.to_owned(),
                sequence,
                source_time_ms: now,
                receive_time_ms: now,
                quality: QuoteQuality::Live,
                entitled: true,
                entitlement_tags: Vec::new(),
                evidence_reference: None,
                event: QuoteEventKind::Image {
                    fields: vec![QuoteChange {
                        field: QuoteField::MidPrice,
                        update: FieldUpdate::Set(QuoteValue {
                            value: moved_price(bond, level)?,
                            unit: QuoteField::MidPrice.unit(),
                        }),
                    }],
                },
            })
        })
        .collect::<Result<Vec<_>, String>>()?;
    for batch in events.chunks(MAX_QUOTE_BATCH) {
        let response = send_until_answered(
            server
                .request(Method::POST, "/api/v1/market/quotes")
                .json(&json!({ "events": batch })),
        )
        .await?;
        answered(response, "quotes").await?;
    }
    Ok(())
}

/// Post the next revision of each curve, moved `rates_bp` from the open; a revision the
/// server is too busy for is posted again, moved afresh, at the next rates move.
async fn post_curves(
    server: &ServerClient,
    curves: &mut [MovedCurve],
    rates_bp: f64,
) -> Result<(), String> {
    let at = UtcTimestamp::from_datetime(Utc::now()).map_err(|error| error.to_string())?;
    for curve in curves {
        let revision = curve.revision(rates_bp, at)?;
        let response = send_until_answered(
            server
                .request(Method::POST, "/api/v1/curves")
                .json(&revision),
        )
        .await?;
        let is_stored = response.status().is_success();
        answered(response, "a curve").await?;
        if is_stored {
            curve.posted = revision;
        }
    }
    Ok(())
}

/// The desk's marks now, by bond; a bond not yet marked has none.
async fn read_marks(server: &ServerClient) -> Result<HashMap<String, Decimal>, String> {
    #[derive(Deserialize)]
    struct Mark {
        level: Decimal,
    }
    #[derive(Deserialize)]
    struct Marked {
        instrument_id: String,
        mark: Option<Mark>,
    }
    #[derive(Deserialize)]
    struct Marks {
        levels: Vec<Marked>,
    }
    let response =
        send_until_answered(server.request(Method::GET, "/api/v1/market/levels")).await?;
    let marks: Marks = response
        .error_for_status()
        .map_err(|error| format!("the desk's marks could not be read: {error}"))?
        .json()
        .await
        .map_err(|error| format!("the desk's marks are unreadable: {error}"))?;
    Ok(marks
        .levels
        .into_iter()
        .filter_map(|bond| Some((bond.instrument_id, bond.mark?.level)))
        .collect())
}

/// Move each desk mark in `marks` by the tick's change; a bond not yet marked stays unmarked.
async fn move_marks(
    server: &ServerClient,
    plan: &FeedPlan,
    marks: &HashMap<String, Decimal>,
    moved: RatesAndCredit,
) -> Result<(), String> {
    let mut levels = Vec::new();
    for bond in &plan.levels {
        let Some(mark) = marks.get(&bond.instrument_id) else {
            continue;
        };
        let level = moved_mark(bond, *mark, moved)?;
        levels.push(
            json!({"instrument_id": bond.instrument_id, "field": bond.field,
                           "level": level.to_string()}),
        );
    }
    if levels.is_empty() {
        return Ok(());
    }
    let response = send_until_answered(
        server
            .request(Method::POST, "/api/v1/market/levels")
            .json(&json!({"source": plan.level_source, "levels": levels})),
    )
    .await?;
    answered(response, "marks").await
}

/// Publish each business day's fixing after `last` that is due; the last one published.
async fn publish_due_fixings(
    server: &ServerClient,
    fixings: &FixingPlan,
    mut last: Date,
) -> Result<Date, String> {
    loop {
        let (observation, published) = next_fixing(last, fixings)?;
        if Utc::now() < published {
            return Ok(last);
        }
        let fixing = PublishedFixing {
            schema_version: 1,
            key: FixingKey {
                index_id: fixings.index_id.clone(),
                observation_date: BusinessDate::try_from(observation)
                    .map_err(|error| error.to_string())?,
                source: fixings.source.clone(),
            },
            version: Version::new(1).map_err(|error| error.to_string())?,
            rate: DecimalRate::new(ExactDecimal::new(fixings.rate)),
            published_at: UtcTimestamp::from_datetime(published)
                .map_err(|error| error.to_string())?,
            recorded_at: UtcTimestamp::from_datetime(Utc::now())
                .map_err(|error| error.to_string())?,
            is_preliminary: false,
            entitled: true,
            evidence_reference: "synthetic".into(),
        };
        let response = send_until_answered(
            server
                .request(Method::POST, "/api/v1/analytics/fixings")
                .json(&[fixing]),
        )
        .await?;
        answered(response, "a fixing").await?;
        println!(
            "{}",
            json!({"event": "fixing", "observation_date": observation.to_string()})
        );
        last = observation;
    }
}

/// A priced bond's mid at the market's `level` from the open: its opening price less its
/// modified duration times the rates move and its credit beta times the credit move.
fn moved_price(bond: &PricedBond, level: RatesAndCredit) -> Result<Decimal, String> {
    let moved_bp = level.rates + bond.credit_beta * level.credit;
    let scale = decimal(1.0 - bond.modified_duration * moved_bp / 10_000.0)?;
    Ok((bond.price * scale).round_dp(6))
}

/// `recipe` moved in parallel `rates_bp` from the open: each discount factor at tenor `t` by
/// `exp(-move * t)`, and each rate by the move, in its own unit. Any other source or node is
/// refused.
fn moved_recipe(recipe: &CurveRecipe, rates_bp: f64) -> Result<CurveRecipe, String> {
    let CurveSource::Nodes(nodes) = &recipe.source else {
        return Err("only a grid of nodes is moved".into());
    };
    let rates = rates_bp / 10_000.0;
    let nodes = nodes
        .iter()
        .map(|node| {
            let CurvePoint::Tenor(tenor) = node.pillar else {
                return Err("only a node at a tenor is moved".to_owned());
            };
            let quote = &node.quote;
            let mut moved = node.clone();
            moved.quote = if quote.unit == QuoteUnit::DiscountFactor {
                MarketQuote {
                    value: quote.value * (-rates * tenor).exp(),
                    unit: quote.unit,
                }
            } else {
                quote
                    .decimal_rate()
                    .and_then(|rate| quote.model_rate_quote(rate + rates))
                    .map_err(|error| format!("a node in {:?} is not moved: {error}", quote.unit))?
            };
            Ok(moved)
        })
        .collect::<Result<Vec<_>, String>>()?;
    Ok(CurveRecipe {
        source: CurveSource::Nodes(nodes),
        ..recipe.clone()
    })
}

/// A desk `mark` moved by a tick's change: a spread by its credit beta times the credit move,
/// in basis points; a yield also by the rates move, as a decimal.
fn moved_mark(bond: &MarkedBond, mark: Decimal, moved: RatesAndCredit) -> Result<Decimal, String> {
    let spread_move = bond.credit_beta * moved.credit;
    match bond.field {
        MarkField::MidSpread => Ok((mark + decimal(spread_move)?).round_dp(2)),
        MarkField::MidYield => {
            Ok((mark + decimal((moved.rates + spread_move) / 10_000.0)?).round_dp(6))
        }
    }
}

/// The business day's fixing after `last`, and when it is published: its rate index's
/// business days later, at its hour (UTC).
fn next_fixing(last: Date, fixings: &FixingPlan) -> Result<(Date, chrono::DateTime<Utc>), String> {
    let calendar = SIFMACalendar::global();
    let observation = calendar.add_business_days(last, 1);
    let published = publication_time(
        calendar.add_business_days(observation, fixings.publication_lag_business_days),
        fixings.publication_hour_utc,
    )?;
    Ok((observation, published))
}

/// `day` at `hour`, UTC.
fn publication_time(day: Date, hour: u32) -> Result<chrono::DateTime<Utc>, String> {
    NaiveDate::from(day)
        .and_hms_opt(hour, 0, 0)
        .map(|at| Utc.from_utc_datetime(&at))
        .ok_or_else(|| format!("{hour}:00 is not a time"))
}

fn decimal(value: f64) -> Result<Decimal, String> {
    Decimal::from_f64(value).ok_or_else(|| "a move is not finite".to_owned())
}

/// A post's answer: taken, or refused, which ends the run; a server too busy for it
/// skips this tick.
async fn answered(response: reqwest::Response, what: &str) -> Result<(), String> {
    let status = response.status();
    if status.is_success() || status == StatusCode::TOO_MANY_REQUESTS {
        return Ok(());
    }
    let body = response.text().await.unwrap_or_default();
    Err(format!("{what} refused ({status}): {}", truncated(&body)))
}

fn truncated(text: &str) -> &str {
    text.get(..text.len().min(400)).unwrap_or(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_market_reverts_toward_its_open() {
        let mut market = Market::default();
        let mut draws = Draws(7);
        for _ in 0..20_000 {
            market.step(&mut draws);
        }
        // Mean reversion keeps each walk near its open: a few volatilities over the
        // reversion, never a random walk's drift.
        let bound = 6.0 * RATES_VOLATILITY_BP / (2.0 * REVERSION).sqrt();
        assert!(market.level.rates.abs() < bound, "{:?}", market.level);
        assert!(market.level.credit.abs() < bound, "{:?}", market.level);
    }

    #[test]
    fn credit_moves_against_rates() {
        let mut market = Market::default();
        let mut draws = Draws(11);
        let moves: Vec<RatesAndCredit> = (0..20_000)
            .map(|_| {
                let before = market.level;
                market.step(&mut draws);
                market.level.since(before)
            })
            .collect();
        let covariance = moves
            .iter()
            .map(|moved| moved.rates * moved.credit)
            .sum::<f64>()
            / moves.len() as f64;
        let expected = CORRELATION * RATES_VOLATILITY_BP * CREDIT_VOLATILITY_BP;
        assert!(
            (covariance - expected).abs() < 0.01,
            "{covariance} against {expected}"
        );
    }

    fn priced(modified_duration: f64, credit_beta: f64) -> PricedBond {
        PricedBond {
            instrument_id: "BOND".into(),
            price: Decimal::from(100),
            modified_duration,
            credit_beta,
        }
    }

    fn marked(field: MarkField, credit_beta: f64) -> MarkedBond {
        MarkedBond {
            instrument_id: "BOND".into(),
            field,
            credit_beta,
        }
    }

    #[test]
    fn a_price_falls_by_its_duration_as_rates_and_its_credit_rise() {
        let level = RatesAndCredit {
            rates: 10.0,
            credit: 4.0,
        };
        // A Treasury moves with rates only: 100 less 5 years times 10 bp.
        assert_eq!(
            moved_price(&priced(5.0, 0.0), level).unwrap(),
            Decimal::new(995, 1)
        );
        // A credit bond also with its beta to credit: 10 + 2.5 × 4 = 20 bp at 3 years.
        assert_eq!(
            moved_price(&priced(3.0, 2.5), level).unwrap(),
            Decimal::new(994, 1)
        );
        let fallen = RatesAndCredit {
            rates: -10.0,
            credit: 0.0,
        };
        assert_eq!(
            moved_price(&priced(5.0, 0.0), fallen).unwrap(),
            Decimal::new(1005, 1)
        );
    }

    #[test]
    fn a_spread_moves_with_credit_and_a_yield_with_rates_too() {
        let moved = RatesAndCredit {
            rates: 2.0,
            credit: -1.5,
        };
        // A spread of 125 bp at a beta of 2 tightens 3 bp; rates do not move it.
        let spread = moved_mark(
            &marked(MarkField::MidSpread, 2.0),
            Decimal::from(125),
            moved,
        );
        assert_eq!(spread.unwrap(), Decimal::from(122));
        // A yield of 7% moves by 2 - 2 × 1.5 = -1 bp, as a decimal.
        let yielded = moved_mark(&marked(MarkField::MidYield, 2.0), Decimal::new(7, 2), moved);
        assert_eq!(yielded.unwrap(), Decimal::new(699, 4));
    }

    /// The demo's discount curve as its seed records it: discount factors at 0 and 50 years.
    fn discount_curve() -> SnapshotCurveRecipe {
        serde_json::from_value(json!({
            "schema_version": 1, "curve_id": "D.OIS", "version": 1,
            "source_time": "2026-11-30T13:08:45Z", "recorded_at": "2026-11-30T13:08:45Z",
            "source": "core.synthetic.curves", "model_id": "native.supplied.recipes",
            "input_versions": [], "quality": "Demo", "max_age_ms": 86_400_000,
            "recipe": {
                "key": {"id": "D.OIS", "version": "1"},
                "role": {"kind": "Discount", "collateral_currency": "USD"},
                "currency": "USD", "reference_date": "2026-10-07", "time_basis": "Act365Fixed",
                "representation": "DiscountFactors", "interpolation": "LogLinear",
                "extrapolation": "None", "dependencies": [], "calibration": "Direct",
                "source": {"Nodes": [
                    {"pillar": {"Tenor": 0}, "quote": {"value": 1.0, "unit": "DiscountFactor"}},
                    {"pillar": {"Tenor": 50}, "quote": {"value": 0.2, "unit": "DiscountFactor"}}
                ]}
            }
        }))
        .unwrap()
    }

    /// The discount curve's recipe with its nodes replaced by `nodes`.
    fn with_nodes(nodes: serde_json::Value) -> CurveRecipe {
        let mut recipe = discount_curve().recipe;
        recipe["source"] = json!({ "Nodes": nodes });
        CurveRecipe::deserialize(&recipe).unwrap()
    }

    fn node_values(recipe: &CurveRecipe) -> Vec<f64> {
        let CurveSource::Nodes(nodes) = &recipe.source else {
            panic!("a grid of nodes");
        };
        nodes.iter().map(|node| node.quote.value).collect()
    }

    #[test]
    fn a_curve_moves_in_parallel_with_rates() {
        let discount = MovedCurve::new(discount_curve()).unwrap();
        // A discount factor at 50 years by exp(-0.001 × 50); the one at 0 years stays 1.
        let moved = moved_recipe(&discount.open_recipe, 10.0).unwrap();
        assert_eq!(node_values(&moved), vec![1.0, 0.2 * (-0.05_f64).exp()]);
        assert_eq!(
            moved_recipe(&discount.open_recipe, 0.0).unwrap(),
            discount.open_recipe
        );
        // A rate by the move, in its own unit.
        let rates = with_nodes(json!([
            {"pillar": {"Tenor": 0}, "quote": {"value": 0.037, "unit": "DecimalRate"}},
            {"pillar": {"Tenor": 50}, "quote": {"value": 3.7, "unit": "PercentRate"}}
        ]));
        let moved = node_values(&moved_recipe(&rates, -10.0).unwrap());
        assert!(
            (moved[0] - 0.036).abs() < 1e-15 && (moved[1] - 3.6).abs() < 1e-12,
            "{moved:?}"
        );
    }

    #[test]
    fn a_curve_a_parallel_move_cannot_shift_is_refused() {
        let survival = json!([{"pillar": {"Tenor": 1}, "quote": {"value": 0.98, "unit": "SurvivalProbability"}}]);
        assert!(moved_recipe(&with_nodes(survival.clone()), 1.0)
            .unwrap_err()
            .contains("SurvivalProbability"));
        let dated = with_nodes(json!([
            {"pillar": {"Date": "2027-10-07"}, "quote": {"value": 0.96, "unit": "DiscountFactor"}}
        ]));
        assert!(moved_recipe(&dated, 1.0).unwrap_err().contains("tenor"));
        let mut refused = discount_curve();
        refused.recipe["source"] = json!({ "Nodes": survival });
        assert!(MovedCurve::new(refused).is_err());
    }

    #[test]
    fn a_revision_follows_the_one_last_posted_at_its_time() {
        let mut curve = MovedCurve::new(discount_curve()).unwrap();
        let at = UtcTimestamp::from_datetime(Utc.with_ymd_and_hms(2026, 11, 30, 14, 0, 0).unwrap())
            .unwrap();
        let revision = curve.revision(10.0, at).unwrap();
        assert_eq!(revision.version.get(), 2);
        assert_eq!((revision.source_time, revision.recorded_at), (at, at));
        assert_eq!(
            CurveRecipe::deserialize(&revision.recipe).unwrap(),
            moved_recipe(&curve.open_recipe, 10.0).unwrap()
        );
        let opened = discount_curve();
        assert_eq!(
            (&revision.curve_id, &revision.source, revision.max_age_ms),
            (&opened.curve_id, &opened.source, opened.max_age_ms)
        );
        // Each revision moves from the open, not from the one before.
        curve.posted = revision;
        let next = curve.revision(10.0, at).unwrap();
        assert_eq!(next.version.get(), 3);
        assert_eq!(next.recipe, curve.posted.recipe);
    }

    #[test]
    fn a_fixing_is_published_its_lag_in_business_days_after_its_observation() {
        let day = |y, m, d| Date::from_ymd(y, m, d).unwrap();
        let plan = |lag| FixingPlan {
            index_id: IndexId::new("USD.SOFR").unwrap(),
            source: SourceId::new("administrator").unwrap(),
            rate: Decimal::new(43, 3),
            last_observation: day(2026, 11, 24),
            publication_lag_business_days: lag,
            publication_hour_utc: 13,
        };
        // Wednesday's is published on Friday, past Thanksgiving; Friday's on Monday.
        let (observation, published) = next_fixing(day(2026, 11, 24), &plan(1)).unwrap();
        assert_eq!(observation, day(2026, 11, 25));
        assert_eq!(published.to_rfc3339(), "2026-11-27T13:00:00+00:00");
        let (observation, published) = next_fixing(day(2026, 11, 25), &plan(1)).unwrap();
        assert_eq!(observation, day(2026, 11, 27));
        assert_eq!(published.to_rfc3339(), "2026-11-30T13:00:00+00:00");
        // A lag of two business days from Friday is Tuesday.
        let (_, published) = next_fixing(day(2026, 11, 25), &plan(2)).unwrap();
        assert_eq!(published.to_rfc3339(), "2026-12-01T13:00:00+00:00");
    }
}
