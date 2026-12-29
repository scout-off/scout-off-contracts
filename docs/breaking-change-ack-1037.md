# Breaking-Change Acknowledgment — issue #1037

**Issue:** scout-off/scout-off-contracts#1037
**Script:** `scripts/check-storage-layout-compat.sh <base> HEAD --acknowledge-breaking-change`

## What changed

Replaced unbounded per-key `Vec` indexes with a shared bounded, paginated
sharded index (`sharded_index` in `scoutchain-shared-types`, fixed 64-entry
shard cap, `ShardedIndexMeta` + `ShardedIndexPos`).

- `registration`: `DataKey::PlayersByLevelRegion(level, region)` and
  `DataKey::PlayersByLevel(level)` were replaced by
  `PlayersByLevelRegionMeta`/`PlayersByLevelRegionShard`/`PlayersByLevelRegionPos`
  and `PlayersByLevelMeta`/`PlayersByLevelShard`/`PlayersByLevelPos`.
- `scout_access`: `DataKey::ScoutContacts(scout)`, `DataKey::PlayerContacts(player_id)`
  and `DataKey::ScoutTrialOffers(scout)` were replaced by `*Meta`, `*Shard` and
  `*Pos` variants for each index.
- `verification`: `DataKey::ValidatorMilestones(wallet)` was replaced by
  `ValidatorMilestonesMeta`/`ValidatorMilestonesShard`/`ValidatorMilestonesPos`.
- `shared-types`: adds `ShardedIndexMeta` and `ShardedIndexPos` contracttypes.
- `Cargo.toml` workspace version and contract `version()` bumped to `3.0.0`.

## Migration

Old flat-Vec index keys are not readable by the new code. Export state through
the old contracts' public getters (`get_player`,
`get_scout_contacts`, `get_trial_count`/`get_trial_offer`,
`get_validator_milestones`, etc.) and replay it onto the new contract set with
`scripts/replay-state.sh` (orchestrated by `scripts/migrate-contract.sh`).
The replay uses `admin_seed_player`, `admin_seed_contact`,
`admin_seed_trial_offer`, `admin_seed_milestone` and the normal entrypoints,
which rebuild all sharded indexes (`*Meta`, bounded `*Shard`s, `*Pos` entries)
from the exported records. See `docs/MIGRATION_GAPS.md` row 15 for the
index-rechunking step. Re-run with `--acknowledge-breaking-change` only after
the replay rehearsal has passed.
