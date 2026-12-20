//! Admin API for pausing / resuming API endpoints.
//!
//! All endpoints are behind `require_admin` (HTTP Basic Auth via `ADMIN_USERS`).
//! Changes are persisted to `api_route_controls`, the in-memory snapshot is
//! refreshed immediately, and a Telegram alert is sent to the ops chat.

use axum::{
    Json,
    extract::{Query, State},
    http::{HeaderMap, StatusCode},
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

use crate::{
    AppState,
    handlers::{
        notifications::formatting::escape_telegram_html,
        warnings::admin::{AdminError, require_admin},
    },
    utils::api_guard::refresh_now,
};

// ─── Known routes list ────────────────────────────────────────────────────────

/// Canonical list of all route patterns. Exposed in GET so the admin UI can
/// populate a dropdown without hard-coding anything in the browser.
///
/// `known_routes_cover_every_public_route` fails if a `.route("…")` path in
/// `src/routes/mod.rs` is missing here, so new routes can't silently drop out
/// of the pause dropdown.
pub const KNOWN_ROUTES: &[(&str, &str)] = &[
    ("*", "ALL"),
    ("/api/health", "GET"),
    ("/api/jobs/health", "GET"),
    ("/api/public/dashboard/aum", "GET"),
    ("/api/app-events", "GET"),
    ("/api/balance-changes", "GET"),
    ("/api/recent-activity", "GET"),
    ("/api/recent-activity/senders", "GET"),
    ("/api/recent-activity/recipients", "GET"),
    ("/api/balance-history/chart", "GET"),
    ("/api/confidential/public-assets", "GET"),
    ("/api/confidential/history-refresh/status", "GET"),
    ("/api/confidential/history-refresh", "POST"),
    ("/api/balance-history/export", "GET"),
    ("/api/proposals/refresh", "POST"),
    ("/api/token/metadata", "GET"),
    ("/api/token/popular-assets", "GET"),
    ("/api/token/storage-deposit/is-registered", "GET"),
    ("/api/token/storage-deposit/is-registered/batch", "POST"),
    ("/api/token/storage-deposit/sponsor-allowed", "GET"),
    ("/api/treasury/policy", "GET"),
    ("/api/treasury/config", "GET"),
    ("/api/treasury/config", "PUT"),
    ("/api/treasury/check-handle-unused", "GET"),
    ("/api/treasury/create-stream", "POST"),
    ("/api/treasury/whitelist-request", "POST"),
    ("/api/user/treasuries", "GET"),
    ("/api/user/treasuries/save", "POST"),
    ("/api/user/treasuries/hide", "POST"),
    ("/api/user/treasuries/remove", "POST"),
    ("/api/user/assets", "GET"),
    ("/api/user/profile", "GET"),
    ("/api/user/profile", "PUT"),
    ("/api/user/check-account-exists", "GET"),
    ("/api/user/lockup", "GET"),
    ("/api/user/staking-validator", "GET"),
    ("/api/proposals/{dao_id}", "GET"),
    ("/api/proposal/{dao_id}/{proposal_id}", "GET"),
    ("/api/proposals/{dao_id}/proposers", "GET"),
    ("/api/proposals/{dao_id}/approvers", "GET"),
    ("/api/proposal/{dao_id}/{proposal_id}/tx", "GET"),
    ("/api/proposal/{dao_id}/{proposal_id}/staking-amount", "GET"),
    ("/api/receipt/search", "GET"),
    ("/api/prices/token-at-timestamp", "GET"),
    ("/api/lockup/pool", "GET"),
    ("/api/bulk-payment/get", "GET"),
    ("/api/bulk-payment/submit-list", "POST"),
    ("/api/bulk-payment/storage-credits", "GET"),
    ("/api/export-history", "GET"),
    ("/api/bulk-payment/list/{list_id}", "GET"),
    ("/api/bulk-payment/list/{list_id}/transactions", "GET"),
    (
        "/api/bulk-payment/list/{list_id}/transaction/{recipient}",
        "GET",
    ),
    ("/api/relay/delegate-action", "POST"),
    ("/api/relay/submissions/{id}", "GET"),
    ("/api/monitored-accounts", "POST"),
    ("/api/intents/search-tokens", "GET"),
    ("/api/intents/deposit-address", "POST"),
    ("/api/intents/deposit-tracker", "GET"),
    ("/api/intents/deposit-tokens", "GET"),
    ("/api/intents/swap-tokens", "GET"),
    ("/api/intents/bridge-tokens", "GET"),
    ("/api/intents/quote", "POST"),
    ("/api/intents/swap-status", "GET"),
    ("/api/intents/quote-by-deposit-address", "GET"),
    ("/api/intents/status", "GET"),
    ("/api/warnings", "GET"),
    ("/api/oh-dear/status/{service}", "GET"),
    ("/api/confidential-intents/generate-intent", "POST"),
    ("/api/confidential-intents/bulk-payment/prepare", "POST"),
    ("/api/confidential-intents/bulk-payment/confirm", "POST"),
    ("/api/confidential-intents/bulk-payment/activation", "GET"),
    (
        "/api/confidential-intents/bulk-payment/activation/prepare",
        "POST",
    ),
    ("/api/proxy/{*path}", "GET"),
    ("/api/auth/challenge", "POST"),
    ("/api/auth/login", "POST"),
    ("/api/auth/accept-terms", "POST"),
    ("/api/auth/me", "GET"),
    ("/api/auth/logout", "POST"),
    ("/api/chains", "GET"),
    ("/api/address-book", "GET"),
    ("/api/address-book", "POST"),
    ("/api/address-book", "DELETE"),
    ("/api/address-book/export", "GET"),
    ("/api/treasury/{dao_id}/proposal-templates", "GET"),
    ("/api/treasury/{dao_id}/proposal-templates", "POST"),
    ("/api/treasury/{dao_id}/proposal-templates/{id}", "PUT"),
    ("/api/treasury/{dao_id}/proposal-templates/{id}", "DELETE"),
    ("/api/treasury/{dao_id}/custom-requests", "GET"),
    ("/api/treasury/{dao_id}/custom-requests", "PUT"),
    ("/api/treasury/{dao_id}/member-invites", "POST"),
    ("/api/member-invites/{token}", "GET"),
    ("/api/member-invites/{token}/join", "POST"),
    ("/api/treasury/{dao_id}/member-join-requests/me", "GET"),
    ("/api/treasury/{dao_id}/member-join-requests", "GET"),
    (
        "/api/treasury/{dao_id}/member-join-requests/approve",
        "POST",
    ),
    ("/api/treasury/{dao_id}/member-join-requests/{id}", "DELETE"),
    ("/api/dao/mark-dirty", "POST"),
    ("/api/dao/receipt-metric", "POST"),
    ("/api/subscription/plans", "GET"),
    ("/api/subscription/{account_id}", "GET"),
    ("/api/telegram/webhook", "POST"),
    ("/api/telegram/connect", "GET"),
    ("/api/telegram/connect", "POST"),
    ("/api/telegram/connect", "DELETE"),
    ("/api/telegram/status", "GET"),
    ("/api/wallet-adapter/proposal/{dao_id}/{proposal_id}", "GET"),
    (
        "/api/wallet-adapter/proposal/{dao_id}/{proposal_id}/tx",
        "GET",
    ),
    ("/api/wallet-adapter/tx-status/{tx_hash}/{sender_id}", "GET"),
    ("/api/user/create", "POST"),
];

// ─── DB row types ─────────────────────────────────────────────────────────────

#[derive(Debug, Serialize, sqlx::FromRow)]
#[serde(rename_all = "camelCase")]
pub struct RouteControl {
    pub id: i32,
    pub route_pattern: String,
    pub method: Option<String>,
    pub is_paused: bool,
    pub reason: String,
    pub paused_until: Option<DateTime<Utc>>,
    pub updated_by: String,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Serialize, sqlx::FromRow)]
#[serde(rename_all = "camelCase")]
pub struct RouteControlAuditEntry {
    pub id: i64,
    pub route_pattern: String,
    pub method: Option<String>,
    pub action: String,
    pub changed_by: String,
    pub reason: String,
    pub created_at: DateTime<Utc>,
}

// ─── Request/response types ───────────────────────────────────────────────────

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ListRouteControlsResponse {
    pub controls: Vec<RouteControl>,
    pub known_routes: Vec<KnownRoute>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct KnownRoute {
    pub pattern: String,
    pub method: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpsertRouteControlRequest {
    pub route_pattern: String,
    /// HTTP method to restrict, or absent/null for all methods.
    pub method: Option<String>,
    pub is_paused: bool,
    pub reason: String,
    /// ISO-8601 timestamp. Omit for indefinite pause.
    pub paused_until: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct AuditQuery {
    pub page: Option<i64>,
    pub limit: Option<i64>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AuditResponse {
    pub entries: Vec<RouteControlAuditEntry>,
    pub page: i64,
    pub limit: i64,
    pub total: i64,
}

// ─── Helpers ─────────────────────────────────────────────────────────────────

fn parse_optional_ts(s: Option<String>) -> Result<Option<DateTime<Utc>>, AdminError> {
    let Some(v) = s.map(|v| v.trim().to_string()).filter(|v| !v.is_empty()) else {
        return Ok(None);
    };
    chrono::DateTime::parse_from_rfc3339(&v)
        .map(|dt| Some(dt.with_timezone(&Utc)))
        .map_err(|_| {
            AdminError::new(
                StatusCode::BAD_REQUEST,
                "pausedUntil must be an ISO-8601 timestamp, for example 2026-11-19T12:00:00Z.",
            )
        })
}

fn is_never_pausable(route_pattern: &str) -> bool {
    crate::utils::api_guard::is_never_pausable(route_pattern)
}

const WILDCARD_METHODS: &[&str] = &["GET", "POST", "PUT", "PATCH", "DELETE"];

/// A pause only takes effect when the pattern and method match a real route
/// exactly, so anything else would be stored as "paused" while blocking nothing.
fn validate_pause_target(route_pattern: &str, method: Option<&str>) -> Result<(), String> {
    if route_pattern == "*" {
        return match method {
            Some(m) if !WILDCARD_METHODS.contains(&m) => {
                Err(format!("Unsupported method {m} for the all-routes pause."))
            }
            _ => Ok(()),
        };
    }
    let methods: Vec<&str> = KNOWN_ROUTES
        .iter()
        .filter(|(pattern, _)| *pattern == route_pattern)
        .map(|(_, m)| *m)
        .collect();
    if methods.is_empty() {
        return Err(format!("Unknown route {route_pattern}."));
    }
    match method {
        Some(m) if !methods.contains(&m) => Err(format!(
            "{route_pattern} does not serve {m} (it serves {}).",
            methods.join(", ")
        )),
        _ => Ok(()),
    }
}

// ─── Handlers ─────────────────────────────────────────────────────────────────

/// GET /internal/api/route-controls
pub async fn list_route_controls(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Json<ListRouteControlsResponse>, AdminError> {
    let _admin = require_admin(&headers, &state)?;

    let controls = sqlx::query_as::<_, RouteControl>(
        r#"
        SELECT id, route_pattern, method, is_paused, reason, paused_until, updated_by, updated_at
        FROM api_route_controls
        ORDER BY updated_at DESC
        "#,
    )
    .fetch_all(&state.db_pool)
    .await
    .map_err(|e| {
        tracing::error!("Failed to list route controls: {e}");
        AdminError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to load controls.",
        )
    })?;

    let known_routes = KNOWN_ROUTES
        .iter()
        .filter(|(p, _)| !is_never_pausable(p))
        .map(|(p, m)| KnownRoute {
            pattern: p.to_string(),
            method: m.to_string(),
        })
        .collect();

    Ok(Json(ListRouteControlsResponse {
        controls,
        known_routes,
    }))
}

/// PUT /internal/api/route-controls
pub async fn upsert_route_control(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<UpsertRouteControlRequest>,
) -> Result<Json<RouteControl>, AdminError> {
    let admin = require_admin(&headers, &state)?;

    let route_pattern = body.route_pattern.trim().to_string();
    if route_pattern.is_empty() {
        return Err(AdminError::new(
            StatusCode::BAD_REQUEST,
            "routePattern is required.",
        ));
    }

    if body.is_paused && is_never_pausable(&route_pattern) {
        return Err(AdminError::new(
            StatusCode::FORBIDDEN,
            "This route cannot be paused — it is required for admin and health-check access.",
        ));
    }

    let method: Option<String> = body
        .method
        .map(|m| m.trim().to_uppercase())
        .filter(|m| !m.is_empty());

    validate_pause_target(&route_pattern, method.as_deref())
        .map_err(|msg| AdminError::new(StatusCode::BAD_REQUEST, msg))?;

    let reason = body.reason.trim().to_string();
    let paused_until = parse_optional_ts(body.paused_until)?;

    let control = sqlx::query_as::<_, RouteControl>(
        r#"
        INSERT INTO api_route_controls (route_pattern, method, is_paused, reason, paused_until, updated_by)
        VALUES ($1, $2, $3, $4, $5, $6)
        ON CONFLICT (route_pattern, COALESCE(method, ''))
        DO UPDATE SET
            is_paused    = EXCLUDED.is_paused,
            reason       = EXCLUDED.reason,
            paused_until = EXCLUDED.paused_until,
            updated_by   = EXCLUDED.updated_by,
            updated_at   = NOW()
        RETURNING id, route_pattern, method, is_paused, reason, paused_until, updated_by, updated_at
        "#,
    )
    .bind(&route_pattern)
    .bind(&method)
    .bind(body.is_paused)
    .bind(&reason)
    .bind(paused_until)
    .bind(&admin.username)
    .fetch_one(&state.db_pool)
    .await
    .map_err(|e| {
        tracing::error!("Failed to upsert route control: {e}");
        AdminError::new(StatusCode::INTERNAL_SERVER_ERROR, "Failed to save control.")
    })?;

    // Write audit row
    let action = if body.is_paused { "paused" } else { "resumed" };
    if let Err(e) = sqlx::query(
        r#"
        INSERT INTO api_route_controls_audit (route_pattern, method, action, changed_by, reason)
        VALUES ($1, $2, $3, $4, $5)
        "#,
    )
    .bind(&route_pattern)
    .bind(method.as_deref())
    .bind(action)
    .bind(&admin.username)
    .bind(&reason)
    .execute(&state.db_pool)
    .await
    {
        tracing::warn!("Failed to write route_controls audit: {e}");
    }

    // Refresh in-memory snapshot immediately
    refresh_now(&state.db_pool, &state.route_controls).await;

    // Telegram alert (best-effort)
    let method_label = escape_telegram_html(method.as_deref().unwrap_or("ALL"));
    let until_label = paused_until
        .map(|u| format!(", auto-resumes at {}", u.format("%Y-%m-%d %H:%M UTC")))
        .unwrap_or_default();
    let alert = format!(
        "🔒 Route {action}: {method_label} {}{until_label}\nBy: {}\nReason: {}",
        escape_telegram_html(&route_pattern),
        escape_telegram_html(&admin.username),
        escape_telegram_html(&reason),
    );
    if let Err(e) = state.telegram_client.send_ops_alert_html(&alert).await {
        tracing::warn!("Failed to send route-control Telegram alert: {e}");
    }

    tracing::info!(
        route = %route_pattern,
        method = ?method,
        action,
        by = %admin.username,
        "route control updated"
    );

    Ok(Json(control))
}

/// GET /internal/api/route-controls/audit
pub async fn get_route_controls_audit(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<AuditQuery>,
) -> Result<Json<AuditResponse>, AdminError> {
    let _admin = require_admin(&headers, &state)?;

    let page = query.page.unwrap_or(1).max(1);
    let limit = query.limit.unwrap_or(50).clamp(1, 200);
    let offset = (page - 1) * limit;

    let total: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM api_route_controls_audit")
        .fetch_one(&state.db_pool)
        .await
        .map_err(|_| {
            AdminError::new(StatusCode::INTERNAL_SERVER_ERROR, "Failed to count audit.")
        })?;

    let entries = sqlx::query_as::<_, RouteControlAuditEntry>(
        r#"
        SELECT id, route_pattern, method, action, changed_by, reason, created_at
        FROM api_route_controls_audit
        ORDER BY created_at DESC
        LIMIT $1 OFFSET $2
        "#,
    )
    .bind(limit)
    .bind(offset)
    .fetch_all(&state.db_pool)
    .await
    .map_err(|_| AdminError::new(StatusCode::INTERNAL_SERVER_ERROR, "Failed to load audit."))?;

    Ok(Json(AuditResponse {
        entries,
        page,
        limit,
        total,
    }))
}

#[cfg(test)]
mod validation_tests {
    use super::validate_pause_target;

    #[test]
    fn known_route_and_method_are_accepted() {
        assert!(validate_pause_target("/api/user/create", Some("POST")).is_ok());
        assert!(validate_pause_target("/api/user/create", None).is_ok());
        assert!(validate_pause_target("*", None).is_ok());
        assert!(validate_pause_target("*", Some("POST")).is_ok());
    }

    #[test]
    fn unknown_route_is_rejected() {
        assert!(validate_pause_target("/api/user/creat", None).is_err());
        assert!(validate_pause_target("/api/user/create/", Some("POST")).is_err());
    }

    #[test]
    fn method_the_route_does_not_serve_is_rejected() {
        assert!(validate_pause_target("/api/user/create", Some("GET")).is_err());
        assert!(validate_pause_target("*", Some("TRACE")).is_err());
    }
}

#[cfg(test)]
mod timestamp_tests {
    use super::parse_optional_ts;

    #[test]
    fn blank_timestamp_means_no_auto_resume() {
        assert!(matches!(parse_optional_ts(None), Ok(None)));
        assert!(matches!(parse_optional_ts(Some("  ".into())), Ok(None)));
    }

    #[test]
    fn invalid_timestamp_is_rejected() {
        assert!(parse_optional_ts(Some("tomorrow".into())).is_err());
    }

    #[test]
    fn rfc3339_timestamp_is_kept() {
        let Ok(Some(parsed)) = parse_optional_ts(Some("2026-11-19T12:00:00Z".into())) else {
            panic!("expected a parsed timestamp");
        };
        assert_eq!(parsed.to_rfc3339(), "2026-11-19T12:00:00+00:00");
    }
}

#[cfg(test)]
mod drift_tests {
    use super::KNOWN_ROUTES;

    const METHODS: &[&str] = &["get", "post", "put", "patch", "delete"];

    /// The text inside a call's parentheses, given the text right after `(`.
    fn call_args(rest: &str) -> &str {
        let mut depth = 1;
        for (i, c) in rest.char_indices() {
            match c {
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        return &rest[..i];
                    }
                }
                _ => {}
            }
        }
        rest
    }

    /// HTTP methods routed in `args`, from `get(`, `.post(` and so on.
    fn methods_in(args: &str) -> Vec<String> {
        METHODS
            .iter()
            .filter(|m| {
                args.match_indices(&format!("{m}(")).any(|(i, _)| {
                    args[..i]
                        .chars()
                        .next_back()
                        .is_none_or(|c| !(c.is_alphanumeric() || c == '_'))
                })
            })
            .map(|m| m.to_uppercase())
            .collect()
    }

    /// `(path, methods)` for every `.route("path", …)` call.
    fn route_decls(source: &str) -> Vec<(&str, Vec<String>)> {
        source
            .split(".route(")
            .skip(1)
            .filter_map(|rest| {
                let args = call_args(rest);
                let path = args.trim_start().strip_prefix('"')?.split('"').next()?;
                Some((path, methods_in(args)))
            })
            .collect()
    }

    #[test]
    fn known_routes_cover_every_public_route() {
        let sources = [
            include_str!("../../routes/mod.rs"),
            include_str!("../../main.rs"),
        ];
        let decls: Vec<_> = sources.iter().flat_map(|s| route_decls(s)).collect();
        assert!(
            decls.len() > 50,
            "route parser found only {} routes; has the declaration style changed?",
            decls.len()
        );

        let missing: Vec<String> = decls
            .iter()
            .filter(|(path, _)| !path.starts_with("/internal/"))
            .flat_map(|(path, methods)| methods.iter().map(move |m| (*path, m.as_str())))
            .filter(|(path, method)| {
                !KNOWN_ROUTES
                    .iter()
                    .any(|(known, known_method)| known == path && known_method == method)
            })
            .map(|(path, method)| format!("{method} {path}"))
            .collect();
        assert!(
            missing.is_empty(),
            "add these routes to KNOWN_ROUTES in route_controls/admin.rs: {missing:?}"
        );
    }

    #[test]
    fn route_parser_handles_inline_and_multiline_declarations() {
        let src = r#"
            .route("/api/a", get(a))
            .route(
                "/api/b",
                post(handlers::target(b)).delete(c),
            )
            .layer(headers.get("x"))
        "#;
        assert_eq!(
            route_decls(src),
            vec![
                ("/api/a", vec!["GET".to_string()]),
                ("/api/b", vec!["POST".to_string(), "DELETE".to_string()]),
            ]
        );
    }
}
