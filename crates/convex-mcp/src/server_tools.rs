//! Tools that read market data definitions and sets, and propose overrides, through a Convex
//! server's `/api/v1` routes, under the identity of the token the process was started with.
//!
//! The server stays the one validator and the one authority. An override is only ever
//! proposed, through the route that never commits, and no tool approves one. What these tools
//! add is a bound on what they hand a model: lists hold at most [`MAX_LISTED`] entries beside
//! their totals, and a frozen set returns its counts and only the values asked for. Records
//! pass through as the server wrote them, so exact numbers keep their text.
#![deny(dead_code, unused_imports)]

use std::collections::BTreeMap;
use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;

use reqwest::header::{HeaderValue, AUTHORIZATION, CONTENT_TYPE, RETRY_AFTER};
use reqwest::{RequestBuilder, StatusCode, Url};
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResult, ContentBlock};
use rmcp::schemars::JsonSchema;
use rmcp::{tool, tool_router, ErrorData as McpError};
use serde::de::IgnoredAny;
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

use crate::error::McpToolError;
use crate::server::ConvexMcpServer;

/// How long one request to the server may take.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// The most bytes of one reply read: what the server's largest replies hold.
const MAX_REPLY_BYTES: usize = 32 * 1024 * 1024;
/// The most records or keys one list in a tool's reply holds; its total is given beside it.
pub const MAX_LISTED: usize = 256;
/// The most market data keys, and the most instruments, whose values one read of a set
/// returns.
const MAX_SELECTED: usize = 64;

/// A client of one Convex server, holding its bearer token. It follows no redirect, and it
/// reaches a plain-http server, which must be on a loopback address, through no proxy.
pub struct ServerClient {
    http: reqwest::Client,
    base: Url,
    authorization: Option<HeaderValue>,
}

/// Why a server client could not be made.
#[derive(Debug, thiserror::Error)]
pub enum ServerClientError {
    /// The URL is not one the client reaches.
    #[error(
        "the server URL is https, or http to a loopback address, with no user, path, query \
         or fragment"
    )]
    InvalidUrl,
    /// The token cannot be sent as a header.
    #[error("the server token is not a valid header value")]
    InvalidToken,
    /// The HTTP client could not be built.
    #[error("the HTTP client could not be built")]
    Client,
}

impl ServerClient {
    /// A client of the server at `server_url`, sending `token` as its bearer token; without
    /// one it sends none, which only a server under local development admits.
    pub fn new(server_url: &str, token: Option<&str>) -> Result<Self, ServerClientError> {
        let base = Url::parse(server_url).map_err(|_| ServerClientError::InvalidUrl)?;
        let is_loopback = base
            .host_str()
            .map(|host| host.trim_start_matches('[').trim_end_matches(']'))
            .and_then(|host| host.parse::<IpAddr>().ok())
            .is_some_and(|ip| ip.is_loopback());
        let is_plain = base.scheme() == "http";
        let is_reachable = base.scheme() == "https" || (is_plain && is_loopback);
        if !is_reachable
            || !base.username().is_empty()
            || base.password().is_some()
            || base.path() != "/"
            || base.query().is_some()
            || base.fragment().is_some()
        {
            return Err(ServerClientError::InvalidUrl);
        }
        let authorization = token
            .map(|token| {
                let mut value = HeaderValue::from_str(&format!("Bearer {token}"))
                    .map_err(|_| ServerClientError::InvalidToken)?;
                value.set_sensitive(true);
                Ok(value)
            })
            .transpose()?;
        let builder = reqwest::Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none());
        let builder = if is_plain {
            builder.no_proxy()
        } else {
            builder
        };
        let http = builder.build().map_err(|_| ServerClientError::Client)?;
        Ok(Self {
            http,
            base,
            authorization,
        })
    }

    fn url(&self, path: &str, query: &[(&str, String)]) -> Url {
        let mut url = self.base.clone();
        url.set_path(path);
        if !query.is_empty() {
            url.query_pairs_mut()
                .extend_pairs(query.iter().map(|(name, value)| (*name, value.as_str())));
        }
        url
    }

    async fn get(&self, path: &str, query: &[(&str, String)]) -> Result<Vec<u8>, ServerError> {
        let reply = self.send(self.http.get(self.url(path, query))).await?;
        Ok(reply.body)
    }

    async fn send(&self, request: RequestBuilder) -> Result<Reply, ServerError> {
        let request = match &self.authorization {
            Some(authorization) => request.header(AUTHORIZATION, authorization.clone()),
            None => request,
        };
        let mut response = request.send().await.map_err(ServerError::unanswered)?;
        let status = response.status();
        let retry_after_seconds = response
            .headers()
            .get(RETRY_AFTER)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse().ok());
        let declared = response.content_length().unwrap_or(0);
        if declared > MAX_REPLY_BYTES as u64 {
            return Err(ServerError::Unanswered("the reply is larger than 32 MiB"));
        }
        let mut body = Vec::with_capacity(declared as usize);
        while let Some(chunk) = response.chunk().await.map_err(ServerError::unanswered)? {
            if body.len() + chunk.len() > MAX_REPLY_BYTES {
                return Err(ServerError::Unanswered("the reply is larger than 32 MiB"));
            }
            body.extend_from_slice(&chunk);
        }
        if status.is_success() {
            return Ok(Reply { status, body });
        }
        let refusal: ErrorBody = serde_json::from_slice(&body).unwrap_or_default();
        Err(ServerError::Refused {
            status: status.as_u16(),
            message: refusal
                .error
                .unwrap_or_else(|| format!("the server answered {status}")),
            code: refusal.code,
            is_retryable: refusal.retryable.unwrap_or(status.is_server_error()),
            retry_after_seconds,
        })
    }
}

/// A server's answer to one request.
struct Reply {
    status: StatusCode,
    body: Vec<u8>,
}

/// The server's error body; any field may be missing from a reply a proxy wrote.
#[derive(Default, Deserialize)]
struct ErrorBody {
    error: Option<String>,
    code: Option<String>,
    retryable: Option<bool>,
}

/// Why a tool's request did not succeed.
#[derive(Debug)]
enum ServerError {
    /// The server refused or failed the request.
    Refused {
        status: u16,
        code: Option<String>,
        message: String,
        is_retryable: bool,
        retry_after_seconds: Option<u64>,
    },
    /// The server did not answer, or its reply could not be read.
    Unanswered(&'static str),
}

impl ServerError {
    fn unanswered(error: reqwest::Error) -> Self {
        Self::Unanswered(if error.is_timeout() {
            "the server did not answer in time"
        } else if error.is_connect() {
            "the server could not be reached"
        } else {
            "the request to the server failed"
        })
    }

    /// The MCP error, naming the idempotency key a write used so a retry under it repeats
    /// the request rather than making another.
    fn into_mcp(self, idempotency_key: Option<&str>) -> McpError {
        let mut data = serde_json::Map::new();
        if let Some(key) = idempotency_key {
            data.insert("idempotency_key".into(), key.into());
        }
        match self {
            Self::Refused {
                status,
                code,
                message,
                is_retryable,
                retry_after_seconds,
            } => {
                data.insert("status".into(), status.into());
                data.insert("code".into(), code.into());
                data.insert("retryable".into(), is_retryable.into());
                if let Some(seconds) = retry_after_seconds {
                    data.insert("retry_after_seconds".into(), seconds.into());
                }
                let message = format!("the server refused the request: {message}");
                if (400..500).contains(&status) {
                    McpError::invalid_params(message, Some(data.into()))
                } else {
                    McpError::internal_error(message, Some(data.into()))
                }
            }
            Self::Unanswered(message) => {
                data.insert("code".into(), "unanswered".into());
                data.insert("retryable".into(), true.into());
                McpError::internal_error(message, Some(data.into()))
            }
        }
    }
}

impl From<ServerError> for McpError {
    fn from(error: ServerError) -> Self {
        error.into_mcp(None)
    }
}

fn unreadable(_: serde_json::Error) -> ServerError {
    ServerError::Unanswered("the server's reply could not be read")
}

fn text_reply(body: Vec<u8>) -> Result<CallToolResult, ServerError> {
    let text = String::from_utf8(body)
        .map_err(|_| ServerError::Unanswered("the server's reply is not UTF-8"))?;
    Ok(CallToolResult::success(vec![ContentBlock::text(text)]))
}

fn invalid_input(message: &str) -> McpError {
    McpToolError::InvalidInput(message.into()).into()
}

impl ServerClient {
    /// The listed master record of `kind` named `id`, current or at `version`, as the server
    /// wrote it.
    async fn master_record(
        &self,
        kind: &str,
        id: &str,
        version: Option<u64>,
    ) -> Result<Vec<u8>, ServerError> {
        let key = serde_json::json!({ "kind": kind, "id": id }).to_string();
        let mut query = vec![("key", key)];
        query.extend(version.map(|version| ("version", version.to_string())));
        self.get("/api/v1/reference/masters/record", &query).await
    }

    /// Propose `request` under `idempotency_key`, replacing the override in force at
    /// `replaces_version`, and return the open proposal as the server wrote it.
    async fn propose(
        &self,
        request: &OverrideRequest<'_>,
        idempotency_key: &str,
        replaces_version: Option<u64>,
    ) -> Result<Vec<u8>, ServerError> {
        let body = serde_json::to_vec(request)
            .map_err(|_| ServerError::Unanswered("the request could not be written"))?;
        let mut request = self
            .http
            .post(self.url("/api/v1/market/overrides/propose", &[]))
            .header(CONTENT_TYPE, "application/json")
            .header("idempotency-key", idempotency_key)
            .body(body);
        if let Some(version) = replaces_version {
            request = request.header("if-match", format!("\"{version}\""));
        }
        let reply = self.send(request).await?;
        if reply.status != StatusCode::ACCEPTED {
            return Err(ServerError::Unanswered(
                "the server's reply is not a proposal",
            ));
        }
        Ok(reply.body)
    }
}

/// `curve_definition` input.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CurveDefinitionParams {
    /// The curve whose definition to read. Name this or `curve_group_id`, not both.
    #[serde(default)]
    pub curve_id: Option<String>,
    /// The curve group whose definition to read: the curves it builds together, the groups
    /// they are built on and when it rebuilds them. Name this or `curve_id`, not both.
    #[serde(default)]
    pub curve_group_id: Option<String>,
    /// The version to read; the current one when absent.
    #[serde(default)]
    pub version: Option<u64>,
}

/// `market_data_set` input.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MarketDataSetParams {
    /// The market data set, such as the desk's close set.
    pub set_id: String,
    /// The business date (YYYY-MM-DD) whose frozen set to read. Absent, the set's definition
    /// is read instead: its purpose, cutoff and the curve groups it selects.
    #[serde(default)]
    pub business_date: Option<String>,
    /// The version to read, of the frozen set when a date is given and of the definition
    /// otherwise; the current one when absent.
    #[serde(default)]
    pub version: Option<u64>,
    /// Market data keys whose frozen values to return, at most 64; needs a date.
    #[serde(default)]
    pub market_data_keys: Vec<String>,
    /// Bonds whose frozen levels to return, at most 64; needs a date.
    #[serde(default)]
    pub instrument_ids: Vec<String>,
}

/// `active_overrides` input.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ActiveOverridesParams {
    /// The market data set.
    pub set_id: String,
    /// Only overrides and proposals of this curve's nodes or shift.
    #[serde(default)]
    pub curve_id: Option<String>,
    /// Only overrides and proposals of this bond's level.
    #[serde(default)]
    pub instrument_id: Option<String>,
    /// Only overrides and proposals of this observation.
    #[serde(default)]
    pub market_data_key: Option<String>,
}

/// What an override replaces.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum OverrideTarget {
    /// One observation, by its market data key.
    Observation {
        /// The observation's market data key.
        market_data_key: String,
    },
    /// One node of a curve, by its label.
    CurveNode {
        /// The curve.
        curve_id: String,
        /// The node's label in the curve's definition.
        label: String,
    },
    /// A parallel shift of a whole curve.
    CurveShift {
        /// The curve.
        curve_id: String,
    },
    /// One bond's level.
    BondLevel {
        /// The bond.
        instrument_id: String,
    },
}

/// An override's value.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct OverrideValue {
    /// The value as a decimal string, such as "0.0425" or "99.875", never a JSON number.
    pub value: String,
    /// Its unit, the one the target is quoted in, such as `yield_decimal`, `price_per100`,
    /// `rate_decimal` or `spread_bps`; the server refuses any other.
    pub unit: String,
}

/// Why an override is proposed.
#[derive(Debug, Clone, Copy, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum OverrideReason {
    /// The source has stopped updating.
    StaleSource,
    /// The source's value is wrong.
    SourceError,
    /// No source quotes it.
    Unquoted,
    /// Independent price verification moves it.
    PriceVerification,
}

/// `propose_override` input.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ProposeOverrideParams {
    /// The market data set the override applies in.
    pub set_id: String,
    /// What it replaces.
    pub target: OverrideTarget,
    /// The value it sets.
    pub value: OverrideValue,
    /// Why.
    pub reason: OverrideReason,
    /// What the approver should know: the evidence for the value, in 1 to 1,024 bytes.
    pub note: String,
    /// When the observed value applies again (RFC 3339), at most thirty days ahead.
    pub expires_at: String,
    /// The version of the override in force this replaces, from `active_overrides`; absent
    /// when none is in force.
    #[serde(default)]
    pub replaces_version: Option<u64>,
    /// A key naming this request, so a retry under it returns the same proposal rather than
    /// opening another: 1 to 128 characters of letters, digits and `_.:/-`, the first a
    /// letter or digit. One is made when absent, and a failure names it.
    #[serde(default)]
    pub idempotency_key: Option<String>,
}

/// The body of the server's override routes.
#[derive(Serialize)]
struct OverrideRequest<'a> {
    set_id: &'a str,
    target: &'a OverrideTarget,
    value: &'a OverrideValue,
    reason: OverrideReason,
    note: &'a str,
    expires_at: &'a str,
}

/// The reply of `GET /api/v1/market/overrides`.
#[derive(Deserialize)]
struct OverridesReply<'a> {
    set_id: String,
    #[serde(borrow)]
    overrides: Vec<&'a RawValue>,
    #[serde(borrow)]
    proposals: Vec<&'a RawValue>,
}

/// The target fields of a record, read to narrow a list.
#[derive(Deserialize)]
struct Record<T> {
    definition: Tagged<T>,
}

#[derive(Deserialize)]
struct Tagged<T> {
    definition: T,
}

#[derive(Deserialize)]
struct OverrideFields {
    target: TargetFields,
}

#[derive(Deserialize)]
struct ProposalFields {
    change: Tagged<OverrideFields>,
}

#[derive(Deserialize)]
struct TargetFields {
    curve_id: Option<String>,
    instrument_id: Option<String>,
    market_data_key: Option<String>,
}

fn override_target(record: &str) -> serde_json::Result<TargetFields> {
    serde_json::from_str::<Record<OverrideFields>>(record)
        .map(|record| record.definition.definition.target)
}

fn proposal_target(record: &str) -> serde_json::Result<TargetFields> {
    serde_json::from_str::<Record<ProposalFields>>(record)
        .map(|record| record.definition.definition.change.definition.target)
}

impl ActiveOverridesParams {
    fn is_narrowed(&self) -> bool {
        self.curve_id.is_some() || self.instrument_id.is_some() || self.market_data_key.is_some()
    }

    fn selects(&self, target: &TargetFields) -> bool {
        (self.curve_id.is_none() || self.curve_id == target.curve_id)
            && (self.instrument_id.is_none() || self.instrument_id == target.instrument_id)
            && (self.market_data_key.is_none() || self.market_data_key == target.market_data_key)
    }

    /// The `records` whose target, as `target_of` reads it, is one these parameters name; all
    /// of them where they name none.
    fn narrowed<'a>(
        &self,
        records: &[&'a RawValue],
        target_of: fn(&str) -> serde_json::Result<TargetFields>,
    ) -> Vec<&'a RawValue> {
        records
            .iter()
            .copied()
            .filter(|record| {
                !self.is_narrowed()
                    || target_of(record.get()).is_ok_and(|target| self.selects(&target))
            })
            .collect()
    }
}

/// `active_overrides` reply.
#[derive(Serialize)]
struct ActiveOverrides<'a> {
    set_id: &'a str,
    override_count: usize,
    proposal_count: usize,
    overrides: Vec<&'a RawValue>,
    proposals: Vec<&'a RawValue>,
}

/// The reply of `GET /api/v1/market/sets`.
#[derive(Deserialize)]
struct SetReply<'a> {
    #[serde(borrow)]
    record: &'a RawValue,
    #[serde(borrow)]
    values: SetValues<'a>,
}

/// One frozen set's values.
#[derive(Deserialize)]
struct SetValues<'a> {
    #[serde(borrow)]
    levels: BTreeMap<String, &'a RawValue>,
    #[serde(borrow)]
    observations: BTreeMap<String, &'a RawValue>,
    missing: Vec<String>,
    groups_not_in_force: Vec<String>,
    #[serde(borrow)]
    overrides: Vec<&'a RawValue>,
}

#[derive(Deserialize)]
struct ObservationFields {
    source: String,
    quality: String,
}

#[derive(Deserialize)]
struct LevelFields {
    source: Option<String>,
    quote: QuoteFields,
}

#[derive(Deserialize)]
struct QuoteFields {
    market_override: Option<IgnoredAny>,
}

/// How many values share one name.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Tally {
    name: String,
    count: usize,
}

/// Counts of one frozen set's values, as the admin app's Sets screen counts them.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
struct SetCounts {
    levels: usize,
    /// Levels an override gives.
    overridden_levels: usize,
    observations: usize,
    /// Selected keys with no value.
    missing: usize,
    overrides: usize,
    observations_by_kind: Vec<Tally>,
    observations_by_quality: Vec<Tally>,
    observations_by_source: Vec<Tally>,
    missing_by_kind: Vec<Tally>,
    levels_by_source: Vec<Tally>,
}

/// An observable's kind token: its key's first segment, which a commit validates.
fn observable_kind(market_data_key: &str) -> &str {
    market_data_key.split(':').next().unwrap_or(market_data_key)
}

/// `names` counted, in name order.
fn tally<'a>(names: impl IntoIterator<Item = &'a str>) -> Vec<Tally> {
    let mut counts = BTreeMap::<&str, usize>::new();
    for name in names {
        *counts.entry(name).or_default() += 1;
    }
    counts
        .into_iter()
        .map(|(name, count)| Tally {
            name: name.to_owned(),
            count,
        })
        .collect()
}

/// Counts of `values`.
fn set_counts(values: &SetValues<'_>) -> Result<SetCounts, serde_json::Error> {
    let observations = values
        .observations
        .values()
        .map(|raw| serde_json::from_str::<ObservationFields>(raw.get()))
        .collect::<Result<Vec<_>, _>>()?;
    let levels = values
        .levels
        .values()
        .map(|raw| serde_json::from_str::<LevelFields>(raw.get()))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(SetCounts {
        levels: levels.len(),
        overridden_levels: levels
            .iter()
            .filter(|level| level.quote.market_override.is_some())
            .count(),
        observations: observations.len(),
        missing: values.missing.len(),
        overrides: values.overrides.len(),
        observations_by_kind: tally(values.observations.keys().map(|key| observable_kind(key))),
        observations_by_quality: tally(observations.iter().map(|value| value.quality.as_str())),
        observations_by_source: tally(observations.iter().map(|value| value.source.as_str())),
        missing_by_kind: tally(values.missing.iter().map(|key| observable_kind(key))),
        levels_by_source: tally(
            levels
                .iter()
                .map(|level| level.source.as_deref().unwrap_or("override")),
        ),
    })
}

/// `market_data_set` reply for a business date.
#[derive(Serialize)]
struct SetSummary<'a> {
    record: &'a RawValue,
    counts: SetCounts,
    groups_not_in_force: &'a [String],
    missing_keys: Vec<&'a str>,
    overrides: Vec<&'a RawValue>,
    observations: BTreeMap<&'a str, &'a RawValue>,
    levels: BTreeMap<&'a str, &'a RawValue>,
    not_in_image: Vec<&'a str>,
}

/// The values in `held` of the names `asked` for, each name `held` lacks added to
/// `not_in_image`.
fn select<'a>(
    held: &'a BTreeMap<String, &'a RawValue>,
    asked: &'a [String],
    not_in_image: &mut Vec<&'a str>,
) -> BTreeMap<&'a str, &'a RawValue> {
    let mut selected = BTreeMap::new();
    for name in asked {
        match held.get_key_value(name) {
            Some((name, value)) => {
                selected.insert(name.as_str(), *value);
            }
            None => not_in_image.push(name.as_str()),
        }
    }
    selected
}

fn summary<'a>(
    reply: &'a SetReply<'a>,
    params: &'a MarketDataSetParams,
) -> Result<SetSummary<'a>, serde_json::Error> {
    let values = &reply.values;
    let mut not_in_image = Vec::new();
    let observations = select(
        &values.observations,
        &params.market_data_keys,
        &mut not_in_image,
    );
    let levels = select(&values.levels, &params.instrument_ids, &mut not_in_image);
    Ok(SetSummary {
        record: reply.record,
        counts: set_counts(values)?,
        groups_not_in_force: &values.groups_not_in_force,
        missing_keys: values
            .missing
            .iter()
            .take(MAX_LISTED)
            .map(String::as_str)
            .collect(),
        overrides: values.overrides.iter().take(MAX_LISTED).copied().collect(),
        observations,
        levels,
        not_in_image,
    })
}

impl ConvexMcpServer {
    fn server_client(&self) -> Result<&Arc<ServerClient>, McpError> {
        self.server_client
            .as_ref()
            .ok_or_else(|| McpError::invalid_request("no Convex server is configured", None))
    }
}

#[tool_router(router = server_tool_router, vis = "pub(crate)")]
#[allow(missing_docs)] // each tool's `description` attribute is the public doc.
impl ConvexMcpServer {
    #[tool(
        description = "Read one curve definition from the Convex server by curve_id (its currency, form, nodes and the market data keys they read, dependencies and construction), or one curve group by curve_group_id (the curves built together, the groups they are built on and when they rebuild). Current, or at a version. Returns the record as the server wrote it, with its key and version."
    )]
    pub async fn curve_definition(
        &self,
        Parameters(params): Parameters<CurveDefinitionParams>,
    ) -> Result<CallToolResult, McpError> {
        let (kind, id) = match (&params.curve_id, &params.curve_group_id) {
            (Some(id), None) => ("curve_definition", id),
            (None, Some(id)) => ("curve_group", id),
            _ => {
                return Err(invalid_input(
                    "name exactly one of curve_id and curve_group_id",
                ))
            }
        };
        let body = self
            .server_client()?
            .master_record(kind, id, params.version)
            .await?;
        Ok(text_reply(body)?)
    }

    #[tool(
        description = "Read a market data set from the Convex server. Without business_date: the set's definition (purpose, cutoff, the curve groups and sources it selects). With business_date: that date's frozen set, summarised: its record (state, who froze and signed it off), counts of levels, overridden levels and observations by kind, quality and source, missing keys by kind, groups not in force, up to 256 missing keys and copied overrides (counts give totals), and the frozen values of the market_data_keys and instrument_ids asked for (at most 64 each), with those the set lacks named in not_in_image."
    )]
    pub async fn market_data_set(
        &self,
        Parameters(params): Parameters<MarketDataSetParams>,
    ) -> Result<CallToolResult, McpError> {
        let client = self.server_client()?;
        if params.market_data_keys.len() > MAX_SELECTED
            || params.instrument_ids.len() > MAX_SELECTED
        {
            return Err(invalid_input(
                "ask for at most 64 market data keys and 64 instruments",
            ));
        }
        let Some(business_date) = &params.business_date else {
            if !params.market_data_keys.is_empty() || !params.instrument_ids.is_empty() {
                return Err(invalid_input(
                    "values are read from a business date's frozen set",
                ));
            }
            let body = client
                .master_record("market_data_set", &params.set_id, params.version)
                .await?;
            return Ok(text_reply(body)?);
        };
        let mut query = vec![
            ("set_id", params.set_id.clone()),
            ("business_date", business_date.clone()),
        ];
        query.extend(
            params
                .version
                .map(|version| ("version", version.to_string())),
        );
        let body = client.get("/api/v1/market/sets", &query).await?;
        let reply: SetReply = serde_json::from_slice(&body).map_err(unreadable)?;
        Self::json_result(&summary(&reply, &params).map_err(unreadable)?)
    }

    #[tool(
        description = "List the overrides in force in a market data set on the Convex server (the desk's marks included) and the open proposals awaiting approval, optionally narrowed to one curve_id, instrument_id or market_data_key. Records are as the server wrote them, at most 256 of each, with their totals. An override's version is what propose_override names in replaces_version."
    )]
    pub async fn active_overrides(
        &self,
        Parameters(params): Parameters<ActiveOverridesParams>,
    ) -> Result<CallToolResult, McpError> {
        let query = [("set_id", params.set_id.clone())];
        let body = self
            .server_client()?
            .get("/api/v1/market/overrides", &query)
            .await?;
        let reply: OverridesReply = serde_json::from_slice(&body).map_err(unreadable)?;
        let overrides = params.narrowed(&reply.overrides, override_target);
        let proposals = params.narrowed(&reply.proposals, proposal_target);
        Self::json_result(&ActiveOverrides {
            set_id: &reply.set_id,
            override_count: overrides.len(),
            proposal_count: proposals.len(),
            overrides: overrides.into_iter().take(MAX_LISTED).collect(),
            proposals: proposals.into_iter().take(MAX_LISTED).collect(),
        })
    }

    #[tool(
        description = "Propose an override of one observation, curve node, curve shift or bond level in a market data set on the Convex server. It is only ever proposed: it applies once a person approves it, and no tool approves. Refused while another proposal for the target could still be approved, and where a live curve could not be built with the value: the error then names the instrument. Give a note with the evidence, an expiry at most thirty days ahead, and replaces_version when an override is in force. Returns the open proposal as the server wrote it; on a failure, the error names the idempotency_key to retry with."
    )]
    pub async fn propose_override(
        &self,
        Parameters(params): Parameters<ProposeOverrideParams>,
    ) -> Result<CallToolResult, McpError> {
        let client = self.server_client()?;
        let idempotency_key = params
            .idempotency_key
            .clone()
            .unwrap_or_else(|| format!("mcp-{}", uuid::Uuid::new_v4()));
        let request = OverrideRequest {
            set_id: &params.set_id,
            target: &params.target,
            value: &params.value,
            reason: params.reason,
            note: &params.note,
            expires_at: &params.expires_at,
        };
        client
            .propose(&request, &idempotency_key, params.replaces_version)
            .await
            .and_then(text_reply)
            .map_err(|error| error.into_mcp(Some(&idempotency_key)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_client_reaches_https_or_plain_http_on_a_loopback_address_only() {
        for url in [
            "https://convex.example",
            "https://convex.example:8443/",
            "http://127.0.0.1:8080",
            "http://[::1]:8080/",
        ] {
            assert!(ServerClient::new(url, Some("token")).is_ok(), "{url}");
        }
        for url in [
            "http://convex.example",
            "http://localhost:8080",
            "http://10.0.0.1",
            "https://user:secret@convex.example",
            "https://convex.example/api",
            "https://convex.example/?token=1",
            "https://convex.example/#part",
            "ftp://convex.example",
            "not a url",
        ] {
            assert!(
                matches!(
                    ServerClient::new(url, None),
                    Err(ServerClientError::InvalidUrl)
                ),
                "{url}"
            );
        }
        assert!(matches!(
            ServerClient::new("https://convex.example", Some("line\nbreak")),
            Err(ServerClientError::InvalidToken)
        ));
    }

    /// One fixture feeds this test and the admin app's `setCounts` test, so the two count
    /// alike.
    #[test]
    fn a_frozen_set_counts_as_the_admin_app_counts_it() {
        #[derive(Deserialize)]
        struct Fixture<'a> {
            #[serde(borrow)]
            values: SetValues<'a>,
            counts: SetCounts,
        }
        let fixture: Fixture = serde_json::from_str(include_str!(
            "../../../admin/src/lib/fixtures/market-data-set-counts.json"
        ))
        .unwrap();
        assert_eq!(set_counts(&fixture.values).unwrap(), fixture.counts);
    }

    #[test]
    fn a_frozen_set_returns_the_values_asked_for_as_written_and_names_the_rest() {
        let text = r#"{"record": {"version": 2},
            "values": {
              "levels": {"BOND-1": {"source": "desk", "quote": {"field": "mid_yield", "value": "0.0425"}}},
              "observations": {
                "ois:USD:5Y": {"source": "feed", "unit": "rate_decimal", "mid": "0.04100", "quality": "live", "source_time": "2026-12-11T12:00:00Z", "revision": 3},
                "ois:USD:10Y": {"source": "feed", "unit": "rate_decimal", "mid": "0.042", "quality": "stale", "source_time": "2026-12-11T12:00:00Z", "revision": 1}
              },
              "missing": ["ois:USD:30Y"],
              "groups_not_in_force": [],
              "overrides": []}}"#;
        let reply: SetReply = serde_json::from_str(text).unwrap();
        let params = MarketDataSetParams {
            set_id: "DESK".into(),
            business_date: Some("2026-12-11".into()),
            version: None,
            market_data_keys: vec!["ois:USD:5Y".into(), "ois:USD:30Y".into()],
            instrument_ids: vec!["BOND-1".into(), "BOND-2".into()],
        };
        let summary = serde_json::to_value(summary(&reply, &params).unwrap()).unwrap();
        let written = serde_json::to_string(&summary["observations"]["ois:USD:5Y"]).unwrap();
        assert!(written.contains(r#""mid":"0.04100""#), "{written}");
        assert_eq!(summary["levels"]["BOND-1"]["quote"]["value"], "0.0425");
        assert_eq!(
            summary["not_in_image"],
            serde_json::json!(["ois:USD:30Y", "BOND-2"])
        );
        assert_eq!(summary["counts"]["observations"], 2);
        assert_eq!(summary["missing_keys"], serde_json::json!(["ois:USD:30Y"]));
    }

    #[test]
    fn a_refusal_carries_the_servers_code_and_a_writes_key() {
        let refused = ServerError::Refused {
            status: 409,
            code: Some("PROPOSAL_OPEN".into()),
            message: "a proposal to change this is open".into(),
            is_retryable: false,
            retry_after_seconds: None,
        };
        let error = refused.into_mcp(Some("mcp-1"));
        assert_eq!(error.code, rmcp::model::ErrorCode::INVALID_PARAMS);
        let data = error.data.unwrap();
        assert_eq!(data["code"], "PROPOSAL_OPEN");
        assert_eq!(data["status"], 409);
        assert_eq!(data["idempotency_key"], "mcp-1");
        let busy = ServerError::Refused {
            status: 429,
            code: Some("RATE_LIMITED".into()),
            message: "busy".into(),
            is_retryable: true,
            retry_after_seconds: Some(2),
        };
        assert_eq!(busy.into_mcp(None).data.unwrap()["retry_after_seconds"], 2);
        let failed = ServerError::Unanswered("the server did not answer in time");
        assert_eq!(
            failed.into_mcp(None).code,
            rmcp::model::ErrorCode::INTERNAL_ERROR
        );
    }
}
