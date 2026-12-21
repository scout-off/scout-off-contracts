import pino, { Logger } from "pino";
import { Request, Response } from "express";
import { randomUUID } from "crypto";

const DEV_MODE = process.env.NODE_ENV !== "production";

const redactPaths = [
  "req.headers.authorization",
  "*.transaction",
  "*.refreshToken",
  "*.token",
  "*.accessToken",
  "*.apiKey",
  "*.password",
  "*.secret",
  "req.query.token",
  "req.query.access_token",
  "req.query.api_key",
  "query.token",
  "query.access_token",
  "query.api_key",
];

/**
 * Censor sensitive query-string parameters (e.g. `?token=...`) from any URL
 * string before it is written to the logs. This is a defensive measure that
 * complements `pino-http`'s `autoLogging.ignore` for `/metrics` so that tokens
 * never leak into log output, even if a request URL is logged elsewhere.
 */
export function redactUrl(url: string): string {
  if (!url || !url.includes("?")) {
    return url;
  }
  const queryIndex = url.indexOf("?");
  const base = url.slice(0, queryIndex);
  const query = url.slice(queryIndex + 1);
  const sensitiveKeys = new Set([
    "token",
    "access_token",
    "api_key",
    "apikey",
    "key",
    "secret",
    "password",
    "authorization",
  ]);
  const redactedQuery = query
    .split("&")
    .map((pair) => {
      const eqIndex = pair.indexOf("=");
      if (eqIndex === -1) {
        return pair;
      }
      const rawKey = pair.slice(0, eqIndex);
      const key = decodeURIComponent(rawKey).toLowerCase();
      if (sensitiveKeys.has(key)) {
        return `${rawKey}=[REDACTED]`;
      }
      return pair;
    })
    .join("&");
  return `${base}?${redactedQuery}`;
}

const options: pino.LoggerOptions = {
  level: process.env.LOG_LEVEL || "info",
  redact: {
    paths: redactPaths,
    censor: "[REDACTED]",
  },
  serializers: {
    req(req: Request & { url?: string; originalUrl?: string }) {
      const serialized: Record<string, unknown> = {
        id: (req as Request & { id?: string }).id,
        method: req.method,
        url: req.url ? redactUrl(req.url) : req.url,
        originalUrl: req.originalUrl
          ? redactUrl(req.originalUrl)
          : req.originalUrl,
        headers: req.headers,
        remoteAddress: req.socket?.remoteAddress,
        remotePort: req.socket?.remotePort,
      };
      return serialized;
    },
    res(res: Response) {
      return {
        statusCode: res.statusCode,
      };
    },
  },
  transport: DEV_MODE
    ? {
        target: "pino-pretty",
        options: {
          colorize: true,
          translateTime: "SYS:standard",
          ignore: "pid,hostname",
        },
      }
    : undefined,
};

export const logger: Logger = pino(options);

/**
 * Generate a unique request ID. If the incoming request already has an
 * x-request-id header, reuse it for correlation.
 */
export function generateRequestId(req?: Request): string {
  const existing = req?.headers["x-request-id"];
  if (typeof existing === "string" && existing.length > 0) {
    return existing;
  }
  // Use a short, URL-safe ID (8 chars gives ~2^48 combinations)
  return randomUUID().split("-")[0];
}

/**
 * Attach a request ID to the response headers for client-side correlation.
 */
export function attachRequestIdToResponse(req: Request, res: Response): void {
  const requestId = (req as Request & { requestId?: string }).requestId;
  if (requestId) {
    res.setHeader("x-request-id", requestId);
  }
}