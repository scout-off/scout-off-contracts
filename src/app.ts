import express, { Request, Response, NextFunction } from "express";
import { jwtVerify as joseVerify } from "jose";
import { StrKey } from "@stellar/stellar-sdk";
import { config } from "./config";
import {
  buildChallengeTx,
  verifyChallengeTx,
  issueSession,
  refreshSession,
  revokeRefreshToken,
} from "./services/sep10";
import { AuthError } from "./services/errors";
import { validate, RevokeBody, AccountQuery } from "./requestValidation";
import { requireAuth, requireAuthAllowUnknown, requireRole } from "./middleware/auth";
import { initRateLimiting, checkChallengeLimit } from "./middleware/rateLimit";
import { prisma } from "./db";
import { logger, generateRequestId } from "./logger";
import pinoHttp from "pino-http";
import { metricsAuthMiddleware } from "./middleware/metricsAuth";
import {
  httpRequestDuration,
  routeLabel,
  authChallengesIssued,
  authVerifications,
  authRefreshes,
  tokensRevoked,
  register,
} from "./metrics";
import { buildJwks } from "./jwks";
import { listPlayers, getPlayer } from "./services/players";
import { getMe } from "./services/me";
import { applyHttpHardening } from "./httpHardening";
import { asyncHandler } from "./http/asyncHandler";
import { buildStellarToml, STELLAR_TOML_PATH } from "./stellarToml";
import {
  checkCookieCsrf,
  clearRefreshCookie,
  cookieModeEnabled,
  readRefreshCookie,
  sendSession,
} from "./refreshCookie";
import { createEvidenceRouter } from "./routes/evidence";
import {
  createSorobanGrantChecker,
  grantCheckerConfigFromEnv,
} from "./services/evidenceGrantChecker";
import { loadOpenApiDocument } from "./openapi";

const app = express();

// Security headers, CORS allow-list and the size-limited JSON parser (with
// JSON error responses) apply to every route, health checks included.
applyHttpHardening(app);

// On-chain ids and timestamps are u64 (BigInt from Prisma); JSON has no
// BigInt, so emit them as decimal strings to avoid precision loss.
app.set("json replacer", (_key: string, value: unknown) =>
  typeof value === "bigint" ? value.toString() : value
);

// Health endpoints are registered before the JSON body parser and any
// auth/rate-limiting/logging middleware so they stay unauthenticated and
// generate no logging noise.
app.get("/healthz", (_req: Request, res: Response) => {
  res.status(200).json({ status: "ok" });
});

app.get("/readyz", async (_req: Request, res: Response) => {
  const timeoutMs = config.readinessTimeoutMs;
  let timer: NodeJS.Timeout | undefined;
  const timeout = new Promise<never>((_, reject) => {
    timer = setTimeout(() => reject(new Error("readiness timeout")), timeoutMs);
  });

  try {
    await Promise.race([prisma.$queryRaw`SELECT 1`, timeout]);
    res.status(200).json({ status: "ok" });
  } catch (error) {
    logger.error(
      { error: error instanceof Error ? error.message : String(error) },
      "GET /readyz: readiness check failed"
    );
    res.status(503).json({ status: "unavailable" });
  } finally {
    if (timer) clearTimeout(timer);
  }
});

// SEP-1 stellar.toml — how SEP-10 wallets discover WEB_AUTH_ENDPOINT and the
// SIGNING_KEY that signs challenges. Public and unauthenticated; the CORS
// middleware answers it with a wildcard origin as SEP-1 requires.
const stellarToml = buildStellarToml(config);
app.get(STELLAR_TOML_PATH, (_req: Request, res: Response) => {
  res
    .set("Content-Type", "text/plain; charset=utf-8")
    .set("Cache-Control", "public, max-age=300")
    .send(stellarToml);
});

// Strip the query string from a URL before it is written to logs so that
// sensitive query parameters (e.g. a metrics token) can never leak.
function stripQuery(url: string | undefined): string | undefined {
  if (!url) return url;
  const idx = url.indexOf("?");
  return idx === -1 ? url : url.slice(0, idx);
}

// Pino HTTP middleware for automatic request/response logging. It owns the
// request id: the caller's x-request-id is reused when it is a safe token,
// echoed on the response and attached to every log line for the request.
// Request bodies are never logged and sensitive headers are redacted by the
// shared logger (src/logger.ts).
const pinoMiddleware = pinoHttp({
  logger,
  autoLogging: {
    // Never auto-log /metrics requests; their query string may carry a token.
    ignore: (req) => {
      const url = (req as Request).url || "";
      return url === "/metrics" || url.startsWith("/metrics?") || url.startsWith("/metrics/");
    },
  },
  genReqId: (req, res) => {
    const id = generateRequestId(req as Request);
    res.setHeader("x-request-id", id);
    return id;
  },
  customLogLevel: (req, res, err) => {
    // eslint-disable-next-line @typescript-eslint/no-explicit-any
    if ((res as any).statusCode >= 500 || err) return "error";
    // eslint-disable-next-line @typescript-eslint/no-explicit-any
    if ((res as any).statusCode >= 400) return "warn";
    return "info";
  },
  customSuccessObject: (req, res) => ({
    requestId: req.id,
    method: (req as Request).method,
    url: stripQuery((req as Request).url),
    // eslint-disable-next-line @typescript-eslint/no-explicit-any
    statusCode: (res as any).statusCode,
    // eslint-disable-next-line @typescript-eslint/no-explicit-any
    duration: (res as any).responseTime,
  }),
  customErrorObject: (req, _res, _err, val) => ({ ...val, requestId: req.id }),
  customReceivedObject: (req) => ({
    requestId: req.id,
    method: (req as Request).method,
    url: stripQuery((req as Request).url),
  }),
  customErrorMessage: (err, req, res) => {
    // pino-http types are incorrect, so we cast to unknown first
    // eslint-disable-next-line @typescript-eslint/no-explicit-any
    const request = req as any;
    // eslint-disable-next-line @typescript-eslint/no-explicit-any
    const response = res as any;
    return `${request.method || "UNKNOWN"} ${stripQuery(request.url) || "UNKNOWN"} failed with status ${response.statusCode || "UNKNOWN"}: ${err instanceof Error ? err.message : String(err)}`;
  },
});

app.use(pinoMiddleware);

// Metrics endpoint must come before other routes to avoid being captured by request duration middleware
app.use("/metrics", metricsAuthMiddleware);
app.get(
  "/metrics",
  asyncHandler(async (req: Request, res: Response) => {
    res.set("Content-Type", register.contentType);
    res.send(await register.metrics());
  })
);

// Request duration tracking middleware
app.use((req: Request, res: Response, next: NextFunction) => {
  const end = httpRequestDuration.startTimer();
  res.on("finish", () => {
    // req.route is only known once routing ran, so label on finish.
    end({ method: req.method, route: routeLabel(req), status: String(res.statusCode) });
  });
  next();
});

// Manual request ID middleware to ensure consistent x-request-id header
app.use((req: Request, res: Response, next: NextFunction) => {
  const requestId = String(req.id);
  (req as Request & { requestId?: string }).requestId = requestId;
  // Include the request id in JSON error bodies so users can quote it to support.
  const json = res.json.bind(res);
  res.json = (body?: unknown) => {
    if (
      res.statusCode >= 400 &&
      body !== null &&
      typeof body === "object" &&
      !Array.isArray(body) &&
      "error" in body &&
      !("requestId" in body)
    ) {
      return json({ ...body, requestId });
    }
    return json(body);
  };
  next();
});

// JWKS endpoint – exposes only public keys so verifiers can rotate without
// sharing secrets. max-age = max access token lifetime (15 min).
app.get("/.well-known/jwks.json", (_req: Request, res: Response) => {
  if (!config.signingKeys) {
    return res.status(503).json({ error: "JWKS not available in HS256 migration mode" });
  }
  res
    .set("Cache-Control", "public, max-age=900")
    .json(buildJwks(config.signingKeys));
});

// Machine-readable description of the auth API (docs/openapi.yaml).
app.get("/openapi.json", (_req: Request, res: Response) => {
  try {
    res.set("Cache-Control", "public, max-age=300").json(loadOpenApiDocument());
  } catch (error) {
    logger.error(
      { error: error instanceof Error ? error.message : String(error) },
      "GET /openapi.json: failed to load spec"
    );
    res.status(500).json({ error: "Internal server error" });
  }
});

// Initialize rate limiting middleware
const rateLimitMiddleware = initRateLimiting(app);

function isValidAccount(account: unknown): account is string {
  return typeof account === "string" && StrKey.isValidEd25519PublicKey(account);
}

/**
 * Map a SEP-10 verification failure to a stable error code so raw SDK /
 * exception messages never reach the client. Returns `null` for errors that
 * are not verification failures (e.g. database outages).
 */
function classifyAuthError(error: unknown): string | null {
  return error instanceof AuthError ? error.code : null;
}

/**
 * Loggable description of an unexpected error on the auth routes. Only the
 * error type is kept: SDK / token library messages can embed the challenge
 * XDR, account ids or token fragments.
 */
function authErrorType(error: unknown): string {
  return error instanceof Error ? error.name : typeof error;
}

// SEP-10 challenge endpoint — returns a server-signed challenge
// transaction that the client must sign and return.
app.get(
  "/auth",
  rateLimitMiddleware.getAuth,
  rateLimitMiddleware.getAuthAccount,
  async (req: Request, res: Response) => {
  const requestId = (req as Request & { requestId?: string }).requestId;
  const account = req.query.account;
  if (account === undefined || account === "") {
    logger.warn({ requestId }, "GET /auth: missing account parameter");
    return res.status(400).json({ error: "account query parameter is required" });
  }
  const parsed = AccountQuery.safeParse({ account });
  if (!parsed.success) {
    logger.warn({ requestId }, "GET /auth: invalid account format");
    return res.status(400).json({
      error: "invalid_request",
      details: parsed.error.issues.map((i) => ({
        path: i.path.join("."),
        message: i.message,
      })),
    });
  }

  const homeDomain = req.query.home_domain;
  if (homeDomain !== undefined && homeDomain !== "" && homeDomain !== config.homeDomain) {
    logger.warn({ requestId, homeDomain }, "GET /auth: unsupported home_domain");
    return res.status(400).json({ error: "invalid_home_domain" });
  }

  try {
    const challenge = await buildChallengeTx(parsed.data.account);
    logger.info({ requestId, account }, "GET /auth: challenge generated");
    authChallengesIssued.inc();
    // SEP-10 wire format: `transaction` + `network_passphrase`. `challenge` is
    // a temporary legacy alias kept for the current frontend.
    res.json({
      transaction: challenge,
      network_passphrase: config.networkPassphrase,
      challenge,
    });
  } catch (error) {
    logger.error(
      { requestId, account, errorType: authErrorType(error) },
      "GET /auth: failed to build challenge"
    );
    return res.status(500).json({ error: "Internal server error" });
  }
});

// SEP-10 verification endpoint — client submits the signed challenge
// transaction; server verifies it and issues an access token plus a rotating
// refresh token, with the role derived from on-chain / indexer state.
app.post(
  "/auth",
  rateLimitMiddleware.postAuth,
  async (req: Request, res: Response) => {
  const requestId = (req as Request & { requestId?: string }).requestId;
  const body = (req.body ?? {}) as {
    transaction?: unknown;
    challenge?: unknown;
    account?: unknown;
  };
  // SEP-10 sends only `transaction`; `challenge` is a temporary legacy alias.
  const transaction = body.transaction ?? body.challenge;
  const account = body.account;

  if (transaction === undefined || transaction === null || transaction === "") {
    logger.warn({ requestId }, "POST /auth: missing transaction");
    return res.status(400).json({ error: "transaction is required" });
  }
  if (typeof transaction !== "string") {
    logger.warn({ requestId }, "POST /auth: invalid transaction");
    return res.status(400).json({ error: "invalid transaction" });
  }
  if (account !== undefined && account !== null && account !== "" && !isValidAccount(account)) {
    logger.warn({ requestId, account }, "POST /auth: invalid account");
    return res.status(400).json({ error: "invalid account" });
  }

  try {
    // `account` is optional in SEP-10: when omitted the account is taken from
    // the challenge transaction itself.
    const verifiedAccount = await verifyChallengeTx(
      transaction,
      typeof account === "string" && account !== "" ? account : undefined
    );
    
    // Cap outstanding unconsumed challenges per account
    await checkChallengeLimit(verifiedAccount, config.maxUnconsumedChallengesPerAccount);
    
    const session = await issueSession(verifiedAccount);

    logger.info(
      { requestId, account: verifiedAccount, jti: session.token.split(".")[1] },
      "POST /auth: session issued"
    );
    authVerifications.labels("ok").inc();
    sendSession(res, session);
  } catch (error) {
    const code = classifyAuthError(error);
    if (code === null) {
      logger.error({ requestId, errorType: authErrorType(error) }, "POST /auth: unexpected error");
      return res.status(500).json({ error: "Internal server error" });
    }
    logger.warn({ requestId, code }, `POST /auth: verification failed (${code})`);
    authVerifications.labels(code).inc();
    return res.status(401).json({ error: code });
  }
});

/**
 * Find the refresh token a request presents. In cookie mode the sc_rt cookie
 * wins when present, and a cookie-authenticated request must pass the CSRF
 * checks; otherwise the token comes from the JSON body (`refreshToken`).
 */
function presentedRefreshToken(
  req: Request
): { token?: string; fromCookie: boolean; csrfError?: string } {
  if (cookieModeEnabled()) {
    const cookieToken = readRefreshCookie(req);
    if (cookieToken) {
      const csrfError = checkCookieCsrf(req);
      return csrfError
        ? { fromCookie: true, csrfError }
        : { token: cookieToken, fromCookie: true };
    }
  }
  const { refreshToken } = (req.body ?? {}) as { refreshToken?: unknown };
  return {
    token: typeof refreshToken === "string" && refreshToken ? refreshToken : undefined,
    fromCookie: false,
  };
}

// Refresh endpoint — rotates the refresh token and re-derives the role.
app.post("/auth/refresh", rateLimitMiddleware.postAuthRefresh, async (req: Request, res: Response) => {
  const requestId = (req as Request & { requestId?: string }).requestId;
  const presented = presentedRefreshToken(req);

  if (presented.csrfError) {
    logger.warn(
      { requestId, code: presented.csrfError },
      "POST /auth/refresh: cookie request failed CSRF checks"
    );
    authRefreshes.labels("csrf").inc();
    return res.status(403).json({ error: presented.csrfError });
  }
  const refreshToken = presented.token;
  if (!refreshToken) {
    logger.warn({ requestId }, "POST /auth/refresh: missing refreshToken");
    return res.status(400).json({ error: "refreshToken is required" });
  }

  try {
    const session = await refreshSession(refreshToken);
    logger.info(
      { requestId, account: session.token.split(".")[1] },
      "POST /auth/refresh: session refreshed"
    );
    authRefreshes.labels("ok").inc();
    sendSession(res, session);
  } catch (error) {
    if (error instanceof AuthError && error.code === "invalid_refresh_token") {
      logger.warn({ requestId }, "POST /auth/refresh: invalid refresh token");
      authRefreshes.labels("invalid_refresh_token").inc();
      // A dead cookie is useless to the browser; drop it.
      if (presented.fromCookie) clearRefreshCookie(res);
      return res.status(401).json({ error: "invalid_refresh_token" });
    }
    logger.error(
      { requestId, errorType: authErrorType(error) },
      "POST /auth/refresh: unexpected error"
    );
    authRefreshes.labels("error").inc();
    return res.status(500).json({ error: "Internal server error" });
  }
});

// Logout endpoint — revokes the presented refresh token (cookie or body) and,
// in cookie mode, clears the sc_rt cookie. Idempotent: an unknown or already
// revoked token still yields 204 so clients can always finish logging out.
app.post("/auth/logout", rateLimitMiddleware.postAuthRefresh, async (req: Request, res: Response) => {
  const requestId = (req as Request & { requestId?: string }).requestId;
  const presented = presentedRefreshToken(req);

  if (presented.csrfError) {
    logger.warn(
      { requestId, code: presented.csrfError },
      "POST /auth/logout: cookie request failed CSRF checks"
    );
    return res.status(403).json({ error: presented.csrfError });
  }

  try {
    if (presented.token) {
      await revokeRefreshToken(presented.token);
    }
  } catch (error) {
    logger.error(
      { requestId, error: error instanceof Error ? error.message : String(error) },
      "POST /auth/logout: unexpected error"
    );
    return res.status(500).json({ error: "Internal server error" });
  }

  if (cookieModeEnabled()) clearRefreshCookie(res);
  logger.info({ requestId }, "POST /auth/logout: logged out");
  return res.status(204).end();
});

// Revoke token endpoint (admin only) — requireAuth must precede requireRole
// so req.user is populated before the role check runs.
// Rate limiting is applied to all admin endpoints.
app.post(
  "/api/admin/tokens/revoke",
  rateLimitMiddleware.admin,
  requireAuth,
  requireRole(["admin"]),
  validate({ body: RevokeBody }),
  async (req: Request, res: Response) => {
    const requestId = (req as Request & { requestId?: string }).requestId;
    const { token } = req.body;

    if (!token) {
      logger.warn({ requestId }, "POST /api/admin/tokens/revoke: missing token");
      return res.status(400).json({ error: "Token is required" });
    }

    if (typeof token !== "string") {
      logger.warn({ requestId }, "POST /api/admin/tokens/revoke: token is not a string");
      return res.status(400).json({ error: "Token must be a string" });
    }

    let jti: string;
    let exp: number | null = null;

    try {
      // Use the same asymmetric / migration verification logic as requireAuth.
      const { signingKeys, allowHs256Migration, jwtSecret } = config;
      let jtiValue: string | undefined;

      if (signingKeys) {
        const parts = token.split(".");
        if (parts.length !== 3) throw new Error("malformed");
        const header = JSON.parse(Buffer.from(parts[0], "base64url").toString());
        const kid = typeof header.kid === "string" ? header.kid : undefined;
        const pubKey = kid ? signingKeys.publicKeys.get(kid) : undefined;
        if (!pubKey) return res.status(400).json({ error: "Invalid token" });
        const { payload } = await joseVerify(token, pubKey, {
          algorithms: ["EdDSA"],
          issuer: config.jwtIssuer || undefined,
          audience: config.jwtAudience || undefined,
        });
        jtiValue = payload.jti as string | undefined;
        exp = typeof payload.exp === "number" ? payload.exp : null;
      } else if (allowHs256Migration) {
        // eslint-disable-next-line @typescript-eslint/no-require-imports
        const jwt = require("jsonwebtoken") as typeof import("jsonwebtoken");
        const payload = jwt.verify(token, jwtSecret, {
          algorithms: ["HS256"],
          issuer: config.jwtIssuer || undefined,
          audience: config.jwtAudience || undefined,
        }) as {
          jti?: string;
          exp?: number;
        };
        jtiValue = payload.jti;
        exp = payload.exp ?? null;
      } else {
        return res.status(500).json({ error: "No verification key available" });
      }

      if (!jtiValue) {
        return res.status(400).json({ error: "Token does not contain a jti claim" });
      }
      jti = jtiValue;
    } catch {
      logger.warn({ requestId }, "POST /api/admin/tokens/revoke: invalid token");
      return res.status(400).json({ error: "Invalid token" });
    }

    // Store the token expiry so cleanup can properly track when to delete the revocation.
    // Revocation is idempotent: a duplicate jti is reported as alreadyRevoked.
    let alreadyRevoked = false;
    try {
      await prisma.revokedToken.create({
        data: {
          jti,
          expiresAt: exp ? new Date(exp * 1000) : undefined,
        },
      });
    } catch (error) {
      const code = (error as { code?: string } | null)?.code;
      if (code === "P2002") {
        alreadyRevoked = true;
      } else {
        logger.error(
          { requestId, jti, error: error instanceof Error ? error.message : String(error) },
          "POST /api/admin/tokens/revoke: failed to persist revocation"
        );
        return res.status(500).json({ error: "Internal server error" });
      }
    }

    if (alreadyRevoked) {
      logger.info({ requestId, jti }, "POST /api/admin/tokens/revoke: token already revoked");
      return res.json({ revoked: true, alreadyRevoked: true });
    }

    logger.info({ requestId, jti }, "POST /api/admin/tokens/revoke: token revoked");
    tokensRevoked.inc();
    return res.json({ revoked: true, alreadyRevoked: false });
  }
);

// Protected route — returns the authenticated caller's token claims.
// Unregistered wallets may call this route (onboarding scope).
app.get("/api/tokens/me", requireAuthAllowUnknown, async (req: Request, res: Response) => {
  const requestId = (req as Request & { requestId?: string }).requestId;
  const { sub, role, jti, scope } = req.user!;

  logger.info(
    { requestId, sub, role, jti },
    "GET /api/tokens/me: token claims returned"
  );
  return res.json({ sub, role, jti, ...(scope !== undefined ? { scope } : {}) });
});

// Protected route — returns the caller's role, scope and indexed profile
// (player, scout + subscriptions, validator or admin) in one call (#2053).
// Unregistered wallets may call this route and get no profile block.
app.get("/api/me", requireAuthAllowUnknown, async (req: Request, res: Response) => {
  const requestId = (req as Request & { requestId?: string }).requestId;
  const { sub, role, scope } = req.user!;

  try {
    const me = await getMe(sub, role, scope);
    logger.info({ requestId, sub, role }, "GET /api/me: profile returned");
    return res.json(me);
  } catch (err) {
    logger.error({ requestId, sub, role, err }, "GET /api/me: lookup failed");
    return res.status(500).json({ error: "Failed to load profile" });
  }
});

// Player discovery endpoint — scouts only
// GET /api/players?region=NG&position=ST&minLevel=2&cursor=...&limit=...
app.get(
  "/api/players",
  requireAuth,
  requireRole(["scout", "admin"]),
  async (req: Request, res: Response) => {
    const { sub: scoutWallet } = req.user!;
    const { region, position, minLevel, cursor, limit } = req.query;

    try {
      const result = await listPlayers(
        scoutWallet,
        {
          region: region as string | undefined,
          position: position as string | undefined,
          minLevel: minLevel ? parseInt(minLevel as string, 10) : undefined,
        },
        cursor as string | null,
        limit ? parseInt(limit as string, 10) : 20
      );

      res.json(result);
    } catch (error) {
      if (error instanceof Error) {
        if (error.message === "Invalid region code") {
          return res.status(400).json({ error: "invalid_region" });
        }
        if (error.message === "Invalid position code") {
          return res.status(400).json({ error: "invalid_position" });
        }
        if (error.message === "Invalid minLevel") {
          return res.status(400).json({ error: "invalid_min_level" });
        }
        if (error.message === "Invalid cursor") {
          return res.status(400).json({ error: "invalid_cursor" });
        }
      }
      logger.error(
        { requestId: req.id, error: error instanceof Error ? error.message : String(error) },
        "GET /api/players: unexpected error"
      );
      return res.status(500).json({ error: "Internal server error" });
    }
  }
);

// Single player endpoint — scout or the player themselves
// GET /api/players/:playerId
app.get(
  "/api/players/:playerId",
  requireAuth,
  async (req: Request, res: Response) => {
    const { sub: requesterWallet, role } = req.user!;
    const { playerId } = req.params;

    if (!/^\d{1,20}$/.test(playerId)) {
      return res.status(400).json({ error: "invalid_player_id" });
    }

    try {
      const player = await getPlayer(BigInt(playerId), requesterWallet, role);

      if (!player) {
        return res.status(404).json({ error: "player_not_found" });
      }

      res.json(player);
    } catch (error) {
      logger.error(
        { requestId: req.id, error: error instanceof Error ? error.message : String(error) },
        "GET /api/players/:playerId: unexpected error"
      );
      return res.status(500).json({ error: "Internal server error" });
    }
  }
);

// Evidence key-release API (#1775). Mounted only when EVIDENCE_MASTER_KEY is
// configured; the shared requireAuth middleware verifies EdDSA tokens and
// enforces jti/session revocation.
if (config.evidenceMasterKey) {
  try {
    const grantChecker = createSorobanGrantChecker(
      grantCheckerConfigFromEnv(process.env, config.networkPassphrase)
    );
    app.use(
      "/api/evidence",
      createEvidenceRouter({
        database: {
          query: async <Row extends Record<string, unknown>>(
            text: string,
            values?: unknown[]
          ) => {
            const rows = await prisma.$queryRawUnsafe<Row[]>(text, ...(values ?? []));
            return { rows, rowCount: rows.length };
          },
        },
        grantChecker,
        masterKey: config.evidenceMasterKey,
        authenticate: requireAuth,
      })
    );
  } catch (error) {
    logger.error(
      { error: error instanceof Error ? error.message : String(error) },
      "Evidence API disabled: invalid Soroban grant checker configuration"
    );
  }
}

export { app };
