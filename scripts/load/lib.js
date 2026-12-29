"use strict";
// Shared helpers for the backend load test (scripts/load/).

const { createHash } = require("crypto");
const { Keypair, Transaction } = require("@stellar/stellar-sdk");

const NETWORK_PASSPHRASE = "Standalone Network ; February 2017";

/** Seeded dataset shape. Changing these changes the baseline. */
const DATASET = {
  players: 10_000,
  scouts: 10, // all on an active Pro subscription
};

/** Codes accepted by src/services/players.ts. */
const REGIONS = [
  "NG",
  "GH",
  "KE",
  "ZA",
  "CI",
  "SN",
  "CM",
  "MA",
  "TN",
  "EG",
  "BR",
  "AR",
  "UY",
  "CO",
  "MX",
  "US",
  "DE",
  "FR",
  "ES",
  "IT",
  "GB",
  "PT",
  "NL",
  "BE",
  "JP",
  "KR",
  "AU",
];
const POSITIONS = [
  "GK",
  "CB",
  "LB",
  "RB",
  "CDM",
  "CM",
  "CAM",
  "LW",
  "RW",
  "ST",
  "CF",
];

/**
 * Deterministic keypair for a seeded wallet, so the seeder and the load
 * generator agree on wallets without passing secrets around.
 */
function seededKeypair(kind, index) {
  const seed = createHash("sha256")
    .update(`scoutchain-load:${kind}:${index}`)
    .digest();
  return Keypair.fromRawEd25519Seed(seed);
}

/**
 * Refuse to target anything but this machine unless explicitly allowed: the
 * load test must never run against shared (testnet) infrastructure.
 */
function assertLocalTarget(urlString, what) {
  const { hostname } = new URL(urlString);
  const local = ["localhost", "127.0.0.1", "::1", "[::1]"].includes(hostname);
  if (!local && process.env.LOAD_ALLOW_NONLOCAL !== "1") {
    throw new Error(
      `${what} host '${hostname}' is not local. The load test must not run ` +
        "against shared infrastructure; set LOAD_ALLOW_NONLOCAL=1 only for a " +
        "dedicated, disposable environment you own.",
    );
  }
}

/** Sign a SEP-10 challenge XDR with `keypair`; returns the signed XDR. */
function signChallenge(challengeXdr, keypair) {
  const tx = new Transaction(challengeXdr, NETWORK_PASSPHRASE);
  tx.sign(keypair);
  return tx.toEnvelope().toXDR("base64");
}

/** One full SEP-10 login over fetch; returns { token, refreshToken }. */
async function login(baseUrl, keypair) {
  const account = keypair.publicKey();
  const c = await fetch(`${baseUrl}/auth?account=${account}`);
  if (!c.ok) throw new Error(`GET /auth ${c.status}: ${await c.text()}`);
  const { challenge } = await c.json();
  const r = await fetch(`${baseUrl}/auth`, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({
      transaction: signChallenge(challenge, keypair),
      account,
    }),
  });
  if (!r.ok) throw new Error(`POST /auth ${r.status}: ${await r.text()}`);
  return r.json();
}

/** Percentile (nearest-rank) of an ascending-sorted array. */
function percentile(sorted, p) {
  if (sorted.length === 0) return null;
  const rank = Math.ceil((p / 100) * sorted.length);
  return sorted[Math.min(sorted.length, Math.max(1, rank)) - 1];
}

function summarise(latencies) {
  const sorted = Float64Array.from(latencies).sort();
  const round = (v) => (v === null ? null : Math.round(v * 100) / 100);
  return {
    count: sorted.length,
    p50: round(percentile(sorted, 50)),
    p95: round(percentile(sorted, 95)),
    p99: round(percentile(sorted, 99)),
    max: round(sorted.length ? sorted[sorted.length - 1] : null),
  };
}

module.exports = {
  NETWORK_PASSPHRASE,
  DATASET,
  REGIONS,
  POSITIONS,
  seededKeypair,
  assertLocalTarget,
  signChallenge,
  login,
  summarise,
};
