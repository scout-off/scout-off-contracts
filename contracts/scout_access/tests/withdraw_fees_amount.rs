//! Tests for partial fee withdrawal: `withdraw_fees_amount(to, amount)`.
//!
//! Covers:
//! - Withdrawing any amount in `1..=AccumulatedFees` (both boundaries)
//! - Rejecting zero, negative and excessive amounts with no state change
//! - Rejecting non-admin callers
//! - Rejecting the contract's own address as the recipient (both entrypoints)
//! - `withdraw_fees` still withdrawing everything, including after a partial
//! - The `fees_withdrawn` event payload (`amount` and `remaining`)
//! - Solvency: the contract's token balance always covers `AccumulatedFees`

mod common;

use scoutchain_scout_access::{
    events::FeesWithdrawn, FeeConfig, ScoutAccessContract, ScoutAccessContractClient,
    ScoutAccessError, SubscriptionTier,
};
use soroban_sdk::{
    testutils::{Address as _, Events, Ledger, MockAuth, MockAuthInvoke},
    token::{StellarAssetClient, TokenClient},
    vec, Address, Env, IntoVal,
};

const BASIC_SUB: i128 = 1_000_000;
const SCOUTS: i128 = 3;
const TOTAL_FEES: i128 = BASIC_SUB * SCOUTS;

fn default_fees() -> FeeConfig {
    FeeConfig {
        contact_fee_stroops: 100_000,
        basic_sub_stroops: BASIC_SUB,
        pro_sub_stroops: 3_000_000,
        elite_sub_stroops: 7_000_000,
        sub_duration_secs: 30 * 24 * 60 * 60,
        pro_contact_limit: 10,
        trial_offer_escrow_stroops: 500_000,
        trial_offer_expiry_secs: 3_600,
    }
}

struct Harness {
    env: Env,
    admin: Address,
    contract_id: Address,
    token: TokenClient<'static>,
    client: ScoutAccessContractClient<'static>,
}

/// Deploys scout_access and has `SCOUTS` scouts take a Basic subscription so
/// `AccumulatedFees == TOTAL_FEES`.
fn setup() -> Harness {
    let env = Env::default();
    env.mock_all_auths();
    env.ledger().with_mut(|l| l.timestamp = 1_000_000);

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

    let minter = StellarAssetClient::new(&env, &xlm);
    for _ in 0..SCOUTS {
        let scout = Address::generate(&env);
        minter.mint(&scout, &10_000_000);
        client.subscribe(&scout, &SubscriptionTier::Basic);
    }
    assert_eq!(client.get_accumulated_fees(), TOTAL_FEES);

    Harness {
        token: TokenClient::new(&env, &xlm),
        env,
        admin,
        contract_id,
        client,
    }
}

/// The contract must always hold at least `AccumulatedFees` in tokens.
fn assert_solvent(h: &Harness) {
    let balance = h.token.balance(&h.contract_id);
    let accumulated = h.client.get_accumulated_fees();
    assert!(
        balance >= accumulated,
        "insolvent: contract balance {balance} < AccumulatedFees {accumulated}"
    );
}

// ─────────────────────────────────────────────────────────────────────────────
// Successful withdrawals
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn withdraws_exact_amount_and_keeps_remainder() {
    let h = setup();
    let to = Address::generate(&h.env);
    let contract_before = h.token.balance(&h.contract_id);

    let withdrawn = h.client.withdraw_fees_amount(&to, &1_250_000);

    assert_eq!(withdrawn, 1_250_000);
    assert_eq!(h.client.get_accumulated_fees(), TOTAL_FEES - 1_250_000);
    assert_eq!(h.token.balance(&to), 1_250_000);
    assert_eq!(h.token.balance(&h.contract_id), contract_before - 1_250_000);
    assert_solvent(&h);
}

#[test]
fn lower_boundary_one_stroop() {
    let h = setup();
    let to = Address::generate(&h.env);

    assert_eq!(h.client.withdraw_fees_amount(&to, &1), 1);
    assert_eq!(h.client.get_accumulated_fees(), TOTAL_FEES - 1);
    assert_eq!(h.token.balance(&to), 1);
    assert_solvent(&h);
}

#[test]
fn upper_boundary_full_balance() {
    let h = setup();
    let to = Address::generate(&h.env);

    assert_eq!(h.client.withdraw_fees_amount(&to, &TOTAL_FEES), TOTAL_FEES);
    assert_eq!(h.client.get_accumulated_fees(), 0);
    assert_eq!(h.token.balance(&to), TOTAL_FEES);
    assert_eq!(
        h.client.try_withdraw_fees_amount(&to, &1),
        Err(Ok(ScoutAccessError::NoFeesToWithdraw))
    );
    assert_solvent(&h);
}

#[test]
fn successive_partials_split_between_wallets() {
    let h = setup();
    let ops = Address::generate(&h.env);
    let reserve = Address::generate(&h.env);

    h.client.withdraw_fees_amount(&ops, &700_000);
    assert_solvent(&h);
    h.client.withdraw_fees_amount(&reserve, &1_300_000);
    assert_solvent(&h);

    assert_eq!(h.token.balance(&ops), 700_000);
    assert_eq!(h.token.balance(&reserve), 1_300_000);
    assert_eq!(h.client.get_accumulated_fees(), TOTAL_FEES - 2_000_000);

    // `withdraw_fees` still means "withdraw everything that is left".
    let rest = h.client.withdraw_fees(&ops);
    assert_eq!(rest, TOTAL_FEES - 2_000_000);
    assert_eq!(h.client.get_accumulated_fees(), 0);
    assert_eq!(h.token.balance(&ops), 700_000 + rest);
    assert_solvent(&h);
}

// ─────────────────────────────────────────────────────────────────────────────
// Rejections — every one must leave state untouched
// ─────────────────────────────────────────────────────────────────────────────

fn assert_rejected_without_effect(h: &Harness, to: &Address, amount: i128, err: ScoutAccessError) {
    let contract_before = h.token.balance(&h.contract_id);
    assert_eq!(
        h.client.try_withdraw_fees_amount(to, &amount),
        Err(Ok(err)),
        "amount {amount}"
    );
    assert_eq!(h.client.get_accumulated_fees(), TOTAL_FEES);
    assert_eq!(h.token.balance(&h.contract_id), contract_before);
    assert_solvent(h);
}

#[test]
fn rejects_zero_amount() {
    let h = setup();
    let to = Address::generate(&h.env);
    assert_rejected_without_effect(&h, &to, 0, ScoutAccessError::InvalidInput);
}

#[test]
fn rejects_negative_amounts() {
    let h = setup();
    let to = Address::generate(&h.env);
    assert_rejected_without_effect(&h, &to, -1, ScoutAccessError::InvalidInput);
    assert_rejected_without_effect(&h, &to, i128::MIN, ScoutAccessError::InvalidInput);
}

#[test]
fn rejects_amount_above_balance() {
    let h = setup();
    let to = Address::generate(&h.env);
    assert_rejected_without_effect(&h, &to, TOTAL_FEES + 1, ScoutAccessError::NoFeesToWithdraw);
    assert_rejected_without_effect(&h, &to, i128::MAX, ScoutAccessError::NoFeesToWithdraw);
    assert_eq!(h.token.balance(&to), 0);
}

#[test]
fn rejects_any_amount_when_no_fees_accumulated() {
    let env = Env::default();
    env.mock_all_auths();
    let admin = Address::generate(&env);
    let xlm = env
        .register_stellar_asset_contract_v2(admin.clone())
        .address();
    let contract_id = env.register(ScoutAccessContract, (admin, xlm, default_fees()));
    let client = ScoutAccessContractClient::new(&env, &contract_id);

    let to = Address::generate(&env);
    assert_eq!(
        client.try_withdraw_fees_amount(&to, &1),
        Err(Ok(ScoutAccessError::NoFeesToWithdraw))
    );
}

#[test]
fn rejects_contract_itself_as_recipient() {
    let h = setup();
    let me = h.contract_id.clone();
    assert_rejected_without_effect(&h, &me, 1, ScoutAccessError::InvalidInput);
    assert_eq!(
        h.client.try_withdraw_fees(&me),
        Err(Ok(ScoutAccessError::InvalidInput))
    );
    assert_eq!(h.client.get_accumulated_fees(), TOTAL_FEES);
}

#[test]
fn rejects_non_admin_caller() {
    let h = setup();
    let attacker = Address::generate(&h.env);
    let contract_before = h.token.balance(&h.contract_id);

    // Only the attacker's signature is available; the admin's is not.
    let result = h
        .client
        .mock_auths(&[MockAuth {
            address: &attacker,
            invoke: &MockAuthInvoke {
                contract: &h.contract_id,
                fn_name: "withdraw_fees_amount",
                args: vec![
                    &h.env,
                    attacker.clone().into_val(&h.env),
                    1_000i128.into_val(&h.env),
                ],
                sub_invokes: &[],
            },
        }])
        .try_withdraw_fees_amount(&attacker, &1_000);
    assert!(result.is_err(), "non-admin withdrawal must fail");

    h.env.mock_all_auths();
    assert_eq!(h.client.get_accumulated_fees(), TOTAL_FEES);
    assert_eq!(h.token.balance(&h.contract_id), contract_before);
    assert_eq!(h.token.balance(&attacker), 0);
}

#[test]
fn requires_admin_auth_for_exact_arguments() {
    let h = setup();
    let to = Address::generate(&h.env);
    h.client.withdraw_fees_amount(&to, &42);

    let auths = h.env.auths();
    assert_eq!(auths.len(), 1);
    assert_eq!(auths[0].0, h.admin);
}

// ─────────────────────────────────────────────────────────────────────────────
// Event payload
// ─────────────────────────────────────────────────────────────────────────────

fn expected_event(h: &Harness, to: &Address, amount: i128, remaining: i128) -> FeesWithdrawn {
    FeesWithdrawn {
        admin: h.admin.clone(),
        to: to.clone(),
        amount,
        remaining,
        timestamp: h.env.ledger().timestamp(),
    }
}

fn assert_only_event_is(h: &Harness, e: FeesWithdrawn) {
    // `events().all()` reflects only the most recent invocation; the token
    // transfer event belongs to the token contract and is filtered out.
    assert_eq!(
        h.env.events().all().filter_by_contract(&h.contract_id),
        vec![
            &h.env,
            (
                h.contract_id.clone(),
                soroban_sdk::events::Event::topics(&e, &h.env),
                soroban_sdk::events::Event::data(&e, &h.env),
            ),
        ]
    );
}

#[test]
fn partial_withdrawal_event_reports_amount_and_remaining() {
    let h = setup();
    let to = Address::generate(&h.env);
    h.client.withdraw_fees_amount(&to, &400_000);
    assert_only_event_is(&h, expected_event(&h, &to, 400_000, TOTAL_FEES - 400_000));
}

#[test]
fn full_withdrawal_event_reports_zero_remaining() {
    let h = setup();
    let to = Address::generate(&h.env);
    h.client.withdraw_fees(&to);
    assert_only_event_is(&h, expected_event(&h, &to, TOTAL_FEES, 0));
}
