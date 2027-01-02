# The desk demo

One command runs a trading desk on this machine: the server live on synthetic USD bonds,
the desk app, a market feed, and simulated clients and a booking system. Everything in it
is fictional and labelled demo; the server listens on loopback only, with no
authentication. It is not deployed anywhere.

From the repository root, with the repository's Rust toolchain, Node and Python 3.10+:

```sh
python3 deploy/desk/demo.py            # then open http://127.0.0.1:8080/desk/
```

On Windows, run `python deploy\desk\demo.py`.

Options: `--port`, `--work DIR` (default `target/desk-demo`, emptied at each launch; one
holding the repository or the binaries is refused),
`--debug` (a debug build, quicker to build and slower to run), `--no-build` (the binaries
and desk app already built) and `--rfq-rate` (client requests a second, default 0.2).
Ctrl-C stops everything, and so does any of its processes stopping. A run stops after 23
hours, since the runtime settles on one date throughout: launch again for a new one. It
refuses a port already in use. Each process logs to the work directory's `logs/`.

## What it runs

1. **The seed** (`seed.py`), written for the launch's date, settling the next SIFMA business
   day as Treasuries do:
   - seven on-the-run Treasuries (2, 3, 5, 7, 10, 20 and 30 years) in the `UST-OTR`
     benchmark set, quoted by price;
   - ten investment grade bullets with widths for two-way quotes, seven on a spread to the
     Treasury of their tenor and three on a Z-spread to the discount curve (`IG-MER-29`,
     `IG-MER-36` and `IG-SRL-45`);
   - four high yield callables, two quoted by price and two by yield to worst;
   - two SOFR floating rate notes on their discount margin, with the SOFR fixings published
     by the launch;
   - two sinking-fund bonds by price per 100 current face, and two callable perpetuals by
     yield to worst;
   - three books, `BOOK-IG`, `BOOK-HY` and `BOOK-FLOW`, holding them;
   - the discount curve `D.OIS`, fitted to a one-week swap, twelve three-month SOFR futures
     from the one now in its window, and swaps from 4 to 30 years, and the SOFR curve
     `P.SOFR` read off it. Both are in the group `USD`, which the `DESK-CLOSE` market data
     set reads from the feed's source;
   - the futures' contracts, and a convexity for each by Ho and Lee's formula at a volatility
     of 90 basis points a year;
   - both curves as they open, stored, for activation to price on.

   `sofr_curve.py` states the curve first and reads each quote off it, so the server's fit of
   the opening quotes gives the stored curve back, to the decimals they are rounded to.
2. **Activation.** `convex-core-inputs` imports the seed; `convex-config --demo` compiles
   the books into `DESK-USD`, then stages and activates it. Its fixture asserts every
   bond's opening quote back exactly. A bond on a spread to a Treasury is asserted at
   the Treasury's street yield plus the spread, the yield from the seed's own
   street-convention price, so a wrong convention fails the launch.
3. **The server** in the demo profile, serving the desk app, with the desk's levels on
   source `desk`, saved in the `DESK-CLOSE` market data set. Its Live runtime builds the
   discount and SOFR curves from the feed's futures and swaps through that set, and builds
   them again each time they move.
4. **The feed** (`convex-feed-sim`): once a second it moves credit spreads, and every
   10 seconds rates: Treasury yields, and each future and swap by what the seed says a basis
   point moves it. The convexities are held. It posts each priced bond's mid and publishes
   each SOFR fixing when it falls due. It leaves the desk's marks alone.
5. **Once every bond is valued**, each book's limits (market value, DV01, CS01, a key
   rate, issuer and rating concentration, face) and a close of each book, so P&L starts
   at zero.
6. **The simulators**: `convex-rfq-sim` sends clients' requests for quote on the three
   books, and `convex-bms-sim` books each one done.

## What to look at

- **Pricing sheet** (`/desk/sheet`): bonds repricing as the feed moves. Nudge a
  bond's level with `+` and `−`; it stays there until you move it again. Each result names
  the version of each curve it read, a new one with each rates move.
- **Curves** (`/desk/curves`): the discount curve's instruments, and its forwards, zero rates
  and discount factors. **One bad quote:** select `SR3H9`, the March 2029 future, type `92.63`
  for a mistyped price and try it. The forward jumps. Propose and approve it, and the bonds on a
  Z-spread, the floaters, clients' prices and P&L move with the curve; the screen lists what
  moved. **End now** puts the curve back. Nobody signs in to the demo, so you play both the
  trader who proposes and the one who approves. The same override by HTTP, committed at once:

  ```sh
  curl -X PUT http://127.0.0.1:8080/api/v1/market/overrides \
    -H 'content-type: application/json' -H 'Idempotency-Key: one-bad-quote' \
    -d '{"set_id": "DESK-CLOSE", "reason": "source_error", "note": "mistyped",
         "target": {"kind": "curve_node", "curve_id": "D.OIS", "label": "SR3H9"},
         "value": {"value": "92.63", "unit": "future_price100_minus_rate"},
         "expires_at": "<within a day, such as 2027-01-15T17:00:00Z>"}'
  ```

  The label is a future's code (`SR3`, then `H`, `M`, `U` or `Z` for March, June, September or
  December, and the year's last digit) or a swap's tenor, such as `10Y`.
- **RFQ blotter** (`/desk/rfqs`): requests arriving with a price off the desk's levels and
  a check against the book's limits. `S` sends, `A` adjusts, `P` passes. A done trade
  changes the book.
- **Books** (`/desk/books`): each book's risk, P&L since the close and limits, live, and
  the selected book's P&L split into carry, rates, spread, convexity and a residual. The
  close and the server settle on the same date, so carry is zero. The curves
  move with Treasury yields, so a Treasury's P&L is mostly rates and a credit bond's
  splits between rates and spread. The high
  yield book has no CS01: its callables and perpetuals are valued on their yield to
  worst, with no curve. The floaters in `BOOK-FLOW` are valued by margin: their DV01 is
  their curves' and counts in the book's DV01 and duration, and their P&L is spread by
  their margin, with the curves' effect in the residual.
- **The floaters' fixings.** The SOFR curve built Live starts on the UTC date, so it cannot
  forecast a fixing observed before then and not yet published: the previous business
  day's, or Friday's until Monday. The feed publishes it at 13:00 UTC. Until it is held the
  curve and the floaters carry the latest SOFR due before it, and each of the floaters'
  measures is `Indicative` in `GET /api/v1/runtime/results` (the result itself stays `Valid`,
  so the books keep them).
- **A late SOFR.** One not published at 13:00 UTC changes no price at the hour: `late_fixings`
  in `GET /api/v1/runtime` lists it and the fixing standing in for it. Every bond with a
  measure on the SOFR curve would lose its price only when the next business day's falls due.

## Not covered

- Bills: a bill cannot be in the benchmark set, and the spread measures asked of every
  bullet fail for one, so the seed holds none.
- A restart: the database is the work directory's, and a launch begins it again.
- A curve query on the built curve: `GET /api/v1/curves`, and a request that names a
  `known_at`, read the curves stored at the launch, which do not move. An RFQ and the
  calculator price on the built curve.
- A parallel shift of a curve: a fitted curve takes an override of its nodes, not a
  `curve_shift`.
- A floater's indicative measures on the pricing sheet, which shows a result's quality,
  not a measure's.
