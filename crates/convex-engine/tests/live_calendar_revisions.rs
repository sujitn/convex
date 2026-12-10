//! A Live runtime's bonds read the version of their calendar in force at each tick's
//! cutoffs. A calendar committed while it runs is read from the next tick, and a later
//! version already known is read from the instant it takes effect, with no quote to value
//! again on. Each pin reads what a pin at the record's own cutoffs reads.
#[path = "support/subscription_source.rs"]
mod subscription_source;
#[path = "support/runtime_setup.rs"]
mod support;

use convex_core::contracts::*;
use convex_engine::*;
use convex_ports::{
    quote_event::{FieldUpdate, QuoteChange, QuoteEventKind, QuoteField, QuoteValue},
    reference_master::{
        BondCalendar, CalendarRules, EffectiveInterval, MasterChange, MasterDefinition, MasterKey,
        MasterRecord, ReferenceLookup, SUPPORTED_BOND_CALENDAR_RULES,
    },
    reference_repository::ReferenceCommand,
    runtime::PublishedValuation,
};
use rust_decimal_macros::dec;
use std::{sync::Arc, time::Duration};
use subscription_source::{monotone_stamp, SubscriptionSource};
use support::*;
use tokio::sync::broadcast::Receiver;

/// The calendar the fixture bond names.
const CALENDAR: &str = "fixture-calendar";

fn calendar_key() -> MasterKey {
    MasterKey::Calendar(ReferenceDataId::new(CALENDAR).unwrap())
}

fn now() -> UtcTimestamp {
    UtcTimestamp::from_datetime(chrono::Utc::now()).unwrap()
}

/// The calendar `previous` holds, revised to `code` and taking effect `from`.
fn revision(previous: &MasterRecord, code: BondCalendar, from: UtcTimestamp) -> ReferenceCommand {
    let MasterDefinition::Calendar(calendar) = &previous.definition else {
        panic!("not a calendar")
    };
    let mut calendar = (**calendar).clone();
    calendar.rules = CalendarRules::Compiled {
        code,
        rule_version: ModelId::new(SUPPORTED_BOND_CALENDAR_RULES).unwrap(),
    };
    calendar.effective = EffectiveInterval { from, until: None };
    ReferenceCommand {
        idempotency_key: RequestId::new(format!("calendar-{}", previous.version.get() + 1))
            .unwrap(),
        changes: vec![],
        master_changes: vec![MasterChange {
            expected_version: Some(previous.version),
            definition: MasterDefinition::Calendar(std::sync::Arc::new(calendar)),
        }],
    }
}

/// The fixture bond's mid price, observed now.
fn price(value: rust_decimal::Decimal) -> convex_ports::quote_event::QuoteEvent {
    let stamp = monotone_stamp();
    let mut event = fixture::event(1, stamp, stamp, "100");
    event.sequence = u64::try_from(stamp).unwrap();
    event.event = QuoteEventKind::Image {
        fields: vec![QuoteChange {
            field: QuoteField::MidPrice,
            update: FieldUpdate::Set(QuoteValue {
                value,
                unit: QuoteField::MidPrice.unit(),
            }),
        }],
    };
    event
}

/// The version of the fixture calendar `record` was valued on, as its lineage records it.
fn valued_on(record: &PublishedValuation) -> u64 {
    convex_engine::book_close::recorded_calendar_versions(record.result.provenance())
        .find(|pin| pin.id.as_str() == CALENDAR)
        .unwrap()
        .version
        .get()
}

/// The version of the fixture calendar a pin at `record`'s cutoffs reads.
async fn read_at_cutoffs(s: &Setup, record: &PublishedValuation) -> u64 {
    let provenance = record.result.provenance();
    let lookup = ReferenceLookup {
        as_of: provenance.valuation_time,
        known_at: provenance.known_at,
    };
    s.storage
        .bonds
        .get_master_at(&calendar_key(), lookup)
        .await
        .unwrap()
        .unwrap()
        .version
        .get()
}

/// The next record published within `wait`.
async fn next_record(
    updates: &mut Receiver<Arc<PublishedValuation>>,
    wait: Duration,
) -> Arc<PublishedValuation> {
    tokio::time::timeout(wait, updates.recv())
        .await
        .expect("a record within the wait")
        .unwrap()
}

/// The records published until one is valued on `version`, the last of them that one; each
/// before it valued on an earlier version.
async fn until_valued_on(
    s: &Setup,
    updates: &mut Receiver<Arc<PublishedValuation>>,
    version: u64,
) -> Arc<PublishedValuation> {
    loop {
        let record = next_record(updates, Duration::from_secs(10)).await;
        assert_eq!(valued_on(&record), read_at_cutoffs(s, &record).await);
        if valued_on(&record) == version {
            return record;
        }
        assert!(valued_on(&record) < version);
    }
}

#[tokio::test]
async fn a_live_bond_reads_each_calendar_revision_from_its_effective_start() {
    let s = setup().await;
    let start = now();
    let mut plan = s.plan.clone();
    plan.mode = RuntimeMode::Live;
    plan.seed_events.clear();
    plan.assembly.as_of = start;
    plan.assembly.known_at = start;
    plan.assembly.curves[0].source_time = start;
    plan.assembly.curves[0].recorded_at = start;
    plan.assembly.curves[0].max_age_ms = 600_000;
    plan.assembly.quotes[0].max_age_ms = 600_000;
    let source = Arc::new(SubscriptionSource::new());
    let engine = make_engine(
        &s,
        display_only(),
        plan,
        s.store.clone(),
        RuntimeInput::Live(source.clone()),
    );
    engine.start().await.unwrap();
    let mut updates = engine.subscribe_results();
    source.send(price(dec!(99.25)));
    let first = next_record(&mut updates, Duration::from_secs(5)).await;
    assert_eq!(valued_on(&first), 1);

    // A revision in force at once is read from the tick its commit asks for.
    let held = s
        .storage
        .bonds
        .get_master(&calendar_key())
        .await
        .unwrap()
        .unwrap();
    engine
        .commit_reference(&revision(&held, BondCalendar::Target2, now()), now())
        .await
        .unwrap();
    until_valued_on(&s, &mut updates, 2).await;

    // A revision taking effect later is read from its start, with no quote since.
    let held = s
        .storage
        .bonds
        .get_master(&calendar_key())
        .await
        .unwrap()
        .unwrap();
    let from =
        UtcTimestamp::from_datetime(chrono::Utc::now() + chrono::TimeDelta::seconds(2)).unwrap();
    engine
        .commit_reference(&revision(&held, BondCalendar::Sifma, from), now())
        .await
        .unwrap();
    let revised = until_valued_on(&s, &mut updates, 3).await;
    assert!(revised.result.provenance().valuation_time >= from);
    engine.shutdown().await.unwrap();
}
