import { NextFunction, Request, RequestHandler, Response } from "express";

/**
 * Wrap an async route/middleware handler so a rejected promise is forwarded to
 * Express's error pipeline instead of becoming an unhandled rejection.
 */
export function asyncHandler(
  fn: (req: Request, res: Response, next: NextFunction) => Promise<unknown>
): RequestHandler {
  return (req: Request, res: Response, next: NextFunction): void => {
    Promise.resolve(fn(req, res, next)).catch(next);
  };
}

/**
 * Final error middleware: maps body-parser failures to stable JSON responses
 * and otherwise logs the error and returns a generic JSON 500 with no internals.
 */
export function errorHandler(
  err: unknown,
  req: Request,
  res: Response,
  next: NextFunction
): void {
  if (res.headersSent) {
    next(err);
    return;
  }

  const type = (err as { type?: string } | null)?.type;
  if (type === "entity.parse.failed") {
    res.status(400).json({ error: "invalid_json" });
    return;
  }
  if (type === "entity.too.large") {
    res.status(413).json({ error: "payload_too_large" });
    return;
  }

  // eslint-disable-next-line no-console
  console.error(
    `${req.method} ${req.originalUrl}: unhandled error`,
    err instanceof Error ? err.message : String(err)
  );
  res.status(500).json({ error: "Internal server error" });
}
