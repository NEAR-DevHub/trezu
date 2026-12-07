use crate::app_state::AppState;
use near_api::{Contract, NearGas};
use serde::Deserialize;
use sqlx::PgPool;
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

const PAYOUT_BATCH_GAS: NearGas = NearGas::from_tgas(1000);

/// Response type for view_list contract call
#[derive(Debug, Deserialize)]
struct PaymentListView {
    status: PaymentListStatus,
    payments: Vec<PaymentView>,
    #[allow(dead_code)]
    created_at: u64,
}

#[derive(Debug, Deserialize)]
struct PaymentView {
    status: PaymentItemStatus,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum PaymentItemStatus {
    Simple(String),
    Object(serde_json::Value),
}

impl PaymentItemStatus {
    fn is(&self, name: &str) -> bool {
        match self {
            PaymentItemStatus::Simple(s) => s == name,
            PaymentItemStatus::Object(v) => v.get(name).is_some(),
        }
    }

    fn is_pending(&self) -> bool {
        self.is("Pending")
    }

    /// Payment sent, its result is not yet resolved by the contract callback.
    fn is_processing(&self) -> bool {
        self.is("Processing")
    }

    /// The payment failed or was refunded: nothing was delivered.
    fn is_failed(&self) -> bool {
        self.is("Failed")
    }
}

impl PaymentListView {
    fn has_pending_payments(&self) -> bool {
        self.payments.iter().any(|p| p.status.is_pending())
    }

    fn has_processing_payments(&self) -> bool {
        self.payments.iter().any(|p| p.status.is_processing())
    }

    /// Row indices currently `Processing`.
    fn processing_rows(&self) -> Vec<usize> {
        self.payments
            .iter()
            .enumerate()
            .filter(|(_, p)| p.status.is_processing())
            .map(|(i, _)| i)
            .collect()
    }

    fn failed_payments_count(&self) -> usize {
        self.payments
            .iter()
            .filter(|p| p.status.is_failed())
            .count()
    }
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
#[allow(non_snake_case)]
enum PaymentListStatus {
    Simple(String),
    Enum {
        Pending: Option<()>,
        Approved: Option<()>,
        #[allow(dead_code)]
        Rejected: Option<()>,
    },
}

impl PaymentListStatus {
    fn is_approved(&self) -> bool {
        matches!(
            self,
            PaymentListStatus::Simple(s) if s == "Approved"
        ) || matches!(
            self,
            PaymentListStatus::Enum {
                Approved: Some(_),
                ..
            }
        )
    }

    fn is_pending(&self) -> bool {
        matches!(
            self,
            PaymentListStatus::Simple(s) if s == "Pending"
        ) || matches!(
            self,
            PaymentListStatus::Enum {
                Pending: Some(_),
                ..
            }
        )
    }
}

/// Add a list_id to the pending payment lists table for the worker to process.
/// Uses ON CONFLICT DO NOTHING for idempotency.
pub async fn add_pending_list(pool: &PgPool, list_id: &str) -> Result<(), sqlx::Error> {
    tracing::info!("Adding list {} to payout worker queue", list_id);
    sqlx::query!(
        "INSERT INTO pending_payment_lists (list_id) VALUES ($1) ON CONFLICT DO NOTHING",
        list_id
    )
    .execute(pool)
    .await?;
    Ok(())
}

/// Mark a list as completed in the pending payment lists table.
async fn complete_pending_list(pool: &PgPool, list_id: &str) {
    if let Err(e) = sqlx::query!(
        "UPDATE pending_payment_lists SET completed_at = NOW() WHERE list_id = $1",
        list_id
    )
    .execute(pool)
    .await
    {
        crate::error_event!(
            crate::error_event::ErrorCode::BulkPayoutStateWriteFailed,
            list_id,
            error = %e
        );
    }
}

/// How long the same rows may stay `Processing` before the worker raises
/// `BulkPayoutStuckProcessing`. `on_payments_resolved` lands a few blocks after
/// `payout_batch`, so rows this old mean its receipt failed.
const STUCK_PROCESSING_AFTER: Duration = Duration::from_secs(30 * 60);

/// The `Processing` rows of one list, as last seen by the worker.
struct ProcessingRows {
    rows: Vec<usize>,
    /// When the worker first saw exactly these rows `Processing`.
    since: Instant,
    /// Whether the stuck event was already raised for these rows.
    reported: bool,
}

impl ProcessingRows {
    fn new(rows: Vec<usize>, since: Instant) -> Self {
        Self {
            rows,
            since,
            reported: false,
        }
    }
}

/// Tracks, per list, how long the same rows have been `Processing`.
/// In-memory: a restart only delays the alert.
#[derive(Default)]
struct ProcessingWatch {
    lists: HashMap<String, ProcessingRows>,
}

impl ProcessingWatch {
    /// Record the list's current `Processing` rows. Returns true exactly once
    /// when the same rows have stayed `Processing` for `stuck_after`.
    fn observe(
        &mut self,
        list_id: &str,
        rows: Vec<usize>,
        now: Instant,
        stuck_after: Duration,
    ) -> bool {
        if rows.is_empty() {
            self.lists.remove(list_id);
            return false;
        }

        let seen = self
            .lists
            .entry(list_id.to_owned())
            .or_insert_with(|| ProcessingRows::new(rows.clone(), now));
        // Different rows mean the payout moved on: start over.
        if seen.rows != rows {
            *seen = ProcessingRows::new(rows, now);
        }

        let stuck = now.duration_since(seen.since) >= stuck_after;
        if stuck && !seen.reported {
            seen.reported = true;
            return true;
        }
        false
    }
}

static PROCESSING_WATCH: LazyLock<Mutex<ProcessingWatch>> = LazyLock::new(Default::default);

/// Query the bulk payment contract for pending payment lists and process them
///
/// This function reads pending list IDs from the database, checks their on-chain
/// status, and calls payout_batch for approved lists. Lists are removed from the
/// database when completed, rejected, or not found on-chain.
///
/// Also drives the confidential bulk-payment state machine (per-DAO sub
/// activate → ping → submit) on the same tick.
///
/// Returns the number of batches processed.
pub async fn query_and_process_pending_lists(
    state: &Arc<AppState>,
) -> Result<usize, Box<dyn std::error::Error + Send + Sync>> {
    // Drive confidential bulk-payments alongside the public list payouts.
    super::confidential_processor::process_confidential_bulk_payments(state).await;

    // Get pending list IDs from the database
    let rows = sqlx::query!("SELECT list_id FROM pending_payment_lists WHERE completed_at IS NULL")
        .fetch_all(&state.db_pool)
        .await?;

    let list_ids: Vec<String> = rows.into_iter().map(|r| r.list_id).collect();

    if list_ids.is_empty() {
        return Ok(0);
    }

    tracing::info!(
        "Worker checking {} pending lists: {:?}",
        list_ids.len(),
        list_ids
    );

    let mut processed_count = 0;

    for list_id in &list_ids {
        // First check list status via view call before attempting payout
        tracing::info!("Checking status of list {}", list_id);

        let view_result = Contract(state.bulk_payment_contract_id.clone())
            .call_function(
                "view_list",
                serde_json::json!({
                    "list_id": list_id
                }),
            )
            .read_only::<PaymentListView>()
            .fetch_from(&state.network)
            .await;

        match view_result {
            Ok(response) => {
                let list = response.data;
                let stuck = PROCESSING_WATCH
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .observe(
                        list_id,
                        list.processing_rows(),
                        Instant::now(),
                        STUCK_PROCESSING_AFTER,
                    );
                if stuck {
                    crate::error_event!(
                        crate::error_event::ErrorCode::BulkPayoutStuckProcessing,
                        list_id,
                        error = "payment rows unchanged in Processing for 30+ min"
                    );
                }
                if list.status.is_pending() {
                    tracing::debug!("List {} is still pending approval, skipping", list_id);
                    continue;
                }
                if !list.status.is_approved() {
                    // List is rejected or in an unknown state — remove from queue
                    tracing::info!(
                        "List {} is not approved (rejected or unknown status), removing from queue",
                        list_id
                    );
                    complete_pending_list(&state.db_pool, list_id).await;
                    continue;
                }
                if !list.has_pending_payments() {
                    if list.has_processing_payments() {
                        // Payments are resolved by a callback on
                        // the contract; keep the list queued until they settle.
                        tracing::debug!(
                            "List {} has payments awaiting resolution, keeping in queue",
                            list_id
                        );
                        continue;
                    }
                    let failed = list.failed_payments_count();
                    if failed > 0 {
                        // These payments failed or were refunded: nothing was delivered.
                        // They stay `Failed` on-chain until an operator runs
                        // `retry_failed_payments` and re-queues the list (see
                        // docs/RUNBOOKS.md). Not retried automatically: a permanent
                        // cause (bad address, unregistered receiver) would loop.
                        // Separate from `BulkPayoutFailed` (the call itself failing)
                        // so the paging rule for that one is not tripped by refunds.
                        crate::error_event!(
                            crate::error_event::ErrorCode::BulkPayoutRowsFailed,
                            list_id,
                            error = %format!("{failed} payment(s) failed and were not delivered")
                        );
                    }
                    tracing::info!(
                        "List {} has no pending payments, removing from queue",
                        list_id
                    );
                    complete_pending_list(&state.db_pool, list_id).await;
                    continue;
                }
            }
            Err(e) => {
                let err_str = e.to_string();
                if err_str.contains("not found") {
                    tracing::info!("List {} not found on-chain, removing from queue", list_id);
                    complete_pending_list(&state.db_pool, list_id).await;
                } else {
                    tracing::error!("Failed to view list {}: {}", list_id, err_str);
                }
                continue;
            }
        }

        // List is approved — proceed with payout
        tracing::info!("Processing payout batch for approved list {}", list_id);

        let call_result = Contract(state.bulk_payment_contract_id.clone())
            .call_function(
                "payout_batch",
                serde_json::json!({
                    "list_id": list_id
                }),
            )
            .transaction()
            .gas(PAYOUT_BATCH_GAS)
            .with_signer(state.signer_id.clone(), state.signer.clone())
            .send_to(&state.network)
            .await;

        match call_result {
            Ok(_) => {
                processed_count += 1;
                tracing::info!("Successfully processed batch for list {}", list_id);
            }
            Err(e) => {
                let err_str = e.to_string();
                // Retried every tick with no give-up; sustained failures page
                // via a Sentry frequency rule on this code.
                crate::error_event!(
                    crate::error_event::ErrorCode::BulkPayoutFailed,
                    list_id,
                    error = %err_str
                );

                // Remove list from tracking if it's not found or completed
                if err_str.contains("not found") || err_str.contains("No pending payments") {
                    tracing::info!("Removing list {} from worker queue", list_id);
                    complete_pending_list(&state.db_pool, list_id).await;
                }
            }
        }
    }

    Ok(processed_count)
}

#[cfg(test)]
mod tests {
    use super::*;

    const AFTER: Duration = Duration::from_secs(60);

    #[test]
    fn stuck_processing_fires_once_for_rows_that_never_change() {
        let mut watch = ProcessingWatch::default();
        let t0 = Instant::now();
        assert!(!watch.observe("l", vec![1, 2], t0, AFTER));
        assert!(!watch.observe("l", vec![1, 2], t0 + AFTER / 2, AFTER));
        assert!(watch.observe("l", vec![1, 2], t0 + AFTER, AFTER));
        assert!(
            !watch.observe("l", vec![1, 2], t0 + AFTER * 5, AFTER),
            "raised once per stuck set"
        );
    }

    #[test]
    fn new_processing_rows_restart_the_clock() {
        // A long payout keeps some rows Processing, but never the same ones.
        let mut watch = ProcessingWatch::default();
        let t0 = Instant::now();
        assert!(!watch.observe("l", vec![0], t0, AFTER));
        assert!(!watch.observe("l", vec![1], t0 + AFTER, AFTER));
        assert!(!watch.observe("l", vec![], t0 + AFTER * 2, AFTER));
        assert!(!watch.observe("l", vec![2], t0 + AFTER * 3, AFTER));
        assert!(watch.observe("l", vec![2], t0 + AFTER * 4, AFTER));
    }
}
