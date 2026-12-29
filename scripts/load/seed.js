#!/usr/bin/env node
"use strict";
// Seed the load-test database: 10k players and a pool of Pro scouts.
//
//   LOAD_DATABASE_URL=postgresql://scoutchain:scoutchain@127.0.0.1:55432/scoutchain_load \
//     node scripts/load/seed.js
//
// Wipes the auth/session tables and the seeded tables first, so it is
// idempotent. Refuses to run unless the database name contains "load" (the
// compose stack's database is scoutchain_load).

const { Client } = require("pg");
const {
  DATASET,
  REGIONS,
  POSITIONS,
  seededKeypair,
  assertLocalTarget,
} = require("./lib");

/** Small deterministic PRNG (mulberry32) so every run seeds identical data. */
function prng(seed) {
  let a = seed >>> 0;
  return () => {
    a = (a + 0x6d2b79f5) >>> 0;
    let t = a;
    t = Math.imul(t ^ (t >>> 15), t | 1);
    t ^= t + Math.imul(t ^ (t >>> 7), t | 61);
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  };
}

/** Level mix skewed towards low levels, as on a young registry. */
function pickLevel(r) {
  if (r < 0.4) return 0;
  if (r < 0.7) return 1;
  if (r < 0.9) return 2;
  return 3;
}

async function insertBatched(client, table, columns, rows, batchSize = 1000) {
  for (let i = 0; i < rows.length; i += batchSize) {
    const batch = rows.slice(i, i + batchSize);
    const params = [];
    const tuples = batch.map((row) => {
      const ph = row.map((v) => {
        params.push(v);
        return `$${params.length}`;
      });
      return `(${ph.join(",")})`;
    });
    await client.query(
      `INSERT INTO ${table} (${columns.join(",")}) VALUES ${tuples.join(",")}`,
      params,
    );
  }
}

async function seed(databaseUrl) {
  assertLocalTarget(databaseUrl, "Database");
  const dbName = new URL(databaseUrl).pathname.slice(1);
  if (!dbName.includes("load") && process.env.LOAD_ALLOW_TRUNCATE !== "1") {
    throw new Error(
      `Refusing to wipe database '${dbName}': its name does not contain "load". ` +
        "Set LOAD_ALLOW_TRUNCATE=1 to override.",
    );
  }

  const client = new Client({ connectionString: databaseUrl });
  await client.connect();
  const rand = prng(1);
  const now = Math.floor(Date.now() / 1000);

  try {
    await client.query("BEGIN");
    await client.query(
      `TRUNCATE players, scouts, scout_subscriptions, validators, admins,
                sep10_challenges, refresh_tokens, revoked_tokens,
                sessions, session_refresh_tokens
       RESTART IDENTITY CASCADE`,
    );

    const players = [];
    for (let i = 1; i <= DATASET.players; i++) {
      const region = REGIONS[Math.floor(rand() * REGIONS.length)];
      players.push([
        i,
        seededKeypair("player", i).publicKey(),
        16 + Math.floor(rand() * 15),
        POSITIONS[Math.floor(rand() * POSITIONS.length)],
        region,
        region,
        [`bafy-load-${i}-a`, `bafy-load-${i}-b`],
        pickLevel(rand()),
        rand() < 0.02, // ~2% deactivated, excluded by discovery
        now - 86_400 * 30,
        now - Math.floor(rand() * 86_400 * 30),
      ]);
    }
    await insertBatched(
      client,
      "players",
      [
        "player_id",
        "wallet",
        "age",
        "position",
        "region",
        "nationality",
        "ipfs_hashes",
        "level",
        "deactivated",
        "registered_at",
        "updated_at",
      ],
      players,
    );

    const scouts = [];
    const subs = [];
    for (let i = 1; i <= DATASET.scouts; i++) {
      const wallet = seededKeypair("scout", i).publicKey();
      scouts.push([i, wallet, "NG", true, now - 86_400]);
      subs.push([wallet, "Pro", now - 86_400, now + 365 * 86_400]);
    }
    await insertBatched(
      client,
      "scouts",
      ["scout_id", "wallet", "region", "verified", "registered_at"],
      scouts,
    );
    await insertBatched(
      client,
      "scout_subscriptions",
      ["scout", "tier", "subscribed_at", "expires_at"],
      subs,
    );

    await client.query("COMMIT");
    await client.query("ANALYZE players, scouts, scout_subscriptions");
  } catch (err) {
    await client.query("ROLLBACK").catch(() => {});
    throw err;
  } finally {
    await client.end();
  }
  return { players: DATASET.players, scouts: DATASET.scouts };
}

module.exports = { seed };

if (require.main === module) {
  const url = process.env.LOAD_DATABASE_URL;
  if (!url) {
    console.error("LOAD_DATABASE_URL is required");
    process.exit(1);
  }
  seed(url)
    .then((r) =>
      console.log(`Seeded ${r.players} players and ${r.scouts} Pro scouts.`),
    )
    .catch((err) => {
      console.error(err.message);
      process.exit(1);
    });
}
