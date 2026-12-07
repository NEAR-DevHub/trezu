-- Which v1.signer EdDSA domain a treasury's registered MPC key belongs to.
-- NULL means the legacy domain (1). Confidential treasuries created after the
-- MPC key rotation store 5. Existing rows are left NULL so they keep signing
-- with the key already registered on intents.near.
ALTER TABLE monitored_accounts
ADD COLUMN IF NOT EXISTS mpc_eddsa_domain_id INTEGER,
ADD COLUMN IF NOT EXISTS bulk_mpc_eddsa_domain_id INTEGER;

COMMENT ON COLUMN monitored_accounts.mpc_eddsa_domain_id IS
    'v1.signer EdDSA domain for this treasury MPC key. NULL = legacy domain 1.';

COMMENT ON COLUMN monitored_accounts.bulk_mpc_eddsa_domain_id IS
    'v1.signer EdDSA domain the bulk-payment subaccount registered. NULL = legacy domain 1.';
