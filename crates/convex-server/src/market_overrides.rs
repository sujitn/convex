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
use axum::http::{HeaderMap, StatusCode};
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

use crate::access::http::authorize_caller;
use crate::access::{AccessContext, Action, Admission, DataScope, Resource, ResourceKind};
use crate::approvals::{open_proposals, put, Submission};
use crate::books::typed_error;
use crate::curves::request_cutoff;
use crate::handlers::AppState;
use crate::limits::conflict;
use crate::market_data_sets::{analytics_permit, run_admitted};
use crate::reference::{now, reference_error};
use convex_engine::market_data_sets::{on_blocking_pool, override_records_in_force, records_under};
use convex_engine::{BrokenCurveGroup, CurveGroupTrial};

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

/// `PUT /api/v1/market/overrides`: override one target in one set, at once or as a proposal
/// as its set's approval policy says. See [`crate::approvals::put`] for the headers and
/// replies.
pub(crate) async fn put_override(
    State(state): State<Arc<AppState>>,
    ctx: Option<Extension<AccessContext>>,
    headers: HeaderMap,
    payload: Result<Json<OverrideRequest>, JsonRejection>,
) -> Response {
    submit_override(&state, &ctx, &headers, payload, Submission::ByRule)
        .await
        .unwrap_or_else(|response| response)
}

/// `POST /api/v1/market/overrides/propose`: propose an override of one target in one set,
/// whatever its set's approval policy, answering `202` with the proposal. It refuses a target
/// with an open proposal that could still be approved, and a key a commit was made under.
/// The headers are [`put_override`]'s.
pub(crate) async fn propose_override(
    State(state): State<Arc<AppState>>,
    ctx: Option<Extension<AccessContext>>,
    headers: HeaderMap,
    payload: Result<Json<OverrideRequest>, JsonRejection>,
) -> Response {
    submit_override(&state, &ctx, &headers, payload, Submission::ProposalOnly)
        .await
        .unwrap_or_else(|response| response)
}

async fn submit_override(
    state: &AppState,
    ctx: &Option<Extension<AccessContext>>,
    headers: &HeaderMap,
    payload: Result<Json<OverrideRequest>, JsonRejection>,
    submission: Submission,
) -> Result<Response, Response> {
    let change = MasterDefinition::MarketOverride(Box::new(requested_override(payload)?));
    put(state, ctx, headers, change, submission).await
}

/// The override a request's body asks for, which is not a mark.
fn requested_override(
    payload: Result<Json<OverrideRequest>, JsonRejection>,
) -> Result<MarketOverride, Response> {
    let Ok(Json(request)) = payload else {
        return Err(reference_error(ReferenceError::InvalidInput(
            "invalid market override JSON",
        )));
    };
    if request.reason == OverrideReason::DeskMark {
        return Err(reference_error(ReferenceError::InvalidInput(
            "the desk marks its levels through /api/v1/market/levels",
        )));
    }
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
    Ok(MarketOverride {
        note: request.note,
        ..change
    })
}

/// Refuse to commit or propose `change` in place of `replaced` at `at` where its request is
/// invalid, its set is full ([`within_set_bound`]) or a Live curve could not be built with it
/// ([`leaves_curves_built`]). A retry is answered first: it may come after the override expired.
pub(crate) async fn admit_override(
    state: &AppState,
    ctx: &Option<Extension<AccessContext>>,
    change: &MarketOverride,
    replaced: Option<&MasterRecord>,
    at: UtcTimestamp,
) -> Result<(), Response> {
    change.validate_request().map_err(reference_error)?;
    let repo: &dyn ReferenceRepository = state.engine.reference_repository().as_ref();
    within_set_bound(repo, change, replaced, at).await?;
    leaves_curves_built(state, ctx, change, replaced).await
}

/// Refuse to commit or propose `change` where its set already holds
/// [`MAX_SET_OVERRIDES`] in force at `at`. A mark is exempt: the desk has one a bond it quotes.
async fn within_set_bound(
    repo: &dyn ReferenceRepository,
    change: &MarketOverride,
    replaced: Option<&MasterRecord>,
    at: UtcTimestamp,
) -> Result<(), Response> {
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

/// Refuse `change`, which would stand in place of `replaced`, where the Live runtime has built
/// a curve group that it could not build with it. A bond's level, which moves no curve, and a
/// change that only ends `replaced` sooner are not tried, and a trial that could not be made
/// refuses nothing. The refusal names the instrument to a caller who may override the group's
/// curves, and no one else.
async fn leaves_curves_built(
    state: &AppState,
    ctx: &Option<Extension<AccessContext>>,
    change: &MarketOverride,
    replaced: Option<&MasterRecord>,
) -> Result<(), Response> {
    let is_bond_level = matches!(change.target, OverrideTarget::BondLevel { .. });
    if is_bond_level || change.only_ends_sooner(replaced) {
        return Ok(());
    }
    let cutoff = request_cutoff(&state.engine, None).map_err(IntoResponse::into_response)?;
    let broken = match state.engine.trial_override(cutoff, change.clone()).await {
        Ok(trial) => trial.broken_group(),
        Err(error) => {
            tracing::warn!("an override was not tried on the Live curves: {error}");
            None
        }
    };
    let Some(broken) = broken else {
        return Ok(());
    };
    let curves = broken.curve_ids.iter();
    let curves: Vec<_> = curves
        .map(|curve_id| Resource::new(ResourceKind::Curve, curve_id.as_str()))
        .collect();
    let market = [DataScope::Market];
    let access = &state.access;
    let reason = match authorize_caller(access, ctx, Action::OverrideWrite, &market, &curves) {
        Ok(()) => broken.to_string(),
        Err(_) => "with this override a curve group is not built".to_owned(),
    };
    Err(typed_error(
        StatusCode::UNPROCESSABLE_ENTITY,
        "OVERRIDE_BREAKS_CURVE",
        &reason,
    ))
}

/// The curves an override moves, without it and with it.
#[derive(Serialize)]
pub(crate) struct OverrideTrialReply {
    /// The server's time.
    evaluated_at: UtcTimestamp,
    /// The group the override is refused for, if it is.
    broken_group: Option<BrokenCurveGroup>,
    /// Each curve group it moves, after those the group depends on.
    groups: Vec<CurveGroupTrial>,
}

/// `POST /api/v1/market/overrides/trial`: the Live curves the override [`put_override`]'s body
/// asks for would move, without it and with it. It sets and proposes nothing.
pub(crate) async fn trial_override(
    State(state): State<Arc<AppState>>,
    Extension(admission): Extension<Arc<Admission>>,
    payload: Result<Json<OverrideRequest>, JsonRejection>,
) -> Result<Json<OverrideTrialReply>, Response> {
    let change = requested_override(payload)?;
    change.validate_request().map_err(reference_error)?;
    let permit = analytics_permit(&state)?;
    let cutoff = request_cutoff(&state.engine, None).map_err(IntoResponse::into_response)?;
    let engine = state.engine.clone();
    let tried = run_admitted(permit, admission, async move {
        let trial = engine.trial_override(cutoff, change).await?;
        on_blocking_pool(move || Ok((trial.broken_group(), trial.groups()))).await
    });
    let (broken_group, groups) = tried.await?;
    Ok(Json(OverrideTrialReply {
        evaluated_at: now().map_err(reference_error)?,
        broken_group,
        groups,
    }))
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
    let overrides = override_records_in_force(repo, &prefix, at).await;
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
