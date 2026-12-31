import { runChild } from "./child-lifecycle.mjs";
import { createServer as createHttpServer } from "node:http";
import { fileURLToPath, pathToFileURL } from "node:url";

const mockEnvAllowlist = new Set([
  "PATH", "HOME", "USER", "LOGNAME", "SHELL", "TERM", "LANG", "TZ", "TMPDIR", "TEMP", "TMP",
  "XDG_CACHE_HOME", "XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_RUNTIME_DIR", "XDG_STATE_HOME",
  "CI", "NO_COLOR", "FORCE_COLOR", "COLORTERM",
  "SYSTEMROOT", "WINDIR", "COMSPEC", "PATHEXT", "OS", "USERPROFILE", "HOMEDRIVE", "HOMEPATH",
  "APPDATA", "LOCALAPPDATA", "PROGRAMFILES", "PROGRAMFILES(X86)", "PROGRAMDATA",
  "NUMBER_OF_PROCESSORS", "PROCESSOR_ARCHITECTURE",
  "CARGO_HOME", "CARGO_TARGET_DIR", "RUSTUP_HOME", "RUSTUP_TOOLCHAIN", "RUSTC", "CARGO", "RUSTFLAGS",
  "CC", "CXX", "AR", "SDKROOT", "MACOSX_DEPLOYMENT_TARGET", "DEVELOPER_DIR",
  "PKG_CONFIG_PATH", "LIBRARY_PATH", "CPATH", "DYLD_FALLBACK_LIBRARY_PATH",
  "PLAYWRIGHT_BROWSERS_PATH", "PLAYWRIGHT_SKIP_BROWSER_DOWNLOAD", "DISPLAY", "WAYLAND_DISPLAY",
]);

function mockCheckEnv(source = process.env, extra = []) {
  const allowed = new Set([...mockEnvAllowlist, ...extra.map((key) => String(key).toUpperCase())]);
  const env = {};
  for (const [key, value] of Object.entries(source)) {
    if (value === undefined) continue;
    const upper = key.toUpperCase();
    if (allowed.has(upper) || /^LC_[A-Z0-9_]+$/.test(upper)) {
      env[key] = value;
    }
  }
  env.TEST_MODE = "mock";
  env.CARGO_NET_OFFLINE = "true";
  return env;
}

const defaultCliPath = fileURLToPath(
  new URL("../node_modules/@playwright/test/cli.js", import.meta.url),
);

export function e2eChildEnv(env = process.env, port) {
  const base = env.TEST_MODE === "live"
    ? { ...env }
    : mockCheckEnv(env, ["YH_E2E_COVERAGE", "YH_E2E_CPU_THROTTLE"]);
  return {
    ...base,
    PLAYWRIGHT_E2E_PORT: String(port),
    PLAYWRIGHT_E2E_SERVER_READY: "1",
  };
}

export async function startE2EServer(options = {}) {
  const createViteServer = options.createServer ?? (await import("vite")).createServer;
  const makeHttpServer = options.createHttpServer ?? createHttpServer;
  const httpServer = makeHttpServer();
  let vite;
  try {
    vite = await createViteServer({
      root: options.root ?? process.cwd(),
      envDir: false,
      ...(options.configFile !== undefined ? { configFile: options.configFile } : {}),
      ...(options.define !== undefined ? { define: options.define } : {}),
      server: {
        middlewareMode: { server: httpServer },
        hmr: { server: httpServer },
      },
    });
    httpServer.on("request", vite.middlewares);
    await new Promise((resolve, reject) => {
      httpServer.once("error", reject);
      httpServer.listen(0, "127.0.0.1", resolve);
    });
  } catch (error) {
    try {
      await vite?.close();
    } finally {
      httpServer.close();
    }
    throw error;
  }
  const address = httpServer.address();
  if (!address || typeof address === "string") {
    try {
      await vite.close();
    } finally {
      httpServer.close();
    }
    throw new Error("无法取得 e2e Vite server 的实际端口");
  }
  let closePromise;
  return {
    port: address.port,
    origin: `http://127.0.0.1:${address.port}`,
    close() {
      closePromise ??= (async () => {
        try {
          await vite.close();
        } finally {
          await new Promise((resolve) => httpServer.close(resolve));
        }
      })();
      return closePromise;
    },
  };
}

export async function runPlaywright(args, options = {}) {
  const cliPath = options.cliPath ?? defaultCliPath;
  const env = options.env ?? process.env;
  const startServer = options.startServer ?? startE2EServer;
  const server = await startServer();
  let closing;
  const close = () => closing ??= server.close();
  try {
    return await runChild(process.execPath, [cliPath, "test", ...args], {
      ...options,
      onStop: close,
      spawnOptions: {
        stdio: "inherit",
        env: e2eChildEnv(env, server.port),
      },
    });
  } finally {
    await close();
  }
}

if (
  process.argv[1] &&
  import.meta.url === pathToFileURL(process.argv[1]).href
) {
  try {
    process.exitCode = await runPlaywright(process.argv.slice(2));
  } catch (error) {
    console.error(error instanceof Error ? error.message : error);
    process.exitCode = 1;
  }
}
