# Shared Types

Types and helpers used by **two or more** ScoutChain contracts: progress levels,
health and migration status, cross-contract wiring links, safe arithmetic, admin
checks and CID/media validation. See [`src/lib.rs`](src/lib.rs); test helpers are in
[`src/testutils.rs`](src/testutils.rs) behind the `testutils` feature.

## What belongs here

- A type or helper used by at least two contracts. Anything used by one contract
  stays in that contract's `src/types.rs`.
- No contract entry points: this crate is a library, not a deployable contract.

## Changing a shared `#[contracttype]`

Every contract that stores a shared `#[contracttype]` depends on its encoding, so
changing one (adding, removing, reordering or retyping fields or variants) is a
**storage-layout change** for all of them. CI checks this with
[`scripts/check-storage-layout-compat.sh`](../../scripts/check-storage-layout-compat.sh)
(`storage-layout-compat` job); intentional breaks need an acknowledgement file as
described in [`docs/VERSIONING.md`](../../docs/VERSIONING.md).

## Build and test

```bash
cargo test -p scoutchain-shared-types
```

## Reference

- [CONTRACT_REFERENCE.md — Shared Types](../../docs/CONTRACT_REFERENCE.md#shared-types)
- Used by [`registration`](../registration/), [`verification`](../verification/),
  [`progress`](../progress/) and [`scout_access`](../scout_access/)
