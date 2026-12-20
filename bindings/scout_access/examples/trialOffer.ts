/**
 * Reference implementation for the Elite trial-offer flow.
 *
 * Not imported anywhere in `scout-off-contracts` — like `subscribe.ts`, this is
 * the call pattern to port into `scoutchain-backend` or a frontend wallet
 * integration. It is the only scout_access flow that escrows XLM on behalf of
 * a player and cross-calls the progress contract, so it is the easiest one to
 * get subtly wrong. The pitfalls are called out inline; in summary:
 *
 *   1. Indices are 1-based and per player. `log_trial_offer` returns the new
 *      index; `(player_id, index)` is the key for every other call. Index 0
 *      never exists.
 *   2. `get_trial_offers_page` is NEWEST FIRST. `offset` is a position in that
 *      order, not a trial index — always read `entry.index`.
 *   3. `confirm_trial_offer` does NOT check that `player_wallet` owns
 *      `player_id` on-chain: it only requires `player_wallet` to sign. Check
 *      ownership client-side (registration `get_player_id_by_wallet`) before
 *      asking a wallet to sign — see `confirmTrialOffer()`.
 *   4. A late `confirm_trial_offer` does NOT fail with `TrialOfferExpired`. It
 *      returns Ok, refunds the escrow to the scout and does not advance the
 *      level (an `Err` would roll the refund back). The only way to tell the
 *      two outcomes apart is to check expiry first or compare the player's
 *      level before/after — this file does both.
 *   5. A missing escrow means the offer is no longer pending (confirmed,
 *      refunded or expired). The contract reports this as
 *      `TrialOfferAlreadyConfirmed` (22) even when the offer was refunded.
 *
 * Flow
 *   scout  → log_trial_offer(scout, player_id, details_hash) → index (1-based)
 *            escrows `FeeConfig.trial_offer_escrow_stroops` from the scout
 *   player → confirm_trial_offer(player_wallet, player_id, index, nonce?)
 *            releases the escrow and advances the player one level via
 *            progress.advance_level_for_scout (PerformanceMilestones → EliteTier)
 *   — or, if the player never confirms —
 *   admin  → expire_trial_offers(limit) after `expires_at`
 *            refunds the escrow to the scout
 *
 * Reads: get_trial_offer, get_trial_escrow, get_trial_count,
 *        get_trial_offers_page(player_id, offset, limit).
 *
 * Common errors (ScoutAccessError):
 *   Unauthorized (4)               — scout is not Elite, or never paid to contact the player
 *   InvalidInput (15)              — details_hash is not a valid CID
 *   TrialOfferRateLimited (19)     — one offer per (scout, player) per 24h
 *   TrialOfferAlreadyConfirmed (22)— no pending escrow (confirmed, refunded or expired)
 *   ScoutNotVerified (27)          — Elite scout not verified in registration
 *   TrialOffersDisabled (47)       — admin set trial_offer_escrow_stroops to 0
 *   ProgressCallFailed (14)        — progress cross-call failed; safe to retry
 *                                    with the same idempotency_nonce
 *
 * See `contracts/scout_access/src/lib.rs` and `docs/CONTRACT_REFERENCE.md`.
 */
import {
  Client as ScoutAccessClient,
  ScoutAccessError,
  networks,
} from "@scoutchain/bindings-scout-access";
import { Address, Keypair, contract, nativeToScVal, rpc, scValToNative, xdr } from "@stellar/stellar-sdk";
import type { SignTransaction } from "@stellar/stellar-sdk/contract";

// ---------------------------------------------------------------------------
// Types
// ---------------------------------------------------------------------------

export interface Connection {
  network: keyof typeof networks;
  rpcUrl: string;
}

export interface Signer {
  /** Public key of the signing wallet; also the transaction source. */
  publicKey: string;
  /** Wallet signing callback (e.g. Freighter's `signTransaction`). */
  signTransaction: SignTransaction;
}

export interface TrialOffer {
  player_id: bigint;
  scout: string;
  details_hash: string;
  /** Unix seconds */
  logged_at: bigint;
}

export interface TrialEscrow {
  /** Stroops (1 XLM = 10,000,000 stroops). */
  amount: bigint;
  /** Unix seconds. Confirming after this refunds the scout instead. */
  expires_at: bigint;
}

export interface TrialOfferPage {
  /** Newest first. `index` is the 1-based value confirm_trial_offer expects. */
  entries: { index: number; offer: TrialOffer }[];
  total: number;
}

/**
 * A contract or client-side rejection with the ScoutAccessError name when one
 * is known (e.g. "TrialOfferRateLimited"), so callers can branch on `.code`.
 */
export class TrialOfferError extends Error {
  constructor(
    readonly code: string,
    message: string,
    options?: { cause?: unknown },
  ) {
    super(`${code}: ${message}`, options);
    this.name = "TrialOfferError";
  }
}

// ---------------------------------------------------------------------------
// Error decoding
//
// Do not branch on the `Err` that `AssembledTransaction.result` returns for a
// failed simulation. Depending on the SDK version its `message` is either
// missing or the error's *doc comment*, and newer SDKs key it by bare code
// across every error enum in the contract spec — scout_access embeds the
// progress/registration client errors too, whose codes collide with its own.
// The reliable signal is the raw `Error(Contract, #N)` in the simulation or
// submission error, mapped through the generated `ScoutAccessError` table.
// ---------------------------------------------------------------------------

const CONTRACT_ERROR = /Error\(Contract, #(\d+)\)/;

/** ScoutAccessError name for a numeric code, e.g. 19 → "TrialOfferRateLimited". */
export function errorName(code: number): string {
  const table = ScoutAccessError as Record<number, { message: string } | undefined>;
  return table[code]?.message ?? `ContractError#${code}`;
}

function contractErrorCode(text: string): number | undefined {
  const m = text.match(CONTRACT_ERROR);
  return m ? Number(m[1]) : undefined;
}

/** Map anything the SDK throws for a failed call to a TrialOfferError. */
export function toTrialOfferError(err: unknown, context: string): TrialOfferError {
  if (err instanceof TrialOfferError) return err;
  const text = err instanceof Error ? err.message : String(err);
  const code = contractErrorCode(text);
  return new TrialOfferError(
    code === undefined ? "TransactionFailed" : errorName(code),
    `${context}: ${text}`,
    { cause: err },
  );
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

interface ResultLike<T, E> {
  isErr(): boolean;
  unwrap(): T;
  unwrapErr(): E;
}

function isResultLike(value: unknown): value is ResultLike<unknown, unknown> {
  return (
    typeof value === "object" &&
    value !== null &&
    typeof (value as ResultLike<unknown, unknown>).isErr === "function"
  );
}

interface Simulated {
  result: unknown;
  simulation?: unknown;
}

/**
 * The value of a simulated call. Throws a TrialOfferError named after the
 * ScoutAccessError when the simulation failed with a contract error.
 */
function simulated<T>(assembled: Simulated, context: string): T {
  const simError = (assembled.simulation as { error?: string } | undefined)?.error;
  if (simError) throw toTrialOfferError(new Error(simError), context);
  const { result } = assembled;
  if (isResultLike(result)) {
    if (result.isErr()) throw new TrialOfferError("ContractError", context);
    return result.unwrap() as T;
  }
  return result as T;
}

function readClient({ network, rpcUrl }: Connection): ScoutAccessClient {
  return new ScoutAccessClient({
    ...networks[network],
    rpcUrl,
    allowHttp: rpcUrl.startsWith("http://"),
  });
}

function writeClient({ network, rpcUrl }: Connection, signer: Signer): ScoutAccessClient {
  return new ScoutAccessClient({
    ...networks[network],
    rpcUrl,
    allowHttp: rpcUrl.startsWith("http://"),
    publicKey: signer.publicKey,
    signTransaction: signer.signTransaction,
  });
}

/**
 * Simulate → check the simulated result → sign → send → confirm SUCCESS.
 *
 * Checking `assembled.result` BEFORE `signAndSend()` matters: a contract error
 * is known after simulation, so the user is never prompted to sign a
 * transaction that is guaranteed to fail.
 */
async function submit<T>(
  build: () => Promise<
    Simulated & {
      signAndSend: () => Promise<{
      result: unknown;
      sendTransactionResponse?: { hash?: string };
      getTransactionResponse?: { status?: string };
      }>;
    }
  >,
  context: string,
): Promise<{ value: T; transactionId: string }> {
  let sent;
  try {
    const assembled = await build();
    simulated<T>(assembled, context); // throws on a contract error, before signing
    sent = await assembled.signAndSend();
  } catch (err) {
    throw toTrialOfferError(err, context);
  }
  const value = (isResultLike(sent.result) ? sent.result.unwrap() : sent.result) as T;
  const transactionId = sent.sendTransactionResponse?.hash;
  if (sent.getTransactionResponse?.status !== "SUCCESS" || !transactionId) {
    throw new TrialOfferError(
      "TransactionFailed",
      `${context}: status ${sent.getTransactionResponse?.status ?? "unknown"}`,
    );
  }
  return { value, transactionId };
}

/**
 * Name of a ProgressLevel value: a tagged union from typed bindings
 * (`{ tag: "EliteTier" }`) or `["EliteTier"]` from plain `scValToNative`.
 */
export function levelName(level: unknown): string {
  if (Array.isArray(level)) return String(level[0]);
  if (level && typeof level === "object" && "tag" in level) {
    return String((level as { tag: unknown }).tag);
  }
  return String(level);
}

/**
 * One read-only call on a peer contract (progress / registration) whose
 * address scout_access exposes, so this example needs no extra bindings
 * package or contract-id configuration. It is a bare simulation: no wallet,
 * no fee, and no download of the peer's WASM (which `contract.Client.from`
 * would need). In an app that already depends on
 * `@scoutchain/bindings-progress` / `-registration`, use those typed clients.
 *
 * Returns the decoded value, or `{ errorCode }` for a contract error.
 */
async function readPeer(
  conn: Connection,
  contractId: string,
  method: string,
  args: xdr.ScVal[],
): Promise<{ value?: unknown; errorCode?: number }> {
  const tx = await contract.AssembledTransaction.build({
    contractId,
    method,
    args,
    networkPassphrase: networks[conn.network].networkPassphrase,
    rpcUrl: conn.rpcUrl,
    allowHttp: conn.rpcUrl.startsWith("http://"),
    parseResultXdr: (v: xdr.ScVal) => scValToNative(v),
  });
  const simError = (tx.simulation as { error?: string } | undefined)?.error;
  if (simError) {
    const errorCode = contractErrorCode(simError);
    if (errorCode === undefined) throw new Error(`${method} simulation failed: ${simError}`);
    return { errorCode };
  }
  return { value: tx.result };
}

// ---------------------------------------------------------------------------
// Reads
// ---------------------------------------------------------------------------

/** The scout's escrow amount and expiry window, from the active FeeConfig. */
export async function getTrialFeeTerms(
  conn: Connection,
): Promise<{ escrowStroops: bigint; expirySecs: bigint; enabled: boolean }> {
  const cfg = simulated<{ trial_offer_escrow_stroops: bigint; trial_offer_expiry_secs: bigint }>(
    await readClient(conn).get_fee_config(),
    "get_fee_config",
  );
  return {
    escrowStroops: cfg.trial_offer_escrow_stroops,
    expirySecs: cfg.trial_offer_expiry_secs,
    enabled: cfg.trial_offer_escrow_stroops > 0n,
  };
}

/** One offer and its escrow. `escrow` is null once confirmed, refunded or expired. */
export async function getTrialOffer(
  conn: Connection,
  playerId: bigint,
  index: number,
): Promise<{ offer: TrialOffer; escrow: TrialEscrow | null }> {
  const client = readClient(conn);
  const offer = simulated<TrialOffer>(
    await client.get_trial_offer({ player_id: playerId, index }),
    `get_trial_offer(${playerId}, ${index})`,
  );
  return { offer, escrow: await getTrialEscrow(conn, playerId, index) };
}

/** The pending escrow for an offer, or null if it is no longer pending. */
export async function getTrialEscrow(
  conn: Connection,
  playerId: bigint,
  index: number,
): Promise<TrialEscrow | null> {
  const { result } = await readClient(conn).get_trial_escrow({ player_id: playerId, index });
  // Option<TrialEscrow> decodes to `undefined` when absent.
  return (result as TrialEscrow | undefined) ?? null;
}

/**
 * One page of a player's offers, NEWEST FIRST. `offset` 0 is the most recent
 * offer; `limit` is clamped to 1..=50 on-chain. Use `entry.index` (not the
 * position in the page) when confirming.
 */
export async function getTrialOffersPage(
  conn: Connection,
  playerId: bigint,
  offset = 0,
  limit = 20,
): Promise<TrialOfferPage> {
  const { result } = await readClient(conn).get_trial_offers_page({
    player_id: playerId,
    offset,
    limit,
  });
  return result as TrialOfferPage;
}

/** Current ProgressLevel name of a player, read from the wired progress contract. */
export async function getPlayerLevel(conn: Connection, playerId: bigint): Promise<string> {
  const { result: addr } = await readClient(conn).get_progress_contract();
  if (!addr) throw new TrialOfferError("ProgressContractNotSet", "scout_access has no progress link");
  const { value, errorCode } = await readPeer(conn, addr, "get_level", [
    nativeToScVal(playerId, { type: "u64" }),
  ]);
  if (errorCode !== undefined) {
    throw new TrialOfferError(`ProgressError#${errorCode}`, `get_level(${playerId})`);
  }
  return levelName(value);
}

/** Native XLM balance (stroops) of a G... account, straight from the ledger. */
export async function getXlmBalance(conn: Connection, address: string): Promise<bigint> {
  const server = new rpc.Server(conn.rpcUrl, { allowHttp: conn.rpcUrl.startsWith("http://") });
  const key = xdr.LedgerKey.account(
    new xdr.LedgerKeyAccount({ accountId: Keypair.fromPublicKey(address).xdrAccountId() }),
  );
  // Retry briefly: a freshly closed ledger can make the RPC's ledger-entry
  // lookup fail transiently (seen on the quickstart sandbox).
  for (let attempt = 1; ; attempt++) {
    try {
      const { entries } = await server.getLedgerEntries(key);
      if (!entries.length) throw new Error(`account ${address} not found`);
      return entries[0].val.account().balance().toBigInt();
    } catch (err) {
      if (attempt >= 3 || /not found/.test(String(err))) throw err;
      await new Promise((r) => setTimeout(r, 500 * attempt));
    }
  }
}

// ---------------------------------------------------------------------------
// Writes
// ---------------------------------------------------------------------------

export interface LogTrialOfferParams extends Connection, Signer {
  /** Elite, verified scout who has already paid to contact the player. Must sign. */
  scout: string;
  playerId: bigint;
  /** CID (CIDv0 `Qm…` or CIDv1 `baf…`) of the off-chain offer document. */
  detailsHash: string;
}

/**
 * Scout logs a trial offer. Moves `trial_offer_escrow_stroops` from the
 * scout's wallet into contract escrow and returns the new 1-based index.
 */
export async function logTrialOffer(
  params: LogTrialOfferParams,
): Promise<{ index: number; transactionId: string }> {
  const { scout, playerId, detailsHash } = params;
  const client = writeClient(params, params);
  const { value: index, transactionId } = await submit<number>(
    () => client.log_trial_offer({ scout, player_id: playerId, details_hash: detailsHash }),
    `log_trial_offer(scout ${scout}, player ${playerId})`,
  );
  return { index, transactionId };
}

export interface ConfirmTrialOfferParams extends Connection, Signer {
  /** The player's wallet. Must sign, and must own `playerId` (checked here). */
  playerWallet: string;
  playerId: bigint;
  /** 1-based index from logTrialOffer / getTrialOffersPage. */
  index: number;
  /**
   * Optional retry token. Reuse the same nonce when retrying after
   * ProgressCallFailed so the contract never double-applies the confirmation.
   */
  idempotencyNonce?: string;
  /**
   * Submit even when the offer has already expired. The contract will then
   * refund the scout (paid for by the player's transaction fee) instead of
   * advancing the level. Default false: an expired offer is rejected
   * client-side and left for the admin's expire_trial_offers sweep.
   */
  allowLateRefund?: boolean;
}

export interface ConfirmTrialOfferResult {
  transactionId: string;
  /** "confirmed": escrow released, level advanced (or already at max). */
  outcome: "confirmed" | "expired-refunded";
  levelBefore: string;
  levelAfter: string;
}

/** Player confirms a trial offer, advancing their level (→ EliteTier). */
export async function confirmTrialOffer(
  params: ConfirmTrialOfferParams,
): Promise<ConfirmTrialOfferResult> {
  const { playerWallet, playerId, index, idempotencyNonce, allowLateRefund = false } = params;
  const context = `confirm_trial_offer(player ${playerId}, index ${index})`;

  if (!Number.isInteger(index) || index < 1) {
    throw new TrialOfferError("InvalidTrialIndex", `${context}: indices are 1-based`);
  }

  // Ownership: the contract only requires `player_wallet` to sign; it does not
  // check that the wallet is the one registered for `player_id`. Do it here.
  await assertPlayerOwnsId(params, playerWallet, playerId, context);

  // Pending + expiry: a missing escrow fails on-chain with
  // TrialOfferAlreadyConfirmed; an expired one silently refunds instead.
  const escrow = await getTrialEscrow(params, playerId, index);
  if (!escrow) {
    throw new TrialOfferError(
      "TrialOfferAlreadyConfirmed",
      `${context}: no pending escrow — already confirmed, refunded or expired`,
    );
  }
  const nowSecs = BigInt(Math.floor(Date.now() / 1000));
  const expired = nowSecs > escrow.expires_at;
  if (expired && !allowLateRefund) {
    throw new TrialOfferError(
      "TrialOfferExpired",
      `${context}: expired at ${escrow.expires_at} (now ${nowSecs}); ` +
        "confirming would only refund the scout",
    );
  }

  const levelBefore = await getPlayerLevel(params, playerId);
  const client = writeClient(params, params);
  const { transactionId } = await submit<void>(
    () =>
      client.confirm_trial_offer({
        player_wallet: playerWallet,
        player_id: playerId,
        index,
        idempotency_nonce: idempotencyNonce,
      }),
    context,
  );
  const levelAfter = await getPlayerLevel(params, playerId);

  // Ok(()) is returned for both a real confirmation and a late refund.
  const outcome =
    levelAfter !== levelBefore || (levelBefore === "EliteTier" && !expired)
      ? "confirmed"
      : "expired-refunded";
  return { transactionId, outcome, levelBefore, levelAfter };
}

async function assertPlayerOwnsId(
  conn: Connection,
  wallet: string,
  playerId: bigint,
  context: string,
): Promise<void> {
  const { result: wiring } = await readClient(conn).get_wiring_state();
  const regAddr = (wiring as { registration_contract: { address?: string } })
    .registration_contract.address;
  if (!regAddr) {
    throw new TrialOfferError("RegistrationContractNotSet", `${context}: cannot check ownership`);
  }
  // An unregistered wallet fails with a contract error (PlayerNotFound):
  // treat it like any other mismatch. RPC/network failures still throw.
  const { value: owned } = await readPeer(conn, regAddr, "get_player_id_by_wallet", [
    new Address(wallet).toScVal(),
  ]);
  if (owned !== playerId) {
    throw new TrialOfferError(
      "NotPlayerOwner",
      `${context}: wallet ${wallet} is not the registered wallet of player ${playerId}`,
    );
  }
}

export interface AdminParams extends Connection, Signer {}

/**
 * Admin sweep: refunds every examined escrow past its `expires_at` to its
 * scout. Examines at most `limit` (capped at 20 on-chain) outstanding entries
 * per call; call repeatedly to drain a backlog. Not-yet-expired escrows are
 * left untouched. Returns the number refunded.
 */
export async function expireTrialOffers(
  params: AdminParams & { limit?: number },
): Promise<{ swept: number; transactionId: string }> {
  const client = writeClient(params, params);
  const { value: swept, transactionId } = await submit<number>(
    () => client.expire_trial_offers({ limit: params.limit ?? 20 }),
    "expire_trial_offers",
  );
  return { swept, transactionId };
}

/**
 * Admin escape hatch: refund one still-pending escrow to its scout right now,
 * without waiting for expiry (e.g. a disputed offer). The destination is
 * always the originating scout. Fails with TrialEscrowNotOutstanding if the
 * offer is no longer pending.
 */
export async function adminRefundTrialEscrow(
  params: AdminParams & { playerId: bigint; index: number },
): Promise<{ transactionId: string }> {
  const client = writeClient(params, params);
  const { transactionId } = await submit<void>(
    () => client.admin_refund_trial_escrow({ player_id: params.playerId, offer_index: params.index }),
    `admin_refund_trial_escrow(player ${params.playerId}, index ${params.index})`,
  );
  return { transactionId };
}

/**
 * Sweep expired offers and report how much each listed scout got back.
 * Balances are read around the admin's transaction (the admin pays its fee),
 * so each delta is exactly the escrow refunded to that scout.
 */
export async function expireAndVerifyRefunds(
  params: AdminParams & { scouts: string[]; limit?: number },
): Promise<{ swept: number; refundedStroops: Record<string, bigint> }> {
  const before = await Promise.all(params.scouts.map((s) => getXlmBalance(params, s)));
  const { swept } = await expireTrialOffers(params);
  const after = await Promise.all(params.scouts.map((s) => getXlmBalance(params, s)));
  const refundedStroops = Object.fromEntries(
    params.scouts.map((s, i) => [s, after[i] - before[i]]),
  );
  return { swept, refundedStroops };
}
