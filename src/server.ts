import { app } from "./app";
import { prisma } from "./db";
import { startCleanupJob } from "./jobs/cleanup";
import { logger } from "./logger";
import { getShutdownTimeoutMs, shutdown } from "./shutdown";

export { shutdown };

const PORT = process.env.PORT ? parseInt(process.env.PORT, 10) : 3000;

// Only listen when run directly (`node dist/server.js`), so importing this
// module (CI's start-path check, tests) has no side effects.
if (require.main === module) {
  const server = app.listen(PORT, () => {
    logger.info(`ScoutChain backend listening on port ${PORT}`);

    // Start the cleanup job
    startCleanupJob();
  });

  // Sensible keep-alive/header timeouts. headersTimeout must be greater than
  // keepAliveTimeout so the server does not close connections prematurely.
  server.keepAliveTimeout = 65_000;
  server.headersTimeout = 66_000;

  function handleSignal(signal: string): void {
    // shutdown() ignores repeat signals while one shutdown is in progress.
    void shutdown({
      server,
      prisma,
      signal,
      timeoutMs: getShutdownTimeoutMs(),
    });
  }

  process.on("SIGTERM", () => handleSignal("SIGTERM"));
  process.on("SIGINT", () => handleSignal("SIGINT"));
}
