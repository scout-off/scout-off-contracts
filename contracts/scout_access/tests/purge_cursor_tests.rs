use scoutchain_scout_access::{
    DataKey, FeeConfig, ScoutAccessContract, ScoutAccessContractClient, ScoutAccessError,
    TrialOffer, PURGE_PAGE_SIZE,
};
use soroban_sdk::{testutils::Address as _, Address, Env, String};

const PLAYER: u64 = 7;
const TOTAL: u32 = 120;

fn setup() -> (Env, ScoutAccessContractClient<'static>) {
    let env = Env::default();
    env.mock_all_auths();
    let admin = Address::generate(&env);
    let xlm = env
        .register_stellar_asset_contract_v2(admin.clone())
        .address();
    let id = env.register(
        ScoutAccessContract,
        (
            admin,
            xlm,
            FeeConfig {
                contact_fee_stroops: 100_000,
                basic_sub_stroops: 1_000_000,
                pro_sub_stroops: 3_000_000,
                elite_sub_stroops: 7_000_000,
                sub_duration_secs: 30 * 24 * 60 * 60,
                pro_contact_limit: 50,
                trial_offer_escrow_stroops: 500_000,
                trial_offer_expiry_secs: 3_600,
            },
        ),
    );
    let client = ScoutAccessContractClient::new(&env, &id);
    client.set_registration_contract(&scoutchain_shared_types::testutils::active_registry_stub(
        &env,
    ));

    let offer = TrialOffer {
        player_id: PLAYER,
        scout: Address::generate(&env),
        details_hash: String::from_str(&env, "QmPK1s3pNYLi9ERiq3BDxKa4XosgWwFRQUydHUtz4YgpqB"),
        logged_at: 0,
    };
    let mut start = 1u32;
    while start <= TOTAL {
        let end = (start + 39).min(TOTAL);
        env.as_contract(&id, || {
            for idx in start..=end {
                env.storage()
                    .persistent()
                    .set(&DataKey::TrialOffer(PLAYER, idx), &offer);
            }
        });
        start = end + 1;
    }
    env.as_contract(&id, || {
        let storage = env.storage().persistent();
        storage.set(&DataKey::TrialCounter(PLAYER), &TOTAL);
        storage.set(
            &DataKey::PlayerContactsShard(PLAYER, 0),
            &soroban_sdk::Vec::<Address>::new(&env),
        );
        storage.set(&DataKey::EvidenceAccessGrantCount(PLAYER), &0u32);
    });

    (env, client)
}

#[test]
fn purge_rejects_wrong_stale_and_out_of_range_cursors_and_completes_normally() {
    let (env, client) = setup();

    assert_eq!(
        client.try_purge_player_data(&PLAYER, &PURGE_PAGE_SIZE),
        Err(Ok(ScoutAccessError::InvalidPurgeCursor))
    );
    assert_eq!(
        client.purge_player_data(&PLAYER, &0),
        (PURGE_PAGE_SIZE, true)
    );
    env.as_contract(&client.address, || {
        assert!(env
            .storage()
            .persistent()
            .has(&DataKey::TrialCounter(PLAYER)));
    });
    assert_eq!(
        client.try_purge_player_data(&PLAYER, &0),
        Err(Ok(ScoutAccessError::InvalidPurgeCursor))
    );
    assert_eq!(
        client.try_purge_player_data(&PLAYER, &121),
        Err(Ok(ScoutAccessError::InvalidPurgeCursor))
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
        assert!(!storage.has(&DataKey::TrialCounter(PLAYER)));
        assert!(!storage.has(&DataKey::PlayerContactsShard(PLAYER, 0)));
        assert!(!storage.has(&DataKey::EvidenceAccessGrantCount(PLAYER)));
        assert!(!storage.has(&DataKey::PurgeCursor(PLAYER)));
        for idx in 1..=TOTAL {
            assert!(!storage.has(&DataKey::TrialOffer(PLAYER, idx)));
        }
    });
}
