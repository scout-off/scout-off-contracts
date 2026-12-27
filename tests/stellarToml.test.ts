import request from "supertest";
import { AddressInfo } from "net";
import { Server } from "http";
import toml from "toml";
import { Keypair, StellarToml, WebAuth } from "@stellar/stellar-sdk";

jest.mock("../src/db", () => ({
  prisma: { sep10Challenge: { create: jest.fn().mockResolvedValue({}) } },
}));

import { app } from "../src/app";
import { config, loadConfig } from "../src/config";
import { buildChallengeTx } from "../src/services/sep10";
import { buildStellarToml } from "../src/stellarToml";

const BASE_ENV = {
  JWT_SECRET: "x".repeat(32),
  JWT_ALLOW_HS256_MIGRATION: "true",
  SEP10_SIGNING_SECRET: "SCQAXBYFEN4M237TXXDUHGDHAGOO4M5E65RWCGCL5NXGCNK57CNRZF5M",
  HOME_DOMAIN: "scoutchain.test",
  WEB_AUTH_DOMAIN: "auth.scoutchain.test",
  STELLAR_NETWORK: "testnet",
};

describe("GET /.well-known/stellar.toml", () => {
  beforeAll(() => {
    process.env.CORS_ORIGINS = "https://app.example.com";
  });

  it("returns a TOML document with the SEP-10 keys", async () => {
    const res = await request(app).get("/.well-known/stellar.toml");
    expect(res.status).toBe(200);
    expect(res.headers["content-type"]).toBe("text/plain; charset=utf-8");

    const parsed = toml.parse(res.text);
    expect(parsed).toEqual({
      NETWORK_PASSPHRASE: config.networkPassphrase,
      SIGNING_KEY: Keypair.fromSecret(config.sep10SigningSecret).publicKey(),
      WEB_AUTH_ENDPOINT: "https://auth.scoutchain.test/auth",
    });
  });

  it("allows any origin, including ones outside CORS_ORIGINS", async () => {
    const res = await request(app)
      .get("/.well-known/stellar.toml")
      .set("Origin", "https://wallet.example.org");
    expect(res.status).toBe(200);
    expect(res.headers["access-control-allow-origin"]).toBe("*");
    expect(res.headers["cross-origin-resource-policy"]).toBe("cross-origin");
  });

  it("answers a preflight from any origin", async () => {
    const res = await request(app)
      .options("/.well-known/stellar.toml")
      .set("Origin", "https://wallet.example.org")
      .set("Access-Control-Request-Method", "GET");
    expect(res.status).toBe(204);
    expect(res.headers["access-control-allow-origin"]).toBe("*");
  });

  it("does not widen CORS for other routes", async () => {
    const res = await request(app).get("/healthz").set("Origin", "https://wallet.example.org");
    expect(res.status).toBe(403);
  });

  describe("as a SEP-1/SEP-10 client sees it", () => {
    let server: Server;
    let domain: string;

    beforeAll(async () => {
      server = await new Promise<Server>((resolve) => {
        const s = app.listen(0, "127.0.0.1", () => resolve(s));
      });
      domain = `127.0.0.1:${(server.address() as AddressInfo).port}`;
    });
    afterAll(async () => {
      await new Promise((resolve) => server.close(resolve));
    });

    it("SIGNING_KEY is the key that signs challenges", async () => {
      const resolved = await StellarToml.Resolver.resolve(domain, { allowHttp: true });
      const signingKey = resolved.SIGNING_KEY as string;

      const challenge = await buildChallengeTx(Keypair.random().publicKey());

      // readChallengeTx throws unless the challenge carries a valid signature
      // from serverAccountID.
      expect(() =>
        WebAuth.readChallengeTx(
          challenge,
          signingKey,
          resolved.NETWORK_PASSPHRASE as string,
          config.homeDomain,
          config.webAuthDomain
        )
      ).not.toThrow();

      expect(() =>
        WebAuth.readChallengeTx(
          challenge,
          Keypair.random().publicKey(),
          config.networkPassphrase,
          config.homeDomain,
          config.webAuthDomain
        )
      ).toThrow();
    });
  });
});

describe("buildStellarToml", () => {
  it("uses WEB_AUTH_ENDPOINT and adds [DOCUMENTATION] fields from env", () => {
    const cfg = loadConfig({
      ...BASE_ENV,
      WEB_AUTH_ENDPOINT: "https://api.scoutchain.test/v1/auth",
      ORG_NAME: 'Scout "Chain"',
      ORG_URL: "https://scoutchain.test",
      ORG_SUPPORT_EMAIL: "support@scoutchain.test",
    });
    expect(toml.parse(buildStellarToml(cfg))).toEqual({
      NETWORK_PASSPHRASE: cfg.networkPassphrase,
      SIGNING_KEY: Keypair.fromSecret(BASE_ENV.SEP10_SIGNING_SECRET).publicKey(),
      WEB_AUTH_ENDPOINT: "https://api.scoutchain.test/v1/auth",
      DOCUMENTATION: {
        ORG_NAME: 'Scout "Chain"',
        ORG_URL: "https://scoutchain.test",
        ORG_SUPPORT_EMAIL: "support@scoutchain.test",
      },
    });
  });
});

describe("loadConfig WEB_AUTH_ENDPOINT", () => {
  it("defaults to https://<WEB_AUTH_DOMAIN>/auth", () => {
    expect(loadConfig(BASE_ENV).webAuthEndpoint).toBe("https://auth.scoutchain.test/auth");
  });

  it.each(["auth.scoutchain.test/auth", "ftp://auth.scoutchain.test/auth", "https://a.test/auth?x=1"])(
    "rejects %s",
    (value) => {
      expect(() => loadConfig({ ...BASE_ENV, WEB_AUTH_ENDPOINT: value })).toThrow(
        /WEB_AUTH_ENDPOINT/
      );
    }
  );

  it("allows http only on development networks", () => {
    const endpoint = "http://localhost:3000/auth";
    expect(loadConfig({ ...BASE_ENV, WEB_AUTH_ENDPOINT: endpoint }).webAuthEndpoint).toBe(endpoint);
    expect(() =>
      loadConfig({
        ...BASE_ENV,
        STELLAR_NETWORK: "mainnet",
        HOME_DOMAIN: "scoutchain.com",
        WEB_AUTH_DOMAIN: "auth.scoutchain.com",
        WEB_AUTH_ENDPOINT: "http://auth.scoutchain.com/auth",
      })
    ).toThrow(/WEB_AUTH_ENDPOINT must be an https URL/);
  });

  it("rejects a non-https ORG_URL", () => {
    expect(() => loadConfig({ ...BASE_ENV, ORG_URL: "scoutchain.test" })).toThrow(/ORG_URL/);
  });
});
