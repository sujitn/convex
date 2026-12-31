//! A synthetic market for a desk demo. Once a tick it moves credit spreads, and every tenth
//! tick rates; it posts each priced bond's new mid as a quote, observes the quotes the curves
//! are fitted to, and publishes each SOFR fixing.
//!
//! ```text
//! convex-feed-sim --server http://127.0.0.1:8080 --feed feed.json [--interval-ms 1000] \
//!     [--seed 7] [--ticks 0]
//! ```
//!
//! The market is two mean-reverting random walks in basis points: rates, and credit
//! correlated with it. Credit is posted each tick; rates every tenth, when each curve quote
//! the feed file names is posted as a `live` observation on the feed's source, moved from its
//! opening value by what the file says a basis point moves it. They are posted at the first
//! tick too: a Live runtime builds its curves from them, again after each post. So a bond's
//! spread over the curve moves with credit, not rates. A priced bond's mid is its opening price
//! moved by its modified duration times the rates move plus its credit beta times the credit
//! move, posted as a `live` image on the feed's source. The desk's marks are the traders' to
//! move. A fixing for each SIFMA business day is published the business days later and at the
//! hour (UTC) the feed file gives. `--ticks` stops after that many; 0 runs until stopped. Each
//! stdout line is one JSON event: `started`, `moved` each minute of ticks, `fixing`, and
//! `stopped`.
//!
//! Under required access the identity, whose token is read from `CONVEX_SIM_TOKEN`, needs
//! to post quotes and observations on the feed's source and publish fixings.
#![forbid(unsafe_code)]

#[path = "simulation/draws.rs"]
#[allow(dead_code)] // The feed draws normals only.
mod draws;
#[path = "simulation/server_client.rs"]
#[allow(dead_code)] // The feed takes no list argument and opens no stream.
mod server_client;

use std::process::ExitCode;
use std::time::Duration;

use chrono::{NaiveDate, TimeZone, Utc};
use convex_core::calendars::{Calendar, SIFMACalendar};
use convex_core::contracts::{
    BusinessDate, DecimalRate, ExactDecimal, IndexId, SourceId, UtcTimestamp, Version,
};
use convex_core::ids::InstrumentId;
use convex_core::Date;
use convex_engine::ports::fixing::{FixingKey, PublishedFixing};
use convex_engine::ports::market_data_keys::{MarketDataKey, ObservationKey, ObservationSide};
use convex_engine::ports::quote_event::{
    FieldUpdate, ObservationEvent, QuoteChange, QuoteEvent, QuoteEventKind, QuoteField, QuoteKey,
    QuoteQuality, QuoteUnit, QuoteValue,
};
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
/// Ticks between rates moves, each of which moves the curves.
const RATES_EVERY_TICKS: u64 = 10;
/// Ticks between `moved` events at the default interval: one a minute.
const REPORT_EVERY: u64 = 60;
/// Quote or observation events one post carries, as the server takes them.
const MAX_EVENT_BATCH: usize = 256;

/// The feed's instruments, as the demo's seed writes them.
#[derive(Deserialize)]
struct FeedPlan {
    /// The source its quotes are posted on.
    source: String,
    prices: Vec<PricedBond>,
    /// The quotes the curves are built from, observed on the feed's source.
    curve_quotes: Vec<CurveQuote>,
    fixings: FixingPlan,
}

/// A quote a curve is built from, such as a swap's rate or a future's price.
#[derive(Deserialize)]
struct CurveQuote {
    market_data_key: MarketDataKey,
    unit: QuoteUnit,
    /// Its opening value.
    value: Decimal,
    /// How far a rise of a basis point in rates moves it, in its own unit.
    move_per_basis_point: f64,
    /// The binding its posts are normalized with.
    binding_version: Version,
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

/// Rates and credit, each in basis points: where the market stands from the open.
#[derive(Debug, Default, Clone, Copy)]
struct RatesAndCredit {
    rates: f64,
    credit: f64,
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
    // The level last posted: credit each tick, rates each tenth.
    let mut posted = RatesAndCredit::default();
    let mut last_fixing = plan.fixings.last_observation;
    println!(
        "{}",
        json!({"event": "started", "session": session, "prices": plan.prices.len()})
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
        posted.credit = market.level.credit;
        if is_rates_tick {
            posted.rates = market.level.rates;
        }
        if is_rates_tick || tick == 1 {
            post_curve_quotes(&server, &plan, &session, tick, posted.rates).await?;
        }
        post_prices(&server, &plan, &session, tick, posted).await?;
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
    post_events(server, "/api/v1/market/quotes", "quotes", &events).await
}

/// Post `events` to `path` in batches the server takes, each answered before the next;
/// `what` names them in an error.
async fn post_events(
    server: &ServerClient,
    path: &str,
    what: &str,
    events: &[impl Serialize],
) -> Result<(), String> {
    for batch in events.chunks(MAX_EVENT_BATCH) {
        let response = send_until_answered(
            server
                .request(Method::POST, path)
                .json(&json!({ "events": batch })),
        )
        .await?;
        answered(response, what).await?;
    }
    Ok(())
}

/// Post each curve quote's value, rates moved `rates_bp` from the open, as `sequence`.
async fn post_curve_quotes(
    server: &ServerClient,
    plan: &FeedPlan,
    session: &str,
    sequence: u64,
    rates_bp: f64,
) -> Result<(), String> {
    let source = SourceId::new(&plan.source).map_err(|error| error.to_string())?;
    let now = Utc::now().timestamp_millis();
    let events = plan
        .curve_quotes
        .iter()
        .map(|quote| {
            Ok(ObservationEvent {
                binding_version: Some(quote.binding_version),
                schema_version: 2,
                key: ObservationKey {
                    market_data_key: quote.market_data_key.clone(),
                    source: source.clone(),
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
                        field: ObservationSide::Mid,
                        update: FieldUpdate::Set(QuoteValue {
                            value: moved_quote(quote, rates_bp)?,
                            unit: quote.unit,
                        }),
                    }],
                },
            })
        })
        .collect::<Result<Vec<_>, String>>()?;
    post_events(
        server,
        "/api/v1/market/observations",
        "observations",
        &events,
    )
    .await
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

/// A curve quote's value with rates `rates_bp` from the open, to the decimals it opened with.
fn moved_quote(quote: &CurveQuote, rates_bp: f64) -> Result<Decimal, String> {
    let moved = quote.value + decimal(quote.move_per_basis_point * rates_bp)?;
    Ok(moved.round_dp(quote.value.scale()))
}

/// The business day's fixing after `last`, and when it is published: the feed file's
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
                RatesAndCredit {
                    rates: market.level.rates - before.rates,
                    credit: market.level.credit - before.credit,
                }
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
    fn a_curve_quote_moves_with_rates_to_its_opening_decimals() {
        let quote = |value: &str, unit: &str, move_per_basis_point: f64| -> CurveQuote {
            serde_json::from_value(json!({
                "market_data_key": "ois:USD.SOFR:5Y", "unit": unit, "value": value,
                "move_per_basis_point": move_per_basis_point, "binding_version": 1,
            }))
            .unwrap()
        };
        let moved = |quote: &CurveQuote, rates_bp| moved_quote(quote, rates_bp).unwrap();
        // A swap's rate rises with rates, and a future's price falls.
        let swap = quote("0.0384446", "decimal_rate", 0.000_102_5);
        assert_eq!(moved(&swap, 10.0).to_string(), "0.0394696");
        let future = quote("96.0214", "future_price100_minus_rate", -0.009_962_3);
        assert_eq!(moved(&future, 10.0).to_string(), "95.9218");
        assert_eq!(moved(&future, -2.5).to_string(), "96.0463");
        // Each moves from its open, which is where no move leaves it. A convexity is held.
        assert_eq!(moved(&future, 0.0), future.value);
        let convexity = quote("0.0000132", "decimal_rate", 0.0);
        assert_eq!(moved(&convexity, 10.0), convexity.value);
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
