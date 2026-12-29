import { generateKeyPairSync } from "crypto";
import { generateSigningKeyPair, loadSigningKeys } from "../src/keys";

function toEnvPem(
  key: ReturnType<typeof generateKeyPairSync>["privateKey"],
  type: "pkcs8" | "spki" = "pkcs8"
): string {
  return (key.export({ type, format: "pem" }) as string).replace(/\n/g, "\\n");
}

const { privateKey, publicKey } = generateKeyPairSync("ed25519");
const PRIVATE_PEM = privateKey
  .export({ type: "pkcs8", format: "pem" })
  .toString()
  .replace(/\n/g, "\\n");
const PUBLIC_PEM = publicKey
  .export({ type: "spki", format: "pem" })
  .toString()
  .replace(/\n/g, "\\n");

function envWith(keys: string): NodeJS.ProcessEnv {
  return { JWT_SIGNING_KEYS: keys };
}

describe("loadSigningKeys", () => {
  it("returns null when JWT_SIGNING_KEYS is unset or empty", () => {
    expect(loadSigningKeys({})).toBeNull();
    expect(loadSigningKeys({ JWT_SIGNING_KEYS: "  " })).toBeNull();
  });

  it("loads a single private key entry", () => {
    const keys = loadSigningKeys(envWith(`key-1,${PRIVATE_PEM}`));
    expect(keys?.activeKid).toBe("key-1");
    expect(keys?.publicKeys.has("key-1")).toBe(true);
  });

  it("throws when an entry has no comma, without echoing the entry", () => {
    let message = "";
    try {
      loadSigningKeys(envWith(PRIVATE_PEM));
    } catch (err) {
      message = (err as Error).message;
    }
    expect(message).toMatch(/entry 0 is not in 'kid,<PEM>' form/);
    expect(message).not.toContain("PRIVATE KEY");
  });

  it("uses the entry index for entries after the first", () => {
    expect(() =>
      loadSigningKeys(envWith(`key-1,${PRIVATE_PEM};bogus-entry`))
    ).toThrow(/entry 1 is not in 'kid,<PEM>' form/);
  });

  it("throws when the kid is empty", () => {
    expect(() => loadSigningKeys(envWith(`,${PRIVATE_PEM}`))).toThrow(
      /entry 0 has an empty kid or PEM/
    );
  });

  it("throws when the PEM is empty", () => {
    expect(() => loadSigningKeys(envWith("key-1,"))).toThrow(
      /entry 0 has an empty kid or PEM/
    );
  });

  it("does not echo PEM content in empty-part errors", () => {
    let message = "";
    try {
      loadSigningKeys(envWith(`,${PRIVATE_PEM}`));
    } catch (err) {
      message = (err as Error).message;
    }
    expect(message).not.toContain("PRIVATE KEY");
  });

  it("throws on a duplicate kid", () => {
    expect(() =>
      loadSigningKeys(envWith(`key-1,${PRIVATE_PEM};key-1,${PUBLIC_PEM}`))
    ).toThrow(/duplicate kid 'key-1'/);
  });

  it("throws on a duplicate kid even when the second PEM is invalid", () => {
    expect(() =>
      loadSigningKeys(envWith(`key-1,${PRIVATE_PEM};key-1,not-a-pem`))
    ).toThrow(/duplicate kid 'key-1'/);
  });

  it.each(["bad kid", "kid!", "kid@x", "a".repeat(65)])(
    "throws on an invalid kid %j",
    (kid) => {
      expect(() =>
        loadSigningKeys(envWith(`${kid},${PRIVATE_PEM}`))
      ).toThrow(/entry 0 has an invalid kid/);
    }
  );

  it("accepts kids with the allowed character set", () => {
    const keys = loadSigningKeys(
      envWith(`Key_1.abc-DEF,${PRIVATE_PEM}`)
    );
    expect(keys?.activeKid).toBe("Key_1.abc-DEF");
  });

  it("rejects an RSA private key", () => {
    const { privateKey: rsaPriv } = generateKeyPairSync("rsa", {
      modulusLength: 2048,
    });
    expect(() =>
      loadSigningKeys(envWith(`rsa-key,${toEnvPem(rsaPriv)}`))
    ).toThrow(/key 'rsa-key' must be an Ed25519 key \(got rsa\)/);
  });

  it("rejects an EC private key", () => {
    const { privateKey: ecPriv } = generateKeyPairSync("ec", {
      namedCurve: "P-256",
    });
    expect(() =>
      loadSigningKeys(envWith(`ec-key,${toEnvPem(ecPriv)}`))
    ).toThrow(/key 'ec-key' must be an Ed25519 key \(got ec\)/);
  });

  it("rejects a non-Ed25519 public-only entry during rotation", () => {
    const ed = generateKeyPairSync("ed25519");
    const rsa = generateKeyPairSync("rsa", { modulusLength: 2048 });
    expect(() =>
      loadSigningKeys(
        envWith(
          `new-key,${toEnvPem(ed.privateKey)};old-key,${toEnvPem(rsa.publicKey, "spki")}`
        )
      )
    ).toThrow(/key 'old-key' must be an Ed25519 key \(got rsa\)/);
  });

  it("loads an Ed25519 key pair from generateSigningKeyPair", () => {
    const { privateKeyPem, publicKeyPem } = generateSigningKeyPair();
    const keys = loadSigningKeys(
      envWith(
        `key-1,${privateKeyPem.replace(/\n/g, "\\n")};key-0,${publicKeyPem.replace(/\n/g, "\\n")}`
      )
    );
    expect(keys?.activeKid).toBe("key-1");
    expect(keys?.publicKeys.size).toBe(2);
  });
});
