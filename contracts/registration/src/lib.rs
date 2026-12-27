#![cfg_attr(target_family = "wasm", no_std)]
// Contract ABI functions (migration seeding / ticket redemption) carry their
// payloads as individual parameters rather than a wrapper struct, so a few
// legitimately exceed clippy's 7-argument guideline. The Soroban `contractargs`
// macro re-emits these signatures and cannot inherit per-method `#[allow]`.
#![allow(clippy::too_many_arguments)]
mod errors;
mod events;
mod types;

pub use types::DataKey;
use types::{
    ContractHealth, PlayerSummary, PlayersByLevelIndex, PlayersByLevelRegionIndex, ProgressLevel,
    RegistrationWiringState, ScoutProfile, ScoutVerificationRecord, StoredPlayerProfile,
};
// Re-exported so external integration tests (e.g. tests/integration_progress_sync.rs)
// can construct register_player's `vitals` argument and read filter_players /
// get_player results — mirrors scout_access's `pub use types::{FeeConfig, ...}`.
pub use types::{FilterResult, PlayerProfile};

pub use errors::ScoutChainError;
pub use types::{MigrationAuthorization, MigrationRole, PlayerStatus, ScoutStatus};
// `PlayerVitals` is an *input* type of the public `register_player` function, so
// it must be nameable by external callers (integration tests, generated
// clients). Re-export it at the crate root; this also brings it into local
// scope for the rest of this module.
pub use types::PlayerVitals;

use scoutchain_shared_types::{
    read_wiring_link, require_admin, safe_math::safe_add_u64, sharded_index, validate_cid,
    write_wiring_link,
    MAX_REG_COOLDOWN_SECS,
};
use soroban_sdk::{contract, contractimpl, Address, Bytes, BytesN, Env, String, Vec};

// Generated client stub for the progress contract — used to resolve a player's
// current level at read time.  `level` is never stored in this contract.
mod progress_contract {
    use scoutchain_shared_types::ProgressLevel;
    use soroban_sdk::{contractclient, Env};

    #[contractclient(name = "Client")]
    #[allow(dead_code)]
    pub trait ProgressContractClient {
        fn get_level(env: Env, player_id: u64) -> ProgressLevel;
        fn mark_player_erased(env: Env, player_id: u64);
    }
}

// Generated client stub for the verification contract — used to mark players as erased.
mod verification_contract {
    use soroban_sdk::{contractclient, Env};

    #[contractclient(name = "Client")]
    #[allow(dead_code)]
    pub trait VerificationContractClient {
        fn mark_player_erased(env: Env, player_id: u64);
    }
}

// Generated client stub for the scout_access contract — used to mark players as erased.
mod scout_access_contract {
    use soroban_sdk::{contractclient, Env};

    #[contractclient(name = "Client")]
    #[allow(dead_code)]
    pub trait ScoutAccessContractClient {
        fn mark_player_erased(env: Env, player_id: u64);
    }
}

/// Pre-canonicalisation byte bound shared by position, region and nationality.
/// Canonical regions are at most 6 bytes, which keeps the
/// `PlayersByLevelRegion(level, region)` ledger key well under network limits.
const MAX_STRING_LEN: u32 = 64;
const MAX_IPFS_HASHES: u32 = 10;
const MAX_BATCH_SIZE: u32 = 20;

/// Maximum plausible age for a registered player. Ages above this value are
/// rejected as implausible to prevent corrupt entries in discovery filters.
const MAX_PLAYER_AGE: u32 = 100;
const MAX_PLAYERS: u64 = 10_000;
/// Maximum number of live (registered, not deregistered) scouts (issue #1641).
pub const MAX_SCOUTS: u64 = 10_000;

/// Minimum scoutable age for player registration.
/// Players younger than this age cannot be registered on the platform.
/// Enforced by `register_player` to ensure off-chain age-gated scouting
/// rules can rely on the contract's on-chain guarantee.
const MIN_PLAYER_AGE: u32 = 16;

// Instance TTL bump
#[allow(dead_code)]
const INSTANCE_TTL_MIN: u32 = 100;
#[allow(dead_code)]
const INSTANCE_TTL_MAX: u32 = 500;

// Core identity TTL: 30 days at ~5s/ledger ≈ 518_400 ledgers.
// Player and scout profiles are core identity data that must survive extended dormancy.
// Composite indexes (PlayersByLevelRegion, PlayersByLevel) are derived from profiles
// and must live as long as the profiles they index.
const PERSISTENT_TTL_MIN: u32 = 500;
const PERSISTENT_TTL_MAX: u32 = 518_400;

// Admin key TTL — kept equal to PERSISTENT_TTL_MAX so the admin address lives
// as long as the identity data it governs and cannot lapse out of storage
// between privileged calls.
const ADMIN_BUMP_LEDGERS: u32 = 518_400;
/// Default registration cooldown: 24 hours in seconds.
/// Applies to `register_player` and `register_scout`.
/// Configurable by admin via `set_reg_cooldown`.  0 disables the cooldown.
/// Maximum value is 7 days (604_800 seconds).
const DEFAULT_REG_COOLDOWN_SECS: u64 = 86_400;

const CONTRACT_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Maximum number of entries kept in a scout's verification history.
const MAX_SCOUT_VERIFICATION_HISTORY: u32 = 10;

/// Append a verification snapshot to the scout's bounded history, dropping the
/// oldest entry once the cap is reached.
fn append_scout_verification_history(env: &Env, scout_id: u64, record: &ScoutVerificationRecord) {
    let key = DataKey::ScoutVerificationHistory(scout_id);
    let mut history: Vec<ScoutVerificationRecord> = env
        .storage()
        .persistent()
        .get(&key)
        .unwrap_or_else(|| Vec::new(env));
    if history.len() >= MAX_SCOUT_VERIFICATION_HISTORY {
        history.remove(0);
    }
    history.push_back(record.clone());
    env.storage().persistent().set(&key, &history);
    env.storage()
        .persistent()
        .extend_ttl(&key, PERSISTENT_TTL_MIN, PERSISTENT_TTL_MAX);
}

/// Copy `input` into `buf`, trim ASCII whitespace from both ends and uppercase
/// ASCII letters in place. Returns the `(start, end)` bounds of the trimmed
/// slice inside `buf`. Inputs longer than `buf` are rejected rather than
/// truncated.
fn trim_upper_into(input: &String, buf: &mut [u8]) -> Result<(usize, usize), ScoutChainError> {
    let len = input.len() as usize;
    if len > buf.len() {
        return Err(ScoutChainError::InvalidInput);
    }
    input.copy_into_slice(&mut buf[..len]);
    let mut start = 0;
    let mut end = len;
    while start < end && buf[start].is_ascii_whitespace() {
        start += 1;
    }
    while end > start && buf[end - 1].is_ascii_whitespace() {
        end -= 1;
    }
    buf[start..end].make_ascii_uppercase();
    Ok((start, end))
}

/// Canonicalize a region string to ISO 3166-1 alpha-2 + optional ISO 3166-2 subdivision.
/// Format: `[A-Z]{2}(-[A-Z0-9]{1,3})?` (e.g., "NG", "NG-LA", "US-CA").
/// - Trims whitespace
/// - Uppercases the string
/// - Validates against the canonical format
fn canonicalize_region(env: &Env, region: &String) -> Result<String, ScoutChainError> {
    let mut buf = [0u8; MAX_STRING_LEN as usize];
    let (start, end) = trim_upper_into(region, &mut buf)?;
    let bytes = &buf[start..end];

    // Validate format: ISO 3166-1 alpha-2 (2 letters) + optional ISO 3166-2 subdivision (1-3 alphanumeric)
    if bytes.len() < 2 || bytes.len() > 6 {
        // Min: "AA" (2), Max: "AA-AAA" (6)
        return Err(ScoutChainError::InvalidInput);
    }

    // First two chars must be A-Z
    if !bytes[0].is_ascii_uppercase() || !bytes[1].is_ascii_uppercase() {
        return Err(ScoutChainError::InvalidInput);
    }
    if !types::is_valid_alpha2(&[bytes[0], bytes[1]]) {
        return Err(ScoutChainError::InvalidInput);
    }

    // If there's a subdivision, it must start with '-' and have 1-3 alphanumeric chars
    if bytes.len() > 2 {
        if bytes[2] != b'-' {
            return Err(ScoutChainError::InvalidInput);
        }
        if bytes.len() < 4 {
            return Err(ScoutChainError::InvalidInput);
        }
        for &b in &bytes[3..] {
            if !b.is_ascii_alphanumeric() {
                return Err(ScoutChainError::InvalidInput);
            }
        }
    }

    Ok(String::from_bytes(env, bytes))
}

/// Canonicalize a position string to a standard format.
/// - Trims whitespace
/// - Uppercases the string
/// - Validates against known position codes (GK, CB, FB, DM, CM, AM, W, ST, etc.)
fn canonicalize_position(env: &Env, position: &String) -> Result<String, ScoutChainError> {
    let mut buf = [0u8; MAX_STRING_LEN as usize];
    let (start, end) = trim_upper_into(position, &mut buf)?;
    let bytes = &buf[start..end];
    if bytes.is_empty() {
        return Err(ScoutChainError::InvalidInput);
    }

    // Validate against known position codes (case-insensitive match)
    // Common football positions: GK, CB, LB, RB, FB, DM, CM, AM, LM, RM, LW, RW, W, ST, CF
    const VALID_POSITIONS: [&[u8]; 18] = [
        b"GK", b"CB", b"LB", b"RB", b"FB", b"DM", b"CM", b"AM", b"LM", b"RM", b"LW", b"RW", b"W",
        b"ST", b"CF", b"SS", b"WB", b"SW",
    ];

    if !VALID_POSITIONS.contains(&bytes) {
        return Err(ScoutChainError::InvalidInput);
    }

    Ok(String::from_bytes(env, bytes))
}

/// Canonicalize a nationality string to ISO 3166-1 alpha-2.
/// - Trims whitespace
/// - Uppercases the string
/// - Validates an assigned ISO 3166-1 alpha-2 code
fn canonicalize_nationality(env: &Env, nationality: &String) -> Result<String, ScoutChainError> {
    let mut buf = [0u8; MAX_STRING_LEN as usize];
    let (start, end) = trim_upper_into(nationality, &mut buf)?;
    let bytes = &buf[start..end];
    if bytes.len() != 2 {
        return Err(ScoutChainError::InvalidInput);
    }

    if !bytes[0].is_ascii_uppercase() || !bytes[1].is_ascii_uppercase() {
        return Err(ScoutChainError::InvalidInput);
    }
    if !types::is_valid_alpha2(&[bytes[0], bytes[1]]) {
        return Err(ScoutChainError::InvalidInput);
    }

    Ok(String::from_bytes(env, bytes))
}

/// Normalize a filter input (region or position) for query matching.
/// Uses the same canonicalization logic but allows empty strings (meaning "no filter").
fn normalize_filter_region(env: &Env, region: &String) -> Result<String, ScoutChainError> {
    if region.is_empty() {
        return Ok(String::from_str(env, ""));
    }
    canonicalize_region(env, region)
}

fn normalize_filter_position(env: &Env, position: &String) -> Result<String, ScoutChainError> {
    if position.is_empty() {
        return Ok(String::from_str(env, ""));
    }
    canonicalize_position(env, position)
}

#[contract]
pub struct RegistrationContract;

#[contractimpl]
impl RegistrationContract {
    // -------------------------------------------------------------------------
    // Admin
    // -------------------------------------------------------------------------

    // -------------------------------------------------------------------------
    // Constructor (atomic deployment + initialization — issue #1369)
    // -------------------------------------------------------------------------

    /// Soroban constructor: called atomically during `stellar contract deploy`.
    /// Because deployment and initialization are a single transaction, there is
    /// no window in which a third party could front-run this call and claim
    /// the admin role (compare with the old two-step deploy→initialize flow).
    ///
    /// Protocol 22+ required (Soroban constructor support). Existing deployments
    /// that used the old `initialize` entrypoint are unaffected — constructors
    /// only run on new deploys. See `docs/DEPLOYMENT.md` and `docs/VERSIONING.md`.
    pub fn __constructor(env: Env, admin: Address) {
        Self::init_state(&env, &admin);
    }

    /// One-time contract initialisation. Kept for backward compatibility with
    /// already-deployed contracts that were set up via the old two-step flow.
    /// On a freshly deployed contract (which already ran `__constructor`) this
    /// function returns `AlreadyInitialized` immediately and is otherwise a
    /// no-op. New deployments should use the constructor and never call this.
    pub fn initialize(env: Env, admin: Address) -> Result<(), ScoutChainError> {
        if env.storage().instance().has(&DataKey::Initialized) {
            return Err(ScoutChainError::AlreadyInitialized);
        }
        admin.require_auth();
        Self::init_state(&env, &admin);
        Ok(())
    }

    /// Shared initialisation logic used by both `__constructor` and the legacy
    /// `initialize` entrypoint.
    fn init_state(env: &Env, admin: &Address) {
        env.storage().persistent().set(&DataKey::Admin, admin);
        env.storage().persistent().extend_ttl(
            &DataKey::Admin,
            ADMIN_BUMP_LEDGERS,
            ADMIN_BUMP_LEDGERS,
        );
        env.storage().instance().set(&DataKey::Initialized, &true);
        env.storage().instance().set(&DataKey::Paused, &false);
        env.storage().instance().set(&DataKey::PlayerCounter, &0u64);
        env.storage().instance().set(&DataKey::ScoutCounter, &0u64);
        env.storage()
            .instance()
            .set(&DataKey::LivePlayerCount, &0u64);
        env.storage()
            .instance()
            .set(&DataKey::LiveScoutCount, &0u64);
    }

    /// Propose a replacement administrator. The current admin remains active
    /// until the proposed address calls `accept_admin`.
    pub fn propose_admin(env: Env, new_admin: Address) -> Result<(), ScoutChainError> {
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
    pub fn accept_admin(env: Env) -> Result<(), ScoutChainError> {
        let old_admin: Address = env
            .storage()
            .persistent()
            .get(&DataKey::Admin)
            .ok_or(ScoutChainError::NotInitialized)?;
        let new_admin: Address = env
            .storage()
            .persistent()
            .get(&DataKey::PendingAdmin)
            .ok_or(ScoutChainError::PendingAdminNotSet)?;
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
    pub fn transfer_admin(env: Env, new_admin: Address) -> Result<(), ScoutChainError> {
        Self::propose_admin(env, new_admin)
    }

    pub fn pause_contract(env: Env) -> Result<(), ScoutChainError> {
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

    pub fn unpause_contract(env: Env) -> Result<(), ScoutChainError> {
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

    /// Set the per-wallet registration cooldown in seconds (admin only).
    /// Pass `0` to disable the cooldown entirely.
    /// Bounds: `0..=604_800` (7 days).
    pub fn set_reg_cooldown(env: Env, cooldown_secs: u64) -> Result<(), ScoutChainError> {
        let admin = require_admin(&env, &DataKey::Admin, ADMIN_BUMP_LEDGERS)?;
        if cooldown_secs > MAX_REG_COOLDOWN_SECS {
            return Err(ScoutChainError::InvalidCooldown);
        }
        let old = env
            .storage()
            .instance()
            // Dummy `0` discriminator is part of the stored key; see `DataKey::RegCooldownSecs`.
            .get(&DataKey::RegCooldownSecs(0))
            .unwrap_or(DEFAULT_REG_COOLDOWN_SECS);
        env.storage()
            .instance()
            // Dummy `0` discriminator is part of the stored key; see `DataKey::RegCooldownSecs`.
            .set(&DataKey::RegCooldownSecs(0), &cooldown_secs);
        events::reg_cooldown_updated(&env, &admin, old, cooldown_secs);
        Ok(())
    }

    /// Return the current registration cooldown in seconds.
    /// Returns `DEFAULT_REG_COOLDOWN_SECS` (24h) if no override has been set.
    pub fn get_reg_cooldown(env: Env) -> u64 {
        env.storage()
            .instance()
            // Dummy `0` discriminator is part of the stored key; see `DataKey::RegCooldownSecs`.
            .get(&DataKey::RegCooldownSecs(0))
            .unwrap_or(DEFAULT_REG_COOLDOWN_SECS)
    }

    /// Upgrade the contract WASM. Admin auth required.
    /// Persistent storage (including Admin) survives this call.
    pub fn upgrade(
        env: Env,
        new_wasm_hash: soroban_sdk::BytesN<32>,
    ) -> Result<(), ScoutChainError> {
        let admin = require_admin(&env, &DataKey::Admin, ADMIN_BUMP_LEDGERS)?;
        events::contract_upgraded(&env, &admin, &new_wasm_hash);
        env.deployer().update_current_contract_wasm(new_wasm_hash);
        Ok(())
    }

    /// Store the progress contract address so filter_players can resolve
    /// levels at query time (admin only). Freely re-settable — no
    /// first-call-only guard (see `docs/WIRING_REGISTRY_DESIGN.md` for why
    /// this is the majority policy across all four contracts).
    pub fn set_progress_contract(env: Env, addr: Address) -> Result<(), ScoutChainError> {
        let admin = require_admin(&env, &DataKey::Admin, ADMIN_BUMP_LEDGERS)?;
        if !scoutchain_shared_types::verify_peer(&env, &addr, "progress", 0) {
            return Err(ScoutChainError::InvalidPeerContract);
        }
        let epoch = write_wiring_link(
            &env,
            &DataKey::ProgressContract,
            &DataKey::ProgressContractEpoch,
            &addr,
        );
        events::wiring_updated(&env, &admin, "progress_contract", &addr, epoch);
        Ok(())
    }

    /// Store the verification contract that `deregister_player` pushes
    /// erasure tombstones to (admin only, issue #1622). Freely re-settable.
    pub fn set_verification_contract(env: Env, addr: Address) -> Result<(), ScoutChainError> {
        let admin = require_admin(&env, &DataKey::Admin, ADMIN_BUMP_LEDGERS)?;
        if !scoutchain_shared_types::verify_peer(&env, &addr, "verification", 0) {
            return Err(ScoutChainError::InvalidPeerContract);
        }
        env.storage()
            .instance()
            .set(&DataKey::VerificationContract, &addr);
        events::wiring_updated(&env, &admin, "verification_contract", &addr, 0);
        Ok(())
    }

    /// Store the scout_access contract that `deregister_player` pushes
    /// erasure tombstones to (admin only, issue #1622). Freely re-settable.
    pub fn set_scout_access_contract(env: Env, addr: Address) -> Result<(), ScoutChainError> {
        let admin = require_admin(&env, &DataKey::Admin, ADMIN_BUMP_LEDGERS)?;
        if !scoutchain_shared_types::verify_peer(&env, &addr, "scout_access", 0) {
            return Err(ScoutChainError::InvalidPeerContract);
        }
        env.storage()
            .instance()
            .set(&DataKey::ScoutAccessContract, &addr);
        events::wiring_updated(&env, &admin, "scout_access_contract", &addr, 0);
        Ok(())
    }

    /// Return the configured progress contract address, or `None` if the
    /// link has not been configured. Read-only and requires no auth.
    pub fn get_progress_contract(env: Env) -> Option<Address> {
        env.storage().instance().get(&DataKey::ProgressContract)
    }

    /// Returns a snapshot of the single cross-contract peer address pointer
    /// held by this contract (progress), with its address and re-wiring
    /// epoch.
    ///
    /// This is a **read-only** function — it does not require auth, does not
    /// modify state, and is intentionally exempt from the pause/init guards
    /// so it remains callable even on a mis-wired contract, matching
    /// `progress.get_wiring_state()`. See `docs/WIRING_REGISTRY_DESIGN.md`.
    pub fn get_wiring_state(env: Env) -> RegistrationWiringState {
        let progress_contract = read_wiring_link(
            &env,
            &DataKey::ProgressContract,
            &DataKey::ProgressContractEpoch,
        );
        RegistrationWiringState { progress_contract }
    }

    /// Update a player's progress level. Only callable by the registered progress contract.
    pub fn set_player_level(
        env: Env,
        player_id: u64,
        level: ProgressLevel,
    ) -> Result<(), ScoutChainError> {
        let progress_contract: Address = env
            .storage()
            .instance()
            .get(&DataKey::ProgressContract)
            .ok_or(ScoutChainError::Unauthorized)?;
        progress_contract.require_auth();

        // Use the stored profile directly rather than `load_player` — the
        // latter live-resolves the level via a cross-call back into the
        // calling progress contract, which is already on the call stack
        // here (it invoked set_player_level) and would trigger a disallowed
        // contract re-entry. `PlayerLevel` is persisted on this contract's
        // own profile record (set by `register_player`, `admin_seed_player`,
        // and this function itself), so the previous index bucket is known
        // from storage — remove the player only from its previous buckets,
        // falling back to a full sweep when the stored level is absent
        // (e.g. a player seeded before PlayerLevel was tracked).
        let mut stored = Self::load_stored_player(&env, player_id)?;
        let region = stored.vitals.region.clone();

        if let Some(prev) = env
            .storage()
            .persistent()
            .get::<_, ProgressLevel>(&DataKey::PlayerLevel(player_id))
        {
            Self::region_index_delete(&env, &prev, &region, player_id);
            Self::level_index_delete(&env, &prev, player_id);
        } else {
            for lvl in [
                ProgressLevel::Unverified,
                ProgressLevel::VerifiedIdentity,
                ProgressLevel::PerformanceMilestones,
                ProgressLevel::EliteTier,
            ] {
                Self::region_index_delete(&env, &lvl, &region, player_id);
                Self::level_index_delete(&env, &lvl, player_id);
            }
        }
        Self::region_index_insert(&env, &level, &region, player_id);
        Self::level_index_insert(&env, &level, player_id);

        stored.updated_at = env.ledger().timestamp();
        env.storage()
            .persistent()
            .set(&DataKey::Player(player_id), &stored);
        env.storage()
            .persistent()
            .set(&DataKey::PlayerLevel(player_id), &level);
        env.storage().persistent().extend_ttl(
            &DataKey::PlayerLevel(player_id),
            PERSISTENT_TTL_MIN,
            PERSISTENT_TTL_MAX,
        );
        events::player_level_synced(&env, player_id, &progress_contract, &level);
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Player registration
    // -------------------------------------------------------------------------

    /// Register a new player profile at Level 0 (Unverified).
    /// `ipfs_hashes` — list of IPFS/Arweave CIDs for highlight reels and photos.
    pub fn register_player(
        env: Env,
        wallet: Address,
        vitals: PlayerVitals,
        ipfs_hashes: Vec<String>,
    ) -> Result<u64, ScoutChainError> {
        Self::require_not_paused(&env)?;
        Self::require_initialized(&env)?;
        wallet.require_auth();

        // Per-caller cooldown: reject rapid re-registration attempts from the
        // same wallet.  The cooldown protects against sybil registrations where
        // a set of freshly-generated wallets spam the entrypoint.
        Self::enforce_reg_cooldown(&env, &DataKey::PlayerRegLastSent(wallet.clone()))?;

        // Prevent duplicate registrations
        if env
            .storage()
            .persistent()
            .has(&DataKey::PlayerByWallet(wallet.clone()))
        {
            return Err(ScoutChainError::AlreadyRegistered);
        }

        // Enforce player cap to bound filter_players slow-path scan cost.
        let player_count: u64 = env
            .storage()
            .persistent()
            .get(&DataKey::PlayerIndex)
            .map(|v: Vec<u64>| v.len() as u64)
            .unwrap_or(0);
        if player_count >= MAX_PLAYERS {
            return Err(ScoutChainError::PlayerCapReached);
        }

        // Validate player age: must be at least MIN_PLAYER_AGE
        if vitals.age == 0 || vitals.age < MIN_PLAYER_AGE {
            return Err(ScoutChainError::InvalidInput);
        }

        // Validate vitals string lengths (pre-canonicalization bounds)
        if vitals.position.len() > MAX_STRING_LEN
            || vitals.region.len() > MAX_STRING_LEN
            || vitals.nationality.len() > MAX_STRING_LEN
        {
            return Err(ScoutChainError::InvalidInput);
        }

        // Canonicalize and validate vitals fields
        let canon_position = canonicalize_position(&env, &vitals.position)?;
        let canon_region = canonicalize_region(&env, &vitals.region)?;
        let canon_nationality = canonicalize_nationality(&env, &vitals.nationality)?;

        // Validate age upper bound
        if vitals.age > MAX_PLAYER_AGE {
            return Err(ScoutChainError::InvalidInput);
        }

        // Validate ipfs_hashes: count bounds, CID syntax, no duplicates.
        Self::validate_content_hashes(&ipfs_hashes)?;

        let player_id = Self::next_player_id(&env)?;
        let now = env.ledger().timestamp();

        let profile = StoredPlayerProfile {
            player_id,
            wallet: wallet.clone(),
            vitals: PlayerVitals {
                age: vitals.age,
                position: canon_position,
                region: canon_region,
                nationality: canon_nationality,
            },
            ipfs_hashes,
            registered_at: now,
            updated_at: now,
        };

        env.storage()
            .persistent()
            .set(&DataKey::Player(player_id), &profile);
        env.storage()
            .persistent()
            .set(&DataKey::PlayerByWallet(wallet.clone()), &player_id);
        env.storage()
            .persistent()
            .set(&DataKey::PlayerLevel(player_id), &ProgressLevel::Unverified);
        env.storage().persistent().extend_ttl(
            &DataKey::PlayerLevel(player_id),
            PERSISTENT_TTL_MIN,
            PERSISTENT_TTL_MAX,
        );

        // Add to player index
        let mut player_ids: Vec<u64> = env
            .storage()
            .persistent()
            .get(&DataKey::PlayerIndex)
            .unwrap_or_else(|| Vec::new(&env));
        player_ids.push_back(player_id);
        env.storage()
            .persistent()
            .set(&DataKey::PlayerIndex, &player_ids);

        // Add to composite (level, region) index — starts at Unverified
        Self::region_index_insert(
            &env,
            &ProgressLevel::Unverified,
            &profile.vitals.region,
            player_id,
        );
        Self::level_index_insert(&env, &ProgressLevel::Unverified, player_id);

        // Increment live player count
        Self::increment_live_player_count(&env)?;

        // Record cooldown timestamp so a repeated attempt from the same wallet
        // within the cooldown window is rejected.
        env.storage()
            .persistent()
            .set(&DataKey::PlayerRegLastSent(wallet.clone()), &now);
        env.storage().persistent().extend_ttl(
            &DataKey::PlayerRegLastSent(wallet.clone()),
            PERSISTENT_TTL_MIN,
            PERSISTENT_TTL_MAX,
        );

        events::player_registered(&env, player_id, &wallet);
        Ok(player_id)
    }

    /// Update a player's IPFS content hashes (player auth required).
    ///
    /// `ipfs_hashes` replaces the stored list and is subject to the same rules
    /// as `register_player`: 1..=10 entries, each a valid CID (see
    /// `scoutchain_shared_types::validate_cid`), no duplicates. Any violation
    /// returns `InvalidInput` and leaves the stored profile unchanged.
    pub fn update_profile(
        env: Env,
        player_id: u64,
        ipfs_hashes: Vec<String>,
    ) -> Result<(), ScoutChainError> {
        Self::require_not_paused(&env)?;
        Self::require_initialized(&env)?;
        let mut profile = Self::load_stored_player(&env, player_id)?;
        profile.wallet.require_auth();
        Self::validate_content_hashes(&ipfs_hashes)?;
        profile.ipfs_hashes = ipfs_hashes;
        profile.updated_at = env.ledger().timestamp();
        env.storage()
            .persistent()
            .set(&DataKey::Player(player_id), &profile);
        // Bump the Player entry explicitly after the write rather than relying
        // on the read-side extension in `load_stored_player`.
        env.storage().persistent().extend_ttl(
            &DataKey::Player(player_id),
            PERSISTENT_TTL_MIN,
            PERSISTENT_TTL_MAX,
        );
        events::profile_updated(&env, player_id, &profile.wallet);
        Ok(())
    }

    /// Deregister a player profile (admin only, GDPR right-to-erasure).
    /// Start erasure for a player (admin only): deactivates the player and
    /// records `ErasurePending(player_id)`, which authorises the
    /// `purge_player_data` entrypoints on progress / verification /
    /// scout_access. `deregister_player` completes the erasure. Idempotent.
    pub fn begin_erasure(env: Env, player_id: u64) -> Result<(), ScoutChainError> {
        require_admin(&env, &DataKey::Admin, ADMIN_BUMP_LEDGERS)?;
        Self::load_stored_player(&env, player_id)?;
        env.storage()
            .persistent()
            .set(&DataKey::PlayerDeactivated(player_id), &true);
        env.storage()
            .persistent()
            .set(&DataKey::ErasurePending(player_id), &true);
        env.storage().persistent().extend_ttl(
            &DataKey::ErasurePending(player_id),
            PERSISTENT_TTL_MIN,
            PERSISTENT_TTL_MAX,
        );
        Ok(())
    }

    /// Whether `begin_erasure` has been called for the player and erasure has
    /// not yet been completed by `deregister_player`.
    pub fn is_erasure_pending(env: Env, player_id: u64) -> bool {
        env.storage()
            .persistent()
            .get::<DataKey, bool>(&DataKey::ErasurePending(player_id))
            .unwrap_or(false)
    }

    /// Check used by the purging contracts: `true` when erasure is pending or
    /// the player no longer exists (so purges can be re-run after deregister).
    pub fn is_erasure_authorized(env: Env, player_id: u64) -> bool {
        Self::is_erasure_pending(env.clone(), player_id)
            || !env.storage().persistent().has(&DataKey::Player(player_id))
    }

    pub fn deregister_player(env: Env, player_id: u64) -> Result<(), ScoutChainError> {
        let admin = require_admin(&env, &DataKey::Admin, ADMIN_BUMP_LEDGERS)?;
        let profile = Self::load_stored_player(&env, player_id)?;
        // Read stored level directly — do NOT use resolve_level (which falls
        // back to a cross-contract call that could differ from the bucket the
        // player is actually indexed under).
        let level: ProgressLevel = env
            .storage()
            .persistent()
            .get(&DataKey::PlayerLevel(player_id))
            .unwrap_or(ProgressLevel::Unverified);
        let region = profile.vitals.region.clone();

        env.storage()
            .persistent()
            .remove(&DataKey::Player(player_id));
        env.storage()
            .persistent()
            .remove(&DataKey::PlayerByWallet(profile.wallet.clone()));
        env.storage()
            .persistent()
            .remove(&DataKey::PlayerLevel(player_id));
        // Remove deactivation flag if present.
        env.storage()
            .persistent()
            .remove(&DataKey::PlayerDeactivated(player_id));
        // Erasure is complete: clear the interlock marker.
        env.storage()
            .persistent()
            .remove(&DataKey::ErasurePending(player_id));
        // Remove the player's self-service hidden flag if present.
        env.storage()
            .persistent()
            .remove(&DataKey::PlayerHidden(player_id));

        // Remove from player index
        let mut player_ids: Vec<u64> = env
            .storage()
            .persistent()
            .get(&DataKey::PlayerIndex)
            .unwrap_or_else(|| Vec::new(&env));
        if let Some(pos) = player_ids.iter().position(|id| id == player_id) {
            player_ids.remove(pos as u32);
            env.storage()
                .persistent()
                .set(&DataKey::PlayerIndex, &player_ids);
        }

        // Remove from composite (level, region) index.
        Self::region_index_delete(&env, &level, &profile.vitals.region, player_id);
        // Remove from per-level sub-index.
        Self::level_index_delete(&env, &level, player_id);

        // Decrement live player count (saturating to avoid underflow)
        let live: u64 = env
            .storage()
            .instance()
            .get(&DataKey::LivePlayerCount)
            .unwrap_or(0u64);
        env.storage()
            .instance()
            .set(&DataKey::LivePlayerCount, &live.saturating_sub(1));

        // Clear any deactivation flag so a future re-registration or id-reuse
        // does not inherit a stale deactivated status.
        env.storage()
            .persistent()
            .remove(&DataKey::PlayerDeactivated(player_id));

        // PlayerRegLastSent is intentionally preserved so that a rapid
        // re-registration from the same wallet is still subject to the
        // per-wallet cooldown.

        // Push erasure tombstones to wired contracts (issue #1622).
        // This ensures that even if the registration contract is later unwired,
        // the other contracts still have local tombstones that block writes.
        if let Some(progress_addr) = env
            .storage()
            .instance()
            .get::<DataKey, Address>(&DataKey::ProgressContract)
        {
            progress_contract::Client::new(&env, &progress_addr).mark_player_erased(&player_id);
        }
        if let Some(verification_addr) = env
            .storage()
            .instance()
            .get::<DataKey, Address>(&DataKey::VerificationContract)
        {
            verification_contract::Client::new(&env, &verification_addr)
                .mark_player_erased(&player_id);
        }
        if let Some(scout_access_addr) = env
            .storage()
            .instance()
            .get::<DataKey, Address>(&DataKey::ScoutAccessContract)
        {
            scout_access_contract::Client::new(&env, &scout_access_addr)
                .mark_player_erased(&player_id);
        }

        events::player_deregistered(&env, player_id, &level, &region, &admin);
        Ok(())
    }

    /// Deregister a scout profile (admin only, GDPR right-to-erasure; #1641).
    ///
    /// Removes `Scout(id)`, `ScoutByWallet(wallet)` and `ScoutDeactivated(id)`
    /// and decrements `LiveScoutCount`. `ScoutRegLastSent` is preserved so a
    /// rapid re-registration from the same wallet is still rate-limited.
    /// scout_access treats a missing scout profile as not allowed, so a
    /// deregistered wallet cannot keep acting there (fails closed).
    pub fn deregister_scout(env: Env, scout_id: u64) -> Result<(), ScoutChainError> {
        let admin = require_admin(&env, &DataKey::Admin, ADMIN_BUMP_LEDGERS)?;
        let profile: ScoutProfile = env
            .storage()
            .persistent()
            .get(&DataKey::Scout(scout_id))
            .ok_or(ScoutChainError::ScoutNotFound)?;

        env.storage().persistent().remove(&DataKey::Scout(scout_id));
        env.storage()
            .persistent()
            .remove(&DataKey::ScoutByWallet(profile.wallet.clone()));
        env.storage()
            .persistent()
            .remove(&DataKey::ScoutDeactivated(scout_id));

        let live: u64 = env
            .storage()
            .instance()
            .get(&DataKey::LiveScoutCount)
            .unwrap_or(0u64);
        env.storage()
            .instance()
            .set(&DataKey::LiveScoutCount, &live.saturating_sub(1));

        events::scout_deregistered(&env, scout_id, &profile.wallet, &admin);
        Ok(())
    }

    /// Deactivate a player (admin only).
    ///
    /// Sets a `PlayerDeactivated(player_id)` flag that causes `filter_players`
    /// to skip this player. The on-chain profile, progress history, and all
    /// milestone data are fully preserved and still accessible via `get_player`.
    pub fn deactivate_player(env: Env, player_id: u64) -> Result<(), ScoutChainError> {
        let admin = require_admin(&env, &DataKey::Admin, ADMIN_BUMP_LEDGERS)?;
        // Ensure the player actually exists before setting the flag.
        Self::load_stored_player(&env, player_id)?;
        // Idempotency: if already deactivated, return silently without a
        // duplicate event (prevents polluting the indexer event history).
        if env
            .storage()
            .persistent()
            .has(&DataKey::PlayerDeactivated(player_id))
        {
            return Ok(());
        }
        env.storage()
            .persistent()
            .set(&DataKey::PlayerDeactivated(player_id), &true);
        // Extend TTL so the flag is not silently archived and the player
        // does not reappear in discovery results.
        env.storage().persistent().extend_ttl(
            &DataKey::PlayerDeactivated(player_id),
            PERSISTENT_TTL_MIN,
            PERSISTENT_TTL_MAX,
        );
        events::player_deactivated(&env, player_id, &admin);
        Ok(())
    }

    /// Reactivate a previously deactivated player (admin only).
    ///
    /// Clears the `PlayerDeactivated(player_id)` flag, making the player
    /// visible in `filter_players` results again.
    pub fn reactivate_player(env: Env, player_id: u64) -> Result<(), ScoutChainError> {
        let admin = require_admin(&env, &DataKey::Admin, ADMIN_BUMP_LEDGERS)?;
        // Ensure the player actually exists.
        Self::load_stored_player(&env, player_id)?;
        // Idempotency: if not currently deactivated, return silently without
        // a duplicate event.
        if !env
            .storage()
            .persistent()
            .has(&DataKey::PlayerDeactivated(player_id))
        {
            return Ok(());
        }
        env.storage()
            .persistent()
            .remove(&DataKey::PlayerDeactivated(player_id));
        events::player_reactivated(&env, player_id, &admin);
        Ok(())
    }

    /// Player-controlled discovery visibility (player auth required).
    ///
    /// `visible = false` sets the `PlayerHidden(player_id)` flag, which makes
    /// `filter_players` skip the player; `visible = true` removes it. The flag
    /// key exists only while the player is hidden.
    ///
    /// This is separate from the admin-owned `PlayerDeactivated` flag, and
    /// admin deactivation is authoritative: hiding is always allowed, but
    /// `visible = true` on a deactivated player fails with `PlayerDeactivated`
    /// (this also covers a player with erasure pending, since `begin_erasure`
    /// deactivates). Calls that do not change the stored flag return `Ok`
    /// without emitting an event.
    ///
    /// Hiding is a discovery control only: `get_player` and the other
    /// direct-by-id getters still return the profile (on-chain reads cannot be
    /// gated per caller), and scouts can still `pay_to_contact` the player.
    pub fn set_profile_visibility(
        env: Env,
        player_id: u64,
        visible: bool,
    ) -> Result<(), ScoutChainError> {
        Self::require_not_paused(&env)?;
        Self::require_initialized(&env)?;
        let profile = Self::load_stored_player(&env, player_id)?;
        profile.wallet.require_auth();

        let key = DataKey::PlayerHidden(player_id);
        let currently_hidden = env.storage().persistent().has(&key);
        if visible {
            if env
                .storage()
                .persistent()
                .has(&DataKey::PlayerDeactivated(player_id))
            {
                return Err(ScoutChainError::PlayerDeactivated);
            }
            if !currently_hidden {
                return Ok(());
            }
            env.storage().persistent().remove(&key);
        } else {
            if currently_hidden {
                return Ok(());
            }
            env.storage().persistent().set(&key, &true);
            // Keep the flag alive as long as the profile so a hidden player
            // does not silently reappear in discovery when the flag archives.
            env.storage()
                .persistent()
                .extend_ttl(&key, PERSISTENT_TTL_MIN, PERSISTENT_TTL_MAX);
        }
        events::profile_visibility_changed(&env, player_id, &profile.wallet, visible);
        Ok(())
    }

    /// Whether the player is currently discoverable through `filter_players`:
    /// `true` only when the profile exists, the player has not hidden it, and
    /// the admin has not deactivated it. Never errors: returns `false` for
    /// unknown or deregistered ids.
    ///
    /// Use `is_player_hidden` / `is_player_deactivated` to tell which flag is
    /// responsible.
    pub fn is_profile_visible(env: Env, player_id: u64) -> bool {
        let storage = env.storage().persistent();
        storage.has(&DataKey::Player(player_id))
            && !storage.has(&DataKey::PlayerHidden(player_id))
            && !storage
                .get::<DataKey, bool>(&DataKey::PlayerDeactivated(player_id))
                .unwrap_or(false)
    }

    /// Raw player-controlled hidden flag (`PlayerHidden`), independent of
    /// admin deactivation. Used by the indexer and reconciler to mirror
    /// `players.hidden`. Returns `false` for unknown or deregistered ids.
    pub fn is_player_hidden(env: Env, player_id: u64) -> bool {
        env.storage()
            .persistent()
            .has(&DataKey::PlayerHidden(player_id))
    }

    /// Deactivate a scout (admin only).
    ///
    /// Sets a `ScoutDeactivated(scout_id)` flag that causes `get_scout_status`
    /// to return `Deactivated`. The on-chain profile is fully preserved and
    /// still accessible via `get_scout`.
    pub fn deactivate_scout(env: Env, scout_id: u64) -> Result<(), ScoutChainError> {
        let admin = require_admin(&env, &DataKey::Admin, ADMIN_BUMP_LEDGERS)?;
        // Ensure the scout actually exists before setting the flag.
        let exists = env.storage().persistent().has(&DataKey::Scout(scout_id));
        if !exists {
            return Err(ScoutChainError::ScoutNotFound);
        }
        // Idempotency (#1658): an already-deactivated scout gets no
        // duplicate event, mirroring deactivate_player.
        if env
            .storage()
            .persistent()
            .has(&DataKey::ScoutDeactivated(scout_id))
        {
            return Ok(());
        }
        env.storage()
            .persistent()
            .set(&DataKey::ScoutDeactivated(scout_id), &true);
        // Extend TTL so the flag is not archived, which would silently
        // reactivate the scout.
        env.storage().persistent().extend_ttl(
            &DataKey::ScoutDeactivated(scout_id),
            PERSISTENT_TTL_MIN,
            PERSISTENT_TTL_MAX,
        );
        events::scout_deactivated(&env, scout_id, &admin);
        Ok(())
    }

    /// Reactivate a previously deactivated scout (admin only).
    ///
    /// Clears the `ScoutDeactivated(scout_id)` flag, making the scout
    /// active again.
    pub fn reactivate_scout(env: Env, scout_id: u64) -> Result<(), ScoutChainError> {
        let admin = require_admin(&env, &DataKey::Admin, ADMIN_BUMP_LEDGERS)?;
        // Ensure the scout actually exists.
        let exists = env.storage().persistent().has(&DataKey::Scout(scout_id));
        if !exists {
            return Err(ScoutChainError::ScoutNotFound);
        }
        // Idempotency (#1658): reactivating an active scout is a silent no-op.
        if !env
            .storage()
            .persistent()
            .has(&DataKey::ScoutDeactivated(scout_id))
        {
            return Ok(());
        }
        env.storage()
            .persistent()
            .remove(&DataKey::ScoutDeactivated(scout_id));
        events::scout_reactivated(&env, scout_id, &admin);
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Scout registration
    // -------------------------------------------------------------------------

    /// Register a new scout profile.
    pub fn register_scout(
        env: Env,
        wallet: Address,
        region: String,
    ) -> Result<u64, ScoutChainError> {
        Self::require_not_paused(&env)?;
        Self::require_initialized(&env)?;
        wallet.require_auth();

        // Same check order as register_player (#1660): cooldown, then
        // duplicate, then input validation.
        Self::enforce_reg_cooldown(&env, &DataKey::ScoutRegLastSent(wallet.clone()))?;

        if env
            .storage()
            .persistent()
            .has(&DataKey::ScoutByWallet(wallet.clone()))
        {
            return Err(ScoutChainError::AlreadyRegistered);
        }

        let canon_region = canonicalize_region(&env, &region)?;
        Self::require_scout_capacity(&env)?;

        let scout_id = Self::next_scout_id(&env)?;
        let now = env.ledger().timestamp();
        let profile = ScoutProfile {
            scout_id,
            wallet: wallet.clone(),
            region: canon_region,
            verified: false,
            verification: ScoutVerificationRecord {
                verified: false,
                verified_by: None,
                verified_at: None,
                evidence_ref: None,
                method: None,
                revoked_at: None,
                revoked_reason: None,
            },
            // Reuse `now` instead of calling env.ledger().timestamp() a second time.
            registered_at: now,
        };

        env.storage()
            .persistent()
            .set(&DataKey::Scout(scout_id), &profile);
        env.storage().persistent().extend_ttl(
            &DataKey::Scout(scout_id),
            PERSISTENT_TTL_MIN,
            PERSISTENT_TTL_MAX,
        );
        env.storage()
            .persistent()
            .set(&DataKey::ScoutByWallet(wallet.clone()), &scout_id);
        // Extend TTL on ScoutByWallet so scout_access can look up the scout
        // by wallet even after the key would otherwise be archived.
        env.storage().persistent().extend_ttl(
            &DataKey::ScoutByWallet(wallet.clone()),
            PERSISTENT_TTL_MIN,
            PERSISTENT_TTL_MAX,
        );

        // Record cooldown timestamp.
        env.storage()
            .persistent()
            .set(&DataKey::ScoutRegLastSent(wallet.clone()), &now);
        env.storage().persistent().extend_ttl(
            &DataKey::ScoutRegLastSent(wallet.clone()),
            PERSISTENT_TTL_MIN,
            PERSISTENT_TTL_MAX,
        );

        // Increment live scout count
        Self::increment_live_scout_count(&env)?;

        events::scout_registered(&env, scout_id, &wallet);
        Ok(scout_id)
    }

    /// Seed a player profile directly using admin authority.
    ///
    /// Seeded legacy data is held to the same content-hash policy as
    /// `register_player`: every entry in `ipfs_hashes` must be a valid CID and
    /// the list must be free of duplicates, otherwise `InvalidInput` is
    /// returned so a migration surfaces bad source data instead of copying it.
    #[allow(clippy::too_many_arguments)]
    pub fn admin_seed_player(
        env: Env,
        wallet: Address,
        vitals: PlayerVitals,
        ipfs_hashes: Vec<String>,
        level: ProgressLevel,
        player_id: u64,
        registered_at: u64,
        updated_at: u64,
    ) -> Result<u64, ScoutChainError> {
        require_admin(&env, &DataKey::Admin, ADMIN_BUMP_LEDGERS)?;
        Self::require_not_paused(&env)?;
        Self::require_initialized(&env)?;

        if env.storage().persistent().has(&DataKey::Player(player_id)) {
            return Err(ScoutChainError::AlreadyRegistered);
        }
        // The wallet must not already own a (necessarily different) player ID.
        if env
            .storage()
            .persistent()
            .has(&DataKey::PlayerByWallet(wallet.clone()))
        {
            return Err(ScoutChainError::AlreadyRegistered);
        }

        if vitals.age == 0 || vitals.age < MIN_PLAYER_AGE {
            return Err(ScoutChainError::InvalidInput);
        }
        let canon_position = canonicalize_position(&env, &vitals.position)?;
        let canon_region = canonicalize_region(&env, &vitals.region)?;
        let canon_nationality = canonicalize_nationality(&env, &vitals.nationality)?;

        if vitals.age > MAX_PLAYER_AGE {
            return Err(ScoutChainError::InvalidInput);
        }
        Self::validate_content_hashes(&ipfs_hashes)?;

        let stored = StoredPlayerProfile {
            player_id,
            wallet: wallet.clone(),
            vitals: PlayerVitals {
                age: vitals.age,
                position: canon_position,
                region: canon_region,
                nationality: canon_nationality,
            },
            ipfs_hashes,
            registered_at,
            updated_at,
        };

        env.storage()
            .persistent()
            .set(&DataKey::Player(player_id), &stored);
        env.storage()
            .persistent()
            .set(&DataKey::PlayerByWallet(wallet.clone()), &player_id);
        env.storage()
            .persistent()
            .set(&DataKey::PlayerLevel(player_id), &level);
        env.storage().persistent().extend_ttl(
            &DataKey::PlayerLevel(player_id),
            PERSISTENT_TTL_MIN,
            PERSISTENT_TTL_MAX,
        );

        let mut player_ids: Vec<u64> = env
            .storage()
            .persistent()
            .get(&DataKey::PlayerIndex)
            .unwrap_or_else(|| Vec::new(&env));
        let is_new_player = !player_ids.iter().any(|id| id == player_id);
        if is_new_player {
            player_ids.push_back(player_id);
            env.storage()
                .persistent()
                .set(&DataKey::PlayerIndex, &player_ids);
        }

        Self::region_index_insert(&env, &level, &stored.vitals.region, player_id);
        Self::level_index_insert(&env, &level, player_id);

        // Increment live player count only for new entries
        if is_new_player {
            Self::increment_live_player_count(&env)?;
        }

        events::player_registered(&env, player_id, &wallet);
        Ok(player_id)
    }

    /// Seed a scout profile directly using admin authority.
    pub fn admin_seed_scout(
        env: Env,
        wallet: Address,
        region: String,
        scout_id: u64,
        registered_at: u64,
        verified: bool,
    ) -> Result<u64, ScoutChainError> {
        let admin = require_admin(&env, &DataKey::Admin, ADMIN_BUMP_LEDGERS)?;
        Self::require_not_paused(&env)?;
        Self::require_initialized(&env)?;

        if env.storage().persistent().has(&DataKey::Scout(scout_id)) {
            return Err(ScoutChainError::AlreadyRegistered);
        }
        Self::require_scout_capacity(&env)?;

        // The wallet must not already own a (necessarily different) scout ID.
        if env
            .storage()
            .persistent()
            .has(&DataKey::ScoutByWallet(wallet.clone()))
        {
            return Err(ScoutChainError::AlreadyRegistered);
        }

        let canon_region = canonicalize_region(&env, &region)?;

        let profile = ScoutProfile {
            scout_id,
            wallet: wallet.clone(),
            region: canon_region,
            verified,
            verification: ScoutVerificationRecord {
                verified,
                verified_by: if verified { Some(admin.clone()) } else { None },
                verified_at: if verified {
                    Some(env.ledger().timestamp())
                } else {
                    None
                },
                evidence_ref: None,
                method: if verified {
                    Some(String::from_str(&env, "admin_manual"))
                } else {
                    None
                },
                revoked_at: None,
                revoked_reason: None,
            },
            registered_at,
        };

        env.storage()
            .persistent()
            .set(&DataKey::Scout(scout_id), &profile);
        env.storage().persistent().extend_ttl(
            &DataKey::Scout(scout_id),
            PERSISTENT_TTL_MIN,
            PERSISTENT_TTL_MAX,
        );
        env.storage()
            .persistent()
            .set(&DataKey::ScoutByWallet(wallet.clone()), &scout_id);
        // Extend TTL on ScoutByWallet so scout_access can look up the scout
        // by wallet even after the key would otherwise be archived.
        env.storage().persistent().extend_ttl(
            &DataKey::ScoutByWallet(wallet.clone()),
            PERSISTENT_TTL_MIN,
            PERSISTENT_TTL_MAX,
        );

        // Increment live scout count
        Self::increment_live_scout_count(&env)?;

        events::scout_registered(&env, scout_id, &wallet);
        Ok(scout_id)
    }

    // -------------------------------------------------------------------------
    // Migration ticket protocol
    // -------------------------------------------------------------------------

    /// Redeem a player migration authorization signed by the player off-chain.
    ///
    /// A relayer with no player private key can call this function to recreate
    /// a player's profile on a freshly deployed contract. The function verifies
    /// the player's ed25519 signature over the canonical authorization message
    /// before writing any state.
    ///
    /// The signed message covers:
    /// `wallet || role(Player=0) || profile_data_hash || new_contract_hint || nonce || expires_at`
    #[allow(clippy::too_many_arguments)]
    pub fn redeem_migration_player(
        env: Env,
        wallet: Address,
        vitals: PlayerVitals,
        ipfs_hashes: Vec<String>,
        level: ProgressLevel,
        player_id: u64,
        registered_at: u64,
        updated_at: u64,
        authorization: MigrationAuthorization,
    ) -> Result<u64, ScoutChainError> {
        Self::require_not_paused(&env)?;
        Self::require_initialized(&env)?;

        if authorization.role != MigrationRole::Player {
            return Err(ScoutChainError::InvalidInput);
        }

        if authorization.wallet != wallet {
            return Err(ScoutChainError::InvalidInput);
        }

        if authorization.expires_at > 0 && authorization.expires_at <= env.ledger().timestamp() {
            return Err(ScoutChainError::InvalidInput);
        }

        if env.storage().persistent().has(&DataKey::MigrationNonce(
            wallet.clone(),
            authorization.nonce,
        )) {
            return Err(ScoutChainError::InvalidInput);
        }

        // Reject malformed or duplicate content hashes before signature
        // verification so a ticket carrying bad legacy data fails with a typed
        // error (admin_seed_player re-checks this as well).
        Self::validate_content_hashes(&ipfs_hashes)?;

        // Canonicalize vitals before hashing and storing
        let canon_position = canonicalize_position(&env, &vitals.position)?;
        let canon_region = canonicalize_region(&env, &vitals.region)?;
        let canon_nationality = canonicalize_nationality(&env, &vitals.nationality)?;

        let canon_vitals = PlayerVitals {
            age: vitals.age,
            position: canon_position,
            region: canon_region,
            nationality: canon_nationality,
        };

        let profile_data_hash = Self::profile_data_hash(
            &env,
            &wallet,
            &canon_vitals,
            &ipfs_hashes,
            player_id,
            registered_at,
            updated_at,
        );
        if authorization.profile_data_hash != profile_data_hash {
            return Err(ScoutChainError::InvalidInput);
        }

        let message = Self::migration_message(&env, &authorization);
        let public_key = Self::address_to_ed25519_key(&env, &wallet);
        // The host traps on an invalid signature, failing the invocation so no state persists.
        // Keep typed role, wallet, expiry, nonce, and hash checks before verification so callers
        // receive meaningful errors for those cases; a bad signature is the exception.
        env.crypto()
            .ed25519_verify(&public_key, &message, &authorization.signature);

        Self::mark_migration_nonce(&env, &wallet, authorization.nonce);

        let result = Self::admin_seed_player(
            env.clone(),
            wallet.clone(),
            canon_vitals,
            ipfs_hashes,
            level,
            player_id,
            registered_at,
            updated_at,
        );
        if result.is_ok() {
            events::migration_redeemed(
                &env,
                &wallet,
                &crate::types::MigrationRole::Player,
                player_id,
                &authorization.new_contract_hint,
            );
        }
        result
    }

    /// Redeem a scout migration authorization signed by the scout off-chain.
    ///
    /// A relayer with no scout private key can call this function to recreate
    /// a scout's profile on a freshly deployed contract. The function verifies
    /// the scout's ed25519 signature over the canonical authorization message
    /// before writing any state.
    ///
    /// The signed message covers:
    /// `wallet || role(Scout=1) || region_hash || new_contract_hint || nonce || expires_at`
    pub fn redeem_migration_scout(
        env: Env,
        wallet: Address,
        region: String,
        scout_id: u64,
        registered_at: u64,
        verified: bool,
        authorization: MigrationAuthorization,
    ) -> Result<u64, ScoutChainError> {
        Self::require_not_paused(&env)?;
        Self::require_initialized(&env)?;

        if authorization.role != MigrationRole::Scout {
            return Err(ScoutChainError::InvalidInput);
        }

        if authorization.wallet != wallet {
            return Err(ScoutChainError::InvalidInput);
        }

        if authorization.expires_at > 0 && authorization.expires_at <= env.ledger().timestamp() {
            return Err(ScoutChainError::InvalidInput);
        }

        if env.storage().persistent().has(&DataKey::MigrationNonce(
            wallet.clone(),
            authorization.nonce,
        )) {
            return Err(ScoutChainError::InvalidInput);
        }

        // Canonicalize region before hashing and storing
        let canon_region = canonicalize_region(&env, &region)?;

        let region_hash = Self::region_hash(&env, &canon_region);
        if authorization.profile_data_hash != region_hash {
            return Err(ScoutChainError::InvalidInput);
        }

        let message = Self::migration_message(&env, &authorization);
        let public_key = Self::address_to_ed25519_key(&env, &wallet);
        // The host traps on an invalid signature, failing the invocation so no state persists.
        // Keep typed role, wallet, expiry, nonce, and hash checks before verification so callers
        // receive meaningful errors for those cases; a bad signature is the exception.
        env.crypto()
            .ed25519_verify(&public_key, &message, &authorization.signature);

        Self::mark_migration_nonce(&env, &wallet, authorization.nonce);

        let result = Self::admin_seed_scout(
            env.clone(),
            wallet.clone(),
            canon_region,
            scout_id,
            registered_at,
            verified,
        );
        if result.is_ok() {
            events::migration_redeemed(
                &env,
                &wallet,
                &crate::types::MigrationRole::Scout,
                scout_id,
                &authorization.new_contract_hint,
            );
        }
        result
    }

    /// Compute a hash of the player profile data for migration authorization.
    fn profile_data_hash(
        env: &Env,
        wallet: &Address,
        vitals: &PlayerVitals,
        ipfs_hashes: &Vec<String>,
        player_id: u64,
        registered_at: u64,
        updated_at: u64,
    ) -> Bytes {
        let mut buf = Bytes::new(env);
        // wallet strkey bytes
        let wallet_str = wallet.to_string();
        buf.append(&wallet_str.to_bytes());
        // vitals.age
        buf.extend_from_array(&vitals.age.to_be_bytes());
        // vitals.position
        buf.append(&vitals.position.to_bytes());
        // vitals.region
        buf.append(&vitals.region.to_bytes());
        // vitals.nationality
        buf.append(&vitals.nationality.to_bytes());
        // ipfs hashes
        for i in 0..ipfs_hashes.len() {
            if let Some(h) = ipfs_hashes.get(i) {
                buf.append(&h.to_bytes());
            }
        }
        // player_id, registered_at, updated_at
        buf.extend_from_array(&player_id.to_be_bytes());
        buf.extend_from_array(&registered_at.to_be_bytes());
        buf.extend_from_array(&updated_at.to_be_bytes());
        env.crypto().sha256(&buf).into()
    }

    /// Compute a hash of the scout region data for migration authorization.
    fn region_hash(env: &Env, region: &String) -> Bytes {
        let mut buf = Bytes::new(env);
        buf.append(&region.to_bytes());
        env.crypto().sha256(&buf).into()
    }

    /// Construct the canonical message that a player/scout signs for migration.
    fn migration_message(env: &Env, auth: &MigrationAuthorization) -> Bytes {
        let mut msg = Bytes::new(env);
        // wallet strkey
        msg.append(&auth.wallet.to_string().to_bytes());
        // role byte
        let role_byte: u8 = match auth.role {
            MigrationRole::Player => 0u8,
            MigrationRole::Scout => 1u8,
        };
        msg.extend_from_array(&[role_byte]);
        // profile_data_hash
        msg.append(&auth.profile_data_hash);
        // new_contract_hint strkey
        msg.append(&auth.new_contract_hint.to_string().to_bytes());
        // nonce
        msg.extend_from_array(&auth.nonce.to_be_bytes());
        // expires_at
        msg.extend_from_array(&auth.expires_at.to_be_bytes());
        msg
    }

    fn mark_migration_nonce(env: &Env, wallet: &Address, nonce: u64) {
        let key = DataKey::MigrationNonce(wallet.clone(), nonce);
        env.storage().persistent().set(&key, &true);
        // Replay protection must survive as long as the contract itself: extend
        // to the max TTL whenever the current TTL is below it (always true for
        // a freshly-written nonce, whose default TTL is far below the max).
        env.storage()
            .persistent()
            .extend_ttl(&key, PERSISTENT_TTL_MAX, PERSISTENT_TTL_MAX);
    }

    /// Derive an ed25519 public key BytesN<32> from a G-address.
    fn address_to_ed25519_key(env: &Env, address: &Address) -> BytesN<32> {
        use soroban_sdk::address_payload::AddressPayload;
        match AddressPayload::from_address(address) {
            Some(AddressPayload::AccountIdPublicKeyEd25519(key)) => key,
            _ => BytesN::from_array(env, &[0u8; 32]),
        }
    }

    // -------------------------------------------------------------------------
    // Queries
    // -------------------------------------------------------------------------

    pub fn get_player(env: Env, player_id: u64) -> Result<PlayerProfile, ScoutChainError> {
        Self::load_player(&env, player_id)
    }

    /// Return the deactivation flag independently of the profile payload.
    /// This keeps indexers and migration tooling from having to inspect raw
    /// storage to preserve the player's visibility state.
    pub fn is_player_deactivated(env: Env, player_id: u64) -> bool {
        env.storage()
            .persistent()
            .get(&DataKey::PlayerDeactivated(player_id))
            .unwrap_or(false)
    }

    /// Recover an archived (or expired-but-not-evicted) player profile by
    /// re-extending its TTL to the core-identity policy value (518,400 ledgers).
    ///
    /// On Soroban protocol 23+, reading an archived entry auto-restores it
    /// within the archival grace period. This entrypoint makes that recovery
    /// explicit and operator-driven, then lifts the entry's TTL out of the
    /// minimal auto-restore window back to the full documented lifetime so it
    /// cannot silently age into permanent eviction.
    ///
    /// Admin-only. Returns `PlayerRecordEvicted` if the entry has already been
    /// fully evicted (key absent) and is no longer recoverable.
    ///
    /// This entrypoint only extends the TTL of the existing entry; it writes no
    /// content, so it deliberately does **not** re-validate `ipfs_hashes`.
    /// Refusing to restore a record because of pre-validation legacy hashes
    /// would let it age into permanent eviction. Such a record can be
    /// corrected afterwards via `update_profile`.
    pub fn restore_player_record(env: Env, player_id: u64) -> Result<(), ScoutChainError> {
        let admin = require_admin(&env, &DataKey::Admin, ADMIN_BUMP_LEDGERS)?;
        let _profile: StoredPlayerProfile = env
            .storage()
            .persistent()
            .get(&DataKey::Player(player_id))
            .ok_or(ScoutChainError::PlayerRecordEvicted)?;
        env.storage().persistent().extend_ttl(
            &DataKey::Player(player_id),
            PERSISTENT_TTL_MIN,
            PERSISTENT_TTL_MAX,
        );
        events::player_record_restored(&env, &admin, player_id);
        Ok(())
    }

    /// Recover an archived (or expired-but-not-evicted) scout profile by
    /// re-extending its TTL to the core-identity policy value (518,400 ledgers).
    ///
    /// See `restore_player_record` for the protocol-23 archival-recovery
    /// semantics. Admin-only. Returns `ScoutRecordEvicted` if the entry has
    /// already been fully evicted (key absent) and is unrecoverable.
    pub fn restore_scout_record(env: Env, scout_id: u64) -> Result<(), ScoutChainError> {
        let admin = require_admin(&env, &DataKey::Admin, ADMIN_BUMP_LEDGERS)?;
        let _profile: ScoutProfile = env
            .storage()
            .persistent()
            .get(&DataKey::Scout(scout_id))
            .ok_or(ScoutChainError::ScoutRecordEvicted)?;
        env.storage().persistent().extend_ttl(
            &DataKey::Scout(scout_id),
            PERSISTENT_TTL_MIN,
            PERSISTENT_TTL_MAX,
        );
        events::scout_record_restored(&env, &admin, scout_id);
        Ok(())
    }

    /// Return a lightweight player summary without IPFS hashes or wallet.
    pub fn get_player_summary(env: Env, player_id: u64) -> Result<PlayerSummary, ScoutChainError> {
        let profile = Self::load_player(&env, player_id)?;
        Ok(Self::to_player_summary(&profile))
    }

    /// Batch-fetch player summaries for up to 20 IDs in a single call.
    /// Missing IDs are skipped (partial hits).
    pub fn get_players(env: Env, ids: Vec<u64>) -> Result<Vec<PlayerSummary>, ScoutChainError> {
        if ids.len() > MAX_BATCH_SIZE {
            return Err(ScoutChainError::InvalidInput);
        }

        let mut summaries = Vec::new(&env);
        // Duplicate IDs are fetched once, in first-occurrence order (#1661).
        let mut seen: Vec<u64> = Vec::new(&env);
        for i in 0..ids.len() {
            if let Some(id) = ids.get(i) {
                if seen.contains(id) {
                    continue;
                }
                seen.push_back(id);
                if let Ok(profile) = Self::load_player(&env, id) {
                    summaries.push_back(Self::to_player_summary(&profile));
                }
            }
        }
        Ok(summaries)
    }

    pub fn get_player_by_wallet(
        env: Env,
        wallet: Address,
    ) -> Result<PlayerProfile, ScoutChainError> {
        let player_id: u64 = env
            .storage()
            .persistent()
            .get(&DataKey::PlayerByWallet(wallet))
            .ok_or(ScoutChainError::PlayerNotFound)?;
        Self::load_player(&env, player_id)
    }

    /// Return just the `player_id` for a given wallet address, without loading
    /// the full `PlayerProfile` (which requires a cross-contract call to the
    /// progress contract for `level`). Used by the scout_access contract to
    /// verify player ownership of an `EvidenceAccessGrant` without paying the
    /// full-profile resolution cost.
    pub fn get_player_id_by_wallet(env: Env, wallet: Address) -> Result<u64, ScoutChainError> {
        env.storage()
            .persistent()
            .get(&DataKey::PlayerByWallet(wallet))
            .ok_or(ScoutChainError::PlayerNotFound)
    }

    pub fn get_player_status(env: Env, player_id: u64) -> Result<PlayerStatus, ScoutChainError> {
        Self::load_stored_player(&env, player_id)?;
        if env
            .storage()
            .persistent()
            .get::<DataKey, bool>(&DataKey::PlayerDeactivated(player_id))
            .unwrap_or(false)
        {
            Ok(PlayerStatus::Deactivated)
        } else {
            Ok(PlayerStatus::Active)
        }
    }

    /// Return the current status of a scout account.
    ///
    /// - `Active`      — scout exists and has not been deactivated.
    /// - `Deactivated` — scout exists but has been soft-deactivated by admin.
    /// - `NotRegistered` — no scout profile found for the given `scout_id`.
    pub fn get_scout_status(env: Env, scout_id: u64) -> ScoutStatus {
        let exists = env.storage().persistent().has(&DataKey::Scout(scout_id));
        if !exists {
            return ScoutStatus::NotRegistered;
        }
        if env
            .storage()
            .persistent()
            .get::<DataKey, bool>(&DataKey::ScoutDeactivated(scout_id))
            .unwrap_or(false)
        {
            ScoutStatus::Deactivated
        } else {
            ScoutStatus::Active
        }
    }

    /// Check whether a scout has been deactivated by admin.
    ///
    /// Returns `true` if the scout exists and has the `ScoutDeactivated` flag set.
    /// Returns `false` if the scout does not exist or is active.
    pub fn is_scout_deactivated(env: Env, scout_id: u64) -> bool {
        let exists = env.storage().persistent().has(&DataKey::Scout(scout_id));
        if !exists {
            return false;
        }
        env.storage()
            .persistent()
            .get::<DataKey, bool>(&DataKey::ScoutDeactivated(scout_id))
            .unwrap_or(false)
    }

    pub fn get_scout(env: Env, scout_id: u64) -> Result<ScoutProfile, ScoutChainError> {
        let profile: ScoutProfile = env
            .storage()
            .persistent()
            .get(&DataKey::Scout(scout_id))
            .ok_or(ScoutChainError::ScoutNotFound)?;
        env.storage().persistent().extend_ttl(
            &DataKey::Scout(scout_id),
            PERSISTENT_TTL_MIN,
            PERSISTENT_TTL_MAX,
        );
        Ok(profile)
    }

    /// Get a scout profile by wallet address. Used by scout_access contract for Pro-tier verification gating.
    pub fn get_scout_by_wallet(env: Env, wallet: Address) -> Result<ScoutProfile, ScoutChainError> {
        let scout_id: u64 = env
            .storage()
            .persistent()
            .get(&DataKey::ScoutByWallet(wallet.clone()))
            .ok_or(ScoutChainError::ScoutNotFound)?;
        Self::get_scout(env, scout_id)
    }

    /// Batch-fetch scout profiles for up to 20 IDs in a single call.
    /// Missing IDs are silently skipped (partial-hit semantics, identical to
    /// `get_players`). The returned vec contains only the profiles that were
    /// found, preserving input order among hits.
    ///
    /// Capped at `MAX_BATCH_SIZE` (20) to bound gas usage per call.
    /// Pass more than 20 IDs → `InvalidInput`.
    pub fn get_scouts(env: Env, ids: Vec<u64>) -> Result<Vec<ScoutProfile>, ScoutChainError> {
        if ids.len() > MAX_BATCH_SIZE {
            return Err(ScoutChainError::InvalidInput);
        }

        let mut profiles = Vec::new(&env);
        // Duplicate IDs are fetched once, in first-occurrence order (#1661).
        let mut seen: Vec<u64> = Vec::new(&env);
        for i in 0..ids.len() {
            if let Some(id) = ids.get(i) {
                if seen.contains(id) {
                    continue;
                }
                seen.push_back(id);
                if let Some(profile) = env
                    .storage()
                    .persistent()
                    .get::<DataKey, ScoutProfile>(&DataKey::Scout(id))
                {
                    env.storage().persistent().extend_ttl(
                        &DataKey::Scout(id),
                        PERSISTENT_TTL_MIN,
                        PERSISTENT_TTL_MAX,
                    );
                    profiles.push_back(profile);
                }
            }
        }
        Ok(profiles)
    }

    /// Verify a scout profile (admin only).
    ///
    /// Calling this on an already-verified scout is a no-op — `verified_at` is
    /// not overwritten once set, preventing accidental timestamp resets.
    pub fn verify_scout(env: Env, scout_id: u64) -> Result<(), ScoutChainError> {
        let admin = require_admin(&env, &DataKey::Admin, ADMIN_BUMP_LEDGERS)?;
        let mut profile: ScoutProfile = env
            .storage()
            .persistent()
            .get(&DataKey::Scout(scout_id))
            .ok_or(ScoutChainError::ScoutNotFound)?;

        // Idempotent: skip re-verification to avoid overwriting verified_at.
        if profile.verified {
            return Ok(());
        }

        profile.verification = ScoutVerificationRecord {
            verified: true,
            verified_by: Some(admin.clone()),
            verified_at: Some(env.ledger().timestamp()),
            evidence_ref: None,
            method: Some(String::from_str(&env, "admin_manual")),
            revoked_at: None,
            revoked_reason: None,
        };
        profile.verified = true;
        env.storage()
            .persistent()
            .set(&DataKey::Scout(scout_id), &profile);
        env.storage().persistent().extend_ttl(
            &DataKey::Scout(scout_id),
            PERSISTENT_TTL_MIN,
            PERSISTENT_TTL_MAX,
        );
        append_scout_verification_history(&env, scout_id, &profile.verification);
        events::scout_verified(&env, scout_id, &profile.wallet, &admin);
        Ok(())
    }

    /// Revoke a scout's verification (admin only).
    ///
    /// Only drops Pro/Elite privileges enforced by `scout_access`; it does not
    /// deactivate the account. The original `verified_by`/`verified_at` evidence
    /// is preserved and `revoked_at`/`revoked_reason` record the revocation.
    /// Unverifying an already-unverified scout returns `InvalidInput`.
    pub fn unverify_scout(env: Env, scout_id: u64, reason: String) -> Result<(), ScoutChainError> {
        let admin = require_admin(&env, &DataKey::Admin, ADMIN_BUMP_LEDGERS)?;
        let mut profile: ScoutProfile = env
            .storage()
            .persistent()
            .get(&DataKey::Scout(scout_id))
            .ok_or(ScoutChainError::ScoutNotFound)?;
        if !profile.verified {
            return Err(ScoutChainError::InvalidInput);
        }
        profile.verified = false;
        profile.verification.verified = false;
        profile.verification.revoked_at = Some(env.ledger().timestamp());
        profile.verification.revoked_reason = Some(reason);
        env.storage()
            .persistent()
            .set(&DataKey::Scout(scout_id), &profile);
        env.storage().persistent().extend_ttl(
            &DataKey::Scout(scout_id),
            PERSISTENT_TTL_MIN,
            PERSISTENT_TTL_MAX,
        );
        append_scout_verification_history(&env, scout_id, &profile.verification);
        events::scout_unverified(&env, scout_id, &profile.wallet, &admin);
        Ok(())
    }

    /// Bounded, append-only history (last `MAX_SCOUT_VERIFICATION_HISTORY`
    /// entries, oldest first) of verification records: one snapshot is
    /// appended on every `verify_scout` and `unverify_scout`.
    pub fn get_scout_verification_history(
        env: Env,
        scout_id: u64,
    ) -> Result<Vec<ScoutVerificationRecord>, ScoutChainError> {
        if !env.storage().persistent().has(&DataKey::Scout(scout_id)) {
            return Err(ScoutChainError::ScoutNotFound);
        }
        Ok(env
            .storage()
            .persistent()
            .get(&DataKey::ScoutVerificationHistory(scout_id))
            .unwrap_or_else(|| Vec::new(&env)))
    }

    /// Lightweight check used by `scout_access`: whether the scout owning
    /// `wallet` is currently verified. Returns `false` for unknown wallets.
    pub fn is_scout_verified(env: Env, wallet: Address) -> bool {
        let Some(scout_id) = env
            .storage()
            .persistent()
            .get::<DataKey, u64>(&DataKey::ScoutByWallet(wallet))
        else {
            return false;
        };
        env.storage()
            .persistent()
            .get::<DataKey, ScoutProfile>(&DataKey::Scout(scout_id))
            .map(|p| p.verified)
            .unwrap_or(false)
    }

    /// Return the number of currently registered players.
    ///
    /// This is a live count: it increments on `register_player` /
    /// `admin_seed_player` and decrements on `deregister_player`, so it
    /// always reflects the actual number of active player profiles rather
    /// than the monotonically-increasing `PlayerCounter` ID allocator.
    /// Get the structured verification record for a scout by ID.
    pub fn get_scout_verification(
        env: Env,
        scout_id: u64,
    ) -> Result<ScoutVerificationRecord, ScoutChainError> {
        let profile: ScoutProfile = env
            .storage()
            .persistent()
            .get(&DataKey::Scout(scout_id))
            .ok_or(ScoutChainError::ScoutNotFound)?;
        Ok(profile.verification)
    }

    pub fn get_player_count(env: Env) -> u64 {
        if !env
            .storage()
            .instance()
            .get::<DataKey, bool>(&DataKey::Initialized)
            .unwrap_or(false)
        {
            return 0;
        }
        env.storage()
            .instance()
            .get(&DataKey::LivePlayerCount)
            .unwrap_or(0u64)
    }

    /// Return the number of currently registered scouts.
    ///
    /// This is a live count: it increments on `register_scout` /
    /// `admin_seed_scout` and remains stable on deactivation, so it
    /// reflects registered scout profiles rather than the ID allocator.
    pub fn get_scout_count(env: Env) -> u64 {
        if !env
            .storage()
            .instance()
            .get::<DataKey, bool>(&DataKey::Initialized)
            .unwrap_or(false)
        {
            return 0;
        }
        env.storage()
            .instance()
            .get(&DataKey::LiveScoutCount)
            .unwrap_or(0u64)
    }

    /// Returns the contract health status.
    ///
    /// Meaningful fields: `initialized`, `paused`.
    /// N/A fields: `pay_to_contact_paused` and `migration_window_open` are always
    /// `false` here; registration has no pay-to-contact breaker and no migration window.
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
        ContractHealth {
            initialized,
            paused,
            pay_to_contact_paused: false,
            migration_window_open: false,
        }
    }

    /// Filter players by region, position, and minimum progress level.
    ///
    /// - Pass an empty string for `region` to match players in any region.
    /// - Pass an empty string for `position` to match players in any position.
    /// - `offset` = 0 starts from the beginning; pass the previously returned
    ///   `next_cursor` value as `offset` to fetch the next page.
    ///   `next_cursor` = 0 in the response means no further results.
    /// - `limit` is clamped to 1..=50 internally.
    /// - Deactivated players (`PlayerDeactivated`, admin-owned) and players who
    ///   hid themselves (`PlayerHidden`, see `set_profile_visibility`) are
    ///   excluded from results. Their profiles are still accessible via
    ///   `get_player`.
    ///
    /// `offset` is a count of eligible (non-deactivated, non-hidden, filter-matching)
    /// entries to skip, NOT a player_id.  `next_cursor` is the count of
    /// eligible entries processed across all pages so far, so passing it
    /// back as `offset` on the next call correctly resumes from where
    /// the previous page ended.
    ///
    /// When `region` is non-empty the composite `PlayersByLevelRegion` index is
    /// used so only matching buckets are loaded.  When `region` is empty the
    /// function falls back to a full `PlayerIndex` scan filtered by level and
    /// position.
    ///
    /// **Pagination loop**: call with `offset = 0, limit = N` for the first
    /// page.  For each subsequent page pass the `next_cursor` from the
    /// previous response as `offset`.  Stop when `has_more` is `false` or
    /// `next_cursor` is `0`.
    pub fn filter_players(
        env: Env,
        region: String,
        position: String,
        min_level: ProgressLevel,
        offset: u32,
        limit: u32,
    ) -> Result<FilterResult, ScoutChainError> {
        Self::require_initialized(&env)?;

        // Normalize filter inputs to match canonical stored values
        let canon_region = normalize_filter_region(&env, &region)?;
        let canon_position = normalize_filter_position(&env, &position)?;

        // `limit == 0` is clamped to 1 (pagination convention, #1720), so the
        // cursor always advances.
        let max_results = limit.clamp(1, 50);
        let region_filter = !canon_region.is_empty();
        let position_filter = !canon_position.is_empty();

        let levels: [ProgressLevel; 4] = [
            ProgressLevel::Unverified,
            ProgressLevel::VerifiedIdentity,
            ProgressLevel::PerformanceMilestones,
            ProgressLevel::EliteTier,
        ];

        let mut results: Vec<PlayerProfile> = Vec::new(&env);
        let mut next_cursor: u64 = 0;

        if region_filter {
            // Fast path: sharded composite (level, region) index. `offset` is a
            // raw index position across the concatenated matching level buckets;
            // reads seek directly to the overlapping shard(s) and examine at most
            // `scan_budget` entries so cost is O(limit), independent of bucket
            // population and of how far into the index the cursor is.
            let scan_budget = max_results.saturating_add(16);
            let mut base: u32 = 0;
            let mut remaining_skip: u32 = offset;
            'outer: for level in levels.iter() {
                if !Self::level_gte(level, &min_level) {
                    continue;
                }
                let id = Self::region_index_id(level, &canon_region);
                let len = sharded_index::len::<PlayersByLevelRegionIndex>(
                    &env,
                    &id,
                    PERSISTENT_TTL_MIN,
                    PERSISTENT_TTL_MAX,
                );
                if remaining_skip >= len {
                    remaining_skip -= len;
                    base = base.saturating_add(len);
                    continue;
                }
                if results.len() >= max_results {
                    next_cursor = base as u64;
                    break 'outer;
                }
                let mut local = remaining_skip;
                remaining_skip = 0;
                let mut examined: u32 = 0;
                while local < len && results.len() < max_results && examined < scan_budget {
                    let chunk_limit = (scan_budget - examined).min(sharded_index::SHARD_CAP);
                    let ids = sharded_index::page::<PlayersByLevelRegionIndex>(
                        &env,
                        &id,
                        local,
                        chunk_limit,
                        PERSISTENT_TTL_MIN,
                        PERSISTENT_TTL_MAX,
                    );
                    if ids.is_empty() {
                        local = len;
                        break;
                    }
                    for player_id in ids.iter() {
                        local = local.saturating_add(1);
                        examined = examined.saturating_add(1);
                        if env
                            .storage()
                            .persistent()
                            .get::<DataKey, bool>(&DataKey::PlayerDeactivated(player_id))
                            .unwrap_or(false)
                        {
                            continue;
                        }
                        if let Ok(profile) = Self::load_player(&env, player_id) {
                            if position_filter && profile.vitals.position != canon_position {
                                continue;
                            }
                            results.push_back(profile);
                            if results.len() >= max_results {
                                break;
                            }
                        }
                    }
                }
                if local < len {
                    next_cursor = base.saturating_add(local) as u64;
                    break 'outer;
                }
                base = base.saturating_add(len);
            }
        } else {
            // Slow path: full PlayerIndex scan — needed when no region is specified.
            let mut skipped: u32 = 0;
            let all_ids: Vec<u64> = env
                .storage()
                .persistent()
                .get(&DataKey::PlayerIndex)
                .unwrap_or_else(|| Vec::new(&env));

            for player_id in all_ids.iter() {
                // Skip deactivated and self-hidden players entirely
                // (don't count toward offset).
                if Self::is_excluded_from_discovery(&env, player_id) {
                    continue;
                }
                if let Ok(profile) = Self::load_player(&env, player_id) {
                    if !Self::level_gte(&profile.level, &min_level) {
                        continue;
                    }
                    if position_filter && profile.vitals.position != canon_position {
                        continue;
                    }
                    if skipped < offset {
                        skipped += 1;
                        continue;
                    }
                    if results.len() >= max_results {
                        next_cursor = (skipped + results.len()) as u64;
                        break;
                    }
                    results.push_back(profile);
                }
            }
        }

        Ok(FilterResult {
            profiles: results,
            next_cursor,
            has_more: next_cursor != 0,
        })
    }

    /// Returns the deployed crate version (from Cargo.toml at build time).
    pub fn version(env: Env) -> String {
        String::from_str(&env, CONTRACT_VERSION)
    }

    /// Stable contract identifier used by the on-chain wiring handshake (#1610).
    pub fn contract_kind(env: Env) -> soroban_sdk::Symbol {
        soroban_sdk::Symbol::new(&env, "registration")
    }

    // -------------------------------------------------------------------------
    // Internal helpers
    // -------------------------------------------------------------------------

    fn require_initialized(env: &Env) -> Result<(), ScoutChainError> {
        if !env
            .storage()
            .instance()
            .get::<DataKey, bool>(&DataKey::Initialized)
            .unwrap_or(false)
        {
            return Err(ScoutChainError::NotInitialized);
        }
        Ok(())
    }

    /// `true` when `filter_players` must skip the player: either the admin
    /// deactivated it or the player hid it.
    fn is_excluded_from_discovery(env: &Env, player_id: u64) -> bool {
        let storage = env.storage().persistent();
        storage.has(&DataKey::PlayerHidden(player_id))
            || storage
                .get::<DataKey, bool>(&DataKey::PlayerDeactivated(player_id))
                .unwrap_or(false)
    }

    fn require_not_paused(env: &Env) -> Result<(), ScoutChainError> {
        if env
            .storage()
            .instance()
            .get::<DataKey, bool>(&DataKey::Paused)
            .unwrap_or(false)
        {
            return Err(ScoutChainError::ContractPaused);
        }
        Ok(())
    }

    /// Enforce the per-caller registration cooldown.
    ///
    /// Reads the last-sent timestamp stored under `last_sent_key`.  If a
    /// timestamp is present and the current ledger time is before
    /// `last_sent + cooldown_secs`, returns `RegistrationCooldown`.
    /// A cooldown of 0 disables the check entirely.
    fn enforce_reg_cooldown(env: &Env, last_sent_key: &DataKey) -> Result<(), ScoutChainError> {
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
                safe_add_u64(last_sent, cooldown_secs).map_err(|_| ScoutChainError::Overflow)?;
            if now < next_allowed {
                return Err(ScoutChainError::RegistrationCooldown);
            }
        }
        Ok(())
    }

    /// Validate a player's content-hash list: 1..=`MAX_IPFS_HASHES` entries,
    /// each a syntactically valid IPFS CID (`validate_cid`: CIDv0 `Qm…` or
    /// CIDv1 base32 `baf…`), with no duplicate entries.
    ///
    /// Empty strings, whitespace, oversized blobs and arbitrary URLs all fail
    /// `validate_cid`. Every failure maps to `InvalidInput`.
    fn validate_content_hashes(hashes: &Vec<String>) -> Result<(), ScoutChainError> {
        let len = hashes.len();
        if len == 0 || len > MAX_IPFS_HASHES {
            return Err(ScoutChainError::InvalidInput);
        }
        for i in 0..len {
            let hash = hashes.get_unchecked(i);
            validate_cid(&hash).map_err(|_| ScoutChainError::InvalidInput)?;
            // Bounded by MAX_IPFS_HASHES, so the quadratic scan is at most 45
            // comparisons.
            for j in 0..i {
                if hashes.get_unchecked(j) == hash {
                    return Err(ScoutChainError::InvalidInput);
                }
            }
        }
        Ok(())
    }

    fn load_stored_player(
        env: &Env,
        player_id: u64,
    ) -> Result<StoredPlayerProfile, ScoutChainError> {
        let profile = env
            .storage()
            .persistent()
            .get(&DataKey::Player(player_id))
            .ok_or(ScoutChainError::PlayerNotFound)?;
        env.storage().persistent().extend_ttl(
            &DataKey::Player(player_id),
            PERSISTENT_TTL_MIN,
            PERSISTENT_TTL_MAX,
        );
        Ok(profile)
    }

    /// Resolve the current level for `player_id` from the progress contract.
    /// Falls back to `Unverified` when no progress contract is configured
    /// (e.g. during tests or before deployment wiring).
    fn resolve_level(env: &Env, player_id: u64) -> ProgressLevel {
        if let Some(level) = env
            .storage()
            .persistent()
            .get::<DataKey, ProgressLevel>(&DataKey::PlayerLevel(player_id))
        {
            return level;
        }

        if let Some(progress_addr) = env
            .storage()
            .instance()
            .get::<DataKey, Address>(&DataKey::ProgressContract)
        {
            let client = progress_contract::Client::new(env, &progress_addr);
            client.get_level(&player_id)
        } else {
            ProgressLevel::Unverified
        }
    }

    fn stored_to_profile(stored: StoredPlayerProfile, level: ProgressLevel) -> PlayerProfile {
        PlayerProfile {
            player_id: stored.player_id,
            wallet: stored.wallet,
            vitals: stored.vitals,
            ipfs_hashes: stored.ipfs_hashes,
            level,
            registered_at: stored.registered_at,
            updated_at: stored.updated_at,
        }
    }

    fn load_player(env: &Env, player_id: u64) -> Result<PlayerProfile, ScoutChainError> {
        let stored = Self::load_stored_player(env, player_id)?;
        let level = Self::resolve_level(env, player_id);
        Ok(Self::stored_to_profile(stored, level))
    }

    fn to_player_summary(profile: &PlayerProfile) -> PlayerSummary {
        PlayerSummary {
            player_id: profile.player_id,
            vitals: profile.vitals.clone(),
            level: profile.level.clone(),
            updated_at: profile.updated_at,
        }
    }

    fn next_player_id(env: &Env) -> Result<u64, ScoutChainError> {
        let id: u64 = env
            .storage()
            .instance()
            .get(&DataKey::PlayerCounter)
            .unwrap_or(0u64);
        let next = safe_add_u64(id, 1).map_err(|_| ScoutChainError::Overflow)?;
        env.storage().instance().set(&DataKey::PlayerCounter, &next);
        Ok(next)
    }

    fn next_scout_id(env: &Env) -> Result<u64, ScoutChainError> {
        let id: u64 = env
            .storage()
            .instance()
            .get(&DataKey::ScoutCounter)
            .unwrap_or(0u64);
        let next = safe_add_u64(id, 1).map_err(|_| ScoutChainError::Overflow)?;
        env.storage().instance().set(&DataKey::ScoutCounter, &next);
        Ok(next)
    }

    /// Increment the O(1) live player counter (checked to prevent overflow).
    fn increment_live_player_count(env: &Env) -> Result<(), ScoutChainError> {
        let count: u64 = env
            .storage()
            .instance()
            .get(&DataKey::LivePlayerCount)
            .unwrap_or(0u64);
        let next = count.checked_add(1).ok_or(ScoutChainError::Overflow)?;
        env.storage()
            .instance()
            .set(&DataKey::LivePlayerCount, &next);
        Ok(())
    }

    /// Reject a new scout once the O(1) live counter reaches `MAX_SCOUTS`.
    fn require_scout_capacity(env: &Env) -> Result<(), ScoutChainError> {
        let count: u64 = env
            .storage()
            .instance()
            .get(&DataKey::LiveScoutCount)
            .unwrap_or(0u64);
        if count >= MAX_SCOUTS {
            return Err(ScoutChainError::ScoutCapReached);
        }
        Ok(())
    }

    /// Increment the O(1) live scout counter (checked to prevent overflow).
    fn increment_live_scout_count(env: &Env) -> Result<(), ScoutChainError> {
        let count: u64 = env
            .storage()
            .instance()
            .get(&DataKey::LiveScoutCount)
            .unwrap_or(0u64);
        let next = count.checked_add(1).ok_or(ScoutChainError::Overflow)?;
        env.storage()
            .instance()
            .set(&DataKey::LiveScoutCount, &next);
        Ok(())
    }

    fn level_gte(level: &ProgressLevel, min_level: &ProgressLevel) -> bool {
        level.rank() >= min_level.rank()
    }

    fn region_index_id(level: &ProgressLevel, region: &String) -> (ProgressLevel, String) {
        (level.clone(), region.clone())
    }

    /// Insert `player_id` into the sharded composite (level, region) index.
    fn region_index_insert(env: &Env, level: &ProgressLevel, region: &String, player_id: u64) {
        let id = Self::region_index_id(level, region);
        sharded_index::insert::<PlayersByLevelRegionIndex>(
            env,
            &id,
            &player_id,
            PERSISTENT_TTL_MIN,
            PERSISTENT_TTL_MAX,
        );
    }

    /// Remove `player_id` from the sharded composite (level, region) index.
    fn region_index_delete(env: &Env, level: &ProgressLevel, region: &String, player_id: u64) {
        let id = Self::region_index_id(level, region);
        sharded_index::remove::<PlayersByLevelRegionIndex>(
            env,
            &id,
            &player_id,
            PERSISTENT_TTL_MIN,
            PERSISTENT_TTL_MAX,
        );
    }

    fn level_index_insert(env: &Env, level: &ProgressLevel, player_id: u64) {
        sharded_index::insert::<PlayersByLevelIndex>(
            env,
            level,
            &player_id,
            PERSISTENT_TTL_MIN,
            PERSISTENT_TTL_MAX,
        );
    }

    fn level_index_delete(env: &Env, level: &ProgressLevel, player_id: u64) {
        sharded_index::remove::<PlayersByLevelIndex>(
            env,
            level,
            &player_id,
            PERSISTENT_TTL_MIN,
            PERSISTENT_TTL_MAX,
        );
    }
}

// =============================================================================
// Tests
// =============================================================================
#[cfg(test)]
mod tests {

    // #1691: admin scout-profile TTL restoration; getters auto-refresh TTL, so
    // inspect TTL directly before exercising the public record getter.
    #[test]
    fn test_restore_scout_record_success_emits_event_and_preserves_profile() {
        use soroban_sdk::testutils::{storage::Persistent as _, Ledger};
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);
        env.ledger().with_mut(|l| {
            l.sequence_number = 100;
            l.max_entry_ttl = PERSISTENT_TTL_MAX + 1;
        });
        let wallet = Address::generate(&env);
        let scout_id = client.register_scout(&wallet, &String::from_str(&env, "FR"));
        env.ledger().with_mut(|l| l.sequence_number = 4_100);
        let key = DataKey::Scout(scout_id);
        let before = env.as_contract(&client.address, || env.storage().persistent().get_ttl(&key));
        client.restore_scout_record(&scout_id);
        assert_eq!(
            env.events().all(),
            soroban_sdk::vec![&env, {
                let e = crate::events::ScoutRecordRestored { admin, scout_id };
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
        let restored = client.get_scout(&scout_id);
        assert_eq!(restored.wallet, wallet);
        assert_eq!(restored.region, String::from_str(&env, "FR"));
    }

    #[test]
    fn test_restore_scout_record_missing_returns_evicted() {
        let env = setup_env();
        let client = deploy(&env, &Address::generate(&env));
        assert_eq!(
            client.try_restore_scout_record(&999u64),
            Err(Ok(ScoutChainError::ScoutRecordEvicted))
        );
    }

    #[test]
    fn test_restore_scout_record_rejects_non_admin() {
        let env = setup_env();
        let client = deploy(&env, &Address::generate(&env));
        let id = client.register_scout(&Address::generate(&env), &String::from_str(&env, "FR"));
        env.mock_auths(&[]);
        assert!(client.try_restore_scout_record(&id).is_err());
    }

    // #1881: admin player-profile TTL restoration. `restore_player_record`
    // only extends `Player(id)`; it does not touch any index entries.
    #[test]
    fn test_restore_player_record_success_emits_event_and_preserves_profile() {
        use soroban_sdk::testutils::{storage::Persistent as _, Ledger};
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);
        env.ledger().with_mut(|l| {
            l.sequence_number = 100;
            l.max_entry_ttl = PERSISTENT_TTL_MAX + 1;
        });
        let wallet = Address::generate(&env);
        let hashes = vec![
            &env,
            String::from_str(&env, "QmRestorePLayerx111111111111111111111111111111"),
        ];
        let player_id = client.register_player(&wallet, &dummy_vitals(&env), &hashes);
        env.ledger().with_mut(|l| l.sequence_number = 4_100);
        let key = DataKey::Player(player_id);
        let before = env.as_contract(&client.address, || env.storage().persistent().get_ttl(&key));
        client.restore_player_record(&player_id);
        assert_eq!(
            env.events().all(),
            soroban_sdk::vec![&env, {
                let e = crate::events::PlayerRecordRestored { admin, player_id };
                (
                    client.address.clone(),
                    soroban_sdk::events::Event::topics(&e, &env),
                    soroban_sdk::events::Event::data(&e, &env),
                )
            },]
        );
        let after = env.as_contract(&client.address, || env.storage().persistent().get_ttl(&key));
        assert!(after > before);
        let restored = client.get_player(&player_id);
        assert_eq!(restored.wallet, wallet);
    }

    #[test]
    fn test_restore_player_record_missing_returns_evicted() {
        let env = setup_env();
        let client = deploy(&env, &Address::generate(&env));
        assert_eq!(
            client.try_restore_player_record(&999u64),
            Err(Ok(ScoutChainError::PlayerRecordEvicted))
        );
    }

    #[test]
    fn test_restore_player_record_rejects_non_admin() {
        let env = setup_env();
        let client = deploy(&env, &Address::generate(&env));
        let hashes = vec![
            &env,
            String::from_str(&env, "QmRestoreAuthx11111111111111111111111111111111"),
        ];
        let id = client.register_player(&Address::generate(&env), &dummy_vitals(&env), &hashes);
        env.mock_auths(&[]);
        assert!(client.try_restore_player_record(&id).is_err());
    }

    use super::*;
    use scoutchain_shared_types::testutils::count_events;
    use soroban_sdk::{
        testutils::{Address as _, Events, MockAuth, MockAuthInvoke},
        vec, Env, IntoVal, String, Symbol,
    };

    fn setup_env() -> Env {
        let env = Env::default();
        env.mock_all_auths();
        env
    }

    /// Deploy with `admin` passed to the constructor (initialization is atomic
    /// with deployment, #1369).
    fn deploy(env: &Env, admin: &Address) -> RegistrationContractClient<'static> {
        let contract_id = env.register(RegistrationContract, (admin.clone(),));
        RegistrationContractClient::new(env, &contract_id)
    }

    /// An already-initialized contract with a throwaway admin.
    fn setup() -> (Env, RegistrationContractClient<'static>) {
        let env = setup_env();
        let client = deploy(&env, &Address::generate(&env));
        (env, client)
    }

    /// `n` distinct, syntactically valid CIDv0 strings (n <= 58).
    fn distinct_cids(env: &Env, n: u32) -> soroban_sdk::Vec<String> {
        const B58: &[u8] = b"123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz";
        let mut out = soroban_sdk::Vec::new(env);
        for i in 0..n {
            let mut buf = *b"QmYwAPJzv5CZsnA625s3Xf2nemtYgPpHdWEz79ojWnPbd1";
            buf[45] = B58[i as usize];
            out.push_back(String::from_bytes(env, &buf));
        }
        out
    }

    fn dummy_vitals(env: &Env) -> PlayerVitals {
        PlayerVitals {
            age: 18,
            position: String::from_str(env, "ST"),
            region: String::from_str(env, "NG"),
            nationality: String::from_str(env, "GH"),
        }
    }

    #[test]
    fn test_migration_nonces_survive_default_persistent_ttl() {
        use soroban_sdk::testutils::storage::Persistent as _;
        use soroban_sdk::testutils::Ledger;

        let (env, client) = setup();
        env.ledger().with_mut(|ledger| {
            ledger.sequence_number = 100;
            ledger.max_entry_ttl = PERSISTENT_TTL_MAX + 1;
        });

        let player_wallet = Address::generate(&env);
        let scout_wallet = Address::generate(&env);
        let player_nonce = 11;
        let scout_nonce = 22;

        env.as_contract(&client.address, || {
            RegistrationContract::mark_migration_nonce(&env, &player_wallet, player_nonce);
            RegistrationContract::mark_migration_nonce(&env, &scout_wallet, scout_nonce);

            assert!(
                env.storage().persistent().get_ttl(&DataKey::MigrationNonce(
                    player_wallet.clone(),
                    player_nonce,
                )) > 5_000
            );
            assert!(
                env.storage()
                    .persistent()
                    .get_ttl(&DataKey::MigrationNonce(scout_wallet.clone(), scout_nonce,))
                    > 5_000
            );
        });

        env.ledger().with_mut(|ledger| {
            ledger.sequence_number = 5_100;
        });

        env.as_contract(&client.address, || {
            assert!(env
                .storage()
                .persistent()
                .has(&DataKey::MigrationNonce(player_wallet, player_nonce,)));
            assert!(env
                .storage()
                .persistent()
                .has(&DataKey::MigrationNonce(scout_wallet, scout_nonce,)));
        });
    }

    #[test]
    fn test_initialize_and_health() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);
        assert!(client.health().initialized);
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
            vec![&env, {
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

        // The current admin remains fully functional while a proposal is pending.
        client.pause_contract();
        client.unpause_contract();

        // A new proposal replaces the stale pending address.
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
                args: vec![&env],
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
                args: vec![&env],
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
                args: vec![&env],
                sub_invokes: &[],
            },
        }]);
        client.accept_admin();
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
    fn test_register_player() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        let wallet = Address::generate(&env);
        let vitals = dummy_vitals(&env);
        let hashes: soroban_sdk::Vec<String> = vec![
            &env,
            String::from_str(&env, "QmTest123x111111111111111111111111111111111111"),
        ];

        let player_id = client.register_player(&wallet, &vitals, &hashes);
        assert_eq!(player_id, 1);

        let profile = client.get_player(&player_id);
        assert_eq!(profile.wallet, wallet);
        assert_eq!(profile.level, ProgressLevel::Unverified);
    }

    #[test]
    fn test_get_player_summary_exposes_no_wallet_or_ipfs_hashes_fields() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        let wallet = Address::generate(&env);
        let vitals = dummy_vitals(&env);
        let hashes: soroban_sdk::Vec<String> = vec![
            &env,
            String::from_str(&env, "QmTest123x111111111111111111111111111111111111"),
        ];

        let player_id = client.register_player(&wallet, &vitals, &hashes);
        let profile = client.get_player(&player_id);
        let summary = client.get_player_summary(&player_id);

        let PlayerSummary {
            player_id: summary_player_id,
            vitals: summary_vitals,
            level,
            updated_at,
        } = summary;

        assert_eq!(summary_player_id, player_id);
        assert_eq!(summary_vitals.age, vitals.age);
        assert_eq!(summary_vitals.position, vitals.position);
        assert_eq!(summary_vitals.region, vitals.region);
        assert_eq!(summary_vitals.nationality, vitals.nationality);
        assert_eq!(level, ProgressLevel::Unverified);
        assert_eq!(updated_at, profile.updated_at);
    }

    #[test]
    #[should_panic]
    fn test_duplicate_registration_fails() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        let wallet = Address::generate(&env);
        let vitals = dummy_vitals(&env);
        let hashes: soroban_sdk::Vec<String> = vec![
            &env,
            String::from_str(&env, "QmTestx111111111111111111111111111111111111111"),
        ];

        client.register_player(&wallet, &vitals, &hashes);
        // second call should panic with AlreadyRegistered
        client.register_player(&wallet, &vitals, &hashes);
    }

    /// Scout regions are canonicalized like player regions (#1541).
    #[test]
    fn test_register_scout_region_is_canonicalized() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        let wallet = Address::generate(&env);
        let scout_id = client.register_scout(&wallet, &String::from_str(&env, " ng-la "));
        assert_eq!(
            client.get_scout(&scout_id).region,
            String::from_str(&env, "NG-LA")
        );
    }

    // -------------------------------------------------------------------------
    // Issue #6: position / region / nationality length validation
    // -------------------------------------------------------------------------

    #[test]
    #[should_panic]
    fn test_register_player_position_too_long() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        let wallet = Address::generate(&env);
        let long = String::from_str(&env, &"A".repeat(65));
        let vitals = PlayerVitals {
            age: 20,
            position: long,
            region: String::from_str(&env, "NG"),
            nationality: String::from_str(&env, "GH"),
        };
        let hashes = vec![
            &env,
            String::from_str(&env, "QmTestx111111111111111111111111111111111111111"),
        ];
        client.register_player(&wallet, &vitals, &hashes);
    }

    /// Verifies that a position string of exactly 65 bytes (one over MAX_STRING_LEN=64)
    /// is rejected with the explicit `InvalidInput` error code, pinning the upper-bound
    /// enforcement so a silent regression cannot go undetected.
    #[test]
    fn test_register_player_position_65_bytes_returns_invalid_input() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        let wallet = Address::generate(&env);
        // 65 ASCII bytes — one over the MAX_STRING_LEN = 64 limit
        let position_65 = String::from_str(&env, &"A".repeat(65));
        let vitals = PlayerVitals {
            age: 20,
            position: position_65,
            region: String::from_str(&env, "NG"),
            nationality: String::from_str(&env, "GH"),
        };
        let hashes = vec![
            &env,
            String::from_str(&env, "QmTestx111111111111111111111111111111111111111"),
        ];

        let result = client.try_register_player(&wallet, &vitals, &hashes);
        assert_eq!(
            result,
            Err(Ok(ScoutChainError::InvalidInput)),
            "expected InvalidInput when position exceeds 64 bytes"
        );
    }

    /// Positions must be one of the canonical codes (#1541); free text of any
    /// length is rejected.
    #[test]
    fn test_register_player_position_free_text_rejected() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        let wallet = Address::generate(&env);
        let vitals = PlayerVitals {
            age: 20,
            position: String::from_str(&env, &"A".repeat(64)),
            region: String::from_str(&env, "NG"),
            nationality: String::from_str(&env, "GH"),
        };
        let hashes = vec![
            &env,
            String::from_str(&env, "QmTestx111111111111111111111111111111111111111"),
        ];
        assert_eq!(
            client.try_register_player(&wallet, &vitals, &hashes),
            Err(Ok(ScoutChainError::InvalidInput))
        );
    }

    // -------------------------------------------------------------------------
    // Issue #460: MIN_PLAYER_AGE validation
    // -------------------------------------------------------------------------

    /// age = 0 must return ScoutChainError::InvalidInput
    #[test]
    fn test_register_player_age_zero_returns_invalid_input() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        let wallet = Address::generate(&env);
        let vitals = PlayerVitals {
            age: 0,
            position: String::from_str(&env, "ST"),
            region: String::from_str(&env, "NG"),
            nationality: String::from_str(&env, "GH"),
        };
        let hashes = vec![
            &env,
            String::from_str(&env, "QmTestx111111111111111111111111111111111111111"),
        ];
        let result = client.try_register_player(&wallet, &vitals, &hashes);
        assert_eq!(result, Err(Ok(ScoutChainError::InvalidInput)));
    }

    /// age below MIN_PLAYER_AGE must return ScoutChainError::InvalidInput
    #[test]
    fn test_register_player_age_below_min_returns_invalid_input() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        let wallet = Address::generate(&env);
        let vitals = PlayerVitals {
            age: MIN_PLAYER_AGE - 1,
            position: String::from_str(&env, "ST"),
            region: String::from_str(&env, "NG"),
            nationality: String::from_str(&env, "GH"),
        };
        let hashes = vec![
            &env,
            String::from_str(&env, "QmTestx111111111111111111111111111111111111111"),
        ];
        let result = client.try_register_player(&wallet, &vitals, &hashes);
        assert_eq!(result, Err(Ok(ScoutChainError::InvalidInput)));
    }

    /// age = MIN_PLAYER_AGE must register successfully
    #[test]
    fn test_register_player_age_at_min_succeeds() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        let wallet = Address::generate(&env);
        let vitals = PlayerVitals {
            age: MIN_PLAYER_AGE,
            position: String::from_str(&env, "ST"),
            region: String::from_str(&env, "NG"),
            nationality: String::from_str(&env, "GH"),
        };
        let hashes = vec![
            &env,
            String::from_str(&env, "QmTestx111111111111111111111111111111111111111"),
        ];
        let result = client.try_register_player(&wallet, &vitals, &hashes);
        assert!(
            result.is_ok(),
            "age = MIN_PLAYER_AGE should register successfully"
        );
    }

    // -------------------------------------------------------------------------
    // Issue #416: explicit boundary tests for position MAX_STRING_LEN (64 bytes)
    // -------------------------------------------------------------------------

    /// Vitals are trimmed and uppercased before validation and storage (#1541).
    #[test]
    fn test_register_player_vitals_are_canonicalized() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        let wallet = Address::generate(&env);
        let vitals = PlayerVitals {
            age: 22,
            position: String::from_str(&env, " st "),
            region: String::from_str(&env, "ke-30"),
            nationality: String::from_str(&env, " ke"),
        };
        let hashes = vec![
            &env,
            String::from_str(&env, "QmBoundaryTest2x111111111111111111111111111111"),
        ];
        let player_id = client.register_player(&wallet, &vitals, &hashes);

        let profile = client.get_player(&player_id);
        assert_eq!(profile.vitals.position, String::from_str(&env, "ST"));
        assert_eq!(profile.vitals.region, String::from_str(&env, "KE-30"));
        assert_eq!(profile.vitals.nationality, String::from_str(&env, "KE"));
    }

    #[test]
    #[should_panic]
    fn test_register_player_region_too_long() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        let wallet = Address::generate(&env);
        // 129 bytes — beyond MAX_STRING_LEN (64)
        let long = String::from_str(&env, &"A".repeat(129));
        let vitals = PlayerVitals {
            age: 20,
            position: String::from_str(&env, "ST"),
            region: long,
            nationality: String::from_str(&env, "GH"),
        };
        let hashes = vec![
            &env,
            String::from_str(&env, "QmTestx111111111111111111111111111111111111111"),
        ];
        client.register_player(&wallet, &vitals, &hashes);
    }

    // -------------------------------------------------------------------------
    // Issue #415 / #2137: MAX_STRING_LEN (64) region boundary tests
    // -------------------------------------------------------------------------

    /// A 64-byte region that trims to a valid code is accepted.
    #[test]
    fn test_register_player_region_64_bytes_accepted() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        let wallet = Address::generate(&env);
        let padded = format!("{}NG", " ".repeat(62));
        let vitals = PlayerVitals {
            age: 20,
            position: String::from_str(&env, "ST"),
            region: String::from_str(&env, &padded),
            nationality: String::from_str(&env, "GH"),
        };
        let hashes = vec![
            &env,
            String::from_str(&env, "QmTestx111111111111111111111111111111111111111"),
        ];
        assert!(client
            .try_register_player(&wallet, &vitals, &hashes)
            .is_ok());
    }

    /// A 65-byte region string must be rejected with InvalidInput.
    #[test]
    fn test_register_player_region_65_bytes_returns_invalid_input() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        let wallet = Address::generate(&env);
        let region_65 = String::from_str(&env, &format!("{}NG", " ".repeat(63)));
        let vitals = PlayerVitals {
            age: 20,
            position: String::from_str(&env, "ST"),
            region: region_65,
            nationality: String::from_str(&env, "GH"),
        };
        let hashes = vec![
            &env,
            String::from_str(&env, "QmTestx111111111111111111111111111111111111111"),
        ];

        let result = client.try_register_player(&wallet, &vitals, &hashes);
        assert_eq!(result, Err(Ok(ScoutChainError::InvalidInput)));
    }

    /// Regions must be ISO 3166 codes (#1541); long free text is rejected.
    #[test]
    fn test_register_player_region_free_text_rejected() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        let wallet = Address::generate(&env);
        let vitals = PlayerVitals {
            age: 20,
            position: String::from_str(&env, "ST"),
            region: String::from_str(&env, &"A".repeat(100)),
            nationality: String::from_str(&env, "GH"),
        };
        let hashes = vec![
            &env,
            String::from_str(&env, "QmTestx111111111111111111111111111111111111111"),
        ];
        assert_eq!(
            client.try_register_player(&wallet, &vitals, &hashes),
            Err(Ok(ScoutChainError::InvalidInput))
        );
    }

    #[test]
    #[should_panic]
    fn test_register_player_nationality_too_long() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        let wallet = Address::generate(&env);
        let long = String::from_str(&env, &"A".repeat(65));
        let vitals = PlayerVitals {
            age: 20,
            position: String::from_str(&env, "ST"),
            region: String::from_str(&env, "NG"),
            nationality: long,
        };
        let hashes = vec![
            &env,
            String::from_str(&env, "QmTestx111111111111111111111111111111111111111"),
        ];
        client.register_player(&wallet, &vitals, &hashes);
    }

    // -------------------------------------------------------------------------
    // Issue #6 + #7: ipfs_hashes validation in register_player and update_profile
    // -------------------------------------------------------------------------

    #[test]
    #[should_panic]
    fn test_register_player_empty_hashes_fails() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        let wallet = Address::generate(&env);
        let vitals = dummy_vitals(&env);
        let hashes: soroban_sdk::Vec<String> = vec![&env];
        client.register_player(&wallet, &vitals, &hashes);
    }

    #[test]
    fn test_register_player_exactly_10_hashes_succeeds() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        let wallet = Address::generate(&env);
        let vitals = dummy_vitals(&env);
        let hashes = distinct_cids(&env, 10);

        let player_id = client.register_player(&wallet, &vitals, &hashes);
        assert_eq!(player_id, 1);

        let profile = client.get_player(&player_id);
        assert_eq!(profile.ipfs_hashes.len(), 10);
    }

    #[test]
    fn test_register_player_11_hashes_fails_with_invalid_input() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        let wallet = Address::generate(&env);
        let vitals = dummy_vitals(&env);
        let hashes = distinct_cids(&env, 11);

        let result = client.try_register_player(&wallet, &vitals, &hashes);
        assert_eq!(result, Err(Ok(ScoutChainError::InvalidInput)));
    }

    #[test]
    #[should_panic]
    fn test_register_player_too_many_hashes_fails() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        let wallet = Address::generate(&env);
        let vitals = dummy_vitals(&env);
        let hashes = distinct_cids(&env, 11);
        client.register_player(&wallet, &vitals, &hashes);
    }

    #[test]
    #[should_panic]
    fn test_update_profile_empty_hashes_fails() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        let wallet = Address::generate(&env);
        let vitals = dummy_vitals(&env);
        let hashes = vec![
            &env,
            String::from_str(&env, "QmTestx111111111111111111111111111111111111111"),
        ];
        let player_id = client.register_player(&wallet, &vitals, &hashes);

        let empty: soroban_sdk::Vec<String> = vec![&env];
        client.update_profile(&player_id, &empty);
    }

    #[test]
    fn test_update_profile_rejects_11_hashes_and_accepts_10() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        let wallet = Address::generate(&env);
        let vitals = dummy_vitals(&env);
        let initial_hashes = vec![
            &env,
            String::from_str(&env, "QminitiaLx111111111111111111111111111111111111"),
        ];
        let player_id = client.register_player(&wallet, &vitals, &initial_hashes);

        let too_many = distinct_cids(&env, 11);
        let rejected = client.try_update_profile(&player_id, &too_many);
        assert_eq!(rejected, Err(Ok(ScoutChainError::InvalidInput)));

        let profile_after_rejection = client.get_player(&player_id);
        assert_eq!(profile_after_rejection.ipfs_hashes.len(), 1);
        assert_eq!(
            profile_after_rejection.ipfs_hashes.get(0).unwrap(),
            String::from_str(&env, "QminitiaLx111111111111111111111111111111111111")
        );

        let valid_ten = vec![
            &env,
            String::from_str(&env, "QmUpdated1x11111111111111111111111111111111111"),
            String::from_str(&env, "QmUpdated2x11111111111111111111111111111111111"),
            String::from_str(&env, "QmUpdated3x11111111111111111111111111111111111"),
            String::from_str(&env, "QmUpdated4x11111111111111111111111111111111111"),
            String::from_str(&env, "QmUpdated5x11111111111111111111111111111111111"),
            String::from_str(&env, "QmUpdated6x11111111111111111111111111111111111"),
            String::from_str(&env, "QmUpdated7x11111111111111111111111111111111111"),
            String::from_str(&env, "QmUpdated8x11111111111111111111111111111111111"),
            String::from_str(&env, "QmUpdated9x11111111111111111111111111111111111"),
            String::from_str(&env, "QmUpdated1ox1111111111111111111111111111111111"),
        ];
        client.update_profile(&player_id, &valid_ten);

        let profile_after_update = client.get_player(&player_id);
        assert_eq!(profile_after_update.ipfs_hashes.len(), 10);
        assert_eq!(
            profile_after_update.ipfs_hashes.get(0).unwrap(),
            String::from_str(&env, "QmUpdated1x11111111111111111111111111111111111")
        );
    }

    #[test]
    fn test_update_profile_valid_hashes_persisted() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        let wallet = Address::generate(&env);
        let vitals = dummy_vitals(&env);
        let hashes = vec![
            &env,
            String::from_str(&env, "QmoLdx1111111111111111111111111111111111111111"),
        ];
        let player_id = client.register_player(&wallet, &vitals, &hashes);

        let new_hashes = vec![
            &env,
            String::from_str(&env, "QmNew1x111111111111111111111111111111111111111"),
            String::from_str(&env, "QmNew2x111111111111111111111111111111111111111"),
        ];
        client.update_profile(&player_id, &new_hashes);

        let profile = client.get_player(&player_id);
        assert_eq!(profile.ipfs_hashes.len(), 2);
    }

    // -------------------------------------------------------------------------
    // Content-hash validation: every ipfs_hashes entry must pass validate_cid
    // and the list must be free of duplicates (register / update / seed /
    // migration redeem). All violations map to InvalidInput (13).
    // -------------------------------------------------------------------------

    const VALID_CID_V0: &str = "QmYwAPJzv5CZsnA625s3Xf2nemtYgPpHdWEz79ojWnPbdG";
    const VALID_CID_V0_B: &str = "QmRhbYsqpiYgUY9KfNCcbfopHPbLnWSVKBpDNs37aZ3kVC";
    const VALID_CID_V1: &str = "bafybeigdyrzt5sfp7udm7hu76uh7y26nf3efuylqabf3oclgtqy55fbzdi";
    const VALID_CID_V1_RAW: &str = "bafkreidgvpkjawlxz6sffxzwgooowe5yt7i6wsyg236mfoks77nywkptdq";

    /// Invalid content-hash inputs: empty, whitespace (leading, trailing and
    /// embedded), wrong prefix, wrong length, URLs, uppercase CIDv1, and an
    /// oversized blob.
    fn invalid_content_hashes(env: &Env) -> soroban_sdk::Vec<String> {
        let blob = std::string::String::from("Qm") + &"a".repeat(10_240);
        let mut out = soroban_sdk::Vec::new(env);
        for s in [
            "",
            " ",
            "\t",
            " QmYwAPJzv5CZsnA625s3Xf2nemtYgPpHdWEz79ojWnPbdG",
            "QmYwAPJzv5CZsnA625s3Xf2nemtYgPpHdWEz79ojWnPbdG ",
            "QmYwAPJzv5CZsnA625s3Xf2nem YgPpHdWEz79ojWnPbdG",
            "QmYwAPJzv5CZsnA625s3Xf2nemtYgPpHdWEz79ojWnPbdG\n",
            "QmTest",
            "QmYwAPJzv5CZsnA625s3Xf2nemtYgPpHdWEz79ojWnPbd0",
            "javascript:alert(1)",
            "https://example.com/reel.mp4",
            "ipfs://QmYwAPJzv5CZsnA625s3Xf2nemtYgPpHdWEz79ojWnPbdG",
            "BAFYBEIGDYRZT5SFP7UDM7HU76UH7Y26NF3EFUYLQABF3OCLGTQY55FBZDI",
            "bafytestcid",
            blob.as_str(),
        ] {
            out.push_back(String::from_str(env, s));
        }
        out
    }

    #[test]
    fn test_register_player_accepts_cid_v0_and_v1() {
        let (env, client) = setup();
        let hashes = vec![
            &env,
            String::from_str(&env, VALID_CID_V0),
            String::from_str(&env, VALID_CID_V1),
            String::from_str(&env, VALID_CID_V1_RAW),
        ];
        let player_id =
            client.register_player(&Address::generate(&env), &dummy_vitals(&env), &hashes);
        assert_eq!(client.get_player(&player_id).ipfs_hashes, hashes);
    }

    #[test]
    fn test_register_player_rejects_invalid_content_hashes() {
        let (env, client) = setup();
        for bad in invalid_content_hashes(&env).iter() {
            // Alone, and alongside a valid CID so a single bad entry is caught.
            for hashes in [
                vec![&env, bad.clone()],
                vec![&env, String::from_str(&env, VALID_CID_V0), bad.clone()],
            ] {
                let res = client.try_register_player(
                    &Address::generate(&env),
                    &dummy_vitals(&env),
                    &hashes,
                );
                assert_eq!(
                    res,
                    Err(Ok(ScoutChainError::InvalidInput)),
                    "accepted {bad:?}"
                );
            }
        }
        assert_eq!(client.get_player_count(), 0);
    }

    #[test]
    fn test_register_player_rejects_duplicate_hashes() {
        let (env, client) = setup();
        for hashes in [
            vec![
                &env,
                String::from_str(&env, VALID_CID_V0),
                String::from_str(&env, VALID_CID_V0),
            ],
            vec![
                &env,
                String::from_str(&env, VALID_CID_V1),
                String::from_str(&env, VALID_CID_V0),
                String::from_str(&env, VALID_CID_V1),
            ],
        ] {
            let res =
                client.try_register_player(&Address::generate(&env), &dummy_vitals(&env), &hashes);
            assert_eq!(res, Err(Ok(ScoutChainError::InvalidInput)));
        }
    }

    #[test]
    fn test_update_profile_validates_and_dedupes_hashes() {
        let (env, client) = setup();
        let original = vec![&env, String::from_str(&env, VALID_CID_V0)];
        let player_id =
            client.register_player(&Address::generate(&env), &dummy_vitals(&env), &original);

        for bad in invalid_content_hashes(&env).iter() {
            let res = client.try_update_profile(&player_id, &vec![&env, bad.clone()]);
            assert_eq!(
                res,
                Err(Ok(ScoutChainError::InvalidInput)),
                "accepted {bad:?}"
            );
        }
        let dupes = vec![
            &env,
            String::from_str(&env, VALID_CID_V0_B),
            String::from_str(&env, VALID_CID_V0_B),
        ];
        assert_eq!(
            client.try_update_profile(&player_id, &dupes),
            Err(Ok(ScoutChainError::InvalidInput))
        );
        assert_eq!(client.get_player(&player_id).ipfs_hashes, original);

        let updated = vec![
            &env,
            String::from_str(&env, VALID_CID_V0_B),
            String::from_str(&env, VALID_CID_V1),
        ];
        client.update_profile(&player_id, &updated);
        assert_eq!(client.get_player(&player_id).ipfs_hashes, updated);
    }

    #[test]
    fn test_update_profile_bumps_player_ttl() {
        use soroban_sdk::testutils::{storage::Persistent as _, Ledger as _};
        let (env, client) = setup();
        let hashes = vec![&env, String::from_str(&env, VALID_CID_V0)];
        let player_id =
            client.register_player(&Address::generate(&env), &dummy_vitals(&env), &hashes);

        // Age the entry below the PERSISTENT_TTL_MIN threshold (the default
        // persistent TTL is 4096 ledgers), then update: the Player key must be
        // back at the full TTL.
        env.ledger()
            .with_mut(|l| l.sequence_number += 4_096 - PERSISTENT_TTL_MIN + 100);
        client.update_profile(
            &player_id,
            &vec![&env, String::from_str(&env, VALID_CID_V1)],
        );
        let ttl = env.as_contract(&client.address, || {
            env.storage()
                .persistent()
                .get_ttl(&DataKey::Player(player_id))
        });
        assert_eq!(ttl, PERSISTENT_TTL_MAX);
    }

    #[test]
    fn test_admin_seed_player_rejects_invalid_or_duplicate_hashes() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);
        let seed = |hashes: &soroban_sdk::Vec<String>| {
            client.try_admin_seed_player(
                &Address::generate(&env),
                &dummy_vitals(&env),
                hashes,
                &ProgressLevel::Unverified,
                &1u64,
                &100u64,
                &200u64,
            )
        };
        for bad in invalid_content_hashes(&env).iter() {
            assert_eq!(
                seed(&vec![&env, bad.clone()]),
                Err(Ok(ScoutChainError::InvalidInput)),
                "accepted {bad:?}"
            );
        }
        let dupes = vec![
            &env,
            String::from_str(&env, VALID_CID_V1),
            String::from_str(&env, VALID_CID_V1),
        ];
        assert_eq!(seed(&dupes), Err(Ok(ScoutChainError::InvalidInput)));
        assert!(client.try_get_player(&1u64).is_err());

        let ok = vec![&env, String::from_str(&env, VALID_CID_V0)];
        assert_eq!(seed(&ok), Ok(Ok(1u64)));
    }

    #[test]
    fn test_redeem_migration_player_rejects_invalid_hashes_before_signature() {
        let (env, client) = setup();
        let wallet = Address::generate(&env);
        let authorization = MigrationAuthorization {
            wallet: wallet.clone(),
            role: MigrationRole::Player,
            profile_data_hash: Bytes::new(&env),
            new_contract_hint: client.address.clone(),
            nonce: 1,
            expires_at: 0,
            signature: BytesN::from_array(&env, &[0u8; 64]),
        };
        let bad = vec![&env, String::from_str(&env, "javascript:alert(1)")];
        let res = client.try_redeem_migration_player(
            &wallet,
            &dummy_vitals(&env),
            &bad,
            &ProgressLevel::Unverified,
            &1u64,
            &100u64,
            &200u64,
            &authorization,
        );
        // A typed InvalidInput, not a host trap from the (garbage) signature.
        assert_eq!(res, Err(Ok(ScoutChainError::InvalidInput)));
    }

    // -------------------------------------------------------------------------
    // Issue #9: register_scout region length validation
    // -------------------------------------------------------------------------

    #[test]
    #[should_panic]
    fn test_register_scout_region_too_long() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        let wallet = Address::generate(&env);
        let region = String::from_str(&env, &"a".repeat(101));
        client.register_scout(&wallet, &region);
    }

    #[test]
    fn test_register_scout_region_free_text_rejected() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        let wallet = Address::generate(&env);
        let region = String::from_str(&env, &"A".repeat(100));
        assert_eq!(
            client.try_register_scout(&wallet, &region),
            Err(Ok(ScoutChainError::InvalidInput))
        );
    }

    #[test]
    fn test_upgrade_preserves_admin() {
        let env = Env::default();
        env.mock_all_auths();

        let admin = Address::generate(&env);
        let contract_id = env.register(RegistrationContract, (admin.clone(),));
        let client = RegistrationContractClient::new(&env, &contract_id);

        // Register a player so we confirm persistent data also survives
        let wallet = Address::generate(&env);
        let vitals = dummy_vitals(&env);
        let hashes = vec![
            &env,
            String::from_str(&env, "QmTestx111111111111111111111111111111111111111"),
        ];

        let player_id = client.register_player(&wallet, &vitals, &hashes);

        let new_wasm_hash = env
            .deployer()
            .upload_contract_wasm(soroban_sdk::Bytes::new(&env));

        client.upgrade(&new_wasm_hash);

        // Admin persisted
        client.pause_contract();

        // Existing data persisted
        assert_eq!(client.get_player(&player_id).player_id, player_id);
    }

    // -------------------------------------------------------------------------
    // Issue #34: Dual-role wallet policy (player + scout same wallet)
    // -------------------------------------------------------------------------

    #[test]
    fn test_same_wallet_can_register_as_player_and_scout() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        let wallet = Address::generate(&env);
        let vitals = dummy_vitals(&env);
        let hashes = vec![
            &env,
            String::from_str(&env, "QmTestx111111111111111111111111111111111111111"),
        ];
        let player_id = client.register_player(&wallet, &vitals, &hashes);

        let scout_id = client.register_scout(&wallet, &String::from_str(&env, "FR"));
        assert_eq!(scout_id, 1);
        assert_eq!(client.get_player(&player_id).wallet, wallet);
        assert_eq!(client.get_scout(&scout_id).wallet, wallet);
    }

    // -------------------------------------------------------------------------
    // Issue #26: get_player_count and get_scout_count query functions
    // -------------------------------------------------------------------------

    #[test]
    fn test_get_player_count_returns_zero_before_init() {
        let (_env, client) = setup();
        assert_eq!(client.get_player_count(), 0);
    }

    #[test]
    fn test_get_scout_count_returns_zero_before_init() {
        let (_env, client) = setup();
        assert_eq!(client.get_scout_count(), 0);
    }

    #[test]
    fn test_get_player_count_after_registrations() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        let vitals = dummy_vitals(&env);
        let hashes = vec![
            &env,
            String::from_str(&env, "QmTestx111111111111111111111111111111111111111"),
        ];

        for _ in 0..3 {
            let wallet = Address::generate(&env);
            client.register_player(&wallet, &vitals, &hashes);
        }

        assert_eq!(client.get_player_count(), 3);
    }

    #[test]
    fn test_get_scout_count_after_registrations() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        let region = String::from_str(&env, "FR");

        for _ in 0..3 {
            let wallet = Address::generate(&env);
            client.register_scout(&wallet, &region);
        }

        assert_eq!(client.get_scout_count(), 3);
    }

    // -------------------------------------------------------------------------
    // Issue #31: filter_players query function (now paginated — #223)
    // -------------------------------------------------------------------------

    #[test]
    fn test_filter_players_by_region_and_position() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        let hashes = vec![
            &env,
            String::from_str(&env, "QmTestx111111111111111111111111111111111111111"),
        ];

        // Player 1: Forward, West Africa
        let wallet1 = Address::generate(&env);
        let vitals1 = PlayerVitals {
            age: 18,
            position: String::from_str(&env, "ST"),
            region: String::from_str(&env, "NG"),
            nationality: String::from_str(&env, "GH"),
        };
        client.register_player(&wallet1, &vitals1, &hashes);

        // Player 2: Midfielder, West Africa
        let wallet2 = Address::generate(&env);
        let vitals2 = PlayerVitals {
            age: 20,
            position: String::from_str(&env, "CM"),
            region: String::from_str(&env, "NG"),
            nationality: String::from_str(&env, "NG"),
        };
        client.register_player(&wallet2, &vitals2, &hashes);

        // Player 3: Forward, Europe
        let wallet3 = Address::generate(&env);
        let vitals3 = PlayerVitals {
            age: 19,
            position: String::from_str(&env, "ST"),
            region: String::from_str(&env, "FR"),
            nationality: String::from_str(&env, "FR"),
        };
        client.register_player(&wallet3, &vitals3, &hashes);

        // Filter: Forward in West Africa — offset=0
        let result = client.filter_players(
            &String::from_str(&env, "NG"),
            &String::from_str(&env, "ST"),
            &ProgressLevel::Unverified,
            &0u32,
            &20u32,
        );

        assert_eq!(result.profiles.len(), 1);
        assert_eq!(result.profiles.get(0).unwrap().player_id, 1);
        assert_eq!(result.next_cursor, 0); // no more pages
    }

    #[test]
    fn test_filter_players_pagination() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        let hashes = vec![
            &env,
            String::from_str(&env, "QmTestx111111111111111111111111111111111111111"),
        ];

        // Register 5 Forwards in West Africa
        for _ in 0..5 {
            let wallet = Address::generate(&env);
            let vitals = PlayerVitals {
                age: 18,
                position: String::from_str(&env, "ST"),
                region: String::from_str(&env, "NG"),
                nationality: String::from_str(&env, "GH"),
            };
            client.register_player(&wallet, &vitals, &hashes);
        }
        // Register 1 Midfielder to break up the list
        let wallet_mid = Address::generate(&env);
        let vitals_mid = PlayerVitals {
            age: 22,
            position: String::from_str(&env, "CM"),
            region: String::from_str(&env, "NG"),
            nationality: String::from_str(&env, "GH"),
        };
        client.register_player(&wallet_mid, &vitals_mid, &hashes);
        // Register 3 more Forwards
        for _ in 0..3 {
            let wallet = Address::generate(&env);
            let vitals = PlayerVitals {
                age: 19,
                position: String::from_str(&env, "ST"),
                region: String::from_str(&env, "NG"),
                nationality: String::from_str(&env, "GH"),
            };
            client.register_player(&wallet, &vitals, &hashes);
        }

        // Page 1: offset=0, limit=4 → should return 4 Forwards
        let page1 = client.filter_players(
            &String::from_str(&env, "NG"),
            &String::from_str(&env, "ST"),
            &ProgressLevel::Unverified,
            &0u32,
            &4u32,
        );
        assert_eq!(page1.profiles.len(), 4);
        assert_ne!(page1.next_cursor, 0, "expected more pages");

        // Page 2: pass next_cursor from page1 as offset → remaining Forwards
        let page2 = client.filter_players(
            &String::from_str(&env, "NG"),
            &String::from_str(&env, "ST"),
            &ProgressLevel::Unverified,
            &(page1.next_cursor as u32),
            &4u32,
        );
        // 8 Forwards total, already skipped 4, so 4 more remain
        assert_eq!(page2.profiles.len(), 4);
        assert_eq!(page2.next_cursor, 0, "should be no more pages");
    }

    // -------------------------------------------------------------------------
    // Issue #419: filter_players with region filter only (empty position)
    // -------------------------------------------------------------------------

    /// Register players across two distinct regions.
    /// filter_players with only a region set (empty position) must return only
    /// players from that region and exclude all others.
    #[test]
    fn test_filter_players_region_only_returns_correct_players() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        let hashes = vec![
            &env,
            String::from_str(&env, "QmTestx111111111111111111111111111111111111111"),
        ];

        // Region A players (West Africa)
        let wallet1 = Address::generate(&env);
        let vitals1 = PlayerVitals {
            age: 18,
            position: String::from_str(&env, "ST"),
            region: String::from_str(&env, "NG"),
            nationality: String::from_str(&env, "GH"),
        };
        let id_wa1 = client.register_player(&wallet1, &vitals1, &hashes);

        let wallet2 = Address::generate(&env);
        let vitals2 = PlayerVitals {
            age: 20,
            position: String::from_str(&env, "CM"),
            region: String::from_str(&env, "NG"),
            nationality: String::from_str(&env, "NG"),
        };
        let id_wa2 = client.register_player(&wallet2, &vitals2, &hashes);

        // Region B player (Europe) — must be excluded
        let wallet3 = Address::generate(&env);
        let vitals3 = PlayerVitals {
            age: 22,
            position: String::from_str(&env, "CB"),
            region: String::from_str(&env, "FR"),
            nationality: String::from_str(&env, "DE"),
        };
        client.register_player(&wallet3, &vitals3, &hashes);

        // Filter: region = West Africa, no position constraint (empty string)
        let result = client.filter_players(
            &String::from_str(&env, "NG"), // region filter only
            &String::from_str(&env, ""),   // no position filter
            &ProgressLevel::Unverified,
            &0u32,
            &20u32,
        );

        assert_eq!(result.profiles.len(), 2, "two West Africa players expected");

        let returned_ids: soroban_sdk::Vec<u64> = {
            let mut v = soroban_sdk::Vec::new(&env);
            for i in 0..result.profiles.len() {
                v.push_back(result.profiles.get(i).unwrap().player_id);
            }
            v
        };
        assert!(returned_ids.contains(id_wa1), "id_wa1 must be in results");
        assert!(returned_ids.contains(id_wa2), "id_wa2 must be in results");
        assert_eq!(result.next_cursor, 0);
    }

    /// filter_players with a region that has no registered players returns empty.
    #[test]
    fn test_filter_players_region_only_empty_region_returns_empty() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        let hashes = vec![
            &env,
            String::from_str(&env, "QmTestx111111111111111111111111111111111111111"),
        ];

        // All players are in West Africa
        let wallet1 = Address::generate(&env);
        let vitals1 = PlayerVitals {
            age: 19,
            position: String::from_str(&env, "ST"),
            region: String::from_str(&env, "NG"),
            nationality: String::from_str(&env, "SN"),
        };
        client.register_player(&wallet1, &vitals1, &hashes);

        // Filter by a region that has no players
        let result = client.filter_players(
            &String::from_str(&env, "JP"), // region with no players
            &String::from_str(&env, ""),   // no position filter
            &ProgressLevel::Unverified,
            &0u32,
            &20u32,
        );

        assert_eq!(result.profiles.len(), 0, "no players in JP — must be empty");
        assert_eq!(result.next_cursor, 0);
    }

    // -------------------------------------------------------------------------
    // Issue #474: Player deactivation and reactivation
    // -------------------------------------------------------------------------

    /// Deactivated players must NOT appear in filter_players results.
    #[test]
    fn test_deactivated_player_excluded_from_filter() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        let hashes = vec![
            &env,
            String::from_str(&env, "QmTestx111111111111111111111111111111111111111"),
        ];

        // Register two players in the same region/position
        let wallet1 = Address::generate(&env);
        let vitals1 = PlayerVitals {
            age: 20,
            position: String::from_str(&env, "ST"),
            region: String::from_str(&env, "NG"),
            nationality: String::from_str(&env, "GH"),
        };
        let player1 = client.register_player(&wallet1, &vitals1, &hashes);

        let wallet2 = Address::generate(&env);
        let vitals2 = PlayerVitals {
            age: 22,
            position: String::from_str(&env, "ST"),
            region: String::from_str(&env, "NG"),
            nationality: String::from_str(&env, "NG"),
        };
        let player2 = client.register_player(&wallet2, &vitals2, &hashes);

        // Before deactivation, both appear
        let result_before = client.filter_players(
            &String::from_str(&env, "NG"),
            &String::from_str(&env, "ST"),
            &ProgressLevel::Unverified,
            &0u32,
            &20u32,
        );
        assert_eq!(result_before.profiles.len(), 2);

        // Deactivate player1
        client.deactivate_player(&player1);

        // After deactivation, only player2 appears
        let result_after = client.filter_players(
            &String::from_str(&env, "NG"),
            &String::from_str(&env, "ST"),
            &ProgressLevel::Unverified,
            &0u32,
            &20u32,
        );
        assert_eq!(result_after.profiles.len(), 1);
        assert_eq!(result_after.profiles.get(0).unwrap().player_id, player2);
    }

    /// get_player still returns the profile for a deactivated player (data preserved).
    #[test]
    fn test_deactivated_player_profile_preserved_via_get_player() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        let wallet = Address::generate(&env);
        let vitals = dummy_vitals(&env);
        let hashes = vec![
            &env,
            String::from_str(&env, "QmTestx111111111111111111111111111111111111111"),
        ];
        let player_id = client.register_player(&wallet, &vitals, &hashes);

        client.deactivate_player(&player_id);

        // Profile must still be accessible
        let profile = client.get_player(&player_id);
        assert_eq!(profile.wallet, wallet);
        assert_eq!(profile.player_id, player_id);
    }

    /// Admin can reactivate a previously deactivated player.
    /// After reactivation, the player appears in filter_players results again.
    #[test]
    fn test_reactivate_player_restores_filter_visibility() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        let wallet = Address::generate(&env);
        let vitals = PlayerVitals {
            age: 20,
            position: String::from_str(&env, "ST"),
            region: String::from_str(&env, "NG"),
            nationality: String::from_str(&env, "GH"),
        };
        let hashes = vec![
            &env,
            String::from_str(&env, "QmTestx111111111111111111111111111111111111111"),
        ];
        let player_id = client.register_player(&wallet, &vitals, &hashes);

        // Deactivate then reactivate
        client.deactivate_player(&player_id);

        let result_deactivated = client.filter_players(
            &String::from_str(&env, "NG"),
            &String::from_str(&env, "ST"),
            &ProgressLevel::Unverified,
            &0u32,
            &20u32,
        );
        assert_eq!(result_deactivated.profiles.len(), 0);

        client.reactivate_player(&player_id);

        let result_reactivated = client.filter_players(
            &String::from_str(&env, "NG"),
            &String::from_str(&env, "ST"),
            &ProgressLevel::Unverified,
            &0u32,
            &20u32,
        );
        assert_eq!(result_reactivated.profiles.len(), 1);
        assert_eq!(
            result_reactivated.profiles.get(0).unwrap().player_id,
            player_id
        );
    }

    // -------------------------------------------------------------------------
    // Issue #1017: filter_players pagination cursor consistency regression
    // -------------------------------------------------------------------------

    /// Position filter before a page boundary must not cause silent gaps or
    /// duplicates when following the documented next_cursor -> offset contract.
    ///
    /// Concrete scenario: 5 Forwards, 1 Midfielder, 3 Forwards.
    /// Page 1 (limit=4) triggers a boundary at player 5 (Forward).
    /// With the old bug, next_cursor was player_id 5, and passing it back
    /// as offset (a count) skipped 5 eligible entries instead of 4 — losing
    /// player 5.  The cursor is now a count of eligible entries processed,
    /// so this gap cannot occur.
    #[test]
    fn test_filter_players_pagination_cursor_no_gaps() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        let hashes = vec![
            &env,
            String::from_str(&env, "QmTestx111111111111111111111111111111111111111"),
        ];

        // Register 5 Forwards in West Africa
        for _ in 0..5 {
            let wallet = Address::generate(&env);
            let vitals = PlayerVitals {
                age: 18,
                position: String::from_str(&env, "ST"),
                region: String::from_str(&env, "NG"),
                nationality: String::from_str(&env, "GH"),
            };
            client.register_player(&wallet, &vitals, &hashes);
        }
        // Register 1 Midfielder to break up the list
        let wallet_mid = Address::generate(&env);
        let vitals_mid = PlayerVitals {
            age: 22,
            position: String::from_str(&env, "CM"),
            region: String::from_str(&env, "NG"),
            nationality: String::from_str(&env, "GH"),
        };
        client.register_player(&wallet_mid, &vitals_mid, &hashes);
        // Register 3 more Forwards
        for _ in 0..3 {
            let wallet = Address::generate(&env);
            let vitals = PlayerVitals {
                age: 19,
                position: String::from_str(&env, "ST"),
                region: String::from_str(&env, "NG"),
                nationality: String::from_str(&env, "GH"),
            };
            client.register_player(&wallet, &vitals, &hashes);
        }

        // Walk through all pages using the documented cursor contract.
        let mut all_ids: Vec<u64> = Vec::new(&env);
        let mut offset: u32 = 0;
        loop {
            let page = client.filter_players(
                &String::from_str(&env, "NG"),
                &String::from_str(&env, "ST"),
                &ProgressLevel::Unverified,
                &offset,
                &4u32,
            );
            for i in 0..page.profiles.len() {
                all_ids.push_back(page.profiles.get(i).unwrap().player_id);
            }
            if page.next_cursor == 0 {
                break;
            }
            offset = page.next_cursor as u32;
        }

        // Must have exactly 8 Forwards with no gaps or duplicates.
        assert_eq!(all_ids.len(), 8, "must return all 8 Forwards");

        // Verify no duplicates and all expected IDs are present.
        let expected: soroban_sdk::Vec<u64> = {
            let mut v = soroban_sdk::Vec::new(&env);
            v.push_back(1);
            v.push_back(2);
            v.push_back(3);
            v.push_back(4);
            v.push_back(5);
            v.push_back(7);
            v.push_back(8);
            v.push_back(9);
            v
        };
        // Sort all_ids (infallible via bubble-sort on small vec).
        // Since Vec in soroban is limited, just check membership + count.
        for i in 0..expected.len() {
            let id = expected.get(i).unwrap();
            assert!(
                all_ids.contains(id),
                "Forward player {} must appear in paginated results",
                id
            );
        }
        // Check each returned ID is in expected.
        for i in 0..all_ids.len() {
            let id = all_ids.get(i).unwrap();
            assert!(
                expected.contains(id),
                "player {} is not a Forward — gap/duplicate detected",
                id
            );
        }
    }

    #[test]
    fn test_admin_seed_player_persists_profile_and_status() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        let wallet = Address::generate(&env);
        let vitals = PlayerVitals {
            age: 20,
            position: String::from_str(&env, "ST"),
            region: String::from_str(&env, "NG"),
            nationality: String::from_str(&env, "GH"),
        };
        let hashes = vec![
            &env,
            String::from_str(&env, "QmTestx111111111111111111111111111111111111111"),
        ];
        let player_id = client.admin_seed_player(
            &wallet,
            &vitals,
            &hashes,
            &ProgressLevel::PerformanceMilestones,
            &7u64,
            &100u64,
            &200u64,
        );

        assert_eq!(player_id, 7u64);
        let profile = client.get_player(&7u64);
        assert_eq!(profile.wallet, wallet);
        assert_eq!(profile.level, ProgressLevel::PerformanceMilestones);
        assert_eq!(client.get_player_status(&7u64), types::PlayerStatus::Active);
    }

    #[test]
    fn test_admin_seed_player_rejects_wallet_already_mapped() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        let wallet = Address::generate(&env);
        let vitals = PlayerVitals {
            age: 20,
            position: String::from_str(&env, "ST"),
            region: String::from_str(&env, "NG"),
            nationality: String::from_str(&env, "GH"),
        };
        let hashes = vec![
            &env,
            String::from_str(&env, "QmTestx111111111111111111111111111111111111111"),
        ];
        let level = ProgressLevel::PerformanceMilestones;
        client.admin_seed_player(&wallet, &vitals, &hashes, &level, &7u64, &100u64, &200u64);

        let res = client
            .try_admin_seed_player(&wallet, &vitals, &hashes, &level, &8u64, &100u64, &200u64);
        assert_eq!(res, Err(Ok(ScoutChainError::AlreadyRegistered)));
        assert_eq!(client.get_player_id_by_wallet(&wallet), 7u64);
        assert!(client.try_get_player(&8u64).is_err());
    }

    #[test]
    fn test_admin_seed_scout_rejects_wallet_already_mapped() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        let wallet = Address::generate(&env);
        let region = String::from_str(&env, "FR");
        client.admin_seed_scout(&wallet, &region, &11u64, &123u64, &true);

        let res = client.try_admin_seed_scout(&wallet, &region, &12u64, &123u64, &true);
        assert_eq!(res, Err(Ok(ScoutChainError::AlreadyRegistered)));
        assert!(client.try_get_scout(&12u64).is_err());
    }

    #[test]
    fn test_admin_seed_scout_persists_profile() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        let wallet = Address::generate(&env);
        let scout_id = client.admin_seed_scout(
            &wallet,
            &String::from_str(&env, "FR"),
            &11u64,
            &123u64,
            &true,
        );

        assert_eq!(scout_id, 11u64);
        let scout = client.get_scout(&11u64);
        assert_eq!(scout.wallet, wallet);
        assert!(scout.verification.verified);
    }

    // -------------------------------------------------------------------------
    // Issue #647: player_deactivated and player_reactivated event emission
    // -------------------------------------------------------------------------

    #[test]
    fn test_deactivate_player_emits_event() {
        use soroban_sdk::testutils::Events;

        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        let wallet = Address::generate(&env);
        let hashes = vec![
            &env,
            String::from_str(&env, "QmTestx111111111111111111111111111111111111111"),
        ];
        let player_id = client.register_player(&wallet, &dummy_vitals(&env), &hashes);

        // Clear any events from registration so we only inspect deactivation events.
        let _ = env.events().all();

        client.deactivate_player(&player_id);

        let events = env.events().all();
        assert_eq!(
            events,
            soroban_sdk::vec![&env, {
                let e = crate::events::PlayerDeactivated {
                    admin: admin.clone(),
                    player_id,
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
    fn test_reactivate_player_emits_event() {
        use soroban_sdk::testutils::Events;

        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        let wallet = Address::generate(&env);
        let hashes = vec![
            &env,
            String::from_str(&env, "QmTestx111111111111111111111111111111111111111"),
        ];
        let player_id = client.register_player(&wallet, &dummy_vitals(&env), &hashes);

        client.deactivate_player(&player_id);

        // Clear events up to this point.
        let _ = env.events().all();

        client.reactivate_player(&player_id);

        let events = env.events().all();
        assert_eq!(
            events,
            soroban_sdk::vec![&env, {
                let e = crate::events::PlayerReactivated {
                    admin: admin.clone(),
                    player_id,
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
    fn test_set_player_level_emits_event_with_level() {
        use soroban_sdk::testutils::Events;

        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        // Register a player
        let wallet = Address::generate(&env);
        let hashes = vec![
            &env,
            String::from_str(&env, "QmPK1s3pNYLi9ERiq3BDxKa4XosgWwFRQUydHUtz4YgpqB"),
        ];
        let player_id = client.register_player(&wallet, &dummy_vitals(&env), &hashes);

        // Wire a progress contract
        let progress_contract = scoutchain_shared_types::testutils::peer_stub(&env, "progress");
        client.set_progress_contract(&progress_contract);

        // Clear events so far
        let _ = env.events().all();

        // Call set_player_level
        client.set_player_level(&player_id, &ProgressLevel::VerifiedIdentity);

        // Verify the event data includes both player_id and the new level
        let events = env.events().all();
        assert_eq!(
            events,
            soroban_sdk::vec![&env, {
                let e = crate::events::PlayerLevelSynced {
                    caller: progress_contract.clone(),
                    player_id,
                    level: ProgressLevel::VerifiedIdentity,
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
    // Issue #32: Scout verified flag and verify_scout admin function
    // -------------------------------------------------------------------------

    #[test]
    fn test_newly_registered_scout_not_verified() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        let wallet = Address::generate(&env);
        let region = String::from_str(&env, "FR");
        let scout_id = client.register_scout(&wallet, &region);

        let scout = client.get_scout(&scout_id);
        assert!(!scout.verification.verified);
    }

    #[test]
    fn test_admin_can_verify_scout() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        let wallet = Address::generate(&env);
        let region = String::from_str(&env, "FR");
        let scout_id = client.register_scout(&wallet, &region);

        client.verify_scout(&scout_id);

        let scout = client.get_scout(&scout_id);
        assert!(scout.verification.verified);
    }

    // -------------------------------------------------------------------------
    // Issue #469: verify_scout emits scout_verified with wallet + non-admin test
    // -------------------------------------------------------------------------

    #[test]
    fn test_verify_scout_emits_event_with_wallet() {
        use soroban_sdk::testutils::Events;
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        let wallet = Address::generate(&env);
        let region = String::from_str(&env, "FR");
        let scout_id = client.register_scout(&wallet, &region);

        client.verify_scout(&scout_id);

        let events = env.events().all();
        assert_eq!(
            events,
            soroban_sdk::vec![&env, {
                let e = crate::events::ScoutVerified {
                    wallet: wallet.clone(),
                    scout_id,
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
    fn test_verify_scout_non_admin_unauthorized() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        let wallet = Address::generate(&env);
        let region = String::from_str(&env, "FR");
        let scout_id = client.register_scout(&wallet, &region);

        // Clear all auths so admin check fails
        env.mock_auths(&[]);
        let result = client.try_verify_scout(&scout_id);
        assert!(result.is_err());
    }

    /// `set_player_level` must only be callable by the address registered via
    /// `set_progress_contract`. A random address attempting to authorize the
    /// same call must be rejected, since `progress_contract.require_auth()`
    /// only succeeds for an authorization entry matching the stored address.
    #[test]
    fn test_set_player_level_rejects_non_progress_contract_caller() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        let wallet = Address::generate(&env);
        let vitals = dummy_vitals(&env);
        let hashes = vec![
            &env,
            String::from_str(&env, "QmTestx111111111111111111111111111111111111111"),
        ];
        let player_id = client.register_player(&wallet, &vitals, &hashes);

        let progress_contract = scoutchain_shared_types::testutils::peer_stub(&env, "progress");
        client.set_progress_contract(&progress_contract);

        // A random address — not the registered progress contract — signs
        // the authorization for this call instead.
        let random_caller = Address::generate(&env);
        env.mock_auths(&[MockAuth {
            address: &random_caller,
            invoke: &MockAuthInvoke {
                contract: &client.address,
                fn_name: "set_player_level",
                args: (player_id, ProgressLevel::VerifiedIdentity).into_val(&env),
                sub_invokes: &[],
            },
        }]);

        let result = client.try_set_player_level(&player_id, &ProgressLevel::VerifiedIdentity);
        assert!(result.is_err());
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
        assert!(!state.is_fully_wired());
    }

    #[test]
    fn test_get_wiring_state_reflects_link_and_bumps_epoch() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        let progress_addr = scoutchain_shared_types::testutils::peer_stub(&env, "progress");
        client.set_progress_contract(&progress_addr);

        let state = client.get_wiring_state();
        assert_eq!(state.progress_contract.address, Some(progress_addr));
        assert_eq!(state.progress_contract.epoch, 1);
        assert!(state.is_fully_wired());

        // Freely re-settable — no first-call-only guard — and a second call
        // must bump the epoch again, not reset it.
        let new_progress_addr = scoutchain_shared_types::testutils::peer_stub(&env, "progress");
        client.set_progress_contract(&new_progress_addr);
        let state2 = client.get_wiring_state();
        assert_eq!(state2.progress_contract.address, Some(new_progress_addr));
        assert_eq!(
            state2.progress_contract.epoch, 2,
            "re-wiring the same link must bump its epoch again"
        );
    }

    #[test]
    fn test_set_progress_contract_emits_wiring_updated_event() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        let progress_addr = scoutchain_shared_types::testutils::peer_stub(&env, "progress");
        client.set_progress_contract(&progress_addr);

        assert_eq!(
            env.events().all(),
            soroban_sdk::vec![&env, {
                let e = crate::events::WiringUpdated {
                    admin: admin.clone(),
                    link: Symbol::new(&env, "progress_contract"),
                    new_address: progress_addr,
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
    // Pause / unpause behaviour
    // -------------------------------------------------------------------------

    #[test]
    fn test_register_player_while_paused_returns_contract_paused() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);
        client.pause_contract();

        let wallet = Address::generate(&env);
        let vitals = dummy_vitals(&env);
        let hashes = vec![
            &env,
            String::from_str(&env, "QmTestx111111111111111111111111111111111111111"),
        ];

        let result = client.try_register_player(&wallet, &vitals, &hashes);
        assert_eq!(result, Err(Ok(ScoutChainError::ContractPaused)));
    }

    #[test]
    fn test_register_scout_while_paused_returns_contract_paused() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);
        client.pause_contract();

        let wallet = Address::generate(&env);
        let region = String::from_str(&env, "FR");

        let result = client.try_register_scout(&wallet, &region);
        assert_eq!(result, Err(Ok(ScoutChainError::ContractPaused)));
    }

    #[test]
    fn test_update_profile_while_paused_returns_contract_paused() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        // Register the player before pausing so the player exists.
        let wallet = Address::generate(&env);
        let vitals = dummy_vitals(&env);
        let hashes = vec![
            &env,
            String::from_str(&env, "QmoLdx1111111111111111111111111111111111111111"),
        ];
        let player_id = client.register_player(&wallet, &vitals, &hashes);

        client.pause_contract();

        let new_hashes = vec![
            &env,
            String::from_str(&env, "QmNewx1111111111111111111111111111111111111111"),
        ];
        let result = client.try_update_profile(&player_id, &new_hashes);
        assert_eq!(result, Err(Ok(ScoutChainError::ContractPaused)));
    }

    #[test]
    fn test_admin_functions_succeed_while_paused() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        // Register a player and a scout before pausing.
        let player_wallet = Address::generate(&env);
        let vitals = dummy_vitals(&env);
        let hashes = vec![
            &env,
            String::from_str(&env, "QmTestx111111111111111111111111111111111111111"),
        ];
        let player_id = client.register_player(&player_wallet, &vitals, &hashes);

        let scout_wallet = Address::generate(&env);
        let region = String::from_str(&env, "FR");
        let scout_id = client.register_scout(&scout_wallet, &region);

        client.pause_contract();

        // deregister_player and verify_scout are admin-only and must bypass the pause.
        assert_eq!(client.try_deregister_player(&player_id), Ok(Ok(())));
        assert_eq!(client.try_verify_scout(&scout_id), Ok(Ok(())));
    }

    /// After deregistering a player, all four index buckets, the composite
    /// bucket, and the deactivation flag must be clean — no stale references.
    #[test]
    fn test_deregister_player_cleans_all_indexes() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        let wallet = Address::generate(&env);
        let vitals = PlayerVitals {
            age: 20,
            position: String::from_str(&env, "ST"),
            region: String::from_str(&env, "NG"),
            nationality: String::from_str(&env, "GH"),
        };
        let hashes = vec![
            &env,
            String::from_str(&env, "QmTestx111111111111111111111111111111111111111"),
        ];

        let player_id = client.register_player(&wallet, &vitals, &hashes);

        // Sanity check: all indexes hold the id before deregistration.
        env.as_contract(&client.address, || {
            // PlayersByLevel(Unverified)
            let l0 = sharded_index::all::<PlayersByLevelIndex>(
                &env,
                &ProgressLevel::Unverified,
                PERSISTENT_TTL_MIN,
                PERSISTENT_TTL_MAX,
            );
            assert!(
                l0.contains(player_id),
                "player must be in PlayersByLevel(Unverified) before deregister"
            );
            // PlayersByLevelRegion(Unverified, "NG")
            let comp_id = (ProgressLevel::Unverified, String::from_str(&env, "NG"));
            let comp = sharded_index::all::<PlayersByLevelRegionIndex>(
                &env,
                &comp_id,
                PERSISTENT_TTL_MIN,
                PERSISTENT_TTL_MAX,
            );
            assert!(
                comp.contains(player_id),
                "player must be in composite index before deregister"
            );
            // PlayerDeactivated must not be set yet
            assert!(
                !env.storage()
                    .persistent()
                    .has(&DataKey::PlayerDeactivated(player_id)),
                "deactivation flag must be absent before deregister"
            );
        });

        // Deregister
        client.deregister_player(&player_id);

        // Verify every trace of the player is gone.
        env.as_contract(&client.address, || {
            // Primary records
            assert!(!env.storage().persistent().has(&DataKey::Player(player_id)));
            assert!(!env
                .storage()
                .persistent()
                .has(&DataKey::PlayerByWallet(wallet.clone())));
            assert!(!env
                .storage()
                .persistent()
                .has(&DataKey::PlayerLevel(player_id)));

            // PlayerIndex must not contain the id
            let all_ids: soroban_sdk::Vec<u64> = env
                .storage()
                .persistent()
                .get(&DataKey::PlayerIndex)
                .unwrap_or_else(|| soroban_sdk::Vec::new(&env));
            assert!(
                !all_ids.contains(player_id),
                "PlayerIndex must not contain deregistered id"
            );

            // PlayersByLevel — check all four level buckets
            for lvl in [
                ProgressLevel::Unverified,
                ProgressLevel::VerifiedIdentity,
                ProgressLevel::PerformanceMilestones,
                ProgressLevel::EliteTier,
            ] {
                let bucket = sharded_index::all::<PlayersByLevelIndex>(
                    &env,
                    &lvl,
                    PERSISTENT_TTL_MIN,
                    PERSISTENT_TTL_MAX,
                );
                assert!(
                    !bucket.contains(player_id),
                    "PlayersByLevel({:?}) must not contain deregistered id",
                    lvl
                );
            }

            // PlayersByLevelRegion — check all four level buckets with the player's region
            for lvl in [
                ProgressLevel::Unverified,
                ProgressLevel::VerifiedIdentity,
                ProgressLevel::PerformanceMilestones,
                ProgressLevel::EliteTier,
            ] {
                let id = (lvl.clone(), String::from_str(&env, "NG"));
                let bucket = sharded_index::all::<PlayersByLevelRegionIndex>(
                    &env,
                    &id,
                    PERSISTENT_TTL_MIN,
                    PERSISTENT_TTL_MAX,
                );
                assert!(
                    !bucket.contains(player_id),
                    "PlayersByLevelRegion({:?}, West Africa) must not contain deregistered id",
                    lvl
                );
            }

            // PlayerDeactivated flag must be removed
            assert!(
                !env.storage()
                    .persistent()
                    .has(&DataKey::PlayerDeactivated(player_id)),
                "PlayerDeactivated flag must be removed after deregister"
            );

            // PlayerRegLastSent is preserved for cooldown enforcement
            assert!(
                env.storage()
                    .persistent()
                    .has(&DataKey::PlayerRegLastSent(wallet.clone())),
                "PlayerRegLastSent must survive deregistration for cooldown"
            );
        });
    }

    /// Deregistering a previously deactivated player also clears the flag.
    #[test]
    fn test_deregister_clears_deactivation_flag() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        let wallet = Address::generate(&env);
        let vitals = PlayerVitals {
            age: 22,
            position: String::from_str(&env, "CM"),
            region: String::from_str(&env, "FR"),
            nationality: String::from_str(&env, "FR"),
        };
        let hashes = vec![
            &env,
            String::from_str(&env, "QmTestx111111111111111111111111111111111111111"),
        ];
        let player_id = client.register_player(&wallet, &vitals, &hashes);

        // Deactivate first
        client.deactivate_player(&player_id);
        env.as_contract(&client.address, || {
            assert!(
                env.storage()
                    .persistent()
                    .has(&DataKey::PlayerDeactivated(player_id)),
                "deactivation flag must be set after deactivate_player"
            );
        });

        // Deregister
        client.deregister_player(&player_id);

        // Deactivation flag must be gone
        env.as_contract(&client.address, || {
            assert!(
                !env.storage()
                    .persistent()
                    .has(&DataKey::PlayerDeactivated(player_id)),
                "deactivation flag must be cleared after deregister"
            );
        });
    }

    #[test]
    fn test_register_player_succeeds_after_unpause() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        client.pause_contract();

        // Confirm the contract is paused.
        let wallet = Address::generate(&env);
        let vitals = dummy_vitals(&env);
        let hashes = vec![
            &env,
            String::from_str(&env, "QmTestx111111111111111111111111111111111111111"),
        ];
        assert_eq!(
            client.try_register_player(&wallet, &vitals, &hashes),
            Err(Ok(ScoutChainError::ContractPaused))
        );

        client.unpause_contract();

        // After unpausing, registration must succeed again.
        let player_id = client.register_player(&wallet, &vitals, &hashes);
        assert_eq!(player_id, 1);
    }

    // -------------------------------------------------------------------------
    // Issue #33: Full player registration and profile update flow
    // -------------------------------------------------------------------------

    #[test]
    fn test_full_player_registration_and_update_flow() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        let wallet = Address::generate(&env);
        let vitals = dummy_vitals(&env);
        let initial_hashes = vec![
            &env,
            String::from_str(&env, "QminitiaL1x11111111111111111111111111111111111"),
        ];

        // Step 1: Register player
        let player_id = client.register_player(&wallet, &vitals, &initial_hashes);
        assert_eq!(player_id, 1);

        // Step 2: Get profile and verify initial state
        let profile_v1 = client.get_player(&player_id);
        assert_eq!(profile_v1.player_id, player_id);
        assert_eq!(profile_v1.wallet, wallet);
        assert_eq!(profile_v1.level, ProgressLevel::Unverified);
        assert_eq!(profile_v1.ipfs_hashes.len(), 1);
        assert_eq!(
            profile_v1.ipfs_hashes.get(0).unwrap(),
            String::from_str(&env, "QminitiaL1x11111111111111111111111111111111111")
        );
        let updated_at_v1 = profile_v1.updated_at;

        // Step 3: Update profile with new hashes
        let updated_hashes = vec![
            &env,
            String::from_str(&env, "QmUpdated1x11111111111111111111111111111111111"),
            String::from_str(&env, "QmUpdated2x11111111111111111111111111111111111"),
        ];
        client.update_profile(&player_id, &updated_hashes);

        // Step 4: Read back updated profile
        let profile_v2 = client.get_player(&player_id);
        assert_eq!(profile_v2.player_id, player_id);
        assert_eq!(profile_v2.wallet, wallet);
        assert_eq!(profile_v2.level, ProgressLevel::Unverified);
        assert_eq!(profile_v2.ipfs_hashes.len(), 2);
        assert_eq!(
            profile_v2.ipfs_hashes.get(0).unwrap(),
            String::from_str(&env, "QmUpdated1x11111111111111111111111111111111111")
        );
        assert_eq!(
            profile_v2.ipfs_hashes.get(1).unwrap(),
            String::from_str(&env, "QmUpdated2x11111111111111111111111111111111111")
        );

        // Step 5: Verify timestamps
        assert!(profile_v2.updated_at >= updated_at_v1);
    }

    #[test]
    fn test_full_milestone_approval_flow_integration() {
        use scoutchain_progress::{ProgressContract, ProgressContractClient};
        use scoutchain_verification::{VerificationContract, VerificationContractClient};
        use soroban_sdk::testutils::Ledger;

        let env = Env::default();
        env.mock_all_auths();
        env.ledger().with_mut(|l| {
            l.sequence_number = 1;
        });

        let admin = Address::generate(&env);

        // 1. Deploy registration contract
        let reg_id = env.register(RegistrationContract, (admin.clone(),));
        let reg_client = RegistrationContractClient::new(&env, &reg_id);

        // 2. Deploy progress contract
        let prog_id = env.register(ProgressContract, (admin.clone(),));
        let prog_client = ProgressContractClient::new(&env, &prog_id);

        // 3. Deploy verification contract
        let ver_id = env.register(VerificationContract, (admin.clone(),));
        let ver_client = VerificationContractClient::new(&env, &ver_id);

        // 4. Wire verification -> progress
        ver_client.set_progress_contract(&prog_id);
        ver_client.set_registration_contract(&reg_id);

        // 5. Wire progress -> verification
        prog_client.set_verification_contract(&ver_id);

        // 6. Wire progress -> registration
        prog_client.set_registration_contract(&reg_id);

        // 7. Wire registration <- progress
        reg_client.set_progress_contract(&prog_id);

        // 8. Register player in registration contract
        let player_wallet = Address::generate(&env);
        let vitals = dummy_vitals(&env);
        let hashes = vec![
            &env,
            String::from_str(&env, "QmPLayerEvidencex11111111111111111111111111111"),
        ];
        let player_id = reg_client.register_player(&player_wallet, &vitals, &hashes);

        // 9. Register validator in verification contract
        let validator = Address::generate(&env);
        ver_client.register_validator(
            &validator,
            &String::from_str(&env, "UEFA B License"),
            &String::from_str(&env, "Default Academy"),
            &Vec::new(&env),
        );

        // 10. Approve milestone via verification contract (this triggers the cross-contract flow)
        ver_client.approve_milestone(
            &validator,
            &player_id,
            &String::from_str(&env, "Completed Level 1 requirements"),
            &String::from_str(&env, "QmPK1s3pNYLi9ERiq3BDxKa4XosgWwFRQUydHUtz4YgpqB"),
            &None,
        );

        // 11. Assert that the player's level is now VerifiedIdentity in registration contract
        let profile = reg_client.get_player(&player_id);
        assert_eq!(profile.level, ProgressLevel::VerifiedIdentity);
    }

    // -------------------------------------------------------------------------
    // Issue #820: admin_seed_player / admin_seed_scout tests
    // -------------------------------------------------------------------------

    #[test]
    fn test_admin_seed_player_preserves_exact_ids_and_timestamps() {
        let env = Env::default();
        env.mock_all_auths();
        let admin = Address::generate(&env);
        let reg_id = env.register(RegistrationContract, (admin.clone(),));
        let client = RegistrationContractClient::new(&env, &reg_id);

        let wallet = Address::generate(&env);
        let vitals = dummy_vitals(&env);
        let hashes = vec![
            &env,
            String::from_str(&env, "QmEvidencex11111111111111111111111111111111111"),
        ];
        let original_id = 42u64;
        let original_ts = 1_600_000_000u64;

        client.admin_seed_player(
            &wallet,
            &vitals,
            &hashes,
            &ProgressLevel::Unverified,
            &original_id,
            &original_ts,
            &original_ts,
        );

        let profile = client.get_player(&original_id);
        assert_eq!(profile.player_id, original_id);
        assert_eq!(profile.wallet, wallet);
        assert_eq!(profile.vitals.age, vitals.age);
        assert_eq!(profile.registered_at, original_ts);
    }

    #[test]
    fn test_admin_seed_player_rejects_duplicate_id() {
        let env = Env::default();
        env.mock_all_auths();
        let admin = Address::generate(&env);
        let reg_id = env.register(RegistrationContract, (admin.clone(),));
        let client = RegistrationContractClient::new(&env, &reg_id);

        let wallet = Address::generate(&env);
        let vitals = dummy_vitals(&env);
        let hashes = vec![
            &env,
            String::from_str(&env, "QmEvidencex11111111111111111111111111111111111"),
        ];

        client.admin_seed_player(
            &wallet,
            &vitals,
            &hashes,
            &ProgressLevel::Unverified,
            &1u64,
            &1_600_000_000u64,
            &1_600_000_000u64,
        );

        let result = client.try_admin_seed_player(
            &wallet,
            &vitals,
            &hashes,
            &ProgressLevel::Unverified,
            &1u64,
            &1_600_000_001u64,
            &1_600_000_001u64,
        );
        assert!(result.is_err());
    }

    #[test]
    fn test_admin_seed_scout_rejects_non_admin() {
        let env = Env::default();
        let admin = Address::generate(&env);
        let reg_id = env.register(RegistrationContract, (admin.clone(),));
        let client = RegistrationContractClient::new(&env, &reg_id);

        let wallet = Address::generate(&env);

        let result = client.try_admin_seed_scout(
            &wallet,
            &String::from_str(&env, "FR"),
            &1u64,
            &1_600_000_000u64,
            &false,
        );
        assert!(result.is_err());
    }

    // TTL bump bugfix: get_player must extend persistent TTL on read
    // -------------------------------------------------------------------------

    /// Registers a player, advances the ledger sequence past the default Soroban
    /// persistent TTL (4096 ledgers), then asserts that `get_player` still returns
    /// the profile successfully.
    ///
    /// On unfixed code (without the `extend_ttl` call in `load_stored_player`),
    /// the persistent key expires after the initial TTL elapses and `get_player`
    /// panics with `PlayerNotFound`.  The fix causes every `get_player` call to
    /// refresh the TTL, so the profile remains readable as long as reads continue.
    #[test]
    fn test_get_player_ttl_expires_without_bump() {
        use soroban_sdk::testutils::Ledger;

        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        // Start at a known ledger sequence so the advance is deterministic.
        env.ledger().with_mut(|l| {
            l.sequence_number = 100;
            // Ensure the environment allows TTL values large enough for the test.
            l.max_entry_ttl = 100_000;
        });

        // Register a player — the persistent key is created at sequence 100.
        let wallet = Address::generate(&env);
        let vitals = dummy_vitals(&env);
        let hashes = vec![
            &env,
            String::from_str(&env, "QmTTLTestx111111111111111111111111111111111111"),
        ];
        let player_id = client.register_player(&wallet, &vitals, &hashes);

        // Advance the ledger past the default Soroban persistent TTL (4096 ledgers).
        // Without the fix the key expires here and the next `get_player` would panic.
        env.ledger().with_mut(|l| {
            l.sequence_number = 100 + 5_000; // well past the 4096 default TTL
        });

        // With the fix in place, `get_player` extends the TTL on every read, so the
        // profile must still be returned correctly even after the ledger advance.
        let profile = client.get_player(&player_id);
        assert_eq!(profile.wallet, wallet);
        assert_eq!(profile.level, ProgressLevel::Unverified);
    }

    // -------------------------------------------------------------------------
    // Issue #1455: Round-trip type compatibility guard
    //
    // These tests guard against silent ABI drift between the types defined in
    // scoutchain-shared-types and any consumer that mirrors them. If a field is
    // renamed or reordered in shared-types the tests below will fail to compile,
    // making the breakage visible at build time rather than at runtime.
    // -------------------------------------------------------------------------

    /// Compile-time guard: PlayerVitals and PlayerProfile fields from
    /// scoutchain-shared-types must remain layout-compatible with what
    /// registration stores and returns. This test constructs both types
    /// directly, asserting field names and types haven't drifted.
    #[test]
    fn test_player_profile_round_trip_type_compatibility() {
        let env = Env::default();
        env.mock_all_auths();

        // Build a PlayerVitals using the shared-types definition re-exported
        // through registration's types module. If field names change in
        // shared-types this will fail to compile.
        let vitals = PlayerVitals {
            age: 22,
            position: String::from_str(&env, "ST"),
            region: String::from_str(&env, "ZA"),
            nationality: String::from_str(&env, "NG"),
        };

        // Build a StoredPlayerProfile (internal type) — checks that the
        // shared-types struct is structurally identical to what registration stores.
        let wallet = Address::generate(&env);
        let stored = StoredPlayerProfile {
            player_id: 1u64,
            wallet: wallet.clone(),
            vitals: vitals.clone(),
            ipfs_hashes: soroban_sdk::vec![
                &env,
                String::from_str(&env, "QmPK1s3pNYLi9ERiq3BDxKa4XosgWwFRQUydHUtz4YgpqB")
            ],
            registered_at: 1000u64,
            updated_at: 1000u64,
        };

        // Build a PlayerProfile (the public return type) from the stored record.
        let profile = PlayerProfile {
            player_id: stored.player_id,
            wallet: stored.wallet.clone(),
            vitals: stored.vitals.clone(),
            ipfs_hashes: stored.ipfs_hashes.clone(),
            level: ProgressLevel::Unverified,
            registered_at: stored.registered_at,
            updated_at: stored.updated_at,
        };

        // Assert every field is accessible and has the expected value.
        assert_eq!(profile.player_id, 1u64);
        assert_eq!(profile.wallet, wallet);
        assert_eq!(profile.vitals.age, 22u32);
        assert_eq!(profile.vitals.position, String::from_str(&env, "ST"));
        assert_eq!(profile.vitals.region, String::from_str(&env, "ZA"));
        assert_eq!(profile.vitals.nationality, String::from_str(&env, "NG"));
        assert_eq!(profile.level, ProgressLevel::Unverified);
    }

    /// Compile-time guard: ScoutProfile from scoutchain-shared-types must
    /// remain layout-compatible with what registration stores and returns.
    #[test]
    fn test_scout_profile_round_trip_type_compatibility() {
        let env = Env::default();
        env.mock_all_auths();

        let wallet = Address::generate(&env);
        let scout = ScoutProfile {
            scout_id: 42u64,
            wallet: wallet.clone(),
            region: String::from_str(&env, "FR"),
            verified: false,
            verification: ScoutVerificationRecord {
                verified: false,
                verified_by: None,
                verified_at: None,
                evidence_ref: None,
                method: None,
                revoked_at: None,
                revoked_reason: None,
            },
            registered_at: 2000u64,
        };

        assert_eq!(scout.scout_id, 42u64);
        assert_eq!(scout.wallet, wallet);
        assert_eq!(scout.region, String::from_str(&env, "FR"));
        assert!(!scout.verified);
    }

    #[test]
    fn test_get_scouts_extends_persistent_ttl() {
        use soroban_sdk::testutils::{storage::Persistent as _, Ledger};

        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        env.ledger().with_mut(|ledger| {
            ledger.sequence_number = 100;
            ledger.max_entry_ttl = PERSISTENT_TTL_MAX + 1;
        });

        let wallet = Address::generate(&env);
        let region = String::from_str(&env, "FR");
        let scout_id = client.register_scout(&wallet, &region);

        env.ledger().with_mut(|ledger| {
            ledger.sequence_number = 100 + 4_000;
        });

        let scout_key = DataKey::Scout(scout_id);
        let ttl_before = env.as_contract(&client.address, || {
            env.storage().persistent().get_ttl(&scout_key)
        });
        assert!(ttl_before < PERSISTENT_TTL_MIN);

        let profiles = client.get_scouts(&vec![&env, scout_id]);
        assert_eq!(profiles.len(), 1);

        let ttl_after = env.as_contract(&client.address, || {
            env.storage().persistent().get_ttl(&scout_key)
        });
        assert!(ttl_after > ttl_before);
    }

    // -------------------------------------------------------------------------

    // Issue #444: register_player age field must reject implausible upper values
    // -------------------------------------------------------------------------

    /// An age of MAX_PLAYER_AGE (100) must be accepted.
    #[test]
    fn test_register_player_age_at_max_succeeds() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        let wallet = Address::generate(&env);
        let vitals = PlayerVitals {
            age: 100, // exactly MAX_PLAYER_AGE
            position: String::from_str(&env, "ST"),
            region: String::from_str(&env, "NG"),
            nationality: String::from_str(&env, "GH"),
        };
        let hashes = vec![
            &env,
            String::from_str(&env, "QmAgeTestx111111111111111111111111111111111111"),
        ];

        let result = client.try_register_player(&wallet, &vitals, &hashes);
        assert!(result.is_ok(), "age == MAX_PLAYER_AGE should succeed");
    }

    /// An age of MAX_PLAYER_AGE + 1 (101) must be rejected with InvalidInput.
    #[test]
    fn test_register_player_age_above_max_returns_invalid_input() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        let wallet = Address::generate(&env);
        let vitals = PlayerVitals {
            age: 101, // one above MAX_PLAYER_AGE
            position: String::from_str(&env, "ST"),
            region: String::from_str(&env, "NG"),
            nationality: String::from_str(&env, "GH"),
        };
        let hashes = vec![
            &env,
            String::from_str(&env, "QmAgeTestx111111111111111111111111111111111111"),
        ];

        let result = client.try_register_player(&wallet, &vitals, &hashes);
        assert_eq!(result, Err(Ok(ScoutChainError::InvalidInput)));
    }

    /// An implausibly large age (999) must also be rejected with InvalidInput.
    #[test]
    fn test_register_player_implausible_age_returns_invalid_input() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        let wallet = Address::generate(&env);
        let vitals = PlayerVitals {
            age: 999,
            position: String::from_str(&env, "ST"),
            region: String::from_str(&env, "NG"),
            nationality: String::from_str(&env, "GH"),
        };
        let hashes = vec![
            &env,
            String::from_str(&env, "QmAgeTestx111111111111111111111111111111111111"),
        ];

        let result = client.try_register_player(&wallet, &vitals, &hashes);
        assert_eq!(result, Err(Ok(ScoutChainError::InvalidInput)));
    }

    // -------------------------------------------------------------------------
    // Issue #649: Vitals field length limits audit & post-registration immutability
    // -------------------------------------------------------------------------

    /// Audit and regression test locking in vitals field length validation in
    /// `register_player` (position <= 64, region <= 100, nationality <= 64 bytes)
    /// and confirming vitals fields are write-once and immutable post-registration.
    #[test]
    fn test_vitals_length_limits_and_immutability_audit() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        // 1. Confirm register_player rejects oversized position (> 64 bytes)
        let wallet1 = Address::generate(&env);
        let vitals_bad_pos = PlayerVitals {
            age: 20,
            position: String::from_str(&env, &"P".repeat(65)),
            region: String::from_str(&env, "NG"),
            nationality: String::from_str(&env, "GH"),
        };
        let hashes = vec![
            &env,
            String::from_str(&env, "QmTestx111111111111111111111111111111111111111"),
        ];
        assert_eq!(
            client.try_register_player(&wallet1, &vitals_bad_pos, &hashes),
            Err(Ok(ScoutChainError::InvalidInput))
        );

        // 2. Confirm register_player rejects oversized region (> 64 bytes)
        let wallet2 = Address::generate(&env);
        let vitals_bad_reg = PlayerVitals {
            age: 20,
            position: String::from_str(&env, "ST"),
            region: String::from_str(&env, &"R".repeat(65)),
            nationality: String::from_str(&env, "GH"),
        };
        assert_eq!(
            client.try_register_player(&wallet2, &vitals_bad_reg, &hashes),
            Err(Ok(ScoutChainError::InvalidInput))
        );

        // 3. Confirm register_player rejects oversized nationality (> 64 bytes)
        let wallet3 = Address::generate(&env);
        let vitals_bad_nat = PlayerVitals {
            age: 20,
            position: String::from_str(&env, "ST"),
            region: String::from_str(&env, "NG"),
            nationality: String::from_str(&env, &"N".repeat(65)),
        };
        assert_eq!(
            client.try_register_player(&wallet3, &vitals_bad_nat, &hashes),
            Err(Ok(ScoutChainError::InvalidInput))
        );

        // 4. Confirm register_player accepts canonical vitals (#1541)
        let wallet_valid = Address::generate(&env);
        let vitals_max = PlayerVitals {
            age: 25,
            position: String::from_str(&env, "CM"),
            region: String::from_str(&env, "NG-LAG"),
            nationality: String::from_str(&env, "NG"),
        };
        let player_id = client.register_player(&wallet_valid, &vitals_max, &hashes);
        let profile_init = client.get_player(&player_id);
        assert_eq!(profile_init.vitals.position, vitals_max.position);
        assert_eq!(profile_init.vitals.region, vitals_max.region);
        assert_eq!(profile_init.vitals.nationality, vitals_max.nationality);

        // 5. Update profile only accepts new ipfs_hashes — confirm vitals remain unchanged
        let new_hashes = vec![
            &env,
            String::from_str(&env, "QmUpdatedHashx11111111111111111111111111111111"),
        ];
        client.update_profile(&player_id, &new_hashes);

        let profile_updated = client.get_player(&player_id);
        assert_eq!(profile_updated.ipfs_hashes, new_hashes);
        assert_eq!(profile_updated.vitals.position, vitals_max.position);
        assert_eq!(profile_updated.vitals.region, vitals_max.region);
        assert_eq!(profile_updated.vitals.nationality, vitals_max.nationality);
        assert_eq!(profile_updated.vitals.age, vitals_max.age);
    }

    // -------------------------------------------------------------------------
    // Issue #825: Structured scout verification record
    // -------------------------------------------------------------------------

    #[test]
    fn test_verify_scout_populates_structured_record() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        let wallet = Address::generate(&env);
        let region = String::from_str(&env, "FR");
        let scout_id = client.register_scout(&wallet, &region);

        let before = client.get_scout(&scout_id);
        assert!(!before.verification.verified);
        assert!(before.verification.verified_by.is_none());
        assert!(before.verification.verified_at.is_none());

        client.verify_scout(&scout_id);

        let after = client.get_scout(&scout_id);
        assert!(after.verification.verified);
        assert!(after.verification.verified_by.is_some());
        assert!(after.verification.verified_at.is_some());
        assert_eq!(
            after.verification.method,
            Some(String::from_str(&env, "admin_manual"))
        );
    }

    #[test]
    fn test_get_scout_verification_exposes_record() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        let wallet = Address::generate(&env);
        let region = String::from_str(&env, "FR");
        let scout_id = client.register_scout(&wallet, &region);

        let record = client.get_scout_verification(&scout_id);
        assert!(!record.verified);
        assert!(record.verified_by.is_none());

        client.verify_scout(&scout_id);

        let record = client.get_scout_verification(&scout_id);
        assert!(record.verified);
        assert!(record.verified_by.is_some());
    }

    #[test]
    fn test_pause_contract_emits_contract_paused_event() {
        let env = Env::default();
        env.mock_all_auths();
        let admin = Address::generate(&env);
        let contract_id = env.register(RegistrationContract, (admin.clone(),));
        let client = RegistrationContractClient::new(&env, &contract_id);

        client.pause_contract();

        assert_eq!(
            env.events().all(),
            soroban_sdk::vec![
                &env,
                (
                    client.address.clone(),
                    (Symbol::new(&env, "contract_paused"), admin.clone()).into_val(&env),
                    ().into_val(&env)
                )
            ]
        );
    }

    #[test]
    fn test_unpause_contract_emits_contract_unpaused_event() {
        let env = Env::default();
        env.mock_all_auths();
        let admin = Address::generate(&env);
        let contract_id = env.register(RegistrationContract, (admin.clone(),));
        let client = RegistrationContractClient::new(&env, &contract_id);

        client.pause_contract();
        client.unpause_contract();

        // `events().all()` reflects only the most recent invocation's events,
        // so after `unpause_contract` the log holds exactly the unpause event.
        assert_eq!(
            env.events().all(),
            soroban_sdk::vec![
                &env,
                (
                    client.address.clone(),
                    (Symbol::new(&env, "contract_unpaused"), admin.clone()).into_val(&env),
                    ().into_val(&env)
                )
            ]
        );
    }

    /// Exhaustive test for all 16 (level, min_level) pairs confirming that
    /// level_gte agrees with rank()-based ordering.
    #[test]
    fn test_level_gte_all_pairs() {
        use scoutchain_shared_types::ProgressLevel;

        let all_levels = [
            ProgressLevel::Unverified,
            ProgressLevel::VerifiedIdentity,
            ProgressLevel::PerformanceMilestones,
            ProgressLevel::EliteTier,
        ];

        for level in &all_levels {
            for min_level in &all_levels {
                let expected = level.rank() >= min_level.rank();
                let actual = RegistrationContract::level_gte(level, min_level);
                assert_eq!(
                    actual, expected,
                    "level_gte({:?}, {:?}) expected {} but got {}",
                    level, min_level, expected, actual,
                );
            }
        }
    }

    /// When `PlayerLevel` is absent from storage (e.g. a player
    /// seeded before this field was tracked), `set_player_level`
    /// must fall back to sweeping all four level buckets and still
    /// place the player correctly in the new level's buckets.
    #[test]
    fn test_set_player_level_fallback_full_sweep() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        let wallet = Address::generate(&env);
        let vitals = dummy_vitals(&env);
        let hashes = vec![
            &env,
            String::from_str(&env, "QmTestFaLLbackx1111111111111111111111111111111"),
        ];
        let player_id = client.register_player(&wallet, &vitals, &hashes);

        // Remove the stored PlayerLevel to simulate a pre-tracking player.
        env.as_contract(&client.address, || {
            env.storage()
                .persistent()
                .remove(&DataKey::PlayerLevel(player_id));
        });
        // Storage reads must also run in the contract's context.
        let progress_contract = scoutchain_shared_types::testutils::peer_stub(&env, "progress");
        client.set_progress_contract(&progress_contract);

        client.set_player_level(&player_id, &ProgressLevel::VerifiedIdentity);

        // Player must appear in the new level's composite and level buckets.
        let profile = client.get_player(&player_id);
        assert_eq!(profile.level, ProgressLevel::VerifiedIdentity);

        let read_region = |lvl: ProgressLevel| -> Vec<u64> {
            env.as_contract(&client.address, || {
                let id = (lvl, String::from_str(&env, "NG"));
                sharded_index::all::<PlayersByLevelRegionIndex>(
                    &env,
                    &id,
                    PERSISTENT_TTL_MIN,
                    PERSISTENT_TTL_MAX,
                )
            })
        };
        let read_level = |lvl: ProgressLevel| -> Vec<u64> {
            env.as_contract(&client.address, || {
                sharded_index::all::<PlayersByLevelIndex>(
                    &env,
                    &lvl,
                    PERSISTENT_TTL_MIN,
                    PERSISTENT_TTL_MAX,
                )
            })
        };

        let composite_ids = read_region(ProgressLevel::VerifiedIdentity);
        assert!(
            composite_ids.iter().any(|id| id == player_id),
            "player must be in VerifiedIdentity/NG composite bucket"
        );

        let level_ids = read_level(ProgressLevel::VerifiedIdentity);
        assert!(
            level_ids.iter().any(|id| id == player_id),
            "player must be in VerifiedIdentity level index bucket"
        );

        // Player must NOT remain in any Unverified bucket after the sweep.
        let unverified_composite = read_region(ProgressLevel::Unverified);
        assert!(
            !unverified_composite.iter().any(|id| id == player_id),
            "player must be removed from Unverified composite bucket"
        );

        let unverified_level = read_level(ProgressLevel::Unverified);
        assert!(
            !unverified_level.iter().any(|id| id == player_id),
            "player must be removed from Unverified level index bucket"
        );
    }

    // -------------------------------------------------------------------------
    // deactivate_player / reactivate_player idempotency tests (#1446)
    // -------------------------------------------------------------------------

    /// Calling deactivate_player twice must not emit a second event; the second
    /// call returns Ok(()) silently.
    #[test]
    fn test_deactivate_player_idempotent() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        let wallet = Address::generate(&env);
        let vitals = dummy_vitals(&env);
        let hashes = vec![
            &env,
            String::from_str(&env, "QmHash1x11111111111111111111111111111111111111"),
        ];
        let player_id = client.register_player(&wallet, &vitals, &hashes);

        // `events().all()` only holds the most recent invocation's events.
        // First deactivation — should succeed and record an event.
        client.deactivate_player(&player_id);
        assert_eq!(count_events(&env, "player_deactivated", None), 1);

        // Second deactivation — must be a no-op (no new event).
        client.deactivate_player(&player_id);
        assert_eq!(
            count_events(&env, "player_deactivated", None),
            0,
            "second deactivate_player must not emit a duplicate event"
        );
    }

    /// Calling reactivate_player on a player that is not deactivated must not
    /// emit an event; the call returns Ok(()) silently.
    #[test]
    fn test_reactivate_player_idempotent() {
        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        let wallet = Address::generate(&env);
        let vitals = dummy_vitals(&env);
        let hashes = vec![
            &env,
            String::from_str(&env, "QmHash2x11111111111111111111111111111111111111"),
        ];
        let player_id = client.register_player(&wallet, &vitals, &hashes);

        // Deactivate first, then reactivate.
        client.deactivate_player(&player_id);
        client.reactivate_player(&player_id);
        assert_eq!(count_events(&env, "player_reactivated", None), 1);

        // Second reactivation on an already-active player must be a no-op.
        client.reactivate_player(&player_id);
        assert_eq!(
            count_events(&env, "player_reactivated", None),
            0,
            "second reactivate_player must not emit a duplicate event"
        );
    }

    // -------------------------------------------------------------------------
    // Issue #1440: ScoutByWallet TTL extended and single timestamp read
    // -------------------------------------------------------------------------

    /// register_scout must extend the TTL on ScoutByWallet so scout_access can
    /// look up the scout by wallet even after the Scout entry's TTL window would
    /// otherwise have archived the index key.
    ///
    /// Also verifies that `registered_at` equals the value captured before the
    /// profile is built (i.e., `now` is reused rather than calling
    /// `env.ledger().timestamp()` a second time).
    #[test]
    fn test_register_scout_extends_scout_by_wallet_ttl() {
        use soroban_sdk::testutils::Ledger;

        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        env.ledger().with_mut(|l| {
            l.sequence_number = 100;
            l.timestamp = 1_000_000;
            l.max_entry_ttl = 1_000_000;
        });

        let wallet = Address::generate(&env);
        let region = String::from_str(&env, "NG");
        let scout_id = client.register_scout(&wallet, &region);

        // Advance past the PERSISTENT_TTL_MAX to confirm the key was extended.
        env.ledger().with_mut(|l| {
            l.sequence_number = 100 + PERSISTENT_TTL_MAX + 1;
        });

        // get_scout_by_wallet should still succeed because ScoutByWallet TTL was extended.
        let fetched = client.get_scout_by_wallet(&wallet);
        assert_eq!(fetched.scout_id, scout_id);

        // registered_at must match the timestamp that was current when
        // register_scout was called (no double-read).
        let scout = client.get_scout(&scout_id);
        assert_eq!(scout.registered_at, 1_000_000u64);
    }

    /// admin_seed_scout must extend the TTL on both Scout and ScoutByWallet.
    #[test]
    fn test_admin_seed_scout_extends_both_ttls() {
        use soroban_sdk::testutils::Ledger;

        let env = setup_env();
        let admin = Address::generate(&env);
        let client = deploy(&env, &admin);

        env.ledger().with_mut(|l| {
            l.sequence_number = 100;
            l.max_entry_ttl = 1_000_000;
        });

        let wallet = Address::generate(&env);
        let scout_id = client.admin_seed_scout(
            &wallet,
            &String::from_str(&env, "FR"),
            &42u64,
            &999u64,
            &false,
        );

        // Advance the ledger past the default Soroban TTL.
        env.ledger().with_mut(|l| {
            l.sequence_number = 100 + PERSISTENT_TTL_MAX + 1;
        });

        // Both lookups must still succeed.
        let scout = client.get_scout(&scout_id);
        assert_eq!(scout.wallet, wallet);

        let fetched = client.get_scout_by_wallet(&wallet);
        assert_eq!(fetched.scout_id, scout_id);
    }
}

#[cfg(test)]
mod iso_validation_tests {
    use super::*;

    fn ok_region(env: &Env, s: &str) -> Result<String, ScoutChainError> {
        canonicalize_region(env, &String::from_str(env, s))
    }

    fn ok_nat(env: &Env, s: &str) -> Result<String, ScoutChainError> {
        canonicalize_nationality(env, &String::from_str(env, s))
    }

    // Issue #2135
    #[test]
    fn region_accepts_assigned_codes() {
        let env = Env::default();
        assert_eq!(ok_region(&env, "NG").unwrap(), String::from_str(&env, "NG"));
        assert_eq!(ok_region(&env, "ng").unwrap(), String::from_str(&env, "NG"));
        assert_eq!(
            ok_region(&env, " NG-LA ").unwrap(),
            String::from_str(&env, "NG-LA")
        );
        assert_eq!(ok_region(&env, "XK").unwrap(), String::from_str(&env, "XK"));
    }

    #[test]
    fn region_rejects_unassigned_codes() {
        let env = Env::default();
        for s in ["ZZ", "QQ", "ZZ-LA", "XX-1"] {
            assert_eq!(ok_region(&env, s), Err(ScoutChainError::InvalidInput));
        }
        assert_eq!(
            normalize_filter_region(&env, &String::from_str(&env, "ZZ")),
            Err(ScoutChainError::InvalidInput)
        );
    }

    // Issue #2136
    #[test]
    fn nationality_accepts_assigned_codes() {
        let env = Env::default();
        assert_eq!(ok_nat(&env, "ng").unwrap(), String::from_str(&env, "NG"));
        assert_eq!(ok_nat(&env, "NG").unwrap(), String::from_str(&env, "NG"));
        assert_eq!(ok_nat(&env, " GB ").unwrap(), String::from_str(&env, "GB"));
    }

    #[test]
    fn nationality_rejects_unassigned_codes() {
        let env = Env::default();
        for s in ["ZZ", "AA", "QQ"] {
            assert_eq!(ok_nat(&env, s), Err(ScoutChainError::InvalidInput));
        }
    }

    #[test]
    fn iso_table_is_sorted() {
        assert!(types::ISO_3166_ALPHA2.windows(2).all(|w| w[0] < w[1]));
    }
}

#[cfg(test)]
mod issue_1641_tests {
    use super::*;
    use scoutchain_shared_types::testutils::count_events;
    use soroban_sdk::testutils::Address as _;

    fn setup() -> (Env, Address, RegistrationContractClient<'static>) {
        let env = Env::default();
        env.mock_all_auths();
        let contract_id = env.register(RegistrationContract, (Address::generate(&env),));
        let client = RegistrationContractClient::new(&env, &contract_id);
        (env, contract_id, client)
    }

    fn set_live_scouts(env: &Env, contract_id: &Address, n: u64) {
        env.as_contract(contract_id, || {
            env.storage().instance().set(&DataKey::LiveScoutCount, &n);
        });
    }

    #[test]
    fn deregister_scout_removes_keys_and_decrements_count() {
        let (env, contract_id, client) = setup();
        let wallet = Address::generate(&env);
        let scout_id = client.register_scout(&wallet, &String::from_str(&env, "NG"));
        client.deactivate_scout(&scout_id);
        assert_eq!(client.get_scout_count(), 1);

        client.deregister_scout(&scout_id);
        assert_eq!(
            count_events(&env, "scout_deregistered", Some(&contract_id)),
            1
        );
        assert_eq!(client.get_scout_count(), 0);
        assert!(matches!(
            client.try_get_scout(&scout_id),
            Err(Ok(ScoutChainError::ScoutNotFound))
        ));
        assert!(matches!(
            client.try_get_scout_by_wallet(&wallet),
            Err(Ok(ScoutChainError::ScoutNotFound))
        ));
        env.as_contract(&contract_id, || {
            assert!(!env
                .storage()
                .persistent()
                .has(&DataKey::ScoutDeactivated(scout_id)));
            // Cooldown marker is intentionally kept.
            assert!(env
                .storage()
                .persistent()
                .has(&DataKey::ScoutRegLastSent(wallet.clone())));
        });
    }

    #[test]
    fn deregister_unknown_scout_fails() {
        let (_env, _, client) = setup();
        assert_eq!(
            client.try_deregister_scout(&42u64),
            Err(Ok(ScoutChainError::ScoutNotFound))
        );
    }

    #[test]
    fn register_scout_allowed_at_cap_minus_one() {
        let (env, contract_id, client) = setup();
        set_live_scouts(&env, &contract_id, MAX_SCOUTS - 1);
        client.register_scout(&Address::generate(&env), &String::from_str(&env, "NG"));
        assert_eq!(client.get_scout_count(), MAX_SCOUTS);
    }

    #[test]
    fn register_scout_rejected_at_cap() {
        let (env, contract_id, client) = setup();
        set_live_scouts(&env, &contract_id, MAX_SCOUTS);
        assert_eq!(
            client.try_register_scout(&Address::generate(&env), &String::from_str(&env, "NG")),
            Err(Ok(ScoutChainError::ScoutCapReached))
        );
    }

    #[test]
    fn admin_seed_scout_respects_cap() {
        let (env, contract_id, client) = setup();
        let region = String::from_str(&env, "NG");
        set_live_scouts(&env, &contract_id, MAX_SCOUTS - 1);
        client.admin_seed_scout(&Address::generate(&env), &region, &1u64, &0u64, &false);
        assert_eq!(
            client.try_admin_seed_scout(&Address::generate(&env), &region, &2u64, &0u64, &false),
            Err(Ok(ScoutChainError::ScoutCapReached))
        );
    }
}
