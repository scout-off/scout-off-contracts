import { Request, Response, NextFunction } from "express";
import { createHash, timingSafeEqual } from "crypto";
import { logger } from "../logger";

/**
 * Constant-time comparison of two strings.
 * Both values are hashed with SHA-256 first so the buffers are always the
 * same length (avoiding length leaks) and `timingSafeEqual` never throws.
 */
function safeTokenEquals(provided: string, expected: string): boolean {
  const providedDigest = createHash("sha256").update(provided, "utf8").digest();
  const expectedDigest = createHash("sha256").update(expected, "utf8").digest();
  return timingSafeEqual(providedDigest, expectedDigest);
}

/**
 * Extract a token from the Authorization header.
 * Supports `Bearer <token>` and `Basic <base64(user:pass)>` (token may be
 * either the username or the password).
 */
function extractHeaderToken(authHeader: string | undefined): string | undefined {
  if (typeof authHeader !== "string") {
    return undefined;
  }

  if (authHeader.startsWith("Bearer ")) {
    const value = authHeader.slice(7).trim();
    return value.length > 0 ? value : undefined;
  }

  if (authHeader.startsWith("Basic ")) {
    const encoded = authHeader.slice(6).trim();
    if (encoded.length === 0) {
      return undefined;
    }
    try {
      const decoded = Buffer.from(encoded, "base64").toString("utf8");
      const separatorIndex = decoded.indexOf(":");
      if (separatorIndex === -1) {
        return decoded.length > 0 ? decoded : undefined;
      }
      const username = decoded.slice(0, separatorIndex);
      const password = decoded.slice(separatorIndex + 1);
      // Prometheus' basic_auth sends the token as the password by convention,
      // but accept it as the username too for convenience.
      if (password.length > 0) {
        return password;
      }
      return username.length > 0 ? username : undefined;
    } catch {
      return undefined;
    }
  }

  return undefined;
}

/**
 * Check if the metrics endpoint request includes a valid token.
 *
 * Token sources:
 *  - Authorization header (`Bearer <token>` or `Basic` with the token as
 *    username/password) — always accepted.
 *  - `?token=<value>` query parameter — only accepted when
 *    `METRICS_ALLOW_QUERY_TOKEN=true` (disabled by default because query
 *    strings end up in access logs).
 *
 * With no token configured nothing is authorized.
 */
export function isMetricsRequestAuthorized(req: Request, token?: string): boolean {
  if (!token) return false;

  if (process.env.METRICS_ALLOW_QUERY_TOKEN?.trim().toLowerCase() === "true") {
    const queryToken = req.query.token;
    if (typeof queryToken === "string" && safeTokenEquals(queryToken, token)) {
      return true;
    }
  }

  const headerToken = extractHeaderToken(req.headers["authorization"]);
  return headerToken !== undefined && safeTokenEquals(headerToken, token);
}

/**
 * Metrics access control. `/metrics` is disabled (404) unless METRICS_TOKEN is
 * set, and then requires that token.
 */
export function metricsAuthMiddleware(req: Request, res: Response, next: NextFunction): void {
  const token = process.env.METRICS_TOKEN?.trim();

  if (!token) {
    res.status(404).json({ error: "Not found" });
    return;
  }

  if (!isMetricsRequestAuthorized(req, token)) {
    // Never log the token or the query string.
    logger.warn({ path: req.path, method: req.method }, "GET /metrics: unauthorized");
    res.set("WWW-Authenticate", 'Bearer realm="metrics"').status(401).json({ error: "Unauthorized" });
    return;
  }

  next();
}
