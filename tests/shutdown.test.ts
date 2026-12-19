import {
  resetShutdownStateForTests,
  shutdown,
  type ClosableServer,
} from "../src/shutdown";

type CloseImpl = (cb?: (err?: Error) => void) => void;

function makeServer(closeImpl?: CloseImpl) {
  const close = jest.fn<void, Parameters<CloseImpl>>(
    closeImpl ?? ((cb) => cb && cb())
  );
  return { server: { close } as ClosableServer, close };
}

function makePrisma() {
  const $disconnect = jest.fn(() => Promise.resolve());
  return { prisma: { $disconnect }, $disconnect };
}

function harness(closeImpl?: CloseImpl) {
  const { server, close } = makeServer(closeImpl);
  const { prisma, $disconnect } = makePrisma();
  const exit = jest.fn<void, [number]>();
  const logs: string[] = [];
  const log = (message: string) => logs.push(message);
  return { server, close, prisma, $disconnect, exit, logs, log };
}

describe("shutdown", () => {
  beforeEach(() => resetShutdownStateForTests());

  it("closes the server, disconnects prisma, and exits 0 on a clean close", async () => {
    const h = harness();
    await shutdown({ ...h, signal: "SIGTERM" });

    expect(h.close).toHaveBeenCalledTimes(1);
    expect(h.$disconnect).toHaveBeenCalledTimes(1);
    expect(h.exit).toHaveBeenCalledWith(0);
  });

  it("logs each shutdown step", async () => {
    const h = harness();
    await shutdown({ ...h, signal: "SIGINT" });

    const logged = h.logs.join("\n");
    expect(logged).toMatch(/SIGINT/);
    expect(logged).toMatch(/clos/i);
    expect(logged).toMatch(/disconnect/i);
    expect(logged).toMatch(/exit/i);
  });

  it("disconnects prisma and exits non-zero when close never completes", async () => {
    const h = harness(() => {
      /* never call cb: simulates hanging in-flight requests */
    });
    await shutdown({ ...h, signal: "SIGTERM", timeoutMs: 20 });

    expect(h.close).toHaveBeenCalledTimes(1);
    expect(h.$disconnect).toHaveBeenCalledTimes(1);
    expect(h.exit).toHaveBeenCalledTimes(1);
    expect(h.exit.mock.calls[0][0]).not.toBe(0);
    expect(h.logs.join("\n")).toMatch(/timed out/i);
  });

  it("disconnects prisma and exits non-zero if close reports an error", async () => {
    const h = harness((cb) => cb && cb(new Error("close failed")));
    await shutdown({ ...h, signal: "SIGTERM" });

    expect(h.$disconnect).toHaveBeenCalledTimes(1);
    expect(h.exit.mock.calls[0][0]).not.toBe(0);
  });

  it("is idempotent: a second signal does not trigger a second shutdown", async () => {
    const h = harness();
    await shutdown({ ...h, signal: "SIGTERM" });
    await shutdown({ ...h, signal: "SIGINT" });

    expect(h.close).toHaveBeenCalledTimes(1);
    expect(h.$disconnect).toHaveBeenCalledTimes(1);
    expect(h.exit).toHaveBeenCalledTimes(1);
  });
});
