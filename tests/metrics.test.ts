import request from "supertest";
import { register } from "../src/metrics";
import jwt from "jsonwebtoken";
import { config } from "../src/config";
import { AuthError } from "../src/services/errors";
import { logOutput } from "./setupEnv";

// Mock services before importing app
jest.mock("../src/services/sep10", () => ({
  buildChallengeTx: jest.fn(),
  verifyChallengeTx: jest.fn(),
  issueSep10Token: jest.fn(),
  issueSession: jest.fn(),
  refreshSession: jest.fn(),
  deriveRole: jest.fn(() => "player"),
  sep10Config: jest.fn(() => ({
    serverKeypair: { publicKey: "GD2DO5BIZZDWS5URPBXFHFZJR3VFXGGAFSRSAGNJA5AWVKXE53LRZM5N" },
    homeDomain: "test.com",
    webAuthDomain: "auth.test.com",
    networkPassphrase: "test",
  })),
}));

// Mock prisma before importing app
jest.mock("../src/db", () => ({
  prisma: {
    revokedToken: {
      create: jest.fn(),
      findUnique: jest.fn(() => null),
    },
    sep10Challenge: {
      findMany: jest.fn(() => []),
      deleteMany: jest.fn(),
    },
    admin: {
      findUnique: jest.fn(() => null),
    },
    validator: {
      findUnique: jest.fn(() => null),
    },
    scout: {
      findUnique: jest.fn(() => null),
    },
    player: {
      findUnique: jest.fn(() => null),
    },
  },
}));

// Import app after all mocks
import { app } from "../src/app";

// At least 24 bytes, as loadConfig requires.
const METRICS_TOKEN = "test-metrics-token-0123456789";

/** Scrape /metrics with the configured bearer token. */
function scrape() {
  return request(app).get("/metrics").set("Authorization", `Bearer ${METRICS_TOKEN}`);
}

describe("GET /metrics", () => {
  beforeEach(() => {
    process.env.METRICS_TOKEN = METRICS_TOKEN;
    register.resetMetrics();
  });

  afterAll(() => {
    delete process.env.METRICS_TOKEN;
  });

  describe("access control", () => {
    it("is disabled (404) when METRICS_TOKEN is not configured", async () => {
      delete process.env.METRICS_TOKEN;
      const res = await scrape();
      expect(res.status).toBe(404);
      expect(res.text).not.toContain("# HELP");
    });

    it("returns 401 when no token provided", async () => {
      const res = await request(app).get("/metrics");
      expect(res.status).toBe(401);
      expect(res.headers["www-authenticate"]).toContain("Bearer");
      expect(res.body).toEqual({ error: "Unauthorized" });
    });

    it("returns 401 when an invalid bearer token is provided", async () => {
      const res = await scrape().set("Authorization", "Bearer wrong-token");
      expect(res.status).toBe(401);
    });

    it("rejects the token as a query parameter (it would leak into access logs)", async () => {
      const res = await request(app).get(`/metrics?token=${METRICS_TOKEN}`);
      expect(res.status).toBe(401);
    });

    it("accepts a query-string token only when METRICS_ALLOW_QUERY_TOKEN=true", async () => {
      process.env.METRICS_ALLOW_QUERY_TOKEN = "true";
      try {
        const res = await request(app).get(`/metrics?token=${METRICS_TOKEN}`);
        expect(res.status).toBe(200);
      } finally {
        delete process.env.METRICS_ALLOW_QUERY_TOKEN;
      }
    });

    it("returns 200 when the token is provided as the Basic auth password", async () => {
      const basic = Buffer.from(`metrics:${METRICS_TOKEN}`).toString("base64");
      const res = await request(app).get("/metrics").set("Authorization", `Basic ${basic}`);
      expect(res.status).toBe(200);
    });

    it("returns 401 without throwing for mismatched-length tokens", async () => {
      const res = await scrape().set("Authorization", "Bearer short");
      expect(res.status).toBe(401);
    });

    it("never logs the metrics token, even when sent in the query string", async () => {
      logOutput.length = 0;
      await request(app).get(`/metrics?token=${METRICS_TOKEN}`);
      expect(JSON.stringify(logOutput)).not.toContain(METRICS_TOKEN);
    });

    it("returns 200 when the token is provided as a bearer credential", async () => {
      const res = await scrape();
      expect(res.status).toBe(200);
    });
  });

  describe("exposition", () => {
    it("returns Prometheus text format", async () => {
      const res = await scrape();
      expect(res.headers["content-type"]).toContain("text/plain");
      expect(res.text).toContain("# HELP");
      expect(res.text).toContain("# TYPE");
    });

    it("includes process metrics (nodejs_eventloop_lag_seconds)", async () => {
      const res = await scrape();
      expect(res.text).toContain("nodejs_eventloop_lag_seconds");
    });

    it("exposes every domain metric", async () => {
      const res = await scrape();
      for (const name of [
        "http_request_duration_seconds",
        "auth_challenges_issued_total",
        "auth_verifications_total",
        "auth_refresh_total",
        "tokens_revoked_total",
        "db_query_duration_seconds",
      ]) {
        expect(res.text).toContain(`# TYPE ${name}`);
      }
    });
  });

  describe("route label cardinality", () => {
    it("labels requests with the route template, not the concrete URL", async () => {
      await request(app).get("/auth").query({ account: "GD2DO5BIZZDWS5URPBXFHFZJR3VFXGGAFSRSAGNJA5AWVKXE53LRZM5N" });
      await request(app).get("/api/players/12345");
      await request(app).get("/api/players/67890");

      const res = await scrape();
      expect(res.text).toMatch(/http_request_duration_seconds_count\{method="GET",route="\/auth",status="\d+"\} \d+/);
      expect(res.text).toMatch(/route="\/api\/players\/:playerId"/);
      expect(res.text).not.toContain("12345");
      expect(res.text).not.toContain("GD2DO5BIZZDWS5URPBXFHFZJR3VFXGGAFSRSAGNJA5AWVKXE53LRZM5N");
    });

    it("groups unknown paths under route=\"unmatched\"", async () => {
      await request(app).get("/wp-admin/GABCDEF123/setup.php");
      await request(app).get("/random/9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08");

      const res = await scrape();
      expect(res.text).toMatch(/route="unmatched",status="404"/);
      expect(res.text).not.toContain("wp-admin");
      expect(res.text).not.toContain("9f86d081884c7d659a2feaa0c55ad015");
    });
  });

  describe("db_query_duration_seconds", () => {
    it("labels raw queries (no Prisma model) as model=\"raw\"", () => {
      const { dbQueryDuration } = jest.requireActual("../src/metrics");
      dbQueryDuration.labels("raw", "$queryRaw").observe(0.001);
      return scrape().then((res) => {
        expect(res.text).toMatch(/db_query_duration_seconds_count\{model="raw",action="\$queryRaw"\} 1/);
      });
    });
  });

  describe("counter increments", () => {

    it("increments auth_challenges_issued_total after successful GET /auth", async () => {
      const initialMetrics = await scrape();
      const initialChallengesMatch = initialMetrics.text.match(/auth_challenges_issued_total (\d+)/);
      const initialChallenges = initialChallengesMatch ? parseInt(initialChallengesMatch[1], 10) : 0;

      await request(app).get("/auth").query({ account: "GD2DO5BIZZDWS5URPBXFHFZJR3VFXGGAFSRSAGNJA5AWVKXE53LRZM5N" });

      const finalMetrics = await scrape();
      const finalChallengesMatch = finalMetrics.text.match(/auth_challenges_issued_total (\d+)/);
      const finalChallenges = finalChallengesMatch ? parseInt(finalChallengesMatch[1], 10) : 0;

      expect(finalChallenges).toBe(initialChallenges + 1);
    });

    it("increments auth_verifications_total with result=ok after successful POST /auth", async () => {
      const initialMetrics = await scrape();
      const initialOkMatch = initialMetrics.text.match(/auth_verifications_total{result="ok"} (\d+)/);
      const initialOk = initialOkMatch ? parseInt(initialOkMatch[1], 10) : 0;

      // Mock services for successful auth
      (jest.mocked(require("../src/services/sep10").verifyChallengeTx)).mockResolvedValue("GD2DO5BIZZDWS5URPBXFHFZJR3VFXGGAFSRSAGNJA5AWVKXE53LRZM5N");
      (jest.mocked(require("../src/services/sep10").issueSep10Token)).mockReturnValue("eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiJ0ZXN0Iiwicm9sZSI6InBsYXllciIsImp0aSI6InRlc3QifQ.test");
      (jest.mocked(require("../src/services/sep10").issueSession)).mockReturnValue({ token: "token", refreshToken: "refresh", expiresIn: 900 });
      (jest.mocked(require("../src/services/sep10").deriveRole)).mockReturnValue("player");

      await request(app).post("/auth").send({
        transaction: "test-transaction",
        account: "GD2DO5BIZZDWS5URPBXFHFZJR3VFXGGAFSRSAGNJA5AWVKXE53LRZM5N",
      });

      const finalMetrics = await scrape();
      const finalOkMatch = finalMetrics.text.match(/auth_verifications_total{result="ok"} (\d+)/);
      const finalOk = finalOkMatch ? parseInt(finalOkMatch[1], 10) : 0;

      expect(finalOk).toBe(initialOk + 1);
    });

    it("increments auth_verifications_total with result=challenge_expired after expired challenge", async () => {
      const initialMetrics = await scrape();
      const initialExpiredMatch = initialMetrics.text.match(/auth_verifications_total{result="challenge_expired"} (\d+)/);
      const initialExpired = initialExpiredMatch ? parseInt(initialExpiredMatch[1], 10) : 0;

      (jest.mocked(require("../src/services/sep10").verifyChallengeTx)).mockRejectedValue(
        new AuthError("challenge_expired", "The transaction has expired")
      );

      await request(app).post("/auth").send({
        transaction: "test-transaction",
        account: "GD2DO5BIZZDWS5URPBXFHFZJR3VFXGGAFSRSAGNJA5AWVKXE53LRZM5N",
      });

      const finalMetrics = await scrape();
      const finalExpiredMatch = finalMetrics.text.match(/auth_verifications_total{result="challenge_expired"} (\d+)/);
      const finalExpired = finalExpiredMatch ? parseInt(finalExpiredMatch[1], 10) : 0;

      expect(finalExpired).toBe(initialExpired + 1);
    });

    it("increments auth_refresh_total with result=ok after successful POST /auth/refresh", async () => {
      const initialMetrics = await scrape();
      const initialOkMatch = initialMetrics.text.match(/auth_refresh_total{result="ok"} (\d+)/);
      const initialOk = initialOkMatch ? parseInt(initialOkMatch[1], 10) : 0;

      (jest.mocked(require("../src/services/sep10").refreshSession)).mockResolvedValue({
        token: "new-token",
        refreshToken: "new-refresh",
        expiresIn: 900,
      });

      await request(app).post("/auth/refresh").send({ refreshToken: "valid-refresh-token" });

      const finalMetrics = await scrape();
      const finalOkMatch = finalMetrics.text.match(/auth_refresh_total{result="ok"} (\d+)/);
      const finalOk = finalOkMatch ? parseInt(finalOkMatch[1], 10) : 0;

      expect(finalOk).toBe(initialOk + 1);
    });

    it("increments auth_refresh_total with result=invalid_refresh_token after invalid refresh token", async () => {
      const initialMetrics = await scrape();
      const initialInvalidMatch = initialMetrics.text.match(/auth_refresh_total{result="invalid_refresh_token"} (\d+)/);
      const initialInvalid = initialInvalidMatch ? parseInt(initialInvalidMatch[1], 10) : 0;

      (jest.mocked(require("../src/services/sep10").refreshSession)).mockRejectedValue(new AuthError("invalid_refresh_token"));

      await request(app).post("/auth/refresh").send({ refreshToken: "invalid-refresh-token" });

      const finalMetrics = await scrape();
      const finalInvalidMatch = finalMetrics.text.match(/auth_refresh_total{result="invalid_refresh_token"} (\d+)/);
      const finalInvalid = finalInvalidMatch ? parseInt(finalInvalidMatch[1], 10) : 0;

      expect(finalInvalid).toBe(initialInvalid + 1);
    });

    it("increments tokens_revoked_total after successful POST /api/admin/tokens/revoke", async () => {
      const initialMetrics = await scrape();
      const initialRevokedMatch = initialMetrics.text.match(/tokens_revoked_total (\d+)/);
      const initialRevoked = initialRevokedMatch ? parseInt(initialRevokedMatch[1], 10) : 0;

      const signOpts: jwt.SignOptions = {
        algorithm: "HS256",
        issuer: config.jwtIssuer,
        audience: config.jwtAudience,
      };
      const adminToken = jwt.sign(
        { sub: "GDIRRUA6VPPRJCHD2I3FNOVBHCLC6RJA3I7LVSEGIAXP4WEAMG7ARO3B", role: "admin", jti: "admin-jti" },
        config.jwtSecret,
        signOpts
      );
      const targetToken = jwt.sign(
        { sub: "player", role: "player", jti: "target-jti" },
        config.jwtSecret,
        signOpts
      );

      await request(app)
        .post("/api/admin/tokens/revoke")
        .set("Authorization", `Bearer ${adminToken}`)
        .send({ token: targetToken });

      const finalMetrics = await scrape();
      const finalRevokedMatch = finalMetrics.text.match(/tokens_revoked_total (\d+)/);
      const finalRevoked = finalRevokedMatch ? parseInt(finalRevokedMatch[1], 10) : 0;

      expect(finalRevoked).toBe(initialRevoked + 1);
    });
  });
});
