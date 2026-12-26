#!/usr/bin/env bash
# seed-integration-fixtures.sh — create the minimum fixtures the bindings
# example integration tests need (players, a validator, scouts incl. a verified
# Elite scout for the trial-offer example) on the local sandbox and write
# INTEGRATION_* variables to ${INTEGRATION_ENV_FILE:-integration.env}.
#
# Requires: .env.contracts (from deploy.sh), a running quickstart sandbox,
# and the ci-deployer identity (STELLAR_SOURCE_ACCOUNT, default ci-deployer).
set -euo pipefail

RPC_URL="${INTEGRATION_RPC_URL:-http://localhost:8000/soroban/rpc}"
FRIENDBOT_URL="${FRIENDBOT_URL:-http://localhost:8000/friendbot}"
DEPLOYER="${STELLAR_SOURCE_ACCOUNT:-ci-deployer}"
OUT="${INTEGRATION_ENV_FILE:-integration.env}"
NETWORK_ARGS=(--rpc-url "$RPC_URL" --network-passphrase "${NETWORK_PASSPHRASE:-Standalone Network ; February 2017}")

[[ -f .env.contracts ]] || { echo "ERROR: .env.contracts not found" >&2; exit 1; }
# shellcheck source=/dev/null
source .env.contracts

for name in it-player it-scout it-validator it-elite-scout it-trial-player; do
  stellar keys show "$name" &>/dev/null || stellar keys generate "$name"
  curl -sf "$FRIENDBOT_URL?addr=$(stellar keys address "$name")" >/dev/null || true
done
sleep 5

PLAYER_ADDRESS="$(stellar keys address it-player)"
SCOUT_ADDRESS="$(stellar keys address it-scout)"
VALIDATOR_ADDRESS="$(stellar keys address it-validator)"

invoke() { stellar contract invoke "${NETWORK_ARGS[@]}" "$@"; }

invoke --id "$VERIFICATION_CONTRACT_ID" --source "$DEPLOYER" -- register_validator \
  --wallet "$VALIDATOR_ADDRESS" --credentials "CI Validator" --affiliation "CI Academy" \
  --specializations '["ST"]' >&2

PLAYER_ID="$(invoke --id "$REGISTRATION_CONTRACT_ID" --source it-player -- register_player \
  --wallet "$PLAYER_ADDRESS" \
  --vitals '{"age":19,"position":"ST","region":"GH","nationality":"GH"}' \
  --ipfs_hashes '["QmTestHighLight1x11111111111111111111111111111","QmTestPhoto1x111111111111111111111111111111111"]' | tr -d '"[:space:]')"

invoke --id "$REGISTRATION_CONTRACT_ID" --source it-scout -- register_scout \
  --wallet "$SCOUT_ADDRESS" --region "GB" >&2

# One approved milestone advances the player's level via progress.advance_level,
# so the progress bindings test has non-empty history to read. Evidence hashes
# must be real CIDs (validate_cid): this is a well-known CIDv0.
EVIDENCE_HASH="QmYwAPJzv5CZsnA625s3Xf2nemtYgPpHdWEz79ojWnPbdG"
invoke --id "$VERIFICATION_CONTRACT_ID" --source it-validator -- approve_milestone \
  --validator_wallet "$VALIDATOR_ADDRESS" --player_id "$PLAYER_ID" \
  --description "CI seeded milestone" --evidence_hash "$EVIDENCE_HASH" >&2

# ---------------------------------------------------------------------------
# Trial-offer fixtures (bindings/scout_access/examples/trialOffer.ts).
#
# log_trial_offer needs a *verified* scout with an *Elite* subscription who has
# already paid to contact the player. A separate scout is used so the Basic
# subscribe example (it-scout) is unaffected: subscribe enforces a 1h
# re-subscribe interval and forbids downgrades.
# ---------------------------------------------------------------------------
ELITE_SCOUT_ADDRESS="$(stellar keys address it-elite-scout)"
TRIAL_PLAYER_ADDRESS="$(stellar keys address it-trial-player)"

ELITE_SCOUT_ID="$(invoke --id "$REGISTRATION_CONTRACT_ID" --source it-elite-scout -- register_scout \
  --wallet "$ELITE_SCOUT_ADDRESS" --region "GB" | tr -d '"[:space:]')"
invoke --id "$REGISTRATION_CONTRACT_ID" --source "$DEPLOYER" -- verify_scout \
  --scout_id "$ELITE_SCOUT_ID" >&2
invoke --id "$SCOUT_ACCESS_CONTRACT_ID" --source it-elite-scout -- subscribe \
  --scout "$ELITE_SCOUT_ADDRESS" --tier Elite >&2

# A dedicated trial player, pre-advanced to PerformanceMilestones (two
# approved milestones), so confirming a trial offer moves it to EliteTier.
# confirm_trial_offer passes the trial index to progress as milestone_ref,
# which must be <= the player's milestone count — two milestones also leave
# headroom for re-runs. CIDs are distinct from every other seeded evidence.
TRIAL_PLAYER_ID="$(invoke --id "$REGISTRATION_CONTRACT_ID" --source it-trial-player -- register_player \
  --wallet "$TRIAL_PLAYER_ADDRESS" \
  --vitals '{"age":20,"position":"CM","region":"GH","nationality":"GH"}' \
  --ipfs_hashes '["QmTestHighLight2x11111111111111111111111111111","QmTestPhoto2x111111111111111111111111111111111"]' | tr -d '"[:space:]')"
for cid in QmT78zSuBmuS4z925WZfrqQ1qHaJ56DQaTfyMUF7F8ff5o QmbWqxBEKC3P8tqsKc98xmWNzrzDtRLMiMPL8wBuTGsMnR; do
  invoke --id "$VERIFICATION_CONTRACT_ID" --source it-validator -- approve_milestone \
    --validator_wallet "$VALIDATOR_ADDRESS" --player_id "$TRIAL_PLAYER_ID" \
    --description "CI seeded trial-player milestone" --evidence_hash "$cid" >&2
done

# Contact both players: the trial player (confirm branch) and the default
# player (escrow/refund branch). A scout may only log one offer per player per
# 24h, so the two branches need two different players.
for pid in "$TRIAL_PLAYER_ID" "$PLAYER_ID"; do
  invoke --id "$SCOUT_ACCESS_CONTRACT_ID" --source it-elite-scout -- pay_to_contact \
    --scout "$ELITE_SCOUT_ADDRESS" --player_id "$pid" >&2
done

{
  echo "INTEGRATION_RPC_URL=$RPC_URL"
  echo "INTEGRATION_NETWORK=local"
  echo "INTEGRATION_PLAYER_ID=$PLAYER_ID"
  echo "INTEGRATION_SECRET=$(stellar keys show it-player)"
  echo "INTEGRATION_SCOUT_SECRET=$(stellar keys show it-scout)"
  echo "INTEGRATION_VALIDATOR_SECRET=$(stellar keys show it-validator)"
  echo "INTEGRATION_TIER=Basic"
  # A different CID from the seeded milestone: evidence must be unique per player.
  echo "INTEGRATION_EVIDENCE_HASH=QmUNLLsPACCz1vLxQVkXqqLX5R1X345qqfHbsf67hvA3Nn"
  # Trial-offer example: Elite scout, trial player, and the scout_access admin
  # (expire_trial_offers / admin_refund_trial_escrow are admin-only). The
  # admin is the throwaway sandbox deployer; never point this at a real admin.
  echo "INTEGRATION_ELITE_SCOUT_SECRET=$(stellar keys show it-elite-scout)"
  echo "INTEGRATION_TRIAL_PLAYER_ID=$TRIAL_PLAYER_ID"
  echo "INTEGRATION_TRIAL_PLAYER_SECRET=$(stellar keys show it-trial-player)"
  echo "INTEGRATION_ADMIN_SECRET=$(stellar keys show "$DEPLOYER")"
} > "$OUT"
echo "==> Fixtures written to $OUT (player_id=$PLAYER_ID)"
