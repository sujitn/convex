#!/usr/bin/env python3
"""Independent reference for a floating rate note's price and quote risk at a margin.

Writes tests/fixtures/library/frn-rate-risk.json: `price_with_quote_risk`, `quote_risk` and
calibration-graph `product_risk` requests for two fictional two-year quarterly notes, one compounding an overnight rate in
arrears (two-day lookback, paid two business days late), one paying a term rate fixed two
business days before each period. Python Decimal at 60 digits; it imports only the
calendar helpers of floating_workout_reference.py, nothing from the library. `--check`
fails when the file on disk differs from what this script writes; after writing, `python3
tools/fixtures.py pack tests/fixtures/library/frn-rate-risk.json` updates the archive.

The curves are flat: the projection curve in continuous zeros, the discount curve in
discount factors (log-linear) or in continuous zeros; or both curves flat-forward,
piecewise-constant or monotone-convex, which on flat curves price the same, so those
cases show that the joint move rebuilds each curve in its own method. A forecast overnight or term rate
over [start, end) is (exp(z_p * t365) - 1) / t360; cash at a payment date is discounted
to settlement at exp(-(z_d + margin) * t365). Each note's
- margin risk (CS01) moves the margin a basis point either side;
- rate risk (DV01) moves both curves' zeros a basis point either side together at the
  same margin, re-projecting every rate not yet published.
Both are half the change in the price per 100 face, for a position of 100 face.
"""

import argparse
import json
import pathlib
import sys
from datetime import date, timedelta
from decimal import Decimal as D, getcontext

import floating_workout_reference as floating

ROOT = pathlib.Path(__file__).resolve().parents[2]
FIXTURE = ROOT / "tests/fixtures/library/frn-rate-risk.json"
getcontext().prec = 60

VALUATION = date(2024, 10, 23)
SETTLEMENT = date(2024, 10, 25)
START, END = date(2024, 7, 15), date(2026, 7, 15)
FACE = D(1000)
SPREAD = D("0.0045")
MARGIN = D("0.0050")
Z_DISCOUNT, Z_PROJECTION = D("0.039"), D("0.040")
FIXED_RATE = D("0.0431")
BUMP = D("0.0001")
HOLIDAYS = ["2024-11-28", "2024-12-25", "2025-01-01", "2025-01-20", "2025-02-17",
            "2025-05-26", "2025-07-04", "2025-09-01", "2025-11-27", "2025-12-25",
            "2026-01-01", "2026-01-19", "2026-02-16", "2026-05-25", "2026-07-03"]
CALENDAR = dict(weekend_days=[5, 6], holidays=HOLIDAYS)
ROLES = ("payment", "reset", "observation", "exercise")
SNAPSHOT = "synthetic-frn-rate-risk"
MODEL = "synthetic.frn.rate.risk.v1"
DISCOUNT = dict(id="FRN.DISCOUNT", version="r3")
PROJECTION = dict(id="FRN.PROJECTION", version="r5")


def periods(end):
    """Quarterly accrual periods to `end`, unadjusted."""
    result, a = [], START
    while a < end:
        month = a.month + 3
        b = date(a.year + (month - 1) // 12, (month - 1) % 12 + 1, a.day)
        result.append((a, b))
        a = b
    return result


def payment(end, delay):
    moved = floating.offset(end, {"BusinessDays": delay}, CALENDAR)
    return floating.adjust(moved, "Following", CALENDAR)


def forecast(start, end, z_projection):
    return ((z_projection * floating.fraction(start, end, "Act365Fixed")).exp() - 1) / floating.fraction(start, end)


def rate(observation, start, end, z_projection):
    """A published fixing up to the valuation date, otherwise the curve's forecast."""
    if observation <= VALUATION:
        if not floating.business(observation, CALENDAR):
            raise ValueError("observation on a holiday")
        return FIXED_RATE
    return forecast(start, end, z_projection)


def overnight_coupon(a, b, cutoff, z_projection, lookback):
    """Compounded in arrears over [a, b), accrued to `cutoff`, plus the simple spread."""
    factor, x = D(1), a
    while x < b:
        fixing_day = floating.adjust(x, "Preceding", CALENDAR)
        y = min(floating.next_business(fixing_day, CALENDAR), b)
        observed = floating.offset(fixing_day, {"BusinessDays": -lookback}, CALENDAR)
        observed_end = floating.next_business(observed, CALENDAR)
        right = min(y, cutoff)
        if right > x:
            factor *= 1 + rate(observed, observed, observed_end, z_projection) * floating.fraction(x, right)
        x = y
    return FACE * (factor - 1) + FACE * SPREAD * floating.fraction(a, cutoff)


def term_coupon(a, b, cutoff, z_projection):
    """The term rate fixed two business days before the period, plus the spread."""
    observed = floating.offset(a, {"BusinessDays": -2}, CALENDAR)
    return FACE * (rate(observed, a, b, z_projection) + SPREAD) * floating.fraction(a, cutoff)


def cash(note, z_projection):
    """Every flow paid after settlement, and the accrued at settlement."""
    flows, accrued, end = [], D(0), note["end"]
    for a, b in periods(end):
        pay = payment(b, note["delay"])
        if pay <= SETTLEMENT:
            continue
        if note["kind"] == "overnight":
            coupon = lambda cut: overnight_coupon(a, b, cut, z_projection, 2)
        else:
            coupon = lambda cut: term_coupon(a, b, cut, z_projection)
        flows.append((pay, coupon(b)))
        if a < SETTLEMENT < b:
            accrued = coupon(SETTLEMENT)
    flows.append((payment(end, note["delay"]), FACE))
    return flows, accrued


def dirty(flows, z):
    """Dirty price per 100 face of `flows` discounted to settlement at the rate `z`."""
    pv = sum((amount * (-z * floating.fraction(SETTLEMENT, pay, "Act365Fixed")).exp() for pay, amount in flows), D(0))
    return pv / FACE * 100


def expected(note, z_projection=Z_PROJECTION):
    flows, accrued = cash(note, z_projection)
    price = dirty(flows, Z_DISCOUNT + MARGIN)
    accrued = accrued / FACE * 100
    half = lambda f, h: (f(h) - f(-h)) / 2 * (BUMP / h)
    margin = lambda h: dirty(flows, Z_DISCOUNT + MARGIN + h)
    curves = lambda h: dirty(cash(note, z_projection + h)[0], Z_DISCOUNT + h + MARGIN)
    next_payment = min(pay for pay, _ in flows)
    return dict(
        dirty_per100=str(price), accrued_per100=str(accrued), clean_per100=str(price - accrued),
        cs01=str(half(margin, BUMP)), cs01_half=str(half(margin, BUMP / 2)),
        dv01=str(half(curves, BUMP)), dv01_half=str(half(curves, BUMP / 2)),
        years_to_next_payment=str(floating.fraction(SETTLEMENT, next_payment, "Act365Fixed")),
        price_absolute_bound="1e-11", risk_absolute_bound="1e-11")


# Continuous-zero curve methods with a source of their own, by case name.
METHODS = dict(flat_forward="FlatForward", piecewise_constant="PiecewiseConstant", monotone_convex="MonotoneConvex")


def curve(key, role, z, representation):
    # A monotone-convex curve derives its origin; its first pillar must be positive.
    pillars = (1.0, 5.0) if representation == "monotone_convex" else (0.0, 5.0)
    if representation == "discount_factors":
        nodes = [dict(pillar={"Tenor": t}, quote=dict(unit="DiscountFactor", value=float((-z * D(str(t))).exp())))
                 for t in pillars]
        shape = dict(representation="DiscountFactors", interpolation="LogLinear", source={"Nodes": nodes})
    else:
        nodes = [dict(pillar={"Tenor": t}, quote=dict(unit="DecimalRate", value=float(z))) for t in pillars]
        method = METHODS.get(representation)
        shape = dict(representation={"ZeroRates": {"compounding": "Continuous"}}, interpolation=method or "Linear",
                     source={method: dict(nodes=nodes)} if method else {"Nodes": nodes})
    return dict(key=key, reference_date=VALUATION.isoformat(), currency="USD", role=role, time_basis="Act365Fixed",
                extrapolation="Flat", calibration="Direct", dependencies=[], **shape)


def terms(note):
    end = note["end"]
    if note["kind"] == "overnight":
        coupon = dict(kind="overnight", index_id=note["index"], convention=dict(
            lookback_business_days=2, observation_shift=False, lockout_business_days=0))
    else:
        coupon = dict(kind="term", index_id=note["index"], fixing_offset={"BusinessDays": -2},
                      projection_day_count="Act360", reset_adjustment="Unadjusted",
                      resets=dict(start_date=START.isoformat(), end_date=end.isoformat(), frequency="Quarterly",
                                  stub_type="None", end_of_month=False, first_regular_date=None,
                                  penultimate_date=None))
    whole = lambda value: [dict(start=START.isoformat(), end=end.isoformat(), value=value)]
    return dict(
        schema_version=1, currency="USD", face_value=str(FACE), issue_date=START.isoformat(),
        calendars={role: "FRN." + role.upper() for role in ROLES}, coupon=coupon,
        coupon_principal="AccrualProfile", day_count="Act360", ex_coupon_accrual="SubtractCoupon",
        negative_coupons="Allow", principal_prices=[], redemption_multiplier="1", rounding="Unrounded",
        dates=dict(accrual_adjustment="Unadjusted", ex_coupon=None, fixing_offset=None, observation_offset=None,
                   payment_adjustment="Following", payment_delay={"BusinessDays": note["delay"]}),
        schedule=dict(start_date=START.isoformat(), end_date=end.isoformat(), frequency="Quarterly",
                      stub_type="ShortLast", end_of_month=False, first_regular_date=None, penultimate_date=None),
        settlement_adjustment="Following", settlement_lag={"BusinessDays": 2}, exercise=[],
        profiles=dict(coupon=whole("0"), spread=whole(str(SPREAD)), gearing=whole("1"), notional=whole(str(FACE))))


def inputs(note, representation):
    pins = {role: dict(id="FRN." + role.upper(), version=i + 1) for i, role in enumerate(ROLES)}
    fixings, publications, d = [], [], START - timedelta(days=10)
    while d < END:
        if not floating.business(d, CALENDAR):
            d += timedelta(days=1)
            continue
        publications.append(dict(index_id=note["index"], observation_date=d.isoformat(),
                                 expected_publication=d.isoformat() + "T16:00:00Z"))
        if d <= VALUATION:
            fixings.append(dict(index_id=note["index"], observation_date=d.isoformat(), rate=str(FIXED_RATE),
                                published_at=d.isoformat() + "T16:00:00Z", known_at=d.isoformat() + "T16:01:00Z",
                                revision=1, status="Final", source_id="FRN.ADMINISTRATOR"))
        d += timedelta(days=1)
    return pins, dict(
        calendars=[dict(pin=pin, **CALENDAR) for pin in pins.values()], helper_calendars=[], calibration=None,
        curves=[curve(DISCOUNT, dict(kind="Discount", collateral_currency="USD"), Z_DISCOUNT, representation),
                curve(PROJECTION, dict(kind="Projection", index_id=note["index"]), Z_PROJECTION,
                      representation if representation in METHODS else "zero_rates")],
        fixings=fixings, publications=publications)


def zero_basis_view(body):
    """`body` with its projection curve the zero-basis overnight view of its discount curve."""
    discount, projection = body["inputs"]["curves"]
    projection.update(dependencies=[DISCOUNT], source={"OvernightProjection": dict(
        discount=DISCOUNT, index_id=projection["role"]["index_id"])}, representation=discount["representation"],
        interpolation=discount["interpolation"])
    return body


def margin_key(note):
    return dict(factor=dict(family="credit_spread", target=dict(kind="instrument", instrument_id=note["id"]),
                            currency="USD", tenor="spot", quote_type="z_spread", basis="raw_quote",
                            convention_version=1, model_version=MODEL),
                coordinate=dict(kind="raw", input_id=note["id"], version=1), native_unit="DecimalRate",
                response="frozen_curves", unit="currency_per_bp")


def joint_key(discount=DISCOUNT, projection=PROJECTION):
    return dict(factor=dict(family="interest_rate", target=dict(
                    kind="curve_pair", discount_curve_id=discount["id"], discount_curve_version=discount["version"],
                    projection_curve_id=projection["id"], projection_curve_version=projection["version"]),
                    currency="USD", tenor="parallel", quote_type="joint_zero_rate", basis="zero_node",
                    convention_version=1, model_version=MODEL),
                coordinate=dict(kind="raw", input_id="joint_zero", version=1), native_unit="DecimalRate",
                response="frozen_curves", unit="currency_per_bp")


def request(note, representation, action, projection=PROJECTION):
    pins, resources = inputs(note, representation)
    context = dict(settlement=SETTLEMENT.isoformat(), on_payment="Exclude", overnight_accrual_cutoffs=[],
                   fixing=dict(valuation_date=VALUATION.isoformat(), known_at=VALUATION.isoformat() + "T18:00:00Z",
                               unpublished="Forecast", final_only=True))
    operation = dict(kind="bond", bond=dict(terms=terms(note), calendars=pins), context=context,
                     projection=projection, action=action)
    return dict(schema_version=1, inputs=resources, operation=operation)


MARGIN_METHOD = dict(kind="discount_spread", curve=DISCOUNT, role=dict(kind="collateral"), decimal_spread=float(MARGIN))


def risk_action(kind, **fields):
    """A risk action for 100 face, a basis point either side and half that."""
    return dict(kind=kind, position=dict(quantity="100", reference_quantity=str(FACE), quantity_unit="notional",
                                         currency="USD"),
                snapshot_id=SNAPSHOT,
                settings=dict(bump=float(BUMP), stability=dict(absolute=1e-6, relative=1e-4), policy_version=1),
                **fields)


def graph_request(note):
    """The joint zero risk through the calibration graph over the supplied curves."""
    body = request(note, "discount_factors", None)
    bond = body["operation"]
    product = dict(kind="bond", bond=bond["bond"], context=bond["context"], projection=bond["projection"],
                   method=MARGIN_METHOD)
    original = json.loads((ROOT / "tests/fixtures/library/cases.json").read_bytes())["cases"]
    controls = next(c["request"]["operation"]["controls"] for c in original if c["id"] == "curve.fit.dated")
    body["operation"] = dict(kind="calibration",
                             input=dict(rates=[], credit=[], cash=[], rate_context=None, controls=controls),
                             action=risk_action("product_risk", product=product, key=joint_key()))
    return body


NOTES = [dict(id="FRN.ARREARS", kind="overnight", index="USD.SUPPLIED.ON", delay=2, end=END),
         dict(id="FRN.ADVANCE", kind="term", index="USD.SUPPLIED.TERM", delay=0, end=END)]


def corpus():
    cases = []

    def add(identity, body, reference, error=None):
        cases.append(dict(id="frn_rate_risk." + identity, request=body, expected=reference, expected_error=error))

    def refuse(identity, body, field):
        add("refused." + identity, body, dict(field=field), "invalid_input")

    both = lambda note, method=MARGIN_METHOD: risk_action("price_with_quote_risk", method=method,
                                                          keys=[margin_key(note), joint_key()])
    for note in NOTES:
        reference = expected(note)
        name = note["kind"]
        for representation in ("discount_factors", "zero_rates", *METHODS):
            add(f"{name}.{representation}", request(note, representation, both(note)), reference)
        add(f"{name}.joint_only", request(note, "discount_factors", risk_action(
            "quote_risk", method=MARGIN_METHOD, key=joint_key())), reference)
        add(f"{name}.graph", graph_request(note), reference)
    arrears = NOTES[0]
    view = expected(arrears, Z_DISCOUNT)
    add("overnight.zero_basis_view", zero_basis_view(request(arrears, "discount_factors", both(arrears))), view)
    add("overnight.graph_zero_basis_view", zero_basis_view(graph_request(arrears)), view)
    # Its last coupon fixed before the valuation date, so no rate is projected.
    fixed_last = dict(NOTES[1], end=date(2025, 1, 15))
    add("term.last_coupon_fixed", request(fixed_last, "discount_factors", both(fixed_last)), expected(fixed_last))
    with_keys = lambda *keys: request(arrears, "discount_factors", risk_action(
        "price_with_quote_risk", method=MARGIN_METHOD, keys=list(keys)))
    refuse("other_discount_revision", with_keys(joint_key(discount=dict(DISCOUNT, version="r2"))),
           "joint zero risk")
    refuse("swapped_curves", with_keys(joint_key(discount=PROJECTION, projection=DISCOUNT)), "joint zero risk")
    by_yield = dict(kind="yield", decimal_rate=0.05, convention=dict(compounding="Quarterly", day_count="Act360"))
    refuse("yield_method", request(arrears, "discount_factors", risk_action(
        "quote_risk", method=by_yield, key=joint_key())), "joint zero risk")
    by_government = dict(MARGIN_METHOD, role=dict(kind="government", sovereign="US"))
    refuse("government_reference", request(arrears, "discount_factors", both(arrears, by_government)),
           "joint zero risk")
    other_index = request(fixed_last, "discount_factors", both(fixed_last))
    other_index["inputs"]["curves"][1]["role"]["index_id"] = "USD.SUPPLIED.OTHER"
    refuse("other_index_projection", other_index, "joint zero risk")
    refuse("no_keys", with_keys(), "keys")
    refuse("duplicate_keys", with_keys(joint_key(), joint_key()), "keys")
    fixed = request(arrears, "discount_factors", risk_action("quote_risk", method=MARGIN_METHOD, key=joint_key()),
                    projection=None)
    fixed["operation"]["bond"]["terms"]["coupon"] = dict(kind="fixed")
    profiles = fixed["operation"]["bond"]["terms"]["profiles"]
    profiles["coupon"][0]["value"], profiles["gearing"][0]["value"] = "0.04", "0"
    refuse("fixed_cash", fixed, "joint zero risk")
    return dict(schema_version=1, certified=False, cases=cases)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--check", action="store_true")
    is_check = parser.parse_args().check
    text = json.dumps(corpus(), sort_keys=True, separators=(",", ":")) + "\n"
    if is_check:
        if FIXTURE.read_text() != text:
            sys.exit(f"{FIXTURE.relative_to(ROOT)} differs from the reference")
        return
    FIXTURE.write_text(text)


if __name__ == "__main__":
    main()
