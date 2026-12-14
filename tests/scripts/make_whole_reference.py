#!/usr/bin/env python3
"""Independent make-whole call prices, from the terms of a prospectus.

The terms are those of Ford Motor Credit's 6.798% notes due 7 November 2028 (prospectus
supplement of 2 November 2023, "Optional Redemption"):
https://www.sec.gov/Archives/edgar/data/38009/000110465923114262/tm2329249-2_424b2.htm

Before the par call date the notes are redeemed at the greater of
- the present values of the remaining payments of principal and interest, as if the notes
  matured on the par call date, discounted to the redemption date semiannually on a 360-day year
  of twelve 30-day months at the Treasury rate plus the make-whole spread, less the interest
  accrued to the redemption date; and
- 100% of the principal.
From the par call date they are redeemed at 100%. Accrued interest is paid on top in either case,
so the prices here are without it. The prospectus rounds them to three decimal places; these are
not rounded.

A bond with no par call date is taken to its maturity. Where a first scheduled call is not at 100,
its price takes the place of the principal in the present values, and the floor stays at 100.

`write` evaluates the cases in 50-digit decimal arithmetic with no library. `check` recomputes
them.
"""
import argparse
from datetime import date
from decimal import Decimal, getcontext
import json
from pathlib import Path

getcontext().prec = 50
ROOT = Path(__file__).resolve().parents[2]
TARGET = ROOT / 'crates/convex-bonds/tests/fixtures/make-whole-prices.json'


def bond(coupon, issued, maturity, spread_bps, first_call=None, first_call_price='100'):
    return dict(coupon=coupon, issued=issued, maturity=maturity, spread_bps=spread_bps,
                first_call=first_call, first_call_price=first_call_price)


BONDS = {
    'ford-2028': bond('6.798', '2023-11-07', '2028-11-07', 35, '2028-10-07'),
    # Microsoft's term sheet of 9 February 2015: its par call date is a coupon date.
    'microsoft-2035': bond('3.5', '2015-02-12', '2035-02-12', 20, '2034-08-12'),
    'no-par-call': bond('5', '2025-01-15', '2035-01-15', 25),
    'first-call-at-a-premium': bond('7', '2025-01-15', '2033-01-15', 50, '2028-01-15', '103.5'),
}

CASES = [
    ('ford-2028', '2026-05-07', '0.04'),
    ('ford-2028', '2026-06-15', '0.03'),
    ('ford-2028', '2026-10-15', '0.04'),
    ('ford-2028', '2026-10-15', '0.075'),
    ('ford-2028', '2026-11-06', '0.05'),
    ('ford-2028', '2028-06-07', '0.04'),
    ('ford-2028', '2028-10-06', '0.04'),
    ('ford-2028', '2028-10-07', '0.04'),
    ('ford-2028', '2028-10-20', '0.04'),
    ('microsoft-2035', '2026-02-12', '0.02'),
    ('microsoft-2035', '2026-07-01', '0.03'),
    ('microsoft-2035', '2026-07-01', '0.04'),
    ('no-par-call', '2026-01-15', '0.03'),
    ('no-par-call', '2034-11-15', '0.04'),
    ('first-call-at-a-premium', '2026-04-15', '0.04'),
    ('first-call-at-a-premium', '2026-04-15', '0.09'),
    ('first-call-at-a-premium', '2028-02-01', '0.04'),
]


def days_360(start, end):
    """Days on a year of twelve 30-day months. No case has a date after the 28th."""
    return (360 * (end.year - start.year) + 30 * (end.month - start.month)
            + end.day - start.day)


def coupon_dates(terms):
    issued, maturity = (date.fromisoformat(terms[key]) for key in ('issued', 'maturity'))
    months = sorted({maturity.month, (maturity.month + 5) % 12 + 1})
    dates = [date(year, month, maturity.day)
             for year in range(issued.year, maturity.year + 1) for month in months]
    return [day for day in dates if issued <= day <= maturity]


def price(terms, call_date, treasury_rate):
    call_date = date.fromisoformat(call_date)
    redemption, redemption_price = date.fromisoformat(terms['maturity']), Decimal(100)
    if terms['first_call']:
        redemption = date.fromisoformat(terms['first_call'])
        redemption_price = Decimal(terms['first_call_price'])
        if call_date >= redemption:
            return redemption_price

    dates, coupon = coupon_dates(terms), Decimal(terms['coupon'])

    def accrued(day):
        return coupon * days_360(max(d for d in dates if d <= day), day) / 360

    payments = [(day, coupon / 2) for day in dates if call_date < day <= redemption]
    payments.append((redemption, redemption_price + accrued(redemption)))
    rate = Decimal(treasury_rate) + Decimal(terms['spread_bps']) / 10000
    present_value = sum(
        amount * (1 + rate / 2) ** (-2 * Decimal(days_360(call_date, day)) / 360)
        for day, amount in payments)
    return max(present_value - accrued(call_date), Decimal(100))


def document():
    cases = [{'bond': name, 'call_date': call_date, 'treasury_rate': treasury_rate,
              'price': str(round(price(BONDS[name], call_date, treasury_rate), 12))}
             for name, call_date, treasury_rate in CASES]
    return {'schema_version': 1,
            'provenance': 'Evaluated by tests/scripts/make_whole_reference.py from the stated '
                          'terms; no library import or output.',
            'bonds': BONDS, 'cases': cases}


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument('mode', choices=('write', 'check'))
    if parser.parse_args().mode == 'write':
        TARGET.write_text(json.dumps(document(), indent=2) + '\n')
        return
    assert json.loads(TARGET.read_text()) == document(), 'the fixture is not the script\'s'
    print(f'{len(CASES)} cases')


if __name__ == '__main__':
    main()
