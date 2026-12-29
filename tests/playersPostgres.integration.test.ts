// Integration test: player discovery keyset pagination against a real
// Postgres database. Runs when DATABASE_URL is set (the CI backend job
// provides a Postgres service with the migrations applied); skipped otherwise.
//
// tests/players.test.ts covers listPlayers() against mocks, so the SQL that
// Prisma generates for the keyset condition
//   level < c.level OR (level = c.level AND player_id > c.id)
// with ORDER BY level DESC, player_id ASC, combined with the tier and filter
// predicates, only runs here. Every combination is paged through and compared
// with an independent hand-written reference query.
import { Prisma, PrismaClient } from "@prisma/client";

// Give listPlayers() a client that reports the SQL it runs, so the EXPLAIN
// test can plan the exact first-page query Prisma generates.
const capturedQueries: { query: string; params: string }[] = [];
jest.mock("../src/db", () => {
  const { PrismaClient: Client } = jest.requireActual("@prisma/client");
  const client = new Client({ log: [{ emit: "event", level: "query" }] });
  client.$on("query", (e: { query: string; params: string }) => {
    capturedQueries.push({ query: e.query, params: e.params });
  });
  return { prisma: client };
});

import { prisma as servicePrisma } from "../src/db";
import { listPlayers, SubscriptionTier } from "../src/services/players";

const enabled = !!process.env.DATABASE_URL;
const describeDb = enabled ? describe : describe.skip;

// Seeded rows live in their own player_id range and use a wallet prefix no
// real Stellar address has, so cleanup never touches anything else.
const ID_BASE = 9_100_000_000n;
const ID_END = ID_BASE + 1_000_000n;
const WALLET_PREFIX = "GPAGETEST";
const SEED_COUNT = 500;
const LIMITS = [1, 7, 50];
const REGIONS = ["NG", "GH", "BR", "DE"];
const POSITIONS = ["GK", "CB", "CM", "ST"];

const VISIBLE_LEVELS: Record<SubscriptionTier, number[]> = {
  [SubscriptionTier.None]: [0],
  [SubscriptionTier.Basic]: [0, 1],
  [SubscriptionTier.Pro]: [0, 1, 2],
  [SubscriptionTier.Elite]: [0, 1, 2, 3],
};

type Filters = { region?: string; position?: string; minLevel?: number };
const FILTERS: [string, Filters][] = [
  ["no filter", {}],
  ["region", { region: "NG" }],
  ["position", { position: "ST" }],
  ["minLevel", { minLevel: 2 }],
];

const wallet = (tag: string) =>
  (WALLET_PREFIX + tag).padEnd(56, "X").slice(0, 56);
const scoutWallet = (tier: SubscriptionTier) =>
  wallet(`SCOUT${tier.toUpperCase()}`);

// Deterministic PRNG (mulberry32) so a failing seed can be reproduced.
function rng(seed: number): () => number {
  let a = seed >>> 0;
  return () => {
    a = (a + 0x6d2b79f5) >>> 0;
    let t = a;
    t = Math.imul(t ^ (t >>> 15), t | 1);
    t ^= t + Math.imul(t ^ (t >>> 7), t | 61);
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  };
}

describeDb("player discovery pagination against Postgres", () => {
  const prisma = new PrismaClient();
  let nextExtraId = ID_BASE + 100_000n;

  function playerRow(
    id: bigint,
    level: number,
    opts: Partial<Filters> & { deactivated?: boolean } = {},
  ) {
    return {
      playerId: id,
      wallet: wallet(`P${id - ID_BASE}`),
      age: 18,
      position: opts.position ?? "CM",
      region: opts.region ?? "GH",
      nationality: "NG",
      level,
      deactivated: opts.deactivated ?? false,
      registeredAt: 1_700_000_000n,
      updatedAt: 1_700_000_000n,
    };
  }

  async function cleanup() {
    await prisma.player.deleteMany({
      where: { playerId: { gte: ID_BASE, lt: ID_END } },
    });
    await prisma.scoutSubscription.deleteMany({
      where: { scout: { startsWith: WALLET_PREFIX } },
    });
  }

  beforeAll(async () => {
    await cleanup();

    const random = rng(0x5c0017);
    // Ids are shuffled so player_id order is independent of insertion order
    // and level, and leave gaps so later inserts can land between them.
    const ids = Array.from(
      { length: SEED_COUNT },
      (_, i) => ID_BASE + BigInt(i * 10 + 10),
    );
    for (let i = ids.length - 1; i > 0; i--) {
      const j = Math.floor(random() * (i + 1));
      [ids[i], ids[j]] = [ids[j], ids[i]];
    }
    await prisma.player.createMany({
      data: ids.map((id) =>
        playerRow(id, Math.floor(random() * 4), {
          region: REGIONS[Math.floor(random() * REGIONS.length)],
          position: POSITIONS[Math.floor(random() * POSITIONS.length)],
          deactivated: random() < 0.1,
        }),
      ),
    });

    const farFuture = BigInt(Math.floor(Date.now() / 1000) + 365 * 24 * 3600);
    await prisma.scoutSubscription.createMany({
      data: [
        SubscriptionTier.Basic,
        SubscriptionTier.Pro,
        SubscriptionTier.Elite,
      ].map((tier) => ({
        scout: scoutWallet(tier),
        tier,
        subscribedAt: 1_700_000_000n,
        expiresAt: farFuture,
      })),
    });
    await prisma.$executeRawUnsafe("ANALYZE players");
  }, 60_000);

  afterAll(async () => {
    await cleanup();
    await prisma.$disconnect();
    await servicePrisma.$disconnect();
  });

  // Independent of listPlayers(): plain SQL over the whole table.
  async function reference(
    tier: SubscriptionTier,
    f: Filters,
  ): Promise<string[]> {
    const conds = [
      Prisma.sql`deactivated = false`,
      Prisma.sql`level IN (${Prisma.join(VISIBLE_LEVELS[tier])})`,
    ];
    if (f.region) conds.push(Prisma.sql`region = ${f.region}`);
    if (f.position) conds.push(Prisma.sql`position = ${f.position}`);
    if (f.minLevel !== undefined)
      conds.push(Prisma.sql`level >= ${f.minLevel}`);
    const rows = await prisma.$queryRaw<{ player_id: bigint }[]>`
      SELECT player_id FROM players
      WHERE ${Prisma.join(conds, " AND ")}
      ORDER BY level DESC, player_id ASC`;
    return rows.map((r) => r.player_id.toString());
  }

  // Pages through listPlayers() and checks per-page invariants.
  // `between` runs after each page with the cursor about to be used.
  async function pageThrough(
    tier: SubscriptionTier,
    f: Filters,
    limit: number,
    between?: (cursor: string, seen: string[]) => Promise<void>,
  ): Promise<{ ids: string[]; levels: number[] }> {
    const ids: string[] = [];
    const levels: number[] = [];
    let cursor: string | null = null;
    for (let pages = 0; ; pages++) {
      if (pages > SEED_COUNT + 50)
        throw new Error("pagination did not terminate");
      const page = await listPlayers(scoutWallet(tier), f, cursor, limit);
      expect(page.players.length).toBeLessThanOrEqual(limit);
      expect(page.hasMore).toBe(page.cursor !== null);
      if (page.hasMore) expect(page.players).toHaveLength(limit);
      for (const p of page.players) {
        ids.push(p.playerId.toString());
        levels.push(p.level);
      }
      if (!page.cursor) return { ids, levels };
      cursor = page.cursor;
      if (between) await between(cursor, ids);
    }
  }

  describe.each(Object.values(SubscriptionTier))("tier %s", (tier) => {
    it.each(
      FILTERS.flatMap(([name, f]) =>
        LIMITS.map((limit) => ({ name, f, limit })),
      ),
    )(
      "$name, limit $limit: pages concatenate to the reference query",
      async ({ f, limit }) => {
        const expected = await reference(tier, f);
        // Only combinations whose filter excludes every visible level
        // (minLevel 2 for None/Basic) may legitimately be empty.
        const reachable = VISIBLE_LEVELS[tier].some(
          (l) => l >= (f.minLevel ?? 0),
        );
        expect(expected.length > 0).toBe(reachable);

        const { ids, levels } = await pageThrough(tier, f, limit);

        expect(new Set(ids).size).toBe(ids.length); // no duplicates
        expect(ids).toEqual(expected); // no gaps, same order, deactivated excluded
        expect(levels.every((l) => VISIBLE_LEVELS[tier].includes(l))).toBe(
          true,
        );
      },
      120_000,
    );
  });

  it("does not repeat players when rows are inserted between page fetches", async () => {
    const tier = SubscriptionTier.Elite;
    const inserted: { before: string[]; after: string[] } = {
      before: [],
      after: [],
    };
    const insert = async (level: number, idOffset?: bigint) => {
      const id = idOffset ?? nextExtraId++;
      await prisma.player.create({ data: playerRow(id, level) });
      return id.toString();
    };

    let mutated = false;
    const { ids } = await pageThrough(tier, {}, 7, async (cursor, seen) => {
      const [lvlStr, idStr] = cursor.split(":");
      const level = Number(lvlStr);
      const cursorId = BigInt(idStr);
      // Mutate once the cursor sits mid-way through level 2, so rows can land
      // both behind it (already-paged region) and ahead of it.
      if (mutated || level !== 2) return;
      mutated = true;

      // Behind the cursor: must never be returned in this walk.
      inserted.before.push(await insert(3)); // level above the cursor
      inserted.before.push(await insert(2, cursorId - 1n)); // same level, lower id
      // Ahead of the cursor: must be returned exactly once.
      inserted.after.push(await insert(1)); // level below the cursor
      inserted.after.push(await insert(2, cursorId + 1n)); // same level, higher id
      inserted.after.push(await insert(0));

      expect(seen).not.toEqual(expect.arrayContaining(inserted.after));
    });

    expect(mutated).toBe(true);
    expect(new Set(ids).size).toBe(ids.length);
    for (const id of inserted.before) expect(ids).not.toContain(id);
    for (const id of inserted.after)
      expect(ids.filter((x) => x === id)).toHaveLength(1);

    // Everything except the rows inserted behind the cursor, in order.
    const expected = (await reference(tier, {})).filter(
      (id) => !inserted.before.includes(id),
    );
    expect(ids).toEqual(expected);

    await prisma.player.deleteMany({
      where: {
        playerId: { in: [...inserted.before, ...inserted.after].map(BigInt) },
      },
    });
  }, 60_000);

  it("plans the unfiltered first page with idx_players_level_player_id", async () => {
    capturedQueries.length = 0;
    await listPlayers(scoutWallet(SubscriptionTier.Elite), {}, null, 50);
    const captured = capturedQueries.find((q) =>
      /FROM "public"\."players"/.test(q.query),
    );
    expect(captured).toBeDefined();
    const sql = captured!.query;
    const params = JSON.parse(captured!.params) as unknown[];

    const explain = async (tx: Prisma.TransactionClient) => {
      const rows = await tx.$queryRawUnsafe<{ "QUERY PLAN": string }[]>(
        `EXPLAIN ${sql}`,
        ...params,
      );
      return rows.map((r) => r["QUERY PLAN"]).join("\n");
    };

    // The natural plan depends on table size and statistics, so it is only
    // logged; with ~500 rows a sequential scan can legitimately win.
    const natural = await prisma.$transaction((tx) => explain(tx));
    // With sequential and bitmap scans priced out, the planner must still be
    // able to return rows in (level DESC, player_id ASC) order straight from
    // the composite index with no Sort node: this fails if migration 017's
    // index is missing or no longer matches the query's ORDER BY.
    const forced = await prisma.$transaction(async (tx) => {
      await tx.$executeRawUnsafe("SET LOCAL enable_seqscan = off");
      await tx.$executeRawUnsafe("SET LOCAL enable_bitmapscan = off");
      return explain(tx);
    });
    // eslint-disable-next-line no-console
    console.log(
      `first-page query:\n${sql}\nparams: ${captured!.params}\n\nplan:\n${natural}\n\nplan without seq/bitmap scans:\n${forced}`,
    );

    expect(forced).toMatch(
      /Index Scan( Backward)? using idx_players_level_player_id on players/,
    );
    expect(forced).not.toMatch(/\bSort\b/);
    expect(forced).not.toMatch(/Seq Scan/);
  });
});
