//! The explain of a book's P&L since its desk close: how much of each position's P&L is
//! carry, rates, spread and convexity, and how much none of them explains.
//!
//! The P&L is [`pnl_since_close`]'s, unchanged. Each position held through the close is
//! split on its face held at both ends `F` by the risk its close recorded, per 100 face:
//!
//! - **carry**, `F × (R − P0 + C) / 100`: the dirty price `R` at now's settlement date on
//!   the close's yield (the rolled price), less the dirty price `P0` at the close, plus the
//!   entitled cash `C`. Without a rolled price it is the cash alone, and the position says
//!   so; the price's drift then falls to the residual.
//! - **spread**, `−F × S × Δs / 100`: the spread's move `Δs` in basis points, by its own
//!   sensitivity `S` at the close: CS01 for a Z-spread, DV01 for a G-spread, which is on
//!   the yield's basis. There is none when the close and now do not quote the same Z- or
//!   G-spread, and the whole move is then rates.
//! - **rates**, `−F × DV01 × Δy / 100` less the spread: the rest of the yield's first-order
//!   move `Δy`, in basis points.
//! - **convexity**, `F × ½ × convexity × P0 × Δy² / 100`, with `Δy` as a rate.
//! - **residual**: the P&L less the four. It holds the cross and higher-order terms and
//!   whatever the close's risk does not see.
//!
//! The yield is the one the bond is quoted on: to maturity, or to worst for a callable on
//! its workouts or a perpetual. A floating rate note's level is its discount margin, a
//! spread over its frozen projection: its spread part is `−F × CS01 × Δm / 100` for the
//! margin's move `Δm` in basis points, and it has no rates or convexity part, so the
//! curves' effect on its coupons and discounting is in the residual.
//!
//! A position the close recorded no risk for, or with no level now of the kind the close
//! recorded, is all residual, and says why. A position with no P&L since the close keeps [`pnl_since_close`]'s reason.
//! Each position with a face added or removed since the close reports the change, valued
//! at its dirty price now, in no total.
//!
//! Each of the four parts, and each position change's value, is rounded nearest/even to
//! [`PART_DECIMAL_PLACES`] of the currency, so a move too small to show rounds to zero.
//! The residual is the reported P&L less the four as reported, rounded once only where a
//! `Decimal` cannot hold it exactly, so the parts and the residual add to the P&L
//! [`pnl_since_close`] reports to the last digit a `Decimal` carries, position by position
//! and for the book. Each of the book's four parts is its positions' summed, refused rather
//! than rounded; the book's residual is the book's P&L less them, not its positions'
//! residuals summed.
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use convex_core::types::{Spread, SpreadType};
use convex_math::decimal::BoundedDecimal;
use convex_math::MathResult;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use crate::error::PortfolioResult;
use crate::pnl_since_close::{
    amount_overflow, finish, held_through, on_face, pnl_since_close, total_overflow, HeldPnl,
    HeldThrough, HoldingSinceClose, NoPnlReason,
};

/// The decimal places of the currency each part is rounded to.
pub const PART_DECIMAL_PLACES: u32 = 10;

/// The risk a close recorded of a position, per 100 face, as the close's result published it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseRisk {
    /// Risk in the yield the bond is quoted on.
    Yield(YieldRisk),
    /// A floating rate note's risk in its discount margin.
    DiscountMargin(MarginRisk),
}

/// A close's risk in a yield: to maturity, or to worst.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct YieldRisk {
    /// The yield, as a rate (0.045 for 4.5%).
    pub decimal_yield: Decimal,
    /// The spread, when the close quoted one.
    pub spread: Option<Spread>,
    /// Loss per 100 face for a basis point up in the yield.
    pub dv01: Decimal,
    /// Loss per 100 face for a basis point up in the Z-spread, when the close had a
    /// discount curve.
    pub cs01: Option<Decimal>,
    /// Convexity in the yield, in years squared.
    pub convexity: Decimal,
}

/// A close's risk in a floating rate note's discount margin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MarginRisk {
    /// The margin, in basis points.
    pub margin_bps: Decimal,
    /// Loss per 100 face for a basis point up in the margin.
    pub cs01: Decimal,
}

/// A position's level now, of the kind its close recorded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CurrentLevel {
    /// The yield the close recorded the risk in, and the spread when one is quoted now.
    Yield {
        /// The yield, as a rate.
        decimal_yield: Decimal,
        /// The spread, when one is quoted now.
        spread: Option<Spread>,
    },
    /// A floating rate note's discount margin.
    DiscountMargin {
        /// The margin, in basis points.
        margin_bps: Decimal,
    },
}

/// A position's levels now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CurrentLevels {
    /// The level now.
    pub level: CurrentLevel,
    /// The dirty price per 100 at now's settlement date on the close's level (the rolled
    /// price); the close's dirty price when the settlement date has not moved.
    pub rolled_dirty_price: Option<Decimal>,
}

/// One instrument as the explain reads it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExplainHolding<'a> {
    /// Its P&L's inputs, as [`pnl_since_close`] reads them.
    pub since_close: HoldingSinceClose<'a>,
    /// The risk the close recorded; `None` when it recorded none.
    pub close_risk: Option<CloseRisk>,
    /// Its levels now; `None` when it has none of the kind the close recorded.
    pub current: Option<CurrentLevels>,
}

/// A P&L split into its parts. The parts and the residual add to the P&L.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PnlParts {
    /// Entitled cash and the price's drift at an unchanged yield.
    pub carry: Decimal,
    /// The yield's first-order move, less the spread's; none for a discount margin.
    pub rates: Decimal,
    /// The spread's first-order move.
    pub spread: Decimal,
    /// The yield's second-order move.
    pub convexity: Decimal,
    /// What the four do not explain.
    pub residual: Decimal,
}

impl PnlParts {
    /// The four explained parts, and the residual `pnl` less them.
    fn explaining(pnl: Decimal, explained: [Decimal; 4]) -> MathResult<Self> {
        let mut residual = BoundedDecimal::decimal(pnl);
        for part in explained {
            residual.add(&BoundedDecimal::decimal(-part))?;
        }
        let [carry, rates, spread, convexity] = explained;
        Ok(Self {
            carry,
            rates,
            spread,
            convexity,
            residual: finish(&residual)?,
        })
    }

    fn explained(&self) -> [Decimal; 4] {
        [self.carry, self.rates, self.spread, self.convexity]
    }
}

/// Why a position's P&L is all residual.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnexplainedReason {
    /// The close recorded no risk for it.
    NoRiskAtClose,
    /// It has no level now of the kind the close recorded.
    NoLevelsNow,
}

/// The spread a spread part reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExplainedSpread {
    /// A Z-spread, by the close's CS01.
    ZSpread,
    /// A G-spread, by the close's DV01.
    GSpread,
    /// A floating rate note's discount margin, by the close's CS01.
    DiscountMargin,
}

/// How a position's P&L was split.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExplainBasis {
    /// By the close's risk.
    Risk {
        /// The spread the spread part reads; `None` when there is no spread part.
        spread_type: Option<ExplainedSpread>,
        /// Whether carry is the entitled cash alone, with no rolled price.
        is_carry_cash_only: bool,
    },
    /// Not split: the P&L is all residual.
    Unexplained(UnexplainedReason),
}

/// The explain of a position held through the close.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HeldExplain {
    /// Its P&L since the close, as [`pnl_since_close`] gives it.
    pub since_close: HeldPnl,
    /// The P&L's parts.
    pub parts: PnlParts,
    /// How it was split.
    pub basis: ExplainBasis,
}

/// The face added or removed since the close.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PositionChange {
    /// Signed face now less signed face at the close.
    pub face: Decimal,
    /// That face at the dirty price now; `None` when there is none.
    pub value: Option<Decimal>,
}

/// One position's explain, in the order given.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PositionExplain {
    /// The instrument.
    pub instrument_id: String,
    /// Its explain, or why it has no P&L.
    pub held: Result<HeldExplain, NoPnlReason>,
    /// The face added or removed since the close; `None` when the face is unchanged.
    pub position_change: Option<PositionChange>,
}

/// A book's P&L since its close, explained.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PnlExplain {
    /// Each position, in the order given.
    pub positions: Vec<PositionExplain>,
    /// The book's P&L since the close, as [`pnl_since_close`] totals it.
    pub pnl: Decimal,
    /// The cash part of the book's P&L, as [`pnl_since_close`] totals it.
    pub entitled_cash: Decimal,
    /// The book's parts: each the sum of the positions', the residual the P&L less them.
    pub parts: PnlParts,
}

impl PnlExplain {
    /// The positions with no P&L, which the total leaves out.
    #[must_use]
    pub fn excluded_count(&self) -> usize {
        self.positions
            .iter()
            .filter(|position| position.held.is_err())
            .count()
    }

    /// The positions whose P&L is all residual.
    #[must_use]
    pub fn unexplained_count(&self) -> usize {
        self.positions
            .iter()
            .filter(|position| {
                matches!(
                    position.held,
                    Ok(HeldExplain {
                        basis: ExplainBasis::Unexplained(_),
                        ..
                    })
                )
            })
            .count()
    }
}

/// The P&L since the close of each holding, split into its parts, and the book's.
///
/// # Errors
///
/// As [`pnl_since_close`]; and [`crate::PortfolioError::InvalidHolding`] for a part or a
/// value a `Decimal` cannot hold; [`crate::PortfolioError::InvalidPortfolio`] for a book
/// part it cannot hold exactly, or a book residual it cannot hold.
pub fn explain_pnl_since_close(holdings: &[ExplainHolding<'_>]) -> PortfolioResult<PnlExplain> {
    let pnl = pnl_since_close(&holdings.iter().map(|h| h.since_close).collect::<Vec<_>>())?;
    let mut sums: [BoundedDecimal; 4] = std::array::from_fn(|_| BoundedDecimal::zero());
    let mut positions = Vec::with_capacity(holdings.len());
    for (holding, position) in holdings.iter().zip(pnl.positions) {
        let id = holding.since_close.instrument_id;
        let held = position
            .held
            .and_then(|held| held_through(&holding.since_close).map(|through| (held, through)));
        let held = match held {
            Ok((since_close, through)) => {
                let explained = explain_held(holding, &through, since_close)?;
                for (sum, part) in sums.iter_mut().zip(explained.parts.explained()) {
                    sum.add(&BoundedDecimal::decimal(part))
                        .map_err(|_| amount_overflow(id))?;
                }
                Ok(explained)
            }
            Err(reason) => Err(reason),
        };
        positions.push(PositionExplain {
            instrument_id: position.instrument_id,
            held,
            position_change: position_change(&holding.since_close)
                .map_err(|_| amount_overflow(id))?,
        });
    }
    let mut totals = [Decimal::ZERO; 4];
    for (total, sum) in totals.iter_mut().zip(&sums) {
        *total = sum.finish_exact().map_err(total_overflow)?;
    }
    Ok(PnlExplain {
        positions,
        pnl: pnl.pnl,
        entitled_cash: pnl.entitled_cash,
        parts: PnlParts::explaining(pnl.pnl, totals).map_err(total_overflow)?,
    })
}

/// The parts of a position held through, `since_close` its P&L on the face held through.
fn explain_held(
    holding: &ExplainHolding<'_>,
    through: &HeldThrough,
    since_close: HeldPnl,
) -> PortfolioResult<HeldExplain> {
    let id = holding.since_close.instrument_id;
    let pnl = since_close.pnl;
    let held_explain = |parts, basis| HeldExplain {
        since_close,
        parts,
        basis,
    };
    let unexplained = |reason| {
        let parts = PnlParts {
            residual: pnl,
            ..PnlParts::default()
        };
        held_explain(parts, ExplainBasis::Unexplained(reason))
    };
    let Some(at_close) = holding.close_risk else {
        return Ok(unexplained(UnexplainedReason::NoRiskAtClose));
    };
    let Some(now) = holding.current else {
        return Ok(unexplained(UnexplainedReason::NoLevelsNow));
    };
    let explained = match (at_close, now.level) {
        (
            CloseRisk::Yield(at_close),
            CurrentLevel::Yield {
                decimal_yield,
                spread,
            },
        ) => {
            let spread_move = spread_move(&at_close, spread);
            let spread_type = spread_move.as_ref().map(|spread| spread.spread_type);
            yield_parts(
                through,
                &at_close,
                decimal_yield,
                now.rolled_dirty_price,
                spread_move.as_ref(),
            )
            .map(|parts| (parts, spread_type))
        }
        (CloseRisk::DiscountMargin(at_close), CurrentLevel::DiscountMargin { margin_bps }) => {
            margin_parts(through, &at_close, margin_bps, now.rolled_dirty_price)
                .map(|parts| (parts, Some(ExplainedSpread::DiscountMargin)))
        }
        _ => return Ok(unexplained(UnexplainedReason::NoLevelsNow)),
    };
    let (parts, spread_type) = explained
        .and_then(|(explained, spread_type)| {
            PnlParts::explaining(pnl, explained).map(|parts| (parts, spread_type))
        })
        .map_err(|_| amount_overflow(id))?;
    Ok(held_explain(
        parts,
        ExplainBasis::Risk {
            spread_type,
            is_carry_cash_only: now.rolled_dirty_price.is_none(),
        },
    ))
}

/// Carry: the entitled cash, plus the rolled price less the close's when there is one.
fn carry(through: &HeldThrough, rolled_dirty_price: Option<Decimal>) -> MathResult<BoundedDecimal> {
    let mut carry = BoundedDecimal::decimal(through.entitled_cash);
    if let Some(rolled) = rolled_dirty_price {
        carry.add(&BoundedDecimal::decimal(rolled))?;
        carry.add(&BoundedDecimal::decimal(-through.close_dirty_price))?;
    }
    Ok(carry)
}

/// The four parts per 100 face on the face held through, each rounded to
/// [`PART_DECIMAL_PLACES`].
fn on_held_face(through: &HeldThrough, per_100: [BoundedDecimal; 4]) -> MathResult<[Decimal; 4]> {
    let mut parts = [Decimal::ZERO; 4];
    for (part, per_100) in parts.iter_mut().zip(per_100) {
        *part = on_face(&per_100, through.held_face)?.round_to_places(PART_DECIMAL_PLACES)?;
    }
    Ok(parts)
}

/// A floating rate note's carry and spread, by its margin's move: no rates or convexity.
fn margin_parts(
    through: &HeldThrough,
    at_close: &MarginRisk,
    margin_bps: Decimal,
    rolled_dirty_price: Option<Decimal>,
) -> MathResult<[Decimal; 4]> {
    let mut moved = BoundedDecimal::decimal(margin_bps);
    moved.add(&BoundedDecimal::decimal(-at_close.margin_bps))?;
    on_held_face(
        through,
        [
            carry(through, rolled_dirty_price)?,
            BoundedDecimal::zero(),
            moved.multiply(-at_close.cs01)?,
            BoundedDecimal::zero(),
        ],
    )
}

/// Carry, rates, spread and convexity by the yield's move, on the face held through.
fn yield_parts(
    through: &HeldThrough,
    at_close: &YieldRisk,
    decimal_yield: Decimal,
    rolled_dirty_price: Option<Decimal>,
    spread_move: Option<&SpreadMove>,
) -> MathResult<[Decimal; 4]> {
    let yield_move = decimal_yield
        .checked_sub(at_close.decimal_yield)
        .ok_or_else(|| convex_math::MathError::invalid_input("the yield's move overflows"))?;
    // −DV01 × Δy per 100 face, Δy in basis points: the rate × 10 000.
    let mut rates = BoundedDecimal::decimal(-at_close.dv01)
        .multiply(yield_move)?
        .multiply(Decimal::from(10_000))?;
    // −S × Δs, the move Δs exact whatever the two levels' scales; and rates the
    // first-order move less it.
    let spread = match spread_move {
        Some(spread) => {
            let mut moved = BoundedDecimal::decimal(spread.now_bps);
            moved.add(&BoundedDecimal::decimal(-spread.close_bps))?;
            rates.add(&moved.multiply(spread.sensitivity)?)?;
            moved.multiply(-spread.sensitivity)?
        }
        None => BoundedDecimal::zero(),
    };
    let convexity = BoundedDecimal::decimal(at_close.convexity)
        .multiply(through.close_dirty_price)?
        .multiply(yield_move)?
        .multiply(yield_move)?
        .multiply(Decimal::new(5, 1))?;
    on_held_face(
        through,
        [
            carry(through, rolled_dirty_price)?,
            rates,
            spread,
            convexity,
        ],
    )
}

/// A spread's levels at the close and now, and its own sensitivity at the close.
struct SpreadMove {
    spread_type: ExplainedSpread,
    /// Loss per 100 face for a basis point up in the spread.
    sensitivity: Decimal,
    /// Basis points at the close.
    close_bps: Decimal,
    /// Basis points now.
    now_bps: Decimal,
}

/// The spread's move when the close and now quote the same Z- or G-spread and the close
/// has its sensitivity; `None` otherwise.
fn spread_move(at_close: &YieldRisk, now: Option<Spread>) -> Option<SpreadMove> {
    let (close, now) = (at_close.spread?, now?);
    if !close.same_type(&now) {
        return None;
    }
    let (spread_type, sensitivity) = match close.spread_type() {
        SpreadType::ZSpread => (ExplainedSpread::ZSpread, at_close.cs01?),
        SpreadType::GSpread => (ExplainedSpread::GSpread, at_close.dv01),
        _ => return None,
    };
    Some(SpreadMove {
        spread_type,
        sensitivity,
        close_bps: close.as_bps(),
        now_bps: now.as_bps(),
    })
}

/// A position change since the close, valued at the dirty price now.
fn position_change(holding: &HoldingSinceClose<'_>) -> MathResult<Option<PositionChange>> {
    let face = holding
        .face
        .checked_sub(holding.close_face)
        .ok_or_else(|| convex_math::MathError::invalid_input("the face change overflows"))?;
    if face.is_zero() {
        return Ok(None);
    }
    let value = holding
        .dirty_price
        .map(|price| {
            on_face(&BoundedDecimal::decimal(price), face)?.round_to_places(PART_DECIMAL_PLACES)
        })
        .transpose()?;
    Ok(Some(PositionChange { face, value }))
}
