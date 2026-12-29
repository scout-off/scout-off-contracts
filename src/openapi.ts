import { readFileSync } from "fs";
import path from "path";
import yaml from "js-yaml";

/**
 * docs/openapi.yaml is the source of truth for the auth API contract. It is
 * resolved relative to this module so it works from both src/ (ts-node, jest)
 * and dist/ (compiled), which sit at the same depth under the project root.
 */
export const OPENAPI_PATH = path.resolve(__dirname, "../docs/openapi.yaml");

let cached: unknown;

/** Parse the OpenAPI document once and reuse it for later requests. */
export function loadOpenApiDocument(): unknown {
  if (cached === undefined) {
    cached = yaml.load(readFileSync(OPENAPI_PATH, "utf8"));
  }
  return cached;
}
