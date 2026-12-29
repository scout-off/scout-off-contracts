import rateLimit, { RateLimitRequestHandler } from "express-rate-limit";
import type { Prisma } from "@prisma/client";
import { prisma } from "../db";
import { config } from "../config";
import { logger } from "../logger";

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
 * Rate limit counters are held in a shared store so that every replica of the
 * backend enforces the same counter. A PostgreSQL store is used when
 * `RATE_LIMIT_STORE=postgres`; otherwise the limiter falls back to
 * express-rate-limit's per-process MemoryStore, which only enforces limits
 * within a single instance (a warning is logged in production).
 */
const RATE_LIMIT_KEY_PREFIX = "ratelimit:";

/**
 * Generate a unique rate limit key for the given identifier (IP or account)
 */
function makeRateLimitKey(type: "ip" | "account", identifier: string): string {
  return `${RATE_LIMIT_KEY_PREFIX}${type}:${identifier}`;
}

/**
 * Minimal subset of the express-rate-limit `Store` contract implemented by the
 * shared Redis store below.
 */
export interface RateLimitStore {
  init?(options: unknown): void;
  increment(key: string): Promise<{ totalHits: number; resetTime: Date | undefined }>;
  decrement(key: string): Promise<void>;
  resetKey(key: string): Promise<void>;
  resetAll?(): Promise<void>;
  shutdown?(): Promise<void>;
}

/**
 * Shared PostgreSQL-backed store for express-rate-limit.
 *
 * Counters live in the `rate_limit_counters` table (migration 020) so every
 * backend replica increments the same row. The increment is a single atomic
 * upsert that also resets the window once it has expired, so concurrent
 * replicas cannot race on the counter.
 */
export class PostgresRateLimitStore implements RateLimitStore {
  private windowMs = 60 * 1000;

  constructor(
    private readonly db: {
      query(text: string, values?: unknown[]): Promise<{ rows: Record<string, unknown>[] }>;
    },
    private readonly prefix: string
  ) {}

  init(options: { windowMs?: number }): void {
    if (options?.windowMs) this.windowMs = options.windowMs;
  }

  private fullKey(key: string): string {
    return `${this.prefix}${key}`;
  }

  async increment(key: string): Promise<{ totalHits: number; resetTime: Date | undefined }> {
    const { rows } = await this.db.query(
      `INSERT INTO rate_limit_counters (key, hits, reset_at)
       VALUES ($1, 1, now() + ($2::bigint * interval '1 millisecond'))
       ON CONFLICT (key) DO UPDATE SET
         hits = CASE
           WHEN rate_limit_counters.reset_at <= now() THEN 1
           ELSE rate_limit_counters.hits + 1
         END,
         reset_at = CASE
           WHEN rate_limit_counters.reset_at <= now()
             THEN now() + ($2::bigint * interval '1 millisecond')
           ELSE rate_limit_counters.reset_at
         END
       RETURNING hits, reset_at`,
      [this.fullKey(key), this.windowMs]
    );

    const row = rows[0];
    const totalHits = Number(row.hits);
    const resetTime = row.reset_at ? new Date(row.reset_at as string) : undefined;
    return { totalHits, resetTime };
  }

  async decrement(key: string): Promise<void> {
    await this.db.query(
      `UPDATE rate_limit_counters
       SET hits = GREATEST(hits - 1, 0)
       WHERE key = $1`,
      [this.fullKey(key)]
    );
  }

  async resetKey(key: string): Promise<void> {
    await this.db.query("DELETE FROM rate_limit_counters WHERE key = $1", [this.fullKey(key)]);
  }
}

/**
 * Build the shared store for a limiter, or `undefined` to use the default
 * per-process MemoryStore. Each limiter passes a distinct `prefix` so counters
 * for different endpoints never collide in the shared store.
 */
export function createRateLimitStore(prefix: string): RateLimitStore | undefined {
  if (config.rateLimitStore === "postgres") {
    return new PostgresRateLimitStore(prisma, prefix);
  }

  if (process.env.NODE_ENV === "production") {
    logger.warn(
      "No shared rate-limit store configured (RATE_LIMIT_STORE=postgres): rate " +
        "limits use the per-process MemoryStore, so each replica enforces its " +
        "own counters. Configure a shared store for multi-instance deployments."
    );
  }
  return undefined;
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
        const retryAfter = Math.ceil(windowMs / 1000);
        res.setHeader("Retry-After", String(retryAfter));
        res.status(429).json({
          error: "rate_limited",
          message: "Too many requests",
          retryAfter,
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

