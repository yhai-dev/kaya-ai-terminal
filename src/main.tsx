import ReactDOM from "react-dom/client";
import App from "./App";
import { useStore } from "./lib/store";
import { __deferredResumeCountForTests } from "./lib/controlGrants";
import { initI18n } from "./lib/i18n";

// E2E 测试需要直接访问 zustand store（通过 __zustandStore__）。
// 在生产 build 中无效（只有 dev 和 test 模式有 __TAURI_INTERNALS__）。
(window as unknown as Record<string, unknown>).__zustandStore__ = useStore;

// e2e 探针(2026-10-23):controlGrants 的 deferred resume 登记数。spec 里
// `import("/src/lib/controlGrants.ts")` 拿到的是**另一个模块实例**(Vite 给
// app 侧的模块加了 HMR `?t=` 后缀),读不到真实状态 —— 由 app 侧在 boot 时
// 把 getter 挂上 window(与 __zustandStore__ 同款)。
// 2026-10-23 #129:纯 e2e 探针只在 dev / test 构建挂载 —— e2e 跑的是
// Vite dev server(DEV=true),生产包不带这个只给测试用的入口。刻意不像
// __zustandStore__ 那样无条件挂:那个是历史先例且有 spec 依赖其无条件
// 存在,新探针没有这个包袱。
if (import.meta.env.DEV) {
  (window as unknown as Record<string, unknown>).__kayaGrantsHooks__ = {
    deferredResumeCount: __deferredResumeCountForTests,
  };
}

/**
 * 必须在 React mount 之前 init i18n —— 否则第一次 render 时 `useTranslation()`
 * 还没拿到 i18next 实例,t() 会抛 `NO_I18NEXT_INSTANCE`,React tree 在
 * `<TerminalBooting>` 处崩,整个 UI 不 mount,StatusPill / Composer / Settings
 * 全部看不见(round-65 e2e regression 2026-07-05)。
 *
 * 读取 store 里持久化的 locale(若已存在);否则 fallback 到 zh-CN,等
 * LocaleProvider 跑完 detect 后再 `i18next.changeLanguage` 切换。
 *
 * 用 zh-CN fallback 不是为了优化,而是让 i18next 有 catalog 可以加载;
 * LocaleProvider 的 detect + changeLanguage 会在 mount 后立刻接管。
 */
async function bootstrap() {
  const persistedLocale = useStore.getState().locale;
  await initI18n(persistedLocale ?? "zh-CN");
  // 故意关掉 StrictMode —— Tauri 2 的 listen() 是 async 注册,
  // StrictMode 双 mount 会导致两个 listener 同时活跃,同一事件被处理两次
  // (表现为 xterm 输出重复 + tool call output 累积两份)
  ReactDOM.createRoot(document.getElementById("root") as HTMLElement).render(<App />);
}

void bootstrap();
