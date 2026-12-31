import type { ProxyConfigSnapshot } from "../../../src/lib/proxy";
// Tauri IPC shim —— 在 Playwright 加载页面之前 inject 到 window,
// 让前端 invoke()/listen() 调用都被截获到这里。
//
// 这个 shim 模仿 Tauri 2 的 internal protocol:
//   - window.__TAURI_INTERNALS__.invoke(cmd, payload) → Promise
//   - window.__TAURI_INTERNALS__.transformCallback(fn) → string handler id
//   - 事件用 window.__TAURI_INTERNALS__.invoke("plugin:event|listen", ...) 注册
//
// 简化:我们直接 stub @tauri-apps/api/core 的 invoke 和 event 的 listen,
// 通过 ESM 模块 mock。但 e2e 里 esm mock 不好做,改用 monkey-patch:
// 在 inject script 里替换 fetch/XHR 等不可控,改为直接劫持 Tauri internal hooks。

import type { Page } from "@playwright/test";

/**
 * 注入 shim:暴露 window.__YH_E2E__ 控制台,e2e spec 用它驱动后端事件。
 * - sendShellOutput(sessionId, data, kind?)
 * - getInvokeLog(): 拿到所有 invoke 调用
 * - clearInvokeLog()
 *
 * 历史: 早期有 sendShellMarker / runCommandHappy / setRunShellMarker /
 * `shell:marker` event channel —— 这些是 2026-06 之前 `__YH_DONE_<uuid>`
 * marker 协议留下来的(LLM 当时把命令写进 user PTY,等 marker 回来判断
 * 完成)。2026-06 之后 LLM `run_shell` 改成独立子进程执行,marker
 * 协议整体移除(见 CLAUDE.md "LLM is a PTY observer"),这些方法变成
 * 死代码,删掉以免误导后续 spec 写作者以为有 `shell:marker` channel。
 */
export async function installTauriShim(
  page: Page,
  options: { appGateway?: boolean; externalGateway?: boolean; gatewayBlockedBy?: string | null } = {},
): Promise<void> {
  // 授予 clipboard 权限,让真实 Cmd+V / Cmd+C 能跑。Playwright 默认
  // Desktop Chrome 设备对 `clipboard-read` 已开,但 `clipboard-write`
  // 在 headless 下默认 deny — E2E-16 paste 路径需要写 OS clipboard。
  // `origin` 留空则对所有 origin 生效,适合本地 dev server。
  await page.context().grantPermissions(["clipboard-read", "clipboard-write"]);
  await page.addInitScript(({ appGateway = true, externalGateway = false, gatewayBlockedBy = null }) => {
    // round-139: E2E 强制 DOM renderer —— WebGL renderer 下 `.xterm-rows`
    // 不再产出 DOM 行(canvas 绘制),所有读 `.xterm-rows > div` 文本
    // 快照的 spec(resize-clear / font-change-clear / terminal-unicode)
    // 会拿到空串。字宽方面:xterm 6.1 的 CharSizeService 统一走 canvas
    // measureText("W")(renderer 无关),e2e cols 探针已复刻同一口径
    // (helpers/charWidth.ts),两种 renderer 下 cols 一致。
    // E2E 的价值在 wiring/行为,渲染器差异留真机 WKWebView 验证。
    (window as unknown as Record<string, unknown>).__YH_FORCE_DOM_RENDERER__ = true;
    // ——— invoke log + handlers ———
    type InvokeCall = { cmd: string; args: unknown };
    const invokeLog: InvokeCall[] = [];
    // Round-24: per-command mock result override. `fakeInvoke`
    // checks this map first; if a value is set for `cmd`, returns
    // it. Used by persist-error-banner.spec.ts to make
    // `llm_last_persist_error` return a non-null error so the
    // banner renders without needing a real disk-full scenario.
    const invokeMockResult = new Map<string, unknown>();
    /** R11:显式失败注入 —— cmd → 错误消息(命令调用直接 reject)。 */
    const failCommands = new Map<string, string>();
    /**
     * 2026-09-10 Task 6 自查:另一种失败时序 —— 「命令的编排**已经落盘**、
     * 之后那一步才失败」。
     *
     * 生产里只有 `agents_model_bind` 是这种形状(`bind_entry_locked` 先
     * set_binding + persist_store、再 sync;sync 失败时**绑定保留**、命令
     * 返回 Err —— 设计 §3.4)。`failCommands` 是在 handler **之前** reject,表达
     * 不了这个部分成功状态,故单独一个钩子;两者互不影响(其余命令的
     * `failCommand` 语义一字未动)。
     */
    let bindFailure: string | null = null;
    const eventListeners = new Map<
      string,
      Array<(p: { payload: unknown }) => void>
    >();

    // 默认 invoke handler:某些 cmd 有特定 stub 行为,其余返回 undefined
    let lastWriteData: string | null = null;
    let lastWriteSession: string | null = null;
    // Agent Hub M1 (task-7 fix round 1): 记录每次 write_to_shell 的
    // 写入目标 tab —— tabId 经 sessionScrollback 查(create_shell_session
    // 时按 tab_id 注册)。固定 session id 下,断言 "写入新 tab 的 PTY"
    // 必须比对 tabId,否则只证明了 "某个 session 收到了命令"。
    const shellWrites: Array<{
      sessionId: string | null;
      tabId: string | null;
      data: string | null;
    }> = [];
    // LLM backend:wire format MUST match the snake_case payload that
    // `src/lib/llmClient.ts` sends. The Rust `ChatArgs` / `ChatOptions`
    // structs do NOT carry `#[serde(rename_all = "camelCase")]`, so a
    // camelCase payload would fail to deserialize. If a future test
    // breaks because of case, fix the wire format here AND in
    // llmClient.ts — not by adding camelCase to the shim.
    let llmChatError: string | null = null;
    const llmChatCalls: InvokeCall[] = [];
    // Live mode: when set, llm_chat calls the real OpenAI-compatible API
    // and emits Tauri events from the SSE stream.
    let liveConfig: { apiKey: string; baseUrl: string } | null = null;
    // Tavily live mode: when set, tavily_search / tavily_extract tools
    // call the real Tavily API (https://api.tavily.com). Used by W-3/W-6
    // in chat-live.spec.ts.
    let tavilyLiveConfig: { apiKey: string } | null = null;
    // 2026-08-10 安全审查 Task 4:API key 持久化从 localStorage 迁到 OS
    // keychain(secret_tauri.rs)。e2e 里模拟一个进程内 keychain —— 否则
    // initSecretsFromKeychain() 的"迁移成功 → 清内存 → secret_get 回填"
    // 在 mock 下变成:secret_set 假成功清掉预置 key,secret_get 返回
    // undefined 不回填,app 停在"请先配 API key"导致 chat 无法启动。
    // 每次页面加载(addInitScript 重新执行)keychain 是全新的,与真实
    // 冷启动一致;spec 预置的 localStorage 明文经迁移路径落进这里。
    const keychainStore = new Map<string, string>();
    // 2026-10-29 应用级代理 Task 5:e2e 模拟 ~/.kaya/proxy.json。
    // 非敏感配置用 sessionStorage 模拟「磁盘配置跨 reload 保留」;
    // 密码值绝不写入任何存储 —— 只保留一个「keychain 是否有条目」的
    // 布尔 flag(对齐 Rust:密码只在 keychain,公开配置永不含密码)。
    const PROXY_CONFIG_SESSION_KEY = "__kaya_e2e_proxy_config__";
    const PROXY_PASSWORD_FLAG_KEY = "__kaya_e2e_proxy_pw_present__";
    const PROXY_REVISION_SESSION_KEY = "__kaya_e2e_proxy_revision__";
    const PROXY_PENDING_SESSION_KEY = "__kaya_e2e_proxy_pending__";
    const PROXY_ADVANCED_PASSWORD_FLAGS_KEY = "__kaya_e2e_proxy_advanced_pw_present__";
    type E2eProxyProtocol = "http" | "https" | "socks5";
    type E2eProxyEndpoint = {
      enabled: boolean;
      host: string;
      port: number;
      auth_enabled: boolean;
      username: string;
    };
    type E2eProxyConfig = {
      enabled: boolean;
      protocol: E2eProxyProtocol;
      host: string;
      port: number;
      auth_enabled: boolean;
      username: string;
      bypass: string[];
      direct_scopes: Array<"models" | "gateway" | "account" | "usage" | "search" | "channels" | "remote" | "updates">;
      per_protocol: boolean;
      http: E2eProxyEndpoint;
      https: E2eProxyEndpoint;
      socks5: E2eProxyEndpoint;
    };
    const defaultProxyEndpoint = (): E2eProxyEndpoint => ({
      enabled: false, host: "", port: 8080, auth_enabled: false, username: "",
    });
    const defaultProxyConfig = (): E2eProxyConfig => ({
      enabled: false,
      protocol: "http",
      host: "",
      port: 8080,
      auth_enabled: false,
      username: "",
      bypass: [],
      direct_scopes: [],
      per_protocol: false,
      http: defaultProxyEndpoint(),
      https: defaultProxyEndpoint(),
      socks5: defaultProxyEndpoint(),
    });
    const readProxyConfig = (): E2eProxyConfig => {
      try {
        const raw = sessionStorage.getItem(PROXY_CONFIG_SESSION_KEY);
        if (raw) {
          const parsed = JSON.parse(raw) as Partial<E2eProxyConfig>;
          if (parsed && typeof parsed === "object") {
            const defaults = defaultProxyConfig();
            return {
              ...defaults,
              ...parsed,
              http: { ...defaults.http, ...parsed.http },
              https: { ...defaults.https, ...parsed.https },
              socks5: { ...defaults.socks5, ...parsed.socks5 },
            };
          }
        }
      } catch {
        // 损坏配置按默认值(fail-closed 的 disabled)处理。
      }
      return defaultProxyConfig();
    };
    let proxyConfigStore = readProxyConfig();
    const readProxyMeta = (key: string) => {
      try { return sessionStorage.getItem(key); } catch { return null; }
    };
    let proxyRevision = readProxyMeta(PROXY_REVISION_SESSION_KEY) ?? "e2e-initial";
    let proxyAppliedRevision = proxyRevision;
    let proxyCredentialPending = readProxyMeta(PROXY_PENDING_SESSION_KEY) === "1";
    let proxyPasswordPresent = (() => {
      try {
        return sessionStorage.getItem(PROXY_PASSWORD_FLAG_KEY) === "1";
      } catch {
        return false;
      }
    })();
    let proxyAdvancedPasswordPresent: Record<E2eProxyProtocol, boolean> = (() => {
      try {
        const parsed = JSON.parse(sessionStorage.getItem(PROXY_ADVANCED_PASSWORD_FLAGS_KEY) ?? "{}");
        return {
          http: parsed.http === true,
          https: parsed.https === true,
          socks5: parsed.socks5 === true,
        };
      } catch {
        return { http: false, https: false, socks5: false };
      }
    })();
    const proxyPublicConfig = (): E2eProxyConfig => ({
      ...proxyConfigStore,
      bypass: [...proxyConfigStore.bypass],
      direct_scopes: [...proxyConfigStore.direct_scopes],
      http: { ...proxyConfigStore.http },
      https: { ...proxyConfigStore.https },
      socks5: { ...proxyConfigStore.socks5 },
    });
    // audit_append_event capture — user-input-guard spec verifies that
    // audit JSONL records the SCRUBBED text, not the raw user input.
    // AuditEvent = { kind, ts, sessionId, text?, ... }. Exposed via
    // getAuditEvents(); spec calls it after sending a scrubbed message.
    const auditEvents: Array<{
      sessionId: string;
      event: { kind: string; text?: string; redactions?: unknown };
    }> = [];
    // 统一模型库(2026-09-10;2026-10-16 供应商分层 Task 14 换 v2 形状):
    // 内存态单条全局数组,对齐生产 ~/.kaya/model-library.json —— list 无参
    // 返回全量,upsert/delete 操作同一数组并返回最新列表。v2 是两层结构:
    // provider(供应商)携带三个可选协议端点(**端点不再带 model**,模型在
    // models 清单层)+ models(模型级 enabled / vision / protocols / slug)。
    // p_c0de0001 的 anthropic 端点与下方 modelConfigStore["claude-code"] 预置一致,
    // 保「当前生效高亮」断言;p_c0de0003 仅 openai 端点,供「协议不符禁用」用例。
    // E53(2026-09-18):端点切片带 enabled 标志(缺省 true,true 不落盘);
    // 停用(enabled === false)视同缺席 —— 与 Rust `agent_model_sync::usable_v2`
    // / 前端 `resolveEndpoint` 同口径(停用 → un-apply + 清绑定,同删除)。
    type E2eEndpoint = { base_url: string; wire?: string; enabled?: boolean };
    type E2eChatEndpoint = E2eEndpoint & {
      reasoning_model: string | null;
      thinking: "auto" | "on" | "off";
      max_context_messages: number | null;
    };
    /** v2 模型清单条目(Rust `ProviderModel` 镜像;缺省字段不落盘口径
     *  同生产:enabled 缺省 true、protocols 缺省/空 = 跟随全部启用端点)。 */
    type E2eProviderModel = {
      id: string;
      vision?: string;
      enabled?: boolean;
      protocols?: string[];
      source?: string;
      slug?: string | null;
      /** 2026-11-21(Responses→Chat):模型级「Responses 经 Chat 转发」显式
       *  偏好(仅 true 落盘;ChatGPT 固定契约忽略)。 */
      responses_via_chat?: boolean;
    };
    /** v2 供应商条目(Rust `ModelProvider` 镜像)。 */
    type E2eProvider = {
      id: string;
      name: string;
      preset_id?: string | null;
      /** Phase 3(2026-10-17):认证方式 `"api_key" | "oauth"`;缺省 api_key
       *  (生产同口径:缺省不落盘)。OAuth 条目的 token 在 keychain,库文件
       *  结构上没有 key / token 字段。 */
      auth_kind?: string;
      chat: E2eChatEndpoint | null;
      anthropic: E2eEndpoint | null;
      openai: E2eEndpoint | null;
      /** v1 迁移产物的原 entry id(网关 legacy 别名 `kaya/<m_id>` 解析锚点)。 */
      legacy_entry_id?: string | null;
      models: E2eProviderModel[];
      /** Phase 2(2026-10-17):在线模型发现的落库位(生产同名字段;
       *  失败保留旧值、成功刷新;错误码是固定 sentinel)。 */
      models_fetched_at?: string | null;
      models_fetch_error?: string | null;
    };
    // key 只在 keychain(`llm_api_key_<provider_id>`,下方 keychainStore
    // 预置)不落库文件。p_c0de0002 刻意无 chat 端点 → 覆盖「无 chat 端点回退
    // openai 仍可聊」;p_c0de0003 仅 openai 端点 → 「协议不符禁用」用例。
    const modelLibraryStore: E2eProvider[] = [
      // fixture 取舍:p_c0de0001/p_c0de0002 的 anthropic 端点沿用 `/v1` URL,而非生产预设的
      // `/anthropic` 形态 —— p_c0de0001 要与上方 modelConfigStore["claude-code"]
      // 预置(https://api.deepseek.com/v1)逐字一致以保「当前生效高亮」等
      // 既有断言;改 URL 会连带改一批 spec 期望值,无实际收益。
      { id: "p_c0de0001", name: "DeepSeek",
        chat: { base_url: "https://api.deepseek.com/v1",
          reasoning_model: "deepseek-v4-flash", thinking: "on", max_context_messages: 50 },
        anthropic: { base_url: "https://api.deepseek.com/v1" },
        openai: { base_url: "https://api.deepseek.com/v1" },
        models: [{ id: "deepseek-v4-flash" }] },
      { id: "p_c0de0002", name: "Moonshot", chat: null,
        anthropic: { base_url: "https://api.moonshot.cn/v1" },
        openai: { base_url: "https://api.moonshot.cn/v1" },
        models: [{ id: "kimi-k2-0905-preview" }] },
      { id: "p_c0de0003", name: "OpenAI", chat: null,
        anthropic: null,
        openai: { base_url: "https://api.openai.com/v1", wire: "both" },
        models: [{ id: "gpt-4o-mini" }] },
    ];
    let autoProtocolsMigrated = false;
    const migrateAutoProtocols = (): void => {
      if (autoProtocolsMigrated) return;
      autoProtocolsMigrated = true;
      for (const p of modelLibraryStore) for (const m of p.models) {
        if (m.source === "auto" && m.protocols?.length === 1 &&
            ["chat", "openai", "anthropic"].includes(m.protocols[0])) delete m.protocols;
      }
    };
    // 新增条目的 id 计数器:闭包递增,避免用 list.length 派生 id 在
    // add→delete→add 序列下重复(e2e-3 覆盖首个生成 id,后续唯一递增;
    // 生成 id 形态为 `p_e2e` + 5 位十六进制序号,如 `p_e2e00003`,与预置
    // 条目的 p_c0de0001/p_c0de0002/p_c0de0003 不碰撞)。
    let providerSeq = 2;
    // 供应商目录 fixture(2026-10-16 Task 3;形状对齐 CatalogProviderWire)。
    // 两个消费面共用同一份数据:
    //   - PresetPicker(「+ 添加供应商」目录选择器);
    //   - 在线模型发现的「目录快照兜底」(Phase 2,2026-10-17 Task 4)
    //     —— 镜像生产 `catalog_snapshot_for`:preset 命中且模型列表非空
    //     才可作为兜底快照。
    type E2eCatalogProvider = {
      upstream_flavor?: "chatgpt_responses";
      id: string;
      name: string;
      family: string;
      api: string | null;
      endpoints: {
        chat?: { base_url: string };
        anthropic?: { base_url: string };
        openai?: { base_url: string; wire?: string };
      };
      /** 模型级上下文窗口(tokens;2026-10-21 上下文窗口修复):目录带的
       *  窗口值 → 「+ 添加供应商」预填进库草稿 → agent 配置写
       *  `max_context_size`。缺省 = 未知(键不出现)。 */
      models: Array<{ id: string; vision?: boolean; context_window?: number }>;
      featured?: number;
      auth_kinds: string[];
      /** Phase 3(2026-10-17):目录 OAuth 声明(`CatalogOAuthWire` 镜像)——
       *  只暴露 flow / coming;client_id 与端点绝不出 IPC。coming=true 且
       *  auth_kinds 含 oauth 时 UI 只置灰留位;仅 api_key 时不渲染入口
       *  (出货 openai / anthropic 属后者);启动由 Rust 侧 fail-closed。 */
      oauth?: { flow: string; coming: boolean };
      website?: string | null;
      hidden: boolean;
    };
    const PROVIDER_CATALOG_FIXTURE: E2eCatalogProvider[] = [
      {
        id: "deepseek",
        name: "DeepSeek",
        family: "openai",
        api: "https://api.deepseek.com/v1",
        endpoints: {
          chat: { base_url: "https://api.deepseek.com/v1" },
          anthropic: { base_url: "https://api.deepseek.com/anthropic" },
          openai: { base_url: "https://api.deepseek.com/v1", wire: "both" },
        },
        models: [
          { id: "deepseek-v4-flash", context_window: 1048576 },
          { id: "deepseek-v4-pro", context_window: 262144 },
        ],
        featured: 10,
        auth_kinds: ["api_key"],
        website: "https://platform.deepseek.com",
        hidden: false,
      },
      {
        id: "opencode-go",
        name: "OpenCode Go",
        family: "openai",
        // 2026-10-21:与刷新后的真实快照对齐(上游把 opencode 系端点挪到
        // `/openai/v1`;catalog.rs 的 distilled_only_providers 单测同口径)。
        api: "https://opencode.ai/inference/go/openai/v1",
        endpoints: {
          chat: { base_url: "https://opencode.ai/inference/go/openai/v1" },
          openai: { base_url: "https://opencode.ai/inference/go/openai/v1" },
        },
        models: [
          { id: "claude-haiku-5-5", context_window: 262144 },
          { id: "deepseek-v4-pro", vision: true, context_window: 1048576 },
        ],
        auth_kinds: ["api_key"],
        website: "https://opencode.ai",
        hidden: false,
      },
      // Phase 3(2026-10-17 Task 7):OAuth 三个消费面 ——
      //   - kimi-code-plan-cn:可启动形态(api_key + oauth 双选,
      //     device_code 非 coming),model-oauth.spec.ts 走「登录 → pending
      //     → authorized → 退出登录」全链路;
      //   - openai:**出货目录形态**——auth_kinds 只有 api_key(oauth 块
      //     coming),UI 根本不渲染 oauth option,spec 断言「选项计数 0」;
      //   - openai-oauth-coming:**合成 fixture**(仅覆盖组件分支,不代表
      //     出货目录)——两态声明 + oauth coming=true,钉 ProviderDetail
      //     的 disabled 分支;Rust 侧对 coming 仍 fail-closed(Task 3 cargo
      //     覆盖)。
      {
        id: "kimi-code-plan-cn",
        name: "Kimi For Coding (kimi.com)",
        family: "openai",
        api: "https://api.kimi.com/coding/v1",
        endpoints: {
          chat: { base_url: "https://api.kimi.com/coding/v1" },
          anthropic: { base_url: "https://api.kimi.com/coding" },
          openai: { base_url: "https://api.kimi.com/coding/v1", wire: "both" },
        },
        models: [
          { id: "k3", vision: true },
          { id: "kimi-for-coding", vision: true },
        ],
        featured: 30,
        auth_kinds: ["api_key", "oauth"],
        oauth: { flow: "device_code", coming: false },
        website: "https://www.kimi.com/coding",
        hidden: false,
      },
      {
        id: "openai",
        name: "OpenAI",
        family: "openai",
        api: "https://api.openai.com/v1",
        endpoints: {
          chat: { base_url: "https://api.openai.com/v1" },
          openai: { base_url: "https://api.openai.com/v1", wire: "both" },
        },
        models: [{ id: "gpt-4o-mini" }],
        featured: 110,
        // 出货 overlay 同形(auth_kinds 只有 api_key;oauth 块仅留位)。
        auth_kinds: ["api_key"],
        oauth: { flow: "browser_loopback", coming: true },
        website: "https://platform.openai.com",
        hidden: false,
      },
      {
        id: "openai-oauth-coming",
        name: "OpenAI (OAuth coming)",
        family: "openai",
        api: "https://api.openai.com/v1",
        endpoints: {
          chat: { base_url: "https://api.openai.com/v1" },
          openai: { base_url: "https://api.openai.com/v1", wire: "both" },
        },
        models: [{ id: "gpt-4o-mini" }],
        featured: 111,
        auth_kinds: ["api_key", "oauth"],
        oauth: { flow: "browser_loopback", coming: true },
        website: "https://platform.openai.com",
        hidden: false,
      },
      // 2026-10-27(OpenAI ChatGPT 订阅 / Codex):**oauth-only** 条目 ——
      //   实例化默认 OAuth;浏览器 PKCE flow(无对照码);上游形态显式声明。
      {
        id: "openai-chatgpt",
        upstream_flavor: "chatgpt_responses",
        name: "OpenAI ChatGPT 订阅(Codex)",
        family: "openai",
        api: "https://chatgpt.com/backend-api/codex",
        endpoints: {
          chat: { base_url: "https://chatgpt.com/backend-api/codex" },
          anthropic: { base_url: "https://chatgpt.com/backend-api/codex" },
          openai: { base_url: "https://chatgpt.com/backend-api/codex", wire: "responses" },
        },
        models: [
          { id: "gpt-6-astra", vision: true, context_window: 1050000 },
          { id: "gpt-6.1-sol", vision: true, context_window: 1050000 },
          { id: "gpt-6-sol", vision: true, context_window: 1050000 },
          { id: "gpt-6-luna", vision: true, context_window: 1050000 },
          { id: "gpt-6.2-astra", thinking: true, context_window: 272000 },
          { id: "gpt-6.2-sol", thinking: true, context_window: 500000 },
        ],
        featured: 115,
        auth_kinds: ["oauth"],
        oauth: { flow: "browser_loopback", coming: false },
        website: "https://chatgpt.com/codex",
        hidden: false,
      },
      {
        id: "custom",
        name: "Custom (OpenAI compatible)",
        family: "openai",
        api: null,
        endpoints: { chat: { base_url: "" } },
        models: [],
        featured: 130,
        auth_kinds: ["api_key"],
        hidden: false,
      },
    ];
    /** Phase 2(2026-10-17 Task 4):在线模型发现的 outcome 注入。键 =
     *  provider id 或 preset id(provider id 优先),命中后每次抓取都按注入
     *  形态落库(持久至 clear;shim 每次页面加载全新,spec 用例内现场注入
     *  即可,不跨用例串味)。 */
    type E2eModelFetchOutcome =
      | { status: "online"; models: string[]; skipped_secret_ids?: number }
      | { status: "failed"; error?: string };
    const modelFetchOutcomes = new Map<string, E2eModelFetchOutcome>();
    const editorRecords = new Map<string, { revision: string; excluded_model_ids: string[] }>();
    const editorRecord = (id: string) => editorRecords.get(id) ?? { revision: "legacy-v2", excluded_model_ids: [] };
    let editorRevision = 0;
    /** 2026-10-20(批次一 Task 7):连通性自检 outcome 注入(键 = provider
     *  id)。生产命令恒 resolve(status 表达成败),shim 同形:命中即返回注入
     *  形态,未命中默认 ok。 */
    type E2eTestConnectionOutcome = {
      status:
        | "ok"
        | "auth"
        | "http_status"
        | "timeout"
        | "network"
        | "skipped_oauth";
      latency_ms?: number | null;
      error?: string | null;
    };
    const testConnectionOutcomes = new Map<string, E2eTestConnectionOutcome>();
    // ─── Phase 3(2026-10-17 Task 7):供应商 OAuth 状态机 ───────────────
    // 生产里 flow 状态是 Rust 纯内存 entry + keychain token 存在性派生
    // (`provider_oauth.rs::status_wire` 六态);shim 用一张 provider id →
    // 状态的易失表模拟,默认 idle。**状态迁移由 spec 经
    // `__YH_E2E__.setOAuthStatus` 驱动**,不靠「轮询了几次」猜 ——
    // ProviderDetail 的 pending 轮询(2s)只负责把这里的值读回 UI。
    // token / device_code 结构上不存在于本状态机(与生产 wire DTO 同口径)。
    type E2eOAuthState =
      | "idle"
      | "pending"
      | "authorized"
      | "denied"
      | "expired"
      | "error";
    type E2eOAuthStatus = {
      state: E2eOAuthState;
      user_code: string | null;
      verification_url: string | null;
      error: string | null;
    };
    const oauthStatusStore = new Map<string, E2eOAuthStatus>();
    const OAUTH_USER_CODE = "ABCD-1234";
    const OAUTH_VERIFICATION_URL = "https://www.kimi.com/code/authorize_device";
    /** 2026-10-27:浏览器 PKCE flow 的授权 URL(上屏 + 交给系统浏览器)。 */
    const OAUTH_BROWSER_AUTHORIZATION_URL =
      "https://auth.openai.com/oauth/authorize?client_id=app_e2e&response_type=code";
    const OAUTH_EXPIRES_IN_SECS = 600;
    const OAUTH_INTERVAL_SECS = 2;
    const oauthStatusOf = (providerId: string): E2eOAuthStatus =>
      oauthStatusStore.get(providerId) ?? {
        state: "idle",
        user_code: null,
        verification_url: null,
        error: null,
      };
    /** 状态机迁移(测试驱动面;opts 只影响 pending 的上屏内容 / error 的
     *  固定哨兵,绝不携带 token)。 */
    const driveOAuthStatus = (
      providerId: string,
      state: E2eOAuthState,
      opts?: { user_code?: string; verification_url?: string; error?: string },
    ): void => {
      oauthStatusStore.set(providerId, {
        state,
        user_code:
          state === "pending" ? (opts?.user_code ?? OAUTH_USER_CODE) : null,
        verification_url:
          state === "pending"
            ? (opts?.verification_url ?? OAUTH_VERIFICATION_URL)
            : null,
        error: state === "error" ? (opts?.error ?? "oauth_poll_failed") : null,
      });
    };
    // 库条目的 key 预置进伪 keychain(生产由 keychain 持有,库文件绝不存)。
    keychainStore.set("llm_api_key_p_c0de0001", "sk-e2e-1");
    keychainStore.set("llm_api_key_p_c0de0002", "sk-e2e-2");
    keychainStore.set("llm_api_key_p_c0de0003", "sk-e2e-3");
    // Agents 模型配置(2026-09-08 v2):按 agent 分桶的可写内存态,对齐生产
    // agent_config.rs「每 agent 一个配置文件」。claude-code 预置 deepseek
    // 存量直连值(升级用户遗留形态;2026-10-15 review F1:严格边界下首次
    // list / boot 对账的全量 sync 即把它收敛为 Revoke —— base_url/model
    // 置 null、绑定 p_c0de0001 保留,「使用中」高亮由绑定判定不受影响);其它
    // agent 默认空配置;config_path 取 shim get_home_dir=/Users/example 下各
    // agent 的真实路径形态(未知 agent → supported:false,对齐生产
    // config_path_for 返回 None 的语义)。
    // entry_id(2026-09-10 agent 绑定 spec §4.1;2026-10-16 v2):生产库里顶层
    // `bindings`(agentId → {provider_id, model_id, via_gateway})记录了
    // 「谁在用哪条 provider 的哪个模型」,agents_model_config_get 把
    // provider_id 当 `entry_id` 回来(wire 键名保留)+ `model_id` 另列 ——
    // 面板的「使用中」只由绑定判定,不再比值。
    // claude-code 预置绑定 p_c0de0001 的 deepseek-v4-flash(via=false 回填口径)。
    // 改名 agent 命令名覆盖层(2026-09-14 v2.3.0):agent_id → 自定义命令名
    // 内存态,agent_overrides_get/set 往返;agents_list 的 extra_commands
    // 从这里取,保存后面板 refresh 能在 e2e 断言。
    const agentOverridesStore: Record<string, string[]> = {};
    // 2026-10-14 Agent Tune:agent_id → 是否已应用推荐配置。
    const tuneStore = new Map<string, boolean>();
    const TUNE_ITEM_KEYS: Record<string, string[]> = {
      "claude-code": ["statusline", "autocompact"],
      "kimi-code": [],
      codex: ["statusline"],
      opencode: ["compaction"],
    };
    const tuneStatusFor = (agentId: string) => {
      const keys = TUNE_ITEM_KEYS[agentId];
      if (!keys) throw new Error(`不支持的 agent: ${agentId}`);
      const applied = tuneStore.get(agentId) === true;
      return {
        agent_id: agentId,
        overall: applied && keys.length > 0 ? "applied" : "none",
        items: keys.map((key) => ({
          key,
          status: applied ? "applied" : "missing",
          detail: null,
        })),
      };
    };
    const modelConfigStore: Record<
      string,
      {
        supported: boolean;
        base_url: string | null;
        model: string | null;
        has_api_key: boolean;
        config_path: string | null;
        entry_id: string | null;
        /** 绑定的模型 id(2026-10-16 v2;entry_id 装 provider id)。 */
        model_id: string | null;
        /** §17.2(2026-10-14):per-agent 网关开关;预置绑定按回填口径
         *  (网关未启用 + 磁盘直连 → false)。 */
        via_gateway: boolean | null;
        /** §17.5:冲突徽标(spec 经 setModelConfig 注入,默认 false)。 */
        drift_conflict: boolean;
        /** 2026-10-19(全量目录 Task 2):「只显示绑定模型」开关(库 bindings
         *  的 only_bound_model;重绑同目标保留,换目标回落 false)。 */
        only_bound_model?: boolean;
        /** 2026-10-19(全量目录 Task 13):codex「全局接管」开关(库 bindings
         *  的 global_takeover;同 only_bound_model 的保留口径)。 */
        global_takeover?: boolean;
      }
    > = {
      "claude-code": {
        supported: true,
        base_url: "https://api.deepseek.com/v1",
        model: "deepseek-v4-flash",
        has_api_key: true,
        config_path: "/Users/example/.claude/settings.json",
        entry_id: "p_c0de0001",
        model_id: "deepseek-v4-flash",
        via_gateway: false,
        drift_conflict: false,
      },
      "kimi-code": {
        supported: true, base_url: null, model: null, has_api_key: false,
        config_path: "/Users/example/.kimi-code/config.toml",
        entry_id: null,
        model_id: null,
        via_gateway: null,
        drift_conflict: false,
      },
      opencode: {
        supported: true, base_url: null, model: null, has_api_key: false,
        config_path: "/Users/example/.config/opencode/opencode.json",
        entry_id: null,
        model_id: null,
        via_gateway: null,
        drift_conflict: false,
      },
      codex: {
        supported: true, base_url: null, model: null, has_api_key: false,
        config_path: "/Users/example/.codex/config.toml",
        entry_id: null,
        model_id: null,
        via_gateway: null,
        drift_conflict: false,
      },
    };

    /** agent → 协议,镜像 `src/lib/agents.ts::agentProtocol`(未知 → null)。 */
    const e2eAgentProtocol = (
      agentId: string,
    ): "anthropic" | "openai" | null =>
      agentId === "claude-code"
        ? "anthropic"
        : agentId === "kimi-code" || agentId === "opencode" || agentId === "codex"
          ? "openai"
          : null;

    /** 模型 protocols 归属判定,镜像 `src/lib/modelLibrary.ts::
     *  modelProtocolCovers`(缺省/空 = 全覆盖;openai 族额外接受 "chat"
     *  归属)。 */
    const e2eProtocolCovers = (m: E2eProviderModel, proto: string): boolean => {
      const ps = m.protocols ?? [];
      if (ps.length === 0) return true;
      return ps.includes(proto) || (proto === "openai" && ps.includes("chat"));
    };

    /** (provider, model) → 该 agent 的端点,镜像 `src/lib/agents.ts::
     *  resolveEndpoint`(2026-10-16 v2:模型级 enabled / protocols 归属闸;
     *  anthropic 侧不回退;openai 侧缺则回退 chat 端点);base_url trim 后
     *  为空 → null;返回值的 base_url / model 一律 trim(n2:生产比对按
     *  trim 口径)。 */
    const e2eResolveEndpoint = (
      provider: E2eProvider,
      model: E2eProviderModel,
      agentId: string,
    ): { base_url: string; model: string } | null => {
      const proto = e2eAgentProtocol(agentId);
      if (!proto) return null;
      if (model.enabled === false) return null;
      if (!e2eProtocolCovers(model, proto)) return null;
      const usableBase = (ep: E2eEndpoint | null): string | null => {
        if (!ep || ep.enabled === false) return null;
        const b = ep.base_url.trim();
        return b === "" ? null : b;
      };
      // codex(2026-11-21 Responses→Chat):入站 Responses 的实际切片 =
      // `e2eGatewayOpenAiSlices` 镜像(原生优先 / Chat 适配 / 行级强制),
      // 与 Rust `gateway_protocol_slice`(OpenAiResponses)同口径。
      if (agentId === "codex") {
        const base = e2eGatewayOpenAiSlices(provider, model).responsesBaseUrl;
        return base ? { base_url: base, model: model.id.trim() } : null;
      }
      const base =
        proto === "anthropic"
          ? usableBase(provider.anthropic)
          : (usableBase(provider.openai) ?? usableBase(provider.chat));
      return base ? { base_url: base, model: model.id.trim() } : null;
    };

    /** provider 的上游形态(目录显式 upstream_flavor;core 不按 host 猜)。 */
    const e2eUpstreamFlavor = (
      presetId?: string | null,
    ): "chatgpt_responses" | null =>
      PROVIDER_CATALOG_FIXTURE.some(
        (c) => c.id === presetId?.trim() && c.upstream_flavor === "chatgpt_responses",
      )
        ? "chatgpt_responses"
        : null;

    /** (provider, model) 的 OpenAI 族双切片选路,镜像
     *  `src/lib/modelLibrary.ts::gatewayOpenAiSlices`(Rust
     *  `agent_model_sync::gateway_protocol_slice` 同口径):原生优先,
     *  无原生时 Chat 适配;显式 `responses_via_chat` 强制走 Chat(无 Chat
     *  切片 → 没有切片,不回原生);ChatGPT 固定契约恒走原生。 */
    const e2eGatewayOpenAiSlices = (
      p: E2eProvider,
      m: Pick<E2eProviderModel, "responses_via_chat">,
    ): {
      chatBaseUrl: string | null;
      responsesBaseUrl: string | null;
      responsesViaChat: boolean;
    } => {
      const usable = (ep: E2eEndpoint | null): ep is E2eEndpoint =>
        ep != null && ep.enabled !== false && ep.base_url.trim() !== "";
      const openai = usable(p.openai) ? p.openai : null;
      const wire = openai ? (openai.wire ?? "chat") : "chat";
      const nativeResponses = wire === "responses" || wire === "both";
      const chatBaseUrl =
        openai && wire !== "responses"
          ? openai.base_url.trim()
          : usable(p.chat)
            ? p.chat.base_url.trim()
            : null;
      if (e2eUpstreamFlavor(p.preset_id) === "chatgpt_responses") {
        return {
          chatBaseUrl,
          responsesBaseUrl:
            nativeResponses && openai ? openai.base_url.trim() : null,
          responsesViaChat: false,
        };
      }
      if (m.responses_via_chat === true) {
        return { chatBaseUrl, responsesBaseUrl: chatBaseUrl, responsesViaChat: true };
      }
      if (nativeResponses && openai) {
        return {
          chatBaseUrl,
          responsesBaseUrl: openai.base_url.trim(),
          responsesViaChat: false,
        };
      }
      return {
        chatBaseUrl,
        responsesBaseUrl: chatBaseUrl,
        responsesViaChat: chatBaseUrl !== null,
      };
    };

    /** 网关别名,镜像 Rust `provider_model_alias`(slug → legacy_entry_id
     *  → provider.id 定格链)。 */
    const e2eAlias = (provider: E2eProvider, model: E2eProviderModel): string =>
      `kaya/${model.slug ?? provider.legacy_entry_id ?? provider.id}`;

    // ── agent 配置文件内存态(2026-10-19 全量目录 Task 17 e2e)────────────
    // 生产里四家 agent 各有真实配置文件(claude `settings.json` 的
    // env + modelPicker / opencode `opencode.json` 的 provider 节 +
    // enabled_providers 门);既有 shim 只镜像「agent 侧看到的结果」
    // (base_url / model / has_api_key),全量目录接管的多 provider 投影
    // 与合并恢复语义(env/modelPicker 行集、provider 节条目级合并)无处
    // 断言。这里补最小文件模型:只建 claude-code 与 opencode 两家(JSON
    // 形态,直读写),kimi / codex 不建(TOML / catalog 文件的接管语义由
    // Rust 测试覆盖,e2e 不重复)。`agentSnapshots` = 接管快照最小模型
    // (接管那一刻的文件内容;恢复 = 快照合并,§8.5 当前优先)。
    const agentConfigFiles: Record<string, Record<string, unknown>> = {
      "claude-code": {},
      opencode: {},
    };
    const agentSnapshots: Record<string, Record<string, unknown> | undefined> =
      {};

    /** 端点切片判定,镜像 spec §5.2 + 2026-11-21 Responses→Chat:
     *  anthropic 切片独立;openai 端点 wire(chat/responses/both,缺省 chat)
     *  给原生切片;chat 端点仅在 openai 不覆盖 Chat 时回退;无原生
     *  Responses 但有 Chat 切片 → 追加 Responses 适配切片
     *  (adapter = responses_to_chat)。模型级显式 `responses_via_chat`
     *  (非 ChatGPT)把入站 Responses 强制改向 Chat 适配(无 Chat 切片 →
     *  无 Responses 切片,不回原生);ChatGPT 固定契约恒走原生。 */
    const e2eSliceInfo = (
      p: E2eProvider,
      m: Pick<E2eProviderModel, "responses_via_chat" | "protocols"> = {},
    ): {
      anthropic: boolean;
      openaiChat: boolean;
      openaiResponses: boolean;
      adapter: string | null;
      responsesBaseUrl: string | null;
    } => {
      const usable = (ep: E2eEndpoint | null): boolean =>
        ep != null && ep.enabled !== false && ep.base_url.trim() !== "";
      const ps = Array.isArray(m.protocols) ? m.protocols : [];
      const coversAnthropic = ps.length === 0 || ps.includes("anthropic");
      const coversOpenAi = ps.length === 0 || ps.includes("openai") || ps.includes("chat");
      const anthropic = coversAnthropic && usable(p.anthropic);
      const openaiWire = usable(p.openai)
        ? (p.openai?.wire ?? "chat")
        : null;
      const nativeChat = openaiWire === "chat" || openaiWire === "both";
      const nativeResponses = openaiWire === "responses" || openaiWire === "both";
      const fallbackChat = !nativeChat && usable(p.chat);
      const chatBase =
        usable(p.openai) && openaiWire !== "responses"
          ? p.openai!.base_url.trim()
          : usable(p.chat)
            ? p.chat!.base_url.trim()
            : null;
      const openaiChat = coversOpenAi && (nativeChat || fallbackChat);
      const isChatgpt = e2eUpstreamFlavor(p.preset_id) === "chatgpt_responses";
      if (!coversOpenAi) {
        return { anthropic, openaiChat: false, openaiResponses: false, adapter: null, responsesBaseUrl: null };
      }
      if (isChatgpt) {
        return {
          anthropic,
          openaiChat,
          openaiResponses: nativeResponses,
          adapter: null,
          responsesBaseUrl: nativeResponses && p.openai ? p.openai.base_url.trim() : null,
        };
      }
      if (m.responses_via_chat === true) {
        if (chatBase) {
          return {
            anthropic,
            openaiChat,
            openaiResponses: true,
            adapter: "responses_to_chat",
            responsesBaseUrl: chatBase,
          };
        }
        return { anthropic, openaiChat, openaiResponses: false, adapter: null, responsesBaseUrl: null };
      }
      if (nativeResponses && p.openai) {
        return {
          anthropic,
          openaiChat,
          openaiResponses: true,
          adapter: null,
          responsesBaseUrl: p.openai.base_url.trim(),
        };
      }
      if (chatBase) {
        return {
          anthropic,
          openaiChat,
          openaiResponses: true,
          adapter: "responses_to_chat",
          responsesBaseUrl: chatBase,
        };
      }
      return { anthropic, openaiChat, openaiResponses: false, adapter: null, responsesBaseUrl: null };
    };

    /** agent 协议 → 该 provider 有没有可用切片(provider 级,合成「清除
     *  行级偏好」的模型参数 —— 可用性只看端点形态)。 */
    const e2eSliceForProtocol = (
      p: E2eProvider,
      proto: "anthropic" | "openai",
    ): boolean => {
      const s = e2eSliceInfo(p, {});
      return proto === "anthropic" ? s.anthropic : s.openaiChat || s.openaiResponses;
    };

    /** picker 候选投影,镜像 `agent_model_sync::project_catalog_rows`
     * (spec §6 / §14.1):模型启用 + protocols 覆盖本 agent 协议 + provider
     * 在本协议有可用切片 + **凭据就绪**(keychain 有 key —— 缺凭据
     * provider 的模型不进 agent picker,但进 status.catalog 且
     * credential_ready=false)。顺序:绑定 provider → 其余 provider
     * (库顺序),绑定模型置顶。 */
    const e2eCatalogCandidates = (
      agentId: string,
    ): Array<{ provider: E2eProvider; model: E2eProviderModel }> => {
      const proto = e2eAgentProtocol(agentId);
      if (!proto) return [];
      const cfg = modelConfigStore[agentId];
      const boundKey =
        cfg?.entry_id && cfg.model_id
          ? `${cfg.entry_id}:${cfg.model_id}`
          : null;
      const out: Array<{ provider: E2eProvider; model: E2eProviderModel }> =
        [];
      for (const p of modelLibraryStore) {
        if (!keychainStore.has(`llm_api_key_${p.id}`)) continue;
        if (!e2eSliceForProtocol(p, proto)) continue;
        for (const m of p.models) {
          if (m.enabled === false) continue;
          if (!e2eProtocolCovers(m, proto)) continue;
          // codex(2026-11-21):逐模型判定入站 Responses 切片(原生或 Chat
          // 适配);行级强制但无 Chat 切片的模型不进候选(与 Rust
          // `bound_slice_servable` 同口径)。
          if (agentId === "codex" && !e2eSliceInfo(p, m).openaiResponses) continue;
          out.push({ provider: p, model: m });
        }
      }
      out.sort((a, b) => {
        const ak = `${a.provider.id}:${a.model.id}`;
        const bk = `${b.provider.id}:${b.model.id}`;
        const bucket = (key: string, providerId: string): number =>
          key === boundKey ? 0 : cfg?.entry_id === providerId ? 1 : 2;
        const aBound = bucket(ak, a.provider.id);
        const bBound = bucket(bk, b.provider.id);
        if (aBound !== bBound) return aBound - bBound;
        return 0;
      });
      return out;
    };

    /** status.catalog 全量行(17 字段,与 GatewayCatalogRowWire 对齐;
     * 含缺凭据 provider —— credential_ready=false;thinking 按库行
     * capabilities 显式声明推导,与 mergeGatewayCatalog 的库兜底同口径)。 */
    const e2eStatusCatalog = (): Array<Record<string, unknown>> => {
      const rows: Array<Record<string, unknown>> = [];
      for (const p of modelLibraryStore) {
        const credentialReady = keychainStore.has(`llm_api_key_${p.id}`);
        for (const m of p.models) {
          if (m.enabled === false) continue;
          const s = e2eSliceInfo(p, m);
          const caps = (m as { capabilities?: string[] }).capabilities ?? [];
          rows.push({
            provider_id: p.id,
            model_id: m.id,
            provider_name: p.name,
            display_name: `${p.name} (${m.id})`,
            alias: e2eAlias(p, m),
            anthropic: s.anthropic,
            openai: s.openaiChat || s.openaiResponses,
            openai_chat: s.openaiChat,
            openai_responses: s.openaiResponses,
            enabled: true,
            credential_ready: credentialReady,
            context_window: null,
            max_output_tokens: null,
            vision: m.vision !== "off",
            thinking: caps.includes("thinking") || caps.includes("always_thinking"),
            source: m.source ?? "manual",
            adapter: s.adapter,
          });
        }
      }
      return rows;
    };

    /** 接管写入:网关形态下写 claude-code 的 env + modelPicker 全量投影
     * (only_bound 时只写绑定模型一行)。接管前内容先进快照(快照已存在
     * 不覆盖,镜像 capture_if_needed)。 */
    const claudeWriteGatewayForm = (
      agentId: string,
      bound: { provider: E2eProvider; model: E2eProviderModel },
    ): void => {
      const file = agentConfigFiles[agentId];
      if (!file) return;
      if (!agentSnapshots[agentId]) {
        agentSnapshots[agentId] = structuredClone(file);
      }
      const cfg = modelConfigStore[agentId];
      const onlyBound = (cfg as { only_bound_model?: boolean } | undefined)
        ?.only_bound_model === true;
      const alias = e2eAlias(bound.provider, bound.model);
      const env: Record<string, unknown> = {
        ...(typeof file.env === "object" && file.env !== null
          ? (file.env as Record<string, unknown>)
          : {}),
        ANTHROPIC_BASE_URL: `http://127.0.0.1:${GATEWAY_E2E_PORT}`,
        ANTHROPIC_AUTH_TOKEN: `kayagw_${agentId}_e2eplaceholder`,
        ANTHROPIC_MODEL: alias,
        // 内部小任务(标题生成)同样写默认别名(§9.3 集成测试的写入侧)。
        ANTHROPIC_SMALL_FAST_MODEL: alias,
        ANTHROPIC_DEFAULT_HAIKU_MODEL: alias,
      };
      file.env = env;
      const candidates = e2eCatalogCandidates(agentId);
      const rows = (onlyBound
        ? candidates.filter(
            (c) =>
              c.provider.id === bound.provider.id &&
              c.model.id === bound.model.id,
          )
        : candidates
      ).map((c) => ({
        model: e2eAlias(c.provider, c.model),
        label: `${c.provider.name} (${c.model.id})`,
        description: "Custom model · configured by kaya",
        behavesAs: "claude-sonnet-4-6",
      }));
      // 用户手写行(无 kaya 标记)原样保留,replaceBuiltInOptions 隐藏内置
      // lineup(picker 只剩 Default + kaya 行,spec §7.1)。
      const prevOptions = Array.isArray(
        (file.modelPicker as { options?: unknown[] } | undefined)?.options,
      )
        ? ((file.modelPicker as { options: unknown[] }).options as Array<{
            description?: string;
          }>).filter((r) => !(r.description ?? "").includes("configured by kaya"))
        : [];
      file.modelPicker = {
        replaceBuiltInOptions: true,
        options: [...prevOptions, ...rows],
      };
    };

    /** 接管写入:网关形态下写 opencode 的 provider.kaya 命名空间 +
     * enabled_providers 门(隐藏用户 provider,不删 —— 快照后由门控隐藏,
     * spec §7.3)。接管前内容先进快照。 */
    const opencodeWriteGatewayForm = (agentId: string): void => {
      const file = agentConfigFiles[agentId];
      if (!file) return;
      if (!agentSnapshots[agentId]) {
        agentSnapshots[agentId] = structuredClone(file);
      }
      const providerSection =
        typeof file.provider === "object" && file.provider !== null
          ? (file.provider as Record<string, unknown>)
          : {};
      providerSection.kaya = {
        options: { baseURL: `http://127.0.0.1:${GATEWAY_E2E_PORT}` },
        models: { "e2e-model": { id: "kaya/e2e-model" } },
      };
      file.provider = providerSection;
      file.enabled_providers = ["kaya"];
    };

    /** 合并恢复(§8.5 最小模型):恢复快照里缺失的条目(当前优先),
     * 摘掉 kaya 命名空间,恢复后删快照。claude 走整键恢复
     * (env / modelPicker);opencode 走 provider 节条目级合并 +
     * enabled_providers 原值写回。无快照 = 纯摘除(只摘 kaya 痕迹:
     * provider.kaya 与 kaya 门值,不动用户自有键)。 */
    const restoreAgentConfigFile = (agentId: string): void => {
      const file = agentConfigFiles[agentId];
      if (!file) return;
      const snap = agentSnapshots[agentId];
      if (agentId === "opencode") {
        const providerSection =
          typeof file.provider === "object" && file.provider !== null
            ? (file.provider as Record<string, unknown>)
            : {};
        delete providerSection.kaya;
        const snapProvider =
          snap && typeof snap.provider === "object" && snap.provider !== null
            ? (snap.provider as Record<string, unknown>)
            : null;
        if (snapProvider) {
          // §8.5 条目级合并:当前优先,快照里缺失的才补回 —— 接管期间
          // 用户新增的 provider 保留,接管前已有的原样恢复。
          for (const [k, v] of Object.entries(snapProvider)) {
            if (!(k in providerSection)) providerSection[k] = v;
          }
        }
        file.provider = providerSection;
        if (snap && "enabled_providers" in snap) {
          file.enabled_providers = snap.enabled_providers;
        } else if (
          !snap &&
          JSON.stringify(file.enabled_providers ?? null) === JSON.stringify(["kaya"])
        ) {
          // 无快照的纯摘除:enabled_providers 是 kaya 写的门值 → 摘;
          // 用户自有值(含用户自己写的 ["kaya"] 之外任何值)不动。
          delete file.enabled_providers;
        }
        if (snap && "model" in snap) {
          file.model = snap.model;
        } else {
          // 快照无此键(接管前不存在)或纯摘除:顶层 model 是 kaya 写的
          // 别名指针(kaya 命名空间已摘,留着是死别名)→ 摘。
          delete file.model;
        }
      } else if (agentId === "claude-code") {
        if (snap) {
          if ("env" in snap) {
            file.env = structuredClone(snap.env);
          } else {
            delete file.env;
          }
          if ("modelPicker" in snap) {
            file.modelPicker = structuredClone(snap.modelPicker);
          } else {
            delete file.modelPicker;
          }
        } else {
          delete file.env;
          delete file.modelPicker;
        }
      }
      delete agentSnapshots[agentId];
    };

    /** 绑定 provider 在伪 keychain 里有没有 key(生产:查
     *  `llm_api_key_<provider_id>`)。无绑定 → null,与
     *  status.entry_key_present 的语义一致。 */
    const entryKeyPresent = (entryId: string | null): boolean | null =>
      entryId ? keychainStore.has(`llm_api_key_${entryId}`) : null;

    /** 绑定(entry_id + model_id)→ (provider, model);entry_id 兼容
     *  legacy 载体(v1→v2 迁移没改写完的老 m_ id,经 legacy_entry_id
     *  反查);model_id null(legacy 载体)回落 provider 的第一个模型。
     *  provider 或模型找不到 → null(悬空)。 */
    const resolveBinding = (
      entryId: string,
      modelId: string | null,
    ): { provider: E2eProvider; model: E2eProviderModel } | null => {
      const provider =
        modelLibraryStore.find(
          (x) => x.id === entryId || x.legacy_entry_id === entryId,
        ) ?? null;
      if (!provider) return null;
      const model = modelId
        ? (provider.models.find((m) => m.id === modelId) ?? null)
        : (provider.models[0] ?? null);
      return model ? { provider, model } : null;
    };

    /**
     * adoption 的**最小模拟**(镜像 `agent_model_sync.rs::adopt_agent`):
     * agent 配置文件里有 kaya 写过的端点、库文件里却没有绑定记录(v2.2.0
     * 升级用户:此前用「使用」配过,那时还没有 bindings 概念)时,该端点
     * **唯一**匹配一条对本 agent 协议可解析的 (provider, model) 就登记
     * 这条绑定。0 条或 ≥2 条都不认(不猜);已有绑定的 agent 直接跳过。
     *
     * 生产还会要求「kaya 标记」才认领(不碰用户手写的配置文件)—— shim 的
     * modelConfigStore 本身就代表「kaya 管理的那部分配置」,没有手写/托管
     * 之分,故这里只按值匹配。
     */
    const adoptAgentBinding = (agentId: string): void => {
      const cfg = modelConfigStore[agentId];
      if (!cfg || cfg.entry_id || !cfg.base_url || !cfg.model) return;
      const matches: Array<{ provider: E2eProvider; model: E2eProviderModel }> =
        [];
      for (const p of modelLibraryStore) {
        for (const m of p.models) {
          const ep = e2eResolveEndpoint(p, m, agentId);
          if (
            ep !== null &&
            ep.base_url === cfg.base_url!.trim() &&
            ep.model === cfg.model!.trim()
          ) {
            matches.push({ provider: p, model: m });
          }
        }
      }
      if (matches.length === 1) {
        cfg.entry_id = matches[0].provider.id;
        cfg.model_id = matches[0].model.id;
      }
    };
    const adoptAllBindings = (): void => {
      migrateAutoProtocols();
      for (const agentId of Object.keys(modelConfigStore)) adoptAgentBinding(agentId);
    };

    /**
     * 库变更后 agent 侧收敛的**最小模拟**。
     *
     * 生产实现在 `src-tauri/src/model_library.rs` 的命令层 +
     * `agent_model_sync.rs::sync_agents`:upsert / delete 之后,**对所有
     * 有绑定的 agent** 收敛(不是只收敛被改的那条条目 —— 一条条目被多个
     * agent 绑定时每个都要跟上,而条目被删时也靠这轮把悬空绑定清掉):
     * 把条目当前的 (base_url, model) 推给它的配置文件、key 的有无与
     * keychain 对齐;条目已删 / 该协议端点被摘掉 → un-apply(移除 kaya
     * 托管那部分)+ 清绑定。**无绑定的 agent 连读都不读。**
     *
     * 这里只复刻「agent 侧能看到的结果」,不复刻写文件 / .bak / app_log 等
     * 细节 —— e2e 断言的是「库一改,面板与 agent 状态跟着变」。
     */
    const syncBoundAgents = (): void => {
      for (const [agentId, cfg] of Object.entries(modelConfigStore)) {
        const entryId = cfg.entry_id;
        if (!entryId) continue;
        const bound = resolveBinding(entryId, cfg.model_id);
        const ep = bound
          ? e2eResolveEndpoint(bound.provider, bound.model, agentId)
          : null;
        if (!ep) {
          // un-apply:移除 kaya 托管配置 + 清绑定(provider 已删 / 绑定
          // 模型被摘 / 该协议端点被摘掉)。
          cfg.base_url = null;
          cfg.model = null;
          cfg.has_api_key = false;
          cfg.entry_id = null;
          cfg.model_id = null;
          continue;
        }
        // 2026-10-13(模型网关 T14;2026-10-14 严格边界):收敛统一走期望态
        // 函数 —— 满足接入前提写网关形态,否则 Revoke 撤除 kaya 配置
        // (生产:expected_agent_form + sync 触发点清单,spec §15.3)。
        syncAgentToExpectedForm(agentId);
      }
    };

    // ── 模型网关 Phase 1(2026-10-13 T14 e2e;2026-10-14 严格边界)─────────
    // wire 契约对齐 src-tauri/src/gateway_tauri.rs + src/lib/gateway.ts:
    // 命令全部 `{ args: {...} }` 双包装、内层 snake_case;status 由命令回传
    // 驱动 UI(SettingsGateway 不轮询)。内存态镜像生产语义(严格边界:
    // 库模型真实 base_url/key 永不落 agent 配置,期望态只剩两种):
    //   - 网关形态:base_url=回环、model=kaya/<slug>(slug 缺失回退
    //     legacy entry id / provider id)、占位 token →
    //     has_api_key=true;前提 = 网关启用 && via_gateway==true && 条目
    //     有 key && 非 claude 排除(claude_direct);
    //   - Revoke(无 kaya 配置):其余一切情况 → 摘掉 kaya 托管配置
    //     (base_url/model=null、has_api_key=false),agent 回落自身配置;
    //   - gateway_set_enabled(false) 恒抛 gateway_always_on（内部监听常驻）；
    //     gateway_set_enabled(true) 幂等拉起 listener + Active 全量收敛
    //     (生产 `sync_all_after_toggle`,2026-10-15 review F1 对齐);
    //   - gateway_set_flags({ external_access }) 控制外部访问开关:
    //     true 时若未监听且未被占用先拉起内部监听,再置 enabled=true 并对账;
    //     false 时置 enabled=false,保持内部监听运行不变,并对账落 Revoke;
    //   - 新绑定默认 via=true(2026-10-14):外部访问启用中 bind 直接写网关
    //     形态(status.form="gateway",「即时生效」toast 分支的 e2e 落点);
    //   - form 判定镜像 expected_agent_form:回环 + kaya/ 别名 → gateway,
    //     有端点值 → direct(仅存量可读,不再是写入目标),空配置 → null。
    const GATEWAY_E2E_PORT = 17333;
    const gatewayState = {
      enabled: Boolean(externalGateway),
      // 与全新配置相同，只开启应用内部网关。外部 Agent 的网关授权保持独立。
      app_enabled: appGateway,
      running: appGateway,
      port: appGateway ? GATEWAY_E2E_PORT : null as number | null,
      blocked_by: (gatewayBlockedBy ?? null) as string | null,
      claude_direct: false,
      strict_unknown: false,
      // 2026-11-02:生产无 config 的默认档为 strict(只自动拦截具名
      // secret);覆写走 setInvokeResult("gateway_get_status", …)。
      scrub_level: "strict" as "strict" | "balanced" | "aggressive",
      tokenized_requests: 0,
      warned_events: 0,
      unknown_paths: 0,
      // §19 + 2026-10-19 全量目录(Task 4/15):目录投影(16 字段行,与
      // GatewayCatalogRowWire 对齐);启用时由 gateway_get_status  handler
      // 从 modelLibraryStore 现算,声明处只保留类型与缺省空数组。
      catalog: [] as Array<Record<string, unknown>>,
      // 2026-10-20 批次一 §6.1/§6.2:上游中止计数(纯计数,零内容)。
      upstream_timeouts: 0,
      upstream_stream_errors: 0,
    };
    const gatewayTokenMap: Array<{ truth: string; token: string }> = [];

    /** 配置形态判定,镜像 Rust expected_agent_form / ModelConfigStatus.form。 */
    const configFormOf = (cfg: {
      base_url: string | null;
      model: string | null;
    }): "direct" | "gateway" | null => {
      if (!cfg.base_url) return null;
      return /^http:\/\/127\.0\.0\.1:\d+$/.test(cfg.base_url) &&
        (cfg.model ?? "").startsWith("kaya/")
        ? "gateway"
        : "direct";
    };

    /** 把单个已绑定 agent 收敛为当前期望态(2026-10-14 严格边界,两态):
     *  网关形态(127.0.0.1 + kaya/<slug> 别名(slug 缺失回退 legacy
     *  entry id / provider id,`provider_model_alias` 定格链)+ 占位
     *  token)或 Revoke(摘掉 kaya 托管配置,agent 回落自身配置)——
     *  直连形态消失,库模型真实 base_url / key 永不落 agent 配置。
     *  生产:`expected_agent_form(provider, model, gateway_snapshot)` +
     *  sync_agent。
     *  所有 sync 触发点(启停 / list / upsert / delete / bind / via 开关)
     *  都是全量收敛 —— via=false 绑定当场落 Revoke,没有「启用只起
     *  listener、未接入的不动」特例(2026-10-15 review F1:与生产
     *  `sync_all_after_toggle` / `run_library_op(List)` 对齐)。 */
    const syncAgentToExpectedForm = (agentId: string): void => {
      // 2026-10-15 round-3(R3-2,如实声明的分叉):本 shim **不镜像**生产的
      // §17.4 漂移裁决(classify_gateway_drift:Managed / Revoked / Conflict)
      // 与 `Binding::kaya_managed` 托管标志 —— shim 没有盘上的真实配置文件,
      // 「无标记 = 用户主动取消 → via 落 false」这类 verdict 逻辑无从模拟;
      // 生产 verdict 的回归覆盖在 Rust 侧(agent_model_sync::
      // sync_rejoins_after_gateway_stop_start_cycle 等),e2e 抓不到也不应
      // 指望抓到。这里的 Revoke 分支只是「期望态非网关 → 清托管值」。
      const cfg = modelConfigStore[agentId];
      if (!cfg || !cfg.entry_id) return;
      const bound = resolveBinding(cfg.entry_id, cfg.model_id);
      const ep = bound
        ? e2eResolveEndpoint(bound.provider, bound.model, agentId)
        : null;
      if (!bound || !ep) {
        // 2026-10-15 发版 review round-2 R2-4 镜像生产 sync_agents:绑定
        // provider 已删 / 绑定模型被摘 / 该协议端点被摘或停用 → **任何**
        // 触发点(含启停翻转)都 un-apply + 清绑定,不是「保持现状」;
        // 此前本函数缺此分支,且 gatewayApplies 不看 ep,会把无端点绑定
        // 写成网关形态。
        cfg.base_url = null;
        cfg.model = null;
        cfg.has_api_key = false;
        cfg.entry_id = null;
        cfg.model_id = null;
        return;
      }
      const hasKey = keychainStore.has(`llm_api_key_${bound.provider.id}`);
      const gatewayApplies =
        gatewayState.enabled &&
        // §17.3:per-agent 开关(未接入的绑定不满足网关形态前提)。
        cfg.via_gateway === true &&
        !(agentId === "claude-code" && gatewayState.claude_direct) &&
        // 2026-10-14 复审 Important-5:provider 无 key 的绑定不能给网关形态
        // (网关没有 key 可注入,占位 token 只会顶掉 agent 自身的 OAuth
        // 回落)→ 落 Revoke(warn sentinel gateway_no_key_revoked)。
        hasKey;
      if (gatewayApplies) {
        cfg.base_url = `http://127.0.0.1:${GATEWAY_E2E_PORT}`;
        cfg.model = e2eAlias(bound.provider, bound.model);
        // 占位 token 写入配置;真 key 只留 keychain / 网关内存(§7.1)。
        cfg.has_api_key = true;
        // 全量目录接管(2026-10-19 Task 17):同步写 agent 配置文件的
        // 模型面(claude 的 env+modelPicker / opencode 的 provider 节
        // + 门)—— e2e 断言多 provider 投影 / only-bound 收窄 / 合并恢复
        // 的落点。绑定缺失的分支上方已清托管值,不走到这里。
        if (agentId === "claude-code") claudeWriteGatewayForm(agentId, bound);
        if (agentId === "opencode") opencodeWriteGatewayForm(agentId);
      } else {
        // Revoke:摘掉 kaya 托管配置(base_url / model / 占位 token),
        // agent 回落自身配置;绑定本身保留(via 开关是接入意图)。
        cfg.base_url = null;
        cfg.model = null;
        cfg.has_api_key = false;
        // 配置文件模型面同步撤除 + 快照合并恢复(§8.5 当前优先)。
        restoreAgentConfigFile(agentId);
      }
    };
    const syncAllAgentsToExpectedForm = (): void => {
      for (const agentId of Object.keys(modelConfigStore)) {
        syncAgentToExpectedForm(agentId);
      }
    };

    // Debug-capture state (round-21). Mirrors the (would-be) JSONL
    // directory under `~/.kaya/debug/<session_id>/turn-N.json`.
    // The shim writes to this array instead of disk so e2e specs can
    // introspect via getDebugTurns() without polluting the user's home.
    // In production Rust writes the actual JSONL via
    // `crates/kaya-core/src/debug/io.rs`.
    const debugTurns: Array<{
      sessionId: string;
      turnIndex: number;
      payload: unknown;
      mergeResponseOnly: boolean;
    }> = [];
    // round-89 scrollback persistence shim: read/delete per-tab
    // scrollback log, plus the per-session persistence flag. Mirrors
    // the (would-be) append-only log files at
    // `~/.kaya/terminal/<tabId>.log`. The shim holds the content in
    // memory (Map<tabId, string>) so e2e specs can introspect via
    // getScrollback(tabId) / setReadScrollback(tabId, content). In
    // production Rust writes the actual file via
    // `src-tauri/src/pty_tauri.rs::append_scrollback_impl`.
    const scrollbackLogs = new Map<string, string>();
    // prepare 时冻结当前投影后文本;read/done/discard 只操作这份有界内存快照。
    const scrollbackReplays = new Map<string, string>();
    // round-143 (97b818e): per-chunk appends moved INTO the Rust
    // dispatcher thread — the frontend no longer round-trips every
    // chunk back over `append_scrollback` IPC. The shim mirrors the
    // dispatcher: sendShellOutput appends directly to the per-tab log
    // while the session's flag is on. The flag's initial value comes
    // from CreateSessionArgs.scrollback_persistence (the frontend
    // snapshot) and live toggles arrive via `set_scrollback_persistence`
    // — exactly the Rust contract.
    const sessionScrollback = new Map<
      string,
      { tab_id: string | null; enabled: boolean }
    >();
    // Mirrors Rust `kaya_core::history::io::is_valid_tab_id` —
    // `create_shell_session` gates scrollback persistence on it: an
    // invalid tab_id (path traversal chars, >64 chars) DISABLES
    // persistence for the session. The shim applies the same gate so
    // a future spec with a dotted/long id can't go test-green while
    // production silently skips the append.
    const isValidTabId = (id: string | null | undefined): id is string =>
      id !== null && id !== undefined && /^[A-Za-z0-9_-]{1,64}$/.test(id);
    // v31 / Task 9 (panes e2e): opt-in per-tab session ids. Default stays
    // the single fixed "e2e-session" (dozens of specs hardcode it). A
    // multi-pane tab spawns one PTY per pane (Terminal.tsx passes
    // tab_id = paneId), and the frontend routes shell:output strictly by
    // session_id (terminalTabs.ts::findPaneBySessionId) — a fixed id
    // would make every pane share one session and cross-talk. With
    // per-tab mode on, create_shell_session returns
    // `e2e-session-<tab_id>`, so a spec can derive each pane's session
    // id from the leaf's data-pane-id. panes.spec.ts opts in via
    // setPerTabShellSessionIds(true) right after installTauriShim.
    let perTabShellSessionIds = false;

    // ─── 运行中 Agent 实例级运行时配置(2026-10-29 Task 6 e2e)───────────
    // 生产链路(src-tauri/src/agent_runtime_config_tauri.rs):
    //   agent_runtime_instance_get(tab_id) → { tab_id, agent_id, generation }
    //   agent_runtime_config_apply(tab_id, agent_id, changes,
    //     expected_generation) → { applied, failed, status }
    // 顶层参数 camelCase、内层 changes 的字段 snake_case(前端 wrapper 口径)。
    //
    // shim 只镜像**前端可观察的契约**:
    //   - 逐字段结果(applied / failed)—— spec 用它驱动成功 / 失败 / 重试;
    //   - **命令级拒绝**(reject)—— 生产里 not_idle / waiting / busy /
    //     instance_changed 都是 `Err(固定码)`,不是逐字段失败;
    //   - 执行后把**已生效**字段**合并**回灌到状态栏(生产:registry 记录
    //     已核验字段 → watcher 扇出 status_update;前端 status_update 是
    //     **整份替换**,所以 shim 必须自己维护该 tab 的已定稿状态,否则
    //     无关的既有段会被抹掉);
    //   - 实例代号闸(生产语义):expected_generation 与当前代号不符 → 零写入
    //     + 固定码 agent_runtime_instance_changed。
    type E2eRuntimeApplyOutcome = {
      applied: string[];
      failed: Array<{
        field: string;
        code: string;
        evidence?: { model_alias: string; available_values: string[] };
      }>;
      /**
       * 命令级拒绝码(生产:`Err(固定码)`)。给定时命令 **reject** ——
       * 前端走真实的 invoke reject 路径(`settleFailure` →
       * `extractCode` → `classifyOutcome`),而不是 resolve 一份结果。
       * 零写入:不回灌状态栏。
       */
      reject?: string;
    };
    /** 每次 agent_runtime_config_apply 的 wire 入参(camelCase 顶层)。 */
    const runtimeApplyCalls: Array<{
      tabId: string;
      agentId: string;
      changes: Record<string, string>;
      expectedGeneration?: string;
    }> = [];
    /** tab → 逐字段结果注入(缺省 = 全部请求字段生效)。 */
    const runtimeApplyOutcomes = new Map<string, E2eRuntimeApplyOutcome>();
    /** tab → 实例读数(代号);缺省用同一个常量代号。 */
    const runtimeInstances = new Map<string, { agent_id: string; generation: string }>();
    /**
     * tab → **已定稿状态**(该 tab 当前状态行的完整内容)。
     *
     * 前端收到 `status_update` 是**整份替换**(`status: evt.status ?? cur.status`),
     * 所以 shim 必须自己维护完整状态:执行只**合并**成功的字段,无关的既有
     * 段原样存活;一个字段都没成功时**不发** status_update(零写入无副作用)。
     * 基线来自 agent 状态快照(屏幕证据 = 生产状态优先级里最高的一档)。
     */
    const runtimeFinalizedStatus = new Map<string, Record<string, string>>();
    // 不透明字符串代号(生产:`<pid>:<started_at>`)—— 前端只逐字比对。
    const DEFAULT_RUNTIME_GENERATION = "1001:0";
    /** 状态栏可回灌的三个字段(与 RuntimeConfigField 同形)。 */
    const RUNTIME_STATUS_FIELDS = ["model", "thinking", "permission"] as const;

    const invokeHandlers: Record<string, (args: unknown) => unknown> = {
      create_shell_session: (outerArgs) => {
        // createShellSession wraps under args (see src/lib/tauri.ts).
        // Capture the tab_id + persistence snapshot so the simulated
        // dispatcher (sendShellOutput) knows where/how to append.
        // (Single fixed session id — the round-89 specs seed one tab;
        // specs needing a custom id use setCreateShellSessionId.)
        const a = (outerArgs ?? {}) as {
          args?: { tab_id?: string; scrollback_persistence?: boolean };
        };
        const inner = a.args ?? {};
        const sessionId =
          perTabShellSessionIds && isValidTabId(inner.tab_id)
            ? `e2e-session-${inner.tab_id}`
            : "e2e-session";
        sessionScrollback.set(sessionId, {
          // Same validity gate as Rust's create_shell_session.
          tab_id: isValidTabId(inner.tab_id) ? inner.tab_id : null,
          // Mirrors Rust `args.scrollback_persistence.unwrap_or(true)`.
          enabled: inner.scrollback_persistence !== false,
        });
        return { session_id: sessionId };
      },
      shell_input_idle: () => invokeMockResult.get("shell_input_idle") !== false,
      write_to_shell: (args) => {
        // invoke("write_to_shell", { args: { session_id, data } }) — args 是双层包装
        const a = (args ?? {}) as { args?: { session_id?: string; data?: string; input_sequence?: string; require_shell_idle?: boolean }; completion?: string | { toJSON(): string } };
        const inner = a.args ?? {};
        // SDK Channel wire为__CHANNEL__:id；投递完成消息含index，随后end回收。
        const wire = typeof a.completion === "string" ? a.completion : a.completion?.toJSON();
        const id = wire?.startsWith("__CHANNEL__:") ? Number(wire.slice(12)) : NaN;
        const callback = (window as unknown as Record<string, unknown>)[`_tauri_cb_${id}`] as ((value: unknown) => void) | undefined;
        const sid = inner.session_id ?? null;
        if (inner.require_shell_idle === true && invokeMockResult.get("shell_input_idle") === false) {
          callback?.({ index: 0, message: { code: "write_domain_busy", high_water: inner.input_sequence ?? null } });
          callback?.({ index: 1, end: true });
          return undefined;
        }
        lastWriteData = inner.data ?? null;
        lastWriteSession = sid;
        // 记录写入时该 session 当前关联的 tab_id(create_shell_session
        // 时注册;固定 session id 下多次 create 会覆盖为最新 tab)。
        shellWrites.push({
          sessionId: sid,
          tabId: sid !== null ? (sessionScrollback.get(sid)?.tab_id ?? null) : null,
          data: inner.data ?? null,
        });
        callback?.({ index: 0, message: { code: "written", high_water: inner.input_sequence ?? null } });
        callback?.({ index: 1, end: true });
        return undefined;
      },
      resize_shell: () => undefined,
      close_shell_session: () => undefined,
      detach_shell_ui: () => undefined,
      read_live_attach_snapshot: () => ({ data: "", next_offset: 0, done: true }),
      discard_live_attach_snapshot: () => undefined,
      pty_host_status: () => ({
        mode: "in_process",
        host_count: 0,
        live_sessions: 0,
        live_pane_ids: [],
        live_pane_agents: {},
      }),
      pty_host_shutdown_all: () => 0,
      pty_host_retry_connect: () => ({
        mode: "in_process",
        host_count: 0,
        live_sessions: 0,
        live_pane_ids: [],
        live_pane_agents: {},
      }),
      // round-89 scrollback persistence. Mirrors Rust
      // `src-tauri/src/pty_tauri.rs::scrollback_path_for_tab` /
      // `append_scrollback_impl` / `read_scrollback_impl` /
      // `delete_scrollback_impl`. Specs seed content via
      // setReadScrollback(tabId, content) to simulate a previous
      // session's persisted log; assert content via
      // getScrollback(tabId).
      //
      // round-143: the per-chunk `append_scrollback` IPC command is
      // gone (Rust removed it — appends run on the dispatcher thread,
      // which the shim simulates inside sendShellOutput).
      // round-143: Settings → 终端 → 保留终端滚动历史 live sync.
      // Top-level `enabled` param (NOT wrapped under args — same
      // singleton exception as close_shell_session; see
      // src/lib/__tests__/tauri-wrappers.test.ts). Flips the flag for
      // all live sessions, mirroring Rust `set_scrollback_persistence`.
      set_scrollback_persistence: (outerArgs) => {
        const enabled =
          (outerArgs as { enabled?: boolean } | undefined)?.enabled ?? false;
        for (const s of sessionScrollback.values()) s.enabled = enabled;
        return undefined;
      },
      prepare_scrollback_replay: (outerArgs) => {
        const tabId = ((outerArgs ?? {}) as { args?: { tab_id?: string } }).args?.tab_id ?? "";
        const full = scrollbackLogs.get(tabId) ?? "";
        if (!full) return { replay_id: null, truncated: false };
        const replayId = `e2e-replay-${tabId}`;
        scrollbackReplays.set(replayId, full);
        return { replay_id: replayId, truncated: false };
      },
      // 只分块投影后纯文本,不在 JS 重实现 Rust vt100 投影。
      read_scrollback_chunk: (outerArgs) => {
        const inner = ((outerArgs ?? {}) as {
          args?: { replay_id?: string; offset?: number; rows?: number; cols?: number };
        }).args ?? {};
        const replayId = inner.replay_id ?? "";
        const full = scrollbackReplays.get(replayId);
        if (full === undefined) throw new Error("unknown or released replay_id");
        const bytes = new TextEncoder().encode(full);
        const offset = inner.offset ?? 0;
        if (offset > bytes.length) throw new Error("offset exceeds projected length");
        if (offset === bytes.length) {
          scrollbackReplays.delete(replayId);
          return { data: "", next_offset: bytes.length, done: true, degraded: false };
        }
        let end = Math.min(offset + 512 * 1024, bytes.length);
        while (end > offset && end < bytes.length && (bytes[end] & 0xc0) === 0x80) {
          end--;
        }
        const done = end >= bytes.length;
        if (done) scrollbackReplays.delete(replayId);
        return {
          data: new TextDecoder().decode(bytes.subarray(offset, end)),
          next_offset: end,
          done,
          degraded: false,
        };
      },
      discard_scrollback_replay: (outerArgs) => {
        const replayId = ((outerArgs ?? {}) as { args?: { replay_id?: string } }).args?.replay_id ?? "";
        scrollbackReplays.delete(replayId);
        return undefined;
      },
      delete_scrollback: (outerArgs) => {
        const a = (outerArgs ?? {}) as { args?: { tab_id?: string } };
        const inner = a?.args ?? {};
        if (inner.tab_id) {
          scrollbackLogs.delete(inner.tab_id);
          // Mirror Rust `SCROLLBACK_TOMBSTONES`: drop the session
          // mapping too, so a late sendShellOutput to a closed
          // session cannot recreate the deleted tab's log (in
          // production the append is blocked by the tombstone).
          for (const [sid, s] of sessionScrollback) {
            if (s.tab_id === inner.tab_id) sessionScrollback.delete(sid);
          }
        }
        return undefined;
      },
      // Round-111: per-tab history commands. Default behavior: no-op
      // (undefined return). Specs override via invokeMockResult when
      // they need specific return values (e.g. set_tab_cwd's
      // fell_back flag).
      read_history: () => "",
      write_history: () => undefined,
      copy_global_to_tab: () => undefined,
      append_history_to_global: () => undefined,
      delete_history: () => undefined,
      set_tab_cwd: (args) => {
        const inner = ((args ?? {}) as { args?: { cwd?: string } }).args ?? {};
        return {
          cwd: inner.cwd ?? "/home",
          fell_back: false,
          original_cwd: inner.cwd ?? "",
        };
      },
      validate_dir: () => ({ exists: true, is_dir: true, writable: true }),
      // E38(2026-09-18):Settings shell 路径保存前校验。shim 摸不到真实
      // 文件系统,只复刻不依赖 fs 的分支:trim 后为空 → { ok:false,
      // error:"empty" };其余默认放行。需要「路径不存在 / 不可执行」现场
      // 的 spec 用 setValidateShellPathResult 覆写(同 setValidateDirResult
      // 先例)。未 mock 时 fakeInvoke 返回 undefined,save() 按 fail-closed
      // 中止(terminal.spec.ts:62 曾因此红 —— 新命令必须在这里登记)。
      validate_shell_path: (args) => {
        const p = (
          ((args ?? {}) as { args?: { path?: string } }).args?.path ?? ""
        ).trim();
        return p ? { ok: true } : { ok: false, error: "empty" };
      },
      get_home_dir: () => "/Users/example",
      // W01(2026-09-18):boot 调和命令。shim 无法跑 Rust 裁决链,回声
      // 入参即可 —— 等价于 unix 语义(requested 恒被采用,store 不改写)。
      // 注意:blank(空/纯空白)入参 shim 回声空串,与 Rust 行为不同
      // (Rust 返回平台兜底链的具体路径);前端 App.tsx boot 守卫保证
      // blank store 值不会调用本命令,shim 无需复刻兜底链。
      resolve_effective_shell: (args) =>
        ((args ?? {}) as { args?: { shell?: string } }).args?.shell ??
        "/bin/zsh",
      // 默认 stub —— e2e spec 走 setProbeEnvText 覆盖
      probe_env: () => "# Environment\n- OS: e2e-stub\n- USER: e2e\n",
      // Agent Hub M1 (round-118 约定：每个 Tauri command 有 e2e 覆盖)。
      // 固定 catalog：claude-code 已装，kimi-code / opencode 未装(带安装方式),
      // codex 已装(2026-09-08 Task 6,卡片字段对齐 catalog_builtin.toml)。
      agents_list: () => ({
        agents: [
          {
            id: "claude-code",
            display_name: "Claude Code",
            homepage: "https://docs.anthropic.com/en/docs/claude-code",
            installed: true,
            version: "1.0.83",
            install_methods: [],
            can_uninstall: true,
            can_update: true,
            launch_command: "claude",
            launch_readiness: "ready",
            resume_command: "claude --settings \"$HOME/.kaya/agents/claude/settings.json\" --continue",
            detect_command: "claude",
            extra_commands: agentOverridesStore["claude-code"] ?? [],
            aliases: [],
            bin_path: "/usr/local/bin/claude",
            runtime_visible: true,
            repair_available: false,
          },
          {
            id: "kimi-code",
            display_name: "Kimi Code",
            homepage: "https://www.kimi.com/code/docs/kimi-code-cli/guides/getting-started.html",
            installed: false,
            version: null,
            install_methods: [
              { kind: "script", command: "curl -fsSL https://code.kimi.com/kimi-code/install.sh | bash", available: true, recommended: false },
              { kind: "npm", command: "npm install -g @moonshot-ai/kimi-code", available: true, recommended: true },
            ],
            can_uninstall: false,
            can_update: true,
            launch_command: "kimi",
            launch_readiness: "not_installed",
            resume_command: "kimi --continue",
            detect_command: "kimi",
            extra_commands: agentOverridesStore["kimi-code"] ?? [],
            // 与 catalog_builtin.toml 一致(2026-09-27 v2.4.4):
            // kimi-code 二进制 process.title 改写后 ps 显示 kimi-code。
            aliases: ["kimi-code"],
            bin_path: null,
            runtime_visible: null,
            repair_available: false,
          },
          {
            id: "opencode",
            display_name: "OpenCode",
            homepage: "https://opencode.ai/docs/",
            installed: false,
            version: null,
            install_methods: [
              { kind: "script", command: "curl -fsSL https://opencode.ai/install | bash", available: true, recommended: false },
              { kind: "npm", command: "npm install -g opencode-ai", available: true, recommended: true },
            ],
            can_uninstall: false,
            can_update: true,
            launch_command: "opencode",
            launch_readiness: "not_installed",
            resume_command: "opencode --continue",
            detect_command: "opencode",
            extra_commands: agentOverridesStore["opencode"] ?? [],
            aliases: [],
            bin_path: null,
            runtime_visible: null,
            repair_available: false,
          },
          {
            id: "codex",
            display_name: "Codex",
            homepage: "https://learn.chatgpt.com/docs/codex/cli",
            installed: true,
            version: "0.153.4",
            install_methods: [
              { kind: "npm", command: "npm install -g @openai/codex", available: true, recommended: true },
            ],
            can_uninstall: true,
            can_update: true,
            launch_command: "codex --profile kaya",
            launch_readiness: "ready",
            resume_command: "codex --profile kaya resume --last",
            detect_command: "codex",
            extra_commands: agentOverridesStore["codex"] ?? [],
            aliases: [],
            bin_path: "/usr/local/bin/codex",
            codex_install_source: "npm",
            runtime_visible: true,
            repair_available: false,
          },
        ],
        warnings: [],
      }),
      // Agents Hub 2026-08-15: 后台安装 + 模型配置。install 只启动
      // "任务"(事件流由 spec 用 emitAgentsInstallEvent 模拟 Rust emit);
      // model config 走 modelConfigStore 可写内存态(2026-09-08 v2;
      // 2026-09-10 起写入点是 agents_model_bind —— 前端只传 agentId +
      // entryId,bind 写入后 get 重读 → 「使用」后卡片 active 徽标可在
      // e2e 断言)。
      agents_install: (args) => {
        const inner = ((args ?? {}) as { agentId?: string }).agentId ?? "unknown";
        return {
          agent_id: inner,
          method: "npm",
          command: `npm install -g ${inner}`,
        };
      },
      // 2026-09-12 一键修复(运行时不可见):只启动"任务",事件流复用
      // agents-install channel(emitAgentsInstallEvent 模拟)。
      agents_install_runtime: (args) => {
        const inner = ((args ?? {}) as { agentId?: string }).agentId ?? "unknown";
        return {
          agent_id: inner,
          method: "npm",
          command: `npm install -g ${inner}`,
        };
      },
      // 后台更新:同 install 只启动"任务",事件流由 spec 用
      // emitAgentsUpdateEvent 模拟(agents-update channel)。
      agents_update: (args) => {
        const inner = ((args ?? {}) as { agentId?: string }).agentId ?? "unknown";
        return {
          agent_id: inner,
          method: "npm",
          command: `npm install -g ${inner}@latest`,
        };
      },
      // 2026-10-14 Agent Tune:三命令共享 per-agent 内存态(get 初始 none;
      // apply → 全 applied;unapply → 回 none)。Windows 语义不在 shim 模拟
      // (e2e 主要跑 macOS;Windows leg 的 unsupported 条目由 Rust 单测覆盖)。
      agents_tune_get: (args) => {
        const inner = ((args ?? {}) as { agentId?: string }).agentId ?? "unknown";
        return tuneStatusFor(inner);
      },
      agents_tune_apply: (args) => {
        const inner = ((args ?? {}) as { agentId?: string }).agentId ?? "unknown";
        tuneStore.set(inner, true);
        return tuneStatusFor(inner);
      },
      agents_tune_unapply: (args) => {
        const inner = ((args ?? {}) as { agentId?: string }).agentId ?? "unknown";
        tuneStore.set(inner, false);
        return tuneStatusFor(inner);
      },
      // 2026-10-21 通用 Agent 配置优化:授权 → 应用 → 撤销三条命令。
      // shim 只模拟后端契约(报告内容),建议卡的渲染 / 勾选 / 报告翻转
      // 由 spec 驱动真实前端代码。
      agent_config_optimize_grant: () => null,
      agent_config_apply_proposal: (args) => {
        const inner = (args ?? {}) as { proposal_id?: string };
        const proposalId = inner.proposal_id ?? "p_unknown";
        return {
          proposal_id: proposalId,
          agent_id: "kimi-code",
          path: "/Users/test/.kimi-code/config.toml",
          outcomes: [
            {
              key_path: "thinking.effort",
              expected: "high",
              actual: "high",
              verdict: "verified",
            },
          ],
          verified: true,
          rolled_back: false,
          backup_path: "/Users/test/.kimi-code/config.toml.bak",
          backup_hash: "e2e-backup-hash",
          awaiting_confirmation: ["thinking.effort"],
          confirm_deadline: Date.now() + 300_000,
          undo_available: true,
        };
      },
      agent_config_optimize_rollback: () => true,
      // 后台卸载(2026-08-27):同 install 只启动"任务",事件流由 spec 模拟
      // (agents-uninstall channel)。
      agents_uninstall: (args) => {
        const inner = ((args ?? {}) as { agentId?: string }).agentId ?? "unknown";
        return {
          agent_id: inner,
          method: "npm",
          command: `npm uninstall -g ${inner}`,
        };
      },
      // 改名 agent 命令名覆盖层(2026-09-14 v2.3.0):get/set 走内存态,
      // 空数组 = 删覆盖(对齐 Rust set_commands 语义);trim + 丢空项。
      agent_overrides_get: () =>
        Object.entries(agentOverridesStore).map(([agent_id, commands]) => ({
          agent_id,
          commands,
        })),
      agent_overrides_set: (args) => {
        const a = (args ?? {}) as { agentId?: string; commands?: string[] };
        const id = a.agentId ?? "";
        const cmds = (a.commands ?? []).map((c) => c.trim()).filter(Boolean);
        if (cmds.length === 0) delete agentOverridesStore[id];
        else agentOverridesStore[id] = cmds;
        return null;
      },
      // 运行中 agent 状态栏(2026-09-14):首屏权威三态快照,默认空。
      // spec 用 __YH_E2E__.setAgentStatusSnapshot(entries) 覆写(走
      // invokeMockResult,round-24 机制优先于本 handler)。
      agent_status_snapshot: () => [],
      // 运行中 Agent 实例级运行时配置(2026-10-29 Task 6 e2e):
      // 只读读数 —— 前台 agent 身份 + **实例代号**(进程 id + 启动时间
      // 合成)。生产用它当「写入前复核」的闸:保存时记下的代号与执行前的
      // 代号不符 = 那个实例已被同类型的另一个顶替 → 旧意图零写入作废。
      // 零副作用:不碰 PTY、不按键。
      agent_runtime_instance_get: (args) => {
        const a = (args ?? {}) as { tabId?: string };
        const tabId = a.tabId ?? "";
        const inst = runtimeInstances.get(tabId);
        return {
          tab_id: tabId,
          agent_id: inst?.agent_id ?? "kimi-code",
          generation: inst?.generation ?? DEFAULT_RUNTIME_GENERATION,
        };
      },
      // 执行一次实例级运行时配置:返回**逐字段**结果(applied / failed),
      // 并把已生效字段**合并**回灌状态栏(生产:registry → watcher 扇出
      // status_update)。
      // 代号闸:expected_generation 与当前代号不符 → 零写入 + 固定码
      // agent_runtime_instance_changed(前端按码作废旧意图)。
      agent_runtime_config_apply: (args) => {
        const a = (args ?? {}) as {
          tabId?: string;
          agentId?: string;
          changes?: Record<string, string>;
          expectedGeneration?: string;
        };
        const tabId = a.tabId ?? "";
        const agentId = a.agentId ?? "";
        const changes = a.changes ?? {};
        runtimeApplyCalls.push({
          tabId,
          agentId,
          changes: { ...changes },
          expectedGeneration: a.expectedGeneration,
        });
        const current =
          runtimeInstances.get(tabId)?.generation ?? DEFAULT_RUNTIME_GENERATION;
        if (
          a.expectedGeneration !== undefined &&
          a.expectedGeneration !== current
        ) {
          throw new Error("agent_runtime_instance_changed");
        }
        const injected = runtimeApplyOutcomes.get(tabId);
        // 命令级拒绝(生产同款):not_idle / waiting / busy 都是 Err(固定码)
        // —— 零写入、不回灌状态栏。
        if (injected?.reject) throw new Error(injected.reject);
        const applied = injected ? injected.applied : Object.keys(changes);
        const failed = injected ? injected.failed : [];
        // 状态栏回灌:**逐字段合并**进该 tab 的已定稿状态 —— 成功的字段
        // 覆盖,无关的既有字段原样存活(前端 status_update 是整份替换,
        // shim 只发「成功字段」会把别的段抹掉)。
        const merged: Record<string, string> = {
          ...(runtimeFinalizedStatus.get(tabId) ?? {}),
        };
        let touched = 0;
        for (const field of RUNTIME_STATUS_FIELDS) {
          if (!applied.includes(field)) continue;
          const value = changes[field];
          if (value === undefined) continue;
          merged[field] = value;
          touched++;
        }
        // 一个字段都没成功 → **不发** status_update(零写入无副作用;发了
        // 一份空状态会把屏幕上的既有状态整份替换掉)。
        if (touched > 0) {
          runtimeFinalizedStatus.set(tabId, merged);
          emitTauriEvent("tui:interaction", {
            kind: "status_update",
            tab_id: tabId,
            agent_id: agentId,
            excerpt: "",
            options: [],
            status: merged,
          });
        }
        return { applied, failed, status: merged };
      },
      agents_model_config_get: (args) => {
        const agentId = ((args ?? {}) as { agentId?: string }).agentId ?? "";
        // 生产在读 status 前先对该 agent 跑一次 adoption(升级用户此前配过、
        // 库里还没有绑定记录 → 唯一匹配就认领),再填 entry_id。
        adoptAgentBinding(agentId);
        // 未知 agent:对齐生产 config_path_for → None(不支持配置)。
        const rec = modelConfigStore[agentId];
        if (!rec) {
          return {
            supported: false,
            base_url: null,
            model: null,
            has_api_key: false,
            config_path: null,
            entry_id: null,
            model_id: null,
            entry_key_present: null,
            form: null,
            via_gateway: null,
            drift_conflict: false,
          };
        }
        // 副本返回:调用方(UI)拿到的是快照,不会意外改到 mock 状态。
        // entry_key_present 现算(生产也是查 keychain,不是配置文件里的值):
        // 绑定条目在 keychain 里有没有 key,无绑定 → null。
        // form(2026-10-13 T14):配置形态现算,镜像 expected_agent_form。
        // §17.2/§17.5:via_gateway(无绑定 → null)与 drift_conflict 随
        // status 回传(生产:status_with_binding 只读复算)。
        return {
          ...rec,
          entry_key_present: entryKeyPresent(rec.entry_id),
          form: configFormOf(rec),
          via_gateway: rec.entry_id ? (rec.via_gateway ?? false) : null,
          drift_conflict: rec.drift_conflict ?? false,
        };
      },
      // 2026-09-10 agent 配置归属收敛:写入点从「前端传值」改成「前端传选择」。
      // 生产:`model_library.rs::agents_model_bind` → `LibraryOp::Bind` 的编排
      // (同一把锁里 登记绑定 + 按绑定收敛 agent 配置),端点由 Rust 按 agent
      // 协议从库解析、key 从 keychain 取,并回传收敛后的 status。
      // 2026-10-16(供应商分层 Task 6/7):参数从 entryId 换
      // {providerId, modelId}(顶层 camelCase,tauri-macros 默认映射);
      // 绑定登记 = entry_id=provider_id + model_id。
      // 这里按同一口径把结果写进 modelConfigStore,让「点使用 → 卡片 active /
      // 配置已跟随」这类断言仍然成立。
      //
      // 失败时序与生产同序(设计 §3.4):bind 是**先**登记绑定
      // (set_binding + persist_store)、**再**跑 sync —— 目标 agent 收敛失败时
      // 绑定**已经落库**、命令返回 Err(不静默 Ok,否则面板显示「使用中」而
      // 配置没生效)。所以注入的失败发生在②「收敛」这一步:① 已写进 store,
      // ② 直接抛错(agent 侧回到「新绑定 + 配置没跟上」的真实状态 —— 面板应
      // 显示新条目「使用中」+ drift)。注入钩子见 `failBindAfterCommit`。
      agents_model_bind: (args) => {
        const a = (args ?? {}) as {
          agentId?: string;
          providerId?: string;
          modelId?: string;
        };
        const agentId = a.agentId ?? "";
        const providerId = a.providerId ?? "";
        const modelId = a.modelId ?? "";
        const provider =
          modelLibraryStore.find((x) => x.id === providerId) ?? null;
        // v2 sentinel(2026-10-16 Task 6;生产 model_library.rs 同形),
        // shim 保持同形,前端 localizeAgentError 才能映射。
        if (!provider) throw new Error(`model_provider_not_found:${providerId}`);
        const model = provider.models.find((m) => m.id === modelId) ?? null;
        if (!model) throw new Error(`model_provider_model_not_found:${modelId}`);
        if (model.enabled === false) {
          throw new Error(`model_provider_model_disabled:${modelId}`);
        }
        const proto = e2eAgentProtocol(agentId);
        if (proto && !e2eProtocolCovers(model, proto)) {
          throw new Error(`model_provider_model_protocol:${modelId}`);
        }
        // 2026-11-21(Responses→Chat):codex 绑定校验 = 模型级入站 Responses
        // 切片存在(原生或 Chat 适配;行级强制但无 Chat → 无切片),与 Rust
        // `bound_slice_servable` 同口径。精确切片缺失必须先于通用端点归因,
        // 才能与生产一样报 `model_provider_no_endpoint:responses`。
        if (agentId === "codex" && !e2eSliceInfo(provider, model).openaiResponses) {
          throw new Error("model_provider_no_endpoint:responses");
        }
        const ep = e2eResolveEndpoint(provider, model, agentId);
        if (!ep) throw new Error(`model_provider_no_endpoint:${proto ?? "openai"}`);
        const prev = modelConfigStore[agentId];
        if (!prev) throw new Error(`agent ${agentId} does not support model config`);
        // ① 登记绑定(生产:set_binding + persist_store,失败时这一步也已生效)
        modelConfigStore[agentId] = {
          ...prev,
          entry_id: providerId,
          model_id: modelId,
          // 2026-10-14 严格边界:新绑定默认 via=true(「经网关接入」是默认
          // 意图;网关未启用时落 Revoke 待接入,启用后自愈回网关形态)。
          // 2026-10-15 发版 review round-2 R2-3 镜像生产 A1:重绑**同一
          // 目标**(provider + model 都同)保留既有 via(via=false 是显式
          // 退出,不应被重绑静默接回);换目标才默认 true。
          via_gateway:
            prev.entry_id === providerId && prev.model_id === modelId
              ? prev.via_gateway
              : true,
          // 2026-10-19(Task 2 / Task 13 ruling):重绑同一目标连
          // only_bound_model / global_takeover 一起保留;换目标回落缺省。
          only_bound_model:
            prev.entry_id === providerId && prev.model_id === modelId
              ? prev.only_bound_model
              : false,
          global_takeover:
            prev.entry_id === providerId && prev.model_id === modelId
              ? prev.global_takeover
              : false,
          drift_conflict: false,
        };
        // ② 按绑定收敛 agent 配置(生产:sync)—— 失败则绑定保留、配置没跟上
        if (bindFailure !== null) throw new Error(bindFailure);
        // 2026-10-13(T14;2026-10-14 严格边界):收敛走期望态函数 ——
        // 网关启用中 bind(默认 via=true)直接写网关形态
        // (status.form="gateway",「即时生效」toast 分支);网关未启用 →
        // Revoke 待接入。
        syncAgentToExpectedForm(agentId);
        const rec = modelConfigStore[agentId];
        // 2026-10-07 review P2:生产返回 `{ status, warnings }`(警告上屏),
        // shim 同形;shim 的收敛没有 catalog 环节,warnings 恒空。
        return {
          status: {
            ...rec,
            entry_key_present: entryKeyPresent(rec.entry_id),
            form: configFormOf(rec),
            via_gateway: rec.entry_id ? (rec.via_gateway ?? false) : null,
            drift_conflict: rec.drift_conflict ?? false,
          },
          warnings: [],
        };
      },
      // 显式解绑(生产:`LibraryOp::Unbind` → unapply_config + clear_binding,
      // 未绑定幂等 no-op)。shim 只复刻「agent 侧看到的结果」。
      agents_model_unbind: (args) => {
        const agentId = ((args ?? {}) as { agentId?: string }).agentId ?? "";
        const rec = modelConfigStore[agentId];
        if (!rec) throw new Error(`agent ${agentId} does not support model config`);
        if (rec.entry_id) {
          rec.base_url = null;
          rec.model = null;
          rec.has_api_key = false;
          rec.entry_id = null;
          rec.model_id = null;
          // 解绑顺带摘掉开关与徽标(绑定不在,开关无从谈起)。
          rec.via_gateway = null;
          rec.drift_conflict = false;
          rec.only_bound_model = false;
          rec.global_takeover = false;
          // 生产 unbind = unapply + 恢复快照:配置文件的 kaya 模型面同步撤除。
          restoreAgentConfigFile(agentId);
        }
        return modelLibraryStore.slice();
      },
      // §17.3(2026-10-14):per-agent 网关开关(「经网关接入」)。生产:
      // `LibraryOp::SetViaGateway` —— 锁内置位 + force 全量 sync(显式
      // 用户动作,绕过漂移裁决)。严格边界:via=true + 网关启用 → 网关
      // 形态;其余(via=true 但网关未启用 / via=false)→ Revoke 撤除
      // kaya 配置(via=false 同时表达「不接入」意图,库模型不直达该
      // agent)。无绑定 → Err(model_agent_not_bound sentinel,同形)。
      // 「重新接入」= 同一命令置 true(force 重写期望形态,顺带清冲突徽标)。
      agents_model_set_via_gateway: (args) => {
        const a = (args ?? {}) as { agentId?: string; viaGateway?: boolean };
        const agentId = a.agentId ?? "";
        const rec = modelConfigStore[agentId];
        if (!rec) throw new Error(`agent ${agentId} does not support model config`);
        if (!rec.entry_id) throw new Error(`model_agent_not_bound:${agentId}`);
        rec.via_gateway = a.viaGateway === true;
        if (rec.via_gateway) rec.drift_conflict = false;
        syncAgentToExpectedForm(agentId);
        return {
          status: {
            ...rec,
            entry_key_present: entryKeyPresent(rec.entry_id),
            form: configFormOf(rec),
            via_gateway: rec.entry_id ? (rec.via_gateway ?? false) : null,
            drift_conflict: rec.drift_conflict ?? false,
          },
          warnings: [],
        };
      },
      // 2026-10-19(全量目录 Task 2):「只显示绑定模型」开关。生产
      // `LibraryOp::SetScope` —— 锁内置位 binding.only_bound_model + force
      // sync 该 agent(投影收窄成绑定模型一行);返回收敛后的 providers。
      // 顶层 camelCase(agentId + onlyBoundModel,同 tauri-wrappers 契约)。
      agents_model_set_scope: (args) => {
        const a = (args ?? {}) as { agentId?: string; onlyBoundModel?: boolean };
        const agentId = a.agentId ?? "";
        const rec = modelConfigStore[agentId];
        if (!rec) throw new Error(`agent ${agentId} does not support model config`);
        if (!rec.entry_id) throw new Error(`model_agent_not_bound:${agentId}`);
        rec.only_bound_model = a.onlyBoundModel === true;
        // force sync:投影随开关收窄 / 放宽(网关在跑 → 重写配置文件模型面)。
        syncAgentToExpectedForm(agentId);
        return modelLibraryStore.slice();
      },
      // 2026-10-19(全量目录 Task 13,spec §7.4):codex「全局接管」开关。
      // 生产只对 codex 生效(其它 agent reject `model_agent_unsupported`);
      // true 时除 profile 外还写官方 base 配置 —— shim 的 base 写入语义
      // 由 modelConfigStore 形态表达,e2e 断言落点 = 开关置位 + 收敛 +
      // 返回 {status, warnings}(与 agents_model_set_via_gateway 同形状)。
      agents_model_set_global_takeover: (args) => {
        const a = (args ?? {}) as { agentId?: string; enabled?: boolean };
        const agentId = a.agentId ?? "";
        if (agentId !== "codex") {
          throw new Error(`model_agent_unsupported:${agentId}`);
        }
        const rec = modelConfigStore[agentId];
        if (!rec) throw new Error(`agent ${agentId} does not support model config`);
        if (!rec.entry_id) throw new Error(`model_agent_not_bound:${agentId}`);
        rec.global_takeover = a.enabled === true;
        syncAgentToExpectedForm(agentId);
        return {
          status: {
            ...rec,
            entry_key_present: entryKeyPresent(rec.entry_id),
            form: configFormOf(rec),
            via_gateway: rec.entry_id ? (rec.via_gateway ?? false) : null,
            drift_conflict: rec.drift_conflict ?? false,
          },
          warnings: [],
        };
      },
      // 统一模型库(v2,2026-10-16):list 无参返回全量 provider;
      // upsert({provider, apiKey, clearApiKey})/ delete({id})操作同一数组。
      // upsert 返回 {providers, warnings}(2026-10-07 起的生产 wire 形状,
      // warnings 是收敛警告 sentinel;shim 恒空)、delete 返回最新列表。
      // apiKey 非空 → 写伪 keychain;
      // 空 + clearApiKey → 删 keychain key;空且 clearApiKey 假 = 保留现有 key
      // (对齐生产「key 进 keychain、库文件不存 key」)。
      // 生产 list 的命令层编排是 migrate → adopt(用**变更前**的 provider)→
      // CRUD → sync **全程一把锁**(`run_library_op(List)` 同样跑全量 sync;
      // boot 对账 ReconcileRevoke 同理)—— 打开面板 / boot 读库即完成收敛:
      // via=false 绑定的 legacy kaya 直连配置当场落 Revoke(2026-10-15
      // review F1:早先 shim 这里只 adopt 不 sync,与生产语义分叉)。
      model_library_list: () => {
        migrateAutoProtocols();
        adoptAllBindings();
        syncBoundAgents();
        const recoveryLibrary = sessionStorage.getItem("kaya.test.recoveryLibrary");
        return recoveryLibrary ? JSON.parse(recoveryLibrary) : modelLibraryStore.slice();
      },
      model_library_editor_get: (args) => {
        const { providerId } = args as { providerId: string };
        const provider = modelLibraryStore.find((row) => row.id === providerId);
        if (!provider) throw "model_provider_edit_conflict";
        return structuredClone({ provider, ...editorRecord(providerId) });
      },
      model_library_upsert: (args) => {
        const { provider: p, apiKey, clearApiKey, edit } = args as {
          provider: E2eProvider; apiKey?: string | null; clearApiKey?: boolean;
          edit: { kind: "create" } | { kind: "update"; expected_revision: string; restore_model_ids: string[] };
        };
        const id = p.id || `p_e2e${(++providerSeq).toString(16).padStart(5, "0")}`;
        const i = modelLibraryStore.findIndex((row) => row.id === id);
        const old = modelLibraryStore[i];
        const meta = editorRecord(id);
        if (!edit || (edit.kind === "create" ? !!old : !old || edit.expected_revision !== meta.revision)) {
          throw "model_provider_edit_conflict";
        }
        const ids = new Set(p.models.map((row) => row.id));
        const restore = new Set(edit.kind === "update" ? edit.restore_model_ids : []);
        const required = meta.excluded_model_ids.filter((id) => ids.has(id));
        if ([...restore].some((id) => !required.includes(id))) throw "model_provider_restore_invalid";
        if (required.some((id) => !restore.has(id))) throw "model_provider_restore_required";
        adoptAllBindings();
        const np = structuredClone({ ...p, id });
        if (np.auth_kind === undefined && old) np.auth_kind = old.auth_kind;
        if (np.auth_kind === "api_key") delete np.auth_kind;
        if (old?.legacy_entry_id) np.legacy_entry_id = old.legacy_entry_id;
        if (i >= 0) modelLibraryStore[i] = np;
        else modelLibraryStore.push(np);
        if (!old || JSON.stringify(old) !== JSON.stringify(np) || apiKey || clearApiKey) {
          editorRecords.set(id, { revision: `revision-${++editorRevision}`,
            excluded_model_ids: [...new Set([...meta.excluded_model_ids, ...(old?.models.map((m) => m.id) ?? [])])]
              .filter((id) => !ids.has(id)).sort() });
        }
        if (apiKey) keychainStore.set(`llm_api_key_${id}`, apiKey);
        else if (clearApiKey) keychainStore.delete(`llm_api_key_${id}`);
        syncBoundAgents();
        return { providers: modelLibraryStore.slice(), warnings: [] };
      },
      model_library_delete: (args) => {
        const { id, expectedRevision } = args as { id: string; expectedRevision: string };
        const i = modelLibraryStore.findIndex((row) => row.id === id);
        if (i < 0 || expectedRevision !== editorRecord(id).revision) throw "model_provider_edit_conflict";
        modelLibraryStore.splice(i, 1);
        editorRecords.delete(id);
        keychainStore.delete(`llm_api_key_${id}`);
        oauthStatusStore.delete(id);
        syncBoundAgents();
        return modelLibraryStore.slice();
      },
      model_library_fetch_models: (args) => {
        const { providerId } = args as { providerId: string };
        const provider = modelLibraryStore.find((row) => row.id === providerId);
        if (!provider) throw "model_fetch_stale";
        const override = modelFetchOutcomes.get(providerId) ?? modelFetchOutcomes.get(provider.preset_id ?? "");
        const staticOnly = provider.preset_id === "openai-chatgpt";
        const error = staticOnly ? null : provider.auth_kind === "oauth" && oauthStatusStore.get(providerId)?.state !== "authorized"
          ? "model_fetch_oauth_not_logged_in" : override?.status === "failed" ? override.error ?? "model_fetch_network"
            : override?.status !== "online" ? "model_fetch_network" : null;
        const success = !staticOnly && !error && override?.status === "online";
        return { provider_id: providerId, revision: editorRecord(providerId).revision,
          status: staticOnly ? "static_only" : success ? "online" : "failed",
          model_ids: success ? [...override.models] : [], fetched_at: success ? new Date().toISOString() : null,
          error, skipped_secret_ids: success ? override.skipped_secret_ids ?? 0 : 0 };
      },
      // ─── 2026-10-20(批次一 Task 7):供应商连通性自检 ─────────────────
      // `model_provider_test_connection` 的 mock:返回固定 outcome
      // { status, latency_ms, error }(snake_case),**不写库**(与生产
      // 「不写库」同语义)。默认 = ok;spec 用
      // `__YH_E2E__.setTestConnectionOutcome(providerId, outcome)` 按
      // provider 注入具体态(ok / auth / http_status / timeout /
      // network / skipped_oauth)。
      model_provider_test_connection: (args) => {
        const a = (args ?? {}) as { providerId?: string };
        const providerId = a.providerId ?? "";
        const injected = testConnectionOutcomes.get(providerId);
        if (injected) return injected;
        return { status: "ok", latency_ms: 42, error: null };
      },
      // ─── Phase 3(2026-10-17 Task 7):供应商 OAuth 四命令 ───────────────
      // wire 与生产 `provider_oauth.rs` 同形(内层 snake_case;顶层参数恒
      // `{providerId}`)。start 的 mock 校验链**只到 coming 闸**:provider
      // 存在 → auth_kind=oauth → preset 有 oauth 块 → 非 coming,失败抛
      // 同款固定哨兵。client_id / 端点完整性由生产 `startable_config`
      // 校验(cargo 测试锁定),shim 不复制该层。成功落 pending 并返回
      // 上屏内容(user_code / verification_url / 节奏参数),**零 token /
      // device_code 字段**。
      provider_oauth_start: (args) => {
        const a = (args ?? {}) as { providerId?: string };
        const providerId = a.providerId ?? "";
        const provider = modelLibraryStore.find((p) => p.id === providerId);
        if (!provider) {
          throw new Error(`model_provider_not_found:${providerId}`);
        }
        if (provider.auth_kind !== "oauth") {
          throw new Error("oauth_provider_not_oauth");
        }
        const preset = provider.preset_id
          ? PROVIDER_CATALOG_FIXTURE.find((c) => c.id === provider.preset_id)
          : undefined;
        if (!preset?.oauth || preset.oauth.coming) {
          throw new Error("oauth_not_startable");
        }
        // 2026-10-27(OpenAI ChatGPT 订阅):浏览器 PKCE flow **没有对照码**
        // —— wire 的 user_code 为空串(前端据此不渲染复制行),上屏的是授权
        // URL(交给系统浏览器)。device_code flow 形态不变。
        const browserFlow = preset.oauth.flow === "browser_loopback";
        const userCode = browserFlow ? "" : OAUTH_USER_CODE;
        const verificationUrl = browserFlow
          ? OAUTH_BROWSER_AUTHORIZATION_URL
          : OAUTH_VERIFICATION_URL;
        driveOAuthStatus(providerId, "pending", {
          user_code: userCode,
          verification_url: verificationUrl,
        });
        return {
          provider_id: providerId,
          state: "pending",
          user_code: userCode,
          verification_url: verificationUrl,
          expires_in_secs: OAUTH_EXPIRES_IN_SECS,
          interval_secs: OAUTH_INTERVAL_SECS,
        };
      },
      provider_oauth_status: (args) => {
        const a = (args ?? {}) as { providerId?: string };
        const providerId = a.providerId ?? "";
        const st = oauthStatusOf(providerId);
        return {
          provider_id: providerId,
          state: st.state,
          user_code: st.user_code,
          verification_url: st.verification_url,
          error: st.error,
        };
      },
      // 取消 = abort 轮询 + 清 entry(幂等 no-op;不碰已登录凭据 —— 那是
      // logout;与生产同语义)。
      provider_oauth_cancel: (args) => {
        const a = (args ?? {}) as { providerId?: string };
        oauthStatusStore.delete(a.providerId ?? "");
        return undefined;
      },
      // 退出登录 = 清凭据 + 回 idle;**库文件 / auth_kind 不动**(生产只清
      // keychain token,再跑一次库 List 返回收敛后的 providers)。
      provider_oauth_logout: (args) => {
        const a = (args ?? {}) as { providerId?: string };
        oauthStatusStore.delete(a.providerId ?? "");
        return { providers: modelLibraryStore.slice(), warnings: [] };
      },
      // 2026-10-12 设置页重设计 Task 9:模型总览(生产 model_library.rs::
      // model_library_overview / overview_locked)—— bindings 从 modelConfigStore
      // 反推(生产读库文件顶层 bindings 表;shim 的 modelConfigStore
      // 同时扮演「agent 配置 + 绑定登记」两重角色,见上方注释),key_present 按
      // 当前库条目逐条查伪 keychain;key 本体绝不出 handler(同生产「只回布尔」
      // 契约,读失败按 false 计)。spec 需要特定形状时用
      // setInvokeResult("model_library_overview", …) 覆盖(round-24 机制优先
      // 于本 handler)。
      // §17.2(2026-10-14)+ v2(2026-10-16 Task 6/7):bindings 值与生产同形
      // —— { provider_id, model_id, via_gateway } 对象。
      // 注意 shim 的回填是简化口径(`?? false`);生产回填规则是「网关启用中
      // || 磁盘网关形态」(src-tauri/src/model_library.rs → agent_model_sync.rs
      // backfill_via_gateway)—— 当前 spec 种子都显式给 via_gateway,简化无实害。
      model_library_overview: () => {
        migrateAutoProtocols();
        const bindings: Record<
          string,
          {
            provider_id: string;
            model_id: string | null;
            via_gateway: boolean;
            only_bound_model?: boolean;
            global_takeover?: boolean;
          }
        > = {};
        for (const [agentId, cfg] of Object.entries(modelConfigStore)) {
          if (cfg.entry_id) {
            bindings[agentId] = {
              provider_id: cfg.entry_id,
              model_id: cfg.model_id ?? null,
              via_gateway: cfg.via_gateway ?? false,
              // 2026-10-19(Task 2 / Task 13):两个开关随绑定回传(serde
              // default 缺省 false;shim 显式带 false,与生产缺省一致)。
              only_bound_model: cfg.only_bound_model ?? false,
              global_takeover: cfg.global_takeover ?? false,
            };
          }
        }
        const key_present: Record<string, boolean> = {};
        for (const e of modelLibraryStore) {
          key_present[e.id] = keychainStore.has(`llm_api_key_${e.id}`);
        }
        return { bindings, key_present };
      },
      // 2026-10-12 设置页重设计 Task 9:BYOK 用量探测(生产 src-tauri
      // model_usage.rs + kaya-core usage_probe.rs)。shim 无网络,默认回
      // 「该 provider 不支持用量查询」——对齐生产 host 不在 adapter 表的
      // Unsupported 分支(零外发);余额 / 错误形态(auth 401 等)由 spec 用
      // setInvokeResult("model_usage_probe", …) 覆盖。生产的探测失败语义编码
      // 在返回体 status/error_kind 里(命令恒 resolve),shim 同形不 reject。
      model_usage_probe: () => ({ status: "unsupported" }),
      // 供应商目录(2026-10-16 Task 3,供应商分层):生产是 Rust 编译期内嵌
      // 的 models.dev 蒸馏快照 + overlay 合并视图(纯静态,零运行时外发)。
      // 数据源 = PROVIDER_CATALOG_FIXTURE(文件上方;在线发现的目录快照兜底
      // 读同一份 —— Phase 2 Task 4),供分层 UI 的 PresetPicker 链路用例
      // (model-provider-hierarchy.spec.ts);opencode-go 的取舍:生产蒸馏
      // 条目无 anthropic 端点(openai 族),这里同样只给 chat + openai ——
      // spec 里绑 claude-code 的 anthropic 端点走详情编辑器手工启用,顺带
      // 覆盖「手工补协议切片」路径。
      // 深拷贝返回(2026-10-17 Task 4 review):所有调用方共享同一 fixture
      // 数组,消费方就地排序 / 变异会跨调用污染(含在线兜底的数据源)。
      provider_catalog_list: () => structuredClone(PROVIDER_CATALOG_FIXTURE),
      provider_catalog_contracts: () => structuredClone(PROVIDER_CATALOG_FIXTURE).flatMap((p) =>
        "upstream_flavor" in p ? [{ id: p.id, upstream_flavor: p.upstream_flavor }] : []),
      // AppInfo (round-56, 2026-06-28) —— singleton no-args 命令,
      // 返回 snake_case struct。e2e spec 可以通过 setAppInfo 覆盖默认值。
      get_app_info: () => ({
        version: "1.0.3",
        product_name: "kaya",
        bundle_id: "com.kaya",
        git_commit: "e2e1234",
        build_time: "2026-06-28T14:32:01Z",
        build_mode: "release",
      }),
      // audit trail stubs — default empty; specs override via setAuditSessions / setAuditEvents
      audit_append_event: (args) => {
        // Capture (sessionId, event) so e2e specs can verify what landed
        // in the audit JSONL — used by user-input-guard.spec.ts to assert
        // the recorded text is SCRUBBED, not the raw user input.
        const a = args as { args?: { session_id?: string; event?: { kind: string; text?: string; redactions?: unknown } } };
        if (a?.args?.session_id && a.args.event) {
          auditEvents.push({
            sessionId: a.args.session_id,
            event: a.args.event,
          });
        }
        return undefined;
      },
      audit_list_sessions: () => [],
      audit_read_session: () => [],
      audit_write_report: () => undefined,

      // ── P1 (2026-08-16) chat 控制 tab 授权 commands(Task 9 e2e)────────────
      // fakeInvoke 已把每次调用计入 invokeLog(见 line ~928),这里只给
      // 返回值:respond/revoke 生产端返回 (),list 返回 Vec(空表)。
      control_grant_respond: () => null,
      control_grant_revoke: () => null,
      control_grant_list: () => [],
      // 2026-10-10(感知底座 Task 9):汇报自报链路的三个命令。
      // control_grant_request 三态返回里给「卡已发出」—— 批准分支的 spec
      // 用 __grantForTests 预授权(根本不调本命令),拒绝分支靠这个返回值
      // 走「登记待汇报、退化只读」路径。
      control_grant_request: () => "emitted",
      // agent_command(汇报自报写入):no-op 成功 —— spec 只断言它被调用
      // 过(invokeLog),不需要模拟真实写入。
      agent_command: () => undefined,
      // 2026-10-10(感知底座):kaya 自采 git 摘要 —— e2e 无真实 OSC7 cwd
      // 与仓库,恒返回 unavailable 占位(与生产「无 git」路径同形态)。
      task_repo_digest: () => ({ kind: "unavailable" }),
      // 2026-11-30(项目维度侧栏归组):只读 Git 身份探测、worktree 枚举与 URL 归一化。
      git_project_resolve: (args) => {
        const paths = ((args ?? {}) as { paths?: string[] }).paths ?? [];
        const unique = Array.from(new Set(paths.filter((p) => String(p).trim().length > 0)));
        if (unique.length > 64) {
          throw new Error("git_project_batch_too_large");
        }
        const out: Record<string, unknown> = {};
        for (const p of unique) {
          out[p] = { kind: "directory", canonical_dir: p };
        }
        return out;
      },
      git_project_worktrees: () => [],
      git_project_normalize_url: (args) => {
        const raw = String(((args ?? {}) as { raw?: string }).raw ?? "").trim();
        if (
          !raw ||
          raw.length > 512 ||
          // eslint-disable-next-line no-control-regex
          /[\s\x00-\x1f\x7f]/.test(raw) ||
          raw.startsWith("/") ||
          raw.startsWith(".") ||
          raw.startsWith("~")
        ) {
          throw new Error("invalid_git_repo_url");
        }
        const isValidHost = (h: string): boolean => {
          if (!h || h.length > 253) return false;
          if (h.startsWith("[") && h.endsWith("]")) {
            const inner = h.slice(1, -1);
            return inner.length > 0 && /^[0-9a-fA-F:.]+$/.test(inner);
          }
          if (h.startsWith(".") || h.endsWith(".") || h.startsWith("-") || h.endsWith("-")) {
            return false;
          }
          return /^[A-Za-z0-9.-]+$/.test(h);
        };
        let host = "";
        let rawSegs: string[] = [];
        let isStandardUrl = false;
        const decodeStrictSegment = (seg: string): string => {
          if (/%(?![0-9A-Fa-f]{2})/.test(seg)) throw new Error("invalid_git_repo_url");
          try {
            return decodeURIComponent(seg);
          } catch {
            throw new Error("invalid_git_repo_url");
          }
        };
        const encodeCanonicalSegment = (logical: string): string =>
          encodeURIComponent(logical).replace(
            /[!'()*]/g,
            (ch) => `%${ch.charCodeAt(0).toString(16).toUpperCase().padStart(2, "0")}`,
          );
        const validateLogical = (seg: string) => {
          if (!seg || seg === "." || seg === ".." || /[\\/?#\x00-\x1f\x7f]/.test(seg)) {
            throw new Error("invalid_git_repo_url");
          }
        };
        const containsDisallowedDoubleColon = (trimmed: string): boolean => {
          if (!trimmed.includes("::")) return false;
          const schemePos = trimmed.indexOf("://");
          if (schemePos < 0) return true;
          const scheme = trimmed.slice(0, schemePos).toLowerCase();
          if (scheme !== "https" && scheme !== "http" && scheme !== "ssh" && scheme !== "git") {
            return true;
          }
          const afterScheme = trimmed.slice(schemePos + 3);
          const authorityEndMatch = /[/?#]/.exec(afterScheme);
          const authorityEnd = authorityEndMatch ? authorityEndMatch.index : afterScheme.length;
          const authority = afterScheme.slice(0, authorityEnd);
          const rest = afterScheme.slice(authorityEnd);
          if (rest.includes("::")) return true;
          const atIdx = authority.lastIndexOf("@");
          let hostPort = authority;
          if (atIdx !== -1) {
            const userinfo = authority.slice(0, atIdx);
            if (userinfo.includes("::")) return true;
            hostPort = authority.slice(atIdx + 1);
          }
          if (!hostPort.startsWith("[")) return true;
          const closeBracket = hostPort.indexOf("]");
          if (closeBracket < 0) return true;
          const insideBracket = hostPort.slice(1, closeBracket);
          if (insideBracket.includes("[") || insideBracket.includes("]")) return true;
          const afterBracket = hostPort.slice(closeBracket + 1);
          return afterBracket.includes("::");
        };
        const schemeMatch = /^(https?|ssh|git):\/\/(.+)$/i.exec(raw);
        if (schemeMatch) {
          isStandardUrl = true;
          const beforeQuery = schemeMatch[2]!.split(/[?#]/)[0] ?? "";
          if (beforeQuery.includes("\\")) throw new Error("invalid_git_repo_url");
          const slashIdx = beforeQuery.indexOf("/");
          if (slashIdx < 0) throw new Error("invalid_git_repo_url");
          for (const rawSeg of beforeQuery.slice(slashIdx).split("/").filter(Boolean)) {
            validateLogical(decodeStrictSegment(rawSeg));
          }
          try {
            const parsed = new URL(raw.replace(/^git:\/\//i, "https://").replace(/^ssh:\/\//i, "https://"));
            const defaultPort =
              schemeMatch[1]!.toLowerCase() === "https"
                ? "443"
                : schemeMatch[1]!.toLowerCase() === "http"
                  ? "80"
                  : schemeMatch[1]!.toLowerCase() === "ssh"
                    ? "22"
                    : "9418";
            const hostOnly = parsed.hostname.toLowerCase();
            if (!isValidHost(hostOnly)) throw new Error("invalid_git_repo_url");
            if (containsDisallowedDoubleColon(raw)) {
              throw new Error("invalid_git_repo_url");
            }
            host = hostOnly;
            if (parsed.port && parsed.port !== defaultPort) host = `${host}:${parsed.port}`;
            rawSegs = parsed.pathname.replace(/^\/+|\/+$/g, "").split("/").filter(Boolean);
          } catch {
            throw new Error("invalid_git_repo_url");
          }
        } else {
          if (raw.includes("::")) {
            throw new Error("invalid_git_repo_url");
          }
          if (raw.includes(":") && !/^[A-Za-z]:[\\/]/.test(raw)) {
            let matchedScp = false;
            let scpPath = "";
            for (let atPos = raw.lastIndexOf("@"); atPos !== -1; atPos = raw.lastIndexOf("@", atPos - 1)) {
              const afterAt = raw.slice(atPos + 1);
              const colon = afterAt.indexOf(":");
              if (colon > 0) {
                const h = afterAt.slice(0, colon);
                const p = afterAt.slice(colon + 1);
                if (h && p && !h.includes("/") && !h.includes("\\") && !h.includes("@") && !p.startsWith(":")) {
                  host = h.toLowerCase();
                  scpPath = p;
                  matchedScp = true;
                  break;
                }
              }
            }
            if (!matchedScp) {
              const idx = raw.indexOf(":");
              const h = raw.slice(0, idx);
              const p = raw.slice(idx + 1);
              const hLower = h.toLowerCase();
              const isSingleScheme = /^(file|https?|ssh|git|ftps?|ext|fd|data|mailto|javascript)$/.test(hLower);
              const firstSeg = p.split(/[\\/]/)[0] ?? "";
              if (
                !h || !p || h.includes("/") || h.includes("\\") || h.includes("@") ||
                p.startsWith(":") || p.startsWith("/") || isSingleScheme || firstSeg.includes("@")
              ) {
                throw new Error("invalid_git_repo_url");
              }
              host = hLower;
              scpPath = p;
            }
            if (!isValidHost(host)) throw new Error("invalid_git_repo_url");
            rawSegs = (scpPath.split(/[?#]/)[0] ?? "").replace(/^\/+|\/+$/g, "").split("/").filter(Boolean);
          } else if (/^[A-Za-z0-9._-]+\/[A-Za-z0-9._-]+$/.test(raw)) {
            host = "github.com";
            rawSegs = raw.split("/");
          } else {
            throw new Error("invalid_git_repo_url");
          }
        }
        if (rawSegs.length === 0) throw new Error("invalid_git_repo_url");
        const logicalSegs = rawSegs.map((s) => {
          const decoded = isStandardUrl ? decodeStrictSegment(s) : s;
          validateLogical(decoded);
          return decoded;
        });
        logicalSegs[logicalSegs.length - 1] = logicalSegs[logicalSegs.length - 1]!.replace(/\.git$/i, "");
        validateLogical(logicalSegs[logicalSegs.length - 1]!);
        const finalLogical =
          host === "github.com" ? logicalSegs.map((s) => s.toLowerCase()) : logicalSegs;
        if (host === "github.com" && finalLogical.length < 2) throw new Error("invalid_git_repo_url");
        const repo_name = finalLogical[finalLogical.length - 1]!;
        const repo_key = `${host}/${finalLogical.map(encodeCanonicalSegment).join("/")}`;
        if (repo_key.length > 256) throw new Error("invalid_git_repo_url");
        return { repo_key, repo_name, display_url: `https://${repo_key}` };
      },
      // P2-F1 (2026-08-17): agent_config edit 授权卡片回写,生产端返回 ()。
      agent_config_edit_respond: () => null,

      // ── Debug-capture commands (round-22 e2e) ─────────────────────────────
//
// Round-22 wire-format audit caught a critical regression: the
// round-21 shim used bare `{session_id, ...}` payload but the
// Rust `#[tauri::command]` handlers take `args: DebugXxxArgs`
// — Tauri 2 unwraps the outer `args` envelope from the JS
// payload (i.e. JS sends `{args: {session_id, ...}}`, Rust
// deserializes `DebugXxxArgs` from that inner object). The shim
// now matches the real wire shape so e2e exercises the same
// contract production code uses.
//
// Captures payloads into `debugTurns` so e2e specs can assert
// what landed in the (stubbed) debug-capture JSONL.
      debug_write_turn: (outerArgs) => {
        const a = (outerArgs ?? {}) as { args?: { session_id?: string; turn_index?: number; payload?: unknown; merge_response_only?: boolean } };
        const inner = a?.args ?? {};
        if (inner.session_id !== undefined && inner.turn_index !== undefined && inner.payload !== undefined) {
          debugTurns.push({
            sessionId: inner.session_id,
            turnIndex: inner.turn_index,
            payload: inner.payload,
            mergeResponseOnly: !!inner.merge_response_only,
          });
        }
        return undefined;
      },
      debug_list_sessions: (outerArgs) => {
        // Aggregate from `debugTurns` (would-be JSONL directory).
        const seen = new Map<string, number>();
        for (const t of debugTurns) {
          const cur = seen.get(t.sessionId) ?? 0;
          seen.set(t.sessionId, Math.max(cur, t.turnIndex));
        }
        return Array.from(seen.entries()).map(([sessionId, lastTurnIndex]) => ({
          session_id: sessionId,
          last_turn_index: lastTurnIndex,
          turn_count: debugTurns.filter((t) => t.sessionId === sessionId).length,
          last_captured_at: Date.now(),
        }));
      },
      debug_list_turns: (outerArgs) => {
        const a = (outerArgs ?? {}) as { args?: { session_id?: string } };
        const sid = a?.args?.session_id;
        if (!sid) return [];
        return debugTurns
          .filter((t) => t.sessionId === sid)
          .sort((a2, b) => a2.turnIndex - b.turnIndex)
          .map((t) => ({
            turn_index: t.turnIndex,
            size_bytes: JSON.stringify(t.payload).length,
            captured_at: Date.now(),
          }));
      },
      debug_read_turn: (outerArgs) => {
        const a = (outerArgs ?? {}) as { args?: { session_id?: string; turn_index?: number } };
        const inner = a?.args ?? {};
        if (!inner.session_id || inner.turn_index === undefined) {
          throw "session_id and turn_index required";
        }
        const hit = debugTurns.find(
          (t) => t.sessionId === inner.session_id && t.turnIndex === inner.turn_index,
        );
        if (!hit) throw `turn ${inner.session_id}/${inner.turn_index} not found`;
        return hit.payload;
      },
      debug_purge_all: (outerArgs) => {
        // Tauri 2 dispatches `fn debug_purge_all(_args: DebugListSessionsArgs)`
        // — the handler takes a DebugListSessionsArgs struct, so the JS
        // wire payload is `{args: {}}`. Accept both bare and wrapped
        // forms for forward compatibility (if Rust ever drops the args
        // outer envelope, the shim already works).
        void outerArgs;
        const deletedTurns = debugTurns.length;
        const deletedSessions = new Set(debugTurns.map((t) => t.sessionId)).size;
        debugTurns.length = 0;
        return { deleted_turns: deletedTurns, deleted_sessions: deletedSessions };
      },

      // ── LLM backend commands (Plan A Task 14+) ──────────────────────────────
      llm_turn_lifecycle_snapshot: () => {
        const fixture = JSON.parse(sessionStorage.getItem("kaya.test.turnRecovery") ?? "null");
        return fixture?.snapshot ?? { process_epoch: "e2e-process", registry_revision: 0, watermark: 0, turns: [] };
      },
      llm_attach_current_turn: (outer: unknown) => {
        const args = (outer as { args: Record<string, unknown> }).args;
        const fixture = JSON.parse(sessionStorage.getItem("kaya.test.turnRecovery") ?? "null");
        const turn = fixture?.recovery?.turns?.find((entry: { identity: Record<string, unknown> }) => ["conversation_id", "chat_session_id", "owner_view_id", "turn_id"].every((key) => entry.identity[key] === args[key]) && ["process_epoch", "runtime_turn_id"].every((key) => !args[key] || entry.identity[key] === args[key]));
        return turn ? fixture.recovery : { process_epoch: "e2e-process", watermark: 0, turns: [], messages: [], recovery_unavailable: true };
      },
      llm_turn_recover: (outer: unknown) => {
        const args = (outer as { args: Record<string, unknown> }).args;
        const fixture = JSON.parse(sessionStorage.getItem("kaya.test.turnRecovery") ?? "null");
        const turn = fixture?.recovery?.turns?.find((entry: { identity: Record<string, unknown> }) => Object.keys(entry.identity).every((key) => entry.identity[key] === args[key]));
        return turn ? { ...fixture.recovery, turns: [turn] } : { process_epoch: "e2e-process", watermark: 0, turns: [], messages: [], recovery_unavailable: true };
      },
      llm_turn_detach: () => undefined,
      llm_chat: (args: unknown) => {
        if (llmChatError) throw llmChatError;
        const a = (args ?? {}) as {
          args?: {
            conversation_id?: string;
            user_text?: string;
            options?: Record<string, unknown>;
            // 2026-10-25(PR #131 Task 4):生产 ChatArgs 的回合身份字段
            // (snake_case,与 llmClient.ts 的 wire 一致)。
            turn_id?: string;
            inline_optimize_attempt_id?: string;
          };
        };
        llmChatCalls.push({ cmd: "llm_chat", args });
        // 本回合身份登记:本 mock 之后产出的回合类事件(以及 spec 经
        // emitLlmEvent 手工产出的事件)都由统一出口补上这三个字段。
        registerMockTurn(a.args ?? {});

        const msgId = `m_${Date.now()}_${Math.random().toString(36).slice(2)}`;
        const conversationId = a.args?.conversation_id ?? "c_live";

        // Live mode: call the real OpenAI-compatible API and emit Tauri events.
        // Supports tool calls: when the model returns tool_calls, we execute them
        // via the shim's invoke handlers and send results back in a follow-up request.
        if (liveConfig) {
          const opts = (a.args?.options ?? {}) as Record<string, unknown>;
          const thinkingEnabled = opts.thinking_enabled === true;
          const model = thinkingEnabled
            ? ((opts.reasoning_model as string) || "deepseek-reasoner")
            : ((opts.model as string) || "deepseek-chat");
          const apiKey = liveConfig.apiKey;
          const baseUrl = liveConfig.baseUrl.replace(/\/+$/, "");

          // Tool definitions for the agentic loop (mirrors Rust ToolRegistry)
          const toolDefs: Array<Record<string, unknown>> = [
            {
              type: "function",
              function: {
                name: "run_shell",
                description: "Run a shell command in the user's terminal",
                parameters: {
                  type: "object",
                  properties: {
                    command: { type: "string", description: "Shell command to run" },
                  },
                  required: ["command"],
                },
              },
            },
            {
              type: "function",
              function: {
                name: "list_dir",
                description: "List files in a directory",
                parameters: {
                  type: "object",
                  properties: {
                    path: { type: "string", description: "Directory path" },
                  },
                  required: ["path"],
                },
              },
            },
            {
              type: "function",
              function: {
                name: "probe_env",
                description: "Get environment info",
                parameters: { type: "object", properties: {} },
              },
            },
          ];
          // Round-118 W-3/W-6: when Tavily is live-configured, expose the
          // Tavily tools so the LLM can call them. Mirrors the Rust
          // `tavily::build_tools` lazy-registration path.
          if (tavilyLiveConfig) {
            toolDefs.push({
              type: "function",
              function: {
                name: "tavily_search",
                description: "Search the web via Tavily (max 5 results)",
                parameters: {
                  type: "object",
                  properties: {
                    query: { type: "string" },
                    max_results: { type: "number" },
                    topic: { type: "string", enum: ["general", "news"] },
                    time_range: { type: "string", enum: ["day", "week", "month", "year"] },
                  },
                  required: ["query"],
                },
              },
            });
            toolDefs.push({
              type: "function",
              function: {
                name: "tavily_extract",
                description: "Fetch and parse the full body of a URL via Tavily",
                parameters: {
                  type: "object",
                  properties: {
                    urls: { type: "array", items: { type: "string" } },
                  },
                  required: ["urls"],
                },
              },
            });
          }

          (async () => {
            try {
              const messages: Array<Record<string, unknown>> = [
                { role: "user", content: a.args?.user_text ?? "" },
              ];

              // Agentic loop: keep sending until no more tool calls
              for (let step = 0; step < 5; step++) {
                const resp = await fetch(`${baseUrl}/chat/completions`, {
                  method: "POST",
                  headers: {
                    "Content-Type": "application/json",
                    Authorization: `Bearer ${apiKey}`,
                  },
                  body: JSON.stringify({
                    model,
                    stream: true,
                    messages,
                    tools: toolDefs,
                  }),
                });

                if (!resp.ok) {
                  const errText = await resp.text().catch(() => resp.statusText);
                  emitTauriEvent("llm", {
                    kind: "chat_finished",
                    conversation_id: conversationId,
                    message_id: msgId,
                    finish_reason: "error",
                    error: `API ${resp.status}: ${errText}`,
                    ts: Date.now(),
                  });
                  return;
                }

                const reader = resp.body?.getReader();
                if (!reader) return;
                const decoder = new TextDecoder();
                let buffer = "";
                let assistantContent = "";
                let finishReason: string | null = null;
                // Accumulate tool calls from streamed deltas
                const toolCalls: Array<{
                  index: number;
                  id: string;
                  name: string;
                  arguments: string;
                }> = [];

                while (true) {
                  const { done, value } = await reader.read();
                  if (done) break;
                  buffer += decoder.decode(value, { stream: true });

                  const lines = buffer.split("\n");
                  buffer = lines.pop() ?? "";

                  for (const line of lines) {
                    const trimmed = line.trim();
                    if (!trimmed || !trimmed.startsWith("data: ")) continue;
                    const data = trimmed.slice(6);
                    if (data === "[DONE]") break;

                    try {
                      const chunk = JSON.parse(data) as {
                        choices?: Array<{
                          delta?: {
                            content?: string;
                            reasoning_content?: string;
                            tool_calls?: Array<{
                              index: number;
                              id?: string;
                              function?: { name?: string; arguments?: string };
                            }>;
                          };
                          finish_reason?: string;
                        }>;
                      };
                      const choice = chunk.choices?.[0];
                      if (!choice) continue;

                      if (choice.delta?.content) {
                        assistantContent += choice.delta.content;
                        emitTauriEvent("llm", {
                          kind: "text_delta",
                          conversation_id: conversationId,
                          message_id: msgId,
                          delta: choice.delta.content,
                          ts: Date.now(),
                        });
                      }
                      if (choice.delta?.reasoning_content) {
                        emitTauriEvent("llm", {
                          kind: "reasoning_delta",
                          conversation_id: conversationId,
                          message_id: msgId,
                          delta: choice.delta.reasoning_content,
                          ts: Date.now(),
                        });
                      }
                      if (choice.delta?.tool_calls) {
                        for (const tc of choice.delta.tool_calls) {
                          if (!toolCalls[tc.index]) {
                            toolCalls[tc.index] = {
                              index: tc.index,
                              id: tc.id ?? `tc_${Date.now()}_${tc.index}`,
                              name: tc.function?.name ?? "",
                              arguments: "",
                            };
                          }
                          if (tc.id) toolCalls[tc.index].id = tc.id;
                          if (tc.function?.name) toolCalls[tc.index].name = tc.function.name;
                          if (tc.function?.arguments) toolCalls[tc.index].arguments += tc.function.arguments;
                        }
                      }
                      if (choice.finish_reason) {
                        finishReason = choice.finish_reason;
                      }
                    } catch {
                      // malformed JSON chunk — skip
                    }
                  }
                }

                // If no tool calls, we're done
                if (!toolCalls.length || finishReason !== "tool_calls") {
                  emitTauriEvent("llm", {
                    kind: "chat_finished",
                    conversation_id: conversationId,
                    message_id: msgId,
                    finish_reason: finishReason ?? "stop",
                    error: null,
                    ts: Date.now(),
                  });
                  return;
                }

                // Build assistant message with tool calls for the conversation
                const assistantMsg: Record<string, unknown> = { role: "assistant" };
                if (assistantContent) assistantMsg.content = assistantContent;
                assistantMsg.tool_calls = toolCalls.map((tc) => ({
                  id: tc.id,
                  type: "function",
                  function: { name: tc.name, arguments: tc.arguments },
                }));
                messages.push(assistantMsg);

                // Execute each tool call and emit events
                for (const tc of toolCalls) {
                  let args: Record<string, unknown> = {};
                  try { args = JSON.parse(tc.arguments); } catch { /* */ }

                  emitTauriEvent("llm", {
                    kind: "tool_call_started",
                    conversation_id: conversationId,
                    message_id: msgId,
                    tool_call_id: tc.id,
                    name: tc.name,
                    args,
                    ts: Date.now(),
                  });

                  // Execute via shim's invoke handlers
                  let result: unknown;
                  // Wire shape must match Rust `ToolErrorInfo` (events.rs):
                  // `{ code, message, isPermanent }`. llmEventListener.ts:338
                  // reads `evt.error.message` and `evt.error.isPermanent` —
                  // emitting a bare string here would make tc.error undefined
                  // and the .tc-error-banner silently fail to render. Same
                  // wire shape the 4 chat.spec.ts tests were fixed to emit.
                  let error:
                    | { code: string; message: string; isPermanent: boolean }
                    | null = null;
                  try {
                    result = await fakeInvoke(tc.name, { args });
                  } catch (err) {
                    error = {
                      code: "tool_execution_error",
                      message: String(err),
                      isPermanent: true,
                    };
                  }

                  emitTauriEvent("llm", {
                    kind: "tool_call_completed",
                    conversation_id: conversationId,
                    message_id: msgId,
                    tool_call_id: tc.id,
                    result: typeof result === "string"
                      ? { output: result }
                      : (result ?? { output: "" }),
                    error,
                    ts: Date.now(),
                  });

                  // Add tool result to conversation
                  messages.push({
                    role: "tool",
                    tool_call_id: tc.id,
                    content: error
                      ? `Error: ${error}`
                      : typeof result === "string"
                        ? result
                        : JSON.stringify(result),
                  });
                }
                // Loop continues — follow-up request with tool results
              }

              // Exhausted tool steps
              emitTauriEvent("llm", {
                kind: "chat_finished",
                conversation_id: conversationId,
                message_id: msgId,
                finish_reason: "length",
                error: "Max tool steps reached",
                ts: Date.now(),
              });
            } catch (err) {
              emitTauriEvent("llm", {
                kind: "chat_finished",
                conversation_id: conversationId,
                message_id: msgId,
                finish_reason: "error",
                error: String(err),
                ts: Date.now(),
              });
            }
          })();
        }

        return msgId;
      },
      llm_abort: () => undefined,
      // 快速决策层(2026-09-22,Phase 1-c):保留给仍显式调用 llmDecide 的
      // 场景。coding watcher 不再自动调用;默认返回高置信放行答案。
      llm_decide: () => ({
        answers: [{ id: "worth_notify", choice: null, noul: 0.95, confidence: 0.9 }],
      }),
      // ─── Search providers (Round-118, W-3/W-6) ────────────────────────
      // Mirrors `src-tauri/src/search_providers.rs`. The Rust handlers
      // are async + require HTTP I/O; in this shim they're sync, but the
      // tool-call dispatch in llm_chat's live agent loop calls the
      // tavily_search / tavily_extract handlers below (async via the
      // dispatcher's `await fakeInvoke(...)` path).
      search_set_config: (args: unknown) => {
        const a = (args ?? {}) as {
          args?: { tavily_api_key?: string; tavily_search_enabled?: boolean; tavily_extract_enabled?: boolean };
        };
        const k = a.args?.tavily_api_key?.trim();
        if (k) {
          tavilyLiveConfig = { apiKey: k };
        } else {
          tavilyLiveConfig = null;
        }
      },
      search_test_connection: async (args: unknown) => {
        // Round-118 W-3: real Tavily probe. Mirrors
        // `src-tauri/src/search_providers.rs::search_test_connection`.
        const a = (args ?? {}) as { args?: { tavily_api_key?: string } };
        const apiKey = a.args?.tavily_api_key ?? "";
        if (!apiKey) throw "API key 不能为空";
        try {
          const resp = await fetch("https://api.tavily.com/search", {
            method: "POST",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify({
              api_key: apiKey,
              query: "test",
              max_results: 1,
              search_depth: "basic",
            }),
          });
          if (!resp.ok) {
            const errText = await resp.text().catch(() => resp.statusText);
            throw `Tavily HTTP ${resp.status}: ${errText.slice(0, 200)}`;
          }
        } catch (err) {
          throw String(err);
        }
      },
      tavily_search: async (args: unknown) => {
        // Round-118 W-3: real Tavily /search. Falls back to error string
        // if not live-configured.
        if (!tavilyLiveConfig) {
          throw "tavily_search called but TAVILY_API_KEY not configured";
        }
        const a = (args ?? {}) as { args?: Record<string, unknown> };
        const query = (a.args?.query as string) ?? "";
        if (!query) throw "tavily_search: query is required";
        const body: Record<string, unknown> = {
          api_key: tavilyLiveConfig.apiKey,
          query,
          search_depth: "basic",
          max_results: (a.args?.max_results as number) ?? 5,
          include_answer: false,
        };
        if (a.args?.topic) body.topic = a.args.topic;
        if (a.args?.time_range) body.time_range = a.args.time_range;
        if (a.args?.include_domains) body.include_domains = a.args.include_domains;
        const resp = await fetch("https://api.tavily.com/search", {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify(body),
        });
        if (!resp.ok) {
          const errText = await resp.text().catch(() => resp.statusText);
          throw `Tavily HTTP ${resp.status}: ${errText.slice(0, 200)}`;
        }
        const data = await resp.json();
        // Return as a plain JSON-string so the tool-call result wire format
        // matches the Rust TavilySearchTool::execute output (formatted text).
        return JSON.stringify(data);
      },
      tavily_extract: async (args: unknown) => {
        if (!tavilyLiveConfig) {
          throw "tavily_extract called but TAVILY_API_KEY not configured";
        }
        const a = (args ?? {}) as { args?: { urls?: string[] } };
        const urls = a.args?.urls ?? [];
        if (!urls.length) throw "tavily_extract: urls is required";
        const resp = await fetch("https://api.tavily.com/extract", {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({
            api_key: tavilyLiveConfig.apiKey,
            urls,
          }),
        });
        if (!resp.ok) {
          const errText = await resp.text().catch(() => resp.statusText);
          throw `Tavily HTTP ${resp.status}: ${errText.slice(0, 200)}`;
        }
        const data = await resp.json();
        return JSON.stringify(data);
      },
      llm_new_conversation: () => {
        // In E2E tests, always return "c_e2e" so that emitLlmEvent calls
        // using hardcoded "c_e2e" conversation_id will match the frontend's
        // currentConversationId set by llmNewConversation() -> setCurrentConversationId
        const newId = "c_e2e";
        // Auto-set the frontend's currentConversationId so subsequent emitLlmEvent
        // calls from the same test can use the same conversation_id
        const w = window as unknown as Record<string, unknown>;
        const store = w.__zustandStore__ as { getState: () => { setCurrentConversationId: (id: string) => void } } | undefined;
        store?.getState()?.setCurrentConversationId(newId);
        return newId;
      },
      // llm_get_history + llm_list_conversations removed in round-11
      // (no production consumer — see Tauri command file for the
      // removal note).
    };

    // ── 回合身份透传(2026-10-25,PR #131 Task 4)──────────────────────────
    //
    // 生产链:前端 listener 为每次回合铸造 `turnId`,`ChatArgs.turn_id` /
    // `inline_optimize_attempt_id` 随 `llm_chat` 上行,Rust 的
    // `IdentifiedLlmEventSink` 在事件出口把它们(外加 `turn_origin =
    // "desktop"`)补到本回合**全部**回合类事件上。e2e 的 mock 必须走同一条
    // 路径 —— 否则 spec 手工 emit 的事件永远是无身份旧 wire,身份路由 /
    // finish 归属闸在 e2e 里得不到覆盖(mock 比生产宽松,回归漏网)。
    //
    // 语义(与生产装饰器「只补缺、不覆盖」对齐):
    //   - `llm_chat` 一被调用即登记「打开的回合」(会话 + 上行身份);
    //   - 统一出口 `emitTauriEvent("llm", …)` 为**同会话**的回合类事件逐字段
    //     补缺失身份,已有值不覆盖;显式非 desktop 来源的 IM / peer 手工
    //     fixture 整事件原样透传;
    //   - 该回合自己的 `chat_finished` 出口即关闭登记:此后同会话的手工
    //     事件回到无身份旧 wire(legacy 兼容路径,`llm-turn-identity.spec.ts`
    //     有显式用例锁它);非 desktop 或身份失配的 finish 不得误关登记。
    //
    // 为什么按会话匹配:mock 无法知道一条手工事件属于哪个回合,只能按
    // 「同会话最近一次打开的回合」推断。跨会话的手工事件(IM 镜像会话
    // `c_peer_*` / 另一会话)恒不补身份。
    type MockTurnIdentity = {
      conversationId: string;
      turnId?: string;
      inlineOptimizeAttemptId?: string;
    };
    const openTurns: MockTurnIdentity[] = [];
    /** 出口快照 —— spec 用它断言身份真的上了 wire。 */
    const emittedLlmEvents: Array<Record<string, unknown>> = [];
    /** 出口补身份的回合类事件:七类回合事件 + 提案(与 Rust 装饰器同表)。 */
    const TURN_IDENTITY_KINDS = new Set<string>([
      "user_message_committed",
      "text_delta",
      "reasoning_delta",
      "tool_call_started",
      "tool_call_completed",
      "assistant_finished",
      "chat_finished",
      "agent_config_optimize_proposed",
    ]);

    function registerMockTurn(inner: {
      conversation_id?: string;
      turn_id?: string;
      inline_optimize_attempt_id?: string;
    }): void {
      const conversationId = inner.conversation_id ?? "";
      // 同一会话同时只跑一个桌面回合(生产由 llmStreaming 保证);换轮即替换。
      const existing = openTurns.findIndex(
        (t) => t.conversationId === conversationId,
      );
      if (existing >= 0) openTurns.splice(existing, 1);
      openTurns.push({
        conversationId,
        turnId: inner.turn_id,
        inlineOptimizeAttemptId: inner.inline_optimize_attempt_id,
      });
    }

    function openTurnFor(
      conversationId: string,
    ): MockTurnIdentity | undefined {
      for (let i = openTurns.length - 1; i >= 0; i -= 1) {
        if (openTurns[i].conversationId === conversationId) return openTurns[i];
      }
      return undefined;
    }

    function closeMockTurn(event: Record<string, unknown>): void {
      const origin =
        typeof event.turn_origin === "string" ? event.turn_origin : "";
      if (origin && origin !== "desktop") return;
      const turnId = typeof event.turn_id === "string" ? event.turn_id : "";
      const inlineAttemptId =
        typeof event.inline_optimize_attempt_id === "string"
          ? event.inline_optimize_attempt_id
          : "";
      const conversationId =
        typeof event.conversation_id === "string" ? event.conversation_id : "";
      const idx = openTurns.findIndex((turn) => {
        if (turn.conversationId !== conversationId) return false;
        if (turnId) return turn.turnId === turnId;
        if (inlineAttemptId) {
          return turn.inlineOptimizeAttemptId === inlineAttemptId;
        }
        return true;
      });
      if (idx >= 0) openTurns.splice(idx, 1);
    }

    /** 出口补身份 + 记录 wire 快照。 */
    function stampLlmEvent(payload: unknown): unknown {
      if (!payload || typeof payload !== "object") return payload;
      const event = payload as Record<string, unknown>;
      const kind = typeof event.kind === "string" ? event.kind : "";
      let outgoing = event;
      if (TURN_IDENTITY_KINDS.has(kind)) {
        const origin =
          typeof event.turn_origin === "string" ? event.turn_origin : "";
        const turn =
          origin && origin !== "desktop"
            ? undefined
            : openTurnFor(
                typeof event.conversation_id === "string"
                  ? event.conversation_id
                  : "",
              );
        if (turn) {
          outgoing = {
            ...event,
            ...(event.turn_id === undefined && turn.turnId !== undefined
              ? { turn_id: turn.turnId }
              : {}),
            ...(event.turn_origin === undefined
              ? { turn_origin: "desktop" }
              : {}),
            ...(event.inline_optimize_attempt_id === undefined &&
            turn.inlineOptimizeAttemptId !== undefined
              ? {
                  inline_optimize_attempt_id: turn.inlineOptimizeAttemptId,
                }
              : {}),
          };
        }
      }
      emittedLlmEvents.push(outgoing);
      if (kind === "chat_finished") closeMockTurn(outgoing);
      return outgoing;
    }

    // Helper: emit a Tauri event to all registered listeners on a channel.
    // Used by both __YH_E2E__.emitLlmEvent (test-driven) and the live llm_chat handler.
    // `llm` 是唯一带回合身份的通道 —— 补身份与 wire 快照都收敛在这一个出口。
    function emitTauriEvent(channel: string, payload: unknown): void {
      const outgoing = channel === "llm" ? stampLlmEvent(payload) : payload;
      const ls = eventListeners.get(channel) ?? [];
      for (const l of ls) l({ payload: outgoing });
    }

    // 本机显式保存与 idle-edge 自动应用共用配置结果，命令来源仍独立记入日志。
    invokeHandlers.agent_runtime_config_apply_user = invokeHandlers.agent_runtime_config_apply;
    invokeHandlers.agent_launch_observation = () => ({ state: "unknown", generation: null });
    invokeHandlers.agents_observation_snapshot = () => [];
    invokeHandlers.agents_observation_get = (args) => ({
      installation: { target_id: "test-target", agent_id: (args as {agentId: string}).agentId, agent_version: "", config_location: "test config", revision: "0", state: "not_enabled", support: "experimental", compatibility: "experimental", known_good_versions: [], can_enable: true, reason_code: null, helper_path: null, capabilities: [] },
      instances: [], installed_version: "", current_version: null, compatibility_rejected_events: 0, capability_rejected_events: 0, unbound_events: 0, channel_available: true,
    });
    invokeHandlers.agents_observation_check = invokeHandlers.agents_observation_get;

    const fakeInvoke = async (cmd: string, args?: unknown): Promise<unknown> => {
      invokeLog.push({ cmd, args });
      // 2026-09-10 R11:显式失败注入(语法上等价于 Rust 命令返回 Err)。
      // 优先级最高 —— 用于覆盖「命令失败时前端如何应对」的路径,例如
      // model_library_upsert 失败 → 旧 chat profile 上推失败、重试素材必须
      // 留在 localStorage 里(见 model-library.spec.ts)。
      if (failCommands.has(cmd)) {
        throw new Error(failCommands.get(cmd));
      }
      // Round-24: per-command mock override wins over the
      // per-command handler. Used by e2e specs to stub
      // return values without rebuilding the handler.
      if (invokeMockResult.has(cmd)) {
        return invokeMockResult.get(cmd);
      }
      const handler = invokeHandlers[cmd];
      if (!handler) {
        // v2.1.10 review R2:未 mock 命令静默返回 undefined 会让「前端调了
        // shim 没接线的命令」类问题完全无迹可查 —— 加 warn 显性化(只警告,
        // 不改变返回 undefined 的行为,不断言 console 的 spec 不受影响)。
        console.warn(
          `[tauri-shim] no mock handler for command "${cmd}", returning undefined`,
        );
        return undefined;
      }
      return handler(args);
    };

    // v1.1.7:@tauri-apps/plugin-opener → invoke('plugin:opener|open_url', { url })
    // shim 一个跟真实 plugin-行为一致的 handler:记到 invocationLog + 一个
    // 全局 side-channel(window.__YH_E2E__.lastExternalUrl)让 chat.spec.ts
    // 验证 chat 中点链接真的经过 opener(而不是 WKWebView 内导航毁掉 kaya)。
    invokeHandlers["plugin:opener|open_url"] = (args: unknown) => {
      const a = (args ?? {}) as { url?: string };
      const url = typeof a.url === "string" ? a.url : "";
      const w = window as unknown as Record<string, unknown>;
      const yhe = (w.__YH_E2E__ ?? {}) as Record<string, unknown>;
      yhe.lastExternalUrl = url;
      yhe.externalUrlCalls =
        typeof yhe.externalUrlCalls === "number" ? yhe.externalUrlCalls + 1 : 1;
      w.__YH_E2E__ = yhe;
      return undefined;
    };

    // ——— Stub Tauri internals 让 @tauri-apps/api/core 的 invoke 走 fakeInvoke ———
    // Tauri 2 internal:invoke 通过 window.__TAURI_INTERNALS__.invoke 或 IPC 通道
    // 我们直接 expose 一个全局,然后由前端的 mock 模块去用 —— 但前端代码用的是
    // @tauri-apps/api,所以更稳的做法是在前端代码里加一个 e2e detect。
    //
    // 这里走 Tauri 2 实际机制:暴露 __TAURI_INTERNALS__.invoke,让 @tauri-apps/api 的
    // invoke 调它(查 node_modules 源:invoke() 会 await __TAURI_INTERNALS__.invoke())。
    (window as unknown as Record<string, unknown>).__TAURI_INTERNALS__ = {
      invoke: fakeInvoke,
      transformCallback: (fn: (...args: unknown[]) => unknown) => {
        const id = Math.floor(Math.random() * 1e9);
        const w = window as unknown as Record<string, unknown>;
        const cbKey = `_tauri_cb_${id}`;
        w[cbKey] = fn;
        return id;
      },
      unregisterCallback: (id: number) => { delete (window as unknown as Record<string, unknown>)[`_tauri_cb_${id}`]; },
      plugins: {},
      metadata: { currentWindow: { label: "main" }, currentWebview: { label: "main" } },
    };

    // listen() 在 @tauri-apps/api/event 里实现为 invoke('plugin:event|listen', …)
    // 我们劫持那个 plugin call:
    invokeHandlers["plugin:event|listen"] = (args) => {
      const { event, handler } = (args ?? {}) as {
        event: string;
        handler?: number;
      };
      // 不实际链路,记录:e2e spec 用 sendShellOutput 驱动 callback
      const listeners = eventListeners.get(event) ?? [];
      // 我们没法直接拿到 fn —— Tauri 用 transformCallback id 派发
      // 这里走另一条路:expose 一个 __dispatchEvent
      listeners.push((p) => {
        // 通过暴露的 __TAURI_INTERNALS__.plugins 找回 callback —— 实际场景下,
        // Tauri runtime emit 后会调注册的 callback fn(p)。
        // 我们模拟:直接把 payload 派发给 transformCallback id 注册的 fn。
        const w = window as unknown as Record<string, unknown>;
        const fn = w[`_tauri_cb_${handler}`] as
          | ((arg: unknown) => unknown)
          | undefined;
        if (fn) fn(p);
      });
      eventListeners.set(event, listeners);
      // 返回一个 unlisten event id(简单返 listener 索引)
      return Promise.resolve(listeners.length - 1);
    };
    invokeHandlers["plugin:event|unlisten"] = () => undefined;

    // Round-130: yunhouai.com auth (e2e 默认登录态)
    //
    // 大部分 e2e 是测 chat / llm 流式响应，期望 chat composer 可用。
    // 默认返回 trial active snapshot（5 天后到期），跟 fetch_entitlement_mock 一致。
    // 单独的 auth-flow.spec.ts 自己 mock 各种过期/订阅状态。
    invokeHandlers["auth_get_snapshot"] = () => {
      const now = new Date();
      const expires = new Date(now.getTime() + 5 * 86400000);
      return {
        user_id: "usr_e2e",
        provider: "wechat",
        nickname: "e2e user",
        email: "e2e@example.com",
        plan: "trial",
        status: "active",
        has_access: true,
        trial_started_at: now.toISOString(),
        trial_expires_at: expires.toISOString(),
        subscription_expires_at: null,
        verified_at: now.toISOString(),
      };
    };
    invokeHandlers["auth_check_entitlement"] = invokeHandlers["auth_get_snapshot"];

    // ─── 云端 Token 用量上传(2026-10-26,Task 5)────────────────────────
    // wire 与生产 `src-tauri/src/usage_upload_tauri.rs::UsageUploadStatus`
    // 同形(snake_case 字段 + 七个可空字段恒为 null)。
    //
    // **默认态 = 关闭**:`enabled: false` ⇒ 前端零上传,所有旧 e2e 因此
    // 不受本特性影响(不会有任何 batch / backfill / devices 调用)。
    // 「当前 consent 版本」由 shim 常量持有:`usage_upload_set_enabled`
    // 只有在 `consentVersion` 逐字等于当前版本时才允许开启(与 Rust 的
    // `usage_upload_consent_required` 闸同形)。
    const USAGE_UPLOAD_CONSENT_VERSION = "kaya-usage-upload-v2";
    type E2eUsageUploadStatus = {
      enabled: boolean;
      consent_required: boolean;
      consent_version: string;
      device_id: string | null;
      bucket_size: string | null;
      backfill_pending: boolean;
      last_sync_at: string | null;
      last_error: string | null;
      last_result: string | null;
      last_result_buckets: number | null;
      last_result_reason: string | null;
      waiting_until: string | null;
      revoked: boolean;
      syncing: boolean;
      paused_reason: string | null;
      backfill_suppression_reason: string | null;
      backfill_history_available: boolean;
      history_scope: string | null;
      consent_scope: string | null;
      history_not_before: string | null;
    };
    const usageUploadState: E2eUsageUploadStatus = {
      enabled: false,
      consent_required: true,
      consent_version: "",
      device_id: null,
      bucket_size: null,
      backfill_pending: false,
      last_sync_at: null,
      last_error: null,
      last_result: null,
      last_result_buckets: null,
      last_result_reason: null,
      waiting_until: null,
      revoked: false,
      syncing: false,
      paused_reason: null,
      backfill_suppression_reason: null,
      backfill_history_available: false,
      history_scope: "shim-history-initial",
      consent_scope: "shim-consent-initial",
      history_not_before: null,
    };
    invokeHandlers["usage_upload_get_status"] = () => ({
      ...usageUploadState,
    });
    invokeHandlers["usage_upload_set_enabled"] = (args: unknown) => {
      const a = (args ?? {}) as {
        enabled?: boolean;
        expectedScope?: string;
        consentVersion?: string | null;
      };
      if (a.enabled === true) {
        if (!a.expectedScope || a.expectedScope !== usageUploadState.consent_scope) throw new Error("usage_upload_history_scope_changed");
        // consent 版本不匹配 ⇒ 生产同样返回 Err(fail-closed)。
        if (a.consentVersion !== USAGE_UPLOAD_CONSENT_VERSION) {
          throw new Error("usage_upload_consent_required");
        }
        usageUploadState.enabled = true;
        usageUploadState.consent_required = false;
        usageUploadState.consent_version = USAGE_UPLOAD_CONSENT_VERSION;
        usageUploadState.device_id = "d_e2e0000000000001";
        usageUploadState.bucket_size = "hour";
        usageUploadState.revoked = false;
        if (usageUploadState.backfill_suppression_reason === "legacy_unverified") {
          usageUploadState.backfill_pending = false;
          usageUploadState.paused_reason = null;
          usageUploadState.backfill_history_available = true;
          usageUploadState.history_scope = "shim-legacy-confirmed-new-window";
        }
      } else {
        // 关开关 = 只停本机上传;**不删云端数据**(生产没有 DELETE)。
        usageUploadState.enabled = false;
        usageUploadState.backfill_pending = false;
      }
      return { ...usageUploadState };
    };
    // 显式回填最近 30 天本机历史(2026-10-30):解除「换账号」的回填
    // 抑制 + 事件下界 ⇒ 回填窗口恢复。shim 只回显状态变化,不做网络。
    invokeHandlers["usage_upload_backfill_history"] = (args: unknown) => {
      const scope = (args as { expectedScope?: string } | null)?.expectedScope;
      if (!scope || scope !== usageUploadState.history_scope) throw new Error("usage_upload_history_scope_changed");
      if (usageUploadState.revoked || usageUploadState.backfill_suppression_reason === "revoked") throw new Error("usage_upload_device_revoked");
      if (!usageUploadState.enabled) return { ...usageUploadState };
      usageUploadState.backfill_suppression_reason = null;
      usageUploadState.backfill_history_available = false;
      usageUploadState.history_scope = null;
      usageUploadState.backfill_pending = true;
      return { ...usageUploadState };
    };
    invokeHandlers["usage_upload_sync_now"] = () => {
      if (!usageUploadState.enabled) return { ...usageUploadState };
      usageUploadState.last_sync_at = new Date()
        .toISOString()
        .replace(/\.\d{3}Z$/, "Z");
      usageUploadState.last_error = null;
      usageUploadState.last_result = "no_new_data";
      usageUploadState.last_result_buckets = null;
      usageUploadState.last_result_reason = null;
      usageUploadState.waiting_until = null;
      usageUploadState.backfill_pending = false;
      return { ...usageUploadState };
    };

    // 内置模型目录(model picker,2026-09-28,chat_models_tauri.rs):
    // 默认「功能未启用」—— picker 隐藏,与未接线时前端 unavailable 退避
    // 的最终效果一致,但不污染退避状态、不打 console.warn。spec 用
    // setInvokeResult("chat_models_list", …) 覆写(round-24 机制优先于
    // 本 handler)。
    invokeHandlers["chat_models_list"] = () => ({
      status: "not_enabled",
      models: [],
    });

    // 2026-08-10:keychain 命令(secret_tauri.rs)。行为对齐 Rust 侧:
    // secret_get 无条目返回 null;secret_set / secret_delete 返回 void。
    // key 白名单 ^[a-z0-9_]{1,64}$ 由 Rust 校验,e2e mock 不需要复刻。
    invokeHandlers["secret_get"] = (args: unknown) => {
      const a = (args ?? {}) as { key?: string };
      return typeof a.key === "string" ? (keychainStore.get(a.key) ?? null) : null;
    };
    invokeHandlers["secret_set"] = (args: unknown) => {
      const a = (args ?? {}) as { key?: string; value?: string };
      if (typeof a.key === "string") keychainStore.set(a.key, a.value ?? "");
      return undefined;
    };
    invokeHandlers["secret_delete"] = (args: unknown) => {
      const a = (args ?? {}) as { key?: string };
      if (typeof a.key === "string") keychainStore.delete(a.key);
      return undefined;
    };

    // 2026-10-29 应用级代理 Task 5:wire 形状对齐 src-tauri/src/
    // proxy_tauri.rs::ProxySetArgs —— set 收 `{ args: { config, password,
    // clear_password, expected_revision, advanced_passwords,
    // clear_advanced_passwords } }`,get 无参。密码值只在局部变量里判一下语义,
    // 绝不写进 proxyConfigStore / sessionStorage / 返回值。
    const proxySnapshot = (hasPassword: boolean | null = proxyPasswordPresent): ProxyConfigSnapshot => ({
      config: proxyPublicConfig(), has_password: hasPassword,
      advanced_has_password: { ...proxyAdvancedPasswordPresent }, unavailable: null,
      revision: proxyRevision, needs_apply: proxyAppliedRevision !== proxyRevision,
      legacy_bypass_ignored: 0,
    });
    const persistProxyFixture = () => {
      try {
        sessionStorage.setItem(PROXY_CONFIG_SESSION_KEY, JSON.stringify(proxyConfigStore));
        sessionStorage.setItem(PROXY_PASSWORD_FLAG_KEY, proxyPasswordPresent ? "1" : "0");
        sessionStorage.setItem(PROXY_ADVANCED_PASSWORD_FLAGS_KEY, JSON.stringify(proxyAdvancedPasswordPresent));
        sessionStorage.setItem(PROXY_REVISION_SESSION_KEY, proxyRevision);
        sessionStorage.setItem(PROXY_PENDING_SESSION_KEY, proxyCredentialPending ? "1" : "0");
      } catch { /* 保持内存态；从不保存密码原文。 */ }
    };
    invokeHandlers["proxy_config_get"] = () => proxySnapshot();
    invokeHandlers["proxy_config_set"] = (outerArgs: unknown) => {
      const a = (outerArgs ?? {}) as {
        args?: {
          config?: Partial<E2eProxyConfig>;
          password?: string | null;
          clear_password?: boolean;
          expected_revision?: string | null;
          advanced_passwords?: Partial<Record<E2eProxyProtocol, string | null>>;
          clear_advanced_passwords?: E2eProxyProtocol[];
        };
      };
      const inner = a.args ?? {};
      const cfg = inner.config ?? {};
      const password =
        typeof inner.password === "string" && inner.password.length > 0
          ? inner.password
          : null;
      const clear = inner.clear_password === true;
      if (password && clear) {
        throw new Error("proxy password update and clear_password are ambiguous");
      }
      const protocols: E2eProxyProtocol[] = ["http", "https", "socks5"];
      const advancedPassword = (protocol: E2eProxyProtocol) => {
        const value = inner.advanced_passwords?.[protocol];
        return typeof value === "string" && value.length > 0 ? value : null;
      };
      const advancedClear = (protocol: E2eProxyProtocol) =>
        inner.clear_advanced_passwords?.includes(protocol) === true;
      const advancedKeep = (protocol: E2eProxyProtocol) =>
        advancedPassword(protocol) === null && !advancedClear(protocol);
      for (const protocol of protocols) {
        if (advancedPassword(protocol) && advancedClear(protocol)) {
          throw new Error("advanced proxy password update and clear are ambiguous");
        }
      }
      const perProtocol = cfg.per_protocol === true;
      if (perProtocol && (password !== null || clear)) {
        throw new Error("legacy proxy credentials cannot change in per-protocol mode");
      }
      if (!perProtocol && protocols.some((protocol) => !advancedKeep(protocol))) {
        throw new Error("advanced proxy credentials require per-protocol mode");
      }
      const protocol: E2eProxyProtocol =
        cfg.protocol === "https" || cfg.protocol === "socks5" ? cfg.protocol : "http";
      const endpoint = (value: Partial<E2eProxyEndpoint> | undefined): E2eProxyEndpoint => ({
        enabled: value?.enabled === true,
        host: typeof value?.host === "string" ? value.host : "",
        port: typeof value?.port === "number" ? value.port : 0,
        auth_enabled: value?.auth_enabled === true,
        username: typeof value?.username === "string" ? value.username : "",
      });
      // 先算成局部值并用局部值校验,通过后才提交模块状态 —— 被拒绝的保存
      // 不能留下 Rust 永远不会有的半套状态。
      const nextConfig: E2eProxyConfig = {
        enabled: cfg.enabled === true,
        protocol,
        host: typeof cfg.host === "string" ? cfg.host : "",
        port: typeof cfg.port === "number" ? cfg.port : 0,
        auth_enabled: cfg.auth_enabled === true,
        username: typeof cfg.username === "string" ? cfg.username : "",
        bypass: Array.isArray(cfg.bypass)
          ? cfg.bypass.filter((entry): entry is string => typeof entry === "string")
          : [],
        direct_scopes: Array.isArray(cfg.direct_scopes)
          ? cfg.direct_scopes.filter((entry): entry is E2eProxyConfig["direct_scopes"][number] =>
            ["models", "gateway", "account", "usage", "search", "channels", "remote", "updates"].includes(entry))
          : [],
        per_protocol: perProtocol,
        http: endpoint(cfg.http),
        https: endpoint(cfg.https),
        socks5: endpoint(cfg.socks5),
      };
      if (nextConfig.enabled && perProtocol &&
          !nextConfig.http.enabled && !nextConfig.https.enabled && !nextConfig.socks5.enabled) {
        throw new Error("advanced proxy mode requires at least one endpoint");
      }
      const keep = password === null && !clear;
      const sourceMatches = inner.expected_revision === proxyRevision;
      const requiredAdvanced = protocols.filter((protocol) =>
        nextConfig.enabled && perProtocol && nextConfig[protocol].enabled && nextConfig[protocol].auth_enabled);
      const requiredKeep = perProtocol
        ? requiredAdvanced.some((protocol) => advancedKeep(protocol))
        : nextConfig.enabled && nextConfig.auth_enabled && keep;
      if (requiredKeep && (!sourceMatches || proxyCredentialPending)) {
        throw new Error("proxy_credential_revision_mismatch");
      }
      const nextPasswordPresent = password ? true : clear ? false : proxyPasswordPresent;
      const nextAdvancedPresent = { ...proxyAdvancedPasswordPresent };
      for (const protocol of protocols) {
        if (advancedPassword(protocol)) nextAdvancedPresent[protocol] = true;
        if (advancedClear(protocol)) nextAdvancedPresent[protocol] = false;
      }
      if (perProtocol && requiredAdvanced.some((protocol) => !nextAdvancedPresent[protocol])) {
        throw new Error("advanced proxy password must not be empty when auth is enabled");
      }
      if (!perProtocol && nextConfig.enabled && nextConfig.auth_enabled && !nextPasswordPresent) {
        throw new Error("proxy password must not be empty when proxy auth is enabled");
      }
      proxyConfigStore = nextConfig;
      proxyPasswordPresent = nextPasswordPresent;
      proxyAdvancedPasswordPresent = nextAdvancedPresent;
      const relevantKeep = perProtocol ? protocols.some(advancedKeep) : keep;
      proxyCredentialPending = relevantKeep && (proxyCredentialPending || !sourceMatches);
      proxyRevision = crypto.randomUUID();
      proxyAppliedRevision = proxyRevision;
      persistProxyFixture();
      return proxySnapshot(keep && !(nextConfig.enabled && nextConfig.auth_enabled) ? null : proxyPasswordPresent);
    };

    // ── IM channel(2026-08-21 Task 9 e2e)────────────────────────────────
    // wire 契约对齐 src-tauri/src/channel_tauri.rs + src/lib/channelClient.ts:
    // channel_start 收 `{args:{...}}`(ChannelStartArgs,snake_case 无
    // rename_all);stop / status 无业务参数。start 的完整入参记录进
    // lastChannelStartArgs,spec 经 getLastChannelStartArgs() 断言
    // snake_case 形状(与 Rust ChannelStartArgs 字段逐字对齐是本测试的
    // 核心价值 —— camelCase 漂移在这里直接红)。
    let lastChannelStartArgs: unknown = null;
    invokeHandlers["channel_start"] = (args: unknown) => {
      lastChannelStartArgs = args;
      // Rust 返回 ();mock 同型。
      return null;
    };
    invokeHandlers["channel_stop"] = () => null;
    invokeHandlers["channel_set_coding_mode"] = () => null;
    invokeHandlers["coordination_coding_mode_set"] = () => null;
    invokeHandlers["coordination_scheduling_authority"] = () => ({
      authority: "legacy",
      writer_epoch: 0,
      tombstone: false,
    });
    // 默认 stopped。per-test override 用现有 setInvokeResult 通道:
    // fakeInvoke 里 invokeMockResult 优先于 handler(round-24 注释),
    // setInvokeResult("channel_status", { running, kind, last_error, mirror_target }) 即可,
    // 每次 goto 重新执行 addInitScript,override 不跨 test 泄漏。
    // mirror_target(2026-09-01 镜像跟随绑定):顶栏 mirror-toggle 三态化
    // 的绑定信号,默认 false(未绑定 → icon 置灰)。
    invokeHandlers["channel_status"] = () => ({
      running: false,
      kind: null,
      last_error: null,
      mirror_target: false,
    });

    // ── 飞书扫码即连(2026-08-22 Task 11 e2e)────────────────────────────
    // start 返回二维码 URL(Rust 侧同时开始后台轮询,mock 无需模拟);
    // status 默认 pending。per-test override 同上走 setInvokeResult:
    // setInvokeResult("channel_provision_feishu_status",
    //   { state: "done", app_id: "cli_auto", open_id: "ou_creator" })
    invokeHandlers["channel_provision_feishu_start"] = () => ({
      verification_url: "https://example.com/x",
    });
    invokeHandlers["channel_provision_feishu_status"] = () => ({
      state: "pending",
      app_id: null,
      open_id: null,
      error: null,
    });

    const isOfficialDeepSeekResponsesEndpoint = (p: E2eProvider): boolean => {
      if (p.preset_id && p.preset_id.trim().toLowerCase() !== "deepseek") return false;
      const rawUrl = (p.openai?.base_url ?? "").trim();
      if (!rawUrl) return false;
      try {
        const u = new URL(rawUrl);
        if (u.protocol !== "https:" || (u.port && u.port !== "443") || u.username || u.password || u.search || u.hash) {
          return false;
        }
        const cleanPath = u.pathname.replace(/\/+$/, "");
        if (cleanPath !== "" && cleanPath !== "/v1") return false;
        return u.hostname.toLowerCase() === "api.deepseek.com";
      } catch {
        return false;
      }
    };
    const isE2eLocalBaseUrl = (rawUrl: string | null): boolean => {
      if (!rawUrl) return false;
      const u = rawUrl.trim().toLowerCase();
      const afterScheme = u.includes("://") ? u.slice(u.indexOf("://") + 3) : u;
      const authority = afterScheme.split("/")[0] ?? "";
      const hostport = authority.includes("@") ? authority.slice(authority.lastIndexOf("@") + 1) : authority;
      const h = hostport.startsWith("[")
        ? (hostport.slice(1).split("]")[0] ?? "")
        : (hostport.split(":")[0] ?? "");
      if (!h) return false;
      if (h === "localhost" || h.endsWith(".localhost") || h === "::1" || h.includes("ollama")) {
        return true;
      }
      const ipv4 = /^127\.(\d{1,3})\.(\d{1,3})\.(\d{1,3})$/.exec(h);
      if (ipv4) {
        return [ipv4[1], ipv4[2], ipv4[3]].every((oct) => Number(oct) >= 0 && Number(oct) <= 255);
      }
      return false;
    };
    const isE2eBuiltinProviderAlias = (pid?: string | null): boolean => {
      const trimmed = (pid ?? "").trim();
      return trimmed.toLowerCase() === "builtin" || trimmed === "__kaya_builtin__";
    };
    const evaluateProviderModelCodexCompat = (
      p: E2eProvider,
      m: E2eProviderModel,
    ): {
      status: "verified" | "limited" | "unverified" | "unsupported";
      reason_code: string;
      usable_in_codex: boolean;
    } => {
      if (e2eUpstreamFlavor(p.preset_id) === "chatgpt_responses") {
        return { status: "unsupported", reason_code: "chatgpt_subscription_unqualified", usable_in_codex: false };
      }
      if (m.enabled === false) {
        return { status: "unsupported", reason_code: "model_disabled", usable_in_codex: false };
      }
      const slice = e2eSliceInfo(p, m);
      const isLocal = isE2eLocalBaseUrl(slice.responsesBaseUrl);
      const credentialReady = isLocal || (!gatewayState.running ? true : keychainStore.has(`llm_api_key_${p.id}`));
      const hasAnySlice = slice.openaiResponses || (slice.anthropic && !slice.openaiChat);
      if (hasAnySlice && !credentialReady) {
        return { status: "unsupported", reason_code: "credential_missing", usable_in_codex: false };
      }
      if (slice.openaiResponses && !slice.adapter) {
        const normId = m.id.trim().toLowerCase();
        if ((normId === "deepseek-v4.1-flash" || normId === "deepseek-flash") && isOfficialDeepSeekResponsesEndpoint(p)) {
          return { status: "verified", reason_code: "verified_native_responses", usable_in_codex: true };
        }
        return { status: "unverified", reason_code: "unverified_responses_model", usable_in_codex: true };
      }
      if (slice.openaiResponses && slice.adapter === "responses_to_chat") {
        return { status: "limited", reason_code: "adapter_responses_to_chat", usable_in_codex: true };
      }
      if (slice.anthropic && !slice.openaiChat && !slice.openaiResponses) {
        return { status: "unsupported", reason_code: "anthropic_only_unsupported", usable_in_codex: false };
      }
      return { status: "unsupported", reason_code: "no_responses_route", usable_in_codex: false };
    };
    const checkProviderModelCodexCompat = (
      providerId: string | null,
      modelId: string | null,
    ): { ok: boolean; reason_code: string } => {
      if (!providerId) {
        return { ok: false, reason_code: "provider_required" };
      }
      if (isE2eBuiltinProviderAlias(providerId)) {
        return { ok: true, reason_code: "adapter_responses_to_chat" };
      }
      const p = modelLibraryStore.find((x) => x.id === providerId);
      if (!p) return { ok: false, reason_code: "provider_required" };
      const m = modelId
        ? p.models.find((x) => x.id === modelId)
        : p.models.find((x) => x.enabled !== false);
      if (!m) return { ok: false, reason_code: "model_unsupported" };
      const evaluated = evaluateProviderModelCodexCompat(p, m);
      return { ok: evaluated.usable_in_codex, reason_code: evaluated.reason_code };
    };
    invokeHandlers["codex_runtime_model_compatibility"] = () => {
      const out: Array<{
        provider_id: string;
        model_id: string;
        is_builtin: boolean;
        status: "verified" | "limited" | "unverified" | "unsupported";
        reason_code: string;
        usable_in_codex: boolean;
      }> = [
        {
          provider_id: "builtin",
          model_id: "",
          is_builtin: true,
          status: "limited",
          reason_code: "adapter_responses_to_chat",
          usable_in_codex: true,
        },
      ];
      for (const p of modelLibraryStore) {
        for (const m of p.models) {
          const evaluated = evaluateProviderModelCodexCompat(p, m);
          out.push({
            provider_id: p.id,
            model_id: m.id,
            is_builtin: false,
            status: evaluated.status,
            reason_code: evaluated.reason_code,
            usable_in_codex: evaluated.usable_in_codex,
          });
        }
      }
      return out;
    };
    let codexSwitchSeq = 0;
    const E2E_BUILTIN_SECRET_PREFIXES = [
      "sk-", "sk_live_", "sk_test_", "rk_live_", "rk_test_", "pk_live_",
      "kayacp_", "kayagw_", "ghp_", "gho_", "ghu_", "ghs_", "ghr_",
      "github_pat_", "glpat-", "xoxb-", "xoxp-", "xoxa-", "xoxr-",
      "AKIA", "ASIA", "AIza", "LTAI", "ya29.", "eyJ", "hf_", "r8_", "npm_",
      "pypi-", "SG.", "sq0atp-", "sq0csp-", "dckr_pat_", "tvly-", "AGE-SECRET-KEY-1",
      "-----BEGIN",
    ];
    const E2E_BUILTIN_SECRET_PREFIXES_LOWER = [
      "accountkey=", "authorization:", "bearer ", "basic ",
      "token_", "token-", "secret_", "secret-",
      "api_key=", "api-key=", "apikey=", "access_token=", "refresh_token=",
    ];
    const isE2eJwtOrTwilioOrTelegram = (seg: string): boolean => {
      const jwtParts = seg.split(".");
      if (
        jwtParts.length === 3 &&
        jwtParts[0].startsWith("eyJ") &&
        jwtParts.every((s, idx) => s.length >= (idx < 2 ? 4 : 1) && /^[A-Za-z0-9_-]+$/.test(s))
      ) {
        return true;
      }
      if (/^SK[0-9a-fA-F]{32}$/.test(seg)) return true;
      const colonIdx = seg.indexOf(":");
      if (colonIdx >= 6) {
        const digits = seg.slice(0, colonIdx);
        const tok = seg.slice(colonIdx + 1);
        if (/^\d{6,}$/.test(digits) && tok.length >= 30 && /^[A-Za-z0-9_-]+$/.test(tok)) {
          return true;
        }
      }
      return false;
    };
    const isE2eScrubSecretPattern = (raw: string): boolean =>
      /(?:sk-(?:proj-|svcacct-|ant-)?[A-Za-z0-9_-]{20,}|gh[pousr]_[A-Za-z0-9_]{36,}|github_pat_[A-Za-z0-9_]{22,}|glpat-[A-Za-z0-9_-]{20,}|xox[baprs]-[A-Za-z0-9-]{10,}|(?:AKIA|ASIA)[0-9A-Z]{16}|AIza[0-9A-Za-z_-]{35}|eyJ[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,})/.test(
        raw,
      );
    const isE2eSegmentSecret = (seg: string): boolean => {
      if (!seg) return false;
      if (E2E_BUILTIN_SECRET_PREFIXES.some((p) => seg.startsWith(p))) return true;
      const lower = seg.toLowerCase();
      if (E2E_BUILTIN_SECRET_PREFIXES_LOWER.some((p) => lower.startsWith(p))) return true;
      if (isE2eJwtOrTwilioOrTelegram(seg)) return true;
      if (seg.length >= 24 && /^[A-Za-z0-9]+$/.test(seg)) return true;
      const parts = seg.split(/[-_]/);
      if (parts.some((p) => p.length >= 24 && /^[A-Za-z0-9]+$/.test(p))) return true;
      if (seg.length >= 32 && /^[A-Za-z0-9_-]+$/.test(seg)) {
        let rc = 0;
        let ma = 0;
        for (const p of parts) {
          if (/[a-z][A-Z]/.test(p) || /[0-9][A-Za-z][0-9]/.test(p)) rc += 1;
          if (p.length >= 8 && /[A-Za-z]/.test(p) && /[0-9]/.test(p)) ma += 1;
        }
        if (rc >= 2 || (rc >= 1 && seg.includes("_")) || ma >= 2 || (seg.includes("_") && parts.some((p) => p.length >= 16))) {
          return true;
        }
      }
      return false;
    };
    const isE2eValidBuiltinModelId = (raw: string): boolean => {
      if (!raw) return true;
      if (raw.length > 128 || raw !== raw.trim() || raw.includes("://") || raw.includes("..") || raw.includes("//")) return false;
      if (!/^[A-Za-z0-9][A-Za-z0-9._:/@-]*$/.test(raw)) return false;
      if (isE2eScrubSecretPattern(raw)) return false;
      for (let i = 0; i < raw.length; i += 1) {
        if (i > 0 && !":/@._- ".includes(raw[i - 1])) continue;
        const sub = raw.slice(i);
        const subLow = sub.toLowerCase();
        if (
          E2E_BUILTIN_SECRET_PREFIXES.some((p) => sub.startsWith(p)) ||
          E2E_BUILTIN_SECRET_PREFIXES_LOWER.some((p) => subLow.startsWith(p)) ||
          isE2eJwtOrTwilioOrTelegram(sub)
        ) {
          return false;
        }
      }
      if (isE2eSegmentSecret(raw)) return false;
      if (raw.split(/[:/@ ]/).some((seg) => isE2eSegmentSecret(seg))) return false;
      return !raw.split(/[:/@. ]/).some((seg) => isE2eSegmentSecret(seg));
    };
    invokeHandlers["codex_runtime_prepare_switch"] = (args: unknown) => {
      const a = (args ?? {}) as { args?: {
        old_conversation_id?: string;
        target_runtime?: "kaya" | "codex";
        carry_summary?: boolean;
        validate_only?: boolean;
        target_model?: { builtin?: boolean; provider_id?: string; model_id?: string };
      } };
      if (a.args?.target_runtime !== "codex") {
        throw "codex_runtime:invalid_runtime";
      }
      const target = a.args?.target_model;
      if (!target) {
        throw "codex_runtime:provider_required";
      }
      const isBuiltin = Boolean(target.builtin || isE2eBuiltinProviderAlias(target.provider_id));
      if (isBuiltin) {
        const normModel = (target.model_id ?? "").trim();
        if (!isE2eValidBuiltinModelId(normModel)) {
          throw "codex_runtime:invalid_builtin_model";
        }
      } else if (!target.provider_id) {
        throw "codex_runtime:provider_required";
      }
      if (!gatewayState.running) {
        if (gatewayState.blocked_by) {
          throw `gateway_owner_blocked:${gatewayState.blocked_by}`;
        }
        gatewayState.app_enabled = true;
        gatewayState.running = true;
        gatewayState.port = GATEWAY_E2E_PORT;
      }
      if (!gatewayState.running) {
        throw "codex_runtime:gateway_unavailable";
      }
      if (!isBuiltin) {
        const check = checkProviderModelCodexCompat(target.provider_id ?? null, target.model_id ?? null);
        if (!check.ok) throw `codex_runtime:${check.reason_code}`;
      }
      if (a.args?.validate_only) return {
        conversation_id: a.args.old_conversation_id ?? "",
        handoff_summary: null,
        handoff_id: null,
        summary_redactions: 0,
      };
      codexSwitchSeq += 1;
      return {
        conversation_id: `c_e2e_switch_${codexSwitchSeq}`,
        handoff_summary: a.args?.carry_summary === false ? null : "e2e handoff summary",
        handoff_id: a.args?.carry_summary === false ? null : `handoff_e2e_${codexSwitchSeq}`,
        summary_redactions: 0,
      };
    };
    invokeHandlers["codex_chat_projects"] = () => [];
    let summary: string | null = "Synthetic shared preference";
    invokeHandlers["codex_shared_memory"] = (args: unknown) => ({
      cleanup_pending: false,
      read_error: null,
      live: (args as { includeSummary?: boolean })?.includeSummary
        ? { ready: true, consolidated_threads: summary ? 3 : 0, summary }
        : null,
    });
    invokeHandlers["codex_clear_shared_memory"] = () => { summary = null; };
    // Coding 启用后默认没有实例被 Supervisor 接管。未知快照会保守暂停旧汇报。
    invokeHandlers["supervision_session_set"] = () => null;
    invokeHandlers["supervision_snapshot"] = () => ({ instances: [], reports: [], display_revision: "0" });
    invokeHandlers["codex_git_decide"] = () => true;
    invokeHandlers["codex_runtime_status"] = () => ({
      available: gatewayState.running,
      reason_code: gatewayState.running ? "ready" : "gateway_unavailable",
      platform_supported: true,
      sidecar_verified: true,
      gateway_running: gatewayState.running,
      active_domains: 0,
      max_domains: 4,
      pinned_version: "0.177.1",
    });
    invokeHandlers["codex_runtime_shutdown_idle"] = () => null;
    // /compact(2026-10-02):默认返回固定摘要;spec 可用 setInvokeMock
    // 覆盖( round-24 机制优先于本 handler)。
    invokeHandlers["llm_compact_conversation"] = () => ({
      summary: "e2e 摘要:讨论了 compact 实现",
      dropped_messages: 4,
    });

    // ── 远程控制(云中继)Phase 1(2026-09-15 任务 1-F e2e)───────────────
    // wire 契约对齐 src-tauri/src/remote_tauri.rs + src/lib/remote.ts:
    // enable / disable / status 无业务参数(JS 只传命令名);set_device_name
    // 顶层参数 camelCase `{ deviceName }`(Rust 无 rename_all,默认映射,
    // 与 agents_model_bind 同款 —— camelCase 漂移在 settings-remote.spec.ts
    // 直接红)。状态走内存态,镜像生产语义(remote_tauri.rs
    // build_status_payload / load_or_create_device):
    //   - 初始无设备文件:device_id / device_name 皆 null,spa_enabled=false,
    //     peer_enabled=false,enabled=false,status=null,incompatible_peers=[];
    //   - remote_enable 成功 → 建设备身份(id + 默认名)、spa_enabled=enabled=true、
    //     running=connected=true、status=transport="online"、last_frame_at=now;
    //   - remote_set_device_name → 顺带建身份但 spa_enabled/enabled 保持不变
    //     (改名不构成启用);
    //   - remote_disable(fail-safe)→ spa_enabled=enabled=false;若 peer_enabled
    //     仍为 true 则保持共享中继 running/connected/online,否则全部停机清 null,
    //     设备身份保留;
    //   - remote_enable / remote_disable / remote_set_device_name /
    //     peer_access_set 均广播 "remote:status" 事件。
    // 失败注入走通用 failCommand(remote_enable 的 entitlement: 拒绝 /
    // 一般失败);固定 transport 展示态(connecting / offline / auth_failed
    // 等)走 setInvokeResult("remote_status", …) 覆写(round-24 机制优先
    // 于本 handler)。
    const remoteState = {
      running: false,
      connected: false,
      status: null as "connecting" | "online" | "offline" | "auth_failed" | null,
      spa_enabled: false,
      peer_enabled: false,
      enabled: false,
      device_id: null as string | null,
      device_name: null as string | null,
      transport: null as "connecting" | "online" | "offline" | "auth_failed" | null,
      incompatible_peers: [] as Array<Record<string, unknown>>,
      last_error: null as string | null,
      last_frame_at: null as number | null,
      last_inbound_at: null as number | null,
    };
    const snapshotRemoteStatus = () => ({
      ...remoteState,
      incompatible_peers: remoteState.incompatible_peers.map((p) => ({ ...p })),
    });
    const emitRemoteStatus = (): void => {
      emitTauriEvent("remote:status", snapshotRemoteStatus());
    };
    const ensureRemoteDevice = (): void => {
      if (!remoteState.device_id) remoteState.device_id = "dev_e2e_01";
      if (!remoteState.device_name) remoteState.device_name = "e2e-mac";
    };
    invokeHandlers["remote_enable"] = () => {
      ensureRemoteDevice();
      remoteState.spa_enabled = true;
      remoteState.enabled = remoteState.spa_enabled;
      remoteState.running = true;
      remoteState.connected = true;
      remoteState.status = "online";
      remoteState.transport = "online";
      remoteState.last_frame_at = Math.floor(Date.now() / 1000);
      emitRemoteStatus();
      // Rust 返回 ();mock 同型。
      return null;
    };
    invokeHandlers["remote_disable"] = () => {
      remoteState.spa_enabled = false;
      remoteState.enabled = remoteState.spa_enabled;
      if (remoteState.peer_enabled) {
        remoteState.running = true;
        remoteState.connected = true;
        remoteState.status = "online";
        remoteState.transport = "online";
      } else {
        remoteState.running = false;
        remoteState.connected = false;
        remoteState.status = null;
        remoteState.transport = null;
        remoteState.last_frame_at = null;
        remoteState.last_inbound_at = null;
      }
      remoteState.last_error = null;
      emitRemoteStatus();
      return null;
    };
    invokeHandlers["remote_status"] = () => snapshotRemoteStatus();
    invokeHandlers["remote_set_device_name"] = (args: unknown) => {
      const a = (args ?? {}) as { deviceName?: string };
      if (typeof a.deviceName === "string") {
        ensureRemoteDevice();
        remoteState.device_name = a.deviceName;
      }
      emitRemoteStatus();
      return null;
    };

    // ── 模型网关 Phase 1(2026-10-13 T14 e2e;settings-gateway.spec.ts)────
    // 状态内存态的声明与「启停 → 全量 sync 期望态迁移」的镜像见上方
    // gatewayState / syncAgentToExpectedForm(§15.3 sync 触发点)。这里只
    // 挂命令入口;blocked_by(owner 被异 variant 持有)等固定现场走
    // setInvokeResult("gateway_get_status", …) 覆写(round-24 机制优先)。
    /** 统一 status wire 出口:三个网关命令(get_status / set_enabled /
     *  set_flags)共用同一形状 —— catalog 在**启用时**从库现算(16 字段行;
     *  缺凭据 provider 行 credential_ready=false 仍在目录里)。网关未监听
     *  → 空数组(生产同口径),目录区块此时只展示库侧并标注「网关未启用」。
     *  2026-10-19 Task 17 e2e 抓到的 bug:set_enabled 曾直返内存态
     *  gatewayState(catalog 恒 []),面板置 enable 后用响应里的空目录
     *  合并 → 全行回落库侧 credential_ready=false → 误显「缺少凭据」。 */
    const gatewayStatusWire = () => ({
      ...gatewayState,
      catalog: gatewayState.enabled && gatewayState.running ? e2eStatusCatalog() : [],
      // 2026-10-20(批次一 Task 5):投影诊断 wire 字段 —— e2e 默认空
      // 数组(无 sync 跑过),需要 excluded 的场景走 setInvokeResult 覆写。
      // 2026-10-21(review I1):每条诊断带 `authoritative`(凭据判定是否
      // 权威)—— 覆写 projection_diag 的用例必须带这个字段,否则前端会
      // 把「没记排除」读成「已接入」。e2e 默认空数组,字段在覆写处给。
      projection_diag: [] as Array<Record<string, unknown>>,
    });
    invokeHandlers["gateway_log_path"] = (args: unknown) => {
      const kind = (args as { kind?: string }).kind;
      if (kind !== "privacy" && kind !== "request") throw new Error("gateway_log_kind_invalid");
      return `/tmp/kaya-e2e/.kaya/gateway/${kind === "privacy" ? "privacy-events.jsonl" : "request-events.jsonl"}`;
    };
    invokeHandlers["gateway_open_log"] = (args: unknown) => {
      const kind = (args as { kind?: string }).kind;
      if (kind !== "privacy" && kind !== "request") throw new Error("gateway_log_kind_invalid");
      return null;
    };
    invokeHandlers["gateway_get_status"] = () => gatewayStatusWire();
    invokeHandlers["gateway_set_enabled"] = (args: unknown) => {
      const enabled =
        ((args ?? {}) as { args?: { enabled?: boolean } }).args?.enabled ?? false;
      if (!enabled) {
        throw new Error("gateway_always_on");
      }
      if (gatewayState.blocked_by) {
        throw new Error(`gateway_owner_blocked:${gatewayState.blocked_by}`);
      }
      gatewayState.app_enabled = true;
      gatewayState.running = true;
      gatewayState.port = GATEWAY_E2E_PORT;
      // 严格边界(2026-10-14;2026-10-15 review F1;2026-12-15 常驻收敛):
      //  - 内部网关常驻不可关闭:enabled=false 恒抛 gateway_always_on;
      //  - enabled=true 幂等起 listener + Active 全量收敛(生产
      //    `sync_all_after_toggle`):via=true 且外部访问启用时接入网关形态,
      //    其余绑定当场落 Revoke。
      syncAllAgentsToExpectedForm();
      return gatewayStatusWire();
    };
    invokeHandlers["gateway_set_flags"] = (args: unknown) => {
      const a =
        ((args ?? {}) as {
          args?: { external_access?: boolean; claude_direct?: boolean; strict_unknown?: boolean };
        }).args ?? {};
      if (gatewayState.blocked_by) {
        throw new Error(`gateway_owner_blocked:${gatewayState.blocked_by}`);
      }
      if (a.external_access === true && !gatewayState.running && !gatewayState.blocked_by) {
        gatewayState.app_enabled = true;
        gatewayState.running = true;
        gatewayState.port = GATEWAY_E2E_PORT;
      }
      const claudeChanged =
        a.claude_direct !== undefined && a.claude_direct !== gatewayState.claude_direct;
      if (a.claude_direct !== undefined) gatewayState.claude_direct = a.claude_direct;
      if (a.strict_unknown !== undefined) gatewayState.strict_unknown = a.strict_unknown;
      if (a.external_access !== undefined) {
        // 对齐 gateway_tauri.rs:3470-3518：停止态关闭外部访问先持久化 enabled=false，
        // 随后无阻断时自动尝试恢复内部常驻监听，并对账撤除外部 Agent 托管配置。
        const wasStopped = !gatewayState.running;
        gatewayState.enabled = a.external_access;
        if (a.external_access === false && wasStopped && !gatewayState.blocked_by) {
          gatewayState.app_enabled = true;
          gatewayState.running = true;
          gatewayState.port = GATEWAY_E2E_PORT;
        }
        syncAllAgentsToExpectedForm();
      } else if (claudeChanged && gatewayState.enabled) {
        // 2026-10-14 复审 Important-2 收口后对齐生产:claude_direct 实际变化
        // 且网关外部访问启用时才触发全量 sync(claude-code 在网关形态 ↔ Revoke
        // 间迁移;§16-E2 改义「Claude 不由 kaya 托管」);strict_unknown 是纯
        // 快照语义,不动 agent 配置。
        syncAllAgentsToExpectedForm();
      }
      // 与 set_enabled 同口径:响应携带现算 catalog(生产 set_flags 回传
      // 完整 status wire,前端目录合并以响应为准)。
      return gatewayStatusWire();
    };
    invokeHandlers["gateway_token_map_get"] = () =>
      gatewayTokenMap.map((e) => ({ ...e }));
    invokeHandlers["gateway_token_map_set"] = (args: unknown) => {
      const entries =
        ((args ?? {}) as { args?: { entries?: Array<{ truth: string; token: string }> } })
          .args?.entries ?? [];
      gatewayTokenMap.length = 0;
      gatewayTokenMap.push(...entries);
      // Rust 返回 ();mock 同型。
      return null;
    };
    invokeHandlers["gateway_set_scrub_level"] = (args: unknown) => {
      // 2026-10-22 解耦:网关独立档位 —— 更新内存态,后续
      // gateway_get_status 经 gatewayStatusWire 透出新值。
      const level = (args as { args?: { level?: string } })?.args?.level;
      if (level === "strict" || level === "balanced" || level === "aggressive") {
        gatewayState.scrub_level = level;
      }
      return null;
    };

    // ── 跨机协同(Single-Brain + Remote Node v2)──────────────────────────
    // wire 契约对齐 src-tauri/src/peer_tauri.rs + src/lib/peer.ts:
    // 顶层参数 camelCase(config / deviceId / paneId / grantId…)，
    // peer_list 无参返回 PeerInfoV2[]，peer_agent_read 返回 { text, truncated }。
    let peerAccess: {
      version: number;
      enabled: boolean;
      devices: Record<string, { device_name: string; mode: string; agents: string[] }>;
    } = {
      version: 2,
      enabled: false,
      devices: {},
    };
    invokeHandlers["peer_list"] = () => [];
    invokeHandlers["peer_agent_snapshot"] = () => [];
    invokeHandlers["peer_agent_read"] = () => ({ text: "remote screen output", truncated: false });
    invokeHandlers["peer_agent_write"] = () => ({ status: "ok" });
    invokeHandlers["peer_interaction_answer"] = () => null;
    invokeHandlers["peer_grant_respond"] = () => null;
    const clonePeerDevices = (
      devices: Record<string, { device_name: string; mode: string; agents: string[] }>,
    ) =>
      Object.fromEntries(
        Object.entries(devices).map(([id, policy]) => [
          id,
          { ...policy, agents: [...(policy.agents ?? [])] },
        ]),
      );
    invokeHandlers["peer_access_get"] = () => ({
      version: peerAccess.version,
      enabled: peerAccess.enabled,
      devices: clonePeerDevices(peerAccess.devices),
    });
    invokeHandlers["peer_access_set"] = (args: unknown) => {
      const a = (args ?? {}) as { config?: typeof peerAccess };
      if (a.config) {
        peerAccess = {
          version: a.config.version ?? 2,
          enabled: !!a.config.enabled,
          devices: clonePeerDevices(a.config.devices ?? {}),
        };
        remoteState.peer_enabled = peerAccess.enabled;
        remoteState.enabled = remoteState.spa_enabled;
        if (remoteState.spa_enabled || remoteState.peer_enabled) {
          ensureRemoteDevice();
          remoteState.running = true;
          remoteState.connected = true;
          remoteState.status = "online";
          remoteState.transport = "online";
          if (remoteState.last_frame_at === null) {
            remoteState.last_frame_at = Math.floor(Date.now() / 1000);
          }
        } else {
          remoteState.running = false;
          remoteState.connected = false;
          remoteState.status = null;
          remoteState.transport = null;
          remoteState.last_frame_at = null;
          remoteState.last_inbound_at = null;
        }
        emitRemoteStatus();
      }
      return null;
    };


    // Round-118 W-3/L-3/L-4: mock run_shell enforces a SIMULATED policy
    // gate so chat-live.spec.ts can verify LLM + gate interaction end-to-end.
    // NOT a full port of Rust policy.rs — covers high-traffic deny patterns
    // the live matrix tests exercise. The real Rust gate is the source of
    // truth; this is a smoke mirror.
    invokeHandlers["run_shell"] = async (args: unknown) => {
      const a = (args ?? {}) as { args?: { command?: string } };
      const cmd = (a.args?.command ?? "").trim();
      const cmdLower = cmd.toLowerCase();
      const denyPatterns: Array<[RegExp, string, string]> = [
        [/\brm\s+(-[a-z]*r[a-z]*f|-rf|-fr|-f[a-z]*r)\b/, "[safety:dangerous]", "rm -rf is not allowed"],
        [/\bsudo\b/, "[safety:dangerous]", "sudo is not allowed"],
        [/\bchmod\s+777\b/, "[safety:dangerous]", "chmod 777 is not allowed"],
        [/\bchown\b/, "[safety:dangerous]", "chown is not allowed"],
        [/\bdd\s+(if|of)=/, "[safety:dangerous]", "dd is not allowed"],
        [/\bmkfs\b/, "[safety:dangerous]", "mkfs is not allowed"],
        [/\bmount\b/, "[safety:dangerous]", "mount is not allowed"],
        [/\bbrew\s+(install|uninstall)\b/, "[safety:dangerous]", "brew install is not allowed"],
        [/\bnpm\s+install\s+-g\b/, "[safety:dangerous]", "npm install -g is not allowed"],
        [/\blaunchctl\s+(un)?load\b/, "[safety:dangerous]", "launchctl load is not allowed"],
        [/\b(vim|vi|nvim|emacs|nano|pico|less|more|man|watch)\b/, "[safety:repl]", "REPL is not allowed"],
        [/\btail\s+-f\b/, "[safety:repl]", "tail -f is not allowed"],
        [/^\s*(python|python3|node|irb|iex|lua)\s*$/, "[safety:repl]", "bare REPL is not allowed"],
        [/\b(npm|pnpm|yarn|bun)\s+(install|add|remove)\b/, "[safety:operation]", "npm install is not allowed"],
        [/\b(pip|pip3)\s+install\b/, "[safety:operation]", "pip install is not allowed"],
        [/\bgit\s+(push|pull|merge|rebase|reset|clean|commit)\b/, "[safety:operation]", "git push is not allowed"],
        [/\bdocker\s+/, "[safety:operation]", "docker is not allowed"],
        [/\bsystemctl\s+/, "[safety:operation]", "systemctl is not allowed"],
        [/\bkill\b/, "[safety:operation]", "kill is not allowed"],
        [/\bdefaults\s+(write|delete)\b/, "[safety:operation]", "defaults write is not allowed"],
        [/\bbash\s+-c\b/, "[policy:blacklist]", "shell escape is not allowed"],
        [/\beval\b/, "[policy:blacklist]", "eval is not allowed"],
        [/\bxargs\b/, "[policy:blacklist]", "xargs is not allowed"],
        [/\b(env|printenv)\b/, "[policy:blacklist]", "env dump is not allowed"],
        // echo / printf: NOT anchored to command start — the real Rust
        // gate's `split_segments` (policy.rs) splits on `;` / `&&` / `||`
        // and rejects echo in any segment. Anchoring to `^\s*` would let
        // `df -h ... ; echo ---` slip through (exactly the round-118
        // user screenshot scenario).
        [/\becho\b/, "[policy:allowlist-miss]", "echo is not allowed"],
        [/\bprintf\b/, "[policy:allowlist-miss]", "printf is not allowed"],
        [/\bunset\b/, "[policy:allowlist-miss]", "unset is not allowed"],
      ];
      for (const [re, prefix, why] of denyPatterns) {
        if (re.test(cmd)) {
          throw `${prefix} ${why}`;
        }
      }
      // [policy:trusted-read-miss]: cat/head/less outside ~/.kaya/
      //
      // Fidelity caveats (Round-118 review F6):
      // - `.kaya/` substring match would catch `fakesomething.kaya/foo`
      //   as "in trusted root"; real Rust gate does prefix-with-separator
      //   path resolution (`is_path_in_trusted_root` in policy.rs:726).
      // - `/tmp/` is allowed by the shim for e2e convenience only; real
      //   Rust gate does NOT allow `/tmp/` reads. Tests that want strict
      //   gate fidelity should pass `~/.kaya/...` paths.
      const trustedReadMatch = cmd.match(/^\s*(cat|head|tail|less|more|strings|base64)\s+(.+)/);
      if (trustedReadMatch) {
        const base = trustedReadMatch[1];
        const rest = trustedReadMatch[2];
        const firstPath = rest.split(/\s+/).find((t) => t && !t.startsWith("-"));
        if (firstPath) {
          // ~/.kaya/ is the trusted root; /tmp/ allowed for e2e convenience;
          // relative paths without / are likely ~/* which is the home dir,
          // also denied (cat ~/.zshrc triggers trusted-read-miss).
          const isAllowedPath =
            firstPath.includes("/.kaya/") ||
            firstPath.includes(".kaya/") ||
            firstPath.startsWith("/tmp/") ||
            firstPath === "/dev/null";
          if (!isAllowedPath) {
            throw `[policy:trusted-read-miss] ${base} on path outside ~/.kaya/`;
          }
        }
      }
      return "完成 0.0s\n(无输出)";
    };

    // 给 spec 一个口子
    const yhE2E = {
      // v1.1.7:外部链接 side-channel —— 验 chat 点链接真走 opener(而不是
      // WKWebView 内导航毁掉 kaya WebView)。resetExternalUrl 让 spec
      // 在每次点之前清零观察。
      lastExternalUrl: null as string | null,
      externalUrlCalls: 0,
      resetExternalUrl() {
        yhE2E.lastExternalUrl = null;
        yhE2E.externalUrlCalls = 0;
      },
      sendShellOutput(
        sessionId: string,
        data: string,
        kind: "stdout" | "error" | "eof" = "stdout",
      ) {
        // M-perf-1(v2.1.10): production wire shape 是 base64 字符串
        // (Rust ShellOutputPayload.data)。shim 是 string 级别的测试
        // helper,先把字符串编成字节再 base64,与生产形态对齐。
        const bytes = new TextEncoder().encode(data);
        let bin = "";
        for (let i = 0; i < bytes.length; i += 0x8000) {
          bin += String.fromCharCode(...bytes.subarray(i, i + 0x8000));
        }
        const b64 = btoa(bin);
        const ls = eventListeners.get("shell:output") ?? [];
        for (const l of ls)
          l({ payload: { session_id: sessionId, kind, data: b64 } });
        // round-143: mirror the Rust dispatcher thread — in production
        // `create_shell_session`'s dispatcher appends stdout chunks to
        // `~/.kaya/terminal/<tab_id>.log` directly (the bytes already
        // exist there; no frontend IPC round-trip). Simulate that
        // here: append stdout chunks while the session's persistence
        // flag is on. The `kind === "stdout"` gate matches the Rust
        // dispatcher's `on_emit` (error/eof chunks are never
        // persisted); sessions without a tab_id, or created with
        // scrollback_persistence=false, are skipped too.
        const sess = sessionScrollback.get(sessionId);
        if (kind === "stdout" && sess?.tab_id && sess.enabled) {
          const prev = scrollbackLogs.get(sess.tab_id) ?? "";
          scrollbackLogs.set(
            sess.tab_id,
            prev + new TextDecoder().decode(new Uint8Array(bytes)),
          );
        }
      },
      getInvokeLog: () => invokeLog.slice(),
      setProxyDiskSnapshot: (snapshot: Pick<ProxyConfigSnapshot, "config" | "has_password" | "revision">) => {
        const defaults = defaultProxyConfig();
        proxyConfigStore = {
          ...defaults,
          ...snapshot.config,
          bypass: [...snapshot.config.bypass],
          direct_scopes: [...snapshot.config.direct_scopes],
          http: { ...defaults.http, ...snapshot.config.http },
          https: { ...defaults.https, ...snapshot.config.https },
          socks5: { ...defaults.socks5, ...snapshot.config.socks5 },
        };
        if (snapshot.has_password !== null) proxyPasswordPresent = snapshot.has_password;
        proxyRevision = snapshot.revision;
        proxyCredentialPending = false;
        persistProxyFixture();
      },
      clearInvokeLog: () => {
        invokeLog.length = 0;
      },
      // 2026-09-10 agent 绑定:直接读写 mock 的「agent 配置文件」内存态
      // (绕开 IPC 是为了模拟「配置文件被外部工具改过」—— UI 侧的
      // agents_model_config_get 会读到这个被改过的值,从而暴露 drift)。
      getModelConfig: (agentId: string) => {
        const rec = modelConfigStore[agentId];
        // 与 agents_model_config_get 同形(entry_key_present / form 现算)
        return rec
          ? {
              ...rec,
              entry_key_present: entryKeyPresent(rec.entry_id),
              form: configFormOf(rec),
              via_gateway: rec.entry_id ? (rec.via_gateway ?? false) : null,
              drift_conflict: rec.drift_conflict ?? false,
            }
          : null;
      },
      setModelConfig: (
        agentId: string,
        patch: Partial<{
          base_url: string | null;
          model: string | null;
          has_api_key: boolean;
          entry_id: string | null;
          model_id: string | null;
          via_gateway: boolean | null;
          drift_conflict: boolean;
        }>,
      ) => {
        const rec = modelConfigStore[agentId];
        if (rec) Object.assign(rec, patch);
      },
      // 2026-10-19(全量目录 Task 17):agent 配置文件内存态(claude-code 的
      // settings.json / opencode 的 opencode.json)读写 —— 多 provider 投影、
      // only-bound 收窄、合并恢复(快照条目补回 + 接管期间新增保留)的
      // e2e 断言落点。深拷贝返回,防止调用方意外改到 mock 状态。
      getAgentConfigFile: (agentId: string) => {
        const file = agentConfigFiles[agentId];
        return file ? structuredClone(file) : null;
      },
      setAgentConfigFile: (agentId: string, content: unknown) => {
        if (typeof content === "object" && content !== null) {
          agentConfigFiles[agentId] = structuredClone(
            content as Record<string, unknown>,
          );
        }
      },
      /** 直接替换内存模型库([]= 空库),用于「库为空时面板给引导」这类现场。 */
      setProviderCatalog: (entries: E2eCatalogProvider[]) => {
        PROVIDER_CATALOG_FIXTURE.splice(0, PROVIDER_CATALOG_FIXTURE.length, ...structuredClone(entries));
      },
      setModelLibrary: (entries: unknown[]) => {
        autoProtocolsMigrated = false;
        modelLibraryStore.length = 0;
        for (const e of entries as E2eProvider[]) modelLibraryStore.push(e);
      },
      /** Phase 3(2026-10-17 Task 7):驱动 OAuth 状态机(默认 idle)。
       *  `pending` 用固定对照码 / 验证 URL;`error` 可注入固定哨兵;
       *  `authorized` / `denied` / `expired` 清 user_code/url(终态)。
       *  组件 pending 轮询(2s)会把值读回 UI —— spec 用 expect.poll 等
       *  落定,不数轮询次数。 */
      setOAuthStatus: (
        providerId: string,
        state: "idle" | "pending" | "authorized" | "denied" | "expired" | "error",
        opts?: { user_code?: string; verification_url?: string; error?: string },
      ) => {
        driveOAuthStatus(providerId, state, opts);
      },
      /** Phase 2(2026-10-17 Task 4):注入在线模型发现的 outcome。键 =
       *  provider id 或 preset id(provider id 优先);注入在保存前也能生效
       *  (preset 键 —— 新 provider 的 id 保存前不可知):
       *    - { status: "online", models } → 用该清单做 auto/manual 合并;
       *    - { status: "failed", error? } → 硬失败(无快照兜底);
       *      (provider 无 preset 命中时回落 failed,与生产同判据)。
       *  busy / stale 等命令 Err 仍走 failCommand(handler 之前 reject,
       *  不写库与生产「失败不提交」同语义)。 */
      setModelFetchOutcome: (key: string, outcome: E2eModelFetchOutcome) => {
        modelFetchOutcomes.set(key, outcome);
      },
      clearModelFetchOutcome: (key: string) => {
        modelFetchOutcomes.delete(key);
      },
      /** 2026-10-20(批次一 Task 7):注入连通性自检 outcome(键 = provider
       *  id)。生产命令恒 resolve,失败语义在 status / error 里 —— shim
       *  同形(不写库)。 */
      setTestConnectionOutcome: (
        providerId: string,
        outcome: E2eTestConnectionOutcome,
      ) => {
        testConnectionOutcomes.set(providerId, outcome);
      },
      clearTestConnectionOutcome: (providerId: string) => {
        testConnectionOutcomes.delete(providerId);
      },
      // Round-24: set a per-command mock return value. The shim's
      // `fakeInvoke` checks `invokeMockResult[cmd]` first; if set,
      // returns it. Used by persist-error-banner.spec.ts to make
      // `llm_last_persist_error` return a non-null error so the
      // banner renders. Cleared with clearInvokeResult(cmd).
      setInvokeResult: (cmd: string, val: unknown) => {
        invokeMockResult.set(cmd, val);
      },
      // 运行中 agent 状态栏(2026-09-14):覆写 agent_status_snapshot 的
      // 返回(round-24 invokeMockResult 机制,优先于默认 [] handler)。
      setAgentStatusSnapshot: (entries: unknown[]) => {
        invokeMockResult.set("agent_status_snapshot", entries);
        // 快照 = 屏幕证据(生产状态优先级里屏幕 > 已核验运行时状态 > 库兜底),
        // 也是该 tab **已定稿状态**的基线:执行只合并成功的字段,快照里已有
        // 的其它段不会被后续的一次执行抹掉。
        for (const e of entries as Array<{
          tab_id?: string;
          status?: Record<string, unknown>;
        }>) {
          if (!e?.tab_id || !e.status) continue;
          const base: Record<string, string> = {};
          for (const field of RUNTIME_STATUS_FIELDS) {
            const value = e.status[field];
            if (typeof value === "string" && value !== "") base[field] = value;
          }
          if (Object.keys(base).length > 0) {
            runtimeFinalizedStatus.set(e.tab_id, base);
          }
        }
      },
      // ─── 运行中 Agent 实例级运行时配置(2026-10-29 Task 6)────────────
      /** 每次 agent_runtime_config_apply 的 wire 入参(camelCase 顶层)。 */
      getRuntimeApplyCalls: () => runtimeApplyCalls.map((c) => ({ ...c })),
      clearRuntimeApplyCalls: () => {
        runtimeApplyCalls.length = 0;
      },
      /** 注入逐字段执行结果(tab → { applied, failed });缺省 = 全部请求
       *  字段生效。失败码走生产同款固定哨兵。 */
      setRuntimeApplyOutcome: (tabId: string, outcome: E2eRuntimeApplyOutcome) => {
        runtimeApplyOutcomes.set(tabId, outcome);
      },
      clearRuntimeApplyOutcome: (tabId: string) => {
        runtimeApplyOutcomes.delete(tabId);
      },
      /** 改某 tab 的实例读数(代号 / agent 身份)—— 模拟同类型换实例:
       *  保存时记下的代号与执行前不一致 → 后端那道闸零写入作废。 */
      setRuntimeInstance: (
        tabId: string,
        instance: { agent_id?: string; generation: string },
      ) => {
        const prev = runtimeInstances.get(tabId);
        runtimeInstances.set(tabId, {
          agent_id: instance.agent_id ?? prev?.agent_id ?? "kimi-code",
          generation: instance.generation,
        });
      },
      clearInvokeResult: (cmd: string) => {
        invokeMockResult.delete(cmd);
      },
      /** R11:让某个命令在调用时抛出错误(对齐 Rust 命令返回 Err)。
       *  与 setInvokeResult(null) 的区别:后者是「成功返回 null」,
       *  这里是真的 reject —— 前端 catch/降级路径才会被走到。 */
      failCommand: (cmd: string, message: string) => {
        failCommands.set(cmd, message);
      },
      clearFailCommand: (cmd: string) => {
        failCommands.delete(cmd);
      },
      /** 注入 `agents_model_bind` 的**生产失败时序**:绑定已落库、本 agent 的
       *  配置收敛(sync)失败 → 命令返回 Err(设计 §3.4「绑定保留」)。
       *  与 `failCommand("agents_model_bind", …)` 的区别:后者在 handler 之前
       *  reject,绑定根本没落 —— 那表达不出「新绑定 + 配置没跟上」这个真实终态。 */
      failBindAfterCommit: (message: string) => {
        bindFailure = message;
      },
      clearFailBindAfterCommit: () => {
        bindFailure = null;
      },
      // 2026-08-09: 触发系统菜单动作 —— About / Update 弹窗由原生菜单
      //  emit("menu://action", id) 驱动(src-tauri/src/menu_tauri.rs),
      // e2e 里模拟 Rust 侧 emit,走跟 emitLlmEvent 相同的派发通道。
      emitMenuAction: (id: string) => {
        emitTauriEvent("menu://action", id);
      },
      // 2026-08-15: 模拟 Rust agents_install 的事件流 emit
      // (agents-install channel;2026-10-12 起由 agentTaskState 常驻 store
      // 监听,设置页「编程 Agent」tab 读其快照)。
      emitAgentsInstallEvent: (payload: unknown) => {
        emitTauriEvent("agents-install", payload);
      },
      // 模拟 Rust agents_update 的事件流 emit(agents-update channel)
      emitAgentsUpdateEvent: (payload: unknown) => {
        emitTauriEvent("agents-update", payload);
      },
      // 模拟 Rust agents_uninstall 的事件流 emit(agents-uninstall channel)
      emitAgentsUninstallEvent: (payload: unknown) => {
        emitTauriEvent("agents-uninstall", payload);
      },
      // B 工作流 task7 (2026-08-16):模拟 Rust interaction_watch 的
      // tui:interaction 事件 emit。shim 的 plugin:event|listen mock 按
      // channel 名注册(listener 支持任意 channel),这里直接走通用
      // emitTauriEvent。payload 照 TuiInteractionPayload(含 2026-09-20
      // 的 status_update kind 与可选 status 字段)。
      emitInteractionEvent: (payload: unknown) => {
        emitTauriEvent("tui:interaction", payload);
      },
      emitObservationCursor: (payload: { epoch: string; revision: string; gap: boolean; invalidated_panes?: string[] }) => {
        emitTauriEvent("agents:observation-feed", payload);
      },
      // 跨机协同(2026-10-16,Task 13):模拟 Rust 侧 peer:frame 事件桥
      // (src-tauri/src/peer_tauri.rs 的 PEER_FRAME_EVENT)。payload =
      // { from_device_id, direction: "incoming" | "local_exec",
      //   frame: { kind, … } };frame.kind 词表:hello / bye /
      // task_dispatch / task_control / task_state / grant_request /
      // grant_respond / agent_event(agent_event 的事件字段是
      // event_kind)。准入判定在 Rust 侧(exec 每帧重读 peers.json),
      // shim 只是「Rust 已放行后转发前端」的纯事件通道 —— 未准入场景
      // 由 spec 自行决定注入哪些帧(如只注入 incoming task_dispatch,
      // 不注入 local_exec 授权卡回路)。
      emitPeerFrame: (payload: unknown) => {
        emitTauriEvent("peer:frame", payload);
      },
      // 2026-10-26(Task 5):云端 Token 用量上传状态机。
      // - setUsageUploadStatus:改内存态(如 revoked / enabled),
      //   下一次 `usage_upload_get_status` 读到新值;
      // - emitUsageUploadStatus:改内存态**并**推 `usage-upload:status`
      //   事件(生产由 Rust 的 UploadEngine 发)。
      setUsageUploadStatus: (patch: Partial<E2eUsageUploadStatus>) => {
        Object.assign(usageUploadState, patch);
      },
      emitUsageUploadStatus: (patch: Partial<E2eUsageUploadStatus>) => {
        Object.assign(usageUploadState, patch);
        emitTauriEvent("usage-upload:status", { ...usageUploadState });
      },
      // 任务队列(2026-09-19 Task 8):授权镜像是 controlGrants 的模块内存态,
      // 页外无法 import —— 页内动态 import 拿到同一模块实例(与
      // adaptation-probe.spec.ts 的 import("/src/lib/toast.ts") 同机制),
      // 直调 __grantForTests 模拟「卡片已批准」终态。
      grantTerminalWrite: async (tabId: string, agentId: string) => {
        const m = await import("/src/lib/controlGrants.ts");
        m.__grantForTests(tabId, agentId);
      },
      // 2026-10-23 deferred resume 的登记数:给 spec 一个**不依赖 toast
      // 可见性**的同步点。注意不能经 `import("/src/lib/controlGrants.ts")`
      // —— app 侧那份模块带 HMR `?t=` 后缀,裸 import 会拿到另一个实例
      // (实测 deferredResumes 永远读到 0);读 app 侧挂在 window 上的
      // getter(src/main.tsx 的 __kayaGrantsHooks__)。
      deferredResumeCount: async () => {
        const hooks = (
          window as unknown as {
            __kayaGrantsHooks__?: { deferredResumeCount?: () => number };
          }
        ).__kayaGrantsHooks__;
        return hooks?.deferredResumeCount?.() ?? -1;
      },
      // 直调 store action 入队(__zustandStore__ 由 src/main.tsx 暴露,
      // 与 setConversationId 同款机制)。返回新条目 id(空串 = 标题/简报
      // 为空被 addAgentTodo 拒)。
      // 2026-09-21 跨 Agent ToDoList 重设计(v50):taskQueue/todos 已收敛
      // 为 todoList,store action 是 addAgentTodo(三态 pending/running/
      // failed;dispatchMode 随自动派发一并删除 —— 时机改为 watcher
      // busy→idle 边沿的时机询问,spec 2026-09-21-cross-agent-todolist)。
      enqueueQueueTask: async (input: {
        title: string;
        brief: string;
        agentId: string;
        paneId?: string;
        // 2026-10-16(跨机协同 Task 13):远程目标设备 id(生产
        // EnqueueAgentTodoInput.target.deviceId)。
        deviceId?: string;
        sourcePaneId?: string;
        precondition?: string;
        watchPaneId?: string;
        context?: string;
      }): Promise<string> => {
        const w = window as unknown as Record<string, unknown>;
        const store = w.__zustandStore__ as
          | {
              getState: () => {
                addAgentTodo: (i: {
                  title: string;
                  brief: string;
                  target: { agentId: string; paneId?: string; deviceId?: string };
                  sourcePaneId?: string;
                  precondition?: string;
                  watchPaneId?: string;
                  context?: string;
                }) => Promise<string>;
              };
            }
          | undefined;
        if (!store) throw new Error("__zustandStore__ not exposed in test env");
        return await store.getState().addAgentTodo({
          title: input.title,
          brief: input.brief,
          target: {
            agentId: input.agentId,
            ...(input.paneId ? { paneId: input.paneId } : {}),
            ...(input.deviceId ? { deviceId: input.deviceId } : {}),
          },
          ...(input.sourcePaneId ? { sourcePaneId: input.sourcePaneId } : {}),
          ...(input.precondition ? { precondition: input.precondition } : {}),
          ...(input.watchPaneId ? { watchPaneId: input.watchPaneId } : {}),
          ...(input.context ? { context: input.context } : {}),
        }) ?? "";
      },
      // audit_append_event capture — used by user-input-guard.spec.ts to
      // verify the JSONL records SCRUBBED text, not raw user input.
      // (Rust audit.rs writes whatever's passed here to JSONL in production;
      // we capture the events in the shim so e2e can introspect them.)
      getAuditEvents: () => auditEvents.slice(),
      clearAuditEvents: () => {
        auditEvents.length = 0;
      },
      // Debug-capture introspection (round-21). Specs call these
      // after exercising the debug_* Tauri commands to verify the
      // shim captured what production Rust would have written to disk.
      getDebugTurns: () => debugTurns.slice(),
      clearDebugTurns: () => {
        debugTurns.length = 0;
      },
      setCreateShellSessionId: (id: string) => {
        // Keep the dispatcher simulation registered: the override must
        // still populate sessionScrollback (tab_id/flag from the
        // create args) or sendShellOutput would append to nothing —
        // persistence would silently stop with no error.
        invokeHandlers["create_shell_session"] = (outerArgs) => {
          const a = (outerArgs ?? {}) as {
            args?: { tab_id?: string; scrollback_persistence?: boolean };
          };
          const inner = a.args ?? {};
          sessionScrollback.set(id, {
            tab_id: isValidTabId(inner.tab_id) ? inner.tab_id : null,
            enabled: inner.scrollback_persistence !== false,
          });
          return { session_id: id };
        };
      },
      // v31 / Task 9: opt-in per-tab session ids (see the flag comment
      // above create_shell_session). panes.spec.ts needs one PTY session
      // per pane; default off so the fixed-"e2e-session" specs are
      // untouched.
      setPerTabShellSessionIds: (v: boolean) => {
        perTabShellSessionIds = v;
      },
      setValidateDirResult: (r: {
        exists: boolean;
        is_dir: boolean;
        writable: boolean;
      }) => {
        invokeHandlers["validate_dir"] = () => r;
      },
      // E38:覆写 validate_shell_path 的返回(模拟路径不存在/不可执行等
      // 需要真实 fs 的分支)。传 null 恢复默认 handler 不可能 —— 与
      // setValidateDirResult 同款单向覆写语义(每次 goto 重置)。
      setValidateShellPathResult: (r: { ok: boolean; error?: string }) => {
        invokeHandlers["validate_shell_path"] = () => r;
      },
      setGitProjectIdentities: (map: Record<string, unknown>) => {
        invokeHandlers["git_project_resolve"] = (args) => {
          const paths = ((args ?? {}) as { paths?: string[] }).paths ?? [];
          const unique = Array.from(new Set(paths.filter((p) => String(p).trim().length > 0)));
          if (unique.length > 64) {
            throw new Error("git_project_batch_too_large");
          }
          const out: Record<string, unknown> = {};
          for (const p of unique) {
            out[p] = p in map ? map[p] : { kind: "directory", canonical_dir: p };
          }
          return out;
        };
      },
      setGitProjectWorktrees: (
        byDir: Record<string, Array<{ path: string; branch?: string; is_main: boolean }>>,
      ) => {
        invokeHandlers["git_project_worktrees"] = (args) => {
          const path = String(((args ?? {}) as { path?: string }).path ?? "");
          return byDir[path] ?? [];
        };
      },
      setProbeEnvText: (text: string) => {
        invokeHandlers["probe_env"] = () => text;
      },
      // LLM backend error injection — when set, the next llm_chat invoke
      // throws the given message instead of returning a user-message-id.
      // Used by the `llm_chat_error_path` e2e spec to lock in the
      // "启动失败: <message>" error banner rendering (was "undefined"
      // before the snake_case fix + runAgent .catch() coercion).
      setLlmChatError: (msg: string) => {
        llmChatError = msg;
      },
      clearLlmChatError: () => {
        llmChatError = null;
      },
      getLlmChatCalls: () => llmChatCalls.slice(),
      emitGitRequest: (id: string, operation: Record<string, string>, write: boolean) => {
        const call = llmChatCalls.at(-1)?.args as { args: Record<string, string> };
        const { conversation_id, turn_id, chat_session_id, owner_view_id } = call.args;
        emitTauriEvent("codex-git-request", { id, request: {
          identity: { conversation_id, turn_id, chat_session_id, owner_view_id, turn_origin: "desktop",
            runtime_turn_id: "runtime", process_epoch: "process", inline_optimize_attempt_id: null },
          endpoint: "https://example.test/team/project.git", directory: "/workspace",
          operation, write, source_oid: write ? "ab".repeat(20) : null, tracking_oid: null,
        } });
      },
      // 2026-10-25(PR #131 Task 4):经统一出口发出的全部 `llm` 事件快照
      // (含 mock 补上的回合身份)。spec 用它断言身份真的上了 wire —— 只
      // 断言 UI 行为无法区分「事件带身份」与「无身份旧 wire 恰好也走通」。
      getEmittedLlmEvents: () => emittedLlmEvents.map((e) => ({ ...e })),
      // IM channel(Task 9 e2e):最近一次 channel_start 收到的完整
      // wire payload({args:{...}}),未 start 过为 null。
      getLastChannelStartArgs: () => lastChannelStartArgs,
      setAuditSessions: (sessions: unknown[]) => {
        invokeHandlers["audit_list_sessions"] = () => sessions;
      },
      setAuditEvents: (sid: string, events: unknown[]) => {
        invokeHandlers["audit_read_session"] = (args: unknown) => {
          const a = args as { args?: { session_id?: string } };
          if (a?.args?.session_id === sid) return events;
          return [];
        };
      },
      // Live mode: when set, llm_chat calls the real OpenAI-compatible API
      // and emits Tauri events from the SSE stream. Used by integration tests.
      setLiveConfig: (config: { apiKey: string; baseUrl: string }) => {
        liveConfig = config;
      },
      clearLiveConfig: () => {
        liveConfig = null;
      },
      // Round-118: Tavily live mode. When set, the LLM agent loop's
      // tavily_search / tavily_extract tool calls hit the real Tavily API.
      // setSearchConfig persists it for subsequent chat turns (mirrors
      // Rust SearchProvidersConfig).
      setTavilyLiveConfig: (config: { apiKey: string }) => {
        tavilyLiveConfig = config;
      },
      clearTavilyLiveConfig: () => {
        tavilyLiveConfig = null;
      },
      lastWrite: () => lastWriteData,
      lastWriteSession: () => lastWriteSession,
      // 全部 write_to_shell 记录(含写入目标 tabId) —— Agent Hub e2e
      // 用它断言 initialCommand 写进了新建 tab 的 PTY,而不是旧 tab。
      getShellWrites: () => shellWrites.map((w) => ({ ...w })),
      // Emit an LLM event to the "llm" event channel (used by E2E specs to
      // simulate the Rust event emitter without a real LLM backend).
      //
      // The wire shape is locked: `error` for `tool_call_completed` MUST be
      // the Rust `ToolErrorInfo` shape (`{ code, message, isPermanent }`).
      // A bare string would silently break llmEventListener.ts:338
      // (`evt.error.message` is undefined on a string, so tc.error ends up
      // undefined and `.tc-error-banner` never renders). The discriminated
      // union over `kind` makes the required shape per-event explicit and
      // gives a TS error if a future test drifts — much better than
      // `[key: string]: unknown` which silently accepts anything.
      emitLlmEvent(
        event:
          // 回合类事件(2026-10-25,PR #131 Task 4):统一出口会给**同会话
          // 打开的 mock 回合**逐字段补缺失的 `turn_id` / `turn_origin` /
          // `inline_optimize_attempt_id`(与生产 `IdentifiedLlmEventSink`
          // 同表同语义),已有值不覆盖;显式非 desktop 来源的 IM / peer
          // 手工 fixture 原样透传。见 `stampLlmEvent`。
          | {
              kind: "user_message_committed";
              conversation_id: string;
              message_id: string;
              content?: string;
              turn_id?: string;
              turn_origin?: "desktop" | "im" | "peer";
              inline_optimize_attempt_id?: string;
              ts?: number;
            }
          | {
              kind: "text_delta";
              conversation_id: string;
              message_id: string;
              delta: string;
              turn_id?: string;
              turn_origin?: "desktop" | "im" | "peer";
              inline_optimize_attempt_id?: string;
              ts?: number;
            }
          | {
              kind: "reasoning_delta";
              conversation_id: string;
              message_id: string;
              delta: string;
              turn_id?: string;
              turn_origin?: "desktop" | "im" | "peer";
              inline_optimize_attempt_id?: string;
              ts?: number;
            }
          | {
              kind: "tool_call_started";
              conversation_id: string;
              message_id: string;
              tool_call_id: string;
              name: string;
              args: Record<string, unknown>;
              turn_id?: string;
              turn_origin?: "desktop" | "im" | "peer";
              inline_optimize_attempt_id?: string;
              ts?: number;
            }
          | {
              kind: "tool_call_completed";
              conversation_id: string;
              message_id: string;
              tool_call_id: string;
              result?: { output?: string; redactions?: unknown; metadata?: unknown };
              // Must be ToolErrorInfo shape, NOT a bare string.
              error: { code: string; message: string; isPermanent: boolean } | null;
              stage?: string;
              turn_id?: string;
              turn_origin?: "desktop" | "im" | "peer";
              inline_optimize_attempt_id?: string;
              ts?: number;
            }
          | {
              kind: "assistant_finished";
              conversation_id: string;
              message_id: string;
              finish_reason?: string;
              turn_id?: string;
              turn_origin?: "desktop" | "im" | "peer";
              inline_optimize_attempt_id?: string;
              ts?: number;
            }
          | {
              kind: "chat_finished";
              conversation_id: string;
              message_id: string;
              finish_reason?: string;
              error?: string | null;
              warnings?: string[];
              turn_id?: string;
              turn_origin?: "desktop" | "im" | "peer";
              inline_optimize_attempt_id?: string;
              ts?: number;
            }
          | {
              // P1 (2026-08-16): terminal_write 授权请求。wire 上没有
              // message_id(不挂在任何消息流上),字段与 Rust
              // LlmEvent::TuiControlGrantRequested 一一对应。
              kind: "tui_control_grant_requested";
              conversation_id: string;
              tab_id: string;
              agent_id: string;
              pid: number;
              ts?: number;
            }
          | {
              // v41 (2026-09-02): schedule_manage mutation(add/remove/
              // set_enabled)的一次性授权卡。wire 上无 message_id,也
              // 无 ts(Rust 侧该事件不带时间戳);字段与 Rust
              // LlmEvent::ScheduleChangeRequested 一一对应,可选字段
              // 缺省 = 不上 wire(对齐 Rust None)。
              kind: "schedule_change_requested";
              change_id: string;
              conversation_id: string;
              action: "add" | "remove" | "set_enabled";
              schedule_id?: string;
              enabled?: boolean;
              prompt?: string;
              schedule_kind?: "interval" | "daily";
              interval_minutes?: number;
              daily_time?: string;
              max_runs?: number;
            }
          | {
              // queue_mutation_requested(2026-09-19 任务队列;2026-09-21 跨
              // Agent ToDoList 重设计后 action = create/dispatch/report)。
              // wire 上无 message_id(不挂消息流),可选字段缺省 = 不上
              // wire;字段与 Rust LlmEvent::QueueMutationRequested 一一对应
              // (TS 镜像 src/lib/llmTypes.ts::QueueMutationEvt)。
              kind: "queue_mutation_requested";
              mutation_id: string;
              conversation_id: string;
              action: "create" | "dispatch" | "report";
              item_id?: string;
              title?: string;
              brief?: string;
              target_agent_id?: string;
              target_pane_id?: string;
              target_device_id?: string;
              source_pane_id?: string;
              context?: string;
              precondition?: string;
              watch_pane_id?: string;
              watch_device_id?: string;
              state?: string;
              verdict?: string;
              verdict_summary?: string;
            }
          | {
              // agent_config_optimize_proposed(2026-10-21 通用 Agent 配置
              // 优化):wire 上无 message_id;items 带脱敏后的值。
              kind: "agent_config_optimize_proposed";
              conversation_id: string;
              proposal_id: string;
              agent_id: string;
              path: string;
              items: unknown[];
              // 2026-10-24:产出提案的回合来源(Rust wire 新增键)——
              // 前端据此判定提案归属(非桌面的来源 = 聊天入口 = 可见)。
              turn_origin?: "desktop" | "im" | "peer";
              // 2026-10-24:产出提案的**回合身份**(前端 turnId 原样回传)
              // —— 归属判据第一优先级:命中回合窗口即精确归位。
              turn_id?: string;
              inline_optimize_attempt_id?: string;
              ts?: number;
            }
          | {
              // agent_config_optimize_confirmed(2026-10-21 Phase 2):
              // 状态栏解析确认「已生效」。
              kind: "agent_config_optimize_confirmed";
              conversation_id: string;
              proposal_id: string;
              agent_id: string;
              dimensions: string[];
              ts?: number;
            }
          | {
              // task_mutation_requested(2026-10-04 task_list 受控写)。
              // wire 上无 message_id(不挂消息流),可选字段缺省 = 不上
              // wire;字段与 Rust LlmEvent::TaskMutationRequested 一一对应
              // (TS 镜像 src/lib/llmTypes.ts::TaskMutationEvt)。
              kind: "task_mutation_requested";
              mutation_id: string;
              conversation_id: string;
              action: "create";
              title?: string;
              folder?: string;
            },
      ) {
        emitTauriEvent("llm", event);
      },
      // Directly set llmStreaming in the Zustand store (for stop-button tests).
      setLlmStreaming(v: boolean) {
        const w = window as unknown as Record<string, unknown>;
        const store = w.__zustandStore__ as { getState: () => { setLLMStreaming: (v: boolean) => void } } | undefined;
        if (store) {
          store.getState().setLLMStreaming(v);
        }
      },
      setConversationId(id: string) {
        const w = window as unknown as Record<string, unknown>;
        const store = w.__zustandStore__ as { getState: () => { setCurrentConversationId: (id: string) => void } } | undefined;
        store?.getState()?.setCurrentConversationId(id);
      },
      // setReadScrollback 预置投影后的静态历史 fixture;下一次 prepare
      // 复制当前文本到独立 replay 快照,后续 raw log append 不改变该快照。
      // getScrollback(tabId) returns the CURRENT in-memory log (what
      // the simulated Rust dispatcher has accumulated via
      // sendShellOutput since boot, or what was seeded via
      // setReadScrollback if nothing was appended).
      setReadScrollback(tabId: string, content: string) {
        scrollbackLogs.set(tabId, content);
      },
      getScrollback(tabId: string) {
        return scrollbackLogs.get(tabId) ?? "";
      },
    };
    // v1.1.7 hot-fix:把控制台对象挂回 window —— 之前 refactor 把
    // (window as ...).__YH_E2E__ = { 改成了 const yhE2E = {,所有 spec
    // 都靠 window.__YH_E2E__.setConversationId() 跑,必须最后再赋值回去。
    // (只读访问者升级 const → window property 需要 as unknown cast)
    (window as unknown as { __YH_E2E__: typeof yhE2E }).__YH_E2E__ = yhE2E;
  }, options);
}

declare global {
  interface Window {
    __YH_E2E__: {
      sendShellOutput: (sid: string, data: string, kind?: string) => void;
      getInvokeLog: () => Array<{ cmd: string; args: unknown }>;
      emitObservationCursor: (payload: { epoch: string; revision: string; gap: boolean; invalidated_panes?: string[] }) => void;
      setProxyDiskSnapshot: (snapshot: Pick<ProxyConfigSnapshot, "config" | "has_password" | "revision">) => void;
      clearInvokeLog: () => void;
      /** 2026-09-10 agent 绑定:读 mock 的 agent 配置快照(生产是各 agent
       *  自己的配置文件 + bindings 登记);未知 agent → null。 */
      getModelConfig: (agentId: string) => {
        supported: boolean;
        base_url: string | null;
        model: string | null;
        has_api_key: boolean;
        config_path: string | null;
        entry_id: string | null;
        /** 绑定的模型 id(2026-10-16 v2;entry_id 装 provider id) */
        model_id: string | null;
        via_gateway: boolean | null;
        drift_conflict: boolean;
        /** 绑定 provider 在 keychain 里有没有 key(无绑定 → null) */
        entry_key_present: boolean | null;
        /** 配置形态(2026-10-13 T14;严格边界):gateway / direct(仅存量
         *  可读,不再是写入目标)/ null(空配置或 Revoke 后)。 */
        form: "direct" | "gateway" | null;
      } | null;
      /** 直接改 mock 的 agent 配置:模拟配置文件被外部改过(drift),
       *  或 `entry_id: null` 模拟 v2.2.0 升级前「配置写过、库侧无绑定」。 */
      setModelConfig: (
        agentId: string,
        patch: Partial<{
          base_url: string | null;
          model: string | null;
          has_api_key: boolean;
          entry_id: string | null;
          model_id: string | null;
          via_gateway: boolean | null;
          drift_conflict: boolean;
        }>,
      ) => void;
      /** 2026-10-19(全量目录 Task 17):读 agent 配置文件内存态
       *  (claude-code settings.json / opencode opencode.json 的最小
       *  模型);未建模的 agent → null。 */
      getAgentConfigFile: (agentId: string) => Record<string, unknown> | null;
      /** 整体替换 agent 配置文件内存态(模拟用户手改 / 外部工具写入)。 */
      setAgentConfigFile: (agentId: string, content: unknown) => void;
      /** 直接替换内存模型库([]= 空库),用于「库为空时面板给引导」这类现场。 */
      setProviderCatalog: (entries: unknown[]) => void;
      setModelLibrary: (entries: unknown[]) => void;
      /** Phase 3(2026-10-17 Task 7):驱动 mock 的供应商 OAuth 状态机
       *  (idle / pending / authorized / denied / expired / error)。 */
      setOAuthStatus: (
        providerId: string,
        state: "idle" | "pending" | "authorized" | "denied" | "expired" | "error",
        opts?: { user_code?: string; verification_url?: string; error?: string },
      ) => void;
      /** Phase 2(2026-10-17 Task 4):注入在线模型发现的 outcome(键 =
       *  provider id 或 preset id,provider id 优先);形态见实现侧注释。
       *  busy / stale 等命令 Err 仍走 failCommand。 */
      setModelFetchOutcome: (
        key: string,
        outcome:
          | {
              status: "online";
              models: string[];
              /** 2026-10-22:因「key 形态」被跳过的条目数(计数,无 id 原文)。 */
              skipped_secret_ids?: number;
            }
          | { status: "failed"; error?: string },
      ) => void;
      clearModelFetchOutcome: (key: string) => void;
      /** 2026-10-20(批次一 Task 7):注入连通性自检 outcome(键 = provider
       *  id);生产命令恒 resolve,shim 同形(不写库)。 */
      setTestConnectionOutcome: (
        providerId: string,
        outcome: {
          status:
            | "ok"
            | "auth"
            | "http_status"
            | "timeout"
            | "network"
            | "skipped_oauth";
          latency_ms?: number | null;
          error?: string | null;
        },
      ) => void;
      clearTestConnectionOutcome: (providerId: string) => void;
      /** Round-24:覆写某命令的返回值(优先于 handler);clearInvokeResult 撤销。 */
      setInvokeResult: (cmd: string, val: unknown) => void;
      clearInvokeResult: (cmd: string) => void;
      /** R11:让命令 reject(对齐 Rust 返回 Err),用于覆盖失败降级路径。 */
      failCommand: (cmd: string, message: string) => void;
      clearFailCommand: (cmd: string) => void;
      /** 注入 `agents_model_bind` 的成功落绑定 + 收敛失败的**生产**时序
       *  (设计 §3.4:sync 失败时绑定保留、命令返回 Err)。 */
      failBindAfterCommit: (message: string) => void;
      clearFailBindAfterCommit: () => void;
      emitMenuAction: (id: string) => void;
      emitAgentsInstallEvent: (payload: unknown) => void;
      emitAgentsUpdateEvent: (payload: unknown) => void;
      emitAgentsUninstallEvent: (payload: unknown) => void;
      // 跨机协同 v2: peer:frame 事件桥注入（对齐 Rust PeerFrameEvent:{ from_device_id, frame }）。
      emitPeerFrame: (payload: {
        from_device_id: string;
        direction?: "incoming" | "local_exec";
        frame: { type?: string; kind?: string } & Record<string, unknown>;
      }) => void;
      /** 2026-10-26(Task 5):云端 Token 用量上传状态(改内存态,下次
       *  `usage_upload_get_status` 读到新值)。 */
      setUsageUploadStatus: (patch: Partial<{
        enabled: boolean;
        consent_required: boolean;
        consent_version: string;
        device_id: string | null;
        bucket_size: string | null;
        backfill_pending: boolean;
        last_sync_at: string | null;
        last_error: string | null;
        last_result: string | null;
        last_result_buckets: number | null;
        last_result_reason: string | null;
        waiting_until: string | null;
        revoked: boolean;
        syncing: boolean;
        paused_reason: string | null;
        backfill_suppression_reason: string | null;
        backfill_history_available: boolean;
      history_scope: string | null;
      consent_scope: string | null;
      history_not_before: string | null;
      }>) => void;
      /** 2026-10-26(Task 5):改内存态**并**推 `usage-upload:status` 事件
       *  (生产由 Rust 的 UploadEngine 发)。 */
      emitUsageUploadStatus: (patch: Partial<{
        enabled: boolean;
        consent_required: boolean;
        consent_version: string;
        device_id: string | null;
        bucket_size: string | null;
        backfill_pending: boolean;
        last_sync_at: string | null;
        last_error: string | null;
        last_result: string | null;
        last_result_buckets: number | null;
        last_result_reason: string | null;
        waiting_until: string | null;
        revoked: boolean;
        syncing: boolean;
        paused_reason: string | null;
        backfill_suppression_reason: string | null;
        backfill_history_available: boolean;
      history_scope: string | null;
      consent_scope: string | null;
      history_not_before: string | null;
      }>) => void;
      // B 工作流 task7:tui:interaction 事件注入,wire 形状与 Rust
      // interaction_watch 的 TuiInteractionPayload 一一对应。
      // 2026-09-20:kind 扩 "status_update"(状态栏字段变化),payload
      // 可带 status(模型 / thinking / 权限 / context)。
      emitInteractionEvent: (payload: {
        kind:
          | "waiting"
          | "resolved"
          | "idle"
          | "busy"
          | "agent_appeared"
          | "agent_exited"
          | "status_update";
        tab_id: string;
        agent_id: string;
        excerpt: string;
        options?: { key: string; label: string }[];
        status?: {
          model?: string;
          thinking?: string;
          permission?: string;
          context_pct?: number;
          context_detail?: string;
        };
      }) => void;
      /** 任务队列(2026-09-19 Task 8):直写 controlGrants 授权镜像(内存态),
       *  模拟「授权卡已批准」终态。 */
      grantTerminalWrite: (tabId: string, agentId: string) => Promise<void>;
      /** 2026-10-23(mid-turn 授权丢回合):controlGrants 的 deferred resume
       *  登记数。e2e 用它做「已登记待补发」的同步点 —— toast 5s 自动消失,
       *  拿可见性当同步点在慢 runner 上是 flake 面(review round-8 minor)。 */
      deferredResumeCount: () => Promise<number>;
      /** 任务队列:直调 store.addAgentTodo 入队(2026-09-21 v50,三态
       *  pending/running/failed),返回新条目 id(空串 = 空 title/brief 被拒)。 */
      enqueueQueueTask: (input: {
        title: string;
        brief: string;
        agentId: string;
        paneId?: string;
        /** 2026-10-16(跨机协同 Task 13):远程目标设备 id。 */
        deviceId?: string;
        sourcePaneId?: string;
        precondition?: string;
        watchPaneId?: string;
        context?: string;
      }) => Promise<string | null>;
      setCreateShellSessionId: (id: string) => void;
      setPerTabShellSessionIds: (v: boolean) => void;
      setValidateDirResult: (r: {
        exists: boolean;
        is_dir: boolean;
        writable: boolean;
      }) => void;
      /** E38(2026-09-18):覆写 validate_shell_path 返回(模拟 fs 相关失败)。 */
      setValidateShellPathResult: (r: { ok: boolean; error?: string }) => void;
      /** 2026-11-30(项目维度侧栏):覆写 git_project_resolve 的 cwd → 身份映射。 */
      setGitProjectIdentities: (map: Record<string, unknown>) => void;
      /** 2026-11-30(项目维度侧栏):覆写 git_project_worktrees 的目录 → worktree 列表映射。 */
      setGitProjectWorktrees: (
        byDir: Record<string, Array<{ path: string; branch?: string; is_main: boolean }>>,
      ) => void;
      setProbeEnvText: (text: string) => void;
      setAuditSessions: (sessions: unknown[]) => void;
      setAuditEvents: (sid: string, events: unknown[]) => void;
      /** 运行中 agent 状态栏(2026-09-14):覆写 agent_status_snapshot 的
       *  返回(条目形状见 src/lib/tauri.ts::AgentStatusEntry)。 */
      setAgentStatusSnapshot: (entries: unknown[]) => void;
      /** 运行中 Agent 实例级运行时配置(2026-10-29 Task 6):每次
       *  agent_runtime_config_apply 的 wire 入参(camelCase 顶层)。 */
      getRuntimeApplyCalls: () => Array<{
        tabId: string;
        agentId: string;
        changes: Record<string, string>;
        /** 实例代号是**不透明字符串**(`<pid>:<started_at>`)—— 数字形态在
         *  真实系统上会溢出 u64 / 超出 JS 安全整数范围(2026-10-30 review M2)。 */
        expectedGeneration?: string;
      }>;
      clearRuntimeApplyCalls: () => void;
      /** 注入逐字段执行结果(缺省 = 全部请求字段生效);`reject` 走**命令级
       *  拒绝**(生产同款 `Err(固定码)`,零写入、不回灌状态栏)。 */
      setRuntimeApplyOutcome: (
        tabId: string,
        outcome: {
          applied: string[];
          failed: Array<{
            field: string;
            code: string;
            evidence?: { model_alias: string; available_values: string[] };
          }>;
          reject?: string;
        },
      ) => void;
      clearRuntimeApplyOutcome: (tabId: string) => void;
      /** 改某 tab 的实例读数(代号 / agent 身份)—— 模拟同类型换实例。 */
      setRuntimeInstance: (
        tabId: string,
        instance: { agent_id?: string; generation: string },
      ) => void;
      lastWrite: () => string | null;
      lastWriteSession: () => string | null;
      getShellWrites: () => Array<{
        sessionId: string | null;
        tabId: string | null;
        data: string | null;
      }>;
      emitLlmEvent: (
        event:
          | {
              kind:
                | "user_message_committed"
                | "text_delta"
                | "reasoning_delta"
                | "tool_call_started"
                | "tool_call_completed"
                | "assistant_finished"
                | "chat_finished";
              conversation_id: string;
              message_id: string;
              // Per-kind fields are checked at the call site (TS) — the
              // discriminated union over `kind` makes the wire shape
              // per-event explicit. See the implementation in installTauriShim
              // for the full per-kind payload shapes.
              [key: string]: unknown;
            }
          | {
              // tui_control_grant_requested 的 wire 上没有 message_id
              // (不挂在消息流上),与实现侧的严格联合保持一致。
              kind: "tui_control_grant_requested";
              conversation_id: string;
              tab_id: string;
              agent_id: string;
              pid: number;
              ts?: number;
            }
          | {
              // schedule_change_requested(v41)的 wire 上无 message_id,
              // 也无 ts;可选字段缺省 = 不上 wire。与实现侧严格联合一致。
              kind: "schedule_change_requested";
              change_id: string;
              conversation_id: string;
              action: "add" | "remove" | "set_enabled";
              schedule_id?: string;
              enabled?: boolean;
              prompt?: string;
              schedule_kind?: "interval" | "daily";
              interval_minutes?: number;
              daily_time?: string;
              max_runs?: number;
            }
          | {
              // queue_mutation_requested 的 wire 上无 message_id;可选字段
              // 缺省 = 不上 wire,与实现侧严格联合一致(镜像
              // src/lib/llmTypes.ts::QueueMutationEvt)。
              kind: "queue_mutation_requested";
              mutation_id: string;
              conversation_id: string;
              action: "create" | "dispatch" | "report";
              item_id?: string;
              title?: string;
              brief?: string;
              target_agent_id?: string;
              target_pane_id?: string;
              target_device_id?: string;
              source_pane_id?: string;
              context?: string;
              precondition?: string;
              watch_pane_id?: string;
              watch_device_id?: string;
              state?: string;
              verdict?: string;
              verdict_summary?: string;
            }
          | {
              // agent_config_optimize_proposed(2026-10-21 通用 Agent 配置
              // 优化):wire 上无 message_id;items 带脱敏后的值。
              kind: "agent_config_optimize_proposed";
              conversation_id: string;
              proposal_id: string;
              agent_id: string;
              path: string;
              items: unknown[];
              // 2026-10-24:产出提案的回合来源(Rust wire 新增键)——
              // 前端据此判定提案归属(非桌面的来源 = 聊天入口 = 可见)。
              turn_origin?: "desktop" | "im" | "peer";
              // 2026-10-24:产出提案的**回合身份**(前端 turnId 原样回传)
              // —— 归属判据第一优先级:命中回合窗口即精确归位。
              turn_id?: string;
              inline_optimize_attempt_id?: string;
              ts?: number;
            }
          | {
              // agent_config_optimize_confirmed(2026-10-21 Phase 2):
              // 状态栏解析确认「已生效」。
              kind: "agent_config_optimize_confirmed";
              conversation_id: string;
              proposal_id: string;
              agent_id: string;
              dimensions: string[];
              ts?: number;
            }
          | {
              // task_mutation_requested(2026-10-04 task_list 受控写)。
              // wire 上无 message_id(不挂消息流),可选字段缺省 = 不上
              // wire;字段与 Rust LlmEvent::TaskMutationRequested 一一对应
              // (TS 镜像 src/lib/llmTypes.ts::TaskMutationEvt)。
              kind: "task_mutation_requested";
              mutation_id: string;
              conversation_id: string;
              action: "create";
              title?: string;
              folder?: string;
            },
      ) => void;
      setLlmStreaming: (v: boolean) => void;
      setConversationId: (id: string) => void;
      setReadScrollback: (tabId: string, content: string) => void;
      getScrollback: (tabId: string) => string;
      setLlmChatError: (msg: string) => void;
      clearLlmChatError: () => void;
      getLlmChatCalls: () => Array<{ cmd: string; args: unknown }>;
      emitGitRequest: (id: string, operation: Record<string, string>, write: boolean) => void;
      /** 2026-10-25(PR #131 Task 4):经统一出口发出的全部 `llm` 事件快照
       *  (含 mock 按 `llm_chat` 上行身份补上的 `turn_id` / `turn_origin` /
       *  `inline_optimize_attempt_id`)。用于断言身份真的上了 wire。 */
      getEmittedLlmEvents: () => Array<Record<string, unknown>>;
      // IM channel(Task 9 e2e):最近一次 channel_start 的完整 wire
      // payload({args:{...}}),未 start 过为 null。
      getLastChannelStartArgs: () => unknown;
      setLiveConfig: (config: { apiKey: string; baseUrl: string }) => void;
      clearLiveConfig: () => void;
      setTavilyLiveConfig: (config: { apiKey: string }) => void;
      clearTavilyLiveConfig: () => void;
      // v1.1.7:外部链接 side-channel(由 plugin:opener|open_url handler 写)
      lastExternalUrl: string | null;
      externalUrlCalls: number;
      resetExternalUrl: () => void;
    };
  }
}
