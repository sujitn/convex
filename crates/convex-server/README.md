# Convex server configuration

`convex-server` (`crates/convex-server`, binary `convex-server`) is the Convex pricing server: an HTTP and WebSocket service over the library, the engine and local redb storage. This page covers how to run and configure it and what its routes do. The crate is not published to crates.io; build it from this repository.

The [issuer-default workflow](../../tools/ISSUER-EVENTS.md) reuses this server's
reference, curve, fixing, snapshot and result ports for bonds/CDS, risk, hedges
and P&L, including atomic book updates and restart recovery.

The server has an explicit demo profile and a loopback-only historical replay mode, which takes an immutable plan and a canonical quote file. Production is the default profile. It runs the Live runtime of a stored, activated configuration. It starts only with access control configured (policy file and introspection) behind the `proxy` TLS boundary. Otherwise it names the first missing setting and fails before opening storage. Live valuations are display-only; the official durable results are the core-workflow snapshot runs. Demo responses contain demonstration inputs and are not production data. The [runtime guide](../convex-engine/RUNTIME.md) covers replay, readiness, canonical results and joined recovery.

Authentication defaults to required verification. The [access guide](ACCESS.md) documents authenticated replay, exact role/book/data grants, identity/secret rotation, TLS proxy boundaries, quotas and distinct health states. For a local demonstration, run from the repository root:

```sh
mkdir -p data
CONVEX_PROFILE=demo CONVEX_HOST=127.0.0.1 CONVEX_ACCESS_MODE=local_development cargo run --locked -p convex-server
```

To select a TOML file, supply its path after the binary name:

```sh
cargo run --locked -p convex-server -- /path/to/settings.toml
```

For example:

```toml
profile = "demo"
host = "127.0.0.1"
port = 8080
websocket_enabled = true
storage_path = "./data/convex.redb"

[access]
mode = "local_development"
```

## One core book from pricing to P&L

From the repository root, with Python 3.10+ and the repository's Rust toolchain:

```sh
PYTHONDONTWRITEBYTECODE=1 python3 tools/core_workflow.py
```

This command builds the existing server, starts it on a temporary loopback port,
runs the book, stops it, restarts against the same temporary storage, checks an
identical same-snapshot P&L response, and stops it again. It needs no Python
packages, external feed, account or manually started service. Use
`--binary /absolute/path/to/convex-server` to reuse a build, or
`--pnl-output /tmp/core-pnl.json` to retain the complete P&L envelope.

The six trades are a cash bond, stepped/amortizing IRS, seasoned OIS,
single-name CDS, overnight rate future and term rate future. The example selects
complete terms, calendars, history, curves, positions, FX and cash events from
the synthetic causal-book fixture. It sends every financial calculation
through the server: prices; discount, term-projection, overnight-projection,
hazard and recovery risk; a constrained bond/IRS/CDS/futures hedge proposal; and
causal P&L split into market, FX, position and event changes. It also removes a
required discount curve and checks the `missing_input` error.

Output includes the input fingerprint, quantity/reference units, ordered factor
keys, before/after risk, proposed trade quantities and P&L reconciliation
residuals. Futures monetary quote levels and currency present values retain
separate reporting groups. A feasible hedge can retain residual exposure. The
example's eligibility, liquidity limits and zero costs are explicit synthetic
paper assumptions; its proposal does not execute orders or post cash.

### HTTP contract

`POST /api/v1/analytics` accepts the existing
[`LibraryRequest`](../convex/src/library/requests.rs) JSON and returns the
unchanged `convex::library::execute_json` envelope. Product construction, curve
validation/calibration, pricing, risk, hedging and P&L stay in their existing pure
owners. The request carries all of its inputs; this endpoint performs no provider
or repository lookup and saves no calculation state.

Native success is `{"ok":"true","result":...}`. Native calculation or input
failure is `{"ok":"false","error":...}` at HTTP 200; always inspect `ok`.
Transport/authentication failures use HTTP error statuses. The existing HTTP
boundary limits requests to 2 MiB and results to 4 MiB; an oversized result
returns HTTP 413 with `ANALYTICS_RESPONSE_TOO_LARGE`. Work runs on the blocking
pool, and a request is rejected at once when the engine's `max_concurrent_calcs`
limit (default 4, maximum 64 per router) is reached; that returns HTTP 429.
A cancelled request keeps its calculation and access slots until the worker exits.

The default router denies access. An authenticated deployment requires the
`Analyst` calculate role, all four `Reference`, `Market`, `Books`, `Results` data
scopes, and explicit `*` resource grants for instruments, curves, sources and
books. Named-only grants cannot use this endpoint, because a request can touch any
instrument, curve, source or book; per-operation entitlement discovery is not implemented. Current grants are
checked before dispatch and again before returning the result. Existing origin,
identity and request quotas also apply. Only the isolated demo command selects
`local_development` access.

The managed replay runtime still covers fixed-bullet bonds only, and the production
profile runs only a stored, activated configuration behind required access. The
example uses rate futures; delivery-basket and cheapest-to-deliver operations are
available through the same endpoint. Not yet covered: live provider feeds,
distributed ownership and measured latency.

## Core snapshots, input updates and restart recovery

Run the persisted version of the same six-trade workflow:

```sh
PYTHONDONTWRITEBYTECODE=1 python3 tools/core_snapshot_workflow.py
```

It imports captured synthetic reference revisions, whole curve recipes and fixing
history through the existing ports, then uses the server to assemble immutable
snapshots and persist 20 results. It verifies that they match the results from the
`/api/v1/analytics` endpoint, selects updated reference/curve revisions, and publishes
a SOFR correction. OIS consumes the eligible correction; the overnight future
retains its FirstPublished revision. After stopping and restarting the
server, it reads every stored result and recomputes pricing, P&L and the hedge
from saved inputs with identical outputs. Both processes stop automatically.

The [core persistence contract](../convex-engine/CORE-WORKFLOW.md) describes the
input definitions, endpoint shapes, backend responsibilities and recovery rules.
`core_workflow.py` remains the smaller example.

| Endpoint | Behavior |
|---|---|
| POST /api/v1/analytics/curves | Store one immutable complete `SnapshotCurveRecipe` |
| POST /api/v1/analytics/fixings | Atomically store a batch of immutable `PublishedFixing` revisions |
| POST /api/v1/analytics/snapshots | Resolve a `CoreSnapshotPlan` through reference/curve/fixing ports and publish the complete captured record |
| GET /api/v1/analytics/snapshots/{snapshot_id} | Read the saved definition, full recipes, history and lineage |
| POST /api/v1/analytics/snapshots/{snapshot_id}/run/{calculation} | Run a saved named calculation; `{}` permits reuse, `{"recompute":true}` uses saved inputs again |
| GET /api/v1/analytics/results/{result_id} | Return the exact stored result envelope without recalculation |

Reference definitions use the existing reference transaction/history contract's
`calculation` master resource. Input publishers need `ReferenceWriter`, market
scope and explicit curve/source wildcard grants. Calculation definitions and
their reference receipts also require the core book/data grants. Core calculations
retain the earlier Analyst/full-grant requirement; saved reads require Reader or
Analyst with all those data/resource grants. Source publication and calculation
are separate permissions. Current grants are rechecked before returning results.

The executable keeps references, curves, fixings, core and market snapshots, and
replay results in the one redb database at `storage_path`, on Linux and Windows.
Back up that file with the server stopped; `convex-redb backup` and `restore` run on
Unix only. Startup refuses `<storage_path>.core-snapshots`, `<storage_path>.snapshots`
or `<storage_path>.results.jsonl` left by an earlier build. Remove them, or keep
running that build against the database. Other hosts can supply implementations of the same existing
ports. Unsupported adapter methods fail explicitly. The offline
`convex-core-inputs DATABASE CAPTURED_INPUTS.json` importer also requires a stopped
server; interrupted imports recover by retrying the identical captured records.

This is a synthetic, persisted core workflow. Under the production profile its
snapshot runs are the official durable results, while live valuations stay
display-only. Not yet covered: vendor feeds, distributed ownership and measured
latency.

The [provider-neutral market-data adapter](../../tools/MARKET-DATA-ADAPTER.md)
publishes normalized JSONL curve/fixing captures through these existing write
ports. It needs no additional server configuration or backend. Run
`PYTHONDONTWRITEBYTECODE=1 python3 tools/core_ingestion_workflow.py` for the same
core book with adapter-delivered inputs, updates, duplicate/interrupted delivery
and adapter/server restart checks. Provider parsing stays outside analytics;
immutable resource replay supplies recovery without an additional checkpoint.

The [streaming adapter](../../tools/MARKET-DATA-STREAM.md) accepts sequenced
NDJSON images/updates through the same curve/fixing ports. A gap or disconnect
requires a complete subscribed image before confirmation resumes. Run
`PYTHONDONTWRITEBYTECODE=1 python3 tools/core_streaming_workflow.py` to verify
the core book with gaps, reconnects and adapter/server restart recovery.

The [automatic core worker](../../tools/STREAMING-ANALYTICS.md) triggers stored
pricing/risk, constrained hedge proposals and causal P&L on confirmed
stream frames. It uses exact configured input bindings and the existing ports,
with freshness gating and restart recovery. Run
`PYTHONDONTWRITEBYTECODE=1 python3 tools/core_live_workflow.py` for the complete
synthetic example, including stale input and interrupted native-result recovery.

[Complete book releases](../../tools/BOOK-UPDATES.md) add position and reference
updates through the same reference/snapshot/result ports and worker. They bind
current risk and hedge inputs to one complete native P&L closing point. Run
`PYTHONDONTWRITEBYTECODE=1 python3 tools/core_book_workflow.py` for fill/reference
updates, consistency rejection, commit faults and restart recovery.

The [event adapter](../../tools/BOOK-EVENTS.md) accepts fills, lifecycle and
cash facts through those same ports and publishes the existing book record after
P&L validation. Run
`PYTHONDONTWRITEBYTECODE=1 python3 tools/core_event_workflow.py` for an IRS fill,
official futures settlement, partial/completing cash receipts and restart recovery.

The [lifecycle risk binding](../../tools/LIFECYCLE-RISK.md) adds remaining
exposure and outstanding owned cash claims to those same snapshots.
Run `PYTHONDONTWRITEBYTECODE=1 python3 tools/core_lifecycle_workflow.py` for a
50% OIS termination, partial/completing receipts, five-factor hedges, causal P&L
and recovery after an interrupted hedge result. New hedge trades retain fresh
instrument risk; current claims stay with their owner.

Run `PYTHONDONTWRITEBYTECODE=1 python3 tools/core_cds_workflow.py` for
[CDS default and recovery](../../tools/CDS-EVENTS.md). It verifies unpriced
default blocking across restart, recovery claim risk, defaulted-entity candidate
exclusion, cash/P&L reconciliation and interrupted-result recovery.

## Loading and validation

Configuration precedence is compiled defaults, selected TOML file, then environment overrides. With no explicit path, the server checks `config/convex.toml`; an absent default file permits environment-only startup. A missing explicit path, unreadable file, invalid setting, unknown TOML key or unknown `CONVEX_` environment variable fails startup. Each supplied file must itself be valid before overrides apply. TOML input is limited to 64 KiB.

These process settings require a restart. Versioned quantitative/integration/policy settings use the separate [configuration lifecycle](../convex-engine/CONFIGURATION.md), including strict schema, numerical validation, staging, compare-and-swap activation, expiring freshness exceptions and retained rollback. No inline secret-valued setting is supported. Startup inspection redacts paths, and configuration errors omit submitted values and file contents.

| TOML key | Environment variable | Behavior |
|---|---|---|
| profile | CONVEX_PROFILE | `production` by default: needs `configuration_id`, `access.mode = required` with policy and introspection, and `access.tls_boundary = proxy`. Explicit `demo`, or loopback `replay` or `live`, start locally |
| host | CONVEX_HOST | IPv4/IPv6 literal; default `0.0.0.0` must be changed to loopback for the current HTTP executable; hostnames fail |
| port | CONVEX_PORT | Integer 0–65535; default 8080; zero selects an ephemeral port |
| websocket_enabled | CONVEX_WEBSOCKET_ENABLED | Boolean; environment accepts true/false or 1/0, case insensitive; default true |
| storage_path | CONVEX_STORAGE_PATH | Nonempty local redb path; default `./data/convex.redb`; parent directory must exist |
| runtime_plan | CONVEX_RUNTIME_PLAN | Required explicit plan for replay; for live, this or `configuration_id`; fixed-bullet mode, exact build, no seed events |
| configuration_id | CONVEX_CONFIGURATION_ID | Production (required), live (instead of `runtime_plan`) or demo: run the stored active configuration with this id live; under demo, Demo-quality inputs are valued and labelled |
| quotes_file | CONVEX_QUOTES_FILE | Required canonical JSONL replay in replay mode; unsupported in other modes |
| curves_file | CONVEX_CURVES_FILE | Rejected: file provider composition is not implemented |
| fixings_file | CONVEX_FIXINGS_FILE | Rejected: file provider composition is not implemented |
| bonds_file | CONVEX_BONDS_FILE | Rejected: file provider composition is not implemented |
| admin_ui_dir | CONVEX_ADMIN_UI_DIR | Optional built admin app served at `/admin`; must hold `index.html` |
| desk_ui_dir | CONVEX_DESK_UI_DIR | Optional built desk app served at `/desk`; must hold `index.html` |
| desk_level_source | CONVEX_DESK_LEVEL_SOURCE | Optional, Live only: the plan's level source, written only through [`/api/v1/market/levels`](#desk-levels). Needs `market_data_set_id` |
| market_data_set_id | CONVEX_MARKET_DATA_SET_ID | Optional, Live only: the market data set whose [overrides](../../docs/MARKET-OVERRIDES.md) the runtime prices, which the desk's marks are saved in, and whose curve groups the runtime [builds from observations](../../docs/CURVE-DEFINITIONS.md#live-curves) when its plan pins no curve. It must exist at startup, with purpose `live` or `desk_close`. Each book close [freezes](../../docs/MARKET-DATA-SETS.md) a `desk_close` set |
| limits.clear_hold_seconds | CONVEX_LIMITS_CLEAR_HOLD_SECONDS | Integer 0–300; default 5. How long the [limit monitor](#the-monitor) waits before recording a change to a less severe status; 0 records every change at once |
| limits.record_retention_days | CONVEX_LIMITS_RECORD_RETENTION_DAYS | Integer 8–3,650; unset by default, which keeps every limit and RFQ record. How long the [limit monitor](#retention) keeps them before pruning them |
| books.close_time_utc | CONVEX_BOOKS_CLOSE_TIME_UTC | Optional UTC time of day, `HH:MM` or `HH:MM:SS`: the server takes a [close](#desk-closes-and-pl-since-the-close) of each watched book then, Monday to Friday. Unset takes none; refused in replay |
| access.mode | CONVEX_ACCESS_MODE | Required by default; explicit local_development only for isolated loopback |
| access.policy_file | CONVEX_ACCESS_POLICY_FILE | Bounded versioned grants, atomically reloaded each second |
| access.tls_boundary | CONVEX_TLS_BOUNDARY | local_only or proxy; executable upstream stays loopback |
| access.cors_origins | CONVEX_CORS_ORIGINS | JSON array of exact origins; empty denies cross-origin browser requests |
| access.introspection | TOML only | Explicit endpoint/issuer/API audience/client and secret reference; see the access guide |

Startup logs the effective redacted configuration and, after a successful bind, the listener address. A disabled WebSocket setting removes `/ws`, `/api/v1/ws` and `/api/v1/ws/status`.

## Demo output labels

Demo HTTP responses, including WebSocket upgrades, carry `x-convex-profile: demo` and `x-convex-data-quality: demo`. These headers are exposed to browser clients through CORS. Every demo WebSocket JSON message additionally carries `profile: "demo"` and `data_quality: "demo"`; existing economic fields retain their semantics. The numeric `quality` field is not a data-quality label.

Router construction uses the engine’s configured reference repository. Provider capability validation occurs on the server startup path. The replay runtime calculates fixed-bullet results with per-measure quality and immutable lineage. Not yet covered: other products and live provider feeds.

## WebSocket streaming

`/ws` and `/api/v1/ws` stream canonical runtime results, recorded limit status changes,
book summaries and requests for quote, and nothing else.

**Authentication.** A client sends its bearer token in `Authorization`, as on every
route. A browser cannot set that header on a WebSocket, so a page offers two
subprotocols instead: `convex.v1`, which the server selects, and
`convex.bearer.<token>`, the token base64url-encoded without padding. Only the stream
reads a token from a subprotocol. The entry is removed before any handler sees it and
is never echoed, and a request sending a token both ways is refused (400). A client that
offers no subprotocol connects as before.

Send
`{"type":"subscribe_valuations","instrument_ids":[...]}`. A session follows at most 4,096
instruments, as many as a Live runtime values; listing one it already follows does not
count again. A message lists at most 256 (more is refused: `at most 256 instruments a
message`), so a session following 4,096 sends 16. The server first sends the current result of each listed instrument that has one,
as a `valuation` message with its `runtime_id`, `revision` and result envelope, then the
`subscribed` acknowledgement. So when the acknowledgement arrives, a listed instrument
with neither a `valuation` nor a `RESULT_TOO_LARGE` error (below) has no result yet. Each later result arrives as another `valuation`.
A result sent at subscription can be newer than one already on its way, so keep the newer
by `(runtime_id, revision)`. After `RESYNC_REQUIRED`, subscribe again to the same
instruments to receive their current results, or read `GET /api/v1/runtime/results`
(below).
A message is at most 64 KiB. A result larger than that, at subscription or later, arrives
as a `RESULT_TOO_LARGE` error naming the instrument, `runtime_id` and `revision`; read
the result from `GET /api/v1/runtime/results`. The session stays open.

`GET /api/v1/runtime/results` returns the runtime's current results a page at a time, in
instrument ID order: `{"results":[...],"next_after":"BOND-W255","more":true}`. A page
holds at most `limit` results, 256 unless asked and at most 1,024, after the instrument
`after`, which need not be one the runtime values. Read the next page with
`?after=<next_after>` while `more` is true; on the last page `next_after` is `null`. Pages
are read at different times, so keep the newer record by `(runtime_id, revision)`, as for
the stream. A bad `limit` or `after`, or any other query parameter, is 400. The route needs
the `ResultRead` action and wildcard grants on instruments, curves and sources; its output
is not inspected again, since a runtime record names only instruments and curves.

`GET /api/v1/runtime/curves` returns the curve groups those results are priced on: each node's
quote, source and override, why a group has no curves, and each curve's rates to draw
([Reading the curves](../../docs/CURVE-DEFINITIONS.md#reading-the-curves)).
`POST /api/v1/market/overrides/trial` returns those an override would move, without it and with
it, and sets nothing
([Trying an override](../../docs/MARKET-OVERRIDES.md#trying-an-override-on-the-live-curves)).

Each Live record also carries `quote_input`, the field of its quote the bond was valued
from, with its observation exactly as the runtime held it:
`{"field":"mid_spread","observation":{"value":{"value":"125","unit":"spread_basis_points"},"source_time_ms":…,"receive_time_ms":…,"sequence":…}}`.
Under a rule that quotes the bond by a level it is that level, a benchmark spread
included, and otherwise its price. Live keeps no snapshot, so this is how a reader knows
which quote of the bond's own a result was priced from; the curves and benchmark prices
it also read are the curves' and benchmarks' own. It is absent when the attempt read no
quote: a bond refused whatever its market data, one with no quote yet, or a record whose
delivery continuity was lost. It names no source, so reading it needs no grant beyond the
result's. A `POST /api/v1/runtime/valuation` reply carries it too.

Send `{"type":"subscribe_limits","book_ids":[...]}` to receive a `limit_status` message
for each change the limit monitor records for those books (see
[book limits](#book-limits)). A session follows at most 64 books; listing one it already
follows does not count again, and `subscribed.count` is the distinct books listed. Nothing
is sent on subscribe: seed the display from `GET /api/v1/books/{book_id}/limits/status`
after the acknowledgement, and after `RESYNC_REQUIRED`, read it again. A limit's message
arrives only when its status changes, so its `value` is as of that change.
`unsubscribe_limits` takes the same shape. A session receives a book's changes only while
it could read that book's status (see [access](ACCESS.md)). A session that holds the book
but not every instrument it holds or a limit names receives each change as a `FORBIDDEN`
error naming the book, without the change; a session whose access to the book is revoked
is closed, as for valuations.

Send `{"type":"subscribe_books","book_ids":[...]}` to follow the [summaries](#book-summaries)
of those books: each listed book's latest `book_summary` message, then the `subscribed`
acknowledgement, then each later one, at most four a second a book. A book the monitor
does not watch has no summary until it is watched. A summary sent at subscription can be
newer than one already on its way: of two, keep the higher `sequence`, which a later start
of the monitor (`monitor_started_at`) begins again. After `RESYNC_REQUIRED`, or a
reconnection, subscribe again: listing a followed book resends its latest summary and
costs nothing. A session follows at most 64 books. A summary is read as P&L is (see
[access](ACCESS.md)): a session that holds the book but not every instrument the book
holds, a limit names or the close holds receives a `FORBIDDEN` error naming the book in
its place. `unsubscribe_books` takes the same shape, and a server without a limit monitor
refuses the subscription.

Send `{"type":"subscribe_rfqs","book_ids":[...]}` to follow the requests for quote on
those books (see [requests for quote](#requests-for-quote)). The server first sends each
open request on them, by deadline, as an `rfq` message with the list's row (below), then
the `subscribed` acknowledgement; then each transition once it is recorded, the request as
that entry left it, until it is final. `record_id` is the entry's id: a request sent at
subscription can be newer than a transition already on its way, so of two messages for one
`rfq_key` keep the higher `record_id`. Listing a followed book again resends its open
requests and costs nothing, which is the path after `RESYNC_REQUIRED` or a reconnection.
The seed and its acknowledgement are sent together, so only rows before a
`RESYNC_REQUIRED` may be missing later ones; a client that held requests open reads
again, through `GET /api/v1/rfqs/:rfq_key`, each one the new subscription does not name
after its last `RESYNC_REQUIRED`, since one that ended meanwhile is not in the seed. A session follows at
most 64 books, and a message lists at most 64. A request a previous run left open is
expired at start without a message, since no session of this run saw it open. Each
message is read as `GET /api/v1/rfqs` reads it: the session needs read access to the
book, each instrument the book holds or its limits name, and the request's bond. The
book's instruments are read once for each transition, when the first session sends it,
and each session checks its own access when it sends. A request the session may not read
arrives as `{"type":"rfq_withheld","book_id":…,"code":"FORBIDDEN","message":…}` in its
place, or with code `UNAVAILABLE` when the book could not be read to check, and the
session stays open. A request is checked again as it goes out if the policy changed since
its check, against the instruments that check read, so a grant withdrawn while a seed is
sent closes the session. An `error`
is a reply to the session's own message, or `RESYNC_REQUIRED`.
`unsubscribe_rfqs` takes the same shape. A server that takes no requests refuses the
subscription.

A session's topics, instruments and each topic's books together, are at most 4,288.
REST calculators return their results in the response and send nothing on the WebSocket. The bond, ETF and portfolio
subscriptions are retired and refused with `INVALID_MESSAGE`; see the
[route migration](../../docs/internal/ROUTE-MIGRATION.md#rest-triggered-websocket-messages-removed).

## Migrating existing startup code

ServerConfig::from_env and apply_env_overrides now return Result. ServerConfig::from_file returns ConfigError, and Server::start returns StartupError. Callers must handle errors. Add an explicit demo profile and local_development access for isolated loopback demonstrations; otherwise compose the required verifier and policy. Previously ignored invalid values, unsupported settings and hostnames must be corrected; they no longer fall back silently.

The startup configuration changes preserve pricing conventions. The reference repository schema and write requirements are described below.

`convex_server::compose(config)` is the single composition root. The executable and `tests/application_path.rs` both call it. It validates startup settings, opens storage and builds the engine and server. It does not start or bind anything. Call `composition.engine.start()`, then `composition.server.start()` or `serve_until`. Adapter failures while opening storage, snapshots, the result publisher, the quote replay or the build identity return `StartupError::Composition { stage, .. }`. Configuration, access, I/O and engine-build failures keep their own `StartupError` variants. Dropping a stopped composition releases the redb file, so calling `compose` again reopens the same state. The Fly showcase image is described in [deploy/showcase](../../deploy/showcase/README.md).

## Curves and price-by-ID

`CurveStore` is the single curve owner. It holds immutable, versioned native
recipes (`SnapshotCurveRecipe`) in redb; the server keeps no curve cache.

| Route | Behaviour |
|---|---|
| `POST /api/v1/curves` | Store one recipe revision (same write as `POST /api/v1/analytics/curves`). `204`; an identical retry is `204`; different content under a stored version is `409 CONFLICT`, or `400 INVALID_INPUT` when its `recorded_at` is more than 5 s after the server clock. |
| `GET /api/v1/curves?after=&limit=` | Each curve's highest stored revision, in identity order, `limit` 1..=256 (default 100). `next` names the cursor for the following page. |
| `GET /api/v1/curves/{id}?known_at=` | The highest revision recorded at or before `known_at`, with `x-convex-curve-version`. `404` when none. |
| `GET /api/v1/curves/{id}/zero/{t}`, `/discount/{t}`, `/forward/{t1}/{t2}` | Build that revision and its exact dependencies, then query. A missing or stale curve is `422 MISSING_INPUT`. |
| `POST /api/v1/curves/bootstrap` | Stateless calibration: returns points and residuals, stores nothing. Unknown or incomplete instruments are `400`. At most 128 instruments, the calibrators' bound. |

There is no `DELETE`: revisions are history. `known_at` defaults to the current
time; cutoff-aware curve reads and quote responses echo it in `x-convex-known-at`.

A revision's `recorded_at` is the writer's: when it became known, which is in the
past for captured history. A cutoff resolves the highest version recorded by it. As
for fixings, each new revision is checked against the curve's stored versions just
below and above it: one recorded before the lower or after the higher is
`409 CONFLICT`, and equal times are allowed. Revisions stored before this rule are not
re-checked, so recording times never decrease as the version rises only in a history
written wholly under it. On either curve `POST` route, a `recorded_at` more than
5 s after the server clock is `400 INVALID_INPUT`, except that an identical retry of
a stored revision is still `204`. The offline `convex-core-inputs` importer has no
clock bound; it keeps the order rule, which belongs to the store. A past cutoff is
still not fixed: a revision can be recorded later with a time between the curve's
latest revision and now. Each response names the revisions it priced.

A stored revision is market data. A compiled Live configuration names its curves
and reads the current revision of each one whenever it builds a snapshot. A
re-mark therefore reaches the stream at the next quote, with no compile,
activation or restart, and request-time pricing reads the same revision. A curve
defined by a group of the set the runtime's `market_data_set_id` names is instead
[built from the observations posted](../../docs/CURVE-DEFINITIONS.md#live-curves).
A request that names no `known_at` prices on that build too. It is refused with
`422 MISSING_INPUT` where the group failed to build or left force, where two groups
define the curve, and once the runtime has stopped. It reads the stored revision of a
curve whose group has not been built yet, or is one the runtime does not build, and so
does a request that names a `known_at` of every curve. A build is held in memory, so the
version a response or a request for quote names of it cannot be read back from
`GET /api/v1/curves`. Each runtime result lists the revisions it consumed in
`provenance.input_versions`. See [RUNTIME.md](../convex-engine/RUNTIME.md).

`GET /api/v1/quotes/{id}?market_price=&settlement_date=&known_at=&configuration=`
prices a stored bond under its valuation context. The context is the active
selection of `configuration`, or of the configuration the runtime runs when the
request names none. Only an activation approves a configuration: a staged version
never prices, and a rollback prices the version it restores. A server without a
runtime has no default, and a request that names nothing is refused with
`422 NO_VALUATION_CONTEXT`, as is a named configuration that has no activation. The
configuration must apply to the bond (`applies_to`), else `422 NOT_COVERED`. It
names the discount curve and optional swap benchmark, and its bid/ask policy
applies.

The reference terms and curve revisions are read at `known_at`, and the curves
must be fresh at it by the same rule as core snapshot assembly. The configuration
is the one active now, whatever the cutoff, and the response names it. That is why
the activation is reported: a price at an earlier cutoff under a later rule is
auditable only because its activation is named. A missing
or stale curve, or one with the wrong role or currency, is refused with
`422 MISSING_INPUT`; the route never prices without curves.

Each product reads only its own curves, when it first needs them: a bullet its
discount curve and swap benchmark, a callable or FRN the curves listed below. A bullet
also reads the curves of the configuration's
[cross-currency basis swap](#the-cross-currency-basis-swap), and one it cannot read refuses
only what that swap prices. A
curve the product does not read refuses nothing, so a stale swap benchmark refuses
bullets and still prices callables and FRNs. A bond the configuration does not cover
is `422 NOT_COVERED` before any curve is read.

Callables and FRNs are valued by the runtime, through the code the stream runs, so
the numbers match the stream's for the same mark, cutoff and settlement. Each request
builds a one-instrument snapshot that is never stored: the stored terms at `known_at`,
the configuration's curves that product reads (a callable's discount curve, or none for
a callable on its workouts; a note's discount and `frn_reference_curve`), the note's due
fixings, and the mark as one quote from source `request`. The runtime values it on one of its interactive slots, with the
runtime's measures for the product. The response has the bullets' shape, with:
- `source: "request"`;
- `measure_errors` for each measure the valuation could not produce, with the
  runtime's code;
- `snapshot`: `{"id", "published": false, "curves"}`. The id names the content but
  cannot be fetched;
- for a callable on HW1F trees, `option_model`: the configuration's `mean_reversion`,
  `volatility` and `reason`, and its `discount_curve`. An OAS means something only under
  that model, and a change to it reprices every callable quoted by OAS.
`x-convex-curve-versions` lists the curves that valuation read. A server without a
runtime refuses callables and FRNs with `422 UNSUPPORTED_PRODUCT`. A runtime that is
not ready returns `503 UNAVAILABLE`, and `429 CAPACITY_EXCEEDED` when every slot is
taken; both are retryable.

The response reports what it consumed:
- `x-convex-reference-version`
- `x-convex-pricing-config` (`id@version`)
- `x-convex-activation` (the activation revision)
- `x-convex-curve-versions` (`id@version,...`, including dependencies, and every curve fitted
  together with one it read)
- `x-convex-known-at`

The settlement date defaults to the `known_at` date. `market_price` is required; a
request without it is `422 MISSING_INPUT`. The quote is returned in the response
only; it is not sent on the WebSocket.

`POST /api/v1/quote` and `POST /api/v1/batch/price` take the same optional
`configuration` and `known_at` and resolve the same context. A batch resolves the
context once, and each product's curves at the first bond that reads them. A bond the
context cannot price, a curve it reads included, fails on its own in `errors`, and
the rest still price. Their bodies carry `context`:
- `{"kind": "configuration", "configuration", "activation", "known_at", "curves"}`
  for a configuration, with the headers above. In a batch, `curves` and
  `x-convex-curve-versions` list every curve some bond read, each once. A batch
  prices each curve on one revision, the one its first read found, even when a newer
  revision is recorded while it runs.
- `{"kind": "supplied"}` when `POST /api/v1/quote` supplies its own curves or
  volatility. That is a what-if, and naming a `configuration` with it is
  `422 INVALID_INPUT`.
- `{"kind": "none"}` when no configuration is named and no runtime runs one. The
  price is then yield-only, and curve measures report `MISSING_MARKET_DATA`.

On these routes a callable or FRN must carry the stored terms at `known_at`; other
terms are `422 INVALID_REFERENCE`. Without `market_price`, each of its measures reports
`MISSING_MARKET_DATA`. A batch values its callables and FRNs one at a time, so it never
takes every interactive slot. An item that finds every slot taken fails on its own with
`CAPACITY_EXCEEDED`. Supplied-curve what-ifs still go to the router.

Curve and quote errors share one body, `{"error", "code", "retryable"}`
(`crate::error::ApiError`); other routes migrate to it over time.

## Authoritative bond reference data

Bond CRUD and pricing reads use the same `ReferenceRepository` configured in the engine's `StorageAdapter`. The executable uses redb. Creating another router for the same engine shares its references; it does not allocate another bond store. `MemoryReferenceRepository` is available for volatile fixtures and explicit embedded demonstrations.

Each mutation atomically retains current state, immutable versions and a command/receipt for retry recovery. Versions start at 1. Updates and deletion increment the version; deletion retains a tombstone. A deleted internal identity cannot be recreated with a reset version. Exact historical lookup returns the requested version or absence. The receipt records the reference change and its commit time; authenticated actor audit, financial events and outbox transport are not covered.

All bond write requests require one `Idempotency-Key` header. PUT and DELETE additionally require `If-Match` containing the positive version returned by a read, for example `"1"`. Wildcards, weak ETags, duplicate headers and unspecified versions fail. The path identity must equal the supplied body identity.

An identical retry returns the original committed response, including its original version, even after subsequent changes. A changed payload with the same key returns HTTP 409. Comparison uses normalized typed JSON, preserves exact decimal scale and includes operation order and expected versions. Transport whitespace/key order and server commit time are excluded. The repository never replaces the supplied source `last_updated` with the server clock; its independent `recorded_at` records commit time.

Bond reference decimal fields are plain decimal **strings**, including coupon (decimal rate), face, call price, floating spread (bp), cap/floor, inflation base and amount outstanding. JSON numbers, scientific notation, rounding beyond supported precision and unknown fields fail reference ingress. These rules preserve exact persisted terms despite the workspace's numerical serde feature flags. New writes require explicit `contractual_terms`, exact issuer and convention pins, and the id of a calendar in force from the bond's effective start; the bond reads that calendar's version in force at the cutoff. The [reference master contract](../convex-ports/REFERENCE_MASTER.md) explains supported schedules, rule versions, historical identity resolution and admission. The current service path admits supported fixed bullets; full product/convention certification remains separate.

| Endpoint | Behavior |
|---|---|
| POST /api/v1/bonds | Create complete terms; return 201 and committed reference version |
| GET /api/v1/bonds/{id} | Current active terms; 404 for a missing or deleted identity |
| PUT /api/v1/bonds/{id} | Full replacement by expected version; return 409 on conflict |
| DELETE /api/v1/bonds/{id} | Append a deletion version; return 204 after commit |
| POST /api/v1/bonds/batch | Atomic create of 1–256 complete terms; any conflict rejects the batch |
| GET /api/v1/bonds/{id}/versions/{version} | Full immutable record including version, commit time and possible tombstone |
| POST /api/v1/reference/transactions | Atomically commit bond and master changes; header/body idempotency keys must match. A calendar commits here only where its approval rule commits it at once for the caller |
| PUT /api/v1/reference/calendars | Propose a calendar's whole definition, or commit it where its rule needs no second writer; approve or withdraw at `.../approve` and `.../withdraw`, list open proposals at `GET .../proposals` ([Calendars](../../docs/MARKET-OVERRIDES.md#calendars)) |
| PUT /api/v1/market/overrides | Override one target in one market data set, committed or proposed as the set's policy says; `POST .../propose` only proposes, whatever the policy; approve or withdraw at `.../approve` and `.../withdraw`. Refused where a Live curve could not be built with it; `POST .../trial` shows the curves it moves ([Market overrides](../../docs/MARKET-OVERRIDES.md)) |
| GET /api/v1/reference/calendars/holidays?calendar_id=&version=&year= | One calendar version's weekend days and holidays in a year, as pricing reads them; `from` and `until` are the dates of the year it covers, and a year it does not cover is refused |
| POST /api/v1/reference/resolve | Resolve an identifier with supplied as_of and known_at; return mapping and target versions |
| GET /api/v1/reference/commits/{key} | Original receipt for lost-reply/unknown-outcome recovery |
| GET /api/v1/bonds/isin/{value} or /cusip/{value} | Current mapping; ambiguity returns 409 |
| GET /api/v1/bonds | Deterministic internal-ID order; filtered total and page from one read snapshot |

Single reference reads/writes expose the version through `ETag` and `x-convex-reference-version`. Stored-instrument quote responses expose the reference version actually consumed. List responses retain `bonds`, `total`, `limit` and `offset`, and add the matching `versions`. A page limit is 1–1000. Invalid or unknown supplied filters fail rather than disappearing. Offset pagination is deterministic for unchanged state; snapshot cursors across concurrent mutations are not implemented.

HTTP 400 identifies invalid reference requests; 404 missing active records; 409 version/idempotency/mapping conflicts; 503 unavailable storage, capacity exhaustion or unsupported persisted schema. `UNKNOWN_OUTCOME` is not marked retryable: inspect `/api/v1/reference/commits/{key}` and retain the same key/payload when recovering. The tests inject a lost acknowledgment after a real redb commit and verify recovery and reopen.

For a local fictional fixture, after starting the demo server:

```sh
python3 -c 'import json; print(json.dumps(json.load(open("crates/convex-ext-file/tests/fixtures/instrument-master.json"))["command"]))' > /tmp/convex-reference-command.json
curl -i -X POST http://127.0.0.1:8080/api/v1/reference/transactions \
  -H 'Content-Type: application/json' \
  -H 'Idempotency-Key: master-example-initial' \
  --data-binary @/tmp/convex-reference-command.json
curl -i http://127.0.0.1:8080/api/v1/bonds/INSTRUMENT-001
curl -i http://127.0.0.1:8080/api/v1/reference/commits/master-example-initial
```

File imports use `convex_ext_file::import_reference_file` for a strict versioned command with resources and mappings in the same transaction. The full-term array loader `load_bond_references` remains available. Both reject missing files/mandatory terms and files above 8 MiB. See the [offline example and diagnostics](../convex-ports/REFERENCE_MASTER.md#file-imports-and-runnable-example). `bonds_file` startup composition remains unsupported.

The initial adapters bound retained identities including tombstones to 100,000, commits to 100,000 and immutable versions to 1,000,000. Capacity exhaustion rejects writes; history/deduplication is never silently discarded. Queries and identifier resolution scan bounded local state. These bounds are safeguards, not measured throughput or latency targets. redb provides single-process transactions; managed shared-writer persistence remains future work.

### Pricing rules and benchmark sets

A bond is quoted by price unless it has a `pricing_rule` master resource (P19). A rule
names the bond and its method:
- `price`;
- `yield`, a street yield to maturity; for a callable or a perpetual, its yield to worst;
- `benchmark_spread`, basis points over the yield of one security of a benchmark set,
  named by its tenor (`{"kind": "benchmark_spread", "tenor": "10Y"}`). Both yields are
  compounded semi-annually, so a Treasury's is its street yield;
- `z_spread`, basis points over the configuration's discount curve;
- `asset_swap_par`, for a fixed bullet only: a par asset swap spread in basis points over
  the configuration's swap curve;
- `asset_swap_proceeds`, the same with the bond's dirty price as the swap's notional, as a
  [proceeds asset swap](../../docs/BOND-QUOTES.md#asset-swap-spreads) is quoted;
- `asset_swap_yield_yield`, for a fixed bullet only: basis points of the bond's yield over
  the par rate of the configuration's [dated swap](#the-dated-swap), as a
  [yield-yield asset swap](../../docs/BOND-QUOTES.md#yield-yield-asset-swap-spreads) is
  quoted;
- `cross_currency_asset_swap_yield_yield`, for a fixed bullet only: that spread plus the
  par spread, in basis points, on the funding leg of the configuration's
  [cross-currency basis swap](#the-cross-currency-basis-swap), as a
  [cross-currency yield-yield asset swap](../../docs/BOND-QUOTES.md#cross-currency-yield-yield-asset-swap-spreads)
  is quoted;
- `discount_margin`, for a floating rate note only: basis points over the frozen
  projection of its index (the configuration's `frn_reference_curve`), discounted on the
  configuration's discount curve;
- `oas`, for a callable the HW1F model values: European or Bermudan fixed-price calls,
  none make-whole, and no other embedded terms. Basis points over the configuration's
  discount curve at which its HW1F trees price it.

A rule may also name a benchmark set by `benchmark_set_id`. A spread is quoted to that set, and the
bond's G-spread is computed over it. The set's version in force at a valuation's cutoff
is the one read, so rolling an on-the-run issue is one commit to the set. The level
itself is a quote, never part of the rule.

`tenor_basis` sets where the G-spread reads the set's yield, interpolated over its
securities on a 365-day axis:
- `maturity` (the default, omitted when stored) reads it at the bond's maturity;
- `average_life` reads it at the bond's average life from settlement, as a sinker is
  usually read;
- `workout` reads a perpetual's at the call date of its yield to worst. A perpetual
  naming a set takes this basis, and no other bond does.

A basis other than `maturity` needs a set. A benchmark spread is to one named security
and is the same at any tenor. At `maturity` or `average_life`, a G-spread is published
only when its read point falls within the set's maturities, and otherwise the rule's
report says why. At `workout` it always is: a call outside the set reads the nearest
end, and the perpetuity the longest security (see Perpetuals below).

A `benchmark_set` holds a currency and 1 to 32 securities. Each security has a
`tenor` (`6M`, `2Y`, `10Y`, up to `50Y`) and pins one stored bond version. Tenors and
instruments are unique within the set, so `12M` and `1Y` cannot both appear, and a rule
naming `1Y` is quoted to a set's `12M`.

Both kinds are committed through `POST /api/v1/reference/transactions` and listed under
`GET /api/v1/reference/masters/pricing_rule` and `.../benchmark_set`. A commit is
refused with 400 if:
- a rule names a bond that is not stored;
- a rule names a set that does not exist;
- a rule quotes a bond other than a fixed bullet or a sinking-fund bond by `z_spread` or
  `benchmark_spread`, or against a set (a perpetual may name a set, quoted by `price` or
  `yield`);
- a rule quotes a bond other than a fixed bullet by `asset_swap_par`,
  `asset_swap_proceeds`, `asset_swap_yield_yield` or
  `cross_currency_asset_swap_yield_yield`;
- a rule quotes a bond other than a floating rate note by `discount_margin`, or by `oas`
  a bond other than a callable with European or Bermudan fixed-price calls, none
  make-whole, and no other embedded terms;
- a rule quotes by a yield a bond that is not a fixed bullet, a sinking-fund bond, a
  perpetual or a callable valued on its workouts (below);
- a rule's `width` is not a valid schedule, or is in a unit its method does not quote;
- a rule with a `width` names a callable, floating rate note, sinking-fund bond or
  perpetual, which are quoted mid only;
- a rule's `tenor_basis` is not `maturity` and it names no set, or a rule naming a set
  reads a perpetual at a basis other than `workout`, or another bond at `workout`;
- a set holds anything but a government fixed bullet in its currency;
- a set is not in USD: spreads are quoted against Treasuries only.

A set of more than 32 securities, or a width of more than 16 buckets, is refused with 400
`INVALID_INPUT`.

### Sinking-fund bonds

A bond with mandatory sinks is stored as `bond_type` `Amortizing`, with
`is_sinkable: true` and the sinks in `contractual_terms.sinking_schedule`:
```json
"sinking_schedule": [
  {"date": "2027-03-15", "amount": "10", "price": "101"},
  {"date": "2028-03-15", "amount": "20"}
]
```
Each sink retires `amount` per 100 of original face on its contractual date, at `price`
per 100 of the face retired (par when omitted). Any face left is redeemed at maturity.

A commit is refused with 400 if:
- `is_sinkable` and the schedule disagree, either way;
- the bond is not `Amortizing`, or it has calls, puts, floating or inflation terms;
- a sink falls before issue or accrual start, or after maturity;
- the sinks are not in date order;
- an amount is not positive, or a price is not above 0 and at most 1,000;
- an amount or price has more than 15 significant digits;
- the sinks retire more than the original face, or all of it without a sink on
  maturity;
- the schedule has more than 1,024 sinks.

Optional sinks, the delivery option and acceleration are not supported.

**Prices and face.**
- **Quotes coming in.** A sinker's price is quoted per 100 of current face. A Live quote
  by price, `market_price` and the calculator's `price` are each multiplied by the factor
  at their settlement before the bond is valued. The factor is the fraction of original
  face still to be paid to a buyer settling then. A sink counts as repaid once
  it is paid: for one due on a Saturday, the Friday before or the Monday after.
- **Values going out.** Live records and quote and calculator replies are per 100
  original face, so a book's original face values them as the limit evaluator and
  closes do. A sinker publishes the measure `factor`, and replies carry `factor`. Its
  price per 100 current face is the price divided by the factor.
- **RFQs.** An RFQ on a sinker is priced from its Live quote and sent to the client per
  100 current face, with its record's `factor`. The face traded and the limit check stay
  in original face.
- **Model.** A sinker is quoted mid only, under model `convex-sinking-fund-router-v1`:
  the router's measures on the sinking cash, and `factor`. Its yield is to maturity on
  that cash, and so is the calculator's one workout.
- **Book close.** A close counts a sinker's sinks at their prices, and its coupons on
  the face outstanding, as cash owed between settlement dates.

### Perpetuals

A fixed-coupon callable perpetual is stored as `bond_type` `Perpetual`, with
`is_callable: true`, no `maturity_date`, and its calls in
`contractual_terms.perpetual`:
```json
"perpetual": {"first_call_date": "2030-01-15", "call_interval_months": 6,
              "call_price": "100", "notice_days": 30}
```
It is callable on its first call date and every `call_interval_months` after it, at
`call_price` per 100 face, on `notice_days` calendar days' notice; each call pays its
price and accrued coupon on its date, rolled as the bond's payments are. Its coupon
schedule is stated to the first call and recurs after it. A dated bond stores its
`maturity_date` and no `perpetual` terms, as before, so its bytes and snapshot ids are
unchanged.

A commit is refused with 400 if:
- a bond has both a `maturity_date` and `perpetual` terms, or neither, or `perpetual`
  terms on any other bond type;
- it has a call schedule, call terms, a put, sinks, or floating or inflation terms;
- its coupon is not a positive fixed rate, or its redemption value is not its face;
- the call interval is not a whole number of coupon periods up to 150 years, the call
  price is not above 0 and at most 1,000, or the notice is over 366 days;
- its day count is not 30/360 US or 30E/360;
- the first call falls after the 28th (month end with `end_of_month`), or off the
  coupon grid;
- the library does not build it: each regular period after the first call must count
  1/f year under its day count. A month-end grid reaching February does not.

Write-down or conversion triggers, coupon cancellation, coupon resets, floating
perpetuals, step-ups, and American or make-whole calls have no terms, and are refused.

- **Model.** A perpetual is valued on its workouts under model
  `convex-perpetual-workout-v1`, in Live and at request time, from a `price` or a
  `yield` to worst, with no option model and no curve. It is quoted to each call whose
  notice can still be given, through a horizon, and to perpetuity: the coupons to the
  tail's start, then the coupon for ever in closed form. From a clean price it reports
  the lowest yield; from a yield to worst, the lowest price. The yields are dated yields
  under its 30/360 day count, compounded at its coupon frequency. The perpetuity is
  priced and solved only at a yield of at least 1 bp.
- **Horizon.** Calls are quoted through the 128th after settlement, or the last whose
  cash its calendar covers within the shared 150-year schedule bound. A
  calendar ending before the next call fails the bond.
- **Measures.** It publishes `clean_price_mid`, `dirty_price_mid`, `accrued_interest`
  and `ytw_mid`, and no years to worst, since the worst may be the perpetuity; and the
  worst path's `modified_duration_mid`, `convexity_mid` and `dv01_mid` at the yield to
  worst, holding the path. It has no yield to maturity and is quoted mid only; an RFQ on
  it is priced at its Live mid.
- **G-spread.** A rule naming a set with `tenor_basis` `workout` publishes
  `g_spread_mid` in Live and the calculator: the yield to worst less the set's yield at
  the worst, in whole basis points. A call inside the set's maturities reads there, and
  one outside them reads the nearest end. The perpetuity reads the longest security: its
  spread over the long bond. So the record stays complete, as a book reads it. A
  request-time quote carries none.
- **Distressed prices.** Every path's yield must lie between -90% and 500%. A deeply
  discounted perpetual within weeks of a call yields more to it, and is refused, as a
  callable on its workouts is.
- **Book close.** A close counts a perpetual's coupons between settlement dates, and no
  principal.

A callable whose rule quotes it by `price` or `yield` is valued on its workouts, as
high-yield callables are quoted: model `convex-callable-workout-v1`, in Live and at
request time, with no option model and no curve.
- It takes European or Bermudan fixed-price calls, at most 128, and no put, sinking
  fund, floating or inflation terms. An American callable is refused, and a `yield`
  rule on one is refused at commit.
- From a clean price it solves the yield to each call date and to maturity and reports
  the lowest, the yield to worst. From a yield to worst it prices every path at that
  yield and reports the lowest price, the price to worst. Both come from
  `convex_analytics::workflow`, and each inverts the other on the same path.
- The yields are dated yields in the bond's own day count, compounded at its coupon
  frequency. For 30/360 and ACT/ACT ISDA bonds that is the street yield; ACT/ACT ICMA
  is refused.
- A call is a workout only if its notice can still be given on or after the trade date
  that settles on the valuation's settlement date. No notice is stored, so none is
  taken as given. A settlement date nothing settles on, a weekend or holiday, fails
  the bond.
- It publishes `clean_price_mid`, `dirty_price_mid`, `accrued_interest`, `ytw_mid`,
  `years_to_worst_mid` (years in the bond's day count from settlement to the worst call
  or maturity), and the worst path's `modified_duration_mid`, `convexity_mid` and
  `dv01_mid` at the yield to worst, holding the path, so a book's DV01 and duration limits
  read it. A move far enough to change the worst path is not in them. It publishes no
  OAS and no CS01. A request-time quote carries `ytw`, the duration, convexity and DV01.
- `GET /api/v1/quotes/:id` takes `level` (a decimal yield to worst) or `market_price`.
  Its `pricing_rule` report names the workout model and the level.
- These callables are not counted against the cap of 8 callables valued on HW1F trees.
  A configuration holding more on trees is refused at validation. A rule, its end, or a
  revision committed later can still put more there. Then the first 8 by instrument id
  are valued, and each callable beyond them fails every measure with `SOLVER_LIMIT`,
  saying why, whatever its quote. The runtime keeps running. A callable whose rule no
  longer applies is not counted, and `POST /api/v1/runtime/valuation` refuses the same
  callables in a supplied snapshot.
  A callable with no rule, or one quoted otherwise, stays on HW1F, so committing a
  `price` rule on a callable moves it off HW1F: it no longer publishes OAS, effective
  duration and convexity, or PV01.

A floating rate note whose rule quotes it by `discount_margin` is valued from its margin
by its own model, `convex-floating-dm-v1`, in Live and at request time.
- From a margin it prices the note at that margin over the frozen projection, through
  `convex::library` (`Bond` `Price` with a discount spread); from a clean price it solves
  the margin, as for a note with no rule. Each inverts the other.
- It publishes `clean_price_mid`, `dirty_price_mid`, `accrued_interest` and
  `discount_margin_mid`, which is the margin as quoted, and the margin's `cs01_mid` and
  `spread_duration_mid` (loss per 100 for a basis point up in the margin, holding the
  projection, and that times 10,000 over the dirty price, in years). Its `dv01_mid` is
  its curves': the loss per 100 for a basis point up in its discount and projection
  continuous zeros together, at the margin, with every rate not yet published projected
  again; `effective_duration_mid` is that times 10,000 over the dirty price. A book's
  DV01, CS01 and duration limits read them. It reads the discount and projection curves
  and the note's fixings, as from a price.
- A margin is from -2,000 to 5,000 basis points, inside the margin solver's domain, so
  the price at any margin solves back to it.
- `GET /api/v1/quotes/:id` takes `level` (basis points of margin) or `market_price`. Its
  `pricing_rule` report names the note's model and the level.
- A note with no rule, or a `price` rule, is quoted by price: its quote's spread is never
  read as its margin.

A callable whose rule quotes it by `oas` stays on HW1F trees, `convex-optional-hw1f-v1`,
and is priced from its OAS, in Live and at request time.
- From an OAS it prices the callable at that spread over the discount curve, through
  `convex::library` (`OptionalBond` `Price`), then its effective risk at it; from a clean
  price it solves the OAS, as for a callable with no rule. Each inverts the other.
- It publishes what a callable with no rule publishes, and `oas_mid` is the OAS as
  quoted. It reads the discount curve, as from a price, so in Live a curve revision
  values it again.
- An OAS is from -500 to 5,000 basis points, the OAS solver's bracket, so the price at
  any OAS solves back to it. A price whose OAS is beyond the bracket, as a distressed
  callable's is, with a rule or none, still publishes its clean and dirty price and
  accrued; `oas_mid` and the effective risk fail with `SOLVER_LIMIT`, saying why.
- `GET /api/v1/quotes/:id` takes `level` (basis points of OAS) or `market_price`. Its
  `pricing_rule` report names the HW1F model and the level.
- In Live its plan reads `mid_spread` from the levels' source, as a note's margin is
  read, and a quote that declares it is read and judged by it, even beside a price. A
  callable under the rule whose feed sends only a price
  fails each measure for its missing OAS. It counts against the cap of 8 callables on
  HW1F trees.

At request time, a level for a callable or a note quoted by its own model's level is
checked against its method's range before it is valued, and refused with 400 outside it,
as a bullet's level is.

A bond revised after its rule was committed, so that the rule no longer applies to it
(for example, a callable under an `oas` rule revised to American calls or to a bullet),
is refused at request time with 400 `INVALID_INPUT`, by a level or a price, on the quote
routes, alone and in a batch, and in the calculator by every method, before anything is
valued. In Live each of its measures fails, saying why, whatever its quote. A commit of a
bond's terms does not check the rule in force for it.

A rule or set is ended by committing a version with `effective.until` through the same
routes; the end may be later than the commit. After it, the version before does not come
back (see [the reference master](../convex-ports/REFERENCE_MASTER.md) for how versions
are selected, and how to correct history), and a later version with a new start revives
the rule or set. A bond whose rule ended is quoted by price. A bond whose rule names an
ended set is refused, naming the set, whether asked by level or by price, and a compile
refuses a rule naming it. A running Live runtime applies an end at its next activation
whose cutoff is after the end; until then it still prices under the rule. A rule version
that has ended by its commit is not checked against its bond's current terms, so a rule
can be ended after its bond is deleted or changed.

`GET /api/v1/quotes/:id` takes `level` in place of `market_price` for a bond whose rule
quotes it by one. The unit is the rule's: a decimal yield (`level=0.0612`), or basis
points of spread (`level=125`). The engine's level stage turns the level into a clean
price through `convex_analytics::bond_quote::price_from_level`, the definitions the
router publishes, and the router then values that price as it values any other. So a
yield or spread level comes back unchanged in `ytm_mid`, `z_spread_mid` or the
benchmark's yield plus the spread, which is `ytm_mid` for a bond paying semi-annually.
A missing or unusable input is refused by name; nothing is substituted.

- **Benchmark yields come from the Live runtime.** Each benchmark security's yield is
  its street yield at the request's settlement, from its clean price mid in the Live
  runtime's current record. That record must value the version the set pins and be of
  a quality the books accept from Live results: `Valid`, or `Demo` where the
  configuration accepts demonstration data. A partial result is used if it carries a
  clean price. Quotes are not stored, so a
  security the runtime does not value, a stale or unaccepted record, or a record newer
  than the request's `known_at` refuses with 422 and the security's tenor.
- **Benchmark identifiers.** Each benchmark security needs a valid CUSIP or ISIN, check
  digit included, because the pure crate's government security record carries one. A
  set commits without checking this; a quote against it is refused, naming the tenor,
  until the identifier is corrected. The same holds for two securities maturing on the
  same day.
- **Refusal bodies** name a benchmark by its tenor in the set, never its instrument id,
  and carry no price: error bodies are not checked against the caller's entitlements.
- **G-spread.** When the rule names a set, `g_spread_mid` interpolates the set's
  securities, linear in time, for a bond maturing inside their maturities. Outside them
  it is not extrapolated: the report carries `g_spread_refused` instead. A
  `market_price` request on such a bond reads the set too, so the G-spread is
  published.
- **Width.** A rule may carry a `width`, the two-way's width by trade size in the unit
  its method quotes: `price_points` or `thirty_seconds` for `price`, `basis_points` (of
  yield or of spread) for the others. For example
  `{"unit": "basis_points", "buckets": [{"max_face": "1000000", "width": "4"}, {"width": "6"}]}`:
  4 bp wide up to 1mm face, 6 bp above. Values are exact decimal strings; a bucket holds
  trades up to its `max_face`, inclusive, bounds ascend, and only the last has none.
  - The width is the full bid-to-ask distance, so each side lies half of it from the
    mid. A price falls to its bid; a yield or spread rises to it.
  - A request carries no trade size, so it takes the first bucket.
  - It widens what the rule quotes: the `level` of a level-quoted bond, or the
    `market_price` of a bond quoted by price. Each side's level is priced as the mid's
    is, and the router values the bid and ask prices, so `ytm_bid` and `z_spread_ask`
    are at the sides' levels. A Treasury at 98-08, a 32nd wide, is 98-07+ bid and 98-08+
    offered, exactly.
  - A `price` rule's width replaces the configuration's percent-of-price width for that
    bond. With no width, a bond quoted by price keeps the configuration's, and a
    level-quoted bond is quoted mid only.
  - A `market_price` sent for a level-quoted bond is quoted mid only: there is no level
    to widen.
  - A Live runtime publishes mid measures only, so it does not apply the width.
- **The report.** The body adds `pricing_rule`: the stage's `model`
  (`convex-level-price-v1`), the rule's `version` and `method`, the `level`, the
  `clean_price_mid` it gave, the set's `benchmark_set_id`, `version` and each security's
  `tenor`, Live price and snapshot, the `benchmark` a spread was quoted to with its
  `tenor` and `ytm`, the semi-annual yield the spread was added to, and, when the
  rule's width applied, `two_way` with its `unit`, `width` and the `bid` and `ask`
  levels in the rule's unit. Headers carry
  `x-convex-pricing-rule-version` and `x-convex-benchmark-set-version`. Each benchmark's
  `instrument_id` is in the body, so the caller needs entitlement to it. A callable or
  floating rate note may have a `price` rule; its quote carries the same report.
- **Refusals.**
  - 400: both inputs, or a `level` for a bond with no rule or a `price` rule.
  - 422: neither input.

`POST /api/v1/quote` and each `POST /api/v1/batch/price` item also take `level` in place
of `market_price`. They price inline terms under the stored rule, as
`GET /api/v1/quotes/:id` prices the stored bond, with the same clean price and the same
`pricing_rule` report. `POST` also sends the same headers; a batch carries each report
in its quote.
- **Only terms equal to the stored ones.** The rule applies when the inline terms equal
  the bond's stored terms at `known_at`. Other terms are quoted by price, and a `level`
  for them is refused (400).
- **Only under a configuration.** With supplied curves (a what-if), or with no
  configuration and no runtime (yield-only), no rule is read, and a `level` is refused:
  422 `INVALID_INPUT` on `POST`, that item's error in a batch.
- **Without a mark** the stage does not run, and the quote is as it was.
- **A `market_price` reads the rule's set too,** for the G-spread. A benchmark without
  a usable Live price refuses that request, or that batch item, naming its tenor.
- **A batch reads each benchmark set once.** A refusal is that item's error. The report
  names each benchmark's `instrument_id`, by price as by level, so a caller not entitled
  to one is refused the whole response (403), as on `GET`.
- **Width.** A bond whose rule quotes it by a level takes no percent-of-price bid/ask
  width, whether it is sent a level or a price.

**In a Live runtime** a bond with a rule is priced from its own quote under that rule,
and each benchmark security of its set is valued beside it, so their quotes are in
every snapshot.
- **Levels are quotes.** A bond quoted by a level reads its rule's field (`mid_yield`,
  or `mid_spread` for a Z or benchmark spread) from its quote, posted to
  `POST /api/v1/market/quotes` like any other, or marked by the desk through
  [`POST /api/v1/market/levels`](#desk-levels) when the server names the levels'
  source as the desk's. The compiled configuration names where levels come from (see
  `CONFIGURATION.md`). A `manual` level is the desk's own mark and
  is judged `Valid`; a `manual` price, or a `manual` quote on a benchmark, stays
  `Indicative`.
- **One tick, one price for each benchmark.** The stage reads each benchmark's clean
  price mid from its quote in the snapshot being valued, and each benchmark's yield is
  solved once for each price and shared by every bond quoted to it.
- **A benchmark tick reprices exactly the bonds quoted to it.** A bond's inputs are its
  own quote and its benchmarks' quotes, so a stale benchmark makes those bonds stale and
  no other. A level is judged by its own age; quote skew is measured among its
  benchmarks' quotes.
- **`g_spread_mid`** is a runtime measure, published for a fixed bullet whose rule names
  a set it matures within; it is not asked of any other bond, so their results stay
  complete.
- **One bond's rule fails only that bond.** A set not in force, a benchmark the runtime
  does not value at the version its set pins, or a quote without the rule's field fails
  that bond's result, naming a benchmark by its tenor.
- **Rules are pinned with the references at each activation.** A rule or set change
  reaches a running Live runtime at its next activation. A roll to a Treasury the
  runtime does not value changes the universe, which is restart-required.

### The dated swap

A pricing configuration may name a `dated_swap`, the swap a yield-yield asset swap spread
is taken against:

```json
"dated_swap": {"convention_id": "usd-sofr-ois",
               "collateral_agreement": {"id": "usd-csa", "version": 1}}
```

- **Its terms are a rates convention's**, read at the cutoff: two legs, one fixed and one
  floating on a rate index. A Live runtime reads it when it pins its references, and
  again on a new activation or a calendar revision, as it reads benchmark sets. For each bond it runs from settlement to the bond's maturity,
  as [BOND-QUOTES](../../docs/BOND-QUOTES.md#yield-yield-asset-swap-spreads) describes. The
  collateral agreement is recorded, not checked, since no master holds agreements.
- **A term index resets by `term_resets`:** `tenor_months` (1 to 12), `rate_period`
  (`ResetInterval` or `IndexTenor`), `reset_adjustment`, `fixing_adjustment`,
  `index_end_of_month` and `index_end_adjustment`. Over a reset interval the index end
  is unadjusted and not end of month. An overnight index takes none.
- **The compile refuses** a dated swap whose convention, index or a calendar is not in
  force at the cutoff, or whose convention is not two such legs (`convex-config compile`,
  see [CONFIGURATION](../convex-engine/CONFIGURATION.md)). It also refuses one whose index
  is not in the currency of every bond the configuration prices, or a term index without
  reset rules. The configuration's swap curve must project that index in its currency,
  and its discount curve discount that currency, collateralized in it, as the swap is
  priced. A rule quoting by `asset_swap_yield_yield` needs a dated swap. A configuration not compiled is not checked: a swap whose records are missing
  fails only the two measures.
- **Two measures** are published for each plain bullet when the configuration names a
  dated swap and the plan asks for them: `asw_yield_yield_mid` in basis points, and
  `dated_swap_rate_mid`, the swap's par rate, a decimal as a yield is. They are not in
  the default measures. The calculator and `GET /api/v1/quotes/:id` report them for a
  bullet whenever the configuration names a dated swap, and score the quote 75 when
  they fail, as when another mid measure fails. An RFQ for a bond quoted by the spread
  prices it on the swap at the request's settlement, and one whose swap is not priced is
  refused with the swap's reason. Asked of a runtime, the two measures read the swap
  curve, so a stale swap curve fails the bond's whole result, as asking `asw_mid` does.
- **Fixings.** The swap reads its index's fixings as a floating rate note does, and a
  new fixing revalues the bonds whose swap reads it. A due fixing that is missing fails
  only the two measures, or the whole result of a bond quoted by the spread; so does a
  fixing the holder is not entitled to, since no quality would mark it. In a runtime
  result a carried fixing makes the two measures no better than `Indicative`, and every
  measure of a bond quoted by the spread. Otherwise the swap's fixings do not judge the
  bond's measures. A request-time quote prices on the carried fixing and does not mark it.
- **Lineage.** A result that read the swap names its convention, rate index and
  calendars among its input versions.

### The cross-currency basis swap

A pricing configuration that names a [dated swap](#the-dated-swap) may also name a
`cross_currency_basis`, the basis swap that brings a yield-yield spread into another
currency, the bond's funding currency:

```json
"cross_currency_basis": {"convention_id": "eurusd-estr-sofr",
                         "collateral_agreement": {"id": "usd-csa", "version": 1},
                         "bond_discount_curve": "D.OIS",
                         "funding_discount_curve": "D.EURUSD",
                         "funding_projection_curve": "P.ESTR"}
```

- **Its terms are a rates convention's**, read as the dated swap's are: two legs on one
  calendar, each floating on an overnight index, in two currencies. For each bond it runs
  from settlement to the bond's maturity. The bond currency's leg projects on the
  configuration's swap curve.
- **A configuration that names a basis and no dated swap is refused when it is saved.**
- **The compile refuses** a basis:
  - whose convention, an index or a calendar is not in force at the cutoff, or whose
    convention is not two such legs;
  - whose bond leg pays another index, or another version of it, than the dated swap's
    floating leg;
  - whose two discount curves do not each discount their own leg's currency, both under one
    collateral currency, that of one of the legs;
  - whose resetting leg is not the collateral currency's;
  - whose funding projection curve does not project the funding leg's index.

  Its three curves join the configuration's required curves. A rule quoting by
  `cross_currency_asset_swap_yield_yield` needs a basis.
- **Two measures**, each in basis points to 0.0001, are published for each plain bullet when
  the plan asks for them: `xccy_asw_yield_yield_mid`, and `xccy_funding_leg_basis_mid`, the
  par spread on the funding currency's leg. The first is `asw_yield_yield_mid` plus the
  second. For a bond in the currency the market quotes the basis on, that sign is the
  opposite of the quote's. The calculator, `GET /api/v1/quotes/:id` and an RFQ treat them as
  the dated swap's.
- **What a failure costs.** A change to one of its curves or fixings values the bond again.
  The funding curves do not judge the bond: a stale or invalid one, or a fixing of either
  leg that is missing or not entitled, fails only the measures read from the basis swap, or
  the whole result of a bond quoted by the spread. At request time a missing funding curve
  does the same. In a runtime, a configured curve that is not stored or does not build
  still fails the snapshot, as any does. A curve of lower quality, and a carried fixing,
  lower only what is read from the swap.
- **Lineage.** A result that read it names its convention, both indices, their calendars and
  its curves.

### Desk levels

With `desk_level_source` set, the desk marks the levels of the bonds the Live plan reads
from that source, the configuration's `levels.source`. The two are separate settings,
so they must name the same source. `market_data_set_id` names the market data set the marks are
saved in.

```json
{"source": "desk",
 "levels": [{"instrument_id": "BOND-001", "field": "mid_spread", "level": "125.5"}]}
```

- **A mark is saved.** `POST /api/v1/market/levels` saves each level as a
  [market override](../../docs/MARKET-OVERRIDES.md) of its bond, in force until the set's
  next weekday cutoff. It survives a restart. The runtime prices it as the desk's own mark
  (`Valid`), whatever its age. 202 means saved: the bond's result arrives on the stream.
  A level is absolute, so a retry marks the same level again.
- **Approval.** Marks apply at once by default. Where an approval policy needs a second
  trader, 202 answers `accepted: 0` and `proposed` with the number waiting.
- **One writer.** The quote ingress refuses a feed's event on the desk's source (422, row
  code `DESK_LEVEL_SOURCE`). Marks are saved one batch at a time, so two pages marking at
  once cannot interleave.
- **Checked against the rule in force.** Each level must be for a bond the plan reads
  from the desk (`NOT_DESK_QUOTED`), in its rule's field, `mid_yield` for a decimal
  yield or `mid_spread` for basis points (`WRONG_LEVEL_FIELD`), and within its method's
  range, as a quote by level checks it (`LEVEL_OUT_OF_RANGE`). Any refused row refuses
  the batch with 422 `QUOTES_REJECTED`, listing the first 64 rows; nothing is marked.
- **400** for a body that is not this shape, a level that is not an exact decimal
  string, another source, no level or more than 256, or a bond twice. **413** for a body
  over the request bound. **503** when the server takes no desk levels.
- **Reading back.** `GET /api/v1/market/levels` lists every bond the desk quotes, in
  instrument id order, with its `field` and its `mark` in force (`level` as sent,
  `marked_at` and `expires_at`), `null` without one.
- **Startup** refuses `desk_level_source` without a Live runtime or a `market_data_set_id`, a
  source the plan reads no level from, and one it reads anything else from, such as a price.
- **Access.** A mark needs the `trader` role (`LevelWrite`) on market data, scoped to each
  bond and to the source the body names, as a feed's quote is. Reading the marks back lists every
  desk-quoted bond, so it needs `MarketRead` with wildcard grants on instruments and
  sources, as runtime results do.

### Market data observations

`POST /api/v1/market/observations` admits rates-family observations: schema 2 quote
events keyed by [market data key](../../docs/MARKET-DATA-KEYS.md) and source, each naming
the binding version it was normalized with. A batch of 1 to 256 is admitted whole only
when every event's key has a definition in force at its source time, its source has a
binding at that version, and its sides and units are the definition's; otherwise 422
`OBSERVATIONS_REJECTED` lists the first 64 rows. 202 returns each event's outcome
(`applied`, `duplicate`, `out_of_order`, `recovery_required`, `invalid`, `control`).
`GET /api/v1/market/observations?market_data_key=…[&source=…]` reads each source's last
value. A value is stale once older than its [market data rule's](../../docs/MARKET-DATA-RULES.md)
age limit, or one day where no rule applies. Observations are kept in memory only, like Live
quotes, and nothing prices from them yet. Posting needs `CurveWrite` on market data, scoped to each event's key
(`observable`) and source; reading needs `MarketRead` on the key it names, and on the
source when it names one; each source in the reply is checked as well.

### The bond calculator

`POST /api/v1/bonds/:instrument_id/calculate` answers "given this level, what are the
others" for a stored bond. It is read-only and stores nothing.

```json
{"method": {"kind": "benchmark_spread", "tenor": "10Y"}, "level": "125",
 "settlement_date": "2026-10-06", "known_at": "2026-10-06T15:00:00Z"}
```

- **Any method, whatever the rule quotes.** `method` is a rule's method, and `level` is
  in its unit: a clean price per 100 for `price`, a decimal yield for `yield`, basis
  points for `z_spread`, `asset_swap_par`, `asset_swap_proceeds`,
  `asset_swap_yield_yield`, `cross_currency_asset_swap_yield_yield`, `benchmark_spread`,
  `discount_margin` and `oas`. A spread-quoted bond can be calculated from a yield, and a
  bond with no rule from a yield or a Z-spread.
- **The same stage and context as a quote.** The level is priced as
  `GET /api/v1/quotes/:id` prices it, under the configuration (`configuration`, or the
  runtime's) and the curves current at `known_at` (now when absent). From the rule's own
  method and level, the measures are those of `GET /api/v1/quotes/:id?level=`.
- **Benchmarks are the rule's.** A `benchmark_spread` is to a security of the set the
  bond's rule names, and `g_spread_mid` is over that set, as for a quote. A bond whose
  rule names no set is refused a benchmark spread, and so is a tenor the set lacks.
- **Mid only.** The calculator values the one level it is sent: no bid or ask, from the
  rule's width or the configuration's.
- **Floating rate notes.** A note is calculated from a `price`, or from a
  `discount_margin` when its rule quotes it by one, since the runtime reads a note's
  margin in its rule's field. It is valued as `GET /api/v1/quotes/:id` values it, by the
  runtime's request valuation over the configuration's discount and projection curves and
  the note's fixings, so a server without a runtime refuses it (422
  `UNSUPPORTED_PRODUCT`). A measure the note's model cannot give is reported in
  `measure_errors`, as the quote route reports it.
- **Callables by OAS.** A callable the HW1F model values is calculated from an `oas` on
  its HW1F trees, whatever its rule, as `GET /api/v1/quotes/:id` values it, by the
  runtime's request valuation over the configuration's discount curve; a server without a
  runtime refuses it (422 `UNSUPPORTED_PRODUCT`). Under a `price` or `yield` rule the
  reply's `pricing_rule` names the HW1F model it was valued on, though Live values the
  callable on its workouts. By a `price` or a `yield` it is still calculated on its
  workouts.
- **Callables on their workouts.** A callable is calculated from a `price` or a `yield`
  to worst, whatever its rule quotes, with the workout model of
  `GET /api/v1/quotes/:id`. It needs no runtime and reads no curve, and a spread method
  is refused. From the rule's own method and level, or from a price, its measures are
  those of `GET /api/v1/quotes/:id`. Every workout's yield must lie between -90% and
  500%. From a yield to worst that is checked at the price to worst, so a deeply
  distressed callable whose near call yields more is refused (422) here though the
  quote prices it.
- **Perpetuals.** A perpetual is calculated from a `price` or a `yield` to worst,
  whatever its rule quotes, with the perpetual model of `GET /api/v1/quotes/:id`. It
  needs no runtime and reads no curve, and a spread method is refused. Its
  `g_spread_mid` is over its rule's set at the worst call, and `pricing_rule` says why
  when none is given.
- **The reply** is the bond's model's measures at the level: the router's for a bullet
  or zero, for a callable on its workouts or a perpetual its clean price, accrued, dirty
  price and `ytw`, for a callable by OAS its HW1F measures (clean price, accrued, dirty price,
  `oas_mid`, effective duration and convexity, PV01), and for a note its clean price,
  accrued, dirty price and `discount_margin_mid`; a callable by OAS and a note come with
  the unpublished `snapshot` they were valued from, and a callable by OAS with its
  `option_model`. It adds:
  - `input`: the `method` and `level` sent, and for a benchmark spread the `benchmark`
    it was quoted to, with the `ytm` it was added to;
  - `pricing_rule`, when the bond has a rule: its `version` and `method`, and the set as
    read, with each security's Live price;
  - for a bullet, zero or callable on its workouts, `workouts`, each date the bond can be
    redeemed at with its `yield`, and `worst`, the workout of lowest yield. A note has no
    yield to a redemption date, and a callable by OAS is valued on its trees, so neither
    has them.
    - A fixed bullet or zero is redeemed at maturity only, so its one workout is
      maturity, at `ytm_mid`.
    - A callable lists each call whose notice can still be given, with its
      `call_price`, then maturity, in date order. Each yield is at the clean price, so
      from a yield to worst the worst's yield returns the level to the solver's
      tolerance. Its `worst` adds the `years` to it, under the bond's day count.
    - A perpetual lists each call through its `horizon`, which the reply carries, then
      `{"kind": "perpetuity"}` with no date.
  - The headers of `GET /api/v1/quotes/:id`: the reference, configuration, activation,
    curve, rule and set versions read, and the cutoff.
- **Which bonds.**
  - Fixed bullets with no embedded terms, by any method, and zeros by price only.
  - Callables with European or Bermudan fixed-price calls, at most 128, and no other
    embedded terms.
  - Floating rate notes, by price or by their rule's margin.
  - Callables by an OAS, whatever their rule, when the HW1F model values them.
  - Perpetuals, by price or by yield to worst.
  - Any other bond, such as an American callable by price, is refused with 422
    `UNSUPPORTED_PRODUCT` before anything else is read.
- **Access.** As `GET /api/v1/quotes/:id`, with the `calculate` action: the reply names
  each benchmark's `instrument_id`, so the caller needs entitlement to it.
- **Refusals.**
  - 400 for a malformed body, an unknown field, a level out of its range, a method the
    bond is not calculated by (such as a margin for a note its rule quotes by price, or
    an OAS for a callable the HW1F model does not value), or a callable's settlement on a
    day nothing settles on.
  - 404 for a bond not stored at `known_at`.
  - 413 `CAPACITY_EXCEEDED` for a body over 64 KiB.
  - 422 for a benchmark without a usable Live price, naming its tenor, a callable whose
    conventions the workout model does not value (`UNSUPPORTED_PRODUCT`, such as
    ACT/ACT ICMA), or one whose workouts cannot be solved.

## Books and portfolios

A book is a durable, versioned position snapshot owned by an external book management
system. It is a `MasterKey::Book` resource in the same reference repository as bonds, so it
inherits compare-and-set versions, immutable history, idempotency receipts, atomic redb
commits and `convex-redb backup`. No other store exists.

| Route | Result |
| --- | --- |
| `PUT /api/v1/books/{book_id}` | Full snapshot. 201 on version 1, 200 on a replace, 422 with per-row errors, 409 on a version or key conflict, 413 over the bound, 409 `WATCHED_BOOKS_EXCEEDED` when it revives a retired book with a close and 64 books are watched |
| `GET /api/v1/books?limit=&after=` | Summaries by book ID, at most 500 per page; `next_after` resumes |
| `GET /api/v1/books/{book_id}` | Current version, pinned in `ETag` |
| `GET /api/v1/books/{book_id}/versions/{v}` | One immutable version |
| `GET /api/v1/books/{book_id}/history?from=&limit=` | Version summaries, oldest first, at most 500 per page |
| `POST /api/v1/books/{book_id}/retire` | Retire the book: 204 with the new version in `ETag`; 409 `BOOK_RETIRED` if it already is, `BOOK_NOT_STARTED` if its snapshot starts later |

`Idempotency-Key` is required on every write. On `PUT`, an absent `If-Match` creates the book
and conflicts if the ID was ever used; a present `If-Match` replaces exactly that version. A
retry with the same key and body returns the original receipt; the same key with another body
conflicts. A snapshot holds at most 1,000 positions (`MAX_BOOK_POSITIONS`): a book is
serialized four times in one redb transaction against its 8 MiB budget, and 1,000 rows is also
below the 1,024 distinct-identity ceiling of the HTTP entitlement scan.

Each row gives `instrument_id` or an external `identifier` (`isin`, `cusip` or a `provider`
namespace for BMS keys), a `quantity`, an optional `unit` (`face`, default, or `units`), and an
optional exact `reference_version`. External identifiers resolve through the identifier
mappings at the time of the request; unknown or ambiguous identifiers are rejected, never
guessed. Every row must resolve or nothing commits, and the 422 body lists each failed row
as `{index, code, reason}` (the first 100 are reported). The 2xx body adds `resolutions` with
the instrument and mapping versions consumed. Delta and fill ingest are not supported.

Books are written only through these routes, which start each snapshot at its commit time:
a reference transaction or import that names a book is refused (403
`BOOKS_ROUTE_REQUIRED`). One that also names a limit set, proposal or acknowledgements gets
`LIMITS_ROUTE_REQUIRED`, and one that names a close `BOOK_CLOSE_ROUTE_REQUIRED`; each is
checked before the book, in that order.

Retiring needs `If-Match` with the current version. It writes a new version that keeps the
positions and closes the snapshot's interval at the commit time (`effective_until`). A
retry after a lost response sends the same `Idempotency-Key` and the same `If-Match`, the
version it retired, and gets the original 204 and `ETag`; a new attempt finds the book
retired (409 `BOOK_RETIRED`). The
book stays readable, listed and in its history. Until a new snapshot revives it (`PUT` with
`If-Match` naming the retired version), a retired book:
- is refused by analytics by book, the limit status and the pre-trade check, and by limit
  proposals, approvals and acknowledgements (409 `BOOK_RETIRED`). Analytics still value a
  version before the retirement named by `version`. The book's limits and records stay
  readable; a set that clears its limits is still taken, which frees its place among the
  64 watched books, and a proposal or an acknowledgement can still be withdrawn;
- is not watched by the limit monitor;
- is not found by a configuration compiled at a cutoff after the retirement: a selection
  whose `known_at` and `as_of` are both after it. One with an earlier cutoff still finds
  the snapshot before it.

`POST /api/v1/portfolio/analytics` also accepts `{"book_id": "...", "version": n}` instead of
inline positions. It requires a complete runtime result for every position, `Valid`, or `Demo`
under the demo profile, and otherwise refuses the whole request (422
`BOOK_RESULTS_UNAVAILABLE`, naming the missing instruments and the pinned book version); it
never returns a partial portfolio. The runtime results reach the analyzer as quotes valued for
the runtime plan's settlement date, in each priced instrument's currency. To cover the
analytics, the configuration must request `clean_price_mid`, `accrued_interest`, `ytm_mid`,
`modified_duration_mid`, `convexity_mid`, `dv01_mid` and `z_spread_mid`. Callables publish
OAS measures and floating rate notes publish discount-margin measures, not
yield-to-maturity ones, so a book that holds either is refused. It also refuses
with 422:

| Code | When |
|---|---|
| `BOOK_CURRENCY_REQUIRED` | The book names no reporting currency |
| `UNSUPPORTED_QUANTITY_UNIT` | A position is held in units; no unit-to-face conversion is defined |
| `BOOK_ANALYTICS_REFUSED` | The analyzer refuses the inputs, for example a missing measure or a foreign-currency position |

Other portfolio analytics routes take inline positions only.

### Book limits

A book's limits are one versioned limit set per book (`MasterKey::LimitSet`), in the same
reference repository, with the same compare-and-set versions, history, idempotency receipts
and backup as books. A set holds at most 64 limits; the measures, bounds, warning bands and
statuses are described in [the engine's limits guide](../convex-engine/LIMITS.md).

| Route | Result |
| --- | --- |
| `PUT /api/v1/books/{book_id}/limits` | Propose a complete set: 202 with the proposal. Under local development it commits at once: 201 on version 1, 200 on a replace |
| `POST /api/v1/books/{book_id}/limits/proposal/approve` | A second subject commits the open proposal: 201 or 200 with the set |
| `POST /api/v1/books/{book_id}/limits/proposal/withdraw` | Close the open proposal without committing it: 200 |
| `GET /api/v1/books/{book_id}/limits` | The current set, pinned in `ETag` |
| `GET /api/v1/books/{book_id}/limits/versions/{v}` | One immutable version |
| `GET /api/v1/books/{book_id}/limits/history?from=&limit=` | Version summaries, oldest first, at most 500 per page |
| `GET /api/v1/books/{book_id}/limits/proposal` | The latest proposal, open or closed, pinned in `ETag` |
| `GET /api/v1/books/{book_id}/limits/status` | Each limit evaluated now against the current Live results |
| `POST /api/v1/books/{book_id}/limits/check` | Each limit evaluated now as if proposed position changes were applied; nothing is stored ([the pre-trade check](#the-pre-trade-check)) |
| `GET /api/v1/books/{book_id}/limits/records?after=&limit=&limit_id=` | The book's recorded status changes after a record id, oldest first, at most 1,000 a page; with `limit_id`, only that limit's ([records](#records)) |
| `POST /api/v1/books/{book_id}/limits/acknowledgements` | Acknowledge one limit in breach or unknown, until an expiry: 201 ([acknowledgements](#acknowledgements)) |
| `POST /api/v1/books/{book_id}/limits/acknowledgements/withdraw` | End the acknowledgement in force for one limit: 200 |
| `GET /api/v1/books/{book_id}/limits/acknowledgements` | The acknowledgements in force now, with the current version in `ETag` |
| `GET /api/v1/books/{book_id}/limits/acknowledgements/versions/{v}` | One version as written |
| `GET /api/v1/books/{book_id}/limits/acknowledgements/history?from=&limit=` | Version summaries, oldest first, at most 500 per page |

Every write needs `Idempotency-Key`, and the `risk_manager` role (see [access](ACCESS.md)).
The pre-trade check writes nothing and needs neither.
On `PUT`, `If-Match` names the limit set version the change replaces, and is absent only for
a book's first set; the book must exist. The proposer and the approver each hold every
instrument the new limits and the current set name, since a change drops any limit it
leaves out. A new proposal replaces an open one, so the caller must also hold each
instrument the open one names, as for withdraw. The proposal's history keeps every
version. Approve and withdraw take the proposal version in
`If-Match`. Approval commits the set and closes the proposal in one transaction. The set
records who proposed and who approved it, as configuration records an actor: `access:` and
the credential's digest. Under `access.mode = local_development` requests carry no subject,
so a change commits in one step, recorded as `local-development`.

| Code | When |
|---|---|
| 403 `LIMIT_SELF_APPROVAL` | The approver is the proposer |
| 409 `VERSION_CONFLICT` | `If-Match` does not name the current set (on `PUT`) or the current proposal (on approve or withdraw), or the key was used with another body |
| 409 `LIMIT_PROPOSAL_CLOSED` | The proposal was already approved or withdrawn |
| 409 `LIMIT_SET_CHANGED` | The set moved after the proposal was made |
| 409 `LIMIT_EXCESS_EXPIRED` | An excess the proposal adds or changes has expired by its approval |
| 409 `WATCHED_BOOKS_EXCEEDED` | 64 other books are already watched: each with a non-empty set, or in force with a [close](#desk-closes-and-pl-since-the-close). An empty set takes no place |
| 403 `LIMITS_ROUTE_REQUIRED` | A reference transaction or import names a limit set, proposal or acknowledgements, or a commit receipt read holds one: only these routes write and read them |
| 404 `LIMIT_NOT_FOUND` | An acknowledgement names a limit the current set does not hold |
| 404 `LIMIT_ACKNOWLEDGEMENT_NOT_FOUND` | A withdrawal names a limit with no acknowledgement in force |
| 409 `LIMIT_NOT_ACKNOWLEDGEABLE` | The limit, evaluated now, is `within` or `warning` |
| 422 `LIMIT_RECORD_MISMATCH` | An acknowledgement's `record_id` is not a recorded status change of this book's limit |
| 413 `CHECK_TOO_LARGE` | A pre-trade check has more than 256 rows |
| 413 `BOOK_TOO_LARGE` | A pre-trade check would leave the book with more than 1,000 positions, as committing it would |
| 422 `BOOK_ROWS_REJECTED` | A pre-trade check row cannot be applied; `rows` names each one, as for a snapshot `PUT` |

Status names the book and set versions, the time and the snapshots whose results it read.
Each item carries the limit's measure and the bounds it was judged against beside its
`status`, `value`, `member`, `utilisation` and, when `unknown`, its `reason`; a `breach` or
`unknown` item also carries the [acknowledgement](#acknowledgements) in force for it, if
there is one, and a limit with a [temporary excess](#temporary-excess) in force carries it
as `excess`. It reads accepted runtime results as
analytics by book do, but a missing input never refuses the request: a position without an
accepted result, or with one that cannot be read as an analyzer quote, makes each limit that
reads market data `unknown`, and a `face` limit still evaluates. With the configured
measures of analytics by book, plus `cs01_mid` and the `krd_*_mid` tenors that limits read,
status for a 256-position book with 64 limits over every measure took 4.1 ms per request
against 3.8 ms for analytics by book (median, `ci` profile, WSL2 loopback). A Live runtime
values at most 4,096 instruments, and a Captured or Replay one 256.

#### The monitor

While the server serves, a monitor watches every book with a non-empty limit set or in
force with a close (at most 64). It evaluates them as status does, on its own thread, off
the tick path, and each evaluation also gives the book's [summary](#book-summaries):
- after each published tick, every watched book that holds a revalued instrument;
- when a watched book, or any book's limit set or close, commits;
- when a [temporary excess](#temporary-excess) on a watched limit expires;
- every watched book once, on the latest results, when it falls behind either stream. It
  never queues.

It records each status *change* in the audit store, then publishes it (D86): one audit
entry per limit whose status differs from its last recorded one, under the
[clear hold](#the-clear-hold), then one `limit_status` WebSocket message. One evaluation
of a book writes its entries in one transaction (D92), all or nothing, and publishes them
once it commits. An evaluation that changes nothing
records nothing. Each entry has `event_type` `limit_status`, `entity_type` `book`, the book
id as `entity_id`, the new status as `action`, Unix milliseconds as `timestamp`, and the
message's JSON as `details`. The message carries `record_id` (the entry's id), the book and
set versions, `evaluated_at`, `previous` (the last recorded status, or `unevaluated`), the
limit's measure and the bounds it was judged against, its evaluation (`limit_id`, `status`,
`value`, `member`, `utilisation`, `reason`, `excess`), the snapshot ids read and
`monitor_started_at`, and for a `breach`
or `unknown` change the [acknowledgement](#acknowledgements) in force when it was
evaluated. A failed write
records none of the book's changes and keeps their last recorded statuses, so a later
evaluation records them; a book with a failed write is evaluated again within a second,
unless the store was full (below). The [records route](#records) reads them.

The audit store holds at most 1,000,000 entries. Unless `limits.record_retention_days` is
set, it keeps every one (see [retention](#retention)). With no hold, a value that crosses a
bound back and forth records a change each time, at most once per evaluation per limit.
Once the store is full, every change is refused: none is recorded or published,
`convex_limit_status_append_failures_total` counts each change refused, and one error is
logged until a write succeeds again. A book's write that would pass the cap is refused
whole. `convex_audit_entries` reports the entries held: alert at 800,000, and on the
failure counter. The monitor is the audit store's only writer today. A stop is seen
between books, so shutdown waits for one book's commit at most; changes not yet recorded
are restated at the next start.

A restart records each limit's status again, as a change from `unevaluated`, with the new
`monitor_started_at`: a standing breach is restated, not reported as a new one. Each book's
entries are one database commit, so at the bounds (64 books with 64 limits each) the first
evaluation after a start records its 4,096 entries within about 2.2 s here (`ci` profile,
WSL2; 14 to 43 s when each entry was its own commit). Valuations are not slowed meanwhile,
but changes in that window are recorded late. An entry's `details` is about 600 bytes, so a
book's commit is about 40 KB.

With 64 books, each holding all 256 priced instruments with 64 limits over every measure,
one evaluation pass takes about 90 ms whether a tick revalues 1, 64 or 256 instruments,
since each holds every instrument: about 1.4 ms a book. Above about 11 ticks a second the
monitor coalesces ticks. One instrument's valuation hop (quote in to WebSocket frame)
stays at about 1.4 ms with the monitor busy (`ci` profile, WSL2).

At 4,096 Live instruments with 64 books of 1,000 positions (the most a book holds) and 64
limits each, a pass over every book takes 0.3 to 0.58 s, about 5 ms a book, and one over
the 13 or so books that hold one instrument 63 to 173 ms (`ci` profile, macOS). By that
arithmetic the monitor coalesces ticks above about two a second, and a limit's status
can trail its valuation by a pass. One instrument's hop stays at 0.76 to 0.82 ms (median)
while the monitor evaluates all 64 books after each quote, against 0.63 to 0.68 ms with
no book watched.

#### The clear hold

A value hovering at a bound would otherwise record, and publish, a change at every
crossing. So the monitor records a change to a *more* severe status (`within` < `warning` <
`unknown` < `breach`), or a limit's first status, at once, and a change to a *less* severe
one only once the limit has stayed less severe than its recorded status for the hold
(`limits.clear_hold_seconds`, 5 s by default, at most 300). It then records the status of
its first evaluation at or after the hold's end, which may be any less severe status the
limit reached meanwhile. Any evaluation at the recorded status, or one more severe, ends
the hold, and the next clearing waits a whole hold again. The monitor wakes for a hold's
end with no tick or commit, as it does for an excess's expiry; holds run on the monotonic
clock, so a wall clock that steps does not shorten them.

- Status and the pre-trade check read no record, so they show the status of the moment.
  The `limit_status` messages, the records, and the `convex_limit_breaches` and
  `convex_limit_unknown` gauges show a breach until it has stayed clear for the hold.
- Approving an [excess](#temporary-excess) on a breached limit is a clearing, so it is
  recorded once it has held. Its expiry is a breach, recorded at once.
- A restart records every limit at its first evaluation, as before: any status is a change
  from `unevaluated`.
- A hold of 0 records every change at once, as before P18.

Measured (`ci` profile, WSL2): a value crossing a bound about three times a second for 60 s
(178 ticks) recorded 179 changes with no hold, and 2 with the default 5 s (its first
status and the breach), since no return lasted the hold.

#### Retention

With `limits.record_retention_days` set (8 to 3,650 days), the monitor prunes
`limit_status` and `rfq` records older than the period. Unset, every record is kept. A
request for quote is open for 300 seconds at most, so no open one's record is pruned.

- **At start**, after it reads the limit sets and acknowledgements and before it records
  any book, it prunes every record older than the period except those an acknowledgement
  in force names. A store at its cap therefore records the restate that follows, as long
  as some of its records are older than the period. If none are, the restate is refused
  until they age past it; an hourly pass then frees room.
- **Then once an hour**, it also keeps each watched limit's latest record since the start,
  the evidence for its current status. A limit not recorded since the start (its book was
  refused for capacity, or the book does not exist), a limit no longer in its set, and a
  book no longer limited have no latest record to keep, so their records go by age.
- The store never removes its last entry, so the monitor's ids continue after a restart.
- An acknowledgement names a record, so the record it names stays while the
  acknowledgement is in force, and a breach older than the period can still be
  acknowledged: name its limit's latest record. A pruned record can no longer be named
  (422 `LIMIT_RECORD_MISMATCH`).
- Each call removes at most 4,096 records, each with its index key, in one transaction,
  during which every other write to the database waits. An hourly pass makes one call
  between evaluations, so it delays an evaluation by one call at most. The start's pass
  runs whole before the first evaluation. After a call removes anything, a book refused
  for capacity is evaluated again.
- `convex_audit_pruned_total` counts the records removed, and `convex_audit_entries`
  falls with them. Redb reuses the freed pages, so the file stops growing, but it does
  not shrink: `convex-redb compact`, offline, does that.
- A store that cannot remove entries (an `AuditStore` without `prune`) is never pruned,
  and the monitor logs that once.

Measured (`ci` profile, macOS), a full store of 1,000,000 records a month old restarted
with 8 days' retention: the start's prune removed 999,999 in 4.9 s (245 calls, about
204,000 a second), and a watched book's 64 limits were restated right after. A call
takes 20 to 25 ms. Meanwhile an audit append waits a median 16 ms (at most 37 ms), and a
book `PUT` takes 23 ms, against 4 ms with nothing pruning. The valuation hop of a Live
runtime stays at 0.45 to 0.48 ms (median): a Live tick writes nothing to the database,
beyond a counter reservation once every 2^20 revisions. A Replay or Captured runtime
writes a checkpoint for each event, which would wait for the call in progress; that was
not measured. The file kept its size through the prune and through refilling to
1,000,000.

#### Records

`GET /api/v1/books/{book_id}/limits/records?after=&limit=` returns the book's recorded
changes with record ids above `after` (default 0), oldest first, up to `limit` (default
100, at most 1,000). Each record is the JSON of its `limit_status` message, as the monitor
stored it, without `type`:

```json
{"book_id": "BOOK-A", "records": [{"record_id": 41, "limit_id": "net", "previous": "within",
  "status": "breach", "...": "..."}], "withheld": 0, "next_after": 41, "more": false}
```

Pass `next_after` as the next `after`. A reader following new records keeps passing the
last id it has: the monitor assigns ids in order, so it never sees a record twice or misses
one, unless [retention](#retention) prunes a record before the reader reaches it. A cursor
reads across a pruned range without error. `more` says whether the book had records past the page when it was read. A page also
stops before a record that would take it past 3 MiB or 60,000 JSON values, with `more`
true, so that the access layer can check the response whole.

`limit_id` returns only that limit's records: the route reads the book's records in
order and skips other limits' (D107). A request reads at most 10,000 of the book's
records, and `limit` bounds the records it returns, not those it reads. `next_after` is
the last record it examined, so a limit whose records are rare in a busy book can give a
page with no records and `more` true: pass `next_after` on, as for any page. Another
limit's record is skipped and not counted in `withheld`. A record of this limit the caller
cannot read is withheld and counted, as without the filter. A limit no longer in the
set, or never in it, is not refused; its records are read like any other.

The route needs what status needs (see [access](ACCESS.md)): the book, every instrument it
holds and every instrument its current set names. A record can also name an instrument
the book no longer holds: a `face` limit's instrument (on each position, the one that set
the status) and the instruments its reason lists. A record naming one the caller cannot
read is left out and counted in `withheld`, and `next_after` still passes it. A book whose
set is empty, or was never committed, still has its records, until retention prunes them
by age. Without a limit monitor the
route answers 503.

The audit store indexes each entry by book in the transaction that writes it, so a page
reads only that book's records. With 1,000,000 entries in the store (64 books, about
15,600 records each), a page of 100 from the middle of one book's records took 0.16 ms and
a page of 1,000 took 1.78 ms; `query` with the same filter, which reads every entry,
took 1.17 and 1.25 s. Through the route, under local development, the
pages took 0.74 and 5.5 ms (`ci` profile, WSL2).

Reading by limit costs what the route reads, not what it returns. The route reads the
store 1,000 records at a time. Measured on one book of 1,000,000 records, 64 limits in
turn, so each limit has one record in 64 (`ci` profile, macOS, local development, two
runs). Two limits' records were enlarged to reach the page bounds, so the mean record is
about 1,160 bytes:
- A page of 100 of one limit's records took a median of 15.4–16.8 ms. It passed 6,373
  records and fetched 7,000.
- A page of 1,000 stopped at the read bound with 156 records, in 22.1–24.7 ms. A limit
  with no records read the full 10,000 in 21.7–23.4 ms.
- Records of 24 KiB stopped a page at 3 MiB: 128 records, 9,000 fetched, 21.1–22.7 ms.
- Records of about 1,000 values stopped it at 60,000 values: 58 records, 4,000 fetched,
  11.1–11.7 ms.

That is about 2.3 µs a record fetched. The same book without `limit_id` returned 100
records in 0.6 ms and 1,000 in 4.9–5.5 ms. The read bound counts records, not bytes, so
a book of larger records costs more a request.

#### Acknowledgements

A risk manager acknowledges a limit in breach or unknown: the acknowledgement records who
has seen it, until when and why, and changes no bound (D95). The limit stays in breach.

```json
{"limit_id": "net", "expires_at": "2026-11-12T17:00:00Z",
 "note": "desk reducing by Thursday", "record_id": 41}
```

- The limit, evaluated now as status evaluates it, must be `breach` or `unknown`, so
  nothing is acknowledged in advance.
- The expiry is after the acknowledgement and at most seven days after it. The note is
  1 to 1,024 bytes, not blank, with no control character but a line feed.
- `record_id` is optional evidence: it must name a [record](#records) of this book's
  limit, which needs the limit monitor (503 without one).
- One acknowledgement is in force per limit; a new one replaces it.
- It covers every `breach` or `unknown` status of the limit until it expires. It ends
  sooner if it is withdrawn, or if a set version changes or drops the limit: each
  acknowledgement keeps the limit as acknowledged, and is in force only while the current
  set holds it exactly so. A limit dropped and later restored unchanged is covered again.
- Status, the pre-trade check, [records](#records) and `limit_status` messages carry the
  acknowledgement in force on each `breach` or `unknown` limit, as `acknowledgement`
  (`acknowledged_by`, `acknowledged_at`, `expires_at`, `limit_set_version`, `note`,
  `record_id`). An acknowledgement records and publishes nothing of its own (D97): a
  screen sees it on its limit's next change, or by reading status.

A book's acknowledgements are one versioned record per book
(`MasterKey::LimitAcknowledgements`), in the reference repository as its limit set is
(D94). Each version changes one limit's entry and says which, and who: `change` is
`{"action": "acknowledged", "limit_id"}` or `{"action": "withdrawn", "limit_id", "by"}`.
Entries no longer in force are dropped at the next version; the versions keep them.
`GET .../acknowledgements` shows those in force now, with `in_force_at`. A book with none
has an empty list and no version.

Acknowledging and withdrawing need `Idempotency-Key` but no `If-Match`: each changes only
its own limit's entry, so two risk managers acknowledging different limits do not refuse
each other. An exact retry returns the version it wrote, even after the set has changed or
dropped the limit. Either needs what status needs, and `LimitWrite` (the `risk_manager` role) on
the book and on each instrument the limit names; any such subject may withdraw any
acknowledgement. Under local development both are recorded as `local-development`. Reads
need what status needs, and a version's read also each instrument its entries' limits
name.

With 64 limits over every measure on a 256-position priced book, each in breach and
acknowledged with a 1,024-byte note, status took 3.79 ms per request against 3.70 ms for
the same positions with none acknowledged, in the same rounds (median, `ci` profile, WSL2
loopback). The response grew from 15 KB to 91 KB.

#### Temporary excess

A limit may carry an excess: wider bounds until an expiry, with a reason.

```json
{"limit_id":"dv01","measure":{"kind":"dv01"},"lower":"-50000","upper":"50000",
 "excess":{"upper":"65000","expires_at":"2026-12-01T00:00:00Z","reason":"index rebalance"}}
```

It is part of the limit, so it is changed through the set's proposal and takes two subjects,
as widening a limit should.

- Each bound it names widens one the limit has, strictly and on its own side.
- An excess the proposal adds or changes must expire after the proposal and at most thirty
  days after it, or the proposal is refused (400). If it has expired by the approval, the
  approval is refused (409 `LIMIT_EXCESS_EXPIRED`).
- An excess carried forward exactly as the current set holds it is not checked, even if it
  has expired, because a set is replaced whole and a change to one limit carries the others.
- Approving one changes the limit's definition, so it ends the limit's
  [acknowledgement](#acknowledgements). Its expiry does not.

Strictly before its expiry, the limit is judged against the excess bounds, with its warning
band on them. A bound the excess does not name stays the limit's own. Status, the pre-trade
check, records and `limit_status` messages then show the bounds judged as `lower` and
`upper`, so they always sit beside the value they were compared with, and carry `excess`:
`base_lower`, `base_upper` (the limit's own bounds), `expires_at` and `reason`. From its
expiry the limit is judged against its own bounds and carries no `excess`. An expired excess
stays in the set, inert, until a later version removes it.

The status stays one of the four. Approving an excess on a breached limit is a status change
(`breach` to `within` or `warning`), recorded and published with the excess as evidence, and
its expiry is the change back: the monitor wakes for it, with no tick or commit. A wall clock
that steps back would otherwise apply an expired excess again, so the monitor treats one it
has seen expire as expired for the rest of its run.

#### The pre-trade check

`POST /api/v1/books/{book_id}/limits/check` answers what status would say if proposed
changes were committed (D88). It stores nothing: no book version, audit entry or
`limit_status` message, and no `Idempotency-Key` or `If-Match`.

```json
{"changes": [
  {"instrument_id": "BOND-001", "quantity": "-250000"},
  {"identifier": {"kind": "isin", "value": "US0000000001"}, "quantity": "1000000", "rating": "A"}
]}
```

A row takes the grammar of a book snapshot row (`instrument_id` or `identifier`,
`quantity`, and optional `unit`, `reference_version`, `sector`, `rating`), at most 256 of
them, each instrument once. Its `quantity` is signed and added to the held position: it is
a trade, not a new holding (D89).
- A row for a held instrument changes only its quantity. A `unit`, `reference_version`,
  `sector` or `rating` that differs from the held position's is refused (`INVALID_ROW`); the
  same value may be restated.
- A position a row brings to exactly zero is dropped.
- A new instrument is added after the held positions, in row order, with the row's fields
  (`unit` defaults to `face`). It must be stored, as for a snapshot. One without a Live
  result makes the limits that read market data `unknown`, and a `face` limit still
  evaluates.

The response is the status route's, as if the changes were applied (D90): the book and set
versions it read, `evaluated_at`, the snapshots read, and each limit. An empty `changes`
gives the current status. Status and a check read the same accepted results, so a check of
changes equals the status of the book once they are committed, while no quote arrives in
between. The caller needs what status needs, plus `BookRead` on each instrument a row names,
including one reached through an identifier (D91; see [access](ACCESS.md)).

#### Book summaries

Each evaluation of a watched book also gives its summary, the `book_summary` message on
the [`book` topic](#websocket-streaming), from the same results:
- `risk`: `market_value`, `gross_market_value`, `dv01`, `cs01`, `modified_duration` (the
  DV01 times 10,000 over the net value) and `key_rate_dv01` at each tenor a position's
  result carries, each as a limit on it reports
  its value (`{"status":"known","value":…}`), or why it is not known, with the reason a
  limit on it would give (`{"status":"unknown","reason":…}`). A book whose market values
  are not admitted has `{"status":"unknown","reason":…}` for the whole of `risk`.
- `pnl`: P&L since the latest [close](#desk-closes-and-pl-since-the-close) as
  `GET .../pnl` totals it, with `entitled_cash`, `excluded_count`, `close_version` and
  `close_date`; or `{"status":"unknown","reason":…}`, the reason one of `no_close`,
  `book_currency_required`, `book_currency_changed`, `settlement_date_unavailable`,
  `close_settles_later` or `refused`.
- `limits`: each limit's `limit_id`, `status`, `value` and `utilisation` of the moment, as
  status reads them, not the recorded ones after the clear hold. Reasons and excesses stay
  on status and the `limit_status` messages, so a summary of 64 limits stays within one
  message (45 KiB with every identity at its longest).
- the book and set versions, `currency`, `settlement_date`, `evaluated_at`, `sequence` and
  `monitor_started_at`.

A book's summaries go out at most once every 250 ms: one evaluated sooner after the last
sent waits for the interval's end, a later one replaces it, and the last of a burst is
always sent. The cash a close's P&L counts is kept by priced instrument version, so it is
projected once a version. With 64 books of 256 positions and 64 limits, a monitor pass took
84.8–86.5 ms with each summary, against 83.6–88.1 ms before summaries, and 92.0–93.7 ms
with every book closed (`ci` profile, macOS).

### Desk closes and P&L since the close

A close records a book's positions and their values at one time: one versioned close
record per book (`MasterKey::BookClose`), in the same reference repository as books, each
version one close, at most one a UTC date. It is the desk's display basis (`desk_close`),
not an official result.

| Route | Result |
| --- | --- |
| `POST /api/v1/books/{book_id}/close` | Close the book now: 201 with the close |
| `GET /api/v1/books/{book_id}/close` | The latest close, with its version in `ETag` |
| `GET /api/v1/books/{book_id}/close/versions/{v}` | One close as written |
| `GET /api/v1/books/{book_id}/pnl` | P&L since the latest close, against the Live results now |

A close reads the book in force and the current Live results as limit status reads them.
Each position records its quantity and unit, and either its value or why it has none:
- **Valued:** the clean price mid and accrued interest per 100 face of the accepted result,
  as quoted, the instrument version that result priced, and its `risk`:
  - `{"kind": "yield"}`: the result's `yield_mid`, `dv01_mid` and `convexity_mid`, with
    `cs01_mid` and its `spread` when it has them: the Z-spread where the runtime has a
    discount curve, else the G-spread where the bond's pricing rule names a benchmark set
    (`{"spread_type": "z_spread", "bps": …}`). `yield_type` is `to_maturity` for a bond
    the router values, or `to_worst` for a callable on its workouts or a perpetual, its
    risk on the worst path. The yield is a decimal rate (0.045 for 4.5%) and the spread is
    in basis points. DV01 and CS01 are the loss per 100 face for a basis point up, as the
    prices are per 100 face, so a sinking-fund bond's are per 100 original face. Convexity
    is in years squared;
  - `{"kind": "discount_margin"}`: a floating rate note's `discount_margin_mid` in basis
    points and its `cs01_mid`, the loss per 100 face for a basis point up in the margin;
  - `{"kind": "unpublished"}`: the result lacks the risk of either level, a runtime that
    does not compute it or one the library refused.

  A close taken before this shape does not read, so its book has no P&L until it closes
  again.
- **Unvalued**, with a reason:
  - `unsupported_quantity_unit`: the position is in units;
  - `missing_result`: there is no accepted Live result;
  - `foreign_currency`: the result is in another currency than the book's;
  - `quote_refused`: the quote was refused, as analytics by book refuse it, with the detail.

The close also names:
- the book version it read;
- the currency every value is in;
- the runtime's settlement date;
- `market_data_set`: the [frozen set](../../docs/MARKET-DATA-SETS.md) holding the levels those
  results read, where `market_data_set_id` names a desk close set;
- the snapshots whose results it read. Live snapshots are not stored, so these only tell one
  result's inputs from another's;
- `curve_versions`: each curve and version those results read, from their provenance;
- who took it: the desk subject, or the schedule.

A close of a 1,000-position book took 25.2 ms (median, optimized test build, macOS
loopback), its runtime computing each bond's yield, DV01, convexity, Z-spread and CS01, and
its positions and curve versions are 467 KiB as JSON. Before the risk was recorded, a close
took 15.3 ms and its positions were 189 KiB: each position's risk is about 280 bytes, its
measures at the digits the runtime publishes them.

A close stored before the risk and curve versions were recorded no longer reads: a
database holding one is replaced.

The desk takes a close with `POST`, which needs `Idempotency-Key` and the `trader` role
(`BookClose`) on the book and each instrument it holds (see [access](ACCESS.md)). An exact
retry returns the close it wrote. With `books.close_time_utc` set, the server takes a close
of each watched book at that time, Monday to Friday. The schedule runs on wall-clock time
and takes no close late: one the server was not running for, or that would commit more
than five minutes after its time or on the next UTC date, is not taken, and the desk can
post it. Each book is checked again as it is closed: one no longer watched is skipped.

A book is watched while it holds a non-empty limit set, or is in force and holds a close;
at most 64 are. A first close, like a first non-empty limit set, that would watch a 65th
book is refused. Retiring a book frees its close's place; a later snapshot that revives it
watches it again, and is refused (409 `WATCHED_BOOKS_EXCEEDED`) when 64 already are.

P&L since the close lines the latest close up against the book now. Each instrument held at
either time is listed with:
- `close_face` and `close_dirty_price` (clean plus accrued, rounded once to a `Decimal`'s
  precision), and `face` and `dirty_price` now;
- for a position held through, `held_face`, the smaller of the two sizes on the side held
  at both;
- `pnl`: `held_face × (dirty_price − close_dirty_price + c) / 100`, where `c` is the cash per
  100 face the holder became entitled to;
- `entitled_cash`: the cash part of that, `held_face × c / 100`, an amount like `pnl`.

The entitled cash is what a holder became owed between the close's settlement date and
now's: each coupon, sink or redemption paid in between or gone ex-coupon. A position with no
P&L says why in `no_pnl`:
- `added_since_close` or `removed_since_close`: there is no trade price;
- `side_changed`;
- `unvalued_at_close` or `unvalued_now`;
- `cash_not_projected`: a floating rate note with a coupon between the two dates, or a
  bond the server does not project.

`pnl` and `entitled_cash` total the positions that have one, and `excluded_count` counts the
rest. The sums are exact; only each reported amount is rounded. Within one runtime, the
close and now settle on the same date, so the cash is zero. After a roll to a later
settlement date, each held bond's cash is projected from the schedule its accrued reads.

Each P&L is explained in `explain` by the risk the close recorded, per 100 face on the face
held through:
- `carry`: the dirty price at now's settlement date on the close's level, less the close's
  dirty price, plus the entitled cash. On the close's settlement date the first two are the
  same price. Across a roll the router prices a yield to maturity; when it cannot, and for
  a yield to worst or a discount margin, carry is the cash alone and `is_carry_cash_only`
  is `true`;
- `spread`: `−S × Δspread` in basis points, `S` the close's CS01 for a Z-spread or its DV01
  for a G-spread, when the close and now quote the same one (`spread_type`); for a
  floating rate note, the close's CS01 times its discount margin's move
  (`discount_margin`);
- `rates`: `−DV01 × Δyield` in basis points, less the spread part. The yield is the one the
  close recorded, to maturity or to worst. A floating rate note has none: the curves move
  its coupons and its discounting together, and their small net effect is in the residual;
- `convexity`: `½ × convexity × close dirty price × Δyield²`, with `Δyield` a decimal rate
  (100 bp is 0.01);
- `residual`: the P&L less the four: cross and higher-order terms, and anything the close's
  risk does not see.

Each part is rounded to 10 decimal places, and the five add to `pnl` exactly. `basis` is
`risk`, or `unexplained` with a `reason`: `no_risk_at_close` (the close recorded `risk:
unpublished`) or `no_levels_now` (the result now has no level of the kind the close
recorded), and the P&L is then all residual. The book's `explain`
sums its positions' parts, its residual its P&L less them, and counts the
`unexplained_count`. A face added or removed since the close is a `position_change`: its
signed `face` and its `value` at the dirty price now, in no total. The book topic's P&L
is the total alone.

A P&L request for a 1,000-position book, explained, took 8.4 ms on the close's settlement
date, and 22.4 ms across a roll, with every position's cash projected and rolled price
priced; before the explain it took 5.4 ms and 11.9 ms.

| Code | When |
|---|---|
| 409 `BOOK_ALREADY_CLOSED` | The book's latest close is for this UTC date |
| 409 `WATCHED_BOOKS_EXCEEDED` | A first close would watch a 65th book |
| 409 `BOOK_RETIRED` | The book is retired |
| 422 `BOOK_CURRENCY_REQUIRED` | The book names no reporting currency |
| 422 `BOOK_CLOSE_UNVALUED` | The close would value no position |
| 404 `BOOK_CLOSE_NOT_FOUND` | P&L of a book with no close |
| 409 `BOOK_CURRENCY_CHANGED` | The book's currency is not the close's |
| 409 `BOOK_CLOSE_SETTLES_LATER` | The close settles after the runtime's settlement date |
| 422 `BOOK_PNL_REFUSED` | An amount is beyond a `Decimal` |
| 403 `BOOK_CLOSE_ROUTE_REQUIRED` | A reference transaction or import names a close, or a commit receipt read holds one: only these routes write and read closes |

## Requests for quote

A source, a venue's adapter or its simulator, sends clients' requests for quote on stored
bonds. The server prices each at receipt and checks it against its book's limits as if
done; a trader sends a quote or passes; the source reports the client's outcome. The
server does not book a trade: `done` is recorded, and the book's owning system sends the
new position through `PUT /api/v1/books/:book_id`.

```json
{"rfqs": [{
  "source_id": "venue-sim", "rfq_id": "RFQ-0001",
  "client_id": "CLIENT-17", "client_tier": "2",
  "instrument_id": "BOND-001", "side": "sell", "face": "5000000",
  "settlement_date": "2026-11-25", "book_id": "BOOK-IG",
  "deadline": "2026-11-23T12:00:30Z"
}]}
```

- **Ingest.** `POST /api/v1/rfqs` takes 1 to 64 requests in a body of at most 128 KiB
  (413 `RFQ_BODY_TOO_LARGE`). Each is answered on its own, in order: `accepted` with its
  `rfq_key` and state `priced`, `retry` when the source sent the same `rfq_id` before with
  the same content (its state now), or `refused` with a code and reason. The reply is 200
  when any was taken, 429 when none was and one was refused for capacity, and 422
  otherwise. 503 `UNAVAILABLE`, which may be retried, means the server takes no requests
  now: no activated configuration, or the desk is still expiring what its last run left
  open.
- **Refusals.** A request names its bond by `instrument_id` or by an `identifier`
  (ISIN, CUSIP or provider id, resolved through the identifier mappings at receipt, as a
  book row is). Codes: `RFQ_ID`, `RFQ_CLIENT_ID`, `RFQ_CLIENT_TIER` (also a tier the active
  configuration does not list), `RFQ_INSTRUMENT`, `RFQ_FACE`, `RFQ_DEADLINE` (1 to 300
  seconds after receipt), `RFQ_BOOK` (no such book, or retired), `UNKNOWN_IDENTIFIER`,
  `NOT_AN_INSTRUMENT`, `AMBIGUOUS_IDENTIFIER`, `RFQ_DUPLICATE` (an id twice in one
  batch), `RFQ_CONFLICT` (an id sent before with other content), `RFQ_CAPACITY` (256 open)
  and `FORBIDDEN`.
- **Its key.** `rfq_key` is a digest of the source and its id, 64 hexadecimal digits; the
  routes below take it. A source's id stays taken once received, so a retry after the
  request is final, after its deadline or after a restart is still recognised; one whose
  receipt retention has removed is taken as new.
- **The auto price.** Under the active configuration, at receipt: the bond's level in its
  Live record, through its rule's stage at the request's settlement date, at the width of
  the rule for the trade's size bucket scaled by the client tier's factor
  (`client_tiers` in the configuration). The price is the side of the desk's quote the
  client trades on: a client buy lifts the ask, a client sell hits the bid. A bond quoted
  by a level also gets that side's `level` with its unit, as a quote carries one
  (`{"value": "127", "unit": "spread_basis_points"}`, or `yield_decimal`). A bond whose
  rule sets no width, a callable, a floating rate note and a perpetual are priced at the
  mid, with `mid_only` saying why. A bond that cannot be priced (no rule, no usable Live level, a
  benchmark unavailable, a size past the schedule) is `unpriced` with the reason, and the
  trader sets the price.
- **The check.** The pre-trade check of the trade: its book's current limits evaluated
  against the current Live results with the face added (a client sell) or taken off (a
  client buy), in the check route's shape. A bond outside the Live universe makes the
  limits that read market data `unknown` with the reason, and a `face` limit still
  evaluates. A book without limits records why there is no check.
- **Answers.** `POST /api/v1/rfqs/:rfq_key/quote` with `{"clean_price": "99.53"}` sends the
  desk's price, the auto price or the trader's; `/pass` declines. One quote, and only on a
  priced request. `POST /api/v1/rfqs/:rfq_key/outcome` with `{"outcome": "done"}` (or
  `traded_away`, `covered`, `cancelled`) is the source's. A request moves only as the
  state table allows (409 `RFQ_TRANSITION`), and a final one not at all (409 `RFQ_FINAL`);
  an unknown key is 404 `RFQ_UNKNOWN`.
- **Deadlines.** A request open at its deadline is expired, once: by the desk's timer, or
  by an answer that arrives after it, which is then refused. At start the desk records
  every request its last run left open as expired, reason `restart`, before it takes a
  request; no quote is sent again.
- **Records.** Each transition is an audit entry (`rfq`, the request's key) written before
  it applies, through the writer the limit monitor shares, so entry ids commit in order.
  It carries what it was made from: the request and the bond it resolved to; the
  configuration, its version and activation, the tier's factor; the Live level read, the
  rule as read with each benchmark's price and snapshot, the curves a level quoted over
  them read; the desk side's level and price and the mid; the check, with how many limits it put in each
  status; the quote sent; who sent each event (`server`, `trader`, `source`, with the
  caller's recorded subject) and when. Retention prunes them as it prunes limit records.
- **Reading.** `GET /api/v1/rfqs` lists the open requests by deadline, `?state=` one open
  state: each row has the request, the desk side's auto price and how many of the book's
  limits the check put in each status, so 256 rows fit one response.
  `GET /api/v1/rfqs/:rfq_key` returns every entry of one request, with what each was made
  from and who sent it (`user`: `access:` and the caller's audit fingerprint, as limit
  and configuration records name a subject). Each needs what the book's limit status
  needs, since it carries the check, and its bond; the list leaves out what the caller
  cannot read and counts it in `withheld`. Answering a request needs the same grants
  whether it is open or final, so a key says nothing to anyone else.
- **The topic.** A session following a book with `subscribe_rfqs` receives each open
  request on it, then every transition, as rows of the list carrying the entry's
  `record_id` (see [WebSocket streaming](#websocket-streaming)). The largest row is about
  3 KiB, so one fits a message many times over.
- **Access.** Sending requests and outcomes needs the `rfq_source` role (`RfqIngest`) with
  the source, each book and each bond; answering needs the `trader` role (`RfqRespond`)
  on the request's book and bond.

### Simulators

Three binaries stand in for a venue, for the books' owning system and for a market, for
a demo desk and for tests. Each talks to a server on loopback; under required access each
reads its token from `CONVEX_SIM_TOKEN`. Each prints one JSON event a line: the RFQ and
BMS simulators `following` first once they follow their books, the feed `started`.

- **`convex-rfq-sim`** sends clients' requests and reports what each client did:

  ```text
  convex-rfq-sim --server http://127.0.0.1:8080 --source-id venue-sim --books BOOK-IG \
      --bonds BOND-001,BOND-002 --tiers 1,2,3 [--rate 0.5] [--count 20] [--seed 7] [--clients 24]
  ```

  Requests arrive at `--rate` a second on average, from `--clients` clients each of a fixed
  tier. Each draws its bond, book, side, face (odd lots of 100,000 to 750,000, round lots
  and blocks to 25,000,000) and deadline (15 seconds to 5 minutes), settling the next
  weekday. Its client then either withdraws it within 8 seconds (5 in 100) or, once the
  desk quotes, answers within 4 seconds: done 30%, traded away 50%, covered 20%. A request
  the desk does not quote expires. The draws for a request are made when it is sent, so a
  seed gives the same requests and answers however fast the desk is. It follows the `rfq`
  topic to learn of quotes, so its identity needs `rfq_source` and `reader`, with read on
  every instrument its books hold or their limits name, or each row is withheld; a request
  whose final it has not seen 5 seconds past its deadline is read, and one it may not read
  ends the run. A request the server is too busy for, or the desk is full or cannot read or
  record, is not taken and another is drawn; any other refusal, such as a tier the active
  configuration lacks, ends the run, since every later request would be refused too. With
  `--count` it stops once that many are taken and final, and prints a `summary`.
- **`convex-bms-sim`** books each `done` trade:

  ```text
  convex-bms-sim --server http://127.0.0.1:8080 --books BOOK-IG [--trades 10]
  ```

  It follows the `rfq` topic on its books and, for each `done`, sends the book a snapshot
  with the bond's face changed by the client's side (a client buy shortens the book),
  over the version it read, under the idempotency key `rfq-done-<rfq_key>`. A snapshot
  with no reply, or refused because the server is too busy (429 with `Retry-After`), is
  sent again as it was, after the wait the server asks for (at most a minute), so a commit
  whose reply was lost is answered from the receipt the server keeps; one never answered
  in five sends ends the run rather than be reported unapplied. One refused because
  another writer committed meanwhile is built again. A position held in units is not
  changed, nor is a retired book, which a snapshot would revive; each such trade is
  reported `unapplied`. A position the owning system named by an identifier is sent by it
  again. Both simulators, after `RESYNC_REQUIRED`, subscribe again and read each request
  they saw open that the new subscription does not name after the last
  `RESYNC_REQUIRED`, so a request that ended meanwhile still gives its final state; one
  they may not read is reported `rfq_withheld` and passed over. A `done` recorded while it
  was not running is not booked. Its identity needs `book_writer` and `reader` on the
  books, every instrument they hold or their limits name, and the bonds traded.

- **`convex-feed-sim`** moves a synthetic market:

  ```text
  convex-feed-sim --server http://127.0.0.1:8080 --feed feed.json [--interval-ms 1000] \
      [--seed 7] [--ticks 0]
  ```

  Once a tick it moves rates and credit, two mean-reverting walks in basis points with
  credit correlated to rates, and posts each priced bond's mid (its opening price moved by
  its modified duration over the rates move and its credit beta times the credit move) as
  a `live` image on the feed's source. At the first tick and every tenth it posts each curve
  quote the feed file names, such as a future's price or a swap's rate, to
  `POST /api/v1/market/observations`, moved from its opening value by what the file says a
  basis point moves it. A Live runtime
  [builds its curves](../../docs/CURVE-DEFINITIONS.md#live-curves) from them. It leaves the
  desk's marks alone, and publishes each SIFMA business day's fixing, the business days later
  and at the hour (UTC) the feed file gives, through `POST /api/v1/analytics/fixings`. The feed file
  names the instruments, their opening prices, durations and credit betas, the curve quotes
  and the index;
  [the desk demo](../../deploy/desk/README.md) writes one. A refused post ends the run; a
  server too busy for one skips the tick, and a tick missed after a stall is not caught up.

## Reference schema and Rust migration

The redb reference tables are `reference_current_v2`, `reference_history_v2`, `reference_commits_v2`, `reference_master_current_v2` and `reference_master_history_v2`. Terms without `contractual_terms` require an explicit verified update before valuation. Back up before upgrade and restore into isolation to roll back. A nonempty unversioned `bonds` table fails startup.

Implement `ReferenceRepository` to slot in another backend and run both shared reference conformance suites. Required historical/master methods are described in the [port guide](../convex-ports/REFERENCE_MASTER.md#http-and-embedded-use). Default router helpers deny protected access. Supply `create_router_with_access` with the verified boundary; the access guide describes embedding migration.

`create_test_storage` names the file-backed redb test helper accurately. Prefer `create_redb_storage` with an owned temporary directory when deterministic file cleanup is required. The validated analytics risk wrapper is now `ValidatedRiskResponse`; the former name has no compatibility alias. Pure pricing formulas, units and signs are unchanged.

The [local redb storage guide](../convex-ext-redb/README.md) documents immutable configuration history, atomic active selection, schema migration and the `convex-redb` offline backup/restore commands. Pricing saves require the next version, deletion explicitly fails and audit queries apply their filters. Managed rollback selects retained content through a new activation. Shared persistence and distributed ownership are not covered.

## Market replay and file inputs

[The file adapter contract](../convex-ext-file/README.md) documents sequenced quote replay, image/delta recovery, exact units/timestamps, field clears and bounds. Run its standalone trace example before wiring an ingestion adapter. The owned runtime uses snapshot-consistent pricing; the v1 synthetic-curve behavior is still a gap for production use.

## Configuration operator

Build `cargo build --locked -p convex-server --bins` to obtain `convex-config` alongside the server. Its [runnable configuration guide](../convex-engine/CONFIGURATION.md) creates a new fictional workspace and shows schema, validate/explain, diff, stage, activate, rollback, exact-version/history/effective inspection and plan export. The CLI opens local redb exclusively, so stop the server for these operations. A running server offers the same validate, diff, stage, activate, rollback, history and version operations over HTTP for the `operator` role (see the [configuration guide](../convex-engine/CONFIGURATION.md)), beside read-only `GET /api/v1/configuration/schema` and `GET /api/v1/configuration/:id?as_of=...&known_at=...`. A restart-required activation commits and applies at the next start; the server never restarts itself. These routes share [current access control and quotas](ACCESS.md). The offline CLI still relies on trusted local filesystem/operator access.

## Management routes, the admin app and the desk app

- `POST /api/v1/reference/import` takes a reference import file as the request body: the strict `{schema_version, command}` envelope, at most 8 MiB. It commits the one atomic transaction like `/api/v1/reference/transactions`. The file's idempotency key makes a re-upload return the retained receipt. A refusal carries the importer's `diagnostics` (section, row, field, code, line and column), never source values.
- `GET /api/v1/reference/masters/:kind?after=&limit=` lists current master resources of one kind (`entity`, `calendar`, `convention`, `rate_index`, `inflation_index`, `inflation_index_level`, `identifier`, `pricing_rule`, `benchmark_set`, ...) in identity order, each with its `key`. `limit` defaults to 100, `next` is the cursor for the following page, and books and their limits keep `/api/v1/books`.
- `GET /api/v1/reference/masters/versions?key=&from=&limit=` reads one listed resource's versions, oldest first: `key` is the item's `key` in JSON, `from` defaults to 1 and `limit` to 100, the most. The reply is `{key, versions, next_from}`, and `next_from` resumes. A page ends early rather than hold more than 16 MiB or 524,288 JSON values of versions, half of what the response scan reads of a book reply, so a client follows `next_from` and never counts on full pages. A page from past the last version answers 404, as a missing resource does. A kind with routes of its own is refused with 400, as the listing refuses it.
- `GET /api/v1/reference/masters/record?key=&version=` reads one listed resource's current record, or the version named, as its listing gives it, with its `key`. A missing resource or version answers 404, and a kind with routes of its own 400. Its access is the listing's.
- `admin_ui_dir` (`CONVEX_ADMIN_UI_DIR`) serves a built admin app at `/admin`, falling back to its `index.html`. The repository's app is [`admin/`](../../admin/README.md); build it with `npm run build -w admin` from the repository root and point the setting at `admin/dist`. List the page's own origin (for example `https://convex.example.com`, or `http://127.0.0.1:8080` locally) in `access.cors_origins`: browsers send it on the page's script and on every write, and the origin guard admits listed origins only. Startup refuses `admin_ui_dir` with no listed origin. Startup refuses a directory without one. The files are public static assets outside the API access layer. They are sent with a policy that loads scripts only from the server and forbids framing, because the page holds a pasted bearer token in memory. Unset, nothing is served there.
- `desk_ui_dir` (`CONVEX_DESK_UI_DIR`) serves the built desk app, [`desk/`](../../desk/README.md), at `/desk` in the same way and under the same policy, which admits its stream as a same-origin connection. Build it with `npm run build -w desk` and point the setting at `desk/dist`; startup refuses it without `index.html` or a listed origin.

## Metrics

`GET /metrics` renders stage latency histograms and the limit monitor's counts in the Prometheus text format. It needs the operator role and the operations grant, like `/api/v1/runtime`, so a scraper sends a bearer token. The server installs one recorder per process at composition, with a thread that drains recorded observations every 5 s so an unscraped process stays bounded; the exporter opens no listener of its own. Every histogram is in seconds, with buckets from 1 µs to 10 s, except the capture age's, from 100 ms to a day. No label carries an instrument, curve or request id:

| Histogram | One observation |
|---|---|
| `convex_ingress_seconds` | `POST /api/v1/market/quotes`: one parsed batch through ingress validation and queue admission, the whole batch or nothing. It starts after JSON extraction and excludes the runtime's work. |
| `convex_snapshot_assemble_seconds` | One tick's snapshot, including the stored-curve read for an unpinned Live document |
| `convex_curve_build_seconds{path}` | One curve graph built from recipes: `request`, `stream` (the Live build check), `graph` (the one build per snapshot at activation, shared by every instrument it values) or `valuation` (a single valuation that missed the cache, such as a supplied context); or `live_fit`, one job a Live runtime runs off its loop: a calibrated group fitted, with the groups linked to it that are built with it |
| `convex_live_capture_age_seconds` | One calibration capture a Live tick prices on, one for each calibrated group it reads: the tick's `as_of` less the capture's source time, that of the latest value it was fitted to |
| `convex_valuation_seconds` | One instrument valued in the runtime |
| `convex_calculate_seconds` | Every instrument of one snapshot, including graph commits |
| `convex_publish_seconds` | One result record handed to the publisher |
| `convex_request_context_seconds` | One request-time valuation context: the activation read. Each product reads its curves later, at first use, and their build is `convex_curve_build_seconds{path="request"}` |
| `convex_quote_seconds` | One `POST /api/v1/quote` |
| `convex_bond_calculator_seconds` | One `POST /api/v1/bonds/:instrument_id/calculate` |
| `convex_limit_monitor_seconds` | One limit monitor pass: evaluating the books a trigger names, then recording and publishing their changes |

The limit monitor also keeps these. The two book gauges are labelled `book_id`, one series
per watched book, so a scraper sees the ids of watched books; a book no longer watched
reads 0.

| Metric | Meaning |
|---|---|
| `convex_limit_breaches{book_id}` | Limits whose last recorded status is `breach` |
| `convex_limit_unknown{book_id}` | Limits whose last recorded status is `unknown` |
| `convex_limit_status_changes_total` | Status changes recorded |
| `convex_limit_status_append_failures_total` | Status changes that could not be recorded, and so were not published |
| `convex_audit_entries` | Entries the audit store holds, read when the monitor starts, after each write and after each prune call that removes any; every write is refused at 1,000,000 |
| `convex_audit_pruned_total` | Limit and RFQ records removed by [retention](#retention) |

The RFQ desk keeps these:

| Metric | Meaning |
|---|---|
| `convex_rfqs_open` | Requests for quote open |
| `convex_rfq_pricing_seconds` | One request's receipt to its `priced` entry: the ingest's checks, the auto price, the check and the record |

On-demand fixed and zero-coupon quotes use the [shared bond quote route](../../docs/BOND-QUOTES.md). Supply an observed price; the curves come from the activated configuration, or from discount, swap and government inputs you pass in for a what-if. No demo curves, assumed volatility or model/par price are generated. Missing optional measures return structured errors. Not yet covered: full historical contexts and live provider feeds.


The [bond default/recovery example](../../tools/BOND-EVENTS.md) reuses these ports
for principal-only recovery, separately earned cash, lifecycle risk, hedge
proposals, complete causal P&L and restart recovery. Run
`PYTHONDONTWRITEBYTECODE=1 python3 tools/core_bond_workflow.py`.
Unknown recovery withdraws readiness; recovery and receipts stay
with the owners of the original claims. No additional route or persistence schema is used.


The [valuation-date roll example](../../tools/DATE-ROLLS.md) reuses the existing
reference, curve, fixing, snapshot and result ports for scheduled coupons,
amortization, maturity, outstanding claim risk, hedge proposals and causal P&L.
Run `PYTHONDONTWRITEBYTECODE=1 python3 tools/core_roll_workflow.py`. Captured
fixings respect each historical point's knowledge cutoff; matured securities
leave fresh hedge candidates while payments remain separate events.
The example checks missing-input handling, source refresh, exact retry and
restart after a committed hedge loses its acknowledgement.
