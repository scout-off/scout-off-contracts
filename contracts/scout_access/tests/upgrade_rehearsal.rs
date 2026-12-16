//! Contract-upgrade rehearsal harness — `scout_access` contract.
//!
//! See `contracts/registration/tests/upgrade_rehearsal.rs` for the full write-up
//! of what this family of harnesses is, why it exists (turning the prose
//! "What survives an upgrade" table in `docs/DEPLOYMENT.md` into automated
//! assertions), and the WASM-swap mechanism and its limitation (a genuinely
//! different v2 artifact cannot be built in this toolchain-less sandbox, so the
//! real `upgrade()` code path is driven with an empty-bytes WASM blob).
//!
//! Run: `cargo test -p scoutchain-scout-access --test upgrade_rehearsal`.
//!
//! `scout_access` is the richest row-set in the DEPLOYMENT.md table:
//!   * Persistent: subscription records, contact records and scout indexes.
//!   * Instance:   Initialized / Paused flags, fee config, XLM token address,
//!     accumulated fees, and the progress-contract link.
//!
//! The fee config and XLM token address are checked both directly
//! (`get_fee_config`, `get_accumulated_fees`) and behaviourally — a fresh
//! subscription after the upgrade only succeeds if the surviving instance-stored
//! XLM token address and fee config are still usable.

mod common;

use scoutchain_scout_access::{
    AutoRenew, ContactRecord, FeeConfig, ScoutAccessContract, ScoutAccessContractClient,
    SubscriptionTier, TrialOffer,
};
use soroban_sdk::{
    testutils::{Address as _, Ledger},
    token::StellarAssetClient,
    Address, Bytes, Env,
};

fn default_fees() -> FeeConfig {
    // NOTE: the current `FeeConfig` on this branch has eight fields (the two
    // `trial_offer_*` fields were added to the struct); a struct literal must
    // set them all, so this harness constructs the full record even though the
    // repo's older `default_fees()` test helpers only set six.
    FeeConfig {
        contact_fee_stroops: 100_000,
        basic_sub_stroops: 1_000_000,
        pro_sub_stroops: 3_000_000,
        elite_sub_stroops: 7_000_000,
        sub_duration_secs: 30 * 24 * 60 * 60,
        pro_contact_limit: 10,
        trial_offer_escrow_stroops: 1_000_000,
        trial_offer_expiry_secs: 7 * 24 * 60 * 60,
    }
}

// ---------------------------------------------------------------------------
// Harness
// ---------------------------------------------------------------------------

struct Harness {
    env: Env,
    xlm: Address,
    scout_access: ScoutAccessContractClient<'static>,
}

struct Seeded {
    scout: Address,
    player_id: u64,
}

fn rehearse_upgrade(h: &Harness) {
    let new_wasm_hash = h.env.deployer().upload_contract_wasm(Bytes::new(&h.env));
    h.scout_access.upgrade(&new_wasm_hash);
}

fn fund(h: &Harness, who: &Address, amount: i128) {
    StellarAssetClient::new(&h.env, &h.xlm).mint(who, &amount);
}

fn setup() -> Harness {
    let env = Env::default();
    env.mock_all_auths();
    env.ledger().with_mut(|l| l.timestamp = 1_000_000);

    let admin = Address::generate(&env);
    let xlm = env
        .register_stellar_asset_contract_v2(admin.clone())
        .address();

    let id = env.register(
        ScoutAccessContract,
        (admin.clone(), xlm.clone(), default_fees()),
    );
    let scout_access = ScoutAccessContractClient::new(&env, &id);
    common::wire_registration(&env, Some(&scout_access), None);

    Harness {
        env,
        xlm,
        scout_access,
    }
}

/// Seed an Elite subscription, one contact record, and the progress-contract
/// link.
fn seed(h: &Harness) -> Seeded {
    let scout = Address::generate(&h.env);
    let player_id: u64 = 1;

    fund(h, &scout, 50_000_000);
    h.scout_access.subscribe(&scout, &SubscriptionTier::Elite);
    h.scout_access.pay_to_contact(&scout, &player_id);

    let progress_link = scoutchain_shared_types::testutils::peer_stub(&h.env, "progress");
    h.scout_access.set_progress_contract(&progress_link);

    Seeded { scout, player_id }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

/// Full rehearsal for `scout_access`.
#[test]
fn test_scout_access_upgrade_preserves_state() {
    let h = setup();
    let s = seed(&h);

    // --- Snapshot (pre-upgrade) ---
    let sub_before = h.scout_access.get_subscription(&s.scout);
    let contacted = h.scout_access.has_contacted(&s.scout, &s.player_id);
    let fees_before = h.scout_access.get_fee_config();
    let accumulated = h.scout_access.get_accumulated_fees(); // instance counter
    let health = h.scout_access.health();

    assert_eq!(sub_before.tier, SubscriptionTier::Elite);
    assert!(contacted);
    assert_eq!(accumulated, 7_000_000 + 100_000); // elite sub + contact fee
    assert!(health.initialized && !health.paused);

    // --- Upgrade ---
    rehearse_upgrade(&h);

    // Re-wire the progress-contract link (plain overwrite for scout_access).
    let new_progress_link = scoutchain_shared_types::testutils::peer_stub(&h.env, "progress");
    h.scout_access.set_progress_contract(&new_progress_link);

    // --- Assert: persistent storage survived (subscription + contact records) ---
    let sub_after = h.scout_access.get_subscription(&s.scout);
    assert_eq!(sub_after.scout, sub_before.scout);
    assert_eq!(sub_after.tier, SubscriptionTier::Elite);
    assert_eq!(sub_after.expires_at, sub_before.expires_at);
    assert_eq!(sub_after.subscribed_at, sub_before.subscribed_at);
    assert!(h.scout_access.has_contacted(&s.scout, &s.player_id));

    // --- Assert: instance state survived (fee config, XLM token, counters, flags) ---
    let fees_after = h.scout_access.get_fee_config();
    assert_eq!(
        fees_after.contact_fee_stroops,
        fees_before.contact_fee_stroops
    );
    assert_eq!(fees_after.elite_sub_stroops, fees_before.elite_sub_stroops);
    assert_eq!(fees_after.sub_duration_secs, fees_before.sub_duration_secs);
    assert_eq!(fees_after.pro_contact_limit, fees_before.pro_contact_limit);
    assert_eq!(h.scout_access.get_accumulated_fees(), accumulated);
    assert_eq!(h.scout_access.health(), health);

    // --- Assert: XLM token + fee config are still usable behaviourally ---
    // A brand-new Basic subscription only works if the instance-stored XLM token
    // address and fee config both survived the swap.
    let scout2 = Address::generate(&h.env);
    fund(&h, &scout2, 50_000_000);
    h.scout_access.subscribe(&scout2, &SubscriptionTier::Basic);
    assert_eq!(
        h.scout_access.get_subscription(&scout2).tier,
        SubscriptionTier::Basic
    );

    // --- Assert: Admin (persistent) survived — admin-gated call still works ---
    h.scout_access.pause_contract();
    assert!(h.scout_access.health().paused);
    h.scout_access.unpause_contract();
    assert!(!h.scout_access.health().paused);
}

/// Deliberately-broken upgrade — proves the harness is not a no-op.
///
/// The operator forgets to re-verify the instance `Paused` flag after the
/// upgrade and the contract is left paused. The harness's post-upgrade
/// functional check — a state-changing `subscribe` call — then panics with
/// `ContractPaused`, catching the skipped re-verification step.
#[test]
#[should_panic]
fn test_scout_access_broken_upgrade_left_paused_is_caught() {
    let h = setup();
    let _ = seed(&h);

    rehearse_upgrade(&h);

    // Simulate a botched re-verification: the contract is (still) paused.
    h.scout_access.pause_contract();

    // Post-upgrade functional check — must not silently succeed while paused.
    let scout2 = Address::generate(&h.env);
    fund(&h, &scout2, 50_000_000);
    h.scout_access.subscribe(&scout2, &SubscriptionTier::Basic);
}

/// Assert that `upgrade()` emits a `contract_upgraded` event before swapping
/// the WASM, so the event is attributed to the old code version.
#[test]
fn test_scout_access_upgrade_emits_contract_upgraded_event() {
    use scoutchain_shared_types::testutils::has_event;

    let h = setup();
    let _ = seed(&h);

    let new_wasm_hash = h.env.deployer().upload_contract_wasm(Bytes::new(&h.env));
    h.scout_access.upgrade(&new_wasm_hash);

    let found = has_event(&h.env, "contract_upgraded");

    assert!(
        found,
        "expected a 'contract_upgraded' event to be emitted by upgrade()"
    );
}

// ---------------------------------------------------------------------------
// Migration replay (admin_seed_*) harness
// ---------------------------------------------------------------------------

/// A fresh, empty `scout_access` deployment plus an "old" deployment holding
/// representative state, used to rehearse a full state replay.
struct ReplayHarness {
    env: Env,
    xlm: Address,
    old: ScoutAccessContractClient<'static>,
    new: ScoutAccessContractClient<'static>,
}

fn setup_replay() -> ReplayHarness {
    let env = Env::default();
    env.mock_all_auths();
    env.ledger().with_mut(|l| l.timestamp = 1_000_000);

    let admin = Address::generate(&env);
    let xlm = env
        .register_stellar_asset_contract_v2(admin.clone())
        .address();

    let old_id = env.register(
        ScoutAccessContract,
        (admin.clone(), xlm.clone(), default_fees()),
    );
    let new_id = env.register(
        ScoutAccessContract,
        (admin.clone(), xlm.clone(), default_fees()),
    );

    let old = ScoutAccessContractClient::new(&env, &old_id);
    let new = ScoutAccessContractClient::new(&env, &new_id);

    ReplayHarness {
        env,
        xlm,
        old,
        new,
    }
}

fn fund_replay(h: &ReplayHarness, who: &Address, amount: i128) {
    StellarAssetClient::new(&h.env, &h.xlm).mint(who, &amount);
}

/// Representative pre-migration state: two subscriptions, a contact record,
/// a live trial offer (with escrow) and an auto-renew flag.
struct ReplayState {
    scout_a: Address,
    scout_b: Address,
    player_id: u64,
    trial_offer_id: u64,
}

fn seed_old_state(h: &ReplayHarness) -> ReplayState {
    let scout_a = Address::generate(&h.env);
    let scout_b = Address::generate(&h.env);
    let player_id: u64 = 1;

    fund_replay(h, &scout_a, 50_000_000);
    fund_replay(h, &scout_b, 50_000_000);

    h.old.subscribe(&scout_a, &SubscriptionTier::Elite);
    h.old.subscribe(&scout_b, &SubscriptionTier::Basic);
    h.old.pay_to_contact(&scout_a, &player_id);
    h.old.set_auto_renew(&scout_a, &true);

    let trial_offer_id = h.old.log_trial_offer(
        &scout_a,
        &player_id,
        &1_000_000,
        &(h.env.ledger().timestamp() + 7 * 24 * 60 * 60),
    );

    ReplayState {
        scout_a,
        scout_b,
        player_id,
        trial_offer_id,
    }
}

/// Replay every category from `old` into `new` via the admin-seed entrypoints.
fn replay_into_new(h: &ReplayHarness, s: &ReplayState) {
    h.new.open_migration_window();

    let sub_a = h.old.get_subscription(&s.scout_a);
    h.new.admin_seed_subscription(&sub_a);

    let sub_b = h.old.get_subscription(&s.scout_b);
    h.new.admin_seed_subscription(&sub_b);

    let contact = h.old.get_contact_record(&s.scout_a, &s.player_id);
    h.new.admin_seed_contact(&contact);

    let offer = h.old.get_trial_offer(&s.trial_offer_id);
    h.new.admin_seed_trial_offer(&offer);

    let auto_renew = h.old.get_auto_renew(&s.scout_a);
    h.new.admin_seed_auto_renew(&s.scout_a, &auto_renew);

    h.new.close_migration_window();
}

/// Full replay parity: every seeded category on the new contract must be
/// byte-identical to the old contract, including derived indexes.
#[test]
fn test_scout_access_migration_replay_full_parity() {
    let h = setup_replay();
    let s = seed_old_state(&h);

    replay_into_new(&h, &s);

    // --- Subscriptions ---
    let old_sub_a = h.old.get_subscription(&s.scout_a);
    let new_sub_a = h.new.get_subscription(&s.scout_a);
    assert_eq!(new_sub_a, old_sub_a);
    assert_eq!(
        h.new.get_subscription(&s.scout_b),
        h.old.get_subscription(&s.scout_b)
    );

    // --- Contact record + both derived indexes ---
    let old_contact = h.old.get_contact_record(&s.scout_a, &s.player_id);
    let new_contact = h.new.get_contact_record(&s.scout_a, &s.player_id);
    assert_eq!(new_contact, old_contact);
    assert_eq!(
        h.new.has_contacted(&s.scout_a, &s.player_id),
        h.old.has_contacted(&s.scout_a, &s.player_id)
    );
    assert_eq!(
        h.new.get_scout_contacts(&s.scout_a),
        h.old.get_scout_contacts(&s.scout_a)
    );
    assert_eq!(
        h.new.get_player_contacts(&s.player_id),
        h.old.get_player_contacts(&s.player_id)
    );

    // --- Trial offer + scout index + escrow ---
    let old_offer = h.old.get_trial_offer(&s.trial_offer_id);
    let new_offer = h.new.get_trial_offer(&s.trial_offer_id);
    assert_eq!(new_offer, old_offer);
    assert_eq!(
        h.new.get_scout_trial_offers(&s.scout_a),
        h.old.get_scout_trial_offers(&s.scout_a)
    );
    assert_eq!(
        h.new.get_trial_escrow(&s.trial_offer_id),
        h.old.get_trial_escrow(&s.trial_offer_id)
    );

    // --- Auto-renew flag ---
    assert_eq!(
        h.new.get_auto_renew(&s.scout_a),
        h.old.get_auto_renew(&s.scout_a)
    );
}

/// Re-running the whole replay twice must be a no-op with respect to indexes
/// and counters (no duplicated index entries, no double-counted fees).
#[test]
fn test_scout_access_migration_replay_is_idempotent() {
    let h = setup_replay();
    let s = seed_old_state(&h);

    replay_into_new(&h, &s);

    let contacts_after_first = h.new.get_scout_contacts(&s.scout_a);
    let player_contacts_after_first = h.new.get_player_contacts(&s.player_id);
    let offers_after_first = h.new.get_scout_trial_offers(&s.scout_a);
    let fees_after_first = h.new.get_accumulated_fees();

    // Re-run the identical seed calls.
    replay_into_new(&h, &s);

    assert_eq!(h.new.get_scout_contacts(&s.scout_a), contacts_after_first);
    assert_eq!(
        h.new.get_player_contacts(&s.player_id),
        player_contacts_after_first
    );
    assert_eq!(
        h.new.get_scout_trial_offers(&s.scout_a),
        offers_after_first
    );
    assert_eq!(h.new.get_accumulated_fees(), fees_after_first);
}

/// Seeding a conflicting record for an already-seeded key must be rejected
/// rather than silently overwriting the replayed state.
#[test]
#[should_panic]
fn test_scout_access_migration_replay_rejects_conflict() {
    let h = setup_replay();
    let s = seed_old_state(&h);

    replay_into_new(&h, &s);

    // Attempt to seed a *different* subscription for the same scout.
    let mut conflicting = h.new.get_subscription(&s.scout_a);
    conflicting.tier = SubscriptionTier::Basic;
    h.new.open_migration_window();
    h.new.admin_seed_subscription(&conflicting);
}

/// Anti-abuse: seed entrypoints must be rejected once the migration window is
/// closed, so an admin cannot fabricate subscriptions/contacts/offers
/// post-launch.
#[test]
#[should_panic]
fn test_scout_access_seed_rejected_outside_migration_window() {
    let h = setup_replay();
    let s = seed_old_state(&h);

    replay_into_new(&h, &s);

    // Window is closed by `replay_into_new`; a further seed must fail.
    let contact: ContactRecord = h.old.get_contact_record(&s.scout_a, &s.player_id);
    h.new.admin_seed_contact(&contact);
}

/// Anti-abuse: seeding before the migration window is opened must also fail.
#[test]
#[should_panic]
fn test_scout_access_seed_rejected_before_window_opened() {
    let h = setup_replay();
    let s = seed_old_state(&h);

    let sub = h.old.get_subscription(&s.scout_a);
    h.new.admin_seed_subscription(&sub);
}

/// Anti-abuse: trial-offer seeding must be rejected outside the window too.
#[test]
#[should_panic]
fn test_scout_access_trial_offer_seed_rejected_outside_window() {
    let h = setup_replay();
    let s = seed_old_state(&h);

    replay_into_new(&h, &s);

    let offer: TrialOffer = h.old.get_trial_offer(&s.trial_offer_id);
    h.new.admin_seed_trial_offer(&offer);
}

/// Anti-abuse: auto-renew seeding must be rejected outside the window.
#[test]
#[should_panic]
fn test_scout_access_auto_renew_seed_rejected_outside_window() {
    let h = setup_replay();
    let s = seed_old_state(&h);

    replay_into_new(&h, &s);

    let flag: AutoRenew = h.old.get_auto_renew(&s.scout_a);
    h.new.admin_seed_auto_renew(&s.scout_a, &flag);
}
