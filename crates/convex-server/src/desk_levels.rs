//! The desk's levels: `POST /api/v1/market/levels` marks the level of a bond quoted by a
//! yield or a spread, and `GET /api/v1/market/levels` reads every mark back.
//!
//! A mark is an override of its bond's level in the server's override set, from its commit
//! until the set's next cutoff, so it survives a restart. The Live plan reads those bonds'
//! levels from the desk's source, which the quote ingress refuses a feed's event on.
#![forbid(unsafe_code)]
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
// Internal early-return errors are the finished HTTP response itself.
#![allow(clippy::result_large_err)]

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use axum::extract::rejection::JsonRejection;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use chrono::NaiveTime;
use convex_core::contracts::{self, ExactDecimal, RequestId, UtcTimestamp};
use convex_core::ids::InstrumentId;
use convex_engine::level_pricing::check_level;
use convex_engine::ports::market_data_set::MarketDataSetId;
use convex_engine::ports::market_override::{MarketOverrideKey, OverrideReason, OverrideTarget};
use convex_engine::ports::quote_event::{QuoteField, QuoteValue};
use convex_engine::ports::reference_master::{
    EffectiveInterval, MasterDefinition, MasterKey, ReferenceLookup,
};
use convex_engine::ports::reference_repository::{ReferenceError, ReferenceRepository};
use convex_engine::ports::snapshot::QuoteRequirement;
use serde::{Deserialize, Serialize};

use crate::access::AccessContext;
use crate::approvals::{is_open_proposal, submit, Replacement};
use crate::book_close::next_due;
use crate::error::ApiError;
use crate::handlers::AppState;
use crate::limits::current;
use crate::market::{ingress_error, rejected, QuoteIngress, RowError, MAX_BATCH};
use crate::market_overrides::{in_force, new_override};
use crate::reference::{now, reference_error};

/// Why a plan cannot take the desk's levels.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DeskLevelsError {
    /// No bond of the plan reads its level from the source.
    #[error("no bond of the plan reads its level from desk_level_source {0}")]
    Unused(String),
    /// A quote on the source reads something other than one level.
    #[error("the plan reads {0} from desk_level_source as more than one yield or spread")]
    NotALevel(String),
}

/// The desk's level source, the set its marks are saved in, and the level field of each
/// bond the plan reads from it.
pub struct DeskLevels {
    source: String,
    set_id: MarketDataSetId,
    fields: HashMap<InstrumentId, QuoteField>,
    /// The same bonds in instrument id order, as they are read back.
    order: Vec<InstrumentId>,
}

/// A mark in force, its level as sent.
#[derive(Debug, Clone, Serialize)]
struct DeskMark {
    level: ExactDecimal,
    marked_at: UtcTimestamp,
    expires_at: Option<UtcTimestamp>,
}

impl DeskLevels {
    /// The bonds of the plan whose quotes come from `source`, each read by one yield or
    /// spread field. A plan with none, or with another quote on it, is refused: a typo
    /// would otherwise mark nothing, and a price on the source is not the desk's level.
    pub fn from_plan(
        source: &str,
        set_id: MarketDataSetId,
        quotes: &[QuoteRequirement],
    ) -> Result<Self, DeskLevelsError> {
        let mut fields = HashMap::new();
        for quote in quotes.iter().filter(|quote| quote.key.source == source) {
            let instrument_id = quote.key.instrument_id.clone();
            let field = match quote.fields.as_slice() {
                [field @ (QuoteField::MidYield | QuoteField::MidSpread)] => *field,
                _ => return Err(DeskLevelsError::NotALevel(instrument_id.as_str().into())),
            };
            fields.insert(instrument_id, field);
        }
        if fields.is_empty() {
            return Err(DeskLevelsError::Unused(source.into()));
        }
        let mut order: Vec<_> = fields.keys().cloned().collect();
        order.sort_by(|a, b| a.as_str().cmp(b.as_str()));
        Ok(Self {
            source: source.into(),
            set_id,
            fields,
            order,
        })
    }

    /// The desk's level source.
    pub fn source(&self) -> &str {
        &self.source
    }

    /// The override a mark of `instrument_id` is saved as.
    fn override_key(&self, instrument_id: &InstrumentId) -> Result<MarketOverrideKey, Response> {
        let instrument_id = contracts::InstrumentId::new(instrument_id.as_str())
            .map_err(|_| ApiError::invalid("invalid instrument id").into_response())?;
        Ok(MarketOverrideKey {
            set_id: self.set_id.clone(),
            target: OverrideTarget::BondLevel { instrument_id },
        })
    }
}

/// `POST /api/v1/market/levels` body.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeskLevelBatch {
    /// The desk's level source, named so access scopes the write to it.
    source: String,
    /// 1 through [`MAX_BATCH`] marks, one a bond.
    levels: Vec<DeskLevel>,
}

/// One bond's level, absolute: sending it twice marks it twice at the same level.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DeskLevel {
    pub(crate) instrument_id: InstrumentId,
    /// The rule's field, `mid_yield` or `mid_spread`, so a level in the wrong unit is
    /// refused rather than read as the other.
    field: QuoteField,
    /// A decimal yield (0.0525) or basis points of spread, as the field reads.
    level: ExactDecimal,
}

/// Mark the desk's levels for the Live runtime. 202 means saved, not yet priced: each
/// bond's result arrives on the WebSocket. Where the desk's marks need a second subject,
/// 202 means proposed, and `proposed` counts them. Each level is checked against its bond's rule
/// in force now: a bond the desk does not quote, a field other than its rule's, or a
/// level outside its method's range refuses the whole batch with 422 `QUOTES_REJECTED`.
pub(crate) async fn post_levels(
    State(state): State<Arc<AppState>>,
    ctx: Option<Extension<AccessContext>>,
    ingress: Option<Extension<Arc<QuoteIngress>>>,
    payload: Result<Json<DeskLevelBatch>, JsonRejection>,
) -> Response {
    let batch = match payload {
        Ok(Json(batch)) => batch,
        Err(rejection) => return ApiError::from(rejection).into_response(),
    };
    let Some((ingress, desk)) = ingress
        .as_ref()
        .and_then(|Extension(ingress)| Some((ingress, ingress.desk_levels()?)))
    else {
        return ApiError::unavailable("this server takes no desk levels").into_response();
    };
    if batch.source != desk.source {
        return ApiError::invalid("levels are marked on the desk's level source only")
            .into_response();
    }
    if batch.levels.is_empty() || batch.levels.len() > MAX_BATCH {
        return ApiError::invalid(format!("a batch marks 1 to {MAX_BATCH} levels")).into_response();
    }
    let mut seen = HashSet::new();
    if !batch
        .levels
        .iter()
        .all(|level| seen.insert(&level.instrument_id))
    {
        return ApiError::invalid("a batch marks each bond once").into_response();
    }
    let now = match crate::curves::known_at_or_now(None) {
        Ok(now) => now,
        Err(error) => return error.into_response(),
    };
    let lookup = ReferenceLookup {
        as_of: now,
        known_at: now,
    };
    let mut rows = Vec::new();
    for (index, level) in batch.levels.iter().enumerate() {
        match refusal(&state, desk, lookup, level).await {
            Ok(None) => {}
            Ok(Some((code, reason))) => rows.push(RowError {
                index,
                code,
                reason,
            }),
            Err(error) => return error.into_response(),
        }
    }
    if let Err(error) = rejected(rows) {
        return ingress_error(error);
    }
    // A mark is saved to be priced, so a server whose runtime is not running refuses it.
    if let Err(error) = ingress.require_runtime() {
        return ingress_error(error);
    }
    save_marks(&state, &ctx, desk, &batch.levels)
        .await
        .unwrap_or_else(|response| response)
}

/// Save `levels` as overrides in the desk's set in one command, each until the set's next
/// cutoff. A mark replaces whatever its bond's override was, so pages marking at once
/// cannot refuse each other.
async fn save_marks(
    state: &AppState,
    ctx: &Option<Extension<AccessContext>>,
    desk: &DeskLevels,
    levels: &[DeskLevel],
) -> Result<Response, Response> {
    let repo: &dyn ReferenceRepository = state.engine.reference_repository().as_ref();
    let mut writes = state.approval_writes.lock().await;
    let set = current(repo, MasterKey::MarketDataSet(desk.set_id.clone()))
        .await
        .map_err(reference_error)?;
    let Some(MasterDefinition::MarketDataSet(set)) = set.map(|record| record.definition) else {
        return Err(reference_error(ReferenceError::NotFound));
    };
    let from = now().map_err(reference_error)?;
    let cutoff = NaiveTime::from_num_seconds_from_midnight_opt(set.cutoff_utc_seconds, 0)
        .ok_or_else(|| reference_error(ReferenceError::Unavailable))?;
    let until = UtcTimestamp::from_datetime(next_due(from.datetime(), cutoff))
        .map_err(|_| reference_error(ReferenceError::Unavailable))?;
    let effective = EffectiveInterval {
        from,
        until: Some(until),
    };
    let mut changes = Vec::with_capacity(levels.len());
    for level in levels {
        let key = desk.override_key(&level.instrument_id)?;
        let replaced = current(repo, MasterKey::MarketOverride(key.clone()))
            .await
            .map_err(reference_error)?;
        let value = QuoteValue {
            value: level.level.decimal(),
            unit: level.field.unit(),
        };
        let mark = new_override(key, value, OverrideReason::DeskMark, effective)
            .map_err(reference_error)?;
        changes.push(Replacement {
            definition: MasterDefinition::MarketOverride(Box::new(mark)),
            replaced,
        });
    }
    // A mark is absolute, so a retry marks the same level again and needs no key of its own:
    // this one only has to be new.
    let replaced = changes.first().and_then(|change| change.replaced.as_ref());
    let replaced = replaced.map_or(0, |record| record.version.get());
    let key = format!(
        "desk-marks:{}:{replaced}",
        from.datetime().timestamp_micros()
    );
    let key = RequestId::new(key).map_err(|_| reference_error(ReferenceError::Unavailable))?;
    let records = submit(state, ctx, &mut writes, key, changes).await?;
    let first = records
        .first()
        .ok_or_else(|| reference_error(ReferenceError::Unavailable))?;
    let (saved_at, proposed) = (first.recorded_at, is_open_proposal(first));
    let receipt = MarkReceipt {
        accepted: if proposed { 0 } else { records.len() },
        receive_time_ms: saved_at.datetime().timestamp_millis(),
        proposed: proposed.then_some(records.len()),
    };
    Ok((StatusCode::ACCEPTED, Json(receipt)).into_response())
}

/// `POST /api/v1/market/levels` reply.
#[derive(Serialize)]
struct MarkReceipt {
    /// Levels saved, which the runtime prices after this returns.
    accepted: usize,
    /// When they were saved, as each priced quote carries it.
    receive_time_ms: i64,
    /// Levels awaiting approval, where the desk's marks need it.
    #[serde(skip_serializing_if = "Option::is_none")]
    proposed: Option<usize>,
}

/// Why `level` is refused, if it is: a bond the plan does not read from the desk, a field
/// other than the plan's, or a level outside the range of the method its rule in force
/// quotes it by, as a request pricing it would check.
async fn refusal(
    state: &AppState,
    desk: &DeskLevels,
    lookup: ReferenceLookup,
    level: &DeskLevel,
) -> Result<Option<(&'static str, &'static str)>, ApiError> {
    match desk.fields.get(&level.instrument_id) {
        None => {
            return Ok(Some((
                "NOT_DESK_QUOTED",
                "the plan does not read this bond's level from the desk",
            )))
        }
        Some(field) if *field != level.field => {
            return Ok(Some((
                "WRONG_LEVEL_FIELD",
                "the bond's rule quotes it by its other level field",
            )))
        }
        Some(_) => {}
    }
    let rule = state
        .engine
        .reference_repository()
        .pricing_rule_for_valuation(&level.instrument_id, lookup)
        .await
        .map_err(|_| ApiError::unavailable("the bond's rule could not be read"))?;
    let Some(method) = rule
        .map(|rule| rule.method)
        .filter(|method| method.level_field() == Some(level.field))
    else {
        return Ok(Some((
            "NOT_DESK_QUOTED",
            "the bond's rule in force does not quote it by a level",
        )));
    };
    Ok(check_level(&method, level.level.decimal()).err().map(|_| {
        (
            "LEVEL_OUT_OF_RANGE",
            "the level is outside its method's range",
        )
    }))
}

/// One bond as `GET /api/v1/market/levels` reads it back.
#[derive(Serialize)]
struct MarkedBond<'a> {
    instrument_id: &'a InstrumentId,
    field: QuoteField,
    mark: Option<DeskMark>,
}

#[derive(Serialize)]
struct DeskLevelsReply<'a> {
    source: &'a str,
    levels: Vec<MarkedBond<'a>>,
}

/// `GET /api/v1/market/levels`: the desk's source and each bond's mark in force, in
/// instrument id order, `null` without one.
pub(crate) async fn get_levels(
    State(state): State<Arc<AppState>>,
    ingress: Option<Extension<Arc<QuoteIngress>>>,
) -> Response {
    let Some(desk) = ingress
        .as_ref()
        .and_then(|Extension(ingress)| ingress.desk_levels())
    else {
        return ApiError::unavailable("this server takes no desk levels").into_response();
    };
    let repo: &dyn ReferenceRepository = state.engine.reference_repository().as_ref();
    let held = match now() {
        Ok(at) => {
            in_force(
                repo,
                &MarketOverrideKey::bond_level_prefix(&desk.set_id),
                at,
            )
            .await
        }
        Err(error) => Err(error),
    };
    let held = match held {
        Ok(held) => held,
        Err(error) => return reference_error(error),
    };
    let mut marks: HashMap<&str, (QuoteField, DeskMark)> = held
        .iter()
        .filter_map(|record| {
            let MasterDefinition::MarketOverride(held) = &record.definition else {
                return None;
            };
            let OverrideTarget::BondLevel { instrument_id } = &held.target else {
                return None;
            };
            let mark = DeskMark {
                level: ExactDecimal::new(held.value.value),
                marked_at: record.recorded_at,
                expires_at: held.effective.until,
            };
            Some((instrument_id.as_str(), (held.level_field()?, mark)))
        })
        .collect();
    let levels = desk
        .order
        .iter()
        .filter_map(|instrument_id| {
            let field = *desk.fields.get(instrument_id)?;
            let mark = marks.remove(instrument_id.as_str());
            Some(MarkedBond {
                instrument_id,
                field,
                mark: mark
                    .filter(|(marked, _)| *marked == field)
                    .map(|(_, mark)| mark),
            })
        })
        .collect();
    Json(DeskLevelsReply {
        source: &desk.source,
        levels,
    })
    .into_response()
}
