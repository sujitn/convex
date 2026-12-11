# Convex MCP Server Integration Guide

This guide covers how to integrate the Convex MCP Server with various AI assistants and development tools.

## Quick Start

### Building the Server

```bash
# Build with stdio transport (for local use)
cargo build --release -p convex-mcp

# Build with HTTP transport (for remote hosting)
cargo build --release -p convex-mcp --features http

# Build with the server tools, which read from and propose to a Convex server
cargo build --release -p convex-mcp --features server-tools
```

### Running the Server

```bash
# Run with stdio transport
./target/release/convex-mcp-server

# Run with HTTP transport
./target/release/convex-mcp-server --http --port 8080

# Run with the server tools, over stdio only
CONVEX_SERVER_TOKEN=... ./target/release/convex-mcp-server --server-url https://convex.example
```

---

## Claude Desktop

Add to your `claude_desktop_config.json`:

**Windows:**
```json
{
  "mcpServers": {
    "convex": {
      "command": "C:\\path\\to\\convex-mcp-server.exe",
      "env": {}
    }
  }
}
```

**macOS/Linux:**
```json
{
  "mcpServers": {
    "convex": {
      "command": "/path/to/convex-mcp-server",
      "env": {}
    }
  }
}
```

Config file locations:
- **Windows:** `%APPDATA%\Claude\claude_desktop_config.json`
- **macOS:** `~/Library/Application Support/Claude/claude_desktop_config.json`
- **Linux:** `~/.config/Claude/claude_desktop_config.json`

---

## Claude Code CLI

Add to your project's `.mcp.json`:

```json
{
  "mcpServers": {
    "convex": {
      "command": "./target/release/convex-mcp-server"
    }
  }
}
```

Or use globally in `~/.claude/settings.json`:
```json
{
  "mcpServers": {
    "convex": {
      "command": "convex-mcp-server"
    }
  }
}
```

---

## Cursor IDE

Add to `.cursor/mcp.json` in your project:

```json
{
  "mcpServers": {
    "convex": {
      "command": "convex-mcp-server"
    }
  }
}
```

---

## Cline (VS Code Extension)

In VS Code settings, add:

```json
{
  "cline.mcpServers": {
    "convex": {
      "command": "convex-mcp-server"
    }
  }
}
```

---

## Continue.dev

Add to `.continue/config.json`:

```json
{
  "mcpServers": [
    {
      "name": "convex",
      "command": "convex-mcp-server"
    }
  ]
}
```

---

## Zed Editor

Add to `~/.config/zed/mcp.json`:

```json
{
  "servers": {
    "convex": {
      "command": "convex-mcp-server"
    }
  }
}
```

---

## Available Tools

The [README's tool table](../README.md#tools) lists every tool. With `--server-url`, the
[server tools](../README.md#server-tools) join them: `curve_definition`, `market_data_set`,
`active_overrides` and `propose_override`. A client passes the URL and the token to the process:

```json
{
  "mcpServers": {
    "convex": {
      "command": "/path/to/convex-mcp-server",
      "args": ["--server-url", "https://convex.example"],
      "env": {"CONVEX_SERVER_TOKEN": "..."}
    }
  }
}
```

---

## Example Prompts

After connecting, try these prompts:

1. **Calculate yield:**
   > "Calculate the yield to maturity for UST.10Y at price 100.25"

2. **Create a bond:**
   > "Create a new 5-year bond with 5% coupon"

3. **Calculate spreads:**
   > "Calculate the Z-spread for AAPL.10Y using the USD.TSY curve"

4. **With the server tools, review a close:**
   > "Which observations in today's DESK-CLOSE set are stale, and which overrides are open?"
