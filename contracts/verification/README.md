# Verification Contract

Owns **milestones and validators**: validator registration and status, milestone submission,
approval and revocation, flags, and disputes with jury rounds.

It is **not** responsible for level calculation (see [`progress`](../progress/)),
player profiles (see [`registration`](../registration/)) or evidence access
(see [`scout_access`](../scout_access/)).

## Cross-contract dependencies

- **Calls:** `progress` (notify level recalculation) and `registration` (player checks).
- **Called by:** `progress` (reads approved milestones) and `registration`.
- Shared types and CID/media validation come from [`shared-types`](../shared-types/).

## Storage and limits

Storage types live in [`src/types.rs`](src/types.rs); errors in [`src/errors.rs`](src/errors.rs);
events in [`src/events.rs`](src/events.rs). Limits are constants at the top of
[`src/lib.rs`](src/lib.rs), including `MAX_VALIDATORS` (100), `VALIDATOR_STATUS_BATCH_CAP` (20),
`MAX_GLOBAL_MILESTONE_INDEX` (500), `MAX_MILESTONES_PER_PLAYER_PER_VALIDATOR` (5 per
`PLAYER_VALIDATOR_WINDOW_SECS`, 90 days), `MIN_CREDENTIALS_LEN` / `MAX_CREDENTIALS_LEN`
(10 / 256) and `MAX_REVOCATION_REASON_LEN` (128).

## Build and test

```bash
cargo build -p scoutchain-verification --target wasm32-unknown-unknown --release
cargo test -p scoutchain-verification
```

## Reference

- [CONTRACT_REFERENCE.md — verification](../../docs/CONTRACT_REFERENCE.md#verification) — every entry point, argument and error
- [EVENT_REFERENCE.md](../../docs/EVENT_REFERENCE.md#verification-contract-events) — events this contract emits
- [Cross-contract wiring](../../docs/CONTRACT_REFERENCE.md#cross-contract-wiring)
- TypeScript bindings: [`@scoutchain/bindings-verification`](../../bindings/verification/)

The central reference docs are the source of truth; this README is only an overview.
