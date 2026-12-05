//! Rates-family observations: `POST /api/v1/market/observations` admits schema 2 quote
//! events, and `GET /api/v1/market/observations` reads each source's last value.
//!
//! An event is admitted only when its key has an observable definition in force at its
//! source time, whose values arrive as observations, and its source has a binding at the
//! version the event names, in force at that time and supplying each side the event sets in
//! the definition's unit. A batch is admitted whole or not at all. Admitted events are
//! assembled with the bond quotes' own sequencing rules, so a duplicate or an older
//! sequence changes nothing, and each event's outcome is returned. Like Live quotes, the
//! observations are kept in memory only: a restart starts empty and waits for images.
//!
//! A value is stale once older than the age limit of the most specific market data rule in
//! force selecting it, or one day where none does. The outcome of a post, a read and a set's
//! freeze all age a value by the same rule.
#![forbid(unsafe_code)]
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard};

use axum::extract::rejection::{JsonRejection, QueryRejection};
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use convex_core::contracts::{SourceId, UtcTimestamp, Version};
use convex_engine::market_data_sets::{resolve_observation, resolve_through, rules_in_force};
use convex_engine::market_ingestion::{
    IngestionOutcome, IngestionPolicy, IngestionResult, MarketDataAssembler,
};
use convex_engine::ports::market_data_keys::{
    MarketDataKey, ObservableDefinition, ObservationKey, SourceBinding,
};
use convex_engine::ports::market_data_rules::{
    ChainValues, FallbackPolicy, ObservationNotice, ObservationSource, RulesInForce,
    MAX_FALLBACK_SOURCES, MAX_RULE_AGE_MS,
};
use convex_engine::ports::quote_event::{
    FieldUpdate, ObservationEvent, QuoteEventKind, QuoteSnapshot,
};
use convex_engine::ports::reference_master::{MasterDefinition, MasterKey, ReferenceLookup};
use convex_engine::ports::reference_repository::ReferenceRepository;
use convex_engine::ports::TraitError;
use serde::{Deserialize, Serialize};

use crate::error::ApiError;
use crate::handlers::AppState;
use crate::market::{
    ingress_error, rejected, rows_rejected, timestamp, wall_clock_ms, IngressError, ReceiptClock,
    RowError, MAX_BATCH,
};

/// Distinct (key, source) pairs held.
pub const MAX_OBSERVATION_KEYS: usize = 4_096;
/// Sources held for one observable: as many as one fallback chain reads.
pub const MAX_SOURCES_PER_OBSERVABLE: usize = MAX_FALLBACK_SOURCES;

/// The assembly policy: the Live runtime's day-long staleness bound where no rule sets a
/// shorter one, and no source time after receipt, which admission refuses first.
const POLICY: IngestionPolicy = IngestionPolicy {
    max_keys: MAX_OBSERVATION_KEYS,
    stale_after_ms: MAX_RULE_AGE_MS,
    future_tolerance_ms: 0,
};

/// Batches of changes a slow reader may fall behind by before it is told it lagged.
const NOTICE_CAPACITY: usize = 64;

/// Each source's last observation of each observable, kept in memory.
pub struct ObservationBoard {
    board: Mutex<Board>,
    /// A notice of each batch that changed a held value.
    notices: tokio::sync::broadcast::Sender<ObservationNotice>,
}

impl Default for ObservationBoard {
    fn default() -> Self {
        Self {
            board: Mutex::default(),
            notices: tokio::sync::broadcast::channel(NOTICE_CAPACITY).0,
        }
    }
}

impl ObservationBoard {
    fn lock(&self) -> Result<MutexGuard<'_, Board>, IngressError> {
        self.board
            .lock()
            .map_err(|_| IngressError::Unavailable("observations are unavailable"))
    }
}

#[derive(Default)]
struct Board {
    clock: ReceiptClock,
    /// Built at the first admitted batch, from [`POLICY`].
    assembler: Option<MarketDataAssembler<ObservationKey>>,
}

impl Board {
    fn assembler(&mut self) -> Result<&mut MarketDataAssembler<ObservationKey>, IngressError> {
        let assembler = match self.assembler.take() {
            Some(assembler) => assembler,
            None => MarketDataAssembler::new(POLICY)
                .map_err(|_| IngressError::Unavailable("observation bounds are invalid"))?,
        };
        Ok(self.assembler.insert(assembler))
    }
}

/// One admitted event's outcome, in batch order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct EventOutcome {
    /// What assembly did with it.
    pub outcome: IngestionOutcome,
    /// Its key's state afterwards.
    pub state: convex_engine::ports::quote_event::DataState,
}

/// An admitted batch: its count, the receipt time stamped on every event, and each
/// event's outcome.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ObservationReceipt {
    /// Events admitted.
    pub accepted: usize,
    /// Receipt time that replaced each event's supplied `receive_time_ms`.
    pub receive_time_ms: i64,
    /// Each event's outcome, in batch order.
    pub outcomes: Vec<EventOutcome>,
}

/// A refused event's code and reason.
type Refusal = (&'static str, &'static str);

/// Why an event is refused, from its key's definition and its source's binding.
fn refusal(
    event: &ObservationEvent,
    definition: &ObservableDefinition,
    binding: &SourceBinding,
) -> Option<Refusal> {
    if !definition.kind.is_observed() {
        return Some((
            "NOT_OBSERVED",
            "a bond level arrives as a bond quote, and a fixing as a published fixing",
        ));
    }
    let (QuoteEventKind::Image { fields } | QuoteEventKind::Delta { fields }) = &event.event else {
        return None;
    };
    for change in fields {
        if !definition.sides.has(change.field) || !binding.fields.has(change.field) {
            return Some((
                "UNSUPPLIED_SIDE",
                "the definition consumes, and the binding supplies, only its own sides",
            ));
        }
        if let FieldUpdate::Set(value) = &change.update {
            if value.unit != definition.unit {
                return Some(("WRONG_UNIT", "a value is in its definition's unit"));
            }
        }
    }
    None
}

/// Check each event against its definition at its source time and its binding at its
/// version, both as known at `known_at`; `Err` only when the repository cannot be read.
async fn admissions(
    repository: &dyn ReferenceRepository,
    events: &[ObservationEvent],
    known_at: UtcTimestamp,
) -> Result<Vec<Option<Refusal>>, IngressError> {
    let unavailable = |_| IngressError::Unavailable("reference data cannot be read");
    let mut definitions: HashMap<(&MarketDataKey, i64), Option<ObservableDefinition>> =
        HashMap::new();
    let mut bindings: HashMap<(&ObservationKey, Version), Option<SourceBinding>> = HashMap::new();
    let mut refusals = Vec::with_capacity(events.len());
    for event in events {
        let (Ok(()), Some(as_of), Some(version)) = (
            event.validate(),
            timestamp(event.source_time_ms),
            event.binding_version,
        ) else {
            refusals.push(Some((
                "INVALID_EVENT",
                "event fails the observation contract",
            )));
            continue;
        };
        let definition = match definitions.entry((&event.key.market_data_key, event.source_time_ms))
        {
            Entry::Occupied(slot) => slot.into_mut(),
            Entry::Vacant(slot) => {
                let key = MasterKey::Observable(event.key.market_data_key.clone());
                let lookup = ReferenceLookup { as_of, known_at };
                let record = repository
                    .get_master_at(&key, lookup)
                    .await
                    .map_err(unavailable)?;
                slot.insert(match record.map(|record| record.definition) {
                    Some(MasterDefinition::Observable(definition)) => Some(*definition),
                    _ => None,
                })
            }
        };
        let binding = match bindings.entry((&event.key, version)) {
            Entry::Occupied(slot) => slot.into_mut(),
            Entry::Vacant(slot) => {
                let key = MasterKey::SourceBinding(event.key.clone());
                let record = repository
                    .get_master_version(&key, version)
                    .await
                    .map_err(unavailable)?;
                slot.insert(match record {
                    Some(record) if record.recorded_at <= known_at => match record.definition {
                        MasterDefinition::SourceBinding(binding) => Some(*binding),
                        _ => None,
                    },
                    _ => None,
                })
            }
        };
        let definition = definition.as_ref();
        let binding = binding
            .as_ref()
            .filter(|binding| binding.effective.contains(as_of));
        refusals.push(match (definition, binding) {
            (None, _) => Some((
                "UNKNOWN_KEY",
                "no observable definition is in force at the source time",
            )),
            (Some(_), None) => Some((
                "UNBOUND_SOURCE",
                "the source has no binding at this version in force at the source time",
            )),
            (Some(definition), Some(binding)) => refusal(event, definition, binding),
        });
    }
    Ok(refusals)
}

impl ObservationBoard {
    /// Admit a whole batch, stamping server receipt time on every event, or refuse it.
    pub async fn submit(
        &self,
        repository: &dyn ReferenceRepository,
        events: Vec<ObservationEvent>,
    ) -> Result<ObservationReceipt, IngressError> {
        if events.is_empty() || events.len() > MAX_BATCH {
            return Err(IngressError::Batch);
        }
        // The clock commits are stamped with: one truncated to the millisecond would miss a
        // definition committed earlier in it.
        let known_at = server_clock()?;
        let refusals = admissions(repository, &events, known_at).await?;
        let rules = rules_in_force(repository, known_at)
            .await
            .map_err(|_| IngressError::Unavailable("market data rules cannot be read"))?;
        let mut board = self.lock()?;
        let now = board.clock.stamp(wall_clock_ms())?;
        let assembler = board.assembler()?;
        let mut new_keys = HashSet::new();
        let mut new_sources: HashMap<&MarketDataKey, usize> = HashMap::new();
        let mut rows = Vec::new();
        for (index, (event, refused)) in events.iter().zip(refusals).enumerate() {
            let refused = refused.or_else(|| {
                if event.source_time_ms > now {
                    return Some(("FUTURE_SOURCE_TIME", "source time is after server receipt"));
                }
                if assembler.state(&event.key, now).is_some() || !new_keys.insert(&event.key) {
                    return None;
                }
                if assembler.len() + new_keys.len() > MAX_OBSERVATION_KEYS {
                    return Some((
                        "TOO_MANY_OBSERVATIONS",
                        "the server holds at most 4,096 pairs",
                    ));
                }
                let sources = new_sources.entry(&event.key.market_data_key).or_default();
                *sources += 1;
                (assembler.source_count(&event.key.market_data_key) + *sources
                    > MAX_SOURCES_PER_OBSERVABLE)
                    .then_some(("TOO_MANY_SOURCES", "an observable has at most 8 sources"))
            });
            if let Some((code, reason)) = refused {
                rows.push(RowError {
                    index,
                    code,
                    reason,
                });
            }
        }
        rejected(rows)?;
        let accepted = events.len();
        let mut changed = BTreeSet::new();
        let outcomes = events
            .into_iter()
            .map(|mut event| {
                event.receive_time_ms = now;
                let is_heartbeat = matches!(event.event, QuoteEventKind::Heartbeat);
                let IngestionResult {
                    key,
                    outcome,
                    state,
                    ..
                } = assembler.ingest(event, now);
                let age = rules.max_age_ms(&key);
                let state = assembler.state_within(&key, now, age).unwrap_or(state);
                // A heartbeat in sequence changes nothing held; one out of it is a gap.
                let is_unchanged = matches!(
                    outcome,
                    IngestionOutcome::Duplicate | IngestionOutcome::OutOfOrder
                ) || (is_heartbeat && outcome == IngestionOutcome::Control);
                if !is_unchanged {
                    changed.insert(key.market_data_key);
                }
                EventOutcome { outcome, state }
            })
            .collect();
        board.clock.taken(now);
        drop(board);
        if !changed.is_empty() {
            // No reader subscribed is no failure: nothing builds from these values yet.
            let _ = self.notices.send(changed.into_iter().collect());
        }
        Ok(ObservationReceipt {
            accepted,
            receive_time_ms: now,
            outcomes,
        })
    }

    /// The last observation of `key` from each source, or only `source`'s, ordered by source.
    /// Each is aged by its rule in `rules` at an instant taken under the board's lock, so no
    /// value read was received after it.
    pub fn read(
        &self,
        key: &MarketDataKey,
        source: Option<&SourceId>,
        rules: &RulesInForce,
    ) -> Result<Vec<QuoteSnapshot<ObservationKey>>, IngressError> {
        let board = self.lock()?;
        let Some(assembler) = &board.assembler else {
            return Ok(Vec::new());
        };
        let now_ms = board
            .clock
            .read_at(server_clock()?)
            .datetime()
            .timestamp_millis();
        let snapshot =
            |held: &ObservationKey| assembler.snapshot_within(held, now_ms, rules.max_age_ms(held));
        if let Some(source) = source {
            let held = ObservationKey {
                market_data_key: key.clone(),
                source: source.clone(),
            };
            return Ok(snapshot(&held).into_iter().collect());
        }
        let mut keys: Vec<_> = assembler
            .keys()
            .filter(|held| held.market_data_key == *key)
            .collect();
        keys.sort();
        Ok(keys.into_iter().filter_map(snapshot).collect())
    }

    /// Each key's value through its chain in `chains`, each source's aged by its rule in
    /// `rules`, all at one instant taken under the board's lock, so no value read was
    /// received after it.
    pub fn read_chains(
        &self,
        chains: &BTreeMap<MarketDataKey, FallbackPolicy>,
        rules: &RulesInForce,
    ) -> Result<ChainValues, IngressError> {
        let board = self.lock()?;
        let read_at = board.clock.read_at(server_clock()?);
        let now_ms = read_at.datetime().timestamp_millis();
        let mut values = ChainValues {
            read_at,
            observations: BTreeMap::new(),
            missing: BTreeSet::new(),
            stale_at: BTreeMap::new(),
        };
        for (key, fallback) in chains {
            let mut stale_at = BTreeMap::new();
            let value = board.assembler.as_ref().and_then(|assembler| {
                resolve_through(fallback, |source| {
                    let held = ObservationKey {
                        market_data_key: key.clone(),
                        source: source.clone(),
                    };
                    let max_age_ms = rules.max_age_ms(&held);
                    let snapshot = assembler.snapshot_within(&held, now_ms, max_age_ms)?;
                    if let Some(at) = first_stale_instant(&snapshot, max_age_ms) {
                        stale_at.insert(source.clone(), at);
                    }
                    resolve_observation(&snapshot)
                })
            });
            match value {
                Some(value) => {
                    if let Some(at) = stale_at.remove(&value.source) {
                        values.stale_at.insert(key.clone(), at);
                    }
                    values.observations.insert(key.clone(), value);
                }
                None => {
                    values.missing.insert(key.clone());
                }
            }
        }
        Ok(values)
    }
}

/// The first instant `held` is stale under a limit of `max_age_ms`: one past the age limit
/// of its oldest field, by source or receipt time.
fn first_stale_instant(
    held: &QuoteSnapshot<ObservationKey>,
    max_age_ms: i64,
) -> Option<UtcTimestamp> {
    let oldest = held
        .fields
        .values()
        .map(|field| field.source_time_ms.min(field.receive_time_ms))
        .min()?;
    let stale_ms = oldest.saturating_add(max_age_ms).saturating_add(1);
    chrono::DateTime::from_timestamp_millis(stale_ms)
        .and_then(|time| UtcTimestamp::from_datetime(time).ok())
}

/// The server clock, to the nanosecond, as reference commits are stamped.
fn server_clock() -> Result<UtcTimestamp, IngressError> {
    crate::reference::now().map_err(|_| IngressError::Unavailable("server clock is out of range"))
}

impl ObservationSource for ObservationBoard {
    fn read_chains(
        &self,
        chains: &BTreeMap<MarketDataKey, FallbackPolicy>,
        rules: &RulesInForce,
    ) -> Result<ChainValues, TraitError> {
        ObservationBoard::read_chains(self, chains, rules).map_err(|error| match error {
            IngressError::Unavailable(reason) => TraitError::SourceNotAvailable(reason.into()),
            _ => TraitError::SourceNotAvailable("observations are unavailable".into()),
        })
    }

    fn subscribe(&self) -> tokio::sync::broadcast::Receiver<ObservationNotice> {
        self.notices.subscribe()
    }
}

/// `POST /api/v1/market/observations` body. Each event's `receive_time_ms` is replaced
/// by the server's receipt time; any value, such as 0, may be sent.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ObservationBatch {
    /// Schema 2 events, 1 through [`MAX_BATCH`].
    pub events: Vec<ObservationEvent>,
}

/// Admit a batch of observations. 202 means each event was assembled; its outcome says
/// whether it changed anything. 422 `OBSERVATIONS_REJECTED` refuses the whole batch,
/// with the first refused rows.
pub(crate) async fn post_observations(
    State(state): State<Arc<AppState>>,
    payload: Result<Json<ObservationBatch>, JsonRejection>,
) -> Response {
    let batch = match payload {
        Ok(Json(batch)) => batch,
        Err(rejection) => return ApiError::invalid(rejection.body_text()).into_response(),
    };
    let repository = state.engine.reference_repository();
    match state
        .observations
        .submit(repository.as_ref(), batch.events)
        .await
    {
        Ok(receipt) => (StatusCode::ACCEPTED, Json(receipt)).into_response(),
        Err(IngressError::Rejected { rows, truncated }) => rows_rejected(
            "batch rejected; nothing was admitted",
            "OBSERVATIONS_REJECTED",
            &rows,
            truncated,
        ),
        Err(error) => ingress_error(error),
    }
}

/// `GET /api/v1/market/observations` query.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ObservationQuery {
    /// The observable.
    pub market_data_key: MarketDataKey,
    /// One source only; every source when absent.
    pub source: Option<SourceId>,
}

#[derive(Serialize)]
struct ObservationsReply<'a> {
    market_data_key: &'a MarketDataKey,
    observations: Vec<QuoteSnapshot<ObservationKey>>,
}

/// `GET /api/v1/market/observations?market_data_key=…[&source=…]`: each source's last
/// observation of the key, ordered by source; none before its first.
pub(crate) async fn get_observations(
    State(state): State<Arc<AppState>>,
    query: Result<Query<ObservationQuery>, QueryRejection>,
) -> Response {
    let query = match query {
        Ok(Query(query)) => query,
        Err(rejection) => return ApiError::invalid(rejection.body_text()).into_response(),
    };
    let repository = state.engine.reference_repository();
    let at = match crate::reference::now() {
        Ok(at) => at,
        Err(error) => return crate::reference::reference_error(error),
    };
    let rules = match rules_in_force(repository.as_ref(), at).await {
        Ok(rules) => rules,
        Err(error) => return crate::reference::reference_error(error),
    };
    match state
        .observations
        .read(&query.market_data_key, query.source.as_ref(), &rules)
    {
        Ok(observations) => Json(ObservationsReply {
            market_data_key: &query.market_data_key,
            observations,
        })
        .into_response(),
        Err(error) => ingress_error(error),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use convex_engine::ports::market_data_rules::{FallbackExhaustion, MAX_RULE_AGE_MS};
    use convex_engine::ports::reference_repository::ReferenceCommand;
    use serde_json::json;

    const KEY: &str = "curve_value:D.OIS/zero_rate:t5";

    /// `feed`'s `kind` event of [`KEY`] at `sequence`, observed and received at
    /// `source_time_ms`, setting each of `sides` to 0.03.
    fn event(kind: &str, sequence: u64, source_time_ms: i64, sides: &[&str]) -> ObservationEvent {
        let fields: Vec<_> = sides
            .iter()
            .map(|side| {
                json!({"field": side, "update": {"action": "set",
                "value": {"value": "0.03", "unit": "decimal_rate"}}})
            })
            .collect();
        let event = if kind == "heartbeat" {
            json!({"kind": kind})
        } else {
            json!({"kind": kind, "fields": fields})
        };
        serde_json::from_value(json!({
            "schema_version": 2, "key": {"market_data_key": KEY, "source": "feed"},
            "binding_version": 1, "session": "feed/A", "sequence": sequence,
            "source_time_ms": source_time_ms, "receive_time_ms": source_time_ms,
            "quality": "live", "entitled": true, "entitlement_tags": [],
            "evidence_reference": null, "event": event,
        }))
        .unwrap()
    }

    /// The definitions [`KEY`] is observed under from `feed`, in force from 2026.
    fn definitions() -> ReferenceCommand {
        let effective = json!({"from": "2026-01-01T00:00:00Z", "until": null});
        let provenance = json!({"source": "fixture", "evidence_reference": "same-millisecond"});
        serde_json::from_value(json!({
            "idempotency_key": "same-millisecond", "changes": [],
            "master_changes": [
                {"expected_version": null, "definition": {"kind": "observable", "definition": {
                    "market_data_key": KEY,
                    "kind": {"kind": "curve_value", "curve_id": "D.OIS", "measure": "zero_rate"},
                    "schedule": {"kind": "model_time", "years": "5"},
                    "unit": "decimal_rate", "sides": "mid",
                    "effective": effective, "provenance": provenance}}},
                {"expected_version": null, "definition": {"kind": "source_binding", "definition": {
                    "market_data_key": KEY, "source": "feed",
                    "external": {"kind": "provider", "namespace": "feed", "value": "D.OIS-5"},
                    "fields": {"mid": "value"}, "scale": "1",
                    "effective": effective, "provenance": provenance}}}
            ]
        }))
        .unwrap()
    }

    /// An event may be posted in the millisecond its definition commits: the commit is
    /// known by then, though it was recorded part-way through that millisecond.
    #[tokio::test]
    async fn an_event_is_admitted_in_the_millisecond_its_definition_commits() {
        let command = definitions();
        // Most of these commit and post within one millisecond.
        for _ in 0..50 {
            let repository = convex_ext_file::MemoryReferenceRepository::default();
            repository
                .commit(&command, crate::reference::now().unwrap())
                .await
                .unwrap();
            ObservationBoard::default()
                .submit(
                    &repository,
                    vec![event("image", 1, wall_clock_ms() - 1_000, &["mid"])],
                )
                .await
                .unwrap();
        }
    }

    /// After the clock steps back behind the last receipt, a set still reads that receipt
    /// as fresh and is frozen no earlier than it.
    #[test]
    fn a_set_is_read_no_earlier_than_the_last_receipt() {
        let observations = ObservationBoard::default();
        let received_ms = wall_clock_ms() + 3_000;
        {
            let mut board = observations.lock().unwrap();
            board
                .assembler()
                .unwrap()
                .ingest(event("image", 1, received_ms, &["mid"]), received_ms);
            board.clock.taken(received_ms);
        }
        let fallback = FallbackPolicy {
            sources: vec![SourceId::new("feed").unwrap()],
            when_exhausted: FallbackExhaustion::LeaveMissing,
        };
        let key = MarketDataKey::new(KEY).unwrap();
        let read = observations
            .read_chains(
                &BTreeMap::from([(key.clone(), fallback)]),
                &RulesInForce::default(),
            )
            .unwrap();
        assert_eq!(read.read_at.datetime().timestamp_millis(), received_ms);
        assert!(read.observations.contains_key(&key));
        assert!(read.missing.is_empty());
    }

    /// A value goes stale the millisecond after its oldest field outlives the rule.
    #[test]
    fn a_value_read_goes_stale_after_its_oldest_field() {
        let observations = ObservationBoard::default();
        let now_ms = wall_clock_ms();
        let (bid_ms, ask_ms) = (now_ms - 20_000, now_ms - 10_000);
        {
            let mut board = observations.lock().unwrap();
            let assembler = board.assembler().unwrap();
            assembler.ingest(event("image", 1, bid_ms, &["bid", "ask"]), bid_ms);
            assembler.ingest(event("delta", 2, ask_ms, &["ask"]), ask_ms);
        }
        let fallback = FallbackPolicy {
            sources: vec![SourceId::new("feed").unwrap()],
            when_exhausted: FallbackExhaustion::LeaveMissing,
        };
        let key = MarketDataKey::new(KEY).unwrap();
        let read = observations
            .read_chains(
                &BTreeMap::from([(key.clone(), fallback)]),
                &RulesInForce::default(),
            )
            .unwrap();
        let stale_ms = read.stale_at[&key].datetime().timestamp_millis();
        assert_eq!(stale_ms, bid_ms + MAX_RULE_AGE_MS + 1);
    }

    /// A heartbeat in sequence asks nothing built from the value to build again.
    #[tokio::test]
    async fn a_heartbeat_in_sequence_gives_no_notice() {
        let repository = convex_ext_file::MemoryReferenceRepository::default();
        repository
            .commit(&definitions(), crate::reference::now().unwrap())
            .await
            .unwrap();
        let observations = ObservationBoard::default();
        let mut notices = observations.notices.subscribe();
        let observed_ms = wall_clock_ms() - 1_000;
        observations
            .submit(&repository, vec![event("image", 1, observed_ms, &["mid"])])
            .await
            .unwrap();
        assert!(notices.try_recv().is_ok());
        observations
            .submit(&repository, vec![event("heartbeat", 1, observed_ms, &[])])
            .await
            .unwrap();
        assert!(notices.try_recv().is_err());
    }
}
