//! Adversarial atomicity tests for `registration.register_player` — Issue #1057.
//!
//! `register_player` performs several persistent writes (profile, wallet->id
//! index, level, player index, composite/level indexes, cooldown). Soroban
//! commits all of them atomically: a rejected registration must leave NO
//! partial state behind. These tests prove that a failed registration neither
//! duplicates an existing player nor leaks a half-written profile.

use scoutchain_registration::{PlayerVitals, RegistrationContract, RegistrationContractClient};
use soroban_sdk::{testutils::Address as _, Address, Env, String, Vec};

struct Harness {
    env: Env,
    client: RegistrationContractClient<'static>,
}

fn setup() -> Harness {
    let env = Env::default();
    env.mock_all_auths();
    let admin = Address::generate(&env);
    let id = env.register(RegistrationContract, (admin.clone(),));
    let client = RegistrationContractClient::new(&env, &id);
    Harness { env, client }
}

fn valid_vitals(env: &Env) -> PlayerVitals {
    PlayerVitals {
        age: 20,
        position: String::from_str(env, "ST"),
        region: String::from_str(env, "GB"),
        nationality: String::from_str(env, "FR"),
    }
}

fn one_hash(env: &Env) -> Vec<String> {
    let mut v = Vec::new(env);
    v.push_back(String::from_str(
        env,
        "bafytestcidxaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    ));
    v
}

/// A duplicate registration must be rejected and must not create a second
/// player or leave any partial state.
#[test]
fn test_duplicate_registration_is_atomic() {
    let h = setup();
    let wallet = Address::generate(&h.env);

    let ok = h
        .client
        .try_register_player(&wallet, &valid_vitals(&h.env), &one_hash(&h.env));
    assert!(ok.is_ok(), "first registration must succeed: {ok:?}");
    assert_eq!(h.client.get_player_count(), 1);

    let dup = h
        .client
        .try_register_player(&wallet, &valid_vitals(&h.env), &one_hash(&h.env));
    assert!(
        dup.is_err(),
        "duplicate registration must be rejected: {dup:?}"
    );

    // No second player was created, and the original wallet mapping is intact.
    assert_eq!(
        h.client.get_player_count(),
        1,
        "no second player may be created"
    );
    assert!(
        h.client.try_get_player_by_wallet(&wallet).is_ok(),
        "original wallet mapping must remain"
    );
}

/// An invalid registration (age 0) must be rejected and must commit no state.
#[test]
fn test_invalid_registration_commits_no_state() {
    let h = setup();
    let wallet = Address::generate(&h.env);

    let bad = PlayerVitals {
        age: 0,
        position: String::from_str(&h.env, "ST"),
        region: String::from_str(&h.env, "GB"),
        nationality: String::from_str(&h.env, "FR"),
    };
    let res = h
        .client
        .try_register_player(&wallet, &bad, &one_hash(&h.env));
    assert!(
        res.is_err(),
        "invalid registration must be rejected: {res:?}"
    );

    assert_eq!(h.client.get_player_count(), 0, "no player may be created");
    assert!(
        h.client.try_get_player_by_wallet(&wallet).is_err(),
        "no partial profile may be written"
    );
}

/// A region longer than the 6-byte canonical form (after trimming) must be
/// rejected and must commit no state. This pins the real canonical limit
/// rather than the obsolete 100-byte pre-check bound.
#[test]
fn test_region_longer_than_canonical_is_rejected() {
    let h = setup();
    let wallet = Address::generate(&h.env);

    // 65-byte padded region: passes any 64-byte buffer pre-check only if the
    // bound were wrong; must be rejected by canonicalisation.
    let padded = "NG-ABC".to_string() + &" ".repeat(59);
    let bad = PlayerVitals {
        age: 20,
        position: String::from_str(&h.env, "ST"),
        region: String::from_str(&h.env, &padded),
        nationality: String::from_str(&h.env, "FR"),
    };
    let res = h
        .client
        .try_register_player(&wallet, &bad, &one_hash(&h.env));
    assert!(
        res.is_err(),
        "region longer than canonical form must be rejected: {res:?}"
    );
    assert_eq!(h.client.get_player_count(), 0, "no player may be created");
    assert!(
        h.client.try_get_player_by_wallet(&wallet).is_err(),
        "no partial profile may be written"
    );
}

/// A 6-byte canonical region ("NG-ABC") must be accepted.
#[test]
fn test_six_byte_canonical_region_is_accepted() {
    let h = setup();
    let wallet = Address::generate(&h.env);

    let vitals = PlayerVitals {
        age: 20,
        position: String::from_str(&h.env, "ST"),
        region: String::from_str(&h.env, "NG-ABC"),
        nationality: String::from_str(&h.env, "FR"),
    };
    let res = h
        .client
        .try_register_player(&wallet, &vitals, &one_hash(&h.env));
    assert!(
        res.is_ok(),
        "6-byte canonical region must be accepted: {res:?}"
    );
    assert_eq!(h.client.get_player_count(), 1);
}
