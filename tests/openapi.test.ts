/**
 * Contract tests: real responses from the auth API are validated against
 * docs/openapi.yaml (#1800). Any drift between src/app.ts and the spec fails here.
 */
import request from "supertest";
import jwt from "jsonwebtoken";
import jestOpenAPI from "jest-openapi";
import { config } from "../src/config";
import { AuthError, AuthErrorCode } from "../src/services/errors";
import { OPENAPI_PATH, loadOpenApiDocument } from "../src/openapi";

jest.mock("../src/services/sep10", () => ({
  buildChallengeTx: jest.fn(),
  verifyChallengeTx: jest.fn(),
  issueSession: jest.fn(),
  refreshSession: jest.fn(),
}));

jest.mock("../src/db", () => ({
  prisma: {
    revokedToken: { create: jest.fn(), findUnique: jest.fn(() => null) },
    sep10Challenge: { findMany: jest.fn(() => []), deleteMany: jest.fn() },
    refreshToken: { findFirst: jest.fn(() => null) },
    admin: { findUnique: jest.fn(() => null) },
    validator: { findUnique: jest.fn(() => null) },
    scout: { findUnique: jest.fn(() => null) },
    player: { findUnique: jest.fn(() => null) },
  },
}));

import { buildChallengeTx, verifyChallengeTx, issueSession, refreshSession } from "../src/services/sep10";
import { app } from "../src/app";

jestOpenAPI(OPENAPI_PATH);

const ACCOUNT = "GD2DO5BIZZDWS5URPBXFHFZJR3VFXGGAFSRSAGNJA5AWVKXE53LRZM5N";
const SESSION = { token: "h.p.s", refreshToken: "refresh", expiresIn: 900, refreshExpiresIn: 604800 };

function bearer(role: string, jti = `${role}-jti`): string {
  return jwt.sign({ sub: ACCOUNT, role, jti }, config.jwtSecret, {
    algorithm: "HS256",
    issuer: config.jwtIssuer || undefined,
    audience: config.jwtAudience || undefined,
  });
}

beforeEach(() => {
  jest.clearAllMocks();
});

describe("spec document", () => {
  it("serves docs/openapi.yaml as JSON at GET /openapi.json", async () => {
    const res = await request(app).get("/openapi.json");
    expect(res.status).toBe(200);
    expect(res.body).toEqual(loadOpenApiDocument());
    expect(res.body.openapi).toMatch(/^3\./);
    expect(res).toSatisfyApiSpec();
  });

  it("lists every stable auth error code", () => {
    const doc = loadOpenApiDocument() as {
      components: { schemas: { AuthErrorCode: { enum: string[] } } };
    };
    const codes: AuthErrorCode[] = [
      "challenge_expired",
      "challenge_replayed",
      "account_mismatch",
      "bad_signature",
      "invalid_challenge",
    ];
    expect(doc.components.schemas.AuthErrorCode.enum.sort()).toEqual(
      [...codes, "invalid_refresh_token"].sort()
    );
  });
});

describe("GET /auth", () => {
  it("200 challenge", async () => {
    (buildChallengeTx as jest.Mock).mockResolvedValueOnce("AAAAchallengeXDR");
    const res = await request(app).get("/auth").query({ account: ACCOUNT });
    expect(res.status).toBe(200);
    expect(res).toSatisfyApiSpec();
  });

  it.each([
    ["missing account", {}],
    ["malformed account", { account: "not-a-key" }],
  ])("400 for %s", async (_label, query) => {
    const res = await request(app).get("/auth").query(query);
    expect(res.status).toBe(400);
    expect(res).toSatisfyApiSpec();
  });

  it("500 without exception details", async () => {
    (buildChallengeTx as jest.Mock).mockRejectedValueOnce(new Error("boom"));
    const res = await request(app).get("/auth").query({ account: ACCOUNT });
    expect(res.status).toBe(500);
    expect(res).toSatisfyApiSpec();
  });
});

describe("POST /auth", () => {
  it("200 session", async () => {
    (verifyChallengeTx as jest.Mock).mockResolvedValueOnce(ACCOUNT);
    (issueSession as jest.Mock).mockResolvedValueOnce(SESSION);
    const res = await request(app).post("/auth").send({ transaction: "AAAA", account: ACCOUNT });
    expect(res.status).toBe(200);
    expect(res).toSatisfyApiSpec();
  });

  it.each<AuthErrorCode>([
    "challenge_expired",
    "challenge_replayed",
    "account_mismatch",
    "bad_signature",
    "invalid_challenge",
  ])("401 %s", async (code) => {
    (verifyChallengeTx as jest.Mock).mockRejectedValueOnce(new AuthError(code));
    const res = await request(app).post("/auth").send({ transaction: "AAAA", account: ACCOUNT });
    expect(res.status).toBe(401);
    expect(res.body.error).toBe(code);
    expect(res).toSatisfyApiSpec();
  });

  it.each([
    ["missing fields", {}],
    ["non-string transaction", { transaction: 5, account: ACCOUNT }],
    ["invalid account", { transaction: "AAAA", account: "GBAD" }],
  ])("400 for %s", async (_label, body) => {
    const res = await request(app).post("/auth").send(body);
    expect(res.status).toBe(400);
    expect(res).toSatisfyApiSpec();
  });

  it("413 for an oversized body", async () => {
    const res = await request(app)
      .post("/auth")
      .send({ transaction: "A".repeat(200_000), account: ACCOUNT });
    expect(res.status).toBe(413);
    expect(res).toSatisfyApiSpec();
  });

  it("500 for unexpected errors", async () => {
    (verifyChallengeTx as jest.Mock).mockRejectedValueOnce(new Error("db down"));
    const res = await request(app).post("/auth").send({ transaction: "AAAA", account: ACCOUNT });
    expect(res.status).toBe(500);
    expect(res).toSatisfyApiSpec();
  });
});

describe("POST /auth/refresh", () => {
  it("200 session", async () => {
    (refreshSession as jest.Mock).mockResolvedValueOnce(SESSION);
    const res = await request(app).post("/auth/refresh").send({ refreshToken: "r" });
    expect(res.status).toBe(200);
    expect(res).toSatisfyApiSpec();
  });

  it("400 when refreshToken is missing", async () => {
    const res = await request(app).post("/auth/refresh").send({});
    expect(res.status).toBe(400);
    expect(res).toSatisfyApiSpec();
  });

  it("401 invalid_refresh_token", async () => {
    (refreshSession as jest.Mock).mockRejectedValueOnce(new AuthError("invalid_refresh_token"));
    const res = await request(app).post("/auth/refresh").send({ refreshToken: "r" });
    expect(res.status).toBe(401);
    expect(res.body.error).toBe("invalid_refresh_token");
    expect(res).toSatisfyApiSpec();
  });

  it("500 for unexpected errors", async () => {
    (refreshSession as jest.Mock).mockRejectedValueOnce(new Error("db down"));
    const res = await request(app).post("/auth/refresh").send({ refreshToken: "r" });
    expect(res.status).toBe(500);
    expect(res).toSatisfyApiSpec();
  });
});

describe("POST /api/admin/tokens/revoke", () => {
  it("200 revoked", async () => {
    const res = await request(app)
      .post("/api/admin/tokens/revoke")
      .set("Authorization", `Bearer ${bearer("admin")}`)
      .send({ token: bearer("player", "target-jti") });
    expect(res.status).toBe(200);
    expect(res).toSatisfyApiSpec();
  });

  it("400 invalid_request for a non-JWT token", async () => {
    const res = await request(app)
      .post("/api/admin/tokens/revoke")
      .set("Authorization", `Bearer ${bearer("admin")}`)
      .send({ token: "not-a-jwt" });
    expect(res.status).toBe(400);
    expect(res).toSatisfyApiSpec();
  });

  it("401 without a bearer token", async () => {
    const res = await request(app).post("/api/admin/tokens/revoke").send({ token: "x" });
    expect(res.status).toBe(401);
    expect(res).toSatisfyApiSpec();
  });

  it("403 for a non-admin role", async () => {
    const res = await request(app)
      .post("/api/admin/tokens/revoke")
      .set("Authorization", `Bearer ${bearer("scout")}`)
      .send({ token: bearer("player", "target-jti") });
    expect(res.status).toBe(403);
    expect(res).toSatisfyApiSpec();
  });
});

describe("GET /api/tokens/me", () => {
  it("200 claims", async () => {
    const res = await request(app)
      .get("/api/tokens/me")
      .set("Authorization", `Bearer ${bearer("player")}`);
    expect(res.status).toBe(200);
    expect(res).toSatisfyApiSpec();
  });

  it("401 without a bearer token", async () => {
    const res = await request(app).get("/api/tokens/me");
    expect(res.status).toBe(401);
    expect(res).toSatisfyApiSpec();
  });
});
