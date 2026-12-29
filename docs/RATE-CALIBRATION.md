# Mixed rate calibration

This document covers `convex::rate_calibration::build_rate_curve_set`. From dated
deposit, FRA, rate-futures, IRS, OIS and tenor-basis instruments that you pass
in, it builds an immutable OIS discount curve and independent index-projection
curves. From FX forwards and cross-currency basis swaps it builds a discount curve
of one currency's cash under another currency's collateral
([below](#cross-currency-curves)). It reuses the existing product pricers and bounded numerical kernels.
No provider, database, broker, runtime, registry or wall clock enters the
calculation.

[Product-price parametric fitting](PRODUCT-PARAMETRIC-CALIBRATION.md) adds an
NS/Svensson mode to the same helper code, with exact parameters, residuals in
source order, quote-risk rebuilding and calibration replay.

`convex::rate_calibration::reprice_rate_helpers` is a separate diagnostic. It
reprices a recipe on curves you pass in, without fitting or changing them. It
reuses the same input validation, history preflight, product valuations and
horizon guards, and returns residuals in the quote's own unit, the full product
valuations and `within_tolerance`. An off-market diagnostic is not an accepted
calibration. The shared request is documented in [the library API](LIBRARY-API.md).

Run the offline standalone consumer from the repository root:

```sh
cargo run --locked -p convex --example rate_calibration
cargo run --locked -p convex --example rate_calibration --no-default-features
cargo run --locked -p convex --example rate_calibration --features schemars
python3 tests/scripts/rate_calibration_reference.py check
cargo test --locked -p convex-analytics --test rate_calibration
```

The example reads synthetic contracts, calendars, histories and quotes from
[mixed-rates.json](../tests/fixtures/curves/mixed-rates.json), checks the
independent reference parameters and prints every residual and the helper
valuation count. The fixtures are synthetic, not live market observations.

## Inputs

Each `RateCurveRecipe` keeps its `CurveRecipe`, the ordered helper identities,
the parameter dates, the product terms, the `MarketQuote` and a positive
absolute tolerance in the quote's own unit. `RateCurveBuildInput` supplies one
matching `RateHelperResources` per helper, in the same order. Terms deserialize
strictly; deserializing alone does not validate a product.

| Helper | Economics and quote |
|---|---|
| Deposit | Business value/maturity dates, pinned calendar and context-free date day count; simple annualized rate in decimal, percent or basis points. |
| FRA | Separate index fixing, value start/end, explicit start/end settlement and eligible publication-aware fixing; annualized simple rate in its original rate unit. |
| Rate future | Full `FuturesContract` with its actual observation/value window, the projection curve and a convexity; native `FuturePrice100MinusRate` price points. |
| IRS/OIS | Full `SwapTerms`, actual independent schedules, dated notional/spread/gearing profiles, fixing policies and exact discount/index mappings; original uniform par-fixed rate. |
| Tenor basis | Full `BasisSwapTerms`, independent floating schedules/projection indices and external collateral discount; original uniform absolute spread on an explicitly named paid or received leg. |

Deposit/FRA day counts are ACT/360, ACT/365F, ACT/ACT ISDA, 30/360 US or 30E/360.
Contextual ICMA money-market quotes need a reference-period model and fail. FRA
settlement is the declared value start or end; fitting the rate does not invent
a cash settlement price. A FRA that has already fixed can reprice from history
but cannot identify a new curve parameter by itself.

Swap and basis helpers require unrounded Allow-negative cash and a uniform
quoted fixed-rate or named spread profile. Other notional, spread and gearing
steps stay intact. The profile and the quote must agree exactly, in decimal-rate
or native floating-point units. Decimal strings are converted to floating point
with correct rounding for this check; unit scaling adds no financial tolerance.
A materially different embedded quote fails. Inverse quotes are distinct from
parallel shifts of all existing spread steps.

Rate futures keep arithmetic or compounded overnight holiday weights, partly
fixed windows and the separation of single-term fixing and value dates. A
helper's `convexity` is the futures rate less the forward, a decimal rate, so it
is positive where the futures rate is the higher, as in QuantLib:
`forward rate = (100 - price) / 100 - convexity`. It applies once, to the whole
quote, while any of the window's rates is projected. It is required, and may be
zero. The contract states no adjustment of its own (`not_admitted`), so the
curve has one source for it. A contract that does is refused: its field has the
opposite sign, and only [a valued position](FUTURES-VALUATION.md) reads it. `LastRate::of`
gives a window's last observation and where its rate ends, before any curve is built.

A future reads its rates as a swap does: from the build's own history, each at
its latest eligible revision. It reads the calendar its contract names by ID, at
the one revision supplied: with two, the build is refused. Clearing rules and
source stamps are a position's, not inputs here. Its pillar is where its last
projected rate ends, which is a day or more after a window that ends on a holiday
or at a weekend.

A future's rates lie within ±100%, and so do the forwards it reads from the
fitted curve. A solver's trial may pass that limit: over five years of quarterly
contracts, the ends of a -8% to 15% bracket put forwards near ±250%. As for every
helper, no daily rate may pass ±1,000%, even in a trial. Quarterly contracts reach
that on the same bracket some 17 years out or later, and monthly ones after five.

## Basis pricing

`convex::rates::basis::BasisSwapTerms::build` and `price_basis_swap` are pure
public APIs for constructing and pricing a two-floating-leg swap. Paid cash/PV is
negative and received cash/PV positive; negative coupons keep their economic sign.
Results include the terms, signed expected cash/accrued/PV, every rate origin,
the projection/discount queries and the recipes used. No principal is exchanged;
[cross-currency swaps](#cross-currency-curves) are priced separately.

The implementation reuses the `SwapContract` floating-leg caches and the
`price_swap` engine through a private zero fixed-coupon adapter on that leg's
coverage. That fixed leg exists only for validation; it is absent from basis
inputs and reported results and contributes no nonzero cash. Reset, overnight,
profile, accrued and history calculations have one implementation.

For positive remaining unrounded spread exposure, `BasisParQuotes` provides
uniform replacement spreads on either leg and additive shifts to each leg's
existing steps, with separate positive spread annuities. These are linear spread
inverses, with spread outside overnight compounding. Rounded, clipped or expired
cash has an explicit unavailable inverse. Both histories are preflighted before
either leg forecasts; fully paid trades return zero with no invented inverse.

## Cross-currency curves

EUR cash under USD collateral is discounted on a EUR curve whose role is
`Discount { collateral_currency: USD }`. Such a curve is fitted from FX forwards and
cross-currency basis swaps alone, and they fit no other curve. Its recipe has no
overnight projection: no index projects on it. The engine builds these helpers from
[curve definitions](CURVE-DEFINITIONS.md#curves-under-another-currencys-collateral).

| Helper | Economics and quote |
|---|---|
| FX forward | `FxForwardTerms`: the pair, the spot and delivery dates, a points scale (a power of ten up to 10⁸) and each currency's discount curve under the one collateral. Quoted in `FxForwardPoints`. |
| Cross-currency basis swap | `CrossCurrencyBasisSwapTerms`: a floating leg in each currency, each on its own index, projection and discount curve, under one collateral currency, which is one leg's. Quoted as a uniform spread on the named leg, in a rate unit. |

The recipe's `fx_spot` is the spot every FX forward runs from: one per curve, of
the forwards' pair, positive and finite. A recipe with FX forwards needs it, and a
recipe without them refuses it. Each helper must map onto the curve:

- the side in the curve's currency discounts on the fitted curve, and the
  collateral currency's side on a supplied or earlier-fitted curve;
- neither index projects on the fitted curve;
- a swap is under the curve's collateral, starts after the valuation date, and
  resets the notional, if at all, only on the collateral currency's leg.

`convex::rates::cross_currency` prices both products:

- `price_fx_forward`: `F = S · [P_base(T)/P_base(spot)] / [P_quote(T)/P_quote(spot)]`
  and points `(F − S) × scale`, on two discount curves under one collateral.
- `price_cross_currency_basis_swap` values each leg at its start date `s`, per unit
  of starting notional, as `Σ w_k (P(b_k) − P(a_k) + coupon_k · P(p_k)) / P(s)`. Here
  `a_k` and `b_k` are the accrual dates and `p_k` the payment date. Principal is
  exchanged on the start date and the adjusted maturity date; interest keeps its
  payment lag. A constant leg has `w_k = 1`. A resetting leg has
  `w_k = [P_other(a_k)/P_own(a_k)] / [P_other(s)/P_own(s)]`, its notional at the FX
  forward of each roll date, and exchanges each change on that date. The par basis on
  a leg is the spread that values the swap at nothing: the other leg's value less
  its own without its spread, over its spread annuity. The spread shift is the
  amount to add to the leg's present spread: the two legs' difference, signed for
  the leg, over its annuity. A swap may start on the valuation date, the day its
  notionals are exchanged. Rounded cash and a swap that started earlier are refused.

QuantLib 1.40's cross-currency helpers lag the final principal exchange by the
coupons' payment lag. The library does not, so the two differ by up to 0.5 bp on
the reference curves. With no lag they agree.

Quote risk bumps a basis quote as `BasisSwapSpread`. FX forward points have no
quote type, and a bump to them is refused.

## Curve graph and history

Discount and projection identities are separate, versioned `CurveKey` values.
Projection role, index and currency must agree with the product. Basis fitting
calibrates exactly one independently projected leg against the other leg's
external projection curve and the external collateral discount curve. Same-index
or single-curve substitution fails.

Discount OIS fitting declares an `OvernightProjectionBinding`: a separately
named, versioned zero-basis overnight view of that discount curve. It is a model
assumption; it must be used and must match the named overnight index. Nothing is
inferred from the currency or index name.

Declared external dependencies must equal the union of all curve versions the
helpers use. Missing versions, unused declarations, duplicate identities and
cycles fail. Immutable curves you pass in cannot be replaced, even by another
version of the same identity. The full topology is checked before solving any
curve; output order is deterministic, with dependencies before their users and
views.

Pass a `RateCalibrationContext` with an economic timestamp, a matching UTC
valuation date, a known-at cutoff, an unpublished/final fixing policy and
payment-date entitlement. Administrator publication times are frozen once per
unique index and observation date across the whole graph, at most 32,768 of them.
The library answers each from a supplied decision or from the index's supplied
publication rule. All due histories
across all products are resolved before any trial forecast. Every missing due
observation is kept in the typed missing list. Future projections cannot
overwrite an eligible known rate. Every helper, futures included, reads the
latest eligible revision. No calendar or fixing source is invented.

A due rate that is not held can be stood in for by an earlier date's: supply an
observation of the date with the earlier rate and the status
`Carried { from }`, the date that rate was published for. It is read as a known
rate, a swap's evidence keeps its status, and a future's summary counts its days
as carried. Whether a rate may be carried is the caller's decision. A curve built from its
definition [carries by its own rule](CURVE-DEFINITIONS.md#rates-carried-to-the-curves-start).

`observed_fixings` lists the fixings a graph's helpers observe by the valuation date, each once
with its publication time, before any is held. A caller reads those from its own store, then
builds. Under `ForecastUntilHeld` the valuation date's own observation is projected until its
fixing is supplied; see [cash-flow primitives](CASHFLOW-PRIMITIVES.md).

Parameter dates and helper pillars are explicit. Every projected quotation end
and fitted-curve payment date must fit that helper's pillar; delayed payments
and index-tenor dates can exceed contractual maturity. Enabling extrapolation
does not excuse an insufficient pillar. The curve horizon, representation,
interpolation and query postconditions still apply.

## Supported numerical combinations

| Mode | Representation/interpolation | Validation and diagnostics |
|---|---|---|
| Piecewise | Dated ACT/declared-time continuous zeros; Linear | One helper per positive parameter date; explicit finite closed zero bracket and bounded Brent iterations. Duplicate pillars fail. Origin zero ties to the first parameter. |
| Global | Same continuous-zero grid; Linear or CubicSpline | Caller-provided starts, closed zero bounds, positive quote scales and weights; shared bounded least squares, measured Jacobian rank/conditioning, objective and per-quote thresholds. |

Zero brackets lie within [-10,10] annualized decimal units. `RetainAllGlobal`
keeps every overlapping quote, weight, residual and threshold. It never drops a
helper or chooses a preferred source. These cases fail, with no partial result:

- inconsistent quotes;
- unidentifiable parameters;
- bad controls;
- exhausted work;
- unsuccessful convergence.

Global fitting solves each curve after its exact dependencies; simultaneous
cyclic equations are not supported. Other representations, interpolation
combinations and unsupported product conventions fail explicitly.

Scales express one decimal rate in the quote's own units: the example uses
decimal 1, percent 100, basis points 10,000 and futures price points 100.
Weights and scales are paired with the quotes before deterministic identity
ordering. Scaling an objective cannot waive a quote's tolerance.
`FitNumericalControls` applies to the global kernel; piecewise uses its own
bootstrap controls. Each successful curve is finally repriced with every full
instrument, without collapsing schedules or substituting raw forwards.

`RateCurveBuildOutput` keeps the immutable `CurveSet`, the build order, the
recipes, the final helper valuations, `QuoteRepricing`, the frozen publication
requirements and the measured numerical work. A future's valuation is a summary:
its quote, its price on the curve, the convexity in it, the days on published,
carried and projected rates, and where its last projected rate ends.
`price_rate_future` gives each day. Piecewise returns each root result;
global returns the shared `FitDiagnostics`.

## Rebuilding changed quotes

Use `RateCalibrationHelper::with_quote` to replace a quote and the uniform
fixed-rate or quoted-leg spread profile together. Other dates, schedules,
economic steps and known history stay intact. Ingestion owns the new immutable
curve revisions and must update all dependent term mappings and aliases
consistently. No source or version is minted automatically.

Call `build_rate_curve_set` again with the whole affected graph and only its
unchanged external dependencies. Keeping an old graph as a dependency does not
allow replacing its identities. Publish the new graph through the application
snapshot/activation layer; on error the caller's last-good set is untouched.
Rebuilt quote risk and raw forward sensitivity are different operations; this API
does not label a partly-fixed future's raw risk as calibrated market-quote PV01.

## Bounds and verification

One atomic graph has at most 128 helpers and 128 parameters in total, 256 curves
including supplied curves and views, 32,768 unique frozen observations and 16,384
helper valuations including trial and final repricing. The product
schedule/profile/reset/history bounds, shared solver/SVD ceilings and curve
horizons remain enforced. Publication callbacks must terminate and return checked
data without panicking. These resource ceilings are not latency guarantees.

The independent Python builder uses only the standard library, Decimal precision
60 and manual dated discount, simple reset, weighted overnight, profile and cash
sums. Two nonflat scenarios (positive and negative rates) supply six calibrated
curves and eighteen helpers, plus separately derived arithmetic and single-term
futures variants. Seasoned OIS, holiday weights, published revisions, delayed
payments, amortizing/geared IRS and 3M–6M basis cash are compared at bounds
declared before the Rust numerics ran: zero 1e-9 absolute + 1e-10 relative, cash
1e-4 currency absolute + 1e-11 relative, rate 1e-12 and futures price 1e-10. The
basis-point and percent residual bounds correspond to the same rate precision.
The fixture values and bounds are never generated from a fitted Rust result.

`tests/scripts/futures_curve_reference.py` fits 15 curves to three-month and
one-month SOFR futures in Decimal precision 60, alone, beside each other and with
overnight swaps: a front contract part published, rates carried over a weekend, a
holiday or a late publication, windows that start or end on a holiday, and five
years of quarterly contracts. QuantLib 1.40 bootstraps the same curves, except
past a window that ends on a holiday or at a weekend, whose node it puts at the
window's end. Fitted node by node or by least squares, the library's zero rates
agree with the script's to 1e-10, a millionth of a basis point.

`tests/scripts/cross_currency_reference.py` values 18 cross-currency swaps and 12
FX forwards on EUR/USD and USD/JPY curves in Decimal precision 60. The cases cover
constant and resetting legs, the basis on either leg, an index on and off its
discount curve, payment lags of 0 and 2 across a holiday, and a forward with a
holiday on one currency's next day. Its holidays and dates match QuantLib 1.40's
calendars and schedules. Valued by hand on QuantLib's legs and curves, the same form
agrees to 1e-12 in basis and 1e-9 in points. CI rechecks the pack without QuantLib.
The library agrees with it to 1e-12 in par basis and 1e-8 in points. A EUR and a
JPY curve fitted from quotes priced on known curves recover those curves' zeros to
1e-9.

For design, we read the [ORE tenor-basis implementation](https://github.com/OpenSourceRisk/Engine/blob/master/QuantExt/qle/instruments/tenorbasisswap.cpp),
[ORE yield-curve configuration](https://github.com/OpenSourceRisk/Engine/blob/master/OREData/ored/configuration/yieldcurveconfig.hpp)
and [QuantLib 1.40 dated rate helpers](https://github.com/lballabio/QuantLib/blob/v1.40/ql/termstructures/yield/ratehelpers.cpp).
Independent leg projection, spread inverses, an explicit duplicate policy and
exact dated dependency handling came from that reading. The ORE links point at
the master branch, which can change, and no ORE comparison was run.

## Related work and gaps

Not yet covered: government/issuer/repo/bond basis, canonical portfolio and
quote risk aggregation, stochastic convexity, full convention packs,
lifecycle/P&L, strict host construction and schema dispatch, and independent
validation against a vendor system. Existing legacy helper routes keep their
earlier behavior; this document covers only the route above. Library,
production and latency certification are still open.

Product graph capture, comparison of fitted output, solver and helper
diagnostics, and quote-risk replay are documented in
[the calibration replay contract](CALIBRATION-SNAPSHOT-REPLAY.md). The Rust
calculations stay neutral to providers, storage, MQ and clocks. Existing numerical
controls are unchanged.

Exponential UFR/speed fitting over exact immutable analytic bases, required
one-sided joined forwards, quote-risk and calibration replay are covered by
[the UFR product contract](PRODUCT-UFR-CALIBRATION.md). Helpers recipes and
mixed-unit parameters and diagnostics are kept. No sampled objective,
regulatory procedure or unsupported base is substituted.
