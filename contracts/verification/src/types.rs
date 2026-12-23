use scoutchain_shared_types::sharded_index::ShardedIndexSpec;
pub use scoutchain_shared_types::{ContractHealth, WiringLink};
use soroban_sdk::{contracttype, Address, BytesN, String, Vec};

/// Convenience aggregate returned by `get_validator_activity_report`.
///
/// Bundles the data from four individual queries into one call:
/// - `get_validator`               → credentials, registered_at, active
/// - `get_validator_status`        → status
/// - `get_validator_milestone_count` → milestone_count
/// - `ValidatorPlayerCount`        → distinct_player_count (list: `get_validator_players_page`)
///
/// This is a pure read-only aggregate — no new storage or business logic.
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct ValidatorActivityReport {
    /// Validator wallet address.
    pub wallet: Address,
    /// Human-readable credential label set at registration time.
    pub credentials: String,
    /// Unix timestamp (seconds) when the validator was registered.
    pub registered_at: u64,
    /// Whether the validator is currently active.
    pub active: bool,
    /// Richer status distinguishing Active / Revoked / RevokedForCause / NotRegistered.
    pub status: ValidatorStatus,
    /// Total number of milestones approved by this validator across all players.
    pub milestone_count: u32,
    /// Number of distinct players for whom this validator has approved at least one milestone.
    pub distinct_player_count: u32,
}

// ---------------------------------------------------------------------------
// Cross-contract view types (issue #1455)
// Rather than duplicating PlayerVitals/PlayerProfile as local mirror types
// (which silently drift when registration fields change), we re-export the
// single authoritative definitions from scoutchain-shared-types.
// Previously these were local mirror types named RegPlayerVitals /
// RegPlayerProfile (referenced in issue #1014). They are now type aliases
// pointing to the shared source of truth so a field rename in shared-types
// produces a compile error here too.
// ---------------------------------------------------------------------------

/// Cross-contract view of player vitals, re-exported from scoutchain-shared-types.
/// Use this when decoding registration.get_player results in verification logic.
pub use scoutchain_shared_types::PlayerVitals as RegPlayerVitals;

/// Cross-contract view of a full player profile, re-exported from scoutchain-shared-types.
/// Use this when decoding registration.get_player results in verification logic.
pub use scoutchain_shared_types::PlayerProfile as RegPlayerProfile;

/// Richer validator status — distinguishes unregistered from revoked.
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub enum ValidatorStatus {
    NotRegistered,
    Active,
    Revoked,
    RevokedForCause,
}

#[contracttype]
#[derive(Clone, Debug)]
pub struct MilestoneWithValidatorStatus {
    /// Milestone record returned with validator status context.
    pub milestone: Milestone,
    /// Current status of the validator that approved the milestone.
    pub validator_status: ValidatorStatus,
}

/// A single verified milestone record
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct Milestone {
    /// Unique player identifier this milestone belongs to.
    pub player_id: u64,
    /// Validator wallet that approved the milestone.
    pub validator: Address,
    /// Human-readable milestone description.
    pub description: String,
    /// IPFS/Arweave CID of supporting evidence (video clip, stat sheet, etc.)
    pub evidence_hash: String,
    /// Ledger timestamp when the milestone was approved, in Unix seconds.
    pub approved_at: u64,
    /// Stellar ledger sequence at time of approval for tamper-proof auditability
    pub ledger_sequence: u32,
}

/// Validator entry in the trusted registry
#[contracttype]
#[derive(Clone, Debug)]
pub struct Validator {
    /// Validator wallet authorized to approve milestones.
    pub wallet: Address,
    /// Human-readable credential label (e.g. "UEFA B License", "Academy Director")
    pub credentials: String,
    /// Administrator-verified organizational affiliation (e.g. "FC Example Academy")
    pub affiliation: String,
    /// Ledger timestamp when the validator was registered, in Unix seconds.
    pub registered_at: u64,
    /// Whether this validator is currently authorized to approve milestones.
    pub active: bool,
    /// Optional specialization tags (e.g. "physical-stats", "identity-kyc", "match-performance").
    /// When a milestone category is provided to `approve_milestone`, only validators with a
    /// matching specialization tag can approve it. An empty Vec means the validator can approve
    /// any untagged (general-category) milestone but cannot approve tagged milestones.
    pub specializations: Vec<String>,
}

/// Entry in the global milestone index for on-chain auditability.
#[contracttype]
#[derive(Clone, Debug)]
pub struct GlobalMilestoneEntry {
    /// Unique player identifier for the indexed milestone.
    pub player_id: u64,
    /// Per-player milestone index for fetching the full milestone.
    pub milestone_index: u32,
}

/// Paginated response for global milestone index queries.
#[contracttype]
#[derive(Clone, Debug)]
pub struct GlobalMilestoneIndexPage {
    /// Page of global milestone index entries.
    pub entries: Vec<GlobalMilestoneEntry>,
    /// Total number of milestones in the global index.
    pub total: u32,
}

/// Paginated response for `get_validator_milestones_page` and the new
/// `get_validator_players_page`.
///
/// Follows the same `{ entries, total }` convention as
/// [`GlobalMilestoneIndexPage`] so callers have a consistent stop condition.
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct MilestoneRefPage {
    /// Page of milestone references, in approval order (oldest first).
    pub entries: Vec<MilestoneRef>,
    /// Total number of milestone references in the validator's list.
    pub total: u32,
}

/// Paginated response for `get_validator_players_page`.
///
/// `entries` is a page of distinct player IDs for which the validator has
/// approved at least one milestone; `total` is the size of the full list.
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct ValidatorPlayersPage {
    /// Page of distinct player IDs, in order of first approval.
    pub entries: Vec<u64>,
    /// Total number of distinct players in the validator's list.
    pub total: u32,
}

/// A player-initiated dispute for a milestone.
///
/// Disputes are keyed by `(player_id, milestone_index, round)` (see
/// `DataKey::MilestoneDispute`). Round 0 is the first filing; after
/// resolution a new round may be opened once the reopen cooldown elapses,
/// up to `MAX_DISPUTE_ROUNDS`. Getters that omit an explicit round return
/// the latest round recorded in `DataKey::DisputeRound`.
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct MilestoneDispute {
    /// Unique player identifier for the disputed milestone.
    pub player_id: u64,
    /// Per-player milestone index being disputed.
    pub milestone_index: u32,
    /// Dispute round for this milestone (0 = first filing).
    pub round: u32,
    /// Player-provided dispute reason.
    pub reason: String,
    /// Ledger timestamp when the dispute was opened, in Unix seconds.
    pub disputed_at: u64,
    /// Whether the dispute has been resolved.
    pub resolved: bool,
    /// Whether the dispute was upheld when resolved.
    pub upheld: bool,
    /// Unix timestamp when the dispute was resolved (`0` while open).
    /// Used to enforce the re-dispute cooldown.
    pub resolved_at: u64,
    /// Impact score supplied when the dispute was filed.
    pub impact_score: u32,
    /// Whether this dispute requires a jury vote (impact_score >= jury threshold at filing time).
    pub jury_required: bool,
    /// Minimum votes required for a jury outcome (snapshotted at filing time).
    pub quorum: u32,
    /// Unix timestamp when the voting window closes (snapshotted at filing time).
    pub voting_deadline: u64,
    /// Number of votes cast in favour of upholding the dispute.
    pub votes_for: u32,
    /// Number of votes cast against upholding the dispute.
    pub votes_against: u32,
    /// Unix timestamp snapshotted at filing time (#1375).
    /// Only validators whose `registered_at < jury_eligibility_cutoff` may vote,
    /// preventing a compromised admin from registering new validators mid-vote
    /// to control the outcome.
    pub jury_eligibility_cutoff: u64,
    /// Affiliation of the validator who originally approved the disputed milestone,
    /// snapshotted at filing time (#1375). Validators with the same affiliation are
    /// excluded from voting to prevent colleagues from protecting each other.
    pub approver_affiliation: String,
}

/// Admin-configurable jury parameters for high-impact milestone disputes.
/// Defaults: impact_threshold = 100, quorum = 3, voting_window_secs = 604800 (7 days).
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct JuryConfig {
    /// Minimum impact score for a dispute to require jury resolution.
    pub impact_threshold: u32,
    /// Minimum number of distinct validator votes required for a jury outcome.
    pub quorum: u32,
    /// Duration in seconds from filing during which validators may vote.
    pub voting_window_secs: u64,
}

/// A single validator vote on a jury-required dispute.
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct DisputeVote {
    /// Validator wallet that cast this vote.
    pub validator: Address,
    /// Whether the validator voted to uphold the dispute.
    pub for_upheld: bool,
    /// Unix timestamp when the vote was cast.
    pub voted_at: u64,
}

/// A lightweight reference to a milestone (player + index).
/// Stored in `DataKey::ValidatorMilestones` as a compact per-validator index.
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct MilestoneRef {
    /// Unique player identifier for the referenced milestone.
    pub player_id: u64,
    /// Per-player milestone index.
    pub milestone_index: u32,
}

/// Off-chain signed milestone attestation (issue #703, enhanced in #1381).
///
/// Canonical signed message (domain-separated):
/// `ATTESTATION_DOMAIN || contract_id || network_id || validator_wallet
///  || player_id_be || description_bytes || evidence_hash_bytes || nonce_be
///  || expires_at_be`
///
/// Field rationale:
/// - `validator_wallet`: binds the claim to a registry identity; after signature
///   verification against that wallet's registered pubkey, this is the sole
///   source of attribution (never a separate caller-supplied Address).
/// - `player_id` / `description` / `evidence_hash`: exact claim being attested.
/// - `nonce`: replay-protection within a bounded 256-nonce sliding window
///   (see `DataKey::AttestationNonceBase` / `AttestationNonceBitmap`).
/// - `expires_at`: Unix timestamp (seconds) after which the attestation is
///   rejected. Bounds the replay window for an off-chain signature that may be
///   intercepted before it reaches a relayer.
/// - `contract_id` + `network_id`: prevent cross-deployment / cross-network replay.
#[contracttype]
#[derive(Clone, Debug)]
pub struct MilestoneAttestation {
    /// Validator whose registered attestation key must have signed this payload.
    pub validator_wallet: Address,
    /// Player receiving the milestone.
    pub player_id: u64,
    /// Human-readable milestone description.
    pub description: String,
    /// IPFS/Arweave CID of supporting evidence.
    pub evidence_hash: String,
    /// Monotonic per-validator nonce within a bounded window (see below).
    /// Replaces the previous strictly-increasing check; the contract now
    /// maintains a 256-bit bitmap (`AttestationNonceBitmap`) starting at
    /// `AttestationNonceBase`, allowing nonces within a sliding window while
    /// still rejecting replays.
    pub nonce: u64,
    /// Unix timestamp (seconds, ledger time) after which this attestation is
    /// no longer accepted. Must be > `env.ledger().timestamp()` at submission
    /// and <= `timestamp + MAX_ATTESTATION_FUTURE_TOLERANCE_SECS`.
    pub expires_at: u64,
    /// Must equal `env.current_contract_address()` at verification time.
    pub contract_id: Address,
    /// Must equal `env.ledger().network_id()` at verification time.
    pub network_id: BytesN<32>,
}

/// Bounded, fixed-size accumulator for a k-of-n milestone attestation claim
/// (issue: threshold milestone approval). Keyed by canonical claim identity
/// (player_id, evidence_hash) — description text is intentionally excluded
/// from the *identity* key, but every vote in a round must still commit to
/// the same `description_hash` (issue #1397). The first voter of each round
/// sets both `description` and `description_hash`; later mismatches are
/// rejected with `DescriptionMismatch`.
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct PendingMilestoneClaim {
    pub player_id: u64,
    pub evidence_hash: String,
    /// Description locked in by the first attestation of this (player_id,
    /// evidence_hash, round). Later voters must supply a description whose
    /// sha256 equals `description_hash`; the stored text is not overwritten.
    pub description: String,
    /// `sha256(description)` locked by the first voter of the current round.
    pub description_hash: BytesN<32>,
    /// Distinct, currently-valid active-validator votes accumulated so far
    /// in this round.
    pub vote_count: u32,
    /// Bumped on every voting-window expiry. Prior-round vote keys are
    /// deleted via `voters` (issue #1398) rather than left to TTL alone.
    pub round: u32,
    /// Ledger timestamp (Unix seconds) this round started.
    pub created_at: u64,
    /// Threshold snapshotted when this round started, so an admin changing
    /// the global threshold mid-vote cannot retroactively fast-track or
    /// invalidate an in-flight claim.
    pub threshold: u32,
    /// Wallets that voted in the current round (bounded by `threshold` ≤
    /// `MAX_VALIDATORS`). Enables O(threshold) cleanup on expiry / prune.
    pub voters: Vec<Address>,
}

/// Reference to one of a validator's currently-open pending-claim votes.
/// Stored (bounded, capped) under `DataKey::ValidatorPendingVotes` purely so
/// `revoke_validator` can find and retract this validator's contribution to
/// any still-pending claim without an unbounded storage scan.
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct PendingVoteRef {
    pub player_id: u64,
    pub evidence_hash: String,
    pub round: u32,
}

/// Result of `attest_milestone` — whether this vote just crossed threshold.
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub enum AttestationStatus {
    /// Vote recorded; still short of threshold. Payload is the new vote count.
    Pending(u32),
    /// This vote reached threshold; the milestone was committed and
    /// `progress.advance_level` was invoked. Payload is the milestone index.
    Committed(u32),
}

/// Severity level for a validator revocation.
///
/// Passed explicitly to `revoke_validator` instead of inferring severity from
/// free-text string content.  `Routine` leaves prior milestone approvals
/// untouched; `ForCause` triggers a cascade sweep that flags every milestone
/// the validator previously approved as `MilestonePendingReReview`.
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub enum RevocationSeverity {
    /// Routine deactivation — no cascade flag sweep triggered.
    Routine,
    /// For-cause revocation — every previously-approved milestone is flagged
    /// `MilestonePendingReReview` so scouts and indexers can identify affected
    /// records.
    ForCause,
}

/// Persisted record of a validator revocation (stored under
/// `DataKey::RevocationRecord(wallet)`).
///
/// Retains the severity, human-readable reason, ledger timestamp, and the
/// admin address that performed the revocation for audit purposes.
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct RevocationRecord {
    /// Severity of this revocation.
    pub severity: RevocationSeverity,
    /// Human-readable reason supplied by the admin (may be empty).
    pub reason: String,
    /// Unix timestamp (seconds) when the revocation occurred.
    pub revoked_at: u64,
    /// Admin address that performed the revocation.
    pub admin: Address,
}

/// Operator-facing snapshot of whether the configured k-of-n milestone
/// threshold is reachable given the current active validator set.
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct MilestoneThresholdStatus {
    /// Current global milestone approval threshold.
    pub threshold: u32,
    /// Current `ActiveValidatorCount`.
    pub active_validator_count: u32,
    /// `true` iff `active_validator_count >= threshold`.
    pub reachable: bool,
}

#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct DiversityConfig {
    pub required_distinct_affiliations: u32,
    pub starting_milestone_index: u32,
}

#[contracttype]
pub enum DataKey {
    Admin,
    /// Proposed replacement admin awaiting acceptance by that address.
    PendingAdmin,
    Initialized,
    Paused,
    /// Function-scoped pause flag for approve_milestone (independent of whole-contract Paused)
    PausedApproveMilestone,
    ProgressContract,
    ProgressContractSet,
    Validator(Address),
    MilestoneCounter(u64),
    Milestone(u64, u32),
    ValidatorMilestoneCount(Address),
    /// Number of milestones a single validator has approved for one player.
    /// Caps how much a single validator can advance one player, so approval
    /// power cannot be concentrated in one validator's hands.
    ValidatorPlayerMilestoneCount(Address, u64),
    ValidatorVector,
    TotalMilestoneCount,
    /// Exact platform-wide milestone count as `u64` (#1454). Absent on
    /// contracts upgraded from earlier versions until the next approval.
    TotalMilestoneCountU64,
    /// Reserved legacy key for the pre-ring global milestone index. New reads
    /// and writes use `GlobalMilestoneWriteHead` + `GlobalMilestoneSlot(slot)`.
    GlobalMilestoneIndex,
    /// Write position of the ring-buffer global milestone index, in instance
    /// storage. Counts up from 0 until the buffer first fills, then stays in
    /// `[MAX_GLOBAL_MILESTONE_INDEX, 2 * MAX_GLOBAL_MILESTONE_INDEX)` so it can
    /// never overflow (#1454). `head % MAX` is always the next slot to write.
    GlobalMilestoneWriteHead,
    /// One slot of the ring-buffer global milestone index, stored in
    /// **persistent** storage (not instance) so individual slots have
    /// per-key TTL management and the hot instance-storage entry does not
    /// balloon with each slot write.
    ///
    /// `slot_index = write_head % MAX_GLOBAL_MILESTONE_INDEX`
    GlobalMilestoneSlot(u32),
    /// Persistent config for diversity-gated milestone advancement
    DiversityConfig,
    /// Persistent index: player_id → Vec<String> distinct affiliations that have contributed milestones
    PlayerAffiliations(u64),
    /// Persistent index: validator wallet → Vec<u64> of distinct player_ids
    /// for which that validator has approved at least one milestone.
    /// Updated on every `approve_milestone` call (duplicates are skipped).
    ValidatorPlayers(Address),
    /// Latest dispute round for `(player_id, milestone_index)`. Absent when
    /// the milestone has never been disputed. Getters that omit an explicit
    /// round read this key and then load `MilestoneDispute(player, idx, round)`.
    DisputeRound(u64, u32),
    /// Dispute record keyed by `(player_id, milestone_index, round)`.
    MilestoneDispute(u64, u32, u32),
    /// Count of currently-unresolved disputes filed by this player
    /// (anti-spam cap — see `MAX_OPEN_DISPUTES_PER_PLAYER`).
    PlayerOpenDisputeCount(u64),
    ActiveValidatorCount,
    TotalValidatorCount,
    /// Evidence hash → (player_id, milestone_index) for global uniqueness and usage lookup.
    EvidenceUsed(String),
    /// Chunked per-validator milestone index metadata.
    ValidatorMilestonesMeta(Address),
    /// Chunked per-validator milestone index shard.
    ValidatorMilestonesShard(Address, u32),
    /// Chunked per-validator milestone index member position.
    ValidatorMilestonesPos(Address, u64, u32),
    ActiveDisputesCount,
    ValidatorRevokedForCause(Address),
    /// Per-player list of milestone indices that have been disputed.
    /// player_id → Vec<u32> of milestone_index values.
    /// Updated on `dispute_milestone`.
    PlayerDisputes(u64),
    /// Persistent global index of currently-unresolved
    /// `(player_id, milestone_index, round)` triples.
    /// Populated on `dispute_milestone`, pruned on `resolve_dispute` / `tally_dispute`.
    /// Exposed via `list_disputes_page(offset, limit)`.
    OpenDisputeIndex,

    // ── Registration cooldown ──
    /// Last registration timestamp for a validator wallet (Unix seconds).
    /// Set by `register_validator` and read to enforce the per-caller cooldown.
    ValidatorRegLastSent(Address),
    /// Platform-wide validator registration cooldown in seconds.
    /// 0 disables the cooldown. Configurable by admin via `set_reg_cooldown`.
    ///
    /// The `u64` payload is a dummy discriminator: it is always `0` and carries
    /// no meaning. Do NOT "clean it up" into a unit variant or change the `0`.
    /// The serialized storage key is the variant tuple
    /// `[Symbol("RegCooldownSecs"), U64(0)]`, so any change to the shape or
    /// value produces a different key and orphans the cooldown already stored
    /// on deployed contracts (reads would silently fall back to the default).
    /// Pinned by the `reg_cooldown_storage_key_is_pinned` test.
    RegCooldownSecs(u64),
    /// Minimum distinct validator regions required for Level-2/3 advances.
    MinRegionQuorum,
    /// Validator wallet → registered ed25519 public key (32 bytes) for
    /// off-chain milestone attestation verification.
    AttestationKey(Address),
    /// Reverse index: attestation pubkey → validator wallet. Used so identity
    /// is derived from the verified key, not from a caller-supplied Address.
    AttestationKeyOwner(BytesN<32>),
    /// Per-validator monotonic nonce for relayed attestation replay protection.
    /// Stores the last successfully consumed nonce (starts absent → treat as 0).
    AttestationNonce(Address),
    /// Bounded nonce-window base for attestation replay protection (issue #1381).
    /// Stores the lowest nonce still trackable in the sliding window.
    AttestationNonceBase(Address),
    /// 256-bit replay-protection bitmap for attestation nonces (issue #1381).
    /// Bit `i` set ⇒ nonce `base + i` has been consumed.  32 bytes = 256 bits.
    AttestationNonceBitmap(Address),

    // ── k-of-n threshold milestone attestation ──
    /// Pending (sub-threshold) milestone attestation accumulator, keyed by
    /// the canonical claim identity (player_id, evidence_hash). See
    /// `attest_milestone`.
    PendingMilestoneClaim(u64, String),
    /// One validator's vote on a specific (player_id, evidence_hash, round).
    /// `round` is bumped whenever a sub-threshold claim expires, which makes
    /// every vote cast in a prior round unreachable without needing to
    /// delete or enumerate it — see `attest_milestone` for the expiry
    /// mechanism.
    PendingMilestoneVote(u64, String, u32, Address),
    /// Bounded list (capped at MAX_PENDING_VOTES_PER_VALIDATOR) of claims a
    /// validator currently has an open, uncommitted, unexpired vote on. Used
    /// solely so `revoke_validator` can retroactively invalidate that
    /// validator's contribution to any still-pending claim without an
    /// unbounded storage scan.
    ValidatorPendingVotes(Address),
    /// k-of-n distinct-active-validator threshold required before a
    /// milestone claim accumulated via `attest_milestone` is committed.
    /// Defaults to 1 — see `get_milestone_threshold`.
    MilestoneApprovalThreshold,
    /// Voting window (seconds) within which `threshold` distinct votes must
    /// accumulate before a claim expires. See `get_voting_window_secs`.
    AttestationVotingWindowSecs,
    /// Complete set of validator wallets that co-attested a committed
    /// threshold milestone, keyed by (player_id, milestone_index).
    /// Populated at commit time; used by cascade sweep, per-validator
    /// caps, dispute conflict-of-interest, and activity reports.
    MilestoneAttestors(u64, u32),

    // ── Registration cross-contract (issue #1014) ──
    /// Address of the registration contract used to verify wallet↔player_id binding.
    RegistrationContract,
    /// Whether `RegistrationContract` has been set at least once.
    RegistrationContractSet,

    /// Boolean flag (`true`) written by `open_migration_window`; absent or
    /// `false` means the migration window is closed. All `admin_seed_*`
    /// functions on this contract check this flag before writing any state.
    /// Cleared by `close_migration_window`. Stored in instance storage.
    MigrationActive,
    /// Irreversible flag set by `close_migration_window` after the window
    /// has been closed once. If present (true), `open_migration_window`
    /// will return `MigrationWindowSealed` error. This ensures the
    /// migration window can only be opened once per contract deployment.
    MigrationWindowSealed,

    // ── Wiring epochs (issue #1041) ──
    /// Re-wiring epoch for `DataKey::ProgressContract`, bumped by every
    /// `set_progress_contract` / `update_progress_contract` call. See
    /// `scoutchain_shared_types::WiringLink` and
    /// `docs/WIRING_REGISTRY_DESIGN.md`.
    ProgressContractEpoch,
    /// Re-wiring epoch for `DataKey::RegistrationContract`, bumped by every
    /// `set_registration_contract` / `update_registration_contract` call.
    RegistrationContractEpoch,

    // ── Jury escalation system (issue #1036) ──
    /// Admin-configurable jury parameters stored in instance storage.
    /// Defaults: impact_threshold=100, quorum=3, voting_window_secs=604800.
    JuryConfig,
    /// Individual validator vote on a jury-required dispute.
    /// Keyed by (player_id, milestone_index, round, validator_wallet).
    DisputeVote(u64, u32, u32, Address),
    /// Running vote count for a dispute, keyed by (player_id, milestone_index, round).
    /// Provides an O(1) count without scanning individual DisputeVote entries.
    DisputeVoteCount(u64, u32, u32),

    // ── Validator revocation cascade re-review (issue #1039) ──
    /// Persisted `RevocationRecord` for a revoked validator wallet.
    /// Keyed by validator wallet address.
    RevocationRecord(Address),
    /// Legacy per-milestone pending-re-review flag. New cascades use the
    /// validator-scoped pages below so a bounded batch does not exceed the
    /// network's per-transaction ledger-write limit; readers retain support
    /// for this key for state written by an earlier implementation.
    MilestonePendingReReview(u64, u32),
    /// Sharded pending-re-review flags for one revoked validator. Each page
    /// contains compact `(player_id, milestone_index)` references.
    MilestonePendingReReviewPage(Address, u32),
    /// Number of pending-re-review references stored for one revoked validator.
    MilestonePendingReReviewCount(Address),
    /// Continuation cursor for a bounded for-cause cascade sweep.
    /// Stores the raw item offset into the sharded `ValidatorMilestones` index
    /// from which the next `continue_revocation_cascade` call should resume.
    /// Absent when no cascade is in progress or when the sweep is complete.
    RevocationCascadeCursor(Address),
    /// Prior `RevocationRecord` entries preserved when a Routine revocation
    /// is escalated to ForCause (issue #1393). The current record remains
    /// under `RevocationRecord(wallet)`; this list holds superseded ones so
    /// the original reason/timestamp are never silently lost.
    RevocationHistory(Address),
    /// Start timestamp of the current per-(validator, player) cap window
    /// (issue #1615). Absent for counts written before windows existed.
    ValidatorPlayerWindowStart(Address, u64),
    /// The next accepted cursor for a player's paged erasure. Absent before
    /// erasure starts and after it completes.
    PurgeCursor(u64),

    /// Tombstone flag set by `registration.deregister_player` via
    /// `mark_player_erased`. Once set, all player-scoped writes are permanently
    /// blocked for this player_id. This is the push-model erasure guard —
    /// registration pushes the tombstone to each contract rather than each
    /// contract pulling from registration on every write (issue #1622).
    Erased(u64),
    /// O(1) distinct-player counter for a validator, mirroring the length of
    /// `ValidatorPlayers(validator)`. Read by `get_validator_activity_report`.
    ValidatorPlayerCount(Address),

    // ── Migration replay seed surface (issue #1038) ──
    /// Per-player seed cursor recording how many milestone slots have been
    /// seeded for `player_id` via `admin_seed_milestone`. Used to make seeding
    /// idempotent and resumable: a re-run of the same seed call for an index
    /// already recorded here is a no-op rather than a duplicate write.
    SeedMilestoneCursor(u64),
    /// Per-`(player_id, milestone_index)` seed cursor recording how many
    /// dispute rounds have been seeded for that milestone via
    /// `admin_seed_dispute`. Mirrors `SeedMilestoneCursor` for the dispute
    /// surface so re-running a seed call is a no-op.
    SeedDisputeCursor(u64, u32),
    /// Marker written once a milestone has been seeded through the migration
    /// surface. Distinguishes seeded records from live-approved ones for
    /// auditability without changing the `Milestone` storage shape.
    SeedMilestoneMarker(u64, u32),
}

/// Snapshot of both cross-contract peer address pointers held by the
/// verification contract, each with its address and re-wiring epoch.
/// Returned by [`VerificationContract::get_wiring_state`].
///
/// See `docs/WIRING_REGISTRY_DESIGN.md` for the full cross-contract picture
/// and `scoutchain_shared_types::WiringLink` for what `epoch` means.
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct VerificationWiringState {
    /// Peer link to the progress contract. Set via `set_progress_contract`
    /// (first call only — see `DataKey::ProgressContractSet`) or
    /// `update_progress_contract` (any subsequent call). Only this address
    /// may be the target of `advance_level` cross-calls from
    /// `approve_milestone` / `attest_milestone`.
    pub progress_contract: WiringLink,
    /// Peer link to the registration contract. Set via
    /// `set_registration_contract` (first call only — see
    /// `DataKey::RegistrationContractSet`) or `update_registration_contract`.
    /// Used by `dispute_milestone` to verify wallet↔player_id binding.
    pub registration_contract: WiringLink,
}

impl VerificationWiringState {
    /// Returns `true` iff both peer links are configured.
    pub fn is_fully_wired(&self) -> bool {
        self.progress_contract.is_configured() && self.registration_contract.is_configured()
    }
}

/// Composite input for [`VerificationContract::admin_seed_milestone`]
/// (issue #1038).
///
/// Bundles the full on-chain shape of a milestone so a single admin call can
/// reconstruct `Milestone`, the `EvidenceUsed` uniqueness index,
/// `MilestoneCounter`, the global milestone index, and the per-validator
/// indexes. The seed entrypoint is gated by `DataKey::MigrationActive` and
/// permanently sealed by `DataKey::MigrationWindowSealed` once the migration
/// window is closed, so it cannot be used post-launch to fabricate history.
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct SeedMilestoneInput {
    /// Unique player identifier this milestone belongs to.
    pub player_id: u64,
    /// Per-player milestone index being seeded (must be contiguous from 0).
    pub milestone_index: u32,
    /// Validator wallet that approved the milestone.
    pub validator: Address,
    /// Human-readable milestone description.
    pub description: String,
    /// IPFS/Arweave CID of supporting evidence (globally unique).
    pub evidence_hash: String,
    /// Ledger timestamp when the milestone was approved, in Unix seconds.
    pub approved_at: u64,
    /// Stellar ledger sequence at time of approval.
    pub ledger_sequence: u32,
}

/// Composite input for [`VerificationContract::admin_seed_dispute`]
/// (issue #1038).
///
/// Reconstructs a `MilestoneDispute` record plus the derived indexes
/// (`DisputeRound`, `PlayerDisputes`, `OpenDisputeIndex`,
/// `PlayerOpenDisputeCount`, `ActiveDisputesCount`). Gated by
/// `DataKey::MigrationActive` exactly like `admin_seed_milestone`.
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct SeedDisputeInput {
    /// Unique player identifier for the disputed milestone.
    pub player_id: u64,
    /// Per-player milestone index being disputed.
    pub milestone_index: u32,
    /// Dispute round for this milestone (0 = first filing).
    pub round: u32,
    /// Player-provided dispute reason.
    pub reason: String,
    /// Ledger timestamp when the dispute was opened, in Unix seconds.
    pub disputed_at: u64,
    /// Whether the dispute has been resolved.
    pub resolved: bool,
    /// Whether the dispute was upheld when resolved.
    pub upheld: bool,
    /// Unix timestamp when the dispute was resolved (`0` while open).
    pub resolved_at: u64,
    /// Impact score supplied when the dispute was filed.
    pub impact_score: u32,
    /// Whether this dispute requires a jury vote.
    pub jury_required: bool,
    /// Minimum votes required for a jury outcome.
    pub quorum: u32,
    /// Unix timestamp when the voting window closes.
    pub voting_deadline: u64,
    /// Number of votes cast in favour of upholding the dispute.
    pub votes_for: u32,
    /// Number of votes cast against upholding the dispute.
    pub votes_against: u32,
    /// Unix timestamp snapshotted at filing time (#1375).
    pub jury_eligibility_cutoff: u64,
    /// Affiliation of the validator who originally approved the milestone.
    pub approver_affiliation: String,
}

/// Compile-time protocol limits exposed to clients by
/// [`VerificationContract::get_limits`] so UIs can pre-validate input
/// instead of copying constants from source.
///
/// Strictly compile-time constants: configurable values (milestone
/// threshold, voting window, jury config) have their own getters and are
/// deliberately not included here.
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct VerificationLimits {
    pub max_validators: u32,
    pub max_milestones_per_player_val: u32,
    pub max_global_milestone_index: u32,
    pub min_credentials_len: u32,
    pub max_credentials_len: u32,
    pub max_description_len: u32,
    pub max_specializations: u32,
    pub max_specialization_tag_len: u32,
    pub max_pending_votes_per_val: u32,
    pub max_dispute_rounds: u32,
    pub dispute_reopen_cooldown_secs: u64,
    pub max_open_disputes_per_player: u32,
    pub min_voting_window_secs: u64,
    pub max_voting_window_secs: u64,
    pub min_jury_window_secs: u64,
    pub max_jury_window_secs: u64,
    pub max_attest_future_skew_secs: u64,
}

/// Sharded-index mapping for `ValidatorMilestones(wallet)`.
pub struct ValidatorMilestonesIndex;

impl ShardedIndexSpec for ValidatorMilestonesIndex {
    type Key = DataKey;
    type Id = Address;
    type Item = MilestoneRef;

    fn meta_key(wallet: &Address) -> DataKey {
        DataKey::ValidatorMilestonesMeta(wallet.clone())
    }

    fn shard_key(wallet: &Address, shard: u32) -> DataKey {
        DataKey::ValidatorMilestonesShard(wallet.clone(), shard)
    }

    fn pos_key(wallet: &Address, item: &MilestoneRef) -> DataKey {
        DataKey::ValidatorMilestonesPos(
            wallet.clone(),
            item.player_id,
            item.milestone_index,
        )
    }
}
