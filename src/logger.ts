import pino, { Logger } from "pino";
import { Request, Response } from "express";
import { randomUUID } from "crypto";
import { LOG_REDACT_PATHS } from "./logRedaction";

const DEV_MODE = process.env.NODE_ENV !== "production";

const redactPaths = [...LOG_REDACT_PATHS];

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
      let key = rawKey.toLowerCase();
      try {
        key = decodeURIComponent(rawKey).toLowerCase();
      } catch {
        // Malformed percent-encoding: match on the raw key, never throw while logging.
      }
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
 * Client-supplied request ids are only reused when they match this pattern.
 * Anything else (too long, control characters, ANSI escapes, duplicated
 * headers) is discarded so it is never echoed back or written to the logs.
 */
const REQUEST_ID_PATTERN = /^[A-Za-z0-9._-]{1,64}$/;

/**
 * Generate a unique request ID. If the incoming request already has a
 * well-formed x-request-id header, reuse it for correlation; otherwise
 * generate a fresh one.
 */
export function generateRequestId(req?: Request): string {
  const existing = req?.headers["x-request-id"];
  // A duplicated header arrives as string[]; it is ignored like any other
  // malformed value.
  if (typeof existing === "string" && REQUEST_ID_PATTERN.test(existing)) {
    return existing;
  }
  return randomUUID();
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