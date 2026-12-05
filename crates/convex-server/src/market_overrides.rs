//! Market overrides over HTTP: a value a person sets in place of an observed one, for one
//! market data set, until it expires.
//!
//! The desk's own marks go through `/api/v1/market/levels`; every other override is proposed
//! and approved here as its set's approval policy says.
#![forbid(unsafe_code)]
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
// Internal early-return errors are the finished HTTP response itself.
#![allow(clippy::result_large_err)]

use std::sync::Arc;

use axum::extract::rejection::{JsonRejection, QueryRejection};
use axum::extract::{Query, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use convex_core::contracts::{SourceId, UtcTimestamp};
use convex_engine::ports::market_data_set::MarketDataSetId;
use convex_engine::ports::market_override::{
    MarketOverride, MarketOverrideKey, OverrideReason, OverrideTarget,
};
use convex_engine::ports::quote_event::QuoteValue;
use convex_engine::ports::reference_master::*;
use convex_engine::ports::reference_repository::{ReferenceError, ReferenceRepository};
use serde::{Deserialize, Serialize};

use crate::access::AccessContext;
use crate::approvals::{open_proposals, put};
use crate::handlers::AppState;
use crate::limits::conflict;
use crate::reference::{now, reference_error};
use convex_engine::market_data_sets::records_under;

/// Overrides in force in one set, other than the desk's marks of its own bonds.
const MAX_SET_OVERRIDES: usize = 4_096;

/// `PUT /api/v1/market/overrides` body.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct OverrideRequest {
    set_id: MarketDataSetId,
    target: OverrideTarget,
    value: QuoteValue,
    reason: OverrideReason,
    #[serde(default)]
    note: Option<String>,
    /// When the observed value applies again, at most thirty days ahead. An earlier one
    /// ends an override early.
    expires_at: UtcTimestamp,
}

/// `PUT /api/v1/market/overrides`: override one target in one set. See
/// [`crate::approvals::put`] for the headers and replies.
pub(crate) async fn put_override(
    State(state): State<Arc<AppState>>,
    ctx: Option<Extension<AccessContext>>,
    headers: HeaderMap,
    payload: Result<Json<OverrideRequest>, JsonRejection>,
) -> Response {
    let Ok(Json(request)) = payload else {
        return reference_error(ReferenceError::InvalidInput("invalid market override JSON"));
    };
    if request.reason == OverrideReason::DeskMark {
        return reference_error(ReferenceError::InvalidInput(
            "the desk marks its levels through /api/v1/market/levels",
        ));
    }
    propose(&state, &ctx, &headers, request)
        .await
        .unwrap_or_else(|response| response)
}

async fn propose(
    state: &AppState,
    ctx: &Option<Extension<AccessContext>>,
    headers: &HeaderMap,
    request: OverrideRequest,
) -> Result<Response, Response> {
    let from = now().map_err(reference_error)?;
    let change = new_override(
        MarketOverrideKey {
            set_id: request.set_id,
            target: request.target,
        },
        request.value,
        request.reason,
        EffectiveInterval {
            from,
            until: Some(request.expires_at),
        },
    )
    .map_err(reference_error)?;
    let change = MarketOverride {
        note: request.note,
        ..change
    };
    let change = MasterDefinition::MarketOverride(Box::new(change));
    put(state, ctx, headers, change).await
}

/// Refuse to commit or propose `change` where its set already holds
/// [`MAX_SET_OVERRIDES`] in force. A mark is exempt: the desk has one a bond it quotes.
pub(crate) async fn within_set_bound(
    repo: &dyn ReferenceRepository,
    change: &MarketOverride,
    replaced: Option<&MasterRecord>,
) -> Result<(), Response> {
    let at = now().map_err(reference_error)?;
    let counts = |record: &MasterRecord| {
        matches!(&record.definition, MasterDefinition::MarketOverride(held)
            if !held.is_desk_mark() && !held.effective.has_ended_by(at))
    };
    if change.is_desk_mark() || replaced.is_some_and(counts) {
        return Ok(());
    }
    let prefix = MarketOverrideKey::set_prefix(&change.set_id);
    let held = records_under(repo, MasterKind::MarketOverride, &prefix)
        .await
        .map_err(reference_error)?;
    if held.iter().filter(|record| counts(record)).count() < MAX_SET_OVERRIDES {
        return Ok(());
    }
    Err(conflict(
        "SET_OVERRIDES_EXCEEDED",
        "the set already holds 4,096 overrides in force",
    ))
}

/// An override not yet submitted: the approval flow names its subjects and its request.
pub(crate) fn new_override(
    key: MarketOverrideKey,
    value: QuoteValue,
    reason: OverrideReason,
    effective: EffectiveInterval,
) -> Result<MarketOverride, ReferenceError> {
    Ok(MarketOverride {
        set_id: key.set_id,
        target: key.target,
        value,
        reason,
        note: None,
        proposed_by: String::new(),
        approved_by: String::new(),
        proposal_version: None,
        effective,
        provenance: ReferenceProvenance {
            source: SourceId::new("approvals-api").map_err(|_| ReferenceError::Unavailable)?,
            evidence_reference: String::new(),
        },
    })
}

/// Every override in force at `at` whose identity starts with `prefix`.
pub(crate) async fn in_force(
    repo: &dyn ReferenceRepository,
    prefix: &str,
    at: UtcTimestamp,
) -> Result<Vec<MasterRecord>, ReferenceError> {
    let mut records = records_under(repo, MasterKind::MarketOverride, prefix).await?;
    records.retain(|record| {
        matches!(&record.definition, MasterDefinition::MarketOverride(held)
            if !held.effective.has_ended_by(at))
    });
    Ok(records)
}

/// `GET /api/v1/market/overrides` query.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SetQuery {
    set_id: MarketDataSetId,
}

#[derive(Serialize)]
struct OverrideList {
    set_id: MarketDataSetId,
    overrides: Vec<MasterRecord>,
    proposals: Vec<MasterRecord>,
}

/// `GET /api/v1/market/overrides?set_id=`: the set's overrides in force now, the desk's
/// marks among them, and its open proposals.
pub(crate) async fn get_overrides(
    State(state): State<Arc<AppState>>,
    query: Result<Query<SetQuery>, QueryRejection>,
) -> Response {
    let Ok(Query(SetQuery { set_id })) = query else {
        return reference_error(ReferenceError::InvalidInput("name one market data set"));
    };
    let repo: &dyn ReferenceRepository = state.engine.reference_repository().as_ref();
    let at = match now() {
        Ok(at) => at,
        Err(error) => return reference_error(error),
    };
    let prefix = MarketOverrideKey::set_prefix(&set_id);
    let overrides = in_force(repo, &prefix, at).await;
    let proposals = open_proposals(repo, &format!("market_override/{prefix}")).await;
    match (overrides, proposals) {
        (Ok(overrides), Ok(proposals)) => Json(OverrideList {
            set_id,
            overrides,
            proposals,
        })
        .into_response(),
        (Err(error), _) | (_, Err(error)) => reference_error(error),
    }
}
