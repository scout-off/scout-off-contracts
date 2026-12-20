/** Challenge validity window; also used as the WebAuth `timeout`. */
export const CHALLENGE_TTL_SECONDS = 300;
/** Hard ceiling on access-token lifetime (#1606). */
export const MAX_ACCESS_TOKEN_TTL_SECONDS = 15 * 60;
export const DEFAULT_REFRESH_TOKEN_TTL_SECONDS = 7 * 24 * 60 * 60;
/**
 * Refresh lifetime for unregistered wallets (#1821). Short-lived so an
 * `unknown` session cannot be kept alive indefinitely; the wallet must
 * register (or re-authenticate) to obtain a normal session.
 */
export const DEFAULT_UNKNOWN_REFRESH_TOKEN_TTL_SECONDS = 60 * 60;
/** 24 hours */
export const MAX_UNKNOWN_REFRESH_TOKEN_TTL_SECONDS = 24 * 60 * 60;
