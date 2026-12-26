import { Account, Keypair, MuxedAccount, StrKey } from "@stellar/stellar-sdk";
import { getRouteLabel } from "../src/metrics";

const seed = Buffer.alloc(32, 7);
const ACCOUNT = Keypair.fromRawEd25519Seed(seed).publicKey();
const CONTRACT = StrKey.encodeContract(seed);
const MUXED = new MuxedAccount(new Account(ACCOUNT, "0"), "42").accountId();
const UUID = "3f2b8c1e-9a4d-4e6f-8b7a-1c2d3e4f5a6b";
const HASH = "0123456789abcdef".repeat(4);

describe("getRouteLabel", () => {
  it("leaves static routes unchanged", () => {
    expect(getRouteLabel("/api/tokens/me")).toBe("/api/tokens/me");
  });

  it("strips the query string", () => {
    expect(getRouteLabel(`/auth?account=${ACCOUNT}`)).toBe("/auth");
  });

  it.each([
    ["numeric id", "123", ":id"],
    ["G account address", ACCOUNT, ":account"],
    ["C contract address", CONTRACT, ":account"],
    ["M muxed address", MUXED, ":account"],
    ["UUID", UUID, ":uuid"],
    ["64-char hex hash", HASH, ":hash"],
  ])("templates a %s", (_name, value, label) => {
    expect(getRouteLabel(`/api/players/${value}`)).toBe(`/api/players/${label}`);
    expect(getRouteLabel(`/api/players/${value}/stats`)).toBe(`/api/players/${label}/stats`);
  });

  it("templates every parameter in a path", () => {
    expect(getRouteLabel(`/api/scouts/${ACCOUNT}/contracts/${CONTRACT}/tx/${HASH}/7`)).toBe(
      "/api/scouts/:account/contracts/:account/tx/:hash/:id"
    );
  });
});
