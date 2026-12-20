-- Automatic sponsor abuse prevention.
--
-- relay_operations.client_ip: the address a relay request came from, so a
-- treasury that drains the sponsor can have every address it used blocked.
--
-- sponsor_blocks: who the sponsor no longer pays for. Each row blocks exactly
-- one of a treasury, an account (relay actor or treasury creator) or a
-- network. The relay guard writes rows when a treasury goes over its spend
-- limit (created_by NULL); operators add and lift rows on the status
-- manager's Sponsor Blocks tab (created_by / lifted_by: the admin user).
-- A row is active while lifted_at is NULL and expires_at is NULL or in the
-- future.
ALTER TABLE relay_operations ADD COLUMN client_ip INET;

CREATE INDEX idx_relay_operations_actor_recent
    ON relay_operations (actor_account_id, created_at DESC);

CREATE TABLE sponsor_blocks (
    id BIGSERIAL PRIMARY KEY,
    treasury_id TEXT,
    account_id TEXT,
    network CIDR,
    reason TEXT NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    created_by TEXT,
    expires_at TIMESTAMPTZ,
    lifted_at TIMESTAMPTZ,
    lifted_by TEXT,
    CHECK (num_nonnulls(treasury_id, account_id, network) = 1)
);

CREATE INDEX idx_sponsor_blocks_treasury
    ON sponsor_blocks (treasury_id) WHERE treasury_id IS NOT NULL AND lifted_at IS NULL;
CREATE INDEX idx_sponsor_blocks_account
    ON sponsor_blocks (account_id) WHERE account_id IS NOT NULL AND lifted_at IS NULL;
