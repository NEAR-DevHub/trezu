use std::sync::LazyLock;
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::prelude::BASE64_STANDARD;
use borsh::{BorshDeserialize, BorshSerialize};

use near_api::errors::QueryError;
use near_api::types::BlockHeight;
use near_api::types::ft::FungibleTokenMetadata;
use near_api::types::json::{U64, U128};
use near_api::{AccountId, Contract, CryptoHash, NetworkConfig, Reference, Tokens, W_NEAR_BALANCE};
use near_openapi_types::RpcQueryError;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use serde_json::json;
use std::collections::HashMap;

use crate::handlers::intents::confidential::types::{accounts_equal, bare_account};
use crate::handlers::intents::swap_status::SwapStatus;
use crate::utils::cache::{Cache, CacheKey, CacheTier};

#[derive(Serialize, Deserialize, BorshSerialize, BorshDeserialize, Clone, Debug)]
pub struct TxMetadata {
    pub signer_id: AccountId,
    pub predecessor_id: AccountId,
    pub reciept_hash: CryptoHash,
    pub block_height: BlockHeight,
    pub timestamp: u64,
}

const PROPOSAL_LIMIT: u64 = 500;

#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Eq)]
pub enum Vote {
    Approve,
    Reject,
    Remove,
}

#[derive(Debug, Deserialize, Serialize, BorshSerialize, BorshDeserialize, Clone, PartialEq, Eq)]
pub enum ProposalStatus {
    InProgress,
    Approved,
    Rejected,
    Removed,
    Expired,
    Moved,
    Failed,
}

#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Eq)]
pub enum Action {
    AddProposal,
    RemoveProposal,
    VoteApprove,
    VoteReject,
    VoteRemove,
    Finalize,
    MoveToHub,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct ProposalLog {
    pub block_height: U64,
}

#[derive(BorshDeserialize, Clone, Debug)]
pub enum StateVersion {
    V1,
    V2,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(untagged)]
pub enum CountsVersions {
    // In actual contract u128 is used
    V1(u64),
    V2(U128),
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Proposal {
    pub id: u64,
    pub proposer: String,
    pub description: String,
    pub kind: Value,
    pub status: ProposalStatus,
    pub vote_counts: HashMap<String, [CountsVersions; 3]>,
    pub votes: HashMap<String, Vote>,
    pub submission_time: U64,
    pub last_actions_log: Option<Vec<ProposalLog>>,
    /// Populated by the backend for confidential proposals (v1.signer).
    /// Contains quote_metadata, status, and correlation_id from confidential_intents table.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub confidential_metadata: Option<Value>,
    /// Populated by the backend for public payment/exchange proposals from gold history.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub public_metadata: Option<Value>,
    /// Persisted 1Click outcome of the swap an approved intents-routed request
    /// paid for (see `swap_outcome::SwapStatusLookup`). Absent when the
    /// request is not intents-routed or no outcome has been ingested yet.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub swap_status: Option<SwapStatus>,
}

/// Extract the payload_hash from a proposal's `kind` JSON if it's a v1.signer signing proposal.
/// Returns `None` for non-confidential proposals.
pub fn extract_payload_hash_from_kind(kind: &Value) -> Option<String> {
    let func_call = kind.get("FunctionCall")?;
    if func_call.get("receiver_id")?.as_str()? != "v1.signer" {
        return None;
    }
    let actions = func_call.get("actions")?.as_array()?;
    let first_action = actions.first()?;
    if first_action.get("method_name")?.as_str()? != "sign" {
        return None;
    }
    let args_b64 = first_action.get("args")?.as_str()?;
    use base64::Engine;
    let args_bytes = base64::engine::general_purpose::STANDARD
        .decode(args_b64)
        .ok()?;
    let args: Value = serde_json::from_slice(&args_bytes).ok()?;
    let hash = args
        .get("request")?
        .get("payload_v2")?
        .get("Eddsa")?
        .as_str()?;
    Some(hash.to_string())
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Policy {
    pub roles: Vec<Value>,
    pub default_vote_policy: Value,
    pub proposal_bond: String, // u128
    pub proposal_period: U64,
    pub bounty_bond: String, //u128
    pub bounty_forgiveness_period: U64,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ActionLog {
    pub account_id: AccountId,
    pub proposal_id: U64,
    pub action: Action,
    pub block_height: U64,
}

#[tracing::instrument(level = "debug", skip_all, fields(dao_id = %dao_id))]
pub async fn fetch_proposals(
    client: &NetworkConfig,
    dao_id: &AccountId,
) -> Result<Vec<Proposal>, QueryError<RpcQueryError>> {
    // Get the last proposal ID
    let last_id = Contract(dao_id.clone())
        .call_function("get_last_proposal_id", ())
        .read_only::<u64>()
        .fetch_from(client)
        .await?
        .data;
    let mut all_proposals = Vec::new();
    let mut current_index = 0;

    // Fetch proposals in batches
    while current_index < last_id {
        let limit = std::cmp::min(PROPOSAL_LIMIT, last_id - current_index);
        let proposals_batch = Contract(dao_id.clone())
            .call_function(
                "get_proposals",
                json!({ "from_index": current_index, "limit": limit }),
            )
            .read_only::<Vec<Proposal>>()
            .fetch_from(client)
            .await?
            .data;
        all_proposals.extend(proposals_batch);
        current_index += limit;

        // Add a small delay to avoid hitting rate limits
        tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;
    }

    Ok(all_proposals)
}

/// Fetch the most recent `limit` proposals in a single `get_proposals` call
/// (plus one `get_last_proposal_id`). Cheap alternative to [`fetch_proposals`]
/// when only the tail of the list matters — e.g. checking whether a
/// just-created proposal is still on-chain and pending.
#[tracing::instrument(level = "debug", skip_all, fields(dao_id = %dao_id, limit = limit))]
pub async fn fetch_recent_proposals(
    client: &NetworkConfig,
    dao_id: &AccountId,
    limit: u64,
) -> Result<Vec<Proposal>, QueryError<RpcQueryError>> {
    let last_id = Contract(dao_id.clone())
        .call_function("get_last_proposal_id", ())
        .read_only::<u64>()
        .fetch_from(client)
        .await?
        .data;
    if last_id == 0 {
        return Ok(Vec::new());
    }
    let from_index = last_id.saturating_sub(limit);
    let proposals = Contract(dao_id.clone())
        .call_function(
            "get_proposals",
            json!({ "from_index": from_index, "limit": last_id - from_index }),
        )
        .read_only::<Vec<Proposal>>()
        .fetch_from(client)
        .await?
        .data;
    Ok(proposals)
}

#[tracing::instrument(level = "debug", skip_all, fields(dao_id = %dao_id, proposal_id = proposal_id))]
pub async fn fetch_proposal(
    client: &NetworkConfig,
    dao_id: &AccountId,
    proposal_id: u64,
) -> Result<Proposal, QueryError<RpcQueryError>> {
    let request = Contract(dao_id.clone())
        .call_function("get_proposal", json!({ "id": proposal_id }))
        .read_only::<Proposal>()
        .fetch_from(client)
        .await?;
    Ok(request.data)
}

#[tracing::instrument(
    level = "debug",
    skip_all,
    fields(dao_id = %dao_id, proposal_id = proposal_id, block_height = block_height)
)]
pub async fn fetch_proposal_at_block(
    client: &NetworkConfig,
    dao_id: &AccountId,
    proposal_id: u64,
    block_height: u64,
) -> Result<Proposal, QueryError<RpcQueryError>> {
    Ok(Contract(dao_id.clone())
        .call_function("get_proposal", json!({ "id": proposal_id }))
        .read_only::<Proposal>()
        .at(Reference::AtBlock(block_height))
        .fetch_from(client)
        .await?
        .data)
}

#[tracing::instrument(level = "debug", skip_all, fields(dao_id = %dao_id))]
pub async fn fetch_policy(
    client: &NetworkConfig,
    dao_id: &AccountId,
) -> Result<Policy, QueryError<RpcQueryError>> {
    Ok(Contract(dao_id.clone())
        .call_function("get_policy", ())
        .read_only::<Policy>()
        .fetch_from(client)
        .await?
        .data)
}

#[tracing::instrument(level = "debug", skip_all, fields(dao_id = %dao_id))]
pub async fn fetch_contract_version(
    client: &NetworkConfig,
    dao_id: &AccountId,
) -> Result<StateVersion, Box<dyn std::error::Error + Send + Sync>> {
    let state = Contract(dao_id.clone())
        .view_storage_with_prefix("STATEVERSION".as_bytes())
        .fetch_from(client)
        .await?
        .data;

    if let Some(value) = state.values.first() {
        let version = StateVersion::try_from_slice(&BASE64_STANDARD.decode(&value.value.0)?)?;
        Ok(version)
    } else {
        Ok(StateVersion::V1)
    }
}

#[tracing::instrument(level = "debug", skip_all, fields(dao_id = %dao_id))]
pub async fn fetch_actions_log(
    client: &NetworkConfig,
    dao_id: &AccountId,
) -> Option<Vec<ActionLog>> {
    Contract(dao_id.clone())
        .call_function("get_actions_log", ())
        .read_only::<Vec<ActionLog>>()
        .fetch_from(client)
        .await
        .ok()
        .map(|r| r.data)
}

#[tracing::instrument(level = "debug", skip_all, fields(asset_contract = %contract_id))]
pub async fn fetch_ft_metadata(
    cache: &Cache,
    network: &NetworkConfig,
    contract_id: &AccountId,
) -> Result<FungibleTokenMetadata, Box<dyn std::error::Error + Send + Sync>> {
    let cache_key = CacheKey::new("ft-metadata-filters")
        .with(contract_id.to_string())
        .build();
    let ft_metadata = cache
        .cached_contract_call(CacheTier::LongTerm, cache_key, async move {
            if contract_id == "near" {
                return Ok(FungibleTokenMetadata {
                    decimals: 24,
                    name: "Near".to_string(),
                    symbol: "NEAR".to_string(),
                    icon: None,
                    reference: None,
                    reference_hash: None,
                    spec: "".to_string(),
                });
            }
            Tokens::ft_metadata(contract_id.clone())
                .fetch_from(network)
                .await
                .map(|r| r.data)
        })
        .await
        .map_err(|e| e.1)?;
    Ok(ft_metadata)
}

#[tracing::instrument(
    level = "debug",
    skip_all,
    fields(step = "batch_payment_list", asset_contract = %bulk_payment_contract_id, list_id = %batch_id)
)]
pub async fn fetch_batch_payment_list(
    network: &NetworkConfig,
    batch_id: &str,
    bulk_payment_contract_id: &AccountId,
) -> Result<BatchPaymentResponse, QueryError<RpcQueryError>> {
    Contract(bulk_payment_contract_id.clone())
        .call_function(
            "view_list",
            json!({
                "list_id": batch_id,
            }),
        )
        .read_only::<BatchPaymentResponse>()
        .fetch_from(network)
        .await
        .map(|r| r.data)
}

/// `proposal action` marker written by the frontend for public-to-confidential
/// recovery proposals.
pub const PUBLIC_TO_CONFIDENTIAL_ACTION: &str = "public-to-confidential";

/// Decoded and validated call of a public-to-confidential move — exactly the
/// shapes `lib/near-proposal-builders.ts` produces: `wrap.near`
/// `near_deposit` + `ft_transfer`, a single NEP-141 `ft_transfer`, or a
/// single `intents.near` `mt_transfer`. Anything else (extra actions,
/// undecodable args, zero amount) is not a move, whatever the description says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublicToConfidentialCall {
    /// 1Click asset id the transfer funds (`nep141:wrap.near`, `nep141:<ft>`
    /// or the intents token id) — compared against the quote's `originAsset`.
    pub origin_asset: String,
    pub deposit_address: String,
    pub amount_raw: u128,
}

impl PublicToConfidentialCall {
    pub fn from_kind(kind: &Value) -> Option<Self> {
        let call = kind.get("FunctionCall")?;
        let receiver = call.get("receiver_id")?.as_str()?;
        let actions = call.get("actions")?.as_array()?;
        let decoded: Vec<(&str, Value, &str)> = actions
            .iter()
            .map(|action| {
                let method = action.get("method_name").and_then(Value::as_str)?;
                let args = action.get("args").and_then(Value::as_str)?;
                let args = BASE64_STANDARD.decode(args).ok()?;
                let args = serde_json::from_slice::<Value>(&args).ok()?;
                let deposit = action.get("deposit").and_then(Value::as_str)?;
                Some((method, args, deposit))
            })
            .collect::<Option<Vec<_>>>()?;

        let transfer = |args: &Value| -> Option<(String, u128)> {
            let deposit_address = args.get("receiver_id")?.as_str()?;
            if deposit_address.is_empty() {
                return None;
            }
            let amount: u128 = args.get("amount")?.as_str()?.parse().ok()?;
            (amount > 0).then(|| (deposit_address.to_string(), amount))
        };

        match (receiver, decoded.as_slice()) {
            (
                "wrap.near",
                [
                    ("near_deposit", _, wrap_deposit),
                    ("ft_transfer", args, "1"),
                ],
            ) => {
                let (deposit_address, amount_raw) = transfer(args)?;
                (wrap_deposit.parse::<u128>().ok()? == amount_raw).then(|| Self {
                    origin_asset: "nep141:wrap.near".to_string(),
                    deposit_address,
                    amount_raw,
                })
            }
            ("intents.near", [("mt_transfer", args, "1")]) => {
                let (deposit_address, amount_raw) = transfer(args)?;
                let token_id = args.get("token_id")?.as_str()?;
                (!token_id.is_empty()).then(|| Self {
                    origin_asset: token_id.to_string(),
                    deposit_address,
                    amount_raw,
                })
            }
            (contract, [("ft_transfer", args, "1")]) if contract != "wrap.near" => {
                let (deposit_address, amount_raw) = transfer(args)?;
                Some(Self {
                    origin_asset: format!("nep141:{contract}"),
                    deposit_address,
                    amount_raw,
                })
            }
            _ => None,
        }
    }

    /// Description carries the `public-to-confidential` marker (proposer-controlled).
    pub fn is_marked(proposal: &Proposal) -> bool {
        extract_from_description(&proposal.description, "proposalaction").as_deref()
            == Some(PUBLIC_TO_CONFIDENTIAL_ACTION)
    }

    /// Marker + valid call shape. Not yet bound to a quote — see
    /// `ConfidentialRequestInfo::is_public_to_confidential` for the verified check.
    pub fn from_marked_proposal(proposal: &Proposal) -> Option<Self> {
        Self::is_marked(proposal)
            .then(|| Self::from_kind(&proposal.kind))
            .flatten()
    }
}

pub fn extract_from_description(desc: &str, key: &str) -> Option<String> {
    let key_normalized = key.to_lowercase().replace(' ', "");

    // Early return for description key
    if key_normalized == "description" {
        return Some(desc.to_string());
    }

    // 1) Try parsing JSON (only if description looks like JSON)
    if desc.trim().starts_with('{')
        && desc.trim().ends_with('}')
        && let Ok(json_val) = serde_json::from_str::<serde_json::Value>(desc)
        && let Some(obj) = json_val.as_object()
    {
        for (k, v) in obj {
            if k.to_lowercase().replace(' ', "") == key_normalized {
                return v
                    .as_str()
                    .map(|s| s.to_string())
                    .or_else(|| Some(v.to_string()));
            }
        }
    }

    // 2) Parse lines split by newlines or <br>
    let lines = desc
        .split(['\n', '\r'])
        .flat_map(|line| line.split("<br>"))
        .map(|line| line.trim());

    for line in lines {
        if line.starts_with('*') {
            let line_content = line.trim_start_matches('*').trim();
            if let Some(pos) = line_content.find(':') {
                let key_part = line_content[..pos].trim().to_lowercase().replace(' ', "");
                let val = line_content[pos + 1..].trim();
                if key_part == key_normalized {
                    return Some(val.to_string());
                }
            }
        }
    }

    None
}

/// User-facing note from a proposal description.
///
/// Create-request forms collect this as `memo` (payments) or `comment`
/// (swaps); `encodeToMarkdown` stores it under `notes`. Swap descriptions
/// always append an execution-deadline reminder when the proposer left no
/// comment — drop that so history shows only a real note.
pub fn user_notes_from_description(description: &str) -> Option<String> {
    let notes = extract_from_description(description, "notes")
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())?;
    if notes.starts_with("**Must be executed before")
        || notes == "Confidential proposal via private intents. Details are hidden for privacy."
        || notes == "Confidential proposal. Details are hidden for privacy."
    {
        return None;
    }
    Some(notes)
}

fn get_current_time_nanos() -> U64 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("Time went backwards")
        .as_nanos();

    U64::from(nanos as u64)
}

/// Effective expiry = min(voting period end, quoteDeadline from description).
/// Legacy exchange quotes stored a 24h deadline in `quoteDeadline`; new quotes
/// align with proposal_period, so this remains correct for both.
fn get_effective_expiration_time_ns(proposal: &Proposal, submission_time: u64, period: u64) -> u64 {
    let by_period = submission_time.saturating_add(period);
    let Some(deadline_str) = extract_from_description(&proposal.description, "quoteDeadline")
    else {
        return by_period;
    };

    let Ok(deadline) = chrono::DateTime::parse_from_rfc3339(deadline_str.trim()) else {
        return by_period;
    };

    let deadline_ns = deadline.timestamp_nanos_opt().unwrap_or(0) as u64;
    if deadline_ns == 0 {
        return by_period;
    }
    by_period.min(deadline_ns)
}

pub fn get_status_display(
    status: &ProposalStatus,
    submission_time: u64,
    period: u64,
    pending_label: &str,
    proposal: Option<&Proposal>,
) -> String {
    match status {
        ProposalStatus::InProgress => {
            let current_time = get_current_time_nanos().0;

            let expiration_time = if let Some(p) = proposal {
                get_effective_expiration_time_ns(p, submission_time, period)
            } else {
                submission_time.saturating_add(period)
            };

            if expiration_time < current_time {
                "Expired".to_string()
            } else {
                pending_label.to_string()
            }
        }
        // Approved on-chain, but the 1Click swap it paid for did not deliver:
        // the request failed from the treasury's point of view. This is the
        // one place the backend derives it, so tab buckets and the status a
        // request reports stay the same.
        ProposalStatus::Approved
            if proposal.is_some_and(|p| p.swap_status.is_some_and(SwapStatus::is_failed)) =>
        {
            "Failed".to_string()
        }
        _ => format!("{:?}", status),
    }
}

pub trait ProposalType {
    /// Attempts to extract proposal-specific information from a proposal.
    /// Returns None if the proposal doesn't match this type.
    fn from_proposal(proposal: &Proposal) -> Option<Self>
    where
        Self: Sized;

    /// Returns the category name as a string constant.
    fn category_name() -> &'static str;
}

/// Trait for payment-related proposals that need to distinguish bulk payments from regular payments
pub trait PaymentProposalType {
    /// Attempts to extract proposal-specific information from a proposal.
    /// Bulk payment proposals (see [`BulkPayment`]) are not payments.
    /// Returns None if the proposal doesn't match this type.
    fn from_proposal(proposal: &Proposal) -> Option<Self>
    where
        Self: Sized;

    /// Returns the category name as a string constant.
    fn category_name() -> &'static str;
}

#[derive(Debug, Clone)]
pub struct PaymentInfo {
    pub receiver: String,
    pub token: String,
    pub amount: String,
    pub is_lockup: bool,
}

#[derive(Debug, Clone)]
pub struct LockupInfo {
    pub amount: String,
    pub receiver: AccountId,
}

#[derive(Debug, Clone)]
pub struct BulkPayment {
    pub token_id: String,
    pub total_amount: String,
    pub batch_id: String,
    /// The bulk-payment contract this proposal called. Bulk payments live on
    /// whichever contract the proposal targeted (the deprecated
    /// `bulkpayment.near` factory for old proposals, `bulk-helper.near` for
    /// new ones), so reads of the list
    /// must go there rather than to the configured contract.
    pub contract_id: AccountId,
}

/// A bulk-payment list id is the hex SHA-256 of the list, the same rule the
/// bulk-payment contract enforces in `validate_list_id`.
pub fn is_valid_list_id(list_id: &str) -> bool {
    list_id.len() == 64 && list_id.chars().all(|c| c.is_ascii_hexdigit())
}

/// The deprecated bulk-payment factory. Proposals made before the move to
/// `bulk-helper.near` funded lists on it.
pub const DEPRECATED_BULK_PAYMENT_CONTRACT_ID: &str = "bulkpayment.near";

pub const UNKNOWN_BULK_CONTRACT: &str = "Unknown bulk payment contract";

/// Whether `contract_id` is a bulk-payment contract Trezu trusts: the
/// configured `BULK_PAYMENT_CONTRACT_ID` or the deprecated factory. Any other
/// contract could serve a made-up list while keeping the funds, so calls to
/// it are not treated as bulk payments and its lists are never read.
pub fn is_known_bulk_contract(contract_id: &str) -> bool {
    static CONFIGURED: LazyLock<String> = LazyLock::new(|| {
        std::env::var("BULK_PAYMENT_CONTRACT_ID")
            .unwrap_or_else(|_| crate::utils::env::DEFAULT_BULK_PAYMENT_CONTRACT_ID.to_string())
    });
    contract_id == CONFIGURED.as_str() || contract_id == DEPRECATED_BULK_PAYMENT_CONTRACT_ID
}

/// Payment status in a batch payment list
#[derive(Deserialize, Serialize, Clone, Debug)]
#[serde(rename_all = "PascalCase")]
pub enum BatchPaymentStatus {
    Pending,
    Paid {
        block_height: u64,
    },
    /// Payment sent, its result is not resolved yet.
    Processing,
    /// The payment failed or was refunded: nothing was delivered.
    Failed,
}

#[derive(Deserialize, Serialize, Clone, Debug)]
pub struct BatchPayment {
    pub recipient: String,
    pub amount: String,
    pub status: BatchPaymentStatus,
}

#[derive(Deserialize, Serialize, Clone, Debug)]
pub struct BatchPaymentResponse {
    #[serde(alias = "tokenId")]
    pub token_id: String, // supports Intents format (nep141:xxx)
    pub submitter: AccountId,
    pub status: String,
    pub payments: Vec<BatchPayment>,
}
#[derive(Debug, Clone)]
pub struct AssetExchangeInfo {
    pub token_in_address: String,
    pub amount_in: u128,
    pub token_out_symbol: String,
    pub amount_out: String,
    pub deposit_address: Option<String>,
}

#[derive(Debug, Clone)]
pub struct StakeDelegationInfo {
    pub amount: String,
    pub proposal_type: String,
    pub validator: AccountId,
}

/// Confidential request subtype, derived from confidential_metadata.quote_metadata
/// and the treasury (dao) account id. Mirrors FE `extractConfidentialRequestData`.
#[derive(Debug, Clone)]
pub enum ConfidentialRequestInfo {
    Payment {
        token_id: String,
        amount: String,
        receiver: String,
    },
    Swap {
        token_in_address: String,
        amount_in: String,
        token_out_address: String,
        amount_out: String,
        deposit_address: String,
    },
}

impl ConfidentialRequestInfo {
    /// Detect confidential proposal and classify as payment or swap.
    /// - Confidential = description field `proposal action: confidential`
    ///   AND FunctionCall to `v1.signer` with `sign` method.
    /// - Subtype: if `quoteRequest.recipient == treasury_id` -> Swap, else Payment.
    ///   Without quote_metadata (unenriched) returns None.
    pub fn from_proposal(proposal: &Proposal, treasury_id: &str) -> Option<Self> {
        if extract_from_description(&proposal.description, "proposalaction")
            != Some("confidential".to_string())
        {
            return None;
        }

        // Confirm v1.signer sign proposal structurally.
        extract_payload_hash_from_kind(&proposal.kind)?;

        let meta = proposal.confidential_metadata.as_ref()?;
        let quote_meta = meta.get("quote_metadata")?;
        if quote_meta.is_null() {
            return None;
        }
        let quote = quote_meta.get("quote")?;
        let quote_request = quote_meta.get("quoteRequest")?;

        let recipient = quote_request
            .get("recipient")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let is_swap = accounts_equal(recipient, treasury_id);

        if is_swap {
            let token_in_address = quote_request
                .get("originAsset")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let token_out_address = quote_request
                .get("destinationAsset")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let amount_in = quote
                .get("amountIn")
                .and_then(|v| v.as_str())
                .unwrap_or("0")
                .to_string();
            let amount_out = quote
                .get("amountOutFormatted")
                .and_then(|v| v.as_str())
                .unwrap_or("0")
                .to_string();
            let deposit_address = quote
                .get("depositAddress")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            Some(ConfidentialRequestInfo::Swap {
                token_in_address,
                amount_in,
                token_out_address,
                amount_out,
                deposit_address,
            })
        } else {
            let token_id = quote_request
                .get("originAsset")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let amount = quote
                .get("amountIn")
                .and_then(|v| v.as_str())
                .unwrap_or("0")
                .to_string();
            Some(ConfidentialRequestInfo::Payment {
                token_id,
                amount,
                receiver: bare_account(recipient),
            })
        }
    }

    /// Returns true if this is confidential regardless of enrichment (uses description+kind only).
    pub fn is_confidential(proposal: &Proposal) -> bool {
        extract_from_description(&proposal.description, "proposalaction")
            == Some("confidential".to_string())
            && extract_payload_hash_from_kind(&proposal.kind).is_some()
    }

    /// Recovery proposal moving a confidential treasury's public balance into
    /// its confidential balance. The description marker is proposer-controlled,
    /// so a proposal only counts once the backend has bound its call (deposit
    /// address, asset) to a 1Click quote in this DAO's own history —
    /// `confidential_metadata.public_move.verified`, attached by
    /// `enrich_public_to_confidential_proposals`.
    pub fn is_public_to_confidential(proposal: &Proposal) -> bool {
        PublicToConfidentialCall::from_marked_proposal(proposal).is_some()
            && proposal
                .confidential_metadata
                .as_ref()
                .and_then(|meta| meta.get("public_move"))
                .and_then(|public_move| public_move.get("verified"))
                .and_then(Value::as_bool)
                == Some(true)
    }
}

impl PaymentProposalType for PaymentInfo {
    fn from_proposal(proposal: &Proposal) -> Option<Self> {
        if proposal.kind.get("Transfer").is_none() && proposal.kind.get("FunctionCall").is_none() {
            return None;
        }

        // Transfer kind
        if let Some(transfer_val) = proposal.kind.get("Transfer") {
            let token = transfer_val
                .get("token_id")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let amount = transfer_val
                .get("amount")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let receiver = transfer_val
                .get("receiver_id")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            return Some(PaymentInfo {
                receiver,
                token,
                amount,
                is_lockup: false,
            });
        }
        // FunctionCall kind
        if let Some(function_call) = proposal.kind.get("FunctionCall") {
            let receiver_id = function_call
                .get("receiver_id")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let actions: &[serde_json::Value] = function_call
                .get("actions")
                .and_then(|a| a.as_array())
                .map(|a| a.as_slice())
                .unwrap_or(&[]);

            // Bulk payments (approve_list or a transfer_call funding a list)
            // are their own category, on whichever contract they target.
            if BulkPayment::from_function_call(function_call).is_some() {
                return None;
            }

            // Intents payment
            if receiver_id == "intents.near"
                && actions
                    .first()
                    .and_then(|a| a.get("method_name"))
                    .and_then(|m| m.as_str())
                    == Some("ft_withdraw")
                && let Some(args_b64) = actions
                    .first()
                    .and_then(|a| a.get("args"))
                    .and_then(|a| a.as_str())
                && let Ok(decoded_bytes) =
                    base64::engine::general_purpose::STANDARD.decode(args_b64)
                && let Ok(json_args) = serde_json::from_slice::<serde_json::Value>(&decoded_bytes)
            {
                let token = json_args
                    .get("token")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let amount = json_args
                    .get("amount")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let receiver = if let Some(memo) = json_args.get("memo").and_then(|v| v.as_str()) {
                    if memo.contains("WITHDRAW_TO:") {
                        memo.split("WITHDRAW_TO:").nth(1).unwrap_or("").to_string()
                    } else {
                        json_args
                            .get("receiver_id")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string()
                    }
                } else {
                    json_args
                        .get("receiver_id")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string()
                };
                return Some(PaymentInfo {
                    receiver,
                    token,
                    amount,
                    is_lockup: false,
                });
            }
            // Lockup contract transfer
            let method_name = actions
                .first()
                .and_then(|a| a.get("method_name"))
                .and_then(|m| m.as_str())
                .unwrap_or("");
            if method_name == "transfer"
                && receiver_id.contains("lockup.near")
                && let Some(args_b64) = actions
                    .first()
                    .and_then(|a| a.get("args"))
                    .and_then(|a| a.as_str())
                && let Ok(decoded_bytes) =
                    base64::engine::general_purpose::STANDARD.decode(args_b64)
                && let Ok(json_args) = serde_json::from_slice::<serde_json::Value>(&decoded_bytes)
            {
                let token = json_args
                    .get("token_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let amount = json_args
                    .get("amount")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let receiver = json_args
                    .get("receiver_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                return Some(PaymentInfo {
                    receiver,
                    token,
                    amount,
                    is_lockup: true,
                });
            }

            // NEARN requests: storage_deposit + ft_transfer
            if actions.len() >= 2
                && actions
                    .first()
                    .and_then(|a| a.get("method_name"))
                    .and_then(|m| m.as_str())
                    == Some("storage_deposit")
                && actions
                    .get(1)
                    .and_then(|a| a.get("method_name"))
                    .and_then(|m| m.as_str())
                    == Some("ft_transfer")
            {
                let token = receiver_id.to_string();
                if let Some(args_b64) = actions
                    .get(1)
                    .and_then(|a| a.get("args"))
                    .and_then(|a| a.as_str())
                    && let Ok(decoded_bytes) =
                        base64::engine::general_purpose::STANDARD.decode(args_b64)
                    && let Ok(json_args) =
                        serde_json::from_slice::<serde_json::Value>(&decoded_bytes)
                {
                    let receiver = json_args
                        .get("receiver_id")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    let amount = json_args
                        .get("amount")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    return Some(PaymentInfo {
                        receiver,
                        token,
                        amount,
                        is_lockup: false,
                    });
                }
            }
            // Standard ft_transfer
            if matches!(
                actions
                    .first()
                    .and_then(|a| a.get("method_name"))
                    .and_then(|m| m.as_str()),
                Some("ft_transfer")
                    | Some("ft_transfer_call")
                    | Some("mt_transfer")
                    | Some("mt_transfer_call")
            ) {
                let token = receiver_id.to_string();
                if let Some(args_b64) = actions
                    .first()
                    .and_then(|a| a.get("args"))
                    .and_then(|a| a.as_str())
                    && let Ok(decoded_bytes) =
                        base64::engine::general_purpose::STANDARD.decode(args_b64)
                    && let Ok(json_args) =
                        serde_json::from_slice::<serde_json::Value>(&decoded_bytes)
                {
                    let receiver = json_args
                        .get("receiver_id")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    let amount = json_args
                        .get("amount")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    return Some(PaymentInfo {
                        receiver,
                        token,
                        amount,
                        is_lockup: false,
                    });
                }
            }
        }
        None
    }

    fn category_name() -> &'static str {
        "payments"
    }
}

impl ProposalType for LockupInfo {
    fn from_proposal(proposal: &Proposal) -> Option<Self> {
        if let Some(function_call) = proposal.kind.get("FunctionCall") {
            let receiver_id = function_call
                .get("receiver_id")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let actions = function_call.get("actions").and_then(|a| a.as_array())?;
            let first_action = actions.first()?;

            let method_name = first_action
                .get("method_name")
                .and_then(|m| m.as_str())
                .unwrap_or("");

            if receiver_id.contains("lockup.near") && method_name == "create" {
                // Extract amount from deposit
                let amount = first_action
                    .get("deposit")
                    .and_then(|v| v.as_str())
                    .unwrap_or("0")
                    .to_string();

                // Decode args to get receiver (owner_account_id)
                let args_b64 = first_action.get("args").and_then(|a| a.as_str())?;
                let decoded_bytes = base64::engine::general_purpose::STANDARD
                    .decode(args_b64)
                    .ok()?;
                let json_args = serde_json::from_slice::<serde_json::Value>(&decoded_bytes).ok()?;

                let receiver = json_args
                    .get("owner_account_id")
                    .and_then(|v| v.as_str())
                    .and_then(|s| s.parse::<AccountId>().ok())?;

                return Some(LockupInfo { amount, receiver });
            }
        }
        None
    }

    fn category_name() -> &'static str {
        "lockup"
    }
}

impl ProposalType for AssetExchangeInfo {
    fn from_proposal(proposal: &Proposal) -> Option<Self> {
        if let Some(function_call) = proposal.kind.get("FunctionCall") {
            let actions = function_call
                .get("actions")
                .and_then(|a| a.as_array())
                .map(|a| a.as_slice())
                .unwrap_or(&[]);

            let receiver_id = function_call
                .get("receiver_id")
                .and_then(|v| v.as_str())
                .unwrap_or("");

            if receiver_id == "wrap.near"
                && let Some(action) = actions.iter().find(|a| {
                    a.get("method_name")
                        .and_then(|m| m.as_str())
                        .map(|m| m == "near_deposit" || m == "near_withdraw")
                        .unwrap_or(false)
                })
            {
                let is_wrap = action
                    .get("method_name")
                    .and_then(|m| m.as_str())
                    .unwrap_or("")
                    == "near_deposit";
                // Decode the args
                let args_b64 = action.get("args").and_then(|a| a.as_str())?;
                let decoded_bytes = base64::engine::general_purpose::STANDARD
                    .decode(args_b64)
                    .ok()?;
                let json_args = serde_json::from_slice::<serde_json::Value>(&decoded_bytes).ok()?;

                if is_wrap {
                    let near_token: U128 = U128::from(
                        action
                            .get("deposit")
                            .and_then(|v| v.as_str())
                            .unwrap_or("0")
                            .parse::<u128>()
                            .unwrap_or_default(),
                    );

                    return Some(AssetExchangeInfo {
                        token_in_address: "wrap.near".to_string(),
                        amount_in: near_token.0,
                        token_out_symbol: "near".to_string(),
                        amount_out: W_NEAR_BALANCE
                            .with_amount(near_token.0)
                            .to_string()
                            .split(' ')
                            .nth(0)
                            .unwrap_or_default()
                            .to_string(),
                        deposit_address: None,
                    });
                } else {
                    let near_token: U128 = U128::from(
                        json_args
                            .get("amount")
                            .and_then(|v| v.as_str())
                            .unwrap_or("0")
                            .parse::<u128>()
                            .unwrap_or_default(),
                    );

                    return Some(AssetExchangeInfo {
                        token_in_address: "wrap.near".to_string(),
                        amount_in: near_token.0,
                        token_out_symbol: "near".to_string(),
                        amount_out: W_NEAR_BALANCE
                            .with_amount(near_token.0)
                            .to_string()
                            .split(' ')
                            .nth(0)
                            .unwrap_or("0")
                            .to_string(),
                        deposit_address: None,
                    });
                }
            } else if extract_from_description(&proposal.description, "proposalaction")
                == Some("asset-exchange".to_string())
            {
                // Find mt_transfer or mt_transfer_call action
                let action = actions.iter().find(|a| {
                    a.get("method_name")
                        .and_then(|m| m.as_str())
                        .map(|m| {
                            m == "mt_transfer"
                                || m == "mt_transfer_call"
                                || m == "ft_transfer"
                                || m == "ft_transfer_call"
                        })
                        .unwrap_or(false)
                })?;
                // Decode the args
                let args_b64 = action.get("args").and_then(|a| a.as_str())?;
                let decoded_bytes = base64::engine::general_purpose::STANDARD
                    .decode(args_b64)
                    .ok()?;
                let json_args = serde_json::from_slice::<serde_json::Value>(&decoded_bytes).ok()?;

                // Extract token_in from args
                let token_in_address = json_args
                    .get("token_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or(
                        function_call
                            .get("receiver_id")
                            .and_then(|v| v.as_str())
                            .unwrap_or(""),
                    )
                    .to_string();

                // Extract amount_in from args or description
                let amount_in = json_args
                    .get("amount")
                    .and_then(|v| v.as_str().map(|s| s.parse::<u128>().unwrap_or(0)))
                    .or_else(|| {
                        extract_from_description(&proposal.description, "amountIn")
                            .map(|s| s.parse::<u128>().unwrap_or(0))
                    })
                    .unwrap_or(0);

                // Extract token_out from description
                // Try both old format ("tokenOut") and new 1Click format ("Token Out Address")
                let token_out_symbol = extract_from_description(&proposal.description, "tokenOut")
                    .or_else(|| {
                        extract_from_description(&proposal.description, "Token Out Address")
                    })
                    .unwrap_or_default();

                // Extract amount_out from description
                // Try both old format ("amountOut") and new 1Click format ("Amount Out")
                let amount_out = extract_from_description(&proposal.description, "amountOut")
                    .or_else(|| extract_from_description(&proposal.description, "Amount Out"))
                    .unwrap_or_else(|| "0".to_string());

                // Extract deposit_address from args
                let deposit_address = json_args
                    .get("receiver_id")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string());

                return Some(AssetExchangeInfo {
                    token_in_address,
                    amount_in,
                    token_out_symbol,
                    amount_out,
                    deposit_address,
                });
            }
        }
        None
    }

    fn category_name() -> &'static str {
        "asset-exchange"
    }
}

impl ProposalType for StakeDelegationInfo {
    fn from_proposal(proposal: &Proposal) -> Option<Self> {
        if let Some(function_call) = proposal.kind.get("FunctionCall") {
            let proposal_action = extract_from_description(&proposal.description, "proposalaction");
            let is_stake_request =
                extract_from_description(&proposal.description, "isStakeRequest").is_some()
                    || matches!(
                        proposal_action.as_deref(),
                        Some("stake") | Some("unstake") | Some("withdraw")
                    );

            if is_stake_request {
                let receiver_account = function_call
                    .get("receiver_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();

                let actions = function_call.get("actions").and_then(|v| v.as_array())?;

                let action = actions.first()?;
                let method_name = action
                    .get("method_name")
                    .and_then(|m| m.as_str())
                    .unwrap_or("");

                let mut validator_account = receiver_account.parse::<AccountId>().ok()?;
                let mut amount = action
                    .get("deposit")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();

                // Extract amount from args for unstake/withdraw
                let args_b64 = action.get("args").and_then(|a| a.as_str()).unwrap_or("");
                if let Ok(decoded_bytes) =
                    base64::engine::general_purpose::STANDARD.decode(args_b64)
                    && let Ok(json) = serde_json::from_slice::<serde_json::Value>(&decoded_bytes)
                {
                    if let Some(val) = json.get("amount").and_then(|v| v.as_str()) {
                        amount = val.to_string();
                    }
                    // Only extract validator from args if it's a select_staking_pool call
                    if method_name == "select_staking_pool"
                        && let Some(val) =
                            json.get("staking_pool_account_id").and_then(|v| v.as_str())
                    {
                        validator_account = val.parse::<AccountId>().ok()?;
                    }
                }

                // Handle withdraw amount from description
                if (method_name == "withdraw_all"
                    || method_name == "withdraw_all_from_staking_pool")
                    && let Some(withdraw_amount) =
                        extract_from_description(&proposal.description, "amount")
                {
                    amount = withdraw_amount;
                }

                let proposal_type = if method_name == "unstake" {
                    "unstake"
                } else if method_name == "deposit_and_stake" {
                    "stake"
                } else if method_name == "withdraw_all"
                    || method_name == "withdraw_all_from_staking_pool"
                {
                    "withdraw"
                } else if method_name == "select_staking_pool" {
                    "whitelist"
                } else {
                    "unknown"
                };

                return Some(StakeDelegationInfo {
                    amount,
                    proposal_type: proposal_type.to_string(),
                    validator: validator_account,
                });
            }
        }
        None
    }

    fn category_name() -> &'static str {
        "stake-delegation"
    }
}

impl BulkPayment {
    /// Recognize a bulk-payment proposal by its call shape and record the
    /// contract it targets:
    /// - `approve_list { list_id }` (NEAR lists): the contract is the
    ///   FunctionCall receiver;
    /// - `ft_transfer_call` / `mt_transfer_call { receiver_id, msg: list_id }`
    ///   (token lists): the contract is the transfer's `receiver_id`.
    ///
    /// The list id must be well-formed (64 hex chars, as the contract
    /// requires) and the contract a known one (see
    /// [`is_known_bulk_contract`]); proposals made against the deprecated
    /// factory still resolve to it.
    pub fn from_function_call(function_call: &serde_json::Value) -> Option<Self> {
        let actions = function_call
            .get("actions")
            .and_then(|a| a.as_array())
            .map(|a| a.as_slice())
            .unwrap_or(&[]);

        let (action, method_name) = actions.iter().find_map(|a| {
            let m = a.get("method_name")?.as_str()?;
            matches!(m, "approve_list" | "ft_transfer_call" | "mt_transfer_call").then_some((a, m))
        })?;

        // Decode args
        let args_b64 = action.get("args").and_then(|a| a.as_str())?;
        let decoded_bytes = base64::engine::general_purpose::STANDARD
            .decode(args_b64)
            .ok()?;
        let json_args = serde_json::from_slice::<serde_json::Value>(&decoded_bytes).ok()?;

        let fc_receiver = function_call
            .get("receiver_id")
            .and_then(|v| v.as_str())
            .unwrap_or("");

        if method_name == "approve_list" {
            let batch_id = json_args.get("list_id").and_then(|v| v.as_str())?;
            if !is_valid_list_id(batch_id) || !is_known_bulk_contract(fc_receiver) {
                return None;
            }
            Some(BulkPayment {
                token_id: "near".to_string(),
                total_amount: action
                    .get("deposit")
                    .and_then(|v| v.as_str())
                    .unwrap_or("0")
                    .to_string(),
                batch_id: batch_id.to_string(),
                contract_id: fc_receiver.parse().ok()?,
            })
        } else {
            // ft_transfer_call / mt_transfer_call: the transfer's receiver is
            // the bulk contract and `msg` is the list id it funds.
            let batch_id = json_args.get("msg").and_then(|v| v.as_str())?;
            if !is_valid_list_id(batch_id) {
                return None;
            }
            let contract_id = json_args.get("receiver_id").and_then(|v| v.as_str())?;
            if !is_known_bulk_contract(contract_id) {
                return None;
            }
            let contract_id = contract_id.parse().ok()?;
            Some(BulkPayment {
                token_id: fc_receiver.to_string(),
                total_amount: json_args
                    .get("amount")
                    .and_then(|v| v.as_str())
                    .unwrap_or("0")
                    .to_string(),
                batch_id: batch_id.to_string(),
                contract_id,
            })
        }
    }
}

impl ProposalType for BulkPayment {
    fn from_proposal(proposal: &Proposal) -> Option<Self> {
        BulkPayment::from_function_call(proposal.kind.get("FunctionCall")?)
    }

    fn category_name() -> &'static str {
        "bulk-payment"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn b64(value: Value) -> String {
        BASE64_STANDARD.encode(value.to_string())
    }

    const DEPOSIT: &str = "2c24463faef2c501440b35e9a5433858c85e19a83bfcd4306b6005286409c1f2";

    const LIST_ID: &str = "41a7f386b9590fc65a483e7789c9b59446356dc569426b423d96bb9f8a648693";

    fn fc_proposal(receiver_id: &str, method_name: &str, args: Value, deposit: &str) -> Proposal {
        Proposal {
            id: 1,
            proposer: "alice.near".to_string(),
            description: String::new(),
            kind: serde_json::json!({ "FunctionCall": {
                "receiver_id": receiver_id,
                "actions": [{
                    "method_name": method_name,
                    "args": b64(args),
                    "deposit": deposit,
                    "gas": "150000000000000",
                }],
            }}),
            status: ProposalStatus::Approved,
            vote_counts: HashMap::new(),
            votes: HashMap::new(),
            submission_time: 0.into(),
            last_actions_log: None,
            confidential_metadata: None,
            public_metadata: None,
            swap_status: None,
        }
    }

    /// Bulk payments are recognised by call shape and resolve to the
    /// contract the proposal called, whatever contract is configured: old
    /// proposals on the deprecated `bulkpayment.near` factory and new ones on
    /// `bulk-helper.near`.
    #[test]
    fn bulk_payment_contract_comes_from_the_proposal() {
        for contract in ["bulkpayment.near", "bulk-helper.near"] {
            let near = fc_proposal(
                contract,
                "approve_list",
                serde_json::json!({ "list_id": LIST_ID }),
                "5000",
            );
            let bulk = BulkPayment::from_proposal(&near).expect("approve_list is bulk");
            assert_eq!(bulk.contract_id.as_str(), contract);
            assert_eq!(bulk.batch_id, LIST_ID);
            assert_eq!(bulk.token_id, "near");
            assert_eq!(bulk.total_amount, "5000");
            assert!(PaymentInfo::from_proposal(&near).is_none());

            let ft = fc_proposal(
                "usdc.near",
                "ft_transfer_call",
                serde_json::json!({ "receiver_id": contract, "amount": "7", "msg": LIST_ID }),
                "1",
            );
            let bulk = BulkPayment::from_proposal(&ft).expect("ft_transfer_call is bulk");
            assert_eq!(bulk.contract_id.as_str(), contract);
            assert_eq!(bulk.token_id, "usdc.near");
            assert_eq!(bulk.total_amount, "7");
            assert!(PaymentInfo::from_proposal(&ft).is_none());

            let mt = fc_proposal(
                "intents.near",
                "mt_transfer_call",
                serde_json::json!({
                    "receiver_id": contract,
                    "token_id": "nep141:usdc.near",
                    "amount": "9",
                    "msg": LIST_ID,
                }),
                "1",
            );
            let bulk = BulkPayment::from_proposal(&mt).expect("mt_transfer_call is bulk");
            assert_eq!(bulk.contract_id.as_str(), contract);
        }
    }

    /// A transfer_call whose msg isn't a list id (e.g. a DEX or staking
    /// call) is not a bulk payment, nor is approve_list with a bad id.
    #[test]
    fn transfer_call_without_list_id_is_not_bulk() {
        let swap = fc_proposal(
            "usdc.near",
            "ft_transfer_call",
            serde_json::json!({ "receiver_id": "v2.ref-finance.near", "amount": "7", "msg": "{\"actions\":[]}" }),
            "1",
        );
        assert!(BulkPayment::from_proposal(&swap).is_none());

        let bad_list = fc_proposal(
            "bulk-helper.near",
            "approve_list",
            serde_json::json!({ "list_id": "not-a-list" }),
            "5000",
        );
        assert!(BulkPayment::from_proposal(&bad_list).is_none());
    }

    /// A contract outside the allowlist could serve a made-up list and keep
    /// the funds, so a call funding it is shown as a plain payment to it.
    #[test]
    fn bulk_shape_on_unknown_contract_is_not_bulk() {
        let ft = fc_proposal(
            "usdc.near",
            "ft_transfer_call",
            serde_json::json!({ "receiver_id": "evil.near", "amount": "7", "msg": LIST_ID }),
            "1",
        );
        assert!(BulkPayment::from_proposal(&ft).is_none());

        let near = fc_proposal(
            "evil.near",
            "approve_list",
            serde_json::json!({ "list_id": LIST_ID }),
            "5000",
        );
        assert!(BulkPayment::from_proposal(&near).is_none());
    }

    #[test]
    fn public_move_call_decodes_the_three_builder_shapes() {
        let wrap = json!({"FunctionCall": {"receiver_id": "wrap.near", "actions": [
            {"method_name": "near_deposit", "args": b64(json!({})), "deposit": "5", "gas": "1"},
            {"method_name": "ft_transfer", "args": b64(json!({"receiver_id": DEPOSIT, "amount": "5"})), "deposit": "1", "gas": "1"},
        ]}});
        assert_eq!(
            PublicToConfidentialCall::from_kind(&wrap),
            Some(PublicToConfidentialCall {
                origin_asset: "nep141:wrap.near".into(),
                deposit_address: DEPOSIT.into(),
                amount_raw: 5,
            })
        );

        let ft = json!({"FunctionCall": {"receiver_id": "usdc.near", "actions": [
            {"method_name": "ft_transfer", "args": b64(json!({"receiver_id": DEPOSIT, "amount": "7"})), "deposit": "1", "gas": "1"},
        ]}});
        assert_eq!(
            PublicToConfidentialCall::from_kind(&ft).map(|c| c.origin_asset),
            Some("nep141:usdc.near".to_string())
        );

        let mt = json!({"FunctionCall": {"receiver_id": "intents.near", "actions": [
            {"method_name": "mt_transfer", "args": b64(json!({"receiver_id": DEPOSIT, "amount": "7", "token_id": "nep141:usdc.near"})), "deposit": "1", "gas": "1"},
        ]}});
        assert_eq!(
            PublicToConfidentialCall::from_kind(&mt).map(|c| c.origin_asset),
            Some("nep141:usdc.near".to_string())
        );
    }

    #[test]
    fn public_move_call_rejects_invalid_shapes() {
        let extra_action = json!({"FunctionCall": {"receiver_id": "usdc.near", "actions": [
            {"method_name": "ft_transfer", "args": b64(json!({"receiver_id": DEPOSIT, "amount": "7"})), "deposit": "1", "gas": "1"},
            {"method_name": "storage_deposit", "args": b64(json!({})), "deposit": "1", "gas": "1"},
        ]}});
        let wrap_mismatch = json!({"FunctionCall": {"receiver_id": "wrap.near", "actions": [
            {"method_name": "near_deposit", "args": b64(json!({})), "deposit": "4", "gas": "1"},
            {"method_name": "ft_transfer", "args": b64(json!({"receiver_id": DEPOSIT, "amount": "5"})), "deposit": "1", "gas": "1"},
        ]}});
        let bad_args = json!({"FunctionCall": {"receiver_id": "usdc.near", "actions": [
            {"method_name": "ft_transfer", "args": "not-base64", "deposit": "1", "gas": "1"},
        ]}});
        let zero = json!({"FunctionCall": {"receiver_id": "usdc.near", "actions": [
            {"method_name": "ft_transfer", "args": b64(json!({"receiver_id": DEPOSIT, "amount": "0"})), "deposit": "1", "gas": "1"},
        ]}});
        let transfer = json!({"Transfer": {"token_id": "", "receiver_id": DEPOSIT, "amount": "5"}});
        for kind in [extra_action, wrap_mismatch, bad_args, zero, transfer] {
            assert_eq!(PublicToConfidentialCall::from_kind(&kind), None);
        }
    }

    #[test]
    fn user_notes_reads_payment_memo() {
        let description = "* Proposal Action: transfer <br>* Notes: Invoice 1042";
        assert_eq!(
            user_notes_from_description(description).as_deref(),
            Some("Invoice 1042")
        );
    }

    #[test]
    fn user_notes_ignores_title() {
        let description = "* Title: Monthly payroll";
        assert_eq!(user_notes_from_description(description), None);
    }

    #[test]
    fn user_notes_keeps_swap_comment_and_drops_reminder() {
        let with_comment = "* Proposal Action: asset-exchange <br>* Notes: Rebalance USDC\n\n**Must be executed before 2026-01-01** for transferring tokens to 1Click's deposit address for swap execution.";
        assert_eq!(
            user_notes_from_description(with_comment).as_deref(),
            Some("Rebalance USDC")
        );

        let reminder_only = "* Proposal Action: asset-exchange <br>* Notes: **Must be executed before 2026-01-01** for transferring tokens to 1Click's deposit address for swap execution.";
        assert_eq!(user_notes_from_description(reminder_only), None);

        let placeholder = "* Proposal Action: confidential <br>* Notes: Confidential proposal via private intents. Details are hidden for privacy.";
        assert_eq!(user_notes_from_description(placeholder), None);
    }

    /// Regression test: `BatchPayment.recipient` was previously typed as `AccountId`,
    /// which caused deserialization to fail for Solana base58 addresses containing
    /// uppercase letters (e.g. "6ai1qQ7iFZ56SMztJSSQo5JbQYpEWm3YbenCU1pqvuKQ").
    ///
    /// This test calls the real NEAR mainnet RPC to verify that
    /// `fetch_batch_payment_list` correctly deserializes a batch that contains
    /// Solana addresses.  The batch was submitted before the contract fix and its
    /// data lives on mainnet, making it a perfect regression target.
    #[tokio::test]
    async fn test_fetch_batch_payment_list_with_solana_recipients() {
        let network = NetworkConfig::mainnet();
        // Lists from before the move live on the deprecated bulkpayment.near factory.
        let contract_id: AccountId = "bulkpayment.near".parse().unwrap();
        // This batch contains two Solana recipients and was previously unreachable
        // via the API due to the AccountId deserialization bug.
        let batch_id = "41a7f386b9590fc65a483e7789c9b59446356dc569426b423d96bb9f8a648693";

        let result = fetch_batch_payment_list(&network, batch_id, &contract_id).await;

        let response =
            result.expect("fetch_batch_payment_list should succeed for Solana recipients");

        assert_eq!(response.token_id, "nep141:sol.omft.near");
        assert_eq!(response.payments.len(), 2);
        for payment in &response.payments {
            assert_eq!(
                payment.recipient, "6ai1qQ7iFZ56SMztJSSQo5JbQYpEWm3YbenCU1pqvuKQ",
                "Solana base58 address must be returned verbatim"
            );
        }
    }
}
