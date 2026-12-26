//! Player self-service discovery visibility (`set_profile_visibility`).
//!
//! Covers: hide/unhide, `filter_players` exclusion on both index paths,
//! player-only auth, idempotency (no duplicate events), interaction with admin
//! deactivation (admin wins), and interaction with erasure.

use scoutchain_registration::{
    PlayerVitals, RegistrationContract, RegistrationContractClient, ScoutChainError,
};
use scoutchain_shared_types::ProgressLevel;
use soroban_sdk::{
    testutils::{Address as _, AuthorizedFunction, Events as _, Ledger as _},
    xdr::{ContractEventBody, ScSymbol, ScVal},
    Address, Env, IntoVal, String, Symbol, TryFromVal, Vec,
};

struct Harness {
    env: Env,
    client: RegistrationContractClient<'static>,
}

fn setup() -> Harness {
    let env = Env::default();
    env.mock_all_auths();
    let admin = Address::generate(&env);
    let id = env.register(RegistrationContract, (admin,));
    let client = RegistrationContractClient::new(&env, &id);
    Harness { env, client }
}

fn register(h: &Harness, wallet: &Address) -> u64 {
    let vitals = PlayerVitals {
        age: 20,
        position: String::from_str(&h.env, "ST"),
        region: String::from_str(&h.env, "NG"),
        nationality: String::from_str(&h.env, "NG"),
    };
    let mut hashes = Vec::new(&h.env);
    hashes.push_back(String::from_str(
        &h.env,
        "QmYwAPJzv5CZsnA625s3Xf2nemtYgPpHdWEz79ojWnPbdG",
    ));
    h.client.register_player(wallet, &vitals, &hashes)
}

fn register_new(h: &Harness) -> (u64, Address) {
    let wallet = Address::generate(&h.env);
    (register(h, &wallet), wallet)
}

/// Player ids returned by `filter_players`, via the full-scan path
/// (`region = ""`) or the composite-index path (`region = "NG"`).
fn discover(h: &Harness, region: &str) -> std::vec::Vec<u64> {
    let res = h.client.filter_players(
        &String::from_str(&h.env, region),
        &String::from_str(&h.env, ""),
        &ProgressLevel::Unverified,
        &0,
        &50,
    );
    res.profiles.iter().map(|p| p.player_id).collect()
}

fn assert_discoverable(h: &Harness, id: u64, expected: bool) {
    for region in ["", "NG"] {
        assert_eq!(
            discover(h, region).contains(&id),
            expected,
            "filter_players(region={region:?}) discoverability of player {id}"
        );
    }
}

const EVENT_NAME: &str = "profile_visibility_changed";

/// Topics of every `profile_visibility_changed` event emitted by the last
/// invocation.
fn visibility_event_topics(h: &Harness) -> std::vec::Vec<std::vec::Vec<ScVal>> {
    let name = ScVal::Symbol(ScSymbol(EVENT_NAME.try_into().unwrap()));
    h.env
        .events()
        .all()
        .events()
        .iter()
        .filter_map(|e| match &e.body {
            ContractEventBody::V0(v0) if v0.topics.first() == Some(&name) => {
                Some(v0.topics.to_vec())
            }
            _ => None,
        })
        .collect()
}

fn visibility_events(h: &Harness) -> u32 {
    visibility_event_topics(h).len() as u32
}

#[test]
fn new_player_is_visible() {
    let h = setup();
    let (id, _) = register_new(&h);
    assert!(h.client.is_profile_visible(&id));
    assert!(!h.client.is_player_hidden(&id));
    assert_discoverable(&h, id, true);
}

#[test]
fn hide_and_unhide_round_trip() {
    let h = setup();
    let (id, _) = register_new(&h);
    let (other, _) = register_new(&h);

    h.client.set_profile_visibility(&id, &false);
    assert!(!h.client.is_profile_visible(&id));
    assert!(h.client.is_player_hidden(&id));
    assert_discoverable(&h, id, false);
    // Other players are unaffected.
    assert_discoverable(&h, other, true);
    // Direct lookups still work: hiding is a discovery control only.
    assert_eq!(h.client.get_player(&id).player_id, id);

    h.client.set_profile_visibility(&id, &true);
    assert!(h.client.is_profile_visible(&id));
    assert!(!h.client.is_player_hidden(&id));
    assert_discoverable(&h, id, true);
}

#[test]
fn hidden_players_do_not_count_toward_offset() {
    let h = setup();
    let (a, _) = register_new(&h);
    let (b, _) = register_new(&h);
    let (c, _) = register_new(&h);
    h.client.set_profile_visibility(&b, &false);

    let page1 = h.client.filter_players(
        &String::from_str(&h.env, ""),
        &String::from_str(&h.env, ""),
        &ProgressLevel::Unverified,
        &0,
        &1,
    );
    assert_eq!(page1.profiles.get(0).unwrap().player_id, a);
    let page2 = h.client.filter_players(
        &String::from_str(&h.env, ""),
        &String::from_str(&h.env, ""),
        &ProgressLevel::Unverified,
        &(page1.next_cursor as u32),
        &1,
    );
    assert_eq!(page2.profiles.get(0).unwrap().player_id, c);
    assert!(!page2.has_more);
}

#[test]
fn requires_player_wallet_auth() {
    let h = setup();
    let (id, wallet) = register_new(&h);
    h.client.set_profile_visibility(&id, &false);

    let auths = h.env.auths();
    assert_eq!(auths.len(), 1);
    let (addr, invocation) = &auths[0];
    assert_eq!(addr, &wallet);
    match &invocation.function {
        AuthorizedFunction::Contract((_, name, args)) => {
            assert_eq!(name, &Symbol::new(&h.env, "set_profile_visibility"));
            assert_eq!(args, &(id, false).into_val(&h.env));
        }
        _ => panic!("expected contract invocation"),
    }
}

#[test]
fn rejects_without_auth() {
    let h = setup();
    let (player_id, _) = register_new(&h);
    h.env.set_auths(&[]);
    assert!(h
        .client
        .try_set_profile_visibility(&player_id, &false)
        .is_err());
    assert!(!h.client.is_player_hidden(&player_id));
}

#[test]
fn unknown_player_is_not_found() {
    let h = setup();
    assert_eq!(
        h.client.try_set_profile_visibility(&999, &false),
        Err(Ok(ScoutChainError::PlayerNotFound))
    );
    assert!(!h.client.is_profile_visible(&999));
    assert!(!h.client.is_player_hidden(&999));
}

#[test]
fn blocked_while_paused() {
    let h = setup();
    let (id, _) = register_new(&h);
    h.client.pause_contract();
    assert_eq!(
        h.client.try_set_profile_visibility(&id, &false),
        Err(Ok(ScoutChainError::ContractPaused))
    );
}

#[test]
fn no_op_calls_emit_no_event() {
    let h = setup();
    let (id, _) = register_new(&h);

    // Already visible: no change, no event.
    h.client.set_profile_visibility(&id, &true);
    assert_eq!(visibility_events(&h), 0);

    h.client.set_profile_visibility(&id, &false);
    assert_eq!(visibility_events(&h), 1);

    // Already hidden: no change, no event.
    h.client.set_profile_visibility(&id, &false);
    assert_eq!(visibility_events(&h), 0);

    h.client.set_profile_visibility(&id, &true);
    assert_eq!(visibility_events(&h), 1);
}

#[test]
fn event_topics_carry_player_wallet() {
    let h = setup();
    let (id, wallet) = register_new(&h);
    h.client.set_profile_visibility(&id, &false);

    let topics = visibility_event_topics(&h);
    assert_eq!(topics.len(), 1);
    let wallet_xdr = ScVal::try_from_val(&h.env, &wallet.to_val()).unwrap();
    assert_eq!(topics[0].len(), 2);
    assert_eq!(topics[0][1], wallet_xdr);
}

// ── Interaction with admin deactivation ──────────────────────────────────────

#[test]
fn player_cannot_unhide_admin_deactivated_profile() {
    let h = setup();
    let (id, _) = register_new(&h);
    h.client.deactivate_player(&id);

    assert_eq!(
        h.client.try_set_profile_visibility(&id, &true),
        Err(Ok(ScoutChainError::PlayerDeactivated))
    );
    assert!(!h.client.is_profile_visible(&id));
    assert_discoverable(&h, id, false);
}

#[test]
fn player_can_hide_while_deactivated_and_stays_hidden_after_reactivation() {
    let h = setup();
    let (id, _) = register_new(&h);
    h.client.deactivate_player(&id);
    h.client.set_profile_visibility(&id, &false);

    // Admin reactivation does not override the player's own choice.
    h.client.reactivate_player(&id);
    assert!(h.client.is_player_hidden(&id));
    assert!(!h.client.is_profile_visible(&id));
    assert_discoverable(&h, id, false);

    h.client.set_profile_visibility(&id, &true);
    assert_discoverable(&h, id, true);
}

#[test]
fn hidden_player_deactivated_then_reactivated_stays_hidden() {
    let h = setup();
    let (id, _) = register_new(&h);
    h.client.set_profile_visibility(&id, &false);
    h.client.deactivate_player(&id);
    h.client.reactivate_player(&id);
    assert!(h.client.is_player_hidden(&id));
    assert_discoverable(&h, id, false);
}

#[test]
fn unhiding_does_not_clear_admin_deactivation() {
    let h = setup();
    let (id, _) = register_new(&h);
    h.client.set_profile_visibility(&id, &false);
    h.client.deactivate_player(&id);

    // Rejected, and the hidden flag is left untouched.
    assert!(h.client.try_set_profile_visibility(&id, &true).is_err());
    assert!(h.client.is_player_hidden(&id));
    assert!(h.client.is_player_deactivated(&id));
}

// ── Interaction with erasure ─────────────────────────────────────────────────

#[test]
fn cannot_unhide_while_erasure_pending() {
    let h = setup();
    let (id, _) = register_new(&h);
    h.client.set_profile_visibility(&id, &false);
    h.client.begin_erasure(&id);

    assert_eq!(
        h.client.try_set_profile_visibility(&id, &true),
        Err(Ok(ScoutChainError::PlayerDeactivated))
    );
    assert_discoverable(&h, id, false);
}

#[test]
fn deregister_clears_hidden_flag() {
    let h = setup();
    let (id, wallet) = register_new(&h);
    h.client.set_profile_visibility(&id, &false);
    h.client.begin_erasure(&id);
    h.client.deregister_player(&id);

    assert!(!h.client.is_player_hidden(&id));
    assert!(!h.client.is_profile_visible(&id));
    assert_eq!(
        h.client.try_set_profile_visibility(&id, &false),
        Err(Ok(ScoutChainError::PlayerNotFound))
    );

    // A fresh registration from the same wallet (new id) starts visible.
    // Step past the per-wallet registration cooldown first.
    let cooldown = h.client.get_reg_cooldown();
    h.env.ledger().with_mut(|l| l.timestamp += cooldown + 1);
    let new_id = register(&h, &wallet);
    assert_ne!(new_id, id);
    assert!(h.client.is_profile_visible(&new_id));
    assert_discoverable(&h, new_id, true);
}
