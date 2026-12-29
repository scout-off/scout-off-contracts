# scout_access reference implementations

Not generated, not built, not published — these files exist purely as a
reference for the `scoutchain-backend` team and frontend integrators building
the scout onboarding, player-discovery and trial-offer flows.

| Example | Flow |
| --- | --- |
| [`subscribe.ts`](subscribe.ts) | `subscribe` + `pay_to_contact` (scout onboarding) |
| [`trialOffer.ts`](trialOffer.ts) | Elite trial offers: log → confirm, or expire/refund ([details](#trial-offer-flow-elite-scouts)) |

## Why this exists

The scout_access contract is the entry point for every paid scout interaction
on ScoutChain. Before a scout can contact players, log trial offers, or access
higher-level profiles, they must hold an active subscription. This directory
documents the exact TypeScript call pattern for that two-step flow:

1. **`subscribe`** — purchase a Basic, Pro, or Elite subscription. The XLM fee
   is transferred from the scout's wallet to the contract atomically.
2. **`pay_to_contact`** — pay a micro-fee to unlock a player's contact details.
   Requires an active Pro or Elite subscription (Basic scouts cannot call this).

Together these two calls represent the minimum working integration surface for
a scout-facing frontend or backend service.

## Files

- `subscribe.ts` — exports `subscribeScout()` and `payToContact()`. Both
  functions build and submit real Soroban transactions via
  `@scoutchain/bindings-scout-access`'s generated `Client` and return the
  Soroban transaction hash. Throws on RPC/simulation failure, on contract-level
  rejection (e.g. `SubscriptionDowngradeNotAllowed`, `ProContactLimitReached`),
  and on a non-`SUCCESS` confirmation status.
- `subscribe.integration.test.ts` — calls `subscribeScout()` followed by
  `payToContact()` against a live RPC endpoint with a funded scout wallet and
  a pre-existing player, then re-queries `get_subscription` and `has_contacted`
  on a fresh read-only client to confirm both operations landed on-chain. Skips
  automatically unless `INTEGRATION_RPC_URL`, `INTEGRATION_NETWORK`,
  `INTEGRATION_SECRET`, `INTEGRATION_TIER`, and `INTEGRATION_PLAYER_ID` are
  all set — see the file header for how to run it against testnet.

## Running the integration test

```bash
# Fund the scout wallet on testnet first if needed:
# curl "https://friendbot.stellar.org?addr=<PUBLIC_KEY>"

INTEGRATION_RPC_URL=https://soroban-testnet.stellar.org \
INTEGRATION_NETWORK=testnet \
INTEGRATION_SECRET=S... \
INTEGRATION_TIER=Pro \
INTEGRATION_PLAYER_ID=1 \
npx vitest run examples/subscribe.integration.test.ts
```

`INTEGRATION_SECRET` must be the secret key of a funded scout wallet. The
wallet needs enough XLM to cover the subscription fee (read from the contract's
`FeeConfig`) plus transaction fees. `INTEGRATION_TIER` must be one of `Basic`,
`Pro`, or `Elite`. The `pay_to_contact` step is automatically skipped when
`INTEGRATION_TIER=Basic`.

## Porting this into `scoutchain-backend`

1. Copy `subscribeScout()` into wherever the backend handles subscription
   purchases. Swap the `signTransaction` callback for whatever wallet/session
   signer the backend uses for scout-authorized writes.
2. Copy `payToContact()` into wherever the backend handles contact-unlock
   requests. Call `client.has_contacted(scout, player_id)` first if you want
   to guard against a redundant fee payment before presenting the signing
   prompt to the user.
3. To read the current fee before displaying it to the user, call
   `client.get_fee_config()` — it returns a `FeeConfig` with
   `basic_sub_stroops`, `pro_sub_stroops`, `elite_sub_stroops`, and
   `contact_fee_stroops` (all in stroops, where 1 XLM = 10,000,000 stroops).
4. The `SubscriptionTier` enum is a Soroban tagged-enum, represented in the
   generated TypeScript bindings as `{ Basic: {} }`, `{ Pro: {} }`, or
   `{ Elite: {} }`. Pass the matching object shape as the `tier` field when
   constructing the `subscribe` call.
5. Copy the integration test's shape into the backend's existing test harness,
   which should already have a funded scout signer and a player fixture to
   reuse instead of the env-var gating used here.

## Trial offer flow (Elite scouts)

The only scout_access flow that escrows XLM on a player's behalf and
cross-calls the progress contract (Level 2 → Level 3, EliteTier):

```
scout  → log_trial_offer(scout, player_id, details_hash)       → index (1-based)
player → confirm_trial_offer(player_wallet, player_id, index, nonce?)
         releases the escrow; progress advances the player one level
— or, if the player never confirms —
admin  → expire_trial_offers(limit)  after expires_at           → escrow refunded to scout
```

Prerequisites for `log_trial_offer`: an active **Elite** subscription, a scout
**verified** in registration, and a prior `pay_to_contact` for that player.

### Files

- [`trialOffer.ts`](trialOffer.ts) — `logTrialOffer()`, `confirmTrialOffer()`,
  `expireTrialOffers()`, `adminRefundTrialEscrow()`, `expireAndVerifyRefunds()`,
  and readers for `get_trial_offer`, `get_trial_escrow`,
  `get_trial_offers_page`, the fee terms, the player's level and an
  account's XLM balance. Every failure throws a `TrialOfferError` whose `.code`
  is the `ScoutAccessError` name (`TrialOfferRateLimited`,
  `TrialOffersDisabled`, …) or a client-side check (`NotPlayerOwner`,
  `TrialOfferExpired`, `InvalidTrialIndex`). Contract errors are detected from
  the simulation, before the wallet is asked to sign.
- [`trialOffer.integration.test.ts`](trialOffer.integration.test.ts) — runs
  both branches against the local sandbox in the `bindings-smoke-test` CI job.

### Pitfalls the example handles

1. **Indices are 1-based and per player.** Index 0 never exists.
   `get_trial_offers_page` is **newest first** and `offset` is a position in
   that order, so always confirm with `entry.index`, not the page position.
2. **Ownership is not checked on-chain.** `confirm_trial_offer` only requires
   `player_wallet` to sign; it does not check that the wallet owns
   `player_id`. `confirmTrialOffer()` checks registration's
   `get_player_id_by_wallet` before submitting.
3. **A late confirm does not fail.** After `expires_at`, `confirm_trial_offer`
   returns Ok, refunds the scout and leaves the level unchanged (an `Err` would
   roll the refund back). `confirmTrialOffer()` refuses an expired offer
   client-side (`TrialOfferExpired`) unless `allowLateRefund` is set, and
   reports `outcome: "confirmed" | "expired-refunded"` from the level before
   and after.
4. **No pending escrow means the offer is no longer actionable.** The contract
   reports `TrialOfferAlreadyConfirmed` (22) even for an offer that was
   refunded.
5. **Retries.** Pass the same `idempotencyNonce` when retrying after
   `ProgressCallFailed` (14).
6. **Contract error names.** Don't branch on the `Err` message from
   `AssembledTransaction.result`: depending on the SDK version it is the
   error's doc comment, keyed by a code shared with the embedded
   progress/registration client errors. The example maps `Error(Contract, #N)`
   through the generated `ScoutAccessError` table instead.
7. **The expiry sweep is head-first.** `expire_trial_offers` examines only the
   oldest ≤ 20 outstanding escrows per call and keeps unexpired ones in place,
   so an expired offer behind 20 live ones is not reached.
   `admin_refund_trial_escrow` refunds one specific escrow directly.

### Running the integration test

In CI, `scripts/seed-integration-fixtures.sh` creates a verified Elite scout
that has contacted two players, a trial player at `PerformanceMilestones`, and
exports them to `integration.env`. Locally, against a sandbox prepared the same
way (`scripts/setup-local.sh`, deploy, `scripts/initialize.sh local`,
`scripts/generate-bindings.sh local`, build):

```bash
bash scripts/seed-integration-fixtures.sh
set -a; source integration.env; set +a
cd bindings/scout_access && npx vitest run examples/trialOffer.integration.test.ts
```

It needs `INTEGRATION_RPC_URL`, `INTEGRATION_NETWORK`,
`INTEGRATION_ELITE_SCOUT_SECRET`, `INTEGRATION_ADMIN_SECRET`,
`INTEGRATION_TRIAL_PLAYER_ID`, `INTEGRATION_TRIAL_PLAYER_SECRET` and
`INTEGRATION_PLAYER_ID`, and skips otherwise. It needs freshly deployed
contracts: a scout may log one offer per player per 24h.

**What CI covers for expiry.** `trial_offer_expiry_secs` has a 1-hour on-chain
minimum and the sandbox cannot advance ledger time, so no offer expires during
a CI run. CI checks that `expire_trial_offers` leaves an unexpired escrow
alone, and that a refund returns exactly the escrowed XLM to the scout (via
`admin_refund_trial_escrow`, measured from the scout's ledger balance). To test
a real post-expiry sweep, set `INTEGRATION_EXPIRED_TRIAL=<player_id>:<index>`
to an offer whose expiry has passed (e.g. on testnet, an hour after logging it
with a 1-hour `trial_offer_expiry_secs`).

See `docs/CONTRACT_REFERENCE.md` for full parameter types and error codes.
