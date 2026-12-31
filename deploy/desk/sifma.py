"""The SIFMA calendar as the server's holds it, and dates moved on it (stdlib only)."""
from __future__ import annotations

from calendar import monthrange
from datetime import date, timedelta
from functools import lru_cache

DAY = timedelta(days=1)


def add_months(day: date, months: int) -> date:
    """`day` moved by whole months, to its month's last day where that month is shorter."""
    index = day.year * 12 + day.month - 1 + months
    year, month = index // 12, index % 12 + 1
    return date(year, month, min(day.day, monthrange(year, month)[1]))


def observed(day: date, saturday_to_friday: bool = False) -> date:
    """A fixed holiday on a Sunday is observed on the Monday after; one on a Saturday, on the
    Friday before if `saturday_to_friday`."""
    if day.weekday() == 5 and saturday_to_friday:
        return day - DAY
    return day + DAY if day.weekday() == 6 else day


def nth_weekday(year: int, month: int, weekday: int, nth: int) -> date:
    first = date(year, month, 1)
    return first + timedelta(days=(weekday - first.weekday()) % 7 + 7 * (nth - 1))


def last_weekday(year: int, month: int, weekday: int) -> date:
    last = add_months(date(year, month, 1), 1) - DAY
    return last - timedelta(days=(last.weekday() - weekday) % 7)


def easter(year: int) -> date:
    """Western Easter Sunday (the anonymous Gregorian computus)."""
    a, b, c = year % 19, year // 100, year % 100
    d, e = divmod(b, 4)
    g = (8 * b + 13) // 25
    h = (19 * a + b - d - g + 15) % 30
    i, k = divmod(c, 4)
    m = (32 + 2 * e + 2 * i - h - k) % 7
    days = h + m - 7 * ((a + 11 * h + 19 * m) // 433)
    month = (days + 90) // 25
    return date(year, month, (days + 33 * month + 19) % 32)


@lru_cache(maxsize=None)
def holidays(year: int) -> frozenset[date]:
    """The SIFMA holidays of `year`."""
    monday, thursday = 0, 3
    days = {observed(date(year, 1, 1)), nth_weekday(year, 1, monday, 3), nth_weekday(year, 2, monday, 3),
            easter(year) - timedelta(days=2), last_weekday(year, 5, monday),
            observed(date(year, 7, 4), saturday_to_friday=True),
            nth_weekday(year, 9, monday, 1), nth_weekday(year, 10, monday, 2), observed(date(year, 11, 11)),
            nth_weekday(year, 11, thursday, 4), observed(date(year, 12, 25), saturday_to_friday=True)}
    if year >= 2022:
        days.add(observed(date(year, 6, 19), saturday_to_friday=True))
    return frozenset(days)


def is_business_day(day: date) -> bool:
    return day.weekday() < 5 and day not in holidays(day.year)


def business_day_on_or_after(day: date) -> date:
    while not is_business_day(day):
        day += DAY
    return day


def business_day_on_or_before(day: date) -> date:
    while not is_business_day(day):
        day -= DAY
    return day


def business_days_after(day: date, count: int) -> date:
    """The `count`th business day after `day`, itself a business day or not."""
    for _ in range(count):
        day = business_day_on_or_after(day + DAY)
    return day


def modified_following(day: date) -> date:
    """`day`, or the next business day, or the one before where that is in the next month."""
    following = business_day_on_or_after(day)
    return following if following.month == day.month else business_day_on_or_before(day)
