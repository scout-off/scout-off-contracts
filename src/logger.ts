import pino, { DestinationStream, Logger } from "pino";
import { Request, Response } from "express";
import { randomUUID } from "crypto";
import { LOG_REDACT_PATHS } from "./logRedaction";

// Pretty, human-readable output only when explicitly developing locally;
// everything else (production, staging, tests) emits JSON lines.
const PRETTY = process.env.NODE_ENV === "development";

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

/**
 * Build a pino logger with the shared level and redaction rules. Tests pass a
 * destination stream to capture output.
 */
export function createLogger(destination?: DestinationStream): Logger {
  const options: pino.LoggerOptions = {
    level: process.env.LOG_LEVEL || "info",
    redact: { paths: [...LOG_REDACT_PATHS], censor: "[REDACTED]" },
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
  };
  if (destination) return pino(options, destination);
  if (PRETTY) {
    return pino({
      ...options,
      transport: {
        target: "pino-pretty",
        options: { colorize: true, translateTime: "SYS:standard", ignore: "pid,hostname" },
      },
    });
  }
  return pino(options);
}

export const logger: Logger = createLogger();

// Incoming ids are echoed in headers and logs, so only accept short, plain
// tokens; anything else (newlines, huge values) gets a fresh id.
const REQUEST_ID_PATTERN = /^[A-Za-z0-9._-]{1,64}$/;

/**
 * Return the caller's x-request-id when it is a safe token, otherwise a new
 * UUID, so ids can be correlated across services without allowing log
 * injection.
 */
export function generateRequestId(req?: Request): string {
  const existing = req?.headers["x-request-id"];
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
