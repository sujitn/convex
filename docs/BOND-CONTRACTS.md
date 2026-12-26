# Bond terms and cash

This document covers `convex::bond_contracts` and `convex::bond_contract`, which
build on the shared core schedule, dated profile, principal and fixing
primitives. One immutable `BondContract` describes a fixed, stepped or
amortizing bond, a plain term or overnight floating bond, and fixed-price
call/put terms.

Its expected cash is kept separate from realized payments and from contingent
option valuation. Nothing here uses a provider, database, broker, server, global
evaluation date or system clock.

```sh
cargo run --locked -p convex --example bond_contracts
cargo run --locked -p convex --example bond_contracts --no-default-features
cargo run --locked -p convex --example bond_contracts --features schemars
cargo test --locked -p convex-bonds --test bond_contracts
cargo test --locked -p convex-analytics --test bond_contracts
```

The example prepares stepped coupon/principal cash, constructs distinct
immutable discount/projection curves, prices fixed and floating cash, and
checks that a missing published fixing fails. "Checked" in this document means
the code validates its input and returns an error instead of guessing. These
contracts have not been independently validated against a vendor system.

## Construction and reconstruction

`BondTerms` is the full economic input, version 1, or 2 for a perpetual, also reexported by
`convex_analytics::dto`. It retains issue versus dated dates, anchored coupon
schedule/stubs/references, independent date rules, calendar identities,
settlement, all four independently dated profiles, term resets or overnight
mechanics, principal prices/allocations, redemption, rounding, negative-coupon
and ex-coupon choices, and complete supported exercise terms.

Serialize `bond.terms()` using Serde. Deserialize `BondTerms`, then call
`terms.build()` or `terms.build_with_calendars(&resources)` to reconstruct a
checked Rust object. Unknown terms/styles/versions fail. Precomputed schedules
and projected cash cannot be deserialized into a checked bond. A Rust/JSON
roundtrip preserves the economics you pass in. It says nothing about host
bindings. The `schemars` feature example shows the feature compiles, not that
generated schemas cover these types.

`build` resolves checked compiled calendar names, including bounded joint
calendars. `build_with_calendars` takes separate payment/accrual,
reset, observation and exercise calendars, without lookup or storage. The
embedding caller must bind these values and identities to exact calendar
versions in its immutable information set. Calendar-name JSON alone does not
carry a dynamic calendar's holiday data/version or establish historical replay.

`FixedRateBond::contract_terms`, `with_profiles` and `with_amortization`,
`FloatingRateNote::contract_terms`, `SinkingFundBond::new` (its `contract()`),
`CallableBond::contract_terms` and
`CallableFloatingRateNote::contract_terms` reach this same composition. The
floating adapter requires explicit index/reset or observation mechanics and
checks for conflicts with its own fixing/overnight fields. An application maps
the Rust index to its internal IndexId; no vendor identifier is inferred.
Older infallible flat-rate/workout helpers keep their compatibility
preconditions; they are not publication-aware valuation.

`BondContract::floating_workouts` resolves complete eligible term/
overnight cash once into private checked `PreparedFloatingWorkout` state.
`exercise` composes the legal path using the reset/profile slices
and observation prefixes, including delayed claims and same-day
scheduled principal reductions. Fixed and floating paths return the canonical
`WorkoutProjection`; the former `FixedWorkoutProjection` name is removed.
See [floating workout quotations](FLOATING-WORKOUTS.md) and
[migration](internal/ROUTE-MIGRATION.md).

## Coupon and principal meaning

Profiles are contiguous half-open `[start,end)` intervals. Coupon, spread,
gearing and notional step independently. Fixed coupons require zero gearing.
Term effective rate is deterministic coupon + gearing × resolved index +
annualized decimal spread. A calculation splits at economic/reset boundaries
and uses each actual coupon's day count/reference periods; it never substitutes
an averaged coupon, index or factor. Cash uses checked Decimal arithmetic.

Original face and initial outstanding principal must agree. Principal is
nonincreasing in this initial bond contract; advances/prepayment models are
unsupported. `outstanding_principal(date, Before/After)` makes same-date
reduction inclusion explicit. After full redemption it is zero; a delayed
payment remains an outstanding entitled receivable in the cash projection.
Profile coverage equals actual accrual coverage. Its independently specified
principal effective boundaries use the payment date rule you pass in; these do
not assert cash was paid.

Coupon principal is explicitly `AccrualProfile`, `BeforeCouponBoundary` or
`AfterCouponBoundary`. Pre/post selection uses the **contractual coupon end**,
not its delayed payment. After the final boundary the latter convention has
zero coupon principal. A profile lacking that contractual boundary fails.

Internal reductions pay at par unless explicitly listed in `principal_prices`.
The final residual uses the explicit 0..10 redemption multiplier. A priced
allocation retires its absolute amount at its own multiplier and returns the
remaining cash as a separate component at par/final residual price. There is no
averaged redemption price. The sinking schedule's percentages are
converted against original face, with dates, totals and prices validated;
delivery, acceleration and optional sinks fail this deterministic cash route.

`BondContract::unpaid_principal(settlement)` is the principal still to be paid to
a buyer: the face the cash flows from that settlement retire. A sink counts as
repaid once it is paid: for one due on a Saturday, the Friday before or the Monday
after, as the bond's business-day convention says. `outstanding_principal` goes by
the contractual date instead, for exercise and lifecycle dates. A sinking-fund
bond's factor is its unpaid principal over its original face, so a price per 100
current face times the factor is the price of the cash the buyer receives.

`BondContract::average_life(settlement)` reads the unpaid principal, not its
cash. Each repayment still to come retires face; that face, times the calendar
days from settlement to its contractual date (not the business day it pays, and
zero days once that date has passed), is summed and divided by 365 times the
unpaid principal. The exact ratio is rounded once, nearest/even, to a
`Decimal`. A sink priced above par retires the same face as one at par, and a
bullet's average life is its time to maturity. Settling before issue, from
maturity, or once the final redemption is paid leaves no principal and is
refused. Calls and puts are not exercised. The fixtures
come from `tests/scripts/average_life_reference.py`, exact rationals worked
from the stated dates and amounts.

`AmortizationSchedule::notional_profile` accepts deterministic entries
without sorting or clipping. Remaining factors you pass in must reconcile within
1e-12 (the old input type stores f64). Pass-through/prepayment is unsupported.
Use Decimal `BondTerms` profiles/prices for full contractual precision; the
older f64 construction helpers cannot recover precision already lost on input.

Cash rounding is explicit and occurs once after coupon/reset segments sum, once
per principal allocation, and once per coupon accrued/rebate. Unrounded Decimal
has finite precision (28 fractional places, 96-bit coefficient). The reference
fixtures retain 50-digit expectations; the Rust reader representation differs
by less than the declared 1e-22 absolute cash comparison bound. Existing
quantitative values/tolerances and solver defaults remain unchanged.

## Fixings and overnight coupons

`fixing_requirements` returns the unpaid reset/observation dates and
requires caller-provided administrator publication instants. Term reset grids
are independent of coupon/payment frequency. Their complete actual intervals
must cover coupon accrual; the forecast receives the actual reset interval,
index and output day count even when the coupon uses only part of that reset.
ICMA term projection quotation needs an independent reference convention and
fails the current default curve policy; coupon ICMA references remain supported.

`project` takes a caller-provided `BondProjectionContext`, immutable `FixingSeries`,
publication callback and explicit `BondProjectionPolicy`. It resolves the
**entire missing published history list before any forecast callback**. Core
resolution uses batches of at most 4,096; an already-due missing fixing cannot
become zero, a current-rate estimate or a forecast. Only `ForecastUntilHeld`
forecasts the valuation date's own fixing when it is due and not held, with a NotHeld
origin. Highest eligible revisions,
publication/known-at cutoff, preliminary/final policy, FutureObservation and
AwaitingPublication origins remain visible. Future projections never rewrite
known coupon amounts or accrued cash.

`RequirePublished` refuses future/permitted unpublished observations.
The `Supplied` policy calls only the permitted pure projection policy; errors propagate.
`project_from_curve` provides an explicit simple-forward policy on a checked
immutable curve. It verifies currency/index/projection role and queries the
actual reset/overnight interval/day count. A discount curve cannot substitute
for an index projection curve. Custom policy source/version lineage belongs in
the embedding input set; the generic callback does not invent curve provenance.

Overnight coupons compound the actual daily index factors, apply the constant
coupon-period gearing, and add simple deterministic coupon/spread cash outside
compounding. The prepared lookback/observation-shift/lockout and weekend/holiday
weights come from shared core. Rate intervals are preserved, including full
weekend projection intervals. Lockout reuses its actual preceding observation
and does not regenerate requirements or rates. No cap/floor is inferred.

Intracoupon principal/gearing changes require an explicit segmented compounding
contract and return Unsupported here. Coupon-boundary changes and independently
dated simple coupon/spread steps are supported. Forecast clipping is not an
option valuation. Caps/floors require their model and are refused by the plain
floating adapter; unknown cap/floor fields are refused by the new strict schema.

Unshifted overnight accrued uses the actual prefix product, including partial
weekend weights, rather than prorating a future full coupon. Shifted partial
accrual requires an explicit `OvernightAccrualCutoff` in prepared weight dates;
there is no universal inverse mapping for nonbusiness settlement. Missing,
unused, duplicate or out-of-range cutoffs fail. Full accrued during payment
lag uses the full actual product. Ex-coupon treatment then subtracts the full
unrounded coupon or returns zero according to the contract.

## Entitlement and valuation

`fixed_projection` and `project` return still-unpaid coupon amounts/origins,
actual accrued, outstanding principal and entitled principal cash. Coupon
entitlement, ex-coupon accrued and principal entitlement are separate. Payment
inclusion is explicitly pre/post payment state. Mature post-payment instruments
return empty cash/requirements, not an assumed realized cash ledger.

`bond_contract::price_fixed` and `price_floating` discount entitled actual cash
with settlement-normalized DF ratios. Required currency/collateral/discount role
must match. The result carries actual cash/fixing origins and the exact discount
curve version. PV is absolute contract-currency cash; clean/dirty/accrued are
**per 100 original face**, not an inferred outstanding-factor quotation.
Negative coupon cash and rates are allowed only under the declared policy.

Supported fixed-price calls/puts retain European dates, strictly ordered
Bermudan dates or inclusive American windows, price per 100 outstanding
principal, protection end, notice offset, exercise date, settlement lag/rule
and accrued-price treatment. Same-right provisions must be sorted and
nonoverlapping; call and put rights can coexist. American windows are not
collapsed to coupon dates. `ExerciseTerms::dates` computes the exercise
consequences without asserting exercise occurred or choosing it optimally.

Cash projections with options are labelled `conditional_on_no_exercise`.
Plain valuation rejects optional terms instead of pricing them as a bullet.
Make-whole/mandatory/change-of-control/death triggers require additional complete
terms/state/model; unknown styles or unsupported existing provisions fail.
[Optional-bond models](OPTIONAL-BONDS.md) provide separate checked
HW1F calibration, fixed-price notice exercise, restricted aligned joint
term-FRN pricing, fractional OAS and resolved/converged factor risk.
Not yet covered: general caps/floors, American, make-whole, triggered and
overnight option models. The supplied contracts are engineering checks, not
independent quantitative or market certification, and model, market and
production sign-off is still pending.

## Perpetuals

A perpetual is `BondTerms` version 2 with `redemption` set to `perpetual`.
A dated bond omits `redemption`, so version 1 documents read and write as
before. A perpetual's schedule ends on its first call. After it, coupon
periods, calls and resets recur on the regular coupon grid for ever:

- `call`: the interval in months between call dates, the price per 100, the
  notice offset, the settlement lag and adjustment, and the accrued treatment;
- `reset` (optional): the benchmark id, the margin over it, the first reset
  (a coupon date on or after the first call), the interval in months and the
  fixing offset on the reset calendar.

`build` refuses a perpetual; `build_perpetual` returns a `PerpetualContract`.
No `BondContract` ends on a first call, so nothing that reads a contract's
schedule end takes it for a maturity. Admission takes 30/360 US or 30E/360 only,
unadjusted accrual and a fixed positive coupon, and refuses a floating coupon,
a step-up, a spread or gearing, amortization, an exercise list, principal
prices, a redemption multiplier other than 1, a back stub and intervals that
are not whole coupon periods. Coupon dates roll by whole months from the first
call, so its day must be one every month has (the 28th at the latest), or month
end with `end_of_month`. The tail below counts each period as 1/f year, so each
regular period must count exactly that under the day count. A 30/360 count
moves February's last day, so a grid that reaches February refuses a month-end
roll (except an annual one under 30/360 US) and, under 30/360 US, a roll on the
28th. Write-down and conversion triggers, coupon cancellation, American and
make-whole calls have no terms here.

`PerpetualContract::dated_through(end, last_call, benchmark_rates, calendars)`
composes the dated bond that pays as the perpetual does through a regular
coupon date after the first call. Its coupon steps at each reset to the
benchmark rate you pass for it plus the margin, and it is callable on each call
date before `end`, through `last_call`. Its par redemption
on `end` is not the perpetual's cash: it composes a call's cash and the
coupons up to `end`.

`convex_analytics::workflow::quote_perpetual_worst` and
`quote_perpetual_price_to_worst` quote every call date after settlement up to
your horizon, and the perpetuity, under a dated 30/360 US or 30E/360 yield
compounded at any frequency (not simple). The calls follow the dated workouts'
paths and notice rules, and the calendars must be bound to the contract's own
calendar identities. The worst is the lowest yield, or
the lowest price. The perpetuity pays every coupon to its tail start on its
payment date, then the coupon in force for ever: with `d` one period's
discount at the yield, the tail is `C·d/(1−d)` at the tail start. The tail
starts at the first regular coupon date on or after the first call that ends
settlement's period, and at the first reset fixed after the valuation date or
later. It is priced and solved only at a yield of at least
`MIN_PERPETUITY_YIELD` (1bp): a lower yield leaves it out of the price to
worst, and a price above its 1bp price has no yield. Reset fixings are read from a
`FixingSeries` as a floating coupon's are, as of the quote's information
date, and a missing published fixing is refused. Every later reset holds the
benchmark level you pass, and the result carries that level, each reset's
origin and the tail. A notice already given forces its call alone. The tail
discounts each coupon one whole period after the one before, on its unadjusted
date. A dated yield would discount it on its payment date, and from a
settlement before the 30th a 30/360 US yield counts a 31st one day later than a
30th; the tail follows neither. The fixtures come from `tests/scripts/perpetual_quote_reference.py`, which sums the
tail term by term in 60-digit `Decimal`.

`quote_perpetual_yield_risk` gives one quoted path's yield risk at a dated yield,
as `quote_workout_yield_risk` does for a dated bond: a call's cash analytically,
or the perpetuity's explicit cash plus its tail differentiated in closed form.
The tail is `T = K·A·u`, `A` the discount to the tail start and `u = d/(1−d)`,
so `T′ = K(A′u + Au′)` and `T″ = K(A″u + 2A′u′ + Au″)`, with `u′ = d′/(1−d)²`
and `u″ = d″/(1−d)² + 2d′²/(1−d)³`; each discount and its derivatives come from
`convex_bonds::pricing::dated_cash::dated_discount`. A call must be one the
quotes price; the perpetuity needs a yield of at least 1bp and no notice already
given.

## Bounds and coverage

Core limits remain: 4,096 schedule/profile entries, ±366-day offsets, ≤150×366
contract days, principal 0..1e18, annualized rate/spread ±10, gearing ±1e6 and
65,536 fixing revisions you pass in. One bond has at most 65,536 reset slices or
overnight observations, and at most 65,536 unique required rates; core history
resolution remains batched at 4,096. Coupon and principal grids retain their
separate core bounds. All arithmetic/curve errors propagate. Bounds are resource
ceilings, not measured latency, allocation or capacity guarantees. Caller
calendar/publication/projection implementations must terminate and stay pure.

Ten independent Decimal(50) fixtures and Rust/analytics tests
cover dated steps, partial/priced redemption, long ICMA/leap references, monthly
anchor drift, joint holiday/ex-coupon entitlement, delayed payment state,
negative cash, eligible term revisions, missing history, overnight products and
exercise reconstruction. A 128-case seeded step campaign checks exact analytic
cash/principal conservation. Research references are the [NY Fed methodology](https://www.newyorkfed.org/markets/reference-rates/additional-information-about-reference-rates)
and [ARRC 2019 FRN convention matrix](https://www.newyorkfed.org/medialibrary/Microsites/arrc/files/2019/ARRC_SOFR_FRN_Conventions_Matrix.pdf),
inspected 2026-10-06. These inform the declared choices. The fixtures use synthetic
inputs and have not been checked against administrator or market conventions.

The v1 C ABI/clients and the server do not acquire these fixing inputs
automatically. Complete generated schemas and Rust-to-host construction and
dispatch parity are not yet done. The server still accepts only its reviewed
fixed/zero scope. No new symbol, provider, storage or execution integration is
introduced. See [library coverage](internal/LIBRARY-COVERAGE.md) and
[assurance](internal/ASSURANCE.md) for the remaining work.

Contextual ACT/ACT ICMA price and same-cash yield inversion are available
over fixed, stepped and amortizing cash and legal workout cash. The checked
owner requires an independently versioned, complete nominal reference mesh,
exact policy/security/quote/calendar pins, payment coverage and signed
face quantities. See [the full contract](ICMA-QUOTATIONS.md).
Contractual accrual, quotation compounding and actual cash dates stay separate.
Street conventions and host bindings are not yet validated.
