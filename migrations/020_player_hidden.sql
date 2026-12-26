-- migrations/020_player_hidden.sql
-- Player self-service discovery visibility.
--
-- Adds `players.hidden`, mirroring the registration contract's
-- `PlayerHidden(player_id)` flag. The indexer sets it from the
-- `profile_visibility_changed(player_id, visible)` event (`hidden = NOT visible`)
-- and clears it when the player is deregistered. The reconciler diffs it
-- against `registration.is_player_hidden`.
--
-- `hidden` is independent of `deactivated` (admin-owned): the discovery API
-- excludes a player when either is TRUE.
--
-- Idempotent (IF NOT EXISTS) and safe to re-run.

ALTER TABLE players ADD COLUMN IF NOT EXISTS hidden BOOLEAN NOT NULL DEFAULT FALSE;

COMMENT ON COLUMN players.hidden IS
  'Mirrors registration PlayerHidden flag (player-controlled discovery opt-out).';
