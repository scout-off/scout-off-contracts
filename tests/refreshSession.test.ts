/**
 * Tests for the /auth/refresh error path.
 *
 * Four cases are covered:
 *   1. Token hash is not in the database (unknown token).
 *   2. Token hash is present but already rotated (revokedAt is set).
 *   3. Token hash is present but expired (expiresAt is in the past).
 *   4. The database throws, which should produce a 500.
 *
 * The happy path (successful rotation) is covered by sep10Session.test.ts.
 */

import request from "supertest";
import { AuthError } from "../src/services/errors";

// ---------------------------------------------------------------------------
// Minimal in-memory DB mock, overridden per-test where needed.
// ---------------------------------------------------------------------------

const mockFindUnique = jest.fn();
const mockUpdateMany = jest.fn();

jest.mock("../src/db", () => ({
  prisma: {
    refreshToken: {
      findUnique: (...args: any[]) => mockFindUnique(...args),
      updateMany: (...args: any[]) => mockUpdateMany(...args),
    },
    // Other tables are not exercised by /auth/refresh.
    revokedToken: { findUnique: jest.fn().mockResolvedValue(null) },
    admin: { findUnique: jest.fn().mockResolvedValue(null) },
    validator: { findUnique: jest.fn().mockResolvedValue(null) },
    scout: { findUnique: jest.fn().mockResolvedValue(null) },
    player: { findUnique: jest.fn().mockResolvedValue(null) },
    sep10Challenge: { create: jest.fn(), findUnique: jest.fn(), updateMany: jest.fn() },
    session: { findUnique: jest.fn().mockResolvedValue(null) },
  },
}));

import { app } from "../src/app";

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

function post(refreshToken?: string) {
  return request(app)
    .post("/auth/refresh")
    .send(refreshToken !== undefined ? { refreshToken } : {});
}

// ---------------------------------------------------------------------------
// Validation — no token body
// ---------------------------------------------------------------------------

describe("POST /auth/refresh – request validation", () => {
  it("returns 400 when refreshToken is absent", async () => {
    const res = await post();
    expect(res.status).toBe(400);
    expect(res.body.error).toMatch(/refreshToken/i);
  });
});

// ---------------------------------------------------------------------------
// Invalid-token cases: all must yield 401 { error: "invalid_refresh_token" }
// ---------------------------------------------------------------------------

describe("POST /auth/refresh – invalid token cases", () => {
  beforeEach(() => {
    mockFindUnique.mockReset();
    mockUpdateMany.mockReset();
  });

  it("returns 401 for an unknown token (hash not in DB)", async () => {
    mockFindUnique.mockResolvedValue(null);

    const res = await post("not-in-db");

    expect(res.status).toBe(401);
    expect(res.body.error).toBe("invalid_refresh_token");
    // updateMany must not be called – there is nothing to rotate.
    expect(mockUpdateMany).not.toHaveBeenCalled();
  });

  it("returns 401 for an already-rotated token (revokedAt set)", async () => {
    // findUnique returns a row (hash is known), but updateMany matches 0 rows
    // because the WHERE clause filters revokedAt: null.
    mockFindUnique.mockResolvedValue({
      tokenHash: "some-hash",
      account: "GACCOUNT",
      revokedAt: new Date(Date.now() - 1000),
      expiresAt: new Date(Date.now() + 100_000),
    });
    mockUpdateMany.mockResolvedValue({ count: 0 });

    const res = await post("already-rotated");

    expect(res.status).toBe(401);
    expect(res.body.error).toBe("invalid_refresh_token");
  });

  it("returns 401 for an expired token (expiresAt in the past)", async () => {
    // findUnique returns a row, but updateMany matches 0 rows because
    // the WHERE clause requires expiresAt > now.
    mockFindUnique.mockResolvedValue({
      tokenHash: "some-hash",
      account: "GACCOUNT",
      revokedAt: null,
      expiresAt: new Date(Date.now() - 1000),
    });
    mockUpdateMany.mockResolvedValue({ count: 0 });

    const res = await post("expired");

    expect(res.status).toBe(401);
    expect(res.body.error).toBe("invalid_refresh_token");
  });
});

// ---------------------------------------------------------------------------
// DB error case: must yield 500 (not 401)
// ---------------------------------------------------------------------------

describe("POST /auth/refresh – database error", () => {
  beforeEach(() => {
    mockFindUnique.mockReset();
    mockUpdateMany.mockReset();
  });

  it("returns 500 when findUnique throws", async () => {
    mockFindUnique.mockRejectedValue(new Error("connection refused"));

    const res = await post("any-token");

    expect(res.status).toBe(500);
    expect(res.body.error).toMatch(/internal server error/i);
  });

  it("returns 500 when updateMany throws", async () => {
    mockFindUnique.mockResolvedValue({
      tokenHash: "some-hash",
      account: "GACCOUNT",
      revokedAt: null,
      expiresAt: new Date(Date.now() + 100_000),
    });
    mockUpdateMany.mockRejectedValue(new Error("deadlock detected"));

    const res = await post("valid-looking-token");

    expect(res.status).toBe(500);
    expect(res.body.error).toMatch(/internal server error/i);
  });
});

// ---------------------------------------------------------------------------
// Unit test: AuthError carries the right code from refreshSession()
// ---------------------------------------------------------------------------

describe("AuthError code from refreshSession", () => {
  it("invalid_refresh_token is a valid AuthErrorCode", () => {
    const err = new AuthError("invalid_refresh_token");
    expect(err).toBeInstanceOf(AuthError);
    expect(err.code).toBe("invalid_refresh_token");
    expect(err.name).toBe("AuthError");
  });
});
