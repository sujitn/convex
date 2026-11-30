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
from decimal import Decimal as D, getcontext, localcontext

import perpetual_quote_reference as perpetual
import workout_quotation_reference as workout

PRECISION = 80
getcontext().prec = PRECISION

ROOT = pathlib.Path(__file__).resolve().parents[2]
FIXTURE = ROOT / "crates/convex-analytics/tests/fixtures/workout-yield-risk.json"
CALLABLES = ROOT / "tests/fixtures/library/workout-reference.json"

# Steps for the first and second differences: truncation of order step², rounding of
# order 10^-80 over the step's power.
FIRST_STEP = D("1e-24")
SECOND_STEP = D("1e-18")
BASIS_POINT = D("0.0001")


def number(value):
    """24 decimal places."""
    return str(value.quantize(D("1e-24")))


def risk(price, y):
    """The risk of `price`, a function of the yield, at `y`."""
    dirty = price(y)
    first = (price(y + FIRST_STEP) - price(y - FIRST_STEP)) / (2 * FIRST_STEP)
    second = (price(y + SECOND_STEP) - 2 * dirty + price(y - SECOND_STEP)) / (
        SECOND_STEP * SECOND_STEP
    )
    return {
        "dirty_per100": number(dirty),
        "modified_duration": number(-first / dirty),
        "convexity": number(second / dirty),
        "dv01_per100": number(-first * BASIS_POINT),
    }


def callables():
    reference = json.loads(CALLABLES.read_text())
    records = []
    for case in reference["cases"]:
        terms = case["bond"]["terms"]
        settlement = workout.day(case["context"]["settlement"])
        cash = workout.workout(terms, settlement, case["selection"])["cash"]
        face = D(terms["face_value"])
        convention = case["convention"]

        def price(y):
            return workout.dirty(cash, settlement, y, convention, face)

        records.append({"id": case["id"], **risk(price, D(case["decimal_yield"]))})
    return records


def perpetuals(quoted_bonds):
    records = []
    for bond in quoted_bonds:
        for case_record in bond["cases"]:
            case = perpetual_case(bond["name"], case_record)
            for quoted in case_record["price_to_worst"]:
                y = D(quoted["yield"])
                if y < perpetual.MIN_PERPETUITY_YIELD:
                    continue
                for path in case.workouts():

                    def price(moved, path=path):
                        return case.dirty(path, moved)

                    records.append(
                        {
                            "bond": bond["name"],
                            "settlement": case_record["settlement"],
                            "yield": quoted["yield"],
                            "workout": perpetual.label(path),
                            **risk(price, y),
                        }
                    )
    return records


def perpetual_case(name, record):
    """The perpetual reference's case for one of its records."""
    day = workout.day
    bonds = {
        "fixed": perpetual.Bond("fixed", D("0.065"), None),
        "reset": perpetual.Bond(
            "reset", D("0.07"), {"first_reset": perpetual.FIRST_CALL, "interval_months": 60}
        ),
    }
    held = None if record["held_benchmark"] is None else D(record["held_benchmark"])
    fixings = {day(f["observation_date"]): D(f["rate"]) for f in record["fixings"]}
    return perpetual.Case(
        bonds[name],
        day(record["trade_date"]),
        day(record["settlement"]),
        day(record["horizon"]),
        fixings,
        held,
    )


def build():
    # The perpetual reference's own quotes, at its own precision, name the cases; its tail
    # is then summed far past that precision for the differences.
    with localcontext() as context:
        context.prec = 60
        quoted_bonds = perpetual.build()["bonds"]
    perpetual.TAIL_PRECISION = D("1e-75")
    with localcontext() as context:
        context.prec = PRECISION
        return {
            "generator": "tests/scripts/workout_yield_risk_reference.py",
            "callables": callables(),
            "perpetuals": perpetuals(quoted_bonds),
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
