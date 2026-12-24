# Inflation curves

`CurveSource::ZeroCouponInflationSwaps` builds an inflation index's level by month, from its published
levels and zero-coupon inflation swaps. It is not a discount curve: it has no model time, and
it answers in index levels.

```json
{"key": {"id": "I.CPI", "version": "1"},
 "role": {"kind": "Inflation", "index_id": "US.CPI"},
 "currency": "USD", "reference_date": "2026-12-15", "time_basis": "Act365Fixed",
 "representation": "IndexLevels", "interpolation": "LogLinear", "extrapolation": "None",
 "dependencies": [], "calibration": "Piecewise",
 "source": {"ZeroCouponInflationSwaps": {
   "observation": {"lag_months": 3, "reading": "Interpolated"},
   "published_levels": [
     {"month": {"year": 2026, "month": 9}, "level": 330.0},
     {"month": {"year": 2026, "month": 10}, "level": 330.25},
     {"month": {"year": 2026, "month": 11}, "level": 329.9}],
   "seasonal_factors": null,
   "swaps": [
     {"id": "1Y", "start_date": "2026-12-17", "maturity_date": "2027-12-17",
      "quote": {"value": 2.65, "unit": "PercentRate"}, "tolerance": 1e-10}]}}}
```

The role, representation, interpolation, extrapolation and calibration above are the only ones
accepted with this source.

## What a swap reads

An inflation index has one level a month. A contract reads it on a date under its
`observation`:

| `reading` | Level read on day d of a month of n days |
|---|---|
| `Monthly` | The month `lag_months` before the date's month, whatever the day |
| `Interpolated` | That level moved towards the next month's by (d − 1) / n; on the 1st, that level alone |

`lag_months` is at most 12. One observation covers every swap on a curve.

At maturity a swap of rate K and n months exchanges the growth of the level it reads, from its
start to its maturity, for (1 + K)^(n / 12). n / 12 is the tenor, never a day count. The
maturity is n whole months after the start: the same day, or the month's last where it has no
such day. It is not moved off a weekend.

## How the curve is built

The curve holds the published levels. After the last of them, a month's level is a trend times
its calendar month's seasonal factor over the last published month's. The trend starts from the
last published level, and its logarithm is linear in whole months, each the same length, from one
node to the next.

Each swap fixes one node: the last month it reads at maturity. Swaps are solved in order of
maturity.

- A swap that reads one month fixes its node in closed form. So does one that reads two, where
  the earlier is published or is another swap's node.
- Where both months are after the previous node, Newton's method finds the node.

Every swap is then repriced on the finished curve, and one outside its `tolerance` fails the
build.

**Seasonality.** `seasonal_factors` are twelve positive factors, January to December, or `null`
for none. You supply them; the library estimates none. Only their ratios matter: scaling all
twelve changes no level. The node of a swap that reads one month is the published level it
starts from times its growth, whatever the factors; they move the months between nodes.

**Two swaps a month apart.** An interpolated swap that starts just after the 1st gives its last
month little weight. Where a swap a month shorter fixes the month before, the last month takes
the whole of any difference between the two quotes. For a swap that starts on the 2nd, 1 bp on
the 13-month rate beside a 12-month one moves the 13-month node's level by about 33 bp; for one
that starts on the 17th, by about 2 bp.

## Queries

| Query | Answer |
|---|---|
| `{"kind": "IndexLevel", "month": {"year": 2027, "month": 9}}` | The month's level, published or projected |
| `{"kind": "ReferenceIndexLevel", "date": "2027-12-17", "observation": {…}}` | The level a contract reads on the date, under its own observation |

Both answer in the unit `IndexLevel`. A bond can read the curve under another lag than its
swaps'. Every other query, a date's model time, the curve's time domain and its interpolation
grid are refused as unsupported, and no other curve can be built from this one.

The `inflation` diagnostics give the last published month and each swap's node, with its level.
`diagnostics.quotes` gives how each swap reprices.

## Refusals

A curve is refused, naming the swap or the month, where:

- a swap starts before the curve's reference date;
- a swap's start reads a month with no published level;
- a swap does not mature a whole number of months after its start;
- a swap reads only published months at maturity;
- two swaps fix the same month;
- a month read at maturity, published or another swap's node, leaves the other no positive
  level;
- two levels are given for one month, or two swaps have one identity;
- a published level is not positive or is above 1e12, or a seasonal factor is not positive.

A month is refused where it is before the first published level, after the last node, or
between two published levels without one of its own. Nothing is extrapolated.

A curve takes 1 to 1,024 published levels and 1 to 1,024 swaps. Its levels do not hold when a
month was published, so whoever supplies them chooses those known at the reference date.

## From a definition

The engine builds one from a [curve definition](CURVE-DEFINITIONS.md#inflation-curves), Live or
from a frozen set. It reads the index's levels from the reference master, each in effect from its
publication, and dates the swaps from their convention.

Year-on-year inflation swaps and inflation-linked bonds are not priced.

## Checks

`tests/scripts/inflation_curve_reference.py` builds the same curves in 60-digit decimals and
checks each by routes its own solve does not use. QuantLib 1.40 agrees with it on every case
without seasonal factors. The library's levels are within 1e-13 of it, relative.

```sh
python3 tests/scripts/inflation_curve_reference.py check
cargo test --locked -p convex-curves --test inflation_contracts
cargo test --locked -p convex --test inflation_curves
cargo test --locked -p convex-engine --test inflation_curve_instances
```
