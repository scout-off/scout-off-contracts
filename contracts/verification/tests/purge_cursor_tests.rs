use scoutchain_verification::{
    DataKey, Milestone, VerificationContract, VerificationContractClient, VerificationError,
    PURGE_PAGE_SIZE,
};
use soroban_sdk::{testutils::Address as _, Address, Env, String};

const PLAYER: u64 = 7;
const TOTAL: u32 = 120;

fn setup() -> (Env, VerificationContractClient<'static>) {
    let env = Env::default();
    env.mock_all_auths();
    let admin = Address::generate(&env);
    let id = env.register(VerificationContract, (admin,));
    let client = VerificationContractClient::new(&env, &id);
    client.set_registration_contract(&scoutchain_shared_types::testutils::active_registry_stub(
        &env,
    ));

    let milestone = Milestone {
        player_id: PLAYER,
        validator: Address::generate(&env),
        description: String::from_str(&env, "milestone"),
        evidence_hash: String::from_str(&env, "QmPK1s3pNYLi9ERiq3BDxKa4XosgWwFRQUydHUtz4YgpqB"),
        approved_at: 0,
        ledger_sequence: 0,
    };
    let mut start = 0u32;
    while start < TOTAL {
        let end = (start + 39).min(TOTAL - 1);
        env.as_contract(&id, || {
            for idx in start..=end {
                env.storage()
                    .persistent()
                    .set(&DataKey::Milestone(PLAYER, idx), &milestone);
            }
        });
        start = end + 1;
    }
    env.as_contract(&id, || {
        let storage = env.storage().persistent();
        storage.set(&DataKey::MilestoneCounter(PLAYER), &TOTAL);
        storage.set(&DataKey::PlayerAffiliations(PLAYER), &true);
        storage.set(&DataKey::PlayerDisputes(PLAYER), &true);
    });

    (env, client)
}

#[test]
fn purge_rejects_wrong_stale_and_out_of_range_cursors_and_completes_normally() {
    let (env, client) = setup();

    assert_eq!(
        client.try_purge_player_data(&PLAYER, &PURGE_PAGE_SIZE),
        Err(Ok(VerificationError::InvalidPurgeCursor))
    );
    assert_eq!(
        client.purge_player_data(&PLAYER, &0),
        (PURGE_PAGE_SIZE, true)
    );
    env.as_contract(&client.address, || {
        let storage = env.storage().persistent();
        assert!(storage.has(&DataKey::PlayerAffiliations(PLAYER)));
        assert!(storage.has(&DataKey::PlayerDisputes(PLAYER)));
    });
    assert_eq!(
        client.try_purge_player_data(&PLAYER, &0),
        Err(Ok(VerificationError::InvalidPurgeCursor))
    );
    assert_eq!(
        client.try_purge_player_data(&PLAYER, &121),
        Err(Ok(VerificationError::InvalidPurgeCursor))
    );
    let mut cursor = PURGE_PAGE_SIZE;
    loop {
        let (next, more) = client.purge_player_data(&PLAYER, &cursor);
        assert_eq!(next, (cursor + PURGE_PAGE_SIZE).min(TOTAL));
        cursor = next;
        if !more {
            break;
        }
    }
    assert_eq!(cursor, TOTAL);

    // Reading every purged key in one frame exceeds the per-invocation
    // footprint limit; that limit applies to contract calls, not to this
    // test-side verification.
    let _ = env.host().set_invocation_resource_limits(None);
    env.as_contract(&client.address, || {
        let storage = env.storage().persistent();
        assert!(!storage.has(&DataKey::MilestoneCounter(PLAYER)));
        assert!(!storage.has(&DataKey::PlayerAffiliations(PLAYER)));
        assert!(!storage.has(&DataKey::PlayerDisputes(PLAYER)));
        assert!(!storage.has(&DataKey::PurgeCursor(PLAYER)));
        for idx in 0..TOTAL {
            assert!(!storage.has(&DataKey::Milestone(PLAYER, idx)));
        }
    });
}
