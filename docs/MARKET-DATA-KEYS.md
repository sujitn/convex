# Market data keys and source bindings

Convex owns one key for each thing a desk observes, such as the 5-year SOFR OIS rate.
The key says what is observed, never who supplies it. A source binding says how one
source's quotes of that key are read: the provider's identifier, the provider's field
for each side, and the exact scale that turns its number into Convex's unit. Both are
versioned reference master records, so a desk can add a key or move a source to a new
ticker without a release. No provider, transport or field name appears in code.

Values arrive separately, as schema 2 quote events that name the binding version they
were normalized with. A definition holds no value and no observation date, so one
definition serves every day.

This is the first phase of market data management. [Curve definitions](CURVE-DEFINITIONS.md)
built from keys are the second. Overrides, signed-off sets, rules and live rebuilds come
later; the [audit and plan](internal/MARKET-DATA-MANAGEMENT-AUDIT.md) lists them.

## Keys

A key is the canonical rendering of its definition's own fields:

```text
kind:subject[:schedule][:qualifier]
```

The subject's parts are separated by `/`. A key is at most 128 bytes of the reference
token grammar (`[A-Za-z0-9_.:/-]`, starting with a letter or digit). An identity inside
a key, such as a rate index id, may hold neither `:` nor `/`.

| Kind | Subject | Example |
|---|---|---|
| `deposit`, `ois`, `swap`, `fra` | rate index resource | `ois:USD.SOFR:5Y` |
| `ois_future`, `rate_future` | rate index resource (the listed contract is a field) | `ois_future:USD.SOFR:imm.2027-03` |
| `futures_convexity` | rate index resource (the listed contract is a field) | `futures_convexity:USD.SOFR:imm.2027-03` |
| `tenor_basis` | reference index / basis index | `tenor_basis:USD.SOFR/USD.TERM3M:5Y` |
| `xccy_basis` | currency pair / spread leg's index | `xccy_basis:EURUSD/EUR.ESTR:5Y` |
| `repo` | collateral / currency | `repo:UST-GC/USD:1W` |
| `fx_spot`, `fx_points` | currency pair | `fx_spot:EURUSD`, `fx_points:EURUSD:3M` |
| `cds_spread` | entity / seniority / currency | `cds_spread:ACME/senior_unsecured/USD:5Y` |
| `cds_upfront` | entity / seniority / currency / running coupon | `cds_upfront:ACME/senior_unsecured/USD/100bp:5Y` |
| `inflation_zc`, `inflation_yoy` | inflation index | `inflation_zc:US.CPI:10Y` |
| `bond` | instrument / measure | `bond:UST-10Y/yield`, `bond:CORP-1/asw_par` |
| `fixing` | fixing index | `fixing:USD.SOFR` |
| `curve_value` | curve / measure | `curve_value:D.OIS/discount_factor:t50` |

Schedules render as:

| Schedule | Meaning | Rendering |
|---|---|---|
| `spot { tenor }` | from spot, for a tenor | `5Y` |
| `forward_start { start, tenor }` | a tenor after spot, for a tenor | `1Y1Y` |
| `imm { contract }` | a listed contract month | `imm.2027-03` |
| `meeting_dated { meeting }` | from a policy meeting to the next | `mtg.2027-01-28` |
| `explicit { start, end }` | broken dates, stubs and one-off marks | `2027-03-17.2032-03-17` |
| `model_time { years }` | a model time on the curve's own basis | `t50` |

The commit refuses a key that is not its definition's rendering. That makes the key the
observable's identity: two definitions of one observable cannot coexist under two names,
and a key's kind cannot change between versions. A future's key does not render its
listed contract, so a later version keeps that contract too. A non-standard convention on
the same subject and schedule, or a second listed contract on the same index and month,
needs a declared `qualifier`, which the key carries last.

## Observable definitions

An `observable` master record holds the key, the kind, the schedule, the rates
convention, an optional qualifier, the unit, the sides consumed, the effective interval
and provenance. A dated read takes the newest version started by the instant
(`NewestStarted`), so a version with an end retires the key from that end. An
explicit-dated key's interval must end, no later than the start of its end date; a
definition without that end is refused.

Each kind takes only its own schedules, units and sides:

| Kind | Schedules | Units | Convention |
|---|---|---|---|
| `deposit`, `repo` | spot, explicit | decimal or percent rate | rates, one leg |
| `ois` | spot, forward start, meeting-dated, explicit | decimal or percent rate | rates, two legs |
| `swap` | spot, forward start, explicit | decimal or percent rate | rates, two legs |
| `fra` | forward start, explicit | decimal or percent rate | rates, one leg |
| `ois_future`, `rate_future` | IMM month | 100 minus rate | none |
| `futures_convexity` | IMM month | decimal rate | none |
| `tenor_basis`, `xccy_basis` | spot, forward start, explicit | basis points | rates, two legs |
| `fx_spot` | none | exchange rate | FX |
| `fx_points` | spot, explicit | forward points | FX |
| `cds_spread` | spot, explicit | basis points | none |
| `cds_upfront` | spot, explicit | upfront fraction | none |
| `inflation_zc`, `inflation_yoy` | spot in months or years, explicit | decimal or percent rate | inflation swap |
| `bond` | none | price per 100, yield decimal, or basis points for a spread | none |
| `fixing` | none | decimal or percent rate | none |
| `curve_value` | model time | the measure's: a rate, a discount factor or a survival probability | none |

A curve value, a fixing and a futures convexity are a mid. A `bond` level's spread names a library spread
type (`ZSpread`, `GSpread`, `ISpread`, `AssetSwapPar`, `AssetSwapProceeds`,
`AssetSwapYieldYield`, `CrossCurrencyAssetSwapYieldYield`, `OAS`, `Credit`,
`DiscountMargin`).

At commit, the definition's resources must exist: its rate or inflation indices, its listed
contract, its CDS reference entity and its bond. An FX spot or forward's convention must be
an FX convention, and an inflation swap's an inflation swap convention on its index. Any
other kind's must be a rates convention with the kind's leg count, whose floating legs pay
one of the kind's rate indices:

- **A cross-currency basis swap's** two legs are floating. One pays the key's index, and
  the two legs' indices are in the pair's two currencies.
- **Only a cross-currency basis swap's leg** may reset its notional.

A `bond` level's values are the bond's own quotes, and a `fixing`'s are published
fixings. Neither arrives as an observation, so they are refused at the observation route.
Phase 2 reads them where they already live.

### Futures convexity

An `ois_future` is the price of a listed contract on an overnight index, and a
`futures_convexity` how far its rate is above the forward rate over its window, as a decimal:
`0.00002` for 0.2 bp. A convexity is supplied and approved like any observation, at least once a
day under the ageing rules, and a [curve's futures node](CURVE-DEFINITIONS.md#overnight-index-futures)
reads it. No model here estimates one.

A commit of either checks the contract and the rate index it names:

- the contract settles on that index, which is an overnight one, over the key's month and in the
  index's currency;
- it accrues on the index's calendar, by id;
- its own `convexity` is `not_admitted`, so a curve has one source for it;
- neither it nor the observable states an end date. A date would take every curve that reads it
  out of force that day. A build leaves an ended contract out by itself.

A build checks the contract and the index again, since either may have changed on its own.

## Rates conventions

A convention pack's settings are a bond's, written bare as they always were, a rates
instrument's, under `rates`, an FX pair's, under `fx` ([below](#fx-conventions)), or an
inflation swap's, under `inflation_swap` ([below](#inflation-swap-conventions)):

```json
{"convention_id": "USD-SOFR-OIS",
 "settings": {"rates": {"spot_lag_business_days": 2, "legs": [
   {"rate": {"kind": "fixed"}, "frequency": "Annual", "day_count": "Act360",
    "business_day_convention": "ModifiedFollowing", "calendar": "USNY",
    "payment_lag_business_days": 2, "end_of_month": false, "stub": "short_first"},
   {"rate": {"kind": "floating", "rate_index": {"id": "USD.SOFR", "version": 1}},
    "frequency": "Annual", "day_count": "Act360", "business_day_convention": "ModifiedFollowing",
    "calendar": "USNY", "payment_lag_business_days": 2, "end_of_month": false,
    "stub": "short_first"}]}},
 "effective": {"from": "2026-01-01T00:00:00Z", "until": null},
 "provenance": {"source": "desk", "evidence_reference": "conventions"}}
```

A rates convention has one or two legs, a spot lag of at most 5 business days and a
payment lag of at most 10. Each leg names its calendar by id, and reads the version in
force at the cutoff; the calendar must be in force when the convention starts. A floating
leg pins its rate index, whose own conventions (lookback, shift, lockout, fixing offset)
apply. Dates come from these rules and the observable's schedule; none is
inferred from a currency or an index name.

A leg's `notional` is `constant`, the default, which is left out when written, or
`resets_to_fx_forward`. A resetting leg is one leg of a two-floating-leg convention, and
only a cross-currency basis swap may have one: a EUR/USD basis convention whose SOFR leg
resets each period to the FX forward, beside a constant €STR leg, is written

```json
{"convention_id": "EURUSD-XCCY",
 "settings": {"rates": {"spot_lag_business_days": 2, "legs": [
   {"rate": {"kind": "floating", "rate_index": {"id": "EUR.ESTR", "version": 1}},
    "frequency": "Quarterly", "day_count": "Act360", "business_day_convention": "ModifiedFollowing",
    "calendar": "USNY", "payment_lag_business_days": 2, "end_of_month": false,
    "stub": "short_first"},
   {"rate": {"kind": "floating", "rate_index": {"id": "USD.SOFR", "version": 1}},
    "frequency": "Quarterly", "day_count": "Act360", "business_day_convention": "ModifiedFollowing",
    "calendar": "USNY", "payment_lag_business_days": 2, "end_of_month": false,
    "stub": "short_first", "notional": "resets_to_fx_forward"}]}}}
```

The spread is quoted on the leg that pays the key's index, whichever leg that is. A
pricing configuration's
[`cross_currency_basis`](../crates/convex-server/README.md#the-cross-currency-basis-swap)
names such a convention, and reads its own par spread on the funding currency's leg.

### FX conventions

An FX convention dates a pair's spot and forwards, and scales its points:

```json
{"convention_id": "EURUSD-FX",
 "settings": {"fx": {"pair": {"base": "EUR", "quote": "USD"}, "spot_lag_business_days": 2,
   "base_calendar": "TARGET", "quote_calendar": "USNY", "points_scale": 10000}}}
```

- **`pair`** names two currencies in their quoted order. A commit refuses an FX spot or
  forward of any other pair on it, a USD/EUR forward on a EUR/USD convention included.
- **`spot_lag_business_days`** is at most 5, counted in days open on both calendars.
- **`base_calendar` and `quote_calendar`** name the pair's two calendars by id. Each must be
  in force when the convention starts.
- **`points_scale`** turns the forward less spot into points: points are that difference
  times the scale, a power of ten up to 10^8. It is 10,000 for EUR/USD and 100 for USD/JPY.

How a curve dates FX forwards from it is in
[curve definitions](CURVE-DEFINITIONS.md#curves-under-another-currencys-collateral).

### Inflation swap conventions

An inflation swap convention says when a swap starts and how it reads its index:

```json
{"convention_id": "USD-CPI-ZC",
 "settings": {"inflation_swap": {"index_id": "US.CPI", "spot_lag_business_days": 2,
   "calendar": "USNY", "observation_lag_months": 3, "index_reading": "interpolated"}}}
```

- **`index_id`** names an [inflation index](../crates/convex-ports/REFERENCE_MASTER.md) held by
  the reference master.
- **`spot_lag_business_days`** is at most 5, counted on `calendar`, which must be in force when
  the convention starts.
- **`observation_lag_months`** is at most 12: with 3, a December date reads September.
- **`index_reading`** is `monthly`, that month's level whatever the day, or `interpolated`,
  that level moved towards the next month's by the day of the month.

A swap's growth is counted in whole months, so its tenor is in months or years.

## Source bindings

A `source_binding` master record is keyed by the (key, source) pair:

```json
{"market_data_key": "ois:USD.SOFR:5Y", "source": "rates-feed",
 "external": {"kind": "provider", "namespace": "rates-feed", "value": "SOFR-OIS-5Y"},
 "fields": {"bid": "BID", "ask": "ASK"},
 "scale": "0.01",
 "effective": {"from": "2026-01-01T00:00:00Z", "until": null},
 "provenance": {"source": "desk", "evidence_reference": "bindings"}}
```

`fields` names the provider's field for each side it supplies, at least one. `scale` is
an exact decimal above 0 and at most 1,000,000: the provider's number times the scale is
the value in the definition's unit, here a percent read as a decimal rate. The binding's
observable must exist at commit.

The connector that reads the provider applies the binding, outside Convex, and each
event names the binding version it applied. A source is never composited with another:
a key has one value per source.

## Observations

An observation is a schema 2 quote event. It has the bond quote's envelope, keyed by
market data key and source, naming its binding version, with `bid`, `ask` and `mid`
sides:

```json
{"schema_version": 2,
 "key": {"market_data_key": "ois:USD.SOFR:5Y", "source": "rates-feed"},
 "binding_version": 1,
 "session": "rates-feed/A", "sequence": 1,
 "source_time_ms": 1790000000000, "receive_time_ms": 0,
 "quality": "live", "entitled": true, "entitlement_tags": [], "evidence_reference": null,
 "event": {"kind": "image", "fields": [
   {"field": "bid", "update": {"action": "set", "value": {"value": "0.0341", "unit": "decimal_rate"}}},
   {"field": "ask", "update": {"action": "set", "value": {"value": "0.0343", "unit": "decimal_rate"}}}]}}
```

Schema 1 is unchanged: a bond quote names no binding, its twelve fields keep their fixed
units, and every schema 1 event, requirement and snapshot keeps its exact bytes and
digest. A schema 1 consumer refuses a schema 2 event at its version check, and a bond
field on a schema 2 event fails to parse.

`POST /api/v1/market/observations` takes `{"events": [...]}`, 1 to 256 events, and admits
the batch whole or not at all. Each event must:

- pass the event contract (`INVALID_EVENT`);
- name a key with a definition in force at its source time (`UNKNOWN_KEY`) whose values
  arrive as observations, not a bond level or a fixing (`NOT_OBSERVED`);
- name a binding of its key and source at its version, recorded by receipt and in force
  at its source time (`UNBOUND_SOURCE`);
- touch only sides the definition consumes and the binding supplies (`UNSUPPLIED_SIDE`),
  each value in the definition's unit (`WRONG_UNIT`);
- carry a source time no later than the server's receipt time (`FUTURE_SOURCE_TIME`);
- fit within 4,096 (key, source) pairs held (`TOO_MANY_OBSERVATIONS`) and 8 sources a key
  (`TOO_MANY_SOURCES`).

Any refusal answers 422 `OBSERVATIONS_REJECTED` with the first 64 rows, and nothing is
assembled. An admitted batch answers 202 with the receipt time stamped on every event
and each event's outcome:

```json
{"accepted": 2, "receive_time_ms": 1790000000250,
 "outcomes": [{"outcome": "applied", "state": "live"}, {"outcome": "duplicate", "state": "live"}]}
```

Events are assembled with the bond quotes' own rules: a reset adopts a session, a delta
needs the next sequence, an image is taken at any higher sequence, an exact repeat is
`duplicate` and a lower sequence is `out_of_order`, neither changing anything. A crossed
bid and ask is `invalid` and blocks the key until its next image. So is a delta that would
leave the key's sides in two units, as after its definition's unit changes: a new unit
takes a whole image.

`GET /api/v1/market/observations?market_data_key=…[&source=…]` returns each source's last
observation of the key, ordered by source, with every field's value, unit, source and
receipt time and sequence, and the key's state. A value is `stale` once older than its
[market data rule's](MARKET-DATA-RULES.md) age limit, or one day where no rule applies, in a
read and in a post's outcomes alike. Observations are kept in memory only, as
Live quotes are: a restart starts empty and waits for images.

Access: posting needs `CurveWrite` (the `reference_writer` role) on market data, scoped
to each event's key (`observable` resources) and source. Reading back needs `MarketRead`
with a grant for the key and for each source the reply holds; a read that names no
`source` is refused unless every source of the key is granted.

## Adapters

The [market data adapter](../tools/MARKET-DATA-ADAPTER.md) and the
[stream adapter](../tools/MARKET-DATA-STREAM.md) carry an `observation` record kind, whose
payload is one complete schema 2 event. The adapter sends consecutive observations as one
request of up to 256 events and 1 MiB, expects 202, and converts nothing. A stream
subscription may list `observations` as (key, source) pairs, at most 4,096, and an image
frame must cover each. At a stream session's start the connector sends each pair a
`reset` and then an `image`; the adapter forwards them as given.

## Fixtures

The showcase and desk demo seeds hold the first keys: one `curve_value` key for each
supplied node of their synthetic curves, bound to the curves' synthetic source. A
discount factor or survival probability of 1 at time 0 is a curve's definitional origin
and has no key. No public-data fixture is read by any tested path, so none was moved.

## Bounds

| Bound | Value |
|---|---|
| Key | 1–128 bytes |
| Tenor | positive, at most 150 years |
| IMM month | 1900–2200 |
| Explicit dates | ordered, within 150 × 366 days |
| Model time | 0–150 years |
| CDS running coupon | 1–10,000 bp |
| Provider field | 1–64 visible ASCII bytes |
| Binding scale | above 0, at most 1,000,000 |
| Rates convention | 1–2 legs; spot lag ≤ 5, payment lag ≤ 10 business days |
| Observation batch | 1–256 events |
| Observations held | 4,096 (key, source) pairs; 8 sources a key |

The reference master's own bounds apply to every definition and binding: 256 changes a
command, with its record, commit and version ceilings.

## Not covered yet

[Curve definitions](CURVE-DEFINITIONS.md) name keys, and an instance is built from a
definition and one set of values. Until market data sets arrive, those values are
supplied to the builder, and the Live runtime prices from stored curves as before.
Overrides, market data sets, validation rules, fallback and calendars as data follow.
