//! Thin reference handlers delegating to the engine's authoritative repository.

use std::sync::Arc;

use axum::extract::rejection::{JsonRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::http::{header, header::ETAG, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use convex_core::contracts::{RequestId, UtcTimestamp, Version};
use convex_core::ids::InstrumentId;
use convex_core::Currency;
use convex_engine::ports::reference_data::{BondReferenceData, BondType, IssuerType};
use convex_engine::ports::reference_master::{
    ExternalIdentifier, MasterKey, MasterKind, MasterRecord, ReferenceLookup,
};
use convex_engine::ports::reference_repository::*;
use convex_engine::ports::storage::{BondFilter, Pagination};
use convex_ext_file::{parse_reference_import, preflight_reference_import, ReferenceImportError};
use serde::{Deserialize, Serialize};

use crate::access::http::{MAX_BOOK_RESPONSE, MAX_BOOK_RESPONSE_VALUES};
use crate::access::AccessContext;
use crate::handlers::AppState;
use crate::limits::{json_values, read_master};

pub(crate) fn reference_error(error: ReferenceError) -> Response {
    crate::error::ApiError::from(error).into_response()
}

/// The routes that alone write a master kind, in the order a transaction naming several is
/// refused by.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum OwnRoute {
    /// A book's limit sets, proposals and acknowledgements: the two-subject rule and the
    /// instrument checks hold only there.
    Limits,
    /// A book's closes, whose reads check each instrument the close holds.
    Closes,
    /// Books, whose routes start each snapshot at its commit time.
    Books,
    /// Market overrides, frozen market data sets, approval policies and proposals, whose
    /// routes apply the approval rules.
    Approvals,
}

impl OwnRoute {
    /// The routes that alone write `kind`, if any. Each kind is named, so a new kind is
    /// placed here before it compiles.
    fn of(kind: MasterKind) -> Option<Self> {
        match kind {
            MasterKind::LimitSet
            | MasterKind::LimitProposal
            | MasterKind::LimitAcknowledgements => Some(Self::Limits),
            MasterKind::BookClose => Some(Self::Closes),
            MasterKind::Book => Some(Self::Books),
            MasterKind::MarketOverride
            | MasterKind::DatedMarketDataSet
            | MasterKind::ApprovalPolicy
            | MasterKind::Proposal => Some(Self::Approvals),
            MasterKind::IssuerScope
            | MasterKind::Calculation
            | MasterKind::Entity
            | MasterKind::Calendar
            | MasterKind::Convention
            | MasterKind::Identifier
            | MasterKind::Futures
            | MasterKind::Basket
            | MasterKind::CashUniverse
            | MasterKind::RateIndex
            | MasterKind::InflationIndex
            | MasterKind::InflationIndexLevel
            | MasterKind::PricingRule
            | MasterKind::BenchmarkSet
            | MasterKind::Observable
            | MasterKind::SourceBinding
            | MasterKind::CurveDefinition
            | MasterKind::CurveGroup
            | MasterKind::MarketDataSet
            | MasterKind::MarketDataRule => None,
        }
    }

    /// Whether a commit receipt holding the kind is read only through these routes, which
    /// check each instrument it names. A book's receipt stays readable here.
    fn reads_receipts(self) -> bool {
        self != Self::Books
    }

    fn refusal(self) -> Response {
        match self {
            Self::Limits => crate::limits::limits_route_required(),
            Self::Closes => crate::book_close::close_route_required(),
            Self::Books => crate::books::books_route_required(),
            Self::Approvals => crate::approvals::approval_route_required(),
        }
    }
}

/// Admit a generic reference write: no master change that only its own routes write, and
/// a calendar only where its approval rule commits it at once for the caller. The approval
/// lock it returns for a calendar is held until the command commits.
async fn admit<'a>(
    state: &'a AppState,
    ctx: &Option<Extension<AccessContext>>,
    command: &ReferenceCommand,
) -> Result<Option<crate::approvals::ApprovalLock<'a>>, Response> {
    if let Some(own_route) = command
        .master_changes
        .iter()
        .filter_map(|change| OwnRoute::of(change.definition.kind()))
        .min()
    {
        return Err(own_route.refusal());
    }
    crate::approvals::admit_reference_write(state, ctx, command).await
}

pub(crate) async fn commit_reference_transaction(
    State(state): State<Arc<AppState>>,
    ctx: Option<Extension<AccessContext>>,
    headers: HeaderMap,
    payload: Result<Json<ReferenceCommand>, JsonRejection>,
) -> Response {
    let command = match payload {
        Ok(Json(command)) => command,
        Err(_) => {
            return reference_error(ReferenceError::InvalidInput(
                "invalid reference command JSON",
            ))
        }
    };
    let header_key = match key(&headers) {
        Ok(key) => key,
        Err(error) => return reference_error(error),
    };
    if command.idempotency_key != header_key {
        return reference_error(ReferenceError::InvalidInput(
            "header/body idempotency keys differ",
        ));
    }
    let _approval_writes = match admit(&state, &ctx, &command).await {
        Ok(writes) => writes,
        Err(refusal) => return refusal,
    };
    let time = match now() {
        Ok(time) => time,
        Err(error) => return reference_error(error),
    };
    match state.engine.commit_reference(&command, time).await {
        Ok(receipt) => Json(receipt).into_response(),
        Err(error) => reference_error(error),
    }
}

/// Commit an uploaded import file: the strict envelope's one atomic transaction. The
/// body is the file itself, at most `MAX_REFERENCE_IMPORT_BYTES`. Refusals carry the
/// importer's row and field diagnostics, never source values.
pub(crate) async fn import_reference(
    State(state): State<Arc<AppState>>,
    ctx: Option<Extension<AccessContext>>,
    body: axum::body::Bytes,
) -> Response {
    let refused = |error: ReferenceImportError| {
        crate::error::ApiError::from(error.error)
            .with_diagnostics(serde_json::json!(error.diagnostics))
    };
    let document = match parse_reference_import(&body) {
        Ok(document) => document,
        Err(error) => return refused(error),
    };
    let _approval_writes = match admit(&state, &ctx, &document.command).await {
        Ok(writes) => writes,
        Err(refusal) => return refusal,
    };
    let repository = state.engine.reference_repository();
    if let Err(error) = preflight_reference_import(repository.as_ref(), &document).await {
        return refused(error);
    }
    let time = match now() {
        Ok(time) => time,
        Err(error) => return reference_error(error),
    };
    match state.engine.commit_reference(&document.command, time).await {
        Ok(receipt) => Json(receipt).into_response(),
        Err(error) => reference_error(error),
    }
}

/// The longest identity a listed master has: a source binding's or a market data rule's,
/// two 128-byte identifiers and the separator between them.
const MAX_MASTER_CURSOR_BYTES: usize = 257;

/// Master listing page: identities strictly after `after`, at most `limit` (default 100).
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MasterPage {
    after: Option<String>,
    limit: Option<usize>,
}

/// The kind `list_masters` lists, or a refusal naming the kinds read through routes of their
/// own.
fn listed_kind(kind: Option<MasterKind>) -> Result<MasterKind, ReferenceError> {
    kind.filter(|kind| OwnRoute::of(*kind).is_none())
        .ok_or(ReferenceError::InvalidInput(
            "unknown master kind; books, limits, closes, overrides, dated sets, approval \
             policies and proposals are read through their own routes",
        ))
}

/// A listed master resource and its key, which names it to the version history.
#[derive(Serialize)]
struct ListedMaster {
    key: MasterKey,
    #[serde(flatten)]
    record: MasterRecord,
}

/// Current master resources of one kind in identity order, each with its key. Books and
/// their limits have their own routes.
pub(crate) async fn list_masters(
    State(state): State<Arc<AppState>>,
    Path(kind): Path<String>,
    page: Result<Query<MasterPage>, QueryRejection>,
) -> Response {
    let Ok(Query(page)) = page else {
        return reference_error(ReferenceError::InvalidInput("invalid master page query"));
    };
    let kind = match listed_kind(serde_json::from_value(serde_json::Value::String(kind)).ok()) {
        Ok(kind) => kind,
        Err(error) => return reference_error(error),
    };
    if page.after.as_ref().map_or(0, String::len) > MAX_MASTER_CURSOR_BYTES {
        return reference_error(ReferenceError::InvalidInput("invalid master cursor"));
    }
    let limit = page.limit.unwrap_or(100);
    match state
        .engine
        .reference_repository()
        .list_masters(kind, page.after.as_deref(), limit)
        .await
    {
        Ok(records) => {
            let next = (records.len() == limit)
                .then(|| records.last())
                .flatten()
                .and_then(|record| record.definition.key().page_cursor());
            let items: Vec<ListedMaster> = records
                .into_iter()
                .map(|record| ListedMaster {
                    key: record.definition.key(),
                    record,
                })
                .collect();
            Json(serde_json::json!({"kind": kind, "items": items, "next": next})).into_response()
        }
        Err(error) => reference_error(error),
    }
}

/// The longest key of a listed resource in JSON: a source binding's or a market data rule's,
/// two 128-byte identities, with their field names.
const MAX_MASTER_KEY_BYTES: usize = 1_024;
/// The most versions one page of a resource's history holds.
const MAX_MASTER_VERSIONS_PAGE: usize = 100;

/// A listed resource's key, as its listing names it in JSON; any other kind is refused.
fn listed_key(text: &str) -> Result<MasterKey, ReferenceError> {
    let invalid = ReferenceError::InvalidInput("invalid master key");
    if text.len() > MAX_MASTER_KEY_BYTES {
        return Err(invalid);
    }
    let key: MasterKey = serde_json::from_str(text).map_err(|_| invalid)?;
    listed_kind(Some(key.kind()))?;
    Ok(key)
}

/// One record of a listed resource: its key in JSON, and a version (default the current).
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MasterRecordQuery {
    key: String,
    version: Option<Version>,
}

/// `GET /api/v1/reference/masters/record?key=&version=`: one listed resource's current record,
/// or the version named, with its key, as its listing gives it. A missing resource or version
/// answers 404.
pub(crate) async fn get_master_record(
    State(state): State<Arc<AppState>>,
    query: Result<Query<MasterRecordQuery>, QueryRejection>,
) -> Response {
    let Ok(Query(query)) = query else {
        return reference_error(ReferenceError::InvalidInput("invalid master record query"));
    };
    let key = match listed_key(&query.key) {
        Ok(key) => key,
        Err(error) => return reference_error(error),
    };
    match read_master(&state, &key, query.version).await {
        Ok(record) => Json(ListedMaster { key, record }).into_response(),
        Err(refusal) => refusal,
    }
}

/// History page: the resource's key in JSON, as its listing names it, and versions from
/// `from` (default 1), at most `limit` (default and most 100).
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MasterVersionsQuery {
    key: String,
    from: Option<Version>,
    limit: Option<usize>,
}

/// The most bytes and JSON values of versions one history page holds: half of what the
/// response scan reads of a book reply, so it always reads a page of large calculations
/// whole. A page always holds its first version.
const MAX_MASTER_VERSIONS_PAGE_BYTES: usize = MAX_BOOK_RESPONSE / 2;
const MAX_MASTER_VERSIONS_PAGE_VALUES: usize = MAX_BOOK_RESPONSE_VALUES / 2;

/// `GET /api/v1/reference/masters/versions?key=&from=&limit=`: one listed resource's
/// versions, oldest first, as `{key, versions, next_from}`. A page ends early rather than pass
/// [`MAX_MASTER_VERSIONS_PAGE_BYTES`] or [`MAX_MASTER_VERSIONS_PAGE_VALUES`]. Listed kinds are
/// never pruned, so a missing version is unavailable. A page from past the last version answers as a missing resource does,
/// so the reply never names a resource whose versions the reply scan has not seen.
pub(crate) async fn list_master_versions(
    State(state): State<Arc<AppState>>,
    query: Result<Query<MasterVersionsQuery>, QueryRejection>,
) -> Response {
    master_versions(&state, query)
        .await
        .unwrap_or_else(|response| response)
}

async fn master_versions(
    state: &AppState,
    query: Result<Query<MasterVersionsQuery>, QueryRejection>,
) -> Result<Response, Response> {
    let invalid = |reason| reference_error(ReferenceError::InvalidInput(reason));
    let Ok(Query(query)) = query else {
        return Err(invalid("invalid master history query"));
    };
    let key = listed_key(&query.key).map_err(reference_error)?;
    let limit = query.limit.unwrap_or(MAX_MASTER_VERSIONS_PAGE);
    if limit == 0 || limit > MAX_MASTER_VERSIONS_PAGE {
        return Err(invalid("a history page holds 1 to 100 versions"));
    }
    let from = query.from.unwrap_or(Version::FIRST);
    // One version past the page says whether another page follows.
    let listed = state
        .engine
        .reference_repository()
        .list_master_versions(&key, from, limit + 1)
        .await
        .map_err(reference_error)?;
    if listed.is_empty() {
        return Err(reference_error(ReferenceError::NotFound));
    }
    let unavailable = |_| reference_error(ReferenceError::Unavailable);
    // Each version is written once, measured as written, and joined into the reply.
    let (mut page, mut bytes, mut values) = (Vec::new(), 0usize, 0usize);
    for record in listed.iter().take(limit) {
        let value = serde_json::to_value(record).map_err(unavailable)?;
        let cost = json_values(&value);
        let text = value.to_string();
        if !page.is_empty()
            && (bytes + text.len() > MAX_MASTER_VERSIONS_PAGE_BYTES
                || values + cost > MAX_MASTER_VERSIONS_PAGE_VALUES)
        {
            break;
        }
        bytes += text.len();
        values += cost;
        page.push(text);
    }
    let next_from = listed.get(page.len()).map(|record| record.version);
    let key = serde_json::to_string(&key).map_err(unavailable)?;
    let next_from = serde_json::to_string(&next_from).map_err(unavailable)?;
    let body = format!(
        "{{\"key\":{key},\"versions\":[{}],\"next_from\":{next_from}}}",
        page.join(",")
    );
    Ok(([(header::CONTENT_TYPE, "application/json")], body).into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ResolveReferenceRequest {
    identifier: ExternalIdentifier,
    lookup: ReferenceLookup,
}

pub(crate) async fn resolve_reference_at(
    State(state): State<Arc<AppState>>,
    payload: Result<Json<ResolveReferenceRequest>, JsonRejection>,
) -> Response {
    let request = match payload {
        Ok(Json(request)) => request,
        Err(_) => {
            return reference_error(ReferenceError::InvalidInput(
                "invalid reference resolution JSON",
            ))
        }
    };
    match state
        .engine
        .reference_repository()
        .resolve_at(&request.identifier, request.lookup)
        .await
    {
        Ok(Some(resolved)) => Json(resolved).into_response(),
        Ok(None) => reference_error(ReferenceError::NotFound),
        Err(error) => reference_error(error),
    }
}

fn one_header<'a>(headers: &'a HeaderMap, name: &'static str) -> Result<&'a str, ReferenceError> {
    let mut values = headers.get_all(name).iter();
    let first = values
        .next()
        .ok_or(ReferenceError::InvalidInput("missing mutation header"))?;
    if values.next().is_some() {
        return Err(ReferenceError::InvalidInput("duplicate mutation header"));
    }
    first
        .to_str()
        .map_err(|_| ReferenceError::InvalidInput("invalid mutation header"))
}

pub(crate) fn key(headers: &HeaderMap) -> Result<RequestId, ReferenceError> {
    RequestId::new(one_header(headers, "idempotency-key")?)
        .map_err(|_| ReferenceError::InvalidInput("invalid idempotency key"))
}

pub(crate) fn expected_version(headers: &HeaderMap) -> Result<Version, ReferenceError> {
    let raw = one_header(headers, "if-match")?;
    let raw = raw
        .strip_prefix('"')
        .and_then(|v| v.strip_suffix('"'))
        .unwrap_or(raw);
    let value: u64 = raw
        .parse()
        .map_err(|_| ReferenceError::InvalidInput("expected positive If-Match version"))?;
    if value.to_string() != raw {
        return Err(ReferenceError::InvalidInput(
            "expected canonical If-Match version",
        ));
    }
    Version::new(value)
        .map_err(|_| ReferenceError::InvalidInput("expected positive If-Match version"))
}

fn identity(raw: String) -> Result<InstrumentId, ReferenceError> {
    let id = InstrumentId::new(raw);
    validate_reference_id(&id)?;
    Ok(id)
}

pub(crate) fn now() -> Result<UtcTimestamp, ReferenceError> {
    UtcTimestamp::from_datetime(chrono::Utc::now()).map_err(|_| ReferenceError::Unavailable)
}

/// Record an input version without treating it as an ETag for a market-dependent quote.
pub(crate) fn with_consumed_reference_version(
    mut response: Response,
    version: Version,
) -> Response {
    match HeaderValue::from_str(&version.get().to_string()) {
        Ok(value) => {
            response
                .headers_mut()
                .insert("x-convex-reference-version", value);
            response
        }
        _ => reference_error(ReferenceError::Unavailable),
    }
}

/// Reference records themselves can use their immutable version as an ETag.
pub(crate) fn with_reference_version(response: Response, version: Version) -> Response {
    let mut response = with_consumed_reference_version(response, version);
    match HeaderValue::from_str(&format!("\"{}\"", version.get())) {
        Ok(etag) => {
            response.headers_mut().insert(ETAG, etag);
            response
        }
        Err(_) => reference_error(ReferenceError::Unavailable),
    }
}

fn bond_response(record: ReferenceRecord, status: StatusCode) -> Response {
    match record.bond {
        Some(bond) => with_reference_version((status, Json(bond)).into_response(), record.version),
        None => reference_error(ReferenceError::NotFound),
    }
}

async fn mutate(
    state: &AppState,
    headers: &HeaderMap,
    changes: Vec<ReferenceChange>,
    status: StatusCode,
) -> Response {
    let command = match key(headers) {
        Ok(idempotency_key) => ReferenceCommand {
            master_changes: Vec::new(),
            idempotency_key,
            changes,
        },
        Err(error) => return reference_error(error),
    };
    let recorded_at = match now() {
        Ok(time) => time,
        Err(error) => return reference_error(error),
    };
    match state.engine.commit_reference(&command, recorded_at).await {
        Ok(result) => match result.records.into_iter().next() {
            Some(record) if status == StatusCode::NO_CONTENT => {
                with_reference_version(status.into_response(), record.version)
            }
            Some(record) => bond_response(record, status),
            None => reference_error(ReferenceError::Unavailable),
        },
        Err(error) => reference_error(error),
    }
}

pub(crate) async fn create_bond(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    payload: Result<Json<BondReferenceData>, JsonRejection>,
) -> Response {
    let bond = match payload {
        Ok(Json(bond)) => bond,
        Err(_) => {
            return reference_error(ReferenceError::InvalidInput(
                "invalid complete bond reference JSON",
            ))
        }
    };
    mutate(
        &state,
        &headers,
        vec![ReferenceChange::Create {
            bond: Box::new(bond),
        }],
        StatusCode::CREATED,
    )
    .await
}

pub(crate) async fn update_bond(
    State(state): State<Arc<AppState>>,
    Path(raw): Path<String>,
    headers: HeaderMap,
    payload: Result<Json<BondReferenceData>, JsonRejection>,
) -> Response {
    let bond = match payload {
        Ok(Json(bond)) => bond,
        Err(_) => {
            return reference_error(ReferenceError::InvalidInput(
                "invalid complete bond reference JSON",
            ))
        }
    };
    let expected_version = match expected_version(&headers) {
        Ok(v) => v,
        Err(error) => return reference_error(error),
    };
    let id = match identity(raw) {
        Ok(id) => id,
        Err(error) => return reference_error(error),
    };
    if id != bond.instrument_id {
        return reference_error(ReferenceError::InvalidInput(
            "path and body instrument identities differ",
        ));
    }
    mutate(
        &state,
        &headers,
        vec![ReferenceChange::Update {
            bond: Box::new(bond),
            expected_version,
        }],
        StatusCode::OK,
    )
    .await
}

pub(crate) async fn delete_bond(
    State(state): State<Arc<AppState>>,
    Path(raw): Path<String>,
    headers: HeaderMap,
) -> Response {
    let expected_version = match expected_version(&headers) {
        Ok(v) => v,
        Err(error) => return reference_error(error),
    };
    let instrument_id = match identity(raw) {
        Ok(id) => id,
        Err(error) => return reference_error(error),
    };
    mutate(
        &state,
        &headers,
        vec![ReferenceChange::Delete {
            instrument_id,
            expected_version,
        }],
        StatusCode::NO_CONTENT,
    )
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct BatchBondCreateRequest {
    bonds: Vec<BondReferenceData>,
}

pub(crate) async fn batch_create_bonds(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    payload: Result<Json<BatchBondCreateRequest>, JsonRejection>,
) -> Response {
    let request = match payload {
        Ok(Json(request)) => request,
        Err(_) => {
            return reference_error(ReferenceError::InvalidInput(
                "invalid complete bond reference batch JSON",
            ))
        }
    };
    let idempotency_key = match key(&headers) {
        Ok(key) => key,
        Err(error) => return reference_error(error),
    };
    let command = ReferenceCommand {
        master_changes: Vec::new(),
        idempotency_key,
        changes: request
            .bonds
            .into_iter()
            .map(|bond| ReferenceChange::Create {
                bond: Box::new(bond),
            })
            .collect(),
    };
    let time = match now() {
        Ok(time) => time,
        Err(error) => return reference_error(error),
    };
    match state.engine.commit_reference(&command, time).await {
        Ok(receipt) => Json(serde_json::json!({"created":receipt.records.len(), "commit":receipt}))
            .into_response(),
        Err(error) => reference_error(error),
    }
}

pub(crate) async fn get_bond(
    State(state): State<Arc<AppState>>,
    Path(raw): Path<String>,
) -> Response {
    let id = match identity(raw) {
        Ok(id) => id,
        Err(error) => return reference_error(error),
    };
    match state.engine.reference_for_pricing(&id).await {
        Ok(Some(record)) => bond_response(record, StatusCode::OK),
        Ok(None) => reference_error(ReferenceError::NotFound),
        Err(error) => reference_error(error),
    }
}

pub(crate) async fn get_bond_version(
    State(state): State<Arc<AppState>>,
    Path((raw, version)): Path<(String, u64)>,
) -> Response {
    let id = match identity(raw) {
        Ok(id) => id,
        Err(error) => return reference_error(error),
    };
    let version = match Version::new(version) {
        Ok(v) => v,
        Err(_) => return reference_error(ReferenceError::InvalidInput("invalid version")),
    };
    match state
        .engine
        .reference_repository()
        .get_version(&id, version)
        .await
    {
        Ok(Some(record)) => with_reference_version(Json(record).into_response(), version),
        Ok(None) => reference_error(ReferenceError::NotFound),
        Err(error) => reference_error(error),
    }
}

pub(crate) async fn get_reference_commit(
    State(state): State<Arc<AppState>>,
    Path(raw): Path<String>,
) -> Response {
    let key = match RequestId::new(raw) {
        Ok(key) => key,
        Err(_) => return reference_error(ReferenceError::InvalidInput("invalid idempotency key")),
    };
    match state.engine.reference_repository().get_commit(&key).await {
        Ok(Some(receipt)) => match receipt
            .master_records
            .iter()
            .filter_map(|record| OwnRoute::of(record.definition.kind()))
            .filter(|route| route.reads_receipts())
            .min()
        {
            Some(route) => route.refusal(),
            None => Json(receipt).into_response(),
        },
        Ok(None) => reference_error(ReferenceError::NotFound),
        Err(error) => reference_error(error),
    }
}

async fn resolve(state: &AppState, identifier: ExternalIdentifier) -> Response {
    match state
        .engine
        .reference_repository()
        .resolve(&identifier)
        .await
    {
        Ok(Some(record)) => bond_response(record, StatusCode::OK),
        Ok(None) => reference_error(ReferenceError::NotFound),
        Err(error) => reference_error(error),
    }
}

pub(crate) async fn get_bond_by_isin(
    State(state): State<Arc<AppState>>,
    Path(value): Path<String>,
) -> Response {
    resolve(&state, ExternalIdentifier::Isin { value }).await
}
pub(crate) async fn get_bond_by_cusip(
    State(state): State<Arc<AppState>>,
    Path(value): Path<String>,
) -> Response {
    resolve(&state, ExternalIdentifier::Cusip { value }).await
}

fn default_limit() -> usize {
    100
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct BondListQuery {
    #[serde(default = "default_limit")]
    limit: usize,
    #[serde(default)]
    offset: usize,
    currency: Option<String>,
    issuer_type: Option<String>,
    bond_type: Option<String>,
    country: Option<String>,
    sector: Option<String>,
    issuer_id: Option<String>,
    q: Option<String>,
    is_callable: Option<bool>,
    is_floating: Option<bool>,
    is_inflation_linked: Option<bool>,
}

impl BondListQuery {
    fn filter(&self) -> Result<BondFilter, ReferenceError> {
        let currency = self
            .currency
            .as_ref()
            .map(|value| {
                Currency::from_code(value)
                    .ok_or(ReferenceError::InvalidInput("unknown currency filter"))
            })
            .transpose()?;
        let issuer_type = self
            .issuer_type
            .as_ref()
            .map(|value| match value.to_lowercase().as_str() {
                "sovereign" => Ok(IssuerType::Sovereign),
                "agency" => Ok(IssuerType::Agency),
                "supranational" => Ok(IssuerType::Supranational),
                "corporateig" | "corporate_ig" => Ok(IssuerType::CorporateIG),
                "corporatehy" | "corporate_hy" => Ok(IssuerType::CorporateHY),
                "financial" => Ok(IssuerType::Financial),
                "municipal" => Ok(IssuerType::Municipal),
                _ => Err(ReferenceError::InvalidInput("unknown issuer type filter")),
            })
            .transpose()?;
        let bond_type = self
            .bond_type
            .as_ref()
            .map(|value| match value.to_lowercase().as_str() {
                "fixedbullet" | "fixed_bullet" => Ok(BondType::FixedBullet),
                "fixedcallable" | "fixed_callable" => Ok(BondType::FixedCallable),
                "fixedputable" | "fixed_putable" => Ok(BondType::FixedPutable),
                "floatingrate" | "floating_rate" | "frn" => Ok(BondType::FloatingRate),
                "zerocoupon" | "zero_coupon" => Ok(BondType::ZeroCoupon),
                "inflationlinked" | "inflation_linked" | "linker" => Ok(BondType::InflationLinked),
                "amortizing" => Ok(BondType::Amortizing),
                "convertible" => Ok(BondType::Convertible),
                _ => Err(ReferenceError::InvalidInput("unknown bond type filter")),
            })
            .transpose()?;
        Ok(BondFilter {
            currency,
            issuer_type,
            bond_type,
            country: self.country.clone(),
            sector: self.sector.clone(),
            issuer_id: self.issuer_id.clone(),
            text_search: self.q.clone(),
            is_callable: self.is_callable,
            is_floating: self.is_floating,
            is_inflation_linked: self.is_inflation_linked,
            ..BondFilter::default()
        })
    }
}

pub(crate) async fn list_bonds(
    State(state): State<Arc<AppState>>,
    query: Result<Query<BondListQuery>, QueryRejection>,
) -> Response {
    let query = match query {
        Ok(Query(query)) => query,
        Err(_) => return reference_error(ReferenceError::InvalidInput("invalid reference query")),
    };
    let filter = match query.filter() {
        Ok(filter) => filter,
        Err(error) => return reference_error(error),
    };
    match state
        .engine
        .reference_repository()
        .list(&filter, &Pagination::new(query.offset, query.limit))
        .await
    {
        Ok(page) => {
            let versions: Vec<_> = page.items.iter().map(|record| serde_json::json!({"instrument_id":record.instrument_id,"version":record.version})).collect();
            let bonds: Vec<_> = page
                .items
                .into_iter()
                .filter_map(|record| record.bond)
                .collect();
            Json(serde_json::json!({"bonds":bonds,"versions":versions,"total":page.total,"limit":page.limit,"offset":page.offset})).into_response()
        }
        Err(error) => reference_error(error),
    }
}
