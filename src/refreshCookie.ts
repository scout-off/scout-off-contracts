import { Request, Response } from "express";
import { corsOrigins } from "./httpHardening";

/**
 * Refresh-token transport for browser clients.
 *
 * `body` (default): the refresh token travels in JSON bodies, as wallets and
 * native clients expect.
 * `cookie`: the refresh token lives in an HttpOnly cookie scoped to /auth so
 * browser JavaScript (and therefore XSS) can never read it.
 */
export type RefreshTokenTransport = "body" | "cookie";

export const REFRESH_COOKIE_NAME = "sc_rt";
export const REFRESH_COOKIE_PATH = "/auth";
/** Value cookie-authenticated requests must send in `X-Requested-With`. */
export const CSRF_HEADER_VALUE = "scoutchain";

/** Read REFRESH_TOKEN_TRANSPORT at request time (validated in src/config.ts). */
export function refreshTokenTransport(): RefreshTokenTransport {
  return process.env.REFRESH_TOKEN_TRANSPORT?.trim().toLowerCase() === "cookie"
    ? "cookie"
    : "body";
}

export function cookieModeEnabled(): boolean {
  return refreshTokenTransport() === "cookie";
}

/**
 * Minimal Cookie header parser (RFC 6265 `name=value; name2=value2`). Only
 * the first occurrence of a name is kept. Values are not URL-decoded: our
 * refresh tokens are base64url, so they never need escaping.
 */
export function parseCookies(header: string | undefined): Record<string, string> {
  const cookies: Record<string, string> = Object.create(null);
  if (!header) return cookies;
  for (const part of header.split(";")) {
    const eq = part.indexOf("=");
    if (eq <= 0) continue;
    const name = part.slice(0, eq).trim();
    let value = part.slice(eq + 1).trim();
    if (value.length >= 2 && value.startsWith('"') && value.endsWith('"')) {
      value = value.slice(1, -1);
    }
    if (name && !(name in cookies)) cookies[name] = value;
  }
  return cookies;
}

/** The refresh token from the request's sc_rt cookie, if any. */
export function readRefreshCookie(req: Request): string | undefined {
  const value = parseCookies(req.headers.cookie)[REFRESH_COOKIE_NAME];
  return value ? value : undefined;
}

export function setRefreshCookie(res: Response, token: string, maxAgeSeconds: number): void {
  res.append(
    "Set-Cookie",
    `${REFRESH_COOKIE_NAME}=${token}; HttpOnly; Secure; SameSite=Strict; ` +
      `Path=${REFRESH_COOKIE_PATH}; Max-Age=${Math.max(0, Math.floor(maxAgeSeconds))}`
  );
}

export function clearRefreshCookie(res: Response): void {
  res.append(
    "Set-Cookie",
    `${REFRESH_COOKIE_NAME}=; HttpOnly; Secure; SameSite=Strict; ` +
      `Path=${REFRESH_COOKIE_PATH}; Max-Age=0; Expires=Thu, 01 Jan 1970 00:00:00 GMT`
  );
}

/**
 * CSRF defence for requests authenticated by the refresh cookie. SameSite=
 * Strict already keeps the cookie off cross-site requests; on top of that
 * the request must carry `X-Requested-With: scoutchain` (a custom header a
 * cross-origin form cannot set without a CORS preflight) and an Origin in
 * CORS_ORIGINS. Returns an error code, or null when the request passes.
 */
export function checkCookieCsrf(req: Request): string | null {
  if (req.get("x-requested-with") !== CSRF_HEADER_VALUE) {
    return "csrf_header_required";
  }
  const origin = req.get("origin");
  if (!origin || !corsOrigins().includes(origin)) {
    return "origin_not_allowed";
  }
  return null;
}

/**
 * Send a session response in the configured transport: in cookie mode the
 * refresh token moves into the sc_rt cookie and is dropped from the body.
 */
export function sendSession(
  res: Response,
  session: { refreshToken: string; refreshExpiresIn: number } & Record<string, unknown>
): void {
  if (!cookieModeEnabled()) {
    res.json(session);
    return;
  }
  const { refreshToken, ...rest } = session;
  setRefreshCookie(res, refreshToken, session.refreshExpiresIn);
  res.set("Cache-Control", "no-store");
  res.json(rest);
}
