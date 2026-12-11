//! Calendars, written under their approval rule.
//!
//! A calendar change reprices whatever pins the calendar, so it is proposed by one reference
//! writer and approved by another unless a policy says otherwise. The generic reference
//! routes accept a calendar only where its rule commits it at once for the caller.
#![forbid(unsafe_code)]
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;

use axum::extract::rejection::{JsonRejection, QueryRejection};
use axum::extract::{Query, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use convex_core::contracts::{BusinessDate, ReferenceDataId, Version};
use convex_engine::calendars::ResolvedCalendar;
use convex_engine::ports::calendar::Weekday;
use convex_engine::ports::reference_master::{
    CalendarDefinition, MasterDefinition, MasterKey, MasterKind, MasterRecord,
};
use convex_engine::ports::reference_repository::{ReferenceError, ReferenceRepository};
use serde::{Deserialize, Serialize};

use crate::access::{AccessContext, Action};
use crate::approvals::{authorize_calendar_sources, open_proposals, put, Submission};
use crate::handlers::AppState;
use crate::limits::read_master;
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
    put(&state, &ctx, &headers, change, Submission::ByRule)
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

/// `GET /api/v1/reference/calendars/holidays` query.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct HolidaysQuery {
    calendar_id: ReferenceDataId,
    version: Version,
    year: i32,
}

/// One calendar version's days off in one year, inside its coverage.
#[derive(Serialize)]
struct CalendarYear {
    calendar_id: ReferenceDataId,
    version: Version,
    year: i32,
    /// The first date of the year the calendar covers.
    from: BusinessDate,
    /// The last date of the year the calendar covers.
    until: BusinessDate,
    weekend_days: Vec<Weekday>,
    holidays: Vec<BusinessDate>,
}

/// `GET /api/v1/reference/calendars/holidays?calendar_id=&version=&year=`: one calendar
/// version's weekend days and holidays in a year, as pricing reads them, compiled or a
/// stored table. A year its coverage starts or ends in is read over the dates it covers; a
/// year it does not cover is refused. The caller needs the source the calendar names.
pub(crate) async fn get_holidays(
    State(state): State<Arc<AppState>>,
    ctx: Option<Extension<AccessContext>>,
    query: Result<Query<HolidaysQuery>, QueryRejection>,
) -> Response {
    holidays(&state, &ctx, query)
        .await
        .unwrap_or_else(|response| response)
}

async fn holidays(
    state: &AppState,
    ctx: &Option<Extension<AccessContext>>,
    query: Result<Query<HolidaysQuery>, QueryRejection>,
) -> Result<Response, Response> {
    let invalid = |reason| reference_error(ReferenceError::InvalidInput(reason));
    let Ok(Query(query)) = query else {
        return Err(invalid("name one version of one calendar, and a year"));
    };
    let key = MasterKey::Calendar(query.calendar_id.clone());
    let record = read_master(state, &key, Some(query.version)).await?;
    authorize_calendar_sources(state, ctx, Action::ReferenceRead, [&record.definition])?;
    let unsupported = |reason| reference_error(ReferenceError::Unsupported(reason));
    // Resolved apart from the calendars pricing holds, which an operator's read of an old
    // version would otherwise displace.
    let calendar = ResolvedCalendar::of(&record).map_err(unsupported)?;
    // A year past what the calendar's rules read is the caller's to change, as one past
    // its coverage is.
    let days = calendar
        .holidays_in(query.year)
        .map_err(invalid)?
        .ok_or_else(|| invalid("the calendar does not cover the year"))?;
    Ok(Json(CalendarYear {
        calendar_id: query.calendar_id,
        version: record.version,
        year: query.year,
        from: days.from,
        until: days.until,
        weekend_days: days.weekend_days,
        holidays: days.holidays,
    })
    .into_response())
}
