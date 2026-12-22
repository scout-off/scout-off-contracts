const DEFAULT_SHUTDOWN_TIMEOUT_MS = 10_000;

export function getShutdownTimeoutMs(): number {
  const raw = process.env.SHUTDOWN_TIMEOUT_MS;
  if (!raw) {
    return DEFAULT_SHUTDOWN_TIMEOUT_MS;
  }
  const parsed = parseInt(raw, 10);
  if (Number.isNaN(parsed) || parsed < 0) {
    return DEFAULT_SHUTDOWN_TIMEOUT_MS;
  }
  return parsed;
}

export interface ClosableServer {
  close(callback?: (err?: Error) => void): unknown;
}

export interface DisconnectablePrisma {
  $disconnect(): Promise<unknown>;
}

export interface ShutdownOptions {
  server: ClosableServer;
  prisma: DisconnectablePrisma;
  signal?: string;
  timeoutMs?: number;
  exit?: (code: number) => void;
  log?: (message: string) => void;
  /** Hooks run before the server stops accepting connections. */
  beforeClose?: Array<() => void>;
}

let inProgress: Promise<void> | null = null;

/** Test hook: forget a previous shutdown so the next call runs again. */
export function resetShutdownStateForTests(): void {
  inProgress = null;
}

/**
 * Gracefully shuts down the HTTP server and Prisma client.
 *
 * Stops accepting new connections and waits for in-flight requests to drain
 * (bounded by `timeoutMs`). Prisma is disconnected in every case, including
 * a timeout or a close error. Exits 0 on a clean close, 1 otherwise.
 *
 * Idempotent: a second signal while a shutdown is running (or after it has
 * finished) returns the same promise instead of starting another.
 */
export function shutdown(options: ShutdownOptions): Promise<void> {
  if (!inProgress) {
    inProgress = runShutdown(options);
  }
  return inProgress;
}

async function runShutdown({
  server,
  prisma: prismaClient,
  signal = "SIGTERM",
  timeoutMs = getShutdownTimeoutMs(),
  exit = (code: number) => process.exit(code),
  log = (message: string) => {
    // eslint-disable-next-line no-console
    console.log(message);
  },
  beforeClose = [],
}: ShutdownOptions): Promise<void> {
  log(`Received ${signal}, starting graceful shutdown...`);

  for (const hook of beforeClose) {
    try {
      hook();
    } catch (err) {
      const message = err instanceof Error ? err.message : String(err);
      log(`Error in beforeClose hook: ${message}`);
    }
  }

  let timedOut = false;
  let closeFailed = false;

  const closePromise = new Promise<void>((resolve) => {
    server.close((err?: Error) => {
      if (err) {
        closeFailed = true;
        log(`Error while closing HTTP server: ${err.message}`);
      }
      resolve();
    });
  });

  let timer: ReturnType<typeof setTimeout> | undefined;
  const timeoutPromise = new Promise<void>((resolve) => {
    timer = setTimeout(() => {
      timedOut = true;
      resolve();
    }, timeoutMs);
    // Do not keep the event loop alive solely for the timeout.
    if (typeof timer.unref === "function") {
      timer.unref();
    }
  });

  await Promise.race([closePromise, timeoutPromise]);
  clearTimeout(timer);

  if (timedOut) {
    log(`Graceful shutdown timed out after ${timeoutMs}ms, forcing exit.`);
  } else {
    log("HTTP server closed, disconnecting Prisma...");
  }

  try {
    await prismaClient.$disconnect();
    log("Prisma disconnected.");
  } catch (err) {
    const message = err instanceof Error ? err.message : String(err);
    log(`Error while disconnecting Prisma: ${message}`);
  }

  const code = timedOut || closeFailed ? 1 : 0;
  log(`Graceful shutdown complete, exiting with code ${code}.`);
  exit(code);
}
