"use strict";
Object.defineProperty(exports, "__esModule", { value: true });
exports.UNKNOWN_ROLE = void 0;
exports.isTokenRevoked = isTokenRevoked;
exports.clearSessionRevocationCache = clearSessionRevocationCache;
exports.isSessionRevoked = isSessionRevoked;
exports.verifyToken = verifyToken;
exports.requireAuth = requireAuth;
exports.requireAuthAllowUnknown = requireAuthAllowUnknown;
exports.requireRole = requireRole;
const jose_1 = require("jose");
const db_1 = require("../db");
const config_1 = require("../config");
// Sentinel role assigned to wallets that have not registered as any known role.
// Tokens carrying this role are only accepted by routes that explicitly opt in
// via `requireAuth({ allowUnknown: true })`.
exports.UNKNOWN_ROLE = "unknown";
async function isTokenRevoked(jti) {
    if (!jti) {
        return false;
    }
    const existingRevocation = await db_1.prisma.revokedToken.findUnique({
        where: { jti },
    });
    return !!existingRevocation;
}
// Session revocation lookups (#1978) are cached briefly so requireAuth does
// not hit the database on every request; revoking a session clears its entry.
const SESSION_CACHE_TTL_MS = 30000;
const sessionRevocationCache = new Map();
function clearSessionRevocationCache(sessionIds) {
    if (!sessionIds) {
        sessionRevocationCache.clear();
        return;
    }
    for (const sid of sessionIds) {
        sessionRevocationCache.delete(sid);
    }
}
/** True when the session is unknown or has been revoked (fails closed). */
async function isSessionRevoked(sid) {
    const cached = sessionRevocationCache.get(sid);
    if (cached && cached.expiresAt > Date.now()) {
        return cached.revoked;
    }
    const session = await db_1.prisma.session.findUnique({
        where: { id: sid },
        select: { revokedAt: true },
    });
    const revoked = !session || session.revokedAt !== null;
    sessionRevocationCache.set(sid, {
        revoked,
        expiresAt: Date.now() + SESSION_CACHE_TTL_MS,
    });
    return revoked;
}
// RFC 6750: the auth scheme is case-insensitive; tolerate extra whitespace
// before the token. The token must be a compact JWT (three segments).
const BEARER_JWT_PATTERN = /^Bearer\s+([A-Za-z0-9\-_]+\.[A-Za-z0-9\-_]+\.[A-Za-z0-9\-_]*)$/i;
/**
 * Verify a JWT using the active signing configuration.
 *
 * - Asymmetric (EdDSA): look up the public key by `kid`; reject tokens with
 *   an unknown or missing `kid`.
 * - Migration mode (HS256 fallback): accepted only when
 *   `config.allowHs256Migration` is true.
 * - `alg: none` and cross-algorithm confusion are prevented by pinning
 *   the allowed algorithms list.
 */
async function verifyToken(token) {
    const { signingKeys, allowHs256Migration, jwtSecret } = config_1.config;
    if (signingKeys) {
        // Decode header to pick the right public key by kid (before full verify).
        const parts = token.split(".");
        if (parts.length !== 3)
            throw new Error("malformed token");
        const header = JSON.parse(Buffer.from(parts[0], "base64url").toString());
        const kid = typeof header.kid === "string" ? header.kid : undefined;
        if (!kid)
            throw new Error("missing kid");
        const pubKey = signingKeys.publicKeys.get(kid);
        if (!pubKey)
            throw new Error(`unknown kid: ${kid}`);
        const { payload } = await (0, jose_1.jwtVerify)(token, pubKey, {
            algorithms: ["EdDSA"],
            issuer: config_1.config.jwtIssuer || undefined,
            audience: config_1.config.jwtAudience || undefined,
        });
        return {
            sub: payload.sub,
            role: payload.role,
            jti: payload.jti,
            sid: typeof payload.sid === "string" ? payload.sid : undefined,
            scope: typeof payload.scope === "string" ? payload.scope : undefined,
        };
    }
    if (allowHs256Migration) {
        // eslint-disable-next-line @typescript-eslint/no-require-imports
        const jwt = require("jsonwebtoken");
        const payload = jwt.verify(token, jwtSecret, {
            algorithms: ["HS256"],
            issuer: config_1.config.jwtIssuer || undefined,
            audience: config_1.config.jwtAudience || undefined,
        });
        return payload;
    }
    throw new Error("No verification key available");
}
async function requireAuth(req, res, next, options = {}) {
    const { allowUnknown = false } = options;
    const authHeader = req.headers["authorization"]?.trim();
    if (!authHeader || !/^Bearer(\s|$)/i.test(authHeader)) {
        res.status(401).json({ error: "Unauthorized - no token provided" });
        return;
    }
    const match = BEARER_JWT_PATTERN.exec(authHeader);
    if (!match) {
        res
            .set("WWW-Authenticate", 'Bearer error="invalid_request"')
            .status(401)
            .json({ error: "Unauthorized - malformed authorization header" });
        return;
    }
    const token = match[1];
    try {
        const payload = await verifyToken(token);
        if (!payload.jti) {
            res.status(401).json({ error: "Unauthorized - token has no jti claim" });
            return;
        }
        const revoked = await isTokenRevoked(payload.jti);
        if (revoked) {
            res
                .status(401)
                .json({ error: "Unauthorized - token has been revoked" });
            return;
        }
        if (payload.sid !== undefined && (await isSessionRevoked(payload.sid))) {
            res
                .status(401)
                .json({ error: "Unauthorized - session has been revoked" });
            return;
        }
        if (payload.role === exports.UNKNOWN_ROLE && !allowUnknown) {
            res.status(403).json({ error: "Forbidden - wallet not registered" });
            return;
        }
        req.user = {
            sub: payload.sub,
            role: payload.role,
            jti: payload.jti,
            ...(payload.sid !== undefined ? { sid: payload.sid } : {}),
            ...(payload.scope !== undefined ? { scope: payload.scope } : {}),
        };
        next();
    }
    catch {
        res.status(401).json({ error: "Unauthorized - invalid token" });
    }
}
/**
 * requireAuth variant for routes that opt in to unregistered (`unknown`)
 * wallets, e.g. so onboarding clients can inspect their own token.
 */
function requireAuthAllowUnknown(req, res, next) {
    return requireAuth(req, res, next, { allowUnknown: true });
}
function requireRole(allowedRoles) {
    return function (req, res, next) {
        if (!req.user || !req.user.role) {
            res.status(401).json({ error: "Unauthorized - no user role" });
            return;
        }
        if (!allowedRoles.includes(req.user.role)) {
            res.status(403).json({ error: "Forbidden - insufficient role" });
            return;
        }
        next();
    };
}
//# sourceMappingURL=auth.js.map