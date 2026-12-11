//! Book limit sets and their status.
//!
//! A book's limits are one `MasterKey::LimitSet` record per book in the reference
//! repository, as books are: compare-and-set versions, history, idempotency receipts and
//! backup. Under required access a change needs two subjects: one proposes it
//! (`MasterKey::LimitProposal`), and a different one approves it, which commits the set and
//! closes the proposal in one transaction. Under local development requests carry no
//! subject, so a change commits in one step, recorded as `local-development`.
//!
//! Status is evaluated on request against the current Live results by
//! `convex_engine::limits::evaluate_limits`. A position without an accepted result makes
//! the limits that read market data `unknown`; it never refuses the request.
//!
//! A pre-trade check evaluates a book with proposed changes applied the
//! same way, and stores nothing.
//!
//! A limit may carry a temporary excess, changed through the same proposal.
//! Its expiry is checked here, against the time of the proposal and of the approval; an
//! excess a change leaves exactly as the current set holds it is not, because a set is
//! replaced whole and a change to one limit carries the others.
#![forbid(unsafe_code)]
#![deny(
    unused_must_use,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic
)]
// Internal early-return errors are the finished HTTP response itself.
#![allow(clippy::result_large_err)]

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use axum::extract::rejection::{JsonRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use convex_core::contracts::{
    ExactDecimal, InstrumentId, RequestId, SnapshotId, SourceId, UtcTimestamp, ValuationSubject,
    Version,
};
use convex_engine::book_close::{recorded_calendar_versions, RecordedCalendars};
use convex_engine::calendars::ResolvedCalendar;
use convex_engine::limits::{evaluate_limits, LimitBook, LimitPosition, LimitTerms};
use convex_engine::ports::approval::ApprovalRule;
use convex_engine::ports::book_close::CurveVersion;
use convex_engine::ports::limits::{
    excess_expiry, validate_limits, LimitAcknowledgement, LimitDefinition, LimitEvaluation,
    LimitExcess, LimitId, LimitMeasure, LimitMember, LimitProposalClosure, LimitProposalDefinition,
    LimitSetDefinition, LimitStatus, UnknownReason,
};
use convex_engine::ports::output::BondQuoteOutput;
use convex_engine::ports::reference_data::BondReferenceData;
use convex_engine::ports::reference_master::*;
use convex_engine::ports::reference_repository::*;
use convex_engine::ports::runtime::PublishedValuation;
use convex_engine::ports::storage::{AuditStore, MAX_ENTITY_PAGE};
use serde::{Deserialize, Serialize};

use crate::access::{recorded_subject, AccessContext, Action, DataScope, Resource, ResourceKind};
use crate::books::{
    accepted_runtime_results, book_id, book_of, in_force, optional_expected, resolve_rows,
    rows_rejected, too_large, typed_error, RowError, RowRequest, MAX_ROW_ERRORS,
};
use crate::handlers::AppState;
use crate::limit_monitor::{AcknowledgementInForce, LIMIT_STATUS_ENTITY, LIMIT_STATUS_EVENT};
use crate::reference::{expected_version, key, now, reference_error, with_reference_version};

/// Largest page of limit set or proposal history.
pub(crate) const MAX_HISTORY_PAGE: usize = 500;
/// Source recorded on every limit set and proposal.
const LIMITS_API: &str = "limits-api";
/// Rows one pre-trade check takes.
pub(crate) const MAX_CHECK_ROWS: usize = 256;
/// What status and a check read: the book, its results and priced terms, and market values.
pub(crate) const STATUS_DATA: &[DataScope] = &[
    DataScope::Books,
    DataScope::Results,
    DataScope::Reference,
    DataScope::Market,
];

// =============================================================================
// ERRORS AND SHARED CHECKS
// =============================================================================

pub(crate) fn conflict(code: &'static str, message: &str) -> Response {
    typed_error(StatusCode::CONFLICT, code, message)
}

pub(crate) fn set_of(record: &MasterRecord) -> Result<&LimitSetDefinition, ReferenceError> {
    match &record.definition {
        MasterDefinition::LimitSet(set) => Ok(set),
        _ => Err(ReferenceError::Unsupported("not a limit set")),
    }
}

fn proposal_of(record: &MasterRecord) -> Result<&LimitProposalDefinition, ReferenceError> {
    match &record.definition {
        MasterDefinition::LimitProposal(proposal) => Ok(proposal),
        _ => Err(ReferenceError::Unsupported("not a limit proposal")),
    }
}

/// The refusal of a generic reference write, or commit read, that names a limit set,
/// proposal or acknowledgements: the two-subject rule and the limit routes' instrument
/// checks hold only there.
pub(crate) fn limits_route_required() -> Response {
    typed_error(
        StatusCode::FORBIDDEN,
        "LIMITS_ROUTE_REQUIRED",
        "limit sets, proposals and acknowledgements are read and written only through /api/v1/books/{book_id}/limits",
    )
}

/// The instruments a limit names, which the response scan does not read.
pub(crate) fn named_instruments(limits: &[LimitDefinition]) -> impl Iterator<Item = &InstrumentId> {
    limits.iter().filter_map(|limit| match &limit.measure {
        LimitMeasure::Face {
            instrument: LimitMember::One(id),
        } => Some(id),
        _ => None,
    })
}

/// A limit set or status names instruments in fields the access layer's response scan
/// does not read, so the caller must hold the action on the book and on each instrument.
pub(crate) fn authorize(
    state: &AppState,
    ctx: &Option<Extension<AccessContext>>,
    action: Action,
    data: &[DataScope],
    book: &BookId,
    instruments: impl IntoIterator<Item = String>,
) -> Result<(), Response> {
    let mut seen = BTreeSet::new();
    let mut resources = vec![Resource::new(ResourceKind::Book, book.as_str())];
    for id in instruments {
        if seen.insert(id.clone()) {
            resources.push(Resource::new(ResourceKind::Instrument, id));
        }
    }
    crate::access::http::authorize_resources(&state.access, ctx, action, data, &resources)
}

/// Reading limits needs `BookRead` on the book, each position's instrument and each
/// instrument a limit names: a status names instruments, and so may a set.
pub(crate) async fn authorize_read(
    state: &AppState,
    ctx: &Option<Extension<AccessContext>>,
    data: &[DataScope],
    book: &BookId,
    limits: &[LimitDefinition],
) -> Result<Option<MasterRecord>, Response> {
    let named = named_instruments(limits).map(|id| id.as_str().to_owned());
    authorize_book_read(state, ctx, data, book, named).await
}

/// `BookRead` on the book, each instrument it holds now and each of `named`. Returns the
/// book's current record.
pub(crate) async fn authorize_book_read(
    state: &AppState,
    ctx: &Option<Extension<AccessContext>>,
    data: &[DataScope],
    book: &BookId,
    named: impl IntoIterator<Item = String>,
) -> Result<Option<MasterRecord>, Response> {
    let record = state
        .engine
        .reference_repository()
        .get_master(&MasterKey::Book(book.clone()))
        .await
        .map_err(reference_error)?;
    let positions = match &record {
        Some(record) => book_of(record)
            .map_err(reference_error)?
            .positions
            .as_slice(),
        None => &[],
    };
    let instruments = positions
        .iter()
        .map(|p| p.instrument_id.as_str().to_owned())
        .chain(named);
    authorize(state, ctx, Action::BookRead, data, book, instruments)?;
    Ok(record)
}

/// Writing names each instrument the limits name, so the writer must hold each of them.
pub(crate) fn authorize_write(
    state: &AppState,
    ctx: &Option<Extension<AccessContext>>,
    book: &BookId,
    limits: &[LimitDefinition],
) -> Result<(), Response> {
    let instruments = named_instruments(limits).map(|id| id.as_str().to_owned());
    authorize(
        state,
        ctx,
        Action::LimitWrite,
        &[DataScope::Books],
        book,
        instruments,
    )
}

/// A change replaces the current set, dropping each limit it leaves out, so the caller
/// must hold each instrument the current set names as well as those the change names.
fn authorize_replaced(
    state: &AppState,
    ctx: &Option<Extension<AccessContext>>,
    book: &BookId,
    set: Option<&MasterRecord>,
) -> Result<(), Response> {
    match set {
        Some(record) => authorize_write(
            state,
            ctx,
            book,
            &set_of(record).map_err(reference_error)?.limits,
        ),
        None => Ok(()),
    }
}

/// Each excess `limits` adds or changes against the set they replace: one the current set
/// does not hold on the same limit exactly so.
fn new_excesses<'a>(
    limits: &'a [LimitDefinition],
    set: Option<&MasterRecord>,
) -> Result<Vec<&'a LimitExcess>, Response> {
    let replaced = match set {
        Some(record) => set_of(record).map_err(reference_error)?.limits.as_slice(),
        None => &[],
    };
    Ok(limits
        .iter()
        .filter_map(|limit| {
            let excess = limit.excess.as_ref()?;
            let kept = replaced
                .iter()
                .any(|old| old.limit_id == limit.limit_id && old.excess.as_ref() == Some(excess));
            (!kept).then_some(excess)
        })
        .collect())
}

/// Each excess a proposal adds or changes expires after the proposal, and at most
/// thirty days after it.
fn check_new_excesses(
    limits: &[LimitDefinition],
    set: Option<&MasterRecord>,
    at: UtcTimestamp,
) -> Result<(), Response> {
    for excess in new_excesses(limits, set)? {
        excess_expiry(at, excess.expires_at).map_err(reference_error)?;
    }
    Ok(())
}

/// One microsecond after `time`: a closed proposal's end must follow its start.
pub(crate) fn after(time: UtcTimestamp) -> Result<UtcTimestamp, ReferenceError> {
    UtcTimestamp::from_datetime(time.datetime() + chrono::Duration::microseconds(1))
        .map_err(|_| ReferenceError::Unavailable)
}

/// The commit time: now, but never before a record the commit replaces, so a wall clock
/// that steps back cannot refuse the write.
pub(crate) fn commit_time(
    floor: impl IntoIterator<Item = UtcTimestamp>,
) -> Result<UtcTimestamp, ReferenceError> {
    Ok(floor.into_iter().fold(now()?, UtcTimestamp::max))
}

pub(crate) fn evidence(idempotency_key: &RequestId) -> Result<ReferenceProvenance, ReferenceError> {
    Ok(ReferenceProvenance {
        source: SourceId::new(LIMITS_API)
            .map_err(|_| ReferenceError::InvalidInput("limits source"))?,
        evidence_reference: format!("limits-api:{idempotency_key}"),
    })
}

pub(crate) async fn current(
    repo: &dyn ReferenceRepository,
    key: MasterKey,
) -> Result<Option<MasterRecord>, ReferenceError> {
    repo.get_master(&key).await
}

/// The book a limit write is for: it must exist, and a retired book takes only a set
/// that clears its limits, which frees its place under `MAX_WATCHED_BOOKS`.
async fn book_for_limits(
    repo: &dyn ReferenceRepository,
    book: &BookId,
    limits: &[LimitDefinition],
) -> Result<(), Response> {
    let record = current(repo, MasterKey::Book(book.clone()))
        .await
        .map_err(reference_error)?;
    if limits.is_empty() {
        record.ok_or_else(|| reference_error(ReferenceError::NotFound))?;
    } else {
        in_force(record)?;
    }
    Ok(())
}

/// A book's current limit set, when it has one, and the book in force, once the caller
/// may read status for the book and every instrument the set names. A retired book is
/// refused before a missing set, so it is `409 BOOK_RETIRED` with limits or without.
async fn limited_book(
    state: &AppState,
    ctx: &Option<Extension<AccessContext>>,
    book: &BookId,
) -> Result<(Option<MasterRecord>, MasterRecord), Response> {
    let (set_record, book_record) = limited_book_record(state, ctx, book).await?;
    Ok((set_record, in_force(book_record)?))
}

/// [`limited_book`] before the retirement check, for a write whose exact retry must still
/// get its receipt.
pub(crate) async fn limited_book_record(
    state: &AppState,
    ctx: &Option<Extension<AccessContext>>,
    book: &BookId,
) -> Result<(Option<MasterRecord>, Option<MasterRecord>), Response> {
    let repo: &dyn ReferenceRepository = state.engine.reference_repository().as_ref();
    let set_record = current(repo, MasterKey::LimitSet(book.clone()))
        .await
        .map_err(reference_error)?;
    let limits = match &set_record {
        Some(record) => set_of(record).map_err(reference_error)?.limits.as_slice(),
        None => &[],
    };
    let book_record = authorize_read(state, ctx, STATUS_DATA, book, limits).await?;
    Ok((set_record, book_record))
}

/// A first non-empty set must leave at most 64 books watched: those with a non-empty set,
/// or in force with a close. Counted under the limit write lock, so two first writes cannot
/// both take the last place.
async fn within_book_bound(
    repo: &dyn ReferenceRepository,
    book: &BookId,
    limits: &[LimitDefinition],
    base: Option<&MasterRecord>,
) -> Result<bool, ReferenceError> {
    let already = match base {
        Some(record) => !set_of(record)?.limits.is_empty(),
        None => false,
    };
    if limits.is_empty() || already {
        return Ok(true);
    }
    crate::watched_books::may_watch(repo, book).await
}

pub(crate) async fn commit(
    state: &AppState,
    idempotency_key: RequestId,
    master_changes: Vec<MasterChange>,
    at: UtcTimestamp,
) -> Result<Vec<MasterRecord>, ReferenceError> {
    let command = ReferenceCommand {
        idempotency_key,
        changes: Vec::new(),
        master_changes,
    };
    Ok(state
        .engine
        .commit_reference(&command, at)
        .await?
        .master_records)
}

/// The record a retained receipt committed under `key`, if this idempotency key already
/// committed one; a receipt for anything else is a payload conflict.
pub(crate) async fn retained(
    repo: &dyn ReferenceRepository,
    idempotency_key: &RequestId,
    key: &MasterKey,
) -> Result<Option<MasterRecord>, ReferenceError> {
    let Some(prior) = repo.get_commit(idempotency_key).await? else {
        return Ok(None);
    };
    prior
        .master_records
        .into_iter()
        .find(|record| record.definition.key() == *key)
        .map(Some)
        .ok_or_else(different_payload)
}

pub(crate) fn different_payload() -> ReferenceError {
    ReferenceError::Conflict("idempotency key was used with a different payload")
}

// =============================================================================
// VIEWS
// =============================================================================

#[derive(Serialize)]
struct SetView<'a> {
    book_id: &'a BookId,
    version: Version,
    recorded_at: UtcTimestamp,
    proposed_by: &'a str,
    approved_by: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    proposal_version: Option<Version>,
    evidence_reference: &'a str,
    limits: &'a [LimitDefinition],
}

fn set_response(record: &MasterRecord, status: StatusCode) -> Response {
    let set = match set_of(record) {
        Ok(set) => set,
        Err(error) => return reference_error(error),
    };
    let view = SetView {
        book_id: &set.book_id,
        version: record.version,
        recorded_at: record.recorded_at,
        proposed_by: &set.proposed_by,
        approved_by: &set.approved_by,
        proposal_version: set.proposal_version,
        evidence_reference: &set.provenance.evidence_reference,
        limits: &set.limits,
    };
    with_reference_version((status, Json(view)).into_response(), record.version)
}

#[derive(Serialize)]
struct ProposalView<'a> {
    book_id: &'a BookId,
    version: Version,
    recorded_at: UtcTimestamp,
    open: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    base_version: Option<Version>,
    proposed_by: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    closed: &'a Option<LimitProposalClosure>,
    evidence_reference: &'a str,
    limits: &'a [LimitDefinition],
}

fn proposal_response(record: &MasterRecord, status: StatusCode) -> Response {
    let proposal = match proposal_of(record) {
        Ok(proposal) => proposal,
        Err(error) => return reference_error(error),
    };
    let view = ProposalView {
        book_id: &proposal.book_id,
        version: record.version,
        recorded_at: record.recorded_at,
        open: proposal.is_open(),
        base_version: proposal.base_version,
        proposed_by: &proposal.proposed_by,
        closed: &proposal.closed,
        evidence_reference: &proposal.provenance.evidence_reference,
        limits: &proposal.limits,
    };
    with_reference_version((status, Json(view)).into_response(), record.version)
}

pub(crate) fn written(record: &MasterRecord) -> StatusCode {
    if record.version.get() == 1 {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    }
}

// =============================================================================
// WRITES
// =============================================================================

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct LimitSetRequest {
    limits: Vec<LimitDefinition>,
}

/// `PUT /api/v1/books/{book_id}/limits`: propose a complete limit set.
///
/// `If-Match` names the limit set version the change replaces; absent proposes the book's
/// first set. `Idempotency-Key` is required. Each excess the change adds or alters expires
/// after the proposal and at most thirty days after it. Under required access the change is a
/// proposal, returned with `202 Accepted`, that a different subject approves. The caller
/// holds each instrument the new limits and the current set name, since the change drops
/// any limit it leaves out. A new proposal replaces an open one, which withdraws it, so
/// the caller must also hold each instrument the open one names. Under local development it commits at once (`201` or
/// `200`), recorded as `local-development`.
pub(crate) async fn put_limits(
    State(state): State<Arc<AppState>>,
    ctx: Option<Extension<AccessContext>>,
    Path(raw): Path<String>,
    headers: HeaderMap,
    payload: Result<Json<LimitSetRequest>, JsonRejection>,
) -> Response {
    let Ok(Json(request)) = payload else {
        return reference_error(ReferenceError::InvalidInput("invalid limit set JSON"));
    };
    let (id, idempotency_key, base) = match (book_id(raw), key(&headers)) {
        (Ok(id), Ok(idempotency_key)) => match optional_expected(&headers) {
            Ok(base) => (id, idempotency_key, base),
            Err(error) => return reference_error(error),
        },
        (Err(error), _) | (_, Err(error)) => return reference_error(error),
    };
    if let Err(error) = validate_limits(&request.limits) {
        return reference_error(error);
    }
    if let Err(response) = authorize_write(&state, &ctx, &id, &request.limits) {
        return response;
    }
    let subject = recorded_subject(&ctx);
    let _writes = state.limit_writes.lock().await;
    match propose(
        &state,
        &ctx,
        id,
        idempotency_key,
        base,
        request.limits,
        subject,
    )
    .await
    {
        Ok(response) => response,
        Err(response) => response,
    }
}

async fn propose(
    state: &AppState,
    ctx: &Option<Extension<AccessContext>>,
    id: BookId,
    idempotency_key: RequestId,
    base: Option<Version>,
    limits: Vec<LimitDefinition>,
    subject: String,
) -> Result<Response, Response> {
    let repo: &dyn ReferenceRepository = state.engine.reference_repository().as_ref();
    let one_step = state.access.is_local_development();
    let written_key = if one_step {
        MasterKey::LimitSet(id.clone())
    } else {
        MasterKey::LimitProposal(id.clone())
    };
    // An exact retry returns the retained record; any other reuse of the key conflicts.
    if let Some(record) = retained(repo, &idempotency_key, &written_key)
        .await
        .map_err(reference_error)?
    {
        let same = match &record.definition {
            MasterDefinition::LimitSet(set) => {
                set.limits == limits
                    && set.proposed_by == subject
                    && set.proposal_version.is_none()
                    && record.version.get() == base.map_or(1, |v| v.get() + 1)
            }
            MasterDefinition::LimitProposal(proposal) => {
                proposal.is_open()
                    && proposal.limits == limits
                    && proposal.base_version == base
                    && proposal.proposed_by == subject
            }
            _ => false,
        };
        if !same {
            return Err(reference_error(different_payload()));
        }
        return Ok(if one_step {
            set_response(&record, written(&record))
        } else {
            proposal_response(&record, StatusCode::ACCEPTED)
        });
    }
    book_for_limits(repo, &id, &limits).await?;
    let set = current(repo, MasterKey::LimitSet(id.clone()))
        .await
        .map_err(reference_error)?;
    authorize_replaced(state, ctx, &id, set.as_ref())?;
    if set.as_ref().map(|r| r.version) != base {
        return Err(conflict(
            "VERSION_CONFLICT",
            "If-Match must name the current limit set version, or be absent when the book has none",
        ));
    }
    let provenance = evidence(&idempotency_key).map_err(reference_error)?;
    if one_step {
        if !within_book_bound(repo, &id, &limits, set.as_ref())
            .await
            .map_err(reference_error)?
        {
            return Err(crate::watched_books::too_many_watched());
        }
        let at = commit_time(set.iter().map(|r| r.recorded_at)).map_err(reference_error)?;
        check_new_excesses(&limits, set.as_ref(), at)?;
        let definition = LimitSetDefinition {
            book_id: id,
            limits,
            proposed_by: subject.clone(),
            approved_by: subject,
            proposal_version: None,
            effective: EffectiveInterval {
                from: at,
                until: None,
            },
            provenance,
        };
        let change = MasterChange {
            expected_version: base,
            definition: MasterDefinition::LimitSet(Box::new(definition)),
        };
        let records = commit(state, idempotency_key, vec![change], at)
            .await
            .map_err(reference_error)?;
        let record = records
            .first()
            .ok_or_else(|| reference_error(ReferenceError::Unavailable))?;
        return Ok(set_response(record, written(record)));
    }
    let open = current(repo, MasterKey::LimitProposal(id.clone()))
        .await
        .map_err(reference_error)?;
    // Replacing an open proposal withdraws it, so the caller must hold its instruments too.
    if let Some(record) = &open {
        let existing = proposal_of(record).map_err(reference_error)?;
        if existing.is_open() {
            authorize_write(state, ctx, &id, &existing.limits)?;
        }
    }
    let at = commit_time(open.iter().map(|r| r.recorded_at)).map_err(reference_error)?;
    check_new_excesses(&limits, set.as_ref(), at)?;
    let definition = LimitProposalDefinition {
        book_id: id,
        base_version: base,
        limits,
        proposed_by: subject,
        closed: None,
        effective: EffectiveInterval {
            from: at,
            until: None,
        },
        provenance,
    };
    let change = MasterChange {
        expected_version: open.map(|r| r.version),
        definition: MasterDefinition::LimitProposal(Box::new(definition)),
    };
    let records = commit(state, idempotency_key, vec![change], at)
        .await
        .map_err(reference_error)?;
    let record = records
        .first()
        .ok_or_else(|| reference_error(ReferenceError::Unavailable))?;
    Ok(proposal_response(record, StatusCode::ACCEPTED))
}

/// The open proposal `If-Match` names, or the response that refuses the request. The
/// caller must hold `LimitWrite` on each instrument the proposal names before learning
/// anything more about it.
async fn open_proposal(
    state: &AppState,
    ctx: &Option<Extension<AccessContext>>,
    id: &BookId,
    expected: Version,
) -> Result<(MasterRecord, LimitProposalDefinition), Response> {
    let repo: &dyn ReferenceRepository = state.engine.reference_repository().as_ref();
    let record = current(repo, MasterKey::LimitProposal(id.clone()))
        .await
        .map_err(reference_error)?
        .ok_or_else(|| reference_error(ReferenceError::NotFound))?;
    authorize_write(
        state,
        ctx,
        id,
        &proposal_of(&record).map_err(reference_error)?.limits,
    )?;
    if record.version != expected {
        return Err(conflict(
            "VERSION_CONFLICT",
            "If-Match must name the current proposal version",
        ));
    }
    let proposal = proposal_of(&record).map_err(reference_error)?.clone();
    if !proposal.is_open() {
        return Err(conflict("LIMIT_PROPOSAL_CLOSED", "the proposal is closed"));
    }
    Ok((record, proposal))
}

/// `POST /api/v1/books/{book_id}/limits/proposal/approve`: commit the open proposal.
///
/// `If-Match` names the proposal version approved and `Idempotency-Key` is required. The
/// approver must be a different subject from the proposer and hold each instrument the
/// proposal and the current set name, and the limit set must still be the version the
/// proposal replaces. An excess the proposal adds or changes must not have expired by then
/// (409 `LIMIT_EXCESS_EXPIRED`). The set and the closed proposal commit in one
/// transaction.
pub(crate) async fn approve_limits(
    State(state): State<Arc<AppState>>,
    ctx: Option<Extension<AccessContext>>,
    Path(raw): Path<String>,
    headers: HeaderMap,
) -> Response {
    let (id, idempotency_key, expected) =
        match (book_id(raw), key(&headers), expected_version(&headers)) {
            (Ok(id), Ok(k), Ok(v)) => (id, k, v),
            (Err(error), _, _) | (_, Err(error), _) | (_, _, Err(error)) => {
                return reference_error(error)
            }
        };
    let subject = recorded_subject(&ctx);
    let _writes = state.limit_writes.lock().await;
    match approve(&state, &ctx, id, idempotency_key, expected, subject).await {
        Ok(response) | Err(response) => response,
    }
}

async fn approve(
    state: &AppState,
    ctx: &Option<Extension<AccessContext>>,
    id: BookId,
    idempotency_key: RequestId,
    expected: Version,
    subject: String,
) -> Result<Response, Response> {
    let repo: &dyn ReferenceRepository = state.engine.reference_repository().as_ref();
    if let Some(record) = retained(repo, &idempotency_key, &MasterKey::LimitSet(id.clone()))
        .await
        .map_err(reference_error)?
    {
        let set = set_of(&record).map_err(reference_error)?;
        authorize_write(state, ctx, &id, &set.limits)?;
        if set.proposal_version != Some(expected) || set.approved_by != subject {
            return Err(reference_error(different_payload()));
        }
        return Ok(set_response(&record, written(&record)));
    }
    let (record, proposal) = open_proposal(state, ctx, &id, expected).await?;
    book_for_limits(repo, &id, &proposal.limits).await?;
    if ApprovalRule::LIMITS.is_self_approval(&proposal.proposed_by, &subject) {
        return Err(typed_error(
            StatusCode::FORBIDDEN,
            "LIMIT_SELF_APPROVAL",
            "a limit change is approved by a different subject from its proposer",
        ));
    }
    let set = current(repo, MasterKey::LimitSet(id.clone()))
        .await
        .map_err(reference_error)?;
    authorize_replaced(state, ctx, &id, set.as_ref())?;
    if set.as_ref().map(|r| r.version) != proposal.base_version {
        return Err(conflict(
            "LIMIT_SET_CHANGED",
            "the limit set changed after the proposal; propose again",
        ));
    }
    if !within_book_bound(repo, &id, &proposal.limits, set.as_ref())
        .await
        .map_err(reference_error)?
    {
        return Err(crate::watched_books::too_many_watched());
    }
    let floor = [
        after(proposal.effective.from).map_err(reference_error)?,
        record.recorded_at,
    ];
    let at = commit_time(floor.into_iter().chain(set.iter().map(|r| r.recorded_at)))
        .map_err(reference_error)?;
    if new_excesses(&proposal.limits, set.as_ref())?
        .iter()
        .any(|excess| at >= excess.expires_at)
    {
        return Err(conflict(
            "LIMIT_EXCESS_EXPIRED",
            "an excess the proposal adds or changes has expired; propose again",
        ));
    }
    let set_version = Version::new(proposal.base_version.map_or(1, |v| v.get() + 1))
        .map_err(|_| reference_error(ReferenceError::Unavailable))?;
    let provenance = evidence(&idempotency_key).map_err(reference_error)?;
    let definition = LimitSetDefinition {
        book_id: id,
        limits: proposal.limits.clone(),
        proposed_by: proposal.proposed_by.clone(),
        approved_by: subject.clone(),
        proposal_version: Some(expected),
        effective: EffectiveInterval {
            from: at,
            until: None,
        },
        provenance: provenance.clone(),
    };
    let mut closed = proposal;
    closed.closed = Some(LimitProposalClosure::Approved {
        by: subject,
        limit_set_version: set_version,
    });
    closed.effective.until = Some(at);
    closed.provenance = provenance;
    let changes = vec![
        MasterChange {
            expected_version: closed.base_version,
            definition: MasterDefinition::LimitSet(Box::new(definition)),
        },
        MasterChange {
            expected_version: Some(expected),
            definition: MasterDefinition::LimitProposal(Box::new(closed)),
        },
    ];
    let records = commit(state, idempotency_key, changes, at)
        .await
        .map_err(reference_error)?;
    let record = records
        .iter()
        .find(|r| matches!(r.definition, MasterDefinition::LimitSet(_)))
        .ok_or_else(|| reference_error(ReferenceError::Unavailable))?;
    Ok(set_response(record, written(record)))
}

/// `POST /api/v1/books/{book_id}/limits/proposal/withdraw`: close the open proposal
/// without committing it, recording who closed it. `If-Match` names the proposal version
/// and `Idempotency-Key` is required.
pub(crate) async fn withdraw_limits(
    State(state): State<Arc<AppState>>,
    ctx: Option<Extension<AccessContext>>,
    Path(raw): Path<String>,
    headers: HeaderMap,
) -> Response {
    let (id, idempotency_key, expected) =
        match (book_id(raw), key(&headers), expected_version(&headers)) {
            (Ok(id), Ok(k), Ok(v)) => (id, k, v),
            (Err(error), _, _) | (_, Err(error), _) | (_, _, Err(error)) => {
                return reference_error(error)
            }
        };
    let subject = recorded_subject(&ctx);
    let _writes = state.limit_writes.lock().await;
    match withdraw(&state, &ctx, id, idempotency_key, expected, subject).await {
        Ok(response) | Err(response) => response,
    }
}

async fn withdraw(
    state: &AppState,
    ctx: &Option<Extension<AccessContext>>,
    id: BookId,
    idempotency_key: RequestId,
    expected: Version,
    subject: String,
) -> Result<Response, Response> {
    let repo: &dyn ReferenceRepository = state.engine.reference_repository().as_ref();
    let proposal_key = MasterKey::LimitProposal(id.clone());
    if let Some(record) = retained(repo, &idempotency_key, &proposal_key)
        .await
        .map_err(reference_error)?
    {
        let proposal = proposal_of(&record).map_err(reference_error)?;
        authorize_write(state, ctx, &id, &proposal.limits)?;
        let same = record.version.get() == expected.get() + 1
            && matches!(&proposal.closed, Some(LimitProposalClosure::Withdrawn { by }) if *by == subject);
        if !same {
            return Err(reference_error(different_payload()));
        }
        return Ok(proposal_response(&record, StatusCode::OK));
    }
    let (record, proposal) = open_proposal(state, ctx, &id, expected).await?;
    let floor = [
        after(proposal.effective.from).map_err(reference_error)?,
        record.recorded_at,
    ];
    let at = commit_time(floor).map_err(reference_error)?;
    let mut closed = proposal;
    closed.closed = Some(LimitProposalClosure::Withdrawn { by: subject });
    closed.effective.until = Some(at);
    closed.provenance = evidence(&idempotency_key).map_err(reference_error)?;
    let change = MasterChange {
        expected_version: Some(expected),
        definition: MasterDefinition::LimitProposal(Box::new(closed)),
    };
    let records = commit(state, idempotency_key, vec![change], at)
        .await
        .map_err(reference_error)?;
    let record = records
        .first()
        .ok_or_else(|| reference_error(ReferenceError::Unavailable))?;
    Ok(proposal_response(record, StatusCode::OK))
}

// =============================================================================
// READS
// =============================================================================

pub(crate) async fn read_master(
    state: &AppState,
    key: &MasterKey,
    version: Option<Version>,
) -> Result<MasterRecord, Response> {
    let repo = state.engine.reference_repository();
    let found = match version {
        Some(version) => repo.get_master_version(key, version).await,
        None => repo.get_master(key).await,
    };
    found
        .map_err(reference_error)?
        .ok_or_else(|| reference_error(ReferenceError::NotFound))
}

async fn read_set(
    state: &AppState,
    ctx: &Option<Extension<AccessContext>>,
    raw: String,
    version: Option<Version>,
) -> Result<Response, Response> {
    let id = book_id(raw).map_err(reference_error)?;
    let record = read_master(state, &MasterKey::LimitSet(id.clone()), version).await?;
    let set = set_of(&record).map_err(reference_error)?;
    authorize_read(state, ctx, &[DataScope::Books], &id, &set.limits).await?;
    Ok(set_response(&record, StatusCode::OK))
}

/// `GET /api/v1/books/{book_id}/limits`: the current limit set, pinned in `ETag`.
pub(crate) async fn get_limits(
    State(state): State<Arc<AppState>>,
    ctx: Option<Extension<AccessContext>>,
    Path(raw): Path<String>,
) -> Response {
    match read_set(&state, &ctx, raw, None).await {
        Ok(response) | Err(response) => response,
    }
}

/// `GET /api/v1/books/{book_id}/limits/versions/{version}`: one immutable version.
pub(crate) async fn get_limits_version(
    State(state): State<Arc<AppState>>,
    ctx: Option<Extension<AccessContext>>,
    Path((raw, version)): Path<(String, u64)>,
) -> Response {
    let Ok(version) = Version::new(version) else {
        return reference_error(ReferenceError::InvalidInput("invalid version"));
    };
    match read_set(&state, &ctx, raw, Some(version)).await {
        Ok(response) | Err(response) => response,
    }
}

/// `GET /api/v1/books/{book_id}/limits/proposal`: the latest proposal, open or closed.
pub(crate) async fn get_limit_proposal(
    State(state): State<Arc<AppState>>,
    ctx: Option<Extension<AccessContext>>,
    Path(raw): Path<String>,
) -> Response {
    let read = async {
        let id = book_id(raw).map_err(reference_error)?;
        let record = read_master(&state, &MasterKey::LimitProposal(id.clone()), None).await?;
        let proposal = proposal_of(&record).map_err(reference_error)?;
        authorize_read(&state, &ctx, &[DataScope::Books], &id, &proposal.limits).await?;
        Ok::<_, Response>(proposal_response(&record, StatusCode::OK))
    };
    match read.await {
        Ok(response) | Err(response) => response,
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct HistoryQuery {
    #[serde(default = "first_version")]
    pub(crate) from: u64,
    #[serde(default = "default_page")]
    pub(crate) limit: usize,
}

fn first_version() -> u64 {
    1
}

fn default_page() -> usize {
    100
}

/// `GET /api/v1/books/{book_id}/limits/history`: version summaries from `from`, oldest
/// first. A summary names who proposed and approved each version, not its limits.
pub(crate) async fn get_limits_history(
    State(state): State<Arc<AppState>>,
    Path(raw): Path<String>,
    query: Result<Query<HistoryQuery>, QueryRejection>,
) -> Response {
    let query = match query {
        Ok(Query(query)) if query.limit > 0 && query.limit <= MAX_HISTORY_PAGE => query,
        _ => return reference_error(ReferenceError::InvalidInput("invalid history query")),
    };
    let (id, from) = match (book_id(raw), Version::new(query.from)) {
        (Ok(id), Ok(from)) => (id, from),
        (Err(error), _) => return reference_error(error),
        (_, Err(_)) => return reference_error(ReferenceError::InvalidInput("invalid version")),
    };
    let key = MasterKey::LimitSet(id);
    let repo = state.engine.reference_repository();
    let current = match repo.get_master(&key).await {
        Ok(Some(record)) => record.version,
        Ok(None) => return reference_error(ReferenceError::NotFound),
        Err(error) => return reference_error(error),
    };
    let last = from
        .get()
        .saturating_add(query.limit as u64 - 1)
        .min(current.get());
    let mut versions = Vec::new();
    for number in from.get()..=last {
        let record = match Version::new(number) {
            Ok(version) => match repo.get_master_version(&key, version).await {
                Ok(Some(record)) => record,
                Ok(None) => return reference_error(ReferenceError::Unavailable),
                Err(error) => return reference_error(error),
            },
            Err(_) => return reference_error(ReferenceError::Unavailable),
        };
        let set = match set_of(&record) {
            Ok(set) => set,
            Err(error) => return reference_error(error),
        };
        versions.push(serde_json::json!({
            "version":record.version,
            "recorded_at":record.recorded_at,
            "proposed_by":set.proposed_by,
            "approved_by":set.approved_by,
            "proposal_version":set.proposal_version,
            "limit_count":set.limits.len(),
        }));
    }
    let next_from = (last < current.get()).then_some(last + 1);
    Json(serde_json::json!({
        "versions":versions,
        "current_version":current,
        "next_from":next_from,
    }))
    .into_response()
}

// =============================================================================
// STATUS
// =============================================================================

/// One limit and its evaluation: the bounds beside the value they were judged against,
/// which are an excess's while one applies (the evaluation then names the limit's own).
#[derive(Serialize)]
struct StatusItem<'a> {
    measure: &'a LimitMeasure,
    #[serde(skip_serializing_if = "Option::is_none")]
    lower: Option<convex_core::contracts::ExactDecimal>,
    #[serde(skip_serializing_if = "Option::is_none")]
    upper: Option<convex_core::contracts::ExactDecimal>,
    #[serde(skip_serializing_if = "Option::is_none")]
    warning_fraction: Option<convex_core::contracts::ExactDecimal>,
    #[serde(flatten)]
    evaluation: &'a LimitEvaluation,
    /// The acknowledgement in force, for a `breach` or `unknown` limit.
    #[serde(skip_serializing_if = "Option::is_none")]
    acknowledgement: Option<AcknowledgementInForce>,
}

#[derive(Serialize)]
struct StatusView<'a> {
    book_id: &'a BookId,
    book_version: Version,
    limit_set_version: Version,
    evaluated_at: UtcTimestamp,
    /// The distinct snapshots whose results the evaluation read.
    snapshot_ids: Vec<String>,
    limits: Vec<StatusItem<'a>>,
}

/// `GET /api/v1/books/{book_id}/limits/status`: each limit of the current set, evaluated
/// now against the current Live results.
///
/// A position without an accepted result (by analytics by book's rule) makes each limit
/// that reads market data `unknown`, and so does one whose result cannot be read as an
/// analyzer quote or whose priced terms cannot be read. The response carries the book and
/// set versions, the time and the snapshots read. A `breach` or `unknown` limit carries the
/// acknowledgement in force for it, if there is one.
pub(crate) async fn get_limit_status(
    State(state): State<Arc<AppState>>,
    ctx: Option<Extension<AccessContext>>,
    Path(raw): Path<String>,
) -> Response {
    match status(&state, &ctx, raw).await {
        Ok(response) | Err(response) => response,
    }
}

async fn status(
    state: &AppState,
    ctx: &Option<Extension<AccessContext>>,
    raw: String,
) -> Result<Response, Response> {
    let id = book_id(raw).map_err(reference_error)?;
    let (set_record, book_record) = limited_book(state, ctx, &id).await?;
    let set_record = set_record.ok_or_else(|| reference_error(ReferenceError::NotFound))?;
    let set = set_of(&set_record).map_err(reference_error)?;
    let book = book_of(&book_record).map_err(reference_error)?;
    let acknowledgements = acknowledgements_of(state, &id).await?;
    let evaluated_at = now().map_err(reference_error)?;
    let versions = (book_record.version, set_record.version);
    evaluated(
        state,
        versions,
        &set.limits,
        book,
        &acknowledgements,
        evaluated_at,
        &mut PricedTerms::new(),
        |view| Json(view).into_response(),
    )
    .await
}

/// Evaluate `limits` on `book` at `at` against the current Live results.
pub(crate) async fn evaluate_now(
    state: &AppState,
    book: &BookDefinition,
    limits: &[LimitDefinition],
    at: UtcTimestamp,
) -> Result<StatusEvaluation, Response> {
    evaluate_with(state, book, limits, at, &mut PricedTerms::new()).await
}

/// [`evaluate_now`] reading the priced terms it lacks into `terms`, which a caller
/// evaluating several books keeps between them: a version never changes.
async fn evaluate_with(
    state: &AppState,
    book: &BookDefinition,
    limits: &[LimitDefinition],
    at: UtcTimestamp,
    terms: &mut PricedTerms,
) -> Result<StatusEvaluation, Response> {
    let accepted = accepted_runtime_results(state, book);
    read_priced_terms(
        state.engine.reference_repository().as_ref(),
        book,
        &accepted,
        terms,
    )
    .await;
    evaluate_book(
        book,
        limits,
        &accepted,
        terms,
        state.engine.runtime_settlement_date(),
        at,
    )
    .map_err(|error| {
        tracing::error!(%error, "limit status: evaluation refused a book and its limit set");
        reference_error(ReferenceError::Unavailable)
    })
}

/// A book's acknowledgement entries, in force or not: none before its first.
pub(crate) async fn acknowledgements_of(
    state: &AppState,
    id: &BookId,
) -> Result<Vec<LimitAcknowledgement>, Response> {
    let record = current(
        state.engine.reference_repository().as_ref(),
        MasterKey::LimitAcknowledgements(id.clone()),
    )
    .await
    .map_err(reference_error)?;
    match &record {
        Some(record) => Ok(
            crate::limit_acknowledgements::acknowledgements_of_record(record)
                .map_err(reference_error)?
                .acknowledgements
                .clone(),
        ),
        None => Ok(Vec::new()),
    }
}

/// Evaluate `limits` on `book` against the current Live results, in the status route's
/// shape, with the acknowledgement in force for each `breach` or `unknown` limit, and give
/// the view to `answer`. `versions` are the book and limit set versions read; `terms` are
/// the priced terms read so far.
#[allow(clippy::too_many_arguments)]
async fn evaluated<T>(
    state: &AppState,
    versions: (Version, Version),
    limits: &[LimitDefinition],
    book: &BookDefinition,
    acknowledgements: &[LimitAcknowledgement],
    evaluated_at: UtcTimestamp,
    terms: &mut PricedTerms,
    answer: impl FnOnce(StatusView<'_>) -> T,
) -> Result<T, Response> {
    let evaluation = evaluate_with(state, book, limits, evaluated_at, terms).await?;
    let items = limits
        .iter()
        .zip(&evaluation.evaluations)
        .map(|(limit, evaluation)| {
            let (lower, upper) = limit.judged_bounds(evaluation);
            StatusItem {
                measure: &limit.measure,
                lower,
                upper,
                warning_fraction: limit.warning_fraction,
                evaluation,
                acknowledgement: AcknowledgementInForce::of(
                    acknowledgements,
                    evaluation,
                    evaluated_at,
                    limits,
                ),
            }
        })
        .collect();
    let view = StatusView {
        book_id: &book.book_id,
        book_version: versions.0,
        limit_set_version: versions.1,
        evaluated_at,
        snapshot_ids: evaluation.snapshot_ids,
        limits: items,
    };
    Ok(answer(view))
}

// =============================================================================
// RECORDS
// =============================================================================

/// Records a page holds unless the request says otherwise.
const DEFAULT_RECORDS_PAGE: usize = 100;
/// A page stops before a record that would take it past either bound, so the access
/// layer's response scan (4 MiB, 65,536 JSON values) always reads it whole. A record's
/// JSON is at most 128 KiB, so one always fits.
const MAX_RECORDS_PAGE_BYTES: usize = 3 * 1024 * 1024;
const MAX_RECORDS_PAGE_VALUES: usize = 60_000;
/// The most of a book's entries a request by limit reads, in pages of
/// [`MAX_ENTITY_PAGE`]: a reader following a limit whose records are rare passes a long
/// stretch of other limits' records over several requests.
const MAX_RECORDS_READ: usize = 10_000;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RecordsQuery {
    #[serde(default)]
    after: u64,
    #[serde(default = "default_records_page")]
    limit: usize,
    #[serde(default)]
    limit_id: Option<LimitId>,
}

/// The limit a record is of, read alone, so that a request by limit reads no more of
/// another limit's record.
#[derive(Deserialize)]
struct RecordOf<'a> {
    #[serde(borrow)]
    limit_id: std::borrow::Cow<'a, str>,
}

fn default_records_page() -> usize {
    DEFAULT_RECORDS_PAGE
}

/// What a record names beyond the book: read with the record's types, so a new reason
/// that names instruments must be listed in [`recorded_instruments`].
#[derive(Deserialize)]
struct RecordNames {
    measure: LimitMeasure,
    #[serde(default)]
    member: Option<String>,
    #[serde(default)]
    reason: Option<UnknownReason>,
}

/// Each instrument a record names: a `face` limit's instrument, or for a `face` limit on
/// each position the one that set the status, and each instrument its reason lists. A
/// record can name an instrument the book no longer holds.
fn recorded_instruments(names: &RecordNames) -> BTreeSet<&str> {
    let mut instruments = BTreeSet::new();
    if let LimitMeasure::Face { instrument } = &names.measure {
        match instrument {
            LimitMember::One(id) => {
                instruments.insert(id.as_str());
            }
            LimitMember::Each => instruments.extend(names.member.as_deref()),
        }
    }
    match &names.reason {
        Some(
            UnknownReason::UnsupportedQuantityUnit { instruments: list }
            | UnknownReason::MissingResult { instruments: list }
            | UnknownReason::ForeignCurrency { instruments: list }
            | UnknownReason::MeasureNotComputed {
                instruments: list, ..
            }
            | UnknownReason::MissingClassification {
                instruments: list, ..
            },
        ) => instruments.extend(list.first.iter().map(InstrumentId::as_str)),
        Some(UnknownReason::QuoteRefused { instrument, .. }) => {
            instruments.insert(instrument.as_str());
        }
        Some(
            UnknownReason::BookCurrencyRequired {}
            | UnknownReason::ZeroNetValue {}
            | UnknownReason::ZeroGrossValue {}
            | UnknownReason::ArithmeticBound {},
        )
        | None => {}
    }
    instruments
}

/// The JSON values a response scan counts in `value`: it, and each value inside it.
pub(crate) fn json_values(value: &serde_json::Value) -> usize {
    1 + match value {
        serde_json::Value::Object(map) => map.values().map(json_values).sum(),
        serde_json::Value::Array(items) => items.iter().map(json_values).sum(),
        _ => 0,
    }
}

/// `GET /api/v1/books/{book_id}/limits/records?after=&limit=&limit_id=`: the book's
/// recorded status changes with record IDs above `after`, oldest first, each as its
/// `limit_status` frame says it (without `type`), and `next_after`, the cursor for the
/// next page.
///
/// With `limit_id`, only that limit's records, read through the book's index: a
/// request reads at most [`MAX_RECORDS_READ`] of the book's entries, and `next_after` is
/// the last one it examined, so a page can be empty with `more` true. Another limit's record
/// is passed and not counted, as is one whose limit cannot be read.
///
/// Access is status's read rule on the book, its current instruments and those its
/// current set names, plus each instrument a returned record names. A record naming one
/// the caller cannot read is left out and counted in `withheld`; the cursor still passes
/// it, so a reader is never held behind a record it cannot see. So is a record whose
/// measure or reason this server cannot read (one a newer server wrote), with an error
/// logged.
pub(crate) async fn get_limit_records(
    State(state): State<Arc<AppState>>,
    ctx: Option<Extension<AccessContext>>,
    audit: Option<Extension<Arc<dyn AuditStore>>>,
    Path(raw): Path<String>,
    query: Result<Query<RecordsQuery>, QueryRejection>,
) -> Response {
    match records(&state, &ctx, audit, raw, query).await {
        Ok(response) | Err(response) => response,
    }
}

async fn records(
    state: &AppState,
    ctx: &Option<Extension<AccessContext>>,
    audit: Option<Extension<Arc<dyn AuditStore>>>,
    raw: String,
    query: Result<Query<RecordsQuery>, QueryRejection>,
) -> Result<Response, Response> {
    let query = match query {
        Ok(Query(query)) if query.limit > 0 && query.limit <= MAX_ENTITY_PAGE => query,
        _ => {
            return Err(reference_error(ReferenceError::InvalidInput(
                "invalid records query",
            )))
        }
    };
    let id = book_id(raw).map_err(reference_error)?;
    // A book can hold records with no current set: one emptied, or never committed.
    let set_record = state
        .engine
        .reference_repository()
        .get_master(&MasterKey::LimitSet(id.clone()))
        .await
        .map_err(reference_error)?;
    let limits = match &set_record {
        Some(record) => set_of(record).map_err(reference_error)?.limits.as_slice(),
        None => &[],
    };
    authorize_read(state, ctx, STATUS_DATA, &id, limits)
        .await?
        .ok_or_else(|| reference_error(ReferenceError::NotFound))?;
    let Some(Extension(audit)) = audit else {
        return Err(
            crate::error::ApiError::unavailable("this server does not monitor limits")
                .into_response(),
        );
    };
    // Without a filter a request reads `limit` entries, one store read; with one, up to
    // `MAX_RECORDS_READ`, a store read of at most `MAX_ENTITY_PAGE` at a time, and stops
    // once it has `limit` records to show.
    let budget = match query.limit_id {
        Some(_) => MAX_RECORDS_READ,
        None => query.limit,
    };
    let mut read = 0usize;
    let mut readable: HashMap<String, bool> = HashMap::new();
    let mut shown: Vec<String> = Vec::new();
    let (mut bytes, mut values, mut withheld) = (0usize, 0usize, 0usize);
    let mut next_after = query.after;
    let mut more;
    'pages: loop {
        let size = (budget - read).min(MAX_ENTITY_PAGE);
        let page = audit
            .entity_page(LIMIT_STATUS_ENTITY, id.as_str(), next_after, size)
            .await
            .map_err(|error| {
                tracing::error!(%error, book = %id, "limit records: the audit store refused a page");
                reference_error(ReferenceError::Unavailable)
            })?;
        let count = page.entries.len();
        read += count;
        more = page.more;
        let mut entries = page.entries.into_iter().peekable();
        while let Some(entry) = entries.next() {
            let details = match (entry.event_type.as_str(), entry.details) {
                (LIMIT_STATUS_EVENT, Some(details)) => details,
                // Not a status change: nothing to show, and the cursor passes it.
                _ => {
                    next_after = entry.id;
                    continue;
                }
            };
            // Another limit's record is passed, neither shown nor counted, and so is one
            // whose limit cannot be read: it is not known to be this limit's.
            if let Some(limit_id) = &query.limit_id {
                match serde_json::from_str::<RecordOf>(&details) {
                    Ok(record) if record.limit_id == limit_id.as_str() => {}
                    Ok(_) => {
                        next_after = entry.id;
                        continue;
                    }
                    Err(error) => {
                        tracing::error!(%error, record = entry.id, book = %id, "limit records: a record's limit cannot be read; a request by limit passes it");
                        next_after = entry.id;
                        continue;
                    }
                }
            }
            // A record whose instruments cannot be read is withheld, as one the caller
            // cannot read is, and the cursor passes it rather than refusing every page
            // that holds it.
            let parsed = serde_json::from_str::<serde_json::Value>(&details).and_then(|value| {
                let names = RecordNames::deserialize(&value)?;
                Ok((value, names))
            });
            let (value, names) = match parsed {
                Ok(parsed) => parsed,
                Err(error) => {
                    tracing::error!(%error, record = entry.id, book = %id, "limit records: a record's measure or reason cannot be read; it is withheld");
                    withheld += 1;
                    next_after = entry.id;
                    continue;
                }
            };
            // Each distinct instrument is checked once a request, beside the book.
            let allowed = recorded_instruments(&names).into_iter().all(|instrument| {
                *readable.entry(instrument.to_owned()).or_insert_with(|| {
                    authorize(
                        state,
                        ctx,
                        Action::BookRead,
                        STATUS_DATA,
                        &id,
                        [instrument.to_owned()],
                    )
                    .is_ok()
                })
            });
            if !allowed {
                withheld += 1;
                next_after = entry.id;
                continue;
            }
            let cost = json_values(&value);
            if !shown.is_empty()
                && (bytes + details.len() > MAX_RECORDS_PAGE_BYTES
                    || values + cost > MAX_RECORDS_PAGE_VALUES)
            {
                more = true;
                break 'pages;
            }
            bytes += details.len();
            values += cost;
            shown.push(details);
            next_after = entry.id;
            if shown.len() == query.limit {
                more |= entries.peek().is_some();
                break 'pages;
            }
        }
        // A store that answers `more` with no entries ends the request rather than
        // spinning on one cursor.
        if !more || count == 0 || read >= budget {
            break;
        }
    }

    // Each record is the JSON the monitor stored, which its frame carried, unchanged.
    let book =
        serde_json::to_string(&id).map_err(|_| reference_error(ReferenceError::Unavailable))?;
    let mut body = String::with_capacity(bytes + shown.len() + 128);
    body.push_str("{\"book_id\":");
    body.push_str(&book);
    body.push_str(",\"records\":[");
    for (index, record) in shown.iter().enumerate() {
        if index > 0 {
            body.push(',');
        }
        body.push_str(record);
    }
    body.push_str(&format!(
        "],\"withheld\":{withheld},\"next_after\":{next_after},\"more\":{more}}}"
    ));
    Ok((
        [(
            axum::http::header::CONTENT_TYPE,
            axum::http::HeaderValue::from_static("application/json"),
        )],
        body,
    )
        .into_response())
}

// =============================================================================
// PRE-TRADE CHECK
// =============================================================================

/// What a refused check's rows response says.
const CHECK_REJECTED: &str = "check rejected; nothing was evaluated";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CheckRequest {
    changes: Vec<RowRequest>,
}

/// `POST /api/v1/books/{book_id}/limits/check`: each limit of the current set, evaluated
/// now against the current Live results as if `changes` were applied to the book.
///
/// Each row is a signed quantity added to the held position, in a book snapshot row's
/// grammar. A row for a held instrument changes only its quantity: one that states a
/// different unit, reference version, sector or rating is refused. A position a row brings
/// to exactly zero is dropped, and a new instrument follows the held positions, in row
/// order. The response is the status route's. Nothing is stored, so the route takes
/// no `Idempotency-Key` or `If-Match`. The caller holds `BookRead` on the book, each
/// instrument it holds, each one a limit names and each one a row names.
pub(crate) async fn check_limits(
    State(state): State<Arc<AppState>>,
    ctx: Option<Extension<AccessContext>>,
    Path(raw): Path<String>,
    payload: Result<Json<CheckRequest>, JsonRejection>,
) -> Response {
    let Ok(Json(request)) = payload else {
        return reference_error(ReferenceError::InvalidInput("invalid limit check JSON"));
    };
    if request.changes.len() > MAX_CHECK_ROWS {
        return typed_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "CHECK_TOO_LARGE",
            "a check takes at most 256 rows",
        );
    }
    match check(&state, &ctx, raw, request.changes).await {
        Ok(response) | Err(response) => response,
    }
}

async fn check(
    state: &AppState,
    ctx: &Option<Extension<AccessContext>>,
    raw: String,
    rows: Vec<RowRequest>,
) -> Result<Response, Response> {
    let id = book_id(raw).map_err(reference_error)?;
    let (set_record, book_record) = limited_book(state, ctx, &id).await?;
    let set_record = set_record.ok_or_else(|| reference_error(ReferenceError::NotFound))?;
    let set = set_of(&set_record).map_err(reference_error)?;
    let held = book_of(&book_record).map_err(reference_error)?;
    let units: Vec<Option<QuantityUnit>> = rows.iter().map(RowRequest::unit).collect();
    let evaluated_at = now().map_err(reference_error)?;
    let lookup = ReferenceLookup {
        as_of: evaluated_at,
        known_at: evaluated_at,
    };
    let repo: &dyn ReferenceRepository = state.engine.reference_repository().as_ref();
    let resolved = match resolve_rows(repo, lookup, rows)
        .await
        .map_err(reference_error)?
    {
        Ok(resolved) => resolved,
        Err((errors, truncated)) => return Err(rows_rejected(CHECK_REJECTED, &errors, truncated)),
    };
    // The access layer read each `instrument_id` in the body; this also covers each
    // instrument a row reached through an external identifier.
    let proposed = resolved
        .iter()
        .map(|row| row.position.instrument_id.as_str().to_owned());
    authorize(state, ctx, Action::BookRead, STATUS_DATA, &id, proposed)?;
    let changes: Vec<BookPosition> = resolved.into_iter().map(|row| row.position).collect();
    let book = applied(held, &changes, &units).map_err(NotApplied::into_response)?;
    let acknowledgements = acknowledgements_of(state, &id).await?;
    let versions = (book_record.version, set_record.version);
    evaluated(
        state,
        versions,
        &set.limits,
        &book,
        &acknowledgements,
        evaluated_at,
        &mut PricedTerms::new(),
        |view| Json(view).into_response(),
    )
    .await
}

/// A book a trade would go to, with what checking the trade reads of it: read once for
/// every trade on the book one batch checks.
pub(crate) struct TradedBook {
    book: MasterRecord,
    /// The current limit set, if the book has one.
    set: Option<MasterRecord>,
    acknowledgements: Vec<LimitAcknowledgement>,
}

/// Why a trade cannot go to a book.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NoTradedBook {
    /// No book by the id is stored.
    Unknown,
    /// The book is retired.
    Retired,
    /// The book or its limits could not be read.
    Unreadable,
}

/// The book `book_id` with its current limit set and acknowledgements, a book in force.
pub(crate) async fn traded_book(
    state: &AppState,
    book_id: &BookId,
) -> Result<TradedBook, NoTradedBook> {
    let repo: &dyn ReferenceRepository = state.engine.reference_repository().as_ref();
    let book = current(repo, MasterKey::Book(book_id.clone()))
        .await
        .map_err(|_| NoTradedBook::Unreadable)?
        .ok_or(NoTradedBook::Unknown)?;
    if book_of(&book)
        .map_err(|_| NoTradedBook::Unreadable)?
        .is_retired()
    {
        return Err(NoTradedBook::Retired);
    }
    let set = current(repo, MasterKey::LimitSet(book_id.clone()))
        .await
        .map_err(|_| NoTradedBook::Unreadable)?;
    let acknowledgements = match &set {
        Some(_) => acknowledgements_of(state, book_id)
            .await
            .map_err(|_| NoTradedBook::Unreadable)?,
        None => Vec::new(),
    };
    Ok(TradedBook {
        book,
        set,
        acknowledgements,
    })
}

/// A trade's pre-trade check: the check route's answer, and how many limits it put in
/// each status.
pub(crate) struct TradeCheck {
    pub(crate) status: serde_json::Value,
    pub(crate) statuses: BTreeMap<LimitStatus, usize>,
}

/// The pre-trade check of one trade, in the check route's shape: the current limit set of
/// `traded`, evaluated at `evaluated_at` against the current Live results with `change`
/// added. `terms` are the priced terms read so far. Nothing is authorized here: what it
/// answers is read back under status's read rule. A book with no limits, or a change the
/// book cannot take, says why.
pub(crate) async fn check_trade(
    state: &AppState,
    traded: &TradedBook,
    change: BookPosition,
    evaluated_at: UtcTimestamp,
    terms: &mut PricedTerms,
) -> Result<TradeCheck, &'static str> {
    const UNREADABLE: &str = "the book's limits could not be read or evaluated";
    const NO_LIMITS: &str = "the book has no limits";
    let held = book_of(&traded.book).map_err(|_| UNREADABLE)?;
    let set_record = traded.set.as_ref().ok_or(NO_LIMITS)?;
    let set = set_of(set_record).map_err(|_| UNREADABLE)?;
    if set.limits.is_empty() {
        return Err(NO_LIMITS);
    }
    if held.positions.iter().any(|position| {
        position.instrument_id == change.instrument_id && position.unit != change.unit
    }) {
        return Err("the book holds the bond in another unit than the trade's size");
    }
    let unit = Some(change.unit);
    let applied =
        applied(held, std::slice::from_ref(&change), &[unit]).map_err(|refused| match refused {
            NotApplied::Rows(rows) => rows.first().map_or(UNREADABLE, |row| row.reason),
            NotApplied::TooLarge => "the trade would take the book past its position bound",
            NotApplied::Invalid(_) => UNREADABLE,
        })?;
    evaluated(
        state,
        (traded.book.version, set_record.version),
        &set.limits,
        &applied,
        &traded.acknowledgements,
        evaluated_at,
        terms,
        |view| {
            let mut statuses = BTreeMap::new();
            for item in &view.limits {
                *statuses.entry(item.evaluation.status).or_default() += 1;
            }
            serde_json::to_value(view).map(|status| TradeCheck { status, statuses })
        },
    )
    .await
    .map_err(|_| UNREADABLE)?
    .map_err(|_| UNREADABLE)
}

/// Why changes cannot be applied to a book.
enum NotApplied {
    /// Rows that change a held position other than in quantity, or past exact
    /// representation.
    Rows(Vec<RowError>),
    /// The changed book holds too many positions.
    TooLarge,
    /// The changed book is invalid.
    Invalid(ReferenceError),
}

impl NotApplied {
    fn into_response(self) -> Response {
        match self {
            Self::Rows(mut errors) => {
                let truncated = errors.len() > MAX_ROW_ERRORS;
                errors.truncate(MAX_ROW_ERRORS);
                rows_rejected(CHECK_REJECTED, &errors, truncated)
            }
            Self::TooLarge => too_large(),
            Self::Invalid(error) => reference_error(error),
        }
    }
}

/// Why a row may not change a held position, if it may not: a row changes only the
/// quantity, so a unit, reference version or classification it states must be the held one.
fn differs(
    held: &BookPosition,
    row: &BookPosition,
    unit: Option<QuantityUnit>,
) -> Option<&'static str> {
    if unit.is_some_and(|unit| unit != held.unit) {
        return Some("a change keeps the held position's unit");
    }
    if row.reference_version.is_some() && row.reference_version != held.reference_version {
        return Some("a change keeps the held position's reference version");
    }
    if row.sector.is_some() && row.sector != held.sector {
        return Some("a change keeps the held position's sector");
    }
    if row.rating.is_some() && row.rating != held.rating {
        return Some("a change keeps the held position's rating");
    }
    None
}

/// `held` with `rows` applied: each row's quantity is added to the held
/// position, a position a row brings to exactly zero is dropped, and each new instrument
/// follows the held positions in row order. `units` are the units the rows stated.
fn applied(
    held: &BookDefinition,
    rows: &[BookPosition],
    units: &[Option<QuantityUnit>],
) -> Result<BookDefinition, NotApplied> {
    let index: HashMap<&str, usize> = held
        .positions
        .iter()
        .enumerate()
        .map(|(at, position)| (position.instrument_id.as_str(), at))
        .collect();
    let mut book = held.clone();
    let mut changed = vec![false; book.positions.len()];
    let mut added = Vec::new();
    let mut errors = Vec::new();
    for (row_index, (row, unit)) in rows.iter().zip(units).enumerate() {
        let Some(&at) = index.get(row.instrument_id.as_str()) else {
            added.push(row.clone());
            continue;
        };
        let (Some(position), Some(flag)) = (book.positions.get_mut(at), changed.get_mut(at)) else {
            return Err(NotApplied::Invalid(ReferenceError::Unavailable));
        };
        let refused = differs(position, row, *unit).or_else(|| {
            match position
                .quantity
                .decimal()
                .checked_add(row.quantity.decimal())
            {
                Some(sum) => {
                    position.quantity = ExactDecimal::new(sum);
                    *flag = true;
                    None
                }
                None => Some("the changed quantity exceeds exact representation"),
            }
        });
        if let Some(reason) = refused {
            errors.push(RowError {
                index: row_index,
                code: "INVALID_ROW",
                reason,
            });
        }
    }
    if !errors.is_empty() {
        return Err(NotApplied::Rows(errors));
    }
    let mut positions: Vec<BookPosition> = std::mem::take(&mut book.positions)
        .into_iter()
        .zip(changed)
        .filter(|(position, changed)| !(*changed && position.quantity.decimal().is_zero()))
        .map(|(position, _)| position)
        .collect();
    positions.extend(
        added
            .into_iter()
            .filter(|position| !position.quantity.decimal().is_zero()),
    );
    if positions.len() > MAX_BOOK_POSITIONS {
        return Err(NotApplied::TooLarge);
    }
    book.positions = positions;
    book.validate().map_err(NotApplied::Invalid)?;
    Ok(book)
}

// =============================================================================
// EVALUATION, SHARED WITH THE MONITOR
// =============================================================================

/// Complete accepted runtime results by instrument and priced version.
pub(crate) type Accepted = BTreeMap<String, BTreeMap<u64, Arc<PublishedValuation>>>;

/// Priced bond terms by instrument and version, and the calendar versions their results
/// record by id and version. A version is immutable, so a kept entry never goes stale.
#[derive(Default)]
pub(crate) struct PricedTerms {
    bonds: HashMap<(InstrumentId, Version), Arc<BondReferenceData>>,
    calendars: HashMap<convex::rates::ReferencePin, Arc<ResolvedCalendar>>,
}

impl PricedTerms {
    /// None kept.
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// How many priced versions are kept.
    pub(crate) fn len(&self) -> usize {
        self.bonds.len()
    }

    /// Keep only the priced versions `is_kept` keeps; the calendars are read again.
    pub(crate) fn retain(&mut self, is_kept: impl Fn(&InstrumentId, Version) -> bool) {
        self.bonds
            .retain(|(instrument, version), _| is_kept(instrument, *version));
        self.calendars.clear();
    }
}

/// The accepted result a position reads, by analytics by book's rule: the version it
/// pins, or else the latest.
fn position_result<'a>(
    accepted: &'a Accepted,
    position: &BookPosition,
) -> Option<&'a PublishedValuation> {
    let versions = accepted.get(position.instrument_id.as_str())?;
    match position.reference_version {
        Some(pin) => versions.get(&pin.get()),
        None => versions.last_key_value().map(|(_, result)| result),
    }
    .map(Arc::as_ref)
}

/// The instrument version a result priced.
pub(crate) fn priced_version(valuation: &PublishedValuation) -> Option<(InstrumentId, Version)> {
    match &valuation.result.provenance().subject {
        ValuationSubject::InstrumentVersion {
            instrument_id,
            version,
        } => Some((instrument_id.clone(), *version)),
        _ => None,
    }
}

/// Read into `terms` the priced terms of each position's result that `terms` lacks, and
/// each calendar version the result records. A version that cannot be read is left out,
/// with a warning logged, so its position counts as missing, and a later call reads it
/// again.
pub(crate) async fn read_priced_terms(
    repo: &dyn ReferenceRepository,
    book: &BookDefinition,
    accepted: &Accepted,
    terms: &mut PricedTerms,
) {
    for position in &book.positions {
        let Some(valuation) = position_result(accepted, position) else {
            continue;
        };
        for key in recorded_calendar_versions(valuation.result.provenance()) {
            if terms.calendars.contains_key(&key) {
                continue;
            }
            let read = repo
                .get_master_version(&MasterKey::Calendar(key.id.clone()), key.version)
                .await
                .map_err(|error| error.to_string())
                .and_then(|record| record.ok_or_else(|| "it is not stored".to_owned()))
                .and_then(|record| ResolvedCalendar::of(&record).map_err(str::to_owned));
            match read {
                Ok(calendar) => {
                    terms.calendars.insert(key, Arc::new(calendar));
                }
                Err(error) => {
                    tracing::warn!(instrument = %position.instrument_id, calendar = %key.id, %error, "limit status: a priced calendar is unreadable");
                }
            }
        }
        let Some(key) = priced_version(valuation) else {
            continue;
        };
        if terms.bonds.contains_key(&key) {
            continue;
        }
        let id = convex_core::ids::InstrumentId::new(key.0.as_str());
        match repo.get_version(&id, key.1).await {
            Ok(Some(record)) => {
                if let Some(bond) = record.bond {
                    terms.bonds.insert(key, Arc::new(bond));
                }
            }
            Ok(None) => {}
            Err(error) => {
                tracing::warn!(instrument = %position.instrument_id, %error, "limit status: priced terms are unreadable");
            }
        }
    }
}

/// One position's accepted result read as an analyzer quote, with the priced terms and
/// version it read, and the calendar versions it records.
pub(crate) struct PositionRead<'t> {
    pub(crate) quote: BondQuoteOutput,
    pub(crate) bond: &'t BondReferenceData,
    pub(crate) instrument_version: Version,
    pub(crate) calendars: RecordedCalendars,
}

/// Each position's read, in book order, and the snapshots whose results were read.
pub(crate) struct PositionReads<'t> {
    pub(crate) reads: Vec<Option<PositionRead<'t>>>,
    pub(crate) snapshot_ids: BTreeSet<SnapshotId>,
}

/// Read each position of `book` from `accepted` results and their priced `terms` at the
/// runtime's `settlement` date. A position without an accepted result (by analytics by
/// book's rule), whose priced terms are not in `terms`, or whose result cannot be read as
/// an analyzer quote (with a warning logged) has no read.
pub(crate) fn read_positions<'t>(
    book: &BookDefinition,
    accepted: &Accepted,
    terms: &'t PricedTerms,
    settlement: Option<convex_core::contracts::BusinessDate>,
) -> PositionReads<'t> {
    let mut snapshot_ids = BTreeSet::new();
    let reads = book
        .positions
        .iter()
        .map(|position| {
            let valuation = position_result(accepted, position)?;
            let settlement = settlement?;
            let priced = priced_version(valuation)?;
            let bond = terms.bonds.get(&priced)?;
            let provenance = valuation.result.provenance();
            let calendars =
                RecordedCalendars::of(provenance, |pin| terms.calendars.get(pin).cloned())?;
            match convex_engine::runtime_bond_quote(valuation, settlement.date(), bond.currency) {
                Ok(quote) => {
                    snapshot_ids.insert(provenance.snapshot_id.clone());
                    Some(PositionRead {
                        quote,
                        bond: bond.as_ref(),
                        instrument_version: priced.1,
                        calendars,
                    })
                }
                Err(error) => {
                    tracing::warn!(instrument = %position.instrument_id, %error, "book read: runtime result is not a readable quote");
                    None
                }
            }
        })
        .collect();
    PositionReads {
        reads,
        snapshot_ids,
    }
}

/// Each version of a curve the results of `reads` read, as their provenance names them.
/// A snapshot's results read its curves, so each snapshot's are read once.
pub(crate) fn curve_versions(
    book: &BookDefinition,
    accepted: &Accepted,
    reads: &PositionReads<'_>,
) -> BTreeSet<CurveVersion> {
    let mut snapshots = BTreeSet::new();
    book.positions
        .iter()
        .zip(&reads.reads)
        .filter(|(_, read)| read.is_some())
        .filter_map(|(position, _)| position_result(accepted, position))
        .map(|valuation| valuation.result.provenance())
        .filter(|provenance| snapshots.insert(&provenance.snapshot_id))
        .flat_map(convex_engine::snapshot::curve_versions)
        .collect()
}

/// One evaluation of a book's limits, in set order, and the snapshots whose results it
/// read.
pub(crate) struct StatusEvaluation {
    pub(crate) evaluations: Vec<LimitEvaluation>,
    pub(crate) snapshot_ids: Vec<String>,
}

/// Evaluate `limits` on `book` at `at` against `accepted` results and their priced `terms`.
///
/// A position without a read ([`read_positions`]) makes each limit that reads market data
/// `unknown`.
pub(crate) fn evaluate_book(
    book: &BookDefinition,
    limits: &[LimitDefinition],
    accepted: &Accepted,
    terms: &PricedTerms,
    settlement: Option<convex_core::contracts::BusinessDate>,
    at: UtcTimestamp,
) -> Result<StatusEvaluation, convex_engine::EngineError> {
    let read = read_positions(book, accepted, terms, settlement);
    let positions = limit_positions(book, &read);
    let limit_book = LimitBook {
        currency: book.reporting_currency(),
        positions: &positions,
    };
    Ok(StatusEvaluation {
        evaluations: evaluate_limits(&limit_book, limits, at)?,
        snapshot_ids: snapshot_ids(read.snapshot_ids),
    })
}

/// [`evaluate_book`] on positions already read, and the book's risk at each of `tenors`
/// from the same evaluation.
pub(crate) fn evaluate_book_risk(
    book: &BookDefinition,
    limits: &[LimitDefinition],
    read: &PositionReads<'_>,
    tenors: &[convex_core::contracts::FactorTenor],
    at: UtcTimestamp,
) -> Result<convex_engine::limits::BookEvaluation, convex_engine::EngineError> {
    let positions = limit_positions(book, read);
    let limit_book = LimitBook {
        currency: book.reporting_currency(),
        positions: &positions,
    };
    convex_engine::limits::evaluate_book(&limit_book, limits, tenors, at)
}

/// The distinct snapshots read, as limit status records name them.
pub(crate) fn snapshot_ids(ids: BTreeSet<SnapshotId>) -> Vec<String> {
    ids.into_iter().map(|id| id.as_str().to_owned()).collect()
}

/// Each position of `book` as limits read it, from its read.
fn limit_positions<'b>(
    book: &'b BookDefinition,
    read: &'b PositionReads<'_>,
) -> Vec<LimitPosition<'b>> {
    book.positions
        .iter()
        .zip(&read.reads)
        .map(|(position, read)| LimitPosition {
            instrument_id: &position.instrument_id,
            quantity: position.quantity.decimal(),
            unit: position.unit,
            rating: position.rating.as_deref(),
            quote: read.as_ref().map(|read| &read.quote),
            terms: read.as_ref().map(|read| LimitTerms::of(read.bond)),
        })
        .collect()
}
