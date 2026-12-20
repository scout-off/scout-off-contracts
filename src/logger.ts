import pino, { Logger } from "pino";
import { Request, Response } from "express";
import { randomUUID } from "crypto";

const DEV_MODE = process.env.NODE_ENV !== "production";

const redactPaths = [
  "req.headers.authorization",
  "*.transaction",
  "*.refreshToken",
  "*.token",
];

const options: pino.LoggerOptions = {
  level: process.env.LOG_LEVEL || "info",
  redact: {
    paths: redactPaths,
    censor: "[REDACTED]",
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
