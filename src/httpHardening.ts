import express, { Express, NextFunction, Request, Response } from "express";
// Circular with ./refreshCookie, which is safe: both only call each other at
// request time, never while the modules are loading.
import { cookieModeEnabled } from "./refreshCookie";

/** Parse the comma-separated CORS_ORIGINS allow-list (read at request time). */
export function corsOrigins(): string[] {
  return (process.env.CORS_ORIGINS ?? "")
    .split(",")
    .map((o) => o.trim())
    .filter(Boolean);
}

export const JSON_BODY_LIMIT = process.env.JSON_BODY_LIMIT || "16kb";

const ALLOWED_HEADERS = "Content-Type, Authorization, X-Request-Id";
const EXPOSED_HEADERS = "X-Request-Id, Retry-After, RateLimit, RateLimit-Policy";

/**
 * Public documents that any origin may read. SEP-1 requires stellar.toml to be
 * served with `Access-Control-Allow-Origin: *` so browser wallets can fetch it.
 */
const PUBLIC_CORS_PATHS = new Set(["/.well-known/stellar.toml"]);

function cors(req: Request, res: Response, next: NextFunction) {
  if (PUBLIC_CORS_PATHS.has(req.path)) {
    res.setHeader("Access-Control-Allow-Origin", "*");
    // Let cross-origin no-cors loads through too (CORP defaults to same-origin).
    res.setHeader("Cross-Origin-Resource-Policy", "cross-origin");
    if (req.method === "OPTIONS") {
      res.setHeader("Access-Control-Allow-Methods", "GET,OPTIONS");
      res.setHeader("Access-Control-Max-Age", "600");
      return res.status(204).end();
    }
    return next();
  }
  const origin = req.headers.origin;
  if (!origin) return next();
  if (!corsOrigins().includes(origin)) {
    return res.status(403).json({ error: "origin_not_allowed" });
  }
  res.setHeader("Access-Control-Allow-Origin", origin);
  res.setHeader("Vary", "Origin");
  // Cookie mode: browsers only send/accept the HttpOnly refresh cookie on
  // cross-origin requests when the allowed origin opts into credentials.
  if (cookieModeEnabled()) {
    res.setHeader("Access-Control-Allow-Credentials", "true");
  }
  if (req.method === "OPTIONS") {
    res.setHeader("Access-Control-Allow-Methods", "GET,POST,OPTIONS");
    // Cookie mode also needs the CSRF header checked by ./refreshCookie.
    res.setHeader(
      "Access-Control-Allow-Headers",
      cookieModeEnabled() ? `${ALLOWED_HEADERS}, X-Requested-With` : ALLOWED_HEADERS
    );
    res.setHeader("Access-Control-Max-Age", "600");
    return res.status(204).end();
  }
  res.setHeader("Access-Control-Expose-Headers", EXPOSED_HEADERS);
  next();
}

function securityHeaders(_req: Request, res: Response, next: NextFunction) {
  res.setHeader("X-Content-Type-Options", "nosniff");
  res.setHeader("X-Frame-Options", "DENY");
  res.setHeader("Referrer-Policy", "no-referrer");
  res.setHeader("Cross-Origin-Resource-Policy", "same-origin");
  res.setHeader("Content-Security-Policy", "default-src 'none'; frame-ancestors 'none'");
  res.setHeader("Strict-Transport-Security", "max-age=15552000; includeSubDomains");
  next();
}

function jsonErrorHandler(err: any, _req: Request, res: Response, next: NextFunction) {
  if (err?.type === "entity.parse.failed") {
    return res.status(400).json({ error: "invalid_json" });
  }
  if (err?.type === "entity.too.large") {
    return res.status(413).json({ error: "payload_too_large" });
  }
  next(err);
}

/** Install CORS, security headers and the size-limited JSON parser. */
export function applyHttpHardening(app: Express): void {
  app.disable("x-powered-by");
  app.use(securityHeaders);
  app.use(cors);
  app.use(express.json({ limit: JSON_BODY_LIMIT }));
  app.use(jsonErrorHandler);
}
