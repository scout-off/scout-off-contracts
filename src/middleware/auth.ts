import { jwtVerify } from "jose";
import { Request, Response, NextFunction } from "express";
import { prisma } from "../db";
import { config } from "../config";
import { StrKey } from "@stellar/stellar-sdk";
import { Role, isRole, UNKNOWN_ROLE } from "../roles";

export { UNKNOWN_ROLE };

// Extend the Express Request type so downstream handlers can access req.user
// without casting.
declare global {
  namespace Express {
    interface Request {
      user?: {
        sub: string;
        role: Role;
        jti: string;
        /** Session id (#1978) when the token was minted by a session. */
        sid?: string;
        /** OAuth-style scope, e.g. `onboarding` for unknown-role wallets. */
        scope?: string;
      };
    }
  }
}


export interface RequireAuthOptions {
  /**
   * When true, tokens whose role is `UNKNOWN_ROLE` are accepted. Defaults to
   * false so protected routes reject unregistered wallets unless they opt in.
   */
  allowUnknown?: boolean;
}

export async function isTokenRevoked(jti: string): Promise<boolean> {
  if (!jti) {
    return false;
  }

  const existingRevocation = await prisma.revokedToken.findUnique({
    where: { jti },
  });

  return !!existingRevocation;
}

// Session revocation lookups (#1978) are cached briefly so requireAuth does
// not hit the database on every request; revoking a session clears its entry.
// The cache is bounded so a long-running process does not keep one entry per
// session ever seen; once full, the oldest-inserted entry is evicted.
const SESSION_CACHE_TTL_MS = 30_000;
export const SESSION_CACHE_MAX_ENTRIES = 10_000;
const sessionRevocationCache = new Map<string, { revoked: boolean; expiresAt: number }>();

export function clearSessionRevocationCache(sessionIds?: string[]): void {
  if (!sessionIds) {
    sessionRevocationCache.clear();
    return;
  }
  for (const sid of sessionIds) {
    sessionRevocationCache.delete(sid);
  }
}

/** Current number of cached session revocation entries (for tests/metrics). */
export function getSessionRevocationCacheSize(): number {
  return sessionRevocationCache.size;
}

/** True when the session is unknown or has been revoked (fails closed). */
export async function isSessionRevoked(sid: string): Promise<boolean> {
  const cached = sessionRevocationCache.get(sid);
  if (cached) {
    if (cached.expiresAt > Date.now()) {
      return cached.revoked;
    }
    sessionRevocationCache.delete(sid);
  }
  const session = await prisma.session.findUnique({
    where: { id: sid },
    select: { revokedAt: true },
  });
  const revoked = !session || session.revokedAt !== null;
  // Re-check after the await: concurrent lookups may have filled the cache.
  sessionRevocationCache.delete(sid);
  while (sessionRevocationCache.size >= SESSION_CACHE_MAX_ENTRIES) {
    const oldest = sessionRevocationCache.keys().next().value;
    if (oldest === undefined) break;
    sessionRevocationCache.delete(oldest);
  }
  sessionRevocationCache.set(sid, {
    revoked,
    expiresAt: Date.now() + SESSION_CACHE_TTL_MS,
  });
  return revoked;
}

// RFC 6750: the auth scheme is case-insensitive; tolerate extra whitespace
// before the token. The token must be a compact JWT (three segments).
const BEARER_JWT_PATTERN =
  /^Bearer\s+([A-Za-z0-9\-_]+\.[A-Za-z0-9\-_]+\.[A-Za-z0-9\-_]*)$/i;

/**
 * Send a 401 with a conforming WWW-Authenticate challenge (RFC 6750 §3).
 *
 * @param error       Omit for "no credentials" case; use "invalid_request" or
 *                    "invalid_token" for the two error sub-types.
 * @param description Optional human-readable hint (error_description).
 */
function unauthorized(
  res: Response,
  error?: "invalid_request" | "invalid_token",
  description?: string
): void {
  let challenge = 'Bearer realm="scoutchain"';
  if (error) {
    challenge += `, error="${error}"`;
    if (description) {
      challenge += `, error_description="${description}"`;
    }
  }
  res.set("WWW-Authenticate", challenge).status(401).json({ error: `Unauthorized${description ? ` - ${description}` : ""}` });
}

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
/**
 * Check that a verified payload carries a Stellar public key in `sub` and a
 * known role in `role`. Throws otherwise; requireAuth maps that to 401.
 */
function assertClaims(payload: { sub?: unknown; role?: unknown }): { sub: string; role: Role } {
  const { sub, role } = payload;
  if (typeof sub !== "string" || sub.length === 0 || !StrKey.isValidEd25519PublicKey(sub)) {
    throw new Error("invalid sub claim");
  }
  if (!isRole(role)) {
    throw new Error("invalid role claim");
  }
  return { sub, role };
}

export async function verifyToken(token: string): Promise<{
  sub: string;
  role: Role;
  jti?: string;
  sid?: string;
  scope?: string;
}> {
  const { signingKeys, allowHs256Migration, jwtSecret } = config;

  if (signingKeys) {
    // Decode header to pick the right public key by kid (before full verify).
    const parts = token.split(".");
    if (parts.length !== 3) throw new Error("malformed token");
    const header = JSON.parse(Buffer.from(parts[0], "base64url").toString());
    const kid = typeof header.kid === "string" ? header.kid : undefined;
    if (!kid) throw new Error("missing kid");
    const pubKey = signingKeys.publicKeys.get(kid);
    if (!pubKey) throw new Error(`unknown kid: ${kid}`);
    const { payload } = await jwtVerify(token, pubKey, {
      algorithms: ["EdDSA"],
      issuer: config.jwtIssuer || undefined,
      audience: config.jwtAudience || undefined,
    });
    const { sub, role } = assertClaims(payload);
    return {
      sub,
      role,
      jti: payload.jti as string | undefined,
      sid: typeof payload.sid === "string" ? payload.sid : undefined,
      scope: typeof payload.scope === "string" ? payload.scope : undefined,
    };
  }

  if (allowHs256Migration) {
    // eslint-disable-next-line @typescript-eslint/no-require-imports
    const jwt = require("jsonwebtoken") as typeof import("jsonwebtoken");
    const payload = jwt.verify(token, jwtSecret, {
      algorithms: ["HS256"],
      issuer: config.jwtIssuer || undefined,
      audience: config.jwtAudience || undefined,
    });
    if (typeof payload !== "object" || payload === null) throw new Error("invalid payload");
    const { sub, role } = assertClaims(payload);
    return {
      sub,
      role,
      jti: typeof payload.jti === "string" ? payload.jti : undefined,
      sid: typeof payload.sid === "string" ? payload.sid : undefined,
      scope: typeof payload.scope === "string" ? payload.scope : undefined,
    };
  }

  throw new Error("No verification key available");
}

export async function requireAuth(
  req: Request,
  res: Response,
  next: NextFunction,
  options: RequireAuthOptions = {}
): Promise<void> {
  const { allowUnknown = false } = options;
  const authHeader = req.headers["authorization"]?.trim();

  if (!authHeader || !/^Bearer(\s|$)/i.test(authHeader)) {
    unauthorized(res, undefined, "no token provided");
    return;
  }

  const match = BEARER_JWT_PATTERN.exec(authHeader);

  if (!match) {
    unauthorized(res, "invalid_request", "malformed authorization header");
    return;
  }

  const token = match[1];

  try {
    const payload = await verifyToken(token);

    if (!payload.jti) {
      unauthorized(res, "invalid_token", "token has no jti claim");
      return;
    }

    const revoked = await isTokenRevoked(payload.jti);

    if (revoked) {
      unauthorized(res, "invalid_token", "token has been revoked");
      return;
    }

    if (payload.sid !== undefined && (await isSessionRevoked(payload.sid))) {
      unauthorized(res, "invalid_token", "session has been revoked");
      return;
    }

    if (payload.role === UNKNOWN_ROLE && !allowUnknown) {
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
  } catch {
    unauthorized(res, "invalid_token", "invalid token");
  }
}

/**
 * requireAuth variant for routes that opt in to unregistered (`unknown`)
 * wallets, e.g. so onboarding clients can inspect their own token.
 */
export function requireAuthAllowUnknown(
  req: Request,
  res: Response,
  next: NextFunction
): Promise<void> {
  return requireAuth(req, res, next, { allowUnknown: true });
}

export function requireRole(allowedRoles: readonly Role[]) {
  return function (req: Request, res: Response, next: NextFunction): void {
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
