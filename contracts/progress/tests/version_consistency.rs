use scoutchain_progress::{ProgressContract, ProgressContractClient};
use soroban_sdk::{testutils::Address as _, Address, Env, String};

/// Current workspace version documented in docs/VERSIONING.md (no `v` prefix).
/// Update this literal in all four contracts' tests/version_consistency.rs files
/// together with Cargo.toml, docs/VERSIONING.md and CHANGELOG.md.
const DOCUMENTED_VERSION: &str = "2.0.0";

#[test]
fn test_version_consistency() {
    let env = Env::default();
    let admin = Address::generate(&env);
    let prog_id = env.register(ProgressContract, (admin,));
    let prog_client = ProgressContractClient::new(&env, &prog_id);

    let version = prog_client.version();

    assert_eq!(
        version,
        String::from_str(&env, DOCUMENTED_VERSION),
        "progress version() does not match the version documented in docs/VERSIONING.md / CHANGELOG.md"
    );
    assert_eq!(
        version,
        String::from_str(&env, env!("CARGO_PKG_VERSION")),
        "progress version() does not match workspace CARGO_PKG_VERSION"
    );
    assert!(!version.is_empty(), "version string is empty");
}
