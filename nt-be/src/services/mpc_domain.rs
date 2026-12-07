//! Per-treasury v1.signer EdDSA domain.
//!
//! Domain 1 is the key existing confidential treasuries already registered.
//! Domain 5 is the post-rotation key. A treasury always derives and signs
//! with the domain stored for it, so the signature matches `add_public_key`.

use sqlx::PgPool;

use crate::constants::{MPC_EDDSA_DOMAIN_CURRENT, MPC_EDDSA_DOMAIN_LEGACY};

/// Map a stored column to the domain we actually send to `v1.signer`.
/// NULL and anything other than the two known domains stay on the legacy key.
pub fn eddsa_domain_from_stored(stored: Option<i32>) -> u32 {
    match stored {
        Some(id)
            if id == MPC_EDDSA_DOMAIN_LEGACY as i32 || id == MPC_EDDSA_DOMAIN_CURRENT as i32 =>
        {
            id as u32
        }
        _ => MPC_EDDSA_DOMAIN_LEGACY,
    }
}

async fn read_domain(
    pool: &PgPool,
    account_id: &str,
    sql: &str,
    label: &str,
) -> Result<u32, String> {
    let stored: Option<Option<i32>> = sqlx::query_scalar(sql)
        .bind(account_id)
        .fetch_optional(pool)
        .await
        .map_err(|e| format!("Failed to read {label} for {account_id}: {e}"))?;
    Ok(eddsa_domain_from_stored(stored.flatten()))
}

/// Domain for the treasury's own MPC key (`path = predecessor = treasury`).
pub async fn treasury_eddsa_domain(pool: &PgPool, account_id: &str) -> Result<u32, String> {
    read_domain(
        pool,
        account_id,
        "SELECT mpc_eddsa_domain_id FROM monitored_accounts WHERE account_id = $1",
        "mpc_eddsa_domain_id",
    )
    .await
}

/// Domain the bulk-payment subaccount registered. Unset rows stay on domain 1,
/// which is what already-deployed subaccount wasm derives and signs with.
pub async fn bulk_eddsa_domain(pool: &PgPool, account_id: &str) -> Result<u32, String> {
    read_domain(
        pool,
        account_id,
        "SELECT bulk_mpc_eddsa_domain_id FROM monitored_accounts WHERE account_id = $1",
        "bulk_mpc_eddsa_domain_id",
    )
    .await
}

/// Stamp the post-rotation domain onto a treasury that does not have one yet.
/// A row that already has a domain (including an explicit legacy 1) is unchanged.
pub async fn assign_current_treasury_domain(
    pool: &PgPool,
    account_id: &str,
) -> Result<u32, String> {
    let stored: Option<i32> = sqlx::query_scalar(
        r#"
        UPDATE monitored_accounts
        SET mpc_eddsa_domain_id = COALESCE(mpc_eddsa_domain_id, $2)
        WHERE account_id = $1
        RETURNING mpc_eddsa_domain_id
        "#,
    )
    .bind(account_id)
    .bind(MPC_EDDSA_DOMAIN_CURRENT as i32)
    .fetch_optional(pool)
    .await
    .map_err(|e| format!("Failed to assign MPC domain for {account_id}: {e}"))?
    .flatten();

    stored
        .map(|id| eddsa_domain_from_stored(Some(id)))
        .ok_or_else(|| format!("Treasury {account_id} is not registered"))
}

/// Remember which domain the live bulk-payment contract registered.
/// The first value wins so a later wasm deploy cannot retarget an account
/// that already added its key.
pub async fn store_bulk_eddsa_domain(
    pool: &PgPool,
    account_id: &str,
    domain_id: u32,
) -> Result<(), String> {
    if eddsa_domain_from_stored(Some(domain_id as i32)) != domain_id {
        return Err(format!("Refusing to store unknown MPC domain {domain_id}"));
    }
    sqlx::query(
        r#"
        UPDATE monitored_accounts
        SET bulk_mpc_eddsa_domain_id = COALESCE(bulk_mpc_eddsa_domain_id, $2)
        WHERE account_id = $1
        "#,
    )
    .bind(account_id)
    .bind(domain_id as i32)
    .execute(pool)
    .await
    .map_err(|e| format!("Failed to store bulk MPC domain for {account_id}: {e}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_domain_stays_on_the_legacy_key() {
        assert_eq!(eddsa_domain_from_stored(None), MPC_EDDSA_DOMAIN_LEGACY);
        assert_eq!(eddsa_domain_from_stored(Some(99)), MPC_EDDSA_DOMAIN_LEGACY);
    }

    #[test]
    fn known_domains_round_trip() {
        assert_eq!(
            eddsa_domain_from_stored(Some(MPC_EDDSA_DOMAIN_LEGACY as i32)),
            MPC_EDDSA_DOMAIN_LEGACY
        );
        assert_eq!(
            eddsa_domain_from_stored(Some(MPC_EDDSA_DOMAIN_CURRENT as i32)),
            MPC_EDDSA_DOMAIN_CURRENT
        );
    }
}
