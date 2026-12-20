use std::sync::{Arc, LazyLock};

use axum::{
    Json,
    extract::State,
    http::{HeaderMap, StatusCode},
};
use near_account_id::AccountType;
use near_api::{
    Account, AccountId, NearToken, PublicKey, Tokens, Transaction,
    types::transaction::actions::{
        Action, DeterministicAccountStateInit, DeterministicStateInitAction,
    },
};
use serde::{Deserialize, Serialize};

use crate::{
    AppState,
    utils::{client_ip::client_key, request_throttle::KeyedThrottle},
};

static THROTTLE: LazyLock<KeyedThrottle> =
    LazyLock::new(|| KeyedThrottle::new("user_create", 3, 3, 30, 30));

/// Most state-init bytes (keys plus values) a new deterministic account may
/// start with. A fresh passkey wallet holds well under 100 bytes. Anything past
/// the zero-balance allowance fails on chain for lack of balance, after the
/// signer has paid the gas.
const MAX_STATE_INIT_BYTES: usize = 256;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateUserRequest {
    pub account_id: AccountId,
    /// Required for `NamedAccount` creation. Ignored for implicit and
    /// deterministic accounts.
    #[serde(default)]
    pub public_key: Option<PublicKey>,
    /// State-init payload for `NearDeterministicAccount` creation (NEP-616).
    /// Required when `account_id` is a deterministic (`0s...`) account.
    /// Versioned global-contract code reference plus the initial trie state.
    /// Reuses the near-api wire format: `{ "V1": { "code": ..., "data": ... } }`
    /// where `data` is a base64-keyed/base64-valued map.
    #[serde(default)]
    pub state_init: Option<DeterministicAccountStateInit>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateUserResponse {
    pub account_id: AccountId,
    pub created: bool,
}

#[tracing::instrument(level = "info", skip_all, fields(account_id = %payload.account_id))]
pub async fn create_user_account(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(payload): Json<CreateUserRequest>,
) -> Result<Json<CreateUserResponse>, (StatusCode, String)> {
    // Throttle before any on-chain work: each call spends our signer's gas.
    if !THROTTLE.check(&client_key(&headers)) {
        return Err((
            StatusCode::TOO_MANY_REQUESTS,
            "Too many requests. Please try again in a minute.".to_string(),
        ));
    }

    if payload
        .state_init
        .as_ref()
        .is_some_and(|init| state_init_bytes(init) > MAX_STATE_INIT_BYTES)
    {
        return Err((
            StatusCode::BAD_REQUEST,
            format!("State init may hold at most {MAX_STATE_INIT_BYTES} bytes"),
        ));
    }

    let account_id = payload.account_id.clone();

    // Only allow creation for accounts that do not exist yet.
    match Account(account_id.clone())
        .view()
        .fetch_from(&state.network)
        .await
    {
        Ok(_) => {
            return Err((
                StatusCode::CONFLICT,
                format!("Account {} already exists", account_id),
            ));
        }
        Err(e) => {
            if !e.to_string().contains("UnknownAccount") {
                return Err((
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("Failed to check account existence: {}", e),
                ));
            }
        }
    }

    match account_id.get_account_type() {
        AccountType::NamedAccount => {
            let public_key = payload.public_key.ok_or((
                StatusCode::BAD_REQUEST,
                "Missing public key for named account creation".to_string(),
            ))?;
            Account::create_account(account_id.clone())
                // Account creation requires Transfer action, but it allows 0 deposit.
                .fund_myself(state.signer_id.clone(), NearToken::from_yoctonear(0))
                .with_public_key(public_key)
                .with_signer(state.signer.clone())
                .send_to(&state.network)
                .await
                .map_err(|e| {
                    tracing::warn!("Error creating user account {}: {}", account_id, e);
                    (StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
                })?
                .into_result()
                .map_err(|e| {
                    tracing::warn!("Error creating user account {}: {}", account_id, e);
                    (StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
                })?;
        }
        AccountType::NearImplicitAccount => {
            Tokens::account(state.signer_id.clone())
                .send_to(account_id.clone())
                // Account creation requires Transfer action, but it allows 0 deposit.
                .near(NearToken::from_yoctonear(0))
                .with_signer(state.signer.clone())
                .send_to(&state.network)
                .await
                .map_err(|e| {
                    tracing::warn!(
                        "Error sending near to implicit account {}: {}",
                        account_id,
                        e
                    );
                    (StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
                })?
                .into_result()
                .map_err(|e| {
                    tracing::warn!(
                        "Error sending near to implicit account {}: {}",
                        account_id,
                        e
                    );
                    (StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
                })?;
        }
        AccountType::NearDeterministicAccount => {
            let state_init = payload.state_init.ok_or((
                StatusCode::BAD_REQUEST,
                "Missing state-init args for deterministic account creation".to_string(),
            ))?;

            let action = Action::DeterministicStateInit(Box::new(DeterministicStateInitAction {
                state_init,
                deposit: NearToken::from_near(0),
            }));

            // The deterministic account id (`0s...`) is the transaction receiver;
            // the protocol verifies it matches the hash of the state-init.
            Transaction::construct(state.signer_id.clone(), account_id.clone())
                .add_action(action)
                .with_signer(state.signer.clone())
                .send_to(&state.network)
                .await
                .map_err(|e| {
                    tracing::warn!("Error creating deterministic account {}: {}", account_id, e);
                    (StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
                })?
                .into_result()
                .map_err(|e| {
                    tracing::warn!("Error creating deterministic account {}: {}", account_id, e);
                    (StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
                })?;
        }
        _ => {
            return Err((
                StatusCode::BAD_REQUEST,
                format!(
                    "Unsupported account type: {:?}",
                    account_id.get_account_type()
                ),
            ));
        }
    }

    let details = format!("Ledger user account created: {account_id}",);
    if let Err(e) = state.telegram_client.send_message(&details).await {
        tracing::warn!("Failed to send Telegram notification: {}", e);
    }

    Ok(Json(CreateUserResponse {
        account_id,
        created: true,
    }))
}

fn state_init_bytes(init: &DeterministicAccountStateInit) -> usize {
    let DeterministicAccountStateInit::V1(init) = init;
    init.data
        .iter()
        .map(|(key, value)| key.len() + value.len())
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;
    use near_api::types::transaction::actions::{
        DeterministicAccountStateInitV1, GlobalContractIdentifier,
    };

    fn state_init(value_len: usize) -> DeterministicAccountStateInit {
        DeterministicAccountStateInit::V1(DeterministicAccountStateInitV1 {
            code: GlobalContractIdentifier::AccountId(
                "ed25519-passkey-wallet-contract.trezu.near"
                    .parse()
                    .unwrap(),
            ),
            data: [(Vec::new(), vec![0; value_len])].into(),
        })
    }

    #[test]
    fn state_init_size_counts_keys_and_values() {
        assert_eq!(state_init_bytes(&state_init(85)), 85);
        // The abusive requests carried 1 KB to 1.5 MB of zero padding.
        assert!(state_init_bytes(&state_init(1_029)) > MAX_STATE_INIT_BYTES);
    }
}
