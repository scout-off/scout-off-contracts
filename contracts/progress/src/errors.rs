use scoutchain_shared_types::AdminError;
use soroban_sdk::contracterror;

/// Append-only: do not renumber existing variants. See docs/CONTRIBUTING.md.
#[contracterror]
#[derive(Copy, Clone, Debug, PartialEq)]
#[repr(u32)]
pub enum ProgressError {
    // ── Initialization & lifecycle ──
    /// Contract has already been initialized and cannot be initialized again.
    AlreadyInitialized = 1,
    /// Contract has not been initialized yet; call `initialize` first.
    NotInitialized = 2,
    /// Contract is paused; all state-changing operations are blocked.
    ContractPaused = 3,

    // ── Authorization ──
    /// Caller is not authorized to perform this operation.
    Unauthorized = 4,

    // ── Business logic ──
    /// The requested level transition is not valid (e.g. skipping a level or going backwards).
    InvalidProgressTransition = 5,
    /// Player is already at the maximum level (EliteTier) and cannot advance further.
    AlreadyAtMaxLevel = 6,
    /// No progress record exists for the given player ID.
    PlayerNotFound = 7,

    // ── Cross-contract & arithmetic ──
    /// History counter overflowed the maximum u32 value.
    Overflow = 8,
    /// Call to registration contract failed.
    RegistrationCallFailed = 9,

    // ── Admin transfer ──
    /// `accept_admin` called before an admin transfer was proposed.
    PendingAdminNotSet = 10,

    // ── Migration ──
    /// Migration window is not currently active on this contract.
    /// Call `open_migration_window` (admin-only) before seeding state.
    MigrationNotActive = 11,
    /// A `HistoryEntry` already exists at `(player_id, history_index)` with
    /// different content. Identical replays are no-ops; conflicting replays
    /// are rejected to prevent silent overwriting of committed history.
    HistoryAlreadyExists = 12,
    /// The Merkle root independently recomputed from the seeded history does
    /// not match the `expected_root` supplied by the caller.
    /// The transaction is atomically rolled back — no partial state escapes.
    MerkleRootMismatch = 13,
    /// The supplied `history_index` is either zero, non-contiguous (gap in
    /// sequence), or would overwrite an existing entry at a different position.
    InvalidHistoryIndex = 14,
    /// `restore_player_level_record` targeted a player-level entry whose
    /// archival grace period has fully elapsed (evicted, not merely archived)
    /// and is unrecoverable.
    PlayerLevelRecordEvicted = 15,
    /// No history entry exists at the requested index for this player.
    HistoryEntryNotFound = 16,
    /// The player's progress history is longer than `get_history_proof` will
    /// build a proof for on-chain (issue #1368). Proof generation is O(n) in
    /// the history length; the append path is incremental, but this view
    /// function is not, so it is explicitly bounded. Stream the history with
    /// `get_history_page_with_cursor` and build the proof off-chain instead.
    HistoryTooLongForProof = 17,

    // ── No-op guard ──
    /// `reset_player_level` was called with a target level equal to the
    /// player's current level. No history entry is written and no state is
    /// changed. Callers must supply a different target level.
    NoLevelChange = 18,

    // ── Wiring ──
    /// `advance_level` / `reset_player_level` was called before the
    /// registration contract was wired via `set_registration_contract`.
    RegistrationNotConfigured = 19,
    /// The registration contract reports no player with the given ID.
    PlayerNotRegistered = 20,

    // ── Migration window / schema ──
    /// `open_migration_window` was called after the window was permanently
    /// closed by `close_migration_window`.
    MigrationWindowSealed = 21,
    /// `migrate` was asked for a target below the stored schema version.
    /// Downgrades are refused because they would discard data.
    SchemaVersionTooNew = 22,
    /// `migrate` was asked for a target newer than this code understands.
    UnknownSchemaTarget = 23,
    /// `admin_seed_history` entry's `player_id` differs from the target player.
    SeedPlayerMismatch = 24,
    /// `admin_seed_history` entry's `old_level` does not continue the chain.
    SeedLevelDiscontinuity = 25,
    /// `admin_seed_history` entry's timestamp or ledger precedes the previous entry.
    SeedTimestampRegression = 26,
    /// Wiring target failed the `contract_kind`/`version` handshake (#1610).
    InvalidPeerContract = 27,

    // ── History proof / sealing ──
    /// `verify_and_seal_root` could not find a stored Merkle root for the
    /// player during an idempotent seeding replay. The player exists but the
    /// expected root is absent, so this is not a `PlayerNotFound` condition.
    HistoryRootMissing = 28,
    /// `purge_player_data` was called with a cursor other than the next
    /// expected cursor for this player.
    InvalidPurgeCursor = 29,

    // ── Player erasure tombstone ──
    /// The player has been erased via `registration.deregister_player`; all
    /// player-scoped writes are permanently blocked for this player_id.
    PlayerErased = 30,
    /// `purge_player_data` was called but the registration contract is not
    /// wired or did not confirm a pending erasure for the player (#1807).
    ErasureNotAuthorized = 31,

    // ── Migration seed surface (#1038) ──
    /// `admin_seed_history` was called with a batch whose entries conflict
    /// with already-seeded history at the same index (different content).
    /// Identical replays are no-ops; conflicting replays are rejected.
    SeedEntryConflict = 32,
    /// `admin_seed_history` was called with an empty batch, or the batch did
    /// not cover the full contiguous history required to finalize the root.
    SeedRootNotFinalized = 33,
    /// `admin_seed_history` was called with a batch that is not contiguous
    /// with the player's already-seeded history (gap or out-of-order index).
    SeedBatchNotContiguous = 34,
}

impl AdminError for ProgressError {
    fn not_initialized() -> Self {
        ProgressError::NotInitialized
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_error_discriminants_remain_stable() {
        assert_eq!(ProgressError::AlreadyInitialized as u32, 1);
        assert_eq!(ProgressError::NotInitialized as u32, 2);
        assert_eq!(ProgressError::ContractPaused as u32, 3);
        assert_eq!(ProgressError::Unauthorized as u32, 4);
        assert_eq!(ProgressError::InvalidProgressTransition as u32, 5);
        assert_eq!(ProgressError::AlreadyAtMaxLevel as u32, 6);
        assert_eq!(ProgressError::PlayerNotFound as u32, 7);
        assert_eq!(ProgressError::Overflow as u32, 8);
        assert_eq!(ProgressError::RegistrationCallFailed as u32, 9);
        assert_eq!(ProgressError::PendingAdminNotSet as u32, 10);
        assert_eq!(ProgressError::MigrationNotActive as u32, 11);
        assert_eq!(ProgressError::HistoryAlreadyExists as u32, 12);
        assert_eq!(ProgressError::MerkleRootMismatch as u32, 13);
        assert_eq!(ProgressError::InvalidHistoryIndex as u32, 14);
        assert_eq!(ProgressError::PlayerLevelRecordEvicted as u32, 15);
        assert_eq!(ProgressError::HistoryEntryNotFound as u32, 16);
        assert_eq!(ProgressError::HistoryTooLongForProof as u32, 17);
        assert_eq!(ProgressError::NoLevelChange as u32, 18);
        assert_eq!(ProgressError::RegistrationNotConfigured as u32, 19);
        assert_eq!(ProgressError::PlayerNotRegistered as u32, 20);
        assert_eq!(ProgressError::MigrationWindowSealed as u32, 21);
        assert_eq!(ProgressError::SchemaVersionTooNew as u32, 22);
        assert_eq!(ProgressError::UnknownSchemaTarget as u32, 23);
        assert_eq!(ProgressError::HistoryRootMissing as u32, 28);
        assert_eq!(ProgressError::InvalidPurgeCursor as u32, 29);
        assert_eq!(ProgressError::PlayerErased as u32, 30);
        assert_eq!(ProgressError::ErasureNotAuthorized as u32, 31);
        assert_eq!(ProgressError::SeedEntryConflict as u32, 32);
        assert_eq!(ProgressError::SeedRootNotFinalized as u32, 33);
        assert_eq!(ProgressError::SeedBatchNotContiguous as u32, 34);
    }
}
