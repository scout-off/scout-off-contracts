import { Request } from "express";
import client, { collectDefaultMetrics, register } from "prom-client";

// Collect default process metrics (CPU, memory, event loop lag, etc.)
collectDefaultMetrics({ register });

/**
 * HTTP request duration histogram with method and route labels.
 * Uses templates to avoid unbounded cardinality from account IDs.
 */
export const httpRequestDuration = new client.Histogram({
  name: "http_request_duration_seconds",
  help: "Duration of HTTP requests in seconds",
  labelNames: ["method", "route", "status"] as const,
  // Bucket boundaries: 5ms to 10s
  buckets: [0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1, 2.5, 5, 10],
});

/**
 * SEP-10 authentication challenges issued.
 */
export const authChallengesIssued = new client.Counter({
  name: "auth_challenges_issued_total",
  help: "Total number of SEP-10 challenges issued",
  labelNames: [] as const,
});

/**
 * SEP-10 authentication verifications with result codes.
 * Result codes are stable error codes (not raw error messages).
 */
export const authVerifications = new client.Counter({
  name: "auth_verifications_total",
  help: "Total number of SEP-10 authentication verifications by result",
  labelNames: ["result"] as const,
});

/**
 * Token refresh operations with result codes.
 */
export const authRefreshes = new client.Counter({
  name: "auth_refresh_total",
  help: "Total number of token refreshes by result",
  labelNames: ["result"] as const,
});

/**
 * Token revocations.
 */
export const tokensRevoked = new client.Counter({
  name: "tokens_revoked_total",
  help: "Total number of tokens revoked",
  labelNames: [] as const,
});

/**
 * Database query duration with model and action labels.
 * Captured by the Prisma client extension in `src/db.ts`.
 */
export const dbQueryDuration = new client.Histogram({
  name: "db_query_duration_seconds",
  help: "Duration of database queries in seconds",
  labelNames: ["model", "action"] as const,
  // Bucket boundaries: 0.1ms to 1s
  buckets: [0.0001, 0.0005, 0.001, 0.005, 0.01, 0.05, 0.1, 0.5, 1],
});

/**
 * Route label for HTTP metrics: the Express route template that handled the
 * request (e.g. `/api/players/:playerId`), never the concrete URL, so account
 * ids, player ids and scanner paths cannot create unbounded label values.
 * Requests that matched no route are grouped under `unmatched`.
 */
export function routeLabel(req: Request): string {
  const route = (req as Request & { route?: { path?: unknown } }).route;
  return typeof route?.path === "string" ? `${req.baseUrl}${route.path}` : "unmatched";
}

// Export the metrics registry for the metrics endpoint
export { register };
