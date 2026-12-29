import {
  isSessionRevoked,
  clearSessionRevocationCache,
  getSessionRevocationCacheSize,
  SESSION_CACHE_MAX_ENTRIES,
} from "../../src/middleware/auth";
import { prisma } from "../../src/db";

jest.mock("../../src/db", () => ({
  prisma: { session: { findUnique: jest.fn() } },
}));

const findUnique = prisma.session.findUnique as jest.Mock;

describe("session revocation cache bounds", () => {
  beforeEach(() => {
    clearSessionRevocationCache();
    findUnique.mockReset();
    findUnique.mockResolvedValue({ revokedAt: null });
  });

  afterEach(() => {
    jest.useRealTimers();
  });

  it("never exceeds the maximum and evicts the oldest entry", async () => {
    for (let i = 0; i <= SESSION_CACHE_MAX_ENTRIES; i++) {
      await isSessionRevoked(`sid-${i}`);
    }
    expect(getSessionRevocationCacheSize()).toBeLessThanOrEqual(SESSION_CACHE_MAX_ENTRIES);
    expect(findUnique).toHaveBeenCalledTimes(SESSION_CACHE_MAX_ENTRIES + 1);

    // Newest entry is still cached: no further DB lookup.
    await isSessionRevoked(`sid-${SESSION_CACHE_MAX_ENTRIES}`);
    expect(findUnique).toHaveBeenCalledTimes(SESSION_CACHE_MAX_ENTRIES + 1);

    // Oldest entry was evicted: it must be fetched again.
    await isSessionRevoked("sid-0");
    expect(findUnique).toHaveBeenCalledTimes(SESSION_CACHE_MAX_ENTRIES + 2);
    expect(getSessionRevocationCacheSize()).toBeLessThanOrEqual(SESSION_CACHE_MAX_ENTRIES);
  });

  it("re-fetches and replaces expired entries", async () => {
    jest.useFakeTimers({ now: 1_000_000 });
    expect(await isSessionRevoked("sid-a")).toBe(false);
    expect(findUnique).toHaveBeenCalledTimes(1);

    // Within the 30 s TTL the cached value is served.
    jest.setSystemTime(1_000_000 + 29_000);
    expect(await isSessionRevoked("sid-a")).toBe(false);
    expect(findUnique).toHaveBeenCalledTimes(1);

    // After expiry the entry is dropped and replaced with fresh data.
    jest.setSystemTime(1_000_000 + 31_000);
    findUnique.mockResolvedValueOnce({ revokedAt: new Date() });
    expect(await isSessionRevoked("sid-a")).toBe(true);
    expect(findUnique).toHaveBeenCalledTimes(2);
    expect(getSessionRevocationCacheSize()).toBe(1);

    expect(await isSessionRevoked("sid-a")).toBe(true);
    expect(findUnique).toHaveBeenCalledTimes(2);
  });

  it("clearSessionRevocationCache still clears all or selected entries", async () => {
    await isSessionRevoked("sid-x");
    await isSessionRevoked("sid-y");
    clearSessionRevocationCache(["sid-x"]);
    expect(getSessionRevocationCacheSize()).toBe(1);
    clearSessionRevocationCache();
    expect(getSessionRevocationCacheSize()).toBe(0);
  });
});
