import { Prisma, PrismaClient } from "@prisma/client";
import { dbQueryDuration } from "./metrics";

// Bounded label values for db_query_duration_seconds. Raw queries have no
// model, and unknown/extension operations are bucketed so cardinality stays
// bounded.
const RAW_MODEL_LABEL = "raw";
const UNKNOWN_ACTION_LABEL = "unknown";

const KNOWN_ACTIONS = new Set([
  "findUnique",
  "findUniqueOrThrow",
  "findFirst",
  "findFirstOrThrow",
  "findMany",
  "create",
  "createMany",
  "createManyAndReturn",
  "update",
  "updateMany",
  "updateManyAndReturn",
  "upsert",
  "delete",
  "deleteMany",
  "aggregate",
  "groupBy",
  "count",
  "findRaw",
  "aggregateRaw",
  "runCommandRaw",
  "executeRaw",
  "queryRaw",
]);

function modelLabel(model: string | undefined): string {
  return model && model.length > 0 ? model : RAW_MODEL_LABEL;
}

function actionLabel(action: string | undefined): string {
  return action && KNOWN_ACTIONS.has(action) ? action : UNKNOWN_ACTION_LABEL;
}

// Prisma client extension that captures query duration metrics.
// Replaces the deprecated `$use` middleware, which is removed in Prisma 6.
const queryMetricsExtension = Prisma.defineExtension({
  name: "query-metrics",
  query: {
    $allOperations({ model, operation, args, query }) {
      const labels = {
        model: modelLabel(model),
        action: actionLabel(operation),
      };

      const start = process.hrtime.bigint();

      return query(args).finally(() => {
        const end = process.hrtime.bigint();
        const durationSeconds = Number(end - start) / 1e9;

    // Raw queries ($queryRaw, e.g. /readyz) have no model.
    dbQueryDuration.labels(model ?? "raw", action).observe(durationSeconds);
  }
});

// Single shared Prisma client instance used across the entire application.
// Avoids connection-pool exhaustion from multiple `new PrismaClient()` calls.
export const prisma = new PrismaClient().$extends(queryMetricsExtension);

export type ExtendedPrismaClient = typeof prisma;
