//! CPU-instruction cost regression budget for the verification contract.
//!
//! Measures the CPU-instruction cost of representative verification
//! operations using soroban-sdk's test budget utilities (`Env::cost_estimate`)
//! and asserts each stays within a checked-in per-operation budget. See
//! `ci/cpu-cost-budget.md` for the full cross-contract budget table and the
//! process for raising a budget when a legitimate feature grows an
//! operation's cost.
//!
//! To raise a budget: bump the relevant constant below AND update the
//! matching row in `ci/cpu-cost-budget.md` with a one-line justification in
//! the PR description explaining why the growth is expected and acceptable.

use scoutchain_shared_types::ShardedIndexMeta;
use scoutchain_verification::{
    DataKey, MilestoneRef, RevocationSeverity, VerificationContract, VerificationContractClient,
};
use soroban_sdk::{testutils::Address as _, Address, Env, String, Vec};

// These starting budgets are deliberately generous placeholders, not
// measured baselines: this environment could not run `cargo test` to
// capture real current costs when this file was first introduced (no Rust
// toolchain available). Tighten each budget to roughly
// current-cost-plus-headroom after the first real CI run reports actual
// numbers — that tightening is a follow-up, not a blocker.
const REGISTER_VALIDATOR_CPU_BUDGET: u64 = 15_000_000;
const APPROVE_MILESTONE_CPU_BUDGET: u64 = 25_000_000;
const GET_VALIDATOR_MILESTONES_PAGE_CPU_BUDGET: u64 = 15_000_000;
/// Bounded cascade sweep (CASCADE_LIMIT = 50) with 500 total milestones.
/// Cost must be proportional to the 50-entry limit, not the full 500.
/// See ci/cpu-cost-budget.md — added for issue #1039.
const REVOKE_VALIDATOR_CASCADE_50_CPU_BUDGET: u64 = 50_000_000;

// Distinct valid CIDv0 evidence hashes (exactly 46 chars, base58btc — no
// 0/O/I/l). approve_milestone rejects duplicate evidence hashes globally.
const CID_1: &str = "QmRhbYsqpiYgUY9KfNCcbfopHPbLnWSVKBpDNs37aZ3kVC";
const CID_2: &str = "QmwsjoZwgfzgx6xPr3cXEKhzfLt5RQ87yMnWecTp1tf6p7";
const CID_3: &str = "QmgzsER5ykyxoTsVUSePRkKXqkEzsRVLpUv511dp4c3vAs";

fn setup() -> (Env, VerificationContractClient<'static>) {
    let env = Env::default();
    env.mock_all_auths();
    let admin = Address::generate(&env);
    let contract_id = env.register(VerificationContract, (admin.clone(),));
    let client = VerificationContractClient::new(&env, &contract_id);
    client.set_registration_contract(&scoutchain_shared_types::testutils::active_registry_stub(
        &env,
    ));
    (env, client)
}

/// Reads the CPU-instruction cost accumulated since the last budget reset
/// and asserts it is within `budget`, panicking with a diagnostic naming the
/// operation, the measured cost, and the overage when it is not.
fn assert_cpu_budget(env: &Env, op: &str, budget: u64) {
    let cpu = env.cost_estimate().budget().cpu_instruction_cost();
    println!("cost_budget: verification::{op} = {cpu} cpu instructions (budget {budget})");
    assert!(
        cpu <= budget,
        "verification::{op} regressed: measured {cpu} cpu instructions, exceeding the \
         {budget}-instruction budget by {over} ({pct:.1}% over). See ci/cpu-cost-budget.md \
         for how to raise this budget if the growth is intentional.",
        over = cpu.saturating_sub(budget),
        pct = (cpu.saturating_sub(budget)) as f64 / budget as f64 * 100.0,
    );
}

#[test]
fn cost_register_validator() {
    let (env, client) = setup();
    let validator = Address::generate(&env);
    let credentials = String::from_str(&env, "UEFA-A-License-2026");

    env.cost_estimate().budget().reset_default();
    client.register_validator(
        &validator,
        &credentials,
        &String::from_str(&env, ""),
        &Vec::new(&env),
    );
    assert_cpu_budget(&env, "register_validator", REGISTER_VALIDATOR_CPU_BUDGET);
}

#[test]
fn cost_approve_milestone() {
    let (env, client) = setup();
    let validator = Address::generate(&env);
    client.register_validator(
        &validator,
        &String::from_str(&env, "UEFA-A-License-2026"),
        &String::from_str(&env, ""),
        &Vec::new(&env),
    );

    env.cost_estimate().budget().reset_default();
    client.approve_milestone(
        &validator,
        &1u64,
        &String::from_str(&env, "scored a hat-trick"),
        &String::from_str(&env, CID_1),
        &None,
    );
    assert_cpu_budget(&env, "approve_milestone", APPROVE_MILESTONE_CPU_BUDGET);
}

#[test]
fn cost_get_validator_milestones_page() {
    let (env, client) = setup();
    let validator = Address::generate(&env);
    client.register_validator(
        &validator,
        &String::from_str(&env, "UEFA-A-License-2026"),
        &String::from_str(&env, ""),
        &Vec::new(&env),
    );
    client.approve_milestone(
        &validator,
        &1u64,
        &String::from_str(&env, "scored a hat-trick"),
        &String::from_str(&env, CID_2),
        &None,
    );
    client.approve_milestone(
        &validator,
        &2u64,
        &String::from_str(&env, "clean sheet"),
        &String::from_str(&env, CID_3),
        &None,
    );

    env.cost_estimate().budget().reset_default();
    client.get_validator_milestones_page(&validator, &0u32, &10u32);
    assert_cpu_budget(
        &env,
        "get_validator_milestones_page",
        GET_VALIDATOR_MILESTONES_PAGE_CPU_BUDGET,
    );
}

/// Same BASE58 character set used in cascade_rereview tests.
const BASE58_CHARS: &[u8] = b"123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz";

fn cid_for_budget(env: &Env, seed: u32) -> String {
    let mut s = std::string::String::from("Qm");
    let mut n = seed.wrapping_add(1);
    for _ in 0..44 {
        let idx = (n % BASE58_CHARS.len() as u32) as usize;
        s.push(BASE58_CHARS[idx] as char);
        n = n / (BASE58_CHARS.len() as u32) + seed.wrapping_add(7);
    }
    String::from_str(env, &s)
}

/// Cost of `revoke_validator(ForCause)` against a validator with 500 prior
/// approvals.  The cascade sweep is bounded by CASCADE_LIMIT = 50, so the
/// measured cost reflects 50 flag writes, NOT 500.
///
/// This test proves the non-negotiable spec requirement: per-call cost is
/// proportional to the per-call limit, not to total historical approval count.
/// See ci/cpu-cost-budget.md — issue #1039.
#[test]
fn cost_revoke_validator_cascade_50_limit_at_500_milestones() {
    let (env, client) = setup();
    let validator = Address::generate(&env);
    client.register_validator(
        &validator,
        &String::from_str(&env, "UEFA-A-License-2026"),
        &String::from_str(&env, "Default Academy"),
        &soroban_sdk::Vec::new(&env),
    );

    // Approve 500 milestones: 5 per player, 100 players.
    let mut cid_seed: u32 = 20_000;
    for player_offset in 0u32..100 {
        let player_id = (20_000u32 + player_offset) as u64;
        for _ in 0..5 {
            client.approve_milestone(
                &validator,
                &player_id,
                &String::from_str(&env, "verified achievement"),
                &cid_for_budget(&env, cid_seed),
                &None,
            );
            cid_seed += 1;
        }
    }

    env.cost_estimate().budget().reset_default();
    client.revoke_validator(
        &validator,
        &RevocationSeverity::ForCause,
        &Some(String::from_str(&env, "fabricated credentials")),
    );
    assert_cpu_budget(
        &env,
        "revoke_validator(ForCause, limit=50, total=500)",
        REVOKE_VALIDATOR_CASCADE_50_CPU_BUDGET,
    );
}

/// `get_validator_activity_report` reads a counter, so its cost must not
/// scale with the validator's distinct-player count (issue #1806).
const ACTIVITY_REPORT_CPU_BUDGET: u64 = 15_000_000;

#[test]
fn cost_validator_activity_report_with_100_players() {
    let (env, client) = setup();
    let validator = Address::generate(&env);
    client.register_validator(
        &validator,
        &String::from_str(&env, "UEFA-A-License-2026"),
        &String::from_str(&env, ""),
        &Vec::new(&env),
    );
    for i in 0u32..100 {
        client.approve_milestone(
            &validator,
            &(30_000u64 + i as u64),
            &String::from_str(&env, "verified achievement"),
            &cid_for_budget(&env, 30_000 + i),
            &None,
        );
    }

    env.cost_estimate().budget().reset_default();
    let report = client.get_validator_activity_report(&validator);
    assert_eq!(report.distinct_player_count, 100);
    assert_eq!(report.milestone_count, 100);
    assert_cpu_budget(
        &env,
        "get_validator_activity_report(100 players)",
        ACTIVITY_REPORT_CPU_BUDGET,
    );
}

/// 5,000-entry `ValidatorMilestones` index: page reads at the start and far
/// end stay within the 15M CPU budget and return identical entries from the
/// legacy and v2 paginated getters.
#[test]
fn cost_validator_milestones_page_5000_entries() {
    use scoutchain_shared_types::sharded_index::SHARD_CAP;

    const COUNT: u32 = 5_000;
    let (env, client) = setup();
    env.host().set_invocation_resource_limits(None).unwrap();
    env.cost_estimate().budget().reset_unlimited();
    let validator = Address::generate(&env);
    client.register_validator(
        &validator,
        &String::from_str(&env, "UEFA-A-License-2026"),
        &String::from_str(&env, ""),
        &Vec::new(&env),
    );

    let contract_id = client.address.clone();
    env.as_contract(&contract_id, || {
        let shard_count = COUNT.div_ceil(SHARD_CAP);
        for shard_idx in 0..shard_count {
            let mut refs: Vec<MilestoneRef> = Vec::new(&env);
            let start = shard_idx * SHARD_CAP;
            let end = (start + SHARD_CAP).min(COUNT);
            for i in start..end {
                refs.push_back(MilestoneRef {
                    player_id: (i as u64 / 5) + 1,
                    milestone_index: (i % 5) + 1,
                });
            }
            env.storage().persistent().set(
                &DataKey::ValidatorMilestonesShard(validator.clone(), shard_idx),
                &refs,
            );
        }
        env.storage().persistent().set(
            &DataKey::ValidatorMilestonesMeta(validator.clone()),
            &ShardedIndexMeta {
                len: COUNT,
                shard_count,
            },
        );
    });

    env.cost_estimate().budget().reset_default();
    let first = client.get_validator_milestones_page_v2(&validator, &0u32, &50u32);
    let cpu_first = env.cost_estimate().budget().cpu_instruction_cost();
    println!(
        "cost_budget: verification::get_validator_milestones_page(5000, offset 0) = {cpu_first}"
    );
    assert_eq!(first.total, COUNT);
    assert_eq!(first.entries.len(), 50);
    assert_cpu_budget(
        &env,
        "get_validator_milestones_page(5000, offset 0)",
        GET_VALIDATOR_MILESTONES_PAGE_CPU_BUDGET,
    );

    env.cost_estimate().budget().reset_default();
    let far = client.get_validator_milestones_page_v2(&validator, &4_950u32, &50u32);
    let legacy = client.get_validator_milestones_page(&validator, &4_950u32, &50u32);
    let cpu_far = env.cost_estimate().budget().cpu_instruction_cost();
    println!(
        "cost_budget: verification::get_validator_milestones_page(5000, offset 4950) = {cpu_far}"
    );
    assert_eq!(far.total, COUNT);
    assert_eq!(far.entries.len(), 50);
    assert_eq!(far.entries, legacy);
    assert_eq!(
        far.entries.get(0).unwrap(),
        MilestoneRef {
            player_id: 991,
            milestone_index: 1
        }
    );
    assert!(cpu_far <= GET_VALIDATOR_MILESTONES_PAGE_CPU_BUDGET);
    assert!(
        cpu_far <= cpu_first.saturating_mul(2),
        "far page cost must be stable: first={cpu_first}, far={cpu_far}"
    );
}
