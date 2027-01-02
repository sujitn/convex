//! Frozen market data sets over HTTP, and the desk close set each book's close pins.
//!
//! A desk close set is frozen from the Live runtime's results, by a trader or by a book's
//! close. A control set is frozen as a copy of a desk close with the controllers' overrides
//! in place. Either is then signed off, as its approval policy says.
#![forbid(unsafe_code)]
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
// Internal early-return errors are the finished HTTP response itself.
#![allow(clippy::result_large_err)]

use std::future::Future;
use std::sync::Arc;

use axum::extract::rejection::{JsonRejection, QueryRejection};
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use convex_core::contracts::{
    BusinessDate, CurveId, ReferenceDataId, RequestId, SourceId, UtcTimestamp, Version,
};
use convex_engine::curve_instances::{CurveInstanceError, CurveInstances};
use convex_engine::market_data_sets::{
    control_image, levels_read, on_blocking_pool, overrides_in_force, ChainSelection, SetCurves,
    SetCurvesError,
};
use convex_engine::ports::approval::{ApprovalRule, ApprovalScope};
use convex_engine::ports::market_data_set::{
    DatedMarketDataSet, DatedSetKey, DatedSetPin, MarketDataSetDefinition, MarketDataSetId,
    MarketDataSetImage, SetPurpose,
};
use convex_engine::ports::reference_master::*;
use convex_engine::ports::reference_repository::{ReferenceError, ReferenceRepository};
use convex_engine::ports::runtime::PublishedValuation;
use convex_engine::ports::TraitError;
use serde::{Deserialize, Serialize};
use tokio::sync::OwnedSemaphorePermit;

use crate::access::{recorded_subject, AccessContext, Admission};
use crate::approvals::{evidence, grantee, policy_rule, refused, require_role, written};
use crate::book_close::{utc_date, BOOK_CLOSE};
use crate::books::typed_error;
use crate::core_workflow::CoreWorkflowExtension;
use crate::error::ApiError;
use crate::handlers::AppState;
use crate::limits::{
    commit, commit_time, conflict, current, different_payload, read_master, retained,
};
use crate::reference::{expected_version, key, now, reference_error, with_reference_version};

fn store_error(error: TraitError) -> Response {
    ApiError::stored(error).into_response()
}

fn set_of(record: &MasterRecord) -> Result<&DatedMarketDataSet, Response> {
    match &record.definition {
        MasterDefinition::DatedMarketDataSet(set) => Ok(set),
        _ => Err(reference_error(ReferenceError::Unavailable)),
    }
}

/// The definition of `set_id`.
pub(crate) async fn market_data_set(
    repo: &dyn ReferenceRepository,
    set_id: &MarketDataSetId,
) -> Result<MarketDataSetDefinition, Response> {
    let record = current(repo, MasterKey::MarketDataSet(set_id.clone()))
        .await
        .map_err(reference_error)?;
    match record.map(|record| record.definition) {
        Some(MasterDefinition::MarketDataSet(set)) => Ok(*set),
        _ => Err(reference_error(ReferenceError::NotFound)),
    }
}

/// The values a set is frozen with.
struct SetValues {
    image: MarketDataSetImage,
    /// The instant the values are at.
    as_of: UtcTimestamp,
    /// The instant its overrides are in force.
    frozen_at: UtcTimestamp,
    copied_from: Option<DatedSetPin>,
}

/// Most times a freeze reads its chains before it is refused.
const MAX_CHAIN_READS: usize = 3;

/// The desk close `set`'s values now: each bond's level as `results` read it, the
/// observations it selects and its overrides in force.
async fn live_values(
    state: &AppState,
    set: &MarketDataSetDefinition,
    results: &[Arc<PublishedValuation>],
) -> Result<SetValues, Response> {
    let repo: &dyn ReferenceRepository = state.engine.reference_repository().as_ref();
    let at = now().map_err(reference_error)?;
    let mut selection = ChainSelection::read(repo, set, at)
        .await
        .map_err(reference_error)?;
    let mut stable = None;
    for _ in 0..MAX_CHAIN_READS {
        // The set is frozen at the instant its chains are read: each value is aged at it,
        // and nothing read is later than it.
        let read = state
            .observations
            .read_chains(&selection.chains, &selection.rules)
            .map_err(crate::market::ingress_error)?;
        // Its groups and rules are those in force at that instant too.
        let at_read = ChainSelection::read(repo, set, read.read_at)
            .await
            .map_err(reference_error)?;
        if at_read == selection {
            stable = Some(read);
            break;
        }
        selection = at_read;
    }
    let Some(read) = stable else {
        let reason = "the set's curve groups or market data rules changed each time it was read";
        return Err(ApiError::unavailable(reason).into_response());
    };
    let as_of = read.read_at;
    let mut missing = selection.conflicting;
    missing.extend(read.missing);
    let image = MarketDataSetImage {
        levels: levels_read(results, state.engine.runtime_quote_sources()),
        observations: read.observations,
        missing,
        groups_not_in_force: selection.groups_not_in_force,
        overrides: overrides_in_force(repo, &set.set_id, as_of)
            .await
            .map_err(reference_error)?,
    };
    Ok(SetValues {
        image,
        as_of,
        frozen_at: as_of,
        copied_from: None,
    })
}

/// A control set's values: the desk close `copied`, with the control set's own overrides.
async fn copied_values(
    state: &AppState,
    set: &MarketDataSetDefinition,
    copied: DatedSetPin,
) -> Result<SetValues, Response> {
    let repo: &dyn ReferenceRepository = state.engine.reference_repository().as_ref();
    let (record, image) = frozen_set(state, &copied.master_key(), Some(copied.version)).await?;
    let as_of = set_of(&record)?.as_of();
    let frozen_at = commit_time([as_of]).map_err(reference_error)?;
    let overrides = overrides_in_force(repo, &set.set_id, frozen_at)
        .await
        .map_err(reference_error)?;
    Ok(SetValues {
        image: control_image(image, overrides),
        as_of,
        frozen_at,
        copied_from: Some(copied),
    })
}

/// Freeze `set` with `values`, as a later version where its date is frozen already. Values
/// that have not changed since write nothing. The caller holds `approval_writes`.
async fn freeze(
    state: &AppState,
    set: &MarketDataSetDefinition,
    values: SetValues,
    frozen_by: Option<String>,
    idempotency_key: RequestId,
    provenance: ReferenceProvenance,
) -> Result<MasterRecord, Response> {
    let repo: &dyn ReferenceRepository = state.engine.reference_repository().as_ref();
    let business_date = utc_date(values.as_of)?;
    let dated = DatedSetKey {
        set_id: set.set_id.clone(),
        business_date,
    };
    let image_id = state
        .engine
        .market_data_set_store()
        .save_image(&values.image)
        .await
        .map_err(store_error)?;
    let held = current(repo, MasterKey::DatedMarketDataSet(dated))
        .await
        .map_err(reference_error)?;
    let mut corrects = None;
    if let Some(record) = &held {
        let replaced = set_of(record)?;
        if replaced.image_id == image_id && replaced.copied_from == values.copied_from {
            return Ok(record.clone());
        }
        // A correction stays one until it is signed off itself.
        corrects = match replaced.signed_off_by {
            Some(_) => Some(record.version),
            None => replaced.corrects,
        };
    }
    let floor = held.iter().map(|record| record.recorded_at);
    let at = commit_time(floor.chain([values.frozen_at])).map_err(reference_error)?;
    let change = MasterChange {
        expected_version: held.map(|record| record.version),
        definition: MasterDefinition::DatedMarketDataSet(Box::new(DatedMarketDataSet {
            set_id: set.set_id.clone(),
            business_date,
            image_id,
            copied_from: values.copied_from,
            frozen_by,
            frozen_at: values.frozen_at,
            signed_off_by: None,
            corrects,
            effective: EffectiveInterval {
                from: values.as_of,
                until: None,
            },
            provenance,
        })),
    };
    commit(state, idempotency_key, vec![change], at)
        .await
        .map_err(reference_error)?
        .into_iter()
        .next()
        .ok_or_else(|| reference_error(ReferenceError::Unavailable))
}

/// Freeze the desk close set the runtime reads overrides from, with the levels `results`
/// read, for a close taken by `frozen_by`, or by the schedule. None where the runtime reads
/// no desk close set.
pub(crate) async fn freeze_desk_close(
    state: &AppState,
    results: &[Arc<PublishedValuation>],
    frozen_by: Option<String>,
) -> Result<Option<MasterRecord>, Response> {
    let repo: &dyn ReferenceRepository = state.engine.reference_repository().as_ref();
    let Some(set_id) = state.engine.market_data_set_id() else {
        return Ok(None);
    };
    let set = market_data_set(repo, set_id).await?;
    if set.purpose != SetPurpose::DeskClose {
        return Ok(None);
    }
    let _writes = state.approval_writes.lock().await;
    let values = live_values(state, &set, results).await?;
    // A close that is retried reads its values again, so this key only has to be new.
    let micros = values.as_of.datetime().timestamp_micros();
    let unavailable = |_| reference_error(ReferenceError::Unavailable);
    let idempotency_key = RequestId::new(format!("close-set:{micros}")).map_err(unavailable)?;
    let provenance = ReferenceProvenance {
        source: SourceId::new(BOOK_CLOSE).map_err(unavailable)?,
        evidence_reference: format!("{BOOK_CLOSE}:{idempotency_key}"),
    };
    freeze(state, &set, values, frozen_by, idempotency_key, provenance)
        .await
        .map(Some)
}

/// The pin of a frozen set's `record`.
pub(crate) fn pin_of(record: &MasterRecord) -> Result<DatedSetPin, Response> {
    let dated = set_of(record)?;
    Ok(DatedSetPin {
        set_id: dated.set_id.clone(),
        business_date: dated.business_date,
        version: record.version,
    })
}

/// The rule in force for freezing and signing off a set of `purpose`.
async fn rule(
    repo: &dyn ReferenceRepository,
    purpose: SetPurpose,
    at: UtcTimestamp,
) -> Result<ApprovalRule, Response> {
    let scope = ApprovalScope::Purpose(purpose);
    policy_rule(repo, MasterKind::DatedMarketDataSet, scope, at).await
}

/// `POST /api/v1/market/sets/freeze` body.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct FreezeRequest {
    set_id: MarketDataSetId,
    /// The frozen desk close a control set copies; absent for a desk close set.
    #[serde(default)]
    copy_of: Option<DatedSetPin>,
}

/// `POST /api/v1/market/sets/freeze`: freeze a desk close set's values now, or a control set
/// as a copy of a desk close. `Idempotency-Key` is required. Answers `201` or `200` with the
/// date's record, which is the one already frozen where no value has changed since.
pub(crate) async fn post_freeze(
    State(state): State<Arc<AppState>>,
    ctx: Option<Extension<AccessContext>>,
    headers: HeaderMap,
    payload: Result<Json<FreezeRequest>, JsonRejection>,
) -> Response {
    freeze_set(&state, &ctx, &headers, payload)
        .await
        .unwrap_or_else(|response| response)
}

async fn freeze_set(
    state: &AppState,
    ctx: &Option<Extension<AccessContext>>,
    headers: &HeaderMap,
    payload: Result<Json<FreezeRequest>, JsonRejection>,
) -> Result<Response, Response> {
    let Ok(Json(request)) = payload else {
        return Err(reference_error(ReferenceError::InvalidInput(
            "name one market data set, and the desk close a control set copies",
        )));
    };
    let idempotency_key = key(headers).map_err(reference_error)?;
    let repo: &dyn ReferenceRepository = state.engine.reference_repository().as_ref();
    let set = market_data_set(repo, &request.set_id).await?;
    let caller = grantee(state, ctx)?;
    let rule = rule(repo, set.purpose, now().map_err(reference_error)?).await?;
    require_role(&caller, rule.proposer_role)?;
    let frozen_by = recorded_subject(ctx);
    let _writes = state.approval_writes.lock().await;
    if let Some(prior) = repo
        .get_commit(&idempotency_key)
        .await
        .map_err(reference_error)?
    {
        return match prior.master_records.first() {
            Some(record)
                if set_of(record).is_ok_and(|held| {
                    held.set_id == request.set_id
                        && held.copied_from == request.copy_of
                        && held.frozen_by.as_ref() == Some(&frozen_by)
                        && held.signed_off_by.is_none()
                }) =>
            {
                Ok(written(record))
            }
            _ => Err(reference_error(different_payload())),
        };
    }
    let values = match (set.purpose, request.copy_of) {
        (SetPurpose::DeskClose, None) => {
            let results = state.engine.runtime_results_page(None, usize::MAX).results;
            if results.is_empty() {
                return Err(
                    ApiError::unavailable("the Live runtime has no results to freeze")
                        .into_response(),
                );
            }
            live_values(state, &set, &results).await?
        }
        (SetPurpose::Control, Some(copied)) => copied_values(state, &set, copied).await?,
        (SetPurpose::DeskClose | SetPurpose::Control, _) => {
            return Err(reference_error(ReferenceError::InvalidInput(
                "a control set copies a desk close, and no other set does",
            )))
        }
        (SetPurpose::Live | SetPurpose::Scenario, _) => {
            return Err(reference_error(ReferenceError::Unsupported(
                "only a desk close or control set is frozen",
            )))
        }
    };
    let provenance = evidence(&idempotency_key)?;
    let frozen_by = Some(frozen_by);
    freeze(state, &set, values, frozen_by, idempotency_key, provenance)
        .await
        .map(|record| written(&record))
}

/// `POST /api/v1/market/sets/sign-off`: sign off one business date's frozen set. `If-Match`
/// names its version, and `Idempotency-Key` is required.
pub(crate) async fn post_sign_off(
    State(state): State<Arc<AppState>>,
    ctx: Option<Extension<AccessContext>>,
    headers: HeaderMap,
    payload: Result<Json<DatedSetKey>, JsonRejection>,
) -> Response {
    sign_off(&state, &ctx, &headers, payload)
        .await
        .unwrap_or_else(|response| response)
}

async fn sign_off(
    state: &AppState,
    ctx: &Option<Extension<AccessContext>>,
    headers: &HeaderMap,
    payload: Result<Json<DatedSetKey>, JsonRejection>,
) -> Result<Response, Response> {
    let Ok(Json(dated)) = payload else {
        return Err(reference_error(ReferenceError::InvalidInput(
            "name one business date of one market data set",
        )));
    };
    let idempotency_key = key(headers).map_err(reference_error)?;
    let expected = expected_version(headers).map_err(reference_error)?;
    let repo: &dyn ReferenceRepository = state.engine.reference_repository().as_ref();
    let caller = grantee(state, ctx)?;
    let subject = recorded_subject(ctx);
    let _writes = state.approval_writes.lock().await;
    let dated_key = MasterKey::DatedMarketDataSet(dated.clone());
    if let Some(record) = retained(repo, &idempotency_key, &dated_key)
        .await
        .map_err(reference_error)?
    {
        let is_this_sign_off = record.version.get() == expected.get() + 1
            && set_of(&record)?.signed_off_by.as_ref() == Some(&subject);
        return if is_this_sign_off {
            Ok(written(&record))
        } else {
            Err(reference_error(different_payload()))
        };
    }
    let record = current(repo, dated_key)
        .await
        .map_err(reference_error)?
        .ok_or_else(|| reference_error(ReferenceError::NotFound))?;
    if record.version != expected {
        return Err(conflict(
            "VERSION_CONFLICT",
            "If-Match must name the set's current version",
        ));
    }
    let held = set_of(&record)?;
    if held.signed_off_by.is_some() {
        return Err(conflict("SET_SIGNED_OFF", "the set is already signed off"));
    }
    let at = commit_time([record.recorded_at]).map_err(reference_error)?;
    let purpose = market_data_set(repo, &dated.set_id).await?.purpose;
    let rule = rule(repo, purpose, at).await?;
    require_role(&caller, rule.approver_role)?;
    if !state.access.is_local_development() {
        // A set the schedule froze has no subject to be independent of.
        let frozen_by = held.frozen_by.as_deref().unwrap_or_default();
        let refusal = rule.refusal(frozen_by, held.frozen_at, &subject, caller.kind, at);
        if let Some(refusal) = refusal {
            return Err(refused(refusal));
        }
    }
    let signed_off = DatedMarketDataSet {
        signed_off_by: Some(subject),
        provenance: evidence(&idempotency_key)?,
        ..held.clone()
    };
    let change = MasterChange {
        expected_version: Some(expected),
        definition: MasterDefinition::DatedMarketDataSet(Box::new(signed_off)),
    };
    commit(state, idempotency_key, vec![change], at)
        .await
        .map_err(reference_error)?
        .first()
        .map(written)
        .ok_or_else(|| reference_error(ReferenceError::Unavailable))
}

/// The record of one business date of a set, at `version` or the current one, and its values.
async fn frozen_set(
    state: &AppState,
    key: &MasterKey,
    version: Option<Version>,
) -> Result<(MasterRecord, MarketDataSetImage), Response> {
    let record = read_master(state, key, version).await?;
    let image = state
        .engine
        .market_data_set_store()
        .image(&set_of(&record)?.image_id)
        .await
        .map_err(store_error)?
        .ok_or_else(|| reference_error(ReferenceError::Unavailable))?;
    Ok((record, image))
}

/// `GET /api/v1/market/sets` query.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DatedSetQuery {
    set_id: MarketDataSetId,
    business_date: BusinessDate,
    #[serde(default)]
    version: Option<Version>,
}

#[derive(Serialize)]
struct FrozenSetView {
    record: MasterRecord,
    values: MarketDataSetImage,
}

/// `GET /api/v1/market/sets?set_id=&business_date=[&version=]`: one business date's frozen
/// set and its values.
pub(crate) async fn get_set(
    State(state): State<Arc<AppState>>,
    query: Result<Query<DatedSetQuery>, QueryRejection>,
) -> Response {
    let Ok(Query(query)) = query else {
        return reference_error(ReferenceError::InvalidInput(
            "name one business date of one market data set",
        ));
    };
    let key = MasterKey::DatedMarketDataSet(DatedSetKey {
        set_id: query.set_id,
        business_date: query.business_date,
    });
    match frozen_set(&state, &key, query.version).await {
        Ok((record, values)) => {
            let version = record.version;
            let view = FrozenSetView { record, values };
            with_reference_version(Json(view).into_response(), version)
        }
        Err(response) => response,
    }
}

/// `GET /api/v1/market/sets/curves` query.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SetCurvesQuery {
    set_id: MarketDataSetId,
    business_date: BusinessDate,
    curve_group_id: ReferenceDataId,
    #[serde(default)]
    version: Option<Version>,
}

/// `GET /api/v1/market/sets/curves?set_id=&business_date=&curve_group_id=[&version=]`: one
/// curve group built from a frozen set. The build is repeatable and is not stored, so Live
/// prices are unaffected.
pub(crate) async fn get_set_curves(
    State(state): State<Arc<AppState>>,
    Extension(admission): Extension<Arc<Admission>>,
    core: CoreWorkflowExtension,
    query: Result<Query<SetCurvesQuery>, QueryRejection>,
) -> Response {
    let Ok(Query(query)) = query else {
        return reference_error(ReferenceError::InvalidInput(
            "name one business date of one market data set, and a curve group",
        ));
    };
    match build_set_curves(&state, admission, core, query, |_, curves| Ok(curves)).await {
        Ok((version, curves)) => with_reference_version(Json(curves).into_response(), version),
        Err(response) => response,
    }
}

/// `GET /api/v1/market/sets/index-levels` query.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SetIndexLevelsQuery {
    set_id: MarketDataSetId,
    business_date: BusinessDate,
    curve_group_id: ReferenceDataId,
    curve_id: CurveId,
    #[serde(default)]
    version: Option<Version>,
}

/// `GET /api/v1/market/sets/index-levels?set_id=&business_date=&curve_group_id=&curve_id=`
/// `[&version=]`: an inflation curve's index levels by month, published and projected, with
/// its group built from a frozen set. Nothing is stored.
pub(crate) async fn get_set_index_levels(
    State(state): State<Arc<AppState>>,
    Extension(admission): Extension<Arc<Admission>>,
    core: CoreWorkflowExtension,
    query: Result<Query<SetIndexLevelsQuery>, QueryRejection>,
) -> Response {
    let Ok(Query(query)) = query else {
        return reference_error(ReferenceError::InvalidInput(
            "name one business date of one market data set, a curve group and a curve",
        ));
    };
    let curve_id = query.curve_id;
    let set_curves = SetCurvesQuery {
        set_id: query.set_id,
        business_date: query.business_date,
        curve_group_id: query.curve_group_id,
        version: query.version,
    };
    let index_levels = move |group_curves: &[CurveId], curves: CurveInstances| {
        if group_curves.contains(&curve_id) {
            curves.inflation_curve_levels(&curve_id)
        } else {
            Ok(None)
        }
    };
    match build_set_curves(&state, admission, core, set_curves, index_levels).await {
        Ok((version, Some(levels))) => {
            with_reference_version(Json(levels).into_response(), version)
        }
        Ok((_, None)) => typed_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "NOT_AN_INFLATION_CURVE",
            "the curve group builds no inflation curve of this id",
        ),
        Err(response) => response,
    }
}

/// `read` of the group `query` names, built from its frozen set with the groups beneath it,
/// and the set's version. `read` takes the IDs of the group's own curves, and every curve built.
async fn build_set_curves<T: Send + 'static>(
    state: &AppState,
    admission: Arc<Admission>,
    core: CoreWorkflowExtension,
    query: SetCurvesQuery,
    read: impl FnOnce(&[CurveId], CurveInstances) -> Result<T, CurveInstanceError> + Send + 'static,
) -> Result<(Version, T), Response> {
    let permit = analytics_permit(state)?;
    let key = MasterKey::DatedMarketDataSet(DatedSetKey {
        set_id: query.set_id,
        business_date: query.business_date,
    });
    let (record, image) = frozen_set(state, &key, query.version).await?;
    let repo: &dyn ReferenceRepository = state.engine.reference_repository().as_ref();
    let version = record.version;
    let curves = SetCurves::read(
        repo,
        set_of(&record)?,
        version,
        image,
        &query.curve_group_id,
    )
    .await
    .map_err(curves_error)?;
    let group_curves = curves.group_curve_ids(&query.curve_group_id).to_vec();
    let built = run_admitted(permit, admission, async move {
        let fixings = core.as_ref().map(|core| core.fixings.as_ref());
        let built = curves.build(fixings).await?;
        on_blocking_pool(move || read(&group_curves, built.instances)).await
    });
    Ok((version, built.await?))
}

/// One of the slots calculations share; refused when none is free.
pub(crate) fn analytics_permit(state: &AppState) -> Result<OwnedSemaphorePermit, Response> {
    let slots = state.analytics_slots.clone();
    slots
        .try_acquire_owned()
        .map_err(|_| crate::access::http::response(crate::access::AccessError::Quota))
}

/// What `calculation` on a set's curves gives. `permit` and `admission` are held until it ends:
/// they belong to it, not to the request awaiting it.
pub(crate) async fn run_admitted<T: Send + 'static>(
    permit: OwnedSemaphorePermit,
    admission: Arc<Admission>,
    calculation: impl Future<Output = Result<T, SetCurvesError>> + Send + 'static,
) -> Result<T, Response> {
    tokio::spawn(async move {
        let _held = (permit, admission);
        calculation.await
    })
    .await
    .map_err(|_| reference_error(ReferenceError::Unavailable))?
    .map_err(curves_error)
}

fn curves_error(error: SetCurvesError) -> Response {
    match error {
        SetCurvesError::NotInForce(_) => typed_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "CURVE_GROUP_NOT_IN_FORCE",
            &error.to_string(),
        ),
        SetCurvesError::Reference(error) => reference_error(error),
        SetCurvesError::FixingsUnavailable(_) | SetCurvesError::Stopped => {
            reference_error(ReferenceError::Unavailable)
        }
        SetCurvesError::NotSelected { .. } => typed_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "CURVE_GROUP_NOT_SELECTED",
            &error.to_string(),
        ),
        SetCurvesError::Linked(_)
        | SetCurvesError::UpstreamNotBuilt(_)
        | SetCurvesError::Build(_) => typed_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "SET_CURVES_NOT_BUILT",
            &error.to_string(),
        ),
    }
}
