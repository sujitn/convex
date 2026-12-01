//! The explain of a book's P&L since its close, against
//! `tests/scripts/pnl_explain_reference.py`'s independent fixture, and against the
//! library's own yield, DV01 and convexity for a real bond.

use std::str::FromStr;

use convex_analytics::bond_quote::yield_risk;
use convex_analytics::pricing::price_from_mark;
use convex_bonds::instruments::FixedRateBond;
use convex_core::types::{Date, Frequency, Mark, Spread, SpreadType};
use convex_portfolio::pnl_explain::{
    explain_pnl_since_close, CloseMarginRisk, CloseYieldRisk, ExplainBasis, ExplainHolding,
    HeldExplain, HoldingRisk, MarginNow, PnlExplain, PnlParts, PositionChange, UnexplainedReason,
    YieldNow,
};
use convex_portfolio::pnl_since_close::{HeldPnl, HoldingSinceClose, NoPnlReason};
use convex_portfolio::PortfolioError;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use serde_json::Value;

const FIXTURE: &str = include_str!("fixtures/pnl-explain.json");

/// A binary64 value exactly, as a close records it.
fn exact(value: f64) -> Decimal {
    Decimal::from_f64_retain(value).expect("finite")
}

fn decimal(value: &Value) -> Option<Decimal> {
    value
        .as_str()
        .map(|text| Decimal::from_str(text).expect("a decimal"))
}

/// The fixture's spread type: `z_spread` or `g_spread`.
fn spread_type(value: &Value) -> Option<SpreadType> {
    match value.as_str()? {
        "z_spread" => Some(SpreadType::ZSpread),
        "g_spread" => Some(SpreadType::GSpread),
        other => panic!("an unknown spread type {other}"),
    }
}

fn spread(value: &Value) -> Option<Spread> {
    if value.is_null() {
        return None;
    }
    Some(Spread::new(
        decimal(&value["bp"]).expect("basis points"),
        spread_type(&value["type"]).expect("a spread type"),
    ))
}

fn holding(value: &Value) -> ExplainHolding<'_> {
    let close_risk = &value["close_risk"];
    let current = &value["current"];
    ExplainHolding {
        since_close: HoldingSinceClose {
            instrument_id: value["instrument_id"].as_str().expect("an id"),
            close_face: decimal(&value["close_face"]).expect("a face"),
            close_dirty_price: decimal(&value["close_dirty_price"]),
            face: decimal(&value["face"]).expect("a face"),
            dirty_price: decimal(&value["dirty_price"]),
            entitled_cash: decimal(&value["entitled_cash"]),
        },
        risk: (!close_risk.is_null()).then(|| {
            let rolled_dirty_price = decimal(&current["rolled_dirty_price"]);
            let now = (!current.is_null()).then_some(current);
            match decimal(&close_risk["discount_margin_bp"]) {
                Some(margin_bps) => HoldingRisk::DiscountMargin {
                    at_close: CloseMarginRisk {
                        margin_bps,
                        cs01: decimal(&close_risk["cs01"]).expect("a CS01"),
                    },
                    now: now.map(|now| MarginNow {
                        margin_bps: decimal(&now["discount_margin_bp"]).expect("a margin"),
                        rolled_dirty_price,
                    }),
                },
                None => HoldingRisk::Yield {
                    at_close: CloseYieldRisk {
                        decimal_yield: decimal(&close_risk["yield"]).expect("a yield"),
                        spread: spread(&close_risk["spread"]),
                        dv01: decimal(&close_risk["dv01"]).expect("a DV01"),
                        cs01: decimal(&close_risk["cs01"]),
                        convexity: decimal(&close_risk["convexity"]).expect("a convexity"),
                    },
                    now: now.map(|now| YieldNow {
                        decimal_yield: decimal(&now["yield"]).expect("a yield"),
                        spread: spread(&now["spread"]),
                        rolled_dirty_price,
                    }),
                },
            }
        }),
    }
}

fn parts(value: &Value) -> PnlParts {
    let part = |name: &str| decimal(&value[name]).expect(name);
    PnlParts {
        carry: part("carry"),
        rates: part("rates"),
        spread: part("spread"),
        convexity: part("convexity"),
        residual: part("residual"),
    }
}

fn basis(value: &Value) -> ExplainBasis {
    if let Some(reason) = value.get("unexplained") {
        return ExplainBasis::Unexplained(
            serde_json::from_value::<UnexplainedReason>(reason.clone()).expect("a reason"),
        );
    }
    ExplainBasis::Risk {
        spread_type: serde_json::from_value(value["spread_type"].clone()).expect("a spread type"),
        is_carry_cash_only: value["is_carry_cash_only"].as_bool().expect("a flag"),
    }
}

fn expected_held(value: &Value, reason: &Value) -> Result<HeldExplain, NoPnlReason> {
    if value.is_null() {
        return Err(serde_json::from_value(reason.clone()).expect("a reason"));
    }
    Ok(HeldExplain {
        since_close: HeldPnl {
            held_face: decimal(&value["held_face"]).expect("a face"),
            pnl: decimal(&value["pnl"]).expect("a P&L"),
            entitled_cash: decimal(&value["entitled_cash"]).expect("a cash amount"),
        },
        parts: parts(value),
        basis: basis(&value["basis"]),
    })
}

fn expected_change(value: &Value) -> Option<PositionChange> {
    (!value.is_null()).then(|| PositionChange {
        face: decimal(&value["face"]).expect("a face"),
        value: decimal(&value["value"]),
    })
}

fn sum(parts: &PnlParts) -> Decimal {
    parts.carry + parts.rates + parts.spread + parts.convexity + parts.residual
}

#[test]
fn each_book_explains_as_the_reference_does() {
    let fixture: Value = serde_json::from_str(FIXTURE).expect("the fixture");
    let cases = fixture["cases"].as_array().expect("cases");
    assert_eq!(cases.len(), 10);
    for case in cases {
        let name = case["name"].as_str().expect("a name");
        let holdings: Vec<_> = case["holdings"]
            .as_array()
            .expect("holdings")
            .iter()
            .map(holding)
            .collect();
        let book = explain_pnl_since_close(&holdings).expect(name);
        let expected = &case["expected"];
        assert_eq!(
            book.pnl,
            decimal(&expected["pnl"]).expect("a P&L"),
            "{name}"
        );
        assert_eq!(
            book.entitled_cash,
            decimal(&expected["entitled_cash"]).expect("a cash amount"),
            "{name}"
        );
        assert_eq!(book.parts, parts(expected), "{name}");
        assert_eq!(sum(&book.parts), book.pnl, "{name}");
        let count = |field: &str| expected[field].as_u64().expect(field) as usize;
        assert_eq!(book.excluded_count(), count("excluded_count"), "{name}");
        assert_eq!(
            book.unexplained_count(),
            count("unexplained_count"),
            "{name}"
        );
        let positions = expected["positions"].as_array().expect("positions");
        assert_eq!(book.positions.len(), positions.len(), "{name}");
        for (position, want) in book.positions.iter().zip(positions) {
            let id = &position.instrument_id;
            assert_eq!(id, want["instrument_id"].as_str().expect("an id"), "{name}");
            assert_eq!(
                position.held,
                expected_held(&want["held"], &want["no_pnl_reason"]),
                "{name} {id}"
            );
            if let Ok(held) = &position.held {
                assert_eq!(sum(&held.parts), held.since_close.pnl, "{name} {id}");
            }
            assert_eq!(
                position.position_change,
                expected_change(&want["position_change"]),
                "{name} {id}"
            );
        }
    }
}

/// A 5% semi-annual 30/360 corporate settled between coupons, its yield moved by the
/// library itself: the explain's residual is of the third order in the move, so it grows
/// eightfold when the move doubles, and the risk it reads is the risk the runtime
/// publishes (`yield_risk`, from the same pricing).
#[test]
fn a_real_bonds_residual_is_of_the_third_order() {
    let date = |text: &str| Date::parse(text).expect("a date");
    let bond = FixedRateBond::builder()
        .cusip_unchecked("EXPLAIN01")
        .coupon_percent(5.0)
        .issue_date(date("2025-06-15"))
        .maturity(date("2035-06-15"))
        .us_corporate()
        .build()
        .expect("a bond");
    let settlement = date("2026-03-02");
    let priced = |ytm: Decimal| {
        price_from_mark(
            &bond,
            settlement,
            &Mark::Yield {
                value: ytm,
                frequency: Frequency::SemiAnnual,
            },
            None,
            Frequency::SemiAnnual,
        )
        .expect("a price")
    };
    let ytm = dec!(0.045);
    let at_close = priced(ytm);
    let risk = yield_risk(&bond, settlement, &at_close, Frequency::SemiAnnual).expect("risk");
    let close_price = exact(at_close.dirty_price_per_100);
    let explain = |shift: Decimal| -> PnlExplain {
        let now = priced(ytm + shift);
        explain_pnl_since_close(&[ExplainHolding {
            since_close: HoldingSinceClose {
                instrument_id: "EXPLAIN01",
                close_face: dec!(10_000_000),
                close_dirty_price: Some(close_price),
                face: dec!(10_000_000),
                dirty_price: Some(exact(now.dirty_price_per_100)),
                entitled_cash: Some(Decimal::ZERO),
            },
            risk: Some(HoldingRisk::Yield {
                at_close: CloseYieldRisk {
                    decimal_yield: exact(at_close.ytm_decimal),
                    spread: None,
                    dv01: exact(risk.dv01_loss),
                    cs01: None,
                    convexity: exact(risk.convexity),
                },
                now: Some(YieldNow {
                    decimal_yield: exact(now.ytm_decimal),
                    spread: None,
                    rolled_dirty_price: Some(close_price),
                }),
            }),
        }])
        .expect("an explain")
    };
    for sign in [Decimal::ONE, Decimal::NEGATIVE_ONE] {
        let near = explain(dec!(0.0025) * sign);
        let far = explain(dec!(0.005) * sign);
        // Rates dominate, convexity is second, the residual far smaller again.
        assert!(near.parts.rates.abs() > dec!(50) * near.parts.convexity.abs());
        assert!(near.parts.convexity.abs() > dec!(10) * near.parts.residual.abs());
        let growth = far.parts.residual / near.parts.residual;
        assert!(
            growth > dec!(7.5) && growth < dec!(8.5),
            "residual {} then {}, growth {growth}",
            near.parts.residual,
            far.parts.residual
        );
    }
}

/// Z-spreads read from binary64, as a close records them, at scales whose difference no
/// `Decimal` holds exactly: the spread part is still the move by CS01, on the face.
#[test]
fn a_spread_read_from_binary64_splits_whatever_its_scale() {
    let (close, now) = (exact(12.3), exact(0.43));
    assert!(close.scale() < now.scale());
    let cs01 = exact(0.0812345678901234);
    let book = explain_pnl_since_close(&[ExplainHolding {
        since_close: HoldingSinceClose {
            instrument_id: "TIGHTER",
            close_face: dec!(1_000_000),
            close_dirty_price: Some(dec!(101.25)),
            face: dec!(1_000_000),
            dirty_price: Some(dec!(102.25)),
            entitled_cash: Some(Decimal::ZERO),
        },
        risk: Some(HoldingRisk::Yield {
            at_close: CloseYieldRisk {
                decimal_yield: dec!(0.045),
                spread: Some(Spread::new(close, SpreadType::ZSpread)),
                dv01: exact(0.0823456789012345),
                cs01: Some(cs01),
                convexity: dec!(70),
            },
            now: Some(YieldNow {
                decimal_yield: dec!(0.0438),
                spread: Some(Spread::new(now, SpreadType::ZSpread)),
                rolled_dirty_price: Some(dec!(101.25)),
            }),
        }),
    }])
    .expect("an explain");
    let spread = -cs01 * (now - close) * dec!(10_000);
    assert!(
        (book.parts.spread - spread).abs() < dec!(1e-9),
        "{}",
        book.parts.spread
    );
    assert_eq!(sum(&book.parts), book.pnl);
}

/// A holding with no risk moving: its P&L and carry are the prices' alone.
fn unmoved(
    instrument_id: &str,
    face: Decimal,
    close_dirty_price: Decimal,
    dirty_price: Decimal,
    rolled_dirty_price: Decimal,
) -> ExplainHolding<'_> {
    ExplainHolding {
        since_close: HoldingSinceClose {
            instrument_id,
            close_face: face,
            close_dirty_price: Some(close_dirty_price),
            face,
            dirty_price: Some(dirty_price),
            entitled_cash: Some(Decimal::ZERO),
        },
        risk: Some(HoldingRisk::Yield {
            at_close: CloseYieldRisk {
                decimal_yield: Decimal::ZERO,
                spread: None,
                dv01: Decimal::ZERO,
                cs01: None,
                convexity: Decimal::ZERO,
            },
            now: Some(YieldNow {
                decimal_yield: Decimal::ZERO,
                spread: None,
                rolled_dirty_price: Some(rolled_dirty_price),
            }),
        }),
    }
}

/// Two carries of 5e18 and a ten-billionth each: each fits a `Decimal`, their sum does
/// not, so the book is refused rather than its carry rounded away from its positions'.
#[test]
fn a_book_total_no_decimal_holds_exactly_is_refused() {
    let face = dec!(1_000_000_000_000_000_000);
    let rolled = dec!(500.00000000000000000000000001);
    let book = [
        unmoved("A", face, Decimal::ZERO, rolled, rolled),
        unmoved("B", face, Decimal::ZERO, rolled, rolled),
    ];
    let one = explain_pnl_since_close(&book[..1]).expect("one position");
    assert_eq!(one.parts.carry, dec!(5000000000000000000.0000000001));
    assert!(matches!(
        explain_pnl_since_close(&book),
        Err(PortfolioError::InvalidPortfolio { .. })
    ));
}

/// A book of prices read from binary64 on faces that are not round, one position with no
/// risk at the close: the book's residual, near that position's P&L, has more digits than
/// a `Decimal` holds at the book P&L's scale. It is rounded once, not refused, and the
/// parts add to the P&L to the residual's last digit.
#[test]
fn a_residual_too_fine_for_a_decimal_is_rounded_once_not_refused() {
    let risked = ExplainHolding {
        since_close: HoldingSinceClose {
            instrument_id: "RISKED",
            close_face: dec!(1_234_567),
            close_dirty_price: Some(exact(101.234_567_89)),
            face: dec!(1_234_567),
            dirty_price: Some(exact(97.123_456_7)),
            entitled_cash: Some(Decimal::ZERO),
        },
        risk: Some(HoldingRisk::Yield {
            at_close: CloseYieldRisk {
                decimal_yield: exact(0.045_123),
                spread: None,
                dv01: exact(0.081_234_567_89),
                cs01: None,
                convexity: exact(70.123),
            },
            now: Some(YieldNow {
                decimal_yield: exact(0.050_456),
                spread: None,
                rolled_dirty_price: Some(exact(101.245_678_9)),
            }),
        }),
    };
    let unexplained = ExplainHolding {
        since_close: HoldingSinceClose {
            instrument_id: "UNRISKED",
            close_face: dec!(987_654),
            close_dirty_price: Some(exact(99.876_543_21)),
            face: dec!(987_654),
            dirty_price: Some(exact(104.876_543_2)),
            entitled_cash: Some(Decimal::ZERO),
        },
        risk: None,
    };
    let book = explain_pnl_since_close(&[risked, unexplained]).expect("an explain");
    let last_digit = |parts: &PnlParts| Decimal::new(1, parts.residual.scale());
    for position in &book.positions {
        let held = position.held.as_ref().expect("held through");
        assert!((sum(&held.parts) - held.since_close.pnl).abs() <= last_digit(&held.parts));
    }
    let floater = book.positions[1].held.as_ref().expect("held through");
    assert_eq!(floater.parts.residual, floater.since_close.pnl);
    let risked = book.positions[0].held.as_ref().expect("held through");
    assert_eq!(book.parts.rates, risked.parts.rates);
    assert!((sum(&book.parts) - book.pnl).abs() <= last_digit(&book.parts));
}
