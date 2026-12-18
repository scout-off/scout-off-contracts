import {
  Account,
  Address,
  BASE_FEE,
  Contract,
  Networks,
  StrKey,
  TransactionBuilder,
  nativeToScVal,
  rpc,
  scValToNative,
} from "@stellar/stellar-sdk";

export interface EvidenceGrantChecker {
  hasEvidenceAccess(playerId: string, scout: string): Promise<boolean>;
}

export interface SorobanGrantCheckerConfig {
  rpcUrl: string;
  contractId: string;
  networkPassphrase: string;
}

/** Subset of `rpc.Server` used by the grant checker (injectable for tests). */
export type GrantCheckerRpcServer = Pick<rpc.Server, "simulateTransaction">;

const CUSTOM_PASSPHRASE_NETWORKS = ["local", "custom"];

/** Resolve the network passphrase using the same rules as `loadConfig`. */
export function resolveNetworkPassphrase(env: NodeJS.ProcessEnv = process.env): string {
  const network = env.STELLAR_NETWORK?.trim() || "testnet";
  const custom = env.NETWORK_PASSPHRASE?.trim();
  if (CUSTOM_PASSPHRASE_NETWORKS.includes(network)) {
    if (!custom) {
      throw new Error(`NETWORK_PASSPHRASE is required when STELLAR_NETWORK=${network}`);
    }
    return custom;
  }
  return custom || (network === "mainnet" ? Networks.PUBLIC : Networks.TESTNET);
}

export function grantCheckerConfigFromEnv(
  env: NodeJS.ProcessEnv = process.env,
  networkPassphrase: string = resolveNetworkPassphrase(env)
): SorobanGrantCheckerConfig {
  const rpcUrl = env.SOROBAN_RPC_URL?.trim();
  const contractId = env.SCOUT_ACCESS_CONTRACT_ID?.trim();
  if (!rpcUrl || !contractId) {
    throw new Error("Soroban RPC and scout_access contract configuration is required");
  }
  if (!StrKey.isValidContract(contractId)) {
    throw new Error("SCOUT_ACCESS_CONTRACT_ID must be a valid Soroban contract id (C...)");
  }
  return { rpcUrl, contractId, networkPassphrase };
}

export function createSorobanGrantChecker(
  config: SorobanGrantCheckerConfig,
  server: GrantCheckerRpcServer = new rpc.Server(config.rpcUrl)
): EvidenceGrantChecker {
  const contract = new Contract(config.contractId);

  return {
    async hasEvidenceAccess(playerId, scout) {
      // Read-only simulation: no funded source account is needed, so avoid
      // getAccount() (which fails for wallets not yet on the ledger).
      const source = new Account(scout, "0");
      const transaction = new TransactionBuilder(source, {
        fee: BASE_FEE,
        networkPassphrase: config.networkPassphrase,
      })
        .addOperation(
          contract.call(
            "has_evidence_access",
            nativeToScVal(BigInt(playerId), { type: "u64" }),
            new Address(scout).toScVal()
          )
        )
        .setTimeout(30)
        .build();

      const simulation = await server.simulateTransaction(transaction);
      if (rpc.Api.isSimulationError(simulation) || !simulation.result?.retval) {
        throw new Error("Unable to verify evidence access on-chain");
      }

      const result = scValToNative(simulation.result.retval);
      if (typeof result !== "boolean") {
        throw new Error("Unexpected evidence access response from Soroban");
      }
      return result;
    },
  };
}
