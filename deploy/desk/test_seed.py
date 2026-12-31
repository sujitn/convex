"""The desk demo's seed on awkward launch dates (stdlib only).

    python3 -m unittest discover -s deploy/desk -p "test_*.py"

The curve quotes are checked against the independent scripts the server's own curves are, on
their own dates and in Decimal.
"""
import json
import sys
import tempfile
import unittest
from datetime import date, datetime, timezone
from decimal import Decimal
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
sys.path.insert(0, str(Path(__file__).resolve().parents[2] / 'tests' / 'scripts'))
import cross_currency_reference as reference_dates  # noqa: E402
import curve_swap_periods_reference as reference_swaps  # noqa: E402
import futures_curve_reference as reference_futures  # noqa: E402
import seed  # noqa: E402
import sofr_curve  # noqa: E402

CALENDAR = reference_futures.CALENDAR


def launch(at: str) -> datetime:
    return datetime.fromisoformat(at).replace(tzinfo=timezone.utc)


class LaunchDates(unittest.TestCase):
    def test_a_launch_settles_the_next_business_day_on_the_fixings_published(self):
        for at, settlement, last_fixing in [
            # SOFR is published at 13:00 UTC on the next business day.
            ('2026-12-30T12:59', '2026-12-31', '2026-12-28'),
            ('2026-12-30T13:00', '2026-12-31', '2026-12-29'),
            # A Saturday, and the Monday after: Friday's is due on Monday.
            ('2027-01-09T15:00', '2027-01-11', '2027-01-07'),
            ('2027-01-11T09:00', '2027-01-12', '2027-01-07'),
            ('2027-01-11T13:00', '2027-01-12', '2027-01-08'),
            # A holiday, and the evening before one.
            ('2027-01-18T15:00', '2027-01-19', '2027-01-14'),
            ('2027-12-23T23:59', '2027-12-27', '2027-12-22'),
        ]:
            with self.subTest(at), tempfile.TemporaryDirectory() as work:
                made = seed.generate(Path(work), launch(at))
                held = [fixing['key']['observation_date'] for fixing in json.loads((Path(work) / 'seed.json').read_text())['fixings']]
                feed = json.loads((Path(work) / 'feed.json').read_text())
                self.assertEqual(made.settlement.isoformat(), settlement)
                self.assertEqual((held[-1], feed['fixings']['last_observation']), (last_fixing, last_fixing))
                self.assertTrue(all(reference_futures.is_business_day(date.fromisoformat(day)) for day in held))


class CurveInstruments(unittest.TestCase):
    def test_the_strip_starts_at_the_contract_in_its_window(self):
        for today, first, last in [('2026-12-30', 'SR3Z6', 'SR3U9'),
                                   ('2027-03-16', 'SR3Z6', 'SR3U9'),
                                   ('2027-03-17', 'SR3H7', 'SR3Z9')]:
            with self.subTest(today):
                futures = sofr_curve.SofrMarket.on(date.fromisoformat(today)).futures
                self.assertEqual((futures[0].label, futures[-1].label, len(futures)), (first, last, 12))

    def test_a_contract_the_fit_leaves_out_has_no_node(self):
        for today, front, has_node in [
            ('2026-12-30', 'SR3Z6', True),
            # The one-week swap pays last on the 22nd, five days after the contract ends.
            ('2027-03-09', 'SR3Z6', False),
            ('2027-03-16', 'SR3Z6', True),
            # Its last rate was Monday's: this is Juneteenth, and its window ends the day after.
            ('2029-06-19', 'SR3H9', False),
        ]:
            with self.subTest(today):
                market = sofr_curve.SofrMarket.on(date.fromisoformat(today))
                node_days = [node.day for node in market.curve.nodes]
                self.assertEqual(market.futures[0].label, front)
                self.assertEqual(market.futures[0].node_date in node_days, has_node)
                self.assertEqual(len(node_days), 20 if has_node else 19)

    def test_the_quotes_are_the_independent_scripts_on_the_same_curve(self):
        # On a weekday, a Saturday, the day before a roll, and with a window that ends on a holiday.
        for today in ('2026-12-30', '2027-01-09', '2027-03-16', '2027-06-17'):
            market = sofr_curve.SofrMarket.on(date.fromisoformat(today))
            origin = market.curve.origin
            curve = reference_swaps.Curve(origin)
            curve.nodes = [(Decimal((node.day - origin).days) / 365, Decimal(node.zero_rate)) for node in market.curve.nodes]

            def rate(day: date) -> Decimal:
                following = reference_futures.next_business_day(day)
                return Decimal(sofr_curve.SOFR) if day < origin else \
                    curve.growth(day, following) / reference_swaps.act_360(day, following)

            for future in market.futures:
                with self.subTest(today, future=future.label):
                    contract = reference_futures.Contract('SR3', f'{future.start:%Y-%m}')
                    settled = contract.settle([(rate(day), days) for day, days in contract.days.items()])
                    self.assertEqual((future.start, future.end, future.node_date), (contract.start, contract.end, contract.node))
                    self.assertAlmostEqual(future.quote(market.curve), float(100 * (1 - settled)) - 100 * future.convexity, delta=1e-10)

            dated = reference_swaps.Market({'reference_date': today, 'calendar': CALENDAR[0], 'end_of_month': False})
            week = reference_futures.Swap('1W', origin).years
            # The scripts' calendar ends before the longer swaps do.
            for swap, periods in [(market.week_swap, week)] + [
                    (swap, dated.periods(dated.swap(swap.label), 12)) for swap in market.swaps[:3]]:
                with self.subTest(today, swap=swap.label):
                    paid = [reference_dates.add_business_days(end, sofr_curve.PAYMENT_LAG_DAYS, CALENDAR) for _, end in periods]
                    fixed = Decimal(swap.quote(market.curve))
                    worth = sum((curve.growth(start, end) - fixed * reference_swaps.act_360(start, end)) * curve.discount(day)
                                for (start, end), day in zip(periods, paid))
                    self.assertEqual(swap.node_date, paid[-1])
                    self.assertAlmostEqual(float(worth), 0, delta=1e-12)


if __name__ == '__main__':
    unittest.main()
