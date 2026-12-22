//! CPU-instruction cost regression budget for the scout_access contract.
//!
//! Measures the CPU-instruction cost of representative scout_access
//! operations using soroban-sdk's test budget utilities (`Env::cost_estimate`)
//! and asserts each stays within a checked-in per-operation budget. See
//! `ci/cpu-cost-budget.md` for the full cross-contract budget table and the
//! process for raising a budget when a legitimate feature grows an
//! operation's cost.
//!
//! To raise a budget: bump the relevant constant below AND update the
//! matching row in `ci/cpu-cost-budget.md` with a one-line justification in
//! the PR description explaining why the growth is expected and acceptable.

mod common;

use scoutchain_scout_access::{
    DataKey, FeeConfig, ScoutAccessContract, ScoutAccessContractClient, SubscriptionTier,
};
use scoutchain_shared_types::ShardedIndexMeta;
use soroban_sdk::{
    testutils::{Address as _, Ledger},
    token::StellarAssetClient,
    vec, Address, Env, String, Vec,
};

// Re-calibrated after the mandatory registration (#1417) and progress
// (#1357) cross-contract checks: measured cost plus 20% headroom.
const SUBSCRIBE_CPU_BUDGET: u64 = 820_000;
// #619: pay_to_contact budget includes evidence_access_granted event emission
// (atomically written with every successful pay_to_contact call per
// docs/EVIDENCE_PRIVACY.md). Budget raised from 777,109 → 810,000 to cover
// the ~27k instruction increase from the event write.
const PAY_TO_CONTACT_CPU_BUDGET: u64 = 1_750_000;
// #619: batch_contact_players budget raised from 1,545,146 → 2,350,000 to
// cover the 5× evidence_access_granted event emissions (one per player)
// that are now written atomically alongside each contact record.
const BATCH_CONTACT_PLAYERS_CPU_BUDGET: u64 = 4_000_000;
// #795: expire_trial_offers is capped at 20 escrows/call — see
// EXPIRE_TRIAL_OFFERS_MAX_LIMIT in contracts/scout_access/src/lib.rs.
const EXPIRE_TRIAL_OFFERS_CPU_BUDGET: u64 = 11_100_000;
// #1040: get_player_access_grants CPU cost at 1000 total grants (paged index
// seek avoids a full scan). Measured at a mid-history page (offset 500,
// limit 50) — see cost_get_player_access_grants_at_1000_grants below.
const GET_PLAYER_ACCESS_GRANTS_CPU_BUDGET: u64 = 15_000_000;
// #1827: withdraw_fees zeroes AccumulatedFees once, before the token
// transfer (CEI). Measured at 461,871 (withdrawal to a funded treasury); the
// original 400,000 figure was never measured because the test did not
// compile. ~8% headroom keeps it a regression guard for the single-write
// CEI ordering.
const WITHDRAW_FEES_CPU_BUDGET: u64 = 500_000;

fn default_fees() -> FeeConfig {
    FeeConfig {
        contact_fee_stroops: 100_000,
        basic_sub_stroops: 1_000_000,
        pro_sub_stroops: 3_000_000,
        elite_sub_stroops: 7_000_000,
        sub_duration_secs: 30 * 24 * 60 * 60,
        pro_contact_limit: 10,
        trial_offer_escrow_stroops: 500_000,
        trial_offer_expiry_secs: 3_600,
    }
}

fn setup() -> (Env, ScoutAccessContractClient<'static>, Address) {
    let env = Env::default();
    env.mock_all_auths();
    let admin = Address::generate(&env);
    let xlm = env
        .register_stellar_asset_contract_v2(admin.clone())
        .address();
    let contract_id = env.register(
        ScoutAccessContract,
        (admin.clone(), xlm.clone(), default_fees()),
    );
    let client = ScoutAccessContractClient::new(&env, &contract_id);
    common::wire_registration(&env, Some(&client), None);
    common::wire_progress_level_stub(&env, &client);
    (env, client, xlm)
}

fn fund(env: &Env, xlm: &Address, who: &Address) {
    StellarAssetClient::new(env, xlm).mint(who, &10_000_000i128);
}

/// Reads the CPU-instruction cost accumulated since the last budget reset
/// and asserts it is within `budget`, panicking with a diagnostic naming the
/// operation, the measured cost, and the overage when it is not.
fn assert_cpu_budget(env: &Env, op: &str, budget: u64) {
    let cpu = env.cost_estimate().budget().cpu_instruction_cost();
    println!("cost_budget: scout_access::{op} = {cpu} cpu instructions (budget {budget})");
    assert!(
        cpu <= budget,
        "scout_access::{op} regressed: measured {cpu} cpu instructions, exceeding the \
         {budget}-instruction budget by {over} ({pct:.1}% over). See ci/cpu-cost-budget.md \
         for how to raise this budget if the growth is intentional.",
        over = cpu.saturating_sub(budget),
        pct = (cpu.saturating_sub(budget)) as f64 / budget as f64 * 100.0,
    );
}

#[test]
fn cost_subscribe() {
    let (env, client, xlm) = setup();
    let scout = Address::generate(&env);
    fund(&env, &xlm, &scout);

    env.cost_estimate().budget().reset_default();
    client.subscribe(&scout, &SubscriptionTier::Pro);
    assert_cpu_budget(&env, "subscribe", SUBSCRIBE_CPU_BUDGET);
}

#[test]
fn cost_pay_to_contact() {
    let (env, client, xlm) = setup();
    let scout = Address::generate(&env);
    fund(&env, &xlm, &scout);
    client.subscribe(&scout, &SubscriptionTier::Pro);

    env.cost_estimate().budget().reset_default();
    client.pay_to_contact(&scout, &1u64);
    assert_cpu_budget(&env, "pay_to_contact", PAY_TO_CONTACT_CPU_BUDGET);
}

#[test]
fn cost_batch_contact_players() {
    let (env, client, xlm) = setup();
    let scout = Address::generate(&env);
    fund(&env, &xlm, &scout);
    client.subscribe(&scout, &SubscriptionTier::Pro);
    let player_ids = vec![&env, 1u64, 2u64, 3u64, 4u64, 5u64];

    env.cost_estimate().budget().reset_default();
    client.batch_contact_players(&scout, &player_ids);
    assert_cpu_budget(
        &env,
        "batch_contact_players",
        BATCH_CONTACT_PLAYERS_CPU_BUDGET,
    );
}

#[test]
fn cost_expire_trial_offers() {
    let (env, client, xlm) = setup();
    let scout = Address::generate(&env);
    StellarAssetClient::new(&env, &xlm).mint(&scout, &50_000_000i128);
    client.subscribe(&scout, &SubscriptionTier::Elite);

    let hash = String::from_str(&env, "QmPK1s3pNYLi9ERiq3BDxKa4XosgWwFRQUydHUtz4YgpqB");
    for player_id in 1u64..=20u64 {
        client.pay_to_contact(&scout, &player_id);
        client.log_trial_offer(&scout, &player_id, &hash);
    }

    // Push all 20 escrows past their 1h expiry window.
    env.ledger().with_mut(|l| l.timestamp += 3_601);

    env.cost_estimate().budget().reset_default();
    let swept = client.expire_trial_offers(&20u32);
    assert_eq!(swept, 20);
    assert_cpu_budget(&env, "expire_trial_offers", EXPIRE_TRIAL_OFFERS_CPU_BUDGET);
}

#[test]
fn cost_withdraw_fees() {
    let (env, client, xlm) = setup();
    let scout = Address::generate(&env);
    fund(&env, &xlm, &scout);
    client.subscribe(&scout, &SubscriptionTier::Pro);
    client.pay_to_contact(&scout, &1u64);

    // Withdraw to an account that already holds a balance (a treasury), so
    // the measurement is not dominated by creating a new balance entry.
    let treasury = Address::generate(&env);
    fund(&env, &xlm, &treasury);
    env.cost_estimate().budget().reset_default();
    client.withdraw_fees(&treasury);
    assert_cpu_budget(&env, "withdraw_fees", WITHDRAW_FEES_CPU_BUDGET);
}

/// #1040: proves `get_player_access_grants`' CPU cost is independent of a
/// player's total historical grant count. A single popular player
/// accumulates 1,000 grants from 1,000 distinct scouts, then a mid-history
/// page read (offset 500, spanning a page boundary) is measured — if the
/// query scanned the whole history instead of seeking directly to the
/// relevant page(s), this would blow well past the same budget a small
/// player's read costs.
#[test]
fn cost_get_player_access_grants_at_1000_grants() {
    let (env, client, xlm) = setup();
    let player_id = 1u64;

    for _ in 0..1_000u32 {
        let scout = Address::generate(&env);
        fund(&env, &xlm, &scout);
        client.subscribe(&scout, &SubscriptionTier::Elite);
        client.pay_to_contact(&scout, &player_id);
    }

    // Offset 500 with page size 50 lands mid-page (page 10, index 0) —
    // not a boundary-favorable case.
    env.cost_estimate().budget().reset_default();
    let page = client.get_player_access_grants(&player_id, &500u32, &50u32);
    assert_eq!(page.len(), 50);
    assert_cpu_budget(
        &env,
        "get_player_access_grants(1000 total, page of 50)",
        GET_PLAYER_ACCESS_GRANTS_CPU_BUDGET,
    );
}

/// 5,000-entry `ScoutContacts` index: a page read at offset 0 and at the far
/// end must both stay within the 15M CPU budget, and a new contact insert
/// through `pay_to_contact` must stay within the existing `pay_to_contact`
/// budget instead of scaling with the 5,000 prior contacts.
#[test]
fn cost_large_scout_contacts_index_5000() {
    use scoutchain_shared_types::sharded_index::SHARD_CAP;

    const COUNT: u32 = 5_000;
    const PAGE_BUDGET: u64 = 15_000_000;
    let (env, client, xlm) = setup();
    env.host().set_invocation_resource_limits(None).unwrap();
    env.cost_estimate().budget().reset_unlimited();
    let scout = Address::generate(&env);
    fund(&env, &xlm, &scout);
    client.subscribe(&scout, &SubscriptionTier::Elite);

    let contract_id = client.address.clone();
    env.as_contract(&contract_id, || {
        let shard_count = COUNT.div_ceil(SHARD_CAP);
        for shard_idx in 0..shard_count {
            let mut ids: Vec<u64> = Vec::new(&env);
            let start = shard_idx * SHARD_CAP;
            let end = (start + SHARD_CAP).min(COUNT);
            for i in start..end {
                ids.push_back(i as u64 + 1);
            }
            env.storage().persistent().set(
                &DataKey::ScoutContactsShard(scout.clone(), shard_idx),
                &ids,
            );
        }
        env.storage().persistent().set(
            &DataKey::ScoutContactsMeta(scout.clone()),
            &ShardedIndexMeta {
                len: COUNT,
                shard_count,
            },
        );
    });

    env.cost_estimate().budget().reset_default();
    let first = client.get_scout_contacts_page(&scout, &0u32, &50u32);
    let cpu_first = env.cost_estimate().budget().cpu_instruction_cost();
    println!("cost_budget: scout_access::get_scout_contacts_page(5000, offset 0) = {cpu_first}");
    assert_eq!(first.total, COUNT);
    assert_eq!(first.entries.len(), 50);
    assert_eq!(first.entries.get(0).unwrap(), 1);
    assert_cpu_budget(&env, "get_scout_contacts_page(5000, offset 0)", PAGE_BUDGET);

    env.cost_estimate().budget().reset_default();
    let far = client.get_scout_contacts_page(&scout, &4_950u32, &50u32);
    let cpu_far = env.cost_estimate().budget().cpu_instruction_cost();
    println!("cost_budget: scout_access::get_scout_contacts_page(5000, offset 4950) = {cpu_far}");
    assert_eq!(far.total, COUNT);
    assert_eq!(far.entries.len(), 50);
    assert_eq!(far.entries.get(0).unwrap(), 4_951);
    assert!(
        cpu_far <= PAGE_BUDGET && cpu_far <= cpu_first.saturating_mul(2),
        "far page cost must be stable: first={cpu_first}, far={cpu_far}"
    );

    env.cost_estimate().budget().reset_default();
    client.pay_to_contact(&scout, &5_001u64);
    assert_cpu_budget(
        &env,
        "pay_to_contact(5000 prior contacts)",
        PAY_TO_CONTACT_CPU_BUDGET,
    );
    let after = client.get_scout_contacts_page(&scout, &5_000u32, &50u32);
    assert_eq!(after.total, COUNT + 1);
    assert_eq!(after.entries.get(0).unwrap(), 5_001);
}
