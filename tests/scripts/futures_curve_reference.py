#!/usr/bin/env python3
"""Independent SOFR curves from three-month and one-month futures, with and without swaps.

Every rate, price and convexity is made up: the cases show how a contract fixes a curve, not a
market.

A contract is named by the month its window starts in, which for SR3 is not the rule's "delivery
month", where it ends. It settles on the overnight rates of that window, which includes its first
day and excludes its last:
- a three-month contract (SR3) runs from the third Wednesday of its month to the third Wednesday
  three months later, and compounds: R = [prod (1 + r_i d_i / 360) - 1] * 360 / D;
- a one-month contract (SR1) runs over its calendar month, and averages: R = sum r_i d_i / D.
D is the window's calendar days, and d_i how many of them rate i stands for. A day that is not a
business day takes the rate of the last business day before it. So the last rate stands only for
its days inside the window, and a window that starts on a holiday or at a weekend starts with the
rate of the business day before it. These are rules 46003.A and 46103.A of CME's rulebook, as
certified in 2018 (Submission 18-069,
https://www.cftc.gov/filings/ptc/ptc041918cmedcm002.pdf). For a three-month window that starts on a
holiday that is a reading: the rule's words give the day the rate before it, but its formula counts
only the business days inside the window. In these years only June 2030's starts on one, and only
March 2030's ends on one. A settlement price is rounded, and reads each rate as first published. A
curve does neither.

A price is 100 less the futures rate in percent. The contract's convexity is how far its futures
rate is above the forward, so the curve's own R is the futures rate less the convexity. It is taken
off whole, however much of the window is published.

A rate falls due at 12:00 UTC on the next business day. At a case's instant each rate of the
window is one of:
- published, where it is held;
- carried, where it is from before the curve starts and not held: the latest rate held before it
  stands in, which may be from before the window. The rate is awaited until it is due, and late
  after. A late one is carried until the next day's rate falls due, and then refuses the curve;
- projected otherwise, the curve's simple ACT/360 forward from its day to the next business day.

The curve starts on the instant's UTC date and is dated and interpolated as in
curve_swap_periods_reference.py. A contract's node is where its last rate ends, a day or more after
a window that ends on a holiday or at a weekend. An overnight swap starts two business days on; one
of a week pays a single coupon. A least-squares fit with a node for each instrument has the same
zero rates.

`write` evaluates the cases with Python Decimal at 60 digits and no library. It reprices each
contract by another route: the rule read a calendar day at a time. `quantlib` adds QuantLib 1.40:
- its SOFR calendar has the same business days;
- its futures rate for each contract on these curves is the contract's quote. The exception is a
  three-month window with a holiday at an edge: QuantLib compounds a projected window as the curve
  grows between its two dates, whatever rate the rule gives the holiday. It is compared with that
  growth, which is 0.0003 bp from the quote;
- its own rate helpers bootstrap the same zero rates, as far as the first window that ends on a
  holiday or at a weekend. QuantLib puts that contract's node at the window's end, before its last
  rate ends, so the next instrument moves that rate and takes the contract off its quote.
A carried rate is given to QuantLib as a published one, so it checks the arithmetic there. Nothing
but this script checks which rate is carried, or until when.
`check` recomputes the first and compares the second, and needs no QuantLib.
"""
import argparse
from datetime import date, datetime, time, timedelta
from decimal import Decimal as D
from itertools import groupby, takewhile
import json
from pathlib import Path

import cross_currency_reference as xccy
import curve_swap_periods_reference as swaps

ROOT = Path(__file__).resolve().parents[2]
TARGET = ROOT / 'tests/fixtures/curves/futures-curves.json'

CALENDAR = ('USNY',)
DAY = timedelta(1)
# UTC, on the next business day.
PUBLICATION = time(12)
# How closely the two routes to a futures rate must agree.
EXACT = D('1e-38')
# How far QuantLib's futures rates, in double precision, are from these.
QUANTLIB_RATE_BOUND = D('5e-14')

PUBLISHED = {
    '2026-09-16': '0.0361', '2026-09-17': '0.0360', '2026-09-18': '0.0362', '2026-09-21': '0.0361',
    '2026-09-22': '0.0359', '2026-09-23': '0.0360', '2026-09-24': '0.0363', '2026-09-25': '0.0364',
    '2026-09-28': '0.0365', '2026-09-29': '0.0366', '2026-09-30': '0.0374', '2026-10-01': '0.0368',
    '2026-10-02': '0.0363', '2026-10-05': '0.0361', '2026-10-06': '0.0364', '2026-10-07': '0.0362',
    '2026-10-08': '0.0360', '2026-12-14': '0.0357', '2026-12-15': '0.0364', '2026-12-16': '0.0360',
}
# By contract month: a price, and a convexity that grows with the time to the window.
QUARTERS = {
    '2026-09': ('96.3775', '0.000010'), '2026-12': ('96.4600', '0.000013'),
    '2027-03': ('96.5350', '0.000020'), '2027-06': ('96.6050', '0.000035'),
    '2027-09': ('96.6800', '0.000056'), '2027-12': ('96.6800', '0.000082'),
    '2028-03': ('96.6500', '0.000115'), '2028-06': ('96.6200', '0.000152'),
    '2028-09': ('96.5900', '0.000195'), '2028-12': ('96.5600', '0.000243'),
    '2029-03': ('96.5300', '0.000296'), '2029-06': ('96.5000', '0.000354'),
    '2029-09': ('96.4700', '0.000417'), '2029-12': ('96.4400', '0.000485'),
    '2030-03': ('96.4100', '0.000558'), '2030-06': ('96.3800', '0.000636'),
    '2030-09': ('96.3500', '0.000718'), '2030-12': ('96.3200', '0.000806'),
    '2031-03': ('96.2900', '0.000898'), '2031-06': ('96.2600', '0.000995'),
}
MONTHS = {
    '2026-10': ('96.3750', '0'), '2026-11': ('96.3950', '0.000002'),
    '2026-12': ('96.4200', '0.000004'), '2027-01': ('96.4450', '0.000007'),
    '2027-02': ('96.4700', '0.000010'), '2027-03': ('96.4950', '0.000014'),
}
SWAPS = {'1W': '0.0363', '2Y': '0.0345', '5Y': '0.0352'}


def is_business_day(day):
    return xccy.is_business_day(day, CALENDAR)


def next_business_day(day):
    return xccy.add_business_days(day, 1, CALENDAR)


def business_day_on_or_before(day):
    while not is_business_day(day):
        day -= DAY
    return day


class Refused(Exception):
    """A curve with no rate for a day, and the day."""


class Market:
    """What is known at a case's instant."""

    def __init__(self, known_at, late):
        self.known_at = datetime.fromisoformat(known_at)
        self.reference = self.known_at.date()
        rates = {date.fromisoformat(day): D(rate) for day, rate in PUBLISHED.items()
                 if day not in late}
        self.held = {day: rate for day, rate in rates.items() if self.is_due(day)}

    def is_due(self, day):
        return datetime.combine(next_business_day(day), PUBLICATION) <= self.known_at

    def is_carried(self, day):
        return day < self.reference and day not in self.held

    def carried_from(self, day):
        if self.is_due(next_business_day(day)):
            raise Refused(str(day))
        return max(held for held in self.held if held < day)

    def known_rate(self, day):
        """The rate of a day before the curve starts, held or carried."""
        return self.held[self.carried_from(day) if self.is_carried(day) else day]

    def rate(self, curve, day):
        """The rate of a business day, known or projected on `curve`."""
        if day < self.reference:
            return self.known_rate(day)
        following = next_business_day(day)
        return curve.growth(day, following) / swaps.act_360(day, following)


class Contract:
    """A contract's window and, on a curve, its quote."""

    def __init__(self, symbol, month, price=None, convexity=None):
        self.symbol, self.month, self.price, self.convexity = symbol, month, price, convexity
        first = date.fromisoformat(f'{month}-01')
        if symbol == 'SR3':
            last = xccy.add_months(first, 3)
            self.start, self.end = (xccy.nth_weekday(day.year, day.month, 2, 3)
                                    for day in (first, last))
        else:
            self.start, self.end = first, xccy.add_months(first, 1)
        self.length = (self.end - self.start).days
        self.days = self.days_by_rate()
        self.node = next_business_day(max(self.days))

    def __str__(self):
        return f'{self.symbol} {self.month}'

    def days_by_rate(self):
        """The business day of each rate of the window, and the days it stands for there."""
        days, day = {}, self.start
        while day < self.end:
            observed = business_day_on_or_before(day)
            until = min(next_business_day(observed), self.end)
            days[observed] = (until - day).days
            day = until
        return days

    @property
    def is_between_business_days(self):
        return is_business_day(self.start) and is_business_day(self.end)

    @property
    def futures_rate(self):
        return (100 - D(self.price)) / 100

    def settle(self, rates_and_days):
        """The window's compounded or mean rate."""
        if self.symbol == 'SR1':
            return sum(rate * days for rate, days in rates_and_days) / self.length
        growth = D(1)
        for rate, days in rates_and_days:
            growth *= 1 + rate * days / 360
        return (growth - 1) * 360 / self.length

    def fit(self, curve, market):
        forward = self.futures_rate - D(self.convexity)
        curve.fit(self.node, lambda: self.settle(
            [(market.rate(curve, observed), days) for observed, days in self.days.items()])
            - forward)

    def days_by_standing(self, market):
        days = dict.fromkeys(('published', 'carried', 'projected'), 0)
        for observed, count in self.days.items():
            days['projected' if observed >= market.reference
                 else 'carried' if market.is_carried(observed) else 'published'] += count
        return days

    def row(self):
        return {'contract': self.symbol, 'month': self.month, 'start': str(self.start),
                'end': str(self.end), 'price': self.price, 'convexity': self.convexity,
                'date': str(self.node)}


class Swap:
    """An overnight swap of a week or of whole years from spot."""

    def __init__(self, tenor, reference):
        self.tenor, self.rate = tenor, SWAPS[tenor]
        market = swaps.Market({'reference_date': str(reference), 'calendar': 'USNY',
                               'end_of_month': False})
        if tenor == '1W':
            week = xccy.modified_following(market.spot + 7 * DAY, CALENDAR)
            self.years = [(market.spot, week)]
        else:
            self.years = market.periods(market.swap(tenor), 12)
        self.node = self.years[-1][1]

    def fit(self, curve, _market):
        swaps.fit_overnight_swap(curve, self.years, self.rate)

    def row(self):
        return {'swap': self.tenor, 'rate': self.rate, 'date': str(self.node)}


def quarters(*months, has_convexity=True):
    return [Contract('SR3', month, QUARTERS[month][0], QUARTERS[month][1] if has_convexity else '0')
            for month in months]


def months(*named):
    return [Contract('SR1', month, *MONTHS[month]) for month in named]


def case(name, known_at, instruments, late=()):
    """The curve at `known_at` on contracts and swap tenors, without the rates of `late`."""
    market = Market(known_at, late)
    return {'id': name, 'known_at': f'{known_at}:00Z', 'market': market,
            'instruments': [Swap(i, market.reference) if isinstance(i, str) else i
                            for i in instruments]}


def contracts_of(row):
    return [i for i in row['instruments'] if isinstance(i, Contract)]


def cases():
    year = '2026-09', '2026-12', '2027-03', '2027-06'
    half = '2026-10', '2026-11', '2026-12', '2027-01', '2027-02', '2027-03'
    return [
        case('quarters_with_no_convexity', '2026-10-07T14:00',
             quarters(*year, has_convexity=False)),
        case('quarters_with_convexity', '2026-10-07T14:00', quarters(*year)),
        case('five_years_of_quarters', '2026-10-07T14:00', quarters(*QUARTERS)),
        case('a_weekday_morning', '2026-10-07T10:00', quarters(*year)),
        case('a_late_rate', '2026-10-07T14:00', quarters(*year), late=['2026-10-06']),
        # The day before's rate is awaited, and the one before that still late.
        case('a_late_rate_and_an_awaited_one', '2026-10-08T10:00', quarters(*year),
             late=['2026-10-06']),
        # Friday's rate stands for three days.
        case('a_monday_morning', '2026-10-05T10:00', quarters(*year)),
        # Friday's rate stands for four, to Tuesday, and the curve starts on the second of them.
        case('a_saturday_before_a_holiday', '2026-10-10T10:00', quarters(*year)),
        case('the_day_a_contract_starts', '2026-12-16T10:00', quarters(*year[1:])),
        # The rate carried is from the day before the window.
        case('the_morning_after_a_contract_starts', '2026-12-17T10:00', quarters(*year[1:])),
        # The windows meet on a Sunday, on New Year's Day and on business days.
        case('months', '2026-10-07T14:00', months(*half)),
        case('months_on_a_monday_morning', '2026-10-05T10:00', months(*half)),
        case('months_beside_quarters', '2026-10-07T14:00',
             months(*half[:2]) + quarters(*year[:3])),
        case('a_week_then_quarters_then_swaps', '2026-10-07T14:00',
             ['1W', *quarters(*year), '2Y', '5Y']),
        # Eight days before its window ends, the September contract has given way to the week.
        case('a_week_in_place_of_the_front_contract', '2026-12-08T14:00',
             ['1W', *quarters(*year[1:]), '2Y', '5Y']),
    ]


def refusals():
    """Curves refused for a late rate once the next day's is due, whether or not that is held."""
    return [case(name, '2026-10-08T14:00', quarters('2026-09', '2026-12'), late=late)
            for name, late in (('a_rate_late_after_the_next_is_held', ['2026-10-06']),
                               ('two_late_rates', ['2026-10-06', '2026-10-07']))]


def windows():
    """Windows that start or end on a holiday or at a weekend."""
    return [Contract('SR3', '2030-03'), Contract('SR3', '2030-06'), Contract('SR1', '2026-11'),
            Contract('SR1', '2026-12'), Contract('SR1', '2027-01')]


def build(row):
    curve = swaps.Curve(row['market'].reference)
    for instrument in row['instruments']:
        instrument.fit(curve, row['market'])
    return curve


def grown_rate(contract, curve):
    """The futures rate of a window that compounds as the curve grows between its two dates."""
    return curve.growth(contract.start, contract.end) * 360 / contract.length \
        + D(contract.convexity)


def check_contract(contract, market, curve):
    """The contract reprices with the rule read a calendar day at a time, and a compounded window
    between business days, all projected, grows as its curve does."""
    days = [contract.start + n * DAY for n in range(contract.length)]
    observed = [business_day_on_or_before(day) for day in days]
    if contract.symbol == 'SR1':
        settled = sum(market.rate(curve, day) for day in observed) / len(days)
    else:
        growth = D(1)
        for day, stood_for in groupby(observed):
            growth *= 1 + market.rate(curve, day) * len(list(stood_for)) / 360
        settled = (growth - 1) * 360 / len(days)
    routes = [settled + D(contract.convexity)]
    if contract.symbol == 'SR3' and contract.is_between_business_days \
            and contract.start >= market.reference:
        routes.append(grown_rate(contract, curve))
    if any(abs(rate - contract.futures_rate) > EXACT for rate in routes):
        raise SystemExit(f'{contract} does not reprice')


def rates_observed(row):
    """The days before the curve starts whose rates its contracts settle on."""
    return sorted({day for contract in contracts_of(row) for day in contract.days
                   if day < row['market'].reference})


def published_row(days):
    return {str(day): PUBLISHED[str(day)] for day in sorted(days)}


def evaluate(row):
    market, curve = row['market'], build(row)
    for contract in contracts_of(row):
        check_contract(contract, market, curve)
    observed = rates_observed(row)
    carried = {day: market.carried_from(day) for day in observed if market.is_carried(day)}
    nodes = []
    for instrument, (_, zero) in zip(row['instruments'], curve.nodes, strict=True):
        node = instrument.row() | {'zero_rate': f'{zero:.20f}'}
        if isinstance(instrument, Contract):
            node['days'] = instrument.days_by_standing(market)
            if not is_priced_alike_in_quantlib(instrument):
                node['grown_futures_rate'] = f'{grown_rate(instrument, curve):.20f}'
        nodes.append(node)
    return {'id': row['id'], 'known_at': row['known_at'],
            'reference_date': str(market.reference),
            'published': published_row(set(observed) - set(carried) | set(carried.values())),
            'carried': {str(day): {'from': str(source), 'is_late': market.is_due(day)}
                        for day, source in carried.items()},
            'nodes': nodes}


def evaluate_refusal(row):
    market = row['market']
    try:
        build(row)
    except Refused as refused:
        return {'id': row['id'], 'known_at': row['known_at'],
                'reference_date': str(market.reference),
                'published': published_row(day for day in rates_observed(row)
                                           if day in market.held),
                'missing': str(refused),
                'nodes': [instrument.row() for instrument in row['instruments']]}
    raise SystemExit(f"{row['id']} is not refused")


def window_row(contract):
    return {'contract': contract.symbol, 'month': contract.month, 'start': str(contract.start),
            'end': str(contract.end), 'node': str(contract.node),
            'days': {str(observed): days for observed, days in contract.days.items()}}


def is_priced_alike_in_quantlib(contract):
    return contract.symbol == 'SR1' or contract.is_between_business_days


def instruments_quantlib_fits(case):
    """Those before the first contract that QuantLib's helper places or prices differently."""
    return list(takewhile(
        lambda i: isinstance(i, Swap) or i.node == i.end and is_priced_alike_in_quantlib(i),
        case['instruments']))


class QuantLibCurves(swaps.QuantLibCurves):
    """A case's curve through QuantLib's own SOFR calendar, contracts and rate helpers."""

    def __init__(self, row):
        self.case, self.known = row, row['market']
        super().__init__({'reference_date': str(self.known.reference), 'calendar': 'USNY',
                          'end_of_month': False})
        self.calendar = self.ql.UnitedStates(self.ql.UnitedStates.SOFR)

    def check_business_days(self):
        day = date.fromisoformat(min(PUBLISHED))
        while day <= Contract('SR3', max(QUARTERS)).node:
            if is_business_day(day) != self.calendar.isBusinessDay(self.date(day)):
                raise SystemExit(f'{day} is a business day on one calendar only')
            day += DAY

    def index(self, curve=None):
        """The overnight index, with each rate known before the curve starts."""
        ql = self.ql
        curve = ql.YieldTermStructureHandle(curve) if curve else ql.YieldTermStructureHandle()
        index = ql.OvernightIndex('SOFR', 0, ql.USDCurrency(), self.calendar, ql.Actual360(), curve)
        for day in {day for contract in contracts_of(self.case) for day in contract.days
                    if day < self.known.reference}:
            index.addFixing(self.date(day), float(self.known.known_rate(day)), True)
        return index

    def contract_terms(self, contract):
        averaging = self.ql.RateAveraging
        return (self.date(contract.start), self.date(contract.end),
                self.handle(contract.convexity),
                averaging.Compound if contract.symbol == 'SR3' else averaging.Simple)

    def zero_rates(self):
        """The zero rates of QuantLib's helpers, for the instruments it fits."""
        ql, index, helpers = self.ql, self.index(), []
        for instrument in instruments_quantlib_fits(self.case):
            if isinstance(instrument, Swap):
                helpers.append(ql.OISRateHelper(
                    2, ql.Period(instrument.tenor), self.handle(instrument.rate), index,
                    paymentConvention=ql.ModifiedFollowing, endOfMonth=False))
            else:
                start, end, convexity, averaging = self.contract_terms(instrument)
                helpers.append(ql.OvernightIndexFutureRateHelper(
                    self.handle(instrument.price), start, end, index, convexity, averaging))
        return swaps.quantlib_zeros(self.bootstrap(helpers)) if helpers else []

    def futures_rates(self, nodes):
        """QuantLib's futures rate for each contract on this script's curve."""
        ql = self.ql
        zeros = [float(node['zero_rate']) for node in nodes]
        curve = ql.ZeroCurve(
            [self.reference] + [self.date(i.node) for i in self.case['instruments']],
            [zeros[0]] + zeros, ql.Actual365Fixed())
        index, rates = self.index(curve), {}
        for contract in contracts_of(self.case):
            start, end, convexity, averaging = self.contract_terms(contract)
            future = ql.OvernightIndexFuture(index, start, end, convexity, averaging)
            rates[str(contract)] = repr(1 - future.NPV() / 100)
        return rates


def quantlib(row, evaluated):
    curves = QuantLibCurves(row)
    curves.check_business_days()
    return {'zero_rates': curves.zero_rates(),
            'futures_rates': curves.futures_rates(evaluated['nodes'])}


def compare(rows, compared):
    """The number of zero rates and of futures rates compared, and the widest gap in each."""
    if set(compared) != {row['id'] for row in rows}:
        raise SystemExit('the QuantLib cases are not the script\'s')
    zero_gaps, rate_gaps = [], []
    for case, row in zip(cases(), rows, strict=True):
        theirs = compared[row['id']]
        fitted = row['nodes'][:len(instruments_quantlib_fits(case))]
        if len(theirs['zero_rates']) != len(fitted):
            raise SystemExit(f"{row['id']} has {len(theirs['zero_rates'])} of QuantLib's "
                             f'{len(fitted)} zero rates')
        zero_gaps += [abs(D(ours['zero_rate']) - D(zero))
                      for ours, zero in zip(fitted, theirs['zero_rates'], strict=True)]
        for node in row['nodes']:
            if 'contract' in node:
                expected = node.get('grown_futures_rate', 1 - D(node['price']) / 100)
                rate = theirs['futures_rates'][f"{node['contract']} {node['month']}"]
                rate_gaps.append(abs(D(rate) - D(expected)))
    if max(zero_gaps) > swaps.QUANTLIB_BOUND or max(rate_gaps) > QUANTLIB_RATE_BOUND:
        raise SystemExit(f'zero rates are {max(zero_gaps):.1E} from QuantLib, and futures rates '
                         f'{max(rate_gaps):.1E}')
    return len(zero_gaps), max(zero_gaps), len(rate_gaps), max(rate_gaps)


def document(rows, compared):
    return {'provenance': 'Evaluated by tests/scripts/futures_curve_reference.py from made-up '
                          'rates, prices and convexities; no library import or output.',
            'cases': rows, 'refusals': [evaluate_refusal(row) for row in refusals()],
            'windows': [window_row(contract) for contract in windows()],
            'quantlib': {'version': swaps.QUANTLIB_VERSION, 'cases': compared}}


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument('mode', choices=('write', 'quantlib', 'check'))
    mode = parser.parse_args().mode
    rows = [evaluate(row) for row in cases()]
    stored = json.loads(TARGET.read_text()) if TARGET.exists() else {}
    compared = {row['id']: quantlib(row, evaluated)
                for row, evaluated in zip(cases(), rows, strict=True)} \
        if mode == 'quantlib' else stored.get('quantlib', {}).get('cases', {})
    if mode == 'check':
        if stored != document(rows, compared):
            raise SystemExit('the fixture is not the script\'s; run quantlib to regenerate')
    else:
        TARGET.write_text(json.dumps(document(rows, compared), indent=1) + '\n')
    if mode != 'write':
        zeros, zero_gap, rates, rate_gap = compare(rows, compared)
        print(f'{len(rows)} curves and QuantLib {swaps.QUANTLIB_VERSION}: {zeros} of '
              f"{sum(len(row['nodes']) for row in rows)} zero rates bootstrapped there agree to "
              f'{zero_gap:.1E}, and {rates} futures rates to {rate_gap:.1E}')


if __name__ == '__main__':
    main()
