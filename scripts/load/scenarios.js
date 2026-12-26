"use strict";
// Load-test scenarios. Each one has:
//   prepare(ctx)  — fetches whatever it needs (tokens, sessions) before the run
//   requests      — an autocannon `requests` array built from the prepared state
//   legs          — a label per entry in `requests`, for per-request latency
//
// autocannon resets the per-connection context every time a connection loops
// over its `requests` array, so state that must outlive one request (refresh
// tokens, pagination cursors) is kept in shared pools instead: a request takes
// an item in setupRequest and puts the updated item back in onResponse.

const {
  DATASET,
  REGIONS,
  POSITIONS,
  seededKeypair,
  signChallenge,
  login,
} = require("./lib");

const pick = (arr) => arr[Math.floor(Math.random() * arr.length)];

/** Logs in `count` seeded wallets of `kind`, `parallel` at a time. */
async function loginMany(baseUrl, kind, count, parallel = 8) {
  const out = [];
  let next = 1;
  async function worker() {
    while (next <= count) {
      const i = next++;
      out.push({
        account: seededKeypair(kind, i).publicKey(),
        ...(await login(baseUrl, seededKeypair(kind, i))),
      });
    }
  }
  await Promise.all(Array.from({ length: parallel }, worker));
  return out;
}

/** Round-robin over a fixed list. */
function cycler(items) {
  let i = 0;
  return () => items[i++ % items.length];
}

// Seeded player wallets used as login identities. They resolve to role
// `player`, so deriveRole runs its full admin → validator → scout → player
// lookup chain on every login and refresh.
const LOGIN_WALLETS = 2_000;

const scenarios = {
  // (a) GET /auth — challenge issuance (build + sign challenge, one INSERT).
  challenge: {
    title: "GET /auth (challenge issuance)",
    legs: ["GET /auth"],
    async prepare() {
      const accounts = [];
      for (let i = 1; i <= LOGIN_WALLETS; i++)
        accounts.push(seededKeypair("player", i).publicKey());
      return { nextAccount: cycler(accounts) };
    },
    requests: (s) => [
      {
        method: "GET",
        setupRequest(req) {
          req.path = `/auth?account=${s.nextAccount()}`;
          return req;
        },
      },
    ],
  },

  // (b) Full login: GET /auth → sign locally → POST /auth.
  login: {
    title: "Full SEP-10 login (GET /auth → sign → POST /auth)",
    legs: ["GET /auth", "POST /auth"],
    async prepare() {
      const keypairs = [];
      for (let i = 1; i <= LOGIN_WALLETS; i++)
        keypairs.push(seededKeypair("player", i));
      return { nextKeypair: cycler(keypairs) };
    },
    requests: (s) => [
      {
        method: "GET",
        setupRequest(req, ctx) {
          ctx.keypair = s.nextKeypair();
          ctx.challenge = undefined;
          req.path = `/auth?account=${ctx.keypair.publicKey()}`;
          return req;
        },
        onResponse(status, body, ctx) {
          if (status === 200) ctx.challenge = JSON.parse(body).challenge;
        },
      },
      {
        method: "POST",
        path: "/auth",
        setupRequest(req, ctx) {
          // A failed GET leaves no challenge; send an empty transaction so the
          // failure is visible as a 400 instead of stalling the connection.
          const transaction = ctx.challenge
            ? signChallenge(ctx.challenge, ctx.keypair)
            : "";
          req.headers = { ...req.headers, "content-type": "application/json" };
          req.body = JSON.stringify({
            transaction,
            account: ctx.keypair.publicKey(),
          });
          return req;
        },
      },
    ],
  },

  // (c) POST /auth/refresh — rotate a refresh token (re-derives the role).
  refresh: {
    title: "POST /auth/refresh (token rotation)",
    legs: ["POST /auth/refresh"],
    async prepare({ baseUrl, connections }) {
      // Every success hands back a new token, so the pool stays the same size;
      // twice the connection count leaves slack for the odd failure.
      const sessions = await loginMany(baseUrl, "player", connections * 2);
      return { pool: sessions.map((x) => x.refreshToken), baseUrl };
    },
    requests: (s) => [
      {
        method: "POST",
        path: "/auth/refresh",
        setupRequest(req) {
          req.headers = { ...req.headers, "content-type": "application/json" };
          req.body = JSON.stringify({
            refreshToken: s.pool.shift() ?? "pool-exhausted",
          });
          return req;
        },
        onResponse(status, body) {
          if (status === 200) s.pool.push(JSON.parse(body).refreshToken);
        },
      },
    ],
  },

  // (d) GET /api/players as a Pro scout: a mix of filters, each followed for
  //     up to five pages of keyset pagination.
  players: {
    title: "GET /api/players (Pro scout, filters + keyset pages)",
    legs: ["GET /api/players"],
    async prepare({ baseUrl, connections }) {
      const scouts = await loginMany(baseUrl, "scout", DATASET.scouts);
      const nextToken = cycler(scouts.map((x) => x.token));
      const filterMix = [
        () => ({}),
        () => ({ region: pick(REGIONS) }),
        () => ({ position: pick(POSITIONS) }),
        () => ({ region: pick(REGIONS), position: pick(POSITIONS) }),
        () => ({ minLevel: "1" }),
        () => ({ region: pick(REGIONS), minLevel: "2" }),
      ];
      const newBrowse = () => ({
        token: nextToken(),
        query: { ...pick(filterMix)(), limit: pick(["20", "20", "50"]) },
        cursor: null,
        pagesLeft: 5,
      });
      const pool = Array.from({ length: connections * 2 }, newBrowse);

      // Fail fast if the scout cannot list players (e.g. role/tier not seeded).
      const probe = await fetch(`${baseUrl}/api/players?limit=1`, {
        headers: { authorization: `Bearer ${scouts[0].token}` },
      });
      const body = await probe.json();
      if (
        probe.status !== 200 ||
        !Array.isArray(body.players) ||
        body.players.length !== 1
      ) {
        throw new Error(
          `players probe failed: ${probe.status} ${JSON.stringify(body)}`,
        );
      }
      return { pool, newBrowse };
    },
    requests: (s) => [
      {
        method: "GET",
        setupRequest(req, ctx) {
          const b = s.pool.shift() ?? s.newBrowse();
          ctx.browse = b;
          const qs = new URLSearchParams(b.query);
          if (b.cursor) qs.set("cursor", b.cursor);
          req.path = `/api/players?${qs}`;
          req.headers = { ...req.headers, authorization: `Bearer ${b.token}` };
          return req;
        },
        onResponse(status, body, ctx) {
          const b = ctx.browse;
          let cursor = null;
          if (status === 200) cursor = JSON.parse(body).cursor;
          if (cursor && b.pagesLeft > 1) {
            s.pool.push({ ...b, cursor, pagesLeft: b.pagesLeft - 1 });
          } else {
            s.pool.push(s.newBrowse());
          }
        },
      },
    ],
  },

  // (e) GET /api/tokens/me — requireAuth cost (JWT verify + revocation lookup).
  me: {
    title: "GET /api/tokens/me (requireAuth)",
    legs: ["GET /api/tokens/me"],
    async prepare({ baseUrl }) {
      const sessions = await loginMany(baseUrl, "player", 50);
      return { nextToken: cycler(sessions.map((x) => x.token)) };
    },
    requests: (s) => [
      {
        method: "GET",
        path: "/api/tokens/me",
        setupRequest(req) {
          req.headers = {
            ...req.headers,
            authorization: `Bearer ${s.nextToken()}`,
          };
          return req;
        },
      },
    ],
  },
};

module.exports = { scenarios };
