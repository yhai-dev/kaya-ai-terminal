import { readFileSync as realReadFileSync } from "fs";
import { resolve } from "path";
import ts from "typescript";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

type ResolvedConfig = {
  use: { baseURL: string };
  webServer?: {
    command: string;
    url: string;
    reuseExistingServer: boolean;
  };
};

describe("Playwright dev server 与环境隔离", () => {
  const savedEnv: Record<string, string | undefined> = {};

  beforeEach(() => {
    vi.resetModules();
    for (const key of [
      "PLAYWRIGHT_E2E_PORT",
      "PLAYWRIGHT_E2E_SERVER_READY",
      "TEST_MODE",
      "DUMMY_PLAYWRIGHT_KEY",
      "PRESET_PLAYWRIGHT_KEY",
    ]) {
      savedEnv[key] = process.env[key];
    }
    process.env.PLAYWRIGHT_E2E_PORT = "41234";
    delete process.env.PLAYWRIGHT_E2E_SERVER_READY;
    delete process.env.TEST_MODE;
    delete process.env.DUMMY_PLAYWRIGHT_KEY;
    delete process.env.PRESET_PLAYWRIGHT_KEY;
  });

  afterEach(() => {
    vi.doUnmock("fs");
    vi.restoreAllMocks();
    for (const [key, value] of Object.entries(savedEnv)) {
      if (value === undefined) delete process.env[key];
      else process.env[key] = value;
    }
  });

  it("整轮复用入口分配的端口且不复用既有 server", async () => {
    const config = (await import("../../../playwright.config"))
      .default as unknown as ResolvedConfig;

    expect(config.webServer?.reuseExistingServer).toBe(false);
    expect(config.use.baseURL).toBe("http://127.0.0.1:41234");
    expect(config.webServer?.url).toBe(config.use.baseURL);
    expect(config.webServer?.command).toContain("--port 41234");
  });

  it("入口已持有 server 时不再创建第二个 webServer", async () => {
    process.env.PLAYWRIGHT_E2E_SERVER_READY = "1";
    const config = (await import("../../../playwright.config"))
      .default as unknown as ResolvedConfig;
    expect(config.webServer).toBeUndefined();
    expect(config.use.baseURL).toBe("http://127.0.0.1:41234");
  });

  it("绕过入口而未注入端口时明确失败", async () => {
    delete process.env.PLAYWRIGHT_E2E_PORT;
    await expect(import("../../../playwright.config")).rejects.toThrow(
      "PLAYWRIGHT_E2E_PORT",
    );
  });

  it("未设 TEST_MODE 与 TEST_MODE=mock 时零读取 .env 且不注入假键，仅 TEST_MODE=live 读取并补齐未设键", async () => {
    const readFileSyncSpy = vi.fn((filePath: Parameters<typeof realReadFileSync>[0], encoding?: unknown) => {
      if (typeof filePath === "string" && /(?:^|[/\\])\.env$/.test(filePath)) {
        return "DUMMY_PLAYWRIGHT_KEY=dummy-from-env\nPRESET_PLAYWRIGHT_KEY=overwrite-attempt\n";
      }
      return realReadFileSync(filePath, encoding as never);
    });
    vi.doMock("fs", async (importOriginal) => {
      const actual = await importOriginal<typeof import("fs")>();
      return {
        ...actual,
        readFileSync: readFileSyncSpy,
        default: { ...actual, readFileSync: readFileSyncSpy },
      };
    });

    for (const mode of [undefined, "mock"]) {
      vi.resetModules();
      readFileSyncSpy.mockClear();
      delete process.env.DUMMY_PLAYWRIGHT_KEY;
      if (mode === undefined) delete process.env.TEST_MODE;
      else process.env.TEST_MODE = mode;
      await import("../../../playwright.config");
      expect(readFileSyncSpy).toHaveBeenCalledTimes(0);
      expect(process.env.DUMMY_PLAYWRIGHT_KEY).toBeUndefined();
    }

    vi.resetModules();
    readFileSyncSpy.mockClear();
    process.env.TEST_MODE = "live";
    process.env.PRESET_PLAYWRIGHT_KEY = "already-set";
    await import("../../../playwright.config");
    expect(readFileSyncSpy).toHaveBeenCalledTimes(1);
    expect(String(readFileSyncSpy.mock.calls[0]?.[0])).toMatch(/[/\\]\.env$/);
    expect(process.env.DUMMY_PLAYWRIGHT_KEY).toBe("dummy-from-env");
    expect(process.env.PRESET_PLAYWRIGHT_KEY).toBe("already-set");
  });

  it("vitest.config.ts 禁用 envDir 且 chat-live.spec.ts 在非 live 时不读取 .env", () => {
    const vitestConfigPath = resolve(__dirname, "../../../vitest.config.ts");
    const vitestSource = realReadFileSync(vitestConfigPath, "utf8");
    const vitestTree = ts.createSourceFile(vitestConfigPath, vitestSource, ts.ScriptTarget.Latest, true);
    let envDirIsFalse = false;
    function visitVitest(node: ts.Node) {
      if (
        ts.isCallExpression(node) &&
        node.expression.getText(vitestTree) === "defineConfig" &&
        node.arguments[0] &&
        ts.isObjectLiteralExpression(node.arguments[0])
      ) {
        const prop = node.arguments[0].properties.find(
          (p): p is ts.PropertyAssignment =>
            ts.isPropertyAssignment(p) &&
            ts.isIdentifier(p.name) &&
            p.name.text === "envDir",
        );
        envDirIsFalse = prop?.initializer.kind === ts.SyntaxKind.FalseKeyword;
      }
      ts.forEachChild(node, visitVitest);
    }
    visitVitest(vitestTree);
    expect(envDirIsFalse).toBe(true);

    const specPath = resolve(__dirname, "../../../tests/e2e/chat-live.spec.ts");
    const source = realReadFileSync(specPath, "utf8");
    const tree = ts.createSourceFile(specPath, source, ts.ScriptTarget.Latest, true);

    const declPositions = new Map<string, number>();
    let fileEnvInit = "";
    let envOrBody = "";

    function visit(node: ts.Node) {
      if (ts.isVariableDeclaration(node) && ts.isIdentifier(node.name)) {
        declPositions.set(node.name.text, node.getStart(tree));
        if (node.name.text === "fileEnv" && node.initializer) {
          fileEnvInit = node.initializer.getText(tree);
        }
      }
      if (ts.isFunctionDeclaration(node) && node.name?.text === "envOr" && node.body) {
        envOrBody = node.body.getText(tree);
      }
      ts.forEachChild(node, visit);
    }
    visit(tree);

    const flagPos = declPositions.get("integrationFlag");
    const fileEnvPos = declPositions.get("fileEnv");
    expect(flagPos).toBeTypeOf("number");
    expect(fileEnvPos).toBeTypeOf("number");
    expect(flagPos!).toBeLessThan(fileEnvPos!);
    expect(fileEnvInit).toMatch(/^\s*integrationFlag\s*\?\s*loadEnvFile\(\)\s*:\s*\{\s*\}\s*$/);
    expect(envOrBody).toMatch(/if\s*\(\s*!integrationFlag\s*\)\s*return\s+fallback/);
  });
});
