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

/// Domain for the treasury's own MPC key (`path = predecessor = treasury`).
pub async fn treasury_eddsa_domain(pool: &PgPool, account_id: &str) -> Result<u32, String> {
    let stored: Option<Option<i32>> = sqlx::query_scalar(
        "SELECT mpc_eddsa_domain_id FROM monitored_accounts WHERE account_id = $1",
    )
    .bind(account_id)
    .fetch_optional(pool)
    .await
    .map_err(|e| format!("Failed to read mpc_eddsa_domain_id for {account_id}: {e}"))?;
    Ok(eddsa_domain_from_stored(stored.flatten()))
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
