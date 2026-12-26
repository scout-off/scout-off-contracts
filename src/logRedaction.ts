/**
 * Log paths that hold credentials, shared by the app logger and the pino-http
 * request logger. Cookie headers carry the refresh token in cookie mode.
 */
export const LOG_REDACT_PATHS: readonly string[] = [
  "req.headers.authorization",
  "req.headers.cookie",
  'res.headers["set-cookie"]',
  "*.transaction",
  "*.refreshToken",
  "*.token",
];
