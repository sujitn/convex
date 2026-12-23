//! A pricing configuration's cross-currency basis swap: what brings a fixed bullet's
//! yield-yield asset swap spread into the funding currency. It runs from the bond's
//! settlement to its unadjusted maturity on the configuration's rates convention, both legs
//! rolling back from the maturity with a short first period whatever the convention's stub
//! says, and `price_cross_currency_basis_swap` values the par spread on its funding leg. The
//! bond leg pays the dated swap's index ([`crate::dated_swap`]), projected on the
//! configuration's swap curve. Each leg's index's fixings are read as a floating rate note's
//! are ([`crate::index_fixings`]). A swap starting on the settlement needs no FX rate.
#![forbid(unsafe_code)]
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::{Arc, OnceLock};

use convex::rates::basis::{BasisLegCalendars, BasisSwapCalendars};
use convex::rates::cross_currency::{
    price_cross_currency_basis_swap, CrossCurrencyBasisSwapContract, CrossCurrencyBasisSwapTerms,
    CrossCurrencyCollateral, CrossCurrencyLegTerms,
};
use convex::rates::pricing::SwapValuationInputs;
use convex::rates::{FloatingLegTerms, SwapError};
use convex_core::cashflows::{CashflowError, StubType};
use convex_core::contracts::{ErrorCode, IndexId, TradeId, UtcTimestamp, Version};
use convex_core::fixings::FixingSeries;
use convex_core::{Currency, Date};
use convex_curves::contracts::{CurveKey, CurveRole, CurveSet};
use convex_ports::level_pricing::ResolvedCrossCurrencyBasis;
use convex_ports::reference_master::{LegConvention, LegNotional, RateIndexDefinition};
use convex_ports::snapshot::{MarketSnapshot, SnapshotContent, SnapshotFixing};
use convex_ports::storage::{BondPricingConfig, CrossCurrencyBasisConfig};
use rust_decimal::Decimal;

use crate::calendars::{ResolvedCalendar, ResolvedCalendars};
use crate::configured_swap::{
    cashflow_context, curve_key, helper_terms, invalid, observation_context, swap_failure,
    terms_failure, LastBuilt, ObservedRate, SwapCache, SwapCalendarSet, SwapDates, SwapFixings,
};
use crate::convention_swap::{self, FloatingIndex, InstrumentDates, SwapHelperTerms};
use crate::curve_builder::{calibration_inputs_hash, recipe_inputs_hash};
use crate::index_fixings::IndexFixings;
use crate::optional_valuation::{failure, Failure};

/// What a refusal calls it.
const BASIS_SWAP: &str = "the cross-currency basis swap";

/// One value for each of the four curves a basis swap is priced on.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct BasisCurves<T> {
    /// Discounts the bond leg under the swap's collateral.
    pub bond_discount: T,
    /// Discounts the funding leg under the swap's collateral.
    pub funding_discount: T,
    /// Projects the bond leg's index: the configuration's swap curve.
    pub bond_projection: T,
    /// Projects the funding leg's index.
    pub funding_projection: T,
}

impl<T> BasisCurves<T> {
    /// `value` of each curve's.
    pub(crate) fn try_map<U, E>(
        &self,
        mut value: impl FnMut(&T) -> Result<U, E>,
    ) -> Result<BasisCurves<U>, E> {
        Ok(BasisCurves {
            bond_discount: value(&self.bond_discount)?,
            funding_discount: value(&self.funding_discount)?,
            bond_projection: value(&self.bond_projection)?,
            funding_projection: value(&self.funding_projection)?,
        })
    }

    /// The four in turn.
    pub(crate) fn into_array(self) -> [T; 4] {
        [
            self.bond_discount,
            self.funding_discount,
            self.bond_projection,
            self.funding_projection,
        ]
    }
}

impl<'a> BasisCurves<&'a str> {
    /// The curves `configuration` names for its basis swap, when it names one.
    pub(crate) fn of(configuration: &'a BondPricingConfig) -> Option<Self> {
        let basis = configuration.cross_currency_basis.as_ref()?;
        Some(Self {
            bond_discount: basis.bond_discount_curve.as_str(),
            funding_discount: basis.funding_discount_curve.as_str(),
            bond_projection: configuration.analytics_curves.swap_curve.as_ref()?.as_str(),
            funding_projection: basis.funding_projection_curve.as_str(),
        })
    }
}

/// What the four curves of one snapshot's basis swap are built from, or why that cannot be
/// told, found once for every valuation on the snapshot: hashing the curves' records again
/// for each bond is work a quote tick need not repeat.
#[derive(Debug, Default)]
pub(crate) struct BasisCurveInputs(OnceLock<Result<BasisCurves<String>, Failure>>);

impl BasisCurveInputs {
    /// Those of `snapshot`, always the same one.
    pub(crate) fn of(&self, snapshot: &MarketSnapshot) -> Result<&BasisCurves<String>, Failure> {
        self.0
            .get_or_init(|| {
                let content = snapshot.content();
                BasisCurves::of(&content.configuration)
                    .ok_or_else(not_named)?
                    .try_map(|id| inputs_hash(content, id))
            })
            .as_ref()
            .map_err(Clone::clone)
    }
}

/// What curve `curve_id` of a snapshot's `content` is built from.
fn inputs_hash(content: &SnapshotContent, curve_id: &str) -> Result<String, Failure> {
    let record = content
        .curve_recipes
        .iter()
        .find(|record| record.curve_id.as_str() == curve_id);
    let hash = match (record, &content.calibration) {
        (Some(record), _) => recipe_inputs_hash(record),
        (None, Some(capture)) => match capture
            .curves
            .iter()
            .find(|pin| pin.curve_id.as_str() == curve_id)
        {
            Some(pin) => calibration_inputs_hash(capture, pin),
            None => return Err(missing_curve(curve_id)),
        },
        (None, None) => return Err(missing_curve(curve_id)),
    };
    hash.map_err(|error| invalid(error.to_string()))
}

fn missing_curve(curve_id: &str) -> Failure {
    failure(
        ErrorCode::MissingMarketData,
        format!("{BASIS_SWAP} is priced on curve {curve_id}, which the snapshot holds no recipe or calibration of"),
    )
}

pub(crate) fn not_named() -> Failure {
    invalid("the configuration names no cross-currency basis swap")
}

/// The market a basis swap is priced on: the curve set holding its four curves, what each
/// is built from, the snapshot's fixings, and the valuation's date and cutoff.
#[derive(Clone, Copy)]
pub(crate) struct CrossCurrencyBasisMarket<'a> {
    pub curves: &'a CurveSet,
    /// Each curve's inputs ([`crate::BuiltCurve::inputs_hash`]): a refit moves them whatever
    /// its key says.
    pub inputs: &'a BasisCurves<String>,
    pub fixings: &'a [SnapshotFixing],
    pub valuation_date: Date,
    pub known_at: UtcTimestamp,
}

/// A basis swap's par spread, and what it read.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct PricedCrossCurrencyBasis {
    /// The par spread on its funding leg, a decimal.
    pub funding_leg_basis: f64,
    /// Whether an observation awaiting publication, on either leg, was valued on the fixing
    /// a [`crate::index_fixings::FixingCarry`] carries.
    pub is_fixing_carried: bool,
}

/// One leg of the configured basis swap: its convention, its index and that index's
/// fixings, on its calendar.
struct BasisLeg {
    convention: LegConvention,
    rate_index: RateIndexDefinition,
    index_calendar: Arc<ResolvedCalendar>,
    fixings: Arc<IndexFixings>,
}

impl BasisLeg {
    fn new(
        convention: &LegConvention,
        rate_index: &RateIndexDefinition,
        calendars: &SwapCalendarSet,
    ) -> Result<Self, Failure> {
        let index_calendar = calendars.get(&rate_index.calendar_id)?.clone();
        Ok(Self {
            convention: convention.clone(),
            rate_index: rate_index.clone(),
            fixings: Arc::new(
                IndexFixings::new(rate_index, index_calendar.clone())
                    .map_err(|error| invalid(error.to_string()))?,
            ),
            index_calendar,
        })
    }
}

/// Each index's observations by one valuation date in one basis swap.
#[derive(Clone)]
pub(crate) struct BasisFixings {
    /// The bond leg's.
    pub bond: SwapFixings,
    /// The funding leg's.
    pub funding: SwapFixings,
}

/// A configuration's cross-currency basis swap, ready to build to any bond's maturity.
pub(crate) struct CrossCurrencyBasis {
    bond: BasisLeg,
    funding: BasisLeg,
    /// The legs' and the indices' calendars.
    calendars: SwapCalendarSet,
    terms: SwapHelperTerms,
    curve_ids: BasisCurves<Arc<str>>,
    /// Each swap's observations by a valuation date, found once: discovering them builds
    /// the swap.
    observed: SwapCache<SwapDates, BasisFixings>,
    /// Each swap's par spread on a market, priced once: a quote tick prices no swap, and a
    /// curve or fixing tick each one once.
    priced: SwapCache<PricedOn, f64>,
}

/// A configuration's basis swap, built once for the records its snapshots resolve and kept
/// with what it caches: a Live activation's ticks share one.
#[derive(Default)]
pub(crate) struct CrossCurrencyBases(LastBuilt<BasisSource, CrossCurrencyBasis>);

/// What a basis swap is built from.
struct BasisSource {
    config: CrossCurrencyBasisConfig,
    resolved: Arc<ResolvedCrossCurrencyBasis>,
    bond_projection: Arc<str>,
}

impl CrossCurrencyBases {
    /// `configuration`'s basis swap on `resolved`, on the calendars `calendars` resolves,
    /// built again only for other records or another configuration. A configuration that
    /// names none, or a swap whose records are not resolved, is refused.
    pub(crate) fn of(
        &self,
        configuration: &BondPricingConfig,
        resolved: Option<&Arc<ResolvedCrossCurrencyBasis>>,
        calendars: &ResolvedCalendars,
    ) -> Result<Arc<CrossCurrencyBasis>, Failure> {
        let (Some(config), Some(curve_ids)) = (
            &configuration.cross_currency_basis,
            BasisCurves::of(configuration),
        ) else {
            return Err(not_named());
        };
        let resolved = resolved.ok_or_else(|| {
            failure(
                ErrorCode::MissingMarketData,
                "the configuration's cross-currency basis convention, an index of its legs or a calendar is not in force at the cutoff",
            )
        })?;
        self.0.get_or(
            |built| {
                &built.config == config
                    && &*built.bond_projection == curve_ids.bond_projection
                    && &built.resolved == resolved
            },
            || {
                let basis = CrossCurrencyBasis::of(config, &curve_ids, resolved, calendars)?;
                let source = BasisSource {
                    config: config.clone(),
                    resolved: resolved.clone(),
                    bond_projection: basis.curve_ids.bond_projection.clone(),
                };
                Ok((source, basis))
            },
        )
    }
}

/// What one swap's par spread depends on: its dates, what its curves are built from, and
/// how each observed date of each index is valued.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct PricedOn {
    dates: SwapDates,
    inputs: BasisCurves<String>,
    bond_observed: Vec<ObservedRate>,
    funding_observed: Vec<ObservedRate>,
}

impl CrossCurrencyBasis {
    /// The basis swap `config` from the records `resolved` holds, on the calendars
    /// `calendars` resolves and the curves `curve_ids`.
    fn of(
        config: &CrossCurrencyBasisConfig,
        curve_ids: &BasisCurves<&str>,
        resolved: &ResolvedCrossCurrencyBasis,
        calendars: &ResolvedCalendars,
    ) -> Result<Self, Failure> {
        let terms = resolved
            .terms()
            .map_err(|error| invalid(error.to_string()))?;
        let calendars = SwapCalendarSet::of(&resolved.calendars, calendars)?;
        Ok(Self {
            bond: BasisLeg::new(terms.legs.bond, terms.bond_rate_index, &calendars)?,
            funding: BasisLeg::new(terms.legs.funding, terms.funding_rate_index, &calendars)?,
            calendars,
            terms: helper_terms(&config.collateral_agreement, Vec::new()),
            curve_ids: curve_ids.try_map(|id| Ok::<_, Failure>(Arc::from(*id)))?,
            observed: SwapCache::default(),
            priced: SwapCache::default(),
        })
    }

    /// When the administrator of either leg's index publishes an observation.
    fn publication(&self, index: &IndexId, date: Date) -> Result<UtcTimestamp, CashflowError> {
        let leg = if index == self.bond.fixings.index_id() {
            &self.bond
        } else {
            &self.funding
        };
        leg.fixings.publication(index, date)
    }

    /// The swap from `settlement` to `maturity` on `curves`, collateralized in
    /// `collateral_currency`, its legs' notionals `notionals`, the bond leg's first.
    fn contract(
        &self,
        settlement: Date,
        maturity: Date,
        curves: BasisCurves<CurveKey>,
        collateral_currency: Currency,
        notionals: [LegNotional; 2],
    ) -> Result<CrossCurrencyBasisSwapContract, Failure> {
        let instrument = InstrumentDates {
            start: settlement,
            end: maturity,
        };
        let leg = |leg: &BasisLeg, notional, projection_curve, discount_curve| {
            let currency = leg.rate_index.currency;
            let calendar = self.calendars.get(&leg.convention.calendar_id)?;
            convention_swap::leg_terms(
                &leg.convention,
                calendar,
                instrument,
                StubType::ShortFirst,
                &self.terms,
            )
            .and_then(|terms| {
                let index = FloatingIndex {
                    index: &leg.rate_index,
                    calendar: leg.index_calendar.pin().clone(),
                    projection_curve,
                };
                convention_swap::floating_terms(terms, index, &self.terms, Decimal::ZERO)
            })
            .and_then(|floating| {
                convention_swap::cross_currency_leg(
                    notional,
                    floating,
                    currency,
                    discount_curve,
                    collateral_currency,
                )
            })
            .map_err(|error| terms_failure(BASIS_SWAP, error))
        };
        let [bond_notional, funding_notional] = notionals;
        let terms = CrossCurrencyBasisSwapTerms {
            schema_version: 1,
            trade_id: TradeId::new("cross-currency-basis").map_err(|e| invalid(e.to_string()))?,
            version: Version::FIRST,
            effective_date: settlement,
            maturity_date: maturity,
            pay: leg(
                &self.bond,
                bond_notional,
                curves.bond_projection,
                curves.bond_discount,
            )?,
            receive: leg(
                &self.funding,
                funding_notional,
                curves.funding_projection,
                curves.funding_discount,
            )?,
            collateral: CrossCurrencyCollateral {
                agreement: self.terms.collateral_agreement.clone(),
                currency: collateral_currency,
            },
        };
        let calendars = BasisSwapCalendars {
            pay: self.leg_calendars(&terms.pay)?,
            receive: self.leg_calendars(&terms.receive)?,
        };
        terms
            .clone()
            .build(&calendars)
            .map_err(|error| swap_failure(BASIS_SWAP, error))
    }

    /// One leg's calendars, bound.
    fn leg_calendars(&self, leg: &CrossCurrencyLegTerms) -> Result<BasisLegCalendars<'_>, Failure> {
        let FloatingLegTerms::Overnight(overnight) = &leg.floating else {
            return Err(swap_failure(
                BASIS_SWAP,
                SwapError::Unsupported {
                    feature: "term index",
                    reason: "each leg pays an overnight index",
                },
            ));
        };
        Ok(BasisLegCalendars {
            leg: self.calendars.leg(&overnight.leg.calendars)?,
            reset: None,
            fixing: None,
            observation: Some(self.calendars.binding(&overnight.observation_calendar)?),
        })
    }

    /// The observations of each index by `valuation_date` in the swap from `settlement` to
    /// `maturity`; later ones are forecast. Found once for each swap and date: which dates a
    /// swap observes depends on neither its curves nor its notionals nor its collateral, so
    /// it is built on the configured curves at any version, its notionals constant.
    pub(crate) fn observed_by(
        &self,
        settlement: Date,
        maturity: Date,
        valuation_date: Date,
    ) -> Result<BasisFixings, Failure> {
        let dates = SwapDates {
            settlement,
            maturity,
            valuation_date,
        };
        self.observed.get_or(dates, || {
            let any_version = self.curve_ids.try_map(|id| {
                Ok::<_, Failure>(CurveKey {
                    id: id.to_string(),
                    version: "observed".to_owned(),
                })
            })?;
            let contract = self.contract(
                settlement,
                maturity,
                any_version,
                self.bond.rate_index.currency,
                [LegNotional::Constant; 2],
            )?;
            let requests = contract
                .observed_requests(
                    observation_context(&self.terms, valuation_date)?,
                    |index, date| self.publication(index, date),
                )
                .map_err(|error| swap_failure(BASIS_SWAP, error))?;
            let (bond, funding) = requests
                .into_iter()
                .partition(|request| &request.requirement.index_id == self.bond.fixings.index_id());
            let of_leg = |leg: &BasisLeg, projection: &Arc<str>, observed| {
                SwapFixings::new(
                    leg.fixings.clone(),
                    projection.clone(),
                    valuation_date,
                    observed,
                )
            };
            Ok(BasisFixings {
                bond: of_leg(&self.bond, &self.curve_ids.bond_projection, bond),
                funding: of_leg(&self.funding, &self.curve_ids.funding_projection, funding),
            })
        })
    }

    /// The par spread on the funding leg of the swap from `settlement` to `maturity` on
    /// `market`, on the fixings [`SwapFixings::rates`] reads. Its collateral is in the
    /// currency the bond leg's discount curve is collateralized in, which the library
    /// checks the funding leg's against.
    pub(crate) fn par_spread(
        &self,
        settlement: Date,
        maturity: Date,
        market: CrossCurrencyBasisMarket<'_>,
    ) -> Result<PricedCrossCurrencyBasis, Failure> {
        let curves = self
            .curve_ids
            .try_map(|id| curve_key(market.curves, id, BASIS_SWAP))?;
        let observed = self.observed_by(settlement, maturity, market.valuation_date)?;
        let rates = |fixings: &SwapFixings, projection| {
            fixings.rates(market.fixings, market.known_at, market.curves, projection)
        };
        let bond = rates(&observed.bond, &curves.bond_projection)?;
        let funding = rates(&observed.funding, &curves.funding_projection)?;
        let is_fixing_carried = bond.is_fixing_carried || funding.is_fixing_carried;
        let priced_on = PricedOn {
            dates: SwapDates {
                settlement,
                maturity,
                valuation_date: market.valuation_date,
            },
            inputs: market.inputs.clone(),
            bond_observed: bond.observed,
            funding_observed: funding.observed,
        };
        let funding_leg_basis = self.priced.get_or(priced_on, || {
            let collateral_currency = collateral_currency(market.curves, &curves.bond_discount)?;
            let contract = self.contract(
                settlement,
                maturity,
                curves,
                collateral_currency,
                [
                    self.bond.convention.notional,
                    self.funding.convention.notional,
                ],
            )?;
            let mut observations = bond.observations;
            observations.extend(funding.observations);
            let fixings = FixingSeries::new(observations).map_err(|e| invalid(e.to_string()))?;
            price_cross_currency_basis_swap(
                &contract,
                &SwapValuationInputs {
                    curves: market.curves,
                    fixings: &fixings,
                },
                cashflow_context(&self.terms, market.valuation_date, market.known_at),
                |index, date| self.publication(index, date),
            )
            .and_then(|valuation| valuation.par_spread(self.funding.rate_index.currency))
            .map(|spread| spread.value().get())
            .map_err(|error| swap_failure(BASIS_SWAP, error))
        })?;
        Ok(PricedCrossCurrencyBasis {
            funding_leg_basis,
            is_fixing_carried,
        })
    }
}

/// The currency of the collateral `discount` discounts cash under.
fn collateral_currency(curves: &CurveSet, discount: &CurveKey) -> Result<Currency, Failure> {
    let curve = curves.get(discount).map_err(|e| invalid(e.to_string()))?;
    match curve.recipe().role {
        CurveRole::Discount {
            collateral_currency,
        } => Ok(collateral_currency),
        _ => Err(invalid(format!(
            "{BASIS_SWAP} is discounted on {}, which is not a discount curve",
            discount.id
        ))),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
pub(crate) mod tests {
    use super::*;
    use crate::dated_swap::tests::{
        configuration as with_dated_swap, resolved_swap, showcase_curves,
    };
    use crate::ports::reference_master::{ConventionSettings, LegRate, MasterDefinition};
    use convex_core::contracts::ReferenceDataId;
    use convex_curves::contracts::{build_curve_set, CurveRecipe};
    use convex_ports::reference_master::{MasterRecord, ReferencePin};
    use serde_json::json;

    const VALUATION: &str = "2026-10-07";
    const SETTLEMENT: &str = "2026-10-09";
    const MATURITY: &str = "2031-06-15";

    fn date(text: &str) -> Date {
        Date::parse(text).unwrap()
    }

    fn pin(id: &str) -> ReferencePin {
        ReferencePin {
            id: ReferenceDataId::new(id).unwrap(),
            version: Version::FIRST,
        }
    }

    /// The basis into EUR beside [`resolved_swap`]: SOFR, whose notional resets, against
    /// €STR, on the dated swap's calendar and leg terms.
    pub(crate) fn resolved_basis() -> ResolvedCrossCurrencyBasis {
        let swap = resolved_swap();
        let mut estr = swap.rate_index.clone();
        let MasterDefinition::RateIndex(index) = &mut estr.definition else {
            panic!("the dated swap pays a rate index");
        };
        index.rate_index_id = ReferenceDataId::new("eur-estr").unwrap();
        index.index_id = IndexId::new("EUR-ESTR").unwrap();
        index.currency = Currency::EUR;
        let mut convention: MasterRecord = swap.convention.clone();
        let MasterDefinition::Convention(definition) = &mut convention.definition else {
            panic!("the dated swap is on a convention");
        };
        definition.convention_id = ReferenceDataId::new("eurusd-xccy").unwrap();
        let ConventionSettings::Rates(rates) = &mut definition.settings else {
            panic!("the dated swap is on a rates convention");
        };
        rates.legs[0].rate = LegRate::Floating {
            rate_index: pin("eur-estr"),
        };
        rates.legs[1].notional = LegNotional::ResetsToFxForward;
        ResolvedCrossCurrencyBasis {
            convention,
            bond_rate_index: swap.rate_index,
            funding_rate_index: estr,
            calendars: swap.calendars,
        }
    }

    /// The dated swap tests' configuration, naming [`resolved_basis`] too.
    pub(crate) fn configuration() -> BondPricingConfig {
        let mut config = with_dated_swap();
        config.cross_currency_basis = Some(CrossCurrencyBasisConfig {
            convention_id: ReferenceDataId::new("eurusd-xccy").unwrap(),
            collateral_agreement: pin("usd-csa"),
            bond_discount_curve: "D.OIS".into(),
            funding_discount_curve: "D.EURUSD".into(),
            funding_projection_curve: "P.ESTR".into(),
        });
        config
    }

    /// The showcase's USD curves with SOFR at 3.7%, EUR cash under USD collateral at
    /// `eur_under_usd` and €STR at `estr`, each flat and continuous.
    fn curves(eur_under_usd: f64, estr: f64) -> CurveSet {
        let flat = |id: &str, role: serde_json::Value, rate: f64| -> CurveRecipe {
            serde_json::from_value(json!({
                "key": {"id": id, "version": "1"}, "currency": "EUR", "role": role,
                "reference_date": VALUATION, "time_basis": "Act365Fixed",
                "representation": {"ZeroRates": {"compounding": "Continuous"}},
                "interpolation": "Linear", "extrapolation": "None", "dependencies": [],
                "calibration": "Direct",
                "source": {"Nodes": [
                    {"pillar": {"Tenor": 0}, "quote": {"value": rate, "unit": "DecimalRate"}},
                    {"pillar": {"Tenor": 50}, "quote": {"value": rate, "unit": "DecimalRate"}}
                ]}
            }))
            .unwrap()
        };
        let discount = json!({"kind": "Discount", "collateral_currency": "USD"});
        let projection = json!({"kind": "Projection", "index_id": "EUR-ESTR"});
        build_curve_set(
            &[
                flat("D.EURUSD", discount, eur_under_usd),
                flat("P.ESTR", projection, estr),
            ],
            &showcase_curves(VALUATION, 0.037),
        )
        .unwrap()
        .curves
    }

    fn basis() -> Arc<CrossCurrencyBasis> {
        CrossCurrencyBases::default()
            .of(
                &configuration(),
                Some(&Arc::new(resolved_basis())),
                &ResolvedCalendars::default(),
            )
            .unwrap()
    }

    /// What each curve is built from, before any refit.
    fn first_inputs() -> BasisCurves<String> {
        BasisCurves {
            bond_discount: "D.OIS".into(),
            funding_discount: "D.EURUSD".into(),
            bond_projection: "P.SOFR".into(),
            funding_projection: "P.ESTR".into(),
        }
    }

    /// The par spread on the €STR leg from `settlement`, with nothing observed yet.
    fn par_spread(
        basis: &CrossCurrencyBasis,
        settlement: &str,
        curves: &CurveSet,
        inputs: &BasisCurves<String>,
    ) -> f64 {
        let market = CrossCurrencyBasisMarket {
            curves,
            inputs,
            fixings: &[],
            valuation_date: date(VALUATION),
            known_at: UtcTimestamp::parse("2026-10-07T07:00:00Z").unwrap(),
        };
        let priced = basis
            .par_spread(date(settlement), date(MATURITY), market)
            .unwrap();
        assert!(!priced.is_fixing_carried);
        priced.funding_leg_basis
    }

    /// A tick that refits none of the four curves prices no swap: the value is the one
    /// kept. A refit of any one of them under the same key prices it again.
    #[test]
    fn a_swap_is_priced_again_only_for_a_curve_it_reads() {
        let basis = basis();
        let first = par_spread(&basis, SETTLEMENT, &curves(0.022, 0.02), &first_inputs());
        let refit = curves(0.025, 0.021);
        assert_eq!(
            par_spread(&basis, SETTLEMENT, &refit, &first_inputs()),
            first
        );
        let changed = |change: fn(&mut BasisCurves<String>) -> &mut String| {
            let mut inputs = first_inputs();
            change(&mut inputs).push_str(" refit");
            inputs
        };
        for inputs in [
            changed(|inputs| &mut inputs.bond_discount),
            changed(|inputs| &mut inputs.funding_discount),
            changed(|inputs| &mut inputs.bond_projection),
            changed(|inputs| &mut inputs.funding_projection),
        ] {
            let again = par_spread(&basis, SETTLEMENT, &refit, &inputs);
            assert!((again - first).abs() > 0.0001, "{inputs:?}");
        }
    }

    /// The swap is built once for the records and configuration it is on, and again for
    /// others: another swap curve is another swap.
    #[test]
    fn a_basis_swap_is_built_once_for_its_records_and_configuration() {
        let bases = CrossCurrencyBases::default();
        let calendars = ResolvedCalendars::default();
        let resolved = Arc::new(resolved_basis());
        let of = |configuration: &BondPricingConfig, resolved| {
            bases.of(configuration, Some(resolved), &calendars).unwrap()
        };
        let mut configuration = configuration();
        let first = of(&configuration, &resolved);
        assert!(Arc::ptr_eq(&first, &of(&configuration, &resolved)));
        configuration.analytics_curves.swap_curve = Some("P.OTHER".into());
        assert!(!Arc::ptr_eq(&first, &of(&configuration, &resolved)));
        let unresolved = bases.of(&configuration, None, &calendars);
        assert_eq!(unresolved.err().unwrap().code, ErrorCode::MissingMarketData);
        configuration.cross_currency_basis = None;
        let unnamed = bases.of(&configuration, Some(&resolved), &calendars);
        assert_eq!(unnamed.err().unwrap().code, ErrorCode::InvalidInput);
    }
}
