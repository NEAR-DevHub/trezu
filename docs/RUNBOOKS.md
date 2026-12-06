# Alerting Runbooks

How error events flow: code emits `tracing::error!` (backend) or `Sentry.captureException` (frontend) with two tags — `error_code` (stable, one Sentry issue per code) and `alert_priority` (`p0`/`p1`/`p2`). **All Telegram routing happens in Sentry alert rules via the Telegram connector** — the application sends no alert-Telegram itself (the few legacy direct sends — sponsor low balance, sweeper give-up, status-monitor incidents — predate this system and remain).

Environments: rules below apply to `environment:production` only. Staging events stay in Sentry.

## Alert rules (configure once in Sentry UI)

| # | Condition | Action | Rationale |
|---|---|---|---|
| 1 | `alert_priority:p0` — any event | Telegram, immediately | funds-affecting; needs a human now |
| 2 | `alert_priority:p1` — any event | Telegram, immediately | user-blocking; loosen to once-per-hour-per-issue if noisy after tuning |
| 3 | `error_code:PROPOSAL_EXECUTION_FAILED` ≥ 3 events / 1 h | Telegram | single failures are usually user-caused (insufficient DAO balance = Info) |
| 4 | `error_code:BULK_PAYOUT_FAILED` ≥ 5 events / 30 min | Telegram | one failed attempt retries in 5 s; a stream means the batch is stuck |
| 5 | everything else | Sentry only | untagged errors and job failures are triaged from the Sentry inbox |

## Error-code runbooks

### p0

| Code | Meaning | Response |
|---|---|---|
| `CONF_INTENT_SUBMIT_FAILED` | Vote approved on-chain but 1Click did not accept the signed intent. A validation 4xx marks the row `failed` (final for that signature). 429, 503 and a refused connection leave it `submit_state = 'due'` and the per-DAO 1Click poll re-posts it from the on-chain signature with backoff (30 s doubling to 5 m). A timeout, 408 or other 5xx leaves it `'unknown'`: the poll asks 1Click for the deposit address before re-posting | Check the `confidential_intents` row: `submit_state`, `submit_attempts`, `submit_last_error`, `submit_next_attempt_at` say where it is; `submit_result` has the final 1Click error. If 1Click is down: check `near-intents` incident in the status system; the poll keeps retrying until the intent deadline. |
| `CONF_INTENT_SIG_PARSE_FAILED` | MPC signature present in vote outcome but unparseable — signer format drift; intent stuck `pending` | This broke silently once before (2026-07 borsh change). Diff the vote outcome's signature blob against `extract_mpc_signature` expectations (`relay/confidential.rs`); code fix required, then re-drive the intent. |
| `CONF_INTENT_MARK_FAILED_LOST` | Submit failed AND the `failed`-status write was lost; row looks `pending` forever | Manually set the row's status/`submit_result`, then treat as `CONF_INTENT_SUBMIT_FAILED`. |
| `FLEET_STALLED` | Liveness monitor: most job queues stale or DB unreachable; process self-restarts | Usually recovers on restart. If it repeats: check Postgres health/connection count, then Render service events. |
| `DB_UNAVAILABLE` (via `/api/health` 503 + Oh Dear) | App database down | Render database dashboard; check connection exhaustion (`DATABASE_MAX_CONNECTIONS`). |
| HTTP 5xx (no `error_code`; tags `http_method`, `http_route`, `http_status`) | An API request answered 5xx: the system is not working for a user, and without a page an outage can go unnoticed. Reported by the `report_server_errors` middleware, one Sentry issue per method + route + status. A coded failure on the same request also sends its own event | The title carries the error body. If `upstream_host`/`upstream_status` are set, an outbound call failed during the request: `upstream.response_body`, `upstream.response_headers` and `upstream.call_path` show what it returned and where in our code it was made. Otherwise follow the breadcrumbs and span fields (`dao_id`, `account_id`, ...). |
| `GOLDSKY_SINK_CONNECT_FAILED` | Goldsky sink DB unreachable at boot — app starts anyway with the enrichment worker disabled, and the `goldsky.database` status probe reports Skipped (pool is `None`), so nothing else will page | Check the sink DB / `GOLDSKY_DATABASE_URL`, then redeploy/restart to reconnect. Until then ingestion enrichment is silently off. |

### p1

| Code | Meaning | Response |
|---|---|---|
| `RELAY_SUBMIT_FAILED` | Sponsor-signed submission 5xx — proposal creation/votes blocked | Check sponsor account balance (low-balance alert may have fired) and NEAR RPC incident status. Every affected user action failed visibly. |
| `BULK_PAYOUT_ROWS_FAILED` | A public bulk-payment list finished its payout run but some rows are `Failed`: the `intents.near` withdrawal / token transfer / native transfer did not deliver (refunded, unregistered receiver, missing account). The funds stayed in the bulk-payment contract; the list was removed from the worker queue, so nothing retries it. Fires once per list | Read the list with `view_list` (rows with status `Failed`) and the contract logs of the `on_payments_resolved` receipt for the reason. Fix the cause (register the receiver, create the account, correct the address). Then call `retry_failed_payments(list_id)` on the contract, and re-queue the list: `UPDATE pending_payment_lists SET completed_at = NULL WHERE list_id = '<id>'`. A row that fails for a permanent reason will fail again and re-fire this code. |
| `CONF_INTENT_EXPIRED_UNSUBMITTED` | A confidential intent executed on chain but its NEP-413 deadline passed before anything handed the signature to 1Click; row marked `failed`, no funds moved. Fires only after a targeted 1Click history lookup for the intent's deposit address came back empty (a lost submit answer whose row 1Click does have is reconciled as `submitted` instead, `submit_result.recoveredFromHistory`). A row with no deposit address at all is never retired: it stays `submit_state = 'unknown'` with `submit_last_error` saying so | Should not happen once the per-DAO poll resubmits from chain. If it fires: find why the poll did not run for that DAO (`bronze_confidential_history_cursors.next_poll_at`, scheduler health), and confirm 1Click history has nothing for the intent's `deposit_address` before telling the user to recreate the request. A `bulk_auth` row is a bulk-payment activation: it has no deposit address and is retired directly; the user restarts activation from the UI. |
| `CONF_INTENT_EXECUTION_UNSTAMPED` | The `confidential-intent-watch` sweep (every 10 min) found the intent's proposal `approved` in `dao_proposals` for at least 20 min while the row has no `proposal_execution_transaction_hash`, so neither the relay nor the per-DAO poll will ever submit it; the user sees the swap hang. Cause so far: the Goldsky detector skipped the `v1.signer` sign receipt (sink rows of one block land out of order) on a vote cast outside Trezu's relay. Raised on every sweep until the row moves | Find the approving transaction (NearBlocks: the DAO's `act_proposal` for `proposal_id`), then stamp the row: `UPDATE confidential_intents SET proposal_executed_at = <block time>, proposal_execution_block_height = <block>, proposal_execution_transaction_hash = <tx>, submit_state = 'due', submit_next_attempt_at = NOW() WHERE dao_id = … AND payload_hash = … AND submit_state = 'idle' AND submit_result IS NULL`. The next poll submits from chain. If `deadline_passed` is true the intent cannot be submitted any more: mark it `failed` and tell the user to recreate the request. |
| `CONF_INTENT_SUBMIT_STALLED` | Execution is stamped on the row but it is still `pending` 20 min later, inside its deadline. The poll should have submitted it from chain within ~2 min; `submit_state`, `submit_attempts`, `submit_last_error`, `submit_next_attempt_at` in the event say where it is. Raised on every sweep until the row moves | `submit_attempts = 0`: the poll is not visiting the DAO — check `bronze_confidential_history_cursors.next_poll_at`, the `confidential-history-ingest` queue and whether the DAO is still flagged confidential. Attempts with errors: treat as `CONF_INTENT_SUBMIT_FAILED` (1Click incident, back-off running). `in_flight` with an old lease: a submit hung; the next poll reclaims it. |
| `BULK_CONF_STALLED` | A confidential bulk payment's header intent reached 1Click (the DAO → sub-account transfer settled) but its `confidential_bulk_payments` row is still not `completed` 20 min later, inside the deadline, so the recipients are not being paid. `bulk_status` in the event says where it stopped: `pending` means nothing armed the row (the bulk worker links it from the submitted header every 5 s, so this now means the worker is down); `activating`/`signing` with a `last_error` means the sub-account calls (`activate`/`ping`/`retry_failed`) keep failing, usually RPC; `sign_retry_count` at the cap means `v1.signer` keeps rejecting the tail of the batch. Repeats hourly per bulk row | `pending`: check the `bulk-payment-payout` queue is running. Signing errors: read `get_activation(proposal_id)` on the sub-account; `SignFailed` entries past the retry cap can be reset with `retry_failed` by hand and the row's `sign_retry_count` lowered. If the header's deadline has passed the recipients can no longer be paid from these intents: mark the row `failed` and have the DAO re-send the batch (the funds sit in the sub-account's 1Click balance). |
| `EXCHANGE_TERMINAL_FAILED` / `PAYMENT_TERMINAL_FAILED` | A 1Click exchange / cross-chain payment ended FAILED / REFUNDED / INCOMPLETE_DEPOSIT | Look up the proposal (`dao`/`proposal_id` in event context). REFUNDED: funds returned, inform user if they ask. INCOMPLETE_DEPOSIT: sent amount below quote — usually user error, but a pattern means a quoting bug. |
| `VERIFICATION_GATE_FAILED` | DAO's ledger failed on-chain verification — its chart is unavailable/stale | Per-DAO. Check drift values in the event; known causes catalogued 2026-08 (system-refund phantom inflows, sponsor deposit under-booking, dust tolerance). Gate retries after 6 h cool-off or on ledger rebuild. |
| `TREASURY_CREATE_GAVE_UP` | Creation sweeper exhausted retries; user's treasury half-created | `incomplete_treasury_creations` row has the last error. Fix cause, reset the row to `pending` to re-drive, or contact the user. |
| `CONFIG_INVALID_CORS_ORIGIN` | An allowed origin failed to parse at boot — that frontend origin is blocked | Fix `CORS_ALLOWED_ORIGINS` and redeploy. |
| `FE_WALLET_SIGN_FAILED` | Wallet returned a non-rejection error during signing (e.g. the Meteor parse-error class) | Check wallet-type tag for a pattern; usually a wallet-side regression after a protocol change. |
| `JOB_STALE` (p2, but systemic patterns matter) | One queue not progressing | Board (`/` behind admin auth) → queue → last error. One stale queue is p2; many at once escalates to `FLEET_STALLED`. |

### p2 (Sentry inbox, no page)

`PROPOSAL_EXECUTION_FAILED`, `BULK_PAYOUT_FAILED`, `BULK_PAYOUT_STATE_WRITE_FAILED`, `DEPOSIT_ADDRESS_FAILED`, `RELAY_SPEND_RECORD_FAILED`, `VERIFICATION_HEAD_DRIFT`, `ALERT_TELEGRAM_SEND_FAILED`, `FE_API_FAILED`, `FE_QUERY_FAILED`, `FE_MUTATION_FAILED`, `FE_WALLET_AUTH_FAILED` — review during triage; frequency rules 3–4 above page on the two that can stall money.

`ALERT_TELEGRAM_SEND_FAILED` is deliberately Sentry-only: every legacy direct send accompanies an incident that already pages through its own coded event, so a failed send must not page the same incident twice. During triage, check bot token validity and chat ids — Sentry routing is unaffected (this event arriving proves it).

## Staging failure-injection drill

Run on staging after alert rules are configured; each step must produce exactly the listed alert and nothing else.

1. **1Click outage**: point `CONFIDENTIAL_API_URL` at an unroutable host, approve a test confidential transfer → `CONF_INTENT_SUBMIT_FAILED` (p0 → Telegram) within the request timeout (30 s).
2. **Relay outage**: set an invalid `SIGNER_KEY`, create a proposal → `RELAY_SUBMIT_FAILED` (p1 → Telegram), user sees the error toast.
3. **Failed exchange**: seed a quote proposal with a deposit address 1Click reports as `INCOMPLETE_DEPOSIT` → `EXCHANGE_TERMINAL_FAILED` (p1 → Telegram) on the next `public-quote-status-refresh` tick (≤2 min).
4. **Verification failure**: corrupt one test DAO's ledger head balance → `VERIFICATION_GATE_FAILED` (p1 → Telegram) on next projection.
5. **Fleet stall**: pause the staging Postgres for >15 min → `JOB_STALE` events, then `FLEET_STALLED` (p0) and process self-restart.
6. **Scrub check**: `tracing::error!` a fake JWT on a test endpoint → the Sentry event must show `[REDACTED]`.
7. **Grouping check**: trigger step 3 for two different DAOs → both events land in **one** Sentry issue (`EXCHANGE_TERMINAL_FAILED`), DAOs distinguishable via tags.

## Noise tuning (first two weeks)

Weekly: Sentry → Issues → group by `error_code`, sort by volume. Any code paging without a resulting action gets a threshold or a demotion to p2 (edit the emitting site's `tags.alert_priority`). Any Info-class event found in Telegram is a bug — fix the emitting site, not the rule.
