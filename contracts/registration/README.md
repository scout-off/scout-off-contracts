# Registration Contract

Owns player and scout **profiles**: registration, profile updates, ownership by wallet,
batch lookups, and scout deregistration / GDPR erasure (`deregister_scout`).

It is **not** responsible for milestone approval or validators (see
[`verification`](../verification/)), level calculation (see [`progress`](../progress/)),
or subscriptions, contact records and evidence grants (see [`scout_access`](../scout_access/)).

## Cross-contract dependencies

- **Calls:** `progress` (level lookups), `verification`, `scout_access` (erasure / wiring handshake).
- **Called by:** `progress`, `verification` and `scout_access`, which read player records and ownership.
- Shared types and helpers come from [`shared-types`](../shared-types/).

## Storage and limits

Storage types live in [`src/types.rs`](src/types.rs); errors in [`src/errors.rs`](src/errors.rs);
events in [`src/events.rs`](src/events.rs). Limits are constants at the top of
[`src/lib.rs`](src/lib.rs), including `MAX_PLAYERS` / `MAX_SCOUTS` (10,000),
`MIN_PLAYER_AGE` / `MAX_PLAYER_AGE` (16 / 100), `MAX_STRING_LEN` (64),
`MAX_REGION_LEN` (100), `MAX_IPFS_HASHES` (10) and `MAX_BATCH_SIZE` (20).

## Build and test

```bash
cargo build -p scoutchain-registration --target wasm32-unknown-unknown --release
cargo test -p scoutchain-registration
```

## Reference

- [CONTRACT_REFERENCE.md — registration](../../docs/CONTRACT_REFERENCE.md#registration) — every entry point, argument and error
- [EVENT_REFERENCE.md](../../docs/EVENT_REFERENCE.md#registration-contract-events) — events this contract emits
- [Cross-contract wiring](../../docs/CONTRACT_REFERENCE.md#cross-contract-wiring)
- TypeScript bindings: [`@scoutchain/bindings-registration`](../../bindings/registration/)

The central reference docs are the source of truth; this README is only an overview.
