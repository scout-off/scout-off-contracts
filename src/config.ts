import { Networks, StrKey } from "@stellar/stellar-sdk";
import { loadSigningKeys, SigningKeys } from "./keys";
import type { Role } from "./roles";
import {
  DEFAULT_REFRESH_TOKEN_TTL_SECONDS,
  DEFAULT_UNKNOWN_REFRESH_TOKEN_TTL_SECONDS,
  MAX_ACCESS_TOKEN_TTL_SECONDS,
  MAX_UNKNOWN_REFRESH_TOKEN_TTL_SECONDS,
} from "./constants";

export { DEFAULT_REFRESH_TOKEN_TTL_SECONDS, MAX_ACCESS_TOKEN_TTL_SECONDS };

export const SUPPORTED_NETWORKS = ["testnet", "mainnet", "local", "custom"] as const;
export type StellarNetwork = (typeof SUPPORTED_NETWORKS)[number];

/** Networks that require an explicit NETWORK_PASSPHRASE. */
const CUSTOM_PASSPHRASE_NETWORKS: readonly StellarNetwork[] = ["local", "custom"];
export const DEFAULT_JWT_AUDIENCE = "scoutchain-api";

export interface Config {
  /** Legacy HS256 secret – retained only when JWT_ALLOW_HS256_MIGRATION=true. */
  jwtSecret: string;
  jwtIssuer: string;
  jwtAudience: string;
  /** Asymmetric signing keys (required unless migration flag is set). */
  signingKeys: SigningKeys | null;
  /**
   * When true, the server falls back to HS256 so existing deployments can
   * migrate. Set JWT_ALLOW_HS256_MIGRATION=true only during the transition.
   */
  allowHs256Migration: boolean;
  sep10SigningSecret: string;
  homeDomain: string;
  webAuthDomain: string;
  /**
   * SEP-10 endpoint advertised as WEB_AUTH_ENDPOINT in stellar.toml.
   * WEB_AUTH_ENDPOINT env, or `https://<WEB_AUTH_DOMAIN>/auth` by default.
   */
  webAuthEndpoint: string;
  /** Optional SEP-1 [DOCUMENTATION] fields (ORG_* env vars), keyed by TOML name. */
  stellarTomlDocumentation: Partial<Record<StellarTomlDocumentationField, string>>;
  stellarNetwork: StellarNetwork;
  networkPassphrase: string;
  adminAddress?: string;
  accessTokenTtlSeconds: number;
  refreshTokenTtlSeconds: number;
  /**
   * Refresh-token lifetime (in seconds) for wallets whose role is `unknown`,
   * i.e. wallets that have not registered as admin/validator/scout/player.
   * Kept short so unregistered wallets can only hold a session long enough to
   * complete onboarding.
   */
  unknownRefreshTokenTtlSeconds: number;
  /** SEP-10 challenge lifetime in seconds (time bounds and DB expiry). */
  sep10ChallengeTtlSeconds: number;
  trustProxy: boolean;
  /** Shared rate-limit store backend: "postgres" or "memory". */
  rateLimitStore: "postgres" | "memory";
  getAuthIpLimit: number;
  getAuthAccountLimit: number;
  postAuthIpLimit: number;
  postAuthRefreshIpLimit: number;
  adminIpLimit: number;
  maxUnconsumedChallengesPerAccount: number;
  cleanupIntervalSeconds: number;
  /** Timeout (ms) for the database check in GET /readyz. */
  readinessTimeoutMs: number;
  cleanupEnabled: boolean;
  /**
   * Base64-encoded 32-byte AES-256-GCM master key for the evidence key-release
   * API. `null` when EVIDENCE_MASTER_KEY is unset, which disables the route.
   */
  evidenceMasterKey: Buffer | null;
  /**
   * Shared secret guarding `/metrics`. `undefined` when METRICS_TOKEN is unset,
   * in which case `/metrics` is disabled (404).
   */
  metricsToken?: string;
  /** True when a non-empty METRICS_TOKEN was configured. */
  metricsTokenConfigured: boolean;
  /**
   * When true, `/metrics` also accepts the token via `?token=`. Off by default
   * because query strings end up in access logs.
   */
  metricsAllowQueryToken: boolean;
}

/** SEP-1 [DOCUMENTATION] fields read from the env var of the same name. */
export const STELLAR_TOML_DOCUMENTATION_FIELDS = [
  "ORG_NAME",
  "ORG_URL",
  "ORG_LOGO",
  "ORG_DESCRIPTION",
  "ORG_OFFICIAL_EMAIL",
  "ORG_SUPPORT_EMAIL",
] as const;
export type StellarTomlDocumentationField = (typeof STELLAR_TOML_DOCUMENTATION_FIELDS)[number];

/** Documentation fields that SEP-1 requires to be https URLs. */
const URL_DOCUMENTATION_FIELDS: readonly StellarTomlDocumentationField[] = ["ORG_URL", "ORG_LOGO"];

export interface JwtPayload {
  sub: string;
  role: Role;
  iat?: number;
  exp?: number;
  jti?: string;
  iss?: string;
  aud?: string | string[];
}

const MIN_JWT_SECRET_BYTES = 32;
const MIN_METRICS_TOKEN_BYTES = 24;

export const DEFAULT_ACCESS_TOKEN_TTL_SECONDS = 15 * 60;

const MAX_RATE_LIMIT = 10_000;
const MAX_UNCONSUMED_CHALLENGES = 100;
const MAX_CLEANUP_INTERVAL_SECONDS = 24 * 60 * 60; // 24 hours
export const DEFAULT_READINESS_TIMEOUT_MS = 2000;
export const MIN_READINESS_TIMEOUT_MS = 100;
export const MAX_READINESS_TIMEOUT_MS = 30000;
export const DEFAULT_SEP10_CHALLENGE_TTL_SECONDS = 300;
export const MIN_SEP10_CHALLENGE_TTL_SECONDS = 60;
export const MAX_SEP10_CHALLENGE_TTL_SECONDS = 900;

/**
 * Validate and parse the backend's environment variables.
 *
 * Throws a single error listing every missing or invalid variable so the
 * server fails fast at startup instead of per request.
 */
export function loadConfig(env: NodeJS.ProcessEnv = process.env): Config {
  const errors: string[] = [];

  const required = (name: string): string => {
    const value = env[name]?.trim();
    if (!value) {
      errors.push(`${name} is required`);
      return "";
    }
    return value;
  };

  const allowHs256Migration =
    env.JWT_ALLOW_HS256_MIGRATION?.trim().toLowerCase() === "true";

  // JWT_SECRET is required during migration; optional (but accepted) otherwise.
  const jwtSecretRaw = env.JWT_SECRET?.trim() || "";
  if (allowHs256Migration && !jwtSecretRaw) {
    errors.push("JWT_SECRET is required when JWT_ALLOW_HS256_MIGRATION=true");
  }
  if (
    jwtSecretRaw &&
    Buffer.byteLength(jwtSecretRaw, "utf8") < MIN_JWT_SECRET_BYTES
  ) {
    errors.push(`JWT_SECRET must be at least ${MIN_JWT_SECRET_BYTES} bytes`);
  }

  // Asymmetric signing keys – required unless migration mode is active.
  let signingKeys: SigningKeys | null = null;
  try {
    signingKeys = loadSigningKeys(env);
  } catch (err) {
    errors.push(
      `JWT_SIGNING_KEYS: ${err instanceof Error ? err.message : String(err)}`
    );
  }

  if (!signingKeys && !allowHs256Migration) {
    errors.push(
      "JWT_SIGNING_KEYS is required. " +
        "Set JWT_ALLOW_HS256_MIGRATION=true to keep HS256 during migration."
    );
  }

  const sep10SigningSecret = required("SEP10_SIGNING_SECRET");
  if (sep10SigningSecret && !StrKey.isValidEd25519SecretSeed(sep10SigningSecret)) {
    errors.push("SEP10_SIGNING_SECRET must be a valid Stellar secret key (S...)");
  }

  const homeDomain = required("HOME_DOMAIN");
  const webAuthDomain = required("WEB_AUTH_DOMAIN");

  const trustProxy = env.TRUST_PROXY?.trim()?.toLowerCase() === "true";
  
  /**
   * Parse a non-negative integer variable within [min, max].
   *
   * Unset or blank values use `def`. Anything that is not a plain run of
   * digits (e.g. "abc", "-1", "1.5") or falls outside the bounds is reported
   * in `errors` so the server refuses to start; `def` is returned only so
   * parsing can continue and collect the remaining errors.
   */
  const intVar = (name: string, def: number, min: number, max: number): number => {
    const raw = env[name]?.trim();
    if (!raw) return def;
    if (!/^\d+$/.test(raw)) {
      errors.push(`${name} must be an integer between ${min} and ${max}`);
      return def;
    }
    const value = Number(raw);
    if (value < min || value > max) {
      errors.push(`${name} must be an integer between ${min} and ${max}`);
      return def;
    }
    return value;
  };

  const getAuthIpLimit = intVar("GET_AUTH_IP_LIMIT", 10, 1, MAX_RATE_LIMIT);
  const getAuthAccountLimit = intVar("GET_AUTH_ACCOUNT_LIMIT", 5, 1, MAX_RATE_LIMIT);
  const postAuthIpLimit = intVar("POST_AUTH_IP_LIMIT", 20, 1, MAX_RATE_LIMIT);
  const postAuthRefreshIpLimit = intVar("POST_AUTH_REFRESH_IP_LIMIT", 10, 1, MAX_RATE_LIMIT);
  const adminIpLimit = intVar("ADMIN_IP_LIMIT", 10, 1, MAX_RATE_LIMIT);
  const maxUnconsumedChallengesPerAccount = intVar(
    "MAX_UNCONSUMED_CHALLENGES_PER_ACCOUNT",
    5,
    1,
    MAX_UNCONSUMED_CHALLENGES,
  );
  // 0 disables the cleanup job; default is 5 minutes.
  const cleanupIntervalSeconds = intVar(
    "CLEANUP_INTERVAL_SECONDS",
    300,
    0,
    MAX_CLEANUP_INTERVAL_SECONDS,
  );
  const cleanupEnabled = env.CLEANUP_ENABLED?.trim()?.toLowerCase() === "true";

  const network = env.STELLAR_NETWORK?.trim() || "testnet";
  const networkIsSupported = (SUPPORTED_NETWORKS as readonly string[]).includes(network);
  if (!networkIsSupported) {
    errors.push(`STELLAR_NETWORK must be one of: ${SUPPORTED_NETWORKS.join(", ")}`);
  }

  const positiveInteger = (name: string, defaultValue: number): number => {
    const raw = env[name]?.trim();
    if (!raw) {
      return defaultValue;
    }
    if (!/^\d+$/.test(raw)) {
      errors.push(`${name} must be a positive integer (seconds), got "${raw}"`);
      return defaultValue;
    }
    const value = Number(raw);
    if (!Number.isSafeInteger(value) || value <= 0) {
      errors.push(`${name} must be a positive integer (seconds), got "${raw}"`);
      return defaultValue;
    }
    return value;
  };

  const accessTokenTtlSeconds = positiveInteger(
    "ACCESS_TOKEN_TTL_SECONDS",
    DEFAULT_ACCESS_TOKEN_TTL_SECONDS,
  );
  if (accessTokenTtlSeconds > MAX_ACCESS_TOKEN_TTL_SECONDS) {
    errors.push(
      `ACCESS_TOKEN_TTL_SECONDS must not exceed ${MAX_ACCESS_TOKEN_TTL_SECONDS} seconds ` +
        `(15 minutes); values above the ceiling are rejected, not clamped`,
    );
  }

  const refreshTokenTtlSeconds = positiveInteger(
    "REFRESH_TOKEN_TTL_SECONDS",
    DEFAULT_REFRESH_TOKEN_TTL_SECONDS,
  );

  const refreshTransport = env.REFRESH_TOKEN_TRANSPORT?.trim().toLowerCase() || "body";
  if (refreshTransport !== "body" && refreshTransport !== "cookie") {
    errors.push("REFRESH_TOKEN_TRANSPORT must be one of: body, cookie");
  } else if (refreshTransport === "cookie" && !env.CORS_ORIGINS?.trim()) {
    // Cookie-authenticated refresh requires an allowed Origin, so an empty
    // allow-list would reject every refresh.
    errors.push("CORS_ORIGINS is required when REFRESH_TOKEN_TRANSPORT=cookie");
  }

  const unknownTtlRaw = env.UNKNOWN_REFRESH_TOKEN_TTL_SECONDS?.trim();
  let unknownRefreshTokenTtlSeconds = DEFAULT_UNKNOWN_REFRESH_TOKEN_TTL_SECONDS;
  if (unknownTtlRaw) {
    if (!/^\d+$/.test(unknownTtlRaw)) {
      errors.push("UNKNOWN_REFRESH_TOKEN_TTL_SECONDS must be a positive integer");
    } else {
      const parsed = Number(unknownTtlRaw);
      if (!Number.isSafeInteger(parsed) || parsed <= 0) {
        errors.push("UNKNOWN_REFRESH_TOKEN_TTL_SECONDS must be a positive integer");
      } else if (parsed > MAX_UNKNOWN_REFRESH_TOKEN_TTL_SECONDS) {
        errors.push(
          `UNKNOWN_REFRESH_TOKEN_TTL_SECONDS must be at most ${MAX_UNKNOWN_REFRESH_TOKEN_TTL_SECONDS} (24 hours)`,
        );
      } else {
        unknownRefreshTokenTtlSeconds = parsed;
      }
    }
  }

  const readinessTimeoutRaw = env.READINESS_TIMEOUT_MS?.trim();
  let readinessTimeoutMs = DEFAULT_READINESS_TIMEOUT_MS;
  if (readinessTimeoutRaw) {
    const parsed = Number(readinessTimeoutRaw);
    if (
      !/^\d+$/.test(readinessTimeoutRaw) ||
      !Number.isSafeInteger(parsed) ||
      parsed < MIN_READINESS_TIMEOUT_MS ||
      parsed > MAX_READINESS_TIMEOUT_MS
    ) {
      errors.push(
        `READINESS_TIMEOUT_MS must be an integer between ${MIN_READINESS_TIMEOUT_MS} and ${MAX_READINESS_TIMEOUT_MS} (milliseconds)`,
      );
    } else {
      readinessTimeoutMs = parsed;
    }
  }

  const challengeTtlRaw = env.SEP10_CHALLENGE_TTL_SECONDS?.trim();
  let sep10ChallengeTtlSeconds = DEFAULT_SEP10_CHALLENGE_TTL_SECONDS;
  if (challengeTtlRaw) {
    const parsed = Number(challengeTtlRaw);
    if (
      !/^\d+$/.test(challengeTtlRaw) ||
      parsed < MIN_SEP10_CHALLENGE_TTL_SECONDS ||
      parsed > MAX_SEP10_CHALLENGE_TTL_SECONDS
    ) {
      errors.push(
        `SEP10_CHALLENGE_TTL_SECONDS must be an integer between ${MIN_SEP10_CHALLENGE_TTL_SECONDS} and ${MAX_SEP10_CHALLENGE_TTL_SECONDS}`,
      );
    } else {
      sep10ChallengeTtlSeconds = parsed;
    }
  }

  let networkPassphrase = "";
  if (networkIsSupported) {
    const stellarNetwork = network as StellarNetwork;
    if (CUSTOM_PASSPHRASE_NETWORKS.includes(stellarNetwork)) {
      if (stellarNetwork === "local" && env.NODE_ENV?.trim() === "production") {
        errors.push("STELLAR_NETWORK=local is not allowed when NODE_ENV=production");
      }
      networkPassphrase = env.NETWORK_PASSPHRASE?.trim() || "";
      if (!networkPassphrase) {
        errors.push(`NETWORK_PASSPHRASE is required when STELLAR_NETWORK=${stellarNetwork}`);
      }
    } else {
      networkPassphrase =
        env.NETWORK_PASSPHRASE?.trim() ||
        (stellarNetwork === "mainnet" ? Networks.PUBLIC : Networks.TESTNET);
    }
  }

  // localhost / host:port are accepted on the development networks only
  // (testnet and local). `custom` is deliberately excluded: custom networks
  // may be production-like, so they get the same strict rule as mainnet.
  const isDevNetwork = network === "testnet" || network === "local";

  /**
   * Validate a value as a bare hostname (optionally with a port).
   *
   * Rejects schemes, paths and whitespace. `localhost` and `host:port` are
   * only allowed when STELLAR_NETWORK is testnet or local; on mainnet and
   * custom the value must be a plain hostname.
   */
  const validateHostname = (name: string, value: string): void => {
    if (!value) return;

    const example = name === "HOME_DOMAIN" ? "scoutchain.com" : "auth.scoutchain.com";

    if (value.includes("://")) {
      errors.push(`${name} must be a hostname like ${example} (no scheme or path)`);
      return;
    }
    if (value.includes("/")) {
      errors.push(`${name} must be a hostname like ${example} (no scheme or path)`);
      return;
    }
    if (/\s/.test(value)) {
      errors.push(`${name} must be a hostname like ${example} (no whitespace)`);
      return;
    }

    const host = value.includes(":") ? value.slice(0, value.indexOf(":")) : value;
    const port = value.includes(":") ? value.slice(value.indexOf(":") + 1) : undefined;

    if (port !== undefined) {
      if (!isDevNetwork) {
        errors.push(
          `${name} must be a hostname like ${example} (no port; ports are only allowed when STELLAR_NETWORK is testnet or local)`,
        );
        return;
      }
      if (!/^\d+$/.test(port) || Number(port) < 1 || Number(port) > 65535) {
        errors.push(`${name} must be a hostname like ${example} (invalid port)`);
        return;
      }
    }

    if (host === "localhost") {
      if (!isDevNetwork) {
        errors.push(
          `${name} must be a hostname like ${example} (localhost is only allowed when STELLAR_NETWORK is testnet or local)`,
        );
      }
      return;
    }

    if (!/^[A-Za-z0-9]([A-Za-z0-9-]*[A-Za-z0-9])?(\.[A-Za-z0-9]([A-Za-z0-9-]*[A-Za-z0-9])?)*$/.test(host)) {
      errors.push(`${name} must be a hostname like ${example} (no scheme or path)`);
    }
  };

  validateHostname("HOME_DOMAIN", homeDomain);
  validateHostname("WEB_AUTH_DOMAIN", webAuthDomain);

  /**
   * Parse `value` as an absolute https URL. Plain http is accepted on the
   * development networks only (e.g. http://localhost:3000/auth).
   */
  const validateHttpsUrl = (name: string, value: string): void => {
    let url: URL;
    try {
      url = new URL(value);
    } catch {
      errors.push(`${name} must be an absolute https URL`);
      return;
    }
    const httpAllowed = isDevNetwork && url.protocol === "http:";
    if (url.protocol !== "https:" && !httpAllowed) {
      errors.push(
        `${name} must be an https URL${isDevNetwork ? " (or http on testnet/local)" : ""}`,
      );
    } else if (url.search || url.hash || url.username || url.password) {
      errors.push(`${name} must not contain credentials, a query string or a fragment`);
    }
  };

  // WEB_AUTH_ENDPOINT is published in stellar.toml; wallets POST signed
  // challenges there, so it must point at this server's /auth route.
  const webAuthEndpointRaw = env.WEB_AUTH_ENDPOINT?.trim() || "";
  if (webAuthEndpointRaw) validateHttpsUrl("WEB_AUTH_ENDPOINT", webAuthEndpointRaw);
  const webAuthEndpoint =
    webAuthEndpointRaw || (webAuthDomain ? `https://${webAuthDomain}/auth` : "");

  const stellarTomlDocumentation: Config["stellarTomlDocumentation"] = {};
  for (const field of STELLAR_TOML_DOCUMENTATION_FIELDS) {
    const value = env[field]?.trim();
    if (!value) continue;
    if (URL_DOCUMENTATION_FIELDS.includes(field)) validateHttpsUrl(field, value);
    stellarTomlDocumentation[field] = value;
  }
  const metricsTokenRaw = env.METRICS_TOKEN?.trim() || "";
  if (
    metricsTokenRaw &&
    Buffer.byteLength(metricsTokenRaw, "utf8") < MIN_METRICS_TOKEN_BYTES
  ) {
    errors.push(
      `METRICS_TOKEN must be at least ${MIN_METRICS_TOKEN_BYTES} bytes when set`,
    );
  }
  const metricsToken = metricsTokenRaw || undefined;
  const metricsTokenConfigured = metricsToken !== undefined;
  const metricsAllowQueryToken =
    env.METRICS_ALLOW_QUERY_TOKEN?.trim().toLowerCase() === "true";

  const adminAddress = env.ADMIN_ADDRESS?.trim() || undefined;
  if (adminAddress) {
    if (StrKey.isValidEd25519SecretSeed(adminAddress)) {
      errors.push(
        "ADMIN_ADDRESS looks like a secret key — use the public G-address instead",
      );
    } else if (!StrKey.isValidEd25519PublicKey(adminAddress)) {
      errors.push("ADMIN_ADDRESS must be a valid Stellar public key (G...)");
    }
  }

  // Evidence key-release API master key. Optional: when absent the route is
  // disabled; when present it must be a base64-encoded 32-byte key.
  let evidenceMasterKey: Buffer | null = null;
  const evidenceMasterKeyRaw = env.EVIDENCE_MASTER_KEY?.trim();
  if (evidenceMasterKeyRaw) {
    const decoded = Buffer.from(evidenceMasterKeyRaw, "base64");
    if (
      decoded.length !== 32 ||
      decoded.toString("base64") !== evidenceMasterKeyRaw
    ) {
      errors.push("EVIDENCE_MASTER_KEY must be a base64-encoded 32-byte key");
    } else {
      evidenceMasterKey = decoded;
    }
  }

  if (errors.length > 0) {
    throw new Error(`Invalid environment configuration:\n  - ${errors.join("\n  - ")}`);
  }

  const jwtIssuer = env.JWT_ISSUER?.trim() || (homeDomain ? `https://${homeDomain}` : "");
  const jwtAudience = env.JWT_AUDIENCE?.trim() || DEFAULT_JWT_AUDIENCE;

  return {
    jwtSecret: jwtSecretRaw,
    signingKeys,
    allowHs256Migration,
    jwtIssuer,
    jwtAudience,
    sep10SigningSecret,
    homeDomain,
    webAuthDomain,
    webAuthEndpoint,
    stellarTomlDocumentation,
    stellarNetwork: network as StellarNetwork,
    networkPassphrase,
    adminAddress,
    accessTokenTtlSeconds,
    refreshTokenTtlSeconds,
    trustProxy,
    getAuthIpLimit,
    getAuthAccountLimit,
    postAuthIpLimit,
    postAuthRefreshIpLimit,
    adminIpLimit,
    maxUnconsumedChallengesPerAccount,
    cleanupIntervalSeconds,
    cleanupEnabled,
    unknownRefreshTokenTtlSeconds,
    readinessTimeoutMs,
    sep10ChallengeTtlSeconds,
    evidenceMasterKey,
    metricsToken,
    metricsTokenConfigured,
    metricsAllowQueryToken,
  };
}

export const config = loadConfig();
