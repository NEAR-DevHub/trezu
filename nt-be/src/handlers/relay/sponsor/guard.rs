//! Automatic abuse prevention for sponsored relays.
//!
//! The sponsor fronts NEAR for the storage a relayed proposal or vote adds to
//! the DAO contract (plus token registrations and attached deposits). An
//! abuser can farm that: create a treasury, relay many tiny proposals that
//! each max out the storage allowance, and drain the DAO's balance. One such
//! treasury took 0.04 NEAR every 20 s.
//!
//! The guard runs at the relay worker's authorize stage, before anything is
//! signed:
//! - a blocked treasury or actor is refused;
//! - a treasury whose sponsored spend in the last hour or 24 hours would go
//!   over its limit (`SPONSOR_TREASURY_HOURLY_LIMIT_MILLINEAR`,
//!   `SPONSOR_TREASURY_DAILY_LIMIT_MILLINEAR`) is blocked, together with every
//!   account that relayed for it and every address those relays came from
//!   (for `SPONSOR_ABUSE_BLOCK_HOURS`), and an alert goes out.
//!
//! A treasury holding less than `SPONSOR_LOW_BALANCE_USD` gets at most
//! `SPONSOR_LOW_BALANCE_DAILY_ACTIONS` sponsored actions (relays past
//! authorization) in 24 hours: farming the sponsor takes many actions and
//! little money, real use the other way round. The balance is read only once
//! a treasury reaches the cap. Enterprise treasuries are exempt.
//!
//! A treasury an operator disabled (`monitored_accounts.enabled = false`) is
//! refused the same way, and blocked accounts can't create treasuries.
//! Blocked addresses can't reach the API at all (`utils::api_guard`). Blocks
//! live in `sponsor_blocks`; operators list, add and lift them on the status
//! manager's Sponsor Blocks tab (`/internal/warnings`, see `sponsor::admin`).

use std::{net::IpAddr, sync::Arc};

use axum::http::StatusCode;
use bigdecimal::{BigDecimal, ToPrimitive};
use ipnet::IpNet;
use near_api::{AccountId, NearToken};
use sqlx::PgPool;

use crate::{
    AppState,
    config::plans::PlanType,
    handlers::{
        relay::parse::{RelayError, error_response, logged},
        user::assets::cached_account_assets,
    },
    services::public_dashboard::asset_usd_value,
    utils::api_error::ApiError,
};

/// NEAR the sponsor has fronted one treasury recently, in yoctoNEAR.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RecentSpend {
    pub last_hour: u128,
    pub last_day: u128,
}

/// The configured limits.
#[derive(Debug, Clone, Copy)]
pub struct SpendLimits {
    pub hourly: NearToken,
    pub daily: NearToken,
}

impl SpendLimits {
    pub fn from_state(state: &AppState) -> Self {
        Self {
            hourly: state.env_vars.sponsor_treasury_hourly_limit,
            daily: state.env_vars.sponsor_treasury_daily_limit,
        }
    }
}

/// Why fronting `next` more would go over a limit, or `None` if it fits.
pub fn over_limit(spend: RecentSpend, next: NearToken, limits: SpendLimits) -> Option<String> {
    let next = next.as_yoctonear();
    let check = |window: &str, spent: u128, limit: NearToken| {
        let total = spent.saturating_add(next);
        (total > limit.as_yoctonear()).then(|| {
            format!(
                "sponsored spend in the last {window} would reach {} (limit {})",
                NearToken::from_yoctonear(total).exact_amount_display(),
                limit.exact_amount_display(),
            )
        })
    };
    check("hour", spend.last_hour, limits.hourly)
        .or_else(|| check("24 hours", spend.last_day, limits.daily))
}

/// The network a block on `ip` covers: the address itself for IPv4, its /64
/// for IPv6 (what one end host is normally given, see `utils::client_ip`).
pub fn block_network(ip: IpAddr) -> IpNet {
    let prefix = if ip.is_ipv4() { 32 } else { 64 };
    IpNet::new(ip, prefix)
        .expect("prefix fits the address family")
        .trunc()
}

/// Why the sponsor won't pay for the treasury or the account, if it won't: an
/// active row in `sponsor_blocks`, or a treasury an operator disabled
/// (`monitored_accounts.enabled = false`; nothing sets that automatically).
pub async fn active_block(
    pool: &PgPool,
    treasury_id: Option<&str>,
    account_id: Option<&str>,
) -> sqlx::Result<Option<String>> {
    sqlx::query_scalar::<_, String>(
        r#"
        SELECT reason FROM sponsor_blocks
        WHERE lifted_at IS NULL
          AND (expires_at IS NULL OR expires_at > NOW())
          AND (treasury_id = $1 OR account_id = $2)
        UNION ALL
        SELECT 'treasury disabled (monitored_accounts.enabled = false)'
        FROM monitored_accounts
        WHERE account_id = $1 AND NOT enabled
        LIMIT 1
        "#,
    )
    .bind(treasury_id)
    .bind(account_id)
    .fetch_optional(pool)
    .await
}

/// NEAR the sponsor fronted `treasury_id` in the last hour and 24 hours:
/// the storage top-ups and token registrations signed for it that have not
/// failed or been replaced. Attached proposal deposits are left out: only
/// treasuries onboarded before April 2026 may attach more than 1 yoctoNEAR,
/// and only up to their own proposal bond.
pub async fn recent_spend(pool: &PgPool, treasury_id: &str) -> sqlx::Result<RecentSpend> {
    let (last_hour, last_day) = sqlx::query_as::<_, (BigDecimal, BigDecimal)>(
        r#"
        SELECT
            COALESCE(SUM(t.spend_yocto) FILTER (WHERE t.created_at > NOW() - INTERVAL '1 hour'), 0),
            COALESCE(SUM(t.spend_yocto), 0)
        FROM relay_transactions t
        JOIN relay_operations o ON o.id = t.operation_id
        WHERE o.treasury_id = $1
          AND o.created_at > NOW() - INTERVAL '25 hours'
          AND t.created_at > NOW() - INTERVAL '24 hours'
          AND t.state NOT IN ('failed', 'superseded')
          AND (t.step_key = 'storage_topup' OR t.step_key LIKE 'registration:%')
        "#,
    )
    .bind(treasury_id)
    .fetch_one(pool)
    .await?;
    let yocto = |amount: BigDecimal| amount.to_u128().unwrap_or(u128::MAX);
    Ok(RecentSpend {
        last_hour: yocto(last_hour),
        last_day: yocto(last_day),
    })
}

/// What the low-balance cap needs to know about a treasury.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DailyActions {
    /// Relays for the treasury that got past authorization in the last 24
    /// hours, the one being decided left out.
    pub count: i64,
    pub plan: PlanType,
    pub is_confidential: bool,
}

pub async fn daily_actions(
    pool: &PgPool,
    treasury_id: &str,
    except: Option<uuid::Uuid>,
) -> sqlx::Result<DailyActions> {
    let (count, plan, is_confidential) =
        sqlx::query_as::<_, (i64, Option<PlanType>, Option<bool>)>(
            r#"
        SELECT
            (SELECT COUNT(*) FROM relay_operations
             WHERE treasury_id = $1
               AND created_at > NOW() - INTERVAL '24 hours'
               AND id IS DISTINCT FROM $2
               AND (stage <> 'authorize' OR state = 'succeeded')),
            ma.plan_type,
            ma.is_confidential_account
        FROM (SELECT 1) AS one
        LEFT JOIN monitored_accounts ma ON ma.account_id = $1
        "#,
        )
        .bind(treasury_id)
        .bind(except)
        .fetch_one(pool)
        .await?;
    Ok(DailyActions {
        count,
        plan: plan.unwrap_or(PlanType::Free),
        is_confidential: is_confidential.unwrap_or(false),
    })
}

/// The treasury's assets in US dollars, as the app lists them; `None` if
/// they couldn't be read.
async fn balance_usd(
    state: &Arc<AppState>,
    treasury_id: &AccountId,
    confidential: bool,
) -> Option<f64> {
    match cached_account_assets(state, treasury_id, confidential).await {
        Ok(assets) => assets
            .iter()
            .map(asset_usd_value)
            .sum::<BigDecimal>()
            .to_f64(),
        Err((status, message)) => {
            tracing::warn!(%treasury_id, %status, %message, "low-balance cap: balance read failed");
            None
        }
    }
}

/// The refusal for a treasury that used up its sponsored actions for a low
/// balance, or `None`. The relay `except` (the one being decided) isn't
/// counted.
/// A balance that can't be read lets the relay through: the spend limits
/// still apply.
pub async fn low_balance_refusal(
    state: &Arc<AppState>,
    treasury_id: &AccountId,
    except: Option<uuid::Uuid>,
) -> sqlx::Result<Option<RelayError>> {
    let cap = state.env_vars.sponsor_low_balance_daily_actions;
    let actions = daily_actions(&state.db_pool, treasury_id.as_str(), except).await?;
    if actions.count < cap || actions.plan == PlanType::Enterprise {
        return Ok(None);
    }
    let Some(balance) = balance_usd(state, treasury_id, actions.is_confidential).await else {
        return Ok(None);
    };
    if balance >= state.env_vars.sponsor_low_balance_usd as f64 {
        return Ok(None);
    }
    Ok(Some(logged(
        ApiError::sponsor_daily_limit(),
        &format!(
            "{treasury_id} used {} sponsored actions today with ${balance:.2}",
            actions.count
        ),
    )))
}

/// What [`block_abuse`] blocked.
#[derive(Debug, Default)]
pub struct BlockedAbuse {
    pub accounts: Vec<String>,
    pub networks: Vec<String>,
}

/// Block the treasury until an operator lifts it, and for `block_hours` every
/// account that relayed for it in the last 24 hours and every address those
/// accounts relayed from. Rows already blocked are left as they are.
pub async fn block_abuse(
    pool: &PgPool,
    treasury_id: &str,
    actor: &str,
    reason: &str,
    block_hours: i64,
) -> sqlx::Result<BlockedAbuse> {
    let mut tx = pool.begin().await?;
    sqlx::query(
        r#"
        INSERT INTO sponsor_blocks (treasury_id, reason)
        SELECT $1, $2
        WHERE NOT EXISTS (
            SELECT 1 FROM sponsor_blocks
            WHERE treasury_id = $1 AND lifted_at IS NULL
              AND (expires_at IS NULL OR expires_at > NOW())
        )
        "#,
    )
    .bind(treasury_id)
    .bind(reason)
    .execute(&mut *tx)
    .await?;

    let accounts = sqlx::query_scalar::<_, String>(
        r#"
        SELECT DISTINCT actor_account_id FROM relay_operations
        WHERE treasury_id = $1 AND created_at > NOW() - INTERVAL '24 hours'
        UNION
        SELECT $2
        "#,
    )
    .bind(treasury_id)
    .bind(actor)
    .fetch_all(&mut *tx)
    .await?;

    let ips = sqlx::query_scalar::<_, String>(
        r#"
        SELECT DISTINCT host(client_ip) FROM relay_operations
        WHERE actor_account_id = ANY($1)
          AND client_ip IS NOT NULL
          AND created_at > NOW() - INTERVAL '24 hours'
        "#,
    )
    .bind(&accounts)
    .fetch_all(&mut *tx)
    .await?;
    let mut networks: Vec<String> = ips
        .iter()
        .filter_map(|ip| ip.parse::<IpAddr>().ok())
        .map(|ip| block_network(ip).to_string())
        .collect();
    networks.sort();
    networks.dedup();

    let reason = format!("{reason} (treasury {treasury_id})");
    for account in &accounts {
        sqlx::query(
            r#"
            INSERT INTO sponsor_blocks (account_id, reason, expires_at)
            SELECT $1, $2, NOW() + make_interval(hours => $3)
            WHERE NOT EXISTS (
                SELECT 1 FROM sponsor_blocks
                WHERE account_id = $1 AND lifted_at IS NULL
                  AND (expires_at IS NULL OR expires_at > NOW())
            )
            "#,
        )
        .bind(account)
        .bind(&reason)
        .bind(block_hours as i32)
        .execute(&mut *tx)
        .await?;
    }
    for network in &networks {
        sqlx::query(
            r#"
            INSERT INTO sponsor_blocks (network, reason, expires_at)
            SELECT $1::cidr, $2, NOW() + make_interval(hours => $3)
            WHERE NOT EXISTS (
                SELECT 1 FROM sponsor_blocks
                WHERE network = $1::cidr AND lifted_at IS NULL
                  AND (expires_at IS NULL OR expires_at > NOW())
            )
            "#,
        )
        .bind(network)
        .bind(&reason)
        .bind(block_hours as i32)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(BlockedAbuse { accounts, networks })
}

/// Decide whether the sponsor may front `fronting` more for `actor`'s relay
/// on `treasury_id`. `Ok(Err(_))` is the refusal for the user; `Err(_)` a
/// read or write that failed and is worth retrying.
pub async fn screen(
    state: &Arc<AppState>,
    operation_id: uuid::Uuid,
    treasury_id: &AccountId,
    actor: &AccountId,
    fronting: NearToken,
) -> sqlx::Result<Result<(), RelayError>> {
    let pool = &state.db_pool;
    if let Some(reason) =
        active_block(pool, Some(treasury_id.as_str()), Some(actor.as_str())).await?
    {
        tracing::warn!(%treasury_id, %actor, %reason, "relay refused: sponsor block");
        return Ok(Err(refusal()));
    }
    if let Some(refusal) = low_balance_refusal(state, treasury_id, Some(operation_id)).await? {
        return Ok(Err(refusal));
    }
    let spend = recent_spend(pool, treasury_id.as_str()).await?;
    let Some(reason) = over_limit(spend, fronting, SpendLimits::from_state(state)) else {
        return Ok(Ok(()));
    };
    let blocked = block_abuse(
        pool,
        treasury_id.as_str(),
        actor.as_str(),
        &reason,
        state.env_vars.sponsor_abuse_block_hours,
    )
    .await?;
    if !blocked.networks.is_empty() {
        crate::utils::api_guard::refresh_now(pool, &state.route_controls).await;
    }
    // P1: Sentry routes it to the alerts chat.
    crate::error_event!(
        crate::error_event::ErrorCode::SponsorAbuseBlocked,
        %treasury_id,
        reason,
        accounts = ?blocked.accounts,
        networks = ?blocked.networks
    );
    Ok(Err(refusal()))
}

fn refusal() -> RelayError {
    error_response(StatusCode::FORBIDDEN, "sponsor block")
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    const LIMITS: SpendLimits = SpendLimits {
        hourly: NearToken::from_millinear(500),
        daily: NearToken::from_millinear(1500),
    };

    fn millinear(n: u128) -> u128 {
        NearToken::from_millinear(n).as_yoctonear()
    }

    #[test]
    fn spend_within_both_limits_is_allowed() {
        let spend = RecentSpend {
            last_hour: millinear(400),
            last_day: millinear(1000),
        };
        assert_eq!(
            over_limit(spend, NearToken::from_millinear(100), LIMITS),
            None
        );
    }

    #[test]
    fn going_over_the_hourly_limit_is_caught() {
        // The drain seen on 2026-12-19: 0.04 NEAR per relay, every ~20 s.
        let spend = RecentSpend {
            last_hour: millinear(480),
            last_day: millinear(480),
        };
        let reason = over_limit(spend, NearToken::from_millinear(40), LIMITS).unwrap();
        assert!(reason.contains("last hour"), "{reason}");
    }

    #[test]
    fn going_over_the_daily_limit_is_caught() {
        let spend = RecentSpend {
            last_hour: 0,
            last_day: millinear(1490),
        };
        let reason = over_limit(spend, NearToken::from_millinear(40), LIMITS).unwrap();
        assert!(reason.contains("24 hours"), "{reason}");
    }

    #[test]
    fn a_full_confidential_bulk_proposal_fits_the_hourly_limit() {
        // 4,000 bytes plus 500 hashes × 65 bytes at 10^19 yocto per byte.
        let bulk = NearToken::from_yoctonear(36_500 * 10u128.pow(19));
        assert_eq!(over_limit(RecentSpend::default(), bulk, LIMITS), None);
    }

    #[test]
    fn ipv6_blocks_cover_the_whole_slash_64() {
        assert_eq!(
            block_network("2001:db8:1:2:3:4:5:6".parse().unwrap()).to_string(),
            "2001:db8:1:2::/64"
        );
        assert_eq!(
            block_network("203.0.113.7".parse().unwrap()).to_string(),
            "203.0.113.7/32"
        );
    }

    async fn seed_spend(pool: &PgPool, treasury: &str, actor: &str, ip: &str, yocto: u128, n: u8) {
        for i in 0..n {
            let op = uuid::Uuid::new_v4();
            sqlx::query(
                "INSERT INTO relay_operations (id, treasury_id, actor_account_id, operation_kind, submission_payload, client_ip)
                 VALUES ($1, $2, $3, 'add_proposal', '\\x00', $4::inet)",
            )
            .bind(op)
            .bind(treasury)
            .bind(actor)
            .bind(ip)
            .execute(pool)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO relay_transactions (id, operation_id, step_key, state, public_key, nonce, valid_until_height, tx_hash, signed_tx, spend_yocto, broadcast_at)
                 VALUES ($1, $2, 'storage_topup', 'succeeded', 'ed25519:k', $3, 1, $4, '\\x00', $5::numeric, NOW())",
            )
            .bind(uuid::Uuid::new_v4())
            .bind(op)
            .bind((uuid::Uuid::new_v4().as_u128() >> 66) as i64)
            .bind(format!("{treasury}-{i}-{}", uuid::Uuid::new_v4()))
            .bind(yocto.to_string())
            .execute(pool)
            .await
            .unwrap();
        }
    }

    #[sqlx::test]
    async fn spend_sums_only_this_treasurys_live_transactions(pool: PgPool) {
        let forty = millinear(40);
        seed_spend(
            &pool,
            "abuse.sputnik-dao.near",
            "farmer.near",
            "203.0.113.7",
            forty,
            5,
        )
        .await;
        seed_spend(
            &pool,
            "other.sputnik-dao.near",
            "member.near",
            "198.51.100.1",
            forty,
            1,
        )
        .await;
        let set = |sql: &'static str| {
            let pool = pool.clone();
            async move { sqlx::query(sql).execute(&pool).await.unwrap() }
        };
        // Failed, an attached proposal deposit, and older than an hour: one each.
        set("UPDATE relay_transactions SET state = 'failed' WHERE tx_hash LIKE 'abuse.sputnik-dao.near-2-%'").await;
        set("UPDATE relay_transactions SET step_key = 'relay' WHERE tx_hash LIKE 'abuse.sputnik-dao.near-3-%'").await;
        set("UPDATE relay_transactions SET created_at = NOW() - INTERVAL '2 hours' WHERE tx_hash LIKE 'abuse.sputnik-dao.near-4-%'").await;
        let spend = recent_spend(&pool, "abuse.sputnik-dao.near").await.unwrap();
        assert_eq!(spend.last_hour, 2 * forty);
        assert_eq!(spend.last_day, 3 * forty);
    }

    #[sqlx::test]
    async fn blocking_a_treasury_blocks_its_accounts_and_addresses_until_lifted(pool: PgPool) {
        let treasury = "abuse.sputnik-dao.near";
        seed_spend(&pool, treasury, "farmer.near", "203.0.113.7", 1, 1).await;
        seed_spend(&pool, treasury, "helper.near", "2001:db8::1", 1, 1).await;
        // A member of an unrelated treasury who never relayed for it.
        seed_spend(
            &pool,
            "other.sputnik-dao.near",
            "member.near",
            "198.51.100.1",
            1,
            1,
        )
        .await;

        let blocked = block_abuse(&pool, treasury, "farmer.near", "too much", 48)
            .await
            .unwrap();
        assert_eq!(blocked.accounts.len(), 2);
        assert_eq!(blocked.networks, vec!["2001:db8::/64", "203.0.113.7/32"]);

        let is_blocked = |t: Option<&'static str>, a: Option<&'static str>| {
            let pool = pool.clone();
            async move { active_block(&pool, t, a).await.unwrap().is_some() }
        };
        assert!(is_blocked(Some(treasury), None).await);
        assert!(is_blocked(None, Some("helper.near")).await);
        assert!(!is_blocked(Some("other.sputnik-dao.near"), Some("member.near")).await);

        // Blocking again adds no duplicate rows.
        block_abuse(&pool, treasury, "farmer.near", "too much", 48)
            .await
            .unwrap();
        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sponsor_blocks")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(rows, 5);

        sqlx::query("UPDATE sponsor_blocks SET lifted_at = NOW() WHERE treasury_id = $1")
            .bind(treasury)
            .execute(&pool)
            .await
            .unwrap();
        assert!(!is_blocked(Some(treasury), None).await);

        sqlx::query("UPDATE sponsor_blocks SET expires_at = NOW() - INTERVAL '1 second' WHERE account_id IS NOT NULL")
            .execute(&pool)
            .await
            .unwrap();
        assert!(
            !is_blocked(None, Some("farmer.near")).await,
            "account blocks expire"
        );
    }

    #[sqlx::test]
    async fn a_treasury_an_operator_disabled_is_refused(pool: PgPool) {
        let set_enabled = |treasury: &'static str, enabled: bool| {
            let pool = pool.clone();
            async move {
                sqlx::query(
                    "INSERT INTO monitored_accounts (account_id, enabled) VALUES ($1, $2)
                     ON CONFLICT (account_id) DO UPDATE SET enabled = EXCLUDED.enabled",
                )
                .bind(treasury)
                .bind(enabled)
                .execute(&pool)
                .await
                .unwrap();
            }
        };
        set_enabled("off.sputnik-dao.near", false).await;
        set_enabled("on.sputnik-dao.near", true).await;

        let reason = active_block(&pool, Some("off.sputnik-dao.near"), Some("member.near"))
            .await
            .unwrap();
        assert!(reason.unwrap().contains("disabled"));
        for treasury in ["on.sputnik-dao.near", "unknown.sputnik-dao.near"] {
            assert_eq!(
                active_block(&pool, Some(treasury), Some("member.near"))
                    .await
                    .unwrap(),
                None,
                "{treasury}"
            );
        }
        // An account named like a disabled treasury isn't blocked by it.
        assert_eq!(
            active_block(&pool, None, Some("off.sputnik-dao.near"))
                .await
                .unwrap(),
            None
        );

        set_enabled("off.sputnik-dao.near", true).await;
        assert_eq!(
            active_block(&pool, Some("off.sputnik-dao.near"), None)
                .await
                .unwrap(),
            None
        );
    }

    /// Stores `usd` of USDC as `treasury`'s cached assets, so the guard reads
    /// that balance without RPC.
    pub(crate) async fn cache_balance_usd(state: &AppState, treasury: &str, usd: u64) {
        use crate::{
            handlers::user::assets::{Balance, SimplifiedToken, TokenResidency},
            utils::cache::CacheTier,
        };
        let usdc = SimplifiedToken {
            id: "usdc".into(),
            contract_id: Some("usdc.near".into()),
            lockup_instance_id: None,
            lockup_account_id: None,
            ft_lockup_schedule: None,
            residency: TokenResidency::Ft,
            network: "near".into(),
            chain_name: "Near Protocol".into(),
            symbol: "USDC".into(),
            balance: Balance::Standard {
                total: (usd * 1_000_000).to_string(),
                locked: "0".into(),
            },
            decimals: 6,
            price: "1".into(),
            name: "USDC".into(),
            icon: None,
            chain_icons: None,
        };
        let _: Vec<SimplifiedToken> = state
            .cache
            .cached(
                CacheTier::ShortTerm,
                format!("{treasury}-user-assets"),
                async move { Ok::<_, (StatusCode, String)>(vec![usdc]) },
            )
            .await
            .unwrap();
    }

    /// `n` relays for `treasury` created `age` ago, in `stage` and `state`.
    async fn seed_actions(
        pool: &PgPool,
        treasury: &str,
        n: usize,
        stage: &str,
        state: &str,
        age: &str,
    ) {
        for _ in 0..n {
            sqlx::query(
                "INSERT INTO relay_operations (id, treasury_id, actor_account_id, operation_kind, submission_payload, stage, state, created_at)
                 VALUES ($1, $2, 'member.near', 'add_proposal', '\\x00', $3::relay_operation_stage, $4::relay_operation_state, NOW() - $5::interval)",
            )
            .bind(uuid::Uuid::new_v4())
            .bind(treasury)
            .bind(stage)
            .bind(state)
            .bind(age)
            .execute(pool)
            .await
            .unwrap();
        }
    }

    #[sqlx::test]
    async fn daily_actions_count_relays_past_authorization_in_the_last_day(pool: PgPool) {
        let t = "small.sputnik-dao.near";
        seed_actions(&pool, t, 3, "relay", "pending", "1 minute").await;
        seed_actions(&pool, t, 2, "settle", "succeeded", "3 hours").await;
        seed_actions(&pool, t, 1, "settle", "failed", "3 hours").await;
        // Not counted: refused or still waiting at authorize, older than a
        // day, another treasury.
        seed_actions(&pool, t, 4, "authorize", "failed", "1 minute").await;
        seed_actions(&pool, t, 1, "authorize", "pending", "1 minute").await;
        seed_actions(&pool, t, 5, "settle", "succeeded", "25 hours").await;
        seed_actions(
            &pool,
            "other.sputnik-dao.near",
            5,
            "relay",
            "pending",
            "1 minute",
        )
        .await;

        let actions = daily_actions(&pool, t, None).await.unwrap();
        assert_eq!(actions.count, 6);
        assert_eq!(actions.plan, PlanType::Free, "no monitored_accounts row");

        let current: uuid::Uuid = sqlx::query_scalar(
            "SELECT id FROM relay_operations WHERE treasury_id = $1 AND stage = 'relay' LIMIT 1",
        )
        .bind(t)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(
            daily_actions(&pool, t, Some(current)).await.unwrap().count,
            5
        );
    }

    #[sqlx::test]
    async fn a_low_balance_treasury_gets_ten_sponsored_actions_a_day(pool: PgPool) {
        let state = Arc::new(crate::utils::test_utils::build_test_state(pool.clone()));
        assert_eq!(state.env_vars.sponsor_low_balance_daily_actions, 10);
        assert_eq!(state.env_vars.sponsor_low_balance_usd, 100);
        let refused = |treasury: &'static str| {
            let state = state.clone();
            async move {
                low_balance_refusal(&state, &treasury.parse().unwrap(), None)
                    .await
                    .unwrap()
                    .map(|error| error.code)
            }
        };

        // Nine actions: under the cap whatever the balance (none is cached,
        // so a balance read here would fail open and hide a wrong count).
        seed_actions(
            &pool,
            "poor.sputnik-dao.near",
            9,
            "settle",
            "succeeded",
            "1 hour",
        )
        .await;
        cache_balance_usd(&state, "poor.sputnik-dao.near", 50).await;
        assert_eq!(refused("poor.sputnik-dao.near").await, None);
        // The tenth used, the eleventh is refused.
        seed_actions(
            &pool,
            "poor.sputnik-dao.near",
            1,
            "relay",
            "pending",
            "1 minute",
        )
        .await;
        assert_eq!(
            refused("poor.sputnik-dao.near").await,
            Some(crate::utils::api_error::ApiErrorCode::SponsorDailyLimit)
        );

        // Ten actions, but $100 or more.
        seed_actions(
            &pool,
            "funded.sputnik-dao.near",
            10,
            "settle",
            "succeeded",
            "1 hour",
        )
        .await;
        cache_balance_usd(&state, "funded.sputnik-dao.near", 100).await;
        assert_eq!(refused("funded.sputnik-dao.near").await, None);

        // Enterprise is exempt.
        seed_actions(
            &pool,
            "corp.sputnik-dao.near",
            10,
            "settle",
            "succeeded",
            "1 hour",
        )
        .await;
        cache_balance_usd(&state, "corp.sputnik-dao.near", 0).await;
        sqlx::query("INSERT INTO monitored_accounts (account_id, enabled, plan_type) VALUES ('corp.sputnik-dao.near', true, 'enterprise')")
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(refused("corp.sputnik-dao.near").await, None);
    }
}
