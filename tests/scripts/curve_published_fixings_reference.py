#!/usr/bin/env python3
"""Independent 3M and 6M curves on a day whose own 3M and 6M rates are published.

Every rate is made up: the cases show what a published rate does to a curve, not a market.

A term swap from spot pays first the rate observed on the day it is quoted, two business days
before spot. Until that rate is published the curve projects it from its deposit. Once it is
published the first coupon is known, and the curve's later zero rates take up the difference:
- the 3M curve has a deposit, a 3x6 FRA and swaps of semi-annual 30/360 against quarterly ACT/360;
- the 6M curve has a deposit and basis swaps of quarterly 3M against semi-annual 6M plus a spread,
  both ACT/360, whose two first coupons pay the two published rates.
A deposit is a quote of its own, which its published rate does not change. The overnight curve
observes neither rate. All are discounted on it, and dated and interpolated as in
curve_swap_periods_reference.py.

A curve built on a Saturday starts at the spot two business days on, and pays first the rate
observed on Friday.

`write` evaluates the cases with Python Decimal at 60 digits and no library. `quantlib` adds
QuantLib 1.40: the same curves through its own rate helpers and stored index fixings, on the
weekday cases, as from a Saturday it counts spot from the Monday. `check` recomputes the first and
compares the second, and needs no QuantLib.
"""
import argparse
from datetime import date
from decimal import Decimal as D
import json
from pathlib import Path

import cross_currency_reference as xccy
import curve_swap_periods_reference as swaps

ROOT = Path(__file__).resolve().parents[2]
TARGET = ROOT / 'crates/convex-engine/tests/fixtures/curve-published-fixings.json'

DEPOSIT_6M = '0.0375'
# The basis swaps' spread over 6M, in basis points.
BASIS = {'2Y': '10', '5Y': '12'}
CURVES = ('D.OIS', 'P.3M', 'P.6M')


def case(name, reference_date, **fixings):
    """The curves of `reference_date`, on `fixings` observed two business days before spot."""
    return {'id': name, 'reference_date': reference_date, 'fixings': fixings,
            'calendar': 'USNY', 'end_of_month': False, 'term_swaps': ['2Y', '5Y']}


def cases():
    return [
        case('neither_is_published', '2026-10-07'),
        case('both_are_a_basis_point_over_the_deposits', '2026-10-07',
             term_3m='0.0361', term_6m='0.0376'),
        case('only_3m_is_published', '2026-10-07', term_3m='0.0361'),
        case('only_6m_is_published', '2026-10-07', term_6m='0.0376'),
        case('both_are_far_under_the_deposits', '2026-10-07', term_3m='0.0335', term_6m='0.035'),
        case('two_years_end_on_a_sunday', '2027-01-26', term_3m='0.0361', term_6m='0.0376'),
        case('a_saturday_reads_fridays', '2026-10-10', term_3m='0.0361', term_6m='0.0376'),
    ]


def is_weekday(row):
    return date.fromisoformat(row['reference_date']).weekday() < 5


def fit_6m(market, overnight, term, fixings):
    curve = swaps.Curve(market.reference)
    start, end = market.spot, market.after(market.spot, '6M')
    curve.fit(end, lambda: curve.growth(start, end)
              - D(DEPOSIT_6M) * swaps.act_360(start, end))
    for tenor, spread in BASIS.items():
        swap = market.swap(tenor)
        quarters, halves = market.periods(swap, 3), market.periods(swap, 6)
        paid = swaps.floating_leg(overnight, term, quarters, fixings.get('term_3m')) \
            - D(spread) / 10_000 * swaps.annuity(overnight, halves, swaps.act_360)
        curve.fit(halves[-1][1], lambda: swaps.floating_leg(
            overnight, curve, halves, fixings.get('term_6m')) - paid)
    return curve


def evaluate(row):
    market = swaps.Market(row)
    overnight, _ = swaps.fit_overnight(market, swaps.OVERNIGHT['USNY'])
    term, _ = swaps.fit_term(market, overnight, row['term_swaps'], row['fixings'].get('term_3m'))
    curves = overnight, term, fit_6m(market, overnight, term, row['fixings'])
    return {'id': row['id'], 'reference_date': row['reference_date'],
            'observed_on': str(xccy.add_business_days(market.spot, -2, market.calendar)),
            'fixings': row['fixings'],
            'zero_rates': {curve_id: [f'{zero:.20f}' for _, zero in curve.nodes]
                           for curve_id, curve in zip(CURVES, curves, strict=True)}}


def quantlib(row):
    """QuantLib's zero rates through its own helpers, with its indices' fixings stored."""
    curves = swaps.QuantLibCurves(row)
    ql = curves.ql
    for months, name in ((3, 'term_3m'), (6, 'term_6m')):
        if name in row['fixings']:
            curves.term_index(months).addFixing(curves.reference, float(row['fixings'][name]))
    overnight = curves.overnight()
    term = curves.term(overnight)
    helpers = [ql.DepositRateHelper(curves.handle(DEPOSIT_6M), curves.term_index(6))] + [
        ql.IborIborBasisSwapRateHelper(
            curves.handle(D(spread) / 10_000), ql.Period(tenor), 2, curves.calendar,
            ql.ModifiedFollowing, False, curves.term_index(6), curves.term_index(3, term),
            ql.YieldTermStructureHandle(overnight), True) for tenor, spread in BASIS.items()]
    solved = overnight, term, curves.bootstrap(helpers)
    return {curve_id: swaps.quantlib_zeros(curve)
            for curve_id, curve in zip(CURVES, solved, strict=True)}


def compare(rows, compared):
    """The widest gap between the two sets of zero rates."""
    ours = {row['id']: row['zero_rates'] for row in rows if row['id'] in compared}
    if set(compared) != {row['id'] for row in cases() if is_weekday(row)}:
        raise SystemExit('the QuantLib cases are not the script\'s')
    worst = max(abs(D(a) - D(b)) for case_id, theirs in compared.items() for curve_id in CURVES
                for a, b in zip(ours[case_id][curve_id], theirs[curve_id], strict=True))
    if worst > swaps.QUANTLIB_BOUND:
        raise SystemExit(f'zero rates are {worst:.1E} from QuantLib')
    return worst


def document(rows, compared):
    return {'provenance': 'tests/scripts/curve_published_fixings_reference.py',
            'cases': rows, 'quantlib': {'version': swaps.QUANTLIB_VERSION, 'cases': compared}}


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument('mode', choices=('write', 'quantlib', 'check'))
    mode = parser.parse_args().mode
    rows = [evaluate(row) for row in cases()]
    stored = json.loads(TARGET.read_text()) if TARGET.exists() else {}
    compared = {row['id']: quantlib(row) for row in cases() if is_weekday(row)} \
        if mode == 'quantlib' else stored.get('quantlib', {}).get('cases', {})
    if mode == 'check':
        if stored != document(rows, compared):
            raise SystemExit('the fixture is not the script\'s; run quantlib to regenerate')
    else:
        TARGET.write_text(json.dumps(document(rows, compared), indent=1) + '\n')
    if mode != 'write':
        print(f'{len(compared)} of {len(rows)} cases compared with QuantLib '
              f'{swaps.QUANTLIB_VERSION}: zero rates to {compare(rows, compared):.1E}')


if __name__ == '__main__':
    main()
