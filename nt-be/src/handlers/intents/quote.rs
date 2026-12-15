use axum::{Json, extract::State, http::StatusCode};
use near_account_id::AccountIdRef;
use near_api::AccountId;
use serde::Deserialize;
use serde_json::Value;

use std::sync::Arc;

use crate::AppState;
use crate::auth::OptionalAuthUser;
use crate::constants::intents_tokens::{is_stablecoin_to_stablecoin, same_quote_asset};
use crate::handlers::intents::oneclick::OneClickClient;
use crate::handlers::treasury::policy::fetch_treasury_policy_cached;
use crate::utils::url::api_url_or_500;

/// Default DAO proposal period (7 days) used when policy is unavailable.
const DEFAULT_PROPOSAL_PERIOD_NS: u64 = 604_800_000_000_000;

/// Quote deadline aligned with the DAO's proposal voting period.
pub async fn quote_deadline_for_dao(
    state: &Arc<AppState>,
    dao_id: &AccountIdRef,
) -> Result<chrono::DateTime<chrono::Utc>, (StatusCode, String)> {
    let policy = fetch_treasury_policy_cached(state, dao_id, None).await?;
    let period_ns = policy
        .get("proposal_period")
        .and_then(|v| {
            v.as_str()
                .and_then(|s| s.parse::<u64>().ok())
                .or_else(|| v.as_u64())
        })
        .unwrap_or(DEFAULT_PROPOSAL_PERIOD_NS);
    let period_ms = (period_ns / 1_000_000) as i64;
    Ok(chrono::Utc::now() + chrono::Duration::milliseconds(period_ms))
}

/// Quote request body - matches 1click API /v0/quote
/// Client-provided appFees and referral are ignored and overridden by server config
#[derive(Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct QuoteRequest {
    /// DAO account ID — used to check confidentiality and route accordingly
    pub dao_id: Option<AccountId>,
    /// Set to true for testing without executing
    #[serde(default)]
    pub dry: Option<bool>,
    /// Swap type (e.g., "EXACT_INPUT")
    pub swap_type: Option<String>,
    /// Slippage tolerance in basis points
    pub slippage_tolerance: Option<u32>,
    /// Origin asset identifier (NEP-141 token)
    pub origin_asset: String,
    /// Deposit type (e.g., "ORIGIN_CHAIN")
    pub deposit_type: Option<String>,
    /// Destination asset identifier
    pub destination_asset: String,
    /// Amount in smallest units
    pub amount: String,
    /// Refund address
    pub refund_to: Option<String>,
    /// Refund type (e.g., "ORIGIN_CHAIN")
    pub refund_type: Option<String>,
    /// Recipient address
    pub recipient: Option<String>,
    /// Recipient type (e.g., "DESTINATION_CHAIN")
    pub recipient_type: Option<String>,
    /// Deadline as ISO 8601 timestamp (required by 1click API)
    pub deadline: String,
    /// Time to wait for quote in milliseconds
    pub quote_waiting_time_ms: Option<u32>,
    /// When true, suppresses app fees. Used by payment flow where origin and
    /// destination are the same token on different networks (no swap).
    #[serde(default)]
    pub is_payment: Option<bool>,
}

/// Build the camelCase JSON body from a QuoteRequest, injecting server-side
/// appFees and referral from env config.
fn build_quote_body(state: &AppState, request: &QuoteRequest) -> Value {
    let mut body = serde_json::json!({
        "dry": request.dry,
        "swapType": request.swap_type,
        "slippageTolerance": request.slippage_tolerance,
        "originAsset": request.origin_asset,
        "depositType": request.deposit_type,
        "destinationAsset": request.destination_asset,
        "amount": request.amount,
        "refundTo": request.refund_to,
        "refundType": request.refund_type,
        "recipient": request.recipient,
        "recipientType": request.recipient_type,
        "deadline": request.deadline,
        "quoteWaitingTimeMs": request.quote_waiting_time_ms,
    });

    // Inject app fees when origin != destination. Skip for payments, same-asset
    // quotes, and stablecoin→stablecoin (USDC/USDT, including bare NEAR ids).
    if let (Some(fee_bps), Some(recipient)) = (
        state.env_vars.oneclick_app_fee_bps,
        state.env_vars.oneclick_app_fee_recipient.as_ref(),
    ) && should_inject_app_fee(request)
    {
        body["appFees"] = serde_json::json!([{ "recipient": recipient, "fee": fee_bps }]);
    }

    // Inject referral
    if let Some(referral) = state.env_vars.oneclick_referral.as_ref() {
        body["referral"] = serde_json::json!(referral);
    }

    body
}

fn should_inject_app_fee(request: &QuoteRequest) -> bool {
    if request.is_payment.unwrap_or(false) {
        return false;
    }
    if same_quote_asset(&request.origin_asset, &request.destination_asset) {
        return false;
    }
    !is_stablecoin_to_stablecoin(&request.origin_asset, &request.destination_asset)
}

/// Proxy endpoint for 1click API quote.
/// When `dao_id` is provided and the DAO is confidential, routes to the
/// confidential API with DAO JWT and API key.
/// Otherwise proxies to the regular 1click API.
/// Server-side appFees and referral are injected in both paths.
#[tracing::instrument(
    level = "info",
    skip_all,
    fields(
        dao_id = request.dao_id.as_ref().map(|d| d.as_str()),
        user = auth.0.as_ref().map(|u| u.account_id.as_str()),
        origin_asset = %request.origin_asset,
        destination_asset = %request.destination_asset
    )
)]
pub async fn get_quote(
    State(state): State<Arc<AppState>>,
    auth: OptionalAuthUser,
    Json(request): Json<QuoteRequest>,
) -> Result<Json<Value>, (StatusCode, String)> {
    let mut body = build_quote_body(&state, &request);
    // Record the injection decision on the response. The fee list 1Click
    // returns also contains its own protocol fee, so a length check is not
    // a reliable signal for callers.
    let has_app_fee: bool = body.get("appFees").is_some();

    // Check confidentiality when dao_id is provided
    let confidential_dao = match &request.dao_id {
        Some(dao_id)
            if auth
                .verify_member_if_confidential(&state.db_pool, dao_id)
                .await? =>
        {
            Some(dao_id)
        }
        _ => None,
    };
    let (url, access_token) = match confidential_dao {
        Some(dao_id) => (
            api_url_or_500(&state.env_vars.confidential_api_url, "v0/quote")?,
            Some(super::confidential::refresh_dao_jwt(&state, dao_id).await?),
        ),
        None => (
            api_url_or_500(&state.env_vars.oneclick_api_url, "v0/quote")?,
            state.env_vars.oneclick_jwt_token.clone(),
        ),
    };
    let client = OneClickClient::new(&state);

    // The withdraw fee can rise between quote and execution. With no slippage
    // 1Click then holds the payment until the quote deadline, so a dry quote
    // reads the fee first and the live quote gets room for it to rise.
    if needs_withdrawal_slippage(&request) {
        let mut dry_body = body.clone();
        dry_body["dry"] = serde_json::json!(true);
        let dry = client
            .post(url.clone(), &dry_body, access_token.as_deref())
            .await?;
        body["slippageTolerance"] = serde_json::json!(withdrawal_slippage_bps(&dry["quote"]));
    }

    client
        .post(url, &body, access_token.as_deref())
        .await
        .map(|value| Json(with_has_app_fee(value, has_app_fee)))
}

/// Upper bound, so a small payment does not get an outsized tolerance.
const MAX_WITHDRAWAL_SLIPPAGE_BPS: u32 = 500;

/// Live payment quotes that leave Intents. Not `origin != destination`: a
/// same-asset withdrawal (Tron USDT to Tron) pays the withdraw fee too.
fn needs_withdrawal_slippage(request: &QuoteRequest) -> bool {
    request.is_payment.unwrap_or(false)
        && request.dry != Some(true)
        && request
            .recipient_type
            .as_deref()
            .is_some_and(|value| value.eq_ignore_ascii_case("DESTINATION_CHAIN"))
}

/// Basis points that leave room for the withdraw fee to double, never more
/// than about $1 of the payment or the cap. A fee-free route gets none.
fn withdrawal_slippage_bps(quote: &Value) -> u32 {
    let positive = |field: &str| {
        quote[field]
            .as_str()
            .and_then(|value| value.parse::<f64>().ok())
            .filter(|value| *value > 0.0)
    };
    let twice_fee = match (positive("withdrawFee"), positive("amountOut")) {
        (Some(fee), Some(amount_out)) => 2.0 * fee / amount_out,
        _ => 0.0,
    };
    let one_dollar = positive("amountOutUsd").map_or(f64::INFINITY, |usd| 1.0 / usd);
    ((twice_fee.min(one_dollar) * 10_000.0).ceil() as u32).min(MAX_WITHDRAWAL_SLIPPAGE_BPS)
}

fn with_has_app_fee(mut value: Value, has_app_fee: bool) -> Value {
    if let Some(map) = value.as_object_mut() {
        map.insert("hasAppFee".to_string(), Value::Bool(has_app_fee));
    }
    value
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::utils::env::EnvVars;
    use wiremock::matchers::{body_partial_json, header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    async fn create_test_state(
        mock_server_url: &str,
        env_overrides: Option<EnvVars>,
    ) -> Arc<AppState> {
        // Load .env files for test environment
        dotenvy::from_filename(".env").ok();
        dotenvy::from_filename(".env.test").ok();

        let use_defaults = env_overrides.is_none();
        let mut env_vars = env_overrides.unwrap_or_default();
        env_vars.oneclick_api_url = mock_server_url.to_string();
        if use_defaults {
            env_vars.oneclick_jwt_token = Some("test-jwt-token".to_string());
            env_vars.oneclick_app_fee_bps = Some(50);
            env_vars.oneclick_app_fee_recipient = Some("treasury.near".to_string());
            env_vars.oneclick_referral = Some("near-treasury".to_string());
        }

        // Use the builder pattern with a lazy pool (won't connect until used)
        let db_pool = sqlx::postgres::PgPool::connect_lazy(&env_vars.database_url)
            .expect("Failed to create lazy pool");

        Arc::new(
            AppState::builder()
                .db_pool(db_pool)
                .env_vars(env_vars)
                .build()
                .await
                .expect("Failed to build test AppState"),
        )
    }

    fn create_test_request() -> QuoteRequest {
        // Request format based on 1click API documentation
        // See: https://docs.near-intents.org/near-intents/integration/distribution-channels/1click-api
        QuoteRequest {
            dao_id: None,
            dry: Some(true),
            swap_type: Some("EXACT_INPUT".to_string()),
            slippage_tolerance: Some(100), // 1% in basis points
            origin_asset: "nep141:wrap.near".to_string(),
            deposit_type: Some("ORIGIN_CHAIN".to_string()),
            destination_asset: "nep141:usdt.tether-token.near".to_string(),
            amount: "1000000000000000000000000".to_string(), // 1 NEAR in yoctoNEAR
            refund_to: Some("user.near".to_string()),
            refund_type: Some("ORIGIN_CHAIN".to_string()),
            recipient: Some("user.near".to_string()),
            recipient_type: Some("DESTINATION_CHAIN".to_string()),
            deadline: "2026-01-18T16:30:00.000Z".to_string(), // Required ISO 8601 timestamp
            quote_waiting_time_ms: Some(3000),
            is_payment: None,
        }
    }

    fn quote_request(origin: &str, destination: &str, is_payment: Option<bool>) -> QuoteRequest {
        QuoteRequest {
            origin_asset: origin.to_string(),
            destination_asset: destination.to_string(),
            is_payment,
            ..create_test_request()
        }
    }

    #[test]
    fn stamps_has_app_fee_on_quote_response() {
        let charged = with_has_app_fee(serde_json::json!({ "quote": {} }), true);
        assert_eq!(charged["hasAppFee"], true);
        let skipped = with_has_app_fee(serde_json::json!({ "quote": {} }), false);
        assert_eq!(skipped["hasAppFee"], false);
    }

    #[test]
    fn injects_app_fee_for_near_to_usdt() {
        assert!(should_inject_app_fee(&create_test_request()));
    }

    #[test]
    fn skips_app_fee_for_payments_and_same_asset() {
        assert!(!should_inject_app_fee(&quote_request(
            "nep141:wrap.near",
            "nep141:eth.omft.near",
            Some(true),
        )));
        assert!(!should_inject_app_fee(&quote_request(
            "nep141:wrap.near",
            "wrap.near",
            None,
        )));
    }

    #[test]
    fn skips_app_fee_for_stablecoin_to_stablecoin() {
        assert!(!should_inject_app_fee(&quote_request(
            "17208628f84f5d6ad33f0da3bbbeb27ffcb398eac501a31bd6ad2011e36133a1",
            "1cs_v1:eth:erc20:0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48",
            None,
        )));
        assert!(!should_inject_app_fee(&quote_request(
            "nep141:17208628f84f5d6ad33f0da3bbbeb27ffcb398eac501a31bd6ad2011e36133a1",
            "usdt.tether-token.near",
            None,
        )));
    }

    #[test]
    fn withdrawal_slippage_is_twice_the_fee_up_to_one_dollar() {
        let bps = |fee: &str, amount_out: &str, usd: &str| {
            withdrawal_slippage_bps(&serde_json::json!({
                "withdrawFee": fee,
                "amountOut": amount_out,
                "amountOutUsd": usd,
            }))
        };
        // 2,000 USDT to Tron, fee 2.89: twice the fee is over $1.
        assert_eq!(bps("2894842", "2000000000", "1998.17"), 6);
        // 100 USDC to NEAR, fee 0.004: twice the fee is under a cent.
        assert_eq!(bps("4000", "100000000", "100.0"), 1);
        // 5 USDC to Ethereum, fee 0.60: capped at 5%.
        assert_eq!(bps("600000", "5000000", "5.0"), 500);
        // wNEAR to NEAR has no fee.
        assert_eq!(bps("0", "5000000000000000000000000", "13.05"), 0);
        assert_eq!(withdrawal_slippage_bps(&Value::Null), 0);
    }

    #[test]
    fn only_live_payment_withdrawals_get_slippage() {
        let tron_usdt = "nep141:tron-d28a265909efecdcee7c5028585214ea0b96f015.omft.near";
        let withdrawal = QuoteRequest {
            dry: Some(false),
            ..quote_request(tron_usdt, tron_usdt, Some(true))
        };
        assert!(needs_withdrawal_slippage(&withdrawal));
        assert!(!needs_withdrawal_slippage(&QuoteRequest {
            dry: Some(true),
            ..withdrawal.clone()
        }));
        assert!(!needs_withdrawal_slippage(&QuoteRequest {
            is_payment: None,
            ..withdrawal.clone()
        }));
        assert!(!needs_withdrawal_slippage(&QuoteRequest {
            recipient_type: Some("CONFIDENTIAL_INTENTS".to_string()),
            ..withdrawal
        }));
    }

    /// Realistic mock response based on actual 1click API response
    /// Captured from: POST https://1click.chaindefuser.com/v0/quote
    fn create_realistic_quote_response() -> serde_json::Value {
        serde_json::json!({
            "quote": {
                "amountIn": "1000000000000000000000000",
                "amountInFormatted": "1.0",
                "amountInUsd": "1.7100",
                "minAmountIn": "1000000000000000000000000",
                "amountOut": "1714985",
                "amountOutFormatted": "1.714985",
                "amountOutUsd": "1.7100",
                "minAmountOut": "1697835",
                "timeEstimate": 20
            },
            "quoteRequest": {
                "dry": true,
                "depositMode": "SIMPLE",
                "swapType": "EXACT_INPUT",
                "slippageTolerance": 100,
                "originAsset": "nep141:wrap.near",
                "depositType": "ORIGIN_CHAIN",
                "destinationAsset": "nep141:usdt.tether-token.near",
                "amount": "1000000000000000000000000",
                "refundTo": "user.near",
                "refundType": "ORIGIN_CHAIN",
                "recipient": "user.near",
                "recipientType": "DESTINATION_CHAIN",
                "deadline": "2026-01-18T16:30:00.000Z",
                "quoteWaitingTimeMs": 3000
            },
            "signature": "ed25519:Sqg1sRLhpg1QtC9g69DKphB4qBBLUbqVYcPgytZ6LbQR275LtXNojsgpFBs9EKpdMn9sLkfPXZjBAMVPmVNEcre",
            "timestamp": "2026-01-18T15:55:15.062Z",
            "correlationId": "261f3a3b-9568-4dd6-85a5-2688b370d07a"
        })
    }

    #[tokio::test]
    async fn test_quote_request_forwards_to_oneclick_api() {
        let mock_server = MockServer::start().await;

        let mock_response = create_realistic_quote_response();

        Mock::given(method("POST"))
            .and(path("/v0/quote"))
            .and(header("content-type", "application/json"))
            .and(header("Authorization", "Bearer test-jwt-token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(&mock_response))
            .expect(1)
            .mount(&mock_server)
            .await;

        let state = create_test_state(&mock_server.uri(), None).await;
        let request = create_test_request();

        let result = get_quote(State(state), OptionalAuthUser(None), Json(request)).await;

        assert!(result.is_ok());
        let response = result.unwrap();

        // Verify key response fields from realistic mock (nested under "quote")
        assert!(response.0.get("quote").is_some());
        let quote = &response.0["quote"];
        assert_eq!(quote["amountIn"], "1000000000000000000000000");
        assert_eq!(quote["amountOut"], "1714985");
        assert_eq!(quote["timeEstimate"], 20);

        // Verify other top-level fields
        assert!(response.0.get("signature").is_some());
        assert!(response.0.get("timestamp").is_some());
        assert!(response.0.get("correlationId").is_some());
    }

    #[tokio::test]
    async fn live_payment_withdrawal_quotes_dry_first_then_sends_the_slippage() {
        let tron_usdt = "nep141:tron-d28a265909efecdcee7c5028585214ea0b96f015.omft.near";
        let mock_server = MockServer::start().await;
        // 2,000 USDT with a 2.89 fee: twice the fee is over $1, so 6 bps.
        Mock::given(method("POST"))
            .and(path("/v0/quote"))
            .and(body_partial_json(
                serde_json::json!({ "dry": true, "slippageTolerance": 0 }),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "quote": {
                    "withdrawFee": "2894842",
                    "amountOut": "2000000000",
                    "amountOutUsd": "1998.17",
                }
            })))
            .expect(1)
            .mount(&mock_server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v0/quote"))
            .and(body_partial_json(
                serde_json::json!({ "dry": false, "slippageTolerance": 6 }),
            ))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(create_realistic_quote_response()),
            )
            .expect(1)
            .mount(&mock_server)
            .await;

        let state = create_test_state(&mock_server.uri(), None).await;
        let request = QuoteRequest {
            dry: Some(false),
            slippage_tolerance: Some(0),
            ..quote_request(tron_usdt, tron_usdt, Some(true))
        };

        let result = get_quote(State(state), OptionalAuthUser(None), Json(request)).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_quote_handles_oneclick_api_error() {
        let mock_server = MockServer::start().await;

        // Error response format based on typical API error patterns
        Mock::given(method("POST"))
            .and(path("/v0/quote"))
            .respond_with(ResponseTemplate::new(400).set_body_json(serde_json::json!({
                "error": "Invalid asset pair",
                "code": "INVALID_ASSET",
                "details": "The specified origin or destination asset is not supported"
            })))
            .mount(&mock_server)
            .await;

        let state = create_test_state(&mock_server.uri(), None).await;

        let request = QuoteRequest {
            dao_id: None,
            dry: Some(true),
            swap_type: None,
            slippage_tolerance: None,
            origin_asset: "invalid.near".to_string(),
            deposit_type: None,
            destination_asset: "also-invalid.near".to_string(),
            amount: "1000000".to_string(),
            refund_to: None,
            refund_type: None,
            recipient: None,
            recipient_type: None,
            deadline: "2026-01-18T16:30:00.000Z".to_string(),
            quote_waiting_time_ms: None,
            is_payment: None,
        };

        let result = get_quote(State(state), OptionalAuthUser(None), Json(request)).await;

        assert!(result.is_err());
        let (status, message) = result.unwrap_err();
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(message, "Invalid asset pair");
    }

    #[tokio::test]
    async fn test_quote_without_jwt_token() {
        // Load .env files first
        dotenvy::from_filename(".env").ok();
        dotenvy::from_filename(".env.test").ok();

        let mock_server = MockServer::start().await;

        // This test verifies we can make requests without JWT token
        Mock::given(method("POST"))
            .and(path("/v0/quote"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(create_realistic_quote_response()),
            )
            .mount(&mock_server)
            .await;

        let env_vars = EnvVars {
            oneclick_jwt_token: None, // No JWT token
            oneclick_app_fee_bps: Some(50),
            oneclick_app_fee_recipient: Some("treasury.near".to_string()),
            oneclick_referral: None,
            ..Default::default()
        };

        let state = create_test_state(&mock_server.uri(), Some(env_vars)).await;

        let request = QuoteRequest {
            dao_id: None,
            dry: Some(true),
            swap_type: None,
            slippage_tolerance: None,
            origin_asset: "nep141:wrap.near".to_string(),
            deposit_type: None,
            destination_asset: "nep141:usdt.tether-token.near".to_string(),
            amount: "1000000".to_string(),
            refund_to: None,
            refund_type: None,
            recipient: None,
            recipient_type: None,
            deadline: "2026-01-18T16:30:00.000Z".to_string(),
            quote_waiting_time_ms: None,
            is_payment: None,
        };

        let result = get_quote(State(state), OptionalAuthUser(None), Json(request)).await;
        assert!(result.is_ok());
    }

    /// Integration test that calls the real 1click API
    /// Run with: cargo test test_real_oneclick_api -- --ignored
    ///
    /// Note: This test requires network access to https://1click.chaindefuser.com
    /// and may be rate limited without a JWT token.
    #[tokio::test]
    async fn test_real_oneclick_api() {
        dotenvy::from_filename(".env").ok();
        dotenvy::from_filename(".env.test").ok();

        let env_vars = EnvVars {
            // Use real API URL
            oneclick_api_url: "https://1click.chaindefuser.com".to_string(),
            // JWT token from env if available
            oneclick_jwt_token: std::env::var("ONECLICK_JWT_TOKEN").ok(),
            oneclick_app_fee_bps: Some(50),
            oneclick_app_fee_recipient: Some("treasury.near".to_string()),
            oneclick_referral: Some("near-treasury".to_string()),
            ..Default::default()
        };

        let db_pool = sqlx::postgres::PgPool::connect_lazy(&env_vars.database_url)
            .expect("Failed to create lazy pool");

        let state = Arc::new(
            AppState::builder()
                .db_pool(db_pool)
                .env_vars(env_vars)
                .build()
                .await
                .expect("Failed to build AppState"),
        );

        // Request a dry run quote for NEAR -> USDT swap
        // Generate a deadline 10 minutes in the future
        let deadline = chrono::Utc::now() + chrono::Duration::minutes(10);
        let request = QuoteRequest {
            dao_id: None,
            dry: Some(true), // Important: dry run only
            swap_type: Some("EXACT_INPUT".to_string()),
            slippage_tolerance: Some(100),
            origin_asset: "nep141:wrap.near".to_string(),
            deposit_type: Some("ORIGIN_CHAIN".to_string()),
            destination_asset: "nep141:usdt.tether-token.near".to_string(),
            amount: "1000000000000000000000000".to_string(), // 1 NEAR
            refund_to: Some("test.near".to_string()),
            refund_type: Some("ORIGIN_CHAIN".to_string()),
            recipient: Some("test.near".to_string()),
            recipient_type: Some("DESTINATION_CHAIN".to_string()),
            deadline: deadline.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string(),
            quote_waiting_time_ms: Some(5000),
            is_payment: None,
        };

        let result = get_quote(State(state), OptionalAuthUser(None), Json(request)).await;

        match result {
            Ok(response) => {
                println!(
                    "Real API response: {}",
                    serde_json::to_string_pretty(&response.0).unwrap()
                );

                // Verify expected response fields are present based on real API response
                assert!(
                    response.0.get("quote").is_some(),
                    "Response should contain quote object"
                );
                let quote = &response.0["quote"];
                assert!(
                    quote.get("amountIn").is_some(),
                    "quote should contain amountIn"
                );
                assert!(
                    quote.get("amountOut").is_some(),
                    "quote should contain amountOut"
                );
                assert!(
                    quote.get("timeEstimate").is_some(),
                    "quote should contain timeEstimate"
                );

                assert!(
                    response.0.get("signature").is_some(),
                    "Response should contain signature"
                );
                assert!(
                    response.0.get("timestamp").is_some(),
                    "Response should contain timestamp"
                );
                assert!(
                    response.0.get("correlationId").is_some(),
                    "Response should contain correlationId"
                );
            }
            Err((status, message)) => {
                // API might reject due to rate limiting or invalid parameters
                println!("API error: {} - {}", status, message);
                // Don't fail the test - just log the error for debugging
                // This helps understand what the real API returns
            }
        }
    }
}
