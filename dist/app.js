"use strict";
var __importDefault = (this && this.__importDefault) || function (mod) {
    return (mod && mod.__esModule) ? mod : { "default": mod };
};
Object.defineProperty(exports, "__esModule", { value: true });
exports.app = void 0;
const express_1 = __importDefault(require("express"));
const jose_1 = require("jose");
const stellar_sdk_1 = require("@stellar/stellar-sdk");
const config_1 = require("./config");
const sep10_1 = require("./services/sep10");
const errors_1 = require("./services/errors");
const requestValidation_1 = require("./requestValidation");
const auth_1 = require("./middleware/auth");
const rateLimit_1 = require("./middleware/rateLimit");
const db_1 = require("./db");
const logger_1 = require("./logger");
const pino_http_1 = __importDefault(require("pino-http"));
const metricsAuth_1 = require("./middleware/metricsAuth");
const metrics_1 = require("./metrics");
const jwks_1 = require("./jwks");
const players_1 = require("./services/players");
const httpHardening_1 = require("./httpHardening");
const requestValidation_2 = require("./requestValidation");
const app = (0, express_1.default)();
exports.app = app;
// Security headers, CORS allow-list and the size-limited JSON parser (with
// JSON error responses) apply to every route, health checks included.
(0, httpHardening_1.applyHttpHardening)(app);
// On-chain ids and timestamps are u64 (BigInt from Prisma); JSON has no
// BigInt, so emit them as decimal strings to avoid precision loss.
app.set("json replacer", (_key, value) => typeof value === "bigint" ? value.toString() : value);
// Health endpoints are registered before the JSON body parser and any
// auth/rate-limiting/logging middleware so they stay unauthenticated and
// generate no logging noise.
app.get("/healthz", (_req, res) => {
    res.status(200).json({ status: "ok" });
});
app.get("/readyz", async (_req, res) => {
    const timeoutMs = 2000;
    let timer;
    const timeout = new Promise((_, reject) => {
        timer = setTimeout(() => reject(new Error("readiness timeout")), timeoutMs);
    });
    try {
        await Promise.race([db_1.prisma.$queryRaw `SELECT 1`, timeout]);
        res.status(200).json({ status: "ok" });
    }
    catch (error) {
        logger_1.logger.error({ error: error instanceof Error ? error.message : String(error) }, "GET /readyz: readiness check failed");
        res.status(503).json({ status: "unavailable" });
    }
    finally {
        if (timer)
            clearTimeout(timer);
    }
});
// Pino HTTP middleware for automatic request/response logging
const pinoMiddleware = (0, pino_http_1.default)({
    logger: logger_1.logger,
    customLogLevel: (req, res, err) => {
        // eslint-disable-next-line @typescript-eslint/no-explicit-any
        if (res.statusCode >= 500 || err)
            return "error";
        // eslint-disable-next-line @typescript-eslint/no-explicit-any
        if (res.statusCode >= 400)
            return "warn";
        return "info";
    },
    customSuccessObject: (req, res) => ({
        method: req.method,
        url: req.url,
        // eslint-disable-next-line @typescript-eslint/no-explicit-any
        statusCode: res.statusCode,
        // eslint-disable-next-line @typescript-eslint/no-explicit-any
        duration: res.responseTime,
    }),
    customReceivedObject: (req) => ({
        method: req.method,
        url: req.url,
    }),
    customErrorMessage: (err, req, res) => {
        // pino-http types are incorrect, so we cast to unknown first
        // eslint-disable-next-line @typescript-eslint/no-explicit-any
        const request = req;
        // eslint-disable-next-line @typescript-eslint/no-explicit-any
        const response = res;
        return `${request.method || "UNKNOWN"} ${request.url || "UNKNOWN"} failed with status ${response.statusCode || "UNKNOWN"}: ${err instanceof Error ? err.message : String(err)}`;
    },
    // Redact sensitive fields from request/response
    redact: {
        paths: [
            "req.headers.authorization",
            "*.transaction",
            "*.refreshToken",
            "*.token",
            "error",
            "*.error",
        ],
        censor: "[REDACTED]",
    },
});
app.use(pinoMiddleware);
// Metrics endpoint must come before other routes to avoid being captured by request duration middleware
app.use("/metrics", metricsAuth_1.metricsAuthMiddleware);
app.get("/metrics", async (req, res) => {
    res.set("Content-Type", metrics_1.register.contentType);
    res.send(await metrics_1.register.metrics());
});
// Request duration tracking middleware
app.use((req, res, next) => {
    const end = metrics_1.httpRequestDuration.labels(req.method, (0, metrics_1.getRouteLabel)(req.url), "unknown").startTimer();
    res.on("finish", () => {
        end({ status: res.statusCode.toString() });
    });
    next();
});
// Manual request ID middleware to ensure consistent x-request-id header
app.use((req, res, next) => {
    req.requestId = (0, logger_1.generateRequestId)(req);
    (0, logger_1.attachRequestIdToResponse)(req, res);
    next();
});
// JWKS endpoint – exposes only public keys so verifiers can rotate without
// sharing secrets. max-age = max access token lifetime (15 min).
app.get("/.well-known/jwks.json", (_req, res) => {
    if (!config_1.config.signingKeys) {
        return res.status(503).json({ error: "JWKS not available in HS256 migration mode" });
    }
    res
        .set("Cache-Control", "public, max-age=900")
        .json((0, jwks_1.buildJwks)(config_1.config.signingKeys));
});
// Initialize rate limiting middleware
const rateLimitMiddleware = (0, rateLimit_1.initRateLimiting)(app);
function isValidAccount(account) {
    return typeof account === "string" && stellar_sdk_1.StrKey.isValidEd25519PublicKey(account);
}
/**
 * Map a SEP-10 verification failure to a stable error code so raw SDK /
 * exception messages never reach the client. Returns `null` for errors that
 * are not verification failures (e.g. database outages).
 */
function classifyAuthError(error) {
    return error instanceof errors_1.AuthError ? error.code : null;
}
// SEP-10 challenge endpoint — returns a server-signed challenge
// transaction that the client must sign and return.
app.get("/auth", rateLimitMiddleware.getAuth, rateLimitMiddleware.getAuthAccount, async (req, res) => {
    const requestId = req.requestId;
    const account = req.query.account;
    if (account === undefined || account === "") {
        logger_1.logger.warn({ requestId }, "GET /auth: missing account parameter");
        return res.status(400).json({ error: "account query parameter is required" });
    }
    const parsed = requestValidation_2.AccountQuery.safeParse({ account });
    if (!parsed.success) {
        logger_1.logger.warn({ requestId }, "GET /auth: invalid account format");
        return res.status(400).json({
            error: "invalid_request",
            details: parsed.error.issues.map((i) => ({
                path: i.path.join("."),
                message: i.message,
            })),
        });
    }
    try {
        const challenge = await (0, sep10_1.buildChallengeTx)(parsed.data.account);
        logger_1.logger.info({ requestId, account }, "GET /auth: challenge generated");
        metrics_1.authChallengesIssued.inc();
        res.json({ challenge });
    }
    catch (error) {
        logger_1.logger.error({ requestId, account, error: error instanceof Error ? error.message : String(error) }, "GET /auth: failed to build challenge");
        return res.status(500).json({ error: "Internal server error" });
    }
});
// SEP-10 verification endpoint — client submits the signed challenge
// transaction; server verifies it and issues an access token plus a rotating
// refresh token, with the role derived from on-chain / indexer state.
app.post("/auth", rateLimitMiddleware.postAuth, async (req, res) => {
    const requestId = req.requestId;
    const { transaction, account } = req.body;
    if (!transaction || !account) {
        logger_1.logger.warn({ requestId }, "POST /auth: missing transaction or account");
        return res
            .status(400)
            .json({ error: "transaction and account are required" });
    }
    if (typeof transaction !== "string" || transaction === "") {
        logger_1.logger.warn({ requestId }, "POST /auth: invalid transaction");
        return res.status(400).json({ error: "invalid transaction" });
    }
    if (!isValidAccount(account)) {
        logger_1.logger.warn({ requestId, account }, "POST /auth: invalid account");
        return res.status(400).json({ error: "invalid account" });
    }
    try {
        const verifiedAccount = await (0, sep10_1.verifyChallengeTx)(transaction, account);
        // Cap outstanding unconsumed challenges per account
        await (0, rateLimit_1.checkChallengeLimit)(account, config_1.config.maxUnconsumedChallengesPerAccount);
        const session = await (0, sep10_1.issueSession)(verifiedAccount);
        logger_1.logger.info({ requestId, account: verifiedAccount, jti: session.token.split(".")[1] }, "POST /auth: session issued");
        metrics_1.authVerifications.labels("ok").inc();
        res.json(session);
    }
    catch (error) {
        const code = classifyAuthError(error);
        if (code === null) {
            logger_1.logger.error({ requestId, error: error instanceof Error ? error.message : String(error) }, "POST /auth: unexpected error");
            return res.status(500).json({ error: "Internal server error" });
        }
        logger_1.logger.warn({ requestId, code }, `POST /auth: verification failed (${code})`);
        metrics_1.authVerifications.labels(code).inc();
        return res.status(401).json({ error: code });
    }
});
// Refresh endpoint — rotates the refresh token and re-derives the role.
app.post("/auth/refresh", rateLimitMiddleware.postAuthRefresh, async (req, res) => {
    const requestId = req.requestId;
    const { refreshToken } = req.body;
    if (!refreshToken || typeof refreshToken !== "string") {
        logger_1.logger.warn({ requestId }, "POST /auth/refresh: missing refreshToken");
        return res.status(400).json({ error: "refreshToken is required" });
    }
    try {
        const session = await (0, sep10_1.refreshSession)(refreshToken);
        logger_1.logger.info({ requestId, account: session.token.split(".")[1] }, "POST /auth/refresh: session refreshed");
        metrics_1.authRefreshes.labels("ok").inc();
        res.json(session);
    }
    catch (error) {
        if (error instanceof Error && error.message === "Invalid refresh token") {
            logger_1.logger.warn({ requestId }, "POST /auth/refresh: invalid refresh token");
            metrics_1.authRefreshes.labels("invalid").inc();
            return res.status(401).json({ error: "invalid_refresh_token" });
        }
        logger_1.logger.error({ requestId, error: error instanceof Error ? error.message : String(error) }, "POST /auth/refresh: unexpected error");
        metrics_1.authRefreshes.labels("error").inc();
        return res.status(500).json({ error: "Internal server error" });
    }
});
// Revoke token endpoint (admin only) — requireAuth must precede requireRole
// so req.user is populated before the role check runs.
// Rate limiting is applied to all admin endpoints.
app.post("/api/admin/tokens/revoke", rateLimitMiddleware.admin, auth_1.requireAuth, (0, auth_1.requireRole)(["admin"]), (0, requestValidation_1.validate)({ body: requestValidation_1.RevokeBody }), async (req, res) => {
    const requestId = req.requestId;
    const { token } = req.body;
    if (!token) {
        logger_1.logger.warn({ requestId }, "POST /api/admin/tokens/revoke: missing token");
        return res.status(400).json({ error: "Token is required" });
    }
    let jti;
    let exp = null;
    try {
        // Use the same asymmetric / migration verification logic as requireAuth.
        const { signingKeys, allowHs256Migration, jwtSecret } = config_1.config;
        let jtiValue;
        if (signingKeys) {
            const parts = token.split(".");
            if (parts.length !== 3)
                throw new Error("malformed");
            const header = JSON.parse(Buffer.from(parts[0], "base64url").toString());
            const kid = typeof header.kid === "string" ? header.kid : undefined;
            const pubKey = kid ? signingKeys.publicKeys.get(kid) : undefined;
            if (!pubKey)
                return res.status(400).json({ error: "Invalid token" });
            const { payload } = await (0, jose_1.jwtVerify)(token, pubKey, {
                algorithms: ["EdDSA"],
                issuer: config_1.config.jwtIssuer || undefined,
                audience: config_1.config.jwtAudience || undefined,
            });
            jtiValue = payload.jti;
            exp = typeof payload.exp === "number" ? payload.exp : null;
        }
        else if (allowHs256Migration) {
            // eslint-disable-next-line @typescript-eslint/no-require-imports
            const jwt = require("jsonwebtoken");
            const payload = jwt.verify(token, jwtSecret, {
                algorithms: ["HS256"],
                issuer: config_1.config.jwtIssuer || undefined,
                audience: config_1.config.jwtAudience || undefined,
            });
            jtiValue = payload.jti;
            exp = payload.exp ?? null;
        }
        else {
            return res.status(500).json({ error: "No verification key available" });
        }
        if (!jtiValue) {
            return res.status(400).json({ error: "Token does not contain a jti claim" });
        }
        jti = jtiValue;
    }
    catch {
        logger_1.logger.warn({ requestId }, "POST /api/admin/tokens/revoke: invalid token");
        return res.status(400).json({ error: "Invalid token" });
    }
    // Store the token expiry so cleanup can properly track when to delete the revocation
    await db_1.prisma.revokedToken.create({
        data: {
            jti,
            expiresAt: exp ? new Date(exp * 1000) : undefined,
        },
    });
    logger_1.logger.info({ requestId, jti }, "POST /api/admin/tokens/revoke: token revoked");
    metrics_1.tokensRevoked.inc();
    return res.json({ revoked: true });
});
// Protected route — returns the authenticated caller's token claims.
// Unregistered wallets may call this route (onboarding scope).
app.get("/api/tokens/me", auth_1.requireAuthAllowUnknown, async (req, res) => {
    const requestId = req.requestId;
    const { sub, role, jti, scope } = req.user;
    logger_1.logger.info({ requestId, sub, role, jti }, "GET /api/tokens/me: token claims returned");
    return res.json({ sub, role, jti, ...(scope !== undefined ? { scope } : {}) });
});
// Player discovery endpoint — scouts only
// GET /api/players?region=NG&position=FW&minLevel=2&cursor=...&limit=...
app.get("/api/players", auth_1.requireAuth, (0, auth_1.requireRole)(["scout", "admin"]), async (req, res) => {
    const { sub: scoutWallet, role } = req.user;
    const { region, position, minLevel, cursor, limit } = req.query;
    try {
        const result = await (0, players_1.listPlayers)(scoutWallet, {
            region: region,
            position: position,
            minLevel: minLevel ? parseInt(minLevel, 10) : undefined,
        }, cursor, limit ? parseInt(limit, 10) : 20);
        res.json(result);
    }
    catch (error) {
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
        console.error("GET /api/players: unexpected error", error);
        return res.status(500).json({ error: "Internal server error" });
    }
});
// Single player endpoint — scout or the player themselves
// GET /api/players/:playerId
app.get("/api/players/:playerId", auth_1.requireAuth, async (req, res) => {
    const { sub: requesterWallet, role } = req.user;
    const { playerId } = req.params;
    if (!/^\d{1,20}$/.test(playerId)) {
        return res.status(400).json({ error: "invalid_player_id" });
    }
    try {
        const player = await (0, players_1.getPlayer)(BigInt(playerId), requesterWallet, role);
        if (!player) {
            return res.status(404).json({ error: "player_not_found" });
        }
        res.json(player);
    }
    catch (error) {
        console.error("GET /api/players/:playerId: unexpected error", error);
        return res.status(500).json({ error: "Internal server error" });
    }
});
//# sourceMappingURL=app.js.map