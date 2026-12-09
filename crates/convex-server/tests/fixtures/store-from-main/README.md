# A store written by `main` before calendars became reference data

`store.redb` was written by `main` at f1c61b0c, before stored holiday tables and calendars
named by id. Later builds must open it and price as that build did. `store_from_main.rs`
checks that:

- every master record, bond record, retained command and stored snapshot decodes and
  writes back to the bytes stored;
- the runtime checkpoint restores to the snapshot it names;
- a fresh runtime prices the note to the same measures;
- both curve groups build to the same curves.

The store holds:

- a fixed bullet, revised into a SOFR note (`BOND-001`, versions 1 and 2);
- the note's rate index `usd-sofr`, which pins the bond's calendar `fixture-calendar` with
  its `calendar_code`;
- its convention, its published fixings and its pricing configuration (version 2);
- two rates conventions whose legs pin that calendar with its code: `USD-DEPOSIT`, and
  `USD-SOFR-OIS`, whose floating leg pins `usd-sofr`;
- two deposit observables on `USD-DEPOSIT`;
- a calibrated curve `USD-DEPOSITS` and a native money-market curve `USD-MONEY-MARKET`, each
  in a group of its own;
- the captured runtime's committed checkpoint, its stored schema-5 snapshot and its
  archived result;
- a revision of `fixture-calendar` extending its coverage, proposed by one reference writer
  and approved by another under required access, with the closed proposal and its receipt.

`plan.json` is the runtime plan. `expected.json` holds what `main` computed:

- the first run's results and the restarted run's results;
- both curve groups, built at 2026-10-02T15:00Z from two supplied deposit rates;
- the calendar proposal and its approval.

## How it was written

`generator.patch` adds `crates/convex-server/tests/store_from_main_generator.rs`. It applies
to f1c61b0c, and it compiles only against that commit's types, so it is not part of the
build:

```sh
fixture="$PWD/crates/convex-server/tests/fixtures/store-from-main"
git worktree add ../convex-main f1c61b0c
cd ../convex-main
git apply "$fixture/generator.patch"
CONVEX_STORE_FROM_MAIN=<directory> cargo test -p convex-server \
    --test store_from_main_generator -- --ignored --nocapture
```

Do not write it again from a later build: a later build's store proves nothing about what
`main` wrote. If a later build cannot read this store, the build is wrong, not the fixture.
