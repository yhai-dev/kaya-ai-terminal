// Vitest global setup — runs once before every test file.
// Mocks Tauri's IPC + event bridges so frontend code can be exercised in
// jsdom without a real native runtime.
import { webcrypto } from "node:crypto";
import "@testing-library/jest-dom/vitest";
import { afterEach, beforeEach, vi } from "vitest";
import { cleanup } from "@testing-library/react";

// Vitest `--pool=vmForks`（`npm run test:fast` / CI `tiered-verify` 使用）在
// Node vm.Context 中初始化 jsdom 时，`window.crypto` 可能缺失 WebCrypto
// `subtle` 实现；将其回填至 `node:crypto` 的 `webcrypto`，保证 `vmForks`
// 与标准 `forks` 池行为完全一致。
if (!globalThis.crypto) {
  Object.defineProperty(globalThis, "crypto", {
    value: webcrypto,
    configurable: true,
  });
} else if (!globalThis.crypto.subtle) {
  Object.defineProperty(globalThis.crypto, "subtle", {
    value: webcrypto.subtle,
    configurable: true,
  });
}

// jsdom 没有 canvas renderer。显式返回不可用，让 xterm 使用其 Node
// 颜色解析回退；图像/像素用例须提供自己的 context，不伪造渲染结果，
// 也不吞 console.error（jsdom 默认 getContext 会额外打印未实现错误）。
HTMLCanvasElement.prototype.getContext =
  (() => null) as typeof HTMLCanvasElement.prototype.getContext;

// P2-2 修复配套:STAGING 现在纯靠 VITE_YUNHOU_ENV 判定(去掉了 DEV fallback)。
// 必须在任何 vi.importActual(包括各测试文件 vi.mock("../../lib/tauri", …)
// 里的 importActual)之前 stub,否则 tauri.ts 模块作用域的 STAGING const 会
// 被锁定为 false,vi.mock 后续 export.STAGING=true 覆盖不到 authOpenConsole
// 等闭包内已绑定的常量。vitest 的 setup 文件早于所有测试文件的 mock factory
// 执行,放这里能让所有测试拿到 STAGING=true(对齐原 DEV fallback 行为)。
// 个别测试需要 staging=false 时,在该测试里 vi.stubEnv + vi.resetModules 即可。
vi.stubEnv("VITE_YUNHOU_ENV", "staging");

// — react-i18next mock (round-60, Phase 6) —
// LocaleProvider exists and i18next is initialized in production, but jsdom
// tests don't run LocaleProvider — they import useTranslation directly from
// components and call t("..."). Without a working t(), tests render the
// raw key (e.g. "composer.send") instead of the translated value ("发送"),
// and any assertion checking Chinese text fails.
//
// Strategy: stub useTranslation to load the zh-CN catalog from the JSON
// files via fs.readFileSync and walk dot-separated keys. English tests
// can call `setTestLocale("en")` (see helper below) and the same t() will
// resolve from the en catalog instead. This mirrors what the real
// i18next+Fetch backend does at runtime without requiring the fetch backend
// to be wired up in jsdom.
import { readFileSync } from "node:fs";
import { resolve } from "node:path";

const CATALOG_DIR = resolve(__dirname, "../../public/locales");

type Catalog = Record<string, unknown>;

function loadCatalog(locale: string, namespace: string): Catalog {
  const path = resolve(CATALOG_DIR, locale, `${namespace}.json`);
  try {
    return JSON.parse(readFileSync(path, "utf8")) as Catalog;
  } catch {
    return {};
  }
}

function walkKey(obj: Catalog, key: string): unknown {
  return key.split(".").reduce<unknown>((acc, seg) => {
    if (acc && typeof acc === "object" && seg in (acc as Catalog)) {
      return (acc as Catalog)[seg];
    }
    return undefined;
  }, obj);
}

// Current test locale — Chinese by default (matches production default and
// existing test assertions). Individual tests can flip to "en" via
// `setTestLocale("en")` exported below.
let currentTestLocale: "zh-CN" | "en" = "zh-CN";

export function setTestLocale(locale: "zh-CN" | "en"): void {
  currentTestLocale = locale;
}

export function getTestLocale(): "zh-CN" | "en" {
  return currentTestLocale;
}

function makeT(defaultNs: string) {
  return (key: string, opts?: Record<string, unknown>): string => {
    // Multi-namespace: t("errors:reconnect.success") — strip the prefix and
    // route the lookup into the named namespace, mirroring real i18next
    // behavior when `useTranslation(["a", "b"])` is requested.
    let ns = defaultNs;
    let lookup = key;
    if (key.includes(":")) {
      const [prefix, ...rest] = key.split(":");
      ns = prefix!;
      lookup = rest.join(":");
    }
    const cat = loadCatalog(currentTestLocale, ns);
    const pluralKey = typeof opts?.count === "number"
      ? `${lookup}_${opts.count === 1 ? "one" : "other"}`
      : lookup;
    let v = walkKey(cat, pluralKey);
    if (typeof v !== "string" && pluralKey !== lookup) {
      v = walkKey(cat, lookup);
    }
    if (typeof v !== "string") {
      const fb = loadCatalog("zh-CN", ns);
      v = walkKey(fb, lookup);
    }
    if (typeof v !== "string") return key;
    if (!opts) return v;
    return v.replace(/\{\{(\w+)\}\}/g, (_, name) =>
      opts[name] !== undefined ? String(opts[name]) : `{{${name}}}`,
    );
  };
}

/**
 * 生产 i18next 实例的 defaultNS(见 `src/lib/i18n.ts`:`defaultNS: "common"`)。
 *
 * mock 必须按**生产**的语义判存在性 —— 否则测试绿、生产不显示
 * (2026-11-06 fix round 2:键在 `chat`,而生产 defaultNS 是 `common`)。
 */
const I18N_DEFAULT_NS = "common";

/**
 * 真实 i18next 的 `i18n.exists(key, options)` 语义:
 *
 * - 命名空间 = `options.ns`(字符串或数组);**没给就用 defaultNS**
 *   (生产是 `common`)—— `useTranslation("chat")` 的命名空间**不影响**
 *   `i18n.exists`(`i18n` 是全局实例,不是 hook 的绑定命名空间);
 * - 键里的 `ns:` 前缀**优先**(真实 i18next 的 nsSeparator,默认 ':');
 * - `options` 也可以直接是命名空间字符串。
 */
function i18nExists(
  key: string,
  options?: string | { ns?: string | string[] },
): boolean {
  let namespaces: string[];
  if (typeof options === "string") {
    namespaces = [options];
  } else if (options?.ns) {
    namespaces = Array.isArray(options.ns) ? options.ns : [options.ns];
  } else {
    namespaces = [I18N_DEFAULT_NS];
  }
  let lookup = key;
  const separator = key.indexOf(":");
  if (separator > -1) {
    // 真实 i18next:nsSeparator(':') !== keySeparator('.') → 前缀总是被当作
    // 命名空间剥掉(未知命名空间 → 查不到 → false,与生产一致)。
    namespaces = [key.slice(0, separator)];
    lookup = key.slice(separator + 1);
  }
  return namespaces.some(
    (namespace) =>
      typeof walkKey(loadCatalog(currentTestLocale, namespace), lookup) ===
      "string",
  );
}

vi.mock("react-i18next", () => ({
  useTranslation: (namespace: string | string[]) => {
    const ns = Array.isArray(namespace) ? namespace[0]! : (namespace ?? "common");
    return {
      t: makeT(ns),
      // 真实 i18next 的 `i18n.exists(key, options)`:命名空间取 options.ns,
      // **没给就用 defaultNS(生产是 common)**;`ns:` 前缀优先。
      // 旧 mock 用 hook 的命名空间判断 → 键在 chat 时测试绿、生产不显示。
      i18n: {
        language: currentTestLocale,
        exists: i18nExists,
      },
    };
  },
  Trans: ({ children }: { children: React.ReactNode }) => children,
  // i18next.use() 要求 module.type 必须存在(round-65 e2e regression 2026-07-05
  // 起 i18n.ts 加了 `.use(initReactI18next)`,如果 mock 返回空函数 i18next
  // 会抛 "You are passing a wrong module!")。真实 initReactI18next 是
  // `{ type: '3rdParty', init(instance) {} }`,mock 形状必须一致。
  initReactI18next: { type: "3rdParty", init: () => {} },
}));

// — i18next default-export mock (round-90) —
// LocaleProvider is mocked to a passthrough in App tests, so initI18n
// never runs. Modules that import `i18n` directly from "i18next" (e.g.
// src/lib/tabCloseConfirm.ts) need a default export that exposes a
// working t() — same catalog-walking logic as the useTranslation mock
// above, but available globally for non-React code paths.
vi.mock("i18next", () => {
  type Catalog = Record<string, unknown>;
  const cat = (locale: string, ns: string): Catalog => {
    try {
      return JSON.parse(
        readFileSync(resolve(CATALOG_DIR, locale, `${ns}.json`), "utf8"),
      ) as Catalog;
    } catch {
      return {};
    }
  };
  const walk = (obj: Catalog, key: string): unknown =>
    key.split(".").reduce<unknown>((acc, seg) => {
      if (acc && typeof acc === "object" && seg in (acc as Catalog)) {
        return (acc as Catalog)[seg];
      }
      return undefined;
    }, obj);
  const t = (key: string, opts?: Record<string, unknown>): string => {
    let ns = "common";
    let lookup = key;
    if (key.includes(":")) {
      const [prefix, ...rest] = key.split(":");
      ns = prefix!;
      lookup = rest.join(":");
    }
    const c = cat(currentTestLocale, ns);
    let v = walk(c, lookup);
    if (typeof v !== "string") {
      const fb = cat("zh-CN", ns);
      v = walk(fb, lookup);
    }
    if (typeof v !== "string") return key;
    if (!opts) return v;
    return v.replace(/\{\{(\w+)\}\}/g, (_, name) =>
      opts[name] !== undefined ? String(opts[name]) : `{{${name}}}`,
    );
  };
  // Mutable language state so changeLanguage() can update it for
  // LocaleProvider's "syncs i18next language" test.
  //
  // P1 task5 (2026-08-16): 初始值固定 "zh-CN",不再读 currentTestLocale。
  // 该 factory 可能在 setup.ts 自身的 hoisted-import 阶段就被触发
  // (setup.ts → llmEventListener → controlGrants → i18next),彼时
  // `let currentTestLocale` 还在 TDZ,读取即 ReferenceError,全量套件
  // 起不来。factory 每次只在测试文件加载期跑一次,此刻 currentTestLocale
  // 必然是初始值 "zh-CN"(beforeEach 才重置、changeLanguage 走 setter),
  // 所以字面量与原读取行为完全等价。
  const state: { lng: string } = { lng: "zh-CN" };
  const i18n = {
    t: (key: string, opts?: Record<string, unknown>) => {
      // t() always uses currentTestLocale (not state.lng) so the catalog
      // lookup matches the test's beforeEach reset. The LocaleProvider
      // test only inspects `i18next.language`, not what t() returns.
      return t(key, opts);
    },
    get language() {
      return state.lng;
    },
    set language(v: string) {
      state.lng = v;
    },
    isInitialized: true,
    changeLanguage: (lng: string) => {
      state.lng = lng;
      currentTestLocale = (lng === "en" || lng === "zh-CN" ? lng : "zh-CN") as
        | "zh-CN"
        | "en";
      return Promise.resolve();
    },
    // Methods used by i18n.ts during init — not exercised in tests but
    // 必须存在否则 `i18next.use(...).init(...)` 链式调用会抛
    // "Cannot read properties of undefined (reading 'use')"。
    use: () => ({ use: () => ({ init: () => Promise.resolve() }) }),
  };
  return { default: i18n, ...i18n };
});

beforeEach(() => {
  // Reset to default per-test so test ordering doesn't leak locale state.
  currentTestLocale = "zh-CN";
});

// — toast mock —
// llmEventListener.ts imports toast, and llmEventListener is loaded by
// setup.ts itself (via __resetLlmListenerForTests). Without this mock
// here, llmEventListener would cache the REAL toast module before any
// test file's vi.mock can intercept it. Exports all functions that tests need.
// Uses vi.importActual to get the real implementation for showToast/dismissToast/etc.
// vi.hoisted + a top-level vi.mock is the canonical Vitest pattern: both are
// hoisted above imports, so the mock factory can close over `toastErrorMock`.
// (An earlier IIFE wrapper worked but tripped Vitest's "not at top level"
// deprecation warning, which becomes a hard error in a future version.)
// Declared as a plain const (Vitest forbids `export const` on a hoisted
// binding); the `export { toastErrorMock }` at the bottom re-exports it.
const toastErrorMock = vi.hoisted(() => vi.fn<(msg: string) => void>());
// 2026-09-02:toast.warning 同款 side-channel(SettingsSchedules 表单校验
// 拒绝路径的断言用),行为与 toastErrorMock 完全对称。
const toastWarningMock = vi.hoisted(() => vi.fn<(msg: string) => void>());

vi.mock("../lib/toast", async () => {
  const real = (await vi.importActual("../lib/toast")) as typeof import("../lib/toast");
  // toast.error/warning/info:pass through to real showToast (so v8 coverage
  // tracks the object literal arrow functions),and side-channel toastErrorMock
  // 仅 toast.error 额外记一下给 Toast.test.tsx 验证调用。
  const errorFn = (text: string) => { toastErrorMock(text); real.toast.error(text); };
  const warningFn = (text: string) => { toastWarningMock(text); real.toast.warning(text); };
  const infoFn = (text: string) => { real.toast.info(text); };
  // showToast(kind, text) 直调路径(如 SettingsSchedules 表单校验)同样记录,
  // 与 toast.error/warning 包装保持同一断言入口。
  const showToastFn = (kind: "error" | "warning" | "info", text: string) => {
    if (kind === "error") toastErrorMock(text);
    if (kind === "warning") toastWarningMock(text);
    real.showToast(kind, text);
  };
  return {
    toast: { error: errorFn, warning: warningFn, info: infoFn },
    showToast: showToastFn,
    dismissToast: real.dismissToast,
    clearAllToasts: real.clearAllToasts,
    subscribeToasts: real.subscribeToasts,
  };
});
export { toastErrorMock, toastWarningMock };

// — Tauri invoke / listen mocks —
// Tests can override `invokeMock` per test to assert call shape or return values.
// 返回类型故意 unknown,允许 mockResolvedValueOnce 返回任意 shape。
import { invokeMock } from "./invokeMock";
export { invokeMock } from "./invokeMock";
export const listenMock = vi.fn<
  (event: string, handler: (e: { payload: unknown }) => void) => Promise<() => void>
>(async () => () => {});

vi.mock("@tauri-apps/api/core", async () => ({
  Channel: (await vi.importActual<typeof import("@tauri-apps/api/core")>("@tauri-apps/api/core")).Channel,
  invoke: (cmd: string, args?: unknown) => invokeMock(cmd, args),
}));

vi.mock("@tauri-apps/api/event", () => ({
  listen: (event: string, handler: (e: { payload: unknown }) => void) =>
    listenMock(event, handler),
}));

// — Tauri window API mock (round-76 Cmd+W close-requested) —
// Tests that exercise `installWindowCloseIntercept` need a working
// getCurrentWindow().onCloseRequested.  This default implementation
// returns a no-op unlisten; individual tests can override by importing
// the module and replacing mock impls on the returned window object.
//
// Round-91: `close()` is also exposed (used by App.tsx ⌘W → app close
// path via `requestAppClose`). Default no-op; tests verify the call.
// Round-128/129: `destroy()` exposed — requestAppClose() calls
// window.destroy() directly; the red-X allow path delegates destroy to
// Tauri's onCloseRequested wrapper (round-129 root-cause fix, needs
// core:window:allow-destroy in capabilities).
export const getCurrentWindowMock = vi.fn<() => {
  onCloseRequested: ReturnType<typeof vi.fn>;
  close: ReturnType<typeof vi.fn>;
  destroy: ReturnType<typeof vi.fn>;
}>(() => ({
  // 真实 Tauri API 的 onCloseRequested resolve 出一个 unlisten 函数;
  // mock 也必须返回函数,否则 installWindowCloseIntercept 的 wrapper
  // 调 raw() 时 `raw is not a function`(review 修复后暴露)。
  onCloseRequested: vi.fn(async () => () => {}),
  close: vi.fn(async () => {}),
  destroy: vi.fn(async () => {}),
}));

vi.mock("@tauri-apps/api/window", () => ({
  getCurrentWindow: () => getCurrentWindowMock(),
}));

// Note: round-90c replaced plugin-dialog's `ask()` with a custom
// in-app React modal (src/components/ConfirmDialog.tsx backed by
// src/lib/confirmDialog.ts). Tests that previously used askMock now
// use the confirmDialog singleton directly — see tabCloseConfirm.test.ts
// and App.closeIntercept.test.tsx for the migration pattern.

// — Tauri opener plugin mock (v1.1.7: 外部链接统一出口) —
// 调用 openExternalUrl 的测试可手动覆写 openUrlMock.mockResolvedValueOnce
// 来模拟失败/成功,默认 resolve undefined(IPC 成功返回值)。
export const openUrlMock = vi.fn<(url: string) => Promise<void>>(
  async () => undefined,
);

vi.mock("@tauri-apps/plugin-opener", () => ({
  openUrl: (url: string) => openUrlMock(url),
}));

/**
 * Reset module-level listener caches that survive across tests. The
 * `registerLlmEventListener` idempotency guard (`llmListenUnlisten`
 * module-level var) caches the unlisten fn across calls — fine in
 * production, but in tests a failed assertion that never reaches
 * `unlisten()` leaves the cache populated, and the next test's
 * `register` call returns the cached unlisten without re-invoking
 * `listen()` — so `capturedHandler` stays null and `sendLlmEvent`
 * throws "no listener registered".
 *
 * Tests must call this BEFORE `registerLlmEventListener()`, either in
 * `beforeEach` or at the top of the describe block. Production code
 * paths don't touch this — the cached unlisten survives across the
 * app's lifetime.
 */
import { __resetLlmListenerForTests } from "../lib/llmEventListener";
export function resetLlmListenerCaches(): void {
  __resetLlmListenerForTests();
}

// — crypto.randomUUID polyfill in jsdom is patchy; ensure it exists —
if (!globalThis.crypto) {
  // @ts-expect-error — augmenting global
  globalThis.crypto = {};
}
if (!globalThis.crypto.randomUUID) {
  let n = 0;
  globalThis.crypto.randomUUID = (() =>
    `00000000-0000-0000-0000-${(++n).toString(16).padStart(12, "0")}`) as Crypto["randomUUID"];
}

// — ResizeObserver polyfill (round-90c) —
// jsdom doesn't ship ResizeObserver. ConfirmDialog's shell-pane-center
// effect uses it to re-measure when the splitter drag changes the
// pane's width. Without the polyfill the modal throws on mount and
// any App test that triggers an open confirm dialog times out.
if (typeof globalThis.ResizeObserver === "undefined") {
  globalThis.ResizeObserver = class {
    observe() {}
    unobserve() {}
    disconnect() {}
  } as unknown as typeof ResizeObserver;
}

// — Web Streams polyfill(2026-09-14,vitest vmForks/vmThreads 加速池)—
// VM 上下文的 globalThis 不带 Node 的 Web Streams 全局,eventsource-parser
// (ai-sdk 链,src/lib/llm.ts)顶层直接 new TransformStream → 整套件崩。
// forks 池原生存在这些全局,typeof 守卫下此处是 no-op。
//
// 静态 import 而非 require:setup.ts 是 ESM,`require` 在不同 pool 下未必
// 有定义 —— 装不上就是整套件在 setup 阶段炸掉,比缺件更难查。
import {
  TransformStream as NodeTransformStream,
  ReadableStream as NodeReadableStream,
  WritableStream as NodeWritableStream,
  TextDecoderStream as NodeTextDecoderStream,
} from "node:stream/web";

if (typeof globalThis.TransformStream === "undefined") {
  // node:stream/web 与 lib.dom 的泛型签名不完全同构,按 ResizeObserver
  // 同款 as unknown 强转(运行时对象就是同一份 Web Streams 实现)。
  globalThis.TransformStream =
    NodeTransformStream as unknown as typeof TransformStream;
  globalThis.ReadableStream =
    NodeReadableStream as unknown as typeof ReadableStream;
  globalThis.WritableStream =
    NodeWritableStream as unknown as typeof WritableStream;
}

// — TextDecoderStream 单独补齐(2026-11-11)——
// 上一段的守卫只覆盖 TransformStream / ReadableStream / WritableStream。
// `ai` SDK 的 SSE 解析链(@ai-sdk/provider-utils 的
// `stream.pipeThrough(new TextDecoderStream())`)是**另一个**全局 ——
// jsdom + vmForks 上下文里 TextDecoderStream 恒为 undefined,于是真实
// SSE 用例(audit judge 走 ai-sdk 的 streamText)静默变成
// "No output generated",读起来像断言写错而不是环境缺件。
//
// 守卫必须独立:TransformStream 在 vmForks 下本来就存在,上面的分支整体
// 不执行,把 TextDecoderStream 塞进去等于永远装不上。
// 只补 TextDecoderStream —— TextEncoderStream 没有调用方,不做无谓扩面。
if (typeof (globalThis as Record<string, unknown>).TextDecoderStream === "undefined") {
  (globalThis as Record<string, unknown>).TextDecoderStream =
    NodeTextDecoderStream as unknown as typeof TextDecoderStream;
}

beforeEach(() => {
  const channelCallbacks = new Map<number, (message: unknown) => void>();
  let channelId = 0;
  Object.defineProperty(window, "__TAURI_INTERNALS__", { configurable: true, value: {
    transformCallback: (fn: (message: unknown) => void) => { const id = ++channelId; channelCallbacks.set(id, fn); return id; },
    unregisterCallback: (id: number) => { channelCallbacks.delete(id); },
  } });
  invokeMock.mockReset();
  invokeMock.mockImplementation(async (cmd, payload) => {
    if (cmd === "codex_chat_projects") return [];
    if (cmd === "codex_runtime_status") return { available: true, reason_code: "ready" };
    if (cmd === "codex_runtime_prepare_switch") return { conversation_id: "test-conversation", handoff_summary: null, summary_redactions: 0 };
    if (cmd === "coordination_scheduling_authority") {
      return { authority: "legacy", writer_epoch: 0, tombstone: false };
    }
    if (cmd === "write_to_shell") {
      const p = payload as { completion?: { id: number }; args?: { input_sequence?: string } };
      const callback = p.completion && channelCallbacks.get(p.completion.id);
      callback?.({ index: 0, message: { code: "written", high_water: p.args?.input_sequence ?? null } });
      callback?.({ index: 1, end: true });
    }
  });
  listenMock.mockReset();
  // Default listen behavior: capture the handler so tests can dispatch payloads
  listenMock.mockImplementation(async (_event, handler) => {
    capturedHandler = handler;
    return () => {};
  });
  // Reset the LLM listener's module-level idempotency cache so each
  // test gets a fresh install (re-invokes listen → re-captures the
  // handler). Without this, a test whose `unlisten()` never runs
  // (e.g. failed assertion) leaves the cache populated, and the next
  // test's `register` returns the cached unlisten without ever calling
  // `listen()` — `sendLlmEvent` then throws because capturedHandler
  // was reset to null in afterEach.
  resetLlmListenerCaches();
});

afterEach(() => {
  cleanup();
  capturedHandler = null;
});

// — captured listen handler (for tests that drive the LLM event stream) —
// Tests can call `sendLlmEvent({...})` to dispatch a payload to the most
// recently registered listener.
let capturedHandler:
  | ((e: { payload: unknown }) => void)
  | null = null;

export function sendLlmEvent(payload: unknown): void {
  if (!capturedHandler) {
    throw new Error(
      "sendLlmEvent: no listener registered. Call registerLlmEventListener() first.",
    );
  }
  capturedHandler({ payload });
}
