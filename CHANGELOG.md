# Changelog

This file records notable versioned changes to the ScoutOff contracts. The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the repository versioning policy lives in [docs/VERSIONING.md](docs/VERSIONING.md).

## Entry conventions

Future entries should use the following structure:

- Version: `vMAJOR.MINOR.PATCH`
- Release date: `YYYY-MM-DD`
- Contracts affected: the contract or contracts changed by the release
- Summary: a short description of the externally observable change
- Classification: `Breaking (MAJOR)` or `Non-breaking (MINOR)`

Entries must be kept in reverse chronological order. Any pull request that requires a MINOR or MAJOR version bump must add or update the corresponding changelog entry.

The initial v0.1.0 entry below retains the year-only date because no exact historical release date is available. Adoption of this changelog does not require retroactive entries for earlier unversioned changes.

## Unreleased

### New features (#1038)

- Contracts affected: `progress`, `verification`, `scout_access`
- Summary: Implemented full cross-contract state migration replay (issue #1038). Added
  admin-only, idempotent and resumable seed entrypoints covering every previously
  non-replayable category in `docs/MIGRATION_GAPS.md` (rows 5–10):
  `progress.admin_seed_history` (reconstructs a player's `HistoryEntry` rows and rejects the
  seed with `SeedMerkleRootMismatch` when the recomputed RFC 6962 Merkle root does not match
  the caller-supplied expected root, reusing the existing `leaf_hashes`/tree construction);
  `verification.admin_seed_milestone` and `verification.admin_seed_dispute` (reconstruct
  `Milestone`, the `EvidenceUsed` uniqueness index, `MilestoneCounter`, the global milestone
  index and in-flight dispute state, rejecting duplicate evidence hashes across
  player/milestone pairs); and `scout_access.admin_seed_subscription`,
  `admin_seed_contact`, `admin_seed_trial_offer` and `admin_seed_auto_renew` (reconstruct
  `Subscription`, `ContactRecord`/`ScoutContacts`/`PlayerContacts`,
  `TrialOffer`/`ScoutTrialOffers` and `AutoRenew`). All seed entrypoints are gated by a
  one-time admin-controlled migration window flag and are rejected outside it, so an admin
  key cannot fabricate history post-launch. `scripts/replay-state.sh` now writes all
  categories to the new deployment, and `scripts/migrate-contract-smoke-test.sh` asserts
  full-state parity (including Merkle root equality) between old and new contracts.
  `docs/MIGRATION_GAPS.md` rows 5–10 are updated to ✅ with the implementing entrypoint named.
- Classification: `Non-breaking (MINOR)` — additive entrypoints, events and error codes only;
  no existing function signature, error code or storage layout changes.

### Registration: ISO 3166-1 validation for region and nationality (#2135, #2136, #2137)

- Contracts affected: `registration`
- Summary: `canonicalize_region` and `canonicalize_nationality` now reject unassigned ISO 3166-1 alpha-2 country codes (e.g. `ZZ`, `QQ`, `AA`, `ZZ-LA`) with `InvalidInput`. This applies to player and scout regions, player nationality, and the `filter_players` region filter. `XK` (Kosovo) is accepted. The misleading `MAX_REGION_LEN` (100) constant is removed; the region pre-canonicalisation bound is now `MAX_STRING_LEN` (64 bytes), shared with position and nationality. Existing on-chain records with invalid codes are not migrated.
- Classification: `Non-breaking (MINOR)` — no signature or error-code changes; previously accepted invalid codes are now rejected.

### Player self-service profile visibility

- **registration**: new `set_profile_visibility(player_id, visible)` (player wallet
  auth), `is_profile_visible(player_id)` and `is_player_hidden(player_id)`. A hidden
  player (`PlayerHidden(player_id)` flag, present only while hidden) is skipped by
  `filter_players`. Admin deactivation stays authoritative: un-hiding a deactivated
  player fails with the new `PlayerDeactivated` error (code 23). `deregister_player`
  clears the flag. Emits `profile_visibility_changed` (topics `wallet`, data
  `player_id`, `visible`). Hidden players stay contactable via `pay_to_contact`.
- **backend / indexer**: migration `020_player_hidden.sql` adds `players.hidden`;
  `GET /api/players` excludes hidden players, and `GET /api/players/:playerId`
  shows them only to the player, admins, and scouts with an existing contact record.
  The reconciler diffs `players.hidden` against `is_player_hidden`.
- Classification: Non-breaking (MINOR). New `DataKey` variant appended; new error
  code appended.

### Bug fixes (#1784, #1785)

- **scout_access** (#1784): `purge_player_data` now preserves `TrialCounter` until the final
  page (`more == false`). Previously the counter was deleted on the first call (`cursor == 0`),
  causing all subsequent calls to read a count of 0 and silently return `(0, false)` — leaving
  `TrialOffer` and `TrialEscrow` keys for indices 51+ on-chain forever. The cursor is now
  guaranteed to be monotonically non-decreasing across calls.

- **scout_access** (#1785): `purge_player_data` now erases `EvidenceAccessGrant(player_id, scout)`,
  `EvidenceAccessGrantPage(player_id, page)`, and `EvidenceAccessGrantCount(player_id)` during the
  second pagination phase (after all trial offers are removed). Previously only the count was
  deleted on the first page while the individual grant records survived, leaving scouts with
  permanent on-chain access proofs for erased players. `EvidenceAccessGrantCount` is removed
  only on the final page. `ScoutTrialOffers(scout)` back-references pointing at the purged player
  are cleaned up during the trial-offer removal loop. `ContactRecord(player_id, scout)` entries
  are intentionally **retained** for billing audit, matching `docs/PLAYER_ERASURE.md`. The
  `purge_player_data` doc comment is corrected to reflect this.

### New features (#1782)

- **scout_access** (#1782): Added `get_xlm_token() -> Option<Address>` and
  `get_outstanding_escrows_page(offset: u32, limit: u32) -> (Vec<(u64, u32, i128)>, bool)`
  read-only view functions. The escrow page getter lets off-chain tools sum outstanding
  trial-escrow amounts without an external index.

- **operations** (#1782): Added `scripts/solvency-monitor.js` — an off-chain monitor that
  reads `get_accumulated_fees`, the XLM token balance, and all outstanding escrow entries,
  then reports a JSON solvency snapshot and exits non-zero on any deficit or unexplained
  surplus. Webhook alerts (Slack/Discord) are sent on non-ok status when `WEBHOOK_URL` is
  set. A scheduled GitHub Actions workflow (`.github/workflows/solvency-monitor.yml`) runs
  the monitor against testnet every 6 hours and uploads the report as an artifact.
  `docs/RUNBOOK.md` has a new section documenting how to respond to a deficit or surplus.

- Contracts affected: `registration`, `scout_access`, `progress`, `verification`, `shared-types`
- Summary: Added erasure tombstone mechanism (issue #1622). `registration.deregister_player` now cross-calls each wired contract's `mark_player_erased(player_id)` to write a local `Erased(player_id)` tombstone flag. All player-scoped write entrypoints in `progress`, `verification`, and `scout_access` check this flag and return `PlayerErased` error if set. New error codes: `PlayerErased` (registration: 22, progress: 30, verification: 66, scout_access: 61). Updated `docs/PLAYER_ERASURE.md` with the tombstone invariant.
- Classification: `Non-breaking (MINOR)` — additive behavior with new error codes; existing entrypoints gain a pre-check but no signature changes.

- Contracts affected: `registration`, `scout_access`, `progress`, `verification`, `shared-types`
- Summary: Added erasure tombstone mechanism (issue #1622). `registration.deregister_player` now cross-calls each wired contract's `mark_player_erased(player_id)` to write a local `Erased(player_id)` tombstone flag. All player-scoped write entrypoints in `progress`, `verification`, and `scout_access` check this flag and return `PlayerErased` error if set. New error codes: `PlayerErased` (registration: 22, progress: 29, verification: 65, scout_access: 59). Updated `docs/PLAYER_ERASURE.md` with the tombstone invariant.
- Classification: `Non-breaking (MINOR)` — additive behavior with new error codes; existing entrypoints gain a pre-check but no signature changes.

- Contracts affected: `registration`, `scout_access`, `progress`, `verification`, `shared-types`
- Summary: Added `registration.unverify_scout` / `is_scout_verified` and the `scout_unverified` event; `ScoutVerificationRecord` gains `revoked_at` and `revoked_reason` (#1608). scout_access re-checks verification for Pro/Elite on contact, batch contact, trial offers and renewal. Added `contract_kind()` to every contract and an on-chain `verify_peer` handshake in all wiring setters, with new `InvalidPeerContract` errors (#1610).
- Classification: `Breaking (MAJOR)` — storage layout of `ScoutVerificationRecord` changes; wiring setters now reject non-ScoutChain addresses.

- Contracts affected: `progress`, `verification`, `scout_access`, `registration`
- Summary: Added player-data erasure across contracts (#1373). New admin entrypoints `progress.purge_player_data`, `verification.purge_player_data` and `scout_access.purge_player_data` erase a player's contract-held records (progress history and milestone state, verification records and attestations, scout_access contacts, grants, trial offers and subscriptions) and emit the `player_data_purged` event from each contract. Added scout deregistration via `registration.deregister_scout`, which removes a scout's registration record and emits the `scout_deregistered` event. See [docs/PLAYER_ERASURE.md](docs/PLAYER_ERASURE.md) for the erasure scope and operator procedure.
- Classification: `Non-breaking (MINOR)` — new entrypoints and events only; no existing signature, error code or storage layout changes.

- Contracts affected: `registration`
- Summary: `registration.deregister_scout` (#1641) changes registration behaviour: a deregistered scout is no longer returned by scout lookups or accepted by downstream scout_access flows until re-registered, and deregistration emits `scout_deregistered`.
- Classification: `Non-breaking (MINOR)` — additive entrypoint; existing registration entrypoints are unchanged.

- Version: `v2.0.1`
- Release date: `2026-10-23`
- Contracts affected: `verification`, `progress`, `scout_access`
- Summary: #1622 `verification` now fails closed with `RegistrationNotConfigured` (62) when registration is unwired and uses one `get_player_status` call instead of two dynamic calls. #1615 the per-validator-per-player milestone cap charges only the committing validator and resets per 90-day window. #1617 `progress.admin_seed_history` rejects mismatched player IDs, level discontinuities and timestamp regressions (`SeedPlayerMismatch` 24, `SeedLevelDiscontinuity` 25, `SeedTimestampRegression` 26). #1621 `scout_access` rejects payment tokens whose `decimals()` is not 7 with `UnsupportedTokenDecimals` (48); SAC-wrapped XLM is unaffected. Also restores compilation after #1562 (`.publish`, removed topic constants, event name over 32 chars, duplicate `health`).
- Classification: `Breaking (MAJOR)` for the unwired-registration behaviour change in `verification`; otherwise `Non-breaking (MINOR)`.

- Version: `v2.0.0`
- Release date: `2026-10-23`
- Contracts affected: `scout_access`, `progress`
- Summary: `scout_access`: `log_trial_offer` now fails with new `TrialOffersDisabled` (47) when `trial_offer_escrow_stroops` is 0 (#1625); `validate_fee_config` bounds `trial_offer_escrow_stroops` (<= `MAX_SUB_FEE_STROOPS`) and `trial_offer_expiry_secs` (1 hour – 30 days when escrow > 0) (#1624); `admin_refund_trial_escrow` drops its `to` argument and always refunds `TrialOffer.scout`, with a new `admin_rescue_orphan_trial_escrow` for escrows lacking a `TrialOffer` record (#1623). `progress`: `get_history_since` returns at the first older entry, and new `get_history_since_v2` returns `HistorySince { entries, truncated }` (#1619).
- Classification: `Breaking (MAJOR)` — `admin_refund_trial_escrow` signature change.

- Contracts affected: `progress`, `registration`, `scout_access`, `verification`
- Summary: Pause/unpause entrypoints (`pause_contract`, `unpause_contract`, `pause_pay_to_contact`, `unpause_pay_to_contact`, `pause_approve_milestone`, `unpause_approve_milestone`) are now idempotent and emit no event when the flag already has the target value (#1718). Unified `limit = 0` handling (#1720): views clamp to 1, state-changing batches reject with `InvalidInput` — `registration::filter_players(limit = 0)` now returns one item instead of `InvalidInput`, `verification::get_player_disputes*` return one item instead of an empty page, and `scout_access::expire_trial_offers(0)` now returns `InvalidInput` instead of `Ok(0)`. `verification::get_validator_statuses` now returns `Result` and rejects more than 20 wallets with `InvalidInput` instead of silently truncating (#1721).
- Classification: `Breaking (MAJOR)` — `get_validator_statuses` return type changes and `limit = 0` behaviour changes for `filter_players` and `expire_trial_offers`.

- Version: `v1.1.1`
- Release date: `2026-08-21`
- Contracts affected: `progress`
- Summary: Fixed unbounded read cost in three progress contract history readers (issue #1411). `get_progress_history` no longer extends TTL on every page and is documented as deprecated with unbounded cost — callers should migrate to `get_progress_history_page` or `get_history_page_with_cursor`. `get_history_since` now accepts a `limit` parameter and scans at most 10 pages (80 entries) from the newest, bounding CPU/storage cost. `get_history_proof` doc comment updated to accurately describe its linear cost with history length and recommends off-chain computation for large histories.
- Classification: `Non-breaking (MINOR)` — function signatures for `get_history_since` and `get_progress_history` change in a backward-compatible way (new optional `limit` parameter for `get_history_since`, behavior change only for `get_progress_history` removing TTL writes); existing callers continue to work.

Use the structure below for upcoming MINOR or MAJOR contract changes:

- Version: `vX.Y.Z`
- Release date: `YYYY-MM-DD`
- Contracts affected: `progress`, `registration`, `scout_access`, `verification` (or a subset)
- Summary: a concise description of the externally observable change
- Classification: `Breaking (MAJOR)` or `Non-breaking (MINOR)`

> **Breaking-change classification rules:** See [docs/VERSIONING.md — What Constitutes a Breaking Change](VERSIONING.md#what-constitutes-a-breaking-change) for the full criteria (storage layout changes, function signature changes, error code renumbering, event schema changes, cross-contract interface changes).

- Version: `v0.4.1`
- Release date: `2026-09-30`
- Contracts affected: `scout_access`, `registration`
- Summary: Added player-initiated evidence access revocation and grant expiry (issue #1380). `EvidenceAccessGrant` gains an `expires_at` field (90-day TTL from `granted_at`); `has_evidence_access` now returns `false` for expired grants while retaining the record for audit. New `revoke_evidence_access(player, player_id, scout)` entrypoint lets a player revoke their own scout's evidence access grant after verifying ownership via the registration contract. `admin_revoke_evidence_access` returns a new `GrantAlreadyRevoked` (39) error when called on an already-revoked grant (it was previously a no-op). Registration contract gains `get_player_id_by_wallet(wallet)` cross-contract helper. New errors: `GrantAlreadyRevoked` (39), `PlayerNotVerified` (40). New event: `evidence_access_revoked_by_player`. Migration `005_evidence_access_grants.sql` adds `expires_at` column.
- Classification: `Breaking (MAJOR)` (storage layout change — `EvidenceAccessGrant` gains `expires_at`; existing grants on-chain must be migrated or re-issued before the new WASM can decode them)

---

- Version: `v2.0.0`
- Release date: `2026-09-27`
- Contracts affected: `registration`, `scout_access`, `verification`
- Summary: Fixed infinite paging bug where `limit=0` produced a non-advancing cursor. Added `has_more: bool` field to `FilterResult` (registration ABI change). Clamped `limit` to 1..=50 across all paginated getters (`filter_players`, `get_scout_contacts_page`, `list_disputes_page`, `get_global_milestone_index`, `get_validator_milestones_page`, `get_validator_milestones_page_v2`). Documented pagination convention in CONTRACT_REFERENCE.md.
- Classification: `Breaking (MAJOR)`

---

### [Unreleased] — fix/1412-progress-wiring-state-use-wiring-link

- Contracts affected: `progress`
- Summary: `progress::get_wiring_state()` now returns `ProgressWiringState`
  with three `WiringLink { address, epoch }` fields (`registration_contract`,
  `verification_contract`, `scout_access_contract`) instead of the previous
  flat representation that had separate `Option<Address>` and `u32` epoch
  fields. This aligns `progress` with the shared `WiringLink` pattern used
  by the other three contracts and removes the need for the `flat_link`
  special-case in `scripts/verify-cross-contract-wiring.sh`.
- Classification: **Breaking (MAJOR)** — ABI change: callers reading
  `registration_contract`, `verification_contract`, or `scout_access_contract`
  as plain addresses (or reading the separate `*_epoch` fields) must update to
  read `link.address` / `link.epoch` from the returned `WiringLink` object.
  TypeScript bindings must be regenerated. Fixes #1412.

- Version: `v0.4.0`
- Release date: `2026-08-19`
- Contracts affected: `verification`
- Summary: Implemented dispute-jury escalation for high-impact milestone disputes (issue #1036). `MilestoneDispute` now records `impact_score`, `jury_required`, `quorum`, `votes_for`, `votes_against`, and `voting_deadline`; admin-only resolution remains for low-impact disputes while `set_jury_config`, `cast_dispute_vote`, and `tally_dispute` add the jury flow and the new event/state schema. Existing `MilestoneDispute` rows written before the upgrade require migration before the new WASM can decode them.
- Classification: `Breaking (MAJOR)`

- Version: `v0.3.0 (scout_access)`
- Release date: `2026-08-18`
- Contracts affected: `scout_access`
- Summary: Added escrow-backed trial offers. `log_trial_offer` now captures `trial_offer_escrow_stroops`, `expire_trial_offers(limit)` sweeps stale entries after `trial_offer_expiry_secs`, and `admin_refund_trial_escrow` provides a direct recovery path for an identified stuck escrow. The new runtime behavior is additive and remains bounded by the expiry window cap.
- Classification: `Non-breaking (MINOR)`

- Version: `v1.1.0`
- Release date: `2026-08-20`
- Contracts affected: `progress`, `registration`, `scout_access`, `verification`
- Summary: Added unauthenticated scalar peer-address getters (issue #1116) for six of the platform's eight cross-contract wiring links (the full set is enumerated in `docs/WIRING_REGISTRY_DESIGN.md`; the two `*.set_registration_contract` links on `verification` and `scout_access` remain reachable only via `get_wiring_state()`). Each getter returns `None` before configuration and the stored address afterward; existing aggregate `get_wiring_state()` APIs remain unchanged.
- Classification: `Non-breaking (MINOR)`

- Version: `v1.0.1`
- Release date: `2026-08-20`
- Contracts affected: `shared-tests` (removed — no deployed contract affected)
- Summary: Removed the orphaned `contracts/shared-tests` phantom crate (issue #1117). The directory contained only a `src/lib.rs` with no `Cargo.toml`, was never registered as a workspace member, and its four `#[test]` functions had empty placeholder bodies that asserted nothing. Real, workspace-compiled coverage for the same admin-transfer properties already exists in `contracts/{registration,verification,progress,scout_access}/tests/admin_transfer_properties.rs` (documented in `docs/ADMIN_TRANSFER_VERIFICATION.md`). The dead crate was originally deleted in #1070 (PR #1074, commit `9feba1a`); this entry formally closes the tracking issue #1117 and confirms `cargo test --workspace` and `cargo build --workspace` remain unaffected (the crate was never part of the workspace).
- Classification: `Non-breaking (PATCH)`

- Version: `v1.0.0`
- Release date: `2026-08-19`
- Contracts affected: `verification`
- Summary: Two major breaking changes. (1) Implemented the validator revocation cascade re-review system (issue #1039): `revoke_validator` now accepts an explicit `RevocationSeverity` enum (`Routine | ForCause`) and an optional reason string instead of inferring severity from a magic string. For `ForCause` revocations, the contract iterates the validator's `ValidatorMilestones` history and flags every referenced milestone as `MilestonePendingReReview` in a bounded, resumable sweep (50 per call); `continue_revocation_cascade` picks up where the initial call left off. New public entrypoints: `is_milestone_flagged`, `rereview_milestone` (active validator clears a flag after independent confirmation), `get_revocation_record`, `continue_revocation_cascade`. New error codes: `NotEligibleToReReview` (32), `MilestoneNotFlagged` (33). New events: `milestone_flagged`, `milestone_flag_cleared`, `revocation_cascade_complete`, `revocation_cascade_continued`. New types: `RevocationSeverity`, `RevocationRecord`. New SQL migration `007_milestone_flags.sql` adds `milestone_flags` and `revocation_records` indexer tables. (2) Implemented the dispute-jury escalation system (issue #1036): `MilestoneDispute` struct now carries six new fields for jury-based dispute resolution—`impact_score: u32`, `jury_required: bool`, `quorum: u32`, `voting_deadline: u64`, `votes_for: u32`, `votes_against: u32`. These fields enable on-chain voting by active validators when a milestone is disputed with `jury_required = true`. The change breaks XDR encoding for existing disputes on-chain. New SQL migration `006_dispute_jury.sql` adds indexer tables for jury voting. `batch_revoke_validators` updated with the same new signature. `scripts/check-abi-diff.sh` classifies parameter-list changes as MAJOR.
- Classification: `Breaking (MAJOR)`

> **Migration guide:** Any caller of `revoke_validator(wallet, reason)` or `batch_revoke_validators(wallets, reason)` must add an explicit `severity` parameter (second positional argument). For callers that previously passed `reason = Some("Routine")` to mean a routine deactivation, change to `severity = RevocationSeverity::Routine`. For all other reasons, use `RevocationSeverity::ForCause`. The behavior for `ForCause` is unchanged in terms of validator deactivation; the new cascade flagging is additive. For dispute-jury: existing `MilestoneDispute` entries written by v0.3.0 cannot be decoded by the v1.0.0 ABI. Operators must resolve or acknowledge all open disputes on the old contract **before** upgrading. Run `migrations/007_milestone_flags.sql` and `migrations/006_dispute_jury.sql` against the backend database before deploying this version.

- Version: `v0.4.0`
- Release date: `2026-08-19`
- Contracts affected: `verification`
- Summary: Implemented dispute-jury escalation for high-impact milestone disputes (issue #1036). `MilestoneDispute` now records `impact_score`, `jury_required`, `quorum`, `votes_for`, `votes_against`, and `voting_deadline`; admin-only resolution remains for low-impact disputes while `set_jury_config`, `cast_dispute_vote`, and `tally_dispute` add the jury flow and the new event/state schema. Existing `MilestoneDispute` rows written before the upgrade require migration before the new WASM can decode them.
- Classification: `Breaking (MAJOR)`

- Version: `v0.3.1 (scout_access)`
- Release date: `2026-08-18`
- Contracts affected: `scout_access`
- Summary: Implements the `EvidenceAccessGrant` confidential-evidence authorization system specified in [docs/EVIDENCE_PRIVACY.md](docs/EVIDENCE_PRIVACY.md) (#1040). `pay_to_contact` and `batch_contact_players` now atomically write an `EvidenceAccessGrant(player_id, scout)` — `{granted_at, tier_at_grant, revoked, revoked_at}` — and emit `evidence_access_granted` on every successful contact, never on a rejected one. New query API: `has_evidence_access(player_id, scout) -> bool`, `get_evidence_access_grant(player_id, scout) -> Option<EvidenceAccessGrant>`, and paginated `get_player_access_grants(player_id, offset, limit) -> Vec<EvidenceAccessGrant>` (capped at 50/page, backed by a fixed-size sharded index so cost stays flat regardless of a player's total historical grant count — proven at 1,000+ grants). New admin-gated `admin_revoke_evidence_access(player_id, scout)` marks a grant revoked (never deletes it) and emits `evidence_access_revoked`; grants are append-only facts about a past, successful contact and are **not** auto-revoked by subscription downgrade or expiry — see EVIDENCE_PRIVACY.md for the full rationale and the caveat that revocation only gates future off-chain key-wrap requests. One error code appended: `GrantNotFound` (38; the CHANGELOG originally mis-described this as 30, which is taken by `SubscriptionAlreadyExists` — 38 is the actual next free append-only slot after `TrialEscrowNotOutstanding` = 37). `migrations/004_evidence_access_grants.sql` adds the off-chain mirror table; `scripts/reconcile-indexer.js` reconciles it.
- Classification: `Non-breaking (MINOR)`

- Version: `v0.3.0`
- Release date: `2026-08-18`
- Contracts affected: `progress`, `registration`, `scout_access`, `verification`
- Summary: Completed the cross-contract wiring observability rollout (issue #1041). Added `get_wiring_state()` to `registration`, `verification`, and `scout_access` (joining the existing `progress` implementation), sharing a common `WiringLink { address, epoch }` pattern from a new `scoutchain-shared-types` helper (`read_wiring_link`/`write_wiring_link`). Every `set_*_contract`/`update_*_contract` setter across all four contracts now bumps a per-link re-wiring epoch and emits a new `wiring_updated` event on every successful call, in addition to any pre-existing event. `verification`'s two first-call-only setters (`set_progress_contract`, `set_registration_contract`) keep their `AlreadyConfigured` guard unchanged — `update_progress_contract`/`update_registration_contract` remain the deprecated-but-functional re-wiring path — every other setter across all four contracts remains freely re-settable, as before. `scripts/verify-cross-contract-wiring.sh` is rewritten to call `get_wiring_state()` on all four contracts (previously only `progress`), group the platform's eight peer-address pointers by target contract, and classify each group as `FULLY_WIRED` / `NEVER_CONFIGURED` / `PARTIAL` — explicitly detecting a partially-applied re-wiring (some dependents updated, others stale) as a distinct failure mode; a new `--repair` flag prints the exact corrective `stellar contract invoke` command(s). `scripts/full-readiness-check.sh` mirrors the same classification. `scripts/initialize.sh` now wires the three previously-missing links (`verification` → `registration`, `progress` → `scout_access`, `scout_access` → `registration`) and gates its own success on a post-wiring `verify-cross-contract-wiring.sh` run rather than assuming success from the absence of individual invoke errors.
- Classification: `Non-breaking (MINOR)` — every new storage key is additive (verified via `scripts/check-storage-layout-compat.sh`), and no existing function's signature, error codes, or behavior changed for a caller that doesn't use the new getters/events.

- Version: `v0.2.0 (verification)`
- Release date: `2026-07-29`
- Contracts affected: `verification`
- Summary: Added `attest_milestone`, an on-chain k-of-n threshold consensus scheme for milestone approval. `attest_milestone(validator_wallet, player_id, description, evidence_hash)` records one independent, asynchronous vote per call; once `threshold` distinct, currently-active validators have voted for the same `(player_id, evidence_hash)` claim within a configurable voting window, the milestone commits and `progress.advance_level` is cross-called exactly once. Also added `set_milestone_threshold`/`get_milestone_threshold`, `set_voting_window_secs`/`get_voting_window_secs`, `get_pending_claim`, `has_attested`, and `is_attestation_window_expired`; three error codes appended (`DuplicateAttestation` 26, `TooManyPendingVotes` 27, `ThresholdModeRequiresAttestation` 28); `revoke_validator`/`batch_revoke_validators` now retroactively strip a revoked validator's still-open vote from any pending claim's tally. `approve_milestone`'s signature and default behavior (`threshold = 1`) are unchanged for existing callers; it is only gated (`ThresholdModeRequiresAttestation`) once an operator opts in via `set_milestone_threshold(n >= 2)`. A follow-up audit closed a gap where `submit_attested_milestone` (the off-chain ed25519-relay commit path) did not check the same threshold gate and remained a single-signature bypass of k-of-n mode; also fixed `has_attested` returning a stale `true` for votes past an unrolled-over expired window, and a `MAX_PENDING_VOTES_PER_VALIDATOR` bookkeeping bug that double-counted a validator's own claim when their revote was what triggered that claim's lazy round-bump.
- Classification: `Non-breaking (MINOR)`

- Version: `v0.2.0`
- Release date: `2026-07-28`
- Contracts affected: `scout_access`
- Summary: `batch_contact_players` now returns `ProContactLimitReached` (20) instead of `ContactQuotaExceeded` (18) when the Pro-tier monthly contact limit is exceeded. Error code 18 is reserved/deprecated. `check_pro_contact_quota_with_count` unified with `pay_to_contact`'s inline quota check on the same error code.
- Classification: `Breaking (MAJOR)`

> **Migration guide:** Clients that previously matched `ContactQuotaExceeded` (18) from `batch_contact_players` must update to `ProContactLimitReached` (20). Both `pay_to_contact` and `batch_contact_players` now return the same error code for equivalent quota-exceeded states.

## v0.1.0 - 2025

- Version: `v0.1.0`
- Release date: `2025`
- Contracts affected: `progress`, `registration`, `scout_access`, `verification`
- Summary: Initial release — all four contracts with full test coverage
  - Baseline includes milestone disputes, batch contact operations, escrow-backed
    trial offers, and Pro-tier contact quotas; these were part of v0.1.0
    rather than later unversioned additions.
- Classification: `Non-breaking (initial release baseline)`

This entry is treated as the baseline for the initial public release rather than a change from an earlier public version.
