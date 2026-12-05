# Market data rules and fallback

A market data rule says how old an observation may be before it is stale. A market data set's
fallback chain names the sources it reads each observable from, in order of preference.

This is the fifth phase of market data management, after
[frozen market data sets](MARKET-DATA-SETS.md). The
[audit and plan](internal/MARKET-DATA-MANAGEMENT-AUDIT.md) lists the later phases.

## Rules

A rule is a `market_data_rule` record:

```json
{"selector": {"market_data_key": "ois:USD.SOFR:5Y", "source": "rates-feed"},
 "max_age_ms": 60000,
 "effective": {"from": "2026-01-01T00:00:00Z", "until": null},
 "provenance": {"source": "desk", "evidence_reference": "rules"}}
```

- **`selector`** names an observable (`market_data_key`), a source (`source`), both, or neither.
  A selector with neither applies to every observation.
- **`max_age_ms`** is 1 to 86,400,000. A value is stale once its source time or its receipt is
  older than this.

The selector is the rule's identity, so each selector has one rule. A change is a new version
from its start, and `until` ends the rule.

Where several rules select one source's observations of an observable, the most specific one
applies:

| Order | Selector |
|---|---|
| 1 | The observable and the source |
| 2 | The observable |
| 3 | The source |
| 4 | Neither |

An observable's own rule applies before its source's, even where it is looser. Where no rule
applies, a value is stale after one day.

A stale value is still held and read, marked stale. It is not refused. The age is applied in
the same way wherever an observation is read:

- the `state` of each outcome a post to `/api/v1/market/observations` returns;
- the `state` a read of `/api/v1/market/observations` returns;
- the value a [set](MARKET-DATA-SETS.md) freezes, whose quality is then `Stale`.

At commit, a rule naming an observable needs that observable defined, with values that arrive
as observations. A bond's quotes and a fixing are refused: a bond quote's freshness is its
quote requirement's, and a fixing is published, not observed.

Rules are written through `/api/v1/reference/transactions`. That needs the `reference_writer`
role, as for observables and bindings.

## Fallback chains

A set reads each curve group's observations through a fallback chain:

```json
{"set_id": "DESK-CLOSE", "purpose": "desk_close", "cutoff_utc_seconds": 75600,
 "observations": [{"curve_group_id": "USD-GOV", "fallback": {
     "sources": ["rates-feed", "backup-feed"], "when_exhausted": "leave_missing"}}],
 "effective": {"from": "2026-01-01T00:00:00Z", "until": null},
 "provenance": {"source": "desk", "evidence_reference": "sets"}}
```

- **`sources`** names 1 to 8 sources, each once, in order of preference. Each observable is read
  from the first source holding a value that is usable and not stale. A value is unusable where
  its source reports a gap, an error or a closed market, its entitlement is revoked, it was
  invalid, or no image has arrived. A delayed, indicative or manual value is usable, because
  the order is the preference.
- **`when_exhausted`** says what an observable takes when no source in the chain holds a usable
  value that is not stale:

  | Value | The observable |
  |---|---|
  | `leave_missing` | Is listed in the frozen set's `missing` |
  | `take_stale` | Takes the first source's stale value, frozen with quality `Stale`. With none, it is missing |

The frozen value's `source` names the source it was read from. A source not in the chain is
never read. A key that two curve groups select through different chains has no value, because
one key has one value.

A [Live runtime](CURVE-DEFINITIONS.md#live-curves) reads the set it is named with through the
same chains and rules each time it builds a group's curves. An `immediate` or `throttled` group
builds again when a value it read goes stale under its rule, so its chain falls back then.

Writing a set needs a grant for each source in its chains, as for any `source` a reference
write names.

## What is not built

- **No value is quarantined.** A value would be held for a trader's decision only once a rule
  checks the value itself, such as a range.
- **Rules do not apply to bond quotes.** A Live runtime reads its bonds' quotes with their own
  limits.

## Bounds

| Bound | Value |
|---|---|
| Rules stored, ended ones included | 4,096. A commit that adds one more is refused |
| A rule's age limit | 1 to 86,400,000 ms |
| Sources in one fallback chain | 8 |
