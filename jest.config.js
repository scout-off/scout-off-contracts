module.exports = {
  preset: "ts-jest",
  testEnvironment: "node",
  testMatch: ["**/*.test.ts", "<rootDir>/scripts/__tests__/**/*.test.js"],
  roots: ["<rootDir>/tests", "<rootDir>/src"],
  setupFiles: ["<rootDir>/tests/setupEnv.ts"],
  transform: {
    "^.+\\.tsx?$": "ts-jest"
  },
  globals: {
    "ts-jest": {
      tsconfig: {
        strict: true,
        esModuleInterop: true,
        moduleResolution: "node",
        skipLibCheck: true,
      }
    }
  },
  testPathIgnorePatterns: [
    "/node_modules/",
    "<rootDir>/e2e/"
  ]
};
