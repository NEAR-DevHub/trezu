//! The relay request — its wire types, the typed view over a Sputnik DAO proposal
//! `kind`, and the parser that recovers the sponsored operation from a delegate
//! action.
//!
//! Two wire shapes carry the same intent:
//!
//! 1. **Direct NEP-366 meta-transaction** — the delegate action's inner
//!    `FunctionCall` actions call `add_proposal`/`act_proposal` on the
//!    `*.sputnik-dao.near` treasury directly.
//! 2. **`w_execute_signed` on a WalletContract** — the same calls live inside the
//!    wallet request; see [`wallet_contract`].
//!
//! A single relay is homogeneous: one `add_proposal`, or any number of
//! `act_proposal`. Mixing the two is rejected, and anything that is not an `add_proposal`/`act_proposal`
//! targeting the treasury is rejected too. (NEP-141 storage registrations are
//! derived and paid by the backend separately; they are never relayed as actions.)

mod wallet_contract;

use std::ops::Deref;

use axum::{Json, http::StatusCode};
use borsh::BorshDeserialize;
use near_api::{
    AccountId, NearGas, NearToken,
    types::{
        Action,
        json::{Base64VecU8, U128},
        transaction::{
            actions::FunctionCallAction,
            delegate_action::{NonDelegateAction, SignedDelegateAction},
        },
    },
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    handlers::{
        intents::confidential::submitter::extract_v1_signer_hash_from_kind,
        proposals::scraper::extract_from_description,
    },
    utils::api_error::ApiError,
};

// ─── Request / response DTOs ─────────────────────────────────────────────────────

/// Error returned by relay handlers.
pub type RelayError = ApiError;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RelayRequest {
    pub treasury_id: AccountId,
    /// DEPRECATED / IGNORED. Previously a client-supplied estimate of the DAO-contract
    /// storage a new `add_proposal` occupies, used to size the sponsor top-up. It is no
    /// longer trusted: the required storage is now derived server-side from the actual
    /// parsed proposal (see [`ParsedRelay::proposal_storage_bytes`]). Still accepted on
    /// the wire for backward compatibility, but never read.
    pub storage_bytes: U128,
    /// Base64-encoded borsh-serialized SignedDelegateAction.
    pub signed_delegate_action: Base64VecU8,
    /// Optional proposal type hint for metrics. Only set on the actual proposal call,
    /// NOT on helper calls like storage_deposit.
    /// "swap" → swap_proposals, "payment" → payment_proposals, "vote" → votes_casted,
    /// "confidential_transfer" and others → other_proposals_submitted.
    /// Absent/null → no metric recorded.
    #[serde(default)]
    pub proposal_type: Option<String>,
    /// True when a payment proposal recipient was selected from address book.
    /// Only set on the actual proposal call.
    #[serde(default)]
    pub address_book_payment: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RelayResponse {
    pub success: bool,
    /// Ids of the proposals created by an `add_proposal` relay, in submission
    /// order. Absent on vote relays.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proposal_ids: Option<Vec<u64>>,
    pub tx_hash: String,
}

/// Build the error for a relay step that failed before anything was broadcast.
///
/// `msg` is logged, never sent to the client: the frontend picks its copy from
/// the error code.
pub fn error_response(status: StatusCode, msg: impl Into<String>) -> RelayError {
    logged(ApiError::rejected_before_send(status), &msg.into())
}

/// The single choke point every relay failure flows through. Alertable failures
/// log at `error!`, which the tracing→Sentry bridge turns into an alert routed
/// to Telegram on `alert_priority:p1`; caller-caused ones log at `warn!` only,
/// so a bad request can't spam Sentry. The message is a field (not the log
/// message) so failures group by code, not by text.
pub fn logged(error: RelayError, msg: &str) -> RelayError {
    if error.is_alertable() {
        crate::error_event!(
            crate::error_event::ErrorCode::RelaySubmitFailed,
            status = %error.status,
            code = ?error.code,
            tx_hash = ?error.details.tx_hash,
            error = %msg
        );
    } else {
        tracing::warn!(
            status = %error.status,
            code = ?error.code,
            tx_hash = ?error.details.tx_hash,
            error = %msg,
            "relay request rejected"
        );
    }
    error
}

/// The success body, carrying the created proposal ids when the relay was an
/// `add_proposal`.
pub fn success_response(proposal_ids: Option<Vec<u64>>, tx_hash: String) -> Json<RelayResponse> {
    Json(RelayResponse {
        success: true,
        proposal_ids,
        tx_hash,
    })
}

// ─── Sputnik DAO proposal `kind` (typed, lenient) ────────────────────────────────
//
// A `kind` is externally tagged (`{"Transfer": {...}}` / `{"FunctionCall": {...}}`)
// and may use shapes we don't model (governance kinds) or sentinels we can't parse
// (native NEAR `token_id: ""`). Parsing is lenient: an unknown or invalid kind yields
// an empty `ProposalKind`, never an error — so a proposal is never rejected for a
// kind we don't introspect, and native-NEAR transfers simply imply no registration.

#[derive(Debug, Default, Deserialize)]
pub(crate) struct ProposalKind {
    #[serde(rename = "Transfer")]
    pub(crate) transfer: Option<TransferKind>,
    #[serde(rename = "FunctionCall")]
    pub(crate) function_call: Option<FunctionCallKind>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct TransferKind {
    // Native NEAR uses the sentinel token_id "", which is not a valid AccountId;
    // such transfers fail to deserialize and yield no registration (correct —
    // native NEAR needs none).
    pub(crate) token_id: AccountId,
    pub(crate) receiver_id: AccountId,
}

#[derive(Debug, Deserialize)]
pub(crate) struct FunctionCallKind {
    pub(crate) receiver_id: AccountId,
    #[serde(default)]
    pub(crate) actions: Vec<ProposalFunctionCall>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ProposalFunctionCall {
    pub(crate) method_name: String,
    /// Base64-encoded JSON args.
    #[serde(default)]
    pub(crate) args: String,
}

impl ProposalKind {
    /// Parse a raw `kind` value leniently: unknown or invalid kinds yield an empty
    /// `ProposalKind` rather than an error.
    pub(crate) fn from_value(kind: &Value) -> Self {
        serde_json::from_value(kind.clone()).unwrap_or_default()
    }
}

// ─── Parsed relay operation ──────────────────────────────────────────────────────

/// The sponsored operation of a single relay. Homogeneous by construction.
#[derive(Debug, Clone, PartialEq)]
pub enum RelayOperation {
    /// One `add_proposal` call (see [`validate_calls`]).
    AddProposals(Vec<ProposalInput>),
    /// One or more `act_proposal` (vote) calls.
    Votes(Vec<ActProposal>),
}

/// The on-chain transaction the sponsor will submit — and, by construction, all that
/// survives parsing of the raw delegate action. There is no way to reach back to the
/// pre-validation form.
#[derive(Debug)]
pub enum RelaySubmission {
    /// WalletContract `w_execute_signed`: the sponsor replays these prepared actions
    /// (deposits already set to the bounded bond) to the user's wallet contract.
    WalletContract(WalletReplay),
    /// NEP-366 meta-transaction: the sponsor wraps and relays the signed delegate
    /// action.
    MetaTransaction(MetaRelay),
}

/// How a meta-transaction is carried to the sponsor.
///
/// ed25519 and secp256k1 fit in near-api's `SignedDelegateAction`. An ML-DSA-65
/// key does not: near-api's public key is `Copy` and only knows those two
/// curves, so rebuilding the action would drop the signature. Those relays keep
/// the original bytes.
#[derive(Debug)]
pub enum MetaRelay {
    Supported(SignedDelegateAction),
    PostQuantum { sender_id: AccountId },
}

/// The sponsor-prepared replay of a `w_execute_signed` relay.
#[derive(Debug)]
pub struct WalletReplay {
    /// The user's wallet contract (the delegate action's receiver).
    pub wallet_account: AccountId,
    /// Outer `w_execute_signed` actions, with each deposit overridden to the
    /// sponsored inner bond (see [`wallet_contract::build_sponsored_actions`]).
    pub actions: Vec<Action>,
}

/// The result of parsing a relayed delegate action.
#[derive(Debug)]
pub struct ParsedRelay {
    pub treasury_id: AccountId,
    pub submission: RelaySubmission,
    pub operation: RelayOperation,
    /// Total NEAR attached across the sponsored calls (proposal bonds).
    pub attached_deposit: NearToken,
    /// Server-derived estimate of the DAO-contract storage (bytes) this relay
    /// occupies — `add_proposal` measured from the actual proposal args we
    /// received, plus a flat allowance per `act_proposal` (a vote writes the
    /// voter into the proposal's vote map and role counters) — never from a
    /// client-supplied number. Used to size (and cap) the sponsor storage top-up.
    pub proposal_storage_bytes: u128,
}

/// Conservative flat padding (bytes) added to the measured proposal args for
/// Sputnik's per-proposal overhead. The exact value isn't load-bearing: the
/// estimate is derived server-side (a client can't inflate the top-up) and
/// clamped to a hard maximum before any NEAR is fronted.
const PROPOSAL_STORAGE_BASE_BYTES: u128 = 64;
/// Flat per-vote allowance. Measured on mainnet: 18–20 bytes for a further
/// vote of a role, 80–85 bytes for a role's first vote (its `vote_counts`
/// entry is created too).
const VOTE_STORAGE_BYTES: u128 = 128;

/// The `proposal` argument of `add_proposal`. `kind` is kept as raw JSON because the
/// relay does not authorize on it — DAO permissions are enforced on-chain and via
/// the permission checks in [`super::access`].
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct ProposalInput {
    #[serde(default)]
    pub description: String,
    pub kind: Value,
}

/// The arguments of `act_proposal`.
#[derive(Debug, Clone, PartialEq)]
pub struct ActProposal {
    pub id: u64,
    pub action: String,
    /// Client-provided proposal `kind` echoed in the `act_proposal` args. Used only
    /// to surface confidential payload hashes, never for authorization.
    pub kind: Option<Value>,
}

impl RelayOperation {
    /// Proposal ids being approved (`VoteApprove`), in order. Empty for add relays.
    pub fn vote_approve_ids(&self) -> Vec<u64> {
        match self {
            RelayOperation::Votes(votes) => votes
                .iter()
                .filter(|vote| vote.action == "VoteApprove")
                .map(|vote| vote.id)
                .collect(),
            RelayOperation::AddProposals(_) => Vec::new(),
        }
    }

    /// The confidential `v1.signer` payload hash of each proposal being added,
    /// in order; `None` for a proposal that signs nothing. Empty for votes.
    pub fn new_proposal_payload_hashes(&self) -> Vec<Option<String>> {
        match self {
            RelayOperation::AddProposals(proposals) => proposals
                .iter()
                .map(|proposal| extract_v1_signer_hash_from_kind(&proposal.kind))
                .collect(),
            RelayOperation::Votes(_) => Vec::new(),
        }
    }

    /// Recipient payload hashes listed in the descriptions of the confidential
    /// bulk proposals being added (proposals that sign via `v1.signer`).
    /// Sizes the extra storage the sponsor fronts for them. Zero for votes.
    pub fn confidential_bulk_hash_count(&self) -> usize {
        let RelayOperation::AddProposals(proposals) = self else {
            return 0;
        };
        proposals
            .iter()
            .filter(|proposal| extract_v1_signer_hash_from_kind(&proposal.kind).is_some())
            .filter_map(|proposal| {
                extract_from_description(&proposal.description, "Payload Hashes")
            })
            .map(|csv| {
                csv.split(',')
                    .filter(|hash| {
                        let hash = hash.trim();
                        hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit())
                    })
                    .count()
            })
            .sum()
    }

    /// Confidential `v1.signer` payload hashes referenced by the votes, in order,
    /// each with the on-chain proposal id being voted on. A single relay can carry
    /// several (e.g. multiple confidential votes). Empty for add relays.
    pub fn confidential_payloads_with_ids(&self) -> Vec<(String, u64)> {
        match self {
            RelayOperation::Votes(votes) => votes
                .iter()
                .filter_map(|vote| {
                    vote.kind
                        .as_ref()
                        .and_then(extract_v1_signer_hash_from_kind)
                        .map(|hash| (hash, vote.id))
                })
                .collect(),
            RelayOperation::AddProposals(_) => Vec::new(),
        }
    }
}

/// Decode a relay body. ed25519 and secp256k1 stay on the near-api path. Key
/// type byte 2 is ML-DSA-65, which that decoder rejects; those bytes are read
/// with `near-primitives` instead.
pub fn parse_relay(treasury_id: AccountId, raw: &[u8]) -> Result<ParsedRelay, String> {
    match SignedDelegateAction::try_from_slice(raw) {
        Ok(signed) => parse_sponsored_proposals(treasury_id, signed),
        Err(error) if is_post_quantum_key(&error) => parse_post_quantum(treasury_id, raw),
        Err(error) => Err(format!("Invalid delegate action: {error}")),
    }
}

fn is_post_quantum_key(error: &impl std::fmt::Display) -> bool {
    // near-api's PublicKey borsh rejects any tag other than 0 (ed25519) and
    // 1 (secp256k1). Tag 2 is ML-DSA-65.
    error.to_string().contains("Invalid key type byte index: 2")
}

/// Parse a delegate action whose signer key near-api cannot represent.
fn parse_post_quantum(treasury_id: AccountId, raw: &[u8]) -> Result<ParsedRelay, String> {
    use near_primitives::action::delegate::SignedDelegateAction as ProtocolSigned;

    let signed = ProtocolSigned::try_from_slice(raw)
        .map_err(|error| format!("Invalid delegate action: {error}"))?;
    let near_actions = protocol_function_calls(&signed.delegate_action.actions)?;
    let (submission, calls) = if is_wallet_contract_shape(&near_actions) {
        // The passkey (or other wallet-contract) proof lives inside the call
        // args. The sponsor replays those calls and does not re-send this
        // outer signature.
        let calls = wallet_contract::collect_calls(&near_actions)?;
        let replay = WalletReplay {
            actions: wallet_contract::build_sponsored_actions(&near_actions)?,
            wallet_account: api_account(&signed.delegate_action.receiver_id)?,
        };
        (RelaySubmission::WalletContract(replay), calls)
    } else {
        // The user's ML-DSA signature covers these exact bytes. Rebuilding
        // them through near-api would change the signature, so keep the
        // original and only continue when they round-trip.
        let reserialized =
            borsh::to_vec(&signed).map_err(|error| format!("Invalid delegate action: {error}"))?;
        if reserialized.as_slice() != raw {
            return Err("Invalid delegate action: signed bytes did not round-trip".to_owned());
        }
        let calls = collect_direct_calls(
            &api_account(&signed.delegate_action.receiver_id)?,
            &near_actions,
        )?;
        (
            RelaySubmission::MetaTransaction(MetaRelay::PostQuantum {
                sender_id: api_account(&signed.delegate_action.sender_id)?,
            }),
            calls,
        )
    };
    let (operation, attached_deposit, proposal_storage_bytes) =
        validate_calls(&treasury_id, calls)?;
    Ok(ParsedRelay {
        treasury_id,
        submission,
        operation,
        attached_deposit,
        proposal_storage_bytes,
    })
}

fn api_account(id: &near_primitives::types::AccountId) -> Result<AccountId, String> {
    id.as_str()
        .parse()
        .map_err(|error| format!("Invalid account id '{id}': {error}"))
}

fn protocol_function_calls(
    actions: &[near_primitives::action::delegate::NonDelegateAction],
) -> Result<Vec<NonDelegateAction>, String> {
    actions
        .iter()
        .map(
            |action| match near_primitives::action::Action::from(action.clone()) {
                near_primitives::action::Action::FunctionCall(call) => NonDelegateAction::try_from(
                    Action::FunctionCall(Box::new(FunctionCallAction {
                        method_name: call.method_name.clone(),
                        args: call.args.clone(),
                        gas: NearGas::from_gas(call.gas.as_gas()),
                        deposit: NearToken::from_yoctonear(call.deposit.as_yoctonear()),
                    })),
                )
                .map_err(|_| "Delegate action contains a nested delegate action".to_owned()),
                _ => Err("Delegate action contains a non-FunctionCall action".to_owned()),
            },
        )
        .collect()
}

/// Consume the treasury id and a relayed delegate action into the operation to
/// sponsor and the on-chain submission ([`RelaySubmission`]), rejecting anything that
/// is not a homogeneous set of `add_proposal`/`act_proposal` calls targeting the
/// treasury.
///
/// Consuming the inputs means the caller cannot reach back to the raw,
/// pre-validation form: a `w_execute_signed` relay keeps only its sponsor-prepared
/// replay actions, while a meta-transaction keeps the original action to wrap.
pub fn parse_sponsored_proposals(
    treasury_id: AccountId,
    signed_delegate_action: SignedDelegateAction,
) -> Result<ParsedRelay, String> {
    let delegate_action = &signed_delegate_action.delegate_action;
    let (submission, calls) = if is_wallet_contract_shape(&delegate_action.actions) {
        let calls = wallet_contract::collect_calls(&delegate_action.actions)?;
        let replay = WalletReplay {
            actions: wallet_contract::build_sponsored_actions(&delegate_action.actions)?,
            wallet_account: delegate_action.receiver_id.clone(),
        };
        (RelaySubmission::WalletContract(replay), calls)
    } else {
        let calls = collect_direct_calls(&delegate_action.receiver_id, &delegate_action.actions)?;
        (
            RelaySubmission::MetaTransaction(MetaRelay::Supported(signed_delegate_action)),
            calls,
        )
    };
    let (operation, attached_deposit, proposal_storage_bytes) =
        validate_calls(&treasury_id, calls)?;
    Ok(ParsedRelay {
        treasury_id,
        submission,
        operation,
        attached_deposit,
        proposal_storage_bytes,
    })
}

/// A relay is WalletContract-shaped when its actions call `w_execute_signed`. We peek
/// the first action to route; [`wallet_contract::collect_calls`] then validates
/// every action (via `as_w_execute_call`), rejecting a mixed delegate action.
fn is_wallet_contract_shape(actions: &[NonDelegateAction]) -> bool {
    matches!(
        actions.first().map(Deref::deref),
        Some(Action::FunctionCall(fc)) if fc.method_name == "w_execute_signed"
    )
}

/// A single contract call extracted from either wire shape, normalized so the two
/// flows validate identically.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct DaoCall {
    pub(crate) receiver_id: AccountId,
    pub(crate) method_name: String,
    /// Raw JSON argument bytes.
    pub(crate) args: Vec<u8>,
    pub(crate) deposit: NearToken,
}

/// Direct meta-transaction: every inner action must be a `FunctionCall`. They all
/// share the delegate action's single `receiver_id`, which [`validate_calls`] then
/// pins to the treasury.
fn collect_direct_calls(
    receiver_id: &AccountId,
    actions: &[NonDelegateAction],
) -> Result<Vec<DaoCall>, String> {
    actions
        .iter()
        .map(|action| match action.deref() {
            Action::FunctionCall(fc) => Ok(DaoCall {
                receiver_id: receiver_id.clone(),
                method_name: fc.method_name.clone(),
                args: fc.args.clone(),
                deposit: fc.deposit,
            }),
            _ => Err("Delegate action contains a non-FunctionCall action".to_owned()),
        })
        .collect()
}

/// Validate the normalized calls: each must target the treasury and be an
/// `add_proposal`/`act_proposal`, and the relay must be homogeneous (all of one
/// kind). Returns the sponsored operation plus the total attached deposit.
fn validate_calls(
    treasury_id: &AccountId,
    calls: Vec<DaoCall>,
) -> Result<(RelayOperation, NearToken, u128), String> {
    if calls.is_empty() {
        return Err("Delegate action contains no sponsorable proposal calls".to_owned());
    }

    let mut add_proposals = Vec::new();
    let mut votes = Vec::new();
    let mut attached_deposit = NearToken::from_near(0);
    let mut proposal_storage_bytes: u128 = 0;
    for call in calls {
        if &call.receiver_id != treasury_id {
            return Err(format!(
                "Proposal call targets '{}', but only the treasury '{}' may be sponsored",
                call.receiver_id, treasury_id
            ));
        }
        attached_deposit = attached_deposit.saturating_add(call.deposit);
        match call.method_name.as_str() {
            "add_proposal" => {
                // Size the sponsored storage top-up from the actual proposal args we
                // received (fixed overhead + payload bytes), not a client-supplied
                // number. Saturating so a pathological args length can't overflow;
                // the value is clamped to a hard maximum before any NEAR is fronted.
                proposal_storage_bytes = proposal_storage_bytes
                    .saturating_add(PROPOSAL_STORAGE_BASE_BYTES)
                    .saturating_add(call.args.len() as u128);
                add_proposals.push(parse_add_proposal(&call)?);
            }
            "act_proposal" => {
                proposal_storage_bytes = proposal_storage_bytes.saturating_add(VOTE_STORAGE_BYTES);
                votes.push(parse_act_proposal(&call)?);
            }
            other => {
                return Err(format!(
                    "Unsupported relayed method '{}' (only add_proposal/act_proposal are sponsored)",
                    other
                ));
            }
        }
    }

    let operation = match (add_proposals.is_empty(), votes.is_empty()) {
        // Our apps add one proposal per transaction. Batches are only seen from
        // abusers packing many proposals into one sponsored relay.
        (false, true) if add_proposals.len() > 1 => {
            return Err("A relay may add only one proposal".to_owned());
        }
        (false, true) => RelayOperation::AddProposals(add_proposals),
        (true, false) => RelayOperation::Votes(votes),
        // Both non-empty: a mix. (Both empty is impossible — calls is non-empty and
        // every call is one kind or the other.)
        _ => {
            return Err(
                "A relay must contain only add_proposal or only act_proposal calls, not a mix"
                    .to_owned(),
            );
        }
    };

    Ok((operation, attached_deposit, proposal_storage_bytes))
}

fn parse_add_proposal(call: &DaoCall) -> Result<ProposalInput, String> {
    let args: AddProposalArgs = serde_json::from_slice(&call.args)
        .map_err(|e| format!("Invalid add_proposal args: {}", e))?;
    // A function-call proposal without actions does nothing when approved.
    if ProposalKind::from_value(&args.proposal.kind)
        .function_call
        .is_some_and(|call| call.actions.is_empty())
    {
        return Err("A function-call proposal must have at least one action".to_owned());
    }
    Ok(args.proposal)
}

fn parse_act_proposal(call: &DaoCall) -> Result<ActProposal, String> {
    let args: ActProposalArgs = serde_json::from_slice(&call.args)
        .map_err(|e| format!("Invalid act_proposal args: {}", e))?;
    Ok(ActProposal {
        id: args.id,
        action: args.action,
        kind: args.proposal,
    })
}

#[derive(Deserialize)]
struct AddProposalArgs {
    proposal: ProposalInput,
}

#[derive(Deserialize)]
struct ActProposalArgs {
    id: u64,
    action: String,
    #[serde(default)]
    proposal: Option<Value>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use borsh::BorshDeserialize;
    use serde_json::json;

    const TREASURY: &str = "dao.sputnik-dao.near";

    fn acc(s: &str) -> AccountId {
        s.parse().unwrap()
    }

    fn b64(value: &Value) -> String {
        use base64::Engine as _;
        base64::engine::general_purpose::STANDARD.encode(serde_json::to_vec(value).unwrap())
    }

    fn add_call(treasury: &str, kind: Value, deposit_yocto: u128) -> DaoCall {
        DaoCall {
            receiver_id: acc(treasury),
            method_name: "add_proposal".to_owned(),
            args: serde_json::to_vec(&json!({
                "proposal": { "description": "d", "kind": kind }
            }))
            .unwrap(),
            deposit: NearToken::from_yoctonear(deposit_yocto),
        }
    }

    fn act_call(treasury: &str, id: u64, action: &str, kind: Option<Value>) -> DaoCall {
        let mut args = json!({ "id": id, "action": action });
        if let Some(kind) = kind {
            args["proposal"] = kind;
        }
        DaoCall {
            receiver_id: acc(treasury),
            method_name: "act_proposal".to_owned(),
            args: serde_json::to_vec(&args).unwrap(),
            deposit: NearToken::from_near(0),
        }
    }

    fn transfer_kind() -> Value {
        json!({ "Transfer": { "token_id": "", "receiver_id": "bob.near", "amount": "1" } })
    }

    #[test]
    fn validates_add_proposals_and_sums_deposit() {
        let (operation, attached_deposit, storage_bytes) = validate_calls(
            &acc(TREASURY),
            vec![add_call(TREASURY, transfer_kind(), 100)],
        )
        .unwrap();
        match operation {
            RelayOperation::AddProposals(ref inputs) => assert_eq!(inputs.len(), 1),
            other => panic!("expected AddProposals, got {other:?}"),
        }
        assert_eq!(attached_deposit, NearToken::from_yoctonear(100));
        // Storage is derived from the actual proposal args (base overhead + args len),
        // never zero for an add and never a client-supplied number.
        assert!(storage_bytes > PROPOSAL_STORAGE_BASE_BYTES);
    }

    #[test]
    fn derives_storage_bytes_from_proposal_and_ignores_client() {
        // A larger proposal payload yields a larger derived storage estimate, and a
        // vote-only relay derives a flat allowance per vote. Neither reads any
        // client-provided value.
        let small = validate_calls(&acc(TREASURY), vec![add_call(TREASURY, transfer_kind(), 0)])
            .unwrap()
            .2;
        let big_kind = json!({
            "Transfer": { "token_id": "", "receiver_id": "bob.near", "amount": "1",
                "extra": "x".repeat(500) }
        });
        let big = validate_calls(&acc(TREASURY), vec![add_call(TREASURY, big_kind, 0)])
            .unwrap()
            .2;
        assert!(
            big > small,
            "bigger proposal must derive bigger storage: {big} vs {small}"
        );

        let votes = validate_calls(
            &acc(TREASURY),
            vec![
                act_call(TREASURY, 1, "VoteApprove", None),
                act_call(TREASURY, 2, "VoteReject", None),
            ],
        )
        .unwrap()
        .2;
        assert_eq!(votes, 2 * VOTE_STORAGE_BYTES, "flat allowance per vote");
    }

    #[test]
    fn extracts_vote_approve_ids() {
        let calls = vec![
            act_call(TREASURY, 7, "VoteApprove", None),
            act_call(TREASURY, 8, "VoteReject", None),
            act_call(TREASURY, 9, "VoteApprove", None),
        ];
        let (operation, _, _) = validate_calls(&acc(TREASURY), calls).unwrap();
        assert_eq!(operation.vote_approve_ids(), vec![7, 9]);
    }

    #[test]
    fn extracts_multiple_confidential_hashes() {
        let v1_kind = |hash: &str| {
            json!({
                "FunctionCall": {
                    "receiver_id": "v1.signer",
                    "actions": [{
                        "method_name": "sign",
                        "args": b64(&json!({ "request": { "payload_v2": { "Eddsa": hash } } })),
                    }]
                }
            })
        };
        let calls = vec![
            act_call(TREASURY, 1, "VoteApprove", Some(v1_kind("aaaa"))),
            act_call(TREASURY, 2, "VoteApprove", Some(v1_kind("bbbb"))),
        ];
        let (operation, _, _) = validate_calls(&acc(TREASURY), calls).unwrap();
        assert_eq!(
            operation.confidential_payloads_with_ids(),
            vec![("aaaa".to_owned(), 1), ("bbbb".to_owned(), 2)]
        );
    }

    #[test]
    fn counts_bulk_hashes_only_on_confidential_proposals() {
        let signer_kind = json!({
            "FunctionCall": {
                "receiver_id": "v1.signer",
                "actions": [{
                    "method_name": "sign",
                    "args": b64(&json!({ "request": { "payload_v2": { "Eddsa": "ab" } } })),
                }]
            }
        });
        let description = format!(
            "* Proposal Action: confidential <br>* Payload Hashes: {},{}, not-a-hash ,{} <br>* Notes: x",
            "a".repeat(64),
            "b".repeat(64),
            "c".repeat(63),
        );
        let proposal = |kind: Value| ProposalInput {
            description: description.clone(),
            kind,
        };

        let bulk = RelayOperation::AddProposals(vec![proposal(signer_kind.clone())]);
        assert_eq!(
            bulk.confidential_bulk_hash_count(),
            2,
            "only valid hashes count"
        );

        let plain = RelayOperation::AddProposals(vec![proposal(json!("Vote"))]);
        assert_eq!(
            plain.confidential_bulk_hash_count(),
            0,
            "hashes in a non-confidential proposal earn no allowance"
        );

        let votes = RelayOperation::Votes(vec![]);
        assert_eq!(votes.confidential_bulk_hash_count(), 0);
    }

    #[test]
    fn rejects_mixed_add_and_act() {
        let calls = vec![
            add_call(TREASURY, transfer_kind(), 0),
            act_call(TREASURY, 1, "VoteApprove", None),
        ];
        let err = validate_calls(&acc(TREASURY), calls).unwrap_err();
        assert!(
            err.contains("only add_proposal or only act_proposal"),
            "{err}"
        );
    }

    #[test]
    fn rejects_more_than_one_proposal() {
        let calls = vec![
            add_call(TREASURY, transfer_kind(), 0),
            add_call(TREASURY, transfer_kind(), 0),
        ];
        let err = validate_calls(&acc(TREASURY), calls).unwrap_err();
        assert!(err.contains("only one proposal"), "{err}");
    }

    #[test]
    fn rejects_a_function_call_proposal_without_actions() {
        let empty = json!({ "FunctionCall": { "receiver_id": TREASURY, "actions": [] } });
        let err = validate_calls(&acc(TREASURY), vec![add_call(TREASURY, empty, 0)]).unwrap_err();
        assert!(err.contains("at least one action"), "{err}");
    }

    #[test]
    fn rejects_non_proposal_method() {
        let call = DaoCall {
            receiver_id: acc(TREASURY),
            method_name: "storage_deposit".to_owned(),
            args: b"{}".to_vec(),
            deposit: NearToken::from_near(0),
        };
        let err = validate_calls(&acc(TREASURY), vec![call]).unwrap_err();
        assert!(err.contains("Unsupported relayed method"), "{err}");
    }

    #[test]
    fn rejects_call_to_other_receiver() {
        let err = validate_calls(
            &acc(TREASURY),
            vec![add_call("evil.near", transfer_kind(), 0)],
        )
        .unwrap_err();
        assert!(err.contains("only the treasury"), "{err}");
    }

    fn mldsa_delegate(method_name: &str, args: Vec<u8>) -> Vec<u8> {
        use near_crypto::{KeyType, PublicKey, Signature};
        use near_primitives::action::delegate::{
            DelegateAction, NonDelegateAction as ProtocolNonDelegate, SignedDelegateAction,
        };
        use near_primitives::action::{Action as ProtocolAction, FunctionCallAction};

        let call = ProtocolNonDelegate::try_from(ProtocolAction::FunctionCall(Box::new(
            FunctionCallAction {
                method_name: method_name.to_owned(),
                args,
                gas: near_primitives::gas::Gas::from_gas(10),
                deposit: NearToken::from_yoctonear(0),
            },
        )))
        .expect("function call is not a delegate");
        let signed = SignedDelegateAction {
            delegate_action: DelegateAction {
                sender_id: "user.near".parse().unwrap(),
                receiver_id: TREASURY.parse().unwrap(),
                actions: vec![call],
                nonce: 1,
                max_block_height: 100,
                public_key: PublicKey::empty(KeyType::MLDSA65),
            },
            signature: Signature::empty(KeyType::MLDSA65),
        };
        borsh::to_vec(&signed).unwrap()
    }

    #[test]
    fn ml_dsa_delegate_is_kept_as_original_bytes() {
        let args = serde_json::to_vec(&json!({
            "proposal": { "description": "d", "kind": { "Transfer": {} } }
        }))
        .unwrap();
        let raw = mldsa_delegate("add_proposal", args);
        let err = SignedDelegateAction::try_from_slice(&raw).unwrap_err();
        assert!(
            is_post_quantum_key(&err),
            "near-api should reject the ML-DSA key, got {err}"
        );

        let parsed = parse_relay(acc(TREASURY), &raw).expect("ml-dsa relay parses");
        match parsed.submission {
            RelaySubmission::MetaTransaction(MetaRelay::PostQuantum { sender_id }) => {
                assert_eq!(sender_id.as_str(), "user.near");
            }
            other => panic!("expected a post-quantum relay, got {other:?}"),
        }
        assert!(matches!(parsed.operation, RelayOperation::AddProposals(_)));
    }

    #[test]
    fn ed25519_delegate_stays_on_the_near_api_path() {
        use near_crypto::{KeyType, PublicKey, Signature};
        use near_primitives::action::delegate::{
            DelegateAction, NonDelegateAction as ProtocolNonDelegate, SignedDelegateAction,
        };
        use near_primitives::action::{Action as ProtocolAction, FunctionCallAction};

        let call = ProtocolNonDelegate::try_from(ProtocolAction::FunctionCall(Box::new(
            FunctionCallAction {
                method_name: "add_proposal".to_owned(),
                args: serde_json::to_vec(&json!({
                    "proposal": { "description": "d", "kind": { "Transfer": {} } }
                }))
                .unwrap(),
                gas: near_primitives::gas::Gas::from_gas(10),
                deposit: NearToken::from_yoctonear(0),
            },
        )))
        .unwrap();
        let signed = SignedDelegateAction {
            delegate_action: DelegateAction {
                sender_id: "user.near".parse().unwrap(),
                receiver_id: TREASURY.parse().unwrap(),
                actions: vec![call],
                nonce: 1,
                max_block_height: 100,
                public_key: PublicKey::empty(KeyType::ED25519),
            },
            signature: Signature::empty(KeyType::ED25519),
        };
        let raw = borsh::to_vec(&signed).unwrap();
        let parsed = parse_relay(acc(TREASURY), &raw).expect("ed25519 relay parses");
        assert!(matches!(
            parsed.submission,
            RelaySubmission::MetaTransaction(MetaRelay::Supported(_))
        ));
    }
}
