#!/usr/bin/env python3
"""Independent values of a floating rate note and a callable bond on a fitted SOFR curve.

Every rate and price is made up. The curve is fitted to a one-week swap, four three-month futures
and two longer swaps, as futures_curve_reference.py fits it: continuous zero rates, ACT/365F from
Friday 2 October 2026, linear between nodes. Both bonds settle on Tuesday 6 October. All prices are
per 100 of face.

**The note** pays SOFR compounded in arrears plus 45 bp, ACT/360, quarterly on the 15th from
15 January 2020 to 15 January 2030:
- a day accrues at the rate of two business days before it, and a day that is not a business day
  at the rate of the business day before it;
- a period runs between its two 15ths, whether or not they are business days, and is paid two
  business days after its end, counted from the 15th itself. The face is paid with the last;
- a rate is published, carried or projected as in futures_curve_reference.py. The projected one is
  the curve's simple ACT/360 forward from its day to the next business day;
- a payment is discounted from settlement by the curve and by exp(-margin * t), t in ACT/365F;
- the accrued interest is the period's coupon to settlement.
Its CS01 is half the fall in price from a margin a basis point lower to one a basis point higher.
Its DV01 is the same for the curve's zero rates, with every rate not known projected again.

**The callable** is the bond of callable_bond_reference.py, to 15 January 2030 and callable at par
on 15 July 2027 without notice. That script's closed form prices it on the fitted curve in place of its own. Its
risk moves the curve's zero rates 100 bp each way, which discounts every payment as the same
change in the OAS does.

`write` evaluates the cases, the note's with Python Decimal at 60 digits, with no library.
`check` recomputes them.
"""
import argparse
from datetime import date, datetime, time
from decimal import Decimal as D
import json
from pathlib import Path

import callable_bond_reference as calls
import cross_currency_reference as xccy
import curve_swap_periods_reference as swaps
import futures_curve_reference as futures

ROOT = Path(__file__).resolve().parents[2]
TARGET = ROOT / 'crates/convex-engine/tests/fixtures/fitted-curve-bonds.json'

SETTLEMENT = date(2026, 10, 6)
KNOWN_AT = '2026-10-02T15:00'
CONTRACTS = '2026-09', '2026-12', '2027-03', '2027-06'

DATED, MATURITY = date(2020, 1, 15), date(2030, 1, 15)
SPREAD = D('0.0045')
LOOKBACK, PAYMENT_LAG = 2, 2
MARGIN = D('0.0060')
BASIS_POINT = D('0.0001')
# The rate of every day of the note's current period before those of futures.PUBLISHED.
EARLIER_RATE = D('0.0365')

CALL = calls.case('callable', '2030-01-15', '2027-07-15', settlement=str(SETTLEMENT),
                  curve_date='2026-10-02', oas_bps=120)
CALLABLE_SHIFT_BPS = 100


class Market(futures.Market):
    """What is known at `KNOWN_AT` of rates published at `publication` on the next business day."""

    def __init__(self, publication):
        self.publication = publication
        super().__init__(KNOWN_AT, late=())
        day = xccy.add_business_days(date(2026, 7, 15), -LOOKBACK, futures.CALENDAR)
        earlier = {}
        while day < min(self.held):
            earlier[day] = EARLIER_RATE
            day = futures.next_business_day(day)
        self.held = earlier | self.held

    def is_due(self, day):
        published = datetime.combine(futures.next_business_day(day), self.publication)
        return published <= self.known_at


def instruments(market):
    return [futures.Swap('1W', market.reference), *futures.quarters(*CONTRACTS),
            futures.Swap('2Y', market.reference), futures.Swap('5Y', market.reference)]


def fitted_curve(market):
    return futures.build({'market': market, 'instruments': instruments(market)})


def shifted(curve, shift):
    moved = swaps.Curve(curve.reference)
    moved.nodes = [(t, zero + shift) for t, zero in curve.nodes]
    return moved


def periods():
    ends = [DATED]
    while ends[-1] < MATURITY:
        ends.append(xccy.add_months(ends[-1], 3))
    return list(zip(ends, ends[1:]))


def paid_on(end):
    return xccy.add_business_days(end, PAYMENT_LAG, futures.CALENDAR)


def coupon(market, curve, start, end, until):
    """The coupon of the period from `start` to `end`, accrued to `until`, per unit of face."""
    growth, day = D(1), start
    while day < until:
        business_day = futures.business_day_on_or_before(day)
        following = min(futures.next_business_day(business_day), end, until)
        observed = xccy.add_business_days(business_day, -LOOKBACK, futures.CALENDAR)
        growth *= 1 + market.rate(curve, observed) * swaps.act_360(day, following)
        day = following
    return growth - 1 + SPREAD * swaps.act_360(start, until)


def note_cash(market, curve):
    owed = [(start, end) for start, end in periods() if paid_on(end) > SETTLEMENT]
    cash = [(paid_on(end), 100 * coupon(market, curve, start, end, end)) for start, end in owed]
    cash.append((paid_on(MATURITY), D(100)))
    accrued = 100 * coupon(market, curve, *owed[0], SETTLEMENT)
    return cash, accrued


def discounted(cash, curve, margin):
    def at_margin(day):
        return (-margin * xccy.year_fraction('ACT/365F', SETTLEMENT, day)).exp()

    return sum(amount * curve.discount(day) / curve.discount(SETTLEMENT) * at_margin(day)
               for day, amount in cash)


def note(name, publication):
    market = Market(publication)
    curve = fitted_curve(market)
    cash, accrued = note_cash(market, curve)
    dirty = discounted(cash, curve, MARGIN)

    def at_margin(change):
        return discounted(cash, curve, MARGIN + change)

    def at_shift(change):
        moved = shifted(curve, change)
        return discounted(note_cash(market, moved)[0], moved, MARGIN)

    def loss(price):
        return (price(-BASIS_POINT) - price(BASIS_POINT)) / 2

    values = {'margin_bps': MARGIN * 10_000, 'clean': dirty - accrued, 'dirty': dirty,
              'accrued': accrued, 'cs01': loss(at_margin), 'dv01': loss(at_shift)}
    window = futures.Contract('SR3', CONTRACTS[0]).days
    return {'id': name, 'publication': publication.isoformat(),
            'is_fixing_carried': any(market.is_carried(day) for day in window),
            'published': {str(day): str(rate) for day, rate in market.held.items()}} \
        | {key: f'{value:.18f}' for key, value in values.items()}


def callable_bond():
    curve = fitted_curve(Market(futures.PUBLICATION))

    def at(shift_bps):
        return calls.prices(CALL, CALL['oas_bps'] + shift_bps,
                            curve=lambda day: float(curve.discount(day)))['callable_price']

    dirty, up, down = at(0), at(CALLABLE_SHIFT_BPS), at(-CALLABLE_SHIFT_BPS)
    shift = CALLABLE_SHIFT_BPS / 10_000
    accrued = calls.COUPON * float(swaps.thirty_360(date(2026, 7, 15), SETTLEMENT))
    return {'oas_bps': CALL['oas_bps'], 'exercise_date': CALL['exercise_date'],
            'clean': round(dirty - accrued, 9), 'dirty': round(dirty, 9), 'accrued': accrued,
            'duration': round((down - up) / (2 * shift * dirty), 9),
            'convexity': round((down + up - 2 * dirty) / (shift**2 * dirty), 6),
            'pv01': round((down - up) / (2 * CALLABLE_SHIFT_BPS), 12)}


def document():
    return {'provenance': 'Evaluated by tests/scripts/fitted_curve_bond_reference.py from made-up '
                          'rates and prices; no library import or output.',
            'known_at': f'{KNOWN_AT}:00Z', 'settlement': str(SETTLEMENT),
            'nodes': [node.row() for node in instruments(Market(futures.PUBLICATION))],
            'notes': [note('every_rate_published', futures.PUBLICATION),
                      # Thursday's rate is published an hour after the note is valued.
                      note('a_rate_awaited', time(16))],
            'callable': callable_bond()}


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument('mode', choices=('write', 'check'))
    if parser.parse_args().mode == 'write':
        TARGET.write_text(json.dumps(document(), indent=1) + '\n')
    elif json.loads(TARGET.read_text()) != document():
        raise SystemExit("the fixture is not the script's; run write to regenerate")


if __name__ == '__main__':
    main()
