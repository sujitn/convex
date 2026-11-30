#!/usr/bin/env python3
"""Independent reference for the explain of a book's P&L since its desk close.

Writes crates/convex-portfolio/tests/fixtures/pnl-explain.json. Python Decimal at 100
digits; it imports nothing from the library. `--check` fails when the file on disk differs
from what this script writes.

Each position held through the close, on the face held at both ends `F`, per 100 face:
- P&L       = F × (P1 − P0 + C) / 100, with P0 and P1 the dirty prices at the close and now
              and C the cash entitled between their settlement dates;
- carry     = F × (R − P0 + C) / 100, with R the dirty price at now's settlement on the
              close's yield (the rolled price); C alone when there is no rolled price;
- spread    = −F × S × Δs / 100, Δs the spread's move in bp, S its sensitivity at the
              close: CS01 for a Z-spread, DV01 for a G-spread; none when the two ends do not
              quote the same type of spread;
- rates     = −F × DV01 × Δy / 100 − spread, Δy the yield's move in bp;
- convexity = F × ½ × convexity × P0 × (Δy / 10000)² / 100;
- residual  = P&L less the four.
The yield is to maturity or to worst alike. A floating rate note's close records its
discount margin m and CS01 instead: its spread is −F × CS01 × Δm / 100, Δm in bp, and its
rates and convexity are zero. Each of the four is rounded nearest/even to 10 decimal places;
the residual is the P&L less the four as rounded. A position the close holds no risk for,
or with no level now of the kind the close recorded, is all residual. A position change is
`face − close face`, valued at the dirty price now.

The bonds behind the cases are a 5% semi-annual bullet with ten years to run, settled on a
coupon date so that every payment is a whole number of half years away:
- on its own yield y, P = Σ cf_k (1 + y/2)^-k;
- off a flat continuously compounded zero rate r plus a Z-spread z, P = Σ cf_k e^-(r+z)t_k,
  its yield solved to 1e-60.
DV01 = 1e-4 × Σ t_k cf_k (1 + y/2)^-(k+1), CS01 = 1e-4 × Σ t_k cf_k e^-(r+z)t_k and
convexity = Σ t_k (t_k + ½) cf_k (1 + y/2)^-(k+2) / P, all analytic.

The floating rate note is quarterly for five years, its coupons projected at a flat
continuously compounded rate r plus a 75bp quoted margin, discounted at r plus its
discount margin m: P = Σ cf_k e^-(r+m)t_k, CS01 = 1e-4 × Σ t_k cf_k e^-(r+m)t_k.
"""

import argparse
import json
import pathlib
import sys
from decimal import ROUND_HALF_EVEN, Decimal as D, getcontext

getcontext().prec = 100

FIXTURE = (
    pathlib.Path(__file__).resolve().parents[2]
    / "crates/convex-portfolio/tests/fixtures/pnl-explain.json"
)

COUPON = D(5)
PERIODS = 20
PART_PLACES = D("1e-10")
# The precision each input is written at: what a close or a quote would carry.
PRICE_PLACES = D("1e-12")
RATE_PLACES = D("1e-16")
BP_PLACES = D("1e-10")
RISK_PLACES = D("1e-14")


def cash_flows():
    return [(D(k) / 2, COUPON / 2 + (100 if k == PERIODS else 0)) for k in range(1, PERIODS + 1)]


def on_yield(y):
    """Price, DV01 and convexity per 100 face on the bond's own semi-annual yield."""
    v = 1 + y / 2
    price = sum(cf / v ** int(2 * t) for t, cf in cash_flows())
    dv01 = sum(t * cf / v ** (int(2 * t) + 1) for t, cf in cash_flows()) / 10000
    convexity = sum(t * (t + D("0.5")) * cf / v ** (int(2 * t) + 2) for t, cf in cash_flows()) / price
    return price, dv01, convexity


def off_curve(r, z_bp):
    """Price and CS01 per 100 face off a flat continuous zero rate plus a Z-spread."""
    rate = r + z_bp / 10000
    price = sum(cf * (-rate * t).exp() for t, cf in cash_flows())
    cs01 = sum(t * cf * (-rate * t).exp() for t, cf in cash_flows()) / 10000
    return price, cs01


def floater(r, m_bp):
    """Price and CS01 per 100 face of the quarterly floater at rate r and margin m."""
    coupon = (((r + D("0.0075")) / 4).exp() - 1) * 100
    rate = r + m_bp / 10000
    flows = [(D(k) / 4, coupon + (100 if k == 20 else 0)) for k in range(1, 21)]
    price = sum(cf * (-rate * t).exp() for t, cf in flows)
    cs01 = sum(t * cf * (-rate * t).exp() for t, cf in flows) / 10000
    return price, cs01


def solve_yield(price):
    """The semi-annual yield at which the bond is worth `price`, by Newton's method."""
    y = D("0.05")
    for _ in range(200):
        p, dv01, _ = on_yield(y)
        step = (p - price) / (dv01 * 10000)
        y += step
        if abs(step) < D("1e-60"):
            return y
    sys.exit("yield did not converge")


def q(value, places):
    return value.quantize(places, rounding=ROUND_HALF_EVEN)


def text(value):
    """A Decimal as the fixture writes it: no exponent, no trailing zeros."""
    value = value.normalize()
    if value == 0:
        return "0"
    return format(value, "f")


def holding(instrument_id, close_face, close_price, face, price, cash="0", close_risk=None, current=None):
    return {
        "instrument_id": instrument_id,
        "close_face": D(close_face),
        "close_dirty_price": None if close_price is None else D(close_price),
        "face": D(face),
        "dirty_price": None if price is None else D(price),
        "entitled_cash": None if cash is None else D(cash),
        "close_risk": close_risk,
        "current": current,
    }


def risk(y, dv01, convexity, spread=None, cs01=None):
    return {"yield": y, "dv01": dv01, "cs01": cs01, "convexity": convexity, "spread": spread}


def margin_risk(m_bp, cs01):
    return {"discount_margin_bp": m_bp, "cs01": cs01}


def levels(y, rolled, spread=None):
    return {"yield": y, "spread": spread, "rolled_dirty_price": rolled}


def margin_levels(m_bp, rolled):
    return {"discount_margin_bp": m_bp, "rolled_dirty_price": rolled}


def no_pnl_reason(h):
    """Why a position has no P&L since the close, or None when it has one."""
    close_face, face = h["close_face"], h["face"]
    if close_face == 0:
        return "added_since_close"
    if face == 0:
        return "removed_since_close"
    if (close_face < 0) != (face < 0):
        return "side_changed"
    if h["close_dirty_price"] is None:
        return "unvalued_at_close"
    if h["dirty_price"] is None:
        return "unvalued_now"
    if h["entitled_cash"] is None:
        return "cash_not_projected"
    return None


def explain(h):
    """One position's explain, or why it has no P&L."""
    close_face, face = h["close_face"], h["face"]
    change = face - close_face
    position_change = None
    if change != 0:
        value = None if h["dirty_price"] is None else q(change * h["dirty_price"] / 100, PART_PLACES)
        position_change = {"face": change, "value": value}
    held = None
    reason = no_pnl_reason(h)
    if reason is None:
        f = min(close_face, face, key=abs)
        p0, p1, c = h["close_dirty_price"], h["dirty_price"], h["entitled_cash"]
        pnl = f * (p1 - p0 + c) / 100
        zero = {"carry": D(0), "rates": D(0), "spread": D(0), "convexity": D(0)}
        at_close, now = h["close_risk"], h["current"]
        is_margin = lambda levels: levels is not None and "discount_margin_bp" in levels
        if at_close is None or now is None or is_margin(at_close) != is_margin(now):
            basis = {"unexplained": "no_risk_at_close" if at_close is None else "no_levels_now"}
            parts = zero
        elif is_margin(at_close):
            rolled = now["rolled_dirty_price"]
            carry = f * ((p0 if rolled is None else rolled) - p0 + c) / 100
            spread = -f * at_close["cs01"] * (now["discount_margin_bp"] - at_close["discount_margin_bp"]) / 100
            parts = {
                "carry": q(carry, PART_PLACES),
                "rates": D(0),
                "spread": q(spread, PART_PLACES),
                "convexity": D(0),
            }
            basis = {"spread_type": "discount_margin", "is_carry_cash_only": rolled is None}
        else:
            rolled = now["rolled_dirty_price"]
            carry = f * ((p0 if rolled is None else rolled) - p0 + c) / 100
            dy_bp = (now["yield"] - at_close["yield"]) * 10000
            spread_type, spread = None, D(0)
            s0, s1 = at_close["spread"], now["spread"]
            if s0 is not None and s1 is not None and s0["type"] == s1["type"]:
                sensitivity = at_close["cs01"] if s0["type"] == "z_spread" else at_close["dv01"]
                if sensitivity is not None:
                    spread_type = s0["type"]
                    spread = -f * sensitivity * (s1["bp"] - s0["bp"]) / 100
            rates = -f * at_close["dv01"] * dy_bp / 100 - spread
            convexity = f * at_close["convexity"] * p0 * (dy_bp / 10000) ** 2 / 200
            parts = {
                "carry": q(carry, PART_PLACES),
                "rates": q(rates, PART_PLACES),
                "spread": q(spread, PART_PLACES),
                "convexity": q(convexity, PART_PLACES),
            }
            basis = {"spread_type": spread_type, "is_carry_cash_only": rolled is None}
        residual = pnl - sum(parts.values())
        held = {
            "held_face": f, "pnl": pnl, "entitled_cash": f * c / 100,
            **parts, "residual": residual, "basis": basis,
        }
    return {
        "instrument_id": h["instrument_id"],
        "held": held,
        "no_pnl_reason": reason,
        "position_change": position_change,
    }


def book(name, holdings):
    positions = [explain(h) for h in holdings]
    held = [p["held"] for p in positions if p["held"] is not None]
    totals = {part: sum((h[part] for h in held), D(0)) for part in ("carry", "rates", "spread", "convexity")}
    pnl = sum((h["pnl"] for h in held), D(0))
    cash = sum((h["entitled_cash"] for h in held), D(0))
    return {
        "name": name,
        "holdings": holdings,
        "expected": {
            "pnl": pnl,
            "entitled_cash": cash,
            **totals,
            "residual": pnl - sum(totals.values()),
            "excluded_count": len(positions) - len(held),
            "unexplained_count": sum(1 for h in held if "unexplained" in h["basis"]),
            "positions": positions,
        },
    }


def quoted_bullet(y):
    price, dv01, convexity = on_yield(y)
    return q(price, PRICE_PLACES), q(dv01, RISK_PLACES), q(convexity, RISK_PLACES)


def cases():
    out = []
    # Nothing moves: nothing is explained and nothing is left.
    y0 = D("0.045")
    p0, dv01, convexity = quoted_bullet(y0)
    y0 = q(y0, RATE_PLACES)
    still = holding(
        "STILL", "1000000", p0, "1000000", p0,
        close_risk=risk(y0, dv01, convexity, {"type": "z_spread", "bp": D("80")}, dv01),
        current=levels(y0, p0, {"type": "z_spread", "bp": D("80")}),
    )
    out.append(book("nothing_moves", [still]))

    # A parallel move of the bond's own yield, up and down 10bp, long and short: rates and
    # convexity, the residual of the third order.
    moved = []
    for name, face, shift in [("UP_LONG", "5000000", "0.001"), ("DOWN_SHORT", "-3000000", "-0.001")]:
        y1 = y0 + D(shift)
        p1 = q(on_yield(y1)[0], PRICE_PLACES)
        moved.append(holding(
            name, face, p0, face, p1,
            close_risk=risk(y0, dv01, convexity),
            current=levels(q(y1, RATE_PLACES), p0),
        ))
    out.append(book("yield_moves", moved))

    # A Z-spread move off an unchanged zero curve: spread, and rates only of the second
    # order, against a curve move at an unchanged Z-spread: rates.
    r, z0 = D("0.04"), D("80")
    zp0, cs01 = off_curve(r, z0)
    zy0 = solve_yield(zp0)
    _, zdv01, zconvexity = on_yield(zy0)
    at_close = risk(
        q(zy0, RATE_PLACES), q(zdv01, RISK_PLACES), q(zconvexity, RISK_PLACES),
        {"type": "z_spread", "bp": z0}, q(cs01, RISK_PLACES),
    )
    curve_moves = []
    for name, r1, z1 in [("WIDER", r, D("85")), ("CURVE_UP", r + D("0.0005"), z0)]:
        zp1 = off_curve(r1, z1)[0]
        curve_moves.append(holding(
            name, "2000000", q(zp0, PRICE_PLACES), "2000000", q(zp1, PRICE_PLACES),
            close_risk=at_close,
            current=levels(q(solve_yield(zp1), RATE_PLACES), q(zp0, PRICE_PLACES), {"type": "z_spread", "bp": z1}),
        ))
    out.append(book("z_spread_and_curve_moves", curve_moves))

    # A G-spread 5bp wider on an unchanged benchmark: all spread, at DV01.
    y1 = y0 + D("0.0005")
    out.append(book("g_spread_moves", [holding(
        "G_WIDER", "1000000", p0, "1000000", q(on_yield(y1)[0], PRICE_PLACES),
        close_risk=risk(y0, dv01, convexity, {"type": "g_spread", "bp": D("42.5")}),
        current=levels(q(y1, RATE_PLACES), p0, {"type": "g_spread", "bp": D("47.5")}),
    )]))

    # A coupon between the two settlement dates, the yield unchanged: carry. The close
    # settles one 30/360 day before a coupon, its dirty price holding the coupon; now
    # settles on it, the coupon entitled. The rolled price is now's price at the close's
    # yield.
    before = q((p0 + COUPON / 2) * (1 + y0 / 2) ** (-D(1) / 180), PRICE_PLACES)
    out.append(book("coupon_between", [holding(
        "COUPON", "1000000", before, "1000000", p0, cash="2.5",
        close_risk=risk(y0, dv01, convexity),
        current=levels(y0, p0),
    )]))

    # Spreads of different types at the two ends: no spread split, the whole move is rates.
    out.append(book("spread_type_changed", [holding(
        "KIND", "1000000", p0, "1000000", q(on_yield(y1)[0], PRICE_PLACES),
        close_risk=risk(y0, dv01, convexity, {"type": "z_spread", "bp": D("80")}, dv01),
        current=levels(q(y1, RATE_PLACES), p0, {"type": "g_spread", "bp": D("47.5")}),
    )]))

    # No rolled price: carry is the cash alone.
    out.append(book("no_rolled_price", [holding(
        "UNROLLED", "1000000", before, "1000000", p0, cash="2.5",
        close_risk=risk(y0, dv01, convexity),
        current=levels(y0, None),
    )]))

    # A yield 1e-15 apart, as two binary64 readings of one level may be: the convexity
    # part rounds to zero, and nothing is refused.
    out.append(book("tiny_move", [holding(
        "TINY", "1000000", p0, "1000000", p0,
        close_risk=risk(y0, dv01, convexity),
        current=levels(y0 + D("1e-15"), p0),
    )]))

    # A floating rate note's margin 5bp wider on unchanged curves: spread, by its CS01, the
    # residual of the second order. The curves 25bp higher at an unchanged margin move its
    # coupons and its discounting together: no part, all residual.
    fr, m0 = D("0.04"), D("60")
    fp0, fcs01 = floater(fr, m0)
    at_close = margin_risk(m0, q(fcs01, RISK_PLACES))
    margin_moves = []
    for name, r1, m1 in [("MARGIN_WIDER", fr, D("65")), ("CURVES_UP", fr + D("0.0025"), m0)]:
        margin_moves.append(holding(
            name, "4000000", q(fp0, PRICE_PLACES), "4000000", q(floater(r1, m1)[0], PRICE_PLACES),
            close_risk=at_close, current=margin_levels(m1, q(fp0, PRICE_PLACES)),
        ))
    # A close on a margin read now on a yield: no level of the kind the close recorded.
    margin_moves.append(holding(
        "KIND_CHANGED", "1000000", q(fp0, PRICE_PLACES), "1000000", q(fp0, PRICE_PLACES),
        close_risk=at_close, current=levels(y0, q(fp0, PRICE_PLACES)),
    ))
    out.append(book("discount_margin_moves", margin_moves))

    # Positions the explain cannot split, and ones with no P&L, beside one it can.
    out.append(book("mixed", [
        holding("FRN", "1000000", "100.25", "1000000", "100.5"),
        holding("NO_LEVELS", "1000000", p0, "1000000", p0, close_risk=risk(y0, dv01, convexity)),
        holding("GROWN", "1000000", p0, "1500000", q(on_yield(y1)[0], PRICE_PLACES),
                close_risk=risk(y0, dv01, convexity), current=levels(q(y1, RATE_PLACES), p0)),
        holding("ADDED", "0", None, "2000000", "99.5", cash=None),
        holding("SOLD", "1000000", "101", "0", "101.5", cash=None),
        holding("FLIPPED", "1000000", "101", "-500000", "101.5", cash=None),
        holding("UNVALUED", "1000000", "101", "1000000", None, cash=None),
    ]))
    return out


def encode(value):
    if isinstance(value, D):
        return text(value)
    if isinstance(value, dict):
        return {k: encode(v) for k, v in value.items()}
    if isinstance(value, list):
        return [encode(v) for v in value]
    return value


def render():
    fixture = {
        "description": "P&L since a desk close, explained; written by tests/scripts/pnl_explain_reference.py",
        "cases": encode(cases()),
    }
    return json.dumps(fixture, indent=1) + "\n"


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--check", action="store_true", help="fail when the fixture differs")
    args = parser.parse_args()
    rendered = render()
    if args.check:
        if not FIXTURE.exists() or FIXTURE.read_text() != rendered:
            sys.exit(f"{FIXTURE} differs from what this script writes")
        return
    FIXTURE.write_text(rendered)


if __name__ == "__main__":
    main()
