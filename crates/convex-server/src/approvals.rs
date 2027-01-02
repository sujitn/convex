//! The approval flow: who may propose a governed change, and who may approve it.
//!
//! Market overrides and approval policies are written only here, and calendars here or, where
//! their rule commits them at once, through the generic reference routes. Where the rule in
//! force needs no second subject the change commits at once; otherwise it waits as a
//! proposal, and approving it commits the change and closes the proposal together. A change
//! sent to a route that only proposes always waits as a proposal. Under local development
//! requests carry no subject: every other change commits at once, and any caller may approve
//! or withdraw a proposal.
//!
//! A book's limits keep their own routes and records, under the same rule type.
#![forbid(unsafe_code)]
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
// Internal early-return errors are the finished HTTP response itself.
#![allow(clippy::result_large_err)]

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::extract::rejection::JsonRejection;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use convex_core::contracts::{RequestId, SourceId, UtcTimestamp, Version};
use convex_engine::market_data_sets::records_under;
use convex_engine::ports::access::Role;
use convex_engine::ports::approval::{
    ApprovalPolicyDefinition, ApprovalPolicyKey, ApprovalRefusal, ApprovalRule, ApprovalScope,
    ProposalClosure, ProposalDefinition,
};
use convex_engine::ports::reference_master::*;
use convex_engine::ports::reference_repository::*;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::access::http::{authorize_resources, response};
use crate::access::{
    recorded_subject, AccessContext, AccessError, Action, DataScope, Grantee, Resource,
    ResourceKind,
};
use crate::books::{optional_expected, typed_error};
use crate::handlers::AppState;
use crate::limits::{after, commit, commit_time, conflict, current, different_payload};
use crate::market_data_sets::market_data_set;
use crate::market_overrides::admit_override;
use crate::reference::{expected_version, key, now, reference_error, with_reference_version};

/// How long a superseded desk mark is kept. A desk re-marks its bonds all day, and the
/// repository holds a million versions.
const MARK_HISTORY: chrono::Duration = chrono::Duration::days(1);
/// How long a mark's receipt is kept. The repository holds 100,000, and a mark is never
/// retried by its receipt.
const MARK_RECEIPTS: chrono::Duration = chrono::Duration::minutes(10);
/// How long a superseded version of any other override is kept.
const OVERRIDE_HISTORY: chrono::Duration = chrono::Duration::days(7);
/// How long any other override's request can be retried under its idempotency key.
const OVERRIDE_RECEIPTS: chrono::Duration = chrono::Duration::days(1);
/// The least time between two retention passes.
const RETENTION_INTERVAL: Duration = Duration::from_secs(10 * 60);

/// Serializes the writes of overrides, frozen market data sets, approval policies and their
/// proposals, so each is checked against the versions it replaces, and times the retention of
/// overrides.
#[derive(Default)]
pub(crate) struct ApprovalWrites {
    last_retention: Option<Instant>,
}

/// The approval lock, held from an approval check until the write it admits commits.
pub(crate) type ApprovalLock<'a> = tokio::sync::MutexGuard<'a, ApprovalWrites>;

impl ApprovalWrites {
    /// Start a retention pass when none has started within [`RETENTION_INTERVAL`]. It runs
    /// before the write it comes with, so a full repository recovers.
    fn retain(&mut self, state: &AppState, at: UtcTimestamp) {
        let due = self
            .last_retention
            .is_none_or(|last| last.elapsed() >= RETENTION_INTERVAL);
        let since = |versions, receipts| {
            let before = |age| UtcTimestamp::from_datetime(at.datetime() - age).ok();
            Some(KeptSince {
                versions: before(versions)?,
                receipts: before(receipts)?,
            })
        };
        let (true, Some(marks), Some(others)) = (
            due,
            since(MARK_HISTORY, MARK_RECEIPTS),
            since(OVERRIDE_HISTORY, OVERRIDE_RECEIPTS),
        ) else {
            return;
        };
        self.last_retention = Some(Instant::now());
        let repository = state.engine.reference_repository().clone();
        let runtime = tokio::runtime::Handle::current();
        tokio::task::spawn_blocking(move || {
            let retention = OverrideRetention { marks, others };
            match runtime.block_on(repository.prune_overrides(retention)) {
                Ok(pruned) => tracing::info!(
                    versions = pruned.versions,
                    receipts = pruned.receipts,
                    "override history pruned"
                ),
                Err(error) => tracing::warn!(%error, "override history was not pruned"),
            }
        });
    }
}

/// The refusal of a generic reference write naming an override, a frozen market data set, an
/// approval policy or a proposal: their approval rules hold only on their own routes.
pub(crate) fn approval_route_required() -> Response {
    route_required(
        "market overrides, frozen market data sets, approval policies and proposals are written only through their own routes",
    )
}

/// A generic reference write refused because a change it names is approved on its own route.
fn route_required(message: &'static str) -> Response {
    typed_error(StatusCode::FORBIDDEN, "APPROVAL_ROUTE_REQUIRED", message)
}

/// Who the caller is to an approval rule: their identity kind and roles.
pub(crate) fn grantee(
    state: &AppState,
    ctx: &Option<Extension<AccessContext>>,
) -> Result<Grantee, Response> {
    match ctx {
        Some(Extension(ctx)) => state.access.grantee(ctx).map_err(response),
        None => Err(response(AccessError::Unauthenticated)),
    }
}

pub(crate) fn require_role(caller: &Grantee, role: Role) -> Result<(), Response> {
    if caller.roles.contains(&role) {
        return Ok(());
    }
    Err(typed_error(
        StatusCode::FORBIDDEN,
        "APPROVAL_ROLE",
        "the approval policy names another role for this change",
    ))
}

pub(crate) fn evidence(idempotency_key: &RequestId) -> Result<ReferenceProvenance, Response> {
    Ok(ReferenceProvenance {
        source: SourceId::new("approvals-api")
            .map_err(|_| reference_error(ReferenceError::Unavailable))?,
        evidence_reference: format!("approvals-api:{idempotency_key}"),
    })
}

/// The rule in force at `at` for `change`: its policy's, or the default where none is. Only
/// overrides, approval policies and calendars are governed. Requests under local development
/// carry no identity, so no rule there needs a second subject: a change commits at once, and
/// any caller approves a proposal.
async fn rule_for(
    state: &AppState,
    change: &MasterDefinition,
    at: UtcTimestamp,
) -> Result<ApprovalRule, Response> {
    let repo: &dyn ReferenceRepository = state.engine.reference_repository().as_ref();
    let scope = match change {
        MasterDefinition::ApprovalPolicy(_) => None,
        MasterDefinition::Calendar(_) => Some(ApprovalScope::ReferenceData),
        MasterDefinition::MarketOverride(held) if held.is_desk_mark() => {
            Some(ApprovalScope::DeskMarks)
        }
        MasterDefinition::MarketOverride(held) => Some(ApprovalScope::Purpose(
            market_data_set(repo, &held.set_id).await?.purpose,
        )),
        _ => {
            return Err(reference_error(ReferenceError::InvalidInput(
                "no approval rule governs this kind of change",
            )))
        }
    };
    let rule = match scope {
        Some(scope) => policy_rule(repo, change.kind(), scope, at).await?,
        None => ApprovalRule::POLICIES,
    };
    Ok(if state.access.is_local_development() {
        ApprovalRule {
            needs_second_subject: false,
            ..rule
        }
    } else {
        rule
    })
}

/// Admit a generic reference write: one naming no calendar, or one whose calendar rule in
/// force commits it at once for the caller. Any other calendar change is proposed and
/// approved through its own route. Where the command names a calendar, the approval lock
/// is returned, for the caller to hold until it commits, so no policy changes in between.
/// A command already committed under its key passes, for the repository to answer as it
/// first answered or refuse a different payload.
pub(crate) async fn admit_reference_write<'a>(
    state: &'a AppState,
    ctx: &Option<Extension<AccessContext>>,
    command: &ReferenceCommand,
) -> Result<Option<ApprovalLock<'a>>, Response> {
    // A calendar's rule depends on its kind alone, so the first stands for every one.
    let Some(calendar) = command
        .master_changes
        .iter()
        .find(|change| change.definition.kind() == MasterKind::Calendar)
    else {
        return Ok(None);
    };
    let caller = grantee(state, ctx)?;
    let repo: &dyn ReferenceRepository = state.engine.reference_repository().as_ref();
    let writes = state.approval_writes.lock().await;
    let committed = repo
        .get_commit(&command.idempotency_key)
        .await
        .map_err(reference_error)?;
    if committed.is_some() {
        return Ok(Some(writes));
    }
    let rule = rule_for(state, &calendar.definition, now().map_err(reference_error)?).await?;
    require_role(&caller, rule.proposer_role)?;
    if rule.commits_at_once(caller.kind) {
        Ok(Some(writes))
    } else {
        Err(route_required(
            "this calendar change needs approval: write it through /api/v1/reference/calendars",
        ))
    }
}

/// Refuse a caller without `action` on the source each calendar among `changes` names, the
/// source of its holidays. A proposal's own provenance names the server, so the access
/// layer does not scan these replies; a decision's body names only the calendar, and a
/// listing names none.
pub(crate) fn authorize_calendar_sources<'a>(
    state: &AppState,
    ctx: &Option<Extension<AccessContext>>,
    action: Action,
    changes: impl IntoIterator<Item = &'a MasterDefinition>,
) -> Result<(), Response> {
    let sources: BTreeSet<&str> = changes
        .into_iter()
        .filter_map(|change| match change {
            MasterDefinition::Calendar(calendar) => Some(calendar.provenance.source.as_str()),
            _ => None,
        })
        .collect();
    if sources.is_empty() {
        return Ok(());
    }
    let named: Vec<Resource> = sources
        .into_iter()
        .map(|source| Resource::new(ResourceKind::Source, source))
        .collect();
    authorize_resources(&state.access, ctx, action, &[DataScope::Reference], &named)
}

/// The rule in force at `at` for changes of `governed_kind` in `scope`: its policy's, or the
/// default where none is.
pub(crate) async fn policy_rule(
    repo: &dyn ReferenceRepository,
    governed_kind: MasterKind,
    scope: ApprovalScope,
    at: UtcTimestamp,
) -> Result<ApprovalRule, Response> {
    let policy = MasterKey::ApprovalPolicy(ApprovalPolicyKey {
        governed_kind,
        scope,
    });
    let lookup = ReferenceLookup {
        as_of: at,
        known_at: at,
    };
    let policy = repo
        .get_master_at(&policy, lookup)
        .await
        .map_err(reference_error)?;
    Ok(match policy.map(|record| record.definition) {
        Some(MasterDefinition::ApprovalPolicy(policy)) => policy.rule,
        _ => ApprovalRule::default_for(scope),
    })
}

/// Who proposed and approved a change, and when and how it commits.
struct Approval<'a> {
    proposed_by: &'a str,
    approved_by: &'a str,
    proposal_version: Option<Version>,
    at: UtcTimestamp,
    provenance: &'a ReferenceProvenance,
}

/// `change` as it commits under `approval`.
fn approved(change: &MasterDefinition, approval: &Approval<'_>) -> MasterDefinition {
    let mut change = change.clone();
    match &mut change {
        MasterDefinition::MarketOverride(change) => {
            change.proposed_by = approval.proposed_by.to_owned();
            change.approved_by = approval.approved_by.to_owned();
            change.proposal_version = approval.proposal_version;
            change.effective.from = approval.at;
            change.provenance = approval.provenance.clone();
        }
        MasterDefinition::ApprovalPolicy(change) => {
            change.effective.from = approval.at;
            change.provenance = approval.provenance.clone();
        }
        // A calendar commits as proposed: its effective dates and provenance are its
        // holidays' own, and what commits is what was reviewed.
        _ => {}
    }
    change
}

/// How a change is submitted.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Submission {
    /// As its approval rule says: at once where the rule allows it for the caller, otherwise
    /// as a proposal.
    ByRule,
    /// Always as a proposal, under any rule and under local development, and never in place
    /// of an open proposal that could still be approved.
    ProposalOnly,
}

/// A change to submit, with the current record it replaces.
pub(crate) struct Replacement {
    pub(crate) definition: MasterDefinition,
    pub(crate) replaced: Option<MasterRecord>,
}

/// Commit `changes` in one command, or open a proposal of each where their approval rule
/// needs a second subject or `submission` asks for one; all take the first one's rule. Returns
/// the records written, which are proposals where they await approval.
pub(crate) async fn submit(
    state: &AppState,
    ctx: &Option<Extension<AccessContext>>,
    writes: &mut ApprovalWrites,
    idempotency_key: RequestId,
    changes: Vec<Replacement>,
    submission: Submission,
) -> Result<Vec<MasterRecord>, Response> {
    let repo: &dyn ReferenceRepository = state.engine.reference_repository().as_ref();
    let caller = grantee(state, ctx)?;
    let first = changes
        .first()
        .ok_or_else(|| reference_error(ReferenceError::InvalidInput("nothing to change")))?;
    let read_at = now().map_err(reference_error)?;
    let rule = rule_for(state, &first.definition, read_at).await?;
    require_role(&caller, rule.proposer_role)?;
    let at_once = submission == Submission::ByRule && rule.commits_at_once(caller.kind);
    let mut proposals = Vec::with_capacity(changes.len());
    for change in &changes {
        let target = Box::new(change.definition.key());
        proposals.push(if at_once {
            None
        } else {
            current(repo, MasterKey::Proposal(target))
                .await
                .map_err(reference_error)?
        });
    }
    if submission == Submission::ProposalOnly
        && changes.iter().zip(&proposals).any(|(change, proposal)| {
            let held_version = change.replaced.as_ref().map(|record| record.version);
            proposal
                .as_ref()
                .is_some_and(|record| is_approvable(record, &rule, held_version, read_at))
        })
    {
        return Err(conflict(
            "PROPOSAL_OPEN",
            "a proposal to change this is open; it is approved or withdrawn first",
        ));
    }
    for change in &changes {
        if let MasterDefinition::MarketOverride(held) = &change.definition {
            admit_override(state, ctx, held, change.replaced.as_ref(), read_at).await?;
        }
    }
    let replaced = changes.iter().filter_map(|change| change.replaced.as_ref());
    let floor = replaced.chain(proposals.iter().flatten());
    let at = commit_time(floor.map(|record| record.recorded_at)).map_err(reference_error)?;
    writes.retain(state, at);
    let subject = recorded_subject(ctx);
    let provenance = evidence(&idempotency_key)?;
    let approval = Approval {
        proposed_by: &subject,
        approved_by: &subject,
        proposal_version: None,
        at,
        provenance: &provenance,
    };
    let changes = changes
        .iter()
        .zip(proposals)
        .map(|(change, proposal)| {
            let definition = approved(&change.definition, &approval);
            let base_version = change.replaced.as_ref().map(|record| record.version);
            if at_once {
                return MasterChange {
                    expected_version: base_version,
                    definition,
                };
            }
            MasterChange {
                expected_version: proposal.map(|record| record.version),
                definition: MasterDefinition::Proposal(Box::new(ProposalDefinition {
                    base_version,
                    change: Box::new(definition),
                    proposed_by: subject.clone(),
                    closed: None,
                    effective: EffectiveInterval {
                        from: at,
                        until: None,
                    },
                    provenance: provenance.clone(),
                })),
            }
        })
        .collect();
    commit(state, idempotency_key, changes, at)
        .await
        .map_err(reference_error)
}

/// Whether `definition` is an override that has expired by `at`, which no read returns.
fn is_expired_override(definition: &MasterDefinition, at: UtcTimestamp) -> bool {
    matches!(definition,
        MasterDefinition::MarketOverride(change) if change.effective.has_ended_by(at))
}

/// Whether `record` is an open proposal that could still be approved at `at`, where what it
/// changes is at `held_version`: open no longer than `rule` allows, made against that version,
/// and not an override that has expired.
fn is_approvable(
    record: &MasterRecord,
    rule: &ApprovalRule,
    held_version: Option<Version>,
    at: UtcTimestamp,
) -> bool {
    let MasterDefinition::Proposal(proposal) = &record.definition else {
        return false;
    };
    proposal.is_open()
        && !rule.has_lapsed(proposal.effective.from, at)
        && proposal.base_version == held_version
        && !is_expired_override(&proposal.change, at)
}

/// Submit one change a person or an agent asked for, as `submission` says: `If-Match` names
/// the version it replaces, absent for the first or for an override that has expired, and
/// `Idempotency-Key` is required. Answers `200` or `201` with the record committed, or `202`
/// with the open proposal. A route that only proposes never replays a commit made under its
/// key.
pub(crate) async fn put(
    state: &AppState,
    ctx: &Option<Extension<AccessContext>>,
    headers: &HeaderMap,
    definition: MasterDefinition,
    submission: Submission,
) -> Result<Response, Response> {
    let idempotency_key = key(headers).map_err(reference_error)?;
    let expected_version = optional_expected(headers).map_err(reference_error)?;
    let repo: &dyn ReferenceRepository = state.engine.reference_repository().as_ref();
    let mut writes = state.approval_writes.lock().await;
    let prior = repo
        .get_commit(&idempotency_key)
        .await
        .map_err(reference_error)?;
    if let Some(prior) = prior {
        let subject = recorded_subject(ctx);
        return match prior.master_records.first() {
            Some(record)
                if (submission == Submission::ByRule
                    || matches!(record.definition, MasterDefinition::Proposal(_)))
                    && is_retry(record, &definition, &subject, &idempotency_key)? =>
            {
                Ok(written(record))
            }
            _ => Err(reference_error(different_payload())),
        };
    }
    let at = now().map_err(reference_error)?;
    let replaced = current(repo, definition.key())
        .await
        .map_err(reference_error)?;
    // An override that has expired is named by no version, as if none had been written.
    let named = replaced
        .as_ref()
        .filter(|record| !is_expired_override(&record.definition, at));
    if named.map(|record| record.version) != expected_version {
        return Err(conflict(
            "VERSION_CONFLICT",
            "If-Match must name the current version, or be absent for the first or an \
             expired override",
        ));
    }
    let change = Replacement {
        definition,
        replaced,
    };
    submit(
        state,
        ctx,
        &mut writes,
        idempotency_key,
        vec![change],
        submission,
    )
    .await?
    .first()
    .map(written)
    .ok_or_else(|| reference_error(ReferenceError::Unavailable))
}

/// Whether `record` is what `subject` asking for `change` under `idempotency_key` committed
/// or proposed.
fn is_retry(
    record: &MasterRecord,
    change: &MasterDefinition,
    subject: &str,
    idempotency_key: &RequestId,
) -> Result<bool, Response> {
    let approval = Approval {
        proposed_by: subject,
        approved_by: subject,
        proposal_version: None,
        at: record.recorded_at,
        provenance: &evidence(idempotency_key)?,
    };
    let is_own = match &record.definition {
        MasterDefinition::Proposal(proposal) => proposal.proposed_by == subject,
        _ => true,
    };
    Ok(is_own && *record.definition.as_committed() == approved(change, &approval))
}

pub(crate) fn written(record: &MasterRecord) -> Response {
    let status = if is_open_proposal(record) {
        StatusCode::ACCEPTED
    } else {
        crate::limits::written(record)
    };
    with_reference_version((status, Json(record)).into_response(), record.version)
}

/// Whether `record` is an open proposal.
pub(crate) fn is_open_proposal(record: &MasterRecord) -> bool {
    matches!(&record.definition, MasterDefinition::Proposal(proposal) if proposal.is_open())
}

/// `POST /api/v1/market/overrides/approve` and `/api/v1/approval-policies/approve`: commit
/// the open proposal to change the resource the body names. See [`decide`].
pub(crate) async fn approve<K: DeserializeOwned + Into<MasterKey>>(
    State(state): State<Arc<AppState>>,
    ctx: Option<Extension<AccessContext>>,
    headers: HeaderMap,
    payload: Result<Json<K>, JsonRejection>,
) -> Response {
    decide(&state, &ctx, &headers, payload, Decision::Approve)
        .await
        .unwrap_or_else(|response| response)
}

/// `POST /api/v1/market/overrides/withdraw` and `/api/v1/approval-policies/withdraw`: close
/// the open proposal to change the resource the body names. See [`decide`].
pub(crate) async fn withdraw<K: DeserializeOwned + Into<MasterKey>>(
    State(state): State<Arc<AppState>>,
    ctx: Option<Extension<AccessContext>>,
    headers: HeaderMap,
    payload: Result<Json<K>, JsonRejection>,
) -> Response {
    decide(&state, &ctx, &headers, payload, Decision::Withdraw)
        .await
        .unwrap_or_else(|response| response)
}

/// What a caller does with an open proposal.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Decision {
    /// Commit it.
    Approve,
    /// Close it without committing.
    Withdraw,
}

/// Approve or withdraw the open proposal to change the resource `payload` names. `If-Match`
/// names the proposal's version, and `Idempotency-Key` is required. The rule in force now
/// says which role and kind of identity approves, and whether it must be another subject
/// than the proposer. The proposer, or any holder of either role, may withdraw it.
async fn decide<K: Into<MasterKey>>(
    state: &AppState,
    ctx: &Option<Extension<AccessContext>>,
    headers: &HeaderMap,
    payload: Result<Json<K>, JsonRejection>,
    decision: Decision,
) -> Result<Response, Response> {
    let Ok(Json(target)) = payload else {
        return Err(reference_error(ReferenceError::InvalidInput(
            "name the resource whose proposal this is",
        )));
    };
    let target: MasterKey = target.into();
    let idempotency_key = key(headers).map_err(reference_error)?;
    let expected = expected_version(headers).map_err(reference_error)?;
    let caller = grantee(state, ctx)?;
    let subject = recorded_subject(ctx);
    let repo: &dyn ReferenceRepository = state.engine.reference_repository().as_ref();
    let _writes = state.approval_writes.lock().await;
    let proposal_key = MasterKey::Proposal(Box::new(target.clone()));
    let prior = repo
        .get_commit(&idempotency_key)
        .await
        .map_err(reference_error)?;
    if let Some(prior) = prior {
        return decided_before(&prior, &proposal_key, expected, &subject, decision);
    }
    let record = current(repo, proposal_key)
        .await
        .map_err(reference_error)?
        .ok_or_else(|| reference_error(ReferenceError::NotFound))?;
    if record.version != expected {
        return Err(conflict(
            "VERSION_CONFLICT",
            "If-Match must name the current proposal version",
        ));
    }
    let MasterDefinition::Proposal(mut proposal) = record.definition else {
        return Err(reference_error(ReferenceError::Unavailable));
    };
    if !proposal.is_open() {
        return Err(conflict("PROPOSAL_CLOSED", "the proposal is closed"));
    }
    authorize_calendar_sources(
        state,
        ctx,
        Action::ReferenceWrite,
        [proposal.change.as_ref()],
    )?;
    let now = now().map_err(reference_error)?;
    let rule = rule_for(state, &proposal.change, now).await?;
    let held = current(repo, target).await.map_err(reference_error)?;
    // The proposal's end follows its start.
    let opened = after(proposal.effective.from).map_err(reference_error)?;
    let floor = held.iter().map(|record| record.recorded_at);
    let floor = floor.chain([opened, record.recorded_at]);
    let mut at = commit_time(floor.clone()).map_err(reference_error)?;
    let provenance = evidence(&idempotency_key)?;
    let mut changes = Vec::with_capacity(2);
    match decision {
        Decision::Withdraw => {
            if proposal.proposed_by != subject && require_role(&caller, rule.proposer_role).is_err()
            {
                require_role(&caller, rule.approver_role)?;
            }
            proposal.closed = Some(ProposalClosure::Withdrawn { by: subject });
        }
        Decision::Approve => {
            require_role(&caller, rule.approver_role)?;
            let opened_at = proposal.effective.from;
            let check_in_time = |at| {
                if let Some(refusal) =
                    rule.refusal(&proposal.proposed_by, opened_at, &subject, caller.kind, at)
                {
                    return Err(refused(refusal));
                }
                if is_expired_override(&proposal.change, at) {
                    return Err(conflict(
                        "OVERRIDE_EXPIRED",
                        "the proposed override has already expired; propose again",
                    ));
                }
                Ok(())
            };
            check_in_time(at)?;
            if held.as_ref().map(|record| record.version) != proposal.base_version {
                return Err(conflict(
                    "PROPOSAL_OUTDATED",
                    "what the proposal replaces has changed since; propose again",
                ));
            }
            if let MasterDefinition::MarketOverride(change) = proposal.change.as_ref() {
                admit_override(state, ctx, change, held.as_ref(), now).await?;
                // The trial took time: a commit is dated, and must be in time, when it is made.
                at = commit_time(floor).map_err(reference_error)?;
                check_in_time(at)?;
            }
            let version = Version::new(proposal.base_version.map_or(1, |v| v.get() + 1))
                .map_err(|_| reference_error(ReferenceError::Unavailable))?;
            let approval = Approval {
                proposed_by: &proposal.proposed_by,
                approved_by: &subject,
                proposal_version: Some(expected),
                at,
                provenance: &provenance,
            };
            changes.push(MasterChange {
                expected_version: proposal.base_version,
                definition: approved(&proposal.change, &approval),
            });
            proposal.closed = Some(ProposalClosure::Approved {
                by: subject,
                version,
            });
        }
    }
    proposal.effective.until = Some(at);
    proposal.provenance = provenance;
    changes.push(MasterChange {
        expected_version: Some(expected),
        definition: MasterDefinition::Proposal(proposal),
    });
    let records = commit(state, idempotency_key, changes, at)
        .await
        .map_err(reference_error)?;
    records
        .first()
        .map(written)
        .ok_or_else(|| reference_error(ReferenceError::Unavailable))
}

/// The reply to a retry: what the same subject's same decision on the same proposal wrote.
fn decided_before(
    prior: &ReferenceCommit,
    proposal_key: &MasterKey,
    expected: Version,
    subject: &str,
    decision: Decision,
) -> Result<Response, Response> {
    let closed = prior.master_records.iter().find_map(|record| {
        let MasterDefinition::Proposal(proposal) = &record.definition else {
            return None;
        };
        let follows = record.version.get() == expected.get() + 1;
        (follows && record.definition.key() == *proposal_key)
            .then_some(proposal.closed.as_ref())
            .flatten()
    });
    let same = match closed {
        Some(ProposalClosure::Approved { by, .. }) => {
            decision == Decision::Approve && by == subject
        }
        Some(ProposalClosure::Withdrawn { by }) => decision == Decision::Withdraw && by == subject,
        None => false,
    };
    match prior.master_records.first() {
        Some(record) if same => Ok(written(record)),
        _ => Err(reference_error(different_payload())),
    }
}

pub(crate) fn refused(refusal: ApprovalRefusal) -> Response {
    match refusal {
        ApprovalRefusal::SelfApproval => typed_error(
            StatusCode::FORBIDDEN,
            "SELF_APPROVAL",
            "a change is approved by a different subject from its proposer",
        ),
        ApprovalRefusal::NotHuman => typed_error(
            StatusCode::FORBIDDEN,
            "APPROVER_NOT_HUMAN",
            "the approval policy needs a person to approve this change",
        ),
        ApprovalRefusal::Expired => conflict(
            "PROPOSAL_EXPIRED",
            "the proposal was open longer than its policy allows; propose again",
        ),
    }
}

// =============================================================================
// APPROVAL POLICIES
// =============================================================================

/// `PUT /api/v1/approval-policies` body.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PolicyRequest {
    governs: ApprovalPolicyKey,
    rule: ApprovalRule,
}

/// `PUT /api/v1/approval-policies`: propose a policy, which a second operator approves. See
/// [`put`].
pub(crate) async fn put_policy(
    State(state): State<Arc<AppState>>,
    ctx: Option<Extension<AccessContext>>,
    headers: HeaderMap,
    payload: Result<Json<PolicyRequest>, JsonRejection>,
) -> Response {
    let Ok(Json(request)) = payload else {
        return reference_error(ReferenceError::InvalidInput("invalid approval policy JSON"));
    };
    let definition = now()
        .map_err(reference_error)
        .and_then(|from| Ok((from, evidence(&key(&headers).map_err(reference_error)?)?)))
        .map(|(from, provenance)| ApprovalPolicyDefinition {
            governs: request.governs,
            rule: request.rule,
            effective: EffectiveInterval { from, until: None },
            provenance,
        });
    let definition = match definition {
        Ok(definition) => MasterDefinition::ApprovalPolicy(Box::new(definition)),
        Err(response) => return response,
    };
    put(&state, &ctx, &headers, definition, Submission::ByRule)
        .await
        .unwrap_or_else(|response| response)
}

#[derive(Serialize)]
struct PolicyList {
    policies: Vec<MasterRecord>,
    proposals: Vec<MasterRecord>,
}

/// `GET /api/v1/approval-policies`: each policy and each open proposal of one. A scope with
/// no policy takes its default rule.
pub(crate) async fn get_policies(State(state): State<Arc<AppState>>) -> Response {
    let repo: &dyn ReferenceRepository = state.engine.reference_repository().as_ref();
    // The kinds and scopes are closed, so one page holds every policy.
    let policies = repo
        .list_masters(MasterKind::ApprovalPolicy, None, MAX_REFERENCE_PAGE)
        .await;
    let proposals = open_proposals(repo, "approval_policy/").await;
    match (policies, proposals) {
        (Ok(policies), Ok(proposals)) => Json(PolicyList {
            policies,
            proposals,
        })
        .into_response(),
        (Err(error), _) | (_, Err(error)) => reference_error(error),
    }
}

/// The open proposals to change a resource whose storage key starts with `prefix`.
pub(crate) async fn open_proposals(
    repo: &dyn ReferenceRepository,
    prefix: &str,
) -> Result<Vec<MasterRecord>, ReferenceError> {
    let mut proposals = records_under(repo, MasterKind::Proposal, prefix).await?;
    proposals.retain(is_open_proposal);
    Ok(proposals)
}
