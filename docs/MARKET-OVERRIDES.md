# Market overrides and approval

An override is a value a person sets in place of an observed one. It belongs to one market
data set, replaces one target, and stops applying at its expiry. A desk's mark of a bond's
level is an override too, so marks survive a restart.

Some changes need a second person. An approval policy says which, who proposes and who
approves.

This is the third phase of market data management, after
[market data keys](MARKET-DATA-KEYS.md) and [curve definitions](CURVE-DEFINITIONS.md). The
[audit and plan](internal/MARKET-DATA-MANAGEMENT-AUDIT.md) lists the later phases.

## Market data sets

A `market_data_set` master record names a set, says what it is for, and says when its
business day ends. It holds no market value: a business date's values are
[frozen](MARKET-DATA-SETS.md) separately.

```json
{"set_id": "DESK-CLOSE", "purpose": "desk_close", "cutoff_utc_seconds": 75600,
 "effective": {"from": "2026-01-01T00:00:00Z", "until": null},
 "provenance": {"source": "desk", "evidence_reference": "sets"}}
```

| Purpose | For | Who overrides it |
|---|---|---|
| `live` | Intraday pricing | Traders |
| `desk_close` | The desk's marks at the end of its day | Traders |
| `control` | Independently verified prices | Controllers only |
| `scenario` | Named for configuration | No one: it takes no override |

A set's purpose never changes. One identity never holds both the `trader` and `controller`
roles: an access policy granting both is refused.

## What an override replaces

| Target | Replaces | Value's unit |
|---|---|---|
| `bond_level { instrument_id }` | One bond's level | `price_per100`, `yield_decimal` or `spread_basis_points` |
| `observation { market_data_key }` | Every side of one observable | The observable's |
| `curve_node { curve_id, label }` | One node of one curve | The node's observable's |
| `curve_shift { curve_id }` | Every value of one curve, in parallel | `spread_basis_points` |

A set holds one override of each target, so two never conflict. A later version replaces
the earlier one.

### Bonds in the Live runtime

A server's [`market_data_set_id`](../crates/convex-server/README.md) names the set its
Live runtime reads. A `bond_level` override in that set stands in for the bond's quote:

- It must be in the unit the bond's pricing rule quotes, and within its method's range. A
  price for a bond quoted by its spread is refused. A `control` set takes any unit.
- It is current until it expires, however long ago it was set. The quote's age limit does
  not apply to it.
- At expiry the bond goes back to its source's latest quote. With none, its result says the
  quote is missing.
- Each result's snapshot names the override's set, version and expiry.

A write reaches the runtime at once. The runtime reads no override on a tick. If a read
fails, the runtime stops, as it does when a curve read fails.

### Curves

`build_curve_instances` takes the overrides a build applies:

- An override of a node wins over one of its key.
- A node's declared spread is still added.
- A shift moves only a curve supplied as zero rates or zero spreads. A shift of any other
  curve is refused when it is set. A curve redefined while a shift is in force is refused as
  `Unsupported` until the shift ends.
- The curve's `input_versions` name each override applied, as `market_override`.

These apply only to curves built from definitions. A curve the Live runtime has built prices
its results and every request that prices now. A stored curve is not moved, and a request
reads one where the runtime has not built the curve's group yet or does not build it
([Live curves](CURVE-DEFINITIONS.md#live-curves)).

## Desk marks

`POST /api/v1/market/levels` saves each mark as a `bond_level` override in the set
`market_data_set_id` names, until the set's next weekday cutoff. See the server's
[desk levels](../crates/convex-server/README.md#desk-levels).

## Setting an override

```text
PUT /api/v1/market/overrides
Idempotency-Key: ust10-stale-1
If-Match: 3
```

```json
{"set_id": "DESK-CLOSE",
 "target": {"kind": "bond_level", "instrument_id": "BOND-001"},
 "value": {"value": "125", "unit": "spread_basis_points"},
 "reason": "stale_source", "note": "no update since 14:00",
 "expires_at": "2026-12-04T21:00:00Z"}
```

`If-Match` names the version being replaced. It is absent for a target's first override, and
where the target's override has expired, since no read returns an expired override.
`reason` is `stale_source`, `source_error`, `unquoted` or `price_verification`.

| Reply | Meaning |
|---|---|
| 201, 200 | Committed, as its first or a later version |
| 202 | Proposed: it applies once approved |

- **Approve:** `POST /api/v1/market/overrides/approve`, with `{"set_id", "target"}` and the
  proposal's version in `If-Match`.
- **Withdraw a proposal:** `POST /api/v1/market/overrides/withdraw`, the same way.
- **End an override early:** `PUT` it again with an earlier `expires_at`. With the same value,
  this is allowed even if its target or its bond's pricing rule has changed since.
- **Read:** `GET /api/v1/market/overrides?set_id=DESK-CLOSE` lists the overrides in force and
  the open proposals. `GET /api/v1/runtime/curves` shows each override a Live curve is built on
  beside its source's own value
  ([Reading the curves](CURVE-DEFINITIONS.md#reading-the-curves)).

A target has at most one open proposal, and a later `PUT` that proposes replaces it.

## Trying an override on the Live curves

`POST /api/v1/market/overrides/trial` takes `PUT`'s body, shows what the override would do to
the curves the Live runtime builds, and sets nothing:

```json
{"evaluated_at": "2026-10-07T14:30:05Z", "broken_group": null, "groups": [
  {"before": {"curve_group_id": "USD", "status": "built", "…": "…"},
   "after": {"curve_group_id": "USD", "status": "built", "…": "…"}}]}
```

- **`groups`** are the curve groups it moves: those with a curve that takes the value, and every
  group that depends on one. Each is as
  [`GET /api/v1/runtime/curves`](CURVE-DEFINITIONS.md#reading-the-curves) shows it, `before` and
  `after` the override.
- **The override is what differs.** `before` is the group's last build. `after` is built on the
  values that build read, with the set's overrides in force now and this one. Its curves keep
  that build's `version`, though their rates differ: no result is priced on a trial.
- **No group is moved** by a bond's level, by an override in a set the runtime does not read, or
  by one no curve takes. `groups` is then empty, even for an override `PUT` refuses as invalid:
  one of a node the curve does not have, or in another unit.
- **`broken_group`** is the group the override would be refused for, with the `reason`.

The caller needs what reading the curves needs: `reader`, and market data and whole curve,
observable and source grants.

**An override that breaks a curve is refused** with `OVERRIDE_BREAKS_CURVE`, whether it is set,
proposed or approved. It breaks one where a group's last build has curves and the same build with
the override has none:

```text
with this override curve group USD is not built: NoRoot: curve D.OIS cannot be fitted to 10Y:
no zero rate from -0.08 to 0.15 gives its quote
```

- **The instrument named is where the fit stopped.** Instruments are fitted in order of maturity,
  so a wrong value can fail the fit of a later one.
- **A curve that is already broken refuses nothing,** so it can be repaired one value at a time.
  Nor does a curve the runtime has not built yet.
- **Ending an override sooner is never refused for it.**
- **A trial that cannot be made refuses nothing,** as where the fixings cannot be read. The
  server logs it.
- **A trader without a grant on each of the group's curves** is told only that a curve group is
  not built.

A value can fit and still be wrong: a 10-year rate of 9% does. The trial shows what it does to
the curve. The [desk app's Curves screen](../desk/README.md#the-curves) draws it, and proposes
only a value it has tried.

## Proposing without committing

`POST /api/v1/market/overrides/propose` takes `PUT`'s body and headers and always opens a
proposal, answering 202: under local development too, and under a policy that would commit the
change at once.

- It refuses a target whose open proposal could still be approved (`PROPOSAL_OPEN`), so it never
  replaces anyone's proposal. One that has been open longer than its policy allows, whose
  override would already have expired, or made against a version since replaced, no longer
  stands in the way.
- It refuses an idempotency key a commit was made under, so its reply is always a proposal.

The [MCP server's `propose_override`](../crates/convex-mcp/README.md#server-tools) calls only
this route.

## Approval policies

With no policy in force, each kind of change takes its default:

| Change | Proposes | Approves | Second person |
|---|---|---|---|
| A desk mark | trader | — | No |
| An override of a `live` or `desk_close` set | trader | trader | Yes |
| An override of a `control` set | controller | controller | Yes |
| A frozen `desk_close` set's [sign-off](MARKET-DATA-SETS.md) | trader | trader | Yes |
| A frozen `control` set's sign-off | controller | controller | Yes |
| A [calendar](#calendars) | reference writer | reference writer | Yes |
| An approval policy | operator | operator | Yes |

Except for desk marks, the approver must be a person. A service may propose. A policy may say
`approver_identity: any` to let a service approve.

`PUT /api/v1/approval-policies` proposes another rule for one scope, and a second operator
approves it through `POST /api/v1/approval-policies/approve`. This one makes desk marks wait
for a second trader, who has an hour:

```json
{"governs": {"governed_kind": "market_override", "scope": "desk_marks"},
 "rule": {"proposer_role": "trader", "approver_role": "trader",
          "needs_second_subject": true, "approver_identity": "human",
          "max_open_seconds": 3600}}
```

`scope` is `desk_marks` or `{"purpose": "live"}`, with any set purpose, for overrides, and
`reference_data` for calendars. Traders propose desk marks, controllers propose and approve a
control set's changes, either role may do the rest of the overrides, and reference writers
propose and approve calendars. Where `needs_second_subject` is false, both roles are the same.
An approval is judged by the rule in force when it is made.

A book's limits keep their own routes and records, under the same kind of rule.

## Calendars

A calendar change moves every date on the calendar, so it is approved like an
override:

- **Propose:** `PUT /api/v1/reference/calendars` with the calendar's whole definition, as the
  reference master stores it. `If-Match` names the version it replaces, absent for a new
  calendar, and `Idempotency-Key` is required. It answers `202` with the open proposal, or
  `200` or `201` with the calendar where the rule commits it at once.
- **Approve or withdraw:** `POST /api/v1/reference/calendars/approve` or `.../withdraw` with
  `{"calendar_id": "USNY"}`, `If-Match` naming the proposal's version. The caller needs a
  grant for the source the proposed calendar names, as its proposer did.
- **Read:** `GET /api/v1/reference/calendars/proposals` lists the open proposals.
  `GET /api/v1/reference/masters/calendar` lists the calendars, and
  `GET /api/v1/reference/calendars/holidays?calendar_id=&version=&year=` reads one version's
  weekend days and holidays in a year, as pricing reads them. A compiled calendar and a stored
  table of the same weekend days and holidays read the same. A year a compiled calendar's
  holiday data does not reach is refused, not read as having no holidays.

The admin app's Calendars, Overrides and Approvals screens list open proposals, and approve or
withdraw each through its own route. The admin app holds one token, so approving under a
controller's policy takes the controller's token.

What commits is the definition as proposed: its effective dates and provenance, the source of
its holidays, are not rewritten at approval. The proposal's history keeps who proposed it and
who approved it.

`POST /api/v1/reference/transactions` and `/api/v1/reference/import` take a calendar only
where its rule commits it at once for the caller: under local development, or under a policy
that needs no second subject. Elsewhere they refuse the whole command with
`APPROVAL_ROUTE_REQUIRED`. Such a command holds the approval lock from that check until it
commits, so a policy approved meanwhile waits for it. A retry of a command already committed
under its key answers as it first did, even after the policy has changed. The offline `convex-core-inputs` importer loads a store before the
server serves it, under the operator's authority, and is outside approval.

## Refusals

| Code | Status | Why |
|---|---|---|
| `SELF_APPROVAL` | 403 | The approver proposed the change |
| `APPROVER_NOT_HUMAN` | 403 | The policy needs a person |
| `APPROVAL_ROLE` | 403 | The policy names another role |
| `APPROVAL_ROUTE_REQUIRED` | 403 | A generic reference write named an override, a frozen set, a policy or a proposal, or a calendar its rule does not commit at once |
| `VERSION_CONFLICT` | 409 | `If-Match` is not the current version, or names an override that has expired |
| `PROPOSAL_OPEN` | 409 | The route that only proposes found an open proposal for the target that could still be approved |
| `PROPOSAL_CLOSED` | 409 | Already approved or withdrawn |
| `PROPOSAL_EXPIRED` | 409 | Open longer than its policy allows |
| `PROPOSAL_OUTDATED` | 409 | What it replaces has changed since |
| `OVERRIDE_EXPIRED` | 409 | The override would already have expired |
| `SET_OVERRIDES_EXCEEDED` | 409 | The set holds its most overrides |
| `OVERRIDE_BREAKS_CURVE` | 422 | A [curve group the Live runtime has built](#trying-an-override-on-the-live-curves) could not be built with it |

Under `local_development` requests carry no identity. Every change commits at once, except one
sent to the route that only proposes, and any caller may approve or withdraw a proposal.

## Bounds

| Bound | Value |
|---|---|
| An override's life | 30 days |
| A proposal's life, where its policy sets one | 30 days |
| Overrides in force in a set, desk marks aside | 4,096 |
| Overrides one curve reads | 253 |
| A note | 1,024 bytes |
| Superseded desk marks kept | 1 day |
| Superseded versions of other overrides kept | 7 days |
| Retries under one idempotency key | 1 day, or 10 minutes to approve or withdraw a desk mark |

The current version of every override is kept, expired or not. After its limit, a retry may
be taken as a new request.
