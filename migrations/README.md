# ScoutChain — Database Migrations

This directory contains the PostgreSQL schema migrations for the ScoutChain
backend event indexer. Each migration is a numbered SQL file that is applied
in ascending order to bring the database schema up to date.

## Migration ownership

**SQL migrations are the canonical source of truth for the database schema.**

The project uses two schema representations:

| Representation | Location | Authority |
|----------------|----------|-----------|
| SQL migrations | `migrations/*.sql` | **Canonical** — applied by the backend on startup or by a DBA |
| Prisma schema | `prisma/schema.prisma` | **Derived** — must be kept in sync with the SQL migrations |

When the two representations diverge, the SQL migration wins. If you add or
change a table, write the SQL migration first, then update `prisma/schema.prisma`
to match. Never apply a `prisma migrate` command against a production database
without a corresponding SQL migration in this directory.

## Prisma mapping convention

Prisma model names use PascalCase; the corresponding SQL table names use
snake_case. Every Prisma model must declare a `@@map` annotation that names
the SQL table:

```prisma
model RevokedToken {
  jti       String   @id @db.VarChar(128)
  createdAt DateTime @default(now()) @map("created_at") @db.Timestamptz

  @@map("revoked_tokens")
}
```

This ensures that Prisma-generated queries target the correct table name
regardless of the Prisma model name.

Column names follow the same rule: keep camelCase field names in Prisma and map
each to its snake_case column with `@map` (e.g. `createdAt ... @map("created_at")`),
and carry over the SQL types with `@db.*` (`@db.VarChar(n)`, `@db.SmallInt`,
`@db.Timestamptz(6)`; `BIGINT` is `BigInt`, `TEXT[]` is `String[]`).

### Adding a column

1. Write the SQL migration first (next `NNN_*.sql`, idempotent).
2. Add the matching field to the model in `prisma/schema.prisma` with the
   `@map` / `@db.*` attributes above.
3. Run `scripts/check-prisma-drift.sh` against an empty Postgres database
   (`DATABASE_URL=...`). It applies `migrations/*.sql` in order and runs
   `prisma migrate diff` against the schema, failing on any difference for a
   modeled table. CI runs it as the `prisma-drift` job.

## Running migrations

Use the runner instead of manual `psql -f` commands:

```bash
DATABASE_URL=postgres://... ./scripts/migrate-db.sh
```

It creates `schema_migrations(version, checksum, applied_at)`, applies each
pending `NNN_*.sql` in order inside a transaction, and fails if an already
applied file's checksum changed. The backend CI job uses it (via
`scripts/test-migrate-db.sh`, which also checks idempotency) instead of
`prisma db push`.

## Naming and numbering convention

Files must be named `NNN_description.sql` where `NNN` is a zero-padded
three-digit integer incremented by one for each new migration. Numbers must be
unique and contiguous; `scripts/check-migration-numbering.sh` enforces this in
CI. Never reuse or skip a number, and never rename a migration after it has
been applied to any environment (local, testnet, or mainnet).

> **Renumbering note (October 2026).** Four migrations were merged with
> numbers that were already taken (two `004_*` and four `008_*` files). The
> earliest file at each number kept it; the later ones were moved to the end
> in the order they landed: `004_revoked_tokens` → `009`, `008_deactivated_scout`
> → `010`, `008_admins` → `011`, `008_dispute_rounds` → `012`. All four are
> idempotent, so a database that already applied them under the old names can
> safely run the new files.

## Idempotency requirement

Every migration must be safe to re-run against an already-migrated database.
Use `IF NOT EXISTS` guards for `CREATE TABLE`, `CREATE INDEX`, `CREATE FUNCTION`,
and `CREATE TYPE`, `ADD COLUMN IF NOT EXISTS` for new columns,
`DROP CONSTRAINT IF EXISTS` before re-adding a constraint, and
`ON CONFLICT DO NOTHING` for seed `INSERT` statements.

```sql
CREATE TABLE IF NOT EXISTS my_table (
    id   SERIAL PRIMARY KEY,
    name TEXT   NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_my_table_name ON my_table (name);
```

## Applying migrations

**Run every file in numeric order.** Skipping one leaves tables, columns or
indexes missing and causes silent indexer errors at runtime.

```bash
for f in migrations/[0-9][0-9][0-9]_*.sql; do psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -f "$f"; done
```

Prefer `scripts/migrate-db.sh` (see [Running migrations](#running-migrations)):
it globs `migrations/[0-9][0-9][0-9]_*.sql` in lexical (= numeric) order,
skips versions already recorded in `schema_migrations`, and wraps each pending
file in its own `BEGIN;` / `COMMIT;`, so a file should not open its own
transaction (only `008` currently does; see #2048).

The backend service applies all migrations automatically on startup in the
same order. See [docs/DEPLOYMENT.md](../docs/DEPLOYMENT.md) for the full
deployment guide.

## Current migrations

| File | What it creates / modifies |
|------|---------------------------|
| `001_initial_schema.sql` | Fourteen base tables: `players`, `player_level_history`, `scouts`, `validators`, `validator_history`, `milestones`, `milestone_disputes`, `scout_subscriptions`, `fee_config_history`, `contact_records`, `trial_offers`, `fee_withdrawals`, `admin_transfers`, `indexer_cursor` |
| `002_cursor_upsert_helper.sql` | `advance_indexer_cursor(p_ledger BIGINT)` helper function |
| `003_diagnostic_events.sql` | `diagnostic_events` table for observability events (level advancement skipped, progress contract not wired, cross-contract call failures) |
| `004_scout_subscriptions_auto_renew.sql` | `auto_renew` column on `scout_subscriptions` |
| `005_evidence_access_grants.sql` | `evidence_access_grants` table (off-chain mirror of `scout_access.EvidenceAccessGrant`) |
| `006_dispute_jury.sql` | Jury-escalation columns on `milestone_disputes`; `dispute_votes` table |
| `007_milestone_flags.sql` | `milestone_flags` and `revocation_records` tables |
| `008_align_player_column_limits.sql` | Widens `players.region` / `players.nationality` to `VARCHAR(64)` to match on-chain limits (#1471). Own `BEGIN/COMMIT`; re-runnable (type change is a no-op the second time) |
| `009_revoked_tokens.sql` | `revoked_tokens` table (JWT `jti` deny-list) and `idx_revoked_tokens_created_at` (#1594). Idempotent (`IF NOT EXISTS`); no own transaction |
| `010_deactivated_scout.sql` | `deactivated BOOLEAN` column on `scouts` (#1594). Idempotent; no own transaction |
| `011_admins.sql` | `admins` table (#1594). Idempotent; no own transaction |
| `012_dispute_rounds.sql` | `round` / `resolved_at_unix` on `milestone_disputes`, `round` on `dispute_votes`, per-round unique constraints and `idx_milestone_disputes_round` (#1594). Idempotent (`DROP CONSTRAINT IF EXISTS` before re-adding); no own transaction |
| `013_scout_deregistration.sql` | Scout GDPR erasure (#1641, PR #1749): only sets a `COMMENT ON TABLE scouts`; documents that the indexer deletes the `scouts` row on `scout_deregistered`. Idempotent; no own transaction |
| `014_sep10_sessions.sql` | SEP-10 auth (PR #1750): `sep10_challenges` and `refresh_tokens` tables plus their `expires_at` indexes. Idempotent; no own transaction |
| `015_revoked_tokens_expires_at.sql` | `expires_at TIMESTAMPTZ` column on `revoked_tokens` and `idx_revoked_tokens_expires_at` (#1932, PR #1968). Idempotent; no own transaction |
| `016_cleanup_jobs.sql` | Indexes for the auth cleanup job: `idx_sep10_challenges_expires_at_consumed_at`, `idx_refresh_tokens_expires_at_revoked_at` (#1932, PR #1968). Header documents the cleanup policy. Idempotent; no own transaction |
| `017_player_discovery_pagination_index.sql` | `idx_players_level_player_id` on `players (level DESC, player_id ASC)` for keyset pagination in the discovery API (commit `bef7d5c`). Idempotent; no own transaction |
| `018_session_management.sql` | Refresh-token families (#1978): `sessions` and `session_refresh_tokens` tables with `(account, revoked_at)` / `(session_id, revoked_at)` indexes. Idempotent; no own transaction |
| `019_evidence_key_wrapping.sql` | `evidence_data_keys` (AES-256-GCM encrypted per-milestone data keys) and append-only `evidence_key_releases` audit log with player/requester indexes (commit `bef7d5c`). Idempotent; no own transaction |
| `020_player_hidden.sql` | `players.hidden` (player-controlled discovery opt-out, mirrors registration `PlayerHidden`). Idempotent; no own transaction |

## Related documentation

- [docs/DEPLOYMENT.md](../docs/DEPLOYMENT.md) — full deployment guide including the migration step
- [docs/AUTH_SESSIONS.md](../docs/AUTH_SESSIONS.md) — session lifecycle and auth endpoint semantics
- `npm run check:auth-schema` — compare the live auth tables and foreign key with the session model
- [README.md — Database Schema](../README.md#database-schema) — table-level overview
