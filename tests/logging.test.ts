/**
 * Structured logging: request ids and redaction (#1798).
 *
 * The global setup (tests/setupEnv.ts) replaces src/logger with a fake. This
 * suite swaps in the real pino logger writing to an in-memory stream so the
 * actual redaction rules are exercised.
 */
import { Writable } from "stream";
import request from "supertest";
import { AuthError } from "../src/services/errors";

const mockLogLines: string[] = [];

jest.mock("../src/logger", () => {
  const actual = jest.requireActual("../src/logger");
  // eslint-disable-next-line @typescript-eslint/no-require-imports
  const { Writable: W } = require("stream") as { Writable: typeof Writable };
  const sink = new W({
    write(chunk, _enc, cb) {
      mockLogLines.push(chunk.toString());
      cb();
    },
  });
  return { ...actual, logger: actual.createLogger(sink) };
});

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
  },
}));

import { createLogger, generateRequestId } from "../src/logger";
import { verifyChallengeTx, refreshSession } from "../src/services/sep10";
import { app } from "../src/app";

const SECRET_XDR = "AAAAAgAAAABSECRETCHALLENGEXDR";
const SECRET_REFRESH = "refresh-token-secret-value";
const SECRET_BEARER = "bearer-secret-value";
const ACCOUNT = "GD2DO5BIZZDWS5URPBXFHFZJR3VFXGGAFSRSAGNJA5AWVKXE53LRZM5N";

function logs(): Array<Record<string, unknown>> {
  return mockLogLines.join("").trim().split("\n").filter(Boolean).map((l) => JSON.parse(l));
}

function captured(): { lines: string[]; logger: ReturnType<typeof createLogger> } {
  const lines: string[] = [];
  const sink = new Writable({
    write(chunk, _enc, cb) {
      lines.push(chunk.toString());
      cb();
    },
  });
  return { lines, logger: createLogger(sink) };
}

describe("createLogger redaction", () => {
  it.each(["token", "refreshToken", "transaction", "challenge", "authorization"])(
    "redacts top-level and nested %s",
    (field) => {
      const { lines, logger } = captured();
      logger.info({ [field]: "s3cret", body: { [field]: "s3cret" } }, "event");
      const out = lines.join("");
      expect(out).not.toContain("s3cret");
      const entry = JSON.parse(out);
      expect(entry[field]).toBe("[REDACTED]");
      expect(entry.body[field]).toBe("[REDACTED]");
    }
  );

  it("redacts authorization and cookie request headers", () => {
    const { lines, logger } = captured();
    logger.info({ req: { headers: { authorization: "Bearer s3cret", cookie: "sid=s3cret" } } });
    expect(lines.join("")).not.toContain("s3cret");
  });

  it("keeps non-sensitive fields", () => {
    const { lines, logger } = captured();
    logger.warn({ requestId: "r-1", code: "bad_signature" }, "verification failed");
    expect(JSON.parse(lines.join(""))).toMatchObject({ requestId: "r-1", code: "bad_signature" });
  });
});

describe("generateRequestId", () => {
  const withHeader = (value?: string) =>
    ({ headers: value === undefined ? {} : { "x-request-id": value } }) as never;

  it("reuses a safe incoming id", () => {
    expect(generateRequestId(withHeader("abc-123_X.y"))).toBe("abc-123_X.y");
  });

  it.each([["has\nnewline"], ["a".repeat(129)], [""], ["<script>"]])(
    "replaces unsafe incoming id %j with a UUID",
    (value) => {
      const id = generateRequestId(withHeader(value));
      expect(id).not.toBe(value);
      expect(id).toMatch(/^[0-9a-f-]{36}$/);
    }
  );

  it("generates a UUID when none is sent", () => {
    expect(generateRequestId(withHeader())).toMatch(/^[0-9a-f-]{36}$/);
  });
});

describe("request logging through the app", () => {
  beforeEach(() => {
    mockLogLines.length = 0;
    jest.clearAllMocks();
  });

  it("returns x-request-id and includes it in every log line and error body", async () => {
    (verifyChallengeTx as jest.Mock).mockRejectedValueOnce(
      new AuthError("bad_signature", `signature mismatch for ${SECRET_XDR}`)
    );

    const res = await request(app)
      .post("/auth")
      .set("x-request-id", "client-req-42")
      .set("authorization", `Bearer ${SECRET_BEARER}`)
      .send({ transaction: SECRET_XDR, account: ACCOUNT });

    expect(res.status).toBe(401);
    expect(res.headers["x-request-id"]).toBe("client-req-42");
    expect(res.body).toEqual({ error: "bad_signature", requestId: "client-req-42" });

    const entries = logs();
    expect(entries.length).toBeGreaterThan(0);
    for (const entry of entries) expect(entry.requestId).toBe("client-req-42");
    expect(entries).toContainEqual(expect.objectContaining({ code: "bad_signature" }));
  });

  it("never logs the challenge XDR, bearer token or refresh token", async () => {
    (verifyChallengeTx as jest.Mock).mockRejectedValueOnce(new Error(`boom ${SECRET_XDR}`));
    (refreshSession as jest.Mock).mockRejectedValueOnce(new Error("Invalid refresh token"));

    await request(app)
      .post("/auth")
      .set("authorization", `Bearer ${SECRET_BEARER}`)
      .send({ transaction: SECRET_XDR, account: ACCOUNT });
    await request(app).post("/auth/refresh").send({ refreshToken: SECRET_REFRESH });

    const out = mockLogLines.join("");
    expect(out).not.toContain(SECRET_BEARER);
    expect(out).not.toContain(SECRET_REFRESH);
    expect(out).not.toContain(SECRET_XDR.slice(0, 20));
  });

  it("generates an id when the client sends an unsafe one", async () => {
    const res = await request(app).get("/auth").set("x-request-id", `bad id <${"x".repeat(200)}>`);
    expect(res.headers["x-request-id"]).toMatch(/^[0-9a-f-]{36}$/);
    expect(res.body.requestId).toBe(res.headers["x-request-id"]);
  });

  it("does not add requestId to successful responses", async () => {
    (refreshSession as jest.Mock).mockResolvedValueOnce({ token: "a.b.c", refreshToken: "r", expiresIn: 900 });
    const res = await request(app).post("/auth/refresh").send({ refreshToken: "x" });
    expect(res.status).toBe(200);
    expect(res.body).not.toHaveProperty("requestId");
    expect(res.headers["x-request-id"]).toBeTruthy();
  });
});
