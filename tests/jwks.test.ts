import { generateKeyPairSync, createPrivateKey, createPublicKey } from "crypto";
import { buildJwks } from "../src/jwks";
import { loadSigningKeys } from "../src/keys";
import { createLocalJWKSet, jwtVerify } from "jose";
import jwt from "jsonwebtoken";

/** Helper to convert PEM to env-safe format (literal \\n) */
function pemToEnv(pem: string): string {
  return pem.replace(/\n/g, "\\n");
}

/** Generate a key pair for testing */
function generateTestKeyPair(prefix: string = "key") {
  const { privateKey, publicKey } = generateKeyPairSync("ed25519");
  return {
    kid: `${prefix}-${Date.now()}`,
    privateKeyPem: privateKey.export({ type: "pkcs8", format: "pem" }).toString(),
    publicKeyPem: publicKey.export({ type: "spki", format: "pem" }).toString(),
  };
}

describe("buildJwks", () => {
  const ORIGINAL_ENV = process.env;

  beforeEach(() => {
    process.env = { ...ORIGINAL_ENV };
    delete process.env.JWT_SIGNING_KEYS;
    delete process.env.JWT_SIGNING_ACTIVE_KID;
  });

  afterEach(() => {
    process.env = ORIGINAL_ENV;
  });

  describe("single active key", () => {
    it("converts one Ed25519 public key to JWK format", () => {
      const { kid, publicKeyPem } = generateTestKeyPair("single");

      const signingKeys = loadSigningKeys({
        JWT_SIGNING_KEYS: `${kid},${pemToEnv(publicKeyPem)}`,
      });

      if (!signingKeys) {
        throw new Error("loadSigningKeys returned null");
      }

      const jwks = buildJwks(signingKeys);

      expect(jwks.keys).toHaveLength(1);
      const jwk = jwks.keys[0];

      // Check required JWK fields for Ed25519
      expect(jwk.kty).toBe("OKP");
      expect(jwk.crv).toBe("Ed25519");
      expect(jwk.use).toBe("sig");
      expect(jwk.alg).toBe("EdDSA");
      expect(jwk.kid).toBe(kid);
      expect(jwk.x).toBeDefined();
      expect(typeof jwk.x).toBe("string");

      // Verify the x parameter matches the public key
      const keyObject = createPublicKey(publicKeyPem);
      const exported = keyObject.export({ format: "jwk" }) as { x: string };
      expect(jwk.x).toBe(exported.x);
    });
  });

  describe("rotation set (one private and one public-only)", () => {
    it("includes both keys in the JWKS", () => {
      const activeKey = generateTestKeyPair("active");
      const oldKey = generateTestKeyPair("old");

      const signingKeys = loadSigningKeys({
        JWT_SIGNING_KEYS: [
          `${activeKey.kid},${pemToEnv(activeKey.privateKeyPem)}`,
          `${oldKey.kid},${pemToEnv(oldKey.publicKeyPem)}`,
        ].join("\n"),
      });

      if (!signingKeys) {
        throw new Error("loadSigningKeys returned null");
      }

      const jwks = buildJwks(signingKeys);

      // Both keys should be present
      expect(jwks.keys).toHaveLength(2);
      const kids = jwks.keys.map((k) => k.kid);
      expect(kids).toContain(activeKey.kid);
      expect(kids).toContain(oldKey.kid);

      // Each key should have the correct structure
      jwks.keys.forEach((jwk) => {
        expect(jwk.kty).toBe("OKP");
        expect(jwk.crv).toBe("Ed25519");
        expect(jwk.use).toBe("sig");
        expect(jwk.alg).toBe("EdDSA");
      });
    });
  });

  describe("no private material", () => {
    it("does not include private key material in any JWK", () => {
      const { kid, publicKeyPem } = generateTestKeyPair("public-only");

      const signingKeys = loadSigningKeys({
        JWT_SIGNING_KEYS: `${kid},${pemToEnv(publicKeyPem)}`,
      });

      if (!signingKeys) {
        throw new Error("loadSigningKeys returned null");
      }

      const jwks = buildJwks(signingKeys);
      const jwk = jwks.keys[0];

      // JWK for public key should not have 'd' (private exponent) field
      expect(jwk).not.toHaveProperty("d");
      expect(jwk).not.toHaveProperty("dp");
      expect(jwk).not.toHaveProperty("dq");
      expect(jwk).not.toHaveProperty("qi");
      expect(jwk).not.toHaveProperty("p");
      expect(jwk).not.toHaveProperty("q");
    });

    it("buildJwks only exports public keys", () => {
      const activeKey = generateTestKeyPair("rotate-1");
      const oldKey = generateTestKeyPair("rotate-2");

      // Both private and public keys
      const signingKeys = loadSigningKeys({
        JWT_SIGNING_KEYS: [
          `${activeKey.kid},${pemToEnv(activeKey.privateKeyPem)}`,
          `${oldKey.kid},${pemToEnv(oldKey.publicKeyPem)}`,
        ].join("\n"),
      });

      if (!signingKeys) {
        throw new Error("loadSigningKeys returned null");
      }

      const jwks = buildJwks(signingKeys);

      // Verify no JWK has private material
      jwks.keys.forEach((jwk) => {
        expect(jwk).not.toHaveProperty("d");
      });

      // Verify we can create a JWK set from the output and verify tokens
      const jwkSet = createLocalJWKSet({ keys: jwks.keys });

      // Sign a token with the active private key
      const encoder = new TextEncoder();
      const payload = { sub: "test-user", role: "player" };
      const header = { alg: "EdDSA", kid: activeKey.kid };

      // Use jose to sign with the private key
      const signedToken = await new jose.SignJWT(payload)
        .setProtectedHeader(header)
        .setIssuedAt()
        .setExpirationTime("15m")
        .setIssuer("https://scoutchain.test")
        .setAudience("scoutchain-api")
        .sign(createPrivateKey(activeKey.privateKeyPem));

      // Verify the token using the JWKS
      const { payload: verifiedPayload } = await jwtVerify(signedToken, jwkSet);
      expect(verifiedPayload.sub).toBe("test-user");
    });
  });

  describe("JWT verification with JWKS", () => {
    it("a JWT signed with the active key verifies with the generated JWKS", async () => {
      const { kid, privateKeyPem, publicKeyPem } = generateTestKeyPair("verify");

      const signingKeys = loadSigningKeys({
        JWT_SIGNING_KEYS: `${kid},${pemToEnv(privateKeyPem)}`,
      });

      if (!signingKeys) {
        throw new Error("loadSigningKeys returned null");
      }

      // Build JWKS from the signing keys
      const jwks = buildJwks(signingKeys);
      const jwkSet = createLocalJWKSet({ keys: jwks.keys });

      // Sign a token using the private key
      const payload = { sub: "test-wallet", role: "scout" };
      const header = { alg: "EdDSA", kid };

      const token = await new jose.SignJWT(payload)
        .setProtectedHeader(header)
        .setIssuedAt()
        .setExpirationTime("15m")
        .setIssuer("https://scoutchain.test")
        .setAudience("scoutchain-api")
        .sign(createPrivateKey(privateKeyPem));

      // Verify using the JWKS built from signingKeys
      const { payload: verified } = await jwtVerify(token, jwkSet);
      expect(verified.sub).toBe("test-wallet");
      expect(verified.role).toBe("scout");
    });

    it("uses jose's createLocalJWKSet to verify tokens", async () => {
      const activeKey = generateTestKeyPair("jose-verify-1");
      const oldKey = generateTestKeyPair("jose-verify-2");

      const signingKeys = loadSigningKeys({
        JWT_SIGNING_KEYS: [
          `${activeKey.kid},${pemToEnv(activeKey.privateKeyPem)}`,
          `${oldKey.kid},${pemToEnv(oldKey.publicKeyPem)}`,
        ].join("\n"),
      });

      if (!signingKeys) {
        throw new Error("loadSigningKeys returned null");
      }

      const jwks = buildJwks(signingKeys);
      const jwkSet = createLocalJWKSet({ keys: jwks.keys });

      // Sign with active key
      const token1 = await new jose.SignJWT({ sub: "user1" })
        .setProtectedHeader({ alg: "EdDSA", kid: activeKey.kid })
        .setIssuedAt()
        .setExpirationTime("15m")
        .setIssuer("https://scoutchain.test")
        .setAudience("scoutchain-api")
        .sign(createPrivateKey(activeKey.privateKeyPem));

      // Verify both tokens
      const { payload: verified1 } = await jwtVerify(token1, jwkSet);
      expect(verified1.sub).toBe("user1");

      // Token signed with old key (using its private part which we have for test)
      const token2 = await new jose.SignJWT({ sub: "user2" })
        .setProtectedHeader({ alg: "EdDSA", kid: oldKey.kid })
        .setIssuedAt()
        .setExpirationTime("15m")
        .setIssuer("https://scoutchain.test")
        .setAudience("scoutchain-api")
        .sign(createPrivateKey(oldKey.privateKeyPem));

      const { payload: verified2 } = await jwtVerify(token2, jwkSet);
      expect(verified2.sub).toBe("user2");
    });
  });

  describe("edge cases", () => {
    it("handles a key with spaces in PEM format", () => {
      const { kid, publicKeyPem } = generateTestKeyPair("spaces");

      // Add extra spaces that would be in a typical PEM file
      const pemWithSpaces = publicKeyPem
        .replace(/\n/g, "\n  ")
        .replace(/\n/g, "\\n");

      const signingKeys = loadSigningKeys({
        JWT_SIGNING_KEYS: `${kid},${pemWithSpaces}`,
      });

      if (!signingKeys) {
        throw new Error("loadSigningKeys returned null");
      }

      const jwks = buildJwks(signingKeys);

      expect(jwks.keys).toHaveLength(1);
      expect(jwks.keys[0].kid).toBe(kid);
      expect(jwks.keys[0].kty).toBe("OKP");
    });
  });
});
