import type { Request } from "express";

// tests/setupEnv.ts mocks ../src/logger, so load the real implementation.
const { generateRequestId } = jest.requireActual<
  typeof import("../src/logger")
>("../src/logger");

const UUID_PATTERN =
  /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/;

function reqWithId(id: string | string[] | undefined): Request {
  return { headers: { "x-request-id": id } } as unknown as Request;
}

describe("generateRequestId", () => {
  it("reuses a well-formed client request id", () => {
    expect(generateRequestId(reqWithId("abc-123_DEF.456"))).toBe(
      "abc-123_DEF.456",
    );
  });

  it("reuses an id of exactly 64 characters", () => {
    const id = "a".repeat(64);
    expect(generateRequestId(reqWithId(id))).toBe(id);
  });

  it("replaces a 65-character id", () => {
    const id = "a".repeat(65);
    const result = generateRequestId(reqWithId(id));
    expect(result).not.toBe(id);
    expect(result).toMatch(UUID_PATTERN);
  });

  it("replaces an id containing a newline", () => {
    const id = "abc\nforged log line";
    const result = generateRequestId(reqWithId(id));
    expect(result).not.toContain("\n");
    expect(result).toMatch(UUID_PATTERN);
  });

  it("replaces a duplicated (array) header", () => {
    const result = generateRequestId(reqWithId(["abc", "def"]));
    expect(result).toMatch(UUID_PATTERN);
  });

  it("generates an id when the header is missing or empty", () => {
    expect(generateRequestId(reqWithId(undefined))).toMatch(UUID_PATTERN);
    expect(generateRequestId(reqWithId(""))).toMatch(UUID_PATTERN);
    expect(generateRequestId()).toMatch(UUID_PATTERN);
  });
});
