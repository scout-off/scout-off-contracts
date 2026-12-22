import {
  Address,
  Keypair,
  Networks,
  StrKey,
  nativeToScVal,
  scValToNative,
  type Transaction,
  type rpc,
} from "@stellar/stellar-sdk";
import {
  createSorobanGrantChecker,
  grantCheckerConfigFromEnv,
  type GrantCheckerRpcServer,
} from "../src/services/evidenceGrantChecker";

const contractId = StrKey.encodeContract(Buffer.alloc(32, 7));
const config = {
  rpcUrl: "http://rpc.invalid",
  contractId,
  networkPassphrase: Networks.TESTNET,
};

function fakeServer(response: unknown) {
  const calls: Transaction[] = [];
  const getAccount = jest.fn(() => {
    throw new Error("account not found");
  });
  const server = {
    getAccount,
    simulateTransaction: jest.fn(async (tx: Transaction) => {
      calls.push(tx);
      return response as rpc.Api.SimulateTransactionResponse;
    }),
  };
  return { server: server as unknown as GrantCheckerRpcServer, calls, getAccount };
}

const success = (value: unknown) => ({ result: { retval: nativeToScVal(value) } });

describe("createSorobanGrantChecker", () => {
  const scout = Keypair.random().publicKey();

  it.each([true, false])("resolves %s from the simulation retval", async (value) => {
    const { server } = fakeServer(success(value));
    await expect(
      createSorobanGrantChecker(config, server).hasEvidenceAccess("42", scout)
    ).resolves.toBe(value);
  });

  it("rejects on simulation error", async () => {
    const { server } = fakeServer({ error: "boom" });
    await expect(
      createSorobanGrantChecker(config, server).hasEvidenceAccess("42", scout)
    ).rejects.toThrow("Unable to verify evidence access on-chain");
  });

  it("rejects when retval is missing", async () => {
    const { server } = fakeServer({ result: {} });
    await expect(
      createSorobanGrantChecker(config, server).hasEvidenceAccess("42", scout)
    ).rejects.toThrow("Unable to verify evidence access on-chain");
  });

  it("rejects a non-boolean result", async () => {
    const { server } = fakeServer({ result: { retval: nativeToScVal(5, { type: "u32" }) } });
    await expect(
      createSorobanGrantChecker(config, server).hasEvidenceAccess("42", scout)
    ).rejects.toThrow("Unexpected evidence access response");
  });

  it("calls has_evidence_access(u64, scout) on the configured contract", async () => {
    const { server, calls } = fakeServer(success(true));
    await createSorobanGrantChecker(config, server).hasEvidenceAccess("42", scout);

    const op = calls[0].operations[0] as { func: any };
    const invoke = op.func.invokeContract();
    expect(Address.fromScAddress(invoke.contractAddress()).toString()).toBe(contractId);
    expect(invoke.functionName().toString()).toBe("has_evidence_access");
    const [playerArg, scoutArg] = invoke.args();
    expect(playerArg.switch().name).toBe("scvU64");
    expect(scValToNative(playerArg)).toBe(42n);
    expect(scValToNative(scoutArg)).toBe(scout);
  });

  it("works for unfunded scouts without calling getAccount", async () => {
    const { server, getAccount } = fakeServer(success(true));
    await expect(
      createSorobanGrantChecker(config, server).hasEvidenceAccess("42", scout)
    ).resolves.toBe(true);
    expect(getAccount).not.toHaveBeenCalled();
  });
});

describe("grantCheckerConfigFromEnv", () => {
  const base = { SOROBAN_RPC_URL: "http://localhost:8000", SCOUT_ACCESS_CONTRACT_ID: contractId };

  it("throws when SOROBAN_RPC_URL is missing", () => {
    expect(() => grantCheckerConfigFromEnv({ SCOUT_ACCESS_CONTRACT_ID: contractId })).toThrow();
  });

  it("throws when SCOUT_ACCESS_CONTRACT_ID is missing", () => {
    expect(() => grantCheckerConfigFromEnv({ SOROBAN_RPC_URL: "http://localhost" })).toThrow();
  });

  it("rejects an invalid contract id", () => {
    expect(() =>
      grantCheckerConfigFromEnv({ ...base, SCOUT_ACCESS_CONTRACT_ID: "not-a-contract" })
    ).toThrow("valid Soroban contract id");
  });

  it("uses NETWORK_PASSPHRASE for STELLAR_NETWORK=local", () => {
    const passphrase = "Standalone Network ; February 2017";
    expect(
      grantCheckerConfigFromEnv({ ...base, STELLAR_NETWORK: "local", NETWORK_PASSPHRASE: passphrase })
        .networkPassphrase
    ).toBe(passphrase);
  });

  it("requires NETWORK_PASSPHRASE for STELLAR_NETWORK=custom", () => {
    expect(() => grantCheckerConfigFromEnv({ ...base, STELLAR_NETWORK: "custom" })).toThrow(
      "NETWORK_PASSPHRASE is required"
    );
  });

  it("defaults to the public passphrase on mainnet", () => {
    expect(
      grantCheckerConfigFromEnv({ ...base, STELLAR_NETWORK: "mainnet" }).networkPassphrase
    ).toBe(Networks.PUBLIC);
  });
});
