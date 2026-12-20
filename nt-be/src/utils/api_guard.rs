//! Middleware that can pause any API route and enforces per-IP rate limits.
//!
//! # Pause switch
//! Admin-controlled pauses are stored in `api_route_controls` and loaded into
//! [`RouteControlsSnapshot`] on `AppState`. The snapshot is refreshed from the
//! database every 5 seconds and also immediately after every admin write. A
//! paused route returns 503 with `{"error":"This feature is temporarily unavailable.","code":"ENDPOINT_PAUSED"}`
//! and a `Retry-After` header. The admin's reason stays in the audit log and
//! the ops alert; it is not returned to the caller.
//!
//! # Baseline rate limits
//! Every caller gets a per-IP baseline (300 req/min). Specific routes get
//! tighter per-IP limits. Limits only reject requests when
//! `API_THROTTLE_ENFORCE=true`; otherwise they log and allow the request.
//!
//! # Blocked networks
//! An active IP address or network block in `sponsor_blocks` (added on the
//! status manager's Sponsor Blocks tab, or by the relay guard for the
//! addresses a draining treasury used) refuses every request from that
//! network with 403 `ACCESS_BLOCKED`, before the pause and rate-limit checks
//! and whatever internal key it carries. Only the health checks and
//! `/internal/*` (behind the admin login) stay open, so an admin who blocks
//! their own network can still lift it. The blocks are part of the snapshot
//! below.
//!
//! # Never-pausable routes
//! The following patterns can never be paused, so an admin can't lock themselves
//! or users out of critical functions:
//!   `/api/health`, `/api/warnings`, `/api/jobs/health`, `/internal/*`

use std::{
    collections::HashMap,
    num::NonZeroU32,
    sync::{Arc, LazyLock},
    time::Duration,
};

use axum::{
    Json,
    body::Body,
    extract::{MatchedPath, Request, State},
    http::{HeaderMap, HeaderName, HeaderValue, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
};
use chrono::Utc;
use governor::{DefaultKeyedRateLimiter, Quota, RateLimiter as Governor};
use serde_json::json;
use sqlx::PgPool;
use tokio::sync::RwLock;

use crate::{
    AppState,
    utils::{
        client_ip::{client_ip, client_key},
        request_throttle::{PRUNE_INTERVAL_MS, PruneSchedule},
    },
};

// ─── Never-pausable route prefixes ────────────────────────────────────────────

/// Returns true for routes that must never be pausable by an admin, regardless
/// of what is in the database.  Uses exact matches for the specific known
/// routes (prefix matching would silently protect hypothetical future routes
/// like `/api/health-check` or `/api/warnings-banner` that ops legitimately
/// may want to pause).  `/internal/` is a true prefix because every
/// current and future internal route must remain reachable by admins.
pub fn is_never_pausable(path: &str) -> bool {
    matches!(path, "/api/health" | "/api/warnings" | "/api/jobs/health")
        || path.starts_with("/internal/")
}

/// Routes a blocked network can still reach: health checks for the load
/// balancer and monitoring, and the admin pages (which have their own login)
/// so a block can always be lifted.
pub fn is_never_blocked(path: &str) -> bool {
    matches!(path, "/api/health" | "/api/jobs/health") || path.starts_with("/internal/")
}

// ─── Pause snapshot ───────────────────────────────────────────────────────────

/// An active IP address or network block from `sponsor_blocks`.
#[derive(Debug, Clone)]
pub struct BlockedNetwork {
    pub network: ipnet::IpNet,
    /// None = until lifted.
    pub expires_at: Option<chrono::DateTime<Utc>>,
}

/// A single paused-route entry loaded from `api_route_controls`.
#[derive(Debug, Clone)]
pub struct PausedRoute {
    pub route_pattern: String,
    /// None = all methods.
    pub method: Option<String>,
    pub reason: String,
    /// None = paused indefinitely.
    pub paused_until: Option<chrono::DateTime<Utc>>,
}

/// In-memory snapshot of all currently paused routes.
#[derive(Debug, Default, Clone)]
pub struct RouteControlsSnapshot {
    pub paused: Vec<PausedRoute>,
    pub blocked_networks: Vec<BlockedNetwork>,
}

impl RouteControlsSnapshot {
    /// Whether `ip` is in a network with an unexpired block.
    pub fn is_blocked(&self, ip: std::net::IpAddr) -> bool {
        let now = Utc::now();
        self.blocked_networks.iter().any(|block| {
            block.network.contains(&ip) && block.expires_at.is_none_or(|until| now < until)
        })
    }

    /// Returns a matching entry if the route+method is currently paused and the
    /// pause hasn't expired.
    pub fn find_pause(&self, path: &str, method: &str) -> Option<&PausedRoute> {
        let now = Utc::now();
        self.paused.iter().find(|r| {
            // Global wildcard
            let pattern_matches = r.route_pattern == "*" || r.route_pattern == path;
            if !pattern_matches {
                return false;
            }
            let method_matches = r
                .method
                .as_deref()
                .is_none_or(|m| m.eq_ignore_ascii_case(method));
            if !method_matches {
                return false;
            }
            // Check expiry
            r.paused_until.is_none_or(|until| now < until)
        })
    }
}

pub type SharedRouteControls = Arc<RwLock<RouteControlsSnapshot>>;

/// Load the current controls from the database and return a new snapshot.
pub async fn load_snapshot(pool: &PgPool) -> Result<RouteControlsSnapshot, sqlx::Error> {
    #[derive(sqlx::FromRow)]
    struct Row {
        route_pattern: String,
        method: Option<String>,
        reason: String,
        paused_until: Option<chrono::DateTime<Utc>>,
    }

    let rows = sqlx::query_as::<_, Row>(
        r#"
        SELECT route_pattern, method, reason, paused_until
        FROM api_route_controls
        WHERE is_paused = true
        "#,
    )
    .fetch_all(pool)
    .await?;

    let blocked_networks = sqlx::query_as::<_, (String, Option<chrono::DateTime<Utc>>)>(
        r#"
        SELECT network::text, expires_at
        FROM sponsor_blocks
        WHERE network IS NOT NULL
          AND lifted_at IS NULL
          AND (expires_at IS NULL OR expires_at > NOW())
        "#,
    )
    .fetch_all(pool)
    .await?
    .into_iter()
    .filter_map(|(network, expires_at)| match network.parse() {
        Ok(network) => Some(BlockedNetwork {
            network,
            expires_at,
        }),
        Err(error) => {
            tracing::warn!(%network, %error, "unparseable blocked network skipped");
            None
        }
    })
    .collect();

    Ok(RouteControlsSnapshot {
        blocked_networks,
        paused: rows
            .into_iter()
            .map(|r| PausedRoute {
                route_pattern: r.route_pattern,
                method: r.method,
                reason: r.reason,
                paused_until: r.paused_until,
            })
            .collect(),
    })
}

/// Spawn a background task that refreshes the route-controls snapshot every
/// 5 seconds. Runs on every backend instance (not just the jobs leader) so the
/// in-memory state stays current across a multi-instance deployment.
pub fn spawn_snapshot_refresher(pool: PgPool, controls: SharedRouteControls) {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(5));
        loop {
            interval.tick().await;
            match load_snapshot(&pool).await {
                Ok(snap) => {
                    *controls.write().await = snap;
                }
                Err(e) => {
                    tracing::warn!("Failed to refresh api_route_controls snapshot: {e}");
                }
            }
        }
    });
}

// ─── Per-IP baseline throttle ─────────────────────────────────────────────────

/// Whether throttling actually blocks requests or only logs.
/// Reads `state.env_vars.api_throttle_enforce`.
pub fn throttle_enforce(state: &AppState) -> bool {
    state.env_vars.api_throttle_enforce
}

/// Returns true if the request carries a valid internal API key, in which case
/// per-IP rate limits are bypassed (but pause checks still apply).
fn has_internal_key(headers: &HeaderMap, state: &AppState) -> bool {
    let Some(ref expected) = state.env_vars.internal_api_key else {
        return false;
    };
    headers
        .get("x-internal-api-key")
        .and_then(|v| v.to_str().ok())
        .map(|provided| crate::utils::admin_auth::constant_time_eq(provided, expected))
        .unwrap_or(false)
}

/// Baseline limit: 300 per minute per IP.
const BASELINE_PER_IP_PER_MIN: u32 = 300;

/// Per-route tighter limits: (route_pattern, method_or_"*", per_ip_per_min).
/// Method "*" matches any method.
const TIGHT_LIMITS: &[(&str, &str, u32)] = &[
    ("/api/auth/challenge", "POST", 20),
    ("/api/dao/mark-dirty", "POST", 30),
    ("/api/monitored-accounts", "POST", 30),
    ("/api/token/storage-deposit/is-registered/batch", "POST", 30),
    ("/api/treasury/whitelist-request", "POST", 10),
    // user/create is absent on purpose: its handler has its own tighter
    // KeyedThrottle (per IP and global) that always rejects.
];

/// Global baseline keyed limiter: one bucket per IP.
static BASELINE: LazyLock<DefaultKeyedRateLimiter<String>> = LazyLock::new(|| {
    Governor::keyed(Quota::per_minute(
        NonZeroU32::new(BASELINE_PER_IP_PER_MIN).unwrap(),
    ))
});

static PRUNE: PruneSchedule = PruneSchedule::new(PRUNE_INTERVAL_MS);

/// Axum serves `HEAD` with the `GET` handler, so pauses and limits written for
/// `GET` must apply to `HEAD` too.
fn effective_method(method: &str) -> &str {
    if method.eq_ignore_ascii_case("HEAD") {
        "GET"
    } else {
        method
    }
}

/// Per-route keyed limiters, indexed by `route_pattern::method`.
static TIGHT: LazyLock<HashMap<String, DefaultKeyedRateLimiter<String>>> = LazyLock::new(|| {
    TIGHT_LIMITS
        .iter()
        .map(|(pattern, method, rate)| {
            let key = format!("{pattern}::{method}");
            let quota = Quota::per_minute(NonZeroU32::new(*rate).unwrap());
            (key, Governor::keyed(quota))
        })
        .collect()
});

/// Check the caller against the appropriate per-route and baseline buckets.
/// Returns `None` if allowed, or `Some(limit_name)` if blocked.
fn check_limit(path: &str, method: &str, ip: &str) -> Option<&'static str> {
    if PRUNE.due() {
        BASELINE.retain_recent();
        TIGHT.values().for_each(|l| l.retain_recent());
    }

    // Check tight limits first (more specific wins)
    for (pattern, m, _) in TIGHT_LIMITS {
        let method_matches = *m == "*" || m.eq_ignore_ascii_case(method);
        if path == *pattern && method_matches {
            let limiter_key = format!("{pattern}::{m}");
            if let Some(limiter) = TIGHT.get(&limiter_key) {
                if limiter.check_key(&ip.to_string()).is_err() {
                    return Some("tight_limit");
                }
                // Found the route's limiter; no need to also check baseline separately
                return None;
            }
        }
    }

    if BASELINE.check_key(&ip.to_string()).is_err() {
        return Some("baseline");
    }
    None
}

// ─── Axum middleware ──────────────────────────────────────────────────────────

pub async fn api_guard_middleware(
    State(state): State<Arc<AppState>>,
    req: Request<Body>,
    next: Next,
) -> Response {
    let path = req
        .extensions()
        .get::<MatchedPath>()
        .map(|mp| mp.as_str())
        .unwrap_or(req.uri().path());

    let method = effective_method(req.method().as_str());
    let headers = req.headers().clone();
    let ip = client_key(&headers);

    // ── 0. Blocked network ────────────────────────────────────────────────────
    if !is_never_blocked(path)
        && let Some(addr) = client_ip(&headers)
        && state.route_controls.read().await.is_blocked(addr)
    {
        tracing::warn!(route = path, method, ip, "request blocked: network blocked");
        return (StatusCode::FORBIDDEN, Json(blocked_error_body())).into_response();
    }

    // ── 1. Pause check ────────────────────────────────────────────────────────
    if !is_never_pausable(path) {
        let snap = state.route_controls.read().await;
        if let Some(paused) = snap.find_pause(path, method) {
            let retry_after = paused
                .paused_until
                .map(|u| (u - Utc::now()).num_seconds().max(60).to_string())
                .unwrap_or_else(|| "300".to_string());

            tracing::warn!(
                route = path,
                method,
                ip,
                reason = %paused.reason,
                "request blocked: route paused"
            );
            let mut resp =
                (StatusCode::SERVICE_UNAVAILABLE, Json(paused_error_body())).into_response();
            resp.headers_mut().insert(
                HeaderName::from_static("retry-after"),
                HeaderValue::from_str(&retry_after).unwrap_or(HeaderValue::from_static("300")),
            );
            return resp;
        }
    }

    // ── 2. Per-caller rate limit ──────────────────────────────────────────────
    // Internal scripts (e.g. bulk registration) present X-Internal-Api-Key to
    // bypass per-IP limits without being throttled.
    let bypass = has_internal_key(&headers, &state);

    if !bypass && let Some(limit_name) = check_limit(path, method, &ip) {
        if throttle_enforce(&state) {
            tracing::warn!(
                route = path,
                method,
                ip,
                limit = limit_name,
                "request blocked: rate limit"
            );
            let mut resp = (
                StatusCode::TOO_MANY_REQUESTS,
                Json(json!({ "error": "Too many requests. Please try again later." })),
            )
                .into_response();
            resp.headers_mut().insert(
                HeaderName::from_static("retry-after"),
                HeaderValue::from_static("60"),
            );
            return resp;
        } else {
            // Shadow mode: log but allow
            tracing::info!(
                route = path,
                method,
                ip,
                limit = limit_name,
                "shadow: would have rate-limited"
            );
        }
    }

    next.run(req).await
}

/// Public 503 body for a paused route. The admin's reason is never included.
const PAUSED_PUBLIC_ERROR: &str = "This feature is temporarily unavailable.";

fn paused_error_body() -> serde_json::Value {
    json!({
        "error": PAUSED_PUBLIC_ERROR,
        "code": "ENDPOINT_PAUSED"
    })
}

/// Public 403 body for a request from a blocked network. The block's reason
/// is never included.
fn blocked_error_body() -> serde_json::Value {
    json!({
        "error": "Access from your network has been blocked. Contact support if you think this is a mistake.",
        "code": "ACCESS_BLOCKED"
    })
}

/// Refresh the snapshot immediately (called after an admin write).
pub async fn refresh_now(pool: &PgPool, controls: &SharedRouteControls) {
    match load_snapshot(pool).await {
        Ok(snap) => *controls.write().await = snap,
        Err(e) => tracing::warn!("Immediate snapshot refresh failed: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snap_with(pattern: &str, method: Option<&str>) -> RouteControlsSnapshot {
        RouteControlsSnapshot {
            paused: vec![PausedRoute {
                route_pattern: pattern.to_string(),
                method: method.map(String::from),
                reason: "test pause".to_string(),
                paused_until: None,
            }],
            ..Default::default()
        }
    }

    #[test]
    fn exact_pattern_matches() {
        let snap = snap_with("/api/foo", None);
        assert!(snap.find_pause("/api/foo", "GET").is_some());
    }

    #[test]
    fn wildcard_matches_all() {
        let snap = snap_with("*", None);
        assert!(snap.find_pause("/api/anything", "POST").is_some());
    }

    #[test]
    fn method_filter_works() {
        let snap = snap_with("/api/foo", Some("POST"));
        assert!(snap.find_pause("/api/foo", "POST").is_some());
        assert!(snap.find_pause("/api/foo", "GET").is_none());
    }

    #[test]
    fn never_pausable_routes_excluded() {
        assert!(is_never_pausable("/api/health"));
        assert!(is_never_pausable("/api/warnings"));
        assert!(is_never_pausable("/api/jobs/health"));
        assert!(is_never_pausable("/internal/warnings"));
        assert!(!is_never_pausable("/api/treasury/whitelist-request"));
    }

    #[test]
    fn head_uses_the_get_pause_and_limit() {
        let snap = snap_with("/api/foo", Some("GET"));
        assert!(
            snap.find_pause("/api/foo", effective_method("HEAD"))
                .is_some()
        );
        assert!(
            snap.find_pause("/api/foo", effective_method("POST"))
                .is_none()
        );
    }

    #[test]
    fn paused_response_does_not_include_the_admin_reason() {
        let reason = "Under active attack, disabling temporarily";
        let body = paused_error_body();
        let text = body.to_string();
        assert!(!text.contains(reason));
        assert!(!text.contains("test pause"));
        assert_eq!(body["code"], "ENDPOINT_PAUSED");
        assert_eq!(body["error"], PAUSED_PUBLIC_ERROR);
    }

    #[test]
    fn blocked_networks_match_their_addresses_until_they_expire() {
        let block = |network: &str, expires_at| BlockedNetwork {
            network: network.parse().unwrap(),
            expires_at,
        };
        let snap = RouteControlsSnapshot {
            blocked_networks: vec![
                block("203.0.113.7/32", None),
                block(
                    "2001:db8:1:2::/64",
                    Some(Utc::now() + chrono::Duration::hours(1)),
                ),
                block(
                    "198.51.100.0/24",
                    Some(Utc::now() - chrono::Duration::seconds(1)),
                ),
            ],
            ..Default::default()
        };
        let blocked = |ip: &str| snap.is_blocked(ip.parse().unwrap());
        assert!(blocked("203.0.113.7"));
        assert!(!blocked("203.0.113.8"));
        assert!(blocked("2001:db8:1:2:ffff::1"), "anywhere in the /64");
        assert!(!blocked("2001:db8:1:3::1"));
        assert!(!blocked("198.51.100.5"), "expired");
    }

    #[test]
    fn only_health_checks_and_admin_pages_ignore_blocks() {
        assert!(is_never_blocked("/api/health"));
        assert!(is_never_blocked("/api/jobs/health"));
        assert!(is_never_blocked("/internal/api/sponsor-blocks"));
        assert!(!is_never_blocked("/api/warnings"));
        assert!(!is_never_blocked("/api/relay/delegate-action"));
        assert!(!is_never_blocked("/api/user/create"));
    }

    #[test]
    fn expired_pause_does_not_match() {
        let past = Utc::now() - chrono::Duration::seconds(10);
        let snap = RouteControlsSnapshot {
            paused: vec![PausedRoute {
                route_pattern: "/api/foo".to_string(),
                method: None,
                reason: "old".to_string(),
                paused_until: Some(past),
            }],
            ..Default::default()
        };
        assert!(
            snap.find_pause("/api/foo", "GET").is_none(),
            "expired pause must be ignored"
        );
    }
}
