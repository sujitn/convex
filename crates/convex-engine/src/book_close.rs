//! Desk closes of a book, and the P&L since one.
//!
//! [`position_value`] values one position as the limit evaluator admits its quote
//! (`portfolio_analytics::quoted_prices`): the book's currency, face quantities, a
//! non-stale quote with a bounded lineage and non-negative prices, with the risk the quote
//! published. A close records it for each position, and the P&L reads it again now.
//!
//! [`holdings_since_close`] lines a close up against the book now, a pure function of
//! both. The caller supplies the entitled cash of each holding that
//! [`HoldingSinceClose::needs_entitled_cash`], from
//! [`PricingEngine::entitled_cash`](crate::PricingEngine::entitled_cash), and sums them with
//! `convex_portfolio::pnl_since_close`. [`explain_holdings`] adds the close's risk and the
//! levels now to each, for `convex_portfolio::pnl_explain`.
#![forbid(unsafe_code)]
#![deny(
    unused_must_use,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic
)]

use std::collections::HashMap;
use std::sync::Arc;

use convex::portfolio::pnl_explain::{
    CloseMarginRisk, CloseYieldRisk, ExplainHolding, HoldingRisk, MarginNow, YieldNow,
};
use convex::portfolio::pnl_since_close::HoldingSinceClose;
use convex_core::contracts::{ExactDecimal, InstrumentId, Provenance, ReferenceDataId, Version};
use convex_core::{Currency, Date};
use convex_math::decimal::BoundedDecimal;
use rust_decimal::Decimal;

use crate::calendars::ResolvedCalendar;
use crate::error::EngineError;
use crate::floating_valuation::FloatingNote;
use crate::limits::detail;
use crate::portfolio_analytics::quoted_prices;
use crate::ports::book_close::{
    BookCloseDefinition, PositionRisk, PositionValue, QuotedSpread, QuotedYield, UnvaluedReason,
};
use crate::ports::output::BondQuoteOutput;
use crate::ports::reference_data::{BondReferenceData, BondType};
use crate::ports::reference_master::{
    is_mandatory_sinker, is_valued_floating, QuantityUnit, MAX_BOOK_POSITIONS,
};
use crate::pricing_router::PricingRouter;
use crate::snapshot::CALENDAR_INPUT_KIND;
use convex::rates::ReferencePin;

/// A position's accepted Live result read as a quote, with the instrument version it
/// priced.
#[derive(Debug, Clone, Copy)]
pub struct PricedQuote<'q> {
    /// The quote.
    pub quote: &'q BondQuoteOutput,
    /// The instrument version it priced.
    pub instrument_version: Version,
}

/// One position's value from its `priced` quote, checked in the limit evaluator's order:
/// a face quantity, a result, the book's `currency`, then the quote's prices.
#[must_use]
pub fn position_value(
    instrument_id: &InstrumentId,
    unit: QuantityUnit,
    priced: Option<PricedQuote<'_>>,
    currency: Currency,
) -> PositionValue {
    let unvalued = |reason| PositionValue::Unvalued { reason };
    if unit != QuantityUnit::Face {
        return unvalued(UnvaluedReason::UnsupportedQuantityUnit {});
    }
    let Some(PricedQuote {
        quote,
        instrument_version,
    }) = priced
    else {
        return unvalued(UnvaluedReason::MissingResult {});
    };
    if quote.currency != currency {
        return unvalued(UnvaluedReason::ForeignCurrency {});
    }
    match quoted_prices(instrument_id.as_str(), quote) {
        Ok(prices) => PositionValue::Valued {
            instrument_version,
            clean_price_mid: ExactDecimal::new(prices.clean),
            accrued_interest: ExactDecimal::new(prices.accrued),
            risk: position_risk(quote),
        },
        Err(error) => unvalued(UnvaluedReason::QuoteRefused {
            detail: detail(&error),
        }),
    }
}

/// The risk `quote` published, in the level it is quoted on: its yield to maturity, else
/// its yield to worst, with its DV01 and convexity mid, its Z-spread, else its G-spread, and
/// its CS01; else a floating rate note's discount margin and its CS01.
fn position_risk(quote: &BondQuoteOutput) -> PositionRisk {
    let quoted = [QuotedYield::ToMaturity, QuotedYield::ToWorst]
        .into_iter()
        .find_map(|yield_type| Some((yield_type, quoted_yield(quote, yield_type)?)));
    match (quoted, quote.dv01, quote.convexity) {
        (Some((yield_type, yield_mid)), Some(dv01), Some(convexity)) => PositionRisk::Yield {
            yield_type,
            yield_mid: ExactDecimal::new(yield_mid),
            spread: quoted_spread(quote),
            dv01_mid: ExactDecimal::new(dv01),
            cs01_mid: quote.cs01.map(ExactDecimal::new),
            convexity_mid: ExactDecimal::new(convexity),
        },
        _ => match (quote.discount_margin_mid, quote.cs01) {
            (Some(margin), Some(cs01)) => PositionRisk::DiscountMargin {
                discount_margin_mid: ExactDecimal::new(margin),
                cs01_mid: ExactDecimal::new(cs01),
            },
            _ => PositionRisk::Unpublished {},
        },
    }
}

/// The yield of `yield_type` `quote` published.
fn quoted_yield(quote: &BondQuoteOutput, yield_type: QuotedYield) -> Option<Decimal> {
    match yield_type {
        QuotedYield::ToMaturity => quote.ytm_mid,
        QuotedYield::ToWorst => quote.ytw,
    }
}

/// The spread `quote` published: its Z-spread, else its G-spread.
fn quoted_spread(quote: &BondQuoteOutput) -> Option<QuotedSpread> {
    match (quote.z_spread_mid, quote.g_spread_mid) {
        (Some(bps), _) => Some(QuotedSpread::ZSpread {
            bps: ExactDecimal::new(bps),
        }),
        (None, Some(bps)) => Some(QuotedSpread::GSpread {
            bps: ExactDecimal::new(bps),
        }),
        (None, None) => None,
    }
}

/// A value's dirty price per 100 face, clean plus accrued rounded nearest/even to what a
/// `Decimal` holds: the one rounding both the close and now go through. `None` when
/// unvalued.
pub fn dirty_price(value: &PositionValue) -> Result<Option<Decimal>, EngineError> {
    let PositionValue::Valued {
        clean_price_mid,
        accrued_interest,
        ..
    } = value
    else {
        return Ok(None);
    };
    BoundedDecimal::rounded_sum(clean_price_mid.decimal(), accrued_interest.decimal())
        .map(Some)
        .map_err(|error| EngineError::PricingError(format!("dirty price: {error}")))
}

/// A position's quote now, with the terms it priced and the calendars it took its dates on.
#[derive(Debug, Clone, Copy)]
pub struct QuotedBond<'a> {
    /// The quote its value was read from.
    pub quote: &'a BondQuoteOutput,
    /// The terms it priced.
    pub bond: &'a BondReferenceData,
    /// The calendars its result records.
    pub calendars: &'a RecordedCalendars,
}

/// The calendars a result took its dates on, each at the version its provenance records:
/// its bond's, and a floating rate note's index calendar.
#[derive(Debug, Clone, Default)]
pub struct RecordedCalendars(Vec<Arc<ResolvedCalendar>>);

impl RecordedCalendars {
    /// The calendar versions `provenance` records, read from `read` by id and version;
    /// `None` when one is not there.
    pub fn of(
        provenance: &Provenance,
        read: impl Fn(&ReferencePin) -> Option<Arc<ResolvedCalendar>>,
    ) -> Option<Self> {
        recorded_calendar_versions(provenance)
            .map(|pin| read(&pin))
            .collect::<Option<_>>()
            .map(Self)
    }

    /// The version of `calendar_id` recorded.
    pub fn get(&self, calendar_id: &ReferenceDataId) -> Option<&ResolvedCalendar> {
        self.shared(calendar_id).map(Arc::as_ref)
    }

    fn shared(&self, calendar_id: &ReferenceDataId) -> Option<&Arc<ResolvedCalendar>> {
        (self.0.iter()).find(|calendar| &calendar.pin().id == calendar_id)
    }

    /// Each calendar version recorded.
    pub fn pins(&self) -> impl Iterator<Item = &ReferencePin> {
        self.0.iter().map(|calendar| calendar.pin())
    }

    /// The version recorded of the calendar `bond` names.
    fn of_bond(&self, bond: &BondReferenceData) -> Result<&ResolvedCalendar, EngineError> {
        bond.contractual_terms
            .as_ref()
            .and_then(|terms| self.get(&terms.calendar_id))
            .ok_or_else(|| {
                EngineError::PricingError(
                    "the result records no version of the bond's calendar".into(),
                )
            })
    }
}

impl FromIterator<Arc<ResolvedCalendar>> for RecordedCalendars {
    fn from_iter<I: IntoIterator<Item = Arc<ResolvedCalendar>>>(calendars: I) -> Self {
        Self(calendars.into_iter().collect())
    }
}

/// Each calendar version `provenance` records.
pub fn recorded_calendar_versions(
    provenance: &Provenance,
) -> impl Iterator<Item = ReferencePin> + '_ {
    provenance
        .input_versions
        .iter()
        .filter(|input| input.kind.as_str() == CALENDAR_INPUT_KIND)
        .filter_map(|input| {
            ReferenceDataId::new(input.id.as_str())
                .ok()
                .map(|id| ReferencePin {
                    id,
                    version: input.version,
                })
        })
}

/// One position of the book now, with its value.
#[derive(Debug, Clone, Copy)]
pub struct CurrentPosition<'a> {
    /// The instrument.
    pub instrument_id: &'a InstrumentId,
    /// Signed quantity.
    pub quantity: Decimal,
    /// Its value now.
    pub value: &'a PositionValue,
    /// The quote its value was read from, with the terms it priced; `None` when it has no
    /// result.
    pub quoted: Option<QuotedBond<'a>>,
}

/// Each instrument held at the close or now, as the P&L since the close reads it: the
/// close's positions in its order, then those added since in the book's. An instrument
/// held at neither (a zero quantity at both) is left out. Entitled cash is `None`: the
/// caller fills it for each holding that needs it.
///
/// # Errors
///
/// An instrument given twice now, more than `MAX_BOOK_POSITIONS` positions now, or a
/// dirty price a `Decimal` cannot hold.
pub fn holdings_since_close<'a>(
    close: &'a BookCloseDefinition,
    now: &[CurrentPosition<'a>],
) -> Result<Vec<HoldingSinceClose<'a>>, EngineError> {
    if now.len() > MAX_BOOK_POSITIONS {
        return Err(EngineError::PricingError(format!(
            "a book holds at most {MAX_BOOK_POSITIONS} positions"
        )));
    }
    let mut by_instrument: HashMap<&str, &CurrentPosition<'a>> = HashMap::with_capacity(now.len());
    for position in now {
        if by_instrument
            .insert(position.instrument_id.as_str(), position)
            .is_some()
        {
            return Err(EngineError::PricingError(format!(
                "instrument {} is held twice",
                position.instrument_id
            )));
        }
    }
    let mut holdings = Vec::with_capacity(close.positions.len() + now.len());
    for position in &close.positions {
        let current = by_instrument.remove(position.instrument_id.as_str());
        let holding = HoldingSinceClose {
            instrument_id: position.instrument_id.as_str(),
            close_face: position.quantity.decimal(),
            close_dirty_price: dirty_price(&position.value)?,
            face: current.map_or(Decimal::ZERO, |p| p.quantity),
            dirty_price: match current {
                Some(p) => dirty_price(p.value)?,
                None => None,
            },
            entitled_cash: None,
        };
        if !(holding.close_face.is_zero() && holding.face.is_zero()) {
            holdings.push(holding);
        }
    }
    for position in now {
        // Each instrument the close holds was taken from the map above.
        if !by_instrument.contains_key(position.instrument_id.as_str())
            || position.quantity.is_zero()
        {
            continue;
        }
        holdings.push(HoldingSinceClose {
            instrument_id: position.instrument_id.as_str(),
            close_face: Decimal::ZERO,
            close_dirty_price: None,
            face: position.quantity,
            dirty_price: dirty_price(position.value)?,
            entitled_cash: None,
        });
    }
    Ok(holdings)
}

/// Each of `holdings`, from [`holdings_since_close`] of `close` and `now`, as the explain
/// reads it, joined by instrument: the risk the close recorded, and the level the quote now
/// quotes of the kind it recorded, whether or not the quote now published its risk. The
/// rolled price is the dirty price per 100 at `settlement` on the close's level: the close's
/// dirty price itself when `settlement` is the close's, and otherwise, for a yield to
/// maturity, priced by the router on the terms now. One the router cannot price, and a
/// yield to worst or a discount margin, is left out, so the position's carry is its
/// entitled cash alone and says so.
pub fn explain_holdings<'a>(
    close: &BookCloseDefinition,
    now: &[CurrentPosition<'_>],
    holdings: Vec<HoldingSinceClose<'a>>,
    settlement: Date,
) -> Vec<ExplainHolding<'a>> {
    let at_close: HashMap<&str, &PositionRisk> = close
        .positions
        .iter()
        .filter_map(|position| match &position.value {
            PositionValue::Valued { risk, .. } => Some((position.instrument_id.as_str(), risk)),
            PositionValue::Unvalued { .. } => None,
        })
        .collect();
    let current: HashMap<&str, &CurrentPosition<'_>> = now
        .iter()
        .map(|position| (position.instrument_id.as_str(), position))
        .collect();
    let is_rolled = close.settlement_date.date() != settlement;
    let router = PricingRouter::new();
    holdings
        .into_iter()
        .map(|since_close| {
            let id = since_close.instrument_id;
            let quoted = current.get(id).and_then(|position| position.quoted);
            // On the close's settlement date, the close's dirty price; across a roll, a
            // yield to maturity priced again there.
            let rolled = |quoted: QuotedBond<'_>, ytm: Option<Decimal>| match ytm {
                _ if !is_rolled => since_close.close_dirty_price,
                Some(ytm) if since_close.needs_entitled_cash() => {
                    rolled_price(&router, quoted, settlement, ytm, id)
                }
                _ => None,
            };
            let risk = at_close.get(id).and_then(|recorded| match recorded {
                PositionRisk::Yield {
                    yield_type,
                    yield_mid,
                    spread,
                    dv01_mid,
                    cs01_mid,
                    convexity_mid,
                } => Some(HoldingRisk::Yield {
                    at_close: CloseYieldRisk {
                        decimal_yield: yield_mid.decimal(),
                        spread: spread.as_ref().map(Into::into),
                        dv01: dv01_mid.decimal(),
                        cs01: cs01_mid.map(|cs01| cs01.decimal()),
                        convexity: convexity_mid.decimal(),
                    },
                    now: quoted.and_then(|quoted| {
                        let ytm =
                            (*yield_type == QuotedYield::ToMaturity).then(|| yield_mid.decimal());
                        Some(YieldNow {
                            decimal_yield: quoted_yield(quoted.quote, *yield_type)?,
                            spread: quoted_spread(quoted.quote).as_ref().map(Into::into),
                            rolled_dirty_price: rolled(quoted, ytm),
                        })
                    }),
                }),
                PositionRisk::DiscountMargin {
                    discount_margin_mid,
                    cs01_mid,
                } => Some(HoldingRisk::DiscountMargin {
                    at_close: CloseMarginRisk {
                        margin_bps: discount_margin_mid.decimal(),
                        cs01: cs01_mid.decimal(),
                    },
                    now: quoted.and_then(|quoted| {
                        Some(MarginNow {
                            margin_bps: quoted.quote.discount_margin_mid?,
                            rolled_dirty_price: rolled(quoted, None),
                        })
                    }),
                }),
                PositionRisk::Unpublished {} => None,
            });
            ExplainHolding { since_close, risk }
        })
        .collect()
}

/// The dirty price per 100 of `quoted`'s bond at `settlement` on the yield to maturity
/// `ytm`, priced by the router on the terms and calendar its result read; `None`, logged,
/// when it cannot be.
fn rolled_price(
    router: &PricingRouter,
    quoted: QuotedBond<'_>,
    settlement: Date,
    ytm: Decimal,
    instrument_id: &str,
) -> Option<Decimal> {
    quoted
        .calendars
        .of_bond(quoted.bond)
        .and_then(|calendar| router.dirty_price_from_yield(quoted.bond, calendar, settlement, ytm))
        .inspect_err(|error| {
            tracing::debug!(%error, instrument = instrument_id, "rolled price: not priced");
        })
        .ok()
}

impl crate::PricingEngine {
    /// The cash per 100 face a holder of one priced bond version settling at `from` is
    /// owed and one settling at `to` is not: `None` when it cannot be projected. `bond` is
    /// the version's terms, and `calendars` the ones its result records.
    ///
    /// A fixed bullet or callable reads its bullet schedule, a sinking-fund bond its sinks
    /// and its coupons on the face outstanding, and a zero its redemption, as the router
    /// builds them, so the cash comes from the schedule its accrued reads. A perpetual
    /// reads its coupons, and no principal, from the contract its valuation builds. A
    /// valued floating rate note reads its contract, built with its pinned rate index and
    /// its recorded calendars as its valuation builds it: its cash is not projected when a
    /// coupon falls between the two dates. Any other bond is not projected. Nothing is read
    /// or built when the dates are equal.
    ///
    /// # Errors
    ///
    /// `to` before `from`, terms the router refuses to build, a calendar the result does
    /// not record, or a floater whose rate index cannot be read.
    pub async fn entitled_cash(
        &self,
        version: Version,
        bond: &BondReferenceData,
        calendars: &RecordedCalendars,
        from: Date,
        to: Date,
    ) -> Result<Option<Decimal>, EngineError> {
        let note = if to > from && is_valued_floating(bond) {
            Some(
                self.floating_note(&bond.instrument_id, version, calendars)
                    .await?,
            )
        } else {
            None
        };
        cash_between(bond, calendars, note.as_ref(), from, to)
    }

    /// A floating rate note's version, built with its pinned rate index and the calendars
    /// its result records.
    async fn floating_note(
        &self,
        instrument_id: &convex_core::ids::InstrumentId,
        version: Version,
        calendars: &RecordedCalendars,
    ) -> Result<FloatingNote, EngineError> {
        let refused =
            |reason: String| EngineError::PricingError(format!("entitled cash: {reason}"));
        let repo = self.reference_repository();
        let record = repo
            .get_version(instrument_id, version)
            .await
            .map_err(|error| refused(error.to_string()))?
            .ok_or_else(|| refused("the priced version is missing".into()))?;
        let bond = record
            .bond
            .as_ref()
            .ok_or_else(|| refused("the priced version is deleted".into()))?;
        let index = repo
            .pinned_rate_index(bond)
            .await
            .map_err(|error| refused(error.to_string()))?;
        FloatingNote::on_calendars(&record, &index, |calendar_id| calendars.shared(calendar_id))
            .map_err(|failure| refused(failure.message))
    }
}

/// [`crate::PricingEngine::entitled_cash`] once a valued floater's note is built.
fn cash_between(
    bond: &BondReferenceData,
    calendars: &RecordedCalendars,
    floating: Option<&FloatingNote>,
    from: Date,
    to: Date,
) -> Result<Option<Decimal>, EngineError> {
    if to < from {
        return Err(EngineError::PricingError(
            "entitled cash: the later settlement date is before the earlier".into(),
        ));
    }
    if to == from {
        return Ok(Some(Decimal::ZERO));
    }
    let router = PricingRouter::new();
    let calendar = calendars.of_bond(bond)?;
    let projected = |result: convex_bonds::BondResult<Decimal>| {
        result
            .map(Some)
            .map_err(|error| EngineError::PricingError(format!("entitled cash: {error}")))
    };
    match bond.bond_type {
        BondType::FixedBullet | BondType::FixedCallable => {
            projected(convex_bonds::cashflows::entitled_cash(
                &router.to_fixed_rate_bond(bond, calendar)?,
                from,
                to,
            ))
        }
        BondType::Amortizing if is_mandatory_sinker(bond) => {
            projected(convex_bonds::cashflows::entitled_cash(
                &router.to_sinking_fund_bond(bond, calendar)?,
                from,
                to,
            ))
        }
        BondType::ZeroCoupon => projected(convex_bonds::cashflows::entitled_cash(
            &router.to_zero_coupon_bond(bond)?,
            from,
            to,
        )),
        BondType::Perpetual => {
            crate::perpetual_valuation::perpetual_entitled_cash(bond, calendar, from, to)
                .map(Some)
                .map_err(|failure| {
                    EngineError::PricingError(format!("entitled cash: {}", failure.message))
                })
        }
        BondType::FloatingRate => match floating.map(|note| note.entitled_cash(from, to)) {
            Some(Ok(cash)) => Ok(Some(cash)),
            Some(Err(convex_bonds::contracts::BondContractError::Unsupported { .. })) | None => {
                Ok(None)
            }
            Some(Err(error)) => Err(EngineError::PricingError(format!("entitled cash: {error}"))),
        },
        BondType::FixedPutable
        | BondType::InflationLinked
        | BondType::Amortizing
        | BondType::Convertible => Ok(None),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;
    use crate::calendars::{compiled_for_test, fixture_sifma};
    use crate::ports::book_close::{BookCloseDefinition, CloseBasis, CloseTaker, ClosedPosition};
    use crate::ports::reference_master::{EffectiveInterval, ReferenceProvenance};
    use crate::pricing_router::PricingInput;
    use convex_core::contracts::{BusinessDate, SnapshotId, SourceId, UtcTimestamp};
    use convex_core::types::{Spread, SpreadType};
    use rust_decimal_macros::dec;

    /// The fixture bond's compiled SIFMA, as a result records it.
    fn on_sifma() -> RecordedCalendars {
        RecordedCalendars(vec![fixture_sifma()])
    }

    /// The fixture perpetual's own weekends-only calendar, as a result records it.
    fn on_weekends() -> RecordedCalendars {
        RecordedCalendars(vec![Arc::new(compiled_for_test(
            "fixture-calendar-weekends",
            crate::products::PERPETUAL_CALENDAR,
        ))])
    }

    fn bond() -> BondReferenceData {
        serde_json::from_str(include_str!(
            "../../convex-ports/tests/fixtures/reference_bond.json"
        ))
        .unwrap()
    }

    fn date(text: &str) -> Date {
        Date::parse(text).unwrap()
    }

    fn quote(clean: Decimal, accrued: Decimal) -> BondQuoteOutput {
        BondQuoteOutput {
            clean_price_mid: Some(clean),
            accrued_interest: Some(accrued),
            ..BondQuoteOutput::without_measures(
                convex_core::ids::InstrumentId::new("BOND-001"),
                Currency::USD,
                date("2026-10-06"),
                1,
                "spec".into(),
                "source".into(),
            )
        }
    }

    fn id(text: &str) -> InstrumentId {
        InstrumentId::new(text).unwrap()
    }

    fn priced(quote: &BondQuoteOutput) -> Option<PricedQuote<'_>> {
        Some(PricedQuote {
            quote,
            instrument_version: Version::new(3).unwrap(),
        })
    }

    #[test]
    fn a_position_is_valued_as_the_limit_evaluator_admits_its_quote() {
        let version = Version::new(3).unwrap();
        let read = quote(dec!(99.25), dec!(1.1956521739130434));
        assert_eq!(
            position_value(&id("A"), QuantityUnit::Face, priced(&read), Currency::USD),
            PositionValue::Valued {
                instrument_version: version,
                clean_price_mid: ExactDecimal::new(dec!(99.25)),
                accrued_interest: ExactDecimal::new(dec!(1.1956521739130434)),
                risk: PositionRisk::Unpublished {},
            }
        );
        let reason = |value| match value {
            PositionValue::Unvalued { reason } => reason,
            valued => panic!("valued: {valued:?}"),
        };
        assert_eq!(
            reason(position_value(
                &id("A"),
                QuantityUnit::Units,
                priced(&read),
                Currency::USD
            )),
            UnvaluedReason::UnsupportedQuantityUnit {}
        );
        assert_eq!(
            reason(position_value(
                &id("A"),
                QuantityUnit::Face,
                None,
                Currency::USD
            )),
            UnvaluedReason::MissingResult {}
        );
        assert_eq!(
            reason(position_value(
                &id("A"),
                QuantityUnit::Face,
                priced(&read),
                Currency::EUR
            )),
            UnvaluedReason::ForeignCurrency {}
        );
        let stale = BondQuoteOutput {
            is_stale: true,
            ..read.clone()
        };
        assert!(matches!(
            reason(position_value(
                &id("A"),
                QuantityUnit::Face,
                priced(&stale),
                Currency::USD
            )),
            UnvaluedReason::QuoteRefused { .. }
        ));
    }

    #[test]
    fn a_dirty_price_is_rounded_once_to_what_a_decimal_holds() {
        let value = |clean, accrued| PositionValue::Valued {
            instrument_version: Version::new(1).unwrap(),
            clean_price_mid: ExactDecimal::new(clean),
            accrued_interest: ExactDecimal::new(accrued),
            risk: PositionRisk::Unpublished {},
        };
        assert_eq!(
            dirty_price(&value(dec!(99.25), dec!(1.25))).unwrap(),
            Some(dec!(100.50))
        );
        // 101.25 plus 28 places of accrued has 31 digits: the 29th place rounds half to even.
        assert_eq!(
            dirty_price(&value(dec!(101.25), dec!(0.5138888888888888888888888889)))
                .unwrap()
                .unwrap()
                .to_string(),
            "101.76388888888888888888888889"
        );
    }

    fn close(positions: Vec<(&str, Decimal, PositionValue)>) -> BookCloseDefinition {
        BookCloseDefinition {
            book_id: ReferenceDataId::new("DESK").unwrap(),
            close_date: BusinessDate::parse("2026-10-05").unwrap(),
            basis: CloseBasis::DeskClose,
            taken_by: CloseTaker::Schedule {},
            book_version: Version::new(1).unwrap(),
            currency: "USD".into(),
            settlement_date: BusinessDate::parse("2026-10-06").unwrap(),
            snapshot_ids: vec![SnapshotId::new("snapshot-1").unwrap()],
            market_data_set: None,
            curve_versions: vec![],
            positions: positions
                .into_iter()
                .map(|(instrument, quantity, value)| ClosedPosition {
                    instrument_id: id(instrument),
                    quantity: ExactDecimal::new(quantity),
                    unit: QuantityUnit::Face,
                    value,
                })
                .collect(),
            effective: EffectiveInterval {
                from: UtcTimestamp::parse("2026-10-05T21:30:00Z").unwrap(),
                until: None,
            },
            provenance: ReferenceProvenance {
                source: SourceId::new("book-close").unwrap(),
                evidence_reference: "book-close:test".into(),
            },
        }
    }

    #[test]
    fn holdings_line_the_close_up_against_the_book_now() {
        let valued = PositionValue::Valued {
            instrument_version: Version::new(1).unwrap(),
            clean_price_mid: ExactDecimal::new(dec!(99)),
            accrued_interest: ExactDecimal::new(dec!(1)),
            risk: PositionRisk::Unpublished {},
        };
        let missing = PositionValue::Unvalued {
            reason: UnvaluedReason::MissingResult {},
        };
        let closed = close(vec![
            ("HELD", dec!(1000), valued.clone()),
            ("REMOVED", dec!(500), valued.clone()),
            ("ZERO", Decimal::ZERO, valued.clone()),
            ("UNVALUED", dec!(200), missing.clone()),
        ]);
        let (held, added, unvalued, zero) = (id("HELD"), id("ADDED"), id("UNVALUED"), id("NONE"));
        let now = [
            CurrentPosition {
                instrument_id: &added,
                quantity: dec!(300),
                value: &valued,
                quoted: None,
            },
            CurrentPosition {
                instrument_id: &held,
                quantity: dec!(1500),
                value: &valued,
                quoted: None,
            },
            CurrentPosition {
                instrument_id: &unvalued,
                quantity: dec!(200),
                value: &valued,
                quoted: None,
            },
            CurrentPosition {
                instrument_id: &zero,
                quantity: Decimal::ZERO,
                value: &valued,
                quoted: None,
            },
        ];
        let holdings = holdings_since_close(&closed, &now).unwrap();
        let rows: Vec<_> = holdings
            .iter()
            .map(|h| {
                (
                    h.instrument_id,
                    h.close_face,
                    h.close_dirty_price,
                    h.face,
                    h.dirty_price,
                )
            })
            .collect();
        assert_eq!(
            rows,
            [
                (
                    "HELD",
                    dec!(1000),
                    Some(dec!(100)),
                    dec!(1500),
                    Some(dec!(100))
                ),
                ("REMOVED", dec!(500), Some(dec!(100)), Decimal::ZERO, None),
                ("UNVALUED", dec!(200), None, dec!(200), Some(dec!(100))),
                ("ADDED", Decimal::ZERO, None, dec!(300), Some(dec!(100))),
            ]
        );
        assert!(holdings.iter().all(|h| h.entitled_cash.is_none()));
        let needing: Vec<_> = holdings
            .iter()
            .filter(|h| h.needs_entitled_cash())
            .map(|h| h.instrument_id)
            .collect();
        assert_eq!(needing, ["HELD"]);
        let twice = [now[1], now[1]];
        assert!(holdings_since_close(&closed, &twice).is_err());
    }

    /// A quote with a yield, DV01, convexity and G-spread mid.
    fn risked(clean: Decimal, accrued: Decimal) -> BondQuoteOutput {
        BondQuoteOutput {
            ytm_mid: Some(dec!(0.0512)),
            dv01: Some(dec!(0.0712)),
            convexity: Some(dec!(61.2)),
            g_spread_mid: Some(dec!(95)),
            ..quote(clean, accrued)
        }
    }

    fn risk_of(value: PositionValue) -> PositionRisk {
        match value {
            PositionValue::Valued { risk, .. } => risk,
            unvalued => panic!("unvalued: {unvalued:?}"),
        }
    }

    #[test]
    fn a_value_records_the_risk_its_quote_published_in_the_level_it_is_quoted_on() {
        let value = |quote: &BondQuoteOutput| risk_of(valued("A", quote));
        let mut read = risked(dec!(99.25), dec!(1.25));
        let published = |spread, cs01_mid| PositionRisk::Yield {
            yield_type: QuotedYield::ToMaturity,
            yield_mid: ExactDecimal::new(dec!(0.0512)),
            spread: Some(spread),
            dv01_mid: ExactDecimal::new(dec!(0.0712)),
            cs01_mid,
            convexity_mid: ExactDecimal::new(dec!(61.2)),
        };
        let g_spread = QuotedSpread::GSpread {
            bps: ExactDecimal::new(dec!(95)),
        };
        assert_eq!(value(&read), published(g_spread, None));
        // A Z-spread, with its CS01, before a G-spread.
        read.z_spread_mid = Some(dec!(88));
        read.cs01 = Some(dec!(0.0705));
        let z_spread = QuotedSpread::ZSpread {
            bps: ExactDecimal::new(dec!(88)),
        };
        assert_eq!(
            value(&read),
            published(z_spread, Some(ExactDecimal::new(dec!(0.0705))))
        );
        // A callable on its workouts or a perpetual: its yield to worst, with no spread.
        let to_worst = BondQuoteOutput {
            ytm_mid: None,
            ytw: Some(dec!(0.0731)),
            z_spread_mid: None,
            g_spread_mid: None,
            cs01: None,
            ..read.clone()
        };
        assert_eq!(
            value(&to_worst),
            PositionRisk::Yield {
                yield_type: QuotedYield::ToWorst,
                yield_mid: ExactDecimal::new(dec!(0.0731)),
                spread: None,
                dv01_mid: ExactDecimal::new(dec!(0.0712)),
                cs01_mid: None,
                convexity_mid: ExactDecimal::new(dec!(61.2)),
            }
        );
        // A floating rate note: its discount margin and the margin's CS01. It has no yield,
        // so its rate DV01 and effective duration are not recorded.
        let floater = BondQuoteOutput {
            ytm_mid: None,
            dv01: Some(dec!(0.0031)),
            effective_duration: Some(dec!(0.031)),
            convexity: None,
            discount_margin_mid: Some(dec!(62.5)),
            cs01: Some(dec!(0.0451)),
            ..read.clone()
        };
        assert_eq!(
            value(&floater),
            PositionRisk::DiscountMargin {
                discount_margin_mid: ExactDecimal::new(dec!(62.5)),
                cs01_mid: ExactDecimal::new(dec!(0.0451)),
            }
        );
        // A yield without its convexity, or a margin without its CS01, is no risk.
        for unpublished in [
            BondQuoteOutput {
                convexity: None,
                ..read.clone()
            },
            BondQuoteOutput {
                cs01: None,
                ..floater.clone()
            },
        ] {
            assert_eq!(value(&unpublished), PositionRisk::Unpublished {});
        }
    }

    /// One face position's value from `quote`, in the book's currency.
    fn valued(instrument_id: &str, quote: &BondQuoteOutput) -> PositionValue {
        position_value(
            &id(instrument_id),
            QuantityUnit::Face,
            priced(quote),
            Currency::USD,
        )
    }

    /// The risk the explain reads for one position of `bond`, closed at `at_close` and
    /// quoted now at `now_quote`, at `settlement`.
    fn holding_risk(
        bond: &BondReferenceData,
        at_close: &BondQuoteOutput,
        now_quote: &BondQuoteOutput,
        settlement: &str,
    ) -> Option<HoldingRisk> {
        let closed = close(vec![("HELD", dec!(1000), valued("HELD", at_close))]);
        let now_value = valued("HELD", now_quote);
        let held = id("HELD");
        let calendars = on_sifma();
        let now = [CurrentPosition {
            instrument_id: &held,
            quantity: dec!(1000),
            value: &now_value,
            quoted: Some(QuotedBond {
                quote: now_quote,
                bond,
                calendars: &calendars,
            }),
        }];
        let holdings = holdings_since_close(&closed, &now).unwrap();
        explain_holdings(&closed, &now, holdings, date(settlement))[0].risk
    }

    /// Each model publishes the level a close's risk is in, at most one of them, so the
    /// level a quote's fields show is its model's.
    #[test]
    fn each_model_publishes_at_most_one_level() {
        use crate::optional_valuation::{product_measures, OPTIONAL_SNAPSHOT_MODEL};
        for model in [
            crate::snapshot::BOND_SNAPSHOT_MODEL,
            crate::snapshot::SINKING_FUND_SNAPSHOT_MODEL,
            crate::workout_valuation::WORKOUT_SNAPSHOT_MODEL,
            crate::perpetual_valuation::PERPETUAL_SNAPSHOT_MODEL,
            crate::floating_valuation::FLOATING_SNAPSHOT_MODEL,
            OPTIONAL_SNAPSHOT_MODEL,
        ] {
            let levels = product_measures(model)
                .iter()
                .filter(|measure| ["ytm_mid", "ytw_mid", "discount_margin_mid"].contains(measure))
                .count();
            assert!(levels <= 1, "{model}");
        }
    }

    /// The explain reads each holding's close risk and levels now by instrument, past a
    /// close position held at neither end; on the close's settlement date the rolled price
    /// is the close's dirty price, and across a roll it is priced on the close's yield.
    #[test]
    fn the_explain_joins_the_close_risk_and_the_levels_now_by_instrument() {
        let bond = bond();
        let quote_at = |settlement: &str, clean: Decimal| {
            PricingRouter::new()
                .price(&PricingInput::with_mid_price(
                    bond.clone(),
                    fixture_sifma(),
                    date(settlement),
                    Some(clean),
                    None,
                    None,
                    None,
                    None,
                ))
                .unwrap()
        };
        let at_close = quote_at("2026-10-06", dec!(99.25));
        let unrisked_quote = quote(dec!(100), dec!(0.5));
        let unpublished = valued("UNRISKED", &unrisked_quote);
        let held_at_close = valued("HELD", &at_close);
        let closed = close(vec![
            ("ZERO", Decimal::ZERO, held_at_close.clone()),
            ("UNRISKED", dec!(1000), unpublished.clone()),
            ("HELD", dec!(1000), held_at_close.clone()),
        ]);
        let close_dirty = dirty_price(&held_at_close).unwrap();
        // The yield and spread now are levels whether or not the quote now published its
        // DV01.
        let now_quote = BondQuoteOutput {
            ytm_mid: Some(dec!(0.06)),
            z_spread_mid: Some(dec!(88)),
            dv01: None,
            ..at_close.clone()
        };
        let now_value = valued("HELD", &now_quote);
        let (held, unrisked) = (id("HELD"), id("UNRISKED"));
        let calendars = on_sifma();
        let now = [
            CurrentPosition {
                instrument_id: &unrisked,
                quantity: dec!(1000),
                value: &unpublished,
                quoted: Some(QuotedBond {
                    quote: &unrisked_quote,
                    bond: &bond,
                    calendars: &calendars,
                }),
            },
            CurrentPosition {
                instrument_id: &held,
                quantity: dec!(1000),
                value: &now_value,
                quoted: Some(QuotedBond {
                    quote: &now_quote,
                    bond: &bond,
                    calendars: &calendars,
                }),
            },
        ];
        let explain = |settlement: &str| {
            let holdings = holdings_since_close(&closed, &now).unwrap();
            explain_holdings(&closed, &now, holdings, date(settlement))
        };
        let same_date = explain("2026-10-06");
        let ids: Vec<_> = same_date
            .iter()
            .map(|h| h.since_close.instrument_id)
            .collect();
        assert_eq!(ids, ["UNRISKED", "HELD"]);
        assert_eq!(same_date[0].risk, None);
        let Some(HoldingRisk::Yield {
            at_close: risk,
            now: Some(levels),
        }) = same_date[1].risk
        else {
            panic!("a yield risk with a yield now");
        };
        assert_eq!(Some(risk.decimal_yield), at_close.ytm_mid);
        assert_eq!(Some(risk.dv01), at_close.dv01);
        assert!(matches!(
            now_value,
            PositionValue::Valued {
                risk: PositionRisk::Unpublished {},
                ..
            }
        ));
        assert_eq!(
            levels,
            YieldNow {
                decimal_yield: dec!(0.06),
                spread: Some(Spread::new(dec!(88), SpreadType::ZSpread)),
                rolled_dirty_price: close_dirty,
            }
        );

        // Across a roll the close's yield prices the bond at the later date: quoted back
        // there, it yields the close's yield.
        let Some(HoldingRisk::Yield {
            now: Some(rolled), ..
        }) = explain("2027-01-19")[1].risk
        else {
            panic!("a yield now");
        };
        let rolled = rolled.rolled_dirty_price.unwrap();
        let accrued = quote_at("2027-01-19", dec!(99)).accrued_interest.unwrap();
        let requoted = quote_at("2027-01-19", rolled - accrued);
        let drift = requoted.ytm_mid.unwrap() - risk.decimal_yield;
        assert!(drift.abs() < dec!(0.000000001), "{drift}");
    }

    /// A close in a yield to worst or a discount margin reads the same level now, and none
    /// of another kind; across a roll neither has a rolled price.
    #[test]
    fn the_level_now_is_of_the_kind_the_close_recorded() {
        let bond = bond();
        let base = quote(dec!(100), dec!(0.5));
        let to_worst = |ytw| BondQuoteOutput {
            ytw: Some(ytw),
            dv01: Some(dec!(0.045)),
            convexity: Some(dec!(25)),
            ..base.clone()
        };
        let floater = |margin| BondQuoteOutput {
            discount_margin_mid: Some(margin),
            cs01: Some(dec!(0.044)),
            ..base.clone()
        };
        let risk = |at_close: BondQuoteOutput, now: BondQuoteOutput, settlement: &str| {
            holding_risk(&bond, &at_close, &now, settlement)
        };
        let close_dirty = Some(dec!(100.5));
        assert_eq!(
            risk(to_worst(dec!(0.07)), to_worst(dec!(0.072)), "2026-10-06"),
            Some(HoldingRisk::Yield {
                at_close: CloseYieldRisk {
                    decimal_yield: dec!(0.07),
                    spread: None,
                    dv01: dec!(0.045),
                    cs01: None,
                    convexity: dec!(25),
                },
                now: Some(YieldNow {
                    decimal_yield: dec!(0.072),
                    spread: None,
                    rolled_dirty_price: close_dirty,
                }),
            })
        );
        assert_eq!(
            risk(floater(dec!(60)), floater(dec!(65)), "2026-10-06"),
            Some(HoldingRisk::DiscountMargin {
                at_close: CloseMarginRisk {
                    margin_bps: dec!(60),
                    cs01: dec!(0.044),
                },
                now: Some(MarginNow {
                    margin_bps: dec!(65),
                    rolled_dirty_price: close_dirty,
                }),
            })
        );
        // Another kind now is no level now.
        assert!(matches!(
            risk(floater(dec!(60)), to_worst(dec!(0.07)), "2026-10-06"),
            Some(HoldingRisk::DiscountMargin { now: None, .. })
        ));
        assert!(matches!(
            risk(to_worst(dec!(0.07)), floater(dec!(60)), "2026-10-06"),
            Some(HoldingRisk::Yield { now: None, .. })
        ));
        // Across a roll, no rolled price.
        assert!(matches!(
            risk(to_worst(dec!(0.07)), to_worst(dec!(0.072)), "2027-01-19"),
            Some(HoldingRisk::Yield {
                now: Some(YieldNow {
                    rolled_dirty_price: None,
                    ..
                }),
                ..
            })
        ));
        assert!(matches!(
            risk(floater(dec!(60)), floater(dec!(65)), "2027-01-19"),
            Some(HoldingRisk::DiscountMargin {
                now: Some(MarginNow {
                    rolled_dirty_price: None,
                    ..
                }),
                ..
            })
        ));
    }

    #[test]
    fn cash_is_projected_from_the_schedule_the_router_builds() {
        let bond = bond();
        // 5.375% ACT/ACT: the 15 January 2027 coupon is on 184 days of a 365-day year.
        let coupon = cash_between(
            &bond,
            &on_sifma(),
            None,
            date("2026-10-06"),
            date("2027-01-19"),
        )
        .unwrap()
        .unwrap();
        assert!((coupon - dec!(5.375) * dec!(184) / dec!(365)).abs() < dec!(0.000000000001));
        assert_eq!(
            cash_between(
                &bond,
                &on_sifma(),
                None,
                date("2026-10-06"),
                date("2026-10-06")
            )
            .unwrap(),
            Some(Decimal::ZERO)
        );
        assert!(cash_between(
            &bond,
            &on_sifma(),
            None,
            date("2026-10-07"),
            date("2026-10-06")
        )
        .is_err());
        let floater = BondReferenceData {
            bond_type: BondType::FloatingRate,
            ..bond.clone()
        };
        // A floater whose note was not built is not projected.
        assert_eq!(
            cash_between(
                &floater,
                &on_sifma(),
                None,
                date("2026-10-06"),
                date("2027-01-19")
            )
            .unwrap(),
            None
        );
        let amortizing = BondReferenceData {
            bond_type: BondType::Amortizing,
            ..bond
        };
        assert_eq!(
            cash_between(
                &amortizing,
                &on_sifma(),
                None,
                date("2026-10-06"),
                date("2027-01-19")
            )
            .unwrap(),
            None
        );
    }

    /// A sinking-fund bond's cash between two settlement dates is each coupon on the face
    /// then outstanding and each sink at its price, per 100 original face, as the
    /// independent reference states it (`tests/scripts/sinking_fund_quote_reference.py`).
    #[test]
    fn a_sinkers_entitled_cash_counts_its_sinks() {
        let pack: serde_json::Value =
            serde_json::from_str(include_str!("../tests/fixtures/sinking-fund-quotes.json"))
                .unwrap();
        let text = |value: &serde_json::Value| value.as_str().unwrap().to_owned();
        let sinker = crate::products::sinker(bond());
        for case in pack["entitled_cash"].as_array().unwrap() {
            let cash = cash_between(
                &sinker,
                &on_sifma(),
                None,
                date(&text(&case["from"])),
                date(&text(&case["to"])),
            )
            .unwrap()
            .unwrap();
            let expected: Decimal = text(&case["cash_per_100"]).parse().unwrap();
            assert!(
                (cash - expected).abs() < dec!(0.000000000001),
                "{case}: {cash}"
            );
        }
    }

    #[test]
    fn a_perpetuals_entitled_cash_is_its_coupons_through_its_calls() {
        let perpetual = crate::products::perpetual(bond());
        let cash = |from: &str, to: &str| {
            cash_between(&perpetual, &on_weekends(), None, date(from), date(to))
                .unwrap()
                .unwrap()
        };
        // Its 6.5% coupon on the first call and the next, and no principal.
        assert_eq!(cash("2030-01-01", "2030-08-01"), dec!(6.5));
        assert_eq!(cash("2030-08-01", "2030-12-01"), Decimal::ZERO);
    }
}
