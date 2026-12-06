use axum::{
    Json,
    extract::{Query, State},
    http::StatusCode,
};
use serde::Deserialize;
use std::sync::Arc;

use crate::{
    AppState,
    handlers::proposals::scraper::{
        BatchPaymentResponse, UNKNOWN_BULK_CONTRACT, fetch_batch_payment_list,
        is_known_bulk_contract,
    },
    utils::cache::{CacheKey, CacheTier},
};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BatchPaymentQuery {
    pub batch_id: String,
    /// Bulk-payment contract holding the list: the one the proposal called.
    /// Defaults to the configured contract; unknown contracts are refused.
    pub contract_id: Option<near_api::AccountId>,
}

#[tracing::instrument(level = "info", skip_all, fields(batch_id = %params.batch_id))]
pub async fn get_batch_payment(
    State(state): State<Arc<AppState>>,
    Query(params): Query<BatchPaymentQuery>,
) -> Result<Json<BatchPaymentResponse>, (StatusCode, String)> {
    let batch_id = params.batch_id.clone();
    let contract_id = params
        .contract_id
        .unwrap_or_else(|| state.bulk_payment_contract_id.clone());
    if !is_known_bulk_contract(contract_id.as_str()) {
        return Err((StatusCode::BAD_REQUEST, UNKNOWN_BULK_CONTRACT.to_string()));
    }
    let cache_key = CacheKey::new("batch-payment")
        .with(&contract_id)
        .with(&batch_id)
        .build();

    let result = state
        .cache
        .clone()
        .cached_contract_call(CacheTier::ShortTerm, cache_key, async move {
            fetch_batch_payment_list(&state.network, &batch_id, &contract_id).await
        })
        .await?;

    Ok(Json(result))
}
