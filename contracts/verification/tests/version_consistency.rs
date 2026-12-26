use scoutchain_verification::{VerificationContract, VerificationContractClient};
use soroban_sdk::{testutils::Address as _, Address, Env, String};

/// Current workspace version documented in docs/VERSIONING.md (no `v` prefix).
/// Update this literal in all four contracts' tests/version_consistency.rs files
/// together with Cargo.toml, docs/VERSIONING.md and CHANGELOG.md.
const DOCUMENTED_VERSION: &str = "2.0.0";

#[test]
fn test_version_consistency() {
    let env = Env::default();
    let admin = Address::generate(&env);
    let ver_id = env.register(VerificationContract, (admin,));
    let ver_client = VerificationContractClient::new(&env, &ver_id);

    let version = ver_client.version();

    assert_eq!(
        version,
        String::from_str(&env, DOCUMENTED_VERSION),
        "verification version() does not match the version documented in docs/VERSIONING.md / CHANGELOG.md"
    );
    assert_eq!(
        version,
        String::from_str(&env, env!("CARGO_PKG_VERSION")),
        "verification version() does not match workspace CARGO_PKG_VERSION"
    );
    assert!(!version.is_empty(), "version string is empty");
}
