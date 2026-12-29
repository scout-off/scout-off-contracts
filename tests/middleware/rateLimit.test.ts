import request from "supertest";

// Each test re-imports the whole app after jest.resetModules().
jest.setTimeout(30_000);

// Save original env before any modules load
const ORIGINAL_ENV = { ...process.env };

describe("getClientIp", () => {
  beforeAll(() => {
    process.env.JWT_SECRET = "test-jwt-secret-that-is-at-least-32-bytes-long";
    process.env.JWT_ALLOW_HS256_MIGRATION = "true";
    process.env.SEP10_SIGNING_SECRET = "SCQAXBYFEN4M237TXXDUHGDHAGOO4M5E65RWCGCL5NXGCNK57CNRZF5M";
    process.env.HOME_DOMAIN = "scoutchain.test";
    process.env.WEB_AUTH_DOMAIN = "auth.scoutchain.test";
    process.env.STELLAR_NETWORK = "testnet";
    process.env.GET_AUTH_ACCOUNT_LIMIT = "5";
    process.env.GET_AUTH_IP_LIMIT = "20";
    process.env.POST_AUTH_IP_LIMIT = "50";
    process.env.POST_AUTH_REFRESH_IP_LIMIT = "20";
    process.env.ADMIN_IP_LIMIT = "20";
  });

  afterAll(() => {
    process.env = ORIGINAL_ENV;
  });

  let getClientIp: (req: { ip?: string; connection?: { remoteAddress?: string } }) => string;

  beforeEach(() => {
    // Clear module cache to ensure fresh import
    jest.resetModules();
    
    const { getClientIp: clientIp } = require("../../src/middleware/rateLimit");
    getClientIp = clientIp;
  });

  it("returns req.ip when available", () => {
    const req = { ip: "1.2.3.4" };
    expect(getClientIp(req)).toBe("1.2.3.4");
  });

  it("falls back to socket address when ip is missing", () => {
    const req = {
      connection: { remoteAddress: "192.168.1.100" },
    };
    expect(getClientIp(req)).toBe("192.168.1.100");
  });

  it("returns unknown when neither ip nor socket address is available", () => {
    const req = {};
    expect(getClientIp(req)).toBe("unknown");
  });
});

describe("GET /auth rate limiting", () => {
  beforeAll(() => {
    process.env.JWT_SECRET = "test-jwt-secret-that-is-at-least-32-bytes-long";
    process.env.JWT_ALLOW_HS256_MIGRATION = "true";
    process.env.SEP10_SIGNING_SECRET = "SCQAXBYFEN4M237TXXDUHGDHAGOO4M5E65RWCGCL5NXGCNK57CNRZF5M";
    process.env.HOME_DOMAIN = "scoutchain.test";
    process.env.WEB_AUTH_DOMAIN = "auth.scoutchain.test";
    process.env.STELLAR_NETWORK = "testnet";
  });

  afterAll(() => {
    process.env = ORIGINAL_ENV;
  });

  const VALID_ACCOUNT = "GD2DO5BIZZDWS5URPBXFHFZJR3VFXGGAFSRSAGNJA5AWVKXE53LRZM5N";

  function mockPrisma() {
    jest.mock("../../src/db", () => ({
      prisma: {
        sep10Challenge: {
          findMany: jest.fn().mockResolvedValue([]),
          deleteMany: jest.fn(),
          create: jest.fn(),
        },
        revokedToken: {
          findUnique: jest.fn().mockResolvedValue(null),
          create: jest.fn(),
        },
      },
    }));
  }

  function createFreshApp(customEnv: Record<string, string> = {}) {
    // Restore original env first
    process.env = { ...ORIGINAL_ENV };
    
    // Apply custom environment
    Object.assign(process.env, {
      JWT_SECRET: "test-jwt-secret-that-is-at-least-32-bytes-long",
      JWT_ALLOW_HS256_MIGRATION: "true",
      SEP10_SIGNING_SECRET: "SCQAXBYFEN4M237TXXDUHGDHAGOO4M5E65RWCGCL5NXGCNK57CNRZF5M",
      HOME_DOMAIN: "scoutchain.test",
      WEB_AUTH_DOMAIN: "auth.scoutchain.test",
      STELLAR_NETWORK: "testnet",
      ...customEnv,
    });

    // Clear module cache
    jest.resetModules();
    
    mockPrisma();
    
    // Import fresh modules
    const { initRateLimiting } = require("../../src/middleware/rateLimit");
    const { app } = require("../../src/app");
    
    // Re-initialize rate limiting to pick up new config
    const rateLimits = initRateLimiting(app);
    
    return { app, rateLimits };
  }

  beforeEach(() => {
    process.env.GET_AUTH_ACCOUNT_LIMIT = "5";
    process.env.GET_AUTH_IP_LIMIT = "20";
  });

  describe("per-account limit (5 requests per minute)", () => {
    it("allows up to the limit", async () => {
      const { app } = createFreshApp({ GET_AUTH_ACCOUNT_LIMIT: "5" });
      
      for (let i = 0; i < 5; i++) {
        const res = await request(app).get("/auth").query({ account: VALID_ACCOUNT });
        expect(res.status).toBe(200);
      }
    });

    it("returns 429 on the 6th request from the same account", async () => {
      const { app } = createFreshApp({ GET_AUTH_ACCOUNT_LIMIT: "5" });

      for (let i = 0; i < 5; i++) {
        await request(app).get("/auth").query({ account: VALID_ACCOUNT });
      }
      
      const res = await request(app).get("/auth").query({ account: VALID_ACCOUNT });
      expect(res.status).toBe(429);
      expect(res.body.error).toBe("rate_limited");
    });

    it("a different account from the same IP still passes until its own limit", async () => {
      const ACCOUNT_2 = "GDIRRUA6VPPRJCHD2I3FNOVBHCLC6RJA3I7LVSEGIAXP4WEAMG7ARO3B";
      const { app } = createFreshApp({ GET_AUTH_ACCOUNT_LIMIT: "5" });

      // Exhaust account 1's limit
      for (let i = 0; i < 5; i++) {
        await request(app).get("/auth").query({ account: VALID_ACCOUNT });
      }

      // Account 1 should be rate limited
      const res1 = await request(app).get("/auth").query({ account: VALID_ACCOUNT });
      expect(res1.status).toBe(429);

      // Account 2 should still work (different bucket)
      const res2 = await request(app).get("/auth").query({ account: ACCOUNT_2 });
      expect(res2.status).toBe(200);
    });
  });

  describe("IP-based limit fallback when account is missing", () => {
    it("uses IP key when account query parameter is missing", async () => {
      const { app } = createFreshApp({ GET_AUTH_IP_LIMIT: "3" });

      for (let i = 0; i < 3; i++) {
        const res = await request(app).get("/auth");
        // Rejected by validation (400), but still counted against the IP.
        expect(res.status).toBe(400);
      }

      // 4th request should be rate limited
      const res = await request(app).get("/auth");
      expect(res.status).toBe(429);
      expect(res.body.error).toBe("rate_limited");
    });

    it("uses IP key when account is an empty string", async () => {
      const { app } = createFreshApp({ GET_AUTH_IP_LIMIT: "3" });

      for (let i = 0; i < 3; i++) {
        const res = await request(app).get("/auth").query({ account: "" });
        // Rejected by validation (400), but still counted against the IP.
        expect(res.status).toBe(400);
      }

      const res = await request(app).get("/auth").query({ account: "" });
      expect(res.status).toBe(429);
      expect(res.body.error).toBe("rate_limited");
    });
  });

  describe("array account parameter handling", () => {
    it("falls back to IP key when account is an array (doesn't throw)", async () => {
      const { app } = createFreshApp();

      // Array account should fall back to IP key
      const res = await request(app).get("/auth").query({ account: [VALID_ACCOUNT, "another"] });
      // Request validation should fail with 400, not throw
      expect(res.status).toBe(400);
      expect(res.body).toBeDefined();
    });
  });

  describe("429 response body", () => {
    it("includes error: rate_limited in the response", async () => {
      const { app } = createFreshApp({ GET_AUTH_ACCOUNT_LIMIT: "5" });

      // Exhaust the limit
      for (let i = 0; i < 5; i++) {
        await request(app).get("/auth").query({ account: VALID_ACCOUNT });
      }

      const res = await request(app).get("/auth").query({ account: VALID_ACCOUNT });
      expect(res.status).toBe(429);
      expect(res.body.error).toBe("rate_limited");
      expect(res.body).toHaveProperty("message");
      expect(res.body).toHaveProperty("retryAfter");
    });
  });
});

describe("POST /auth rate limiting", () => {
  beforeAll(() => {
    process.env.JWT_SECRET = "test-jwt-secret-that-is-at-least-32-bytes-long";
    process.env.JWT_ALLOW_HS256_MIGRATION = "true";
    process.env.SEP10_SIGNING_SECRET = "SCQAXBYFEN4M237TXXDUHGDHAGOO4M5E65RWCGCL5NXGCNK57CNRZF5M";
    process.env.HOME_DOMAIN = "scoutchain.test";
    process.env.WEB_AUTH_DOMAIN = "auth.scoutchain.test";
    process.env.STELLAR_NETWORK = "testnet";
  });

  afterAll(() => {
    process.env = ORIGINAL_ENV;
  });

  function mockPrisma() {
    jest.mock("../../src/db", () => ({
      prisma: {
        sep10Challenge: {
          findMany: jest.fn().mockResolvedValue([]),
          deleteMany: jest.fn(),
          create: jest.fn(),
        },
        revokedToken: {
          findUnique: jest.fn().mockResolvedValue(null),
          create: jest.fn(),
        },
      },
    }));
  }

  function createFreshApp(customEnv: Record<string, string> = {}) {
    process.env = { ...ORIGINAL_ENV };
    
    Object.assign(process.env, {
      JWT_SECRET: "test-jwt-secret-that-is-at-least-32-bytes-long",
      JWT_ALLOW_HS256_MIGRATION: "true",
      SEP10_SIGNING_SECRET: "SCQAXBYFEN4M237TXXDUHGDHAGOO4M5E65RWCGCL5NXGCNK57CNRZF5M",
      HOME_DOMAIN: "scoutchain.test",
      WEB_AUTH_DOMAIN: "auth.scoutchain.test",
      STELLAR_NETWORK: "testnet",
      ...customEnv,
    });

    jest.resetModules();
    mockPrisma();
    
    const { initRateLimiting } = require("../../src/middleware/rateLimit");
    const { app } = require("../../src/app");
    
    initRateLimiting(app);
    
    return app;
  }

  it("limits requests per IP", async () => {
    const app = createFreshApp({ POST_AUTH_IP_LIMIT: "3" });

    for (let i = 0; i < 3; i++) {
      await request(app).post("/auth").send({
        account: "GD2DO5BIZZDWS5URPBXFHFZJR3VFXGGAFSRSAGNJA5AWVKXE53LRZM5N",
        transaction: "tx",
      });
    }

    const res = await request(app).post("/auth").send({
      account: "GD2DO5BIZZDWS5URPBXFHFZJR3VFXGGAFSRSAGNJA5AWVKXE53LRZM5N",
      transaction: "tx",
    });
    expect(res.status).toBe(429);
    expect(res.body.error).toBe("rate_limited");
  });
});

describe("POST /auth/refresh rate limiting", () => {
  beforeAll(() => {
    process.env.JWT_SECRET = "test-jwt-secret-that-is-at-least-32-bytes-long";
    process.env.JWT_ALLOW_HS256_MIGRATION = "true";
    process.env.SEP10_SIGNING_SECRET = "SCQAXBYFEN4M237TXXDUHGDHAGOO4M5E65RWCGCL5NXGCNK57CNRZF5M";
    process.env.HOME_DOMAIN = "scoutchain.test";
    process.env.WEB_AUTH_DOMAIN = "auth.scoutchain.test";
    process.env.STELLAR_NETWORK = "testnet";
  });

  afterAll(() => {
    process.env = ORIGINAL_ENV;
  });

  function mockPrisma() {
    jest.mock("../../src/db", () => ({
      prisma: {
        sep10Challenge: {
          findMany: jest.fn().mockResolvedValue([]),
          deleteMany: jest.fn(),
          create: jest.fn(),
        },
        revokedToken: {
          findUnique: jest.fn().mockResolvedValue(null),
          create: jest.fn(),
        },
      },
    }));
  }

  function createFreshApp(customEnv: Record<string, string> = {}) {
    process.env = { ...ORIGINAL_ENV };
    
    Object.assign(process.env, {
      JWT_SECRET: "test-jwt-secret-that-is-at-least-32-bytes-long",
      JWT_ALLOW_HS256_MIGRATION: "true",
      SEP10_SIGNING_SECRET: "SCQAXBYFEN4M237TXXDUHGDHAGOO4M5E65RWCGCL5NXGCNK57CNRZF5M",
      HOME_DOMAIN: "scoutchain.test",
      WEB_AUTH_DOMAIN: "auth.scoutchain.test",
      STELLAR_NETWORK: "testnet",
      ...customEnv,
    });

    jest.resetModules();
    mockPrisma();
    
    const { initRateLimiting } = require("../../src/middleware/rateLimit");
    const { app } = require("../../src/app");
    
    initRateLimiting(app);
    
    return app;
  }

  it("limits requests per IP", async () => {
    const app = createFreshApp({ POST_AUTH_REFRESH_IP_LIMIT: "2" });

    for (let i = 0; i < 2; i++) {
      await request(app).post("/auth/refresh").send({
        refreshToken: "refresh-token",
      });
    }

    const res = await request(app).post("/auth/refresh").send({
      refreshToken: "refresh-token",
    });
    expect(res.status).toBe(429);
    expect(res.body.error).toBe("rate_limited");
  });
});

describe("Admin endpoint rate limiting", () => {
  beforeAll(() => {
    process.env.JWT_SECRET = "test-jwt-secret-that-is-at-least-32-bytes-long";
    process.env.JWT_ALLOW_HS256_MIGRATION = "true";
    process.env.SEP10_SIGNING_SECRET = "SCQAXBYFEN4M237TXXDUHGDHAGOO4M5E65RWCGCL5NXGCNK57CNRZF5M";
    process.env.HOME_DOMAIN = "scoutchain.test";
    process.env.WEB_AUTH_DOMAIN = "auth.scoutchain.test";
    process.env.STELLAR_NETWORK = "testnet";
  });

  afterAll(() => {
    process.env = ORIGINAL_ENV;
  });

  function mockPrisma() {
    jest.mock("../../src/db", () => ({
      prisma: {
        sep10Challenge: {
          findMany: jest.fn().mockResolvedValue([]),
          deleteMany: jest.fn(),
          create: jest.fn(),
        },
        revokedToken: {
          findUnique: jest.fn().mockResolvedValue(null),
          create: jest.fn(),
        },
      },
    }));
  }

  function mockAuthMiddleware() {
    jest.mock("../../src/middleware/auth", () => ({
      requireAuth: jest.fn((_req: unknown, _res: unknown, next: () => void) => next()),
      requireAuthAllowUnknown: jest.fn((_req: unknown, _res: unknown, next: () => void) => next()),
      requireRole: jest.fn(() => (_req: unknown, _res: unknown, next: () => void) => next()),
    }));
  }

  function createFreshApp(customEnv: Record<string, string> = {}) {
    process.env = { ...ORIGINAL_ENV };
    
    Object.assign(process.env, {
      JWT_SECRET: "test-jwt-secret-that-is-at-least-32-bytes-long",
      JWT_ALLOW_HS256_MIGRATION: "true",
      SEP10_SIGNING_SECRET: "SCQAXBYFEN4M237TXXDUHGDHAGOO4M5E65RWCGCL5NXGCNK57CNRZF5M",
      HOME_DOMAIN: "scoutchain.test",
      WEB_AUTH_DOMAIN: "auth.scoutchain.test",
      STELLAR_NETWORK: "testnet",
      ...customEnv,
    });

    jest.resetModules();
    mockPrisma();
    mockAuthMiddleware();
    
    const { initRateLimiting } = require("../../src/middleware/rateLimit");
    const { app } = require("../../src/app");
    
    initRateLimiting(app);
    
    return app;
  }

  it("limits admin requests per IP", async () => {
    const app = createFreshApp({ ADMIN_IP_LIMIT: "2" });

    for (let i = 0; i < 2; i++) {
      await request(app).post("/api/admin/tokens/revoke").send({
        token: "test-token",
      });
    }

    const res = await request(app).post("/api/admin/tokens/revoke").send({
      token: "test-token",
    });
    expect(res.status).toBe(429);
    expect(res.body.error).toBe("rate_limited");
  });
});
