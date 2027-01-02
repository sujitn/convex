# Convex MCP Server

Model Context Protocol server for Convex fixed income analytics, built from
`crates/convex-mcp` (binary `convex-mcp-server`). The crate is not published to
crates.io; build it from this repository.

## Build

```bash
# stdio transport (Claude Desktop, Claude Code)
cargo build --release -p convex-mcp

# stdio + streamable HTTP
cargo build --release -p convex-mcp --features http

# stdio + the server tools, a client of a Convex server
cargo build --release -p convex-mcp --features server-tools
```

## Run

```bash
# stdio (default)
convex-mcp-server

# HTTP
convex-mcp-server --http --port 8080

# Explicit browser origin; repeat --allow-origin for multiple clients.
convex-mcp-server --http --port 8080 --allow-origin https://pricing.example
```

Over HTTP each session has its own bonds and curves, so the server speaks the MCP versions
that have sessions, up to 2025-11-25.

## Claude Desktop / Claude Code

```json
{
  "mcpServers": {
    "convex": {
      "command": "/path/to/convex-mcp-server"
    }
  }
}
```

See [docs/integration-guide.md](docs/integration-guide.md) for additional clients.

## Tools

| Tool | Purpose |
|------|---------|
| `create_bond` | Create a fixed rate bond. |
| `create_curve` | Create a yield curve from zero rates. |
| `bootstrap_curve` | Bootstrap a curve from deposits / swaps / OIS. |
| `price_bond` | Price a bond against a trader `Mark` (price / yield / spread). |
| `calculate_yield` | Yield to maturity from clean price. |
| `compute_spread` | Z-spread or I-spread against a curve. For a government spread, pass the benchmark securities to `library`. |
| `get_zero_rate` | Zero rate at a tenor. |
| `list_all_bonds` | List stored bonds. |
| `list_all_curves` | List stored curves. |
| `make_whole_call_price` | Call price, per 100 and without accrued interest, of a bond with a make-whole spread: the make-whole price before its par call date, 100 from then. |
| `compute_position_risk` | Per-position DV01, durations, convexity and key-rate buckets. |
| `aggregate_book_risk` | Combine position risks into one book risk profile. |
| `propose_hedges` | Propose hedges for a risk profile. |
| `propose_book_hedges` | Propose hedges per group of a book, with independent constraints. |
| `compare_hedges` | Compare hedge proposals side by side and recommend one. |
| `narrate_recommendation` | Template-based trader-brief paragraph from a comparison (no LLM call). |
| `library` | Run a complete `LibraryRequest` JSON (no stored handles). |
| `library_schema` | JSON schema of `LibraryRequest`. |

## Server tools

Built with `server-tools` and started with `--server-url`, the server also reads market data
from a [Convex server](../convex-server/README.md) and proposes overrides to it, under one
token:

```bash
CONVEX_SERVER_TOKEN=... convex-mcp-server --server-url https://convex.example
```

| Tool | Purpose |
|------|---------|
| `curve_definition` | One curve definition by `curve_id`, or one curve group by `curve_group_id`, with the groups it is built on, current or at a version. |
| `market_data_set` | A set's definition; or, for a business date, its frozen set's counts by kind, quality and source, what is missing, and the values of up to 64 market data keys and 64 bonds asked for. |
| `active_overrides` | A set's overrides in force and open proposals, optionally of one curve, bond or market data key. |
| `propose_override` | Propose an override of an observation, curve node, curve shift or bond level, with a note. |

- **Proposals only.** `propose_override` calls the route that never commits, so an override
  applies only once a person approves it, on the admin app's Approvals screen or through the
  approve route. No tool approves. One a Live curve could not be built with is refused, and the
  error names the instrument. The server refuses a service's approval where the set's
  [policy](../../docs/MARKET-OVERRIDES.md#approval-policies) needs a person, as its defaults do.
- **The token.** It is read from `CONVEX_SERVER_TOKEN`, never from an argument, and never
  written to a log or an error. Without one, or with an empty one, no `Authorization` header is
  sent, which only a server under `local_development` admits. Grant its subject as
  [ACCESS.md](../convex-server/ACCESS.md)
  describes: a `service` with `reader` and `trader`, or `controller` for control sets.
- **The URL.** https, or http to a loopback address such as `http://127.0.0.1:8080`. No
  redirect is followed, and plain http bypasses any proxy.
- **Over stdio only.** `--http` with `--server-url` is refused: the HTTP transport
  authenticates no one, so whoever reached it would act as the token.
- **Exact text.** Records come back as the server wrote them, so decimals keep their digits.
  A list holds at most 256 entries, with its total beside it.
- **Failures** carry the server's `code`, status and `retryable`, and `retry_after_seconds` on
  a 429. A failed proposal names its `idempotency_key`; a retry under it returns the same
  proposal rather than opening another.

Against the [desk demo](../../deploy/desk/README.md), which runs under local development,
`--server-url http://127.0.0.1:8080` (its default port) needs no token, and an agent's proposal
waits on the admin app's Approvals screen, where any caller may approve it.

## CLI

```
convex-mcp-server [OPTIONS]

Options:
      --http           Use HTTP transport instead of stdio
  -p, --port <PORT>    HTTP port [default: 8080]
      --host <HOST>    HTTP host [default: 127.0.0.1]
      --allow-origin <ORIGIN>  Exact HTTP browser origin; repeat for more
      --server-url <URL>       Convex server for the server tools (stdio only; token from
                               CONVEX_SERVER_TOKEN)
  -v, --verbose        Enable verbose logging
  -h, --help           Print help
  -V, --version        Print version
```

## Library API

The `library` tool takes the same request as the Rust `convex::library` module.
It returns the JSON envelope unchanged, with decimal strings and error
diagnostics intact. See the [library API](../../docs/LIBRARY-API.md) for the
request shapes and limits, and [removed convenience routes](../../docs/internal/ROUTE-MIGRATION.md)
for migration notes. Coverage of the required operations and host certification
are still open.
