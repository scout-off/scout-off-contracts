import rateLimit, { RateLimitRequestHandler } from "express-rate-limit";
import type { Prisma } from "@prisma/client";
import { prisma } from "../db";
import { config } from "../config";

/**
 * Rate limiting configuration
 */

/**
 * Get client IP address, respecting reverse proxies.
 * Uses req.ip when app.set("trust proxy") is enabled, otherwise falls back to socket address.
 */
export function getClientIp(req: { ip?: string; connection?: { remoteAddress?: string } }): string {
  return req.ip || (req.connection?.remoteAddress as string) || "unknown";
}

/**
 * Rate limit window in milliseconds (1 minute)
 */
const RATE_LIMIT_WINDOW_MS = 60 * 1000; // 1 minute

/**
 * Shared rate limit store using PostgreSQL.
 * Stores rate limit counters in a simple key-value format.
 * Note: For high-throughput scenarios, Redis is recommended for better performance.
 * This PostgreSQL implementation is suitable for single-instance or low-to-mid traffic deployments.
 */
const RATE_LIMIT_KEY_PREFIX = "ratelimit:";

/**
 * Generate a unique rate limit key for the given identifier (IP or account)
 */
function makeRateLimitKey(type: "ip" | "account", identifier: string): string {
  return `${RATE_LIMIT_KEY_PREFIX}${type}:${identifier}`;
}

/**
 * Initialize rate limiting middleware
 */
export function initRateLimiting(app: { set: (key: string, value: unknown) => void }) {
  // Configure trust proxy from environment variable
  // When behind a load balancer, set TRUST_PROXY=true to use X-Forwarded-For headers
  // When not behind a proxy, leave it unset or set to false to prevent IP spoofing
  const trustProxy = config.trustProxy !== undefined ? config.trustProxy : false;
  app.set("trust proxy", trustProxy);

  // Default window is 1 minute (60000 ms)
  const windowMs = 60 * 1000;

  return {
    // GET /auth: 10 requests per minute per IP, 5 per account
    getAuth: rateLimit({
      windowMs: windowMs,
      max: config.getAuthIpLimit, // IP limit
      keyGenerator: (req) => getClientIp(req),
      standardHeaders: true,
      legacyHeaders: false,
      handler: (req, res) => {
        res.status(429).json({
          error: "rate_limited",
          message: "Too many requests",
          retryAfter: Math.ceil(windowMs / 1000),
        });
      },
      skipSuccessfulRequests: false,
    }),

    // GET /auth with per-account tracking
    getAuthAccount: rateLimit({
      windowMs: windowMs,
      max: config.getAuthAccountLimit, // Per-account limit
      keyGenerator: (req) => {
        const account = req.query.account;
        if (typeof account === "string" && account.length > 0) {
          return makeRateLimitKey("account", account);
        }
        return getClientIp(req);
      },
      standardHeaders: true,
      legacyHeaders: false,
      handler: (req, res) => {
        res.status(429).json({
          error: "rate_limited",
          message: "Too many requests",
          retryAfter: Math.ceil(windowMs / 1000),
        });
      },
      skipSuccessfulRequests: false,
    }),

    // POST /auth: 20 requests per minute per IP
    postAuth: rateLimit({
      windowMs: windowMs,
      max: config.postAuthIpLimit,
      keyGenerator: (req) => getClientIp(req),
      standardHeaders: true,
      legacyHeaders: false,
      handler: (req, res) => {
        res.status(429).json({
          error: "rate_limited",
          message: "Too many requests",
          retryAfter: Math.ceil(windowMs / 1000),
        });
      },
      skipSuccessfulRequests: false,
    }),

    // POST /auth/refresh: 10 requests per minute per IP
    postAuthRefresh: rateLimit({
      windowMs: windowMs,
      max: config.postAuthRefreshIpLimit,
      keyGenerator: (req) => getClientIp(req),
      standardHeaders: true,
      legacyHeaders: false,
      handler: (req, res) => {
        res.status(429).json({
          error: "rate_limited",
          message: "Too many requests",
          retryAfter: Math.ceil(windowMs / 1000),
        });
      },
      skipSuccessfulRequests: false,
    }),

    // Admin endpoints: 10 requests per minute per IP
    admin: rateLimit({
      windowMs: windowMs,
      max: config.adminIpLimit,
      keyGenerator: (req) => getClientIp(req),
      standardHeaders: true,
      legacyHeaders: false,
      handler: (req, res) => {
        res.status(429).json({
          error: "rate_limited",
          message: "Too many requests",
          retryAfter: Math.ceil(windowMs / 1000),
        });
      },
      skipSuccessfulRequests: false,
    }),
  };
}

/**
 * Enforce the per-account cap on outstanding (unexpired, unconsumed) SEP-10
 * challenges. Must be called from `GET /auth` *before* a new challenge is
 * created, so the cap actually limits issuance.
 *
 * Policy: evict the oldest outstanding challenges to make room for the new
 * one (see docs/BACKEND_AUTH.md). The count, eviction and insert all run in a
 * single transaction holding a per-account advisory lock, so concurrent
 * requests cannot leave more than `maxChallenges` rows behind.
 */
export async function enforcePendingChallengeCap(
  account: string,
  maxChallenges: number = 5,
  insert?: (tx: Prisma.TransactionClient) => Promise<void>
): Promise<void> {
  await prisma.$transaction(async (tx) => {
    // Serialize concurrent challenge issuance for the same account.
    await tx.$executeRaw`SELECT pg_advisory_xact_lock(hashtext(${account}))`;

    const outstanding = await tx.sep10Challenge.findMany({
      where: {
        account,
        consumedAt: null,
        expiresAt: { gt: new Date() },
      },
      select: { hash: true },
      orderBy: { expiresAt: "asc" },
    });

    // Keep at most `maxChallenges - 1` existing rows so the insert below
    // leaves no more than `maxChallenges` outstanding challenges.
    const excess = outstanding.length - (maxChallenges - 1);
    if (excess > 0) {
      await tx.sep10Challenge.deleteMany({
        where: { hash: { in: outstanding.slice(0, excess).map((c) => c.hash) } },
      });
    }

    if (insert) {
      await insert(tx);
    }
  });
}

