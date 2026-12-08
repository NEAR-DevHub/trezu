-- Which signed-in user requested a treasury's creation through Trezu. Drives the
-- per-user daily creation limit. Rows created before this column existed stay
-- NULL (not backfilled).
ALTER TABLE monitored_accounts
ADD COLUMN IF NOT EXISTS creator_account_id TEXT;

CREATE INDEX IF NOT EXISTS idx_monitored_accounts_creator_created
    ON monitored_accounts (creator_account_id, created_by_trezu_at)
    WHERE creator_account_id IS NOT NULL;

COMMENT ON COLUMN monitored_accounts.creator_account_id IS
    'Account that requested this treasury''s creation via Trezu. NULL = unknown (pre-existing or registered without a creator).';
