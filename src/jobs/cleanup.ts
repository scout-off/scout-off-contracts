import { prisma as defaultPrisma } from "../db";
import { config } from "../config";
import { MAX_ACCESS_TOKEN_TTL_SECONDS } from "../constants";
import { logger } from "../logger";

/**
 * Cleanup policy intervals (in days), per migrations/016_cleanup_jobs.sql.
 */
const CHALLENGE_CLEANUP_DAYS = 1;
const REFRESH_TOKEN_CLEANUP_DAYS = 1;

/** Rows deleted per batch; keeps each DELETE statement short. */
const CLEANUP_BATCH_SIZE = 500;

/** Minimal Prisma surface the cleanup job needs (keeps it unit-testable). */
export interface CleanupPrisma {
  sep10Challenge: {
    findMany(args: {
      where: { expiresAt: { lt: Date } };
      select: { hash: true };
      take: number;
    }): Promise<Array<{ hash: string }>>;
    deleteMany(args: { where: { hash: { in: string[] } } }): Promise<{ count: number }>;
  };
  refreshToken: {
    findMany(args: {
      where: {
        OR: Array<{ expiresAt: { lt: Date } } | { revokedAt: { lt: Date } }>;
      };
      select: { tokenHash: true };
      take: number;
    }): Promise<Array<{ tokenHash: string }>>;
    deleteMany(args: { where: { tokenHash: { in: string[] } } }): Promise<{ count: number }>;
  };
  revokedToken: {
    findMany(args: {
      where: {
        OR: Array<
          | { expiresAt: { lt: Date } }
          | { expiresAt: null; createdAt: { lt: Date } }
        >;
      };
      select: { jti: true };
      take: number;
    }): Promise<Array<{ jti: string }>>;
    deleteMany(args: { where: { jti: { in: string[] } } }): Promise<{ count: number }>;
  };
}

function daysBefore(now: Date, days: number): Date {
  return new Date(now.getTime() - days * 24 * 60 * 60 * 1000);
}

/**
 * Delete expired SEP-10 challenges older than the cleanup window, in batches.
 */
async function cleanupSep10Challenges(prisma: CleanupPrisma, now: Date): Promise<number> {
  const cutoff = daysBefore(now, CHALLENGE_CLEANUP_DAYS);
  let deleted = 0;

  for (;;) {
    const rows = await prisma.sep10Challenge.findMany({
      where: { expiresAt: { lt: cutoff } },
      select: { hash: true },
      take: CLEANUP_BATCH_SIZE,
    });
    if (rows.length === 0) break;

    const { count } = await prisma.sep10Challenge.deleteMany({
      where: { hash: { in: rows.map((r) => r.hash) } },
    });
    deleted += count;
    if (rows.length < CLEANUP_BATCH_SIZE) break;
  }

  return deleted;
}

/**
 * Delete expired refresh tokens and revoked refresh tokens older than the cleanup window.
 */
async function cleanupRefreshTokens(prisma: CleanupPrisma, now: Date): Promise<number> {
  const cutoff = daysBefore(now, REFRESH_TOKEN_CLEANUP_DAYS);
  let deleted = 0;

  for (;;) {
    const rows = await prisma.refreshToken.findMany({
      where: {
        OR: [{ expiresAt: { lt: cutoff } }, { revokedAt: { lt: cutoff } }],
      },
      select: { tokenHash: true },
      take: CLEANUP_BATCH_SIZE,
    });
    if (rows.length === 0) break;

    const { count } = await prisma.refreshToken.deleteMany({
      where: { tokenHash: { in: rows.map((r) => r.tokenHash) } },
    });
    deleted += count;
    if (rows.length < CLEANUP_BATCH_SIZE) break;
  }

  return deleted;
}

/**
 * Delete revoked tokens where the expiry has passed.
 * Falls back to created_at + max_ttl if expires_at is NULL. The fallback
 * must be at least MAX_ACCESS_TOKEN_TTL_SECONDS: revoked access tokens may
 * have a NULL expires_at, and using a shorter window would delete rows for
 * tokens that are still valid.
 */
async function cleanupRevokedTokens(prisma: CleanupPrisma, now: Date): Promise<number> {
  const fallbackCutoff = new Date(now.getTime() - MAX_ACCESS_TOKEN_TTL_SECONDS * 1000);
  let deleted = 0;

  for (;;) {
    const rows = await prisma.revokedToken.findMany({
      where: {
        OR: [
          { expiresAt: { lt: now } },
          { expiresAt: null, createdAt: { lt: fallbackCutoff } },
        ],
      },
      select: { jti: true },
      take: CLEANUP_BATCH_SIZE,
    });
    if (rows.length === 0) break;

    const { count } = await prisma.revokedToken.deleteMany({
      where: { jti: { in: rows.map((r) => r.jti) } },
    });
    deleted += count;
    if (rows.length < CLEANUP_BATCH_SIZE) break;
  }

  return deleted;
}

/**
 * Delete revoked sessions older than the cleanup window.
 * Session refresh tokens are removed by the ON DELETE CASCADE relation.
 */
async function cleanupSessions(): Promise<number> {
  const cutoff = new Date();
  cutoff.setDate(cutoff.getDate() - SESSION_CLEANUP_DAYS);

  const result = await prisma.session.deleteMany({
    where: {
      revokedAt: { lt: cutoff },
    },
  });

  return result.count;
}

/**
 * Run all cleanup jobs and return summary of deleted rows.
 *
 * @param prisma Prisma client (or fake) to run against. Defaults to the app client.
 * @param now    Reference time; defaults to the current time.
 */
export async function runCleanup(
  prisma: CleanupPrisma = defaultPrisma as unknown as CleanupPrisma,
  now: Date = new Date(),
): Promise<{
  sep10Challenges: number;
  refreshTokens: number;
  revokedTokens: number;
  sessions: number;
}> {
  const sep10Challenges = await cleanupSep10Challenges(prisma, now);
  const refreshTokens = await cleanupRefreshTokens(prisma, now);
  const revokedTokens = await cleanupRevokedTokens(prisma, now);

  return {
    sep10Challenges,
    refreshTokens,
    revokedTokens,
    sessions,
  };
}

export interface CleanupJobHandle {
  /** Stop the scheduled cleanup runs. */
  stop(): void;
}

/**
 * Start the cleanup job scheduler.
 * Runs cleanup at the configured interval.
 * Does NOT run immediately; call runCleanup() once before starting if needed.
 *
 * @param intervalSeconds Interval in seconds between runs. Uses config.cleanupIntervalSeconds if not provided.
 */
export function startCleanupJob(intervalSeconds?: number) {
  if (!config.cleanupEnabled) {
    logger.info("Cleanup job disabled (CLEANUP_ENABLED is not true)");
    return;
  }

  const interval = intervalSeconds ?? config.cleanupIntervalSeconds;

  if (interval <= 0) {
    logger.info("Cleanup job disabled (CLEANUP_INTERVAL_SECONDS <= 0)");
    return;
  }

  logger.info({ intervalSeconds: interval }, "Starting cleanup job");

  // Run immediately on startup
  runCleanup()
    .then((result) => {
      logger.info({ result }, "Initial cleanup complete");
    })
    .catch((error) => {
      logger.error(
        { error: error instanceof Error ? error.message : String(error) },
        "Cleanup job failed on startup"
      );
    });

  // Then run on interval. unref() so the timer never keeps the process alive.
  const intervalId = setInterval(async () => {
    try {
      const result = await runCleanup();
      logger.info({ result }, "Scheduled cleanup complete");
    } catch (error) {
      logger.error(
        { error: error instanceof Error ? error.message : String(error) },
        "Cleanup job failed"
      );
    }
  }, interval * 1000);
  intervalId.unref();

  return intervalId;
}

// Allow `npm run cleanup` (ts-node src/jobs/cleanup.ts) to run the job once.
if (require.main === module) {
  runCleanup()
    .then((result) => {
      logger.info({ result }, "Cleanup complete");
      return defaultPrisma.$disconnect();
    })
    .then(() => process.exit(0))
    .catch((error) => {
      logger.error(
        { error: error instanceof Error ? error.message : String(error) },
        "Cleanup job failed"
      );
      process.exit(1);
    });
}
