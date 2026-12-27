# Frozen market data sets

A market data set can be frozen for a business date: its values are stored once and never
change. A book's close pins the frozen set it was valued from, so every closing level can be
read back later.

This is the fourth phase of market data management, after
[market overrides](MARKET-OVERRIDES.md). The
[audit and plan](internal/MARKET-DATA-MANAGEMENT-AUDIT.md) lists the later phases.

## What is frozen

| Purpose | Frozen from |
|---|---|
| `desk_close` | The Live runtime's results and the observations the server holds |
| `control` | A copy of a frozen desk close, with the control set's own overrides in place. The desk's overrides of observations and curves are not copied, only its bond levels |
| `live`, `scenario` | Never |

A frozen set holds:

- **`levels`:** each bond's level as its Live result read it, with its source and any override
  it came from.
- **`observations`:** the value of each observable the set selects, from the first source in its
  [fallback chain](MARKET-DATA-RULES.md#fallback-chains) holding a usable value.
- **`missing`:** each selected observable with no value. No source in its chain holds a usable
  value, or two curve groups select it through different chains.
- **`groups_not_in_force`:** each selected curve group not in force at the freeze. None of its
  observations are held.
- **`overrides`:** the set's own overrides in force, copied whole. The override history is
  pruned, and the frozen copy is not.

A set selects observations by curve group, each through a fallback chain of sources, in its
`market_data_set` record:

```json
{"set_id": "DESK-CLOSE", "purpose": "desk_close", "cutoff_utc_seconds": 75600,
 "observations": [{"curve_group_id": "USD-GOV", "fallback": {
     "sources": ["rates-feed"], "when_exhausted": "leave_missing"}}],
 "effective": {"from": "2026-01-01T00:00:00Z", "until": null},
 "provenance": {"source": "desk", "evidence_reference": "sets"}}
```

A value older than its [market data rule's](MARKET-DATA-RULES.md) age limit is stale, and the
chain moves on to its next source.

A set is frozen at the instant its chains are read, with the curve groups, rules and overrides
in force at that instant. Where a group or rule changes while the set is read, its chains are read
again, at most three times in all.

The business date is the UTC date of the values. A date is frozen again as a new version, and
every version stays readable. Freezing unchanged values writes nothing.

## Book closes

Where the server's [`market_data_set_id`](../crates/convex-server/README.md) names a
`desk_close` set, each [book close](../crates/convex-server/README.md#desk-closes-and-pl-since-the-close):

1. reads the current Live results and values the book from them;
2. freezes the set from the same results;
3. names the frozen version in `market_data_set`.

A close refused before step 2 freezes nothing. One that fails after it leaves the frozen version
stored, and does not pin it.

A close freezes the set whichever role its approval policy names. A close taken after the
date's set was signed off freezes a new version, which needs its own sign-off.

The scheduled closes of one day read the results once, so they all pin one version. If the
set cannot be frozen, the close is refused. A sign-off never blocks a close.

With no `market_data_set_id`, or one naming a `live` set, a close pins no set.

## Routes

| Route | Does |
|---|---|
| `POST /api/v1/market/sets/freeze` | Freeze a set now |
| `POST /api/v1/market/sets/sign-off` | Sign off one date's set |
| `GET /api/v1/market/sets?set_id=&business_date=` | One date's record and values |
| `GET /api/v1/market/sets/curves?set_id=&business_date=&curve_group_id=` | A curve group, and those it is built on, built from them |
| `GET /api/v1/market/sets/index-levels?set_id=&business_date=&curve_group_id=&curve_id=` | An inflation curve's index levels by month |

Each `GET` reads the current version, or the one `version=` names.

**Freeze** a desk close with `{"set_id": "DESK-CLOSE"}`. A control set names the version it
copies:

```json
{"set_id": "IPV",
 "copy_of": {"set_id": "DESK-CLOSE", "business_date": "2026-12-04", "version": 2}}
```

**Sign off** with `{"set_id", "business_date"}`, and the version in `If-Match`. Both writes
need `Idempotency-Key`.

If a signed-off set is frozen again with other values, the new version is not signed off. Its
`corrects` names the signed-off version, which stays readable through `version=`.

**Curves** are built from the definitions as they were known when the set was frozen, so one
version always gives the same curves. They are not stored, and Live prices do not read them:
a Live runtime builds the set's groups from the observations, on each group's rebuild
trigger: only an `immediate` or `throttled` group builds when an observation changes. See
[Live curves](CURVE-DEFINITIONS.md#live-curves).

A group [built on other groups](CURVE-DEFINITIONS.md#groups-built-on-other-groups) is built with
every group beneath it, at the set's one instant. The reply holds all their curves, with one
entry of `calibrations` for each calibrated group, those a group is built on before it. A set
that selects a group selects every group beneath it too. A commit refuses a set that lacks one.
Where a group came to depend on another after the set was committed, its curves are refused with
`CURVE_GROUP_NOT_SELECTED` until the set selects that group.

**Published rates** a curve's swaps observe are read as they were known when the set was frozen,
and are not values of the set. A rate due by then and not held is projected or refuses the
curves, by [its group's policy](CURVE-DEFINITIONS.md#published-rates). A fixing recorded since
is read by a later version. When a fixing was recorded is its own `recorded_at`, which its
publisher states, so post each as it is recorded: one posted with an earlier time does change a
frozen version's curves.

**Index levels** are an [inflation curve's](CURVE-DEFINITIONS.md#inflation-curves), built with its
group as above. Each month has its level and a `status`, `published` or `projected`. The months
run from the first published level read to the last a swap fixes; one between two published
levels without its own is left out:

```json
{"curve_id": "I.CPI", "index_id": "US.CPI", "reference_date": "2026-12-04",
 "source_time": "2026-12-04T17:00:00Z", "quality": "valid",
 "levels": [
   {"month": {"year": 2026, "month": 9}, "level": 330.0, "status": "published"},
   {"month": {"year": 2026, "month": 10}, "level": 330.25, "status": "published"},
   {"month": {"year": 2026, "month": 11}, "level": 330.94, "status": "projected"}]}
```

A set holds no index level. A version reads the levels published by the instant its values were
read at, as they were known when it was frozen. A correction published since is read by a later
desk close. A control set's copy of the earlier close keeps that close's instant and does not
read it. A new version is written only where a value of the set, or the version it copies, has
changed.

All five routes need market data access and whole instrument, curve, observable and source
grants.

## Who freezes and who signs off

| Set | Freezes | Signs off |
|---|---|---|
| `desk_close` | trader | Another trader, who is a person |
| `control` | controller | Another controller, who is a person |

An [approval policy](MARKET-OVERRIDES.md#approval-policies) changes this for one purpose, with
`"governed_kind": "dated_market_data_set"`. It sets no `max_open_seconds`, and
`needs_second_subject` false lets whoever froze a set sign it off. A set the schedule froze may be
signed off by anyone with the role and identity the policy names.

## Refusals

| Code | Status | Why |
|---|---|---|
| `APPROVAL_ROLE` | 403 | The policy names another role |
| `SELF_APPROVAL` | 403 | The caller froze the set |
| `APPROVER_NOT_HUMAN` | 403 | The policy needs a person |
| `APPROVAL_ROUTE_REQUIRED` | 403 | A generic reference write named a frozen set |
| `VERSION_CONFLICT` | 409 | `If-Match` is not the current version |
| `SET_SIGNED_OFF` | 409 | Already signed off |
| `CURVE_GROUP_NOT_IN_FORCE` | 422 | The group, or something it reads, was not in force at the freeze |
| `CURVE_GROUP_NOT_SELECTED` | 422 | The group depends on one, named in the message, that the set did not select when it was frozen |
| `SET_CURVES_NOT_BUILT` | 422 | A required value is missing, the curves do not fit, or a group no longer links to those it is built on |
| `NOT_AN_INFLATION_CURVE` | 422 | The curve group builds no inflation curve of the id named |
| `UNAVAILABLE` | 503 | A curve group or rule changed each of the three times the chains were read, or the published rates a group observes could not be read |

## Bounds

| Bound | Value |
|---|---|
| Values in one frozen set | 16,384 |
| One frozen set, as JSON | 16 MiB |
| Curve groups one set selects | 64 |
| Sources in one fallback chain | 8 |
| Characters in a set's ID | 96 |
| Frozen sets one server stores | 100,000 |

Frozen values are never deleted. Each close the desk takes by hand can store another copy of
the set, so a desk that closes many books a day should use the schedule.
