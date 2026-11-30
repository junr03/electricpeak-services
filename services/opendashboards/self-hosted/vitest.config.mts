import { defineConfig } from "vitest/config";
import { fileURLToPath } from "node:url";

export default defineConfig({
  resolve: { alias: {
    "@": fileURLToPath(new URL("../", import.meta.url)),
    "server-only": fileURLToPath(new URL("../tests/stubs/server-only.ts", import.meta.url)),
  } },
  // These transport/privacy tests use local HTTP fixtures and need no database.
  test: { include: ["self-hosted/*.test.ts", "tests/dashboard-provenance.test.ts", "tests/interpreter-sources-route.test.ts", "tests/inference-performance.test.ts", "tests/inference-models.test.ts", "tests/inference-routing.test.ts", "tests/chatgpt-*.test.ts", "tests/claude-*.test.ts"] },
});
