use axum::{
    Json, Router,
    extract::State,
    http::StatusCode,
    middleware,
    routing::{delete, get, post, put},
};
use serde_json::{Value, json};
use std::sync::Arc;

use crate::{AppState, auth, handlers, utils::api_guard::api_guard_middleware};

mod balance_changes;
pub use balance_changes::{
    BalanceChangesQuery, EnrichedBalanceChange, SwapInfo, get_balance_changes_internal,
};
pub(crate) use balance_changes::{
    BalanceChangesReadSource, get_balance_changes_from_source, resolve_balance_changes_read_source,
};

mod monitored_accounts;

async fn health_check(
    State(state): State<Arc<AppState>>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    // Test database connection
    let db_connected = sqlx::query("SELECT 1")
        .fetch_one(&state.db_pool)
        .await
        .is_ok();

    let pool_size = state.db_pool.size();
    let idle_connections = state.db_pool.num_idle();
    let background_jobs = state.background_jobs_status.snapshot().await;

    if !db_connected {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "status": "unhealthy",
                "timestamp": chrono::Utc::now().to_rfc3339(),
                "database": {
                    "connected": false,
                    "error": "Database connection failed"
                },
                "background_jobs": {
                    "local": background_jobs,
                    "global": null
                }
            })),
        ));
    }

    let global_background_jobs = crate::jobs::leadership::global_snapshot(&state.db_pool)
        .await
        .ok()
        .flatten();

    Ok(Json(json!({
        "status": "healthy",
        "timestamp": chrono::Utc::now().to_rfc3339(),
        "database": {
            "connected": true,
            "pool_size": pool_size,
            "idle_connections": idle_connections
        },
        "background_jobs": {
            "local": background_jobs,
            "global": global_background_jobs
        }
    })))
}

pub fn create_routes(state: Arc<AppState>) -> Router {
    Router::new()
        // Health check
        .route("/api/health", get(health_check))
        // Background-job health: per-queue last success/failure/backlog and
        // staleness; 503 while anything is stale. Admin Basic Auth.
        .route("/api/jobs/health", get(crate::jobs::watchdog::jobs_health))
        .route(
            "/api/public/dashboard/aum",
            get(handlers::public_dashboard::get_public_dashboard_aum),
        )
        .route("/api/app-events", get(handlers::events::app_events))
        // Balance changes endpoint
        .route(
            "/api/balance-changes",
            get(balance_changes::get_balance_changes),
        )
        .route(
            "/api/recent-activity",
            get(handlers::history::get_recent_activity),
        )
        .route(
            "/api/recent-activity/senders",
            get(handlers::history::get_recent_activity_senders),
        )
        .route(
            "/api/recent-activity/recipients",
            get(handlers::history::get_recent_activity_recipients),
        )
        // Balance history endpoints
        .route(
            "/api/balance-history/chart",
            get(handlers::history::get_balance_chart),
        )
        .route(
            "/api/confidential/public-assets",
            get(handlers::user::assets::get_confidential_public_assets),
        )
        .route(
            "/api/confidential/history-refresh/status",
            get(handlers::intents::confidential::history_refresh::get_confidential_history_refresh_status),
        )
        .route(
            "/api/confidential/history-refresh",
            post(handlers::intents::confidential::history_refresh::refresh_confidential_history),
        )
        .route(
            "/api/balance-history/export",
            get(handlers::history::export_balance),
        )
        .route(
            "/api/proposals/refresh",
            post(handlers::public_history::proposals::refresh::refresh_public_proposal),
        )
        // Token endpoints
        .route(
            "/api/token/metadata",
            get(handlers::token::metadata::get_token_metadata),
        )
        .route(
            "/api/token/popular-assets",
            get(handlers::token::popular_assets::get_popular_assets_by_activity),
        )
        .route(
            "/api/token/storage-deposit/is-registered",
            get(handlers::token::storage_deposit::is_registered::is_storage_deposit_registered),
        )
        .route(
            "/api/token/storage-deposit/is-registered/batch",
            post(handlers::token::storage_deposit::is_registered::get_batch_storage_deposit_is_registered),
        )
        .route(
            "/api/token/storage-deposit/sponsor-allowed",
            get(handlers::token::storage_deposit::is_registered::get_sponsor_storage_allowed),
        )
        .route(
            "/api/treasury/policy",
            get(handlers::treasury::policy::get_treasury_policy)
        )
        .route(
            "/api/treasury/config",
            get(handlers::treasury::config::get_treasury_config)
                .put(handlers::treasury::config::update_treasury_settings),
        )
        .route(
            "/api/treasury/check-handle-unused",
            get(handlers::treasury::check_handle_unused::check_handle_unused)
        )
        .route(
            "/api/treasury/create-stream",
            post(handlers::treasury::create::create_treasury_stream)
        )
        .route(
            "/api/treasury/whitelist-request",
            post(handlers::treasury::whitelist_request::submit_whitelist_request)
        )
        // User endpoints
        .route(
            "/api/user/treasuries",
            get(handlers::user::treasuries::get_user_treasuries),
        )
        .route(
            "/api/user/treasuries/save",
            post(handlers::user::treasuries::save_user_treasury),
        )
        .route(
            "/api/user/treasuries/hide",
            post(handlers::user::treasuries::hide_user_treasury),
        )
        .route(
            "/api/user/treasuries/remove",
            post(handlers::user::treasuries::remove_user_treasury),
        )
        .route(
            "/api/user/assets",
            get(handlers::user::assets::get_user_assets),
        )
        .route(
            "/api/user/profile",
            get(handlers::user::profile::get_profile)
                .put(handlers::user::profile::update_profile),
        )
        .route(
            "/api/user/check-account-exists",
            get(handlers::user::check_account_exists::check_account_exists),
        )
        .route(
            "/api/user/lockup",
            get(handlers::user::lockup::get_user_lockup),
        )
        .route(
            "/api/user/staking-validator",
            get(handlers::user::staking::get_staking_validator_details),
        )
        // Proposals endpoints
        .route(
            "/api/proposals/{dao_id}",
            get(handlers::proposals::get_proposals::get_proposals),
        )
        .route(
            "/api/proposal/{dao_id}/{proposal_id}",
            get(handlers::proposals::get_proposals::get_proposal),
        )
        .route(
            "/api/proposals/{dao_id}/proposers",
            get(handlers::proposals::get_proposals::get_dao_proposers),
        )
        .route(
            "/api/proposals/{dao_id}/approvers",
            get(handlers::proposals::get_proposals::get_dao_approvers),
        )
        .route(
            "/api/proposal/{dao_id}/{proposal_id}/tx",
            get(handlers::proposals::tx::find_proposal_execution_transaction),
        )
        .route(
            "/api/proposal/{dao_id}/{proposal_id}/staking-amount",
            get(handlers::proposals::staking_amount::get_proposal_staking_amount),
        )
        .route(
            "/api/receipt/search",
            get(handlers::proposals::tx::search_receipt),
        )
        .route(
            "/api/prices/token-at-timestamp",
            get(handlers::proposals::tx::get_token_price_at_timestamp),
        )
        // Lookup endpoints
        .route(
            "/api/lockup/pool",
            get(handlers::lookup::pool::get_lockup_pool),
        )
        // Bulk payment endpoints
        .route(
            "/api/bulk-payment/get",
            get(handlers::bulkpayment::get::get_batch_payment),
        )
        .route(
            "/api/bulk-payment/submit-list",
            post(handlers::bulkpayment::submit::submit_list),
        )
        .route(
            "/api/bulk-payment/storage-credits",
            get(handlers::bulkpayment::storage_credits::get_storage_credits),
        )
        .route(
            "/api/export-history",
            get(handlers::history::get_export_history),
        )
        .route(
            "/api/bulk-payment/list/{list_id}",
            get(handlers::bulkpayment::transactions::get_list_status),
        )
        .route(
            "/api/bulk-payment/list/{list_id}/transactions",
            get(handlers::bulkpayment::transactions::get_transactions),
        )
        .route(
            "/api/bulk-payment/list/{list_id}/transaction/{recipient}",
            get(handlers::bulkpayment::transactions::get_transaction_hash),
        )
        // Relay endpoints
        .route(
            "/api/relay/delegate-action",
            post(handlers::relay::submit::relay_delegate_action),
        )
        .route(
            "/api/relay/submissions/{id}",
            get(handlers::relay::operations::status::get_relay_submission),
        )
        .route(
            "/internal/api/relay/submissions",
            get(handlers::relay::operations::admin::list_unfinished),
        )
        .route(
            "/internal/api/relay/submissions/{id}",
            get(handlers::relay::operations::admin::get_submission),
        )
        .route(
            "/internal/api/relay/submissions/{id}/retrigger",
            post(handlers::relay::operations::admin::retrigger),
        )
        .route(
            "/internal/api/relay/submissions/{id}/resume",
            post(handlers::relay::operations::admin::resume),
        )
        // Monitored accounts endpoints
        .route(
            "/api/monitored-accounts",
            post(monitored_accounts::add_monitored_account)
        )
        // Intents endpoints
        .route(
            "/api/intents/search-tokens",
            get(handlers::intents::search_tokens::search_tokens),
        )
        .route(
            "/api/intents/deposit-address",
            post(handlers::intents::deposit_address::get_deposit_address),
        )
        .route(
            "/api/intents/deposit-tracker",
            get(handlers::intents::deposit_tracker::api::get_deposit_tracker),
        )
        .route(
            "/api/intents/deposit-tokens",
            get(handlers::intents::bridge_tokens::get_deposit_tokens),
        )
        .route(
            "/api/intents/swap-tokens",
            get(handlers::intents::bridge_tokens::get_swap_tokens),
        )
        .route(
            "/api/intents/bridge-tokens",
            get(handlers::intents::bridge_tokens::get_bridge_tokens),
        )
        .route(
            "/api/intents/quote",
            post(handlers::intents::quote::get_quote),
        )
        .route(
            "/api/intents/swap-status",
            get(handlers::intents::swap_status::get_swap_status),
        )
        .route(
            "/api/intents/quote-by-deposit-address",
            get(handlers::intents::swap_status::get_quote_by_deposit_address),
        )
        .route(
            "/api/intents/status",
            get(handlers::intents::system_status::get_system_status),
        )
        // Warnings endpoints
        .route(
            "/api/warnings",
            get(handlers::warnings::public::get_warnings),
        )
        .route(
            "/internal/warnings",
            get(handlers::warnings::admin_page::serve_admin_page),
        )
        .route(
            "/internal/api/warnings",
            get(handlers::warnings::admin::list_warnings)
                .post(handlers::warnings::admin::create_warning),
        )
        .route(
            "/internal/api/warnings/{id}",
            put(handlers::warnings::admin::update_warning)
                .delete(handlers::warnings::admin::delete_warning),
        )
        .route(
            "/internal/api/audit-log",
            get(handlers::warnings::admin::get_audit_log),
        )
        .route(
            "/internal/api/status-incidents",
            get(handlers::status::incidents::get_status_incidents),
        )
        .route(
            "/internal/api/analytics/treasury-monthly",
            get(handlers::analytics::get_treasury_monthly),
        )
        .route(
            "/api/oh-dear/status/{service}",
            get(handlers::status::get_status),
        )
        .route(
            "/api/confidential-intents/generate-intent",
            post(handlers::intents::confidential::generate_intent::generate_intent),
        )
        .route(
            "/api/confidential-intents/bulk-payment/prepare",
            post(
                handlers::intents::confidential::bulk_payment_prepare::bulk_payment_prepare,
            ),
        )
        .route(
            "/api/confidential-intents/bulk-payment/confirm",
            post(
                handlers::intents::confidential::bulk_payment_confirm::bulk_payment_confirm,
            ),
        )
        .route(
            "/api/confidential-intents/bulk-payment/activation",
            get(handlers::intents::confidential::bulk_activation::get_bulk_activation_status),
        )
        .route(
            "/api/confidential-intents/bulk-payment/activation/prepare",
            post(handlers::intents::confidential::bulk_activation::prepare_bulk_activation),
        )
        // Proxy endpoints - catch-all for external API
        .route(
            "/api/proxy/{*path}",
            get(handlers::proxy::external::proxy_external_api),
        )
        // Auth endpoints
        .route(
            "/api/auth/challenge",
            post(auth::handlers::create_challenge),
        )
        .route("/api/auth/login", post(auth::handlers::login))
        .route(
            "/api/auth/accept-terms",
            post(auth::handlers::accept_terms),
        )
        .route("/api/auth/me", get(auth::handlers::get_me))
        .route("/api/auth/logout", post(auth::handlers::logout))
        // Chains endpoint
        .route(
            "/api/chains",
            get(handlers::chains::get_chains),
        )
        // Address book endpoints
        .route(
            "/api/address-book",
            get(handlers::address_book::list_address_book)
                .post(handlers::address_book::create_address_book_entries)
                .delete(handlers::address_book::delete_address_book_entries),
        )
        .route(
            "/api/address-book/export",
            get(handlers::address_book::export_address_book),
        )
        // Proposal template (custom-proposal framework) endpoints
        .route(
            "/api/treasury/{dao_id}/proposal-templates",
            get(handlers::proposal_templates::list_proposal_templates)
                .post(handlers::proposal_templates::create_proposal_template),
        )
        .route(
            "/api/treasury/{dao_id}/proposal-templates/{id}",
            put(handlers::proposal_templates::update_proposal_template)
                .delete(handlers::proposal_templates::delete_proposal_template),
        )
        // Custom Requests feature flag (opt-in, gated on ChangePolicy)
        .route(
            "/api/treasury/{dao_id}/custom-requests",
            get(handlers::treasury::custom_requests::get_custom_requests_setting)
                .put(handlers::treasury::custom_requests::set_custom_requests_setting),
        )
        // Member invite + join request endpoints
        .route(
            "/api/treasury/{dao_id}/member-invites",
            post(handlers::member_invites::create_member_invite),
        )
        .route(
            "/api/member-invites/{token}",
            get(handlers::member_invites::get_member_invite),
        )
        .route(
            "/api/member-invites/{token}/join",
            post(handlers::member_invites::join_via_invite),
        )
        .route(
            "/api/treasury/{dao_id}/member-join-requests/me",
            get(handlers::member_invites::get_my_member_join_status),
        )
        .route(
            "/api/treasury/{dao_id}/member-join-requests",
            get(handlers::member_invites::list_member_join_requests),
        )
        .route(
            "/api/treasury/{dao_id}/member-join-requests/approve",
            post(handlers::member_invites::approve_member_join_requests),
        )
        .route(
            "/api/treasury/{dao_id}/member-join-requests/{id}",
            delete(handlers::member_invites::cancel_member_join_request),
        )
        // DAO endpoints
        .route(
            "/api/dao/mark-dirty",
            post(handlers::dao::mark_dirty),
        )
        .route(
            "/api/dao/receipt-metric",
            post(handlers::dao::record_receipt_metric),
        )
        // Subscription endpoints
        .route(
            "/api/subscription/plans",
            get(handlers::subscription::get_plans),
        )
        .route(
            "/api/subscription/{account_id}",
            get(handlers::subscription::get_subscription_status),
        )
        // Telegram bot endpoints
        .route(
            "/api/telegram/webhook",
            post(handlers::telegram::webhook::handle_telegram_webhook),
        )
        .route(
            "/api/telegram/connect",
            get(handlers::telegram::connect::get_chat_info)
                .post(handlers::telegram::connect::connect_treasuries)
                .delete(handlers::telegram::connect::disconnect_treasury),
        )
        .route(
            "/api/telegram/status",
            get(handlers::telegram::connect::get_status),
        )
        // Route-controls admin endpoints
        .route(
            "/internal/api/route-controls",
            get(handlers::route_controls::admin::list_route_controls)
                .put(handlers::route_controls::admin::upsert_route_control),
        )
        .route(
            "/internal/api/route-controls/audit",
            get(handlers::route_controls::admin::get_route_controls_audit),
        )
        // Sponsor-block admin endpoints
        .route(
            "/internal/api/sponsor-blocks",
            get(handlers::relay::sponsor::admin::list_sponsor_blocks)
                .post(handlers::relay::sponsor::admin::create_sponsor_block),
        )
        .route(
            "/internal/api/sponsor-blocks/{id}/lift",
            post(handlers::relay::sponsor::admin::lift_sponsor_block),
        )
        // Apply the api_guard middleware to every route in this router.
        // It enforces pause switches and per-IP rate limits.
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            api_guard_middleware,
        ))
        .with_state(state)
}

/// Read-only endpoints consumed by the Trezu Wallet connector script, which
/// runs on the calling dapp's origin. Mounted in `main.rs` behind an
/// any-origin, credential-less CORS layer — the main API's origin allow-list
/// would block it.
pub fn create_wallet_adapter_routes(state: Arc<AppState>) -> Router {
    Router::new()
        .route(
            "/api/wallet-adapter/proposal/{dao_id}/{proposal_id}",
            get(handlers::proposals::get_proposals::get_proposal),
        )
        .route(
            "/api/wallet-adapter/proposal/{dao_id}/{proposal_id}/tx",
            get(handlers::proposals::tx::find_proposal_execution_transaction),
        )
        .route(
            "/api/wallet-adapter/tx-status/{tx_hash}/{sender_id}",
            get(handlers::wallet_adapter::get_tx_status),
        )
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            api_guard_middleware,
        ))
        .with_state(state)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[sqlx::test]
    async fn health_stays_healthy_when_local_process_is_not_leader(pool: sqlx::PgPool) {
        let state = Arc::new(crate::utils::test_utils::build_test_state(pool));

        let Json(body) = health_check(State(state))
            .await
            .expect("non-leader health response should remain successful");

        assert_eq!(body["status"], "healthy");
        assert_eq!(body["background_jobs"]["local"]["role"], "starting");
    }
}
