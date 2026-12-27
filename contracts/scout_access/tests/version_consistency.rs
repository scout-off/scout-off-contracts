use scoutchain_scout_access::{FeeConfig, ScoutAccessContract, ScoutAccessContractClient};
use soroban_sdk::{testutils::Address as _, Address, Env, String};

/// Current workspace version documented in docs/VERSIONING.md (no `v` prefix).
/// Update this literal in all four contracts' tests/version_consistency.rs files
/// together with Cargo.toml, docs/VERSIONING.md and CHANGELOG.md.
const DOCUMENTED_VERSION: &str = "2.0.0";

#[test]
fn test_version_consistency() {
    let env = Env::default();
    let admin = Address::generate(&env);
    let xlm = env
        .register_stellar_asset_contract_v2(admin.clone())
        .address();
    let sa_id = env.register(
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
                pro_contact_limit: 10,
                trial_offer_escrow_stroops: 500_000,
                trial_offer_expiry_secs: 3_600,
            },
        ),
    );
    let sa_client = ScoutAccessContractClient::new(&env, &sa_id);

    let version = sa_client.version();

    assert_eq!(
        version,
        String::from_str(&env, DOCUMENTED_VERSION),
        "scout_access version() does not match the version documented in docs/VERSIONING.md / CHANGELOG.md"
    );
    assert_eq!(
        version,
        String::from_str(&env, env!("CARGO_PKG_VERSION")),
        "scout_access version() does not match workspace CARGO_PKG_VERSION"
    );
    assert!(!version.is_empty(), "version string is empty");
}
