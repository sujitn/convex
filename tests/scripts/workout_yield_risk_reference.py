#!/usr/bin/env python3
"""Independent reference for the yield risk of one workout path.

Writes crates/convex-analytics/tests/fixtures/workout-yield-risk.json. Python Decimal at 80
digits; it imports nothing from the library, only the two independent references whose
cash it differentiates. `--check` fails when the file on disk differs from what this
script writes.

For each path it gives the dirty price per 100 face at a dated yield, and from it
- the modified duration, minus the price's first derivative in the yield over the price;
- the convexity, its second derivative over the price;
- the DV01 per 100 face, its first derivative times 1bp, as a loss.

Each derivative is a central difference of the reference's own price at the yield moved
by a tiny step, at 80 digits: no derivative is taken by hand, and the perpetuity's tail
is summed term by term, so nothing here shares the library's closed forms.

- Callables: every case of tests/fixtures/library/workout-reference.json, a stepped,
  amortizing bond with a call and a put, at each of its yields and compoundings, on its
  maturity, call and put paths, priced by workout_quotation_reference.py.
- Perpetuals: each case of perpetual_quote_reference.py at each of its yields at or above
  1bp, on each call it quotes and the perpetuity.
"""

import argparse
import json
import pathlib
import sys
from decimal import Decimal as D, getcontext

import perpetual_quote_reference as perpetual
import workout_quotation_reference as workout

ROOT = pathlib.Path(__file__).resolve().parents[2]
FIXTURE = ROOT / "crates/convex-analytics/tests/fixtures/workout-yield-risk.json"
CALLABLES = ROOT / "tests/fixtures/library/workout-reference.json"

# One step for both differences at 80 digits: truncation of order step², rounding of
# order 10^-80 over step².
getcontext().prec = 80
STEP = D("1e-18")
BASIS_POINT = D("0.0001")
# The perpetuity's tail is summed far past the perpetual reference's own precision.
perpetual.TAIL_PRECISION = D("1e-75")


def risk(price, y):
    """The risk of `price`, a function of the yield, at `y`."""
    dirty, up, down = price(y), price(y + STEP), price(y - STEP)
    first = (up - down) / (2 * STEP)
    second = (up - 2 * dirty + down) / (STEP * STEP)
    return {
        "dirty_per100": perpetual.number(dirty),
        "modified_duration": perpetual.number(-first / dirty),
        "convexity": perpetual.number(second / dirty),
        "dv01_per100": perpetual.number(-first * BASIS_POINT),
    }


def callables():
    records = []
    for case in json.loads(CALLABLES.read_text())["cases"]:
        terms = case["bond"]["terms"]
        settlement = workout.day(case["context"]["settlement"])
        cash = workout.workout(terms, settlement, case["selection"])["cash"]
        face = D(terms["face_value"])
        convention = case["convention"]
        price = lambda y: workout.dirty(cash, settlement, y, convention, face)  # noqa: E731
        records.append({"id": case["id"], **risk(price, D(case["decimal_yield"]))})
    return records


def perpetuals():
    records = []
    for bond, quoted in perpetual.cases():
        for case, _, yields in quoted:
            for y in (y for y in yields if y >= perpetual.MIN_PERPETUITY_YIELD):
                for path in case.workouts():
                    records.append(
                        {
                            "bond": bond.name,
                            "settlement": case.settlement.isoformat(),
                            "yield": str(y),
                            "workout": perpetual.label(path),
                            **risk(lambda moved: case.dirty(path, moved), y),
                        }
                    )
    return records


def build():
    return {
        "generator": "tests/scripts/workout_yield_risk_reference.py",
        "callables": callables(),
        "perpetuals": perpetuals(),
    }


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--check", action="store_true")
    args = parser.parse_args()
    text = json.dumps(build(), indent=2) + "\n"
    if args.check:
        if FIXTURE.read_text() != text:
            print(f"{FIXTURE} differs from the reference", file=sys.stderr)
            return 1
        return 0
    FIXTURE.write_text(text)
    return 0


if __name__ == "__main__":
    sys.exit(main())
