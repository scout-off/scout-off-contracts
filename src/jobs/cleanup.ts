import { prisma } from "../db";
import { config } from "../config";
import { logger } from "../logger";

/**
 * Maximum access token TTL in seconds (15 minutes).
 * Used as a fallback when expires_at is NULL in revoked_tokens.
 */
const MAX_ACCESS_TOKEN_TTL_SECONDS = 15 * 60;

/**
 * Cleanup policy intervals (in days/seconds)
 */
const CHALLENGE_CLEANUP_DAYS = 1;
const REFRESH_TOKEN_CLEANUP_DAYS = 1;
const REFRESH_TOKEN_REVOKED_CLEANUP_DAYS = 1;
const SESSION_CLEANUP_DAYS = 1;

/**
 * Delete expired SEP-10 challenges that are older than the cleanup window.
 */
async function cleanupSep10Challenges(): Promise<number> {
  const cutoff = new Date();
  cutoff.setDate(cutoff.getDate() - CHALLENGE_CLEANUP_DAYS);

  const result = await prisma.sep10Challenge.deleteMany({
    where: {
      expiresAt: { lt: cutoff },
    },
  });

  return result.count;
}

/**
 * Delete expired refresh tokens and revoked refresh tokens older than the cleanup window.
 */
async function cleanupRefreshTokens(): Promise<number> {
  const cutoff = new Date();
  cutoff.setDate(cutoff.getDate() - REFRESH_TOKEN_CLEANUP_DAYS);

  // Delete tokens that expired or were revoked more than the cleanup window ago
  const result = await prisma.refreshToken.deleteMany({
    where: {
      OR: [
        { expiresAt: { lt: cutoff } },
        { revokedAt: { lt: cutoff } },
      ],
    },
  });

  return result.count;
}

/**
 * Delete revoked tokens where the expiry has passed.
 * Falls back to created_at + max_ttl if expires_at is NULL.
 */
async function cleanupRevokedTokens(): Promise<number> {
  const now = new Date();
  const maxTtlMs = MAX_ACCESS_TOKEN_TTL_SECONDS * 1000;

  // Delete tokens where expires_at < now, OR (expires_at is NULL and created_at + maxTtl < now)
  const result = await prisma.$executeRaw`
    DELETE FROM revoked_tokens
    WHERE expires_at < ${now}
       OR (expires_at IS NULL AND created_at + INTERVAL '1 second' * ${MAX_ACCESS_TOKEN_TTL_SECONDS} < ${now})
  `;

  return result as number;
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
 */
export async function runCleanup(): Promise<{
  sep10Challenges: number;
  refreshTokens: number;
  revokedTokens: number;
  sessions: number;
}> {
  const sep10Challenges = await cleanupSep10Challenges();
  const refreshTokens = await cleanupRefreshTokens();
  const revokedTokens = await cleanupRevokedTokens();
  const sessions = await cleanupSessions();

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
export function startCleanupJob(
  intervalSeconds?: number
): CleanupJobHandle | undefined {
  const interval = intervalSeconds ?? config.cleanupIntervalSeconds;

  if (interval <= 0) {
    logger.info("Cleanup job disabled (CLEANUP_INTERVAL_SECONDS <= 0)");
    return undefined;
  }

  logger.info({ intervalSeconds: interval }, "Starting cleanup job");

  // Run immediately on startup
  runCleanup()
    .then((result) => {
      logger.info({ result }, "Initial cleanup complete");
    })
    .catch((error) => {
      logger.error({ err: error }, "Cleanup job failed on startup");
    });

  // Then run on interval
  const intervalId = setInterval(async () => {
    try {
      const result = await runCleanup();
      logger.info({ result }, "Scheduled cleanup complete");
    } catch (error) {
      logger.error({ err: error }, "Cleanup job failed");
    }
  }, interval * 1000);

  // Do not keep the event loop alive solely for the cleanup interval.
  if (typeof intervalId.unref === "function") {
    intervalId.unref();
  }

  return {
    stop(): void {
      clearInterval(intervalId);
    },
  };
}

// Direct-execution entry point: `npm run cleanup` runs one pass and exits.
if (require.main === module) {
  runCleanup()
    .then((result) => {
      logger.info({ result }, "Cleanup pass complete");
      process.exit(0);
    })
    .catch((error) => {
      logger.error({ err: error }, "Cleanup pass failed");
      process.exit(1);
    });
}
