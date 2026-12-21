import pino, { DestinationStream, Logger } from "pino";
import { Request, Response } from "express";
import { randomUUID } from "crypto";

// Pretty, human-readable output only when explicitly developing locally;
// everything else (production, staging, tests) emits JSON lines.
const PRETTY = process.env.NODE_ENV === "development";

/**
 * Fields that must never reach a log sink. Paths cover both top-level keys
 * (`logger.info({ token })`) and one level of nesting (`{ body: { token } }`),
 * which is how pino's redaction matching works (`*.x` does not match a
 * top-level `x`).
 */
export const REDACT_PATHS = [
  "req.headers.authorization",
  "req.headers.cookie",
  'res.headers["set-cookie"]',
  "authorization",
  "transaction",
  "challenge",
  "refreshToken",
  "token",
  "*.authorization",
  "*.transaction",
  "*.challenge",
  "*.refreshToken",
  "*.token",
];

/**
 * Build a pino logger with the shared level and redaction rules. Tests pass a
 * destination stream to capture output.
 */
export function createLogger(destination?: DestinationStream): Logger {
  const options: pino.LoggerOptions = {
    level: process.env.LOG_LEVEL || "info",
    redact: { paths: REDACT_PATHS, censor: "[REDACTED]" },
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
const REQUEST_ID_PATTERN = /^[A-Za-z0-9._-]{1,128}$/;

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
