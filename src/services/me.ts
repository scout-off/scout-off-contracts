import { prisma } from "../db";

/**
 * Shape returned by GET /api/me (#2053).
 *
 * BigInt ids and on-chain timestamps are emitted as decimal strings by the
 * app-level JSON replacer; `indexedAt` is the indexer row's `created_db_at`
 * (or `updated_db_at` for scout subscriptions) so clients can tell how fresh
 * the indexed record is.
 */
export interface MeResponse {
  wallet: string;
  role: string;
  scope?: string;
  player?: {
    playerId: bigint;
    wallet: string;
    age: number;
    position: string;
    region: string;
    nationality: string;
    ipfsHashes: string[];
    level: number;
    deactivated: boolean;
    registeredAt: bigint;
    updatedAt: bigint;
    indexedAt: Date;
  };
  scout?: {
    scoutId: bigint;
    wallet: string;
    region: string;
    verified: boolean;
    deactivated: boolean;
    registeredAt: bigint;
    indexedAt: Date;
    subscriptions: Array<{
      scout: string;
      tier: string;
      subscribedAt: bigint;
      expiresAt: bigint;
      autoRenew: boolean;
      updatedAt: Date;
    }>;
  };
  validator?: {
    wallet: string;
    credentials: string;
    active: boolean;
    registeredAt: bigint;
    indexedAt: Date;
  };
  admin?: {
    address: string;
    indexedAt: Date;
  };
}

/**
 * Resolve the authenticated wallet's role, scope and indexed profile record
 * (player, scout + subscriptions, validator or admin) in a single call.
 *
 * The role comes from the access token; the profile is looked up by wallet so
 * an `unknown` wallet simply gets no profile block.
 */
export async function getMe(
  wallet: string,
  role: string,
  scope?: string
): Promise<MeResponse> {
  const response: MeResponse = {
    wallet,
    role,
    ...(scope !== undefined ? { scope } : {}),
  };

  if (role === "player") {
    const player = await prisma.player.findUnique({ where: { wallet } });
    if (player) {
      response.player = {
        playerId: player.playerId,
        wallet: player.wallet,
        age: player.age,
        position: player.position,
        region: player.region,
        nationality: player.nationality,
        ipfsHashes: player.ipfsHashes,
        level: player.level,
        deactivated: player.deactivated,
        registeredAt: player.registeredAt,
        updatedAt: player.updatedAt,
        indexedAt: player.createdAt,
      };
    }
    return response;
  }

  if (role === "scout") {
    const scout = await prisma.scout.findUnique({ where: { wallet } });
    if (scout) {
      const subscriptions = await prisma.scoutSubscription.findMany({
        where: { scout: wallet },
        orderBy: { subscribedAt: "desc" },
      });
      response.scout = {
        scoutId: scout.scoutId,
        wallet: scout.wallet,
        region: scout.region,
        verified: scout.verified,
        deactivated: scout.deactivated,
        registeredAt: scout.registeredAt,
        indexedAt: scout.createdAt,
        subscriptions: subscriptions.map((sub) => ({
          scout: sub.scout,
          tier: sub.tier,
          subscribedAt: sub.subscribedAt,
          expiresAt: sub.expiresAt,
          autoRenew: sub.autoRenew,
          updatedAt: sub.updatedAt,
        })),
      };
    }
    return response;
  }

  if (role === "validator") {
    const validator = await prisma.validator.findUnique({ where: { wallet } });
    if (validator) {
      response.validator = {
        wallet: validator.wallet,
        credentials: validator.credentials,
        active: validator.active,
        registeredAt: validator.registeredAt,
        indexedAt: validator.createdAt,
      };
    }
    return response;
  }

  if (role === "admin") {
    const admin = await prisma.admin.findUnique({ where: { address: wallet } });
    if (admin) {
      response.admin = {
        address: admin.address,
        indexedAt: admin.createdAt,
      };
    }
    return response;
  }

  // `unknown` (or any unrecognised role): no indexed profile block.
  return response;
}
