import { timingSafeEqual } from "crypto";
import { Request, Response, NextFunction } from "express";
import { logger } from "../logger";

function safeEqual(a: string, b: string): boolean {
  const left = Buffer.from(a);
  const right = Buffer.from(b);
  return left.length === right.length && timingSafeEqual(left, right);
}

/**
 * True when the request carries `Authorization: Bearer <token>` matching the
 * configured metrics token. The token is only accepted in the header (never a
 * query parameter, which would end up in access logs) and is compared in
 * constant time. With no token configured nothing is authorized.
 */
export function isMetricsRequestAuthorized(req: Request, token?: string): boolean {
  if (!token) return false;
  const authHeader = req.headers["authorization"];
  return (
    typeof authHeader === "string" &&
    authHeader.startsWith("Bearer ") &&
    safeEqual(authHeader.slice(7), token)
  );
}

/**
 * Metrics access control. `/metrics` is disabled (404) unless METRICS_TOKEN is
 * set, and then requires that token as a bearer credential.
 */
export function metricsAuthMiddleware(req: Request, res: Response, next: NextFunction): void {
  const token = process.env.METRICS_TOKEN?.trim();

  if (!token) {
    res.status(404).json({ error: "Not found" });
    return;
  }

  if (!isMetricsRequestAuthorized(req, token)) {
    logger.warn({ path: req.path }, "GET /metrics: unauthorized");
    res.set("WWW-Authenticate", 'Bearer realm="metrics"').status(401).json({ error: "Unauthorized" });
    return;
  }

  next();
}
