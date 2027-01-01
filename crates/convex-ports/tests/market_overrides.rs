//! Overrides, market data sets, approval policies and proposals validate on their own, and
//! an approval rule says who may approve.
use convex_core::contracts::*;
use convex_ports::access::{IdentityKind, Role};
use convex_ports::approval::*;
use convex_ports::market_data_keys::MarketDataKey;
use convex_ports::market_data_set::*;
use convex_ports::market_override::*;
use convex_ports::quote_event::QuoteField;
use convex_ports::reference_master::{
    CalendarDefinition, MasterDefinition, MasterKind, SUPPORTED_BOND_CALENDAR_RULES,
};
use convex_ports::reference_repository::ReferenceError;
use convex_ports::TraitError;
use serde_json::{json, Value};

const FROM: &str = "2026-12-01T09:00:00Z";
const PROPOSER: &str = "sha256:proposer";
const APPROVER: &str = "sha256:approver";

fn at(text: &str) -> UtcTimestamp {
    UtcTimestamp::parse(text).unwrap()
}

/// An override of `target` at `value` in `unit`, for an hour, committed in one step.
fn market_override(target: Value, value: &str, unit: &str) -> MarketOverride {
    serde_json::from_value(json!({
        "set_id": "DESK", "target": target, "value": {"value": value, "unit": unit},
        "reason": "stale_source", "proposed_by": PROPOSER, "approved_by": PROPOSER,
        "effective": {"from": FROM, "until": "2026-12-01T10:00:00Z"},
        "provenance": {"source": "approvals-api", "evidence_reference": "unit-test"},
    }))
    .unwrap()
}

fn bond_level(value: &str, unit: &str) -> MarketOverride {
    let target = json!({"kind": "bond_level", "instrument_id": "BOND-001"});
    market_override(target, value, unit)
}

fn refused(result: Result<(), ReferenceError>) -> &'static str {
    match result {
        Err(ReferenceError::InvalidInput(reason)) => reason,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

#[test]
fn a_bonds_level_replaces_the_field_its_unit_names() {
    for (value, unit, field) in [
        ("98.5", "price_per100", QuoteField::MidPrice),
        ("0.0525", "yield_decimal", QuoteField::MidYield),
        ("125", "spread_basis_points", QuoteField::MidSpread),
    ] {
        let level = bond_level(value, unit);
        level.validate().unwrap();
        assert_eq!(level.level_field(), Some(field), "{unit}");
    }
    let shift = json!({"kind": "curve_shift", "curve_id": "D.OIS"});
    let shift = |value, unit| market_override(shift.clone(), value, unit);
    shift("5", "spread_basis_points").validate().unwrap();
    assert_eq!(
        refused(shift("0.0005", "yield_decimal").validate()),
        "a curve shift is in basis points"
    );
}

#[test]
fn an_override_ends_within_thirty_days() {
    let lasting = |until: Option<&str>| {
        let mut level = bond_level("98.5", "price_per100");
        level.effective.until = until.map(at);
        level.validate()
    };
    assert_eq!(refused(lasting(None)), "an override has an expiry");
    lasting(Some("2026-12-31T09:00:00Z")).unwrap();
    assert_eq!(
        refused(lasting(Some("2026-12-31T09:00:00.000001Z"))),
        "an override expires after it is set, and at most thirty days after"
    );
}

#[test]
fn only_a_proposed_override_has_another_approver() {
    let mut level = bond_level("98.5", "price_per100");
    level.approved_by = APPROVER.into();
    assert_eq!(
        refused(level.validate()),
        "an override committed in one step is approved by its proposer"
    );
    level.proposal_version = Some(Version::new(1).unwrap());
    level.validate().unwrap();
    level.note = Some(String::new());
    assert_eq!(
        refused(level.validate()),
        "an override's note is 1 to 1,024 bytes of text"
    );
}

#[test]
fn a_sets_id_is_bounded_and_its_cutoff_is_a_time_of_day() {
    let named = |set_id: &str, cutoff: u32| -> MarketDataSetDefinition {
        serde_json::from_value(json!({
            "set_id": set_id, "purpose": "desk_close", "cutoff_utc_seconds": cutoff,
            "effective": {"from": FROM, "until": null},
            "provenance": {"source": "desk", "evidence_reference": "unit-test"},
        }))
        .unwrap()
    };
    named(&"S".repeat(96), 86_399).validate().unwrap();
    assert_eq!(
        refused(named(&"S".repeat(97), 86_399).validate()),
        "a market data set's ID has at most 96 characters"
    );
    assert_eq!(
        refused(named("DESK", 86_400).validate()),
        "a market data set's cutoff is a time of day"
    );
}

/// The defaults: the desk's marks apply at once, a control set takes two controllers, any
/// other set two traders, and reference data a second reference writer who is a person.
#[test]
fn each_scope_has_a_default_rule() {
    let marks = ApprovalRule::default_for(ApprovalScope::DeskMarks);
    assert!(marks.commits_at_once(IdentityKind::Human));
    assert!(marks.commits_at_once(IdentityKind::Service));
    for (purpose, role) in [
        (SetPurpose::Live, Role::Trader),
        (SetPurpose::DeskClose, Role::Trader),
        (SetPurpose::Control, Role::Controller),
    ] {
        let rule = ApprovalRule::default_for(ApprovalScope::Purpose(purpose));
        assert_eq!((rule.proposer_role, rule.approver_role), (role, role));
        assert!(!rule.commits_at_once(IdentityKind::Human), "{purpose:?}");
    }
    let reference_data = ApprovalRule::default_for(ApprovalScope::ReferenceData);
    let writer = Role::ReferenceWriter;
    assert_eq!(
        (reference_data.proposer_role, reference_data.approver_role),
        (writer, writer)
    );
    assert_eq!(reference_data.approver_identity, ApproverIdentity::Human);
    assert_eq!(reference_data.max_open_seconds, None);
    assert!(!reference_data.commits_at_once(IdentityKind::Human));
}

#[test]
fn an_approval_is_refused_by_subject_identity_and_time() {
    let rule = ApprovalRule {
        max_open_seconds: Some(3_600),
        ..ApprovalRule::POLICIES
    };
    let refusal =
        |approver, identity, when| rule.refusal(PROPOSER, at(FROM), approver, identity, at(when));
    let human = IdentityKind::Human;
    assert_eq!(
        refusal(PROPOSER, human, FROM),
        Some(ApprovalRefusal::SelfApproval)
    );
    assert_eq!(
        refusal(APPROVER, IdentityKind::Service, FROM),
        Some(ApprovalRefusal::NotHuman)
    );
    assert_eq!(
        refusal(APPROVER, human, "2026-12-01T10:00:00.000001Z"),
        Some(ApprovalRefusal::Expired)
    );
    // In time at its limit, at the proposal's own instant, and by a clock that stepped back.
    for when in ["2026-12-01T10:00:00Z", FROM, "2026-12-01T08:59:59Z"] {
        assert_eq!(refusal(APPROVER, human, when), None, "{when}");
    }
}

#[test]
fn a_policy_governs_overrides_and_leaves_control_sets_to_controllers() {
    let policy = |kind, scope, role| ApprovalPolicyDefinition {
        governs: ApprovalPolicyKey {
            governed_kind: kind,
            scope,
        },
        rule: ApprovalRule {
            proposer_role: role,
            approver_role: role,
            ..ApprovalRule::POLICIES
        },
        effective: bond_level("98.5", "price_per100").effective,
        provenance: bond_level("98.5", "price_per100").provenance,
    };
    let overrides = MasterKind::MarketOverride;
    let control = ApprovalScope::Purpose(SetPurpose::Control);
    policy(overrides, control, Role::Controller)
        .validate()
        .unwrap();
    assert_eq!(
        refused(policy(overrides, control, Role::Trader).validate()),
        "a control set's changes are proposed and approved by controllers"
    );
    let ungoverned =
        "an approval policy governs market overrides, desk close or control sets, or calendars";
    assert_eq!(
        refused(policy(MasterKind::Book, ApprovalScope::DeskMarks, Role::Trader).validate()),
        ungoverned
    );
    // Reference writers propose and approve calendars, under the reference data scope alone.
    let reference_data = ApprovalScope::ReferenceData;
    let calendars = MasterKind::Calendar;
    let mut one_step = policy(calendars, reference_data, Role::ReferenceWriter);
    one_step.validate().unwrap();
    one_step.rule.needs_second_subject = false;
    one_step.validate().unwrap();
    assert_eq!(
        refused(policy(calendars, reference_data, Role::Trader).validate()),
        "reference data is proposed and approved by reference writers"
    );
    let mut mixed = policy(calendars, reference_data, Role::ReferenceWriter);
    mixed.rule.approver_role = Role::Operator;
    assert_eq!(
        refused(mixed.validate()),
        "reference data is proposed and approved by reference writers"
    );
    for (kind, scope) in [
        (calendars, ApprovalScope::DeskMarks),
        (MasterKind::MarketOverride, reference_data),
        (MasterKind::Convention, reference_data),
    ] {
        assert_eq!(
            refused(policy(kind, scope, Role::ReferenceWriter).validate()),
            ungoverned,
            "{kind:?} {scope:?}"
        );
    }
    // A set frozen each day is signed off under a policy of its own purpose, whenever.
    let frozen = MasterKind::DatedMarketDataSet;
    let mut sign_off = policy(frozen, control, Role::Controller);
    sign_off.validate().unwrap();
    sign_off.rule.max_open_seconds = Some(3_600);
    assert_eq!(
        refused(sign_off.validate()),
        "a frozen set awaits its sign-off without a time limit"
    );
    for scope in [
        ApprovalScope::DeskMarks,
        ApprovalScope::Purpose(SetPurpose::Live),
    ] {
        let unfrozen = policy(frozen, scope, Role::Trader);
        assert!(unfrozen.validate().is_err(), "{scope:?}");
    }
    // A role no override route admits would leave the change to nobody.
    let marks = ApprovalScope::DeskMarks;
    assert_eq!(
        refused(policy(overrides, marks, Role::RiskManager).validate()),
        "overrides are proposed and approved by traders or controllers"
    );
    assert_eq!(
        refused(policy(overrides, marks, Role::Controller).validate()),
        "the desk's marks are proposed by traders"
    );
    // One subject would commit what another role was to approve.
    let live = ApprovalScope::Purpose(SetPurpose::Live);
    let mut unapproved = policy(overrides, live, Role::Trader);
    unapproved.rule.approver_role = Role::Controller;
    unapproved.validate().unwrap();
    unapproved.rule.needs_second_subject = false;
    assert_eq!(
        refused(unapproved.validate()),
        "a change one subject commits is proposed and approved by one role"
    );
    let mut endless = policy(overrides, ApprovalScope::DeskMarks, Role::Trader);
    endless.rule.max_open_seconds = Some(MAX_PROPOSAL_OPEN_SECONDS + 1);
    assert_eq!(
        refused(endless.validate()),
        "a proposal stays open for at most thirty days"
    );
}

#[test]
fn a_proposal_ends_exactly_when_it_is_closed() {
    let level = bond_level("98.5", "price_per100");
    let mut proposal = ProposalDefinition {
        base_version: None,
        change: Box::new(MasterDefinition::MarketOverride(Box::new(level.clone()))),
        proposed_by: PROPOSER.into(),
        closed: None,
        effective: level.effective,
        provenance: level.provenance.clone(),
    };
    let reason = "a proposal ends exactly when it is closed";
    assert_eq!(refused(proposal.validate()), reason);
    proposal.effective.until = None;
    proposal.validate().unwrap();
    proposal.closed = Some(ProposalClosure::Withdrawn {
        by: PROPOSER.into(),
    });
    assert_eq!(refused(proposal.validate()), reason);
    proposal.effective.until = Some(at("2026-12-01T10:00:00Z"));
    proposal.validate().unwrap();
    // Its change is checked whole, as it would be on its own.
    let mut unexplained = level;
    unexplained.provenance.evidence_reference = String::new();
    let mut invalid = proposal.clone();
    *invalid.change = MasterDefinition::MarketOverride(Box::new(unexplained));
    assert!(invalid.validate().is_err());
    // A calendar is proposed whole, and checked as it would be on its own.
    let mut calendar: CalendarDefinition = serde_json::from_value(json!({
        "calendar_id": "USNY", "code": "sifma", "rule_version": SUPPORTED_BOND_CALENDAR_RULES,
        "coverage_from": "2000-01-01", "coverage_until": "2100-12-31",
        "effective": {"from": FROM, "until": null},
        "provenance": {"source": "fixture", "evidence_reference": "calendar-proposal"},
    }))
    .unwrap();
    let mut proposed = proposal.clone();
    *proposed.change = MasterDefinition::Calendar(std::sync::Arc::new(calendar.clone()));
    proposed.validate().unwrap();
    calendar.coverage_until = calendar.coverage_from;
    *proposed.change = MasterDefinition::Calendar(std::sync::Arc::new(calendar));
    assert_eq!(refused(proposed.validate()), "invalid calendar coverage");
    // A proposal changes only what approval policies govern, never another proposal.
    *proposal.change = MasterDefinition::Proposal(Box::new(proposal.clone()));
    assert_eq!(
        refused(proposal.validate()),
        "a proposal changes a market override, an approval policy or a calendar"
    );
}

/// Price verification is independent of the desk.
#[test]
fn a_trader_is_never_a_controller() {
    assert!(Role::duties_are_segregated(&[Role::Reader, Role::Trader]));
    assert!(Role::duties_are_segregated(&[
        Role::Operator,
        Role::Controller
    ]));
    assert!(!Role::duties_are_segregated(&[
        Role::Controller,
        Role::Trader
    ]));
}

/// A frozen image orders its overrides, one of each target, and is bounded.
#[test]
fn a_frozen_image_is_ordered_and_bounded() {
    let override_of = |bond: &str| {
        let mut definition = bond_level("98.5", "price_per100");
        definition.target = OverrideTarget::BondLevel {
            instrument_id: InstrumentId::new(bond).unwrap(),
        };
        OverrideVersion {
            version: Version::new(1).unwrap(),
            definition,
        }
    };
    let image = |bonds: &[&str]| MarketDataSetImage {
        overrides: bonds.iter().map(|bond| override_of(bond)).collect(),
        ..Default::default()
    };
    image(&["A", "B"]).canonical_bytes().unwrap();
    for bonds in [["B", "A"], ["A", "A"]] {
        assert!(image(&bonds).canonical_bytes().is_err(), "{bonds:?}");
    }
    let missing = |count: usize| MarketDataSetImage {
        missing: (0..count)
            .map(|n| MarketDataKey::new(format!("fixing:K{n}")).unwrap())
            .collect(),
        ..Default::default()
    };
    missing(MAX_SET_VALUES).canonical_bytes().unwrap();
    assert!(matches!(
        missing(MAX_SET_VALUES + 1).canonical_bytes(),
        Err(TraitError::CapacityExceeded)
    ));
}
