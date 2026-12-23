Breaking-Change Acknowledgment — PR #2183 (issue #1037)

**PR:** scout-off/scout-off-contracts#2183
**Issue:** scout-off/scout-off-contracts#1037
**Script:** `scripts/check-storage-layout-compat.sh <base> HEAD --acknowledge-breaking-change`

This PR implements the breaking storage-layout change tracked in issue
#1037: unbounded per-key `Vec` indexes are replaced with the shared bounded,
paginated sharded index (`sharded_index` in `scoutchain-shared-types`, fixed
64-entry shard cap, `ShardedIndexMeta` + `ShardedIndexPos`).

| Contract | Removed storage keys | Replacement storage keys |
|----------|----------------------|--------------------------|
| `registration` | `PlayersByLevelRegion`, `PlayersByLevel` | `PlayersByLevelRegionMeta`/`PlayersByLevelRegionShard`/`PlayersByLevelRegionPos`, `PlayersByLevelMeta`/`PlayersByLevelShard`/`PlayersByLevelPos` |
| `scout_access` | `ScoutContacts`, `PlayerContacts`, `ScoutTrialOffers` | `*Meta`, `*Shard`, `*Pos` variants for each index |
| `verification` | `ValidatorMilestones` | `ValidatorMilestonesMeta`/`ValidatorMilestonesShard`/`ValidatorMilestonesPos` |
| `shared-types` | — | `ShardedIndexMeta`, `ShardedIndexPos` contracttypes added |

`Cargo.toml` workspace version and contract `version()` are bumped to `3.0.0`.
See `docs/breaking-change-ack-1037.md`, `docs/VERSIONING.md` (v3.0.0) and
`docs/MIGRATION_GAPS.md` row 15 for the full acknowledgement and migration
path (`scripts/replay-state.sh` / `scripts/migrate-contract.sh`).
