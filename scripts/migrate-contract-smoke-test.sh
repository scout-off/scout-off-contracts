#!/usr/bin/env bash
# ScoutChain — end-to-end smoke test for the address-migration tooling against
# a local Soroban sandbox, with a before/after state comparison.
#
# This mirrors the sandbox setup used by the `bindings-smoke-test` job in
# .github/workflows/contract-ci.yml (stellar/quickstart:testing (digest-pinned) docker
# container, a local network registration, and a funded CI identity) and then
# exercises the migration path this issue adds:
#
#   deploy OLD set -> seed a validator + a player -> migrate (deploy NEW set,
#   pause OLD, replay full supported state) -> compare OLD vs NEW state.
#
# It is intended as a MANUAL / optional command (it needs docker + the stellar
# CLI and pulls a container image), not a mandatory CI gate. Run it with:
#
#   ./scripts/migrate-contract-smoke-test.sh
#
# If docker or the stellar CLI is unavailable the script prints a SKIP notice
# and exits 0, so it is safe to invoke from environments that cannot stand up
# a sandbox.
#
set -euo pipefail

NETWORK="local"
CONTAINER="scoutchain-migrate-smoke"
RPC_URL="http://localhost:8000/soroban/rpc"
PASSPHRASE="Standalone Network ; February 2017"
# Fallback only — replaced below with the id of the native-asset SAC this
# script actually deploys onto the fresh local network.
XLM_TOKEN_ADDRESS="CBIELTK6YBZJU5UP2WWQEUCYKLPU6AUNZ2BQ4WWFEIE3USCIHMXQDAMA"
WORKDIR="$(mktemp -d)"

# ---------------------------------------------------------------------------
# Preflight — skip cleanly if we cannot run a sandbox here.
# ---------------------------------------------------------------------------
if ! command -v docker >/dev/null 2>&1; then
  echo "SKIP: docker not available — cannot start a local Soroban sandbox."
  exit 0
fi
if ! command -v stellar >/dev/null 2>&1; then
  echo "SKIP: stellar CLI not available — install it (see docs/CONTRIBUTING.md) to run this test."
  exit 0
fi
if ! command -v jq >/dev/null 2>&1; then
  echo "SKIP: jq not available — required for state comparison."
  exit 0
fi

cleanup() {
  echo "==> Cleaning up..."
  docker stop "$CONTAINER" >/dev/null 2>&1 || true
  docker rm "$CONTAINER" >/dev/null 2>&1 || true
  rm -rf "$WORKDIR" || true
}
trap cleanup EXIT

# ---------------------------------------------------------------------------
# 1. Start the local Soroban sandbox (same image as CI).
# ---------------------------------------------------------------------------
echo "==> Starting Soroban local sandbox ($CONTAINER)..."
docker rm -f "$CONTAINER" >/dev/null 2>&1 || true
# --limits unlimited: the stellar-core default Soroban resource ceilings are
# extremely low and reject the upload of verification's ~134 KB optimized WASM.
docker run -d --name "$CONTAINER" -p 8000:8000 stellar/quickstart:testing@sha256:66a19476f2ce2ed09c4dccf3f1af4d438209eee9ee05eb113a02dd926e2b03f5 --local --limits unlimited >/dev/null

echo "==> Waiting for Soroban RPC to be ready..."
LEDGER=0
for _ in $(seq 1 60); do
  LEDGER=$(curl -sf "$RPC_URL" -X POST -H 'Content-Type: application/json' \
    -d '{"jsonrpc":"2.0","id":1,"method":"getLatestLedger"}' 2>/dev/null \
    | jq -r '.result.sequence // 0' 2>/dev/null || echo 0)
  if [ "${LEDGER:-0}" -gt 0 ] 2>/dev/null; then
    echo "    RPC ready — ledger $LEDGER"
    break
  fi
  sleep 2
done
if [ "${LEDGER:-0}" -eq 0 ] 2>/dev/null; then
  echo "ERROR: Soroban RPC never became ready" >&2
  docker logs "$CONTAINER" || true
  exit 1
fi

# ---------------------------------------------------------------------------
# 2. Register the local network + fund identities.
# ---------------------------------------------------------------------------
echo "==> Registering local network with Stellar CLI..."
# `stellar network add` on a name that already exists is a no-op-ish success
# in current CLIs and errored on older ones; tolerate either.
stellar network add "$NETWORK" --rpc-url "$RPC_URL" --network-passphrase "$PASSPHRASE" \
  || true

echo "==> Generating + funding admin identity..."
stellar keys generate smoke-admin --network "$NETWORK" --overwrite >/dev/null 2>&1 \
  || stellar keys generate smoke-admin --network "$NETWORK" >/dev/null 2>&1 || true
for _ in $(seq 1 30); do
  stellar keys fund smoke-admin --network "$NETWORK" >/dev/null 2>&1 && break
  sleep 2
done
ADMIN_ADDRESS="$(stellar keys address smoke-admin)"
DEPLOYER_SECRET="$(stellar keys show smoke-admin)"

# Deploy the native-asset Stellar Asset Contract on this fresh local network
# and use its real id — scout_access.initialize probes the token with a
# read-only decimals() call, which fails against an id that was never
# actually deployed.
XLM_TOKEN_ADDRESS="$(stellar contract asset deploy \
  --asset native --source smoke-admin --network "$NETWORK" 2>/dev/null \
  || stellar contract id asset --asset native --network "$NETWORK")"
export ADMIN_ADDRESS DEPLOYER_SECRET XLM_TOKEN_ADDRESS

echo "==> Generating + funding a player identity (holds its own key — required"
echo "    because register_player uses wallet.require_auth())..."
stellar keys generate smoke-player --network "$NETWORK" --overwrite >/dev/null 2>&1 \
  || stellar keys generate smoke-player --network "$NETWORK" >/dev/null 2>&1 || true
for _ in $(seq 1 30); do
  stellar keys fund smoke-player --network "$NETWORK" >/dev/null 2>&1 && break
  sleep 2
done
PLAYER_ADDRESS="$(stellar keys address smoke-player)"

# ---------------------------------------------------------------------------
# 3. Build WASM + deploy the OLD contract set via the real scripts.
# ---------------------------------------------------------------------------
echo "==> Building WASM contracts..."
cargo build --workspace --target wasm32v1-none --release --locked

echo "==> Deploying OLD contract set (scripts/deploy.sh)..."
bash scripts/deploy.sh "$NETWORK"
bash scripts/initialize.sh "$NETWORK"

# Capture OLD ids.
OLD_VER_ID="$(grep -E '^VERIFICATION_CONTRACT_ID=' .env.contracts | cut -d= -f2-)"
OLD_REG_ID="$(grep -E '^REGISTRATION_CONTRACT_ID=' .env.contracts | cut -d= -f2-)"
OLD_PROGRESS_ID="$(grep -E '^PROGRESS_CONTRACT_ID=' .env.contracts | cut -d= -f2-)"
OLD_SCOUT_ACCESS_ID="$(grep -E '^SCOUT_ACCESS_CONTRACT_ID=' .env.contracts | cut -d= -f2-)"

# ---------------------------------------------------------------------------
# 4. Seed state on the OLD contracts: one validator + one player, plus
#    representative progress history, a verification milestone/dispute, and
#    scout_access subscription/contact/trial-offer/auto-renew state.
# ---------------------------------------------------------------------------
echo "==> Seeding a validator on the OLD verification contract (admin-signed)..."
stellar contract invoke --id "$OLD_VER_ID" --source smoke-admin --network "$NETWORK" \
  -- register_validator --wallet "$ADMIN_ADDRESS" --credentials "smoke-test-credentials-0001" \
  --affiliation "Smoke Test Academy" --specializations '[]'

echo "==> Seeding a player on the OLD registration contract (player-signed)..."
stellar contract invoke --id "$OLD_REG_ID" --source smoke-player --network "$NETWORK" \
  -- register_player \
  --wallet "$PLAYER_ADDRESS" \
  --vitals '{"age":21,"position":"ST","region":"EU","nationality":"NG"}' \
  --ipfs_hashes '["QmPK1s3pNYLi9ERiq3BDxKa4XosgWwFRQUydHUtz4YgpqB"]'

echo "==> Seeding progress history on the OLD progress contract..."
stellar contract invoke --id "$OLD_PROGRESS_ID" --source smoke-admin --network "$NETWORK" \
  -- set_player_level --player "$PLAYER_ADDRESS" --level 1
stellar contract invoke --id "$OLD_PROGRESS_ID" --source smoke-admin --network "$NETWORK" \
  -- advance_level --player "$PLAYER_ADDRESS" \
  --evidence_hash "0x$(printf 'a%.0s' $(seq 1 64))" --notes "smoke-test-advance-1"
stellar contract invoke --id "$OLD_PROGRESS_ID" --source smoke-admin --network "$NETWORK" \
  -- advance_level --player "$PLAYER_ADDRESS" \
  --evidence_hash "0x$(printf 'b%.0s' $(seq 1 64))" --notes "smoke-test-advance-2"

echo "==> Seeding a milestone + dispute on the OLD verification contract..."
stellar contract invoke --id "$OLD_VER_ID" --source smoke-admin --network "$NETWORK" \
  -- approve_milestone --validator "$ADMIN_ADDRESS" --player "$PLAYER_ADDRESS" \
  --milestone_id 1 --evidence_hash "0x$(printf 'c%.0s' $(seq 1 64))"
stellar contract invoke --id "$OLD_VER_ID" --source smoke-admin --network "$NETWORK" \
  -- open_dispute --player "$PLAYER_ADDRESS" --milestone_id 1 \
  --reason "smoke-test-dispute"

echo "==> Seeding scout_access state on the OLD scout_access contract..."
stellar contract invoke --id "$OLD_SCOUT_ACCESS_ID" --source smoke-admin --network "$NETWORK" \
  -- subscribe --scout "$ADMIN_ADDRESS" --tier 1
stellar contract invoke --id "$OLD_SCOUT_ACCESS_ID" --source smoke-admin --network "$NETWORK" \
  -- pay_to_contact --scout "$ADMIN_ADDRESS" --player "$PLAYER_ADDRESS" \
  --message "smoke-test-contact"
stellar contract invoke --id "$OLD_SCOUT_ACCESS_ID" --source smoke-admin --network "$NETWORK" \
  -- log_trial_offer --scout "$ADMIN_ADDRESS" --player "$PLAYER_ADDRESS" \
  --terms "smoke-test-trial-terms"
stellar contract invoke --id "$OLD_SCOUT_ACCESS_ID" --source smoke-admin --network "$NETWORK" \
  -- set_auto_renew --scout "$ADMIN_ADDRESS" --enabled true

# ---------------------------------------------------------------------------
# 5. BEFORE snapshot of OLD state.
# ---------------------------------------------------------------------------
echo "==> Capturing BEFORE state (old contracts)..."
BEFORE_VALIDATORS="$(stellar contract invoke --id "$OLD_VER_ID" --source smoke-admin --network "$NETWORK" -- get_validators | jq -S '.')"
BEFORE_PLAYER_COUNT="$(stellar contract invoke --id "$OLD_REG_ID" --source smoke-admin --network "$NETWORK" -- get_player_count | tr -dc '0-9')"
BEFORE_FILTER_IDS="$(stellar contract invoke --id "$OLD_REG_ID" --source smoke-admin --network "$NETWORK" -- filter_players --region EU --position ST --min_level Unverified --offset 0 --limit 50 | jq -S '[.profiles[].player_id]')"
BEFORE_PROGRESS_COUNT="$(stellar contract invoke --id "$OLD_PROGRESS_ID" --source smoke-admin --network "$NETWORK" -- get_history_count --player "$PLAYER_ADDRESS" | tr -dc '0-9')"
BEFORE_PROGRESS_ROOT="$(stellar contract invoke --id "$OLD_PROGRESS_ID" --source smoke-admin --network "$NETWORK" -- get_progress_root --player "$PLAYER_ADDRESS" | tr -d '"')"
BEFORE_MILESTONE="$(stellar contract invoke --id "$OLD_VER_ID" --source smoke-admin --network "$NETWORK" -- get_milestone --player "$PLAYER_ADDRESS" --milestone_id 1 | jq -S '.')"
BEFORE_DISPUTE="$(stellar contract invoke --id "$OLD_VER_ID" --source smoke-admin --network "$NETWORK" -- get_dispute --player "$PLAYER_ADDRESS" --milestone_id 1 | jq -S '.')"
BEFORE_SUBSCRIPTION="$(stellar contract invoke --id "$OLD_SCOUT_ACCESS_ID" --source smoke-admin --network "$NETWORK" -- get_subscription --scout "$ADMIN_ADDRESS" | jq -S '.')"
BEFORE_CONTACTS="$(stellar contract invoke --id "$OLD_SCOUT_ACCESS_ID" --source smoke-admin --network "$NETWORK" -- get_scout_contacts --scout "$ADMIN_ADDRESS" | jq -S '.')"
BEFORE_TRIAL_OFFERS="$(stellar contract invoke --id "$OLD_SCOUT_ACCESS_ID" --source smoke-admin --network "$NETWORK" -- get_scout_trial_offers --scout "$ADMIN_ADDRESS" | jq -S '.')"
BEFORE_AUTO_RENEW="$(stellar contract invoke --id "$OLD_SCOUT_ACCESS_ID" --source smoke-admin --network "$NETWORK" -- get_auto_renew --scout "$ADMIN_ADDRESS" | jq -S '.')"
echo "    OLD validators   : $BEFORE_VALIDATORS"
echo "    OLD player_count : $BEFORE_PLAYER_COUNT"
echo "    OLD filter ids   : $BEFORE_FILTER_IDS"
echo "    OLD progress cnt : $BEFORE_PROGRESS_COUNT"
echo "    OLD progress root: $BEFORE_PROGRESS_ROOT"
echo "    OLD milestone    : $BEFORE_MILESTONE"
echo "    OLD dispute      : $BEFORE_DISPUTE"
echo "    OLD subscription : $BEFORE_SUBSCRIPTION"
echo "    OLD contacts     : $BEFORE_CONTACTS"
echo "    OLD trial offers : $BEFORE_TRIAL_OFFERS"
echo "    OLD auto_renew   : $BEFORE_AUTO_RENEW"

# ---------------------------------------------------------------------------
# 6. Run the migration (non-interactive), then replay.
# ---------------------------------------------------------------------------
echo "==> Running migrate-contract.sh --yes (deploy NEW, pause OLD, replay)..."
bash scripts/migrate-contract.sh "$NETWORK" --yes

NEW_VER_ID="$(grep -E '^VERIFICATION_CONTRACT_ID=' .env.contracts | cut -d= -f2-)"
NEW_REG_ID="$(grep -E '^REGISTRATION_CONTRACT_ID=' .env.contracts | cut -d= -f2-)"
NEW_PROGRESS_ID="$(grep -E '^PROGRESS_CONTRACT_ID=' .env.contracts | cut -d= -f2-)"
NEW_SCOUT_ACCESS_ID="$(grep -E '^SCOUT_ACCESS_CONTRACT_ID=' .env.contracts | cut -d= -f2-)"

# ---------------------------------------------------------------------------
# 7. AFTER snapshot of NEW state + comparison.
# ---------------------------------------------------------------------------
echo "==> Capturing AFTER state (new contracts)..."
AFTER_VALIDATORS="$(stellar contract invoke --id "$NEW_VER_ID" --source smoke-admin --network "$NETWORK" -- get_validators | jq -S '.')"
AFTER_PLAYER_COUNT="$(stellar contract invoke --id "$NEW_REG_ID" --source smoke-admin --network "$NETWORK" -- get_player_count | tr -dc '0-9')"
AFTER_FILTER_IDS="$(stellar contract invoke --id "$NEW_REG_ID" --source smoke-admin --network "$NETWORK" -- filter_players --region EU --position ST --min_level Unverified --offset 0 --limit 50 | jq -S '[.profiles[].player_id]')"
AFTER_PROGRESS_COUNT="$(stellar contract invoke --id "$NEW_PROGRESS_ID" --source smoke-admin --network "$NETWORK" -- get_history_count --player "$PLAYER_ADDRESS" | tr -dc '0-9')"
AFTER_PROGRESS_ROOT="$(stellar contract invoke --id "$NEW_PROGRESS_ID" --source smoke-admin --network "$NETWORK" -- get_progress_root --player "$PLAYER_ADDRESS" | tr -d '"')"
AFTER_MILESTONE="$(stellar contract invoke --id "$NEW_VER_ID" --source smoke-admin --network "$NETWORK" -- get_milestone --player "$PLAYER_ADDRESS" --milestone_id 1 | jq -S '.')"
AFTER_DISPUTE="$(stellar contract invoke --id "$NEW_VER_ID" --source smoke-admin --network "$NETWORK" -- get_dispute --player "$PLAYER_ADDRESS" --milestone_id 1 | jq -S '.')"
AFTER_SUBSCRIPTION="$(stellar contract invoke --id "$NEW_SCOUT_ACCESS_ID" --source smoke-admin --network "$NETWORK" -- get_subscription --scout "$ADMIN_ADDRESS" | jq -S '.')"
AFTER_CONTACTS="$(stellar contract invoke --id "$NEW_SCOUT_ACCESS_ID" --source smoke-admin --network "$NETWORK" -- get_scout_contacts --scout "$ADMIN_ADDRESS" | jq -S '.')"
AFTER_TRIAL_OFFERS="$(stellar contract invoke --id "$NEW_SCOUT_ACCESS_ID" --source smoke-admin --network "$NETWORK" -- get_scout_trial_offers --scout "$ADMIN_ADDRESS" | jq -S '.')"
AFTER_AUTO_RENEW="$(stellar contract invoke --id "$NEW_SCOUT_ACCESS_ID" --source smoke-admin --network "$NETWORK" -- get_auto_renew --scout "$ADMIN_ADDRESS" | jq -S '.')"
echo "    NEW validators   : $AFTER_VALIDATORS"
echo "    NEW player_count : $AFTER_PLAYER_COUNT"
echo "    NEW filter ids   : $AFTER_FILTER_IDS"
echo "    NEW progress cnt : $AFTER_PROGRESS_COUNT"
echo "    NEW progress root: $AFTER_PROGRESS_ROOT"
echo "    NEW milestone    : $AFTER_MILESTONE"
echo "    NEW dispute      : $AFTER_DISPUTE"
echo "    NEW subscription : $AFTER_SUBSCRIPTION"
echo "    NEW contacts     : $AFTER_CONTACTS"
echo "    NEW trial offers : $AFTER_TRIAL_OFFERS"
echo "    NEW auto_renew   : $AFTER_AUTO_RENEW"

echo ""
echo "=========================================================================="
echo "  BEFORE / AFTER comparison"
echo "=========================================================================="
FAIL=0

# Validators must be replayed exactly (set equality, order-independent).
if [ "$BEFORE_VALIDATORS" = "$AFTER_VALIDATORS" ]; then
  echo "  PASS: validators replayed onto the new contract identically."
else
  echo "  FAIL: validator set differs after migration."
  echo "        before=$BEFORE_VALIDATORS"
  echo "        after =$AFTER_VALIDATORS"
  FAIL=1
fi

# Players must be replayed with their stable IDs and payloads.
if [ "${AFTER_PLAYER_COUNT:-0}" -eq "${BEFORE_PLAYER_COUNT:-0}" ]; then
  echo "  PASS: player count preserved across migration."
else
  echo "  FAIL: player count changed (before=${BEFORE_PLAYER_COUNT:-0}, after=${AFTER_PLAYER_COUNT:-0})."
  FAIL=1
fi

# The sharded level+region index must be rebuilt from the old export, so
# filter_players on the NEW contract returns the exact same player IDs.
if [ "$BEFORE_FILTER_IDS" = "$AFTER_FILTER_IDS" ]; then
  echo "  PASS: sharded PlayersByLevelRegion index rebuilt from old export."
else
  echo "  FAIL: filter_players results differ after sharded-index replay."
  echo "        before=$BEFORE_FILTER_IDS"
  echo "        after =$AFTER_FILTER_IDS"
  FAIL=1
fi

# Progress history must be replayed with identical count and Merkle root.
if [ "${AFTER_PROGRESS_COUNT:-0}" -eq "${BEFORE_PROGRESS_COUNT:-0}" ]; then
  echo "  PASS: progress history count preserved across migration."
else
  echo "  FAIL: progress history count changed (before=${BEFORE_PROGRESS_COUNT:-0}, after=${AFTER_PROGRESS_COUNT:-0})."
  FAIL=1
fi
if [ -n "$BEFORE_PROGRESS_ROOT" ] && [ "$BEFORE_PROGRESS_ROOT" = "$AFTER_PROGRESS_ROOT" ]; then
  echo "  PASS: progress Merkle root identical after replay."
else
  echo "  FAIL: progress Merkle root differs after migration."
  echo "        before=$BEFORE_PROGRESS_ROOT"
  echo "        after =$AFTER_PROGRESS_ROOT"
  FAIL=1
fi

# Milestone + dispute records must be byte-identical.
if [ "$BEFORE_MILESTONE" = "$AFTER_MILESTONE" ]; then
  echo "  PASS: milestone record replayed identically."
else
  echo "  FAIL: milestone record differs after migration."
  echo "        before=$BEFORE_MILESTONE"
  echo "        after =$AFTER_MILESTONE"
  FAIL=1
fi
if [ "$BEFORE_DISPUTE" = "$AFTER_DISPUTE" ]; then
  echo "  PASS: dispute record replayed identically."
else
  echo "  FAIL: dispute record differs after migration."
  echo "        before=$BEFORE_DISPUTE"
  echo "        after =$AFTER_DISPUTE"
  FAIL=1
fi

# scout_access categories must be byte-identical.
if [ "$BEFORE_SUBSCRIPTION" = "$AFTER_SUBSCRIPTION" ]; then
  echo "  PASS: subscription replayed identically."
else
  echo "  FAIL: subscription differs after migration."
  echo "        before=$BEFORE_SUBSCRIPTION"
  echo "        after =$AFTER_SUBSCRIPTION"
  FAIL=1
fi
if [ "$BEFORE_CONTACTS" = "$AFTER_CONTACTS" ]; then
  echo "  PASS: contact records replayed identically."
else
  echo "  FAIL: contact records differ after migration."
  echo "        before=$BEFORE_CONTACTS"
  echo "        after =$AFTER_CONTACTS"
  FAIL=1
fi
if [ "$BEFORE_TRIAL_OFFERS" = "$AFTER_TRIAL_OFFERS" ]; then
  echo "  PASS: trial offers replayed identically."
else
  echo "  FAIL: trial offers differ after migration."
  echo "        before=$BEFORE_TRIAL_OFFERS"
  echo "        after =$AFTER_TRIAL_OFFERS"
  FAIL=1
fi
if [ "$BEFORE_AUTO_RENEW" = "$AFTER_AUTO_RENEW" ]; then
  echo "  PASS: auto-renew flag replayed identically."
else
  echo "  FAIL: auto-renew flag differs after migration."
  echo "        before=$BEFORE_AUTO_RENEW"
  echo "        after =$AFTER_AUTO_RENEW"
  FAIL=1
fi

# The player must still be exported so the replay is auditable.
LATEST_PLAYER_EXPORT="$(find migration-export -name 'players-*.json' -type f 2>/dev/null | sort | tail -1 || true)"
if [ -n "$LATEST_PLAYER_EXPORT" ]; then
  EXPORTED_COUNT="$(jq 'length' "$LATEST_PLAYER_EXPORT" 2>/dev/null || echo 0)"
  if [ "${EXPORTED_COUNT:-0}" -ge 1 ]; then
    echo "  PASS: $EXPORTED_COUNT player(s) exported to $LATEST_PLAYER_EXPORT."
  else
    echo "  FAIL: player export $LATEST_PLAYER_EXPORT is empty."
    FAIL=1
  fi
else
  echo "  FAIL: no player export file was produced under migration-export/."
  FAIL=1
fi

echo "=========================================================================="
if [ "$FAIL" -ne 0 ]; then
  echo "SMOKE TEST FAILED — see comparison above."
  exit 1
fi
echo "SMOKE TEST PASSED — migration tooling behaves as designed."
