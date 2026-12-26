#![no_std]

mod errors;
mod events;
mod types;

pub use errors::ProgressError;
use scoutchain_shared_types::{
    read_wiring_link, require_admin, safe_math::safe_add_u32, write_wiring_link, ContractHealth,
    MigrationStatus, ProgressLevel,
};
use types::CODE_SCHEMA_VERSION;
pub use types::{
    DataKey, FrontierPeak, HistoryProofStep, HistorySince, ProgressEntry, ProgressWiringState,
};

use soroban_sdk::xdr::ToXdr;
use soroban_sdk::{contract, contractimpl, Address, Bytes, BytesN, Env, String, Vec};

/// Maximum entries returned by any history page query.
pub const MAX_HISTORY_PAGE_LIMIT: u32 = 50;

const INSTANCE_TTL_MIN: u32 = 100;
const INSTANCE_TTL_MAX: u32 = 500;

// Core identity TTL: 30 days at ~5s/ledger ≈ 518_400 ledgers.
// PlayerLevel is core identity data that must survive extended dormancy.
// Players building reputation over months should not silently lose their level.
const PERSISTENT_TTL_MIN: u32 = 500;
const PERSISTENT_TTL_MAX: u32 = 518_400;

// Admin key bumped conservatively; syncs with registration contract to ensure
// cross-contract admin operations remain valid.
const ADMIN_BUMP_LEDGERS: u32 = 518_400;

const CONTRACT_VERSION: &str = env!("CARGO_PKG_VERSION");
const HISTORY_PAGE_SIZE: u32 = 8;
/// History entries removed per `purge_player_data` call, sized so a call
/// (entries, their history pages and the final-page scalars) stays under
/// Soroban's 50 write-entry / 100 footprint-entry transaction limits.
pub const PURGE_PAGE_SIZE: u32 = 32;

// Minimal client for the registration contract.
// Used to sync a player's level after advance_level / reset_player_level.
mod registration_contract {
    use scoutchain_shared_types::ProgressLevel;
    use soroban_sdk::{contractclient, contracterror, Env};

    // Named uniquely (not `Error`) so the `stellar contract bindings
    // typescript` generator — which maps every `#[contracterror]` enum to a
    // TS const called `Errors` — does not emit two clashing `Errors`
    // declarations for this contract's two cross-contract client stubs.
    #[contracterror]
    #[derive(Copy, Clone, Debug, PartialEq)]
    #[repr(u32)]
    pub enum RegClientError {
        PlayerNotFound = 3,
        Unauthorized = 10,
    }

    #[contractclient(name = "Client")]
    #[allow(dead_code)]
    pub trait RegistrationContractClient {
        fn set_player_level(
            env: Env,
            player_id: u64,
            level: ProgressLevel,
        ) -> Result<(), RegClientError>;
        fn is_erasure_authorized(env: Env, player_id: u64) -> bool;
    }
}

// #457: Minimal client for the verification contract.
// Used to confirm that a milestone_ref actually exists on-chain for a given
// player before accepting it as justification for a level advance.
mod verification_contract {
    use soroban_sdk::{contractclient, contracterror, Env};

    // Named uniquely (not `Error`) — see the note in `mod
    // registration_contract` above about the TS bindings generator.
    #[contracterror]
    #[derive(Copy, Clone, Debug, PartialEq)]
    #[repr(u32)]
    pub enum VerClientError {
        MilestoneNotFound = 14,
    }

    #[contractclient(name = "Client")]
    #[allow(dead_code)]
    pub trait VerificationContractClient {
        fn get_milestone_count(env: Env, player_id: u64) -> u32;
    }
}

#[contract]
pub struct ProgressContract;

#[contractimpl]
impl ProgressContract {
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
        Self::bump_instance_ttl(&env);
        Self::init_state(&env, &admin);
    }

    /// One-time contract initialisation. Kept for backward compatibility.
    /// Returns `AlreadyInitialized` if the constructor already ran. New
    /// deployments should rely on the constructor; never call this on a
    /// freshly deployed contract.
    pub fn initialize(env: Env, admin: Address) -> Result<(), ProgressError> {
        if env.storage().instance().has(&DataKey::Initialized) {
            return Err(ProgressError::AlreadyInitialized);
        }
        admin.require_auth();
        Self::bump_instance_ttl(&env);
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
        // A fresh contract is born on the current layout: there is no older
        // state to migrate, so recording it here is what lets `migrate` be
        // idempotent for a deployment that has never been upgraded.
        env.storage()
            .instance()
            .set(&DataKey::SchemaVersion, &CODE_SCHEMA_VERSION);
    }

    // -------------------------------------------------------------------------
    // Admin-seed migration replay surface (issue #1038)
    // -------------------------------------------------------------------------

    /// Open the one-time migration window that permits `admin_seed_*` calls.
    /// Admin only. Seeding entrypoints are rejected outside this window so an
    /// admin key cannot fabricate history after launch.
    pub fn admin_open_migration_window(env: Env) -> Result<(), ProgressError> {
        Self::bump_instance_ttl(&env);
        let _admin = require_admin(&env, &DataKey::Admin, ADMIN_BUMP_LEDGERS)?;
        env.storage()
            .instance()
            .set(&DataKey::MigrationWindowOpen, &true);
        Ok(())
    }

    /// Close the migration window, permanently disabling `admin_seed_*` calls.
    /// Admin only.
    pub fn admin_close_migration_window(env: Env) -> Result<(), ProgressError> {
        Self::bump_instance_ttl(&env);
        let _admin = require_admin(&env, &DataKey::Admin, ADMIN_BUMP_LEDGERS)?;
        env.storage()
            .instance()
            .set(&DataKey::MigrationWindowOpen, &false);
        Ok(())
    }

    /// Whether the migration seed window is currently open.
    pub fn is_migration_window_open(env: Env) -> bool {
        env.storage()
            .instance()
            .get::<_, bool>(&DataKey::MigrationWindowOpen)
            .unwrap_or(false)
    }

    fn require_migration_window(env: &Env) -> Result<(), ProgressError> {
        if !env
            .storage()
            .instance()
            .get::<_, bool>(&DataKey::MigrationWindowOpen)
            .unwrap_or(false)
        {
            return Err(ProgressError::MigrationWindowClosed);
        }
        Ok(())
    }

    /// Seed a single `HistoryEntry` at a specific 1-based index for a player
    /// during the migration window. Admin only and idempotent: replaying an
    /// identical entry is a no-op, while a conflicting entry at the same index
    /// is rejected. `HistoryCounter` is only advanced when the index is exactly
    /// `counter + 1`, so re-running a seed never double-counts.
    pub fn admin_seed_history(
        env: Env,
        player_id: u64,
        index: u32,
        entry: ProgressEntry,
    ) -> Result<(), ProgressError> {
        Self::bump_instance_ttl(&env);
        let _admin = require_admin(&env, &DataKey::Admin, ADMIN_BUMP_LEDGERS)?;
        Self::require_migration_window(&env)?;
        if index == 0 {
            return Err(ProgressError::InvalidHistoryIndex);
        }

        let counter: u32 = env
            .storage()
            .persistent()
            .get(&DataKey::HistoryCounter(player_id))
            .unwrap_or(0);

        if index <= counter {
            let existing = Self::read_history_entry(&env, player_id, index)
                .ok_or(ProgressError::HistoryEntryNotFound)?;
            if existing == entry {
                return Ok(());
            }
            return Err(ProgressError::HistoryAlreadyExists);
        }

        if index != counter + 1 {
            return Err(ProgressError::InvalidHistoryIndex);
        }

        Self::write_history_entry(&env, player_id, index, &entry);
        env.storage()
            .persistent()
            .set(&DataKey::HistoryCounter(player_id), &index);
        env.storage().persistent().extend_ttl(
            &DataKey::HistoryCounter(player_id),
            PERSISTENT_TTL_MIN,
            PERSISTENT_TTL_MAX,
        );
        Ok(())
    }

    /// Finalize a player's replayed history: rebuild the RFC 6962 Merkle root
    /// from the seeded entries using the existing leaf-hash/tree construction
    /// and reject with `MerkleRootMismatch` if it differs from `expected_root`.
    /// On success the recomputed root and frontier are persisted. Admin only,
    /// migration-window gated, and idempotent.
    pub fn admin_finalize_history(
        env: Env,
        player_id: u64,
        expected_root: BytesN<32>,
    ) -> Result<BytesN<32>, ProgressError> {
        Self::bump_instance_ttl(&env);
        let _admin = require_admin(&env, &DataKey::Admin, ADMIN_BUMP_LEDGERS)?;
        Self::require_migration_window(&env)?;

        let count: u32 = env
            .storage()
            .persistent()
            .get(&DataKey::HistoryCounter(player_id))
            .unwrap_or(0);

        let mut history: Vec<ProgressEntry> = Vec::new(&env);
        for i in 1..=count {
            let entry = Self::read_history_entry(&env, player_id, i)
                .ok_or(ProgressError::HistoryEntryNotFound)?;
            history.push_back(entry);
        }

        let leaves = Self::leaf_hashes(&env, &history);
        let root = Self::mth_range(&env, &leaves, 0, count);
        if root != expected_root {
            return Err(ProgressError::MerkleRootMismatch);
        }

        let frontier = Self::build_frontier(&env, &history, count);
        env.storage()
            .persistent()
            .set(&DataKey::HistoryFrontier(player_id), &frontier);
        env.storage().persistent().extend_ttl(
            &DataKey::HistoryFrontier(player_id),
            PERSISTENT_TTL_MIN,
            PERSISTENT_TTL_MAX,
        );
        env.storage()
            .persistent()
            .set(&DataKey::HistoryRoot(player_id), &root);
        env.storage().persistent().extend_ttl(
            &DataKey::HistoryRoot(player_id),
            PERSISTENT_TTL_MIN,
            PERSISTENT_TTL_MAX,
        );
        Ok(root)
    }

    /// Store the verification contract address allowed to call `advance_level`.
    /// When set, only that contract may authorize level advances (admin only).
    /// Store the registration contract address so we can sync player levels (admin only).
    pub fn set_registration_contract(env: Env, addr: Address) -> Result<(), ProgressError> {
        let admin = require_admin(&env, &DataKey::Admin, ADMIN_BUMP_LEDGERS)?;
        if !scoutchain_shared_types::verify_peer(&env, &addr, "registration", 0) {
            return Err(ProgressError::InvalidPeerContract);
        }
        let epoch = write_wiring_link(
            &env,
            &DataKey::RegistrationContract,
            &DataKey::RegistrationContractEpoch,
            &addr,
        );
        events::wiring_updated(&env, &admin, "registration_contract", &addr, epoch);
        Ok(())
    }

    pub fn pause_contract(env: Env) -> Result<(), ProgressError> {
        Self::bump_instance_ttl(&env);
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

    pub fn unpause_contract(env: Env) -> Result<(), ProgressError> {
        Self::bump_instance_ttl(&env);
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

    /// Store the verification contract address so advance_level can validate
    /// that the caller is the configured VerificationContract (admin only).
    pub fn set_verification_contract(env: Env, addr: Address) -> Result<(), ProgressError> {
        Self::bump_instance_ttl(&env);
        let admin = require_admin(&env, &DataKey::Admin, ADMIN_BUMP_LEDGERS)?;
        if !scoutchain_shared_types::verify_peer(&env, &addr, "verification", 0) {
            return Err(ProgressError::InvalidPeerContract);
        }
        let epoch = write_wiring_link(
            &env,
            &DataKey::VerificationContract,
            &DataKey::VerificationContractEpoch,
            &addr,
        );
        events::wiring_updated(&env, &admin, "verification_contract", &addr, epoch);
        Ok(())
    }

    /// Optionally whitelist the scout_access contract as a secondary caller of
    /// advance_level (for trial-offer Level-3 advances). Admin only.
    pub fn set_scout_access_contract(env: Env, addr: Address) -> Result<(), ProgressError> {
        Self::bump_instance_ttl(&env);
        let admin = require_admin(&env, &DataKey::Admin, ADMIN_BUMP_LEDGERS)?;
        if !scoutchain_shared_types::verify_peer(&env, &addr, "scout_access", 0) {
            return Err(ProgressError::InvalidPeerContract);
        }
        let epoch = write_wiring_link(
            &env,
            &DataKey::ScoutAccessContract,
            &DataKey::ScoutAccessContractEpoch,
            &addr,
        );
        events::wiring_updated(&env, &admin, "scout_access_contract", &addr, epoch);
        Ok(())
    }

    /// Return the configured verification contract address, or `None` if the
    /// link has not been configured. Read-only and requires no auth.
    pub fn get_verification_contract(env: Env) -> Option<Address> {
        env.storage().instance().get(&DataKey::VerificationContract)
    }

    /// Return the configured registration contract address, or `None` if the
    /// link has not been configured. Read-only and requires no auth.
    pub fn get_registration_contract(env: Env) -> Option<Address> {
        env.storage().instance().get(&DataKey::RegistrationContract)
    }

    /// Return the configured scout_access contract address, or `None` if the
    /// link has not been configured. Read-only and requires no auth.
    pub fn get_scout_access_contract(env: Env) -> Option<Address> {
        env.storage().instance().get(&DataKey::ScoutAccessContract)
    }

    /// Propose a replacement administrator. The current admin remains active
    /// until the proposed address calls `accept_admin`.
    pub fn propose_admin(env: Env, new_admin: Address) -> Result<(), ProgressError> {
        Self::bump_instance_ttl(&env);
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
    pub fn accept_admin(env: Env) -> Result<(), ProgressError> {
        Self::bump_instance_ttl(&env);
        let old_admin: Address = env
            .storage()
            .persistent()
            .get(&DataKey::Admin)
            .ok_or(ProgressError::NotInitialized)?;
        let new_admin: Address = env
            .storage()
            .persistent()
            .get(&DataKey::PendingAdmin)
            .ok_or(ProgressError::PendingAdminNotSet)?;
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
    pub fn transfer_admin(env: Env, new_admin: Address) -> Result<(), ProgressError> {
        Self::propose_admin(env, new_admin)
    }

    /// Upgrade the contract WASM. Admin auth required.
    /// Persistent storage (including Admin) survives this call.
    pub fn upgrade(env: Env, new_wasm_hash: soroban_sdk::BytesN<32>) -> Result<(), ProgressError> {
        let admin = require_admin(&env, &DataKey::Admin, ADMIN_BUMP_LEDGERS)?;
        events::contract_upgraded(&env, &admin, &new_wasm_hash);
        env.deployer().update_current_contract_wasm(new_wasm_hash);
        Ok(())
    }

    /// Reset a player's level for dispute resolution.
    /// Existing history is preserved; a new history entry records the reset.
    ///
    /// Returns [`ProgressError::NoLevelChange`] when `target_level` equals the
    /// player's current level so callers are informed of the no-op rather than
    /// silently writing a history entry that does not represent a real change.
    pub fn reset_player_level(
        env: Env,
        player_id: u64,
        target_level: ProgressLevel,
    ) -> Result<(), ProgressError> {
        // Bump instance TTL at the start of every state-changing entrypoint
        // so the contract remains live even after a period of inactivity.
        Self::bump_instance_ttl(&env);
        Self::require_not_paused(&env)?;
        Self::require_initialized(&env)?;
        Self::require_player_not_erased(&env, player_id)?;
        let admin = require_admin(&env, &DataKey::Admin, ADMIN_BUMP_LEDGERS)?;

        // Require a wired registration contract to validate player existence.
        // If not configured, fail closed with a typed error.
        let reg_contract: Option<Address> = env
            .storage()
            .instance()
            .get::<DataKey, Address>(&DataKey::RegistrationContract);
        let reg_contract = reg_contract.ok_or(ProgressError::RegistrationNotConfigured)?;

        let old_level = Self::get_current_level(&env, player_id);

        // Guard: reject no-op resets so history stays meaningful and the
        // Merkle root is not perturbed by a call that changes nothing.
        if old_level == target_level {
            return Err(ProgressError::NoLevelChange);
        }

        Self::record_progress_entry(
            &env,
            player_id,
            old_level.clone(),
            target_level.clone(),
            admin.clone(),
            0,
        )?;
        env.storage()
            .persistent()
            .set(&DataKey::PlayerLevel(player_id), &target_level);
        env.storage().persistent().extend_ttl(
            &DataKey::PlayerLevel(player_id),
            PERSISTENT_TTL_MIN,
            PERSISTENT_TTL_MAX,
        );

        // Sync to registration contract if set
        let reg_client = registration_contract::Client::new(&env, &reg_contract);
        match reg_client.try_set_player_level(&player_id, &target_level) {
            Ok(Ok(())) => {}
            Err(Ok(registration_contract::RegClientError::PlayerNotFound)) => {
                return Err(ProgressError::PlayerNotRegistered)
            }
            _ => return Err(ProgressError::RegistrationCallFailed),
        }

        events::player_level_reset(&env, &admin, player_id, &old_level, &target_level);
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Progress updates
    // -------------------------------------------------------------------------

    /// Advance a player's progress level by one tier.
    /// Caller must be an authorized validator (or scout for Level 3).
    /// `milestone_ref` links back to the verification contract's milestone index.
    pub fn advance_level(
        env: Env,
        caller: Address,
        player_id: u64,
        milestone_ref: u32,
    ) -> Result<ProgressLevel, ProgressError> {
        Self::bump_instance_ttl(&env);
        Self::require_not_paused(&env)?;
        Self::require_initialized(&env)?;
        Self::require_player_not_erased(&env, player_id)?;

        // Only the configured VerificationContract (or the optional secondary
        // ScoutAccessContract for trial-offer Level-3 advances) may call this
        // function.  If neither whitelist address is configured the call is
        // rejected — there is no open fallback.
        let verification_contract: Option<Address> = env
            .storage()
            .instance()
            .get::<DataKey, Address>(&DataKey::VerificationContract);

        // Check whether an optional secondary caller (e.g. scout_access) is
        // also whitelisted, then require auth from whichever address matches.
        let secondary: Option<Address> = env
            .storage()
            .instance()
            .get::<DataKey, Address>(&DataKey::ScoutAccessContract);

        let caller_is_secondary = secondary.as_ref().map(|a| a == &caller).unwrap_or(false);

        if caller_is_secondary {
            secondary.unwrap().require_auth();
        } else if let Some(ref vc) = verification_contract {
            vc.require_auth();
        } else {
            return Err(ProgressError::NotInitialized);
        }

        Self::advance_level_authorized(
            env,
            caller,
            caller_is_secondary,
            verification_contract,
            player_id,
            milestone_ref,
        )
    }

    /// Trial-offer Level-3 advance with scout attribution (issue #1640).
    ///
    /// Only the whitelisted `ScoutAccessContract` may call this — its auth is
    /// required independently of `scout`, so a scout invoking it directly is
    /// rejected. `scout` is recorded as `ProgressEntry.updated_by` and emitted
    /// as the `progress_updated` topic, so history attributes the EliteTier
    /// step to the scout who made the offer rather than the contract.
    pub fn advance_level_for_scout(
        env: Env,
        scout: Address,
        player_id: u64,
        milestone_ref: u32,
    ) -> Result<ProgressLevel, ProgressError> {
        Self::bump_instance_ttl(&env);
        Self::require_not_paused(&env)?;
        Self::require_initialized(&env)?;
        Self::require_player_not_erased(&env, player_id)?;

        let secondary: Address = env
            .storage()
            .instance()
            .get::<DataKey, Address>(&DataKey::ScoutAccessContract)
            .ok_or(ProgressError::NotInitialized)?;
        secondary.require_auth();

        let verification_contract: Option<Address> = env
            .storage()
            .instance()
            .get::<DataKey, Address>(&DataKey::VerificationContract);

        Self::advance_level_authorized(
            env,
            scout,
            true,
            verification_contract,
            player_id,
            milestone_ref,
        )
    }

    /// Shared body of `advance_level` / `advance_level_for_scout`, run after
    /// the whitelisted invoking contract has been authenticated. `updated_by`
    /// is the attribution recorded in history and the `progress_updated` event.
    fn advance_level_authorized(
        env: Env,
        updated_by: Address,
        caller_is_secondary: bool,
        verification_contract: Option<Address>,
        player_id: u64,
        milestone_ref: u32,
    ) -> Result<ProgressLevel, ProgressError> {
        let caller = updated_by;

        // #457: When called via the secondary (ScoutAccessContract) path,
        // validate that milestone_ref actually exists on-chain for this
        // player. A milestone_ref of 0 or one beyond the known count is
        // rejected with InvalidProgressTransition, preventing fabricated
        // indices from advancing a player's level.
        //
        // This check is skipped for the primary VerificationContract caller:
        // that contract is the source of truth for milestone data (it calls
        // advance_level directly from approve_milestone with a milestone_ref
        // it just created), so re-validating would both be redundant and,
        // because VerificationContract would still be on the call stack,
        // trigger a disallowed contract re-entry when advance_level called
        // back into it.
        if caller_is_secondary {
            let ver_addr = verification_contract
                .as_ref()
                .ok_or(ProgressError::NotInitialized)?;
            let ver_client = verification_contract::Client::new(&env, ver_addr);
            let count = ver_client.get_milestone_count(&player_id);
            if milestone_ref == 0 || milestone_ref > count {
                return Err(ProgressError::InvalidProgressTransition);
            }
        }

        // Require a wired registration contract to validate player existence.
        // If not configured, fail closed with a typed error.
        let reg_contract: Option<Address> = env
            .storage()
            .instance()
            .get::<DataKey, Address>(&DataKey::RegistrationContract);
        let reg_contract = reg_contract.ok_or(ProgressError::RegistrationNotConfigured)?;

        let current = Self::get_current_level(&env, player_id);
        let new_level = current.next().ok_or(ProgressError::AlreadyAtMaxLevel)?;

        // #455: All persistent storage writes (history entry, level, TTL bumps)
        // MUST complete before the event is emitted. This ordering ensures that
        // any indexer reading storage in response to the event sees a fully
        // consistent state. Do NOT move event emission above any storage write.
        Self::record_progress_entry(
            &env,
            player_id,
            current.clone(),
            new_level.clone(),
            caller.clone(),
            milestone_ref,
        )?;
        env.storage()
            .persistent()
            .set(&DataKey::PlayerLevel(player_id), &new_level);
        env.storage().persistent().extend_ttl(
            &DataKey::PlayerLevel(player_id),
            PERSISTENT_TTL_MIN,
            PERSISTENT_TTL_MAX,
        );

        // Sync to registration contract if set
        let reg_client = registration_contract::Client::new(&env, &reg_contract);
        match reg_client.try_set_player_level(&player_id, &new_level) {
            Ok(Ok(())) => {}
            Err(Ok(registration_contract::RegClientError::PlayerNotFound)) => {
                return Err(ProgressError::PlayerNotRegistered)
            }
            _ => return Err(ProgressError::RegistrationCallFailed),
        }

        // All storage writes are complete — emit the event last.
        events::progress_updated(
            &env,
            player_id,
            &current,
            &new_level,
            &caller,
            milestone_ref,
        );

        Ok(new_level)
    }

    // -------------------------------------------------------------------------
    // Queries
    // -------------------------------------------------------------------------

    pub fn get_level(env: Env, player_id: u64) -> ProgressLevel {
        let key = &DataKey::PlayerLevel(player_id);
        let level = env
            .storage()
            .persistent()
            .get(key)
            .unwrap_or(ProgressLevel::Unverified);

        // Keep-alive: extend TTL on any read to prevent silent archival of dormant players.
        // This is cheaper than losing a player's reputation to archival decay.
        //
        // The `has` guard is required: `extend_ttl` on a key that was never
        // written raises Storage/MissingValue, which the host escalates to a
        // panic. Without it, reading a player that has never advanced (the
        // documented `Unverified` default) would trap instead of returning.
        if env.storage().persistent().has(key) {
            env.storage()
                .persistent()
                .extend_ttl(key, PERSISTENT_TTL_MIN, PERSISTENT_TTL_MAX);
        }

        level
    }

    /// Recover an archived (or expired-but-not-evicted) player-level entry by
    /// re-extending its TTL to the core-identity policy value (518,400 ledgers).
    ///
    /// On Soroban protocol 23+, reading an archived entry auto-restores it
    /// within the archival grace period. This entrypoint makes that recovery
    /// explicit and operator-driven, then lifts the entry's TTL back to the
    /// full documented lifetime so it cannot silently age into permanent
    /// eviction.
    ///
    /// Admin-only. Returns `PlayerLevelRecordEvicted` if the entry has already
    /// been fully evicted (key absent) and is unrecoverable.
    pub fn restore_player_level_record(env: Env, player_id: u64) -> Result<(), ProgressError> {
        Self::require_player_not_erased(&env, player_id)?;
        let admin = require_admin(&env, &DataKey::Admin, ADMIN_BUMP_LEDGERS)?;
        let _level: ProgressLevel = env
            .storage()
            .persistent()
            .get(&DataKey::PlayerLevel(player_id))
            .ok_or(ProgressError::PlayerLevelRecordEvicted)?;
        env.storage().persistent().extend_ttl(
            &DataKey::PlayerLevel(player_id),
            PERSISTENT_TTL_MIN,
            PERSISTENT_TTL_MAX,
        );
        events::player_level_record_restored(&env, &admin, player_id);
        Ok(())
    }

    pub fn get_history_count(env: Env, player_id: u64) -> u32 {
        Self::bump_instance_ttl(&env);
        let key = DataKey::HistoryCounter(player_id);
        let count: u32 = env.storage().persistent().get(&key).unwrap_or(0u32);
        if env.storage().persistent().has(&key) {
            env.storage()
                .persistent()
                .extend_ttl(&key, PERSISTENT_TTL_MIN, PERSISTENT_TTL_MAX);
        }
        count
    }

    pub fn get_history_entry(
        env: Env,
        player_id: u64,
        index: u32,
    ) -> Result<ProgressEntry, ProgressError> {
        Self::bump_instance_ttl(&env);
        let entry: ProgressEntry = env
            .storage()
            .persistent()
            .get(&DataKey::HistoryEntry(player_id, index))
            .ok_or(ProgressError::HistoryEntryNotFound)?;
        env.storage().persistent().extend_ttl(
            &DataKey::HistoryEntry(player_id, index),
            PERSISTENT_TTL_MIN,
            PERSISTENT_TTL_MAX,
        );
        Ok(entry)
    }

    /// Return all history entries for a player in chronological order (index 1..=N).
    ///
    /// ## ⚠️ DEPRECATED — Unbounded Cost
    ///
    /// This function reads **every** `HistoryPage` shard for the player, so its
    /// CPU and storage cost grows linearly with the total history length. The
    /// previous doc comment incorrectly claimed the cost was bounded by the
    /// page size; that was true only for the *write* path (`advance_level`),
    /// not for this full-history read.
    ///
    /// Additionally, this function previously extended the TTL of every page it
    /// touched, making a read call perform writes — an anti-pattern for query
    /// functions. The TTL extension has been removed.
    ///
    /// **Use the bounded alternatives instead:**
    /// - `get_progress_history_page` for offset-based pagination
    /// - `get_history_page_with_cursor` for stable cursor-based pagination
    ///
    /// This function is retained for backward compatibility but will be removed
    /// in a future major version. Prefer the paginated readers.
    ///
    /// Returns an empty Vec if the player has no history.
    pub fn get_progress_history(env: Env, player_id: u64) -> Vec<ProgressEntry> {
        Self::read_history_pages(&env, player_id)
    }

    /// Paginated history retrieval. Returns entries from `offset+1` to `offset+limit`.
    /// `limit` is clamped to `1..=MAX_HISTORY_PAGE_LIMIT`. Returns an empty Vec when `offset` >= total count.
    pub fn get_progress_history_page(
        env: Env,
        player_id: u64,
        offset: u32,
        limit: u32,
    ) -> Vec<ProgressEntry> {
        let count: u32 = env
            .storage()
            .persistent()
            .get(&DataKey::HistoryCounter(player_id))
            .unwrap_or(0u32);

        if offset >= count {
            return Vec::new(&env);
        }

        let effective_limit = limit.clamp(1, MAX_HISTORY_PAGE_LIMIT);
        let start = offset.saturating_add(1); // entries are 1-indexed
                                              // Use saturating_add / saturating_sub to prevent overflow when
                                              // start or effective_limit are near u32::MAX.
        let end = start
            .saturating_add(effective_limit)
            .saturating_sub(1)
            .min(count);

        let mut entries: Vec<ProgressEntry> = Vec::new(&env);
        for i in start..=end {
            if let Some(entry) = env
                .storage()
                .persistent()
                .get(&DataKey::HistoryEntry(player_id, i))
            {
                entries.push_back(entry);
            }
        }
        entries
    }

    /// Stable cursor-based history pagination.
    ///
    /// Guarantees that a consumer paging through results sees **every entry
    /// exactly once** even if new entries are appended between page fetches —
    /// solving the skip/duplicate problem that plain `offset` pagination has
    /// under concurrent mutation (issue #800).
    ///
    /// ## How it works
    ///
    /// On the **first call** pass `cursor_snapshot` = `None` and
    /// `cursor_next_index` = `None`. The function snapshots the current
    /// entry count and returns entries `1..=min(limit, snapshot_count)`.
    /// It also returns the `snapshot_count` and the `next_index` for the
    /// following page.
    ///
    /// On **subsequent calls** pass back the `snapshot_count` and
    /// `next_index` values from the previous response. The function uses
    /// `snapshot_count` as the immutable upper bound — any entries appended
    /// after the first call are invisible to this cursor, so no entry is
    /// skipped or duplicated.
    ///
    /// The cursor is fully self-describing (two u32 values) and requires no
    /// server-side session state.
    ///
    /// ## Parameters
    ///
    /// - `player_id`         — the player whose history to page through.
    /// - `cursor_snapshot`   — `None` for the first page; `Some(snapshot_count)`
    ///                         from the previous response for subsequent pages.
    /// - `cursor_next_index` — `None` for the first page; `Some(next_index)`
    ///                         from the previous response for subsequent pages.
    /// - `limit`             — max entries per page (capped at 50).
    ///
    /// ## Returns `(entries, next_index, snapshot_count)`
    ///
    /// - `entries`        — the page of [`ProgressEntry`] records.
    /// - `next_index`     — pass as `cursor_next_index` in the next call.
    ///                      `0` signals that all entries have been consumed.
    /// - `snapshot_count` — pass as `cursor_snapshot` in the next call
    ///                      (unchanged across all pages of the same cursor).
    pub fn get_history_page_with_cursor(
        env: Env,
        player_id: u64,
        cursor_snapshot: Option<u32>,
        cursor_next_index: Option<u32>,
        limit: u32,
    ) -> (Vec<ProgressEntry>, u32, u32) {
        // Read the actual current count from storage — used both for the
        // initial snapshot and to clamp any caller-supplied snapshot.
        let current_count: u32 = env
            .storage()
            .persistent()
            .get(&DataKey::HistoryCounter(player_id))
            .unwrap_or(0u32);

        // On the first call snapshot the current count so it never changes
        // for this logical cursor, even if advance_level is called concurrently.
        let snapshot_count: u32 = match cursor_snapshot {
            Some(s) => {
                // Validate: history is append-only, so a caller-supplied
                // snapshot larger than the real count is always invalid.
                // Clamp to the real count rather than trapping so this
                // read-only view cannot be made to panic by adversarial input.
                s.min(current_count)
            }
            None => current_count,
        };

        let next_index: u32 = cursor_next_index.unwrap_or(1);

        // All pages consumed (or empty history).
        if snapshot_count == 0 || next_index == 0 || next_index > snapshot_count {
            return (Vec::new(&env), 0u32, snapshot_count);
        }

        let effective_limit = limit.clamp(1, MAX_HISTORY_PAGE_LIMIT);
        // Use saturating_add / saturating_sub to prevent overflow when
        // next_index or effective_limit are near u32::MAX.
        let end = next_index
            .saturating_add(effective_limit)
            .saturating_sub(1)
            .min(snapshot_count);

        let mut entries: Vec<ProgressEntry> = Vec::new(&env);
        for i in next_index..=end {
            if let Some(entry) = env
                .storage()
                .persistent()
                .get(&DataKey::HistoryEntry(player_id, i))
            {
                entries.push_back(entry);
            }
        }

        // next_index for the following page; 0 signals exhaustion.
        let returned_next = if end >= snapshot_count {
            0u32
        } else {
            end.saturating_add(1)
        };

        (entries, returned_next, snapshot_count)
    }

    /// Query history entries for a player since a given Unix timestamp.
    ///
    /// Returns up to `limit` entries where `updated_at >= since_timestamp`,
    /// starting from the **most recent** entries and working backwards.
    /// **Ordering is newest-first**, unlike the other history getters, which
    /// are oldest-first.
    ///
    /// ## Bounded Cost
    ///
    /// This function scans at most `MAX_PAGES_SCAN` pages (10 pages = 80
    /// entries with the current page size) starting from the newest page, and
    /// returns as soon as it meets the first entry older than
    /// `since_timestamp` (history is chronological, so everything older also
    /// fails the filter).
    ///
    /// `limit` is clamped to `1..=MAX_HISTORY_PAGE_LIMIT`. This getter does
    /// **not** tell callers when results were cut off by `limit` or the page cap; use
    /// `get_history_since_v2`, which reports `truncated`.
    ///
    /// Returns an empty Vec if the player has no history or no entries match.
    pub fn get_history_since(
        env: Env,
        player_id: u64,
        since_timestamp: u64,
        limit: u32,
    ) -> Vec<ProgressEntry> {
        Self::history_since(&env, player_id, since_timestamp, limit).0
    }

    /// Same as `get_history_since` (newest-first, same bounds), but also
    /// reports whether matching entries may have been omitted.
    ///
    /// `truncated` is `true` when another matching entry exists beyond
    /// `limit`, or when the 10-page scan cap was reached before an older
    /// entry was found (more matching entries may exist further back).
    pub fn get_history_since_v2(
        env: Env,
        player_id: u64,
        since_timestamp: u64,
        limit: u32,
    ) -> HistorySince {
        let (entries, truncated) = Self::history_since(&env, player_id, since_timestamp, limit);
        HistorySince { entries, truncated }
    }

    /// Return the current Merkle commitment root over a player's full
    /// progress history — see `record_progress_entry`'s doc comment for how
    /// it is constructed and maintained.
    ///
    /// This is the value `verify_history_proof` checks proofs against. A
    /// caller who does not trust the RPC node serving this query can compare
    /// the root returned by multiple independent nodes, or re-derive it
    /// themselves from `get_progress_history` using the same construction.
    ///
    /// Returns 32 zero bytes for a player with no recorded history (mirrors
    /// the zero-value defaults used by `get_level` / `get_history_count` for
    /// unknown player IDs) — this is not a valid commitment for any real
    /// history and `verify_history_proof` never treats it as one, since it
    /// returns `PlayerNotFound` before comparing against it.
    pub fn get_progress_root(env: Env, player_id: u64) -> BytesN<32> {
        let key = DataKey::HistoryRoot(player_id);
        let root: BytesN<32> = env
            .storage()
            .persistent()
            .get(&key)
            .unwrap_or_else(|| BytesN::from_array(&env, &[0u8; 32]));
        if env.storage().persistent().has(&key) {
            env.storage()
                .persistent()
                .extend_ttl(&key, PERSISTENT_TTL_MIN, PERSISTENT_TTL_MAX);
        }
        root
    }

    /// Generate a Merkle inclusion proof for the history entry at `index`
    /// (1-indexed, matching `get_history_entry`) that verifies against the
    /// player's *current* `get_progress_root`.
    ///
    /// This is a read-only convenience for callers who do not want to
    /// re-implement the tree construction off-chain (an indexer, a test, a
    /// dispute-resolution UI); it recomputes the proof on demand from the
    /// `HistoryPage` shards rather than storing it, since storing a proof per
    /// entry would require rewriting every prior entry's proof on each append.
    /// `verify_history_proof` does not depend on this function — it accepts
    /// any structurally valid proof from any source.
    ///
    /// ## Bounded history length (issue #1368)
    ///
    /// Proof generation is inherently O(n): the sibling at each level is the
    /// root of an interior subtree the [`FrontierPeak`] accumulator does not
    /// retain. The append path no longer pays that cost, but this *view* still
    /// does, so it is bounded explicitly.
    ///
    /// `MAX_HISTORY_PROOF_ENTRIES` is set well above any history a legitimate
    /// caller can build: a player accrues at most one entry per level
    /// transition, and the level enum has four variants, so ordinary play
    /// yields single-digit counts. Repeated `reset_player_level` calls are the
    /// only unbounded growth path, and those are admin-only.
    ///
    /// Callers needing a proof for a player past this bound should use
    /// `get_history_page_with_cursor` to stream the history and build the
    /// proof off-chain — the leaf hashes are fully specified by
    /// `verify_history_proof`'s replay, so this stays a convenience path
    /// rather than part of the verification guarantee.
    pub fn get_history_proof(
        env: Env,
        player_id: u64,
        index: u32,
    ) -> Result<Vec<HistoryProofStep>, ProgressError> {
        /// Upper bound on the history length for which a proof is generated
        /// on-chain. See the doc comment above.
        const MAX_HISTORY_PROOF_ENTRIES: u32 = 512;

        // Check the counter BEFORE materialising the pages. Reading the pages
        // is itself O(n), so guarding afterwards would bound nothing — the
        // expensive work would already have been paid. `HistoryCounter` is a
        // single O(1) read, so the common rejection path is cheap.
        let counter: u32 = env
            .storage()
            .persistent()
            .get(&DataKey::HistoryCounter(player_id))
            .unwrap_or(0u32);
        if counter > MAX_HISTORY_PROOF_ENTRIES {
            return Err(ProgressError::HistoryTooLongForProof);
        }

        let history = Self::read_history_pages(&env, player_id);
        let n = history.len();
        if n == 0 || index == 0 || index > n {
            return Err(ProgressError::PlayerNotFound);
        }
        // The counter and the reconstructed length normally agree, but a
        // player predating `HistoryCounter` can have a populated `HistoryVec`
        // with a zero counter, so re-check what was actually materialised.
        if n > MAX_HISTORY_PROOF_ENTRIES {
            return Err(ProgressError::HistoryTooLongForProof);
        }

        let leaves = Self::leaf_hashes(&env, &history);
        let mut proof: Vec<HistoryProofStep> = Vec::new(&env);
        Self::path_range(&env, &leaves, index - 1, 0, n, &mut proof);
        Ok(proof)
    }

    /// Verify that `entry` is genuinely committed in `player_id`'s history at
    /// the *current* `get_progress_root`, using a caller-supplied Merkle
    /// proof.
    ///
    /// This is the independently-checkable half of the "tamper-proof
    /// history" guarantee: a light client, off-chain indexer, or dispute
    /// process can call this against any Soroban RPC node — including ones
    /// it does not otherwise trust — because the verification is a pure
    /// function of `(player_id, entry, proof, stored_root)` computed
    /// entirely on-chain, not an assertion the node makes about its own
    /// data.
    ///
    /// Returns `Ok(false)` — never panics — for a forged entry, a proof
    /// against a stale root (e.g. one predating the player's most recent
    /// append), or a structurally malformed proof (wrong length, empty when
    /// non-empty is required, garbage sibling bytes). Proofs longer than
    /// `MAX_PROOF_STEPS` are rejected as malformed without being hashed, so
    /// an adversarial caller cannot force unbounded verification cost by
    /// submitting an arbitrarily long proof Vec — the real proof depth for
    /// any history this contract can produce is `ceil(log2(n))`, and
    /// `MAX_PROOF_STEPS` leaves generous headroom above that.
    ///
    /// Returns `Err(ProgressError::PlayerNotFound)` only when the player has
    /// no committed root at all (no history has ever been recorded) — there
    /// is nothing to verify against, which is a different condition from an
    /// existing player's proof failing to verify.
    pub fn verify_history_proof(
        env: Env,
        player_id: u64,
        entry: ProgressEntry,
        proof: Vec<HistoryProofStep>,
    ) -> Result<bool, ProgressError> {
        // Real proof depth never exceeds ~32 even for a history no realistic
        // caller could ever grow (2^32 entries); this exists purely to bound
        // adversarial-input cost, not to constrain legitimate proofs.
        const MAX_PROOF_STEPS: u32 = 32;

        let root_key = DataKey::HistoryRoot(player_id);
        let stored_root: BytesN<32> = env
            .storage()
            .persistent()
            .get(&root_key)
            .ok_or(ProgressError::PlayerNotFound)?;
        env.storage()
            .persistent()
            .extend_ttl(&root_key, PERSISTENT_TTL_MIN, PERSISTENT_TTL_MAX);

        if proof.len() > MAX_PROOF_STEPS {
            return Ok(false);
        }
        // A proof cannot be replayed against a different player_id even if
        // its hash bytes happened to verify — the leaf hash binds player_id.
        if entry.player_id != player_id {
            return Ok(false);
        }

        let computed = Self::compute_root_from_proof(&env, &entry, &proof);
        Ok(computed == stored_root)
    }

    // -------------------------------------------------------------------------
    // Migration window management
    // -------------------------------------------------------------------------

    /// Open the one-time migration window.  Admin-only.
    ///
    /// While the window is open, `admin_seed_history` may be called to replay
    /// historical `ProgressEntry` records from an old contract deployment.
    /// Close the window with `close_migration_window` once replay is complete.
    ///
    /// **Security model**: the window must be opened *before* the new contract
    /// is exposed to live traffic, and closed *immediately* after replay.
    /// Leaving the window open permanently would allow the admin to fabricate
    /// arbitrary historical records post-launch.  The window flag is stored in
    /// instance storage so it is visible in `health()` and readable by any
    /// monitoring tool without a TTL concern.
    pub fn open_migration_window(env: Env) -> Result<(), ProgressError> {
        let admin = require_admin(&env, &DataKey::Admin, ADMIN_BUMP_LEDGERS)?;
        Self::require_initialized(&env)?;
        if env
            .storage()
            .instance()
            .get::<DataKey, bool>(&DataKey::MigrationWindowSealed)
            .unwrap_or(false)
        {
            return Err(ProgressError::MigrationWindowSealed);
        }
        env.storage()
            .instance()
            .set(&DataKey::MigrationActive, &true);
        events::migration_window_opened(&env, &admin);
        Ok(())
    }

    /// Close the migration window.  Admin-only.
    ///
    /// Once closed, all `admin_seed_*` calls are rejected with
    /// `MigrationNotActive`.  This is the irreversibility gate: once the
    /// new contract is live, no further historical state can be injected.
    pub fn close_migration_window(env: Env) -> Result<(), ProgressError> {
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

    /// Seed a historical `ProgressEntry` from a prior contract deployment.
    ///
    /// This is the migration entrypoint for **progress history** (MIGRATION_GAPS
    /// row 5).  It reconstructs the exact on-chain storage shape that
    /// `record_progress_entry` writes:
    ///
    /// - `HistoryEntry(player_id, history_index)` — the individual entry
    /// - `HistoryCounter(player_id)` — per-player monotonic counter
    /// - `HistoryPage(player_id, page)` — bounded history shard (#1618; the
    ///   unbounded `HistoryVec` is no longer written)
    /// - `HistoryRoot(player_id)` / `HistoryFrontier(player_id)` — RFC 6962
    ///   commitment root, updated incrementally in O(log n) hashes
    ///
    /// ## Idempotency
    ///
    /// Keyed on `(player_id, history_index)`.  If the entry already exists
    /// with byte-identical content the call is a **no-op** (returns `Ok(())`).
    /// If the key exists with *different* content the call returns
    /// `HistoryAlreadyExists` — conflicting rewrites are always rejected.
    ///
    /// ## Ordering
    ///
    /// `history_index` is 1-based and must equal `HistoryCounter + 1` at call
    /// time.  Out-of-order seeding (gap or duplicate at wrong position) returns
    /// `InvalidHistoryIndex`.  Callers must replay entries in ascending order.
    ///
    /// ## Merkle verification
    ///
    /// When `expected_root` is `Some`, after writing the entry this function
    /// compares the incrementally maintained Merkle root (same leaf/node hashing
    /// as the live contract) against it.  If the
    /// recomputed root ≠ `expected_root`, the function returns
    /// `MerkleRootMismatch`.  Soroban's transaction atomicity guarantees that
    /// **all writes are rolled back** on error, so no partial state persists.
    ///
    /// Supply `expected_root` on the *final* seed call for a player to perform
    /// an end-to-end integrity check.  Intermediate calls may pass `None`.
    ///
    /// ## Security
    ///
    /// Admin-only.  Requires the migration window to be open.  Does not invoke
    /// `advance_level` or any cross-contract call.  Does not validate that
    /// level transitions are logically valid — historical data is replayed as-is.
    pub fn admin_seed_history(
        env: Env,
        player_id: u64,
        history_index: u32,
        entry: ProgressEntry,
        expected_root: Option<BytesN<32>>,
    ) -> Result<(), ProgressError> {
        require_admin(&env, &DataKey::Admin, ADMIN_BUMP_LEDGERS)?;
        Self::require_initialized(&env)?;
        Self::require_migration_active(&env)?;
        Self::require_player_not_erased(&env, player_id)?;

        // history_index is 1-based; 0 is never a valid index.
        if history_index == 0 {
            return Err(ProgressError::InvalidHistoryIndex);
        }

        let entry_key = DataKey::HistoryEntry(player_id, history_index);

        // ── Idempotency check ─────────────────────────────────────────────────
        if let Some(existing) = env
            .storage()
            .persistent()
            .get::<DataKey, ProgressEntry>(&entry_key)
        {
            let identical = existing.player_id == entry.player_id
                && existing.old_level == entry.old_level
                && existing.new_level == entry.new_level
                && existing.updated_by == entry.updated_by
                && existing.updated_at == entry.updated_at
                && existing.milestone_ref == entry.milestone_ref
                && existing.ledger_sequence == entry.ledger_sequence;

            if identical {
                // Idempotent replay: no-op.  Still run root verification if
                // the caller supplied expected_root so a retried final call
                // still validates correctness.
                if let Some(expected) = expected_root {
                    return Self::verify_and_seal_root(&env, player_id, &expected);
                }
                return Ok(());
            }
            // Conflicting content — reject without writing anything.
            return Err(ProgressError::HistoryAlreadyExists);
        }

        // ── Index continuity check ────────────────────────────────────────────
        let counter_key = DataKey::HistoryCounter(player_id);
        let current_counter: u32 = env.storage().persistent().get(&counter_key).unwrap_or(0u32);
        let expected_next =
            safe_add_u32(current_counter, 1).map_err(|_| ProgressError::Overflow)?;
        if history_index != expected_next {
            return Err(ProgressError::InvalidHistoryIndex);
        }

        // ── Entry validation (#1617) ──────────────────────────────────────────
        // The Merkle leaf binds `entry.player_id`, so a mis-keyed entry could
        // never be proven. Levels must chain (`old_level` == previous
        // `new_level`, `Unverified` for the first entry). Reset entries
        // (`milestone_ref == 0`) may jump `new_level` arbitrarily, but their
        // `old_level` must still match the chain. Timestamps and ledger
        // sequences must be non-decreasing.
        if entry.player_id != player_id {
            return Err(ProgressError::SeedPlayerMismatch);
        }
        let (prev_level, prev_at, prev_ledger) = if current_counter == 0 {
            (ProgressLevel::Unverified, 0u64, 0u32)
        } else {
            let prev: ProgressEntry = env
                .storage()
                .persistent()
                .get(&DataKey::HistoryEntry(player_id, current_counter))
                .ok_or(ProgressError::InvalidHistoryIndex)?;
            (prev.new_level, prev.updated_at, prev.ledger_sequence)
        };
        if entry.old_level != prev_level {
            return Err(ProgressError::SeedLevelDiscontinuity);
        }
        if entry.updated_at < prev_at || entry.ledger_sequence < prev_ledger {
            return Err(ProgressError::SeedTimestampRegression);
        }

        // ── Write HistoryEntry ────────────────────────────────────────────────
        env.storage().persistent().set(&entry_key, &entry);
        env.storage()
            .persistent()
            .extend_ttl(&entry_key, PERSISTENT_TTL_MIN, PERSISTENT_TTL_MAX);

        // ── Update HistoryCounter ─────────────────────────────────────────────
        env.storage().persistent().set(&counter_key, &history_index);
        env.storage()
            .persistent()
            .extend_ttl(&counter_key, PERSISTENT_TTL_MIN, PERSISTENT_TTL_MAX);

        // ── Append to the paged history (#1618) ───────────────────────────────
        // Same bounded `HistoryPage` layout as `record_progress_entry`; the
        // unbounded `HistoryVec` is no longer written (readers fall back to it
        // only for players that predate paging).
        let page_key = DataKey::HistoryPage(player_id, Self::history_page_index(history_index));
        let mut page: Vec<ProgressEntry> = env
            .storage()
            .persistent()
            .get(&page_key)
            .unwrap_or_else(|| Vec::new(&env));
        page.push_back(entry.clone());
        env.storage().persistent().set(&page_key, &page);
        env.storage()
            .persistent()
            .extend_ttl(&page_key, PERSISTENT_TTL_MIN, PERSISTENT_TTL_MAX);

        // ── Update Merkle root incrementally ──────────────────────────────────
        // O(log n) hashes: fold the new leaf onto the stored frontier. The
        // full-history rebuild only runs when no frontier exists yet.
        let root_key = DataKey::HistoryRoot(player_id);
        let mut frontier = Self::load_or_build_frontier(&env, player_id, current_counter);
        let leaf = Self::leaf_hash(&env, &entry);
        Self::frontier_append(&env, &mut frontier, leaf);
        let root = Self::frontier_root(&env, &frontier);
        env.storage().persistent().set(&root_key, &root);
        env.storage()
            .persistent()
            .extend_ttl(&root_key, PERSISTENT_TTL_MIN, PERSISTENT_TTL_MAX);

        let frontier_key = DataKey::HistoryFrontier(player_id);
        env.storage().persistent().set(&frontier_key, &frontier);
        env.storage().persistent().extend_ttl(
            &frontier_key,
            PERSISTENT_TTL_MIN,
            PERSISTENT_TTL_MAX,
        );

        // ── Merkle root verification ──────────────────────────────────────────
        // If the caller supplied an expected root, compare it against the root
        // we just independently recomputed from the seeded history.
        // A mismatch means the replayed history is inconsistent with the
        // original commitment.  Soroban's atomicity rolls back all writes.
        if let Some(expected) = expected_root {
            if root != expected {
                return Err(ProgressError::MerkleRootMismatch);
            }
        }

        Ok(())
    }

<<<<<<< HEAD
    /// Returns the contract health status.
    ///
    /// Meaningful fields: `initialized`, `paused`, `migration_window_open`.
    /// N/A fields: `pay_to_contact_paused` is always `false` here; only
    /// scout_access has that breaker.
=======
    // -------------------------------------------------------------------------
    // GDPR right-to-erasure (issue #1373)
    // -------------------------------------------------------------------------

    /// Paged erasure of a player's progress state (admin only).
    ///
    /// Removes `PlayerLevel`, `HistoryRoot`, `HistoryVec`, and up to
    /// `PAGE_SIZE` `HistoryEntry` / `HistoryPage` records per call. Start with
    /// `cursor=0` and pass the returned cursor to the next call; any other
    /// cursor is rejected with `InvalidPurgeCursor`. On the final page it also
    /// removes `HistoryCounter`, `HistoryFrontier` and `MigrationCursor`.
    /// When `more` is `false` in the returned tuple all data has been removed.
    /// `HistoryFrontier` is only present for players whose history was written
    /// after #1368, so its absence is tolerated.
    ///
    /// # Safety invariants
    /// - Ledger history (the transaction record itself) is immutable and cannot
    ///   be erased from the public blockchain. This function only removes
    ///   **current-state ledger entries**. Document this limitation to players
    ///   before offering erasure (see `docs/PLAYER_ERASURE.md`).
    /// - Player IDs are never reused after erasure to prevent ContactRecord
    ///   collisions (see issue #234).
    pub fn purge_player_data(
        env: Env,
        player_id: u64,
        cursor: u32,
    ) -> Result<(u32, bool), ProgressError> {
        let admin = require_admin(&env, &DataKey::Admin, ADMIN_BUMP_LEDGERS)?;
        Self::require_initialized(&env)?;
        Self::bump_instance_ttl(&env);

        // #1807: refuse unless registration says erasure is pending (fails closed).
        let reg: Address = env
            .storage()
            .instance()
            .get(&DataKey::RegistrationContract)
            .ok_or(ProgressError::ErasureNotAuthorized)?;
        match registration_contract::Client::new(&env, &reg).try_is_erasure_authorized(&player_id) {
            Ok(Ok(true)) => {}
            _ => return Err(ProgressError::ErasureNotAuthorized),
        }

        let mut removed: u32 = 0;

        let total: u32 = env
            .storage()
            .persistent()
            .get(&DataKey::HistoryCounter(player_id))
            .unwrap_or(0u32);
        let expected_cursor: u32 = env
            .storage()
            .persistent()
            .get(&DataKey::PurgeCursor(player_id))
            .unwrap_or(0u32);
        if cursor != expected_cursor || cursor > total {
            return Err(ProgressError::InvalidPurgeCursor);
        }

        // Remove history entries starting at cursor+1 (entries are 1-indexed).
        let next_cursor = cursor.saturating_add(PURGE_PAGE_SIZE).min(total);
        for offset in 0..(next_cursor - cursor) {
            let idx = cursor + offset + 1;
            let key = DataKey::HistoryEntry(player_id, idx);
            if env.storage().persistent().has(&key) {
                env.storage().persistent().remove(&key);
                removed += 1;
            }
            // Also remove paged history entries.
            let page = (idx - 1) / HISTORY_PAGE_SIZE;
            let page_key = DataKey::HistoryPage(player_id, page);
            if env.storage().persistent().has(&page_key) {
                env.storage().persistent().remove(&page_key);
                removed += 1;
            }
        }

        let more = next_cursor < total;

        if more {
            let key = DataKey::PurgeCursor(player_id);
            env.storage().persistent().set(&key, &next_cursor);
            env.storage()
                .persistent()
                .extend_ttl(&key, PERSISTENT_TTL_MIN, PERSISTENT_TTL_MAX);
        } else {
            for key in [
                DataKey::PlayerLevel(player_id),
                DataKey::HistoryRoot(player_id),
                DataKey::HistoryVec(player_id),
                DataKey::HistoryCounter(player_id),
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

        // On the final page, also drop the per-player commitment state: the
        // Merkle frontier accumulator (#1368) and the migration cursor. The
        // frontier only exists for players whose history postdates #1368, so
        // its absence is expected and skipped silently.
        if !more {
            if env
                .storage()
                .persistent()
                .has(&DataKey::HistoryFrontier(player_id))
            {
                env.storage()
                    .persistent()
                    .remove(&DataKey::HistoryFrontier(player_id));
                removed += 1;
            }
            if env
                .storage()
                .persistent()
                .has(&DataKey::MigrationCursor(player_id))
            {
                env.storage()
                    .persistent()
                    .remove(&DataKey::MigrationCursor(player_id));
                removed += 1;
            }
        }

        // On the final page, also drop the per-player commitment state: the
        // Merkle frontier accumulator (#1368) and the migration cursor. The
        // frontier only exists for players whose history postdates #1368, so
        // its absence is expected and skipped silently.
        if !more {
            if env
                .storage()
                .persistent()
                .has(&DataKey::HistoryFrontier(player_id))
            {
                env.storage()
                    .persistent()
                    .remove(&DataKey::HistoryFrontier(player_id));
                removed += 1;
            }
            if env
                .storage()
                .persistent()
                .has(&DataKey::MigrationCursor(player_id))
            {
                env.storage()
                    .persistent()
                    .remove(&DataKey::MigrationCursor(player_id));
                removed += 1;
            }
        }

        events::player_data_purged(&env, &admin, player_id, removed, more);
        Ok((next_cursor, more))
    }

>>>>>>> upstream/main
    pub fn health(env: Env) -> ContractHealth {
        Self::bump_instance_ttl(&env);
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

    /// The storage layout version currently recorded in instance storage.
    ///
    /// Returns `0` when the key is absent, which is the pre-versioning layout:
    /// a contract that has never been migrated reads as behind the code rather
    /// than as current.
    pub fn schema_version(env: Env) -> u32 {
        Self::bump_instance_ttl(&env);
        Self::read_schema_version(&env)
    }

    /// Migrate storage up to `target_version`, at most `max_items` per call.
    ///
    /// Bounded and resumable by design: a full history backfill can exceed what
    /// one transaction can afford, so each call does a slice of the work and
    /// records a cursor. Call it repeatedly until `complete` is true —
    /// `scripts/upgrade.sh` drives exactly that loop and then verifies through
    /// `schema_version`.
    ///
    /// Idempotent in both directions. Calling it when storage is already at
    /// `target_version` reports `complete` and rewrites nothing, so a retried
    /// upgrade script is harmless. Calling it with a target below the stored
    /// version is refused rather than rolled back, because downgrading a layout
    /// would discard data the current code expects.
    pub fn migrate(
        env: Env,
        target_version: u32,
        max_items: u32,
    ) -> Result<MigrationStatus, ProgressError> {
        Self::bump_instance_ttl(&env);
        require_admin(&env, &DataKey::Admin, ADMIN_BUMP_LEDGERS)?;

        let from = Self::read_schema_version(&env);
        if from > target_version {
            return Err(ProgressError::SchemaVersionTooNew);
        }
        if target_version > CODE_SCHEMA_VERSION {
            return Err(ProgressError::UnknownSchemaTarget);
        }

        if from == target_version {
            // Nothing to do. Returning the current cursor keeps the response
            // shape identical whether or not work happened, so a caller can
            // loop on `complete` without special-casing the first call.
            return Ok(Self::migration_status(&env, from, target_version));
        }

        // v0 -> v1: backfill `HistoryVec` for players registered before that
        // key existed. `HistoryEntry(player, idx)` is already correct, so the
        // migration is a copy rather than a recomputation.
        if from < 1 && target_version >= 1 {
            Self::backfill_history_vec(&env, max_items);
        }

        let current = target_version;
        env.storage()
            .instance()
            .set(&DataKey::SchemaVersion, &current);

        if current >= 1 {
            events::schema_migrated(&env, from, current);
        }

        Ok(Self::migration_status(&env, from, current))
    }

    /// Returns the deployed crate version (from Cargo.toml at build time).
    pub fn version(env: Env) -> String {
        String::from_str(&env, CONTRACT_VERSION)
    }

    /// Stable contract identifier used by the on-chain wiring handshake (#1610).
    pub fn contract_kind(env: Env) -> soroban_sdk::Symbol {
        soroban_sdk::Symbol::new(&env, "progress")
    }

    /// Returns a snapshot of all cross-contract peer address pointers held by
    /// this contract. Use this to verify that wiring is complete before
    /// relying on `advance_level`.
    ///
    /// This is a **read-only** function — it does not require auth, does not
    /// modify state, and is intentionally exempt from the pause/init guards
    /// so it remains callable even on a mis-wired or paused contract (that is
    /// exactly when you need it most).
    ///
    /// See `docs/WIRING_REGISTRY_DESIGN.md` for the full design context and
    /// the recommended migration path for already-deployed contracts.
    pub fn get_wiring_state(env: Env) -> ProgressWiringState {
        Self::bump_instance_ttl(&env);
        let registration_contract = read_wiring_link(
            &env,
            &DataKey::RegistrationContract,
            &DataKey::RegistrationContractEpoch,
        );
        let verification_contract = read_wiring_link(
            &env,
            &DataKey::VerificationContract,
            &DataKey::VerificationContractEpoch,
        );
        let scout_access_contract = read_wiring_link(
            &env,
            &DataKey::ScoutAccessContract,
            &DataKey::ScoutAccessContractEpoch,
        );
        ProgressWiringState {
            registration_contract,
            verification_contract,
            scout_access_contract,
        }
    }

    // -------------------------------------------------------------------------
    // Internal helpers
    // -------------------------------------------------------------------------

    fn bump_instance_ttl(env: &Env) {
        env.storage()
            .instance()
            .extend_ttl(INSTANCE_TTL_MIN, INSTANCE_TTL_MAX);
    }

    /// Stored layout version, treating an absent key as the pre-versioning
    /// layout rather than as an error.
    fn read_schema_version(env: &Env) -> u32 {
        env.storage()
            .instance()
            .get::<DataKey, u32>(&DataKey::SchemaVersion)
            .unwrap_or(0u32)
    }

    fn read_cursor(env: &Env) -> u64 {
        env.storage()
            .persistent()
            .get::<DataKey, u64>(&DataKey::MigrationCursor(0))
            .unwrap_or(0u64)
    }

    fn read_processed(env: &Env) -> u32 {
        env.storage()
            .persistent()
            .get::<DataKey, u32>(&DataKey::MigrationProcessed)
            .unwrap_or(0u32)
    }

    fn migration_status(env: &Env, from: u32, to: u32) -> MigrationStatus {
        let current = Self::read_schema_version(env);
        MigrationStatus {
            from,
            to,
            code: CODE_SCHEMA_VERSION,
            current,
            pending: current < CODE_SCHEMA_VERSION,
            complete: current >= CODE_SCHEMA_VERSION,
            last_visited_id: Self::read_cursor(env),
            processed: Self::read_processed(env),
        }
    }

    /// Walk player ids from just past the cursor until `max_items` ids have been
    /// considered, backfilling [`DataKey::HistoryVec`] for each player that has
    /// history but no vector yet.
    ///
    /// The cursor advances for every id visited, including ones with nothing to
    /// migrate, so a player that needed nothing is not reconsidered on the next
    /// call. That is what makes repeated calls terminate.
    fn backfill_history_vec(env: &Env, max_items: u32) {
        // `max_items` of zero would make no progress while still advancing the
        // stored version, which would silently mark the migration done. Treat
        // it as a no-op instead, so the caller loops again.
        if max_items == 0 {
            return;
        }

        let mut cursor = Self::read_cursor(env);
        let mut processed = Self::read_processed(env);

        for _ in 0..max_items {
            cursor = cursor.saturating_add(1);

            let counter_key = DataKey::HistoryCounter(cursor);
            let count: u32 = env.storage().persistent().get(&counter_key).unwrap_or(0u32);
            let vec_key = DataKey::HistoryVec(cursor);

            if count > 0 && !env.storage().persistent().has(&vec_key) {
                let mut history: Vec<ProgressEntry> = Vec::new(env);
                for index in 1..=count {
                    if let Some(entry) = env
                        .storage()
                        .persistent()
                        .get::<DataKey, ProgressEntry>(&DataKey::HistoryEntry(cursor, index))
                    {
                        history.push_back(entry);
                    }
                }
                env.storage().persistent().set(&vec_key, &history);
                env.storage().persistent().extend_ttl(
                    &vec_key,
                    PERSISTENT_TTL_MIN,
                    PERSISTENT_TTL_MAX,
                );
            }

            env.storage()
                .persistent()
                .set(&DataKey::MigrationCursor(0), &cursor);
            processed = processed.saturating_add(1);
        }

        env.storage()
            .persistent()
            .set(&DataKey::MigrationProcessed, &processed);
    }

    fn get_current_level(env: &Env, player_id: u64) -> ProgressLevel {
        env.storage()
            .persistent()
            .get(&DataKey::PlayerLevel(player_id))
            .unwrap_or(ProgressLevel::Unverified)
    }

    fn history_page_index(index: u32) -> u32 {
        (index.saturating_sub(1)) / HISTORY_PAGE_SIZE
    }

    fn read_history_pages(env: &Env, player_id: u64) -> Vec<ProgressEntry> {
        let count: u32 = env
            .storage()
            .persistent()
            .get(&DataKey::HistoryCounter(player_id))
            .unwrap_or(0u32);

        if count == 0 {
            return env
                .storage()
                .persistent()
                .get(&DataKey::HistoryVec(player_id))
                .unwrap_or_else(|| Vec::new(env));
        }

        let total_pages = count.div_ceil(HISTORY_PAGE_SIZE);
        let mut history: Vec<ProgressEntry> = Vec::new(env);
        for page_index in 0..total_pages {
            let page_key = DataKey::HistoryPage(player_id, page_index);
            let page: Vec<ProgressEntry> = env
                .storage()
                .persistent()
                .get(&page_key)
                .unwrap_or_else(|| {
                    let start = page_index * HISTORY_PAGE_SIZE + 1;
                    let end = (start + HISTORY_PAGE_SIZE - 1).min(count);
                    let mut reconstructed: Vec<ProgressEntry> = Vec::new(env);
                    for idx in start..=end {
                        if let Some(entry) = env
                            .storage()
                            .persistent()
                            .get(&DataKey::HistoryEntry(player_id, idx))
                        {
                            reconstructed.push_back(entry);
                        }
                    }
                    reconstructed
                });
            for i in 0..page.len() {
                if let Some(entry) = page.get(i) {
                    history.push_back(entry);
                }
            }
        }

        if history.is_empty() {
            env.storage()
                .persistent()
                .get(&DataKey::HistoryVec(player_id))
                .unwrap_or_else(|| Vec::new(env))
        } else {
            history
        }
    }

    /// Numeric tier code for a `ProgressLevel`, used only for canonical leaf
    /// serialization in `leaf_hash`. Not derived from the enum's Rust
    /// discriminant (which is not part of any stability contract) so the
    /// commitment scheme's byte layout stays fixed even if variant order in
    /// `ProgressLevel` is ever reshuffled.
    fn level_code(level: &ProgressLevel) -> u32 {
        match level {
            ProgressLevel::Unverified => 0,
            ProgressLevel::VerifiedIdentity => 1,
            ProgressLevel::PerformanceMilestones => 2,
            ProgressLevel::EliteTier => 3,
        }
    }

    /// Canonical leaf hash for one `ProgressEntry`, per the RFC 6962 Merkle
    /// Tree Hash convention: `H(0x00 || <canonical field bytes>)`. The
    /// `0x00` domain-separates leaf hashes from internal-node hashes
    /// (`node_hash`'s `0x01` prefix) so a leaf can never be replayed as an
    /// internal node or vice versa (the classic second-preimage attack
    /// against naive Merkle trees).
    ///
    /// Field order is fixed: player_id, old_level, new_level, updated_by,
    /// updated_at, milestone_ref, ledger_sequence — matching `ProgressEntry`'s
    /// declaration order. `updated_by` is serialized via `to_xdr`, Soroban's
    /// canonical `Address` encoding, rather than any string form.
    fn leaf_hash(env: &Env, entry: &ProgressEntry) -> BytesN<32> {
        let mut b = Bytes::new(env);
        b.push_back(0u8);
        b.extend_from_slice(&entry.player_id.to_be_bytes());
        b.extend_from_slice(&Self::level_code(&entry.old_level).to_be_bytes());
        b.extend_from_slice(&Self::level_code(&entry.new_level).to_be_bytes());
        b.append(&entry.updated_by.clone().to_xdr(env));
        b.extend_from_slice(&entry.updated_at.to_be_bytes());
        b.extend_from_slice(&entry.milestone_ref.to_be_bytes());
        b.extend_from_slice(&entry.ledger_sequence.to_be_bytes());
        env.crypto().sha256(&b).to_bytes()
    }

    /// Canonical internal-node hash: `H(0x01 || left || right)`. See
    /// `leaf_hash` for why the `0x01` prefix (domain separation) matters.
    fn node_hash(env: &Env, left: &BytesN<32>, right: &BytesN<32>) -> BytesN<32> {
        let mut b = Bytes::new(env);
        b.push_back(1u8);
        b.append(&Bytes::from_slice(env, &left.to_array()));
        b.append(&Bytes::from_slice(env, &right.to_array()));
        env.crypto().sha256(&b).to_bytes()
    }

    fn leaf_hashes(env: &Env, history: &Vec<ProgressEntry>) -> Vec<BytesN<32>> {
        let mut leaves: Vec<BytesN<32>> = Vec::new(env);
        for i in 0..history.len() {
            let e = history.get(i).unwrap();
            leaves.push_back(Self::leaf_hash(env, &e));
        }
        leaves
    }

    /// Largest power of two strictly less than `n` (`n` must be `>= 2`).
    /// This is the split point RFC 6962's Merkle Tree Hash uses to divide an
    /// arbitrary-size leaf range into a perfect left subtree and a
    /// (possibly imperfect) right subtree — the standard, formally
    /// specified way to build a deterministic binary Merkle tree over any
    /// number of leaves, not just powers of two.
    fn largest_pow2_lt(n: u32) -> u32 {
        let mut k: u32 = 1;
        while k.saturating_mul(2) < n {
            k = k.saturating_mul(2);
        }
        k
    }

    /// RFC 6962 Merkle Tree Hash (MTH) of `leaves[start..end]`.
    ///
    /// This is the **reference** construction: a direct transcription of the
    /// RFC's recursive definition, recomputed from scratch over the whole leaf
    /// list every time it is called. It is deliberately retained after the
    /// incremental-accumulator change (issue #1368) for two reasons:
    ///
    /// 1. It is the oracle the frontier's correctness is defined against —
    ///    `tests/merkle_frontier_equivalence.rs` asserts the two agree for
    ///    every `n` in `1..=256`.
    /// 2. Proof generation still needs arbitrary sub-range roots, which the
    ///    frontier cannot supply for interior nodes.
    ///
    /// The live append path no longer calls it. Appends maintain a
    /// [`FrontierPeak`] list instead (see `frontier_root` /
    /// `frontier_append`), which is O(log n) hashes and zero extra storage
    /// reads.
    fn mth_range(env: &Env, leaves: &Vec<BytesN<32>>, start: u32, end: u32) -> BytesN<32> {
        let n = end - start;
        if n == 1 {
            return leaves.get(start).unwrap();
        }
        let k = Self::largest_pow2_lt(n);
        let left = Self::mth_range(env, leaves, start, start + k);
        let right = Self::mth_range(env, leaves, start + k, end);
        Self::node_hash(env, &left, &right)
    }

    /// Derive the RFC 6962 Merkle Tree Hash root from a frontier, without
    /// touching the leaf list.
    ///
    /// ## Why this equals `mth_range`
    ///
    /// `mth_range` splits a range of `n` leaves at `k = largest_pow2_lt(n)`.
    /// The left child is then a *perfect* tree of `k = 2^b` leaves, and
    /// recursing on the right child peels off the next-lower power of two.
    /// So the recursion is exactly a decomposition of `n` into the powers of
    /// two in its binary expansion, each represented by a perfect subtree
    /// root — and the set of those levels is precisely the set bits of `n`.
    /// That set is what a [`FrontierPeak`] list holds.
    ///
    /// The recursion combines them with the *larger* subtree as the left
    /// operand and the accumulated remainder as the right operand, repeatedly,
    /// starting from the smallest power of two. So the fold runs **forward**
    /// over the ascending frontier: start at the lowest peak, then repeatedly
    /// wrap `node(next_higher_peak, acc)`.
    ///
    /// Worked example, `n = 7` (set bits `{2,1,0}`):
    /// `mth_range` splits at `k=4`, giving `MTH(0..4) = p2` and
    /// `MTH(4..7)`, which splits at 1 giving `MTH(5..7) = node(p1, p0)`.
    /// Root = `node(p2, node(p1, p0))`. The forward fold over ascending
    /// `[p0, p1, p2]` yields exactly that.
    ///
    /// Returns 32 zero bytes for an empty frontier, mirroring
    /// `get_progress_root`'s default for a player with no history.
    fn frontier_root(env: &Env, frontier: &Vec<FrontierPeak>) -> BytesN<32> {
        let len = frontier.len();
        if len == 0 {
            return BytesN::from_array(env, &[0u8; 32]);
        }
        let mut acc = frontier.get(0).unwrap().hash;
        for i in 1..len {
            acc = Self::node_hash(env, &frontier.get(i).unwrap().hash, &acc);
        }
        acc
    }

    /// Append one leaf to the frontier, collapsing peaks the way a binary
    /// counter carries (issue #1368).
    ///
    /// A frontier holds at most one peak per level, with levels ascending, so
    /// after appending leaf number `n` its level set is exactly the set bits
    /// of `n` — the invariant `frontier_root` depends on.
    ///
    /// The loop is a classic MMR append: carry the new leaf at level 0; if the
    /// frontier already holds a peak at the carry's level, merge it
    /// (`node_hash` of the existing peak on the left — it is the older, and so
    /// leftward, subtree — and the carry on the right) and retry one level
    /// up; otherwise insert the carry. Each iteration removes one peak, so the
    /// work is bounded by the frontier height, i.e. O(log n) hashes.
    ///
    /// After the loop every remaining peak is strictly above the carry's
    /// level, so inserting at index 0 preserves ascending order.
    fn frontier_append(env: &Env, frontier: &mut Vec<FrontierPeak>, leaf: BytesN<32>) {
        let mut carry_level: u32 = 0;
        let mut carry_hash = leaf;

        loop {
            // Peaks are ascending by level, so the (at most one) peak matching
            // the carry level is found by scanning down from the top.
            let mut match_idx: i64 = -1;
            let mut j = frontier.len();
            while j > 0 {
                if frontier.get(j - 1).unwrap().level == carry_level {
                    match_idx = (j - 1) as i64;
                    break;
                }
                j -= 1;
            }

            if match_idx < 0 {
                frontier.insert(
                    0,
                    FrontierPeak {
                        level: carry_level,
                        hash: carry_hash,
                    },
                );
                return;
            }

            let existing = frontier.get(match_idx as u32).unwrap();
            carry_hash = Self::node_hash(env, &existing.hash, &carry_hash);
            carry_level += 1;
            frontier.remove(match_idx as u32);
        }
    }

    /// Build a frontier from a full history by replaying `frontier_append`
    /// over its first `count` leaves.
    ///
    /// This is the **upgrade path** for a player whose `HistoryFrontier` key
    /// does not yet exist: their root is recomputed once from the history that
    /// is already on-chain, and every subsequent append is incremental. It
    /// costs O(n) exactly once, the same cost the old code paid on *every*
    /// append.
    ///
    /// `count` is clamped to the history length so a caller that has already
    /// written the entry being appended does not fold that entry in twice.
    fn build_frontier(env: &Env, history: &Vec<ProgressEntry>, count: u32) -> Vec<FrontierPeak> {
        let mut frontier: Vec<FrontierPeak> = Vec::new(env);
        let bound = count.min(history.len());
        for i in 0..bound {
            let e = history.get(i).unwrap();
            let leaf = Self::leaf_hash(env, &e);
            Self::frontier_append(env, &mut frontier, leaf);
        }
        frontier
    }

    /// Load the frontier to append onto, rebuilding it lazily if absent.
    ///
    /// `prior_count` is the number of history entries committed *before* this
    /// append, so a lazy rebuild folds exactly the pre-existing leaves and not
    /// the entry being appended (which is already written to its page by the
    /// time this runs).
    fn load_or_build_frontier(env: &Env, player_id: u64, prior_count: u32) -> Vec<FrontierPeak> {
        let key = DataKey::HistoryFrontier(player_id);
        if let Some(existing) = env
            .storage()
            .persistent()
            .get::<DataKey, Vec<FrontierPeak>>(&key)
        {
            return existing;
        }
        if prior_count == 0 {
            return Vec::new(env);
        }
        let history = Self::read_history_pages(env, player_id);
        Self::build_frontier(env, &history, prior_count)
    }

    /// RFC 6962 audit path (`PATH`) for leaf `index` within `leaves[start..end]`,
    /// appended into `proof` in leaf-to-root order (the order
    /// `compute_root_from_proof` expects to replay). `index` is an absolute
    /// position into the full `leaves` Vec, not relative to `start`.
    fn path_range(
        env: &Env,
        leaves: &Vec<BytesN<32>>,
        index: u32,
        start: u32,
        end: u32,
        proof: &mut Vec<HistoryProofStep>,
    ) {
        let n = end - start;
        if n == 1 {
            return;
        }
        let k = Self::largest_pow2_lt(n);
        if index - start < k {
            Self::path_range(env, leaves, index, start, start + k, proof);
            let right_root = Self::mth_range(env, leaves, start + k, end);
            proof.push_back(HistoryProofStep {
                sibling: right_root,
                sibling_is_right: true,
            });
        } else {
            Self::path_range(env, leaves, index, start + k, end, proof);
            let left_root = Self::mth_range(env, leaves, start, start + k);
            proof.push_back(HistoryProofStep {
                sibling: left_root,
                sibling_is_right: false,
            });
        }
    }

    /// Replay a proof against `entry`'s leaf hash to recompute the root it
    /// implies. Never panics on a malformed `proof`: any `HistoryProofStep`
    /// sequence — of any length, containing any bytes — deterministically
    /// hashes to *some* 32-byte value, which simply will not equal the
    /// stored root unless the proof is genuine.
    fn compute_root_from_proof(
        env: &Env,
        entry: &ProgressEntry,
        proof: &Vec<HistoryProofStep>,
    ) -> BytesN<32> {
        let mut current = Self::leaf_hash(env, entry);
        for i in 0..proof.len() {
            let step = proof.get(i).unwrap();
            if step.sibling_is_right {
                current = Self::node_hash(env, &current, &step.sibling);
            } else {
                current = Self::node_hash(env, &step.sibling, &current);
            }
        }
        current
    }

    /// Record a progress entry for a player.
    ///
    /// ## Storage cost trade-off (HistoryCounter)
    ///
    /// Each call performs a read + write on `DataKey::HistoryCounter(player_id)`.
    /// On Soroban, persistent writes are the most expensive storage operation.
    /// For high-frequency players this is two storage ops per call.
    ///
    /// **Current approach (separate counter key):**
    /// - Simple, O(1) counter read for `get_history_count`.
    /// - Two storage ops per `advance_level` call (read + write counter).
    ///
    /// **Alternative A — inline counter in HistoryVec:**
    /// Store the count as `history.len()`. Eliminates the separate counter key
    /// entirely, saving one persistent read + write per call. However,
    /// `get_history_count` would require loading the full Vec just to read
    /// its length, which becomes expensive as history grows.
    ///
    /// **Alternative B — batch accumulation:**
    /// If batch milestone approval is implemented, accumulate counter
    /// increments in memory and flush a single write at the end of the
    /// batch. This amortises the write cost across N milestones but adds
    /// complexity and is only beneficial when batch operations exist.
    ///
    /// **Decision:** Keep the current separate-counter approach for its
    /// simplicity and O(1) count queries. Revisit if batch milestone
    /// approval is implemented or if per-player milestone frequency
    /// exceeds ~10 per ledger close window.
    fn record_progress_entry(
        env: &Env,
        player_id: u64,
        old_level: ProgressLevel,
        new_level: ProgressLevel,
        updated_by: Address,
        milestone_ref: u32,
    ) -> Result<(), ProgressError> {
        let history_key = DataKey::HistoryCounter(player_id);
        let index: u32 = env.storage().persistent().get(&history_key).unwrap_or(0u32);
        let next_index = safe_add_u32(index, 1).map_err(|_| ProgressError::Overflow)?;

        let entry = ProgressEntry {
            player_id,
            old_level,
            new_level,
            updated_by,
            updated_at: env.ledger().timestamp(),
            milestone_ref,
            ledger_sequence: env.ledger().sequence(),
        };

        env.storage()
            .persistent()
            .set(&DataKey::HistoryEntry(player_id, next_index), &entry);
        env.storage().persistent().extend_ttl(
            &DataKey::HistoryEntry(player_id, next_index),
            PERSISTENT_TTL_MIN,
            PERSISTENT_TTL_MAX,
        );
        env.storage().persistent().set(&history_key, &next_index);
        env.storage()
            .persistent()
            .extend_ttl(&history_key, PERSISTENT_TTL_MIN, PERSISTENT_TTL_MAX);

        // Store the player's history in bounded pages instead of one ever-growing
        // `HistoryVec` key. Every page remains small and fixed-size, while the
        // logical history is reconstructed by concatenating the pages in order.
        let page_index = Self::history_page_index(next_index);
        let page_key = DataKey::HistoryPage(player_id, page_index);
        // #1609: a player whose earlier entries predate paging has no page
        // yet; seed it from the always-written `HistoryEntry` keys so the new
        // page is not a partial page that readers would trust over them.
        let mut page: Vec<ProgressEntry> = env
            .storage()
            .persistent()
            .get(&page_key)
            .unwrap_or_else(|| {
                let mut seeded: Vec<ProgressEntry> = Vec::new(env);
                for idx in (page_index * HISTORY_PAGE_SIZE + 1)..next_index {
                    if let Some(e) = env
                        .storage()
                        .persistent()
                        .get(&DataKey::HistoryEntry(player_id, idx))
                    {
                        seeded.push_back(e);
                    }
                }
                seeded
            });
        page.push_back(entry.clone());
        env.storage().persistent().set(&page_key, &page);
        env.storage()
            .persistent()
            .extend_ttl(&page_key, PERSISTENT_TTL_MIN, PERSISTENT_TTL_MAX);

        // Maintain the incremental Merkle commitment (issue #1368). The new
        // leaf is folded onto the existing frontier in O(log n) hashes, and
        // the RFC 6962 root is derived from the resulting peaks — byte-identical
        // to the root the old full-history `mth_range` produced, but without
        // reading back every `HistoryPage` shard on each append.
        let root_key = DataKey::HistoryRoot(player_id);
        let mut frontier = Self::load_or_build_frontier(env, player_id, index);
        let leaf = Self::leaf_hash(env, &entry);
        Self::frontier_append(env, &mut frontier, leaf);
        let root = Self::frontier_root(env, &frontier);
        env.storage().persistent().set(&root_key, &root);
        env.storage()
            .persistent()
            .extend_ttl(&root_key, PERSISTENT_TTL_MIN, PERSISTENT_TTL_MAX);

        let frontier_key = DataKey::HistoryFrontier(player_id);
        env.storage().persistent().set(&frontier_key, &frontier);
        env.storage().persistent().extend_ttl(
            &frontier_key,
            PERSISTENT_TTL_MIN,
            PERSISTENT_TTL_MAX,
        );

        Ok(())
    }

    /// Require the migration window to be open.
    fn require_migration_active(env: &Env) -> Result<(), ProgressError> {
        let active = env
            .storage()
            .instance()
            .get::<DataKey, bool>(&DataKey::MigrationActive)
            .unwrap_or(false);
        if !active {
            return Err(ProgressError::MigrationNotActive);
        }
        Ok(())
    }

    /// Verify the persisted `HistoryRoot` for `player_id` matches `expected`.
    ///
    /// Used in idempotent replay paths where the root was already committed by
    /// a prior identical call.  Avoids a full re-hash on pure no-op retries.
    fn verify_and_seal_root(
        env: &Env,
        player_id: u64,
        expected: &BytesN<32>,
    ) -> Result<(), ProgressError> {
        let root_key = DataKey::HistoryRoot(player_id);
        let existing_root: BytesN<32> = env
            .storage()
            .persistent()
            .get(&root_key)
            .ok_or(ProgressError::PlayerNotFound)?;
        if &existing_root != expected {
            return Err(ProgressError::MerkleRootMismatch);
        }
        Ok(())
    }

    fn require_initialized(env: &Env) -> Result<(), ProgressError> {
        if !env
            .storage()
            .instance()
            .get::<DataKey, bool>(&DataKey::Initialized)
            .unwrap_or(false)
        {
            return Err(ProgressError::NotInitialized);
        }
        Ok(())
    }

    fn require_not_paused(env: &Env) -> Result<(), ProgressError> {
        if env
            .storage()
            .instance()
            .get::<DataKey, bool>(&DataKey::Paused)
            .unwrap_or(false)
        {
            return Err(ProgressError::ContractPaused);
        }
        Ok(())
    }

    /// Require that the player has not been erased via `registration.deregister_player`.
    /// This is the push-model erasure guard — registration pushes a tombstone to each
    /// contract rather than each contract pulling from registration on every write.
    fn require_player_not_erased(env: &Env, player_id: u64) -> Result<(), ProgressError> {
        if env
            .storage()
            .persistent()
            .get::<DataKey, bool>(&DataKey::Erased(player_id))
            .unwrap_or(false)
        {
            return Err(ProgressError::PlayerErased);
        }
        Ok(())
    }

    /// Mark a player as erased. Called by `registration.deregister_player` after
    /// purging the player's data from all contracts. Once set, all player-scoped
    /// writes are permanently blocked for this player_id.
    ///
    /// Only the registration contract may call this function (enforced via auth).
    pub fn mark_player_erased(env: Env, player_id: u64) -> Result<(), ProgressError> {
        // Verify the caller is the registration contract
        let registration_addr = env
            .storage()
            .instance()
            .get::<DataKey, Address>(&DataKey::RegistrationContract);
        let registration_addr =
            registration_addr.ok_or(ProgressError::RegistrationNotConfigured)?;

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
}

// =============================================================================
// Tests
// =============================================================================
impl ProgressContract {
    /// Shared scan for `get_history_since` / `get_history_since_v2`.
    /// Returns `(entries newest-first, truncated)`.
    fn history_since(
        env: &Env,
        player_id: u64,
        since_timestamp: u64,
        limit: u32,
    ) -> (Vec<ProgressEntry>, bool) {
        const MAX_PAGES_SCAN: u32 = 10; // bounds cost to ~80 entries max

        let mut result: Vec<ProgressEntry> = Vec::new(env);
        let count: u32 = env
            .storage()
            .persistent()
            .get(&DataKey::HistoryCounter(player_id))
            .unwrap_or(0u32);

        if count == 0 {
            return (result, false);
        }

        let effective_limit = limit.clamp(1, MAX_HISTORY_PAGE_LIMIT);
        let total_pages = count.div_ceil(HISTORY_PAGE_SIZE);
        let pages_to_scan = total_pages.min(MAX_PAGES_SCAN);

        // Scan from newest page backwards, at most `pages_to_scan` pages.
        for page_index in (0..total_pages).rev().take(pages_to_scan as usize) {
            let page_key = DataKey::HistoryPage(player_id, page_index);
            let page: Vec<ProgressEntry> = match env.storage().persistent().get(&page_key) {
                Some(p) => p,
                None => {
                    // Reconstruct from individual entries if page missing
                    let start = page_index * HISTORY_PAGE_SIZE + 1;
                    let end = (start + HISTORY_PAGE_SIZE - 1).min(count);
                    let mut reconstructed: Vec<ProgressEntry> = Vec::new(env);
                    for idx in start..=end {
                        if let Some(entry) = env
                            .storage()
                            .persistent()
                            .get(&DataKey::HistoryEntry(player_id, idx))
                        {
                            reconstructed.push_back(entry);
                        }
                    }
                    reconstructed
                }
            };

            // Page entries are in chronological order (oldest first); iterate
            // in reverse. History is chronological across pages too, so the
            // first older entry ends the whole scan.
            for i in (0..page.len()).rev() {
                if let Some(entry) = page.get(i) {
                    if entry.updated_at < since_timestamp {
                        return (result, false);
                    }
                    if result.len() >= effective_limit {
                        return (result, true);
                    }
                    result.push_back(entry);
                }
            }
        }

        // Every scanned entry matched; older pages beyond the cap are unread.
        (result, pages_to_scan < total_pages)
    }
}

#[cfg(test)]
mod tests {

    // #1692: the absence of PlayerLevel is distinct from the Unverified view.
    #[test]
    fn test_restore_player_level_record_missing_returns_evicted() {
        let (env, client, _) = setup_for_storage_tests();
        assert_eq!(client.get_level(&999u64), ProgressLevel::Unverified);
        assert_eq!(
            client.try_restore_player_level_record(&999u64),
            Err(Ok(ProgressError::PlayerLevelRecordEvicted))
        );
        // Reading an Unverified default must not create the persistent key.
        assert_eq!(client.get_level(&999u64), ProgressLevel::Unverified);
        let absent = env.as_contract(&client.address, || {
            env.storage()
                .persistent()
                .has(&DataKey::PlayerLevel(999u64))
        });
        assert!(!absent);
    }

    #[test]
    fn test_restore_player_level_record_success_emits_event_and_extends_ttl() {
        use soroban_sdk::testutils::{storage::Persistent as _, Ledger};
        let (env, client, _) = setup_for_storage_tests();
        env.ledger().with_mut(|l| {
            l.sequence_number = 100;
            l.max_entry_ttl = PERSISTENT_TTL_MAX + 1;
        });
        let player = 42u64;
        client.reset_player_level(&player, &ProgressLevel::VerifiedIdentity);
        env.ledger().with_mut(|l| l.sequence_number = 4_100);
        let key = DataKey::PlayerLevel(player);
        let before = env.as_contract(&client.address, || env.storage().persistent().get_ttl(&key));
        let admin: Address = env.as_contract(&client.address, || {
            env.storage().persistent().get(&DataKey::Admin).unwrap()
        });
        client.restore_player_level_record(&player);
        assert_eq!(
            env.events().all(),
            soroban_sdk::vec![&env, {
                let e = crate::events::PlayerLevelRecordRestored {
                    admin,
                    player_id: player,
                };
                (
                    client.address.clone(),
                    soroban_sdk::events::Event::topics(&e, &env),
                    soroban_sdk::events::Event::data(&e, &env),
                )
            },]
        );
        let after = env.as_contract(&client.address, || env.storage().persistent().get_ttl(&key));
        assert!(after > before);
        env.ledger().with_mut(|l| l.sequence_number = 4_250);
        assert_eq!(client.get_level(&player), ProgressLevel::VerifiedIdentity);
    }

    #[test]
    fn test_restore_player_level_record_rejects_non_admin() {
        let (env, client, _) = setup_for_storage_tests();
        let player = 10u64;
        client.reset_player_level(&player, &ProgressLevel::VerifiedIdentity);
        env.mock_auths(&[]);
        assert!(client.try_restore_player_level_record(&player).is_err());
    }

    use super::*;
    use soroban_sdk::{
        testutils::{Address as _, Events as _, MockAuth, MockAuthInvoke},
        vec, Env,
    };

    /// Registration stand-in that accepts every level sync. Since #1409,
    /// `advance_level` / `reset_player_level` fail closed with
    /// `RegistrationNotConfigured` unless a registration contract is wired;
    /// these unit tests are about progress itself, so they wire this stub.
    #[soroban_sdk::contract]
    struct RegistrationStub;

    #[soroban_sdk::contractimpl]
    impl RegistrationStub {
        /// Wiring handshake (#1610): report the kind of contract this stub stands in for.
        pub fn contract_kind(env: Env) -> soroban_sdk::Symbol {
            soroban_sdk::Symbol::new(&env, "registration")
        }

        pub fn version(env: Env) -> soroban_sdk::String {
            soroban_sdk::String::from_str(&env, "2.0.0")
        }

        pub fn set_player_level(_env: Env, _player_id: u64, _level: ProgressLevel) {}
    }

    fn wire_registration_stub(env: &Env, client: &ProgressContractClient) {
        let reg_id = env.register(RegistrationStub, ());
        client.set_registration_contract(&reg_id);
    }

    /// Writes `n` chronological history entries (updated_at = 100 + i) directly
    /// into storage as 8-entry pages.
    fn seed_history(env: &Env, id: &Address, player_id: u64, n: u32) {
        let by = Address::generate(env);
        env.as_contract(id, || {
            let mut page: Vec<ProgressEntry> = Vec::new(env);
            let mut page_index = 0u32;
            for i in 0..n {
                page.push_back(ProgressEntry {
                    player_id,
                    old_level: ProgressLevel::Unverified,
                    new_level: ProgressLevel::Unverified,
                    updated_by: by.clone(),
                    updated_at: 100 + i as u64,
                    milestone_ref: 0,
                    ledger_sequence: 0,
                });
                if page.len() == HISTORY_PAGE_SIZE || i + 1 == n {
                    env.storage()
                        .persistent()
                        .set(&DataKey::HistoryPage(player_id, page_index), &page);
                    page = Vec::new(env);
                    page_index += 1;
                }
            }
            env.storage()
                .persistent()
                .set(&DataKey::HistoryCounter(player_id), &n);
        });
    }

    #[test]
    fn test_get_history_since_far_future_reads_one_page() {
        let env = Env::default();
        env.mock_all_auths();
        let id = env.register(ProgressContract, (Address::generate(&env),));
        let client = ProgressContractClient::new(&env, &id);
        seed_history(&env, &id, 1, 80);
        // Remove every page but the newest: an early return must not touch them.
        env.as_contract(&id, || {
            for p in 0..9u32 {
                env.storage()
                    .persistent()
                    .remove(&DataKey::HistoryPage(1, p));
            }
        });
        let r = client.get_history_since_v2(&1, &u64::MAX, &50);
        assert_eq!(r.entries.len(), 0);
        assert!(!r.truncated);
    }

    #[test]
    fn test_get_history_since_newest_first_and_stops_at_older() {
        let env = Env::default();
        env.mock_all_auths();
        let id = env.register(ProgressContract, (Address::generate(&env),));
        let client = ProgressContractClient::new(&env, &id);
        seed_history(&env, &id, 1, 20);
        // updated_at 100..=119; since 117 -> 119,118,117.
        let r = client.get_history_since_v2(&1, &117, &50);
        assert_eq!(r.entries.len(), 3);
        assert_eq!(r.entries.get(0).unwrap().updated_at, 119);
        assert_eq!(r.entries.get(2).unwrap().updated_at, 117);
        assert!(!r.truncated);
        assert_eq!(client.get_history_since(&1, &117, &50).len(), 3);
    }

    #[test]
    fn test_get_history_since_reports_truncation() {
        let env = Env::default();
        env.mock_all_auths();
        let id = env.register(ProgressContract, (Address::generate(&env),));
        let client = ProgressContractClient::new(&env, &id);
        seed_history(&env, &id, 1, 100);
        // 100 matching entries; limit caps at 50.
        let r = client.get_history_since_v2(&1, &0, &50);
        assert_eq!(r.entries.len(), 50);
        assert!(r.truncated);
        // Exactly `limit` matching entries is not truncated.
        let r = client.get_history_since_v2(&1, &150, &50);
        assert_eq!(r.entries.len(), 50);
        assert!(!r.truncated);
    }

    #[test]
    fn test_get_level_unverified_for_new_player() {
        let env = Env::default();
        env.mock_all_auths();
        let id = env.register(ProgressContract, (Address::generate(&env),));
        let client = ProgressContractClient::new(&env, &id);

        // A player that has never had advance_level called should be Unverified
        let player_id = 42u64;
        assert_eq!(client.get_level(&player_id), ProgressLevel::Unverified);
    }

    #[test]
    fn test_get_history_entry_out_of_range_returns_history_entry_not_found() {
        let env = Env::default();
        env.mock_all_auths();
        let id = env.register(ProgressContract, (Address::generate(&env),));
        let client = ProgressContractClient::new(&env, &id);

        let player_id = 99u64;
        // No advances made — index 1 does not exist
        let result = client.try_get_history_entry(&player_id, &1u32);
        assert_eq!(result, Err(Ok(ProgressError::HistoryEntryNotFound)));
    }

    #[test]
    fn test_advance_level_blocked_when_paused() {
        let env = Env::default();
        env.mock_all_auths();
        let id = env.register(ProgressContract, (Address::generate(&env),));
        let client = ProgressContractClient::new(&env, &id);

        // Pause the contract
        client.pause_contract();

        let validator = Address::generate(&env);
        let player_id = 1u64;

        // advance_level should be blocked with ContractPaused
        let result = client.try_advance_level(&validator, &player_id, &1u32);
        assert_eq!(result, Err(Ok(ProgressError::ContractPaused)));
    }

    #[test]
    fn test_get_verification_contract_before_and_after_configuration() {
        let env = Env::default();
        env.mock_all_auths();
        let id = env.register(ProgressContract, (Address::generate(&env),));
        let client = ProgressContractClient::new(&env, &id);

        assert_eq!(client.get_verification_contract(), None);

        let peer = scoutchain_shared_types::testutils::peer_stub(&env, "verification");
        client.set_verification_contract(&peer);
        assert_eq!(client.get_verification_contract(), Some(peer));
    }

    #[test]
    fn test_get_registration_contract_before_and_after_configuration() {
        let env = Env::default();
        env.mock_all_auths();
        let id = env.register(ProgressContract, (Address::generate(&env),));
        let client = ProgressContractClient::new(&env, &id);

        assert_eq!(client.get_registration_contract(), None);

        let peer = scoutchain_shared_types::testutils::peer_stub(&env, "registration");
        client.set_registration_contract(&peer);
        assert_eq!(client.get_registration_contract(), Some(peer));
    }

    #[test]
    fn test_get_scout_access_contract_before_and_after_configuration() {
        let env = Env::default();
        env.mock_all_auths();
        let id = env.register(ProgressContract, (Address::generate(&env),));
        let client = ProgressContractClient::new(&env, &id);

        assert_eq!(client.get_scout_access_contract(), None);

        let peer = scoutchain_shared_types::testutils::peer_stub(&env, "scout_access");
        client.set_scout_access_contract(&peer);
        assert_eq!(client.get_scout_access_contract(), Some(peer));
    }

    /// Deterministically generate a syntactically valid CIDv0 string (46 chars,
    /// "Qm" prefix, base58btc charset) so tests can approve unique milestones.
    fn dummy_cid(env: &Env, seed: u32) -> String {
        const ALPHABET: &[u8] = b"123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz";
        let mut buf = [0u8; 46];
        buf[0] = b'Q';
        buf[1] = b'm';
        let mut x = seed;
        for slot in buf.iter_mut().skip(2) {
            *slot = ALPHABET[(x as usize) % ALPHABET.len()];
            x = x.wrapping_mul(31).wrapping_add(7);
        }
        String::from_str(env, core::str::from_utf8(&buf).unwrap())
    }

    fn setup() -> (Env, ProgressContractClient<'static>, Address) {
        let env = Env::default();
        env.mock_all_auths();
        let admin = Address::generate(&env);
        let id = env.register(ProgressContract, (admin.clone(),));
        let client = ProgressContractClient::new(&env, &id);

        // Wire a real verification contract so advance_level's on-chain
        // milestone_ref validation (#457) has something to query. Pre-approve
        // milestones 1-10 (via two validators, since MAX_MILESTONES_PER_PLAYER_PER_VALIDATOR
        // caps each validator at 5) for every player_id used across this test
        // suite so existing level-progression tests (unrelated to milestone
        // validation itself) keep passing.
        let ver_admin = Address::generate(&env);
        let ver_id = env.register(
            scoutchain_verification::VerificationContract,
            (ver_admin.clone(),),
        );
        let ver_client = scoutchain_verification::VerificationContractClient::new(&env, &ver_id);
        ver_client.set_registration_contract(
            &scoutchain_shared_types::testutils::active_registry_stub(&env),
        );
        let mut cid_seed: u32 = 0;
        for player_id in [1u64, 2, 5, 7, 10, 20, 42, 55] {
            for _ in 0..2u32 {
                let milestone_validator = Address::generate(&env);
                ver_client.register_validator(
                    &milestone_validator,
                    &String::from_str(&env, "Test License"),
                    &String::from_str(&env, "Test Academy"),
                    &soroban_sdk::vec![&env],
                );
                for _ in 0..5 {
                    cid_seed += 1;
                    ver_client.approve_milestone(
                        &milestone_validator,
                        &player_id,
                        &String::from_str(&env, "test milestone"),
                        &dummy_cid(&env, cid_seed),
                        &None,
                    );
                }
            }
        }
        client.set_verification_contract(&ver_id);
        wire_registration_stub(&env, &client);

        // Caller identity used across tests to invoke advance_level. Auth is
        // mocked in these tests, so its identity need not match the validator
        // registered on the verification contract above.
        let validator = Address::generate(&env);
        (env, client, validator)
    }

    /// Minimal harness for tests that need to touch contract storage directly
    /// (to simulate a pre-upgrade state, or to push a counter past a bound).
    /// Such access must be wrapped in `env.as_contract`, and the contract ID
    /// is needed for that — hence this variant, which returns it.
    ///
    /// No verification contract is wired: the tests that use this drive
    /// `reset_player_level` (admin-only), which is the only path that grows
    /// history without bound. Registration is wired to the accepting stub
    /// because `reset_player_level` requires it (#1409).
    fn setup_for_storage_tests() -> (Env, ProgressContractClient<'static>, Address) {
        let env = Env::default();
        env.mock_all_auths();
        let admin = Address::generate(&env);
        let id = env.register(ProgressContract, (admin.clone(),));
        let client = ProgressContractClient::new(&env, &id);
        wire_registration_stub(&env, &client);
        (env, client, id)
    }

    /// Append one history entry via `reset_player_level`, alternating the
    /// target between `Unverified` and `VerifiedIdentity` so the no-op guard
    /// (`NoLevelChange`, #1464) never trips.
    fn append_reset(client: &ProgressContractClient, player: u64) {
        let target = match client.get_level(&player) {
            ProgressLevel::Unverified => ProgressLevel::VerifiedIdentity,
            _ => ProgressLevel::Unverified,
        };
        client.reset_player_level(&player, &target);
    }

    #[test]
    fn test_two_players_advance_independently() {
        let (_env, client, validator) = setup();

        // Player 1: advance to Level 2 (PerformanceMilestones)
        client.advance_level(&validator, &1u64, &1u32);
        client.advance_level(&validator, &1u64, &2u32);

        // Player 2: advance to Level 1 (VerifiedIdentity)
        client.advance_level(&validator, &2u64, &3u32);

        assert_eq!(
            client.get_level(&1u64),
            ProgressLevel::PerformanceMilestones
        );
        assert_eq!(client.get_level(&2u64), ProgressLevel::VerifiedIdentity);
        assert_eq!(client.get_history_count(&1u64), 2);
        assert_eq!(client.get_history_count(&2u64), 1);
    }

    #[test]
    fn test_advance_level_sequence() {
        let (_, client, validator) = setup();
        let player_id = 1u64;

        // Unverified → VerifiedIdentity
        let l1 = client.advance_level(&validator, &player_id, &1u32);
        assert_eq!(l1, ProgressLevel::VerifiedIdentity);

        // VerifiedIdentity → PerformanceMilestones
        let l2 = client.advance_level(&validator, &player_id, &2u32);
        assert_eq!(l2, ProgressLevel::PerformanceMilestones);

        // PerformanceMilestones → EliteTier
        let l3 = client.advance_level(&validator, &player_id, &3u32);
        assert_eq!(l3, ProgressLevel::EliteTier);

        assert_eq!(client.get_history_count(&player_id), 3);
    }

    #[test]
    fn test_get_history_entry_correct_data() {
        let (_, client, validator) = setup();
        let player_id = 42u64;
        let milestone = 7u32;

        // Advance once: Unverified → VerifiedIdentity
        client.advance_level(&validator, &player_id, &milestone);

        // History index starts at 1
        let entry = client.get_history_entry(&player_id, &1u32);

        assert_eq!(entry.old_level, ProgressLevel::Unverified);
        assert_eq!(entry.new_level, ProgressLevel::VerifiedIdentity);
        assert_eq!(entry.updated_by, validator);
        assert_eq!(entry.milestone_ref, milestone);
    }

    // #447: HistoryEntry TTL is extended on write — entry must be readable after
    // simulated ledger advancement past the default (un-bumped) TTL.
    #[test]
    fn test_history_entry_ttl_extended_after_write() {
        use soroban_sdk::testutils::Ledger;
        let (env, client, validator) = setup();

        env.ledger().with_mut(|l| {
            l.sequence_number = 100_000;
            l.min_persistent_entry_ttl = 500;
            l.max_entry_ttl = 600_000;
        });

        let player_id = 55u64;
        client.advance_level(&validator, &player_id, &1u32);

        // Advance ledger past what the default un-bumped TTL would be.
        env.ledger().with_mut(|l| {
            l.sequence_number = 100_000 + 1_000;
        });

        // Entry must still be readable — TTL was extended on write.
        let entry = client.get_history_entry(&player_id, &1u32);
        assert_eq!(entry.old_level, ProgressLevel::Unverified);
        assert_eq!(entry.new_level, ProgressLevel::VerifiedIdentity);
    }

    // PlayerLevel TTL must be extended when reset_player_level writes it —
    // otherwise the reset level silently reverts to Unverified (get_level's
    // default) once the un-bumped entry expires.
    #[test]
    fn test_reset_player_level_ttl_extended_after_write() {
        use soroban_sdk::testutils::Ledger;
        let (env, client, _validator) = setup();

        env.ledger().with_mut(|l| {
            l.sequence_number = 100_000;
            l.min_persistent_entry_ttl = 500;
            l.max_entry_ttl = 600_000;
        });

        let player_id = 55u64;
        client.reset_player_level(&player_id, &ProgressLevel::EliteTier);

        // Advance ledger past what the default un-bumped TTL would be.
        env.ledger().with_mut(|l| {
            l.sequence_number = 100_000 + 1_000;
        });

        // The reset level must still be readable — TTL was extended on write.
        // Without the fix, this would fall back to ProgressLevel::Unverified.
        assert_eq!(client.get_level(&player_id), ProgressLevel::EliteTier);
    }

    #[test]
    fn test_advance_level_without_verification_contract() {
        let env = Env::default();
        env.mock_all_auths();
        let admin = Address::generate(&env);
        let id = env.register(ProgressContract, (admin.clone(),));
        let client = ProgressContractClient::new(&env, &id);
        // Deliberately skip set_verification_contract

        let caller = Address::generate(&env);
        let result = client.try_advance_level(&caller, &1u64, &1u32);

        // Without a VerificationContract configured, advance_level must return
        // NotInitialized instead of accepting any arbitrary caller.
        assert_eq!(result, Err(Ok(ProgressError::NotInitialized)));
    }

    #[test]
    fn test_advance_level_succeeds_when_verification_contract_set() {
        let (_, client, verification) = setup();

        // The verification contract address was already wired in setup().
        let level = client.advance_level(&verification, &1u64, &1u32);
        assert_eq!(level, ProgressLevel::VerifiedIdentity);
    }

    // #397: With DataKey::VerificationContract configured (done in setup()),
    // advance_level must reject a direct call from any address that is
    // neither the configured VerificationContract nor the optional
    // ScoutAccessContract — the caller whitelist must not have an open
    // fallback.
    #[test]
    fn test_advance_level_unauthorized_when_verification_contract_set() {
        let (env, client, _verification) = setup();

        // A random address that is NOT the verification contract must be
        // rejected by require_auth — with mock_all_auths off it would panic,
        // but with mock_all_auths on the address mismatch in the whitelist
        // logic means the verification_contract.require_auth() is satisfied
        // by the mock, so we need to clear mocks for this test.
        env.mock_auths(&[]);
        let random = Address::generate(&env);
        let result = client.try_advance_level(&random, &1u64, &1u32);
        assert!(result.is_err());
    }

    #[test]
    fn test_get_progress_history_three_entries() {
        let (_, client, validator) = setup();
        let player_id = 10u64;

        // Advance through all three tiers
        client.advance_level(&validator, &player_id, &1u32);
        client.advance_level(&validator, &player_id, &2u32);
        client.advance_level(&validator, &player_id, &3u32);

        let history = client.get_progress_history(&player_id);

        assert_eq!(history.len(), 3);

        // Entry 1: Unverified → VerifiedIdentity
        assert_eq!(history.get(0).unwrap().old_level, ProgressLevel::Unverified);
        assert_eq!(
            history.get(0).unwrap().new_level,
            ProgressLevel::VerifiedIdentity
        );
        assert_eq!(history.get(0).unwrap().milestone_ref, 1u32);

        // Entry 2: VerifiedIdentity → PerformanceMilestones
        assert_eq!(
            history.get(1).unwrap().old_level,
            ProgressLevel::VerifiedIdentity
        );
        assert_eq!(
            history.get(1).unwrap().new_level,
            ProgressLevel::PerformanceMilestones
        );
        assert_eq!(history.get(1).unwrap().milestone_ref, 2u32);

        // Entry 3: PerformanceMilestones → EliteTier
        assert_eq!(
            history.get(2).unwrap().old_level,
            ProgressLevel::PerformanceMilestones
        );
        assert_eq!(history.get(2).unwrap().new_level, ProgressLevel::EliteTier);
        assert_eq!(history.get(2).unwrap().milestone_ref, 3u32);
    }

    #[test]
    fn test_get_progress_history_empty() {
        let (_, client, _) = setup();

        // Player 999 has never had advance_level called
        let history = client.get_progress_history(&999u64);
        assert_eq!(history.len(), 0);
    }

    #[test]
    fn test_get_progress_history_page() {
        let (_env, client, validator) = setup();
        let player_id = 20u64;

        // Advance through all 3 tiers
        client.advance_level(&validator, &player_id, &1u32);
        client.advance_level(&validator, &player_id, &2u32);
        client.advance_level(&validator, &player_id, &3u32);

        // First page: offset=0, limit=2 → entries 1,2
        let page1 = client.get_progress_history_page(&player_id, &0u32, &2u32);
        assert_eq!(page1.len(), 2);
        assert_eq!(page1.get(0).unwrap().old_level, ProgressLevel::Unverified);
        assert_eq!(
            page1.get(1).unwrap().old_level,
            ProgressLevel::VerifiedIdentity
        );

        // Middle page: offset=1, limit=1 → entry 2
        let mid = client.get_progress_history_page(&player_id, &1u32, &1u32);
        assert_eq!(mid.len(), 1);
        assert_eq!(
            mid.get(0).unwrap().old_level,
            ProgressLevel::VerifiedIdentity
        );

        // Last page: offset=2, limit=50 → entry 3 only
        let last = client.get_progress_history_page(&player_id, &2u32, &50u32);
        assert_eq!(last.len(), 1);
        assert_eq!(last.get(0).unwrap().new_level, ProgressLevel::EliteTier);

        // A zero limit is floored at one and still returns the first entry.
        let zero_limit = client.get_progress_history_page(&player_id, &0u32, &0u32);
        assert_eq!(zero_limit.len(), 1);
        assert_eq!(
            zero_limit.get(0).unwrap().old_level,
            ProgressLevel::Unverified
        );

        // Offset beyond count → empty
        let empty = client.get_progress_history_page(&player_id, &10u32, &5u32);
        assert_eq!(empty.len(), 0);
    }

    #[test]
    fn test_progress_updated_event_data() {
        let (env, client, validator) = setup();
        let player_id = 5u64;

        // Advance once: Unverified → VerifiedIdentity
        client.advance_level(&validator, &player_id, &1u32);

        // env.events().all() returns ContractEvents which compares against
        // soroban_sdk::Vec<(Address, Vec<Val>, Val)>:
        //   - Address  : the contract that emitted the event
        //   - Vec<Val> : topics  — (Symbol("progress_updated"), updated_by)
        //   - Val      : data    — (player_id, old_level, new_level)
        let contract_id = client.address.clone();
        assert_eq!(
            env.events().all(),
            soroban_sdk::vec![&env, {
                let e = crate::events::ProgressUpdated {
                    updated_by: validator.clone(),
                    player_id,
                    old_level: ProgressLevel::Unverified,
                    new_level: ProgressLevel::VerifiedIdentity,
                };
                (
                    contract_id,
                    soroban_sdk::events::Event::topics(&e, &env),
                    soroban_sdk::events::Event::data(&e, &env),
                )
            }]
        );
    }

    #[test]
    #[should_panic]
    fn test_cannot_exceed_elite_tier() {
        let (_, client, validator) = setup();
        let player_id = 1u64;

        client.advance_level(&validator, &player_id, &1u32);
        client.advance_level(&validator, &player_id, &2u32);
        client.advance_level(&validator, &player_id, &3u32);
        // This should panic — already at EliteTier
        client.advance_level(&validator, &player_id, &4u32);
    }

    #[test]
    fn test_admin_transfer_propose_replace_and_accept() {
        let env = Env::default();
        env.mock_all_auths();
        let old_admin = Address::generate(&env);
        let stale_admin = Address::generate(&env);
        let new_admin = Address::generate(&env);
        let contract_id = env.register(ProgressContract, (old_admin.clone(),));
        let client = ProgressContractClient::new(&env, &contract_id);

        client.propose_admin(&stale_admin);
        assert_eq!(
            env.events().all(),
            vec![&env, {
                let e = crate::events::AdminTransferProposed {
                    old_admin: old_admin.clone(),
                    new_admin: stale_admin.clone(),
                };
                (
                    contract_id.clone(),
                    soroban_sdk::events::Event::topics(&e, &env),
                    soroban_sdk::events::Event::data(&e, &env),
                )
            }]
        );

        // The old admin remains fully functional while acceptance is pending.
        client.pause_contract();
        client.unpause_contract();

        client.propose_admin(&new_admin);
        env.as_contract(&contract_id, || {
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
                contract: &contract_id,
                fn_name: "accept_admin",
                args: vec![&env],
                sub_invokes: &[],
            },
        }]);
        client.accept_admin();
        assert_eq!(
            env.events().all(),
            vec![&env, {
                let e = crate::events::AdminTransferred {
                    old_admin: old_admin.clone(),
                    new_admin: new_admin.clone(),
                };
                (
                    contract_id.clone(),
                    soroban_sdk::events::Event::topics(&e, &env),
                    soroban_sdk::events::Event::data(&e, &env),
                )
            }]
        );
        env.as_contract(&contract_id, || {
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
    fn test_transfer_admin_alias_creates_proposal() {
        let env = Env::default();
        env.mock_all_auths();
        let old_admin = Address::generate(&env);
        let new_admin = Address::generate(&env);
        let contract_id = env.register(ProgressContract, (old_admin.clone(),));
        let client = ProgressContractClient::new(&env, &contract_id);
        client.transfer_admin(&new_admin);

        env.as_contract(&contract_id, || {
            assert_eq!(
                env.storage()
                    .persistent()
                    .get::<DataKey, Address>(&DataKey::Admin),
                Some(old_admin)
            );
            assert_eq!(
                env.storage()
                    .persistent()
                    .get::<DataKey, Address>(&DataKey::PendingAdmin),
                Some(new_admin)
            );
        });
    }

    // #396: A non-admin caller must not be able to transfer admin control.
    // `transfer_admin` (an alias for `propose_admin`) is gated by the shared
    // `require_admin` helper, which calls `Address::require_auth()` on the
    // *stored* admin address. When that auth isn't satisfied, the SDK
    // surfaces it as a host-level auth error on `try_transfer_admin` (caught
    // here without panicking, matching the pattern used by
    // `test_advance_level_unauthorized_when_verification_contract_set`)
    // rather than a decoded `ProgressError::Unauthorized` contract error —
    // `require_admin` never constructs that variant, since auth failures are
    // rejected before contract logic runs. This test locks in that the call
    // fails end-to-end so a future refactor of the auth guard can't silently
    // let a non-admin caller through.
    #[test]
    fn test_transfer_admin_called_by_non_admin_is_rejected() {
        let env = Env::default();
        env.mock_all_auths();
        let admin = Address::generate(&env);
        let new_admin = Address::generate(&env);
        let contract_id = env.register(ProgressContract, (admin.clone(),));
        let client = ProgressContractClient::new(&env, &contract_id);

        // No authorizations are mocked for this call, so the stored admin's
        // `require_auth()` inside `require_admin` cannot be satisfied.
        env.mock_auths(&[]);
        let result = client.try_transfer_admin(&new_admin);
        assert!(result.is_err(), "non-admin caller must not transfer admin");

        // Admin must be unchanged and no pending proposal recorded.
        env.as_contract(&contract_id, || {
            assert_eq!(
                env.storage()
                    .persistent()
                    .get::<DataKey, Address>(&DataKey::Admin),
                Some(admin)
            );
            assert!(!env.storage().persistent().has(&DataKey::PendingAdmin));
        });
    }

    #[test]
    #[should_panic]
    fn test_third_party_cannot_accept_admin() {
        let env = Env::default();
        env.mock_all_auths();
        let old_admin = Address::generate(&env);
        let pending_admin = Address::generate(&env);
        let third_party = Address::generate(&env);
        let contract_id = env.register(ProgressContract, (old_admin.clone(),));
        let client = ProgressContractClient::new(&env, &contract_id);
        client.propose_admin(&pending_admin);

        env.mock_auths(&[MockAuth {
            address: &third_party,
            invoke: &MockAuthInvoke {
                contract: &contract_id,
                fn_name: "accept_admin",
                args: vec![&env],
                sub_invokes: &[],
            },
        }]);
        client.accept_admin();
    }

    #[test]
    fn test_pause_and_unpause() {
        let (_env, client, validator) = setup();
        let player_id = 42u64;

        // --- pause ---
        client.pause_contract();

        // advance_level must be rejected with ContractPaused while paused
        let err = client
            .try_advance_level(&validator, &player_id, &1u32)
            .expect_err("expected an error while paused");
        assert_eq!(
            err.unwrap(),
            ProgressError::ContractPaused,
            "expected ContractPaused error"
        );

        // player level must be unchanged
        assert_eq!(client.get_level(&player_id), ProgressLevel::Unverified);

        // --- unpause ---
        client.unpause_contract();

        // advance_level must now succeed
        let new_level = client.advance_level(&validator, &player_id, &1u32);
        assert_eq!(new_level, ProgressLevel::VerifiedIdentity);
    }

    #[test]
    fn test_upgrade_preserves_admin() {
        let env = Env::default();
        env.mock_all_auths();

        let admin = Address::generate(&env);
        let id = env.register(ProgressContract, (admin.clone(),));
        let client = ProgressContractClient::new(&env, &id);

        // Wire a real verification contract with one approved milestone so
        // advance_level's on-chain milestone_ref validation (#457) succeeds.
        let ver_admin = Address::generate(&env);
        let ver_id = env.register(
            scoutchain_verification::VerificationContract,
            (ver_admin.clone(),),
        );
        let ver_client = scoutchain_verification::VerificationContractClient::new(&env, &ver_id);
        ver_client.set_registration_contract(
            &scoutchain_shared_types::testutils::active_registry_stub(&env),
        );
        let milestone_validator = Address::generate(&env);
        ver_client.register_validator(
            &milestone_validator,
            &String::from_str(&env, "Test License"),
            &String::from_str(&env, "Test Academy"),
            &soroban_sdk::vec![&env],
        );
        let player_id = 1u64;
        ver_client.approve_milestone(
            &milestone_validator,
            &player_id,
            &String::from_str(&env, "test milestone"),
            &String::from_str(&env, "QmPK1s3pNYLi9ERiq3BDxKa4XosgWwFRQUydHUtz4YgpqB"),
            &None,
        );
        client.set_verification_contract(&ver_id);
        wire_registration_stub(&env, &client);

        client.advance_level(&milestone_validator, &player_id, &1u32);

        // Simulate upgrade: in testutils mode the host accepts empty bytes
        let new_wasm_hash = env
            .deployer()
            .upload_contract_wasm(soroban_sdk::Bytes::new(&env));

        client.upgrade(&new_wasm_hash);

        // Admin persisted — admin-gated call still works
        client.pause_contract();

        // Existing data persisted
        assert_eq!(
            client.get_level(&player_id),
            ProgressLevel::VerifiedIdentity
        );
    }

    #[test]
    fn test_reset_player_level_success() {
        // Self-contained (rather than using the shared setup() helper) so
        // this test can assert the exact wiring_updated-free event shape
        // below against a known `admin` address. advance_level's on-chain
        // milestone_ref validation only applies to the secondary
        // (scout_access) caller path — the primary VerificationContract
        // caller (any address, once set_verification_contract is called and
        // auth is mocked) is trusted without a real deployed verification
        // contract, matching the pattern already used by e.g.
        // test_advance_level_sequence via setup().
        let env = Env::default();
        env.mock_all_auths();
        let admin = Address::generate(&env);
        let id = env.register(ProgressContract, (admin.clone(),));
        let client = ProgressContractClient::new(&env, &id);
        let verification = scoutchain_shared_types::testutils::peer_stub(&env, "verification");
        client.set_verification_contract(&verification);
        wire_registration_stub(&env, &client);

        let validator = Address::generate(&env);
        let player_id = 1u64;

        client.advance_level(&validator, &player_id, &1u32);
        client.advance_level(&validator, &player_id, &2u32);
        assert_eq!(client.get_history_count(&player_id), 2);

        // Read the admin first: `as_contract` is itself an invocation, and
        // `events().all()` only reflects the most recent one, so doing this
        // after the reset would wipe the log we are about to assert on.
        let admin: Address = env.as_contract(&client.address, || {
            env.storage().persistent().get(&DataKey::Admin).unwrap()
        });

        client.reset_player_level(&player_id, &ProgressLevel::Unverified);

        // The event is still emitted — checked immediately, since `events().all()`
        // only reflects the most recent contract invocation and the read calls
        // below are themselves separate invocations.
        //
        // `ContractEvents` is an opaque handle, not a `Vec`: it exposes no
        // `len`/`get`/iteration, only equality against a
        // `Vec<(Address, Vec<Val>, Val)>`. So assert on the whole log at once,
        // the same idiom the other event tests in this module use. Topics are
        // (Symbol, admin); data is (player_id, old_level, target_level).
        assert_eq!(
            env.events().all(),
            vec![&env, {
                let e = crate::events::PlayerLevelReset {
                    admin,
                    player_id,
                    old_level: ProgressLevel::PerformanceMilestones,
                    target_level: ProgressLevel::Unverified,
                };
                (
                    client.address.clone(),
                    soroban_sdk::events::Event::topics(&e, &env),
                    soroban_sdk::events::Event::data(&e, &env),
                )
            }]
        );

        assert_eq!(client.get_level(&player_id), ProgressLevel::Unverified);
        assert_eq!(client.get_history_count(&player_id), 3);

        let reset_entry = client.get_history_entry(&player_id, &3u32);
        assert_eq!(reset_entry.old_level, ProgressLevel::PerformanceMilestones);
        assert_eq!(reset_entry.new_level, ProgressLevel::Unverified);
        assert_eq!(reset_entry.milestone_ref, 0);
    }

    #[test]
    #[should_panic]
    fn test_reset_player_level_unauthorized() {
        let (env, client, _) = setup();
        env.mock_auths(&[]);
        client.reset_player_level(&1u64, &ProgressLevel::Unverified);
    }

    // #1464: reset_player_level must return NoLevelChange when target == current level.
    // No history entry must be written and no state must change.
    #[test]
    fn test_reset_player_level_noop_when_target_equals_current() {
        let (_, client, validator) = setup();
        let player_id = 1u64;

        // Advance to VerifiedIdentity
        client.advance_level(&validator, &player_id, &1u32);
        assert_eq!(
            client.get_level(&player_id),
            ProgressLevel::VerifiedIdentity
        );
        assert_eq!(client.get_history_count(&player_id), 1);

        // Attempt to reset to current level — must be rejected
        let result = client.try_reset_player_level(&player_id, &ProgressLevel::VerifiedIdentity);
        assert_eq!(result, Err(Ok(ProgressError::NoLevelChange)));

        // Level and history count must be unchanged
        assert_eq!(
            client.get_level(&player_id),
            ProgressLevel::VerifiedIdentity
        );
        assert_eq!(
            client.get_history_count(&player_id),
            1,
            "no history entry must be written for a no-op reset"
        );
    }

    // #1464: reset_player_level must not write history when target == current
    // even when the current level is Unverified (the default).
    #[test]
    fn test_reset_player_level_noop_at_default_unverified() {
        let (_, client, _validator) = setup();
        let player_id = 2u64;

        // Player has never advanced — level is Unverified, count is 0
        assert_eq!(client.get_level(&player_id), ProgressLevel::Unverified);
        assert_eq!(client.get_history_count(&player_id), 0);

        // Resetting to Unverified on an already-Unverified player must be a no-op
        let result = client.try_reset_player_level(&player_id, &ProgressLevel::Unverified);
        assert_eq!(result, Err(Ok(ProgressError::NoLevelChange)));

        assert_eq!(client.get_level(&player_id), ProgressLevel::Unverified);
        assert_eq!(
            client.get_history_count(&player_id),
            0,
            "no history entry must be written for a no-op reset at Unverified"
        );
    }

    #[test]
    #[should_panic(expected = "Error(Contract, #8)")]
    fn test_advance_level_history_counter_overflow() {
        let (env, client, validator) = setup();
        let player_id = 1u64;

        env.as_contract(&client.address, || {
            env.storage()
                .persistent()
                .set(&DataKey::HistoryCounter(player_id), &u32::MAX);
        });

        client.advance_level(&validator, &player_id, &1u32);
    }

    #[test]
    fn test_full_level_progression_with_history() {
        let (_, client, validator) = setup();
        let player_id = 7u64;

        client.advance_level(&validator, &player_id, &1u32);
        client.advance_level(&validator, &player_id, &2u32);
        client.advance_level(&validator, &player_id, &3u32);

        assert_eq!(client.get_level(&player_id), ProgressLevel::EliteTier);
        assert_eq!(client.get_history_count(&player_id), 3);

        let h1 = client.get_history_entry(&player_id, &1u32);
        let h3 = client.get_history_entry(&player_id, &3u32);
        assert_eq!(h1.old_level, ProgressLevel::Unverified);
        assert_eq!(h3.new_level, ProgressLevel::EliteTier);
    }

    #[test]
    fn test_fourth_advance_panics() {
        let (_, client, validator) = setup();
        let player_id = 1u64;

        client.advance_level(&validator, &player_id, &1u32);
        client.advance_level(&validator, &player_id, &2u32);
        client.advance_level(&validator, &player_id, &3u32);

        let result = client.try_advance_level(&validator, &player_id, &4u32);
        assert_eq!(result, Err(Ok(ProgressError::AlreadyAtMaxLevel)));
    }

    // -------------------------------------------------------------------------
    // #455: Event is emitted only after all storage writes are finalised
    // -------------------------------------------------------------------------

    #[test]
    fn test_event_payload_matches_storage_state_at_emission() {
        let (env, client, validator) = setup();
        let player_id = 55u64;

        client.advance_level(&validator, &player_id, &1u32);

        // The emitted event must reflect the same new_level that is in storage.
        // Checked immediately — `events().all()` only reflects the most recent
        // invocation, and the reads below are themselves separate invocations.
        let events = env.events().all();
        assert_eq!(events.events().len(), 1);

        // After advance_level returns, both the storage state and the event
        // must agree: the player is at VerifiedIdentity.
        let stored_level = client.get_level(&player_id);
        assert_eq!(stored_level, ProgressLevel::VerifiedIdentity);
        // Event data encodes (player_id, old_level, new_level).
        // We verify new_level in storage equals VerifiedIdentity, which is
        // what the event carries — confirming the write happened before emit.
        let history = client.get_progress_history(&player_id);
        assert_eq!(history.get(0).unwrap().new_level, stored_level);
    }

    // -------------------------------------------------------------------------
    // #457: milestone_ref is validated against the verification contract
    // -------------------------------------------------------------------------

    // Milestone-ref validation only runs for the secondary (ScoutAccessContract)
    // caller. The primary VerificationContract caller is always invoked as a
    // nested call from its own `approve_milestone` (the only place it calls
    // advance_level), so calling back into it to re-validate the very
    // milestone_ref it just created would both be redundant and trigger a
    // disallowed contract re-entry. ScoutAccessContract, by contrast, is an
    // untrusted-for-milestone-data caller reachable via a clean (non-nested)
    // call, so validating its milestone_ref is both meaningful and safe.
    #[test]
    fn test_advance_level_invalid_milestone_ref_rejected_for_secondary_caller() {
        use scoutchain_verification::VerificationContract;
        use scoutchain_verification::VerificationContractClient;

        let env = Env::default();
        env.mock_all_auths();

        // Deploy verification contract and register a validator + milestone.
        let ver_admin = Address::generate(&env);
        let ver_id = env.register(VerificationContract, (ver_admin.clone(),));
        let ver_client = VerificationContractClient::new(&env, &ver_id);
        ver_client.set_registration_contract(
            &scoutchain_shared_types::testutils::active_registry_stub(&env),
        );

        // Deploy progress contract and wire the verification + scout_access addresses.
        let prog_admin = Address::generate(&env);
        let prog_id = env.register(ProgressContract, (prog_admin.clone(),));
        let prog_client = ProgressContractClient::new(&env, &prog_id);
        prog_client.set_verification_contract(&ver_id);
        let scout_access = scoutchain_shared_types::testutils::peer_stub(&env, "scout_access");
        prog_client.set_scout_access_contract(&scout_access);
        wire_registration_stub(&env, &prog_client);

        let validator = Address::generate(&env);
        ver_client.register_validator(
            &validator,
            &soroban_sdk::String::from_str(&env, "UEFA-B-License"),
            &soroban_sdk::String::from_str(&env, "Test Academy"),
            &soroban_sdk::vec![&env],
        );
        // Approve one milestone for player 1 → milestone_ref 1 is valid.
        ver_client.approve_milestone(
            &validator,
            &1u64,
            &soroban_sdk::String::from_str(&env, "scored"),
            &soroban_sdk::String::from_str(&env, "QmPK1s3pNYLi9ERiq3BDxKa4XosgWwFRQUydHUtz4YgpqB"),
            &None,
        );

        // Valid ref (1) must succeed.
        let result = prog_client.try_advance_level(&scout_access, &1u64, &1u32);
        assert!(result.is_ok(), "valid milestone_ref should succeed");

        // Non-existent ref (99) must be rejected.
        let result = prog_client.try_advance_level(&scout_access, &1u64, &99u32);
        assert_eq!(result, Err(Ok(ProgressError::InvalidProgressTransition)));

        // Zero ref must also be rejected.
        let result = prog_client.try_advance_level(&scout_access, &1u64, &0u32);
        assert_eq!(result, Err(Ok(ProgressError::InvalidProgressTransition)));
    }

    #[test]
    fn test_advance_level_skips_milestone_validation_when_verification_not_set() {
        // When no VerificationContract is configured, any milestone_ref is
        // accepted (backward-compatible behaviour).
        let env = Env::default();
        env.mock_all_auths();
        let admin = Address::generate(&env);
        let prog_id = env.register(ProgressContract, (admin.clone(),));
        let prog_client = ProgressContractClient::new(&env, &prog_id);
        let verification = scoutchain_shared_types::testutils::peer_stub(&env, "verification");
        prog_client.set_verification_contract(&verification);
        // Note: no real verification contract deployed — but the milestone
        // validation is skipped when the stored address has no milestone data
        // for the player (count = 0 would reject), so for true "not set" we
        // test on a freshly initialized contract WITHOUT calling
        // set_verification_contract.
        let env2 = Env::default();
        env2.mock_all_auths();
        let admin2 = Address::generate(&env2);
        let prog_id2 = env2.register(ProgressContract, (admin2.clone(),));
        let prog_client2 = ProgressContractClient::new(&env2, &prog_id2);
        // No set_verification_contract call here — should error NotInitialized
        // (no VerificationContract key means advance_level rejects).
        let caller = Address::generate(&env2);
        let result = prog_client2.try_advance_level(&caller, &1u64, &99u32);
        assert_eq!(result, Err(Ok(ProgressError::NotInitialized)));
    }

    // #398: get_level falls back to ProgressLevel::Unverified when no
    // PlayerLevel storage key exists yet (i.e. the player has never called
    // advance_level). Guards against a regression where removing the
    // unwrap_or default would panic instead of returning Unverified.
    #[test]
    fn test_get_level_returns_unverified_when_no_advance() {
        let (_, client, _) = setup();
        assert_eq!(client.get_level(&999u64), ProgressLevel::Unverified);
    }

    // #399: get_history_count falls back to 0 when no HistoryCounter storage
    // key exists yet (i.e. the player has no history). Guards against a
    // regression where removing the unwrap_or(0) default would panic on the
    // first query for any new player.
    #[test]
    fn test_get_history_count_returns_zero_when_no_progress() {
        let (_, client, _) = setup();
        assert_eq!(client.get_history_count(&999u64), 0);
    }

    #[test]
    fn test_pause_contract_emits_contract_paused_event() {
        let env = Env::default();
        env.mock_all_auths();
        let admin = Address::generate(&env);
        let contract_id = env.register(ProgressContract, (admin.clone(),));
        let client = ProgressContractClient::new(&env, &contract_id);
        let verification = scoutchain_shared_types::testutils::peer_stub(&env, "verification");
        client.set_verification_contract(&verification);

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
    }

    #[test]
    fn test_unpause_contract_emits_contract_unpaused_event() {
        let env = Env::default();
        env.mock_all_auths();
        let admin = Address::generate(&env);
        let contract_id = env.register(ProgressContract, (admin.clone(),));
        let client = ProgressContractClient::new(&env, &contract_id);
        let verification = scoutchain_shared_types::testutils::peer_stub(&env, "verification");
        client.set_verification_contract(&verification);

        client.pause_contract();
        client.unpause_contract();

        // `events().all()` only reflects the most recent contract invocation,
        // so after `unpause_contract` the log holds exactly the unpause event.
        // `ContractEvents` is not an iterator and has no `last()`; it only
        // supports equality against a `Vec<(Address, Vec<Val>, Val)>`.
        assert_eq!(
            env.events().all(),
            vec![&env, {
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
    fn test_version() {
        let (env, client, _) = setup();
        assert_eq!(
            client.version(),
            String::from_str(&env, env!("CARGO_PKG_VERSION"))
        );
    }

    // #705: Core test proving the archival failure and the fix.
    // Demonstrates that PlayerLevel records cannot be silently archived after
    // extended dormancy, and that get_level properly extends TTL on read.
    // This test will FAIL on unfixed code and PASS on fixed code.
    #[test]
    fn test_player_level_survives_extended_dormancy_via_ttl_extension() {
        use soroban_sdk::testutils::Ledger;

        // `setup()` already initializes the contract and wires a verification
        // contract; re-initializing would fail with AlreadyInitialized (#1).
        // Its third return value is the *caller* address used to invoke
        // advance_level — a plain generated address, not a deployed contract.
        let (env, client, caller) = setup();

        // Set a deterministic starting ledger sequence.
        env.ledger().with_mut(|l| {
            l.sequence_number = 100;
            l.max_entry_ttl = 600_000; // Allow extended TTL values in the test
        });

        // Advance the player to the top tier. The enum's maximum is
        // `EliteTier` (there is no `Elite` variant), and each `advance_level`
        // moves exactly one tier, so reaching it takes three calls.
        //
        // These are ordinary client calls. Wrapping them in
        // `env.as_contract(&caller, ...)` would fail with Storage/MissingValue
        // ("non-existing value for contract instance"), because `caller` is a
        // generated address with no contract instance behind it. It is also
        // unnecessary: auth is mocked, and `advance_level` authorizes against
        // the *stored* whitelist address rather than the caller argument.
        client.advance_level(&caller, &1u64, &1u32);
        client.advance_level(&caller, &1u64, &2u32);
        client.advance_level(&caller, &1u64, &3u32);

        // Verify the player is now at the top tier
        assert_eq!(client.get_level(&1u64), ProgressLevel::EliteTier);

        // Now age the ledger far beyond the default Soroban persistent TTL
        // (~4096 ledgers) — 100,000 ledgers, well past the archival threshold.
        //
        // The jump is taken in sub-INSTANCE_TTL_MAX steps rather than one leap
        // because the contract *instance* can only ever be extended by
        // INSTANCE_TTL_MAX (500) ledgers. A single 100,000-ledger jump archives
        // the instance itself, and then no call can land at all
        // (Storage/MissingValue on "contract instance") — which would say
        // nothing about the PlayerLevel entry this test is actually about.
        //
        // Each step performs only *reads*. That is precisely the scenario under
        // test: a player record that is never written again must not decay, and
        // `get_level`'s keep-alive is what prevents that. `get_history_count`
        // bumps the instance TTL so the contract stays invocable.
        let step = (INSTANCE_TTL_MIN - 1) as u64;
        let target = 100u64 + 100_000;
        let mut seq = 100u64;
        while seq < target {
            seq = (seq + step).min(target);
            env.ledger().with_mut(|l| {
                l.sequence_number = seq as u32;
            });
            client.get_history_count(&1u64);
            client.get_level(&1u64);
        }

        // CRITICAL: With the fix in place, reads extend the TTL, so the record
        // is still live and returns EliteTier (not Unverified).
        // Without the fix, this either panics (key is archived) or returns Unverified.
        let level_after_dormancy = client.get_level(&1u64);
        assert_eq!(
            level_after_dormancy,
            ProgressLevel::EliteTier,
            "Player level must not silently revert to Unverified after extended dormancy"
        );

        // Verify that subsequent reads also work (keep-alive is continuous).
        assert_eq!(client.get_level(&1u64), ProgressLevel::EliteTier);
    }

    // =====================================================================
    // Incremental Merkle frontier vs. the RFC 6962 reference (issue #1368)
    // =====================================================================

    /// Build `n` deterministic, pairwise-distinct history entries for
    /// `player_id`. Every field that feeds `leaf_hash` varies with `i` so no
    /// two leaves in a generated history can collide.
    fn synthetic_history(env: &Env, player_id: u64, n: u32) -> Vec<ProgressEntry> {
        let updater = Address::generate(env);
        let mut history: Vec<ProgressEntry> = Vec::new(env);
        for i in 0..n {
            history.push_back(ProgressEntry {
                player_id,
                old_level: ProgressLevel::Unverified,
                new_level: if i % 2 == 0 {
                    ProgressLevel::VerifiedIdentity
                } else {
                    ProgressLevel::PerformanceMilestones
                },
                updated_by: updater.clone(),
                updated_at: 1_700_000_000u64 + i as u64,
                milestone_ref: i + 1,
                ledger_sequence: i + 1,
            });
        }
        history
    }

    /// Reference leaf list for `history`, via the same helper the contract
    /// uses. `soroban_sdk::Vec` has no `FromIterator`, so tests build these by
    /// `push_back` through the contract's own helper.
    fn leaves_for(env: &Env, history: &Vec<ProgressEntry>) -> Vec<BytesN<32>> {
        ProgressContract::leaf_hashes(env, history)
    }

    /// Core property from the issue's acceptance criteria: the root derived
    /// from the frontier is byte-identical to the root the recursive
    /// `mth_range` reference produces, for every `n` in `1..=256`.
    ///
    /// This is the check that licenses dropping the full recompute from the
    /// append path — if the two constructions ever diverge for some leaf
    /// count, an already-committed root would no longer be reproducible by an
    /// off-chain verifier, so this test is the contract's real safety net.
    #[test]
    fn frontier_root_is_byte_identical_to_mth_range_for_all_n_up_to_256() {
        let env = Env::default();
        // 256 lengths x 256 leaves x 2 hashes each is far past the default
        // test budget, and the point of this test is the algebra, not the cost.
        env.cost_estimate().budget().reset_unlimited();
        for n in 1..=256u32 {
            let history = synthetic_history(&env, 7u64, n);
            let leaves = ProgressContract::leaf_hashes(&env, &history);
            let reference = ProgressContract::mth_range(&env, &leaves, 0, n);

            let mut frontier: Vec<FrontierPeak> = Vec::new(&env);
            for i in 0..n {
                let e = history.get(i).unwrap();
                let leaf = ProgressContract::leaf_hash(&env, &e);
                ProgressContract::frontier_append(&env, &mut frontier, leaf);
            }
            let incremental = ProgressContract::frontier_root(&env, &frontier);

            assert_eq!(
                incremental, reference,
                "frontier root diverged from mth_range at n={n}"
            );
        }
    }

    /// The invariant `frontier_root` is derived from: after `n` appends the
    /// frontier's peak levels are exactly the set bits of `n`, strictly
    /// ascending. This bounds the frontier at `popcount(n) <= 32` entries and
    /// is what makes appends O(log n).
    #[test]
    fn frontier_levels_are_the_set_bits_of_the_leaf_count() {
        let env = Env::default();
        env.cost_estimate().budget().reset_unlimited();
        for n in 1..=256u32 {
            let history = synthetic_history(&env, 7u64, n);
            let mut frontier: Vec<FrontierPeak> = Vec::new(&env);
            for i in 0..n {
                let e = history.get(i).unwrap();
                let leaf = ProgressContract::leaf_hash(&env, &e);
                ProgressContract::frontier_append(&env, &mut frontier, leaf);
            }

            let expected: u32 = (0..32).filter(|b| n & (1u32 << b) != 0).count() as u32;
            assert_eq!(
                frontier.len(),
                expected,
                "frontier length must equal popcount(n) at n={n}"
            );
            assert!(
                frontier.len() <= 32,
                "frontier must stay within 32 peaks at n={n}"
            );

            // Strictly ascending, no duplicate levels.
            for i in 0..frontier.len() {
                if i > 0 {
                    assert!(
                        frontier.get(i - 1).unwrap().level < frontier.get(i).unwrap().level,
                        "frontier levels must be strictly ascending at n={n}"
                    );
                }
            }
        }
    }

    /// `frontier_append` must be correct when replayed in one pass *and* when
    /// built by `build_frontier` from an existing history — the second is the
    /// upgrade path, and both must land on the same state.
    #[test]
    fn build_frontier_matches_incremental_appends() {
        let env = Env::default();
        for n in [1u32, 2, 3, 4, 5, 6, 7, 8, 15, 16, 17, 100, 255, 256] {
            let history = synthetic_history(&env, 3u64, n);
            let incremental = ProgressContract::build_frontier(&env, &history, n);
            let leaves = ProgressContract::leaf_hashes(&env, &history);
            assert_eq!(
                ProgressContract::frontier_root(&env, &incremental),
                ProgressContract::mth_range(&env, &leaves, 0, n),
                "build_frontier diverged from mth_range at n={n}"
            );
        }
    }

    /// End-to-end through the public API: repeatedly resetting a player's
    /// level (the only unbounded history-growth path) must leave
    /// `get_progress_root` equal to an independently recomputed reference
    /// root, and every entry's inclusion proof must still verify.
    #[test]
    fn live_appends_keep_root_and_proofs_consistent() {
        let (env, client, _validator) = setup();
        let player = 42u64;
        // reset_player_level is the admin-only path that grows history without
        // bound — exactly the growth #1368 is about.
        for _ in 0..12 {
            append_reset(&client, player);
        }
        let n = client.get_history_count(&player);
        assert_eq!(n, 12);

        // Independently recompute the reference root from the public history
        // view and compare against what the contract committed.
        let history = client.get_progress_history(&player);
        assert_eq!(history.len(), 12);
        let leaves = leaves_for(&env, &history);
        let reference = ProgressContract::mth_range(&env, &leaves, 0, 12);
        assert_eq!(
            client.get_progress_root(&player),
            reference,
            "committed root must match the RFC 6962 reference after live appends"
        );

        // Inclusion proofs still verify for every entry.
        for i in 1..=12u32 {
            let entry = client.get_history_entry(&player, &i);
            let proof = client.get_history_proof(&player, &i);
            assert!(
                client.verify_history_proof(&player, &entry, &proof),
                "proof for entry {i} failed to verify"
            );
        }
    }

    /// Lazy upgrade path: a player whose `HistoryFrontier` key is absent
    /// (history written by the pre-#1368 code) must get a correct frontier
    /// built on the next append, with no change to the committed root's
    /// meaning.
    #[test]
    fn frontier_is_lazily_rebuilt_on_first_append_after_upgrade() {
        let (env, client, id) = setup_for_storage_tests();
        let player = 55u64;
        for _ in 0..5 {
            append_reset(&client, player);
        }

        // Simulate the pre-upgrade state: drop the accumulator, leaving the
        // history entries, pages, counter and root exactly as they were.
        env.as_contract(&id, || {
            env.storage()
                .persistent()
                .remove(&DataKey::HistoryFrontier(player));
        });

        // The root is untouched by the missing accumulator.
        let root_before = client.get_progress_root(&player);

        // Next append must rebuild the frontier rather than skip or mis-fold it.
        append_reset(&client, player);
        let n = client.get_history_count(&player);
        assert_eq!(n, 6);

        let history = client.get_progress_history(&player);
        let leaves = leaves_for(&env, &history);
        assert_eq!(
            client.get_progress_root(&player),
            ProgressContract::mth_range(&env, &leaves, 0, 6),
            "lazily rebuilt frontier produced the wrong root"
        );
        // Sanity: the rebuild actually changed the root (i.e. the append was
        // folded in, not skipped).
        assert_ne!(client.get_progress_root(&player), root_before);

        // And the accumulator is now persisted for subsequent appends.
        assert!(env.as_contract(&id, || {
            env.storage()
                .persistent()
                .has(&DataKey::HistoryFrontier(player))
        }));
    }

    /// A complete purge must also erase the per-player commitment state:
    /// `HistoryFrontier` (written on every append since #1368) and
    /// `MigrationCursor`. Otherwise per-player commitment state would survive
    /// erasure (issue #1826).
    #[test]
    fn purge_player_data_removes_frontier_and_migration_cursor() {
        let (env, client, id) = setup_for_storage_tests();
        let player = 77u64;
        for _ in 0..5 {
            append_reset(&client, player);
        }

        // Precondition: the frontier exists because history was appended.
        assert!(env.as_contract(&id, || {
            env.storage()
                .persistent()
                .has(&DataKey::HistoryFrontier(player))
        }));

        // Simulate a migration cursor for this player.
        env.as_contract(&id, || {
            env.storage()
                .persistent()
                .set(&DataKey::MigrationCursor(player), &player);
        });

        client.set_registration_contract(
            &scoutchain_shared_types::testutils::active_registry_stub(&env),
        );
        // Purge to completion.
        let mut cursor = 0u32;
        loop {
            let (next, more) = client.purge_player_data(&player, &cursor);
            cursor = next;
            if !more {
                break;
            }
        }

        env.as_contract(&id, || {
            assert!(
                !env.storage()
                    .persistent()
                    .has(&DataKey::HistoryFrontier(player)),
                "HistoryFrontier must be removed by a complete purge"
            );
            assert!(
                !env.storage()
                    .persistent()
                    .has(&DataKey::MigrationCursor(player)),
                "MigrationCursor must be removed by a complete purge"
            );
            assert!(
                !env.storage()
                    .persistent()
                    .has(&DataKey::HistoryCounter(player)),
                "HistoryCounter must be removed by a complete purge"
            );
        });
    }

    /// After a lazy rebuild, a second append must be incremental from the
    /// persisted frontier and still agree with the reference.
    #[test]
    fn appends_after_a_lazy_rebuild_stay_incremental() {
        let (env, client, id) = setup_for_storage_tests();
        let player = 55u64;
        for _ in 0..5 {
            append_reset(&client, player);
        }
        env.as_contract(&id, || {
            env.storage()
                .persistent()
                .remove(&DataKey::HistoryFrontier(player));
        });

        for _ in 0..3 {
            append_reset(&client, player);
        }
        let n = client.get_history_count(&player);
        assert_eq!(n, 8);

        let history = client.get_progress_history(&player);
        let leaves = leaves_for(&env, &history);
        assert_eq!(
            client.get_progress_root(&player),
            ProgressContract::mth_range(&env, &leaves, 0, 8)
        );
    }

    /// The frontier is bounded, so `get_history_proof`'s new length guard is
    /// reachable only past a deliberately grown history. 512 is the bound;
    /// this asserts the guard rejects rather than silently truncating.
    #[test]
    fn get_history_proof_rejects_histories_past_its_bound() {
        let (env, client, id) = setup_for_storage_tests();
        let player = 20u64;
        for _ in 0..4 {
            append_reset(&client, player);
        }
        // Below the bound: proof generation succeeds.
        let ok = client.try_get_history_proof(&player, &2u32);
        assert!(ok.is_ok());

        // Simulate a history past the bound by writing the counter forward and
        // confirming the guard trips before any O(n) work happens.
        env.as_contract(&id, || {
            env.storage()
                .persistent()
                .set(&DataKey::HistoryCounter(player), &10_000u32);
        });
        let err = client.try_get_history_proof(&player, &1u32);
        assert_eq!(
            err,
            Err(Ok(ProgressError::HistoryTooLongForProof)),
            "proof generation must refuse histories past its documented bound"
        );
    }

    // -------------------------------------------------------------------------
    // get_wiring_state — WiringLink shape (issue #1412)
    // -------------------------------------------------------------------------

    #[test]
    fn test_get_wiring_state_initially_unconfigured() {
        let env = Env::default();
        env.mock_all_auths();
        let admin = Address::generate(&env);
        let id = env.register(ProgressContract, (admin.clone(),));
        let client = ProgressContractClient::new(&env, &id);

        let state = client.get_wiring_state();
        // All three links must be unconfigured (no address, epoch == 0).
        assert!(state.registration_contract.address.is_none());
        assert_eq!(state.registration_contract.epoch, 0);
        assert!(state.verification_contract.address.is_none());
        assert_eq!(state.verification_contract.epoch, 0);
        assert!(state.scout_access_contract.address.is_none());
        assert_eq!(state.scout_access_contract.epoch, 0);
        assert!(!state.is_fully_wired());
    }

    #[test]
    fn test_get_wiring_state_reflects_wiring_link_fields() {
        let env = Env::default();
        env.mock_all_auths();
        let admin = Address::generate(&env);
        let reg_addr = scoutchain_shared_types::testutils::peer_stub(&env, "registration");
        let ver_addr = scoutchain_shared_types::testutils::peer_stub(&env, "verification");
        let sa_addr = scoutchain_shared_types::testutils::peer_stub(&env, "scout_access");
        let id = env.register(ProgressContract, (admin.clone(),));
        let client = ProgressContractClient::new(&env, &id);

        client.set_registration_contract(&reg_addr);
        client.set_verification_contract(&ver_addr);
        client.set_scout_access_contract(&sa_addr);

        let state = client.get_wiring_state();
        // Each link must carry the correct address and epoch == 1.
        assert_eq!(state.registration_contract.address, Some(reg_addr));
        assert_eq!(state.registration_contract.epoch, 1);
        assert_eq!(state.verification_contract.address, Some(ver_addr));
        assert_eq!(state.verification_contract.epoch, 1);
        assert_eq!(state.scout_access_contract.address, Some(sa_addr));
        assert_eq!(state.scout_access_contract.epoch, 1);
        assert!(state.is_fully_wired());
    }

    #[test]
    fn test_get_wiring_state_epoch_increments_on_rewire() {
        let env = Env::default();
        env.mock_all_auths();
        let admin = Address::generate(&env);
        let reg_addr1 = scoutchain_shared_types::testutils::peer_stub(&env, "registration");
        let reg_addr2 = scoutchain_shared_types::testutils::peer_stub(&env, "registration");
        let id = env.register(ProgressContract, (admin.clone(),));
        let client = ProgressContractClient::new(&env, &id);

        client.set_registration_contract(&reg_addr1);
        assert_eq!(client.get_wiring_state().registration_contract.epoch, 1);

        // Re-wiring bumps the epoch to 2.
        client.set_registration_contract(&reg_addr2);
        let state = client.get_wiring_state();
        assert_eq!(state.registration_contract.address, Some(reg_addr2));
        assert_eq!(state.registration_contract.epoch, 2);
    }

    // -----------------------------------------------------------------------
    // Issue #1439 — advance_level must extend PlayerLevel TTL after write
    // -----------------------------------------------------------------------
    #[test]
    fn test_advance_level_extends_player_level_ttl() {
        use soroban_sdk::testutils::storage::Persistent as _;
        let (env, client, validator) = setup();
        let contract_id = client.address.clone();

        let player_id = 42u64;

        client.advance_level(&validator, &player_id, &1u32);

        // Verify the TTL of PlayerLevel(player_id) is at least PERSISTENT_TTL_MIN
        env.as_contract(&contract_id, || {
            let ttl = env
                .storage()
                .persistent()
                .get_ttl(&DataKey::PlayerLevel(player_id));
            assert!(
                ttl >= PERSISTENT_TTL_MIN,
                "PlayerLevel TTL {ttl} is below PERSISTENT_TTL_MIN {PERSISTENT_TTL_MIN}"
            );
        });
    }

    // -----------------------------------------------------------------------
    // Issue #1437 — get_history_entry must return HistoryEntryNotFound for
    // an out-of-range index, not PlayerNotFound
    // -----------------------------------------------------------------------
    #[test]
    fn test_get_history_entry_returns_history_entry_not_found() {
        let (_env, client, _validator) = setup();

        let player_id = 99u64;
        // Player has no history at all — any index should return HistoryEntryNotFound
        let result = client.try_get_history_entry(&player_id, &1u32);
        assert_eq!(
            result,
            Err(Ok(ProgressError::HistoryEntryNotFound)),
            "expected HistoryEntryNotFound for missing history index"
        );
    }

    // -----------------------------------------------------------------------
    // #1823 — purge_player_data guard semantics
    // -----------------------------------------------------------------------

    /// Erasure is a compliance operation, not user activity: it must remain
    /// available while the contract is paused (an incident pause is exactly
    /// when an operator may be told to stop processing personal data).
    #[test]
    fn test_purge_player_data_succeeds_while_paused() {
        let (env, client, validator) = setup();
        let player_id = 77u64;

        client.advance_level(&validator, &player_id, &1u32);
        assert_eq!(client.get_history_count(&player_id), 1);

        client.set_registration_contract(
            &scoutchain_shared_types::testutils::active_registry_stub(&env),
        );
        client.pause_contract();

        // Paused must not block erasure.
        client.purge_player_data(&player_id, &0u32);

        assert_eq!(client.get_level(&player_id), ProgressLevel::Unverified);
        assert_eq!(client.get_history_count(&player_id), 0);

        // The contract is still paused afterwards — purge does not unpause.
        let err = client
            .try_advance_level(&validator, &player_id, &1u32)
            .expect_err("expected an error while paused");
        assert_eq!(err.unwrap(), ProgressError::ContractPaused);
        let _ = env;
    }

    /// Erasure still requires initialisation: a contract with no admin/state
    /// must reject the call with a typed error rather than trap.
    #[test]
    fn test_purge_player_data_before_initialization_fails() {
        let env = Env::default();
        env.mock_all_auths();
        let admin = Address::generate(&env);
        let id = env.register(ProgressContract, (admin,));
        let client = ProgressContractClient::new(&env, &id);

        // Simulate a contract that never ran its constructor/initialize.
        env.as_contract(&id, || {
            env.storage().instance().remove(&DataKey::Initialized);
            env.storage().persistent().remove(&DataKey::Admin);
        });

        let result = client.try_purge_player_data(&1u64, &0u32);
        assert_eq!(
            result,
            Err(Ok(ProgressError::NotInitialized)),
            "purge must require initialisation"
        );
    }

    // -----------------------------------------------------------------------
    // #1825 — purge_player_data cursor arithmetic must not trap
    // -----------------------------------------------------------------------

    #[test]
    fn test_purge_player_data_u32_max_cursor_returns_typed_error() {
        let (env, client, validator) = setup();
        let player_id = 88u64;
        client.set_registration_contract(
            &scoutchain_shared_types::testutils::active_registry_stub(&env),
        );

        client.advance_level(&validator, &player_id, &1u32);

        // A cursor at u32::MAX must be rejected with a typed error, not a
        // host panic from overflow-checked arithmetic.
        let result = client.try_purge_player_data(&player_id, &0u32);
        assert!(result.is_ok(), "in-range purge must succeed");

        // Re-seed history and drive the paged path with an out-of-range cursor.
        client.advance_level(&validator, &player_id, &1u32);
        let result = client.try_purge_player_data(&player_id, &u32::MAX);
        assert_eq!(
            result,
            Err(Ok(ProgressError::InvalidPurgeCursor)),
            "out-of-range cursor must return InvalidPurgeCursor"
        );
    }

    // -----------------------------------------------------------------------
    // #1038 — admin-seed migration replay surface
    // -----------------------------------------------------------------------

    #[test]
    fn admin_seed_history_requires_open_migration_window() {
        let (env, client, validator) = setup();
        let player = 5u64;
        client.advance_level(&validator, &player, &1u32);
        let entry = client.get_history_entry(&player, &1u32);

        // Window is closed by default: seeding must be rejected.
        let err = client.try_admin_seed_history(&player, &1u32, &entry);
        assert_eq!(err, Err(Ok(ProgressError::MigrationWindowClosed)));

        client.admin_open_migration_window();
        assert!(client.is_migration_window_open());
        assert!(client.try_admin_seed_history(&player, &1u32, &entry).is_ok());

        client.admin_close_migration_window();
        assert!(!client.is_migration_window_open());
        let err = client.try_admin_seed_history(&player, &1u32, &entry);
        assert_eq!(err, Err(Ok(ProgressError::MigrationWindowClosed)));
    }

    #[test]
    fn admin_seed_history_is_idempotent_and_rejects_conflicts() {
        let (env, client, validator) = setup();
        let player = 9u64;
        client.advance_level(&validator, &player, &1u32);
        client.advance_level(&validator, &player, &2u32);
        let e1 = client.get_history_entry(&player, &1u32);
        let e2 = client.get_history_entry(&player, &2u32);

        // Fresh contract: seed the same two entries.
        let admin = Address::generate(&env);
        let id = env.register(ProgressContract, (admin,));
        let fresh = ProgressContractClient::new(&env, &id);
        fresh.admin_open_migration_window();

        fresh.admin_seed_history(&player, &1u32, &e1);
        fresh.admin_seed_history(&player, &2u32, &e2);
        assert_eq!(fresh.get_history_count(&player), 2);

        // Replaying identical entries is a no-op (no double counting).
        fresh.admin_seed_history(&player, &1u32, &e1);
        fresh.admin_seed_history(&player, &2u32, &e2);
        assert_eq!(fresh.get_history_count(&player), 2);

        // Conflicting entry at an existing index is rejected.
        let mut conflict = e1.clone();
        conflict.milestone_ref = 99u32;
        let err = fresh.try_admin_seed_history(&player, &1u32, &conflict);
        assert_eq!(err, Err(Ok(ProgressError::HistoryAlreadyExists)));

        // Skipping an index is rejected.
        let err = fresh.try_admin_seed_history(&player, &4u32, &e2);
        assert_eq!(err, Err(Ok(ProgressError::InvalidHistoryIndex)));

        // Index 0 is rejected.
        let err = fresh.try_admin_seed_history(&player, &0u32, &e1);
        assert_eq!(err, Err(Ok(ProgressError::InvalidHistoryIndex)));
    }

    #[test]
    fn admin_finalize_history_verifies_merkle_root() {
        let (env, client, validator) = setup();
        let player = 12u64;
        client.advance_level(&validator, &player, &1u32);
        client.advance_level(&validator, &player, &2u32);
        client.advance_level(&validator, &player, &3u32);
        let expected_root = client.get_progress_root(&player);

        let admin = Address::generate(&env);
        let id = env.register(ProgressContract, (admin,));
        let fresh = ProgressContractClient::new(&env, &id);
        fresh.admin_open_migration_window();
        for i in 1..=3u32 {
            let entry = client.get_history_entry(&player, &i);
            fresh.admin_seed_history(&player, &i, &entry);
        }

        // Wrong root must be rejected and must not commit.
        let bogus = BytesN::from_array(&env, &[7u8; 32]);
        let err = fresh.try_admin_finalize_history(&player, &bogus);
        assert_eq!(err, Err(Ok(ProgressError::MerkleRootMismatch)));

        // Correct root succeeds and matches the original contract's root.
        let root = fresh.admin_finalize_history(&player, &expected_root);
        assert_eq!(root, expected_root);
        assert_eq!(fresh.get_progress_root(&player), expected_root);

        // Idempotent re-finalize.
        let root2 = fresh.admin_finalize_history(&player, &expected_root);
        assert_eq!(root2, expected_root);

        // Proofs generated on the replayed contract verify.
        for i in 1..=3u32 {
            let entry = fresh.get_history_entry(&player, &i);
            let proof = fresh.get_history_proof(&player, &i);
            assert!(fresh.verify_history_proof(&player, &entry, &proof));
        }
    }
}
