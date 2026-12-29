# Market data management: audit and proposal

**Status:** Phases 1 to 4 built. Decisions approved 2 December 2026, five of them amended (§7).
**Audited at:** `main` 5080665a, 2 December 2026.

This note covers how curves, quotes, desk marks, overrides, approvals and calendars
work today. It then proposes how to turn curve definitions, market data keys, source
bindings, overrides and market data sets into versioned, approved data that a desk
can change without a release. Section 7 lists the decisions needed before Phase 1
starts.

Citations are `path:line` at the audited commit.

## 1. Summary

These findings change the plan in the brief:

1. **Calibrated curves cannot be `CurveStore` records.**
   - `rebuild_curve_recipes` builds native sources only
     (`crates/convex-engine/src/curve_replay.rs:55-86`).
   - `CurveSource::Helpers` is refused with "use the pure analytics composition layer"
     (`crates/convex-curves/src/contracts/build.rs:1093-1096`).
   - OIS, swap, rate-future, basis, CDS, repo and bond-node curves exist only as a
     calibration capture (`SnapshotAssembly.calibrations`), which `CalibrationReplay`
     replays (`crates/convex/src/library/replay.rs:10-50`).
   - A Live document reads curves from the store only when it carries no capture
     (`crates/convex-engine/src/curve_resolution.rs:140-145`).

   So "`CurveStore`, replay and pricing are unchanged" in Phase 2 holds only for
   direct-node and dated deposit/FRA definitions. §5.2 proposes where calibrated
   instances go.
2. **Every stored curve fixture is a direct `Nodes` recipe** of zero rates, discount
   factors or survival probabilities. That covers the showcase seed (`D.OIS`, `P.3M`,
   `P.SOFR`, `H.ACME`, `B.ACME`, `P.OPTIONAL`, and since Phase 7 `P.ESTR` and `D.EURUSD`,
   in `deploy/showcase/seed.json`), which
   the desk demo reuses. None of the brief's observable kinds can carry those values,
   so the Phase 2 golden test cannot pass without one more kind (§5.1).
3. **The convention master holds bond conventions only.** `ConventionDefinition.settings`
   is a `BondConvention` (`crates/convex-ports/src/reference_master.rs:401-410`). No
   swap, OIS, FRA, future or CDS convention record exists for an observable to name.
4. **Durable desk marks, as specified, exhaust the reference repository within a day.**
   The demo feed re-marks 16 desk bonds every second
   (`crates/convex-server/src/bin/convex-feed-sim.rs:386-413`).
   - At one override version per mark, that is 16 versions a second.
   - The repository's lifetime version cap (`MAX_REFERENCE_VERSIONS` = 1,000,000,
     `crates/convex-ports/src/reference_repository.rs:30`) is reached in about
     17.4 hours, inside one 23-hour demo run.
   - After that, every reference write in the database is refused.
5. **A frozen set of 65,536 keys fits neither one master record nor one record per
   key** (§6, question 3).
6. **Writing Live rebuilds into `CurveStore` would fill it in hours.** The store holds at
   most 1,000,000 rows in total (`crates/convex-ext-redb/src/database.rs:15`). For
   example, 6 curves rebuilt every 200 ms (30 rows a second) fill it in about 9 hours.
7. **A close's levels cannot be re-read today.**
   - `BookCloseDefinition` pins `snapshot_ids` and says they pin the levels
     (`crates/convex-ports/src/book_close.rs:12-14`).
   - Live snapshots are never stored (`crates/convex-ports/src/snapshot.rs:65-66`),
     so those ids name nothing that can be read back.
8. **A configured curve with a stored dependency cannot be assembled.** Read, not
   reproduced: §4.9.
9. **MCP has no server client.** `convex-mcp` depends only on the pure `convex` facade
   and keeps process-local maps (`crates/convex-mcp/Cargo.toml:25`,
   `crates/convex-mcp/src/server.rs:73-75`).
10. **Access roles live in the server.** `Role` is defined in
    `crates/convex-server/src/access/policy.rs:19-42`, so a stored approval policy in
    `convex-ports` cannot name one until the enum moves.

## 2. Conflicts with earlier decisions

The server's earlier approved decisions include these:

- Store updates (reference terms, books, configuration, curve recipes, fixings,
  official results) are durable. Live market data is not stored.
- Intraday Live valuations need not be reproducible after the fact. Only official or
  end-of-day snapshots, with their curve recipes and fixings, are retained.
- **A trader's level is a quote.** It enters the quote ingress, Live keeps the last
  value, and a restart loses it.
  - A durable level was considered and rejected, because every nudge would become a
    versioned reference commit with an fsync, and a level would become configuration.
  - The desk app was to offer "restore levels from the last close". That feature was
    never built: no such code exists in `desk/`, `admin/` or the server.
- A desk close is a versioned master resource labelled `desk_close`: a desk's display
  basis, not an official result.

Against those decisions:

- **Phase 3 ("desk marks survive a restart") reverses the level decision.** It needs your
  explicit decision. The rejected option's cost is real (finding 4, §5.6), so §7
  asks how marks become durable without a version per nudge.
- **"Replaying a snapshot reproduces it to the digest" holds for stored snapshots
  only.** That means Replay and Captured runs, frozen sets, and closes once they pin a
  set. A Live result can pin its definition, set and override versions for
  traceability. It cannot be replayed unless the intraday decision is reversed. I
  recommend keeping that decision.
- A Control set is an official input, separate from the desk close. That fits the
  desk-basis label above.

## 3. Premises in the brief that do not hold

| Brief | Code | Evidence |
|---|---|---|
| Bond pins are only checked at `for_valuation` | Issuer, calendar and convention pins are checked at commit, by exact version, calendar code, coverage and settings. Only the FRN rate-index pin and the calendar `rule_version` wait for valuation. `resolve_pinned` (engine snapshot, book close) skips the floating-resource checks entirely. | `crates/convex-ports/src/reference_master.rs:1795-1818`, `:1972-2010`, `:1923`, `:1570-1635`, `:1682-1688`; `crates/convex-engine/src/snapshot.rs:358-362`; `crates/convex-engine/src/book_close.rs:407-411` |
| Storage passes `storage_conformance.rs` | That suite covers configurations, audit and curves only. Master kinds are covered by `master_conformance.rs`, run against both reference adapters. | `crates/convex-ext-redb/tests/storage_conformance.rs:1-82`; `crates/convex-ports/tests/support/master_conformance.rs` |
| Import preflight | There is no importer binary. Import is a library (`convex-ext-file`), a route and an example. Preflight checks `expected_version` only, with no pin checks. | `crates/convex-ext-file/src/reference_import.rs:154-297`; `crates/convex-ext-redb/src/bin/convex-redb.rs:1-30` |
| Limits proposal has a lifecycle to generalise, including maximum open time | Proposals have no expiry and no maximum open time. They end on approve, withdraw or replacement. Replacement records no closure. | `crates/convex-ports/src/limits.rs:423-442`; `crates/convex-server/src/limits.rs:638-652` |
| `SpreadType` in `convex-analytics` | It is in `convex-core`, with `AssetSwapPar` and `AssetSwapProceeds` and no serde rename. | `crates/convex-core/src/types/spread.rs:15-33` |
| ASW levels "can be used as marks and overrides now" | No pricing method prices from an ASW level: `PricingMethod` has Price, Yield, BenchmarkSpread, ZSpread, DiscountMargin and Oas. The library has the par inverse (`implied_price`), but proceeds has none. A desk mark accepts only `MidYield` or `MidSpread`. **Since done:** a rule, a desk level and the calculator take par (Phase 3) and proceeds (Phase 7). | `crates/convex-ports/src/level_pricing.rs:57-108`; `crates/convex-analytics/src/spreads/asw/par_par.rs:244`; `crates/convex-server/src/desk_levels.rs:68-76` |
| Live quote provenance (#233) "gains the override id" | `QuoteInput` has a field and observation, with no source, quality, session or entitlement, so source and quality have to be added first. `MeasureResult.source_observation_id` is always `None`. | `crates/convex-ports/src/quote_event.rs:332-339`; `crates/convex-server/README.md:285`; `crates/convex-engine/src/snapshot.rs:1401` |
| Existing ECB, Eurex and FRED fixtures | None is read by any tested path. `demo/data/*.json` names FRED, but no code reads it, and `swap-rates.json` mixes a vendor and "estimated" values within one curve, which breaks the one-source rule. The desk demo and the showcase use synthetic curves. | `grep` over `crates`, `tools`, `deploy`, `desk`, `demo/frontend` |
| Calendars are compiled `BondCalendar` codes | Also true. But a calendar master kind already exists (`CalendarDefinition { code, rule_version, coverage }`), and the library already takes versioned holiday tables (`CalendarInput { pin, holidays, weekend_days }`). | `crates/convex-ports/src/reference_master.rs:381-396`; `crates/convex/src/library/inputs.rs:9-46` |
| Phase 6 stops before touching the assurance inventory | Phase 1 already changes hash-pinned files: `reference_master.rs`, `storage.rs`, the redb reference repository, and `snapshot.rs` if `QuoteKey` changes. Each phase updates the inventory deliberately. | `tools/assurance/inventory.json` |
| Book close pins positions and curve versions | It also pins snapshot ids, but those snapshots are not stored (finding 7). | `crates/convex-ports/src/book_close.rs:199-227` |

## 4. Audit

### 4.1 Where curves enter today

| Path | What happens | Evidence |
|---|---|---|
| Market data adapter, `curve` kind | Takes a complete `SnapshotCurveRecipe` as the payload and posts it to `/api/v1/analytics/curves`. Expects 204. | `tools/market_data_adapter.py:4-5,23,163-169` |
| Stream adapter | Same payload inside sequenced frames. Coverage is checked on `curve_id` and `source`. | `tools/market_data_stream.py:20,61-64,124-126,209` |
| `POST /api/v1/analytics/curves` and `POST /api/v1/curves` | Both use `crate::curves::save_curve`. It refuses `recorded_at` more than 5 s ahead of the clock unless the call is an identical retry, then calls `CurveStore::save_recipe`. Requires `CurveWrite` (role `ReferenceWriter`) on `Curve:*` and `Source:*`. | `crates/convex-server/src/routes.rs:86,216-219`; `crates/convex-server/src/curves.rs:38,85-103`; `crates/convex-server/src/access/http.rs:421-425` |
| Other writers | `convex-core-inputs` (seed import). The desk feed simulator posts a full revision of each curve every tenth tick. | `crates/convex-server/src/bin/convex-core-inputs.rs:92`; `crates/convex-server/src/bin/convex-feed-sim.rs:331-350` |

**`CurveStore` trait** (`crates/convex-ports/src/storage.rs:622-663`)

- Methods: `save_recipe`, `get_recipe(id, version)` (exact version), `recipe_at(id, known_at)` and `recipe_heads(after, limit ≤ 256)`.
- The only implementation is redb: table `curve_recipes_v1`, keyed `(curve_id, u64 version)`, value is the JSON bytes (`crates/convex-ext-redb/src/curve_store.rs:11,25`).
- Writes:
  - An identical retry is accepted; a changed record is a conflict.
  - There is no expected-version compare-and-set, and versions may have gaps.
  - A new revision's `recorded_at` must lie between its stored neighbours'.
- Bounds:
  - 16 MiB per record.
  - 1,000,000 rows in the table, across all curves.
  - `recipe_at` scans at most 10,000 versions.
- No `known_at` is stored. `recipe_at` selects on `recorded_at <= known_at` (`:85-98,149-180`).

**`SnapshotCurveRecipe`** (`crates/convex-ports/src/snapshot.rs:194-269`)

- An envelope (`schema_version` 1, `curve_id`, numeric `version`, `source_time`, `recorded_at`, `source`, `model_id`, `input_versions` (at most 256), `quality`, `max_age_ms`) around `recipe`, which is bounded JSON.
- Validation checks `/key/id` against `curve_id`, but **not `/key/version`**.

**Library `CurveRecipe`** (`crates/convex-curves/src/contracts/inputs.rs:572-595`)

- Its fields are `key {id, version: String}`, `role`, `currency`, **`reference_date`**, `time_basis`, `representation`, `interpolation`, `extrapolation`, `dependencies`, `calibration` and `source`.
- `source` holds the values inline as `MarketQuote { value: f64, unit }`.
- The definition and the daily instance are one object, as the brief says.
- `CurveRole` (`:155-198`) has Discount{collateral_currency}, Projection{index_id}, Government{benchmark_id}, Credit{entity_id, seniority, recovery}, IssuerSpread{entity_id, model_id}, Repo{collateral_id}, Volatility{model_id} and, since Phase 7, Inflation{index_id}.
- `convex-ports` depends only on `convex-core`, so it cannot name `CurveRole`, and it keeps no mirror of it.

**`recipe_at` callers**

- Root resolution in `curve_resolution::gather` (`crates/convex-engine/src/curve_resolution.rs:212`).
- A dependency fallback filtered on `/key/version` (`:302-318`).
- `GET /api/v1/curves/:id` (`crates/convex-server/src/curves.rs:156`).

**Live and request-time reads**

- Compile takes the roots from `PricingConfig.analytics_curves` (discount, plus government, swap and FRN reference). These are curve ids, not revisions (`crates/convex-engine/src/configuration/compile.rs:300-316`; `crates/convex-ports/src/storage.rs:247-262`).
- Live pins no recipes (`compile.rs:398-403`). The actor re-reads the store on every snapshot, so a re-marked curve reaches the stream at the next tick or data deadline (`crates/convex-engine/src/runtime/actor.rs:1222-1239`).
- Request-time pricing reads the same store at the request's cutoff (`crates/convex-engine/src/lib.rs:206-254,504-541`).
- A change to `analytics_curves` still needs a restart (`crates/convex-ports/src/configuration.rs:548-554`).

**Book close** (`crates/convex-ports/src/book_close.rs:154-227`)

- Pins: book version, currency, settlement date, `snapshot_ids`, `curve_versions` (curve id and numeric version, taken from result provenance), and for each position its instrument version, clean price mid, accrued interest and published risk.
- It stores no quote, level or `QuoteInput`.
- Written by `POST /api/v1/books/:id/close` (role `Trader`) or by the weekday schedule, at most once per UTC date (`crates/convex-server/src/book_close.rs:253,1005`).

**`PolicyOverride`** (`crates/convex-ports/src/configuration.rs:211-249`)

- Doc comment: "Approved freshness-policy exception. Model price overrides and market corrections are distinct."
- It holds a `QuoteKey` scope, a replacement `max_age_ms`, actor, reason, created/expires, and approved by/at.
- It lives in the configuration document and applies to quotes only, not curves.
- It is recorded as `applied_overrides` and in provenance kind `policy_override` (`crates/convex-engine/src/snapshot.rs:2112-2117`).

**Admin Curves screen** (`admin/src/pages/CurvesPage.tsx`)

- Read-only ("Stored curve recipes, read-only", `:14`).
- Lists heads and reads one curve at the current time.
- Shows pillars for `Nodes` sources only, and the raw JSON.

### 4.2 Quotes, the stream adapter, and adding a field family

**`QuoteEvent`** (`crates/convex-ports/src/quote_event.rs:166-253`), with `deny_unknown_fields`

- Fields:
  - `schema_version` (only 1 is accepted, `:196`)
  - `key: QuoteKey {instrument_id, source}`
  - `session`, `sequence`
  - `source_time_ms`, `receive_time_ms`
  - `quality`, `entitled`, `entitlement_tags` (at most 16), `evidence_reference`
  - `event`: Image, Delta, Reset, Heartbeat, Gap, Closed or Error
- `QuoteKey.instrument_id` is the unvalidated `convex_core::ids::InstrumentId`, and `source` is a bare `String` (`:17-24`).
- Bid and ask are fields within one quote, not part of the key.
- `QuoteQuality`: Live, Delayed, Indicative or Manual. There is no Stale (`:27-38`).
- `QuoteUnit`: PricePer100, YieldDecimal, SpreadBasisPoints or FaceAmount. There are no rate units (`:43-52`).
- `QuoteField`: 12 bond fields, each with exactly one unit. A spread field carries no spread type (`:55-95`).
- Values are exact decimals on the wire; a JSON number is refused (`:275-285`).

**`MarketDataAssembler`** (`crates/convex-engine/src/market_ingestion.rs`)

- Holds the last value per `QuoteKey` in memory, with at most 10,000 keys (`:60-127`).
- Sequencing:
  - Reset adopts a new session.
  - A delta must be exactly `sequence + 1`.
  - An image must be at or above the recovery floor.
  - An identical repeat is a `Duplicate`; a different payload at the same sequence is `Invalid`.
  - A lower sequence is `OutOfOrder` and changes nothing.
  - A crossed bid/ask price is `Invalid` (`:279-424`).
- Staleness comes from `stale_after_ms`. Live sets it to one day (`crates/convex-engine/src/snapshot.rs:633-639`).
- Per-requirement `max_age_ms` and the data deadline are separate checks (`crates/convex-ports/src/snapshot.rs:300-313`; `crates/convex-engine/src/runtime/worker.rs:847-900`).

**Ingress: `POST /api/v1/market/quotes`** (`crates/convex-server/src/market.rs:33,198-240`)

- A batch holds 1 to 256 events and is accepted or refused whole. The server stamps `receive_time_ms`.
- Row refusals: `DESK_LEVEL_SOURCE`, `INVALID_EVENT`, `UNKNOWN_KEY` (a key not in the Live plan) and `FUTURE_SOURCE_TIME`.
- Requires `CurveWrite` with the Market scope, plus each event's instrument and source scope.

**The Python adapters carry no quotes.** They publish only curve and fixing records,
plus book records on the stream (`tools/MARKET-DATA-ADAPTER.md:82-84`,
`tools/MARKET-DATA-STREAM.md:72-73`).

- **Envelope.** `{schema_version: 1, kind, payload}` with exactly these keys. An unknown kind or version is refused before any network call (`tools/market_data_adapter.py:23,71-85`).
- **Frames.** `{schema_version, stream_id, session, sequence, kind: image|update|heartbeat, records}`.
- **Frame sequencing.** The adapter (`tools/market_data_stream.py:146-236`):
  - requires an image first;
  - skips an identical repeat by its SHA-256;
  - treats a different payload at the same sequence as fatal;
  - reconnects for an image on a gap, an older frame, or a session change.

**How a new field family is added without breaking schema 1 consumers.**

1. **Existing bond events and snapshots keep their exact bytes.** Snapshots embed `QuoteRequirement.key` and `QuoteSnapshot.watermark`, which are a `QuoteKey` and a `QuoteEvent`, in their canonical bytes. Any change must keep the schema-1 serialization byte-identical.
2. **Old consumers refuse new events explicitly.** `QuoteEvent::validate` accepts only version 1, and the struct denies unknown fields, so an old server or file replay refuses a new event with an explicit error rather than misreading it. That is the behaviour to keep.
3. **The adapter envelope's version and the event's version are separate.**
   - The envelope `schema_version` stays 1. Adding a kind extends its closed set, and an old adapter refuses the new kind before any I/O.
   - The `QuoteEvent.schema_version` inside the payload is what changes. The proposal is in §5.4.

### 4.3 Adding a master kind, end to end

Precedent: `f88546e8` added `PricingRule` and `BenchmarkSet`. It changed no adapter
source. A new kind touches these places:

| Step | Where | Notes |
|---|---|---|
| Key, kind, prefix | `crates/convex-ports/src/reference_master.rs:618-810` | `MasterKey` is serde-tagged `kind`/`id`. The storage key is `"{prefix}/{id}"`. |
| `VersionSelection` | `:703-737` | NewestKnown, NewestStarted or NewestHolding. `select_master_at` then drops any record whose interval does not hold `as_of` (`:2075`). |
| Definition arm | `MasterDefinition` `:813-1019` | Add the arm to `kind`, `key`, `effective` and `validate`. |
| Commit link checks | `validate_reference_links` `:1765-1934` | Unlisted kinds fall to the catch-all `_ => {}` arm at `:1923`. New pins must be added here, or they are never checked at commit. |
| Compare-and-set and idempotency | `plan_master_changes` `:1692-1761`; `crates/convex-ext-redb/src/reference_repository.rs:175-249` | Generic. A command holds at most 256 changes. The redb repository caps total row counts (records 100,000, commits 100,000, versions 1,000,000), not bytes. |
| Tables | redb `reference_master_current_v2` and `reference_master_history_v2` | Shared by every kind. **A new kind adds no table.** |
| Engine admission | `crates/convex-engine/src/lib.rs:954-974` | `commit_reference` runs `admit_perpetuals` before the commit, so engine-side financial checks already sit at commit time. |
| Route ownership | `OwnRoute::of`, `crates/convex-server/src/reference.rs:44-63` | The match is exhaustive, so a new kind does not compile until it is placed. Limit kinds, `BookClose` and `Book` have their own routes. |
| Access | `crates/convex-server/src/access/http.rs:904-935` | Any `master_changes` adds `Instrument "*"`. Resource scanning covers named keys only. |
| Conformance | `crates/convex-ports/tests/support/master_conformance.rs`, run from `crates/convex-ext-redb/tests/reference_master.rs:4-5` and `crates/convex-ext-file/tests/reference_master.rs:3-4` | Plus redb reopen tests. |
| Import | `crates/convex-ext-file/src/reference_import.rs` | Row diagnostics `{section,row,field,code,detail,line,column}`. Preflight does no link checks. |
| Admin | `admin/src/pages/ReferencePage.tsx:15-27`; `admin/src/lib/admin.ts:41-59` | Generic JSON editing. The `KINDS` list is maintained by hand and already omits `pricing_rule` and `benchmark_set`. |
| Schema marker | — | The reference repository does not use the database schema marker. A new kind relies on older binaries refusing unknown kinds (`crates/convex-ports/REFERENCE_MASTER.md:245-255`). |

### 4.4 Limits proposal and acknowledgement

**Proposal record.** `LimitProposalDefinition { book_id, base_version, limits, proposed_by, closed, effective, provenance }`,
stored under `MasterKey::LimitProposal(BookId)`, one slot per book
(`crates/convex-ports/src/limits.rs:404-472`).

- **Open and closed.** A proposal is open while `closed` is `None`. It ends exactly when it closes, `Approved{by, limit_set_version}` or `Withdrawn{by}`.
- **Propose.** `PUT /api/v1/books/:id/limits` returns 202 under required access (`crates/convex-server/src/limits.rs:495-660`).
- **Local development commits in one step.** The proposer and approver are both `local-development`.
- **Approve** (`:724-824`) runs in this order:
  1. `If-Match` against the proposal.
  2. The proposal is still open.
  3. **Distinct subjects** (`:746-752`, `403 LIMIT_SELF_APPROVAL`), enforced again in `validate()` (`crates/convex-ports/src/limits.rs:390-399,451-457`).
  4. The set has not moved since `base_version`.
  5. No excess has expired.
  6. Commit the new set and the closed proposal together in one transaction.
- **Roles.** Every write needs `LimitWrite`, which only `RiskManager` holds. The proposer and approver need the same role. `IdentityKind` (Human or Service) is never checked (`crates/convex-server/src/access/policy.rs:10-15,111,232-265`).
- **Acknowledgements** are single-subject, expire within 7 days, and are allowed only while the limit is in breach or unknown.
- **Excesses** go through the set proposal, so they need two subjects. Each expires within 30 days.

**What lifts into a policy keyed by master kind:**

- **Already generic:** compare-and-set, idempotency, the master tables, `NewestHolding` selection, the `OwnRoute` split, `recorded_subject`, and the shared helpers (`commit`, `commit_time`, `current`, `retained`, `different_payload`, `conflict`, `read_master`, `authorize`) that book close and RFQs already import.
- **Limit-specific, and moves behind a per-kind admission hook:**
  - the proposal payload type (`Vec<LimitDefinition>`);
  - the set-moved and excess-expiry checks;
  - the watched-books bound;
  - naming instruments from `Face` limits.
- **New:** a maximum open time, a proposer role different from the approver role, and four-eyes as a policy rather than an access mode.

### 4.5 Pin checks

| Pin | Checked at commit | Checked only at valuation |
|---|---|---|
| Bond → issuer, calendar, convention | Exact version, calendar code, coverage over the schedule, settings equality (`reference_master.rs:1795-1818,1972-2010`) | Effective at `as_of`, known by cutoff, calendar `rule_version` (`:1637-1690`) |
| FRN → rate index (and its calendar) | **No** (catch-all arm `:1923`) | `validate_floating_resources` (`:1570-1635`), reached only through `for_valuation` and snapshot validation. `resolve_pinned` paths skip it. |
| Book → position versions; IssuerScope → entities; entity parents; identifiers; futures; baskets; pricing rules; benchmark sets | Yes (`:1821-1922`; `futures_reference.rs:50-249`; `level_pricing.rs:486-545`) | — |
| Curve recipe → dependencies | No commit (the store is not the master) | Native build at snapshot assembly |

**Where the new pins are checked**, so that a bad commit fails at commit or preflight
rather than at pricing:

- **In `validate_reference_links`, inside the commit transaction (ports):**
  - an observable's convention pin exists;
  - a binding names an existing observable;
  - an observable's kind does not change between versions, since keys are permanent;
  - a node's key has an `ObservableDefinition` effective at the definition's start;
  - `depends_on` names existing curve definitions and has no cycle;
  - node counts stay within bounds;
  - a curve belongs to exactly one group;
  - an override's target exists;
  - a set's selector names existing keys and curves;
  - an approval policy is unique per kind and scope.
- **In engine admission at `commit_reference`, beside `admit_perpetuals`:**
  - the curve `construction` decodes strictly into the library's types;
  - the role × observable kind × calibration mode combination is accepted as configuration.

  Because an observable's kind is immutable, the outcome of this check cannot change
  between admission and commit.
- **Import preflight** runs `plan_master_changes` and `validate_reference_links`
  against the current state as a dry run. Today it compares `expected_version` only.
- **Pre-existing gap:** `FloatingMechanics.index` falls to the catch-all arm. Adding it
  to the commit checks closes the FRN gap above. I propose doing that in Phase 1,
  since it touches the same function.

### 4.6 Access roles

- **Roles** (`crates/convex-server/src/access/policy.rs:19-42`): Reader, Analyst, ReferenceWriter, BookWriter, Operator, RiskManager, Trader, RfqSource.
- **Actions** (`:55-115`): ReferenceRead, ReferenceWrite, MarketRead, CurveWrite, ResultRead, Calculate, BookRead, BookWrite, Operate, ConfigurationWrite, LimitWrite, LevelWrite, BookClose, RfqRespond, RfqIngest, JobRead, JobSubmit, JobCancel, Stream.
- **Grants.**
  - Each subject has one grant, holding roles, data scopes (Reference, Market, Results, Books, Configuration, Operations) and resource lists by kind (Instrument, Curve, Book, Etf, Source, Configuration).
  - A resource list is either exact ids or `"*"` alone.
  - The recorded subject is `access:` followed by a digest of the issuer and the OIDC subject (`crates/convex-server/src/access/mod.rs:109-129`).

The role and permission each new operation needs is in §5.7.

### 4.7 Assurance bounds and inventory

**Existing bounds this work depends on:**

| Bound | Value | Where |
|---|---|---|
| Changes per reference command | 256 | `reference_repository.rs:24` |
| Reference records, commits, versions | 100,000; 100,000; 1,000,000 | `reference_repository.rs:26-30` |
| Reference request body and import file | 8 MiB (HTTP layer and file only) | `crates/convex-server/src/routes.rs:193,349`; `reference_import.rs:12` |
| Curve store rows | 1,000,000 | `crates/convex-ext-redb/src/database.rs:15` |
| Snapshot | 16 MiB; 256 stored instruments (4,096 in Live); 64 curves; 4,096 pillars; 1,024 fixings | `crates/convex-ports/src/snapshot.rs:36-54` |
| Curve set and nodes | 256 curves per set; 1,024 nodes or 1,023 helpers per curve; 150 years | `docs/CURVE-CONTRACTS.md` "Limits and tests" |
| Calibration graph | 64 recipes, 128 helpers | `docs/CALIBRATION-SNAPSHOT-REPLAY.md` "Limits" |
| `input_versions` on a curve record | 256 | `snapshot.rs:223-269` |
| Quote batch; quote fields; assembler keys | 256; 12; 10,000 | `market.rs:33`; `quote_event.rs:14`; `market_ingestion.rs:60-68` |
| Desk level batch | 256 | `desk_levels.rs:175-189` |
| Library calendars and holidays | 256 calendars, 4,096 holidays | `crates/convex/src/library/inputs.rs:116-143` |

**Inventory entries the phases touch** (hash-pinned in `tools/assurance/inventory.json`):

- **Phase 1:**
  - `crates/convex-ports/src/reference_master.rs`
  - `crates/convex-ext-redb/src/reference_repository.rs`
  - `crates/convex-ports/src/storage.rs`
  - `crates/convex-ports/src/snapshot.rs` (`QuoteKey` is in snapshot content)
  - `crates/convex-server/src/routes.rs`
  - `crates/convex-server/src/access/http.rs`
  - The `reference_master.rs` entry's bounds text describes bond-quote schedules, not master bounds. It should be corrected when it is next touched.
- **Phase 2:** `crates/convex-engine/src/curve_replay.rs`, `crates/convex-engine/src/snapshot.rs`, `crates/convex-ports/src/configuration.rs`, `crates/convex-engine/src/configuration.rs`.
- **Phase 3:** `crates/convex-ports/src/limits.rs`, `crates/convex-engine/src/limits.rs`.
- **Phase 4:** `crates/convex-ports/src/storage.rs`, plus the new store file.
- **Phase 5:** `crates/convex-engine/src/runtime/mod.rs`, `crates/convex-engine/src/runtime/worker.rs`.
- **Phase 6:**
  - `crates/convex-core/src/calendars/checked.rs`
  - `crates/convex-core/src/calendars/dynamic.rs`
  - `crates/convex/src/library/inputs.rs`
- **Phase 7:**
  - `crates/convex-core/src/types/spread.rs`
  - `crates/convex-analytics/src/spreads/asw/*`
  - `crates/convex-curves/src/contracts/inputs.rs`

**Files this work extends that have no inventory entry.** These should be registered
when they gain bounded collections:

- `crates/convex-ports/src/quote_event.rs`
- `crates/convex-engine/src/market_ingestion.rs`
- `crates/convex-server/src/market.rs`
- `crates/convex-server/src/desk_levels.rs`
- `crates/convex-ports/src/book_close.rs`
- `crates/convex-server/src/book_close.rs`
- `crates/convex-server/src/limits.rs`
- `crates/convex-engine/src/runtime/actor.rs`
- `crates/convex-engine/src/curve_resolution.rs`
- `crates/convex-engine/src/configuration/compile.rs`
- `crates/convex-server/src/curves.rs`
- `crates/convex-server/src/reference.rs`
- `crates/convex-ext-file/src/reference_import.rs`

### 4.8 Baseline measurements

**Run conditions.** Commit 5080665a, macOS (Darwin 27.2), 18 cores, 36 GiB. Criterion
used the bench profile; the update harness used the default development profile
(optimisation level 1), as `tools/UPDATE-LATENCY.md` specifies. All runs passed.

The runs overlapped four read-only code searches on the same machine, so treat them
as indicative. Each phase PR reruns before and after on an idle machine, and adds the
release-build run from `tools/RELEASE-LATENCY.md`, which was not run here.

`cargo bench -p convex-engine --bench level_benchmarks` (median of 100 samples):

| Case | yield | z_spread | benchmark_spread |
|---|---|---|---|
| `level_stage/stage` | 17.34 µs | 17.21 µs | 18.19 µs |
| `level_stage/stage_shared` | 6.58 µs | 6.32 µs | 7.53 µs |
| `level_stage/stage_and_router` | 52.04 µs | 52.13 µs | 52.36 µs |

`level_stage/router_from_price` takes 44.75 µs.

`cargo bench -p convex-engine --bench limit_benchmarks`:

| Case | Median |
|---|---|
| `limits/evaluate` | 3.442 ms |
| `limits/evaluate_excess` | 3.436 ms |
| `limits/market_value` | 319.2 µs |

`cargo bench -p convex-analytics`:

| Case | Median |
|---|---|
| `spread_pv_kernel/single_eval` at 10, 30, 60 | 23.8 ns, 68.9 ns, 133.1 ns |
| `brent_envelope_80` at 10, 30, 60 | 1.87 µs, 5.44 µs, 11.30 µs |
| `risk_profile_apple_10y` | 30.05 µs |
| `propose_five_strategies` | 1.157 ms |
| `end_to_end` | 1.181 ms |

`tools/core_update_latency.py`, debug build, three samples after one warmup:

| Book | Median | Range | Notable stages (median) |
|---|---|---|---|
| 36 trades | 1,718.6 ms | 1,702.6–1,728.1 | risk 829.0, result read 509.4, P&L 85.2, assemble 52.9, `POST /analytics/curves` 4.9, `POST /reference/transactions` 15.5 ms |
| 60 trades | 4,621.3 ms | 4,591.0–4,756.1 | risk 2,273.2, result read 1,687.3, assemble 93.6, `POST /reference/transactions` 23.3 ms |

The sub-microsecond path is `spread_pv_kernel`. No phase touches it: overrides and
fallback resolve during snapshot assembly. The reference-transaction stage, 15–23 ms
in a debug build, is the closest existing measure of what a durable desk mark would
add to `POST /market/levels`.

### 4.9 Defects found

1. **A configured curve with a stored dependency cannot be assembled.** Read, not
   reproduced.
   - Compile sets `required_curves` to the configured roots only
     (`crates/convex-engine/src/configuration/compile.rs:301-313,392`).
   - Live `read_curves` and Replay/Captured resolution both put the dependency closure
     into `curve_recipes` (`curve_resolution.rs:193-245`; `compile.rs:400-403`).
   - Snapshot validation refuses any recipe not in `required_curves`, with "duplicate/
     unrequested/later-known curve recipe" (`crates/convex-ports/src/snapshot.rs:1996-2005`).
   - No fixture has a dependency, so no test reaches this.
   - Curve groups depend on it working, so Phase 2 fixes it: the assembler requires
     each stored dependency a snapshot's records hold.
   - Fixed in Phase 2, with an assembler-level Live test and a request-time test.
2. **A close's snapshot ids point at unstored Live snapshots** (finding 7). Phase 4 fixes
   this by pinning a frozen set.
3. **`curve_builder.rs` has a stale doc.** It still says "Built curve (cached in memory)"
   (`crates/convex-engine/src/curve_builder.rs:30`). The cache was removed when
   `CurveStore` became the single owner.
4. **Undocumented admission of `/key/version`.** A `SnapshotCurveRecipe`'s
   `/key/version` is not checked against anything at admission. The dependency
   fallback relies on it (`curve_resolution.rs:302-318`).

## 5. Proposal

### 5.1 Data model

**General rule.** `convex-ports` holds identity, graph, lifecycle and bound fields as
types. Financial vocabulary the library already owns (curve role, representation,
interpolation, extrapolation, calibration settings, swap leg terms) is carried as
bounded JSON. The engine decodes that JSON strictly into the library's own types,
both at commit (admission) and at build.

That is the existing `SnapshotCurveRecipe.recipe` and calibration-capture pattern.
It keeps one vocabulary and adds no dependency to ports. The alternative is moving
`CurveRole` and the calibration settings into `convex-core`. That rewrites hash-pinned
curve contract files and gains nothing at runtime (decision 2).

**Strict decoding must still accept what the library cannot name yet.** Otherwise the
commit refuses the definition, when the brief says it should be accepted and refused
only at build. Those values are declared one layer up, as pending variants with the
wire form the library variant will later take (decision 2):

- **Spread types (ports, Phase 1).** A `BondLevel` spread measure is an untagged
  `LevelSpread`: either `Library(SpreadType)` or one of the pending names
  `AssetSwapYieldYield` and `CrossCurrencyAssetSwapYieldYield`. The library now names
  both, so `LevelSpread` is gone and the measure holds a `SpreadType`, written as before.
- **Curve roles (engine admission, Phase 2).** A definition's role decoded as
  `Library(CurveRole)` or a pending `Inflation { index_id }`. The library now has the role, so
  a definition's is a `CurveRole`, written as before.
- **Foreign-collateral discount curves need nothing pending.** One is
  `Discount { collateral_currency }` with a different currency, so it decodes.
  **Amended (Phase 7):** only the monotone and method-grid routes refuse it
  (`crates/convex-curves/src/contracts/grid.rs:51-55`). One of supplied values, linear or
  log-linear, builds today. No bond or swap discounts on it, since each discount reader
  checks that the collateral is the cash's currency.

**Where an ASW value records its curves and convention.**

- A `BondLevel` observable whose measure is an ASW spread pins the swap convention and
  the projection and discount curve definitions it is quoted against.
- A computed ASW records the curve instance versions in its result's `input_versions`,
  as every curve-reading measure already does.

| Type | Master kind (`MasterKey`) | `VersionSelection` | Justification |
|---|---|---|---|
| `ObservableDefinition` | `Observable(MarketDataKey)` | NewestStarted | A key is permanent. A correction is a new version from the same start. An explicit-dated key ends at maturity through `until`. |
| `SourceBinding` | `SourceBinding { market_data_key, source }`, stored as `source_binding/{source}\|{key}` (`\|` is outside the token grammar) | NewestStarted | A ticker change takes effect from a date. |
| `CurveDefinition` | `CurveDefinition(CurveId)` | NewestStarted | A node change applies from a date. |
| `CurveGroupDefinition` | `CurveGroup(ReferenceDataId)` | NewestStarted | As above. |
| `MarketOverride` | `MarketOverride(ReferenceDataId)` | **NewestStarted** (changed from the brief) | The required expiry is `effective.until`. Withdrawal, or a shorter expiry, is a new version with an earlier `until`. Under NewestHolding that does not work, as the trace below shows. |
| `ApprovalPolicyDefinition` | `ApprovalPolicy(ReferenceDataId)`; unique per (kind, scope), checked at commit | NewestStarted | A policy change applies from a date. |
| `ProposalDefinition` (for the new governed kinds) | `Proposal { target: MasterKey }`, one open slot per target, like `LimitProposal(BookId)` | NewestHolding, as `LimitProposal` | Read from the current table, as limit proposals are (`crates/convex-server/src/limits.rs:285`). `LimitProposal` itself is kept (decision 9). |

**Why overrides cannot use NewestHolding.** `select_master_at` takes the newest version
whose interval holds `as_of`, then filters the result
(`crates/convex-ports/src/reference_master.rs:2045-2076`). Take an override recorded
as v1 `[t0, Fri)`, then shortened to v2 `[t0, Tue)`:

| On Wednesday, under | v1 `[t0, Fri)` | v2 `[t0, Tue)` | Selected | Result |
|---|---|---|---|---|
| NewestHolding | holds Wednesday, applicable | does not hold Wednesday, not applicable | v1 | The withdrawn override applies again. |
| NewestStarted | started by Wednesday | started by Wednesday | v2 | The final filter drops v2, which has ended, so nothing applies. |

Natural expiry works under both selections; withdrawal and shortening work only under
NewestStarted. Limit proposals avoid the problem because they are read from the
current table, never through `get_master_at`. A read "at" a time after a proposal
closed would show it open again. That is pre-existing, and harmless while nothing
reads proposals that way.
| `MarketDataSetDefinition` (template: purpose, cutoff, selector, fallback, policy) | `MarketDataSetDefinition(SetId)` | NewestStarted | **Changed from the brief.** A set's template holds no values and no date, like a curve definition. |
| `MarketDataSet` (one business date: state, frozen image digest, sign-off) | `MarketDataSet { set_id, business_date }` | NewestKnown | As the brief proposes. State changes are corrections of one assertion. |
| `MarketDataRule` (Phase 5) | `MarketDataRule(ReferenceDataId)` | NewestStarted | |
| `CalendarDefinition` (extended, Phase 6) | existing `Calendar` | NewestHolding (unchanged) | Extend the kind; do not add a second one (§5.5). |
| `ConventionDefinition` (extended, Phase 1) | existing `Convention` | NewestHolding (unchanged) | Gains a rates family (finding 3). |

**`MarketDataKey`.** A validated newtype over the existing reference token grammar
(1–128 ASCII characters, `[A-Za-z0-9][A-Za-z0-9_.:/-]*`). Its text is the canonical
rendering of the definition's identity fields (question 1):

```text
<kind>:<subject>:<schedule>[:<qualifier>]
ois:USD.SOFR:5Y                     Spot { tenor }
ois:USD.SOFR:1Y1Y                   ForwardStart { start, tenor }
rate_future:USD.SOFR:imm.2027-03    Imm { contract }
ois:EUR.ESTR:mtg.2027-01-28         MeetingDated { meeting }
swap:USD.SOFR:2027-03-17.2032-03-17 Explicit { start, end }
cds_spread:ACME.senior_unsecured.USD:5Y
bond:US91282CJL6:yield              BondLevel { measure }
curve_value:D.OIS:2027-10-02        CurveValue { measure }, see below
fixing:USD.SOFR
```

**`ObservableKind`.** The brief's list, plus one addition, `CurveValue { measure: ZeroRate |
DiscountFactor | SurvivalProbability | ZeroSpread }`.

- `CurveValue` is a value published by an upstream curve system. It is the only kind
  that can express today's fixtures (finding 2).
- `BondLevel { instrument_id, measure }` keeps bond quotes on their existing wire
  (§5.5). `measure` is `Price`, `Yield` or `Spread(SpreadType)`.

**`QuoteUnit`.** `ObservableDefinition.unit` is the ports `QuoteUnit`, extended with
`DecimalRate`, `PercentRate`, `FuturePrice100MinusRate`, `UpfrontFraction`, `ForwardPoints`,
`ExchangeRate`, `DiscountFactor` and `SurvivalProbability`. One engine
function maps each to the curves `QuoteUnit`, and a test checks that the mapping is
total. That is an extension, not a third unit enum (§5.5).

**`SourceBinding`** holds:

- `market_data_key`, `source: SourceId`;
- `external: ExternalIdentifier`, reusing the existing type with its `Provider{namespace, value}` variant;
- `provider_field` (a bounded token);
- `sides: QuoteSides`;
- `scale: ExactDecimal`;
- `effective`, `provenance`.

The binding is applied by the connector, outside analytics, which keeps the existing
adapter rule. A schema 2 event names the binding version it applied, and ingress checks
that version exists for (key, source) and is effective at the source time. A schema 1
bond quote names none: the bond stream keeps its bytes and its admission, and a
`BondLevel` binding records the bond's source for lineage only.

**`CurveDefinition`** holds:

- `curve_id`, `currency`;
- `construction`: bounded JSON, decoded by the engine into the library's `CurveRole`,
  `time_basis`, `representation`, `interpolation`, `extrapolation` and
  `CalibrationMode`. These are the `CurveRecipe` fields, without `key`,
  `reference_date`, `source` and `dependencies`;
- `nodes: Vec<NodeDefinition>`;
- `depends_on: Vec<CurveId>`, within the same group;
- `effective`, `provenance`.

**`NodeDefinition`** holds:

- `label`, the sensitivity bucket;
- `market_data_key`;
- `side`: Bid, Ask or Mid;
- `date_rule: NodeDateRule`: EndDate, Explicit{date}, or `ModelTime`. There is no
  last-fixing rule: the library refuses a pillar before its instrument's end. `ModelTime`
  places the pillar at `CurvePoint::Tenor` from a `CurveValue` observable's
  `ObservableSchedule::ModelTime { years }`, as every showcase pillar is;
- `clash: Option<ClashPolicy { min_gap_days, drop: ThisNode | OtherNode }>`;
- `declared_spread: Option<ExactDecimal>`;
- `required: bool`.

### 5.2 Curve instances: native and calibrated

The engine instance builder (`crates/convex-engine/src/curve_instances.rs`) takes a
group's definition versions and one resolved set of observations, and produces one of
two outputs:

| Definition source | Output | Store | Replay |
|---|---|---|---|
| `CurveValue` nodes, dated `Deposit`/`Fra` (MoneyMarket chain), `InflationZeroCoupon` with its index's published levels (since Phase 7), or a spread, view or projection over another curve | `SnapshotCurveRecipe`, with `input_versions` naming the definition version, the set version and each override | `CurveStore` (unchanged) | `rebuild_curve_recipes` (unchanged) |
| `Ois`, `OisFuture`, `Swap`, `RateFuture`, `TenorBasis`, `CdsParSpread`, `CdsUpfront`, `BondLevel`, `RepoRate`; `FxSpot`, `FxSwapPoints`, `CrossCurrencyBasis` (Discount with foreign collateral, since Phase 7) | the existing calibration capture (`LibraryInputs.calibration`: rates, credit, cash), with exact pins | inside the frozen set's snapshot | `CalibrationReplay` (unchanged) |
| Volatility role | — | — | Accepted at commit. Refused at build with `Unsupported { kind, reason }`. Never approximated. |
| `InflationYearOnYear` | — | — | Accepted as an observable. No form takes it. |

**Coverage against the brief's table:**

- **Discount (OIS), projection and tenor basis** calibrate through
  `rate_calibration`. Its helper set is MoneyMarket, Swap, RateFuture and BasisSwap
  (`crates/convex-analytics/src/rate_calibration/inputs.rs:206-220`). Meeting-dated
  OIS is a swap on explicit dates.
- **Government and issuer spread** calibrate through `cash_calibration`.
- **Credit** calibrates through `credit_calibration`.
- **Repo is confirmed:**
  - `RepoLoanHelper` carries a `collateral_id` that must match the `Repo` role
    (`crates/convex-analytics/src/cash_calibration/inputs.rs:178-201`);
  - `CashCalibrationHelper::Repo` (`:210`);
  - it is built in `build_cash_curve_set`, with collateral, calendar and date checks
    (`crates/convex-analytics/src/cash_calibration/build.rs:118,243-262`).
- **Cross-currency** was refused in `crates/convex-rates/src/contract.rs:85-89` and
  `crates/convex-curves/src/contracts/grid.rs:51-55`. **Done in Phase 7:**
  - `convex_rates::cross_currency` prices cross-currency basis swaps and FX forwards;
  - rate calibration fits a discount curve under another currency's collateral from them
    and an FX spot;
  - the engine builds it from definitions, frozen and Live. FX conventions, each of one
    pair, date the spot and forwards on both calendars, and a basis swap's convention marks
    the leg that resets its notional;
  - a pricing configuration names a basis swap and its curves, and a plain bullet's
    cross-currency yield-yield asset swap spread is priced on them, frozen, Live and at
    request time.

  Every other reader that discounts cash still refuses the curve: a request for its role, a
  snapshot as a role or currency mismatch. A configuration naming it as a bond's discount
  curve is accepted, since compile checks a role only for a configured swap, and refused when
  priced. A forward-starting basis swap, a reset outside the collateral currency and FX
  points not from spot are refused at build.
- **Inflation** has the `CurveRole` and a library source, `CurveSource::ZeroCouponInflationSwaps`, built
  from published levels and zero-coupon swaps. **Done in Phase 7:** the form
  `zero_coupon_inflation_swaps` builds it, frozen and Live. The index and each month's level are
  reference records, a level in effect from its publication, and an inflation swap convention
  holds the lag and the reading. Year-on-year swaps have no construction.

**What Phase 2 built.**

- Calibrated rate curves from deposits, FRAs, OIS, term swaps and tenor basis swaps, and
  repo curves.
- The swap terms no convention holds are a calibrated definition's declared fit settings.
- The capture holds each observed index's publication rule, not a decision per fixing, so
  it no longer grows with each daily fixing. The fit reads at most 32,768 fixings, once
  each per index and date: 30 years of SOFR and €STR read about 15,000, and 70 years are
  refused.

Accepted, and refused at build with a typed `Unsupported` until the masters exist:

- term rate futures, which end before their rate's own period starts. Overnight index futures
  are now built, on a convexity that is an observable of its own;
- CDS, which needs a CDS convention;
- bond levels, which are not yet built into cash helpers.

**What Phase 3 built, where it differs from the proposal.**

- An override's key is its set and its target, not an id, so two overrides of one target
  cannot conflict. An override names one market data key; the selector over many keys moves
  to Phase 4, with the sets it selects from.
- A quote names the override it was priced from (`market_override`). It gains no `source` or
  `quality`, so stored records still decode.
- A set's cutoff is a time of day in UTC, and the server setting that names the set is
  `market_data_set_id`.
- Closes pin no override versions yet, so retention checks no close. It keeps superseded desk
  marks for 1 day and their receipts for 10 minutes, and other superseded overrides for 7 days
  and their receipts for 1 day. Phase 4 pins sets and revisits this.
- The bound of 1,000,000 versions is reached by 12 marks a second all day, or 28 a second
  through a ten-hour day. Every reference write is then refused until marks are a day old.
- Overrides of observations, nodes and curves apply to curves built from definitions. Live
  still prices from stored curves.
- A curve's record names up to 253 overrides. A result copies its curves' inputs and holds 256
  with its own, and so does a calibrated group's capture. Pricing from built curves (Phase 5)
  needs a result to name its curves alone.
- The MCP tools (§5.3) are not built.

**What Phase 4 built, where it differs from the proposal.**

- The undated definition kept the kind `market_data_set`, so a date's record is its own kind,
  `dated_market_data_set`. It has no state field: a date with no record is open, and a record
  is signed off once it names who signed it.
- A close freezes the desk's set and then commits. They are two commands: if the close fails,
  the frozen version stays and that close does not pin it.
- A set selects observations by curve group and one named source. Fallback between sources is
  Phase 5.
- The image holds bond levels as the Live results read them, not as the ingress held them, so
  a level and the price made from it always agree.
- The image copies the overrides in force. Closes therefore pin no override version, and
  override retention is unchanged.
- Curves built from a set are returned and not stored. `CurveStore` holds what Live prices from,
  and Live reads the latest revision of a curve (finding 6).
- Sign-off is a change to the record, with no `Proposal`, and `SetWrite` covers both it and the
  freeze. There is no separate `Approve` action.
- A close taken after sign-off freezes a new, unsigned version that names the signed one
  (decided 4 December 2026). Pinning the signed version instead would not explain the close's
  prices where a level had moved since.
- Images are never pruned, orphans included.
- The MCP tools (§5.3) are still not built.

**What Phase 5 built so far, where it differs from the proposal.** Phase 5 is four PRs (decided
5 December 2026, the fourth on 6 December). The first holds rules and fallback. The second
holds rebuild triggers, the native Live build, results naming their curves, and the feed
simulator's observations. The third holds Live calibration. The fourth carries the last
published fixing forward and has the desk demo build its SOFR curve Live.

- A rule's key is its selector, not an id, so two rules for one selector cannot conflict, as an
  override's key is its target. A selector names an observable, a source, both or neither,
  and the most specific rule selecting an observation applies. A curve-group selector is not
  built: a read of one key cannot tell which groups read it.
- The only rule is max age (decided 5 December 2026). It replaces the board's fixed one-day
  limit, which still applies where no rule does. A rule holds one age limit, not a list of
  up to 64 checks.
- No value is quarantined, so `QuarantineDecide` is not built. Max age marks a value stale and
  never holds it. When a check of the value itself arrives, a trader decides: the observation
  board belongs to no set, and a control set copies a desk close without reading the board
  (decided 5 December 2026).
- A set's selector names a `FallbackPolicy` in place of its one source. A stale source falls
  through to the next, and `FallbackExhaustion` says whether an observable with no fresh value
  is missing or takes the first stale one.
- `CalibrationFailurePolicy` is not built. A group whose build fails has no curves until it
  builds again, so only the bonds priced on them fail. Keeping the last good build would price
  on values the rules have since refused.
- A Live runtime builds the groups of the set `market_data_set_id` names, which a desk close
  freezes. There is no second setting. It reads the observation board through a port, so
  the engine does not depend on the server.
- Rebuild triggers are `UpdateFrequency`, now tagged by `kind`, refusing unknown fields, with
  intervals in milliseconds, a time of day in seconds and a parsed cron schedule. A group's
  `rebuild` defaults to `immediate`. Every group also builds at each midnight UTC, when what it
  is built from changes, and, for `immediate` and `throttled`, when a value it read goes stale.
  `on_demand` has no route: it builds only at start, at midnight and on such a change.
- A build's version is the millisecond of its read, or one past the last. A result names each
  curve by its version alone; the curve's record names what it was built from.
- A built curve starts on the date of its read, or on the runtime's settlement date where that
  is earlier. A Live runtime prices for one settlement date, so a curve starting after it
  would fail every curve measure past midnight.
- Built curves are held in memory (finding 6). Request-time pricing and curve queries read the
  stored recipes, so the desk demo's feed still posts them, moved with the same values it
  observes.
- A fixing observed before a Live projection curve starts and not yet published, over a
  weekend or before the day's publication, cannot be forecast: the library refuses a date
  before the curve's start. The engine values such a date on the index's latest fixing due
  by the cutoff, supplied to the library as a stand-in, until its own falls due; a term
  coupon carries when its reset starts before the curve. The snapshot pins the carried
  fixing, the note's measures are no better than `Indicative` meanwhile, its result keeps
  its inputs' quality, and a Live result expires when the awaited fixing falls due. The
  desk demo builds both its discount and SOFR curves Live.

**Live calibration, where it differs from the proposal.** A Live runtime fits a calibrated
group from its set's observations into each tick snapshot's calibration section, on the
group's trigger. The capture is held in memory and not written to `CurveStore` (finding 6).

- Before, a tick fitted its capture twice, once to check it and once in the worker, at 35 to
  44 ms each, and hashed the 2.5 MB capture again for each bond. Now a fit runs off the
  actor loop, once for each build, and every tick shares the capture as one section holding
  its digest, its checks and its fit. Snapshot schema 5 hashes the capture by that digest.
- Ticks price on the last fit while the next one runs, so a tick waits on no fit. A fit for a
  selection read since is dropped, and its group fits again.
- A snapshot prices on a capture fitted earlier on its UTC date. A product or risk operation
  still replays one only at its own instant, so replay stays exact.
- A runtime fits every calibrated group that defines one of its configured curves, each
  with its own capture (since Phase 7; before, the first by group ID alone), and every group
  beneath it. A group's `depends_on` names the groups whose curves its own read. Linked groups
  are built in one job and land together, so an FX tick fits the EUR curve under USD
  collateral again and leaves the USD and EUR captures alone.
- A runtime fits until it outlives its settlement date, as its native groups build on the
  date read until then. Once it outlives that date, its calibrated groups fail with that
  reason and its native groups build on the settlement date.
- A failed fit leaves the group without curves, as a failed native build does, not on its
  last good fit. Systems that keep a last good curve price on values the rules refused.
- Real-time systems commonly pair a background refit with a fast Jacobian update between
  fits. That update is deferred: it would price on curves no capture replays.
- A fit reads the published fixings its instruments observe by its date (since Phase 7). An
  `immediate` or `throttled` group is fitted again when a rate it projected falls due, and
  within a minute of a late one being held. Other groups read what is held at their next build.
  Under `ForecastUntilHeld` a late rate leaves the curves `Indicative` instead of failing them.
- The fit is timed as `convex_curve_build_seconds{path="live_fit"}`, and each tick records
  its capture's age as `convex_live_capture_age_seconds`.

The showcase and desk demo keep their direct-node curves until the fourth PR.

**Calendars as data, where they differ from the proposal.** Phase 6 is five PRs (decided
8 December 2026). The first sends calendar changes through approval. The second stores
holiday tables and names calendars by id.

- A calendar is compiled rules or a stored table: weekend days and the holidays on working
  days, complete over its coverage, at most 4,096. The proposal's `fallback` to compiled
  rules past a table's last listed date is dropped: such a table is two calendars in one
  record, and a vendor table already projects its later years.
- A rate index and a rates leg name their calendar by id and read the version in force at
  the cutoff, effective at `as_of` and known by `known_at`. A revision reaches every index
  and convention from its effective start, with none of them revised. A Live runtime reads
  it at its next selection read; a frozen set at its frozen cutoff.
- A bond still pins its calendar's exact version and code, and refuses a stored table until
  the third PR. An FRN's index naming the bond's own calendar reads the version the bond
  pins, so the two cannot read different revisions.
- A calendar is revised, never ended. A write that ends a version, or a revision covering
  fewer dates than the version it replaces, is refused at commit; otherwise one write would
  fail every dependent at valuation after its own check passed. A calendar named by id must
  be in force at the start of the record naming it.
- Indices and conventions stored with an exact pin keep it, decode and price as before; a
  new write in that form is refused.
- A curve's lineage records each calendar its build read. A build reads one revision of
  each, and its overrides and calendars together are at most 253.
- Snapshot schema 6 writes each calendar once, by id and version, and each bond names its
  calendars by pin. Schemas 1–5 were later removed: a snapshot under any other schema is
  refused, and restore rebuilds a checkpoint's snapshot to its id or not at all. Schema 7
  later replaced the one calibration capture with a list. A Live snapshot's identity bound
  rises to 130 MiB, and to 146 MiB with schema 7: 4,096 notes with two calendars each of
  their own write 128.1 MiB, and one table of 4,096 holidays that every note reads is
  written once.

**The MCP tools, where they differ from the proposal.** Phase 6's fifth PR builds them (§5.3).

- They are served over stdio only, under the identity of the token the process starts with.
- `curve_definition` reads through a new route, `GET /api/v1/reference/masters/record`, which
  returns one master record by key, current or at a version.
- `propose_override` calls a new route that only proposes. It refuses a target whose open
  proposal could still be approved: one not lapsed, whose override has not expired, and made
  against the version in force.
- `If-Match` names the override in force, so it is absent for one that has expired.
- Under local development, any caller approves a proposal; only its age is checked.
- The default rule refuses a service approving its own proposal as self-approval before it is
  refused as not human.

**Golden test (Phase 2).** The fixtures are every stored-recipe fixture: the six
showcase curves (taken from `tools/core_snapshot_workflow.py`), the recipes in
`crates/convex-engine/tests/curve_recipe_replay.rs`, and the `curve_snapshot_replay`
example. The files in `tests/fixtures/curves/*.json` are product-calibration cases,
not recipes. Their golden test belongs with calibrated definitions: build the
`LibraryInputs.calibration` from definitions plus values, compare it with each case's
inputs, and rerun `CalibrationReplay`. For each stored-recipe fixture:

1. Write one `CurveValue` or `Deposit`/`Fra` observable per node, plus a definition
   whose version label equals the fixture's `key.version`.
2. Build the instance with the values from the fixture.
3. Assert that the canonical `recipe` JSON is byte-equal to the fixture's, and that
   every `build_curve_set` query (DF, zero, forward on the fixture pillars and
   midpoints) is equal.

The comparison covers the `recipe` payload only. The envelope's `input_versions`
differ by design, and no recipe-level digest exists today; the snapshot section
digests (`crates/convex-ports/src/snapshot.rs:87-98`) cover whole sections.

Each fixture is parsed into `CurveRecipe` and re-serialized before the comparison,
because the fixtures spell the same pillar as `0` and as `0.0`. A direct
discount-factor or survival definition declares its origin value (`P(0)=1`,
`Q(0)=1`), which is not market data.

Two rules make the comparison exact:

- **Exact decimal to binary64.** The decimal's exact string is parsed by the
  correctly rounded `str::parse::<f64>`, not by `Decimal::to_f64`. That is the same
  rounding as `serde_json` with `float_roundtrip`.
- **Units are never converted in the builder.** A node takes its observable's unit,
  so the fixtures' mix of `PercentRate` and `DecimalRate` survives unchanged.

**Phase order.** Sets arrive in Phase 4, but the Phase 2 builder takes "a set version".
The builder therefore takes a `ResolvedObservations` input that records where it came
from: `Set { id, business_date, version }`, `LiveSnapshot`, or `Supplied` (tests).
Phase 4 wires the set in.

### 5.3 Module layout per phase

| Phase | Extends | New | Docs |
|---|---|---|---|
| 1. Keys and bindings | `reference_master.rs`: kinds, links, the FRN index pin, the convention rates family. `quote_event.rs`: §5.4. `market_ingestion.rs`: observable keys, crossed-rate check. `market.rs`: the receipt clock, shared with the new observations route. `reference.rs`: `OwnRoute` arms. `access/policy.rs` and `access/http.rs`: `ResourceKind::Observable` and the `market_data_key` scan. `engine/lib.rs`: observable admission. `tools/market_data_adapter.py`, `tools/market_data_stream.py` and their tests: the `observation` kind and `observations` subscription. `deploy/showcase/seed.json`, `deploy/desk/seed.py`: first keys and bindings. `master_conformance.rs` and the two adapter wrappers. | `convex-ports/src/market_data_keys.rs`: `MarketDataKey`, `ObservableDefinition`, `ObservableKind`, `ObservableSchedule`, `SourceBinding`, `QuoteSides`. `convex-server/src/observations.rs`: binding-checked `POST /api/v1/market/observations` and `GET /api/v1/market/observations?market_data_key=…`. | `docs/MARKET-DATA-KEYS.md` |
| 2. Curve definitions and instances | `reference_master.rs`: kinds and link checks. `engine/lib.rs`: curve admission. `engine/snapshot.rs` and `curve_resolution.rs`: a snapshot requires the stored dependencies its records hold (§4.9). Phase 2 placed this in the assembler, not in compile: a compiled closure made Live read each dependency at its latest revision instead of the one its dependant names. `access/http.rs`: large reference documents count up to 65,536 distinct identities. `admin/src/pages/CurvesPage.tsx`: definitions, read-only. | `convex-ports/src/curve_definition.rs`: `CurveDefinition`, `CurveGroupDefinition`, `CurveForm`, `NodeDefinition`, `NodeDateRule`, `ClashPolicy`. A node's side is the existing `ObservationSide`. `convex-engine/src/curve_instances.rs`, with `construction`, `dates` and `calibrated` submodules. `convex-engine/tests/curve_instances.rs` (golden). | `docs/CURVE-DEFINITIONS.md` |
| 3. Overrides and approval | `convex-ports/src/limits.rs`: `LimitProposal` is kept, and its two-subject rule becomes the limits row of `ApprovalPolicy`. `convex-server/src/limits.rs`: handlers call the generic flow over the existing `LimitProposal` record, routes unchanged. `desk_levels.rs` and `market.rs`: a mark is a `BondLevel` override, and the in-memory `desk_marks` map goes. `quote_event.rs`: `QuoteInput` gains `source`, `quality`, `override_id`. `engine/snapshot.rs`: overrides applied at assembly. `access/policy.rs`: `Role` moves to ports, plus new actions. | `convex-ports/src/market_override.rs`: `MarketOverride`, `OverrideTarget`, `OverrideReason`. `convex-ports/src/approval.rs`: `ApprovalPolicyDefinition`, `ApprovalScope`, `ProposalDefinition`, `ProposalClosure`. `convex-ports/src/access.rs`: `Role`. `convex-server/src/approvals.rs`: generic propose, approve, withdraw. `convex-ports/src/market_data_set.rs`: the `MarketDataSetDefinition` template (`SetPurpose`, `CutoffRule`, `KeySelector`), whose DeskClose cutoff sets a mark's expiry. | `docs/MARKET-OVERRIDES.md` |
| 4. Market data sets | `convex-ports/src/book_close.rs`: `BookCloseDefinition` gains `market_data_set: SetPin` (no second close record). `convex-server/src/book_close.rs`: pins the close set. `storage.rs`: the image store trait. | `convex-ports/src/market_data_set.rs`: `MarketDataSet`, `SetState`, `FrozenValue`. `convex-ext-redb/src/market_data_set_store.rs`: table `market_data_set_images_v1`. `convex-engine/src/market_data_sets.rs`: freeze and resolve. `convex-server/src/market_data_sets.rs`: routes. | `docs/MARKET-DATA-SETS.md` |
| 5. Rules and live rebuild | `market_ingestion.rs`: rules and quarantine. `runtime/actor.rs`: triggers on the existing tick and deadline loop, with no new scheduler. `runtime/worker.rs`. `curve_group`: trigger and failure policy. `convex-feed-sim.rs`: streams observations instead of curves. `CurveGroupDefinition` gains `rebuild`, typed per decision 12. | `convex-ports/src/market_data_rules.rs`: `ValidationRule`, `RuleSelector`, `FallbackPolicy`, `FallbackExhaustion`, `CalibrationFailurePolicy`. | `docs/MARKET-DATA-RULES.md` |
| 6. Calendars and admin | `CalendarDefinition`: `rules: CalendarRules::{Compiled{code, rule_version}, Holidays{weekend_days, holidays}}` (no `fallback`; see "Calendars as data" in §5.2). `optional_valuation.rs` and `floating_valuation.rs`: `holiday_table` builds a `CalendarInput` from either. Admin: `CurvesPage` and `ReferencePage`. | Admin pages: definition editor, pillar view, diffs, overrides, quarantine, sets, approvals. | — |
| 7. Library | `SpreadType` (in `convex-core`), `spreads/asw/*`, the curve roles | Each item has its own design note | — |

**MCP.** `convex-mcp` gains an optional `server-tools` feature, an HTTP client to the
server's `/api/v1` routes, over stdio only, with these tools:

- `curve_definition`, through `GET /api/v1/reference/masters/record`, a read by key added
  with it
- `active_overrides`
- `market_data_set`
- `propose_override`

There is no approve tool, and the server enforces the rule even without one:

- **No one-step commit.** `propose_override` calls `POST /api/v1/market/overrides/propose`,
  added with it, which always opens a proposal, even under local development and under a
  policy that would commit at once (decisions 7 and 8). `PUT /market/overrides` commits at
  once in both.
- **Approval needs a human by default.** The default override and set rules need a `Human`
  approver, and the server refuses a `Service` grant's approval under them. Whether the MCP's
  subject is a service is the operator's grant, not its token, and a stored policy may say
  `any`.
- **Under local development any caller approves,** since requests carry no identity there; a
  proposal opened there could otherwise never be approved.

### 5.4 Adapter record kinds: JSON schemas

**Envelope.** The adapter record envelope stays `schema_version` 1 and gains the kind
`observation`. Its payload is one complete `QuoteEvent` with `schema_version` 2.

- The adapter forwards the event unchanged to `POST /api/v1/market/observations`, in
  batches of up to 256. Phase 1 gave observations their own route rather than sharing
  `/market/quotes`, which feeds only the Live runtime's plan keys and needs a Live
  runtime.
- It converts no unit or date and allocates no sequence. That keeps the existing
  adapter rules.

```json
{
  "$schema": "https://json-schema.org/draft/2020-12/schema",
  "$id": "convex:market-data-record:observation:1",
  "type": "object",
  "additionalProperties": false,
  "required": ["schema_version", "kind", "payload"],
  "properties": {
    "schema_version": { "const": 1 },
    "kind": { "const": "observation" },
    "payload": { "$ref": "#/$defs/quote_event_2" }
  },
  "$defs": {
    "token": { "type": "string", "pattern": "^[A-Za-z0-9][A-Za-z0-9_.:/-]*$", "maxLength": 128 },
    "decimal": { "type": "string", "pattern": "^-?(0|[1-9][0-9]*)(\\.[0-9]+)?$", "maxLength": 64 },
    "quote_event_2": {
      "type": "object",
      "additionalProperties": false,
      "required": ["schema_version", "key", "binding_version", "session", "sequence",
                   "source_time_ms", "receive_time_ms", "quality", "entitled",
                   "entitlement_tags", "event"],
      "properties": {
        "schema_version": { "const": 2 },
        "key": {
          "type": "object",
          "additionalProperties": false,
          "required": ["market_data_key", "source"],
          "properties": {
            "market_data_key": { "$ref": "#/$defs/token" },
            "source": { "$ref": "#/$defs/token" }
          }
        },
        "binding_version": { "type": "integer", "minimum": 1 },
        "session": { "type": "string", "minLength": 1, "maxLength": 128 },
        "sequence": { "type": "integer", "minimum": 0 },
        "source_time_ms": { "type": "integer", "minimum": 0 },
        "receive_time_ms": { "type": "integer", "minimum": 0,
                             "description": "Replaced by the server's receipt time" },
        "quality": { "enum": ["live", "delayed", "indicative", "manual"] },
        "entitled": { "type": "boolean" },
        "entitlement_tags": { "type": "array", "maxItems": 16, "items": { "$ref": "#/$defs/token" } },
        "evidence_reference": { "type": ["string", "null"], "maxLength": 512 },
        "event": { "$ref": "#/$defs/event" }
      }
    },
    "event": {
      "oneOf": [
        { "type": "object", "additionalProperties": false, "required": ["kind", "fields"],
          "properties": { "kind": { "enum": ["image", "delta"] },
                          "fields": { "type": "array", "minItems": 1, "maxItems": 3,
                                      "items": { "$ref": "#/$defs/change" } } } },
        { "type": "object", "additionalProperties": false, "required": ["kind"],
          "properties": { "kind": { "enum": ["reset", "heartbeat", "gap", "closed"] } } },
        { "type": "object", "additionalProperties": false, "required": ["kind", "code"],
          "properties": { "kind": { "const": "error" }, "code": { "$ref": "#/$defs/token" } } }
      ]
    },
    "change": {
      "type": "object",
      "additionalProperties": false,
      "required": ["field", "update"],
      "properties": {
        "field": { "enum": ["bid", "ask", "mid"] },
        "update": {
          "oneOf": [
            { "type": "object", "additionalProperties": false, "required": ["action"],
              "properties": { "action": { "enum": ["unchanged", "clear"] } } },
            { "type": "object", "additionalProperties": false, "required": ["action", "value"],
              "properties": { "action": { "const": "set" },
                              "value": { "type": "object", "additionalProperties": false,
                                         "required": ["value", "unit"],
                                         "properties": { "value": { "$ref": "#/$defs/decimal" },
                                                         "unit": { "enum": [
                                                           "decimal_rate", "percent_rate", "spread_basis_points",
                                                           "future_price100_minus_rate", "upfront_fraction",
                                                           "forward_points", "exchange_rate",
                                                           "discount_factor", "survival_probability",
                                                           "price_per100", "yield_decimal"] } } } } }
          ]
        }
      }
    }
  }
}
```

**Server-side rules beyond the schema:**

1. **The schema version decides the key family.** Schema 1 requires an instrument key and the bond fields. Schema 2 requires a `market_data_key` key, `binding_version`, and the side fields `bid`, `ask` and `mid`. `binding_version` is an `Option` that is never serialized when absent, so schema-1 bytes are unchanged.
2. **The unit is checked against the definition.** A value's unit must equal the `ObservableDefinition.unit` at the source time.
3. **Crossed sides are refused.** Bid above ask is `Invalid`.
4. **`QuoteEvent` becomes generic over its key** (`QuoteSubject`), defaulting to the bond `QuoteKey`, with the field family as the key's associated type. Schema 2 is `QuoteEvent<ObservationKey>` with `bid`, `ask` and `mid` sides. Phase 1 chose this over an enum `QuoteKey`, which would have touched 97 call sites on the bond path; schema-1 bytes are unchanged and a test pins them.
5. **Sequencing is unchanged.**
   - Frame duplicates and gaps are handled by the stream adapter, as documented.
   - Per-key duplicates and out-of-order events are handled by the assembler: `Duplicate` and `OutOfOrder` leave state unchanged.

**Stream subscription addition.** `schema_version` stays 1. An old adapter refuses the
unknown key:

```json
{
  "type": "object",
  "properties": {
    "observations": {
      "type": "array", "maxItems": 4096, "uniqueItems": true,
      "items": { "type": "object", "additionalProperties": false,
                 "required": ["market_data_key", "source"],
                 "properties": { "market_data_key": { "$ref": "#/$defs/token" },
                                 "source": { "$ref": "#/$defs/token" } } }
    }
  }
}
```

An `image` frame must cover every subscribed (key, source) pair.

**Session start.** The assembler adopts a new session only through a `reset` at
sequence 0. An image on an unknown session is a gap
(`crates/convex-engine/src/market_ingestion.rs:279-325`). So:

- The first image frame of each stream session (at connect, and after every
  reconnect) carries, for each pair, a `reset` record followed by an `image` record.
- Later image frames carry one `image` per pair.
- The connector writes those events. The adapter forwards them and creates none.

**Acknowledgement.** `/market/observations` acknowledges with 202, not the 204 that the
curve and fixing routes return. The adapter treats 202 as confirmed for observation
records only.

### 5.5 Where the brief would create a parallel system, and what to do instead

| Brief | Existing owner | Instead |
|---|---|---|
| `HolidayCalendar` records | `CalendarDefinition` kind; `CalendarInput { pin, holidays, weekend_days }` in the library | Extend `CalendarDefinition` with `CalendarRules`. Rate indices and rates legs reach data-driven holidays by naming the calendar by id; a bond's existing pin reaches them once its valuation reads a stored table. |
| `BondLevel` observations on a new wire | Bond `QuoteEvent` schema 1 keyed by instrument and source | A `BondLevel` observable is a key over the existing bond quote. It reads `MidPrice`, `MidYield` or `MidSpread` from `QuoteKey::Instrument`. Bonds get no second stream. |
| A third `QuoteUnit` | Ports `QuoteUnit` (4 bond units); curves `QuoteUnit` (12, unreachable from ports) | Extend the ports enum with rate units. Map ports to curves in one engine function, tested for totality. |
| `ObservableKind::Fixing` values | `FixingRepository` (`PublishedFixing`, immutable revisions, `select_fixing_at`) | A `Fixing` observable names a `FixingKey` (index, source). Values stay in the fixing repository, and a set pins fixing versions. No second fixing store. |
| `SourceBinding` provider identity | `IdentifierMapping` (`ExternalIdentifier` → instrument, futures or entity) | Reuse the `ExternalIdentifier` type in the binding. Don't add an observable target to `IdentifierMapping`, since the brief puts the ticker only in the binding. A connector reads bindings by source through `list_masters`. |
| `MarketOverride` | `PolicyOverride` (freshness only, configuration document) | Keep both. Copy `PolicyOverride`'s shape for actor, reason, approval and expiry, with `ReferenceProvenance`. Freshness exceptions stay where they are. |
| `ApprovalPolicy` and proposals | Limit proposals | One approval flow (`convex-server/src/approvals.rs`) over two record shapes: the existing `LimitProposal` and the generic `Proposal { target }`. Limits move onto the policy, not onto a new record, so their tests are unchanged (decision 9). |
| Frozen set values | Snapshot store (at most 256 instruments, 64 curves); calibration capture | A set's frozen image holds keyed values. A snapshot assembled from a set pins the set version and holds only what valuation needs. The image store is the one new store: a set does not fit the snapshot bounds, and per-key masters break the reference caps (question 3). |
| Rebuild triggers (`OnInput`, `Throttled`, `Timer`, `OnDemand`) | `convex_ports::config::UpdateFrequency` already has `Immediate`, `Throttled{interval}`, `Interval{interval}`, `OnDemand`, `EndOfDay{time}` and `Scheduled{cron}` (`crates/convex-ports/src/config.rs:10-45`). The `CalculationGraph` validates it (`crates/convex-engine/src/calc_graph.rs:1740-1760`), but no non-test code schedules from it. Separately, the actor runs a tick, conflation and `set_deadline` loop. | One trigger type, no second enum. `UpdateFrequency` accepts unknown fields and holds cron and time as strings, so reusing it as-is breaks types-not-strings (decision 12). Triggers run in the actor's existing loop. |
| Validation rules | Assembler checks (crossed bid/ask, staleness), `QuoteRequirement.max_age_ms`, `PolicyOverride.max_age_ms` | A rule parameterises those checks per selector. For example, a stale-age rule replaces Live's fixed one-day `stale_after_ms`. |
| Desk marks as overrides | In-memory `desk_marks` map | Remove the map. Marks are overrides, and `GET /market/levels` reads them. |
| Curve definitions in a new vocabulary | Library `CurveRecipe` fields | The definition carries those fields as library JSON (§5.1). The builder emits `CurveRecipe` or a calibration capture. |

### 5.6 Bounds

Each bound is checked where data enters and registered in `tools/assurance` with its
failure contract.

| Collection | Brief | Proposed | Why |
|---|---|---|---|
| Nodes per curve definition | 1,024 | **1,024**, with ≤ 128 helpers for calibrated modes | The library's node and helper limits |
| Curves per group | 256 | **64** | A group must fit one snapshot (64 curves, 4,096 pillars in total) and one calibration graph (64 recipes) |
| Nodes per group | — | **4,096** | Snapshot pillar total |
| Keys per set | 65,536 | **16,384** | A frozen value is about 350 B of JSON (key, source, decimal, quality, times, binding, override), so 65,536 keys is about 22 MiB, above the 16 MiB record ceiling. 16,384 keys is about 5.5 MiB. Live holds 4,096 instruments plus observables, and the assembler cap of 10,000 keys rises with this. |
| Active overrides per set | 4,096 | 4,096 | |
| Overrides consumed by one curve instance | — | **253** | `input_versions` holds 256, less the definition, the group and the set |
| Rules per selector | 64 | 64 | |
| Fallback chain | 8 | 8; bindings per key ≤ 8 | |
| Observation subscription | — | 4,096 pairs | Same order as the Live instrument cap |
| Holidays per calendar | — | 4,096 | Library `CalendarInput` limit |
| Durable desk mark batch | — | 256 | Existing desk batch and command limit |

**Arithmetic behind the durable-mark decision.** The demo has 16 desk bonds re-marked
each second, in one batch per second.

- **Versions.** One override version per bond per mark is 16 versions a second. The
  1,000,000 version cap is reached in 62,500 s, about 17.4 hours.
- **Commits.** One command per second is 82,800 commits in 23 hours, against a lifetime
  cap of 100,000. The second day fails on that too.
- **Shared impact.** Either cap refuses every later reference write: bonds, books,
  limits and closes.
- **Latency.** Each mark also gains an fsync. The reference transaction stage measured
  15–23 ms in a debug build.

### 5.7 Roles and permissions per operation

| Operation | Action | Default roles | Approval (four-eyes switchable per kind and scope) |
|---|---|---|---|
| Write observables, bindings, curve definitions and groups, calendars, conventions | `ReferenceWrite` | ReferenceWriter | Proposer ReferenceWriter, approver ReferenceWriter |
| Publish observations | `CurveWrite` with Market scope (existing) | ReferenceWriter | — |
| Propose a Live or DeskClose override, or a desk mark | `OverrideWrite` (new; `LevelWrite` stays for `POST /market/levels`) | Trader | Approver Trader; four-eyes off by default for desk marks |
| Propose a Control override | `OverrideWrite` | Controller (new) | Approver Controller |
| Open, freeze or copy a DeskClose set | `SetWrite` (new) | Trader | — |
| Sign off a DeskClose set | `Approve` (new) | as the policy names | Trader approver |
| Open, freeze, sign off or correct a Control set | `SetWrite` / `Approve` | Controller | A desk role can never sign off. A grant may not hold both Trader and Controller. |
| Release or reject a quarantined value | `QuarantineDecide` (new) | Trader for desk sets, Controller for Control | — |
| Change an approval policy | `ConfigurationWrite` (existing) | Operator | Always four-eyes |
| Any approval | `Approve` | as the policy names | Approver identity is a policy field: `Human` by default, `Any` for limits. The approver differs from the proposer when distinct subjects is on. |

Limits keep `LimitWrite` with RiskManager as both roles, distinct subjects on under
required access, no maximum open time, and one-step commits under local development.
Their behaviour and tests are unchanged.

## 6. Open questions

**1. Should `MarketDataKey` naming be free-form, or a structured grammar validated by
kind?**

Structured. The key text must equal the canonical rendering of its definition's
identity: kind, subject, schedule and an optional declared qualifier.

- Commit refuses a key that does not render from its own fields.
- That enforces one key per observable: two definitions of the same observable collide
  on the key.
- Keys stay readable, and a curve tool can generate them from tenor and index, as the
  brief's decision table describes.

The convention is not part of the key. A non-standard convention on the same index and
schedule needs a qualifier.

**2. Do built curves live only in `CurveStore`, or does a frozen set also hold them for
faster replay?**

Only their owners. A frozen set pins instance versions and never copies a curve.

- **Native instances** are written to `CurveStore` with `input_versions` naming the
  definition, set and overrides. Replay reads them with the exact-version `get_recipe`.
- **Calibrated instances** go into the frozen set's snapshot as the calibration capture.
  Replay re-fits and compares diagnostics, which is stronger than reading a stored fit.
- **Live instances** stay in memory. Writing them to `CurveStore` fills it in hours
  (finding 6), and stored copies make replay no faster than rebuilding from the
  recipe, which is setup work.

**3. Is a frozen set one record, or one record per key?**

Neither, in the reference master:

- **One record per key** needs 256 commands for 65,536 keys, so the freeze is not
  atomic. Each full freeze also adds 65,536 history rows, so the 1,000,000 version cap
  is reached after 15 freezes.
- **One record** would be about 22 MiB at 65,536 keys. That is above the 8 MiB request
  limit and the 16 MiB record ceiling, and redb writes it four times in one transaction
  (current, history, command, receipt).

Instead:

- **A small master record per set and business date** (`MarketDataSet`) carries the
  state, the image digest, counts, sign-off and the corrected-from link.
- **The values are one immutable, content-addressed image** in
  `market_data_set_images_v1`, at most 16 MiB and 16,384 keys. It is written before the
  master state changes to Frozen.
- **A retry is safe.** An identical image is accepted, and a different image under the
  same digest cannot exist.
- **Orphans are harmless and prunable.** An image whose master commit failed is pinned
  by nothing. Pruning deletes only an unpinned image older than a grace period longer
  than the freeze request's deadline, so it never deletes an image whose master commit
  is still in flight.

**4. Who approves a control-set override: a role in Convex, or an external sign-off
recorded by reference?**

A Convex role (`Controller`), under the Control scope's approval policy, with the
external sign-off kept as an optional `evidence_reference`.

Only an approval made in Convex can be checked. The checks that matter are distinct
subjects, the controller's independence from desk roles (the grant rule in §5.7), the
Human identity kind, and expiry. An external reference alone would be recorded, not
enforced.

**5. Do scenario and stress sets belong here, or with the existing scenario code?**

With the existing code:

- The server has none: the stress routes are retired, and the engine refuses any
  `ValuationScenario` but `Base` (`crates/convex-engine/src/context.rs:19-29`).
- The library owns scenario moves: `ScenarioBump`, the portfolio stress scenarios, and
  `BookScenarioInput` moves over one snapshot.

`SetPurpose::Scenario` stays in the enum so configuration can name it. Freezing or
pricing a Scenario set is refused with `Unsupported` until a scenario design reuses
those moves. A `CurveShift` override is not a second scenario engine: it applies to
Live, DeskClose or Control sets only.

## 7. Decisions (approved 2 December 2026)

The owner approved every recommendation below on 2 December 2026, after an independent
review. That review amended five of them and made one definite. Each change is marked
**Amended**. Phase 1 starts only when the owner says so.

1. **Durable desk marks.** This reverses the level-as-quote decision.
   - A mark is a `BondLevel` override, one record per (set, bond).
   - `POST /market/levels` keeps its contract and commits one command per request.
   - The demo feed stops re-marking every tick: a mark moves only when a trader moves
     it.
   - **Amended: retention covers commits as well as versions.** The reference master
     gains a retention pass for `MarketOverride` history that no frozen set, close or
     open proposal pins. It must also prune the retained commands and receipts of
     override-only commands older than the retention period.
     - Mark history alone would hit the 1,000,000-version cap.
     - One command per mark request would hit the lifetime cap of 100,000 commits.
     - The idempotency window for those commands shrinks to the retention period.
   - **Amended: a mark's required expiry comes from configuration, not the request.**
     A mark expires at the end of its business date, from the cutoff rule of the
     desk's DeskClose set definition. The POST body is unchanged and carries none. The
     `MarketDataSetDefinition` template therefore arrives in Phase 3, ahead of the
     dated sets in Phase 4 (§5.3).
   - **Four-eyes is off by default for marks.** Turning it on for the desk-mark scope
     makes `POST /market/levels` answer 202 with the open proposal instead of applying
     it.
2. **Financial vocabulary in ports.** It is carried as library JSON, which the engine
   decodes strictly at commit and at build. Nothing moves into `convex-core`.
   - **Amended: no pure-crate change before Phase 7.** The brief adds the inflation role
     and the yield-yield spread types only after Phases 1–4, and a `SpreadType` variant
     reaches the Java enum, the Excel forms, FFI dispatch and the mark parser. So the
     values the library cannot name yet are declared one layer up, as pending variants
     with the same wire form the library variant will later use:
     - **Ports, Phase 1:** a `BondLevel` spread measure is an untagged `LevelSpread`.
       It is either `Library(SpreadType)`, or one of the pending names
       `AssetSwapYieldYield` and `CrossCurrencyAssetSwapYieldYield`.
     - **Engine admission, Phase 2:** a definition's role decodes as `Library(CurveRole)`
       or a pending `Inflation { index_id }`, serialized as `{"kind": "Inflation", …}`.
     - **Phase 7 added the library variants** and deleted their pending twins. Stored
       bytes did not change.
     - **Until then**, each pending value was accepted at commit and refused at build or
       valuation with `Unsupported`.
   - **Amended: two writers bypass engine admission, and must not.**
     - The seed importer `convex-core-inputs` commits straight to the repository
       (`crates/convex-server/src/bin/convex-core-inputs.rs:89`). It moves onto the
       engine's admission call.
     - The offline import library in `convex-ext-file`
       (`crates/convex-ext-file/src/reference_import.rs:220`) cannot depend on the
       engine. Its definitions get the ports link checks only. Any financial error then
       fails at build, and `docs/CURVE-DEFINITIONS.md` says so.
3. **The convention master gains a rates family.**
   - **Amended: it is typed in ports, not library JSON.** The library has no dateless
     leg convention: `LegTerms` carries a dated schedule and notionals
     (`crates/convex-rates/src/terms.rs:96-112`).
   - `ConventionDefinition.settings` becomes `ConventionSettings::{Bond(BondConvention),
     Rates(RatesConvention)}`.
   - `RatesConvention` is built from `convex-core` types that ports can already name:
     - for each leg: frequency, day count, business-day rule, a calendar `ReferencePin`,
       payment lag, end of month, and stub rule;
     - for a floating leg, a `ReferencePin` to the existing `RateIndexDefinition`, whose
       `FloatingConventions` already holds lookback, shift, lockout, fixing offset and
       projection day count (`crates/convex-ports/src/reference_master.rs:264-357`).
   - The engine builds `LegTerms` from the convention plus the observable's dates. The
     existing bond convention is unchanged.
4. **One new store for frozen set images.** Keys per set are capped at 16,384 (question
   3).
5. **`CurveValue` is added as an observable kind.**
   - **Amended: model-time pillars and a declared origin.** Every showcase pillar is
     `Tenor` in model years (0 and 50 on Act365Fixed), not a date. Each direct
     discount-factor or survival curve starts with the definitional `P(0)=1` or
     `Q(0)=1`.
     - `ObservableSchedule` gains `ModelTime { years: ExactDecimal }`, for `CurveValue`
       only.
     - `NodeDateRule` gains `ModelTime`, which places the pillar at
       `CurvePoint::Tenor`.
     - A definition may declare its origin value, which is checked to equal what the
       representation requires. The origin is never market data.
   - **Amended: the golden test compares canonical forms.** It parses each fixture into
     `CurveRecipe` and re-serializes it before comparing. The fixtures spell the same
     pillar as `0` and as `0.0`, so their raw text is not canonical.
6. **Curves per group are capped at 64.**
7. **MCP gets an HTTP client.** It is an optional `server-tools` feature on `convex-mcp`,
   using `reqwest` with rustls, which is already in `Cargo.lock`.
   - **Amended: an MCP proposal is never committed in one step.**
     - `propose_override` calls the propose route, which always opens a proposal, even
       under local development. Phase 6 built that route; until then the override route
       committed under local development.
     - One-step commits stay on the direct routes humans use (`POST /market/levels` and
       the override write with four-eyes off), which the MCP client never calls.
8. **`Role` moves to `convex-ports`, and `Controller` is added.** A grant may not hold
   both Trader and Controller.
   - **Amended: the identity rule is per policy, not global.**
     - `ApprovalPolicyDefinition.approver_identity` is `Human` or `Any`. New kinds
       default to `Human`.
     - The limits row is `Any`, so limit approval behaves as today. Limit tests
       authenticate as `Human` (`crates/convex-server/tests/support/access_fixture.rs:152`),
       so either value passes them. `Any` keeps behaviour exactly as it is.
9. **`LimitProposal` is kept**, so the limits tests pass unchanged. One approval flow
   runs over it and the generic `Proposal { target }`.
10. **Amended, now definite: ASW marks price in Phase 3.**
    - `PricingMethod::AssetSwapPar` lands in Phase 3 on the existing
      `ParParAssetSwap::implied_price`. Its only market input is a swap curve
      (`crates/convex-analytics/src/spreads/asw/par_par.rs`), which comes from
      the configured `analytics_curves.swap_curve` through the existing rate-curve
      bridge.
    - It applies to fixed-coupon bonds only.
    - Proceeds ASW has no inverse and waits for Phase 7. **Done in Phase 7**
      (`PricingMethod::AssetSwapProceeds`), which also corrected both spreads: the
      proceeds one left out the bond's coupon, and both counted the whole first coupon
      period.
11. **Intraday Live results stay out of exact replay.** Exact replay is guaranteed for
    frozen sets and captured runs.
12. **Rebuild triggers reuse `UpdateFrequency`, tightened in Phase 5.** Phase 5 adds
    unknown-field refusal and replaces the cron and time strings with types. It
    appears in three files and has no stored wire form to break.

**No new crate is needed.** Every phase extends existing crates: ports, ext-redb,
engine, server, `convex-mcp`, the Python tools and admin. The pure crates gain no
dependency and do not change before Phase 6. Phase 6 changes the calendar input;
Phase 7 is the library work.
