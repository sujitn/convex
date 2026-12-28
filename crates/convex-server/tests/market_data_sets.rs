//! Frozen market data sets over a Live server: a book's close freezes and pins the desk's
//! set, a later freeze replaces it without changing it, a control set copies it, and a curve
//! group builds from it, a EUR curve under USD collateral, an inflation curve and one whose
//! swap observes the day's own term rate among them.
//! Who may freeze and sign off is covered with the overrides.
#[path = "support/cross_currency_resources.rs"]
mod cross_currency_resources;
#[path = "../../convex-ports/tests/support/inflation_resources.rs"]
mod inflation_resources;
#[path = "support/live_server.rs"]
mod live_server;
#[path = "../../convex-engine/tests/support/runtime_setup.rs"]
mod support;
#[path = "support/term_rate_resources.rs"]
mod term_rate_resources;

use convex_mcp::server::ConvexMcpServer;
use convex_mcp::server_tools::{CurveDefinitionParams, MarketDataSetParams, ServerClient};
use cross_currency_resources::{
    eur_under_usd_resources, linked_eur_under_usd_resources, quotes_with_spot, EUR_UNDER_USD,
    LINKED_GROUPS,
};
use inflation_resources::{cpi_level, cpi_resources, usny, CPI_5Y, CPI_CURVE, CPI_GROUP};
use live_server::{
    images, level_live_setup_from, master_change as change, LevelKeys, Running, OVERRIDE_SET,
};
use reqwest::{Method, StatusCode};
use rmcp::handler::server::wrapper::Parameters;
use serde_json::{json, Value};
use std::time::Duration;
use term_rate_resources::{published_rate, term_rate_resources, QUOTES};

const DESK: &str = "desk";
const BOND: &str = "BOND-001";
const CONTROL: &str = "IPV";
const FREEZE: &str = "/api/v1/market/sets/freeze";
const SIGN_OFF: &str = "/api/v1/market/sets/sign-off";
const TWO_YEAR: &str = "curve_value:D.GOV/zero_rate:t2";
const FIVE_YEAR: &str = "curve_value:D.GOV/zero_rate:t5";
const TEN_YEAR: &str = "curve_value:D.GOV/zero_rate:t10";

/// A fallback chain of `sources`, which leaves a key missing when each is stale or empty.
fn chain(sources: &[&str]) -> Value {
    json!({"sources": sources, "when_exhausted": "leave_missing"})
}

/// Version `expected_version + 1` of the desk's set, reading through `observations`.
fn desk_set(expected_version: u64, observations: Value) -> Value {
    let mut set = set_resources().pop().unwrap();
    set["expected_version"] = json!(expected_version);
    set["definition"]["definition"]["observations"] = observations;
    set
}

/// The control set, a government curve of three zero rates from `rates-feed` or
/// `backup-feed`, its group, and the desk's set holding what the group reads from
/// `rates-feed`.
fn set_resources() -> Vec<Value> {
    let mut changes = Vec::new();
    for (key, years) in [(TWO_YEAR, "2"), (FIVE_YEAR, "5"), (TEN_YEAR, "10")] {
        changes.push(change(
            None,
            "observable",
            json!({
                "market_data_key": key,
                "kind": {"kind": "curve_value", "curve_id": "D.GOV", "measure": "zero_rate"},
                "schedule": {"kind": "model_time", "years": years},
                "unit": "decimal_rate", "sides": "mid",
            }),
        ));
        for source in ["rates-feed", "backup-feed"] {
            changes.push(change(
                None,
                "source_binding",
                json!({
                    "market_data_key": key, "source": source,
                    "external": {"kind": "provider", "namespace": source, "value": key},
                    "fields": {"mid": "MID"}, "scale": "1",
                }),
            ));
        }
    }
    let node = |label: &str, key: &str, required: bool| {
        json!({
            "label": label, "market_data_key": key, "side": "mid",
            "date_rule": {"kind": "model_time"}, "required": required,
        })
    };
    changes.push(change(
        None,
        "curve_definition",
        json!({
            "curve_id": "D.GOV", "currency": "USD", "form": {"kind": "nodes"},
            "construction": {
                "role": {"kind": "Government", "benchmark_id": "UST"},
                "time_basis": "Act365Fixed",
                "representation": {"ZeroRates": {"compounding": "Continuous"}},
                "interpolation": "Linear", "extrapolation": "None", "calibration": "Direct",
            },
            "nodes": [
                node("2Y", TWO_YEAR, true),
                node("5Y", FIVE_YEAR, true),
                node("10Y", TEN_YEAR, false),
            ],
            "depends_on": [],
        }),
    ));
    changes.push(change(
        None,
        "curve_group",
        json!({"group_id": "USD-GOV", "curves": ["D.GOV"]}),
    ));
    changes.push(change(
        None,
        "market_data_set",
        json!({"set_id": CONTROL, "purpose": "control", "cutoff_utc_seconds": 0}),
    ));
    // A mark expires at the set's next cutoff, so it is half a day from the test.
    let seconds_today = chrono::Utc::now().timestamp().rem_euclid(86_400);
    changes.push(change(
        Some(1),
        "market_data_set",
        json!({
            "set_id": OVERRIDE_SET, "purpose": "desk_close",
            "cutoff_utc_seconds": (seconds_today + 43_200) % 86_400,
            "observations": [{"curve_group_id": "USD-GOV", "fallback": chain(&["rates-feed"])}],
        }),
    ));
    changes
}

struct Desk {
    _dir: tempfile::TempDir,
    server: Running,
    keys: LevelKeys,
}

/// A Live server whose bonds the desk marks, with [`set_resources`] committed, every Treasury
/// priced, the two- and five-year zero rates observed and `BOND` marked at 125 bp.
async fn desk() -> Desk {
    desk_closing_at(None).await
}

/// [`desk`], whose watched books close at `time` UTC when one is named.
async fn desk_closing_at(time: Option<String>) -> Desk {
    let (dir, _, mut config, keys) = level_live_setup_from(2, Some(DESK)).await;
    config.desk_level_source = Some(DESK.into());
    config.books.close_time_utc = time;
    let server = Running::start(config).await;
    let transaction = json!({
        "idempotency_key": "set-resources", "changes": [],
        "master_changes": set_resources(),
    });
    let (status, body) = server
        .send_with(
            Method::POST,
            "/api/v1/reference/transactions",
            "set-resources",
            None,
            Some(&transaction),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let prices = images(&keys.treasuries, 1, "99.25");
    let response = server.post_quotes(prices).await;
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    let desk = Desk {
        _dir: dir,
        server,
        keys,
    };
    desk.server
        .observe(
            "rates-feed",
            1,
            1_000,
            &[(TWO_YEAR, "0.039"), (FIVE_YEAR, "0.041")],
        )
        .await;
    desk.mark("125").await;
    desk
}

impl Desk {
    /// Mark `BOND` at `level` and wait for its Live result to read it.
    async fn mark(&self, level: &str) {
        let body = json!({"source": DESK, "levels": [
            {"instrument_id": BOND, "field": "mid_spread", "level": level},
        ]});
        let path = "/api/v1/market/levels";
        let (status, body) = self.server.send(Method::POST, path, Some(&body)).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        self.server
            .wait_for_result(|record| {
                let is_read = record["result"]["provenance"]["subject"]["instrument_id"] == BOND
                    && record["quote_input"]["observation"]["value"]["value"] == level
                    && record["result"]["results"]["clean_price_mid"]["value"].is_object();
                is_read.then_some(())
            })
            .await;
    }

    async fn post(
        &self,
        path: &str,
        key: &str,
        version: Option<u64>,
        body: Option<&Value>,
    ) -> (StatusCode, Value) {
        self.server
            .send_with(Method::POST, path, key, version, body)
            .await
    }

    /// A book in `currency` holding `BOND`.
    async fn open_book(&self, id: &str, currency: &str) {
        let book = json!({"currency": currency, "positions": [
            {"instrument_id": BOND, "quantity": "100"},
        ]});
        self.server.put(&format!("/api/v1/books/{id}"), &book).await;
    }

    async fn close(&self, id: &str, key: &str) -> (StatusCode, Value) {
        let path = format!("/api/v1/books/{id}/close");
        self.post(&path, key, None, None).await
    }

    /// The pinned set and its values.
    async fn set(&self, pin: &Value) -> Value {
        let path = format!("/api/v1/market/sets?{}", query(pin));
        let (status, body) = self.server.send(Method::GET, &path, None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    }

    /// The government curve group built from the pinned set.
    async fn curves(&self, pin: &Value) -> (StatusCode, Value) {
        self.group_curves(pin, "USD-GOV").await
    }

    /// Curve group `group_id` built from the pinned set.
    async fn group_curves(&self, pin: &Value, group_id: &str) -> (StatusCode, Value) {
        let path = format!(
            "/api/v1/market/sets/curves?{}&curve_group_id={group_id}",
            query(pin)
        );
        self.server.send(Method::GET, &path, None).await
    }

    async fn freeze(&self, key: &str, body: Value) -> Value {
        let (status, record) = self.post(FREEZE, key, None, Some(&body)).await;
        assert!(status.is_success(), "{status} {record}");
        record
    }
}

/// The pin of the version a freeze or a sign-off answered with.
fn pin(record: &Value) -> Value {
    let set = &record["definition"]["definition"];
    json!({
        "set_id": set["set_id"], "business_date": set["business_date"],
        "version": record["version"],
    })
}

/// The query naming the version `pin` pins.
fn query(pin: &Value) -> String {
    format!(
        "set_id={}&business_date={}&version={}",
        pin["set_id"].as_str().unwrap(),
        pin["business_date"].as_str().unwrap(),
        pin["version"],
    )
}

fn level(set: &Value, instrument_id: &str) -> Value {
    set["values"]["levels"][instrument_id]["quote"]["observation"]["value"]["value"].clone()
}

#[tokio::test]
async fn a_close_freezes_and_pins_the_desks_set() {
    let desk = desk().await;
    desk.open_book("BOOK", "USD").await;
    let (status, close) = desk.close("BOOK", "close-1").await;
    assert_eq!(status, StatusCode::CREATED, "{close}");
    let pinned = close["market_data_set"].clone();
    assert_eq!(pinned["set_id"], OVERRIDE_SET, "{close}");
    assert_eq!(pinned["business_date"], close["close_date"]);

    // Every level the close read can be read back, with the mark it came from.
    let set = desk.set(&pinned).await;
    assert_eq!(level(&set, BOND), "125", "{set}");
    let marked = &set["values"]["levels"][BOND]["quote"]["market_override"];
    assert_eq!(marked["set_id"], OVERRIDE_SET, "{set}");
    let treasury = desk.keys.treasuries[0].instrument_id.as_str();
    assert_eq!(level(&set, treasury), "99.25", "{set}");
    let observed = &set["values"]["observations"];
    assert_eq!(observed[FIVE_YEAR]["mid"], "0.041", "{set}");
    assert_eq!(set["values"]["missing"], json!([TEN_YEAR]), "{set}");

    // A later freeze is a new version, and the close's own does not change.
    desk.mark("130").await;
    let later = desk.freeze("later", json!({"set_id": OVERRIDE_SET})).await;
    assert!(later["version"].as_u64() > pinned["version"].as_u64());
    assert_eq!(level(&desk.set(&pin(&later)).await, BOND), "130");
    assert_eq!(desk.set(&pinned).await, set);

    // A frozen set is written only by its own routes.
    let direct = json!({"idempotency_key": "direct", "changes": [], "master_changes": [
        {"expected_version": later["version"], "definition": later["definition"]},
    ]});
    let path = "/api/v1/reference/transactions";
    let (status, body) = desk.post(path, "direct", None, Some(&direct)).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["code"], "APPROVAL_ROUTE_REQUIRED");
    desk.server.stop().await;
}

#[tokio::test]
async fn a_signed_off_set_is_corrected_by_a_later_version() {
    let desk = desk().await;
    let request = json!({"set_id": OVERRIDE_SET});
    let first = desk.freeze("first", request.clone()).await;
    assert_eq!(desk.freeze("first", request.clone()).await, first);
    // Nothing has moved since, so there is nothing new to freeze.
    assert_eq!(desk.freeze("same", request.clone()).await, first);

    let dated = json!({
        "set_id": OVERRIDE_SET,
        "business_date": first["definition"]["definition"]["business_date"],
    });
    let (status, signed) = desk.post(SIGN_OFF, "sign", Some(1), Some(&dated)).await;
    assert_eq!(status, StatusCode::OK, "{signed}");
    assert_eq!(signed["version"], 2);
    let retried = desk.post(SIGN_OFF, "sign", Some(1), Some(&dated)).await;
    assert_eq!(retried, (status, signed.clone()));
    let (status, body) = desk.post(SIGN_OFF, "again", Some(2), Some(&dated)).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["code"], "SET_SIGNED_OFF");
    assert_eq!(desk.freeze("unmoved", request.clone()).await, signed);

    // A close that values nothing is refused, and leaves the date's set as it was.
    desk.open_book("EMPTY", "EUR").await;
    desk.mark("130").await;
    let (status, body) = desk.close("EMPTY", "unvalued").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["code"], "BOOK_CLOSE_UNVALUED");
    let (_, current) = desk
        .server
        .send(
            Method::GET,
            &format!(
                "/api/v1/market/sets?set_id={OVERRIDE_SET}&business_date={}",
                dated["business_date"].as_str().unwrap()
            ),
            None,
        )
        .await;
    assert_eq!(current["record"], signed, "{current}");

    let correction = desk.freeze("correction", request).await;
    let held = &correction["definition"]["definition"];
    let dated = pin(&correction);
    let (status, signed) = desk
        .post(
            SIGN_OFF,
            "sign-correction",
            Some(3),
            Some(&json!({"set_id": dated["set_id"], "business_date": dated["business_date"]})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{signed}");
    assert_eq!(
        (&correction["version"], &held["corrects"]),
        (&json!(3), &json!(2))
    );
    assert!(held.get("signed_off_by").is_none(), "{correction}");

    // A close that is taken freezes again, and its set needs its own sign-off.
    desk.mark("135").await;
    desk.open_book("BOOK", "USD").await;
    let (status, close) = desk.close("BOOK", "close").await;
    assert_eq!(status, StatusCode::CREATED, "{close}");
    let pinned = desk.set(&close["market_data_set"]).await;
    assert_eq!(pinned["record"]["version"], 5, "{pinned}");
    let held = &pinned["record"]["definition"]["definition"];
    assert_eq!(held["corrects"], 4, "{pinned}");
    assert!(held.get("signed_off_by").is_none(), "{pinned}");
    desk.server.stop().await;
}

#[tokio::test]
async fn a_control_set_copies_the_desks_close_with_its_own_levels() {
    let desk = desk().await;
    let close = desk.freeze("close", json!({"set_id": OVERRIDE_SET})).await;
    let treasury = desk.keys.treasuries[0].instrument_id.as_str();
    let expires_at = chrono::Utc::now() + chrono::Duration::hours(1);
    let expires_at = expires_at.to_rfc3339_opts(chrono::SecondsFormat::Micros, true);
    let challenge = |target: Value, value: Value| {
        json!({
            "set_id": CONTROL, "target": target, "value": value,
            "reason": "stale_source", "expires_at": expires_at,
        })
    };
    let bond = challenge(
        json!({"kind": "bond_level", "instrument_id": treasury}),
        json!({"value": "98.5", "unit": "price_per100"}),
    );
    let rate = challenge(
        json!({"kind": "observation", "market_data_key": FIVE_YEAR}),
        json!({"value": "0.0455", "unit": "decimal_rate"}),
    );
    for (key, body) in [("bond", &bond), ("rate", &rate)] {
        let path = "/api/v1/market/overrides";
        let (status, reply) = desk
            .server
            .send_with(Method::PUT, path, key, None, Some(body))
            .await;
        assert!(status.is_success(), "{key}: {status} {reply}");
    }

    let copied = pin(&close);
    let request = json!({"set_id": CONTROL, "copy_of": copied});
    let control = desk.freeze("control", request).await;
    let held = &control["definition"]["definition"];
    assert_eq!(held["copied_from"], copied, "{control}");
    let original = &close["definition"]["definition"];
    assert_eq!(held["business_date"], original["business_date"]);
    let set = desk.set(&pin(&control)).await;
    assert_eq!(level(&set, treasury), "98.5", "{set}");
    assert_eq!(level(&set, BOND), "125", "{set}");
    // The controllers set these after the close, and its curves read them all the same.
    let (status, built) = desk.curves(&pin(&control)).await;
    assert_eq!(status, StatusCode::OK, "{built}");
    assert!(built.to_string().contains("0.0455"), "{built}");

    for (key, body) in [
        ("no-original", json!({"set_id": CONTROL})),
        (
            "desk-copy",
            json!({"set_id": OVERRIDE_SET, "copy_of": copied}),
        ),
    ] {
        let (status, reply) = desk.post(FREEZE, key, None, Some(&body)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{key}: {reply}");
    }
    desk.server.stop().await;
}

#[tokio::test]
async fn a_curve_group_builds_the_same_from_one_frozen_version() {
    let desk = desk().await;
    let close = desk.freeze("close", json!({"set_id": OVERRIDE_SET})).await;
    let (status, built) = desk.curves(&pin(&close)).await;
    assert_eq!(status, StatusCode::OK, "{built}");
    assert_eq!(built["recipes"].as_array().unwrap().len(), 1, "{built}");
    // The admin app reads a direct group's built pillars from these fields.
    let recipe = &built["recipes"][0];
    assert_eq!(
        (&recipe["curve_id"], &recipe["quality"]),
        (&json!("D.GOV"), &json!("Valid"))
    );
    let nodes = recipe["recipe"]["source"]["Nodes"].as_array().unwrap();
    assert!(nodes
        .iter()
        .all(|node| node["pillar"].is_object() && node["quote"]["value"].is_number()));
    assert_eq!(built["calibrations"], json!([]), "{built}");
    assert!(built.to_string().contains("0.041"), "{built}");
    // The five-year node's definition gains a spread. The frozen version is built as it was,
    // and a set frozen from now on reads the new definition.
    let mut resources = set_resources();
    let changed = resources
        .iter_mut()
        .find(|change| change["definition"]["kind"] == "curve_definition")
        .unwrap();
    changed["expected_version"] = json!(1);
    changed["definition"]["definition"]["nodes"][1]["declared_spread"] = json!("0.01");
    desk.server.commit("redefined", vec![changed.clone()]).await;
    assert_eq!(desk.curves(&pin(&close)).await, (status, built.clone()));
    desk.mark("130").await;
    let later = desk.freeze("later", json!({"set_id": OVERRIDE_SET})).await;
    let (status, rebuilt) = desk.curves(&pin(&later)).await;
    assert_eq!(status, StatusCode::OK, "{rebuilt}");
    assert!(rebuilt.to_string().contains("0.051"), "{rebuilt}");
    desk.server.stop().await;
}

/// A EUR curve under USD collateral is built from a frozen desk close: the capture holds the
/// EURUSD spot it was fitted from, and its FX forwards and basis swaps reprice.
#[tokio::test]
async fn a_eur_curve_under_usd_collateral_builds_from_a_frozen_set() {
    let desk = desk().await;
    let mut resources = eur_under_usd_resources("rates-feed", "EURUSD", "D.OIS");
    resources.push(desk_set(
        2,
        json!([
            {"curve_group_id": "USD-GOV", "fallback": chain(&["rates-feed"])},
            {"curve_group_id": "EURUSD", "fallback": chain(&["rates-feed"])},
        ]),
    ));
    desk.server.commit("cross-currency-curves", resources).await;
    desk.server
        .observe_in_units("rates-feed", 2, 1_000, &quotes_with_spot("1.10"))
        .await;
    let close = desk.freeze("close", json!({"set_id": OVERRIDE_SET})).await;
    let (status, built) = desk.group_curves(&pin(&close), "EURUSD").await;
    assert_eq!(status, StatusCode::OK, "{built}");
    let recipe = built["calibrations"][0]["inputs"]["calibration"]["rates"]
        .as_array()
        .unwrap()
        .iter()
        .find(|input| input["recipe"]["curve"]["key"]["id"] == EUR_UNDER_USD)
        .map(|input| input["recipe"].clone())
        .unwrap_or_else(|| panic!("{built}"));
    assert_eq!(
        recipe["fx_spot"],
        json!({"base": "EUR", "quote": "USD", "rate": 1.1})
    );
    let fit = built["calibrations"][0]["expected"]["calibrations"]
        .as_array()
        .unwrap()
        .iter()
        .find(|fit| fit["curve"]["diagnostics"]["curve"]["id"] == EUR_UNDER_USD)
        .unwrap();
    let quotes = fit["curve"]["diagnostics"]["quotes"].as_array().unwrap();
    assert_eq!(quotes.len(), 4, "{fit}");
    assert!(quotes
        .iter()
        .all(|quote| quote["residual"].as_f64().unwrap().abs() <= 1e-7));
    // The build repeats from the frozen version.
    assert_eq!(
        desk.group_curves(&pin(&close), "EURUSD").await,
        (status, built)
    );
    desk.server.stop().await;
}

/// A group on two others builds from a frozen set with both, dependencies first, each its own
/// capture. A set is refused at its commit where it selects the group without them.
#[tokio::test]
async fn a_linked_group_builds_from_a_frozen_set_with_the_groups_beneath_it() {
    let desk = desk().await;
    let mut resources = linked_eur_under_usd_resources("rates-feed", "D.OIS");
    let selected = |groups: &[&str]| {
        let groups = groups.iter().chain([&"USD-GOV"]);
        let selected: Vec<Value> = groups
            .map(|id| json!({"curve_group_id": id, "fallback": chain(&["rates-feed"])}))
            .collect();
        desk_set(2, json!(selected))
    };
    let [usd, eur, under_usd] = LINKED_GROUPS;
    let mut without_eur = resources.clone();
    without_eur.push(selected(&[usd, under_usd]));
    let (status, refused) = desk.server.try_commit("without-eur", without_eur).await;
    assert!(!status.is_success());
    let reason = "a market data set selects every group its curve groups depend on";
    assert!(refused.to_string().contains(reason), "{refused}");

    resources.push(selected(&LINKED_GROUPS));
    desk.server.commit("linked-curves", resources).await;
    desk.server
        .observe_in_units("rates-feed", 2, 1_000, &quotes_with_spot("1.10"))
        .await;
    let close = desk.freeze("close", json!({"set_id": OVERRIDE_SET})).await;
    let captured = |built: &Value| -> Vec<String> {
        let captures = built["calibrations"].as_array().unwrap().iter();
        captures
            .map(|capture| capture["graph_id"].as_str().unwrap().to_owned())
            .collect()
    };
    let (status, built) = desk.group_curves(&pin(&close), under_usd).await;
    assert_eq!(status, StatusCode::OK, "{built}");
    assert_eq!(captured(&built), [usd, eur, under_usd]);
    let read: Vec<_> = built["calibrations"][2]["upstream_curves"]
        .as_array()
        .unwrap()
        .iter()
        .map(|read| read["curve_id"].as_str().unwrap())
        .collect();
    assert_eq!(read, ["D.OIS", "P.ESTR", "P.SOFR"]);
    // One beneath builds alone, to the same capture.
    let (_, alone) = desk.group_curves(&pin(&close), usd).await;
    assert_eq!(alone["calibrations"], json!([built["calibrations"][0]]));
    desk.server.stop().await;
}

/// An inflation curve read from a frozen set holds its index's levels as published when the
/// set was frozen, and projects the later months its swap fixes. A level corrected since is
/// read by the next set frozen, and not by this one. It is read by the group that defines it,
/// and not by one built on that group.
#[tokio::test]
async fn a_frozen_sets_inflation_curve_reads_its_levels_by_month() {
    use convex_core::{ids::YearMonth, types::Date};
    let desk = desk().await;
    // The last six months' levels, each published as the next month starts.
    let this_month = YearMonth::of(Date::from(chrono::Utc::now().date_naive()));
    let month = |ago: i64| this_month.plus_months(-ago);
    let publish = |ago: i64, level: &str| {
        let published = format!("{}-01T00:00:00Z", month(ago - 1));
        cpi_level(month(ago).year, month(ago).month, level, &published)
    };
    let mut resources = vec![usny()];
    resources.extend(cpi_resources("rates-feed", "monthly"));
    resources.extend((1..=6).map(|ago| publish(ago, &format!("{}", 330 - ago))));
    resources.push(desk_set(
        2,
        json!([
            {"curve_group_id": "USD-GOV", "fallback": chain(&["rates-feed"])},
            {"curve_group_id": CPI_GROUP, "fallback": chain(&["rates-feed"])},
        ]),
    ));
    desk.server.commit("cpi", resources).await;
    desk.server
        .observe("rates-feed", 2, 1_000, &[(CPI_5Y, "0.025")])
        .await;
    let close = desk.freeze("close", json!({"set_id": OVERRIDE_SET})).await;
    let levels_of = |close: &Value, group_id: &str, curve_id: &str| {
        let path = format!(
            "/api/v1/market/sets/index-levels?{}&curve_group_id={group_id}&curve_id={curve_id}",
            query(&pin(close))
        );
        let desk = &desk;
        async move { desk.server.send(Method::GET, &path, None).await }
    };
    let index_levels = |close: &Value, curve_id: &str| levels_of(close, CPI_GROUP, curve_id);
    let (status, curve) = index_levels(&close, CPI_CURVE).await;
    assert_eq!(status, StatusCode::OK, "{curve}");
    assert_eq!(curve["index_id"], "US.CPI");
    assert_eq!(curve["curve_id"], CPI_CURVE);

    // The swap starts at spot, which near a month's end is in the next month.
    let (status, built) = desk.group_curves(&pin(&close), CPI_GROUP).await;
    assert_eq!(status, StatusCode::OK, "{built}");
    let swap = &built["recipes"][0]["recipe"]["source"]["ZeroCouponInflationSwaps"]["swaps"][0];
    let start = Date::parse(swap["start_date"].as_str().unwrap()).unwrap();
    let base_month = YearMonth::of(start).plus_months(-3);
    // Its levels as of `close`: the base month's as published, and the node's.
    let base_and_node = |curve: &Value| {
        let levels = curve["levels"].as_array().unwrap();
        let level_of = |month: YearMonth| {
            let found = levels
                .iter()
                .find(|level| level["month"] == json!(month))
                .unwrap_or_else(|| panic!("no level for {month}: {curve}"));
            let status = found["status"].as_str().unwrap().to_owned();
            (found["level"].as_f64().unwrap(), status)
        };
        assert_eq!(
            levels.last().unwrap()["month"],
            json!(base_month.plus_months(60))
        );
        (level_of(base_month), level_of(base_month.plus_months(60)))
    };
    let check = |curve: &Value, base_level: f64, rate: f64| {
        let ((base, published), (node, projected)) = base_and_node(curve);
        assert_eq!((base, published.as_str()), (base_level, "published"));
        assert_eq!(projected, "projected");
        let expected = base * (1.0 + rate).powi(5);
        assert!((node / expected - 1.0).abs() < 1e-10, "{node} {expected}");
    };
    let base_ago = this_month.months_since(base_month);
    let base_level = (330 - base_ago) as f64;
    check(&curve, base_level, 0.025);

    // The base month's level is corrected, from its own publication.
    let mut correction = publish(base_ago, "331.5");
    correction["expected_version"] = json!(1);
    desk.server.commit("cpi-corrected", vec![correction]).await;
    assert_eq!(index_levels(&close, CPI_CURVE).await, (status, curve));
    desk.server
        .observe("rates-feed", 3, 1_000, &[(CPI_5Y, "0.026")])
        .await;
    let later = desk.freeze("later", json!({"set_id": OVERRIDE_SET})).await;
    let (status, curve) = index_levels(&later, CPI_CURVE).await;
    assert_eq!(status, StatusCode::OK, "{curve}");
    check(&curve, 331.5, 0.026);

    let (status, body) = index_levels(&close, "D.GOV").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["code"], "NOT_AN_INFLATION_CURVE");

    // The government group defines the curve too, and another group is built on it.
    let beneath = json!({"group_id": "USD-GOV", "curves": ["D.GOV", CPI_CURVE]});
    let mut view = set_resources()
        .into_iter()
        .find(|change| change["definition"]["kind"] == "curve_definition")
        .unwrap();
    let definition = &mut view["definition"]["definition"];
    definition["curve_id"] = json!("D.VIEW");
    definition["form"] = json!({"kind": "discount_equivalent", "base": "D.GOV"});
    definition["construction"]["representation"] = json!("DiscountFactors");
    definition["nodes"] = json!([]);
    definition["depends_on"] = json!(["D.GOV"]);
    let above = json!({"group_id": "ABOVE", "curves": ["D.VIEW"], "depends_on": ["USD-GOV"]});
    let resources = vec![
        change(Some(1), "curve_group", beneath),
        view,
        change(None, "curve_group", above),
        desk_set(
            3,
            json!([
                {"curve_group_id": "USD-GOV", "fallback": chain(&["rates-feed"])},
                {"curve_group_id": "ABOVE", "fallback": chain(&["rates-feed"])},
            ]),
        ),
    ];
    desk.server.commit("a-group-on-it", resources).await;
    desk.server
        .observe("rates-feed", 4, 1_000, &[(CPI_5Y, "0.027")])
        .await;
    let linked = desk.freeze("linked", json!({"set_id": OVERRIDE_SET})).await;
    let (status, built) = desk.group_curves(&pin(&linked), "ABOVE").await;
    assert_eq!(status, StatusCode::OK, "{built}");
    let recipes = built["recipes"].as_array().unwrap().iter();
    let curve_ids: Vec<_> = recipes.map(|record| record["curve_id"].clone()).collect();
    assert!(curve_ids.contains(&json!(CPI_CURVE)), "{curve_ids:?}");
    let (status, curve) = levels_of(&linked, "USD-GOV", CPI_CURVE).await;
    assert_eq!(status, StatusCode::OK, "{curve}");
    check(&curve, 331.5, 0.027);
    let (status, body) = levels_of(&linked, "ABOVE", CPI_CURVE).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["code"], "NOT_AN_INFLATION_CURVE");
    desk.server.stop().await;
}

/// A curve read from a frozen set projects the day's own term rate where its fixing was not
/// held when the set was frozen, and is indicative. A fixing published since changes no build
/// of that set, and the next set frozen reads it.
#[tokio::test]
async fn a_frozen_sets_curve_reads_the_fixings_held_when_it_was_frozen() {
    let desk = desk().await;
    let mut resources = term_rate_resources("rates-feed", "USD-TERM", "D.OIS");
    resources.push(desk_set(
        2,
        json!([
            {"curve_group_id": "USD-GOV", "fallback": chain(&["rates-feed"])},
            {"curve_group_id": "USD-TERM", "fallback": chain(&["rates-feed"])},
        ]),
    ));
    desk.server.commit("term-rate-curves", resources).await;
    desk.server.observe("rates-feed", 2, 1_000, &QUOTES).await;
    let close = desk.freeze("close", json!({"set_id": OVERRIDE_SET})).await;
    let (status, projected) = desk.group_curves(&pin(&close), "USD-TERM").await;
    assert_eq!(status, StatusCode::OK, "{projected}");
    let quality_and_fixings = |built: &Value| {
        let capture = &built["calibrations"][0];
        let inputs = capture["input_versions"].as_array().unwrap();
        let fixings = inputs.iter().filter(|input| input["kind"] == "fixing");
        let named: Vec<_> = fixings.map(|input| input["id"].clone()).collect();
        (capture["quality"].clone(), named)
    };
    assert_eq!(
        quality_and_fixings(&projected),
        (json!("Indicative"), vec![])
    );

    let date = pin(&close)["business_date"].as_str().unwrap().to_owned();
    let path = "/api/v1/analytics/fixings";
    let published = published_rate(&date);
    let (status, body) = desk.post(path, "fixing", None, Some(&published)).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    assert_eq!(
        desk.group_curves(&pin(&close), "USD-TERM").await,
        (StatusCode::OK, projected)
    );

    desk.mark("130").await;
    let later = desk.freeze("later", json!({"set_id": OVERRIDE_SET})).await;
    let (status, read) = desk.group_curves(&pin(&later), "USD-TERM").await;
    assert_eq!(status, StatusCode::OK, "{read}");
    let fixing = json!(format!("USD.TERM3M/{date}/official-fixings"));
    assert_eq!(quality_and_fixings(&read), (json!("Valid"), vec![fixing]));
    desk.server.stop().await;
}

/// A key is read from the first source in its chain holding a value its rule does not make
/// stale. With none, the chain leaves it missing or takes the first stale value.
#[tokio::test]
async fn a_stale_source_falls_back_to_the_next_in_its_chain() {
    let desk = desk().await;
    desk.server
        .observe("backup-feed", 1, 10, &[(TWO_YEAR, "0.040")])
        .await;
    let rule = change(
        None,
        "market_data_rule",
        json!({"selector": {"source": "rates-feed"}, "max_age_ms": 500}),
    );
    let sources = ["rates-feed", "backup-feed"];
    let chained = json!([{"curve_group_id": "USD-GOV", "fallback": chain(&sources)}]);
    desk.server
        .commit("fallback", vec![rule, desk_set(2, chained)])
        .await;
    let close = desk.freeze("close", json!({"set_id": OVERRIDE_SET})).await;
    let set = desk.set(&pin(&close)).await;
    let observations = &set["values"]["observations"];
    // `rates-feed` is a second old, past its rule's limit.
    assert_eq!(observations[TWO_YEAR]["source"], "backup-feed", "{set}");
    assert_eq!(observations[TWO_YEAR]["mid"], "0.040");
    assert_eq!(observations[TWO_YEAR]["quality"], "Valid");
    assert!(observations.get(FIVE_YEAR).is_none(), "{set}");
    assert_eq!(set["values"]["missing"], json!([TEN_YEAR, FIVE_YEAR]));

    let taking_stale = json!([{"curve_group_id": "USD-GOV", "fallback":
        {"sources": sources, "when_exhausted": "take_stale"}}]);
    desk.server
        .commit("take-stale", vec![desk_set(3, taking_stale)])
        .await;
    let later = desk.freeze("later", json!({"set_id": OVERRIDE_SET})).await;
    let set = desk.set(&pin(&later)).await;
    let observations = &set["values"]["observations"];
    assert_eq!(observations[TWO_YEAR]["source"], "backup-feed", "{set}");
    assert_eq!(observations[FIVE_YEAR]["source"], "rates-feed", "{set}");
    assert_eq!(observations[FIVE_YEAR]["quality"], "Stale");
    assert_eq!(set["values"]["missing"], json!([TEN_YEAR]));
    desk.server.stop().await;
}

/// One key has one value, so a key two groups select through different chains has none.
#[tokio::test]
async fn a_key_selected_through_two_chains_is_missing() {
    let desk = desk().await;
    let set = desk_set(
        2,
        json!([
            {"curve_group_id": "USD-GOV", "fallback": chain(&["rates-feed"])},
            {"curve_group_id": "USD-ALT", "fallback": chain(&["rates-feed", "backup-feed"])},
        ]),
    );
    let group = json!({"group_id": "USD-ALT", "curves": ["D.GOV"]});
    desk.server
        .commit("two-chains", vec![change(None, "curve_group", group), set])
        .await;
    let close = desk.freeze("close", json!({"set_id": OVERRIDE_SET})).await;
    let set = desk.set(&pin(&close)).await;
    assert_eq!(set["values"]["observations"], json!({}), "{set}");
    assert_eq!(set["values"]["missing"].as_array().unwrap().len(), 3);
    let (status, body) = desk.curves(&pin(&close)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["code"], "SET_CURVES_NOT_BUILT");
    desk.server.stop().await;
}

/// The schedule's closes value one reading of the Live results, so they pin one version. The
/// server reads the wall clock, as in the book close suite, so a weekend checks nothing.
#[tokio::test]
async fn the_schedules_closes_pin_one_version() {
    use chrono::{Datelike, Weekday};
    let due = chrono::Utc::now() + chrono::TimeDelta::seconds(15);
    if matches!(due.weekday(), Weekday::Sat | Weekday::Sun) {
        eprintln!("no close is due on a weekend");
        return;
    }
    let desk = desk_closing_at(Some(due.format("%H:%M:%S").to_string())).await;
    let limits = json!({"limits": [
        {"limit_id": "net", "measure": {"kind": "market_value"}, "upper": "1"},
    ]});
    let books = ["FIRST", "SECOND"];
    for id in books {
        desk.open_book(id, "USD").await;
        let path = format!("/api/v1/books/{id}/limits");
        desk.server.put(&path, &limits).await;
    }
    if chrono::Utc::now() >= due {
        eprintln!("setting the books up outlasted the schedule's time; nothing to check");
        return;
    }
    let mut pins = Vec::new();
    for id in books {
        let path = format!("/api/v1/books/{id}/close");
        let close = tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                let (status, close) = desk.server.send(Method::GET, &path, None).await;
                if status == StatusCode::OK {
                    return close;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .unwrap();
        pins.push(close["market_data_set"].clone());
    }
    assert_eq!(pins[0], pins[1]);
    let set = desk.set(&pins[0]).await;
    let record = &set["record"]["definition"]["definition"];
    assert!(record.get("frozen_by").is_none(), "{set}");
    desk.server.stop().await;
}

/// A close that freezes a set of 1,000 marked bonds, its book holding one of them.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "measurement"]
async fn close_time_with_a_frozen_set() {
    let (dir, _, mut config, keys) = level_live_setup_from(1_000, Some(DESK)).await;
    config.desk_level_source = Some(DESK.into());
    let server = Running::start(config).await;
    let prices = images(&keys.treasuries, 1, "99.25");
    server.post_quotes(prices).await;
    for batch in keys.bonds.chunks(250) {
        let levels: Vec<Value> = batch
            .iter()
            .map(|key| {
                json!({"instrument_id": key.instrument_id.as_str(), "field": "mid_spread", "level": "125"})
            })
            .collect();
        let body = json!({"source": DESK, "levels": levels});
        let path = "/api/v1/market/levels";
        let (status, reply) = server.send(Method::POST, path, Some(&body)).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    }
    tokio::time::timeout(Duration::from_secs(60), server.wait_ready())
        .await
        .unwrap();
    let desk = Desk {
        _dir: dir,
        server,
        keys,
    };
    let mut times = Vec::new();
    let mut frozen = Value::Null;
    for n in 0..20 {
        let id = format!("BOOK-{n:02}");
        desk.open_book(&id, "USD").await;
        let started = std::time::Instant::now();
        let (status, close) = desk.close(&id, &format!("close-{n}")).await;
        times.push(started.elapsed());
        assert_eq!(status, StatusCode::CREATED, "{close}");
        frozen = close["market_data_set"].clone();
        // The next close has another level to freeze, so it writes another image.
        desk.mark(&format!("{}", 130 + n)).await;
    }
    times.sort();
    let set = desk.set(&frozen).await;
    println!(
        "close with a frozen set of {} bonds: median {:?}, worst {:?}; image {} KiB as JSON",
        set["values"]["levels"].as_object().unwrap().len(),
        times[times.len() / 2],
        times[times.len() - 1],
        serde_json::to_vec(&set["values"]).unwrap().len() / 1024,
    );
    desk.server.stop().await;
}

/// What an agent reads through the MCP server tools: a curve's definition and its group, a
/// set's definition, and a frozen set's counts with the values it asks for, as frozen.
#[tokio::test]
async fn an_agent_reads_definitions_and_a_frozen_set_through_the_mcp_tools() {
    let desk = desk().await;
    let close = desk.freeze("close", json!({"set_id": OVERRIDE_SET})).await;
    let agent =
        ConvexMcpServer::with_server_client(ServerClient::new(&desk.server.base, None).unwrap());

    let read = |curve_id: Option<&str>, curve_group_id: Option<&str>| CurveDefinitionParams {
        curve_id: curve_id.map(Into::into),
        curve_group_id: curve_group_id.map(Into::into),
        version: None,
    };
    let curve = agent
        .curve_definition(Parameters(read(Some("D.GOV"), None)))
        .await
        .unwrap()
        .into_typed::<Value>()
        .unwrap();
    assert_eq!(
        curve["key"],
        json!({"kind": "curve_definition", "id": "D.GOV"})
    );
    assert_eq!(
        curve["definition"]["definition"]["nodes"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
    let group = agent
        .curve_definition(Parameters(read(None, Some("USD-GOV"))))
        .await
        .unwrap()
        .into_typed::<Value>()
        .unwrap();
    assert_eq!(
        group["definition"]["definition"]["curves"],
        json!(["D.GOV"])
    );
    for (curve_id, curve_group_id) in [(None, None), (Some("D.GOV"), Some("USD-GOV"))] {
        let refused = agent
            .curve_definition(Parameters(read(curve_id, curve_group_id)))
            .await
            .unwrap_err();
        assert_eq!(refused.code, rmcp::model::ErrorCode::INVALID_PARAMS);
    }
    let missing = agent
        .curve_definition(Parameters(read(Some("D.NONE"), None)))
        .await
        .unwrap_err();
    assert_eq!(missing.data.unwrap()["status"], 404);

    let set_definition = MarketDataSetParams {
        set_id: OVERRIDE_SET.into(),
        business_date: None,
        version: None,
        market_data_keys: vec![],
        instrument_ids: vec![],
    };
    let definition = agent
        .market_data_set(Parameters(set_definition.clone()))
        .await
        .unwrap()
        .into_typed::<Value>()
        .unwrap();
    assert_eq!(
        definition["definition"]["definition"]["purpose"],
        "desk_close"
    );

    let pinned = pin(&close);
    let frozen_set = MarketDataSetParams {
        business_date: Some(pinned["business_date"].as_str().unwrap().into()),
        version: close["version"].as_u64(),
        market_data_keys: vec![TWO_YEAR.into(), TEN_YEAR.into()],
        instrument_ids: vec![BOND.into()],
        ..set_definition
    };
    let summary = agent
        .market_data_set(Parameters(frozen_set))
        .await
        .unwrap()
        .into_typed::<Value>()
        .unwrap();
    let frozen = desk.set(&pinned).await;
    assert_eq!(summary["record"], frozen["record"]);
    let observations = frozen["values"]["observations"].as_object().unwrap();
    assert_eq!(summary["counts"]["observations"], observations.len());
    assert_eq!(summary["observations"][TWO_YEAR], observations[TWO_YEAR]);
    assert_eq!(summary["levels"][BOND], frozen["values"]["levels"][BOND]);
    // The ten-year rate was never observed, so the set holds no value for it.
    assert_eq!(summary["not_in_image"], json!([TEN_YEAR]));
    assert_eq!(summary["missing_keys"], frozen["values"]["missing"]);
}
