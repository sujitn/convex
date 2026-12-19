#!/usr/bin/env python3
"""Independent yield-yield asset swap spreads of fixed-coupon bonds against dated swaps.

A yield-yield spread is the par rate of a dated swap's fixed leg discounted on the bond's own
yield as a flat curve, less that leg's par rate on the swap's curves. The swap runs from the bond's settlement to its unadjusted maturity, on a
stated convention, with separate projection and discount curves.

Every case is valued on Thursday 17 December 2026. Its curves are dated that day: continuously
compounded zero rates, linear in time on ACT/365F between the stated nodes and flat to no date
beyond them. The discount curve and the projection curve differ, and both slope.

For each case, from the stated terms alone:
- the bond's coupon dates roll back from its maturity to its issue, keeping a short first period
  if one is left. It pays its coupons and redemption on those dates, unadjusted, each coupon on
  its day count's fraction of its period. Its street yield
  discounts each payment at (1 + y/f)^(-f t): t on 30/360 US from settlement to the payment for a
  30/360 bond, and for an ACT/ACT ICMA bond the whole coupon periods to the payment, the first
  of them in part (days from settlement to the next coupon over the days of that period). Its
  dirty price is the clean price plus interest accrued on the same day count;
- the swap's two legs roll back from the bond's maturity, a whole period at a time, and keep the
  short first period that is left at settlement. Each accrual date is adjusted Modified
  Following on the leg's calendar, a weekend and the listed holidays; settlement is a business
  day. Each coupon is paid the leg's payment lag of business days after its adjusted end, rolled
  Following. Accrual fractions run between adjusted dates;
- an overnight leg compounds its index daily over each period with no lookback. Its daily rates
  are the projection curve's simple forwards on the leg's day count, so the period compounds to
  P(start) / P(end) - 1;
- a term leg fixes two business days before each period starts. A fixing on or before the
  valuation date is the stated published one. Any other is the projection curve's simple
  forward on ACT/360: over the period itself (`reset_interval`), or over the index's six months
  from the period's start, end rolled Modified Following (`index_tenor`);
- the par rate is the floating leg's value over the fixed leg's annuity, both discounted on the
  discount curve from the valuation date;
- the bond's rate on the swap's basis is the fixed leg's par rate on the bond's yield as a flat
  curve: (1 - v(T)) / sum of tau_i v(e_i). v(d) = (1 + y/f)^(-f t(d)), with t(d) the yield's own
  time from settlement to d; e_i are the fixed leg's adjusted accrual ends, tau_i its accrual
  fractions and T its end. An ICMA bond's coupon periods run on by whole periods past its
  maturity where the swap ends after it. The spread is that rate less the par rate;
- the I-spread beside it follows the library's rule, computed here, not read from the library:
  the projection curve's own par rate on equal periods of the bond's frequency from the curve's
  date, to the maturity rounded to whole periods on ACT/365F, against the bond's yield. The
  library rounds it to whole basis points; this does not.

Two par bonds pay their swap's own fixed leg: a coupon of the swap's par rate, on the same dates
and day count, priced at 100, one settling on a swap date and one at the start of a short first
period. Their spread is zero by construction, so they check the arithmetic, not the method.

`write` evaluates the cases with Python Decimal at 60 digits and no library. `quantlib` adds
QuantLib 1.40: its schedules, coupons, overnight and Ibor indexes, swap engine and bond yield,
on the same curves, dates and fixings. Its par Ibor coupon spans the period (`reset_interval`),
its indexed coupon the index tenor (`index_tenor`). `check` recomputes the first and compares
the second, and needs no QuantLib.
"""
import argparse
from datetime import date, timedelta
from decimal import Decimal as D, getcontext
import json
from pathlib import Path

getcontext().prec = 60
ROOT = Path(__file__).resolve().parents[2]
TARGET = ROOT / 'crates/convex-analytics/tests/fixtures/yield-yield-spreads.json'

VALUATION = date(2026, 12, 17)
QUANTLIB_VERSION = '1.40'
QUANTLIB_BOUND = {'par_rate': D('1e-12'), 'bond_yield': D('1e-10'), 'spread_bp': D('1e-6')}

# Continuously compounded zero rates at their dates.
CURVES = {
    'discount': [('2026-12-17', '0.0340'), ('2027-12-17', '0.0345'), ('2028-12-17', '0.0355'),
                 ('2031-12-17', '0.0375'), ('2036-12-17', '0.0400'), ('2056-12-17', '0.0420')],
    'projection': [('2026-12-17', '0.0360'), ('2027-12-17', '0.0370'), ('2028-12-17', '0.0380'),
                   ('2031-12-17', '0.0400'), ('2036-12-17', '0.0425'), ('2056-12-17', '0.0445')],
}


def easter_holidays(*easters):
    out = []
    for day in map(date.fromisoformat, easters):
        out += [str(day - timedelta(2)), str(day + timedelta(1))]
    return out


HOLIDAYS = {
    # New Year, Juneteenth and Christmas, each as observed.
    'USD': ['2027-01-01', '2027-06-18', '2027-12-24', '2028-06-19', '2028-12-25', '2029-01-01',
            '2029-06-19', '2029-12-25', '2030-01-01', '2030-06-19', '2030-12-25', '2031-01-01',
            '2031-06-19', '2031-12-25', '2032-01-01', '2032-06-18', '2032-12-24', '2033-06-20',
            '2033-12-26', '2034-01-02', '2034-06-19', '2034-12-25', '2035-01-01', '2035-06-19',
            '2035-12-25', '2036-01-01', '2036-06-19', '2036-12-25'],
    # New Year, Good Friday, Easter Monday, 1 May, 25 and 26 December.
    'EUR': sorted(['2026-12-25', '2027-01-01', '2027-12-27', '2028-05-01', '2028-12-25',
                   '2028-12-26', '2029-01-01', '2029-05-01', '2029-12-25', '2029-12-26',
                   '2030-01-01', '2030-05-01', '2030-12-25', '2030-12-26', '2031-01-01',
                   '2031-05-01', '2031-12-25', '2031-12-26', '2032-01-01', '2032-12-27',
                   '2033-05-02'] + easter_holidays('2027-03-28', '2028-04-16', '2029-04-01',
                                                   '2030-04-21', '2031-04-13', '2032-03-28',
                                                   '2033-04-17')),
    # New Year, Christmas and Boxing Day, each as observed.
    'GBP': ['2026-12-25', '2026-12-28', '2027-01-01', '2027-12-27', '2027-12-28', '2028-01-03',
            '2028-12-25', '2028-12-26', '2029-01-01', '2029-12-25', '2029-12-26', '2030-01-01',
            '2030-12-25', '2030-12-26', '2031-01-01', '2031-12-25', '2031-12-26', '2032-01-01',
            '2032-12-27', '2032-12-28', '2033-01-03', '2033-12-26', '2033-12-27', '2034-01-02',
            '2034-12-25', '2034-12-26'],
}

SOFR = {'currency': 'USD', 'kind': 'overnight', 'fixed_frequency': 1, 'fixed_day_count': 'ACT/360',
        'floating_frequency': 1, 'floating_day_count': 'ACT/360', 'payment_lag': 2}
ESTR = {'currency': 'EUR', 'kind': 'overnight', 'fixed_frequency': 1, 'fixed_day_count': 'ACT/360',
        'floating_frequency': 1, 'floating_day_count': 'ACT/360', 'payment_lag': 1}
SONIA = {'currency': 'GBP', 'kind': 'overnight', 'fixed_frequency': 1,
         'fixed_day_count': 'ACT/365F', 'floating_frequency': 1, 'floating_day_count': 'ACT/365F',
         'payment_lag': 0}


def euribor(rate_period):
    return {'currency': 'EUR', 'kind': 'term', 'fixed_frequency': 1, 'fixed_day_count': '30E/360',
            'floating_frequency': 2, 'floating_day_count': 'ACT/360', 'payment_lag': 0,
            'rate_period': rate_period, 'index_tenor_months': 6, 'fixing_lag': 2}


def bond(coupon, frequency, day_count, issue, maturity, clean):
    return {'coupon_rate': coupon, 'frequency': frequency, 'day_count': day_count,
            'issue_date': issue, 'maturity_date': maturity, 'clean_price': clean}


PAR = 'par'
USD_STUB = bond('0.045', 2, '30/360 US', '2021-06-15', '2031-06-15', '99.25')
USD_ON_DATE = bond('0.0425', 2, '30/360 US', '2021-12-18', '2031-12-18', '100.5')
USD_TEN_YEAR = bond('0.065', 2, '30/360 US', '2016-11-15', '2036-11-15', '106')
EUR = bond('0.03', 1, 'ACT/ACT ICMA', '2023-02-15', '2033-02-15', '97.4')
# Matures on Saturday 15 November 2036: the swap accrues past it, to Monday the 17th.
EUR_WEEKEND = bond('0.025', 1, 'ACT/ACT ICMA', '2024-11-15', '2036-11-15', '95')
GBP = bond('0.0425', 2, 'ACT/ACT ICMA', '2024-09-07', '2034-09-07', '101.2')


def case(name, settlement, bond_terms, swap, fixings=None):
    return {'id': name, 'settlement': settlement, 'bond': bond_terms, 'swap': swap,
            'fixings': fixings or {}}


def cases():
    return [
        # A weekend maturity: the swap accrues to Monday 16 June 2031.
        case('usd-sofr-short-first-period', '2026-12-18', USD_STUB, SOFR),
        case('usd-sofr-on-swap-dates', '2026-12-18', USD_ON_DATE, SOFR),
        case('usd-sofr-ten-year-premium', '2026-12-18', USD_TEN_YEAR, SOFR),
        # The first fixing, on 17 December, is published.
        case('eur-euribor-reset-interval-published', '2026-12-21', EUR,
             euribor('reset_interval'), {'2026-12-17': '0.0205'}),
        case('eur-euribor-index-tenor-published', '2026-12-21', EUR, euribor('index_tenor'),
             {'2026-12-17': '0.0205'}),
        # Settling a day later, every fixing is after the valuation date.
        case('eur-euribor-reset-interval-projected', '2026-12-22', EUR,
             euribor('reset_interval')),
        case('eur-euribor-index-tenor-projected', '2026-12-22', EUR, euribor('index_tenor')),
        case('eur-estr', '2026-12-21', EUR, ESTR),
        case('eur-estr-weekend-maturity', '2026-12-21', EUR_WEEKEND, ESTR),
        case('gbp-sonia', '2026-12-18', GBP, SONIA),
        # Coupons of the swap's par rate on its own fixed leg: 30E/360 annual on the 21st.
        case('par-bond-on-swap-dates', '2026-12-21',
             bond(PAR, 1, '30/360 US', '2025-12-21', '2029-12-21', '100'),
             euribor('reset_interval'), {'2026-12-17': '0.0205'}),
        case('par-bond-short-first-period', '2026-12-22',
             bond(PAR, 1, '30/360 US', '2026-12-22', '2029-06-21', '100'),
             euribor('reset_interval')),
    ]


# Dates and calendars.

def add_months(day, months):
    total = day.month - 1 + months
    return date(day.year + total // 12, total % 12 + 1, day.day)


def is_business_day(day, currency):
    return day.weekday() < 5 and str(day) not in HOLIDAYS[currency]


def following(day, currency):
    while not is_business_day(day, currency):
        day += timedelta(1)
    return day


def modified_following(day, currency):
    rolled = following(day, currency)
    if rolled.month == day.month:
        return rolled
    rolled = day
    while not is_business_day(rolled, currency):
        rolled -= timedelta(1)
    return rolled


def add_business_days(day, count, currency):
    step = 1 if count >= 0 else -1
    for _ in range(abs(count)):
        day += timedelta(step)
        while not is_business_day(day, currency):
            day += timedelta(step)
    return day


def roll_back(start, end, months):
    """Unadjusted dates from `end` back by whole periods, then `start`: a short first period."""
    dates, step = [end], 1
    while add_months(end, -months * step) > start:
        dates.append(add_months(end, -months * step))
        step += 1
    dates.append(start)
    return dates[::-1]


def year_fraction(day_count, start, end):
    if day_count == 'ACT/360':
        return D((end - start).days) / 360
    if day_count == 'ACT/365F':
        return D((end - start).days) / 365
    if day_count in ('30/360 US', '30E/360'):  # no date here falls on the 31st or a February end
        return D(360 * (end.year - start.year) + 30 * (end.month - start.month)
                 + end.day - start.day) / 360
    raise ValueError(day_count)


# Curves.

def discount_at(curve, t):
    """The curve's discount factor `t` years on ACT/365F from its date."""
    nodes = [(D((date.fromisoformat(at) - VALUATION).days) / 365, D(rate))
             for at, rate in CURVES[curve]]
    assert nodes[0][0] <= t <= nodes[-1][0], (curve, t)
    for (t0, z0), (t1, z1) in zip(nodes, nodes[1:]):
        if t <= t1:
            return (-(z0 + (z1 - z0) * (t - t0) / (t1 - t0)) * t).exp()
    raise AssertionError


def discount_factor(curve, day):
    return discount_at(curve, D((day - VALUATION).days) / 365)


# The swap.

def swap_terms(row):
    swap, currency = row['swap'], row['swap']['currency']
    settlement = date.fromisoformat(row['settlement'])
    maturity = date.fromisoformat(row['bond']['maturity_date'])
    assert is_business_day(settlement, currency)

    def leg(frequency):
        dates = [modified_following(day, currency)
                 for day in roll_back(settlement, maturity, 12 // frequency)]
        return list(zip(dates, dates[1:]))

    def paid(end):
        return following(add_business_days(end, swap['payment_lag'], currency), currency)

    return leg(swap['fixed_frequency']), leg(swap['floating_frequency']), paid


def floating_rate(row, start, end):
    swap, currency = row['swap'], row['swap']['currency']
    if swap['kind'] == 'overnight':
        growth = discount_factor('projection', start) / discount_factor('projection', end)
        return (growth - 1) / year_fraction(swap['floating_day_count'], start, end)
    fixing = add_business_days(start, -swap['fixing_lag'], currency)
    if fixing <= VALUATION:
        return D(row['fixings'][str(fixing)])
    rate_end = end if swap['rate_period'] == 'reset_interval' else modified_following(
        add_months(start, swap['index_tenor_months']), currency)
    growth = discount_factor('projection', start) / discount_factor('projection', rate_end)
    return (growth - 1) / year_fraction('ACT/360', start, rate_end)


def par_rate(row):
    fixed, floating, paid = swap_terms(row)
    swap = row['swap']
    annuity = sum(year_fraction(swap['fixed_day_count'], a, b) * discount_factor('discount', paid(b))
                  for a, b in fixed)
    floating_value = sum(floating_rate(row, a, b) * year_fraction(swap['floating_day_count'], a, b)
                         * discount_factor('discount', paid(b)) for a, b in floating)
    return floating_value / annuity, annuity, fixed, floating, paid


# The bond.

def coupon_dates(terms):
    return roll_back(date.fromisoformat(terms['issue_date']),
                     date.fromisoformat(terms['maturity_date']), 12 // terms['frequency'])


def yield_time(terms, settlement):
    """The street yield's time from settlement to a date: 30/360 US, or ICMA coupon periods."""
    if terms['day_count'] == '30/360 US':
        return lambda day: year_fraction('30/360 US', settlement, day)
    assert terms['day_count'] == 'ACT/ACT ICMA'
    frequency = terms['frequency']
    dates = coupon_dates(terms)
    assert add_months(dates[1], -12 // frequency) == dates[0], 'a regular ICMA schedule'

    def position(day):
        while dates[-1] < day:
            dates.append(add_months(dates[-1], 12 // frequency))
        k = max(i for i, start in enumerate(dates[:-1]) if start <= day)
        return k + D((day - dates[k]).days) / D((dates[k + 1] - dates[k]).days)

    return lambda day: (position(day) - position(settlement)) / frequency


def bond_cash(terms, settlement, coupon):
    """Each unpaid payment with the yield's time to it, and the accrued interest."""
    frequency = terms['frequency']
    dates = coupon_dates(terms)
    previous = max(day for day in dates if day <= settlement)
    upcoming = [day for day in dates if day > settlement]
    if terms['day_count'] == '30/360 US':
        amounts = [100 * coupon * year_fraction('30/360 US', a, b)
                   for a, b in zip(dates, dates[1:]) if b > settlement]
        accrued = 100 * coupon * year_fraction('30/360 US', previous, settlement)
    else:
        first = upcoming[0]
        amounts = [100 * coupon / frequency for _ in upcoming]
        accrued = amounts[0] * D((settlement - previous).days) / D((first - previous).days)
    amounts[-1] += 100
    time = yield_time(terms, settlement)
    return [(time(day), amount) for day, amount in zip(upcoming, amounts)], accrued


def street_yield(cash, dirty, frequency):
    def value(y):
        return sum(amount * (1 + y / frequency) ** (-frequency * t) for t, amount in cash)
    low, high = D('-0.5'), D('1')
    for _ in range(200):
        middle = (low + high) / 2
        low, high = (middle, high) if value(middle) > dirty else (low, middle)
    return (low + high) / 2


def flat_par_rate(row, bond_yield, fixed):
    """The fixed leg's par rate, discounted on the bond's yield as a flat curve."""
    terms, frequency = row['bond'], row['bond']['frequency']
    time = yield_time(terms, date.fromisoformat(row['settlement']))

    def discount(day):
        return (1 + bond_yield / frequency) ** (-frequency * time(day))

    annuity = sum(year_fraction(row['swap']['fixed_day_count'], a, b) * discount(b)
                  for a, b in fixed)
    return (1 - discount(fixed[-1][1])) / annuity


def i_spread(row, bond_yield):
    """The library's I-spread, unrounded: the projection curve's par rate on equal periods."""
    frequency = row['bond']['frequency']
    maturity = date.fromisoformat(row['bond']['maturity_date'])
    years = D((maturity - VALUATION).days) / 365
    periods = int((years * frequency).to_integral_value())

    tau = D(1) / frequency
    annuity = sum(tau * discount_at('projection', tau * k) for k in range(1, periods + 1))
    par = (1 - discount_at('projection', tau * periods)) / annuity
    return (bond_yield - par) * 10000


def evaluate(row):
    terms = row['bond']
    settlement = date.fromisoformat(row['settlement'])
    par, annuity, fixed, floating, paid = par_rate(row)
    coupon = par if terms['coupon_rate'] == PAR else D(terms['coupon_rate'])
    cash, accrued = bond_cash(terms, settlement, coupon)
    dirty = D(terms['clean_price']) + accrued
    bond_yield = street_yield(cash, dirty, terms['frequency'])
    on_swap_basis = flat_par_rate(row, bond_yield, fixed)
    return {**row, 'coupon_rate_paid': f'{coupon:.15f}', 'accrued': f'{accrued:.15f}',
            'bond_yield': f'{bond_yield:.15f}', 'fixed_dates': [str(b) for _, b in fixed],
            'floating_dates': [str(b) for _, b in floating],
            'fixed_payments': [str(paid(b)) for _, b in fixed],
            'par_rate': f'{par:.15f}', 'annuity': f'{annuity:.15f}',
            'yield_on_swap_basis': f'{on_swap_basis:.15f}',
            'spread_bp': f'{(on_swap_basis - par) * 10000:.10f}',
            'i_spread_bp': f'{i_spread(row, bond_yield):.10f}'}


def quantlib(row):
    import QuantLib as ql
    assert ql.__version__ == QUANTLIB_VERSION, ql.__version__

    def q(day):
        return ql.Date(day.day, day.month, day.year) if isinstance(day, date) \
            else ql.DateParser.parseISO(day)

    swap, terms = row['swap'], row['bond']
    currency = swap['currency']
    ql.Settings.instance().evaluationDate = q(VALUATION)
    ql.Settings.instance().enforcesTodaysHistoricFixings = True
    calendar = ql.BespokeCalendar(f'yield-yield/{row["id"]}/{currency}')
    calendar.addWeekend(ql.Saturday)
    calendar.addWeekend(ql.Sunday)
    for day in HOLIDAYS[currency]:
        calendar.addHoliday(q(day))
    curves = {name: ql.YieldTermStructureHandle(ql.ZeroCurve(
        [q(at) for at, _ in nodes], [float(rate) for _, rate in nodes], ql.Actual365Fixed(),
        ql.NullCalendar(), ql.Linear(), ql.Continuous, ql.Annual))
        for name, nodes in CURVES.items()}
    day_counts = {'ACT/360': ql.Actual360(), 'ACT/365F': ql.Actual365Fixed(),
                  '30E/360': ql.Thirty360(ql.Thirty360.European)}
    settlement = q(row['settlement'])
    maturity = q(terms['maturity_date'])

    def schedule(frequency):
        return list(ql.Schedule(settlement, maturity, ql.Period(12 // frequency, ql.Months),
                                calendar, ql.ModifiedFollowing, ql.ModifiedFollowing,
                                ql.DateGeneration.Backward, False))

    def paid(end):
        return calendar.advance(end, swap['payment_lag'], ql.Days, ql.Following)

    fixed_dates = schedule(swap['fixed_frequency'])
    fixed = [ql.FixedRateCoupon(paid(b), 100.0, 0.0, day_counts[swap['fixed_day_count']], a, b)
             for a, b in zip(fixed_dates, fixed_dates[1:])]
    floating_dates = schedule(swap['floating_frequency'])
    floating_day_count = day_counts[swap['floating_day_count']]
    if swap['kind'] == 'overnight':
        index = ql.OvernightIndex(f'ON/{row["id"]}', 0, ql.USDCurrency(), calendar,
                                  floating_day_count, curves['projection'])
        pricer = ql.CompoundingOvernightIndexedCouponPricer()
        floating = [ql.OvernightIndexedCoupon(paid(b), 100.0, a, b, index,
                                              dayCounter=floating_day_count,
                                              telescopicValueDates=False,
                                              averagingMethod=ql.RateAveraging.Compound)
                    for a, b in zip(floating_dates, floating_dates[1:])]
    else:
        index = ql.IborIndex(f'IBOR/{row["id"]}', ql.Period(swap['index_tenor_months'], ql.Months),
                             swap['fixing_lag'], ql.EURCurrency(), calendar, ql.ModifiedFollowing,
                             False, ql.Actual360(), curves['projection'])
        for day, rate in row['fixings'].items():
            index.addFixing(q(day), float(rate))
        pricer = ql.BlackIborCouponPricer(
            useIndexedCoupon=swap['rate_period'] == 'index_tenor')
        floating = [ql.IborCoupon(paid(b), 100.0, a, b, swap['fixing_lag'], index,
                                  dayCounter=floating_day_count)
                    for a, b in zip(floating_dates, floating_dates[1:])]
    for coupon in floating:
        coupon.setPricer(pricer)
    engine = ql.DiscountingSwapEngine(curves['discount'], True, q(VALUATION), q(VALUATION))
    pair = ql.Swap([fixed, floating], [True, False])
    pair.setPricingEngine(engine)
    par = pair.legNPV(1) / (abs(pair.legBPS(0)) * 10000)

    bond_schedule = ql.Schedule(q(terms['issue_date']), maturity,
                                ql.Period(12 // terms['frequency'], ql.Months), ql.NullCalendar(),
                                ql.Unadjusted, ql.Unadjusted, ql.DateGeneration.Backward, False)
    bond_day_count = ql.Thirty360(ql.Thirty360.USA) if terms['day_count'] == '30/360 US' \
        else ql.ActualActual(ql.ActualActual.ISMA, bond_schedule)
    coupon = par if terms['coupon_rate'] == PAR else float(terms['coupon_rate'])
    fixed_bond = ql.FixedRateBond(0, 100.0, bond_schedule, [coupon], bond_day_count)
    frequency = {1: ql.Annual, 2: ql.Semiannual}[terms['frequency']]
    bond_yield = fixed_bond.bondYield(ql.BondPrice(float(terms['clean_price']), ql.BondPrice.Clean),
                                      bond_day_count, ql.Compounded, frequency, settlement,
                                      1e-14, 200)
    # The ICMA periods run one period past maturity, for a swap that ends after the bond.
    period = ql.Period(12 // terms['frequency'], ql.Months)
    flat_day_count = bond_day_count if terms['day_count'] == '30/360 US' \
        else ql.ActualActual(ql.ActualActual.ISMA, ql.Schedule(
            q(terms['issue_date']), maturity + period, period, ql.NullCalendar(), ql.Unadjusted,
            ql.Unadjusted, ql.DateGeneration.Backward, False))
    flat = ql.InterestRate(bond_yield, flat_day_count, ql.Compounded, frequency)
    annuity = sum(coupon.accrualPeriod() * flat.discountFactor(settlement, coupon.accrualEndDate())
                  for coupon in fixed)
    on_swap_basis = (1 - flat.discountFactor(settlement, fixed[-1].accrualEndDate())) / annuity
    return {'par_rate': f'{par:.15f}', 'bond_yield': f'{bond_yield:.15f}',
            'spread_bp': f'{(on_swap_basis - par) * 1e4:.10f}',
            'fixed_dates': [d.ISO() for d in fixed_dates[1:]],
            'floating_dates': [d.ISO() for d in floating_dates[1:]]}


def document(rows, quantlib_rows):
    return {'schema_version': 1,
            'provenance': 'Evaluated by tests/scripts/yield_yield_reference.py from the stated '
                          'terms; no library import or output.',
            'valuation_date': str(VALUATION),
            'curves': {name: [list(node) for node in nodes] for name, nodes in CURVES.items()},
            'holidays': HOLIDAYS,
            'cases': rows,
            'quantlib': {'version': QUANTLIB_VERSION,
                         'bounds': {name: str(bound) for name, bound in QUANTLIB_BOUND.items()},
                         'cases': quantlib_rows}}


def compare(rows, compared):
    assert set(compared) == {row['id'] for row in rows}
    worst = {name: D(0) for name in QUANTLIB_BOUND}
    for row in rows:
        theirs = compared[row['id']]
        assert theirs['fixed_dates'] == row['fixed_dates'], row['id']
        assert theirs['floating_dates'] == row['floating_dates'], row['id']
        for name, bound in QUANTLIB_BOUND.items():
            gap = abs(D(row[name]) - D(theirs[name]))
            assert gap <= bound, (row['id'], name, gap)
            worst[name] = max(worst[name], gap)
    return worst


def check(pack):
    rows = [evaluate(row) for row in cases()]
    assert pack == document(rows, pack['quantlib']['cases']), 'the fixture is not the script\'s'
    worst = compare(rows, pack['quantlib']['cases'])
    print(f'{len(rows)} cases agree with QuantLib {QUANTLIB_VERSION}: '
          + ', '.join(f'{name} to {gap:.2E}' for name, gap in worst.items()))


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument('mode', choices=('write', 'quantlib', 'check'))
    mode = parser.parse_args().mode
    if mode == 'check':
        return check(json.loads(TARGET.read_text()))
    rows = [evaluate(row) for row in cases()]
    if mode == 'quantlib':
        compared = {row['id']: quantlib(row) for row in rows}
    else:
        compared = json.loads(TARGET.read_text())['quantlib']['cases'] if TARGET.exists() else {}
    TARGET.write_text(json.dumps(document(rows, compared), indent=2) + '\n')
    return None


if __name__ == '__main__':
    main()
