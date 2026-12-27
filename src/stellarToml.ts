import { Keypair } from "@stellar/stellar-sdk";
import type { Config } from "./config";

/** Path SEP-1 clients fetch: https://<HOME_DOMAIN>/.well-known/stellar.toml */
export const STELLAR_TOML_PATH = "/.well-known/stellar.toml";

/**
 * Encode `value` as a TOML basic string. JSON string escapes (\", \\, \n,
 * \uXXXX, ...) are a subset of TOML's; DEL is the one control character JSON
 * leaves raw that TOML forbids, so escape it too.
 */
function tomlString(value: string): string {
  return JSON.stringify(value).replace(/\u007f/g, "\\u007F");
}

type StellarTomlConfig = Pick<
  Config,
  "networkPassphrase" | "sep10SigningSecret" | "webAuthEndpoint" | "stellarTomlDocumentation"
>;

/**
 * Render the SEP-1 stellar.toml for this deployment.
 *
 * SIGNING_KEY is derived from SEP10_SIGNING_SECRET, the same secret that signs
 * SEP-10 challenges, so wallets can verify a challenge came from this server.
 */
export function buildStellarToml(cfg: StellarTomlConfig): string {
  const lines = [
    `NETWORK_PASSPHRASE = ${tomlString(cfg.networkPassphrase)}`,
    `SIGNING_KEY = ${tomlString(Keypair.fromSecret(cfg.sep10SigningSecret).publicKey())}`,
    `WEB_AUTH_ENDPOINT = ${tomlString(cfg.webAuthEndpoint)}`,
  ];

  const docs = Object.entries(cfg.stellarTomlDocumentation);
  if (docs.length > 0) {
    lines.push("", "[DOCUMENTATION]");
    for (const [key, value] of docs) lines.push(`${key} = ${tomlString(value)}`);
  }

  return `${lines.join("\n")}\n`;
}

// `npm run stellar-toml` prints the file so ops can publish it on HOME_DOMAIN
// when that host is not this backend (e.g. a static frontend).
if (require.main === module) {
  // Imported lazily: loading ./config validates the whole environment.
  // eslint-disable-next-line @typescript-eslint/no-require-imports
  const { config } = require("./config") as typeof import("./config");
  process.stdout.write(buildStellarToml(config));
}
