-- Refresh-token families and revocable access-token sessions (#1978).
--
-- Each `sessions` row is one login; its refresh tokens form a rotation
-- family in `session_refresh_tokens`. Presenting an already-rotated token
-- revokes the whole family (reuse detection). Access tokens carry the
-- session id as `sid`, so revoking a session also rejects its access tokens.
--
-- This runs alongside the SEP-10 refresh tokens in `refresh_tokens`
-- (014_sep10_sessions.sql); the family table has its own name so the two
-- schemas never collide. `revoked_tokens` already exists (009).

CREATE TABLE IF NOT EXISTS sessions (
    id              TEXT        PRIMARY KEY,
    account         TEXT        NOT NULL,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    revoked_at      TIMESTAMPTZ,
    revoked_reason  TEXT
);

CREATE INDEX IF NOT EXISTS sessions_account_revoked_at_idx
    ON sessions (account, revoked_at);

CREATE TABLE IF NOT EXISTS session_refresh_tokens (
    id              TEXT        PRIMARY KEY,
    session_id      TEXT        NOT NULL REFERENCES sessions (id) ON DELETE CASCADE,
    role            TEXT        NOT NULL,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    revoked_at      TIMESTAMPTZ,
    rotated_at      TIMESTAMPTZ,
    replaced_by     TEXT
);

CREATE INDEX IF NOT EXISTS session_refresh_tokens_session_revoked_at_idx
    ON session_refresh_tokens (session_id, revoked_at);
