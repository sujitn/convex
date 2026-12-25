# Reference master contract

The authoritative `ReferenceRepository` retains instrument terms, entity attributes,
identifier assertions, calendar definitions and convention packs. Memory and redb
implement the same port. Domain validation and history selection live in
`convex-ports`; file decoding belongs to `convex-ext-file`; the engine resolves
resources before calling the existing pure bond analytics. No vendor SDK,
database handle or application clock enters a pricing formula.

## Identity and history

Internal instrument/entity IDs remain stable when a provider changes its symbol.
`ExternalIdentifier` supports ISIN, CUSIP, LEI and a provider value with an explicit
`SourceId` namespace. Values are bounded, case sensitive opaque identifiers.
Format, check digits, licensing and provider certification are separate work.

Every bond and master resource has immutable positive versions and an exact UTC
`recorded_at`. Its economic interval is half open: `[from, until)`. A historical
`ReferenceLookup` supplies both `as_of` and `known_at`. Later-recorded corrections
cannot appear before their information cutoff; no repository substitutes the
current clock. Exact version reads return the requested retained version.

An identifier mapping is one assertion identified by a `ReferenceDataId`. To
remap, close the old assertion with an expected-version update and create a new
assertion targeting the same internal ID, in one command. A correction replaces
the full assertion interval as known at that time. Outside that corrected interval
the superseded assertion does not reappear. Setting `target: null` withdraws an
assertion. Multiple applicable assertions, including duplicates to the same target,
produce `AmbiguousIdentifier`; there is no arbitrary supplier preference.

`resolve_at` returns the exact mapping version, stable target and target version.
This resolves identity; production valuation additionally uses `for_valuation`,
which resolves and checks the bond's pinned issuer and convention, and the version of its
calendar in force at the cutoff.
Entity parent relationships use exact version pins; missing parents, cycles and
chains beyond 128 entities are rejected.

The existing `resolve`/GET ISIN/CUSIP operations search supplied aliases on current
bond records. They are current projection queries, without historical mapping
semantics. Use `resolve_at` for ingestion, provider mappings and replay. Both
operations use the single `ExternalIdentifier` type; the former identifier type
has been removed.

## Contractual terms and admission

New writes require `BondReferenceData.contractual_terms`. The object supplies an
effective interval, dated/accrual-start date, explicit stub policy and payment lag,
redemption amount, issuer and convention version pins, the id of its calendar, matching
convention settings, and bounded source/evidence provenance. Existing
issue/maturity/first-coupon dates, frequency, face, currency and coupon remain on
the bond record. Redemption is an amount in the same face units as `face_value`;
coupon is a decimal rate. All reference decimals use exact plain decimal strings.

The current service path supports fixed bullets with regular periods or an explicit
short first coupon boundary. It rejects undeclared irregular periods, long first
periods, short last/long stubs, double stubs, nonzero payment lag and unsupported
frequencies. At most 1,200 regular coupon intervals are admitted. Unknown day-count
labels and conflicts with the typed convention fail. No day-count or frequency
fallback is used. The existing builder consumes dated/first coupon dates,
redemption, currency, calendar, business-day adjustment, EOM, settlement lag and
calendar-day ex-coupon settings, and preflights its schedule before lazy generation.

A fixed callable (`FixedCallable`, `is_callable`) is valued only when its
contractual terms carry `call_terms`: `style` (`american`, `european` or
`bermudan`) and `notice_days` (at most 366). The entries of `call_schedule` carry
only a date and price, so the exercise style is never inferred from them. With
`call_terms` present the schedule must be non-empty, strictly increasing, inside
`(dated_date, maturity_date]`, with positive prices; make-whole entries are refused
as unsupported. `call_terms` is optional and omitted when absent, so stored records
without it keep their exact bytes; a callable without it still records but is never
valued.

A floating rate note (`FloatingRate` with `floating_terms`) is valued only when its
contractual terms carry `floating_mechanics`:
- `index` pins an exact `rate_index` master resource;
- `overrides` holds the note's own conventions, each optional.

A note with a cap or floor still records but is never valued, because those need an
option model. A nonzero `payment_lag` (at most 30 business days) is admitted only for
floating rate notes.

A `rate_index` resource declares:
- `index_id`, the identity of its fixings and of projection curve roles;
- currency and kind (`overnight` or `term`);
- the `fixing_source` whose published revisions are read;
- `calendar`, the index calendar's id;
- the administrator's publication rule: `publication_lag_business_days` (at most
  10) on that calendar, at `publication_utc_seconds` after midnight UTC;
- optional `conventions`: lookback, observation shift and lockout for overnight
  indices, or fixing offset and projection day count for term indices.

Each mechanic is taken from the note's `overrides`, then the index's `conventions`,
then the note's own fields: frequency, day count, payment lag and calendar. A value
none of them supplies is refused when the note is valued, and the reason names the
field. Conventions of the other index kind, and a note whose index enum names the
other kind, are invalid. A note and its index each name a calendar by id and read the
version in force at the cutoff, so when they name one calendar they read one revision of
it, as the result lineage records.
`floating_mechanics` is optional and omitted when absent.
Puts, sinking funds and inflation terms remain unsupported.

An `inflation_index` resource declares an index's currency, the `base_period` its levels are
measured from, and `publication_due_day`, the day of the next month by which a month's level is
out (its last day, where the month is shorter). The lag a contract reads the index with, and
whether it interpolates, are the contract's own, so they are in its convention. Each month's
level is an `inflation_index_level` resource of its own:

```json
{"index_id": "US.CPI", "currency": "USD", "base_period": "1982-84=100",
 "publication_due_day": 15,
 "effective": {"from": "2026-01-01T00:00:00Z", "until": null},
 "provenance": {"source": "desk", "evidence_reference": "indices"}}
{"index_id": "US.CPI", "month": {"year": 2026, "month": 9}, "level": "330.000",
 "base_period": "1982-84=100",
 "effective": {"from": "2026-10-14T12:30:00Z", "until": null},
 "provenance": {"source": "statistics-office", "evidence_reference": "release"}}
```

- A level is in effect from its publication, which is after its month has ended, so a read at an
  instant finds the levels out by then. Its index must be held. It is above 0 and at most 10^12.
- A mistyped level is corrected by a new version from the same instant. A read whose `known_at` is
  earlier still finds the first.
- A revision that contracts settle on is a new version, from its own publication. Whoever loads the
  levels leaves out one that contracts ignore.
- A rebasing is a new version of the index, on its new base period, and of each level a curve still
  reads. A curve refuses levels on two base periods.

A `calendar` resource declares an inclusive date coverage and either compiled rules or
a stored table:

```json
{"calendar_id": "USNY", "code": "sifma", "rule_version": "convex-calendar-v2",
 "coverage_from": "1990-01-01", "coverage_until": "2100-12-31",
 "effective": {"from": "2026-01-01T00:00:00Z", "until": null},
 "provenance": {"source": "desk", "evidence_reference": "calendars"}}
{"calendar_id": "USNY-TABLE", "weekend_days": ["saturday", "sunday"],
 "holidays": ["2026-01-01", "2026-01-19"],
 "coverage_from": "2026-01-01", "coverage_until": "2026-12-31", ...}
```

Compiled rules dispatch to the implemented `weekends_only`, `sifma` and `target2`
paths with rule version `convex-calendar-v2`. Bump the rule version when their
semantics change; do not replay an older pin through a changed implementation. A
stored table lists every holiday in its coverage: at most 6 weekend days, in week
order, and at most 4,096 holidays, strictly increasing, inside coverage and on working
days. Custom/joint calendars and certification of the compiled rules remain separate
work.

A calendar is revised, never ended: a new version is open-ended and covers every date
the version it replaces covers. A bond, a rate index and a rates leg name their calendar
by id (`"calendar": "USNY"`) and read the version in force at the cutoff, so a revision
reaches them from its effective start; the calendar must be in force when the record
naming it starts. A bond's calendar may be compiled or a stored table. A build or a
valuation refuses a calendar whose version in force is compiled to rules this build does
not implement. A calibration capture holds a stored table whole, and a compiled
calendar's holidays from 400 days before the build's reference date to 400 days after
the last date the capture reaches. A result records each calendar version it took dates
on, and a book close reads exactly those versions. A calendar change is approved: `ProposalDefinition` holds a calendar as
well as an override or a policy, and an approval policy governs calendars under
`ApprovalScope::ReferenceData`.

Resource IDs, versions, issuer identity, calendar ids, date coverage and convention
settings must agree. Resources must exist, be known by the information cutoff and
be effective at the economic instant. Calendar settings are never inferred from
currency. The service refuses optional, floating, inflation-linked and other
expanded product families until their complete models are implemented. Native
standalone analytics APIs remain available under their own contracts.

This is reference admission, not a production or library certificate. The
[immutable snapshot application](../convex-engine/SNAPSHOTS.md) now captures these
resolved reference values together with exact configuration, quote continuity,
published fixings and supplied curves. Generation-safe graph publication, real
curve calibration/configuration, complete product workflow admission, corporate-action
lifecycles and provider sessions remain separate.

The closed `book` master definition holds a position snapshot owned by an external
book management system: an owning system, positions (resolved instrument, exact
quantity, `face` or `units`, optional pinned instrument version) and an effective
interval whose bounded end retires the book. A book version replaces every earlier one
from its start, so a dated read (`get_master_at`) after a retired version's end finds no
book, and a later snapshot revives it. A book's interval cannot end after the commit that
closes it. At most `MAX_BOOK_POSITIONS` (1,000) rows fit, because the commit stores a
book four times inside one transaction. `ReferenceRepository::list_books` pages current
books by ID; a backend without it returns `Unsupported`. Older binaries reject the new
kind. Conformance: `books_page_in_order_and_version_with_compare_and_set` and
`a_closed_book_version_retires_the_book_from_its_end`. HTTP surface: see the server
README, "Books and portfolios".

Each kind declares how a dated read selects among its versions
(`MasterKind::version_selection`). Books, pricing rules, benchmark sets, observables,
source bindings, curve definitions, curve groups, market data sets, market overrides,
approval policies and market data rules take the newest version started by the instant
(`NewestStarted`): a
version replaces every earlier one from its start, so one with an end date retires the
resource from that end, and one recorded later for a past interval ends every version
after it, so a correction of history restates the current version after it. A rule's or
set's end may be later than its commit; a running Live runtime, which pins rules and sets
with the references, applies it at its next activation whose cutoff is after the end.
Nothing wakes it at the end itself. A rule version that has ended by its commit is checked
only for its bond's identity, so a rule can be ended after its bond is deleted or changed.
An identifier mapping, or a market data set frozen for a date, is the newest version known at
the cutoff, whatever its interval (`NewestKnown`); other kinds take the newest version whose interval holds the instant
(`NewestHolding`). Conformance: `a_bounded_pricing_rule_or_benchmark_set_version_ends_it`
and `a_pricing_rule_can_be_ended_after_its_bond_is_deleted`.

The `observable` and `source_binding` kinds define market data keys and how each source's
quotes of one are read; a convention pack's settings are a bond's, written bare, or a rates
instrument's under `rates`. Their commit checks and wire are in
[MARKET-DATA-KEYS.md](../../docs/MARKET-DATA-KEYS.md). A floating rate note's rate-index
pin is checked at commit to name a stored rate index version. Older binaries reject the
new kinds. Conformance: `observables_and_bindings_link_to_their_resources`.

The `dated_market_data_set` kind is one business date's frozen values of a market data set: a
small record naming an image held outside the master. A desk close set holds its own values,
and a control set copies a stored desk close. Conformance: `a_set_is_frozen_by_date`. See
[MARKET-DATA-SETS.md](../../docs/MARKET-DATA-SETS.md).

The `market_data_rule` kind is keyed by its selector: an observable, a source, both or
neither, stored as `market_data_rule/{key}|{source}` with `*` for a part it leaves out. `*`
is outside the token grammar, so one selector has one rule. A rule naming an observable needs
it defined at commit, with values that arrive as observations. Conformance:
`market_data_rules_select_observed_keys`. See
[MARKET-DATA-RULES.md](../../docs/MARKET-DATA-RULES.md).

The master also defines closed `futures`, `basket` and `cash_universe` master definitions
and a futures mapping target. Exact reciprocal contract/basket revisions,
published factors, actual security versions, calendar coverage and source
availability are checked atomically. Both backends reuse these tables and
immutable history. Run the additional [futures conformance suite](tests/support/futures_conformance.rs)
for another backend. The [futures guide](../../docs/FUTURES-REFERENCE.md) describes
disjoint bond/rate terms, source qualification, cash prerequisites and the
indicative-only advisor. `for_valuation` remains a bond-specific operation;
futures pricing/input resolution remains subsequent work. Older binaries reject
the new master kinds: upgrade all readers before importing them and retain the
isolated backup/restore rollback procedure below.

## Transactions and bounds

`ReferenceCommand` contains an idempotency key, bond `changes` and optional
`master_changes`. Each master change is a full definition and either
`expected_version: null` for a never-used identity or the exact current version.
One command contains 1–256 combined operations. Duplicate aggregate keys fail.
Recording time cannot move backwards within an aggregate. Bond records, master
records, their histories and the original command/receipt commit atomically.

An identical retry returns the original receipt, even after later updates. A changed
payload under the same key conflicts. `UnknownOutcome` requires receipt lookup and
the same key/payload when recovering. No prefix of a failed command is committed.
Memory is volatile; redb uses immediate durable transactions in one local process.

Local adapters permit 100,000 combined bond/master identities, including tombstones,
1,000,000 combined immutable versions and 100,000 command receipts. Identifier
history selection is bounded but scans retained assertions; it is an administration
and replay path, not a measured low-latency lookup. Cache resolved immutable inputs
at the application boundary using the immutable snapshot contract. redb
and file calls are synchronous and should run away from latency-sensitive loops.

## File imports and runnable example

`load_reference_import` strictly decodes a regular file up to 8 MiB:

```json
{
  "schema_version":"2.0",
  "command":{
    "idempotency_key":"entity-001","changes":[],
    "master_changes":[{"expected_version":null,"definition":{
      "kind":"entity","definition":{
        "entity_id":"ENTITY-001","legal_name":"Fictional issuer","parent":null,"country":"GB",
        "effective":{"from":"2000-01-01T00:00:00Z","until":null},
        "provenance":{"source":"file-master","evidence_reference":"fixture/entity-001"}
      }
    }}]
  }
}
```

Use the complete fictional [initial import](../convex-ext-file/tests/fixtures/instrument-master.json)
and [correction](../convex-ext-file/tests/fixtures/instrument-master-correction.json)
for the executable example. Semantic errors identify zero-based rows and fields;
structural decoding errors identify line/column. Unknown/duplicate JSON fields,
missing mandatory data, numeric decimals and bad pins fail. Conflict preflight
reports rows; the backend transaction still performs the definitive version check.
A race can therefore produce a transaction-level conflict. Diagnostics omit raw
provider values. An uncertain commit is never described as an uncommitted import.

Run from the repository root, using a new database path:

```sh
cargo run --locked -p convex-server --example reference_master -- validate crates/convex-ext-file/tests/fixtures/instrument-master.json
cargo run --locked -p convex-server --example reference_master -- import /tmp/reference-example.redb crates/convex-ext-file/tests/fixtures/instrument-master.json 2025-01-01T00:00:00Z
cargo run --locked -p convex-server --example reference_master -- import /tmp/reference-example.redb crates/convex-ext-file/tests/fixtures/instrument-master-correction.json 2026-02-01T00:00:00Z
cargo run --locked -p convex-server --example reference_master -- resolve /tmp/reference-example.redb '{"kind":"provider","namespace":"provider-a","value":"NEW.SYMBOL"}' 2026-01-01T00:00:00Z 2026-02-01T00:00:00Z
cargo run --locked -p convex-server --example reference_master -- version /tmp/reference-example.redb INSTRUMENT-001 1
```

This is an offline example, with caller-supplied recording time. It opens a local
redb database; a misspelled database path can create a new file. Keep imported files
immutable. It starts no server or live feed. The JSON array loader
`load_bond_references` remains a full-term bond loader; use the command importer to
establish resources and mappings atomically.

## HTTP and embedded use

`POST /api/v1/reference/transactions` accepts the command directly. The HTTP
`Idempotency-Key` must equal its body key. The application supplies `recorded_at` and
returns a receipt with both `records` and `master_records`. Existing bond CRUD can
operate after its resources are installed. `POST /api/v1/reference/resolve` accepts
`{"identifier":{...},"lookup":{"as_of":"...","known_at":"..."}}`. A missing
mapping returns 404; ambiguity returns 409 `AMBIGUOUS_IDENTIFIER`. Inline single
and batch pricing also resolve pinned resources before calculation/publication.

Embedded applications call `get_at`, `get_master_at`, `get_master_version`,
`resolve_at` and `for_valuation` on the port. Implement those methods for another
backend and run both [reference](tests/support/reference_conformance.rs) and
[master](tests/support/master_conformance.rs) conformance suites. Exact resource
versions are immutable, so a later commit cannot change an already resolved input.

## Stored data and recovery

The redb repository holds five tables, the three bond tables and
`reference_master_current_v2` and `reference_master_history_v2`. A new repository creates
them together, and a partial table set fails. Records without contractual terms remain inspectable; valuation fails with an
explicit migration error. Previously committed commands can still recover their
original receipts. Supply verified complete terms and resources in a new expected-
version update; no missing schedule or provenance is invented.

Back up the closed database before upgrading. The application schema marker remains
1 for the existing configuration schema. Restoring the pre-upgrade backup into a
new isolated database is the rollback path; an older executable cannot read new
term fields or master commands. Do not erase history or remove tables to downgrade.
The [redb operator guide](../convex-ext-redb/README.md) covers exclusive locking,
offline compaction, integrity checks, logical reconciliation and no-clobber restore.

Portable conformance, migration, actual HTTP/WebSocket, separate-process CLI and
backup/restore tests cover this contract. They do not establish distributed
failover, external convention agreement, entitlement decisions, throughput or
colocation latency.
