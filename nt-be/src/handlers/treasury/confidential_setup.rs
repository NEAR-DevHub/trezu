//! Confidential treasury setup — authenticates a newly created DAO with the
//! 1Click confidential intents API, then updates its policy to the user's
//! desired configuration.
//!
//! Flow (all executed by the backend signer which is the sole initial member):
//! 1. Submit auth proposal (v1.signer sign call) → vote → extract MPC signature
//! 2. Authenticate with 1Click API using the MPC signature
//! 3. Submit ChangePolicy proposal (user's real config) → vote

use std::collections::HashSet;
use std::sync::Arc;

use base64::Engine;
use near_api::{AccountId, Contract, NearGas, NearToken};
use reqwest::StatusCode;
use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::create::{ProgressEvent, fetch_dao_policy, policy_group_members, send_progress};
use crate::AppState;
use crate::constants::INTENTS_CONTRACT_ID;
use crate::handlers::intents::confidential::prepare_auth::{
    build_auth_proposal, build_bulk_payment_auth_proposal,
};
use crate::handlers::intents::confidential::submitter::{
    extract_mpc_signature, fetch_mpc_public_key, mpc_domain_for_key,
};
use crate::observability::sanitize_sensitive_json_value;
use crate::services::mpc_domain::{
    assign_current_treasury_domain, store_bulk_eddsa_domain, treasury_eddsa_domain,
};
use crate::services::{CredentialScope, TokenBundle};
use crate::utils::url::api_url_or_500;

/// Run the full confidential setup for a newly created treasury.
///
/// The treasury must have been created with `state.signer_id` as the sole
/// Admin+Approver member (threshold=1) so this function can submit and
/// immediately approve proposals.
///
/// When `resume` is false (fresh creation this run), skip on-chain/DB
/// idempotency probes and execute each step directly. When true (sweeper /
/// in-session recovery), check whether each step already completed before
/// submitting transactions.
#[tracing::instrument(level = "info", skip_all, fields(treasury_id = %treasury_id, resume))]
pub async fn setup_confidential_treasury(
    state: &Arc<AppState>,
    treasury_id: &AccountId,
    target_policy: Value,
    progress: Option<&mpsc::Sender<ProgressEvent>>,
    resume: bool,
) -> Result<(), (StatusCode, String)> {
    if resume {
        tracing::info!(
            "Confidential setup: resuming {} — checking each step before acting",
            treasury_id
        );
    } else {
        tracing::info!(
            "Confidential setup: fresh DAO {} — running steps without pre-checks",
            treasury_id
        );
    }

    // ── Add Public Key to intents.near (idempotent) ─────────────────────
    if let Some(tx) = progress {
        send_progress(tx, "adding_public_key", "in_progress").await;
    }

    // Fresh creates take the post-rotation domain. Resumes keep whatever was
    // stored (NULL stays on the legacy domain, so an in-progress treasury
    // created before the rotation does not switch keys mid-setup).
    let domain_id = if resume {
        treasury_eddsa_domain(&state.db_pool, treasury_id.as_str()).await
    } else {
        assign_current_treasury_domain(&state.db_pool, treasury_id.as_str()).await
    }
    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;

    let treasury_id_public_key =
        fetch_mpc_public_key(state, treasury_id.as_str(), treasury_id.as_str(), domain_id).await?;

    let public_key_already_registered = if resume {
        intents_has_public_key(state, treasury_id, &treasury_id_public_key).await?
    } else {
        false
    };

    if public_key_already_registered {
        tracing::info!(
            "Confidential setup: public key already registered for {}, skipping add",
            treasury_id
        );
    } else {
        let public_key_args = json!({
            "public_key": treasury_id_public_key,
        });
        let public_key_args_b64 =
            base64::engine::general_purpose::STANDARD.encode(public_key_args.to_string());
        submit_and_approve_proposal(
            state,
            treasury_id,
            json!({
            "proposal": {
                "description": "Add public key to intents.near",
                "kind": {
                    "FunctionCall": {
                        "receiver_id": INTENTS_CONTRACT_ID,
                        "actions": [{
                            "method_name": "add_public_key",
                            "args": public_key_args_b64,
                            "deposit": "1",
                            "gas": NearGas::from_tgas(5),
                        }],
                    }
                }
            }}),
        )
        .await?;
    }

    if let Some(tx) = progress {
        send_progress(tx, "adding_public_key", "completed").await;
    }

    // ── Auth proposal + 1Click authentication (idempotent) ──────────────
    if let Some(tx) = progress {
        send_progress(tx, "authenticating", "in_progress").await;
    }

    let already_authenticated = if resume {
        has_valid_confidential_token(state, treasury_id).await
    } else {
        false
    };

    if already_authenticated {
        tracing::info!(
            "Confidential setup: {} already authenticated with 1Click, skipping auth",
            treasury_id
        );
    } else {
        tracing::info!(
            "Confidential setup: creating auth proposal for {}",
            treasury_id
        );

        let (auth_proposal, auth_payload) =
            build_auth_proposal(state, treasury_id.as_str()).await?;

        let (proposal_id, vote_result_debug) =
            submit_and_approve_proposal(state, treasury_id, auth_proposal).await?;

        tracing::info!(
            "Confidential setup: auth proposal #{} approved for {}",
            proposal_id,
            treasury_id
        );

        let sig_bytes = extract_mpc_signature(&vote_result_debug).ok_or_else(|| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to extract MPC signature from auth proposal result".to_string(),
            )
        })?;
        let sig_b58 = format!("ed25519:{}", bs58::encode(&sig_bytes).into_string());

        authenticate_with_1click(
            state,
            treasury_id,
            &treasury_id_public_key,
            &auth_payload,
            &sig_b58,
        )
        .await?;

        tracing::info!(
            "Confidential setup: DAO {} authenticated with 1Click",
            treasury_id
        );
    }

    if let Some(tx) = progress {
        send_progress(tx, "authenticating", "completed").await;
    }

    // ── Create + auth bulk-payment subaccount ───────────────────────────
    if let Some(tx) = progress {
        send_progress(tx, "bulk_payment_setup", "in_progress").await;
    }

    if let Err(e) = setup_bulk_payment_subaccount(state, treasury_id).await {
        // Don't fail the whole confidential setup if bulk-payment provisioning
        // breaks — the DAO is still usable for non-bulk confidential flows.
        tracing::error!(
            "Bulk-payment subaccount setup failed for {}: {} ({})",
            treasury_id,
            e.1,
            e.0
        );
        if let Some(tx) = progress {
            send_progress(tx, "bulk_payment_setup", "failed").await;
        }
    } else if let Some(tx) = progress {
        send_progress(tx, "bulk_payment_setup", "completed").await;
    }

    // ── Change policy to user's config ──────────────────────────────────
    if let Some(tx) = progress {
        send_progress(tx, "setting_policy", "in_progress").await;
    }

    let expected_members = policy_group_members(&target_policy);
    let policy_already_applied = if resume {
        tracing::info!(
            treasury = %treasury_id,
            expected_members = ?expected_members,
            "Confidential setup: checking whether user policy is already on-chain"
        );
        user_policy_applied(state, treasury_id, &expected_members).await?
    } else {
        false
    };

    if policy_already_applied {
        tracing::info!(
            "Confidential setup: policy already reflects user config for {}, skipping ChangePolicy",
            treasury_id
        );
    } else {
        let change_policy_proposal = json!({
            "proposal": {
                "description": "Set treasury policy to user configuration",
                "kind": {
                    "ChangePolicy": {
                        "policy": target_policy,
                    }
                }
            }
        });

        let (policy_proposal_id, _) =
            submit_and_approve_proposal(state, treasury_id, change_policy_proposal).await?;

        tracing::info!(
            "Confidential setup: policy proposal #{} approved for {}",
            policy_proposal_id,
            treasury_id
        );
    }

    // On resume, verify on-chain policy after a possibly skipped ChangePolicy.
    // On a fresh run we just submitted ChangePolicy (or it failed with Err above).
    if resume && !user_policy_applied(state, treasury_id, &expected_members).await? {
        tracing::error!(
            treasury = %treasury_id,
            expected_members = ?expected_members,
            "ChangePolicy finished but user members are still not on-chain policy"
        );
        return Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            "ChangePolicy did not apply user members to on-chain policy".to_string(),
        ));
    }

    if resume {
        tracing::info!(
            treasury = %treasury_id,
            expected_members = ?expected_members,
            "Confidential setup: user policy verified on-chain"
        );
    }

    if let Some(tx) = progress {
        send_progress(tx, "setting_policy", "completed").await;
    }

    Ok(())
}

/// Derive `<prefix>.<factory>` from a sputnik-dao id and the factory account.
/// Mirrors the contract-side derivation in `bulk-payment::create_confidential_subaccount`.
pub fn derive_bulk_subaccount_id(
    dao_id: &AccountId,
    factory_id: &AccountId,
) -> Result<AccountId, (StatusCode, String)> {
    let prefix = dao_id
        .as_str()
        .strip_suffix(".sputnik-dao.near")
        .ok_or_else(|| {
            (
                StatusCode::BAD_REQUEST,
                format!("dao_id {} must end with .sputnik-dao.near", dao_id),
            )
        })?;
    if prefix.is_empty() || prefix.contains('.') {
        return Err((
            StatusCode::BAD_REQUEST,
            format!(
                "dao_id {} must have exactly one label before the suffix",
                dao_id
            ),
        ));
    }
    format!("{}.{}", prefix, factory_id).parse().map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("derived sub id invalid: {}", e),
        )
    })
}

/// Provision the per-DAO bulk-payment subaccount and authenticate it with 1Click.
///
/// Steps:
/// 1. Call factory `bulk-payment.near::create_confidential_subaccount({dao_id})`.
///    Factory creates `<prefix>.bulk-payment.near`, deploys global code, runs init + bootstrap.
/// 2. Poll `<sub>::get_bootstrap_status` until `Ready { mpc_public_key, dao_mpc_public_key }`.
/// 3. Build NEP-413 auth proposal with `signer_id=<sub>`, `path=<dao_id>`. The DAO
///    submits + approves; the resulting MPC signature uses the DAO's key, which is
///    valid for `<sub>` because `bootstrap` registered the DAO's pubkey under `<sub>`
///    on intents.near.
/// 4. Authenticate with 1Click using sub as `signer_id` + DAO's pubkey + extracted sig.
/// 5. Store JWT in `bulk_payment_*` columns on `monitored_accounts`.
///
/// Make sure the DAO's bulk-payment subaccount exists and is bootstrapped.
/// Idempotent: skips the factory call when the subaccount already reports a
/// bootstrap status, and (re)uses `bootstrap`'s Ready state otherwise.
/// Returns the subaccount id and the DAO's derived MPC public key.
#[tracing::instrument(level = "debug", skip_all, fields(treasury_id = %treasury_id))]
pub(crate) async fn ensure_bulk_subaccount(
    state: &Arc<AppState>,
    treasury_id: &AccountId,
) -> Result<(AccountId, String), (StatusCode, String)> {
    let factory_id = state.bulk_payment_contract_id.clone();
    let sub_id = derive_bulk_subaccount_id(treasury_id, &factory_id)?;

    // Already provisioned? `get_bootstrap_status` answers on any initialized
    // subaccount; a missing account errors and we fall through to creation.
    let already_bootstrapped = Contract(sub_id.clone())
        .call_function("get_bootstrap_status", ())
        .read_only::<Value>()
        .fetch_from(&state.network)
        .await
        .is_ok();

    if !already_bootstrapped {
        tracing::info!(
            "Bulk-payment setup: creating subaccount {} via factory {}",
            sub_id,
            factory_id
        );

        // Factory call. Backend-signed (subsidized); the contract requires
        // `>= 0.1 NEAR` attached, but we send a bit more for storage headroom.
        near_api::Contract(factory_id.clone())
            .call_function(
                "create_confidential_subaccount",
                json!({ "dao_id": treasury_id }),
            )
            .transaction()
            .deposit(NearToken::from_millinear(150))
            .gas(NearGas::from_tgas(150))
            .with_signer(state.signer_id.clone(), state.signer.clone())
            .send_to(&state.network)
            .await
            .map_err(|e| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("factory create_confidential_subaccount failed: {}", e),
                )
            })?
            .into_result()
            .map_err(|e| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("factory create_confidential_subaccount failed: {}", e),
                )
            })?;
    }

    // Poll bootstrap status. Bootstrap fans out 2× derived_public_key + 2×
    // add_public_key, so it usually settles in 1–2 blocks; cap at ~30s.
    let dao_mpc_public_key = poll_bootstrap_ready(state, &sub_id).await?;
    // The contract derives this key itself. Match it back to a domain so later
    // bulk auth and recipient submits sign with the key that was registered,
    // including subaccounts whose wasm is still on the legacy domain.
    let bulk_domain =
        mpc_domain_for_key(state, treasury_id.as_str(), "", &dao_mpc_public_key).await?;
    store_bulk_eddsa_domain(&state.db_pool, treasury_id.as_str(), bulk_domain)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;
    Ok((sub_id, dao_mpc_public_key))
}

async fn setup_bulk_payment_subaccount(
    state: &Arc<AppState>,
    treasury_id: &AccountId,
) -> Result<(), (StatusCode, String)> {
    let (sub_id, dao_mpc_public_key) = ensure_bulk_subaccount(state, treasury_id).await?;

    // 3. Build + submit auth proposal (DAO signs, JWT issued for sub).
    let (auth_proposal, auth_payload) =
        build_bulk_payment_auth_proposal(state, treasury_id.as_str(), sub_id.as_str()).await?;

    let (proposal_id, vote_result_debug) =
        submit_and_approve_proposal(state, treasury_id, auth_proposal).await?;

    tracing::info!(
        "Bulk-payment setup: auth proposal #{} approved for {}",
        proposal_id,
        sub_id
    );

    // 4. Extract MPC sig + authenticate with 1Click.
    let sig_bytes = extract_mpc_signature(&vote_result_debug).ok_or_else(|| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to extract MPC signature from bulk-payment auth proposal".to_string(),
        )
    })?;
    let sig_b58 = format!("ed25519:{}", bs58::encode(&sig_bytes).into_string());

    authenticate_bulk_payment_with_1click(
        state,
        treasury_id,
        &dao_mpc_public_key,
        &auth_payload,
        &sig_b58,
    )
    .await?;

    tracing::info!(
        "Bulk-payment setup: subaccount {} authenticated with 1Click",
        sub_id
    );

    Ok(())
}

/// Poll `<sub>::get_bootstrap_status` until `Ready` or timeout (~30s).
/// Returns the DAO MPC pubkey from the Ready state.
#[tracing::instrument(level = "info", skip_all, fields(sub_account_id = %sub_id))]
async fn poll_bootstrap_ready(
    state: &Arc<AppState>,
    sub_id: &AccountId,
) -> Result<String, (StatusCode, String)> {
    const MAX_ATTEMPTS: u32 = 30;
    const SLEEP_MS: u64 = 1000;

    for attempt in 0..MAX_ATTEMPTS {
        let status: Value = match Contract(sub_id.clone())
            .call_function("get_bootstrap_status", ())
            .read_only()
            .fetch_from(&state.network)
            .await
        {
            Ok(r) => r.data,
            Err(e) => {
                // Subaccount may not exist yet on the very first attempts.
                tracing::debug!(
                    "get_bootstrap_status attempt {} for {}: {}",
                    attempt + 1,
                    sub_id,
                    e
                );
                tokio::time::sleep(std::time::Duration::from_millis(SLEEP_MS)).await;
                continue;
            }
        };

        // Status enum is serialized as `"Pending"` | `"InProgress"` |
        // `{ "Ready": { "mpc_public_key": ..., "dao_mpc_public_key": ... } }`
        // | `{ "Failed": { "reason": ... } }`.
        if let Some(ready) = status.get("Ready") {
            if let Some(dao_pk) = ready.get("dao_mpc_public_key").and_then(|v| v.as_str()) {
                return Ok(dao_pk.to_string());
            }
            return Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                "Ready state missing dao_mpc_public_key".to_string(),
            ));
        }
        if let Some(failed) = status.get("Failed") {
            return Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("bulk-payment subaccount bootstrap failed: {:?}", failed),
            ));
        }

        // Pending / InProgress — keep polling.
        tokio::time::sleep(std::time::Duration::from_millis(SLEEP_MS)).await;
    }

    Err((
        StatusCode::GATEWAY_TIMEOUT,
        format!(
            "bulk-payment subaccount {} did not reach Ready in time",
            sub_id
        ),
    ))
}

/// Authenticate the bulk-payment subaccount with the 1Click API and persist
/// the JWT in the `bulk_payment_*` columns of `monitored_accounts`.
#[tracing::instrument(level = "debug", skip_all, fields(treasury_id = %treasury_id))]
pub(crate) async fn authenticate_bulk_payment_with_1click(
    state: &Arc<AppState>,
    treasury_id: &AccountId,
    dao_public_key: &str,
    auth_payload: &Value,
    signature: &str,
) -> Result<(), (StatusCode, String)> {
    let url = api_url_or_500(&state.env_vars.confidential_api_url, "v0/auth/authenticate")?;

    let body = json!({
        "signedData": {
            "standard": "nep413",
            "payload": auth_payload,
            "public_key": dao_public_key,
            "signature": signature,
        }
    });

    let mut req = state
        .http_client
        .post(url)
        .header("content-type", "application/json");
    if let Some(api_key) = &state.env_vars.oneclick_api_key {
        req = req.header("x-api-key", api_key);
    }

    let response = req.json(&body).send().await.map_err(|e| {
        (
            StatusCode::BAD_GATEWAY,
            format!("1Click bulk-payment auth request failed: {}", e),
        )
    })?;

    let status = response.status();
    let resp_body: Value = response.json().await.unwrap_or_default();

    if !status.is_success() {
        let sanitized_body = sanitize_sensitive_json_value(&resp_body);
        return Err((
            StatusCode::BAD_GATEWAY,
            format!(
                "1Click bulk-payment auth failed ({}): {:?}",
                status, sanitized_body
            ),
        ));
    }

    if let (Some(access_token), Some(refresh_token)) = (
        resp_body.get("accessToken").and_then(|v| v.as_str()),
        resp_body.get("refreshToken").and_then(|v| v.as_str()),
    ) {
        let expires_in = resp_body
            .get("expiresIn")
            .and_then(|v| v.as_i64())
            .unwrap_or(3600);
        let expires_at = chrono::Utc::now() + chrono::Duration::seconds(expires_in);

        let bundle = TokenBundle {
            access_token: access_token.to_string(),
            refresh_token: refresh_token.to_string(),
        };
        state
            .confidential_credentials()
            .store_new(
                treasury_id.as_str(),
                CredentialScope::BulkPayment,
                &bundle,
                expires_at,
            )
            .await
            .map_err(|e| {
                // Stale-generation fence rejection during a key rotation
                // rollout is transient — retryable on an up-to-date pod.
                let status = if e.is_retryable() {
                    StatusCode::SERVICE_UNAVAILABLE
                } else {
                    StatusCode::INTERNAL_SERVER_ERROR
                };
                (status, format!("Failed to persist bulk-payment JWT: {}", e))
            })?;

        tracing::info!(
            "Stored bulk-payment JWT for DAO {} (expires in {}s)",
            treasury_id,
            expires_in
        );
    } else {
        let sanitized_body = sanitize_sensitive_json_value(&resp_body);
        return Err((
            StatusCode::BAD_GATEWAY,
            format!(
                "1Click bulk-payment auth response missing tokens: {:?}",
                sanitized_body
            ),
        ));
    }

    Ok(())
}

/// Check whether `intents.near` already has the given public key registered
/// for the treasury. Used to make the `add_public_key` step idempotent on
/// resume.
async fn intents_has_public_key(
    state: &Arc<AppState>,
    treasury_id: &AccountId,
    public_key: &str,
) -> Result<bool, (StatusCode, String)> {
    Contract(INTENTS_CONTRACT_ID.into())
        .call_function(
            "has_public_key",
            json!({
                "account_id": treasury_id.as_str(),
                "public_key": public_key,
            }),
        )
        .read_only::<bool>()
        .fetch_from(&state.network)
        .await
        .map(|r| r.data)
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to check has_public_key on intents.near: {e}"),
            )
        })
}

/// Whether a treasury already holds non-expired 1Click credentials. Used to
/// skip the auth proposal + 1Click authentication on resume.
async fn has_valid_confidential_token(state: &AppState, treasury_id: &AccountId) -> bool {
    state
        .confidential_credentials()
        .valid_unexpired(treasury_id.as_str(), CredentialScope::Dao)
        .await
        .unwrap_or(false)
}

/// Short label for logs, e.g. `ChangePolicy` or `FunctionCall:intents.near::add_public_key`.
fn proposal_kind_summary(kind: &Value) -> String {
    if kind.get("ChangePolicy").is_some() {
        return "ChangePolicy".to_string();
    }
    if let Some(fc) = kind.get("FunctionCall") {
        let receiver = fc
            .get("receiver_id")
            .and_then(|v| v.as_str())
            .unwrap_or("?");
        let method = fc
            .get("actions")
            .and_then(|a| a.as_array())
            .and_then(|a| a.first())
            .and_then(|a| a.get("method_name"))
            .and_then(|v| v.as_str())
            .unwrap_or("?");
        return format!("FunctionCall:{receiver}::{method}");
    }
    "unknown".to_string()
}

/// Submit a proposal and immediately approve it.
///
/// Returns `(proposal_id, vote_result_debug)`. The debug string can be
/// inspected for MPC signatures when the proposal triggers a v1.signer call.
///
/// Assumes `state.signer_id` is a member with sufficient permissions and
/// the vote threshold is 1.
async fn submit_and_approve_proposal(
    state: &Arc<AppState>,
    treasury_id: &AccountId,
    proposal: Value,
) -> Result<(u64, String), (StatusCode, String)> {
    let kind_summary = proposal
        .get("proposal")
        .and_then(|p| p.get("kind"))
        .map(proposal_kind_summary)
        .unwrap_or_else(|| "unknown".to_string());

    // Submit proposal — the contract returns the new proposal id as the
    // function return value (JSON-encoded u64). Use that directly instead of
    // `get_last_proposal_id - 1`, which races when RPC reads lag behind writes.
    let add_outcome = near_api::Contract(treasury_id.clone())
        .call_function("add_proposal", proposal)
        .transaction()
        .gas(NearGas::from_tgas(100))
        .with_signer(state.signer_id.clone(), state.signer.clone())
        .send_to(&state.network)
        .await
        .map_err(|e| {
            tracing::error!(
                treasury = %treasury_id,
                kind = %kind_summary,
                "add_proposal failed: {e}"
            );
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to submit proposal: {}", e),
            )
        })?;

    let add_success = add_outcome.into_result().map_err(|e| {
        tracing::error!(
            treasury = %treasury_id,
            kind = %kind_summary,
            "add_proposal on-chain execution failed: {e}"
        );
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Proposal submission failed: {}", e),
        )
    })?;

    let proposal_id: u64 = add_success.json().map_err(|e| {
        tracing::error!(
            treasury = %treasury_id,
            kind = %kind_summary,
            "failed to decode add_proposal return value as u64: {e}"
        );
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!(
                "Failed to parse proposal id from add_proposal return value: {}",
                e
            ),
        )
    })?;

    approve_existing_proposal(state, treasury_id, proposal_id).await
}

/// Vote to approve an existing proposal and wait for execution to finish.
#[tracing::instrument(level = "info", skip_all, fields(treasury_id = %treasury_id, proposal_id))]
async fn approve_existing_proposal(
    state: &Arc<AppState>,
    treasury_id: &AccountId,
    proposal_id: u64,
) -> Result<(u64, String), (StatusCode, String)> {
    let proposal_data: Value = Contract(treasury_id.clone())
        .call_function("get_proposal", json!({"id": proposal_id}))
        .read_only::<Value>()
        .fetch_from(&state.network)
        .await
        .map_err(|e| {
            tracing::error!(
                treasury = %treasury_id,
                proposal_id,
                "get_proposal failed before vote: {e}"
            );
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to fetch proposal #{}: {}", proposal_id, e),
            )
        })?
        .data;

    let kind = proposal_data["kind"].clone();
    let kind_summary = proposal_kind_summary(&kind);

    let vote_outcome = near_api::Contract(treasury_id.clone())
        .call_function(
            "act_proposal",
            json!({
                "id": proposal_id,
                "action": "VoteApprove",
                "proposal": kind,
            }),
        )
        .transaction()
        .max_gas()
        .deposit(NearToken::from_yoctonear(0))
        .with_signer(state.signer_id.clone(), state.signer.clone())
        .send_to(&state.network)
        .await
        .map_err(|e| {
            tracing::error!(
                treasury = %treasury_id,
                proposal_id,
                kind = %kind_summary,
                "act_proposal failed: {e}"
            );
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to vote on proposal #{}: {}", proposal_id, e),
            )
        })?;

    let vote_debug = format!("{:?}", vote_outcome);
    // `into_result()` only inspects the transaction's top-level status. A
    // FunctionCall proposal's cross-contract call runs in a separate receipt
    // whose failure (e.g. "Exceeded the prepaid gas") does not propagate to
    // that status, so check the receipts explicitly and surface any failure.
    if let Some(receipt_failure) =
        crate::handlers::relay::sponsor::receipt_failure_message(&vote_outcome)
    {
        tracing::error!(
            treasury = %treasury_id,
            proposal_id,
            kind = %kind_summary,
            "act_proposal landed but a receipt failed on-chain: {receipt_failure}"
        );
        return Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            format!(
                "Proposal #{} action failed: {}",
                proposal_id, receipt_failure
            ),
        ));
    }
    vote_outcome.into_result().map_err(|e| {
        tracing::error!(
            treasury = %treasury_id,
            proposal_id,
            kind = %kind_summary,
            "act_proposal on-chain execution failed: {e}"
        );
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Proposal #{} vote failed: {}", proposal_id, e),
        )
    })?;

    Ok((proposal_id, vote_debug))
}

/// Whether the on-chain policy reflects the user's config: all intended members
/// are present and the backend sponsor no longer controls the DAO.
async fn user_policy_applied(
    state: &Arc<AppState>,
    treasury_id: &AccountId,
    expected_members: &HashSet<String>,
) -> Result<bool, (StatusCode, String)> {
    if expected_members.is_empty() {
        return Ok(false);
    }
    let policy = fetch_dao_policy(state, treasury_id)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;
    let members = policy_group_members(&policy);
    let sponsor_removed = !members.contains(state.signer_id.as_str());
    Ok(sponsor_removed && expected_members.is_subset(&members))
}

/// Authenticate the DAO with the 1Click API using an MPC signature.
#[tracing::instrument(level = "debug", skip_all, fields(treasury_id = %treasury_id))]
async fn authenticate_with_1click(
    state: &Arc<AppState>,
    treasury_id: &AccountId,
    treasury_id_public_key: &String,
    auth_payload: &Value,
    signature: &str,
) -> Result<(), (StatusCode, String)> {
    let url = api_url_or_500(&state.env_vars.confidential_api_url, "v0/auth/authenticate")?;

    let body = json!({
        "signedData": {
            "standard": "nep413",
            "payload": auth_payload,
            "public_key": treasury_id_public_key,
            "signature": signature,
        }
    });

    let mut req = state
        .http_client
        .post(url)
        .header("content-type", "application/json");

    if let Some(api_key) = &state.env_vars.oneclick_api_key {
        req = req.header("x-api-key", api_key);
    }

    let response = req.json(&body).send().await.map_err(|e| {
        (
            StatusCode::BAD_GATEWAY,
            format!("1Click auth request failed: {}", e),
        )
    })?;

    let status = response.status();
    let resp_body: Value = response.json().await.unwrap_or_default();

    if !status.is_success() {
        let sanitized_body = sanitize_sensitive_json_value(&resp_body);
        return Err((
            StatusCode::BAD_GATEWAY,
            format!("1Click auth failed ({}): {:?}", status, sanitized_body),
        ));
    }

    // Store JWT tokens in monitored_accounts
    if let (Some(access_token), Some(refresh_token)) = (
        resp_body.get("accessToken").and_then(|v| v.as_str()),
        resp_body.get("refreshToken").and_then(|v| v.as_str()),
    ) {
        let expires_in = resp_body
            .get("expiresIn")
            .and_then(|v| v.as_i64())
            .unwrap_or(3600);
        let expires_at = chrono::Utc::now() + chrono::Duration::seconds(expires_in);

        let bundle = TokenBundle {
            access_token: access_token.to_string(),
            refresh_token: refresh_token.to_string(),
        };
        // A failed save must fail the auth step: the setup flow is resumable
        // and re-runs authentication, whereas reporting success here would
        // silently discard the just-issued credentials.
        state
            .confidential_credentials()
            .store_new(
                treasury_id.as_str(),
                CredentialScope::Dao,
                &bundle,
                expires_at,
            )
            .await
            .map_err(|e| {
                crate::error_event!(
                    crate::error_event::ErrorCode::ConfJwtPersistFailed,
                    treasury_id = %treasury_id,
                    error = %e
                );
                // Stale-generation fence rejection during a key rotation
                // rollout is transient — retryable on an up-to-date pod.
                let status = if e.is_retryable() {
                    StatusCode::SERVICE_UNAVAILABLE
                } else {
                    StatusCode::INTERNAL_SERVER_ERROR
                };
                (status, format!("Failed to persist confidential JWT: {}", e))
            })?;

        tracing::info!(
            "Stored confidential JWT for DAO {} (expires in {}s)",
            treasury_id,
            expires_in
        );
    } else {
        let sanitized_body = sanitize_sensitive_json_value(&resp_body);
        return Err((
            StatusCode::BAD_GATEWAY,
            format!("1Click auth response missing tokens: {:?}", sanitized_body),
        ));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use sqlx::PgPool;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::utils::test_utils::build_test_state;

    #[sqlx::test]
    async fn auth_response_without_tokens_is_an_error(pool: PgPool) {
        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v0/auth/authenticate"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .expect(1)
            .mount(&mock)
            .await;

        sqlx::query(
            "INSERT INTO monitored_accounts (account_id, is_confidential_account) VALUES ($1, TRUE)",
        )
        .bind("no-tokens.sputnik-dao.near")
        .execute(&pool)
        .await
        .unwrap();

        let mut state = build_test_state(pool.clone());
        state.env_vars.confidential_api_url = mock.uri();
        let state = Arc::new(state);
        let treasury_id: AccountId = "no-tokens.sputnik-dao.near".parse().unwrap();

        let err = authenticate_with_1click(
            &state,
            &treasury_id,
            &"ed25519:test".to_string(),
            &serde_json::json!({}),
            "ed25519:sig",
        )
        .await
        .expect_err("a 200 without tokens must not report success");
        assert_eq!(err.0, StatusCode::BAD_GATEWAY);
        assert!(err.1.contains("missing tokens"));

        let stored: Option<(Option<String>,)> = sqlx::query_as(
            "SELECT confidential_access_token FROM monitored_accounts WHERE account_id = $1",
        )
        .bind(treasury_id.as_str())
        .fetch_optional(&pool)
        .await
        .unwrap();
        assert_eq!(stored, Some((None,)));
    }
}
