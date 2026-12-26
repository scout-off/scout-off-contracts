import request from "supertest";
import pino from "pino";
import { Writable } from "stream";

jest.mock("../src/db", () => ({
  prisma: {
    revokedToken: { findUnique: jest.fn().mockResolvedValue(null) },
    sep10Challenge: {
      findMany: jest.fn().mockResolvedValue([]),
      deleteMany: jest.fn(),
    },
  },
}));
jest.mock("../src/services/sep10", () => ({
  buildChallengeTx: jest.fn(),
  verifyChallengeTx: jest.fn(),
  issueSession: jest.fn(),
  refreshSession: jest.fn(),
  revokeRefreshToken: jest.fn(),
}));

import { app } from "../src/app";
import {
  verifyChallengeTx,
  issueSession,
  refreshSession,
  revokeRefreshToken,
} from "../src/services/sep10";
import { parseCookies } from "../src/refreshCookie";
import { loadConfig } from "../src/config";
import { LOG_REDACT_PATHS } from "../src/logRedaction";
import { AuthError } from "../src/services/errors";

const ACCOUNT = "GD2DO5BIZZDWS5URPBXFHFZJR3VFXGGAFSRSAGNJA5AWVKXE53LRZM5N";
const ORIGIN = "https://app.example.com";

function session(refreshToken: string, refreshExpiresIn = 604800) {
  return { token: "a.b.c", refreshToken, expiresIn: 900, refreshExpiresIn };
}

function setCookies(res: request.Response): string[] {
  const raw = res.headers["set-cookie"] as unknown;
  if (!raw) return [];
  return Array.isArray(raw) ? raw : [String(raw)];
}

/** Value of sc_rt from a Set-Cookie response header. */
function refreshCookieValue(res: request.Response): string | undefined {
  const cookie = setCookies(res).find((c) => c.startsWith("sc_rt="));
  return cookie?.split(";")[0].slice("sc_rt=".length);
}

const ENV_KEYS = ["REFRESH_TOKEN_TRANSPORT", "CORS_ORIGINS"] as const;
const savedEnv: Record<string, string | undefined> = {};

beforeAll(() => {
  for (const k of ENV_KEYS) savedEnv[k] = process.env[k];
});
afterAll(() => {
  for (const k of ENV_KEYS) {
    if (savedEnv[k] === undefined) delete process.env[k];
    else process.env[k] = savedEnv[k];
  }
});
beforeEach(() => {
  jest.clearAllMocks();
  (verifyChallengeTx as jest.Mock).mockResolvedValue(ACCOUNT);
  process.env.CORS_ORIGINS = `${ORIGIN}, https://other.example.com`;
});

describe("refresh token transport: body mode (default)", () => {
  beforeEach(() => {
    delete process.env.REFRESH_TOKEN_TRANSPORT;
  });

  it("POST /auth returns the refresh token in the body and sets no cookie", async () => {
    (issueSession as jest.Mock).mockResolvedValue(session("rt-1"));
    const res = await request(app).post("/auth").send({ transaction: "tx", account: ACCOUNT });
    expect(res.status).toBe(200);
    expect(res.body).toEqual(session("rt-1"));
    expect(setCookies(res)).toEqual([]);
  });

  it("POST /auth/refresh reads the body and ignores any sc_rt cookie", async () => {
    (refreshSession as jest.Mock).mockResolvedValue(session("rt-2"));
    const res = await request(app)
      .post("/auth/refresh")
      .set("Cookie", "sc_rt=cookie-token")
      .send({ refreshToken: "rt-1" });
    expect(res.status).toBe(200);
    expect(refreshSession).toHaveBeenCalledWith("rt-1");
    expect(res.body.refreshToken).toBe("rt-2");
    expect(setCookies(res)).toEqual([]);
  });

  it("POST /auth/refresh without a body token is still a 400", async () => {
    const res = await request(app)
      .post("/auth/refresh")
      .set("Cookie", "sc_rt=cookie-token")
      .send({});
    expect(res.status).toBe(400);
    expect(refreshSession).not.toHaveBeenCalled();
  });

  it("does not allow CORS credentials", async () => {
    const res = await request(app)
      .options("/auth/refresh")
      .set("Origin", ORIGIN)
      .set("Access-Control-Request-Method", "POST");
    expect(res.status).toBe(204);
    expect(res.headers["access-control-allow-credentials"]).toBeUndefined();
  });

  it("POST /auth/logout revokes a body token without touching cookies", async () => {
    const res = await request(app).post("/auth/logout").send({ refreshToken: "rt-1" });
    expect(res.status).toBe(204);
    expect(revokeRefreshToken).toHaveBeenCalledWith("rt-1");
    expect(setCookies(res)).toEqual([]);
  });
});

describe("refresh token transport: cookie mode", () => {
  beforeEach(() => {
    process.env.REFRESH_TOKEN_TRANSPORT = "cookie";
  });

  it("login → refresh → logout end to end", async () => {
    // Login: token moves into a hardened cookie, out of the body.
    (issueSession as jest.Mock).mockResolvedValue(session("rt-login", 3600));
    const login = await request(app)
      .post("/auth")
      .set("Origin", ORIGIN)
      .send({ transaction: "tx", account: ACCOUNT });
    expect(login.status).toBe(200);
    expect(login.body).toEqual({ token: "a.b.c", expiresIn: 900, refreshExpiresIn: 3600 });
    expect(login.body.refreshToken).toBeUndefined();
    expect(login.headers["access-control-allow-credentials"]).toBe("true");
    expect(login.headers["cache-control"]).toBe("no-store");
    const loginCookie = setCookies(login).find((c) => c.startsWith("sc_rt="))!;
    expect(loginCookie).toBe(
      "sc_rt=rt-login; HttpOnly; Secure; SameSite=Strict; Path=/auth; Max-Age=3600"
    );

    // Refresh: authenticated by the cookie, rotated into a new cookie.
    (refreshSession as jest.Mock).mockResolvedValue(session("rt-rotated"));
    const refresh = await request(app)
      .post("/auth/refresh")
      .set("Origin", ORIGIN)
      .set("X-Requested-With", "scoutchain")
      .set("Cookie", `sc_rt=${refreshCookieValue(login)}`)
      .send();
    expect(refresh.status).toBe(200);
    expect(refreshSession).toHaveBeenCalledWith("rt-login");
    expect(refresh.body.refreshToken).toBeUndefined();
    expect(refresh.body.token).toBe("a.b.c");
    expect(refreshCookieValue(refresh)).toBe("rt-rotated");
    expect(setCookies(refresh)[0]).toContain("Max-Age=604800");

    // Logout: revokes the current token and clears the cookie.
    const logout = await request(app)
      .post("/auth/logout")
      .set("Origin", ORIGIN)
      .set("X-Requested-With", "scoutchain")
      .set("Cookie", `sc_rt=${refreshCookieValue(refresh)}`);
    expect(logout.status).toBe(204);
    expect(revokeRefreshToken).toHaveBeenCalledWith("rt-rotated");
    const cleared = setCookies(logout).find((c) => c.startsWith("sc_rt="))!;
    expect(cleared).toMatch(/^sc_rt=; /);
    expect(cleared).toContain("Max-Age=0");
    expect(cleared).toContain("Path=/auth");
    expect(cleared).toContain("HttpOnly");
  });

  it("rejects a cookie refresh without the CSRF header", async () => {
    const res = await request(app)
      .post("/auth/refresh")
      .set("Origin", ORIGIN)
      .set("Cookie", "sc_rt=rt-1");
    expect(res.status).toBe(403);
    expect(res.body).toEqual({ error: "csrf_header_required", requestId: expect.any(String) });
    expect(refreshSession).not.toHaveBeenCalled();
  });

  it("rejects a cookie refresh with the wrong CSRF header value", async () => {
    const res = await request(app)
      .post("/auth/refresh")
      .set("Origin", ORIGIN)
      .set("X-Requested-With", "XMLHttpRequest")
      .set("Cookie", "sc_rt=rt-1");
    expect(res.status).toBe(403);
    expect(res.body).toEqual({ error: "csrf_header_required", requestId: expect.any(String) });
    expect(refreshSession).not.toHaveBeenCalled();
  });

  it("rejects a cookie refresh from a disallowed origin", async () => {
    const res = await request(app)
      .post("/auth/refresh")
      .set("Origin", "https://evil.example.com")
      .set("X-Requested-With", "scoutchain")
      .set("Cookie", "sc_rt=rt-1");
    expect(res.status).toBe(403);
    expect(res.body).toEqual({ error: "origin_not_allowed", requestId: expect.any(String) });
    expect(refreshSession).not.toHaveBeenCalled();
  });

  it("rejects a cookie refresh with no Origin header", async () => {
    const res = await request(app)
      .post("/auth/refresh")
      .set("X-Requested-With", "scoutchain")
      .set("Cookie", "sc_rt=rt-1");
    expect(res.status).toBe(403);
    expect(res.body).toEqual({ error: "origin_not_allowed", requestId: expect.any(String) });
    expect(refreshSession).not.toHaveBeenCalled();
  });

  it("rejects a cookie logout that fails CSRF checks and keeps the cookie", async () => {
    const res = await request(app)
      .post("/auth/logout")
      .set("Origin", ORIGIN)
      .set("Cookie", "sc_rt=rt-1");
    expect(res.status).toBe(403);
    expect(revokeRefreshToken).not.toHaveBeenCalled();
    expect(setCookies(res)).toEqual([]);
  });

  it("clears the cookie when the cookie token is invalid", async () => {
    (refreshSession as jest.Mock).mockRejectedValue(new AuthError("invalid_refresh_token"));
    const res = await request(app)
      .post("/auth/refresh")
      .set("Origin", ORIGIN)
      .set("X-Requested-With", "scoutchain")
      .set("Cookie", "sc_rt=stale");
    expect(res.status).toBe(401);
    expect(res.body).toEqual({ error: "invalid_refresh_token", requestId: expect.any(String) });
    expect(setCookies(res).find((c) => c.startsWith("sc_rt="))).toContain("Max-Age=0");
  });

  it("still accepts a body token when no cookie is present", async () => {
    (refreshSession as jest.Mock).mockResolvedValue(session("rt-2"));
    const res = await request(app).post("/auth/refresh").send({ refreshToken: "rt-1" });
    expect(res.status).toBe(200);
    expect(refreshSession).toHaveBeenCalledWith("rt-1");
    expect(res.body.refreshToken).toBeUndefined();
    expect(refreshCookieValue(res)).toBe("rt-2");
  });

  it("allows credentials and the CSRF header on preflight", async () => {
    const res = await request(app)
      .options("/auth/refresh")
      .set("Origin", ORIGIN)
      .set("Access-Control-Request-Method", "POST");
    expect(res.status).toBe(204);
    expect(res.headers["access-control-allow-credentials"]).toBe("true");
    expect(res.headers["access-control-allow-headers"]).toContain("X-Requested-With");
  });
});

describe("parseCookies", () => {
  it("parses multiple cookies and keeps the first duplicate", () => {
    expect(parseCookies("a=1; sc_rt=abc-_; sc_rt=second; b=\"q\"")).toEqual({
      a: "1",
      sc_rt: "abc-_",
      b: "q",
    });
  });

  it("ignores malformed parts and missing headers", () => {
    expect(parseCookies(undefined)).toEqual({});
    expect(parseCookies("novalue; =x; ok=1")).toEqual({ ok: "1" });
  });
});

describe("REFRESH_TOKEN_TRANSPORT config validation", () => {
  const base = {
    JWT_SECRET: "test-jwt-secret-that-is-at-least-32-bytes-long",
    JWT_ALLOW_HS256_MIGRATION: "true",
    SEP10_SIGNING_SECRET: "SCQAXBYFEN4M237TXXDUHGDHAGOO4M5E65RWCGCL5NXGCNK57CNRZF5M",
    HOME_DOMAIN: "scoutchain.test",
    WEB_AUTH_DOMAIN: "auth.scoutchain.test",
    STELLAR_NETWORK: "testnet",
  };

  it("accepts body (default) and cookie with CORS_ORIGINS", () => {
    expect(() => loadConfig({ ...base })).not.toThrow();
    expect(() =>
      loadConfig({ ...base, REFRESH_TOKEN_TRANSPORT: "cookie", CORS_ORIGINS: ORIGIN })
    ).not.toThrow();
  });

  it("rejects unknown transports", () => {
    expect(() => loadConfig({ ...base, REFRESH_TOKEN_TRANSPORT: "header" })).toThrow(
      /REFRESH_TOKEN_TRANSPORT must be one of: body, cookie/
    );
  });

  it("requires CORS_ORIGINS in cookie mode", () => {
    expect(() => loadConfig({ ...base, REFRESH_TOKEN_TRANSPORT: "cookie" })).toThrow(
      /CORS_ORIGINS is required when REFRESH_TOKEN_TRANSPORT=cookie/
    );
  });
});

describe("log redaction", () => {
  it("redacts cookie and set-cookie headers", () => {
    const lines: string[] = [];
    const sink = new Writable({
      write(chunk, _enc, cb) {
        lines.push(chunk.toString());
        cb();
      },
    });
    const log = pino({ redact: { paths: [...LOG_REDACT_PATHS], censor: "[REDACTED]" } }, sink);
    log.info({
      req: { headers: { cookie: "sc_rt=secret-token" } },
      res: { headers: { "set-cookie": "sc_rt=secret-token; HttpOnly" } },
    });
    expect(lines.join("")).not.toContain("secret-token");
    expect(lines.join("")).toContain("[REDACTED]");
  });
});
