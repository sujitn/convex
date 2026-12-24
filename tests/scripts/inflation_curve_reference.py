#!/usr/bin/env python3
"""Independent index levels by month, from published levels and zero-coupon inflation swaps.

Every level, rate and seasonal factor is made up: the cases show how a curve is built, not a
market.

An inflation index has one level a month. A zero-coupon inflation swap reads it on two dates, its
start and its maturity, under its own observation lag:
- a `Monthly` swap reads the level of the month that is the lag before the date's month;
- an `Interpolated` one reads that level and the next month's, L0 + (L1 - L0) (d - 1) / n for day d
  of a month of n days, the date's own month. On the 1st it reads L0 alone.

A swap of n months from its start matures on the same day n months later, or on that month's last
day where it has no such day. The maturity is not moved off a weekend. The swap is worth nothing
when the level it reads at maturity is (1 + K)^(n / 12) times the one it reads at its start, where
both months are published. n / 12 is the tenor, never a day count.

The curve holds the published levels and, after the last of them, a trend times each calendar
month's seasonal factor. The trend starts from the last published level over its own factor, and
its logarithm is linear in whole months, each the same length, from one node to the next. Each
swap fixes one node, the last month it reads at maturity. A swap that reads one month there fixes
the node in closed form, as does one that reads two where the earlier is published or another
swap's node. Where both are on the trend up to the node, there is one unknown, found by Newton's
method on the logarithm.

A curve is refused where a swap's start reads a month with no published level, where two swaps
share a node month, where a swap reads only published months at maturity, where a swap's dates are
not whole months apart, and where a month a swap reads at maturity, published or another swap's
node, leaves the other no positive level. A month is refused where it is before the first level
held, after the last node, or between two published months without a level of its own.

`write` evaluates the cases with Python Decimal at 60 digits and no library, and checks each curve
by routes the solve does not use. `quantlib` adds QuantLib 1.40: its lagged readings of the
published levels, its maturities and node months, and the level each swap reads at maturity on a
curve bootstrapped through its own swap helpers. An interpolated QuantLib swap counts its years
between the two dates taken back by the lag, which from a month end or a leap day are not whole
months apart. So each helper is given the rate that grows as much over that count as the swap's
does over its tenor. QuantLib interpolates zero rates, not logarithms of levels, so it says nothing
about a month no swap reads alone, and it is not asked about the seasonal cases. `check` recomputes
the first and compares the second, and needs no QuantLib.
"""
import argparse
from calendar import monthrange
from datetime import date
from decimal import Decimal as D, getcontext
import json
from pathlib import Path

getcontext().prec = 60
ROOT = Path(__file__).resolve().parents[2]
TARGET = ROOT / 'crates/convex-curves/tests/fixtures/inflation-curves.json'

QUANTLIB_VERSION = '1.40'
# Relative gaps between QuantLib's levels and these.
QUANTLIB_BOUND = {'start_level': D('1e-15'), 'maturity_level': D('1e-13')}
# How closely the checks that do not use the solve must agree.
EXACT = D('1e-50')

LEVELS = {'2026-09': '330.000', '2026-10': '330.250', '2026-11': '329.900', '2026-12': '329.850',
          '2027-05': '334.900', '2027-06': '335.450', '2027-07': '335.700', '2027-11': '338.100',
          '2027-12': '338.050', '2028-01': '339.150'}
# January to December. Only their ratios matter.
SEASONAL_FACTORS = ['1.0035', '1.0065', '1.0100', '1.0120', '1.0130', '1.0135', '1.0130', '1.0125',
                    '1.0120', '1.0105', '1.0060', '1.0000']
RATES = {2: '0.0290', 3: '0.0285', 6: '0.0275', 12: '0.0265', 13: '0.0264', 18: '0.0259',
         24: '0.0255', 36: '0.0252', 48: '0.0251', 60: '0.0250', 120: '0.0248', 360: '0.0243'}
FALLING_RATES = {12: '-0.0120', 24: '-0.0080', 36: '-0.0045', 60: '0.0010'}


class Refused(Exception):
    """A curve or a month that has no level, and why."""


def month_of(text):
    """Months since year 0 of a `YYYY-MM` month."""
    return int(text[:4]) * 12 + int(text[5:7]) - 1


def month_text(month):
    return f'{month // 12:04d}-{month % 12 + 1:02d}'


def months_after(start, months):
    month = start.year * 12 + start.month - 1 + months
    year, calendar_month = month // 12, month % 12 + 1
    return date(year, calendar_month, min(start.day, monthrange(year, calendar_month)[1]))


def tenor_months(start, maturity):
    """The whole months from `start` to `maturity`."""
    months = (maturity.year - start.year) * 12 + maturity.month - start.month
    if months <= 0 or months_after(start, months) != maturity:
        raise Refused('not_whole_months')
    return months


def months_read(day, observation):
    """The months a swap reads on `day`, each with its weight."""
    month = day.year * 12 + day.month - 1 - observation['lag_months']
    if observation['reading'] == 'Monthly' or day.day == 1:
        return [(month, D(1))]
    later = D(day.day - 1) / monthrange(day.year, day.month)[1]
    return [(month, 1 - later), (month + 1, later)]


class IndexLevels:
    """Published levels, then a seasonal trend through the nodes."""

    def __init__(self, published, factors):
        self.published = {month_of(month): D(level) for month, level in published.items()}
        self.factors = [D(factor) for factor in factors or ['1'] * 12]
        self.last_published = max(self.published)
        self.nodes = [(self.last_published,
                       self.published[self.last_published] / self.factor(self.last_published))]

    def factor(self, month):
        return self.factors[month % 12]

    def published_level(self, month):
        if month not in self.published:
            raise Refused('month_not_published')
        return self.published[month]

    def level(self, month):
        if month < min(self.published):
            raise Refused('before_first_level')
        if month <= self.last_published:
            return self.published_level(month)
        for (start, first), (end, last) in zip(self.nodes, self.nodes[1:]):
            if month <= end:
                step = (last / first).ln() / (end - start)
                return first * (step * (month - start)).exp() * self.factor(month)
        raise Refused('after_last_node')

    def read(self, day, observation):
        return sum(weight * self.level(month) for month, weight in months_read(day, observation))

    def add_node(self, reads, target):
        """Fix the last month of `reads` so that they come to `target`."""
        node, weight = reads[-1]
        previous, trend = self.nodes[-1]
        if node <= self.last_published:
            raise Refused('reads_only_published_months')
        if node == previous:
            raise Refused('node_month_repeated')
        last = weight * self.factor(node)
        if len(reads) == 1:
            self.nodes.append((node, target / last))
            return
        month, weight = reads[0]
        if month <= previous:
            left = target - weight * self.level(month)
            if left <= 0:
                raise Refused('level_not_positive')
            self.nodes.append((node, left / last))
            return
        # The earlier month's trend is x^share times a constant, for the node's trend x.
        share = D(month - previous) / (node - previous)
        earlier = weight * self.factor(month) * (trend.ln() * (1 - share)).exp()
        log_level = (target / last).ln()
        for _ in range(60):
            first, second = earlier * (share * log_level).exp(), last * log_level.exp()
            change = ((first + second) / target).ln() * (first + second) / (share * first + second)
            log_level -= change
            if abs(change) < D('1e-56'):
                self.nodes.append((node, log_level.exp()))
                return
        raise SystemExit(f'{month_text(node)}: the solve does not settle')


def build(case, factors=None):
    """The curve, and the swaps in order of maturity with their tenors, nodes and levels read."""
    curve = IndexLevels(case['published'], factors or case['seasonal_factors'])
    swaps = []
    for swap in sorted(case['swaps'], key=lambda swap: swap['maturity']):
        start, maturity = (date.fromisoformat(swap[name]) for name in ('start', 'maturity'))
        months = tenor_months(start, maturity)
        start_level = sum(weight * curve.published_level(month)
                          for month, weight in months_read(start, case['observation']))
        growth = ((1 + D(swap['rate'])).ln() * months / 12).exp()
        reads = months_read(maturity, case['observation'])
        curve.add_node(reads, start_level * growth)
        swaps.append(swap | {'months': months, 'node': reads[-1][0], 'start_level': start_level,
                             'maturity_level': start_level * growth})
    return curve, swaps


def swap_terms(start, months, rate):
    first = date.fromisoformat(start)
    return {'start': start, 'maturity': months_after(first, months).isoformat(), 'rate': rate}


def case(name, reading, lag, start, published, tenors, rates=None, factors=None):
    rates = rates or RATES
    return {'id': name,
            'observation': {'lag_months': lag, 'reading': reading},
            'published': {month: LEVELS[month] for month in published},
            'seasonal_factors': factors,
            'swaps': [swap_terms(start, months, rates[months]) for months in tenors]}


def cases():
    autumn = ['2026-09', '2026-10', '2026-11']
    summer = ['2027-05', '2027-06', '2027-07']
    winter = ['2027-11', '2027-12', '2028-01']
    years = [12, 24, 36, 60, 120, 360]
    return [
        case('monthly_lag_3', 'Monthly', 3, '2026-12-17', autumn, years),
        case('monthly_lag_2', 'Monthly', 2, '2026-12-17', autumn[1:], [12, 24, 60, 120]),
        case('monthly_base_month_is_the_last_published', 'Monthly', 3, '2026-12-17', autumn[:1],
             [12, 24, 60]),
        case('monthly_with_an_unpublished_month', 'Monthly', 3, '2026-12-17',
             ['2026-09', '2026-11'], [12, 24]),
        case('interpolated_lag_3', 'Interpolated', 3, '2026-12-17', autumn, years),
        case('interpolated_lag_2', 'Interpolated', 2, '2026-12-17', autumn[1:], [12, 24, 60, 120]),
        case('interpolated_from_the_first_of_a_month', 'Interpolated', 3, '2027-02-01',
             ['2026-11', '2026-12'], [12, 24, 60]),
        # Six months on is Tuesday 29 February 2028, and eighteen 28 February 2029.
        case('interpolated_from_a_month_end', 'Interpolated', 3, '2027-08-31', summer,
             [6, 12, 18, 24, 60]),
        case('interpolated_from_a_leap_day', 'Interpolated', 3, '2028-02-29', winter,
             [12, 24, 48, 120]),
        case('monthly_from_a_leap_day', 'Monthly', 3, '2028-02-29', winter, [12, 24, 48]),
        # Twelve months on is a Saturday, and eighteen a Sunday.
        case('interpolated_to_a_weekend', 'Interpolated', 3, '2026-12-18', autumn, [12, 18, 24]),
        # Two months on reads November, published, and December. The nodes at 2 and 3 months, and
        # at 12 and 13, are adjacent.
        case('interpolated_short_and_adjacent', 'Interpolated', 3, '2026-12-17', autumn,
             [2, 3, 12, 13, 24]),
        case('monthly_seasonal', 'Monthly', 3, '2026-12-17', autumn, [12, 18, 24, 60],
             factors=SEASONAL_FACTORS),
        case('interpolated_seasonal', 'Interpolated', 3, '2026-12-17', autumn,
             [2, 12, 18, 24, 60], factors=SEASONAL_FACTORS),
        case('monthly_falling_prices', 'Monthly', 3, '2026-12-17', autumn, [12, 24, 36, 60],
             rates=FALLING_RATES),
        case('interpolated_falling_prices', 'Interpolated', 3, '2026-12-17', autumn,
             [12, 24, 36, 60], rates=FALLING_RATES),
    ]


def refusals():
    """Curves that are refused, and months that a curve above refuses."""
    autumn = ['2026-09', '2026-10', '2026-11']
    dated = case('dates_not_whole_months_apart', 'Monthly', 3, '2026-12-17', autumn, [12])
    dated['swaps'][0]['maturity'] = '2027-12-20'
    shared = case('two_swaps_with_one_node_month', 'Monthly', 3, '2026-12-17', autumn, [12])
    shared['swaps'].append(swap_terms('2026-12-18', 12, '0.0266'))
    curves = [
        (case('starts_after_the_last_published_level', 'Monthly', 3, '2027-03-17', autumn, [12]),
         'month_not_published'),
        (case('starts_on_a_month_without_its_second_level', 'Interpolated', 3, '2026-12-17',
              autumn[:1], [12]), 'month_not_published'),
        (case('starts_on_an_unpublished_month', 'Interpolated', 3, '2026-12-17',
              ['2026-09', '2026-11'], [12]), 'month_not_published'),
        (case('reads_only_published_months', 'Monthly', 3, '2026-12-17', autumn, [2]),
         'reads_only_published_months'),
        (case('leaves_no_positive_level', 'Interpolated', 3, '2026-12-02', autumn, [2],
              rates={2: '-0.2500'}), 'level_not_positive'),
        (case('leaves_no_positive_level_after_a_node', 'Interpolated', 3, '2026-12-02', autumn,
              [12, 13], rates={12: '0.0265', 13: '-0.0200'}), 'level_not_positive'),
        (shared, 'node_month_repeated'),
        (dated, 'not_whole_months'),
    ]
    months = [('monthly_lag_3', '2026-08', 'before_first_level'),
              ('monthly_lag_3', '2056-10', 'after_last_node'),
              ('monthly_with_an_unpublished_month', '2026-10', 'month_not_published')]
    return {'curves': [row | {'reason': reason} for row, reason in curves],
            'months': [{'case': name, 'month': month, 'reason': reason}
                       for name, month, reason in months]}


def close(ours, theirs, bound=EXACT):
    return abs(ours / theirs - 1) <= bound


def check_curve(row, curve, swaps):
    """What the curve must satisfy, by routes its solve does not use."""
    def expect(is_met, what):
        if not is_met:
            raise SystemExit(f"{row['id']}: {what}")

    for swap in swaps:
        start, maturity = (curve.read(date.fromisoformat(swap[name]), row['observation'])
                           for name in ('start', 'maturity'))
        expect(close((maturity / start) ** 12, (1 + D(swap['rate'])) ** swap['months']),
               f"the swap to {swap['maturity']} does not reprice")
    for month, level in row['published'].items():
        expect(curve.level(month_of(month)) == D(level), f'{month} is not its published level')
    nodes = {month for month, _ in curve.nodes}
    for month in range(curve.last_published + 1, max(nodes)):
        if month not in nodes:
            before, at, after = (curve.level(m) / curve.factor(m)
                                 for m in (month - 1, month, month + 1))
            expect(close(at * at, before * after), f'{month_text(month)} is off the trend')
    held = range(curve.last_published, max(nodes) + 1)
    factors = row['seasonal_factors'] or ['1'] * 12
    scaled, _ = build(row, [str(7 * D(factor)) for factor in factors])
    expect(all(close(curve.level(m), scaled.level(m)) for m in held),
           'scaling the factors moves the curve')
    if row['seasonal_factors'] and row['observation']['reading'] == 'Monthly':
        flat, _ = build(row, ['1'] * 12)
        expect(all(close(curve.level(m), flat.level(m)) for m in nodes),
               'the factors move a month a swap reads alone')


def months_shown(curve):
    """The first two years by month, then each node, its neighbours and the middle of each gap."""
    first, last = min(curve.published), curve.nodes[-1][0]
    shown = set(range(first, first + 27))
    for (start, _), (end, _) in zip(curve.nodes, curve.nodes[1:]):
        shown |= {end - 1, end, end + 1, (start + end) // 2}
    held = [m for m in shown if first <= m <= last]
    return sorted(m for m in held if m > curve.last_published or m in curve.published)


def dates_read(swaps, curve, observation):
    """Dates beside the swaps' own: a month's 1st, 2nd and last day, over a leap February too."""
    days = {date.fromisoformat(swap[name]) for swap in swaps for name in ('start', 'maturity')}
    for year, month in ((2027, 6), (2027, 7), (2028, 2)):
        days |= {date(year, month, d) for d in (1, 2, monthrange(year, month)[1])}
    held = set(curve.published) | set(range(curve.last_published + 1, curve.nodes[-1][0] + 1))
    return sorted(day for day in days
                  if all(month in held for month, _ in months_read(day, observation)))


def text(level):
    return f'{level:.30f}'


def evaluate(row):
    curve, swaps = build(row)
    check_curve(row, curve, swaps)
    return row | {
        'swaps': [{'start': swap['start'], 'maturity': swap['maturity'], 'rate': swap['rate'],
                   'months': swap['months'], 'node_month': month_text(swap['node']),
                   'start_level': text(swap['start_level']),
                   'maturity_level': text(swap['maturity_level'])} for swap in swaps],
        'last_published_month': month_text(curve.last_published),
        'levels': {month_text(m): text(curve.level(m)) for m in months_shown(curve)},
        'reference_levels': {day.isoformat(): text(curve.read(day, row['observation']))
                             for day in dates_read(swaps, curve, row['observation'])}}


def check_refusals(refused):
    built = {row['id']: row for row in cases()}

    def reason(action):
        try:
            action()
        except Refused as refusal:
            return str(refusal)
        return None

    for row in refused['curves']:
        if reason(lambda: build(row)) != row['reason']:
            raise SystemExit(f"{row['id']}: not refused as {row['reason']}")
    for row in refused['months']:
        curve, _ = build(built[row['case']])
        if reason(lambda: curve.level(month_of(row['month']))) != row['reason']:
            raise SystemExit(f"{row['case']} at {row['month']}: not refused as {row['reason']}")


def quantlib(row):
    """QuantLib's readings of the published levels, and of a curve through its own helpers."""
    import QuantLib as ql
    if ql.__version__ != QUANTLIB_VERSION:
        raise SystemExit(f'QuantLib {QUANTLIB_VERSION} is needed, not {ql.__version__}')

    def q(day):
        return ql.Date(day.day, day.month, day.year)

    def first_day(month):
        return ql.Date(1, month % 12 + 1, month // 12)

    observation = row['observation']
    reading = {'Monthly': ql.CPI.Flat, 'Interpolated': ql.CPI.Linear}[observation['reading']]
    lag = ql.Period(observation['lag_months'], ql.Months)
    start = date.fromisoformat(row['swaps'][0]['start'])
    # The swap helper starts its swap on the evaluation date.
    ql.Settings.instance().evaluationDate = q(start)
    published = {month_of(month): float(level) for month, level in row['published'].items()}
    last = max(published)
    # QuantLib forecasts a month after the last one its availability lag says is out.
    available = ql.Period(start.year * 12 + start.month - 1 - last, ql.Months)
    handle = ql.RelinkableZeroInflationTermStructureHandle()
    index = ql.ZeroInflationIndex(row['id'], ql.CustomRegion('Made up', 'MU'), False, ql.Monthly,
                                  available, ql.USDCurrency(), handle)
    index.clearFixings()
    for month, level in published.items():
        index.addFixing(first_day(month), level)
    # Whole months over 12 between two dates on one day of the month, or both at a month's end.
    day_count = ql.SimpleDayCounter()
    helpers, maturities = [], []
    for swap in row['swaps']:
        maturity = q(start) + ql.Period(swap['months'], ql.Months)
        years = tenor = swap['months'] / 12
        if observation['reading'] == 'Interpolated':
            years = day_count.yearFraction(q(start) - lag, maturity - lag)
        rate = (1 + float(swap['rate'])) ** (tenor / years) - 1
        maturities.append(maturity)
        helpers.append(ql.ZeroCouponInflationSwapHelper(
            ql.QuoteHandle(ql.SimpleQuote(rate)), lag, maturity, ql.NullCalendar(),
            ql.Unadjusted, day_count, index, reading))
    curve = ql.PiecewiseZeroInflation(q(start), first_day(last), ql.Monthly, day_count, helpers,
                                      None, 1e-14)
    handle.linkTo(curve)
    return [{'maturity': maturity.ISO(), 'node_month': helper.latestDate().ISO()[:7],
             'start_level': repr(ql.CPI.laggedFixing(index, q(start), lag, reading)),
             'maturity_level': repr(ql.CPI.laggedFixing(index, maturity, lag, reading))}
            for maturity, helper in zip(maturities, helpers)]


def document(rows, refused, compared):
    return {'schema_version': 1,
            'provenance': 'Evaluated by tests/scripts/inflation_curve_reference.py from made-up '
                          'levels and rates; no library import or output.',
            'cases': rows, 'refusals': refused,
            'quantlib': {'version': QUANTLIB_VERSION,
                         'bounds': {name: str(bound) for name, bound in QUANTLIB_BOUND.items()},
                         'cases': compared}}


def is_compared(row):
    return row['seasonal_factors'] is None


def compare(rows, compared):
    if set(compared) != {row['id'] for row in rows if is_compared(row)}:
        raise SystemExit('QuantLib values are missing; run quantlib')
    worst = {name: D(0) for name in QUANTLIB_BOUND}
    for row in filter(is_compared, rows):
        for ours, theirs in zip(row['swaps'], compared[row['id']], strict=True):
            for name in ('maturity', 'node_month'):
                if theirs[name] != ours[name]:
                    raise SystemExit(f"{row['id']}: QuantLib's {name} is {theirs[name]}")
            for name, bound in QUANTLIB_BOUND.items():
                gap = abs(D(theirs[name]) / D(ours[name]) - 1)
                if gap > bound:
                    raise SystemExit(f"{row['id']}: {name} differs from QuantLib by {gap:.1E}")
                worst[name] = max(worst[name], gap)
    return worst


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument('mode', choices=('write', 'quantlib', 'check'))
    mode = parser.parse_args().mode
    rows, refused = [evaluate(row) for row in cases()], refusals()
    check_refusals(refused)
    stored = json.loads(TARGET.read_text()) if TARGET.exists() else {}
    compared = {row['id']: quantlib(row) for row in rows if is_compared(row)} \
        if mode == 'quantlib' else stored.get('quantlib', {}).get('cases', {})
    if mode == 'check':
        if stored != document(rows, refused, compared):
            raise SystemExit('the fixture is not the script\'s; run quantlib to regenerate')
    else:
        TARGET.write_text(json.dumps(document(rows, refused, compared), indent=1) + '\n')
    if mode != 'write':
        worst = compare(rows, compared)
        print(f'{len(compared)} of {len(rows)} cases agree with QuantLib {QUANTLIB_VERSION}: '
              + ', '.join(f'{name} to {gap:.1E}' for name, gap in worst.items())
              + f"; {len(refused['curves']) + len(refused['months'])} refusals")


if __name__ == '__main__':
    main()
