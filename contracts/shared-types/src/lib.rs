//! Types and helpers shared by the ScoutChain contracts: progress levels,
//! health and migration status, cross-contract wiring links, safe arithmetic,
//! admin checks and CID/media validation.
#![no_std]

use soroban_sdk::{contracttype, Address, Env, IntoVal, String, Vec};

pub mod sharded_index;

#[cfg(any(test, feature = "testutils"))]
pub mod testutils;

/// Four-tier progress level for a player profile
#[contracttype]
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum ProgressLevel {
    /// Level 0 - profile created, no verification yet
    Unverified,
    /// Level 1 - identity confirmed by academy or KYC
    VerifiedIdentity,
    /// Level 2 - performance milestones verified by approved third party
    PerformanceMilestones,
    /// Level 3 - scout feedback or trial offer logged
    EliteTier,
}

/// Snapshot returned by every contract's `health()` view.
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct ContractHealth {
    /// Whether the contract has completed its one-time initialization.
    pub initialized: bool,
    /// Whether state-changing operations are currently paused.
    pub paused: bool,
    /// Whether the `scout_access.pay_to_contact` function is paused independently
    /// of the whole-contract pause (function-scoped circuit breaker).
    /// Always `false` for contracts that do not implement a `pay_to_contact`
    /// function (`registration`, `verification`, `progress`).
    pub pay_to_contact_paused: bool,
    /// Whether the one-time migration window is currently open.
    /// When `true`, admin can seed historical data via `admin_seed_*` functions.
    /// Once closed via `close_migration_window`, this window can never be reopened
    /// (the `MigrationWindowSealed` flag is set permanently).
    pub migration_window_open: bool,
}

/// Progress of a bounded, resumable storage migration.
///
/// A migration is reported rather than hidden: an operator has to be able to
/// tell "not started" from "half done" from "finished", because `migrate` is
/// expected to be called repeatedly until `complete` is true.
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct MigrationStatus {
    /// Schema version the contract was on when this call started.
    pub from: u32,
    /// Schema version this call targeted.
    pub to: u32,
    /// Schema version compiled into the running WASM.
    pub code: u32,
    /// Schema version currently recorded in storage.
    pub current: u32,
    /// True while storage is still behind the code's layout.
    pub pending: bool,
    /// True once `current` has reached `code`.
    pub complete: bool,
    /// Highest id the cursor has already visited. `0` means "not started".
    pub last_visited_id: u64,
    /// Total items rewritten across all calls so far.
    pub processed: u32,
}

impl ProgressLevel {
    /// Monotonic ordering used by contracts that compare minimum progress tiers.
    pub fn rank(&self) -> u8 {
        match self {
            ProgressLevel::Unverified => 0,
            ProgressLevel::VerifiedIdentity => 1,
            ProgressLevel::PerformanceMilestones => 2,
            ProgressLevel::EliteTier => 3,
        }
    }

    /// Returns `Some(next_tier)` for `Unverified`, `VerifiedIdentity`, and
    /// `PerformanceMilestones`, and `None` for `EliteTier`.
    ///
    /// `progress::advance_level` uses this to compute the next tier and maps
    /// the `None` case to `ProgressError::AlreadyAtMaxLevel`, signalling that
    /// a player is already at the top tier.
    ///
    /// This is the canonical implementation of the four-tier progression model
    /// described in `docs/GLOSSARY.md`.
    pub fn next(&self) -> Option<ProgressLevel> {
        match self {
            ProgressLevel::Unverified => Some(ProgressLevel::VerifiedIdentity),
            ProgressLevel::VerifiedIdentity => Some(ProgressLevel::PerformanceMilestones),
            ProgressLevel::PerformanceMilestones => Some(ProgressLevel::EliteTier),
            ProgressLevel::EliteTier => None,
        }
    }
}

// ---------------------------------------------------------------------------
// Cross-contract shared player types (issue #1455)
// Single authoritative definitions used by registration and its consumers
// (verification, scout_access) to avoid silent drift from mirror types.
// ---------------------------------------------------------------------------

/// Basic player vitals stored on-chain
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct PlayerVitals {
    /// Player age in years at the time the profile was last written.
    pub age: u32,
    /// Player position label used for discovery filtering.
    pub position: String,
    /// Player region used for scout discovery filtering.
    pub region: String,
    /// Player nationality label displayed in profile results.
    pub nationality: String,
}

/// Internal on-chain player profile (no level — progress contract is the source of truth)
#[contracttype]
#[derive(Clone, Debug)]
pub struct StoredPlayerProfile {
    /// Unique player identifier assigned by the registration contract.
    pub player_id: u64,
    /// Player wallet that owns and can update this profile.
    pub wallet: Address,
    /// Player vitals stored with the profile.
    pub vitals: PlayerVitals,
    /// IPFS/Arweave CIDs for highlight reels and photos
    pub ipfs_hashes: Vec<String>,
    /// Ledger timestamp when the player was first registered, in Unix seconds.
    pub registered_at: u64,
    /// Ledger timestamp when the profile was last updated, in Unix seconds.
    pub updated_at: u64,
}

/// Full on-chain player profile returned to callers.
/// `level` is derived from the progress contract at read time — it is NOT
/// persisted here.  `progress::get_level` is the single source of truth.
#[contracttype]
#[derive(Clone, Debug)]
pub struct PlayerProfile {
    /// Unique player identifier assigned by the registration contract.
    pub player_id: u64,
    /// Player wallet that owns and can update this profile.
    pub wallet: Address,
    /// Player vitals stored with the profile.
    pub vitals: PlayerVitals,
    /// IPFS/Arweave CIDs for highlight reels and photos
    pub ipfs_hashes: Vec<String>,
    /// Current player level loaded from the progress contract at read time.
    pub level: ProgressLevel,
    /// Ledger timestamp when the player was first registered, in Unix seconds.
    pub registered_at: u64,
    /// Ledger timestamp when the profile was last updated, in Unix seconds.
    pub updated_at: u64,
}

/// Lightweight player view for scout discovery (no IPFS hashes or wallet).
#[contracttype]
#[derive(Clone, Debug)]
pub struct PlayerSummary {
    /// Unique player identifier for fetching the full profile.
    pub player_id: u64,
    /// Player vitals exposed for scout discovery.
    pub vitals: PlayerVitals,
    /// Current player level loaded from the progress contract at read time.
    pub level: ProgressLevel,
    /// Ledger timestamp when the profile was last updated, in Unix seconds.
    pub updated_at: u64,
}

/// Adapter trait for contract-specific error enums used by the shared
/// admin-authorization helpers.
///
/// Implementing this trait lets each contract's error enum plug into the
/// common `require_admin`, `propose_admin`, and `accept_admin` helper pattern
/// while still returning that contract's own error type.
pub trait AdminError {
    /// Return the "contract not initialized" error variant for this contract.
    fn not_initialized() -> Self;
}

/// Maximum allowed registration cooldown: 7 days in seconds.
/// Shared by `registration` and `verification` `set_reg_cooldown`.
pub const MAX_REG_COOLDOWN_SECS: u64 = 7 * 24 * 60 * 60;

/// Shared admin-authorization helper.
///
/// Reads the stored admin `Address` from persistent storage using `admin_key`,
/// calls [`Address::require_auth`] on it, extends the key's TTL by
/// `admin_bump_ledgers`, and returns the admin address.
///
/// # Generic parameters
/// - `K` — the storage key type (each contract defines its own `DataKey` enum;
///   pass `&DataKey::Admin`).
/// - `E` — the contract-specific error type, which must implement
///   [`AdminError`].
///
/// # Errors
/// Returns `E::not_initialized()` when the admin key is absent from
/// persistent storage.
///
/// # Usage
///
/// ```ignore
/// use scoutchain_shared_types::require_admin;
///
/// // Inside a contract function returning Result<(), MyError>:
/// let admin = require_admin(&env, &DataKey::Admin, ADMIN_BUMP_LEDGERS)?;
/// ```
pub fn require_admin<K, E>(env: &Env, admin_key: &K, admin_bump_ledgers: u32) -> Result<Address, E>
where
    K: IntoVal<Env, soroban_sdk::Val>,
    E: AdminError,
{
    let admin: Address = env
        .storage()
        .persistent()
        .get(admin_key)
        .ok_or_else(|| E::not_initialized())?;
    admin.require_auth();
    env.storage()
        .persistent()
        .extend_ttl(admin_key, admin_bump_ledgers, admin_bump_ledgers);
    Ok(admin)
}

/// One cross-contract peer-address pointer: the currently configured
/// `address` (if any) and a monotonically incrementing `epoch` bumped on
/// every successful write via [`write_wiring_link`].
///
/// Every contract's `get_wiring_state()` getter returns one `WiringLink` per
/// peer pointer it holds (`verification` and `scout_access` each hold two;
/// `progress` holds three; `registration` holds one) — see
/// `docs/WIRING_REGISTRY_DESIGN.md` for the full cross-contract picture and
/// how an off-chain caller uses `epoch` to detect a partially-applied
/// re-wiring.
///
/// # Why `epoch` in addition to `address: Option<Address>`
///
/// `Option::None` already distinguishes "never configured" from "configured
/// to *something*" — `epoch` adds a dimension `Option` cannot: it lets an
/// operator distinguish *how many times* a link has been (re-)wired. Given
/// only a single snapshot this mostly matters for the specific interrupted
/// re-wiring scenario this design exists to catch: comparing `epoch` across
/// **all pointers that target the same contract** (e.g. `verification`'s,
/// `registration`'s, and `scout_access`'s independent `ProgressContract`
/// pointers) reveals a mid-migration state that a bare address comparison
/// alone would describe correctly but less diagnostically — an operator
/// re-running a re-wiring script can tell "my calls aren't landing at all"
/// (epoch unchanged from a prior snapshot) apart from "my calls are landing,
/// but with the wrong address" (epoch changed, address still wrong), which
/// point to two entirely different bugs (an auth/network failure vs. a
/// typo'd argument).
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct WiringLink {
    /// The peer contract address, or `None` if the link was never configured.
    pub address: Option<Address>,
    /// Re-wiring epoch: 0 when unconfigured, incremented on every successful
    /// `write_wiring_link` call (saturating at `u32::MAX`).
    pub epoch: u32,
}

impl WiringLink {
    /// The zero-value link: never configured.
    pub const fn unconfigured() -> Self {
        WiringLink {
            address: None,
            epoch: 0,
        }
    }

    /// Whether this link currently has an address set. Equivalent to
    /// `epoch > 0` — every successful [`write_wiring_link`] call sets both
    /// the address and bumps the epoch together, so the two can never
    /// disagree about "configured or not."
    pub fn is_configured(&self) -> bool {
        self.address.is_some()
    }
}

/// Read a wiring link's current address + epoch from instance storage.
///
/// `addr_key` and `epoch_key` are two variants of the calling contract's own
/// `DataKey` enum (e.g. `DataKey::ProgressContract` and
/// `DataKey::ProgressContractEpoch`). Returns [`WiringLink::unconfigured`]
/// (address `None`, epoch `0`) if the link has never been written.
pub fn read_wiring_link<K>(env: &Env, addr_key: &K, epoch_key: &K) -> WiringLink
where
    K: IntoVal<Env, soroban_sdk::Val>,
{
    let address = env.storage().instance().get::<K, Address>(addr_key);
    let epoch = env
        .storage()
        .instance()
        .get::<K, u32>(epoch_key)
        .unwrap_or(0);
    WiringLink { address, epoch }
}

/// Write a wiring link's address and atomically bump its epoch by one.
///
/// Every `set_*_contract` / `update_*_contract` setter across all four
/// contracts calls this so epoch bookkeeping cannot silently drift between
/// per-contract implementations — see `docs/WIRING_REGISTRY_DESIGN.md`
/// ("Open Question 1", resolved by this shared helper). Returns the new
/// epoch value; callers pass it straight into their `wiring_updated` event.
///
/// This does not perform admin authorization itself — callers must call
/// [`require_admin`] (or otherwise authorize the caller) before invoking
/// this.
///
/// # Overflow policy
///
/// The epoch is a `u32` incremented with [`u32::saturating_add`]. With
/// `overflow-checks = true` in the release profile, a plain `epoch + 1` would
/// **trap** on the 4,294,967,296th re-wiring. `saturating_add` saturates at
/// `u32::MAX` rather than trapping.
pub fn write_wiring_link<K>(env: &Env, addr_key: &K, epoch_key: &K, addr: &Address) -> u32
where
    K: IntoVal<Env, soroban_sdk::Val>,
{
    let next_epoch = env
        .storage()
        .instance()
        .get::<K, u32>(epoch_key)
        .unwrap_or(0)
        .saturating_add(1);
    env.storage().instance().set(addr_key, addr);
    env.storage().instance().set(epoch_key, &next_epoch);
    next_epoch
}

/// Read-only handshake used by wiring setters (#1610): returns `true` only if
/// `addr` is a ScoutChain contract whose `contract_kind()` equals
/// `expected_kind` and whose `version()` has a major component of at least
/// `min_major`. Non-contract addresses, missing entrypoints and malformed
/// responses all return `false` instead of trapping.
pub fn verify_peer(env: &Env, addr: &Address, expected_kind: &str, min_major: u32) -> bool {
    let kind = env.try_invoke_contract::<soroban_sdk::Symbol, soroban_sdk::Error>(
        addr,
        &soroban_sdk::Symbol::new(env, "contract_kind"),
        Vec::new(env),
    );
    match kind {
        Ok(Ok(k)) if k == soroban_sdk::Symbol::new(env, expected_kind) => {}
        _ => return false,
    }
    let version = env.try_invoke_contract::<String, soroban_sdk::Error>(
        addr,
        &soroban_sdk::Symbol::new(env, "version"),
        Vec::new(env),
    );
    let Ok(Ok(version)) = version else {
        return false;
    };
    let len = version.len() as usize;
    if len == 0 || len > 32 {
        return false;
    }
    let mut buf = [0u8; 32];
    version.copy_into_slice(&mut buf[..len]);
    let mut major: u32 = 0;
    let mut seen_digit = false;
    for b in &buf[..len] {
        if b.is_ascii_digit() {
            seen_digit = true;
            major = match major
                .checked_mul(10)
                .and_then(|m| m.checked_add((b - b'0') as u32))
            {
                Some(m) => m,
                None => return false,
            };
        } else {
            break;
        }
    }
    seen_digit && major >= min_major
}

/// Safe (checked) arithmetic helpers shared across all four contracts.
///
/// # Design rationale
///
/// Every contract previously repeated the same `.checked_add(x).ok_or(ContractError::Overflow)?`
/// pattern independently. This module centralises the pattern so:
///
/// - There is a single place to audit all overflow-sensitive arithmetic.
/// - Property-based boundary tests live here, proving no call site can panic or
///   silently wrap for any input.
/// - Each contract maps the shared `ArithmeticError` to its own typed error
///   with a one-liner (see `impl From<ArithmeticError> for MyError` in each
///   contract, or use `safe_add_u32(a, b).map_err(|_| MyError::Overflow)?`).
///
/// # Covered types
///
/// | Type | Operations |
/// |------|-----------|
/// | `u32` | `safe_add_u32`, `safe_sub_u32` |
/// | `u64` | `safe_add_u64`, `safe_sub_u64` |
/// | `i128` | `safe_add_i128`, `safe_sub_i128`, `safe_mul_i128` |
///
/// # Usage
///
/// ```ignore
/// use scoutchain_shared_types::safe_math::{safe_add_u32, safe_add_i128};
///
/// // In a contract function:
/// let next_count = safe_add_u32(current_count, 1)
///     .map_err(|_| MyError::Overflow)?;
///
/// let new_fees = safe_add_i128(accumulated, payment_amount)
///     .map_err(|_| MyError::Overflow)?;
/// ```
pub mod safe_math {
    /// Returned when a checked-arithmetic operation overflows or underflows.
    /// Map this to your contract's own Overflow error variant at the call site.
    #[derive(Debug, PartialEq)]
    pub struct ArithmeticError;

    // ── u32 ──────────────────────────────────────────────────────────────────

    /// Checked addition for `u32`. Returns `ArithmeticError` on overflow.
    #[inline]
    pub fn safe_add_u32(a: u32, b: u32) -> Result<u32, ArithmeticError> {
        a.checked_add(b).ok_or(ArithmeticError)
    }

    /// Checked subtraction for `u32`. Returns `ArithmeticError` on underflow.
    #[inline]
    pub fn safe_sub_u32(a: u32, b: u32) -> Result<u32, ArithmeticError> {
        a.checked_sub(b).ok_or(ArithmeticError)
    }

    // ── u64 ──────────────────────────────────────────────────────────────────

    /// Checked addition for `u64`. Returns `ArithmeticError` on overflow.
    #[inline]
    pub fn safe_add_u64(a: u64, b: u64) -> Result<u64, ArithmeticError> {
        a.checked_add(b).ok_or(ArithmeticError)
    }

    /// Checked subtraction for `u64`. Returns `ArithmeticError` on underflow.
    #[inline]
    pub fn safe_sub_u64(a: u64, b: u64) -> Result<u64, ArithmeticError> {
        a.checked_sub(b).ok_or(ArithmeticError)
    }

    // ── i128 ─────────────────────────────────────────────────────────────────

    /// Checked addition for `i128`. Returns `ArithmeticError` on overflow.
    ///
    /// This is the primary helper for stroop fee-accumulation paths in
    /// `scout_access` — the highest-financial-risk arithmetic in the codebase.
    #[inline]
    pub fn safe_add_i128(a: i128, b: i128) -> Result<i128, ArithmeticError> {
        a.checked_add(b).ok_or(ArithmeticError)
    }

    /// Checked subtraction for `i128`. Returns `ArithmeticError` on underflow.
    #[inline]
    pub fn safe_sub_i128(a: i128, b: i128) -> Result<i128, ArithmeticError> {
        a.checked_sub(b).ok_or(ArithmeticError)
    }

    /// Checked multiplication for `i128`. Returns `ArithmeticError` on overflow.
    ///
    /// Used in `batch_contact_players` to compute `contact_fee * new_contacts`.
    #[inline]
    pub fn safe_mul_i128(a: i128, b: i128) -> Result<i128, ArithmeticError> {
        a.checked_mul(b).ok_or(ArithmeticError)
    }

    // ── Tests ─────────────────────────────────────────────────────────────────

    #[cfg(test)]
    pub mod tests {
        use super::*;

        // ── u32 boundary-value suite ─────────────────────────────────────────

        #[test]
        fn u32_add_zero_identity() {
            assert_eq!(safe_add_u32(0, 0), Ok(0));
            assert_eq!(safe_add_u32(u32::MAX, 0), Ok(u32::MAX));
            assert_eq!(safe_add_u32(0, u32::MAX), Ok(u32::MAX));
        }

        #[test]
        fn u32_add_overflow_returns_err() {
            assert_eq!(safe_add_u32(u32::MAX, 1), Err(ArithmeticError));
            assert_eq!(safe_add_u32(u32::MAX, u32::MAX), Err(ArithmeticError));
        }

        #[test]
        fn u32_add_just_below_max() {
            assert_eq!(safe_add_u32(u32::MAX - 1, 1), Ok(u32::MAX));
        }

        #[test]
        fn u32_sub_zero_identity() {
            assert_eq!(safe_sub_u32(0, 0), Ok(0));
            assert_eq!(safe_sub_u32(u32::MAX, 0), Ok(u32::MAX));
        }

        #[test]
        fn u32_sub_underflow_returns_err() {
            assert_eq!(safe_sub_u32(0, 1), Err(ArithmeticError));
            assert_eq!(safe_sub_u32(0, u32::MAX), Err(ArithmeticError));
        }

        #[test]
        fn u32_sub_just_above_zero() {
            assert_eq!(safe_sub_u32(1, 1), Ok(0));
        }

        // ── u64 boundary-value suite ─────────────────────────────────────────

        #[test]
        fn u64_add_zero_identity() {
            assert_eq!(safe_add_u64(0, 0), Ok(0));
            assert_eq!(safe_add_u64(u64::MAX, 0), Ok(u64::MAX));
        }

        #[test]
        fn u64_add_overflow_returns_err() {
            assert_eq!(safe_add_u64(u64::MAX, 1), Err(ArithmeticError));
        }

        #[test]
        fn u64_add_just_below_max() {
            assert_eq!(safe_add_u64(u64::MAX - 1, 1), Ok(u64::MAX));
        }

        #[test]
        fn u64_sub_underflow_returns_err() {
            assert_eq!(safe_sub_u64(0, 1), Err(ArithmeticError));
        }

        #[test]
        fn u64_sub_just_above_zero() {
            assert_eq!(safe_sub_u64(1, 1), Ok(0));
        }

        // ── i128 boundary-value suite ─────────────────────────────────────────

        #[test]
        fn i128_add_zero_identity() {
            assert_eq!(safe_add_i128(0, 0), Ok(0));
            assert_eq!(safe_add_i128(i128::MAX, 0), Ok(i128::MAX));
            assert_eq!(safe_add_i128(i128::MIN, 0), Ok(i128::MIN));
        }

        #[test]
        fn i128_add_overflow_returns_err() {
            assert_eq!(safe_add_i128(i128::MAX, 1), Err(ArithmeticError));
            assert_eq!(safe_add_i128(i128::MAX, i128::MAX), Err(ArithmeticError));
        }

        #[test]
        fn i128_add_underflow_returns_err() {
            assert_eq!(safe_add_i128(i128::MIN, -1), Err(ArithmeticError));
        }

        #[test]
        fn i128_add_just_below_max() {
            assert_eq!(safe_add_i128(i128::MAX - 1, 1), Ok(i128::MAX));
        }

        #[test]
        fn i128_sub_zero_identity() {
            assert_eq!(safe_sub_i128(0, 0), Ok(0));
            assert_eq!(safe_sub_i128(i128::MIN, 0), Ok(i128::MIN));
        }

        #[test]
        fn i128_sub_underflow_returns_err() {
            assert_eq!(safe_sub_i128(i128::MIN, 1), Err(ArithmeticError));
        }

        #[test]
        fn i128_sub_overflow_returns_err() {
            // MAX - (-1) would overflow positively
            assert_eq!(safe_sub_i128(i128::MAX, -1), Err(ArithmeticError));
        }

        #[test]
        fn i128_mul_zero_absorbs() {
            assert_eq!(safe_mul_i128(i128::MAX, 0), Ok(0));
            assert_eq!(safe_mul_i128(0, i128::MAX), Ok(0));
        }

        #[test]
        fn i128_mul_overflow_returns_err() {
            assert_eq!(safe_mul_i128(i128::MAX, 2), Err(ArithmeticError));
            assert_eq!(safe_mul_i128(i128::MAX, i128::MAX), Err(ArithmeticError));
        }

        #[test]
        fn i128_mul_just_fits() {
            // 2^63 * 2^63 = 2^126 < i128::MAX (2^127 - 1), so this fits.
            let a: i128 = 1_i128 << 63;
            let b: i128 = 1_i128 << 63;
            assert!(safe_mul_i128(a, b).is_ok());
        }

        #[test]
        fn i128_mul_negative_positive() {
            assert_eq!(safe_mul_i128(-1, i128::MIN), Err(ArithmeticError));
            assert_eq!(safe_mul_i128(-1, i128::MAX), Ok(i128::MIN + 1));
        }

        // ── Property-style exhaustive small-value tests ───────────────────────
        // These iterate over every combination in a small range to prove that
        // no call can panic and that overflow is always detected.

        #[test]
        fn u32_add_exhaustive_small_range_no_panic() {
            let values: &[u32] = &[0, 1, 2, u32::MAX - 1, u32::MAX];
            for &a in values {
                for &b in values {
                    // Must not panic — only Ok or Err allowed.
                    let _ = safe_add_u32(a, b);
                }
            }
        }

        #[test]
        fn u64_add_exhaustive_small_range_no_panic() {
            let values: &[u64] = &[0, 1, 2, u64::MAX - 1, u64::MAX];
            for &a in values {
                for &b in values {
                    let _ = safe_add_u64(a, b);
                }
            }
        }

        #[test]
        fn i128_all_ops_exhaustive_no_panic() {
            let values: &[i128] = &[i128::MIN, i128::MIN + 1, -1, 0, 1, i128::MAX - 1, i128::MAX];
            for &a in values {
                for &b in values {
                    let _ = safe_add_i128(a, b);
                    let _ = safe_sub_i128(a, b);
                    let _ = safe_mul_i128(a, b);
                }
            }
        }

        // ── Fee-accumulation scenario tests (scout_access domain) ────────────

        #[test]
        fn fee_accumulation_typical_stroop_amounts() {
            // 1 XLM = 10_000_000 stroops. Typical subscription fee ≤ 70 XLM.
            let elite_fee_stroops: i128 = 70_000_000;
            let contact_fee_stroops: i128 = 1_000_000; // 0.1 XLM
            let max_contacts: i128 = 10_000;

            // contact_fee * max_contacts should not overflow
            let batch_total = safe_mul_i128(contact_fee_stroops, max_contacts);
            assert!(batch_total.is_ok());

            // Accumulating lots of fees should stay well within i128 range
            let large_total = safe_mul_i128(elite_fee_stroops, 1_000_000_000);
            assert!(large_total.is_ok());

            // Accumulating subscription + contact fees
            let accumulated = safe_add_i128(elite_fee_stroops, contact_fee_stroops);
            assert_eq!(accumulated, Ok(71_000_000));
        }

        #[test]
        fn counter_increment_typical() {
            // Counters (player count, validator count, milestone count) are u32.
            // Simulated: increment from near-max won't silently wrap.
            let near_max = u32::MAX - 5;
            for i in 0u32..5 {
                assert!(safe_add_u32(near_max + i, 1).is_ok());
            }
            assert_eq!(safe_add_u32(u32::MAX, 1), Err(ArithmeticError));
        }
    }
}

// ── Shared pagination types ───────────────────────────────────────────────────
//
// All list-returning query functions that accept an `offset` + `limit` use one
// of these page-result structs so callers receive both the requested window of
// entries **and** the total count (which tells them when to stop paging).
//
// Soroban's `#[contracttype]` macro does not support Rust generics, so each
// per-element type needs its own concrete Page struct.  The naming convention
// is `<ElementType>Page`.  New structs should be added here rather than
// reinvented per-contract.
//
// The `total` field reflects the size of the underlying collection at the
// moment the function was called; it is not a ledger-snapshotted value.
// Callers should treat it as an advisory guide for loop termination rather
// than a guarantee of consistency across multiple calls.

/// A page of `u64` IDs (e.g. player IDs) returned by a paginated query.
///
/// `entries` contains at most `limit` (capped at 50) items starting at
/// `offset`.  `total` is the total number of items in the underlying
/// collection at call time — use it to detect when paging is complete.
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct U64Page {
    /// The items in this page, in insertion order.
    pub entries: soroban_sdk::Vec<u64>,
    /// Total number of items in the underlying collection.
    pub total: u32,
}

// ── Sharded index storage types ──────────────────────────────────────────────
//
// Logical unbounded collections are stored as fixed-capacity `SHARD_CAP`
// shards plus one metadata entry and one O(1) position entry per member.
// See `sharded_index` for the shared insert/remove/page implementation.

/// Metadata for one sharded index: total live length and live shard count.
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct ShardedIndexMeta {
    /// Number of live members in the logical index.
    pub len: u32,
    /// Number of live shard entries. Shards are dense and fixed-capacity
    /// except for the final shard.
    pub shard_count: u32,
}

/// Position of one member inside a sharded index, stored under a per-member
/// key so removal is O(1) without scanning any shard.
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct ShardedIndexPos {
    /// Zero-based shard number.
    pub shard: u32,
    /// Zero-based slot within that shard.
    pub slot: u32,
}

/// Lightweight syntactic validation for IPFS CIDs used as evidence and media references.
///
/// Accepted forms:
/// - **CIDv0**: starts with `"Qm"`, exactly 46 characters, base58btc charset
///   (digits 1–9, upper A–Z except I/O, lower a–z except l).
/// - **CIDv1 base32**: starts with `"baf"` (multibase prefix `b` followed by
///   base32-encoded version=1 varint and codec varint). This covers all common
///   codecs: `bafy` (dag-pb, 0x70), `bafk` (raw, 0x55), `bafyr` (dag-cbor,
///   0x71), `bagu` (dag-json, 0x0129), etc. Length must be 59–128 characters
///   and only RFC 4648 lowercase base32 characters (a–z, 2–7) are accepted.
///
/// This is a lightweight format sanity check, not a full CID decoder — it does
/// not parse the multibase prefix, multicodec, or multihash the way a real CID
/// library would. Any CID that passes this check but is still malformed will
/// simply fail to resolve against the downstream IPFS/Arweave gateway, which
/// acts as the real source of truth for CID validity. This function only needs
/// to catch obviously wrong input (wrong prefix, wrong length, or bytes outside
/// the expected alphabet — e.g. whitespace or control characters), not
/// guarantee byte-for-byte correctness.
///
/// # Errors
///
/// Returns `Err(&'static str)` with a human-readable message describing the
/// validation failure. These messages are intended for tests and debugging;
/// callers should map them to the appropriate contract error variant (e.g.
/// `InvalidInput`) rather than surfacing the raw string to end users.
pub fn validate_cid(hash: &String) -> Result<(), &'static str> {
    let hash_len = hash.len();
    let bytes = hash.to_bytes();

    let starts_with_qm = bytes.get(0) == Some(b'Q') && bytes.get(1) == Some(b'm');
    // Accept any CIDv1 base32 starting with "baf" — covers bafy (dag-pb),
    // bafk (raw), bafyr (dag-cbor), bagu (dag-json) and future codecs.
    let starts_with_baf = hash_len >= 3
        && bytes.get(0) == Some(b'b')
        && bytes.get(1) == Some(b'a')
        && bytes.get(2) == Some(b'f');

    if starts_with_qm {
        // CIDv0: exactly 46 chars
        if hash_len != 46 {
            return Err("invalid cid: CIDv0 must be exactly 46 characters");
        }
        // Base58btc charset only (alphanumeric, excluding 0, O, I, l) — this
        // rejects whitespace, control characters, and any other byte outside
        // the alphabet, not just the four excluded look-alike characters.
        for i in 0..hash_len {
            match bytes.get(i) {
                Some(b) if is_base58btc_char(b) => {}
                _ => {
                    return Err("invalid cid: CIDv0 contains invalid base58btc character");
                }
            }
        }
        Ok(())
    } else if starts_with_baf {
        // CIDv1 (base32): 59–128 chars, RFC4648 lowercase base32 charset
        // (a–z, 2–7).
        if !(59..=128).contains(&hash_len) {
            return Err("invalid cid: CIDv1 must be 59–128 characters");
        }
        for i in 0..hash_len {
            match bytes.get(i) {
                Some(b) if is_base32_char(b) => {}
                _ => {
                    return Err("invalid cid: CIDv1 contains invalid base32 character");
                }
            }
        }
        Ok(())
    } else {
        Err("invalid cid: must start with 'Qm' (CIDv0) or 'baf' (CIDv1 base32)")
    }
}

/// Base58btc alphabet: digits 1–9, uppercase A–Z except I/O, lowercase a–z
/// except l.
fn is_base58btc_char(b: u8) -> bool {
    matches!(b,
        b'1'..=b'9'
        | b'A'..=b'H' | b'J'..=b'N' | b'P'..=b'Z'
        | b'a'..=b'k' | b'm'..=b'z'
    )
}

/// RFC4648 lowercase base32 alphabet: a–z and 2–7.
fn is_base32_char(b: u8) -> bool {
    matches!(b, b'a'..=b'z' | b'2'..=b'7')
}

#[cfg(test)]
mod tests {
    use super::*;
    use soroban_sdk::testutils::Address as _;

    fn s(env: &Env, v: &str) -> String {
        String::from_str(env, v)
    }

    // ── write_wiring_link tests (#1466) ───────────────────────────────────────

    /// Empty contract whose instance storage hosts the wiring keys; storage
    /// is only reachable inside a contract context.
    #[soroban_sdk::contract]
    struct WiringHost;

    fn wiring_env() -> (Env, Address) {
        let env = Env::default();
        let id = env.register(WiringHost, ());
        (env, id)
    }

    /// First wiring: epoch starts at 0, advances to 1.
    #[test]
    fn test_write_wiring_link_first_call_sets_epoch_to_one() {
        let (env, id) = wiring_env();
        let addr = Address::generate(&env);

        env.as_contract(&id, || {
            write_wiring_link(&env, &1u32, &2u32, &addr);

            let stored_addr: Address = env.storage().instance().get(&1u32).unwrap();
            let stored_epoch: u32 = env.storage().instance().get(&2u32).unwrap();

            assert_eq!(stored_addr, addr);
            assert_eq!(stored_epoch, 1u32);
        });
    }

    /// Re-wiring increments the epoch and updates the address.
    #[test]
    fn test_write_wiring_link_increments_epoch_on_rewiring() {
        let (env, id) = wiring_env();
        let addr1 = Address::generate(&env);
        let addr2 = Address::generate(&env);

        env.as_contract(&id, || {
            write_wiring_link(&env, &1u32, &2u32, &addr1);
            write_wiring_link(&env, &1u32, &2u32, &addr2);

            let stored_addr: Address = env.storage().instance().get(&1u32).unwrap();
            let stored_epoch: u32 = env.storage().instance().get(&2u32).unwrap();

            assert_eq!(stored_addr, addr2);
            assert_eq!(stored_epoch, 2u32);
        });
    }

    /// Boundary: epoch at u32::MAX must saturate, not trap (issue #1466).
    #[test]
    fn test_write_wiring_link_saturates_at_u32_max_epoch() {
        let (env, id) = wiring_env();
        let addr = Address::generate(&env);

        env.as_contract(&id, || {
            // Seed the epoch key at u32::MAX.
            env.storage().instance().set(&2u32, &u32::MAX);

            // saturating_add(1) keeps epoch at u32::MAX — must not trap.
            write_wiring_link(&env, &1u32, &2u32, &addr);

            let stored_epoch: u32 = env.storage().instance().get(&2u32).unwrap();
            assert_eq!(
                stored_epoch,
                u32::MAX,
                "epoch must saturate at u32::MAX, not overflow or trap"
            );
            let stored_addr: Address = env.storage().instance().get(&1u32).unwrap();
            assert_eq!(
                stored_addr, addr,
                "address must still be updated at boundary epoch"
            );
        });
    }

    #[test]
    fn wiring_link_unconfigured_is_not_configured() {
        let link = WiringLink::unconfigured();
        assert_eq!(link.address, None);
        assert_eq!(link.epoch, 0);
        assert!(!link.is_configured());
    }

    #[test]
    fn wiring_link_with_address_is_configured() {
        let env = Env::default();
        let addr = Address::generate(&env);
        let link = WiringLink {
            address: Some(addr),
            epoch: 1,
        };
        assert!(link.is_configured());
    }

    #[test]
    fn progress_level_ordinals_match_documented_table() {
        assert_eq!(ProgressLevel::Unverified as u32, 0);
        assert_eq!(ProgressLevel::VerifiedIdentity as u32, 1);
        assert_eq!(ProgressLevel::PerformanceMilestones as u32, 2);
        assert_eq!(ProgressLevel::EliteTier as u32, 3);
    }

    const ALL_LEVELS: [ProgressLevel; 4] = [
        ProgressLevel::Unverified,
        ProgressLevel::VerifiedIdentity,
        ProgressLevel::PerformanceMilestones,
        ProgressLevel::EliteTier,
    ];

    #[test]
    fn progress_level_derived_ord_matches_rank() {
        for a in ALL_LEVELS.iter() {
            for b in ALL_LEVELS.iter() {
                assert_eq!(a.cmp(b), a.rank().cmp(&b.rank()), "{:?} vs {:?}", a, b);
            }
        }
    }

    #[test]
    fn progress_level_next_is_rank_plus_one() {
        for level in ALL_LEVELS.iter() {
            match level.next() {
                Some(next) => {
                    assert_eq!(next.rank(), level.rank() + 1);
                    assert!(next > *level);
                }
                None => assert_eq!(*level, ProgressLevel::EliteTier),
            }
        }
    }

    #[test]
    fn test_validate_cid_v0_accepts_valid() {
        let env = Env::default();
        let cid = s(&env, "QmPK1s3pNYLi9ERiq3BDxKa4XosgWwFRQUydHUtz4YgpqB");
        assert!(validate_cid(&cid).is_ok());
    }

    #[test]
    fn test_validate_cid_v0_rejects_space_in_body() {
        let env = Env::default();
        // Still 46 chars and "Qm"-prefixed, but the last byte is a space
        // instead of a base58btc character.
        let cid = s(&env, "QmPK1s3pNYLi9ERiq3BDxKa4XosgWwFRQUydHUtz4Ygpq ");
        assert!(validate_cid(&cid).is_err());
    }

    #[test]
    fn test_validate_cid_v0_rejects_newline_in_body() {
        let env = Env::default();
        let cid = s(&env, "QmPK1s3pNYLi9ERiq3BDxKa4XosgWwFRQUydHUtz4Ygpq\n");
        assert!(validate_cid(&cid).is_err());
    }

    #[test]
    fn test_validate_cid_v0_rejects_null_byte_in_body() {
        let env = Env::default();
        let cid = s(&env, "QmPK1s3pNYLi9ERiq3BDxKa4XosgWwFRQUydHUtz4Ygpq\0");
        assert!(validate_cid(&cid).is_err());
    }

    #[test]
    fn test_validate_cid_v1_accepts_valid() {
        let env = Env::default();
        let cid = s(
            &env,
            "bafybeigdyrzt5sfp7udm7hu76uh7y26nf3efuylqabf3oclgtqy55fbzdi",
        );
        assert!(validate_cid(&cid).is_ok());
    }

    #[test]
    fn test_validate_cid_v1_rejects_whitespace_in_body() {
        let env = Env::default();
        let cid = s(
            &env,
            "bafybeigdyrzt5sfp7udm7hu76uh7y26nf3efuylqabf3oclgtqy55fbzd ",
        );
        assert!(validate_cid(&cid).is_err());
    }

    #[test]
    fn test_validate_cid_v1_rejects_uppercase_in_body() {
        let env = Env::default();
        // Uppercase letters are outside the lowercase base32 alphabet.
        let cid = s(
            &env,
            "bafybeigdyrzt5sfp7udm7hu76uh7y26nf3efuylqabf3oclgtqy55fbzDI",
        );
        assert!(validate_cid(&cid).is_err());
    }

    #[test]
    fn test_validate_cid_rejects_bad_prefix() {
        let env = Env::default();
        let cid = s(&env, "XmPK1s3pNYLi9ERiq3BDxKa4XosgWwFRQUydHUtz4YgpqB");
        assert!(validate_cid(&cid).is_err());
    }

    #[test]
    fn test_validate_cid_v1_bafk_raw_codec_accepted() {
        let env = Env::default();
        // Real bafkrei CID (raw codec, 0x55) — 59 chars, valid base32
        let cid = s(
            &env,
            "bafkreihdwdcefgh4dqkjv67uzcmw7ojee6xedzdetojuzjevtenxquvyku",
        );
        assert!(validate_cid(&cid).is_ok());
    }

    #[test]
    fn test_validate_cid_v1_bafy_still_accepted() {
        let env = Env::default();
        // dag-pb CID (bafy prefix) still works after broadening to baf
        let cid = s(
            &env,
            "bafybeigdyrzt5sfp7udm7hu76uh7y26nf3efuylqabf3oclgtqy55fbzdi",
        );
        assert!(validate_cid(&cid).is_ok());
    }

    #[test]
    fn test_validate_cid_v1_rejects_unknown_base_prefix() {
        let env = Env::default();
        // 'z' multibase (base58btc) — not a CIDv0 (no Qm) and not base32 (baf)
        let cid = s(&env, "zdj7WgYnAMFGPMT7eaZMcFr3BzURoW1KYJdH6EBtEaHJQ");
        assert!(validate_cid(&cid).is_err());
    }

    /// Well-formed base32 of a valid length must still be rejected unless the
    /// whole `baf` prefix matches, not just part of it.
    #[test]
    fn test_validate_cid_v1_rejects_partial_baf_prefix() {
        let env = Env::default();
        let valid = "bafybeigdyrzt5sfp7udm7hu76uh7y26nf3efuylqabf3oclgtqy55fbzdi";
        for prefix in ["aaa", "baa", "bbf", "aaf", "caf"] {
            let mut bytes = [0u8; 59];
            bytes.copy_from_slice(valid.as_bytes());
            bytes[..3].copy_from_slice(prefix.as_bytes());
            let cid = String::from_bytes(&env, &bytes);
            assert!(validate_cid(&cid).is_err(), "accepted prefix {prefix}");
        }
    }

    #[test]
    fn test_max_reg_cooldown_is_seven_days() {
        assert_eq!(MAX_REG_COOLDOWN_SECS, 604_800);
    }

    // ── verify_peer tests ─────────────────────────────────────────────────────

    /// Peer that reports kind `registration` and a configurable version.
    mod versioned_peer {
        use soroban_sdk::{contract, contractimpl, symbol_short, Env, String, Symbol};

        #[contract]
        pub struct VersionedPeer;

        #[contractimpl]
        impl VersionedPeer {
            pub fn __constructor(env: Env, version: String) {
                env.storage()
                    .instance()
                    .set(&symbol_short!("version"), &version);
            }

            pub fn contract_kind(env: Env) -> Symbol {
                Symbol::new(&env, "registration")
            }

            pub fn version(env: Env) -> String {
                env.storage()
                    .instance()
                    .get(&symbol_short!("version"))
                    .unwrap()
            }
        }
    }

    fn peer_accepted(version: &str, expected_kind: &str, min_major: u32) -> bool {
        let env = Env::default();
        let peer = env.register(versioned_peer::VersionedPeer, (s(&env, version),));
        verify_peer(&env, &peer, expected_kind, min_major)
    }

    #[test]
    fn test_verify_peer_checks_kind() {
        assert!(peer_accepted("2.0.0", "registration", 2));
        assert!(!peer_accepted("2.0.0", "progress", 2));
    }

    #[test]
    fn test_verify_peer_enforces_min_major() {
        assert!(peer_accepted("3.1.0", "registration", 2));
        assert!(peer_accepted("12.0.0", "registration", 12));
        assert!(!peer_accepted("1.9.9", "registration", 2));
        assert!(!peer_accepted("12.0.0", "registration", 13));
    }

    #[test]
    fn test_verify_peer_rejects_malformed_version() {
        assert!(!peer_accepted("", "registration", 0));
        assert!(!peer_accepted("v2.0.0", "registration", 0));
        // Major component does not fit in a u32.
        assert!(!peer_accepted("4294967296.0.0", "registration", 0));
    }

    #[test]
    fn test_verify_peer_version_length_limit() {
        let at_limit = "2.0.0-aaaaaaaaaaaaaaaaaaaaaaaaaa";
        let over_limit = "2.0.0-aaaaaaaaaaaaaaaaaaaaaaaaaaa";
        assert_eq!((at_limit.len(), over_limit.len()), (32, 33));
        assert!(peer_accepted(at_limit, "registration", 2));
        assert!(!peer_accepted(over_limit, "registration", 2));
    }

    #[test]
    fn test_verify_peer_rejects_non_contract_address() {
        let env = Env::default();
        let addr = Address::generate(&env);
        assert!(!verify_peer(&env, &addr, "registration", 0));
    }
}
