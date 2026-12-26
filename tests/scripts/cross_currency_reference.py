#!/usr/bin/env python3
"""Independent cross-currency basis swap and FX forward values under USD collateral.

Every value is per unit of notional, from the stated curves and holidays alone. Each curve is
dated its market's valuation date: continuously compounded zero rates, linear in time on
ACT/365F between nodes a whole number of years from that date.

The curves under USD collateral are USD OIS (`usd_ois`), EUR cash (`eur_usd`) and JPY cash
(`jpy_usd`). Each overnight index is projected on its own curve: SOFR on `usd_ois`, or on
`sofr_projection` 25 bp above it, where a case says its USD index is off its discount curve;
€STR on `eur_ois` and TONA on `jpy_ois`, each its own currency's OIS curve.

A cross-currency basis swap exchanges two overnight legs, one in USD and one in the other
currency, from the spot date to the tenor after it:
- the spot date is two business days after the valuation date. A day counts only when it is a
  business day in both currencies: a weekday in neither currency's holiday list;
- both legs roll back from the unadjusted maturity, a whole period at a time, on the joint
  calendar. Each accrual date is adjusted Modified Following; each coupon is paid the lag of
  business days after its adjusted end, rolled Following;
- an overnight coupon compounds its index daily with no lookback. Its daily rates are its
  projection curve's simple forwards on the leg's day count, so the period compounds to
  P(start) / P(end) - 1. A spread is added simply: spread times the period's day-count fraction;
- principal is exchanged as CARR's terms date it: on the start date and the maturity date, and,
  on a resetting leg, the change in its notional on each roll date (its adjusted accrual start).
  Interest keeps its lag;
- only the USD leg may reset. Its notional for a period is the other leg's notional times the FX
  forward for the period's start, X(s) = X0 P_other(s) / P_usd(s), so per unit of its starting
  notional the period's factor is w = [P_other(s) / P_usd(s)] / [P_other(spot) / P_usd(spot)];
- each leg is valued on its own discount curve and taken to the spot date, where the two
  notionals are equal by construction, so no FX rate is needed:
  value = sum over periods of w * (P(end) - P(start) + coupon * P(payment)) / P(spot), and the
  spread annuity is sum of w * fraction * P(payment) / P(spot). The par basis on the quoted
  leg, with no spread on either leg, is (other leg's value - quoted leg's value) / its annuity.

An FX forward on a pair (base/quote: units of quote per unit of base) is dated from the same
spot date, its delivery the tenor after spot, Modified Following on the joint calendar. Its
forward is F = S [P_base(T) / P_base(spot)] / [P_quote(T) / P_quote(spot)] on the two curves
under USD collateral, and its points are (F - S) times the pair's points scale.

`write` evaluates the cases with Python Decimal at 60 digits and no library. `quantlib` adds
QuantLib 1.40. On its own schedules, overnight legs and zero curves, with the same holidays, it
first values these forms by hand: they must equal the Decimal values. It then records
QuantLib's own helper forms beside them: `ConstNotionalCrossCurrencyBasisSwapRateHelper` and
`MtMCrossCurrencyBasisSwapRateHelper` value each leg from today and lag each principal exchange
as interest is; the constant-notional form also leaves out the ratio P_other(spot) /
P_usd(spot) between the two legs. `FxSwapRateHelper`, built from a tenor, advances its spot on
one calendar and then adjusts on the joint one. These are computed from QuantLib's source; a
flat-curve bootstrap through each real helper checks them. `check` recomputes the Decimal values
and compares the QuantLib ones, and needs no QuantLib.
"""
import argparse
from datetime import date, timedelta
from decimal import Decimal as D, getcontext
import json
from pathlib import Path

getcontext().prec = 60
ROOT = Path(__file__).resolve().parents[2]
TARGET = ROOT / 'crates/convex-rates/tests/fixtures/cross-currency.json'

QUANTLIB_VERSION = '1.40'
# The by-hand forms on QuantLib's legs reproduce the Decimal values to rounding.
QUANTLIB_BOUND = {'basis': D('1e-12'), 'points': D('1e-9')}
# A flat-curve bootstrap through each real QuantLib helper recovers its curve to this.
ROUND_TRIP_BOUND = 1e-10

# Friday 15 January 2027 is followed by a US holiday that is a TARGET business day.
MARKETS = {'2026-12-17': 'thursday', '2027-01-15': 'before_a_us_holiday'}
YEARS = [0, 1, 2, 3, 5, 7, 10, 15, 20, 30, 35]
CURVES = {
    'usd_ois': ['0.0390', '0.0375', '0.0365', '0.0360', '0.0362', '0.0368', '0.0378', '0.0390',
                '0.0398', '0.0402', '0.0403'],
    'sofr_projection': ['0.0415', '0.0401', '0.0391', '0.0386', '0.0388', '0.0394', '0.0405',
                        '0.0417', '0.0425', '0.0429', '0.0430'],
    'eur_ois': ['0.0195', '0.0200', '0.0210', '0.0220', '0.0235', '0.0248', '0.0262', '0.0275',
                '0.0280', '0.0278', '0.0275'],
    'eur_usd': ['0.0180', '0.0185', '0.0193', '0.0202', '0.0216', '0.0229', '0.0244', '0.0258',
                '0.0264', '0.0263', '0.0261'],
    'jpy_ois': ['0.0045', '0.0060', '0.0075', '0.0088', '0.0105', '0.0118', '0.0135', '0.0155',
                '0.0170', '0.0185', '0.0188'],
    'jpy_usd': ['0.0010', '0.0022', '0.0035', '0.0047', '0.0063', '0.0076', '0.0093', '0.0113',
                '0.0128', '0.0143', '0.0146'],
}
INDICES = {
    'USD.SOFR': {'currency': 'USD', 'day_count': 'ACT/360', 'projection': 'usd_ois'},
    'EUR.ESTR': {'currency': 'EUR', 'day_count': 'ACT/360', 'projection': 'eur_ois'},
    'JPY.TONA': {'currency': 'JPY', 'day_count': 'ACT/365F', 'projection': 'jpy_ois'},
}
PAIRS = {
    'EURUSD': {'base': 'EUR', 'quote': 'USD', 'spot': '1.10', 'points_scale': '10000',
               'index': 'EUR.ESTR', 'curve': 'eur_usd'},
    'USDJPY': {'base': 'USD', 'quote': 'JPY', 'spot': '150', 'points_scale': '100',
               'index': 'JPY.TONA', 'curve': 'jpy_usd'},
}
FIRST_YEAR, LAST_YEAR = 2026, 2063


def add_months(day, months):
    month = day.month - 1 + months
    year, month = day.year + month // 12, month % 12 + 1
    last = (date(year + month // 12, month % 12 + 1, 1) - timedelta(1)).day
    return date(year, month, min(day.day, last))


def nth_weekday(year, month, weekday, n):
    """The nth (1-based; -1 for last) given weekday of a month."""
    if n > 0:
        first = date(year, month, 1)
        return first + timedelta((weekday - first.weekday()) % 7 + 7 * (n - 1))
    last = add_months(date(year, month, 1), 1) - timedelta(1)
    return last - timedelta((last.weekday() - weekday) % 7)


def easter(year):
    a, b, c = year % 19, year // 100, year % 100
    d, e = b // 4, b % 4
    g = (8 * b + 13) // 25
    h = (19 * a + b - d - g + 15) % 30
    i, k = c // 4, c % 4
    l = (32 + 2 * e + 2 * i - h - k) % 7
    m = (a + 11 * h + 19 * l) // 433
    month = (h + l - 7 * m + 90) // 25
    return date(year, month, (h + l - 7 * m + 33 * month + 19) % 32)


def us_holidays(year):
    """The Federal Reserve's: a Sunday holiday moves to Monday, a Saturday one is not moved."""
    def observed(day):
        return day + timedelta(1) if day.weekday() == 6 else day
    return {observed(date(year, 1, 1)), nth_weekday(year, 1, 0, 3), nth_weekday(year, 2, 0, 3),
            nth_weekday(year, 5, 0, -1), observed(date(year, 6, 19)), observed(date(year, 7, 4)),
            nth_weekday(year, 9, 0, 1), nth_weekday(year, 10, 0, 2), observed(date(year, 11, 11)),
            nth_weekday(year, 11, 3, 4), observed(date(year, 12, 25))}


def target_holidays(year):
    e = easter(year)
    return {date(year, 1, 1), e - timedelta(2), e + timedelta(1), date(year, 5, 1),
            date(year, 12, 25), date(year, 12, 26)}


def japan_holidays(year):
    """Tokyo's banking holidays: national holidays, a Sunday one moved to the next free day,
    a day between two holidays, and 31 December to 3 January."""
    def equinox(base):
        return int(base + 0.242194 * (year - 1980) - int((year - 1980) / 4))
    fixed = [date(year, 1, 1), nth_weekday(year, 1, 0, 2), date(year, 2, 11),
             date(year, 2, 23), date(year, 3, equinox(20.8431)), date(year, 4, 29),
             date(year, 5, 3), date(year, 5, 4), date(year, 5, 5), nth_weekday(year, 7, 0, 3),
             date(year, 8, 11), nth_weekday(year, 9, 0, 3), date(year, 9, equinox(23.2488)),
             nth_weekday(year, 10, 0, 2), date(year, 11, 3), date(year, 11, 23)]
    national = set(fixed)
    for day in sorted(fixed):
        if day.weekday() == 6:
            moved = day + timedelta(1)
            while moved in national:
                moved += timedelta(1)
            national.add(moved)
    for day in sorted(national):
        between = day + timedelta(1)
        if between + timedelta(1) in national and between not in national \
                and between.weekday() != 6:
            national.add(between)
    return national | {date(year, 1, 2), date(year, 1, 3), date(year, 12, 31)}


def holidays():
    rules = {'USD': us_holidays, 'EUR': target_holidays, 'JPY': japan_holidays}
    return {currency: sorted(str(day) for year in range(FIRST_YEAR, LAST_YEAR + 1)
                             for day in rule(year) if day.weekday() < 5)
            for currency, rule in rules.items()}


HOLIDAYS = {currency: set(map(date.fromisoformat, days)) for currency, days in holidays().items()}


def is_business_day(day, currencies):
    return day.weekday() < 5 and not any(day in HOLIDAYS[c] for c in currencies)


def following(day, currencies):
    while not is_business_day(day, currencies):
        day += timedelta(1)
    return day


def modified_following(day, currencies):
    rolled = following(day, currencies)
    if rolled.month != day.month:
        rolled = day
        while not is_business_day(rolled, currencies):
            rolled -= timedelta(1)
    return rolled


def add_business_days(day, count, currencies):
    """`count` business days after `day`, or before it where `count` is negative."""
    step = timedelta(1 if count > 0 else -1)
    for _ in range(abs(count)):
        day += step
        while not is_business_day(day, currencies):
            day += step
    return day


def is_month_end(day):
    return (day + timedelta(1)).month != day.month


def month_end(day):
    return add_months(day.replace(day=1), 1) - timedelta(1)


def roll_back(start, end, months, currencies, keeps_month_end=False):
    """Adjusted accrual dates from `start` to `end`, whole periods back from `end`, each to its
    month's last day where the swap keeps to month ends."""
    dates, step = [end], 1
    while (day := add_months(end, -months * step)) > start:
        dates.append(month_end(day) if keeps_month_end else day)
        step += 1
    dates.append(start)
    adjusted = [modified_following(day, currencies) for day in reversed(dates)]
    return list(zip(adjusted, adjusted[1:]))


def year_fraction(day_count, start, end):
    days = D((end - start).days)
    return days / {'ACT/360': D(360), 'ACT/365F': D(365)}[day_count]


def curve_nodes(name, valuation):
    return [(add_months(valuation, 12 * y), D(z)) for y, z in zip(YEARS, CURVES[name])]


def discount_factor(name, valuation, day):
    nodes = curve_nodes(name, valuation)
    t = D((day - valuation).days) / D(365)
    times = [D((d - valuation).days) / D(365) for d, _ in nodes]
    if t > times[-1]:
        raise ValueError(f'{name} queried past its last node at {day}')
    for (t0, (_, z0)), (t1, (_, z1)) in zip(zip(times, nodes), zip(times[1:], nodes[1:])):
        if t <= t1:
            return (-(z0 + (z1 - z0) * (t - t0) / (t1 - t0)) * t).exp()
    raise ValueError(day)


def spot_date(valuation, currencies):
    return add_business_days(valuation, 2, currencies)


def swap_case(name, pair, years, months, lag, resets, quoted, usd_off=False):
    return {'id': name, 'valuation_date': '2026-12-17', 'pair': pair, 'tenor_years': years,
            'frequency_months': months, 'payment_lag': lag,
            'usd_notional': 'resets_to_fx_forward' if resets else 'constant',
            'quoted_leg': quoted, 'usd_projection': 'sofr_projection' if usd_off else 'usd_ois'}


def cases():
    q, a = 3, 12
    return [
        swap_case('eurusd.1y.constant', 'EURUSD', 1, q, 2, False, 'EUR'),
        # Its lagged maturity spans Christmas and the TARGET holiday after it.
        swap_case('eurusd.2y.constant', 'EURUSD', 2, q, 2, False, 'EUR'),
        swap_case('eurusd.5y.constant', 'EURUSD', 5, q, 2, False, 'EUR'),
        swap_case('eurusd.10y.constant', 'EURUSD', 10, q, 2, False, 'EUR'),
        swap_case('eurusd.30y.constant', 'EURUSD', 30, q, 2, False, 'EUR'),
        swap_case('eurusd.2y.resetting', 'EURUSD', 2, q, 2, True, 'EUR'),
        swap_case('eurusd.10y.resetting', 'EURUSD', 10, q, 2, True, 'EUR'),
        swap_case('eurusd.30y.resetting', 'EURUSD', 30, q, 2, True, 'EUR'),
        swap_case('eurusd.5y.constant.usd_quoted', 'EURUSD', 5, q, 2, False, 'USD'),
        swap_case('eurusd.5y.resetting.usd_quoted', 'EURUSD', 5, q, 2, True, 'USD'),
        swap_case('eurusd.5y.constant.no_lag', 'EURUSD', 5, a, 0, False, 'EUR'),
        swap_case('eurusd.10y.constant.usd_off', 'EURUSD', 10, a, 0, False, 'EUR', True),
        swap_case('eurusd.5y.resetting.usd_off', 'EURUSD', 5, a, 0, True, 'EUR', True),
        swap_case('eurusd.30y.resetting.usd_off', 'EURUSD', 30, a, 0, True, 'EUR', True),
        swap_case('usdjpy.5y.constant', 'USDJPY', 5, q, 2, False, 'JPY'),
        swap_case('usdjpy.10y.resetting', 'USDJPY', 10, q, 2, True, 'JPY'),
        swap_case('usdjpy.2y.constant.no_lag', 'USDJPY', 2, a, 0, False, 'JPY'),
        swap_case('usdjpy.5y.resetting.usd_quoted', 'USDJPY', 5, q, 2, True, 'USD'),
    ]


def forward_cases():
    rows = []
    for pair, tenors in (('EURUSD', ['1W', '1M', '3M', '6M', '1Y', '2Y']),
                         ('USDJPY', ['1M', '6M', '1Y', '2Y'])):
        rows += [{'id': f'{pair.lower()}.{t.lower()}', 'valuation_date': '2026-12-17',
                  'pair': pair, 'tenor': t} for t in tenors]
    rows += [{'id': f'{pair.lower()}.1m.us_holiday_after_trade', 'valuation_date': '2027-01-15',
              'pair': pair, 'tenor': '1M'} for pair in ('EURUSD', 'USDJPY')]
    return rows


def currencies(pair):
    return (PAIRS[pair]['base'], PAIRS[pair]['quote'])


def leg_periods(row, index, discount, projection):
    """The leg's adjusted accrual starts and ends, payment dates and coupon parts."""
    valuation = date.fromisoformat(row['valuation_date'])
    joint = currencies(row['pair'])
    spot = spot_date(valuation, joint)
    maturity = add_months(spot, 12 * row['tenor_years'])
    count = 12 * row['tenor_years'] // row['frequency_months']
    unadjusted = [add_months(maturity, -row['frequency_months'] * k) for k in range(count, -1, -1)]
    unadjusted[0] = spot
    dates = [modified_following(d, joint) for d in unadjusted]
    periods = []
    for start, end in zip(dates, dates[1:]):
        payment = add_business_days(end, row['payment_lag'], joint) if row['payment_lag'] \
            else end
        periods.append({
            'accrual_start': start, 'accrual_end': end, 'payment_date': payment,
            'fraction': year_fraction(INDICES[index]['day_count'], start, end),
            'compounded': discount_factor(projection, valuation, start)
            / discount_factor(projection, valuation, end) - 1,
        })
    return spot, periods


def legs(row):
    pair = PAIRS[row['pair']]
    other = pair['base'] if pair['quote'] == 'USD' else pair['quote']
    return {
        'USD': {'index': 'USD.SOFR', 'discount': 'usd_ois', 'projection': row['usd_projection'],
                'resets': row['usd_notional'] == 'resets_to_fx_forward'},
        other: {'index': pair['index'], 'discount': pair['curve'],
                'projection': INDICES[pair['index']]['projection'], 'resets': False},
    }


def leg_value(row, leg, other_discount):
    """Value and spread annuity at the spot date, per unit of the leg's starting notional."""
    valuation = date.fromisoformat(row['valuation_date'])
    spot, periods = leg_periods(row, leg['index'], leg['discount'], leg['projection'])

    def p(curve, day):
        return discount_factor(curve, valuation, day)

    def ratio(day):
        return p(other_discount, day) / p(leg['discount'], day)

    value = annuity = D(0)
    factors = []
    for k, period in enumerate(periods):
        w = ratio(period['accrual_start']) / ratio(spot) if leg['resets'] else D(1)
        factors.append(w)
        start = -p(leg['discount'], period['accrual_start']) if leg['resets'] or k == 0 else 0
        end = p(leg['discount'], period['accrual_end']) \
            if leg['resets'] or k == len(periods) - 1 else 0
        paid = p(leg['discount'], period['payment_date'])
        value += w * (start + end + period['compounded'] * paid)
        annuity += w * period['fraction'] * paid
    base = p(leg['discount'], spot)
    return {'spot_date': spot, 'periods': periods, 'notional_factors': factors,
            'value': value / base, 'annuity': annuity / base}


def evaluate(row):
    by_currency = legs(row)
    (c1, l1), (c2, l2) = by_currency.items()
    values = {c1: leg_value(row, l1, l2['discount']), c2: leg_value(row, l2, l1['discount'])}
    quoted = row['quoted_leg']
    other = c2 if quoted == c1 else c1
    basis = (values[other]['value'] - values[quoted]['value']) / values[quoted]['annuity']
    usd = values['USD']
    return {**row, 'spot_date': str(usd['spot_date']),
            'maturity_date': str(usd['periods'][-1]['accrual_end']),
            'legs': {c: {'index': by_currency[c]['index'],
                         'discount_curve': by_currency[c]['discount'],
                         'projection_curve': by_currency[c]['projection'],
                         'accrual_dates': [str(values[c]['periods'][0]['accrual_start'])]
                         + [str(x['accrual_end']) for x in values[c]['periods']],
                         'payment_dates': [str(x['payment_date']) for x in values[c]['periods']],
                         'notional_factors': [fmt(w) for w in values[c]['notional_factors']],
                         'value': fmt(values[c]['value']),
                         'annuity': fmt(values[c]['annuity'])} for c in (c1, c2)},
            'par_basis': fmt(basis)}


def forward_dates(row):
    valuation = date.fromisoformat(row['valuation_date'])
    joint = currencies(row['pair'])
    spot = spot_date(valuation, joint)
    count, unit = int(row['tenor'][:-1]), row['tenor'][-1]
    raw = spot + timedelta(7 * count) if unit == 'W' else add_months(spot, count * (12 if unit == 'Y' else 1))
    return spot, modified_following(raw, joint)


def curve_for(pair, currency):
    return 'usd_ois' if currency == 'USD' else PAIRS[pair]['curve']


def evaluate_forward(row):
    pair = PAIRS[row['pair']]
    valuation = date.fromisoformat(row['valuation_date'])
    spot, delivery = forward_dates(row)

    def growth(currency):
        curve = curve_for(row['pair'], currency)
        return discount_factor(curve, valuation, delivery) / discount_factor(curve, valuation, spot)

    rate = D(pair['spot'])
    forward = rate * growth(pair['base']) / growth(pair['quote'])
    return {**row, 'spot': pair['spot'], 'points_scale': pair['points_scale'],
            'spot_date': str(spot), 'delivery_date': str(delivery), 'forward': fmt(forward),
            'points': fmt((forward - rate) * D(pair['points_scale']))}


def fmt(x):
    return format(x.quantize(D('1e-24')), 'f')


def markets():
    return [{'valuation_date': v, 'curves': {
        name: [[str(d), z] for d, z in zip([add_months(date.fromisoformat(v), 12 * y)
                                            for y in YEARS], zeros)]
        for name, zeros in CURVES.items()}} for v in MARKETS]


def pack(swaps, forwards, quantlib=None):
    return {
        'reference': 'tests/scripts/cross_currency_reference.py',
        'description': __doc__.splitlines()[0],
        'quantlib': {'version': QUANTLIB_VERSION, 'bound': {k: str(v) for k, v in
                                                            QUANTLIB_BOUND.items()}},
        'holidays': holidays(), 'markets': markets(), 'indices': INDICES, 'pairs': PAIRS,
        'cross_currency_swaps': swaps, 'fx_forwards': forwards,
        **({'quantlib_values': quantlib} if quantlib is not None else {}),
    }


def write_values():
    return [evaluate(r) for r in cases()], [evaluate_forward(r) for r in forward_cases()]


# ----------------------------------------------------------------------------- QuantLib

def quantlib_values(swaps, forwards):
    import QuantLib as ql

    def qd(day):
        return ql.Date(day.day, day.month, day.year)

    def pd(day):
        return date(day.year(), day.month(), day.dayOfMonth())

    calendars = {}

    def calendar(names):
        key = tuple(sorted(names))
        if key not in calendars:
            cal = ql.BespokeCalendar('-'.join(key))
            cal.addWeekend(ql.Saturday)
            cal.addWeekend(ql.Sunday)
            for name in key:
                for day in HOLIDAYS[name]:
                    cal.addHoliday(qd(day))
            calendars[key] = cal
        return calendars[key]

    checked_calendars = {'USD': ql.UnitedStates(ql.UnitedStates.FederalReserve),
                         'EUR': ql.TARGET(), 'JPY': ql.Japan()}
    for name, cal in checked_calendars.items():
        theirs = {pd(d) for d in ql.Calendar.holidayList(cal, ql.Date(1, 1, FIRST_YEAR),
                                                          ql.Date(31, 12, LAST_YEAR))}
        if theirs != HOLIDAYS[name]:
            raise SystemExit(f'{name} holidays differ from QuantLib\'s: '
                             f'{sorted(theirs ^ HOLIDAYS[name])[:6]}')

    def zero_curve(name, valuation):
        nodes = curve_nodes(name, valuation)
        return ql.YieldTermStructureHandle(ql.ZeroCurve(
            [qd(d) for d, _ in nodes], [float(z) for _, z in nodes], ql.Actual365Fixed(),
            ql.NullCalendar(), ql.Linear(), ql.Continuous))

    def index(name, handle):
        spec = INDICES[name]
        dc = ql.Actual360() if spec['day_count'] == 'ACT/360' else ql.Actual365Fixed()
        currency = {'USD': ql.USDCurrency(), 'EUR': ql.EURCurrency(), 'JPY': ql.JPYCurrency()}
        return ql.OvernightIndex(name, 0, currency[spec['currency']],
                                 calendar([spec['currency']]), dc, handle)

    def ql_legs(row, curves):
        """QuantLib's own schedule and overnight legs for both currencies."""
        joint = calendar(currencies(row['pair']))
        out = {}
        for c, leg in legs(row).items():
            idx = index(leg['index'], curves[leg['projection']])
            period = ql.Period(row['frequency_months'], ql.Months)
            spot = joint.advance(joint.adjust(qd(date.fromisoformat(row['valuation_date']))),
                                 2, ql.Days, ql.ModifiedFollowing)
            sch = ql.MakeSchedule(spot, spot + ql.Period(row['tenor_years'], ql.Years), period,
                                  calendar=joint, convention=ql.ModifiedFollowing,
                                  backwards=True)
            out[c] = [ql.as_coupon(cf) for cf in
                      ql.OvernightLeg([1.0], sch, idx, paymentLag=row['payment_lag'])]
        return joint, out

    def library_form(row, curves, coupons):
        """The reference's form by hand on QuantLib's coupons and curves."""
        by_currency = legs(row)
        values = {}
        for c, leg in by_currency.items():
            other = next(v for k, v in by_currency.items() if k != c)
            own, far = curves[leg['discount']], curves[other['discount']]
            cs = coupons[c]
            spot = cs[0].accrualStartDate()
            ratio = lambda d: far.discount(d) / own.discount(d)
            value = annuity = 0.0
            for k, cp in enumerate(cs):
                w = ratio(cp.accrualStartDate()) / ratio(spot) if leg['resets'] else 1.0
                start = -own.discount(cp.accrualStartDate()) if leg['resets'] or k == 0 else 0
                end = own.discount(cp.accrualEndDate()) \
                    if leg['resets'] or k == len(cs) - 1 else 0
                value += w * (start + end + cp.amount() * own.discount(cp.date()))
                annuity += w * cp.accrualPeriod() * own.discount(cp.date())
            values[c] = (value / own.discount(spot), annuity / own.discount(spot))
        quoted = row['quoted_leg']
        other = next(c for c in values if c != quoted)
        return (values[other][0] - values[quoted][0]) / values[quoted][1]

    def helper_form(row, curves, joint, coupons):
        """QuantLib's helper forms, from crosscurrencyratehelpers.cpp."""
        pair = PAIRS[row['pair']]
        lag = row['payment_lag']
        by_currency = legs(row)

        def lagged(d):
            return joint.advance(d, lag, ql.Days, ql.ModifiedFollowing) if lag else d

        npvbps = {}
        for c, leg in by_currency.items():
            other = next(v for k, v in by_currency.items() if k != c)
            own, far = curves[leg['discount']], curves[other['discount']]
            cs = coupons[c]
            if leg['resets']:
                npv = bps = 0.0
                for cp in cs:
                    adj = far.discount(cp.accrualStartDate()) / own.discount(cp.accrualStartDate())
                    s, e = lagged(cp.accrualStartDate()), lagged(cp.accrualEndDate())
                    npv += adj * (own.discount(e) * (1 + cp.rate() * cp.accrualPeriod())
                                  - own.discount(s))
                    bps += adj * own.discount(e) * cp.accrualPeriod()
            else:
                npv = sum(cp.amount() * own.discount(cp.date()) for cp in cs)
                bps = sum(cp.accrualPeriod() * own.discount(cp.date()) for cp in cs)
                npv += -own.discount(lagged(cs[0].accrualStartDate())) \
                    + own.discount(lagged(cs[-1].accrualEndDate()))
            npvbps[c] = (npv, bps)
        base, quote = npvbps[pair['base']], npvbps[pair['quote']]
        bps = -base[1] if row['quoted_leg'] == pair['base'] else quote[1]
        return -(quote[0] - base[0]) / bps

    def real_helper(row, curves, quote, collateral):
        pair = PAIRS[row['pair']]
        joint = calendar(currencies(row['pair']))
        idx = {c: index(leg['index'], curves[leg['projection']]) for c, leg in legs(row).items()}
        args = (ql.QuoteHandle(ql.SimpleQuote(quote)), ql.Period(row['tenor_years'], ql.Years), 2,
                joint, ql.ModifiedFollowing, False, idx[pair['base']], idx[pair['quote']],
                collateral, pair['base'] == 'USD', row['quoted_leg'] == pair['base'])
        frequency = ql.Annual if row['frequency_months'] == 12 else ql.Quarterly
        if row['usd_notional'] == 'resets_to_fx_forward':
            return ql.MtMCrossCurrencyBasisSwapRateHelper(*args, pair['base'] == 'USD', frequency,
                                                         row['payment_lag'])
        return ql.ConstNotionalCrossCurrencyBasisSwapRateHelper(*args, frequency,
                                                               row['payment_lag'])

    def round_trip(row, valuation):
        """Bootstrap a flat fitted curve through the real helper at the by-hand form's quote."""
        ql.Settings.instance().evaluationDate = qd(valuation)
        curves = {n: zero_curve(n, valuation) for n in CURVES}
        fitted = PAIRS[row['pair']]['curve']
        flat = ql.FlatForward(qd(valuation), 0.0123, ql.Actual365Fixed(), ql.Continuous)
        curves[fitted] = ql.YieldTermStructureHandle(flat)
        joint, coupons = ql_legs(row, curves)
        quote = helper_form(row, curves, joint, coupons)
        helper = real_helper(row, curves, quote, curves['usd_ois'])
        built = ql.PiecewiseLogLinearDiscount(qd(valuation), [helper], ql.Actual365Fixed())
        built.enableExtrapolation()
        at = helper.latestDate()
        return abs(built.discount(at) - flat.discount(at))

    out = {'cross_currency_swaps': [], 'fx_forwards': []}
    for row in swaps:
        valuation = date.fromisoformat(row['valuation_date'])
        ql.Settings.instance().evaluationDate = qd(valuation)
        curves = {n: zero_curve(n, valuation) for n in CURVES}
        joint, coupons = ql_legs(row, curves)
        dates = {c: [str(pd(coupons[c][0].accrualStartDate()))]
                 + [str(pd(cp.accrualEndDate())) for cp in coupons[c]] for c in coupons}
        if any(dates[c] != row['legs'][c]['accrual_dates'] for c in coupons):
            raise SystemExit(f"{row['id']}: QuantLib's schedule differs")
        ours = library_form(row, curves, coupons)
        theirs = helper_form(row, curves, joint, coupons)
        out['cross_currency_swaps'].append({
            'id': row['id'], 'library_form_on_quantlib': repr(ours),
            'helper_form': repr(theirs),
            'helper_less_library_bp': repr((theirs - float(row['par_basis'])) * 1e4),
            'round_trip_error': repr(round_trip(row, valuation)),
        })
    for row in forwards:
        valuation = date.fromisoformat(row['valuation_date'])
        ql.Settings.instance().evaluationDate = qd(valuation)
        curves = {n: zero_curve(n, valuation) for n in CURVES}
        pair = PAIRS[row['pair']]
        other = pair['base'] if pair['quote'] == 'USD' else pair['quote']
        count, unit = int(row['tenor'][:-1]), row['tenor'][-1]
        tenor = ql.Period(count, {'W': ql.Weeks, 'M': ql.Months, 'Y': ql.Years}[unit])
        spot_quote = ql.QuoteHandle(ql.SimpleQuote(float(pair['spot'])))
        fitted = curves[pair['curve']]

        def make(points, collateral):
            # The non-USD currency's calendar, with the US as the trading calendar.
            return ql.FxSwapRateHelper(ql.QuoteHandle(ql.SimpleQuote(points)), spot_quote, tenor, 2,
                                       calendar([other]), ql.ModifiedFollowing, False,
                                       pair['base'] == 'USD', collateral, calendar(['USD']))

        probe = make(0.0, curves['usd_ois'])
        start, end = probe.earliestDate(), probe.latestDate()

        def points_on(curve_by_currency, s, e):
            g = {c: curve_by_currency[c].discount(e) / curve_by_currency[c].discount(s)
                 for c in (pair['base'], pair['quote'])}
            return float(pair['spot']) * (g[pair['base']] / g[pair['quote']] - 1)

        by_currency = {'USD': curves['usd_ois'], other: fitted}
        ours = points_on(by_currency, qd(date.fromisoformat(row['spot_date'])),
                         qd(date.fromisoformat(row['delivery_date']))) * float(pair['points_scale'])
        theirs = points_on(by_currency, start, end) * float(pair['points_scale'])
        flat = ql.FlatForward(qd(valuation), 0.0123, ql.Actual365Fixed(), ql.Continuous)
        quote = points_on({'USD': curves['usd_ois'], other: ql.YieldTermStructureHandle(flat)},
                          start, end)
        built = ql.PiecewiseLogLinearDiscount(qd(valuation), [make(quote, curves['usd_ois'])],
                                              ql.Actual365Fixed())
        out['fx_forwards'].append({
            'id': row['id'], 'library_form_on_quantlib': repr(ours),
            'helper_spot_date': str(pd(start)), 'helper_delivery_date': str(pd(end)),
            'helper_form': repr(theirs),
            'round_trip_error': repr(abs(built.discount(end) - flat.discount(end))),
        })
    return out


def compare(swaps, forwards, quantlib):
    for table, rows in (('cross_currency_swaps', swaps), ('fx_forwards', forwards)):
        if [q['id'] for q in quantlib[table]] != [row['id'] for row in rows]:
            raise SystemExit(f"QuantLib's {table} do not list the reference's cases")
    problems = []
    for row, q in zip(swaps, quantlib['cross_currency_swaps']):
        if abs(D(q['library_form_on_quantlib']) - D(row['par_basis'])) > QUANTLIB_BOUND['basis']:
            problems.append(f"{row['id']}: QuantLib legs give {q['library_form_on_quantlib']}")
        if float(q['round_trip_error']) > ROUND_TRIP_BOUND:
            problems.append(f"{row['id']}: helper round trip {q['round_trip_error']}")
    for row, q in zip(forwards, quantlib['fx_forwards']):
        if abs(D(q['library_form_on_quantlib']) - D(row['points'])) > QUANTLIB_BOUND['points']:
            problems.append(f"{row['id']}: QuantLib curves give {q['library_form_on_quantlib']}")
        if float(q['round_trip_error']) > ROUND_TRIP_BOUND:
            problems.append(f"{row['id']}: helper round trip {q['round_trip_error']}")
    if problems:
        raise SystemExit('\n'.join(problems))


def check(stored):
    swaps, forwards = write_values()
    expected = pack(swaps, forwards, stored.get('quantlib_values'))
    if stored != expected:
        raise SystemExit('fixture differs from the reference; run quantlib to regenerate')
    if 'quantlib_values' not in stored:
        raise SystemExit('fixture lacks its QuantLib values; run quantlib')
    compare(swaps, forwards, stored['quantlib_values'])
    print(f"checked {len(swaps)} cross-currency swaps and {len(forwards)} FX forwards")


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument('mode', choices=('write', 'quantlib', 'check'))
    mode = parser.parse_args().mode
    if mode == 'check':
        return check(json.loads(TARGET.read_text()))
    swaps, forwards = write_values()
    quantlib = None
    if mode == 'quantlib':
        quantlib = quantlib_values(swaps, forwards)
        compare(swaps, forwards, quantlib)
    TARGET.parent.mkdir(parents=True, exist_ok=True)
    TARGET.write_text(json.dumps(pack(swaps, forwards, quantlib), indent=1) + '\n')
    print(f"wrote {TARGET.relative_to(ROOT)}")


if __name__ == '__main__':
    main()
