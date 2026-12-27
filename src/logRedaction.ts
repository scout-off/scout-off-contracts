/**
 * Fields that must never reach a log sink. Paths cover both top-level keys
 * (`logger.info({ token })`) and one level of nesting (`{ body: { token } }`),
 * which is how pino's redaction matching works (`*.x` does not match a
 * top-level `x`). Cookie headers carry the refresh token in cookie mode.
 */
const SECRET_FIELDS = [
  "authorization",
  "transaction",
  "challenge",
  "refreshToken",
  "token",
  "accessToken",
  "apiKey",
  "password",
  "secret",
];

export const LOG_REDACT_PATHS: readonly string[] = [
  "req.headers.authorization",
  "req.headers.cookie",
  'res.headers["set-cookie"]',
  ...SECRET_FIELDS,
  ...SECRET_FIELDS.map((field) => `*.${field}`),
  "req.query.token",
  "req.query.access_token",
  "req.query.api_key",
  "query.access_token",
  "query.api_key",
];
