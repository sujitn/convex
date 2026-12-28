//! What a pricing configuration's two swaps share, the dated swap ([`crate::dated_swap`])
//! and the cross-currency basis swap ([`crate::cross_currency_basis`]): the calendars their
//! legs bind, the terms no rates convention holds, how their indices' fixings are read, and
//! the values they keep for each swap priced.
#![forbid(unsafe_code)]
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use convex::rates::{
    CalendarBinding, CashflowContext, FixingPolicy, FloatingLegTerms, LegCalendarPins,
    LegCalendars, LegTerms, ProjectionRequest, ReferencePin, SwapError, SwapSide,
};
use convex_core::cashflows::{
    CashRounding, CashflowError, NegativeCouponPolicy, PaymentDateEntitlement,
};
use convex_core::contracts::{ErrorCode, ExactDecimal, ReferenceDataId, UtcTimestamp};
use convex_core::fixings::{
    FixingContext, FixingObservation, FixingRequirement, UnpublishedFixingPolicy,
};
use convex_core::Date;
use convex_curves::contracts::{CurveKey, CurveSet};
use convex_ports::fixing::FixingKey;
use convex_ports::level_pricing::{ResolvedCrossCurrencyBasis, ResolvedDatedSwap};
use convex_ports::reference_master::{self, MasterRecord};
use convex_ports::snapshot::SnapshotFixing;
use convex_ports::storage::BondPricingConfig;
use rust_decimal::Decimal;

use crate::calendars::{ResolvedCalendar, ResolvedCalendars};
use crate::convention_swap::{
    self, FloatingIndex, SwapHelperTerms, SwapTermsError, TermResetSettings,
};
use crate::cross_currency_basis::{CrossCurrencyBases, CrossCurrencyBasis};
use crate::dated_swap::{DatedSwap, DatedSwaps};
use crate::index_fixings::{is_awaiting_publication, FixingCarry, IndexFixings};
use crate::optional_valuation::{failure, Failure};

pub(crate) fn invalid(reason: impl Into<String>) -> Failure {
    failure(ErrorCode::InvalidInput, reason)
}

/// Why `swap`'s terms cannot be taken from its convention.
pub(crate) fn terms_failure(swap: &str, error: SwapTermsError) -> Failure {
    match error {
        SwapTermsError::Invalid(reason) => failure(ErrorCode::UnsupportedConvention, reason),
        SwapTermsError::Unsupported { kind, reason } => failure(
            ErrorCode::UnsupportedConvention,
            format!("{swap}: {kind}: {reason}"),
        ),
        SwapTermsError::Swap(error) => swap_failure(swap, error),
    }
}

/// The library's refusal of `swap`: a fixing due and missing is missing market data.
pub(crate) fn swap_failure(swap: &str, error: SwapError) -> Failure {
    let code = match &error {
        SwapError::Cashflow(CashflowError::MissingFixings(_)) => ErrorCode::MissingMarketData,
        SwapError::Unsupported { .. } => ErrorCode::UnsupportedConvention,
        _ => ErrorCode::InvalidInput,
    };
    failure(code, format!("{swap}: {error}"))
}

/// The key of curve `curve_id` in `curves`, which `swap` is priced on.
pub(crate) fn curve_key(
    curves: &CurveSet,
    curve_id: &str,
    swap: &str,
) -> Result<CurveKey, Failure> {
    curves
        .keys()
        .find(|key| key.id == curve_id)
        .cloned()
        .ok_or_else(|| {
            invalid(format!(
                "{swap} is priced on curve {curve_id}, which has no recipe here"
            ))
        })
}

/// The calendars a swap's legs and indices name, each once.
pub(crate) struct SwapCalendarSet(Vec<Arc<ResolvedCalendar>>);

impl SwapCalendarSet {
    /// `records`, each resolved by `calendars`.
    pub(crate) fn of(
        records: &[MasterRecord],
        calendars: &ResolvedCalendars,
    ) -> Result<Self, Failure> {
        records
            .iter()
            .map(|record| calendars.of(record).map_err(invalid))
            .collect::<Result<_, _>>()
            .map(Self)
    }

    pub(crate) fn get(
        &self,
        calendar_id: &ReferenceDataId,
    ) -> Result<&Arc<ResolvedCalendar>, Failure> {
        self.0
            .iter()
            .find(|calendar| &calendar.pin().id == calendar_id)
            .ok_or_else(|| invalid(format!("the swap holds no calendar {calendar_id}")))
    }

    /// The calendar `pin` names, bound to its own pin.
    pub(crate) fn binding(&self, pin: &ReferencePin) -> Result<CalendarBinding<'_>, Failure> {
        let calendar = self.get(&pin.id)?;
        Ok(CalendarBinding {
            pin: calendar.pin(),
            calendar: calendar.as_ref(),
        })
    }

    /// A leg's accrual and payment calendars, bound.
    pub(crate) fn leg(&self, pins: &LegCalendarPins) -> Result<LegCalendars<'_>, Failure> {
        Ok(LegCalendars {
            accrual: self.binding(&pins.accrual)?,
            payment: self.binding(&pins.payment)?,
        })
    }
}

/// Which fixings a configured swap reads: final ones only, an observation awaiting
/// publication forecast. Its legs and the context it is valued in hold the same policy.
const FIXING_POLICY: FixingPolicy = FixingPolicy {
    unpublished: UnpublishedFixingPolicy::Forecast,
    final_only: true,
};

/// The terms no rates convention holds, as a configured swap fixes them: notional 100,
/// unrounded cash and negative coupons allowed, as a par quote needs, with the given
/// `collateral_agreement` and `term_resets`.
pub(crate) fn helper_terms(
    collateral_agreement: &reference_master::ReferencePin,
    term_resets: Vec<TermResetSettings>,
) -> SwapHelperTerms {
    SwapHelperTerms {
        notional: ExactDecimal::new(Decimal::ONE_HUNDRED),
        side: SwapSide::PayFixed,
        rounding: CashRounding::Unrounded,
        negative_coupons: NegativeCouponPolicy::Allow,
        collateral_agreement: ReferencePin {
            id: collateral_agreement.id.clone(),
            version: collateral_agreement.version,
        },
        term_resets,
    }
}

/// A configured swap's floating leg over `leg`, its coupon terms, on `index` at no spread.
pub(crate) fn floating_terms(
    leg: LegTerms,
    index: FloatingIndex<'_>,
    terms: &SwapHelperTerms,
) -> Result<FloatingLegTerms, SwapTermsError> {
    convention_swap::floating_terms(leg, index, &terms.term_resets, FIXING_POLICY, Decimal::ZERO)
}

/// The context a configured swap is valued in on `valuation_date` at `known_at`.
pub(crate) fn cashflow_context(valuation_date: Date, known_at: UtcTimestamp) -> CashflowContext {
    CashflowContext {
        fixings: FixingContext {
            valuation_date,
            known_at,
            unpublished: FIXING_POLICY.unpublished,
            final_only: FIXING_POLICY.final_only,
        },
        on_payment: PaymentDateEntitlement::Include,
    }
}

/// The context a configured swap finds its observations by `valuation_date` in. The cutoff
/// decides no observation's date or publication, so the date's midnight stands for any.
pub(crate) fn observation_context(valuation_date: Date) -> Result<CashflowContext, Failure> {
    let midnight = valuation_date
        .as_naive_date()
        .and_hms_opt(0, 0, 0)
        .map(|at| at.and_utc())
        .and_then(|at| UtcTimestamp::from_datetime(at).ok())
        .ok_or_else(|| invalid("the valuation date is outside the timestamp range"))?;
    Ok(cashflow_context(valuation_date, midnight))
}

/// The configured swap built last, kept with the configuration and the records it was built
/// from.
pub(crate) struct LastBuilt<C, R, S>(Mutex<Option<BuiltFrom<C, R, S>>>);

struct BuiltFrom<C, R, S> {
    config: C,
    resolved: Arc<R>,
    swap: Arc<S>,
}

impl<C, R, S> Default for LastBuilt<C, R, S> {
    fn default() -> Self {
        Self(Mutex::default())
    }
}

impl<C: Clone + PartialEq, R: Eq, S> LastBuilt<C, R, S> {
    /// The swap held when it was built from `config` and `resolved` and `is_on_curves`
    /// accepts it, else `build`'s, kept in its place.
    pub(crate) fn get_or(
        &self,
        config: &C,
        resolved: &Arc<R>,
        is_on_curves: impl FnOnce(&S) -> bool,
        build: impl FnOnce() -> Result<S, Failure>,
    ) -> Result<Arc<S>, Failure> {
        let mut held = self
            .0
            .lock()
            .map_err(|_| invalid("a configured swap cache failed"))?;
        if let Some(built) = held.as_ref().filter(|built| {
            &built.config == config && &built.resolved == resolved && is_on_curves(&built.swap)
        }) {
            return Ok(built.swap.clone());
        }
        let swap = Arc::new(build()?);
        *held = Some(BuiltFrom {
            config: config.clone(),
            resolved: resolved.clone(),
            swap: swap.clone(),
        });
        Ok(swap)
    }
}

/// One swap's dates, and the date it is valued on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct SwapDates {
    pub settlement: Date,
    pub maturity: Date,
    pub valuation_date: Date,
}

/// The most values a [`SwapCache`] keeps; it starts again when full.
const MAX_CACHED_SWAPS: usize = 4096;

/// Values kept for the swaps they are of, each computed once.
pub(crate) struct SwapCache<K, V>(Mutex<HashMap<K, V>>);

impl<K, V> Default for SwapCache<K, V> {
    fn default() -> Self {
        Self(Mutex::default())
    }
}

impl<K: Eq + std::hash::Hash, V: Clone> SwapCache<K, V> {
    /// The value held under `key`, else `value` computed and kept. A poisoned lock only
    /// loses what it held; each value is computed again.
    pub(crate) fn get_or(
        &self,
        key: K,
        value: impl FnOnce() -> Result<V, Failure>,
    ) -> Result<V, Failure> {
        let held = self.0.lock().ok().and_then(|held| held.get(&key).cloned());
        if let Some(held) = held {
            return Ok(held);
        }
        let value = value()?;
        if let Ok(mut held) = self.0.lock() {
            if held.len() >= MAX_CACHED_SWAPS {
                held.clear();
            }
            held.insert(key, value.clone());
        }
        Ok(value)
    }
}

/// A configuration, and the records its swaps resolved to at a cutoff.
#[derive(Clone, Copy)]
pub(crate) struct ResolvedSwaps<'a> {
    pub configuration: &'a BondPricingConfig,
    pub dated_swap: Option<&'a Arc<ResolvedDatedSwap>>,
    pub cross_currency_basis: Option<&'a Arc<ResolvedCrossCurrencyBasis>>,
}

/// Which of the configuration's swaps are read.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct SwapReads {
    pub dated_swap: bool,
    pub cross_currency_basis: bool,
}

impl SwapReads {
    /// Every swap the configuration names.
    pub(crate) const ALL: Self = Self {
        dated_swap: true,
        cross_currency_basis: true,
    };
}

/// A configuration's swaps, each built once for the records its snapshots resolve, with what
/// each caches.
#[derive(Default)]
pub(crate) struct ConfiguredSwaps {
    pub dated_swaps: DatedSwaps,
    pub cross_currency_bases: CrossCurrencyBases,
}

impl ConfiguredSwaps {
    /// Those of `resolved` that `reads` names, on the calendars `calendars` resolves. One the
    /// configuration does not name, or that cannot be built, is left out: its valuation
    /// reports why.
    pub(crate) fn built(
        &self,
        resolved: ResolvedSwaps<'_>,
        reads: SwapReads,
        calendars: &ResolvedCalendars,
    ) -> BuiltSwaps {
        let configuration = resolved.configuration;
        let dated_swap = || {
            let resolved = resolved.dated_swap;
            self.dated_swaps.of(configuration, resolved, calendars).ok()
        };
        let cross_currency_basis = || {
            let resolved = resolved.cross_currency_basis;
            self.cross_currency_bases
                .of(configuration, resolved, calendars)
                .ok()
        };
        BuiltSwaps {
            dated_swap: reads.dated_swap.then(dated_swap).flatten(),
            cross_currency_basis: reads
                .cross_currency_basis
                .then(cross_currency_basis)
                .flatten(),
        }
    }
}

/// A configuration's swaps as built, those a valuation reads.
#[derive(Clone, Default)]
pub(crate) struct BuiltSwaps {
    dated_swap: Option<Arc<DatedSwap>>,
    cross_currency_basis: Option<Arc<CrossCurrencyBasis>>,
}

impl BuiltSwaps {
    /// Whether `other` holds the same built swaps.
    pub(crate) fn is_same(&self, other: &Self) -> bool {
        fn address<T>(swap: &Option<Arc<T>>) -> Option<*const T> {
            swap.as_ref().map(Arc::as_ptr)
        }
        address(&self.dated_swap) == address(&other.dated_swap)
            && address(&self.cross_currency_basis) == address(&other.cross_currency_basis)
    }

    /// Each index's observations by `valuation_date` in each swap from `settlement` to
    /// `maturity`; a swap that cannot be built to it adds none.
    pub(crate) fn observed_by(
        &self,
        settlement: Date,
        maturity: Date,
        valuation_date: Date,
    ) -> Vec<SwapFixings> {
        let mut observed = Vec::new();
        if let Some(swap) = &self.dated_swap {
            observed.extend(swap.observed_by(settlement, maturity, valuation_date).ok());
        }
        if let Some(basis) = &self.cross_currency_basis {
            if let Ok(fixings) = basis.observed_by(settlement, maturity, valuation_date) {
                observed.extend([fixings.bond, fixings.funding]);
            }
        }
        observed
    }
}

/// One index's observations by one valuation date in one swap: what a plain bullet's
/// spread over that swap reads the index's fixings by on each of that date's snapshots.
#[derive(Clone)]
pub(crate) struct SwapFixings {
    index: Arc<IndexFixings>,
    /// The curve that projects the index.
    projection_curve: Arc<str>,
    valuation_date: Date,
    requirements: Arc<[FixingRequirement]>,
    /// The start of the rate each requirement fixes, in turn.
    rate_starts: Arc<[Date]>,
}

impl SwapFixings {
    /// The observations `observed` by `valuation_date` of `index`, which the curve
    /// `projection_curve` projects.
    pub(crate) fn new(
        index: Arc<IndexFixings>,
        projection_curve: Arc<str>,
        valuation_date: Date,
        observed: Vec<ProjectionRequest>,
    ) -> Self {
        let (requirements, rate_starts): (Vec<_>, Vec<_>) = observed
            .into_iter()
            .map(|request| (request.requirement, request.rate_start))
            .unzip();
        Self {
            index,
            projection_curve,
            valuation_date,
            requirements: requirements.into(),
            rate_starts: rate_starts.into(),
        }
    }

    /// The curve that projects the index.
    pub(crate) fn projection_curve(&self) -> &str {
        &self.projection_curve
    }

    /// Whether `other`, of the same configured swaps and valuation date, reads what this
    /// does: the same index's requirements, each from the same rate start, which is all
    /// [`Self::due_fixings`] and [`Self::carry`] read.
    pub(crate) fn is_observed_alike(&self, other: &Self) -> bool {
        self.projection_curve == other.projection_curve
            && self.requirements == other.requirements
            && self.rate_starts == other.rate_starts
    }

    /// The fixings due by `known_at`: each one published by then, which a valuation at
    /// `known_at` reads ([`IndexFixings::due`]).
    pub(crate) fn due_fixings(&self, known_at: UtcTimestamp) -> Result<Vec<FixingKey>, Failure> {
        self.index.due(&self.requirements, known_at)
    }

    /// The carry of a snapshot at `known_at` over a projection curve starting on
    /// `projection_start`, if any: for each observation awaiting publication whose rate
    /// starts before the curve does.
    pub(crate) fn carry(
        &self,
        known_at: UtcTimestamp,
        projection_start: Option<Date>,
    ) -> Result<Option<FixingCarry>, Failure> {
        let Some(projection_start) = projection_start else {
            return Ok(None);
        };
        let awaiting = self
            .requirements
            .iter()
            .zip(self.rate_starts.iter())
            .filter(|(requirement, rate_start)| {
                is_awaiting_publication(requirement, self.valuation_date, known_at)
                    && **rate_start < projection_start
            })
            .map(|(requirement, _)| requirement.clone())
            .collect();
        self.index.carry(awaiting, known_at)
    }

    /// The fixings a valuation on a snapshot at `known_at` holding `fixings` reads, with
    /// `carry` its carry over them, as a floating rate note's are read.
    pub(crate) fn read_fixings(
        &self,
        known_at: UtcTimestamp,
        carry: Option<&FixingCarry>,
        fixings: &[SnapshotFixing],
    ) -> Vec<FixingKey> {
        self.index
            .read(&self.requirements, known_at, carry, fixings)
    }

    /// The rates a valuation at `known_at` takes from `fixings` on `curves`, which hold the
    /// index's projection. Each final fixing of the index is read, and the one its carry
    /// stands in with. A fixing it reads that the holder is not entitled to refuses it: a
    /// swap's fixings are followed, not judged, so no valuation's quality marks one.
    pub(crate) fn rates(
        &self,
        fixings: &[SnapshotFixing],
        known_at: UtcTimestamp,
        curves: &CurveSet,
        projection: &CurveKey,
    ) -> Result<ObservedRates, Failure> {
        let projection_start = curves
            .get(projection)
            .map_err(|e| invalid(e.to_string()))?
            .recipe()
            .reference_date;
        let carry = self.carry(known_at, Some(projection_start))?;
        let unentitled = || {
            fixings
                .iter()
                .filter_map(|selected| selected.fixing.as_ref())
                .filter(|f| !f.entitled)
        };
        // Rare: only then is what the swap reads worked out.
        if unentitled().next().is_some() {
            let read = self.read_fixings(known_at, carry.as_ref(), fixings);
            if let Some(denied) = unentitled().find(|f| read.contains(&f.key)) {
                return Err(failure(
                    ErrorCode::EntitlementDenied,
                    format!(
                        "the index's fixing of {} is not entitled",
                        denied.key.observation_date.date()
                    ),
                ));
            }
        }
        let (observations, is_fixing_carried) =
            self.index.observations(fixings, carry.as_ref(), known_at)?;
        let observed = self
            .requirements
            .iter()
            .map(|requirement| {
                let date = requirement.observation_date;
                ObservedRate {
                    date,
                    rate: observations
                        .iter()
                        .find(|o| o.observation_date == date)
                        .map(|o| o.rate),
                    is_due: requirement.expected_publication <= known_at,
                }
            })
            .collect();
        Ok(ObservedRates {
            observations,
            observed,
            is_fixing_carried,
        })
    }
}

/// The rates one valuation takes for a swap's observations of one index.
pub(crate) struct ObservedRates {
    /// The library's fixings of the index, a carried one's stand-ins among them.
    pub observations: Vec<FixingObservation>,
    /// How each date observed by the valuation date is valued.
    pub observed: Vec<ObservedRate>,
    /// Whether an observation awaiting publication was valued on the fixing a
    /// [`FixingCarry`] carries.
    pub is_fixing_carried: bool,
}

/// How one observed date is valued: on the rate published or carried for it, if any, else
/// forecast while it awaits publication and refused once it is due.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct ObservedRate {
    date: Date,
    rate: Option<Decimal>,
    is_due: bool,
}
