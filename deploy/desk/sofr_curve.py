"""The desk demo's SOFR curve on its launch day, and the quotes read off it (stdlib only).

Every number here is made up. The curve is stated first, as zero rates, and each instrument's
quote is what it is worth on that curve. The zero rates sit where the server's fit puts its
nodes: at each instrument's last date. So the server, fitting the quotes, gets this curve back,
to the decimals the quotes are rounded to.

The instruments, in the order the server's curve definition lists them:

  1W                a one-week overnight swap
  SR3Z6 and on      twelve three-month SOFR futures from the one now in its window, each named
                    by the month its window starts in; the first leaves the curve when it ends
                    too near the one-week swap
  4Y to 30Y         overnight swaps

A future compounds SOFR from the third Wednesday of its month to the third Wednesday three
months later. The days gone by count at the SOFR published for them, the rest on the curve. Its
rate is above the curve's by a convexity, `convexity_adjustment`.
"""
from __future__ import annotations

import math
from dataclasses import dataclass, replace
from datetime import date, timedelta
from typing import NamedTuple

import sifma

SOFR = '0.0430'  # every day's, published
SPOT_LAG_DAYS = 2
PAYMENT_LAG_DAYS = 2
CONTRACT_COUNT = 12
SWAP_YEARS = (4, 5, 7, 10, 15, 20, 30)
CONTRACT_MIN_GAP_DAYS = 10  # a contract ending nearer than this to another instrument is left out
RATE_VOLATILITY = 0.0090  # normal, a year: the convexities'
MONTH_CODES = {3: 'H', 6: 'M', 9: 'U', 12: 'Z'}
WEDNESDAY = 2
BASIS_POINT = 0.0001
PRICE_DECIMALS = 4  # a hundredth of a basis point
RATE_DECIMALS = 7  # a thousandth


def market_zero_rate(years: float) -> float:
    """The market's zero rate: 4.35% overnight, near 3.8% from two to five years, 4.1% at thirty."""
    return 0.0365 + 0.0070 * math.exp(-years) + 0.0050 * (1 - math.exp(-years / 12))


def year_fraction(start: date, end: date) -> float:
    """ACT/360, as SOFR and its swaps accrue."""
    return (end - start).days / 360


class ZeroNode(NamedTuple):
    day: date
    zero_rate: float


@dataclass(frozen=True)
class ZeroCurve:
    """Continuously compounded zero rates, ACT/365 from `origin`, linear between the nodes and
    flat outside them."""
    origin: date
    nodes: tuple[ZeroNode, ...]

    def zero_rate(self, day: date) -> float:
        before = self.nodes[0]
        for node in self.nodes:
            if day <= node.day:
                weight = (day - before.day).days / (node.day - before.day).days if day > before.day else 0.0
                return before.zero_rate + weight * (node.zero_rate - before.zero_rate)
            before = node
        return before.zero_rate

    def discount_factor(self, day: date) -> float:
        return math.exp(-self.zero_rate(day) * (day - self.origin).days / 365)

    def growth(self, start: date, end: date) -> float:
        """What overnight interest compounds to between two dates, less one."""
        return self.discount_factor(start) / self.discount_factor(end) - 1

    def up_a_basis_point(self) -> ZeroCurve:
        return replace(self, nodes=tuple(ZeroNode(day, rate + BASIS_POINT) for day, rate in self.nodes))


class CouponPeriod(NamedTuple):
    start: date
    end: date
    paid: date


@dataclass(frozen=True)
class OvernightSwap:
    """A swap of SOFR against a fixed rate from spot, both legs annual, ACT/360 and paid two
    business days after each period."""
    label: str
    periods: tuple[CouponPeriod, ...]

    @classmethod
    def between(cls, label: str, unadjusted: list[date]) -> OvernightSwap:
        """The swap whose periods run between the dates `unadjusted`, before adjustment."""
        days = [sifma.modified_following(day) for day in unadjusted]
        return cls(label, tuple(CouponPeriod(start, end, sifma.business_days_after(end, PAYMENT_LAG_DAYS))
                                for start, end in zip(days, days[1:])))

    @classmethod
    def of_years(cls, years: int, spot: date) -> OvernightSwap:
        """Its periods roll back from the tenor's end, before that is adjusted."""
        end = sifma.add_months(spot, 12 * years)
        return cls.between(f'{years}Y', [spot] + [sifma.add_months(end, -12 * left) for left in reversed(range(years))])

    @property
    def node_date(self) -> date:
        """Its last payment."""
        return self.periods[-1].paid

    def quote(self, curve: ZeroCurve) -> float:
        """The fixed rate at which the swap is worth nothing."""
        floating = sum(curve.growth(start, end) * curve.discount_factor(paid) for start, end, paid in self.periods)
        annuity = sum(year_fraction(start, end) * curve.discount_factor(paid) for start, end, paid in self.periods)
        return floating / annuity


@dataclass(frozen=True)
class SofrFuture:
    """A three-month contract, whose window runs from `start` up to `end`."""
    start: date
    end: date
    convexity: float

    @property
    def label(self) -> str:
        """Its exchange code, such as SR3Z6."""
        return f'SR3{MONTH_CODES[self.start.month]}{self.start.year % 10}'

    @property
    def instrument_id(self) -> str:
        return f'CME-{self.label}'

    @property
    def last_trade(self) -> date:
        """The last business day before the window's end, whose SOFR is the last it reads."""
        return sifma.business_day_on_or_before(self.end - sifma.DAY)

    @property
    def node_date(self) -> date:
        """Where its last rate ends: the window's end, or the business day after."""
        return sifma.business_day_on_or_after(self.end)

    def quote(self, curve: ZeroCurve) -> float:
        """100 less the window's compounded rate and the convexity, in per cent."""
        compounded = 1.0
        # A rate stands until the next business day; a window may start or end inside that.
        day = sifma.business_day_on_or_before(self.start)
        while day < self.end:
            following = sifma.business_days_after(day, 1)
            rate = float(SOFR) if day < curve.origin else curve.growth(day, following) / year_fraction(day, following)
            compounded *= 1 + rate * year_fraction(max(day, self.start), min(following, self.end))
            day = following
        rate = (compounded - 1) / year_fraction(self.start, self.end)
        return 100 * (1 - rate - self.convexity)


def convexity_adjustment(start: date, end: date, today: date) -> float:
    """How far a future's rate is above the forward, by Ho and Lee: half the volatility
    squared, times the years to the window's start and to its end."""
    years_to = [max(0, (day - today).days) / 365 for day in (start, end)]
    return round(0.5 * RATE_VOLATILITY ** 2 * years_to[0] * years_to[1], RATE_DECIMALS)


def quarterly_windows(today: date) -> list[tuple[date, date]]:
    """The windows of the strip's contracts, from the one `today` is in."""
    starts = [sifma.nth_weekday(year, month, WEDNESDAY, 3)
              for year in range(today.year - 1, today.year + CONTRACT_COUNT // 4 + 2) for month in MONTH_CODES]
    return [(start, end) for start, end in zip(starts, starts[1:]) if end > today][:CONTRACT_COUNT]


@dataclass(frozen=True)
class SofrMarket:
    """The curve on its first day, and the instruments quoted on it."""
    curve: ZeroCurve
    week_swap: OvernightSwap
    futures: tuple[SofrFuture, ...]
    swaps: tuple[OvernightSwap, ...]

    @classmethod
    def on(cls, today: date) -> SofrMarket:
        """The market of a curve starting `today`, a business day or not."""
        spot = sifma.business_days_after(today, SPOT_LAG_DAYS)
        week_swap = OvernightSwap.between('1W', [spot, spot + timedelta(days=7)])
        futures = tuple(SofrFuture(start, end, convexity_adjustment(start, end, today))
                        for start, end in quarterly_windows(today))
        swaps = tuple(OvernightSwap.of_years(years, spot) for years in SWAP_YEARS)
        # The fit leaves out a contract that ends too near the one-week swap, and one whose
        # last rate was before today.
        kept = [future.node_date for future in futures if future.last_trade >= today
                and abs((future.node_date - week_swap.node_date).days) >= CONTRACT_MIN_GAP_DAYS]
        days = sorted([week_swap.node_date, *kept, *(swap.node_date for swap in swaps)])
        curve = ZeroCurve(today, tuple(ZeroNode(day, market_zero_rate((day - today).days / 365)) for day in days))
        return cls(curve, week_swap, futures, swaps)

    def move_per_basis_point(self, instrument: OvernightSwap | SofrFuture) -> float:
        """How far the instrument's quote moves as every zero rate rises a basis point."""
        return instrument.quote(self.curve.up_a_basis_point()) - instrument.quote(self.curve)
