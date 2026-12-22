use scoutchain_progress::{
    DataKey, ProgressContract, ProgressContractClient, ProgressError, PURGE_PAGE_SIZE,
};
use soroban_sdk::{testutils::Address as _, Address, Env};

const PLAYER: u64 = 7;
const TOTAL: u32 = 120;

fn setup() -> (Env, ProgressContractClient<'static>) {
    let env = Env::default();
    env.mock_all_auths();
    let admin = Address::generate(&env);
    let id = env.register(ProgressContract, (admin,));
    let client = ProgressContractClient::new(&env, &id);
    client.set_registration_contract(&scoutchain_shared_types::testutils::active_registry_stub(
        &env,
    ));

    let mut start = 1u32;
    while start <= TOTAL {
        let end = (start + 39).min(TOTAL);
        env.as_contract(&id, || {
            for idx in start..=end {
                env.storage()
                    .persistent()
                    .set(&DataKey::HistoryEntry(PLAYER, idx), &true);
            }
        });
        start = end + 1;
    }
    env.as_contract(&id, || {
        let storage = env.storage().persistent();
        storage.set(&DataKey::HistoryCounter(PLAYER), &TOTAL);
        storage.set(&DataKey::PlayerLevel(PLAYER), &true);
        storage.set(&DataKey::HistoryRoot(PLAYER), &true);
        storage.set(&DataKey::HistoryVec(PLAYER), &true);
    });

    (env, client)
}

#[test]
fn purge_rejects_wrong_stale_and_out_of_range_cursors_and_completes_normally() {
    let (env, client) = setup();

    assert_eq!(
        client.try_purge_player_data(&PLAYER, &PURGE_PAGE_SIZE),
        Err(Ok(ProgressError::InvalidPurgeCursor))
    );
    assert_eq!(
        client.purge_player_data(&PLAYER, &0),
        (PURGE_PAGE_SIZE, true)
    );
    env.as_contract(&client.address, || {
        let storage = env.storage().persistent();
        assert!(storage.has(&DataKey::PlayerLevel(PLAYER)));
        assert!(storage.has(&DataKey::HistoryRoot(PLAYER)));
        assert!(storage.has(&DataKey::HistoryVec(PLAYER)));
    });
    assert_eq!(
        client.try_purge_player_data(&PLAYER, &0),
        Err(Ok(ProgressError::InvalidPurgeCursor))
    );
    assert_eq!(
        client.try_purge_player_data(&PLAYER, &121),
        Err(Ok(ProgressError::InvalidPurgeCursor))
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
        assert!(!storage.has(&DataKey::HistoryCounter(PLAYER)));
        assert!(!storage.has(&DataKey::PlayerLevel(PLAYER)));
        assert!(!storage.has(&DataKey::HistoryRoot(PLAYER)));
        assert!(!storage.has(&DataKey::HistoryVec(PLAYER)));
        assert!(!storage.has(&DataKey::PurgeCursor(PLAYER)));
        for idx in 1..=TOTAL {
            assert!(!storage.has(&DataKey::HistoryEntry(PLAYER, idx)));
        }
    });
}
