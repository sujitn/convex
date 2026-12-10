//! Calendars, written under their approval rule.
//!
//! A calendar change reprices whatever pins the calendar, so it is proposed by one reference
//! writer and approved by another unless a policy says otherwise. The generic reference
//! routes accept a calendar only where its rule commits it at once for the caller.
#![forbid(unsafe_code)]
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;

use axum::extract::rejection::JsonRejection;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use convex_core::contracts::ReferenceDataId;
use convex_engine::ports::reference_master::{
    CalendarDefinition, MasterDefinition, MasterKey, MasterKind, MasterRecord,
};
use convex_engine::ports::reference_repository::{ReferenceError, ReferenceRepository};
use serde::{Deserialize, Serialize};

use crate::access::{AccessContext, Action};
use crate::approvals::{authorize_calendar_sources, open_proposals, put};
use crate::handlers::AppState;
use crate::reference::reference_error;

/// The calendar whose open proposal is approved or withdrawn.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CalendarKey {
    calendar_id: ReferenceDataId,
}

impl From<CalendarKey> for MasterKey {
    fn from(key: CalendarKey) -> Self {
        Self::Calendar(key.calendar_id)
    }
}

/// `PUT /api/v1/reference/calendars`: commit or propose one calendar's whole definition. See
/// [`crate::approvals::put`] for the headers and replies.
pub(crate) async fn put_calendar(
    State(state): State<Arc<AppState>>,
    ctx: Option<Extension<AccessContext>>,
    headers: HeaderMap,
    payload: Result<Json<CalendarDefinition>, JsonRejection>,
) -> Response {
    let Ok(Json(calendar)) = payload else {
        return reference_error(ReferenceError::InvalidInput("invalid calendar JSON"));
    };
    let change = MasterDefinition::Calendar(std::sync::Arc::new(calendar));
    put(&state, &ctx, &headers, change)
        .await
        .unwrap_or_else(|response| response)
}

#[derive(Serialize)]
struct ProposalList {
    proposals: Vec<MasterRecord>,
}

/// `GET /api/v1/reference/calendars/proposals`: the open proposals to change a calendar,
/// for a caller granted the source each one's calendar names.
pub(crate) async fn get_proposals(
    State(state): State<Arc<AppState>>,
    ctx: Option<Extension<AccessContext>>,
) -> Response {
    let repo: &dyn ReferenceRepository = state.engine.reference_repository().as_ref();
    let calendars = format!("{}/", MasterKind::Calendar.prefix());
    let proposals = match open_proposals(repo, &calendars).await {
        Ok(proposals) => proposals,
        Err(error) => return reference_error(error),
    };
    let changes = proposals
        .iter()
        .filter_map(|record| match &record.definition {
            MasterDefinition::Proposal(proposal) => Some(proposal.change.as_ref()),
            _ => None,
        });
    if let Err(refusal) = authorize_calendar_sources(&state, &ctx, Action::ReferenceRead, changes) {
        return refusal;
    }
    Json(ProposalList { proposals }).into_response()
}
