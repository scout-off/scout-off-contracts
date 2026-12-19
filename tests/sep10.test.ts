import request from "supertest";
import jwt from "jsonwebtoken";
import { prisma } from "../../src/db";
import { deriveRole, issueSep10Token } from "../../src/services/sep10";
import app from "../../src/app";

// Mock the Stellar SDK WebAuth methods used by app.ts routes.
jest.mock("@stellar/stellar-sdk", () => ({
  ...jest.requireActual("@stellar/stellar-sdk"),
  WebAuth: {
    buildChallengeTx: jest.fn().mockReturnValue("CHALLENGE_XDR"),
    readChallengeTx: jest
      .fn()
      .mockReturnValue(
        "GABCDEF1234567890ABCDEF1234567890ABCDEF1234567890ABCDEF12",
      ),
    verifyChallengeTxSigners: jest.fn().mockReturnValue([]),
  },
}));

// Mock the Prisma client methods used for role derivation.
jest.mock("../../src/db", () => ({
/**
 * Role derivation for SEP-10 sessions (`deriveRole`).
 *
 * The HTTP challenge/verify/refresh flow is covered by `sep10Session.test.ts`
 * and `authEndpoint.test.ts`; this suite pins the role priority order
 * admin > validator > scout > player > unknown.
 */
jest.mock("../src/db", () => ({
  prisma: {
    admin: { findUnique: jest.fn() },
    validator: { findUnique: jest.fn() },
    scout: { findUnique: jest.fn() },
    player: { findUnique: jest.fn() },
  },
}));

const mockedPrisma = prisma as unknown as Record<
  string,
  Record<string, jest.Mock>
>;

beforeAll(() => {
  process.env.SEP10_SIGNING_SECRET =
    "SABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz1234567890AB";
  process.env.HOME_DOMAIN = "scoutchain.com";
  process.env.WEB_AUTH_DOMAIN = "app.scoutchain.com";
  process.env.JWT_SECRET = "test-jwt-secret";
  process.env.STELLAR_NETWORK = "testnet";
});

beforeEach(async () => {
  jest.clearAllMocks();
  await mockedPrisma.revokedToken.deleteMany();
});

afterAll(async () => {
  await mockedPrisma.$disconnect?.();
});

describe("GET /auth", () => {
  it("returns a challenge transaction for a valid account", async () => {
    const res = await request(app)
      .get("/auth")
      .query({
        account: "GABCDEF1234567890ABCDEF1234567890ABCDEF1234567890ABCDEF12",
      })
      .expect(200);

    expect(res.body.challenge).toBe("CHALLENGE_XDR");
  });

  it("returns 400 when account query parameter is missing", async () => {
    await request(app)
      .get("/auth")
      .expect(400)
      .expect((res: any) => {
        expect(res.body.error).toContain("account");
      });
  });
});

describe("POST /auth", () => {
  it("issues a JWT whose sub is the verified account", async () => {
    const account = "GABCDEF1234567890ABCDEF1234567890ABCDEF1234567890ABCDEF12";

    const res = await request(app)
      .post("/auth")
      .send({ transaction: "CHALLENGE_XDR", account })
      .expect(200);

    const decoded: any = jwt.verify(res.body.token, process.env.JWT_SECRET!);
    expect(decoded.sub).toBe(account);
  });

  it("issues a JWT whose role is derived from on-chain state (player)", async () => {
    mockedPrisma.player.findUnique.mockResolvedValue({ wallet: "GPLAYER123" });

    const account = "GPLAYER123";
    const res = await request(app)
      .post("/auth")
      .send({ transaction: "CHALLENGE_XDR", account })
      .expect(200);

    const decoded: any = jwt.verify(res.body.token, process.env.JWT_SECRET!);
    expect(decoded.role).toBe("player");
  });

  it("issues a JWT whose role is derived from on-chain state (scout)", async () => {
    mockedPrisma.scout.findUnique.mockResolvedValue({ wallet: "GSCOUT123" });

    const account = "GSCOUT123";
    const res = await request(app)
      .post("/auth")
      .send({ transaction: "CHALLENGE_XDR", account })
      .expect(200);

    const decoded: any = jwt.verify(res.body.token, process.env.JWT_SECRET!);
    expect(decoded.role).toBe("scout");
  });

  it("issues a JWT whose role is derived from on-chain state (validator)", async () => {
    mockedPrisma.validator.findUnique.mockResolvedValue({
      wallet: "GVALID123",
      active: true,
    });

    const account = "GVALID123";
    const res = await request(app)
      .post("/auth")
      .send({ transaction: "CHALLENGE_XDR", account })
      .expect(200);

    const decoded: any = jwt.verify(res.body.token, process.env.JWT_SECRET!);
    expect(decoded.role).toBe("validator");
  });

  it("issues a JWT whose role is derived from on-chain state (admin)", async () => {
    mockedPrisma.admin.findUnique.mockResolvedValue({ address: "GADMIN123" });

    const account = "GADMIN123";
    const res = await request(app)
      .post("/auth")
      .send({ transaction: "CHALLENGE_XDR", account })
      .expect(200);

    const decoded: any = jwt.verify(res.body.token, process.env.JWT_SECRET!);
    expect(decoded.role).toBe("admin");
  });

  it("issues a JWT whose role is unknown for an unrecognised account", async () => {
    mockedPrisma.admin.findUnique.mockResolvedValue(null);
    mockedPrisma.validator.findUnique.mockResolvedValue(null);
    mockedPrisma.scout.findUnique.mockResolvedValue(null);
    mockedPrisma.player.findUnique.mockResolvedValue(null);

    const account = "GUNKNOWN123";
    const res = await request(app)
      .post("/auth")
      .send({ transaction: "CHALLENGE_XDR", account })
      .expect(200);

    const decoded: any = jwt.verify(res.body.token, process.env.JWT_SECRET!);
    expect(decoded.role).toBe("unknown");
  });

  it("returns 400 when transaction or account is missing", async () => {
    await request(app)
      .post("/auth")
      .send({ transaction: "CHALLENGE_XDR" })
      .expect(400)
      .expect((res: any) => {
        expect(res.body.error).toContain("required");
      });

    await request(app)
      .post("/auth")
      .send({
        account: "GABCDEF1234567890ABCDEF1234567890ABCDEF1234567890ABCDEF12",
      })
      .expect(400)
      .expect((res: any) => {
        expect(res.body.error).toContain("required");
      });
  });

  it("returns 401 for an invalid signature", async () => {
    const { WebAuth } = jest.requireMock("@stellar/stellar-sdk");
    WebAuth.readChallengeTx.mockImplementation(() => {
      throw new Error("Invalid signature");
    });

    await request(app)
      .post("/auth")
      .send({
        transaction: "CHALLENGE_XDR",
        account: "GABCDEF1234567890ABCDEF1234567890ABCDEF1234567890ABCDEF12",
      })
      .expect(401)
      .expect((res: any) => {
        expect(res.body.error).toContain("Invalid signature");
      });
  });

  it("returns 401 for an expired challenge", async () => {
    const { WebAuth } = jest.requireMock("@stellar/stellar-sdk");
    WebAuth.readChallengeTx.mockImplementation(() => {
      throw new Error("Challenge expired");
    });

    await request(app)
      .post("/auth")
      .send({
        transaction: "CHALLENGE_XDR",
        account: "GABCDEF1234567890ABCDEF1234567890ABCDEF1234567890ABCDEF12",
      })
      .expect(401)
      .expect((res: any) => {
        expect(res.body.error).toContain("expired");
      });
  });
import { prisma } from "../src/db";
import { config } from "../src/config";
import { deriveRole } from "../src/services/sep10";

const db = prisma as unknown as Record<string, { findUnique: jest.Mock }>;

beforeEach(() => {
  jest.resetAllMocks();
  for (const table of ["admin", "validator", "scout", "player"]) {
    db[table].findUnique.mockResolvedValue(null);
  }
});

describe("deriveRole", () => {
  it("returns player for a registered player", async () => {
    db.player.findUnique.mockResolvedValue({ wallet: "GPLAYER123" });
    expect(await deriveRole("GPLAYER123")).toBe("player");
  });

  it("returns scout for a registered scout", async () => {
    db.scout.findUnique.mockResolvedValue({ wallet: "GSCOUT123" });
    expect(await deriveRole("GSCOUT123")).toBe("scout");
  });

  it("returns validator for an active validator", async () => {
    db.validator.findUnique.mockResolvedValue({ wallet: "GVALID123", active: true });
    expect(await deriveRole("GVALID123")).toBe("validator");
  });

  it("falls through to unknown for an inactive validator", async () => {
    db.validator.findUnique.mockResolvedValue({ wallet: "GVALID123", active: false });
    expect(await deriveRole("GVALID123")).toBe("unknown");
  });

  it("returns admin for a registered admin", async () => {
    mockedPrisma.admin.findUnique.mockResolvedValue({ address: "GADMIN123" });

    const role = await deriveRole("GADMIN123");
    expect(role).toBe("admin");
  });

  it("returns admin for the ADMIN_ADDRESS env var match", async () => {
    const originalAdmin = process.env.ADMIN_ADDRESS;
    process.env.ADMIN_ADDRESS =
      "GENVADMIN1234567890ABCDEF1234567890ABCDEF12345678";

    const role = await deriveRole(
      "GENVADMIN1234567890ABCDEF1234567890ABCDEF12345678",
    );
    expect(role).toBe("admin");

    if (originalAdmin !== undefined) {
      process.env.ADMIN_ADDRESS = originalAdmin;
    } else {
      delete process.env.ADMIN_ADDRESS;
    db.admin.findUnique.mockResolvedValue({ address: "GADMIN123" });
    expect(await deriveRole("GADMIN123")).toBe("admin");
  });

  it("returns admin for the configured ADMIN_ADDRESS", async () => {
    const original = config.adminAddress;
    config.adminAddress = "GENVADMIN";
    try {
      expect(await deriveRole("GENVADMIN")).toBe("admin");
      expect(db.admin.findUnique).not.toHaveBeenCalled();
    } finally {
      config.adminAddress = original;
    }
  });

  it("returns unknown for an unrecognised account", async () => {
    expect(await deriveRole("GUNKNOWN123")).toBe("unknown");
  });

  it("prefers admin over other roles", async () => {
    db.admin.findUnique.mockResolvedValue({ address: "GADMIN123" });
    db.validator.findUnique.mockResolvedValue({ wallet: "GADMIN123", active: true });
    expect(await deriveRole("GADMIN123")).toBe("admin");
  });

  it("prefers validator over scout and player", async () => {
    db.validator.findUnique.mockResolvedValue({ wallet: "GVALID123", active: true });
    db.scout.findUnique.mockResolvedValue({ wallet: "GVALID123" });
    db.player.findUnique.mockResolvedValue({ wallet: "GVALID123" });
    expect(await deriveRole("GVALID123")).toBe("validator");
  });

  it("prefers scout over player", async () => {
    db.scout.findUnique.mockResolvedValue({ wallet: "GSCOUT123" });
    db.player.findUnique.mockResolvedValue({ wallet: "GSCOUT123" });
    expect(await deriveRole("GSCOUT123")).toBe("scout");
  });
});
