import express, { type Express, type NextFunction, type Request, type Response, type RequestHandler } from "express";
import { createEvidenceRouter, type EvidenceDatabase } from "./routes/evidence";
import type { EvidenceGrantChecker } from "./services/evidenceGrantChecker";
import { requireAuth } from "./middleware/auth";
import { logger } from "./logger";

export interface EvidenceAppDependencies {
  database: EvidenceDatabase;
  grantChecker: EvidenceGrantChecker;
  masterKey: Buffer;
  /**
   * Authenticator for the evidence routes. Defaults to the shared
   * `requireAuth` middleware (EdDSA + revocation checks).
   */
  authenticate?: RequestHandler;
}

/**
 * Standalone app for the evidence key-wrapping API (#1775). Dependencies are
 * injected so the API can be mounted by a server process that owns the
 * database pool, master key and on-chain grant checker.
 */
export function createApp(dependencies: EvidenceAppDependencies): Express {
  const app = express();
  app.use(express.json());
  app.use(
    "/api/evidence",
    createEvidenceRouter({
      database: dependencies.database,
      grantChecker: dependencies.grantChecker,
      masterKey: dependencies.masterKey,
      authenticate: dependencies.authenticate ?? requireAuth,
    })
  );
  app.use((error: unknown, req: Request, res: Response, _next: NextFunction) => {
    // Log only name/message/path: never request bodies or key material.
    logger.error(
      {
        err: error instanceof Error ? { name: error.name, message: error.message } : String(error),
        path: req.path,
      },
      "evidence API: unhandled error"
    );
    res.status(500).json({ error: "Internal server error" });
  });
  return app;
}
