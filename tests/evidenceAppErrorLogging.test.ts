import jwt from "jsonwebtoken";
import request from "supertest";
import { Keypair } from "@stellar/stellar-base";

jest.mock("../src/logger", () => ({ logger: { error: jest.fn() } }));

jest.mock("../src/db", () => ({
  prisma: { revokedToken: { findUnique: jest.fn(async () => null) } },
}));

import { config } from "../src/config";
import { createApp } from "../src/evidenceApp";
import { logger } from "../src/logger";

describe("evidence app error handler", () => {
  it("logs unhandled errors and returns a generic 500", async () => {
    const app = createApp({
      database: {
        async query() {
          throw new Error("unexpected query");
        },
      },
      grantChecker: {
        hasEvidenceAccess: async () => {
          throw new Error("simulation failed");
        },
      },
      masterKey: Buffer.alloc(32),
    });
    const token = jwt.sign({ sub: Keypair.random().publicKey(), role: "scout" }, config.jwtSecret, {
      issuer: config.jwtIssuer,
      audience: config.jwtAudience,
      algorithm: "HS256",
      jwtid: "test-jti",
      expiresIn: 3600,
    });

    const response = await request(app)
      .post("/api/evidence/42/3/key")
      .set("Authorization", `Bearer ${token}`)
      .expect(500);

    expect(response.body).toEqual({ error: "Internal server error" });
    expect(logger.error).toHaveBeenCalledTimes(1);
    expect(logger.error).toHaveBeenCalledWith(
      {
        err: { name: "Error", message: "simulation failed" },
        path: "/api/evidence/42/3/key",
      },
      "evidence API: unhandled error"
    );
  });
});
