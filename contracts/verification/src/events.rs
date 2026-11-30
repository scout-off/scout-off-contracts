// Events not yet migrated to #[contractevent] keep the legacy
// `env.events().publish` call so their wire format (topics and positional
// data) stays unchanged for indexers.
#![allow(deprecated)]

use crate::types::DiversityConfig;
use soroban_sdk::{contractevent, Address, BytesN, Env, String, Symbol};

pub const CONTRACT_UPGRADED: &str = "contract_upgraded";
pub const MIGRATION_WINDOW_OPENED: &str = "migration_window_opened";
pub const MIGRATION_WINDOW_CLOSED: &str = "migration_window_closed";
pub const MILESTONE_THRESHOLD_UPDATED: &str = "milestone_threshold_updated";
pub const MILESTONE_THRESHOLD_UNREACHABLE: &str = "milestone_threshold_unreachable";
pub const JURY_CONFIG_UPDATED: &str = "jury_config_updated";
pub const DIVERSITY_CONFIG_UPDATED: &str = "diversity_config_updated";
pub const MIN_REGION_QUORUM_UPDATED: &str = "min_region_quorum_updated";
pub const VOTING_WINDOW_SECS_UPDATED: &str = "voting_window_secs_updated";
pub const REG_COOLDOWN_UPDATED: &str = "reg_cooldown_updated";

// ── Typed contract events (issue #1370) ──────────────────────────────────────

/// Emitted by `initialize` / `__constructor`.
#[contractevent]
pub struct ContractInitialized {
    #[topic]
    pub admin: Address,
}

/// Emitted by `approve_milestone` and `attest_milestone` (threshold commit).
#[contractevent]
pub struct MilestoneApproved {
    #[topic]
    pub validator: Address,
    pub player_id: u64,
    pub milestone_index: u32,
    pub description: String,
    pub evidence_hash: String,
}

/// Emitted by `register_validator`.
#[contractevent]
pub struct ValidatorRegistered {
    #[topic]
    pub wallet: Address,
    pub credentials: String,
}

/// Emitted by `revoke_validator` (routine).
#[contractevent]
pub struct ValidatorRevoked {
    #[topic]
    pub admin: Address,
    pub wallet: Address,
    pub reason: String,
}

/// Emitted by `revoke_validator` (for-cause).
#[contractevent]
pub struct ValidatorRevokedForCause {
    #[topic]
    pub admin: Address,
    pub wallet: Address,
    pub reason: String,
}

/// Emitted by `restore_validator`.
#[contractevent]
pub struct ValidatorRestored {
    #[topic]
    pub admin: Address,
    pub wallet: Address,
}

/// Emitted by `set_validator_specializations`; `new` replaces the validator's
/// tag list and `old` is kept for audit history. Data is published as the
/// tuple `(wallet, old, new)` documented in docs/EVENT_REFERENCE.md.
#[contractevent(topics = ["validator_specialization_updated"], data_format = "vec")]
pub struct ValidatorSpecializationUpdated {
    #[topic]
    pub admin: Address,
    pub wallet: Address,
    pub old: soroban_sdk::Vec<String>,
    pub new: soroban_sdk::Vec<String>,
}

/// Emitted by `transfer_validator`.
#[contractevent]
pub struct ValidatorTransferred {
    #[topic]
    pub admin: Address,
    pub old_wallet: Address,
    pub new_wallet: Address,
}

/// Emitted by `pause_contract`.
#[contractevent]
pub struct ContractPaused {
    #[topic]
    pub admin: Address,
}

/// Emitted by `unpause_contract`.
#[contractevent]
pub struct ContractUnpaused {
    #[topic]
    pub admin: Address,
}

/// Emitted by `pause_approve_milestone`.
#[contractevent]
pub struct ApproveMilestonePaused {
    #[topic]
    pub admin: Address,
}

/// Emitted by `unpause_approve_milestone`.
#[contractevent]
pub struct ApproveMilestoneUnpaused {
    #[topic]
    pub admin: Address,
}

/// Emitted by `set_progress_contract`.
#[contractevent]
pub struct ProgressContractUpdated {
    #[topic]
    pub admin: Address,
    pub progress_contract: Address,
}

/// Emitted by every `set_*_contract` wiring call.
#[contractevent]
pub struct WiringUpdated {
    #[topic]
    pub admin: Address,
    #[topic]
    pub link: soroban_sdk::Symbol,
    pub new_address: Address,
    pub new_epoch: u32,
}

/// Emitted by `dispute_milestone`.
#[contractevent]
pub struct MilestoneDisputed {
    #[topic]
    pub player_wallet: Address,
    pub player_id: u64,
    pub milestone_index: u32,
    pub reason: String,
}

/// Emitted by `resolve_dispute`.
#[contractevent]
pub struct DisputeResolved {
    #[topic]
    pub admin: Address,
    pub player_id: u64,
    pub milestone_index: u32,
    pub upheld: bool,
}

/// Emitted when level advancement is skipped (player already at max).
#[contractevent]
pub struct LevelAdvancementSkipped {
    #[topic]
    pub player_id: u64,
    pub reason: String,
}

/// Emitted when progress contract address is not set.
#[contractevent]
pub struct ProgressContractNotSet {
    #[topic]
    pub player_id: u64,
}

/// Emitted on every accepted `attest_milestone` vote.
#[contractevent]
pub struct AttestationRecorded {
    #[topic]
    pub validator: Address,
    pub player_id: u64,
    pub evidence_hash: String,
    pub vote_count: u32,
    pub threshold: u32,
    pub description_hash: BytesN<32>,
}

/// Emitted when a sub-threshold claim's voting window expires.
#[contractevent]
pub struct AttestationWindowExpired {
    #[topic]
    pub player_id: u64,
    pub evidence_hash: String,
    pub new_round: u32,
}

/// Emitted when a revoked validator's pending votes are invalidated.
#[contractevent(topics = ["validator_votes_invalidated"])]
pub struct ValidatorPendingVotesInvalidated {
    #[topic]
    pub admin: Address,
    pub wallet: Address,
    pub invalidated_count: u32,
}

/// Emitted when a revocation leaves an open k-of-n claim with a snapshotted
/// threshold above the active validator count, so the round is aborted and
/// its votes discarded (issue #1613). The evidence can then be re-attested.
#[contractevent]
pub struct AttestationRoundAborted {
    #[topic]
    pub player_id: u64,
    pub evidence_hash: String,
    pub round: u32,
    pub threshold: u32,
    pub active_count: u32,
}

/// Emitted when progress cross-contract call fails (diagnostic stream only).
#[contractevent]
pub struct ProgressCallFailed {
    #[topic]
    pub player_id: u64,
    pub error_code: u32,
}

/// Emitted by `restore_validator_record`.
#[contractevent]
pub struct ValidatorRecordRestored {
    #[topic]
    pub admin: Address,
    pub wallet: Address,
}

/// Emitted by `restore_milestone_record`.
#[contractevent]
pub struct MilestoneRecordRestored {
    #[topic]
    pub admin: Address,
    pub player_id: u64,
    pub index: u32,
}

/// Emitted for each milestone flagged during a for-cause revocation cascade.
#[contractevent]
pub struct MilestoneFlaggedForRereview {
    #[topic]
    pub validator: Address,
    pub player_id: u64,
    pub milestone_index: u32,
}

/// Emitted when a re-review flag is cleared.
#[contractevent]
pub struct MilestoneFlagCleared {
    #[topic]
    pub reviewer: Address,
    pub player_id: u64,
    pub milestone_index: u32,
}

/// Emitted when a for-cause cascade sweep completes.
#[contractevent]
pub struct RevocationCascadeComplete {
    #[topic]
    pub validator: Address,
    pub total_flagged: u32,
}

/// Emitted when a cascade sweep reaches per-call limit and a cursor is stored.
#[contractevent]
pub struct RevocationCascadeContinued {
    #[topic]
    pub validator: Address,
    pub next_cursor: u32,
    pub flagged_this_call: u32,
}

/// Emitted by `propose_admin`.
#[contractevent]
pub struct AdminTransferProposed {
    #[topic]
    pub old_admin: Address,
    pub new_admin: Address,
}

/// Emitted by `accept_admin`.
#[contractevent]
pub struct AdminTransferred {
    #[topic]
    pub old_admin: Address,
    pub new_admin: Address,
}

/// Emitted when a validator casts a vote on a jury-required dispute.
#[contractevent]
pub struct DisputeVoteCast {
    #[topic]
    pub validator: Address,
    pub player_id: u64,
    pub milestone_index: u32,
    pub for_upheld: bool,
}

/// Emitted when a jury-required dispute is tallied and resolved.
#[contractevent]
pub struct DisputeTallied {
    #[topic]
    pub player_id: u64,
    pub milestone_index: u32,
    pub upheld: bool,
    pub votes_for: u32,
    pub votes_against: u32,
}

/// Emitted by `purge_player_data` (GDPR erasure, issue #1373).
#[contractevent]
pub struct PlayerDataPurged {
    #[topic]
    pub admin: Address,
    pub player_id: u64,
    pub entries_removed: u32,
    pub more: bool,
}

// ── Emit helpers ─────────────────────────────────────────────────────────────

pub fn contract_initialized(env: &Env, admin: &Address) {
    ContractInitialized {
        admin: admin.clone(),
    }
    .publish(env);
}

pub fn milestone_approved(
    env: &Env,
    player_id: u64,
    validator: &Address,
    milestone_index: u32,
    description: &String,
    evidence_hash: &String,
) {
    MilestoneApproved {
        validator: validator.clone(),
        player_id,
        milestone_index,
        description: description.clone(),
        evidence_hash: evidence_hash.clone(),
    }
    .publish(env);
}

pub fn validator_registered(env: &Env, wallet: &Address, credentials: &String) {
    ValidatorRegistered {
        wallet: wallet.clone(),
        credentials: credentials.clone(),
    }
    .publish(env);
}

/// topics: (event_name, wallet)  data: (public_key, rotated_from)
pub fn attestation_key_registered(
    env: &Env,
    wallet: &Address,
    public_key: &soroban_sdk::BytesN<32>,
    rotated_from: &Option<soroban_sdk::BytesN<32>>,
) {
    env.events().publish(
        (
            Symbol::new(env, "attestation_key_registered"),
            wallet.clone(),
        ),
        (public_key.clone(), rotated_from.clone()),
    );
}

/// topics: (event_name, admin)  data: (wallet, reason)
pub fn validator_revoked(env: &Env, admin: &Address, wallet: &Address, reason: &String) {
    ValidatorRevoked {
        admin: admin.clone(),
        wallet: wallet.clone(),
        reason: reason.clone(),
    }
    .publish(env);
}

/// Emitted by `batch_revoke_validators` (#1605).
/// topics: (event_name, admin)  data: (count, for_cause)
#[contractevent(topics = ["batch_revoked"], data_format = "vec")]
pub struct BatchRevoked {
    #[topic]
    pub admin: Address,
    pub count: u32,
    pub for_cause: bool,
}

pub fn batch_revoked(env: &Env, admin: &Address, count: u32, for_cause: bool) {
    BatchRevoked {
        admin: admin.clone(),
        count,
        for_cause,
    }
    .publish(env);
}

pub fn validator_revoked_for_cause(env: &Env, admin: &Address, wallet: &Address, reason: &String) {
    ValidatorRevokedForCause {
        admin: admin.clone(),
        wallet: wallet.clone(),
        reason: reason.clone(),
    }
    .publish(env);
}

pub fn validator_restored(env: &Env, admin: &Address, wallet: &Address) {
    ValidatorRestored {
        admin: admin.clone(),
        wallet: wallet.clone(),
    }
    .publish(env);
}

pub fn validator_transferred(
    env: &Env,
    admin: &Address,
    old_wallet: &Address,
    new_wallet: &Address,
) {
    ValidatorTransferred {
        admin: admin.clone(),
        old_wallet: old_wallet.clone(),
        new_wallet: new_wallet.clone(),
    }
    .publish(env);
}

pub fn validator_specialization_updated(
    env: &Env,
    admin: &Address,
    wallet: &Address,
    old: &soroban_sdk::Vec<String>,
    new: &soroban_sdk::Vec<String>,
) {
    ValidatorSpecializationUpdated {
        admin: admin.clone(),
        wallet: wallet.clone(),
        old: old.clone(),
        new: new.clone(),
    }
    .publish(env);
}

pub fn contract_paused(env: &Env, admin: &Address) {
    ContractPaused {
        admin: admin.clone(),
    }
    .publish(env);
}

pub fn contract_unpaused(env: &Env, admin: &Address) {
    ContractUnpaused {
        admin: admin.clone(),
    }
    .publish(env);
}

pub fn approve_milestone_paused(env: &Env, admin: &Address) {
    ApproveMilestonePaused {
        admin: admin.clone(),
    }
    .publish(env);
}

pub fn approve_milestone_unpaused(env: &Env, admin: &Address) {
    ApproveMilestoneUnpaused {
        admin: admin.clone(),
    }
    .publish(env);
}

pub fn progress_contract_updated(env: &Env, admin: &Address, progress_contract: &Address) {
    ProgressContractUpdated {
        admin: admin.clone(),
        progress_contract: progress_contract.clone(),
    }
    .publish(env);
}

pub fn wiring_updated(
    env: &Env,
    admin: &Address,
    link: &str,
    new_address: &Address,
    new_epoch: u32,
) {
    WiringUpdated {
        admin: admin.clone(),
        link: soroban_sdk::Symbol::new(env, link),
        new_address: new_address.clone(),
        new_epoch,
    }
    .publish(env);
}

pub fn milestone_disputed(
    env: &Env,
    player_wallet: &Address,
    player_id: u64,
    milestone_index: u32,
    reason: &String,
) {
    MilestoneDisputed {
        player_wallet: player_wallet.clone(),
        player_id,
        milestone_index,
        reason: reason.clone(),
    }
    .publish(env);
}

pub fn dispute_resolved(
    env: &Env,
    admin: &Address,
    player_id: u64,
    milestone_index: u32,
    upheld: bool,
) {
    DisputeResolved {
        admin: admin.clone(),
        player_id,
        milestone_index,
        upheld,
    }
    .publish(env);
}

pub fn level_advancement_skipped(env: &Env, player_id: u64, reason: &String) {
    LevelAdvancementSkipped {
        player_id,
        reason: reason.clone(),
    }
    .publish(env);
}

/// Emitted when diversity gating blocks level advancement (the milestone is
/// committed but the player's level has not advanced because they need more
/// distinct validator affiliations).
///
/// topics: (event_name, player_id)  data: (milestone_index, distinct_affiliations, required)
pub fn level_advancement_deferred(
    env: &Env,
    player_id: u64,
    milestone_index: u32,
    distinct_affiliations: u32,
    required: u32,
) {
    env.events().publish(
        (Symbol::new(env, "level_advancement_deferred"), player_id),
        (milestone_index, distinct_affiliations, required),
    );
}

/// Emitted when level advancement is skipped because the progress contract
/// address has not been configured.  Common during testing without a full
/// deployment.  In production this indicates a missing wiring step and the
/// indexer should alert on it.  The milestone is still persisted.
pub fn progress_contract_not_set(env: &Env, player_id: u64) {
    ProgressContractNotSet { player_id }.publish(env);
}

/// topics: (event_name, validator)  data: (player_id, evidence_hash, vote_count, threshold, description_hash)
pub fn attestation_recorded(
    env: &Env,
    validator: &Address,
    player_id: u64,
    evidence_hash: &String,
    vote_count: u32,
    threshold: u32,
    description_hash: &BytesN<32>,
) {
    AttestationRecorded {
        validator: validator.clone(),
        player_id,
        evidence_hash: evidence_hash.clone(),
        vote_count,
        threshold,
        description_hash: description_hash.clone(),
    }
    .publish(env);
}

pub fn attestation_window_expired(
    env: &Env,
    player_id: u64,
    evidence_hash: &String,
    new_round: u32,
) {
    AttestationWindowExpired {
        player_id,
        evidence_hash: evidence_hash.clone(),
        new_round,
    }
    .publish(env);
}

pub fn validator_pending_votes_invalidated(
    env: &Env,
    admin: &Address,
    wallet: &Address,
    invalidated_count: u32,
) {
    ValidatorPendingVotesInvalidated {
        admin: admin.clone(),
        wallet: wallet.clone(),
        invalidated_count,
    }
    .publish(env);
}

pub fn attestation_round_aborted(
    env: &Env,
    player_id: u64,
    evidence_hash: &String,
    round: u32,
    threshold: u32,
    active_count: u32,
) {
    AttestationRoundAborted {
        player_id,
        evidence_hash: evidence_hash.clone(),
        round,
        threshold,
        active_count,
    }
    .publish(env);
}

pub fn progress_call_failed(env: &Env, player_id: u64, error_code: u32) {
    ProgressCallFailed {
        player_id,
        error_code,
    }
    .publish(env);
}

pub fn validator_record_restored(env: &Env, admin: &Address, wallet: &Address) {
    ValidatorRecordRestored {
        admin: admin.clone(),
        wallet: wallet.clone(),
    }
    .publish(env);
}

pub fn milestone_record_restored(env: &Env, admin: &Address, player_id: u64, index: u32) {
    MilestoneRecordRestored {
        admin: admin.clone(),
        player_id,
        index,
    }
    .publish(env);
}

pub fn milestone_flagged_for_rereview(
    env: &Env,
    validator: &Address,
    player_id: u64,
    milestone_index: u32,
) {
    MilestoneFlaggedForRereview {
        validator: validator.clone(),
        player_id,
        milestone_index,
    }
    .publish(env);
}

pub fn milestone_flag_cleared(env: &Env, reviewer: &Address, player_id: u64, milestone_index: u32) {
    MilestoneFlagCleared {
        reviewer: reviewer.clone(),
        player_id,
        milestone_index,
    }
    .publish(env);
}

pub fn revocation_cascade_complete(env: &Env, validator: &Address, total_flagged: u32) {
    RevocationCascadeComplete {
        validator: validator.clone(),
        total_flagged,
    }
    .publish(env);
}

pub fn revocation_cascade_continued(
    env: &Env,
    validator: &Address,
    next_cursor: u32,
    flagged_this_call: u32,
) {
    RevocationCascadeContinued {
        validator: validator.clone(),
        next_cursor,
        flagged_this_call,
    }
    .publish(env);
}

pub fn admin_transfer_proposed(env: &Env, old_admin: &Address, new_admin: &Address) {
    AdminTransferProposed {
        old_admin: old_admin.clone(),
        new_admin: new_admin.clone(),
    }
    .publish(env);
}

pub fn admin_transferred(env: &Env, old_admin: &Address, new_admin: &Address) {
    AdminTransferred {
        old_admin: old_admin.clone(),
        new_admin: new_admin.clone(),
    }
    .publish(env);
}

pub fn dispute_vote_cast(
    env: &Env,
    player_id: u64,
    milestone_index: u32,
    validator: &Address,
    for_upheld: bool,
) {
    DisputeVoteCast {
        validator: validator.clone(),
        player_id,
        milestone_index,
        for_upheld,
    }
    .publish(env);
}

pub fn dispute_tallied(
    env: &Env,
    player_id: u64,
    milestone_index: u32,
    upheld: bool,
    votes_for: u32,
    votes_against: u32,
) {
    DisputeTallied {
        player_id,
        milestone_index,
        upheld,
        votes_for,
        votes_against,
    }
    .publish(env);
}

pub fn player_data_purged(
    env: &Env,
    admin: &Address,
    player_id: u64,
    entries_removed: u32,
    more: bool,
) {
    PlayerDataPurged {
        admin: admin.clone(),
        player_id,
        entries_removed,
        more,
    }
    .publish(env);
}

/// Emitted before `update_current_contract_wasm` — attributed to the old code version.
/// topics: (event_name, admin)  data: new_wasm_hash
pub fn contract_upgraded(env: &Env, admin: &Address, new_wasm_hash: &BytesN<32>) {
    env.events().publish(
        (Symbol::new(env, CONTRACT_UPGRADED), admin.clone()),
        new_wasm_hash.clone(),
    );
}

/// Emitted by `open_migration_window`. While the window is open the
/// `admin_seed_*` entrypoints are enabled, so indexers should alert on this
/// event in production (see docs/EVENT_REFERENCE.md and docs/RUNBOOK.md).
///
/// topics: (event_name, admin)  data: ()
pub fn migration_window_opened(env: &Env, admin: &Address) {
    env.events().publish(
        (Symbol::new(env, MIGRATION_WINDOW_OPENED), admin.clone()),
        (),
    );
}

// ── GDPR erasure events (issue #1781) ────────────────────────────────────────

/// Emitted on the **first** `purge_player_data` call for a player.
/// topics: (event_name, admin)  data: player_id
pub fn player_purge_started(env: &Env, admin: &Address, player_id: u64) {
    env.events().publish(
        (Symbol::new(env, "player_purge_started"), admin.clone()),
        player_id,
    );
}

/// Emitted on **every** `purge_player_data` call (including the last).
/// topics: (event_name, admin)  data: (player_id, entries_removed, more)
pub fn player_data_purged(
    env: &Env,
    admin: &Address,
    player_id: u64,
    entries_removed: u32,
    more: bool,
) {
    env.events().publish(
        (Symbol::new(env, "player_data_purged"), admin.clone()),
        (player_id, entries_removed, more),
    );
}

/// Emitted on the **last** `purge_player_data` call, after all entries are removed.
/// topics: (event_name, admin)  data: player_id
pub fn player_purge_completed(env: &Env, admin: &Address, player_id: u64) {
    env.events().publish(
        (
            Symbol::new(env, "player_purge_completed"),
            admin.clone(),
        ),
        player_id,
    );
}
/// Emitted by `close_migration_window`; disables the `admin_seed_*`
/// entrypoints again.
///
/// topics: (event_name, admin)  data: ()
pub fn migration_window_closed(env: &Env, admin: &Address) {
    env.events().publish(
        (Symbol::new(env, MIGRATION_WINDOW_CLOSED), admin.clone()),
        (),
    );
}

// ── Config setter events (issue #1453) ─────────────────────────────────────
// Every admin config setter emits `(old, new)` so indexers can reconstruct the
// full configuration history without polling getters.

/// topics: (event_name, admin)  data: (old_threshold, new_threshold)
pub fn milestone_threshold_updated(env: &Env, admin: &Address, old: u32, new: u32) {
    env.events().publish(
        (Symbol::new(env, MILESTONE_THRESHOLD_UPDATED), admin.clone()),
        (old, new),
    );
}

/// Emitted when a revocation leaves fewer active validators than the
/// configured k-of-n threshold, so new claims can no longer reach commit.
/// topics: (event_name, admin)  data: (threshold, active_validator_count)
pub fn milestone_threshold_unreachable(
    env: &Env,
    admin: &Address,
    threshold: u32,
    active_count: u32,
) {
    env.events().publish(
        (
            Symbol::new(env, MILESTONE_THRESHOLD_UNREACHABLE),
            admin.clone(),
        ),
        (threshold, active_count),
    );
}

/// topics: (event_name, admin)
/// data: (old_impact_threshold, old_quorum, old_voting_window_secs,
///        new_impact_threshold, new_quorum, new_voting_window_secs)
#[allow(clippy::too_many_arguments)]
pub fn jury_config_updated(
    env: &Env,
    admin: &Address,
    old_impact_threshold: u32,
    old_quorum: u32,
    old_voting_window_secs: u64,
    new_impact_threshold: u32,
    new_quorum: u32,
    new_voting_window_secs: u64,
) {
    env.events().publish(
        (Symbol::new(env, JURY_CONFIG_UPDATED), admin.clone()),
        (
            old_impact_threshold,
            old_quorum,
            old_voting_window_secs,
            new_impact_threshold,
            new_quorum,
            new_voting_window_secs,
        ),
    );
}

/// topics: (event_name, admin)  data: (old_config, new_config)
/// `old_config` is `None` when no diversity config had been set before.
pub fn diversity_config_updated(
    env: &Env,
    admin: &Address,
    old: &Option<DiversityConfig>,
    new: &DiversityConfig,
) {
    env.events().publish(
        (Symbol::new(env, DIVERSITY_CONFIG_UPDATED), admin.clone()),
        (old.clone(), new.clone()),
    );
}

/// topics: (event_name, admin)  data: (old_min_regions, new_min_regions)
pub fn min_region_quorum_updated(env: &Env, admin: &Address, old: u32, new: u32) {
    env.events().publish(
        (Symbol::new(env, MIN_REGION_QUORUM_UPDATED), admin.clone()),
        (old, new),
    );
}

/// topics: (event_name, admin)  data: (old_window_secs, new_window_secs)
pub fn voting_window_secs_updated(env: &Env, admin: &Address, old: u64, new: u64) {
    env.events().publish(
        (Symbol::new(env, VOTING_WINDOW_SECS_UPDATED), admin.clone()),
        (old, new),
    );
}

/// topics: (event_name, admin)  data: (old_cooldown_secs, new_cooldown_secs)
pub fn reg_cooldown_updated(env: &Env, admin: &Address, old: u64, new: u64) {
    env.events().publish(
        (Symbol::new(env, REG_COOLDOWN_UPDATED), admin.clone()),
        (old, new),
    );
}

/// Warning emitted when an admin configures a diversity gate that the current
/// active validator set cannot satisfy (issue #1632). The setting is still
/// stored — the gate is reachable again once enough validators are active.
///
/// topics: (event_name, admin)  data: (gate, required, active_validator_count)
/// `gate` is `"min_region_quorum"` or `"diversity_config"`.
#[contractevent(topics = ["diversity_gate_unreachable"], data_format = "vec")]
pub struct DiversityGateUnreachable {
    #[topic]
    pub admin: Address,
    pub gate: Symbol,
    pub required: u32,
    pub active_count: u32,
}

pub fn diversity_gate_unreachable(
    env: &Env,
    admin: &Address,
    gate: &str,
    required: u32,
    active_count: u32,
) {
    DiversityGateUnreachable {
        admin: admin.clone(),
        gate: Symbol::new(env, gate),
        required,
        active_count,
    }
    .publish(env);
}
