//! Convex MCP server binary. stdio by default; pass `--http` for remote hosting.

use clap::Parser;
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt, EnvFilter};

use convex_mcp::server::ConvexMcpServer;

#[derive(Parser, Debug)]
#[command(name = "convex-mcp-server")]
#[command(author, version, about, long_about = None)]
struct Args {
    /// Use HTTP transport instead of stdio.
    #[arg(long)]
    http: bool,

    /// HTTP port (only used with --http).
    #[arg(short, long, default_value = "8080")]
    port: u16,

    /// HTTP host to bind to (only used with --http).
    #[arg(long, default_value = "127.0.0.1")]
    host: String,

    /// Exact serialized browser Origin allowed by HTTP. Repeat for more origins.
    /// Without this flag, only this listener's own HTTP origin is allowed.
    #[arg(long = "allow-origin")]
    allowed_origins: Vec<String>,

    /// Convex server whose market data the server tools read and to which they propose
    /// overrides: https, or http to a loopback address. Over stdio only. The bearer token is
    /// read from CONVEX_SERVER_TOKEN; without one, or with an empty one, none is sent.
    #[arg(long)]
    server_url: Option<String>,

    /// Enable verbose logging.
    #[arg(short, long)]
    verbose: bool,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = Args::parse();

    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| {
        EnvFilter::new(if args.verbose {
            "convex_mcp=debug,rmcp=debug"
        } else {
            "convex_mcp=info,rmcp=warn"
        })
    });

    // stdio transport must keep stdout clean for the protocol — log to stderr only.
    let registry = tracing_subscriber::registry().with(filter);
    if args.http {
        registry.with(tracing_subscriber::fmt::layer()).init();
    } else {
        registry
            .with(tracing_subscriber::fmt::layer().with_writer(std::io::stderr))
            .init();
    }

    tracing::info!("Starting Convex MCP Server");
    if args.http {
        // The HTTP transport authenticates no one, so whoever reached it would act as the
        // server token.
        anyhow::ensure!(
            args.server_url.is_none(),
            "--server-url is served over stdio only"
        );
        run_http_server(&args.host, args.port, &args.allowed_origins).await
    } else {
        run_stdio_server(stdio_server(args.server_url.as_deref())?).await
    }
}

/// The server over stdio, with the server tools where a Convex server is named.
#[cfg(feature = "server-tools")]
fn stdio_server(server_url: Option<&str>) -> anyhow::Result<ConvexMcpServer> {
    let Some(server_url) = server_url else {
        return Ok(ConvexMcpServer::new());
    };
    let token = std::env::var("CONVEX_SERVER_TOKEN")
        .ok()
        .filter(|token| !token.is_empty());
    let client = convex_mcp::server_tools::ServerClient::new(server_url, token.as_deref())?;
    tracing::info!("Server tools read from and propose to the Convex server named");
    Ok(ConvexMcpServer::with_server_client(client))
}

#[cfg(not(feature = "server-tools"))]
fn stdio_server(server_url: Option<&str>) -> anyhow::Result<ConvexMcpServer> {
    anyhow::ensure!(
        server_url.is_none(),
        "server tools not available. Rebuild with: cargo build --features server-tools"
    );
    Ok(ConvexMcpServer::new())
}

/// Run the server with stdio transport (for Claude Desktop)
async fn run_stdio_server(server: ConvexMcpServer) -> anyhow::Result<()> {
    use rmcp::{transport::stdio, ServiceExt};

    tracing::info!("Using stdio transport");

    let service = server.serve(stdio()).await?;

    tracing::info!("Convex MCP Server ready");

    service.waiting().await?;

    Ok(())
}

/// Run the server with HTTP transport (for remote hosting)
#[cfg(feature = "http")]
async fn run_http_server(host: &str, port: u16, allowed_origins: &[String]) -> anyhow::Result<()> {
    tracing::info!("Using HTTP transport on {}:{}", host, port);

    let listener = tokio::net::TcpListener::bind((host, port)).await?;
    let addr = listener.local_addr()?;
    let origins = checked_http_origins(&listener_origin(addr), allowed_origins)?;
    let router = http_router(origins)?;

    tracing::info!("Convex MCP Server listening on http://{}/mcp", addr);
    tracing::info!("Health check: http://{}/health", addr);

    axum::serve(listener, router)
        .with_graceful_shutdown(async {
            if let Err(error) = tokio::signal::ctrl_c().await {
                tracing::error!(%error, "CTRL+C listener failed; shutting down");
            }
            tracing::info!("Shutting down...");
        })
        .await?;

    Ok(())
}

/// The MCP endpoint, with a server of its own for each session, and the health check.
#[cfg(feature = "http")]
fn http_router(origins: Vec<String>) -> anyhow::Result<axum::Router> {
    use axum::{http::HeaderValue, Router};
    use rmcp::transport::streamable_http_server::{
        session::local::LocalSessionManager, StreamableHttpServerConfig, StreamableHttpService,
    };
    use tower_http::cors::{Any, CorsLayer};

    let cors_origins = origins
        .iter()
        .map(|origin| origin.parse::<HeaderValue>())
        .collect::<Result<Vec<_>, _>>()?;
    let transport = StreamableHttpServerConfig::default().with_allowed_origins(origins);

    let mcp_service = StreamableHttpService::new(
        || Ok(ConvexMcpServer::new()),
        LocalSessionManager::default().into(),
        transport,
    );

    // Configure CORS for browser clients
    let cors = CorsLayer::new()
        .allow_origin(cors_origins)
        .allow_methods(Any)
        .allow_headers(Any);

    Ok(Router::new()
        .nest_service("/mcp", mcp_service)
        .route("/health", axum::routing::get(health_check))
        .layer(cors))
}

/// Health check endpoint for HTTP transport
#[cfg(feature = "http")]
async fn health_check() -> &'static str {
    "OK"
}

/// Fallback when HTTP feature is not enabled
#[cfg(not(feature = "http"))]
async fn run_http_server(
    _host: &str,
    _port: u16,
    _allowed_origins: &[String],
) -> anyhow::Result<()> {
    anyhow::bail!("HTTP transport not available. Rebuild with: cargo build --features http")
}

/// Serialize the actual HTTP listener, retaining IPv6 brackets and omitting port80.
#[cfg(feature = "http")]
fn listener_origin(address: std::net::SocketAddr) -> String {
    let authority = address.to_string();
    if address.port() == 80 {
        format!("http://{}", authority.trim_end_matches(":80"))
    } else {
        format!("http://{authority}")
    }
}

/// Validate bounded exact RFC6454 serialized origins once at startup. Explicit
/// configuration replaces the listener default; never admit a wildcard or null.
#[cfg(feature = "http")]
fn checked_http_origins(
    default_origin: &str,
    configured: &[String],
) -> anyhow::Result<Vec<String>> {
    let values = if configured.is_empty() {
        vec![default_origin.to_owned()]
    } else {
        configured.to_vec()
    };
    anyhow::ensure!(values.len() <= 64, "at most64HTTP origins are allowed");
    let mut seen = std::collections::HashSet::new();
    for origin in &values {
        anyhow::ensure!(
            origin.len() <= 8192 && seen.insert(origin.as_str()),
            "origins must be bounded and unique"
        );
        let uri: axum::http::Uri = origin.parse()?;
        let scheme = uri
            .scheme_str()
            .ok_or_else(|| anyhow::anyhow!("origin requires http or https"))?;
        let authority = uri
            .authority()
            .ok_or_else(|| anyhow::anyhow!("origin requires a host"))?;
        let host = uri
            .host()
            .ok_or_else(|| anyhow::anyhow!("origin requires a host"))?;
        anyhow::ensure!(
            (scheme == "http" || scheme == "https")
                && !authority.as_str().contains('@')
                && !host.contains('*')
                && !host.is_empty(),
            "only explicit HTTP(S) origins are allowed"
        );
        anyhow::ensure!(
            host == host.to_ascii_lowercase() && origin == &format!("{scheme}://{authority}"),
            "origin must be serialized without path, query, credentials or fragment"
        );
        let port_suffix = authority
            .as_str()
            .strip_prefix(host)
            .ok_or_else(|| anyhow::anyhow!("invalid origin authority"))?;
        if !port_suffix.is_empty() {
            let port: u16 = port_suffix
                .strip_prefix(':')
                .ok_or_else(|| anyhow::anyhow!("invalid origin port"))?
                .parse()?;
            anyhow::ensure!(
                !((scheme == "http" && port == 80) || (scheme == "https" && port == 443)),
                "omit the default origin port"
            );
        }
    }
    Ok(values)
}

#[cfg(all(test, feature = "http"))]
mod http_tests {
    use super::{checked_http_origins, http_router, listener_origin};
    use axum::{body::Body, http::Request, response::Response, Router};
    use rmcp::transport::common::http_header::{
        HEADER_MCP_METHOD, HEADER_MCP_PROTOCOL_VERSION, HEADER_SESSION_ID,
    };
    use serde_json::{json, Value};
    use tower::ServiceExt;

    /// Posts one MCP message with the headers its protocol version asks for.
    async fn post(router: &Router, headers: &[(&str, &str)], message: Value) -> Response {
        let mut request = Request::post("/mcp")
            .header("host", "127.0.0.1")
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream");
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let request = request.body(Body::from(message.to_string())).unwrap();
        router.clone().oneshot(request).await.unwrap()
    }

    async fn body_text(response: Response) -> String {
        let body = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        String::from_utf8(body.to_vec()).unwrap()
    }

    #[tokio::test]
    async fn a_bond_created_over_http_is_there_for_the_next_request() {
        let router = http_router(vec!["http://127.0.0.1".to_owned()]).unwrap();
        // A client that asks for a version without sessions is offered one that has them.
        let opened = post(
            &router,
            &[],
            json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
                "protocolVersion": "2026-07-28", "capabilities": {},
                "clientInfo": {"name": "test", "version": "0"}}}),
        )
        .await;
        let session_id = opened.headers()[HEADER_SESSION_ID]
            .to_str()
            .unwrap()
            .to_owned();
        assert!(body_text(opened)
            .await
            .contains(r#""protocolVersion":"2025-11-25""#));
        let session_headers = [
            (HEADER_SESSION_ID, session_id.as_str()),
            (HEADER_MCP_PROTOCOL_VERSION, "2025-11-25"),
        ];
        let initialized = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
        post(&router, &session_headers, initialized).await;
        let bond = json!({"id": "UST.10Y", "coupon_rate_pct": 4.5,
            "issue_date": {"year": 2025, "month": 1, "day": 15},
            "maturity": {"year": 2035, "month": 1, "day": 15},
            "frequency": "SemiAnnual", "day_count": "ActActIcma", "currency": "USD"});
        for (id, tool, arguments) in [(2, "create_bond", bond), (3, "list_all_bonds", json!({}))] {
            let call = json!({"jsonrpc": "2.0", "id": id, "method": "tools/call",
                "params": {"name": tool, "arguments": arguments}});
            let reply = body_text(post(&router, &session_headers, call).await).await;
            assert!(reply.contains("UST.10Y"), "{tool}: {reply}");
        }
    }

    #[tokio::test]
    async fn a_protocol_version_without_sessions_is_refused_over_http() {
        let router = http_router(vec!["http://127.0.0.1".to_owned()]).unwrap();
        let discover = json!({"jsonrpc": "2.0", "id": 1, "method": "server/discover", "params": {
            "_meta": {"io.modelcontextprotocol/protocolVersion": "2026-07-28",
                "io.modelcontextprotocol/clientCapabilities": {}}}});
        let headers = [
            (HEADER_MCP_PROTOCOL_VERSION, "2026-07-28"),
            (HEADER_MCP_METHOD, "server/discover"),
        ];
        let refused = body_text(post(&router, &headers, discover).await).await;
        assert!(
            refused.contains("Unsupported protocol version"),
            "{refused}"
        );
        assert!(refused.contains("2025-11-25"), "{refused}");
    }

    #[test]
    fn default_and_explicit_origin_lists_remain_exact_and_bounded() {
        assert_eq!(
            listener_origin("127.0.0.1:80".parse().unwrap()),
            "http://127.0.0.1"
        );
        assert_eq!(listener_origin("[::1]:80".parse().unwrap()), "http://[::1]");
        assert_eq!(
            listener_origin("[::1]:34567".parse().unwrap()),
            "http://[::1]:34567"
        );
        assert_eq!(
            checked_http_origins("http://127.0.0.1:34567", &[]).unwrap(),
            ["http://127.0.0.1:34567"]
        );
        let supplied = vec![
            "https://pricing.example".to_owned(),
            "http://localhost:34567".to_owned(),
        ];
        assert_eq!(
            checked_http_origins("http://127.0.0.1:34567", &supplied).unwrap(),
            supplied
        );
        let maximum: Vec<_> = (0..64)
            .map(|n| format!("https://pricing{n}.example"))
            .collect();
        assert_eq!(
            checked_http_origins("http://127.0.0.1:34567", &maximum).unwrap(),
            maximum
        );
    }
    #[test]
    fn malformed_ambiguous_or_unbounded_origin_configuration_fails() {
        for value in [
            "*",
            "null",
            "https://*.example",
            "https://",
            "ftp://pricing.example",
            "https://pricing.example/",
            "https://pricing.example/path",
            "https://pricing.example?x=1",
            "https://pricing.example#x",
            "https://user@pricing.example",
            "https://Pricing.example",
            "https://pricing.example:443",
            "http://pricing.example:80",
            "http://pricing.example:99999",
        ] {
            assert!(
                checked_http_origins("http://127.0.0.1:34567", &[value.to_owned()]).is_err(),
                "{value}"
            );
        }
        assert!(checked_http_origins(
            "http://127.0.0.1:34567",
            &vec!["https://pricing.example".to_owned(); 2]
        )
        .is_err());
        assert!(checked_http_origins(
            "http://127.0.0.1:34567",
            &vec!["https://pricing.example".to_owned(); 65]
        )
        .is_err());
        assert!(checked_http_origins("http://127.0.0.1:34567", &["x".repeat(8193)]).is_err());
    }
}
