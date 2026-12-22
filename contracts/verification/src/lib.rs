#![cfg_attr(target_family = "wasm", no_std)]
// IMPORTANT: Cross-contract wiring required after deployment
//
// `approve_milestone` calls `advance_level` on the progress contract to update
// a player's progress level atomically. This link is NOT automatic — after
// deploying both contracts you MUST run:
//
//   stellar contract invoke --id $VERIFICATION_CONTRACT_ID \
//     -- set_progress_contract \
//     --progress_contract $PROGRESS_CONTRACT_ID
//
// The easiest way is to run `./scripts/initialize.sh` which does this for you.
// Without this step, milestones are recorded but player levels will NOT advance.
mod errors;
pub mod events;
mod types;

pub use errors::VerificationError;
pub use types::{
    AttestationStatus, ContractHealth, DataKey, DisputeVote, DiversityConfig, GlobalMilestoneEntry,
    GlobalMilestoneIndexPage, JuryConfig, Milestone, MilestoneAttestation, MilestoneDispute,
    MilestoneRef, MilestoneRefPage, MilestoneThresholdStatus, MilestoneWithValidatorStatus,
    PendingMilestoneClaim, PendingVoteRef, RevocationRecord, RevocationSeverity, Validator,
    ValidatorActivityReport, ValidatorPlayersPage, ValidatorStatus, VerificationLimits,
    VerificationWiringState,
};

use soroban_sdk::xdr::ToXdr;
use soroban_sdk::IntoVal;
use soroban_sdk::{
    contract, contractimpl, contracttype, Address, Bytes, BytesN, Env, String, Symbol, Val, Vec,
};

use scoutchain_shared_types::{
    read_wiring_link, require_admin,
    safe_math::{safe_add_u32, safe_add_u64, safe_sub_u32},
    validate_cid, write_wiring_link, MAX_REG_COOLDOWN_SECS,
};

const MAX_CREDENTIALS_LEN: u32 = 256;
/// Maximum UTF-8 byte length of an optional validator revocation reason.
const MAX_REVOCATION_REASON_LEN: u32 = 128;
/// Minimum credentials length for validator registration.
/// Credentials must contain at least a short certification identifier
/// (e.g. "UEFA B Licence" = 14 chars) to prevent empty or trivially short strings.
const MIN_CREDENTIALS_LEN: u32 = 10;
const MAX_GLOBAL_MILESTONE_INDEX: u32 = 500;

/// Maximum number of simultaneously registered validators.
/// Increase requires a contract upgrade because the ValidatorVector entry
/// is bounded by Soroban's 64 KB per-entry limit.
const MAX_VALIDATORS: u32 = 100;
/// Maximum number of wallets accepted by `get_validator_statuses`.
const VALIDATOR_STATUS_BATCH_CAP: u32 = 20;

/// Maximum milestones a single validator may commit for one player within
/// one `PLAYER_VALIDATOR_WINDOW_SECS` window (issue #1615).
const MAX_MILESTONES_PER_PLAYER_PER_VALIDATOR: u32 = 5;

/// Cap window: the per-(validator, player) counter resets once this many
/// seconds have passed since the window opened, so the cap limits collusion
/// rate without imposing a permanent liveness ceiling. 90 days.
const PLAYER_VALIDATOR_WINDOW_SECS: u64 = 90 * 24 * 60 * 60;

/// Maximum number of milestones flagged per call in a for-cause revocation
/// cascade sweep.  Keeps per-call CPU cost proportional to this limit rather
/// than to the validator's total historical approval count.  A validator with
/// more than this many prior approvals requires one or more follow-up calls to
/// `continue_revocation_cascade` to complete the sweep.
///
/// 50 matches the pagination cap used throughout the codebase (e.g.
/// `get_validator_milestones_page`, `expire_trial_offers`).
const CASCADE_LIMIT: u32 = 50;
/// Maximum wallets accepted by `batch_revoke_validators` (#1605).
const MAX_BATCH_REVOKE: u32 = 10;
const MILESTONE_FLAG_PAGE_SIZE: u32 = 50;

// Core identity TTL: 30 days at ~5s/ledger ≈ 518_400 ledgers.
// Milestone records, validator registrations, and evidence uniqueness data are
// core identity records. A milestone approved by a validator is a permanent
// part of a player's reputation and must not be silently archived.
const PERSISTENT_TTL_MIN: u32 = 500;
const PERSISTENT_TTL_MAX: u32 = 518_400;

// Admin key TTL — synchronized with other contracts to ensure cross-contract
// admin operations remain valid over time.
const ADMIN_BUMP_LEDGERS: u32 = 518_400;

/// Maximum length for milestone description in bytes.
const MAX_DESCRIPTION_LEN: u32 = 256;
/// Minimum description length in bytes for every milestone approval path.
const MIN_DESCRIPTION_LEN: u32 = 3;

/// Maximum number of specialization tags per validator.
const MAX_SPECIALIZATIONS: u32 = 10;

/// Maximum length of a single specialization tag in bytes.
const MAX_SPECIALIZATION_TAG_LEN: u32 = 64;

const CONTRACT_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Default per-wallet validator registration cooldown (seconds).
const DEFAULT_REG_COOLDOWN_SECS: u64 = 0;

/// Domain separator for off-chain milestone attestation messages.
/// v2 — adds `expires_at` to the signed payload (issue #1381).
const ATTESTATION_DOMAIN: &str = "ScoutChain-MilestoneAttestation-v2";

/// Maximum future offset (seconds) allowed for `expires_at` on an attestation.
/// Prevents validators from signing payloads that remain valid for an
/// unbounded window, which would widen the replay surface if a signature
/// leaks.  1 hour is sufficient for typical relay latency.
const MAX_ATTESTATION_FUTURE_TOLERANCE_SECS: u64 = 3_600;

/// Number of bits in the attestation nonce replay-protection bitmap.
const ATTESTATION_NONCE_BITMAP_BITS: u32 = 256;

// ── k-of-n threshold milestone attestation ──
//
// Soroban validators cannot practically co-sign a single transaction (they
// are geographically distributed coaches/academy directors — see README
// "Validator Network" — who transact independently, potentially hours or
// days apart). `attest_milestone` accumulates independent votes in storage
// until `threshold` distinct, currently-active validators have attested to
// the same (player_id, evidence_hash) claim, only then committing the
// milestone and cross-calling `progress.advance_level`.

/// Default k-of-n distinct-validator threshold for `attest_milestone`.
///
/// `1` reproduces today's single-signature trust model, so every existing
/// integrator (registration/scout_access/chaos-tests, and this contract's
/// own pre-existing test suite) that calls `approve_milestone` keeps working
/// unchanged with no coordinated migration. This is a deliberate, well-gated
/// degenerate case — NOT a silent escape hatch: the instant an operator
/// raises the threshold via `set_milestone_threshold`, `approve_milestone`
/// itself starts rejecting calls with `ThresholdModeRequiresAttestation`
/// (see `approve_milestone`), so there is no path to bypass a configured
/// k-of-n policy once one is configured. Operators handling real milestone
/// commitments MUST call `set_milestone_threshold(n)` with `n >= 2` to
/// actually close the single-compromised-validator gap this mechanism
/// exists to close.
const DEFAULT_MILESTONE_THRESHOLD: u32 = 1;

/// Default attestation voting window: 14 days. Long enough for a second,
/// independently-transacting validator to notice and corroborate evidence;
/// short enough that sub-threshold claims do not accumulate as effectively
/// permanent dead storage.
const DEFAULT_VOTING_WINDOW_SECS: u64 = 1_209_600;
/// Floor for admin-configured voting windows (1 hour) — prevents an
/// operator from misconfiguring a window so short that no two independently
/// transacting validators could ever both land inside it.
const MIN_VOTING_WINDOW_SECS: u64 = 3_600;
/// Ceiling for admin-configured voting windows (90 days) — bounds how long a
/// sub-threshold claim's fixed-size storage entry can sit unresolved.
const MAX_VOTING_WINDOW_SECS: u64 = 7_776_000;

/// Floor for jury voting windows (1 day). Mirrors the attestation floor
/// intent: a zero / near-zero window lets disputes be tallied before anyone
/// can vote (issue #1394).
const MIN_JURY_WINDOW_SECS: u64 = 86_400;
/// Ceiling for jury voting windows (30 days).
const MAX_JURY_WINDOW_SECS: u64 = 2_592_000;

/// Hard cap on how many distinct sub-threshold claims a single validator may
/// have an open vote on at once. Bounds `DataKey::ValidatorPendingVotes` to a
/// fixed maximum size so `revoke_validator` can always retroactively
/// invalidate a revoked validator's pending votes in O(cap) instead of an
/// unbounded scan over every claim that has ever existed.
const MAX_PENDING_VOTES_PER_VALIDATOR: u32 = 25;

/// Seconds that must elapse after a dispute is resolved before the same
/// milestone may be disputed again (issue #1396).
const DISPUTE_REOPEN_COOLDOWN_SECS: u64 = 604_800; // 7 days
/// Maximum dispute rounds per `(player_id, milestone_index)` inclusive of
/// the initial filing (rounds `0 .. MAX_DISPUTE_ROUNDS-1`).
const MAX_DISPUTE_ROUNDS: u32 = 3;
/// Cap on concurrently open (unresolved) disputes a single player may hold.
/// Protects `OpenDisputeIndex` from unbounded growth under spam filings.
const MAX_OPEN_DISPUTES_PER_PLAYER: u32 = 5;
/// Extra ledgers beyond the attestation voting window kept on vote keys
/// (~1 day at 5s/ledger) so a just-expired claim remains readable for prune.
const ATTESTATION_VOTE_TTL_MARGIN_LEDGERS: u32 = 17_280;

// Generated client for the progress contract — used for cross-contract calls.
// The progress contract must be deployed and its address registered via
// `set_progress_contract` before `approve_milestone` can advance levels.
mod progress_contract {
    soroban_sdk::contractimport!(file = "fixtures/scoutchain_progress.wasm");
}

// Types mirroring the registration contract's `get_player` return value,
// used by `dispute_milestone` for the wallet↔player_id authorization check
// (issue #1014). Aliases of the shared-types definitions (issue #1455).
pub use types::{RegPlayerProfile, RegPlayerVitals};

#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub enum RegPlayerStatus {
    Active,
    Deactivated,
}

/// Milestones removed per `purge_player_data` call. Each milestone can touch
/// ~10 entries (record, attestors, re-review flag, dispute rounds and the
/// validator-player links), so 8 keeps a call under Soroban's 50 write-entry /
/// 100 footprint-entry transaction limits.
pub const PURGE_PAGE_SIZE: u32 = 8;

#[contract]
pub struct VerificationContract;

/// Emit `diversity_gate_unreachable` when `required` exceeds the number of
/// active validators — no set of distinct regions/affiliations among them can
/// reach it, so advancement past the gate would be blocked (issue #1632).
fn warn_if_gate_unreachable(env: &Env, admin: &Address, gate: &str, required: u32) {
    let active_count: u32 = env
        .storage()
        .instance()
        .get(&DataKey::ActiveValidatorCount)
        .unwrap_or(0u32);
    if required > active_count {
        events::diversity_gate_unreachable(env, admin, gate, required, active_count);
    }
}

#[contractimpl]
impl VerificationContract {
    // -------------------------------------------------------------------------
    // Admin
    // -------------------------------------------------------------------------

    // -------------------------------------------------------------------------
    // Constructor (atomic deployment + initialization — issue #1369)
    // -------------------------------------------------------------------------

    /// Soroban constructor: called atomically during `stellar contract deploy`.
    /// Eliminates the front-running window between deploy and initialize.
    /// See `docs/DEPLOYMENT.md` and `docs/VERSIONING.md`.
    pub fn __constructor(env: Env, admin: Address) {
        Self::init_state(&env, &admin);
    }

    /// One-time contract initialisation. Kept for backward compatibility with
    /// already-deployed contracts. Returns `AlreadyInitialized` if the
    /// constructor already ran. New deployments should rely on the constructor.
    pub fn initialize(env: Env, admin: Address) -> Result<(), VerificationError> {
        if env.storage().instance().has(&DataKey::Initialized) {
            return Err(VerificationError::AlreadyInitialized);
        }
        admin.require_auth();
        Self::init_state(&env, &admin);
        Ok(())
    }

    fn init_state(env: &Env, admin: &Address) {
        env.storage().persistent().set(&DataKey::Admin, admin);
        env.storage().persistent().extend_ttl(
            &DataKey::Admin,
            ADMIN_BUMP_LEDGERS,
            ADMIN_BUMP_LEDGERS,
        );
        env.storage().instance().set(&DataKey::Initialized, &true);
        env.storage().instance().set(&DataKey::Paused, &false);
        env.storage()
            .instance()
            .set(&DataKey::TotalMilestoneCount, &0u32);
        env.storage()
            .instance()
            .set(&DataKey::ActiveValidatorCount, &0u32);
        env.storage()
            .instance()
            .set(&DataKey::TotalValidatorCount, &0u32);
        env.storage()
            .instance()
            .set(&DataKey::ActiveDisputesCount, &0u32);
        events::contract_initialized(env, admin);
    }

    /// Propose a replacement administrator. The current admin remains active
    /// until the proposed address calls `accept_admin`.
    pub fn propose_admin(env: Env, new_admin: Address) -> Result<(), VerificationError> {
        let old_admin = require_admin(&env, &DataKey::Admin, ADMIN_BUMP_LEDGERS)?;
        env.storage()
            .persistent()
            .set(&DataKey::PendingAdmin, &new_admin);
        env.storage().persistent().extend_ttl(
            &DataKey::PendingAdmin,
            ADMIN_BUMP_LEDGERS,
            ADMIN_BUMP_LEDGERS,
        );
        events::admin_transfer_proposed(&env, &old_admin, &new_admin);
        Ok(())
    }

    /// Accept a pending admin transfer. Only the proposed address can accept.
    pub fn accept_admin(env: Env) -> Result<(), VerificationError> {
        let old_admin: Address = env
            .storage()
            .persistent()
            .get(&DataKey::Admin)
            .ok_or(VerificationError::NotInitialized)?;
        let new_admin: Address = env
            .storage()
            .persistent()
            .get(&DataKey::PendingAdmin)
            .ok_or(VerificationError::PendingAdminNotSet)?;
        new_admin.require_auth();
        env.storage().persistent().set(&DataKey::Admin, &new_admin);
        env.storage().persistent().extend_ttl(
            &DataKey::Admin,
            ADMIN_BUMP_LEDGERS,
            ADMIN_BUMP_LEDGERS,
        );
        env.storage().persistent().remove(&DataKey::PendingAdmin);
        events::admin_transferred(&env, &old_admin, &new_admin);
        Ok(())
    }

    /// Deprecated alias for `propose_admin`; this no longer transfers control
    /// immediately. The proposed address must still call `accept_admin`.
    pub fn transfer_admin(env: Env, new_admin: Address) -> Result<(), VerificationError> {
        Self::propose_admin(env, new_admin)
    }

    /// Read the diversity gate. Extends the entry's TTL on every successful
    /// read so the gate cannot silently archive during idle periods (#1632).
    pub fn get_diversity_config(env: Env) -> Option<DiversityConfig> {
        let config: Option<DiversityConfig> =
            env.storage().persistent().get(&DataKey::DiversityConfig);
        if config.is_some() {
            env.storage().persistent().extend_ttl(
                &DataKey::DiversityConfig,
                PERSISTENT_TTL_MIN,
                PERSISTENT_TTL_MAX,
            );
        }
        config
    }

    pub fn get_player_affiliation_count(env: Env, player_id: u64) -> u32 {
        env.storage()
            .persistent()
            .get::<DataKey, Vec<String>>(&DataKey::PlayerAffiliations(player_id))
            .unwrap_or_else(|| Vec::new(&env))
            .len()
    }

    /// Configure the affiliation-diversity gate (admin only).
    ///
    /// Bounds (issue #1632): `required_distinct_affiliations` must be in
    /// `[1, MAX_VALIDATORS]` and `starting_milestone_index` must be `>= 1`
    /// (milestone indices start at 1). Otherwise `InvalidDiversityConfig`.
    /// If `required_distinct_affiliations` exceeds the current
    /// `ActiveValidatorCount`, the config is still stored and a
    /// `diversity_gate_unreachable` warning event is emitted.
    pub fn set_diversity_config(
        env: Env,
        required_distinct_affiliations: u32,
        starting_milestone_index: u32,
    ) -> Result<(), VerificationError> {
        let admin = require_admin(&env, &DataKey::Admin, ADMIN_BUMP_LEDGERS)?;
        if !(1..=MAX_VALIDATORS).contains(&required_distinct_affiliations)
            || starting_milestone_index == 0
        {
            return Err(VerificationError::InvalidDiversityConfig);
        }
        let old = Self::get_diversity_config(env.clone());
        let config = DiversityConfig {
            required_distinct_affiliations,
            starting_milestone_index,
        };
        env.storage()
            .persistent()
            .set(&DataKey::DiversityConfig, &config);
        env.storage().persistent().extend_ttl(
            &DataKey::DiversityConfig,
            PERSISTENT_TTL_MIN,
            PERSISTENT_TTL_MAX,
        );
        events::diversity_config_updated(&env, &admin, &old, &config);
        warn_if_gate_unreachable(
            &env,
            &admin,
            "diversity_config",
            required_distinct_affiliations,
        );
        Ok(())
    }

    pub fn set_progress_contract(
        env: Env,
        progress_contract: Address,
    ) -> Result<(), VerificationError> {
        let admin = require_admin(&env, &DataKey::Admin, ADMIN_BUMP_LEDGERS)?;
        if env.storage().instance().has(&DataKey::ProgressContractSet) {
            return Err(VerificationError::AlreadyConfigured);
        }
        if !scoutchain_shared_types::verify_peer(&env, &progress_contract, "progress", 0) {
            return Err(VerificationError::InvalidPeerContract);
        }
        let epoch = write_wiring_link(
            &env,
            &DataKey::ProgressContract,
            &DataKey::ProgressContractEpoch,
            &progress_contract,
        );
        env.storage()
            .instance()
            .set(&DataKey::ProgressContractSet, &true);
        events::progress_contract_updated(&env, &admin, &progress_contract);
        events::wiring_updated(&env, &admin, "progress_contract", &progress_contract, epoch);
        Ok(())
    }

    /// Re-wire the progress contract address (admin only).
    /// Use this for intentional re-wiring after the initial set_progress_contract call.
    pub fn update_progress_contract(
        env: Env,
        progress_contract: Address,
    ) -> Result<(), VerificationError> {
        let admin = require_admin(&env, &DataKey::Admin, ADMIN_BUMP_LEDGERS)?;
        if !scoutchain_shared_types::verify_peer(&env, &progress_contract, "progress", 0) {
            return Err(VerificationError::InvalidPeerContract);
        }
        let epoch = write_wiring_link(
            &env,
            &DataKey::ProgressContract,
            &DataKey::ProgressContractEpoch,
            &progress_contract,
        );
        events::progress_contract_updated(&env, &admin, &progress_contract);
        events::wiring_updated(&env, &admin, "progress_contract", &progress_contract, epoch);
        Ok(())
    }

    /// Return the configured progress contract address, or `None` if the
    /// link has not been configured. Read-only and requires no auth.
    pub fn get_progress_contract(env: Env) -> Option<Address> {
        env.storage().instance().get(&DataKey::ProgressContract)
    }

    /// Store the registration contract address so `dispute_milestone` can
    /// verify wallet↔player_id binding via a cross-contract call (admin only).
    /// Returns AlreadyConfigured if called more than once — use
    /// `update_registration_contract` instead.
    pub fn set_registration_contract(
        env: Env,
        reg_contract: Address,
    ) -> Result<(), VerificationError> {
        let admin = require_admin(&env, &DataKey::Admin, ADMIN_BUMP_LEDGERS)?;
        if env
            .storage()
            .instance()
            .has(&DataKey::RegistrationContractSet)
        {
            return Err(VerificationError::AlreadyConfigured);
        }
        if !scoutchain_shared_types::verify_peer(&env, &reg_contract, "registration", 0) {
            return Err(VerificationError::InvalidPeerContract);
        }
        let epoch = write_wiring_link(
            &env,
            &DataKey::RegistrationContract,
            &DataKey::RegistrationContractEpoch,
            &reg_contract,
        );
        env.storage()
            .instance()
            .set(&DataKey::RegistrationContractSet, &true);
        events::wiring_updated(&env, &admin, "registration_contract", &reg_contract, epoch);
        Ok(())
    }

    /// Re-wire the registration contract address (admin only).
    /// Use this for intentional re-wiring after the initial `set_registration_contract` call.
    pub fn update_registration_contract(
        env: Env,
        reg_contract: Address,
    ) -> Result<(), VerificationError> {
        let admin = require_admin(&env, &DataKey::Admin, ADMIN_BUMP_LEDGERS)?;
        if !scoutchain_shared_types::verify_peer(&env, &reg_contract, "registration", 0) {
            return Err(VerificationError::InvalidPeerContract);
        }
        let epoch = write_wiring_link(
            &env,
            &DataKey::RegistrationContract,
            &DataKey::RegistrationContractEpoch,
            &reg_contract,
        );
        events::wiring_updated(&env, &admin, "registration_contract", &reg_contract, epoch);
        Ok(())
    }

    /// Returns a snapshot of both cross-contract peer address pointers held
    /// by this contract (progress, registration), each with its address and
    /// re-wiring epoch.
    ///
    /// This is a **read-only** function — it does not require auth, does not
    /// modify state, and is intentionally exempt from the pause/init guards
    /// so it remains callable even on a mis-wired or paused contract, matching
    /// `progress.get_wiring_state()`. See `docs/WIRING_REGISTRY_DESIGN.md`.
    pub fn get_wiring_state(env: Env) -> VerificationWiringState {
        let progress_contract = read_wiring_link(
            &env,
            &DataKey::ProgressContract,
            &DataKey::ProgressContractEpoch,
        );
        let registration_contract = read_wiring_link(
            &env,
            &DataKey::RegistrationContract,
            &DataKey::RegistrationContractEpoch,
        );
        VerificationWiringState {
            progress_contract,
            registration_contract,
        }
    }

    /// Set the minimum number of distinct validator regions required before
    /// `approve_milestone` may call `advance_level` for Level-2
    /// (PerformanceMilestones) and Level-3 (EliteTier) transitions.
    ///
    /// - A value of `0` (default) disables the region-quorum check entirely.
    /// - A value of `2` means milestones from validators in at least 2 distinct
    ///   regions must exist for the player before the level advance is allowed.
    ///
    /// The check applies only to Level-2 and Level-3 advances; Level-0 → 1
    /// (identity verification) is not gated by region diversity.
    ///
    /// Bounds (issue #1632): must be `<= MAX_VALIDATORS`, otherwise
    /// `InvalidRegionQuorum`. A non-zero value above the current
    /// `ActiveValidatorCount` is stored but emits `diversity_gate_unreachable`.
    pub fn set_min_region_quorum(env: Env, min_regions: u32) -> Result<(), VerificationError> {
        let admin = require_admin(&env, &DataKey::Admin, ADMIN_BUMP_LEDGERS)?;
        if min_regions > MAX_VALIDATORS {
            return Err(VerificationError::InvalidRegionQuorum);
        }
        let old = Self::get_min_region_quorum(env.clone());
        env.storage()
            .instance()
            .set(&DataKey::MinRegionQuorum, &min_regions);
        events::min_region_quorum_updated(&env, &admin, old, min_regions);
        if min_regions > 0 {
            warn_if_gate_unreachable(&env, &admin, "min_region_quorum", min_regions);
        }
        Ok(())
    }

    /// Return the current minimum-distinct-region quorum for Level-2/3 advances.
    /// Returns `0` if never configured (quorum check disabled).
    pub fn get_min_region_quorum(env: Env) -> u32 {
        env.storage()
            .instance()
            .get::<DataKey, u32>(&DataKey::MinRegionQuorum)
            .unwrap_or(0u32)
    }

    /// Set the k-of-n distinct-active-validator threshold required before a
    /// claim accumulated via `attest_milestone` is committed (admin only).
    ///
    /// Must be in `[1, MAX_VALIDATORS]` and `<= ActiveValidatorCount`. `1`
    /// reduces to today's single-signature model — see
    /// `DEFAULT_MILESTONE_THRESHOLD` for why that default exists and why it
    /// is not a silent bypass. Raising this to `>= 2` is what actually
    /// closes the single-compromised-validator gap this mechanism exists for.
    ///
    /// Already-open claims keep the threshold that was in effect when their
    /// current voting round started (`PendingMilestoneClaim::threshold`) —
    /// changing this value only affects claims that start a fresh round
    /// afterward, so an admin cannot retroactively fast-track or invalidate
    /// an in-flight claim by moving the threshold mid-vote. Lowering the
    /// global threshold likewise does **not** rescue already-stuck claims
    /// that snapshotted a higher value.
    pub fn set_milestone_threshold(env: Env, threshold: u32) -> Result<(), VerificationError> {
        let admin = require_admin(&env, &DataKey::Admin, ADMIN_BUMP_LEDGERS)?;
        if threshold == 0 || threshold > MAX_VALIDATORS {
            return Err(VerificationError::InvalidInput);
        }
        let active_count: u32 = env
            .storage()
            .instance()
            .get(&DataKey::ActiveValidatorCount)
            .unwrap_or(0u32);
        if threshold > active_count {
            return Err(VerificationError::ThresholdExceedsActiveValidators);
        }
        let old = Self::get_milestone_threshold(env.clone());
        env.storage()
            .instance()
            .set(&DataKey::MilestoneApprovalThreshold, &threshold);
        events::milestone_threshold_updated(&env, &admin, old, threshold);
        Ok(())
    }

    /// Return the current k-of-n milestone approval threshold (default 1 —
    /// see `DEFAULT_MILESTONE_THRESHOLD`).
    pub fn get_milestone_threshold(env: Env) -> u32 {
        env.storage()
            .instance()
            .get::<DataKey, u32>(&DataKey::MilestoneApprovalThreshold)
            .unwrap_or(DEFAULT_MILESTONE_THRESHOLD)
    }

    /// Monitoring helper: current milestone threshold vs active validator
    /// count, plus whether new claims are reachable (`active >= threshold`).
    pub fn get_milestone_threshold_status(env: Env) -> MilestoneThresholdStatus {
        let threshold = Self::get_milestone_threshold(env.clone());
        let active_validator_count: u32 = env
            .storage()
            .instance()
            .get(&DataKey::ActiveValidatorCount)
            .unwrap_or(0u32);
        MilestoneThresholdStatus {
            threshold,
            active_validator_count,
            reachable: active_validator_count >= threshold,
        }
    }

    /// Set the attestation voting window in seconds (admin only). Must be in
    /// `[MIN_VOTING_WINDOW_SECS, MAX_VOTING_WINDOW_SECS]`. A sub-threshold
    /// claim that does not reach threshold within this window expires — see
    /// `attest_milestone`.
    pub fn set_voting_window_secs(env: Env, window_secs: u64) -> Result<(), VerificationError> {
        let admin = require_admin(&env, &DataKey::Admin, ADMIN_BUMP_LEDGERS)?;
        if !(MIN_VOTING_WINDOW_SECS..=MAX_VOTING_WINDOW_SECS).contains(&window_secs) {
            return Err(VerificationError::InvalidInput);
        }
        let old = Self::get_voting_window_secs(env.clone());
        env.storage()
            .instance()
            .set(&DataKey::AttestationVotingWindowSecs, &window_secs);
        events::voting_window_secs_updated(&env, &admin, old, window_secs);
        Ok(())
    }

    /// Return the current attestation voting window in seconds (default 14
    /// days — see `DEFAULT_VOTING_WINDOW_SECS`).
    pub fn get_voting_window_secs(env: Env) -> u64 {
        env.storage()
            .instance()
            .get::<DataKey, u64>(&DataKey::AttestationVotingWindowSecs)
            .unwrap_or(DEFAULT_VOTING_WINDOW_SECS)
    }

    /// Register a trusted validator (admin only).
    /// `specializations` is optional; pass an empty Vec for a general-purpose validator
    /// that can approve any untagged (general-category) milestone.
    pub fn register_validator(
        env: Env,
        wallet: Address,
        credentials: String,
        affiliation: String,
        specializations: Vec<String>,
    ) -> Result<(), VerificationError> {
        require_admin(&env, &DataKey::Admin, ADMIN_BUMP_LEDGERS)?;
        Self::require_not_paused(&env)?;
        Self::require_initialized(&env)?;

        Self::validate_validator_input(
            &env,
            &wallet,
            &credentials,
            &affiliation,
            &specializations,
        )?;

        let mut validator_vector: Vec<Address> = env
            .storage()
            .persistent()
            .get(&DataKey::ValidatorVector)
            .unwrap_or_else(|| Vec::new(&env));

        // Cap is based on the current vector length (active validators) so that
        // revoking a validator frees a slot for a new registration (#1391).
        if validator_vector.len() >= MAX_VALIDATORS {
            return Err(VerificationError::ValidatorCapReached);
        }

        if env
            .storage()
            .persistent()
            .has(&DataKey::Validator(wallet.clone()))
        {
            return Err(VerificationError::ValidatorAlreadyRegistered);
        }

        Self::write_validator(
            &env,
            wallet,
            credentials,
            affiliation,
            specializations,
            &mut validator_vector,
        )?;

        env.storage()
            .persistent()
            .set(&DataKey::ValidatorVector, &validator_vector);
        env.storage().persistent().extend_ttl(
            &DataKey::ValidatorVector,
            PERSISTENT_TTL_MIN,
            PERSISTENT_TTL_MAX,
        );

        let active_count: u32 = env
            .storage()
            .instance()
            .get(&DataKey::ActiveValidatorCount)
            .unwrap_or(0u32);
        let total_count: u32 = env
            .storage()
            .instance()
            .get(&DataKey::TotalValidatorCount)
            .unwrap_or(0u32);
        env.storage().instance().set(
            &DataKey::ActiveValidatorCount,
            &safe_add_u32(active_count, 1).map_err(|_| VerificationError::Overflow)?,
        );
        env.storage().instance().set(
            &DataKey::TotalValidatorCount,
            &safe_add_u32(total_count, 1).map_err(|_| VerificationError::Overflow)?,
        );

        Ok(())
    }

    /// Set the per-wallet validator registration cooldown in seconds (admin only).
    /// Pass `0` to disable the cooldown entirely.
    /// Bounds: `0..=604_800` (7 days); larger values return `InvalidCooldown`.
    pub fn set_reg_cooldown(env: Env, cooldown_secs: u64) -> Result<(), VerificationError> {
        let admin = require_admin(&env, &DataKey::Admin, ADMIN_BUMP_LEDGERS)?;
        if cooldown_secs > MAX_REG_COOLDOWN_SECS {
            return Err(VerificationError::InvalidCooldown);
        }
        let old = Self::get_reg_cooldown(env.clone());
        env.storage()
            .instance()
            // Dummy `0` discriminator is part of the stored key; see `DataKey::RegCooldownSecs`.
            .set(&DataKey::RegCooldownSecs(0), &cooldown_secs);
        events::reg_cooldown_updated(&env, &admin, old, cooldown_secs);
        Ok(())
    }

    /// Return the current validator registration cooldown in seconds.
    /// Returns `DEFAULT_REG_COOLDOWN_SECS` if no override has been set.
    pub fn get_reg_cooldown(env: Env) -> u64 {
        env.storage()
            .instance()
            // Dummy `0` discriminator is part of the stored key; see `DataKey::RegCooldownSecs`.
            .get(&DataKey::RegCooldownSecs(0))
            .unwrap_or(DEFAULT_REG_COOLDOWN_SECS)
    }
    /// Return the active validator registry.
    ///
    /// `ValidatorVector` is maintained as an active-only index by
    /// `register_validator`, `revoke_validator`, `restore_validator`, and
    /// `transfer_validator`. Returning it directly avoids re-reading every
    /// `Validator` record just to discover whether an address is active. That
    /// keeps the read footprint bounded to one ledger entry even at the
    /// platform's 100-validator cap; the per-validator records remain the
    /// source of truth for detailed queries.
    pub fn get_validators(env: Env) -> Vec<Address> {
        env.storage()
            .persistent()
            .get(&DataKey::ValidatorVector)
            .unwrap_or_else(|| Vec::new(&env))
    }

    /// Deactivate a validator (admin only).
    ///
    /// Accepts an explicit `severity` parameter:
    /// - `RevocationSeverity::Routine` — deactivates the validator, no cascade.
    /// - `RevocationSeverity::ForCause` — deactivates the validator and starts a
    ///   bounded cascade sweep that flags every milestone the validator previously
    ///   approved as `MilestonePendingReReview`.  If the validator has more than
    ///   `CASCADE_LIMIT` (50) prior approvals, the sweep stops after flagging the
    /// Remove every wallet in `wallets` from the stored `ValidatorVector` in a
    /// single load and a single store.
    ///
    /// Kept separate from `revoke_one` because the cost profile differs by
    /// entrypoint: the single-wallet path rewrites the vector for one wallet,
    /// while `batch_revoke_validators` rewrites it once for the whole batch.
    /// Rewriting per wallet inside the batch made it O(n*m) in the number of
    /// wallets and the size of the vector.
    fn remove_from_validator_vector(env: &Env, wallets: &Vec<Address>) {
        let validator_vector: Vec<Address> = env
            .storage()
            .persistent()
            .get(&DataKey::ValidatorVector)
            .unwrap_or_else(|| Vec::new(env));
        let mut new_vector: Vec<Address> = Vec::new(env);
        'keep: for i in 0..validator_vector.len() {
            let addr = validator_vector.get(i).unwrap();
            for j in 0..wallets.len() {
                if wallets.get(j).unwrap() == addr {
                    continue 'keep;
                }
            }
            new_vector.push_back(addr);
        }
        env.storage()
            .persistent()
            .set(&DataKey::ValidatorVector, &new_vector);
    }

    /// Internal per-validator revocation shared by `revoke_validator` and
    /// `batch_revoke_validators`.
    ///
    /// Everything that must stay identical between the single and batch paths
    /// lives here: clearing the active flag, the `ActiveValidatorCount`
    /// decrement (skipped when the validator was already inactive), pending-vote
    /// invalidation, the `RevocationRecord`, and the revocation events
    /// including the for-cause cascade sweep.
    ///
    /// `ValidatorVector` is deliberately *not* touched here — see
    /// `remove_from_validator_vector` — because the batch path must rewrite it
    /// once for the entire batch rather than once per wallet.
    ///
    /// Returns `ValidatorNotFound` if the wallet is not registered, which
    /// aborts the whole transaction in the batch case.
    fn revoke_one(
        env: &Env,
        admin: &Address,
        wallet: &Address,
        severity: &RevocationSeverity,
        reason: &String,
        defer_cascade: bool,
    ) -> Result<(), VerificationError> {
        let mut validator: Validator = env
            .storage()
            .persistent()
            .get(&DataKey::Validator(wallet.clone()))
            .ok_or(VerificationError::ValidatorNotFound)?;
        // #1393: re-revoking an inactive validator is only allowed as a
        // Routine -> ForCause escalation.
        if !validator.active {
            return Self::handle_inactive_re_revoke(
                env,
                admin,
                wallet,
                severity.clone(),
                reason.clone(),
            );
        }
        validator.active = false;
        env.storage()
            .persistent()
            .set(&DataKey::Validator(wallet.clone()), &validator);

        let new_active_count = {
            let count: u32 = env
                .storage()
                .instance()
                .get(&DataKey::ActiveValidatorCount)
                .unwrap_or(0u32);
            let new_count = safe_sub_u32(count, 1).map_err(|_| VerificationError::Overflow)?;
            env.storage()
                .instance()
                .set(&DataKey::ActiveValidatorCount, &new_count);
            // #1391: decrement TotalValidatorCount (mirrors ValidatorVector.len())
            // so the cap check in register_validator stays consistent. The counter
            // was only ever incremented on registration, so revoking must undo it.
            let total: u32 = env
                .storage()
                .instance()
                .get(&DataKey::TotalValidatorCount)
                .unwrap_or(0u32);
            env.storage().instance().set(
                &DataKey::TotalValidatorCount,
                &safe_sub_u32(total, 1).map_err(|_| VerificationError::Overflow)?,
            );
            new_count
        };

        // Retroactively invalidate this validator's contribution to every
        // still-open (sub-threshold) pending attestation claim.
        let invalidated =
            Self::invalidate_pending_votes_for_validator(env, wallet, new_active_count);
        if invalidated > 0 {
            events::validator_pending_votes_invalidated(env, admin, wallet, invalidated);
        }

        // Persist a RevocationRecord for audit purposes.
        let record = RevocationRecord {
            severity: severity.clone(),
            reason: reason.clone(),
            revoked_at: env.ledger().timestamp(),
            admin: admin.clone(),
        };
        env.storage()
            .persistent()
            .set(&DataKey::RevocationRecord(wallet.clone()), &record);
        env.storage().persistent().extend_ttl(
            &DataKey::RevocationRecord(wallet.clone()),
            PERSISTENT_TTL_MIN,
            PERSISTENT_TTL_MAX,
        );

        // Emit the appropriate revocation event.
        match severity {
            RevocationSeverity::Routine => {
                events::validator_revoked(env, admin, wallet, reason);
            }
            RevocationSeverity::ForCause => {
                env.storage()
                    .persistent()
                    .set(&DataKey::ValidatorRevokedForCause(wallet.clone()), &true);
                events::validator_revoked(env, admin, wallet, reason);
                events::validator_revoked_for_cause(env, admin, wallet, reason);
                // #1375: for-cause revocation removes the validator's votes from every
                // open dispute to prevent a revoked bad actor's votes from still counting.
                Self::remove_dispute_votes_for_validator(env, wallet);
                if defer_cascade {
                    // #1605: batch mode only marks the cascade as pending
                    // (cursor 0); `continue_revocation_cascade` drives it.
                    let cursor_key = DataKey::RevocationCascadeCursor(wallet.clone());
                    env.storage().persistent().set(&cursor_key, &0u32);
                    env.storage().persistent().extend_ttl(
                        &cursor_key,
                        PERSISTENT_TTL_MIN,
                        PERSISTENT_TTL_MAX,
                    );
                } else {
                    // Start (or complete) the bounded cascade sweep.
                    Self::run_cascade_sweep(env, wallet, 0)?;
                }
            }
        }

        // #1395: warn operators when the active set can no longer reach the
        // k-of-n threshold.
        let threshold = Self::get_milestone_threshold(env.clone());
        if new_active_count < threshold {
            events::milestone_threshold_unreachable(env, admin, threshold, new_active_count);
        }

        Ok(())
    }

    ///   first batch and stores a cursor; call `continue_revocation_cascade` to
    ///   finish.
    ///
    /// Optionally accepts a reason (max 128 bytes) included in the event and
    /// stored in the `RevocationRecord`.
    pub fn revoke_validator(
        env: Env,
        wallet: Address,
        severity: RevocationSeverity,
        reason: Option<String>,
    ) -> Result<(), VerificationError> {
        let admin = require_admin(&env, &DataKey::Admin, ADMIN_BUMP_LEDGERS)?;

        if let Some(ref r) = reason {
            if r.len() > MAX_REVOCATION_REASON_LEN {
                return Err(VerificationError::ReasonTooLong);
            }
        }
        let reason_str = reason.unwrap_or(String::from_str(&env, ""));

        // Confirm the wallet is registered before mutating anything.
        if !env
            .storage()
            .persistent()
            .has(&DataKey::Validator(wallet.clone()))
        {
            return Err(VerificationError::ValidatorNotFound);
        }

        // Single-wallet case: rewrite the vector for exactly this wallet.
        let mut targets: Vec<Address> = Vec::new(&env);
        targets.push_back(wallet.clone());
        Self::remove_from_validator_vector(&env, &targets);

        Self::revoke_one(&env, &admin, &wallet, &severity, &reason_str, false)
    }

    /// Continue a for-cause revocation cascade sweep that was interrupted
    /// because the validator had more than `CASCADE_LIMIT` prior approvals.
    ///
    /// Call this repeatedly (admin only) until it stops emitting
    /// `revocation_cascade_continued` events and instead emits
    /// `revocation_cascade_complete`.
    ///
    /// Returns `ValidatorNotFound` if the wallet is not registered, or
    /// `Unauthorized` if the caller is not the admin.  If no cascade is in
    /// progress (cursor absent) this is a no-op (all milestones already
    /// flagged) and emits `revocation_cascade_complete` with the total count.
    pub fn continue_revocation_cascade(env: Env, wallet: Address) -> Result<(), VerificationError> {
        require_admin(&env, &DataKey::Admin, ADMIN_BUMP_LEDGERS)?;

        // Verify the validator exists.
        if !env
            .storage()
            .persistent()
            .has(&DataKey::Validator(wallet.clone()))
        {
            return Err(VerificationError::ValidatorNotFound);
        }

        let cursor: u32 = env
            .storage()
            .persistent()
            .get(&DataKey::RevocationCascadeCursor(wallet.clone()))
            .unwrap_or(0);

        Self::run_cascade_sweep(&env, &wallet, cursor)?;
        Ok(())
    }

    /// Internal bounded cascade sweep helper.
    ///
    /// Starting from `start_index` (0-based position in `ValidatorMilestones`),
    /// flags up to `CASCADE_LIMIT` milestones as `MilestonePendingReReview`,
    /// emitting `milestone_flagged_for_rereview` for each.
    ///
    /// If the sweep is completed (fewer remaining milestones than the limit),
    /// removes the cursor and emits `revocation_cascade_complete`.
    ///
    /// If the limit is hit before the list is exhausted, persists the next
    /// cursor and emits `revocation_cascade_continued`.
    fn run_cascade_sweep(
        env: &Env,
        wallet: &Address,
        start_index: u32,
    ) -> Result<(), VerificationError> {
        // A direct persistent key per flag would make a 50-item batch exceed
        // Soroban's transaction write-entry limit once the revocation record,
        // validator index, and cursor are included. Store the flags in compact
        // validator-scoped pages instead: one bounded sweep writes at most two
        // page entries while preserving O(1) lookup by the public getter.
        let milestones_key = DataKey::ValidatorMilestones(wallet.clone());
        let milestones: Vec<MilestoneRef> = env
            .storage()
            .persistent()
            .get(&milestones_key)
            .unwrap_or_else(|| Vec::new(env));

        let total = milestones.len();
        let mut flagged_this_call: u32 = 0;
        let mut i = start_index;
        let count_key = DataKey::MilestonePendingReReviewCount(wallet.clone());
        let mut pending_count: u32 = env.storage().persistent().get(&count_key).unwrap_or(0);
        let mut page_index = pending_count / MILESTONE_FLAG_PAGE_SIZE;
        let mut page: Vec<MilestoneRef> = env
            .storage()
            .persistent()
            .get(&DataKey::MilestonePendingReReviewPage(
                wallet.clone(),
                page_index,
            ))
            .unwrap_or_else(|| Vec::new(env));

        // A repeated initial call is allowed to be idempotent. Load the
        // existing references once rather than probing/writing one key per
        // milestone, which is what previously exhausted transaction limits.
        let mut existing: Vec<MilestoneRef> = Vec::new(env);
        if start_index == 0 && pending_count > 0 {
            let page_count = pending_count.div_ceil(MILESTONE_FLAG_PAGE_SIZE);
            for p in 0..page_count {
                if let Some(entries) = env
                    .storage()
                    .persistent()
                    .get::<DataKey, Vec<MilestoneRef>>(&DataKey::MilestonePendingReReviewPage(
                        wallet.clone(),
                        p,
                    ))
                {
                    for j in 0..entries.len() {
                        existing.push_back(entries.get(j).unwrap());
                    }
                }
            }
        }

        while i < total && flagged_this_call < CASCADE_LIMIT {
            let m_ref = milestones.get(i).unwrap();
            let mut already_flagged = false;
            for j in 0..existing.len() {
                let stored = existing.get(j).unwrap();
                if stored.player_id == m_ref.player_id
                    && stored.milestone_index == m_ref.milestone_index
                {
                    already_flagged = true;
                    break;
                }
            }

            if !already_flagged {
                if page.len() >= MILESTONE_FLAG_PAGE_SIZE {
                    env.storage().persistent().set(
                        &DataKey::MilestonePendingReReviewPage(wallet.clone(), page_index),
                        &page,
                    );
                    env.storage().persistent().extend_ttl(
                        &DataKey::MilestonePendingReReviewPage(wallet.clone(), page_index),
                        PERSISTENT_TTL_MIN,
                        PERSISTENT_TTL_MAX,
                    );
                    page_index = page_index.saturating_add(1);
                    page = Vec::new(env);
                }
                page.push_back(m_ref.clone());
                pending_count =
                    safe_add_u32(pending_count, 1).map_err(|_| VerificationError::Overflow)?;
                events::milestone_flagged_for_rereview(
                    env,
                    wallet,
                    m_ref.player_id,
                    m_ref.milestone_index,
                );
            }
            flagged_this_call =
                safe_add_u32(flagged_this_call, 1).map_err(|_| VerificationError::Overflow)?;
            i = safe_add_u32(i, 1).map_err(|_| VerificationError::Overflow)?;
        }

        if !page.is_empty() {
            env.storage().persistent().set(
                &DataKey::MilestonePendingReReviewPage(wallet.clone(), page_index),
                &page,
            );
            env.storage().persistent().extend_ttl(
                &DataKey::MilestonePendingReReviewPage(wallet.clone(), page_index),
                PERSISTENT_TTL_MIN,
                PERSISTENT_TTL_MAX,
            );
            env.storage().persistent().set(&count_key, &pending_count);
            env.storage().persistent().extend_ttl(
                &count_key,
                PERSISTENT_TTL_MIN,
                PERSISTENT_TTL_MAX,
            );
        }

        let cursor_key = DataKey::RevocationCascadeCursor(wallet.clone());
        if i >= total {
            // Sweep complete — remove the cursor.
            env.storage().persistent().remove(&cursor_key);
            events::revocation_cascade_complete(env, wallet, i);
        } else {
            // More to do — persist cursor and signal continuation.
            env.storage().persistent().set(&cursor_key, &i);
            env.storage().persistent().extend_ttl(
                &cursor_key,
                PERSISTENT_TTL_MIN,
                PERSISTENT_TTL_MAX,
            );
            events::revocation_cascade_continued(env, wallet, i, flagged_this_call);
        }

        Ok(())
    }
    /// Revoke multiple validators in a single atomic transaction (admin only).
    /// Applies exactly the same per-validator logic as `revoke_validator` via
    /// the shared `revoke_one` helper, emitting one `validator_revoked` event
    /// per revocation.
    ///
    /// `ValidatorVector` is loaded and written once for the whole batch.
    ///
    /// Fails the entire batch (no state persisted) if any wallet is not
    /// registered, if the same wallet is listed more than once, or if `reason`
    /// exceeds 128 bytes.
    ///
    /// All wallets in the batch receive the same `severity` and `reason`.
    /// At most `MAX_BATCH_REVOKE` wallets are accepted; larger batches fail
    /// with `BatchTooLarge` before any state change.
    ///
    /// For `RevocationSeverity::ForCause`, validators are deactivated and their
    /// dispute votes removed immediately, but the cascade sweep is *not* run
    /// inline: a pending cursor is recorded and `continue_revocation_cascade`
    /// must be called per wallet until it emits `revocation_cascade_complete`.
    pub fn batch_revoke_validators(
        env: Env,
        wallets: Vec<Address>,
        severity: RevocationSeverity,
        reason: Option<String>,
    ) -> Result<(), VerificationError> {
        let admin = require_admin(&env, &DataKey::Admin, ADMIN_BUMP_LEDGERS)?;

        if wallets.len() > MAX_BATCH_REVOKE {
            return Err(VerificationError::BatchTooLarge);
        }
        if let Some(ref r) = reason {
            if r.len() > MAX_REVOCATION_REASON_LEN {
                return Err(VerificationError::ReasonTooLong);
            }
        }
        let reason_str = reason.unwrap_or(String::from_str(&env, ""));

        // Reject a batch that lists the same wallet twice. Clearing the active
        // flag is idempotent, but a duplicate would still be counted twice by
        // the `ActiveValidatorCount` decrement in `revoke_one` and would emit a
        // second set of revocation events, leaving the post-batch accounting
        // impossible to reason about. Rejecting up front keeps the batch atomic
        // and its counter exact.
        for i in 0..wallets.len() {
            for j in (i + 1)..wallets.len() {
                if wallets.get(i).unwrap() == wallets.get(j).unwrap() {
                    return Err(VerificationError::InvalidInput);
                }
            }
        }

        // Every wallet must already be registered, so an unknown wallet fails
        // the batch before any state is touched.
        for i in 0..wallets.len() {
            let wallet = wallets.get(i).unwrap();
            if !env.storage().persistent().has(&DataKey::Validator(wallet)) {
                return Err(VerificationError::ValidatorNotFound);
            }
        }

        // One load and one store for the whole batch.
        Self::remove_from_validator_vector(&env, &wallets);

        for i in 0..wallets.len() {
            let wallet = wallets.get(i).unwrap();
            Self::revoke_one(&env, &admin, &wallet, &severity, &reason_str, true)?;
        }
        events::batch_revoked(
            &env,
            &admin,
            wallets.len(),
            matches!(severity, RevocationSeverity::ForCause),
        );

        Ok(())
    }
    /// Register multiple validators in a single atomic transaction (admin only).
    ///
    /// Applies the same validation logic as `register_validator` to each entry.
    /// If any entry fails validation (duplicate wallet, credentials length out of bounds,
    /// or the batch would exceed the validator cap), the entire batch fails and no state
    /// changes are persisted.
    pub fn batch_register_validators(
        env: Env,
        entries: Vec<(Address, String, String, Vec<String>)>,
    ) -> Result<(), VerificationError> {
        require_admin(&env, &DataKey::Admin, ADMIN_BUMP_LEDGERS)?;
        Self::require_not_paused(&env)?;
        Self::require_initialized(&env)?;

        // Preliminary cap check: ensure the batch won't push us over MAX_VALIDATORS.
        // Cap is based on the current vector length, not TotalValidatorCount, so revoked
        // validators free slots for new registrations (#1391).
        let current_vector: Vec<Address> = env
            .storage()
            .persistent()
            .get(&DataKey::ValidatorVector)
            .unwrap_or_else(|| Vec::new(&env));
        let current_count: u32 = current_vector.len();
        let batch_len = entries.len();
        if safe_add_u32(current_count, batch_len).map_err(|_| VerificationError::Overflow)?
            > MAX_VALIDATORS
        {
            return Err(VerificationError::ValidatorCapReached);
        }

        // First pass: validate each entry without mutating state.
        for i in 0..entries.len() {
            let (wallet, credentials, affiliation, specializations) = entries.get(i).unwrap();

            Self::validate_validator_input(
                &env,
                &wallet,
                &credentials,
                &affiliation,
                &specializations,
            )?;

            // Duplicate within the batch.
            for j in 0..i {
                let (other_wallet, _, _, _) = entries.get(j).unwrap();
                if other_wallet == wallet {
                    return Err(VerificationError::ValidatorAlreadyRegistered);
                }
            }
        }

        // All validations passed – now persist the new validators.
        let mut validator_vector: Vec<Address> = env
            .storage()
            .persistent()
            .get(&DataKey::ValidatorVector)
            .unwrap_or_else(|| Vec::new(&env));

        // Read counters once before the loop; the validation pass guarantees
        // none of the entries will fail, so we can safely add `batch_len` to
        // each and write back once after the loop rather than once per entry.
        let active_count_before: u32 = env
            .storage()
            .instance()
            .get(&DataKey::ActiveValidatorCount)
            .unwrap_or(0u32);
        let total_count_before: u32 = env
            .storage()
            .instance()
            .get(&DataKey::TotalValidatorCount)
            .unwrap_or(0u32);

        for i in 0..entries.len() {
            let (wallet, credentials, affiliation, specializations) = entries.get(i).unwrap();
            // Shared with `register_validator`, so the batch path also records
            // the per-wallet registration cooldown (#1392).
            Self::write_validator(
                &env,
                wallet,
                credentials,
                affiliation,
                specializations,
                &mut validator_vector,
            )?;
        }

        // Write both counters once for the entire batch.
        env.storage().instance().set(
            &DataKey::ActiveValidatorCount,
            &safe_add_u32(active_count_before, batch_len)
                .map_err(|_| VerificationError::Overflow)?,
        );
        env.storage().instance().set(
            &DataKey::TotalValidatorCount,
            &safe_add_u32(total_count_before, batch_len)
                .map_err(|_| VerificationError::Overflow)?,
        );

        // Persist updated vector.
        env.storage()
            .persistent()
            .set(&DataKey::ValidatorVector, &validator_vector);
        env.storage().persistent().extend_ttl(
            &DataKey::ValidatorVector,
            PERSISTENT_TTL_MIN,
            PERSISTENT_TTL_MAX,
        );
        Ok(())
    }
    /// Re-activate a previously revoked validator (admin only).
    ///
    /// Sets `validator.active = true` so the validator can approve milestones
    /// again immediately without losing their milestone history or credentials
    /// (closes #475).
    ///
    /// Returns `ValidatorNotFound` if the wallet has never been registered.
    pub fn restore_validator(env: Env, wallet: Address) -> Result<(), VerificationError> {
        let admin = require_admin(&env, &DataKey::Admin, ADMIN_BUMP_LEDGERS)?;

        let mut validator: Validator = env
            .storage()
            .persistent()
            .get(&DataKey::Validator(wallet.clone()))
            .ok_or(VerificationError::ValidatorNotFound)?;

        let was_inactive = !validator.active;
        validator.active = true;
        env.storage()
            .persistent()
            .set(&DataKey::Validator(wallet.clone()), &validator);

        if was_inactive {
            let count: u32 = env
                .storage()
                .instance()
                .get(&DataKey::ActiveValidatorCount)
                .unwrap_or(0u32);
            env.storage().instance().set(
                &DataKey::ActiveValidatorCount,
                &safe_add_u32(count, 1).map_err(|_| VerificationError::Overflow)?,
            );

            // Re-add the wallet to `ValidatorVector` so registry reads
            // (`get_validators`, `get_active_validators`) see it again —
            // `revoke_validator` removes it from the vector, so a restore
            // must put it back to keep the vector in sync with the count.
            let mut validator_vector: Vec<Address> = env
                .storage()
                .persistent()
                .get(&DataKey::ValidatorVector)
                .unwrap_or_else(|| Vec::new(&env));
            // #1391: check vector cap before re-adding — if 100 new validators
            // were registered after this one was revoked, there is no room.
            if validator_vector.len() >= MAX_VALIDATORS {
                return Err(VerificationError::ValidatorCapReached);
            }
            let mut already_present = false;
            for i in 0..validator_vector.len() {
                if validator_vector.get(i).unwrap() == wallet {
                    already_present = true;
                    break;
                }
            }
            if !already_present {
                validator_vector.push_back(wallet.clone());
                env.storage()
                    .persistent()
                    .set(&DataKey::ValidatorVector, &validator_vector);
                env.storage().persistent().extend_ttl(
                    &DataKey::ValidatorVector,
                    PERSISTENT_TTL_MIN,
                    PERSISTENT_TTL_MAX,
                );
                // #1391: restore the TotalValidatorCount to stay in sync with vector length.
                let total: u32 = env
                    .storage()
                    .instance()
                    .get(&DataKey::TotalValidatorCount)
                    .unwrap_or(0u32);
                env.storage().instance().set(
                    &DataKey::TotalValidatorCount,
                    &safe_add_u32(total, 1).map_err(|_| VerificationError::Overflow)?,
                );
            }
        }

        env.storage()
            .persistent()
            .remove(&DataKey::ValidatorRevokedForCause(wallet.clone()));

        events::validator_restored(&env, &admin, &wallet);
        Ok(())
    }

    /// Recover an archived (or expired-but-not-evicted) validator entry by
    /// re-extending its TTL to the core-identity policy value (518,400 ledgers).
    ///
    /// On Soroban protocol 23+, reading an archived entry auto-restores it
    /// within the archival grace period. This entrypoint makes that recovery
    /// explicit and operator-driven, then lifts the entry's TTL back to the
    /// full documented lifetime so it cannot silently age into permanent
    /// eviction. It does NOT change `active`/`banned` flags (use
    /// `restore_validator` for reactivation).
    ///
    /// Admin-only. Returns `ValidatorRecordEvicted` if the entry has already
    /// been fully evicted (key absent) and is unrecoverable.
    pub fn restore_validator_record(env: Env, wallet: Address) -> Result<(), VerificationError> {
        let admin = require_admin(&env, &DataKey::Admin, ADMIN_BUMP_LEDGERS)?;
        let _validator: Validator = env
            .storage()
            .persistent()
            .get(&DataKey::Validator(wallet.clone()))
            .ok_or(VerificationError::ValidatorRecordEvicted)?;
        env.storage().persistent().extend_ttl(
            &DataKey::Validator(wallet.clone()),
            PERSISTENT_TTL_MIN,
            PERSISTENT_TTL_MAX,
        );
        events::validator_record_restored(&env, &admin, &wallet);
        Ok(())
    }

    /// Recover an archived (or expired-but-not-evicted) milestone entry by
    /// re-extending its TTL to the core-identity policy value (518,400 ledgers).
    ///
    /// See `restore_validator_record` for the protocol-23 archival-recovery
    /// semantics. Admin-only. Returns `MilestoneRecordEvicted` if the entry has
    /// already been fully evicted (key absent) and is unrecoverable.
    pub fn restore_milestone_record(
        env: Env,
        player_id: u64,
        index: u32,
    ) -> Result<(), VerificationError> {
        Self::require_player_not_erased(&env, player_id)?;
        let admin = require_admin(&env, &DataKey::Admin, ADMIN_BUMP_LEDGERS)?;
        let _milestone: Milestone = env
            .storage()
            .persistent()
            .get(&DataKey::Milestone(player_id, index))
            .ok_or(VerificationError::MilestoneRecordEvicted)?;
        env.storage().persistent().extend_ttl(
            &DataKey::Milestone(player_id, index),
            PERSISTENT_TTL_MIN,
            PERSISTENT_TTL_MAX,
        );
        events::milestone_record_restored(&env, &admin, player_id, index);
        Ok(())
    }

    /// Update the specialization tags for an existing validator (admin only).
    ///
    /// Replaces the validator's current `specializations` list with the supplied
    /// one. Pass an empty Vec to make the validator general-purpose (untagged).
    ///
    /// Returns `ValidatorNotFound` if the wallet has never been registered.
    pub fn set_validator_specializations(
        env: Env,
        wallet: Address,
        specializations: Vec<String>,
    ) -> Result<(), VerificationError> {
        let admin = require_admin(&env, &DataKey::Admin, ADMIN_BUMP_LEDGERS)?;
        Self::require_not_paused(&env)?;
        Self::require_initialized(&env)?;

        Self::validate_specializations(&specializations)?;

        let mut validator: Validator = env
            .storage()
            .persistent()
            .get(&DataKey::Validator(wallet.clone()))
            .ok_or(VerificationError::ValidatorNotFound)?;

        let old = validator.specializations.clone();
        validator.specializations = specializations.clone();
        env.storage()
            .persistent()
            .set(&DataKey::Validator(wallet.clone()), &validator);
        env.storage().persistent().extend_ttl(
            &DataKey::Validator(wallet.clone()),
            PERSISTENT_TTL_MIN,
            PERSISTENT_TTL_MAX,
        );

        events::validator_specialization_updated(&env, &admin, &wallet, &old, &specializations);
        Ok(())
    }

    /// Transfer a validator's identity to a new wallet address (admin only).
    ///
    /// Copies the full `Validator` record (with `wallet` updated to `new_wallet`)
    /// to `DataKey::Validator(new_wallet)`, migrates the `ValidatorMilestoneCount`
    /// counter, removes the old storage keys, and replaces `old_wallet` with
    /// `new_wallet` in `ValidatorVector` (closes #476).
    ///
    /// Returns `ValidatorNotFound` if `old_wallet` is not registered.
    /// Returns `ValidatorAlreadyRegistered` if `new_wallet` is already in the registry.
    pub fn transfer_validator(
        env: Env,
        old_wallet: Address,
        new_wallet: Address,
    ) -> Result<(), VerificationError> {
        let admin = require_admin(&env, &DataKey::Admin, ADMIN_BUMP_LEDGERS)?;

        // Ensure old wallet is registered
        let old_validator: Validator = env
            .storage()
            .persistent()
            .get(&DataKey::Validator(old_wallet.clone()))
            .ok_or(VerificationError::ValidatorNotFound)?;

        // Ensure new wallet is not already registered
        if env
            .storage()
            .persistent()
            .has(&DataKey::Validator(new_wallet.clone()))
        {
            return Err(VerificationError::ValidatorAlreadyRegistered);
        }

        // Copy the record with updated wallet field
        let new_validator = Validator {
            wallet: new_wallet.clone(),
            credentials: old_validator.credentials.clone(),
            affiliation: old_validator.affiliation.clone(),
            registered_at: old_validator.registered_at,
            active: old_validator.active,
            specializations: old_validator.specializations.clone(),
        };
        env.storage()
            .persistent()
            .set(&DataKey::Validator(new_wallet.clone()), &new_validator);

        // Migrate ValidatorMilestoneCount to new wallet
        let old_count_key = DataKey::ValidatorMilestoneCount(old_wallet.clone());
        let new_count_key = DataKey::ValidatorMilestoneCount(new_wallet.clone());
        let milestone_count: u32 = env
            .storage()
            .persistent()
            .get(&old_count_key)
            .unwrap_or(0u32);
        if milestone_count > 0 {
            env.storage()
                .persistent()
                .set(&new_count_key, &milestone_count);
        }

        // Remove old wallet keys
        env.storage()
            .persistent()
            .remove(&DataKey::Validator(old_wallet.clone()));
        env.storage().persistent().remove(&old_count_key);

        // Replace old_wallet with new_wallet in ValidatorVector
        let mut validator_vector: Vec<Address> = env
            .storage()
            .persistent()
            .get(&DataKey::ValidatorVector)
            .unwrap_or_else(|| Vec::new(&env));

        // Find index of old_wallet and replace it
        let mut found_idx: Option<u32> = None;
        for i in 0..validator_vector.len() {
            if validator_vector.get(i).unwrap() == old_wallet {
                found_idx = Some(i);
                break;
            }
        }
        if let Some(idx) = found_idx {
            validator_vector.set(idx, new_wallet.clone());
        }
        env.storage()
            .persistent()
            .set(&DataKey::ValidatorVector, &validator_vector);

        events::validator_transferred(&env, &admin, &old_wallet, &new_wallet);
        Ok(())
    }

    pub fn pause_contract(env: Env) -> Result<(), VerificationError> {
        let admin = require_admin(&env, &DataKey::Admin, ADMIN_BUMP_LEDGERS)?;
        if env
            .storage()
            .instance()
            .get::<_, bool>(&DataKey::Paused)
            .unwrap_or(false)
        {
            return Ok(());
        }
        env.storage().instance().set(&DataKey::Paused, &true);
        events::contract_paused(&env, &admin);
        Ok(())
    }

    pub fn unpause_contract(env: Env) -> Result<(), VerificationError> {
        let admin = require_admin(&env, &DataKey::Admin, ADMIN_BUMP_LEDGERS)?;
        if !env
            .storage()
            .instance()
            .get::<_, bool>(&DataKey::Paused)
            .unwrap_or(false)
        {
            return Ok(());
        }
        env.storage().instance().set(&DataKey::Paused, &false);
        events::contract_unpaused(&env, &admin);
        Ok(())
    }

    /// Pause the `approve_milestone` function independently (function-scoped circuit breaker).
    /// The whole-contract pause still takes precedence; this enables granular control
    /// when only validator milestone approval needs to be halted (e.g., validator collusion incident).
    /// All other functions (register_validator, revoke_validator, read queries) remain operational.
    /// Admin only.
    pub fn pause_approve_milestone(env: Env) -> Result<(), VerificationError> {
        require_admin(&env, &DataKey::Admin, ADMIN_BUMP_LEDGERS)?;
        let admin: Address = env
            .storage()
            .persistent()
            .get(&DataKey::Admin)
            .ok_or(VerificationError::NotInitialized)?;

        if env
            .storage()
            .instance()
            .get::<_, bool>(&DataKey::PausedApproveMilestone)
            .unwrap_or(false)
        {
            return Ok(());
        }
        env.storage()
            .instance()
            .set(&DataKey::PausedApproveMilestone, &true);
        events::approve_milestone_paused(&env, &admin);
        Ok(())
    }

    /// Unpause the `approve_milestone` function.
    /// Admin only.
    pub fn unpause_approve_milestone(env: Env) -> Result<(), VerificationError> {
        require_admin(&env, &DataKey::Admin, ADMIN_BUMP_LEDGERS)?;
        let admin: Address = env
            .storage()
            .persistent()
            .get(&DataKey::Admin)
            .ok_or(VerificationError::NotInitialized)?;

        if !env
            .storage()
            .instance()
            .get::<_, bool>(&DataKey::PausedApproveMilestone)
            .unwrap_or(false)
        {
            return Ok(());
        }
        env.storage()
            .instance()
            .set(&DataKey::PausedApproveMilestone, &false);
        events::approve_milestone_unpaused(&env, &admin);
        Ok(())
    }

    /// Upgrade the contract WASM. Admin auth required.
    /// Persistent storage (including Admin) survives this call.
    pub fn upgrade(
        env: Env,
        new_wasm_hash: soroban_sdk::BytesN<32>,
    ) -> Result<(), VerificationError> {
        let admin = require_admin(&env, &DataKey::Admin, ADMIN_BUMP_LEDGERS)?;
        events::contract_upgraded(&env, &admin, &new_wasm_hash);
        env.deployer().update_current_contract_wasm(new_wasm_hash);
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Milestone approval
    // -------------------------------------------------------------------------

    /// Approve a player milestone. Caller must be a registered, active validator.
    ///
    /// After storing the milestone, this function calls `progress.advance_level`
    /// on the registered progress contract so both state changes happen atomically
    /// in the same Stellar transaction.
    ///
    /// Each milestone records the Stellar ledger sequence number for
    /// tamper-proof auditability.
    ///
    /// NOTE: Age validation of the evidence is the responsibility of the off-chain
    /// validator review process.
    ///
    /// Returns the milestone index for this player.
    pub fn approve_milestone(
        env: Env,
        validator_wallet: Address,
        player_id: u64,
        description: String,
        evidence_hash: String,
        milestone_category: Option<String>,
    ) -> Result<u32, VerificationError> {
        Self::require_not_paused(&env)?;
        Self::require_initialized(&env)?;
        Self::require_approve_milestone_not_paused(&env)?;
        Self::require_player_not_erased(&env, player_id)?;
        validator_wallet.require_auth();

        // Once an operator has opted into k-of-n threshold mode there is no
        // single-signature bypass — see `DEFAULT_MILESTONE_THRESHOLD` and
        // `attest_milestone`.
        if Self::get_milestone_threshold(env.clone()) > 1 {
            return Err(VerificationError::ThresholdModeRequiresAttestation);
        }

        if description.len() < MIN_DESCRIPTION_LEN || description.len() > MAX_DESCRIPTION_LEN {
            return Err(VerificationError::InvalidInput);
        }

        // Validate the optional category tag length
        if let Some(ref category) = milestone_category {
            if category.is_empty() || category.len() > MAX_SPECIALIZATION_TAG_LEN {
                return Err(VerificationError::InvalidInput);
            }
        }

        // Execution order is intentional: auth -> format -> state -> write.
        // Reject malformed evidence before paying for persistent validator storage,
        // then reuse the loaded Validator throughout the shared commit path.
        validate_cid(&evidence_hash).map_err(|_| VerificationError::InvalidInput)?;

        // Verify the caller is an active validator
        let validator: Validator = env
            .storage()
            .persistent()
            .get(&DataKey::Validator(validator_wallet.clone()))
            .ok_or(VerificationError::ValidatorNotFound)?;

        if !validator.active {
            return Err(VerificationError::ValidatorInactive);
        }

        // Specialization check: when a milestone category is provided, the validator
        // must have that category in their specializations list.  When category is
        // absent the check is skipped entirely, preserving existing behaviour.
        if let Some(ref category) = milestone_category {
            let mut matched = false;
            for i in 0..validator.specializations.len() {
                if validator.specializations.get(i).unwrap() == *category {
                    matched = true;
                    break;
                }
            }
            if !matched {
                return Err(VerificationError::SpecializationMismatch);
            }
        }

        Self::commit_approved_milestone(
            &env,
            &validator_wallet,
            &validator,
            player_id,
            description,
            evidence_hash,
            Vec::from_array(&env, [validator_wallet.clone()]),
        )
    }

    /// Cast one independent, asynchronous vote toward a k-of-n threshold
    /// milestone claim.
    ///
    /// Canonical claim *identity* is `(player_id, evidence_hash)` — description
    /// text is intentionally excluded from the storage key. Within a voting
    /// round, however, every vote must commit to the same description content:
    /// the first voter of the round locks `description` + `description_hash =
    /// sha256(description)`, and later voters whose description hashes differ
    /// are rejected with `DescriptionMismatch` (issue #1397). On round expiry
    /// the description resets — the first voter of the new round sets it again.
    ///
    /// Storage is bounded and O(threshold) per vote: each vote touches one
    /// `PendingMilestoneClaim` (including a bounded `voters` list), one
    /// per-(claim, validator) vote marker, and the validator's pending-ref
    /// list. Vote-key TTL is aligned with the voting window (issue #1398).
    ///
    /// Once `threshold` distinct active validators have voted within the
    /// window, this call commits the `Milestone` and cross-calls
    /// `progress.advance_level`.
    pub fn attest_milestone(
        env: Env,
        validator_wallet: Address,
        player_id: u64,
        description: String,
        evidence_hash: String,
    ) -> Result<AttestationStatus, VerificationError> {
        Self::require_not_paused(&env)?;
        Self::require_initialized(&env)?;
        Self::require_approve_milestone_not_paused(&env)?;
        Self::require_player_not_erased(&env, player_id)?;
        validator_wallet.require_auth();

        if description.len() < MIN_DESCRIPTION_LEN || description.len() > MAX_DESCRIPTION_LEN {
            return Err(VerificationError::InvalidInput);
        }
        validate_cid(&evidence_hash).map_err(|_| VerificationError::InvalidInput)?;

        let validator: Validator = env
            .storage()
            .persistent()
            .get(&DataKey::Validator(validator_wallet.clone()))
            .ok_or(VerificationError::ValidatorNotFound)?;
        if !validator.active {
            return Err(VerificationError::ValidatorInactive);
        }

        if env
            .storage()
            .persistent()
            .has(&DataKey::EvidenceUsed(evidence_hash.clone()))
        {
            return Err(VerificationError::DuplicateEvidence);
        }

        let configured_threshold = Self::get_milestone_threshold(env.clone());
        let window_secs = Self::get_voting_window_secs(env.clone());
        let now = env.ledger().timestamp();
        let desc_hash = Self::hash_description(&env, &description);

        let claim_key = DataKey::PendingMilestoneClaim(player_id, evidence_hash.clone());
        let mut claim: PendingMilestoneClaim = env
            .storage()
            .persistent()
            .get(&claim_key)
            .unwrap_or(PendingMilestoneClaim {
                player_id,
                evidence_hash: evidence_hash.clone(),
                description: description.clone(),
                description_hash: desc_hash.clone(),
                vote_count: 0,
                round: 0,
                created_at: now,
                threshold: configured_threshold,
                voters: Vec::new(&env),
            });

        // Expire a stale sub-threshold round: delete prior vote keys, bump
        // round, reset tally. The first voter of the new round sets description.
        if claim.vote_count > 0 && now.saturating_sub(claim.created_at) > window_secs {
            Self::delete_claim_round_votes(&env, &claim);
            claim.round = claim.round.saturating_add(1);
            claim.vote_count = 0;
            claim.created_at = now;
            claim.threshold = configured_threshold;
            claim.voters = Vec::new(&env);
            events::attestation_window_expired(&env, player_id, &evidence_hash, claim.round);
        }

        if claim.vote_count > 0 {
            if desc_hash != claim.description_hash {
                return Err(VerificationError::DescriptionMismatch);
            }
        } else {
            // First voter of this round locks description + hash.
            claim.description = description.clone();
            claim.description_hash = desc_hash.clone();
        }

        let vote_key = DataKey::PendingMilestoneVote(
            player_id,
            evidence_hash.clone(),
            claim.round,
            validator_wallet.clone(),
        );
        if env.storage().persistent().has(&vote_key) {
            return Err(VerificationError::DuplicateAttestation);
        }

        let pending_votes_key = DataKey::ValidatorPendingVotes(validator_wallet.clone());
        let existing_refs: Vec<PendingVoteRef> = env
            .storage()
            .persistent()
            .get(&pending_votes_key)
            .unwrap_or_else(|| Vec::new(&env));
        let mut live_refs: Vec<PendingVoteRef> = Vec::new(&env);
        for i in 0..existing_refs.len() {
            let vref = existing_refs.get(i).unwrap();
            if vref.player_id == player_id && vref.evidence_hash == evidence_hash {
                if vref.round == claim.round {
                    live_refs.push_back(vref);
                }
                continue;
            }
            let other_key =
                DataKey::PendingMilestoneClaim(vref.player_id, vref.evidence_hash.clone());
            if let Some(other_claim) = env
                .storage()
                .persistent()
                .get::<DataKey, PendingMilestoneClaim>(&other_key)
            {
                if other_claim.round == vref.round {
                    live_refs.push_back(vref);
                }
            }
        }
        if live_refs.len() >= MAX_PENDING_VOTES_PER_VALIDATOR {
            return Err(VerificationError::TooManyPendingVotes);
        }

        claim.vote_count =
            safe_add_u32(claim.vote_count, 1).map_err(|_| VerificationError::Overflow)?;
        claim.voters.push_back(validator_wallet.clone());

        let (ttl_min, ttl_max) = Self::attestation_vote_ttl(window_secs);
        env.storage().persistent().set(&vote_key, &now);
        env.storage()
            .persistent()
            .extend_ttl(&vote_key, ttl_min, ttl_max);

        live_refs.push_back(PendingVoteRef {
            player_id,
            evidence_hash: evidence_hash.clone(),
            round: claim.round,
        });
        env.storage()
            .persistent()
            .set(&pending_votes_key, &live_refs);
        env.storage().persistent().extend_ttl(
            &pending_votes_key,
            PERSISTENT_TTL_MIN,
            PERSISTENT_TTL_MAX,
        );

        events::attestation_recorded(
            &env,
            &validator_wallet,
            player_id,
            &evidence_hash,
            claim.vote_count,
            claim.threshold,
            &claim.description_hash,
        );

        if claim.vote_count >= claim.threshold {
            Self::delete_claim_round_votes(&env, &claim);
            env.storage().persistent().remove(&claim_key);
            let index = Self::commit_approved_milestone(
                &env,
                &validator_wallet,
                &validator,
                player_id,
                claim.description.clone(),
                evidence_hash.clone(),
                claim.voters.clone(),
            )?;
            Ok(AttestationStatus::Committed(index))
        } else {
            let vote_count = claim.vote_count;
            env.storage().persistent().set(&claim_key, &claim);
            env.storage().persistent().extend_ttl(
                &claim_key,
                PERSISTENT_TTL_MIN,
                PERSISTENT_TTL_MAX,
            );
            Ok(AttestationStatus::Pending(vote_count))
        }
    }

    /// Return the current accumulator state for a (player_id, evidence_hash)
    /// claim, if one is open. Returns `None` once the claim commits (or is
    /// pruned) or before any validator has attested to it.
    ///
    /// **Expiry**: an expired (window-elapsed, sub-threshold) claim remains
    /// readable here until `prune_expired_claim` deletes it or the next
    /// `attest_milestone` starts a fresh round. Callers that need expiry
    /// status should also call `is_attestation_window_expired`.
    pub fn get_pending_claim(
        env: Env,
        player_id: u64,
        evidence_hash: String,
    ) -> Option<PendingMilestoneClaim> {
        env.storage()
            .persistent()
            .get(&DataKey::PendingMilestoneClaim(player_id, evidence_hash))
    }

    /// Whether an open claim can still reach its snapshotted threshold given
    /// the current active validator count (issue #1613). `false` when no claim
    /// is open. Revocation aborts claims that become unreachable, so an open
    /// claim is normally reachable; this also covers a claim whose validators
    /// were removed by other means.
    pub fn is_pending_claim_reachable(env: Env, player_id: u64, evidence_hash: String) -> bool {
        let claim: Option<PendingMilestoneClaim> = env
            .storage()
            .persistent()
            .get(&DataKey::PendingMilestoneClaim(player_id, evidence_hash));
        let active: u32 = env
            .storage()
            .instance()
            .get(&DataKey::ActiveValidatorCount)
            .unwrap_or(0u32);
        matches!(claim, Some(c) if c.threshold <= active)
    }

    /// Whether `validator_wallet` has an active (not-yet-expired,
    /// not-yet-committed) vote recorded for this claim's current round.
    pub fn has_attested(
        env: Env,
        player_id: u64,
        evidence_hash: String,
        validator_wallet: Address,
    ) -> bool {
        let claim: Option<PendingMilestoneClaim> =
            env.storage()
                .persistent()
                .get(&DataKey::PendingMilestoneClaim(
                    player_id,
                    evidence_hash.clone(),
                ));
        match claim {
            Some(c) => {
                // Round-bumping on expiry is lazy — it only happens inside
                // the next `attest_milestone` call for this claim, so a
                // claim can sit in storage past its window with `c.round`
                // still pointing at the stale round. Without this check,
                // this function would report `true` for a vote that will
                // not count toward any future threshold-cross, contradicting
                // its own "not-yet-expired" contract.
                let window = Self::get_voting_window_secs(env.clone());
                let expired = c.vote_count > 0
                    && env.ledger().timestamp().saturating_sub(c.created_at) > window;
                if expired {
                    return false;
                }
                env.storage()
                    .persistent()
                    .has(&DataKey::PendingMilestoneVote(
                        player_id,
                        evidence_hash,
                        c.round,
                        validator_wallet,
                    ))
            }
            None => false,
        }
    }

    /// Whether the claim's current voting round has exceeded the configured
    /// window without reaching threshold. `true` means the next
    /// `attest_milestone` call for this (player_id, evidence_hash) will
    /// start a fresh round rather than counting toward the existing tally.
    /// Returns `false` when no claim is open (nothing to expire).
    pub fn is_attestation_window_expired(env: Env, player_id: u64, evidence_hash: String) -> bool {
        let claim: Option<PendingMilestoneClaim> = env
            .storage()
            .persistent()
            .get(&DataKey::PendingMilestoneClaim(player_id, evidence_hash));
        match claim {
            Some(c) if c.vote_count > 0 => {
                let window = Self::get_voting_window_secs(env.clone());
                env.ledger().timestamp().saturating_sub(c.created_at) > window
            }
            _ => false,
        }
    }

    /// Permissionless cleanup for an abandoned / expired pending claim
    /// (issue #1398). Deletes the claim and every `PendingMilestoneVote`
    /// / `ValidatorPendingVotes` ref for its current round.
    ///
    /// Returns `ClaimNotFound` if no claim exists, `ClaimNotExpired` if the
    /// voting window has not yet elapsed.
    pub fn prune_expired_claim(
        env: Env,
        player_id: u64,
        evidence_hash: String,
    ) -> Result<(), VerificationError> {
        Self::require_not_paused(&env)?;
        Self::require_initialized(&env)?;

        let claim_key = DataKey::PendingMilestoneClaim(player_id, evidence_hash.clone());
        let claim: PendingMilestoneClaim = env
            .storage()
            .persistent()
            .get(&claim_key)
            .ok_or(VerificationError::ClaimNotFound)?;

        let window = Self::get_voting_window_secs(env.clone());
        let expired = claim.vote_count > 0
            && env.ledger().timestamp().saturating_sub(claim.created_at) > window;
        if !expired {
            return Err(VerificationError::ClaimNotExpired);
        }

        Self::delete_claim_round_votes(&env, &claim);
        env.storage().persistent().remove(&claim_key);
        Ok(())
    }

    /// Register an ed25519 public key used to verify off-chain milestone
    /// attestations for `wallet`.
    ///
    /// The key is stored explicitly (not derived from the Stellar G-address) so
    /// validators can register a dedicated attestation keypair. Callers must be
    /// the wallet itself or the contract admin. Rejects the all-zero key.
    pub fn register_attestation_key(
        env: Env,
        wallet: Address,
        public_key: BytesN<32>,
    ) -> Result<(), VerificationError> {
        Self::require_not_paused(&env)?;
        Self::require_initialized(&env)?;
        // Self-authorized: the validator registers their own attestation key.
        wallet.require_auth();

        let zero = BytesN::<32>::from_array(&env, &[0u8; 32]);
        if public_key == zero {
            return Err(VerificationError::InvalidInput);
        }

        // Wallet must already be an active validator.
        let validator: Validator = env
            .storage()
            .persistent()
            .get(&DataKey::Validator(wallet.clone()))
            .ok_or(VerificationError::ValidatorNotFound)?;
        if !validator.active {
            return Err(VerificationError::ValidatorInactive);
        }

        // If this pubkey was previously bound to another wallet, reject.
        if let Some(existing_owner) = env
            .storage()
            .persistent()
            .get::<DataKey, Address>(&DataKey::AttestationKeyOwner(public_key.clone()))
        {
            if existing_owner != wallet {
                return Err(VerificationError::InvalidInput);
            }
        }

        // Clear the previous reverse index if rotating keys.
        let rotated_from = if let Some(old_key) = env
            .storage()
            .persistent()
            .get::<DataKey, BytesN<32>>(&DataKey::AttestationKey(wallet.clone()))
        {
            if old_key != public_key {
                env.storage()
                    .persistent()
                    .remove(&DataKey::AttestationKeyOwner(old_key.clone()));
                Some(old_key)
            } else {
                None
            }
        } else {
            None
        };

        env.storage()
            .persistent()
            .set(&DataKey::AttestationKey(wallet.clone()), &public_key);
        env.storage().persistent().extend_ttl(
            &DataKey::AttestationKey(wallet.clone()),
            PERSISTENT_TTL_MIN,
            PERSISTENT_TTL_MAX,
        );
        env.storage()
            .persistent()
            .set(&DataKey::AttestationKeyOwner(public_key.clone()), &wallet);
        env.storage().persistent().extend_ttl(
            &DataKey::AttestationKeyOwner(public_key.clone()),
            PERSISTENT_TTL_MIN,
            PERSISTENT_TTL_MAX,
        );
        events::attestation_key_registered(&env, &wallet, &public_key, &rotated_from);
        Ok(())
    }

    /// Relayer-submitted milestone approval backed by an off-chain ed25519
    /// attestation (issue #703).
    ///
    /// `relayer` pays fees / authorizes the Soroban transaction but need not be
    /// the validator. Validator identity is taken exclusively from the signed
    /// `attestation.validator_wallet` after `env.crypto().ed25519_verify`
    /// succeeds against that wallet's registered attestation key.
    ///
    /// Commits via the same `commit_approved_milestone` path `approve_milestone`
    /// uses, on the strength of exactly one signature — so it is gated by
    /// k-of-n threshold mode identically: once `get_milestone_threshold() > 1`,
    /// this call rejects with `ThresholdModeRequiresAttestation` and
    /// `attest_milestone` becomes the only path to commit. Without this gate,
    /// this relay path would remain a single-signature bypass of a configured
    /// threshold policy even after `approve_milestone` itself was closed.
    pub fn submit_attested_milestone(
        env: Env,
        relayer: Address,
        attestation: MilestoneAttestation,
        signature: BytesN<64>,
    ) -> Result<u32, VerificationError> {
        Self::require_not_paused(&env)?;
        Self::require_initialized(&env)?;
        Self::require_approve_milestone_not_paused(&env)?;
        Self::require_player_not_erased(&env, attestation.player_id)?;
        // Relayer authorizes fee payment only — holds no special privilege.
        relayer.require_auth();

        // Once an operator has opted into k-of-n threshold mode, a single
        // validator's off-chain-signed attestation must not be able to
        // commit a milestone unilaterally either — this path calls the same
        // `commit_approved_milestone` as `approve_milestone` on the strength
        // of exactly one signature, so it needs the identical gate or it
        // becomes an unmonitored bypass of the entire threshold mechanism.
        if Self::get_milestone_threshold(env.clone()) > 1 {
            return Err(VerificationError::ThresholdModeRequiresAttestation);
        }

        // Cross-deployment / cross-network binding (checked before verify so a
        // stolen signature for another instance fails closed without relying on
        // signature mismatch alone).
        if attestation.contract_id != env.current_contract_address() {
            return Err(VerificationError::InvalidAttestation);
        }
        if attestation.network_id != env.ledger().network_id() {
            return Err(VerificationError::InvalidAttestation);
        }

        if attestation.description.len() < MIN_DESCRIPTION_LEN
            || attestation.description.len() > MAX_DESCRIPTION_LEN
        {
            return Err(VerificationError::InvalidInput);
        }
        validate_cid(&attestation.evidence_hash).map_err(|_| VerificationError::InvalidInput)?;

        // Load registered pubkey for the wallet named in the signed payload.
        let public_key: BytesN<32> = env
            .storage()
            .persistent()
            .get(&DataKey::AttestationKey(
                attestation.validator_wallet.clone(),
            ))
            .ok_or(VerificationError::AttestationKeyNotFound)?;

        // Identity must match the reverse index for this pubkey (defeats
        // registering key K under wallet A while embedding wallet B in a
        // separately-crafted payload — the signed wallet must own the key).
        let key_owner: Address = env
            .storage()
            .persistent()
            .get(&DataKey::AttestationKeyOwner(public_key.clone()))
            .ok_or(VerificationError::AttestationKeyNotFound)?;
        if key_owner != attestation.validator_wallet {
            return Err(VerificationError::InvalidAttestation);
        }

        let message = Self::attestation_message(&env, &attestation);
        // Host panics on failure → transaction abort. Pre-checks above ensure
        // binding/key errors return typed VerificationError first.
        env.crypto()
            .ed25519_verify(&public_key, &message, &signature);

        // Validator attribution comes from the verified payload only.
        let validator_wallet = attestation.validator_wallet.clone();

        let validator: Validator = env
            .storage()
            .persistent()
            .get(&DataKey::Validator(validator_wallet.clone()))
            .ok_or(VerificationError::ValidatorNotFound)?;
        if !validator.active {
            return Err(VerificationError::ValidatorInactive);
        }

        // ── Expiry checks (issue #1381) ──
        let now = env.ledger().timestamp();
        if attestation.expires_at <= now {
            return Err(VerificationError::AttestationExpired);
        }
        if attestation.expires_at > now.saturating_add(MAX_ATTESTATION_FUTURE_TOLERANCE_SECS) {
            return Err(VerificationError::AttestationWindowTooLarge);
        }

        // ── Bitmap nonce verification (issue #1381) ──
        // Replaces the previous strictly-increasing single `u64` nonce check with
        // a 256-bit sliding window: nonces within [base, base+255] are accepted
        // (each at most once); nonces >= base+256 advance the window forward.
        let base_key = DataKey::AttestationNonceBase(validator_wallet.clone());
        let bitmap_key = DataKey::AttestationNonceBitmap(validator_wallet.clone());

        let mut base: u64 = env.storage().persistent().get(&base_key).unwrap_or(0u64);

        let mut bitmap: Bytes = env
            .storage()
            .persistent()
            .get(&bitmap_key)
            .unwrap_or_else(|| Bytes::from_array(&env, &[0u8; 32]));

        // Reject nonces that fall behind the current window.
        if attestation.nonce < base {
            return Err(VerificationError::InvalidNonce);
        }

        // If the nonce is far ahead, advance the window base to it and
        // reset the bitmap (old accepted nonces are now below `base`).
        if attestation.nonce >= base.saturating_add(ATTESTATION_NONCE_BITMAP_BITS as u64) {
            base = attestation.nonce;
            bitmap = Bytes::from_array(&env, &[0u8; 32]);
        }

        let bit_index = (attestation.nonce - base) as u32;
        let byte_index = bit_index / 8;
        let bit_in_byte = bit_index % 8;

        let byte = bitmap.get(byte_index).unwrap_or_default();
        let mask = 1u8 << bit_in_byte;

        if byte & mask != 0 {
            // This nonce has already been consumed.
            return Err(VerificationError::InvalidNonce);
        }

        // Mark the nonce as consumed.
        let new_byte = byte | mask;
        bitmap.set(byte_index, new_byte);

        let index = Self::commit_approved_milestone(
            &env,
            &validator_wallet,
            &validator,
            attestation.player_id,
            attestation.description.clone(),
            attestation.evidence_hash.clone(),
            Vec::from_array(&env, [validator_wallet.clone()]),
        )?;

        // Persist the bitmap nonce state after successful commit.
        env.storage().persistent().set(&base_key, &base);
        env.storage()
            .persistent()
            .extend_ttl(&base_key, PERSISTENT_TTL_MIN, PERSISTENT_TTL_MAX);
        env.storage().persistent().set(&bitmap_key, &bitmap);
        env.storage()
            .persistent()
            .extend_ttl(&bitmap_key, PERSISTENT_TTL_MIN, PERSISTENT_TTL_MAX);

        Ok(index)
    }

    /// Return the highest accepted attestation nonce for `wallet` (0 if none).
    ///
    /// Computed from the bitmap base and the highest set bit, so indexers that
    /// only need a progress indicator continue to work without changes.
    pub fn get_attestation_nonce(env: Env, wallet: Address) -> u64 {
        let base: u64 = env
            .storage()
            .persistent()
            .get(&DataKey::AttestationNonceBase(wallet.clone()))
            .unwrap_or(0u64);
        let bitmap: Bytes = env
            .storage()
            .persistent()
            .get(&DataKey::AttestationNonceBitmap(wallet))
            .unwrap_or_else(|| Bytes::from_array(&env, &[0u8; 32]));

        // Find the highest set bit by scanning bytes from the end.
        for byte_idx in (0..32u32).rev() {
            let byte = bitmap.get(byte_idx).unwrap_or(0u8);
            if byte != 0 {
                // Find the highest set bit in this byte (bit 7 down to bit 0).
                for bit_idx in (0..8u32).rev() {
                    if (byte >> bit_idx) & 1 != 0 {
                        let bit = byte_idx * 8 + bit_idx;
                        return base + bit as u64;
                    }
                }
            }
        }
        base
    }

    /// Return the registered attestation public key for `wallet`, if any.
    pub fn get_attestation_key(env: Env, wallet: Address) -> Result<BytesN<32>, VerificationError> {
        env.storage()
            .persistent()
            .get(&DataKey::AttestationKey(wallet))
            .ok_or(VerificationError::AttestationKeyNotFound)
    }

    // -------------------------------------------------------------------------
    // Queries
    // -------------------------------------------------------------------------

    pub fn get_milestone(
        env: Env,
        player_id: u64,
        index: u32,
    ) -> Result<Milestone, VerificationError> {
        let milestone = env
            .storage()
            .persistent()
            .get(&DataKey::Milestone(player_id, index))
            .ok_or(VerificationError::MilestoneNotFound)?;
        env.storage().persistent().extend_ttl(
            &DataKey::Milestone(player_id, index),
            PERSISTENT_TTL_MIN,
            PERSISTENT_TTL_MAX,
        );
        Ok(milestone)
    }

    pub fn get_milestone_with_status(
        env: Env,
        player_id: u64,
        index: u32,
    ) -> Result<types::MilestoneWithValidatorStatus, VerificationError> {
        let milestone = Self::get_milestone(env.clone(), player_id, index)?;
        let validator_status = Self::get_validator_status(env, milestone.validator.clone());
        Ok(types::MilestoneWithValidatorStatus {
            milestone,
            validator_status,
        })
    }

    pub fn get_milestone_count(env: Env, player_id: u64) -> u32 {
        env.storage()
            .persistent()
            .get(&DataKey::MilestoneCounter(player_id))
            .unwrap_or(0u32)
    }

    /// Return the complete set of validator wallets that co-attested
    /// the committed milestone at `(player_id, milestone_index)`.
    ///
    /// For sub-threshold milestones (never committed) this returns an
    /// empty vec. For single-validator `approve_milestone` calls the
    /// vec contains exactly one entry (the primary validator). For
    /// threshold-mode `attest_milestone` the vec contains all k attestors.
    pub fn get_milestone_attestors(env: Env, player_id: u64, milestone_index: u32) -> Vec<Address> {
        env.storage()
            .persistent()
            .get(&DataKey::MilestoneAttestors(player_id, milestone_index))
            .unwrap_or_else(|| Vec::new(&env))
    }

    /// Return all milestones for a player with `approved_at >= since_timestamp`.
    ///
    /// Mirrors [`progress::get_history_since`] semantics exactly: iterates the
    /// per-player milestone sequence (indices `1..=count`) and filters in-memory
    /// by `approved_at`, returning entries in approval order (oldest first).
    ///
    /// An indexer that already tracks the timestamp of the last milestone it
    /// processed can pass that timestamp to fetch only new approvals, avoiding
    /// a full re-fetch of the player's entire milestone list on every sync.
    ///
    /// Returns an empty `Vec` when the player has no milestones or when none
    /// satisfy the timestamp predicate.
    pub fn get_milestones_since(env: Env, player_id: u64, since_timestamp: u64) -> Vec<Milestone> {
        let count: u32 = env
            .storage()
            .persistent()
            .get(&DataKey::MilestoneCounter(player_id))
            .unwrap_or(0u32);

        let mut result: Vec<Milestone> = Vec::new(&env);
        for i in 1..=count {
            let key = DataKey::Milestone(player_id, i);
            if let Some(milestone) = env.storage().persistent().get::<DataKey, Milestone>(&key) {
                if milestone.approved_at >= since_timestamp {
                    // Keep-alive: extend TTL on read so accessed milestone
                    // records are not silently archived.
                    env.storage().persistent().extend_ttl(
                        &key,
                        PERSISTENT_TTL_MIN,
                        PERSISTENT_TTL_MAX,
                    );
                    result.push_back(milestone);
                }
            }
        }
        result
    }

    pub fn get_validator_milestone_count(env: Env, wallet: Address) -> u32 {
        env.storage()
            .persistent()
            .get(&DataKey::ValidatorMilestoneCount(wallet))
            .unwrap_or(0u32)
    }

    /// Returns the number of currently active (non-revoked) validators.
    pub fn get_active_validator_count(env: Env) -> u32 {
        env.storage()
            .instance()
            .get(&DataKey::ActiveValidatorCount)
            .unwrap_or(0u32)
    }

    /// Returns the number of validators currently in the live registry
    /// (i.e. `ValidatorVector.len()` — active validators only).
    ///
    /// This count equals `ActiveValidatorCount` under normal operation.
    /// The cap check in `register_validator` / `batch_register_validators`
    /// is also based on this value, so revoking a validator immediately
    /// frees a slot for a new registration (#1391).
    ///
    /// Use `get_active_validator_count` for the same value with the same
    /// semantics; this function is retained for backward compatibility and
    /// as the pre-registration cap pre-check described in the README.
    pub fn get_validator_count(env: Env) -> u32 {
        env.storage()
            .instance()
            .get(&DataKey::TotalValidatorCount)
            .unwrap_or(0u32)
    }

    /// Platform-wide milestone count as a `u32`. Saturates at `u32::MAX`;
    /// use [`get_total_milestone_count_u64`](Self::get_total_milestone_count_u64)
    /// for the exact value.
    pub fn get_total_milestone_count(env: Env) -> u32 {
        env.storage()
            .instance()
            .get(&DataKey::TotalMilestoneCount)
            .unwrap_or(0u32)
    }

    /// Exact platform-wide milestone count (#1454). Contracts upgraded from a
    /// version without the u64 counter report the legacy u32 count until the
    /// next approval seeds the u64 key from it.
    pub fn get_total_milestone_count_u64(env: Env) -> u64 {
        Self::read_total_milestone_count_u64(&env)
    }

    pub fn get_active_disputes_count(env: Env) -> u32 {
        env.storage()
            .instance()
            .get(&DataKey::ActiveDisputesCount)
            .unwrap_or(0u32)
    }

    /// Return a bounded, paginated page of currently-unresolved
    /// `(player_id, milestone_index)` dispute keys, platform-wide.
    ///
    /// The underlying index (`DataKey::OpenDisputeIndex`) is maintained at
    /// write-time: `dispute_milestone` appends an entry and `resolve_dispute`
    /// removes it, so the index always reflects exactly the set of open
    /// disputes — no full scan is required at query time.
    ///
    /// **Pagination**: `offset` is a zero-based item offset into the index;
    /// `limit` is clamped to 1..=50 per page. A `limit` of 0 is treated
    /// as 1. This matches the convention used by `get_global_milestone_index`,
    /// `get_validator_milestones_page_v2`, and `get_scout_contacts_page`.
    ///
    /// **Ordering**: entries are returned in insertion order (oldest first).
    pub fn list_disputes_page(env: Env, offset: u32, limit: u32) -> Vec<(u64, u32, u32)> {
        let open_index: Vec<(u64, u32, u32)> = env
            .storage()
            .persistent()
            .get(&DataKey::OpenDisputeIndex)
            .unwrap_or_else(|| Vec::new(&env));

        let total = open_index.len();
        let cap = if limit == 0 { 1 } else { limit.min(50) };
        let mut page: Vec<(u64, u32, u32)> = Vec::new(&env);
        let mut i = offset;
        while i < total && page.len() < cap {
            page.push_back(open_index.get(i).unwrap());
            i += 1;
        }
        page
    }

    /// Return a bounded, paginated page of the global milestone index.
    ///
    /// The underlying ring buffer (`DataKey::GlobalMilestoneSlot`) holds
    /// the most recent `MAX_GLOBAL_MILESTONE_INDEX` entries.  Older
    /// entries are evicted in FIFO order.
    ///
    /// **Pagination**: `offset` is a zero-based item offset into the
    /// ring buffer; `limit` is clamped to 1..=50 per page. A `limit`
    /// of 0 is treated as 1. This matches the convention used by
    /// `list_disputes_page`, `get_validator_milestones_page_v2`, and
    /// `get_scout_contacts_page`.
    ///
    /// **Ordering**: entries are returned in insertion order (oldest
    /// first).
    pub fn get_global_milestone_index(
        env: Env,
        offset: u32,
        limit: u32,
    ) -> GlobalMilestoneIndexPage {
        // ── Ring-buffer read ──────────────────────────────────────────────────
        //
        // State layout:
        //   GlobalMilestoneWriteHead  (instance, u32) — counts writes until the
        //     buffer first fills, then stays in [CAP, 2*CAP) (see
        //     `push_global_milestone`); only `head % CAP` and `head >= CAP`
        //     are meaningful.
        //   GlobalMilestoneSlot(slot) (persistent, GlobalMilestoneEntry) — one
        //     live entry at slot = write_index % MAX_GLOBAL_MILESTONE_INDEX.
        //
        // Pagination semantics (insertion order, oldest-first):
        //   live_count = min(write_head, CAP)
        //   If write_head < CAP: slots 0..write_head are filled in write order.
        //   If write_head >= CAP: oldest slot = write_head % CAP, wrapping around.
        //
        // offset=0 → oldest surviving entry; offset=live_count-1 → newest.

        let write_head: u32 = env
            .storage()
            .instance()
            .get(&DataKey::GlobalMilestoneWriteHead)
            .unwrap_or(0u32);

        let cap = MAX_GLOBAL_MILESTONE_INDEX;
        let live_count = write_head.min(cap);
        let page_cap = if limit == 0 { 1 } else { limit.min(50) };

        let mut entries = Vec::new(&env);

        if live_count == 0 || offset >= live_count || page_cap == 0 {
            return GlobalMilestoneIndexPage {
                entries,
                total: live_count,
            };
        }

        // When write_head < cap the oldest slot is always 0.
        // When write_head >= cap the oldest slot is write_head % cap (that
        // slot was written earliest among the surviving entries and will be
        // overwritten next).
        let oldest_slot = if write_head < cap {
            0u32
        } else {
            write_head % cap
        };

        let mut i = offset;
        while i < live_count && entries.len() < page_cap {
            let slot = (oldest_slot + i) % cap;
            if let Some(entry) = env
                .storage()
                .persistent()
                .get::<DataKey, GlobalMilestoneEntry>(&DataKey::GlobalMilestoneSlot(slot))
            {
                entries.push_back(entry);
            }
            i += 1;
        }

        GlobalMilestoneIndexPage {
            entries,
            total: live_count,
        }
    }

    pub fn get_validator(env: Env, wallet: Address) -> Result<Validator, VerificationError> {
        let validator = env
            .storage()
            .persistent()
            .get(&DataKey::Validator(wallet.clone()))
            .ok_or(VerificationError::ValidatorNotFound)?;
        // Keep-alive: extend TTL on read to preserve validator registration status over time.
        env.storage().persistent().extend_ttl(
            &DataKey::Validator(wallet),
            PERSISTENT_TTL_MIN,
            PERSISTENT_TTL_MAX,
        );
        Ok(validator)
    }

    /// Return every milestone approved by `wallet`.
    ///
    /// > **Deprecated**: this legacy method is unbounded. High-volume callers should use
    /// `get_validator_milestones_page` to keep response sizes bounded.
    pub fn get_validator_milestones(env: Env, wallet: Address) -> Vec<MilestoneRef> {
        let key = DataKey::ValidatorMilestones(wallet);
        let list: Vec<MilestoneRef> = env
            .storage()
            .persistent()
            .get(&key)
            .unwrap_or_else(|| Vec::new(&env));
        if !list.is_empty() {
            env.storage()
                .persistent()
                .extend_ttl(&key, PERSISTENT_TTL_MIN, PERSISTENT_TTL_MAX);
        }
        list
    }

    /// Return a bounded page of milestones approved by `wallet`.
    ///
    /// `limit` is clamped to 1..=50 entries, matching `get_global_milestone_index`.
    ///
    /// > **Deprecated**: use [`get_validator_milestones_page_v2`] which returns a
    /// [`MilestoneRefPage`] with a `total` field so callers know when to stop paging.
    /// This function is retained for backward compatibility.
    pub fn get_validator_milestones_page(
        env: Env,
        wallet: Address,
        offset: u32,
        limit: u32,
    ) -> Vec<MilestoneRef> {
        let key = DataKey::ValidatorMilestones(wallet);
        let list: Vec<MilestoneRef> = env
            .storage()
            .persistent()
            .get(&key)
            .unwrap_or_else(|| Vec::new(&env));
        if !list.is_empty() {
            env.storage()
                .persistent()
                .extend_ttl(&key, PERSISTENT_TTL_MIN, PERSISTENT_TTL_MAX);
        }

        let mut page = Vec::new(&env);
        let cap = if limit == 0 { 1 } else { limit.min(50) };
        let mut i = offset;
        while i < list.len() && page.len() < cap {
            page.push_back(list.get(i).unwrap());
            i += 1;
        }
        page
    }

    /// Return a bounded, paginated page of milestones approved by `wallet`,
    /// together with the total milestone count for the validator.
    ///
    /// This is the canonical successor to both `get_validator_milestones`
    /// (unbounded, deprecated) and `get_validator_milestones_page` (bounded
    /// but no total).  Use this function for new callers — having `total`
    /// lets a client know exactly when paging is complete without over-fetching.
    ///
    /// **Pagination**: `offset` is a zero-based item offset into the validator's
    /// milestone list.  `limit` is clamped to 1..=50 per page. A `limit`
    /// of 0 is treated as 1. This matches the convention used by
    /// `get_global_milestone_index`, `list_disputes_page`, and
    /// `get_scout_contacts_page`.
    ///
    /// **Ordering**: entries are returned in approval order (oldest first),
    /// exactly as they appear in `ValidatorMilestones` storage.
    pub fn get_validator_milestones_page_v2(
        env: Env,
        wallet: Address,
        offset: u32,
        limit: u32,
    ) -> MilestoneRefPage {
        let key = DataKey::ValidatorMilestones(wallet);
        let list: Vec<MilestoneRef> = env
            .storage()
            .persistent()
            .get(&key)
            .unwrap_or_else(|| Vec::new(&env));
        if !list.is_empty() {
            env.storage()
                .persistent()
                .extend_ttl(&key, PERSISTENT_TTL_MIN, PERSISTENT_TTL_MAX);
        }

        let total = list.len();
        let cap = if limit == 0 { 1 } else { limit.min(50) };
        let mut entries = Vec::new(&env);
        let mut i = offset;
        while i < total && entries.len() < cap {
            entries.push_back(list.get(i).unwrap());
            i += 1;
        }
        MilestoneRefPage { entries, total }
    }

    /// Return all distinct player IDs for which the given validator has approved
    /// at least one milestone. The list is accumulated on every `approve_milestone`
    /// call and each player_id appears at most once.
    ///
    /// > **Deprecated**: this legacy method is unbounded.  High-volume callers
    /// should use [`get_validator_players_page`] to keep response sizes bounded.
    pub fn get_validator_players(env: Env, wallet: Address) -> Vec<u64> {
        let key = DataKey::ValidatorPlayers(wallet);
        let list: Vec<u64> = env
            .storage()
            .persistent()
            .get(&key)
            .unwrap_or_else(|| Vec::new(&env));
        if !list.is_empty() {
            env.storage()
                .persistent()
                .extend_ttl(&key, PERSISTENT_TTL_MIN, PERSISTENT_TTL_MAX);
        }
        list
    }

    /// Return a bounded, paginated page of distinct player IDs for which
    /// `wallet` has approved at least one milestone, together with the total
    /// player count for the validator.
    ///
    /// This is the canonical paginated successor to the unbounded
    /// `get_validator_players`.  The `total` field lets callers determine when
    /// paging is complete without over-fetching.
    ///
    /// **Pagination**: `offset` is a zero-based item offset; `limit` is capped
    /// at 50 entries per page, matching the convention used by
    /// `get_global_milestone_index` and `get_validator_milestones_page_v2`.
    ///
    /// **Ordering**: entries are returned in the order in which the validator
    /// first approved a milestone for each player (oldest first).
    pub fn get_validator_players_page(
        env: Env,
        wallet: Address,
        offset: u32,
        limit: u32,
    ) -> ValidatorPlayersPage {
        let key = DataKey::ValidatorPlayers(wallet);
        let list: Vec<u64> = env
            .storage()
            .persistent()
            .get(&key)
            .unwrap_or_else(|| Vec::new(&env));
        if !list.is_empty() {
            env.storage()
                .persistent()
                .extend_ttl(&key, PERSISTENT_TTL_MIN, PERSISTENT_TTL_MAX);
        }

        let total = list.len();
        let cap = if limit == 0 { 1 } else { limit.min(50) };
        let mut entries = Vec::new(&env);
        let mut i = offset;
        while i < total && entries.len() < cap {
            entries.push_back(list.get(i).unwrap());
            i += 1;
        }
        ValidatorPlayersPage { entries, total }
    }

    /// Return full milestone records for a validator across all players, page by page.
    pub fn get_milestones_by_validator_page(
        env: Env,
        wallet: Address,
        offset: u32,
        limit: u32,
    ) -> Vec<Milestone> {
        let refs: Vec<MilestoneRef> =
            Self::get_validator_milestones_page(env.clone(), wallet, offset, limit);
        let mut milestones = Vec::new(&env);
        for i in 0..refs.len() {
            let ref_entry = refs.get(i).unwrap();
            if let Ok(milestone) =
                Self::get_milestone(env.clone(), ref_entry.player_id, ref_entry.milestone_index)
            {
                milestones.push_back(milestone);
            }
        }
        milestones
    }

    /// Returns the detailed status of a validator wallet.
    pub fn get_validator_status(env: Env, wallet: Address) -> ValidatorStatus {
        let wallet_key = wallet.clone();
        match env
            .storage()
            .persistent()
            .get::<DataKey, Validator>(&DataKey::Validator(wallet_key.clone()))
        {
            None => ValidatorStatus::NotRegistered,
            Some(v) if v.active => ValidatorStatus::Active,
            Some(_) => {
                if env
                    .storage()
                    .persistent()
                    .has(&DataKey::ValidatorRevokedForCause(wallet_key))
                {
                    ValidatorStatus::RevokedForCause
                } else {
                    ValidatorStatus::Revoked
                }
            }
        }
    }

    /// Batch-fetch the status of up to 20 validator wallets in a single call.
    ///
    /// Returns one `ValidatorStatus` entry per input wallet — including
    /// `NotRegistered` for wallets that have never been registered. The
    /// result vector is the same length and in the same order as `wallets`.
    ///
    /// This design is preferred over the silent-skip pattern used by
    /// `registration.get_players`, because `ValidatorStatus` already has a
    /// `NotRegistered` variant that makes the unregistered case
    /// unambiguously representable. Callers always get back exactly N
    /// entries for N inputs, so there is no guessing about which inputs were
    /// "skipped".
    ///
    /// **Batch-size cap**: `wallets` is capped at 20 entries, consistent with
    /// `registration.get_players`. Supplying more than 20 wallets returns
    /// `InvalidInput` instead of silently truncating.
    pub fn get_validator_statuses(
        env: Env,
        wallets: Vec<Address>,
    ) -> Result<Vec<ValidatorStatus>, VerificationError> {
        if wallets.len() > VALIDATOR_STATUS_BATCH_CAP {
            return Err(VerificationError::InvalidInput);
        }
        let mut result = Vec::new(&env);
        for wallet in wallets.iter() {
            result.push_back(Self::get_validator_status(env.clone(), wallet));
        }
        Ok(result)
    }

    /// Deprecated: use `get_validator_status` instead.
    /// Returns true only for registered, active validators.
    pub fn is_active_validator(env: Env, wallet: Address) -> bool {
        Self::get_validator_status(env, wallet) == ValidatorStatus::Active
    }

    /// Convenience aggregate query — bundles the data from four individual
    /// queries into one call, reducing round-trips for admin dashboards.
    ///
    /// Equivalent to calling:
    /// 1. `get_validator(wallet)`          → credentials, registered_at, active
    /// 2. `get_validator_status(wallet)`   → ValidatorStatus
    /// 3. `get_validator_milestone_count(wallet)` → milestone_count
    /// 4. `ValidatorPlayerCount(wallet)`   → distinct_player_count (bounded; use
    ///    `get_validator_players_page` for the list)
    ///
    /// Returns `ValidatorNotFound` if the wallet has never been registered.
    /// This is a pure read-only aggregation — no new storage or business logic.
    pub fn get_validator_activity_report(
        env: Env,
        wallet: Address,
    ) -> Result<ValidatorActivityReport, VerificationError> {
        // 1. Fetch the full Validator record (errors if not registered)
        let validator: Validator = env
            .storage()
            .persistent()
            .get(&DataKey::Validator(wallet.clone()))
            .ok_or(VerificationError::ValidatorNotFound)?;
        // Keep-alive: same as get_validator
        env.storage().persistent().extend_ttl(
            &DataKey::Validator(wallet.clone()),
            PERSISTENT_TTL_MIN,
            PERSISTENT_TTL_MAX,
        );

        // 2. Compute status (same logic as get_validator_status)
        let status = Self::get_validator_status(env.clone(), wallet.clone());

        // 3. Milestone count (same logic as get_validator_milestone_count)
        let milestone_count: u32 = env
            .storage()
            .persistent()
            .get(&DataKey::ValidatorMilestoneCount(wallet.clone()))
            .unwrap_or(0u32);

        // 4. Distinct player count: read the O(1) counter. Legacy validators
        //    (pre-counter) fall back to the stored index length. The list itself
        //    is not returned; use `get_validator_players_page`.
        let distinct_player_count: u32 = match env
            .storage()
            .persistent()
            .get::<DataKey, u32>(&DataKey::ValidatorPlayerCount(wallet.clone()))
        {
            Some(c) => c,
            None => env
                .storage()
                .persistent()
                .get::<DataKey, Vec<u64>>(&DataKey::ValidatorPlayers(wallet.clone()))
                .map(|v| v.len())
                .unwrap_or(0),
        };

        Ok(ValidatorActivityReport {
            wallet,
            credentials: validator.credentials,
            registered_at: validator.registered_at,
            active: validator.active,
            status,
            milestone_count,
            distinct_player_count,
        })
    }

    // -------------------------------------------------------------------------
    // Migration window management
    // -------------------------------------------------------------------------

    /// Open the migration window.  Admin-only.
    ///
    /// While open, `admin_seed_milestone` and `admin_seed_dispute` may be
    /// called to replay historical records.  Close immediately after replay
    /// with `close_migration_window`.
    pub fn open_migration_window(env: Env) -> Result<(), VerificationError> {
        let admin = require_admin(&env, &DataKey::Admin, ADMIN_BUMP_LEDGERS)?;
        Self::require_initialized(&env)?;
        if env
            .storage()
            .instance()
            .get::<DataKey, bool>(&DataKey::MigrationWindowSealed)
            .unwrap_or(false)
        {
            return Err(VerificationError::MigrationWindowSealed);
        }
        env.storage()
            .instance()
            .set(&DataKey::MigrationActive, &true);
        events::migration_window_opened(&env, &admin);
        Ok(())
    }

    /// Close the migration window.  Admin-only.
    pub fn close_migration_window(env: Env) -> Result<(), VerificationError> {
        let admin = require_admin(&env, &DataKey::Admin, ADMIN_BUMP_LEDGERS)?;
        Self::require_initialized(&env)?;
        Self::require_migration_active(&env)?;
        env.storage()
            .instance()
            .set(&DataKey::MigrationActive, &false);
        env.storage()
            .instance()
            .set(&DataKey::MigrationWindowSealed, &true);
        events::migration_window_closed(&env, &admin);
        Ok(())
    }

    /// Returns `true` if the migration window is currently open.
    pub fn migration_window_is_open(env: Env) -> bool {
        env.storage()
            .instance()
            .get::<DataKey, bool>(&DataKey::MigrationActive)
            .unwrap_or(false)
    }

    // -------------------------------------------------------------------------
    // Migration seeding
    // -------------------------------------------------------------------------

    /// Seed a historical `Milestone` from a prior contract deployment.
    ///
    /// This is the migration entrypoint for **milestone records**
    /// (MIGRATION_GAPS row 6).  It reconstructs ALL derived state that
    /// `approve_milestone` writes:
    ///
    /// - `Milestone(player_id, milestone_index)` — the record itself
    /// - `EvidenceUsed(evidence_hash)` — global uniqueness index
    /// - `MilestoneCounter(player_id)` — per-player count
    /// - `TotalMilestoneCount` — platform-wide count
    /// - `ValidatorMilestoneCount(validator)` — per-validator count
    /// - `ValidatorPlayerMilestoneCount(validator, player_id)` — per-(validator,player) count
    /// - ring-buffer global audit index (capped at `MAX_GLOBAL_MILESTONE_INDEX`)
    /// - `ValidatorMilestones(validator)` — compact per-validator index
    /// - `ValidatorPlayers(validator)` — per-validator distinct-player index
    ///
    /// ## Idempotency
    ///
    /// Keyed on `(player_id, milestone_index)`.  Byte-identical replay → no-op.
    /// Conflicting content → `MilestoneAlreadyExists`.
    ///
    /// ## EvidenceUsed uniqueness
    ///
    /// If `evidence_hash` is already mapped to a *different*
    /// `(player_id, milestone_index)`, returns `DuplicateEvidence`.
    ///
    /// ## Index ordering
    ///
    /// `milestone_index` is 1-based, matching `commit_approved_milestone`: the
    /// first milestone is index 1 and each subsequent seed must be the next
    /// sequential index (`MilestoneCounter(player_id) + 1`).  Zero, gaps, or
    /// out-of-order indices return `MilestoneNotFound`.
    pub fn admin_seed_milestone(
        env: Env,
        player_id: u64,
        milestone_index: u32,
        milestone: Milestone,
        validator: Address,
    ) -> Result<(), VerificationError> {
        require_admin(&env, &DataKey::Admin, ADMIN_BUMP_LEDGERS)?;
        Self::require_initialized(&env)?;
        Self::require_migration_active(&env)?;
        Self::require_player_not_erased(&env, player_id)?;

        let ms_key = DataKey::Milestone(player_id, milestone_index);

        // ── Idempotency ───────────────────────────────────────────────────────
        if let Some(existing) = env
            .storage()
            .persistent()
            .get::<DataKey, Milestone>(&ms_key)
        {
            let identical = existing.player_id == milestone.player_id
                && existing.validator == milestone.validator
                && existing.description == milestone.description
                && existing.evidence_hash == milestone.evidence_hash
                && existing.approved_at == milestone.approved_at
                && existing.ledger_sequence == milestone.ledger_sequence;
            if identical {
                return Ok(());
            }
            return Err(VerificationError::MilestoneAlreadyExists);
        }

        // ── Index continuity (1-based, matching commit_approved_milestone) ───
        let counter_key = DataKey::MilestoneCounter(player_id);
        let current_count: u32 = env.storage().persistent().get(&counter_key).unwrap_or(0u32);
        let expected_index =
            safe_add_u32(current_count, 1).map_err(|_| VerificationError::Overflow)?;
        if milestone_index != expected_index {
            return Err(VerificationError::MilestoneNotFound);
        }

        // ── EvidenceUsed uniqueness ───────────────────────────────────────────
        let ev_key = DataKey::EvidenceUsed(milestone.evidence_hash.clone());
        if let Some((existing_player, existing_index)) = env
            .storage()
            .persistent()
            .get::<DataKey, (u64, u32)>(&ev_key)
        {
            if existing_player != player_id || existing_index != milestone_index {
                return Err(VerificationError::DuplicateEvidence);
            }
            // Already mapped to this exact slot — idempotent; fall through to
            // write the primary record (checked absent above).
        }

        // ── Write primary Milestone record ────────────────────────────────────
        env.storage().persistent().set(&ms_key, &milestone);
        env.storage()
            .persistent()
            .extend_ttl(&ms_key, PERSISTENT_TTL_MIN, PERSISTENT_TTL_MAX);

        // ── Register EvidenceUsed ─────────────────────────────────────────────
        env.storage()
            .persistent()
            .set(&ev_key, &(player_id, milestone_index));
        env.storage()
            .persistent()
            .extend_ttl(&ev_key, PERSISTENT_TTL_MIN, PERSISTENT_TTL_MAX);

        // ── Increment MilestoneCounter(player_id) ─────────────────────────────
        env.storage()
            .persistent()
            .set(&counter_key, &milestone_index);
        env.storage()
            .persistent()
            .extend_ttl(&counter_key, PERSISTENT_TTL_MIN, PERSISTENT_TTL_MAX);

        // ── Increment TotalMilestoneCount (instance storage) ───────────────────
        Self::bump_total_milestone_count(&env);

        // ── Increment ValidatorMilestoneCount(validator) ──────────────────────
        let vmc_key = DataKey::ValidatorMilestoneCount(validator.clone());
        let vmc: u32 = env.storage().persistent().get(&vmc_key).unwrap_or(0u32);
        let new_vmc = safe_add_u32(vmc, 1).map_err(|_| VerificationError::Overflow)?;
        env.storage().persistent().set(&vmc_key, &new_vmc);
        env.storage()
            .persistent()
            .extend_ttl(&vmc_key, PERSISTENT_TTL_MIN, PERSISTENT_TTL_MAX);

        // ── Increment ValidatorPlayerMilestoneCount(validator, player_id) ─────
        let vpmc_key = DataKey::ValidatorPlayerMilestoneCount(validator.clone(), player_id);
        let vpmc: u32 = env.storage().persistent().get(&vpmc_key).unwrap_or(0u32);
        let new_vpmc = safe_add_u32(vpmc, 1).map_err(|_| VerificationError::Overflow)?;
        env.storage().persistent().set(&vpmc_key, &new_vpmc);
        env.storage()
            .persistent()
            .extend_ttl(&vpmc_key, PERSISTENT_TTL_MIN, PERSISTENT_TTL_MAX);

        // ── Update ring-buffer global milestone index ─────────────────────────
        // Mirror the same O(1) write path used by commit_approved_milestone:
        // read write_head, compute slot, write slot entry, increment write_head.
        // Because admin_seed_milestone must be idempotent and seeds in index
        // order (validated above), each seed call is a fresh sequential write.
        Self::push_global_milestone(&env, player_id, milestone_index);

        // ── Update ValidatorMilestones(validator) ─────────────────────────────
        let vm_key = DataKey::ValidatorMilestones(validator.clone());
        let mut vm: Vec<MilestoneRef> = env
            .storage()
            .persistent()
            .get(&vm_key)
            .unwrap_or_else(|| Vec::new(&env));
        if !vm
            .iter()
            .any(|r| r.player_id == player_id && r.milestone_index == milestone_index)
        {
            vm.push_back(MilestoneRef {
                player_id,
                milestone_index,
            });
            env.storage().persistent().set(&vm_key, &vm);
            env.storage()
                .persistent()
                .extend_ttl(&vm_key, PERSISTENT_TTL_MIN, PERSISTENT_TTL_MAX);
        }

        // ── Update ValidatorPlayers(validator) ────────────────────────────────
        let vp_key = DataKey::ValidatorPlayers(validator.clone());
        let mut vp: Vec<u64> = env
            .storage()
            .persistent()
            .get(&vp_key)
            .unwrap_or_else(|| Vec::new(&env));
        if !vp.iter().any(|id| id == player_id) {
            vp.push_back(player_id);
            env.storage().persistent().set(&vp_key, &vp);
            Self::set_validator_player_count(&env, &validator, vp.len());
            env.storage()
                .persistent()
                .extend_ttl(&vp_key, PERSISTENT_TTL_MIN, PERSISTENT_TTL_MAX);
        }

        Ok(())
    }

    /// Seed a historical `MilestoneDispute` from a prior contract deployment.
    ///
    /// This is the migration entrypoint for **in-flight disputes**
    /// (MIGRATION_GAPS row 7).  It reconstructs all dispute-related derived
    /// state:
    ///
    /// - `MilestoneDispute(player_id, milestone_index)` — the dispute record
    /// - `PlayerDisputes(player_id)` — per-player index of disputed milestones
    /// - `OpenDisputeIndex` — global unresolved index (if `!dispute.resolved`)
    /// - `ActiveDisputesCount` — running count of open disputes
    ///
    /// ## Idempotency
    ///
    /// Keyed on `(player_id, milestone_index)`.  Identical replay → no-op.
    /// Conflicting content → `DisputeAlreadyExists`.
    pub fn admin_seed_dispute(
        env: Env,
        player_id: u64,
        milestone_index: u32,
        dispute: MilestoneDispute,
    ) -> Result<(), VerificationError> {
        require_admin(&env, &DataKey::Admin, ADMIN_BUMP_LEDGERS)?;
        Self::require_initialized(&env)?;
        Self::require_migration_active(&env)?;
        Self::require_player_not_erased(&env, player_id)?;

        let round = dispute.round;
        let dispute_key = DataKey::MilestoneDispute(player_id, milestone_index, round);

        if let Some(existing) = env
            .storage()
            .persistent()
            .get::<DataKey, MilestoneDispute>(&dispute_key)
        {
            let identical = existing.player_id == dispute.player_id
                && existing.milestone_index == dispute.milestone_index
                && existing.round == dispute.round
                && existing.reason == dispute.reason
                && existing.disputed_at == dispute.disputed_at
                && existing.resolved == dispute.resolved
                && existing.upheld == dispute.upheld
                && existing.resolved_at == dispute.resolved_at;
            if identical {
                return Ok(());
            }
            return Err(VerificationError::DisputeAlreadyExists);
        }

        env.storage().persistent().set(&dispute_key, &dispute);
        env.storage()
            .persistent()
            .extend_ttl(&dispute_key, PERSISTENT_TTL_MIN, PERSISTENT_TTL_MAX);

        let round_key = DataKey::DisputeRound(player_id, milestone_index);
        let prev_round: u32 = env.storage().persistent().get(&round_key).unwrap_or(0);
        if !env.storage().persistent().has(&round_key) || round >= prev_round {
            env.storage().persistent().set(&round_key, &round);
            env.storage().persistent().extend_ttl(
                &round_key,
                PERSISTENT_TTL_MIN,
                PERSISTENT_TTL_MAX,
            );
        }

        let pd_key = DataKey::PlayerDisputes(player_id);
        let mut pd: Vec<u32> = env
            .storage()
            .persistent()
            .get(&pd_key)
            .unwrap_or_else(|| Vec::new(&env));
        if !pd.iter().any(|idx| idx == milestone_index) {
            pd.push_back(milestone_index);
            env.storage().persistent().set(&pd_key, &pd);
            env.storage()
                .persistent()
                .extend_ttl(&pd_key, PERSISTENT_TTL_MIN, PERSISTENT_TTL_MAX);
        }

        if !dispute.resolved {
            let odi_key = DataKey::OpenDisputeIndex;
            let mut odi: Vec<(u64, u32, u32)> = env
                .storage()
                .persistent()
                .get(&odi_key)
                .unwrap_or_else(|| Vec::new(&env));
            let already_open = odi
                .iter()
                .any(|(pid, midx, r)| pid == player_id && midx == milestone_index && r == round);
            if !already_open {
                odi.push_back((player_id, milestone_index, round));
                env.storage().persistent().set(&odi_key, &odi);
                env.storage().persistent().extend_ttl(
                    &odi_key,
                    PERSISTENT_TTL_MIN,
                    PERSISTENT_TTL_MAX,
                );

                let adc_key = DataKey::ActiveDisputesCount;
                let adc: u32 = env.storage().instance().get(&adc_key).unwrap_or(0u32);
                let new_adc = safe_add_u32(adc, 1).map_err(|_| VerificationError::Overflow)?;
                env.storage().instance().set(&adc_key, &new_adc);

                let poc_key = DataKey::PlayerOpenDisputeCount(player_id);
                let poc: u32 = env.storage().persistent().get(&poc_key).unwrap_or(0u32);
                env.storage().persistent().set(
                    &poc_key,
                    &safe_add_u32(poc, 1).map_err(|_| VerificationError::Overflow)?,
                );
            }
        }

        Ok(())
    }

    // -------------------------------------------------------------------------
    // GDPR right-to-erasure (issue #1373)
    // -------------------------------------------------------------------------

    /// Paged erasure of a player's verification state (admin only).
    ///
    /// Removes `Milestone`, `MilestoneCounter`, `PlayerAffiliations`,
    /// `PlayerDisputes`, and `MilestoneDispute` records for the player in
    /// pages of `PURGE_PAGE_SIZE`. Start with `cursor=0` and pass the returned cursor to the
    /// next call; any other cursor is rejected. Scalar keys are removed on
    /// the final page.
    ///
    /// **Note:** Ledger history is immutable — this only removes current-state
    /// entries. See `docs/PLAYER_ERASURE.md` for the legal/product sign-off.
    pub fn purge_player_data(
        env: Env,
        player_id: u64,
        cursor: u32,
    ) -> Result<(u32, bool), VerificationError> {
        let admin = require_admin(&env, &DataKey::Admin, ADMIN_BUMP_LEDGERS)?;
        // Erasure is a compliance operation and stays available while paused (#1823).
        Self::require_initialized(&env)?;
        Self::bump_instance_ttl(&env);

        // #1807: refuse unless registration says erasure is pending (fails closed).
        let reg_addr: Address = env
            .storage()
            .instance()
            .get::<DataKey, Address>(&DataKey::RegistrationContract)
            .ok_or(VerificationError::ErasureNotAuthorized)?;
        let args: Vec<Val> = (player_id,).into_val(&env);
        match env.try_invoke_contract::<bool, soroban_sdk::Error>(
            &reg_addr,
            &Symbol::new(&env, "is_erasure_authorized"),
            args,
        ) {
            Ok(Ok(true)) => {}
            _ => return Err(VerificationError::ErasureNotAuthorized),
        }

        let mut removed: u32 = 0;

        let total: u32 = env
            .storage()
            .persistent()
            .get(&DataKey::MilestoneCounter(player_id))
            .unwrap_or(0u32);
        let expected_cursor: u32 = env
            .storage()
            .persistent()
            .get(&DataKey::PurgeCursor(player_id))
            .unwrap_or(0u32);
        if cursor != expected_cursor || cursor > total {
            return Err(VerificationError::InvalidPurgeCursor);
        }

        let start = cursor;
        let end = start.saturating_add(PURGE_PAGE_SIZE).min(total);

        for idx in start..end {
            // Remove milestone record, dropping the player from its
            // validator's distinct-player index first.
            let mk = DataKey::Milestone(player_id, idx);
            if let Some(milestone) = env.storage().persistent().get::<DataKey, Milestone>(&mk) {
                removed +=
                    Self::purge_validator_player_links(&env, &milestone.validator, player_id);
                env.storage().persistent().remove(&mk);
                removed += 1;
            }
            // Remove attestation and re-review flags for this milestone.
            for key in [
                DataKey::MilestoneAttestors(player_id, idx),
                DataKey::MilestonePendingReReview(player_id, idx),
            ] {
                if env.storage().persistent().has(&key) {
                    env.storage().persistent().remove(&key);
                    removed += 1;
                }
            }
            // Remove any associated dispute.
            let rk = DataKey::DisputeRound(player_id, idx);
            let last_round: u32 = env.storage().persistent().get(&rk).unwrap_or(0);
            for round in 1..=last_round {
                let dk = DataKey::MilestoneDispute(player_id, idx, round);
                if env.storage().persistent().has(&dk) {
                    env.storage().persistent().remove(&dk);
                    removed += 1;
                }
            }
            env.storage().persistent().remove(&rk);
        }

        let next_cursor = end;
        let more = next_cursor < total;

        if more {
            let key = DataKey::PurgeCursor(player_id);
            env.storage().persistent().set(&key, &next_cursor);
            env.storage()
                .persistent()
                .extend_ttl(&key, PERSISTENT_TTL_MIN, PERSISTENT_TTL_MAX);
        } else {
            for key in [
                DataKey::PlayerAffiliations(player_id),
                DataKey::PlayerDisputes(player_id),
                DataKey::MilestoneCounter(player_id),
            ] {
                if env.storage().persistent().has(&key) {
                    env.storage().persistent().remove(&key);
                    removed += 1;
                }
            }
            env.storage()
                .persistent()
                .remove(&DataKey::PurgeCursor(player_id));
        }

        events::player_data_purged(&env, &admin, player_id, removed, more);
        Ok((next_cursor, more))
    }

    /// Remove every `(validator, player)` link written by `approve_milestone`:
    /// the player's entry in `ValidatorPlayers(validator)` (keeping
    /// `ValidatorPlayerCount` in step), `ValidatorPlayerMilestoneCount` and
    /// `ValidatorPlayerWindowStart`. Idempotent. Returns entries changed.
    fn purge_validator_player_links(env: &Env, validator: &Address, player_id: u64) -> u32 {
        let mut removed: u32 = 0;
        let vp_key = DataKey::ValidatorPlayers(validator.clone());
        if let Some(mut players) = env.storage().persistent().get::<DataKey, Vec<u64>>(&vp_key) {
            if let Some(pos) = players.first_index_of(player_id) {
                players.remove(pos);
                env.storage().persistent().set(&vp_key, &players);
                env.storage().persistent().extend_ttl(
                    &vp_key,
                    PERSISTENT_TTL_MIN,
                    PERSISTENT_TTL_MAX,
                );
                Self::set_validator_player_count(env, validator, players.len());
                removed += 1;
            }
        }
        for key in [
            DataKey::ValidatorPlayerMilestoneCount(validator.clone(), player_id),
            DataKey::ValidatorPlayerWindowStart(validator.clone(), player_id),
        ] {
            if env.storage().persistent().has(&key) {
                env.storage().persistent().remove(&key);
                removed += 1;
            }
        }
        removed
    }

    pub fn health(env: Env) -> ContractHealth {
        let initialized = env
            .storage()
            .instance()
            .get::<DataKey, bool>(&DataKey::Initialized)
            .unwrap_or(false);
        let paused = env
            .storage()
            .instance()
            .get::<DataKey, bool>(&DataKey::Paused)
            .unwrap_or(false);
        let migration_window_open = env
            .storage()
            .instance()
            .get::<DataKey, bool>(&DataKey::MigrationActive)
            .unwrap_or(false);
        ContractHealth {
            initialized,
            paused,
            pay_to_contact_paused: false,
            migration_window_open,
        }
    }

    /// Returns the deployed crate version (from Cargo.toml at build time).
    pub fn version(env: Env) -> String {
        String::from_str(&env, CONTRACT_VERSION)
    }

    /// Stable contract identifier used by the on-chain wiring handshake (#1610).
    pub fn contract_kind(env: Env) -> soroban_sdk::Symbol {
        soroban_sdk::Symbol::new(&env, "verification")
    }

    /// Returns the compile-time protocol limits clients need to pre-validate
    /// input. Configurable values (threshold, voting window, jury config) are
    /// not included; use their dedicated getters.
    pub fn get_limits(_env: Env) -> VerificationLimits {
        VerificationLimits {
            max_validators: MAX_VALIDATORS,
            max_milestones_per_player_val: MAX_MILESTONES_PER_PLAYER_PER_VALIDATOR,
            max_global_milestone_index: MAX_GLOBAL_MILESTONE_INDEX,
            min_credentials_len: MIN_CREDENTIALS_LEN,
            max_credentials_len: MAX_CREDENTIALS_LEN,
            max_description_len: MAX_DESCRIPTION_LEN,
            max_specializations: MAX_SPECIALIZATIONS,
            max_specialization_tag_len: MAX_SPECIALIZATION_TAG_LEN,
            max_pending_votes_per_val: MAX_PENDING_VOTES_PER_VALIDATOR,
            max_dispute_rounds: MAX_DISPUTE_ROUNDS,
            dispute_reopen_cooldown_secs: DISPUTE_REOPEN_COOLDOWN_SECS,
            max_open_disputes_per_player: MAX_OPEN_DISPUTES_PER_PLAYER,
            min_voting_window_secs: MIN_VOTING_WINDOW_SECS,
            max_voting_window_secs: MAX_VOTING_WINDOW_SECS,
            min_jury_window_secs: MIN_JURY_WINDOW_SECS,
            max_jury_window_secs: MAX_JURY_WINDOW_SECS,
            max_attest_future_skew_secs: MAX_ATTESTATION_FUTURE_TOLERANCE_SECS,
        }
    }

    // -------------------------------------------------------------------------
    // Milestone dispute (issue #471)
    // -------------------------------------------------------------------------

    /// Allow a player to dispute a milestone they believe was wrongly attributed.
    /// Only the player associated with `player_id` can submit a dispute.
    ///
    /// Disputes are keyed by `(player_id, milestone_index, round)` (issue #1396).
    /// After a round is resolved, a new round may be opened once
    /// `DISPUTE_REOPEN_COOLDOWN_SECS` has elapsed, up to `MAX_DISPUTE_ROUNDS`.
    /// Open disputes per player are capped at `MAX_OPEN_DISPUTES_PER_PLAYER`.
    pub fn dispute_milestone(
        env: Env,
        player_wallet: Address,
        player_id: u64,
        milestone_index: u32,
        reason: String,
        impact_score: u32,
    ) -> Result<(), VerificationError> {
        Self::bump_instance_ttl(&env);
        Self::require_not_paused(&env)?;
        Self::require_initialized(&env)?;
        Self::require_player_not_erased(&env, player_id)?;

        player_wallet.require_auth();

        let milestone: Milestone = env
            .storage()
            .persistent()
            .get::<DataKey, Milestone>(&DataKey::Milestone(player_id, milestone_index))
            .ok_or(VerificationError::MilestoneNotFound)?;

        let reg_addr = env
            .storage()
            .instance()
            .get::<DataKey, Address>(&DataKey::RegistrationContract)
            .ok_or(VerificationError::RegistrationCallFailed)?;
        let args: Vec<Val> = (player_wallet.clone(),).into_val(&env);
        let owner_player_id: u64 = env
            .try_invoke_contract::<u64, VerificationError>(
                &reg_addr,
                &Symbol::new(&env, "get_player_id_by_wallet"),
                args,
            )
            .map_err(|_| VerificationError::RegistrationCallFailed)?
            .map_err(|_| VerificationError::RegistrationCallFailed)?;
        if owner_player_id != player_id {
            return Err(VerificationError::Unauthorized);
        }

        let round_key = DataKey::DisputeRound(player_id, milestone_index);
        let now = env.ledger().timestamp();
        let new_round =
            if let Some(cur_round) = env.storage().persistent().get::<DataKey, u32>(&round_key) {
                let existing: MilestoneDispute = env
                    .storage()
                    .persistent()
                    .get(&DataKey::MilestoneDispute(
                        player_id,
                        milestone_index,
                        cur_round,
                    ))
                    .ok_or(VerificationError::MilestoneNotFound)?;
                if !existing.resolved {
                    return Err(VerificationError::DisputeAlreadyOpen);
                }
                let next = safe_add_u32(cur_round, 1).map_err(|_| VerificationError::Overflow)?;
                if next >= MAX_DISPUTE_ROUNDS {
                    return Err(VerificationError::MaxDisputeRoundsReached);
                }
                if now
                    < existing
                        .resolved_at
                        .saturating_add(DISPUTE_REOPEN_COOLDOWN_SECS)
                {
                    return Err(VerificationError::DisputeCooldown);
                }
                next
            } else {
                0u32
            };

        let poc_key = DataKey::PlayerOpenDisputeCount(player_id);
        let open_count: u32 = env.storage().persistent().get(&poc_key).unwrap_or(0u32);
        if open_count >= MAX_OPEN_DISPUTES_PER_PLAYER {
            return Err(VerificationError::TooManyOpenDisputes);
        }

        let jury_config = Self::get_jury_config_internal(&env);
        let jury_required = impact_score >= jury_config.impact_threshold;
        let voting_deadline = if jury_required {
            safe_add_u64(now, jury_config.voting_window_secs)
                .map_err(|_| VerificationError::Overflow)?
        } else {
            0u64
        };

        // #1375: snapshot the approver's affiliation so validators from the
        // same organisation are excluded from voting (conflict of interest).
        let approver: Validator = env
            .storage()
            .persistent()
            .get(&DataKey::Validator(milestone.validator.clone()))
            .ok_or(VerificationError::ValidatorNotFound)?;

        let dispute = MilestoneDispute {
            player_id,
            milestone_index,
            round: new_round,
            reason: reason.clone(),
            disputed_at: now,
            resolved: false,
            upheld: false,
            resolved_at: 0,
            impact_score,
            jury_required,
            quorum: jury_config.quorum,
            voting_deadline,
            votes_for: 0,
            votes_against: 0,
            // #1375: only validators registered before this timestamp may vote.
            jury_eligibility_cutoff: now,
            approver_affiliation: approver.affiliation.clone(),
        };

        // Keep the approver address from the milestone for conflict-of-interest checks.
        // This is read during cast_dispute_vote via the Milestone storage record directly.

        let dispute_key = DataKey::MilestoneDispute(player_id, milestone_index, new_round);
        env.storage().persistent().set(&dispute_key, &dispute);
        // Fix #1451: extend TTL on the dispute record at creation so it persists
        // even if no vote is cast before the default TTL expires.
        env.storage()
            .persistent()
            .extend_ttl(&dispute_key, PERSISTENT_TTL_MIN, PERSISTENT_TTL_MAX);

        // Point the latest-round pointer at the round just filed (#1396).
        env.storage().persistent().set(&round_key, &new_round);
        env.storage()
            .persistent()
            .extend_ttl(&round_key, PERSISTENT_TTL_MIN, PERSISTENT_TTL_MAX);

        let player_disputes_key = DataKey::PlayerDisputes(player_id);
        let mut player_disputes: Vec<u32> = env
            .storage()
            .persistent()
            .get(&player_disputes_key)
            .unwrap_or_else(|| Vec::new(&env));
        if !player_disputes.contains(milestone_index) {
            player_disputes.push_back(milestone_index);
            env.storage()
                .persistent()
                .set(&player_disputes_key, &player_disputes);
            env.storage().persistent().extend_ttl(
                &player_disputes_key,
                PERSISTENT_TTL_MIN,
                PERSISTENT_TTL_MAX,
            );
        }

        let count: u32 = env
            .storage()
            .instance()
            .get(&DataKey::ActiveDisputesCount)
            .unwrap_or(0u32);
        env.storage().instance().set(
            &DataKey::ActiveDisputesCount,
            &safe_add_u32(count, 1).map_err(|_| VerificationError::Overflow)?,
        );

        env.storage().persistent().set(
            &poc_key,
            &safe_add_u32(open_count, 1).map_err(|_| VerificationError::Overflow)?,
        );
        env.storage()
            .persistent()
            .extend_ttl(&poc_key, PERSISTENT_TTL_MIN, PERSISTENT_TTL_MAX);

        let open_index_key = DataKey::OpenDisputeIndex;
        let mut open_index: Vec<(u64, u32, u32)> = env
            .storage()
            .persistent()
            .get(&open_index_key)
            .unwrap_or_else(|| Vec::new(&env));
        open_index.push_back((player_id, milestone_index, new_round));
        env.storage().persistent().set(&open_index_key, &open_index);
        env.storage().persistent().extend_ttl(
            &open_index_key,
            PERSISTENT_TTL_MIN,
            PERSISTENT_TTL_MAX,
        );

        events::milestone_disputed(&env, &player_wallet, player_id, milestone_index, &reason);
        Ok(())
    }

    /// Resolve a filed milestone dispute (admin only).
    ///
    /// Operates on the latest dispute round for `(player_id, milestone_index)`.
    /// Records `resolved_at` so a re-dispute cooldown can be enforced.
    ///
    /// Returns `DisputeRequiresJury` for disputes that were routed to the jury
    /// path at filing time (`jury_required == true`) — those must be finalized
    /// via `tally_dispute`.
    pub fn resolve_dispute(
        env: Env,
        player_id: u64,
        milestone_index: u32,
        upheld: bool,
    ) -> Result<(), VerificationError> {
        Self::bump_instance_ttl(&env);
        Self::require_not_paused(&env)?;
        Self::require_initialized(&env)?;
        let admin = require_admin(&env, &DataKey::Admin, ADMIN_BUMP_LEDGERS)?;

        let round: u32 = env
            .storage()
            .persistent()
            .get(&DataKey::DisputeRound(player_id, milestone_index))
            .ok_or(VerificationError::MilestoneNotFound)?;
        let dispute_key = DataKey::MilestoneDispute(player_id, milestone_index, round);
        let dispute: MilestoneDispute = env
            .storage()
            .persistent()
            .get(&dispute_key)
            .ok_or(VerificationError::MilestoneNotFound)?;

        if dispute.resolved {
            return Err(VerificationError::DisputeAlreadyResolved);
        }

        if dispute.jury_required {
            return Err(VerificationError::DisputeRequiresJury);
        }

        let now = env.ledger().timestamp();
        Self::close_dispute(&env, player_id, milestone_index, round, upheld, now)?;
        events::dispute_resolved(&env, &admin, player_id, milestone_index, upheld);
        Ok(())
    }

    /// Shared admin/jury dispute close-out. Keep events in the individual callers.
    /// Persists the final record with audit TTL before updating open-dispute indexes.
    fn close_dispute(
        env: &Env,
        player_id: u64,
        milestone_index: u32,
        round: u32,
        upheld: bool,
        now: u64,
    ) -> Result<(), VerificationError> {
        let dispute_key = DataKey::MilestoneDispute(player_id, milestone_index, round);
        let mut dispute: MilestoneDispute = env
            .storage()
            .persistent()
            .get(&dispute_key)
            .ok_or(VerificationError::MilestoneNotFound)?;
        dispute.resolved = true;
        dispute.upheld = upheld;
        dispute.resolved_at = now;
        env.storage().persistent().set(&dispute_key, &dispute);
        env.storage()
            .persistent()
            .extend_ttl(&dispute_key, PERSISTENT_TTL_MIN, PERSISTENT_TTL_MAX);

        let count: u32 = env
            .storage()
            .instance()
            .get(&DataKey::ActiveDisputesCount)
            .unwrap_or(0u32);
        env.storage().instance().set(
            &DataKey::ActiveDisputesCount,
            &safe_sub_u32(count, 1).map_err(|_| VerificationError::Overflow)?,
        );
        let poc_key = DataKey::PlayerOpenDisputeCount(player_id);
        let poc: u32 = env.storage().persistent().get(&poc_key).unwrap_or(0u32);
        if poc > 0 {
            env.storage().persistent().set(
                &poc_key,
                &safe_sub_u32(poc, 1).map_err(|_| VerificationError::Overflow)?,
            );
        }
        let open_index_key = DataKey::OpenDisputeIndex;
        let open_index: Vec<(u64, u32, u32)> = env
            .storage()
            .persistent()
            .get(&open_index_key)
            .unwrap_or_else(|| Vec::new(env));
        let mut new_index: Vec<(u64, u32, u32)> = Vec::new(env);
        for i in 0..open_index.len() {
            let entry = open_index.get(i).unwrap();
            if entry != (player_id, milestone_index, round) {
                new_index.push_back(entry);
            }
        }
        env.storage().persistent().set(&open_index_key, &new_index);
        if !new_index.is_empty() {
            env.storage().persistent().extend_ttl(
                &open_index_key,
                PERSISTENT_TTL_MIN,
                PERSISTENT_TTL_MAX,
            );
        }
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Jury escalation system (issue #1036)
    // -------------------------------------------------------------------------

    /// Internal helper: read JuryConfig from instance storage, returning
    /// defaults (threshold=100, quorum=3, voting_window_secs=604800) if unset.
    fn get_jury_config_internal(env: &Env) -> JuryConfig {
        env.storage()
            .instance()
            .get::<DataKey, JuryConfig>(&DataKey::JuryConfig)
            .unwrap_or(JuryConfig {
                impact_threshold: 100,
                quorum: 3,
                voting_window_secs: 604800,
            })
    }

    /// Configure the jury escalation parameters (admin only).
    ///
    /// - `impact_threshold`: disputes with `impact_score >= threshold` are jury-routed.
    ///   Default: 100. Any `u32` is accepted.
    /// - `quorum`: minimum distinct validator votes required for a jury outcome.
    ///   Must satisfy `1 <= quorum <= MAX_VALIDATORS` and
    ///   `quorum <= ActiveValidatorCount`. Default: 3.
    /// - `voting_window_secs`: seconds after filing before the voting window closes.
    ///   Must be in `[MIN_JURY_WINDOW_SECS, MAX_JURY_WINDOW_SECS]`
    ///   (1 day – 30 days). Default: 604800 (7 days).
    ///
    /// This only affects disputes filed *after* this call — in-flight disputes
    /// snapshot the parameters at filing time.
    ///
    /// Emits `jury_config_updated` on success.
    pub fn set_jury_config(
        env: Env,
        impact_threshold: u32,
        quorum: u32,
        voting_window_secs: u64,
    ) -> Result<(), VerificationError> {
        Self::bump_instance_ttl(&env);
        Self::require_not_paused(&env)?;
        Self::require_initialized(&env)?;
        let admin = require_admin(&env, &DataKey::Admin, ADMIN_BUMP_LEDGERS)?;

        if !(1..=MAX_VALIDATORS).contains(&quorum) {
            return Err(VerificationError::InvalidInput);
        }
        let active_count: u32 = env
            .storage()
            .instance()
            .get(&DataKey::ActiveValidatorCount)
            .unwrap_or(0u32);
        if quorum > active_count {
            return Err(VerificationError::InvalidInput);
        }
        if !(MIN_JURY_WINDOW_SECS..=MAX_JURY_WINDOW_SECS).contains(&voting_window_secs) {
            return Err(VerificationError::InvalidInput);
        }

        let old = Self::get_jury_config_internal(&env);
        let config = JuryConfig {
            impact_threshold,
            quorum,
            voting_window_secs,
        };
        env.storage().instance().set(&DataKey::JuryConfig, &config);
        events::jury_config_updated(
            &env,
            &admin,
            old.impact_threshold,
            old.quorum,
            old.voting_window_secs,
            impact_threshold,
            quorum,
            voting_window_secs,
        );
        Ok(())
    }

    /// Return the current `JuryConfig` (impact_threshold, quorum, voting_window_secs).
    /// If never set by admin, returns the defaults (100 / 3 / 604800).
    pub fn get_jury_config(env: Env) -> JuryConfig {
        Self::get_jury_config_internal(&env)
    }

    /// Cast a validator vote on a jury-required milestone dispute.
    ///
    /// Eligibility rules (all four must hold):
    /// 1. Validator is registered and active.
    /// 2. Validator is not the original approver of the disputed milestone
    ///    (conflict of interest).
    /// 3. Validator has not already voted on this dispute.
    /// 4. Dispute is jury-required, unresolved, and the voting window is still open.
    ///
    /// Emits `dispute_vote_cast` on success.
    pub fn cast_dispute_vote(
        env: Env,
        validator: Address,
        player_id: u64,
        milestone_index: u32,
        for_upheld: bool,
    ) -> Result<(), VerificationError> {
        Self::bump_instance_ttl(&env);
        Self::require_not_paused(&env)?;
        Self::require_initialized(&env)?;

        validator.require_auth();

        // Rule 1: validator must be registered and active.
        let val_record: Validator = env
            .storage()
            .persistent()
            .get(&DataKey::Validator(validator.clone()))
            .ok_or(VerificationError::ValidatorNotFound)?;
        if !val_record.active {
            return Err(VerificationError::ValidatorInactive);
        }

        // Load the latest-round dispute.
        let round: u32 = env
            .storage()
            .persistent()
            .get(&DataKey::DisputeRound(player_id, milestone_index))
            .ok_or(VerificationError::MilestoneNotFound)?;
        let dispute_key = DataKey::MilestoneDispute(player_id, milestone_index, round);
        let mut dispute: MilestoneDispute = env
            .storage()
            .persistent()
            .get(&dispute_key)
            .ok_or(VerificationError::MilestoneNotFound)?;

        // Rule 4a: must be jury-required.
        if !dispute.jury_required {
            return Err(VerificationError::NotJuryDispute);
        }

        // Rule 4b: must be unresolved.
        if dispute.resolved {
            return Err(VerificationError::DisputeAlreadyResolved);
        }

        // Rule 4c: voting window must still be open.
        let now = env.ledger().timestamp();
        if now >= dispute.voting_deadline {
            return Err(VerificationError::VotingWindowClosed);
        }

        // Rule 5 (#1375): validator must have been registered before the dispute
        // was filed (jury_eligibility_cutoff snapshot). This prevents an admin from
        // registering new validators mid-vote to control the outcome.
        if val_record.registered_at >= dispute.jury_eligibility_cutoff {
            return Err(VerificationError::NotEligibleJuror);
        }

        // Rule 2: validator must not be the original milestone approver.
        let milestone: Milestone = env
            .storage()
            .persistent()
            .get(&DataKey::Milestone(player_id, milestone_index))
            .ok_or(VerificationError::MilestoneNotFound)?;
        // Primary approver plus any co-attestors; milestones committed before
        // `MilestoneAttestors` existed only have the primary.
        let attestors = Self::milestone_flag_wallets(&env, player_id, milestone_index, &milestone);
        if attestors.contains(&validator) {
            return Err(VerificationError::ConflictOfInterest);
        }

        // Rule 6 (#1375): same-affiliation validators are excluded — they share an
        // organisational conflict of interest with the original approver.
        if val_record.affiliation == dispute.approver_affiliation {
            return Err(VerificationError::ConflictOfInterest);
        }

        // Rule 3: validator must not have already voted.
        let vote_key = DataKey::DisputeVote(player_id, milestone_index, round, validator.clone());
        if env.storage().persistent().has(&vote_key) {
            return Err(VerificationError::AlreadyVoted);
        }

        // Record the individual vote for audit trail.
        let vote = DisputeVote {
            validator: validator.clone(),
            for_upheld,
            voted_at: now,
        };
        env.storage().persistent().set(&vote_key, &vote);
        env.storage()
            .persistent()
            .extend_ttl(&vote_key, PERSISTENT_TTL_MIN, PERSISTENT_TTL_MAX);

        // Update running vote tallies on the dispute record.
        if for_upheld {
            dispute.votes_for =
                safe_add_u32(dispute.votes_for, 1).map_err(|_| VerificationError::Overflow)?;
        } else {
            dispute.votes_against =
                safe_add_u32(dispute.votes_against, 1).map_err(|_| VerificationError::Overflow)?;
        }
        env.storage().persistent().set(&dispute_key, &dispute);
        env.storage()
            .persistent()
            .extend_ttl(&dispute_key, PERSISTENT_TTL_MIN, PERSISTENT_TTL_MAX);

        // Update the per-dispute vote count index.
        let count_key = DataKey::DisputeVoteCount(player_id, milestone_index, round);
        let vote_count: u32 = env.storage().persistent().get(&count_key).unwrap_or(0u32);
        let new_count = safe_add_u32(vote_count, 1).map_err(|_| VerificationError::Overflow)?;
        env.storage().persistent().set(&count_key, &new_count);
        env.storage()
            .persistent()
            .extend_ttl(&count_key, PERSISTENT_TTL_MIN, PERSISTENT_TTL_MAX);

        events::dispute_vote_cast(&env, player_id, milestone_index, &validator, for_upheld);
        Ok(())
    }

    /// Finalize a jury-required milestone dispute.
    ///
    /// `tally_dispute` succeeds when the dispute is jury-required, unresolved,
    /// and either:
    /// - **Early close**: total votes >= quorum AND votes_for ≠ votes_against (clear majority), or
    /// - **Deadline passed**: current time >= voting_deadline (majority rules).
    ///   If below quorum at deadline, resolves upheld=false.
    ///
    /// Tie-break: if votes_for == votes_against, dispute is rejected (upheld=false).
    ///
    /// This function is callable by anyone — there is no admin requirement.
    /// Emits `dispute_tallied` and removes the dispute from the open index.
    pub fn tally_dispute(
        env: Env,
        player_id: u64,
        milestone_index: u32,
    ) -> Result<(), VerificationError> {
        Self::bump_instance_ttl(&env);
        Self::require_not_paused(&env)?;
        Self::require_initialized(&env)?;

        let round: u32 = env
            .storage()
            .persistent()
            .get(&DataKey::DisputeRound(player_id, milestone_index))
            .ok_or(VerificationError::MilestoneNotFound)?;
        let dispute_key = DataKey::MilestoneDispute(player_id, milestone_index, round);
        let dispute: MilestoneDispute = env
            .storage()
            .persistent()
            .get(&dispute_key)
            .ok_or(VerificationError::MilestoneNotFound)?;

        // Must be jury-required.
        if !dispute.jury_required {
            return Err(VerificationError::NotJuryDispute);
        }

        // Must be unresolved.
        if dispute.resolved {
            return Err(VerificationError::DisputeAlreadyResolved);
        }

        let now = env.ledger().timestamp();
        let total_votes = safe_add_u32(dispute.votes_for, dispute.votes_against)
            .map_err(|_| VerificationError::Overflow)?;
        let deadline_passed = now >= dispute.voting_deadline;

        // Determine whether tally is allowed right now.
        let early_close =
            total_votes >= dispute.quorum && dispute.votes_for != dispute.votes_against;

        if deadline_passed {
            // Deadline path: tally regardless of vote count.
            // If below quorum, resolve not-upheld.
        } else if early_close {
            // Clear majority reached quorum — finalize early.
        } else if total_votes >= dispute.quorum && dispute.votes_for == dispute.votes_against {
            // Tied at quorum — can only resolve after deadline.
            return Err(VerificationError::VotingWindowOpen);
        } else {
            // Window still open and quorum not yet reached.
            return Err(VerificationError::QuorumNotReached);
        }

        // Determine outcome.
        let upheld = if total_votes < dispute.quorum {
            // Below quorum at deadline: reject.
            false
        } else if dispute.votes_for > dispute.votes_against {
            true
        } else {
            // Includes tie case (votes_for == votes_against) → reject.
            false
        };

        Self::close_dispute(&env, player_id, milestone_index, round, upheld, now)?;
        events::dispute_tallied(
            &env,
            player_id,
            milestone_index,
            upheld,
            dispute.votes_for,
            dispute.votes_against,
        );
        Ok(())
    }

    /// Query the latest-round milestone dispute for `(player_id, milestone_index)`.
    pub fn get_dispute(
        env: Env,
        player_id: u64,
        milestone_index: u32,
    ) -> Result<MilestoneDispute, VerificationError> {
        let round: u32 = env
            .storage()
            .persistent()
            .get(&DataKey::DisputeRound(player_id, milestone_index))
            .ok_or(VerificationError::MilestoneNotFound)?;
        env.storage()
            .persistent()
            .get(&DataKey::MilestoneDispute(
                player_id,
                milestone_index,
                round,
            ))
            .ok_or(VerificationError::MilestoneNotFound)
    }

    /// Boolean convenience check. Returns `true` if any dispute round exists
    /// for the given `(player_id, milestone_index)` pair.
    pub fn has_dispute(env: Env, player_id: u64, milestone_index: u32) -> bool {
        env.storage()
            .persistent()
            .has(&DataKey::DisputeRound(player_id, milestone_index))
    }

    // -------------------------------------------------------------------------
    // Cross-contract state migration replay (issue #1038)
    // -------------------------------------------------------------------------

    /// Open the one-time migration window that permits `admin_seed_*` calls.
    ///
    /// The seed entrypoints bypass normal validator/player auth by design, so
    /// they are gated behind an explicit, admin-controlled window. Once closed
    /// (via `close_migration_window`) the window can never be reopened, so an
    /// admin key cannot fabricate milestone approvals or disputes post-launch.
    pub fn open_migration_window(env: Env) -> Result<(), VerificationError> {
        Self::bump_instance_ttl(&env);
        Self::require_initialized(&env)?;
        let _admin = require_admin(&env, &DataKey::Admin, ADMIN_BUMP_LEDGERS)?;
        if env
            .storage()
            .instance()
            .get::<DataKey, bool>(&DataKey::MigrationWindowClosed)
            .unwrap_or(false)
        {
            return Err(VerificationError::MigrationWindowClosed);
        }
        env.storage()
            .instance()
            .set(&DataKey::MigrationWindowOpen, &true);
        Ok(())
    }

    /// Permanently close the migration window. Irreversible.
    pub fn close_migration_window(env: Env) -> Result<(), VerificationError> {
        Self::bump_instance_ttl(&env);
        Self::require_initialized(&env)?;
        let _admin = require_admin(&env, &DataKey::Admin, ADMIN_BUMP_LEDGERS)?;
        env.storage()
            .instance()
            .set(&DataKey::MigrationWindowOpen, &false);
        env.storage()
            .instance()
            .set(&DataKey::MigrationWindowClosed, &true);
        Ok(())
    }

    /// Returns `true` while the migration seed window is open.
    pub fn is_migration_window_open(env: Env) -> bool {
        env.storage()
            .instance()
            .get::<DataKey, bool>(&DataKey::MigrationWindowOpen)
            .unwrap_or(false)
    }

    fn require_migration_window(env: &Env) -> Result<(), VerificationError> {
        if env
            .storage()
            .instance()
            .get::<DataKey, bool>(&DataKey::MigrationWindowClosed)
            .unwrap_or(false)
        {
            return Err(VerificationError::MigrationWindowClosed);
        }
        if !env
            .storage()
            .instance()
            .get::<DataKey, bool>(&DataKey::MigrationWindowOpen)
            .unwrap_or(false)
        {
            return Err(VerificationError::MigrationWindowNotOpen);
        }
        Ok(())
    }

    /// Admin-only, migration-window-gated replay of a `Milestone` record and
    /// all of its derived indexes (`EvidenceUsed`, `MilestoneCounter`, the
    /// global milestone index, and the per-validator milestone index).
    ///
    /// Idempotent: replaying the identical record is a no-op. A conflicting
    /// record for the same `(player_id, milestone_index)` returns
    /// `MilestoneAlreadyExists`. Seeding an evidence hash that is already
    /// bound to a different `(player_id, milestone_index)` returns
    /// `EvidenceHashAlreadyUsed`.
    pub fn admin_seed_milestone(
        env: Env,
        player_id: u64,
        milestone_index: u32,
        milestone: Milestone,
        evidence_hash: BytesN<32>,
    ) -> Result<(), VerificationError> {
        Self::bump_instance_ttl(&env);
        Self::require_initialized(&env)?;
        let _admin = require_admin(&env, &DataKey::Admin, ADMIN_BUMP_LEDGERS)?;
        Self::require_migration_window(&env)?;

        if milestone_index == 0 {
            return Err(VerificationError::InvalidInput);
        }
        if milestone.player_id != player_id || milestone.milestone_index != milestone_index {
            return Err(VerificationError::InvalidInput);
        }

        let milestone_key = DataKey::Milestone(player_id, milestone_index);
        let existing: Option<Milestone> = env.storage().persistent().get(&milestone_key);
        if let Some(existing_milestone) = existing {
            if existing_milestone == milestone {
                // Identical replay: no-op, do not touch counters or indexes.
                return Ok(());
            }
            return Err(VerificationError::MilestoneAlreadyExists);
        }

        // Enforce EvidenceUsed uniqueness before any write.
        let evidence_key = DataKey::EvidenceUsed(evidence_hash.clone());
        if let Some((used_player, used_index)) = env
            .storage()
            .persistent()
            .get::<DataKey, (u64, u32)>(&evidence_key)
        {
            if used_player != player_id || used_index != milestone_index {
                return Err(VerificationError::EvidenceHashAlreadyUsed);
            }
        }

        // Validate the validator exists so the per-validator index is sound.
        if !env
            .storage()
            .persistent()
            .has(&DataKey::Validator(milestone.validator.clone()))
        {
            return Err(VerificationError::ValidatorNotFound);
        }

        // Commit the milestone record.
        env.storage().persistent().set(&milestone_key, &milestone);
        env.storage()
            .persistent()
            .extend_ttl(&milestone_key, PERSISTENT_TTL_MIN, PERSISTENT_TTL_MAX);

        // Commit the EvidenceUsed uniqueness index.
        env.storage()
            .persistent()
            .set(&evidence_key, &(player_id, milestone_index));
        env.storage()
            .persistent()
            .extend_ttl(&evidence_key, PERSISTENT_TTL_MIN, PERSISTENT_TTL_MAX);

        // Update MilestoneCounter for the player without double-counting.
        let counter_key = DataKey::MilestoneCounter(player_id);
        let current_counter: u32 = env.storage().persistent().get(&counter_key).unwrap_or(0u32);
        if milestone_index > current_counter {
            env.storage()
                .persistent()
                .set(&counter_key, &milestone_index);
            env.storage()
                .persistent()
                .extend_ttl(&counter_key, PERSISTENT_TTL_MIN, PERSISTENT_TTL_MAX);
        }

        // Update the global milestone index (deduped).
        let global_key = DataKey::GlobalMilestoneIndex;
        let mut global_index: Vec<GlobalMilestoneEntry> = env
            .storage()
            .persistent()
            .get(&global_key)
            .unwrap_or_else(|| Vec::new(&env));
        let mut already_indexed = false;
        for i in 0..global_index.len() {
            let entry = global_index.get(i).unwrap();
            if entry.player_id == player_id && entry.milestone_index == milestone_index {
                already_indexed = true;
                break;
            }
        }
        if !already_indexed {
            if global_index.len() >= MAX_GLOBAL_MILESTONE_INDEX {
                return Err(VerificationError::GlobalMilestoneIndexFull);
            }
            global_index.push_back(GlobalMilestoneEntry {
                player_id,
                milestone_index,
            });
            env.storage().persistent().set(&global_key, &global_index);
            env.storage().persistent().extend_ttl(
                &global_key,
                PERSISTENT_TTL_MIN,
                PERSISTENT_TTL_MAX,
            );
        }

        // Update the per-validator milestone index (deduped).
        let validator_index_key = DataKey::ValidatorMilestones(milestone.validator.clone());
        let mut validator_index: Vec<MilestoneRef> = env
            .storage()
            .persistent()
            .get(&validator_index_key)
            .unwrap_or_else(|| Vec::new(&env));
        let mut validator_has_entry = false;
        for i in 0..validator_index.len() {
            let entry = validator_index.get(i).unwrap();
            if entry.player_id == player_id && entry.milestone_index == milestone_index {
                validator_has_entry = true;
                break;
            }
        }
        if !validator_has_entry {
            validator_index.push_back(MilestoneRef {
                player_id,
                milestone_index,
            });
            env.storage()
                .persistent()
                .set(&validator_index_key, &validator_index);
            env.storage().persistent().extend_ttl(
                &validator_index_key,
                PERSISTENT_TTL_MIN,
                PERSISTENT_TTL_MAX,
            );
        }

        Ok(())
    }

    /// Admin-only, migration-window-gated replay of a `MilestoneDispute` record
    /// and its derived indexes/counters (`DisputeRound`, `PlayerDisputes`,
    /// `PlayerOpenDisputeCount`, `OpenDisputeIndex`, `ActiveDisputesCount`).
    ///
    /// Idempotent: replaying the identical dispute is a no-op. A conflicting
    /// dispute for the same `(player_id, milestone_index, round)` returns
    /// `DisputeAlreadyExists`.
    pub fn admin_seed_dispute(
        env: Env,
        player_id: u64,
        milestone_index: u32,
        dispute: MilestoneDispute,
    ) -> Result<(), VerificationError> {
        Self::bump_instance_ttl(&env);
        Self::require_initialized(&env)?;
        let _admin = require_admin(&env, &DataKey::Admin, ADMIN_BUMP_LEDGERS)?;
        Self::require_migration_window(&env)?;

        if dispute.player_id != player_id || dispute.milestone_index != milestone_index {
            return Err(VerificationError::InvalidInput);
        }
        if dispute.round >= MAX_DISPUTE_ROUNDS {
            return Err(VerificationError::InvalidInput);
        }
        if !env
            .storage()
            .persistent()
            .has(&DataKey::Milestone(player_id, milestone_index))
        {
            return Err(VerificationError::MilestoneNotFound);
        }

        let dispute_key =
            DataKey::MilestoneDispute(player_id, milestone_index, dispute.round);
        let existing: Option<MilestoneDispute> = env.storage().persistent().get(&dispute_key);
        if let Some(existing_dispute) = existing {
            if existing_dispute == dispute {
                // Identical replay: no-op.
                return Ok(());
            }
            return Err(VerificationError::DisputeAlreadyExists);
        }

        // Commit the dispute record.
        env.storage().persistent().set(&dispute_key, &dispute);
        env.storage()
            .persistent()
            .extend_ttl(&dispute_key, PERSISTENT_TTL_MIN, PERSISTENT_TTL_MAX);

        // Point the latest-round pointer at the seeded round (max wins).
        let round_key = DataKey::DisputeRound(player_id, milestone_index);
        let current_round: Option<u32> = env.storage().persistent().get(&round_key);
        let should_update_round = match current_round {
            Some(cur) => dispute.round >= cur,
            None => true,
        };
        if should_update_round {
            env.storage()
                .persistent()
                .set(&round_key, &dispute.round);
            env.storage()
                .persistent()
                .extend_ttl(&round_key, PERSISTENT_TTL_MIN, PERSISTENT_TTL_MAX);
        }

        // Update PlayerDisputes index (deduped).
        let player_disputes_key = DataKey::PlayerDisputes(player_id);
        let mut player_disputes: Vec<u32> = env
            .storage()
            .persistent()
            .get(&player_disputes_key)
            .unwrap_or_else(|| Vec::new(&env));
        if !player_disputes.contains(milestone_index) {
            player_disputes.push_back(milestone_index);
            env.storage()
                .persistent()
                .set(&player_disputes_key, &player_disputes);
            env.storage().persistent().extend_ttl(
                &player_disputes_key,
                PERSISTENT_TTL_MIN,
                PERSISTENT_TTL_MAX,
            );
        }

        // Only unresolved disputes contribute to open-dispute counters/indexes.
        if !dispute.resolved {
            let count: u32 = env
                .storage()
                .instance()
                .get(&DataKey::ActiveDisputesCount)
                .unwrap_or(0u32);
            env.storage().instance().set(
                &DataKey::ActiveDisputesCount,
                &safe_add_u32(count, 1).map_err(|_| VerificationError::Overflow)?,
            );

            let poc_key = DataKey::PlayerOpenDisputeCount(player_id);
            let open_count: u32 = env.storage().persistent().get(&poc_key).unwrap_or(0u32);
            env.storage().persistent().set(
                &poc_key,
                &safe_add_u32(open_count, 1).map_err(|_| VerificationError::Overflow)?,
            );
            env.storage()
                .persistent()
                .extend_ttl(&poc_key, PERSISTENT_TTL_MIN, PERSISTENT_TTL_MAX);

            let open_index_key = DataKey::OpenDisputeIndex;
            let mut open_index: Vec<(u64, u32, u32)> = env
                .storage()
                .persistent()
                .get(&open_index_key)
                .unwrap_or_else(|| Vec::new(&env));
            let entry = (player_id, milestone_index, dispute.round);
            if !open_index.contains(&entry) {
                open_index.push_back(entry);
                env.storage().persistent().set(&open_index_key, &open_index);
                env.storage().persistent().extend_ttl(
                    &open_index_key,
                    PERSISTENT_TTL_MIN,
                    PERSISTENT_TTL_MAX,
                );
            }
        }

        Ok(())
    }

    // -------------------------------------------------------------------------
    // Cross-contract state migration replay (issue #1038)
    // -------------------------------------------------------------------------

    /// Open the one-time migration window that permits `admin_seed_*` calls.
    ///
    /// The seed entrypoints bypass normal validator/player auth by design, so
    /// they are gated behind an explicit, admin-controlled window. Once closed
    /// (via `close_migration_window`) the window can never be reopened, so an
    /// admin key cannot fabricate milestone approvals or disputes post-launch.
    pub fn open_migration_window(env: Env) -> Result<(), VerificationError> {
        Self::bump_instance_ttl(&env);
        Self::require_initialized(&env)?;
        let _admin = require_admin(&env, &DataKey::Admin, ADMIN_BUMP_LEDGERS)?;
        if env
            .storage()
            .instance()
            .get::<DataKey, bool>(&DataKey::MigrationWindowClosed)
            .unwrap_or(false)
        {
            return Err(VerificationError::MigrationWindowClosed);
        }
        env.storage()
            .instance()
            .set(&DataKey::MigrationWindowOpen, &true);
        Ok(())
    }

    /// Permanently close the migration window. Irreversible.
    pub fn close_migration_window(env: Env) -> Result<(), VerificationError> {
        Self::bump_instance_ttl(&env);
        Self::require_initialized(&env)?;
        let _admin = require_admin(&env, &DataKey::Admin, ADMIN_BUMP_LEDGERS)?;
        env.storage()
            .instance()
            .set(&DataKey::MigrationWindowOpen, &false);
        env.storage()
            .instance()
            .set(&DataKey::MigrationWindowClosed, &true);
        Ok(())
    }

    /// Returns `true` while the migration seed window is open.
    pub fn is_migration_window_open(env: Env) -> bool {
        env.storage()
            .instance()
            .get::<DataKey, bool>(&DataKey::MigrationWindowOpen)
            .unwrap_or(false)
    }

    fn require_migration_window(env: &Env) -> Result<(), VerificationError> {
        if env
            .storage()
            .instance()
            .get::<DataKey, bool>(&DataKey::MigrationWindowClosed)
            .unwrap_or(false)
        {
            return Err(VerificationError::MigrationWindowClosed);
        }
        if !env
            .storage()
            .instance()
            .get::<DataKey, bool>(&DataKey::MigrationWindowOpen)
            .unwrap_or(false)
        {
            return Err(VerificationError::MigrationWindowNotOpen);
        }
        Ok(())
    }

    /// Admin-only, migration-window-gated replay of a `Milestone` record and
    /// all of its derived indexes (`EvidenceUsed`, `MilestoneCounter`, the
    /// global milestone index, and the per-validator milestone index).
    ///
    /// Idempotent: replaying the identical record is a no-op. A conflicting
    /// record for the same `(player_id, milestone_index)` returns
    /// `MilestoneAlreadyExists`. Seeding an evidence hash that is already
    /// bound to a different `(player_id, milestone_index)` returns
    /// `EvidenceHashAlreadyUsed`.
    pub fn admin_seed_milestone(
        env: Env,
        player_id: u64,
        milestone_index: u32,
        milestone: Milestone,
        evidence_hash: BytesN<32>,
    ) -> Result<(), VerificationError> {
        Self::bump_instance_ttl(&env);
        Self::require_initialized(&env)?;
        let _admin = require_admin(&env, &DataKey::Admin, ADMIN_BUMP_LEDGERS)?;
        Self::require_migration_window(&env)?;

        if milestone_index == 0 {
            return Err(VerificationError::InvalidInput);
        }
        if milestone.player_id != player_id || milestone.milestone_index != milestone_index {
            return Err(VerificationError::InvalidInput);
        }

        let milestone_key = DataKey::Milestone(player_id, milestone_index);
        let existing: Option<Milestone> = env.storage().persistent().get(&milestone_key);
        if let Some(existing_milestone) = existing {
            if existing_milestone == milestone {
                // Identical replay: no-op, do not touch counters or indexes.
                return Ok(());
            }
            return Err(VerificationError::MilestoneAlreadyExists);
        }

        // Enforce EvidenceUsed uniqueness before any write.
        let evidence_key = DataKey::EvidenceUsed(evidence_hash.clone());
        if let Some((used_player, used_index)) = env
            .storage()
            .persistent()
            .get::<DataKey, (u64, u32)>(&evidence_key)
        {
            if used_player != player_id || used_index != milestone_index {
                return Err(VerificationError::EvidenceHashAlreadyUsed);
            }
        }

        // Validate the validator exists so the per-validator index is sound.
        if !env
            .storage()
            .persistent()
            .has(&DataKey::Validator(milestone.validator.clone()))
        {
            return Err(VerificationError::ValidatorNotFound);
        }

        // Commit the milestone record.
        env.storage().persistent().set(&milestone_key, &milestone);
        env.storage()
            .persistent()
            .extend_ttl(&milestone_key, PERSISTENT_TTL_MIN, PERSISTENT_TTL_MAX);

        // Commit the EvidenceUsed uniqueness index.
        env.storage()
            .persistent()
            .set(&evidence_key, &(player_id, milestone_index));
        env.storage()
            .persistent()
            .extend_ttl(&evidence_key, PERSISTENT_TTL_MIN, PERSISTENT_TTL_MAX);

        // Update MilestoneCounter for the player without double-counting.
        let counter_key = DataKey::MilestoneCounter(player_id);
        let current_counter: u32 = env.storage().persistent().get(&counter_key).unwrap_or(0u32);
        if milestone_index > current_counter {
            env.storage()
                .persistent()
                .set(&counter_key, &milestone_index);
            env.storage()
                .persistent()
                .extend_ttl(&counter_key, PERSISTENT_TTL_MIN, PERSISTENT_TTL_MAX);
        }

        // Update the global milestone index (deduped).
        let global_key = DataKey::GlobalMilestoneIndex;
        let mut global_index: Vec<GlobalMilestoneEntry> = env
            .storage()
            .persistent()
            .get(&global_key)
            .unwrap_or_else(|| Vec::new(&env));
        let mut already_indexed = false;
        for i in 0..global_index.len() {
            let entry = global_index.get(i).unwrap();
            if entry.player_id == player_id && entry.milestone_index == milestone_index {
                already_indexed = true;
                break;
            }
        }
        if !already_indexed {
            if global_index.len() >= MAX_GLOBAL_MILESTONE_INDEX {
                return Err(VerificationError::GlobalMilestoneIndexFull);
            }
            global_index.push_back(GlobalMilestoneEntry {
                player_id,
                milestone_index,
            });
            env.storage().persistent().set(&global_key, &global_index);
            env.storage().persistent().extend_ttl(
                &global_key,
                PERSISTENT_TTL_MIN,
                PERSISTENT_TTL_MAX,
            );
        }

        // Update the per-validator milestone index (deduped).
        let validator_index_key = DataKey::ValidatorMilestones(milestone.validator.clone());
        let mut validator_index: Vec<MilestoneRef> = env
            .storage()
            .persistent()
            .get(&validator_index_key)
            .unwrap_or_else(|| Vec::new(&env));
        let mut validator_has_entry = false;
        for i in 0..validator_index.len() {
            let entry = validator_index.get(i).unwrap();
            if entry.player_id == player_id && entry.milestone_index == milestone_index {
                validator_has_entry = true;
                break;
            }
        }
        if !validator_has_entry {
            validator_index.push_back(MilestoneRef {
                player_id,
                milestone_index,
            });
            env.storage()
                .persistent()
                .set(&validator_index_key, &validator_index);
            env.storage().persistent().extend_ttl(
                &validator_index_key,
                PERSISTENT_TTL_MIN,
                PERSISTENT_TTL_MAX,
            );
        }

        Ok(())
    }

    /// Admin-only, migration-window-gated replay of a `MilestoneDispute` record
    /// and its derived indexes/counters (`DisputeRound`, `PlayerDisputes`,
    /// `PlayerOpenDisputeCount`, `OpenDisputeIndex`, `ActiveDisputesCount`).
    ///
    /// Idempotent: replaying the identical dispute is a no-op. A conflicting
    /// dispute for the same `(player_id, milestone_index, round)` returns
    /// `DisputeAlreadyExists`.
    pub fn admin_seed_dispute(
        env: Env,
        player_id: u64,
        milestone_index: u32,
        dispute: MilestoneDispute,
    ) -> Result<(), VerificationError> {
        Self::bump_instance_ttl(&env);
        Self::require_initialized(&env)?;
        let _admin = require_admin(&env, &DataKey::Admin, ADMIN_BUMP_LEDGERS)?;
        Self::require_migration_window(&env)?;

        if dispute.player_id != player_id || dispute.milestone_index != milestone_index {
            return Err(VerificationError::InvalidInput);
        }
        if dispute.round >= MAX_DISPUTE_ROUNDS {
            return Err(VerificationError::InvalidInput);
        }
        if !env
            .storage()
            .persistent()
            .has(&DataKey::Milestone(player_id, milestone_index))
        {
            return Err(VerificationError::MilestoneNotFound);
        }

        let dispute_key =
            DataKey::MilestoneDispute(player_id, milestone_index, dispute.round);
        let existing: Option<MilestoneDispute> = env.storage().persistent().get(&dispute_key);
        if let Some(existing_dispute) = existing {
            if existing_dispute == dispute {
                // Identical replay: no-op.
                return Ok(());
            }
            return Err(VerificationError::DisputeAlreadyExists);
        }

        // Commit the dispute record.
        env.storage().persistent().set(&dispute_key, &dispute);
        env.storage()
            .persistent()
            .extend_ttl(&dispute_key, PERSISTENT_TTL_MIN, PERSISTENT_TTL_MAX);

        // Point the latest-round pointer at the seeded round (max wins).
        let round_key = DataKey::DisputeRound(player_id, milestone_index);
        let current_round: Option<u32> = env.storage().persistent().get(&round_key);
        let should_update_round = match current_round {
            Some(cur) => dispute.round >= cur,
            None => true,
        };
        if should_update_round {
            env.storage()
                .persistent()
                .set(&round_key, &dispute.round);
            env.storage()
                .persistent()
                .extend_ttl(&round_key, PERSISTENT_TTL_MIN, PERSISTENT_TTL_MAX);
        }

        // Update PlayerDisputes index (deduped).
        let player_disputes_key = DataKey::PlayerDisputes(player_id);
        let mut player_disputes: Vec<u32> = env
            .storage()
            .persistent()
            .get(&player_disputes_key)
            .unwrap_or_else(|| Vec::new(&env));
        if !player_disputes.contains(milestone_index) {
            player_disputes.push_back(milestone_index);
            env.storage()
                .persistent()
                .set(&player_disputes_key, &player_disputes);
            env.storage().persistent().extend_ttl(
                &player_disputes_key,
                PERSISTENT_TTL_MIN,
                PERSISTENT_TTL_MAX,
            );
        }

        // Only unresolved disputes contribute to open-dispute counters/indexes.
        if !dispute.resolved {
            let count: u32 = env
                .storage()
                .instance()
                .get(&DataKey::ActiveDisputesCount)
                .unwrap_or(0u32);
            env.storage().instance().set(
                &DataKey::ActiveDisputesCount,
                &safe_add_u32(count, 1).map_err(|_| VerificationError::Overflow)?,
            );

            let poc_key = DataKey::PlayerOpenDisputeCount(player_id);
            let open_count: u32 = env.storage().persistent().get(&poc_key).unwrap_or(0u32);
            env.storage().persistent().set(
                &poc_key,
                &safe_add_u32(open_count, 1).map_err(|_| VerificationError::Overflow)?,
            );
            env.storage()
                .persistent()
                .extend_ttl(&poc_key, PERSISTENT_TTL_MIN, PERSISTENT_TTL_MAX);

            let open_index_key = DataKey::OpenDisputeIndex;
            let mut open_index: Vec<(u64, u32, u32)> = env
                .storage()
                .persistent()
                .get(&open_index_key)
                .unwrap_or_else(|| Vec::new(&env));
            let entry = (player_id, milestone_index, dispute.round);
            if !open_index.contains(&entry) {
                open_index.push_back(entry);
                env.storage().persistent().set(&open_index_key, &open_index);
                env.storage().persistent().extend_ttl(
                    &open_index_key,
                    PERSISTENT_TTL_MIN,
                    PERSISTENT_TTL_MAX,
                );
            }
        }

        Ok(())
    }

    // -------------------------------------------------------------------------
    // Revocation cascade re-review (issue #1039)
    // -------------------------------------------------------------------------

    /// Returns `true` if the milestone at `(player_id, milestone_index)` is
    /// currently flagged as pending re-review due to a for-cause validator
    /// revocation cascade.  Returns `false` if it has never been flagged or
    /// has already been cleared by `rereview_milestone`.
    pub fn is_milestone_flagged(env: Env, player_id: u64, milestone_index: u32) -> bool {
        // Read the legacy key first so flags written by an older contract
        // version remain visible after an upgrade.
        if env
            .storage()
            .persistent()
            .has(&DataKey::MilestonePendingReReview(
                player_id,
                milestone_index,
            ))
        {
            return true;
        }

        let milestone: Milestone = match env
            .storage()
            .persistent()
            .get(&DataKey::Milestone(player_id, milestone_index))
        {
            Some(value) => value,
            None => return false,
        };

        // Check cascade pages for the primary validator AND all
        // co-attestors so that a ForCause revocation of any
        // co-attestor is detected.
        let wallets_to_check =
            Self::milestone_flag_wallets(&env, player_id, milestone_index, &milestone);

        for w in 0..wallets_to_check.len() {
            let wallet = wallets_to_check.get(w).unwrap();
            let count: u32 = env
                .storage()
                .persistent()
                .get(&DataKey::MilestonePendingReReviewCount(wallet.clone()))
                .unwrap_or(0);
            let page_count = count.div_ceil(MILESTONE_FLAG_PAGE_SIZE);
            for page_index in 0..page_count {
                if let Some(page) = env
                    .storage()
                    .persistent()
                    .get::<DataKey, Vec<MilestoneRef>>(&DataKey::MilestonePendingReReviewPage(
                        wallet.clone(),
                        page_index,
                    ))
                {
                    for i in 0..page.len() {
                        let reference = page.get(i).unwrap();
                        if reference.player_id == player_id
                            && reference.milestone_index == milestone_index
                        {
                            return true;
                        }
                    }
                }
            }
        }
        false
    }

    /// Clear a pending re-review flag on a milestone after independently
    /// confirming the underlying achievement.
    ///
    /// Caller (`reviewer`) must be a currently-active validator (not
    /// necessarily the original approver of the milestone).  Emits
    /// `milestone_flag_cleared` on success.
    ///
    /// Returns:
    /// - `MilestoneNotFound` if the milestone does not exist.
    /// - `NotEligibleToReReview` if the caller is not a currently-active
    ///   validator.
    /// - `MilestoneNotFlagged` if the milestone is not currently flagged.
    pub fn rereview_milestone(
        env: Env,
        reviewer: Address,
        player_id: u64,
        milestone_index: u32,
    ) -> Result<(), VerificationError> {
        reviewer.require_auth();

        // Milestone must exist.
        if !env
            .storage()
            .persistent()
            .has(&DataKey::Milestone(player_id, milestone_index))
        {
            return Err(VerificationError::MilestoneNotFound);
        }

        // Reviewer must be a currently-active validator.
        let validator_status = Self::get_validator_status(env.clone(), reviewer.clone());
        if validator_status != ValidatorStatus::Active {
            return Err(VerificationError::NotEligibleToReReview);
        }

        // Clear a legacy per-milestone flag when present.
        let legacy_flag_key = DataKey::MilestonePendingReReview(player_id, milestone_index);
        if env.storage().persistent().has(&legacy_flag_key) {
            env.storage().persistent().remove(&legacy_flag_key);
            events::milestone_flag_cleared(&env, &reviewer, player_id, milestone_index);
            return Ok(());
        }

        // New cascades store compact references in pages scoped to
        // each validator that approved this milestone. Check all
        // attestors (primary + co-attestors) so that a ForCause
        // revocation of any co-attestor can be cleared.
        let milestone: Milestone = env
            .storage()
            .persistent()
            .get(&DataKey::Milestone(player_id, milestone_index))
            .ok_or(VerificationError::MilestoneNotFound)?;
        let wallets_to_check =
            Self::milestone_flag_wallets(&env, player_id, milestone_index, &milestone);
        let mut cleared = false;
        for i in 0..wallets_to_check.len() {
            let wallet = wallets_to_check.get(i).unwrap();
            let count_key = DataKey::MilestonePendingReReviewCount(wallet.clone());
            let count: u32 = env.storage().persistent().get(&count_key).unwrap_or(0);
            let page_count = count.div_ceil(MILESTONE_FLAG_PAGE_SIZE);
            for page_index in 0..page_count {
                let page_key = DataKey::MilestonePendingReReviewPage(wallet.clone(), page_index);
                let page: Vec<MilestoneRef> = env
                    .storage()
                    .persistent()
                    .get(&page_key)
                    .unwrap_or_else(|| Vec::new(&env));
                let mut replacement: Vec<MilestoneRef> = Vec::new(&env);
                for j in 0..page.len() {
                    let reference = page.get(j).unwrap();
                    if reference.player_id == player_id
                        && reference.milestone_index == milestone_index
                    {
                        cleared = true;
                    } else {
                        replacement.push_back(reference);
                    }
                }
                if cleared {
                    env.storage().persistent().set(&page_key, &replacement);
                    env.storage().persistent().extend_ttl(
                        &page_key,
                        PERSISTENT_TTL_MIN,
                        PERSISTENT_TTL_MAX,
                    );
                    // Decrement the count for this wallet.
                    env.storage()
                        .persistent()
                        .set(&count_key, &count.saturating_sub(1));
                    env.storage().persistent().extend_ttl(
                        &count_key,
                        PERSISTENT_TTL_MIN,
                        PERSISTENT_TTL_MAX,
                    );
                    break;
                }
            }
            if cleared {
                break;
            }
        }

        if !cleared {
            return Err(VerificationError::MilestoneNotFlagged);
        }
        events::milestone_flag_cleared(&env, &reviewer, player_id, milestone_index);
        Ok(())
    }

    /// Return the stored `RevocationRecord` for a validator wallet, if any.
    ///
    /// Returns `None` if the validator has never been revoked via the new
    /// severity-aware `revoke_validator` path (i.e. old routine revocations
    /// performed before this feature shipped will not have a record).
    pub fn get_revocation_record(env: Env, wallet: Address) -> Option<RevocationRecord> {
        env.storage()
            .persistent()
            .get(&DataKey::RevocationRecord(wallet))
    }

    /// Return prior revocation records preserved when a Routine revocation
    /// was escalated to ForCause (issue #1393). Empty if no escalation has
    /// occurred for this wallet.
    pub fn get_revocation_history(env: Env, wallet: Address) -> Vec<RevocationRecord> {
        env.storage()
            .persistent()
            .get(&DataKey::RevocationHistory(wallet))
            .unwrap_or_else(|| Vec::new(&env))
    }

    /// Returns the total number of disputes filed for a given `player_id`.
    pub fn get_player_dispute_count(env: Env, player_id: u64) -> u32 {
        let disputes_key = DataKey::PlayerDisputes(player_id);
        if let Some(stored) = env
            .storage()
            .persistent()
            .get::<DataKey, Vec<u32>>(&disputes_key)
        {
            stored.len()
        } else {
            let count = Self::get_milestone_count(env.clone(), player_id);
            let mut dispute_count = 0u32;
            for i in 1..=count {
                if env
                    .storage()
                    .persistent()
                    .has(&DataKey::DisputeRound(player_id, i))
                {
                    dispute_count += 1;
                }
            }
            dispute_count
        }
    }

    /// Return a paginated list of disputes filed for a given `player_id`.
    ///
    /// `limit` is capped at 50 entries, consistent with pagination elsewhere.
    pub fn get_player_disputes(
        env: Env,
        player_id: u64,
        offset: u32,
        limit: u32,
    ) -> Vec<MilestoneDispute> {
        Self::list_player_disputes_helper(&env, player_id, None, offset, limit)
    }

    /// Return a paginated list of disputes for a player, filtered by resolution status.
    ///
    /// If `resolved` is true, only resolved disputes are returned.
    /// If `resolved` is false, only open/unresolved disputes are returned.
    /// `limit` is capped at 50 entries.
    pub fn get_player_disputes_by_status(
        env: Env,
        player_id: u64,
        resolved: bool,
        offset: u32,
        limit: u32,
    ) -> Vec<MilestoneDispute> {
        Self::list_player_disputes_helper(&env, player_id, Some(resolved), offset, limit)
    }

    fn list_player_disputes_helper(
        env: &Env,
        player_id: u64,
        status_filter: Option<bool>,
        offset: u32,
        limit: u32,
    ) -> Vec<MilestoneDispute> {
        let cap = limit.clamp(1, 50);
        let mut results = Vec::new(env);

        let disputes_key = DataKey::PlayerDisputes(player_id);
        let indices: Vec<u32> = if let Some(stored) = env
            .storage()
            .persistent()
            .get::<DataKey, Vec<u32>>(&disputes_key)
        {
            stored
        } else {
            let count = Self::get_milestone_count(env.clone(), player_id);
            let mut list = Vec::new(env);
            for i in 1..=count {
                if env
                    .storage()
                    .persistent()
                    .has(&DataKey::DisputeRound(player_id, i))
                {
                    list.push_back(i);
                }
            }
            list
        };

        let mut skipped = 0u32;
        for i in 0..indices.len() {
            let m_idx = indices.get(i).unwrap();
            if let Ok(dispute) = Self::get_dispute(env.clone(), player_id, m_idx) {
                if let Some(req_resolved) = status_filter {
                    if dispute.resolved != req_resolved {
                        continue;
                    }
                }
                if skipped < offset {
                    skipped += 1;
                    continue;
                }
                results.push_back(dispute);
                if results.len() >= cap {
                    break;
                }
            }
        }
        results
    }

    // -------------------------------------------------------------------------
    // Internal helpers
    // -------------------------------------------------------------------------

    #[inline(always)]
    /// Wallets whose re-review pages may hold a flag for this milestone: the
    /// primary validator followed by any distinct co-attestors.
    fn milestone_flag_wallets(
        env: &Env,
        player_id: u64,
        milestone_index: u32,
        milestone: &Milestone,
    ) -> Vec<Address> {
        let attestors: Vec<Address> = env
            .storage()
            .persistent()
            .get(&DataKey::MilestoneAttestors(player_id, milestone_index))
            .unwrap_or_else(|| Vec::new(env));
        let mut wallets: Vec<Address> = Vec::new(env);
        wallets.push_back(milestone.validator.clone());
        for a in attestors.iter() {
            if !wallets.contains(&a) {
                wallets.push_back(a);
            }
        }
        wallets
    }

    fn read_total_milestone_count_u64(env: &Env) -> u64 {
        env.storage()
            .instance()
            .get::<DataKey, u64>(&DataKey::TotalMilestoneCountU64)
            .unwrap_or_else(|| {
                env.storage()
                    .instance()
                    .get::<DataKey, u32>(&DataKey::TotalMilestoneCount)
                    .unwrap_or(0u32) as u64
            })
    }

    /// Persist the O(1) distinct-player counter used by the activity report.
    fn set_validator_player_count(env: &Env, validator: &Address, count: u32) {
        let key = DataKey::ValidatorPlayerCount(validator.clone());
        env.storage().persistent().set(&key, &count);
        env.storage()
            .persistent()
            .extend_ttl(&key, PERSISTENT_TTL_MIN, PERSISTENT_TTL_MAX);
    }

    /// Increment both milestone totals. Neither can fail: the u64 count cannot
    /// realistically overflow and the legacy u32 count saturates, so a full
    /// counter can never brick approvals (#1454).
    fn bump_total_milestone_count(env: &Env) {
        let total = Self::read_total_milestone_count_u64(env).saturating_add(1);
        env.storage()
            .instance()
            .set(&DataKey::TotalMilestoneCountU64, &total);
        env.storage().instance().set(
            &DataKey::TotalMilestoneCount,
            &(total.min(u32::MAX as u64) as u32),
        );
    }

    /// O(1) append to the global milestone ring buffer.
    ///
    /// Reads one instance key (write_head), writes one persistent slot, and
    /// writes one instance key. `get_global_milestone_index` only needs
    /// `head % CAP` and whether `head >= CAP`, so once the buffer has filled
    /// the head is kept in `[CAP, 2 * CAP)` instead of counting up forever.
    /// That preserves both properties and means the head can never overflow
    /// `u32` (#1454).
    fn push_global_milestone(env: &Env, player_id: u64, milestone_index: u32) {
        let cap = MAX_GLOBAL_MILESTONE_INDEX;
        let write_head: u32 = env
            .storage()
            .instance()
            .get(&DataKey::GlobalMilestoneWriteHead)
            .unwrap_or(0u32);
        let slot = write_head % cap;
        env.storage().persistent().set(
            &DataKey::GlobalMilestoneSlot(slot),
            &GlobalMilestoneEntry {
                player_id,
                milestone_index,
            },
        );
        env.storage().persistent().extend_ttl(
            &DataKey::GlobalMilestoneSlot(slot),
            PERSISTENT_TTL_MIN,
            PERSISTENT_TTL_MAX,
        );
        let next_head = if write_head >= cap - 1 {
            cap + (slot + 1) % cap
        } else {
            write_head + 1
        };
        env.storage()
            .instance()
            .set(&DataKey::GlobalMilestoneWriteHead, &next_head);
    }

    fn bump_instance_ttl(env: &Env) {
        const INSTANCE_TTL_MIN: u32 = 100;
        const INSTANCE_TTL_MAX: u32 = 10000;
        env.storage()
            .instance()
            .extend_ttl(INSTANCE_TTL_MIN, INSTANCE_TTL_MAX);
    }

    fn require_initialized(env: &Env) -> Result<(), VerificationError> {
        if !env.storage().instance().has(&DataKey::Initialized) {
            return Err(VerificationError::NotInitialized);
        }
        Ok(())
    }

    fn require_migration_active(env: &Env) -> Result<(), VerificationError> {
        let active = env
            .storage()
            .instance()
            .get::<DataKey, bool>(&DataKey::MigrationActive)
            .unwrap_or(false);
        if !active {
            return Err(VerificationError::MigrationNotActive);
        }
        Ok(())
    }

    fn require_not_paused(env: &Env) -> Result<(), VerificationError> {
        if env
            .storage()
            .instance()
            .get::<DataKey, bool>(&DataKey::Paused)
            .unwrap_or(false)
        {
            return Err(VerificationError::ContractPaused);
        }
        Ok(())
    }

    /// Require that the player has not been erased via `registration.deregister_player`.
    /// This is the push-model erasure guard — registration pushes a tombstone to each
    /// contract rather than each contract pulling from registration on every write.
    fn require_player_not_erased(env: &Env, player_id: u64) -> Result<(), VerificationError> {
        if env
            .storage()
            .persistent()
            .get::<DataKey, bool>(&DataKey::Erased(player_id))
            .unwrap_or(false)
        {
            return Err(VerificationError::PlayerErased);
        }
        Ok(())
    }

    /// Mark a player as erased. Called by `registration.deregister_player` after
    /// purging the player's data from all contracts. Once set, all player-scoped
    /// writes are permanently blocked for this player_id.
    ///
    /// Only the registration contract may call this function (enforced via auth).
    pub fn mark_player_erased(env: Env, player_id: u64) -> Result<(), VerificationError> {
        // Verify the caller is the registration contract
        let registration_addr = env
            .storage()
            .instance()
            .get::<DataKey, Address>(&DataKey::RegistrationContract);
        let registration_addr =
            registration_addr.ok_or(VerificationError::RegistrationNotConfigured)?;

        registration_addr.require_auth();

        // Write the tombstone flag with long TTL (same as core identity data)
        env.storage()
            .persistent()
            .set(&DataKey::Erased(player_id), &true);
        env.storage().persistent().extend_ttl(
            &DataKey::Erased(player_id),
            PERSISTENT_TTL_MIN,
            PERSISTENT_TTL_MAX,
        );

        Ok(())
    }

    /// Enforce the per-wallet validator registration cooldown.
    ///
    /// Reads the last-sent timestamp stored under `last_sent_key`.  If a
    /// timestamp is present and the current ledger time is before
    /// `last_sent + cooldown_secs`, returns `RegistrationCooldown`.
    /// A cooldown of 0 disables the check entirely.
    fn enforce_reg_cooldown(env: &Env, last_sent_key: &DataKey) -> Result<(), VerificationError> {
        let cooldown_secs: u64 = env
            .storage()
            .instance()
            // Dummy `0` discriminator is part of the stored key; see `DataKey::RegCooldownSecs`.
            .get(&DataKey::RegCooldownSecs(0))
            .unwrap_or(DEFAULT_REG_COOLDOWN_SECS);

        if cooldown_secs == 0 {
            return Ok(());
        }

        let now = env.ledger().timestamp();
        if let Some(last_sent) = env
            .storage()
            .persistent()
            .get::<DataKey, u64>(last_sent_key)
        {
            let next_allowed =
                safe_add_u64(last_sent, cooldown_secs).map_err(|_| VerificationError::Overflow)?;
            if now < next_allowed {
                return Err(VerificationError::RegistrationCooldown);
            }
        }
        Ok(())
    }

    /// Shared input validation for `register_validator` / `batch_register_validators`.
    /// Validate both tag bounds and pairwise uniqueness (bounded at 10 tags).
    fn validate_specializations(tags: &Vec<String>) -> Result<(), VerificationError> {
        if tags.len() > MAX_SPECIALIZATIONS {
            return Err(VerificationError::InvalidInput);
        }
        for i in 0..tags.len() {
            let tag = tags.get(i).unwrap();
            if tag.is_empty() || tag.len() > MAX_SPECIALIZATION_TAG_LEN {
                return Err(VerificationError::InvalidInput);
            }
            for j in 0..i {
                if tags.get(j).unwrap() == tag {
                    return Err(VerificationError::InvalidInput);
                }
            }
        }
        Ok(())
    }
    fn validate_validator_input(
        env: &Env,
        wallet: &Address,
        credentials: &String,
        affiliation: &String,
        specializations: &Vec<String>,
    ) -> Result<(), VerificationError> {
        Self::enforce_reg_cooldown(env, &DataKey::ValidatorRegLastSent(wallet.clone()))?;

        if credentials.len() > MAX_CREDENTIALS_LEN || credentials.len() < MIN_CREDENTIALS_LEN {
            return Err(VerificationError::InvalidInput);
        }
        if affiliation.len() > MAX_CREDENTIALS_LEN {
            return Err(VerificationError::InvalidInput);
        }
        Self::validate_specializations(specializations)?;
        if env
            .storage()
            .persistent()
            .has(&DataKey::Validator(wallet.clone()))
        {
            return Err(VerificationError::ValidatorAlreadyRegistered);
        }
        Ok(())
    }

    /// Persist a newly registered validator (record, vector entry, cooldown,
    /// event). Callers own counter updates so batch registration can bump
    /// once per batch.
    fn write_validator(
        env: &Env,
        wallet: Address,
        credentials: String,
        affiliation: String,
        specializations: Vec<String>,
        validator_vector: &mut Vec<Address>,
    ) -> Result<(), VerificationError> {
        let validator = Validator {
            wallet: wallet.clone(),
            credentials: credentials.clone(),
            affiliation,
            registered_at: env.ledger().timestamp(),
            active: true,
            specializations,
        };
        env.storage()
            .persistent()
            .set(&DataKey::Validator(wallet.clone()), &validator);
        env.storage().persistent().extend_ttl(
            &DataKey::Validator(wallet.clone()),
            PERSISTENT_TTL_MIN,
            PERSISTENT_TTL_MAX,
        );

        validator_vector.push_back(wallet.clone());

        let now = env.ledger().timestamp();
        env.storage()
            .persistent()
            .set(&DataKey::ValidatorRegLastSent(wallet.clone()), &now);
        env.storage().persistent().extend_ttl(
            &DataKey::ValidatorRegLastSent(wallet.clone()),
            PERSISTENT_TTL_MIN,
            PERSISTENT_TTL_MAX,
        );

        events::validator_registered(env, &wallet, &credentials);
        Ok(())
    }

    /// Handle revoke of an already-inactive validator (issue #1393).
    fn handle_inactive_re_revoke(
        env: &Env,
        admin: &Address,
        wallet: &Address,
        severity: RevocationSeverity,
        reason_str: String,
    ) -> Result<(), VerificationError> {
        let existing: Option<RevocationRecord> = env
            .storage()
            .persistent()
            .get(&DataKey::RevocationRecord(wallet.clone()));

        let Some(existing) = existing else {
            return Err(VerificationError::ValidatorAlreadyRevoked);
        };

        match (&existing.severity, &severity) {
            // Same severity or ForCause → Routine downgrade: rejected.
            (RevocationSeverity::Routine, RevocationSeverity::Routine)
            | (RevocationSeverity::ForCause, RevocationSeverity::ForCause)
            | (RevocationSeverity::ForCause, RevocationSeverity::Routine) => {
                Err(VerificationError::ValidatorAlreadyRevoked)
            }
            // Routine → ForCause escalation: preserve original record, start cascade.
            (RevocationSeverity::Routine, RevocationSeverity::ForCause) => {
                let mut history: Vec<RevocationRecord> = env
                    .storage()
                    .persistent()
                    .get(&DataKey::RevocationHistory(wallet.clone()))
                    .unwrap_or_else(|| Vec::new(env));
                history.push_back(existing.clone());
                env.storage()
                    .persistent()
                    .set(&DataKey::RevocationHistory(wallet.clone()), &history);
                env.storage().persistent().extend_ttl(
                    &DataKey::RevocationHistory(wallet.clone()),
                    PERSISTENT_TTL_MIN,
                    PERSISTENT_TTL_MAX,
                );

                let escalated = RevocationRecord {
                    severity: RevocationSeverity::ForCause,
                    reason: reason_str.clone(),
                    // Preserve the original revocation timestamp.
                    revoked_at: existing.revoked_at,
                    admin: admin.clone(),
                };
                env.storage()
                    .persistent()
                    .set(&DataKey::RevocationRecord(wallet.clone()), &escalated);
                env.storage().persistent().extend_ttl(
                    &DataKey::RevocationRecord(wallet.clone()),
                    PERSISTENT_TTL_MIN,
                    PERSISTENT_TTL_MAX,
                );

                env.storage()
                    .persistent()
                    .set(&DataKey::ValidatorRevokedForCause(wallet.clone()), &true);
                events::validator_revoked(env, admin, wallet, &reason_str);
                events::validator_revoked_for_cause(env, admin, wallet, &reason_str);
                Self::remove_dispute_votes_for_validator(env, wallet);

                // Never reset an in-progress cascade cursor to 0.
                let start: u32 = env
                    .storage()
                    .persistent()
                    .get(&DataKey::RevocationCascadeCursor(wallet.clone()))
                    .unwrap_or(0);
                Self::run_cascade_sweep(env, wallet, start)?;
                Ok(())
            }
        }
    }

    /// Check that approve_milestone is not paused (function-scoped circuit breaker).
    /// Independent of the whole-contract pause flag.
    fn require_approve_milestone_not_paused(env: &Env) -> Result<(), VerificationError> {
        if env
            .storage()
            .instance()
            .get::<DataKey, bool>(&DataKey::PausedApproveMilestone)
            .unwrap_or(false)
        {
            return Err(VerificationError::ApproveMilestonePaused);
        }
        Ok(())
    }

    /// Retroactively invalidate `wallet`'s contribution to every still-open
    /// (sub-threshold) pending attestation claim it has voted on, called
    /// from `revoke_validator` / `batch_revoke_validators`.
    ///
    /// (#1375) For-cause revocation: remove `wallet`'s jury votes from every
    /// currently-open dispute. Scans the `OpenDisputeIndex` (bounded by
    /// `ActiveDisputesCount`) and for each dispute checks whether a
    /// `DataKey::DisputeVote(player_id, milestone_index, wallet)` exists.
    /// When found, the vote is removed and the running tally on the dispute
    /// record is decremented so `tally_dispute` sees accurate counts.
    fn remove_dispute_votes_for_validator(env: &Env, wallet: &Address) {
        let open_index: Vec<(u64, u32, u32)> = env
            .storage()
            .persistent()
            .get(&DataKey::OpenDisputeIndex)
            .unwrap_or_else(|| Vec::new(env));

        for i in 0..open_index.len() {
            let (player_id, milestone_index, round) = open_index.get(i).unwrap();
            let vote_key = DataKey::DisputeVote(player_id, milestone_index, round, wallet.clone());
            if let Some(vote) = env
                .storage()
                .persistent()
                .get::<DataKey, DisputeVote>(&vote_key)
            {
                env.storage().persistent().remove(&vote_key);

                let dispute_key = DataKey::MilestoneDispute(player_id, milestone_index, round);
                if let Some(mut dispute) = env
                    .storage()
                    .persistent()
                    .get::<DataKey, MilestoneDispute>(&dispute_key)
                {
                    if !dispute.resolved {
                        if vote.for_upheld && dispute.votes_for > 0 {
                            dispute.votes_for -= 1;
                        } else if !vote.for_upheld && dispute.votes_against > 0 {
                            dispute.votes_against -= 1;
                        }
                        env.storage().persistent().set(&dispute_key, &dispute);
                        let count_key =
                            DataKey::DisputeVoteCount(player_id, milestone_index, round);
                        let count: u32 = env.storage().persistent().get(&count_key).unwrap_or(0u32);
                        if count > 0 {
                            env.storage().persistent().set(&count_key, &(count - 1));
                        }
                    }
                }
            }
        }
    }

    /// Bounded to `MAX_PENDING_VOTES_PER_VALIDATOR` — see
    /// `DataKey::ValidatorPendingVotes` — so this never scans more than a
    /// small constant number of entries regardless of how many claims exist
    /// contract-wide or how long the validator has been registered. Returns
    /// the number of claims actually decremented, for the emitted event.
    ///
    /// #1613: after retracting the vote, a claim whose snapshotted threshold
    /// exceeds `active_count` can never commit, so its round is aborted: the
    /// remaining votes are deleted, the claim is removed (the evidence may be
    /// re-attested under the then-current threshold) and
    /// `attestation_round_aborted` is emitted.
    fn invalidate_pending_votes_for_validator(
        env: &Env,
        wallet: &Address,
        active_count: u32,
    ) -> u32 {
        let pending_votes_key = DataKey::ValidatorPendingVotes(wallet.clone());
        let refs: Vec<PendingVoteRef> = env
            .storage()
            .persistent()
            .get(&pending_votes_key)
            .unwrap_or_else(|| Vec::new(env));

        let mut invalidated = 0u32;
        for i in 0..refs.len() {
            let vref = refs.get(i).unwrap();
            let claim_key =
                DataKey::PendingMilestoneClaim(vref.player_id, vref.evidence_hash.clone());
            if let Some(mut claim) = env
                .storage()
                .persistent()
                .get::<DataKey, PendingMilestoneClaim>(&claim_key)
            {
                // Only claims still in the same round the vote was cast for
                // are live; a claim that already moved to a later round (via
                // expiry) already discarded this vote implicitly.
                if claim.round == vref.round && claim.vote_count > 0 {
                    claim.vote_count -= 1;
                    // Remove this validator from the attestor list so
                    // the attestor set stays consistent with the
                    // live vote count.
                    let mut new_voters: Vec<Address> = Vec::new(env);
                    for j in 0..claim.voters.len() {
                        let a = claim.voters.get(j).unwrap();
                        if &a != wallet {
                            new_voters.push_back(a);
                        }
                    }
                    claim.voters = new_voters;
                    env.storage().persistent().set(&claim_key, &claim);
                    let vote_key = DataKey::PendingMilestoneVote(
                        vref.player_id,
                        vref.evidence_hash.clone(),
                        vref.round,
                        wallet.clone(),
                    );
                    env.storage().persistent().remove(&vote_key);
                    invalidated += 1;

                    if claim.threshold > active_count {
                        Self::delete_claim_round_votes(env, &claim);
                        env.storage().persistent().remove(&claim_key);
                        events::attestation_round_aborted(
                            env,
                            claim.player_id,
                            &claim.evidence_hash,
                            claim.round,
                            claim.threshold,
                            active_count,
                        );
                    }
                }
            }
        }

        if !refs.is_empty() {
            env.storage().persistent().remove(&pending_votes_key);
        }
        invalidated
    }

    /// `sha256(description.to_bytes())` — binds every vote in an
    /// `attest_milestone` round to the exact same description text without
    /// needing to store (or compare) the full string per-vote (issue #1397).
    fn hash_description(env: &Env, description: &String) -> BytesN<32> {
        let mut buf = Bytes::new(env);
        buf.append(&description.to_bytes());
        env.crypto().sha256(&buf).into()
    }

    /// TTL bounds for a `DataKey::PendingMilestoneVote` marker, derived from
    /// the *current* voting window rather than the blanket
    /// `PERSISTENT_TTL_MAX` — a vote marker only needs to outlive its own
    /// round's voting window (plus a safety margin), not the maximum policy
    /// TTL, so a short admin-configured window does not force every vote key
    /// to be kept alive for up to `PERSISTENT_TTL_MAX` ledgers regardless.
    /// Returns `(threshold_ttl, extend_to_ttl)` for `extend_ttl`.
    fn attestation_vote_ttl(window_secs: u64) -> (u32, u32) {
        let window_ledgers = (window_secs / 5) as u32;
        let ttl = window_ledgers
            .saturating_add(ATTESTATION_VOTE_TTL_MARGIN_LEDGERS)
            .clamp(PERSISTENT_TTL_MIN, PERSISTENT_TTL_MAX);
        (PERSISTENT_TTL_MIN.min(ttl), ttl)
    }

    /// Delete every `DataKey::PendingMilestoneVote` entry cast in `claim`'s
    /// current round (bounded by `claim.voters`, itself bounded by
    /// `threshold <= MAX_VALIDATORS`), and prune the matching
    /// `(player_id, evidence_hash, round)` reference from each voter's
    /// `DataKey::ValidatorPendingVotes` list. Called on round expiry, on
    /// threshold-commit, and by `prune_expired_claim` (issue #1398) so
    /// stale vote storage does not linger until natural TTL expiry.
    fn delete_claim_round_votes(env: &Env, claim: &PendingMilestoneClaim) {
        for i in 0..claim.voters.len() {
            let w = claim.voters.get(i).unwrap();
            let vote_key = DataKey::PendingMilestoneVote(
                claim.player_id,
                claim.evidence_hash.clone(),
                claim.round,
                w.clone(),
            );
            env.storage().persistent().remove(&vote_key);

            let pkey = DataKey::ValidatorPendingVotes(w.clone());
            if let Some(refs) = env
                .storage()
                .persistent()
                .get::<DataKey, Vec<PendingVoteRef>>(&pkey)
            {
                let mut kept: Vec<PendingVoteRef> = Vec::new(env);
                for j in 0..refs.len() {
                    let r = refs.get(j).unwrap();
                    if !(r.player_id == claim.player_id
                        && r.evidence_hash == claim.evidence_hash
                        && r.round == claim.round)
                    {
                        kept.push_back(r);
                    }
                }
                if kept.is_empty() {
                    env.storage().persistent().remove(&pkey);
                } else {
                    env.storage().persistent().set(&pkey, &kept);
                }
            }
        }
    }

    /// Gate milestone commitment on the player being currently active in
    /// the registration contract (issue #1399).
    ///
    /// Fails closed: if `DataKey::RegistrationContract` has never been wired
    /// (`set_registration_contract`) the call is rejected with
    /// `RegistrationNotConfigured` (issue #1622), matching progress's
    /// `RegistrationNotConfigured` behaviour (#1409).
    ///
    /// Once wired, a single `get_player_status(player_id)` call decides:
    /// any failure (unknown `player_id`) → `PlayerNotRegistered`;
    /// `Deactivated` → `PlayerDeactivated`; `Active` → allowed.
    fn require_active_player(env: &Env, player_id: u64) -> Result<(), VerificationError> {
        let Some(reg_addr) = env
            .storage()
            .instance()
            .get::<DataKey, Address>(&DataKey::RegistrationContract)
        else {
            return Err(VerificationError::RegistrationNotConfigured);
        };

        let args: Vec<Val> = (player_id,).into_val(env);
        let status = env.try_invoke_contract::<RegPlayerStatus, soroban_sdk::Error>(
            &reg_addr,
            &Symbol::new(env, "get_player_status"),
            args,
        );
        match status {
            Ok(Ok(RegPlayerStatus::Active)) => {}
            Ok(Ok(RegPlayerStatus::Deactivated)) => {
                return Err(VerificationError::PlayerDeactivated)
            }
            _ => return Err(VerificationError::PlayerNotRegistered),
        }

        Ok(())
    }

    /// Shared milestone commit used by `approve_milestone`,
    /// `submit_attested_milestone`, and `attest_milestone` (on threshold
    /// cross). Caller must already have authenticated the validator and
    /// validated description/evidence/category constraints.
    fn commit_approved_milestone(
        env: &Env,
        validator_wallet: &Address,
        validator: &Validator,
        player_id: u64,
        description: String,
        evidence_hash: String,
        attestor_wallets: Vec<Address>,
    ) -> Result<u32, VerificationError> {
        Self::require_active_player(env, player_id)?;

        let evidence_used_key = DataKey::EvidenceUsed(evidence_hash.clone());
        if env.storage().persistent().has(&evidence_used_key) {
            return Err(VerificationError::DuplicateEvidence);
        }

        // Deduplicate attestor wallets in-place (same validator may
        // appear twice if they voted across a round expiry).
        let mut unique_attestors: Vec<Address> = Vec::new(env);
        for i in 0..attestor_wallets.len() {
            let wallet = attestor_wallets.get(i).unwrap();
            if !unique_attestors.contains(&wallet) {
                unique_attestors.push_back(wallet);
            }
        }

        // #1615: only the committing validator counts toward the cap. In
        // k-of-n mode co-attestors cannot commit alone, so charging them as
        // well made `floor(5n/k)` a permanent ceiling on a player's milestones.
        // The count is also windowed, so the ceiling is a rate, not a total.
        let now = env.ledger().timestamp();
        let vp_key = DataKey::ValidatorPlayerMilestoneCount(validator_wallet.clone(), player_id);
        let vw_key = DataKey::ValidatorPlayerWindowStart(validator_wallet.clone(), player_id);
        let window_start: u64 = env.storage().persistent().get(&vw_key).unwrap_or(0u64);
        let window_open = now < window_start.saturating_add(PLAYER_VALIDATOR_WINDOW_SECS);
        let vp_count: u32 = if window_open {
            env.storage().persistent().get(&vp_key).unwrap_or(0u32)
        } else {
            0
        };
        if vp_count >= MAX_MILESTONES_PER_PLAYER_PER_VALIDATOR {
            return Err(VerificationError::MilestoneLimitExceeded);
        }

        let counter_key = DataKey::MilestoneCounter(player_id);
        let index: u32 = env.storage().persistent().get(&counter_key).unwrap_or(0u32);
        let next_index = safe_add_u32(index, 1).map_err(|_| VerificationError::Overflow)?;

        let milestone = Milestone {
            player_id,
            validator: validator_wallet.clone(),
            description: description.clone(),
            evidence_hash: evidence_hash.clone(),
            approved_at: env.ledger().timestamp(),
            ledger_sequence: env.ledger().sequence(),
        };

        env.storage()
            .persistent()
            .set(&DataKey::Milestone(player_id, next_index), &milestone);
        env.storage().persistent().extend_ttl(
            &DataKey::Milestone(player_id, next_index),
            PERSISTENT_TTL_MIN,
            PERSISTENT_TTL_MAX,
        );

        env.storage().persistent().set(&counter_key, &next_index);
        env.storage()
            .persistent()
            .extend_ttl(&counter_key, PERSISTENT_TTL_MIN, PERSISTENT_TTL_MAX);

        env.storage()
            .persistent()
            .set(&evidence_used_key, &(player_id, next_index));
        env.storage().persistent().extend_ttl(
            &evidence_used_key,
            PERSISTENT_TTL_MIN,
            PERSISTENT_TTL_MAX,
        );

        // Persist the full attestor set so every co-attestor is durable.
        env.storage().persistent().set(
            &DataKey::MilestoneAttestors(player_id, next_index),
            &unique_attestors,
        );
        env.storage().persistent().extend_ttl(
            &DataKey::MilestoneAttestors(player_id, next_index),
            PERSISTENT_TTL_MIN,
            PERSISTENT_TTL_MAX,
        );

        let val_key = DataKey::ValidatorMilestoneCount(validator_wallet.clone());
        let val_count: u32 = env.storage().persistent().get(&val_key).unwrap_or(0u32);
        env.storage().persistent().set(
            &val_key,
            &(safe_add_u32(val_count, 1).map_err(|_| VerificationError::Overflow)?),
        );
        env.storage()
            .persistent()
            .extend_ttl(&val_key, PERSISTENT_TTL_MIN, PERSISTENT_TTL_MAX);

        env.storage().persistent().set(
            &vp_key,
            &(safe_add_u32(vp_count, 1).map_err(|_| VerificationError::Overflow)?),
        );
        env.storage()
            .persistent()
            .extend_ttl(&vp_key, PERSISTENT_TTL_MAX, PERSISTENT_TTL_MAX);
        if !window_open || vp_count == 0 {
            env.storage().persistent().set(&vw_key, &now);
            env.storage()
                .persistent()
                .extend_ttl(&vw_key, PERSISTENT_TTL_MAX, PERSISTENT_TTL_MAX);
        }

        let vp_index_key = DataKey::ValidatorPlayers(validator_wallet.clone());
        let mut vp_players: Vec<u64> = env
            .storage()
            .persistent()
            .get(&vp_index_key)
            .unwrap_or_else(|| Vec::new(env));
        if !vp_players.contains(player_id) {
            vp_players.push_back(player_id);
            env.storage().persistent().set(&vp_index_key, &vp_players);
            Self::set_validator_player_count(env, validator_wallet, vp_players.len());
            env.storage().persistent().extend_ttl(
                &vp_index_key,
                PERSISTENT_TTL_MAX,
                PERSISTENT_TTL_MAX,
            );
        }

        Self::bump_total_milestone_count(env);
        Self::push_global_milestone(env, player_id, next_index);

        // Every attestor's approval list gets the milestone, so a for-cause
        // cascade on any co-attestor reaches it (#1365).
        for i in 0..unique_attestors.len() {
            let attestor = unique_attestors.get(i).unwrap();
            let validator_milestones_key = DataKey::ValidatorMilestones(attestor);
            let mut validator_milestones: Vec<MilestoneRef> = env
                .storage()
                .persistent()
                .get(&validator_milestones_key)
                .unwrap_or_else(|| Vec::new(env));
            validator_milestones.push_back(MilestoneRef {
                player_id,
                milestone_index: next_index,
            });
            env.storage()
                .persistent()
                .set(&validator_milestones_key, &validator_milestones);
            env.storage().persistent().extend_ttl(
                &validator_milestones_key,
                PERSISTENT_TTL_MAX,
                PERSISTENT_TTL_MAX,
            );
        }

        events::milestone_approved(
            env,
            player_id,
            validator_wallet,
            next_index,
            &description,
            &evidence_hash,
        );

        // Diversity check uses the primary validator (the one whose vote
        // crossed the threshold) — this preserves the existing behaviour.
        let mut player_affiliations: Vec<String> = env
            .storage()
            .persistent()
            .get(&DataKey::PlayerAffiliations(player_id))
            .unwrap_or_else(|| Vec::new(env));

        if !player_affiliations.contains(&validator.affiliation) {
            player_affiliations.push_back(validator.affiliation.clone());
            env.storage().persistent().set(
                &DataKey::PlayerAffiliations(player_id),
                &player_affiliations,
            );
        }
        // Keep the diversity record alive on every approval (#1533).
        if env
            .storage()
            .persistent()
            .has(&DataKey::PlayerAffiliations(player_id))
        {
            env.storage().persistent().extend_ttl(
                &DataKey::PlayerAffiliations(player_id),
                PERSISTENT_TTL_MAX,
                PERSISTENT_TTL_MAX,
            );
        }

        let diversity_config = Self::get_diversity_config(env.clone());
        let required_count = diversity_config
            .as_ref()
            .map(|c| c.required_distinct_affiliations)
            .unwrap_or(0u32);
        let mut advance_allowed = true;
        if let Some(config) = diversity_config {
            if next_index >= config.starting_milestone_index
                && player_affiliations.len() < config.required_distinct_affiliations
            {
                advance_allowed = false;
            }
        }

        if advance_allowed {
            if let Some(progress_addr) = env
                .storage()
                .instance()
                .get::<DataKey, Address>(&DataKey::ProgressContract)
            {
                let progress_client = progress_contract::Client::new(env, &progress_addr);
                match progress_client.try_advance_level(validator_wallet, &player_id, &next_index) {
                    Ok(_) => {}
                    Err(Ok(progress_contract::ProgressError::AlreadyAtMaxLevel)) => {
                        events::level_advancement_skipped(
                            env,
                            player_id,
                            &soroban_sdk::String::from_str(env, "AlreadyAtMaxLevel"),
                        );
                    }
                    Err(e) => {
                        let code = match &e {
                            Ok(pe) => *pe as u32,
                            Err(_) => 0u32,
                        };
                        events::progress_call_failed(env, player_id, code);
                        return Err(VerificationError::ProgressCallFailed);
                    }
                }
            } else {
                if !env.storage().instance().has(&DataKey::ProgressContract) {
                    events::progress_contract_not_set(env, player_id);
                }
            }
        } else {
            let affiliations_count = player_affiliations.len();
            events::level_advancement_deferred(
                env,
                player_id,
                next_index,
                affiliations_count,
                required_count,
            );
            if !env.storage().instance().has(&DataKey::ProgressContract) {
                events::progress_contract_not_set(env, player_id);
            }
        }

        Ok(next_index)
    }

    /// Canonical attestation message bytes for ed25519 signing/verification.
    ///
    /// The v2 domain adds `expires_at` to the signed payload so a stale
    /// signature can be rejected even if the nonce bitmap window has slid
    /// past the original nonce (issue #1381).
    fn attestation_message(env: &Env, attestation: &MilestoneAttestation) -> Bytes {
        let mut message = Bytes::new(env);
        message.extend_from_slice(ATTESTATION_DOMAIN.as_bytes());
        message.append(&attestation.contract_id.clone().to_xdr(env));
        message.append(&Bytes::from_slice(env, &attestation.network_id.to_array()));
        message.append(&attestation.validator_wallet.clone().to_xdr(env));
        message.extend_from_slice(&attestation.player_id.to_be_bytes());
        message.append(&attestation.description.clone().to_xdr(env));
        message.append(&attestation.evidence_hash.clone().to_xdr(env));
        message.extend_from_slice(&attestation.nonce.to_be_bytes());
        message.extend_from_slice(&attestation.expires_at.to_be_bytes());
        message
    }
}

// =============================================================================
// Tests
// =============================================================================
#[cfg(test)]
mod tests {

    // #1686: validator specialization changes must be indexable and deduplicated.
    #[test]
    fn test_specialization_update_emits_old_and_new_lists() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);
        let validator = Address::generate(&env);
        let old = soroban_sdk::vec![&env, String::from_str(&env, "physical-stats")];
        let new = soroban_sdk::vec![&env, String::from_str(&env, "identity-kyc")];
        client.register_validator(
            &validator,
            &String::from_str(&env, "UEFA-B-License"),
            &String::from_str(&env, "Default Academy"),
            &old,
        );
        client.set_validator_specializations(&validator, &new);
        assert_eq!(
            env.events().all(),
            soroban_sdk::vec![
                &env,
                (
                    client.address.clone(),
                    (Symbol::new(&env, "validator_specialization_updated"), admin,).into_val(&env),
                    (validator.clone(), old, new.clone()).into_val(&env),
                )
            ]
        );
        assert_eq!(client.get_validator(&validator).specializations, new);
    }

    #[test]
    fn test_set_specializations_rejects_duplicate_tags_and_keeps_original() {
        let env = setup_env();
        let client = deploy(&env, &Address::generate(&env));
        let validator = Address::generate(&env);
        client.register_validator(
            &validator,
            &String::from_str(&env, "UEFA-B-License"),
            &String::from_str(&env, "Default Academy"),
            &Vec::new(&env),
        );
        let tag = String::from_str(&env, "physical-stats");
        let duplicate = soroban_sdk::vec![&env, tag.clone(), tag];
        assert_eq!(
            client.try_set_validator_specializations(&validator, &duplicate),
            Err(Ok(VerificationError::InvalidInput))
        );
        assert_eq!(client.get_validator(&validator).specializations.len(), 0);
    }

    #[test]
    fn test_register_validator_rejects_duplicate_specializations() {
        let env = setup_env();
        let client = deploy(&env, &Address::generate(&env));
        let wallet = Address::generate(&env);
        let tag = String::from_str(&env, "physical-stats");
        let duplicate = soroban_sdk::vec![&env, tag.clone(), tag];
        assert_eq!(
            client.try_register_validator(
                &wallet,
                &String::from_str(&env, "UEFA-B-License"),
                &String::from_str(&env, "Default Academy"),
                &duplicate,
            ),
            Err(Ok(VerificationError::InvalidInput))
        );
        assert!(client.try_get_validator(&wallet).is_err());
    }

    #[test]
    fn test_batch_register_validators_rejects_duplicate_specializations() {
        let env = setup_env();
        let client = deploy(&env, &Address::generate(&env));
        let wallet = Address::generate(&env);
        let tag = String::from_str(&env, "physical-stats");
        let entries = soroban_sdk::vec![
            &env,
            (
                wallet.clone(),
                String::from_str(&env, "UEFA-B-License"),
                String::from_str(&env, "Default Academy"),
                soroban_sdk::vec![&env, tag.clone(), tag],
            )
        ];
        assert_eq!(
            client.try_batch_register_validators(&entries),
            Err(Ok(VerificationError::InvalidInput))
        );
        assert!(client.try_get_validator(&wallet).is_err());
    }

    // #1687: reject empty and 1/2-byte descriptions in all three entrypoints.
    #[test]
    fn test_approve_milestone_rejects_short_descriptions() {
        let env = setup_env();
        let client = deploy(&env, &Address::generate(&env));
        let validator = Address::generate(&env);
        client.register_validator(
            &validator,
            &String::from_str(&env, "UEFA-B-License"),
            &String::from_str(&env, "Default Academy"),
            &Vec::new(&env),
        );
        for short in ["", "x", "xy"] {
            assert_eq!(
                client.try_approve_milestone(
                    &validator,
                    &1u64,
                    &String::from_str(&env, short),
                    &String::from_str(&env, VALID_CID_V0),
                    &None,
                ),
                Err(Ok(VerificationError::InvalidInput))
            );
        }
        assert_eq!(client.get_milestone_count(&1u64), 0);
    }

    #[test]
    fn test_attest_milestone_rejects_short_descriptions() {
        let env = setup_env();
        let client = deploy(&env, &Address::generate(&env));
        let validator = Address::generate(&env);
        client.register_validator(
            &validator,
            &String::from_str(&env, "UEFA-B-License"),
            &String::from_str(&env, "Default Academy"),
            &Vec::new(&env),
        );
        for short in ["", "x", "xy"] {
            assert_eq!(
                client.try_attest_milestone(
                    &validator,
                    &1u64,
                    &String::from_str(&env, short),
                    &String::from_str(&env, VALID_CID_V0),
                ),
                Err(Ok(VerificationError::InvalidInput))
            );
        }
    }

    #[test]
    fn test_submit_attested_milestone_rejects_short_descriptions() {
        let env = setup_env();
        let client = deploy(&env, &Address::generate(&env));
        let validator = Address::generate(&env);
        let relayer = Address::generate(&env);
        for short in ["", "x", "xy"] {
            let attestation = MilestoneAttestation {
                validator_wallet: validator.clone(),
                player_id: 1,
                description: String::from_str(&env, short),
                evidence_hash: String::from_str(&env, VALID_CID_V0),
                nonce: 1,
                expires_at: env.ledger().timestamp() + 100,
                contract_id: client.address.clone(),
                network_id: env.ledger().network_id(),
            };
            assert_eq!(
                client.try_submit_attested_milestone(
                    &relayer,
                    &attestation,
                    &BytesN::<64>::from_array(&env, &[0u8; 64]),
                ),
                Err(Ok(VerificationError::InvalidInput))
            );
        }
    }

    use super::*;
    use scoutchain_shared_types::ProgressLevel;
    use soroban_sdk::{
        testutils::{Address as _, Events, Ledger, MockAuth, MockAuthInvoke},
        Env, IntoVal, String, Symbol,
    };

    #[test]
    fn get_limits_returns_protocol_constants() {
        let (_env, client) = setup();
        assert_eq!(
            client.get_limits(),
            VerificationLimits {
                max_validators: MAX_VALIDATORS,
                max_milestones_per_player_val: MAX_MILESTONES_PER_PLAYER_PER_VALIDATOR,
                max_global_milestone_index: MAX_GLOBAL_MILESTONE_INDEX,
                min_credentials_len: MIN_CREDENTIALS_LEN,
                max_credentials_len: MAX_CREDENTIALS_LEN,
                max_description_len: MAX_DESCRIPTION_LEN,
                max_specializations: MAX_SPECIALIZATIONS,
                max_specialization_tag_len: MAX_SPECIALIZATION_TAG_LEN,
                max_pending_votes_per_val: MAX_PENDING_VOTES_PER_VALIDATOR,
                max_dispute_rounds: MAX_DISPUTE_ROUNDS,
                dispute_reopen_cooldown_secs: DISPUTE_REOPEN_COOLDOWN_SECS,
                max_open_disputes_per_player: MAX_OPEN_DISPUTES_PER_PLAYER,
                min_voting_window_secs: MIN_VOTING_WINDOW_SECS,
                max_voting_window_secs: MAX_VOTING_WINDOW_SECS,
                min_jury_window_secs: MIN_JURY_WINDOW_SECS,
                max_jury_window_secs: MAX_JURY_WINDOW_SECS,
                max_attest_future_skew_secs: MAX_ATTESTATION_FUTURE_TOLERANCE_SECS,
            }
        );
    }

    fn setup_env() -> Env {
        let env = Env::default();
        env.mock_all_auths();
        env.ledger().with_mut(|l| {
            l.sequence_number = 1;
        });
        env
    }

    /// Deploy with `admin` passed to the constructor (initialization is atomic
    /// with deployment, #1369).
    fn deploy(env: &Env, admin: &Address) -> VerificationContractClient<'static> {
        let id = env.register(VerificationContract, (admin.clone(),));
        VerificationContractClient::new(env, &id)
    }

    /// `deploy` plus an always-`Active` registration peer, for tests that
    /// commit milestones but are not about registration (#1622 fails closed
    /// when no registration contract is wired).
    fn deploy_active(env: &Env, admin: &Address) -> VerificationContractClient<'static> {
        let client = deploy(env, admin);
        client.set_registration_contract(
            &scoutchain_shared_types::testutils::active_registry_stub(env),
        );
        client
    }

    /// An already-initialized contract with a throwaway admin.
    fn setup() -> (Env, VerificationContractClient<'static>) {
        let env = setup_env();
        let client = deploy(&env, &Address::generate(&env));
        (env, client)
    }

    /// Minimal stub that mimics the registration contract's `get_player`.
    /// Returns a profile whose `wallet` is the one stored at init time,
    /// keyed by `player_id`.
    #[contract]
    struct RegStub;

    #[contracttype]
    enum StubKey {
        Owner,
        PlayerId,
    }

    #[contractimpl]
    impl RegStub {
        /// Wiring handshake (#1610): report the kind of contract this stub stands in for.
        pub fn contract_kind(env: Env) -> soroban_sdk::Symbol {
            soroban_sdk::Symbol::new(&env, "registration")
        }

        pub fn version(env: Env) -> soroban_sdk::String {
            soroban_sdk::String::from_str(&env, "2.0.0")
        }

        pub fn initialize(env: Env, owner: Address) {
            env.storage().persistent().set(&StubKey::Owner, &owner);
        }

        pub fn get_player(env: Env, player_id: u64) -> RegPlayerProfile {
            let wallet: Address = env.storage().persistent().get(&StubKey::Owner).unwrap();
            RegPlayerProfile {
                player_id,
                wallet,
                vitals: RegPlayerVitals {
                    age: 20,
                    position: String::from_str(&env, "ST"),
                    region: String::from_str(&env, "FR"),
                    nationality: String::from_str(&env, "ES"),
                },
                ipfs_hashes: Vec::new(&env),
                level: ProgressLevel::Unverified,
                registered_at: 0,
                updated_at: 0,
            }
        }

        pub fn get_player_id_by_wallet(env: Env, wallet: Address) -> u64 {
            let owner: Address = env.storage().persistent().get(&StubKey::Owner).unwrap();
            if wallet != owner {
                return 0u64;
            }
            env.storage()
                .persistent()
                .get(&StubKey::PlayerId)
                .unwrap_or(1u64)
        }
        pub fn set_player_id(env: Env, player_id: u64) {
            env.storage()
                .persistent()
                .set(&StubKey::PlayerId, &player_id);
        }
        pub fn get_player_status(_env: Env, _player_id: u64) -> RegPlayerStatus {
            RegPlayerStatus::Active
        }
    }

    /// Deploy a `RegStub` and wire it as the registration contract on the
    /// verification client.  `owner` is the wallet address that `RegStub`
    /// will return as the profile owner for every `get_player` lookup.
    fn setup_with_registration(
        env: &Env,
        client: &VerificationContractClient<'static>,
        owner: &Address,
    ) -> Address {
        let reg_id = env.register(RegStub, ());
        let reg_client = RegStubClient::new(env, &reg_id);
        reg_client.initialize(owner);
        client.set_registration_contract(&reg_id);
        reg_id
    }

    // A valid 46-character CIDv0 for use in tests.
    const VALID_CID_V0: &str = "QmPK1s3pNYLi9ERiq3BDxKa4XosgWwFRQUydHUtz4YgpqB";
    // A second, distinct valid CIDv0 — evidence hashes must be globally unique,
    // so tests approving multiple milestones need more than one valid CID.
    const VALID_CID_V0_2: &str = "QmvwxyzABCDEFGHJKLMNPQRSTUVWXYZ123456789abcdef";
    // A third, distinct valid CIDv0.
    const VALID_CID_V0_3: &str = "QmABCDEFGHJKLMNPQRSTUVWXYZ123456789abcdefghijk";
    // A valid CIDv1 (>= 59 chars starting with "bafy").
    const VALID_CID_V1: &str = "bafybeigdyrzt5sfp7udm7hu76uh7y26nf3efuylqabf3oclgtqy55fbzdi";

    /// Build a distinct, charset-valid CIDv1 (lowercase base32 a–z, 2–7) for
    /// `seed`. The fixed 57-char prefix is a known-valid CIDv1 body; the last
    /// two characters base32-encode the seed so every seed maps to a unique
    /// hash (59 + 2 * distinct values), useful for tests that approve many
    /// milestones through the normal path.
    fn valid_cid_v1_for_seed(env: &Env, seed: u64) -> String {
        const ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyz234567";
        let c1 = ALPHABET[((seed / 32) % 32) as usize] as char;
        let c2 = ALPHABET[(seed % 32) as usize] as char;
        let s = format!(
            "bafybeigdyrzt5sfp7udm7hu76uh7y26nf3efuylqabf3oclgtqy55fbz{}{}",
            c1, c2
        );
        String::from_str(env, &s)
    }

    // #1695 — historical unique milestone count, not active count or rounds.
    fn setup_dispute_count_scenario() -> (Env, VerificationContractClient<'static>, Address) {
        let env = setup_env();
        let admin = Address::generate(&env);
        let wallet = Address::generate(&env);
        let client = deploy(&env, &admin);
        setup_with_registration(&env, &client, &wallet);
        let validator = Address::generate(&env);
        client.register_validator(
            &validator,
            &String::from_str(&env, "Coach A License"),
            &String::from_str(&env, "Default Academy"),
            &Vec::new(&env),
        );
        client.approve_milestone(
            &validator,
            &1u64,
            &String::from_str(&env, "Milestone A"),
            &String::from_str(&env, VALID_CID_V0),
            &None,
        );
        client.approve_milestone(
            &validator,
            &1u64,
            &String::from_str(&env, "Milestone B"),
            &String::from_str(&env, VALID_CID_V0_2),
            &None,
        );
        (env, client, wallet)
    }

    #[test]
    fn test_get_player_dispute_count_zero_before_any_disputes() {
        let env = setup_env();
        let client = deploy(&env, &Address::generate(&env));
        assert_eq!(client.get_player_dispute_count(&1u64), 0);
    }

    #[test]
    fn test_get_player_dispute_count_unknown_player_is_zero() {
        let (_env, client, _) = setup_dispute_count_scenario();
        assert_eq!(client.get_player_dispute_count(&9_999u64), 0);
        assert_eq!(client.get_player_dispute_count(&1u64), 0);
    }

    #[test]
    fn test_get_player_dispute_count_two_open_milestones_is_two() {
        let (env, client, wallet) = setup_dispute_count_scenario();
        for i in 1..=2u32 {
            client.dispute_milestone(
                &wallet,
                &1u64,
                &i,
                &String::from_str(&env, "Ownership"),
                &0u32,
            );
        }
        assert_eq!(client.get_player_dispute_count(&1u64), 2);
        assert_eq!(client.get_active_disputes_count(), 2);
        assert_eq!(client.get_player_disputes(&1u64, &0u32, &10u32).len(), 2);
    }

    #[test]
    fn test_get_player_dispute_count_resolve_one_keeps_historical_two() {
        let (env, client, wallet) = setup_dispute_count_scenario();
        for i in 1..=2u32 {
            client.dispute_milestone(
                &wallet,
                &1u64,
                &i,
                &String::from_str(&env, "Ownership"),
                &0u32,
            );
        }
        client.resolve_dispute(&1u64, &1u32, &false);
        assert_eq!(client.get_player_dispute_count(&1u64), 2);
        assert_eq!(client.get_active_disputes_count(), 1);
        assert!(client.get_dispute(&1u64, &1u32).resolved);
    }

    #[test]
    fn test_get_player_dispute_count_reopen_round_does_not_add_milestone() {
        let (env, client, wallet) = setup_dispute_count_scenario();
        client.dispute_milestone(
            &wallet,
            &1u64,
            &1u32,
            &String::from_str(&env, "First"),
            &0u32,
        );
        client.resolve_dispute(&1u64, &1u32, &false);
        let resolved_at = client.get_dispute(&1u64, &1u32).resolved_at;
        env.ledger().with_mut(|l| {
            l.timestamp = resolved_at + DISPUTE_REOPEN_COOLDOWN_SECS + 1;
        });
        client.dispute_milestone(
            &wallet,
            &1u64,
            &1u32,
            &String::from_str(&env, "Again"),
            &0u32,
        );
        assert_eq!(client.get_player_dispute_count(&1u64), 1);
        assert_eq!(client.get_active_disputes_count(), 1);
        assert_eq!(client.get_dispute(&1u64, &1u32).round, 1);
    }

    #[test]
    fn test_admin_transfer_propose_replace_and_accept() {
        let env = setup_env();
        let old_admin = Address::generate(&env);
        let stale_admin = Address::generate(&env);
        let new_admin = Address::generate(&env);
        let client = deploy(&env, &old_admin);

        client.propose_admin(&stale_admin);
        assert_eq!(
            env.events().all(),
            soroban_sdk::vec![&env, {
                let e = crate::events::AdminTransferProposed {
                    old_admin: old_admin.clone(),
                    new_admin: stale_admin.clone(),
                };
                (
                    client.address.clone(),
                    soroban_sdk::events::Event::topics(&e, &env),
                    soroban_sdk::events::Event::data(&e, &env),
                )
            },]
        );

        client.pause_contract();
        client.unpause_contract();

        client.propose_admin(&new_admin);
        env.as_contract(&client.address, || {
            assert_eq!(
                env.storage()
                    .persistent()
                    .get::<DataKey, Address>(&DataKey::Admin),
                Some(old_admin.clone())
            );
            assert_eq!(
                env.storage()
                    .persistent()
                    .get::<DataKey, Address>(&DataKey::PendingAdmin),
                Some(new_admin.clone())
            );
        });

        env.mock_auths(&[MockAuth {
            address: &new_admin,
            invoke: &MockAuthInvoke {
                contract: &client.address,
                fn_name: "accept_admin",
                args: soroban_sdk::vec![&env],
                sub_invokes: &[],
            },
        }]);
        client.accept_admin();
        assert_eq!(
            env.events().all(),
            soroban_sdk::vec![&env, {
                let e = crate::events::AdminTransferred {
                    old_admin: old_admin.clone(),
                    new_admin: new_admin.clone(),
                };
                (
                    client.address.clone(),
                    soroban_sdk::events::Event::topics(&e, &env),
                    soroban_sdk::events::Event::data(&e, &env),
                )
            },]
        );
        env.as_contract(&client.address, || {
            assert_eq!(
                env.storage()
                    .persistent()
                    .get::<DataKey, Address>(&DataKey::Admin),
                Some(new_admin)
            );
            assert!(!env.storage().persistent().has(&DataKey::PendingAdmin));
        });
    }

    #[test]
    #[should_panic]
    fn test_old_admin_loses_access_after_transfer() {
        let env = setup_env();
        let old_admin = Address::generate(&env);
        let new_admin = Address::generate(&env);
        let client = deploy(&env, &old_admin);

        client.propose_admin(&new_admin);
        env.mock_auths(&[MockAuth {
            address: &new_admin,
            invoke: &MockAuthInvoke {
                contract: &client.address,
                fn_name: "accept_admin",
                args: soroban_sdk::vec![&env],
                sub_invokes: &[],
            },
        }]);
        client.accept_admin();

        // Privileged calls now require new_admin's signature. Restricting
        // the mocked auth to old_admin must make the call fail, proving the
        // old admin no longer has effective access.
        env.mock_auths(&[MockAuth {
            address: &old_admin,
            invoke: &MockAuthInvoke {
                contract: &client.address,
                fn_name: "pause_contract",
                args: soroban_sdk::vec![&env],
                sub_invokes: &[],
            },
        }]);
        client.pause_contract();
    }

    #[test]
    #[should_panic]
    fn test_third_party_cannot_accept_admin() {
        let env = setup_env();
        let old_admin = Address::generate(&env);
        let pending_admin = Address::generate(&env);
        let third_party = Address::generate(&env);
        let client = deploy(&env, &old_admin);
        client.propose_admin(&pending_admin);

        env.mock_auths(&[MockAuth {
            address: &third_party,
            invoke: &MockAuthInvoke {
                contract: &client.address,
                fn_name: "accept_admin",
                args: soroban_sdk::vec![&env],
                sub_invokes: &[],
            },
        }]);
        client.accept_admin();
    }

    // #1683/#1684: a jury close-out must preserve the resolved dispute for
    // audit/cooldown reads after its initial short test TTL would have elapsed.
    #[test]
    fn test_jury_closeout_extends_record_ttl_and_updates_indexes() {
        use soroban_sdk::testutils::storage::Persistent as _;
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);
        env.ledger().with_mut(|ledger| {
            ledger.sequence_number = 10;
            ledger.timestamp = 100;
            ledger.min_persistent_entry_ttl = 10;
        });
        let player_id = 42u64;
        let milestone_index = 3u32;
        let round = 0u32;
        let dispute_key = DataKey::MilestoneDispute(player_id, milestone_index, round);
        env.as_contract(&client.address, || {
            let dispute = MilestoneDispute {
                player_id,
                milestone_index,
                round,
                reason: String::from_str(&env, "synthetic dispute"),
                disputed_at: 90,
                resolved: false,
                upheld: false,
                resolved_at: 0,
                impact_score: 100,
                jury_required: true,
                quorum: 1,
                voting_deadline: 1000,
                votes_for: 1,
                votes_against: 0,
                jury_eligibility_cutoff: 90,
                approver_affiliation: String::from_str(&env, "synthetic academy"),
            };
            env.storage().persistent().set(&dispute_key, &dispute);
            env.storage()
                .persistent()
                .set(&DataKey::DisputeRound(player_id, milestone_index), &round);
            env.storage()
                .instance()
                .set(&DataKey::ActiveDisputesCount, &1u32);
            env.storage()
                .persistent()
                .set(&DataKey::PlayerOpenDisputeCount(player_id), &1u32);
            env.storage().persistent().set(
                &DataKey::OpenDisputeIndex,
                &soroban_sdk::vec![&env, (player_id, milestone_index, round)],
            );
        });
        client.tally_dispute(&player_id, &milestone_index);
        assert_eq!(client.get_active_disputes_count(), 0);
        env.as_contract(&client.address, || {
            assert_eq!(
                env.storage()
                    .persistent()
                    .get::<DataKey, u32>(&DataKey::PlayerOpenDisputeCount(player_id)),
                Some(0),
            );
            let index: Vec<(u64, u32, u32)> = env
                .storage()
                .persistent()
                .get(&DataKey::OpenDisputeIndex)
                .unwrap();
            assert!(index.is_empty());
            assert!(env.storage().persistent().get_ttl(&dispute_key) >= 500);
        });
        env.ledger().with_mut(|ledger| ledger.sequence_number += 50);
        env.as_contract(&client.address, || {
            let retained: MilestoneDispute = env
                .storage()
                .persistent()
                .get(&dispute_key)
                .expect("jury-resolved dispute must survive short TTL");
            assert!(retained.resolved);
            assert!(retained.upheld);
            assert_eq!(retained.resolved_at, 100);
        });
    }

    // -------------------------------------------------------------------------
    // Issue #659: Validator milestone pagination tests
    // -------------------------------------------------------------------------

    #[test]
    fn test_get_validator_milestones_page_reconstructs_full_history() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy_active(&env, &admin);

        let validator = Address::generate(&env);
        client.register_validator(
            &validator,
            &String::from_str(&env, "Academy Director"),
            &String::from_str(&env, "Default Academy"),
            &Vec::new(&env),
        );

        // Use distinct players and evidence CIDs so the history exceeds the
        // 50-entry page cap through the normal approval path. Each CID is a
        // distinct, charset-valid CIDv1 (lowercase base32 a–z, 2–7).
        for player_id in 1u64..=51 {
            let evidence = valid_cid_v1_for_seed(&env, player_id);
            client.approve_milestone(
                &validator,
                &player_id,
                &String::from_str(&env, "approved"),
                &evidence,
                &None,
            );
        }

        let full_history = client.get_validator_milestones(&validator);
        assert_eq!(full_history.len(), 51);

        let first_page = client.get_validator_milestones_page(&validator, &0, &50);
        let second_page = client.get_validator_milestones_page(&validator, &50, &50);
        let capped_page = client.get_validator_milestones_page(&validator, &0, &51);
        assert_eq!(first_page.len(), 50);
        assert_eq!(second_page.len(), 1);
        assert_eq!(capped_page.len(), 50);
        assert_eq!(
            client
                .get_validator_milestones_page(&validator, &51, &50)
                .len(),
            0
        );

        let mut reconstructed = Vec::new(&env);
        for page in [first_page, second_page] {
            for i in 0..page.len() {
                reconstructed.push_back(page.get(i).unwrap());
            }
        }
        assert_eq!(reconstructed.len(), full_history.len());
        for i in 0..full_history.len() {
            let expected = full_history.get(i).unwrap();
            let actual = reconstructed.get(i).unwrap();
            assert_eq!(actual.player_id, expected.player_id);
            assert_eq!(actual.milestone_index, expected.milestone_index);
        }
    }

    #[test]
    fn test_get_milestones_by_validator_page_returns_full_records() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy_active(&env, &admin);

        let validator = Address::generate(&env);
        client.register_validator(
            &validator,
            &String::from_str(&env, "Academy Director"),
            &String::from_str(&env, "Default Academy"),
            &Vec::new(&env),
        );

        client.approve_milestone(
            &validator,
            &1u64,
            &String::from_str(&env, "approved"),
            &String::from_str(&env, VALID_CID_V0),
            &None,
        );
        client.approve_milestone(
            &validator,
            &2u64,
            &String::from_str(&env, "second"),
            &String::from_str(&env, VALID_CID_V0_2),
            &None,
        );

        let page = client.get_milestones_by_validator_page(&validator, &0, &5);
        assert_eq!(page.len(), 2);
        assert_eq!(page.get(0).unwrap().player_id, 1u64);
        assert_eq!(
            page.get(0).unwrap().description,
            String::from_str(&env, "approved")
        );
        assert_eq!(page.get(1).unwrap().player_id, 2u64);
        assert_eq!(
            page.get(1).unwrap().evidence_hash,
            String::from_str(&env, VALID_CID_V0_2)
        );
    }

    // -------------------------------------------------------------------------
    // Issue #466: ValidatorPlayers index tests
    // -------------------------------------------------------------------------

    /// ValidatorPlayers(wallet) index is updated on every approve_milestone call.
    /// get_validator_players returns all player IDs for the given validator.
    /// Duplicate player IDs are not added to the index.
    #[test]
    fn test_get_validator_players_index_accuracy() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy_active(&env, &admin);

        let validator = Address::generate(&env);
        client.register_validator(
            &validator,
            &String::from_str(&env, "Senior Coach"),
            &String::from_str(&env, "Default Academy"),
            &Vec::new(&env),
        );

        // Unknown validator returns empty vec
        let unknown = Address::generate(&env);
        assert_eq!(client.get_validator_players(&unknown).len(), 0);

        // Approve milestones for players 1, 2, 3 (evidence hashes must be
        // globally unique).
        client.approve_milestone(
            &validator,
            &1u64,
            &String::from_str(&env, "Milestone m1"),
            &String::from_str(&env, VALID_CID_V0),
            &None,
        );
        client.approve_milestone(
            &validator,
            &2u64,
            &String::from_str(&env, "Milestone m2"),
            &String::from_str(&env, VALID_CID_V0_2),
            &None,
        );
        client.approve_milestone(
            &validator,
            &3u64,
            &String::from_str(&env, "Milestone m3"),
            &String::from_str(&env, VALID_CID_V0_3),
            &None,
        );

        let players = client.get_validator_players(&validator);
        assert_eq!(players.len(), 3);
        assert!(players.contains(1u64));
        assert!(players.contains(2u64));
        assert!(players.contains(3u64));
    }

    /// Approving a second milestone for the same player must NOT add a duplicate
    /// player_id to the ValidatorPlayers index.
    #[test]
    fn test_get_validator_players_no_duplicates() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy_active(&env, &admin);

        let validator = Address::generate(&env);
        client.register_validator(
            &validator,
            &String::from_str(&env, "Senior Coach"),
            &String::from_str(&env, "Default Academy"),
            &Vec::new(&env),
        );

        // Approve two milestones for the same player
        client.approve_milestone(
            &validator,
            &1u64,
            &String::from_str(&env, "Milestone m1"),
            &String::from_str(&env, VALID_CID_V0),
            &None,
        );
        client.approve_milestone(
            &validator,
            &1u64,
            &String::from_str(&env, "Milestone m2"),
            &String::from_str(&env, VALID_CID_V1),
            &None,
        );

        // player 1 must appear exactly once
        let players = client.get_validator_players(&validator);
        assert_eq!(players.len(), 1);
        assert!(players.contains(1u64));
    }

    /// Two validators each approve milestones for different players.
    /// Each validator's index must be independent and accurate.
    #[test]
    fn test_get_validator_players_two_validators_independent() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy_active(&env, &admin);

        let v1 = Address::generate(&env);
        let v2 = Address::generate(&env);
        client.register_validator(
            &v1,
            &String::from_str(&env, "Pro Coach AA"),
            &String::from_str(&env, "Default Academy"),
            &Vec::new(&env),
        );
        client.register_validator(
            &v2,
            &String::from_str(&env, "Pro Coach BB"),
            &String::from_str(&env, "Default Academy"),
            &Vec::new(&env),
        );

        client.approve_milestone(
            &v1,
            &1u64,
            &String::from_str(&env, "Milestone m1"),
            &String::from_str(&env, VALID_CID_V0),
            &None,
        );
        client.approve_milestone(
            &v1,
            &2u64,
            &String::from_str(&env, "Milestone m2"),
            &String::from_str(&env, VALID_CID_V0_2),
            &None,
        );
        client.approve_milestone(
            &v2,
            &3u64,
            &String::from_str(&env, "Milestone m3"),
            &String::from_str(&env, VALID_CID_V0_3),
            &None,
        );

        let v1_players = client.get_validator_players(&v1);
        assert_eq!(v1_players.len(), 2);
        assert!(v1_players.contains(1u64));
        assert!(v1_players.contains(2u64));
        assert!(!v1_players.contains(3u64));

        let v2_players = client.get_validator_players(&v2);
        assert_eq!(v2_players.len(), 1);
        assert!(v2_players.contains(3u64));
    }

    #[test]
    fn test_validator_milestone_count() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy_active(&env, &admin);

        let validator = Address::generate(&env);
        client.register_validator(
            &validator,
            &String::from_str(&env, "UEFA-B-License"),
            &String::from_str(&env, "Default Academy"),
            &Vec::new(&env),
        );

        // Unknown wallet returns 0
        assert_eq!(
            client.get_validator_milestone_count(&Address::generate(&env)),
            0
        );

        let cids = [
            String::from_str(&env, VALID_CID_V0),
            String::from_str(&env, "QmPK1s3pNYLi9ERiq3BDxKa4XosgWwFRQUydHUtz4YgpqC"),
            String::from_str(&env, "QmPK1s3pNYLi9ERiq3BDxKa4XosgWwFRQUydHUtz4YgpqD"),
        ];
        for i in 1u64..=3 {
            client.approve_milestone(
                &validator,
                &i,
                &String::from_str(&env, "milestone"),
                &cids[(i - 1) as usize],
                &None,
            );
        }

        assert_eq!(client.get_validator_milestone_count(&validator), 3);
    }

    #[test]
    fn test_total_milestone_count() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy_active(&env, &admin);

        // Initialized to 0
        assert_eq!(client.get_total_milestone_count(), 0);

        let v1 = Address::generate(&env);
        let v2 = Address::generate(&env);
        client.register_validator(
            &v1,
            &String::from_str(&env, "UEFA-B-CoachA"),
            &String::from_str(&env, "Default Academy"),
            &Vec::new(&env),
        );
        client.register_validator(
            &v2,
            &String::from_str(&env, "UEFA-B-CoachB"),
            &String::from_str(&env, "Default Academy"),
            &Vec::new(&env),
        );

        client.approve_milestone(
            &v1,
            &1u64,
            &String::from_str(&env, "Milestone m1"),
            &String::from_str(&env, VALID_CID_V0),
            &None,
        );
        assert_eq!(client.get_total_milestone_count(), 1);

        let v0_2 = String::from_str(&env, "QmPK1s3pNYLi9ERiq3BDxKa4XosgWwFRQUydHUtz4YgpqC");
        let v0_3 = String::from_str(&env, "QmPK1s3pNYLi9ERiq3BDxKa4XosgWwFRQUydHUtz4YgpqD");
        client.approve_milestone(
            &v1,
            &2u64,
            &String::from_str(&env, "Milestone m2"),
            &v0_2,
            &None,
        );
        client.approve_milestone(
            &v2,
            &3u64,
            &String::from_str(&env, "Milestone m3"),
            &v0_3,
            &None,
        );
        assert_eq!(client.get_total_milestone_count(), 3);

        // per-validator counts still correct
        assert_eq!(client.get_validator_milestone_count(&v1), 2);
        assert_eq!(client.get_validator_milestone_count(&v2), 1);
    }

    /// The constructor initializes atomically with deployment (#1369), so a
    /// freshly deployed contract already reports itself as initialized.
    #[test]
    fn test_health_initialized_after_deploy() {
        let (_env, client) = setup();
        assert!(client.health().initialized);
    }

    #[test]
    fn test_version() {
        let (env, client) = setup();
        assert_eq!(
            client.version(),
            String::from_str(&env, env!("CARGO_PKG_VERSION"))
        );
    }

    #[test]
    fn test_register_and_approve() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy_active(&env, &admin);

        let validator = Address::generate(&env);
        client.register_validator(
            &validator,
            &String::from_str(&env, "UEFA B License"),
            &String::from_str(&env, "Default Academy"),
            &Vec::new(&env),
        );

        assert!(client.is_active_validator(&validator));

        // No progress contract set — approve_milestone still records the milestone
        let idx = client.approve_milestone(
            &validator,
            &1u64,
            &String::from_str(&env, "Scored 5 goals in Local Cup"),
            &String::from_str(&env, VALID_CID_V0),
            &None,
        );
        assert_eq!(idx, 1);
        assert_eq!(client.get_milestone_count(&1u64), 1);

        let milestone = client.get_milestone(&1u64, &1);
        assert_eq!(milestone.ledger_sequence, env.ledger().sequence());
    }

    #[test]
    fn test_multiple_milestones_same_player() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy_active(&env, &admin);

        let validator = Address::generate(&env);
        client.register_validator(
            &validator,
            &String::from_str(&env, "UEFA-B-License"),
            &String::from_str(&env, "Default Academy"),
            &Vec::new(&env),
        );

        let idx1 = client.approve_milestone(
            &validator,
            &1u64,
            &String::from_str(&env, "Identity verified"),
            &String::from_str(&env, VALID_CID_V0),
            &None,
        );
        let idx2 = client.approve_milestone(
            &validator,
            &1u64,
            &String::from_str(&env, "Top speed 32 km/h"),
            &String::from_str(&env, VALID_CID_V1),
            &None,
        );
        assert_eq!(idx1, 1);
        assert_eq!(idx2, 2);
        assert_eq!(client.get_milestone_count(&1u64), 2);
    }

    #[test]
    fn test_get_milestone_returns_correct_data() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy_active(&env, &admin);

        let validator = Address::generate(&env);
        client.register_validator(
            &validator,
            &String::from_str(&env, "UEFA B License"),
            &String::from_str(&env, "Default Academy"),
            &Vec::new(&env),
        );

        let description = String::from_str(&env, "Scored 5 goals in Local Cup");
        let evidence_hash = String::from_str(&env, VALID_CID_V0);
        let player_id: u64 = 42;

        let idx =
            client.approve_milestone(&validator, &player_id, &description, &evidence_hash, &None);

        let milestone = client.get_milestone(&player_id, &idx);
        assert_eq!(milestone.player_id, player_id);
        assert_eq!(milestone.validator, validator);
        assert_eq!(milestone.description, description);
        assert_eq!(milestone.evidence_hash, evidence_hash);
    }

    #[test]
    fn test_revoke_validator() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        let validator = Address::generate(&env);
        client.register_validator(
            &validator,
            &String::from_str(&env, "UEFA-B-License"),
            &String::from_str(&env, "Default Academy"),
            &Vec::new(&env),
        );
        let reason: Option<String> = None;
        client.revoke_validator(&validator, &RevocationSeverity::Routine, &reason);

        assert!(!client.is_active_validator(&validator));
    }

    #[test]
    fn test_register_attestation_key_emits_registration_and_rotation_events() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        let wallet = Address::generate(&env);
        client.register_validator(
            &wallet,
            &String::from_str(&env, "UEFA-B-License"),
            &String::from_str(&env, "Default Academy"),
            &Vec::new(&env),
        );

        let first_key = BytesN::from_array(&env, &[1u8; 32]);
        let second_key = BytesN::from_array(&env, &[2u8; 32]);

        // `env.events().all()` only holds the most recent invocation's events.
        client.register_attestation_key(&wallet, &first_key);
        assert_eq!(
            env.events().all(),
            soroban_sdk::vec![
                &env,
                (
                    client.address.clone(),
                    (
                        Symbol::new(&env, "attestation_key_registered"),
                        wallet.clone(),
                    )
                        .into_val(&env),
                    (first_key.clone(), None::<BytesN<32>>).into_val(&env),
                )
            ]
        );

        client.register_attestation_key(&wallet, &second_key);
        assert_eq!(
            env.events().all(),
            soroban_sdk::vec![
                &env,
                (
                    client.address.clone(),
                    (
                        Symbol::new(&env, "attestation_key_registered"),
                        wallet.clone(),
                    )
                        .into_val(&env),
                    (second_key, Some(first_key)).into_val(&env),
                )
            ]
        );
    }

    #[test]
    fn test_register_attestation_key_rejects_inactive_validator() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        let wallet = Address::generate(&env);
        client.register_validator(
            &wallet,
            &String::from_str(&env, "UEFA-B-License"),
            &String::from_str(&env, "Default Academy"),
            &Vec::new(&env),
        );
        let reason: Option<String> = None;
        client.revoke_validator(&wallet, &RevocationSeverity::Routine, &reason);

        let public_key = BytesN::from_array(&env, &[3u8; 32]);
        let result = client.try_register_attestation_key(&wallet, &public_key);
        assert_eq!(result, Err(Ok(VerificationError::ValidatorInactive)));
    }

    #[test]
    fn test_revoke_validator_with_reason() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        let validator = Address::generate(&env);
        client.register_validator(
            &validator,
            &String::from_str(&env, "UEFA-B-License"),
            &String::from_str(&env, "Default Academy"),
            &Vec::new(&env),
        );
        let reason = Some(String::from_str(&env, "Misconduct and protocol violation"));
        client.revoke_validator(&validator, &RevocationSeverity::Routine, &reason);

        assert!(!client.is_active_validator(&validator));
    }

    #[test]
    #[should_panic(expected = "Error(Contract, #10)")]
    fn test_revoke_validator_reason_too_long() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        let validator = Address::generate(&env);
        client.register_validator(
            &validator,
            &String::from_str(&env, "UEFA-B-License"),
            &String::from_str(&env, "Default Academy"),
            &Vec::new(&env),
        );
        // 129-byte string
        let long_reason = "x".repeat(129);
        let reason = Some(String::from_str(&env, &long_reason));
        client.revoke_validator(&validator, &RevocationSeverity::Routine, &reason);
    }

    #[test]
    #[should_panic]
    fn test_revoked_validator_cannot_approve() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        let validator = Address::generate(&env);
        client.register_validator(
            &validator,
            &String::from_str(&env, "UEFA-B-License"),
            &String::from_str(&env, "Default Academy"),
            &Vec::new(&env),
        );
        let reason: Option<String> = None;
        client.revoke_validator(&validator, &RevocationSeverity::Routine, &reason);

        // Should panic — validator is inactive
        client.approve_milestone(
            &validator,
            &1u64,
            &String::from_str(&env, "Some milestone"),
            &String::from_str(&env, VALID_CID_V0),
            &None,
        );
    }

    #[test]
    #[should_panic]
    fn test_unregistered_validator_cannot_approve() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        let random = Address::generate(&env);
        // Should panic — not in validator registry
        client.approve_milestone(
            &random,
            &1u64,
            &String::from_str(&env, "Some milestone"),
            &String::from_str(&env, VALID_CID_V0),
            &None,
        );
    }

    #[test]
    fn test_two_validators_approve_milestones_for_same_player() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy_active(&env, &admin);

        let validator1 = Address::generate(&env);
        let validator2 = Address::generate(&env);
        client.register_validator(
            &validator1,
            &String::from_str(&env, "UEFA-B-CoachA"),
            &String::from_str(&env, "Default Academy"),
            &Vec::new(&env),
        );
        client.register_validator(
            &validator2,
            &String::from_str(&env, "UEFA-B-CoachB"),
            &String::from_str(&env, "Default Academy"),
            &Vec::new(&env),
        );

        client.approve_milestone(
            &validator1,
            &1u64,
            &String::from_str(&env, "Identity verified"),
            &String::from_str(&env, VALID_CID_V0),
            &None,
        );
        client.approve_milestone(
            &validator2,
            &1u64,
            &String::from_str(&env, "Top speed 32 km/h"),
            &String::from_str(&env, VALID_CID_V1),
            &None,
        );

        assert_eq!(client.get_milestone_count(&1u64), 2);

        let m1 = client.get_milestone(&1u64, &1);
        let m2 = client.get_milestone(&1u64, &2);
        assert_eq!(m1.validator, validator1);
        assert_eq!(m2.validator, validator2);
    }

    #[test]
    #[should_panic(expected = "Error(Contract, #3)")]
    fn test_approve_milestone_blocked_when_paused() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        let validator = Address::generate(&env);
        client.register_validator(
            &validator,
            &String::from_str(&env, "UEFA-B-License"),
            &String::from_str(&env, "Default Academy"),
            &Vec::new(&env),
        );

        client.pause_contract();

        // Should panic — contract is paused
        client.approve_milestone(
            &validator,
            &1u64,
            &String::from_str(&env, "Some milestone"),
            &String::from_str(&env, VALID_CID_V0),
            &None,
        );
    }

    #[test]
    fn test_validator_accessible_after_ledger_advancement() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        let validator = Address::generate(&env);
        client.register_validator(
            &validator,
            &String::from_str(&env, "Coach License"),
            &String::from_str(&env, "Default Academy"),
            &Vec::new(&env),
        );

        // Advance ledger sequence beyond PERSISTENT_TTL_MIN
        env.ledger()
            .set_sequence_number(env.ledger().sequence() + 600);

        // Validator should still be accessible (TTL was bumped on register)
        let v = client.get_validator(&validator);
        assert!(v.active);
    }

    #[test]
    #[should_panic(expected = "Error(Contract, #13)")]
    fn test_approve_milestone_overflow() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy_active(&env, &admin);

        let validator = Address::generate(&env);
        client.register_validator(
            &validator,
            &String::from_str(&env, "UEFA-B-License"),
            &String::from_str(&env, "Default Academy"),
            &Vec::new(&env),
        );

        // Pre-set the counter to u32::MAX so the next increment overflows
        env.as_contract(&client.address, || {
            env.storage()
                .persistent()
                .set(&DataKey::MilestoneCounter(1u64), &u32::MAX);
        });

        // Should return Overflow (#13) instead of panicking with expect()
        client.approve_milestone(
            &validator,
            &1u64,
            &String::from_str(&env, "overflow test"),
            &String::from_str(&env, VALID_CID_V0),
            &None,
        );
    }

    #[test]
    fn test_pause_unpause_events() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        client.pause_contract();
        let events = env.events().all();
        assert_eq!(
            events,
            soroban_sdk::vec![&env, {
                let e = crate::events::ContractPaused {
                    admin: admin.clone(),
                };
                (
                    client.address.clone(),
                    soroban_sdk::events::Event::topics(&e, &env),
                    soroban_sdk::events::Event::data(&e, &env),
                )
            }]
        );

        client.unpause_contract();
        let events = env.events().all();
        assert_eq!(
            events,
            soroban_sdk::vec![&env, {
                let e = crate::events::ContractUnpaused {
                    admin: admin.clone(),
                };
                (
                    client.address.clone(),
                    soroban_sdk::events::Event::topics(&e, &env),
                    soroban_sdk::events::Event::data(&e, &env),
                )
            }]
        );
    }

    #[test]
    #[should_panic]
    fn test_get_validator_not_found() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        let unknown = Address::generate(&env);
        client.get_validator(&unknown);
    }

    #[test]
    fn test_set_progress_contract_second_call_returns_already_configured() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        let addr = scoutchain_shared_types::testutils::peer_stub(&env, "progress");
        client.set_progress_contract(&addr);

        let result = client.try_set_progress_contract(&addr);
        assert_eq!(result, Err(Ok(VerificationError::AlreadyConfigured)));
    }

    #[test]
    fn test_set_progress_contract_emits_event() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        let addr = scoutchain_shared_types::testutils::peer_stub(&env, "progress");
        client.set_progress_contract(&addr);

        // set_progress_contract now emits both the legacy
        // progress_contract_updated event and the new wiring_updated event
        // (issue #1041) on every successful call.
        let events = env.events().all();
        assert_eq!(
            events,
            soroban_sdk::vec![
                &env,
                {
                    let e = crate::events::ProgressContractUpdated {
                        admin: admin.clone(),
                        progress_contract: addr.clone(),
                    };
                    (
                        client.address.clone(),
                        soroban_sdk::events::Event::topics(&e, &env),
                        soroban_sdk::events::Event::data(&e, &env),
                    )
                },
                {
                    let e = crate::events::WiringUpdated {
                        admin: admin.clone(),
                        link: Symbol::new(&env, "progress_contract"),
                        new_address: addr,
                        new_epoch: 1u32,
                    };
                    (
                        client.address.clone(),
                        soroban_sdk::events::Event::topics(&e, &env),
                        soroban_sdk::events::Event::data(&e, &env),
                    )
                }
            ]
        );
    }

    #[test]
    fn test_update_progress_contract_succeeds() {
        // Regression test: verification's legacy first-call-only guard
        // (set_progress_contract → AlreadyConfigured on re-call, see
        // test_set_progress_contract_second_call_returns_already_configured)
        // must remain paired with a still-functional update_progress_contract
        // escape hatch for intentional re-wiring (issue #1041 keeps this path
        // deprecated-but-functional, not removed).
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        let addr1 = scoutchain_shared_types::testutils::peer_stub(&env, "progress");
        let addr2 = scoutchain_shared_types::testutils::peer_stub(&env, "progress");
        client.set_progress_contract(&addr1);
        client.update_progress_contract(&addr2);

        let state = client.get_wiring_state();
        assert_eq!(state.progress_contract.address, Some(addr2));
        assert_eq!(
            state.progress_contract.epoch, 2,
            "update_progress_contract must still bump the epoch, same as any other wiring setter"
        );

        // The legacy guard itself must still be intact: a further
        // set_progress_contract call is still rejected, only
        // update_progress_contract may re-wire past the first call.
        let addr3 = scoutchain_shared_types::testutils::peer_stub(&env, "progress");
        let result = client.try_set_progress_contract(&addr3);
        assert_eq!(result, Err(Ok(VerificationError::AlreadyConfigured)));
    }

    // -------------------------------------------------------------------------
    // Wiring observability (issue #1041)
    // -------------------------------------------------------------------------

    #[test]
    fn test_get_progress_contract_before_and_after_configuration() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        assert_eq!(client.get_progress_contract(), None);

        let progress_addr = scoutchain_shared_types::testutils::peer_stub(&env, "progress");
        client.set_progress_contract(&progress_addr);
        assert_eq!(client.get_progress_contract(), Some(progress_addr));
    }

    #[test]
    fn test_get_wiring_state_initially_unconfigured() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        let state = client.get_wiring_state();
        assert_eq!(state.progress_contract.address, None);
        assert_eq!(state.progress_contract.epoch, 0);
        assert_eq!(state.registration_contract.address, None);
        assert_eq!(state.registration_contract.epoch, 0);
        assert!(!state.is_fully_wired());
    }

    #[test]
    fn test_get_wiring_state_reflects_both_links() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        let progress_addr = scoutchain_shared_types::testutils::peer_stub(&env, "progress");
        let reg_addr = scoutchain_shared_types::testutils::peer_stub(&env, "registration");
        client.set_progress_contract(&progress_addr);
        client.set_registration_contract(&reg_addr);

        let state = client.get_wiring_state();
        assert_eq!(state.progress_contract.address, Some(progress_addr));
        assert_eq!(state.progress_contract.epoch, 1);
        assert_eq!(state.registration_contract.address, Some(reg_addr));
        assert_eq!(state.registration_contract.epoch, 1);
        assert!(state.is_fully_wired());
    }

    #[test]
    fn test_set_registration_contract_second_call_returns_already_configured() {
        // registration_contract carries the same first-call-only legacy
        // guard as progress_contract (both predate issue #1041) — verify it
        // is untouched by the wiring-epoch rollout.
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        let addr = scoutchain_shared_types::testutils::peer_stub(&env, "registration");
        client.set_registration_contract(&addr);

        let result = client.try_set_registration_contract(&addr);
        assert_eq!(result, Err(Ok(VerificationError::AlreadyConfigured)));
    }

    #[test]
    fn test_update_registration_contract_bumps_epoch() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        let addr1 = scoutchain_shared_types::testutils::peer_stub(&env, "registration");
        let addr2 = scoutchain_shared_types::testutils::peer_stub(&env, "registration");
        client.set_registration_contract(&addr1);
        client.update_registration_contract(&addr2);

        let state = client.get_wiring_state();
        assert_eq!(state.registration_contract.address, Some(addr2));
        assert_eq!(state.registration_contract.epoch, 2);
    }

    #[test]
    fn test_set_registration_contract_emits_wiring_updated_event() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        let reg_addr = scoutchain_shared_types::testutils::peer_stub(&env, "registration");
        client.set_registration_contract(&reg_addr);

        assert_eq!(
            env.events().all(),
            soroban_sdk::vec![&env, {
                let e = crate::events::WiringUpdated {
                    admin: admin.clone(),
                    link: Symbol::new(&env, "registration_contract"),
                    new_address: reg_addr,
                    new_epoch: 1u32,
                };
                (
                    client.address.clone(),
                    soroban_sdk::events::Event::topics(&e, &env),
                    soroban_sdk::events::Event::data(&e, &env),
                )
            }]
        );
    }

    // -------------------------------------------------------------------------
    // Credentials length boundary tests (MAX_CREDENTIALS_LEN = 256)
    // -------------------------------------------------------------------------

    #[test]
    fn test_upgrade_preserves_admin() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy_active(&env, &admin);

        let validator = Address::generate(&env);
        client.register_validator(
            &validator,
            &String::from_str(&env, "UEFA-B-License"),
            &String::from_str(&env, "Default Academy"),
            &Vec::new(&env),
        );

        let new_wasm_hash = env
            .deployer()
            .upload_contract_wasm(soroban_sdk::Bytes::new(&env));
        client.upgrade(&new_wasm_hash);

        // Admin persisted — admin-gated call still works
        client.revoke_validator(&validator, &RevocationSeverity::Routine, &None);
        assert!(!client.is_active_validator(&validator));
    }

    #[test]
    #[should_panic(expected = "Error(Contract, #9)")]
    fn test_register_validator_credentials_257_bytes_fails() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        let validator = Address::generate(&env);
        // 257 ASCII bytes — must exceed the 256-byte limit
        let too_long = "a".repeat(257);
        client.register_validator(
            &validator,
            &String::from_str(&env, &too_long),
            &String::from_str(&env, "Default Academy"),
            &Vec::new(&env),
        );
    }

    #[test]
    fn test_register_validator_credentials_256_bytes_succeeds() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        let validator = Address::generate(&env);
        // Exactly 256 ASCII bytes — must be accepted
        let exactly_256 = "a".repeat(256);
        client.register_validator(
            &validator,
            &String::from_str(&env, &exactly_256),
            &String::from_str(&env, "Default Academy"),
            &Vec::new(&env),
        );

        assert!(client.is_active_validator(&validator));
    }

    #[test]
    fn test_initialize_emits_contract_initialized_event() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        let events = env.events().all();
        assert_eq!(
            events,
            soroban_sdk::vec![&env, {
                let e = crate::events::ContractInitialized {
                    admin: admin.clone(),
                };
                (
                    client.address.clone(),
                    soroban_sdk::events::Event::topics(&e, &env),
                    soroban_sdk::events::Event::data(&e, &env),
                )
            }]
        );
    }

    #[test]
    fn test_duplicate_initialize_emits_no_event() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        // Clear events after first initialize
        let _ = env.events().all();

        // Second initialize must fail and emit no event
        let result = client.try_initialize(&admin);
        assert!(result.is_err());
        assert_eq!(env.events().all(), soroban_sdk::vec![&env]);
    }

    #[test]
    fn test_register_validator_cap_boundary() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        // Register exactly MAX_VALIDATORS (100) validators — all must succeed.
        for _ in 0..100 {
            let v = Address::generate(&env);
            client.register_validator(
                &v,
                &String::from_str(&env, "Credentials"),
                &String::from_str(&env, "Default Academy"),
                &Vec::new(&env),
            );
        }

        // The 101st registration must return ValidatorCapReached, not panic.
        let extra = Address::generate(&env);
        let result = client.try_register_validator(
            &extra,
            &String::from_str(&env, "Credentials"),
            &String::from_str(&env, "Default Academy"),
            &Vec::new(&env),
        );
        assert_eq!(result, Err(Ok(VerificationError::ValidatorCapReached)));
    }

    #[test]
    fn test_get_validators_excludes_revoked() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        let v1 = Address::generate(&env);
        let v2 = Address::generate(&env);
        let v3 = Address::generate(&env);

        client.register_validator(
            &v1,
            &String::from_str(&env, "Credentials 1"),
            &String::from_str(&env, "Default Academy"),
            &Vec::new(&env),
        );
        client.register_validator(
            &v2,
            &String::from_str(&env, "Credentials 2"),
            &String::from_str(&env, "Default Academy"),
            &Vec::new(&env),
        );
        client.register_validator(
            &v3,
            &String::from_str(&env, "Credentials 3"),
            &String::from_str(&env, "Default Academy"),
            &Vec::new(&env),
        );

        let reason: Option<String> = None;
        client.revoke_validator(&v2, &RevocationSeverity::Routine, &reason);

        let validators = client.get_validators();
        assert_eq!(validators.len(), 2);
        assert!(validators.contains(&v1));
        assert!(!validators.contains(&v2));
        assert!(validators.contains(&v3));
    }

    #[test]
    fn test_get_active_validator_count() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        assert_eq!(client.get_active_validator_count(), 0);

        let v1 = Address::generate(&env);
        let v2 = Address::generate(&env);
        let v3 = Address::generate(&env);

        client.register_validator(
            &v1,
            &String::from_str(&env, "Credentials 1"),
            &String::from_str(&env, "Default Academy"),
            &Vec::new(&env),
        );
        assert_eq!(client.get_active_validator_count(), 1);

        client.register_validator(
            &v2,
            &String::from_str(&env, "Credentials 2"),
            &String::from_str(&env, "Default Academy"),
            &Vec::new(&env),
        );
        assert_eq!(client.get_active_validator_count(), 2);

        client.register_validator(
            &v3,
            &String::from_str(&env, "Credentials 3"),
            &String::from_str(&env, "Default Academy"),
            &Vec::new(&env),
        );
        assert_eq!(client.get_active_validator_count(), 3);

        let reason: Option<String> = None;
        client.revoke_validator(&v2, &RevocationSeverity::Routine, &reason);
        assert_eq!(client.get_active_validator_count(), 2);

        client.revoke_validator(&v3, &RevocationSeverity::Routine, &reason);
        assert_eq!(client.get_active_validator_count(), 1);

        // Re-revoking at the same severity is rejected (#1393) and leaves the
        // count unchanged.
        assert_eq!(
            client.try_revoke_validator(&v3, &RevocationSeverity::Routine, &reason),
            Err(Ok(VerificationError::ValidatorAlreadyRevoked))
        );
        assert_eq!(client.get_active_validator_count(), 1);
    }

    #[test]
    fn test_active_validator_count_matches_active_validator_statuses() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        let assert_active_count_matches_statuses = || {
            let validators = client.get_validators();
            let mut active_by_status = 0u32;
            for wallet in validators.iter() {
                if client.get_validator_status(&wallet) == types::ValidatorStatus::Active {
                    active_by_status += 1;
                }
            }

            assert_eq!(client.get_active_validator_count(), active_by_status);
        };

        let v1 = Address::generate(&env);
        let v2 = Address::generate(&env);
        let v3 = Address::generate(&env);
        let reason: Option<String> = None;

        assert_active_count_matches_statuses();

        client.register_validator(
            &v1,
            &String::from_str(&env, "Credentials 1"),
            &String::from_str(&env, "Default Academy"),
            &Vec::new(&env),
        );
        assert_active_count_matches_statuses();

        client.register_validator(
            &v2,
            &String::from_str(&env, "Credentials 2"),
            &String::from_str(&env, "Default Academy"),
            &Vec::new(&env),
        );
        assert_active_count_matches_statuses();

        client.register_validator(
            &v3,
            &String::from_str(&env, "Credentials 3"),
            &String::from_str(&env, "Default Academy"),
            &Vec::new(&env),
        );
        assert_active_count_matches_statuses();

        client.revoke_validator(&v2, &RevocationSeverity::Routine, &reason);
        assert_active_count_matches_statuses();

        client.revoke_validator(&v3, &RevocationSeverity::Routine, &reason);
        assert_active_count_matches_statuses();

        client.restore_validator(&v2);
        assert_active_count_matches_statuses();

        client.revoke_validator(&v1, &RevocationSeverity::Routine, &reason);
        assert_active_count_matches_statuses();

        client.restore_validator(&v3);
        assert_active_count_matches_statuses();
    }

    #[test]
    fn test_get_validator_count() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        // Initial state: 0 total validators
        assert_eq!(client.get_validator_count(), 0);
        assert_eq!(client.get_validators().len(), 0);

        let v1 = Address::generate(&env);
        let v2 = Address::generate(&env);
        let v3 = Address::generate(&env);

        // Register 3 validators
        client.register_validator(
            &v1,
            &String::from_str(&env, "Credentials 1"),
            &String::from_str(&env, "Default Academy"),
            &Vec::new(&env),
        );
        assert_eq!(client.get_validator_count(), 1);
        assert_eq!(client.get_validators().len(), 1); // get_validators() returns active only, which matches total

        client.register_validator(
            &v2,
            &String::from_str(&env, "Credentials 2"),
            &String::from_str(&env, "Default Academy"),
            &Vec::new(&env),
        );
        assert_eq!(client.get_validator_count(), 2);
        assert_eq!(client.get_validators().len(), 2);

        client.register_validator(
            &v3,
            &String::from_str(&env, "Credentials 3"),
            &String::from_str(&env, "Default Academy"),
            &Vec::new(&env),
        );
        assert_eq!(client.get_validator_count(), 3);
        assert_eq!(client.get_validators().len(), 3);

        // Revoking frees a registry slot (#1391): the validator count tracks
        // the live registry, so it drops together with the active count.
        let reason: Option<String> = None;
        client.revoke_validator(&v2, &RevocationSeverity::Routine, &reason);
        assert_eq!(client.get_validator_count(), 2);
        assert_eq!(client.get_active_validator_count(), 2);
        assert_eq!(client.get_validators().len(), 2);

        client.revoke_validator(&v3, &RevocationSeverity::Routine, &reason);
        assert_eq!(client.get_validator_count(), 1);
        assert_eq!(client.get_active_validator_count(), 1);
        assert_eq!(client.get_validators().len(), 1);

        // A rejected re-revoke (#1393) changes neither count.
        assert!(client
            .try_revoke_validator(&v3, &RevocationSeverity::Routine, &reason)
            .is_err());
        assert_eq!(client.get_validator_count(), 1);
        assert_eq!(client.get_active_validator_count(), 1);
    }

    // -------------------------------------------------------------------------
    // #224: CID validation boundary tests
    // -------------------------------------------------------------------------

    #[test]
    #[should_panic(expected = "Error(Contract, #9)")]
    fn test_cidv0_too_short_rejected() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);
        let validator = Address::generate(&env);
        client.register_validator(
            &validator,
            &String::from_str(&env, "UEFA-B-License"),
            &String::from_str(&env, "Default Academy"),
            &Vec::new(&env),
        );
        // 45 chars starting with Qm — one short of valid CIDv0
        client.approve_milestone(
            &validator,
            &1u64,
            &String::from_str(&env, "test"),
            &String::from_str(&env, "QmPK1s3pNYLi9ERiq3BDxKa4XosgWwFRQUydHUtz4Ygpq"),
            &None,
        );
    }

    #[test]
    #[should_panic(expected = "Error(Contract, #9)")]
    fn test_cidv0_too_long_rejected() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);
        let validator = Address::generate(&env);
        client.register_validator(
            &validator,
            &String::from_str(&env, "UEFA-B-License"),
            &String::from_str(&env, "Default Academy"),
            &Vec::new(&env),
        );
        // 47 chars starting with Qm — one over valid CIDv0
        client.approve_milestone(
            &validator,
            &1u64,
            &String::from_str(&env, "test"),
            &String::from_str(&env, "QmPK1s3pNYLi9ERiq3BDxKa4XosgWwFRQUydHUtz4YgpqBX"),
            &None,
        );
    }

    #[test]
    #[should_panic(expected = "Error(Contract, #9)")]
    fn test_cidv0_invalid_base58_char_rejected() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);
        let validator = Address::generate(&env);
        client.register_validator(
            &validator,
            &String::from_str(&env, "UEFA-B-License"),
            &String::from_str(&env, "Default Academy"),
            &Vec::new(&env),
        );
        // 46 chars but contains '0' which is invalid in base58btc
        client.approve_milestone(
            &validator,
            &1u64,
            &String::from_str(&env, "test"),
            &String::from_str(&env, "Qm0K1s3pNYLi9ERiq3BDxKa4XosgWwFRQUydHUtz4YgpqB"),
            &None,
        );
    }

    #[test]
    fn test_cidv0_exactly_46_chars_accepted() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy_active(&env, &admin);
        let validator = Address::generate(&env);
        client.register_validator(
            &validator,
            &String::from_str(&env, "UEFA-B-License"),
            &String::from_str(&env, "Default Academy"),
            &Vec::new(&env),
        );
        let idx = client.approve_milestone(
            &validator,
            &1u64,
            &String::from_str(&env, "test"),
            &String::from_str(&env, VALID_CID_V0),
            &None,
        );
        assert_eq!(idx, 1);
    }

    #[test]
    #[should_panic(expected = "Error(Contract, #9)")]
    fn test_cidv1_too_short_rejected() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);
        let validator = Address::generate(&env);
        client.register_validator(
            &validator,
            &String::from_str(&env, "UEFA-B-License"),
            &String::from_str(&env, "Default Academy"),
            &Vec::new(&env),
        );
        // 58 chars starting with bafy — one short of valid CIDv1
        client.approve_milestone(
            &validator,
            &1u64,
            &String::from_str(&env, "test"),
            &String::from_str(
                &env,
                "bafybeigdyrzt5sfp7udm7hu76uh7y26nf3efuylqabf3oclgtqy55fbzd",
            ),
            &None,
        );
    }

    #[test]
    fn test_cidv1_exactly_59_chars_accepted() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy_active(&env, &admin);
        let validator = Address::generate(&env);
        client.register_validator(
            &validator,
            &String::from_str(&env, "UEFA-B-License"),
            &String::from_str(&env, "Default Academy"),
            &Vec::new(&env),
        );
        let idx = client.approve_milestone(
            &validator,
            &1u64,
            &String::from_str(&env, "test"),
            &String::from_str(&env, VALID_CID_V1),
            &None,
        );
        assert_eq!(idx, 1);
    }

    #[test]
    #[should_panic(expected = "Error(Contract, #9)")]
    fn test_no_prefix_rejected() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);
        let validator = Address::generate(&env);
        client.register_validator(
            &validator,
            &String::from_str(&env, "UEFA-B-License"),
            &String::from_str(&env, "Default Academy"),
            &Vec::new(&env),
        );
        client.approve_milestone(
            &validator,
            &1u64,
            &String::from_str(&env, "test"),
            &String::from_str(&env, "zdj7WbTaiJT1fgatdet7Sjxf4PJQgXkGfXPFgq5a2SdxYqYg"),
            &None,
        );
    }

    // -------------------------------------------------------------------------
    // Bug condition exploration test: TTL expiry without bump (Task 1)
    // -------------------------------------------------------------------------

    /// Bug condition exploration test: proves that `get_milestone` does NOT extend
    /// the persistent TTL of `DataKey::Milestone(player_id, index)`.
    ///
    /// Steps:
    ///   1. Initialize contract and register a validator (admin approves a scout as validator)
    ///   2. Call `approve_milestone` to store `DataKey::Milestone(player_id, 1)`
    ///   3. Advance `env.ledger().sequence_number` past the default Soroban persistent TTL
    ///      threshold (100_000 — far above the ~4096 default persistent TTL)
    ///   4. Call `get_milestone(player_id, 1)` and assert it returns the `Milestone` struct
    ///
    /// EXPECTED OUTCOME on UNFIXED code: TEST FAILS — the milestone key has expired,
    /// so `get_milestone` panics or returns `MilestoneNotFound` instead of the `Milestone`.
    /// This failure confirms the bug: reads never extend the TTL.
    #[test]
    fn test_get_milestone_ttl_expires_without_bump() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy_active(&env, &admin);

        let validator = Address::generate(&env);
        client.register_validator(
            &validator,
            &String::from_str(&env, "UEFA-B-License"),
            &String::from_str(&env, "Default Academy"),
            &Vec::new(&env),
        );

        let player_id: u64 = 1u64;
        client.approve_milestone(
            &validator,
            &player_id,
            &String::from_str(&env, "Identity verified"),
            &String::from_str(&env, VALID_CID_V0),
            &None,
        );

        // Advance the ledger sequence far past the default Soroban persistent TTL (~4096).
        // After this point, any persistent key written before the advance (without an
        // explicit extend_ttl) will have expired and become inaccessible.
        env.ledger().with_mut(|l| {
            l.sequence_number = 100_000; // well past the ~4096 default persistent TTL
            l.max_entry_ttl = 100_000;
        });

        // On unfixed code this panics because `DataKey::Milestone(player_id, 1)` has expired.
        // The test asserts a successful return — it WILL FAIL on unfixed code, proving the bug.
        let milestone = client.get_milestone(&player_id, &1u32);
        assert_eq!(milestone.player_id, player_id);
    }

    // -------------------------------------------------------------------------
    // Preservation property tests (Task 2)
    // These tests validate that get_milestone's return value and error semantics
    // are unchanged after the TTL-bump fix.
    // -------------------------------------------------------------------------

    /// Property 2: Preservation — get_milestone return value is unchanged.
    ///
    /// Approves a milestone and asserts that every field returned by `get_milestone`
    /// matches the values supplied to `approve_milestone`.
    ///
    /// **Validates: Requirements 3.1**
    #[test]
    fn test_get_milestone_return_value_preserved() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy_active(&env, &admin);

        let validator = Address::generate(&env);
        client.register_validator(
            &validator,
            &String::from_str(&env, "UEFA-B-License"),
            &String::from_str(&env, "Default Academy"),
            &Vec::new(&env),
        );

        let player_id: u64 = 42u64;
        let description = String::from_str(&env, "Speed test passed 30 km/h");
        let evidence_hash = String::from_str(&env, VALID_CID_V0);

        let ledger_seq_at_approval = env.ledger().sequence();

        let idx =
            client.approve_milestone(&validator, &player_id, &description, &evidence_hash, &None);
        assert_eq!(idx, 1);

        // Retrieve the milestone and verify every field matches what was stored.
        let milestone = client.get_milestone(&player_id, &idx);
        assert_eq!(milestone.player_id, player_id);
        assert_eq!(milestone.validator, validator);
        assert_eq!(milestone.description, description);
        assert_eq!(milestone.evidence_hash, evidence_hash);
        assert_eq!(milestone.ledger_sequence, ledger_seq_at_approval);
    }

    /// Property 2: Preservation — get_milestone returns MilestoneNotFound for non-existent entry.
    ///
    /// Calls `get_milestone` for a `(player_id, index)` pair that was never approved and
    /// asserts it returns `MilestoneNotFound`.
    ///
    /// **Validates: Requirements 3.2**
    #[test]
    fn test_get_milestone_not_found_preserved() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        let result = client.try_get_milestone(&999u64, &1u32);
        assert!(result.is_err());
    }

    /// Property 2: Preservation — get_milestone does not alter counters.
    ///
    /// Approves a milestone, records the counter values, calls `get_milestone`, and
    /// asserts that both `get_milestone_count` and `get_validator_milestone_count`
    /// remain unchanged.
    ///
    /// **Validates: Requirements 3.3**
    #[test]
    fn test_get_milestone_does_not_alter_counters() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy_active(&env, &admin);

        let validator = Address::generate(&env);
        client.register_validator(
            &validator,
            &String::from_str(&env, "UEFA-B-License"),
            &String::from_str(&env, "Default Academy"),
            &Vec::new(&env),
        );

        let player_id: u64 = 7u64;
        client.approve_milestone(
            &validator,
            &player_id,
            &String::from_str(&env, "Goal scored"),
            &String::from_str(&env, VALID_CID_V0),
            &None,
        );

        // Snapshot counters before calling get_milestone.
        let milestone_count_before = client.get_milestone_count(&player_id);
        let validator_count_before = client.get_validator_milestone_count(&validator);

        // Call get_milestone — must not change any counters.
        let _milestone = client.get_milestone(&player_id, &1u32);

        // Assert counters are unchanged.
        assert_eq!(
            client.get_milestone_count(&player_id),
            milestone_count_before
        );
        assert_eq!(
            client.get_validator_milestone_count(&validator),
            validator_count_before
        );
    }

    // -------------------------------------------------------------------------
    // get_active_disputes_count tests (#663)
    // -------------------------------------------------------------------------

    /// Count starts at 0 before any disputes are filed.
    #[test]
    fn test_active_disputes_count_starts_at_zero() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        assert_eq!(client.get_active_disputes_count(), 0);
    }

    /// Count increases by 1 for each new dispute on the same milestone.
    #[test]
    fn test_active_disputes_count_increments_on_dispute() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let player_wallet = Address::generate(&env);
        let client = deploy(&env, &admin);
        let reg_id = setup_with_registration(&env, &client, &player_wallet);

        let validator = Address::generate(&env);
        client.register_validator(
            &validator,
            &String::from_str(&env, "UEFA-B-License"),
            &String::from_str(&env, "Default Academy"),
            &Vec::new(&env),
        );

        client.approve_milestone(
            &validator,
            &1u64,
            &String::from_str(&env, "Milestone m1"),
            &String::from_str(&env, VALID_CID_V0),
            &None,
        );
        client.approve_milestone(
            &validator,
            &2u64,
            &String::from_str(&env, "Milestone m2"),
            &String::from_str(&env, VALID_CID_V0_2),
            &None,
        );

        assert_eq!(client.get_active_disputes_count(), 0);

        RegStubClient::new(&env, &reg_id).set_player_id(&1u64);
        client.dispute_milestone(
            &player_wallet,
            &1u64,
            &1u32,
            &String::from_str(&env, "Wrong attribution"),
            &0u32,
        );
        assert_eq!(client.get_active_disputes_count(), 1);

        RegStubClient::new(&env, &reg_id).set_player_id(&2u64);
        client.dispute_milestone(
            &player_wallet,
            &2u64,
            &1u32,
            &String::from_str(&env, "Also wrong"),
            &0u32,
        );
        assert_eq!(client.get_active_disputes_count(), 2);
    }

    /// Count is not affected by dispute_milestone on the same (player, index) —
    /// the duplicate is rejected before the counter increments.
    #[test]
    fn test_active_disputes_count_not_incremented_on_duplicate_dispute() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let player_wallet = Address::generate(&env);
        let client = deploy(&env, &admin);
        let reg_id = setup_with_registration(&env, &client, &player_wallet);

        let validator = Address::generate(&env);
        client.register_validator(
            &validator,
            &String::from_str(&env, "UEFA-B-License"),
            &String::from_str(&env, "Default Academy"),
            &Vec::new(&env),
        );

        client.approve_milestone(
            &validator,
            &1u64,
            &String::from_str(&env, "Milestone m1"),
            &String::from_str(&env, VALID_CID_V0),
            &None,
        );

        RegStubClient::new(&env, &reg_id).set_player_id(&1u64);
        client.dispute_milestone(
            &player_wallet,
            &1u64,
            &1u32,
            &String::from_str(&env, "First dispute"),
            &0u32,
        );
        assert_eq!(client.get_active_disputes_count(), 1);

        // Second dispute on the same (player, index) should fail
        RegStubClient::new(&env, &reg_id).set_player_id(&1u64);
        let result = client.try_dispute_milestone(
            &player_wallet,
            &1u64,
            &1u32,
            &String::from_str(&env, "Second attempt"),
            &0u32,
        );
        assert!(result.is_err());
        // Count must remain 1
        assert_eq!(client.get_active_disputes_count(), 1);
    }

    #[test]
    fn test_resolve_dispute_marks_resolved_and_decrements_active_count() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let player_wallet = Address::generate(&env);
        let client = deploy(&env, &admin);
        let reg_id = setup_with_registration(&env, &client, &player_wallet);

        let validator = Address::generate(&env);
        client.register_validator(
            &validator,
            &String::from_str(&env, "UEFA-B-License"),
            &String::from_str(&env, "Default Academy"),
            &Vec::new(&env),
        );

        client.approve_milestone(
            &validator,
            &1u64,
            &String::from_str(&env, "Milestone m1"),
            &String::from_str(&env, VALID_CID_V0),
            &None,
        );
        RegStubClient::new(&env, &reg_id).set_player_id(&1u64);
        client.dispute_milestone(
            &player_wallet,
            &1u64,
            &1u32,
            &String::from_str(&env, "Wrong attribution"),
            &0u32,
        );
        assert_eq!(client.get_active_disputes_count(), 1);

        client.resolve_dispute(&1u64, &1u32, &true);

        let dispute = client.get_dispute(&1u64, &1u32);
        assert!(dispute.resolved);
        assert!(dispute.upheld);
        assert_eq!(client.get_active_disputes_count(), 0);
    }

    #[test]
    fn test_resolve_dispute_emits_event() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let player_wallet = Address::generate(&env);
        let client = deploy(&env, &admin);
        let reg_id = setup_with_registration(&env, &client, &player_wallet);

        let validator = Address::generate(&env);
        client.register_validator(
            &validator,
            &String::from_str(&env, "UEFA-B-License"),
            &String::from_str(&env, "Default Academy"),
            &Vec::new(&env),
        );

        client.approve_milestone(
            &validator,
            &2u64,
            &String::from_str(&env, "Milestone m1"),
            &String::from_str(&env, VALID_CID_V0),
            &None,
        );
        RegStubClient::new(&env, &reg_id).set_player_id(&2u64);
        client.dispute_milestone(
            &player_wallet,
            &2u64,
            &1u32,
            &String::from_str(&env, "Wrong attribution"),
            &0u32,
        );

        client.resolve_dispute(&2u64, &1u32, &false);

        let events = env.events().all();
        assert_eq!(
            events,
            soroban_sdk::vec![&env, {
                let e = crate::events::DisputeResolved {
                    admin: admin.clone(),
                    player_id: 2u64,
                    milestone_index: 1u32,
                    upheld: false,
                };
                (
                    client.address.clone(),
                    soroban_sdk::events::Event::topics(&e, &env),
                    soroban_sdk::events::Event::data(&e, &env),
                )
            }]
        );
    }

    #[test]
    fn test_dispute_milestone_emits_event_with_reason() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let player_wallet = Address::generate(&env);
        let client = deploy(&env, &admin);
        let reg_id = setup_with_registration(&env, &client, &player_wallet);

        let validator = Address::generate(&env);
        client.register_validator(
            &validator,
            &String::from_str(&env, "UEFA-B-License"),
            &String::from_str(&env, "Default Academy"),
            &Vec::new(&env),
        );

        client.approve_milestone(
            &validator,
            &2u64,
            &String::from_str(&env, "Milestone m1"),
            &String::from_str(&env, VALID_CID_V0),
            &None,
        );

        let reason = String::from_str(&env, "Wrong attribution");
        RegStubClient::new(&env, &reg_id).set_player_id(&2u64);
        client.dispute_milestone(&player_wallet, &2u64, &1u32, &reason, &0u32);

        let events = env.events().all();
        assert_eq!(
            events,
            soroban_sdk::vec![&env, {
                let e = crate::events::MilestoneDisputed {
                    player_wallet: player_wallet.clone(),
                    player_id: 2u64,
                    milestone_index: 1u32,
                    reason: reason.clone(),
                };
                (
                    client.address.clone(),
                    soroban_sdk::events::Event::topics(&e, &env),
                    soroban_sdk::events::Event::data(&e, &env),
                )
            }]
        );
    }

    #[test]
    fn test_resolve_dispute_missing_returns_milestone_not_found() {
        let _env = setup_env();
        let admin = Address::generate(&_env);
        let client = deploy(&_env, &admin);

        let result = client.try_resolve_dispute(&99u64, &1u32, &false);
        assert_eq!(result, Err(Ok(VerificationError::MilestoneNotFound)));
    }

    #[test]
    fn test_resolve_dispute_already_resolved_returns_error() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let player_wallet = Address::generate(&env);
        let client = deploy(&env, &admin);
        let reg_id = setup_with_registration(&env, &client, &player_wallet);

        let validator = Address::generate(&env);
        client.register_validator(
            &validator,
            &String::from_str(&env, "UEFA-B-License"),
            &String::from_str(&env, "Default Academy"),
            &Vec::new(&env),
        );

        client.approve_milestone(
            &validator,
            &3u64,
            &String::from_str(&env, "Milestone m1"),
            &String::from_str(&env, VALID_CID_V0),
            &None,
        );
        RegStubClient::new(&env, &reg_id).set_player_id(&3u64);
        client.dispute_milestone(
            &player_wallet,
            &3u64,
            &1u32,
            &String::from_str(&env, "Wrong attribution"),
            &0u32,
        );
        client.resolve_dispute(&3u64, &1u32, &true);

        let result = client.try_resolve_dispute(&3u64, &1u32, &false);
        assert_eq!(result, Err(Ok(VerificationError::DisputeAlreadyResolved)));
        assert_eq!(client.get_active_disputes_count(), 0);
    }

    // -------------------------------------------------------------------------
    // Duplicate validator registration tests
    // -------------------------------------------------------------------------

    // -------------------------------------------------------------------------
    // has_dispute convenience query tests
    // -------------------------------------------------------------------------

    /// `has_dispute` returns `false` before `dispute_milestone` is called and
    /// `true` after, mirroring the `is_active_validator` boolean-helper pattern.
    #[test]
    fn test_has_dispute_false_before_and_true_after_dispute() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let player_wallet = Address::generate(&env);
        let client = deploy(&env, &admin);
        let reg_id = setup_with_registration(&env, &client, &player_wallet);

        let validator = Address::generate(&env);
        client.register_validator(
            &validator,
            &String::from_str(&env, "UEFA-B-License"),
            &String::from_str(&env, "Default Academy"),
            &Vec::new(&env),
        );

        let player_id: u64 = 1u64;
        let milestone_index: u32 = 1u32;

        // Approve a milestone so we have something to dispute
        client.approve_milestone(
            &validator,
            &player_id,
            &String::from_str(&env, "Identity verified"),
            &String::from_str(&env, VALID_CID_V0),
            &None,
        );

        // Before dispute: must return false
        assert!(!client.has_dispute(&player_id, &milestone_index));

        // Submit dispute
        RegStubClient::new(&env, &reg_id).set_player_id(&player_id);
        client.dispute_milestone(
            &player_wallet,
            &player_id,
            &milestone_index,
            &String::from_str(&env, "Milestone was not completed"),
            &0u32,
        );

        // After dispute: must return true
        assert!(client.has_dispute(&player_id, &milestone_index));
    }

    /// `has_dispute` returns `false` for a `(player_id, milestone_index)` pair
    /// that was never disputed, even when other pairs have disputes.
    #[test]
    fn test_has_dispute_false_for_undisputed_milestone() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let player_wallet = Address::generate(&env);
        let client = deploy(&env, &admin);
        let reg_id = setup_with_registration(&env, &client, &player_wallet);

        let validator = Address::generate(&env);
        client.register_validator(
            &validator,
            &String::from_str(&env, "UEFA-B-License"),
            &String::from_str(&env, "Default Academy"),
            &Vec::new(&env),
        );

        // Approve two milestones for player 1
        client.approve_milestone(
            &validator,
            &1u64,
            &String::from_str(&env, "Milestone one"),
            &String::from_str(&env, VALID_CID_V0),
            &None,
        );
        client.approve_milestone(
            &validator,
            &1u64,
            &String::from_str(&env, "Milestone two"),
            &String::from_str(&env, VALID_CID_V1),
            &None,
        );

        // Dispute only the first milestone
        RegStubClient::new(&env, &reg_id).set_player_id(&1u64);
        client.dispute_milestone(
            &player_wallet,
            &1u64,
            &1u32,
            &String::from_str(&env, "Disputed"),
            &0u32,
        );

        // The disputed milestone returns true
        assert!(client.has_dispute(&1u64, &1u32));
        // The undisputed milestone returns false
        assert!(!client.has_dispute(&1u64, &2u32));
        // A completely unknown player/index also returns false
        assert!(!client.has_dispute(&999u64, &1u32));
    }

    /// `has_dispute` is a thin boolean wrapper around `get_dispute`: it returns
    /// true exactly when `get_dispute` can load a dispute, and false exactly
    /// when `get_dispute` reports `MilestoneNotFound`.
    #[test]
    fn test_has_dispute_matches_get_dispute_ok_and_milestone_not_found() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let player_wallet = Address::generate(&env);
        let client = deploy(&env, &admin);
        let reg_id = setup_with_registration(&env, &client, &player_wallet);

        let validator = Address::generate(&env);
        client.register_validator(
            &validator,
            &String::from_str(&env, "UEFA-B-License"),
            &String::from_str(&env, "Default Academy"),
            &Vec::new(&env),
        );

        let disputed_player_id = 1u64;
        let disputed_milestone_index = 1u32;
        let undisputed_milestone_index = 2u32;

        client.approve_milestone(
            &validator,
            &disputed_player_id,
            &String::from_str(&env, "Disputed milestone"),
            &String::from_str(&env, VALID_CID_V0),
            &None,
        );
        client.approve_milestone(
            &validator,
            &disputed_player_id,
            &String::from_str(&env, "Never-disputed milestone"),
            &String::from_str(&env, VALID_CID_V1),
            &None,
        );

        RegStubClient::new(&env, &reg_id).set_player_id(&disputed_player_id);
        client.dispute_milestone(
            &player_wallet,
            &disputed_player_id,
            &disputed_milestone_index,
            &String::from_str(&env, "Dispute reason"),
            &0u32,
        );

        let existing_dispute =
            client.try_get_dispute(&disputed_player_id, &disputed_milestone_index);
        assert!(existing_dispute.is_ok());
        assert!(client.has_dispute(&disputed_player_id, &disputed_milestone_index));

        let missing_dispute =
            client.try_get_dispute(&disputed_player_id, &undisputed_milestone_index);
        assert_eq!(
            missing_dispute,
            Err(Ok(VerificationError::MilestoneNotFound))
        );
        assert!(!client.has_dispute(&disputed_player_id, &undisputed_milestone_index));
    }

    // -------------------------------------------------------------------------
    // dispute_milestone wallet-authorization tests (issue #1014)
    // -------------------------------------------------------------------------

    /// An unrelated wallet cannot dispute another player's milestone.
    /// The registration contract stub returns `player_wallet` as the owner
    /// for every player_id, so `attacker_wallet` should be rejected.
    #[test]
    fn test_dispute_milestone_rejects_wrong_wallet() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let player_wallet = Address::generate(&env);
        let attacker_wallet = Address::generate(&env);
        let client = deploy(&env, &admin);
        let _reg_id = setup_with_registration(&env, &client, &player_wallet);

        let validator = Address::generate(&env);
        client.register_validator(
            &validator,
            &String::from_str(&env, "UEFA-B-License"),
            &String::from_str(&env, "Default Academy"),
            &Vec::new(&env),
        );

        let player_id: u64 = 1;
        let milestone_index: u32 = 1;

        // Approve a milestone so there is something to dispute
        client.approve_milestone(
            &validator,
            &player_id,
            &String::from_str(&env, "Goal scored"),
            &String::from_str(&env, VALID_CID_V0),
            &None,
        );

        // Attacker (wrong wallet) tries to dispute — must fail
        let result = client.try_dispute_milestone(
            &attacker_wallet,
            &player_id,
            &milestone_index,
            &String::from_str(&env, "Fabricated reason"),
            &0u32,
        );
        assert_eq!(result, Err(Ok(VerificationError::Unauthorized)));
    }

    /// The actual player (correct wallet) can still dispute their own
    /// milestone — the authorization check must not break the legitimate
    /// happy path.
    #[test]
    fn test_dispute_milestone_accepts_correct_wallet() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let player_wallet = Address::generate(&env);
        let client = deploy(&env, &admin);
        let reg_id = setup_with_registration(&env, &client, &player_wallet);

        let validator = Address::generate(&env);
        client.register_validator(
            &validator,
            &String::from_str(&env, "UEFA-B-License"),
            &String::from_str(&env, "Default Academy"),
            &Vec::new(&env),
        );

        let player_id: u64 = 1;
        let milestone_index: u32 = 1;

        // Approve a milestone so there is something to dispute
        client.approve_milestone(
            &validator,
            &player_id,
            &String::from_str(&env, "Goal scored"),
            &String::from_str(&env, VALID_CID_V0),
            &None,
        );

        // Correct wallet disputes — must succeed
        RegStubClient::new(&env, &reg_id).set_player_id(&player_id);
        let result = client.try_dispute_milestone(
            &player_wallet,
            &player_id,
            &milestone_index,
            &String::from_str(&env, "Legitimate concern"),
            &0u32,
        );
        assert!(result.is_ok());
        assert!(client.has_dispute(&player_id, &milestone_index));
    }

    ///   2. Attempt to register the same wallet again
    ///   3. Assert the second registration returns ValidatorAlreadyRegistered error
    ///   4. Verify the validator record in storage is unchanged
    ///   5. Verify the ValidatorVector length remains 1 (no duplicate added)
    ///
    /// **Validates: Duplicate registration check in register_validator**
    #[test]
    fn test_register_validator_already_registered_wallet_fails() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        let validator = Address::generate(&env);
        let credentials = String::from_str(&env, "UEFA A License");

        // First registration succeeds
        client.register_validator(
            &validator,
            &credentials,
            &String::from_str(&env, "Default Academy"),
            &Vec::new(&env),
        );
        assert!(client.is_active_validator(&validator));

        // Verify validator is in the vector
        let validators = client.get_validators();
        assert_eq!(validators.len(), 1);
        assert_eq!(validators.get(0).unwrap(), validator);

        // Second registration with the same wallet should fail
        let result = client.try_register_validator(
            &validator,
            &String::from_str(&env, "Different credentials"),
            &String::from_str(&env, "Default Academy"),
            &Vec::new(&env),
        );
        assert_eq!(
            result,
            Err(Ok(VerificationError::ValidatorAlreadyRegistered))
        );

        // Verify validator record is unchanged after the second call
        let stored_validator = client.get_validator(&validator);
        assert_eq!(stored_validator.wallet, validator);
        assert_eq!(stored_validator.credentials, credentials);
        assert!(stored_validator.active);

        // Verify ValidatorVector length remains 1 (no duplicate added)
        let validators_after = client.get_validators();
        assert_eq!(validators_after.len(), 1);
    }

    #[test]
    fn test_transfer_validator_succeeds() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy_active(&env, &admin);

        let old_wallet = Address::generate(&env);
        let credentials = String::from_str(&env, "UEFA A License");
        client.register_validator(
            &old_wallet,
            &credentials,
            &String::from_str(&env, "Default Academy"),
            &Vec::new(&env),
        );

        // Record a milestone to verify milestones get migrated
        client.approve_milestone(
            &old_wallet,
            &1u64,
            &String::from_str(&env, "Scored 5 goals"),
            &String::from_str(&env, VALID_CID_V0),
            &None,
        );
        assert_eq!(client.get_validator_milestone_count(&old_wallet), 1);

        let new_wallet = Address::generate(&env);
        client.transfer_validator(&old_wallet, &new_wallet);

        // Verify old wallet is no longer active
        assert!(!client.is_active_validator(&old_wallet));
        assert!(client.try_get_validator(&old_wallet).is_err());

        // Verify new wallet is active and credentials are correct
        assert!(client.is_active_validator(&new_wallet));
        let stored_validator = client.get_validator(&new_wallet);
        assert_eq!(stored_validator.wallet, new_wallet);
        assert_eq!(stored_validator.credentials, credentials);

        // Verify milestone count migrated
        assert_eq!(client.get_validator_milestone_count(&new_wallet), 1);
        assert_eq!(client.get_validator_milestone_count(&old_wallet), 0);

        // Verify ValidatorVector contains new_wallet and not old_wallet
        let validators = client.get_validators();
        assert_eq!(validators.len(), 1);
        assert_eq!(validators.get(0).unwrap(), new_wallet);
    }

    #[test]
    fn test_transfer_validator_same_address() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy_active(&env, &admin);

        let wallet = Address::generate(&env);
        let credentials = String::from_str(&env, "UEFA B License");
        client.register_validator(
            &wallet,
            &credentials,
            &String::from_str(&env, "Default Academy"),
            &Vec::new(&env),
        );

        // Record a milestone to verify milestone count remains intact
        client.approve_milestone(
            &wallet,
            &1u64,
            &String::from_str(&env, "Scored 5 goals"),
            &String::from_str(&env, VALID_CID_V0),
            &None,
        );
        assert_eq!(client.get_validator_milestone_count(&wallet), 1);

        // Call transfer_validator with identical old_wallet and new_wallet
        // This should return Err(Ok(VerificationError::ValidatorAlreadyRegistered))
        let result = client.try_transfer_validator(&wallet, &wallet);
        assert_eq!(
            result,
            Err(Ok(VerificationError::ValidatorAlreadyRegistered))
        );

        // Verify validator is still active and registered
        assert!(client.is_active_validator(&wallet));
        let stored_validator = client.get_validator(&wallet);
        assert_eq!(stored_validator.wallet, wallet);
        assert_eq!(stored_validator.credentials, credentials);

        // Verify milestone count remains intact
        assert_eq!(client.get_validator_milestone_count(&wallet), 1);

        // Verify ValidatorVector length remains 1 and contains wallet
        let validators = client.get_validators();
        assert_eq!(validators.len(), 1);
        assert_eq!(validators.get(0).unwrap(), wallet);
    }

    #[test]
    fn test_validator_reputation_mechanism() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy_active(&env, &admin);

        let wallet_cause = Address::generate(&env);
        let wallet_routine = Address::generate(&env);
        client.register_validator(
            &wallet_cause,
            &String::from_str(&env, "Coach A License"),
            &String::from_str(&env, "Default Academy"),
            &Vec::new(&env),
        );
        client.register_validator(
            &wallet_routine,
            &String::from_str(&env, "Coach B License"),
            &String::from_str(&env, "Default Academy"),
            &Vec::new(&env),
        );

        // Approve milestones
        client.approve_milestone(
            &wallet_cause,
            &1u64,
            &String::from_str(&env, "Milestone M1"),
            &String::from_str(&env, VALID_CID_V0),
            &None,
        );
        client.approve_milestone(
            &wallet_routine,
            &2u64,
            &String::from_str(&env, "Milestone M2"),
            &String::from_str(&env, VALID_CID_V0_2),
            &None,
        );

        // Revoke with cause
        client.revoke_validator(
            &wallet_cause,
            &RevocationSeverity::ForCause,
            &Some(String::from_str(&env, "Misconduct")),
        );
        // Revoke for routine
        client.revoke_validator(
            &wallet_routine,
            &RevocationSeverity::Routine,
            &Some(String::from_str(&env, "Routine")),
        );

        // Check validator status
        assert_eq!(
            client.get_validator_status(&wallet_cause),
            types::ValidatorStatus::RevokedForCause
        );
        assert_eq!(
            client.get_validator_status(&wallet_routine),
            types::ValidatorStatus::Revoked
        );

        // Check milestone with status
        let milestone_cause = client.get_milestone_with_status(&1u64, &1u32);
        assert_eq!(
            milestone_cause.validator_status,
            types::ValidatorStatus::RevokedForCause
        );

        let milestone_routine = client.get_milestone_with_status(&2u64, &1u32);
        assert_eq!(
            milestone_routine.validator_status,
            types::ValidatorStatus::Revoked
        );

        // Restore validator and verify the flag is cleared
        client.restore_validator(&wallet_cause);
        assert_eq!(
            client.get_validator_status(&wallet_cause),
            types::ValidatorStatus::Active
        );
        let milestone_restored = client.get_milestone_with_status(&1u64, &1u32);
        assert_eq!(
            milestone_restored.validator_status,
            types::ValidatorStatus::Active
        );
    }

    #[test]
    fn test_is_milestone_flagged_reads_second_page() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy_active(&env, &admin);

        let validator = Address::generate(&env);
        client.register_validator(
            &validator,
            &String::from_str(&env, "Academy Director"),
            &String::from_str(&env, "Default Academy"),
            &Vec::new(&env),
        );

        for player_id in 1u64..=MILESTONE_FLAG_PAGE_SIZE as u64 + 1 {
            let evidence = valid_cid_v1_for_seed(&env, player_id);
            client.approve_milestone(
                &validator,
                &player_id,
                &String::from_str(&env, "approved"),
                &evidence,
                &None,
            );
        }

        client.revoke_validator(
            &validator,
            &RevocationSeverity::ForCause,
            &Some(String::from_str(&env, "Misconduct")),
        );
        assert!(client.is_milestone_flagged(&1u64, &1u32));
        assert!(!client.is_milestone_flagged(&(MILESTONE_FLAG_PAGE_SIZE as u64 + 1), &1u32));

        client.continue_revocation_cascade(&validator);

        assert!(client.is_milestone_flagged(&1u64, &1u32));
        assert!(client.is_milestone_flagged(&(MILESTONE_FLAG_PAGE_SIZE as u64 + 1), &1u32));
    }

    // -------------------------------------------------------------------------
    // get_validator_statuses batch query tests (#850)
    // -------------------------------------------------------------------------

    /// Batch query returns one entry per input wallet, including NotRegistered
    /// for wallets that have never been registered.  A mixed batch of active,
    /// revoked, and never-registered wallets must all be reflected correctly.
    #[test]
    fn test_get_validator_statuses_mixed_batch() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        let active_wallet = Address::generate(&env);
        let revoked_wallet = Address::generate(&env);
        let unregistered_wallet = Address::generate(&env);

        // Register both wallets as validators.
        client.register_validator(
            &active_wallet,
            &String::from_str(&env, "UEFA-B-License"),
            &String::from_str(&env, "Default Academy"),
            &Vec::new(&env),
        );
        client.register_validator(
            &revoked_wallet,
            &String::from_str(&env, "UEFA-A-License"),
            &String::from_str(&env, "Default Academy"),
            &Vec::new(&env),
        );

        // Revoke one of them with the routine-revocation marker so the
        // status is plain `Revoked` (any reason other than "Routine" would
        // surface as `RevokedForCause`).
        let reason = Some(String::from_str(&env, "Routine"));
        client.revoke_validator(&revoked_wallet, &RevocationSeverity::Routine, &reason);

        // Batch-query all three wallets.
        let wallets = soroban_sdk::vec![
            &env,
            active_wallet.clone(),
            revoked_wallet.clone(),
            unregistered_wallet.clone(),
        ];
        let statuses = client.get_validator_statuses(&wallets);

        assert_eq!(statuses.len(), 3);
        assert_eq!(statuses.get(0).unwrap(), types::ValidatorStatus::Active);
        assert_eq!(statuses.get(1).unwrap(), types::ValidatorStatus::Revoked);
        assert_eq!(
            statuses.get(2).unwrap(),
            types::ValidatorStatus::NotRegistered
        );
    }

    /// More than 20 wallets is rejected with `InvalidInput` (#1721).
    #[test]
    fn test_get_validator_statuses_batch_cap_at_20() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        // Build a Vec of 25 distinct wallets (none registered).
        let mut wallets = soroban_sdk::Vec::new(&env);
        for _ in 0..25 {
            wallets.push_back(Address::generate(&env));
        }

        // More than 20 wallets must be rejected, not truncated (#1721).
        assert_eq!(
            client.try_get_validator_statuses(&wallets),
            Err(Ok(VerificationError::InvalidInput))
        );
    }

    /// An empty input returns an empty result without error.
    #[test]
    fn test_get_validator_statuses_empty_input() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        let wallets: soroban_sdk::Vec<Address> = soroban_sdk::Vec::new(&env);
        let statuses = client.get_validator_statuses(&wallets);
        assert_eq!(statuses.len(), 0);
    }

    // -------------------------------------------------------------------------
    // #860: get_milestones_since — mirrors progress.get_history_since semantics
    // -------------------------------------------------------------------------

    /// Returns only milestones with `approved_at >= since_timestamp`,
    /// matching the established `get_history_since` contract in the progress
    /// contract (issue #860).
    #[test]
    fn test_get_milestones_since_filters_by_approved_at() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy_active(&env, &admin);

        let validator = Address::generate(&env);
        client.register_validator(
            &validator,
            &String::from_str(&env, "UEFA-B-License"),
            &String::from_str(&env, "Default Academy"),
            &Vec::new(&env),
        );

        let player_id: u64 = 1;

        // Milestone 1 at timestamp 100.
        env.ledger().with_mut(|l| l.timestamp = 100);
        client.approve_milestone(
            &validator,
            &player_id,
            &String::from_str(&env, "Scored 3 goals"),
            &String::from_str(&env, VALID_CID_V0),
            &None,
        );

        // Milestone 2 at timestamp 200.
        env.ledger().with_mut(|l| l.timestamp = 200);
        client.approve_milestone(
            &validator,
            &player_id,
            &String::from_str(&env, "Top speed 32 km/h"),
            &String::from_str(&env, VALID_CID_V0_2),
            &None,
        );

        // Milestone 3 at timestamp 300.
        env.ledger().with_mut(|l| l.timestamp = 300);
        client.approve_milestone(
            &validator,
            &player_id,
            &String::from_str(&env, "MVP in tournament"),
            &String::from_str(&env, VALID_CID_V0_3),
            &None,
        );

        // since_timestamp = 200 should return milestones 2 and 3 only.
        let result = client.get_milestones_since(&player_id, &200u64);
        assert_eq!(result.len(), 2);
        assert_eq!(result.get(0).unwrap().approved_at, 200);
        assert_eq!(result.get(1).unwrap().approved_at, 300);

        // since_timestamp = 0 returns all three milestones.
        let all = client.get_milestones_since(&player_id, &0u64);
        assert_eq!(all.len(), 3);

        // since_timestamp = 301 returns none.
        let none = client.get_milestones_since(&player_id, &301u64);
        assert_eq!(none.len(), 0);

        // since_timestamp = 300 returns only the last milestone (boundary is inclusive).
        let boundary = client.get_milestones_since(&player_id, &300u64);
        assert_eq!(boundary.len(), 1);
        assert_eq!(boundary.get(0).unwrap().approved_at, 300);
    }

    /// Player with no milestones returns an empty Vec.
    #[test]
    fn test_get_milestones_since_empty_for_unknown_player() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        let result = client.get_milestones_since(&999u64, &0u64);
        assert_eq!(result.len(), 0);
    }

    // -------------------------------------------------------------------------
    // #865: get_validator_activity_report aggregate query
    // -------------------------------------------------------------------------

    /// The aggregate report's fields exactly match what the four individual
    /// queries return for the same validator.
    #[test]
    fn test_get_validator_activity_report_matches_individual_queries() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy_active(&env, &admin);

        let validator = Address::generate(&env);
        let player_id: u64 = 1;
        let player_id_2: u64 = 2;

        // Register the validator with specializations
        let mut specs = Vec::new(&env);
        specs.push_back(String::from_str(&env, "physical-stats"));
        client.register_validator(
            &validator,
            &String::from_str(&env, "UEFA B License"),
            &String::from_str(&env, "Default Academy"),
            &specs,
        );

        // Approve milestones for two distinct players
        client.approve_milestone(
            &validator,
            &player_id,
            &String::from_str(&env, "Scored 5 goals"),
            &String::from_str(&env, VALID_CID_V0),
            &None,
        );
        client.approve_milestone(
            &validator,
            &player_id_2,
            &String::from_str(&env, "Speed test passed"),
            &String::from_str(&env, VALID_CID_V0_2),
            &None,
        );

        // Get individual query results
        let individual_validator = client.get_validator(&validator);
        let individual_status = client.get_validator_status(&validator);
        let individual_count = client.get_validator_milestone_count(&validator);
        let individual_players = client.get_validator_players(&validator);

        // Get aggregate report
        let report = client.get_validator_activity_report(&validator);

        // Verify the aggregate matches every individual query exactly
        assert_eq!(report.wallet, validator, "wallet mismatch");
        assert_eq!(
            report.credentials, individual_validator.credentials,
            "credentials mismatch"
        );
        assert_eq!(
            report.registered_at, individual_validator.registered_at,
            "registered_at mismatch"
        );
        assert_eq!(
            report.active, individual_validator.active,
            "active mismatch"
        );
        assert_eq!(report.status, individual_status, "status mismatch");
        assert_eq!(
            report.milestone_count, individual_count,
            "milestone_count mismatch"
        );
        assert_eq!(
            report.distinct_player_count,
            individual_players.len(),
            "distinct_player_count mismatch"
        );

        // Sanity-check expected values
        assert_eq!(report.milestone_count, 2);
        assert_eq!(report.distinct_player_count, 2);
        assert_eq!(report.status, types::ValidatorStatus::Active);
    }

    /// Report for an unregistered wallet returns ValidatorNotFound.
    #[test]
    fn test_get_validator_activity_report_unregistered_returns_not_found() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        let unknown = Address::generate(&env);
        let result = client.try_get_validator_activity_report(&unknown);
        assert_eq!(result, Err(Ok(VerificationError::ValidatorNotFound)));
    }

    /// Report for a validator with no milestones has zero counts.
    #[test]
    fn test_get_validator_activity_report_zero_milestones() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        let validator = Address::generate(&env);
        client.register_validator(
            &validator,
            &String::from_str(&env, "KYC Certificate"),
            &String::from_str(&env, "Default Academy"),
            &Vec::new(&env),
        );

        let report = client.get_validator_activity_report(&validator);
        assert_eq!(report.milestone_count, 0);
        assert_eq!(report.distinct_player_count, 0);
        assert_eq!(report.status, types::ValidatorStatus::Active);
    }

    // -------------------------------------------------------------------------
    // Specialization tests
    // -------------------------------------------------------------------------

    #[test]
    fn test_specializations_stored_on_validator() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        let validator = Address::generate(&env);
        let mut specs = Vec::new(&env);
        specs.push_back(String::from_str(&env, "physical-stats"));
        client.register_validator(
            &validator,
            &String::from_str(&env, "Coach License"),
            &String::from_str(&env, "Default Academy"),
            &specs,
        );

        let v = client.get_validator(&validator);
        assert_eq!(v.specializations, specs);
    }

    #[test]
    fn test_min_region_quorum_default_is_zero() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);
        assert_eq!(client.get_min_region_quorum(), 0);
    }

    #[test]
    fn test_set_and_get_min_region_quorum() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);
        client.set_min_region_quorum(&2u32);
        assert_eq!(client.get_min_region_quorum(), 2);
    }

    /// A validator without the requested category cannot approve a tagged
    /// milestone (`SpecializationMismatch`).
    #[test]
    fn test_specialization_mismatch_rejected() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        let validator = Address::generate(&env);
        let mut specs = Vec::new(&env);
        specs.push_back(String::from_str(&env, "physical-stats"));
        client.register_validator(
            &validator,
            &String::from_str(&env, "Coach A License"),
            &String::from_str(&env, "Default Academy"),
            &specs,
        );

        // Tagged with a category the validator does not have.
        let result = client.try_approve_milestone(
            &validator,
            &1u64,
            &String::from_str(&env, "Identity verified"),
            &String::from_str(&env, VALID_CID_V0),
            &Some(String::from_str(&env, "identity-kyc")),
        );
        assert_eq!(result, Err(Ok(VerificationError::SpecializationMismatch)));
    }

    /// A validator with the matching category can approve a tagged milestone.
    #[test]
    fn test_matching_specialization_allows_advance() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy_active(&env, &admin);

        let validator = Address::generate(&env);
        let mut specs = Vec::new(&env);
        specs.push_back(String::from_str(&env, "physical-stats"));
        client.register_validator(
            &validator,
            &String::from_str(&env, "Coach A License"),
            &String::from_str(&env, "Default Academy"),
            &specs,
        );

        let idx = client.approve_milestone(
            &validator,
            &1u64,
            &String::from_str(&env, "Identity verified"),
            &String::from_str(&env, VALID_CID_V0),
            &Some(String::from_str(&env, "physical-stats")),
        );
        assert_eq!(idx, 1);
    }

    /// When no milestone category is supplied, the specialization check is
    /// skipped entirely — a general-purpose validator can approve.
    #[test]
    fn test_no_category_skips_specialization_check() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy_active(&env, &admin);

        let validator = Address::generate(&env);
        client.register_validator(
            &validator,
            &String::from_str(&env, "Coach A License"),
            &String::from_str(&env, "Default Academy"),
            &Vec::new(&env),
        );

        // No category → no specialization check.
        let idx = client.approve_milestone(
            &validator,
            &1u64,
            &String::from_str(&env, "Identity"),
            &String::from_str(&env, VALID_CID_V0),
            &None,
        );
        assert_eq!(idx, 1);
    }

    // -------------------------------------------------------------------------
    // dispute_milestone: DisputeAlreadyExists test (#1452)
    // -------------------------------------------------------------------------

    /// Filing a second dispute on the same (player_id, milestone_index) must
    /// return `DisputeAlreadyExists` (code 32), not the generic `InvalidInput`.
    #[test]
    fn test_duplicate_dispute_returns_dispute_already_open() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let player_wallet = Address::generate(&env);
        let client = deploy(&env, &admin);
        let reg_id = setup_with_registration(&env, &client, &player_wallet);

        let validator = Address::generate(&env);
        client.register_validator(
            &validator,
            &String::from_str(&env, "UEFA-B-License"),
            &String::from_str(&env, "Default Academy"),
            &Vec::new(&env),
        );

        client.approve_milestone(
            &validator,
            &1u64,
            &String::from_str(&env, "First milestone"),
            &String::from_str(&env, VALID_CID_V0),
            &None,
        );

        // First dispute — should succeed.
        RegStubClient::new(&env, &reg_id).set_player_id(&1u64);
        client.dispute_milestone(
            &player_wallet,
            &1u64,
            &1u32,
            &String::from_str(&env, "I dispute this"),
            &0u32,
        );

        // Second dispute on the same (player_id=1, milestone_index=1) must
        // return the distinct DisputeAlreadyExists error, not InvalidInput.
        RegStubClient::new(&env, &reg_id).set_player_id(&1u64);
        let result = client.try_dispute_milestone(
            &player_wallet,
            &1u64,
            &1u32,
            &String::from_str(&env, "Trying again"),
            &0u32,
        );
        assert_eq!(
            result,
            Err(Ok(VerificationError::DisputeAlreadyOpen)),
            "refiling while the current round is open must return DisputeAlreadyOpen (#1396)"
        );
    }

    #[test]
    fn test_transfer_admin_success() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        let new_admin = Address::generate(&env);
        // Should not panic — current admin auth is satisfied
        client.transfer_admin(&new_admin);
    }

    #[test]
    #[should_panic]
    fn test_old_admin_loses_access_after_transfer_admin() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        let new_admin = Address::generate(&env);
        client.transfer_admin(&new_admin);

        // Clear all mocks so no auth is satisfied, then try an admin action —
        // the stored admin is now new_admin, so old admin's auth is rejected.
        env.mock_auths(&[]);
        client.pause_contract(); // should panic
    }

    #[test]
    #[should_panic]
    fn test_transfer_admin_unauthorized() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        let attacker = Address::generate(&env);
        // Drop mock_all_auths — only authorize attacker, not the real admin
        env.mock_auths(&[]);
        // Should panic — admin auth is not satisfied
        client.transfer_admin(&attacker);
    }

    // -------------------------------------------------------------------------
    // Issue #1454: Ring-buffer write head overflow tests
    // -------------------------------------------------------------------------

    fn register_test_validator(env: &Env, client: &VerificationContractClient<'static>) -> Address {
        let validator = Address::generate(env);
        client.register_validator(
            &validator,
            &String::from_str(env, "Coach License"),
            &String::from_str(env, "Default Academy"),
            &Vec::new(env),
        );
        validator
    }

    fn read_write_head(env: &Env, client: &VerificationContractClient<'static>) -> u32 {
        env.as_contract(&client.address, || {
            env.storage()
                .instance()
                .get::<DataKey, u32>(&DataKey::GlobalMilestoneWriteHead)
                .unwrap_or(0)
        })
    }

    /// Approvals keep working across the point where the ring buffer first
    /// fills, and the head then stays bounded instead of counting up.
    #[test]
    fn test_ring_buffer_write_head_wraps_at_boundary() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy_active(&env, &admin);
        let validator = register_test_validator(&env, &client);

        // Seed the head just below the cap so the next write fills the ring.
        env.as_contract(&client.address, || {
            env.storage().instance().set(
                &DataKey::GlobalMilestoneWriteHead,
                &(MAX_GLOBAL_MILESTONE_INDEX - 1),
            );
        });

        let idx1 = client.approve_milestone(
            &validator,
            &1u64,
            &String::from_str(&env, "milestone before wrap"),
            &String::from_str(&env, VALID_CID_V0),
            &None,
        );
        assert_eq!(idx1, 1);
        assert_eq!(read_write_head(&env, &client), MAX_GLOBAL_MILESTONE_INDEX);

        let idx2 = client.approve_milestone(
            &validator,
            &2u64,
            &String::from_str(&env, "milestone after wrap"),
            &String::from_str(&env, VALID_CID_V1),
            &None,
        );
        assert_eq!(idx2, 1);
        assert_eq!(
            read_write_head(&env, &client),
            MAX_GLOBAL_MILESTONE_INDEX + 1
        );

        assert_eq!(client.get_milestone_count(&1u64), 1);
        assert_eq!(client.get_milestone_count(&2u64), 1);
    }

    /// A head at the top of its bounded range rolls back to `CAP` instead of
    /// growing; the slot sequence is unchanged.
    #[test]
    fn test_ring_buffer_write_head_never_exceeds_twice_cap() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy_active(&env, &admin);
        let validator = register_test_validator(&env, &client);

        env.as_contract(&client.address, || {
            env.storage().instance().set(
                &DataKey::GlobalMilestoneWriteHead,
                &(2 * MAX_GLOBAL_MILESTONE_INDEX - 1),
            );
        });
        client.approve_milestone(
            &validator,
            &1u64,
            &String::from_str(&env, "Milestone m1"),
            &String::from_str(&env, VALID_CID_V0),
            &None,
        );
        assert_eq!(read_write_head(&env, &client), MAX_GLOBAL_MILESTONE_INDEX);

        // The entry landed in the last slot, which is the newest page entry.
        let page = client.get_global_milestone_index(&(MAX_GLOBAL_MILESTONE_INDEX - 1), &1u32);
        assert_eq!(page.entries.get(0).unwrap().player_id, 1u64);
    }

    /// The global index reads back in insertion order.
    #[test]
    fn test_global_index_reads_in_insertion_order() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy_active(&env, &admin);
        let validator = register_test_validator(&env, &client);

        client.approve_milestone(
            &validator,
            &10u64,
            &String::from_str(&env, "Milestone m1"),
            &String::from_str(&env, VALID_CID_V0),
            &None,
        );
        client.approve_milestone(
            &validator,
            &11u64,
            &String::from_str(&env, "Milestone m2"),
            &String::from_str(&env, VALID_CID_V1),
            &None,
        );

        let page = client.get_global_milestone_index(&0u32, &10u32);
        assert_eq!(page.total, 2);
        assert_eq!(page.entries.get(0).unwrap().player_id, 10u64);
        assert_eq!(page.entries.get(1).unwrap().player_id, 11u64);
    }

    /// The u64 total tracks the u32 total, and falls back to the legacy u32
    /// value on contracts that predate the u64 key.
    #[test]
    fn test_total_milestone_count_u64() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy_active(&env, &admin);
        let validator = register_test_validator(&env, &client);

        env.as_contract(&client.address, || {
            env.storage()
                .instance()
                .set(&DataKey::TotalMilestoneCount, &7u32);
        });
        assert_eq!(client.get_total_milestone_count_u64(), 7u64);

        client.approve_milestone(
            &validator,
            &1u64,
            &String::from_str(&env, "Milestone m1"),
            &String::from_str(&env, VALID_CID_V0),
            &None,
        );
        assert_eq!(client.get_total_milestone_count_u64(), 8u64);
        assert_eq!(client.get_total_milestone_count(), 8u32);
    }

    // -------------------------------------------------------------------------
    // Issue #1453: Config setter events tests
    // -------------------------------------------------------------------------

    /// Data payload of the last event whose first topic is `name`, if any.
    fn last_event_data(env: &Env, name: &str) -> Option<Val> {
        use soroban_sdk::xdr::{ContractEventBody, ScSymbol, ScVal};
        let wanted = ScVal::Symbol(ScSymbol(name.try_into().unwrap()));
        env.events()
            .all()
            .events()
            .iter()
            .rev()
            .find_map(|e| match &e.body {
                ContractEventBody::V0(v0) if v0.topics.first() == Some(&wanted) => Some(
                    <Val as soroban_sdk::TryFromVal<Env, ScVal>>::try_from_val(env, &v0.data)
                        .unwrap(),
                ),
                _ => None,
            })
    }

    // -------------------------------------------------------------------------
    // Erasure: purge_player_data guard semantics and cursor safety (#1823, #1825)
    // -------------------------------------------------------------------------

    #[test]
    fn purge_player_data_succeeds_while_paused() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);
        client.set_registration_contract(
            &scoutchain_shared_types::testutils::active_registry_stub(&env),
        );
        client.pause_contract();
        // Erasure is a compliance operation and must remain available while
        // the contract is paused.
        assert_eq!(client.purge_player_data(&1u64, &0u32), (0u32, false));
    }

    #[test]
    fn purge_player_data_rejects_out_of_range_cursor() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);
        client.set_registration_contract(
            &scoutchain_shared_types::testutils::active_registry_stub(&env),
        );
        assert_eq!(
            client.try_purge_player_data(&1u64, &u32::MAX),
            Err(Ok(VerificationError::InvalidPurgeCursor))
        );
    }

    #[test]
    fn test_set_diversity_config_emits_old_and_new() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        client.set_diversity_config(&2u32, &1u32);
        let data = last_event_data(&env, "diversity_config_updated").unwrap();
        let (old, new): (Option<DiversityConfig>, DiversityConfig) = data.into_val(&env);
        assert_eq!(old, None);
        assert_eq!(new.required_distinct_affiliations, 2);

        client.set_diversity_config(&3u32, &4u32);
        let data = last_event_data(&env, "diversity_config_updated").unwrap();
        let (old, new): (Option<DiversityConfig>, DiversityConfig) = data.into_val(&env);
        assert_eq!(old.unwrap().required_distinct_affiliations, 2);
        assert_eq!(new.starting_milestone_index, 4);
    }

    #[test]
    fn test_set_min_region_quorum_emits_event() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        client.set_min_region_quorum(&2u32);
        let data = last_event_data(&env, "min_region_quorum_updated").unwrap();
        let (old, new): (u32, u32) = data.into_val(&env);
        assert_eq!((old, new), (0, 2));
    }

    #[test]
    fn test_set_milestone_threshold_emits_event() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);
        register_test_validator(&env, &client);
        register_test_validator(&env, &client);

        client.set_milestone_threshold(&2u32);
        let data = last_event_data(&env, "milestone_threshold_updated").unwrap();
        let (old, new): (u32, u32) = data.into_val(&env);
        assert_eq!((old, new), (1, 2));
    }

    #[test]
    fn test_set_voting_window_secs_emits_event() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        let old_window = client.get_voting_window_secs();
        client.set_voting_window_secs(&86_400u64);
        let data = last_event_data(&env, "voting_window_secs_updated").unwrap();
        let (old, new): (u64, u64) = data.into_val(&env);
        assert_eq!((old, new), (old_window, 86_400));
    }

    #[test]
    fn test_set_reg_cooldown_emits_event() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        let old_cooldown = client.get_reg_cooldown();
        client.set_reg_cooldown(&0u64);
        let data = last_event_data(&env, "reg_cooldown_updated").unwrap();
        let (old, new): (u64, u64) = data.into_val(&env);
        assert_eq!((old, new), (old_cooldown, 0));
    }

    #[test]
    fn test_set_jury_config_emits_event() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);
        for _ in 0..3 {
            register_test_validator(&env, &client);
        }

        client.set_jury_config(&50u32, &3u32, &(3 * 24 * 60 * 60u64));
        assert!(last_event_data(&env, "jury_config_updated").is_some());
    }

    // -------------------------------------------------------------------------
    // #1696: severity-aware validator revocation history regression coverage
    // -------------------------------------------------------------------------
    #[test]
    fn revocation_history_never_revoked_wallet_is_empty() {
        let (_env, client) = setup();
        // This is a public, read-only getter and accepts unknown wallets.
        let wallet = Address::generate(&_env);
        assert_eq!(client.get_revocation_history(&wallet).len(), 0);
        assert!(client.get_revocation_record(&wallet).is_none());
    }

    #[test]
    fn revocation_history_routine_only_has_current_record_not_history() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let wallet = Address::generate(&env);
        let client = deploy(&env, &admin);
        client.register_validator(
            &wallet,
            &String::from_str(&env, "UEFA B Licence"),
            &String::from_str(&env, "Example Academy"),
            &Vec::new(&env),
        );
        client.revoke_validator(
            &wallet,
            &RevocationSeverity::Routine,
            &Some(String::from_str(&env, "Routine review")),
        );
        assert_eq!(client.get_revocation_history(&wallet).len(), 0);
        let record = client.get_revocation_record(&wallet).unwrap();
        assert_eq!(record.severity, RevocationSeverity::Routine);
        assert_eq!(record.reason, String::from_str(&env, "Routine review"));
        assert_eq!(record.admin, admin);
    }

    #[test]
    fn revocation_history_escalation_preserves_original_routine_timestamp() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let wallet = Address::generate(&env);
        let client = deploy(&env, &admin);
        client.register_validator(
            &wallet,
            &String::from_str(&env, "UEFA B Licence"),
            &String::from_str(&env, "Example Academy"),
            &Vec::new(&env),
        );
        env.ledger().with_mut(|l| l.timestamp = 1_000);
        client.revoke_validator(
            &wallet,
            &RevocationSeverity::Routine,
            &Some(String::from_str(&env, "Initial routine reason")),
        );
        let original = client.get_revocation_record(&wallet).unwrap();
        env.ledger().with_mut(|l| l.timestamp = 2_000);
        client.revoke_validator(
            &wallet,
            &RevocationSeverity::ForCause,
            &Some(String::from_str(&env, "Escalated cause")),
        );
        let history = client.get_revocation_history(&wallet);
        assert_eq!(history.len(), 1);
        assert_eq!(history.get(0).unwrap(), original);
        let current = client.get_revocation_record(&wallet).unwrap();
        assert_eq!(current.severity, RevocationSeverity::ForCause);
        assert_eq!(current.reason, String::from_str(&env, "Escalated cause"));
        // Escalation keeps the original routine revocation time.
        assert_eq!(current.revoked_at, 1_000);
    }

    #[test]
    fn revocation_history_for_cause_downgrade_is_rejected_without_mutation() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let wallet = Address::generate(&env);
        let client = deploy(&env, &admin);
        client.register_validator(
            &wallet,
            &String::from_str(&env, "UEFA B Licence"),
            &String::from_str(&env, "Example Academy"),
            &Vec::new(&env),
        );
        client.revoke_validator(
            &wallet,
            &RevocationSeverity::ForCause,
            &Some(String::from_str(&env, "Cause")),
        );
        let before = client.get_revocation_record(&wallet);
        let history_before = client.get_revocation_history(&wallet);
        assert_eq!(
            client.try_revoke_validator(&wallet, &RevocationSeverity::Routine, &None),
            Err(Ok(VerificationError::ValidatorAlreadyRevoked))
        );
        assert_eq!(client.get_revocation_history(&wallet), history_before);
        assert_eq!(client.get_revocation_record(&wallet), before);
    }

    // -------------------------------------------------------------------------
    // #1693: administrator-only persistent record restoration and TTL
    // -------------------------------------------------------------------------
    #[test]
    fn restore_milestone_existing_record_emits_event_and_preserves_data() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let validator = Address::generate(&env);
        let client = deploy_active(&env, &admin);
        client.register_validator(
            &validator,
            &String::from_str(&env, "UEFA B Licence"),
            &String::from_str(&env, "Example Academy"),
            &Vec::new(&env),
        );
        client.approve_milestone(
            &validator,
            &7u64,
            &String::from_str(&env, "Training"),
            &String::from_str(&env, VALID_CID_V0),
            &None,
        );
        let original = client.get_milestone(&7, &1);
        client.restore_milestone_record(&7, &1);
        assert_eq!(
            env.events().all().filter_by_contract(&client.address),
            soroban_sdk::vec![&env, {
                let e = crate::events::MilestoneRecordRestored {
                    admin,
                    player_id: 7u64,
                    index: 1u32,
                };
                (
                    client.address.clone(),
                    soroban_sdk::events::Event::topics(&e, &env),
                    soroban_sdk::events::Event::data(&e, &env),
                )
            }]
        );
        assert_eq!(client.get_milestone(&7, &1), original);
    }

    #[test]
    fn restore_milestone_missing_returns_evicted_error() {
        let env = setup_env();
        let client = deploy(&env, &Address::generate(&env));
        assert_eq!(
            client.try_restore_milestone_record(&999, &1),
            Err(Ok(VerificationError::MilestoneRecordEvicted))
        );
    }

    #[test]
    fn restore_validator_existing_record_emits_event_and_preserves_data() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let wallet = Address::generate(&env);
        let client = deploy(&env, &admin);
        client.register_validator(
            &wallet,
            &String::from_str(&env, "UEFA B Licence"),
            &String::from_str(&env, "Example Academy"),
            &Vec::new(&env),
        );
        let original = client.get_validator(&wallet);
        client.restore_validator_record(&wallet);
        assert_eq!(
            env.events().all().filter_by_contract(&client.address),
            soroban_sdk::vec![&env, {
                let e = crate::events::ValidatorRecordRestored {
                    admin,
                    wallet: wallet.clone(),
                };
                (
                    client.address.clone(),
                    soroban_sdk::events::Event::topics(&e, &env),
                    soroban_sdk::events::Event::data(&e, &env),
                )
            },]
        );
        let restored = client.get_validator(&wallet);
        assert_eq!(restored.wallet, original.wallet);
        assert_eq!(restored.credentials, original.credentials);
        assert_eq!(restored.active, original.active);
    }

    #[test]
    fn restore_validator_missing_returns_evicted_error() {
        let env = setup_env();
        let client = deploy(&env, &Address::generate(&env));
        assert_eq!(
            client.try_restore_validator_record(&Address::generate(&env)),
            Err(Ok(VerificationError::ValidatorRecordEvicted))
        );
    }

    #[test]
    #[should_panic]
    fn restore_milestone_requires_admin_authorization() {
        let env = setup_env();
        let client = deploy(&env, &Address::generate(&env));
        let validator = Address::generate(&env);
        client.register_validator(
            &validator,
            &String::from_str(&env, "UEFA B Licence"),
            &String::from_str(&env, "Example Academy"),
            &Vec::new(&env),
        );
        client.approve_milestone(
            &validator,
            &1,
            &String::from_str(&env, "Training"),
            &String::from_str(&env, VALID_CID_V0),
            &None,
        );
        env.mock_auths(&[]);
        client.restore_milestone_record(&1, &1);
    }

    #[test]
    #[should_panic]
    fn restore_validator_requires_admin_authorization() {
        let env = setup_env();
        let client = deploy(&env, &Address::generate(&env));
        let wallet = Address::generate(&env);
        client.register_validator(
            &wallet,
            &String::from_str(&env, "UEFA B Licence"),
            &String::from_str(&env, "Example Academy"),
            &Vec::new(&env),
        );
        env.mock_auths(&[]);
        client.restore_validator_record(&wallet);
    }

    #[test]
    fn restore_milestone_renews_remaining_ledger_ttl() {
        use soroban_sdk::testutils::storage::Persistent as _;
        let env = setup_env();
        let admin = Address::generate(&env);
        let validator = Address::generate(&env);
        let client = deploy_active(&env, &admin);
        client.register_validator(
            &validator,
            &String::from_str(&env, "UEFA B Licence"),
            &String::from_str(&env, "Example Academy"),
            &Vec::new(&env),
        );
        client.approve_milestone(
            &validator,
            &7,
            &String::from_str(&env, "Training"),
            &String::from_str(&env, VALID_CID_V0),
            &None,
        );
        // Keep the contract instance executable near the record's TTL threshold.
        env.as_contract(&client.address, || {
            env.storage().instance().extend_ttl(0, PERSISTENT_TTL_MAX);
        });
        // Move to 100 ledgers before the record's TTL runs out, inside the
        // PERSISTENT_TTL_MIN (500) threshold where restoration must extend it.
        let ttl = env.as_contract(&client.address, || {
            env.storage()
                .persistent()
                .get_ttl(&DataKey::Milestone(7, 1))
        });
        env.ledger().with_mut(|l| l.sequence_number += ttl - 100);
        let before = env.as_contract(&client.address, || {
            env.storage()
                .persistent()
                .get_ttl(&DataKey::Milestone(7, 1))
        });
        client.restore_milestone_record(&7, &1);
        let after = env.as_contract(&client.address, || {
            env.storage()
                .persistent()
                .get_ttl(&DataKey::Milestone(7, 1))
        });
        assert!(
            after > before,
            "restoration must extend ledger TTL (before={before}, after={after})"
        );
    }

    #[test]
    fn restore_validator_renews_remaining_ledger_ttl() {
        use soroban_sdk::testutils::storage::Persistent as _;
        let env = setup_env();
        let admin = Address::generate(&env);
        let wallet = Address::generate(&env);
        let client = deploy(&env, &admin);
        client.register_validator(
            &wallet,
            &String::from_str(&env, "UEFA B Licence"),
            &String::from_str(&env, "Example Academy"),
            &Vec::new(&env),
        );
        // Keep the contract instance executable near the record's TTL threshold.
        env.as_contract(&client.address, || {
            env.storage().instance().extend_ttl(0, PERSISTENT_TTL_MAX);
        });
        // Move to 100 ledgers before the record's TTL runs out, inside the
        // PERSISTENT_TTL_MIN (500) threshold where restoration must extend it.
        let ttl = env.as_contract(&client.address, || {
            env.storage()
                .persistent()
                .get_ttl(&DataKey::Validator(wallet.clone()))
        });
        env.ledger().with_mut(|l| l.sequence_number += ttl - 100);
        let before = env.as_contract(&client.address, || {
            env.storage()
                .persistent()
                .get_ttl(&DataKey::Validator(wallet.clone()))
        });
        client.restore_validator_record(&wallet);
        let after = env.as_contract(&client.address, || {
            env.storage()
                .persistent()
                .get_ttl(&DataKey::Validator(wallet))
        });
        assert!(
            after > before,
            "restoration must extend ledger TTL (before={before}, after={after})"
        );
    }
}
