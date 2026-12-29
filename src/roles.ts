export const ROLES = ["admin", "validator", "scout", "player", "unknown"] as const;
export type Role = (typeof ROLES)[number];

/**
 * Sentinel role assigned to wallets that have not registered as any known role.
 * Tokens carrying this role are only accepted by routes that explicitly opt in
 * via `requireAuth({ allowUnknown: true })`.
 */
export const UNKNOWN_ROLE: Role = "unknown";

export function isRole(value: unknown): value is Role {
  return typeof value === "string" && (ROLES as readonly string[]).includes(value);
}
