-- API endpoint pause/control table.
-- Admins can pause any route (pattern + optional method) from the admin panel.
-- The backend loads this into an in-memory snapshot every 5 seconds.

CREATE TABLE api_route_controls (
    id           SERIAL PRIMARY KEY,
    route_pattern TEXT NOT NULL,          -- Axum route pattern, e.g. "/api/treasury/whitelist-request" or "*"
    method       TEXT,                    -- HTTP method (GET/POST/…) or NULL for all methods
    is_paused    BOOLEAN NOT NULL DEFAULT true,
    reason       TEXT NOT NULL DEFAULT '',
    paused_until TIMESTAMPTZ,             -- auto-resume at this time; NULL = indefinite
    updated_by   TEXT NOT NULL,
    updated_at   TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    created_at   TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE UNIQUE INDEX idx_api_route_controls_unique
    ON api_route_controls (route_pattern, COALESCE(method, ''));

-- Audit trail for all pause/resume actions.
CREATE TABLE api_route_controls_audit (
    id            BIGSERIAL PRIMARY KEY,
    route_pattern TEXT NOT NULL,
    method        TEXT,
    action        TEXT NOT NULL CHECK (action IN ('paused', 'resumed')),
    changed_by    TEXT NOT NULL,
    reason        TEXT NOT NULL DEFAULT '',
    created_at    TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE INDEX idx_api_route_controls_audit_created_at
    ON api_route_controls_audit (created_at DESC);
