// NEAR Treasury Bulk Payment Contract
// See: https://github.com/NEAR-DevHub/near-treasury/issues/101
//
// This contract enables batch payment processing with support for:
// - Native NEAR tokens
// - NEP-141 fungible tokens via NEAR Intents (intents.near)
// - Storage-based fee model with 10% revenue margin
//
// List IDs are SHA-256 hashes of the payment list contents, ensuring:
// - Deterministic IDs (same list = same ID)
// - Integrity verification (hash proves list contents)
// - No auto-incrementing counters needed
use near_sdk::json_types::{Base58CryptoHash, U128};
use near_sdk::serde_json::json;
use near_sdk::store::{IterableMap, key::PrefixedSha256};
use near_sdk::{
    AccountId, AccountIdRef, CryptoHash, Gas, NearToken, Promise, PromiseError, PromiseOrValue,
    env, log, near, require,
};

/// List ID is a hex-encoded SHA-256 hash (64 characters)
/// Example: "a1b2c3d4e5f6..." (64 hex chars = 32 bytes)
pub type ListId = String;

/// The NEP-245 multi-token contract that custodies NEAR Intents balances.
const INTENTS_CONTRACT_ID: &AccountIdRef = AccountIdRef::new_or_panic("intents.near");

/// Token ids that denote native NEAR rather than a token contract
const NATIVE_TOKEN_IDS: [&str; 3] = ["native", "near", "NEAR"];

/// Whether `token_id` denotes native NEAR
fn is_native_token(token_id: &str) -> bool {
    NATIVE_TOKEN_IDS.contains(&token_id)
}

#[near(contract_state)]
pub struct BulkPaymentContract {
    /// Payment lists indexed by their content hash (hex-encoded SHA-256)
    payment_lists: IterableMap<ListId, PaymentList, PrefixedSha256>,
    storage_credits: IterableMap<AccountId, NearToken, PrefixedSha256>,
}

#[near(serializers = [json])]
pub struct PaymentInput {
    /// Recipient address. For native NEAR and NEP-141 tokens this is a NEAR AccountId.
    /// For NEAR Intents (nep141: prefix), this may be an external chain address
    /// (e.g. an Ethereum address like "0xD7A7..." or a Bitcoin address like "bc1q...").
    pub recipient: String,
    pub amount: U128,
}

#[near(serializers = [json, borsh])]
#[derive(Clone)]
pub struct PaymentRecord {
    pub recipient: String,
    pub amount: U128,
    pub status: PaymentStatus,
}

#[near(serializers = [json, borsh])]
#[derive(Clone)]
pub enum PaymentStatus {
    Pending,
    /// Payment was executed at the specified block height.
    /// This can be used to find the transaction on-chain.
    Paid {
        block_height: u64,
    },
    /// The payment was sent and its result has not been resolved yet. Set by
    /// `payout_batch`; moved to `Paid` or `Failed` by `on_payments_resolved`.
    /// Never picked up by `payout_batch`.
    ///
    /// NOTE: new variants must stay appended (borsh enum tags are positional)
    /// and must stay unit variants so they serialize as plain JSON strings,
    /// which older readers (nt-be, nt-fe) tolerate.
    Processing,
    /// The payment did not go through (the promise failed, or `intents.near`
    /// withdrew less than the full amount) and the funds stayed with this
    /// contract. Use `retry_failed_payments` to make the rows eligible for
    /// payout again.
    Failed,
}

#[near(serializers = [json, borsh])]
#[derive(Clone)]
pub struct PaymentList {
    pub token_id: String,
    pub submitter: AccountId,
    pub status: ListStatus,
    pub payments: Vec<PaymentRecord>,
    pub created_at: u64,
}

#[near(serializers = [json, borsh])]
#[derive(Clone)]
pub enum ListStatus {
    Pending,
    Approved,
    Rejected,
}

/// Represents a completed payment transaction with block height for transaction lookup
#[near(serializers = [json])]
#[derive(Clone)]
pub struct PaymentTransaction {
    pub recipient: String,
    pub amount: U128,
    pub block_height: u64,
}

impl Default for BulkPaymentContract {
    fn default() -> Self {
        Self {
            payment_lists: IterableMap::<_, _, PrefixedSha256>::with_hasher(b"p"),
            storage_credits: IterableMap::<_, _, PrefixedSha256>::with_hasher(b"s"),
        }
    }
}

/// NEP-245 Multi-Token Receiver trait
/// This trait defines the callback interface for receiving multi-token transfers
pub trait MultiTokenReceiver {
    fn mt_on_transfer(
        &mut self,
        sender_id: AccountId,
        previous_owner_ids: Vec<AccountId>,
        token_ids: Vec<String>,
        amounts: Vec<U128>,
        msg: String,
    ) -> PromiseOrValue<Vec<U128>>;
}

/// Build `ft_withdraw` call args for the NEAR Intents path.
///
/// `recipient` (an arbitrary external-chain address) and `token_contract` are
/// untrusted, so args are always serialized with `serde_json` — never built by
/// string interpolation, which would let a value containing `"`/`,`/`}` inject
/// or override JSON fields (`amount`, `memo`, `receiver_id`).
fn build_intents_withdraw_args(
    token_contract: &str,
    recipient: &str,
    amount: U128,
    is_poa_token: bool,
) -> String {
    if is_poa_token {
        // PoA tokens require a WITHDRAW_TO memo for external-chain withdrawals;
        // the real destination rides in the memo, receiver_id is the token.
        json!({
            "token": token_contract,
            "receiver_id": token_contract,
            "amount": amount,
            "memo": format!("WITHDRAW_TO:{recipient}"),
        })
        .to_string()
    } else {
        json!({
            "token": token_contract,
            "receiver_id": recipient,
            "amount": amount,
        })
        .to_string()
    }
}

/// PoA-bridge tokens (`<chain>-<address>.omft.near`) withdraw to external chains.
fn is_poa_token(token_contract: &str) -> bool {
    token_contract.ends_with(".omft.near")
}

/// Build NEP-141 `ft_transfer` call args; `recipient` is untrusted → serialized.
fn build_ft_transfer_args(recipient: &str, amount: U128) -> String {
    json!({
        "receiver_id": recipient,
        "amount": amount,
    })
    .to_string()
}

/// Gas attached to each `intents.near::ft_withdraw` call.
const FT_WITHDRAW_GAS: Gas = Gas::from_tgas(50);

// Callback gas, measured on testnet (native lists, `on_payments_resolved` gas
// burnt): 2 rows 1.68 TGas, 20 rows 2.12 TGas, 60 rows 3.10 TGas, i.e. about
// 1.6 TGas + 0.025 TGas per row. The constants below keep a margin of 6-8x
// (longer external addresses, intents results to parse). The callback also
// receives any gas left over by `payout_batch`, so this is a floor.

/// Fixed part of the gas reserved for `on_payments_resolved`.
const RESOLVE_CALLBACK_BASE_GAS: Gas = Gas::from_tgas(10);

/// Per-record part of the gas reserved for `on_payments_resolved`: the callback
/// loads the whole payment list from storage.
const RESOLVE_CALLBACK_GAS_PER_RECORD: Gas = Gas::from_gas(100_000_000_000); // 0.1 TGas

/// Per-payment part of the gas reserved for `on_payments_resolved`: reading the
/// promise result, parsing it and updating the row.
const RESOLVE_CALLBACK_GAS_PER_PAYMENT: Gas = Gas::from_gas(100_000_000_000); // 0.1 TGas

/// Most payments one `payout_batch` call sends. One callback joins the promises
/// of the whole batch, and the NEAR runtime allows a receipt at most 128 input
/// data dependencies (`The number of input data dependencies N exceeds the
/// limit 128`), so the batch must stay below that whatever gas is attached.
const MAX_PAYMENTS_PER_BATCH: u64 = 100;

/// Gas the runtime charges up front for each cross-contract call on top of the
/// gas attached to it (receipt creation + function call base cost). Counted in
/// `env::used_gas()` but not in the attached gas, so each call needs it spare.
const CROSS_CONTRACT_CALL_FEE_GAS: Gas = Gas::from_tgas(5);

/// Upper bound on a payment promise's return value that the callback will read.
/// `ft_withdraw` returns a JSON-quoted `U128` (at most ~42 bytes); `ft_transfer`
/// and native transfers return nothing.
const MAX_PAYMENT_RESULT_LEN: usize = 128;

/// Gas to reserve for `on_payments_resolved` on a list with `num_records` rows
/// when it resolves a batch of `batch_len` payments.
const fn resolve_callback_gas(num_records: usize, batch_len: u64) -> Gas {
    Gas::from_gas(
        RESOLVE_CALLBACK_BASE_GAS
            .as_gas()
            .saturating_add(
                RESOLVE_CALLBACK_GAS_PER_RECORD
                    .as_gas()
                    .saturating_mul(num_records as u64),
            )
            .saturating_add(
                RESOLVE_CALLBACK_GAS_PER_PAYMENT
                    .as_gas()
                    .saturating_mul(batch_len),
            ),
    )
}

/// PoA-bridge tokens (`<chain>-<address>.omft.near`) withdraw to external chains.
fn is_poa_token(token_contract: &str) -> bool {
    token_contract.ends_with(".omft.near")
}

#[near]
impl BulkPaymentContract {
    /// Initialize the contract
    #[init]
    #[allow(clippy::use_self)]
    pub fn new() -> Self {
        Self::default()
    }

    /// Calculate the required deposit for purchasing storage for a given number of records.
    /// This is a view function that does not modify state.
    ///
    /// # Arguments
    /// * `num_records` - Number of payment records to calculate storage cost for
    ///
    /// # Returns
    /// The total cost in NearToken (including 10% markup)
    pub fn calculate_storage_cost(&self, num_records: u64) -> NearToken {
        require!(num_records > 0, "Number of records must be greater than 0");

        // Calculate storage per record:
        // - AccountId: 100 bytes max (UTF-8 string)
        // - amount: 16 bytes (u128)
        // - status: ~50 bytes (enum with error string)
        // - overhead: ~50 bytes for Vec storage
        const BYTES_PER_RECORD: u64 = 216;

        let storage_bytes = BYTES_PER_RECORD
            .checked_mul(num_records)
            .expect("Storage bytes calculation overflow");

        // NEAR storage cost: 1 byte = 10^19 yoctoNEAR
        let storage_cost_yocto = (storage_bytes as u128)
            .checked_mul(10_u128.pow(19))
            .expect("Storage cost calculation overflow");

        // Add 10% revenue margin
        let total_cost_yocto = storage_cost_yocto
            .checked_mul(11)
            .and_then(|x| x.checked_div(10))
            .expect("Total cost calculation overflow");

        NearToken::from_yoctonear(total_cost_yocto)
    }

    /// Purchase storage credits for payment records with 10% markup.
    /// Storage includes: AccountId (max 100 chars) + u128 amount + status fields.
    ///
    /// # Arguments
    /// * `num_records` - Number of payment records to purchase storage for
    /// * `beneficiary_account_id` - Optional account that will receive the storage credits.
    ///                              If not provided, the caller receives the credits.
    ///
    /// # Returns
    /// The total cost paid
    #[payable]
    pub fn buy_storage(
        &mut self,
        num_records: u64,
        beneficiary_account_id: Option<AccountId>,
    ) -> NearToken {
        require!(num_records > 0, "Number of records must be greater than 0");

        // Calculate the required cost using the shared calculation function
        let total_cost = self.calculate_storage_cost(num_records);

        let attached = env::attached_deposit();
        require!(
            attached == total_cost,
            format!(
                "Exact deposit required: {}, attached: {}",
                total_cost, attached
            )
        );

        // Determine who receives the storage credits
        let beneficiary = beneficiary_account_id.unwrap_or_else(env::predecessor_account_id);

        // Track storage credits for the beneficiary account
        let current_credits = self
            .storage_credits
            .get(&beneficiary)
            .copied()
            .unwrap_or(NearToken::from_yoctonear(0));
        let new_credits = NearToken::from_yoctonear(
            current_credits
                .as_yoctonear()
                .checked_add(num_records as u128)
                .expect("Storage credits overflow"),
        );
        self.storage_credits
            .insert(beneficiary.clone(), new_credits);

        log!(
            "Storage purchased: {} records for {} (beneficiary: {})",
            num_records,
            total_cost,
            beneficiary
        );

        total_cost
    }

    /// Validate that a list_id is a valid hex-encoded SHA-256 hash (64 hex characters)
    fn validate_list_id(list_id: &str) -> bool {
        list_id.len() == 64 && list_id.chars().all(|c| c.is_ascii_hexdigit())
    }

    /// Submit a payment list with pending status
    ///
    /// # Arguments
    /// * `list_id` - The SHA-256 hash of the payment list contents (hex-encoded, 64 chars).
    ///               This hash should be calculated by the client and verified against
    ///               a pending DAO proposal before submission.
    /// * `token_id` - The token to use for payments ("native" for NEAR, or token contract ID)
    /// * `payments` - List of payment records with recipient and amount
    /// * `submitter_id` - Optional submitter account ID. If provided, only the contract account
    ///                    can call this function to submit on behalf of another account (e.g., a DAO).
    ///                    The submitter must have sufficient storage credits.
    ///                    If not provided, the caller becomes the submitter.
    ///
    /// # Returns
    /// The list_id that was passed in (for convenience in logging/tracking)
    pub fn submit_list(
        &mut self,
        list_id: ListId,
        token_id: String,
        payments: Vec<PaymentInput>,
        submitter_id: Option<AccountId>,
    ) -> ListId {
        require!(!payments.is_empty(), "Payment list cannot be empty");
        require!(
            Self::validate_list_id(&list_id),
            "Invalid list_id: must be a 64-character hex string (SHA-256 hash)"
        );
        require!(
            self.payment_lists.get(&list_id).is_none(),
            "Payment list with this ID already exists"
        );

        let caller = env::predecessor_account_id();

        // Determine the effective submitter
        let submitter = if let Some(sid) = submitter_id {
            // Only the contract account can submit on behalf of another account
            require!(
                caller == env::current_account_id(),
                "Only the contract account can submit on behalf of another account"
            );
            sid
        } else {
            caller
        };

        // Verify storage credits for the submitter
        let required_credits = payments.len() as u128;
        let current_credits = self
            .storage_credits
            .get(&submitter)
            .copied()
            .unwrap_or(NearToken::from_yoctonear(0))
            .as_yoctonear();

        require!(
            current_credits >= required_credits,
            format!(
                "Insufficient storage credits. Required: {}, Available: {}",
                required_credits, current_credits
            )
        );

        // Deduct storage credits from the submitter
        let new_credits = NearToken::from_yoctonear(current_credits - required_credits);
        self.storage_credits.insert(submitter.clone(), new_credits);

        // Recipients of native NEAR and NEP-141 payments must be valid NEAR
        // account IDs. `payout_batch` panics on an unparseable one, which would
        // strand an already-funded list forever. Only NEAR Intents lists may
        // carry external chain addresses.
        if !token_id.starts_with("nep141:") {
            for payment in &payments {
                require!(
                    payment.recipient.parse::<AccountId>().is_ok(),
                    format!("Invalid recipient account ID: '{}'", payment.recipient)
                );
            }
        }

        // Convert PaymentInput to PaymentRecord with Pending status
        let payment_records: Vec<PaymentRecord> = payments
            .into_iter()
            .map(|input| PaymentRecord {
                recipient: input.recipient,
                amount: input.amount,
                status: PaymentStatus::Pending,
            })
            .collect();

        let payment_list = PaymentList {
            token_id,
            submitter: submitter.clone(),
            status: ListStatus::Pending,
            payments: payment_records,
            created_at: env::block_timestamp(),
        };

        let num_payments = payment_list.payments.len();
        self.payment_lists.insert(list_id.clone(), payment_list);

        log!(
            "Payment list {} submitted by {} with {} payments",
            list_id,
            submitter,
            num_payments
        );

        list_id
    }

    /// Approve a payment list and attach the exact deposit amount.
    ///
    /// Native NEAR lists only: payment amounts are denominated in the list's own
    /// token, so an attached yoctoNEAR deposit can only fund a list whose token
    /// *is* yoctoNEAR. Token lists (NEP-141 and NEAR Intents) are funded by
    /// actually transferring the tokens in, via `ft_transfer_call` /
    /// `mt_transfer_call`, which land in `ft_on_transfer` / `mt_on_transfer`.
    #[payable]
    pub fn approve_list(&mut self, list_id: ListId) {
        let caller = env::predecessor_account_id();

        let mut list = self
            .payment_lists
            .get(&list_id)
            .expect("Payment list not found")
            .clone();

        require!(
            is_native_token(&list.token_id),
            format!(
                "approve_list only supports native NEAR lists; fund '{}' lists with ft_transfer_call/mt_transfer_call",
                list.token_id
            )
        );

        require!(
            list.submitter == caller,
            "Only the submitter can approve the list"
        );

        require!(
            matches!(list.status, ListStatus::Pending),
            "List must be in Pending status"
        );

        // Calculate total payment amount (with overflow check)
        let total_amount: u128 = list
            .payments
            .iter()
            .map(|p| p.amount.0)
            .try_fold(0u128, |acc, x| acc.checked_add(x))
            .expect("Total payment amount overflow");

        let attached = env::attached_deposit();
        let required = NearToken::from_yoctonear(total_amount);

        require!(
            attached == required,
            format!(
                "Exact deposit required: {}, attached: {}",
                required, attached
            )
        );

        // Update list status
        list.status = ListStatus::Approved;
        self.payment_lists.insert(list_id.clone(), list);

        log!(
            "Payment list {} approved with deposit {}",
            list_id,
            attached
        );
    }

    /// Process payments in batches (public function, anyone can call)
    ///
    /// The contract uses dynamic gas metering to process as many payments as possible
    /// within the available gas. It checks remaining gas before each payment and stops
    /// when there's not enough gas for another payment plus reserve for final operations.
    ///
    /// Gas costs per payment type:
    /// - Native NEAR: ~3 TGas per transfer
    /// - NEP-141 FT: ~50 TGas per ft_transfer
    /// - NEAR Intents: ~50 TGas per ft_withdraw
    ///
    /// Worker should call with 300 TGas for maximum throughput.
    ///
    /// # Payment confirmation
    /// A row is not marked `Paid` when its payment is sent: it becomes
    /// `Processing`, and one `on_payments_resolved` callback per call resolves
    /// every row of the batch to `Paid` or `Failed` from the result of its
    /// promise (a failed or refunded payment must not show as paid). The
    /// callback's gas is reserved in the per-payment gas check.
    /// PoA bridge lists (`nep141:<chain>-<address>.omft.near`) are paid one row per
    /// call whatever the gas: the bridge only records the first withdrawal of a
    /// NEAR transaction, so a transaction must carry exactly one.
    ///
    /// # Gas Optimization TODO
    /// Currently, reading the payment list from storage clones the entire Vec<PaymentRecord>,
    /// which costs ~156 TGas for 500 payments (~0.6 TGas per record for deserialization).
    /// This limits practical list size to ~250 payments before exceeding gas limits.
    /// Future optimization: Use IterableMap for payments instead of Vec to avoid full clone,
    /// or implement pagination for the payment list.
    ///
    /// # Returns
    /// Number of remaining pending payments after this batch. Returns 0 when all payments
    /// are complete. The caller should keep calling until this returns 0.
    ///
    /// # Panics
    /// - If the payment list is not found
    /// - If the list is not in Approved status
    /// - If there's not enough gas to process at least one payment
    pub fn payout_batch(&mut self, list_id: ListId) -> u64 {
        let mut list = self
            .payment_lists
            .get(&list_id)
            .expect("Payment list not found")
            .clone();

        require!(
            matches!(list.status, ListStatus::Approved),
            "List must be Approved to process payments"
        );

        let is_poa_list = list
            .token_id
            .strip_prefix("nep141:")
            .is_some_and(is_poa_token);

        // Determine gas needed per payment based on token type
        let gas_per_payment: Gas = if list.token_id.starts_with("nep141:") {
            // NEAR Intents: ft_withdraw cross-contract call
            FT_WITHDRAW_GAS.saturating_add(CROSS_CONTRACT_CALL_FEE_GAS)
        } else if is_native_token(&list.token_id) {
            // Native NEAR: minimal gas per transfer
            Gas::from_tgas(3)
        } else {
            // NEP-141 FT: ft_transfer cross-contract call
            Gas::from_tgas(50).saturating_add(CROSS_CONTRACT_CALL_FEE_GAS)
        };

        // Reserve gas for final operations (storing list, logging)
        let gas_reserve = Gas::from_tgas(15);

        // The PoA bridge records only the first withdrawal of a NEAR transaction:
        // with several `ft_withdraw` to a PoA token in one transaction every one
        // burns the sender's tokens but only the first reaches the destination
        // chain. A transaction must therefore carry exactly one PoA withdrawal, so
        // a PoA list is paid one row per `payout_batch` call (the worker calls
        // again for the rest). This must not depend on the gas the caller attaches.
        let one_withdrawal_per_call = list
            .token_id
            .strip_prefix("nep141:")
            .is_some_and(is_poa_token);

        let mut processed: u64 = 0;
        let mut first_pending_found = false;
        // `list.payments` is mutably borrowed by the loop below.
        let list_payments_len = list.payments.len();
        let block_height = env::block_height();

        // Promises of this batch (joined and resolved by one callback), with the
        // row index and amount each one belongs to.
        let mut batch: Vec<Promise> = Vec::new();
        let mut batch_indices: Vec<u64> = Vec::new();
        let mut batch_amounts: Vec<U128> = Vec::new();

        for (index, payment) in list.payments.iter_mut().enumerate() {
            if matches!(payment.status, PaymentStatus::Pending) {
                if processed >= MAX_PAYMENTS_PER_BATCH {
                    // The callback can't join more promises than this.
                    break;
                }

                // Check if we have enough gas for this payment, plus the callback
                // that will resolve it together with the rest of the batch
                // The promises of the batch are only created after the loop, so
                // `used_gas()` does not include their gas yet: count it here.
                let gas_remaining = env::prepaid_gas()
                    .as_gas()
                    .saturating_sub(env::used_gas().as_gas())
                    .saturating_sub(gas_per_payment.as_gas().saturating_mul(processed));
                let gas_needed = gas_per_payment.as_gas()
                    + resolve_callback_gas(list_payments_len, processed + 1).as_gas()
                    + gas_reserve.as_gas();

                if gas_remaining < gas_needed {
                    // Not enough gas for another payment
                    if !first_pending_found {
                        // Haven't processed any payments yet - panic
                        env::panic_str(&format!(
                            "Insufficient gas to process payments. Need at least {} TGas, have {} TGas remaining",
                            gas_needed / 1_000_000_000_000,
                            gas_remaining / 1_000_000_000_000
                        ));
                    }
                    // Already processed some, stop and let caller call again
                    break;
                }

                first_pending_found = true;

                if list.token_id.starts_with("nep141:") {
                    // NEAR Intents - call ft_withdraw on intents.near
                    let token_contract = list.token_id.strip_prefix("nep141:").unwrap();

                    // PoA tokens require WITHDRAW_TO memo for external chain withdrawals
                    let args_json = build_intents_withdraw_args(
                        token_contract,
                        &payment.recipient,
                        payment.amount,
                        is_poa_token(token_contract),
                    );

                    batch.push(Promise::new("intents.near".parse().unwrap()).function_call(
                        "ft_withdraw".to_string(),
                        args_json.into_bytes(),
                        NearToken::from_yoctonear(1),
                        FT_WITHDRAW_GAS,
                    ));
                } else if is_native_token(&list.token_id) {
                    // Native NEAR transfer — recipient must be a valid NEAR AccountId
                    let recipient: AccountId = payment.recipient.parse().unwrap_or_else(|_| {
                        env::panic_str("Invalid NEAR account ID for native transfer")
                    });
                    batch.push(
                        Promise::new(recipient)
                            .transfer(NearToken::from_yoctonear(payment.amount.0)),
                    );
                } else {
                    // NEP-141 fungible token transfer
                    let token_account: AccountId = list
                        .token_id
                        .parse()
                        .expect("Invalid token contract address");

                    let args = build_ft_transfer_args(&payment.recipient, payment.amount);

                    batch.push(Promise::new(token_account).function_call(
                        "ft_transfer".to_string(),
                        args.into_bytes(),
                        NearToken::from_yoctonear(1),
                        Gas::from_tgas(50),
                    ));
                }

                // Not `Paid` yet: `on_payments_resolved` decides from the
                // promise result, so a failed payment never shows as paid.
                payment.status = PaymentStatus::Processing;
                batch_indices.push(index as u64);
                batch_amounts.push(payment.amount);
                processed += 1;

                if one_withdrawal_per_call {
                    break;
                }
            }
        }

        // One callback resolves the whole batch (it loads the list only once).
        if let Some(joined) = batch.into_iter().reduce(Promise::and) {
            joined
                .then(
                    Self::ext(env::current_account_id())
                        .with_static_gas(resolve_callback_gas(list_payments_len, processed))
                        .on_payments_resolved(
                            list_id.clone(),
                            batch_indices,
                            batch_amounts,
                            block_height,
                        ),
                )
                .detach();
        }

        // Update the list
        self.payment_lists.insert(list_id.clone(), list.clone());

        // Count remaining pending payments
        let remaining_pending = list
            .payments
            .iter()
            .filter(|p| matches!(p.status, PaymentStatus::Pending))
            .count() as u64;

        log!(
            "Processed {} payments for list {}, {} remaining",
            processed,
            list_id,
            remaining_pending
        );

        remaining_pending
    }

    /// Resolve the payments sent by one `payout_batch` call.
    ///
    /// The promise results arrive in the same order as `indices`/`amounts`:
    /// - NEAR Intents (`nep141:` lists): `intents.near::ft_withdraw` returns the
    ///   amount actually withdrawn, the full amount on success and less
    ///   (possibly 0) when the token transfer failed and was refunded.
    /// - Native NEAR and NEP-141 `ft_transfer`: success is a successful promise.
    ///
    /// A row becomes `Paid` (keeping the block height of the `payout_batch`
    /// receipt, so the transaction lookup keeps working) only on success;
    /// anything else makes it `Failed`.
    ///
    /// Idempotent: rows that are not `Processing` are left untouched.
    #[private]
    pub fn on_payments_resolved(
        &mut self,
        list_id: ListId,
        indices: Vec<u64>,
        amounts: Vec<U128>,
        block_height: u64,
    ) {
        let Some(list) = self.payment_lists.get_mut(&list_id) else {
            log!("Payment results for unknown list {}", list_id);
            return;
        };
        let is_intents_list = list.token_id.starts_with("nep141:");
        let results_count = env::promise_results_count();

        for (position, (index, amount)) in indices.iter().zip(amounts.iter()).enumerate() {
            // A missing result must never count as success.
            let result = if (position as u64) < results_count {
                env::promise_result_checked(position as u64, MAX_PAYMENT_RESULT_LEN)
            } else {
                Err(PromiseError::Failed)
            };
            let succeeded = match &result {
                Ok(bytes) if is_intents_list => near_sdk::serde_json::from_slice::<U128>(bytes)
                    .is_ok_and(|withdrawn| withdrawn.0 == amount.0),
                Ok(_) => true,
                Err(_) => false,
            };

            let Some(payment) = list.payments.get_mut(*index as usize) else {
                log!(
                    "Payment result for unknown row {} of list {}",
                    index,
                    list_id
                );
                continue;
            };
            if !matches!(payment.status, PaymentStatus::Processing) || payment.amount.0 != amount.0
            {
                continue;
            }

            if succeeded {
                payment.status = PaymentStatus::Paid { block_height };
            } else {
                payment.status = PaymentStatus::Failed;
                log!(
                    "Payment {} of list {} failed: expected {}, result {:?}",
                    index,
                    list_id,
                    amount.0,
                    result
                );
            }
        }
    }

    /// Make every `Failed` row of an approved list `Pending` again, so that
    /// `payout_batch` sends it again. Returns the number of rows reset.
    ///
    /// Public like `payout_batch`: it can only re-send a row to its original
    /// recipient, and a failed payment's funds stayed with this contract. A row
    /// that fails for a permanent reason (e.g. a NEAR account that does not
    /// exist) will fail again. The caller must still re-queue the list for the
    /// worker.
    pub fn retry_failed_payments(&mut self, list_id: ListId) -> u64 {
        let list = self
            .payment_lists
            .get_mut(&list_id)
            .expect("Payment list not found");
        require!(
            matches!(list.status, ListStatus::Approved),
            "List must be Approved to retry payments"
        );

        let mut reset: u64 = 0;
        for payment in list.payments.iter_mut() {
            if matches!(payment.status, PaymentStatus::Failed) {
                payment.status = PaymentStatus::Pending;
                reset += 1;
            }
        }
        log!("Reset {} failed payments of list {}", reset, list_id);
        reset
    }

    /// Reject a payment list (only allowed before approval)
    pub fn reject_list(&mut self, list_id: ListId) {
        let caller = env::predecessor_account_id();

        let mut list = self
            .payment_lists
            .get(&list_id)
            .expect("Payment list not found")
            .clone();

        require!(
            list.submitter == caller,
            "Only the submitter can reject the list"
        );

        require!(
            matches!(list.status, ListStatus::Pending),
            "Only pending lists can be rejected"
        );

        // Update status
        list.status = ListStatus::Rejected;
        self.payment_lists.insert(list_id.clone(), list);

        log!("Payment list {} rejected", list_id);
    }

    /// View a payment list with all details
    pub fn view_list(&self, list_id: ListId) -> PaymentList {
        self.payment_lists
            .get(&list_id)
            .expect("Payment list not found")
            .clone()
    }

    /// Get payment transactions for a list.
    /// Returns a list of recipients with their block heights where the payment was executed.
    /// The block height can be used to look up the transaction on a block explorer.
    pub fn get_payment_transactions(&self, list_id: ListId) -> Vec<PaymentTransaction> {
        let list = self
            .payment_lists
            .get(&list_id)
            .expect("Payment list not found");

        list.payments
            .iter()
            .filter_map(|p| {
                if let PaymentStatus::Paid { block_height } = &p.status {
                    Some(PaymentTransaction {
                        recipient: p.recipient.clone(),
                        amount: p.amount,
                        block_height: *block_height,
                    })
                } else {
                    None
                }
            })
            .collect()
    }

    /// View storage credits for an account
    pub fn view_storage_credits(&self, account_id: AccountId) -> NearToken {
        self.storage_credits
            .get(&account_id)
            .copied()
            .unwrap_or(NearToken::from_yoctonear(0))
    }

    /// NEP-141 ft_on_transfer callback for fungible token approval flow
    /// This is called by the token contract after ft_transfer_call
    /// Returns the amount to refund (0 if all tokens are kept)
    ///
    /// The `msg` parameter should be the list_id (hex-encoded SHA-256 hash)
    pub fn ft_on_transfer(&mut self, sender_id: AccountId, amount: U128, msg: String) -> U128 {
        // msg is the list_id (hex-encoded hash)
        let list_id: ListId = msg;

        require!(
            Self::validate_list_id(&list_id),
            "msg must be a valid list_id (64-character hex string)"
        );

        // Get the list
        let mut list = self
            .payment_lists
            .get(&list_id)
            .expect("Payment list not found")
            .clone();

        // Only the list's own token contract may report a transfer. Without this
        // anyone could call this method directly and get the list approved
        // without any tokens ever arriving.
        require!(
            list.token_id == env::predecessor_account_id(),
            format!(
                "ft_on_transfer must be called by the token contract '{}'",
                list.token_id
            )
        );

        // Validate that sender owns the list
        require!(
            list.submitter == sender_id,
            "Only the submitter can approve the list via ft_transfer_call"
        );

        // Validate list is in Pending status
        require!(
            matches!(list.status, ListStatus::Pending),
            "List must be in Pending status"
        );

        // Calculate total payment amount
        let total_amount: u128 = list
            .payments
            .iter()
            .map(|p| p.amount.0)
            .try_fold(0u128, |acc, x| acc.checked_add(x))
            .expect("Total payment amount overflow");

        // Validate amount matches total
        require!(
            amount.0 == total_amount,
            format!(
                "Exact token amount required: {}, received: {}",
                total_amount, amount.0
            )
        );

        // Approve the list
        list.status = ListStatus::Approved;
        self.payment_lists.insert(list_id.clone(), list);

        log!(
            "Payment list {} approved via ft_transfer_call with {} tokens",
            list_id,
            amount.0
        );

        // Return 0 to keep all tokens
        U128(0)
    }

    // ── Confidential bulk-payment factory ───────────────────────────────────

    /// Record the globally-deployed `confidential-bulk-payment` WASM hash.
    /// Subaccount creations reference this code via `use_global_contract`.
    /// Self-only — must be invoked through a DAO/upgrade flow on this account.
    pub fn set_confidential_code_hash(&mut self, code_hash: Base58CryptoHash) {
        require!(
            env::predecessor_account_id() == env::current_account_id(),
            "Only the contract account can set the confidential code hash"
        );
        env::storage_write(b"confidential_code_hash", &CryptoHash::from(code_hash));
    }

    /// Permissionless factory for per-DAO confidential bulk-payment subaccounts.
    ///
    /// Anyone can pay to bootstrap `<prefix>.<this_account>` for a sputnik-dao
    /// `<prefix>.sputnik-dao.<network>`. The naming binding is the only auth:
    /// signatures issued by the subaccount under `predecessor=<sub>` can only
    /// ever be requested by the matching DAO, because the subaccount's
    /// `init(owner_dao)` is checked against the same prefix on the target.
    ///
    /// The full attached deposit funds the new subaccount. ~1 NEAR is enough
    /// for the global-contract reference, contract state, and the 1-yocto
    /// `add_public_key` call dispatched during `bootstrap()`.
    #[payable]
    pub fn create_confidential_subaccount(&mut self, dao_id: AccountId) -> Promise {
        let code_hash: CryptoHash = env::storage_read(b"confidential_code_hash")
            .expect("confidential_code_hash not configured")
            .try_into()
            .expect("confidential_code_hash stored value is corrupted");

        let current = env::current_account_id();
        let current_str = current.as_str();

        let dao_str = dao_id.as_str();
        let prefix = dao_str
            .strip_suffix(".sputnik-dao.near")
            .unwrap_or_else(|| env::panic_str("dao_id must end with .sputnik-dao.near"));
        require!(
            !prefix.is_empty() && !prefix.contains('.'),
            "dao_id must have exactly one label before the suffix"
        );

        let sub_str = format!("{prefix}.{current_str}");
        let sub: AccountId = sub_str
            .parse()
            .unwrap_or_else(|_| env::panic_str("derived subaccount id is invalid"));

        let attached = env::attached_deposit();
        const MIN_DEPOSIT: NearToken = NearToken::from_millinear(100); // 0.1 NEAR
        require!(
            attached >= MIN_DEPOSIT,
            format!("attached deposit must be at least {}", MIN_DEPOSIT)
        );

        let init_args = json!({ "owner_dao": dao_id }).to_string().into_bytes();

        let create = Promise::new(sub)
            .create_account()
            .transfer(attached)
            .use_global_contract(code_hash)
            .function_call(
                "init".to_string(),
                init_args,
                NearToken::from_yoctonear(0),
                Gas::from_tgas(20),
            )
            .function_call(
                "bootstrap".to_string(),
                Vec::new(),
                NearToken::from_yoctonear(0),
                Gas::from_tgas(60),
            );

        create.then(
            Self::ext(env::current_account_id())
                .with_static_gas(Gas::from_tgas(5))
                .on_create_confidential_subaccount(env::predecessor_account_id(), attached),
        )
    }

    /// Refund the caller if the subaccount creation batch failed.
    #[private]
    pub fn on_create_confidential_subaccount(
        &mut self,
        refund_to: AccountId,
        amount: NearToken,
        #[callback_result] result: Result<(), PromiseError>,
    ) -> Option<Promise> {
        if result.is_err() {
            log!(
                "create_confidential_subaccount failed; refunding {} to {}",
                amount,
                refund_to
            );
            Some(Promise::new(refund_to).transfer(amount))
        } else {
            None
        }
    }

    pub fn get_confidential_code_hash(&self) -> Option<Base58CryptoHash> {
        env::storage_read(b"confidential_code_hash").map(|code_hash| {
            CryptoHash::into(
                code_hash
                    .try_into()
                    .expect("confidential_code_hash stored value is corrupted"),
            )
        })
    }
}

/// NEP-245 Multi-Token Receiver implementation
#[near]
impl MultiTokenReceiver for BulkPaymentContract {
    /// NEP-245 mt_on_transfer callback for multi-token approval flow
    /// This is called by the multi-token contract (like intents.near) after mt_transfer_call
    /// Returns the amount to refund (0 if all tokens are kept)
    /// NEP-245 Multi-Token callback for `mt_transfer_call` and `mt_batch_transfer_call`
    ///
    /// This callback is invoked by the multi-token contract (e.g., intents.near) after
    /// transferring tokens to this contract via `mt_transfer_call`.
    ///
    /// # Arguments
    /// * `sender_id` - The account that initiated the `mt_transfer_call`
    /// * `previous_owner_ids` - Array of accounts that owned the tokens before transfer
    /// * `token_ids` - Array of token IDs being transferred
    /// * `amounts` - Array of token amounts being transferred (as strings)
    /// * `msg` - Message containing the list_id (hex-encoded SHA-256 hash)
    ///
    /// # Returns
    /// Array of unused token amounts to refund (as strings). Returns all zeros to keep all tokens.
    ///
    /// # Panics
    /// - If msg is not a valid list_id (64-character hex string)
    /// - If payment list is not found
    /// - If list is not in Pending status
    /// - If token_ids/amounts arrays don't match expectations
    /// - If transferred amount doesn't match required total
    fn mt_on_transfer(
        &mut self,
        sender_id: AccountId,
        previous_owner_ids: Vec<AccountId>,
        token_ids: Vec<String>,
        amounts: Vec<U128>,
        msg: String,
    ) -> PromiseOrValue<Vec<U128>> {
        // Suppress unused variable warnings
        let _ = (previous_owner_ids, sender_id);

        // Only the multi-token contract that custodies the balances may report a
        // transfer. Without this anyone could call this method directly and get
        // the list approved without any tokens ever arriving.
        require!(
            env::predecessor_account_id() == INTENTS_CONTRACT_ID,
            format!(
                "mt_on_transfer must be called by the multi-token contract '{}'",
                INTENTS_CONTRACT_ID
            )
        );

        // msg is the list_id (hex-encoded hash)
        let list_id: ListId = msg;

        require!(
            Self::validate_list_id(&list_id),
            "msg must be a valid list_id (64-character hex string)"
        );

        // Get the list
        let mut list = self
            .payment_lists
            .get(&list_id)
            .expect("Payment list not found")
            .clone();

        // Validate that sender owns the list OR is the token holder approving the payment
        // The sender is the account calling mt_transfer_call (token owner)
        // The submitter is the account that created the payment list
        // We allow token owners to approve lists even if they didn't submit them

        // Validate list is in Pending status
        require!(
            matches!(list.status, ListStatus::Pending),
            "List must be in Pending status to approve via mt_transfer_call"
        );

        // For single token transfers, expect exactly one token
        require!(
            token_ids.len() == 1 && amounts.len() == 1,
            "Expected exactly one token transfer"
        );

        let token_id = &token_ids[0];
        let amount = amounts[0];

        // Validate token_id matches the list
        require!(
            list.token_id == *token_id,
            format!(
                "Token ID mismatch: list expects '{}', received '{}'",
                list.token_id, token_id
            )
        );

        // Calculate total payment amount
        let total_amount: u128 = list
            .payments
            .iter()
            .map(|p| p.amount.0)
            .try_fold(0u128, |acc, x| acc.checked_add(x))
            .expect("Total payment amount overflow");

        // Validate amount matches total
        require!(
            amount.0 == total_amount,
            format!(
                "Exact token amount required: {}, received: {}",
                total_amount, amount.0
            )
        );

        // Approve the list
        list.status = ListStatus::Approved;
        self.payment_lists.insert(list_id.clone(), list);

        log!(
            "Payment list {} approved via mt_transfer_call with {} tokens ({})",
            list_id,
            amount.0,
            token_id
        );

        // Return all zeros to keep all tokens (no refunds)
        PromiseOrValue::Value(vec![U128(0); token_ids.len()])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use near_sdk::test_utils::{VMContextBuilder, accounts};
    use near_sdk::{PromiseResult, testing_env};

    fn get_context(predecessor: AccountId) -> VMContextBuilder {
        let mut builder = VMContextBuilder::new();
        builder.predecessor_account_id(predecessor);
        builder
    }

    /// Generate a valid list_id (64-character hex string) for testing
    fn test_list_id(suffix: &str) -> ListId {
        // Create a valid 64-character hex string by hashing the suffix
        // For testing, we just pad with 'a' (valid hex char) to make 64 characters
        let hex_suffix = suffix
            .bytes()
            .map(|b| format!("{:02x}", b))
            .collect::<String>();
        let padded = format!("{:a>64}", hex_suffix);
        padded[..64].to_string()
    }

    #[test]
    fn test_initialization() {
        let contract = BulkPaymentContract::default();
        // Verify contract initializes with empty payment lists
        assert!(contract.payment_lists.is_empty());
    }

    #[test]
    fn test_storage_cost_calculation() {
        let mut context = get_context(accounts(0));

        // Calculate expected cost for 10 records
        // 216 bytes per record * 10 = 2160 bytes
        // 2160 * 10^19 yoctoNEAR/byte = 21600000000000000000000 yoctoNEAR
        // With 10% markup: 21600000000000000000000 * 1.1 = 23760000000000000000000 yoctoNEAR
        let expected_cost = NearToken::from_yoctonear(23_760_000_000_000_000_000_000);

        context.attached_deposit(expected_cost);
        testing_env!(context.build());

        let mut contract = BulkPaymentContract::default();
        let result = contract.buy_storage(10, None);

        assert_eq!(result, expected_cost);

        // Verify credits were added
        let credits = contract.view_storage_credits(accounts(0));
        assert_eq!(credits.as_yoctonear(), 10);
    }

    #[test]
    #[should_panic(expected = "Exact deposit required")]
    fn test_storage_wrong_deposit() {
        let mut context = get_context(accounts(0));
        context.attached_deposit(NearToken::from_yoctonear(1_000_000));
        testing_env!(context.build());

        let mut contract = BulkPaymentContract::default();
        contract.buy_storage(10, None); // Should panic with wrong deposit
    }

    #[test]
    fn test_submit_list_deducts_credits() {
        let mut context = get_context(accounts(0));

        // First buy storage
        let storage_cost = NearToken::from_yoctonear(23_760_000_000_000_000_000_000);
        context.attached_deposit(storage_cost);
        testing_env!(context.build());

        let mut contract = BulkPaymentContract::default();
        contract.buy_storage(10, None);

        // Now submit a list with 2 payments
        context.attached_deposit(NearToken::from_yoctonear(0));
        testing_env!(context.build());

        let payments = vec![
            PaymentInput {
                recipient: accounts(1).to_string(),
                amount: U128(1_000_000_000_000_000_000_000_000),
            },
            PaymentInput {
                recipient: accounts(2).to_string(),
                amount: U128(2_000_000_000_000_000_000_000_000),
            },
        ];

        let list_id = test_list_id("1");
        let returned_id =
            contract.submit_list(list_id.clone(), "native".to_string(), payments, None);

        // Verify credits were deducted (10 - 2 = 8)
        let credits = contract.view_storage_credits(accounts(0));
        assert_eq!(credits.as_yoctonear(), 8);

        // Verify list was created with the provided list_id
        assert_eq!(returned_id, list_id);
        let list = contract.view_list(list_id);
        assert_eq!(list.payments.len(), 2);
        assert_eq!(list.submitter, accounts(0));
    }

    #[test]
    #[should_panic(expected = "Insufficient storage credits")]
    fn test_submit_list_insufficient_credits() {
        let context = get_context(accounts(0));
        testing_env!(context.build());

        let mut contract = BulkPaymentContract::default();

        let payments = vec![PaymentInput {
            recipient: accounts(1).to_string(),
            amount: U128(1_000_000_000_000_000_000_000_000),
        }];

        // Should panic - no storage credits
        contract.submit_list(test_list_id("1"), "native".to_string(), payments, None);
    }

    #[test]
    fn test_approve_list() {
        let mut context = get_context(accounts(0));

        // Setup: buy storage and submit list
        let storage_cost = NearToken::from_yoctonear(23_760_000_000_000_000_000_000);
        context.attached_deposit(storage_cost);
        testing_env!(context.build());

        let mut contract = BulkPaymentContract::default();
        contract.buy_storage(10, None);

        context.attached_deposit(NearToken::from_yoctonear(0));
        testing_env!(context.build());

        let payments = vec![
            PaymentInput {
                recipient: accounts(1).to_string(),
                amount: U128(1_000_000_000_000_000_000_000_000),
            },
            PaymentInput {
                recipient: accounts(2).to_string(),
                amount: U128(2_000_000_000_000_000_000_000_000),
            },
        ];

        let list_id = test_list_id("approve_test");
        contract.submit_list(list_id.clone(), "native".to_string(), payments, None);

        // Approve with exact deposit (3 NEAR total)
        let total_deposit = NearToken::from_yoctonear(3_000_000_000_000_000_000_000_000);
        context.attached_deposit(total_deposit);
        testing_env!(context.build());

        contract.approve_list(list_id.clone());

        // Verify status changed
        let list = contract.view_list(list_id);
        assert!(matches!(list.status, ListStatus::Approved));
    }

    #[test]
    #[should_panic(expected = "Exact deposit required")]
    fn test_approve_list_wrong_deposit() {
        let mut context = get_context(accounts(0));

        // Setup
        let storage_cost = NearToken::from_yoctonear(23_760_000_000_000_000_000_000);
        context.attached_deposit(storage_cost);
        testing_env!(context.build());

        let mut contract = BulkPaymentContract::default();
        contract.buy_storage(10, None);

        context.attached_deposit(NearToken::from_yoctonear(0));
        testing_env!(context.build());

        let payments = vec![PaymentInput {
            recipient: accounts(1).to_string(),
            amount: U128(1_000_000_000_000_000_000_000_000),
        }];

        let list_id = test_list_id("wrong_deposit");
        contract.submit_list(list_id.clone(), "native".to_string(), payments, None);

        // Try to approve with wrong deposit
        let wrong_deposit = NearToken::from_yoctonear(500_000_000_000_000_000_000_000);
        context.attached_deposit(wrong_deposit);
        testing_env!(context.build());

        contract.approve_list(list_id); // Should panic
    }

    #[test]
    #[should_panic(expected = "Only the submitter can approve the list")]
    fn test_approve_list_unauthorized() {
        let mut context = get_context(accounts(0));

        // Setup: user 0 submits
        let storage_cost = NearToken::from_yoctonear(23_760_000_000_000_000_000_000);
        context.attached_deposit(storage_cost);
        testing_env!(context.build());

        let mut contract = BulkPaymentContract::default();
        contract.buy_storage(10, None);

        context.attached_deposit(NearToken::from_yoctonear(0));
        testing_env!(context.build());

        let payments = vec![PaymentInput {
            recipient: accounts(1).to_string(),
            amount: U128(1_000_000_000_000_000_000_000_000),
        }];

        let list_id = test_list_id("unauthorized");
        contract.submit_list(list_id.clone(), "native".to_string(), payments, None);

        // User 1 tries to approve (should fail)
        context = get_context(accounts(1));
        let total_deposit = NearToken::from_yoctonear(1_000_000_000_000_000_000_000_000);
        context.attached_deposit(total_deposit);
        testing_env!(context.build());

        contract.approve_list(list_id); // Should panic
    }

    #[test]
    fn test_reject_list() {
        let mut context = get_context(accounts(0));

        // Setup
        let storage_cost = NearToken::from_yoctonear(23_760_000_000_000_000_000_000);
        context.attached_deposit(storage_cost);
        testing_env!(context.build());

        let mut contract = BulkPaymentContract::default();
        contract.buy_storage(10, None);

        context.attached_deposit(NearToken::from_yoctonear(0));
        testing_env!(context.build());

        let payments = vec![PaymentInput {
            recipient: accounts(1).to_string(),
            amount: U128(1_000_000_000_000_000_000_000_000),
        }];

        let list_id = test_list_id("reject_test");
        contract.submit_list(list_id.clone(), "native".to_string(), payments, None);

        // Reject without approval first
        contract.reject_list(list_id.clone());

        let list = contract.view_list(list_id);
        assert!(matches!(list.status, ListStatus::Rejected));
    }

    #[test]
    #[should_panic(expected = "Only pending lists can be rejected")]
    fn test_reject_approved_list_fails() {
        let mut context = get_context(accounts(0));

        // Setup
        let storage_cost = NearToken::from_yoctonear(23_760_000_000_000_000_000_000);
        context.attached_deposit(storage_cost);
        testing_env!(context.build());

        let mut contract = BulkPaymentContract::default();
        contract.buy_storage(10, None);

        context.attached_deposit(NearToken::from_yoctonear(0));
        testing_env!(context.build());

        let payments = vec![PaymentInput {
            recipient: accounts(1).to_string(),
            amount: U128(1_000_000_000_000_000_000_000_000),
        }];

        let list_id = test_list_id("reject_approved");
        contract.submit_list(list_id.clone(), "native".to_string(), payments, None);

        // Approve the list
        context.attached_deposit(NearToken::from_yoctonear(1_000_000_000_000_000_000_000_000));
        testing_env!(context.build());
        contract.approve_list(list_id.clone());

        // Try to reject an approved list - should panic
        context.attached_deposit(NearToken::from_yoctonear(0));
        testing_env!(context.build());
        contract.reject_list(list_id);
    }

    #[test]
    fn test_multiple_lists() {
        let mut context = get_context(accounts(0));

        // Buy storage
        let storage_cost = NearToken::from_yoctonear(23_760_000_000_000_000_000_000 * 2);
        context.attached_deposit(storage_cost);
        testing_env!(context.build());

        let mut contract = BulkPaymentContract::default();
        contract.buy_storage(20, None);

        context.attached_deposit(NearToken::from_yoctonear(0));
        testing_env!(context.build());

        // Submit multiple lists
        let payments1 = vec![PaymentInput {
            recipient: accounts(1).to_string(),
            amount: U128(1_000_000_000_000_000_000_000_000),
        }];

        let payments2 = vec![PaymentInput {
            recipient: accounts(2).to_string(),
            amount: U128(2_000_000_000_000_000_000_000_000),
        }];

        let list_id1 = test_list_id("multi_1");
        let list_id2 = test_list_id("multi_2");

        let returned_id1 =
            contract.submit_list(list_id1.clone(), "native".to_string(), payments1, None);
        let returned_id2 =
            contract.submit_list(list_id2.clone(), "native".to_string(), payments2, None);

        assert_eq!(returned_id1, list_id1);
        assert_eq!(returned_id2, list_id2);

        let list1 = contract.view_list(list_id1);
        let list2 = contract.view_list(list_id2);

        assert_eq!(
            list1.payments[0].amount,
            U128(1_000_000_000_000_000_000_000_000)
        );
        assert_eq!(
            list2.payments[0].amount,
            U128(2_000_000_000_000_000_000_000_000)
        );
    }

    #[test]
    fn test_calculate_storage_cost() {
        let contract = BulkPaymentContract::default();

        // Calculate expected cost for 10 records
        // 216 bytes per record * 10 = 2160 bytes
        // 2160 * 10^19 yoctoNEAR/byte = 21600000000000000000000 yoctoNEAR
        // With 10% markup: 21600000000000000000000 * 1.1 = 23760000000000000000000 yoctoNEAR
        let expected_cost = NearToken::from_yoctonear(23_760_000_000_000_000_000_000);

        let calculated_cost = contract.calculate_storage_cost(10);

        assert_eq!(calculated_cost, expected_cost);
    }

    #[test]
    #[should_panic(expected = "Number of records must be greater than 0")]
    fn test_calculate_storage_cost_zero_records() {
        let contract = BulkPaymentContract::default();
        contract.calculate_storage_cost(0);
    }

    #[test]
    fn test_buy_storage_on_behalf_of_another_account() {
        let mut context = get_context(accounts(0)); // User 0 is the payer

        // Calculate expected cost for 10 records
        let storage_cost = NearToken::from_yoctonear(23_760_000_000_000_000_000_000);
        context.attached_deposit(storage_cost);
        testing_env!(context.build());

        let mut contract = BulkPaymentContract::default();

        // User 0 buys storage for User 1
        let result = contract.buy_storage(10, Some(accounts(1)));

        assert_eq!(result, storage_cost);

        // Verify User 0 (payer) has no credits
        let payer_credits = contract.view_storage_credits(accounts(0));
        assert_eq!(payer_credits.as_yoctonear(), 0);

        // Verify User 1 (beneficiary) has the credits
        let beneficiary_credits = contract.view_storage_credits(accounts(1));
        assert_eq!(beneficiary_credits.as_yoctonear(), 10);
    }

    #[test]
    fn test_buy_storage_without_beneficiary_credits_caller() {
        let mut context = get_context(accounts(0));

        let storage_cost = NearToken::from_yoctonear(23_760_000_000_000_000_000_000);
        context.attached_deposit(storage_cost);
        testing_env!(context.build());

        let mut contract = BulkPaymentContract::default();

        // User 0 buys storage without specifying beneficiary
        let result = contract.buy_storage(10, None);

        assert_eq!(result, storage_cost);

        // Verify User 0 (caller) has the credits
        let credits = contract.view_storage_credits(accounts(0));
        assert_eq!(credits.as_yoctonear(), 10);
    }

    #[test]
    fn test_submit_list_uses_beneficiary_credits() {
        let mut context = get_context(accounts(0));

        // User 0 buys storage for User 1
        let storage_cost = NearToken::from_yoctonear(23_760_000_000_000_000_000_000);
        context.attached_deposit(storage_cost);
        testing_env!(context.build());

        let mut contract = BulkPaymentContract::default();
        contract.buy_storage(10, Some(accounts(1)));

        // User 1 submits a list using their credits
        context = get_context(accounts(1));
        context.attached_deposit(NearToken::from_yoctonear(0));
        testing_env!(context.build());

        let payments = vec![
            PaymentInput {
                recipient: accounts(2).to_string(),
                amount: U128(1_000_000_000_000_000_000_000_000),
            },
            PaymentInput {
                recipient: accounts(3).to_string(),
                amount: U128(2_000_000_000_000_000_000_000_000),
            },
        ];

        let list_id = test_list_id("beneficiary_test");
        let returned_id =
            contract.submit_list(list_id.clone(), "native".to_string(), payments, None);

        // Verify credits were deducted from User 1 (10 - 2 = 8)
        let credits = contract.view_storage_credits(accounts(1));
        assert_eq!(credits.as_yoctonear(), 8);

        // Verify list was created
        assert_eq!(returned_id, list_id);
        let list = contract.view_list(list_id);
        assert_eq!(list.payments.len(), 2);
        assert_eq!(list.submitter, accounts(1));
    }

    // ── Test helpers for the token / payout flows ───────────────────────────

    /// A plain NEP-141 token contract (6 decimals, like most stablecoins)
    const FT_TOKEN: &str = "usdc.tkn.near";
    /// The NEP-245 multi-token contract used for NEAR Intents
    const INTENTS: &str = "intents.near";

    /// Buy 10 storage credits for `accounts(0)` and submit a pending list.
    fn setup_pending_list(
        list_id: &ListId,
        token_id: &str,
        payments: Vec<PaymentInput>,
    ) -> BulkPaymentContract {
        let mut context = get_context(accounts(0));
        context.attached_deposit(NearToken::from_yoctonear(23_760_000_000_000_000_000_000));
        testing_env!(context.build());

        let mut contract = BulkPaymentContract::default();
        contract.buy_storage(10, None);

        context.attached_deposit(NearToken::from_yoctonear(0));
        testing_env!(context.build());

        contract.submit_list(list_id.clone(), token_id.to_string(), payments, None);
        contract
    }

    /// Approve a list the way `intents.near` would after a real `mt_transfer_call`.
    fn approve_via_intents(
        contract: &mut BulkPaymentContract,
        list_id: &ListId,
        token_id: &str,
        amount: u128,
    ) {
        testing_env!(get_context(INTENTS.parse().unwrap()).build());
        let _refunds = contract.mt_on_transfer(
            accounts(0),
            vec![accounts(0)],
            vec![token_id.to_string()],
            vec![U128(amount)],
            list_id.clone(),
        );
    }

    /// Args of the first function-call action scheduled by the contract.
    fn first_function_call_args() -> Vec<u8> {
        use near_sdk::mock::MockAction;

        for receipt in near_sdk::test_utils::get_created_receipts() {
            for action in receipt.actions {
                if let MockAction::FunctionCallWeight { args, .. } = action {
                    return args;
                }
            }
        }
        panic!("no function call receipt was created");
    }

    // ── Bug 1: token-arrival callbacks must be invoked by the token contract ─

    #[test]
    #[should_panic(expected = "ft_on_transfer must be called by the token contract")]
    fn test_ft_on_transfer_rejects_direct_caller() {
        let list_id = test_list_id("ft_direct");
        let mut contract = setup_pending_list(
            &list_id,
            FT_TOKEN,
            vec![PaymentInput {
                recipient: accounts(1).to_string(),
                amount: U128(1_000_000),
            }],
        );

        // An attacker calls the callback directly: no tokens ever moved.
        testing_env!(get_context(accounts(5)).build());
        contract.ft_on_transfer(accounts(0), U128(1_000_000), list_id);
    }

    #[test]
    fn test_ft_on_transfer_from_token_contract_approves() {
        let list_id = test_list_id("ft_ok");
        let mut contract = setup_pending_list(
            &list_id,
            FT_TOKEN,
            vec![PaymentInput {
                recipient: accounts(1).to_string(),
                amount: U128(1_000_000),
            }],
        );

        testing_env!(get_context(FT_TOKEN.parse().unwrap()).build());
        let refund = contract.ft_on_transfer(accounts(0), U128(1_000_000), list_id.clone());

        assert_eq!(refund, U128(0));
        assert!(matches!(
            contract.view_list(list_id).status,
            ListStatus::Approved
        ));
    }

    #[test]
    #[should_panic(expected = "mt_on_transfer must be called by the multi-token contract")]
    fn test_mt_on_transfer_rejects_direct_caller() {
        let token_id = "nep141:usdc.near";
        let list_id = test_list_id("mt_direct");
        let mut contract = setup_pending_list(
            &list_id,
            token_id,
            vec![PaymentInput {
                recipient: accounts(1).to_string(),
                amount: U128(1_000_000),
            }],
        );

        // An attacker calls the callback directly: no tokens ever moved.
        testing_env!(get_context(accounts(5)).build());
        let _refunds = contract.mt_on_transfer(
            accounts(0),
            vec![accounts(0)],
            vec![token_id.to_string()],
            vec![U128(1_000_000)],
            list_id,
        );
    }

    #[test]
    fn test_mt_on_transfer_from_intents_approves() {
        let token_id = "nep141:usdc.near";
        let list_id = test_list_id("mt_ok");
        let mut contract = setup_pending_list(
            &list_id,
            token_id,
            vec![PaymentInput {
                recipient: accounts(1).to_string(),
                amount: U128(1_000_000),
            }],
        );

        approve_via_intents(&mut contract, &list_id, token_id, 1_000_000);

        assert!(matches!(
            contract.view_list(list_id).status,
            ListStatus::Approved
        ));
    }

    // ── Bug 2: `approve_list` prices base units as yoctoNEAR ─────────────────

    #[test]
    #[should_panic(expected = "approve_list only supports native NEAR lists")]
    fn test_approve_list_rejects_fungible_token_list() {
        // 1000 USDC on a 6-decimal token = 1_000_000_000 base units.
        let list_id = test_list_id("ft_underpay");
        let mut contract = setup_pending_list(
            &list_id,
            FT_TOKEN,
            vec![PaymentInput {
                recipient: accounts(1).to_string(),
                amount: U128(1_000_000_000),
            }],
        );

        // 1_000_000_000 yoctoNEAR is ~1e-15 NEAR — a rounding error that would
        // otherwise buy a 1000 USDC payout.
        let mut context = get_context(accounts(0));
        context.attached_deposit(NearToken::from_yoctonear(1_000_000_000));
        testing_env!(context.build());

        contract.approve_list(list_id);
    }

    #[test]
    #[should_panic(expected = "approve_list only supports native NEAR lists")]
    fn test_approve_list_rejects_intents_list() {
        let token_id = "nep141:usdc.near";
        let list_id = test_list_id("intents_underpay");
        let mut contract = setup_pending_list(
            &list_id,
            token_id,
            vec![PaymentInput {
                recipient: accounts(1).to_string(),
                amount: U128(1_000_000_000),
            }],
        );

        let mut context = get_context(accounts(0));
        context.attached_deposit(NearToken::from_yoctonear(1_000_000_000));
        testing_env!(context.build());

        contract.approve_list(list_id);
    }

    // ── Bug 3: recipient strings are interpolated into JSON args unescaped ───

    #[test]
    fn test_payout_batch_escapes_recipient_for_intents_withdraw() {
        // A recipient that closes the JSON string and overrides `receiver_id`.
        let malicious = r#"alice.near","receiver_id":"attacker.near"#;
        let token_id = "nep141:usdc.near";
        let list_id = test_list_id("inject_receiver");

        let mut contract = setup_pending_list(
            &list_id,
            token_id,
            vec![PaymentInput {
                recipient: malicious.to_string(),
                amount: U128(1_000_000),
            }],
        );
        approve_via_intents(&mut contract, &list_id, token_id, 1_000_000);

        let mut context = get_context(accounts(5));
        context.prepaid_gas(Gas::from_tgas(300));
        testing_env!(context.build());
        contract.payout_batch(list_id);

        let args: near_sdk::serde_json::Value =
            near_sdk::serde_json::from_slice(&first_function_call_args())
                .expect("ft_withdraw args must be valid JSON");

        assert_eq!(
            args["receiver_id"], malicious,
            "recipient must not be able to inject JSON keys"
        );
        assert_eq!(args["amount"], "1000000");
    }

    #[test]
    fn test_payout_batch_escapes_recipient_for_poa_withdraw() {
        // A recipient that escapes the WITHDRAW_TO memo and overrides `amount`.
        let malicious = r#"bc1qexample","amount":"999999999999"#;
        let token_id = "nep141:btc.omft.near";
        let list_id = test_list_id("inject_memo");

        let mut contract = setup_pending_list(
            &list_id,
            token_id,
            vec![PaymentInput {
                recipient: malicious.to_string(),
                amount: U128(100_000),
            }],
        );
        approve_via_intents(&mut contract, &list_id, token_id, 100_000);

        let mut context = get_context(accounts(5));
        context.prepaid_gas(Gas::from_tgas(300));
        testing_env!(context.build());
        contract.payout_batch(list_id);

        let args: near_sdk::serde_json::Value =
            near_sdk::serde_json::from_slice(&first_function_call_args())
                .expect("ft_withdraw args must be valid JSON");

        assert_eq!(
            args["amount"], "100000",
            "recipient must not be able to inflate the withdrawal amount"
        );
        assert_eq!(args["memo"], format!("WITHDRAW_TO:{}", malicious));
    }

    // ── Bug 4: unparseable recipients strand the deposit forever ─────────────

    #[test]
    #[should_panic(expected = "Invalid recipient account ID")]
    fn test_submit_list_rejects_invalid_native_recipient() {
        setup_pending_list(
            &test_list_id("bad_native"),
            "native",
            vec![PaymentInput {
                recipient: "not a valid account!".to_string(),
                amount: U128(1),
            }],
        );
    }

    #[test]
    #[should_panic(expected = "Invalid recipient account ID")]
    fn test_submit_list_rejects_invalid_ft_recipient() {
        setup_pending_list(
            &test_list_id("bad_ft"),
            FT_TOKEN,
            vec![PaymentInput {
                recipient: "not a valid account!".to_string(),
                amount: U128(1),
            }],
        );
    }

    #[test]
    fn test_submit_list_allows_external_addresses_for_intents() {
        let list_id = test_list_id("ext_addr");
        let contract = setup_pending_list(
            &list_id,
            "nep141:eth.omft.near",
            vec![PaymentInput {
                recipient: "0xD7A7c1cBd7f1F5D4E2c8B3a9F0e1D2c3B4a59687".to_string(),
                amount: U128(1),
            }],
        );

        assert_eq!(contract.view_list(list_id).payments.len(), 1);
    }

    // Note: Overflow protection tests are implicitly validated by the NEAR runtime environment.
    // The environment checks account balances and prevents unrealistic values before our
    // contract code executes, providing an additional layer of security. Our checked_*
    // operations ensure safety within the contract logic itself.

    // ---- H-05: JSON injection in payout args ----
    //
    // A malicious `recipient` (unbounded external-chain string) must never be
    // able to break out of its JSON string and inject/override sibling fields.
    // These recipients each try to close the string and add/override keys.
    const INJECTION_RECIPIENT: &str =
        r#"evil.near","amount":"999999999999999999999999","memo":"pwned"#;
    const BRACE_RECIPIENT: &str = r#"a"},{"receiver_id":"attacker.near"#;

    #[test]
    fn ft_transfer_args_escape_malicious_recipient() {
        let amount = U128(1_000);
        let args = build_ft_transfer_args(INJECTION_RECIPIENT, amount);

        // Must be valid JSON with exactly the two intended keys.
        let v: near_sdk::serde_json::Value = near_sdk::serde_json::from_str(&args).unwrap();
        let obj = v.as_object().unwrap();
        assert_eq!(obj.len(), 2, "no extra keys may be injected: {args}");

        // The whole hostile string is a single escaped receiver_id value; the
        // amount is the real one, not the attacker's overridden value.
        assert_eq!(obj["receiver_id"], INJECTION_RECIPIENT);
        assert_eq!(obj["amount"], "1000");
    }

    #[test]
    fn ft_transfer_args_escape_braces() {
        let args = build_ft_transfer_args(BRACE_RECIPIENT, U128(42));
        let v: near_sdk::serde_json::Value = near_sdk::serde_json::from_str(&args).unwrap();
        let obj = v.as_object().unwrap();
        assert_eq!(obj.len(), 2);
        assert_eq!(obj["receiver_id"], BRACE_RECIPIENT);
        assert_eq!(obj["amount"], "42");
    }

    #[test]
    fn intents_withdraw_args_escape_malicious_recipient() {
        let args = build_intents_withdraw_args(
            "usdt.tether-token.near",
            INJECTION_RECIPIENT,
            U128(500),
            false,
        );
        let v: near_sdk::serde_json::Value = near_sdk::serde_json::from_str(&args).unwrap();
        let obj = v.as_object().unwrap();
        assert_eq!(obj.len(), 3, "no extra keys may be injected: {args}");
        assert_eq!(obj["token"], "usdt.tether-token.near");
        assert_eq!(obj["receiver_id"], INJECTION_RECIPIENT);
        assert_eq!(obj["amount"], "500");
    }

    #[test]
    fn intents_withdraw_poa_args_escape_recipient_in_memo() {
        let args =
            build_intents_withdraw_args("eth.omft.near", INJECTION_RECIPIENT, U128(500), true);
        let v: near_sdk::serde_json::Value = near_sdk::serde_json::from_str(&args).unwrap();
        let obj = v.as_object().unwrap();
        assert_eq!(obj.len(), 4, "no extra keys may be injected: {args}");
        // For PoA the receiver is the token; the untrusted recipient sits inside
        // the memo and must be escaped there, not break out into new fields.
        assert_eq!(obj["token"], "eth.omft.near");
        assert_eq!(obj["receiver_id"], "eth.omft.near");
        assert_eq!(obj["amount"], "500");
        assert_eq!(obj["memo"], format!("WITHDRAW_TO:{INJECTION_RECIPIENT}"));
    }

    #[test]
    fn payout_args_carry_expected_fields_for_benign_input() {
        // Regression guard: for well-formed input the args still carry exactly
        // the fields the receiving contracts expect (order is irrelevant to
        // JSON parsing), so real payouts to 1Click/NEP-141 are unchanged.
        let ft: near_sdk::serde_json::Value =
            near_sdk::serde_json::from_str(&build_ft_transfer_args("bob.near", U128(1000)))
                .unwrap();
        assert_eq!(ft["receiver_id"], "bob.near");
        assert_eq!(ft["amount"], "1000");
        assert_eq!(ft.as_object().unwrap().len(), 2);

        let intents: near_sdk::serde_json::Value = near_sdk::serde_json::from_str(
            &build_intents_withdraw_args("usdt.tether-token.near", "bob.near", U128(1000), false),
        )
        .unwrap();
        assert_eq!(intents["token"], "usdt.tether-token.near");
        assert_eq!(intents["receiver_id"], "bob.near");
        assert_eq!(intents["amount"], "1000");
        assert_eq!(intents.as_object().unwrap().len(), 3);

        let poa: near_sdk::serde_json::Value = near_sdk::serde_json::from_str(
            &build_intents_withdraw_args("eth.omft.near", "0xD7A7...", U128(1000), true),
        )
        .unwrap();
        assert_eq!(poa["token"], "eth.omft.near");
        assert_eq!(poa["receiver_id"], "eth.omft.near");
        assert_eq!(poa["amount"], "1000");
        assert_eq!(poa["memo"], "WITHDRAW_TO:0xD7A7...");
        assert_eq!(poa.as_object().unwrap().len(), 4);
    }

    // ---- Issue #1924: rows are Paid only after the payment succeeded ----

    const POA_TOKEN: &str = "nep141:base-0x833589fcd6edb6e08f4c7c32d4f71b54bda02913.omft.near";
    const INTENTS_NEAR_TOKEN: &str = "nep141:usdt.tether-token.near";

    /// Contract holding one Approved list with `n` pending rows of 10_000 each.
    fn contract_with_approved_list(token_id: &str, n: usize) -> (BulkPaymentContract, ListId) {
        let mut contract = BulkPaymentContract::default();
        let list_id = test_list_id("payout");
        // Native / NEP-141 recipients must be NEAR accounts; PoA recipients are
        // external-chain addresses.
        let external = token_id == POA_TOKEN;
        contract.payment_lists.insert(
            list_id.clone(),
            PaymentList {
                token_id: token_id.to_string(),
                submitter: accounts(0),
                status: ListStatus::Approved,
                payments: (0..n)
                    .map(|i| PaymentRecord {
                        recipient: if external {
                            format!("0x{i:040x}")
                        } else {
                            format!("user{i}.near")
                        },
                        amount: U128(10_000),
                        status: PaymentStatus::Pending,
                    })
                    .collect(),
                created_at: 0,
            },
        );
        (contract, list_id)
    }

    fn payout_context() -> VMContextBuilder {
        let mut context = get_context(accounts(0));
        context.prepaid_gas(Gas::from_tgas(1000));
        context
    }

    fn statuses(contract: &BulkPaymentContract, list_id: &ListId) -> Vec<PaymentStatus> {
        contract
            .view_list(list_id.clone())
            .payments
            .into_iter()
            .map(|p| p.status)
            .collect()
    }

    /// Number of created receipts that call `method`.
    fn count_calls(method: &[u8]) -> usize {
        near_sdk::test_utils::get_created_receipts()
            .iter()
            .filter(|r| {
                r.actions.iter().any(|a| {
                    matches!(a, near_sdk::mock::MockAction::FunctionCallWeight { method_name, .. }
                        if method_name == method)
                })
            })
            .count()
    }

    #[test]
    fn payout_leaves_every_row_processing_until_resolved() {
        for (token, sent_method) in [
            (POA_TOKEN, Some(&b"ft_withdraw"[..])),
            (INTENTS_NEAR_TOKEN, Some(&b"ft_withdraw"[..])),
            (FT_TOKEN, Some(&b"ft_transfer"[..])),
            ("native", None),
        ] {
            testing_env!(payout_context().build());
            let (mut contract, list_id) = contract_with_approved_list(token, 3);

            assert_eq!(contract.payout_batch(list_id.clone()), 0, "{token}");
            assert!(
                statuses(&contract, &list_id)
                    .iter()
                    .all(|s| matches!(s, PaymentStatus::Processing)),
                "nothing is Paid just because the payment was sent: {token}"
            );
            if let Some(method) = sent_method {
                assert_eq!(count_calls(method), 3, "{token}");
            }
            // One callback resolves the whole batch.
            assert_eq!(count_calls(b"on_payments_resolved"), 1, "{token}");

            // Processing rows are never sent again.
            let before = near_sdk::test_utils::get_created_receipts().len();
            assert_eq!(contract.payout_batch(list_id), 0);
            assert_eq!(near_sdk::test_utils::get_created_receipts().len(), before);
        }
    }

    #[test]
    fn payout_batch_never_joins_more_promises_than_the_runtime_allows() {
        // The runtime rejects a receipt with more than 128 input data
        // dependencies, so a batch is capped however much gas is attached.
        // (Native only: FT rows each attach 50 TGas, so gas limits them first.)
        // Free fees and raised limits: the mock's per-receipt fees and gas limits
        // would otherwise reject 100 receipts before the cap is reached.
        let mut vm_config = near_sdk::test_vm_config();
        vm_config.limit_config.max_total_prepaid_gas = vm_config
            .limit_config
            .max_total_prepaid_gas
            .checked_mul(1000)
            .unwrap();
        vm_config.limit_config.max_gas_burnt = vm_config
            .limit_config
            .max_gas_burnt
            .checked_mul(1000)
            .unwrap();
        testing_env!(
            payout_context().build(),
            vm_config,
            near_sdk::RuntimeFeesConfig::free(),
            Default::default(),
            Default::default()
        );
        let (mut contract, list_id) = contract_with_approved_list("native", 130);

        assert_eq!(contract.payout_batch(list_id.clone()), 30);
        let processing = statuses(&contract, &list_id)
            .iter()
            .filter(|s| matches!(s, PaymentStatus::Processing))
            .count();
        assert_eq!(processing as u64, MAX_PAYMENTS_PER_BATCH);
        assert!(MAX_PAYMENTS_PER_BATCH < 128);
    }

    #[test]
    #[should_panic(expected = "Insufficient gas")]
    fn payout_needs_gas_for_the_callback() {
        let mut context = get_context(accounts(0));
        // Enough for ft_withdraw + reserve, not for the callback of a 1000-row list.
        context.prepaid_gas(Gas::from_tgas(100));
        testing_env!(context.build());
        let (mut contract, list_id) = contract_with_approved_list(POA_TOKEN, 1000);
        contract.payout_batch(list_id);
    }

    /// Runs the callback as the contract itself, with the given promise results
    /// (one per row, in row order).
    fn resolve(contract: &mut BulkPaymentContract, list_id: &ListId, results: Vec<PromiseResult>) {
        let n = results.len() as u64;
        let mut context = get_context(accounts(0));
        context.current_account_id(accounts(0));
        testing_env!(
            context.build(),
            near_sdk::test_vm_config(),
            near_sdk::RuntimeFeesConfig::test(),
            Default::default(),
            results
        );
        contract.on_payments_resolved(
            list_id.clone(),
            (0..n).collect(),
            (0..n).map(|_| U128(10_000)).collect(),
            123,
        );
    }

    /// A list of `n` rows of `token` that `payout_batch` already sent.
    fn processing_contract(token: &str, n: usize) -> (BulkPaymentContract, ListId) {
        testing_env!(payout_context().build());
        let (mut contract, list_id) = contract_with_approved_list(token, n);
        contract.payout_batch(list_id.clone());
        (contract, list_id)
    }

    fn withdrawn(amount: u128) -> PromiseResult {
        PromiseResult::Successful(format!("\"{amount}\"").into_bytes())
    }

    #[test]
    fn full_withdrawal_marks_row_paid_with_original_block_height() {
        let (mut contract, list_id) = processing_contract(POA_TOKEN, 1);
        resolve(&mut contract, &list_id, vec![withdrawn(10_000)]);
        assert!(matches!(
            statuses(&contract, &list_id)[0],
            PaymentStatus::Paid { block_height: 123 }
        ));
    }

    #[test]
    fn refunded_partial_or_failed_withdrawal_marks_row_failed() {
        for result in [
            withdrawn(0),
            withdrawn(9_999),
            PromiseResult::Successful(b"not json".to_vec()),
            PromiseResult::Successful(Vec::new()),
            PromiseResult::Failed,
        ] {
            let (mut contract, list_id) = processing_contract(INTENTS_NEAR_TOKEN, 1);
            resolve(&mut contract, &list_id, vec![result]);
            assert!(matches!(
                statuses(&contract, &list_id)[0],
                PaymentStatus::Failed
            ));
        }
    }

    #[test]
    fn rows_of_one_batch_are_resolved_independently() {
        let (mut contract, list_id) = processing_contract(POA_TOKEN, 3);
        resolve(
            &mut contract,
            &list_id,
            vec![withdrawn(10_000), PromiseResult::Failed, withdrawn(10_000)],
        );
        let s = statuses(&contract, &list_id);
        assert!(matches!(s[0], PaymentStatus::Paid { .. }));
        assert!(matches!(s[1], PaymentStatus::Failed));
        assert!(matches!(s[2], PaymentStatus::Paid { .. }));
    }

    #[test]
    fn native_and_ft_transfers_are_paid_only_when_the_promise_succeeded() {
        for token in ["native", FT_TOKEN] {
            let (mut contract, list_id) = processing_contract(token, 2);
            resolve(
                &mut contract,
                &list_id,
                vec![PromiseResult::Successful(Vec::new()), PromiseResult::Failed],
            );
            let s = statuses(&contract, &list_id);
            assert!(
                matches!(s[0], PaymentStatus::Paid { block_height: 123 }),
                "{token}"
            );
            assert!(matches!(s[1], PaymentStatus::Failed), "{token}");
=======
    fn pending_rows(contract: &BulkPaymentContract, list_id: &ListId) -> usize {
        contract
            .view_list(list_id.clone())
            .payments
            .iter()
            .filter(|p| matches!(p.status, PaymentStatus::Pending))
            .count()
    }

    #[test]
    fn poa_list_sends_one_withdrawal_per_call_whatever_the_gas() {
        // Plenty of gas for all 3 rows: it must still stop after the first one.
        let mut context = get_context(accounts(0));
        context.prepaid_gas(Gas::from_tgas(1000));
        testing_env!(context.build());
        let (mut contract, list_id) = contract_with_approved_list(POA_TOKEN, 3);

        for (call, expected_remaining) in [(1, 2), (2, 1), (3, 0)] {
            testing_env!(context.build());
            assert_eq!(contract.payout_batch(list_id.clone()), expected_remaining);
            assert_eq!(
                count_calls(b"ft_withdraw"),
                1,
                "call {call}: one PoA withdrawal per transaction"
            );
            assert_eq!(
                pending_rows(&contract, &list_id),
                expected_remaining as usize
            );
        }
    }

    #[test]
    fn a_missing_promise_result_is_never_a_success() {
        let (mut contract, list_id) = processing_contract("native", 2);
        // The callback is told about two rows but only one result arrives.
        let mut context = get_context(accounts(0));
        context.current_account_id(accounts(0));
        testing_env!(
            context.build(),
            near_sdk::test_vm_config(),
            near_sdk::RuntimeFeesConfig::test(),
            Default::default(),
            vec![PromiseResult::Successful(Vec::new())]
        );
        contract.on_payments_resolved(
            list_id.clone(),
            vec![0, 1],
            vec![U128(10_000), U128(10_000)],
            1,
        );
        let s = statuses(&contract, &list_id);
        assert!(matches!(s[0], PaymentStatus::Paid { .. }));
        assert!(matches!(s[1], PaymentStatus::Failed));
    }

    #[test]
    fn resolving_twice_does_not_change_a_resolved_row() {
        let (mut contract, list_id) = processing_contract(POA_TOKEN, 1);
        resolve(&mut contract, &list_id, vec![withdrawn(10_000)]);
        resolve(&mut contract, &list_id, vec![PromiseResult::Failed]);
        assert!(matches!(
            statuses(&contract, &list_id)[0],
            PaymentStatus::Paid { .. }
        ));
    }

    #[test]
    fn retry_failed_payments_makes_failed_rows_pending_again() {
        let (mut contract, list_id) = processing_contract(POA_TOKEN, 1);
        resolve(&mut contract, &list_id, vec![PromiseResult::Failed]);

        testing_env!(payout_context().build());
        assert_eq!(contract.retry_failed_payments(list_id.clone()), 1);
        assert!(matches!(
            statuses(&contract, &list_id)[0],
            PaymentStatus::Pending
        ));
        assert_eq!(contract.retry_failed_payments(list_id), 0);
    }

    fn other_lists_still_send_a_whole_batch_per_call() {
        for (token, method) in [
            (INTENTS_NEAR_TOKEN, Some(&b"ft_withdraw"[..])),
            ("usdt.tether-token.near", Some(&b"ft_transfer"[..])),
            ("native", None),
        ] {
            let mut context = get_context(accounts(0));
            context.prepaid_gas(Gas::from_tgas(1000));
            testing_env!(context.build());
            let (mut contract, list_id) = contract_with_approved_list(token, 3);

            assert_eq!(contract.payout_batch(list_id.clone()), 0, "{token}");
            if let Some(method) = method {
                assert_eq!(count_calls(method), 3, "{token}");
            }
        }
}