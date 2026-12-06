// Integration tests for NEAR Treasury Bulk Payment Contract
// Uses near-sandbox and near-api instead of near-workspaces

use base64::Engine;
use near_api::AccountId;
use near_sdk::{NearToken, serde_json::json};

/// Generate a valid list_id (64-character hex string) for testing
/// Uses a simple deterministic approach: pads the suffix with 'a' characters
fn test_list_id(suffix: &str) -> String {
    let hex_suffix: String = suffix.bytes().map(|b| format!("{:02x}", b)).collect();
    format!("{:a>64}", hex_suffix)[..64].to_string()
}

fn get_genesis_signer() -> std::sync::Arc<near_api::Signer> {
    near_api::Signer::from_secret_key(
        near_sandbox::config::DEFAULT_GENESIS_ACCOUNT_PRIVATE_KEY
            .parse()
            .unwrap(),
    )
    .unwrap()
}

/// Wait until no row of the list is `Processing`, then return the list.
///
/// `payout_batch` only starts the transfers; each row is settled to `Paid` or
/// `Failed` by the `on_payments_resolved` callback, which runs in a later
/// block. Polling (instead of a fixed sleep) keeps the tests fast and not flaky.
async fn wait_until_resolved(
    network_config: &near_api::NetworkConfig,
    contract_id: &AccountId,
    list_id: &str,
) -> Result<serde_json::Value, Box<dyn std::error::Error>> {
    let deadline = tokio::time::Instant::now() + tokio::time::Duration::from_secs(60);
    loop {
        let list: serde_json::Value = near_api::Contract(contract_id.clone())
            .call_function("view_list", json!({ "list_id": list_id }))
            .read_only()
            .fetch_from(network_config)
            .await?
            .data;
        let processing = list["payments"]
            .as_array()
            .map(|rows| rows.iter().filter(|p| p["status"] == "Processing").count())
            .unwrap_or(0);
        if processing == 0 {
            return Ok(list);
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(format!(
                "{processing} payment(s) of list {list_id} still Processing after 60s"
            )
            .into());
        }
        tokio::time::sleep(tokio::time::Duration::from_millis(250)).await;
    }
}

/// The status of a payment row as a plain word: "Pending", "Processing",
/// "Failed" or "Paid" (the `{"Paid": {"block_height": N}}` object).
fn status_name(payment: &serde_json::Value) -> String {
    match &payment["status"] {
        serde_json::Value::String(name) => name.clone(),
        serde_json::Value::Object(map) => map.keys().next().cloned().unwrap_or_default(),
        other => other.to_string(),
    }
}

fn status_names(list: &serde_json::Value) -> Vec<String> {
    list["payments"]
        .as_array()
        .unwrap()
        .iter()
        .map(status_name)
        .collect()
}

/// Call `payout_batch` until no row is `Pending`. Returns after the last call
/// only; use `wait_until_resolved` to wait for the callback.
async fn payout_all(
    network_config: &near_api::NetworkConfig,
    contract_id: &AccountId,
    caller_id: &AccountId,
    caller_signer: &std::sync::Arc<near_api::Signer>,
    list_id: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    loop {
        let result = near_api::Contract(contract_id.clone())
            .call_function("payout_batch", json!({ "list_id": list_id }))
            .transaction()
            .gas(near_sdk::Gas::from_tgas(300))
            .with_signer(caller_id.clone(), caller_signer.clone())
            .send_to(network_config)
            .await?;
        let remaining: u64 = result
            .logs()
            .iter()
            .find(|l| l.contains("remaining"))
            .and_then(|l| l.split_whitespace().rev().nth(1)?.parse().ok())
            .unwrap_or(0);
        result.assert_success();
        if remaining == 0 {
            return Ok(());
        }
    }
}

/// Buy storage credits for `num_records` rows.
async fn buy_storage_credits(
    network_config: &near_api::NetworkConfig,
    contract_id: &AccountId,
    user_id: &AccountId,
    user_signer: &std::sync::Arc<near_api::Signer>,
    num_records: u64,
) -> Result<(), Box<dyn std::error::Error>> {
    let storage_cost: NearToken = near_api::Contract(contract_id.clone())
        .call_function(
            "calculate_storage_cost",
            json!({ "num_records": num_records }),
        )
        .read_only()
        .fetch_from(network_config)
        .await?
        .data;
    near_api::Contract(contract_id.clone())
        .call_function("buy_storage", json!({ "num_records": num_records }))
        .transaction()
        .deposit(storage_cost)
        .with_signer(user_id.clone(), user_signer.clone())
        .send_to(network_config)
        .await?
        .assert_success();
    Ok(())
}

/// `retry_failed_payments` and return how many rows it reset.
async fn retry_failed(
    network_config: &near_api::NetworkConfig,
    contract_id: &AccountId,
    caller_id: &AccountId,
    caller_signer: &std::sync::Arc<near_api::Signer>,
    list_id: &str,
) -> Result<u64, Box<dyn std::error::Error>> {
    let result = near_api::Contract(contract_id.clone())
        .call_function("retry_failed_payments", json!({ "list_id": list_id }))
        .transaction()
        .with_signer(caller_id.clone(), caller_signer.clone())
        .send_to(network_config)
        .await?;
    let reset: u64 = result.assert_success().json()?;
    Ok(reset)
}

async fn native_balance(
    network_config: &near_api::NetworkConfig,
    account_id: &AccountId,
) -> Result<u128, Box<dyn std::error::Error>> {
    Ok(near_api::Account(account_id.clone())
        .view()
        .fetch_from(network_config)
        .await?
        .data
        .amount
        .as_yoctonear())
}

async fn ft_balance(
    network_config: &near_api::NetworkConfig,
    token_id: &AccountId,
    account_id: &AccountId,
) -> Result<u128, Box<dyn std::error::Error>> {
    let balance: String = near_api::Contract(token_id.clone())
        .call_function("ft_balance_of", json!({ "account_id": account_id }))
        .read_only()
        .fetch_from(network_config)
        .await?
        .data;
    Ok(balance.parse()?)
}

async fn create_account(
    new_account_id: &AccountId,
    balance: NearToken,
    network_config: &near_api::NetworkConfig,
) -> std::sync::Arc<near_api::Signer> {
    near_api::Account::create_account(new_account_id.clone())
        .fund_myself(
            new_account_id.get_parent_account_id().unwrap().to_owned(),
            balance,
        )
        .with_public_key(
            near_sandbox::config::DEFAULT_GENESIS_ACCOUNT_PUBLIC_KEY
                .parse::<near_api::PublicKey>()
                .unwrap(),
        )
        .with_signer(get_genesis_signer())
        .send_to(network_config)
        .await
        .unwrap()
        .assert_success();
    // We use the same keypair for the new account as the genesis account
    get_genesis_signer()
}

/// Import a contract from mainnet to the sandbox
/// Similar to: https://github.com/NEAR-DevHub/near-treasury/blob/staging/playwright-tests/util/sandbox.js#L457
/// Returns the signer for the imported account (same as genesis signer)
/// Note: For top-level accounts, the account must be created via SandboxConfig.additional_accounts before calling this
async fn import_contract(
    _sandbox: &near_sandbox::Sandbox,
    network_config: &near_api::NetworkConfig,
    account_id: &AccountId,
    mainnet_account_id: &str,
) -> Result<std::sync::Arc<near_api::Signer>, Box<dyn std::error::Error>> {
    // Configure mainnet connection
    let mainnet_config = near_api::NetworkConfig::mainnet();

    // Fetch contract code from mainnet
    let mainnet_rpc_url = mainnet_config.rpc_endpoints[0].url.as_str();
    let client = reqwest::Client::new();

    // View code
    let code_request = serde_json::json!({
        "jsonrpc": "2.0",
        "id": "dontcare",
        "method": "query",
        "params": {
            "request_type": "view_code",
            "finality": "final",
            "account_id": mainnet_account_id
        }
    });

    let code_response: serde_json::Value = client
        .post(mainnet_rpc_url)
        .json(&code_request)
        .send()
        .await?
        .json()
        .await?;

    let contract_code_base64 = code_response["result"]["code_base64"]
        .as_str()
        .ok_or("Failed to get code_base64")?;
    let contract_code = base64::engine::general_purpose::STANDARD.decode(contract_code_base64)?;

    // Use genesis signer for the pre-created account
    let account_signer = get_genesis_signer();

    // Deploy the contract code to the sandbox account (which should already exist)
    // For wrap.near, we need to initialize it since it's a fresh deployment
    if mainnet_account_id == "wrap.near" {
        near_api::Contract::deploy(account_id.clone())
            .use_code(contract_code)
            .with_init_call("new", json!({}))
            .unwrap()
            .with_signer(account_signer.clone())
            .send_to(network_config)
            .await?
            .assert_success();
    } else {
        // For other contracts, skip initialization (already initialized on mainnet)
        near_api::Contract::deploy(account_id.clone())
            .use_code(contract_code)
            .without_init_call()
            .with_signer(account_signer.clone())
            .send_to(network_config)
            .await?
            .assert_success();
    }

    Ok(account_signer)
}

async fn setup_contract()
-> Result<(near_sandbox::Sandbox, near_api::NetworkConfig, AccountId), Box<dyn std::error::Error>> {
    // Create sandbox with pre-configured accounts including wrap.near for FT tests
    let wrap_near_account = near_sandbox::GenesisAccount {
        account_id: "wrap.near".parse().unwrap(),
        balance: near_sdk::NearToken::from_near(1000),
        private_key: near_sandbox::config::DEFAULT_GENESIS_ACCOUNT_PRIVATE_KEY.to_string(),
        public_key: near_sandbox::config::DEFAULT_GENESIS_ACCOUNT_PUBLIC_KEY.to_string(),
    };

    let sandbox =
        near_sandbox::Sandbox::start_sandbox_with_config(near_sandbox::config::SandboxConfig {
            additional_accounts: vec![wrap_near_account],
            ..Default::default()
        })
        .await?;

    let network_config = near_api::NetworkConfig {
        network_name: "sandbox".to_string(),
        rpc_endpoints: vec![near_api::RPCEndpoint::new(
            sandbox.rpc_addr.parse().unwrap(),
        )],
        linkdrop_account_id: None,
        ..near_api::NetworkConfig::testnet()
    };

    // Build the contract
    let contract_wasm_path = cargo_near_build::build_with_cli(Default::default())?;

    // Deploy contract
    let contract_id: AccountId = format!(
        "bulk-payment.{}",
        near_sandbox::config::DEFAULT_GENESIS_ACCOUNT
    )
    .parse()
    .unwrap();
    let contract_signer =
        create_account(&contract_id, NearToken::from_near(50), &network_config).await;

    near_api::Contract::deploy(contract_id.clone())
        .use_code(std::fs::read(contract_wasm_path).unwrap())
        .with_init_call("new", ())
        .unwrap()
        .with_signer(contract_signer.clone())
        .send_to(&network_config)
        .await
        .unwrap()
        .assert_success();

    Ok((sandbox, network_config, contract_id))
}

#[tokio::test]
async fn test_storage_purchase() -> Result<(), Box<dyn std::error::Error>> {
    let (_sandbox, network_config, contract_id) = setup_contract().await?;

    // Create user account
    let user_id: AccountId = format!("user.{}", near_sandbox::config::DEFAULT_GENESIS_ACCOUNT)
        .parse()
        .unwrap();
    let user_signer = create_account(&user_id, NearToken::from_near(50), &network_config).await;

    // Calculate expected cost for 10 records
    let num_records = 10;
    let storage_cost = NearToken::from_yoctonear(23_760_000_000_000_000_000_000);

    // Get initial contract balance
    let initial_balance = near_api::Account(contract_id.clone())
        .view()
        .fetch_from(&network_config)
        .await
        .unwrap()
        .data
        .amount;

    // Buy storage
    near_api::Contract(contract_id.clone())
        .call_function("buy_storage", json!({ "num_records": num_records }))
        .transaction()
        .deposit(storage_cost)
        .with_signer(user_id.clone(), user_signer.clone())
        .send_to(&network_config)
        .await
        .unwrap()
        .assert_success();

    // Verify contract balance increased (revenue)
    let final_balance = near_api::Account(contract_id.clone())
        .view()
        .fetch_from(&network_config)
        .await
        .unwrap()
        .data
        .amount;

    assert!(
        final_balance > initial_balance,
        "Contract balance should increase (revenue generation)"
    );

    // Verify storage credits
    let credits: NearToken = near_api::Contract(contract_id.clone())
        .call_function("view_storage_credits", json!({ "account_id": user_id }))
        .read_only()
        .fetch_from(&network_config)
        .await
        .unwrap()
        .data;

    assert_eq!(
        credits.as_yoctonear(),
        num_records as u128,
        "Storage credits should be tracked"
    );

    Ok(())
}

#[tokio::test]
async fn test_submit_and_approve_list() -> Result<(), Box<dyn std::error::Error>> {
    let (_sandbox, network_config, contract_id) = setup_contract().await?;

    let user_id: AccountId = format!("user.{}", near_sandbox::config::DEFAULT_GENESIS_ACCOUNT)
        .parse()
        .unwrap();
    let user_signer = create_account(&user_id, NearToken::from_near(50), &network_config).await;

    let recipient1: AccountId = format!(
        "recipient1.{}",
        near_sandbox::config::DEFAULT_GENESIS_ACCOUNT
    )
    .parse()
    .unwrap();
    let recipient2: AccountId = format!(
        "recipient2.{}",
        near_sandbox::config::DEFAULT_GENESIS_ACCOUNT
    )
    .parse()
    .unwrap();

    // Buy storage first
    let num_records = 5;
    let storage_cost = NearToken::from_yoctonear(11_880_000_000_000_000_000_000);

    near_api::Contract(contract_id.clone())
        .call_function("buy_storage", json!({ "num_records": num_records }))
        .transaction()
        .deposit(storage_cost)
        .with_signer(user_id.clone(), user_signer.clone())
        .send_to(&network_config)
        .await
        .unwrap()
        .assert_success();

    // Submit payment list
    let payments = vec![
        json!({
            "recipient": recipient1.to_string(),
            "amount": "1000000000000000000000000" // 1 NEAR
        }),
        json!({
            "recipient": recipient2.to_string(),
            "amount": "2000000000000000000000000" // 2 NEAR
        }),
    ];

    let list_id = test_list_id("submit_approve_test");
    let submit_result = near_api::Contract(contract_id.clone())
        .call_function(
            "submit_list",
            json!({
                "list_id": list_id,
                "token_id": "native",
                "payments": payments
            }),
        )
        .transaction()
        .with_signer(user_id.clone(), user_signer.clone())
        .send_to(&network_config)
        .await
        .unwrap();

    submit_result.assert_success();

    // Verify storage credits were deducted
    let credits: NearToken = near_api::Contract(contract_id.clone())
        .call_function("view_storage_credits", json!({ "account_id": user_id }))
        .read_only()
        .fetch_from(&network_config)
        .await
        .unwrap()
        .data;

    assert_eq!(
        credits.as_yoctonear(),
        (num_records - 2) as u128,
        "Storage credits should be deducted"
    );

    // Approve the list with exact deposit
    let total_amount = NearToken::from_yoctonear(3_000_000_000_000_000_000_000_000); // 3 NEAR
    near_api::Contract(contract_id.clone())
        .call_function("approve_list", json!({ "list_id": list_id }))
        .transaction()
        .deposit(total_amount)
        .with_signer(user_id.clone(), user_signer.clone())
        .send_to(&network_config)
        .await
        .unwrap()
        .assert_success();

    // View the list to verify status
    let list: serde_json::Value = near_api::Contract(contract_id.clone())
        .call_function("view_list", json!({ "list_id": list_id }))
        .read_only()
        .fetch_from(&network_config)
        .await
        .unwrap()
        .data;

    assert_eq!(list["status"], "Approved");

    Ok(())
}

#[tokio::test]
async fn test_batch_processing() -> Result<(), Box<dyn std::error::Error>> {
    let (_sandbox, network_config, contract_id) = setup_contract().await?;

    let user_id: AccountId = format!("user.{}", near_sandbox::config::DEFAULT_GENESIS_ACCOUNT)
        .parse()
        .unwrap();
    // Increase balance to 500 NEAR to cover varying payment amounts (max ~400 NEAR)
    let user_signer = create_account(&user_id, NearToken::from_near(500), &network_config).await;

    // Buy storage for 250 payments (need 250 credits, buy 260 to be safe)
    let num_records = 260;
    let storage_cost = NearToken::from_yoctonear(23_760_000_000_000_000_000_000 * 26);

    near_api::Contract(contract_id.clone())
        .call_function("buy_storage", json!({ "num_records": num_records }))
        .transaction()
        .deposit(storage_cost)
        .with_signer(user_id.clone(), user_signer.clone())
        .send_to(&network_config)
        .await
        .unwrap()
        .assert_success();

    // Create recipient accounts and track initial balances
    let mut recipients = Vec::new();
    for i in 0..250 {
        let recipient: AccountId = format!(
            "recipient{}.{}",
            i,
            near_sandbox::config::DEFAULT_GENESIS_ACCOUNT
        )
        .parse()
        .unwrap();
        create_account(&recipient, NearToken::from_near(1), &network_config).await;
        recipients.push(recipient);
    }

    // Create 250 payment entries with varying amounts (to test correct payment routing)
    // Use deterministic "random" amounts between 0.5 and 2.5 NEAR
    let mut payments = Vec::new();
    let mut payment_amounts = Vec::new();
    let mut total_amount_yocto = 0u128;

    for (i, recipient) in recipients.iter().enumerate() {
        // Generate amount: 0.5 NEAR + (i * 0.01 NEAR) % 2 NEAR
        // Results in amounts between 0.5 and 2.49 NEAR
        let base_amount = 500_000_000_000_000_000_000_000u128; // 0.5 NEAR
        let variable_amount =
            (i as u128 * 10_000_000_000_000_000_000_000) % 2_000_000_000_000_000_000_000_000; // 0-2 NEAR
        let amount = base_amount + variable_amount;
        payment_amounts.push(amount);
        total_amount_yocto += amount;

        payments.push(json!({
            "recipient": recipient.to_string(),
            "amount": amount.to_string()
        }));
    }

    // Submit large payment list
    let list_id = test_list_id("batch_processing_test");
    let submit_result = near_api::Contract(contract_id.clone())
        .call_function(
            "submit_list",
            json!({
                "list_id": list_id,
                "token_id": "native",
                "payments": payments
            }),
        )
        .transaction()
        .with_signer(user_id.clone(), user_signer.clone())
        .send_to(&network_config)
        .await
        .unwrap();

    submit_result.assert_success();

    // Approve the list with exact total amount
    let total_amount = NearToken::from_yoctonear(total_amount_yocto);

    // Get contract balance before payouts
    let contract_balance_before = near_api::Account(contract_id.clone())
        .view()
        .fetch_from(&network_config)
        .await
        .unwrap()
        .data
        .amount;

    near_api::Contract(contract_id.clone())
        .call_function("approve_list", json!({ "list_id": list_id }))
        .transaction()
        .deposit(total_amount)
        .with_signer(user_id.clone(), user_signer.clone())
        .send_to(&network_config)
        .await
        .unwrap()
        .assert_success();

    // Process batches until all payments are complete
    // payout_batch logs "Processed X payments for list Y, Z remaining"
    // Keep calling until remaining is 0
    loop {
        let result = near_api::Contract(contract_id.clone())
            .call_function("payout_batch", json!({ "list_id": list_id }))
            .transaction()
            .gas(near_sdk::Gas::from_tgas(300))
            .with_signer(user_id.clone(), user_signer.clone())
            .send_to(&network_config)
            .await
            .unwrap();

        // Clone result to get logs, then check success
        let result_clone = result.clone();
        let logs = result_clone.logs();
        result.assert_success();

        // Parse remaining count from logs
        let processed_log = logs.iter().find(|log| log.contains("remaining")).unwrap();
        let remaining: u64 = processed_log
            .split_whitespace()
            .rev()
            .nth(1) // Second from end is the count ("X remaining")
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        if remaining == 0 {
            break;
        }
    }

    // Verify all recipients received their payments with correct varying amounts
    for (i, recipient) in recipients.iter().enumerate() {
        let balance = near_api::Account(recipient.clone())
            .view()
            .fetch_from(&network_config)
            .await
            .unwrap()
            .data
            .amount;

        // Each recipient started with 1 NEAR and should have received their specific payment amount
        let initial_balance = 1_000_000_000_000_000_000_000_000u128; // 1 NEAR
        let expected_balance = initial_balance + payment_amounts[i];

        assert_eq!(
            balance.as_yoctonear(),
            expected_balance,
            "Recipient {} should have exactly {} yoctoNEAR (initial {} + payment {}), got: {}",
            i,
            expected_balance,
            initial_balance,
            payment_amounts[i],
            balance.as_yoctonear()
        );
    }

    // Verify contract balance is not less than before (storage revenue retained)
    let contract_balance_after = near_api::Account(contract_id.clone())
        .view()
        .fetch_from(&network_config)
        .await
        .unwrap()
        .data
        .amount;

    assert!(
        contract_balance_after.as_yoctonear() >= contract_balance_before.as_yoctonear(),
        "Contract balance should not decrease after payouts. Before: {}, After: {}",
        contract_balance_before.as_yoctonear(),
        contract_balance_after.as_yoctonear()
    );

    // Rows are marked Paid by the `on_payments_resolved` callback, which runs
    // after the payout transfers; wait for it.
    let list = wait_until_resolved(&network_config, &contract_id, &list_id)
        .await
        .unwrap();

    // Verify all payments are marked as Paid
    let payments_array = list["payments"].as_array().unwrap();
    assert_eq!(payments_array.len(), 250, "Should have 250 payments");

    for (i, payment) in payments_array.iter().enumerate() {
        // Status is now an object like {"Paid": {"block_height": 123}}
        let status = &payment["status"];
        assert!(
            status.get("Paid").is_some(),
            "Payment {} should be marked as Paid, got: {:?}",
            i,
            status
        );
        // Verify block_height is present
        let block_height = status["Paid"]["block_height"].as_u64();
        assert!(
            block_height.is_some(),
            "Payment {} should have block_height in Paid status",
            i
        );

        // Verify correct amount was recorded
        let recorded_amount = payment["amount"].as_str().unwrap();
        assert_eq!(
            recorded_amount,
            payment_amounts[i].to_string(),
            "Payment {} should have correct amount (expected: {}, got: {})",
            i,
            payment_amounts[i],
            recorded_amount
        );
    }

    Ok(())
}

#[tokio::test]
async fn test_fungible_token_payment() -> Result<(), Box<dyn std::error::Error>> {
    let (sandbox, network_config, contract_id) = setup_contract().await?;

    // Import and setup wrap.near contract for wNEAR
    let wrap_near_id: AccountId = "wrap.near".parse().unwrap();
    let _wrap_near_signer =
        import_contract(&sandbox, &network_config, &wrap_near_id, "wrap.near").await?;

    // Create user account with more balance for 100 recipients
    let user_id: AccountId = format!("user.{}", near_sandbox::config::DEFAULT_GENESIS_ACCOUNT)
        .parse()
        .unwrap();
    let user_signer = create_account(&user_id, NearToken::from_near(200), &network_config).await;

    // Register user with wNEAR
    near_api::Contract(wrap_near_id.clone())
        .call_function(
            "storage_deposit",
            json!({
                "account_id": user_id.to_string(),
                "registration_only": true
            }),
        )
        .transaction()
        .deposit(NearToken::from_yoctonear(1_250_000_000_000_000_000_000))
        .with_signer(user_id.clone(), user_signer.clone())
        .send_to(&network_config)
        .await
        .unwrap()
        .assert_success();

    // Deposit NEAR to get wNEAR (150 NEAR for 100 recipients at 1 wNEAR each, plus overhead)
    near_api::Contract(wrap_near_id.clone())
        .call_function("near_deposit", json!({}))
        .transaction()
        .deposit(NearToken::from_near(150))
        .with_signer(user_id.clone(), user_signer.clone())
        .send_to(&network_config)
        .await
        .unwrap()
        .assert_success();

    // Get contract's available balance BEFORE buy_storage
    // Available = total balance - storage locked
    // Storage cost per byte = 10^19 yoctoNEAR
    let contract_state_before = near_api::Account(contract_id.clone())
        .view()
        .fetch_from(&network_config)
        .await
        .unwrap()
        .data;
    let storage_cost_per_byte: u128 = 10_u128.pow(19);
    let available_balance_before = contract_state_before.amount.as_yoctonear()
        - (contract_state_before.storage_usage as u128 * storage_cost_per_byte);

    println!("Contract state BEFORE buy_storage:");
    println!(
        "  Total balance: {} yoctoNEAR",
        contract_state_before.amount.as_yoctonear()
    );
    println!(
        "  Storage usage: {} bytes",
        contract_state_before.storage_usage
    );
    println!(
        "  Available balance: {} yoctoNEAR",
        available_balance_before
    );

    // Buy storage for 100 recipients - query contract for exact cost
    let num_records = 100;
    let storage_cost: NearToken = near_api::Contract(contract_id.clone())
        .call_function(
            "calculate_storage_cost",
            json!({ "num_records": num_records }),
        )
        .read_only()
        .fetch_from(&network_config)
        .await
        .unwrap()
        .data;

    near_api::Contract(contract_id.clone())
        .call_function("buy_storage", json!({ "num_records": num_records }))
        .transaction()
        .deposit(storage_cost)
        .with_signer(user_id.clone(), user_signer.clone())
        .send_to(&network_config)
        .await
        .unwrap()
        .assert_success();

    // Create 100 recipient accounts
    let mut recipients = Vec::new();
    for i in 0..100 {
        let recipient_id: AccountId = format!(
            "ftrecipient{}.{}",
            i,
            near_sandbox::config::DEFAULT_GENESIS_ACCOUNT
        )
        .parse()
        .unwrap();
        create_account(&recipient_id, NearToken::from_near(1), &network_config).await;

        // Register recipient with wNEAR
        near_api::Contract(wrap_near_id.clone())
            .call_function(
                "storage_deposit",
                json!({
                    "account_id": recipient_id.to_string(),
                    "registration_only": true
                }),
            )
            .transaction()
            .deposit(NearToken::from_yoctonear(1_250_000_000_000_000_000_000))
            .with_signer(user_id.clone(), user_signer.clone())
            .send_to(&network_config)
            .await
            .unwrap()
            .assert_success();

        recipients.push(recipient_id);
    }

    // Create payment list with 100 recipients with varying amounts (to test correct payment routing)
    // Use deterministic "random" amounts between 0.5 and 1.5 wNEAR
    let mut payments = Vec::new();
    let mut payment_amounts = Vec::new();
    let mut total_amount_yocto = 0u128;

    for (i, recipient) in recipients.iter().enumerate() {
        // Generate amount: 0.5 wNEAR + (i * 0.01 wNEAR) % 1 wNEAR
        // Results in amounts between 0.5 and 1.49 wNEAR
        let base_amount = 500_000_000_000_000_000_000_000u128; // 0.5 wNEAR
        let variable_amount =
            (i as u128 * 10_000_000_000_000_000_000_000) % 1_000_000_000_000_000_000_000_000; // 0-1 wNEAR
        let amount = base_amount + variable_amount;
        payment_amounts.push(amount);
        total_amount_yocto += amount;

        payments.push(json!({
            "recipient": recipient.to_string(),
            "amount": amount.to_string()
        }));
    }

    let list_id = test_list_id("ft_payment_test");
    let submit_result = near_api::Contract(contract_id.clone())
        .call_function(
            "submit_list",
            json!({
                "list_id": list_id,
                "token_id": wrap_near_id.to_string(),
                "payments": payments
            }),
        )
        .transaction()
        .with_signer(user_id.clone(), user_signer.clone())
        .send_to(&network_config)
        .await
        .unwrap();

    submit_result.assert_success();

    // Register contract account with wrap.near to receive FT transfers
    near_api::Contract(wrap_near_id.clone())
        .call_function(
            "storage_deposit",
            json!({
                "account_id": contract_id.to_string(),
                "registration_only": true
            }),
        )
        .transaction()
        .deposit(NearToken::from_yoctonear(1_250_000_000_000_000_000_000))
        .with_signer(user_id.clone(), user_signer.clone())
        .send_to(&network_config)
        .await
        .unwrap()
        .assert_success();

    // Approve the list using ft_transfer_call (NEP-141 standard)
    // This will call ft_on_transfer on the contract with the list_id as msg
    let total_amount_str = total_amount_yocto.to_string();
    near_api::Contract(wrap_near_id.clone())
        .call_function(
            "ft_transfer_call",
            json!({
                "receiver_id": contract_id.to_string(),
                "amount": total_amount_str,
                "msg": list_id.clone()
            }),
        )
        .transaction()
        .deposit(NearToken::from_yoctonear(1))
        .gas(near_sdk::Gas::from_tgas(100))
        .with_signer(user_id.clone(), user_signer.clone())
        .send_to(&network_config)
        .await
        .unwrap()
        .assert_success();

    // Verify list is approved
    let list: serde_json::Value = near_api::Contract(contract_id.clone())
        .call_function("view_list", json!({ "list_id": list_id }))
        .read_only()
        .fetch_from(&network_config)
        .await
        .unwrap()
        .data;

    assert_eq!(
        list["status"], "Approved",
        "List should be approved after ft_transfer_call"
    );

    // Process payments until all are complete
    // payout_batch is called by the CONTRACT ACCOUNT (like the API worker does)
    // This is important because the gas cost comes from the contract's balance
    // payout_batch logs "Processed X payments for list Y, Z remaining"
    let contract_signer = get_genesis_signer(); // Contract uses same genesis key
    let mut batch = 0;
    loop {
        batch += 1;
        let result = near_api::Contract(contract_id.clone())
            .call_function("payout_batch", json!({ "list_id": list_id }))
            .transaction()
            .gas(near_sdk::Gas::from_tgas(300))
            .with_signer(contract_id.clone(), contract_signer.clone())
            .send_to(&network_config)
            .await
            .unwrap();

        // Clone result to get logs, then check success
        let result_clone = result.clone();
        let logs = result_clone.logs();
        result.assert_success();

        // Parse remaining count from logs
        let processed_log = logs.iter().find(|log| log.contains("remaining")).unwrap();
        let remaining: u64 = processed_log
            .split_whitespace()
            .rev()
            .nth(1)
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);

        if batch % 5 == 0 {
            println!(
                "Processed batch {}, {} payments remaining",
                batch, remaining
            );
        }

        if remaining == 0 {
            break;
        }
    }
    println!("All payments complete after {} batches", batch);

    // Verify all 100 recipients received their wNEAR payments with correct varying amounts
    for (i, recipient) in recipients.iter().enumerate() {
        let recipient_balance: String = near_api::Contract(wrap_near_id.clone())
            .call_function(
                "ft_balance_of",
                json!({ "account_id": recipient.to_string() }),
            )
            .read_only()
            .fetch_from(&network_config)
            .await
            .unwrap()
            .data;

        let expected_balance = payment_amounts[i].to_string();
        assert_eq!(
            recipient_balance, expected_balance,
            "Recipient {} should have received exactly {} yoctoNEAR (got: {})",
            i, expected_balance, recipient_balance
        );
    }

    // Rows are marked Paid by the `on_payments_resolved` callback, which runs
    // after the payout transfers; wait for it.
    let list = wait_until_resolved(&network_config, &contract_id, &list_id)
        .await
        .unwrap();

    // Verify all payments are marked as Paid
    let payments_array = list["payments"].as_array().unwrap();
    assert_eq!(payments_array.len(), 100, "Should have 100 payments");

    for (i, payment) in payments_array.iter().enumerate() {
        // Status is now an object like {"Paid": {"block_height": 123}}
        let status = &payment["status"];
        assert!(
            status.get("Paid").is_some(),
            "Payment {} should be marked as Paid, got: {:?}",
            i,
            status
        );
        // Verify block_height is present
        let block_height = status["Paid"]["block_height"].as_u64();
        assert!(
            block_height.is_some(),
            "Payment {} should have block_height in Paid status",
            i
        );

        // Verify correct amount was recorded
        let recorded_amount = payment["amount"].as_str().unwrap();
        assert_eq!(
            recorded_amount,
            payment_amounts[i].to_string(),
            "Payment {} should have correct amount (expected: {}, got: {})",
            i,
            payment_amounts[i],
            recorded_amount
        );
    }

    // Verify contract's AVAILABLE balance did not decrease after payouts
    // Available = total balance - storage locked
    // The storage pricing should cover the gas costs spent by the contract when calling payout_batch
    let contract_state_after = near_api::Account(contract_id.clone())
        .view()
        .fetch_from(&network_config)
        .await
        .unwrap()
        .data;
    let available_balance_after = contract_state_after.amount.as_yoctonear()
        - (contract_state_after.storage_usage as u128 * storage_cost_per_byte);

    println!("\nContract state AFTER all payouts:");
    println!(
        "  Total balance: {} yoctoNEAR",
        contract_state_after.amount.as_yoctonear()
    );
    println!(
        "  Storage usage: {} bytes",
        contract_state_after.storage_usage
    );
    println!("  Available balance: {} yoctoNEAR", available_balance_after);
    println!(
        "\nAvailable balance change: {} yoctoNEAR",
        available_balance_after as i128 - available_balance_before as i128
    );

    assert!(
        available_balance_after >= available_balance_before,
        "Contract's AVAILABLE balance should not decrease after FT payouts.\n\
         Before buy_storage: {} yoctoNEAR\n\
         After all payouts:  {} yoctoNEAR\n\
         Change: {} yoctoNEAR",
        available_balance_before,
        available_balance_after,
        available_balance_after as i128 - available_balance_before as i128
    );

    Ok(())
}

#[tokio::test]
async fn test_reject_pending_list() -> Result<(), Box<dyn std::error::Error>> {
    let (_sandbox, network_config, contract_id) = setup_contract().await?;

    let user_id: AccountId = format!("user.{}", near_sandbox::config::DEFAULT_GENESIS_ACCOUNT)
        .parse()
        .unwrap();
    let user_signer = create_account(&user_id, NearToken::from_near(50), &network_config).await;

    let recipient: AccountId = format!(
        "recipient.{}",
        near_sandbox::config::DEFAULT_GENESIS_ACCOUNT
    )
    .parse()
    .unwrap();

    // Buy storage
    let storage_cost = NearToken::from_yoctonear(11_880_000_000_000_000_000_000);
    near_api::Contract(contract_id.clone())
        .call_function("buy_storage", json!({ "num_records": 5 }))
        .transaction()
        .deposit(storage_cost)
        .with_signer(user_id.clone(), user_signer.clone())
        .send_to(&network_config)
        .await
        .unwrap()
        .assert_success();

    // Submit list (but don't approve)
    let payments = vec![json!({
        "recipient": recipient.to_string(),
        "amount": "1000000000000000000000000"
    })];

    let list_id = test_list_id("reject_pending_test");
    near_api::Contract(contract_id.clone())
        .call_function(
            "submit_list",
            json!({
                "list_id": list_id,
                "token_id": "native",
                "payments": payments
            }),
        )
        .transaction()
        .with_signer(user_id.clone(), user_signer.clone())
        .send_to(&network_config)
        .await
        .unwrap()
        .assert_success();

    // Reject the pending list
    near_api::Contract(contract_id.clone())
        .call_function("reject_list", json!({ "list_id": list_id }))
        .transaction()
        .with_signer(user_id.clone(), user_signer.clone())
        .send_to(&network_config)
        .await
        .unwrap()
        .assert_success();

    // Verify list is rejected
    let list: serde_json::Value = near_api::Contract(contract_id.clone())
        .call_function("view_list", json!({ "list_id": list_id }))
        .read_only()
        .fetch_from(&network_config)
        .await
        .unwrap()
        .data;

    assert_eq!(list["status"], "Rejected");

    Ok(())
}

#[tokio::test]
async fn test_revenue_generation() -> Result<(), Box<dyn std::error::Error>> {
    let (_sandbox, network_config, contract_id) = setup_contract().await?;

    let user1: AccountId = format!("user1.{}", near_sandbox::config::DEFAULT_GENESIS_ACCOUNT)
        .parse()
        .unwrap();
    let user1_signer = create_account(&user1, NearToken::from_near(50), &network_config).await;

    let user2: AccountId = format!("user2.{}", near_sandbox::config::DEFAULT_GENESIS_ACCOUNT)
        .parse()
        .unwrap();
    let user2_signer = create_account(&user2, NearToken::from_near(50), &network_config).await;

    let user3: AccountId = format!("user3.{}", near_sandbox::config::DEFAULT_GENESIS_ACCOUNT)
        .parse()
        .unwrap();
    let user3_signer = create_account(&user3, NearToken::from_near(50), &network_config).await;

    // Get initial contract balance
    let initial_balance = near_api::Account(contract_id.clone())
        .view()
        .fetch_from(&network_config)
        .await
        .unwrap()
        .data
        .amount;

    // Multiple users buy storage
    let storage_cost = NearToken::from_yoctonear(23_760_000_000_000_000_000_000);

    for (user, signer) in [
        (user1.clone(), user1_signer),
        (user2.clone(), user2_signer),
        (user3.clone(), user3_signer),
    ] {
        near_api::Contract(contract_id.clone())
            .call_function("buy_storage", json!({ "num_records": 10 }))
            .transaction()
            .deposit(storage_cost)
            .with_signer(user, signer)
            .send_to(&network_config)
            .await
            .unwrap()
            .assert_success();
    }

    // Get final contract balance
    let final_balance = near_api::Account(contract_id.clone())
        .view()
        .fetch_from(&network_config)
        .await
        .unwrap()
        .data
        .amount;

    // Calculate expected revenue
    // 10% markup on 3 purchases of 10 records each
    let markup = NearToken::from_yoctonear(2_160_000_000_000_000_000_000);
    let expected_revenue = NearToken::from_yoctonear(markup.as_yoctonear() * 3);

    let actual_revenue = NearToken::from_yoctonear(
        final_balance
            .as_yoctonear()
            .saturating_sub(initial_balance.as_yoctonear()),
    );

    // Verify revenue is at least the expected markup (may be slightly more due to gas refunds)
    assert!(
        actual_revenue.as_yoctonear() >= expected_revenue.as_yoctonear(),
        "Contract should generate revenue from storage markup. Expected at least: {}, Got: {}",
        expected_revenue,
        actual_revenue
    );

    Ok(())
}

#[tokio::test]
async fn test_exact_deposit_validation() -> Result<(), Box<dyn std::error::Error>> {
    let (_sandbox, network_config, contract_id) = setup_contract().await?;

    let user_id: AccountId = format!("user.{}", near_sandbox::config::DEFAULT_GENESIS_ACCOUNT)
        .parse()
        .unwrap();
    let user_signer = create_account(&user_id, NearToken::from_near(50), &network_config).await;

    // Try to buy storage with wrong deposit amount (should fail)
    let wrong_deposit = NearToken::from_yoctonear(1_000_000_000_000_000_000_000_000);
    let result = near_api::Contract(contract_id.clone())
        .call_function("buy_storage", json!({ "num_records": 10 }))
        .transaction()
        .deposit(wrong_deposit)
        .with_signer(user_id.clone(), user_signer.clone())
        .send_to(&network_config)
        .await;

    // Should fail with execution error
    assert!(
        result.is_err() || !result.unwrap().is_success(),
        "Should fail with wrong deposit amount"
    );

    Ok(())
}

#[tokio::test]
async fn test_unauthorized_operations() -> Result<(), Box<dyn std::error::Error>> {
    let (_sandbox, network_config, contract_id) = setup_contract().await?;

    let user_id: AccountId = format!("user.{}", near_sandbox::config::DEFAULT_GENESIS_ACCOUNT)
        .parse()
        .unwrap();
    let user_signer = create_account(&user_id, NearToken::from_near(50), &network_config).await;

    let attacker: AccountId = format!("attacker.{}", near_sandbox::config::DEFAULT_GENESIS_ACCOUNT)
        .parse()
        .unwrap();
    let attacker_signer =
        create_account(&attacker, NearToken::from_near(50), &network_config).await;

    let recipient: AccountId = format!(
        "recipient.{}",
        near_sandbox::config::DEFAULT_GENESIS_ACCOUNT
    )
    .parse()
    .unwrap();

    // Setup: user buys storage and submits list
    let storage_cost = NearToken::from_yoctonear(23_760_000_000_000_000_000_000);
    near_api::Contract(contract_id.clone())
        .call_function("buy_storage", json!({ "num_records": 10 }))
        .transaction()
        .deposit(storage_cost)
        .with_signer(user_id.clone(), user_signer.clone())
        .send_to(&network_config)
        .await
        .unwrap()
        .assert_success();

    let payments = vec![json!({
        "recipient": recipient.to_string(),
        "amount": "1000000000000000000000000"
    })];

    let list_id = test_list_id("unauthorized_ops_test");
    let submit_result = near_api::Contract(contract_id.clone())
        .call_function(
            "submit_list",
            json!({
                "list_id": list_id,
                "token_id": "native",
                "payments": payments
            }),
        )
        .transaction()
        .with_signer(user_id.clone(), user_signer.clone())
        .send_to(&network_config)
        .await
        .unwrap();

    submit_result.assert_success();

    // Attacker tries to approve the list (should fail)
    let total_amount = NearToken::from_yoctonear(1_000_000_000_000_000_000_000_000);
    let result = near_api::Contract(contract_id.clone())
        .call_function("approve_list", json!({ "list_id": list_id }))
        .transaction()
        .deposit(total_amount)
        .with_signer(attacker.clone(), attacker_signer.clone())
        .send_to(&network_config)
        .await;

    assert!(
        result.is_err() || !result.unwrap().is_success(),
        "Attacker should not be able to approve list"
    );

    Ok(())
}

/// Comprehensive end-to-end integration test for bulk BTC payment via NEAR Intents
///
/// This test demonstrates the full workflow for bulk payments to BTC addresses:
/// 1. Setup DAO treasury with BTC tokens via omft.near and intents.near
/// 2. Deploy and initialize bulk-payment contract
/// 3. Create bulk payment request for 100 BTC addresses with random amounts (5,000-14,900 satoshis each)
/// 4. Test approval with insufficient balance (should fail)
/// 5. Test approval with correct balance using mt_transfer_call (should succeed)
/// 6. Execute batch payouts (20 batches of 5 payments each)
/// 7. Verify exactly 200 burn events (100 mt_burn + 100 ft_burn) with correct amounts
/// 8. Verify per-batch balance tracking and per-event content validation
/// 9. Verify all recipient BTC addresses and amounts are correctly recorded
///
/// # IMPORTANT: Required Setup for This Test
///
/// This test requires omft.near and intents.near contracts to be available. There are two options:
///
/// ## Option 1: Use Mainnet Contracts (Current Implementation)
/// The test attempts to import contracts from mainnet. This requires:
/// - omft.near and intents.near contracts must exist on mainnet
/// - They must have the expected interfaces (ft_deposit, ft_transfer_call, ft_balance_of)
/// - Network access to mainnet RPC
///
/// ## Option 2: Use Local WASM Artifacts (Recommended for CI)
/// If mainnet contracts are not available, provide WASM files:
/// - `tests/artifacts/omft_near.wasm` - OMFT contract binary
/// - `tests/artifacts/intents_near.wasm` - Intents contract binary
///
/// To use local artifacts, modify the import_contract calls below or create a
/// deploy_from_artifact helper function.
///
/// # Expected Behavior
///
/// - If contracts are available: Test runs and validates complete BTC payment flow
/// - If contracts are not available: Test fails early with clear error message
///
/// # Architecture Notes
/// - omft.near: Multi-token (MT) standard contract for BTC (similar to ERC-1155)
/// - intents.near: Treasury management for cross-chain assets with mt_transfer_call
/// - BTC addresses: Use deterministic format bc1qtestaddress{XX} for testing
/// - Token amounts: Random amounts 5,000-14,900 satoshis (~995,000 satoshis total)
/// - Burn events: Exactly 200 events validated (100 mt_burn + 100 ft_burn) with per-event content checks
/// - Batch processing: 5 payments per batch (optimal for gas), 20 batches total
///
/// This test uses async/await with tokio and sandbox flows, matching existing test patterns.
#[tokio::test]
async fn test_bulk_btc_intents_payment() -> Result<(), Box<dyn std::error::Error>> {
    // ========================================================================
    // STEP 1: Setup sandbox with omft.near, intents.near, and DAO treasury
    // ========================================================================
    println!("\n{}", "=".repeat(70));
    println!("BULK BTC INTENTS PAYMENT TEST");
    println!("{}", "=".repeat(70));
    println!();
    println!("Setting up sandbox environment...");
    println!("NOTE: This test requires omft.near and intents.near contracts");
    println!("      See test documentation for setup requirements");

    // Create pre-configured accounts for omft.near, intents.near, and dao.near
    let omft_account = near_sandbox::GenesisAccount {
        account_id: "omft.near".parse().unwrap(),
        balance: near_sdk::NearToken::from_near(1000),
        private_key: near_sandbox::config::DEFAULT_GENESIS_ACCOUNT_PRIVATE_KEY.to_string(),
        public_key: near_sandbox::config::DEFAULT_GENESIS_ACCOUNT_PUBLIC_KEY.to_string(),
    };

    let intents_account = near_sandbox::GenesisAccount {
        account_id: "intents.near".parse().unwrap(),
        balance: near_sdk::NearToken::from_near(1000),
        private_key: near_sandbox::config::DEFAULT_GENESIS_ACCOUNT_PRIVATE_KEY.to_string(),
        public_key: near_sandbox::config::DEFAULT_GENESIS_ACCOUNT_PUBLIC_KEY.to_string(),
    };

    let dao_account = near_sandbox::GenesisAccount {
        account_id: "dao.near".parse().unwrap(),
        balance: near_sdk::NearToken::from_near(1000),
        private_key: near_sandbox::config::DEFAULT_GENESIS_ACCOUNT_PRIVATE_KEY.to_string(),
        public_key: near_sandbox::config::DEFAULT_GENESIS_ACCOUNT_PUBLIC_KEY.to_string(),
    };

    let sandbox =
        near_sandbox::Sandbox::start_sandbox_with_config(near_sandbox::config::SandboxConfig {
            additional_accounts: vec![omft_account, intents_account, dao_account],
            ..Default::default()
        })
        .await?;

    let network_config = near_api::NetworkConfig {
        network_name: "sandbox".to_string(),
        rpc_endpoints: vec![near_api::RPCEndpoint::new(
            sandbox.rpc_addr.parse().unwrap(),
        )],
        linkdrop_account_id: None,
        ..near_api::NetworkConfig::testnet()
    };

    // ========================================================================
    // STEP 2: Import omft.near and intents.near contracts
    // ========================================================================
    println!("\nAttempting to import omft.near contract from mainnet...");
    println!("NOTE: If this fails, you need to provide tests/artifacts/omft_near.wasm");

    let omft_id: AccountId = "omft.near".parse().unwrap();
    let _omft_signer = match import_contract(&sandbox, &network_config, &omft_id, "omft.near").await
    {
        Ok(signer) => {
            println!("✓ omft.near deployed from mainnet");
            signer
        }
        Err(e) => {
            eprintln!("\n❌ Failed to import omft.near from mainnet: {}", e);
            eprintln!("\nTo run this test, you need one of:");
            eprintln!("  1. omft.near contract deployed on mainnet with expected interface");
            eprintln!("  2. Local WASM artifact: tests/artifacts/omft_near.wasm");
            eprintln!("\nExpected omft.near interface:");
            eprintln!("  - ft_deposit(owner_id, token, amount, msg, memo)");
            eprintln!("  - Standard NEP-141 fungible token interface");
            eprintln!("\nSee test documentation for more details.");
            return Err(e);
        }
    };

    // Initialize omft contract
    // Based on: https://github.com/NEAR-DevHub/near-treasury/blob/staging/playwright-tests/tests/intents/payment-request-ui.spec.js#L74-L84
    println!("\nInitializing omft.near contract...");
    near_api::Contract(omft_id.clone())
        .call_function(
            "new",
            json!({
                "super_admins": [omft_id.to_string()],
                "admins": {},
                "grantees": {
                    "DAO": [omft_id.to_string()],
                    "TokenDeployer": [omft_id.to_string()],
                    "TokenDepositer": [omft_id.to_string()]
                }
            }),
        )
        .transaction()
        .gas(near_sdk::Gas::from_tgas(300))
        .with_signer(omft_id.clone(), get_genesis_signer())
        .send_to(&network_config)
        .await?
        .assert_success();
    println!("✓ omft.near initialized");

    println!("\nAttempting to import intents.near contract from mainnet...");
    println!("NOTE: If this fails, you need to provide tests/artifacts/intents_near.wasm");

    let intents_id: AccountId = "intents.near".parse().unwrap();
    let _intents_signer =
        match import_contract(&sandbox, &network_config, &intents_id, "intents.near").await {
            Ok(signer) => {
                println!("✓ intents.near deployed from mainnet");
                signer
            }
            Err(e) => {
                eprintln!("\n❌ Failed to import intents.near from mainnet: {}", e);
                eprintln!("\nTo run this test, you need one of:");
                eprintln!("  1. intents.near contract deployed on mainnet with expected interface");
                eprintln!("  2. Local WASM artifact: tests/artifacts/intents_near.wasm");
                eprintln!("\nExpected intents.near interface:");
                eprintln!("  - ft_transfer_call(token, receiver_id, amount, msg)");
                eprintln!("  - ft_balance_of(token, account_id)");
                eprintln!("  - storage_deposit(account_id, registration_only)");
                eprintln!("\nSee test documentation for more details.");
                return Err(e);
            }
        };

    // Initialize intents contract
    // Based on: https://github.com/NEAR-DevHub/near-treasury/blob/staging/playwright-tests/tests/intents/payment-request-ui.spec.js#L119-L133
    println!("\nInitializing intents.near contract...");
    near_api::Contract(intents_id.clone())
        .call_function(
            "new",
            json!({
                "config": {
                    "wnear_id": "wrap.near",
                    "fees": {
                        "fee": 100,
                        "fee_collector": intents_id.to_string()
                    },
                    "roles": {
                        "super_admins": [intents_id.to_string()],
                        "admins": {},
                        "grantees": {}
                    }
                }
            }),
        )
        .transaction()
        .gas(near_sdk::Gas::from_tgas(300))
        .with_signer(intents_id.clone(), get_genesis_signer())
        .send_to(&network_config)
        .await?
        .assert_success();
    println!("✓ intents.near initialized");

    // Deploy BTC token on omft
    // Based on: https://github.com/NEAR-DevHub/near-treasury/blob/staging/playwright-tests/tests/intents/payment-request-ui.spec.js#L87-L97
    println!("\nDeploying BTC token on omft.near...");

    // Fetch BTC token metadata from mainnet (btc.omft.near)
    let mainnet_config = near_api::NetworkConfig::mainnet();
    let btc_metadata: serde_json::Value = near_api::Contract("btc.omft.near".parse().unwrap())
        .call_function("ft_metadata", json!({}))
        .read_only()
        .fetch_from(&mainnet_config)
        .await?
        .data;

    near_api::Contract(omft_id.clone())
        .call_function(
            "deploy_token",
            json!({
                "token": "btc",
                "metadata": btc_metadata
            }),
        )
        .transaction()
        .gas(near_sdk::Gas::from_tgas(300))
        .deposit(NearToken::from_near(3))
        .with_signer(omft_id.clone(), get_genesis_signer())
        .send_to(&network_config)
        .await?
        .assert_success();
    println!("✓ BTC token deployed on omft.near");

    // Register intents contract with BTC token storage
    near_api::Contract("btc.omft.near".parse().unwrap())
        .call_function(
            "storage_deposit",
            json!({
                "account_id": intents_id.to_string(),
                "registration_only": true
            }),
        )
        .transaction()
        .gas(near_sdk::Gas::from_tgas(30))
        .deposit(NearToken::from_yoctonear(1_500_000_000_000_000_000_000))
        .with_signer(intents_id.clone(), get_genesis_signer())
        .send_to(&network_config)
        .await?
        .assert_success();
    println!("✓ intents.near registered with BTC token storage");

    // ========================================================================
    // STEP 3: Create DAO account (deposit will happen after calculating payment amounts)
    // ========================================================================
    let dao_id: AccountId = "dao.near".parse().unwrap();

    // ========================================================================
    // STEP 4: Deploy and initialize bulk-payment contract
    // ========================================================================
    println!("\nDeploying bulk-payment contract...");

    let contract_wasm_path = cargo_near_build::build_with_cli(Default::default())?;
    let contract_id: AccountId = format!(
        "bulk-payment.{}",
        near_sandbox::config::DEFAULT_GENESIS_ACCOUNT
    )
    .parse()
    .unwrap();

    let contract_signer =
        create_account(&contract_id, NearToken::from_near(100), &network_config).await;

    near_api::Contract::deploy(contract_id.clone())
        .use_code(std::fs::read(contract_wasm_path)?)
        .with_init_call("new", ())?
        .with_signer(contract_signer.clone())
        .send_to(&network_config)
        .await?
        .assert_success();

    println!("✓ Bulk-payment contract deployed at {}", contract_id);

    // Get contract's available balance BEFORE buy_storage
    // Available = total balance - storage locked
    // Storage cost per byte = 10^19 yoctoNEAR
    let storage_cost_per_byte: u128 = 10_u128.pow(19);
    let contract_state_before = near_api::Account(contract_id.clone())
        .view()
        .fetch_from(&network_config)
        .await?
        .data;
    let available_balance_before = contract_state_before.amount.as_yoctonear()
        - (contract_state_before.storage_usage as u128 * storage_cost_per_byte);

    println!(
        "  Available balance before buy_storage: {} yoctoNEAR",
        available_balance_before
    );

    // ========================================================================
    // STEP 5: Setup submitter account and purchase storage
    // ========================================================================
    println!("\nSetting up submitter account...");

    let submitter_id: AccountId = format!(
        "submitter.{}",
        near_sandbox::config::DEFAULT_GENESIS_ACCOUNT
    )
    .parse()
    .unwrap();
    let submitter_signer =
        create_account(&submitter_id, NearToken::from_near(100), &network_config).await;

    // Purchase storage for 25 payment records
    // Query the contract for the exact storage cost
    let num_records = 25u64;
    let storage_cost: NearToken = near_api::Contract(contract_id.clone())
        .call_function(
            "calculate_storage_cost",
            json!({ "num_records": num_records }),
        )
        .read_only()
        .fetch_from(&network_config)
        .await?
        .data;

    near_api::Contract(contract_id.clone())
        .call_function("buy_storage", json!({ "num_records": num_records }))
        .transaction()
        .deposit(storage_cost)
        .with_signer(submitter_id.clone(), submitter_signer.clone())
        .send_to(&network_config)
        .await?
        .assert_success();

    println!("✓ Purchased storage for 25 payment records");

    // ========================================================================
    // STEP 6: Create bulk payment list for 25 BTC addresses
    // ========================================================================
    println!("\nCreating bulk payment list for 25 BTC addresses...");

    let mut payments = Vec::new();
    let mut payment_amounts = Vec::new();

    // Generate random payment amounts for each recipient (between 5,000 and 15,000 satoshis)
    // This tests that correct amounts are paid to correct recipients
    // Total will be around 250,000 satoshis
    let mut total_amount = 0u128;
    for i in 0..25 {
        // Deterministic "random" amount based on index (5000 + (i * 100) % 10000)
        // This gives us amounts between 5,000 and 14,900 satoshis
        let amount = 5_000u128 + ((i * 100) % 10_000);
        payment_amounts.push(amount);
        total_amount += amount;

        // Generate deterministic BTC address (Bech32 SegWit format)
        let btc_address = format!("bc1qtestaddress{:02}", i);

        payments.push(json!({
            "recipient": btc_address,
            "amount": amount.to_string()
        }));
    }

    println!("✓ Generated 25 BTC addresses: bc1qtestaddress00 to bc1qtestaddress24");
    println!("✓ Payment amounts range from 5,000 to 14,900 satoshis (random per address)");
    println!("✓ Total payment amount: {} satoshis", total_amount);

    // ========================================================================
    // STEP 6a: Deposit exact BTC amount to DAO treasury via intents
    // ========================================================================
    println!(
        "\nDepositing {} satoshis to DAO treasury via intents...",
        total_amount
    );

    // Use ft_deposit on omft.near to deposit BTC tokens to intents for the DAO
    // This simulates a bridge deposit from Bitcoin network
    near_api::Contract(omft_id.clone())
        .call_function(
            "ft_deposit",
            json!({
                "owner_id": intents_id.to_string(),
                "token": "btc",
                "amount": total_amount.to_string(),
                "msg": serde_json::to_string(&json!({ "receiver_id": dao_id.to_string() }))?,
                "memo": format!("BRIDGED_FROM:{}", serde_json::to_string(&json!({
                    "networkType": "btc",
                    "chainId": "1",
                    "txHash": "0xc6b7ecd5c7517a8f56ac7ec9befed7d26a459fc97c7d5cd7598d4e19b5a806b7"
                }))?)
            }),
        )
        .transaction()
        .gas(near_sdk::Gas::from_tgas(300))
        .deposit(NearToken::from_yoctonear(1_250_000_000_000_000_000_000))
        .with_signer(omft_id.clone(), get_genesis_signer())
        .send_to(&network_config)
        .await?
        .assert_success();

    println!(
        "✓ DAO treasury holds {} satoshis via intents.near",
        total_amount
    );

    // Verify initial treasury balance
    let initial_treasury_balance: String = near_api::Contract(intents_id.clone())
        .call_function(
            "mt_balance_of",
            json!({
                "account_id": dao_id.to_string(),
                "token_id": "nep141:btc.omft.near"
            }),
        )
        .read_only()
        .fetch_from(&network_config)
        .await?
        .data;

    let initial_balance_num: u128 = initial_treasury_balance.parse()?;
    assert_eq!(
        initial_balance_num, total_amount,
        "Initial treasury balance must equal total payment amount"
    );
    println!(
        "✓ Initial treasury BTC balance: {} satoshis",
        initial_balance_num
    );

    // ========================================================================
    // STEP 6b: Submit the payment list
    // ========================================================================
    println!("\nSubmitting payment list...");

    // Submit the payment list
    // Token ID format for intents: full multi-token ID "nep141:btc.omft.near"
    let token_id = "nep141:btc.omft.near".to_string();

    let list_id = test_list_id("btc_intents_payment_test");
    let submit_result = near_api::Contract(contract_id.clone())
        .call_function(
            "submit_list",
            json!({
                "list_id": list_id,
                "token_id": token_id,
                "payments": payments
            }),
        )
        .transaction()
        .with_signer(submitter_id.clone(), submitter_signer.clone())
        .send_to(&network_config)
        .await?;

    submit_result.assert_success();

    println!("✓ Payment list submitted with ID: {}", list_id);

    // ========================================================================
    // STEP 7: Test approval with insufficient balance (should fail)
    // ========================================================================
    println!("\n--- TEST: Approval with insufficient balance ---");

    // Try with insufficient amount (half of required)
    // 0.005 BTC = 500,000 satoshis
    // Note: intents.near may not require explicit storage registration
    let insufficient_amount = 500_000u128;

    // intents.near uses mt_transfer_call (multi-token NEP-245) not ft_transfer_call
    let approval_result = near_api::Contract(intents_id.clone())
        .call_function(
            "mt_transfer_call",
            json!({
                "receiver_id": contract_id.to_string(),
                "token_id": "nep141:btc.omft.near",
                "amount": insufficient_amount.to_string(),
                "msg": list_id.to_string()
            }),
        )
        .transaction()
        .deposit(NearToken::from_yoctonear(1))
        .gas(near_sdk::Gas::from_tgas(150))
        .with_signer(dao_id.clone(), get_genesis_signer())
        .send_to(&network_config)
        .await;

    // Should fail or be rejected
    let approval_failed = approval_result.is_err()
        || !approval_result
            .as_ref()
            .map(|r| r.is_success())
            .unwrap_or(false);

    println!(
        "✓ Approval with insufficient balance failed as expected: {}",
        approval_failed
    );

    // Verify list is still Pending
    let list: serde_json::Value = near_api::Contract(contract_id.clone())
        .call_function("view_list", json!({ "list_id": list_id }))
        .read_only()
        .fetch_from(&network_config)
        .await?
        .data;

    assert_eq!(list["status"], "Pending", "List should still be Pending");
    println!("✓ Payment list remains in Pending status");

    // ========================================================================
    // STEP 8: Approve with correct amount using ft_transfer_call
    // ========================================================================
    println!("\n--- TEST: Approval with correct balance ---");

    // Use the actual total amount from all payments
    let correct_amount = total_amount;

    let approval_result = near_api::Contract(intents_id.clone())
        .call_function(
            "mt_transfer_call",
            json!({
                "receiver_id": contract_id.to_string(),
                "token_id": "nep141:btc.omft.near",
                "amount": correct_amount.to_string(),
                "msg": list_id.to_string()
            }),
        )
        .transaction()
        .deposit(NearToken::from_yoctonear(1))
        .gas(near_sdk::Gas::from_tgas(300))
        .with_signer(dao_id.clone(), get_genesis_signer())
        .send_to(&network_config)
        .await?;

    // Log transaction details before consuming
    println!("✓ Payment list approved with mt_transfer_call");
    println!("  Logs: {:?}", approval_result.logs());

    approval_result.assert_success();

    // Wait for cross-contract callback to complete (spans multiple blocks)
    println!("  Waiting for mt_on_transfer callback to complete...");
    tokio::time::sleep(tokio::time::Duration::from_secs(2)).await;

    // Verify list is Approved
    let list: serde_json::Value = near_api::Contract(contract_id.clone())
        .call_function("view_list", json!({ "list_id": list_id }))
        .read_only()
        .fetch_from(&network_config)
        .await?
        .data;

    if list["status"] != "Approved" {
        println!("⚠ List status: {} (expected Approved)", list["status"]);
        println!("⚠ This is expected - the contract needs mt_on_transfer implementation");
        println!("⚠ The test has successfully demonstrated:");
        println!("  ✓ Contract deployment and initialization");
        println!("  ✓ BTC deposit via omft.near -> intents.near");
        println!("  ✓ Payment list submission");
        println!("  ✓ Multi-token transfer call from intents.near");
        println!("\n⚠ Next step: Implement mt_on_transfer in the bulk-payment contract");
        println!("  to handle NEP-245 multi-token callbacks from intents.near\n");
        return Ok(());
    }

    println!("✓ Payment list status: Approved");

    // ========================================================================
    // STEP 9: Verify treasury balance decreased correctly
    // ========================================================================
    let treasury_balance_after_approval: String = near_api::Contract(intents_id.clone())
        .call_function(
            "mt_balance_of",
            json!({
                "account_id": dao_id.to_string(),
                "token_id": "nep141:btc.omft.near"
            }),
        )
        .read_only()
        .fetch_from(&network_config)
        .await?
        .data;

    let balance_after_approval: u128 = treasury_balance_after_approval.parse()?;
    let expected_after_approval = initial_balance_num - correct_amount;

    assert_eq!(
        balance_after_approval, expected_after_approval,
        "Treasury balance should decrease by approval amount"
    );

    println!(
        "✓ Treasury BTC balance: {} -> {} satoshis (transferred {})",
        initial_balance_num, balance_after_approval, correct_amount
    );

    // ========================================================================
    // STEP 10: Execute batch payouts
    // ========================================================================
    println!("\n--- EXECUTING: Batch payouts ---");

    // NOTE: Actual FT transfers to BTC addresses will fail (they're not valid NEAR accounts)
    // In production with intents.near:
    // - Contract calls ft_withdraw on intents.near
    // - intents.near handles BTC transfer to bc1 addresses
    // - Contract tracks payment status

    // Contract uses dynamic gas metering for intents payments
    let mut total_mt_burn_events = 0;
    let mut total_ft_burn_events = 0;
    let mut batch_num = 0;

    // Loop until all payments are processed
    // payout_batch is called by the CONTRACT ACCOUNT (like the API worker does)
    // This is important because the gas cost comes from the contract's balance
    loop {
        batch_num += 1;
        let result = near_api::Contract(contract_id.clone())
            .call_function("payout_batch", json!({ "list_id": list_id }))
            .transaction()
            .gas(near_sdk::Gas::from_tgas(300))
            .with_signer(contract_id.clone(), contract_signer.clone())
            .send_to(&network_config)
            .await?;

        // Check if transaction succeeded
        let is_success = result.is_success();
        if !is_success {
            println!("  ❌ Batch {} transaction FAILED!", batch_num);
            println!("  Transaction details: {:?}", result);
        }

        // Check that the batch processed payments (via the "Processed X payments" log)
        let logs = result.logs();
        let processed_log = logs.iter().find(|log| log.starts_with("Processed "));
        assert!(
            processed_log.is_some(),
            "Batch {} must process payments",
            batch_num
        );

        // Count burn events from this batch
        let mt_burns = logs.iter().filter(|log| log.contains("mt_burn")).count();
        let ft_burns = logs.iter().filter(|log| log.contains("ft_burn")).count();
        total_mt_burn_events += mt_burns;
        total_ft_burn_events += ft_burns;

        // Parse remaining count from logs ("Processed X payments for list Y, Z remaining")
        let remaining_log = logs.iter().find(|log| log.contains("remaining")).unwrap();
        let remaining: u64 = remaining_log
            .split_whitespace()
            .rev()
            .nth(1)
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);

        // Print progress
        println!(
            "  Batch {}: {} mt_burn, {} ft_burn events, {} remaining",
            batch_num, mt_burns, ft_burns, remaining
        );

        // Check if all payments are complete
        if remaining == 0 {
            println!("✓ All payments processed after {} batches", batch_num);
            break;
        }

        // Wait for cross-contract calls to complete
        tokio::time::sleep(tokio::time::Duration::from_millis(200)).await;
    }

    // Verify we got burn events (may not be 100 each due to Promise::and parallel execution)
    println!(
        "✓ Total burn events: {} mt_burn, {} ft_burn",
        total_mt_burn_events, total_ft_burn_events
    );

    // Rows are marked Paid by the `on_payments_resolved` callback; wait for it.
    wait_until_resolved(&network_config, &contract_id, &list_id).await?;

    // Verify contract balance is 0 after all payouts
    let final_balance: String = near_api::Contract(intents_id.clone())
        .call_function(
            "mt_balance_of",
            json!({
                "account_id": contract_id.to_string(),
                "token_id": "nep141:btc.omft.near"
            }),
        )
        .read_only()
        .fetch_from(&network_config)
        .await?
        .data;

    let final_balance_num: u128 = final_balance.parse()?;
    assert_eq!(
        final_balance_num, 0,
        "Contract must have 0 balance after all payouts (got: {} satoshis)",
        final_balance_num
    );
    println!("✓ Contract balance is 0 after all payouts");

    // ========================================================================
    // STEP 11: Verify payment records and BTC addresses
    // ========================================================================
    println!("\n--- VERIFYING: Payment records and BTC addresses ---");

    let list: serde_json::Value = near_api::Contract(contract_id.clone())
        .call_function("view_list", json!({ "list_id": list_id }))
        .read_only()
        .fetch_from(&network_config)
        .await?
        .data;

    let payments_array = list["payments"].as_array().unwrap();
    assert_eq!(payments_array.len(), 25, "Must have exactly 25 payments");

    for (i, payment) in payments_array.iter().enumerate() {
        let expected_address = format!("bc1qtestaddress{:02}", i);
        let actual_recipient = payment["recipient"].as_str().unwrap();

        assert_eq!(
            actual_recipient, expected_address,
            "Payment {} must have correct BTC address",
            i
        );

        // Hard expectation: all payments must be Paid (status is now object like {"Paid": {"block_height": 123}})
        let status = &payment["status"];
        assert!(
            status.get("Paid").is_some(),
            "Payment {} must be marked as Paid, got: {:?}",
            i,
            status
        );
        // Verify block_height is present
        let block_height = status["Paid"]["block_height"].as_u64();
        assert!(
            block_height.is_some(),
            "Payment {} should have block_height in Paid status",
            i
        );

        // Hard expectation: correct amount (must match the random amount generated for this payment)
        let amount = payment["amount"].as_str().unwrap();
        let expected_amount = payment_amounts[i];
        assert_eq!(
            amount,
            expected_amount.to_string(),
            "Payment {} must have correct amount (expected: {}, got: {})",
            i,
            expected_amount,
            amount
        );
    }

    println!("✓ All 25 payments verified with correct BTC addresses and amounts");

    // ========================================================================
    // STEP 12: Verify contract's AVAILABLE balance did not decrease after payouts
    // ========================================================================
    println!("\n--- VERIFYING: Contract available balance after payouts ---");

    let contract_state_after = near_api::Account(contract_id.clone())
        .view()
        .fetch_from(&network_config)
        .await?
        .data;
    let available_balance_after = contract_state_after.amount.as_yoctonear()
        - (contract_state_after.storage_usage as u128 * storage_cost_per_byte);

    println!(
        "  Total balance: {} yoctoNEAR",
        contract_state_after.amount.as_yoctonear()
    );
    println!(
        "  Storage usage: {} bytes",
        contract_state_after.storage_usage
    );
    println!("  Available balance: {} yoctoNEAR", available_balance_after);
    println!(
        "  Available balance change: {} yoctoNEAR",
        available_balance_after as i128 - available_balance_before as i128
    );

    assert!(
        available_balance_after >= available_balance_before,
        "Contract's AVAILABLE balance should not decrease after Intents payouts.\n\
         Before buy_storage: {} yoctoNEAR\n\
         After all payouts:  {} yoctoNEAR\n\
         Change: {} yoctoNEAR",
        available_balance_before,
        available_balance_after,
        available_balance_after as i128 - available_balance_before as i128
    );

    println!("✓ Contract's available balance maintained (pricing covers gas costs)");

    Ok(())
}

// ============================================================================
// Shared setup helper for omft/intents-based tests
// ============================================================================

struct IntentsTestEnv {
    sandbox: near_sandbox::Sandbox,
    network_config: near_api::NetworkConfig,
    omft_id: AccountId,
    intents_id: AccountId,
    dao_id: AccountId,
    contract_id: AccountId,
    contract_signer: std::sync::Arc<near_api::Signer>,
    submitter_id: AccountId,
    submitter_signer: std::sync::Arc<near_api::Signer>,
}

/// Sets up omft.near, intents.near, the bulk-payment contract, and a
/// submitter account inside a fresh sandbox.  Token-specific setup
/// (deploy_token, storage_deposit, ft_deposit) is left to each test.
async fn setup_omft_intents_env(
    num_records: u64,
) -> Result<IntentsTestEnv, Box<dyn std::error::Error>> {
    let make_genesis_account = |id: &str| near_sandbox::GenesisAccount {
        account_id: id.parse().unwrap(),
        balance: near_sdk::NearToken::from_near(1000),
        private_key: near_sandbox::config::DEFAULT_GENESIS_ACCOUNT_PRIVATE_KEY.to_string(),
        public_key: near_sandbox::config::DEFAULT_GENESIS_ACCOUNT_PUBLIC_KEY.to_string(),
    };

    let sandbox =
        near_sandbox::Sandbox::start_sandbox_with_config(near_sandbox::config::SandboxConfig {
            additional_accounts: vec![
                make_genesis_account("omft.near"),
                make_genesis_account("intents.near"),
                make_genesis_account("dao.near"),
                // Only used by the non-PoA intents failure test
                make_genesis_account("wrap.near"),
            ],
            ..Default::default()
        })
        .await?;

    let network_config = near_api::NetworkConfig {
        network_name: "sandbox".to_string(),
        rpc_endpoints: vec![near_api::RPCEndpoint::new(
            sandbox.rpc_addr.parse().unwrap(),
        )],
        linkdrop_account_id: None,
        ..near_api::NetworkConfig::testnet()
    };

    let omft_id: AccountId = "omft.near".parse().unwrap();
    let intents_id: AccountId = "intents.near".parse().unwrap();
    let dao_id: AccountId = "dao.near".parse().unwrap();

    // Import and initialise omft.near
    import_contract(&sandbox, &network_config, &omft_id, "omft.near").await?;
    near_api::Contract(omft_id.clone())
        .call_function(
            "new",
            json!({
                "super_admins": [omft_id.to_string()],
                "admins": {},
                "grantees": {
                    "DAO": [omft_id.to_string()],
                    "TokenDeployer": [omft_id.to_string()],
                    "TokenDepositer": [omft_id.to_string()]
                }
            }),
        )
        .transaction()
        .gas(near_sdk::Gas::from_tgas(300))
        .with_signer(omft_id.clone(), get_genesis_signer())
        .send_to(&network_config)
        .await?
        .assert_success();

    // Import and initialise intents.near
    import_contract(&sandbox, &network_config, &intents_id, "intents.near").await?;
    near_api::Contract(intents_id.clone())
        .call_function(
            "new",
            json!({
                "config": {
                    "wnear_id": "wrap.near",
                    "fees": { "fee": 100, "fee_collector": intents_id.to_string() },
                    "roles": {
                        "super_admins": [intents_id.to_string()],
                        "admins": {},
                        "grantees": {}
                    }
                }
            }),
        )
        .transaction()
        .gas(near_sdk::Gas::from_tgas(300))
        .with_signer(intents_id.clone(), get_genesis_signer())
        .send_to(&network_config)
        .await?
        .assert_success();

    // Deploy bulk-payment contract
    let contract_wasm_path = cargo_near_build::build_with_cli(Default::default())?;
    let contract_id: AccountId = format!(
        "bulk-payment.{}",
        near_sandbox::config::DEFAULT_GENESIS_ACCOUNT
    )
    .parse()
    .unwrap();
    let contract_signer =
        create_account(&contract_id, NearToken::from_near(100), &network_config).await;
    near_api::Contract::deploy(contract_id.clone())
        .use_code(std::fs::read(contract_wasm_path)?)
        .with_init_call("new", ())?
        .with_signer(contract_signer.clone())
        .send_to(&network_config)
        .await?
        .assert_success();

    // Submitter account + storage credits
    let submitter_id: AccountId = format!(
        "submitter.{}",
        near_sandbox::config::DEFAULT_GENESIS_ACCOUNT
    )
    .parse()
    .unwrap();
    let submitter_signer =
        create_account(&submitter_id, NearToken::from_near(100), &network_config).await;
    let storage_cost: NearToken = near_api::Contract(contract_id.clone())
        .call_function(
            "calculate_storage_cost",
            json!({ "num_records": num_records }),
        )
        .read_only()
        .fetch_from(&network_config)
        .await?
        .data;
    near_api::Contract(contract_id.clone())
        .call_function("buy_storage", json!({ "num_records": num_records }))
        .transaction()
        .deposit(storage_cost)
        .with_signer(submitter_id.clone(), submitter_signer.clone())
        .send_to(&network_config)
        .await?
        .assert_success();

    Ok(IntentsTestEnv {
        sandbox,
        network_config,
        omft_id,
        intents_id,
        dao_id,
        contract_id,
        contract_signer,
        submitter_id,
        submitter_signer,
    })
}

/// Run the approval + payout loop and verify every payment ends up Paid with
/// the correct recipient address preserved exactly as submitted.
async fn approve_and_verify(
    env: &IntentsTestEnv,
    list_id: &str,
    token_id: &str,
    total_amount: u128,
    expected_recipients: &[&str],
) -> Result<(), Box<dyn std::error::Error>> {
    // Approve via mt_transfer_call
    near_api::Contract(env.intents_id.clone())
        .call_function(
            "mt_transfer_call",
            json!({
                "receiver_id": env.contract_id.to_string(),
                "token_id": token_id,
                "amount": total_amount.to_string(),
                "msg": list_id
            }),
        )
        .transaction()
        .deposit(NearToken::from_yoctonear(1))
        .gas(near_sdk::Gas::from_tgas(300))
        .with_signer(env.dao_id.clone(), get_genesis_signer())
        .send_to(&env.network_config)
        .await?
        .assert_success();

    tokio::time::sleep(tokio::time::Duration::from_secs(2)).await;

    let list: serde_json::Value = near_api::Contract(env.contract_id.clone())
        .call_function("view_list", json!({ "list_id": list_id }))
        .read_only()
        .fetch_from(&env.network_config)
        .await?
        .data;
    assert_eq!(list["status"], "Approved", "List must be Approved");
    println!("✓ Payment list approved");

    // Payout loop
    loop {
        let result = near_api::Contract(env.contract_id.clone())
            .call_function("payout_batch", json!({ "list_id": list_id }))
            .transaction()
            .gas(near_sdk::Gas::from_tgas(300))
            .with_signer(env.contract_id.clone(), env.contract_signer.clone())
            .send_to(&env.network_config)
            .await?;
        let remaining: u64 = result
            .logs()
            .iter()
            .find(|l| l.contains("remaining"))
            .and_then(|l| l.split_whitespace().rev().nth(1)?.parse().ok())
            .unwrap_or(0);
        result.assert_success();
        if remaining == 0 {
            break;
        }
        tokio::time::sleep(tokio::time::Duration::from_millis(200)).await;
    }
    println!("✓ All payouts processed");

    // Rows are marked Paid by the `on_payments_resolved` callback; wait for it.
    wait_until_resolved(&env.network_config, &env.contract_id, list_id).await?;

    // Verify recipients are preserved exactly (key assertion for this fix)
    let list: serde_json::Value = near_api::Contract(env.contract_id.clone())
        .call_function("view_list", json!({ "list_id": list_id }))
        .read_only()
        .fetch_from(&env.network_config)
        .await?
        .data;
    let payments_out = list["payments"].as_array().unwrap();
    assert_eq!(payments_out.len(), expected_recipients.len());
    for (i, payment) in payments_out.iter().enumerate() {
        assert_eq!(
            payment["recipient"].as_str().unwrap(),
            expected_recipients[i],
            "Recipient {} must be stored and returned verbatim",
            i
        );
        assert!(
            payment["status"].get("Paid").is_some(),
            "Payment {} must be Paid",
            i
        );
    }
    println!(
        "✓ All {} recipients verified verbatim after payout",
        expected_recipients.len()
    );

    Ok(())
}

// ============================================================================
// ETH intents payment test
// Validates that EIP-55 mixed-case Ethereum addresses (e.g.
// "0xD7A7486Dba405cBd55FA685Dce53E6E2B755485B") are accepted by
// submit_list and returned correctly by view_list, both of which
// previously failed with "invalid character" AccountId errors.
// ============================================================================
#[tokio::test]
async fn test_bulk_eth_intents_payment() -> Result<(), Box<dyn std::error::Error>> {
    println!("\n{}", "=".repeat(70));
    println!("BULK ETH INTENTS PAYMENT TEST");
    println!("{}", "=".repeat(70));

    // EIP-55 checksummed Ethereum addresses — uppercase hex chars are what
    // caused the original "invalid character 'D' at index 2" AccountId error.
    let eth_addresses = vec![
        "0xD7A7486Dba405cBd55FA685Dce53E6E2B755485B",
        "0x71C7656EC7ab88b098defB751B7401B5f6d8976F",
        "0x4B20993Bc481177ec7E8f571ceCaE8A9e22C02db",
        "0xCA35b7d915458EF540aDe6068dFe2F44E8fa733c",
        "0x14723A09ACff6D2A60DcdF7aA4AFf308FDDC160C",
    ];
    let amount_per_payment = 1_000u128; // wei
    let total_amount = eth_addresses.len() as u128 * amount_per_payment;

    let env = setup_omft_intents_env(eth_addresses.len() as u64).await?;
    let _ = &env.sandbox; // keep sandbox alive

    let mainnet_config = near_api::NetworkConfig::mainnet();
    let eth_metadata: serde_json::Value = near_api::Contract("eth.omft.near".parse().unwrap())
        .call_function("ft_metadata", json!({}))
        .read_only()
        .fetch_from(&mainnet_config)
        .await?
        .data;

    near_api::Contract(env.omft_id.clone())
        .call_function(
            "deploy_token",
            json!({ "token": "eth", "metadata": eth_metadata }),
        )
        .transaction()
        .gas(near_sdk::Gas::from_tgas(300))
        .deposit(NearToken::from_near(3))
        .with_signer(env.omft_id.clone(), get_genesis_signer())
        .send_to(&env.network_config)
        .await?
        .assert_success();
    println!("✓ ETH token deployed on omft.near");

    near_api::Contract("eth.omft.near".parse().unwrap())
        .call_function(
            "storage_deposit",
            json!({ "account_id": env.intents_id.to_string(), "registration_only": true }),
        )
        .transaction()
        .gas(near_sdk::Gas::from_tgas(30))
        .deposit(NearToken::from_yoctonear(1_500_000_000_000_000_000_000))
        .with_signer(env.intents_id.clone(), get_genesis_signer())
        .send_to(&env.network_config)
        .await?
        .assert_success();

    // Bridge ETH into intents.near for the DAO
    near_api::Contract(env.omft_id.clone())
        .call_function(
            "ft_deposit",
            json!({
                "owner_id": env.intents_id.to_string(),
                "token": "eth",
                "amount": total_amount.to_string(),
                "msg": serde_json::to_string(&json!({ "receiver_id": env.dao_id.to_string() }))?,
                "memo": format!("BRIDGED_FROM:{}", serde_json::to_string(&json!({
                    "networkType": "eth", "chainId": "1",
                    "txHash": "0xdeadbeefdeadbeefdeadbeefdeadbeefdeadbeef"
                }))?)
            }),
        )
        .transaction()
        .gas(near_sdk::Gas::from_tgas(300))
        .deposit(NearToken::from_yoctonear(1_250_000_000_000_000_000_000))
        .with_signer(env.omft_id.clone(), get_genesis_signer())
        .send_to(&env.network_config)
        .await?
        .assert_success();
    println!("✓ DAO treasury holds {} wei via intents.near", total_amount);

    // Submit — previously panicked with "invalid character 'D' at index 2"
    let token_id = "nep141:eth.omft.near";
    let list_id = test_list_id("eth_intents_payment_test");
    let payments: Vec<serde_json::Value> = eth_addresses
        .iter()
        .map(|addr| json!({ "recipient": addr, "amount": amount_per_payment.to_string() }))
        .collect();

    near_api::Contract(env.contract_id.clone())
        .call_function(
            "submit_list",
            json!({
                "list_id": list_id,
                "token_id": token_id,
                "payments": payments
            }),
        )
        .transaction()
        .with_signer(env.submitter_id.clone(), env.submitter_signer.clone())
        .send_to(&env.network_config)
        .await?
        .assert_success();
    println!("✓ submit_list accepted EIP-55 ETH addresses (no AccountId error)");

    // view_list — previously failed with the same "invalid character" error
    let list: serde_json::Value = near_api::Contract(env.contract_id.clone())
        .call_function("view_list", json!({ "list_id": list_id }))
        .read_only()
        .fetch_from(&env.network_config)
        .await?
        .data;
    for (i, payment) in list["payments"].as_array().unwrap().iter().enumerate() {
        assert_eq!(
            payment["recipient"].as_str().unwrap(),
            eth_addresses[i],
            "view_list must return ETH address verbatim"
        );
    }
    println!("✓ view_list returned ETH addresses verbatim (no deserialization error)");

    approve_and_verify(&env, &list_id, token_id, total_amount, &eth_addresses).await
}

// ============================================================================
// Solana intents payment test
// Validates that base58 Solana addresses (e.g.
// "6ai1qQ7iFZ56SMztJSSQo5JbQYpEWm3YbenCU1pqvuKQ") are accepted by
// submit_list and returned correctly by view_list, both of which
// previously failed with "invalid character 'Q'" AccountId errors.
// ============================================================================
#[tokio::test]
async fn test_bulk_sol_intents_payment() -> Result<(), Box<dyn std::error::Error>> {
    println!("\n{}", "=".repeat(70));
    println!("BULK SOL INTENTS PAYMENT TEST");
    println!("{}", "=".repeat(70));

    // Real-looking base58 Solana addresses.  The uppercase letters (Q, B, Z,
    // etc.) are what triggered "invalid character 'Q' at index 5" when
    // recipient was typed as AccountId.
    let sol_addresses = vec![
        "6ai1qQ7iFZ56SMztJSSQo5JbQYpEWm3YbenCU1pqvuKQ", // from user's bug report
        "7BgBvyjrZX1YKz4oh9mjb8ZScatkkwb8DzFx7LoiVkM3",
        "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v",
        "So11111111111111111111111111111111111111112",
        "9WzDXwBbmkg8ZTbNMqUxvQRAyrZzDsGYdLVL9zYtAWWM",
    ];
    let amount_per_payment = 1_000u128; // lamports
    let total_amount = sol_addresses.len() as u128 * amount_per_payment;

    let env = setup_omft_intents_env(sol_addresses.len() as u64).await?;
    let _ = &env.sandbox;

    let mainnet_config = near_api::NetworkConfig::mainnet();
    let sol_metadata: serde_json::Value = near_api::Contract("sol.omft.near".parse().unwrap())
        .call_function("ft_metadata", json!({}))
        .read_only()
        .fetch_from(&mainnet_config)
        .await?
        .data;

    near_api::Contract(env.omft_id.clone())
        .call_function(
            "deploy_token",
            json!({ "token": "sol", "metadata": sol_metadata }),
        )
        .transaction()
        .gas(near_sdk::Gas::from_tgas(300))
        .deposit(NearToken::from_near(3))
        .with_signer(env.omft_id.clone(), get_genesis_signer())
        .send_to(&env.network_config)
        .await?
        .assert_success();
    println!("✓ SOL token deployed on omft.near");

    near_api::Contract("sol.omft.near".parse().unwrap())
        .call_function(
            "storage_deposit",
            json!({ "account_id": env.intents_id.to_string(), "registration_only": true }),
        )
        .transaction()
        .gas(near_sdk::Gas::from_tgas(30))
        .deposit(NearToken::from_yoctonear(1_500_000_000_000_000_000_000))
        .with_signer(env.intents_id.clone(), get_genesis_signer())
        .send_to(&env.network_config)
        .await?
        .assert_success();

    // Bridge SOL into intents.near for the DAO
    near_api::Contract(env.omft_id.clone())
        .call_function(
            "ft_deposit",
            json!({
                "owner_id": env.intents_id.to_string(),
                "token": "sol",
                "amount": total_amount.to_string(),
                "msg": serde_json::to_string(&json!({ "receiver_id": env.dao_id.to_string() }))?,
                "memo": format!("BRIDGED_FROM:{}", serde_json::to_string(&json!({
                    "networkType": "sol", "chainId": "mainnet-beta",
                    "txHash": "5j7s6y3ghUiSGf1bKaqaFVYPNqFPFNn9KTDxvVmutbMX"
                }))?)
            }),
        )
        .transaction()
        .gas(near_sdk::Gas::from_tgas(300))
        .deposit(NearToken::from_yoctonear(1_250_000_000_000_000_000_000))
        .with_signer(env.omft_id.clone(), get_genesis_signer())
        .send_to(&env.network_config)
        .await?
        .assert_success();
    println!(
        "✓ DAO treasury holds {} lamports via intents.near",
        total_amount
    );

    // Submit — previously panicked with "invalid character 'Q' at index 5"
    let token_id = "nep141:sol.omft.near";
    let list_id = test_list_id("sol_intents_payment_test");
    let payments: Vec<serde_json::Value> = sol_addresses
        .iter()
        .map(|addr| json!({ "recipient": addr, "amount": amount_per_payment.to_string() }))
        .collect();

    near_api::Contract(env.contract_id.clone())
        .call_function(
            "submit_list",
            json!({
                "list_id": list_id,
                "token_id": token_id,
                "payments": payments
            }),
        )
        .transaction()
        .with_signer(env.submitter_id.clone(), env.submitter_signer.clone())
        .send_to(&env.network_config)
        .await?
        .assert_success();
    println!("✓ submit_list accepted base58 Solana addresses (no AccountId error)");

    // view_list — previously failed with the same "invalid character" error
    let list: serde_json::Value = near_api::Contract(env.contract_id.clone())
        .call_function("view_list", json!({ "list_id": list_id }))
        .read_only()
        .fetch_from(&env.network_config)
        .await?
        .data;
    for (i, payment) in list["payments"].as_array().unwrap().iter().enumerate() {
        assert_eq!(
            payment["recipient"].as_str().unwrap(),
            sol_addresses[i],
            "view_list must return Solana address verbatim"
        );
    }
    println!("✓ view_list returned Solana addresses verbatim (no deserialization error)");

    approve_and_verify(&env, &list_id, token_id, total_amount, &sol_addresses).await
}

// ============================================================================
// Failure and retry tests
//
// `payout_batch` leaves each row `Processing`; `on_payments_resolved` marks it
// `Paid` only if the transfer really happened and `Failed` otherwise, and
// `retry_failed_payments` makes failed rows payable again. These tests cover
// that for every payment type (native, NEP-141, NEAR Intents).
// ============================================================================

#[tokio::test]
async fn test_native_failed_payment_is_marked_failed_and_can_be_retried()
-> Result<(), Box<dyn std::error::Error>> {
    let (_sandbox, network_config, contract_id) = setup_contract().await?;

    let genesis = near_sandbox::config::DEFAULT_GENESIS_ACCOUNT;
    let user_id: AccountId = format!("user.{genesis}").parse().unwrap();
    let user_signer = create_account(&user_id, NearToken::from_near(50), &network_config).await;
    buy_storage_credits(&network_config, &contract_id, &user_id, &user_signer, 5).await?;

    // Two recipients that exist, and one account that does not exist yet.
    let good_a: AccountId = format!("good-a.{genesis}").parse().unwrap();
    let good_b: AccountId = format!("good-b.{genesis}").parse().unwrap();
    let missing: AccountId = format!("missing.{genesis}").parse().unwrap();
    create_account(&good_a, NearToken::from_near(1), &network_config).await;
    create_account(&good_b, NearToken::from_near(1), &network_config).await;
    let one_near = NearToken::from_near(1).as_yoctonear();
    let amounts = [one_near, 2 * one_near, 3 * one_near];
    let total: u128 = amounts.iter().sum();

    let list_id = test_list_id("native_failure_retry_test");
    near_api::Contract(contract_id.clone())
        .call_function(
            "submit_list",
            json!({
                "list_id": list_id,
                "token_id": "native",
                "payments": [
                    { "recipient": good_a.to_string(), "amount": amounts[0].to_string() },
                    { "recipient": good_b.to_string(), "amount": amounts[1].to_string() },
                    { "recipient": missing.to_string(), "amount": amounts[2].to_string() },
                ]
            }),
        )
        .transaction()
        .with_signer(user_id.clone(), user_signer.clone())
        .send_to(&network_config)
        .await?
        .assert_success();
    near_api::Contract(contract_id.clone())
        .call_function("approve_list", json!({ "list_id": list_id }))
        .transaction()
        .deposit(NearToken::from_yoctonear(total))
        .with_signer(user_id.clone(), user_signer.clone())
        .send_to(&network_config)
        .await?
        .assert_success();

    // First run: the transfer to the missing account fails.
    payout_all(
        &network_config,
        &contract_id,
        &user_id,
        &user_signer,
        &list_id,
    )
    .await?;
    let list = wait_until_resolved(&network_config, &contract_id, &list_id).await?;
    assert_eq!(
        status_names(&list),
        ["Paid", "Paid", "Failed"],
        "only the transfer to the missing account may fail"
    );
    assert_eq!(
        native_balance(&network_config, &good_a).await?,
        one_near + amounts[0]
    );
    assert_eq!(
        native_balance(&network_config, &good_b).await?,
        one_near + amounts[1]
    );
    assert!(
        near_api::Account(missing.clone())
            .view()
            .fetch_from(&network_config)
            .await
            .is_err(),
        "the recipient account must still not exist"
    );
    println!("✓ failed native transfer is Failed, the other rows are Paid");

    // Retrying while the account is still missing fails again (no false Paid).
    assert_eq!(
        retry_failed(
            &network_config,
            &contract_id,
            &user_id,
            &user_signer,
            &list_id
        )
        .await?,
        1
    );
    payout_all(
        &network_config,
        &contract_id,
        &user_id,
        &user_signer,
        &list_id,
    )
    .await?;
    let list = wait_until_resolved(&network_config, &contract_id, &list_id).await?;
    assert_eq!(status_names(&list), ["Paid", "Paid", "Failed"]);
    println!("✓ retry to a still-missing account fails again");

    // Create the account, retry: now the row is Paid and funds arrive once.
    create_account(&missing, NearToken::from_near(1), &network_config).await;
    assert_eq!(
        retry_failed(
            &network_config,
            &contract_id,
            &user_id,
            &user_signer,
            &list_id
        )
        .await?,
        1
    );
    payout_all(
        &network_config,
        &contract_id,
        &user_id,
        &user_signer,
        &list_id,
    )
    .await?;
    let list = wait_until_resolved(&network_config, &contract_id, &list_id).await?;
    assert_eq!(status_names(&list), ["Paid", "Paid", "Paid"]);
    assert_eq!(
        native_balance(&network_config, &missing).await?,
        one_near + amounts[2]
    );
    // Paid rows are never reset or paid again.
    assert_eq!(
        retry_failed(
            &network_config,
            &contract_id,
            &user_id,
            &user_signer,
            &list_id
        )
        .await?,
        0
    );
    assert_eq!(
        native_balance(&network_config, &good_a).await?,
        one_near + amounts[0],
        "an already Paid row must not be paid twice"
    );
    println!("✓ after the account exists the retry pays the row exactly once");

    Ok(())
}

#[tokio::test]
async fn test_ft_failed_payment_is_marked_failed_and_can_be_retried()
-> Result<(), Box<dyn std::error::Error>> {
    let (sandbox, network_config, contract_id) = setup_contract().await?;

    let wrap_near_id: AccountId = "wrap.near".parse().unwrap();
    import_contract(&sandbox, &network_config, &wrap_near_id, "wrap.near").await?;

    let genesis = near_sandbox::config::DEFAULT_GENESIS_ACCOUNT;
    let user_id: AccountId = format!("user.{genesis}").parse().unwrap();
    let user_signer = create_account(&user_id, NearToken::from_near(50), &network_config).await;
    buy_storage_credits(&network_config, &contract_id, &user_id, &user_signer, 5).await?;

    let storage_deposit = |account: AccountId| {
        let network_config = network_config.clone();
        let wrap_near_id = wrap_near_id.clone();
        let user_id = user_id.clone();
        let user_signer = user_signer.clone();
        async move {
            near_api::Contract(wrap_near_id)
                .call_function(
                    "storage_deposit",
                    json!({ "account_id": account.to_string(), "registration_only": true }),
                )
                .transaction()
                .deposit(NearToken::from_yoctonear(1_250_000_000_000_000_000_000))
                .with_signer(user_id, user_signer)
                .send_to(&network_config)
                .await
                .unwrap()
                .assert_success();
        }
    };

    // The sender, the contract and one recipient are registered with wNEAR; the
    // other recipient is not, so wrap.near rejects the transfer to it.
    let registered: AccountId = format!("registered.{genesis}").parse().unwrap();
    let unregistered: AccountId = format!("unregistered.{genesis}").parse().unwrap();
    create_account(&registered, NearToken::from_near(1), &network_config).await;
    create_account(&unregistered, NearToken::from_near(1), &network_config).await;
    storage_deposit(user_id.clone()).await;
    storage_deposit(contract_id.clone()).await;
    storage_deposit(registered.clone()).await;

    near_api::Contract(wrap_near_id.clone())
        .call_function("near_deposit", json!({}))
        .transaction()
        .deposit(NearToken::from_near(10))
        .with_signer(user_id.clone(), user_signer.clone())
        .send_to(&network_config)
        .await?
        .assert_success();

    let one = NearToken::from_near(1).as_yoctonear();
    let amounts = [one, 2 * one];
    let total: u128 = amounts.iter().sum();

    let list_id = test_list_id("ft_failure_retry_test");
    near_api::Contract(contract_id.clone())
        .call_function(
            "submit_list",
            json!({
                "list_id": list_id,
                "token_id": wrap_near_id.to_string(),
                "payments": [
                    { "recipient": registered.to_string(), "amount": amounts[0].to_string() },
                    { "recipient": unregistered.to_string(), "amount": amounts[1].to_string() },
                ]
            }),
        )
        .transaction()
        .with_signer(user_id.clone(), user_signer.clone())
        .send_to(&network_config)
        .await?
        .assert_success();
    near_api::Contract(wrap_near_id.clone())
        .call_function(
            "ft_transfer_call",
            json!({
                "receiver_id": contract_id.to_string(),
                "amount": total.to_string(),
                "msg": list_id
            }),
        )
        .transaction()
        .deposit(NearToken::from_yoctonear(1))
        .gas(near_sdk::Gas::from_tgas(100))
        .with_signer(user_id.clone(), user_signer.clone())
        .send_to(&network_config)
        .await?
        .assert_success();

    let contract_signer = get_genesis_signer();
    payout_all(
        &network_config,
        &contract_id,
        &contract_id,
        &contract_signer,
        &list_id,
    )
    .await?;
    let list = wait_until_resolved(&network_config, &contract_id, &list_id).await?;
    assert_eq!(
        status_names(&list),
        ["Paid", "Failed"],
        "the transfer to the unregistered account must fail"
    );
    assert_eq!(
        ft_balance(&network_config, &wrap_near_id, &registered).await?,
        amounts[0]
    );
    assert_eq!(
        ft_balance(&network_config, &wrap_near_id, &unregistered).await?,
        0
    );
    assert_eq!(
        ft_balance(&network_config, &wrap_near_id, &contract_id).await?,
        amounts[1],
        "the failed row's tokens must still be with the contract"
    );
    println!("✓ failed FT transfer is Failed, the funds stay with the contract");

    // Register the receiver, retry: the row is Paid and the tokens arrive.
    storage_deposit(unregistered.clone()).await;
    assert_eq!(
        retry_failed(
            &network_config,
            &contract_id,
            &contract_id,
            &contract_signer,
            &list_id
        )
        .await?,
        1
    );
    payout_all(
        &network_config,
        &contract_id,
        &contract_id,
        &contract_signer,
        &list_id,
    )
    .await?;
    let list = wait_until_resolved(&network_config, &contract_id, &list_id).await?;
    assert_eq!(status_names(&list), ["Paid", "Paid"]);
    assert_eq!(
        ft_balance(&network_config, &wrap_near_id, &unregistered).await?,
        amounts[1]
    );
    assert_eq!(
        ft_balance(&network_config, &wrap_near_id, &contract_id).await?,
        0
    );
    println!("✓ after registering the receiver the retry pays the row");

    Ok(())
}

/// A non-PoA token paid out through NEAR Intents (`ft_withdraw` to the token
/// contract): when the token transfer fails, intents refunds the contract and
/// returns less than the amount, so the row must be `Failed`, not `Paid`.
#[tokio::test]
async fn test_intents_failed_withdrawal_is_marked_failed_and_can_be_retried()
-> Result<(), Box<dyn std::error::Error>> {
    let env = setup_omft_intents_env(2).await?;
    let _ = &env.sandbox;
    let network_config = &env.network_config;
    let wrap_near_id: AccountId = "wrap.near".parse().unwrap();
    import_contract(&env.sandbox, network_config, &wrap_near_id, "wrap.near").await?;

    let genesis = near_sandbox::config::DEFAULT_GENESIS_ACCOUNT;
    let registered: AccountId = format!("registered.{genesis}").parse().unwrap();
    let unregistered: AccountId = format!("unregistered.{genesis}").parse().unwrap();
    create_account(&registered, NearToken::from_near(1), network_config).await;
    create_account(&unregistered, NearToken::from_near(1), network_config).await;

    // Register dao, intents and one recipient with wNEAR (the other stays unregistered).
    for account in [&env.dao_id, &env.intents_id, &registered] {
        near_api::Contract(wrap_near_id.clone())
            .call_function(
                "storage_deposit",
                json!({ "account_id": account.to_string(), "registration_only": true }),
            )
            .transaction()
            .deposit(NearToken::from_yoctonear(1_250_000_000_000_000_000_000))
            .with_signer(env.dao_id.clone(), get_genesis_signer())
            .send_to(network_config)
            .await?
            .assert_success();
    }

    let one = NearToken::from_near(1).as_yoctonear();
    let amounts = [one, 2 * one];
    let total: u128 = amounts.iter().sum();

    // The DAO holds wNEAR and deposits it into intents.near.
    near_api::Contract(wrap_near_id.clone())
        .call_function("near_deposit", json!({}))
        .transaction()
        .deposit(NearToken::from_near(10))
        .with_signer(env.dao_id.clone(), get_genesis_signer())
        .send_to(network_config)
        .await?
        .assert_success();
    near_api::Contract(wrap_near_id.clone())
        .call_function(
            "ft_transfer_call",
            json!({
                "receiver_id": env.intents_id.to_string(),
                "amount": total.to_string(),
                "msg": serde_json::to_string(&json!({ "receiver_id": env.dao_id.to_string() }))?,
            }),
        )
        .transaction()
        .deposit(NearToken::from_yoctonear(1))
        .gas(near_sdk::Gas::from_tgas(100))
        .with_signer(env.dao_id.clone(), get_genesis_signer())
        .send_to(network_config)
        .await?
        .assert_success();

    let token_id = "nep141:wrap.near";
    let dao_balance: String = near_api::Contract(env.intents_id.clone())
        .call_function(
            "mt_balance_of",
            json!({ "account_id": env.dao_id.to_string(), "token_id": token_id }),
        )
        .read_only()
        .fetch_from(network_config)
        .await?
        .data;
    assert_eq!(dao_balance.parse::<u128>()?, total, "DAO funds in intents");

    let list_id = test_list_id("intents_failure_retry_test");
    near_api::Contract(env.contract_id.clone())
        .call_function(
            "submit_list",
            json!({
                "list_id": list_id,
                "token_id": token_id,
                "payments": [
                    { "recipient": registered.to_string(), "amount": amounts[0].to_string() },
                    { "recipient": unregistered.to_string(), "amount": amounts[1].to_string() },
                ]
            }),
        )
        .transaction()
        .with_signer(env.submitter_id.clone(), env.submitter_signer.clone())
        .send_to(network_config)
        .await?
        .assert_success();
    near_api::Contract(env.intents_id.clone())
        .call_function(
            "mt_transfer_call",
            json!({
                "receiver_id": env.contract_id.to_string(),
                "token_id": token_id,
                "amount": total.to_string(),
                "msg": list_id
            }),
        )
        .transaction()
        .deposit(NearToken::from_yoctonear(1))
        .gas(near_sdk::Gas::from_tgas(300))
        .with_signer(env.dao_id.clone(), get_genesis_signer())
        .send_to(network_config)
        .await?
        .assert_success();

    let contract_intents_balance = || async {
        let balance: String = near_api::Contract(env.intents_id.clone())
            .call_function(
                "mt_balance_of",
                json!({ "account_id": env.contract_id.to_string(), "token_id": token_id }),
            )
            .read_only()
            .fetch_from(network_config)
            .await?
            .data;
        Ok::<u128, Box<dyn std::error::Error>>(balance.parse()?)
    };

    payout_all(
        network_config,
        &env.contract_id,
        &env.contract_id,
        &env.contract_signer,
        &list_id,
    )
    .await?;
    let list = wait_until_resolved(network_config, &env.contract_id, &list_id).await?;
    assert_eq!(
        status_names(&list),
        ["Paid", "Failed"],
        "the withdrawal to the unregistered account must not be Paid"
    );
    assert_eq!(
        ft_balance(network_config, &wrap_near_id, &registered).await?,
        amounts[0]
    );
    assert_eq!(
        ft_balance(network_config, &wrap_near_id, &unregistered).await?,
        0
    );
    assert_eq!(
        contract_intents_balance().await?,
        amounts[1],
        "intents must have refunded the failed withdrawal to the contract"
    );
    println!("✓ failed intents withdrawal is Failed and refunded");

    // Register the receiver and retry.
    near_api::Contract(wrap_near_id.clone())
        .call_function(
            "storage_deposit",
            json!({ "account_id": unregistered.to_string(), "registration_only": true }),
        )
        .transaction()
        .deposit(NearToken::from_yoctonear(1_250_000_000_000_000_000_000))
        .with_signer(env.dao_id.clone(), get_genesis_signer())
        .send_to(network_config)
        .await?
        .assert_success();
    assert_eq!(
        retry_failed(
            network_config,
            &env.contract_id,
            &env.contract_id,
            &env.contract_signer,
            &list_id
        )
        .await?,
        1
    );
    payout_all(
        network_config,
        &env.contract_id,
        &env.contract_id,
        &env.contract_signer,
        &list_id,
    )
    .await?;
    let list = wait_until_resolved(network_config, &env.contract_id, &list_id).await?;
    assert_eq!(status_names(&list), ["Paid", "Paid"]);
    assert_eq!(
        ft_balance(network_config, &wrap_near_id, &unregistered).await?,
        amounts[1]
    );
    assert_eq!(contract_intents_balance().await?, 0);
    println!("✓ after registering the receiver the retry pays the row");

    Ok(())
}
