//! Route definitions.

use std::sync::Arc;

use axum::routing::{get, post, put};
use axum::Router;

use convex_engine::ports::approval::ApprovalPolicyKey;
use convex_engine::ports::market_override::MarketOverrideKey;
use convex_engine::PricingEngine;

use crate::approvals;
use crate::book_close;
use crate::books;
use crate::handlers::{self, AppState};
use crate::limit_acknowledgements;
use crate::limits;
use crate::reference;
use crate::websocket::{self, WebSocketState};

/// Create the API router.
///
/// # Arguments
/// * `engine` - The pricing engine
pub fn create_router(engine: Arc<PricingEngine>) -> Router {
    create_router_with_websocket(engine, true)
}

/// Create the API router with optional WebSocket routes on the HTTP listener.
pub fn create_router_with_websocket(engine: Arc<PricingEngine>, enabled: bool) -> Router {
    create_router_with_access(engine, enabled, crate::access::AccessControl::deny_all())
}

/// Compose explicit access control; default constructors deny protected requests.
/// Portfolios and books live in the engine's reference repository.
pub fn create_router_with_access(
    engine: Arc<PricingEngine>,
    websocket_enabled: bool,
    access: Arc<crate::access::AccessControl>,
) -> Router {
    router_over(app_state(engine, access, Arc::default()), websocket_enabled)
}

/// The routes' state over `engine`, `access` and the observations held.
pub(crate) fn app_state(
    engine: Arc<PricingEngine>,
    access: Arc<crate::access::AccessControl>,
    observations: Arc<crate::observations::ObservationBoard>,
) -> Arc<AppState> {
    Arc::new(AppState {
        analytics_slots: Arc::new(tokio::sync::Semaphore::new(
            engine.config().max_concurrent_calcs.min(64),
        )),
        access,
        engine,
        ws_state: WebSocketState::new(),
        limit_writes: tokio::sync::Mutex::new(()),
        approval_writes: Default::default(),
        observations,
    })
}

/// The API router over `state`.
pub(crate) fn router_over(state: Arc<AppState>, websocket_enabled: bool) -> Router {
    let access = state.access.clone();
    let router = Router::new()
        // Health
        .route("/live", get(handlers::health))
        .route("/ready", get(handlers::readiness))
        .route("/strategy-ready", get(crate::health::strategy_readiness))
        .route("/api/v1/dependencies", get(crate::health::dependencies))
        .route("/api/v1/runtime", get(handlers::runtime_health))
        .route("/metrics", get(crate::telemetry::render))
        .route("/api/v1/runtime/results", get(handlers::runtime_results))
        .route(
            "/api/v1/runtime/curves",
            get(crate::curves::get_live_curve_groups),
        )
        .route("/api/v1/runtime/valuation", post(handlers::runtime_value))
        .route("/api/v1/market/quotes", post(crate::market::post_quotes))
        .route(
            "/api/v1/market/observations",
            get(crate::observations::get_observations).post(crate::observations::post_observations),
        )
        .route(
            "/api/v1/market/levels",
            get(crate::desk_levels::get_levels).post(crate::desk_levels::post_levels),
        )
        .route(
            "/api/v1/market/overrides",
            get(crate::market_overrides::get_overrides).put(crate::market_overrides::put_override),
        )
        .route(
            "/api/v1/market/overrides/propose",
            post(crate::market_overrides::propose_override),
        )
        .route(
            "/api/v1/market/overrides/trial",
            post(crate::market_overrides::trial_override),
        )
        .route(
            "/api/v1/market/overrides/approve",
            post(approvals::approve::<MarketOverrideKey>),
        )
        .route(
            "/api/v1/market/overrides/withdraw",
            post(approvals::withdraw::<MarketOverrideKey>),
        )
        .route("/api/v1/market/sets", get(crate::market_data_sets::get_set))
        .route(
            "/api/v1/market/sets/curves",
            get(crate::market_data_sets::get_set_curves),
        )
        .route(
            "/api/v1/market/sets/index-levels",
            get(crate::market_data_sets::get_set_index_levels),
        )
        .route(
            "/api/v1/market/sets/freeze",
            post(crate::market_data_sets::post_freeze),
        )
        .route(
            "/api/v1/market/sets/sign-off",
            post(crate::market_data_sets::post_sign_off),
        )
        .route(
            "/api/v1/approval-policies",
            get(approvals::get_policies).put(approvals::put_policy),
        )
        .route(
            "/api/v1/approval-policies/approve",
            post(approvals::approve::<ApprovalPolicyKey>),
        )
        .route(
            "/api/v1/approval-policies/withdraw",
            post(approvals::withdraw::<ApprovalPolicyKey>),
        )
        .route(
            "/api/v1/rfqs",
            get(crate::rfqs::list).post(crate::rfqs::ingest).layer(
                axum::extract::DefaultBodyLimit::max(convex_engine::ports::rfq::MAX_RFQ_BODY_BYTES),
            ),
        )
        .route("/api/v1/rfqs/:rfq_key", get(crate::rfqs::records))
        .route("/api/v1/rfqs/:rfq_key/quote", post(crate::rfqs::quote))
        .route("/api/v1/rfqs/:rfq_key/pass", post(crate::rfqs::pass))
        .route("/api/v1/rfqs/:rfq_key/outcome", post(crate::rfqs::outcome))
        .route("/api/v1/analytics", post(crate::analytics::calculate))
        .route("/api/v1/analytics/curves", post(crate::curves::save_curve))
        .route(
            "/api/v1/analytics/fixings",
            post(crate::core_workflow::save_fixings),
        )
        .route(
            "/api/v1/analytics/snapshots",
            post(crate::core_workflow::assemble),
        )
        .route(
            "/api/v1/analytics/snapshots/:snapshot_id",
            get(crate::core_workflow::snapshot),
        )
        .route(
            "/api/v1/analytics/snapshots/:snapshot_id/run/:calculation",
            post(crate::core_workflow::run),
        )
        .route(
            "/api/v1/analytics/results/:result_id",
            get(crate::core_workflow::result),
        )
        .route(
            "/api/v1/configuration/schema",
            get(crate::configuration_admin::schema),
        )
        .route(
            "/api/v1/configuration/:id",
            get(crate::configuration_admin::effective),
        )
        .route(
            "/api/v1/configuration/:id/history",
            get(crate::configuration_admin::history),
        )
        .route(
            "/api/v1/configuration/:id/versions/:version",
            get(crate::configuration_admin::version),
        )
        .route(
            "/api/v1/configuration/:id/diff",
            get(crate::configuration_admin::version_diff),
        )
        .route(
            "/api/v1/configuration/diff",
            post(crate::configuration_admin::diff).layer(axum::extract::DefaultBodyLimit::max(
                crate::access::http::MAX_CONFIGURATION_REQUEST,
            )),
        )
        .route(
            "/api/v1/configuration/validate",
            post(crate::configuration_admin::validate).layer(axum::extract::DefaultBodyLimit::max(
                crate::access::http::MAX_CONFIGURATION_REQUEST,
            )),
        )
        .route(
            "/api/v1/configuration/:id/stage",
            post(crate::configuration_admin::stage).layer(axum::extract::DefaultBodyLimit::max(
                crate::access::http::MAX_CONFIGURATION_REQUEST,
            )),
        )
        .route(
            "/api/v1/configuration/:id/activate",
            post(crate::configuration_admin::activate).layer(axum::extract::DefaultBodyLimit::max(
                crate::access::http::MAX_CONFIGURATION_REQUEST,
            )),
        )
        .route(
            "/api/v1/configuration/:id/rollback",
            post(crate::configuration_admin::rollback).layer(axum::extract::DefaultBodyLimit::max(
                crate::access::http::MAX_CONFIGURATION_REQUEST,
            )),
        )
        .route("/health", get(handlers::health))
        .route("/api/v1/health", get(handlers::health))
        // Bond Reference Data CRUD
        .route(
            "/api/v1/bonds",
            get(reference::list_bonds).post(reference::create_bond),
        )
        .route("/api/v1/bonds/batch", post(reference::batch_create_bonds))
        .route("/api/v1/bonds/isin/:isin", get(reference::get_bond_by_isin))
        .route(
            "/api/v1/bonds/cusip/:cusip",
            get(reference::get_bond_by_cusip),
        )
        .route(
            "/api/v1/bonds/:instrument_id",
            get(reference::get_bond)
                .put(reference::update_bond)
                .delete(reference::delete_bond),
        )
        .route(
            "/api/v1/bonds/:instrument_id/versions/:version",
            get(reference::get_bond_version),
        )
        .route(
            "/api/v1/bonds/:instrument_id/calculate",
            post(crate::calculator::calculate_bond).layer(axum::extract::DefaultBodyLimit::max(
                crate::calculator::MAX_CALCULATOR_REQUEST_BYTES,
            )),
        )
        .route(
            "/api/v1/reference/commits/:key",
            get(reference::get_reference_commit),
        )
        .route(
            "/api/v1/reference/transactions",
            post(reference::commit_reference_transaction)
                .layer(axum::extract::DefaultBodyLimit::max(8 * 1024 * 1024)),
        )
        .route(
            "/api/v1/reference/resolve",
            post(reference::resolve_reference_at),
        )
        .route(
            "/api/v1/reference/import",
            post(reference::import_reference).layer(axum::extract::DefaultBodyLimit::max(
                convex_ext_file::MAX_REFERENCE_IMPORT_BYTES as usize,
            )),
        )
        .route(
            "/api/v1/reference/masters/versions",
            get(reference::list_master_versions),
        )
        .route(
            "/api/v1/reference/masters/record",
            get(reference::get_master_record),
        )
        .route(
            "/api/v1/reference/masters/:kind",
            get(reference::list_masters),
        )
        .route(
            "/api/v1/reference/calendars",
            put(crate::calendars::put_calendar),
        )
        .route(
            "/api/v1/reference/calendars/approve",
            post(approvals::approve::<crate::calendars::CalendarKey>),
        )
        .route(
            "/api/v1/reference/calendars/withdraw",
            post(approvals::withdraw::<crate::calendars::CalendarKey>),
        )
        .route(
            "/api/v1/reference/calendars/proposals",
            get(crate::calendars::get_proposals),
        )
        .route(
            "/api/v1/reference/calendars/holidays",
            get(crate::calendars::get_holidays),
        )
        // Quotes (Pricing)
        .route(
            "/api/v1/quotes/:instrument_id",
            get(handlers::get_bond_quote),
        )
        .route("/api/v1/quote", post(handlers::price_single_bond))
        // Curves: one durable owner, the recipe store
        .route(
            "/api/v1/curves",
            get(crate::curves::list_curves).post(crate::curves::save_curve),
        )
        .route(
            "/api/v1/curves/bootstrap",
            post(crate::curves::bootstrap_curve),
        )
        .route("/api/v1/curves/:curve_id", get(crate::curves::get_curve))
        .route(
            "/api/v1/curves/:curve_id/zero/:tenor",
            get(crate::curves::get_curve_zero_rate),
        )
        .route(
            "/api/v1/curves/:curve_id/discount/:tenor",
            get(crate::curves::get_curve_discount_factor),
        )
        .route(
            "/api/v1/curves/:curve_id/forward/:t1/:t2",
            get(crate::curves::get_curve_forward_rate),
        )
        // Batch Pricing
        .route("/api/v1/batch/price", post(handlers::batch_price))
        // ETF iNAV
        .route("/api/v1/etf/inav", post(handlers::calculate_inav))
        .route(
            "/api/v1/etf/inav/batch",
            post(handlers::batch_calculate_inav),
        )
        // ETF SEC Yield & Basket
        .route(
            "/api/v1/etf/sec-yield",
            post(handlers::calculate_sec_yield_handler),
        )
        .route(
            "/api/v1/etf/basket",
            post(handlers::build_creation_basket_handler),
        )
        .route(
            "/api/v1/etf/basket/analyze",
            post(handlers::analyze_basket_handler),
        )
        // Portfolio Analytics
        .route(
            "/api/v1/portfolio/analytics",
            post(handlers::calculate_portfolio_analytics),
        )
        .route(
            "/api/v1/portfolio/analytics/batch",
            post(handlers::batch_calculate_portfolio_analytics),
        )
        .route(
            "/api/v1/portfolio/duration-contribution",
            post(handlers::calculate_duration_contribution),
        )
        .route(
            "/api/v1/portfolio/key-rate-duration",
            post(handlers::calculate_key_rate_duration_handler),
        )
        .route(
            "/api/v1/portfolio/risk-contributions",
            post(handlers::calculate_risk_contributions),
        )
        // Portfolio Bucketing
        .route(
            "/api/v1/portfolio/buckets/sector",
            post(handlers::calculate_sector_bucketing),
        )
        .route(
            "/api/v1/portfolio/buckets/rating",
            post(handlers::calculate_rating_bucketing),
        )
        .route(
            "/api/v1/portfolio/buckets/maturity",
            post(handlers::calculate_maturity_bucketing),
        )
        .route(
            "/api/v1/portfolio/buckets/custom",
            post(handlers::calculate_custom_bucketing),
        )
        .route(
            "/api/v1/portfolio/buckets",
            post(handlers::calculate_all_bucketing),
        )
        // Benchmark Comparison
        .route(
            "/api/v1/benchmark/compare",
            post(handlers::compare_to_benchmark),
        )
        .route(
            "/api/v1/benchmark/active-weights",
            post(handlers::calculate_active_weights),
        )
        .route(
            "/api/v1/benchmark/tracking-error",
            post(handlers::calculate_tracking_error),
        )
        .route(
            "/api/v1/benchmark/attribution",
            post(handlers::calculate_attribution),
        )
        // Liquidity Analytics
        .route(
            "/api/v1/liquidity/metrics",
            post(handlers::calculate_liquidity_metrics_handler),
        )
        .route(
            "/api/v1/liquidity/distribution",
            post(handlers::calculate_liquidity_distribution),
        )
        .route(
            "/api/v1/liquidity/analysis",
            post(handlers::calculate_liquidity_analysis),
        )
        // Credit Quality Analytics
        .route(
            "/api/v1/credit/quality",
            post(handlers::calculate_credit_quality_handler),
        )
        .route(
            "/api/v1/credit/migration-risk",
            post(handlers::calculate_migration_risk_handler),
        )
        .route(
            "/api/v1/credit/analysis",
            post(handlers::calculate_credit_analysis),
        )
        // Books: durable position snapshots from an external book management system
        .route("/api/v1/books", get(books::list_books))
        .route(
            "/api/v1/books/:book_id",
            get(books::get_book)
                .put(books::put_book)
                .layer(axum::extract::DefaultBodyLimit::max(8 * 1024 * 1024)),
        )
        .route("/api/v1/books/:book_id/retire", post(books::retire_book))
        .route(
            "/api/v1/books/:book_id/versions/:version",
            get(books::get_book_version),
        )
        .route(
            "/api/v1/books/:book_id/history",
            get(books::get_book_history),
        )
        // Book limits: two-subject changes, status on request and the pre-trade check
        .route(
            "/api/v1/books/:book_id/limits",
            get(limits::get_limits).put(limits::put_limits),
        )
        .route(
            "/api/v1/books/:book_id/limits/versions/:version",
            get(limits::get_limits_version),
        )
        .route(
            "/api/v1/books/:book_id/limits/history",
            get(limits::get_limits_history),
        )
        .route(
            "/api/v1/books/:book_id/limits/proposal",
            get(limits::get_limit_proposal),
        )
        .route(
            "/api/v1/books/:book_id/limits/proposal/approve",
            post(limits::approve_limits),
        )
        .route(
            "/api/v1/books/:book_id/limits/proposal/withdraw",
            post(limits::withdraw_limits),
        )
        .route(
            "/api/v1/books/:book_id/limits/status",
            get(limits::get_limit_status),
        )
        // Acknowledgements: who has seen a breach, until when; no bound changes
        .route(
            "/api/v1/books/:book_id/limits/acknowledgements",
            get(limit_acknowledgements::get_acknowledgements)
                .post(limit_acknowledgements::acknowledge_limit),
        )
        .route(
            "/api/v1/books/:book_id/limits/acknowledgements/withdraw",
            post(limit_acknowledgements::withdraw_acknowledgement),
        )
        .route(
            "/api/v1/books/:book_id/limits/acknowledgements/versions/:version",
            get(limit_acknowledgements::get_acknowledgements_version),
        )
        .route(
            "/api/v1/books/:book_id/limits/acknowledgements/history",
            get(limit_acknowledgements::get_acknowledgements_history),
        )
        // Recorded status changes, from the monitor's audit store, by cursor
        .route(
            "/api/v1/books/:book_id/limits/records",
            get(limits::get_limit_records),
        )
        // Pre-trade check: status as if proposed changes were applied; stores nothing
        .route(
            "/api/v1/books/:book_id/limits/check",
            post(limits::check_limits),
        )
        // Desk closes, and P&L since the latest
        .route(
            "/api/v1/books/:book_id/close",
            get(book_close::get_close).post(book_close::take_close),
        )
        .route(
            "/api/v1/books/:book_id/close/versions/:version",
            get(book_close::get_close_version),
        )
        .route("/api/v1/books/:book_id/pnl", get(book_close::get_pnl));
    let router = if websocket_enabled {
        router
            .route("/ws", get(websocket::ws_handler))
            .route("/api/v1/ws", get(websocket::ws_handler))
            .route("/api/v1/ws/status", get(websocket::ws_status))
    } else {
        router
    };
    router
        .with_state(state)
        .layer(axum::middleware::from_fn_with_state(
            access,
            crate::access::http::enforce,
        ))
}
