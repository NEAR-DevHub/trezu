//! Backend-driven NEP-141 `storage_deposit` handling for relayed approvals.
//!
//! When an approving vote (`act_proposal` with `VoteApprove`) is relayed, the
//! backend inspects the on-chain proposal kind, derives which accounts need to
//! be registered on which token contracts, and performs the `storage_deposit`
//! calls itself (signed and paid by the sponsor) before the vote executes the
//! transfer. The sponsor only pays when the token contract is on the
//! [`super::allowlist`]; other tokens are registered by a `storage_deposit`
//! action inside the proposal, paid from the treasury.
//!
//! Derivation uses ONLY the authoritative on-chain proposal kind (fetched via
//! `get_proposal`) — never the proposal description.

use std::collections::HashSet;
use std::sync::Arc;

use base64::Engine as _;
use near_api::{AccountId, NearGas, NearToken};
use serde::Deserialize;
use serde::de::DeserializeOwned;

use crate::{
    AppState,
    handlers::{
        proposals::scraper::{
            fetch_batch_payment_list, fetch_proposal, is_known_bulk_contract, is_valid_list_id,
        },
        relay::parse::ProposalKind,
    },
    utils::contract_read_error::ContractReadError,
};

/// Standard NEP-141 registration cost (0.00125 NEAR). The contract refunds any
/// excess, and `registration_only: true` is a no-op when already registered.
pub(crate) const STORAGE_DEPOSIT_AMOUNT: NearToken = NearToken::from_micronear(1250);
pub(crate) const STORAGE_DEPOSIT_GAS: NearGas = NearGas::from_tgas(30);
/// Upper bound on registrations performed for a single approval. Bulk payment
/// lists are capped well under this on the contract side; this is a backstop.
pub(crate) const MAX_STORAGE_DEPOSITS: usize = 200;

/// A single account that must be registered on a token contract.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct Registration {
    pub(crate) account_id: AccountId,
    pub(crate) token_id: AccountId,
}

// ─── Typed views over the on-chain action args ──────────────────────────────────
//
// The proposal `kind` itself is modelled by the shared `sputnik::ProposalKind`.

#[derive(Debug, Deserialize)]
struct FtTransferArgs {
    receiver_id: AccountId,
}

#[derive(Debug, Deserialize)]
struct FtTransferCallArgs {
    receiver_id: AccountId,
    #[serde(default)]
    msg: String,
}

#[derive(Debug, Deserialize)]
struct MtTransferCallArgs {
    receiver_id: AccountId,
    /// Intents asset id, e.g. `nep141:usdc.near` — not a bare AccountId.
    token_id: String,
    #[serde(default)]
    msg: String,
}

fn is_native_token(token_id: &str) -> bool {
    token_id.is_empty() || token_id.eq_ignore_ascii_case("near")
}

/// Extract the NEP-141 contract id from an Intents asset id
/// (`nep141:<contract>` or `nep245:<contract>:<token>`).
fn extract_intents_contract(asset_id: &str) -> Option<&str> {
    asset_id.strip_prefix("nep141:").or_else(|| {
        asset_id
            .strip_prefix("nep245:")
            .and_then(|s| s.split(":").next())
    })
}

/// Decode base64-encoded JSON action args into a typed struct.
fn decode_args<T: DeserializeOwned>(encoded: &str) -> Option<T> {
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// A bulk payment list whose recipients must be registered on `token`.
struct BulkList {
    /// The bulk-payment contract the proposal funds; the list lives there.
    contract: AccountId,
    token: AccountId,
    list_id: String,
}

/// Result of classifying a proposal kind: directly-known targets plus any bulk
/// lists whose recipients still need to be resolved over the network.
/// Targets are deduplicated via the `HashSet` as they are collected.
#[derive(Default)]
struct ClassifiedTargets {
    direct: HashSet<Registration>,
    bulk_lists: Vec<BulkList>,
}

/// A proposal or bulk-list read that failed for a reason worth retrying. The
/// targets are unknown, so an approving vote must not be relayed on it.
#[derive(Debug)]
pub(crate) struct TargetLookupFailed(pub String);

/// Fetch a proposal by id and derive its storage-deposit targets. A contract
/// answer that the proposal or list does not exist yields no targets (the
/// chain rejects the vote itself); a provider failure is an error.
#[tracing::instrument(
    level = "debug",
    skip_all,
    fields(treasury_id = %treasury_id, proposal_id = proposal_id)
)]
pub(crate) async fn derive_targets_for_proposal(
    state: &Arc<AppState>,
    treasury_id: &AccountId,
    proposal_id: u64,
) -> Result<HashSet<Registration>, TargetLookupFailed> {
    let proposal = match fetch_proposal(&state.network, treasury_id, proposal_id).await {
        Ok(proposal) => proposal,
        Err(e) => {
            let message = format!("failed to fetch proposal {proposal_id} for {treasury_id}: {e}");
            tracing::warn!("{message}");
            if ContractReadError::from(e).is_client_error() {
                return Ok(HashSet::new());
            }
            return Err(TargetLookupFailed(message));
        }
    };

    let ClassifiedTargets {
        mut direct,
        bulk_lists,
    } = classify_kind(&proposal.kind, treasury_id);

    // Expand each bulk list's recipients via the on-chain list, read from
    // the contract the proposal funds.
    for BulkList {
        contract,
        token,
        list_id,
    } in bulk_lists
    {
        match fetch_batch_payment_list(&state.network, &list_id, &contract).await {
            Ok(list) => {
                for payment in list.payments {
                    // Non-NEAR (cross-chain) recipients can't be NEP-141 registered.
                    if let Ok(account_id) = payment.recipient.parse::<AccountId>() {
                        direct.insert(Registration {
                            account_id,
                            token_id: token.clone(),
                        });
                    }
                }
            }
            Err(e) => {
                let message = format!("failed to fetch bulk list {list_id}: {e}");
                tracing::warn!("{message}");
                if !ContractReadError::from(e).is_client_error() {
                    return Err(TargetLookupFailed(message));
                }
            }
        }
    }

    Ok(direct)
}

/// Classify a proposal's on-chain `kind` into storage-deposit targets, without
/// any network access. Bulk recipient lists are returned for later expansion.
///
/// Only these shapes register anything (everything else → none):
/// - `Transfer { token_id, receiver_id }` with a non-native token.
/// - `FunctionCall` actions `ft_transfer` / `ft_transfer_call` (with a bulk
///   special case that registers the bulk contract and expands recipients).
/// - `FunctionCall` action `mt_transfer_call` to the bulk contract when the
///   intents `token_id` is a `nep141:` asset.
/// - `FunctionCall` action `near_deposit` (native NEAR wrap) → register the
///   treasury itself on the wrap contract, otherwise `near_deposit` deducts
///   the registration cost from the attached deposit and a batched
///   `ft_transfer` of the full amount overdraws the wNEAR balance.
fn classify_kind(kind: &serde_json::Value, treasury_id: &AccountId) -> ClassifiedTargets {
    let mut classified = ClassifiedTargets::default();

    let kind = ProposalKind::from_value(kind);

    // Sputnik native `Transfer` kind (the main direct-FT-payment path).
    if let Some(transfer) = kind.transfer {
        if !is_native_token(transfer.token_id.as_str()) {
            classified.direct.insert(Registration {
                account_id: transfer.receiver_id,
                token_id: transfer.token_id,
            });
        }
        return classified;
    }

    let Some(func_call) = kind.function_call else {
        return classified;
    };

    for action in &func_call.actions {
        match action.method_name.as_str() {
            // `near_deposit` (wrap.near) → register the treasury itself, so
            // the wrap credits the full attached deposit instead of spending
            // 0.00125 NEAR of it on first-time storage registration.
            "near_deposit" => {
                classified.direct.insert(Registration {
                    account_id: treasury_id.clone(),
                    token_id: func_call.receiver_id.clone(),
                });
            }
            // `ft_transfer` on a token contract → register the recipient on it.
            "ft_transfer" => {
                if let Some(args) = decode_args::<FtTransferArgs>(&action.args) {
                    classified.direct.insert(Registration {
                        account_id: args.receiver_id,
                        token_id: func_call.receiver_id.clone(),
                    });
                }
            }
            // `ft_transfer_call` on a token contract. Funding a list on a
            // known bulk contract → register it + every NEAR recipient;
            // otherwise → register the call's receiver.
            "ft_transfer_call" => {
                let Some(args) = decode_args::<FtTransferCallArgs>(&action.args) else {
                    continue;
                };
                let token_id = func_call.receiver_id.clone();
                if is_valid_list_id(&args.msg) && is_known_bulk_contract(args.receiver_id.as_str())
                {
                    classified.push_bulk(args.receiver_id, token_id, args.msg);
                } else {
                    classified.direct.insert(Registration {
                        account_id: args.receiver_id,
                        token_id,
                    });
                }
            }
            // Intents bulk payment: `mt_transfer_call` funding a bulk list on
            // `intents.near`, where the underlying token is a `nep141:` asset.
            "mt_transfer_call" => {
                let Some(args) = decode_args::<MtTransferCallArgs>(&action.args) else {
                    continue;
                };
                if !is_valid_list_id(&args.msg)
                    || !is_known_bulk_contract(args.receiver_id.as_str())
                {
                    continue;
                }
                let Some(contract) = extract_intents_contract(&args.token_id) else {
                    continue;
                };
                let Ok(token_id) = contract.parse::<AccountId>() else {
                    continue;
                };
                classified.push_bulk(args.receiver_id, token_id, args.msg);
            }
            _ => {}
        }
    }

    classified
}

impl ClassifiedTargets {
    /// Register the bulk payment contract on `token` and queue its recipient
    /// list (identified by `list_id`) for expansion.
    fn push_bulk(&mut self, bulk_contract: AccountId, token: AccountId, list_id: String) {
        self.direct.insert(Registration {
            account_id: bulk_contract.clone(),
            token_id: token.clone(),
        });
        self.bulk_lists.push(BulkList {
            contract: bulk_contract,
            token,
            list_id,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Well-formed list ids (64 hex chars, as the bulk contract requires).
    const LIST_7: &str = "7777777777777777777777777777777777777777777777777777777777777777";
    const LIST_9: &str = "9999999999999999999999999999999999999999999999999999999999999999";

    fn treasury() -> AccountId {
        "mydao.sputnik-dao.near".parse().unwrap()
    }

    fn acc(s: &str) -> AccountId {
        s.parse().unwrap()
    }

    fn reg(account: &str, token: &str) -> Registration {
        Registration {
            account_id: acc(account),
            token_id: acc(token),
        }
    }

    fn regs(items: &[(&str, &str)]) -> HashSet<Registration> {
        items.iter().map(|(a, t)| reg(a, t)).collect()
    }

    /// Build a FunctionCall action with base64-encoded JSON args.
    fn fc_action(method: &str, args: serde_json::Value) -> serde_json::Value {
        let encoded =
            base64::engine::general_purpose::STANDARD.encode(serde_json::to_vec(&args).unwrap());
        json!({ "method_name": method, "args": encoded })
    }

    fn function_call_kind(receiver: &str, actions: Vec<serde_json::Value>) -> serde_json::Value {
        json!({ "FunctionCall": { "receiver_id": receiver, "actions": actions } })
    }

    #[test]
    fn transfer_ft_registers_recipient() {
        let kind = json!({ "Transfer": { "token_id": "usdc.near", "receiver_id": "alice.near" } });
        let out = classify_kind(&kind, &treasury());
        assert_eq!(out.direct, regs(&[("alice.near", "usdc.near")]));
        assert!(out.bulk_lists.is_empty());
    }

    #[test]
    fn transfer_native_registers_nothing() {
        let kind = json!({ "Transfer": { "token_id": "", "receiver_id": "alice.near" } });
        let out = classify_kind(&kind, &treasury());
        assert!(out.direct.is_empty());

        let kind = json!({ "Transfer": { "token_id": "near", "receiver_id": "alice.near" } });
        assert!(classify_kind(&kind, &treasury()).direct.is_empty());
    }

    #[test]
    fn ft_transfer_registers_receiver_on_token() {
        let kind = function_call_kind(
            "usdc.near",
            vec![fc_action(
                "ft_transfer",
                json!({ "receiver_id": "deposit.near", "amount": "5" }),
            )],
        );
        let out = classify_kind(&kind, &treasury());
        assert_eq!(out.direct, regs(&[("deposit.near", "usdc.near")]));
        assert!(out.bulk_lists.is_empty());
    }

    #[test]
    fn near_deposit_plus_ft_transfer_registers_treasury_and_transfer_receiver() {
        // Native NEAR via intents/exchange: near_deposit registers the treasury
        // itself (so the wrap credits the full attached amount), ft_transfer
        // covers the deposit address.
        let kind = function_call_kind(
            "wrap.near",
            vec![
                fc_action("near_deposit", json!({})),
                fc_action(
                    "ft_transfer",
                    json!({ "receiver_id": "1click.near", "amount": "5" }),
                ),
            ],
        );
        let out = classify_kind(&kind, &treasury());
        assert_eq!(
            out.direct,
            regs(&[
                ("1click.near", "wrap.near"),
                ("mydao.sputnik-dao.near", "wrap.near"),
            ])
        );
    }

    #[test]
    fn near_deposit_only_registers_treasury() {
        // Pure wrap proposal (NEAR -> wNEAR): the treasury must be registered
        // so near_deposit does not spend part of the attached deposit.
        let kind = function_call_kind("wrap.near", vec![fc_action("near_deposit", json!({}))]);
        let out = classify_kind(&kind, &treasury());
        assert_eq!(out.direct, regs(&[("mydao.sputnik-dao.near", "wrap.near")]));
        assert!(out.bulk_lists.is_empty());
    }

    #[test]
    fn ft_transfer_call_non_bulk_registers_receiver() {
        let kind = function_call_kind(
            "usdc.near",
            vec![fc_action(
                "ft_transfer_call",
                json!({ "receiver_id": "somecontract.near", "amount": "5", "msg": "x" }),
            )],
        );
        let out = classify_kind(&kind, &treasury());
        assert_eq!(out.direct, regs(&[("somecontract.near", "usdc.near")]));
        assert!(out.bulk_lists.is_empty());
    }

    #[test]
    fn ft_transfer_call_bulk_registers_contract_and_queues_list() {
        let kind = function_call_kind(
            "usdc.near",
            vec![fc_action(
                "ft_transfer_call",
                json!({ "receiver_id": "bulk-helper.near", "amount": "5", "msg": LIST_7 }),
            )],
        );
        let out = classify_kind(&kind, &treasury());
        assert_eq!(out.direct, regs(&[("bulk-helper.near", "usdc.near")]));
        assert_eq!(out.bulk_lists.len(), 1);
        assert_eq!(out.bulk_lists[0].token, acc("usdc.near"));
        assert_eq!(out.bulk_lists[0].contract, acc("bulk-helper.near"));
        assert_eq!(out.bulk_lists[0].list_id, LIST_7);
    }

    #[test]
    fn mt_transfer_call_bulk_nep141_strips_prefix() {
        let kind = function_call_kind(
            "intents.near",
            vec![fc_action(
                "mt_transfer_call",
                json!({
                    "receiver_id": "bulk-helper.near",
                    "token_id": "nep141:usdt.tether-token.near",
                    "amount": "5",
                    "msg": LIST_9
                }),
            )],
        );
        let out = classify_kind(&kind, &treasury());
        assert_eq!(
            out.direct,
            regs(&[("bulk-helper.near", "usdt.tether-token.near")])
        );
        assert_eq!(out.bulk_lists.len(), 1);
        assert_eq!(out.bulk_lists[0].token, acc("usdt.tether-token.near"));
        assert_eq!(out.bulk_lists[0].list_id, LIST_9);
    }

    /// A list funded on the deprecated `bulkpayment.near` factory registers
    /// and expands from that contract.
    #[test]
    fn ft_transfer_call_bulk_on_deprecated_contract_uses_that_contract() {
        let kind = function_call_kind(
            "usdc.near",
            vec![fc_action(
                "ft_transfer_call",
                json!({ "receiver_id": "bulkpayment.near", "amount": "5", "msg": LIST_7 }),
            )],
        );
        let out = classify_kind(&kind, &treasury());
        assert_eq!(out.direct, regs(&[("bulkpayment.near", "usdc.near")]));
        assert_eq!(out.bulk_lists.len(), 1);
        assert_eq!(out.bulk_lists[0].contract, acc("bulkpayment.near"));
    }

    /// An unknown contract could serve a made-up list, so its "list" is never
    /// expanded into sponsor-paid registrations; only the receiver is.
    #[test]
    fn bulk_shape_on_unknown_contract_registers_only_the_receiver() {
        let kind = function_call_kind(
            "usdc.near",
            vec![fc_action(
                "ft_transfer_call",
                json!({ "receiver_id": "evil.near", "amount": "5", "msg": LIST_7 }),
            )],
        );
        let out = classify_kind(&kind, &treasury());
        assert_eq!(out.direct, regs(&[("evil.near", "usdc.near")]));
        assert!(out.bulk_lists.is_empty());
    }

    #[test]
    fn mt_transfer_non_bulk_registers_nothing() {
        // Plain intents transfer/exchange: no NEP-141 storage_deposit.
        let kind = function_call_kind(
            "intents.near",
            vec![fc_action(
                "mt_transfer",
                json!({ "receiver_id": "1click.near", "token_id": "nep141:usdc.near", "amount": "5" }),
            )],
        );
        let out = classify_kind(&kind, &treasury());
        assert!(out.direct.is_empty());
        assert!(out.bulk_lists.is_empty());
    }

    #[test]
    fn unrelated_methods_register_nothing() {
        let kind = function_call_kind(
            "wrap.near",
            vec![fc_action("near_withdraw", json!({ "amount": "5" }))],
        );
        let out = classify_kind(&kind, &treasury());
        assert!(out.direct.is_empty());

        // approve_list (NEAR bulk) — no FT registration.
        let kind = function_call_kind(
            "bulk-helper.near",
            vec![fc_action("approve_list", json!({ "list_id": LIST_7 }))],
        );
        assert!(classify_kind(&kind, &treasury()).direct.is_empty());
    }

    #[test]
    fn non_payment_kind_registers_nothing() {
        // Unmodelled proposal kinds (e.g. ChangePolicy) must classify cleanly to none.
        let kind = json!({ "ChangePolicy": { "policy": {} } });
        let out = classify_kind(&kind, &treasury());
        assert!(out.direct.is_empty());
        assert!(out.bulk_lists.is_empty());
    }

    #[test]
    fn classify_dedupes_repeated_targets() {
        // Two identical ft_transfers collapse to a single registration via the HashSet.
        let transfer = || {
            fc_action(
                "ft_transfer",
                json!({ "receiver_id": "deposit.near", "amount": "5" }),
            )
        };
        let kind = function_call_kind("usdc.near", vec![transfer(), transfer()]);
        let out = classify_kind(&kind, &treasury());
        assert_eq!(out.direct, regs(&[("deposit.near", "usdc.near")]));
    }

    #[test]
    fn unlisted_contract_still_classifies_a_registration() {
        // Classification does not filter. The storage allowlist is what stops
        // the sponsor from paying `storage_deposit` on that contract.
        let kind = function_call_kind(
            "evil.near",
            vec![fc_action(
                "ft_transfer",
                json!({ "receiver_id": "alice.near", "amount": "5" }),
            )],
        );
        let classified = classify_kind(&kind, &treasury());
        assert_eq!(classified.direct, regs(&[("alice.near", "evil.near")]));
    }
}
