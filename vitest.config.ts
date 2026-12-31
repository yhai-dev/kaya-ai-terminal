/// <reference types="vitest" />
import { defineConfig } from "vitest/config";
import react from "@vitejs/plugin-react";

// Vitest config — separate from vite.config.ts because:
//  - Vite config has Tauri-specific server tweaks that don't apply to tests
//  - We want jsdom env, setup file, and coverage settings cleanly scoped
export default defineConfig({
  envDir: false,
  plugins: [react()],
  test: {
    environment: "jsdom",
    globals: true,
    setupFiles: ["./src/test/setup.ts"],
    // e2e tests live under tests/e2e and run via Playwright, not Vitest.
    // `.claude/worktrees/` is excluded because concurrent agent
    // worktrees can have stale source files (older versions of the
    // same test) — without this exclusion, vitest picks them up via
    // symlink resolution and double-runs each test file from both
    // the main checkout and each worktree, masking real failures
    // with `sendLlmEvent: no listener registered` errors when the
    // captured handler is shared across test files.
    exclude: [
      "node_modules",
      "dist",
      "src-tauri",
      // Rust 构建目录与受控 P3 worker 的离线 cargo-home 缓存（含上游 crate 附带的非产品 *.test.ts）。
      "target/**",
      "tests/e2e/**",
      ".claude/worktrees/**",
      // `.worktrees/**`(git worktree add 的手动 worktree,非 EnterWorktree
      // 的 .claude/worktrees)同理 —— 2026-07-19 实测 .worktrees/v1.1.8-
      // permission-audit 里的旧版 Terminal.test.tsx 被 vitest 拾取,236 个
      // 假失败淹没了主 checkout 的真实结果。
      ".worktrees/**",
      // 设计 / review 留底不属于可执行产品测试。
      ".superpowers/**",
      // scripts/ 下的 *.test.mjs 是 node --test 测试(node 内置 runner,
      // 与 fetch-agent-docs 抓取脚本同目录;2026-10-03 fetch-litellm-vision),
      // vitest 拾取会按 vitest API 解析而失败。
      "scripts/**",
      // tests/live/scenarios/ 下的 *.test.mjs 同为 node --test 验收测试
      // (Task 5 evidence 契约 + 页面 tripwire;node:test + node:fs,不走
      // jsdom/vitest API)。
      "tests/live/**",
    ],
    coverage: {
      provider: "v8",
      reporter: ["text", "html"],
      // Include src/App.tsx explicitly — it sits outside src/lib/** and
      // src/components/** so the default include wouldn't pick it up.
      // The window-level keydown hotkey handler lives here, and was
      // historically excluded from coverage (round-77 TDD).
      include: [
        "src/App.tsx",
        "src/lib/**/*.ts",
        "src/components/**/*.tsx",
      ],
      exclude: ["**/*.test.ts", "**/__tests__/**"],
    },
  },
});
