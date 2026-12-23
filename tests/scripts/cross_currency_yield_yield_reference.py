#!/usr/bin/env python3
"""Independent cross-currency yield-yield asset swap spreads of fixed-coupon bonds.

A cross-currency yield-yield spread takes a bond's yield-yield spread into another currency, its
funding currency: the bond's yield on its dated swap's fixed leg, less that swap's par rate, plus
the par spread on the funding currency's leg of a cross-currency basis swap over the same dates.
No factor converts the bond currency's basis points into the funding currency's.

The curves, holidays, indices and pairs are `cross_currency_reference.py`'s, all its curves under
USD collateral but each currency's own OIS curve. The bond's cash, street yield and yield on the
swap's fixed leg are `yield_yield_reference.py`'s. Neither script reads the library.

For each case, from the stated terms alone:
- the dated swap runs from the bond's settlement to its unadjusted maturity, an annual fixed leg
  against its currency's overnight index. Both legs roll back from the maturity a whole period at
  a time and keep the short first period left at settlement; accrual dates are Modified Following
  on the currency's own calendar, and coupons are paid the index's lag after their adjusted ends.
  It is projected and discounted on the currency's OIS curve, or a USD one is projected on
  `sofr_projection`, 25 bp above it. Its par rate is its floating leg's value over its fixed leg's
  annuity;
- the basis swap runs over the same unadjusted dates, both legs quarterly against overnight
  indices, rolled back with a short first period, on the two currencies' joint calendar. Coupons,
  principal and resets are `cross_currency_reference.py`'s, and only the USD leg may reset. Each
  leg is valued on its currency's curve under USD collateral and taken to the start date, where
  the notionals are equal, so no FX rate is needed. The par spread on either leg is the other
  leg's value less its own, over its own spread annuity;
- the spread is (y_s - s + b) in basis points: y_s the bond's yield on the fixed leg, s the par
  rate and b the par spread on the funding currency's leg.

`packages` measures what leaving out the factor costs. Each bond pays its dated swap's fixed leg,
unlagged, at that swap's par rate plus an excess, and is priced at par, so y_s - s is the excess.
The package holds the bond, pays its cash away under USD collateral and receives the funding leg:
its spread is what makes the two worth par. `gap_bp` is the formula less the package.

`write` evaluates everything with Python Decimal at 60 digits and no library. `quantlib` adds
QuantLib 1.40: its schedules, overnight coupons, swap engine, bond yield and flat rate, on the same
curves and holidays, with the basis swap's legs valued by hand on its coupons. `check` recomputes
the first and compares the second, and needs no QuantLib.
"""
import argparse
from datetime import date
from decimal import Decimal as D
import json
from pathlib import Path

import cross_currency_reference as xccy
import yield_yield_reference as single

ROOT = Path(__file__).resolve().parents[2]
TARGET = ROOT / 'crates/convex-analytics/tests/fixtures/cross-currency-yield-yield-spreads.json'

QUANTLIB_VERSION = '1.40'
QUANTLIB_BOUND = {'par_rate': D('1e-12'), 'bond_yield': D('1e-10'),
                  'funding_leg_basis_bp': D('1e-8'), 'spread_bp': D('1e-6')}
# With no excess the formula and the package differ only by the two swaps' payment lags and, for a
# bond outside USD, by its dated swap's own discount curve and annual periods. With those the
# same, they agree exactly.
NO_EXCESS_GAP_BP = D('0.2')

# Each currency's dated swap: an annual fixed leg against its overnight index, paid with a lag.
SWAPS = {'USD': {'index': 'USD.SOFR', 'payment_lag': 2},
         'EUR': {'index': 'EUR.ESTR', 'payment_lag': 1},
         'JPY': {'index': 'JPY.TONA', 'payment_lag': 2}}
OIS = {'USD': 'usd_ois', 'EUR': 'eur_ois', 'JPY': 'jpy_ois'}
BASIS_MONTHS, BASIS_LAG = 3, 2

USD_BOND = single.bond('0.045', 2, '30/360 US', '2021-06-15', '2031-06-15', '99.25')
USD_TEN_YEAR = single.bond('0.065', 2, '30/360 US', '2016-11-15', '2036-11-15', '106')
EUR_BOND = single.bond('0.03', 1, 'ACT/ACT ICMA', '2023-02-15', '2033-02-15', '97.4')
# Matures on Saturday 15 November 2036: both swaps accrue past it, to Monday the 17th.
EUR_WEEKEND = single.bond('0.025', 1, 'ACT/ACT ICMA', '2024-11-15', '2036-11-15', '95')
JPY_BOND = single.bond('0.0125', 2, '30/360 US', '2021-09-10', '2031-09-10', '98.8')

# The bond is priced where its yield on the swap's fixed leg is the swap's par rate.
NO_EXCESS = 'no_excess'


def case(name, currency, bond, funding, resets, settlement='2026-12-21', valuation='2026-12-17',
         usd_projection='usd_ois'):
    return {'id': name, 'valuation_date': valuation, 'settlement': settlement,
            'bond_currency': currency, 'funding_currency': funding, 'bond': bond,
            'usd_notional': 'resets_to_fx_forward' if resets else 'constant',
            'usd_projection': usd_projection}


def cases():
    flat = {**EUR_BOND, 'clean_price': NO_EXCESS}
    usd_flat = {**USD_BOND, 'clean_price': NO_EXCESS}
    return [
        case('eur-into-usd', 'EUR', EUR_BOND, 'USD', False),
        case('eur-into-usd-resetting', 'EUR', EUR_BOND, 'USD', True),
        case('eur-into-usd-weekend-maturity', 'EUR', EUR_WEEKEND, 'USD', True),
        case('usd-into-eur', 'USD', USD_BOND, 'EUR', False),
        case('usd-into-eur-resetting', 'USD', USD_BOND, 'EUR', True),
        case('usd-into-eur-ten-year-premium', 'USD', USD_TEN_YEAR, 'EUR', True),
        case('usd-into-eur-sofr-off-its-discount-curve', 'USD', USD_BOND, 'EUR', True,
             usd_projection='sofr_projection'),
        case('jpy-into-usd', 'JPY', JPY_BOND, 'USD', True),
        # Settles on the valuation date.
        case('eur-into-usd-same-day', 'EUR', EUR_BOND, 'USD', True, '2026-12-17'),
        case('usd-into-eur-same-day', 'USD', USD_BOND, 'EUR', True, '2026-12-17'),
        # Settles on Monday 18 January 2027, a US holiday and a TARGET business day: the dated
        # swap starts that day and the basis swap the next.
        case('eur-into-usd-settles-on-a-us-holiday', 'EUR', EUR_BOND, 'USD', True, '2027-01-18',
             '2027-01-15'),
        # Its spread is the funding leg's basis alone.
        case('eur-into-usd-no-excess', 'EUR', flat, 'USD', True),
        case('usd-into-eur-no-excess', 'USD', usd_flat, 'EUR', True),
    ]


def pair_of(row):
    wanted = {row['bond_currency'], row['funding_currency']}
    return next(pair for pair in xccy.PAIRS if set(xccy.currencies(pair)) == wanted)


def roll_back(start, end, months, calendars):
    """Adjusted accrual dates from `start` to `end`, whole periods back from `end`."""
    dates, step = [end], 1
    while xccy.add_months(end, -months * step) > start:
        dates.append(xccy.add_months(end, -months * step))
        step += 1
    dates.append(start)
    adjusted = [xccy.modified_following(day, calendars) for day in reversed(dates)]
    return list(zip(adjusted, adjusted[1:]))


def dates_of(row):
    return tuple(map(date.fromisoformat, (row['valuation_date'], row['settlement'],
                                          row['bond']['maturity_date'])))


def projection(row, currency):
    return row['usd_projection'] if currency == 'USD' else OIS[currency]


# The dated swap.

def dated_swap(row):
    """The par rate, the fixed leg's periods and their fractions."""
    currency = row['bond_currency']
    valuation, settlement, maturity = dates_of(row)
    assert xccy.is_business_day(settlement, [currency])
    spec, discount, projected = SWAPS[currency], OIS[currency], projection(row, currency)
    day_count = xccy.INDICES[spec['index']]['day_count']
    periods = roll_back(settlement, maturity, 12, [currency])
    annuity = floating = D(0)
    for start, end in periods:
        paid = xccy.discount_factor(discount, valuation, xccy.add_business_days(
            end, spec['payment_lag'], [currency]))
        annuity += xccy.year_fraction(day_count, start, end) * paid
        floating += (xccy.discount_factor(projected, valuation, start)
                     / xccy.discount_factor(projected, valuation, end) - 1) * paid
    return floating / annuity, periods


# The basis swap.

def basis_legs(row):
    pair = pair_of(row)
    other = next(c for c in xccy.currencies(pair) if c != 'USD')
    return {'USD': {'index': 'USD.SOFR', 'discount_curve': 'usd_ois',
                    'projection_curve': row['usd_projection'],
                    'resets': row['usd_notional'] == 'resets_to_fx_forward'},
            other: {'index': xccy.PAIRS[pair]['index'],
                    'discount_curve': xccy.PAIRS[pair]['curve'],
                    'projection_curve': OIS[other], 'resets': False}}


def basis_periods(row):
    _, settlement, maturity = dates_of(row)
    return roll_back(settlement, maturity, BASIS_MONTHS, xccy.currencies(pair_of(row)))


def basis_leg_value(row, leg, other_curve):
    """The leg's value and spread annuity at the start date, per unit of starting notional."""
    valuation, _, _ = dates_of(row)
    joint = xccy.currencies(pair_of(row))
    periods = basis_periods(row)
    first, last = periods[0][0], periods[-1][1]

    def p(curve, day):
        return xccy.discount_factor(curve, valuation, day)

    def ratio(day):
        return p(other_curve, day) / p(leg['discount_curve'], day)

    own, projected = leg['discount_curve'], leg['projection_curve']
    day_count = xccy.INDICES[leg['index']]['day_count']
    value = annuity = D(0)
    for start, end in periods:
        w = ratio(start) / ratio(first) if leg['resets'] else D(1)
        if leg['resets'] or start == first:
            value -= w * p(own, start)
        if leg['resets'] or end == last:
            value += w * p(own, end)
        paid = p(own, xccy.add_business_days(end, BASIS_LAG, joint))
        value += w * (p(projected, start) / p(projected, end) - 1) * paid
        annuity += w * xccy.year_fraction(day_count, start, end) * paid
    return value / p(own, first), annuity / p(own, first)


def par_spreads(row):
    """The par spread on each leg, by currency, as decimals, and each leg's annuity."""
    (a, leg_a), (b, leg_b) = basis_legs(row).items()
    value_a, annuity_a = basis_leg_value(row, leg_a, leg_b['discount_curve'])
    value_b, annuity_b = basis_leg_value(row, leg_b, leg_a['discount_curve'])
    return {a: (value_b - value_a) / annuity_a, b: (value_a - value_b) / annuity_b}, \
        {a: (value_a, annuity_a), b: (value_b, annuity_b)}


# The bond against both.

def yield_at(row, target, periods):
    """The street yield whose rate on the fixed leg is `target`."""
    low, high = D('-0.5'), D('1')
    for _ in range(200):
        middle = (low + high) / 2
        if single.flat_par_rate(row, middle, periods) < target:
            low = middle
        else:
            high = middle
    return (low + high) / 2


def evaluate(row):
    terms, currency = row['bond'], row['bond_currency']
    _, settlement, _ = dates_of(row)
    par, periods = dated_swap(row)
    day_count = xccy.INDICES[SWAPS[currency]['index']]['day_count']
    on_swap = {**row, 'swap': {'fixed_day_count': day_count}}
    cash, accrued = single.bond_cash(terms, settlement, D(terms['coupon_rate']))
    if terms['clean_price'] == NO_EXCESS:
        bond_yield = yield_at(on_swap, par, periods)
        frequency = terms['frequency']
        clean = sum(a * (1 + bond_yield / frequency) ** (-frequency * t) for t, a in cash) - accrued
    else:
        clean = D(terms['clean_price'])
        bond_yield = single.street_yield(cash, clean + accrued, terms['frequency'])
    on_basis = single.flat_par_rate(on_swap, bond_yield, periods)
    spreads, _ = par_spreads(row)
    basis = basis_periods(row)
    legs = basis_legs(row)
    funding = spreads[row['funding_currency']]
    return {**row, 'pair': pair_of(row),
            'swap': {**SWAPS[currency], 'day_count': day_count, 'discount_curve': OIS[currency],
                     'projection_curve': projection(row, currency)},
            'basis_swap': {'frequency_months': BASIS_MONTHS, 'payment_lag': BASIS_LAG,
                           'legs': {c: {k: v for k, v in leg.items() if k != 'resets'}
                                    for c, leg in legs.items()}},
            'clean_price_paid': f'{clean:.15f}', 'bond_yield': f'{bond_yield:.15f}',
            'fixed_dates': [str(periods[0][0])] + [str(end) for _, end in periods],
            'basis_dates': [str(basis[0][0])] + [str(end) for _, end in basis],
            'par_rate': f'{par:.15f}', 'yield_on_swap_basis': f'{on_basis:.15f}',
            'yield_yield_bp': f'{(on_basis - par) * 10000:.10f}',
            'bond_leg_basis_bp': f'{spreads[currency] * 10000:.10f}',
            'funding_leg_basis_bp': f'{funding * 10000:.10f}',
            'spread_bp': f'{(on_basis - par + funding) * 10000:.10f}'}


# What leaving out the factor costs.

def package_rows():
    for resets in (False, True):
        for currency, funding in (('EUR', 'USD'), ('USD', 'EUR')):
            for years in (2, 5, 10, 30):
                bond = {'maturity_date': str(xccy.add_months(date(2026, 12, 21), 12 * years))}
                row = case(f'{currency.lower()}-into-{funding.lower()}-{years}y', currency, bond,
                           funding, resets)
                for excess in ('0', '100', '300'):
                    yield row, years, D(excess)


def evaluate_package(row, years, excess):
    currency, funding = row['bond_currency'], row['funding_currency']
    valuation, _, _ = dates_of(row)
    par, periods = dated_swap(row)
    day_count = xccy.INDICES[SWAPS[currency]['index']]['day_count']
    curve = basis_legs(row)[currency]['discount_curve']
    start = basis_periods(row)[0][0]

    def p(day):
        return xccy.discount_factor(curve, valuation, day) \
            / xccy.discount_factor(curve, valuation, start)

    annuity = sum(xccy.year_fraction(day_count, a, b) * p(b) for a, b in periods)
    bond_value = (par + excess / 10000) * annuity + p(periods[-1][1]) - 1
    spreads, legs = par_spreads(row)
    funding_value, funding_annuity = legs[funding]
    package = (bond_value - funding_value) / funding_annuity * 10000
    formula = excess + spreads[funding] * 10000
    if excess == 0:
        assert abs(formula - package) <= NO_EXCESS_GAP_BP, (row['id'], formula - package)
    return {'bond_currency': currency, 'funding_currency': funding, 'tenor_years': years,
            'usd_notional': row['usd_notional'], 'excess_bp': str(excess),
            'spread_bp': f'{formula:.6f}', 'package_bp': f'{package:.6f}',
            'gap_bp': f'{formula - package:.6f}',
            'conversion_factor': f'{annuity / funding_annuity:.9f}'}


# QuantLib.

def quantlib(row):
    import QuantLib as ql
    assert ql.__version__ == QUANTLIB_VERSION, ql.__version__

    def q(day):
        return ql.Date(day.day, day.month, day.year)

    def calendar(currencies):
        out = ql.BespokeCalendar(f'xccy-yield-yield/{"-".join(sorted(currencies))}')
        out.addWeekend(ql.Saturday)
        out.addWeekend(ql.Sunday)
        for day in set().union(*(xccy.HOLIDAYS[c] for c in currencies)):
            out.addHoliday(q(day))
        return out

    valuation, settle, mature = dates_of(row)
    ql.Settings.instance().evaluationDate = q(valuation)
    settlement, maturity = q(settle), q(mature)
    curves = {name: ql.YieldTermStructureHandle(ql.ZeroCurve(
        [q(at) for at, _ in nodes], [float(rate) for _, rate in nodes], ql.Actual365Fixed(),
        ql.NullCalendar(), ql.Linear(), ql.Continuous))
        for name, nodes in ((name, xccy.curve_nodes(name, valuation)) for name in xccy.CURVES)}
    currencies = {'USD': ql.USDCurrency(), 'EUR': ql.EURCurrency(), 'JPY': ql.JPYCurrency()}

    def day_count(index):
        return ql.Actual360() if xccy.INDICES[index]['day_count'] == 'ACT/360' \
            else ql.Actual365Fixed()

    def schedule(months, on):
        return ql.Schedule(settlement, maturity, ql.Period(months, ql.Months), on,
                           ql.ModifiedFollowing, ql.ModifiedFollowing, ql.DateGeneration.Backward,
                           False)

    def overnight_leg(index, curve, dates, lag, on):
        currency = xccy.INDICES[index]['currency']
        fixing = ql.OvernightIndex(index, 0, currencies[currency], calendar([currency]),
                                   day_count(index), curves[curve])
        return list(ql.OvernightLeg([1.0], dates, fixing, paymentLag=lag, paymentCalendar=on))

    currency = row['bond_currency']
    spec, own = SWAPS[currency], calendar([currency])
    fixed_dates = schedule(12, own)
    floating = overnight_leg(spec['index'], projection(row, currency), fixed_dates,
                             spec['payment_lag'], own)
    ends = list(fixed_dates)
    fixed = [ql.FixedRateCoupon(own.advance(b, spec['payment_lag'], ql.Days, ql.Following), 1.0,
                                0.0, day_count(spec['index']), a, b)
             for a, b in zip(ends, ends[1:])]
    swap = ql.Swap([fixed, floating], [True, False])
    swap.setPricingEngine(ql.DiscountingSwapEngine(curves[OIS[currency]], True, q(valuation),
                                                   q(valuation)))
    par = swap.legNPV(1) / (abs(swap.legBPS(0)) * 10000)

    terms = row['bond']
    period = ql.Period(12 // terms['frequency'], ql.Months)

    def bond_schedule(end):
        return ql.Schedule(q(date.fromisoformat(terms['issue_date'])), end, period,
                           ql.NullCalendar(), ql.Unadjusted, ql.Unadjusted,
                           ql.DateGeneration.Backward, False)

    is_icma = terms['day_count'] == 'ACT/ACT ICMA'
    thirty = ql.Thirty360(ql.Thirty360.USA)
    bond_dc = ql.ActualActual(ql.ActualActual.ISMA, bond_schedule(maturity)) if is_icma else thirty
    bond = ql.FixedRateBond(0, 100.0, bond_schedule(maturity), [float(terms['coupon_rate'])],
                            bond_dc)
    frequency = {1: ql.Annual, 2: ql.Semiannual}[terms['frequency']]
    bond_yield = bond.bondYield(ql.BondPrice(float(row['clean_price_paid']), ql.BondPrice.Clean),
                                bond_dc, ql.Compounded, frequency, settlement, 1e-14, 200)
    # The ICMA periods run one period past maturity, for a swap that ends after the bond.
    flat_dc = ql.ActualActual(ql.ActualActual.ISMA, bond_schedule(maturity + period)) \
        if is_icma else thirty
    flat = ql.InterestRate(bond_yield, flat_dc, ql.Compounded, frequency)
    annuity = sum(c.accrualPeriod() * flat.discountFactor(settlement, c.accrualEndDate())
                  for c in fixed)
    on_basis = (1 - flat.discountFactor(settlement, fixed[-1].accrualEndDate())) / annuity

    joint = calendar(xccy.currencies(pair_of(row)))
    basis_dates = schedule(BASIS_MONTHS, joint)
    legs = basis_legs(row)
    values = {}
    for c, leg in legs.items():
        far = next(v for k, v in legs.items() if k != c)
        near, other = curves[leg['discount_curve']], curves[far['discount_curve']]
        coupons = [ql.as_coupon(cash) for cash in overnight_leg(
            leg['index'], leg['projection_curve'], basis_dates, BASIS_LAG, joint)]
        first, last = coupons[0].accrualStartDate(), coupons[-1].accrualEndDate()

        def ratio(day):
            return other.discount(day) / near.discount(day)

        value = leg_annuity = 0.0
        for coupon in coupons:
            start, end = coupon.accrualStartDate(), coupon.accrualEndDate()
            w = ratio(start) / ratio(first) if leg['resets'] else 1.0
            value -= w * near.discount(start) if leg['resets'] or start == first else 0.0
            value += w * near.discount(end) if leg['resets'] or end == last else 0.0
            value += w * coupon.amount() * near.discount(coupon.date())
            leg_annuity += w * coupon.accrualPeriod() * near.discount(coupon.date())
        values[c] = value / near.discount(first), leg_annuity / near.discount(first)
    funding = values[row['funding_currency']]
    basis = (values[currency][0] - funding[0]) / funding[1]
    return {'par_rate': f'{par:.15f}', 'bond_yield': f'{bond_yield:.15f}',
            'funding_leg_basis_bp': f'{basis * 1e4:.12f}',
            'spread_bp': f'{(on_basis - par + basis) * 1e4:.10f}',
            'fixed_dates': [d.ISO() for d in fixed_dates],
            'basis_dates': [d.ISO() for d in basis_dates]}


def document(rows, packages, compared):
    return {'schema_version': 1,
            'provenance': 'Evaluated by tests/scripts/cross_currency_yield_yield_reference.py from '
                          'the stated terms; no library import or output.',
            'holidays': xccy.holidays(), 'markets': xccy.markets(), 'indices': xccy.INDICES,
            'cases': rows, 'packages': packages,
            'quantlib': {'version': QUANTLIB_VERSION,
                         'bounds': {name: str(bound) for name, bound in QUANTLIB_BOUND.items()},
                         'cases': compared}}


def compare(rows, compared):
    if set(compared) != {row['id'] for row in rows}:
        raise SystemExit('QuantLib values are missing; run quantlib')
    worst = {name: D(0) for name in QUANTLIB_BOUND}
    for row in rows:
        theirs = compared[row['id']]
        for name in ('fixed_dates', 'basis_dates'):
            if theirs[name] != row[name]:
                raise SystemExit(f"{row['id']}: QuantLib's {name} differ")
        for name, bound in QUANTLIB_BOUND.items():
            gap = abs(D(row[name]) - D(theirs[name]))
            if gap > bound:
                raise SystemExit(f"{row['id']}: {name} differs from QuantLib by {gap}")
            worst[name] = max(worst[name], gap)
    return worst


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument('mode', choices=('write', 'quantlib', 'check'))
    mode = parser.parse_args().mode
    rows = [evaluate(row) for row in cases()]
    packages = [evaluate_package(*package) for package in package_rows()]
    stored = json.loads(TARGET.read_text()) if TARGET.exists() else {}
    compared = {row['id']: quantlib(row) for row in rows} if mode == 'quantlib' \
        else stored.get('quantlib', {}).get('cases', {})
    if mode == 'check':
        if stored != document(rows, packages, compared):
            raise SystemExit('the fixture is not the script\'s; run quantlib to regenerate')
    else:
        TARGET.write_text(json.dumps(document(rows, packages, compared), indent=1) + '\n')
    if mode != 'write':
        worst = compare(rows, compared)
        print(f'{len(rows)} cases agree with QuantLib {QUANTLIB_VERSION}: '
              + ', '.join(f'{name} to {gap:.1E}' for name, gap in worst.items())
              + f'; {len(packages)} packages')


if __name__ == '__main__':
    main()
