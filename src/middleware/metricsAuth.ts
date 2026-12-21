import { Request, Response, NextFunction } from "express";
import { createHash, timingSafeEqual } from "crypto";
import { logger } from "../logger";
import { loadConfig } from "../config";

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
 * When no token is configured the endpoint is public in non-production and
 * unavailable (404) in production.
 */
export function isMetricsRequestAuthorized(req: Request, token?: string): boolean {
  if (!token) {
    // No token configured, metrics are public (production fail-closed is
    // handled by the middleware, which responds 404 before reaching here).
    return true;
  }

  const config = loadConfig();
  if (config.metricsAllowQueryToken) {
    const queryToken = req.query.token;
    if (typeof queryToken === "string" && safeTokenEquals(queryToken, token)) {
      return true;
    }
  }

  const headerToken = extractHeaderToken(req.headers["authorization"]);
  if (headerToken !== undefined && safeTokenEquals(headerToken, token)) {
    return true;
  }

  return false;
}

/**
 * Metrics authentication middleware.
 *
 * - In production with no METRICS_TOKEN configured, responds 404 so the
 *   endpoint is not advertised.
 * - Otherwise requires a valid token if METRICS_TOKEN is configured.
 */
export function metricsAuthMiddleware(req: Request, res: Response, next: NextFunction): void {
  const config = loadConfig();
  const token = config.metricsToken;

  if (!token) {
    if (config.nodeEnv === "production") {
      logger.warn(
        { path: req.path, method: req.method },
        "GET /metrics: METRICS_TOKEN is not configured in production; endpoint disabled"
      );
      res.status(404).json({ error: "Not Found" });
      return;
    }
    next();
    return;
  }

  if (!isMetricsRequestAuthorized(req, token)) {
    // Never log the token or the query string.
    logger.warn({ path: req.path, method: req.method }, "GET /metrics: unauthorized");
    res.status(401).json({ error: "Unauthorized" });
    return;
  }

  next();
}