use crate::constants::external_apis::FASTNEAR_ACCOUNT_API_BASE;
use crate::utils::url::api_url;
use crate::{
    handlers::user::{
        ft_lockups::{FtLockupPosition, fetch_ft_lockup_positions},
        lockup::{LockupBalance, derive_lockup_account_id, fetch_lockup_balance_of_account},
        staking::{StakingBalance, fetch_staking_balances, fetch_staking_balances_for_pools},
    },
    utils::{
        cache::{CacheKey, CacheTier},
        env::BalanceReadSource,
    },
};
use axum::{
    Json,
    extract::{Query, State},
    http::StatusCode,
};
use bigdecimal::{BigDecimal, ToPrimitive};
use near_api::{AccountId, Contract, NearToken, Tokens, types::json::U128};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use crate::{
    AppState,
    constants::{
        INTENTS_CONTRACT_ID, NEAR_DECIMALS, NEAR_ICON, REF_FINANCE_CONTRACT_ID,
        intents_chains::ChainIcons,
        intents_tokens::{find_token_by_symbol, find_unified_asset_id},
        near_ft_whitelist::{NEAR_FT_WHITELIST, is_whitelisted_near_ft},
    },
    handlers::intents::confidential::balances::fetch_confidential_balances,
    handlers::intents::confidential::gold::cursors::{
        is_balance_check_confirmed, is_balance_check_failed,
    },
    handlers::token::{TokenMetadata as TokenMetadataResponse, fetch_tokens_metadata_enriched},
    services::oneclick_asset_routing::is_one_click_routing_asset,
};

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct TokenBalanceResponse {
    pub account_id: String,
    pub token_id: String,
    pub balance: U128,
    pub locked_balance: Option<U128>,
    /// Chain total minus the storage lock and execution headroom: the most
    /// the account can send regardless of who owns it (NEAR only).
    pub releasable_balance: Option<U128>,
    pub decimals: u8,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub enum Balance {
    Standard { total: String, locked: String },
    Staked(StakingBalance),
    Vested(LockupBalance),
}

impl Balance {
    pub fn total_raw(&self) -> U128 {
        match self {
            Balance::Standard { total, .. } => total.parse::<u128>().unwrap_or(0).into(),
            Balance::Staked(staking) => staking
                .staked_balance
                .saturating_add(staking.unstaked_balance)
                .as_yoctonear()
                .into(),
            Balance::Vested(lockup) => lockup.total.as_yoctonear().into(),
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserAssetsQuery {
    pub account_id: AccountId,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct TokenMetadata {
    pub decimals: u8,
    pub symbol: String,
    pub name: String,
    pub icon: String,
}

impl TokenMetadata {
    pub fn near() -> Self {
        Self {
            decimals: NEAR_DECIMALS,
            symbol: "NEAR".to_string(),
            name: "NEAR".to_string(),
            icon: NEAR_ICON.to_string(),
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub enum TokenResidency {
    Near,
    Ft,
    Intents,
    Lockup,
    Staked,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct FtLockupSchedule {
    pub start_timestamp: Option<u64>,
    pub round_interval: Option<u64>,
    pub rounds_total: Option<u32>,
    pub rounds_completed: Option<u32>,
    pub total_amount: Option<String>,
    pub unlocked_amount: Option<String>,
    pub locked_amount: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct SimplifiedToken {
    pub id: String,
    pub contract_id: Option<String>,
    /// FT lockup instance contract ID (one token can have multiple lockup sessions).
    pub lockup_instance_id: Option<String>,
    /// NEAR lockup contract account for `Lockup` rows; the id of the
    /// `lockup:{account}` balance-history series.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lockup_account_id: Option<String>,
    /// Optional schedule metadata for FT lockup session rows.
    pub ft_lockup_schedule: Option<FtLockupSchedule>,
    pub residency: TokenResidency,
    pub network: String,
    pub chain_name: String,
    pub symbol: String,

    pub balance: Balance,
    pub decimals: u8,
    pub price: String,
    pub name: String,
    pub icon: Option<String>,
    pub chain_icons: Option<ChainIcons>,
}

impl SimplifiedToken {
    /// Native NEAR, NEP-141 or public intents balance that can be transferred
    /// right away (no lockup / staking / FT-lockup session rows).
    pub fn is_liquid_public(&self) -> bool {
        matches!(
            self.residency,
            TokenResidency::Near | TokenResidency::Ft | TokenResidency::Intents
        ) && self.lockup_instance_id.is_none()
    }
}

#[derive(Deserialize, Debug)]
pub struct FastNearToken {
    pub contract_id: String,
    #[serde(deserialize_with = "deserialize_u128_or_empty")]
    pub balance: U128,
}

fn deserialize_u128_or_empty<'de, D>(deserializer: D) -> Result<U128, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let s = String::deserialize(deserializer)?;
    Ok(U128(s.parse::<u128>().unwrap_or(0)))
}

#[derive(Deserialize, Debug)]
pub struct FastNearResponse {
    pub tokens: Option<Vec<FastNearToken>>,
}

fn canonical_token_id(token_id: &str) -> &str {
    token_id
        .strip_prefix("intents.near:")
        .unwrap_or(token_id)
        .strip_prefix("nep141:")
        .unwrap_or(token_id)
}

fn is_near_or_wrap_near(token_id: &str) -> bool {
    matches!(canonical_token_id(token_id), "near" | "wrap.near")
}

fn resolve_token_meta_and_unified_id<'a>(
    token_id: &str,
    metadata_map: &'a HashMap<String, TokenMetadataResponse>,
    near_token_meta: &'a TokenMetadataResponse,
) -> Option<(&'a TokenMetadataResponse, String)> {
    if is_near_or_wrap_near(token_id) {
        return Some((near_token_meta, "near".to_string()));
    }

    let token_meta = metadata_map.get(token_id)?;
    let unified_id = find_token_by_symbol(&token_meta.symbol)
        .map(|u| u.unified_asset_id)
        .unwrap_or_else(|| token_meta.symbol.to_lowercase());

    Some((token_meta, unified_id))
}

/// Fetch full account data from the FastNear API.
///
/// Queries `https://api.fastnear.com/v1/account/{account_id}/full` and returns
/// the parsed response. Shared by the assets endpoint and the monitor cycle's
/// FT token discovery.
pub async fn fetch_fastnear_account_full(
    http_client: &crate::observability::HttpClient,
    fastnear_api_key: &str,
    account_id: &str,
) -> Result<FastNearResponse, Box<dyn std::error::Error + Send + Sync>> {
    let response = http_client
        .get(api_url(
            FASTNEAR_ACCOUNT_API_BASE,
            &format!("v1/account/{account_id}/full"),
        )?)
        .header("Authorization", format!("Bearer {}", fastnear_api_key))
        .send()
        .await?
        .error_for_status()?;

    Ok(response.json().await?)
}

/// Fetches whitelisted token IDs from the Ref Finance contract via RPC
async fn fetch_whitelisted_tokens_from_rpc(
    state: &Arc<AppState>,
) -> Result<HashSet<String>, (StatusCode, String)> {
    let whitelisted_tokens = Contract(REF_FINANCE_CONTRACT_ID.into())
        .call_function("get_whitelisted_tokens", ())
        .read_only::<HashSet<String>>()
        .fetch_from(&state.network)
        .await
        .map_err(|e| {
            tracing::warn!("Error fetching whitelisted tokens from RPC: {}", e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to fetch whitelisted tokens".to_string(),
            )
        })?;

    Ok(whitelisted_tokens.data)
}

/// Fetches all Ref Finance tokens and filters them by whitelist
pub(crate) async fn fetch_whitelisted_tokens(
    state: &Arc<AppState>,
) -> Result<HashSet<String>, (StatusCode, String)> {
    let cache_key = "ref-whitelisted-tokens".to_string();
    let state_clone = state.clone();

    state
        .cache
        .cached(CacheTier::VeryLongTerm, cache_key, async move {
            fetch_whitelisted_tokens_from_rpc(&state_clone).await
        })
        .await
}

/// Fetches user balances from FastNear API
async fn fetch_user_balances(
    state: &Arc<AppState>,
    account: &AccountId,
) -> Result<FastNearResponse, (StatusCode, String)> {
    fetch_fastnear_account_full(
        &state.http_client,
        &state.env_vars.fastnear_api_key,
        account.as_ref(),
    )
    .await
    .map_err(|e| {
        tracing::warn!("Error fetching user balances: {}", e);
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to fetch user balances".to_string(),
        )
    })
}

/// Builds a map of token balances from FastNear response
fn build_balance_map(user_balances: &FastNearResponse) -> HashMap<String, U128> {
    let mut balance_map = HashMap::new();
    if let Some(tokens) = &user_balances.tokens {
        for token in tokens {
            balance_map.insert(token.contract_id.to_lowercase(), token.balance.clone());
        }
    }
    balance_map
}

#[derive(Deserialize, Debug)]
struct IntentsToken {
    token_id: String,
}

/// Fetches tokens owned by an account from intents.near
async fn fetch_intents_owned_tokens(
    state: &Arc<AppState>,
    account_id: &AccountId,
) -> Result<Vec<String>, (StatusCode, String)> {
    let owned_tokens = Contract(INTENTS_CONTRACT_ID.into())
        .call_function(
            "mt_tokens_for_owner",
            serde_json::json!({
                "account_id": account_id
            }),
        )
        .read_only::<Vec<IntentsToken>>()
        .fetch_from(&state.network)
        .await
        .map_err(|e| {
            tracing::warn!("Error fetching owned tokens from intents.near: {}", e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to fetch owned tokens from intents.near".to_string(),
            )
        })?;

    Ok(owned_tokens.data.into_iter().map(|t| t.token_id).collect())
}

/// Fetches balances for multiple tokens from intents.near
#[tracing::instrument(level = "debug", skip_all, fields(account_id = %account_id, tokens = token_ids.len()))]
async fn fetch_intents_balances(
    state: &Arc<AppState>,
    account_id: &AccountId,
    token_ids: &[String],
) -> Result<Vec<String>, (StatusCode, String)> {
    if token_ids.is_empty() {
        return Ok(Vec::new());
    }

    let balances = Contract(INTENTS_CONTRACT_ID.into())
        .call_function(
            "mt_batch_balance_of",
            serde_json::json!({
                "account_id": account_id,
                "token_ids": token_ids
            }),
        )
        .read_only::<Vec<String>>()
        .fetch_from(&state.network)
        .await
        .map_err(|e| {
            tracing::warn!("Error fetching balances from intents.near: {}", e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to fetch balances from intents.near".to_string(),
            )
        })?;

    Ok(balances.data)
}

fn build_intents_tokens(
    tokens_with_balances: Vec<(String, String)>,
    metadata_map: &HashMap<String, TokenMetadataResponse>,
) -> Vec<(SimplifiedToken, U128)> {
    tokens_with_balances
        .into_iter()
        .filter_map(|(token_id, balance)| {
            let metadata = if token_id == "nep141:wrap.near" {
                metadata_map.get("near")
            } else {
                metadata_map.get(&format!("intents.near:{}", token_id))
            }?;
            let balance_raw: U128 = balance.parse::<u128>().unwrap_or(0).into();

            let unified_id = find_unified_asset_id(&token_id)
                .map(|s| s.to_string())
                .unwrap_or_else(|| metadata.symbol.to_lowercase());
            Some((
                SimplifiedToken {
                    id: unified_id,
                    contract_id: Some(token_id),
                    lockup_instance_id: None,
                    lockup_account_id: None,
                    ft_lockup_schedule: None,
                    decimals: metadata.decimals,
                    balance: Balance::Standard {
                        total: balance_raw.0.to_string(),
                        locked: "0".to_string(),
                    },
                    price: metadata
                        .price
                        .map(|p| p.to_string())
                        .unwrap_or_else(|| "0".to_string()),
                    symbol: metadata.symbol.clone(),
                    name: metadata.name.clone(),
                    icon: metadata.icon.clone(),
                    network: metadata.network.clone().unwrap_or_default(),
                    residency: TokenResidency::Intents,
                    chain_icons: metadata.chain_icons.clone(),
                    chain_name: metadata.chain_name.clone().unwrap_or(metadata.name.clone()),
                },
                balance_raw,
            ))
        })
        .collect()
}

pub const MIN_NEAR_DISPLAY_BALANCE: NearToken = NearToken::from_millinear(1);

/// Confidential intents balances from the unified ledger's per-asset head
/// balances — the values verified against the 1Click balances API at
/// projection time — converted back to raw base units. Returns `None` in
/// live mode or when the DAO has no ledger rows yet, so the caller reads 1Click.
async fn load_confidential_ledger_balances(
    pool: &PgPool,
    account: &AccountId,
    source: BalanceReadSource,
) -> Result<Option<Vec<(String, String)>>, (StatusCode, String)> {
    use bigdecimal::Zero;

    use crate::constants::intents_tokens::decimals_for_held_defuse_asset;
    use crate::handlers::public_history::confidential_list;
    use crate::handlers::public_history::silver::models::decimal_denominator;

    if source == BalanceReadSource::Live {
        return Ok(None);
    }
    // A failed ledger-vs-1Click check means the heads are wrong until the
    // projection reconciles; serve live rather than a balance we know is off.
    if is_balance_check_failed(pool, account.as_str())
        .await
        .map_err(|error| (StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))?
    {
        return Ok(None);
    }

    let ledger =
        confidential_list::load_prior_balances(pool, account.as_str(), chrono::Utc::now(), None)
            .await
            .map_err(|error| (StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))?;
    if ledger.is_empty() {
        return Ok(None);
    }

    let mut balances = Vec::with_capacity(ledger.len());
    for (asset, balance) in ledger {
        if balance.sign() == bigdecimal::num_bigint::Sign::Minus || balance.is_zero() {
            continue;
        }
        // Catalog ids, plus ids in `retired-tokens.json`. An id in neither
        // has no decimals, so the decimal ledger amount cannot be shown raw.
        let Some(decimals) = decimals_for_held_defuse_asset(&asset) else {
            tracing::warn!(
                "{} unknown defuse asset {} in ledger, skipping",
                account,
                asset
            );
            continue;
        };
        let scale = decimal_denominator(i32::from(decimals));
        let raw = (&balance * &scale).with_scale(0);
        balances.push((asset, raw.to_string()));
    }
    Ok(Some(balances))
}

/// Raw balance inputs shared by live and ledger sources, before the common
/// asset response is enriched with metadata and prices.
#[derive(Default)]
struct AssetBalanceInputs {
    ft_balances: Vec<(String, U128)>,
    intents_balances: Vec<(String, String)>,
    near_balance: Option<TokenBalanceResponse>,
    staking_balance: Option<StakingBalance>,
    lockup_balance: Option<LockupBalance>,
    ft_lockup_positions: Vec<FtLockupPosition>,
}

/// Ledger head balances partitioned by their canonical asset keys:
/// `near`, `staking:<pool>`,
/// `intents.near:<token>` / bare `nep245:` for intents, anything else FT.
struct PublicLedgerHeads {
    near: Option<BigDecimal>,
    staking_pool_ids: Vec<String>,
    intents: Vec<(String, BigDecimal)>,
    ft: Vec<(String, BigDecimal)>,
}

impl PublicLedgerHeads {
    fn partition(ledger: HashMap<String, BigDecimal>) -> Self {
        let mut heads = Self {
            near: None,
            staking_pool_ids: Vec::new(),
            intents: Vec::new(),
            ft: Vec::new(),
        };
        for (asset, value) in ledger {
            // Ledger totals cannot tell us the current staking/withdrawal state.
            // Keep discovered pools even when their recorded total is zero or stale.
            if let Some(pool_id) = asset.strip_prefix("staking:") {
                heads.staking_pool_ids.push(pool_id.to_string());
                continue;
            }
            // Yocto-scale negatives are ledger drift, not holdings.
            if value.sign() == bigdecimal::num_bigint::Sign::Minus {
                continue;
            }
            if asset == "near" {
                heads.near = Some(value);
            } else if let Some(token_id) = asset.strip_prefix("intents.near:") {
                heads.intents.push((token_id.to_string(), value));
            } else if asset.starts_with("nep245:") {
                heads.intents.push((asset, value));
            } else {
                heads.ft.push((asset, value));
            }
        }
        heads
    }

    /// Token ids whose metadata is needed for raw-unit conversion.
    fn metadata_ids(&self) -> Vec<String> {
        self.ft
            .iter()
            .map(|(contract_id, _)| contract_id.clone())
            .chain(
                self.intents
                    .iter()
                    .map(|(token_id, _)| format!("intents.near:{token_id}")),
            )
            .collect()
    }

    fn into_inputs(
        self,
        account: &AccountId,
        metadata_map: &HashMap<String, TokenMetadataResponse>,
        staking_balance: Option<StakingBalance>,
        chain_near: (u128, u128),
    ) -> AssetBalanceInputs {
        use crate::handlers::public_history::silver::models::decimal_denominator;

        let to_raw = |value: &BigDecimal, decimals: u8| -> Option<u128> {
            (value * decimal_denominator(i32::from(decimals)))
                .with_scale(0)
                .to_u128()
                .filter(|raw| *raw > 0)
        };

        let mut ft_balances = Vec::with_capacity(self.ft.len());
        for (contract_id, value) in self.ft {
            let Some(metadata) = metadata_map.get(&contract_id) else {
                tracing::warn!("{account} no metadata for ledger asset {contract_id}, skipping");
                continue;
            };
            let Some(raw) = to_raw(&value, metadata.decimals) else {
                continue;
            };
            ft_balances.push((contract_id, U128::from(raw)));
        }

        let mut intents_balances = Vec::with_capacity(self.intents.len());
        for (token_id, value) in self.intents {
            let decimals = if is_near_or_wrap_near(&token_id) {
                NEAR_DECIMALS
            } else if let Some(metadata) = metadata_map.get(&format!("intents.near:{token_id}")) {
                metadata.decimals
            } else {
                tracing::warn!("{account} no metadata for ledger asset {token_id}, skipping");
                continue;
            };
            let Some(raw) = to_raw(&value, decimals) else {
                continue;
            };
            intents_balances.push((token_id, raw.to_string()));
        }

        // The ledger head is capped at what the chain can actually release
        // (storage lock + vote headroom), see `ledger_near_spendable`.
        let (chain_total, storage_locked) = chain_near;
        let releasable = releasable_near_balance(chain_total, storage_locked);
        let near_balance = self.near.and_then(|value| {
            let raw = ledger_near_spendable(to_raw(&value, NEAR_DECIMALS)?, releasable);
            if raw == 0 {
                return None;
            }
            Some(TokenBalanceResponse {
                account_id: account.to_string(),
                token_id: "near".to_string(),
                balance: raw.into(),
                locked_balance: Some(storage_locked.into()),
                releasable_balance: Some(releasable.into()),
                decimals: NEAR_DECIMALS,
            })
        });

        AssetBalanceInputs {
            ft_balances,
            intents_balances,
            near_balance,
            staking_balance,
            ..AssetBalanceInputs::default()
        }
    }
}

/// Backup path for FastNear history-API outages (`BALANCE_READ_SOURCE=ledger`):
/// NEAR/FT/intents balances and staking pool discovery from ledger heads.
/// Staking balances and withdrawal availability are always read through RPC.
/// Returns `None` in live mode, or for treasuries whose ledger was never
/// verified or has no rows yet. The caller then uses live balances.
async fn load_public_ledger_heads(
    pool: &PgPool,
    account: &AccountId,
    source: BalanceReadSource,
) -> Result<Option<PublicLedgerHeads>, (StatusCode, String)> {
    use crate::handlers::public_history::charts::repository::load_chart_readiness;
    use crate::handlers::public_history::public_list;

    if source == BalanceReadSource::Live {
        return Ok(None);
    }

    let readiness = load_chart_readiness(pool, account.as_str())
        .await
        .map_err(|error| (StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))?;
    if !readiness.verification_passed {
        return Ok(None);
    }

    let ledger = public_list::load_prior_balances(pool, account.as_str(), chrono::Utc::now(), None)
        .await
        .map_err(|error| (StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))?;
    if ledger.is_empty() {
        return Ok(None);
    }

    Ok(Some(PublicLedgerHeads::partition(ledger)))
}

async fn load_public_ledger_inputs(
    state: &Arc<AppState>,
    account: &AccountId,
) -> Result<Option<AssetBalanceInputs>, (StatusCode, String)> {
    let Some(heads) =
        load_public_ledger_heads(&state.db_pool, account, state.env_vars.balance_read_source)
            .await?
    else {
        return Ok(None);
    };

    let metadata_ids = heads.metadata_ids();
    // Catalog first (Ref / tokens.json / chaindefuser). Native NEAR FTs that
    // are only on `NEAR_FT_WHITELIST` have no catalog row, so the live assets
    // path already opts those ids into NearBlocks. Do the same here or
    // `into_inputs` drops them as "no metadata".
    let (custom_ids, catalog_ids) = partition_ledger_metadata_ids(metadata_ids);
    let mut metadata_map = if catalog_ids.is_empty() {
        HashMap::new()
    } else {
        fetch_tokens_metadata_enriched(state, &catalog_ids, false).await
    };
    if !custom_ids.is_empty() {
        metadata_map.extend(fetch_tokens_metadata_enriched(state, &custom_ids, true).await);
    }
    let (staking_balance, chain_near) = tokio::try_join!(
        fetch_staking_balances_for_pools(&state.network, account, &heads.staking_pool_ids),
        fetch_chain_near_balance(state, account)
    )?;
    Ok(Some(heads.into_inputs(
        account,
        &metadata_map,
        staking_balance,
        chain_near,
    )))
}

/// Whitelist FTs go to the NearBlocks-enabled fetch; everything else stays on
/// the catalog path (`allow_nearblocks = false`).
fn partition_ledger_metadata_ids(metadata_ids: Vec<String>) -> (Vec<String>, Vec<String>) {
    metadata_ids
        .into_iter()
        .partition(|id| is_whitelisted_near_ft(id))
}

/// Storage the DAO still has to grow between a payment proposal and its
/// execution: each finalizing vote appends ~85 bytes (measured on mainnet), and
/// the lock check runs after the transfer is debited. 0.01 NEAR covers ~11
/// votes, so a MAX payment approved by a full council still clears the lock.
pub const NEAR_EXECUTION_HEADROOM: NearToken = NearToken::from_millinear(10);

/// The most NEAR a payment can move: chain total minus the storage lock, less
/// the headroom the approving votes will consume.
pub fn releasable_near_balance(total: u128, storage_locked: u128) -> u128 {
    total.saturating_sub(storage_locked.saturating_add(NEAR_EXECUTION_HEADROOM.as_yoctonear()))
}

/// Fetch NEAR balance for an account
/// User-owned spendable NEAR: chain total minus whichever is larger of the
/// storage lock (plus execution headroom) and the sponsor-fronted NEAR
/// (`monitored_accounts.paid_near`), floored to zero below the display minimum.
pub fn spendable_near_balance(total: u128, storage_locked: u128, paid_near: u128) -> u128 {
    let available_raw = total
        .saturating_sub(paid_near)
        .min(releasable_near_balance(total, storage_locked));
    if available_raw < MIN_NEAR_DISPLAY_BALANCE.as_yoctonear() {
        0
    } else {
        available_raw
    }
}

/// Sponsor-fronted NEAR booked for the account (creation deposit + relay
/// fronts). `None` when the account is not monitored.
pub async fn load_paid_near(
    pool: &PgPool,
    account_id: &AccountId,
) -> Result<Option<u128>, sqlx::Error> {
    let paid_near = sqlx::query_scalar::<_, BigDecimal>(
        "SELECT paid_near FROM monitored_accounts WHERE account_id = $1",
    )
    .bind(account_id.as_str())
    .fetch_optional(pool)
    .await?;
    Ok(paid_near.and_then(|v| v.to_u128()))
}

async fn fetch_chain_near_balance(
    state: &Arc<AppState>,
    account_id: &AccountId,
) -> Result<(u128, u128), (StatusCode, String)> {
    let balance = Tokens::account(account_id.clone())
        .near_balance()
        .fetch_from(&state.network)
        .await
        .map_err(|e| {
            tracing::warn!("Error fetching NEAR balance for {}: {}", account_id, e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to fetch NEAR balance: {}", e),
            )
        })?;
    Ok((
        balance.total.as_yoctonear(),
        balance.storage_locked.as_yoctonear(),
    ))
}

fn near_balance_response(
    account_id: &AccountId,
    total: u128,
    storage_locked: u128,
    paid_near: u128,
) -> TokenBalanceResponse {
    TokenBalanceResponse {
        account_id: account_id.to_string(),
        token_id: "near".to_string(),
        balance: spendable_near_balance(total, storage_locked, paid_near).into(),
        locked_balance: Some(storage_locked.into()),
        releasable_balance: Some(releasable_near_balance(total, storage_locked).into()),
        decimals: 24,
    }
}

/// Ledger-served NEAR capped at what the chain can release. Imported DAOs
/// hold their contract binary and pre-Trezu proposal history in storage the
/// sponsor never paid for; the ledger correctly counts that NEAR as
/// user-owned, but a transfer of it fails with `LackBalanceForState`. The cap
/// applies only here at read time, so for such DAOs the dashboard sits below
/// the chart's latest point by the lock — accepted.
pub fn ledger_near_spendable(ledger_raw: u128, releasable: u128) -> u128 {
    let capped = ledger_raw.min(releasable);
    if capped < MIN_NEAR_DISPLAY_BALANCE.as_yoctonear() {
        0
    } else {
        capped
    }
}

/// Sponsor-adjusted NEAR balance. A missing or unreadable `paid_near` is
/// treated as zero (lenient — the `/api/user/assets` path).
pub async fn fetch_near_balance(
    state: &Arc<AppState>,
    account_id: &AccountId,
) -> Result<TokenBalanceResponse, (StatusCode, String)> {
    let (balance_result, paid_near_result) = tokio::join!(
        fetch_chain_near_balance(state, account_id),
        load_paid_near(&state.db_pool, account_id)
    );
    let (total, storage_locked) = balance_result?;
    let paid_near = paid_near_result.ok().flatten().unwrap_or(0);
    Ok(near_balance_response(
        account_id,
        total,
        storage_locked,
        paid_near,
    ))
}

/// Sponsor-adjusted NEAR balance with the caller-supplied `paid_near`
/// (fail-closed path: the caller has already loaded the accounting).
pub async fn fetch_near_balance_with_paid_near(
    state: &Arc<AppState>,
    account_id: &AccountId,
    paid_near: u128,
) -> Result<TokenBalanceResponse, (StatusCode, String)> {
    let (total, storage_locked) = fetch_chain_near_balance(state, account_id).await?;
    Ok(near_balance_response(
        account_id,
        total,
        storage_locked,
        paid_near,
    ))
}

/// Which balances `compute_user_assets` reads for an account.
#[derive(Clone, Copy, Debug)]
pub enum AssetsScope {
    /// Confidential (1Click) balances only.
    Confidential,
    /// Public treasury view: on-chain FT/NEAR, public intents, lockups,
    /// staking, FT lockups; the balance source follows `BALANCE_READ_SOURCE`.
    Public,
    /// Live, liquid public balances only (NEAR, NEP-141, public intents) with
    /// caller-loaded sponsor accounting — no lockup/staking reads and no
    /// ledger override, so an accidental deposit is never masked by stale
    /// ledger heads.
    PublicLiquidLive { paid_near: u128 },
}

impl AssetsScope {
    fn is_confidential(self) -> bool {
        matches!(self, Self::Confidential)
    }

    fn liquid_only(self) -> bool {
        matches!(self, Self::PublicLiquidLive { .. })
    }
}

/// A chain-delivery credit (`1cs_v1:`) is not a settled asset until a balance
/// check has agreed with 1Click. The quote destination and the id 1Click
/// reports can differ, so the ledger id must not paint a chain that the
/// check will then replace.
fn ledger_has_unconfirmed_chain_delivery(balances: &[(String, String)]) -> bool {
    balances
        .iter()
        .any(|(asset, _)| is_one_click_routing_asset(asset))
}

fn without_chain_delivery(balances: Vec<(String, String)>) -> Vec<(String, String)> {
    balances
        .into_iter()
        .filter(|(asset, _)| !is_one_click_routing_asset(asset))
        .collect()
}

/// Ledger balances for the assets page.
///
/// A confirmed ledger is returned as stored. While chain-delivery credits are
/// still unchecked, the page uses 1Click's token ids. If that read fails, those
/// credits stay off the settled list; recent activity still shows the deposit.
async fn confidential_balances_for_assets(
    state: &Arc<AppState>,
    account: &AccountId,
    balances: Vec<(String, String)>,
) -> Result<Vec<(String, String)>, (StatusCode, String)> {
    if !ledger_has_unconfirmed_chain_delivery(&balances) {
        return Ok(balances);
    }
    let confirmed = is_balance_check_confirmed(&state.db_pool, account.as_str())
        .await
        .map_err(|error| (StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))?;
    if confirmed {
        return Ok(balances);
    }
    match fetch_confidential_balances(state, account).await {
        Ok(fetch) => Ok(fetch.balances),
        Err((status, message)) => {
            tracing::warn!(
                "unconfirmed chain-delivery balances for {} stay off the asset list ({}): {}",
                account,
                status,
                message
            );
            Ok(without_chain_delivery(balances))
        }
    }
}

/// Load one set of balances, including any fallback, before building assets.
async fn load_asset_balances(
    state: &Arc<AppState>,
    account: &AccountId,
    scope: AssetsScope,
) -> Result<AssetBalanceInputs, (StatusCode, String)> {
    if scope.is_confidential() {
        let ledger_balances = load_confidential_ledger_balances(
            &state.db_pool,
            account,
            state.env_vars.confidential_balance_read_source,
        )
        .await?;
        let intents_balances = match ledger_balances {
            Some(balances) => confidential_balances_for_assets(state, account, balances).await?,
            None => fetch_confidential_balances(state, account).await?.balances,
        };
        return Ok(AssetBalanceInputs {
            intents_balances,
            ..AssetBalanceInputs::default()
        });
    }

    let inputs = if matches!(scope, AssetsScope::Public)
        && let Some(mut inputs) = load_public_ledger_inputs(state, account).await?
    {
        // Lockups aren't ledger-tracked; retain their RPC reads.
        let (lockup, ft_lockups) = tokio::try_join!(
            fetch_lockup_balance_of_account(state, account),
            fetch_ft_lockup_positions(state, account)
        )?;
        inputs.lockup_balance = lockup;
        inputs.ft_lockup_positions = ft_lockups;
        inputs
    } else {
        load_live_public_balances(state, account, scope).await?
    };

    // A lockup that appeared after history discovery settled `absent`
    // would otherwise stay out of the chart until the daily recheck.
    if inputs.lockup_balance.is_some()
        && let Err(error) =
            crate::handlers::public_history::observations::lockup::nudge_discovery_if_absent(
                &state.db_pool,
                account.as_str(),
            )
            .await
    {
        tracing::warn!(account_id = %account, %error, "lockup discovery nudge failed");
    }

    Ok(inputs)
}

async fn load_live_public_balances(
    state: &Arc<AppState>,
    account: &AccountId,
    scope: AssetsScope,
) -> Result<AssetBalanceInputs, (StatusCode, String)> {
    let ref_data_future = async {
        let tokens_future = fetch_whitelisted_tokens(state);
        let balances_future = fetch_user_balances(state, account);
        let near_balance = async {
            match scope {
                AssetsScope::PublicLiquidLive { paid_near } => {
                    fetch_near_balance_with_paid_near(state, account, paid_near).await
                }
                _ => fetch_near_balance(state, account).await,
            }
        };
        let lockup_balance = async {
            if scope.liquid_only() {
                Ok(None)
            } else {
                fetch_lockup_balance_of_account(state, account).await
            }
        };
        let staking_balance = async {
            if scope.liquid_only() {
                Ok(None)
            } else {
                fetch_staking_balances(state, account).await
            }
        };
        let ft_lockup_positions_future = async {
            if scope.liquid_only() {
                Ok(Vec::new())
            } else {
                fetch_ft_lockup_positions(state, account).await
            }
        };

        let (
            whitelist_set,
            user_balances,
            near_balance,
            lockup_balance,
            staking_balance,
            ft_lockup_positions,
        ) = tokio::try_join!(
            tokens_future,
            balances_future,
            near_balance,
            lockup_balance,
            staking_balance,
            ft_lockup_positions_future
        )?;

        Ok::<_, (StatusCode, String)>((
            whitelist_set,
            user_balances,
            near_balance,
            lockup_balance,
            staking_balance,
            ft_lockup_positions,
        ))
    };

    let intents_data_future = async {
        let owned_token_ids = fetch_intents_owned_tokens(state, account).await?;
        if owned_token_ids.is_empty() {
            return Ok::<_, (StatusCode, String)>(Vec::new());
        }

        let balances = fetch_intents_balances(state, account, &owned_token_ids).await?;

        let tokens_with_balances: Vec<(String, String)> = owned_token_ids
            .into_iter()
            .zip(balances)
            .filter(|(_, balance)| balance.parse::<u128>().unwrap_or(0) > 0)
            .collect();

        Ok(tokens_with_balances)
    };

    let (ref_data_result, intents_data_result) = tokio::join!(ref_data_future, intents_data_future);

    let (whitelist_set, user_balances, near_bal, lockup_bal, staking_bal, ft_lockup_pos) =
        ref_data_result?;

    let intents_balances = intents_data_result.unwrap_or_else(|e| {
        tracing::warn!("Failed to fetch intents tokens: {:?}", e);
        Vec::new()
    });

    let balance_map = build_balance_map(&user_balances);
    let ref_token_ids: HashSet<String> = whitelist_set.iter().cloned().collect();

    let mut ref_tokens_with_balances: Vec<(String, U128)> = whitelist_set
        .into_iter()
        .filter_map(|token_id| {
            let balance = balance_map
                .get(&token_id)
                .cloned()
                .unwrap_or_else(|| U128::from(0));
            if balance != U128::from(0) {
                Some((token_id, balance))
            } else {
                None
            }
        })
        .collect();

    // Add custom-whitelisted NEAR FT tokens that have balance but aren't in Ref
    for &contract_id in NEAR_FT_WHITELIST {
        if ref_token_ids.contains(contract_id) {
            continue;
        }
        if let Some(balance) = balance_map.get(contract_id)
            && *balance != U128::from(0)
        {
            ref_tokens_with_balances.push((contract_id.to_string(), balance.clone()));
        }
    }

    Ok(AssetBalanceInputs {
        ft_balances: ref_tokens_with_balances,
        intents_balances,
        near_balance: Some(near_bal),
        lockup_balance: lockup_bal,
        staking_balance: staking_bal,
        ft_lockup_positions: ft_lockup_pos,
    })
}

#[tracing::instrument(level = "info", skip_all, fields(account_id = %account))]
pub async fn compute_user_assets(
    state: &Arc<AppState>,
    account: &AccountId,
    scope: AssetsScope,
) -> Result<Vec<SimplifiedToken>, (StatusCode, String)> {
    let AssetBalanceInputs {
        ft_balances: ref_tokens_with_balances,
        intents_balances,
        near_balance,
        lockup_balance,
        staking_balance,
        ft_lockup_positions,
    } = load_asset_balances(state, account, scope).await?;

    // ── Fetch metadata (shared path) ────────────────────────────────────

    // Ref whitelist tokens + intents + lockup + NEAR (no NearBlocks)
    let mut ref_token_ids: Vec<String> = ref_tokens_with_balances
        .iter()
        .filter(|(id, _)| !is_whitelisted_near_ft(id))
        .map(|(id, _)| id.clone())
        .collect();
    ref_token_ids.extend(
        intents_balances
            .iter()
            .map(|(id, _)| format!("intents.near:{}", id)),
    );
    ref_token_ids.extend(
        ft_lockup_positions
            .iter()
            .map(|p| p.token_account_id.clone()),
    );
    ref_token_ids.push("near".to_string());

    // Custom whitelist tokens (with NearBlocks fallback)
    let custom_token_ids: Vec<String> = ref_tokens_with_balances
        .iter()
        .filter(|(id, _)| is_whitelisted_near_ft(id))
        .map(|(id, _)| id.clone())
        .collect();

    let mut metadata_map = if !ref_token_ids.is_empty() {
        fetch_tokens_metadata_enriched(state, &ref_token_ids, false).await
    } else {
        HashMap::new()
    };

    if !custom_token_ids.is_empty() {
        let custom_meta = fetch_tokens_metadata_enriched(state, &custom_token_ids, true).await;
        metadata_map.extend(custom_meta);
    }

    // ── Build SimplifiedToken list ──────────────────────────────────────

    let near_token_meta = metadata_map.get("near").cloned().unwrap_or_else(|| {
        tracing::warn!("user assets: wrap.near metadata not found, using fallback");
        TokenMetadataResponse::create_near_metadata(None, None)
    });

    // FT tokens from Ref whitelist + custom whitelist (non-confidential only)
    let mut all_simplified_tokens: Vec<(SimplifiedToken, U128)> = ref_tokens_with_balances
        .into_iter()
        .filter_map(|(token_id, balance)| {
            let (token_meta, unified_id) =
                resolve_token_meta_and_unified_id(&token_id, &metadata_map, &near_token_meta)?;

            let price = token_meta.price.unwrap_or(0.0).to_string();

            Some((
                SimplifiedToken {
                    id: unified_id,
                    contract_id: Some(token_id),
                    lockup_instance_id: None,
                    lockup_account_id: None,
                    ft_lockup_schedule: None,
                    decimals: token_meta.decimals,
                    balance: Balance::Standard {
                        total: balance.0.to_string(),
                        locked: "0".to_string(),
                    },
                    price,
                    symbol: token_meta.symbol.clone(),
                    name: token_meta.name.clone(),
                    icon: token_meta.icon.clone(),
                    network: "near".to_string(),
                    residency: TokenResidency::Ft,
                    chain_icons: token_meta.chain_icons.clone(),
                    chain_name: token_meta
                        .chain_name
                        .clone()
                        .unwrap_or_else(|| "Near Protocol".to_string()),
                },
                balance.clone(),
            ))
        })
        .collect();

    // Intents tokens (both confidential and regular)
    all_simplified_tokens.extend(build_intents_tokens(intents_balances, &metadata_map));

    // Add FT lockup balances as standard token balances with a locked portion.
    // Note: the same FT token contract can be deposited in multiple lockup sessions
    // (different ft-lockup instances), so we keep each session as its own row.
    // total   = deposited - claimed
    // locked  = unreleased = deposited - claimed - unclaimed
    // available = total - locked = unclaimed
    for position in ft_lockup_positions {
        let Some((token_meta, unified_id)) = resolve_token_meta_and_unified_id(
            &position.token_account_id,
            &metadata_map,
            &near_token_meta,
        ) else {
            continue;
        };

        let total_raw = position
            .deposited_amount
            .saturating_sub(position.claimed_amount);
        if total_raw == 0 {
            continue;
        }

        let locked_raw = position
            .deposited_amount
            .saturating_sub(position.claimed_amount)
            .saturating_sub(position.unclaimed_amount);

        let rounds_total = position.session_num.unwrap_or(0);
        let rounds_completed = position.last_claim_session.unwrap_or(0).min(rounds_total);

        // Display metrics for FT lockup details:
        // show cumulative unlocked for the active schedule, including already-claimed rounds.
        let (display_total_raw, display_unlocked_raw, display_locked_raw) =
            if let Some(release_per_session) = position.release_per_session {
                if rounds_total > 0 {
                    let round_total_raw = release_per_session.saturating_mul(rounds_total as u128);
                    let claimed_by_rounds_raw =
                        release_per_session.saturating_mul(rounds_completed as u128);
                    let unlocked_cumulative_raw =
                        claimed_by_rounds_raw.saturating_add(position.unclaimed_amount);
                    let unlocked_clamped_raw = unlocked_cumulative_raw.min(round_total_raw);
                    let locked_round_raw = round_total_raw.saturating_sub(unlocked_clamped_raw);
                    (round_total_raw, unlocked_clamped_raw, locked_round_raw)
                } else {
                    (total_raw, position.unclaimed_amount, locked_raw)
                }
            } else {
                (total_raw, position.unclaimed_amount, locked_raw)
            };

        all_simplified_tokens.push((
            SimplifiedToken {
                id: unified_id,
                contract_id: Some(position.token_account_id),
                lockup_instance_id: Some(position.instance_id),
                lockup_account_id: None,
                ft_lockup_schedule: Some(FtLockupSchedule {
                    start_timestamp: position.start_timestamp,
                    round_interval: position.session_interval,
                    rounds_total: Some(rounds_total),
                    rounds_completed: Some(rounds_completed),
                    total_amount: Some(display_total_raw.to_string()),
                    unlocked_amount: Some(display_unlocked_raw.to_string()),
                    locked_amount: Some(display_locked_raw.to_string()),
                }),
                decimals: token_meta.decimals,
                balance: Balance::Standard {
                    total: total_raw.to_string(),
                    locked: locked_raw.to_string(),
                },
                price: token_meta.price.unwrap_or(0.0).to_string(),
                symbol: token_meta.symbol.clone(),
                name: token_meta.name.clone(),
                icon: token_meta.icon.clone(),
                network: token_meta.network.clone().unwrap_or_default(),
                residency: TokenResidency::Ft,
                chain_icons: token_meta.chain_icons.clone(),
                chain_name: token_meta
                    .chain_name
                    .clone()
                    .unwrap_or_else(|| "Near Protocol".to_string()),
            },
            total_raw.into(),
        ));
    }

    // NEAR-native balances (non-confidential only)
    if let Some(lockup) = lockup_balance {
        let total = lockup.total.as_yoctonear().into();
        all_simplified_tokens.push((
            SimplifiedToken {
                id: "near".to_string(),
                contract_id: None,
                lockup_instance_id: None,
                lockup_account_id: Some(derive_lockup_account_id(account).to_string()),
                ft_lockup_schedule: None,
                decimals: near_token_meta.decimals,
                balance: Balance::Vested(lockup),
                price: near_token_meta.price.unwrap_or(0.0).to_string(),
                symbol: near_token_meta.symbol.clone(),
                name: near_token_meta.name.clone(),
                icon: near_token_meta.icon.clone(),
                network: near_token_meta.network.clone().unwrap_or_default(),
                residency: TokenResidency::Lockup,
                chain_name: near_token_meta
                    .chain_name
                    .clone()
                    .unwrap_or(near_token_meta.name.clone()),
                chain_icons: near_token_meta.chain_icons.clone(),
            },
            total,
        ));
    }

    if let Some(staking) = staking_balance {
        let total: U128 = staking
            .staked_balance
            .saturating_add(staking.unstaked_balance)
            .as_yoctonear()
            .into();
        all_simplified_tokens.push((
            SimplifiedToken {
                id: "near".to_string(),
                contract_id: None,
                lockup_instance_id: None,
                lockup_account_id: None,
                ft_lockup_schedule: None,
                decimals: near_token_meta.decimals,
                balance: Balance::Staked(staking),
                price: near_token_meta.price.unwrap_or(0.0).to_string(),
                symbol: near_token_meta.symbol.clone(),
                name: near_token_meta.name.clone(),
                icon: near_token_meta.icon.clone(),
                network: near_token_meta.network.clone().unwrap_or_default(),
                residency: TokenResidency::Staked,
                chain_name: near_token_meta
                    .chain_name
                    .clone()
                    .unwrap_or(near_token_meta.name.clone()),
                chain_icons: near_token_meta.chain_icons.clone(),
            },
            total,
        ));
    }

    if let Some(near_bal) = near_balance {
        all_simplified_tokens.push((
            SimplifiedToken {
                id: "near".to_string(),
                contract_id: None,
                lockup_instance_id: None,
                lockup_account_id: None,
                ft_lockup_schedule: None,
                decimals: near_token_meta.decimals,
                balance: Balance::Standard {
                    total: near_bal.balance.0.to_string(),
                    locked: "0".to_string(),
                },
                price: near_token_meta.price.unwrap_or(0.0).to_string(),
                symbol: near_token_meta.symbol.clone(),
                name: near_token_meta.name.clone(),
                icon: near_token_meta.icon.clone(),
                network: near_token_meta.network.clone().unwrap_or_default(),
                residency: TokenResidency::Near,
                chain_name: near_token_meta
                    .chain_name
                    .clone()
                    .unwrap_or(near_token_meta.name.clone()),
                chain_icons: near_token_meta.chain_icons.clone(),
            },
            near_bal.balance,
        ));
    }

    // Sort combined list by balance (highest first)
    all_simplified_tokens = all_simplified_tokens
        .into_iter()
        .filter(|(_, balance)| balance.0 > 0)
        .collect::<Vec<(SimplifiedToken, U128)>>();
    all_simplified_tokens.sort_by(|(_, a_balance), (_, b_balance)| {
        b_balance
            .0
            .partial_cmp(&a_balance.0)
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    Ok(all_simplified_tokens
        .into_iter()
        .map(|(token, _)| token)
        .collect())
}

/// Memory grows with how many asset computations overlap and is not handed
/// back afterwards, so a user opening a long treasury list must not run them
/// all at once.
static USER_ASSETS_SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(8);

#[tracing::instrument(level = "info", skip_all, fields(account_id = %params.account_id, user = auth.0.as_ref().map(|u| u.account_id.as_str())))]
pub async fn get_user_assets(
    State(state): State<Arc<AppState>>,
    auth: crate::auth::OptionalAuthUser,
    Query(params): Query<UserAssetsQuery>,
) -> Result<Json<Vec<SimplifiedToken>>, (StatusCode, String)> {
    let account = params.account_id.clone();
    let is_confidential = auth
        .verify_member_if_confidential(&state.db_pool, &params.account_id)
        .await?;

    let all_simplified_tokens = cached_account_assets(&state, &account, is_confidential).await?;
    Ok(Json(all_simplified_tokens))
}

/// `account`'s assets as the app lists them (confidential balances for a
/// confidential treasury), cached for the short-term tier under the key the
/// assets endpoint uses, so either caller reuses the other's result.
pub async fn cached_account_assets(
    state: &Arc<AppState>,
    account: &AccountId,
    is_confidential: bool,
) -> Result<Vec<SimplifiedToken>, (StatusCode, String)> {
    let cache_key = format!("{}-user-assets", account);
    let state_clone = state.clone();
    let account_clone = account.clone();
    state
        .cache
        .cached(CacheTier::ShortTerm, cache_key, async move {
            let scope = if is_confidential {
                AssetsScope::Confidential
            } else {
                AssetsScope::Public
            };
            let _slot = USER_ASSETS_SLOTS
                .acquire()
                .await
                .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
            // Boxed: inlined, this future overflows the test thread's stack in
            // debug builds once the relay guard awaits it.
            Box::pin(compute_user_assets(&state_clone, &account_clone, scope)).await
        })
        .await
}

/// Liquid public balances of a confidential treasury: funds that landed on
/// the DAO account (NEAR / NEP-141) or its public intents balance instead of
/// the confidential balance. Sponsor-fronted NEAR is excluded and the request
/// fails when that accounting cannot be loaded (never falls back to gross).
#[tracing::instrument(level = "info", skip_all, fields(account_id = %params.account_id, user = auth.0.as_ref().map(|u| u.account_id.as_str())))]
pub async fn get_confidential_public_assets(
    State(state): State<Arc<AppState>>,
    auth: crate::auth::OptionalAuthUser,
    Query(params): Query<UserAssetsQuery>,
) -> Result<Json<Vec<SimplifiedToken>>, (StatusCode, String)> {
    let account = params.account_id.clone();
    let is_confidential = auth
        .verify_member_if_confidential(&state.db_pool, &account)
        .await?;
    if !is_confidential {
        return Err((
            StatusCode::BAD_REQUEST,
            "Public assets are only available for confidential treasuries".to_string(),
        ));
    }

    let paid_near = load_paid_near(&state.db_pool, &account)
        .await
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to load sponsor accounting: {}", e),
            )
        })?
        .ok_or_else(|| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Sponsor accounting is missing for this treasury".to_string(),
            )
        })?;

    let cache_key = CacheKey::new("confidential:public-assets")
        .with(account.as_str())
        .build();
    let state_clone = state.clone();
    let account_clone = account.clone();

    let tokens = state
        .cache
        .cached(CacheTier::ShortTerm, cache_key, async move {
            let tokens = compute_user_assets(
                &state_clone,
                &account_clone,
                AssetsScope::PublicLiquidLive { paid_near },
            )
            .await?;
            Ok::<_, (StatusCode, String)>(
                tokens
                    .into_iter()
                    .filter(SimplifiedToken::is_liquid_public)
                    .collect::<Vec<_>>(),
            )
        })
        .await?;

    Ok(Json(tokens))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::str::FromStr;

    const NEAR: u128 = 1_000_000_000_000_000_000_000_000;

    /// Chain balance with no storage lock: the ledger head is never capped.
    const UNLOCKED_CHAIN: (u128, u128) = (1_000 * NEAR, 0);

    fn decimal(value: &str) -> BigDecimal {
        BigDecimal::from_str(value).unwrap()
    }

    fn metadata(token_id: &str, decimals: u8) -> TokenMetadataResponse {
        TokenMetadataResponse {
            token_id: token_id.to_string(),
            name: token_id.to_string(),
            symbol: token_id.to_string(),
            decimals,
            icon: None,
            price: None,
            price_updated_at: None,
            network: None,
            chain_name: None,
            chain_icons: None,
        }
    }

    #[test]
    fn ledger_heads_partition_by_asset_key() {
        let heads = PublicLedgerHeads::partition(HashMap::from([
            ("near".to_string(), decimal("10")),
            ("staking:pool.poolv1.near".to_string(), decimal("5")),
            (
                "intents.near:nep141:usdc.near".to_string(),
                decimal("100.5"),
            ),
            ("nep245:v2_1.omni.hot.tg:56_1".to_string(), decimal("2")),
            ("usdt.tether-token.near".to_string(), decimal("42")),
            ("drift.token.near".to_string(), decimal("-0.000001")),
        ]));

        assert_eq!(heads.near, Some(decimal("10")));
        assert_eq!(heads.staking_pool_ids, vec!["pool.poolv1.near".to_string()]);
        let mut intents = heads.intents.clone();
        intents.sort();
        assert_eq!(
            intents,
            vec![
                ("nep141:usdc.near".to_string(), decimal("100.5")),
                ("nep245:v2_1.omni.hot.tg:56_1".to_string(), decimal("2")),
            ]
        );
        // The negative drift head is dropped entirely.
        assert_eq!(
            heads.ft,
            vec![("usdt.tether-token.near".to_string(), decimal("42"))]
        );

        let mut metadata_ids = heads.metadata_ids();
        metadata_ids.sort();
        assert_eq!(
            metadata_ids,
            vec![
                "intents.near:nep141:usdc.near".to_string(),
                "intents.near:nep245:v2_1.omni.hot.tg:56_1".to_string(),
                "usdt.tether-token.near".to_string(),
            ]
        );
    }

    #[test]
    fn ledger_inputs_scale_to_raw_units() {
        let account: AccountId = "test.sputnik-dao.near".parse().unwrap();
        let metadata_map = HashMap::from([
            (
                "usdt.tether-token.near".to_string(),
                metadata("usdt.tether-token.near", 6),
            ),
            (
                "intents.near:nep141:usdc.near".to_string(),
                metadata("nep141:usdc.near", 6),
            ),
        ]);

        let heads = PublicLedgerHeads::partition(HashMap::from([
            ("near".to_string(), decimal("2.5")),
            ("staking:pool.poolv1.near".to_string(), decimal("3")),
            ("staking:other.poolv1.near".to_string(), decimal("1")),
            (
                "intents.near:nep141:usdc.near".to_string(),
                decimal("100.5"),
            ),
            ("intents.near:nep141:wrap.near".to_string(), decimal("1")),
            ("usdt.tether-token.near".to_string(), decimal("42")),
            ("no-metadata.near".to_string(), decimal("7")),
        ]));
        let inputs = heads.into_inputs(&account, &metadata_map, None, UNLOCKED_CHAIN);

        assert_eq!(
            inputs.ft_balances,
            vec![("usdt.tether-token.near".to_string(), U128::from(42_000_000))]
        );

        let mut intents = inputs.intents_balances.clone();
        intents.sort();
        assert_eq!(
            intents,
            vec![
                ("nep141:usdc.near".to_string(), "100500000".to_string()),
                // wrap.near needs no metadata entry: NEAR decimals apply.
                ("nep141:wrap.near".to_string(), NEAR.to_string()),
            ]
        );

        let near_balance = inputs.near_balance.expect("near balance");
        assert_eq!(near_balance.balance, U128::from(5 * NEAR / 2));
        assert_eq!(near_balance.decimals, NEAR_DECIMALS);

        // Ledger totals alone must never invent staking availability.
        assert!(inputs.staking_balance.is_none());
    }

    #[test]
    fn ledger_metadata_ids_route_whitelist_fts_to_nearblocks() {
        assert!(is_whitelisted_near_ft("token.intear.near"));
        assert!(is_whitelisted_near_ft("TOKEN.INTEAR.NEAR"));
        assert!(is_whitelisted_near_ft("Token.Intear.near"));
        assert!(!is_whitelisted_near_ft("usdt.tether-token.near"));
        assert!(!is_whitelisted_near_ft("no-metadata.near"));

        let heads = PublicLedgerHeads::partition(HashMap::from([
            ("TOKEN.INTEAR.NEAR".to_string(), decimal("1")),
            ("usdt.tether-token.near".to_string(), decimal("42")),
            (
                "intents.near:nep141:usdc.near".to_string(),
                decimal("100.5"),
            ),
            ("no-metadata.near".to_string(), decimal("7")),
        ]));
        let (mut custom_ids, mut catalog_ids) = partition_ledger_metadata_ids(heads.metadata_ids());
        custom_ids.sort();
        catalog_ids.sort();

        assert_eq!(custom_ids, vec!["TOKEN.INTEAR.NEAR".to_string()]);
        assert_eq!(
            catalog_ids,
            vec![
                "intents.near:nep141:usdc.near".to_string(),
                "no-metadata.near".to_string(),
                "usdt.tether-token.near".to_string(),
            ]
        );

        let account: AccountId = "test.sputnik-dao.near".parse().unwrap();
        let metadata_map = HashMap::from([(
            "TOKEN.INTEAR.NEAR".to_string(),
            metadata("TOKEN.INTEAR.NEAR", 18),
        )]);
        let inputs = heads.into_inputs(&account, &metadata_map, None, UNLOCKED_CHAIN);
        assert_eq!(
            inputs.ft_balances,
            vec![(
                "TOKEN.INTEAR.NEAR".to_string(),
                U128::from(1_000_000_000_000_000_000)
            )]
        );
    }

    #[test]
    fn ledger_staking_discovery_preserves_zero_and_negative_heads() {
        let heads = PublicLedgerHeads::partition(HashMap::from([
            ("staking:zero.poolv1.near".to_string(), decimal("0")),
            (
                "staking:drift.poolv1.near".to_string(),
                decimal("-0.000001"),
            ),
        ]));
        let mut pools = heads.staking_pool_ids;
        pools.sort();
        assert_eq!(pools, vec!["drift.poolv1.near", "zero.poolv1.near"]);
    }

    #[test]
    fn ledger_inputs_preserve_rpc_staking_availability() {
        use crate::handlers::user::staking::StakingPoolAccountInfo;

        let account: AccountId = "test.sputnik-dao.near".parse().unwrap();
        let heads = PublicLedgerHeads::partition(HashMap::from([(
            "staking:pool.poolv1.near".to_string(),
            decimal("10"),
        )]));
        let rpc_balance = StakingBalance {
            staked_balance: NearToken::from_near(2),
            unstaked_balance: NearToken::from_near(3),
            can_withdraw: true,
            pools: vec![StakingPoolAccountInfo {
                pool_id: "pool.poolv1.near".to_string(),
                staked_balance: NearToken::from_near(2),
                unstaked_balance: NearToken::from_near(3),
                can_withdraw: true,
            }],
        };
        let inputs =
            heads.into_inputs(&account, &HashMap::new(), Some(rpc_balance), UNLOCKED_CHAIN);
        let staking = inputs.staking_balance.unwrap();
        assert_eq!(staking.staked_balance, NearToken::from_near(2));
        assert_eq!(staking.unstaked_balance, NearToken::from_near(3));
        assert!(staking.can_withdraw);
        assert_eq!(staking.pools.len(), 1);
        assert!(staking.pools[0].can_withdraw);
        assert_eq!(staking.pools[0].unstaked_balance, NearToken::from_near(3));
    }

    #[test]
    fn ledger_near_below_display_minimum_is_dropped() {
        let account: AccountId = "test.sputnik-dao.near".parse().unwrap();
        let heads =
            PublicLedgerHeads::partition(HashMap::from([("near".to_string(), decimal("0.0005"))]));
        let inputs = heads.into_inputs(&account, &HashMap::new(), None, UNLOCKED_CHAIN);
        assert!(inputs.near_balance.is_none());
    }

    #[test]
    fn ledger_near_is_capped_at_chain_releasable_in_inputs() {
        let account: AccountId = "test.sputnik-dao.near".parse().unwrap();
        let heads =
            PublicLedgerHeads::partition(HashMap::from([("near".to_string(), decimal("6"))]));
        let total = 6_143 * NEAR / 1_000;
        let locked = 6_024 * NEAR / 1_000;
        let inputs = heads.into_inputs(&account, &HashMap::new(), None, (total, locked));
        let near_balance = inputs.near_balance.expect("near balance");
        let releasable = releasable_near_balance(total, locked);
        assert_eq!(near_balance.balance, U128::from(releasable));
        assert_eq!(near_balance.locked_balance, Some(U128::from(locked)));
        assert_eq!(
            near_balance.releasable_balance,
            Some(U128::from(releasable))
        );
    }

    fn token(residency: TokenResidency, lockup_instance_id: Option<&str>) -> SimplifiedToken {
        SimplifiedToken {
            id: "t".to_string(),
            contract_id: None,
            lockup_instance_id: lockup_instance_id.map(str::to_string),
            lockup_account_id: None,
            ft_lockup_schedule: None,
            residency,
            network: "near".to_string(),
            chain_name: "Near Protocol".to_string(),
            symbol: "T".to_string(),
            balance: Balance::Standard {
                total: "1".to_string(),
                locked: "0".to_string(),
            },
            decimals: 24,
            price: "0".to_string(),
            name: "T".to_string(),
            icon: None,
            chain_icons: None,
        }
    }

    #[tokio::test]
    async fn live_sources_bypass_unavailable_ledger() {
        // A closed pool fails every query, including readiness checks.
        let pool = PgPool::connect_lazy("postgresql://localhost/unused").unwrap();
        pool.close().await;
        let account: AccountId = "test.sputnik-dao.near".parse().unwrap();

        assert!(
            load_public_ledger_heads(&pool, &account, BalanceReadSource::Live)
                .await
                .expect("public live mode must bypass ledger reads")
                .is_none()
        );
        assert!(
            load_confidential_ledger_balances(&pool, &account, BalanceReadSource::Live)
                .await
                .expect("confidential live mode must bypass ledger reads")
                .is_none()
        );

        // Selecting the ledger still surfaces database errors rather than
        // silently switching balance sources during a database outage.
        let public_error = load_public_ledger_heads(&pool, &account, BalanceReadSource::Ledger)
            .await
            .err()
            .expect("public ledger read must fail");
        assert_eq!(public_error.0, StatusCode::INTERNAL_SERVER_ERROR);
        let confidential_error =
            load_confidential_ledger_balances(&pool, &account, BalanceReadSource::Ledger)
                .await
                .expect_err("confidential ledger read must fail");
        assert_eq!(confidential_error.0, StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[test]
    fn unconfirmed_chain_delivery_is_not_a_settled_asset() {
        let solana_near = "1cs_v1:sol:spl:3ZLekZYq2qkZiSpnSvabjit34tUkjSwD1JFuW9as9wBG";
        let balances = vec![
            (solana_near.to_string(), "100000000".to_string()),
            (
                "nep245:v2_1.omni.hot.tg:56_SZzgw3HSudhZcTwPWUTi2RJB19t".to_string(),
                "1000".to_string(),
            ),
        ];
        assert!(ledger_has_unconfirmed_chain_delivery(&balances));
        let settled = without_chain_delivery(balances);
        assert_eq!(settled.len(), 1);
        assert!(settled[0].0.starts_with("nep245:"));
    }

    #[test]
    fn holdable_ledger_rows_stay_settled_without_a_check() {
        let balances = vec![("nep141:wrap.near".to_string(), "1".to_string())];
        assert!(!ledger_has_unconfirmed_chain_delivery(&balances));
        assert_eq!(without_chain_delivery(balances.clone()), balances);
    }

    #[test]
    fn sponsor_only_near_is_not_spendable() {
        // Creation deposit fully sponsored: total == paid_near.
        assert_eq!(spendable_near_balance(3 * NEAR, NEAR / 2, 3 * NEAR), 0);
    }

    #[test]
    fn user_deposit_is_spendable_after_sponsor_deduction() {
        assert_eq!(
            spendable_near_balance(13 * NEAR, NEAR / 2, 3 * NEAR),
            10 * NEAR
        );
    }

    #[test]
    fn later_sponsor_topups_stay_excluded() {
        // Sponsor fronted another 2 NEAR after the user's 10 NEAR deposit.
        assert_eq!(
            spendable_near_balance(15 * NEAR, NEAR / 2, 5 * NEAR),
            10 * NEAR
        );
    }

    #[test]
    fn storage_lock_wins_when_larger_than_paid_near() {
        // The lock binds, so the execution headroom is taken off as well.
        assert_eq!(
            spendable_near_balance(10 * NEAR, 4 * NEAR, NEAR),
            6 * NEAR - NEAR_EXECUTION_HEADROOM.as_yoctonear()
        );
    }

    #[test]
    fn releasable_leaves_headroom_for_approving_votes() {
        // unified-test-1: 1.907931 total, 52,546 bytes locked. The proposal
        // that moved exactly total − lock failed by 10 bytes once the 85-byte
        // vote entry landed; the headroom keeps MAX below that line.
        let total = 1_907_931_000_000_000_000_000_000;
        let lock = 52_546 * 10_u128.pow(19);
        let releasable = releasable_near_balance(total, lock);
        assert!(total - releasable - lock >= 85 * 10_u128.pow(19));
        assert_eq!(
            releasable,
            total - lock - NEAR_EXECUTION_HEADROOM.as_yoctonear()
        );
    }

    #[test]
    fn dust_below_display_minimum_is_zero() {
        assert_eq!(spendable_near_balance(3 * NEAR + 1_000, NEAR, 3 * NEAR), 0);
    }

    #[test]
    fn ledger_near_is_capped_at_chain_releasable() {
        // braindao-treasury: ledger user-owned 6.000, chain 6.143 with 6.024
        // locked → 0.119 releasable wins.
        let releasable = 6_143_000_000_000_000_000_000_000 - 6_024_000_000_000_000_000_000_000;
        assert_eq!(ledger_near_spendable(6 * NEAR, releasable), releasable);
        // Trezu-native DAO: the ledger figure is below the chain bound and wins.
        assert_eq!(ledger_near_spendable(10 * NEAR, 12 * NEAR), 10 * NEAR);
        // Capped dust displays as zero.
        assert_eq!(ledger_near_spendable(6 * NEAR, 1_000), 0);
    }

    #[test]
    fn liquid_public_filter_keeps_near_ft_intents_only() {
        assert!(token(TokenResidency::Near, None).is_liquid_public());
        assert!(token(TokenResidency::Ft, None).is_liquid_public());
        assert!(token(TokenResidency::Intents, None).is_liquid_public());
        assert!(!token(TokenResidency::Lockup, None).is_liquid_public());
        assert!(!token(TokenResidency::Staked, None).is_liquid_public());
        assert!(!token(TokenResidency::Ft, Some("ft-lockup.near")).is_liquid_public());
    }
}
