#!/usr/bin/env node
"use strict";
// Backend load test. See docs/PERFORMANCE.md.
//
//   npm run load                       # build + start the isolated stack, seed, run all, tear down
//   npm run load -- --scenarios players,me --duration 10
//   npm run load -- --no-stack         # reuse a stack already started with docker-compose.load.yml
//   npm run load -- --keep             # leave the stack running afterwards
//   npm run load -- --write-baseline   # also overwrite scripts/load/baseline.json
//
// Environment:
//   LOAD_BASE_URL      backend URL     (default http://127.0.0.1:3100)
//   LOAD_DATABASE_URL  seed database   (default postgresql://scoutchain:scoutchain@127.0.0.1:55432/scoutchain_load)
//   LOAD_DURATION      seconds per scenario (default 30)
//   LOAD_CONNECTIONS   concurrent connections (default 10)
//   LOAD_WARMUP        warm-up seconds per scenario, not recorded (default 5)
//
// Results are written to scripts/load/results/latest.json (and a timestamped
// copy); compare against the baseline with `npm run load:compare`.

const { execFileSync } = require("child_process");
const { generateKeyPairSync } = require("crypto");
const fs = require("fs");
const os = require("os");
const path = require("path");
const autocannon = require("autocannon");
const { Keypair } = require("@stellar/stellar-sdk");
const { assertLocalTarget, summarise, DATASET } = require("./lib");
const { seed } = require("./seed");
const { scenarios } = require("./scenarios");

const HERE = __dirname;
const REPO = path.resolve(HERE, "../..");
const COMPOSE = ["compose", "-f", path.join(HERE, "docker-compose.load.yml")];

function parseArgs(argv) {
  const args = {
    stack: true,
    keep: false,
    writeBaseline: false,
    scenarios: null,
  };
  for (let i = 0; i < argv.length; i++) {
    const a = argv[i];
    if (a === "--no-stack") args.stack = false;
    else if (a === "--keep") args.keep = true;
    else if (a === "--write-baseline") args.writeBaseline = true;
    else if (a === "--scenarios") args.scenarios = argv[++i].split(",");
    else if (a === "--duration") args.duration = Number(argv[++i]);
    else if (a === "--connections") args.connections = Number(argv[++i]);
    else if (a === "--help" || a === "-h") {
      console.log(
        fs.readFileSync(__filename, "utf8").split("\n").slice(1, 20).join("\n"),
      );
      process.exit(0);
    } else throw new Error(`Unknown argument: ${a}`);
  }
  return args;
}

function sh(cmd, args, opts = {}) {
  return execFileSync(cmd, args, {
    cwd: REPO,
    encoding: "utf8",
    ...opts,
  }).trim();
}

function tryRun(cmd, args) {
  try {
    return sh(cmd, args, { stdio: ["ignore", "pipe", "ignore"] });
  } catch {
    return null;
  }
}

function stackEnv() {
  const pem = generateKeyPairSync("ed25519")
    .privateKey.export({ type: "pkcs8", format: "pem" })
    .toString();
  return {
    ...process.env,
    // Fresh, throwaway keys for every run; never real secrets.
    LOAD_JWT_SIGNING_KEYS: `load-${Date.now()},${pem.replace(/\n/g, "\\n")}`,
    LOAD_SEP10_SIGNING_SECRET: Keypair.random().secret(),
  };
}

function hardware() {
  const cpus = os.cpus();
  const dockerInfo = tryRun("docker", [
    "info",
    "--format",
    "{{.NCPU}} CPUs, {{.MemTotal}} bytes, {{.ServerVersion}}",
  ]);
  return {
    cpuModel: cpus[0]?.model ?? "unknown",
    logicalCpus: cpus.length,
    memoryGiB: Math.round((os.totalmem() / 2 ** 30) * 10) / 10,
    os: `${os.type()} ${os.release()} ${os.arch()}`,
    node: process.version,
    docker: dockerInfo,
    note: "Load generator, backend and Postgres share this host.",
  };
}

async function runScenario(
  name,
  def,
  { baseUrl, connections, duration, warmup },
) {
  const state = await def.prepare({ baseUrl, connections });

  if (warmup > 0) {
    await autocannon({
      url: baseUrl,
      connections,
      duration: warmup,
      requests: def.requests(state),
    });
  }

  const overall = [];
  const perLeg = def.legs.map(() => []);
  const status = {};
  let reqErrors = 0;

  const instance = autocannon({
    url: baseUrl,
    connections,
    duration,
    requests: def.requests(state),
  });
  instance.on("response", (client, statusCode, _bytes, responseTime) => {
    overall.push(responseTime);
    // The iterator has not advanced yet, so this is the answered request.
    const leg = client.requestIterator.currentRequestIndex;
    if (perLeg[leg]) perLeg[leg].push(responseTime);
    status[statusCode] = (status[statusCode] ?? 0) + 1;
  });
  instance.on("reqError", () => {
    reqErrors++;
  });
  const result = await instance;

  const responses = overall.length;
  const non2xx = Object.entries(status)
    .filter(([code]) => !code.startsWith("2"))
    .reduce((n, [, c]) => n + c, 0);
  const failed = non2xx + reqErrors;
  const out = {
    title: def.title,
    connections,
    durationS: result.duration,
    requests: responses,
    throughputRps: Math.round((responses / result.duration) * 10) / 10,
    errorRate:
      responses + reqErrors === 0
        ? 1
        : Math.round((failed / (responses + reqErrors)) * 1e4) / 1e4,
    statusCodes: status,
    connectionErrors: reqErrors,
    timeouts: result.timeouts,
    latencyMs: summarise(overall),
  };
  if (def.legs.length > 1) {
    out.legs = Object.fromEntries(
      def.legs.map((label, i) => [label, summarise(perLeg[i])]),
    );
    // One "operation" = one pass over every leg (e.g. one completed login).
    out.operationsPerSec =
      Math.round((perLeg[perLeg.length - 1].length / result.duration) * 10) /
      10;
  }
  return out;
}

function table(results) {
  const rows = [
    "| Scenario | Req/s | p50 ms | p95 ms | p99 ms | Errors |",
    "|---|---:|---:|---:|---:|---:|",
  ];
  for (const [name, r] of Object.entries(results.scenarios)) {
    const l = r.latencyMs;
    rows.push(
      `| ${name} — ${r.title} | ${r.throughputRps} | ${l.p50} | ${l.p95} | ${l.p99} | ${(r.errorRate * 100).toFixed(2)}% |`,
    );
    for (const [leg, s] of Object.entries(r.legs ?? {})) {
      rows.push(
        `| &nbsp;&nbsp;↳ ${leg} | | ${s.p50} | ${s.p95} | ${s.p99} | |`,
      );
    }
  }
  return rows.join("\n");
}

async function main() {
  const args = parseArgs(process.argv.slice(2));
  const baseUrl = process.env.LOAD_BASE_URL || "http://127.0.0.1:3100";
  const databaseUrl =
    process.env.LOAD_DATABASE_URL ||
    "postgresql://scoutchain:scoutchain@127.0.0.1:55432/scoutchain_load";
  const settings = {
    connections: args.connections ?? Number(process.env.LOAD_CONNECTIONS || 10),
    duration: args.duration ?? Number(process.env.LOAD_DURATION || 30),
    warmup: Number(process.env.LOAD_WARMUP ?? 5),
  };
  assertLocalTarget(baseUrl, "Backend");
  assertLocalTarget(databaseUrl, "Database");

  const names = args.scenarios ?? Object.keys(scenarios);
  for (const n of names)
    if (!scenarios[n])
      throw new Error(
        `Unknown scenario '${n}' (have: ${Object.keys(scenarios).join(", ")})`,
      );

  let startedStack = false;
  const env = stackEnv();
  try {
    if (args.stack) {
      console.log(
        "==> Building and starting the load-test stack (docker compose)...",
      );
      sh("docker", [...COMPOSE, "up", "-d", "--build", "--wait"], {
        env,
        stdio: "inherit",
      });
      startedStack = true;
    }

    console.log(
      `==> Seeding ${DATASET.players} players and ${DATASET.scouts} Pro scouts...`,
    );
    await seed(databaseUrl);

    const results = {
      recordedAt: new Date().toISOString(),
      commit: tryRun("git", ["rev-parse", "--short", "HEAD"]),
      hardware: hardware(),
      settings: { ...settings, dataset: DATASET, baseUrl },
      scenarios: {},
    };

    for (const name of names) {
      console.log(
        `==> ${name}: ${scenarios[name].title} (${settings.connections} conns, ${settings.duration}s)`,
      );
      const r = await runScenario(name, scenarios[name], {
        baseUrl,
        ...settings,
      });
      results.scenarios[name] = r;
      console.log(
        `    ${r.throughputRps} req/s  p50 ${r.latencyMs.p50} ms  p95 ${r.latencyMs.p95} ms  ` +
          `p99 ${r.latencyMs.p99} ms  errors ${(r.errorRate * 100).toFixed(2)}%`,
      );
    }

    const dir = path.join(HERE, "results");
    fs.mkdirSync(dir, { recursive: true });
    const json = JSON.stringify(results, null, 2) + "\n";
    fs.writeFileSync(path.join(dir, "latest.json"), json);
    fs.writeFileSync(
      path.join(dir, `${results.recordedAt.replace(/[:.]/g, "-")}.json`),
      json,
    );
    if (args.writeBaseline) {
      fs.writeFileSync(path.join(HERE, "baseline.json"), json);
      console.log("==> Wrote scripts/load/baseline.json");
    }
    console.log("\n" + table(results) + "\n");
    console.log("Results: scripts/load/results/latest.json");
  } finally {
    if (startedStack && !args.keep) {
      console.log("==> Tearing down the load-test stack...");
      sh("docker", [...COMPOSE, "down", "-v"], { env, stdio: "inherit" });
    }
  }
}

module.exports = { table };

if (require.main === module) {
  main().catch((err) => {
    console.error(err.stack || err.message);
    process.exit(1);
  });
}
