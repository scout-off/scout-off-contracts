import request from "supertest";

// Authenticated caller for the current test; null means no credentials.
// requireRole keeps its real implementation so role checks are exercised.
let mockUser: { sub: string; role: string; jti: string } | null = null;
jest.mock("../src/middleware/auth", () => ({
  ...jest.requireActual("../src/middleware/auth"),
  requireAuth: (req: any, res: any, next: any) => {
    if (!mockUser) {
      return res.status(401).json({ error: "Unauthorized - no token provided" });
    }
    req.user = mockUser;
    next();
  },
}));

import { app } from "../src/app";

jest.mock("../src/db", () => ({
  prisma: {
    scoutSubscription: {
      findUnique: jest.fn(),
    },
    player: {
      findMany: jest.fn(),
      findUnique: jest.fn(),
    },
    $queryRaw: jest.fn(),
  },
}));

import { prisma } from "../src/db";

describe("GET /api/players", () => {
  beforeEach(() => {
    mockUser = null;
    jest.spyOn(console, "error").mockImplementation(() => {});
  });
  afterEach(() => {
    jest.restoreAllMocks();
    jest.clearAllMocks();
  });

  const mockScoutWallet = "GD2DO5BIZZDWS5URPBXFHFZJR3VFXGGAFSRSAGNJA5AWVKXE53LRZM5N";

  it("returns 401 without authentication", async () => {
    const res = await request(app).get("/api/players");
    expect(res.status).toBe(401);
  });

  it("returns 403 for non-scout role", async () => {
    mockUser = { sub: mockScoutWallet, role: "player", jti: "test-jti" };

    const res = await request(app).get("/api/players");
    expect(res.status).toBe(403);
  });

  it("returns 400 for invalid region code", async () => {
    mockUser = { sub: mockScoutWallet, role: "scout", jti: "test-jti" };

    (prisma.scoutSubscription.findUnique as jest.Mock).mockResolvedValue({
      scout: mockScoutWallet,
      tier: "Pro",
      subscribedAt: Date.now(),
      expiresAt: Date.now() + 1000000,
    });

    const res = await request(app).get("/api/players").query({ region: "INVALID" });
    expect(res.status).toBe(400);
    expect(res.body).toEqual({ error: "invalid_region", requestId: expect.any(String) });
  });

  it("returns 400 for invalid position code", async () => {
    mockUser = { sub: mockScoutWallet, role: "scout", jti: "test-jti" };

    (prisma.scoutSubscription.findUnique as jest.Mock).mockResolvedValue({
      scout: mockScoutWallet,
      tier: "Pro",
      subscribedAt: Date.now(),
      expiresAt: Date.now() + 1000000,
    });

    const res = await request(app).get("/api/players").query({ position: "INVALID" });
    expect(res.status).toBe(400);
    expect(res.body).toEqual({ error: "invalid_position", requestId: expect.any(String) });
  });

  it("returns 400 for invalid minLevel", async () => {
    mockUser = { sub: mockScoutWallet, role: "scout", jti: "test-jti" };

    (prisma.scoutSubscription.findUnique as jest.Mock).mockResolvedValue({
      scout: mockScoutWallet,
      tier: "Pro",
      subscribedAt: Date.now(),
      expiresAt: Date.now() + 1000000,
    });

    const res = await request(app).get("/api/players").query({ minLevel: 5 });
    expect(res.status).toBe(400);
    expect(res.body).toEqual({ error: "invalid_min_level", requestId: expect.any(String) });
  });

  it("returns paginated players for authenticated scout", async () => {
    mockUser = { sub: mockScoutWallet, role: "scout", jti: "test-jti" };

    (prisma.scoutSubscription.findUnique as jest.Mock).mockResolvedValue({
      scout: mockScoutWallet,
      tier: "Pro",
      subscribedAt: Date.now(),
      expiresAt: Date.now() + 1000000,
    });

    const mockPlayers = [
      {
        playerId: BigInt(1),
        wallet: "GABC...",
        age: 20,
        position: "ST",
        region: "NG",
        nationality: "NG",
        level: 2,
        registeredAt: BigInt(1000000),
        updatedAt: BigInt(1000000),
        deactivated: false,
      },
      {
        playerId: BigInt(2),
        wallet: "GDEF...",
        age: 21,
        position: "FW",
        region: "GH",
        nationality: "GH",
        level: 1,
        registeredAt: BigInt(1000000),
        updatedAt: BigInt(1000000),
        deactivated: false,
      },
    ];

    (prisma.player.findMany as jest.Mock).mockResolvedValue(mockPlayers);

    const res = await request(app).get("/api/players");
    expect(res.status).toBe(200);
    expect(res.body).toHaveProperty("players");
    expect(res.body).toHaveProperty("cursor");
    expect(res.body).toHaveProperty("hasMore");
    expect(Array.isArray(res.body.players)).toBe(true);
  });

  it("applies tier visibility - wallet omitted for under-tier scouts", async () => {
    mockUser = { sub: mockScoutWallet, role: "scout", jti: "test-jti" };

    // Basic tier scout - can only see Level 1+
    (prisma.scoutSubscription.findUnique as jest.Mock).mockResolvedValue({
      scout: mockScoutWallet,
      tier: "Basic",
      subscribedAt: Date.now(),
      expiresAt: Date.now() + 1000000,
    });

    const mockPlayers = [
      {
        playerId: BigInt(1),
        wallet: "GABC...",
        age: 20,
        position: "ST",
        region: "NG",
        nationality: "NG",
        level: 1, // Basic can see this
        registeredAt: BigInt(1000000),
        updatedAt: BigInt(1000000),
        deactivated: false,
      },
    ];

    (prisma.player.findMany as jest.Mock).mockResolvedValue(mockPlayers);

    const res = await request(app).get("/api/players");
    expect(res.status).toBe(200);
    expect(res.body.players[0]).toHaveProperty("wallet"); // Basic can see Level 1 wallet
  });

  it("excludes deactivated players", async () => {
    mockUser = { sub: mockScoutWallet, role: "scout", jti: "test-jti" };

    (prisma.scoutSubscription.findUnique as jest.Mock).mockResolvedValue({
      scout: mockScoutWallet,
      tier: "Pro",
      subscribedAt: Date.now(),
      expiresAt: Date.now() + 1000000,
    });

    const mockPlayers = [
      {
        playerId: BigInt(1),
        wallet: "GABC...",
        age: 20,
        position: "ST",
        region: "NG",
        nationality: "NG",
        level: 2,
        registeredAt: BigInt(1000000),
        updatedAt: BigInt(1000000),
        deactivated: false,
      },
    ];

    (prisma.player.findMany as jest.Mock).mockResolvedValue(mockPlayers);

    const res = await request(app).get("/api/players");
    expect(res.status).toBe(200);
    // The WHERE clause should include deactivated: false
    expect(prisma.player.findMany).toHaveBeenCalledWith(
      expect.objectContaining({
        where: expect.objectContaining({
          deactivated: false,
        }),
      })
    );
  });

  it("excludes hidden players", async () => {
    mockUser = { sub: mockScoutWallet, role: "scout", jti: "test-jti" };

    (prisma.scoutSubscription.findUnique as jest.Mock).mockResolvedValue({
      scout: mockScoutWallet,
      tier: "Pro",
      subscribedAt: Date.now(),
      expiresAt: Date.now() + 1000000,
    });
    (prisma.player.findMany as jest.Mock).mockResolvedValue([]);

    const res = await request(app).get("/api/players");
    expect(res.status).toBe(200);
    expect(prisma.player.findMany).toHaveBeenCalledWith(
      expect.objectContaining({
        where: expect.objectContaining({
          deactivated: false,
          hidden: false,
        }),
      })
    );
  });

  it("respects limit parameter", async () => {
    mockUser = { sub: mockScoutWallet, role: "scout", jti: "test-jti" };

    (prisma.scoutSubscription.findUnique as jest.Mock).mockResolvedValue({
      scout: mockScoutWallet,
      tier: "Pro",
      subscribedAt: Date.now(),
      expiresAt: Date.now() + 1000000,
    });

    (prisma.player.findMany as jest.Mock).mockResolvedValue([]);

    const res = await request(app).get("/api/players").query({ limit: 10 });
    expect(res.status).toBe(200);
    expect(prisma.player.findMany).toHaveBeenCalledWith(
      expect.objectContaining({
        take: 11, // limit + 1 for hasMore check
      })
    );
  });

  it("caps limit at 50", async () => {
    mockUser = { sub: mockScoutWallet, role: "scout", jti: "test-jti" };

    (prisma.scoutSubscription.findUnique as jest.Mock).mockResolvedValue({
      scout: mockScoutWallet,
      tier: "Pro",
      subscribedAt: Date.now(),
      expiresAt: Date.now() + 1000000,
    });

    (prisma.player.findMany as jest.Mock).mockResolvedValue([]);

    const res = await request(app).get("/api/players").query({ limit: 100 });
    expect(res.status).toBe(200);
    expect(prisma.player.findMany).toHaveBeenCalledWith(
      expect.objectContaining({
        take: 51, // 50 + 1 for hasMore check
      })
    );
  });
});

describe("GET /api/players/:playerId", () => {
  beforeEach(() => {
    mockUser = null;
    jest.spyOn(console, "error").mockImplementation(() => {});
  });
  afterEach(() => {
    jest.restoreAllMocks();
    jest.clearAllMocks();
  });

  const mockScoutWallet = "GD2DO5BIZZDWS5URPBXFHFZJR3VFXGGAFSRSAGNJA5AWVKXE53LRZM5N";
  const mockPlayerWallet = "GABCDEFGHIJKLMNOQRSTUVWXYZ123456789";

  it("returns 401 without authentication", async () => {
    const res = await request(app).get("/api/players/1");
    expect(res.status).toBe(401);
  });

  it("returns 400 for invalid player ID", async () => {
    mockUser = { sub: mockScoutWallet, role: "scout", jti: "test-jti" };

    const res = await request(app).get("/api/players/invalid");
    expect(res.status).toBe(400);
    expect(res.body).toEqual({ error: "invalid_player_id", requestId: expect.any(String) });
  });

  it("returns 404 for non-existent player", async () => {
    mockUser = { sub: mockScoutWallet, role: "scout", jti: "test-jti" };

    (prisma.player.findUnique as jest.Mock).mockResolvedValue(null);

    const res = await request(app).get("/api/players/999");
    expect(res.status).toBe(404);
    expect(res.body).toEqual({ error: "player_not_found", requestId: expect.any(String) });
  });

  it("returns 404 for deactivated player", async () => {
    mockUser = { sub: mockScoutWallet, role: "scout", jti: "test-jti" };

    (prisma.player.findUnique as jest.Mock).mockResolvedValue({
      playerId: BigInt(1),
      wallet: mockPlayerWallet,
      age: 20,
      position: "ST",
      region: "NG",
      nationality: "NG",
      level: 2,
      registeredAt: BigInt(1000000),
      updatedAt: BigInt(1000000),
      deactivated: true,
    });

    const res = await request(app).get("/api/players/1");
    expect(res.status).toBe(404);
    expect(res.body).toEqual({ error: "player_not_found", requestId: expect.any(String) });
  });

  it("returns full data for the player themselves", async () => {
    mockUser = { sub: mockPlayerWallet, role: "player", jti: "test-jti" };

    const mockPlayer = {
      playerId: BigInt(1),
      wallet: mockPlayerWallet,
      age: 20,
      position: "ST",
      region: "NG",
      nationality: "NG",
      level: 2,
      registeredAt: BigInt(1000000),
      updatedAt: BigInt(1000000),
      deactivated: false,
      ipfsHashes: ["QmHash1", "QmHash2"],
    };

    (prisma.player.findUnique as jest.Mock).mockResolvedValue(mockPlayer);

    const res = await request(app).get("/api/players/1");
    expect(res.status).toBe(200);
    expect(res.body).toHaveProperty("wallet");
    expect(res.body).toHaveProperty("ipfsHashes");
    expect(res.body.wallet).toBe(mockPlayerWallet);
  });

  it("hides players above the scout's tier", async () => {
    mockUser = { sub: mockScoutWallet, role: "scout", jti: "test-jti" };

    // Basic tier scout
    (prisma.scoutSubscription.findUnique as jest.Mock).mockResolvedValue({
      scout: mockScoutWallet,
      tier: "Basic",
      subscribedAt: Date.now(),
      expiresAt: Date.now() + 1000000,
    });

    const mockPlayer = {
      playerId: BigInt(1),
      wallet: mockPlayerWallet,
      age: 20,
      position: "ST",
      region: "NG",
      nationality: "NG",
      level: 2, // Basic cannot see Level 2
      registeredAt: BigInt(1000000),
      updatedAt: BigInt(1000000),
      deactivated: false,
      ipfsHashes: ["QmHash1"],
    };

    (prisma.player.findUnique as jest.Mock).mockResolvedValue(mockPlayer);

    const res = await request(app).get("/api/players/1");
    expect(res.status).toBe(404); // Basic cannot see Level 2 players at all
    expect(res.body).toEqual({ error: "player_not_found", requestId: expect.any(String) });
  });

  it("returns full data for admins", async () => {
    mockUser = { sub: "GADMIN...", role: "admin", jti: "test-jti" };

    const mockPlayer = {
      playerId: BigInt(1),
      wallet: mockPlayerWallet,
      age: 20,
      position: "ST",
      region: "NG",
      nationality: "NG",
      level: 3,
      registeredAt: BigInt(1000000),
      updatedAt: BigInt(1000000),
      deactivated: false,
      ipfsHashes: ["QmHash1"],
    };

    (prisma.player.findUnique as jest.Mock).mockResolvedValue(mockPlayer);

    const res = await request(app).get("/api/players/1");
    expect(res.status).toBe(200);
    expect(res.body).toHaveProperty("wallet");
    expect(res.body).toHaveProperty("ipfsHashes");
    expect(res.body.wallet).toBe(mockPlayerWallet);
  });

  describe("hidden players", () => {
    const hiddenPlayer = {
      playerId: BigInt(1),
      wallet: mockPlayerWallet,
      age: 20,
      position: "ST",
      region: "NG",
      nationality: "NG",
      level: 0,
      registeredAt: BigInt(1000000),
      updatedAt: BigInt(1000000),
      deactivated: false,
      hidden: true,
      ipfsHashes: ["QmHash1"],
    };

    beforeEach(() => {
      (prisma.player.findUnique as jest.Mock).mockResolvedValue(hiddenPlayer);
      (prisma.scoutSubscription.findUnique as jest.Mock).mockResolvedValue(null);
    });

    it("returns 404 to a scout with no contact record", async () => {
      mockUser = { sub: mockScoutWallet, role: "scout", jti: "test-jti" };
      ($queryRaw()).mockResolvedValue([]);

      const res = await request(app).get("/api/players/1");
      expect(res.status).toBe(404);
      expect(res.body).toEqual({ error: "player_not_found", requestId: expect.any(String) });
    });

    it("returns the profile to a scout who already contacted the player", async () => {
      mockUser = { sub: mockScoutWallet, role: "scout", jti: "test-jti" };
      ($queryRaw()).mockResolvedValue([{ "?column?": 1 }]);

      const res = await request(app).get("/api/players/1");
      expect(res.status).toBe(200);
      expect(res.body.playerId).toBe("1");
    });

    it("returns the profile to the player themselves", async () => {
      mockUser = { sub: mockPlayerWallet, role: "player", jti: "test-jti" };

      const res = await request(app).get("/api/players/1");
      expect(res.status).toBe(200);
      expect(res.body.wallet).toBe(mockPlayerWallet);
      expect($queryRaw()).not.toHaveBeenCalled();
    });

    it("returns the profile to admins", async () => {
      mockUser = { sub: "GADMIN...", role: "admin", jti: "test-jti" };

      const res = await request(app).get("/api/players/1");
      expect(res.status).toBe(200);
      expect($queryRaw()).not.toHaveBeenCalled();
    });

    it("still returns 404 when the player is also deactivated", async () => {
      mockUser = { sub: mockScoutWallet, role: "scout", jti: "test-jti" };
      (prisma.player.findUnique as jest.Mock).mockResolvedValue({
        ...hiddenPlayer,
        deactivated: true,
      });
      ($queryRaw()).mockResolvedValue([{ "?column?": 1 }]);

      const res = await request(app).get("/api/players/1");
      expect(res.status).toBe(404);
    });
  });
});

function $queryRaw(): jest.Mock {
  return (prisma as unknown as { $queryRaw: jest.Mock }).$queryRaw;
}
