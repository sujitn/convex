//! Original complete quantity/risk/coverage guards remain native.
use super::inputs::ResolvedInputs;
use super::*;
use convex_analytics::{quote_risk as q, workflow as w};
use convex_bonds::contracts::BondProjectionContext;
use convex_core::contracts::{ModelMoney, QuoteType, SnapshotId};
use serde::{Deserialize, Serialize};

/// At most this many keys in one `PriceWithQuoteRisk` request.
const MAX_BOND_RISK_KEYS: usize = 16;

/// One bond's prepared cash at its quotation, and what its quote risks share: the
/// position, snapshot and numerical policy.
pub(super) struct BondQuoteRiskInputs<'a> {
    pub(super) cash: &'a w::PreparedBondCash,
    pub(super) projection_context: &'a BondProjectionContext,
    pub(super) projection: Option<&'a CurveKey>,
    pub(super) method: &'a BondMethod,
    pub(super) position: &'a q::RiskPosition,
    pub(super) snapshot_id: &'a SnapshotId,
    pub(super) settings: &'a q::QuoteRiskSettings,
    pub(super) resources: &'a ResolvedInputs<'a>,
}

/// A bond's price at its quotation with its risk to each key: `present_value` in currency
/// at the original face, unscaled by the position; the prices per 100 original face; each
/// risk scaled by the position.
#[derive(Serialize)]
struct BondPriceWithQuoteRisk {
    present_value: ModelMoney,
    clean_per100: f64,
    dirty_per100: f64,
    accrued_per100: f64,
    risks: Vec<q::QuoteSensitivity>,
}

/// What an admitted key moves.
enum KeyMove {
    /// The bond's own raw yield or spread, repricing the prepared cash.
    Quotation,
    /// Floating cash's own discount and projection curves together, at its margin.
    JointZero {
        discount: CurveKey,
        projection: CurveKey,
        decimal_spread: f64,
    },
}

impl BondQuoteRiskInputs<'_> {
    /// The risk to one key.
    pub(super) fn quote_risk(&self, key: &q::QuoteRiskKey) -> LibraryResult<Value> {
        let moved = self.admit(key)?;
        let price = self.price()?;
        value(self.sensitivity(key, &moved, price.present_value)?)
    }

    /// The price at the quotation and the quote risk to each key, in order; every key is
    /// admitted before anything is priced.
    pub(super) fn price_with_quote_risk(&self, keys: &[q::QuoteRiskKey]) -> LibraryResult<Value> {
        if keys.is_empty() || keys.len() > MAX_BOND_RISK_KEYS {
            return Err(LibraryError::invalid(
                "keys",
                "one to sixteen quote risk keys required",
            ));
        }
        let mut seen = std::collections::HashSet::new();
        if keys.iter().any(|key| !seen.insert(key)) {
            return Err(LibraryError::invalid("keys", "duplicate quote risk key"));
        }
        let moves = keys
            .iter()
            .map(|key| self.admit(key))
            .collect::<LibraryResult<Vec<_>>>()?;
        let price = self.price()?;
        let risks = keys
            .iter()
            .zip(&moves)
            .map(|(key, moved)| self.sensitivity(key, moved, price.present_value))
            .collect::<LibraryResult<Vec<_>>>()?;
        value(BondPriceWithQuoteRisk {
            present_value: price.present_value,
            clean_per100: price.clean_per100,
            dirty_per100: price.dirty_per100,
            accrued_per100: price.accrued_per100,
            risks,
        })
    }

    /// The price at the quotation, once the position holds the cash's currency and
    /// original face.
    fn price(&self) -> LibraryResult<w::BondValue> {
        w::ValuationInputs::Bond {
            cash: self.cash,
            method: native_method(self.method),
            market: self.resources.market(),
        }
        .validate_position(self.position)?;
        super::products::price_bond(self.cash, self.method, self.resources)
    }

    /// A raw decimal key in the bond's currency with curves frozen: the quotation's own
    /// yield or Z/DM, or, at a discount margin, the joint zero rate of the floating cash's
    /// own discount and projection curve revisions.
    fn admit(&self, key: &q::QuoteRiskKey) -> LibraryResult<KeyMove> {
        let definition = key.definition();
        let factor = definition.factor.definition();
        if factor.currency != self.cash.currency()
            || !matches!(definition.coordinate, q::RiskCoordinate::Raw { .. })
            || definition.response != q::RiskResponse::FrozenCurves
            || definition.native_unit != QuoteUnit::DecimalRate
        {
            return Err(LibraryError::invalid(
                "bond quote risk",
                "actual raw decimal yield/Z-or-frozen-DM or joint zero factor and native currency required",
            ));
        }
        if factor.quote_type != QuoteType::JointZeroRate {
            let quote = match self.method {
                BondMethod::Yield { .. } => QuoteType::Yield,
                BondMethod::DiscountSpread { .. } => QuoteType::ZSpread,
            };
            if factor.quote_type != quote {
                return Err(LibraryError::invalid(
                    "bond quote risk",
                    "the quotation's own yield or Z/DM factor required",
                ));
            }
            return Ok(KeyMove::Quotation);
        }
        let BondMethod::DiscountSpread {
            curve,
            role: BondReferenceRole::Collateral {},
            decimal_spread,
        } = self.method
        else {
            return Err(LibraryError::invalid(
                "joint zero risk",
                "a discount margin over the collateral curve required",
            ));
        };
        let (discount, projection) = q::joint_curve_keys(key)?;
        // Checked here too, since cash whose coupons are all fixed never projects.
        let is_index_projection = match (
            self.cash.contract().terms().coupon.index_id(),
            self.resources.curves.get(&projection),
        ) {
            (Some(index), Ok(curve)) => matches!(
                &curve.recipe().role,
                CurveRole::Projection { index_id } if index_id == index.as_str()
            ),
            _ => false,
        };
        if discount != *curve || self.projection != Some(&projection) || !is_index_projection {
            return Err(LibraryError::invalid(
                "joint zero risk",
                "floating cash's own discount and index projection curve revisions required",
            ));
        }
        Ok(KeyMove::JointZero {
            discount,
            projection,
            decimal_spread: *decimal_spread,
        })
    }

    /// The risk to an admitted key about the price `base` at the quotation. A joint zero
    /// move projects the coupons not yet fixed again from the moved projection curve,
    /// holding published fixings, and prices at the unchanged margin over the moved
    /// discount curve.
    fn sensitivity(
        &self,
        key: &q::QuoteRiskKey,
        moved: &KeyMove,
        base: ModelMoney,
    ) -> LibraryResult<q::QuoteSensitivity> {
        self.central_difference(key, base, |delta| match moved {
            KeyMove::Quotation => {
                let method = match self.method {
                    BondMethod::Yield {
                        decimal_rate,
                        convention,
                    } => BondMethod::Yield {
                        decimal_rate: decimal_rate + delta,
                        convention: *convention,
                    },
                    BondMethod::DiscountSpread {
                        curve,
                        role,
                        decimal_spread,
                    } => BondMethod::DiscountSpread {
                        curve: curve.clone(),
                        role: role.clone(),
                        decimal_spread: decimal_spread + delta,
                    },
                };
                Ok(super::products::price_bond(self.cash, &method, self.resources)?.present_value)
            }
            KeyMove::JointZero {
                discount,
                projection,
                decimal_spread,
            } => {
                let read = self.resources.curves.closure_of([discount, projection])?;
                let curves = q::joint_zero_curves(&read, key, delta)?;
                Ok(w::ValuationInputs::FloatingBond {
                    contract: self.cash.contract(),
                    context: self.projection_context,
                    discount: discount.clone(),
                    projection: Some(projection.clone()),
                    discount_margin: *decimal_spread,
                    market: w::SuppliedMarket {
                        curves: &curves,
                        ..self.resources.market()
                    },
                }
                .monetary_value()?)
            }
        })
    }

    /// The central difference of `price` about `base`, checked against the half step; a
    /// failed price keeps its own error.
    fn central_difference(
        &self,
        key: &q::QuoteRiskKey,
        base: ModelMoney,
        mut price: impl FnMut(f64) -> LibraryResult<ModelMoney>,
    ) -> LibraryResult<q::QuoteSensitivity> {
        let mut failure = None;
        let result = q::reference_quote_sensitivity(
            key.clone(),
            self.position.clone(),
            self.snapshot_id.clone(),
            self.settings.clone(),
            |delta| {
                if delta == 0.0 {
                    return Ok(base);
                }
                price(delta).map_err(|e| {
                    let reason = e.to_string();
                    failure = Some(e);
                    q::QuoteRiskError::Invalid {
                        field: "original bond price".into(),
                        reason,
                    }
                })
            },
        );
        if let Some(error) = failure {
            return Err(error);
        }
        Ok(result?)
    }
}

/// The analytics method a library quotation names.
fn native_method(method: &BondMethod) -> w::BondPriceMethod {
    match method {
        BondMethod::Yield {
            decimal_rate,
            convention,
        } => w::BondPriceMethod::Yield {
            decimal_rate: *decimal_rate,
            convention: *convention,
        },
        BondMethod::DiscountSpread {
            curve,
            role,
            decimal_spread,
        } => w::BondPriceMethod::DiscountSpread {
            curve: curve.clone(),
            role: role.native(),
            decimal_spread: *decimal_spread,
        },
    }
}

/// Full product data for original graph revaluation. Model-specific optional
/// and bond futures use their original dedicated risk APIs.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum RiskProductInput {
    /// Entire original physical delivery basket, independent cash model and work.
    BondFuture {
        /// Complete original member terms, cash quotes, funding and CTD criterion.
        input: Box<BondFutureInput>,
        /// Exact original stamped collateral discount model for ALL members.
        discount: StampedCurve,
        /// Explicit full-member reservation, separate from graph/factor ceilings.
        policy: convex_analytics::futures::BondFuturesGraphPolicy,
    },
    /// Original full optional terms, model, state and separate native risk policies.
    OptionalBond {
        /// Complete original checked preparation; forecasts remain stochastic.
        input: Box<OptionalInput>,
        /// Original exact security revision, including OAS scope.
        instrument: convex_credit::ReferencePin,
        /// Frozen original fractional OAS.
        oas_decimal: f64,
        /// Explicit rate/model derivative admission; no price-only substitution.
        policies: q::OptionalRiskPolicies,
    },
    /// Fixed/stepped/amortizing or floating complete native cash price.
    Bond {
        /// Full original contract and calendar revisions.
        bond: Box<BondInput>,
        /// Original fixing/settlement/entitlement state.
        context: convex_bonds::contracts::BondProjectionContext,
        /// Original explicit projection role.
        projection: Option<CurveKey>,
        /// Original yield/reference representation.
        method: BondMethod,
    },
    /// Original full IRS/OIS trade.
    Swap {
        /// Complete original dated/reset/collateral economics.
        terms: Box<convex_rates::SwapTerms>,
        /// Frozen actual eligible history and payment ownership.
        context: convex_rates::CashflowContext,
    },
    /// Original full single-name CDS trade.
    Cds {
        /// Actual full law/entity/recovery/curve/dates.
        terms: Box<convex_credit::CdsTerms>,
        /// Actual surviving/initial payment state.
        context: convex_credit::CdsPricingContext,
    },
    /// Actual full rate futures and clearing/history/source economics.
    RateFuture {
        /// Full original inputs, no tenor proxy.
        input: Box<RateFutureInput>,
    },
}
pub(super) fn with_product<T>(
    product: &RiskProductInput,
    r: &ResolvedInputs<'_>,
    f: impl FnOnce(&w::ValuationInputs<'_>) -> LibraryResult<T>,
) -> LibraryResult<T> {
    match product {
        RiskProductInput::BondFuture { input, .. } => {
            super::products::with_bond_future(input, r, |inputs| {
                f(&w::ValuationInputs::BondFuture(inputs))
            })
        }
        RiskProductInput::OptionalBond {
            input, oas_decimal, ..
        } => {
            let prepared = super::products::prepare_optional(input, r)?;
            f(&w::ValuationInputs::OptionalBond {
                prepared: &prepared,
                oas_decimal: *oas_decimal,
            })
        }
        RiskProductInput::Bond {
            bond,
            context,
            projection,
            method,
        } => {
            let contract = r.bond(bond)?;
            match &contract.terms().coupon {
                convex_bonds::contracts::BondCoupon::Fixed => {
                    let cash =
                        super::products::prepare_bond(bond, context, projection.as_ref(), r)?;
                    f(&w::ValuationInputs::Bond {
                        cash: &cash,
                        method: native_method(method),
                        market: r.market(),
                    })
                }
                _ => {
                    let BondMethod::DiscountSpread {
                        curve,
                        role,
                        decimal_spread,
                    } = method
                    else {
                        return Err(LibraryError {
                            code: LibraryErrorCode::NotApplicable,
                            message: "floating cash has no contractual fixed-cash yield".into(),
                            details: Value::Null,
                        });
                    };
                    if !matches!(role, BondReferenceRole::Collateral {}) {
                        return Err(LibraryError::invalid(
                            "floating discount role",
                            "native floating workflow requires collateral",
                        ));
                    }
                    f(&w::ValuationInputs::FloatingBond {
                        contract: &contract,
                        context,
                        discount: curve.clone(),
                        projection: projection.clone(),
                        discount_margin: *decimal_spread,
                        market: r.market(),
                    })
                }
            }
        }
        RiskProductInput::Swap { terms, context } => {
            let contract = terms.as_ref().clone().build(&r.swap_calendars(terms)?)?;
            f(&w::ValuationInputs::Swap {
                contract: &contract,
                context: *context,
                market: r.market(),
            })
        }
        RiskProductInput::Cds { terms, context } => {
            let contract = terms.as_ref().clone().build(&r.credit_calendars(terms)?)?;
            f(&w::ValuationInputs::Cds {
                contract: &contract,
                context,
                curves: &r.curves,
            })
        }
        RiskProductInput::RateFuture { input } => {
            let history = convex_analytics::futures::FuturesFixings::new(
                r.fixing_observations().to_vec(),
                input.fixing_selection,
            )?;
            let inputs = super::products::rate_future(input, r, &history)?;
            f(&w::ValuationInputs::RateFuture {
                inputs: &inputs,
                publications: &r.publications,
            })
        }
    }
}
pub(super) fn graph_risk(
    product: &RiskProductInput,
    graph: &q::PreparedQuoteRiskGraph<'_>,
    key: q::QuoteRiskKey,
    position: q::RiskPosition,
    snapshot_id: SnapshotId,
    settings: q::QuoteRiskSettings,
    r: &ResolvedInputs<'_>,
) -> LibraryResult<Value> {
    let original = r.with_curves(graph.baseline().curves.clone());
    if let RiskProductInput::BondFuture {
        input,
        discount,
        policy,
    } = product
    {
        return super::products::with_bond_future(input, &original, |inputs| {
            value(convex_analytics::futures::bond_futures_graph_risk(
                inputs,
                discount.native(&original)?,
                graph,
                &convex_analytics::futures::BondFuturesGraphRequest {
                    key,
                    position,
                    snapshot_id,
                    settings,
                    policy: *policy,
                },
            )?)
        });
    }
    if let RiskProductInput::OptionalBond {
        input,
        instrument,
        oas_decimal,
        policies,
    } = product
    {
        let prepared = super::products::prepare_optional(input, &original)?;
        q::admit_optional_graph(&prepared, graph)?;
        w::validate_optional_oas_key(&key, instrument)?;
        return value(q::optional_factor_sensitivity(
            &prepared,
            key,
            position,
            snapshot_id,
            settings,
            *oas_decimal,
            *policies,
        )?);
    }
    with_product(product, &original, |p| {
        value(w::curve_quote_risk(
            p,
            graph,
            key,
            position,
            snapshot_id,
            settings,
        )?)
    })
}
/// Original product and exact bucket scope; accepted sensitivities are computed
/// here from the supplied graph, never read from cached caller-created records.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct BucketReconciliationInput {
    /// Full original product and quotation state.
    pub product: RiskProductInput,
    /// Every intended original single-quote or informative grid-node key.
    pub buckets: Vec<q::QuoteRiskKey>,
    /// Actual simultaneous quote/node move; scope is explicit in the key.
    pub parallel: q::QuoteRiskKey,
    /// Signed native quantity/reference basis, scaled once.
    pub position: q::RiskPosition,
    /// Exact caller-supplied immutable snapshot.
    pub snapshot_id: SnapshotId,
    /// Original central and half-step numerical policy, identical for all keys.
    pub settings: q::QuoteRiskSettings,
    /// Declared monetary additivity tolerance, separate from bump stability.
    pub tolerance: q::RiskTolerance,
}
pub(super) fn graph_buckets(
    input: &BucketReconciliationInput,
    graph: &q::PreparedQuoteRiskGraph<'_>,
    r: &ResolvedInputs<'_>,
) -> LibraryResult<Value> {
    if input.buckets.is_empty() || input.buckets.len() > 128 {
        return Err(LibraryError::invalid(
            "buckets",
            "1..128 original coordinates required",
        ));
    }
    let mut seen = std::collections::HashSet::new();
    if input.buckets.iter().any(|key| !seen.insert(key)) {
        return Err(LibraryError::invalid(
            "buckets",
            "duplicate original factor key",
        ));
    }
    input.tolerance.validate()?;
    let quotes = match input.parallel.definition().coordinate {
        q::RiskCoordinate::ParallelQuotes { .. } => true,
        q::RiskCoordinate::Zero { node: None, .. }
        | q::RiskCoordinate::Basis { node: None, .. }
        | q::RiskCoordinate::Hazard { node: None, .. } => false,
        _ => {
            return Err(LibraryError::invalid(
                "parallel",
                "explicit simultaneous quote/node scope required",
            ))
        }
    };
    let original = r.with_curves(graph.baseline().curves.clone());
    with_product(&input.product, &original, |product| {
        let sensitivity = |key: &q::QuoteRiskKey| {
            w::curve_quote_risk(
                product,
                graph,
                key.clone(),
                input.position.clone(),
                input.snapshot_id.clone(),
                input.settings.clone(),
            )
        };
        let parallel = sensitivity(&input.parallel)?;
        let buckets = input
            .buckets
            .iter()
            .map(sensitivity)
            .collect::<Result<Vec<_>, _>>()?;
        let reconciliation = if quotes {
            q::reconcile_quote_buckets(&buckets, &parallel, input.tolerance)?
        } else {
            q::reconcile_curve_node_buckets(graph, &buckets, &parallel, input.tolerance)?
        };
        Ok(
            serde_json::json!({"buckets":buckets,"parallel":parallel,"reconciliation":reconciliation}),
        )
    })
}
pub(super) fn graph_price(
    product: &RiskProductInput,
    baseline: &q::QuoteGraphScenario,
    r: &ResolvedInputs<'_>,
) -> LibraryResult<Value> {
    let original = r.with_curves(baseline.curves.clone());
    with_product(product, &original, |p| value(w::price(p)?))
}
pub(super) fn graph_scenario(
    product: &RiskProductInput,
    baseline: &q::QuoteGraphScenario,
    shocked: &q::QuoteGraphScenario,
    position: q::RiskPosition,
    snapshot_id: SnapshotId,
    r: &ResolvedInputs<'_>,
) -> LibraryResult<Value> {
    let original = r.with_curves(baseline.curves.clone());
    with_product(product, &original, |p| {
        value(w::revalue_curves(
            p,
            &shocked.curves,
            position,
            snapshot_id,
        )?)
    })
}
/// Complete expected portfolio/FX manifest; missing risk and unknown gross
/// remain visible and cannot become successful empty/zero aggregates.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct AggregateInput {
    /// Every expected trade, factor outcome and gross exposure.
    pub trades: Vec<convex_portfolio::signed_risk::TradeSignedRisk>,
    /// Actual immutable common snapshot.
    pub snapshot_id: SnapshotId,
    /// Explicit entity scope; this calculation confers no authorization.
    pub scope: convex_portfolio::signed_risk::RiskEntityScope,
    /// Actual reporting currency.
    pub reporting_currency: Currency,
    /// Original same-snapshot reporting FX source/revision pins.
    pub fx: Vec<convex_portfolio::signed_risk::RiskFxPin>,
}
pub(super) fn aggregate(input: &AggregateInput) -> LibraryResult<Value> {
    value(
        convex_portfolio::signed_risk::aggregate_signed_quote_risk(
            &input.trades,
            input.snapshot_id.clone(),
            input.scope.clone(),
            input.reporting_currency,
            &input.fx,
        )
        .map_err(|e| LibraryError {
            code: LibraryErrorCode::InvalidInput,
            message: e.to_string(),
            details: Value::Null,
        })?,
    )
}
