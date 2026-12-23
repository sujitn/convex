//! A pricing configuration's dated swap: the swap a fixed bullet's yield-yield asset swap
//! spread is taken against. It runs from the bond's settlement to its unadjusted maturity
//! on the configuration's rates convention, both legs rolling back from the maturity with a
//! short first period whatever the convention's stub says, and `price_swap` values its par
//! rate on the configuration's discount and swap curves. Its notional is 100, its cash
//! unrounded and its coupons may be negative, as a par rate needs. Its index's fixings are
//! read as a floating rate note's are ([`crate::index_fixings`]).
#![forbid(unsafe_code)]
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;

use convex::rates::pricing::{price_swap, SwapValuationInputs};
use convex::rates::{
    CollateralTerms, FixedLegTerms, FloatingLegTerms, SwapCalendars, SwapContract, SwapTerms,
    TermRatePeriod,
};
use convex_analytics::spreads::DatedSwapRate;
use convex_core::cashflows::StubType;
use convex_core::contracts::{ErrorCode, TradeId, UtcTimestamp, Version};
use convex_core::fixings::FixingSeries;
use convex_core::Date;
use convex_curves::contracts::{CurveKey, CurveSet};
use convex_ports::level_pricing::ResolvedDatedSwap;
use convex_ports::reference_master::{LegConvention, RateIndexDefinition};
use convex_ports::snapshot::SnapshotFixing;
use convex_ports::storage::{self, BondPricingConfig, DatedSwapConfig};
use rust_decimal::Decimal;

use crate::calendars::ResolvedCalendars;
use crate::configured_swap::{
    cashflow_context, curve_key, helper_terms, invalid, observation_context, swap_failure,
    terms_failure, LastBuilt, ObservedRate, SwapCache, SwapCalendarSet, SwapDates, SwapFixings,
};
use crate::convention_swap::{
    self, profile, FloatingIndex, InstrumentDates, SwapHelperTerms, TermResetSettings,
};
use crate::index_fixings::IndexFixings;
use crate::optional_valuation::{failure, Failure};

/// What a refusal calls it.
const DATED_SWAP: &str = "the dated swap";

/// The market a dated swap is priced on: the curve set holding the configuration's
/// discount and swap curves, what each of the two is built from, the snapshot's fixings,
/// and the valuation's date and cutoff.
#[derive(Clone, Copy)]
pub(crate) struct DatedSwapMarket<'a> {
    pub curves: &'a CurveSet,
    /// The discount curve's inputs ([`crate::BuiltCurve::inputs_hash`]): a refit moves them
    /// whatever its key says.
    pub discount_inputs: &'a str,
    /// The swap curve's inputs.
    pub projection_inputs: &'a str,
    pub fixings: &'a [SnapshotFixing],
    pub valuation_date: Date,
    pub known_at: UtcTimestamp,
}

/// A dated swap's par rate, and what it read.
pub(crate) struct PricedDatedSwap {
    /// Its par rate and fixed leg's periods.
    pub rate: DatedSwapRate,
    /// Whether an observation awaiting publication was valued on the fixing a
    /// [`crate::index_fixings::FixingCarry`] carries.
    pub is_fixing_carried: bool,
}

/// A configuration's dated swap, ready to build to any bond's maturity.
pub(crate) struct DatedSwap {
    fixed: LegConvention,
    floating: LegConvention,
    rate_index: RateIndexDefinition,
    /// The legs' and the index's calendars.
    calendars: SwapCalendarSet,
    /// The index's fixings, on its calendar.
    fixings: Arc<IndexFixings>,
    terms: SwapHelperTerms,
    discount_curve: String,
    projection_curve: Arc<str>,
    /// Each swap's observations by a valuation date, found once: discovering them builds
    /// the swap.
    observed: SwapCache<SwapDates, SwapFixings>,
    /// Each swap's par rate on a market, priced once: a quote tick prices no swap, and a
    /// curve or fixing tick each one once.
    priced: SwapCache<PricedOn, DatedSwapRate>,
}

/// A configuration's dated swap, built once for the records its snapshots resolve and kept
/// with what it caches: a Live activation's ticks share one.
#[derive(Default)]
pub(crate) struct DatedSwaps(LastBuilt<DatedSwapSource, DatedSwap>);

/// What a dated swap is built from: its configuration, its records and its two curves.
struct DatedSwapSource {
    config: DatedSwapConfig,
    resolved: Arc<ResolvedDatedSwap>,
    discount_curve: String,
    projection_curve: Arc<str>,
}

impl DatedSwaps {
    /// `configuration`'s dated swap on `resolved`, on the calendars `calendars` resolves,
    /// built again only for other records or another configuration. A configuration that
    /// names none, or a swap whose records are not resolved, is refused.
    pub(crate) fn of(
        &self,
        configuration: &BondPricingConfig,
        resolved: Option<&Arc<ResolvedDatedSwap>>,
        calendars: &ResolvedCalendars,
    ) -> Result<Arc<DatedSwap>, Failure> {
        let config = configuration
            .dated_swap
            .as_ref()
            .ok_or_else(|| invalid("the configuration names no dated swap"))?;
        let resolved = resolved.ok_or_else(|| {
            failure(
                ErrorCode::MissingMarketData,
                "the configuration's dated swap convention, its index or a calendar is not in force at the cutoff",
            )
        })?;
        let curves = &configuration.analytics_curves;
        self.0.get_or(
            |built| {
                &built.config == config
                    && built.discount_curve == curves.discount_curve.as_str()
                    && curves
                        .swap_curve
                        .as_ref()
                        .is_some_and(|id| &*built.projection_curve == id.as_str())
                    && &built.resolved == resolved
            },
            || {
                let swap = DatedSwap::of(configuration, config, resolved, calendars)?;
                let source = DatedSwapSource {
                    config: config.clone(),
                    resolved: resolved.clone(),
                    discount_curve: swap.discount_curve.clone(),
                    projection_curve: swap.projection_curve.clone(),
                };
                Ok((source, swap))
            },
        )
    }
}

/// What one swap's par rate depends on: its dates, what its two curves are built from, and
/// how each observed date is valued.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct PricedOn {
    dates: SwapDates,
    discount_inputs: String,
    projection_inputs: String,
    observed: Vec<ObservedRate>,
}

impl DatedSwap {
    /// `configuration`'s dated swap `config` from the records `resolved` holds, on the
    /// calendars `calendars` resolves.
    fn of(
        configuration: &BondPricingConfig,
        config: &DatedSwapConfig,
        resolved: &ResolvedDatedSwap,
        calendars: &ResolvedCalendars,
    ) -> Result<Self, Failure> {
        let swap_curve = configuration
            .analytics_curves
            .swap_curve
            .as_ref()
            .ok_or_else(|| {
                invalid("a dated swap is projected on the configuration's swap curve")
            })?;
        let terms = resolved
            .terms()
            .map_err(|error| invalid(error.to_string()))?;
        let calendars = SwapCalendarSet::of(&resolved.calendars, calendars)?;
        let index_calendar = calendars.get(&terms.rate_index.calendar_id)?.clone();
        Ok(Self {
            fixed: terms.legs.fixed.clone(),
            floating: terms.legs.floating.clone(),
            rate_index: terms.rate_index.clone(),
            calendars,
            fixings: Arc::new(
                IndexFixings::new(terms.rate_index, index_calendar)
                    .map_err(|error| invalid(error.to_string()))?,
            ),
            terms: helper_terms(
                &config.collateral_agreement,
                term_resets(config, terms.rate_index),
            ),
            discount_curve: configuration
                .analytics_curves
                .discount_curve
                .as_str()
                .to_owned(),
            projection_curve: swap_curve.as_str().into(),
            observed: SwapCache::default(),
            priced: SwapCache::default(),
        })
    }

    /// The swap from `settlement` to `maturity`, discounted on `discount` and projected on
    /// `projection`.
    fn contract(
        &self,
        settlement: Date,
        maturity: Date,
        discount: CurveKey,
        projection: CurveKey,
    ) -> Result<SwapContract, Failure> {
        let instrument = InstrumentDates {
            start: settlement,
            end: maturity,
        };
        let leg = |convention: &LegConvention| {
            convention_swap::leg_terms(
                convention,
                self.calendars.get(&convention.calendar_id)?,
                instrument,
                StubType::ShortFirst,
                &self.terms,
            )
            .map_err(|error| terms_failure(DATED_SWAP, error))
        };
        let fixed = leg(&self.fixed)?;
        let index_calendar = self.calendars.get(&self.rate_index.calendar_id)?;
        let floating = convention_swap::floating_terms(
            leg(&self.floating)?,
            FloatingIndex {
                index: &self.rate_index,
                calendar: index_calendar.pin().clone(),
                projection_curve: projection,
            },
            &self.terms,
            Decimal::ZERO,
        )
        .map_err(|error| terms_failure(DATED_SWAP, error))?;
        let terms = SwapTerms {
            schema_version: 1,
            trade_id: TradeId::new("dated-swap").map_err(|e| invalid(e.to_string()))?,
            version: Version::FIRST,
            currency: self.rate_index.currency,
            side: self.terms.side,
            effective_date: settlement,
            maturity_date: maturity,
            fixed: FixedLegTerms {
                rates: profile(&fixed, Decimal::ZERO),
                leg: fixed,
            },
            floating,
            collateral: CollateralTerms {
                agreement: self.terms.collateral_agreement.clone(),
                currency: self.rate_index.currency,
                discount_curve: discount,
            },
        };
        let (reset, fixing, observation) = match &terms.floating {
            FloatingLegTerms::Term(term) => (
                Some(self.calendars.binding(&term.resets.reset_calendar)?),
                Some(self.calendars.binding(&term.resets.fixing_calendar)?),
                None,
            ),
            FloatingLegTerms::Overnight(overnight) => (
                None,
                None,
                Some(self.calendars.binding(&overnight.observation_calendar)?),
            ),
        };
        let calendars = SwapCalendars {
            fixed: self.calendars.leg(&terms.fixed.leg.calendars)?,
            floating: self.calendars.leg(&terms.floating.leg().calendars)?,
            reset,
            fixing,
            observation,
        };
        terms
            .build(&calendars)
            .map_err(|error| swap_failure(DATED_SWAP, error))
    }

    /// The observations by `valuation_date` of the swap from `settlement` to `maturity`,
    /// each with the rate interval it fixes and its expected publication; later ones are
    /// forecast. Found once for each swap and date: which dates a swap observes does not
    /// depend on its curves, so it is built on the configured ones at any version.
    pub(crate) fn observed_by(
        &self,
        settlement: Date,
        maturity: Date,
        valuation_date: Date,
    ) -> Result<SwapFixings, Failure> {
        let dates = SwapDates {
            settlement,
            maturity,
            valuation_date,
        };
        self.observed.get_or(dates, || {
            let any_version = |id: &str| CurveKey {
                id: id.to_owned(),
                version: "observed".to_owned(),
            };
            let contract = self.contract(
                settlement,
                maturity,
                any_version(&self.discount_curve),
                any_version(&self.projection_curve),
            )?;
            let observed = contract
                .observed_requests(
                    observation_context(&self.terms, valuation_date)?,
                    |index, date| self.fixings.publication(index, date),
                )
                .map_err(|error| swap_failure(DATED_SWAP, error))?;
            Ok(SwapFixings::new(
                self.fixings.clone(),
                self.projection_curve.clone(),
                valuation_date,
                observed,
            ))
        })
    }

    /// The par rate of the swap from `settlement` to `maturity` on `market`, with its fixed
    /// leg's periods, on the fixings [`SwapFixings::rates`] reads.
    pub(crate) fn par_rate(
        &self,
        settlement: Date,
        maturity: Date,
        market: DatedSwapMarket<'_>,
    ) -> Result<PricedDatedSwap, Failure> {
        let discount = curve_key(market.curves, &self.discount_curve, DATED_SWAP)?;
        let projection = curve_key(market.curves, &self.projection_curve, DATED_SWAP)?;
        let rates = self
            .observed_by(settlement, maturity, market.valuation_date)?
            .rates(market.fixings, market.known_at, market.curves, &projection)?;
        let priced_on = PricedOn {
            dates: SwapDates {
                settlement,
                maturity,
                valuation_date: market.valuation_date,
            },
            discount_inputs: market.discount_inputs.to_owned(),
            projection_inputs: market.projection_inputs.to_owned(),
            observed: rates.observed,
        };
        let rate = self.priced.get_or(priced_on, || {
            let contract = self.contract(settlement, maturity, discount, projection)?;
            let fixings =
                FixingSeries::new(rates.observations).map_err(|e| invalid(e.to_string()))?;
            let valuation = price_swap(
                &contract,
                &SwapValuationInputs {
                    curves: market.curves,
                    fixings: &fixings,
                },
                cashflow_context(&self.terms, market.valuation_date, market.known_at),
                |index, date| self.fixings.publication(index, date),
            )
            .map_err(|error| swap_failure(DATED_SWAP, error))?;
            DatedSwapRate::from_valuation(&valuation).map_err(|e| invalid(e.to_string()))
        })?;
        Ok(PricedDatedSwap {
            rate,
            is_fixing_carried: rates.is_fixing_carried,
        })
    }
}

/// `config`'s reset rules for `rate_index`, when it is a term index.
fn term_resets(
    config: &DatedSwapConfig,
    rate_index: &RateIndexDefinition,
) -> Vec<TermResetSettings> {
    config
        .term_resets
        .iter()
        .map(|resets| TermResetSettings {
            rate_index_id: rate_index.rate_index_id.clone(),
            tenor_months: resets.tenor_months,
            rate_period: match resets.rate_period {
                storage::TermRatePeriod::ResetInterval => TermRatePeriod::ResetInterval,
                storage::TermRatePeriod::IndexTenor => TermRatePeriod::IndexTenor,
            },
            reset_adjustment: resets.reset_adjustment,
            fixing_adjustment: resets.fixing_adjustment,
            index_end_of_month: resets.index_end_of_month,
            index_end_adjustment: resets.index_end_adjustment,
        })
        .collect()
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
pub(crate) mod tests {
    use super::*;
    use crate::floating_valuation::tests::{frn, index, reference, sofr};
    use crate::ports::fixing::PublishedFixing;
    use crate::ports::reference_master::{
        BondStub, ConventionDefinition, ConventionSettings, LegRate, MasterDefinition,
        MasterRecord, RatesConvention, ReferencePin,
    };
    use convex_core::contracts::{DecimalRate, ExactDecimal, ReferenceDataId, SchemaVersion};
    use convex_core::daycounts::DayCountConvention;
    use convex_core::types::Frequency;
    use convex_curves::contracts::{build_curve_set, CurveRecipe};
    use serde_json::json;
    use std::str::FromStr;

    const VALUATION: &str = "2026-10-07";
    const SETTLEMENT: &str = "2026-10-08";
    const MATURITY: &str = "2031-06-15";

    fn date(text: &str) -> Date {
        Date::parse(text).unwrap()
    }

    fn at(text: &str) -> UtcTimestamp {
        UtcTimestamp::parse(text).unwrap()
    }

    fn record(definition: MasterDefinition) -> MasterRecord {
        MasterRecord {
            schema_version: SchemaVersion::V2,
            version: Version::FIRST,
            recorded_at: at("2025-01-01T00:00:00Z"),
            definition,
        }
    }

    /// An annual SOFR OIS on the fixture bond's calendar, with the FRN fixtures' index.
    pub(crate) fn resolved_swap() -> ResolvedDatedSwap {
        let rate_index = index(sofr());
        let calendar = reference(frn(), rate_index.clone()).calendar;
        let leg = |rate| LegConvention {
            rate,
            frequency: Frequency::Annual,
            day_count: DayCountConvention::Act360,
            business_day_convention:
                convex_core::calendars::BusinessDayConvention::ModifiedFollowing,
            calendar_id: rate_index.calendar_id.clone(),
            payment_lag_business_days: 2,
            end_of_month: false,
            stub: BondStub::None,
            notional: convex_ports::reference_master::LegNotional::Constant,
        };
        let convention = ConventionDefinition {
            convention_id: ReferenceDataId::new("usd-sofr-ois").unwrap(),
            settings: ConventionSettings::Rates(RatesConvention {
                spot_lag_business_days: 2,
                legs: vec![
                    leg(LegRate::Fixed),
                    leg(LegRate::Floating {
                        rate_index: ReferencePin {
                            id: rate_index.rate_index_id.clone(),
                            version: Version::FIRST,
                        },
                    }),
                ],
            }),
            effective: rate_index.effective,
            provenance: rate_index.provenance.clone(),
        };
        ResolvedDatedSwap {
            convention: record(MasterDefinition::Convention(Box::new(convention))),
            rate_index: record(MasterDefinition::RateIndex(Box::new(rate_index))),
            calendars: vec![calendar],
        }
    }

    /// The fixture configuration on the showcase's curves, naming the dated swap.
    pub(crate) fn configuration() -> BondPricingConfig {
        let mut config: BondPricingConfig = serde_json::from_str(include_str!(
            "../../convex-ports/tests/fixtures/pricing_config.json"
        ))
        .unwrap();
        config.analytics_curves.discount_curve = "D.OIS".into();
        config.analytics_curves.swap_curve = Some("P.SOFR".into());
        config.dated_swap = Some(DatedSwapConfig {
            convention_id: ReferenceDataId::new("usd-sofr-ois").unwrap(),
            collateral_agreement: ReferencePin {
                id: ReferenceDataId::new("usd-csa").unwrap(),
                version: Version::FIRST,
            },
            term_resets: None,
        });
        config
    }

    /// The showcase seed's discount and swap curves, as recipes on `reference_date`.
    pub(crate) fn showcase_curves(reference_date: &str, sofr: f64) -> CurveSet {
        let recipe =
            |value: serde_json::Value| -> CurveRecipe { serde_json::from_value(value).unwrap() };
        let common = |id: &str| {
            json!({
                "key": {"id": id, "version": "1"}, "currency": "USD",
                "reference_date": reference_date, "time_basis": "Act365Fixed",
                "extrapolation": "None", "dependencies": [], "calibration": "Direct",
            })
        };
        let mut discount = common("D.OIS");
        discount.as_object_mut().unwrap().extend(
            json!({
                "role": {"kind": "Discount", "collateral_currency": "USD"},
                "representation": "DiscountFactors", "interpolation": "LogLinear",
                "source": {"Nodes": [
                    {"pillar": {"Tenor": 0}, "quote": {"value": 1.0, "unit": "DiscountFactor"}},
                    {"pillar": {"Tenor": 50}, "quote": {"value": 0.2018965179946554, "unit": "DiscountFactor"}}
                ]}
            })
            .as_object()
            .unwrap()
            .clone(),
        );
        let mut projection = common("P.SOFR");
        projection.as_object_mut().unwrap().extend(
            json!({
                "role": {"kind": "Projection", "index_id": "USD-SOFR"},
                "representation": {"ZeroRates": {"compounding": "Continuous"}},
                "interpolation": "Linear",
                "source": {"Nodes": [
                    {"pillar": {"Tenor": 0}, "quote": {"value": sofr, "unit": "DecimalRate"}},
                    {"pillar": {"Tenor": 50}, "quote": {"value": sofr, "unit": "DecimalRate"}}
                ]}
            })
            .as_object()
            .unwrap()
            .clone(),
        );
        build_curve_set(&[recipe(discount), recipe(projection)], &CurveSet::new())
            .unwrap()
            .curves
    }

    fn swap() -> DatedSwap {
        let configuration = configuration();
        DatedSwap::of(
            &configuration,
            configuration.dated_swap.as_ref().unwrap(),
            &resolved_swap(),
            &ResolvedCalendars::default(),
        )
        .unwrap()
    }

    /// The index's final fixing on `day` at `rate`, published at `published`.
    fn fixing(swap: &DatedSwap, day: &str, rate: &str, published: &str) -> SnapshotFixing {
        let key = swap.fixings.fixing_key(date(day)).unwrap();
        SnapshotFixing {
            fixing: Some(PublishedFixing {
                schema_version: 1,
                key: key.clone(),
                version: Version::FIRST,
                rate: DecimalRate::new(ExactDecimal::new(Decimal::from_str(rate).unwrap())),
                published_at: at(published),
                recorded_at: at(published),
                is_preliminary: false,
                entitled: true,
                evidence_reference: "fictional".into(),
            }),
            key,
        }
    }

    fn priced(
        swap: &DatedSwap,
        known_at: &str,
        fixings: &[SnapshotFixing],
    ) -> Result<PricedDatedSwap, Failure> {
        priced_at(swap, known_at, fixings, 0.037)
    }

    /// The swap priced with SOFR at `sofr` on the showcase curves, whose swap curve's
    /// inputs name the rate and whose key does not.
    fn priced_at(
        swap: &DatedSwap,
        known_at: &str,
        fixings: &[SnapshotFixing],
        sofr: f64,
    ) -> Result<PricedDatedSwap, Failure> {
        swap.par_rate(
            date(SETTLEMENT),
            date(MATURITY),
            DatedSwapMarket {
                curves: &showcase_curves(VALUATION, sofr),
                discount_inputs: "showcase discount",
                projection_inputs: &format!("showcase swap at {sofr}"),
                fixings,
                valuation_date: date(VALUATION),
                known_at: at(known_at),
            },
        )
    }

    #[test]
    fn a_dated_swap_is_priced_on_the_showcase_curves_from_settlement_to_maturity() {
        let swap = swap();
        // The first accrual day looks back two business days, to Tuesday, published
        // Wednesday at 13:00.
        let tuesday = fixing(&swap, "2026-10-06", "0.0365", "2026-10-07T13:00:00Z");
        let priced = priced(&swap, "2026-10-07T15:00:00Z", &[tuesday]).unwrap();
        let rate = priced.rate;
        assert!(!priced.is_fixing_carried);
        assert_eq!(rate.start(), date(SETTLEMENT));
        let ends: Vec<Date> = rate.fixed_periods().iter().map(|p| p.accrual_end).collect();
        // Rolled back from Sunday 15 June with a short first period, each end adjusted.
        assert_eq!(
            ends,
            [
                "2027-06-15",
                "2028-06-15",
                "2029-06-15",
                "2030-06-17",
                "2031-06-16"
            ]
            .map(date)
            .to_vec()
        );
        // SOFR compounds at 3.7% continuous: about 3.82% simple on Act/360.
        assert!(
            (0.0370..0.0385).contains(&rate.par_rate()),
            "par rate {}",
            rate.par_rate()
        );
    }

    #[test]
    fn a_due_fixing_missing_refuses_the_swap() {
        let refused = priced(&swap(), "2026-10-07T15:00:00Z", &[]).err().unwrap();
        assert_eq!(
            refused.code,
            ErrorCode::MissingMarketData,
            "{}",
            refused.message
        );
    }

    #[test]
    fn a_fixing_awaiting_publication_before_the_curve_starts_is_carried() {
        let swap = swap();
        // At noon Tuesday's fixing awaits its 13:00 publication, and its rate starts before
        // the projection curve does: Monday's, published Tuesday, stands in for it.
        let monday = fixing(&swap, "2026-10-05", "0.0361", "2026-10-06T13:00:00Z");
        let priced = priced(&swap, "2026-10-07T12:00:00Z", &[monday]).unwrap();
        assert!(priced.is_fixing_carried);
        let refused = self::priced(&swap, "2026-10-07T12:00:00Z", &[])
            .err()
            .unwrap();
        assert_eq!(refused.code, ErrorCode::MissingMarketData);
        assert!(refused.message.contains("carried"), "{}", refused.message);
    }

    #[test]
    fn a_refit_swap_curve_under_the_same_key_is_priced_again() {
        let swap = swap();
        let tuesday = [fixing(
            &swap,
            "2026-10-06",
            "0.0365",
            "2026-10-07T13:00:00Z",
        )];
        let at_37 = priced_at(&swap, "2026-10-07T15:00:00Z", &tuesday, 0.037).unwrap();
        let at_40 = priced_at(&swap, "2026-10-07T15:00:00Z", &tuesday, 0.040).unwrap();
        assert!(at_40.rate.par_rate() > at_37.rate.par_rate() + 0.002);
    }

    #[test]
    fn a_forecast_date_due_and_missing_later_is_refused_not_served_from_the_cache() {
        let swap = swap();
        let tuesday = [fixing(
            &swap,
            "2026-10-06",
            "0.0365",
            "2026-10-07T13:00:00Z",
        )];
        // Wednesday's fixing awaits its Thursday publication, so it is forecast.
        assert!(priced(&swap, "2026-10-07T15:00:00Z", &tuesday).is_ok());
        // Known on Thursday afternoon, it is due, and no snapshot fixing holds it.
        let refused = priced(&swap, "2026-10-08T14:00:00Z", &tuesday)
            .err()
            .unwrap();
        assert_eq!(
            refused.code,
            ErrorCode::MissingMarketData,
            "{}",
            refused.message
        );
    }

    #[test]
    fn a_published_fixing_equal_to_the_carried_one_is_not_reported_carried() {
        let swap = swap();
        let monday = fixing(&swap, "2026-10-05", "0.0361", "2026-10-06T13:00:00Z");
        let carried = priced(&swap, "2026-10-07T12:00:00Z", std::slice::from_ref(&monday)).unwrap();
        assert!(carried.is_fixing_carried);
        let tuesday = fixing(&swap, "2026-10-06", "0.0361", "2026-10-07T13:00:00Z");
        let published = priced(&swap, "2026-10-07T15:00:00Z", &[monday, tuesday]).unwrap();
        assert!(!published.is_fixing_carried);
        assert_eq!(published.rate.par_rate(), carried.rate.par_rate());
    }
}
