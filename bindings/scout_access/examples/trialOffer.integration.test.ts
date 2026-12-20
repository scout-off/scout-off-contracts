/**
 * Integration test for the trial-offer reference implementation (trialOffer.ts).
 *
 * Runs in the `bindings-smoke-test` CI job against the local quickstart
 * sandbox, using fixtures from scripts/seed-integration-fixtures.sh:
 *   - a verified Elite scout that has paid to contact both players
 *   - a trial player at PerformanceMilestones (two approved milestones)
 *   - the default seeded player, for the escrow/refund branch
 *   - the scout_access admin (throwaway sandbox deployer)
 *
 * Skips automatically unless all of these are set:
 *   INTEGRATION_RPC_URL, INTEGRATION_NETWORK,
 *   INTEGRATION_ELITE_SCOUT_SECRET, INTEGRATION_ADMIN_SECRET,
 *   INTEGRATION_TRIAL_PLAYER_ID, INTEGRATION_TRIAL_PLAYER_SECRET,
 *   INTEGRATION_PLAYER_ID
 *
 * Expiry: `trial_offer_expiry_secs` has a 1-hour on-chain floor and the
 * sandbox cannot fast-forward ledger time, so a real expiry cannot happen
 * inside a CI run. The refund branch is therefore exercised as:
 *   1. expire_trial_offers leaves a live (unexpired) escrow alone, and
 *   2. admin_refund_trial_escrow returns exactly the escrow to the scout,
 *      verified against the scout's on-ledger XLM balance.
 * The genuine post-expiry sweep is covered by the opt-in block at the bottom:
 * set INTEGRATION_EXPIRED_TRIAL="<player_id>:<index>" to an offer whose
 * expires_at has passed (e.g. on testnet, an hour+ after logging it with a
 * 1-hour expiry).
 *
 * Fresh sandbox only: an Elite scout may log one offer per player per 24h, so
 * re-running against the same sandbox fails at the first log_trial_offer.
 */
import { describe, it, expect, beforeAll } from "vitest";
import { Keypair, TransactionBuilder } from "@stellar/stellar-sdk";
import { Client as ScoutAccessClient, networks } from "@scoutchain/bindings-scout-access";
import {
  TrialOfferError,
  adminRefundTrialEscrow,
  confirmTrialOffer,
  expireAndVerifyRefunds,
  getPlayerLevel,
  getTrialEscrow,
  getTrialFeeTerms,
  getTrialOffer,
  getTrialOffersPage,
  getXlmBalance,
  logTrialOffer,
  type Connection,
  type Signer,
} from "./trialOffer.js";

const {
  INTEGRATION_RPC_URL,
  INTEGRATION_NETWORK,
  INTEGRATION_ELITE_SCOUT_SECRET,
  INTEGRATION_ADMIN_SECRET,
  INTEGRATION_TRIAL_PLAYER_ID,
  INTEGRATION_TRIAL_PLAYER_SECRET,
  INTEGRATION_PLAYER_ID,
  INTEGRATION_EXPIRED_TRIAL,
} = process.env;

const hasLiveConfig = Boolean(
  INTEGRATION_RPC_URL &&
    INTEGRATION_NETWORK &&
    INTEGRATION_ELITE_SCOUT_SECRET &&
    INTEGRATION_ADMIN_SECRET &&
    INTEGRATION_TRIAL_PLAYER_ID &&
    INTEGRATION_TRIAL_PLAYER_SECRET &&
    INTEGRATION_PLAYER_ID,
);

// Two distinct, valid CIDv0s for the offer documents.
const DETAILS_CONFIRM = "QmRf22bZar3WKmojipms22PkXH1MZGmvsqzQtuSvQE3uhm";
const DETAILS_REFUND = "QmPZ9gcCEpqKTo6aq61g2nXGUhM4iCL3ewB6LDXZCtioEB";

/** Assert that `fn` rejects with a TrialOfferError of the given code. */
async function expectCode(fn: () => Promise<unknown>, code: string): Promise<void> {
  const err = await fn().then(
    () => undefined,
    (e: unknown) => e,
  );
  expect(err, `expected ${code}, but the call succeeded`).toBeInstanceOf(TrialOfferError);
  expect((err as TrialOfferError).code).toBe(code);
}

describe.skipIf(!hasLiveConfig)("trial-offer flow (live contract)", () => {
  const network = INTEGRATION_NETWORK as keyof typeof networks;
  const conn: Connection = { network, rpcUrl: INTEGRATION_RPC_URL as string };

  const signerFor = (secret: string): Signer & { address: string } => {
    const keypair = Keypair.fromSecret(secret);
    return {
      address: keypair.publicKey(),
      publicKey: keypair.publicKey(),
      // Minimal local signer standing in for a browser wallet.
      signTransaction: async (txXdr) => {
        const tx = TransactionBuilder.fromXDR(txXdr, networks[network].networkPassphrase);
        tx.sign(keypair);
        return { signedTxXdr: tx.toXDR() };
      },
    };
  };

  const scout = hasLiveConfig ? signerFor(INTEGRATION_ELITE_SCOUT_SECRET as string) : undefined!;
  const player = hasLiveConfig ? signerFor(INTEGRATION_TRIAL_PLAYER_SECRET as string) : undefined!;
  const admin = hasLiveConfig ? signerFor(INTEGRATION_ADMIN_SECRET as string) : undefined!;
  const trialPlayerId = BigInt(INTEGRATION_TRIAL_PLAYER_ID ?? 0);
  const otherPlayerId = BigInt(INTEGRATION_PLAYER_ID ?? 0);

  let escrowStroops: bigint;
  beforeAll(async () => {
    const terms = await getTrialFeeTerms(conn);
    expect(terms.enabled).toBe(true);
    escrowStroops = terms.escrowStroops;
  });

  describe("confirm branch", () => {
    let index: number;

    it("log_trial_offer escrows the fee and returns the new 1-based index", async () => {
      const balanceBefore = await getXlmBalance(conn, scout.address);

      const logged = await logTrialOffer({
        ...conn,
        ...scout,
        scout: scout.address,
        playerId: trialPlayerId,
        detailsHash: DETAILS_CONFIRM,
      });
      index = logged.index;
      expect(logged.transactionId).toMatch(/^[0-9a-f]{64}$/i);
      expect(index).toBeGreaterThanOrEqual(1);

      // The returned index is the player's new trial count.
      const read = new ScoutAccessClient({
        ...networks[network],
        rpcUrl: conn.rpcUrl,
        allowHttp: conn.rpcUrl.startsWith("http://"),
      });
      expect((await read.get_trial_count({ player_id: trialPlayerId })).result).toBe(index);

      // Escrow + tx fee left the scout's wallet.
      const balanceAfter = await getXlmBalance(conn, scout.address);
      expect(balanceBefore - balanceAfter).toBeGreaterThanOrEqual(escrowStroops);
    });

    it("get_trial_offer / get_trial_escrow / get_trial_offers_page agree on the offer", async () => {
      const { offer, escrow } = await getTrialOffer(conn, trialPlayerId, index);
      expect(offer.scout).toBe(scout.address);
      expect(offer.player_id).toBe(trialPlayerId);
      expect(offer.details_hash).toBe(DETAILS_CONFIRM);
      expect(escrow).not.toBeNull();
      expect(escrow!.amount).toBe(escrowStroops);
      expect(escrow!.expires_at).toBeGreaterThan(BigInt(Math.floor(Date.now() / 1000)));

      // Newest first: offset 0 is the offer just logged, carrying its index.
      const page = await getTrialOffersPage(conn, trialPlayerId, 0, 10);
      expect(page.total).toBe(index);
      expect(page.entries[0].index).toBe(index);
      expect(page.entries[0].offer.details_hash).toBe(DETAILS_CONFIRM);
    });

    it("a second offer to the same player within 24h is TrialOfferRateLimited", async () => {
      await expectCode(
        () =>
          logTrialOffer({
            ...conn,
            ...scout,
            scout: scout.address,
            playerId: trialPlayerId,
            detailsHash: DETAILS_CONFIRM,
          }),
        "TrialOfferRateLimited",
      );
    });

    it("rejects index 0 and a wallet that does not own the player, before signing", async () => {
      await expectCode(
        () =>
          confirmTrialOffer({
            ...conn,
            ...player,
            playerWallet: player.address,
            playerId: trialPlayerId,
            index: 0,
          }),
        "InvalidTrialIndex",
      );
      // The scout's wallet signs fine on-chain, but is not the player's wallet.
      await expectCode(
        () =>
          confirmTrialOffer({
            ...conn,
            ...scout,
            playerWallet: scout.address,
            playerId: trialPlayerId,
            index,
          }),
        "NotPlayerOwner",
      );
      // Nothing was submitted: the escrow is still pending.
      expect(await getTrialEscrow(conn, trialPlayerId, index)).not.toBeNull();
    });

    it("player confirms: escrow released and the player advances to EliteTier", async () => {
      const result = await confirmTrialOffer({
        ...conn,
        ...player,
        playerWallet: player.address,
        playerId: trialPlayerId,
        index,
        idempotencyNonce: `it-confirm-${trialPlayerId}-${index}`,
      });
      expect(result.transactionId).toMatch(/^[0-9a-f]{64}$/i);
      expect(result.outcome).toBe("confirmed");
      expect(result.levelBefore).toBe("PerformanceMilestones");
      expect(result.levelAfter).toBe("EliteTier");
      expect(await getPlayerLevel(conn, trialPlayerId)).toBe("EliteTier");

      // Escrow consumed; the offer record itself remains readable.
      expect(await getTrialEscrow(conn, trialPlayerId, index)).toBeNull();
      expect((await getTrialOffer(conn, trialPlayerId, index)).offer.scout).toBe(scout.address);
    });

    it("confirming again is rejected as no longer pending", async () => {
      await expectCode(
        () =>
          confirmTrialOffer({
            ...conn,
            ...player,
            playerWallet: player.address,
            playerId: trialPlayerId,
            index,
          }),
        "TrialOfferAlreadyConfirmed",
      );
    });
  });

  describe("expire / refund branch", () => {
    let index: number;

    it("logs an offer the player never confirms", async () => {
      ({ index } = await logTrialOffer({
        ...conn,
        ...scout,
        scout: scout.address,
        playerId: otherPlayerId,
        detailsHash: DETAILS_REFUND,
      }));
      expect((await getTrialEscrow(conn, otherPlayerId, index))?.amount).toBe(escrowStroops);
    });

    it("expire_trial_offers does not refund an escrow that has not expired yet", async () => {
      const { swept, refundedStroops } = await expireAndVerifyRefunds({
        ...conn,
        ...admin,
        scouts: [scout.address],
      });
      expect(swept).toBe(0);
      expect(refundedStroops[scout.address]).toBe(0n);
      expect(await getTrialEscrow(conn, otherPlayerId, index)).not.toBeNull();
    });

    it("refunding the escrow returns exactly the escrowed XLM to the scout", async () => {
      // Admin pays the transaction fee, so the scout's delta is the refund alone.
      const before = await getXlmBalance(conn, scout.address);
      await adminRefundTrialEscrow({ ...conn, ...admin, playerId: otherPlayerId, index });
      const after = await getXlmBalance(conn, scout.address);

      expect(after - before).toBe(escrowStroops);
      expect(await getTrialEscrow(conn, otherPlayerId, index)).toBeNull();

      // The refunded offer can no longer be confirmed (or refunded twice).
      await expectCode(
        () => adminRefundTrialEscrow({ ...conn, ...admin, playerId: otherPlayerId, index }),
        "TrialEscrowNotOutstanding",
      );
    });
  });

  describe("disabled trial offers", () => {
    it("log_trial_offer fails with TrialOffersDisabled when the escrow is set to 0", async () => {
      const adminClient = new ScoutAccessClient({
        ...networks[network],
        rpcUrl: conn.rpcUrl,
        allowHttp: conn.rpcUrl.startsWith("http://"),
        publicKey: admin.publicKey,
        signTransaction: admin.signTransaction,
      });
      const original = (await adminClient.get_fee_config()).result.unwrap();

      const setConfig = async (cfg: typeof original) => {
        const sent = await (await adminClient.update_fee_config({ fee_config: cfg })).signAndSend();
        expect(sent.getTransactionResponse?.status).toBe("SUCCESS");
      };

      await setConfig({ ...original, trial_offer_escrow_stroops: 0n });
      try {
        // The disabled check runs before the contact and rate-limit checks.
        await expectCode(
          () =>
            logTrialOffer({
              ...conn,
              ...scout,
              scout: scout.address,
              playerId: trialPlayerId,
              detailsHash: DETAILS_CONFIRM,
            }),
          "TrialOffersDisabled",
        );
      } finally {
        await setConfig(original);
      }
      expect((await getTrialFeeTerms(conn)).escrowStroops).toBe(escrowStroops);
    });
  });
});

// Opt-in: the genuine post-expiry sweep, for an offer whose expiry has passed.
describe.skipIf(!hasLiveConfig || !INTEGRATION_EXPIRED_TRIAL)(
  "expire_trial_offers refunds an expired offer (opt-in)",
  () => {
    it("sweeps the expired escrow back to its scout", async () => {
      const conn: Connection = {
        network: INTEGRATION_NETWORK as keyof typeof networks,
        rpcUrl: INTEGRATION_RPC_URL as string,
      };
      const [pid, idx] = (INTEGRATION_EXPIRED_TRIAL as string).split(":");
      const playerId = BigInt(pid);
      const index = Number(idx);
      const { offer, escrow } = await getTrialOffer(conn, playerId, index);
      expect(escrow, "offer is no longer pending").not.toBeNull();
      expect(escrow!.expires_at).toBeLessThan(BigInt(Math.floor(Date.now() / 1000)));

      const keypair = Keypair.fromSecret(INTEGRATION_ADMIN_SECRET as string);
      const admin: Signer = {
        publicKey: keypair.publicKey(),
        signTransaction: async (txXdr) => {
          const tx = TransactionBuilder.fromXDR(txXdr, networks[conn.network].networkPassphrase);
          tx.sign(keypair);
          return { signedTxXdr: tx.toXDR() };
        },
      };

      // One sweep examines the 20 oldest outstanding escrows; the offer must be
      // among them (unexpired entries ahead of it are not skipped past).
      const { swept, refundedStroops } = await expireAndVerifyRefunds({
        ...conn,
        ...admin,
        scouts: [offer.scout],
      });
      expect(swept).toBeGreaterThanOrEqual(1);
      expect(
        await getTrialEscrow(conn, playerId, index),
        "escrow still pending: is it within the 20 oldest outstanding escrows?",
      ).toBeNull();
      // Other expired offers from the same scout may be swept in the same call.
      expect(refundedStroops[offer.scout]).toBeGreaterThanOrEqual(escrow!.amount);
    });
  },
);
