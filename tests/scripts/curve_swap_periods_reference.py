#!/usr/bin/env python3
"""Independent zero curves from swaps whose tenors end on weekends, holidays and month ends.

Every rate is made up: the cases show how a swap's periods are dated, not a market.

A swap of a tenor starts at spot, or a forward period after it, adjusted to a business day. Its end
is the tenor after its start, or that month's last day where it has no such day. On a leg with the
end-of-month rule, a start on a month's last day ends on one too. That end is not adjusted: the
periods roll back from it, each a whole number of months from it, and only then is each date
adjusted, Modified Following. With the rule, and only from a month-end start, each date rolled back
is its month's last day. So a tenor that is a whole number of periods has only whole periods,
unless it ends in a month without its start's day and does not keep to month ends.

Rolling back from the adjusted end instead starts the swap with a period of a few days wherever
the tenor ends on a weekend or a holiday. So does keeping to month ends from a start inside its
month, where the end happens to be a month's last day.

Each curve holds a continuously compounded zero rate at each of its instruments' last dates,
ACT/365F from the reference date, linear between them and flat before the first:
- an overnight swap's annual coupons, both legs ACT/360, are discounted and projected on the curve;
- a 3M curve has a deposit, a 3x6 FRA and swaps of semi-annual 30/360 against quarterly ACT/360,
  discounted on the overnight curve.
Each instrument, in date order, fixes the zero rate at its own last date.

`write` evaluates the cases with Python Decimal at 60 digits and no library. `quantlib` adds
QuantLib 1.40: the periods its own schedules give on its own calendars, and the same curves
bootstrapped through its own rate helpers. Its overnight helper keeps to month ends only from
a month-end start. Its swap helper takes that as a flag, which is set from the start. `check`
recomputes the first and compares the second, and needs no QuantLib.
"""
import argparse
from datetime import date, timedelta
from decimal import Decimal as D
import json
from pathlib import Path

import cross_currency_reference as xccy

ROOT = Path(__file__).resolve().parents[2]
TARGET = ROOT / 'crates/convex-engine/tests/fixtures/curve-swap-periods.json'

QUANTLIB_VERSION = '1.40'
# How far QuantLib's zero rates, solved in double precision, are from these.
QUANTLIB_BOUND = D('1e-14')
SOLVED = D('1e-40')
YEARS = range(2026, 2035)

OVERNIGHT = {'USNY': {'1Y': '0.034', '2Y': '0.0345', '5Y': '0.0355'},
             'EUR': {'1Y': '0.02', '2Y': '0.02', '5Y': '0.02'}}
TERM = {'18M': '0.0368', '2Y': '0.037', '3M2Y': '0.0372', '5Y': '0.038'}
DEPOSIT, FRA = '0.036', '0.0365'
# A forward swap's start after spot, and its tenor.
FORWARD_STARTS = {'3M2Y': ('3M', '2Y')}


def sifma_holidays(year):
    """The Federal Reserve's holidays and Good Friday. A Saturday Juneteenth, Independence Day or
    Christmas closes the Friday before."""
    moved = {day - timedelta(1) for day in xccy.us_holidays(year)
             if day.weekday() == 5 and day.month in (6, 7, 12)}
    return xccy.us_holidays(year) | moved | {xccy.easter(year) - timedelta(2)}


# Beside the shared TARGET holidays, 'EUR'.
xccy.HOLIDAYS['USNY'] = {day for year in YEARS for day in sifma_holidays(year)}


def case(name, reference_date, term=('2Y', '5Y'), calendar='USNY', end_of_month=False):
    return {'id': name, 'reference_date': reference_date, 'calendar': calendar,
            'end_of_month': end_of_month, 'term_swaps': list(term)}


def cases():
    return [
        case('two_years_end_on_columbus_day', '2026-10-07'),
        case('one_year_ends_on_a_friday_and_two_on_a_sunday', '2026-12-15'),
        case('two_years_end_on_a_sunday', '2027-01-26'),
        # Rolled back from the adjusted end, 31 January 2028, the overnight year has a first period
        # from 29 January 2027 to Sunday the 31st, which adjusts back to the 29th.
        case('one_year_ends_on_a_saturday_by_a_month_end', '2027-01-27'),
        case('one_year_ends_on_a_saturday', '2027-02-10'),
        case('a_year_ends_on_good_friday', '2026-03-24', term=(), calendar='EUR'),
        # Periods from 30 April end on 31 July, not on the 30th.
        case('a_month_end_start_keeps_to_month_ends', '2029-04-26', end_of_month=True),
        case('eighteen_months_from_30_march_end_on_30_september', '2027-03-25',
             term=('18M', '5Y'), end_of_month=True),
        case('a_forward_start', '2026-10-07', term=('3M2Y', '5Y')),
    ]


def months(tenor):
    return int(tenor[:-1]) * {'M': 1, 'Y': 12}[tenor[-1]]


def thirty_360(start, end):
    first = min(start.day, 30)
    last = 30 if end.day == 31 and first == 30 else end.day
    return D(360 * (end.year - start.year) + 30 * (end.month - start.month) + last - first) / 360


def act_360(start, end):
    return xccy.year_fraction('ACT/360', start, end)


class Market:
    """One case's dates."""

    def __init__(self, row):
        self.reference = date.fromisoformat(row['reference_date'])
        self.calendar = (row['calendar'],)
        self.has_month_end_rule = row['end_of_month']
        self.spot = xccy.spot_date(self.reference, self.calendar)

    def after(self, start, tenor):
        return xccy.modified_following(xccy.add_months(start, months(tenor)), self.calendar)

    def swap(self, tenor):
        """A swap's start, its unadjusted end and whether it keeps to month ends."""
        start = self.spot
        if tenor in FORWARD_STARTS:
            forward, tenor = FORWARD_STARTS[tenor]
            start = self.after(start, forward)
        end = xccy.add_months(start, months(tenor))
        keeps = self.has_month_end_rule and xccy.is_month_end(start)
        return start, xccy.month_end(end) if keeps else end, keeps

    def periods(self, swap, step):
        start, end, keeps = swap
        return xccy.roll_back(start, end, step, self.calendar, keeps)


class Curve:
    def __init__(self, reference):
        self.reference, self.nodes = reference, []

    def discount(self, day):
        t = D((day - self.reference).days) / 365
        (t0, z0), *rest = self.nodes
        zero = z0
        for t1, z1 in rest:
            if t > t0:
                zero = z0 + (z1 - z0) * (min(t, t1) - t0) / (t1 - t0)
            t0, z0 = t1, z1
        return (-zero * t).exp()

    def growth(self, start, end):
        return self.discount(start) / self.discount(end) - 1

    def fit(self, day, excess):
        """Add the node at `day` where `excess` of the curve is nothing, by secants."""
        t = D((day - self.reference).days) / 365
        self.nodes.append(None)

        def at(zero):
            self.nodes[-1] = (t, zero)
            return excess()

        low, high = D('0.03'), D('0.04')
        below, above = at(low), at(high)
        while abs(high - low) > SOLVED and above != below:
            low, high, below = high, high - above * (high - low) / (above - below), above
            above = at(high)

    def row(self, curve_id, swaps):
        return {'id': curve_id, 'swaps': swaps,
                'zero_rates': [f'{zero:.20f}' for _, zero in self.nodes]}


def swap_row(tenor, swap, periods):
    return {'tenor': tenor, 'end': str(swap[1]),
            'accrual_dates': [str(periods[0][0])] + [str(end) for _, end in periods]}


def annuity(discount, periods, fraction):
    return sum(fraction(*period) * discount.discount(period[1]) for period in periods)


def floating_leg(discount, projection, periods, published=None):
    """The value of a leg paying ACT/360 what `projection` accrues over each of `periods`, or
    the rate `published` over the first."""
    (start, end), *rest = periods
    first = projection.growth(start, end) if published is None \
        else D(published) * act_360(start, end)
    return first * discount.discount(end) + sum(
        projection.growth(start, end) * discount.discount(end) for start, end in rest)


def fit_overnight_swap(curve, years, rate):
    """Add the node of an overnight swap at `rate`, whose coupons accrue over each of `years`."""
    start, end = years[0][0], years[-1][1]
    curve.fit(end, lambda: curve.discount(start) - curve.discount(end)
              - D(rate) * annuity(curve, years, act_360))


def fit_overnight(market, swaps):
    """The overnight curve of `swaps`, and their periods."""
    curve, rows = Curve(market.reference), []
    for tenor, rate in swaps.items():
        swap = market.swap(tenor)
        years = market.periods(swap, 12)
        fit_overnight_swap(curve, years, rate)
        rows.append(swap_row(tenor, swap, years))
    return curve, rows


def fit_term(market, overnight, tenors, published=None):
    """The 3M curve of the deposit, the FRA and the swaps of `tenors`, whose first coupons pay
    `published` where that rate is known; and the swaps' periods."""
    curve, rows = Curve(market.reference), []
    middle = market.after(market.spot, '3M')
    for start, end, rate in ((market.spot, middle, DEPOSIT),
                             (middle, market.after(middle, '3M'), FRA)):
        curve.fit(end, lambda: curve.growth(start, end) - D(rate) * act_360(start, end))
    for tenor in tenors:
        swap = market.swap(tenor)
        quarters, halves = market.periods(swap, 3), market.periods(swap, 6)
        curve.fit(quarters[-1][1], lambda: floating_leg(overnight, curve, quarters, published)
                  - D(TERM[tenor]) * annuity(overnight, halves, thirty_360))
        rows.append(swap_row(tenor, swap, quarters))
    return curve, rows


def evaluate(row):
    market = Market(row)
    overnight, swaps = fit_overnight(market, OVERNIGHT[row['calendar']])
    curves = [overnight.row('D.OIS' if row['calendar'] == 'USNY' else 'D.ESTR', swaps)]
    if row['term_swaps']:
        term, swaps = fit_term(market, overnight, row['term_swaps'])
        curves.append(term.row('P.3M', swaps))
    return {**row, 'curves': curves}


class QuantLibCurves:
    """The same curves through QuantLib's own calendars, indices and rate helpers."""

    def __init__(self, row):
        import QuantLib as ql
        if ql.__version__ != QUANTLIB_VERSION:
            raise SystemExit(f'QuantLib {QUANTLIB_VERSION} is needed, not {ql.__version__}')
        self.ql, self.row, self.market = ql, row, Market(row)
        self.calendar = ql.UnitedStates(ql.UnitedStates.GovernmentBond) \
            if row['calendar'] == 'USNY' else ql.TARGET()
        self.reference = self.date(self.market.reference)
        ql.Settings.instance().evaluationDate = self.reference
        ql.IndexManager.instance().clearHistories()

    def date(self, day):
        return self.ql.Date(day.day, day.month, day.year)

    def handle(self, rate):
        return self.ql.QuoteHandle(self.ql.SimpleQuote(float(rate)))

    def term_index(self, months, curve=None):
        ql = self.ql
        curve = ql.YieldTermStructureHandle(curve) if curve else ql.YieldTermStructureHandle()
        return ql.IborIndex(f'{months}M', ql.Period(months, ql.Months), 2, ql.USDCurrency(),
                            self.calendar, ql.ModifiedFollowing, False, ql.Actual360(), curve)

    def accrual_dates(self, tenor, step):
        """The periods of the schedule QuantLib's helper builds between the same two dates."""
        ql = self.ql
        start, end, keeps = self.market.swap(tenor)
        schedule = ql.Schedule(self.date(start), self.date(end), ql.Period(step, ql.Months),
                               self.calendar, ql.ModifiedFollowing, ql.ModifiedFollowing,
                               ql.DateGeneration.Backward, keeps)
        return [day.ISO() for day in schedule]

    def bootstrap(self, helpers):
        ql = self.ql
        return ql.PiecewiseLinearZero(self.reference, helpers, ql.Actual365Fixed(),
                                      [], [], ql.Linear(), ql.IterativeBootstrap(1e-15))

    def overnight(self):
        ql = self.ql
        index = ql.OvernightIndex('overnight', 0, ql.USDCurrency(), self.calendar, ql.Actual360())
        # Left to itself, the overnight helper keeps to month ends from a month-end start.
        rule = {} if self.row['end_of_month'] else {'endOfMonth': False}
        return self.bootstrap([
            ql.OISRateHelper(2, ql.Period(tenor), self.handle(rate), index,
                             paymentConvention=ql.ModifiedFollowing, **rule)
            for tenor, rate in OVERNIGHT[self.row['calendar']].items()])

    def term(self, overnight):
        ql, index = self.ql, self.term_index(3)
        discount = ql.YieldTermStructureHandle(overnight)
        helpers = [ql.DepositRateHelper(self.handle(DEPOSIT), index),
                   ql.FraRateHelper(self.handle(FRA), 3, index)]
        for tenor in self.row['term_swaps']:
            forward, length = FORWARD_STARTS.get(tenor, ('0D', tenor))
            _, _, keeps = self.market.swap(tenor)
            helpers.append(ql.SwapRateHelper(
                self.handle(TERM[tenor]), ql.Period(length), self.calendar, ql.Semiannual,
                ql.ModifiedFollowing, ql.Thirty360(ql.Thirty360.USA), index, ql.QuoteHandle(),
                ql.Period(forward), discount, 2, ql.Pillar.LastRelevantDate, ql.Date(), keeps))
        return self.bootstrap(helpers)


def quantlib_zeros(curve):
    return [repr(zero) for _, zero in curve.nodes()][1:]


def quantlib(row):
    """QuantLib's periods, and its curves through its own helpers."""
    curves = QuantLibCurves(row)

    def curve_row(tenors, step, curve):
        return {'accrual_dates': [curves.accrual_dates(tenor, step) for tenor in tenors],
                'zero_rates': quantlib_zeros(curve)}

    overnight = curves.overnight()
    rows = [curve_row(OVERNIGHT[row['calendar']], 12, overnight)]
    if row['term_swaps']:
        rows.append(curve_row(row['term_swaps'], 3, curves.term(overnight)))
    return rows


def compare(rows, compared):
    """Equal periods, and the widest gap between the two sets of zero rates."""
    if set(compared) != {row['id'] for row in rows}:
        raise SystemExit('the QuantLib cases are not the script\'s')
    worst = D(0)
    for row in rows:
        for ours, theirs in zip(row['curves'], compared[row['id']], strict=True):
            named = f"{row['id']}: {ours['id']}"
            if theirs['accrual_dates'] != [swap['accrual_dates'] for swap in ours['swaps']]:
                raise SystemExit(f"{named}: the periods are not QuantLib's")
            worst = max([worst, *(abs(D(a) - D(b)) for a, b in zip(
                ours['zero_rates'], theirs['zero_rates'], strict=True))])
    if worst > QUANTLIB_BOUND:
        raise SystemExit(f'zero rates are {worst:.1E} from QuantLib')
    return worst


def document(rows, compared):
    return {'provenance': 'tests/scripts/curve_swap_periods_reference.py',
            'cases': rows, 'quantlib': {'version': QUANTLIB_VERSION, 'cases': compared}}


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument('mode', choices=('write', 'quantlib', 'check'))
    mode = parser.parse_args().mode
    rows = [evaluate(row) for row in cases()]
    stored = json.loads(TARGET.read_text()) if TARGET.exists() else {}
    compared = {row['id']: quantlib(row) for row in cases()} if mode == 'quantlib' \
        else stored.get('quantlib', {}).get('cases', {})
    if mode == 'check':
        if stored != document(rows, compared):
            raise SystemExit('the fixture is not the script\'s; run quantlib to regenerate')
    else:
        TARGET.write_text(json.dumps(document(rows, compared), indent=1) + '\n')
    if mode != 'write':
        print(f'{len(rows)} cases agree with QuantLib {QUANTLIB_VERSION}: the same periods, and '
              f'zero rates to {compare(rows, compared):.1E}')


if __name__ == '__main__':
    main()
