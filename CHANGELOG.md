# Changelog

Versions before 1.0 can break the API in any minor release. Each entry lists
the changes that matter when you upgrade.

## Unreleased

### Excel add-in

- **Live cells recompute only what a change reaches.** One RTD server
  (`Convex.Rtd`) now backs every live cell. When a bond or curve is rebuilt
  or released, only the live cells whose request names it recompute, and a
  cell updates only when its number changed. The old layer recomputed every
  live cell on any change.
- **Breaking, with no compatibility layer:**
  - `CX.PRICE.LIVE`, `CX.RISK.LIVE`, `CX.SPREAD.LIVE` and `CX.YAS.LIVE`
    return one number. `grid` and `krd` give `#VALUE!` and name the static
    function to use.
  - `CX.RISK.LIVE` drops the key-rate tenors argument and defaults to
    `mod_dur`. `CX.YAS.LIVE` adds a `field` argument (default `ytm`).
  - `CX.PRICE` no longer has a `z_spread` field (it returned `#N/A` for most
    marks); use `CX.SPREAD`. Its grid drops the Z row.
  - The "LIVE poll (ms)" setting is gone. Settings shows Excel's RTD
    throttle instead and can set 250 ms on request.
- Excel-DNA 1.9.0 (was 1.7.0), still on .NET Framework 4.7.2, 64-bit only.
- `CX.DIAG()` reports live topics, recomputes, pushes and the last drain
  time.
- **Live cells from a Convex server.** `CX.LIVE(identifier, measure,
  [field])` follows the server's published result for an instrument over one
  WebSocket per Excel process, and updates when the server publishes.
  - Fields: `value`, `quality`, `status`, `revision`, `calculated_at`,
    `snapshot_id`, `configuration_version`.
  - On disconnect values stay with quality `Stale`, and the add-in
    reconnects and resubscribes by itself.
  - A CUSIP or ISIN is looked up through `POST /api/v1/reference/resolve`;
    any other identifier is the server's instrument id.
  - `#N/A` with a `CX.LASTERROR` reason when there is nothing to show,
    including `FORBIDDEN`, `RESULT_TOO_LARGE` and the 256-instrument session
    limit.
- `CX.LIVE.GRID` (cached measures of a followed instrument), `CX.SNAP` (one
  read) and `CX.STATUS` (connection, user, runtime, last message, counts,
  calculation mode).
- Sign-in: single sign-on (OIDC authorization code with PKCE over a loopback
  redirect, renewed at 80% of the token's lifetime without a gap in values),
  a pasted token for development, or none for a local development server.
  Ribbon **Server** group: connection status, Sign in, Sign out and the
  server settings (`%APPDATA%\Convex\server.json`; tokens are never saved).
- **Book limits in cells.** `CX.LIMIT(book, limit, [field])` shows a limit
  of a book on the server: `status` by default (`within`, `warning`,
  `unknown` or `breach`), or `value`, `utilisation`, `lower`, `upper`,
  `warning_fraction`, `member`, `measure`, `reason`, `previous`,
  `evaluated_at`, `record_id`, `quality`, `book_version` or
  `limit_set_version`.
  - Books follow on the same connection. Each book is read once followed and
    after a reconnect, then changes as the server records a status change.
    The server records a limit only when its status changes, so `value` and
    `utilisation` are as of `evaluated_at`.
  - On disconnect limits stay with quality `Stale`. One connection follows
    at most 64 books. `#N/A` with a `CX.LASTERROR` reason when there is
    nothing to show (no limit set, no such limit, `FORBIDDEN`, no limit
    monitor).
  - `CX.STATUS("books")` counts the books followed.
- **Pre-trade limit check.** Ribbon **Limit Check** checks proposed trades
  (signed quantities by instrument id, CUSIP or ISIN, entered or read from
  the selection) against a book's limits through
  `POST /api/v1/books/{book_id}/limits/check`, and shows each limit now and
  after the trades. It stores nothing. **Stamp CX.LIMIT** writes live limit
  cells for the book.
- **The release package loads.** The zip now holds the packed
  `Convex.Excel64.xll` and `convex_ffi.dll`. It used to hold the unpacked
  loader without two DLLs that loader needs. Excel refuses a downloaded add-in,
  so unblock the files first (see the zip's `README.txt`).
- The add-in carries the workspace version: `CX.DIAG()` and **About** show it
  (`CX.DIAG()` showed 1.0.0.0). Microsoft 365 Apps, 64-bit, is the stated
  minimum, not Excel 2016.
- **A log file and connection history.** The add-in writes
  `%LOCALAPPDATA%\Convex\Excel\logs\convex-excel.log` (10 MB, five files) with
  its start, Excel's exit and every connection event, with tokens removed. The
  ribbon **Error Log** gains a **Connection** tab with the last 500 events.
- `CX.DIAG()` adds the server link: connection, session, instruments, books,
  topics, frames received, frame-to-topic latency (p50 and p99, before Excel's
  throttle), the age of the last message, and the log file. Existing rows keep
  their positions.
- **New Bond** and **New Curve** no longer hang or crash Excel. **Build** and
  **Build + paste handle** asked Excel for the calling cell, which is valid only
  during a cell calculation.
- Form labels no longer wrap and clip at higher display scales: each label
  column now fits its widest label.
- **An installer.** Each release adds a per-user MSI that needs no administrator
  rights, installs under `%LOCALAPPDATA%\Convex\Excel\<version>\` and registers
  the add-in with Excel. It upgrades in place, refuses a downgrade, and refuses
  to run while Excel is open. It is not code-signed yet. See
  [Deploying the Excel add-in](docs/EXCEL-DEPLOYMENT.md).
- **An update check.** Once a day the add-in reads where GitHub's
  `releases/latest` redirects to. When a newer version is out, **Update**
  appears in the ribbon's Help group and opens the release page. It never
  downloads anything. Settings, the MSI property `UPDATECHECK=0` or the policy
  value `HKCU\Software\Policies\Convex\Excel\UpdateCheck=0` turn it off, and
  the feed can point at an internal mirror. `CX.DIAG()` gains an "Update check"
  row at the end.
- **A bond with a `face` other than 100 is priced correctly, and `CX.YAS` takes it.** See
  convex-ffi.

### Web apps

- **The Curves screen** (`/desk/curves`): the curves Live results are priced on, each
  instrument with its source's value, any override, and the zero rate and three-month forward at
  its pillar, beside charts of both and the discount factor. An override is tried on the curve,
  proposed, approved and ended there, and the screen shows what the approval moved by bond, book
  and limit. See `desk/README.md`.
- **Convex Terminal's `US.SIFMA` calendar opens the Friday before a Saturday Veterans Day,** such
  as 10 November 2028, as the library's now does.
- **The desk calculator and pricing sheet take the yield-yield asset swap method.** The
  sheet labels it `ASW yy`, and the calculator shows `dated_swap_rate_mid` as a yield.
- **They take the cross-currency yield-yield method too.** The sheet labels it
  `xccy ASW yy`, and the calculator shows `xccy_funding_leg_basis_mid` in basis points.
- **Five admin screens: Calendars, Overrides, Sets, Approvals and History.**
  - **Calendars:** each calendar's rules, coverage and holidays for a chosen year, its open
    proposals, and "Revise calendar".
  - **Overrides:** one set's overrides in force and its open proposals.
  - **Sets:** one business date of one set, with its state, sign-off and values counted by
    observable kind, quality and source. Each curve group shows whether it is in force, and
    builds its curves on demand; a busy server's 429 says to retry.
  - **Approvals:** every open calendar, override and policy proposal the token may read. A
    kind the token may not read shows its refusal and hides nothing else.
  - **History:** one resource's versions, and the difference between any two. Numbers compare
    as written, and a calendar's holidays as dates added and removed.

  Each proposal is approved or withdrawn through its own kind's route.
- **The Reference screen revises a calendar through `PUT /api/v1/reference/calendars`,**
  which commits it or proposes it under the calendar's rule. It replaces "Edit as
  transaction" for a calendar, which the transaction route refuses under a two-subject policy.
- **The Sets screen orders each tally by code unit,** as the MCP server's set summary does; one
  fixture checks both.
- **`api-client`:** a call may send `PUT`, and its reply carries the HTTP status. Listed
  masters carry their `key`, and there are types for a resource's versions and a calendar's
  year.

- **The desk calculator and pricing sheet take the proceeds asset swap method.** The sheet
  labels it `ASW proc`, beside `ASW` for par.
- **The desk app takes the par asset swap method,** and says when a mark awaits a second
  trader. The admin reference screen lists market data sets.
- **The admin reference screen lists observables and source bindings,** and the pricing
  rules and benchmark sets it had left out. A market data key labels its observable, and
  the key with its source labels a binding.
- **The book screen's duration column is "Duration"** (was "Mod dur"), and a duration
  limit reads "Duration": the book's DV01 times 10,000 over its net value, which counts
  its floating rate notes.
- **A callable on its workouts, a perpetual and a floating rate note explain on the book
  screen.** The first two split on their yield to worst; a floater's spread part is its
  discount margin's move by its CS01, with no rates part. Hover names the margin, and a
  P&L all residual for want of a level now says so in words that fit every kind.
- **The book screen explains the P&L since the close.** Each position's P&L is split into
  carry, rates, spread, convexity and a residual, and the Total row shows the book's. Hover
  a part for its exact amount and what it is: the spread that moved, carry that is the
  cash alone, or why a P&L is all residual. A face added or removed since the close shows
  its value at the dirty price now, in no total. An amount that rounds to zero shows as
  `0`, not `-0`, and is coloured neither way.
- **The pricing sheet shows a Treasury's DV01 as a decimal.** Its unit is per 100 like a
  price, so a row quoted in 32nds showed it in 32nds too; only the price is now.
- **The admin runtime panel** shows how many configured instruments are valued.
- **The book screen** (`/desk/books`): each followed book's market value, DV01, CS01,
  duration, P&L since its close and limit statuses from the `book` topic. The selected book
  shows each limit with its measure, bounds, value, use and, when unknown, why; its
  key-rate DV01; its P&L by position, read again at most every 2 seconds while its
  summaries arrive; and a button that takes a close. The books followed are chosen as on
  the RFQ blotter, and the blotter's check now words each limit the same way.
- **The RFQ blotter** (`/desk/rfqs`): each request for quote on the followed books with
  a countdown on the server's clock, the auto level and price, and the check; `S` sends
  the auto price on the tick in the desk's favour, `A` a typed price, `P` passes, and
  Enter shows what the price and the check were made from. A mid or unpriced request is
  never sent on one key. After a reconnection it reads again each request it held open
  that the new subscription does not name.
- **Calls queue.** The apps' session keeps at most 4 calls in flight, the rest in order,
  so a page's burst of reads stays inside the server's concurrent requests for one
  subject (8 by default), past which it answers 429.
- **The desk app, `desk/`:** the pricing sheet (every bond with a pricing rule, repriced
  from the stream, Treasuries in 32nds, tick colours, each row's state as the server
  judged it, and keyboard nudges of a desk level) and the bond calculator. A bond the
  desk does not mark shows the level, or price, its Live result was priced from, a
  benchmark spread included.
- **One npm workspace at the repository root** over `api-client/`, `admin/` and
  `desk/`, with one lockfile. The admin app's API client, session and exact-number
  helpers moved into `api-client`, which both apps use. Build an app with
  `npm run build -w <app>` from the root. The CI job is now `Web Apps`.

### convex

- **Breaking: a curve that cannot be bootstrapped says which instrument stopped it:** "curve D.OIS
  cannot be fitted to 10Y: no zero rate from -0.08 to 0.15 gives its quote". The error's `code` is
  the cause's, as before. Its `details` are now `curve_id`, `helper_id` and the cause's own under
  `cause`.
- **`library::execute_on`** executes a request that also reads curves built already, each by its
  ID and version. A recipe of the request may be built on one, and may not take its ID.
- **Breaking: a library calibration input loses `futures_calendar_stamps`.** A rate futures helper
  states its `contract`, `projection_curve` and `convexity`, and is valued on the calendar its
  contract names by ID, at the one revision supplied: none is a missing input, and two are
  refused. The helper description operation no longer takes a `RateFuture`.
- **`CalibrationReplay::build_on`** builds a calibration on curves already built, which its
  result does not hold. A calibration that reads a curve its inputs lack is refused by that
  curve's ID and version, where the error named none.
- **An index's fixings can be timed by its publication rule.** `LibraryInputs` takes
  `publication_rules`: an index, the pin of one of the bundle's holiday tables, a lag in
  business days and a UTC time of day. Every observation of the index is then published the
  lag after its date, at that time, in place of a decision per observation. An index is
  timed by its decisions or by one rule; a second source, a table the bundle lacks or a time
  past 23:59:59 is refused. A calibration's graph diagnostics report the rules read as
  `publication_rules` and list only the decisions read; the field is left out when empty,
  so inputs and results without rules keep their bytes. Other results that list the
  fixings a graph read, such as a bond future's graph scenario, still list each one.
- **A floating note's rate risk, and its price with its risks in one request.** The
  library's bond `quote_risk` takes, for floating cash at a discount margin over its
  collateral curve, the joint zero rate of its own discount and projection curves: both
  curves' continuous zeros move together, every rate not yet published is projected again
  and the margin is held, so the result is the note's rate DV01, separate from its
  margin's. A new bond operation, `price_with_quote_risk`, returns the price at the
  quotation per 100 face and the risk to one to sixteen keys from one preparation of the
  cash; the price leaves out the cash's lineage. The joint move costs four further
  projections of the note's coupons, and a margin's risk none. Checked against an
  independent 60-digit `Decimal` reference (`tests/scripts/frn_rate_risk_reference.py`)
  for a note compounding in arrears and one fixed in advance, on discount-factor and zero
  discount curves, on flat-forward, piecewise-constant and monotone-convex curves, on a
  zero-basis overnight projection view, and with every coupon fixed.
- **`observed_calibration_fixings`** lists the fixings a rate calibration's helpers observe by
  its valuation date, each with its publication time: the revisions to supply before the build.

### convex-core

- **`FixingContext::forecast_reason`** is public: why an observation not held may be forecast, or
  none where it is missing.
- **A fixing can be carried from an earlier date.** `FixingStatus::Carried { from }` marks an
  observation of a date whose own rate is not held, on the rate published for `from`. It resolves
  as a known rate, under `final_only` too, and a result that names its fixings says which were
  carried. One is refused unless its earlier date itself resolves to that rate, so once a
  correction is known, or where only a preliminary rate is held under `final_only`. So is one
  beside a published rate of its own date.
  - **Breaking:** an exhaustive match on `FixingStatus` has a new variant.
- **`RateAccrual::index` and `calendar`** give a rate future's index and its calendar's pin.
- **Breaking: the SIFMA calendar opens three kinds of Friday it closed.** It observed every
  Saturday holiday on the Friday before, but the US bond market trades on the Friday before a
  Saturday New Year's Day or Veterans Day (31 December 2021 and 2027, 10 November 2023 and
  2028). Juneteenth starts in 2022, so Friday 18 June 2021 is open too. The Friday before a
  Saturday Juneteenth, Independence Day or Christmas stays closed.
  - `SIFMACalendar` and `USGovernmentCalendar` both change. A payment, settlement or fixing on
    one of those Fridays, or counted across one, moves.
- **Breaking:** `add_fixed_holiday` and `add_fixed_holiday_from` take a `WeekendObservance`,
  `NotObserved`, `SundayToMonday` or `NearestWeekday`, on `HolidayCalendarBuilder`, in place of
  a flag, and on `CustomCalendarBuilder`, whose `add_fixed_holiday_observed` is removed.
  `observed_date` takes one too.
- **`YearMonth::of(date)`, `months_since(earlier)` and `plus_months(months)`**, and a
  `YearMonth` orders by date.
- **`fixings::PublicationRule`**, an index administrator's publication rule: a lag in
  business days on the index's calendar and a UTC time of day, with `expected_publication`.
- **`SpreadType::AssetSwapYieldYield`**, the yield-yield asset swap spread, labelled
  `ASW (Yield-Yield)`, and **`SpreadType::CrossCurrencyAssetSwapYieldYield`**, the same for a
  bond swapped into another currency, labelled `Cross-Currency ASW (Yield-Yield)`.
- **Breaking: a payment lag counts from the adjusted accrual end,** as QuantLib counts it, not
  from the contractual end, in every `CouponSchedule`. `DateRules::payment_date`, which took
  the contractual end, is no longer public. Where an accrual end moves off a weekend or
  holiday, a lagged payment moves with it, later or earlier:
  - A SOFR period ending Saturday 15 June 2030 paid on Tuesday the 18th, and now pays on
    Thursday the 20th, two business days after Monday the 17th, with Juneteenth skipped.
  - Under modified following, an end moved back within its month pays earlier. An end on
    Thursday 29 February 2024, an accrual holiday, adjusts back to Wednesday the 28th. With a
    two-day lag and Friday 1 March a payment holiday, it paid on Tuesday 5 March and now pays
    on Monday the 4th.

  A leg or bond that accrues unadjusted, as bonds do, does not move. Principal already counted
  from its adjusted dates, and now agrees with the coupons.
- **An overnight schedule can be compounded from one rate over its window.**
  `OvernightSchedule::tiled_window` is the weighted window when each observation's rate runs
  over exactly its weight, from its observation date to the next business day. A lookback
  without shift, a lockout, or a start or end off the observation calendar's business days
  breaks it; an observation shift keeps it, over the shifted window.
  `OvernightSchedule::telescope` compounds such a schedule from one rate over that window, as a
  `TelescopedCoupon`. It equals `compound` over daily rates when each rate is one curve's
  discount ratio, the caller's to ensure.

- **A client tier's factor on a two-way quote's width.** `WidthFactor` is a unit-free
  factor from 0 to 10 (`MAX_WIDTH_FACTOR`), an exact decimal string on the wire.
  `QuoteWidth::scaled` multiplies a width by it exactly and keeps its unit: one keeps it,
  below one tightens it for a better client, and zero quotes the mid both ways. A scaled
  width past the unit's widest is refused (`WidthOutOfRange`), never capped, and one a
  decimal cannot hold is `Unrepresentable`; a factor out of range is `FactorOutOfRange`.
  The shared fixture gains seven cases and four refusals.

- **A two-way quote's width, in the quoting unit.** `WidthSchedule` holds
  widths by trade size in one `WidthUnit`: price points, 32nds or basis
  points. Each `SizeBucket` holds trades up to its face amount, inclusive, and
  only the last bucket may have no bound. `width_for` picks a trade's bucket,
  and a quote with no size takes the first.
  - The width is the full bid-to-ask distance, so each side lies half of it
    from the mid. `QuoteWidth::two_way` gives the bid and the ask as `Mark`s in
    the mid's own form. A price falls to its bid, and a yield or spread rises
    to its bid, since a higher yield or spread is a lower price.
  - Each side is exact. Nothing is rounded to a tick, and a side that a
    `Decimal` cannot hold exactly is refused rather than rounded.
  - Refused, with a typed `QuoteWidthError` whose `reason()` is a fixed
    sentence:
    - a unit that does not quote the level, such as basis points on a price
      (`WidthUnit::quotes` answers this from a `QuoteBasis` alone);
    - no buckets, more than 16, or bounds that are not positive and ascending;
    - a width above 20 points, 640 32nds or 1,000 bp;
    - a trade size that is not positive, or above the largest bound;
    - a bid price at or below zero.
- `Mark::quote_basis` (price, yield or spread), `Mark::level` (the quoted
  number in the mark's own unit) and `Mark::at_level` (the same mark at another
  level, keeping its price kind, yield frequency, or spread type and
  benchmark).
  - On the wire, a schedule is exact decimal strings with no unknown fields.
  - Desk fixtures in `tests/fixtures/quote-widths.json`: a Treasury in
    32nds, investment grade by benchmark spread and size, high yield in
    points, a yield in basis points, and each refusal.
- `cashflows::latest_trade_date` inverts `settlement_date`: the latest business
  day whose trade settles on a given date under the same lag, convention and
  calendar. It is `None` when nothing settles on that date, such as a weekend or
  a holiday. A business-day lag is inverted exactly, with no search past the
  calendar's coverage. A calendar-day lag tries the settlement and the closed days
  the convention moves onto it, however long the closure.
- **A rate that is due and not held can be projected until it is.**
  `UnpublishedFixingPolicy::ForecastUntilHeld` forecasts the valuation date's own observation
  from its publication time until its fixing is held, with the new origin
  `ProjectionReason::NotHeld`. An earlier date's is still missing. `Forecast` and
  `RequirePublished` are unchanged. Swaps, notes, futures and curve builds all take the new
  policy.
  - **Breaking:** an exhaustive match on either enum has a new variant.
  - `FixingResolution::published` gives the revisions selected.

### convex-curves

- **`CurveSet::with_curves`, `closure_of` and `without`** join two sets, take the curves some
  are built from, and leave out those of another set. `by_id` finds a curve at any version.
- **An inflation curve holds an index's level by month,** from its published levels and
  zero-coupon inflation swaps (`CurveSource::ZeroCouponInflationSwaps`, role `CurveRole::Inflation`).
  After the last published month, levels follow a log-linear trend times twelve seasonal
  factors you supply, and each swap fixes the last month it reads at maturity. Queries are
  `IndexLevel`, by month, and `ReferenceIndexLevel`, as a contract reads it on a date under its
  lag. Every level is within 1e-13 of `tests/scripts/inflation_curve_reference.py`. See
  [inflation curves](docs/CURVE-INFLATION.md).
- **Breaking:** `BuiltCurve::domain` returns a `CurveContractResult`: an inflation curve has no
  model time. `CurveRole`, `CurveRepresentation`, `CurveSource`, `CurveQuery` and
  `CurveQueryUnit` have new variants.
- **Breaking: removed, as nothing used them:** `ValueType::InflationIndexRatio`,
  `CurveFamily::Inflation` and `CurveBuilder::inflation_curve`, which set a value type and
  built no inflation curve.
- **A discount curve of one currency's cash under another's collateral builds** as
  PiecewiseConstant, FlatForward or MonotoneConvex nodes (EUR cash under USD collateral, say),
  as the linear grid already did. They refused it. Nothing prices one currency's cash on another's
  curve: every reader that discounts cash still asks for its own currency's collateral.
- **`QuoteUnit::FxForwardPoints`**: the forward less spot, times the pair's points scale. A
  fitted curve's diagnostics take it only on a discount curve under another currency's
  collateral.
- **Breaking: every bump shifts the curve's continuous zero rates,** whatever the curve's value
  kind and compounding, through one `ShiftedZeroCurve` over any `RateCurveDyn`. A
  `ParallelBump`, `KeyRateBump` or `Scenario` is the shape of a shift, a `ZeroRateShift`, and
  `ShiftedZeroCurve::new(&curve, shift)` applies it. They shifted the curve's values in their
  own kind and compounding, so on a curve of compounded zero rates a scenario moved other rates
  than a key-rate bucket did. Risk took the shift from convex-analytics' own copy. `convex_scenario`
  takes it: on a curve of continuous zero rates or of discount factors its prices are unchanged,
  and on a curve of compounded rates they no longer depend on how the rates are quoted (on a flat
  5% semiannual curve, +50 bp moved a 10-year 5% bond 0.1 points less than on the same curve
  quoted continuously). The base curve's extrapolation and refusals are kept.
  - Removed: `BumpedCurve`, `ArcBumpedCurve`, `KeyRateBumpedCurve`, `ArcKeyRateBumpedCurve`,
    `ScenarioCurve`, `ArcScenarioCurve`, `key_rate_profile`, the bumps' `apply` and
    `apply_arc`, and `ParallelBump::one_bp_up`, `one_bp_down`, `symmetric` and its `Default`.
    `ParallelBump::from_decimal` is new.
- **Breaking: scenarios and risk share one standard key-rate ladder,** `STANDARD_KEY_RATE_TENORS`:
  0.25, 0.5, 1, 2, 3, 5, 7, 10, 20 and 30 years. `STANDARD_KEY_TENORS`, which also held 15 and 25
  years, is gone; convex-analytics re-exports the one constant. A lone scenario bump at a
  standard tenor is now that tenor's key-rate bucket's shift. A lone bump at 10, 20 or 30 years,
  or between 10 and 30 years off the ladder, is wider: at 10 years it runs to 7 and 20 years,
  where it ran to 7 and 15. Bumps at 7 years and shorter, and at exactly 15 or 25, keep their
  shape. `KeyRateBump::new` and `standard_profile` take the same ladder.
- **Breaking: a scenario's key-rate bumps take their neighbours from each other,** and beyond the
  first and last from the standard tenors, flat beyond those. They took them from the standard
  tenors alone, so bumps of 10 bp at 2, 5 and 10 years left 3 and 7 years unshifted and 4 years
  shifted by 5 bp; every tenor from 2 to 10 years now shifts by 10 bp. A bump of 0 holds its
  tenor still, and bumps at one tenor add. `ScenarioBump::KeyRate` loses `left_tenor` and
  `right_tenor`: a `Scenario` finds its bumps' neighbours once, as they are added, whatever their
  order, and `ScenarioBump::shift_at` gives a bump alone.
- A key-rate bump's whole weight is at its key tenor alone, however close its neighbours: it was
  any tenor within 1e-10 years, so two buckets of a ladder that close both took a cash flow.

### convex-bonds

- **Breaking: the `InflationLinkedBond` trait and `InflationIndexType` are removed.** Nothing
  implemented or read them.
- **`FixedRateBond::yield_discount_times`** gives the time the bond's street yield discounts
  a payment on any date by, past maturity included. The bond's own yield cash is timed
  through it.
- **A bond refuses a settlement on or after its maturity as `SettlementAfterMaturity`** when its
  yield cash is asked for: it was an invalid specification of a schedule with no cash. The
  message reads `settlement … must be before maturity …`. A perpetual has no maturity to pass.
- **`Bond::accrual_periods`** gives a fixed-coupon bond's accrual left after a settlement
  date, each `AccrualPeriod` with its dates, payment date, year fraction and face
  outstanding, cut at each sink. A long stub under ACT/ACT ICMA is split at its regular
  periods, and a month-end roll is kept.
- **A sinking-fund bond's factor counts a sink as repaid once it is paid,** as its cash
  flows do. It went by the sink's date, so a price per current face was read on the wrong
  face while a weekend or holiday sink's date and its payment were apart.
  - `Bond::unpaid_principal(settlement)` and `BondContract::unpaid_principal` give the
    principal still to be paid to a buyer. `BondContract::outstanding_principal` stays by
    contractual date.
  - **Breaking:** `SinkingFundBond::current_factor` is a `Decimal`, and zero from maturity,
    where it kept the residual. `unpaid_principal` replaces `remaining_principal`.
  - `BondContract::principal_cashflows` lists a redemption at a zero multiplier, with a zero
    amount. It was left out, so the bond's lifecycle had no step at maturity.
- **Breaking: removed, as a second factor by contractual date that nothing called:** the
  `AmortizingBond` trait, and `SinkingFundSchedule::factor` and `remaining_principal_pct`.
- **A callable's make-whole price and its yields to call, put, worst and maturity are per 100
  for any face.** They discounted the bond's own cash against a price and a call price per 100.
- **A callable's yields to a call, a put, worst and maturity are corrected.**
  - **The yield to worst reads a call period already open at settlement,** from the next coupon
    date, and the first day of one that opens later. It tried neither, so a 5% bond callable at
    par on any day, at 110, read its yield to maturity. A period's last day is a workout too,
    unless the bond is still callable the next day.
  - **A call inside a coupon period pays the interest accrued to the day.** A 5% bond at par
    yielded 4.43% to a call five months after a coupon, and yields 5%. A call after the coupon
    goes ex-dividend pays a holder who bought before then the same interest, which
    `FixedRateBond::accrued_interest_at_redemption` gives.
  - **A coupon or redemption moved by a weekend or holiday is paid once and on its day.** A bond
    paid after such a maturity lost its last coupon, and one paid before it was redeemed twice.
  - A premium lost, or a discount earned, within days of a call has a yield, where the solve
    failed. A workout that would be the worst but cannot be solved is an error; it was left out.
  - The first call after a protection period is the next one of its style. A Bermudan call was
    taken to the day protection ends.
- **A make-whole call is the one prospectuses describe.** Ford's 6.798% notes of 2028, called on
  15 October 2026 with Treasuries at 4%, came back at 107.76, and are called at 104.59 plus 2.98
  of accrued interest.
  - **The entries of a `MakeWhole` schedule are the par call that ends the make-whole period,**
    which yields to worst and the OAS take as any other. **An entry dated when the make-whole
    period starts now reads as a par call from that day;** leave it out.
  - **Breaking:** `make_whole_call_price` returns a price without accrued interest. It included
    it, except at the floor.
  - The remaining payments are valued as if the bond were redeemed at its first scheduled call,
    not at maturity, and from that call the price is the scheduled one.
  - The floor is 100. It was the first entry's price.
  - Payments are discounted from their scheduled dates, so a weekend or holiday does not move
    the price.
  - A bond with no make-whole spread, a call inside call protection or after the bond is
    redeemed, and a rate the payments cannot be discounted at are errors.
- **Breaking: a call schedule answers for its call style.** `is_callable_on`, `call_price_on`
  and `first_call_date` read a European, Bermudan or mandatory call as open only on the day
  each entry starts. An entry with no end date read as open from then on.
  - `first_call_price` is the price on the first call date. It was the first entry's, which call
    protection can rule out.
  - An entry ends when the next one starts, as its documentation says. A bond read as callable
    at an ended entry's price while an earlier one had no end date.
  - `CallType::is_continuous` is true of par and make-whole calls too.
  - `CallSchedule::call_period_starts` gives the first day of each call period.
  - `CallableBond::all_workout_dates` takes the settlement date alone. For a floating note it
    starts on the first day of a call period, leaves out maturity, and takes coupon dates as the
    note pays them, not moved to business days.
- **Breaking: a put schedule answers for its put style,** as a call schedule does: an American put
  is open on any day of an entry's period, and a European or Bermudan one only the day it starts.
  An entry with no end date was open from its start on, whatever the style. A change-of-control or
  death put is never open on a date known ahead.
- **`CallableBond::yield_to_put` is to the next put period to start after settlement.** It was to
  the first, so a bond with later puts had none once that passed. **Breaking:**
  `CallableBond::new_putable` takes the put schedule.
- **`TrinomialTree` takes steps of any length.** Each layer is as wide as the one before it
  branches to; nodes outside a fixed width were dropped, or read out of range. **Breaking:**
  `build_hull_white_on_grid` takes the discount factor to each time in place of a zero rate
  function; `step_at_time` and every public field but `steps` are removed.
- **A fixed-rate bond redeems at its face unless told otherwise,** as a zero-coupon bond does.
  `FixedRateBondBuilder` redeemed at 100 whatever the face.
- **`Bond::average_life(settlement)`** gives the average life of any bond with a maturity; a
  bullet's is the time to it. **Breaking:** `SinkingFundBond::average_life` is now this
  method, so a caller imports the trait.
- **`BondCoupon::index_id`** gives the index a floating coupon resets on, and none for
  a fixed coupon.

- **`pricing::dated_cash::dated_discount`** gives one dated discount factor at an
  annual yield and its first and second derivatives in the yield, under continuous,
  simple or periodic compounding: the law dated cash's yield risk is summed from, now
  public for cash priced outside it, such as a perpetuity's tail. Zero time discounts by
  one with no derivative.
- **`SinkingFundBond::cash_flows` and `accrued_interest` are its checked contract's,** as
  `try_cash_flows` and `try_accrued_interest` already were. The infallible pair kept a
  second calculation that paid each coupon as the rate over the frequency (a stub or an
  ACT/360 period paid a nominal half year, and an ex-coupon period still paid), matched
  each sink to the adjusted payment date (a sink on a weekend coupon date was missed
  until maturity), and stopped at the contractual maturity (a final coupon paid on the
  next business day was dropped). `SinkingFundSchedule::payment_on`, which only that
  calculation read, is removed.
- **Breaking: `SinkingFundBond::new` returns `Result<SinkingFundBond, BondContractError>`,**
  refusing a schedule its checked contract cannot build (sinks out of date order, outside
  the bond's life, of nothing or over the face), and keeps the contract it built:
  - `contract()` returns it, in place of `try_contract()`, which built it again on each
    call, and `contract_terms()`;
  - `try_cash_flows`, `try_accrued_interest` and `average_life` read it rather than
    rebuilding it;
  - `cash_flows` and `accrued_interest` never meet a schedule their contract refuses.
    They still panic where `try_cash_flows` and `try_accrued_interest` refuse, as for a
    settlement before the issue date.
- **Breaking: `SinkingFundBondBuilder` is removed.** It had no options and repeated
  `SinkingFundBond::new`.
- **Breaking: `BondCashFlow::factor`, `with_factor` and `factored_amount` are removed.**
  Only the sinking-fund calculation the checked contract replaced set a factor, and
  nothing read it. A sinker's flow amounts are already on the face outstanding, so
  `factored_amount` would have scaled them twice.
- **Breaking: the delivery option, acceleration (double-up) and optional sinks are
  removed** (`AccelerationOption`, `SinkingFundSchedule::with_delivery_option`,
  `with_double_up`, `with_acceleration`, `as_optional`, `has_delivery_option`,
  `is_mandatory` and `acceleration`). No model valued them and the contract refused them;
  every sink is mandatory.
- **`IrregularPeriodHandler` is removed**, from `convex-bonds` and its re-exports in
  `convex-analytics`. Nothing called it, and its ICMA reference period lost a month-end
  roll and never split a long stub; `CouponPeriod::year_fraction` is the checked
  calculation.
- `CalendarId::try_to_calendar` copies the memoised SIFMA, TARGET2, UK and Japan holiday
  tables instead of rebuilding them from 1970 to 2100 on every call, about 32 µs each.
  Building a stored bond's contract looks its calendar up several times. Valuing a
  three-call callable on its workouts falls from about 440 µs to 90 µs.
- **Cash entitled between two settlement dates**, per 100 face: what a holder
  settling at the first date is owed and one settling at the second is not.
  Each coupon, sink or redemption paid in between or gone ex-coupon is counted;
  a coupon already ex at the first date is not.
  - `cashflows::entitled_cash` reads a bond's cash flows from the first date
    less those from the second, the schedule its accrued interest reads. It is
    zero when the dates are the same, without projecting.
  - `BondContract::entitled_cash` computes only the coupons that fall between
    the two dates, so a floating rate note needs a fixing only when a coupon
    falls between; it is `Unsupported` then.
- `CallableBond` refuses through `try_cash_flows` and `try_accrued_interest`, as
  its bond does, instead of panicking.
- **Average life.** `BondContract::average_life(settlement)` gives an
  `AverageLife` in years of 365 days. Each change in principal not yet paid at
  settlement is weighted by the face it retires and timed at its contractual date,
  at zero days once that has passed. The exact sum is rounded once to a `Decimal`.
  A sink priced above par retires the same face as one at par. Settling before
  issue, even after accrual starts, from maturity, or once the final redemption is
  paid is refused.
- **Breaking:** the `f64` average life is removed, with no compatibility layer:
  `SinkingFundSchedule::average_life`, `AmortizingBond::weighted_average_life`
  and `SinkingFundBond::yield_to_average_life`. That yield retired the bond at a
  truncated average-life date and had no caller. `SinkingFundBond::average_life`
  now returns `Result<AverageLife, BondContractError>` from its mandatory sinks.
- **`PerpetualContract::coupon_date_after(date)`**: the first regular coupon date
  after a date and after the first call, where a dated composition through that date
  ends. The perpetual quotes' preparation uses it.
- **Perpetuals.** `BondTerms` version 2 adds `redemption`: `dated` (omitted, so
  version 1 documents read and write unchanged; a dated bond stays version 1) or
  `perpetual`, which needs version 2. A perpetual carries its call interval and
  mechanics and an optional coupon reset (benchmark id, margin, first reset,
  interval, fixing offset), and its schedule ends on its first call.
  `build_perpetual` returns a `PerpetualContract`. Admission takes 30/360 US or
  30E/360, unadjusted accrual and a fixed positive coupon, holds each regular
  period to 1/f year under the day count, and refuses floating coupons,
  step-ups, amortization and other exercise terms.
  `PerpetualContract::dated_through` composes its dated cash up to a coupon date.
- **Breaking:** `BondTerms` has a `redemption` field, and `build` refuses a
  perpetual. A struct literal adds `redemption: BondRedemption::Dated`.

### convex-rates

- **A swap's common result names a carried rate's input by the date it was published for,** not the
  date it stands in for.
- **Cross-currency basis swaps and FX forwards**, in the new `cross_currency` module, value
  as `tests/scripts/cross_currency_reference.py` does: 18 swaps to 1e-12 in par basis, and 12
  forwards to 1e-8 in points.
  - `CrossCurrencyBasisSwapTerms` has two floating legs in two currencies, each on its own
    projection and discount curve, under one collateral currency, which is one leg's. Principal
    is exchanged on the start and maturity dates; interest keeps its payment lag.
  - The collateral currency's leg may reset its notional to the FX forward on each roll date
    and exchange the change (`LegNotional::ResetsToFxForward`); the other leg's reset is refused.
  - `price_cross_currency_basis_swap` values both legs at the start date, with par spreads on
    either leg (`par_spread` finds a leg's by its currency). A swap may start on the valuation
    date; one that started earlier is refused.
  - `observed_requests`, here and on `SwapContract`, lists the observations a swap reads
    fixings for by a date, without listing every later day.
  - `price_fx_forward` gives the forward and its points by covered interest parity on two
    curves under one collateral, from a spot (`FxSpot`) and the forward's spot date.
  - QuantLib 1.40's helpers lag the final principal exchange with the coupon; the library does
    not. On the reference curves they differ by up to 0.5 bp.
- **A two-leg basis swap asks only for the fixings it prices.** `price_basis_swap` and
  `price_cross_currency_basis_swap` ask for one publication time for each overnight period
  priced from two curve points, where they asked for one a day. No value moves. A ten-year
  quarterly basis swap prices in about 0.21 ms, where it took 3.1 ms.
- **`SwapContract::projection_requests`** lists a swap's outstanding floating observations
  with the rate interval each fixes, beside `fixing_requirements`.
- **`price_swap` prices an overnight period wholly after valuation from two curve points.**
  Where its observations tile their weights (`OvernightSchedule::tiled_window`), the daily
  product of the curve's forwards is the curve's discount ratio across the window, so one
  forward query over the window replaces one per day. A ten-year SOFR swap prices in about
  22 µs with 10 projection queries, where it took 3.4 ms and 2,559 queries. Values move only in
  their last bits.
  - **Breaking:** the coupon's evidence is `CouponEvidence::TelescopedOvernight`, and
    `SwapCashflows::rates` holds one rate per such period, keyed by its first observation,
    whose interval is the window. `projection_queries` and the consumed curves list that one
    query.
  - A period being observed, or whose first observation is on the valuation date, is
    compounded daily, as is every period that does not tile.
  - New `pricing::expected_cashflows` gives the cash `price_swap` discounts, forecast the same
    way. The workflow's swap cashflows use it, so they list the rates the valuation holds.
  - `SwapContract::cashflows` and `fixing_requirements` still forecast each observation, since
    their forecast need not come from a curve. The basis pricer prices each leg with
    `price_swap`.
- **A lagged payment moves with an accrual end adjusted off a weekend or holiday,** later or
  earlier (see convex-core).

### convex-analytics

- **Breaking: a sequential curve fit that fails names the instrument it stopped at.**
  `RateCalibrationError` and `CashCalibrationError` gain `Helper`, with the curve, the instrument
  and the cause, and `NoRoot`, where no rate in the bracket gives the instrument its quote. Every
  failure of a piecewise fit's solve is now a `Helper`; a global fit solves every instrument at
  once and names none.
- **Breaking: a rate futures curve helper states its contract, its projection curve and its
  convexity, and nothing else.** `RateFutureCalibrationTerms` loses `clearing`,
  `projection_stamp`, `fixing_stamp` and `convexity_model`, and gains `convexity`: the futures
  rate less the forward, a decimal rate, as QuantLib signs it.
  - The contract must state no adjustment of its own (`not_admitted`). Its field, which only a
    valued position reads, has the opposite sign: a helper's convexity is minus it.
  - The helper reads its rates from the build's own `FixingSeries`, at the latest eligible
    revision, as a swap does. It read a history of its own, at the first revision if its clearing
    rules said so. `RateHelperResources::RateFuture` is the calendar the contract names by ID.
  - `RateHelperValuation::RateFuture` is a summary, `RateFutureHelperValuation`: the quote, the
    price on the curve, the convexity in it, the days on published, carried and projected rates,
    and where the last projected rate ends. `price_rate_future` still gives each day.
- **A strip of futures fits on an ordinary bracket.** A solver's trial may put a contract's rates
  beyond ±100%; those of the fitted curve may not. Five years of quarterly contracts were refused
  on a -8% to 15% bracket. The curves agree with `tests/scripts/futures_curve_reference.py`,
  evaluated without the library, to a millionth of a basis point.
- **`futures::LastRate`** is the last rate a rate future's window settles on: the date it is
  observed, and where it ends.
- **A valued future counts a carried rate as known** and names the date it is from, as
  `FuturesRateOrigin::Carried`. Its expected final price waits for every rate to be published.
  A lifecycle books published rates only, and refuses a carried one.
  - **Breaking:** an exhaustive match on `FuturesRateOrigin` has a new variant.
- **Breaking: removed, as no fit read them:** `RateFutureHelper`, `FutureConvexity`,
  `FutureAccrual` and `CurveHelperTerms::RateFuture`. A curve's helper is
  `RateCalibrationTerms::RateFuture`.
- **Rate calibration fits a discount curve of one currency's cash under another's
  collateral** from FX forwards and cross-currency basis swaps
  (`RateCalibrationTerms::FxForward` and `CrossCurrencyBasisSwap`), and from nothing else; they
  fit nothing else. `RateCurveRecipe.fx_spot` is the forwards' spot. A EUR and a JPY curve under
  USD collateral recover the curves their quotes were priced on, piecewise and global, with the
  USD OIS curve in the same group.
  - **Breaking:** `RateHelperResources` and `RateHelperValuation` have the two new variants.
  - Quote risk bumps a cross-currency basis quote as `QuoteType::BasisSwapSpread`, and refuses
    to bump FX forward points, which have no quote type.
- **`PublicationSchedule::with_rule`** times every observation of an index by its
  publication rule on the index's own calendar. `get`, `callback` and `require` answer
  from it; a missing decision is still reported as a missing input.
- **A yield-yield asset swap spread against a dated swap.** `spreads::YieldYieldAssetSwap`
  puts a fixed-coupon bond's street yield on the swap's fixed-leg basis, as that leg's par
  rate on the yield as a flat curve, less the swap's par rate (`DatedSwapRate`, read from
  `price_swap`'s valuation). `implied_price` takes a spread back to a clean price. It
  matches all 12 cases of `tests/scripts/yield_yield_reference.py`, which QuantLib 1.40
  agrees with (see [BOND-QUOTES](docs/BOND-QUOTES.md#yield-yield-asset-swap-spreads)).
  The level route refuses a yield-yield mark, since it holds one curve and no dated swap.
- **A cross-currency yield-yield asset swap spread.** `spreads::CrossCurrencyYieldYieldAssetSwap`
  adds the par spread on the funding currency's leg of a cross-currency basis swap to the
  yield-yield spread, with no conversion factor, and `implied_price` takes it back to a clean
  price. It matches all 13 cases of `tests/scripts/cross_currency_yield_yield_reference.py`,
  which QuantLib 1.40 agrees with (see
  [BOND-QUOTES](docs/BOND-QUOTES.md#cross-currency-yield-yield-asset-swap-spreads)).
- **Breaking: a swap's expected cashflows list the rates its valuation holds.** `workflow::cashflows`
  goes through `convex_rates::pricing::expected_cashflows`. An overnight period wholly after valuation
  is now one window rate with `CouponEvidence::TelescopedOvernight`, where it was one rate per
  observation (see convex-rates).
- **A bond's refusal of the caller's input is `AnalyticsError::InvalidInput`:** a specification,
  price or schedule it refuses, or a missing field, and a settlement on or after maturity is
  `InvalidSettlement`, the `functions` module's yield, price, duration, convexity and DV01
  included. They were `BondError`, or `CalculationFailed` from the `functions` module, so MCP now
  gives them the code `invalid_input` where it gave `calculation_failed`, and so does
  `make_whole_call_price` for a call date the bond refuses.
- **`AnalyticsError::kind` says what an error puts the failure down to:** the caller's input, a
  solver stopping short, or the calculation. MCP and the C ABI each give their code from it, and
  `into_message` gives the message less the `invalid input: ` its kind says. An
  `InvalidSettlement` reads `settlement … must be before maturity …` in both; MCP gave
  `settlement … >= maturity …`, and both began `invalid settlement date: `.

- **`OASCalculator` is corrected, and every callable's price, OAS and effective risk changes.**
  Prices are checked against a closed form for a bond callable once, which no library
  evaluates, and against QuantLib 1.40.
  - **A bond called on a coupon date pays that coupon.** The holder received the call price
    alone, so model prices were low by up to 2.6 points on the bonds tried, and an OAS solved
    from a price was too low: the step-down bond of the reconciliation book read 278 bp, and
    reads 389.
  - **Bonds of ten years and more are priced.** The tree lost the nodes beyond a fixed width, so
    a ten-year bond could panic, and a 29-year read 61.93 where it is worth 98.10.
  - **Discounting runs from settlement.** The tree read the curve from the curve's own date, so
    moving that date moved the option value and not the price.
  - **Prices are per 100 for any face.** At other faces the OAS solve failed.
  - A redemption paid before a weekend maturity is counted once.
  - A curve dated after settlement is refused.
  - **The call style is read.** An American or par call, or the par call after a make-whole
    period, is exercised on any day it is open, and a European, Bermudan or mandatory one only on
    the day each entry starts. A call at a make-whole price never is. Every style was exercised on
    coupon dates and where a call price starts, so a European call with no end date was priced as
    callable on every coupon date after it.
  - A call inside a coupon period pays the interest accrued to the day, ex-dividend or not.
  - **Puts are priced.** A 4% bond of 2035, puttable at par in January 2028, has an OAS of 167 bp
    at 96 over a flat 4% curve, as in QuantLib. It read 46 with the put ignored, and a bond with
    puts alone was refused. A put that needs an event, such as a change of control, is refused.
  - A call or put on the maturity date bounds the redemption, as in QuantLib. One dated then was
    ignored.
  - **A solved OAS is kept to 0.0001 bp,** as a Z-spread is. It was a whole basis point, so prices
    of 105.00 and 105.04 had the same one.
  - **Effective duration and convexity are taken over shifts of the curve in proportion to the
    volatility:** a quarter of it for the duration, so 25 bp at 1%, and half of it for the
    convexity, so 50 bp. The tree's price kinks where exercise moves from node to node, and the
    nodes are spaced in proportion to the volatility, so over 1 bp both measured the kinks. On
    bonds exercised once, at volatilities of 0.5% to 2%, a duration, and the DV01 taken from it,
    was up to 4.4% from the closed form and is within 0.8%. A 30-year bond callable at par in
    2030 had a convexity of -647 for about -123.
    `OASCalculator::duration_shift` and `convexity_shift` give the shifts.
  - **The callable risk profile's key-rate buckets are taken over the duration's shift,** still
    per basis point. They were over 1 bp.
  - A volatility of zero is an error, where the tree panicked.
  - An OAS of up to 5,000 bp either way is solved. The search stopped at 1,000 bp above zero.
  - **Breaking:** `TrinomialTree::price` takes an `ExercisePrices`, a call and a put, on each layer
    in place of a call price.
  - **Not fixed:** notice is ignored.
- **`OASCalculator::analytics_at_price` gives the OAS at a price with its effective duration,
  convexity and option value, and `effective_risk` the duration and convexity at an OAS, from one
  unshifted tree.** `convex_spread` builds five trees for an OAS where it built eight, and
  `compute_callable_position_risk` four for its effective risk, about the price it already has,
  where it built six. The numbers are unchanged. **Breaking:** `effective_duration` and
  `effective_convexity` are gone; `effective_risk` gives both.
- **Breaking: a risk profile's key-rate buckets are triangles between each tenor's neighbours in
  the ladder asked for,** flat beyond the first and last, so they add up to a parallel shift.
  `compute_position_risk` and `compute_callable_position_risk` took the neighbours from a fixed
  list with 15 and 25 years, so the default ladder's 10-, 20- and 30-year buckets left gaps, and
  other ladders more: a 30-year bond's buckets added up to 1,185 for a parallel DV01 of 1,561. On
  the default ladder, cash flows within 10 years of the curve's date are bucketed as before, so
  only longer bonds move. On a sparser ladder every bond moves: on [2, 5, 10, 30] a 10-year bond's
  buckets now add up to 7,994, where they added up to 7,088. A ladder out of order, or with a
  tenor at or beyond 150 years, is refused.
  - **`key_rate_futures` hedges every bucket.** It folds the position's buckets, and the
    futures' on the position's ladder, onto the contracts' tenors of 2, 5, 10 and 30 years and
    pins those, so the futures' buckets add up to minus the position's. It pinned the four largest
    buckets, and bucketed the futures on the tenors it targeted, which under these triangles are
    other buckets than the position's. On the default ladder a 10-year bond's hedge is -0.66, -1.97,
    -85.7 and +0.55 contracts, as on [2, 5, 10, 30], where it was -0.35, -0.12, -86.8 and -7.2.
    Its residual DV01 is -15 of a DV01 of 7,795, where it was -1,588. **Breaking:** a position
    whose ladder lacks one of the contracts' tenors is refused; one of four tenors or more was
    accepted.
- **Breaking: a risk profile's key-rate buckets shift the curve's continuous zero rates,** as a
  callable's effective duration does, whatever the curve's compounding. They shifted its rates in
  their own compounding, so on a curve of compounded zero rates a callable's buckets added up to
  about 1/(1 + r/m) of its DV01: on a flat 5% curve, 97.6% on semiannual rates and 95.3% on
  annual, and now 100.0% on both. On such a curve a bond's buckets grow by 1 + r/m, 2.5% on
  semiannual rates of 5%, as do those of the futures, swaps and bonds the hedges are sized from.
  On a curve of continuous zero rates or of discount factors they are unchanged. `curve_risk` and
  `OASCalculator`'s effective risk take the same shift.
- **Discount margins are corrected for some curves, notes and calls.**
  - Each curve is read on its own day count. Both were read as if on ACT/365.
  - A margin to a call inside a coupon period counts the interest accrued to the day.
  - A margin outside -5% to 20% is solved, such as one to a call days away.
  - **Breaking:** `DiscountMarginCalculator::price_with_dm` returns a `Result`. A curve error
    was a price of zero, and a curve dated after settlement was accepted.
  - `simple_margin` reads its price per 100 for any face.
- **The YAS analysis is corrected, and some of its numbers change.** The two yields are
  checked against an independent evaluation of 12 cases. See
  [Yields in the YAS analysis](docs/YIELD-SCALARS.md#yields-in-the-yas-analysis).
  - **The simple yield takes par as the face still to be repaid,** over its average life in
    years of 365 days. It took 100, over the years of 365.25 days to the last payment: a 6%
    sinking-fund bond with 60 of 100 left, at par, read 23.79%, and reads 6%. A bullet's moves
    by about 0.1 bp.
  - **The annual coupon is the coupon rate on that face.** It was the coupon after next times
    the frequency: smaller after a sink, so that bond's current yield read 4% before one, and
    zero for a bond gone ex-dividend with two coupons left.
  - **The Z-spread is `ZSpreadCalculator`'s,** to 0.0001 bp. It was a whole basis point,
    discounted from the curve's date rather than settlement (311 bp for 341 over a curve
    three months old), and compared cash on the whole face with a price per 100.
  - **Accrued days count from the last coupon when a sink is paid before the next one.** They
    read 0.
  - A curve dated after settlement is refused, where a number was returned.
  - **Breaking:** `YASCalculator::analyze` and `BatchYASCalculator::analyze_batch` take a
    `FixedCouponBond`, where they took any `Bond`. `YASCalculator::with_face_value`, which did
    nothing, is removed; the face is the bond's.
- **Asset swap spreads are corrected, and their numbers change.** Both types now share one
  formula, checked against an independent evaluation of 54 cases and against QuantLib 1.40.
  See [Asset swap spreads](docs/BOND-QUOTES.md#asset-swap-spreads).
  - **Proceeds counts the bond's coupon.** It did not depend on the coupon: an 8% bond at par
    over a flat 4% curve read 0 bp, and reads 396.
  - **The floating leg accrues from settlement.** It accrued the whole first coupon period,
    so the spread was too near zero between coupon dates and jumped over each one: that bond
    read 352 bp the day before a coupon, where it reads 395.
  - **A coupon gone ex-dividend is not swapped,** and **a sinking-fund bond's notional falls
    with its sinks.** A sinker was swapped as a bullet, hundreds of basis points out.
    Proceeds reads the face still to be repaid, as the price does, until a sink is paid.
  - **Both are to 0.0001 bp,** as the Z-spread is. They were whole basis points, so a price
    taken from a spread did not give it back.
- **`ProceedsAssetSwap::implied_price`** prices a bond from a proceeds asset swap spread.
- **`YASResult::asw_spread` is the par asset swap spread,** over the swap curve when one is
  set. It left out the coupon.
- **Breaking:** `ProceedsAssetSwap::new` takes a `&dyn RateCurveDyn`, as `ParParAssetSwap`
  does. An asset swap refuses a settlement before the bond's issue, as the Z-spread does.
- **Breaking: removed, as wrong or uncalled:** `ISpreadCalculator::implied_yield` (it divided
  the spread by 10,000 twice) and `swap_rate_at_maturity`;
  `ProceedsAssetSwap::market_value_spread` and `z_spread_equivalent`;
  `ParParAssetSwap::net_spread`, `gross_spread` and `annuity`; `reference_date` on both
  asset swaps; and `ASWType`.
- **`quote_risk::joint_zero_curves`** moves the discount and projection curves a joint
  zero key names together in continuous zeros, every other curve unchanged: the move
  graph scenarios already made, now public for a bond's quote risk. A projection curve
  that is the zero-basis overnight view of the discount curve is rebuilt over the moved
  discount curve, where graph scenarios used to fail for want of its grid.
- **A zero-node or joint zero move keeps a curve's own method.** A flat-forward,
  piecewise-constant or monotone-convex curve is rebuilt on its moved nodes in its own
  source and method, where the move was refused. Moving every node moves it by exactly
  the shift between its nodes and in its tails, except where a monotone-convex curve's
  nonnegative forward bound binds. A move that leaves a flat-forward origin unequal to
  its first interval's zero, or makes a monotone-convex interval's forward negative, is
  refused.
- **Yield risk on one workout path.** `workflow::quote_workout_yield_risk` gives a
  dated callable's path, and `quote_perpetual_yield_risk` a perpetual's call or
  perpetuity, at a dated yield: the dirty price, modified duration, convexity and DV01
  per 100 face (`BondYieldRisk`), analytic on the path's cash; the perpetuity's tail is
  differentiated in closed form. `PreparedBondCash::yield_risk` is the same for any fixed
  cash `price_yield` prices, on its discount times. On the worst path at the yield to worst it is the risk to
  worst holding the path. Checked against central differences of the independent
  references' prices in 80-digit `Decimal`.
- **The proceeds asset swap reads a bond's checked cash flows and accrued,** so a bond
  whose terms cannot be built is refused rather than panicking.
- **The asset swap spread times each coupon as the bond's schedule counts it.** Under
  ACT/ACT ICMA it used the bare day count, which fell back to ACT/ACT ISDA and logged a
  warning per coupon, so a regular semiannual period counted 181/365 or 184/365 rather
  than a half year. A regular ICMA coupon is now exactly 1/f, a month-end coupon (Aug 31 to
  Feb 28) a half year rather than 181/368, and a long first coupon split at its regular
  periods; other day counts are unchanged.
- **Perpetual quotes.** `workflow::quote_perpetual_worst` solves each call date
  after settlement up to a horizon, and the perpetuity, from one price; the
  worst is the lowest yield. `quote_perpetual_price_to_worst` prices each at one
  yield; the worst is the lowest price. The perpetuity is its coupons to the
  tail start and then a closed-form tail, priced and solved only at a yield of
  at least `MIN_PERPETUITY_YIELD` (1bp). A reset reads its published fixing as
  of the quote's information date, and every later reset holds the benchmark
  level you pass. The result carries the calls, each reset's rate and origin,
  the held level and the tail.
- **A G-spread read at a workout.** `BenchmarkTenor::Workout(date)` reads the
  supplied government yields at the call date a yield is quoted to.
  `price_from_level` and `quote_fixed` quote a yield to maturity and refuse it.
  `GSpreadBenchmark::workout_spread(currency, settlement, yield)` gives a yield to
  that workout's G-spread, in whole basis points, for a bond with no maturity such
  as a perpetual. `spreads::g_spread_over` is the subtraction both G-spreads share:
  the bond's yield converted to the benchmark's compounding, then rounded.
- **Breaking: a G-spread reads the government securities at a named tenor.**
  `BondCurves.government` is a `GSpreadBenchmark`: the supplied
  `GovernmentCurve` and a `BenchmarkTenor`, either `Maturity` (the reading
  before this change) or `AverageLife(average_life)`. `price_from_level` and
  `quote_fixed` both read the benchmark yield through
  `GSpreadBenchmark::benchmark_yield`, so a level priced from a G-spread quotes
  back as that G-spread. An average life is read on the ACT/365F axis the
  securities' maturities are interpolated on, and one measured from another
  settlement date is refused.
- **Fixed:** a supplied government yield read before the shortest security or
  after the longest is that security's yield, flat, as documented. It was
  extrapolated linearly along the end segment, so a G-spread for a bond maturing
  outside the securities, or one read at an average life inside the shortest,
  was measured from a yield no security quoted.

- **Breaking:** `hedge_cost_bps` is removed, with its re-exports from `risk`,
  `risk::hedging` and the `convex` facade; use `HeuristicCostFeed.cost_bps`.
- **Breaking:** the `cashflows::IrregularStubType` alias is removed; use
  `StubType`. The `cashflows::irregular` and `cashflows::schedule` modules, which
  only re-exported `convex_bonds` types, are removed too; the types stay at
  `cashflows::`.
- **Price to worst.** `workflow::quote_workout_price_to_worst` prices every
  eligible workout at one dated yield. It selects the lowest price among issuer
  calls and maturity. It enumerates the same paths, in the same order, with
  the same date budget as `quote_workout_worst`. Wherever that function solves
  every path, it inverts it: the yield to worst at the selected price is the
  given yield, on the same path. Holder puts are reported but never selected, and
  a supplied notice forces its path.
- **`rate_calibration::observed_fixings`** lists the fixings a curve graph's helpers observe by
  the valuation date, before any is held. `RateCurveBuildInput` is `Copy`.
- **Breaking:** `FuturesRateOrigin` gains `NotHeld`.

### convex-math

- `BoundedDecimal::round_to_places(places)` rounds the exact state nearest/even to a
  fixed number of decimal places, at most 28. Unlike `finish`, an amount that rounds to
  nothing is zero rather than refused.
- `BoundedDecimal::rounded_sum(a, b)` rounds a sum of two `Decimal`s as
  `finish` does, digit for digit and scale for scale, in 128-bit integers when
  they hold it, and through `finish` otherwise. A dirty price from a 28-place
  accrued is about ten times faster to round.

### convex-portfolio

- **Breaking: the explain reads a yield or a discount margin.** `ExplainHolding::risk` is a
  `HoldingRisk`: `Yield`, the close's `CloseYieldRisk` (a yield to maturity or to worst with
  its spread, DV01, CS01 and convexity) and the `YieldNow`, or `DiscountMargin`, a floating
  rate note's `CloseMarginRisk` (its margin and CS01) and the `MarginNow`; each level now
  carries its rolled price. A level now of another kind than the close's cannot be given.
  A margin's spread part is `−F × CS01 × Δm / 100` (`ExplainedSpread::DiscountMargin`), with
  no rates or convexity part. The reference adds a margin wider, and curves higher at an
  unchanged margin.
- **The explain of P&L since a desk close** (`pnl_explain::explain_pnl_since_close`).
  It takes `pnl_since_close`'s P&L for each position held through, with the risk its
  close recorded and its levels now, and splits it on the face held at both ends, per
  100 face:
  - carry: the rolled price (now's settlement date at the close's yield) less the close's
    dirty price, plus the entitled cash; without a rolled price, the cash alone, flagged;
  - spread: the spread's move by its own sensitivity at the close, CS01 for a Z-spread
    and DV01 for a G-spread, when both ends quote the same one (a convex-core `Spread`);
  - rates: −DV01 × the yield's move, less the spread part;
  - convexity: ½ × convexity × the close's dirty price × the yield's move squared;
  - residual: the P&L less the four.

  Each part is rounded nearest/even to 10 decimal places of the currency, and the
  residual is the P&L less the parts as reported, so they add to the P&L to the last
  digit a `Decimal` carries, position by position and for the book. Each of the book's
  parts is its positions' summed, refused rather than rounded. A position with no risk at
  the close, or no yield now, is all residual with its reason. A face added or removed is
  a position change, valued at the dirty price now and in no total. Each held position's
  explain carries its `HeldPnl` from `pnl_since_close` (`since_close`), and the book's its
  P&L and entitled cash; the spread a spread part reads is an `ExplainedSpread`. An
  independent reference (`tests/scripts/pnl_explain_reference.py`) writes the fixture the
  tests read, and a real bond's residual, from the library's own yield, DV01 and
  convexity, is of the third order in the yield's move.
- **Breaking:** `KeyRateProfile::to_key_rate_durations` is removed.
- **P&L since a desk close** (`pnl_since_close`). For each position, it is the
  value now less the value at the close, plus the cash owed in between:
  `face held through × (dirty price now − dirty price at the close + entitled
  cash) / 100`. A value is face × dirty price / 100, the net dirty value the
  limit evaluator reads; the cash is convex-bonds' `entitled_cash`.
  - The face held through is the smaller of the two sizes, on the side held at
    both. There is no trade price, so a position added since the close,
    removed, or now on the other side has no P&L; nor does one unvalued at the
    close or now, or whose cash could not be projected. Each says why
    (`NoPnlReason`), and the total leaves it out (`excluded_count`).
  - Sums are exact through `BoundedDecimal`; only each reported amount is
    rounded. An amount too large for a `Decimal`, or not zero but too small to
    show as one, is refused rather than erased.
  - `HoldingSinceClose::needs_entitled_cash`: whether a position's P&L reads its
    cash, so a caller projects only that.
  - `pnl_total_since_close` gives the same total and `excluded_count` without
    rounding each position's amounts, for a stream that shows the total alone.

### convex-ffi

- **A yield-yield asset swap spread is refused** on its spread type, in one currency or across
  two: it needs rates conventions and curves of its own, and the C ABI takes one curve and no
  convention.
- **A fixed, callable or sinking-fund bond with a `face_value` other than 100 redeems at that
  face,** as does one from Excel's `CX.BOND`. It redeemed at 100: a ten-year 5% bond of face
  1,000 at 99.5 yielded -8.18%, and yields 5.06%. Explicit `terms` already gave their own
  `redemption_value`.
- **A callable's OAS, option value and effective risk are corrected, at every face** (see
  convex-analytics). `convex_spread`'s effective duration and convexity are now those of
  `convex_risk_profile`; it shifted the curve's own rates, which on a semiannual curve gave a
  duration 2% lower.
- **The `put_schedule` of a callable is read, and `convex_spread` and `convex_risk_profile` price
  it at an OAS.** It was dropped without an error. A bond with puts alone has no `call_schedule`.
  **Breaking:** each entry is one date and a price, and an `end_date` is refused.
- **`convex_risk_profile`'s key-rate buckets add up to a parallel shift, and `convex_hedge`'s
  `key_rate_futures` sizes change with them** (see convex-analytics).
- **A request refused at ingress names the field refused,** as a dotted path such as
  `params.volatility`: a number out of range, an array over its field's item limit, or a bad date.
  Such refusals had no field. A request over the parser's own limits (size, depth, 4,096 items,
  a duplicate key) still has none.
- **A request that fails to decode names the field refused,** as a dotted path such as
  `position.key_rate_buckets.tenor_years`: a field unknown, missing or of the wrong type. Such
  refusals had no field. Within a scenario bump, whose `kind` chooses its fields, the path stops
  at `scenarios.bumps`.
- **An error the analytics put down to the caller's input is `invalid_input`,** as in MCP: an
  invalid input, such as a `key_rate_futures` hedge in a currency without a futures ladder, a
  settlement on or after maturity, a price the bond refuses, or a make-whole call date in its
  call protection. It was `analytics`, so Excel now shows `#VALUE!` for it where it showed
  `#NUM!`. Its message no longer starts `invalid input:`, and a `convex_yas` error no longer
  starts `YAS:`.
- `convex_risk` and `convex_risk_profile` refuse a key-rate ladder out of order or out of range,
  as `invalid_input` on `key_rate_tenors`, and `convex_hedge` a position whose buckets are out of
  order, on `position.key_rate_buckets`. `convex_risk` gave an `analytics` error, and the others
  accepted them.
- `convex_spread` and `convex_risk_profile` refuse a callable at a volatility of zero, as
  `invalid_input` on the volatility field. `convex_spread` panicked in the tree, and
  `convex_risk_profile` gave an `analytics` error.
- **Breaking: `convex_make_whole`, and `CX.MW`, return the price without accrued interest, per
  100 for any face,** as a prospectus states it (see convex-bonds). At face 1,000 it returned ten
  times that.
- **The `call_schedule` of a `make_whole` callable holds its par call,** and is empty if it has
  none. Excel's `CX.BOND.CALLABLE` and the Java builder take one with no call too.
- **`make_whole_spread_bps` is read whatever the `call_style`,** for a make-whole call before the
  first call date. It was dropped unless the style was `make_whole`.
- **Breaking:** `convex_bond_from_json` refuses a callable with no call, put or make-whole spread,
  and a `make_whole` one with no spread, which was read as zero.
- **`convex_yas` returns corrected yields, Z-spreads and accrued days** (see
  convex-analytics).
- **`AssetSwapPar` and `AssetSwapProceeds` return corrected numbers** from `convex_spread`,
  and `ASW` and `ASW_PROC` from `CX.SPREAD`. Both read the clean price as 100 times itself:
  a ten-year 5% bond at 90 over a flat 4% curve gave -107,918 bp par and -1,212 bp proceeds,
  and gives 220.5 and 241.7. The formulas changed too (see convex-analytics).
- **A sinking-fund bond its contract cannot build is refused at `convex_bond_from_json`,**
  such as sinks out of date order or a sink of nothing, with the contract's reason.
- **The cash flow route refuses where the bond's checked cash flows do,** such as a
  sinking-fund bond settled before its issue date, rather than panicking.
- New C export `convex_changes_since(cursor)`: the names and handles whose
  resolution changed after a registry generation, from a 4,096-entry log.

### convex-mcp

- rmcp 3.17 (was 1.7). The server speaks the MCP versions up to 2025-11-25. Version 2026-07-28
  has no sessions, and a client's bonds and curves live in its session, so a client that asks
  for it is answered with the supported versions.
  - Arguments a tool cannot read come back as a tool result with `isError`, not as a protocol
    error, so a model sees what to correct.
  - Over HTTP, a request body over 4 MiB is refused with 413.
- **`compute_position_risk`'s key-rate buckets add up to a parallel shift** (see
  convex-analytics). Its default ladder is [2, 5, 10, 30], on which every bond's buckets move, and
  the `KeyRateFutures` hedges sized from them.
- **A bond with a `face_value` other than 100 redeems at that face** (see convex-bonds).
- **A callable priced or risked from an OAS, and `make_whole_call_price`, return corrected
  numbers** (see convex-ffi). **Breaking:** the make-whole price is without accrued interest.
- `par_call_date` on an inline bond is the date its make-whole period ends.
- `propose_hedges` and `propose_book_hedges`, refusing a call in which no strategy produced a
  proposal, give the reason each strategy was skipped, in the message and as
  `skipped_strategies` in the error's `data`. They gave the names alone.
- **Server tools, behind the `server-tools` feature.** Started with `--server-url`, the server
  also reads market data from a Convex server and proposes overrides to it:
  `curve_definition`, `market_data_set`, `active_overrides` and `propose_override`.
  - The token comes from `CONVEX_SERVER_TOKEN`. The URL is https, or http to a loopback
    address, and no redirect is followed.
  - They run over stdio only; `--http` with `--server-url` is refused.
  - `propose_override` only proposes, through the route that never commits, and no tool
    approves.
  - Records come back as the server wrote them. A list holds at most 256 entries beside its
    total, and a frozen set returns its counts and the values asked for.
  - A refusal carries the server's code, status and `retryable`; a failed proposal names its
    idempotency key.

  See [Server tools](crates/convex-mcp/README.md#server-tools).

### convex-server

- **An override that would break a Live curve is refused.** A mistyped rate took away the curve,
  and the price of every bond on it, until the override was ended. Setting, proposing or approving
  an override the curve group cannot be built with is now `OVERRIDE_BREAKS_CURVE` (422), naming
  the instrument the fit stopped at. A group that is already broken refuses nothing, so a curve can
  be repaired one value at a time.
- **`POST /api/v1/market/overrides/trial` shows what an override would do to the Live curves,**
  without it and with it, and sets nothing. Needs the grants reading the curves does. See
  [Trying an override](docs/MARKET-OVERRIDES.md#trying-an-override-on-the-live-curves).
- **`GET /api/v1/runtime/curves` shows the curves Live results are priced on.** For each group of
  the set the runtime reads: whether results are priced on it, and why not, which only the log
  said; each node's source and value, the override in force beside it, what the curve is built on
  and gives back, and why a node was left out; the rates it is without; and each curve's zero
  rates, discount factors and three-month forwards to draw. A group whose build failed still
  lists its nodes, so the value that broke it can be found. It needs market data and whole
  curve, observable and source grants. See
  [Reading the curves](docs/CURVE-DEFINITIONS.md#reading-the-curves).
- **The desk demo's curves are fitted to SOFR futures and swaps.** Its discount curve is built
  Live from a one-week swap, twelve three-month futures and swaps from 4 to 30 years, and its
  SOFR curve is read off it. Three investment grade bonds are on a Z-spread to it, so an
  override of a future or a swap moves them, their clients' prices and P&L at once.
  - It settles the next business day, so a run keeps its curves past midnight UTC, and it opens
    with the SOFR fixings published by its launch.
  - `convex-feed-sim` posts the futures' prices, their convexities and the swaps' rates, each named
    in its feed file's `curve_quotes` with its opening value and what a basis point of rates moves
    it. It posts no curve revisions, so `GET /api/v1/curves` gives the curves stored at the launch.
- **A late fixing no longer costs a desk its prices.** A rate past its publication hour and not
  held left the Live curves that observe it `Indicative`, so the bonds on them failed, and failed
  every floating rate note and configured swap that reads it. The rate that stood in before the
  hour now stands in until the late one is held, or until the index's next observation falls due,
  and the curves keep their quality. A fixing posted before its hour is read at once.
  - `GET /api/v1/runtime` lists each late rate in `late_fixings`, with its index, date, the time
    it was due and what stands in for it. The log warns once for each, and readiness does not
    depend on them.
  - A frozen set's curves are still `Indicative` while a rate they observe is late. A floating
    rate note's measures, and those read from a configured swap, are `Indicative` while a rate is
    carried, as before.
  - The desk demo's SOFR is due at 13:00 UTC, when the feed publishes it. See
    [late rates](docs/CURVE-DEFINITIONS.md#late-rates).
- **A request that prices now reads the curves the Live runtime built.** A quote, a batch, the
  calculator and a request for quote that name no `known_at` priced on the stored revision of
  a curve the runtime builds, so an override of one of its nodes moved the Live spread and
  not the price a client was quoted. They now read the build the runtime's results are valued
  on, a calibrated group's last fit included, whichever configuration they name. Where Live
  has no such curve the request is refused with `MISSING_INPUT`, and no stored revision stands
  in for it. The version recorded names a build held in memory, which cannot be read back. A
  request that names a `known_at`, and `GET /api/v1/curves`, still read the store. See
  [Live curves](docs/CURVE-DEFINITIONS.md#live-curves).
- **A callable or floating rate note is priced on fitted curves,** in Live and by a request.
  It was refused with `UNSUPPORTED_CONVENTION` where a curve it reads was calibrated. See
  [Live curves](docs/CURVE-DEFINITIONS.md#live-curves).
- **`GET /api/v1/market/sets/curves` builds the groups a group is built on too,** at the set's
  one instant, and returns all their curves. A set that did not select one of them when it was
  frozen is refused with `CURVE_GROUP_NOT_SELECTED`, naming it. The admin's Sets page shows each
  capture and the curves it was fitted on. See
  [frozen market data sets](docs/MARKET-DATA-SETS.md#routes).
- **`GET /api/v1/market/sets/index-levels`** gives an inflation curve of a frozen set by month:
  each level, published or projected. See
  [frozen market data sets](docs/MARKET-DATA-SETS.md#routes). `inflation_index` and
  `inflation_index_level` records are committed with `POST /api/v1/reference/transactions`, and
  the admin lists them.
- **A EUR curve under USD collateral is built from a frozen set and Live,** fitted from the
  EURUSD spot, FX forwards and €STR/SOFR basis swaps beside the USD and €STR OIS curves in
  one calibrated group, or in a group of its own over theirs. A tick of the spot alone fits
  its group again. See
  [curve definitions](docs/CURVE-DEFINITIONS.md#curves-under-another-currencys-collateral).
- **A bond can be quoted by a yield-yield asset swap spread** (`asset_swap_yield_yield`)
  against the pricing configuration's [dated swap](crates/convex-server/README.md#the-dated-swap),
  a rates convention priced from each bullet's settlement to its maturity. The compile
  checks the swap against its index, its currency and the configuration's curves.
  `asw_yield_yield_mid` and `dated_swap_rate_mid` are published for a plain bullet when the
  plan asks for them, and the calculator and `GET /api/v1/quotes/:id` report them, scoring
  the quote 75 when they fail. A level over a swap that is not priced is refused with the
  swap's reason: a missing fixing is `MISSING_INPUT`. The showcase seed holds a SOFR index,
  an OIS convention and the dated swap.
- **Breaking:** `BondQuoteOutput` gains `asw_yield_yield_mid` and `dated_swap_rate_mid`.
- **A bond can be quoted by a cross-currency yield-yield asset swap spread**
  (`cross_currency_asset_swap_yield_yield`), over the dated swap and the configuration's
  [cross-currency basis swap](crates/convex-server/README.md#the-cross-currency-basis-swap).
  The calculator, `GET /api/v1/quotes/:id`, `POST /api/v1/quote` and an RFQ price it, and
  the first three report `xccy_asw_yield_yield_mid` and `xccy_funding_leg_basis_mid` for a
  plain bullet whenever the configuration names the basis swap. When one fails, the quote
  scores 75. `x-convex-curve-versions` lists the basis swap's curves too.
- **An RFQ's price lists the curves its own level read,** not every curve its batch did.
- **The showcase seed swaps its USD bonds into EUR:** a €STR index, a €STR/SOFR basis
  convention, a €STR projection and a EUR curve under USD collateral, all synthetic. Its
  live configuration needs the two new curves fresh. **Upgrade:** re-seed the store.
- **The `asw_*` measures, and prices taken from an `asset_swap_par` level, are corrected.**
  **Upgrade:** between coupon dates a bullet's move by tens of basis points, and a
  sinking-fund bond's by up to hundreds (see convex-analytics).
- **A sinking-fund bond's `factor`, and all that is read from its price, are corrected**
  when settlement falls between a sink's date and the date it is paid (see convex-bonds).
  **Upgrade:** with 10 of 72.7 sinking on a Saturday and paid on the Friday, a price of 95
  settled that Friday yielded 2.49%, and yields 7.94%. Other settlements do not change.
- **A rule, a desk level and the calculator take `asset_swap_proceeds`,** a proceeds asset
  swap spread over the configuration's swap curve, for a fixed bullet.
- **`POST /api/v1/market/overrides/propose`** takes the override `PUT`'s body and headers and
  always opens a proposal, answering 202: under local development too, and under a policy that
  would commit at once. It refuses a target whose open proposal could still be approved
  (`PROPOSAL_OPEN`), and an idempotency key a commit was made under.
- **An expired override is named by no `If-Match`.** A new override of its target, through
  `PUT` or the propose route, sends none, as for a first. **Upgrade:** a client naming the
  expired version gets 409 `VERSION_CONFLICT`.
- **Under local development any caller approves or withdraws a proposal,** since requests carry
  no identity there. Only the proposal's age is checked.
- **`GET /api/v1/reference/masters/record?key=&version=`** reads one listed resource's current
  record, or the version named, with its `key`, under the listing's access. A missing resource
  or version answers 404.
- **`GET /api/v1/reference/masters/versions?key=&from=&limit=`** reads one listed resource's
  versions, oldest first, at most 100 a page, 16 MiB and 524,288 JSON values; `next_from`
  resumes.
  `key` is the resource's key in JSON, as its listing names it. A kind with routes of its own
  is refused with 400, a page from past the last version answers 404 as a missing resource
  does, a missing version answers 503, and access is the listing's.
- **`GET /api/v1/reference/masters/:kind` items carry their `key`** beside each record. A
  reader that ignores unknown fields needs no change.
- **`GET /api/v1/reference/calendars/holidays?calendar_id=&version=&year=`** reads one
  calendar version's weekend days and holidays in a year, as pricing reads them, compiled or a
  stored table. `from` and `until` are the dates of the year it covers. A year it does not
  cover, or a compiled calendar's holiday data does not reach, is refused, and the caller
  needs the source the calendar names.
- **Calendar changes are approved.** A calendar is written through
  `PUT /api/v1/reference/calendars`. With no policy in force, one reference writer proposes it
  and a second, who must be a person, approves it through `.../calendars/approve`; `.../withdraw`
  closes a proposal, and `GET .../calendars/proposals` lists the open ones. What commits is the
  definition as proposed. A policy for `{"governed_kind": "calendar", "scope": "reference_data"}`
  can make it one step. `POST /api/v1/reference/transactions` and `/api/v1/reference/import`
  take a calendar only where its rule commits it at once for the caller, as under local
  development; elsewhere they refuse with `APPROVAL_ROUTE_REQUIRED`. **Upgrade:** under
  required access, a calendar write that committed before now waits for a second reference
  writer, so a deployment with one needs a second, or a one-step policy. The offline
  `convex-core-inputs` importer is outside approval. See
  [Calendars](docs/MARKET-OVERRIDES.md#calendars).
- **A floating rate note carries the latest fixing due** for a fixing awaiting publication
  that its projection curve starts after, such as Friday's SOFR over a weekend on a curve
  built Live, rather than failing. A term coupon carries when its reset starts before the
  curve. The snapshot pins the fixing carried, until the awaited fixing is held, and each
  of the note's measures is no better than `Indicative` meanwhile; the result keeps its
  inputs' quality, and a Live result expires when the index's next observation falls due,
  since the fixing carried moves then. The desk demo builds its SOFR curve Live too. See
  [Live curves](docs/CURVE-DEFINITIONS.md#live-curves).
- **A snapshot pins a floating rate note's fixings for its valuation's settlement:** the
  coupons a holder settling then is owed, observed by the snapshot's date. A runtime
  settling before a coupon is paid, valued after it, now holds that coupon's fixings,
  where it failed with missing market data; a missing one makes it `Invalid`. A
  checkpoint committed by an earlier build, for a runtime holding a note whose
  settlement and snapshot date fall in different coupons, rebuilds to another snapshot,
  so its recovery reports a conflict.
- **Assembly reads a snapshot's fixings in one store read, and those it carries in a
  second**, where it read each on its own. For a Live selection it builds each floating
  rate note's observations once for each date and settlement, where it built them at
  every tick.
- **A floating rate note valued on a snapshot assembled for another settlement is
  `Invalid`:** a fixing it reads that the snapshot does not hold is missing, as one the
  snapshot holds missing is. It reads a fixing awaiting publication only when the
  snapshot holds it.
- **A floating rate note's quality judges only the fixings it reads:** its index's on the
  dates observed by the valuation date for the coupons owed at its settlement, and the
  one it carries. A fixing that only another note on the same index observes, missing,
  no longer makes it `Invalid`, and no longer values it again in Live when it changes.
- **A runtime builds and fits fewer curves for each quote.** A Live tick no longer builds its
  curves to check its snapshot before it builds them to value on. A Captured or Replay runtime
  on a stored configuration fitted its calibration captures again at every event, and now
  values on the fits its plan holds. Results do not change.
- **A Live runtime builds curve groups on other groups' curves.** Linked groups are built in
  one job, each after those it is built on, and land together. A value builds its own group and
  those built on it, and leaves the rest alone, so an FX tick fits the EUR curve under USD
  collateral and not the USD and EUR curves. A group that fails takes those built on it with it.
  See [Groups built on other groups](docs/CURVE-DEFINITIONS.md#groups-built-on-other-groups).
- **A Live runtime fits calibrated curve groups.** It fits each group off its loop, once
  for each build, and its ticks price on the last fit while the next one runs. Each group
  has its own capture, so a tick in one leaves the others and their bonds alone. A runtime
  fits none once it outlives its settlement date. `convex_curve_build_seconds{path="live_fit"}`
  times each fit, and `convex_live_capture_age_seconds` records how old each capture a tick
  prices on is. See
  [Calibrated groups](docs/CURVE-DEFINITIONS.md#calibrated-groups).
- **A Live runtime builds its curves from observations.** Where its plan pins no curve,
  it builds each curve group of the set `market_data_set_id` names that its curves come
  from, from the observations posted to `POST /api/v1/market/observations`, again on the
  group's `rebuild` trigger, and prices on them. Each result names the version of each
  curve it read. A group that cannot be built fails only the bonds on its curves.
  `convex-feed-sim` posts the quotes the desk demo's curves are built from. See
  [Live curves](docs/CURVE-DEFINITIONS.md#live-curves).
- **Market data rules and source fallback.** A `market_data_rule` says how old an observable's
  values may be, for one source, every source or every observable, before they are stale. A
  market data set reads each observable through a fallback chain of up to 8 sources, and
  leaves it missing, or takes a stale value, when none holds a fresh one. **Breaking:** a set's
  `observations` selector names `fallback` in place of `source`. See
  [MARKET-DATA-RULES.md](docs/MARKET-DATA-RULES.md).
- **A book's close can be read back to its levels.** Where `market_data_set_id` names a desk
  close set, each close freezes that set's values and names the version in
  `market_data_set`.
  Frozen sets are signed off, copied into control sets and built into curves through
  `/api/v1/market/sets`. See [MARKET-DATA-SETS.md](docs/MARKET-DATA-SETS.md).
- **The scheduled closes of one day value one reading of the Live results.** Each book read
  its own before.
- **Market overrides and approval.** `PUT /api/v1/market/overrides` sets a value in place of
  an observed one until it expires, and `/api/v1/approval-policies` says which changes need
  a second person. New roles and codes are in
  [MARKET-OVERRIDES.md](docs/MARKET-OVERRIDES.md) and [ACCESS.md](crates/convex-server/ACCESS.md).
- **Desk marks survive a restart.** `POST /api/v1/market/levels` saves each mark as an
  override until its set's next weekday cutoff. `GET` gives each mark's `expires_at`.
- **Breaking: `desk_level_source` needs `market_data_set_id`**
  (`CONVEX_MARKET_DATA_SET_ID`), naming a stored market data set with purpose `live` or
  `desk_close`.
- **Breaking: an access policy cannot grant one identity both `trader` and `controller`.**
- **`CONVEX_CONFIGURATION_ID` is read.** It was refused as an unknown variable.
- **`convex-feed-sim` leaves the desk's marks alone.** Its feed file drops `level_source` and
  `levels`.
- **A large document of up to 65,536 distinct identities passes its access scope**, so a
  1,024-node curve definition commits through `POST /api/v1/reference/transactions` and
  lists through `GET /api/v1/reference/masters/curve_definition`. The bound covers
  reference commands, imports, receipts and master listings, stored snapshots and results,
  and books, where it was 1,024. Every other request keeps 1,024.
- **The seed importer (`convex-core-inputs`) admits each command through the engine**
  before committing it.
- **An observation posted in the millisecond its definition or binding commits is
  admitted.** It was refused as `UNKNOWN_KEY` or `UNBOUND_SOURCE`, because the batch was
  judged at a time truncated to the millisecond.
- **Rates-family observations.** `POST /api/v1/market/observations` admits a batch of 1 to
  256 schema 2 quote events, whole or not at all, when each event's key has an observable
  definition in force at its source time, its source has a binding at the version it
  names, and its sides and units are the definition's (422 `OBSERVATIONS_REJECTED` with
  row codes otherwise). 202 returns each event's assembly outcome, so a repeat reads
  `duplicate` and an older sequence `out_of_order`. `GET /api/v1/market/observations`
  reads each source's last value of a key. At most 4,096 (key, source) pairs and 8 sources
  a key are held, in memory only. See [MARKET-DATA-KEYS.md](docs/MARKET-DATA-KEYS.md).
- **Access: an `observable` resource kind.** A body's `market_data_key` is scoped like an
  instrument, and a read of observations by the key and source its query names; a grant
  may name each of the seven resource kinds.
- **The market data adapter and stream adapter carry an `observation` record kind** (one
  schema 2 event), sent in batches of up to 256 events and 1 MiB, envelope included, and
  acknowledged with 202. An observation too large for a request alone is refused before
  anything is sent. An event the 202 reports `invalid`, `recovery_required` or
  `capacity_exceeded` is listed by line in the result's `unapplied` and left out of
  `acknowledged`, in a failure's count too; the load goes on, its status is `not_applied`
  and the command exits 1. The stream adapter lists them on the frame's `streaming` event
  by their place in the frame. A stream subscription may list `observations`; an image
  must cover each.
- **The showcase seed holds its curves' market data keys:** a `curve_value` observable for each
  supplied node, bound to the curves' synthetic source.
- **Callables on their workouts, perpetuals and floating rate notes now explain on `/pnl`.**
  A close records each position's risk in the level it is quoted on: `risk` is
  `{"kind": "yield", "yield_type": "to_maturity" | "to_worst", "yield_mid", …}`,
  `{"kind": "discount_margin", "discount_margin_mid", "cs01_mid"}` or
  `{"kind": "unpublished"}`. A database holding a close stored in the earlier shape is
  replaced: such a close no longer reads. A callable or perpetual splits on its yield to
  worst; a note's spread part is its margin's move by its CS01 (`spread_type`
  `discount_margin`), with no rates part. Across a settlement roll only a yield to
  maturity has a rolled price. A book's DV01 and duration limits now read its workout
  callables and perpetuals, and its CS01 limit its notes.
- **The desk demo's curves move with rates.** Every 10 seconds the feed moves Treasury
  yields and the curves by the same move; credit still moves each second. A bond's Z-spread
  now moves with credit rather than taking the whole yield move, so the book screen's P&L
  splits into rates and spread. A run still stops after 23 hours, now because the runtime
  settles on one date.
- **The desk demo runs on Windows.** Its server settings name the database and the desk
  app with forward slashes (a backslash path was a bad TOML escape, so the server refused
  them), and its build finds `npm` as `npm.cmd`.
- **The desk demo waits on runtime health** until every bond is valued, and only then
  reads the results to name any that are not.
- **The desk demo** (`deploy/desk/demo.py`): one command builds and runs the server live
  on a synthetic seed of every product the desk quotes, with the desk app, a market feed
  and the RFQ and BMS simulators, after activating the configuration under a fixture that
  asserts every bond's opening quote. See `deploy/desk/README.md`.
- **`convex-feed-sim`**: a synthetic market that moves rates and credit together, posts
  priced bonds' mids and publishes SOFR fixings as they fall due.
- **`convex-config` validates against the database's fixings.** It validated with none,
  so a document holding a floating rate note with a fixing due by a fixture's cutoff
  could not be validated, staged or activated offline (`INVALID_FIXTURE_INPUTS`).
- **Perpetuals.** A fixed-coupon callable perpetual is stored with its perpetual
  terms and no maturity date, and valued in Live, at request time, in the
  calculator and in RFQs, by price or by yield to worst.
  - It is quoted to each call through the model's horizon and to perpetuity, mid
    only. An RFQ is priced at its Live mid.
  - The calculator lists each call through its `horizon`, then the perpetuity,
    and the worst. Its `g_spread_mid` is over the rule's set where the worst is,
    the longest security for the perpetuity.
  - A commit is refused with 400 when the library does not build the perpetual,
    when a bond has both a maturity date and perpetual terms or neither, and for
    any term a fixed-coupon perpetual does not carry.
- **Sinking-fund bonds.** A bond stored with mandatory sinks is valued in Live,
  at request time, in the calculator and in RFQs.
  - A price is quoted per 100 current face. `market_price`, the calculator's
    `price` and a Live quote by price are converted to per 100 original face at
    the factor on the settlement date.
  - Every price in a reply is per 100 original face, which is what the book
    values. Quote and calculator replies carry `factor`; per 100 current face
    is the price divided by it.
  - An RFQ's clean price is per 100 current face, as the client trades it, and
    its record carries `factor`. Its face and the limit check stay in
    original face.
  - A sinker is quoted mid only, so a two-way width on its rule is refused.
  - Its calculator workout is its yield to maturity on the sinking cash.

- **Desk closes and P&L since the close.**
  - `POST /api/v1/books/:book_id/close` records each position of the book and
    its value from the current Live results, read as limit status reads them:
    the clean price mid and accrued as quoted, and the instrument version priced,
    or why it has none. Each valued position also records the yield risk its
    result published (`ytm_mid`, `dv01_mid`, `convexity_mid`, and `cs01_mid` and
    a Z- or else G-spread when it has them), or that it published none. The
    close also records the runtime's settlement date, the snapshots read and
    each curve version their results read. It needs the `trader` role's new
    `BookClose` action, and a book is closed at most once a UTC date.
  - `GET /api/v1/books/:book_id/close` and `.../close/versions/:version` read a
    close.
  - `GET /api/v1/books/:book_id/pnl` gives P&L since the latest close. Each
    position is listed with its P&L on the face held through, cash included,
    or why it has none, and the total leaves those out and counts them.
  - Each P&L, and the book's, is explained (`explain`) by the risk the close
    recorded: carry, rates, spread, convexity and a residual that add to it
    exactly, through `convex_portfolio::pnl_explain`. Across a settlement roll
    the carry's rolled price is priced on the close's yield. A position whose
    close recorded no risk is all residual, `no_risk_at_close`; a face added or
    removed is a `position_change`, valued now. The `book` topic's P&L stays the
    total alone.
  - A database holding a close stored before the risk and curve versions were
    recorded is replaced: such a close no longer reads.
  - `[books] close_time_utc` takes a close of each watched book at that UTC
    time, Monday to Friday, and none late.
  - **Breaking:** at most 64 books are watched, those with a non-empty limit
    set or in force with a close. The limit set route's
    `LIMITED_BOOKS_EXCEEDED` is now `WATCHED_BOOKS_EXCEEDED`, shared with a
    first close and with a book snapshot that revives a retired, closed book.
  - Measured: a close of 1,000 positions takes 25.2 ms and records 467 KiB of
    positions (15.3 ms and 189 KiB before it recorded their risk). P&L,
    explained, takes 8.4 ms, and 22.4 ms across a settlement roll with each
    rolled price priced (5.4 ms and 11.9 ms before).

- **Book summaries: the `book` topic.** `subscribe_books` follows up to 64
  books' `book_summary` messages: each book's latest on subscribing, then each
  later one, at most four a second a book, the last of a burst always sent.
  - The limit monitor builds each from its evaluation of the book: its risk
    (`BookRisk`), its P&L since its latest close as `GET .../pnl` totals it, and
    each limit's status, value and utilisation of the moment.
  - The monitor now watches each book in force with a close, as well as each
    with a non-empty limit set, and rereads a book when its close commits.
  - A summary needs what P&L needs: `BookRead` on the book and every instrument
    it holds, a limit names or its close holds; without them the session gets
    a `FORBIDDEN` error in its place.
  - A session may hold 4,288 topics (was 4,224), the 64 more for this topic.
  - Measured with 64 books of 256 positions and 64 limits: a monitor pass takes
    84.8–86.5 ms with summaries, against 83.6–88.1 ms before, and 92.0–93.7 ms
    with every book closed.

- **Requests for quote.** `POST /api/v1/rfqs` takes a source's batch of up to 64 requests
  (128 KiB) and answers each: accepted and priced, a retry of one received before, or
  refused with a code. Each is priced at receipt from the bond's Live level through its
  rule's stage, at the rule's width for its size scaled by its client tier's factor in the
  active configuration, on the desk side the client trades on; a bond without a width is
  priced at the mid, flagged, and one that cannot be priced is recorded with the reason for
  the trader to price. It is checked against its book's limits as if done.
  `POST /api/v1/rfqs/:rfq_key/quote` and `/pass` are the trader's;
  `POST /api/v1/rfqs/:rfq_key/outcome` the source's. `GET /api/v1/rfqs` lists the open
  requests and `GET /api/v1/rfqs/:rfq_key` one request's entries. At most 256 are open; a
  deadline expires one once, and a restart expires every one left open. `done` changes no
  book. Every transition is an `rfq` audit entry written before it applies, carrying what
  it was made from, and retention prunes them with limit records.
- **Breaking:** two roles, `trader` (`LevelWrite`, `RfqRespond`) and `rfq_source`
  (`RfqIngest`). Marking desk levels needs `trader`; `reference_writer` no longer marks
  them. A grant may hold each of the eight roles once.
- **One audit writer.** The limit monitor and the RFQ desk take entry ids and append under
  one lock, so ids commit in order. `Server::with_limit_monitor` is now
  `Server::with_audit_records`, which composes both.
- **The `rfq` topic.** `subscribe_rfqs` with up to 64 books sends each open request on
  them, then the acknowledgement, then every recorded transition, each as the list's row
  with its entry's `record_id`. Each message is read as `GET /api/v1/rfqs` reads it, and
  checked again as it goes out if the policy changed since; one the session may not read
  is an `rfq_withheld` message naming the book. List rows carry `record_id` too, and an
  unpriced reason is cut to 512 bytes. A session's topics
  are at most 4,224 (was 4,160): 64 RFQ books beside the instruments and limit books.
- **Breaking:** an RFQ's `auto_price.level`, in its row and its `priced` entry, is a
  quote's value with its unit (`{"value": "127", "unit": "spread_basis_points"}`), not a
  bare decimal, so a spread and a yield are told apart.
- **Simulators.** `convex-rfq-sim` sends clients' requests of realistic sizes, sides,
  tiers and deadlines and reports each client's answer once quoted; `convex-bms-sim` books
  each `done` trade through `PUT /api/v1/books/:book_id`.
- **Breaking:** `websocket::ClientMessage` and `ServerMessage` are no longer public.

- **The desk app and the desk's levels.**
  - `desk_ui_dir` serves the built desk app (`desk/`: the pricing sheet and the bond
    calculator) at `/desk`, as `admin_ui_dir` serves `/admin`, under the same policy and
    startup checks.
  - `desk_level_source` names the Live plan's level source as the desk's.
    `POST /api/v1/market/levels` marks a level-quoted bond's level there as a `manual`
    quote, checked against its rule's field and its method's range. The quote ingress
    owns that source: it numbers and stamps each mark under the lock that orders every
    quote, and `POST /api/v1/market/quotes` now refuses a feed's event on it
    (`DESK_LEVEL_SOURCE`).
    `GET /api/v1/market/levels` reads back each bond's last mark. Startup refuses the
    setting without a Live runtime or when the plan reads no level, or anything else,
    from the source.
- **A browser opens the stream with its token.** A page offers `convex.v1`, which the
  server selects, and `convex.bearer.<token>`, the bearer token base64url-encoded, as
  WebSocket subprotocols, since a browser cannot send `Authorization` on a WebSocket.
  Only the stream reads it, it is removed before the handler and never echoed, and a request
  sending a token both ways is refused (400). Clients sending `Authorization` are
  unchanged.

- **A ninth callable on HW1F trees no longer stops the runtime.** A runtime plan still
  values at most 8 callables on HW1F trees, and a configuration holding more is still
  refused at validation (`TOO_MANY_CALLABLES`). But a rule, its end, or a bond revision
  committed after the configuration was checked can put more there, and the runtime
  picks that up at its next activation. Before, that stopped the whole runtime
  (`Failed`), and a restart from the checkpoint the activation saved failed the same
  way. Now the first 8 by instrument id are valued and each callable beyond them fails
  every measure with `SOLVER_LIMIT`, saying why, whatever its quote. A callable whose
  rule no longer applies is not counted, since it fails before a tree runs. In Live a
  callable that crosses the bound because another callable's rule changed is valued
  again at that tick.
  `POST /api/v1/runtime/valuation` refuses the same callables in a supplied snapshot, so
  it reproduces what the runtime published.
- **A reply on HW1F trees names its model.** A request-time reply for a callable on
  HW1F trees (the quote routes, the batch and the calculator) carries `option_model`: the
  configuration's `mean_reversion`, `volatility` and `reason`, and its `discount_curve`,
  the model an OAS is taken on.
- **A callable priced beyond its OAS bracket keeps its price measures, and the bracket
  is wider.** The OAS solver brackets -500 to 5,000 bp (was 1,000 bp), the range an
  `oas` level takes. A price whose OAS is beyond it, such as a distressed callable's,
  publishes its clean and dirty price and accrued, and `oas_mid` and the effective risk
  fail with `SOLVER_LIMIT`, saying why; every measure failed before. A solve from a price
  takes about 5–11% longer.
- **Callables by OAS.** A `pricing_rule` may quote a callable by `oas` (basis points
  over the discount curve at which its HW1F trees price it). The callable is priced at
  its OAS under `convex-optional-hw1f-v1`, publishing the OAS as quoted, the price at it
  and the effective risk. In Live its plan reads `mid_spread` as a note's margin is
  read, even beside a price, and a curve revision values it again; a callable under the
  rule whose feed sends only a price fails each measure for its missing OAS. At request
  time `GET /api/v1/quotes/:id` takes it as `level`, and still takes `market_price`. An
  OAS takes the solver's bracket (below). The rule is refused at commit for any bond but a
  callable the HW1F model values: European or Bermudan fixed-price calls, none
  make-whole, and no other embedded terms.
- **A bond whose rule no longer applies is refused at request time.** A bond revised
  after its rule was committed, so that the rule no longer applies to its terms (a
  callable under an `oas` rule revised to American calls or to a bullet), is refused with
  400 `INVALID_INPUT` (`RULE_DOES_NOT_APPLY`) by a level or a price, on the quote routes,
  alone and in a batch, and in the calculator by every method, before anything is valued.
  A callable or note was a 200 whose every measure failed, and a bullet by price was
  priced as if it had no rule. In Live each measure still fails, saying why, whatever its
  quote.
- **The calculator takes a callable's OAS**, whatever its rule, for a callable the HW1F
  model values, valued by the runtime as `GET /api/v1/quotes/:id` values it: the HW1F
  measures, the unpublished `snapshot`, `input` and `pricing_rule` (with the model it was
  valued on), and no `workouts`. A callable under a `price` or `yield` rule is valued on
  its trees at the OAS, though Live values it on its workouts. Any other callable's OAS
  is 400, and a server without a runtime refuses it (422 `UNSUPPORTED_PRODUCT`). By
  `price` or `yield` a callable is still calculated on its workouts.
- **Floating rate notes by discount margin.** A `pricing_rule` may quote a floating rate
  note by `discount_margin` (basis points over the frozen projection of its index,
  discounted on the discount curve). Live and request-time quotes value it from its
  margin under `convex-floating-dm-v1`, publishing the margin as quoted and the price at
  it; `GET /api/v1/quotes/:id` takes it as `level`. A margin is from -2,000 to 5,000 bp.
  The rule is refused at commit for any other bond, and `z_spread` and
  `benchmark_spread` stay fixed-bullet only.
- **The calculator takes floating rate notes**, by `price`, or by `discount_margin` under
  a margin rule, valued by the runtime as `GET /api/v1/quotes/:id` values them. The reply
  has the note's measures, the unpublished `snapshot`, `input` and `pricing_rule`; a
  note has no `workouts`. A server without a runtime refuses notes (422
  `UNSUPPORTED_PRODUCT`), and a margin for a note quoted by price is 400.
- A request-time level for a callable on its workouts, or a note quoted by its margin,
  outside its method's range is 400 before it is valued; it was a 200 whose every
  measure failed.
- **The calculator takes callables.** `POST /api/v1/bonds/:instrument_id/calculate`
  values a callable with European or Bermudan calls, at most 128, on its workouts, from a
  `price` or a `yield` to worst, whatever its rule quotes. It needs no runtime and reads
  no curve.
  - The reply has the workout model's clean price, accrued, dirty price and `ytw`, as
    `GET /api/v1/quotes/:id` gives them.
  - `workouts` lists each call whose notice can still be given, with its `call_price`
    and yield at the clean price, then maturity. `worst` adds the `years` to it.
  - A spread method or a settlement on a closed day is 400. An American callable, an
    ACT/ACT ICMA one, a floating rate note or another bond is 422
    `UNSUPPORTED_PRODUCT`.
- **Callables on their workouts.** A callable whose pricing rule quotes it by `price` or
  `yield` (its yield to worst) is valued on each call date and maturity: model
  `convex-callable-workout-v1`, in Live and at request time, with no option model and
  no curve.
  - From a price, it gives the yield to worst. From a yield to worst, it gives the price
    to worst.
  - It publishes `clean_price_mid`, `dirty_price_mid`, `accrued_interest`, `ytw_mid` and
    `years_to_worst_mid`. A request-time quote carries `ytw`.
  - European or Bermudan calls only, at most 128. A `yield` rule is now accepted at
    commit for such a callable.
  - These callables do not count against the cap of 8 callables valued on HW1F trees.
  - **Behaviour change:** a callable that already has a `price` rule moves off HW1F.
    It no longer publishes `oas_mid`, effective duration or convexity, or `pv01_mid`.
- **The bond calculator: `POST /api/v1/bonds/:instrument_id/calculate`.** It takes one
  level of a stored bond by any method (`price`, `yield`, `z_spread` or
  `benchmark_spread`, whatever the bond's rule quotes) and a settlement date, prices it
  as `GET /api/v1/quotes/:id` does under the approved context at `known_at`, and returns
  the router's mid measures, the G-spread over the set the rule names, `input`,
  `pricing_rule`, each `workout` with its yield and the `worst`. A fixed bullet's or
  zero's one workout is maturity. It is read-only, mid only, and reports the versions
  it read in the same headers as a quote. Fixed bullets take every method and zeros a
  price; floating rate notes are refused (422 `UNSUPPORTED_PRODUCT`). A
  body is at most 64 KiB (413 `CAPACITY_EXCEEDED`). New histogram
  `convex_bond_calculator_seconds`.
- **A pricing rule's width gives the two-way in its quoting unit.** A rule's optional
  `width` holds widths by trade size in price points or 32nds for a `price` rule, or
  basis points for a yield or spread. At request time (`GET /api/v1/quotes/:id`,
  `POST /api/v1/quote` and each batch item) it widens what the rule quotes, at the
  first size bucket: each side's level is priced as the mid's is, and the router values
  the bid and ask prices. The `pricing_rule` report adds `two_way` (`unit`, `width`, and
  the `bid` and `ask` levels). A commit is refused for a width in a unit the method
  does not quote, an invalid schedule, or a callable or floating rate note, which are
  quoted mid only. Live runtimes publish mid measures only and do not apply it.
  **Breaking:** a bond quoted by price whose rule has a width no longer takes the
  configuration's percent-of-price width.
- **A pricing rule or benchmark set with an end date is not in force after it.** A
  version with `effective.until`, committed through `POST /api/v1/reference/transactions`
  or the import, ends the rule or set at that time, which may be later than the commit.
  After it, a bond whose rule ended is quoted by price; a bond whose rule names an ended
  set is refused, naming the set, whether asked by level or by price; a compile refuses a
  rule naming it; and a Live runtime applies the end at its next activation whose cutoff
  is after the end. A rule version that has ended by its commit is not checked against
  its bond's current terms, so a rule can be ended after its bond is deleted or changed.
  `EffectiveInterval::has_ended_by` names the test.
  **Breaking:** an ended version used to fall back to the version before it, and a
  version recorded later for a past interval now ends every version after it, so a
  correction of history restates the current version after it.
- **`POST /api/v1/quote` and `/batch/price` price under the stored rule.** Each takes
  `level` in place of `market_price`. Inline terms equal to the bond's stored terms at
  `known_at` are priced as `GET /api/v1/quotes/:id` prices the stored bond, with the same
  `pricing_rule` report (and, on `POST`, the same headers). A batch reads each benchmark
  set once. **Breaking:**
  - a `market_price` request or item for a bond whose rule names a set now reads the
    set, and is refused, naming the tenor, when a benchmark has no usable Live price;
  - its report names the set's securities, so a caller not entitled to them is refused
    (403), and a batch holding such an item is refused whole;
  - a bond whose rule quotes it by a level no longer takes the configuration's
    percent-of-price bid/ask width, sent a level or a price;
  - a callable's or note's quote on these routes carries its rule's report.

  With supplied curves, or with no configuration and no runtime, no rule is read and a
  `level` is refused.
- **Breaking: the `/api/v1/portfolios*` alias over books is removed.** Write a
  book with `PUT /api/v1/books/:book_id`, and retire one with
  `POST /api/v1/books/:book_id/retire`. The alias's batch create has no
  replacement.
- **Retiring a book has effect.** `POST /api/v1/books/:book_id/retire`
  (`Idempotency-Key` and `If-Match` required) closes the current snapshot at
  the commit time. A retired book is refused by analytics by book, the limit
  status and pre-trade check, and limit proposals, approvals and
  acknowledgements (409 `BOOK_RETIRED`); a set that clears its limits is still
  taken. The limit monitor stops watching it, and a configuration compiled at
  a cutoff after the retirement (known by its `known_at`, effective at its
  `as_of`) does not find it. A snapshot written over the retired version
  revives it. A snapshot that has not started yet cannot be retired
  (409 `BOOK_NOT_STARTED`).
- **Breaking:** a reference transaction or import that writes a book is
  refused (403 `BOOKS_ROUTE_REQUIRED`); write books through `/api/v1/books`.
  One that also writes a limit gets `LIMITS_ROUTE_REQUIRED`, checked first.
- **Breaking:** the `websocket_port` setting and `CONVEX_WEBSOCKET_PORT` are
  removed. WebSockets share the HTTP listener, and a file or environment that
  still sets either fails at startup as unknown.
- **A Live runtime values up to 4,096 instruments, and one session follows them all.**
  A session's valuation cap is 4,096 (was 256). A
  `subscribe_valuations` or `unsubscribe_valuations` message lists at most 256
  instruments; more is refused with `at most 256 instruments a message`, so a session
  following 4,096 sends 16. The limit monitor keeps priced terms for twice the
  instruments a runtime values (was twice 256). Captured and Replay runtimes still value
  at most 256.
- **Breaking: `GET /api/v1/runtime/results` returns pages.** It returns
  `{results, next_after, more}`: at most `limit` results (256 unless asked, at most
  1,024) in instrument ID order, after the instrument `after`. Read the next page with
  `?after=<next_after>` while `more` is true. Pages are read at different times, so keep
  the newer record by `(runtime_id, revision)`. A bad `limit` or `after`, or another
  query parameter, is 400. The admin app and the demo frontend read every page.
- **The results route works outside local development at any width.** The access layer
  inspected its output and refused a response naming more than 1,024 resources, which a
  runtime of more than about 170 instruments passes. The route already requires wildcard
  grants on instruments, curves and sources, so its output is no longer inspected.
- **Readers no longer copy the runtime's results.** A valuation subscription, the limit
  monitor, limit status and the pre-trade check read only the instruments they need,
  and every WebSocket session shares each streamed record.
- **A valuation subscription sends current results first.** After
  `subscribe_valuations`, the session sends the current result of each listed
  instrument that has one, then the `subscribed` acknowledgement. A client no
  longer needs to read `GET /api/v1/runtime/results` to seed. Subscribing again
  to instruments already followed resends their results, which is how a client
  recovers after `RESYNC_REQUIRED`.
- **One session can follow every instrument and every limited book.** The
  per-session topic quota is now 4,160 by default and at most (was 256): 4,096
  instruments, as many as a Live runtime values, plus the 64 books the limit monitor
  watches. Before, a session following 256 instruments could follow no book.
- Clients should still keep the newer valuation by `(runtime_id, revision)`: a
  result sent at subscription can be newer than one already on its way.
- **A result too large for one 64 KiB message no longer closes the session.** It
  arrives as a `RESULT_TOO_LARGE` error naming the instrument, `runtime_id` and
  `revision`; read the result from `GET /api/v1/runtime/results`.
- The `subscribed` acknowledgement's `count` is the number of distinct instruments
  listed; a repeated id counts once.
- **Listing a book a session already follows no longer counts against its 64.**
  `subscribe_limits` used to refuse when the books followed plus the books listed
  passed 64, so listing a followed book again could be refused. It now counts
  distinct new books, as valuations do, and `subscribed.count` is the distinct
  books listed.
- **A book's recorded limit status changes can be read.**
  `GET /api/v1/books/{book_id}/limits/records?after=&limit=` returns the changes
  the limit monitor recorded for a book, oldest first, each as its
  `limit_status` message carried it, with a cursor for the next page. A reader
  following new records passes the last record id it has. It needs what status
  needs, and a record naming an instrument the caller cannot read is left out
  and counted. Without a limit monitor it answers 503.
- **A breached limit can be acknowledged.**
  `POST /api/v1/books/{book_id}/limits/acknowledgements` records that a risk
  manager has seen a limit in breach or unknown, until an expiry at most seven
  days ahead, with a note. It changes no bound. Status, the pre-trade check,
  records and `limit_status` messages carry the acknowledgement in force on each
  `breach` or `unknown` limit, as `acknowledgement`. It ends at its expiry, when
  withdrawn (`.../acknowledgements/withdraw`), or when a set version changes the
  limit. The current acknowledgements, each version and the history are read
  under `.../acknowledgements`. New codes: 409 `LIMIT_NOT_ACKNOWLEDGEABLE`,
  404 `LIMIT_NOT_FOUND` and `LIMIT_ACKNOWLEDGEMENT_NOT_FOUND`, 422
  `LIMIT_RECORD_MISMATCH`.
- **A clear hold on recorded limit status changes.** The limit monitor records a change
  to a more severe status at once, and one to a less severe status only once the limit has
  stayed less severe for `limits.clear_hold_seconds` (`CONVEX_LIMITS_CLEAR_HOLD_SECONDS`,
  default 5, 0 to 300; 0 records every change at once, as before). A value hovering at a
  bound records its breach once rather than at every crossing. Status and the pre-trade
  check are unchanged; `limit_status` messages, the records and the breach and unknown
  gauges show a breach until it has stayed clear for the hold. **Breaking:**
  `ServerConfig` gains `limits` (`LimitSettings`), so a struct literal of it needs the
  field or `..Default::default()`.
- **Limit records can be pruned after a retention period.**
  `limits.record_retention_days` (`CONVEX_LIMITS_RECORD_RETENTION_DAYS`, 8 to 3,650; unset
  by default, which keeps every record, as before). The limit monitor prunes
  `limit_status` records older than the period at start, before it records any book, and
  then hourly. It keeps every record an acknowledgement in force names, each watched
  limit's latest record since the start (hourly), and the store's last entry, so ids
  continue. A store at its 1,000,000-entry cap with a period set records again once some
  records are older than the period. `convex_audit_pruned_total` counts the removals.
  **Breaking:** `LimitSettings` gains `record_retention_days`, so a struct literal of it
  needs the field or `..Default::default()`.
- **One limit's records can be read.** `limit_id` on
  `GET /api/v1/books/{book_id}/limits/records` returns only that limit's records. A
  request reads at most 10,000 of the book's records, and `next_after` is the last one it
  examined, so a page can hold no records with `more` true; pass `next_after` on. Another
  limit's records are skipped and not counted in `withheld`.
- **A limit can carry a temporary excess.** `excess` on a limit in a set gives wider
  bounds until an expiry at most thirty days after the proposal, with a reason, through
  the set's two-subject proposal. Until it expires the limit is judged against the excess
  bounds, and status, the pre-trade check, records and `limit_status` messages show them
  as `lower` and `upper`, with `excess` naming the limit's own bounds and the expiry. Its
  approval and its expiry are recorded status changes, and the monitor wakes for an expiry
  with no tick or commit. New code: 409 `LIMIT_EXCESS_EXPIRED`.
- **Bonds can be quoted by a level.** A `pricing_rule` reference resource quotes a
  stored fixed bullet by `price`, `yield`, `z_spread` or `benchmark_spread` to one tenor
  of a `benchmark_set` of Treasuries. `GET /api/v1/quotes/{id}?level=` prices it from a
  level at request time. A Live runtime prices it from its own quote under the rule: the
  level is a `mid_yield` or `mid_spread` quote, a `manual` one is the desk's mark, and a
  tick on a benchmark reprices exactly the bonds quoted to it. `g_spread_mid` is
  published for a bullet whose rule names a set it matures within.
- **Curves built from a frozen set, and Live's, read the published rates they observe.** A
  fixing posted to `POST /api/v1/analytics/fixings` is read by the next Live fit and by a set
  frozen after it. A frozen version's curves are unchanged by one recorded after the freeze; one
  posted with an earlier `recorded_at` does change them. A build whose rate is due and not held
  answers `SET_CURVES_NOT_BUILT`, naming the index and the date, unless the group projects it.
  See [published rates](docs/CURVE-DEFINITIONS.md#published-rates).

### convex-engine

- **`PricingEngine::trial_override` tries an override on the curves the Live runtime builds,**
  without setting it. An `OverrideTrial` gives each curve group the override moves without it and
  with it, and the `BrokenCurveGroup` it would leave without curves.
- **A callable on HW1F trees and a floating rate note are valued on a calibrated curve,** which
  was refused. They read each curve as the snapshot built it, from a stored recipe or a
  capture, so stored curves give the values they did. A curve held only as sampled zero rates
  is still refused. A note's margin and risk, and a callable's OAS and risk, on a curve fitted
  to a swap, futures and longer swaps agree with
  `tests/scripts/fitted_curve_bond_reference.py`.
- **Breaking:** `RuntimeHealth` gains `late_fixings`, the rates past their publication time that
  the Live runtime's curves, notes and configured swaps do without, each a `LateFixing` with the
  `FixingStandIn` it is valued on. `AwaitedFixing` gains `stand_in`.
- **Breaking:** `CurveInstanceError::MissingFixings` holds the fixings that refuse a build as
  `missing`, and `FixingsNotEntitled` as `not_entitled`. Each gains `also_late`, every other late
  fixing. Their messages name only those that refuse the build, as before.
- **`PricingEngine::request_cutoff` gives a request its cutoff and curves.** With no `known_at`
  it takes the runtime's curve builds and the clock; with one, the store at that time.
  `request_context` takes the `RequestCutoff`, where it took a `UtcTimestamp`:
  `RequestCutoff::stored_at` reads the store. `CurveResolutionError` gains `NotBuilt` and
  `StoredOnDefined`.
- **A rate carried for one awaited is named as carried.** The rate a floating note is valued on
  until its own is published reaches the library as `FixingStatus::Carried`, with the date it is
  from. No value changes.
- **An inflation curve is built from its definition,** frozen and Live, from its index's
  published levels and the day's zero-coupon swaps. A build reads the levels published by its
  instant, and a frozen set those known when it was frozen. It names the index and each level in
  the curve's record. A curve whose latest level due is not held is indicative, and levels on two
  base periods are refused. `CurveInstances::inflation_curve_levels` gives a built curve by month.
  A committed index or level builds a Live runtime's groups again at once; a level committed
  ahead of its publication is read within a minute of it. See
  [curve definitions](docs/CURVE-DEFINITIONS.md#inflation-curves).
- **Breaking:** `Construction` gains `seasonal_factors`, and `GroupInForce::references` takes the
  date its curves start on.
- **Breaking: a definition's `Construction` holds the library's `CurveRole`,** which now has
  the inflation role. `DefinitionRole`, `PendingCurveRole` and `Construction::library_role` are
  removed.
- **A discount curve under another currency's collateral is built from definitions,**
  frozen and Live: an `fx_spot` node, `fx_points` and `xccy_basis` map to the library's FX
  forward and cross-currency basis swap helpers, each reading its curves by currency and
  collateral among those the curve depends on. FX spot counts the lag in days open on both
  of the convention's calendars, and a forward from a month-end spot delivers at month end.
  Admission refuses FX and cross-currency nodes on any other curve, any other node on such a
  curve, a node not pairing the curve's currency with its collateral's, forwards without
  their one spot, and a forward's tenor of more than 366 business days. A forward-starting
  basis swap, a reset outside the collateral currency and FX points not from spot are
  refused at build. A capture holds the FX convention's two calendars, and each forward's
  delivery is among its dates, so both cover 400 days either side. In a release build, a group of the USD and
  €STR OIS curves fits and replays in about 3 ms, and in about 32 ms with the EUR curve
  under USD collateral.
- **Nothing discounts cash on such a curve:** a request refuses it for its role, and a
  snapshot as a role or currency mismatch.
- **A calibrated group is no longer limited to 8 years of two overnight indices.** Its
  capture holds each observed index's publication rule in place of a decision for every
  fixing, so it no longer grows with each daily fixing, and the refusal of a curve
  observing more than 4,096 fixings is gone. The fit's own bound remains: a group reading
  more than 32,768 fixings, about 130 years of one overnight index, is refused with
  `ResourceLimit`. SOFR and €STR curves to 30 years build and replay. Curves, valuations
  and evidence are unchanged, but a new capture's digest, and the snapshot identity over
  it, differ from the last build's: a checkpoint committed by an earlier build, for a
  runtime holding a calibrated rate curve, rebuilds to another snapshot, so its recovery
  reports a conflict.
- **The compile checks a configuration's cross-currency basis.** Its convention has two legs
  on one calendar, each floating on an overnight index: one the dated swap's, the other in
  another currency. Its two discount curves discount the two legs' currencies under one
  collateral currency, that of one leg, and only that leg may reset its notional. Its funding
  projection curve projects the other index. Its curves are required, as every configured
  curve is.
- **A dated swap prices yield-yield asset swap spreads.** The configuration's dated swap is
  built once for each settlement and its par rate kept while its curves' inputs and its
  fixings hold. Its fixings are read as a floating rate note's, so a new one revalues the
  bonds whose swap reads it; a missing one, or one not entitled, fails only the two
  yield-yield measures, and a carried one makes them indicative. A result that read the swap names its convention,
  index and calendars. `PricingEngine::dated_swap` prices it at request time.
- **The cross-currency basis prices cross-currency yield-yield asset swap spreads.** A plain
  bullet whose configuration names one publishes `xccy_asw_yield_yield_mid` and
  `xccy_funding_leg_basis_mid`, in basis points, when the plan asks for them, and can be
  quoted by the spread. The basis swap runs from the bond's settlement to its unadjusted
  maturity, and its basis is kept while its curves' inputs and its fixings hold, so a quote
  tick prices no swap. In an optimized test build, valuing 1,024 distinct maturities again
  on a spot tick takes about 145 ms on four threads, after the curves are fitted.
  - Its funding curves and fixings are followed, not judged: a change to one values the bond
    again, and a stale or invalid curve, or a missing fixing, fails only these two measures,
    or the valuation of a bond quoted by the spread. A curve of a lower quality lowers only
    what is read from it. A curve the snapshot cannot build still fails the whole snapshot,
    as every configured curve does.
  - A result that read the basis swap names its convention, both indices and their calendars.
    `PricingEngine::cross_currency_basis` prices it at request time, and
    `RequestContext::level_pins` lists the curves one level is priced on.
  - The compile refuses a bond quoted by the spread when the configuration names no basis.
- **A price follows every curve beneath the ones it reads.** A curve can be built on another,
  which it names by its native version, and that one can be stored again under the same
  version. A running engine then kept its dated swap rates, at request time and in a snapshot,
  and a Live runtime did not value the bonds on such a curve again, whatever their measures.
  Both now read the new revision.
- **Breaking:** `BuiltCurve::from_recipe` takes the records its curve is built on, which its
  `inputs_hash` covers.
- **A fixing awaited before a calibrated projection curve starts is carried.** A dated swap or
  a floating rate note on a curve its configuration calibrates refused the observation as
  missing, since the curve's start was read from supplied recipes alone. It now carries the
  latest fixing due, marked indicative, as on a supplied curve.
- **Breaking:** the level stage takes `QuotedOver`, the curve and dated swap a level is
  quoted over, where it took the rule's curve, with the cross-currency basis swap.
  `PricingInput` gains `dated_swap` and `cross_currency_basis`, and `LevelError` gains
  `SwapRefused`, carrying the swap's own code.
- **A swap on a calibrated curve has whole periods whatever day its tenor ends on.** Its periods
  rolled back from the end after it was adjusted to a business day, so a tenor ending on a
  weekend or a holiday started the swap with a period of a few days. Some days built no curve,
  and most built none under the stub `none`. They now roll back from the end before it is
  adjusted, and keep to month ends only from a month-end start. A tenor from the 29th to the
  31st that ends in a shorter month is still refused under `none`, unless it keeps to month
  ends.
  - Curves move wherever a tenor ends on such a day: zero rates by up to 0.12 bp on an overnight
    curve and 0.5 bp on a 3M curve in the tests' group. A stored snapshot replays as it was.
  - Nine cases have the periods and zero rates of `tests/scripts/curve_swap_periods_reference.py`
    and QuantLib 1.40. A month end is the calendar's: QuantLib's overnight helper also counts
    a month's last business day as one.
  - A cross-currency basis swap whose legs would start or end on different days is refused. See
    [calibrated curves](docs/CURVE-DEFINITIONS.md#calibrated-curves).
- **A calibrated swap's pillar is its last payment as the swap pays it,** read from each leg's
  generated schedule. Broken dates were lagged from their unadjusted end, so with the lag now
  counted from the adjusted end such a swap paid after its pillar and was refused: dates ending
  Saturday 9 October 2027, with Monday a SIFMA holiday, pay on Thursday the 14th.
- **A calibrated curve reads the rates published on its own date.** A swap from spot pays first
  a rate observed on that date. No fixing was ever read, so from the hour the rate was due, a
  group whose swaps observe it built no curves until midnight. A build now reads each fixing its
  instruments observe by its date, from the index's `fixing_source`, as known at its cutoff. Its
  capture holds each and names it. See
  [published rates](docs/CURVE-DEFINITIONS.md#published-rates).
  - A group whose fits say `ForecastUntilHeld` projects its own date's rate while it is due and
    not held, and a frozen set's curves are `Indicative` until then. Under `Forecast` the build
    is refused, naming the index and the date.
  - Live fits an `immediate` or `throttled` group again at the hour a rate it projects is due,
    and within a minute of a late one being held.
  - Curves move from the hour a rate is published where it differs from its deposit: at 2 years,
    by 0.13 bp on a 3M curve and 0.26 bp on a 6M curve for each basis point. Seven cases have
    the zero rates of `tests/scripts/curve_published_fixings_reference.py`, six of them compared
    with QuantLib 1.40. A capture that reads no fixing keeps its bytes.
  - A capture names up to 1,280 inputs, from 256, so swaps that started months ago can read each
    daily rate since.
  - **Breaking:** a curve definition's `fit.swaps` no longer has a `fixing_policy`, and one that
    states it is refused. It had to equal the fit's `history`, which now says which fixings the
    swaps read. Curves do not change. Seed a store that holds such a definition again.
- **Breaking:** `SetCurves::build` is async, takes the `FixingRepository` it reads from, and
  returns a `CurveBuild`: the curves, and the fixings they await. With no repository, only
  a group whose instruments observe no fixing builds. `prepare_curve_instances`
  gives a build's `PreparedCurves`, whose `fixing_keys` the caller reads before `build`.
  `CurveInstanceError` gains `MissingFixings`, `FixingsNotEntitled` and `FixingRefused`, and
  `SetCurvesError` gains `FixingsUnavailable` and `Stopped`. `market_data_sets::on_blocking_pool`
  runs other work on a set's curves as a build runs its own.

- **A calibrated curve fits overnight index futures,** such as three-month and one-month SOFR,
  alone, beside each other or with swaps. An `ois_future` node reads its listed contract's own
  terms, and a convexity held as market data. See
  [curve definitions](docs/CURVE-DEFINITIONS.md#overnight-index-futures).
  - The node sits where the contract's last rate ends. A contract whose last rate was observed
    before the curve starts is left out, required or not, so a strip rolls with no new definition.
  - Fifteen curves have the zero rates of `tests/scripts/futures_curve_reference.py` to a
    millionth of a basis point, and a strip builds morning and afternoon on every day of a year.
  - A capture names each contract, as `futures`, its rate index, as `rate_index`, and that
    index's calendar.
  - Live builds a group again as soon as a contract of it, or the rate index the contract settles
    on, is committed. A strip rolls at midnight UTC.
  - A term rate future, `rate_future`, is still refused at build.
- **Breaking:** `InstanceRequest::references` is a `GroupReferences`, now a struct in
  `curve_instances`: `pinned`, by version, and `by_id`, each record at the version in force or
  `None`. `GroupInForce::references` returns it. A build no longer refuses two versions of a
  record named by id, since it holds one.
- **A calibrated curve carries an overnight rate it awaits from before its start.** A future in its
  window, or an overnight swap under way, reads yesterday's rate, which is published this morning;
  such a curve could not be built until then. It now takes the index's latest rate due, at no cost
  to its quality. Under `ForecastUntilHeld` a late rate takes the one before it until the index's
  next rate falls due, and a frozen set's curve is then `Indicative`. The capture holds each
  carried rate as `Carried`.
  See [published rates](docs/CURVE-DEFINITIONS.md#rates-carried-to-the-curves-start).
- **`ResolvedCalendar::holidays_in`** reads one calendar version's weekend days and holidays
  in a year, over the dates of the year it covers, as pricing reads them.
- **`PricingEngineBuilder::with_runtime_clock`** sets the `RuntimeClock` a runtime reads
  in place of the wall clock (`WallClock`): a Live runtime's cutoffs, deadlines and the
  times it stamps results calculated at follow it. Request-time valuations still read the
  wall clock.
- **Breaking:** `capture_calibration` returns a `SharedCalibration` holding its fit, and
  `replay_calibration` takes one and returns the shared `FittedCalibration`, whose
  `replay()` is the curves. A capture's section fits it once and holds the fit.
  `CurveInstances::calibrations` and `rebuild_captured_curves` take a list of them.
- **Breaking:** `replay_calibration_operation` takes the `graph_id` of the capture it runs
  on, and rebuilds every curve of the snapshot first. It refuses a capture fitted on another
  graph's curves.
- **A calibration capture may be fitted on other captures' curves.** `CapturedCurves` rebuilds
  the curves of a snapshot's recipes and captures, each capture on the curves it was fitted on,
  and refuses one that is absent or another build. `rebuild_captured_curves` and snapshot
  replay read it.
- **Breaking:** `InstanceRequest` gains `upstream`, the `CapturedCurves` a group is built on.
  `SetCurves` builds a group with every group beneath it, `SetCurvesError` gains `NotSelected`,
  `Linked` and `UpstreamNotBuilt`, and its `NotInForce` names the group.
  `ChainSelection::groups` holds each group in an `Arc`.
- **A snapshot may price on a capture fitted earlier on its UTC date.** A product or risk
  operation still replays one only at its own instant.
- **Breaking:** a Replay or Captured restart rebuilds its committed checkpoint's snapshot to
  its id or refuses the checkpoint; a Live restart still starts from no quotes.
  `SnapshotAssembler::restore` no longer retries earlier schemas.
- **`snapshot_required_curves`** adds each curve the assembly's captures pin, as it adds
  each recipe's; a snapshot still requires every curve it holds.
- **`telemetry::LIVE_CAPTURE_AGE_SECONDS`**, `CurvePath::LiveFit` and `telemetry::record`.
- **`PricingEngineBuilder::with_observation_source`** gives a Live runtime the observations
  it builds its set's curves from. A runtime that reads a set and pins no curve is refused
  without one. `market_data_sets` gains `ChainSelection`,
  `rules_in_force`, `overrides_in_force`, `override_records_in_force` and `records_under`,
  which the server used privately.
- **Breaking:** a result names each curve it read by its version alone. The curve's own
  inputs, such as its definition, group and calendars, stay on its record.
- **Breaking:** `GroupInForce::build` takes the reference date its curves start on.
- **`MarketDataAssembler::stale_from_ms`** gives the first millisecond a held value is
  stale under an age limit, by the rule `state_within` ages it with.
- **`market_data_sets`** freezes a set's values and builds a curve group from them.
- **Breaking:** `ResolvedObservation` and `OverrideVersion` move from `curve_instances` to
  `convex_ports::market_data_set`. A curve built from a set names it in its inputs as
  `dated_market_data_set`, not `market_data_set`.
- **Breaking:** `build_curve_instances` applies every override in `InstanceRequest::overrides`,
  and the caller reads those in force. It dropped the others itself before.
- **The Live runtime prices market overrides** of one set
  (`PricingEngineBuilder::with_market_data_set_id`). An override stands in for its bond's quote
  until it expires, whatever the quote's age.
- **Breaking: `InstanceRequest` gains `overrides`.** A curve build applies overrides of an
  observation or a node, and a parallel shift of a curve supplied as zero rates or spreads.
- **A bond can be quoted by a par asset swap spread** over the configured swap curve. Compile
  refuses such a rule when the configuration has none.
- **Breaking:** the level stage takes the curve the rule's method reads (`level_curve`) where
  it took the discount curve.
- **Curve instances** (`curve_instances`). `build_curve_instances` builds a group's curve
  definitions and one set of resolved values into the records pricing reads: one
  calibration capture, fitted and sealed, for its calibrated curves and the native curves
  connected to them, and a stored recipe for every other native curve, dependencies first.
  Each record names its definition's version, and the group's and market data set's when
  the build has them. Instrument dates come from the observables' rates conventions, on
  calendars that cover them, and the swap terms no convention holds from the definition's
  declared fit. Term rate futures, CDS, bond levels, meeting-dated OIS, cross-currency, FX and
  inflation nodes are accepted and refused at build with a typed `Unsupported`. A golden
  test builds the six showcase curves, the curve replay fixture, its discount view and
  1,673 cases of the library's curve pack from definitions to the same canonical recipes
  and queries, and a calibrated two-deposit curve to exactly the calibration replay
  fixture's inputs.
- **`admit_reference_command`** runs before every reference commit, the engine's and the
  seed importer's, except a retry, which returns its receipt: perpetual admission, and each curve definition's construction decoded
  strictly against the nodes' observables.
- **A snapshot requires each stored curve its configured curves are built from.** The
  assembler sets a snapshot's `required_curves` to the assembly's curves plus each stored
  dependency its records hold (`snapshot_required_curves`), and verification derives them
  the same way. Reads still start from the configured curves, so each dependency is read
  at the revision its dependant names. Such a snapshot is no longer refused as holding an
  unrequested recipe.
- **`MarketDataAssembler` is generic over its key**, defaulting to bond quotes, so
  observations are assembled with the same sequencing, duplicate and staleness rules.
  `source_count` reports how many sources supply one subject. Fields whose schema fixes
  no unit, an observation's sides, must share one: a delta that would mix two is
  `invalid` and blocks the key until its next image.
- **A floating rate note publishes its rate risk.** `dv01_mid` is the loss per 100 for a
  basis point up in its discount and projection continuous zeros together, at its
  unchanged margin, with every rate not yet published projected again; a note has no
  yield, so its DV01 is its curves'. `effective_duration_mid` is that times 10,000 over
  the dirty price. A request-time quote carries both.
  - Each risk is computed only when a plan asks for one of its measures. From a margin,
    the price and every risk asked for are one library request
    (`price_with_quote_risk`), where the margin's CS01 was a second one; from a price,
    the margin is solved first, then one request gives the risks.
  - A refused request is retried key by key, so a refused risk still fails only its
    own measures; when the margin's key prices alone, the refusal is the rate key's and
    nothing more is asked.
  - The library moves both curves on their own node grids: nodes in continuous zeros or
    discount factors, flat-forward, piecewise-constant and monotone-convex curves, and a
    zero-basis overnight view of the discount curve. On zeros with other compounding the
    two rate measures fail with the library's reason.
  - The close and the explain are unchanged: a note's close records its margin and its
    CS01, and its curves' effect stays in the residual.
- **A book's duration is its DV01 times 10,000 over its net value.** The `modified_duration`
  limit and the book summary's `modified_duration` read it. A yield-priced bond's DV01 is
  its modified duration times its dirty price over 10,000, so a book of them reads the same
  value-weighted duration as before, to rounding; a book holding floating rate notes now
  has one. A position with no DV01 leaves it `unknown` with `measure_not_computed` naming
  `dv01_mid`, where it named `modified_duration_mid`; a plan that asks for
  `modified_duration_mid` but not `dv01_mid` no longer gives a book duration.
- **Risk for the bonds that published none.** A callable on its workouts and a perpetual
  publish `modified_duration_mid`, `convexity_mid` and `dv01_mid` on the worst path at the
  yield to worst, from `quote_workout_yield_risk` and `quote_perpetual_yield_risk`; a
  request-time quote carries them too. A floating rate note publishes `cs01_mid` and
  `spread_duration_mid` in its discount margin, from the library's `QuoteRisk` at the
  margin, one more call on the same inputs and made only when a plan asks for either; it
  publishes no DV01. A refused risk fails its measures alone, a note's with the library's
  reason. `book_close::position_value` records the risk in the level each quote
  is on, and `explain_holdings` reads the same kind of level now.
- **Runtime health counts instruments:** `configured_instruments`, those the running plan
  values, and `valued_instruments`, those with a current `Complete` result of an accepted
  quality, beside `failed_instruments`. `GET /api/v1/runtime` returns both.
- **Perpetuals** are valued on their workouts under the new model
  `convex-perpetual-workout-v1` (`perpetual_valuation`), from a price or a yield to
  worst, with no option model and no curve.
  - The stored terms become the library's `PerpetualContract`: the router's
    fixed-coupon schedule to the first call, and the calls at their interval and
    price on calendar days' notice, settling as the bond's payments roll.
  - Calls are quoted through the 128th after settlement, or the last whose cash
    the pinned calendar covers within the shared 150-year bound.
  - It publishes `clean_price_mid`, `dirty_price_mid`, `accrued_interest` and
    `ytw_mid`, and `g_spread_mid` when its rule names a set: read at the worst call
    inside the set, at the nearest end for a call outside it, and at the longest
    security for the perpetuity (`level_pricing::is_g_spread_published` now admits a
    perpetual).
  - `calculate_perpetual` gives each path's yield, the worst and the horizon for
    the calculator; `PricingEngine::perpetual_g_spread` its G-spread.
  - `perpetual_valuation::admit_perpetuals` refuses a perpetual the library does
    not build (`PERPETUAL_NOT_ADMITTED`, its reason logged). `commit_reference`
    and the core-inputs import run it.
  - The snapshot valuator keeps each perpetual's valuation by version, settlement
    and quote, so a benchmark tick recomputes only its G-spread.
  - Measured (release): 20.7–20.9 ms from a price, 3.4 ms from a yield, for 128
    calls and the perpetuity. The contract builds in about 7 µs; each call's
    projection of the whole composition is the cost.
  - `PricingEngine::entitled_cash` counts a perpetual's coupons, and no principal.
  - `PricingRouter` builds no dated bond for a perpetual.
- **Sinking-fund bonds** are valued by the router on their mandatory sinking cash,
  under the new model `convex-sinking-fund-router-v1`.
  - It publishes the router's 26 measures and `factor`: the fraction of original
    face still to be paid at settlement.
  - `level_pricing::per_original_face` turns a price per 100 current face into one
    per 100 original face at the factor. `RulePricing::factor` carries the factor
    the stage applied, and `RulePricing::per_current_face` converts back.
  - The level stage prices a sinker from a yield, a Z-spread or a benchmark
    spread, as it prices a bullet.
  - `PricingEngine::entitled_cash` counts a sinker's sinks at their prices, and
    its coupons on the face outstanding.
  - Bullets keep their model, measures and snapshot ids.
- **The G-spread reads the rule's tenor basis.**
  - `PricingInput::g_spread_set` (was `government_curve`) is a `GSpreadSet`: the
    set's curve and the `BenchmarkTenor` it is read at. The level stage resolves
    that tenor once, at maturity or at the bond's average life, and the router
    reads it.
  - A G-spread is published only when its read point falls within the set's
    maturities, so `level_pricing::is_g_spread_published` now takes the
    settlement date.
  - `RulePricing::g_spread_set` replaces `government_curve`.
  - `PricingEngine::price_by_method` and `level_pricing::price_by_method` take
    the rule in force rather than its set.
  - `BidAsk::apply` gives the configuration's width only to a bond quoted
    two-way.
- The level stage and the pricing router name the maturity tenor for every
  G-spread and benchmark spread, the reading before this change. Only a bond
  maturing outside its supplied government securities reads differently, at the
  nearer security's yield (see convex-analytics).
- **Book risk from the limit evaluation.** `limits::evaluate_book` evaluates a
  book's limits and gives its risk from the same market values and aggregates:
  market value, gross market value, DV01, CS01, modified duration and key-rate
  DV01 at each tenor a position's result carries, each the value a limit on it
  reports, or why it is unknown. `pricing_router::runtime_key_rate_tenors` lists
  the tenors the runtime computes.
- **Desk closes** (`book_close`):
  - `position_value` values one position as the limit evaluator admits its
    quote.
  - `dirty_price` is the one rounding of clean plus accrued that both the
    close and now go through, through `BoundedDecimal::rounded_sum`.
  - `holdings_since_close` lines a close up against the book now, and
    `explain_holdings` adds to each the risk its close recorded and its levels
    now (its quote's yield and spread, read from `CurrentPosition::quoted`
    whether or not the quote now published its DV01 or convexity), with its
    rolled price: the close's dirty price on the close's
    settlement date, and across a roll the router's
    `PricingRouter::dirty_price_from_yield` on the close's yield.
  - `position_value` records the yield risk the quote published
    (`PositionRisk`).
  - A runtime result's `g_spread_mid` is read into its quote, and
    `snapshot::curve_versions` reads the curve versions its provenance names.
  - `PricingEngine::entitled_cash` projects one priced version's cash between
    two settlement dates. A fixed bullet or callable reads its bullet schedule,
    a zero its redemption, and a floating rate note its contract with its own
    calendars. A floater is not projected when a coupon falls between the
    dates.
  - `admit_quote` and the close share one admission of a quote's prices.
  - A snapshot and a floater's cash resolve a pinned instrument version through
    `ReferenceRepository::resolve_pinned`.

- **Pricing a trade's size.** `PricingEngine::price_for_trade` is the stage for a
  `TradeSize`: the rule's width for its face's bucket, scaled by its
  client tier's `WidthFactor`; a face past the schedule or a scaled width past its unit's
  widest is refused. `live_quote_input` reads the quote a bond's Live record was valued
  from, and `live_price` its clean price mid, under the conditions `live_clean_price_mid`
  reads a benchmark's. `RequestContext` carries the active configuration's version and
  its client tiers (`width_factor`).
- **Breaking:** `PlanSelection` requires `client_tiers`.
- **A Live result carries the quote it was valued from.** The snapshot valuation records
  the field of the bond's quote it read, the level under a rule that quotes the bond by
  one and otherwise its price, with its exact observation. It is carried through the
  valuation cache to `SnapshotValuationResult::quote_input` (a new argument of `new`) and
  `PublishedValuation::quote_input`. A refused bond reads none, and
  neither does a record whose delivery continuity was lost.
- **A request's OAS for any callable on HW1F trees.** `QuotedInput::Oas` is an OAS a
  request names whatever the bond's rule quotes. The request valuation values the callable
  on its trees and records the method on its quote (`QuoteRequirement::quoted_by`) when
  the rule quotes it otherwise; the snapshot valuation reads it ahead of the rule.
  `RuntimePlan::validate` refuses a plan carrying one.
- **The HW1F callable bound is per callable.** A runtime no longer fails with
  `RuntimeError::Configuration` when a snapshot holds more than `MAX_RUNTIME_CALLABLES`
  callables on trees. The snapshot valuation fails each measure of a callable after the
  first 8 by instrument id (`ErrorCode::SolverLimit`,
  `optional_valuation::BEYOND_CALLABLE_BOUND`) before a tree runs. The runtime reports
  it, as it does a rule that no longer applies, ahead of the inputs' quality. A Live tick
  under a new reference section values each callable that moved across the bound.
- **Callables by OAS.** The HW1F model reads a callable's rule's field when its quote
  declares it, as the workout and floating models do, and prices an OAS through the
  library's `OptionalBond` `Price`, then its risk at it; `values_own_level` counts it. Its
  input and output are `CallableQuote` (a clean price or an OAS) and
  `CallableValuation`, as the other models'. At an OAS, risk is run first and its base
  price read, so the price is run alone only when risk fails. Live reads a callable's
  OAS as it reads a note's margin: a Live compile reads its rule's field, and a quote
  declaring it is read by it, even beside a price (`PricingMethod::is_level_declared`).
- **Floating rate notes by discount margin.** The floating model reads a note's rule's
  field, as the workout model does, and prices a margin through the library's `Bond`
  `Price` with a discount spread; a margin out of range fails each measure.
  `optional_valuation::values_own_level` names the models that value their own level.
  New `RequestValuationError::Level`: a request's level out of its method's range, or
  for a bond its rule quotes by price, is refused before anything is valued (400 over
  HTTP).
- **`workout_valuation::calculate_on_workouts`**: the calculator's callables. From a
  level by `price` or `yield`, it gives the `WorkoutValuation` Live and request-time
  quotes give, and each `Workout` (maturity, or a call at its price) with its yield at
  the clean price, in date order, and the `worst`. `WorkoutCalculation::bond_quote`
  reads it as a `BondQuoteOutput`. New `LevelError::Unsupported`, for terms or
  conventions the model does not value (`UnsupportedConvention`; 422
  `UNSUPPORTED_PRODUCT` over HTTP).
- **`workout_valuation`**: model `convex-callable-workout-v1`, which values a callable
  quoted by price or yield to worst on its workouts (`WORKOUT_SNAPSHOT_MODEL`,
  `WORKOUT_MEASURES`).
  - **Breaking:** `optional_valuation::product_model` takes the bond's pricing method
    beside the bond.
  - **Breaking:** `PricingEngine::value_request` takes the `ResolvedBondReference` and a
    `QuotedInput` mark, a price or a callable's yield to worst.
  - `optional_valuation::is_runtime_product` says whether the runtime, not the router,
    values a bond at request time.
  - The HW1F cap of 8 counts only callables valued on HW1F trees.
- **`price_by_method`** (and `PricingEngine::price_by_method`): the calculator's stage.
  It prices a level by any method, against the set the bond's rule names, mid only.
  `PricingEngine::rule_in_force_mid_only` reads a rule's set from its pin without its
  width, and `QuotedInput::quoted_by` reads a value as a method quotes it. The stage's
  own result is mid only when no width applies; `price_under_rule` alone gives a bond
  quoted by price the configuration's width.
- **The level stage applies a rule's width.** `PricingRuleInForce` gains `width`.
  **Breaking:**
  - `rule_in_force` takes a `RequestPricingRule` (the pin and the width): from
    `rule_for_inline_terms`, which now returns one from its single rule read, or from
    the new `pinned_rule_for_request`, which reads a stored bond's pin at its version;
  - `RulePricing::price_width_applies` is replaced by `bid_ask` (`BidAsk`): the
    configuration's width, the rule's (`TwoWay`, each side's level and clean price), or
    mid only. `BidAsk::apply` sets the router's `PricingInput` from it.
- `PricingRouter::price_at` admits what `is_quoted_two_way` admits, with the same
  refusals as before.
- **One request-time stage for every route.** `PricingEngine::rule_in_force` reads the
  set a bond's rule pin names, once per request through `BenchmarkSetReads`, and
  `price_in_force` prices under it with the engine's shared benchmark yields. They
  replace `pricing_rule_in_force` and `benchmark_yield_cache`. `rule_for_inline_terms`
  gives the stored rule for inline terms equal to the stored ones.
  - **Breaking:**
    - `PricingRuleInForce` holds the rule's pin (`ResolvedPricingRule`) and an
      `Arc<BenchmarkSetQuotes>`;
    - `reference_at_for_pricing` and `stored_terms` return the `ResolvedBondReference`,
      with the rule pin, so the rule is read once with the reference;
    - `price_under_rule` no longer checks the rule's instrument, since the pin comes
      from the bond's own reference.
- **Breaking:** `BuiltCurve::to_points`, the older day/zero graph format, is removed,
  and with it `EngineError::CurveBuildError`, which only it returned.
- **Breaking: `MAX_RUNTIME_INSTRUMENTS` is 4,096 (was 256),** a Live plan's bound. A
  Captured or Replay plan is refused past 256 with its own reason, since each of its
  events stores every result in the checkpoint. The runtime's valuation cache is sized to its plan (it held 256, so the 257th
  valuation of one snapshot failed). A configuration's dry run sizes its shared cache
  to 4,096 and resolves a Live document within the Live bounds.
- **Breaking:** `SnapshotAssembler::resolve_with_configuration` takes the
  `SnapshotBounds` to resolve within; `resolve` and `assemble` keep the standard ones.
- Plan and checkpoint validation are linear in the instruments (both counted or searched
  inside the per-instrument loop), and so is a dry run's per-instrument work.
- **Breaking:** `PricingEngine::subscribe_results` streams shared records,
  `Arc<PublishedValuation>`, and holds two records per instrument the runtime can value
  (8,192, was 256).
- `PricingEngine::runtime_results_of` reads the current records of the listed
  instruments, and `runtime_results_page` a page in instrument ID order
  (`RuntimeResultsPage`). Both share the runtime's records; `runtime_results` still
  copies every one.
- **Breaking:** `limits::evaluate_limits` takes the time of the evaluation, which decides
  whether a temporary excess applies. It still reads no clock.
- **Breaking:** `PlanSelection` gains `levels` (`LevelQuoteSource`): where the quotes of
  bonds quoted by a level come from, and how old one may be. The compile quotes such a
  bond by its rule's field and adds each benchmark security its rule's set names, at the
  version the set pins.
- **Breaking:** `level_pricing::price_under_rule` takes a `BenchmarkYieldCache`, which
  solves each benchmark's yield once for each price; `price_in_snapshot` prices a
  snapshot's bond under the rule its reference pins, from the snapshot's benchmark quotes.
- `g_spread_mid` is a runtime measure (`snapshot::G_SPREAD_MEASURE`).
- **Breaking: a bond is judged on every curve beneath the ones it reads.** A curve can be
  built on another. When that one was stale or not valid the snapshot said so, but a bond
  priced on the upper curve was still published `Valid`, and its `live_valid_until` ignored
  the lower curve's age. The bond now takes the lower curve's quality too: outside a
  demonstration it fails until the curve is good again, as it does on a curve it names, and it
  expires when the first of them does. A cross-currency spread is refused in the same way when
  a curve beneath one of its basis swap's is not good; the bond's other measures stand.
- In a demonstration, a Live runtime repeated its tick without pause, hundreds of times a
  second, once a demonstration curve one of its bonds reads had aged out. It now values that
  bond once more and waits for the next change. Its health then reads `Demo`, where it read
  `Stale` while the tick repeated. The bond keeps its past `live_valid_until`, so a level or an
  RFQ is still refused its price as stale.
- A Live runtime wakes when any input next ages, a carried fixing moves or an override expires.
  It used to wait only for the first expiry of each bond it accepts. A bond already refused as
  stale is therefore judged again, and its failed result published again, when another of its
  inputs ages in a quiet market. A quote ages once, with the earlier of its source and receive
  times, and a curve with the earlier of its source and record times.

### convex-ports

- `MarketOverride::check_curve_target` checks an override against the observable or curve it
  replaces, found by a `TargetDefinitions`, as a commit does. `validate_request` checks what
  its request states, its expiry, note and target, before anyone has proposed it.
- **Breaking: compiled calendars are at rule version `convex-calendar-v2`,** since SIFMA's
  holidays changed. A stored calendar at `convex-calendar-v1` is refused: seed the store again.
- **Inflation indices and their published levels are reference records**
  (`InflationIndexDefinition`, `InflationIndexLevel`), one level a month, each in effect from its
  publication. An `InflationSwapConvention`, under `inflation_swap`, holds a swap's index, spot
  lag, observation lag and reading. `CurveForm::ZeroCouponInflationSwaps`
  (`zero_coupon_inflation_swaps`) builds a curve of the two. See the
  [reference master](crates/convex-ports/REFERENCE_MASTER.md).
- **Breaking:** an inflation swap observable takes an inflation swap convention on its own index,
  where it took a two-leg rates convention, and a tenor in months or years. A `calibrated` curve
  takes no inflation swap. `QuoteUnit::IndexLevel` is removed: no observable arrives in it, and a
  `fixing` is a rate. `MasterKey`, `MasterKind`, `MasterDefinition` and `ConventionSettings` have
  new variants.
- **`SnapshotCurveRecipe::dependencies`** lists the curves a recipe is built on, and
  `self_and_dependencies` their records after its own. `MarketSnapshot::same_inputs` compares
  all of them, where it compared the curve's own.
- **Breaking:** `BondPricingConfig` gains `cross_currency_basis`, a `CrossCurrencyBasisConfig`:
  the cross-currency basis swap that brings a yield-yield spread into another currency, by its
  rates convention, collateral agreement and three curves. It needs a `dated_swap`.
  `SnapshotContent` holds it resolved, a `ResolvedCrossCurrencyBasis`. Both are left out when
  absent, so other configurations and snapshots keep their bytes and ids.
- **`PricingMethod::CrossCurrencyAssetSwapYieldYield`** (`cross_currency_asset_swap_yield_yield`)
  quotes a plain bullet by its cross-currency yield-yield asset swap spread.
  `is_over_dated_swap` and `is_over_cross_currency_basis` say which of the configuration's
  swaps a method's level is taken against.
- **Breaking:** `BondQuoteOutput` gains `xccy_asw_yield_yield_mid` and
  `xccy_funding_leg_basis_mid`.
- **`ReferenceRepository::cross_currency_basis_reading`** resolves it beside the dated swap,
  whose index version one leg must pay.
- **`BondPricingConfig::curve_ids`** lists every curve a configuration names, each once.
- **`configuration_diff` names a changed dated swap or cross-currency basis.** A change to
  the dated swap alone was reported as no change. What needs a restart is unchanged.
- **Breaking:** `LevelMeasure::Spread` holds a `SpreadType`. `LevelSpread` and
  `PendingSpreadType` are removed, since the library now names every spread type a bond level
  can. The wire form and the keys are unchanged.
- **Breaking:** `MarketSnapshot::inputs` and `curve_inputs` hold every curve the named ones
  are built on, so `quality_of`, `judge` and `curve_quality` cover them.
- **Breaking:** `ConventionSettings` gains `Fx(FxConvention)`, written under `fx`: its
  currency pair, a spot lag of at most 5 days, counted on its base and quote calendars, and
  a points scale, a power of ten up to 10^8. An FX spot or forward's observable must name
  one of its own pair, in the same order.
- **Breaking:** `LegConvention` gains `notional`, a `LegNotional`: `Constant`, the default
  and left out when written, or `ResetsToFxForward`. A resetting leg is one leg of a
  two-floating-leg convention, and only a cross-currency basis swap's leg may reset.
- **A cross-currency basis swap's convention** has two floating legs, one paying the key's
  index, whose indices are in the pair's two currencies.
- **An FX spot node** sits at its settlement, with no tolerance and no clash; every other
  repriced node still declares its tolerance, now checked against its observable.
- **Breaking:** `PricingMethod` gains `AssetSwapYieldYield`, and `level_curve` becomes
  `level_curves` and `spread_curve`. `BondPricingConfig` gains `dated_swap`, and
  `SnapshotContent` the resolved swap it pins.
- **`configuration_diff` names a changed option model,** as `pricing.option_model`. A new
  mean reversion, volatility or reason was reported as no change. It still activates hot: a
  running runtime revalues its callables under it. The published configuration schema admits
  the setting, which it refused.
- **Breaking:** `PricingMethod` gains `AssetSwapProceeds`.
- **`ApprovalRule::has_lapsed`** says whether a proposal has been open longer than the rule
  allows; `refusal` reads it.
- **`ReferenceRepository::list_master_versions`** reads one master resource's versions from
  a version, ascending, at most a page. A version missing in between is refused as
  unavailable, never skipped. Both adapters implement it; others refuse it.
- **Breaking:** `SnapshotAssembly` names the `settlement_date` its snapshot is valued
  for: a floating rate note's fixings are pinned for the coupons owed then. Assembly
  refuses a request that names none; a configuration document's or runtime plan's
  assembly, which requests are made from, names none.
- **`FixingRepository::get_many_at`** resolves several keys as `get_at` resolves each. A
  store that can read them together does, as redb does in one transaction; by default each
  is read on its own.
- **Breaking:** `MarketSnapshot::inputs` judges a named fixing the snapshot does not hold
  as missing, where it left it unjudged; `InputSet::unheld_fixings` lists them, and
  `same_inputs` compares them.
- **Breaking:** `MarketSnapshot::inputs` and `same_inputs` take the fixings a valuation
  reads, as they take its curves. An instrument's input set no longer holds every fixing
  on a floating note's index and fixing source.
- **Breaking:** snapshot schema 7 is the only schema: content or a stored snapshot under
  schemas 1–6 is refused, and `MarketSnapshot::with_schema` is removed. A snapshot hashes
  each calibration capture as its own section, by digest, and writes each calendar its
  references read once. See
  [identity](crates/convex-engine/SNAPSHOTS.md#identity-quality-and-bounds).
- **Breaking: a snapshot holds a list of calibration captures,** one for each graph.
  `SnapshotContent::calibrations` and `SnapshotAssembly::calibrations`, and a configuration
  document's `calibrations`, replace `calibration`. A document may list them in any order,
  and another order is no change. Each is a `SharedCalibration`, a shared capture that
  computes its digest and checks once and holds what was built from it. The captures share
  the snapshot's bounds on curves and inputs, and hash at most 16 MiB together, which raises
  what a Live snapshot's identity may hash to 146 MiB. `snapshot::capture_of` finds the one
  that holds a curve.
- **A curve group may be built on other groups' curves.** `CurveGroupDefinition::depends_on`
  names them, and is omitted when empty. `linked_curve_groups` checks the rules between them, at
  commit and at build: each is defined, read and named, none leads back, no curve is defined
  twice, and together they fit one snapshot. A market data set selects every group its groups
  depend on.
- **`SnapshotCalibration::upstream_curves`** names each curve of another capture or recipe that
  a capture was fitted on, by ID, definition version and `inputs_hash` (`UpstreamCurve`). A
  bond is judged on every capture beneath the curves it reads.
- **`SharedCalibration::normalize`** puts a shared capture in canonical order, copying it
  only when it is out of order, so it keeps what was built from it.
- **`snapshot::is_within_curve_bounds`** says whether a snapshot holds a curve section:
  its curves required, and its curves, records and captures with their points and inputs.
  Snapshot normalization and the engine's assembly check the same bounds through it.
- **Breaking:** `UpdateFrequency` is tagged by `kind` and refuses unknown fields:
  `throttled` and `interval` take `interval_ms` (1 to 86,400,000), `end_of_day` takes
  `utc_seconds`, and `scheduled` a parsed `cron` schedule of at most 256 characters, where
  each took a duration or a string. `immediate` and `on_demand` are written `{}` in Rust.
  `NodeConfig`'s unused presets are removed.
- **A curve group's `rebuild`** says when a Live runtime builds it again; it defaults to
  `immediate`.
- **`ObservationSource`** is the port a Live runtime reads observations through: each
  chain's values under the rules in force, and a notice of each change.
- **`MasterKey::page_cursor`** is the identity `list_masters` pages after.
- **`RulesInForce::retain`** keeps the rules whose selector a predicate accepts.
- **A market data set frozen for a business date** is a master kind, `dated_market_data_set`.
  Its values are one `MarketDataSetImage` in a `MarketDataSetStore`.
- **Breaking:** `StorageAdapter` gains `market_data_sets`, `MarketDataSetDefinition` gains
  `observations` and `BookCloseDefinition` gains `market_data_set`. Stored records still read.
- **Breaking:** a market data set's ID has at most 96 characters.
- **Market data sets, overrides, approval policies and proposals** (`market_data_set`,
  `market_override`, `approval`) are master kinds. One `ApprovalRule` covers overrides,
  policies and a book's limits. `Role` and `IdentityKind` move here from the server
  (`access`).
- **`ReferenceRepository::prune_overrides`** removes superseded override versions. The
  default answers `Unsupported`; both adapters implement it.
- **Breaking:** `PricingMethod` gains `AssetSwapPar`, and `level_curve` replaces
  `reads_discount_curve`. `QuoteInput` and `SnapshotQuote` gain `market_override`, omitted
  when absent.
- **A future's convexity is an observable.** `ObservableKind::FuturesConvexity`, key
  `futures_convexity:USD.SOFR:imm.2027-03`, is the futures rate less the forward, a decimal rate,
  observed like any quote. See
  [futures convexity](docs/MARKET-DATA-KEYS.md#futures-convexity).
  - **Breaking:** `NodeDefinition` gains `convexity`, a `NodeConvexity`: `zero`, or `observed` under
    a key of the node's own contract. An `ois_future` node must state one, takes no
    `declared_spread`, and sits at its `end_date`. Any other node refuses one. Its wire form is
    unchanged where absent.
  - **Breaking:** an `ois_future` observable commits only on a contract that settles on its overnight
    index, over its month, in its currency and on its calendar, that adjusts for no convexity, and
    where neither states an end date.
  - `ObservableDefinition::check_overnight_contract` and `check_convexity_of` are those checks, which
    a build makes again.
- **Curve definitions and groups** (`curve_definition`): `CurveDefinition` (curve, currency,
  the library's construction as its JSON, a `CurveForm`, an optional origin, nodes and
  `depends_on`) and `CurveGroupDefinition`, as the `curve_definition` and `curve_group`
  master kinds, read `NewestStarted`. A `NodeDefinition` names a market data key, a side,
  a `NodeDateRule` (`end_date`, `explicit`, `model_time`), an optional
  `ClashPolicy` and declared spread, a repricing tolerance on a repriced node, and whether
  it is required. A commit refuses a node key with no observable, a kind its form cannot
  read, a side or schedule its rule does not fit, an instrument in another currency, an
  undefined dependency or one a native curve does not read, a dependency
  that leads back to the curve, and a group whose members depend outside it or hold more
  than 4,096 nodes, or 128 calibrated ones. At most 1,024 nodes a curve (128 calibrated) and 64 curves a group.
  See [CURVE-DEFINITIONS.md](docs/CURVE-DEFINITIONS.md).
- **Breaking: `validate_reference_links` takes a reader of each key's current record**,
  so a commit can follow current curve definitions. Both reference repositories pass one.
- **Market data keys** (`market_data_keys`): `MarketDataKey`, `ObservableDefinition`
  (kind, schedule, rates convention, qualifier, unit, sides) and `SourceBinding` (provider
  identifier, a field per side, exact scale), as the `observable` and `source_binding`
  master kinds, read `NewestStarted`. A key must be its definition's canonical rendering,
  `kind:subject[:schedule][:qualifier]`. Commit checks a definition's rate indices,
  listed contract, entity, bond and rates convention, and a binding's observable. A later
  version keeps its kind, a future's listed contract included, and an explicit-dated key's
  interval ends by the start of its end date.
- **Breaking: `ConventionDefinition::settings` is a `ConventionSettings`:** `Bond`,
  written bare as before, or `Rates` (one or two legs with calendar and rate-index pins,
  and a spot lag), written under `rates`. Stored bond conventions read unchanged.
- **Breaking: `QuoteEvent` is generic over its key** (`QuoteSubject`), defaulting to the
  bond `QuoteKey`, and gains `binding_version`, omitted when absent. Schema 2
  (`ObservationEvent`) is keyed by `ObservationKey` with `bid`, `ask` and `mid` sides and
  names its binding version; schema 1 bytes and snapshot digests are unchanged.
  `QuoteUnit` gains rate, futures, upfront, forward-points, exchange-rate, index-level,
  discount-factor and survival-probability units.
- **A floating rate note's rate-index pin is checked at commit** to name a stored rate
  index version; before, only valuation read it.
- **Breaking: `book_close::PositionRisk`** is `Yield { yield_type: QuotedYield, yield_mid,
  spread, dv01_mid, cs01_mid, convexity_mid }`, `DiscountMargin { discount_margin_mid,
  cs01_mid }` or `Unpublished {}`, tagged `kind`; `QuotedYield` is `ToMaturity` or
  `ToWorst`.
- **Perpetuals.** `BondType::Perpetual`, and `BondContractTerms::perpetual`, a
  `PerpetualTerms`: the first call date, the call interval in months, the call
  price and the notice days. It is omitted when absent.
  - **Breaking:** `BondReferenceData::maturity_date` is an `Option<Date>`, omitted
    when absent, so a dated bond's bytes and snapshot ids are unchanged. A
    perpetual has none; `schedule_end` gives a maturity, or a perpetual's first
    call. `BondReferenceBoundary::maturity` is optional too.
  - A bond has a maturity date or perpetual terms, exactly one, and perpetual
    terms only as a `Perpetual`. Admission takes a positive fixed coupon under
    30/360 US or 30E/360, redemption at face, calls at whole coupon periods up to
    150 years at a price above 0 and at most 1,000 on at most 366 days' notice,
    and a first call on a day every month has (or month end with
    `end_of_month`) on the coupon grid. It refuses a call schedule, call terms, a
    put, sinks, and floating or inflation terms. Each refusal is `InvalidInput`.
  - Service valuation admits a perpetual. A rule quotes it by `price` or `yield`,
    against a set too, and `TenorBasis::Workout` reads its G-spread at the worst
    call. A rule naming a set reads a perpetual only at `workout`, and no other
    bond there.
  - A perpetual is not a futures deliverable or a cash hedge candidate, and a
    maturity-range query treats it as maturing after every date.
- **Sinking-fund bonds.** `BondContractTerms::sinking_schedule` holds a bond's
  mandatory sinks: each `ScheduledSink` has a date, the face retired per 100 of
  original face, and a price (par by default). There are at most 1,024
  (`MAX_SINKS`), and the field is omitted when empty, so stored bytes for other
  bonds are unchanged.
  - **Breaking:** `is_sinkable` must agree with the schedule both ways. A bond
    flagged sinkable with no schedule is now refused at ingest.
  - The schedule is admitted only on an `Amortizing` fixed-coupon bond with no
    calls, puts, floating or inflation terms.
  - The sinks must fall after issue and accrual start and by maturity, in date
    order, and retire at most the original face. All of it may be retired only
    by a sink on maturity.
  - Each amount and price must have at most 15 significant digits, so the
    library's binary schedule holds it exactly.
  - Each refusal is `InvalidInput`, a 400 at the reference routes.
  - `is_mandatory_sinker` names such a bond, and service valuation admits it.
    `BondReferenceData::has_terms_beyond_sinks` lists the terms a sinker may not
    have.
- **`PricingRuleDefinition::tenor_basis`** (and `ResolvedPricingRule`) is
  `maturity` (omitted) or `average_life`: where the G-spread reads the rule's
  benchmark set. A basis other than maturity needs a set.
  - `level_pricing::is_level_priced` names the bonds the level stage prices: a
    plain bullet or a mandatory sinker. `is_router_valued` names those the router
    values: a bond quoted two-way, or a sinker. `SINKER_MID_ONLY` says why a sinker
    has no two-way.
  - A rule quotes a sinker as it quotes a bullet.
- **`BondQuoteOutput::factor`**: a sinking-fund bond's factor at settlement,
  omitted for every other bond.
- **`BookRisk`**, `RiskMeasures`, `RiskMeasure` and `KeyRateDv01`: a book's risk
  from one evaluation, each measure known or unknown with a limit's reason.
- **`MasterKey::BookClose`**: a book's closes, one versioned
  `BookCloseDefinition` per book, each version one close for a UTC date.
  - Each `ClosedPosition` holds a `PositionValue`: valued, or unvalued with an
    `UnvaluedReason`.
  - A close is labelled `desk_close`, values at least one position, and names
    its snapshots once.
  - A valued position records `clean_price_mid` and `accrued_interest`, and its
    `PositionRisk`: `published`, with `ytm_mid`, `dv01_mid`, `convexity_mid`, an
    optional `cs01_mid` and an optional `QuotedSpread` (a Z- or a G-spread), or
    `unpublished`. The field is required.
  - A close names each `CurveVersion` its results read, sorted and unique, at most
    64 for each of its snapshots. The field is required.
- **`ReferenceRepository::resolve_pinned`** resolves one read instrument version
  with its pinned resources, without a pricing rule; `for_valuation` adds the
  rule in force and validates the whole.
- **`BookDefinition::reporting_currency`**: the book's currency, when it names
  a known one.

- **Client tiers in the configuration.** `ConfigurationDocument::client_tiers` lists each
  `ClientTier`'s `WidthFactor`, at most 64, each tier once; a change is a hot activation.
  **Breaking:** the field is required, and a stored document without it no longer loads.
  Validation and activation read the active document of their configuration id, so a
  store whose active document predates the field is moved to a new id: save the pricing
  configuration under a new id, compile, stage and activate it, and set
  `configuration_id` to it. `RfqRequest::client_tier` is a `ClientTier`.
- **A prune names its event types.** `AuditPrune::event_types` replaces `event_type`: 1
  to 4 types removed in one walk.
- **`AuditStore::entries_before`** reads up to 1,000 entries below an ID, newest first, so
  a reader walks back from the log's end only as far as it needs; redb reads the range
  backwards.
- **`QuoteInput`**: the field of its quote a valuation read the bond's mark from, with its
  `FieldObservation`. `PublishedValuation::quote_input` carries it, and is omitted when the
  attempt read no quote.
- **`QuoteRequirement::quoted_by`**: the method a request quotes a quote by when its bond's
  rule quotes it otherwise. A snapshot takes it only as an OAS in the quote's one field,
  for the one callable it values, which the HW1F model must value (`NOT_AN_OAS_CALLABLE`).
  Omitted when absent, so a snapshot without it keeps its bytes and id; a configuration
  document refuses it. `QuoteRequirement::quoted_method` is the method a quote is read by.
- **The RFQ model** (`rfq`). `RfqRequest` is a client's request as its source sends it: the
  source and its RFQ id, the client and its tier, the bond by `instrument_id` or by an
  ISIN, CUSIP or provider identifier, the client's side, the face, the settlement date, the
  desk's book and a deadline. `validate` refuses an id or tier empty, too long, or holding
  surrounding spaces or a control character, a bond named twice, not at all or by an
  invalid identifier, a size not positive, and a deadline outside 1 to 300 seconds after
  receipt, each with an `RFQ_*` code. `transition` is the closed state table from
  `received` through `priced` and `quoted` to `done`, `traded_away`, `covered`, `passed`,
  `expired` or `cancelled`: a final request refuses every event (`RFQ_FINAL`), a source's
  outcome after an expiry included, and a move the table lacks is `RFQ_TRANSITION`. Each
  event has one actor (server, trader or source), and `SourceOutcome` names the only
  events a source sends. An expiry says whether its deadline passed or the server
  restarted, and a client buy lifts the desk's ask and shortens its position. `RfqBatch`
  is one ingest's requests; ingest will refuse more than `MAX_RFQ_BATCH` (64) or a body
  over `MAX_RFQ_BODY_BYTES` (128 KiB), which 64 of the largest requests fit.
- **`PricingMethod::Oas`** (`oas`): applies only to a callable the HW1F model values
  (`is_oas_callable`, which `is_workout_callable` now builds on), with no benchmark set, and
  reads `mid_spread`. `PricingMethod::is_level_declared` says whether a quote is read by
  the rule's level, given the fields it declares: whenever it declares it, even beside a
  price. The snapshot's valuation and its quality both use it.
  `RULE_DOES_NOT_APPLY` names it.
- **`PricingMethod::DiscountMargin`** (`discount_margin`): applies only to a floating rate
  note, with no benchmark set, and reads `mid_spread`. `RULE_DOES_NOT_APPLY` names it.
- `BondQuoteOutput::without_measures`: a fresh quote with every measure absent, for a
  caller to set the measures it has.
- `ResolvedBondReference::calendar_definition`: the pinned calendar's definition.
  `NOT_A_WORKOUT_CALLABLE` says why `is_workout_callable` refuses a bond.
- **Breaking:** `PricingMethod::requires_plain_bullet`,
  `PricingRuleDefinition::requires_plain_bullet` and
  `ResolvedPricingRule::requires_plain_bullet` are replaced by `applies_to(bond)`.
  - A fixed bullet takes every method. Any other bond takes `price` with no set.
  - A callable valued on its workouts (`is_workout_callable`: European or Bermudan
    fixed-price calls, at most `MAX_WORKOUT_CALLS` (128), nothing beyond its calls) also
    takes `yield`, its yield to worst.
  - A commit refuses any other rule with `RULE_DOES_NOT_APPLY`.
- `BondReferenceData::has_terms_beyond_calls` (a put, sinking fund, or floating or
  inflation terms), which `has_embedded_terms` now uses, and
  `ResolvedBondReference::pricing_method`.
- **Breaking:** `PricingRuleDefinition` gains `width` (`Option<WidthSchedule>`), so a
  struct literal needs the new field; stored rules read as before. `validate` checks the
  schedule and that its unit quotes the method (`PricingMethod::quote_basis`); more than
  16 buckets, like more than 32 securities in a benchmark set, is `InvalidInput` (400
  over HTTP). A commit refuses a width for a bond that is not quoted two-way
  (`is_quoted_two_way`, `WIDTH_NEEDS_TWO_WAY`). The pin a snapshot holds,
  `ResolvedPricingRule`, does not carry it; a request reads it with the pin as a
  `RequestPricingRule`, through `ReferenceRepository::pricing_rule_for_request` (in
  force at a lookup) or `pinned_pricing_rule_for_request` (at a pin's version), both
  provided methods.
- **A Live snapshot holds up to 4,096 instruments.** `MarketSnapshot::bounded(content,
  SnapshotBounds::Live)` makes one, identified within `MAX_LIVE_IDENTITY_BYTES`
  (128 MiB) rather than `MAX_SNAPSHOT_BYTES` (16 MiB); its `next` keeps its bounds.
  `MarketSnapshot::new`, deserialization and storage keep 256 instruments and 16 MiB.
  4,096 instruments with every text at its validator's bound write 125.2 MiB with a small
  frame.
- `RuntimeMode::max_instruments` (4,096 Live, 256 Captured or Replay) and
  `RuntimeMode::snapshot_bounds`. A `ConfigurationDocument` holds up to 4,096 instruments
  for a Live runtime; the configuration JSON schema's `maxItems` is 4,096.
- `MAX_CHECKPOINT_RESULTS` (256) names the results and outbox records a stored checkpoint
  holds; its validation finds each outbox record by subject.
- **Breaking:** `LimitDefinition` gains `excess` (`LimitExcess`) and `LimitEvaluation`
  gains `excess` (`ExcessApplied`), so a struct literal of either needs the new field.
  Both are optional on the wire, and stored sets read as before.
- `AuditStore::entity_page(entity_type, entity_id, after, limit)` returns up to
  1,000 of one entity's entries after a cursor, and whether there are more. It
  has a default that scans through `query`, so existing stores still compile.
- **Breaking:** `MasterKey`, `MasterKind` and `MasterDefinition` gain
  `LimitAcknowledgements`, a book's limit acknowledgements
  (`LimitAcknowledgementsDefinition`), so an exhaustive match on them needs a new
  arm.
- `AuditStore::prune(&AuditPrune)` removes up to 4,096 entries of one event type older
  than a timestamp, after a cursor, in one transaction, and returns `Pruned` (how many,
  the next cursor, whether more may remain). It passes over the IDs it is told to keep and
  never removes the log's last entry. The default refuses with `Unsupported`, so existing
  stores still compile and are never pruned. Bounds: `MAX_PRUNE_BATCH` (4,096 removals),
  `MAX_PRUNE_KEEP` (8,192 kept IDs), `MAX_PRUNE_READ` (16,384 entries read a call).
- **Breaking:** `ResolvedBondReference` gains `pricing_rule` (`ResolvedPricingRule`, a
  compact pin of the rule in force), and `SnapshotContent` gains `benchmark_sets`
  (`Arc<[ResolvedBenchmarkSet]>`): each set the references' rules name, once, at most 64
  (`MAX_SNAPSHOT_BENCHMARK_SETS`), shared by every tick of a Live activation.
  `InputSet::quotes` returns an iterator over a bond's own quotes and its benchmarks'.
- `ReferenceRepository::pricing_rule_for_valuation` and `benchmark_set_for_valuation`
  resolve a bond's rule and a set in force; `MarketSnapshot::pricing_rule`,
  `benchmark_set` and `benchmark_securities` read them back; `PricingMethod::quote_field`
  and `reads_discount_curve` give the quote field and curve a method reads.
- **A book, pricing rule or benchmark set version with a bounded end retires it in dated
  reads.** Each kind declares its `VersionSelection` (`MasterKind::version_selection`),
  and `select_master_at` applies it. These three take the newest version started by
  `as_of` (`NewestStarted`), so a dated read after the end finds none, where it used to
  fall back to the version before. Identifier mappings take the newest known assertion
  (`NewestKnown`); other kinds keep the newest version whose interval holds `as_of`
  (`NewestHolding`). `MasterDefinition::kind` gives a definition's kind. A book's interval cannot end
  after the commit that closes it, so `BookDefinition::is_retired` (the interval is
  closed) means it has ended.
- `FixingKey::input_id` names a fixing among a curve's inputs: `USD.TERM3M/2026-10-07/official-fixings`.

### convex-ext-redb

- redb 5.0 (was 4.5). The database file's format is unchanged. On Linux, do not open a
  database this version has open with a tool built on redb 4.2 or earlier: their file locks
  do not see each other.
- **Breaking:** `RedbAuditStore::new` returns `Result`. The audit store keeps
  an index by entity, written with each entry.
- **Breaking: old stores are refused, not adopted.**
  - An audit log whose entries do not each have their index key fails at open;
    entries are no longer indexed when the store opens.
  - A database holding configurations without the application schema marker
    fails; it is no longer imported into history.
  - A reference repository with only the three bond tables fails; the master
    tables are no longer added to it.
- The audit store implements `prune`: each entry goes with its index key, in one
  transaction. Redb reuses the freed pages but does not shrink the file; `convex-redb
  compact` does that offline.

## 0.14.0

This is the first crates.io release since 0.11.1. The v0.12.0 and v0.13.0 tags
exist on GitHub, but their crates were never published, so this entry covers
everything since 0.11.1.

### Crates

- **New on crates.io:** `convex-rates` (fixed/floating and overnight index
  swap contracts, their cash flows and multi-curve valuation) and
  `convex-credit` (single-name CDS valuation and running/upfront quote
  conversion, following the ISDA CDS Standard Model 1.8.3).
- **Dependency order changed.** `convex-core` now depends on `convex-math`
  (the reverse of before). The published order is math, core, curves, then
  rates, credit and bonds, then analytics.
- **Minimum Rust version is 1.95** (was 1.75).
- Every published crate now ships its LICENSE file. `convex-credit` also
  ships the ISDA CDS Standard Model Public License.
- Workspace-only crates: `convex-traits` is now `convex-ports`;
  `convex-ext-json` was removed. A new `convex` facade crate (not on
  crates.io) re-exports the library and adds the JSON `library()` API.

### convex-math

- New modules: `decimal` (`BoundedDecimal`, exact decimal sums with a size
  limit), `portable` (`exp`, `log`, `pow` from `libm`, so results match across
  platforms), `stats` and `bounds`.
- `libm` is pinned to 0.2.15 with soft floats, and `nalgebra` uses
  `libm-force`. See [docs/PORTABLE-NUMERICS.md](docs/PORTABLE-NUMERICS.md).

### convex-core

- New modules: `cashflows` (shared coupon schedules and amounts), `contracts`
  (request and result types with explicit units), `fixings` (index fixing
  history), `futures` (futures reference terms) and `ids`.
- Many constructors and calculations now return `Result` and reject invalid
  input instead of panicking or rounding it away.

### convex-curves

- New `contracts` module: describe a curve as data (`CurveRecipe`), build a
  set with `build_curve_set`, and read it with `CurveQuery`. Supports node
  curves, fitting to market quotes, Nelson-Siegel and Svensson, Monotone
  Convex, and an ultimate-forward-rate tail. The tail converges forwards to
  the UFR; it is not the regulatory Smith-Wilson method.

### convex-bonds

- New modules: `contracts` (`BondTerms`, a serializable bond description),
  `arrc` (compounded overnight coupons, SOFR style) and `fixings`.
- Removed `risk` (use `convex-analytics`), `indices` (fixing history moved to
  `convex_core::fixings`; overnight compounding to `arrc`) and
  `curve_instruments` (calibration instruments are in `convex-curves`).
- Yield and price functions return `Result`; for example
  `YieldSolver::dirty_price_from_yield` and `clean_price_from_yield`.

### convex-analytics

- Curve calibration: `rate_calibration` (deposits, FRAs, futures, swaps, OIS
  and tenor basis), `swap_calibration`, `cash_calibration` (government and
  repo curves) and `credit_calibration` (CDS curves).
- Callable and putable bonds: `optional_bond`, and Hull-White one-factor
  calibration to swaptions in `calibration`.
- Futures valuation and risk (`futures`, `futures_reference`), quote
  sensitivities (`quote_risk`), credit risk for bonds (`credit_risk`), floating
  coupon caps and floors (`floating_coupon`), trade lifecycle events
  (`lifecycle`) and multi-product workflows (`workflow`).
- Hedge advisor in `risk::hedging`: DV01-neutral proposals using bond futures,
  cash bonds or swaps, a comparison report and a plain-text summary. Costs come
  from a fixed heuristic table unless you supply a `CostFeed`.
- Accuracy fixes to I-spread, OAS, asset swap spreads and several day counts.

### Bindings and applications (not on crates.io)

- JSON `library()` API: one request format shared by Rust (`convex::library`),
  the C ABI (`convex_library`), Java, Excel (`CX.LIBRARY`), WebAssembly and
  MCP. See [docs/LIBRARY-API.md](docs/LIBRARY-API.md).
- Java binding in `bindings/java` (JDK 22+, Panama FFM). Build from source;
  it is not on Maven Central yet.
- Excel add-in reworked around `CX.*` functions, including live-updating
  `.LIVE` variants and `CX.YAS`.
- Convex Terminal, a browser app on the WebAssembly engine with public market
  data: <https://sujitn.github.io/convex/>.
- `convex-server` rebuilt around a single pricing runtime with live quotes,
  snapshots and replay, stored in one redb database.

### Release packaging

- The release workflow publishes crates in dependency order, requires a green
  CI run on the tagged commit, and builds every artifact before uploading
  anything.
- Each GitHub release now carries npm tarballs of the WebAssembly engine
  (`web` and `nodejs` targets) next to the Excel add-in zip. Each tarball
  includes the MIT license and the ISDA CDS Standard Model Public License.

## 0.11.1 and earlier

See the [GitHub releases](https://github.com/sujitn/convex/releases).
