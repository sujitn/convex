# Curve definitions and instances

A curve definition says what a curve is and which market data keys its nodes read. It
holds no market value and no reference date, so one definition serves every business day
it is in force. Each day's values arrive separately, and an instance builder combines the
definition with one set of resolved values. The result is the record pricing already reads:

- a stored curve recipe for a native curve;
- a calibration capture for a calibrated one, with the native curves connected to it.

Definitions and groups are versioned reference master records, so a desk can add a node
or change an interpolation without a release.

This is the second phase of market data management, after
[market data keys and source bindings](MARKET-DATA-KEYS.md). The
[audit and plan](internal/MARKET-DATA-MANAGEMENT-AUDIT.md) lists the later phases.

## Curve definitions

A `curve_definition` master record is keyed by its curve and read by the newest version
started (`NewestStarted`), so a node change applies from a date:

```json
{"curve_id": "D.OIS", "currency": "USD",
 "construction": {
   "role": {"kind": "Discount", "collateral_currency": "USD"},
   "time_basis": "Act365Fixed", "representation": "DiscountFactors",
   "interpolation": "LogLinear", "extrapolation": "None", "calibration": "Direct"},
 "form": {"kind": "nodes"},
 "origin": {"value": "1", "pillar": "model_time"},
 "nodes": [
   {"label": "50Y", "market_data_key": "curve_value:D.OIS/discount_factor:t50",
    "side": "mid", "date_rule": {"kind": "model_time"}, "required": true}],
 "depends_on": [],
 "effective": {"from": "2026-01-01T00:00:00Z", "until": null},
 "provenance": {"source": "desk", "evidence_reference": "curves"}}
```

`construction` holds the library recipe's own fields, written as the library writes
them: `role`, `time_basis`, `representation`, `interpolation`, `extrapolation` and
`calibration`. A curve's key, reference date, values and dependencies come from the
instance, so `construction` holds none of them. The engine decodes it strictly, at
commit and again at build. An unknown field is refused, never defaulted.

Three fields are only for some curves:

- `fra_settlement` (`AtStart` or `AtEnd`) is required on a curve with an FRA node.
- `fit` holds a calibrated curve's fit settings (see below).
- `seasonal_factors` holds an inflation curve's twelve factors, if it has any (see
  [Inflation curves](#inflation-curves)).

## Forms

`form` says how the nodes become the curve:

| Form | Nodes | Node kinds | Calibration | Built as |
|---|---|---|---|---|
| `nodes` | 1–1,024, counting an origin | `curve_value` | `Direct` | stored recipe, `Nodes` source |
| `flat_forward`, `monotone_convex`, `piecewise_constant` | 1–1,024 | `curve_value` | `Direct` | stored recipe, that source |
| `zero_spread { base }` | 1 | `curve_value` of `zero_spread` | `Direct` | stored recipe, a continuous zero spread over `base` |
| `discount_equivalent { base }` | none | — | `Direct` | stored recipe, `base`'s discount function |
| `overnight_projection { discount }` | none | — | `Direct` | stored recipe, a zero-basis projection of `discount`; or fitted with a calibrated `discount` |
| `money_market` | 1–1,023 | `deposit`, `fra` | `Piecewise` | stored recipe, an exact deposit and FRA chain |
| `zero_coupon_inflation_swaps` | 1–128 | `inflation_zc` | `Piecewise` | stored recipe, the index's published levels and the swaps |
| `calibrated` | 1–128 | any other instrument kind: not `curve_value`, `fixing`, `futures_convexity` or an inflation swap | `Piecewise`, `Global`, `Parametric`, `Ufr` or `CreditGlobal` | calibration capture |

Each deposit or FRA in a `money_market` chain must start at the reference date or where an
earlier one ends; the library refuses any other start rather than interpolate it. Its nodes
sit at their instruments' end dates, the only pillar a stored recipe can hold.

A native form connected to a calibrated curve by dependencies is held in the capture
instead of a stored recipe (see [Calibrated curves](#calibrated-curves)).

A native curve's `depends_on` names exactly the curve it is built from, or nothing. A
calibrated curve names every other curve its instruments read.

A supplied curve value must be the measure its representation reads:

| Representation | Measure |
|---|---|
| `DiscountFactors` | `discount_factor` |
| `ZeroRates` | `zero_rate` |
| `SurvivalProbabilities` | `survival_probability` |
| `IssuerSpreads` | `zero_spread` |

A curve of supplied discount factors or survival probabilities may declare its `origin`:
the value 1 at model time zero or at the reference date. The origin is part of the
definition, never market data.

## Nodes

| Field | Meaning |
|---|---|
| `label` | The sensitivity bucket, unique within the curve |
| `market_data_key` | The observable the node reads |
| `side` | `bid`, `ask` or `mid`; the observable must consume it |
| `date_rule` | Where the pillar sits (below) |
| `clash` | Optional: `{min_gap_days, drop: this_node \| other_node}` |
| `convexity` | An `ois_future` node's convexity, required there and refused elsewhere: `{"kind": "zero"}`, or `{"kind": "observed", "market_data_key": ...}` ([below](#overnight-index-futures)) |
| `declared_spread` | Optional: added to the value, in the observable's unit; refused on an `ois_future` node |
| `tolerance` | The repricing tolerance in the observable's unit; required on a `money_market`, `zero_coupon_inflation_swaps` or `calibrated` node but an FX spot, which nothing reprices, and refused elsewhere |
| `required` | Whether the curve cannot be built without the node's value; an optional node with no value is left out |

Date rules:

| Rule | Pillar |
|---|---|
| `model_time` | A `curve_value`'s model time, on the curve's time basis |
| `end_date` | The instrument's end: a deposit's maturity, an FRA's accrual end, a swap's last payment, where a future's last rate ends, a bond's maturity, an FX spot's settlement |
| `explicit { date }` | That date. The definition must end by the end of that date, since the pillar is then in the past. A piecewise repo curve takes only `end_date`, where the library fits a loan, and so does an `ois_future` node |

A clash policy compares dated pillars. When this node's pillar falls within
`min_gap_days` of another kept node's, one of the two is dropped, in node order.

## Calibrated curves

A calibrated curve's nodes are full instruments. Their dates come from the observable's
schedule and its rates convention: the spot lag, adjustment, end-of-month rule, calendars
and payment lags, plus the rate index's fixing offset and overnight conventions. Nothing
is inferred from a currency or an index name.

An overnight, term, tenor basis or cross-currency basis swap has whole periods where its tenor
is a whole number of them, on whatever day the tenor ends, except in a shorter last month:

- **Its periods roll back from the tenor's end as counted from its start,** before that end is
  adjusted to a business day. Each leg then adjusts its own dates on its calendar. Two years
  from Friday 9 October 2026 end on 9 October 2028, Columbus Day. The swap pays on the 10th,
  and its periods still run from the 9th.
- **Month ends.** On a leg with `end_of_month`, a tenor from the last day of a month ends on
  one, and its periods keep to them. From any other day they do not, even where the tenor
  happens to end on a month's last day. Last means the calendar's last day: a start on Friday
  29 January 2027, the month's last business day, is not one.
- **A shorter last month.** A tenor from the 29th, 30th or 31st that ends in a month without
  that day is not a whole number of periods, unless the leg has `end_of_month` and starts on
  its month's last day. The stub `short_first` starts the swap with a short period, and `none`
  refuses it. 18 months from 31 August 2027 end on 28 February 2029, and the short period ends
  on 29 November 2027, since the 28th is a Sunday.
- **Explicit dates** are taken as given, and the periods roll back from the end given.
- **A cross-currency basis swap** exchanges both notionals on the same dates. It is refused on
  a day its legs' calendars or adjustments would start or end them apart, so give both legs
  one calendar that holds both centres' holidays.

A build refuses to take a date from a pinned calendar that does not cover it. Each calendar
in a capture also covers 400 days before the reference date and 400 days after the last
instrument date. An FX convention's two calendars are in the capture of any curve whose
forwards they date, and each forward's delivery is among its instrument dates.

The terms no rates convention holds are the definition's declared `fit`, by library
family:

```json
"fit": {"family": "rates",
  "bootstrap": {"lower_zero": -0.08, "upper_zero": 0.15, "max_iterations": 100},
  "overlap_policy": "Reject",
  "swaps": {"notional": "1000000", "side": "PayFixed", "rounding": "Unrounded",
    "negative_coupons": "Allow",
    "collateral_agreement": {"id": "CSA-USD", "version": 1},
    "term_resets": [{"rate_index_id": "USD.TERM3M", "tenor_months": 3,
      "rate_period": "ResetInterval", "reset_adjustment": "ModifiedFollowing",
      "fixing_adjustment": "Unadjusted", "index_end_of_month": false,
      "index_end_adjustment": "Unadjusted"}]},
  "history": {"unpublished": "Forecast", "final_only": true, "on_payment": "Include"},
  "controls": {"jacobian_step": 1e-6, "minimum_singular_ratio": 1e-10, "svd_iterations": 1000}}
```

Each family has its own fit settings:

- **`rates`** fits discount and projection curves from deposits, FRAs, OIS, swaps, tenor basis
  swaps and [overnight index futures](#overnight-index-futures), and a discount curve under
  another currency's collateral from FX forwards and cross-currency basis swaps
  ([below](#curves-under-another-currencys-collateral)).
  - A piecewise fit has a `bootstrap` bracket.
  - Swaps take the declared `swaps` terms. A floating leg projects on the curve itself, or
    on the first projection curve for its index that the curve depends on. A fitted
    discount curve's own index projects on its zero-basis overnight projection: the one
    group member of the `overnight_projection` form over it, which is fitted with it. That
    projection has its discount curve's currency, time basis, interpolation and
    extrapolation.
  - Each swap is collateralized on the curve itself, or on the discount curve it depends on.
- **`cash`** fits repo curves from repo rates. Government and issuer spread curves are
  accepted too, and their bond-level nodes are refused at build (below).
- **`credit`** is accepted, and its CDS nodes are refused at build (below).

The curves of one group share their numerical controls and history policy. The capture
holds the publication rule of each rate index an FRA, a swap or a future observes: its business-day
lag on its calendar, at its time of day. The library times each fixing by it, so the
capture no longer grows with each daily fixing. An index has one rule and one fixing source
in a group.

### Overnight index futures

An `ois_future` node fits the price of a listed contract on an overnight index, such as
three-month (SR3) or one-month (SR1) SOFR. Its window, averaging and day count are the
[contract's](FUTURES-REFERENCE.md); the curve holds none of them.

```json
{"label": "SR3-2027-03", "market_data_key": "ois_future:USD.SOFR:imm.2027-03", "side": "mid",
 "date_rule": {"kind": "end_date"},
 "convexity": {"kind": "observed", "market_data_key": "futures_convexity:USD.SOFR:imm.2027-03"},
 "clash": {"min_gap_days": 10, "drop": "this_node"}, "tolerance": "0.0000001", "required": true}
```

- **Its convexity** is the futures rate less the forward rate, as a decimal: `0.00002` puts the
  forward 0.2 bp below the futures rate. An observed one is
  [market data](MARKET-DATA-KEYS.md#futures-convexity) of the node's own contract. It is read
  through the same sources, ageing rules and overrides as the price, and counts in the curve's
  source time and quality. While none is held, the node has no value. `zero` takes the futures
  rate as the forward.
- **Its pillar** is where the contract's last rate ends. A window that ends on a holiday or at a
  weekend has its pillar on the next business day.
- **An ended contract is left out,** required or not, whatever is held of it: from the first
  curve date after the last rate it settles on is observed. That is the window's end, or a
  weekend or holiday just before it. The strip then rolls with no change to the definition.
- **Its rates from before the curve starts** are read as [published](#published-rates), and
  carried until they are.

**A strip that builds every day** needs a node for the days before the front contract ends, and
some room between nodes:

- **Put a 1-week OIS first.** It gives the curve its first node once the front contract is close
  to its end.
- **Give each contract a clash rule** of 10 days that drops the contract. The front contract
  then leaves when its end comes near the 1-week swap's.
- **Give each swap among the contracts a clash rule** too, such as 30 days that drops the swap.

SR1 and SR3 of one month share an index and a month, so one of them takes a
[qualifier](MARKET-DATA-KEYS.md#keys).

### Published rates

A swap from spot pays first a rate observed on the curve's own date, two business days before
spot. Once that rate is published the first coupon is known, and the swap fits the curve's
later rates instead. So a build reads each fixing its instruments observe by the curve's
date:

- **From the index's `fixing_source`,** as posted to `POST /api/v1/analytics/fixings`, and as
  known at the build's cutoff: when a frozen set was frozen, or when Live's values were read.
  One posted before its publication hour is used at once.
- **The capture holds each fixing read,** and names it among its inputs as
  `USD.TERM3M/2026-10-07/official-fixings` at its revision. A capture that reads none is
  unchanged.

Until a rate is due for publication the curve projects it, or carries it where it is from
before the curve starts ([below](#rates-carried-to-the-curves-start)). The fit's
`history.unpublished` says what happens to a rate that is due and not held:

| `unpublished` | The curve's own date | An earlier date |
|---|---|---|
| `Forecast` | Refused, naming the index and date | Refused, naming the index and date |
| `ForecastUntilHeld` | Projected until it is held | Carried for an overnight index ([below](#rates-carried-to-the-curves-start)). Any other is refused, naming the index and date |
| `RequirePublished` | Refused, before it is due as well | Refused, before it is due as well |

Use `ForecastUntilHeld` for a group that Live builds, so a rate published a minute late does
not cost the desk its curves. Live's curves keep their quality while a rate is late, since a
later build reads it, and `GET /api/v1/runtime` [lists it](#late-rates). A frozen set's curves
are never built again on it, so they are no better than `Indicative`.

- **A preliminary fixing** is not held where `final_only` is true. Otherwise it is read, and
  the curves are no better than `Indicative`.
- **A fixing that is not entitled** refuses the build until an entitled revision is held.
- **A curve starting on a weekend or a holiday** reads the rate of the last business day, which
  is an earlier date's.

A build writes each curve once:

- **In the capture:** the calibrated curves, and every native curve connected to one by
  dependencies. The curve store does not hold these.
- **As a stored recipe:** every other native curve.

A capture of rate curves prices in a snapshot whose `as_of` is the instant the build was
given or later on the same UTC date. A product or risk operation replays it only at that
instant.

#### Rates carried to the curve's start

A future in its window, or an overnight swap already under way, observes rates from before
the curve starts. Yesterday's SOFR is not published until this morning, and the curve cannot
project a date before its own. So the build reads the index's latest rate due in its place:

- **Not yet due:** the awaited date takes the latest rate due, under `Forecast` and
  `ForecastUntilHeld`. The curves' quality is unchanged. On a Monday morning, Friday's awaited
  rate is Thursday's.
- **Due and late:** under `ForecastUntilHeld`, it takes the rate of the observation before it,
  so the hour itself moves no curve. This ends when the index's next observation falls due.
  From then the late rate is refused, whether or not the next is held. A curve that starts on a
  holiday counts the first observation after it.
- **The capture says so.** It holds the awaited date's rate with the status `Carried`, naming
  the date it is from, and names among its inputs only the fixing it was read from.

Only an overnight index's rates are carried here. A term rate from before the curve starts is
read once it is held.

### Curves under another currency's collateral

A discount curve whose collateral is another currency's, such as EUR cash under USD
collateral, is fitted from an FX spot, FX forwards and cross-currency basis swaps, and
from nothing else:

```json
{"curve_id": "D.EURUSD", "currency": "EUR", "form": {"kind": "calibrated"},
 "construction": {"role": {"kind": "Discount", "collateral_currency": "USD"},
   "calibration": "Piecewise", "fit": {"family": "rates", "...": "..."}, "...": "..."},
 "nodes": [
   {"label": "SPOT", "market_data_key": "fx_spot:EURUSD", "side": "mid",
    "date_rule": {"kind": "end_date"}, "required": true},
   {"label": "1Y", "market_data_key": "fx_points:EURUSD:1Y", "side": "mid",
    "date_rule": {"kind": "end_date"}, "tolerance": "0.0000001", "required": true},
   {"label": "5Y", "market_data_key": "xccy_basis:EURUSD/EUR.ESTR:5Y", "side": "mid",
    "date_rule": {"kind": "end_date"}, "tolerance": "0.0000001", "required": true}],
 "depends_on": ["D.OIS", "P.SOFR", "P.ESTR"]}
```

- **Its nodes.** Every node pairs the curve's currency with its collateral's, in either
  order: a USD/JPY forward fits a JPY curve under USD collateral. A curve with FX forwards
  has one FX spot node, of the forwards' FX convention and so of their pair; a curve
  without them has none. No other curve takes these nodes.
- **The spot.** Its node sits at its settlement date, with no tolerance and no clash:
  the forwards run from it, and no helper reprices it. Its value is in the capture, and
  its source time and quality count toward the curve's.
- **FX dates.** Spot is the convention's lag counted in days open on both its calendars. A
  tenor of days counts such days from spot, at most 366 of them. Weeks count calendar
  days and months and years add months, each then moved by modified following on both
  calendars; from a spot on its month's last business day, months and years deliver on
  their month's last. An explicitly dated forward must start at spot.
- **Basis swaps.** The swap's legs are its convention's, both floating, and start at the
  rates convention's spot; its pillar is its last payment. The spread is on the leg that
  pays the key's index, whichever leg that is. Only the collateral currency's leg may
  reset its notional to the FX forward.
- **The curves it reads.** It depends on exactly the curves its instruments read:
  - the discount curve of its collateral's currency, collateralised in that currency, for
    that currency's cash;
  - for each basis swap leg, the projection of its index in the index's currency.

  The curve discounts its own currency's cash. The library refuses a dependency no
  instrument reads.
- **Nothing discounts cash on it.** A bond or note in the curve's currency asks for a
  discount curve collateralised in that currency. A configuration naming the curve as a
  bond's discount curve prices nothing: a request refuses its role, and a snapshot refuses
  it as a role or currency mismatch.

One group can hold both currencies' curves, within its 128 calibrated nodes. A Live runtime
then fits them all again on any node's change, the spot's included. In a release build, a
group of the USD and €STR OIS curves at three tenors fits and replays in about 3 ms; with the
EUR curve under USD collateral beside them, in about 8 ms. With the EUR curve in a
[group of its own](#groups-built-on-other-groups) over a USD group and a EUR group, an FX tick
fits that curve alone.

## Inflation curves

An inflation curve holds an index's level by month: the levels published, and those its
zero-coupon swaps fix. [Inflation curves](CURVE-INFLATION.md) gives the method.

```json
{"curve_id": "I.CPI", "currency": "USD", "form": {"kind": "zero_coupon_inflation_swaps"},
 "construction": {"role": {"kind": "Inflation", "index_id": "US.CPI"},
   "time_basis": "Act365Fixed", "representation": "IndexLevels",
   "interpolation": "LogLinear", "extrapolation": "None", "calibration": "Piecewise"},
 "nodes": [{"label": "5Y", "market_data_key": "inflation_zc:US.CPI:5Y", "side": "mid",
   "date_rule": {"kind": "end_date"}, "tolerance": "0.0000001", "required": true}],
 "depends_on": []}
```

- **Its construction.** The representation, interpolation, extrapolation and calibration above
  are the only ones it takes. `seasonal_factors`, twelve numbers above 0 from January to
  December, are optional: you supply them, and none are estimated.
- **Its nodes.** Each is a zero-coupon swap on the role's index, which is in the curve's
  currency. All pin one [inflation swap convention](MARKET-DATA-KEYS.md#inflation-swap-conventions),
  so all read the index alike.
- **Swap dates.** A swap quoted for a tenor starts at the convention's spot and matures the same
  day whole months later, or the month's last where it has no such day. The maturity is not
  moved off a weekend. A swap with an explicit schedule keeps its own start and end.
- **The levels it reads.** A build reads the [levels](../crates/convex-ports/REFERENCE_MASTER.md)
  published by its instant, from the month a swap starting that day would read, and names each
  in the curve's record. A frozen set reads them as they were known when it was frozen, so a
  level corrected since changes only a later set's curve.
- **Nothing is estimated.** The build is refused where the month a swap starts on has no level,
  or where a level is on another base period than its index. A rebasing is a new version of the
  index and of each level a curve reads, all effective from one instant.
- **A late level.** Where the latest level due by the index's `publication_due_day` is not held,
  the curve is `indicative`: its projection starts from an earlier month than it should. A month
  that was never published, such as October 2025's US CPI, lowers nothing once a later one is
  held.

`GET /api/v1/market/sets/index-levels` answers a frozen set's curve by month. No bond is priced
on one yet, and no curve takes a year-on-year swap.

## Groups

A `curve_group` master record names the curves defined and built together, read by
newest version started:

```json
{"group_id": "USD", "curves": ["D.OIS", "P.SOFR", "P.3M", "P.6M"],
 "rebuild": {"kind": "throttled", "interval_ms": 1000},
 "effective": {"from": "2026-01-01T00:00:00Z", "until": null},
 "provenance": {"source": "desk", "evidence_reference": "groups"}}
```

A group holds 1 to 64 curves, each named once, with at most 4,096 nodes between them,
origins included. Its calibrated curves hold at most 128, since one capture fits them all.
Every member's `depends_on` names members, or curves of the groups that the group's own
`depends_on` names. Curves are built in dependency order.

`rebuild` says when a [Live runtime](#live-curves) builds the group again. Leave it out
for `immediate`.

| `kind` | Builds again |
|---|---|
| `immediate` | On each change of a value it reads |
| `throttled` | On a change, at most once every `interval_ms` |
| `interval` | Every `interval_ms` |
| `end_of_day` | Once a day, at `utc_seconds` past midnight UTC |
| `scheduled` | On a six-field `cron` schedule (seconds first), in UTC, of at most 256 characters |
| `on_demand` | Only when what it is built from changes |

An interval is 1 to 86,400,000 milliseconds. A trigger with a field it does not take is
refused.

### Groups built on other groups

A group's `depends_on` names the groups whose curves its own read. It is left out where there
are none:

```json
{"group_id": "EUR-USD-CSA", "curves": ["D.EUR.USDCSA"], "depends_on": ["USD", "EUR"],
 "effective": {"from": "2026-01-01T00:00:00Z", "until": null},
 "provenance": {"source": "desk", "evidence_reference": "groups"}}
```

Each group keeps its own nodes, its own bound of 128 calibrated nodes and its own capture.
The curves have the values that one group of them all would fit.

- **Every group read is named.** A curve reads its own group's curves and those of the groups
  its group names. A group beneath a named one is not named with it.
- **Every group named is read.** One of the group's curves reads a curve of each.
- **No group leads back to itself,** and no two linked groups define one curve.
- **Together they fit one snapshot:** at most 64 curves and 4,096 nodes, counting every group
  beneath.
- **What a curve may read.** A calibrated curve reads any curve of a named group, native or
  calibrated. A native curve reads only a native one that its group builds as a stored recipe:
  a calibrated curve, and a native one fitted beside it, exist only in their group's capture.
- **A capture names the curves it was fitted on.** Its `upstream_curves` give each one's ID,
  definition version and `inputs_hash`. It is replayed on those builds and no others. See
  [calibration snapshots](CALIBRATION-SNAPSHOT-REPLAY.md#curves-from-another-capture).

## What a commit refuses

The reference master refuses, in both repositories and in the file importer:

- a node whose key has no observable definition;
- a node whose observable is a kind its form cannot read, a side it does not consume, or
  a schedule its date rule does not fit;
- a node whose instrument, or its rate or inflation index, is in another currency than the
  curve, except a cross-currency basis or an FX spot or forward;
- an `ois_future` node with no convexity, one observed of another contract, a
  `declared_spread` or an `explicit` date; and any other node with a convexity;
- a dependency with no definition, or one whose current definitions lead back to the
  curve within a group's size;
- a group with an undefined curve, or more nodes than a group holds;
- a group that breaks a rule on [the groups it is built on](#groups-built-on-other-groups),
  or that depends on one which has come to break them since it was committed;
- a definition breaking its own bounds: node counts, tolerances, labels, dependencies,
  construction size.

Each resource is read as the command leaves it: the version it writes, else the current
one. Three later changes can therefore break a stored definition without a refusal at commit.
Each is refused when the curves are built:

- **An observable or rate index changed on its own.** The definition may now read a side the
  observable no longer has. A build also checks the index version each convention pins,
  where a commit checks the current one.
- **A member, or a group beneath, changed on its own.** The groups that read it are not checked
  again, so a member may now depend on a curve that neither its group nor a named one defines.
- **Versions that start on different dates.** A build for a past or future date can pair two
  definitions that were never current together, and those may depend on each other.

Engine admission runs before any commit through the server and the seed importer
(`convex-core-inputs`). It decodes the construction and checks:

- the form's calibration mode, and that only a calibrated curve has fit settings;
- each supplied value's measure;
- the origin's value;
- that an FRA curve declares its settlement;
- that the fit family suits the role;
- that a piecewise repo curve's nodes sit at their loans' end dates;
- that FX and cross-currency nodes fit only a calibrated discount curve under another
  currency's collateral, which no other node fits; that each pairs the curve's currency
  with its collateral's; that a curve with FX forwards has one FX spot, of the forwards'
  convention, and one without them none; and that a forward's tenor of days is
  at most 366 business days;
- that `zero_coupon_inflation_swaps` and the inflation role go together, with the shape,
  factors, index and single convention [above](#inflation-curves).

The offline file importer cannot depend on the engine, so it applies the reference
master's checks only. A build runs the engine's checks again, so a financial error in a
definition it imported, or an observable changed since, is refused then.

## Instances

`build_curve_instances` takes:

- a group and its version, or none;
- the builds of the groups it depends on, each curve in them at the version its record names;
- each curve's definition version;
- the definition of every key a node reads;
- each resource a definition or observable pins (conventions, rate indices), at its pinned
  version, and each one named by id (calendars, inflation indices and their levels, futures
  contracts and a future's rate index), at the version in force;
- one resolved value per key, with its source, quality, source time and revision, and
  where the values came from: a market data set version, the Live snapshot, or values
  supplied directly;
- the [market overrides](MARKET-OVERRIDES.md) to apply, if any;
- the reference date, and the instant on it the curves are built for;
- a stamp: the library version label every curve carries, the record version, the
  recording time, provenance and freshness budget.

Units are never converted. A node takes its observable's unit, so a fixture's mix of
percent and decimal rates survives unchanged. An exact decimal becomes a binary64 by
the correctly rounded parse of its own text.

Each record names what it was built from in `input_versions`:

- the curve definition version;
- the group version;
- the [frozen set's](MARKET-DATA-SETS.md) version, as `dated_market_data_set`, when the
  values came from one;
- each market override applied, and each calendar read;
- each futures contract read, as `futures`, and its rate index, as `rate_index`;
- an inflation curve's index, as `inflation_index`, and each level read, as
  `inflation_index_level` with an id such as `US.CPI/2026-09`.

Its source time is the latest among its values, its index levels' publications and its
dependencies'. Its quality is the worst among them. An invalid value builds no curve.

A native curve's records are rebuilt by the library before they are returned. A
calibrated group is fitted once, and its capture holds the fit's full diagnostics, which
replay compares. Nothing partial is returned.

`GET /api/v1/market/sets/curves` builds a group from a frozen market data set, with the groups
beneath it, and returns them without storing them. See [frozen market data sets](MARKET-DATA-SETS.md#routes).

## Refused at build

These are accepted as configuration and refused when built, with a typed `Unsupported`
naming what is missing. Nothing is approximated.

| Node or curve | Why |
|---|---|
| `rate_future` | A term rate future ends on its fixing date, before its rate's own period starts, and no node is placed for one yet |
| `cds_spread`, `cds_upfront` | A CDS's dates and terms come from a CDS convention, which the convention master does not hold yet |
| `bond` levels on a government or issuer curve | Bond-level nodes are not yet built into cash helpers from their bonds |
| `meeting_dated` schedules | The end is the next policy meeting, and no master holds meeting dates |
| A forward-starting `xccy_basis` | The library prices a basis swap only from spot |
| A basis swap whose resetting leg is outside the collateral currency | The library resets only the collateral currency's leg |
| `fx_points` dated from another day than spot | The library prices FX forwards only from the curve's spot |
| A calibrated group reading more than 32,768 fixings | The fit freezes each fixing's publication once, at most 32,768 in a group: about 130 years of one overnight index's daily fixings. SOFR and €STR curves to 50 years build; to 70 years they are refused with `ResourceLimit` |
| A calibrated group whose capture names more than 1,280 inputs | Each published rate it reads counts as one, beside its definitions, conventions and calendars |
| A swap of one period on the index its curve projects, once its rate is held | Its cash no longer depends on the curve, so it fits no node of it |
| A native curve over a calibrated one of another group | A calibrated curve exists only in its capture, which no stored recipe reads |

## Required curves

A configured curve built from another stored curve brings that curve into every snapshot
of it. A runtime still reads from its configured curves, each dependency at the revision
its dependant names. The snapshot then requires each curve it holds, so it is no longer
refused as holding an unrequested recipe.

A snapshot holds at most 64 curves, dependencies included. When a Live read needs more, it
returns none, and the snapshot reports every configured curve missing.

## Live curves

A Live runtime whose plan pins no curve reads its curves at each tick. With a market data
set named (by `market_data_set_id` in the server's settings; a desk close freezes it), it
builds curve groups the set selects from the observations posted to
`POST /api/v1/market/observations`, each read through its fallback chain under the
[rules](MARKET-DATA-RULES.md) in force, with the set's [overrides](MARKET-OVERRIDES.md) of
observations, nodes and curves applied. It builds only the groups that define one of its
configured curves, which change only with a restart, and the groups beneath them. The curves
of the set's other groups are missing, so a stored curve built on one is not read. Every curve
no group of the set defines is read from the store.

A group is built:

- when the runtime starts;
- on its `rebuild` trigger;
- at each midnight UTC;
- when a group it is built on is built, whatever its own trigger;
- when an `immediate` or `throttled` group's value changes, or goes stale under its rule:
  the millisecond after its oldest field outlives the rule's limit. A heartbeat in
  sequence changes no value;
- when what its set's groups are built from changes: the set, one of its groups, their
  definitions or observables, a calendar they read, an inflation index of theirs or a level of
  it their curves may read, a futures contract of theirs or the rate index it settles on, a
  rule for an observable or source its chains read, or the set's override of an observable or
  curve a group in force reads, committed or coming into or out of force. Any such change
  builds every group the runtime builds, since one group's change can change what another
  reads.

An override coming into or out of force is seen at that instant. Any other record that
comes into or out of force without a commit, such as a group whose interval ends or an index
level committed ahead of its publication, is seen within a minute. Until then a group is built
on what was in force when it was last read.

A read that fails, of the set or of the observations, is tried again each second, and the
curves built last keep pricing until one succeeds; the bounds above hold from that read.
A failed read leaves a group's curves as they were, unlike a group that cannot be built,
which loses them.

An `on_demand` group is built only when the runtime starts, at midnight UTC, when what its
set's groups are built from changes and when a group it is built on is built. There is no route that asks for a build.

Each build is a new version of its curves: the millisecond of the read, or one past the
last if later. Its records name the set as their source. A bond's result names each
curve version it read, so a build that moves its price names the new version. The runtime
values again at once, at the instant the values were read.

A curve starts on the date its values were read, or on the runtime's settlement date where
that is earlier: a runtime prices for one settlement date, so its curves never start after
it.

A [futures strip](#overnight-index-futures) rolls with the date its curve starts on, so at
midnight UTC. A runtime that has reached its settlement date does not roll past it: a
calibrated group is not fitted on a later date.

A group that cannot be built has no curves until it builds again: a node without a value,
for example. Neither has a group built on it, whose reason names it. Only the bonds priced on
their curves fail. A curve two selected groups define
is missing too, whether or not the runtime builds both, and so is any curve of a group the
set still selects once that group leaves force, even one a group in force defines too. The
runtime values again at once when curves are lost this way, as it does after a build.
Until a group the runtime builds is first built, its curves are read from the store. A
curve is read only where every curve it is built on is read from the same place, so a
snapshot never holds one curve twice: a stored curve built on a curve a group builds is
not read, and neither is a built curve built on one that two groups define.

A projection curve built Live cannot forecast a fixing observed before it starts and not
yet published: Friday's SOFR over a weekend, or yesterday's before its publication hour. A
floating rate note carries the index's latest fixing due by the cutoff for each such
fixing until it is held, as ISDA values a SOFR not yet published on the
last one that was. A term coupon carries when its reset starts before the curve. Any
projection curve that starts after a fixing awaiting publication carries the same way, a
stored one at request time too. A swap the configuration names reads its index the same way.

- **A fixing is read once it is held,** though it is posted before its publication hour. Live
  reads it at its next tick.
- **A late fixing changes nothing at its hour.** The one before it still stands in, for as long
  as it does [on a curve](#rates-carried-to-the-curves-start); then the note fails. A term rate
  of the valuation date itself is projected until it is held.
- **The snapshot pins the fixing carried,** only while a note carries it. The note fails where
  there is none to carry, or an earlier fixing is missing. A Live result valued on a carried
  fixing expires when the index's next observation falls due, since the fixing carried moves
  then. The runtime then values it again.
- **Each measure of the note is no better than `Indicative`** meanwhile: its quality is the
  worse of its inputs' and `Indicative`. The result keeps its inputs' quality, so books,
  limits and RFQs, which take a `Valid` result, keep a note whose inputs are valid.

A request that prices now, naming no `known_at`, reads the builds the runtime's results are
valued on: a quote, a batch, the calculator and a client's request for quote. An override
of a node therefore moves the Live spread and the price a client is quoted together.

- **The rule is by curve,** whichever configuration the request names. A curve the runtime
  builds comes from its last build. Any other comes from the store: one no group defines,
  one whose group has not been built yet, and one of a group none of whose curves the
  runtime requires.
- **Nothing stands in for a build that is not there.** The request is refused with
  `MISSING_INPUT` for a curve Live is missing, for a stored curve no group defines built on
  one a group does, and for every built curve once the runtime has stopped.
- **Nothing is fitted for a request.** It reads a calibrated group's last fit.
- **A callable or floating rate note is valued on the same curves,** fitted ones included, by
  a request as in Live. A curve supplied only as sampled zero rates does not value one. The
  rate risk of either moves the curve's zero rates together, not the quotes it is fitted to.
- **A request that names a `known_at`** reads the store at that cutoff, as
  `GET /api/v1/curves` always does.

Built curves are held in memory, not stored, so a restart builds them again. The version a
quote or a request for quote records of one names a build that cannot be read back later. A
Live result's curves are for the same reason not those a supplied snapshot is checked
against under an activation.

### Reading the curves

`GET /api/v1/runtime/curves` shows the curve groups of the set the runtime reads, as its current
results are priced on them:

```json
{"evaluated_at": "2026-10-07T14:30:05Z", "set_id": "DESK-CLOSE", "groups": [
  {"curve_group_id": "USD", "status": "built", "values_read_at": "2026-10-07T14:30:04Z",
   "late_fixings": [], "curves": [
    {"curve_id": "D.OIS", "is_contested": false, "shift": null, "nodes": [
      {"label": "1Y", "market_data_key": "ois:USD.SOFR:1Y", "side": "mid",
       "unit": "decimal_rate", "observed": {"source": "rates-feed", "mid": "0.0362", "…": "…"},
       "override": null, "convexity": null, "quote": "0.0362", "omission": null,
       "pillar_date": "2027-10-12", "tenor": 1.0137, "repriced_quote": 0.0362}],
     "built": {"version": 1791383404000, "quality": "Valid", "time_basis": "Act365Fixed", "rates": [
      {"tenor": 0.25, "discount_factor": 0.9911, "zero_rate": 0.0358,
       "forward_rate_3m": 0.0361}]}}]}]}
```

- **`status`** says whether results are priced on the group:

  | `status` | Meaning |
  |---|---|
  | `built` | They are priced on its last build |
  | `left_out` | It was built, and no result is priced on it; `reason` says why |
  | `failed` | Its last build failed, and nothing is priced on it; `reason` says why |
  | `awaiting_first_build` | Its curves are read from the store until then |
  | `not_required` | The configuration requires none of its curves |
  | `not_in_force` | The group is not in force |
  | `runtime_stopped` | The runtime has stopped: no curve it built is read, and it builds no more |

- **Each node** shows what its source holds (`observed`), the `override` read in place of it, and
  the `quote` the curve is built on, with the node's declared spread and the curve's `shift`.
  `repriced_quote` is what the curve gives back for the instrument. A group whose build failed
  still lists its nodes, so a value that broke it can be found. One refused before its values
  were read, as where another group defines a curve of a calibrated one, lists no curves.
- **`omission`** says why a node is left out: `contract_ended`, `no_value` (and of which
  observable), `pillar_clash`, or `refused` with the `reason`. One left out by a clash still shows
  the pillar it would have had.
- **`rates`** are at each node and every quarter of a year up to the last one, with the simple
  rate over the next three months. `tenor` is in years of the curve's `time_basis`. A curve that
  does not extrapolate has none before its first node, and one that discounts nothing has none.
- **`built`** is null where no result or request can read the curve: its group has no build, or a
  fitted one has not been built again since midnight UTC.
- **`is_contested`** marks a curve two groups define, which no result reads from either.
- **`version`** is the one a result names among its `input_versions`.
- **`evaluated_at`** is the server's time, which an override's `expires_at` is checked against.

The caller needs market data and whole curve, observable and source grants, not the operator's
role. A runtime that builds no curve, or has not yet valued anything, answers with a null `set_id`
and no groups.

`POST /api/v1/market/overrides/trial` shows the groups an override would move, each in the form
above, without it and with it
([Trying an override](MARKET-OVERRIDES.md#trying-an-override-on-the-live-curves)).

### Late rates

`GET /api/v1/runtime` lists in `late_fixings` each rate past its publication hour and not held
that a curve the runtime builds, a floating rate note or a configured swap observes:

```json
"late_fixings": [{"index_id": "USD.SOFR", "observation_date": "2027-01-05",
  "due_at": "2027-01-06T13:00:00Z", "stand_in": {"carried": {"from": "2027-01-04"}}}]
```

- **`stand_in`** says what the rate is valued on meanwhile: `carried` from an earlier
  observation, or `"projected"` by the curve. It is null once nothing may stand in, when what
  observes the rate has no value. A rate that two of them value differently is listed for each.
- **The log warns once** for each late rate. The runtime's readiness does not depend on one.

### Calibrated groups

A calibrated group is fitted off the runtime's loop, so a fit never holds up a tick:

- **While a fit runs,** ticks price on the group's last fit. The group is not built again
  until the fit lands; a value that changes meanwhile asks for the next build then.
- **Each group is fitted on its own,** and has its own capture. A tick in one group leaves the
  captures of groups not built on it alone, and only the bonds priced on the curves that moved
  are valued again. A group that fails leaves the others' fits to land, except those built on
  it.
- **Linked groups are built together.** Groups joined by `depends_on` are built in one job,
  each after those it is built on, one job at a time. The job builds each group that is due and
  each built on one of those. The rest keep their last build of the same UTC date. All of a
  job's builds land at one instant, so no tick reads a curve beside another build of a curve
  it was fitted on. If any group of them is calibrated, the whole job runs off the loop.
- **When it lands,** the runtime values again at once, before any build that is due, at
  the instant its values were read or at the last valuation's cutoff if that is later: a
  fit moves the cutoffs on, never back. A fit that lands after the set's groups were read
  again, after a commit for example, is dropped, and the group fits again on what was read.
- **When a rate it projects is published.** An `immediate` or `throttled` group is fitted
  again at the hour each [projected rate](#published-rates) falls due. While one is due and not
  held, or the group was refused for one, its fixing is looked for once a minute, and the group
  is fitted again only once one it may read is held.
  A throttled group keeps its interval. A group on any other trigger reads what is held when
  it is next built, at midnight UTC at the latest, and until then keeps the rate that stands in
  for a late one. The earlier fit prices ticks until the new one lands. A correction to a
  fixing already read is read by the next build, and does not ask for one.
- **When fixings cannot be read,** the last fit is kept, and the group is tried again each
  second. So is every group that was being built with it.
- **One fit for each build.** Every tick that prices on it shares its capture and the fit,
  so no tick or valuation fits it again or hashes its inputs again.
- **On its own date.** A tick prices on a capture whose values were read earlier on its
  UTC date, whatever curves it fits. From midnight UTC, the bonds priced on it fail until
  that date's fit lands. Where fits read on either side of midnight land together, only the
  new date's is priced on.
- **With every capture beneath it.** A tick reads a capture only with the captures it was
  fitted on, each the build it names, or leaves it out. A curve that is read brings the
  captures beneath it into the snapshot, whether or not the runtime requires their curves.
- **Within a snapshot's bounds.** Captures that, with the tick's other curves, would take the
  snapshot past its curves or inputs, or that pass 16 MiB together, are left out whole. Those
  no other capture is fitted on go first, the last by group ID before the others, and each
  takes with it the captures read for it alone. A warning is logged when ticks start to leave
  one out. So only the bonds priced on their curves fail.
- **Whole.** A calibrated group is not fitted while another group, in force or not,
  defines one of its curves: a tick reads that curve as missing, and the capture would
  restore it. No group built on a curve that two groups define is built either.

A runtime that settled before today fits nothing, since a capture is valued on the date it
is read. Its calibrated groups fail with that reason, and its native groups keep building on
the settlement date. A runtime that settles after today fits on today's values, as its
native groups build on them.

A refused group loses its last fit at once, and is not tried again until what the set's
groups are built from changes; a changed value does not try it.

When the set's groups are read again, a group keeps its last build while it is built again
only if it defines the same curves on the same groups, and a capture only if it is still
calibrated. Otherwise its curves are read as stored until it is built again.

`convex_curve_build_seconds{path="live_fit"}` times each job with its read of published
fixings, and `convex_live_capture_age_seconds` records how old each tick's capture is.

## Tests

- **Stored-recipe fixtures** (`crates/convex-engine/tests/curve_instances.rs`).
  - Covered: the six showcase curves, the curve replay fixture, its discount view, and
    1,676 cases of the library's curve pack.
  - Each is built from a definition plus its supplied values.
  - Its canonical recipe must equal the fixture's, and every query at its pillars and
    midpoints must give the same answer, refusals included.
  - Uncovered pack cases are counted by reason: 352 are expected library refusals, and
    535 use sources a definition does not express (UFR tails, parametric models,
    delegated ranges, segments and rolled curves).
- **Calibration fixture.** A calibrated two-deposit curve builds exactly the inputs the
  calibration replay fixture captures, and its capture replays.
- **Multi-curve group.** An OIS discount curve with its SOFR projection, a 3M projection
  from a deposit, FRA and swaps, and a 6M curve from a deposit and 3M/6M basis swaps
  calibrate together and replay. A projection's swaps are collateralized on the discount
  curve it depends on, even beside another discount curve.
- **Swap periods** (`crates/convex-engine/tests/curve_swap_periods.rs`).
  - Nine groups whose tenors end on weekends, holidays and month ends, on USNY and TARGET, from
    spot and forward, have the periods and zero rates of
    `tests/scripts/curve_swap_periods_reference.py`, to 0.001 bp. QuantLib 1.40 gives the same
    periods, and its zero rates are within 1e-14 of the script's.
  - The multi-curve group, whose swaps are of whole years, builds on every weekday of a year
    under the stub `none`. An 18-month swap from 30 or 31 August 2027 is refused, unless it
    starts on the 31st with `end_of_month`.
- **Published rates** (`crates/convex-engine/tests/published_fixings.rs`).
  - Six weekday groups and a Saturday's, with the 3M and 6M rates of their date held, projected
    or one of each, have the zero rates of `tests/scripts/curve_published_fixings_reference.py`,
    to 0.001 bp. QuantLib 1.40 with its indices' fixings stored is within 1e-14 of the script's
    on the weekday ones. A rate published 1 bp over its deposit moves the 2-year zero rate by
    -0.13 bp on the 3M curve and by -0.26 bp on the 6M curve.
  - One group before its rates are due, once they are and none is held, and once they are held:
    its quality, the fixings its capture names, and its replay. A rate held early is used, and
    each policy, a preliminary rate and one that is not entitled act as above.
  - A frozen set builds the same curves before and after a later fixing is published, and one
    frozen since reads it. The server does the same through its routes
    (`crates/convex-server/tests/market_data_sets.rs`).
- **Refusals.** The commit check accepts every instrument kind at its end date on a
  calibrated curve. Each one the library cannot build yet passes engine admission under its
  role and is refused at build with its reason.
- **Curves under another currency's collateral**
  (`crates/convex-engine/tests/cross_currency_curves.rs`).
  - A EUR curve under USD collateral is fitted from a spot, two FX forwards and two
    resetting €STR/SOFR basis swaps, each repriced within its tolerance, and replays. Each
    instrument reads its curves by currency and collateral. The swap's legs fit the same
    curve in either order.
  - A JPY curve under USD collateral is fitted from USD/JPY forwards alone, with its
    currency on the pair's quote side.
  - FX spot counts days open in both centres, and a forward from a month-end spot
    delivers at month end.
  - Admission's refusals, and the build's: a resetting leg outside the collateral currency,
    a forward-starting swap, FX points not from spot, a forward without its spot, and
    dependencies other than those read.
  - A EUR bond is refused on the curve, in a request and in a snapshot, and priced on the
    €STR curve.
  - The server builds the curve from a frozen desk close
    (`crates/convex-server/tests/market_data_sets.rs`), and Live, fitting it again when only
    the spot ticks (`live_curves.rs`).
- **Groups built on other groups** (`crates/convex-engine/tests/linked_curve_groups.rs`, and the
  runtime's unit tests).
  - A USD group, a EUR group and the EUR curve under USD collateral over both have the bits of
    one group of them all, frozen and Live, and each capture replays.
  - A capture is refused where a build it was fitted on is missing, of another definition
    version or of other inputs.
  - Each commit rule above is refused in both repositories, and a set that lacks a group is
    refused at commit and, where its groups changed since, when it is built.
  - Live, a value builds its group and those built on it alone. A group that fails, is
    contested or leaves force takes those built on it with it. A job started before midnight
    is not mixed with the new date's.
  - The cross-currency spread of a USD bond funded into EUR is priced Live on the three groups
    (`crates/convex-server/tests/live_curves.rs`). A spot tick leaves the USD and EUR captures'
    versions alone, and an indicative spot leaves the bond's other measures `Valid`.
- **Largest definitions.** Every form of supplied values builds at its most nodes.
- **Live curves** (`crates/convex-server/tests/live_curves.rs`, and the runtime's unit
  tests).
  - A posted observation moves a bond's Z-spread, and its result names the new curve
    version. A second group whose node is never observed leaves the bond priced.
  - Each trigger's next build, and a stale value's build.
  - A tick reads a built curve with the curves it is built on, a failed group's curve as
    missing, and an unbuilt group's from the store.
  - A calibrated group: an OIS discount curve and the SOFR projection fitted with it.
    Posted OIS move the bond's Z-spread on a new capture, whose fit is timed and whose
    age is recorded. A calibrated group that defines no curve the runtime requires is not
    built.
  - Two calibrated groups: a tick in one leaves the other's capture alone, and the bond
    priced on it is not valued again.
  - A fit lands as its group's build and values again at its read; one started for an
    earlier selection is dropped. A tick reads a capture on its own date and no earlier
    than its read, sharing the section and its fit. A runtime builds only the groups that
    define a curve it requires, and fits nothing once it outlives its settlement date.
    Captures past a snapshot's bounds are left out, the last group first.
  - A group is fitted at the hour its date's rates are due, keeps its quality and is listed
    while they are late, and is fitted once more within a minute of their being posted. A fixing
    posted to the server is read by its next fit.
  - A futures strip carries yesterday's rate through its publication, is refused once the next
    falls due with it still missing, and rolls to its next
    contract at midnight UTC with no quote of the one that ended. A committed contract, or a
    new version of its rate index, builds it again at once. A rate index whose version ends
    between two reads is built on until the next.

## Bounds

| Bound | Value |
|---|---|
| Nodes per definition | 1,024 counting an origin; 1,023 deposits and FRAs; 128 on a calibrated curve |
| Curves per group | 64, counting every group beneath it |
| Nodes per group | 4,096, counting every group beneath it; 128 across its own calibrated curves |
| Construction | 64 KiB, 16 levels deep |
| Clash gap | 1–3,660 days |
| Fixings one capture's fit reads | 32,768, once each per index and date: 30 years of SOFR and €STR read about 15,000 |

The reference master's own bounds apply: 256 changes a command, with its record, commit
and version ceilings. A reference command or listing holds up to 65,536 distinct
identities in its access scope, so a 1,024-node definition commits and lists.

## Not covered yet

Storing the curves the runtime builds, and the definition editor, come later.

Risk on a capture fitted on another group's curves is refused, since it does not hold those
curves' quotes. See [calibration snapshots](CALIBRATION-SNAPSHOT-REPLAY.md#curves-from-another-capture).

A runtime knows the curves of a group the set selects that is not in force only once it
has seen the group in force. After a cold start, such a group's curves are read as stored,
or restored by a calibrated group's capture, until then.
