//! Gas-griefing regression tests for the registration contract — Issue #812.
//!
//! Proves that `filter_players` per-call cost is bounded by the internal
//! limit cap (50 results per call) regardless of how many players are
//! registered in a given bucket.
//!
//! See docs/GAS_GRIEFING_AUDIT.md — Vector 2: register_player Spam Inflates
//! filter_players Cost.

pub use scoutchain_registration::PlayerVitals;
use scoutchain_registration::{RegistrationContract, RegistrationContractClient};
use scoutchain_shared_types::ProgressLevel;
use soroban_sdk::{testutils::Address as _, Address, Env, String, Vec};

fn setup() -> (Env, RegistrationContractClient<'static>) {
    let env = Env::default();
    env.mock_all_auths();
    // These tests register 50–60 players and paginate through them; the test
    // env's default mainnet-style invocation resource limits (100 footprint
    // ledger entries) would reject that much state, so disable them. The CPU
    // cost budget is asserted separately per test below.
    env.host().set_invocation_resource_limits(None).unwrap();
    let admin = Address::generate(&env);
    let contract_id = env.register(RegistrationContract, (admin.clone(),));
    let client = RegistrationContractClient::new(&env, &contract_id);
    (env, client)
}

fn dummy_vitals(env: &Env, position: &str, region: &str) -> PlayerVitals {
    PlayerVitals {
        age: 20,
        position: String::from_str(env, position),
        region: String::from_str(env, region),
        nationality: String::from_str(env, "TT"),
    }
}

fn dummy_hashes(env: &Env) -> Vec<String> {
    let mut v = Vec::new(env);
    v.push_back(String::from_str(
        env,
        "QmRhbYsqpiYgUY9KfNCcbfopHPbLnWSVKBpDNs37aZ3kVC",
    ));
    v
}

// ---------------------------------------------------------------------------
// Test 1: filter_players page limit is enforced at 50
// ---------------------------------------------------------------------------

/// Registers 60 players all with the same region and position, then calls
/// `filter_players` with `limit=100`. Asserts that at most 50 results are
/// returned — proving the internal cap of 50 is enforced and that the
/// per-call cost cannot exceed O(50) result fetches regardless of bucket size.
#[test]
fn test_filter_players_page_limit_enforced() {
    let (env, client) = setup();

    for _ in 0..60 {
        let wallet = Address::generate(&env);
        client.register_player(
            &wallet,
            &dummy_vitals(&env, "ST", "NG"),
            &dummy_hashes(&env),
        );
    }

    // Request up to 100 results — must be capped at 50 internally.
    let result = client.filter_players(
        &String::from_str(&env, "NG"),
        &String::from_str(&env, "ST"),
        &ProgressLevel::Unverified,
        &0u32,
        &100u32,
    );

    assert!(
        result.profiles.len() <= 50,
        "filter_players must return at most 50 results; got {}",
        result.profiles.len()
    );
    assert_eq!(
        result.profiles.len(),
        50,
        "with 60 matching players and limit=100, exactly 50 should be returned"
    );
    assert!(
        result.has_more,
        "page with 50 results out of 60 must have has_more=true"
    );
}

// ---------------------------------------------------------------------------
// Test 2: Pagination retrieves remaining results correctly
// ---------------------------------------------------------------------------

/// Registers 60 players and paginates: first page (offset=0, limit=50) returns
/// 50, second page (offset=50, limit=50) returns 10.
/// This verifies pagination works and all 60 are reachable across pages.
#[test]
fn test_filter_players_pagination_retrieves_all() {
    let (env, client) = setup();

    for _ in 0..60 {
        let wallet = Address::generate(&env);
        client.register_player(
            &wallet,
            &dummy_vitals(&env, "CM", "KE"),
            &dummy_hashes(&env),
        );
    }

    let page1 = client.filter_players(
        &String::from_str(&env, "KE"),
        &String::from_str(&env, "CM"),
        &ProgressLevel::Unverified,
        &0u32,
        &50u32,
    );
    assert_eq!(page1.profiles.len(), 50, "page 1 must return 50 results");
    assert!(page1.next_cursor > 0, "page 1 must indicate more results");

    let page2 = client.filter_players(
        &String::from_str(&env, "KE"),
        &String::from_str(&env, "CM"),
        &ProgressLevel::Unverified,
        &(page1.next_cursor as u32),
        &50u32,
    );
    assert_eq!(
        page2.profiles.len(),
        10,
        "page 2 must return the remaining 10 results"
    );
    assert_eq!(page2.next_cursor, 0, "page 2 must indicate no more results");
    assert!(!page2.has_more, "page 2 must have has_more=false");

    // Total across both pages = 60.
    let total = page1.profiles.len() + page2.profiles.len();
    assert_eq!(total, 60, "total players across both pages must be 60");
}

// ---------------------------------------------------------------------------
// Test 4: limit=0 is clamped to 1 (no infinite paging)
// ---------------------------------------------------------------------------

/// Regression test for Issues #1407 / #1720: `limit=0` is clamped to 1, so
/// the cursor always advances and paging cannot loop forever.
#[test]
fn test_filter_players_limit_zero_clamped_to_one() {
    let (env, client) = setup();

    for _ in 0..5 {
        let wallet = Address::generate(&env);
        client.register_player(
            &wallet,
            &dummy_vitals(&env, "ST", "NG"),
            &dummy_hashes(&env),
        );
    }

    let result = client.filter_players(
        &String::from_str(&env, "NG"),
        &String::from_str(&env, "ST"),
        &ProgressLevel::Unverified,
        &0u32,
        &0u32,
    );

    assert_eq!(result.profiles.len(), 1, "limit=0 must be clamped to 1");
    assert!(result.has_more);
}

// ---------------------------------------------------------------------------
// Test 5: has_more is true when more results exist
// ---------------------------------------------------------------------------

/// Regression test for Issue #1407: `has_more` must be `true` when
/// additional pages exist after the current one.
#[test]
fn test_filter_players_has_more_flag() {
    let (env, client) = setup();

    for _ in 0..60 {
        let wallet = Address::generate(&env);
        client.register_player(
            &wallet,
            &dummy_vitals(&env, "CM", "KE"),
            &dummy_hashes(&env),
        );
    }

    let page1 = client.filter_players(
        &String::from_str(&env, "KE"),
        &String::from_str(&env, "CM"),
        &ProgressLevel::Unverified,
        &0u32,
        &50u32,
    );
    assert_eq!(page1.profiles.len(), 50);
    assert!(
        page1.has_more,
        "page 1 must have has_more=true when more results exist"
    );

    let page2 = client.filter_players(
        &String::from_str(&env, "KE"),
        &String::from_str(&env, "CM"),
        &ProgressLevel::Unverified,
        &(page1.next_cursor as u32),
        &50u32,
    );
    assert_eq!(page2.profiles.len(), 10);
    assert!(!page2.has_more, "last page must have has_more=false");
}

// ---------------------------------------------------------------------------
// Test 3: filter_players CPU cost stays within budget with 50 results
// ---------------------------------------------------------------------------

/// Registers 50 players and measures `filter_players` CPU cost.
/// Budget: 15,000,000 CPU instructions (matches ci/cpu-cost-budget.md).
#[test]
fn test_filter_players_cpu_cost_at_50_results() {
    let (env, client) = setup();
    const FILTER_PLAYERS_BUDGET: u64 = 15_000_000;

    for _ in 0..50 {
        let wallet = Address::generate(&env);
        client.register_player(
            &wallet,
            &dummy_vitals(&env, "GK", "ZA"),
            &dummy_hashes(&env),
        );
    }

    env.cost_estimate().budget().reset_default();
    let result = client.filter_players(
        &String::from_str(&env, "ZA"),
        &String::from_str(&env, "GK"),
        &ProgressLevel::Unverified,
        &0u32,
        &50u32,
    );
    let cpu = env.cost_estimate().budget().cpu_instruction_cost();

    println!(
        "gas_griefing: filter_players(50 results) = {cpu} cpu instructions \
         (budget {FILTER_PLAYERS_BUDGET})"
    );

    assert_eq!(result.profiles.len(), 50);
    assert!(
        cpu <= FILTER_PLAYERS_BUDGET,
        "filter_players(50 results) exceeded budget: {cpu} > {FILTER_PLAYERS_BUDGET}"
    );
}

/// Property-style regression test (#1037): randomized register / deactivate /
/// reactivate / deregister operations against the sharded level+region index,
/// checking `filter_players` returns exactly the live matching set with no
/// gaps or duplicates across pages.
#[test]
fn property_filter_players_randomized_add_remove() {
    let (env, client) = setup();
    env.cost_estimate().budget().reset_unlimited();
    let mut seed = 0x1037_0001u64;
    let mut next = || {
        seed = seed
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        seed
    };

    // (player_id, is_st_position, is_deactivated)
    let mut model: std::vec::Vec<(u64, bool, bool)> = std::vec::Vec::new();

    for _ in 0..260 {
        let op = next() % 10;
        if (op < 4 && model.len() < 80) || model.is_empty() {
            let is_st = next() % 2 == 0;
            let position = if is_st { "ST" } else { "CM" };
            let wallet = Address::generate(&env);
            let id = client.register_player(
                &wallet,
                &dummy_vitals(&env, position, "NG"),
                &dummy_hashes(&env),
            );
            model.push((id, is_st, false));
        } else if op < 8 {
            let idx = (next() as usize) % model.len();
            if model[idx].2 {
                client.reactivate_player(&model[idx].0);
                model[idx].2 = false;
            } else {
                client.deactivate_player(&model[idx].0);
                model[idx].2 = true;
            }
        } else {
            let idx = (next() as usize) % model.len();
            let id = model.remove(idx).0;
            client.deregister_player(&id);
        }

        if next() % 7 == 0 || model.len() > 60 {
            let mut expected: std::vec::Vec<u64> = model
                .iter()
                .filter(|(_, is_st, deactivated)| *is_st && !*deactivated)
                .map(|(id, _, _)| *id)
                .collect();
            expected.sort_unstable();

            let mut actual: std::vec::Vec<u64> = std::vec::Vec::new();
            let mut offset = 0u32;
            let page_size = 7u32;
            loop {
                let page = client.filter_players(
                    &String::from_str(&env, "NG"),
                    &String::from_str(&env, "ST"),
                    &ProgressLevel::Unverified,
                    &offset,
                    &page_size,
                );
                for i in 0..page.profiles.len() {
                    actual.push(page.profiles.get(i).unwrap().player_id);
                }
                if page.next_cursor == 0 {
                    break;
                }
                offset = page.next_cursor as u32;
            }
            actual.sort_unstable();
            assert_eq!(actual, expected, "filter_players membership diverged");
            assert_eq!(
                actual.len(),
                actual
                    .iter()
                    .collect::<std::collections::BTreeSet<_>>()
                    .len(),
                "duplicate ids across pages"
            );
        }
    }
}
