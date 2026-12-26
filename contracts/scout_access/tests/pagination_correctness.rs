//! Pagination correctness tests for `get_scout_contacts_page` (issue #619).
//!
//! Acceptance-criteria coverage:
//!
//! 1. Empty pages past the end of the list return `entries = []` and the
//!    correct `total`.
//! 2. Exact boundary: a page starting at `offset == total` is empty.
//! 3. A page where `offset + limit == total` returns the last entry and no
//!    more.
//! 4. `limit` is silently clamped to 50 — requesting 200 entries never
//!    returns more than 50.
//! 5. Walking all pages with `limit = 10` covers every contacted player_id
//!    exactly once and reports the same `total` on every page.
//!
//! These tests use `get_scout_contacts_page` as the canonical representative
//! for the shared pagination pattern.  Equivalent logic is exercised for
//! `get_validator_milestones_page_v2` and `get_validator_players_page` in
//! `contracts/verification/tests/pagination_correctness.rs`.

mod common;

use scoutchain_scout_access::{
    FeeConfig, ScoutAccessContract, ScoutAccessContractClient, SubscriptionTier,
};
use soroban_sdk::{
    testutils::{Address as _, Ledger},
    token::StellarAssetClient,
    Address, Env,
};

// ── helpers ──────────────────────────────────────────────────────────────────

fn default_fees() -> FeeConfig {
    FeeConfig {
        contact_fee_stroops: 100_000,
        basic_sub_stroops: 1_000_000,
        pro_sub_stroops: 3_000_000,
        elite_sub_stroops: 7_000_000,
        sub_duration_secs: 30 * 24 * 60 * 60,
        pro_contact_limit: 50,
        trial_offer_escrow_stroops: 500_000,
        trial_offer_expiry_secs: 3_600,
    }
}

struct Harness {
    env: Env,
    xlm: Address,
    client: ScoutAccessContractClient<'static>,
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
    let client = ScoutAccessContractClient::new(&env, &id);
    common::wire_registration(&env, Some(&client), None);
    common::wire_progress_level_stub(&env, &client);

    Harness { env, xlm, client }
}

/// Subscribe a scout to Elite and fund them enough for `n` contacts.
fn subscribe_elite(h: &Harness, scout: &Address, contacts_needed: u32) {
    // Elite sub: 7_000_000, contact fee: 100_000 each
    let needed: i128 = 7_000_000 + 100_000 * contacts_needed as i128 + 1_000_000;
    StellarAssetClient::new(&h.env, &h.xlm).mint(scout, &needed);
    h.client.subscribe(scout, &SubscriptionTier::Elite);
}

/// Contact `count` players (player IDs 1..=count) via `pay_to_contact`.
fn contact_players(h: &Harness, scout: &Address, count: u32) {
    for i in 1..=count {
        h.client.pay_to_contact(scout, &(i as u64));
    }
}

// ── tests ─────────────────────────────────────────────────────────────────────

/// Offset past the end returns an empty entries vec and the correct total.
#[test]
fn test_empty_page_past_end() {
    let h = setup();
    let scout = Address::generate(&h.env);
    subscribe_elite(&h, &scout, 5);
    contact_players(&h, &scout, 5); // player IDs 1–5

    // offset = 5 == total → empty page
    let page = h.client.get_scout_contacts_page(&scout, &5u32, &10u32);
    assert_eq!(page.total, 5, "total must equal number of contacts");
    assert_eq!(page.entries.len(), 0, "entries past the end must be empty");

    // offset > total
    let page_far = h.client.get_scout_contacts_page(&scout, &100u32, &10u32);
    assert_eq!(page_far.total, 5);
    assert_eq!(page_far.entries.len(), 0);
}

/// Exact boundary: offset + limit == total returns the last chunk and nothing more.
#[test]
fn test_exact_boundary_offset_plus_limit_eq_total() {
    let h = setup();
    let scout = Address::generate(&h.env);
    subscribe_elite(&h, &scout, 6);
    contact_players(&h, &scout, 6); // player IDs 1–6, total = 6

    // offset=4, limit=2 → entries at indices 4 and 5 (player IDs 5 and 6)
    let page = h.client.get_scout_contacts_page(&scout, &4u32, &2u32);
    assert_eq!(page.total, 6);
    assert_eq!(
        page.entries.len(),
        2,
        "should return exactly 2 entries at boundary"
    );
    assert_eq!(page.entries.get(0).unwrap(), 5u64);
    assert_eq!(page.entries.get(1).unwrap(), 6u64);
}

/// Limit is clamped at 50: requesting 200 never returns more than 50.
#[test]
fn test_limit_clamped_at_50() {
    let h = setup();
    let scout = Address::generate(&h.env);
    // Contact 55 players (needs a higher pro_contact_limit; we set 50 in
    // default_fees but Elite has no contact cap so all 55 succeed).
    subscribe_elite(&h, &scout, 55);
    contact_players(&h, &scout, 55);

    // Requesting limit=200 should return at most 50.
    let page = h.client.get_scout_contacts_page(&scout, &0u32, &200u32);
    assert_eq!(page.total, 55, "total must reflect all 55 contacts");
    assert!(
        page.entries.len() <= 50,
        "entries must never exceed the 50-entry cap (got {})",
        page.entries.len()
    );
    assert_eq!(
        page.entries.len(),
        50,
        "first 50 entries returned for offset=0"
    );
}

/// Walk all pages with limit=10 and confirm every player ID is seen exactly
/// once, in insertion order, and `total` is consistent across pages.
#[test]
fn test_walk_all_pages_exact_coverage() {
    let h = setup();
    let scout = Address::generate(&h.env);
    const TOTAL: u32 = 25;
    subscribe_elite(&h, &scout, TOTAL);
    contact_players(&h, &scout, TOTAL);

    let mut seen: soroban_sdk::Vec<u64> = soroban_sdk::Vec::new(&h.env);
    let mut offset = 0u32;
    let limit = 10u32;

    loop {
        let page = h.client.get_scout_contacts_page(&scout, &offset, &limit);
        assert_eq!(page.total, TOTAL, "total must be consistent across pages");
        if page.entries.is_empty() {
            break;
        }
        for i in 0..page.entries.len() {
            seen.push_back(page.entries.get(i).unwrap());
        }
        offset += limit;
    }

    assert_eq!(
        seen.len(),
        TOTAL,
        "all {TOTAL} contacts must be seen exactly once"
    );
    // Verify insertion order: player IDs 1 through TOTAL in sequence.
    for i in 0..seen.len() {
        assert_eq!(
            seen.get(i).unwrap(),
            (i + 1) as u64,
            "player IDs must appear in contact order (oldest first)"
        );
    }
}

/// A scout with no contacts returns total=0 and empty entries.
#[test]
fn test_no_contacts_returns_empty() {
    let h = setup();
    let scout = Address::generate(&h.env);

    let page = h.client.get_scout_contacts_page(&scout, &0u32, &10u32);
    assert_eq!(page.total, 0);
    assert_eq!(page.entries.len(), 0);
}

/// First page (offset=0) returns entries in contact order (oldest first).
#[test]
fn test_first_page_insertion_order() {
    let h = setup();
    let scout = Address::generate(&h.env);
    subscribe_elite(&h, &scout, 3);
    // Contact players in order 10, 20, 30
    h.client.pay_to_contact(&scout, &10u64);
    h.client.pay_to_contact(&scout, &20u64);
    h.client.pay_to_contact(&scout, &30u64);

    let page = h.client.get_scout_contacts_page(&scout, &0u32, &10u32);
    assert_eq!(page.total, 3);
    assert_eq!(page.entries.len(), 3);
    assert_eq!(page.entries.get(0).unwrap(), 10u64, "oldest contact first");
    assert_eq!(page.entries.get(1).unwrap(), 20u64);
    assert_eq!(page.entries.get(2).unwrap(), 30u64);
}

/// limit=0 is clamped to 1 (the shared 1..=50 pagination convention, #1378)
/// and the total is unaffected.
#[test]
fn test_zero_limit_is_clamped_to_one() {
    let h = setup();
    let scout = Address::generate(&h.env);
    subscribe_elite(&h, &scout, 3);
    contact_players(&h, &scout, 3);

    let page = h.client.get_scout_contacts_page(&scout, &0u32, &0u32);
    assert_eq!(page.total, 3, "total still reflects 3 contacts");
    assert_eq!(page.entries.len(), 1, "limit=0 is treated as limit=1");
}

/// Property-style regression test (#1037): randomized contact and trial-offer
/// inserts followed by paged erasure removals. Verifies `get_scout_contacts`,
/// `get_player_contacts`, `get_scout_trial_offers` and
/// `get_scout_contacts_page` all return exactly the expected membership.
#[test]
fn property_sharded_contact_and_trial_indexes_randomized() {
    use scoutchain_scout_access::{ContactRecord, TrialOffer};
    use soroban_sdk::String;

    let h = setup();
    h.env.cost_estimate().budget().reset_unlimited();
    h.client.open_migration_window();
    let mut seed = 0x1037_0002u64;
    let mut next = || {
        seed = seed
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_448_963_407u64.wrapping_mul(1_000_000_000));
        seed
    };
    let scouts: std::vec::Vec<Address> = (0..3).map(|_| Address::generate(&h.env)).collect();
    let player_count = 16u64;
    let mut scout_contacts: std::vec::Vec<std::vec::Vec<u64>> =
        std::vec::Vec::from_iter((0..scouts.len()).map(|_| std::vec::Vec::new()));
    let mut player_contacts: std::vec::Vec<std::vec::Vec<Address>> =
        std::vec::Vec::from_iter((0..player_count).map(|_| std::vec::Vec::new()));
    let mut trial_counts = std::vec![0u32; player_count as usize];
    let mut scout_offers: std::vec::Vec<std::vec::Vec<(u64, u32)>> =
        std::vec::Vec::from_iter((0..scouts.len()).map(|_| std::vec::Vec::new()));

    for _ in 0..120 {
        let player_id = (next() % player_count) + 1;
        let scout_idx = (next() as usize) % scouts.len();
        let scout = scouts[scout_idx].clone();
        let action = next() % 3;
        if action < 2 {
            if !player_contacts[(player_id - 1) as usize].contains(&scout) {
                h.client.admin_seed_contact(&ContactRecord {
                    player_id,
                    scout: scout.clone(),
                    contacted_at: 1_700_000_000 + player_id,
                });
                player_contacts[(player_id - 1) as usize].push(scout.clone());
            }
            if !scout_contacts[scout_idx].contains(&player_id) {
                scout_contacts[scout_idx].push(player_id);
            }
        } else {
            let idx = trial_counts[(player_id - 1) as usize] + 1;
            trial_counts[(player_id - 1) as usize] = idx;
            h.client.admin_seed_trial_offer(
                &player_id,
                &idx,
                &TrialOffer {
                    player_id,
                    scout: scout.clone(),
                    details_hash: String::from_str(
                        &h.env,
                        "QmPK1s3pNYLi9ERiq3BDxKa4XosgWwFRQUydHUtz4YgpqB",
                    ),
                    logged_at: 1_700_000_000 + idx as u64,
                },
                &None,
            );
            scout_offers[scout_idx].push((player_id, idx));
        }
    }

    // Purge every even player; this removes PlayerContacts and strips the
    // corresponding ScoutTrialOffers back-references via sharded removal.
    for player_id in (2..=player_count).step_by(2) {
        let mut cursor = 0u32;
        loop {
            let (next_cursor, more) = h.client.purge_player_data(&player_id, &cursor);
            cursor = next_cursor;
            if !more {
                break;
            }
        }
        player_contacts[(player_id - 1) as usize].clear();
        for offers in scout_offers.iter_mut() {
            offers.retain(|(pid, _)| *pid != player_id);
        }
    }

    for (idx, scout) in scouts.iter().enumerate() {
        let mut actual = std::vec::Vec::new();
        let raw = h.client.get_scout_contacts(scout);
        for i in 0..raw.len() {
            actual.push(raw.get(i).unwrap());
        }
        actual.sort_unstable();
        let mut expected = scout_contacts[idx].clone();
        expected.sort_unstable();
        assert_eq!(actual, expected, "ScoutContacts mismatch for scout {idx}");

        let mut paged = std::vec::Vec::new();
        let mut offset = 0u32;
        loop {
            let page = h.client.get_scout_contacts_page(scout, &offset, &13u32);
            assert_eq!(page.total, expected.len() as u32);
            for i in 0..page.entries.len() {
                paged.push(page.entries.get(i).unwrap());
            }
            if page.entries.is_empty() {
                break;
            }
            offset += page.entries.len();
            if offset >= page.total {
                break;
            }
        }
        paged.sort_unstable();
        assert_eq!(paged, expected, "paged contacts mismatch for scout {idx}");

        let mut offers = std::vec::Vec::new();
        let raw_offers = h.client.get_scout_trial_offers(scout);
        for i in 0..raw_offers.len() {
            offers.push(raw_offers.get(i).unwrap());
        }
        offers.sort_unstable();
        let mut expected_offers = scout_offers[idx].clone();
        expected_offers.sort_unstable();
        assert_eq!(
            offers, expected_offers,
            "ScoutTrialOffers mismatch for scout {idx}"
        );
    }

    for player_id in 1..=player_count {
        let raw = h.client.get_player_contacts(&player_id);
        let actual: std::vec::Vec<Address> = (0..raw.len()).map(|i| raw.get(i).unwrap()).collect();
        let expected = &player_contacts[(player_id - 1) as usize];
        assert_eq!(actual.len(), expected.len());
        for addr in expected {
            assert!(
                actual.contains(addr),
                "missing inbound contact for player {player_id}"
            );
        }
    }
}
