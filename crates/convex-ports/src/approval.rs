//! Approval policies and the proposals they govern.
//!
//! A policy says who proposes a kind of change, who approves it, and whether they must be
//! two subjects. A change that needs a second subject waits as a proposal, one open per
//! resource; approving it commits the change and closes the proposal together.
#![forbid(unsafe_code)]

use convex_core::contracts::{UtcTimestamp, Version};
use serde::{Deserialize, Serialize};

use crate::access::{IdentityKind, Role};
use crate::limits::{lasts_at_most, subject};
use crate::market_data_set::SetPurpose;
use crate::reference_master::{
    EffectiveInterval, MasterDefinition, MasterKey, MasterKind, ReferenceProvenance,
};
use crate::reference_repository::ReferenceError;

/// The longest a policy may leave a proposal open, in seconds: thirty days.
pub const MAX_PROPOSAL_OPEN_SECONDS: u32 = 30 * 24 * 60 * 60;

/// Which changes of a kind a policy governs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalScope {
    /// The desk's marks of its bonds' levels.
    DeskMarks,
    /// Changes to market data sets of one purpose, other than the desk's marks.
    Purpose(SetPurpose),
    /// Every change of a reference data kind, such as a calendar.
    ReferenceData,
}

/// The kind of identity that may approve.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApproverIdentity {
    /// A person: a service proposes but never approves.
    Human,
    /// A person or a service.
    Any,
}

/// What an approval policy governs; each has one policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApprovalPolicyKey {
    /// The kind of resource changed.
    pub governed_kind: MasterKind,
    /// Which changes of it.
    pub scope: ApprovalScope,
}

impl ApprovalPolicyKey {
    /// Its part of a storage key.
    pub(crate) fn storage_text(self) -> String {
        let scope = match self.scope {
            ApprovalScope::DeskMarks => "desk_marks",
            ApprovalScope::Purpose(SetPurpose::Live) => "live",
            ApprovalScope::Purpose(SetPurpose::DeskClose) => "desk_close",
            ApprovalScope::Purpose(SetPurpose::Control) => "control",
            ApprovalScope::Purpose(SetPurpose::Scenario) => "scenario",
            ApprovalScope::ReferenceData => "reference_data",
        };
        format!("{}|{scope}", self.governed_kind.prefix())
    }
}

/// Who proposes a change and who approves it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApprovalRule {
    /// The role that proposes.
    pub proposer_role: Role,
    /// The role that approves.
    pub approver_role: Role,
    /// Whether the approver must be a different subject from the proposer. Where not, a
    /// change commits in one step.
    pub needs_second_subject: bool,
    /// The kind of identity that may approve.
    pub approver_identity: ApproverIdentity,
    /// How long a proposal stays open, in seconds; absent leaves it open until closed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_open_seconds: Option<u32>,
}

/// Why an approval is refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalRefusal {
    /// The approver proposed the change.
    SelfApproval,
    /// A service may not approve it.
    NotHuman,
    /// The proposal was open longer than its policy allows.
    Expired,
}

impl ApprovalRule {
    /// The rule for a book's limits: two risk managers, with no time limit.
    pub const LIMITS: Self = Self::two_subjects(Role::RiskManager, ApproverIdentity::Any);
    /// The rule for changing an approval policy: two operators, the second a person.
    pub const POLICIES: Self = Self::two_subjects(Role::Operator, ApproverIdentity::Human);

    const fn two_subjects(role: Role, approver_identity: ApproverIdentity) -> Self {
        Self {
            proposer_role: role,
            approver_role: role,
            needs_second_subject: true,
            approver_identity,
            max_open_seconds: None,
        }
    }

    /// The rule for changes in `scope` where no policy is in force: a trader's marks apply at
    /// once, a control set takes two controllers, any other set two traders, and reference
    /// data two reference writers, the second a person.
    #[must_use]
    pub const fn default_for(scope: ApprovalScope) -> Self {
        match scope {
            ApprovalScope::DeskMarks => Self {
                needs_second_subject: false,
                ..Self::two_subjects(Role::Trader, ApproverIdentity::Any)
            },
            ApprovalScope::Purpose(SetPurpose::Control) => {
                Self::two_subjects(Role::Controller, ApproverIdentity::Human)
            }
            ApprovalScope::Purpose(_) => Self::two_subjects(Role::Trader, ApproverIdentity::Human),
            ApprovalScope::ReferenceData => {
                Self::two_subjects(Role::ReferenceWriter, ApproverIdentity::Human)
            }
        }
    }

    /// Whether a change proposed by an identity of kind `proposer` commits at once: it
    /// needs no second subject, and that identity could have approved it.
    #[must_use]
    pub fn commits_at_once(&self, proposer: IdentityKind) -> bool {
        !self.needs_second_subject && self.admits(proposer)
    }

    /// Whether `approver` would approve their own change, where the rule needs two subjects.
    #[must_use]
    pub fn is_self_approval(&self, proposed_by: &str, approver: &str) -> bool {
        self.needs_second_subject && proposed_by == approver
    }

    fn admits(&self, approver: IdentityKind) -> bool {
        self.approver_identity == ApproverIdentity::Any || approver == IdentityKind::Human
    }

    /// Why `approver` may not approve, at `at`, what `proposed_by` proposed at
    /// `proposed_at`; none when they may. Their roles are checked as access is.
    #[must_use]
    pub fn refusal(
        &self,
        proposed_by: &str,
        proposed_at: UtcTimestamp,
        approver: &str,
        identity: IdentityKind,
        at: UtcTimestamp,
    ) -> Option<ApprovalRefusal> {
        if self.is_self_approval(proposed_by, approver) {
            return Some(ApprovalRefusal::SelfApproval);
        }
        if !self.admits(identity) {
            return Some(ApprovalRefusal::NotHuman);
        }
        self.has_lapsed(proposed_at, at)
            .then_some(ApprovalRefusal::Expired)
    }

    /// Whether a proposal opened at `proposed_at` has been open longer than the rule allows
    /// by `at`. An approval at the proposal's own instant, or read from a clock that stepped
    /// back, is in time.
    #[must_use]
    pub fn has_lapsed(&self, proposed_at: UtcTimestamp, at: UtcTimestamp) -> bool {
        self.max_open_seconds.is_some_and(|seconds| {
            at > proposed_at && !lasts_at_most(proposed_at, at, i64::from(seconds))
        })
    }
}

/// One approval policy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApprovalPolicyDefinition {
    /// What it governs.
    pub governs: ApprovalPolicyKey,
    /// Who proposes and who approves.
    pub rule: ApprovalRule,
    /// Economic validity.
    pub effective: EffectiveInterval,
    /// Source evidence.
    pub provenance: ReferenceProvenance,
}

impl ApprovalPolicyDefinition {
    /// Validate the policy on its own: it governs overrides, the sets frozen each day or
    /// calendars; reference writers propose and approve calendars, and roles that may override
    /// market data the rest; a change one subject commits has one role, only traders propose
    /// the desk's marks, and only controllers propose and approve a control set's changes.
    pub fn validate(&self) -> Result<(), ReferenceError> {
        match (self.governs.governed_kind, self.governs.scope) {
            (MasterKind::MarketOverride, ApprovalScope::DeskMarks | ApprovalScope::Purpose(_))
            | (MasterKind::Calendar, ApprovalScope::ReferenceData) => {}
            (MasterKind::DatedMarketDataSet, ApprovalScope::Purpose(purpose))
                if purpose.is_frozen_daily() =>
            {
                if self.rule.max_open_seconds.is_some() {
                    return Err(invalid(
                        "a frozen set awaits its sign-off without a time limit",
                    ));
                }
            }
            _ => {
                return Err(invalid(
                    "an approval policy governs market overrides, desk close or control sets, or calendars",
                ))
            }
        }
        if self
            .rule
            .max_open_seconds
            .is_some_and(|seconds| seconds == 0 || seconds > MAX_PROPOSAL_OPEN_SECONDS)
        {
            return Err(invalid("a proposal stays open for at most thirty days"));
        }
        let (proposer, approver) = (self.rule.proposer_role, self.rule.approver_role);
        if self.governs.scope == ApprovalScope::ReferenceData {
            if (proposer, approver) != (Role::ReferenceWriter, Role::ReferenceWriter) {
                return Err(invalid(
                    "reference data is proposed and approved by reference writers",
                ));
            }
        } else if !proposer.overrides_market_data() || !approver.overrides_market_data() {
            return Err(invalid(
                "overrides are proposed and approved by traders or controllers",
            ));
        }
        if !self.rule.needs_second_subject && proposer != approver {
            return Err(invalid(
                "a change one subject commits is proposed and approved by one role",
            ));
        }
        match self.governs.scope {
            ApprovalScope::DeskMarks if proposer != Role::Trader => {
                Err(invalid("the desk's marks are proposed by traders"))
            }
            ApprovalScope::Purpose(SetPurpose::Control)
                if (proposer, approver) != (Role::Controller, Role::Controller) =>
            {
                Err(invalid(
                    "a control set's changes are proposed and approved by controllers",
                ))
            }
            _ => Ok(()),
        }
    }
}

/// How a proposal was closed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case", deny_unknown_fields)]
pub enum ProposalClosure {
    /// Approved, committing this version of the resource.
    Approved {
        /// The approver.
        by: String,
        /// The version committed.
        version: Version,
    },
    /// Closed without committing.
    Withdrawn {
        /// Who closed it.
        by: String,
    },
}

/// A proposed change awaiting approval, one open per resource. A new proposal replaces an
/// open one; the history keeps every version.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProposalDefinition {
    /// The version the change replaces; absent proposes the resource's first.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_version: Option<Version>,
    /// The change, as it would commit.
    pub change: Box<MasterDefinition>,
    /// Who proposed it.
    pub proposed_by: String,
    /// How it was closed; absent while open.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub closed: Option<ProposalClosure>,
    /// From the proposal; it ends when the proposal closes.
    pub effective: EffectiveInterval,
    /// The request that wrote this version.
    pub provenance: ReferenceProvenance,
}

impl ProposalDefinition {
    /// The resource the change is to.
    #[must_use]
    pub fn target(&self) -> MasterKey {
        self.change.key()
    }

    /// Whether the proposal awaits approval.
    #[must_use]
    pub fn is_open(&self) -> bool {
        self.closed.is_none()
    }

    /// Validate the proposal on its own: the override, policy or calendar it would commit, its
    /// subjects, and that it ends exactly when it is closed.
    pub fn validate(&self) -> Result<(), ReferenceError> {
        // A proposal never holds another, so this does not recurse.
        match self.change.as_ref() {
            MasterDefinition::MarketOverride(_)
            | MasterDefinition::ApprovalPolicy(_)
            | MasterDefinition::Calendar(_) => {
                self.change.validate()?;
            }
            _ => {
                return Err(invalid(
                    "a proposal changes a market override, an approval policy or a calendar",
                ))
            }
        }
        subject(&self.proposed_by)?;
        match &self.closed {
            Some(ProposalClosure::Approved { by, .. } | ProposalClosure::Withdrawn { by }) => {
                subject(by)?;
            }
            None => {}
        }
        if self.closed.is_some() != self.effective.until.is_some() {
            return Err(invalid("a proposal ends exactly when it is closed"));
        }
        Ok(())
    }
}

fn invalid(reason: &'static str) -> ReferenceError {
    ReferenceError::InvalidInput(reason)
}
