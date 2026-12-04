//! A desk close of a book: each position of one book version and its value at one
//! settlement date, recorded for a UTC date.
//!
//! A book's closes are one versioned [`BookCloseDefinition`] (`MasterKey::BookClose`) per
//! book in the reference repository: each version is one close, at most one a UTC date,
//! and the history keeps them all. A close is the desk's display basis (`desk_close`), not
//! an official result.
//!
//! A valued position records the clean price and accrued interest of the accepted Live
//! result it read, both per 100 face as quoted, and the instrument version that result
//! priced. It also records the yield risk that result published, which explains the P&L
//! since the close, or that it published none. The market data set it pins holds the levels
//! those results read, and the curve versions name each curve they read. Live snapshots are
//! not stored, so the snapshot ids only tell one result's inputs from another's. A position
//! the close could not value records why.
#![forbid(unsafe_code)]
#![deny(
    unused_must_use,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic
)]

use std::collections::BTreeSet;

use convex_core::contracts::{
    BusinessDate, ExactDecimal, InstrumentId, SnapshotId, SourceId, UtcTimestamp, Version,
};
use convex_core::types::{Spread, SpreadType};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use crate::limits::{subject, MAX_REASON_DETAIL_BYTES};
use crate::market_data_set::DatedSetPin;
use crate::reference_master::{
    BookId, EffectiveInterval, QuantityUnit, ReferenceProvenance, MAX_BOOK_POSITIONS,
};
use crate::reference_repository::ReferenceError;
use crate::snapshot::MAX_SNAPSHOT_CURVES;

/// The most curve versions a close names: each of its snapshots' curves.
const MAX_CLOSE_CURVE_VERSIONS: usize = MAX_BOOK_POSITIONS * MAX_SNAPSHOT_CURVES;

/// What a close is: the desk's display basis, not an official result.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CloseBasis {
    /// The desk's close.
    DeskClose,
}

/// Who took a close.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum CloseTaker {
    /// A subject on the desk, through the close route.
    Desk {
        /// The recorded subject.
        subject: String,
    },
    /// The weekday schedule.
    Schedule {},
}

/// Why a position has no value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "code", rename_all = "snake_case", deny_unknown_fields)]
pub enum UnvaluedReason {
    /// The quantity is in units; a value takes face.
    UnsupportedQuantityUnit {},
    /// No accepted Live result.
    MissingResult {},
    /// The result is in another currency than the book's.
    ForeignCurrency {},
    /// The result was refused as an analyzer quote, as analytics by book refuse it.
    QuoteRefused {
        /// The analyzer's reason, at most [`MAX_REASON_DETAIL_BYTES`] bytes.
        detail: String,
    },
}

/// The spread a result quoted, whose move is the P&L's spread part: the Z-spread where the
/// runtime has a discount curve, else the G-spread where the bond's pricing rule names a
/// benchmark set.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "spread_type", rename_all = "snake_case", deny_unknown_fields)]
pub enum QuotedSpread {
    /// Over the configuration's discount curve.
    ZSpread {
        /// Mid, in basis points.
        bps: ExactDecimal,
    },
    /// Over the yield of the benchmark set, interpolated at the bond's tenor.
    GSpread {
        /// Mid, in basis points.
        bps: ExactDecimal,
    },
}

impl From<&QuotedSpread> for Spread {
    fn from(spread: &QuotedSpread) -> Self {
        match spread {
            QuotedSpread::ZSpread { bps } => Spread::new(bps.decimal(), SpreadType::ZSpread),
            QuotedSpread::GSpread { bps } => Spread::new(bps.decimal(), SpreadType::GSpread),
        }
    }
}

/// The risk a valued position's result published, in the level it is quoted on; its DV01
/// and CS01 are per 100 face, as its prices are.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum PositionRisk {
    /// The result published a yield, its DV01 and its convexity.
    Yield {
        /// Which yield: to maturity, or to worst.
        yield_type: QuotedYield,
        /// The yield mid, as a rate (0.045 for 4.5%).
        yield_mid: ExactDecimal,
        /// The spread, when the result quoted one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        spread: Option<QuotedSpread>,
        /// Loss per 100 face for a basis point up in the yield.
        dv01_mid: ExactDecimal,
        /// Loss per 100 face for a basis point up in the Z-spread, when the result had a
        /// discount curve.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cs01_mid: Option<ExactDecimal>,
        /// Convexity in the yield, in years squared.
        convexity_mid: ExactDecimal,
    },
    /// A floating rate note's result published its discount margin and the margin's CS01.
    DiscountMargin {
        /// Discount margin mid, in basis points over the frozen projection.
        discount_margin_mid: ExactDecimal,
        /// Loss per 100 face for a basis point up in the margin.
        cs01_mid: ExactDecimal,
    },
    /// The result lacks the risk of either level: a measure the runtime does not compute,
    /// or one the library refused.
    Unpublished {},
}

/// The yield a position's risk is in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuotedYield {
    /// Yield to maturity: a bond the router values.
    ToMaturity,
    /// Yield to worst: a callable on its workouts or a perpetual, on its worst path.
    ToWorst,
}

/// One version of a curve a close's results read.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CurveVersion {
    /// The curve.
    pub curve_id: SourceId,
    /// The version read.
    pub version: Version,
}

/// A position's value from its accepted Live result, or why it has none.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub enum PositionValue {
    /// Valued from an accepted Live result.
    Valued {
        /// The instrument version the result priced.
        instrument_version: Version,
        /// Clean price mid per 100 face.
        clean_price_mid: ExactDecimal,
        /// Accrued interest per 100 face.
        accrued_interest: ExactDecimal,
        /// The risk the result published.
        risk: PositionRisk,
    },
    /// Not valued.
    Unvalued {
        /// Why.
        reason: UnvaluedReason,
    },
}

/// One position of the closed book version.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClosedPosition {
    /// The instrument.
    pub instrument_id: InstrumentId,
    /// Signed quantity, as the book version holds it.
    pub quantity: ExactDecimal,
    /// Its denomination.
    pub unit: QuantityUnit,
    /// Its value at the close.
    pub value: PositionValue,
}

/// A book's closes, one versioned record per book; each version is one close.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BookCloseDefinition {
    /// The book.
    pub book_id: BookId,
    /// The UTC date the close is for; a later version is for a later date.
    pub close_date: BusinessDate,
    /// Always `desk_close`.
    pub basis: CloseBasis,
    /// Who took it.
    pub taken_by: CloseTaker,
    /// The book version closed.
    pub book_version: Version,
    /// The book's reporting currency, which every value is in.
    pub currency: String,
    /// The settlement date every value is at.
    pub settlement_date: BusinessDate,
    /// The snapshots whose results the close read, sorted and unique.
    pub snapshot_ids: Vec<SnapshotId>,
    /// The frozen set holding the levels those results read; absent where the server names
    /// no desk close set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub market_data_set: Option<DatedSetPin>,
    /// Each version of a curve those results read, sorted and unique.
    pub curve_versions: Vec<CurveVersion>,
    /// Each position of the book version, in book order; at least one valued.
    pub positions: Vec<ClosedPosition>,
    /// From the commit; the record is never retired.
    pub effective: EffectiveInterval,
    /// The request, or the schedule, that wrote this version.
    pub provenance: ReferenceProvenance,
}

impl BookCloseDefinition {
    /// When the close was taken: the start of its interval.
    #[must_use]
    pub fn taken_at(&self) -> UtcTimestamp {
        self.effective.from
    }

    /// Validate the record on its own: bounded unique positions, at least one valued, a
    /// non-negative dirty price for each, the currency, the subject, the snapshots and the
    /// curve versions.
    pub fn validate(&self) -> Result<(), ReferenceError> {
        if self.positions.len() > MAX_BOOK_POSITIONS {
            return Err(ReferenceError::CapacityExceeded);
        }
        if self.effective.until.is_some() {
            return Err(invalid("a close is not retired"));
        }
        if convex_core::Currency::from_code(&self.currency).is_none() {
            return Err(invalid("a close's currency is a known currency code"));
        }
        if let CloseTaker::Desk { subject: taker } = &self.taken_by {
            subject(taker)?;
        }
        if self
            .market_data_set
            .as_ref()
            .is_some_and(|pin| pin.business_date != self.close_date)
        {
            return Err(invalid("a close pins a market data set of its own date"));
        }
        let mut instruments = BTreeSet::new();
        let mut is_any_valued = false;
        for position in &self.positions {
            if !instruments.insert(position.instrument_id.as_str()) {
                return Err(invalid("a close holds each instrument once"));
            }
            match &position.value {
                PositionValue::Valued {
                    clean_price_mid,
                    accrued_interest,
                    ..
                } => {
                    let clean = clean_price_mid.decimal();
                    if clean < Decimal::ZERO
                        || clean
                            .checked_add(accrued_interest.decimal())
                            .is_some_and(|dirty| dirty < Decimal::ZERO)
                    {
                        return Err(invalid("a closing price is not negative"));
                    }
                    is_any_valued = true;
                }
                PositionValue::Unvalued {
                    reason: UnvaluedReason::QuoteRefused { detail },
                } if detail.len() > MAX_REASON_DETAIL_BYTES => {
                    return Err(invalid("a refusal's detail is at most 256 bytes"));
                }
                PositionValue::Unvalued { .. } => {}
            }
        }
        if !is_any_valued {
            return Err(invalid("a close values at least one position"));
        }
        if self.snapshot_ids.is_empty()
            || self.snapshot_ids.len() > MAX_BOOK_POSITIONS
            || self.snapshot_ids.windows(2).any(|pair| pair[0] >= pair[1])
        {
            return Err(invalid(
                "a close names 1 to 1,000 snapshots, sorted and unique",
            ));
        }
        if self.curve_versions.len() > MAX_CLOSE_CURVE_VERSIONS
            || self
                .curve_versions
                .windows(2)
                .any(|pair| pair[0] >= pair[1])
        {
            return Err(invalid(
                "a close names at most 64,000 curve versions, sorted and unique",
            ));
        }
        Ok(())
    }
}

fn invalid(reason: &'static str) -> ReferenceError {
    ReferenceError::InvalidInput(reason)
}
