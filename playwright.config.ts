import { defineConfig, devices } from "@playwright/test";
import { readFileSync } from "fs";
import { resolve } from "path";

// 仅在显式 live 模式下读取 .env（API keys 等），mock / 默认模式零加载
if (process.env.TEST_MODE === "live") {
  try {
    const envPath = resolve(__dirname, ".env");
    const envContent = readFileSync(envPath, "utf-8");
    for (const line of envContent.split("\n")) {
      const trimmed = line.trim();
      if (!trimmed || trimmed.startsWith("#")) continue;
      const eqIdx = trimmed.indexOf("=");
      if (eqIdx < 0) continue;
      const key = trimmed.slice(0, eqIdx).trim();
      const val = trimmed.slice(eqIdx + 1).trim();
      if (!process.env[key]) process.env[key] = val;
    }
  } catch {
    // .env not found — live tests will be skipped or fail gracefully
  }
}

// 跑在 Vite dev server 上,Tauri command 在浏览器里被 shim 拦截。
// 这样 e2e 不需要打 .app,也不需要 webdriver,跑得快又稳。
//
// Playwright 1.60 的 devices["Desktop Chrome"] 把 userAgent **冻结成
// Windows NT**(与宿主无关)。e2e 模拟的是「本机 WebView 里跑 app」,
// 而 runShellPolicy.ts::detectOsFlavor / platform.ts 的平台检测走 UA
// 分支 —— Windows UA 会把页面误判成 windows flavor(macOS 宿主上
// ⌘ 系热键全变成 Ctrl+Shift chord,热键 spec 全灭,2026-08-24 发现)。
// 按宿主覆盖设备 UA:macOS / Linux 用宿主形态;Windows runner 上
// 设备 UA 本来就是 Windows,无需覆盖(win32 → undefined)。
// UA 里的 Chrome 版本号(148.x)无需跟进 Playwright 升级 —— 它只是
// 给 platform 检测一个「像真的」的宿主 UA,版本字段不参与任何判定,
// 仅平台段(Macintosh / X11 / Windows NT)有意义。
const MACOS_UA =
  "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/148.0.7778.96 Safari/537.36";
const HOST_UA: Record<string, string> = {
  darwin: MACOS_UA,
  // Linux CI emulates the macOS WebView flavor (matching helpers/hotkey.ts::appChord
  // and src/lib/platform.ts::isWindowsHost) so hotkey & macOS update E2E specs align.
  linux: MACOS_UA,
};
const hostUa = HOST_UA[process.platform];

// 端口由 scripts/playwright-with-port.mjs 在父进程分配一次;runner 与
// 所有 test worker 继承同一个值,避免各自加载配置时分配到不同端口。
const port = process.env.PLAYWRIGHT_E2E_PORT;
if (!port) {
  throw new Error(
    "PLAYWRIGHT_E2E_PORT 未设置;请经 npm run test:e2e / test:e2e:live / test:e2e:throttled 启动",
  );
}
const baseURL = `http://127.0.0.1:${port}`;

export default defineConfig({
  testDir: "./tests/e2e",
  testMatch: /.*\.spec\.ts/,
  fullyParallel: false, // 进程内共享本轮回环 server,串行更稳
  forbidOnly: !!process.env.CI,
  retries: process.env.CI ? 2 : 0,
  workers: 1,
  reporter: process.env.CI ? "github" : "list",
  use: {
    baseURL,
    trace: "retain-on-failure",
    actionTimeout: 10_000,
  },
  projects: [
    {
      name: "chromium",
      use: {
        ...devices["Desktop Chrome"],
        // 见文件头注释:按宿主覆盖设备冻结的 Windows UA(Windows runner 不覆盖)
        ...(hostUa ? { userAgent: hostUa } : {}),
        // E2E-16 uses navigator.clipboard.writeText + OS paste shortcut.
        // Desktop Chrome device doesn't auto-grant clipboard in every
        // Playwright version — explicit grant avoids silent failure
        // where writeText rejects, paste event fires with empty
        // clipboardData, handlePaste short-circuits, write_to_shell
        // never gets called, and the test fails with "Received: ''".
        permissions: ["clipboard-read", "clipboard-write"],
      },
    },
  ],
  ...(process.env.PLAYWRIGHT_E2E_SERVER_READY === "1"
    ? {}
    : {
        webServer: {
          command: `npm run dev -- --port ${port} --host 127.0.0.1`,
          url: baseURL,
          // 永不复用:其他 checkout 的 server 会让 e2e 测错代码;端口竞争时
          // Vite strictPort 会明确失败,而不是静默换端口或测到别人的页面。
          reuseExistingServer: false,
          timeout: 60_000,
        },
      }),
});
