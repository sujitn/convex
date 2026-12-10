# Immutable valuation snapshots

`SnapshotAssembler` captures resolved input values and publishes a verified,
immutable information set. `SnapshotValuator` prices that information set using a
complete supplied context and a bounded result cache. These are application use
cases in `convex-engine`; database, file and feed implementations remain behind
ports. They create no background task or additional runtime.

The current implementation supports reference-admitted fixed bullet bonds and
observed mid clean marks. The [calculation graph](GRAPH.md) now admits complete
snapshot/context tickets and commits only their current generation. The [pricing runtime](RUNTIME.md) now adopts this path for authoritative fixed-bullet
valuation, canonical publication and local recovery. Its additive supplied-context
server endpoint is equivalent to runtime valuation; earlier v1 pricing endpoints
retain their separate compatibility behavior and unresolved synthetic-curve gap.

## Capture and time

The [snapshot port](../convex-ports/src/snapshot.rs) retains the following values:

| Input | Captured content |
|---|---|
| Reference | Exact instrument revision and resolved issuer, calendar and convention revisions |
| Configuration | Exact pricing revision/values; optional retained activation sequence/digest and actually applied policy exceptions |
| Quotes | Explicit source/field requirements, retained field observations, accepted data watermark and latest state-affecting delivery watermark |
| Fixings | Required source/index/date and the selected published revision, or explicit absence |
| Curves | Required identities; original explicit zero records or complete native recipe records with actual dates, roles, units, model/helper/LLP/settings and exact dependencies |
| Policy | Positive input generation, economic `as_of`, information `known_at`, field/curve age bounds and selected-source skew bound |

Assembly resolves exact repository versions. A missing version never becomes a
lookup of the current version. Reference resources must satisfy both effective
time and information time under the [reference master contract](../convex-ports/REFERENCE_MASTER.md).
Configuration update time cannot exceed `known_at`.
The [configuration lifecycle](CONFIGURATION.md) freezes a coherent active selection
and scoped exceptions before work is admitted. Engine admission verifies a supplied
activation/policy claim against retained immutable history. New selections never
change an issued snapshot or an admitted context. Older explicit-pin snapshots
omit this optional capture and keep their original canonical hashes.

Replay accepts at most 100,000 validated quote events in nondecreasing recorded
receipt order. Only explicitly selected keys enter the snapshot. Source time must
be at or before `as_of`, and receipt time at or before `known_at`. Image, delta,
clear, reset, gap and closure semantics reuse `MarketDataAssembler`. A skipped
sequence can leave delivery sequence 3 beside accepted data sequence 1; storing
just the last accepted sequence would hide the loss. Duplicate and out-of-order
deliveries do not refresh the retained observations or state watermark.

UTC context and fixing times preserve nanoseconds. Quote schema 1 observations
carry whole UTC milliseconds; no finer source precision is invented. Freshness
uses `max(as_of, known_at)` at capture and the supplied decision time for execution
data admission. An observation aged exactly the configured limit is eligible;
one nanosecond beyond it is stale. Reading a cache never renews its age.

## Identity, quality and bounds

Snapshot identity is `sha256:<64 lowercase hexadecimal digits>`. Schemas 1–3 hash
the whole canonical content: schema 1 (zero records) under `convex.snapshot.v1\0`,
schema 2 (complete recipes) under `convex.snapshot.v2\0` and schema 3 (a product
calibration) under `convex.snapshot.v3\0`. Original schema-1 bytes remain exact.

Schema 4 is the first sectioned schema, written for every snapshot whatever its curves
(P13b-ii, D79). Validation applies the same curve rules as schemas 1–3, read from the
content. Its identity is sectioned: SHA-256 under `convex.snapshot.v4\0` over, in order,
1. the reference section's digest: SHA-256 under `convex.snapshot.v4.references\0`
   over the records' canonical JSON;
2. the number of quotes, 8 bytes big-endian;
3. each quote's digest, in snapshot order: SHA-256 under `convex.snapshot.v4.quote\0`
   over the quote's canonical JSON;
4. the canonical JSON of the frame: every other content field, in its order and under
   its skip rules.

Each digest is its raw 32 bytes. The frame runs to the end, so one byte string names
one content. The JSON hashed for the three sections stays within the snapshot's bound
together: 16 MiB, or 130 MiB for a Live runtime's snapshot, which is never stored. A
sectioned snapshot's stored JSON has the same shape as the others'; only
`schema_version` and the id differ.

Schema 5 also hashes a calibration capture by section. Its
identity is SHA-256 under `convex.snapshot.v5\0` over the same reference and quote
digests, then one byte, 1 with a capture and 0 without, then with one the capture's
digest: SHA-256 under `convex.snapshot.v5.calibration\0` over its canonical JSON. Then
the frame, which leaves out `calibration`. The capture is a shared, immutable section like
the references: a Live runtime's capture can hold megabytes of inputs, and every tick that
prices on it shares it, so its digest and its fit are computed once.

Assembly now writes schema 6, which writes each calendar once. Its references are an
object: `calendars`, every calendar record a bond reads, once each, sorted by id and
version, then `bonds`, each bond's resolved reference in its order with its calendar, and
a floating note's index calendar, named by pin (`{"id", "version"}`). A snapshot lists only
the calendars its bonds name. Its identity is schema 5's under `convex.snapshot.v6\0`,
with the reference section's digest under `convex.snapshot.v6.references\0` over that
object's canonical JSON. A table of 4,096 holidays that 4,096 notes read is written once.

Schemas 1–5 still verify, so stored snapshots keep their ids. A Replay or Captured
restart rebuilds its committed checkpoint's snapshot from the trace and publishes it: an
exact retry when it is stored, stored again when it is not. A checkpoint written by an
earlier build names the schema that build chose: 5, or before it 4, or before that 3
with a calibration, 2 with recipes and 1 otherwise. When the schema-6 rebuild has
another id, the rebuild under one of those schemas must have the checkpoint's id exactly,
so the checkpoint restores with its id. The next snapshot is schema 6.

The references are one shared, immutable section (D68). Every snapshot of a Live
selection shares the section it pinned. Its sectioned digest, or its canonical JSON for
schemas 1–3, is computed once, and its checks that read no cutoff run once. Each
snapshot still checks it at its own cutoff.

Each quote is a shared, immutable entry in the same way (P13b-ii). A Live process keeps
one entry for each selected key, and every tick's snapshot shares it until that key
ingests an event, its requirement changes or its state at the tick's cutoff changes
(a day's staleness, a clock regression, or the transport gap of a full key set). So a
tick copies a pointer for each unchanged quote. The entry's sectioned digest and its
checks that read no cutoff are computed once; each snapshot still checks its times
against its own cutoffs and derives its quality. Replay and Captured build their
entries from the trace for each snapshot.
See [complete recipe replay](../../docs/CURVE-SNAPSHOT-REPLAY.md). Unordered manifests are
normalized; duplicates, conflicting resource revisions, unknown fields and
out-of-scope inputs fail validation. Deserialization recomputes content identity
and derived quality, and no method mutates a snapshot, so one held in memory is
always verified and valuations do not re-verify it (D67). The file adapter
additionally requires exact canonical bytes.
This verifies integrity; it does not authenticate a provider or licensing decision.

Because unchanged entries are shared, a Live tick finds the instruments whose quotes
changed by comparing pointers (`MarketSnapshot::changed_quotes`, D81). It does so only
while nothing else a valuation reads changed: the same frame and shared references,
and equal fixings, curves, calibration and quote keys. Otherwise `changed_quotes` names
none and every instrument is judged. `judge` returns an input set's quality together
with the window of snapshot times it holds in. So an instrument whose entries are
shared is judged again once that window ends, or at a snapshot time before the
window's start (a clock regression). A floating rate note is judged again too once its
carry ends: the fixing it carries moves with the cutoff alone.

Each snapshot is bounded to 16 MiB, 256 instruments/selected quote keys, 1,024
fixings, 64 total original/complete curves and **4,096 total original pillars,
observations, helpers or segments**. A Live runtime's snapshots, which are never
stored, hold up to 4,096 instruments and selected quote keys, and their identity hashes
up to 130 MiB (`SnapshotBounds::Live`, D101, D109): 4,096 instruments with every text at
its validator's bound, each with a pricing rule, and 64 benchmark sets of 32 securities
write 128.1 MiB with a small frame under schema 6, each note with two calendars of its
own. A frame at its own bounds (64 curves, 256 overrides,
1,024 fixings) is not counted; past the bound, every tick fails with
`CapacityExceeded`. A snapshot holds each benchmark set its references' rules name once,
at most 64, and each reference a compact pin of its rule (version, recording time,
method and set id). Each quote has at most 12
fields. Quote and curve age budgets are explicit, between 1 ms and one day;
source skew is between 0 ms and one day. Product owners must choose their actual
budgets; these bounds do not certify a trading latency target.

`SnapshotQuality` separates required-input completeness from conservative data
quality and lists stable issues. Missing or cleared fields/fixings/curves are
explicit. Gap, invalid, closed, stale, delayed, indicative/manual, preliminary,
unentitled, demo and source-skew states cannot become `Valid`. A gapped snapshot
can retain all required values and still have invalid quality.

`require_execution_quality_at(decision_time)` is a necessary data condition for
an executable hedge. It refuses incomplete/nonvalid snapshots, decisions before
the context and observations that have since become stale. It grants no strategy,
risk, ownership, order or venue permission. A captured override also refuses a
decision at or after its exclusive expiry, even if its quote would otherwise meet
the extended age limit. Research/display valuation may return
retained values with their invalid quality; `Complete` means the requested
measures calculated successfully, not that a hedge is authorized.

## Complete contexts and result caching

[ValuationContext](src/context.rs) requires every compatibility dimension:
snapshot ID, captured generation, exact instrument/trade subject revision,
valuation time, `known_at`, settlement date, exact configuration, model, executable
build, reporting currency, fixing cutoff, scenario, numerical policy/bump and a
nonempty unique requested measure set. Measure order is normalized. Binding
requires the exact snapshot generation, subject/configuration revisions and time
cutoffs before any cache read.

The composition root supplies an actual immutable build identity. Reusing a build
label after changing mathematics invalidates this contract. The context key is
SHA-256 with domain `convex.valuation-context.v1\0`; results retain the full
context and generation alongside the key. Request correlation and calculation
completion time do not change compatibility. Identical retries and concurrent
misses keep the first retained result and its original calculation time; only
request correlation is rebound. Conflicting values or lineage fail explicitly.

`ValuationCache` retains the contexts of one snapshot (D51). Every context names
its snapshot, so a result for another snapshot releases the retained entries;
they can never be addressed again by a newer snapshot's context. Within one
snapshot the explicit 1..=100,000 entry bound holds: a full cache returns
`CapacityExceeded` and performs no arbitrary eviction. Callers that share one
cache across alternating snapshots recompute; they never fail. `clear_cache` is
an administrative release of retained contexts and leaves issued values immutable.
This process-local memoization is neither a durable result journal nor shared
ownership across servers.

`value` looks the cache up before it verifies the snapshot or builds any curve. A
context names its snapshot by content digest, and every retained result was valued
from that verified content, so a hit needs neither. A miss verifies the snapshot and
builds its curves. The runtime instead verifies and builds once per snapshot
(`BuiltSnapshot::build`, at graph activation) and values every instrument with
`value_built` over that one build. Both paths price identically. Every successful measure or per-measure error must
account for exactly one requested measure.

The first model is `convex-fixed-bullet-router-v1`, with compiled numerical policy
`convex-bond-router-v1`, base scenario, explicit settlement and the bond's currency.
Only `Auto` or `MarketQuote` with `Mid` selection is admitted, using exactly one
declared source with required `mid_price`. No bid/ask midpoint, FX conversion,
trade economics, unsupported scenario/model or missing field is substituted.

Valuation prices only what its context asks for. Every measure below reads the mid
quote, so the bid and ask sides are not priced. The configured curves are still
resolved and checked against their roles, but they reach the router only when a
spread or curve-risk measure (`z_spread_mid`, `i_spread_mid`, `asw_mid`, or a measure
in the curve-risk family) is requested. A context that asks only for price, yield and
yield-risk measures is priced without curves, and its values equal those of a context
that also asks for curve measures.

| Measure | Canonical quantity |
|---|---|
| `clean_price_mid` | Exact observed price per 100 |
| `dirty_price_mid` | Finite model price per 100 |
| `accrued_interest` | Finite model price per 100 |
| `ytm_mid` | Finite model decimal rate |
| `modified_duration_mid` | Finite model years |
| `convexity_mid` | Finite model years squared |
| `dv01_mid` | Finite model price per 100: the loss for +1 bp of the bond's own quoted yield, not factor risk |
| `z_spread_mid` | Finite model basis points over the configuration's discount curve |
| `i_spread_mid` | Finite model basis points: the yield over the configuration's swap curve |
| `asw_mid` | Finite model basis points: par-par asset swap over the swap curve |
| `macaulay_duration_mid` | Finite model years |
| `effective_duration_mid` | Finite model years: parallel continuous-zero shift of the discount curve at the solved, frozen Z-spread |
| `effective_convexity_mid` | Finite model years squared, from the same shift |
| `spread_duration_mid` | Finite model years: Z-spread shift with the discount curve held |
| `pv01_mid` | Finite model price per 100: the loss for +1 bp in continuous zero rates at the frozen Z-spread |
| `cs01_mid` | Finite model price per 100: the loss for +1 bp in the Z-spread |
| `krd_3m_mid` … `krd_30y_mid` | Finite model years: triangular key-rate zero durations at 3M, 6M, 1Y, 2Y, 3Y, 5Y, 7Y, 10Y, 20Y and 30Y |

The spread measures need the configuration's swap curve role; without it they fail
with the router's `MissingMarketData` reason. The curve-risk measures (effective
duration and convexity, spread duration, PV01, CS01 and the key rates) share one
router calculation: when it fails, each of them carries that calculation's code and
reason. A zero has no spread or curve-risk convention in this contract, so those
measures fail with `UnsupportedConvention` while its price, yield and yield-risk
measures publish.

### Callables

A fixed callable whose pricing rule quotes it by price or yield to worst is valued on
its workouts (below). Any other fixed callable is valued under model
`convex-optional-hw1f-v1` through
`convex::library::execute`: the optional-bond OAS inverse at the observed clean mid
plus the bond schedule's accrued, then effective risk at that OAS. A callable whose rule
quotes it by `oas` is read from its `mid_spread` instead: effective risk at that OAS,
whose base case is its price. A request may quote any callable the model values by an
OAS, whatever its rule: its one-instrument snapshot's quote names that method
(`quoted_by`), which the valuation reads ahead of the rule and a runtime plan never
carries. A price whose OAS is beyond the bracket keeps its price, dirty price and accrued
(the bond schedule's), and `oas_mid` and the risk fail with `SolverLimit`. Each
instrument requests only the plan measures its own model publishes, so one plan can mix
bullets, zeros and callables and every result keeps its own `Complete` meaning.

| Measure | Canonical quantity |
|---|---|
| `clean_price_mid` | Exact price per 100: the observed price, or the model's at the OAS |
| `dirty_price_mid`, `accrued_interest` | Finite model price per 100 |
| `oas_mid` | Finite model basis points over the configuration's discount curve: the solved OAS, or the OAS as quoted |
| `effective_duration_mid` | Finite model years: ±100 bp parallel discount shift, OAS frozen |
| `effective_convexity_mid` | Finite model years squared, from the same shift |
| `pv01_mid` | Finite model price per 100: the loss for +1 bp, from the same central difference |

The inputs are exactly the pinned ones:
- terms: the stored bond and its `call_terms` (see `REFERENCE_MASTER.md`);
- calendar: the library takes holiday tables, never a calendar code, so the closures
  of the calendar version the bond reads are listed over the bond's life plus 31 days on
  each side. That window must lie inside the calendar's declared coverage;
- discount curve: the configuration's discount role, which must be a stored curve
  recipe; all of the snapshot's recipes are supplied;
- model: the configuration's `option_model` (mean reversion, volatility and a
  reason), a labelled one-factor Hull-White assumption, never a calibration.

The numerical policy is the repository's validated optional-bond settings: grids of
128 steps with three doublings and 0.004 price tolerance, issuer-last exercise
priority, OAS bracket −5%..50% to a 1e-9 price residual, and duration/convexity
refinement tolerances of 0.02/0.01 and 0.25/0.01. Missing `option_model` or
`call_terms`, make-whole calls and American (continuous) exercise fail every measure
with `UnsupportedConvention` and the library's or the adapter's reason; the native
model has no validated continuous-exercise discretization. A plan values at most 8
callables on HW1F trees: each reprices on every generation, about 0.8 s in a release
build for a ten-year Bermudan from a price (OAS solve 0.46 s, risk 0.21 s, measured on
the −5%..10% bracket; the −5%..50% bracket adds about 5–11% to a solve from a price).
From an OAS it runs risk alone, about a fifth of the cost from a price.

### Callables on their workouts

A fixed callable whose rule quotes it by `price` or `yield` is valued under model
`convex-callable-workout-v1`, on each call date and maturity, with no option model and no
curve. The engine builds the stored contract and its purchase context, and every
formula is `convex_analytics::workflow`'s: from a clean price `quote_workout_worst`,
from a yield to worst `quote_workout_price_to_worst`. A snapshot reads the rule's field
(`mid_price` or `mid_yield`), or a price when the bond's quote declares no field of its
rule's: a request may send a price for a callable quoted by yield, and a Live plan
compiled before its rule moved to a yield still carries one.

| Measure | Canonical quantity |
|---|---|
| `clean_price_mid` | Exact price per 100: the observed price, or the price to worst |
| `dirty_price_mid`, `accrued_interest` | Finite model price per 100, on the worst path |
| `ytw_mid` | Finite model decimal rate: the lowest yield among the calls and maturity |
| `years_to_worst_mid` | Finite model years in the bond's day count, from settlement to the worst call or maturity |
| `modified_duration_mid`, `convexity_mid` | Finite model years and years squared: the worst path's yield risk at the yield to worst, holding the path (`quote_workout_yield_risk`) |
| `dv01_mid` | Finite model loss per 100 for a basis point up in the yield to worst, on that path |

A perpetual (model `convex-perpetual-workout-v1`) publishes the same three risk measures
on its worst path, a call or the perpetuity (`quote_perpetual_yield_risk`). A move far
enough to change the worst path is not in them. When the library refuses the risk, those
three measures fail and the prices still publish.

- **Yield convention.** Dated yields in the bond's own day count, compounded at its
  coupon frequency. For 30/360 and ACT/ACT ISDA that is the street yield (the maturity
  path agrees with the router's `ytm_mid` to 1e-10). ACT/ACT ICMA needs a reference
  mesh and is refused.
- **Purchase.** The trade date is the latest business day that settles on the plan's
  settlement date under the bond's lag and calendar (`latest_trade_date`). A settlement
  nothing settles on, a weekend or holiday, fails the bond.
- **Notice.** No notice is stored, so a call is a workout only if its notice can still be
  given on or after that trade date.
- **Bounds and refusals.** At most 128 calls; American calls, make-whole calls and
  other embedded terms are refused with `UnsupportedConvention`. The yield inverse runs
  over −90%..500% to a 1e-9 price residual, and any path that does not solve fails the
  bond with `SolverLimit`.
- **Cost** (release, a bond each valuation, contract built from its stored terms each
  time): about 90 µs from a price and 26 µs from a yield with three calls; 2.7 ms and
  0.55 ms with 128. These callables are not counted against the HW1F cap.

### Floating rate notes

A floating rate note is valued under model `convex-floating-dm-v1` through
`convex::library::execute`. It is the frozen-projection discount-margin inverse at the
observed clean mid, discounted on the configuration's collateral discount curve.

| Measure | Canonical quantity |
|---|---|
| `clean_price_mid` | Exact observed price per 100 |
| `dirty_price_mid`, `accrued_interest` | Finite model price per 100, from known and forecast fixings |
| `discount_margin_mid` | Finite model basis points over the frozen projection |
| `cs01_mid` | Finite model loss per 100 for a basis point up in the margin, holding the projection: the library's `QuoteRisk` at the margin, a central 1bp difference checked against the half step |
| `spread_duration_mid` | Finite model years: the CS01 times 10,000 over the dirty price |
| `dv01_mid` | Finite model loss per 100 for a basis point up in the discount and projection continuous zeros together, at the unchanged margin, with every rate not yet published projected again and published fixings held: the library's joint zero key, a central 1bp difference checked against the half step |
| `effective_duration_mid` | Finite model years: the DV01 times 10,000 over the dirty price |

The margin's CS01 is the note's credit risk, as a Z-spread's CS01 is a fixed bond's. A
note has no yield, so its DV01 is its curves': it is not the loss for a basis point of a
quoted yield, as a fixed bond's is. A note compounding in arrears carries little of it,
of either sign, since the projected growth to each payment nearly offsets its
discounting.

The library moves both curves on their own node grids, so the DV01 needs curves it can
rebuild there: nodes in continuous zeros or discount factors, as the demo's are, and
flat-forward, piecewise-constant and monotone-convex curves, each rebuilt in its own
method. A projection curve that is the zero-basis overnight view of the discount curve
is rebuilt over the moved one. Zeros with other compounding are refused, and so are
other derived views: the two rate measures then fail with the library's reason, and
every other measure publishes.

Each risk is computed only when the plan asks for one of its measures. Valued from a
margin, the price and every risk asked for are one library request
(`price_with_quote_risk`); from a price, the margin is solved first, then one more
request gives the risks at it. When the library refuses that request, the price is taken
on its own and each risk alone, so a refused risk fails only its own two measures and the
prices still publish.

The inputs are exactly the pinned ones:
- **Terms:** the bullet schedule of the stored bond, with an overnight or term coupon
  from its `floating_mechanics` and rate index (see `REFERENCE_MASTER.md`), a constant
  spread over gearing 1, and the contractual payment lag.
- **Calendars:** holiday tables of the bond calendar (payments) and the index
  calendar (resets and observations), over the bond's life plus 92 days on each side.
- **Curves:** `frn_reference_curve` must be a stored recipe with
  `Projection { index_id }` equal to the index's `index_id`. The discount curve must
  be a stored collateral recipe.
- **Publications:** the index's rule, expanded into the library's explicit expected
  publication for every unpaid observation.
- **Fixings:** derived at each snapshot from the built contract. Every observation up
  to `as_of` of the coupons owed at the request's `settlement_date` whose expected
  publication is at or before `known_at` is captured from the durable fixing store
  under the index's `fixing_source`. Every request names its settlement: a runtime's
  its plan's, a request-time valuation's its own; assembly refuses one that names none.
  Missing ones stay explicit, at most 1,024 in a snapshot. Later observations are
  forecast from the projection curve. Preliminary revisions are not used.

An explicitly missing due fixing marks the snapshot incomplete, and with it each note
that observes it. A note's quality judges only the fixings it reads: its index's on the
dates observed by the valuation date for the coupons owed at its settlement that are due
by `known_at` or held before they are, and the one it carries. A fixing that only another
note on the same index observes does not lower it. A fixing it reads that the snapshot
does not hold, as on a snapshot assembled for another settlement, is missing. The inverse uses the
qualified floating corpus controls: -50%..50%, price 1e-9, parameter 1e-13, 128
iterations.

The following fail every measure with the library's or the adapter's reason:
- caps and floors;
- observation-shifted accrual, which needs an explicit accrual cutoff the terms do
  not carry;
- overnight accrual other than ACT/360 or ACT/365F;
- term resets at another frequency;
- a missing mechanic.

Risk measures are a follow-up.

Calculated values remain model quantities. There is no hidden cash/ledger rounding
to fit an exact decimal coefficient. Missing marks or unavailable numerical
calculations produce explicit measure errors; a measure the router could not
produce keeps the router's own error code and reason. Unsupported measures produce
`InvalidInput`. Existing native formulas, solver limits, tolerances, v1 economic
units and shared JSON/FFI contracts are unchanged.

## Supplied curves and fixing history

`SnapshotCurve` represents supplied continuously compounded zero rates on
ACT/365F year fractions. It preserves fractional pillars and an explicit reference
date, with linear or monotone-convex interpolation and an explicit flat-zero
extension. Its older unsupported flat-forward selection rejects. At least two
strictly increasing positive finite tenors and finite rates are required;
signed rates require an admissible explicitly selected model. `BuiltCurve::from_snapshot`
reconstructs these values without reading today's date or inferring a policy.
`SnapshotCurveRecipe` retains every original native source, date, unit, role,
currency, time basis, model, method/tail, observation/settings and dependency
version. The engine reconstructs the entire checked native graph before publication
or use. `BuiltCurve::from_recipe` delegates actual date/DF/zero/forward semantics
without resampling; full method/side queries remain available. Original full
product-calibration graph snapshots and certificates remain separate owning work.

The new [fixing repository](../convex-ports/src/fixing.rs) requires separate actual
publication and recording timestamps. `JsonFixingRepository` freezes a strict
regular JSON file of at most 16 MiB and 100,000 revisions. Both timestamps must be
at or before `known_at`; the highest eligible revision wins. Duplicate revisions
and reversed revision recording times fail. Reopen a new repository to capture
an appended history. No prior-date fixing or forecast is substituted.

```json
{
  "schema_version": 1,
  "fixings": [{
    "schema_version": 1,
    "key": {"index_id": "USD-SOFR", "observation_date": "2026-10-01", "source": "administrator"},
    "version": 1,
    "rate": {"value": "0.041", "unit": "decimal_rate"},
    "published_at": "2026-10-02T12:00:00Z",
    "recorded_at": "2026-10-02T12:00:01Z",
    "is_preliminary": false,
    "entitled": true,
    "evidence_reference": "fixture:published-fixing"
  }]
}
```

The earlier fixing CSV source is removed. Supply verified publication and
recording metadata to use historical assembly.

JSON model values use Serde's `float_roundtrip` parsing to preserve finite binary
values on reopen. Snapshot configuration encoding also preserves exact decimal
strings, including `RealYield.index_ratio`, under workspace feature unification.
Changing schema or canonical encoding requires an explicit identity migration.

## Local persistence and replay

The server stores snapshots with
[RedbSnapshotRepository](../convex-ext-redb/src/snapshot_repository.rs) in its one
redb database, on Linux and Windows. Each publication is one transaction keyed by
content digest; identical retries succeed, changed bytes conflict, and reads
re-verify identity and canonical bytes.

[FileSnapshotRepository](../convex-ext-file/src/snapshot_repository.rs) creates or
opens an explicit real directory on a local Unix filesystem. Its parent must
already exist. It writes a same-directory staging file, synchronizes the file,
publishes by atomic no-clobber hard link and synchronizes the directory before
acknowledging. Identical retries compare retained content; conflicting or corrupt
files are never overwritten. A post-publication sync failure is `UnknownOutcome`:
read the exact ID, reconcile the content, then retry the identical publication.

Reads reject noncanonical bytes, tampering, invalid IDs, oversized/nonregular
files and symlinks at the root or data file. This requires a trusted host directory;
the checks are not race-proof protection against an adversary replacing path
components. Publication has been exercised on local macOS only. Network/shared
filesystems, Windows, host loss, retention/garbage collection, backup/restore and
distributed consensus are not certified. File/redb calls are synchronous
administration paths and belong off latency-sensitive loops.

The offline [snapshot_replay example](examples/snapshot_replay.rs) exposes:

```text
snapshot_replay store-config DATABASE CONFIG_JSON
snapshot_replay assemble DATABASE FIXINGS_JSON QUOTES_JSONL ASSEMBLY_JSON DIRECTORY
snapshot_replay verify DIRECTORY SNAPSHOT_ID
snapshot_replay query-curves DIRECTORY SNAPSHOT_ID QUERIES_JSON
snapshot_replay value DIRECTORY CONTEXT_JSON REQUEST_ID CALCULATED_AT BUILD_ID
```

Run a mode using `cargo run --locked -p convex-engine --example snapshot_replay --`
followed by its arguments. Seed verified references using the existing
`convex-server` `reference_master` example, then store an exact configuration.
Supply [SnapshotAssembly](src/snapshot.rs), fixing history and sequenced quote
files. Use the returned ID in a complete context with matching generation/times
and an actual build identity. `value` reopens only the stored snapshot; it never
queries reference, market or configuration sources. Validate paths before running:
redb opens can create a database, and the snapshot adapter can create its leaf
directory. Keep input files immutable while loading.

The [engine acceptance tests](tests/snapshots.rs),
[port contract tests](../convex-ports/tests/snapshot_contracts.rs) and
[file conformance tests](../convex-ext-file/tests/snapshot_repository.rs) exercise
reopen, cutoff boundaries, cache dimensions, concurrent retries, corruption and
invalid execution data. They do not certify live providers, distributed operation,
calibration accuracy or low-latency execution.

## Rust API migration and next integration

The unused mutable calculation context and quote cache were replaced by the
complete immutable context/result cache. `DataState`, `FieldObservation` and
`QuoteSnapshot` now live in `convex-ports`; the engine ingestion module reexports
the same canonical types. There is no duplicate implementation.

Replace engine `BuiltCurve::from_points` with validated explicit
`BuiltCurve::from_snapshot`. The removed convenience constructor inferred today's
date/default policy and discarded fractional pillars. Native pure curve
constructors remain available. Builder input hashes now include actual input
content instead of the formatted input string's length.

The graph now captures generations before calculation, admits work in dependency
order, propagates structured failures and rejects obsolete commits. Its
[contract and migration guide](GRAPH.md) covers snapshot/context tickets and current
runtime limits. The [authoritative lifecycle](RUNTIME.md) now calls these use cases,
publishes consistent snapshot/context/results, retains stale/error states and
restores accepted work before readiness. The older coordinator is removed. Complete
calibration, synthetic v1 server curves, expanded products and release certificates
remain unresolved production work.


Complete original product graph capture, fitted-output/solver/helper diagnostic
comparison and original quote-risk replay are documented in
[the schema-3 replay contract](../../docs/CALIBRATION-SNAPSHOT-REPLAY.md). Pure native calculations remain provider/storage/MQ/clock neutral.
Existing schema 1/2 identities and numerical controls are unchanged. Library,
market, model, host, production and latency certification are all still open.
