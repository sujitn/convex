//! The desk's levels over the real composition and HTTP: `POST /api/v1/market/levels`
//! marks a bond quoted by a spread on the desk's level source, which the route alone
//! writes, and the Live runtime prices it from the mark.
#[path = "support/live_server.rs"]
mod live_server;
#[path = "../../convex-engine/tests/support/runtime_setup.rs"]
mod support;

use live_server::*;
use reqwest::StatusCode;
use serde_json::{json, Value};
use std::time::Duration;

const DESK: &str = "desk";
const BOND: &str = "BOND-001";

/// A Live server whose two bonds read their spreads over the 10-year from the desk, with
/// every Treasury priced.
async fn desk_server() -> (
    tempfile::TempDir,
    convex_server::ServerConfig,
    Running,
    LevelKeys,
) {
    let (dir, _, mut config, keys) = level_live_setup_from(2, Some(DESK)).await;
    config.desk_level_source = Some(DESK.into());
    let server = Running::start(config.clone()).await;
    price_treasuries(&server, &keys, 1, "99.25").await;
    (dir, config, server, keys)
}

async fn price_treasuries(server: &Running, keys: &LevelKeys, sequence: u64, price: &str) {
    let prices = keys
        .treasuries
        .iter()
        .map(|key| {
            let mut event = image(sequence, price);
            event.key = key.clone();
            event
        })
        .collect();
    let response = server.post_quotes(prices).await;
    assert_eq!(response.status(), StatusCode::ACCEPTED);
}

async fn mark(server: &Running, body: Value) -> (StatusCode, Value) {
    server
        .send(reqwest::Method::POST, "/api/v1/market/levels", Some(&body))
        .await
}

fn spread(instrument_id: &str, level: &str) -> Value {
    json!({"instrument_id": instrument_id, "field": "mid_spread", "level": level})
}

async fn marks(server: &Running) -> Value {
    server
        .send(reqwest::Method::GET, "/api/v1/market/levels", None)
        .await
        .1
}

/// The bond as the desk's levels read it back.
async fn marked_bond(server: &Running) -> Value {
    let levels = marks(server).await;
    let bonds = levels["levels"].as_array().unwrap();
    bonds
        .iter()
        .find(|bond| bond["instrument_id"] == BOND)
        .unwrap()
        .clone()
}

/// A Live record's clean price mid, when it carries one.
fn clean_price(record: &Value) -> Option<&str> {
    record["result"]["results"]["clean_price_mid"]["value"]["value"].as_str()
}

fn revision(record: &Value) -> u64 {
    record["revision"].as_u64().unwrap()
}

/// The bond's Live record once it is newer than `after` and carries a clean price.
async fn record_after(server: &Running, instrument_id: &str, after: u64) -> Value {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let (_, page) = server
                .send(reqwest::Method::GET, "/api/v1/runtime/results", None)
                .await;
            let record = page["results"].as_array().unwrap().iter().find(|record| {
                record["result"]["provenance"]["subject"]["instrument_id"] == instrument_id
            });
            if let Some(record) =
                record.filter(|record| revision(record) > after && clean_price(record).is_some())
            {
                return record.clone();
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn a_desk_mark_prices_its_bond_and_a_nudge_reprices_it() {
    let (dir, config, server, keys) = desk_server().await;
    let before = marks(&server).await;
    assert_eq!(before["source"], DESK);
    let levels = before["levels"].as_array().unwrap();
    assert_eq!(levels.len(), 2, "{before}");
    assert!(levels
        .iter()
        .all(|level| level["field"] == "mid_spread" && level["mark"].is_null()));

    let (status, receipt) = mark(
        &server,
        json!({"source": DESK, "levels": [spread(BOND, "125")]}),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{receipt}");
    assert_eq!(receipt["accepted"], 1);
    let record = record_after(&server, BOND, 0).await;
    let at_125 = clean_price(&record).unwrap().to_owned();
    // The result carries the mark it was priced from, exactly as the desk sent it.
    assert_eq!(
        record["quote_input"],
        json!({
            "field": "mid_spread",
            "observation": {
                "value": {"value": "125", "unit": "spread_basis_points"},
                "source_time_ms": receipt["receive_time_ms"],
                "receive_time_ms": receipt["receive_time_ms"],
                "sequence": 1,
            },
            "market_override": {
                "set_id": OVERRIDE_SET,
                "version": 1,
                "expires_at": marked_bond(&server).await["mark"]["expires_at"],
            },
        }),
        "{record}"
    );

    // A level is absolute: a wider spread prices lower, and the mark reads back as sent.
    let (status, _) = mark(
        &server,
        json!({"source": DESK, "levels": [spread(BOND, "126.5")]}),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let nudged = record_after(&server, BOND, revision(&record)).await;
    let at_126 = clean_price(&nudged).unwrap().to_owned();
    let price = |text: &str| text.parse::<f64>().unwrap();
    assert!(price(&at_126) < price(&at_125), "{at_126} after {at_125}");

    // A benchmark tick reprices the bond from the same mark.
    price_treasuries(&server, &keys, 2, "99.5").await;
    let ticked = record_after(&server, BOND, revision(&nudged)).await;
    assert_ne!(clean_price(&ticked), Some(at_126.as_str()), "{ticked}");
    assert_eq!(
        ticked["quote_input"]["observation"]["sequence"], 2,
        "{ticked}"
    );
    assert_eq!(
        ticked["quote_input"]["observation"]["value"]["value"],
        "126.5"
    );
    let marked = marked_bond(&server).await;
    assert_eq!(marked["mark"]["level"], "126.5", "{marked}");
    assert!(marked["mark"]["marked_at"].is_string());

    // A restart keeps the mark, which prices the bond with no mark after it.
    server.stop().await;
    let server = Running::start(config).await;
    assert_eq!(marked_bond(&server).await, marked);
    price_treasuries(&server, &keys, 3, "99.25").await;
    let restarted = record_after(&server, BOND, 0).await;
    assert_eq!(clean_price(&restarted), Some(at_126.as_str()));
    assert_eq!(restarted["quote_input"]["market_override"]["version"], 2);
    server.stop().await;
    drop(dir);
}

/// A feed's price is replaced while an override is in force, and applies again after it.
#[tokio::test]
async fn an_expired_override_stops_applying() {
    let (dir, _, server, keys) = desk_server().await;
    let treasury = keys.treasuries[0].instrument_id.as_str().to_owned();
    let quoted = |record: &Value| record["quote_input"]["observation"]["value"]["value"].clone();
    let before = record_after(&server, &treasury, 0).await;
    assert_eq!(quoted(&before), "99.25", "{before}");

    let expires_at = chrono::Utc::now() + chrono::Duration::seconds(3);
    let body = json!({
        "set_id": OVERRIDE_SET,
        "target": {"kind": "bond_level", "instrument_id": treasury},
        "value": {"value": "98", "unit": "price_per100"},
        "reason": "source_error",
        "expires_at": expires_at.to_rfc3339_opts(chrono::SecondsFormat::Micros, true),
    });
    server.put("/api/v1/market/overrides", &body).await;
    let overridden = record_after(&server, &treasury, revision(&before)).await;
    assert_eq!(quoted(&overridden), "98", "{overridden}");
    let applied = &overridden["quote_input"]["market_override"];
    assert_eq!(applied["set_id"], OVERRIDE_SET);

    // The feed quotes nothing new: the expiry alone lets its last price apply.
    let after = record_after(&server, &treasury, revision(&overridden)).await;
    assert!(chrono::Utc::now() >= expires_at);
    assert_eq!(quoted(&after), "99.25", "{after}");
    assert!(after["quote_input"].get("market_override").is_none());
    assert_eq!(clean_price(&after), clean_price(&before));
    server.stop().await;
    drop(dir);
}

#[tokio::test]
async fn a_mark_the_desk_does_not_quote_refuses_the_whole_batch() {
    let (dir, _, server, keys) = desk_server().await;
    let treasury = keys.treasuries[0].instrument_id.as_str().to_owned();
    let refusals = [
        (spread(&treasury, "10"), "NOT_DESK_QUOTED"),
        (
            json!({"instrument_id": BOND, "field": "mid_yield", "level": "0.05"}),
            "WRONG_LEVEL_FIELD",
        ),
        (spread(BOND, "20001"), "LEVEL_OUT_OF_RANGE"),
    ];
    for (refused, code) in refusals {
        let body = json!({"source": DESK, "levels": [spread("BOND-W001", "125"), refused]});
        let (status, reply) = mark(&server, body).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{reply}");
        assert_eq!(reply["rows"][0]["index"], 1);
        assert_eq!(reply["rows"][0]["code"], code);
    }
    for (body, why) in [
        (
            json!({"source": "feed-b", "levels": [spread(BOND, "125")]}),
            "another source",
        ),
        (json!({"source": DESK, "levels": []}), "no level"),
        (
            json!({"source": DESK, "levels": [spread(BOND, "125"), spread(BOND, "126")]}),
            "a bond twice",
        ),
        (
            json!({"source": DESK, "levels": [{"instrument_id": BOND, "field": "mid_spread", "level": 125}]}),
            "a number, not an exact decimal",
        ),
    ] {
        let (status, reply) = mark(&server, body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{why}: {reply}");
    }
    // Nothing was marked.
    assert!(marks(&server).await["levels"]
        .as_array()
        .unwrap()
        .iter()
        .all(|level| level["mark"].is_null()));

    // A feed cannot write the desk's source.
    let mut feed = image(1, "125");
    feed.key = keys.bonds[0].clone();
    let refused = server.post_quotes(vec![feed]).await;
    assert_eq!(refused.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let reply: Value = refused.json().await.unwrap();
    assert_eq!(reply["rows"][0]["code"], "DESK_LEVEL_SOURCE");
    server.stop().await;
    drop(dir);
}

#[tokio::test]
async fn startup_refuses_a_desk_source_no_bond_reads_a_level_from() {
    // The feed's source carries prices, and a source the plan never names carries nothing.
    for source in ["feed-a", "nobody"] {
        let (_dir, _, mut config, _) = level_live_setup_from(1, Some(DESK)).await;
        config.desk_level_source = Some(source.into());
        let refused = convex_server::compose(config).await;
        assert!(
            matches!(
                refused,
                Err(convex_server::StartupError::Composition {
                    stage: "desk_level_source",
                    ..
                })
            ),
            "{source}"
        );
    }
    // A server without a Live runtime takes no desk levels.
    let (_dir, database, _) = live_setup().await;
    let mut config = live_server::config(convex_server::ServerProfile::Demo, &database, None);
    config.desk_level_source = Some(DESK.into());
    assert!(matches!(
        convex_server::compose(config).await,
        Err(convex_server::StartupError::Configuration(
            convex_server::ConfigError::Unsupported {
                field: "desk_level_source",
                ..
            }
        ))
    ));
}
