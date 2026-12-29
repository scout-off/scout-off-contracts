# Progress Contract

Owns each player's **progress level** and level history: it recomputes the level when
milestones are approved or revoked, pages history, and purges history on erasure.

It is **not** responsible for approving milestones (see [`verification`](../verification/))
or player profiles (see [`registration`](../registration/)).

## Cross-contract dependencies

- **Calls:** `registration` (player existence / records) and `verification` (approved milestones).
- **Called by:** `verification` (after a milestone is approved or revoked) and `registration`.
- Progress levels and safe arithmetic come from [`shared-types`](../shared-types/).

## Storage and limits

Storage types live in [`src/types.rs`](src/types.rs); errors in [`src/errors.rs`](src/errors.rs);
events in [`src/events.rs`](src/events.rs). Constants at the top of [`src/lib.rs`](src/lib.rs)
set TTLs (`INSTANCE_TTL_*`, `PERSISTENT_TTL_*`, `ADMIN_BUMP_LEDGERS`) and paging
(`HISTORY_PAGE_SIZE` = 8, `PURGE_PAGE_SIZE` = 32).

## Build and test

```bash
cargo build -p scoutchain-progress --target wasm32-unknown-unknown --release
cargo test -p scoutchain-progress
```

## Reference

- [CONTRACT_REFERENCE.md — progress](../../docs/CONTRACT_REFERENCE.md#progress) — every entry point, argument and error
- [EVENT_REFERENCE.md](../../docs/EVENT_REFERENCE.md#progress-contract-events) — events this contract emits
- [Cross-contract wiring](../../docs/CONTRACT_REFERENCE.md#cross-contract-wiring)
- TypeScript bindings: [`@scoutchain/bindings-progress`](../../bindings/progress/)

The central reference docs are the source of truth; this README is only an overview.
