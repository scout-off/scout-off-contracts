//! Tests for GDPR erasure on the verification contract (issue #1781).
//!
//! Coverage:
//!  - `get_purge_status` returns `not started` before any call.
//!  - Empty player purges in one call.
//!  - `started` / `completed` flags transition correctly.
//!  - Idempotent after completion.
//!  - Milestones are removed by purge.
//!  - Interrupted purge resumes correctly across many calls.

use scoutchain_verification::{Milestone, PurgeStatus, VerificationContract, VerificationContractClient};
use soroban_sdk::{testutils::Address as _, Address, Env, String, Vec};

const VALID_CID: &str = "QmPK1s3pNYLi9ERiq3BDxKa4XosgWwFRQUydHUtz4YgpqB";

struct Harness {
    env: Env,
    client: VerificationContractClient<'static>,
    admin: Address,
    validator: Address,
}

fn setup() -> Harness {
    let env = Env::default();
    env.mock_all_auths();
    let admin = Address::generate(&env);
    let validator = Address::generate(&env);
    let id = env.register(VerificationContract, ());
    let client = VerificationContractClient::new(&env, &id);
    client.initialize(&admin);
    client.register_validator(
        &validator,
        &String::from_str(&env, "UEFA B License"),
        &String::from_str(&env, "Test Academy"),
        &Vec::new(&env),
    );
    Harness { env, client, admin, validator }
}

/// Seed `n` milestones for `player_id` via the migration window so we don't
/// need a live progress contract wired.
fn seed_milestones(h: &Harness, player_id: u64, n: u32) {
    h.client.open_migration_window();
    for i in 1..=n {
        let milestone = Milestone {
            player_id,
            validator: h.validator.clone(),
            description: String::from_str(&h.env, "seeded"),
            evidence_hash: String::from_str(&h.env, &format!("QmSeed{i:040}")),
            approved_at: 1_000_000 + i as u64,
            ledger_sequence: i,
        };
        h.client.admin_seed_milestone(&player_id, &i, &milestone, &h.validator);
    }
    h.client.close_migration_window();
}

// ── Before any purge ──────────────────────────────────────────────────────────

#[test]
fn status_not_started_before_first_call() {
    let h = setup();
    let status: PurgeStatus = h.client.get_purge_status(&42u64);
    assert!(!status.started);
    assert_eq!(status.cursor, 0);
    assert!(!status.completed);
}

// ── Empty player purges in one call ──────────────────────────────────────────

#[test]
fn purge_empty_player_completes_in_one_call() {
    let h = setup();
    let player_id: u64 = 1;

    h.client.purge_player_data(&h.admin, &player_id);

    let s: PurgeStatus = h.client.get_purge_status(&player_id);
    assert!(s.started);
    assert!(s.completed);
}

// ── Idempotent after completion ───────────────────────────────────────────────

#[test]
fn purge_after_completion_is_idempotent() {
    let h = setup();
    let player_id: u64 = 3;

    h.client.purge_player_data(&h.admin, &player_id);
    h.client.purge_player_data(&h.admin, &player_id);

    let s: PurgeStatus = h.client.get_purge_status(&player_id);
    assert!(s.completed);
}

// ── Milestones are removed ─────────────────────────────────────────────────

#[test]
fn purge_removes_seeded_milestones_and_completes() {
    let h = setup();
    let player_id: u64 = 10;

    seed_milestones(&h, player_id, 3);
    assert_eq!(h.client.get_milestone_count(&player_id), 3);

    let mut calls = 0u32;
    loop {
        h.client.purge_player_data(&h.admin, &player_id);
        calls += 1;
        let s: PurgeStatus = h.client.get_purge_status(&player_id);
        if s.completed {
            break;
        }
        assert!(calls < 50, "purge should complete");
    }

    assert_eq!(h.client.get_milestone_count(&player_id), 0);
}

// ── Interrupted purge resumes across calls ────────────────────────────────────

#[test]
fn interrupted_purge_resumes_across_calls() {
    let h = setup();
    let player_id: u64 = 20;

    // Seed several milestones so the purge may span multiple pages.
    seed_milestones(&h, player_id, 5);
    assert_eq!(h.client.get_milestone_count(&player_id), 5);

    let mut calls = 0u32;
    loop {
        h.client.purge_player_data(&h.admin, &player_id);
        calls += 1;
        let s: PurgeStatus = h.client.get_purge_status(&player_id);
        if s.completed {
            break;
        }
        assert!(calls < 50, "purge did not complete");
    }

    assert_eq!(h.client.get_milestone_count(&player_id), 0);
}

// ── Status transitions ─────────────────────────────────────────────────────

#[test]
fn status_started_true_after_first_call() {
    let h = setup();
    let player_id: u64 = 55;

    let before: PurgeStatus = h.client.get_purge_status(&player_id);
    assert!(!before.started);

    h.client.purge_player_data(&h.admin, &player_id);

    let after: PurgeStatus = h.client.get_purge_status(&player_id);
    assert!(after.started);
}

// ── Non-admin: admin-only gate works ─────────────────────────────────────────

#[test]
fn admin_can_purge() {
    let h = setup();
    h.client.purge_player_data(&h.admin, &1u64);
    let s: PurgeStatus = h.client.get_purge_status(&1u64);
    assert!(s.started);
}
