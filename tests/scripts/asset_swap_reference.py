#!/usr/bin/env python3
"""Independent par and proceeds asset swap spreads of fixed-coupon bonds.

The bonds are semiannual, dated 15 January 2020 and mature on 15 January 2030 at 100 unless
a case says otherwise, with coupons on 15 January and 15 July. Interest accrues to those dates
and is paid on them, or where a case says so on the Monday after a weekend (Following) or the
Friday before it (Preceding). The swap curve is flat at 4% continuously compounded, ACT/365F
from 10 January 2025, before every settlement.

For each case, from the stated terms alone:
- the bond's cash is what a holder settling on the date is owed, so a coupon gone
  ex-dividend is left out; each payment is discounted on the swap curve to settlement;
- the dirty price is the clean price plus accrued; an ex-dividend bond's accrued is
  negative, the accrual from settlement to the coupon it does not pay;
- the swap's floating leg accrues to the bond's coupon dates, and to a sink between them, on
  the bond's own day count and the face then outstanding, and pays when the bond pays. Its
  first period accrues from settlement. A coupon or sink the bond has paid by settlement is
  not the buyer's: that period is left out, and that face is gone;
- the annuity is the sum of face/100 x year fraction x discount factor over that leg;
- the par spread is (value of the bond's cash - dirty) / annuity;
- the proceeds spread scales the floating notional by the dirty price over the face it buys:
  that of the sinks and redemption still to be paid. So it is the par spread x that face /
  dirty. A sink past its date and not yet paid is in that face, as its cash is in the price,
  though it has stopped accruing.

The mechanics, and the proceeds equation, are D. O'Kane's "Introduction to Asset Swaps",
Lehman Brothers, January 2000, appendix: with no upfront payment, a Libor notional equal to
the bond's full price P and an exchange of notionals at maturity,
    C sum z(t_i) - P sum (L_i + M) d_i z(t_i) + (100 - P) z(t_N) = 0,
which with his par spread A gives M = 100 A / P. His note on the first floating payment
says it accrues from settlement, not from the last coupon.

`write` evaluates the cases with Python Decimal at 60 digits and no library. `quantlib`
adds QuantLib 1.40's AssetSwap for the bullets it can represent, with its floating leg on
the same dates and day count; it evaluates before settlement, because QuantLib leaves out
an upfront payment made on its evaluation date. Weekend payments are left out of it: the
dates it projects the index over are not then the dates it pays on, so its floating leg is
not worth par, and it puts `weekend-bullet` 0.07 bp higher. `check` recomputes the first and
compares the second, and needs no QuantLib.
"""
import argparse
from datetime import date, timedelta
from decimal import Decimal as D, getcontext
import json
from pathlib import Path

getcontext().prec = 60
ROOT = Path(__file__).resolve().parents[2]
TARGET = ROOT / 'crates/convex-analytics/tests/fixtures/asset-swap-spreads.json'

RATE = D('0.04')
CURVE_DATE = date(2025, 1, 10)
DATED = date(2020, 1, 15)
MATURITY = date(2030, 1, 15)
QUANTLIB_VERSION = '1.40'
QUANTLIB_BOUND_BP = D('0.000001')

# Date, face retired per 100 of original face, price per 100 of the face retired.
ANNUAL_SINKS = [('2026-01-15', '25', '100'), ('2027-01-15', '25', '100'),
                ('2028-01-15', '25', '100')]
UNEVEN_SINKS = [('2025-01-15', '10', '100'), ('2026-03-20', '20', '101.5'),
                ('2027-07-15', '30', '100')]
# Saturdays: one between coupons, one a coupon date.
WEEKEND_SINKS = [('2027-11-20', '20', '101.5'), ('2028-01-15', '25', '100')]


def case(name, settlement, coupon, clean, **terms):
    return {'id': name, 'settlement': settlement, 'coupon_rate': coupon, 'clean_price': clean,
            'day_count': terms.get('day_count', '30/360 US'),
            'redemption': terms.get('redemption', '100'),
            'is_ex_dividend': terms.get('is_ex_dividend', False),
            'business_day_convention': terms.get('business_day_convention', 'Unadjusted'),
            'sinks': [dict(zip(('date', 'face', 'price'), sink))
                      for sink in terms.get('sinks', [])]}


def cases():
    out = []
    # A coupon date, half way through a period, and the day before a coupon.
    for settlement in ('2025-01-15', '2025-04-15', '2025-07-14'):
        for coupon in ('0.02', '0.04', '0.08'):
            for clean in ('90', '100', '110'):
                out.append(case(f'bullet-{settlement}-{coupon}-{clean}', settlement, coupon, clean))
        for day_count in ('ACT/360', 'ACT/ACT ICMA'):
            out.append(case(f'bullet-{settlement}-{day_count}', settlement, '0.05', '97.5',
                            day_count=day_count))
        for name, sinks in (('annual', ANNUAL_SINKS), ('uneven', UNEVEN_SINKS)):
            out.append(case(f'sinker-{name}-{settlement}', settlement, '0.08', '85', sinks=sinks))
    out.append(case('bullet-redeemed-at-102', '2025-04-15', '0.05', '97.5', redemption='102'))
    out.append(case('bullet-last-period', '2029-10-15', '0.05', '99'))
    # Ex-dividend seven business days before the coupon of 15 July 2025.
    out.append(case('ex-dividend-first-day', '2025-07-04', '0.04', '100', is_ex_dividend=True))
    out.append(case('ex-dividend-last-day', '2025-07-14', '0.04', '100', is_ex_dividend=True))
    out.append(case('ex-dividend-sinker', '2025-07-07', '0.08', '85', is_ex_dividend=True,
                    sinks=UNEVEN_SINKS))
    # The coupon of Saturday 15 January 2028 is paid on Monday the 17th. Settling on the
    # Sunday, the buyer is still owed it and it has stopped accruing.
    for name, settlement, terms in (
            ('bullet', '2027-10-15', {}), ('bullet-unpaid-coupon', '2028-01-16', {}),
            ('sinker', '2027-10-15', {'sinks': WEEKEND_SINKS}),
            ('sinker-unpaid-sink', '2027-11-21', {'sinks': WEEKEND_SINKS}),
            ('sinker-unpaid-coupon', '2028-01-16', {'sinks': WEEKEND_SINKS}),
            ('ex-dividend-sinker', '2028-01-10',
             {'sinks': WEEKEND_SINKS, 'is_ex_dividend': True})):
        out.append(case(f'weekend-{name}', settlement, '0.08', '95',
                        business_day_convention='Following', **terms))
    # Paid on the Friday before instead. A buyer settling on that Friday is owed neither the
    # coupon of Saturday 15 January 2028 nor a sink due that day, or on 20 November 2027.
    for name, settlement, clean, sinks in (
            ('bullet', '2027-10-15', '95', []), ('bullet-paid-coupon', '2028-01-14', '95', []),
            ('sinker-paid-sink', '2027-11-19', '75', WEEKEND_SINKS),
            ('sinker-paid-coupon', '2028-01-14', '50', WEEKEND_SINKS)):
        out.append(case(f'preceding-{name}', settlement, '0.08', clean, sinks=sinks,
                        business_day_convention='Preceding'))
    return out


def coupon_dates():
    return [date(year, month, 15) for year in range(2020, 2031) for month in (1, 7)][:21]


def year_fraction(day_count, start, end, period):
    """From `start` to `end`, both in the coupon period `period`."""
    if day_count == '30/360 US':  # no date here falls on a month's end
        return D(360 * (end.year - start.year) + 30 * (end.month - start.month)
                 + end.day - start.day) / 360
    if day_count == 'ACT/360':
        return D((end - start).days) / 360
    assert day_count == 'ACT/ACT ICMA'
    return D((end - start).days) / (2 * (period[1] - period[0]).days)


def evaluate(row):
    settlement = date.fromisoformat(row['settlement'])
    coupon, clean = D(row['coupon_rate']), D(row['clean_price'])
    sinks = [(date.fromisoformat(s['date']), D(s['face']), D(s['price'])) for s in row['sinks']]

    def discount(day):
        return (-RATE * (day - settlement).days / 365).exp()

    def paid(day):
        """When cash falling due on `day` is paid."""
        days_past_friday = max(day.weekday() - 4, 0)
        shift = {'Unadjusted': 0, 'Following': (3 - days_past_friday) % 3,
                 'Preceding': -days_past_friday}
        return day + timedelta(shift[row['business_day_convention']])

    # The swap's sinks: one the bond has paid by settlement is off its face from settlement.
    swap_sinks = [(settlement if paid(when) <= settlement else when, face, price)
                  for when, face, price in sinks]

    def outstanding(day, sinks=sinks):
        """Face outstanding just after `day`."""
        return 100 - sum((face for when, face, _ in sinks if when <= day), D(0))

    def accrual(start, end, period, sinks=sinks):
        """Face/100 x year fraction from `start` to `end`, cut at each sink between."""
        cuts = [start, *(when for when, _, _ in sinks if start < when < end), end]
        return [(outstanding(a, sinks) / 100 * year_fraction(row['day_count'], a, b, period), b)
                for a, b in zip(cuts, cuts[1:])]

    dates = coupon_dates()
    unpaid = [(a, b) for a, b in zip(dates, dates[1:]) if paid(b) > settlement]
    accrued = bond_value = annuity = D(0)
    for period in unpaid:
        start, end = period
        if row['is_ex_dividend'] and period == unpaid[0]:
            accrued -= 100 * coupon * sum(f for f, _ in accrual(settlement, end, period))
        else:
            bond_value += 100 * coupon * sum(f for f, _ in accrual(start, end, period)) \
                * discount(paid(end))
            if settlement > start:
                accrued += 100 * coupon * sum(
                    f for f, _ in accrual(start, min(settlement, end), period))
        if settlement < end:
            annuity += sum(f * discount(paid(to))
                           for f, to in accrual(max(start, settlement), end, period, swap_sinks))
    bond_value += sum((face * price / 100 * discount(paid(when))
                       for when, face, price in sinks if paid(when) > settlement), D(0))
    bond_value += outstanding(MATURITY) * D(row['redemption']) / 100 * discount(paid(MATURITY))
    dirty = clean + accrued
    unpaid_face = 100 - sum((face for when, face, _ in sinks if paid(when) <= settlement), D(0))
    par = (bond_value - dirty) / annuity * 100
    return {**row, 'accrued': f'{accrued:.15f}', 'bond_value': f'{bond_value:.12f}',
            'annuity': f'{annuity:.15f}', 'par_bp': f'{par:.10f}',
            'proceeds_bp': f'{par * unpaid_face / dirty:.10f}'}


def is_quantlib_case(row):
    """QuantLib's asset swap has one notional, and counts an ex-dividend coupon."""
    return not (row['sinks'] or row['is_ex_dividend']
                or row['business_day_convention'] != 'Unadjusted')


def quantlib(row):
    import QuantLib as ql
    assert ql.__version__ == QUANTLIB_VERSION, ql.__version__

    def q(day):
        return ql.Date(day.day, day.month, day.year)

    ql.Settings.instance().evaluationDate = q(CURVE_DATE)
    settlement = date.fromisoformat(row['settlement'])
    curve = ql.YieldTermStructureHandle(ql.FlatForward(
        q(CURVE_DATE), float(RATE), ql.Actual365Fixed(), ql.Continuous))
    calendar, unadjusted = ql.NullCalendar(), ql.Unadjusted

    def schedule(start):
        return ql.Schedule(q(start), q(MATURITY), ql.Period(6, ql.Months), calendar, unadjusted,
                           unadjusted, ql.DateGeneration.Backward, False)

    # ICMA names the bond's schedule: the index passes its day counter no reference period,
    # and it would guess one for the first, part period.
    day_count = {'30/360 US': ql.Thirty360(ql.Thirty360.BondBasis), 'ACT/360': ql.Actual360(),
                 'ACT/ACT ICMA': ql.ActualActual(ql.ActualActual.ISMA, schedule(DATED))}[
                     row['day_count']]
    bond = ql.FixedRateBond(0, 100.0, schedule(DATED), [float(row['coupon_rate'])], day_count,
                            unadjusted, float(row['redemption']))
    index = ql.IborIndex('FLAT', ql.Period(6, ql.Months), 0, ql.USDCurrency(), calendar,
                         unadjusted, False, day_count, curve)
    spreads = {}
    for name, is_par in (('par_bp', True), ('proceeds_bp', False)):
        swap = ql.AssetSwap(True, bond, float(row['clean_price']), index, 0.0,
                            schedule(settlement), day_count, is_par)
        swap.setPricingEngine(ql.DiscountingSwapEngine(curve))
        spreads[name] = f'{swap.fairSpread() * 1e4:.9f}'
    return spreads


def document(rows, quantlib_rows):
    return {'schema_version': 1,
            'provenance': 'Evaluated by tests/scripts/asset_swap_reference.py from the stated '
                          'terms; no library import or output.',
            'issue_date': str(DATED), 'maturity_date': str(MATURITY), 'frequency': 2,
            'curve': {'reference_date': str(CURVE_DATE), 'continuous_rate': str(RATE),
                      'day_count': 'ACT/365F'},
            'cases': rows,
            'quantlib': {'version': QUANTLIB_VERSION, 'bound_bp': str(QUANTLIB_BOUND_BP),
                         'spreads': quantlib_rows}}


def check(pack):
    rows = [evaluate(row) for row in cases()]
    assert pack == document(rows, pack['quantlib']['spreads']), 'the fixture is not the script\'s'
    compared = pack['quantlib']['spreads']
    assert set(compared) == {row['id'] for row in rows if is_quantlib_case(row)}
    worst = D(0)
    for row in rows:
        for name in ('par_bp', 'proceeds_bp') if row['id'] in compared else ():
            gap = abs(D(row[name]) - D(compared[row['id']][name]))
            assert gap <= QUANTLIB_BOUND_BP, (row['id'], name, gap)
            worst = max(worst, gap)
    print(f'{len(rows)} cases; {len(compared)} agree with QuantLib {QUANTLIB_VERSION} '
          f'to {worst:.2E} bp')


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument('mode', choices=('write', 'quantlib', 'check'))
    mode = parser.parse_args().mode
    if mode == 'check':
        return check(json.loads(TARGET.read_text()))
    rows = [evaluate(row) for row in cases()]
    if mode == 'quantlib':
        compared = {row['id']: quantlib(row) for row in rows if is_quantlib_case(row)}
    else:
        compared = json.loads(TARGET.read_text())['quantlib']['spreads'] if TARGET.exists() else {}
    TARGET.write_text(json.dumps(document(rows, compared), indent=2) + '\n')
    return None


if __name__ == '__main__':
    main()
