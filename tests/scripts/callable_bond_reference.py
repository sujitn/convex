#!/usr/bin/env python3
"""Independent prices of a fixed bond callable, or puttable, on one date, in closed form.

One stated bond: 5% semiannual 30/360, issued 15 January 2025, every date on a 15th and paid
on it. The short rate is Hull-White with mean reversion 3% and volatility 1%. The curve's
continuous zero rate is `rate + slope * t`, t in years of 365 days from the curve's date, and
the OAS is added to it continuously.

For each case, per 100 of face:
- discount factors run from settlement: the curve's to each date over its to settlement;
- the straight price is the sum of the discounted payments after settlement;
- the issuer may call on one date T for a strike K, the exercise price plus accrued, after paying
  any coupon due that day. Seen from T, a zero-coupon bond paying 1 at S is
  F exp(-s z - s^2 / 2), with F its forward price, s = volatility * B(S - T) * sqrt(B2(T)) and z
  one standard normal common to every S (Jamshidian's decomposition). All later payments together
  are worth the strike at one z*, so the call is worth P(T) * (sum c F N(z* + s) - K N(z*));
- the holder may instead put for the same strike on the same date, which is worth
  P(T) * (K N(-z*) - sum c F N(-z* - s));
- the callable price is the straight price less the call, and the puttable price the straight
  price plus the put.

`write` evaluates the cases in double precision with no library. `check` recomputes them.
"""
import argparse
from datetime import date
import json
from math import erf, exp, sqrt
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
TARGET = ROOT / 'crates/convex-analytics/tests/fixtures/callable-bond-prices.json'

COUPON = 5.0
ISSUED = date(2025, 1, 15)
MEAN_REVERSION = 0.03
VOLATILITY = 0.01


def case(name, maturity, exercise_date, exercise_price=100.0, settlement='2025-04-15',
         curve_date='2025-04-15', rate=0.04, slope=0.0, oas_bps=0):
    return dict(id=name, maturity=maturity, exercise_date=exercise_date,
                exercise_price=exercise_price, settlement=settlement, curve_date=curve_date,
                rate=rate, slope=slope, oas_bps=oas_bps)


CASES = [
    case('two-year', '2027-01-15', '2026-01-15'),
    case('ten-year', '2035-01-15', '2030-01-15'),
    case('ten-year-at-100-bp', '2035-01-15', '2030-01-15', oas_bps=100),
    case('ten-year-at-minus-50-bp', '2035-01-15', '2030-01-15', oas_bps=-50),
    case('ten-year-from-a-coupon-date', '2035-01-15', '2028-07-15', settlement='2025-07-15',
         curve_date='2025-07-15'),
    case('ten-year-exercised-between-coupons', '2035-01-15', '2030-04-15', exercise_price=102.0),
    case('ten-year-on-a-sloped-curve', '2035-01-15', '2030-01-15', rate=0.03, slope=0.002),
    case('ten-year-on-a-sloped-curve-three-months-old', '2035-01-15', '2030-01-15',
         curve_date='2025-01-15', rate=0.03, slope=0.002),
    case('thirty-year', '2055-01-15', '2035-01-15'),
]


def normal(x):
    return (1 + erf(x / sqrt(2))) / 2


def loading(rate, years):
    return (1 - exp(-rate * years)) / rate


def coupon_dates(maturity):
    dates = [date(year, month, 15) for year in range(2025, maturity.year + 1) for month in (1, 7)]
    return [day for day in dates if ISSUED < day <= maturity]


def evaluate(row):
    settlement, curve_date, exercise_date, maturity = (
        date.fromisoformat(row[key])
        for key in ('settlement', 'curve_date', 'exercise_date', 'maturity'))

    def curve(day):
        t = (day - curve_date).days / 365
        return exp(-(row['rate'] + row['slope'] * t) * t)

    def years(day):
        return (day - settlement).days / 365

    def discount(day):
        return curve(day) / curve(settlement) * exp(-row['oas_bps'] / 1e4 * years(day))

    cash = [(day, COUPON / 2 + (100 if day == maturity else 0))
            for day in coupon_dates(maturity) if day > settlement]
    straight = sum(amount * discount(day) for day, amount in cash)

    last_coupon = max(day for day in [ISSUED, *coupon_dates(maturity)] if day <= exercise_date)
    months = 12 * (exercise_date.year - last_coupon.year) + exercise_date.month - last_coupon.month
    strike = row['exercise_price'] + COUPON * months / 12
    spread = sqrt(loading(2 * MEAN_REVERSION, years(exercise_date)))
    later = [(amount * discount(day) / discount(exercise_date),
              VOLATILITY * loading(MEAN_REVERSION, years(day) - years(exercise_date)) * spread)
             for day, amount in cash if day > exercise_date]

    def value(z):
        return sum(forward * exp(-s * z - s * s / 2) for forward, s in later)

    low, high = -50.0, 50.0
    for _ in range(200):
        middle = (low + high) / 2
        low, high = (middle, high) if value(middle) > strike else (low, middle)
    call = discount(exercise_date) * (
        sum(forward * normal(low + s) for forward, s in later) - strike * normal(low))
    put = discount(exercise_date) * (
        strike * normal(-low) - sum(forward * normal(-low - s) for forward, s in later))
    prices = dict(straight_price=straight, callable_price=straight - call,
                  puttable_price=straight + put)
    return row | {name: round(price, 9) for name, price in prices.items()}


def document():
    return {'schema_version': 1,
            'provenance': 'Evaluated by tests/scripts/callable_bond_reference.py from the stated '
                          'terms; no library import or output.',
            'mean_reversion': MEAN_REVERSION, 'volatility': VOLATILITY,
            'cases': [evaluate(row) for row in CASES]}


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument('mode', choices=('write', 'check'))
    if parser.parse_args().mode == 'write':
        TARGET.write_text(json.dumps(document(), indent=2) + '\n')
        return
    written, now = json.loads(TARGET.read_text()), document()
    prices = ('straight_price', 'callable_price', 'puttable_price')
    for old, new in zip(written['cases'], now['cases'], strict=True):
        for key in prices:
            # Math libraries differ in the last bits.
            assert abs(old.pop(key) - new.pop(key)) < 2e-9, f"{new['id']} {key}"
    assert written == now, 'the fixture is not the script\'s'
    print(f'{len(CASES)} cases')


if __name__ == '__main__':
    main()
