//! Contract-upgrade rehearsal harness — `verification` contract.
//!
//! See `contracts/registration/tests/upgrade_rehearsal.rs` for the full write-up
//! of what this family of harnesses is, why it exists (turning the prose
//! "What survives an upgrade" table in `docs/DEPLOYMENT.md` into automated
//! assertions), and the WASM-swap mechanism and its limitation (a genuinely
//! different v2 artifact cannot be built in this toolchain-less sandbox, so the
//! real `upgrade()` code path is driven with an empty-bytes WASM blob — the same
//! mechanism the contract's own inline upgrade test uses).
//!
//! Run: `cargo test -p scoutchain-verification --test upgrade_rehearsal`.
//!
//! ## Contract-specific quirk exercised here
//!
//! Unlike the other contracts, `verification` guards its progress-contract link
//! with a one-time `ProgressContractSet` instance flag: `set_progress_contract`
//! returns `AlreadyConfigured` if called a second time. Because instance storage
//! (including that flag) survives an `upgrade()`, the post-upgrade re-wiring step
//! MUST use `update_progress_contract`, not `set_progress_contract`
//! (`docs/DEPLOYMENT.md`, "For `verification`, re-wire the progress contract
//! link"). The happy-path test re-wires with `update_progress_contract`; the
//! deliberately-broken test proves an operator who reaches for
//! `set_progress_contract` is caught.

use scoutchain_verification::{VerificationContract, VerificationContractClient};
use soroban_sdk::{
    testutils::{Address as _, Ledger},
    Address, Bytes, Env, String,
};

// Valid 46-char CIDv0 evidence hashes (base58btc, no 0/O/I/l). Each milestone
// needs a globally-unique evidence hash, so the trailing character differs.
const CID_1: &str = "QmPK1s3pNYLi9ERiq3BDxKa4XosgWwFRQUydHUtz4YgpqB";
const CID_2: &str = "QmPK1s3pNYLi9ERiq3BDxKa4XosgWwFRQUydHUtz4YgpqC";

// ---------------------------------------------------------------------------
// Harness
// ---------------------------------------------------------------------------

struct Harness {
    env: Env,
    verification: VerificationContractClient<'static>,
}

struct Seeded {
    validator: Address,
}

fn rehearse_upgrade(h: &Harness) {
    let new_wasm_hash = h.env.deployer().upload_contract_wasm(Bytes::new(&h.env));
    h.verification.upgrade(&new_wasm_hash);
}

fn setup() -> Harness {
    let env = Env::default();
    env.mock_all_auths();
    env.ledger().with_mut(|l| l.timestamp = 1_000_000);

    let admin = Address::generate(&env);
    let id = env.register(VerificationContract, (admin.clone(),));
    let verification = VerificationContractClient::new(&env, &id);
    verification.set_registration_contract(
        &scoutchain_shared_types::testutils::active_registry_stub(&env),
    );

    Harness { env, verification }
}

/// Seed a validator plus one approved milestone for each of two players.
///
/// The progress-contract link is wired LAST, after the approvals: with a link
/// set, `approve_milestone` would try to cross-call `advance_level`, so seeding
/// the milestones first keeps this harness self-contained (no progress crate).
fn seed(h: &Harness) -> Seeded {
    let validator = Address::generate(&h.env);
    h.verification.register_validator(
        &validator,
        &String::from_str(&h.env, "UEFA-B-License"),
        &String::from_str(&h.env, "Default Academy"),
        &soroban_sdk::Vec::new(&h.env),
    );

    h.verification.approve_milestone(
        &validator,
        &1u64,
        &String::from_str(&h.env, "scored"),
        &String::from_str(&h.env, CID_1),
        &None,
    );
    h.verification.approve_milestone(
        &validator,
        &2u64,
        &String::from_str(&h.env, "assisted"),
        &String::from_str(&h.env, CID_2),
        &None,
    );

    // Initial progress-contract wiring (sets the one-time ProgressContractSet
    // guard flag in instance storage).
    let progress_link = scoutchain_shared_types::testutils::peer_stub(&h.env, "progress");
    h.verification.set_progress_contract(&progress_link);

    Seeded { validator }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

/// Full rehearsal for `verification`.
#[test]
fn test_verification_upgrade_preserves_state() {
    let h = setup();
    let s = seed(&h);

    // --- Snapshot (pre-upgrade) ---
    let milestone_before = h.verification.get_milestone(&1u64, &1u32); // Milestone: PartialEq
    let p1_count = h.verification.get_milestone_count(&1u64);
    let validator_before = h.verification.get_validator(&s.validator);
    let total_before = h.verification.get_total_milestone_count(); // instance counter
    let active_validators = h.verification.get_active_validator_count(); // instance counter
    let health = h.verification.health();

    assert_eq!(p1_count, 1);
    assert_eq!(total_before, 2);
    assert_eq!(active_validators, 1);
    assert!(validator_before.active);
    assert!(health.initialized && !health.paused);

    // --- Upgrade ---
    rehearse_upgrade(&h);

    // Correct post-upgrade re-wiring: the ProgressContractSet guard survived the
    // upgrade, so we MUST use update_progress_contract (see module docs). This
    // must succeed without panicking.
    let new_progress_link = scoutchain_shared_types::testutils::peer_stub(&h.env, "progress");
    h.verification.update_progress_contract(&new_progress_link);

    // --- Assert: persistent storage survived ---
    // Validator registry row.
    let validator_after = h.verification.get_validator(&s.validator);
    assert_eq!(validator_after.wallet, validator_before.wallet);
    assert_eq!(validator_after.credentials, validator_before.credentials);
    assert!(validator_after.active);
    // Milestone records row (Milestone derives PartialEq — compare whole value).
    assert_eq!(h.verification.get_milestone(&1u64, &1u32), milestone_before);
    assert_eq!(h.verification.get_milestone_count(&1u64), p1_count);
    assert_eq!(h.verification.get_milestone_count(&2u64), 1);

    // --- Assert: instance flags / counters survived ---
    assert_eq!(h.verification.health(), health);
    assert_eq!(h.verification.get_total_milestone_count(), total_before);
    assert_eq!(
        h.verification.get_active_validator_count(),
        active_validators
    );

    // --- Assert: Admin (persistent) survived — admin-gated call still works ---
    h.verification.pause_contract();
    assert!(h.verification.health().paused);
    h.verification.unpause_contract();
    assert!(!h.verification.health().paused);
}

/// Deliberately-broken upgrade — proves the harness is not a no-op.
///
/// After the upgrade the operator reaches for `set_progress_contract` to re-wire
/// the link, forgetting that verification's one-time `ProgressContractSet` guard
/// survived the WASM swap. That call returns `AlreadyConfigured`, which the
/// generated client surfaces as a panic. This is the exact regression the
/// `docs/DEPLOYMENT.md` note warns about; the harness catches it instead of
/// letting a mis-wired upgrade proceed to mainnet.
#[test]
#[should_panic]
fn test_verification_broken_upgrade_wrong_rewire_fn_is_caught() {
    let h = setup();
    let _ = seed(&h);

    rehearse_upgrade(&h);

    // Wrong re-wiring function post-upgrade — must not silently succeed.
    let new_progress_link = scoutchain_shared_types::testutils::peer_stub(&h.env, "progress");
    h.verification.set_progress_contract(&new_progress_link);
}

/// Assert that `upgrade()` emits a `contract_upgraded` event before swapping
/// the WASM, so the event is attributed to the old code version.
#[test]
fn test_verification_upgrade_emits_contract_upgraded_event() {
    use scoutchain_shared_types::testutils::has_event;

    let h = setup();
    let _ = seed(&h);

    let new_wasm_hash = h.env.deployer().upload_contract_wasm(Bytes::new(&h.env));
    h.verification.upgrade(&new_wasm_hash);

    let found = has_event(&h.env, "contract_upgraded");

    assert!(
        found,
        "expected a 'contract_upgraded' event to be emitted by upgrade()"
    );
}

// ---------------------------------------------------------------------------
// Migration replay (admin_seed_*) rehearsal
// ---------------------------------------------------------------------------

/// A fresh, empty verification deployment used as the migration target.
fn fresh_target() -> Harness {
    setup()
}

/// Open the one-time migration window on a target contract so the
/// `admin_seed_*` entrypoints are callable.
fn open_migration_window(h: &Harness) {
    h.verification.open_migration_window();
}

/// Seed a milestone on the target via the admin seed path.
fn seed_milestone(
    h: &Harness,
    validator: &Address,
    player: u64,
    milestone_id: u32,
    evidence: &str,
) {
    h.verification.admin_seed_milestone(
        validator,
        &player,
        &milestone_id,
        &String::from_str(&h.env, "scored"),
        &String::from_str(&h.env, evidence),
        &None,
    );
}

/// Full old-contract -> new-contract replay parity for milestones.
#[test]
fn test_verification_migration_replay_milestone_parity() {
    let old = setup();
    let s = seed(&old);

    let milestone_before = old.verification.get_milestone(&1u64, &1u32);
    let count_before = old.verification.get_milestone_count(&1u64);
    let total_before = old.verification.get_total_milestone_count();
    let validator_before = old.verification.get_validator(&s.validator);
    let active_before = old.verification.get_active_validator_count();

    // --- Replay into a fresh deployment ---
    let new = fresh_target();
    open_migration_window(&new);

    new.verification.register_validator(
        &s.validator,
        &String::from_str(&new.env, "UEFA-B-License"),
        &String::from_str(&new.env, "Default Academy"),
        &soroban_sdk::Vec::new(&new.env),
    );
    seed_milestone(&new, &s.validator, 1u64, 1u32, CID_1);
    seed_milestone(&new, &s.validator, 2u64, 1u32, CID_2);

    // --- Assert byte-identical query parity ---
    assert_eq!(new.verification.get_milestone(&1u64, &1u32), milestone_before);
    assert_eq!(new.verification.get_milestone_count(&1u64), count_before);
    assert_eq!(new.verification.get_milestone_count(&2u64), 1);
    assert_eq!(new.verification.get_total_milestone_count(), total_before);
    assert_eq!(new.verification.get_validator(&s.validator), validator_before);
    assert_eq!(
        new.verification.get_active_validator_count(),
        active_before
    );
}

/// Re-running the identical seed replay must be a no-op: no duplicated index
/// entries and no double-counted counters.
#[test]
fn test_verification_migration_replay_is_idempotent() {
    let new = fresh_target();
    open_migration_window(&new);

    let validator = Address::generate(&new.env);
    new.verification.register_validator(
        &validator,
        &String::from_str(&new.env, "UEFA-B-License"),
        &String::from_str(&new.env, "Default Academy"),
        &soroban_sdk::Vec::new(&new.env),
    );

    seed_milestone(&new, &validator, 1u64, 1u32, CID_1);
    let milestone_first = new.verification.get_milestone(&1u64, &1u32);
    let total_first = new.verification.get_total_milestone_count();
    let count_first = new.verification.get_milestone_count(&1u64);

    // Replay the exact same seed call again.
    seed_milestone(&new, &validator, 1u64, 1u32, CID_1);

    assert_eq!(new.verification.get_milestone(&1u64, &1u32), milestone_first);
    assert_eq!(new.verification.get_total_milestone_count(), total_first);
    assert_eq!(new.verification.get_milestone_count(&1u64), count_first);
}

/// `EvidenceUsed` uniqueness must be enforced during seeding: the same evidence
/// hash cannot be seeded twice under different player/milestone pairs.
#[test]
#[should_panic]
fn test_verification_migration_replay_rejects_duplicate_evidence() {
    let new = fresh_target();
    open_migration_window(&new);

    let validator = Address::generate(&new.env);
    new.verification.register_validator(
        &validator,
        &String::from_str(&new.env, "UEFA-B-License"),
        &String::from_str(&new.env, "Default Academy"),
        &soroban_sdk::Vec::new(&new.env),
    );

    seed_milestone(&new, &validator, 1u64, 1u32, CID_1);
    // Same evidence hash, different player — must be rejected.
    seed_milestone(&new, &validator, 2u64, 1u32, CID_1);
}

/// A conflicting replay (same player/milestone slot, different evidence hash)
/// must be rejected rather than silently overwriting the seeded record.
#[test]
#[should_panic]
fn test_verification_migration_replay_rejects_conflicting_record() {
    let new = fresh_target();
    open_migration_window(&new);

    let validator = Address::generate(&new.env);
    new.verification.register_validator(
        &validator,
        &String::from_str(&new.env, "UEFA-B-License"),
        &String::from_str(&new.env, "Default Academy"),
        &soroban_sdk::Vec::new(&new.env),
    );

    seed_milestone(&new, &validator, 1u64, 1u32, CID_1);
    seed_milestone(&new, &validator, 1u64, 1u32, CID_2);
}

/// Dispute replay parity: an in-flight dispute seeded on the target must match
/// the old contract's dispute state.
#[test]
fn test_verification_migration_replay_dispute_parity() {
    let old = setup();
    let s = seed(&old);

    old.verification.open_dispute(
        &1u64,
        &1u32,
        &s.validator,
        &String::from_str(&old.env, "evidence disputed"),
    );
    let dispute_before = old.verification.get_dispute(&1u64, &1u32);

    let new = fresh_target();
    open_migration_window(&new);

    new.verification.register_validator(
        &s.validator,
        &String::from_str(&new.env, "UEFA-B-License"),
        &String::from_str(&new.env, "Default Academy"),
        &soroban_sdk::Vec::new(&new.env),
    );
    seed_milestone(&new, &s.validator, 1u64, 1u32, CID_1);
    new.verification.admin_seed_dispute(
        &1u64,
        &1u32,
        &s.validator,
        &String::from_str(&new.env, "evidence disputed"),
    );

    assert_eq!(new.verification.get_dispute(&1u64, &1u32), dispute_before);
}

/// Anti-abuse: seed entrypoints must be rejected outside an open migration
/// window, so an admin key cannot fabricate milestones post-launch.
#[test]
#[should_panic]
fn test_verification_seed_rejected_outside_migration_window() {
    let h = fresh_target();

    let validator = Address::generate(&h.env);
    h.verification.register_validator(
        &validator,
        &String::from_str(&h.env, "UEFA-B-License"),
        &String::from_str(&h.env, "Default Academy"),
        &soroban_sdk::Vec::new(&h.env),
    );

    // Migration window was never opened — must panic.
    seed_milestone(&h, &validator, 1u64, 1u32, CID_1);
}

/// Anti-abuse: once the migration window is closed, seeding must be rejected
/// again.
#[test]
#[should_panic]
fn test_verification_seed_rejected_after_migration_window_closed() {
    let h = fresh_target();
    open_migration_window(&h);
    h.verification.close_migration_window();

    let validator = Address::generate(&h.env);
    h.verification.register_validator(
        &validator,
        &String::from_str(&h.env, "UEFA-B-License"),
        &String::from_str(&h.env, "Default Academy"),
        &soroban_sdk::Vec::new(&h.env),
    );

    seed_milestone(&h, &validator, 1u64, 1u32, CID_1);
}
