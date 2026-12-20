//! Admin API for `sponsor_blocks`: the status manager's Sponsor Blocks tab
//! (`/internal/warnings`) lists the blocks the relay guard and operators
//! made, blocks a treasury, an account or an address by hand, and lifts a
//! block.
//!
//! All endpoints are behind `require_admin` (HTTP Basic Auth via
//! `ADMIN_USERS`). Every change is posted to the ops Telegram chat.

use std::{net::IpAddr, sync::Arc};

use axum::{
    Json,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
};
use chrono::{DateTime, Utc};
use ipnet::IpNet;
use near_api::AccountId;
use serde::{Deserialize, Serialize};

use crate::{
    AppState,
    handlers::{
        notifications::formatting::escape_telegram_html,
        warnings::admin::{AdminError, require_admin},
    },
    utils::api_guard::refresh_now,
};

use super::guard::block_network;

/// Inactive blocks listed under History.
const HISTORY_LIMIT: i64 = 50;

/// Narrowest prefixes an operator may block: anything wider would refuse
/// whole providers.
const MIN_IPV4_PREFIX: u8 = 16;
const MIN_IPV6_PREFIX: u8 = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BlockKind {
    Treasury,
    Account,
    Network,
}

impl BlockKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Treasury => "treasury",
            Self::Account => "account",
            Self::Network => "network",
        }
    }
}

/// A `sponsor_blocks` row.
#[derive(sqlx::FromRow)]
struct BlockRow {
    id: i64,
    treasury_id: Option<String>,
    account_id: Option<String>,
    network: Option<String>,
    reason: String,
    created_at: DateTime<Utc>,
    created_by: Option<String>,
    expires_at: Option<DateTime<Utc>>,
    lifted_at: Option<DateTime<Utc>>,
    lifted_by: Option<String>,
}

impl From<BlockRow> for SponsorBlock {
    fn from(row: BlockRow) -> Self {
        let (kind, target) = match (row.treasury_id, row.account_id, row.network) {
            (Some(treasury), _, _) => (BlockKind::Treasury, treasury),
            (_, Some(account), _) => (BlockKind::Account, account),
            (_, _, network) => (BlockKind::Network, network.unwrap_or_default()),
        };
        Self {
            id: row.id,
            kind,
            target,
            reason: row.reason,
            created_at: row.created_at,
            created_by: row.created_by,
            expires_at: row.expires_at,
            lifted_at: row.lifted_at,
            lifted_by: row.lifted_by,
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SponsorBlock {
    pub id: i64,
    pub kind: BlockKind,
    pub target: String,
    pub reason: String,
    pub created_at: DateTime<Utc>,
    /// The admin who added it; `None` for the relay guard's automatic blocks.
    pub created_by: Option<String>,
    pub expires_at: Option<DateTime<Utc>>,
    pub lifted_at: Option<DateTime<Utc>>,
    pub lifted_by: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ListSponsorBlocksResponse {
    pub active: Vec<SponsorBlock>,
    /// The latest lifted or expired blocks, newest first.
    pub history: Vec<SponsorBlock>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateSponsorBlockRequest {
    pub kind: BlockKind,
    pub target: String,
    pub reason: String,
    /// ISO-8601 timestamp. Omit to block until lifted.
    pub expires_at: Option<String>,
}

fn bad_request(message: impl Into<String>) -> AdminError {
    AdminError::new(StatusCode::BAD_REQUEST, message)
}

fn internal(context: &str, error: sqlx::Error) -> AdminError {
    tracing::error!(%error, "{context}");
    AdminError::new(
        StatusCode::INTERNAL_SERVER_ERROR,
        format!("{context}. Please try again."),
    )
}

/// The value stored for `target`: a NEAR account id for a treasury or an
/// account; for a network, a CIDR, or an address, which covers what an
/// automatic block would (the IPv4 address, the IPv6 /64).
pub fn normalize_target(kind: BlockKind, target: &str) -> Result<String, String> {
    let target = target.trim();
    if target.is_empty() {
        return Err("Enter what to block.".to_owned());
    }
    match kind {
        BlockKind::Treasury | BlockKind::Account => target
            .to_lowercase()
            .parse::<AccountId>()
            .map(|id| id.to_string())
            .map_err(|_| format!("{target} is not a NEAR account id.")),
        BlockKind::Network => {
            let network = match target.parse::<IpAddr>() {
                Ok(ip) => block_network(ip),
                Err(_) => target
                    .parse::<IpNet>()
                    .map_err(|_| format!("{target} is not an IP address or a CIDR network."))?
                    .trunc(),
            };
            let min = match network {
                IpNet::V4(_) => MIN_IPV4_PREFIX,
                IpNet::V6(_) => MIN_IPV6_PREFIX,
            };
            if network.prefix_len() < min {
                return Err(format!(
                    "{network} is too wide; block a /{min} or narrower."
                ));
            }
            Ok(network.to_string())
        }
    }
}

fn parse_expiry(value: Option<String>) -> Result<Option<DateTime<Utc>>, AdminError> {
    let Some(value) = value.map(|v| v.trim().to_owned()).filter(|v| !v.is_empty()) else {
        return Ok(None);
    };
    let expires_at = DateTime::parse_from_rfc3339(&value)
        .map_err(|_| {
            bad_request(
                "expiresAt must be an ISO-8601 timestamp, for example 2026-12-21T12:00:00Z.",
            )
        })?
        .with_timezone(&Utc);
    if expires_at <= Utc::now() {
        return Err(bad_request("The expiry must be in the future."));
    }
    Ok(Some(expires_at))
}

async fn alert(state: &AppState, message: String) {
    if let Err(error) = state.telegram_client.send_ops_alert_html(&message).await {
        tracing::warn!(%error, "Failed to send sponsor-block Telegram alert");
    }
}

/// GET /internal/api/sponsor-blocks
pub async fn list_sponsor_blocks(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Json<ListSponsorBlocksResponse>, AdminError> {
    let _admin = require_admin(&headers, &state)?;
    let active = sqlx::query_as::<_, BlockRow>(
        r#"
        SELECT id, treasury_id, account_id, network::text AS network, reason,
               created_at, created_by, expires_at, lifted_at, lifted_by
        FROM sponsor_blocks
        WHERE lifted_at IS NULL AND (expires_at IS NULL OR expires_at > NOW())
        ORDER BY created_at DESC, id DESC
        "#,
    )
    .fetch_all(&state.db_pool)
    .await
    .map_err(|e| internal("Failed to load sponsor blocks", e))?;
    let history = sqlx::query_as::<_, BlockRow>(
        r#"
        SELECT id, treasury_id, account_id, network::text AS network, reason,
               created_at, created_by, expires_at, lifted_at, lifted_by
        FROM sponsor_blocks
        WHERE lifted_at IS NOT NULL OR expires_at <= NOW()
        ORDER BY COALESCE(lifted_at, expires_at) DESC, id DESC
        LIMIT $1
        "#,
    )
    .bind(HISTORY_LIMIT)
    .fetch_all(&state.db_pool)
    .await
    .map_err(|e| internal("Failed to load sponsor block history", e))?;
    Ok(Json(ListSponsorBlocksResponse {
        active: active.into_iter().map(Into::into).collect(),
        history: history.into_iter().map(Into::into).collect(),
    }))
}

/// POST /internal/api/sponsor-blocks
pub async fn create_sponsor_block(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<CreateSponsorBlockRequest>,
) -> Result<(StatusCode, Json<SponsorBlock>), AdminError> {
    let admin = require_admin(&headers, &state)?;
    let target = normalize_target(body.kind, &body.target).map_err(bad_request)?;
    let reason = body.reason.trim().to_owned();
    if reason.is_empty() {
        return Err(bad_request("Reason is required."));
    }
    let expires_at = parse_expiry(body.expires_at)?;

    let (treasury_id, account_id, network) = match body.kind {
        BlockKind::Treasury => (Some(target.as_str()), None, None),
        BlockKind::Account => (None, Some(target.as_str()), None),
        BlockKind::Network => (None, None, Some(target.as_str())),
    };
    // One active block per target: `NOT EXISTS` makes a duplicate insert
    // nothing, which is answered with 409.
    let created = sqlx::query_as::<_, BlockRow>(
        r#"
        INSERT INTO sponsor_blocks (treasury_id, account_id, network, reason, expires_at, created_by)
        SELECT $1, $2, $3::cidr, $4, $5, $6
        WHERE NOT EXISTS (
            SELECT 1 FROM sponsor_blocks
            WHERE lifted_at IS NULL
              AND (expires_at IS NULL OR expires_at > NOW())
              AND (treasury_id = $1 OR account_id = $2 OR network = $3::cidr)
        )
        RETURNING id, treasury_id, account_id, network::text AS network, reason,
                  created_at, created_by, expires_at, lifted_at, lifted_by
        "#,
    )
    .bind(treasury_id)
    .bind(account_id)
    .bind(network)
    .bind(&reason)
    .bind(expires_at)
    .bind(&admin.username)
    .fetch_optional(&state.db_pool)
    .await
    .map_err(|e| internal("Failed to save the block", e))?;
    let Some(block) = created.map(SponsorBlock::from) else {
        return Err(AdminError::new(
            StatusCode::CONFLICT,
            format!("{target} is already blocked. Lift that block first to change it."),
        ));
    };

    tracing::info!(
        kind = block.kind.as_str(),
        target = block.target,
        by = admin.username,
        "sponsor block added"
    );
    let until = expires_at
        .map(|t| format!(" until {}", t.format("%Y-%m-%d %H:%M UTC")))
        .unwrap_or_default();
    alert(
        &state,
        format!(
            "🚫 Sponsor block added: {} <code>{}</code>{until}\nBy: {}\nReason: {}",
            block.kind.as_str(),
            escape_telegram_html(&block.target),
            escape_telegram_html(&admin.username),
            escape_telegram_html(&reason),
        ),
    )
    .await;
    // This instance stops serving the network at once; others within 5 s.
    refresh_now(&state.db_pool, &state.route_controls).await;
    Ok((StatusCode::CREATED, Json(block)))
}

/// POST /internal/api/sponsor-blocks/{id}/lift
pub async fn lift_sponsor_block(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<i64>,
) -> Result<Json<SponsorBlock>, AdminError> {
    let admin = require_admin(&headers, &state)?;
    let lifted = sqlx::query_as::<_, BlockRow>(
        r#"
        UPDATE sponsor_blocks SET lifted_at = NOW(), lifted_by = $2
        WHERE id = $1 AND lifted_at IS NULL AND (expires_at IS NULL OR expires_at > NOW())
        RETURNING id, treasury_id, account_id, network::text AS network, reason,
                  created_at, created_by, expires_at, lifted_at, lifted_by
        "#,
    )
    .bind(id)
    .bind(&admin.username)
    .fetch_optional(&state.db_pool)
    .await
    .map_err(|e| internal("Failed to lift the block", e))?;
    let Some(block) = lifted.map(SponsorBlock::from) else {
        return Err(AdminError::new(
            StatusCode::NOT_FOUND,
            "That block isn't active any more. Refresh the list.",
        ));
    };

    tracing::info!(
        kind = block.kind.as_str(),
        target = block.target,
        by = admin.username,
        "sponsor block lifted"
    );
    alert(
        &state,
        format!(
            "✅ Sponsor block lifted: {} <code>{}</code>\nBy: {}",
            block.kind.as_str(),
            escape_telegram_html(&block.target),
            escape_telegram_html(&admin.username),
        ),
    )
    .await;
    refresh_now(&state.db_pool, &state.route_controls).await;
    Ok(Json(block))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn targets_are_normalized_or_refused() {
        let ok = |kind, target| normalize_target(kind, target).unwrap();
        assert_eq!(
            ok(BlockKind::Treasury, " Abuse.Sputnik-DAO.near "),
            "abuse.sputnik-dao.near"
        );
        assert_eq!(ok(BlockKind::Account, "farmer.near"), "farmer.near");
        assert_eq!(ok(BlockKind::Network, "203.0.113.7"), "203.0.113.7/32");
        assert_eq!(
            ok(BlockKind::Network, "2001:db8:1:2::9"),
            "2001:db8:1:2::/64"
        );
        assert_eq!(ok(BlockKind::Network, "203.0.113.77/24"), "203.0.113.0/24");

        for (kind, target) in [
            (BlockKind::Account, ""),
            (BlockKind::Account, "not an account"),
            (BlockKind::Network, "farmer.near"),
            (BlockKind::Network, "10.0.0.0/8"),
            (BlockKind::Network, "2001:db8::/16"),
        ] {
            assert!(normalize_target(kind, target).is_err(), "{target}");
        }
    }

    #[test]
    fn an_expiry_must_be_a_future_timestamp() {
        assert!(matches!(parse_expiry(None), Ok(None)));
        assert!(matches!(parse_expiry(Some(" ".into())), Ok(None)));
        assert!(parse_expiry(Some("tomorrow".into())).is_err());
        assert!(parse_expiry(Some("2020-01-01T00:00:00Z".into())).is_err());
        let future = (Utc::now() + chrono::Duration::hours(1)).to_rfc3339();
        assert!(matches!(parse_expiry(Some(future)), Ok(Some(_))));
    }

    mod api {
        use axum::{
            body::{Body, to_bytes},
            http::{Request, StatusCode, header},
        };
        use base64::{Engine as _, engine::general_purpose::STANDARD};
        use serde_json::{Value, json};
        use sqlx::PgPool;
        use std::sync::Arc;
        use tower::ServiceExt;

        use crate::{
            handlers::relay::sponsor::guard::active_block, routes::create_routes,
            utils::test_utils::build_test_state,
        };

        struct Api {
            app: axum::Router,
            auth: String,
        }

        impl Api {
            fn new(pool: PgPool) -> Self {
                let state = Arc::new(build_test_state(pool));
                let admin = state.env_vars.admin_users.first().expect("a test admin");
                let auth = format!(
                    "Basic {}",
                    STANDARD.encode(format!("{}:{}", admin.username, admin.password))
                );
                Self {
                    app: create_routes(state),
                    auth,
                }
            }

            async fn call(
                &self,
                method: &str,
                uri: &str,
                body: Option<Value>,
            ) -> (StatusCode, Value) {
                self.call_from("192.0.2.1", method, uri, body).await
            }

            /// A request from `ip`, as the proxy reports it.
            async fn call_from(
                &self,
                ip: &str,
                method: &str,
                uri: &str,
                body: Option<Value>,
            ) -> (StatusCode, Value) {
                let request = Request::builder()
                    .method(method)
                    .uri(uri)
                    .header("x-forwarded-for", ip)
                    .header(header::AUTHORIZATION, &self.auth)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(body.map_or_else(Body::empty, |b| Body::from(b.to_string())))
                    .unwrap();
                let response = self.app.clone().oneshot(request).await.unwrap();
                let status = response.status();
                let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
                (
                    status,
                    serde_json::from_slice(&bytes).unwrap_or(Value::Null),
                )
            }

            async fn block(&self, kind: &str, target: &str) -> (StatusCode, Value) {
                self.call(
                    "POST",
                    "/internal/api/sponsor-blocks",
                    Some(json!({ "kind": kind, "target": target, "reason": "manual test" })),
                )
                .await
            }
        }

        #[sqlx::test]
        async fn a_blocked_network_is_refused_on_every_endpoint_but_health_and_admin(pool: PgPool) {
            let api = Api::new(pool);
            let (status, block) = api.block("network", "203.0.113.0/24").await;
            assert_eq!(status, StatusCode::CREATED, "{block}");

            let (status, body) = api
                .call_from("203.0.113.9", "GET", "/api/warnings", None)
                .await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
            assert_eq!(body["code"], "ACCESS_BLOCKED");
            assert!(
                !body.to_string().contains("manual test"),
                "the reason stays private"
            );
            assert_eq!(
                api.call_from(
                    "203.0.113.9",
                    "POST",
                    "/api/relay/delegate-action",
                    Some(json!({}))
                )
                .await
                .0,
                StatusCode::FORBIDDEN,
                "relays too"
            );
            // An IPv4-mapped IPv6 address is the same host.
            assert_eq!(
                api.call_from("::ffff:203.0.113.9", "GET", "/api/warnings", None)
                    .await
                    .0,
                StatusCode::FORBIDDEN
            );
            // Health checks and the admin pages stay reachable, so the block
            // can be lifted from the blocked network.
            assert_eq!(
                api.call_from("203.0.113.9", "GET", "/api/health", None)
                    .await
                    .0,
                StatusCode::OK
            );
            assert_eq!(
                api.call_from("203.0.113.9", "GET", "/internal/api/sponsor-blocks", None)
                    .await
                    .0,
                StatusCode::OK
            );
            // Other networks aren't affected.
            assert_ne!(
                api.call_from("198.51.100.1", "GET", "/api/warnings", None)
                    .await
                    .0,
                StatusCode::FORBIDDEN
            );

            let id = block["id"].as_i64().expect("block id");
            let (status, _) = api
                .call_from(
                    "203.0.113.9",
                    "POST",
                    &format!("/internal/api/sponsor-blocks/{id}/lift"),
                    None,
                )
                .await;
            assert_eq!(status, StatusCode::OK);
            assert_ne!(
                api.call_from("203.0.113.9", "GET", "/api/warnings", None)
                    .await
                    .0,
                StatusCode::FORBIDDEN,
                "served again as soon as the block is lifted"
            );
        }

        #[sqlx::test]
        async fn the_endpoints_require_an_admin(pool: PgPool) {
            let app = create_routes(Arc::new(build_test_state(pool)));
            let response = app
                .oneshot(
                    Request::builder()
                        .uri("/internal/api/sponsor-blocks")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        }

        #[sqlx::test]
        async fn an_admin_blocks_and_lifts_a_treasury_an_account_and_an_address(pool: PgPool) {
            let api = Api::new(pool.clone());
            let blocked = |t: Option<&'static str>, a: Option<&'static str>| {
                let pool = pool.clone();
                async move { active_block(&pool, t, a).await.unwrap().is_some() }
            };

            let (status, treasury) = api.block("treasury", "Abuse.Sputnik-DAO.near").await;
            assert_eq!(status, StatusCode::CREATED, "{treasury}");
            assert_eq!(treasury["target"], "abuse.sputnik-dao.near");
            assert_eq!(treasury["createdBy"], api_admin(&api));
            assert_eq!(
                api.block("account", "farmer.near").await.0,
                StatusCode::CREATED
            );
            assert_eq!(
                api.block("network", "2001:db8::7").await.0,
                StatusCode::CREATED
            );

            assert!(blocked(Some("abuse.sputnik-dao.near"), None).await);
            assert!(blocked(None, Some("farmer.near")).await);
            assert!(!blocked(Some("other.sputnik-dao.near"), Some("member.near")).await);

            let (status, error) = api.block("treasury", "abuse.sputnik-dao.near").await;
            assert_eq!(status, StatusCode::CONFLICT, "{error}");
            for (kind, target) in [("account", "not an account"), ("network", "10.0.0.0/8")] {
                assert_eq!(
                    api.block(kind, target).await.0,
                    StatusCode::BAD_REQUEST,
                    "{target}"
                );
            }
            let (status, _) = api
                .call(
                    "POST",
                    "/internal/api/sponsor-blocks",
                    Some(json!({ "kind": "account", "target": "x.near", "reason": " " })),
                )
                .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "a reason is required");

            let (status, list) = api.call("GET", "/internal/api/sponsor-blocks", None).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(list["active"].as_array().unwrap().len(), 3);
            assert_eq!(list["history"].as_array().unwrap().len(), 0);

            let id = treasury["id"].as_i64().unwrap();
            let lift = format!("/internal/api/sponsor-blocks/{id}/lift");
            let (status, lifted) = api.call("POST", &lift, None).await;
            assert_eq!(status, StatusCode::OK, "{lifted}");
            assert_eq!(lifted["liftedBy"], api_admin(&api));
            assert!(!blocked(Some("abuse.sputnik-dao.near"), None).await);
            assert_eq!(api.call("POST", &lift, None).await.0, StatusCode::NOT_FOUND);

            let (_, list) = api.call("GET", "/internal/api/sponsor-blocks", None).await;
            assert_eq!(list["active"].as_array().unwrap().len(), 2);
            assert_eq!(list["history"][0]["target"], "abuse.sputnik-dao.near");

            // Lifted, the treasury can be blocked again.
            assert_eq!(
                api.block("treasury", "abuse.sputnik-dao.near").await.0,
                StatusCode::CREATED
            );
        }

        #[sqlx::test]
        async fn automatic_blocks_are_listed_and_can_be_lifted(pool: PgPool) {
            sqlx::query(
                "INSERT INTO sponsor_blocks (treasury_id, reason) VALUES ('auto.sputnik-dao.near', 'over the limit')",
            )
            .execute(&pool)
            .await
            .unwrap();
            let api = Api::new(pool.clone());
            let (_, list) = api.call("GET", "/internal/api/sponsor-blocks", None).await;
            let block = &list["active"][0];
            assert_eq!(block["kind"], "treasury");
            assert_eq!(block["createdBy"], Value::Null, "made by the guard");
            let id = block["id"].as_i64().unwrap();
            let (status, _) = api
                .call(
                    "POST",
                    &format!("/internal/api/sponsor-blocks/{id}/lift"),
                    None,
                )
                .await;
            assert_eq!(status, StatusCode::OK);
        }

        fn api_admin(api: &Api) -> String {
            let decoded = STANDARD
                .decode(api.auth.trim_start_matches("Basic "))
                .unwrap();
            String::from_utf8(decoded)
                .unwrap()
                .split(':')
                .next()
                .unwrap()
                .to_owned()
        }
    }
}
