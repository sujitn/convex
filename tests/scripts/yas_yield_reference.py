#!/usr/bin/env python3
"""Independent current and simple yields of a bullet and a sinking-fund bond.

One stated bond: 6% semiannual, issued 15 June 2020 and maturing on Saturday 15 June 2030 at
100, with coupons on 15 June and 15 December. The sinking-fund bond repays 20 of each 100 of
original face on 15 June of 2025 (a Sunday) to 2028, and the last 20 at maturity, all at par.
A date on a weekend is paid on it, or where a case says so on the Friday before (Preceding)
or the Monday after (Following).

For each case, from the stated terms alone, per 100 of original face:
- the unpaid face F is that of the sinks and redemption paid after settlement;
- the clean price P is the stated price per 100 of current face times F / 100;
- the annual coupon C is the coupon rate times F, whatever the day count, and whether or not
  the next coupon has gone ex-dividend;
- the average life L is F's: each repayment times the calendar days from settlement to its
  stated date, zero once past, over 365 times F. It is a bullet's time to maturity;
- the current yield is C / P, and the simple yield (C + (F - P) / L) / P, both in percent.

`write` evaluates the cases with Python Decimal at 60 digits and no library. `check`
recomputes them.
"""
import argparse
from datetime import date, timedelta
from decimal import Decimal as D, getcontext
import json
from pathlib import Path

getcontext().prec = 60
ROOT = Path(__file__).resolve().parents[2]
TARGET = ROOT / 'crates/convex-analytics/tests/fixtures/yas-yields.json'

RATE = D('0.06')
ISSUED = date(2020, 6, 15)
MATURITY = date(2030, 6, 15)
# Date, face repaid per 100 of original face.
SINKS = [(date(year, 6, 15), D(20)) for year in range(2025, 2029)]


def case(name, settlement, price, **terms):
    return {'id': name, 'settlement': settlement, 'price_per_current_face': price,
            'is_sinking_fund': name.startswith('sinker'),
            'day_count': terms.get('day_count', '30/360 US'),
            'is_ex_dividend': terms.get('is_ex_dividend', False),
            'business_day_convention': terms.get('business_day_convention', 'Unadjusted')}


CASES = [
    case('bullet-at-a-discount', '2026-09-15', '95'),
    case('bullet-at-a-premium', '2026-09-15', '110'),
    case('bullet-on-act-365', '2026-09-15', '95', day_count='ACT/365F'),
    case('bullet-in-its-last-period', '2030-01-15', '99'),
    # Seven business days before the coupon of 15 December 2029, with one more to come.
    case('bullet-ex-dividend', '2029-12-12', '99', is_ex_dividend=True),
    case('sinker-before-any-sink', '2024-09-15', '95'),
    case('sinker-partly-repaid', '2026-09-15', '95'),
    case('sinker-one-coupon-before-a-sink', '2027-01-15', '105'),
    case('sinker-after-its-last-sink', '2028-09-15', '95'),
    case('sinker-in-its-last-period', '2030-01-15', '99'),
    # The first sink falls on a Sunday: paid by the Friday, or still owed on the day itself.
    case('sinker-paid-on-the-friday', '2025-06-13', '95', business_day_convention='Preceding'),
    case('sinker-unpaid-on-its-date', '2025-06-15', '95', business_day_convention='Following'),
]


def paid(day, convention):
    """When cash falling due on `day` is paid."""
    days_past_friday = max(day.weekday() - 4, 0)
    return day + timedelta({'Unadjusted': 0, 'Following': (3 - days_past_friday) % 3,
                            'Preceding': -days_past_friday}[convention])


def evaluate(row):
    settlement = date.fromisoformat(row['settlement'])
    repayments = SINKS + [(MATURITY, D(20))] if row['is_sinking_fund'] else [(MATURITY, D(100))]
    unpaid = [(day, face) for day, face in repayments
              if paid(day, row['business_day_convention']) > settlement]
    face = sum(face for _, face in unpaid)
    price = D(row['price_per_current_face']) * face / 100
    life = sum(face * max((day - settlement).days, 0) for day, face in unpaid) / (365 * face)
    coupon = RATE * face
    return {**row, 'unpaid_face': f'{face}', 'clean_price': f'{price}',
            'current_yield_pct': f'{100 * coupon / price:.15f}',
            'simple_yield_pct': f'{100 * (coupon + (face - price) / life) / price:.15f}'}


def document():
    return {'schema_version': 1,
            'provenance': 'Evaluated by tests/scripts/yas_yield_reference.py from the stated '
                          'terms; no library import or output.',
            'coupon_rate': str(RATE), 'issue_date': str(ISSUED),
            'maturity_date': str(MATURITY),
            'sinks': [{'date': str(day), 'face': str(face)} for day, face in SINKS],
            'cases': [evaluate(row) for row in CASES]}


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument('mode', choices=('write', 'check'))
    if parser.parse_args().mode == 'write':
        TARGET.write_text(json.dumps(document(), indent=2) + '\n')
    else:
        assert json.loads(TARGET.read_text()) == document(), 'the fixture is not the script\'s'
        print(f'{len(CASES)} cases')


if __name__ == '__main__':
    main()
