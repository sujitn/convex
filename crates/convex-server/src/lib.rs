//! # Convex Server
//!
//! REST and WebSocket server for the Convex pricing engine.
//!
//! ## Features
//!
//! - REST API for bond quotes, analytics, and curves
//! - WebSocket streaming of runtime valuations
//! - Health and metrics endpoints
//! - Configuration via TOML file
//!
//! ## Usage
//!
//! ```ignore
//! // The executable and the acceptance tests share this one composition root.
//! let composition = convex_server::compose(config).await?;
//! composition.engine.start().await?;
//! composition.server.start().await?;
//! ```

#![warn(missing_docs)]
#![warn(clippy::all)]

pub mod access;
mod analytics;
mod approvals;
mod audit_writer;
mod book_close;
mod book_summary;
mod books;
mod calculator;
mod calendars;
mod composition;
pub mod config;
pub mod configuration_admin;
mod core_workflow;
mod curves;
pub mod desk_levels;
mod error;
pub mod handlers;
pub mod health;
mod level_pricing;
mod limit_acknowledgements;
pub mod limit_monitor;
mod limits;
pub mod market;
mod market_data_sets;
mod market_overrides;
pub mod observations;
mod reference;
pub mod rfq_desk;
mod rfqs;
pub mod routes;
pub mod telemetry;
mod watched_books;
pub mod websocket;

use std::sync::Arc;

use axum::http::{HeaderName, HeaderValue};
use axum::middleware;
use axum::response::Response;
use axum::{Extension, Router};
use thiserror::Error;
use tokio::net::TcpListener;
use tower_http::cors::CorsLayer;
use tracing::info;

use convex_engine::PricingEngine;

pub use composition::{compose, Composition};
pub use config::{BookSettings, ConfigError, LimitSettings, ServerConfig, ServerProfile};

/// Startup failures preserve configuration and listener error classifications.
#[derive(Debug, Error)]
pub enum StartupError {
    /// Invalid or unsupported process configuration.
    #[error(transparent)]
    Configuration(#[from] ConfigError),
    /// Binding or serving the HTTP listener failed.
    #[error("SERVER_IO: {0}")]
    Io(#[from] std::io::Error),
    /// Runtime lifecycle failed; accepted work remains checkpointed.
    #[error(transparent)]
    Runtime(#[from] convex_engine::EngineError),
    /// Missing or inconsistent access composition.
    #[error(transparent)]
    Access(#[from] access::AccessError),
    /// A storage, adapter or identity dependency could not be composed.
    #[error("COMPOSITION_FAILED: {stage}: {source}")]
    Composition {
        /// Composition step that failed.
        stage: &'static str,
        /// Underlying adapter error.
        source: Box<dyn std::error::Error + Send + Sync>,
    },
}

/// Composition-root executable identity; release builds supply CONVEX_BUILD_ID at compile time.
pub const SERVER_BUILD_ID: &str = match option_env!("CONVEX_BUILD_ID") {
    Some(id) => id,
    None => concat!(
        "convex-server-",
        env!("CARGO_PKG_VERSION"),
        "-local-unverified"
    ),
};

/// The Convex server.
pub struct Server {
    config: ServerConfig,
    engine: Arc<PricingEngine>,
    access: Arc<access::AccessControl>,
    core: Option<Arc<convex_engine::core_workflow::CoreWorkflow>>,
    quotes: Option<Arc<market::QuoteIngress>>,
    limits: Option<Arc<limit_monitor::LimitMonitor>>,
    rfqs: Option<Arc<rfq_desk::RfqDesk>>,
    /// The state the routes and the scheduled close share.
    state: Arc<handlers::AppState>,
}

impl Server {
    /// Create a new server.
    pub fn new(config: ServerConfig, engine: Arc<PricingEngine>) -> Self {
        let access = if config.access.mode == access::identity::AccessMode::LocalDevelopment {
            access::AccessControl::local_development()
        } else {
            access::AccessControl::deny_all()
        };
        Self::with_access_control(config, engine, access)
    }

    /// Explicit verified composition; start/serve both enforce listener and access settings.
    pub fn with_access_control(
        config: ServerConfig,
        engine: Arc<PricingEngine>,
        access: Arc<access::AccessControl>,
    ) -> Self {
        Self {
            state: routes::app_state(engine.clone(), access.clone(), Arc::default()),
            config,
            engine,
            access,
            core: None,
            quotes: None,
            limits: None,
            rfqs: None,
        }
    }

    /// Hold posted observations on `observations`, the board the engine's Live runtime
    /// builds its curves from.
    pub fn with_observation_board(
        mut self,
        observations: Arc<observations::ObservationBoard>,
    ) -> Self {
        self.state = routes::app_state(self.engine.clone(), self.access.clone(), observations);
        self
    }

    /// Add core input assembly and durable results through existing backend ports.
    pub fn with_core_workflow(
        mut self,
        core: Arc<convex_engine::core_workflow::CoreWorkflow>,
    ) -> Self {
        self.core = Some(core);
        self
    }

    /// Accept live quotes for the Live runtime over `POST /api/v1/market/quotes`.
    pub fn with_quote_ingress(mut self, quotes: Arc<market::QuoteIngress>) -> Self {
        self.quotes = Some(quotes);
        self
    }

    /// Record in `audit` while serving: monitor each book's limits, recording each status
    /// change and publishing it to `subscribe_limits` sessions, under the configuration's
    /// clear hold and record retention; and take clients' requests for quote, recording
    /// each transition. Both write through one writer, so entries commit in ID order.
    pub fn with_audit_records(
        mut self,
        audit: Arc<dyn convex_engine::ports::storage::AuditStore>,
    ) -> Self {
        let writer = audit_writer::AuditWriter::new(audit);
        let hold = std::time::Duration::from_secs(self.config.limits.clear_hold_seconds);
        self.limits = Some(limit_monitor::LimitMonitor::new(
            writer.clone(),
            hold,
            self.config.limits.record_retention_days,
        ));
        self.rfqs = Some(rfq_desk::RfqDesk::new(writer));
        self
    }

    /// Build the router.
    pub fn router(&self) -> Router {
        let origins: Vec<HeaderValue> = self
            .config
            .access
            .cors_origins
            .iter()
            .filter_map(|origin| HeaderValue::from_str(origin).ok())
            .collect();
        let cors = CorsLayer::new()
            .allow_origin(origins.clone())
            .allow_methods([
                axum::http::Method::GET,
                axum::http::Method::POST,
                axum::http::Method::PUT,
                axum::http::Method::DELETE,
                axum::http::Method::HEAD,
            ])
            .allow_headers([
                axum::http::header::AUTHORIZATION,
                axum::http::header::CONTENT_TYPE,
                HeaderName::from_static("idempotency-key"),
                axum::http::header::IF_MATCH,
            ])
            .expose_headers([
                HeaderName::from_static("x-convex-profile"),
                HeaderName::from_static("x-convex-data-quality"),
                HeaderName::from_static("x-convex-reference-version"),
                HeaderName::from_static("x-convex-curve-version"),
                HeaderName::from_static("x-convex-curve-versions"),
                HeaderName::from_static("x-convex-pricing-config"),
                HeaderName::from_static("x-convex-activation"),
                HeaderName::from_static("x-convex-known-at"),
                HeaderName::from_static("etag"),
            ]);

        let profile = self.config.profile;
        let mut router = routes::router_over(self.state.clone(), self.config.websocket_enabled);
        if let Some(core) = &self.core {
            router = router.layer(Extension(core.clone()));
        }
        if let Some(quotes) = &self.quotes {
            router = router.layer(Extension(quotes.clone()));
        }
        if let Some(limits) = &self.limits {
            router = router
                .layer(Extension(limits.feed()))
                .layer(Extension(limits.book_feed()))
                .layer(Extension(limits.records()));
        }
        if let Some(rfqs) = &self.rfqs {
            router = router.layer(Extension(rfqs.clone()));
        }
        // HTTP configuration fixtures must prefix the replay this composition runs.
        if let Some(quotes) = &self.config.quotes_file {
            router = router.layer(Extension(configuration_admin::ConfigurationTrace(
                quotes.into(),
            )));
        }
        if let Some(dir) = &self.config.admin_ui_dir {
            router = router.nest_service("/admin", built_app(dir));
        }
        if let Some(dir) = &self.config.desk_ui_dir {
            router = router.nest_service("/desk", built_app(dir));
        }
        router
            .layer(Extension(profile))
            .layer(Extension(access::http::AllowedOrigins(origins.clone())))
            .layer(cors)
            .layer(middleware::from_fn_with_state(
                (self.access.clone(), access::http::AllowedOrigins(origins)),
                access::http::guard_origin,
            ))
            .layer(middleware::map_response(
                move |mut response: Response| async move {
                    if profile == ServerProfile::Demo {
                        response
                            .headers_mut()
                            .insert("x-convex-profile", HeaderValue::from_static("demo"));
                        response
                            .headers_mut()
                            .insert("x-convex-data-quality", HeaderValue::from_static("demo"));
                    }
                    response
                },
            ))
    }

    /// Bind only after validated composition; SIGINT/SIGTERM drains the engine and transport sessions.
    pub async fn start(&self) -> Result<(), StartupError> {
        self.config.validate_startup()?;
        self.validate_access()?;
        let listener = match TcpListener::bind(self.config.bind_address()?).await {
            Ok(listener) => listener,
            Err(error) => {
                self.engine.shutdown().await?;
                return Err(error.into());
            }
        };
        self.serve_until(listener, termination_signal()).await
    }

    /// Serve a supplied listener with an explicit shutdown trigger, for embedders and lifecycle tests.
    pub async fn serve_until(
        &self,
        listener: TcpListener,
        shutdown: impl std::future::Future<Output = ()> + Send + 'static,
    ) -> Result<(), StartupError> {
        self.config.validate_startup()?;
        self.validate_access()?;
        if !listener.local_addr()?.ip().is_loopback() {
            return Err(access::AccessError::InvalidPolicy.into());
        }
        let (policy_stop, policy_rx) = tokio::sync::watch::channel(false);
        let policy_task =
            if self.access.is_configured() {
                self.config.access.policy_file.as_ref().map(|path| {
                    tokio::spawn(self.access.clone().watch_policy(path.clone(), policy_rx))
                })
            } else {
                None
            };
        info!("Starting Convex server on {}", listener.local_addr()?);
        // The limit monitor runs while the server serves, off the tick path, on a thread
        // of its own: its evaluations and audit commits are synchronous work that would
        // otherwise hold a worker serving requests, ticks and sessions.
        let (monitor_stop, monitor_rx) = tokio::sync::watch::channel(false);
        let monitor = self.limits.clone().map(|limits| {
            let engine = self.engine.clone();
            let handle = tokio::runtime::Handle::current();
            let monitor_rx = monitor_rx.clone();
            tokio::task::spawn_blocking(move || handle.block_on(limits.run(engine, monitor_rx)))
        });
        // The scheduled close, when configured, on a thread of its own as the monitor is:
        // a close of each watched book is synchronous work that would hold a worker.
        let close_schedule = self.config.books.close_time().map(|time| {
            let state = self.state.clone();
            let handle = tokio::runtime::Handle::current();
            let stop = monitor_rx.clone();
            tokio::task::spawn_blocking(move || handle.block_on(book_close::run(state, time, stop)))
        });
        // The RFQ desk expires what the last run left open before it takes a request, then
        // each request at its deadline, on a thread of its own as the monitor does: its
        // restart scan and expiry commits would otherwise hold a worker.
        let rfq_desk = self.rfqs.clone().map(|rfqs| {
            let handle = tokio::runtime::Handle::current();
            tokio::task::spawn_blocking(move || handle.block_on(rfqs.run(monitor_rx)))
        });
        let engine = self.engine.clone();
        let shutdown_error = Arc::new(tokio::sync::Mutex::new(None));
        let captured = shutdown_error.clone();
        let result = axum::serve(listener, self.router())
            .with_graceful_shutdown(async move {
                shutdown.await;
                if let Err(error) = engine.shutdown().await {
                    *captured.lock().await = Some(error);
                }
            })
            .await;
        let _ = policy_stop.send(true);
        let _ = monitor_stop.send(true);
        if let Some(task) = policy_task {
            task.await.map_err(|_| access::AccessError::Unavailable)?;
        }
        if let Some(task) = monitor {
            if let Err(error) = task.await {
                tracing::error!(%error, "Limit monitor task failed");
            }
        }
        if let Some(task) = rfq_desk {
            if let Err(error) = task.await {
                tracing::error!(%error, "RFQ desk task failed");
            }
        }
        if let Some(task) = close_schedule {
            if let Err(error) = task.await {
                tracing::error!(%error, "Book close schedule task failed");
            }
        }
        self.engine.shutdown().await?;
        if let Some(error) = shutdown_error.lock().await.take() {
            return Err(error.into());
        }
        result?;
        Ok(())
    }
    fn validate_access(&self) -> Result<(), access::AccessError> {
        match self.config.access.mode {
            access::identity::AccessMode::LocalDevelopment
                if self.access.is_local_development() =>
            {
                Ok(())
            }
            access::identity::AccessMode::Required
                if self.access.is_configured() && !self.access.is_local_development() =>
            {
                Ok(())
            }
            _ => Err(access::AccessError::InvalidPolicy),
        }
    }
}
/// A built app, the admin's or the desk's: static files outside the API access layer
/// (they carry no data), with unknown paths falling back to its single page. The page
/// holds a pasted bearer token in memory, so it loads scripts and connects only to its
/// own origin and cannot be framed.
fn built_app(dir: &str) -> Router {
    use axum::http::header;
    use tower_http::services::{ServeDir, ServeFile};
    use tower_http::set_header::SetResponseHeaderLayer;
    let index = std::path::Path::new(dir).join("index.html");
    let files = ServeDir::new(dir).fallback(ServeFile::new(index));
    Router::new()
        .fallback_service(files)
        .layer(SetResponseHeaderLayer::overriding(
            header::CONTENT_SECURITY_POLICY,
            HeaderValue::from_static(
                "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline';                  img-src 'self' data:; connect-src 'self'; frame-ancestors 'none';                  base-uri 'none'; form-action 'none'",
            ),
        ))
        .layer(SetResponseHeaderLayer::overriding(
            header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        ))
        .layer(SetResponseHeaderLayer::overriding(
            header::REFERRER_POLICY,
            HeaderValue::from_static("no-referrer"),
        ))
}

async fn termination_signal() {
    #[cfg(unix)]
    {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut terminate) => {
                tokio::select! { _ = tokio::signal::ctrl_c() => {}, _ = terminate.recv() => {} }
            }
            Err(error) => {
                tracing::error!("Cannot register termination signal: {error}");
            }
        }
    }
    #[cfg(not(unix))]
    {
        if let Err(error) = tokio::signal::ctrl_c().await {
            tracing::error!("Cannot register interrupt signal: {error}");
        }
    }
}
