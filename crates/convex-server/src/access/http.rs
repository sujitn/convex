//! One fail-closed HTTP boundary. Endpoint classification is deliberately a closed table.
use super::{
    AccessContext, AccessControl, AccessError, Action, Admission, BearerToken, DataScope, Resource,
    ResourceKind,
};
use axum::{
    body::{to_bytes, Body},
    extract::{FromRequestParts, MatchedPath, Query, RawPathParams, Request, State},
    http::{header, HeaderMap, HeaderValue, Method, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
    Json,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
    time::Duration,
};

const MAX_BODY: usize = 2 * 1024 * 1024;
/// A configuration document (at most 2 MiB) with its fixtures and operator metadata.
pub(crate) const MAX_CONFIGURATION_REQUEST: usize = 4 * 1024 * 1024;
pub(crate) const MAX_RESPONSE: usize = 4 * 1024 * 1024;
/// The most bytes of a book transport reply the response scan reads.
pub(crate) const MAX_BOOK_RESPONSE: usize = 32 * 1024 * 1024;
/// The most JSON values the response scan reads in a book transport reply.
pub(crate) const MAX_BOOK_RESPONSE_VALUES: usize = 1_048_576;
// Existing book/reference ports carry a whole captured definition. Other routes
// keep their original transport bounds; authorization still scans every value.
fn book_transport(path: &str) -> bool {
    matches!(
        path,
        "/api/v1/reference/transactions"
            | "/api/v1/reference/import"
            | "/api/v1/reference/masters/:kind"
            | "/api/v1/reference/masters/versions"
            | "/api/v1/reference/masters/record"
            | "/api/v1/reference/commits/:key"
            | "/api/v1/analytics/snapshots/:snapshot_id"
            | "/api/v1/analytics/results/:result_id"
            | "/api/v1/books/:book_id"
    )
}
/// Retained by the upgrade callback; quota is released even if upgrade fails.
#[derive(Clone)]
pub(crate) struct WsAccess {
    pub access: Arc<AccessControl>,
    pub context: AccessContext,
    pub _admission: Arc<Admission>,
}
/// Exact normalized allowed origins installed by the composition root.
#[derive(Clone, Default)]
pub(crate) struct AllowedOrigins(pub Vec<HeaderValue>);
/// Outer origin/preflight guard also runs before CorsLayer can short-circuit OPTIONS.
pub(crate) async fn guard_origin(
    State((access, origins)): State<(Arc<AccessControl>, AllowedOrigins)>,
    request: Request,
    next: Next,
) -> Response {
    if let Err(error) = check_origin(request.headers(), &origins) {
        return response(error);
    }
    match preflight(&request) {
        Err(error) => response(error),
        Ok(true) => match access.admit_attempt() {
            Ok(_permit) => next.run(request).await,
            Err(error) => response(error),
        },
        Ok(false) => next.run(request).await,
    }
}

pub(crate) fn response(error: AccessError) -> Response {
    let status = match error {
        AccessError::Unauthenticated => StatusCode::UNAUTHORIZED,
        AccessError::Forbidden => StatusCode::FORBIDDEN,
        AccessError::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
        AccessError::Quota => StatusCode::TOO_MANY_REQUESTS,
        _ => StatusCode::BAD_REQUEST,
    };
    tracing::warn!(target: "convex_server::access_audit", code = %error, status = status.as_u16(), "Access denied");
    let mut response = (
        status,
        Json(serde_json::json!({"error":error.to_string(),"code":error.to_string()})),
    )
        .into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    if status == StatusCode::UNAUTHORIZED {
        response
            .headers_mut()
            .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
    }
    if status == StatusCode::TOO_MANY_REQUESTS {
        response
            .headers_mut()
            .insert(header::RETRY_AFTER, HeaderValue::from_static("60"));
    }
    response
}
/// A handler's check that its caller holds `action` with `data` on `resources`, for what
/// the request names only once it is read. No access context is forbidden.
pub(crate) fn authorize_caller(
    access: &AccessControl,
    ctx: &Option<axum::Extension<AccessContext>>,
    action: Action,
    data: &[DataScope],
    resources: &[Resource],
) -> Result<(), AccessError> {
    let Some(axum::Extension(ctx)) = ctx else {
        return Err(AccessError::Forbidden);
    };
    access.authorize(ctx, action, data, resources)
}
/// [`authorize_caller`], refused as the access layer refuses: a handler's refusal is its
/// response.
#[allow(clippy::result_large_err)]
pub(crate) fn authorize_resources(
    access: &AccessControl,
    ctx: &Option<axum::Extension<AccessContext>>,
    action: Action,
    data: &[DataScope],
    resources: &[Resource],
) -> Result<(), Response> {
    authorize_caller(access, ctx, action, data, resources).map_err(response)
}
/// The stream's two paths.
pub(crate) fn is_stream_path(path: &str) -> bool {
    matches!(path, "/ws" | "/api/v1/ws")
}
/// The prefix of the subprotocol a browser page sends its bearer token in, base64url
/// without padding, since a browser WebSocket cannot send `Authorization`.
const BEARER_PROTOCOL_PREFIX: &str = "convex.bearer.";
/// A stream request's bearer token sent as a subprotocol. The entry is removed from the
/// offered protocols before the token is read, so no handler, log or reply sees it.
fn protocol_bearer(headers: &mut HeaderMap) -> Result<Option<BearerToken>, AccessError> {
    let mut offered = Vec::new();
    for value in headers.get_all(header::SEC_WEBSOCKET_PROTOCOL) {
        let value = value.to_str().map_err(|_| AccessError::InvalidRequest)?;
        offered.extend(value.split(',').map(str::trim).filter(|p| !p.is_empty()));
    }
    let bearers: Vec<&str> = offered
        .iter()
        .filter_map(|protocol| protocol.strip_prefix(BEARER_PROTOCOL_PREFIX))
        .collect();
    let encoded = match bearers.as_slice() {
        [] => return Ok(None),
        [one] => (*one).to_owned(),
        _ => return Err(AccessError::Unauthenticated),
    };
    let others = offered
        .iter()
        .filter(|protocol| !protocol.starts_with(BEARER_PROTOCOL_PREFIX))
        .copied()
        .collect::<Vec<_>>()
        .join(", ");
    headers.remove(header::SEC_WEBSOCKET_PROTOCOL);
    if !others.is_empty() {
        let others = HeaderValue::from_str(&others).map_err(|_| AccessError::InvalidRequest)?;
        headers.insert(header::SEC_WEBSOCKET_PROTOCOL, others);
    }
    use base64::Engine as _;
    let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(encoded)
        .map_err(|_| AccessError::Unauthenticated)?;
    let token = std::str::from_utf8(&decoded).map_err(|_| AccessError::Unauthenticated)?;
    BearerToken::parse(token).map(Some)
}
fn bearer(headers: &HeaderMap) -> Result<Option<BearerToken>, AccessError> {
    let mut values = headers.get_all(header::AUTHORIZATION).iter();
    let Some(first) = values.next() else {
        return Ok(None);
    };
    if values.next().is_some() {
        return Err(AccessError::Unauthenticated);
    }
    let value = first.to_str().map_err(|_| AccessError::Unauthenticated)?;
    let (scheme, token) = value.split_once(' ').ok_or(AccessError::Unauthenticated)?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return Err(AccessError::Unauthenticated);
    }
    Ok(Some(BearerToken::parse(token)?))
}
fn check_origin(headers: &HeaderMap, allowed: &AllowedOrigins) -> Result<(), AccessError> {
    let mut origins = headers.get_all(header::ORIGIN).iter();
    if let Some(origin) = origins.next() {
        if origins.next().is_some() || !allowed.0.contains(origin) {
            return Err(AccessError::Forbidden);
        }
    }
    Ok(())
}
fn preflight(request: &Request) -> Result<bool, AccessError> {
    if request.method() != Method::OPTIONS {
        return Ok(false);
    }
    if request.headers().get(header::ORIGIN).is_none() {
        return Err(AccessError::Forbidden);
    }
    let method = request
        .headers()
        .get(header::ACCESS_CONTROL_REQUEST_METHOD)
        .and_then(|v| v.to_str().ok())
        .ok_or(AccessError::Forbidden)?;
    if !["GET", "POST", "PUT", "DELETE", "HEAD"].contains(&method) {
        return Err(AccessError::Forbidden);
    }
    if let Some(value) = request
        .headers()
        .get(header::ACCESS_CONTROL_REQUEST_HEADERS)
    {
        let value = value.to_str().map_err(|_| AccessError::Forbidden)?;
        if value.split(',').any(|h| {
            ![
                "authorization",
                "content-type",
                "idempotency-key",
                "if-match",
            ]
            .contains(&h.trim().to_ascii_lowercase().as_str())
        }) {
            return Err(AccessError::Forbidden);
        }
    }
    Ok(true)
}
struct Requirement {
    action: Action,
    data: Vec<DataScope>,
    resources: Vec<Resource>,
    body_required: bool,
    inspect_output_resources: bool,
}
/// `params` are the matched route's path parameters; `query` its query parameters, which
/// only a route that names its resource there reads.
fn requirement(
    path: &str,
    method: &Method,
    params: &BTreeMap<String, String>,
    query: &BTreeMap<String, String>,
) -> Result<Requirement, AccessError> {
    use {Action::*, DataScope as D, ResourceKind as R};
    let read = method == Method::GET || method == Method::HEAD;
    let mut req = Requirement {
        action: Calculate,
        data: vec![D::Market, D::Results],
        resources: Vec::new(),
        body_required: !read,
        inspect_output_resources: true,
    };
    let mut exact = |kind, name: &str| -> Result<(), AccessError> {
        let value = params.get(name).ok_or(AccessError::Forbidden)?;
        req.resources.push(Resource::new(kind, value));
        Ok(())
    };
    match path {
        "/api/v1/bonds" | "/api/v1/bonds/batch" => {
            req.action = if read { ReferenceRead } else { ReferenceWrite };
            req.data = vec![D::Reference];
            if read {
                req.resources.push(Resource::new(R::Instrument, "*"));
            }
        }
        "/api/v1/bonds/:instrument_id" | "/api/v1/bonds/:instrument_id/versions/:version" => {
            exact(R::Instrument, "instrument_id")?;
            req.action = if read { ReferenceRead } else { ReferenceWrite };
            req.data = vec![D::Reference];
            req.body_required = method == Method::PUT;
        }
        "/api/v1/bonds/isin/:isin"
        | "/api/v1/bonds/cusip/:cusip"
        | "/api/v1/reference/resolve"
        | "/api/v1/reference/commits/:key" => {
            req.action = ReferenceRead;
            req.data = vec![D::Reference];
            req.resources.push(Resource::new(R::Instrument, "*"));
        }
        "/api/v1/reference/transactions" | "/api/v1/reference/import" => {
            req.action = ReferenceWrite;
            req.data = vec![D::Reference];
        }
        // Calendars and their approval: a calendar reprices any instrument that pins it, so
        // writing or reading its proposals needs wildcard instrument grants. A proposal's own
        // provenance names the server, so replies are not scanned: the body scan checks the
        // source a proposed calendar names, and a decision or listing checks the sources of
        // the calendars it reads. The approval policy names the role.
        "/api/v1/reference/calendars"
        | "/api/v1/reference/calendars/approve"
        | "/api/v1/reference/calendars/withdraw"
        | "/api/v1/reference/calendars/proposals"
        | "/api/v1/reference/calendars/holidays" => {
            req.action = if read { ReferenceRead } else { ReferenceWrite };
            req.data = vec![D::Reference];
            req.inspect_output_resources = false;
            req.resources.push(Resource::new(R::Instrument, "*"));
        }
        // Books keep their own listing and scope. A resource's history and its record are read
        // as its listing is, and the reply scan checks what each version names, a calendar's
        // source included.
        "/api/v1/reference/masters/:kind"
        | "/api/v1/reference/masters/versions"
        | "/api/v1/reference/masters/record" => {
            req.action = ReferenceRead;
            req.data = vec![D::Reference];
            req.resources.push(Resource::new(R::Instrument, "*"));
        }
        "/api/v1/quotes/:instrument_id" => {
            exact(R::Instrument, "instrument_id")?;
            req.action = MarketRead;
            req.data = vec![D::Reference, D::Market, D::Results];
            req.resources.push(Resource::new(R::Source, "*"));
            req.resources.push(Resource::new(R::Curve, "*"));
        }
        // A calculation from one level of a stored bond: it reads what a quote of it reads,
        // and its reply names each benchmark security it read.
        "/api/v1/bonds/:instrument_id/calculate" => {
            exact(R::Instrument, "instrument_id")?;
            req.data = vec![D::Reference, D::Market, D::Results];
            req.resources.push(Resource::new(R::Source, "*"));
            req.resources.push(Resource::new(R::Curve, "*"));
        }
        // They read the activated configuration's curves unless the request supplies them.
        "/api/v1/quote" | "/api/v1/batch/price" => {
            req.data.push(D::Reference);
            req.data.push(D::Market);
            req.resources.push(Resource::new(R::Source, "*"));
            req.resources.push(Resource::new(R::Curve, "*"));
        }
        // Stateless calculator: stores nothing, so it is a calculation, not a curve
        // write. Its `curve_id` is an echoed label, not a scoped curve.
        "/api/v1/curves/bootstrap" => {
            req.data = vec![D::Market];
            req.inspect_output_resources = false;
        }
        "/api/v1/curves" => {
            req.action = if read { MarketRead } else { CurveWrite };
            req.data = vec![D::Market];
            req.resources.push(Resource::new(R::Source, "*"));
            if read {
                req.resources.push(Resource::new(R::Curve, "*"));
            }
        }
        "/api/v1/curves/:curve_id"
        | "/api/v1/curves/:curve_id/zero/:tenor"
        | "/api/v1/curves/:curve_id/discount/:tenor"
        | "/api/v1/curves/:curve_id/forward/:t1/:t2" => {
            exact(R::Curve, "curve_id")?;
            req.action = if read { MarketRead } else { CurveWrite };
            req.data = vec![D::Market];
            req.resources.push(Resource::new(R::Source, "*"));
            req.body_required = false;
        }
        "/api/v1/runtime" | "/api/v1/dependencies" | "/api/v1/ws/status" | "/metrics" => {
            req.action = Operate;
            req.data = vec![D::Operations];
            req.body_required = false;
        }
        "/api/v1/runtime/results" => {
            req.action = ResultRead;
            req.data = vec![D::Results, D::Market, D::Reference];
            // A runtime record names only instruments and curves, and every one already
            // requires a wildcard grant, so inspection could refuse nothing the grant
            // allows. It would refuse a page over about 170 records: each names six
            // resources.
            req.inspect_output_resources = false;
            req.resources.extend([
                Resource::new(R::Instrument, "*"),
                Resource::new(R::Curve, "*"),
                Resource::new(R::Source, "*"),
            ]);
        }
        // Every curve group the runtime builds, or those an override would move, with the
        // observations and overrides each was built from. A trial sets nothing.
        "/api/v1/runtime/curves" | "/api/v1/market/overrides/trial" => {
            req.action = MarketRead;
            req.data = vec![D::Market];
            req.inspect_output_resources = false;
            req.resources.extend([
                Resource::new(R::Curve, "*"),
                Resource::new(R::Observable, "*"),
                Resource::new(R::Source, "*"),
            ]);
        }
        "/api/v1/runtime/valuation" => {
            req.data.push(D::Reference);
        }
        // Feed input, scoped by each event's instrument and source like other market writes.
        "/api/v1/market/quotes" => {
            req.action = CurveWrite;
            req.data = vec![D::Market];
        }
        // Rates-family observations, scoped by each event's key and source. A read is
        // scoped by the key it names, and the source when it names one; each source it
        // returns is checked against the reply.
        "/api/v1/market/observations" => {
            req.data = vec![D::Market];
            if read {
                req.action = MarketRead;
                req.body_required = false;
                let key = query.get("market_data_key").ok_or(AccessError::Forbidden)?;
                req.resources.push(Resource::new(R::Observable, key));
                if let Some(source) = query.get("source") {
                    req.resources.push(Resource::new(R::Source, source));
                }
            } else {
                req.action = CurveWrite;
            }
        }
        // The desk's marks, scoped by each bond and the desk's source the body names, as a
        // feed's are. Reading them back lists every desk-quoted bond, so it needs wildcard
        // grants, as the runtime's results do.
        "/api/v1/market/levels" => {
            req.data = vec![D::Market];
            if read {
                req.action = MarketRead;
                req.body_required = false;
                req.inspect_output_resources = false;
                req.resources.extend([
                    Resource::new(R::Instrument, "*"),
                    Resource::new(R::Source, "*"),
                ]);
            } else {
                req.action = LevelWrite;
            }
        }
        // Overrides and their approval, scoped by the bond, curve or observable the body
        // names; the approval policy names the role. A read lists a whole set, so it needs
        // wildcard grants. Replies name nothing the request did not, but for the curve group an
        // override breaks, which the handler checks.
        "/api/v1/market/overrides"
        | "/api/v1/market/overrides/propose"
        | "/api/v1/market/overrides/approve"
        | "/api/v1/market/overrides/withdraw" => {
            req.data = vec![D::Market];
            req.inspect_output_resources = false;
            if read {
                req.action = MarketRead;
                req.body_required = false;
                req.resources.extend([
                    Resource::new(R::Instrument, "*"),
                    Resource::new(R::Curve, "*"),
                    Resource::new(R::Observable, "*"),
                ]);
            } else {
                req.action = OverrideWrite;
            }
        }
        // Frozen market data sets. A freeze or a sign-off covers every bond, observable and
        // source the set holds, as a read of one does, so each needs wildcard grants.
        "/api/v1/market/sets"
        | "/api/v1/market/sets/curves"
        | "/api/v1/market/sets/index-levels"
        | "/api/v1/market/sets/freeze"
        | "/api/v1/market/sets/sign-off" => {
            req.data = vec![D::Market];
            req.action = if read { MarketRead } else { SetWrite };
            req.body_required = !read;
            req.inspect_output_resources = false;
            req.resources.extend([
                Resource::new(R::Instrument, "*"),
                Resource::new(R::Curve, "*"),
                Resource::new(R::Observable, "*"),
                Resource::new(R::Source, "*"),
            ]);
        }
        "/api/v1/approval-policies"
        | "/api/v1/approval-policies/approve"
        | "/api/v1/approval-policies/withdraw" => {
            req.action = if read { Operate } else { ConfigurationWrite };
            req.data = vec![D::Configuration];
            req.body_required = !read;
            req.inspect_output_resources = false;
            req.resources
                .push(Resource::new(R::Configuration, "approval-policies"));
        }
        // Clients' requests for quote. Reading them needs the book: each handler also
        // checks each request's book and bond, and leaves out what the caller cannot read.
        // A source sends requests and outcomes: the handler checks each request's source,
        // book and bond, so one the caller may not send refuses only itself.
        "/api/v1/rfqs" => {
            req.data = vec![D::Books, D::Reference];
            if read {
                req.action = BookRead;
                req.data.extend([D::Market, D::Results]);
                req.body_required = false;
            } else {
                req.action = RfqIngest;
            }
        }
        "/api/v1/rfqs/:rfq_key" => {
            req.action = BookRead;
            req.data = vec![D::Books, D::Reference, D::Market, D::Results];
            req.body_required = false;
        }
        "/api/v1/rfqs/:rfq_key/outcome" => {
            req.action = RfqIngest;
            req.data = vec![D::Books, D::Reference];
        }
        // A trader's answer reads what the request was priced from.
        "/api/v1/rfqs/:rfq_key/quote" | "/api/v1/rfqs/:rfq_key/pass" => {
            req.action = RfqRespond;
            req.data = vec![D::Books, D::Reference, D::Market, D::Results];
            req.body_required = path.ends_with("/quote");
        }
        "/api/v1/analytics"
        | "/api/v1/analytics/snapshots"
        | "/api/v1/analytics/snapshots/:snapshot_id/run/:calculation"
        | "/api/v1/analytics/snapshots/:snapshot_id"
        | "/api/v1/analytics/results/:result_id" => {
            if read {
                req.action = ResultRead;
            }
            // Complete supplied library contracts can contain every resource shape.
            // Until semantic per-operation scoping exists, require explicit broad
            // grants rather than relying on partial JSON-key scope discovery.
            req.data = vec![D::Reference, D::Market, D::Books, D::Results];
            // Every relevant resource already requires an explicit wildcard
            // grant. Large native reports need no partial key-based discovery;
            // the complete original entitlement is still rechecked on return.
            req.inspect_output_resources = false;
            req.resources.extend([
                Resource::new(R::Instrument, "*"),
                Resource::new(R::Curve, "*"),
                Resource::new(R::Source, "*"),
                Resource::new(R::Book, "*"),
            ]);
        }
        "/api/v1/analytics/curves" | "/api/v1/analytics/fixings" => {
            req.action = CurveWrite;
            req.data = vec![D::Market];
            req.resources
                .extend([Resource::new(R::Curve, "*"), Resource::new(R::Source, "*")]);
        }
        "/api/v1/configuration/schema" | "/api/v1/configuration/diff" => {
            req.action = Operate;
            req.data = vec![D::Configuration];
        }
        // Validation runs real fixtures over reference and market inputs; it writes nothing.
        "/api/v1/configuration/validate" => {
            req.action = Operate;
            req.data = vec![D::Configuration, D::Reference, D::Market];
        }
        "/api/v1/configuration/:id/history"
        | "/api/v1/configuration/:id/versions/:version"
        | "/api/v1/configuration/:id/diff" => {
            exact(R::Configuration, "id")?;
            req.action = Operate;
            req.data = vec![D::Configuration];
        }
        "/api/v1/configuration/:id/stage"
        | "/api/v1/configuration/:id/activate"
        | "/api/v1/configuration/:id/rollback" => {
            exact(R::Configuration, "id")?;
            req.action = ConfigurationWrite;
            req.data = vec![D::Configuration, D::Reference, D::Market];
        }
        "/api/v1/configuration/:id" => {
            exact(R::Configuration, "id")?;
            req.action = Operate;
            req.data = vec![D::Configuration, D::Reference, D::Market];
        }
        "/ws" | "/api/v1/ws" => {
            req.action = Stream;
            req.data.clear();
            req.body_required = false;
        }
        "/api/v1/books" => {
            req.action = BookRead;
            req.data = vec![D::Books];
            req.resources.push(Resource::new(R::Book, "*"));
        }
        "/api/v1/books/:book_id"
        | "/api/v1/books/:book_id/versions/:version"
        | "/api/v1/books/:book_id/history" => {
            exact(R::Book, "book_id")?;
            req.action = if read { BookRead } else { BookWrite };
            req.data = vec![D::Books];
            req.body_required = !read;
        }
        // Retiring writes the stored positions again; the handler checks each instrument.
        "/api/v1/books/:book_id/retire" => {
            exact(R::Book, "book_id")?;
            req.action = BookWrite;
            req.data = vec![D::Books];
            req.body_required = false;
        }
        // A book's limits: reads need the book (each handler also checks every instrument
        // a set or status names); every write needs `LimitWrite` on the book.
        "/api/v1/books/:book_id/limits"
        | "/api/v1/books/:book_id/limits/versions/:version"
        | "/api/v1/books/:book_id/limits/history"
        | "/api/v1/books/:book_id/limits/proposal" => {
            exact(R::Book, "book_id")?;
            req.action = if read { BookRead } else { LimitWrite };
            req.data = vec![D::Books];
        }
        "/api/v1/books/:book_id/limits/proposal/approve"
        | "/api/v1/books/:book_id/limits/proposal/withdraw" => {
            exact(R::Book, "book_id")?;
            req.action = LimitWrite;
            req.data = vec![D::Books];
            req.body_required = false;
        }
        // Status reads the book, its results and priced terms, and returns market values. A
        // pre-trade check reads the same and stores nothing; the body scan covers each
        // proposed `instrument_id`, and the handler each instrument it resolves. Records
        // show what status showed when each was recorded; the handler checks each
        // instrument a record names.
        "/api/v1/books/:book_id/limits/status"
        | "/api/v1/books/:book_id/limits/check"
        | "/api/v1/books/:book_id/limits/records" => {
            exact(R::Book, "book_id")?;
            req.action = BookRead;
            req.data = vec![D::Books, D::Results, D::Reference, D::Market];
        }
        // Acknowledgements reveal a limit's status, so each reads status's data, and
        // each handler applies status's read rule. Acknowledging and withdrawing need
        // `LimitWrite` on the book; the handler also checks it on the limit's instruments.
        "/api/v1/books/:book_id/limits/acknowledgements"
        | "/api/v1/books/:book_id/limits/acknowledgements/withdraw" => {
            exact(R::Book, "book_id")?;
            req.action = if read { BookRead } else { LimitWrite };
            req.data = vec![D::Books, D::Results, D::Reference, D::Market];
        }
        "/api/v1/books/:book_id/limits/acknowledgements/versions/:version"
        | "/api/v1/books/:book_id/limits/acknowledgements/history" => {
            exact(R::Book, "book_id")?;
            req.action = BookRead;
            req.data = vec![D::Books, D::Results, D::Reference, D::Market];
        }
        // A close reads what status reads and records each position's value: taking one
        // needs `BookClose` on the book, and the handler checks it on each instrument the
        // book holds. Reading a close or P&L since it needs status's read rule, and each
        // handler checks every instrument the book and the close hold. Every instrument a
        // response names is one of those, so the response is not scanned again: P&L can list
        // each of the close's and the book's, more than the scan admits.
        "/api/v1/books/:book_id/close"
        | "/api/v1/books/:book_id/close/versions/:version"
        | "/api/v1/books/:book_id/pnl" => {
            exact(R::Book, "book_id")?;
            req.action = if read { BookRead } else { BookClose };
            req.data = vec![D::Books, D::Results, D::Reference, D::Market];
            req.body_required = false;
            req.inspect_output_resources = false;
        }
        "/api/v1/etf/inav"
        | "/api/v1/etf/inav/batch"
        | "/api/v1/etf/sec-yield"
        | "/api/v1/etf/basket"
        | "/api/v1/etf/basket/analyze"
        | "/api/v1/portfolio/analytics"
        | "/api/v1/portfolio/analytics/batch"
        | "/api/v1/portfolio/duration-contribution"
        | "/api/v1/portfolio/key-rate-duration"
        | "/api/v1/portfolio/risk-contributions"
        | "/api/v1/portfolio/buckets/sector"
        | "/api/v1/portfolio/buckets/rating"
        | "/api/v1/portfolio/buckets/maturity"
        | "/api/v1/portfolio/buckets/custom"
        | "/api/v1/portfolio/buckets"
        | "/api/v1/benchmark/compare"
        | "/api/v1/benchmark/active-weights"
        | "/api/v1/benchmark/tracking-error"
        | "/api/v1/benchmark/attribution"
        | "/api/v1/liquidity/metrics"
        | "/api/v1/liquidity/distribution"
        | "/api/v1/liquidity/analysis"
        | "/api/v1/credit/quality"
        | "/api/v1/credit/migration-risk"
        | "/api/v1/credit/analysis" => {
            req.resources.push(Resource::new(R::Source, "*"));
        }
        // New endpoints must explicitly state their access contract before they can run.
        _ => return Err(AccessError::Forbidden),
    }
    Ok(req)
}
/// Most identities one request's scope extraction collects.
const MAX_REQUEST_SCOPES: usize = 1_024;
/// Most distinct identities one large document's scope extraction collects: a reference
/// command or listing can hold curve definitions of 1,024 keys each.
const MAX_DOCUMENT_SCOPES: usize = 65_536;

/// Scope extraction visits at most 65536 JSON nodes and collects at most 1024 identities.
/// Original bytes are forwarded, preserving financial number/decimal representation.
pub(crate) fn resources(value: &serde_json::Value) -> Result<Vec<Resource>, AccessError> {
    resources_bounded(value, false)
}
/// With `book`, a large document: at most 1,048,576 JSON nodes, and each identity counted
/// once, up to 65,536.
fn resources_bounded(value: &serde_json::Value, book: bool) -> Result<Vec<Resource>, AccessError> {
    fn put(
        result: &mut Vec<Resource>,
        seen: &mut BTreeSet<(ResourceKind, String)>,
        resource: Resource,
        book: bool,
    ) -> Result<(), AccessError> {
        if book && !seen.insert((resource.kind, resource.id.clone())) {
            return Ok(());
        }
        let most = if book {
            MAX_DOCUMENT_SCOPES
        } else {
            MAX_REQUEST_SCOPES
        };
        if result.len() >= most {
            return Err(AccessError::InvalidRequest);
        }
        result.push(resource);
        Ok(())
    }
    /// A named identity: a valid id, never the wildcard.
    fn put_named(
        result: &mut Vec<Resource>,
        seen: &mut BTreeSet<(ResourceKind, String)>,
        kind: ResourceKind,
        id: &str,
        book: bool,
    ) -> Result<(), AccessError> {
        if !super::policy::valid_id(id) || id == "*" {
            return Err(AccessError::InvalidRequest);
        }
        put(result, seen, Resource::new(kind, id), book)
    }
    let maximum = if book {
        MAX_BOOK_RESPONSE_VALUES
    } else {
        65536
    };
    let mut seen = BTreeSet::new();
    let mut frontier = vec![value];
    let mut count = 0usize;
    let mut result = Vec::new();
    while let Some(value) = frontier.pop() {
        count = count.saturating_add(1);
        if count > maximum {
            return Err(AccessError::InvalidRequest);
        }
        match value {
            serde_json::Value::Object(map) => {
                // A retained calculation definition may contain whole private
                // books. This also protects reads through reference receipts.
                if map.get("kind").and_then(|v| v.as_str()) == Some("calculation")
                    && map
                        .get("definition")
                        .and_then(|v| v.get("calculations"))
                        .is_some_and(|v| v.is_object())
                {
                    for resource in [
                        Resource::new(ResourceKind::Instrument, "*"),
                        Resource::new(ResourceKind::Curve, "*"),
                        Resource::new(ResourceKind::Source, "*"),
                        Resource::new(ResourceKind::Book, "*"),
                    ] {
                        put(&mut result, &mut seen, resource, book)?;
                    }
                }
                // Canonical InputVersion uses kind/id for calibration dependencies.
                if let (Some(kind), Some(id)) = (
                    map.get("kind").and_then(|v| v.as_str()),
                    map.get("id").and_then(|v| v.as_str()),
                ) {
                    let kind = match kind {
                        "instrument" => Some(ResourceKind::Instrument),
                        "curve" => Some(ResourceKind::Curve),
                        _ => None,
                    };
                    if let Some(kind) = kind {
                        put_named(&mut result, &mut seen, kind, id, book)?;
                    }
                }
                for (key, value) in map {
                    let kind = match key.as_str() {
                        "instrument_id" | "security_id" => Some(ResourceKind::Instrument),
                        "portfolio_id" | "book_id" => Some(ResourceKind::Book),
                        "curve_id" => Some(ResourceKind::Curve),
                        "discount_curve_id"
                        | "benchmark_curve_id"
                        | "government_curve_id"
                        | "forward_curve_id" => Some(ResourceKind::Curve),
                        "etf_id" => Some(ResourceKind::Etf),
                        "source" => Some(ResourceKind::Source),
                        "market_data_key" => Some(ResourceKind::Observable),
                        _ => None,
                    };
                    if let Some(kind) = match key.as_str() {
                        "required_curves" => Some(ResourceKind::Curve),
                        "instrument_ids" => Some(ResourceKind::Instrument),
                        // A fallback chain's; an ICMA quotation's `sources` are pins.
                        "sources" if value.is_array() => Some(ResourceKind::Source),
                        _ => None,
                    } {
                        let ids = value.as_array().ok_or(AccessError::InvalidRequest)?;
                        for value in ids {
                            let id = value.as_str().ok_or(AccessError::InvalidRequest)?;
                            put_named(&mut result, &mut seen, kind, id, book)?;
                        }
                    }
                    if let (Some(kind), Some(id)) = (kind, value.as_str()) {
                        put_named(&mut result, &mut seen, kind, id, book)?;
                    }
                    frontier.push(value);
                }
            }
            serde_json::Value::Array(array) => frontier.extend(array.iter()),
            _ => {}
        }
        if frontier.len() > maximum {
            return Err(AccessError::InvalidRequest);
        }
    }
    Ok(result)
}
pub(crate) async fn enforce(
    State(access): State<Arc<AccessControl>>,
    mut request: Request,
    next: Next,
) -> Response {
    let book = request
        .extensions()
        .get::<MatchedPath>()
        .is_some_and(|path| book_transport(path.as_str()));
    match enforce_inner(&access, &mut request).await {
        Err(error) => response(error),
        Ok(None) => StatusCode::NO_CONTENT.into_response(),
        Ok(Some((ctx, req, admission))) => {
            let websocket = is_stream_path(request.uri().path());
            request.headers_mut().remove(header::AUTHORIZATION);
            request.extensions_mut().insert(ctx.clone());
            // CPU handlers retain this same admission until their blocking work
            // actually exits, including when the HTTP caller disconnects.
            request.extensions_mut().insert(admission.clone());
            if websocket {
                request.extensions_mut().insert(WsAccess {
                    access: access.clone(),
                    context: ctx.clone(),
                    _admission: admission.clone(),
                });
            }
            // Ownership is transferred after extraction; no credential reaches handlers/log layers.
            let mut result = next.run(request).await;
            if !websocket && !req.data.is_empty() && !access.is_local_development() {
                if let Err(error) = access.authorize(&ctx, req.action, &req.data, &req.resources) {
                    return response(error);
                }
                if result.status().is_success()
                    && req.inspect_output_resources
                    && result
                        .headers()
                        .get(header::CONTENT_TYPE)
                        .and_then(|v| v.to_str().ok())
                        .is_some_and(|v| v.starts_with("application/json"))
                {
                    let body = std::mem::replace(result.body_mut(), Body::empty());
                    let bytes = match tokio::time::timeout(
                        Duration::from_secs(3),
                        to_bytes(
                            body,
                            if book {
                                MAX_BOOK_RESPONSE
                            } else {
                                MAX_RESPONSE
                            },
                        ),
                    )
                    .await
                    {
                        Ok(Ok(bytes)) => bytes,
                        _ => return response(AccessError::Unavailable),
                    };
                    let scopes = match strict_json(&bytes).and_then(|v| {
                        if book {
                            resources_bounded(&v, true)
                        } else {
                            resources(&v)
                        }
                    }) {
                        Ok(scopes) => scopes,
                        Err(_) => return response(AccessError::Unavailable),
                    };
                    let mut data = req.data.clone();
                    if scopes
                        .iter()
                        .any(|r| r.kind == ResourceKind::Book && r.id == "*")
                    {
                        for scope in [
                            DataScope::Reference,
                            DataScope::Market,
                            DataScope::Books,
                            DataScope::Results,
                        ] {
                            if !data.contains(&scope) {
                                data.push(scope);
                            }
                        }
                    }
                    let mut required = req.resources.clone();
                    required.extend(scopes);
                    if let Err(error) = access.authorize(&ctx, req.action, &data, &required) {
                        return response(error);
                    }
                    *result.body_mut() = Body::from(bytes);
                }
            }
            result
                .headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            tracing::info!(target: "convex_server::access_audit", policy_version = access.policy_version(), subject = ?ctx.subject_fingerprint(), action = ?req.action, status = result.status().as_u16(), "Access admitted");
            drop(admission);
            result
        }
    }
}
async fn enforce_inner(
    access: &Arc<AccessControl>,
    request: &mut Request,
) -> Result<Option<(AccessContext, Requirement, Arc<Admission>)>, AccessError> {
    if request.uri().to_string().len() > 4096 {
        return Err(AccessError::InvalidRequest);
    }
    let permit = access.admit_attempt()?;
    let origins = request
        .extensions()
        .get::<AllowedOrigins>()
        .cloned()
        .unwrap_or_default();
    check_origin(request.headers(), &origins)?;
    if preflight(request)? {
        return Ok(None);
    }
    let matched = request
        .extensions()
        .get::<MatchedPath>()
        .map(|p| p.as_str().to_owned());
    let public = matched.as_deref().is_some_and(|path| {
        [
            "/live",
            "/health",
            "/api/v1/health",
            "/ready",
            "/strategy-ready",
        ]
        .contains(&path)
    }) && (request.method() == Method::GET || request.method() == Method::HEAD);
    if public {
        // Public probes hold an in-flight permit like every request. They verify no
        // credential, so no per-minute window counts them.
        let ctx = AccessContext {
            identity: None,
            token: None,
            local: true,
            verified_at: std::time::Instant::now(),
        };
        let req = Requirement {
            action: Action::Operate,
            data: Vec::new(),
            resources: Vec::new(),
            body_required: false,
            inspect_output_resources: true,
        };
        return Ok(Some((
            ctx,
            req,
            Arc::new(Admission {
                access: access.clone(),
                subject: None,
                session: false,
                _permit: permit,
            }),
        )));
    }
    // A browser page sends its token as a subprotocol, which only the stream reads.
    let header_token = bearer(request.headers())?;
    let websocket = matched.as_deref().is_some_and(is_stream_path);
    let protocol_token = if websocket {
        protocol_bearer(request.headers_mut())?
    } else {
        None
    };
    let token = match (header_token, protocol_token) {
        (Some(_), Some(_)) => return Err(AccessError::InvalidRequest),
        (header, protocol) => header.or(protocol),
    };
    let ctx = tokio::time::timeout(Duration::from_secs(3), access.authenticate(token))
        .await
        .map_err(|_| AccessError::Unavailable)??;
    let path = matched.as_deref().ok_or(AccessError::Forbidden)?;
    let (mut parts, body) = std::mem::replace(request, Request::new(Body::empty())).into_parts();
    let params = RawPathParams::from_request_parts(&mut parts, &())
        .await
        .ok()
        .map(|p| {
            p.iter()
                .map(|(k, v)| (k.to_owned(), v.to_owned()))
                .collect()
        })
        .unwrap_or_default();
    *request = Request::from_parts(parts, body);
    let query = Query::<BTreeMap<String, String>>::try_from_uri(request.uri())
        .map(|Query(query)| query)
        .unwrap_or_default();
    let mut req = requirement(path, request.method(), &params, &query)?;
    access.authorize(&ctx, req.action, &req.data, &req.resources)?;
    let admission = Arc::new(access.admit(&ctx, websocket, permit)?);
    if req.body_required && !access.is_local_development() {
        let body = std::mem::replace(request.body_mut(), Body::empty());
        let book = book_transport(path);
        let limit = if book {
            8 * 1024 * 1024
        } else if path.starts_with("/api/v1/configuration/") {
            MAX_CONFIGURATION_REQUEST
        } else {
            MAX_BODY
        };
        let bytes = tokio::time::timeout(Duration::from_secs(3), to_bytes(body, limit))
            .await
            .map_err(|_| AccessError::InvalidRequest)?
            .map_err(|_| AccessError::InvalidRequest)?;
        let value = strict_json(&bytes)?;
        let mut scopes = if book {
            resources_bounded(&value, true)?
        } else {
            resources(&value)?
        };
        if path == "/api/v1/curves/bootstrap" {
            scopes.retain(|s| s.kind != ResourceKind::Curve);
        }
        // Ingest answers each request for quote on its own, its source, book and bond
        // included, so one the caller may not send refuses only itself.
        if path == "/api/v1/rfqs" {
            scopes.retain(|s| !matches!(s.kind, ResourceKind::Book | ResourceKind::Instrument));
        }
        // An import file wraps the same transaction in its envelope's `command`.
        let command = match path {
            "/api/v1/reference/transactions" => Some(&value),
            "/api/v1/reference/import" => value.get("command"),
            _ => None,
        };
        if let Some(command) = command.filter(|c| {
            c.get("master_changes")
                .and_then(|v| v.as_array())
                .is_some_and(|a| !a.is_empty())
        }) {
            req.resources
                .push(Resource::new(ResourceKind::Instrument, "*"));
            if command
                .get("master_changes")
                .and_then(|v| v.as_array())
                .is_some_and(|items| {
                    items.iter().any(|i| {
                        i.pointer("/definition/kind").and_then(|v| v.as_str())
                            == Some("calculation")
                    })
                })
            {
                req.data
                    .extend([DataScope::Market, DataScope::Books, DataScope::Results]);
                req.resources.extend([
                    Resource::new(ResourceKind::Book, "*"),
                    Resource::new(ResourceKind::Curve, "*"),
                    Resource::new(ResourceKind::Source, "*"),
                ]);
            }
        }
        if scopes.iter().any(|s| s.kind == ResourceKind::Book)
            && !req.data.contains(&DataScope::Books)
        {
            req.data.push(DataScope::Books);
        }
        req.resources.extend(scopes);
        access.authorize(&ctx, req.action, &req.data, &req.resources)?;
        *request.body_mut() = Body::from(bytes);
    }
    Ok(Some((ctx, req, admission)))
}
/// Reject duplicate JSON members at every depth rather than letting different parsers disagree.
pub(crate) fn strict_json(bytes: &[u8]) -> Result<serde_json::Value, AccessError> {
    use serde::Deserialize;
    struct Unique(serde_json::Value);
    impl<'de> Deserialize<'de> for Unique {
        fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            struct Visitor;
            impl<'de> serde::de::Visitor<'de> for Visitor {
                type Value = Unique;
                fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                    f.write_str("bounded unambiguous JSON")
                }
                fn visit_bool<E: serde::de::Error>(self, v: bool) -> Result<Unique, E> {
                    Ok(Unique(v.into()))
                }
                fn visit_i64<E: serde::de::Error>(self, v: i64) -> Result<Unique, E> {
                    Ok(Unique(v.into()))
                }
                fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<Unique, E> {
                    Ok(Unique(v.into()))
                }
                fn visit_f64<E: serde::de::Error>(self, v: f64) -> Result<Unique, E> {
                    serde_json::Number::from_f64(v)
                        .map(|n| Unique(n.into()))
                        .ok_or_else(|| E::custom("nonfinite JSON"))
                }
                fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Unique, E> {
                    Ok(Unique(v.into()))
                }
                fn visit_string<E: serde::de::Error>(self, v: String) -> Result<Unique, E> {
                    Ok(Unique(v.into()))
                }
                fn visit_unit<E: serde::de::Error>(self) -> Result<Unique, E> {
                    Ok(Unique(serde_json::Value::Null))
                }
                fn visit_seq<A: serde::de::SeqAccess<'de>>(
                    self,
                    mut seq: A,
                ) -> Result<Unique, A::Error> {
                    let mut values = Vec::new();
                    while let Some(Unique(value)) = seq.next_element()? {
                        if values.len() >= 65536 {
                            return Err(serde::de::Error::custom("JSON capacity"));
                        }
                        values.push(value);
                    }
                    Ok(Unique(values.into()))
                }
                fn visit_map<A: serde::de::MapAccess<'de>>(
                    self,
                    mut map: A,
                ) -> Result<Unique, A::Error> {
                    let mut values = serde_json::Map::new();
                    while let Some(key) = map.next_key::<String>()? {
                        if values.len() >= 65536 || values.contains_key(&key) {
                            return Err(serde::de::Error::custom("ambiguous JSON"));
                        }
                        let Unique(value) = map.next_value()?;
                        values.insert(key, value);
                    }
                    Ok(Unique(values.into()))
                }
            }
            deserializer.deserialize_any(Visitor)
        }
    }
    serde_json::from_slice::<Unique>(bytes)
        .map(|v| v.0)
        .map_err(|_| AccessError::InvalidRequest)
}
