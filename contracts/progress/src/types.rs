use soroban_sdk::{contracttype, Address, BytesN, Vec};

pub use scoutchain_shared_types::{ProgressLevel, WiringLink};

/// Storage layout version this build of the contract writes and expects.
/// `migrate` walks stored state forward to this version; see
/// [`DataKey::SchemaVersion`].
pub const CODE_SCHEMA_VERSION: u32 = 1;

/// One step of a Merkle inclusion proof for [`ProgressEntry`] history
/// commitments (see [`DataKey::HistoryRoot`]).
///
/// `sibling` is the hash this step combines with the accumulated hash so far;
/// `sibling_is_right` records which side of the combination it sits on
/// (`H(current, sibling)` vs `H(sibling, current)`), since the RFC 6962-style
/// tree used here is not always evenly balanced and the combination order is
/// therefore not inferable from position alone.
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct HistoryProofStep {
    pub sibling: BytesN<32>,
    pub sibling_is_right: bool,
}

/// A single entry in the immutable progress history
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct ProgressEntry {
    /// Unique player identifier whose level changed.
    pub player_id: u64,
    /// Player level before this history entry was recorded.
    pub old_level: ProgressLevel,
    /// Player level after this history entry was recorded.
    pub new_level: ProgressLevel,
    /// Wallet that triggered the update (validator or scout)
    pub updated_by: Address,
    /// Ledger timestamp when the level change was recorded, in Unix seconds.
    pub updated_at: u64,
    /// Milestone index from the verification contract that triggered this
    pub milestone_ref: u32,
    /// Ledger sequence number at the time of the level change
    pub ledger_sequence: u32,
}

/// Named result of a cursor-based history page read (issue #1670).
///
/// Replaces the anonymous `(Vec<ProgressEntry>, u32, u32)` tuple previously
/// returned by `get_history_page_with_cursor`, which generated an untyped
/// positional array in the TypeScript bindings and made it easy to swap
/// `next_index` and `snapshot_count` by mistake.
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct HistoryCursorPage {
    /// The history entries in this page, in chronological order.
    pub entries: soroban_sdk::Vec<ProgressEntry>,
    /// Index to pass as `cursor` on the next call. Equal to the number of
    /// entries returned when the page is exhausted.
    pub next_index: u32,
    /// Total number of history entries recorded for the player at the time
    /// of the read (the snapshot the page was taken against).
    pub snapshot_count: u32,
}

/// Result of `get_history_since_v2`: entries newest-first plus a flag telling
/// the caller whether more matching entries may exist beyond `limit` or the
/// page-scan cap.
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct HistorySince {
    pub entries: Vec<ProgressEntry>,
    pub truncated: bool,
}

/// Outcome of a single `admin_seed_history` call for one player.
///
/// Returned so migration tooling can drive the seed in bounded batches and
/// confirm progress without re-reading the player's full history. All fields
/// are derived from on-chain state after the call commits.
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct SeedHistoryResult {
    /// Number of history entries actually written by this call. Entries that
    /// were already present (idempotent re-seed) are not counted.
    pub seeded: u32,
    /// Total number of history entries now recorded for the player, i.e. the
    /// value of [`DataKey::HistoryCounter`] after the call.
    pub total: u32,
    /// Highest history index seeded so far for the player (the value of
    /// [`DataKey::SeedHistoryCursor`] after the call).
    pub cursor: u32,
    /// `true` iff the player's replayed history has been finalised by
    /// `admin_finalize_history` (i.e. its Merkle root was verified).
    pub finalized: bool,
}

/// One peak of a player's incremental Merkle frontier (issue #1368).
///
/// RFC 6962's Merkle Tree Hash decomposes a range of `n` leaves into a
/// canonical sequence of *perfect* subtrees whose sizes are the powers of two
/// present in the binary expansion of `n`. `FrontierPeak` records the root of
/// one such perfect subtree, together with the subtree's height `level` (a
/// subtree at level `k` spans `2^k` leaves).
///
/// The frontier for a player is the `Vec<FrontierPeak>` stored under
/// [`DataKey::HistoryFrontier`]. Because the number of peaks is exactly the
/// popcount of the leaf count, the frontier is bounded by 32 entries for any
/// history a 32-bit index can address, and appending a leaf costs O(log n)
/// hashes instead of O(n).
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FrontierPeak {
    /// Height of this perfect subtree: it spans `2^level` leaves. Level 0 is a
    /// bare leaf hash.
    pub level: u32,
    /// Root hash of the perfect subtree (RFC 6962 `MTH` of those `2^level`
    /// consecutive leaves).
    pub hash: BytesN<32>,
}

/// Snapshot of all cross-contract peer addresses held by the progress
/// contract. Returned by [`ProgressContract::get_wiring_state`].
///
/// Each field is a [`WiringLink`] (from `scoutchain_shared_types`), matching
/// the pattern used by `registration`, `verification`, and `scout_access`.
/// This replaces the previous flat representation (issue #1412) where each
/// peer was split into separate `*_contract: Option<Address>` and `*_epoch:
/// u32` fields. The shared type makes generic tooling (scripts, off-chain
/// indexers) work uniformly across all four contracts without special-casing
/// progress.
///
/// See `docs/WIRING_REGISTRY_DESIGN.md` for the full design rationale and
/// the recommended migration path.
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct ProgressWiringState {
    /// Link to the registration contract, set via `set_registration_contract`.
    /// Required for `advance_level` to validate player existence.
    pub registration_contract: WiringLink,
    /// Link to the verification contract, set via `set_verification_contract`.
    /// Only this address may call `advance_level` (primary authorised caller).
    pub verification_contract: WiringLink,
    /// Link to the scout_access contract, set via `set_scout_access_contract`.
    /// Whitelisted as the secondary authorised caller of `advance_level` for
    /// trial-offer Level-3 advances.
    pub scout_access_contract: WiringLink,
}

impl ProgressWiringState {
    /// Returns `true` iff all three peer address slots are populated.
    /// A return value of `false` means `advance_level` may fail because at
    /// least one expected caller or dependency address is missing.
    pub fn is_fully_wired(&self) -> bool {
        self.registration_contract.is_configured()
            && self.verification_contract.is_configured()
            && self.scout_access_contract.is_configured()
    }
}

#[contracttype]
pub enum DataKey {
    /// The `Address` of the contract administrator. Set during `initialize` and
    /// updated by `accept_admin`. Required for all privileged operations.
    Admin,
    /// Proposed replacement admin. The address stored here must call
    /// `accept_admin` before `Admin` is updated.
    PendingAdmin,
    /// Boolean flag (`true`) written during `initialize`. Absence or `false`
    /// means the contract has not yet been set up; `health()` reads this key.
    Initialized,
    /// Boolean flag indicating whether the contract is currently paused.
    /// `true` blocks all state-changing operations; `false` allows them.
    /// Toggled by `pause_contract` / `unpause_contract`.
    Paused,
    /// Maps a `player_id` (`u64`) to the player's current [`ProgressLevel`].
    /// Absent until the player's first level advancement; defaults to
    /// [`ProgressLevel::Unverified`] when read.
    PlayerLevel(u64),
    /// Tracks the total number of history entries recorded for a given
    /// `player_id`. Acts as a monotonically increasing counter; the current
    /// value is also the index of the most-recent [`HistoryEntry`].
    HistoryCounter(u64),
    /// Stores a [`ProgressEntry`] for a specific `(player_id, history_index)`
    /// pair. Indices start at `1` and are assigned by [`HistoryCounter`].
    HistoryEntry(u64, u32),
    /// Legacy unbounded snapshot of a player's entire history. This key is kept
    /// for compatibility with older deployments and recovery tooling, but new
    /// writes use bounded `HistoryPage(player_id, page)` shards instead so a
    /// single key no longer grows without a hard cap.
    HistoryVec(u64),
    /// Bounded page of player history entries. A player page stores at most
    /// `HISTORY_PAGE_SIZE` chronological entries, keeping each persistent-read key
    /// bounded even if a player accumulates many resets or re-entries.
    HistoryPage(u64, u32),
    /// The `Address` of the companion verification contract. Written by
    /// `set_verification_contract` and read by `advance_level`, which uses it
    /// to gate level advances to the authorised verification caller.
    VerificationContract,
    /// The `Address` of the registration contract. Written by
    /// `set_registration_contract`; used to sync levels via `set_player_level`
    /// and to fail closed in `advance_level` / `reset_player_level` when the
    /// registration peer is not configured.
    RegistrationContract,
    /// The `Address` of the scout_access contract. Whitelisted as a secondary
    /// authorised caller of `advance_level` (for trial-offer Level-3 advances).
    ScoutAccessContract,
    /// The storage layout version this contract is currently running. Absent
    /// means version 0 — the pre-versioning layout — so a contract that has
    /// never been migrated reads as "behind the code" rather than "current".
    SchemaVersion,
    /// How far a resumable migration has progressed. Stores the highest
    /// `player_id` the cursor has already visited, so a second `migrate` call
    /// resumes instead of re-scanning from zero. Absent means "not started".
    ///
    /// Removed by `progress.purge_player_data` on the final page of a complete
    /// purge (alongside [`DataKey::HistoryCounter`]), so no per-player
    /// migration state survives erasure.
    MigrationCursor(u64),
    /// Total items rewritten by a migration across all calls. Diagnostic only:
    /// it lets an operator confirm progress across several `migrate` calls
    /// without reading the cursor's implied position.
    MigrationProcessed,
    /// The current Merkle commitment root over a player's full
    /// [`ProgressEntry`] history (an RFC 6962-style Merkle Tree Hash — see
    /// `record_progress_entry`'s doc comment for the construction). Updated
    /// on every history append alongside [`HistoryVec`]. Independently
    /// verifiable via `verify_history_proof` without trusting the RPC node
    /// that served the query — see `get_progress_root`.
    HistoryRoot(u64),
    /// Incremental Merkle commitment state for a player's history (issue
    /// #1368): the ordered list of [`FrontierPeak`]s whose levels are the set
    /// bits of the current entry count.
    ///
    /// This is the accumulator `record_progress_entry` now maintains instead
    /// of re-reading every `HistoryPage` shard and re-hashing the whole
    /// history on each append. The RFC 6962 root in [`DataKey::HistoryRoot`]
    /// remains byte-identical — it is now derived by folding these peaks
    /// instead of by recursing over the full leaf list.
    ///
    /// Absent for players whose history predates this key; the first append
    /// after an upgrade rebuilds it lazily from the existing history.
    ///
    /// Removed by `progress.purge_player_data` on the final page of a complete
    /// purge (alongside [`DataKey::HistoryCounter`]), so no per-player
    /// commitment state survives erasure. Because the key may be absent, the
    /// purge tolerates its absence rather than requiring it.
    HistoryFrontier(u64),

    /// Boolean flag (`true`) written by `open_migration_window`; absent or
    /// `false` means the migration window is closed. All `admin_seed_*`
    /// functions on this contract check this flag before writing any state.
    /// Cleared by `close_migration_window`. Stored in instance storage so it
    /// is immediately visible and requires no TTL management.
    ///
    /// Gating semantics for the history seed surface:
    /// - `admin_seed_history` requires this flag to be `true`; it returns
    ///   `MigrationWindowClosed` otherwise, so an admin cannot fabricate
    ///   approval history after launch.
    /// - `admin_finalize_history` (the Merkle-root verification gate) also
    ///   requires this flag to be `true`, and additionally requires the
    ///   window to still be open so the root check cannot be re-run against
    ///   post-migration appends.
    MigrationActive,
    /// Irreversible flag set by `close_migration_window` after the window
    /// has been closed once. If present (true), `open_migration_window`
    /// will return `MigrationWindowSealed` error. This ensures the
    /// migration window can only be opened once per contract deployment.
    ///
    /// Both `admin_seed_history` and `admin_finalize_history` fail with
    /// `MigrationWindowSealed` once this flag is set, so a sealed deployment
    /// can never accept replayed history again.
    MigrationWindowSealed,
    /// Per-player seed cursor for `admin_seed_history`: the highest history
    /// index already seeded for `player_id`. Absent means seeding for that
    /// player has not started. Re-running a seed call with the same input
    /// resumes from this cursor and is a no-op for already-seeded indices,
    /// which makes the seed surface idempotent and safely resumable after a
    /// partial failure.
    SeedHistoryCursor(u64),
    /// Per-player flag (`true`) written by `admin_finalize_history` once the
    /// recomputed Merkle root has been verified against the caller-supplied
    /// expected root. Absent means the player's replayed history has not yet
    /// been finalised. Used to reject further seeding of a finalised player
    /// and to make finalisation itself idempotent.
    SeedHistoryFinalized(u64),
    /// Per-player count of history entries written by `admin_seed_history`.
    /// Diagnostic only: lets an operator confirm replay progress across
    /// several seed calls without reading the cursor's implied position.
    SeedHistoryCount(u64),
    /// Re-wiring epoch for [`DataKey::RegistrationContract`], bumped by
    /// every `set_registration_contract` call. See
    /// `scoutchain_shared_types::WiringLink` and
    /// `docs/WIRING_REGISTRY_DESIGN.md` (issue #1041).
    RegistrationContractEpoch,
    /// Re-wiring epoch for [`DataKey::VerificationContract`], bumped by
    /// every `set_verification_contract` call.
    VerificationContractEpoch,
    /// Re-wiring epoch for [`DataKey::ScoutAccessContract`], bumped by
    /// every `set_scout_access_contract` call.
    ScoutAccessContractEpoch,
    /// The next accepted cursor for a player's paged erasure. Absent before
    /// erasure starts and after it completes.
    PurgeCursor(u64),

    /// Tombstone flag set by `registration.deregister_player` via
    /// `mark_player_erased`. Once set, all player-scoped writes are permanently
    /// blocked for this player_id. This is the push-model erasure guard —
    /// registration pushes the tombstone to each contract rather than each
    /// contract pulling from registration on every write (issue #1622).
    Erased(u64),
}
