/// <reference types="vitest" />
import { defineConfig } from "vitest/config";
import react from "@vitejs/plugin-react";

// Coverage-only variant of vitest.config.ts — emits JSON so we can analyse
// per-file branch coverage programmatically. Ignored by `npm test` (which
// uses the default vitest.config.ts).
export default defineConfig({
  plugins: [react()],
  test: {
    environment: "jsdom",
    globals: true,
    setupFiles: ["./src/test/setup.ts"],
    exclude: ["node_modules", "dist", "src-tauri", "tests/e2e/**", "scripts/**"],
    coverage: {
      provider: "v8",
      reporter: ["json"],
      include: ["src/lib/**/*.ts", "src/components/**/*.tsx"],
      exclude: ["**/*.test.ts", "**/__tests__/**"],
    },
  },
});
