// 应用内网络代理(2026-10-29 Task 5):前端 IPC 包装 + 纯展示/解析辅助。
//
// 安全契约:
// - 公开配置 AppProxyConfig 只有 12 个非敏感顶层字段,密码永远不在这里出现。
// - 密码只作为 `proxy_config_set` 的一次性入参(`password` 或
//   `advanced_passwords`),不写 localStorage / zustand,也不从后端读回。
// - wire 是 snake_case:Tauri 2 不自动转换 struct 字段,`ProxySetArgs`
//   逐字匹配 `{ config, password, clear_password, expected_revision,
//   advanced_passwords, clear_advanced_passwords }`。
import { invoke } from "@tauri-apps/api/core";

export type ProxyProtocol = "http" | "https" | "socks5";

export const PROXY_SCOPES = [
  "models",
  "gateway",
  "account",
  "usage",
  "search",
  "channels",
  "remote",
  "updates",
] as const;
export type ProxyScope = (typeof PROXY_SCOPES)[number];

export interface ProxyEndpointConfig {
  enabled: boolean;
  host: string;
  port: number;
  auth_enabled: boolean;
  username: string;
}

export function emptyProxyEndpoint(): ProxyEndpointConfig {
  return {
    enabled: false,
    host: "",
    port: 8080,
    auth_enabled: false,
    username: "",
  };
}

export type AdvancedProxyPasswordPresence = Record<
  ProxyProtocol,
  boolean | null
>;
export type AdvancedProxyPasswordUpdates = Record<
  ProxyProtocol,
  string | null
>;

export interface AdvancedProxyCredentialUpdate {
  passwords: AdvancedProxyPasswordUpdates;
  clearPasswords: ProxyProtocol[];
}

/** Rust `kaya_core::net::proxy::AppProxyConfig` 的 TS 镜像(无密码字段)。 */
export interface AppProxyConfig {
  enabled: boolean;
  protocol: ProxyProtocol;
  host: string;
  port: number;
  auth_enabled: boolean;
  username: string;
  bypass: string[];
  direct_scopes: ProxyScope[];
  per_protocol: boolean;
  http: ProxyEndpointConfig;
  https: ProxyEndpointConfig;
  socks5: ProxyEndpointConfig;
}

export const PROXY_PROTOCOLS: readonly ProxyProtocol[] = [
  "http",
  "https",
  "socks5",
];

/** `proxy_config_get` 的脱敏快照：配置 + 密码存在性。 */
export interface ProxyConfigSnapshot {
  config: AppProxyConfig;
  /** 高级 HTTP / HTTPS / SOCKS5 端点的密码存在性；null = 读取失败或未知。 */
  advanced_has_password: AdvancedProxyPasswordPresence;
  /**
   * keychain 中是否存在代理密码。`null` = 读取失败（设置页按未知处理，
   * 留空保存时交给 Rust 再判定），绝不包含密码值本身。
   */
  has_password: boolean | null;
  /**
   * 代理运行时不可用的原因（配置损坏 / keychain 失败 / 启动锁超时）。
   * 非空时 `config` 是可用于编辑和修复的持久化草稿（文件也坏则是
   * disabled 默认值），设置页必须保持可保存。
   */
  unavailable: string | null;
  /** 这份磁盘配置与密码提交来源的非敏感版本标识。 */
  revision: string;
  /** 磁盘版本尚未在当前应用进程中应用（包括只换密码的情况）。 */
  needs_apply: boolean;
  /**
   * 兼容加载时被忽略的非法直连例外条数（2026-11-04,#172 复审）。
   *
   * 旧版本可能把 URL / 端口 / 路径 / 下划线 / 非 ASCII 等形态写进
   * bypass；运行态逐条忽略、保留合法条目，这些目标已回到代理路径。
   * **零内容**：只有条数，绝不携带原始条目 / 主机名（内网主机名本身敏感）。
   * 用户显式保存后按过滤后的列表整写，计数归零。
   */
  legacy_bypass_ignored: number;
}

/** 无参 bare invoke(与 probe_env / get_home_dir 同款 singleton 例外)。 */
export async function getProxyConfig(): Promise<ProxyConfigSnapshot> {
  return invoke<ProxyConfigSnapshot>("proxy_config_get");
}

/**
 * 保存并立即应用。
 *
 * `password` 语义与 Rust `ProxySetArgs` 一致:
 * - `null` + `clearPassword=false` → 保留旧密码(Keep)
 * - 字符串 → 设置新密码(Set)
 * - `null` + `clearPassword=true` → 清除密码(Delete)
 *
 * `config` 只含非敏感字段,密码永不进入公开配置。
 * `advanced.passwords` 中每个端点的 `null` 同样是 Keep;`clearPasswords`
 * 列出要删除的端点槽位。单端点与高级模式不能在同一笔保存里混用凭据。
 */
export async function saveProxyConfig(
  config: AppProxyConfig,
  password: string | null,
  clearPassword: boolean,
  expectedRevision: string | null,
  advanced?: AdvancedProxyCredentialUpdate,
): Promise<ProxyConfigSnapshot> {
  return invoke<ProxyConfigSnapshot>("proxy_config_set", {
    args: {
      config,
      password,
      clear_password: clearPassword,
      expected_revision: expectedRevision,
      ...(advanced
        ? {
            advanced_passwords: advanced.passwords,
            clear_advanced_passwords: advanced.clearPasswords,
          }
        : {}),
    },
  });
}

/**
 * bypass 输入(逗号分隔)→ 数组。
 *
 * 空字符串 = 无自定义例外;但只要出现了空条目(`a,,b` / 尾逗号)就报
 * 错误而不是静默丢弃 —— 静默丢弃会让用户以为规则已生效。通配符同样
 * 拒绝(Rust `validate()` 也拒绝)。
 */
export type BypassParseResult =
  | { ok: true; entries: string[] }
  | { ok: false; error: "blank" | "wildcard" };

export function parseBypassInput(raw: string): BypassParseResult {
  if (raw.trim() === "") return { ok: true, entries: [] };
  const entries = raw.split(",").map((entry) => entry.trim());
  if (entries.some((entry) => entry === "")) {
    return { ok: false, error: "blank" };
  }
  if (entries.some((entry) => entry.includes("*"))) {
    return { ok: false, error: "wildcard" };
  }
  return { ok: true, entries };
}

/** 脱敏摘要片段:协议大写 + host:port。不读取任何认证信息。 */
export function proxyEndpointLabel(
  config: Pick<AppProxyConfig, "protocol" | "host" | "port">,
): string {
  return `${config.protocol.toUpperCase()} · ${config.host}:${config.port}`;
}

export function proxyConfigLabel(config: AppProxyConfig): string {
  if (!config.per_protocol) return proxyEndpointLabel(config);
  return PROXY_PROTOCOLS.filter((protocol) => config[protocol].enabled)
    .map((protocol) => {
      const endpoint = config[protocol];
      return `${protocol.toUpperCase()} · ${endpoint.host}:${endpoint.port}`;
    })
    .join(" + ");
}

function isProxyEndpointConfig(value: unknown): value is ProxyEndpointConfig {
  if (!value || typeof value !== "object") return false;
  const endpoint = value as Partial<ProxyEndpointConfig>;
  return (
    typeof endpoint.enabled === "boolean" &&
    typeof endpoint.host === "string" &&
    typeof endpoint.port === "number" &&
    typeof endpoint.auth_enabled === "boolean" &&
    typeof endpoint.username === "string"
  );
}

function isAdvancedProxyPasswordPresence(
  value: unknown,
): value is AdvancedProxyPasswordPresence {
  if (!value || typeof value !== "object") return false;
  const presence = value as Partial<AdvancedProxyPasswordPresence>;
  return PROXY_PROTOCOLS.every(
    (protocol) =>
      presence[protocol] === null || typeof presence[protocol] === "boolean",
  );
}

/** 防御式校验(getProxyConfig 在异常环境下可能返回 undefined)。 */
export function isProxyConfigSnapshot(
  value: unknown,
): value is ProxyConfigSnapshot {
  if (!value || typeof value !== "object") return false;
  const candidate = value as Partial<ProxyConfigSnapshot>;
  return (
    isAppProxyConfig(candidate.config) &&
    isAdvancedProxyPasswordPresence(candidate.advanced_has_password) &&
    (candidate.has_password === null ||
      typeof candidate.has_password === "boolean") &&
    (candidate.unavailable === null ||
      typeof candidate.unavailable === "string") &&
    typeof candidate.revision === "string" &&
    typeof candidate.needs_apply === "boolean" &&
    (candidate.legacy_bypass_ignored === undefined ||
      typeof candidate.legacy_bypass_ignored === "number")
  );
}

/** 防御式校验配置体本身(调用方可能只拿到 config 字段)。 */
export function isAppProxyConfig(value: unknown): value is AppProxyConfig {
  if (!value || typeof value !== "object") return false;
  const candidate = value as Partial<AppProxyConfig>;
  return (
    typeof candidate.enabled === "boolean" &&
    (candidate.protocol === "http" ||
      candidate.protocol === "https" ||
      candidate.protocol === "socks5") &&
    typeof candidate.host === "string" &&
    typeof candidate.port === "number" &&
    typeof candidate.auth_enabled === "boolean" &&
    typeof candidate.username === "string" &&
    Array.isArray(candidate.bypass) &&
    candidate.bypass.every((entry) => typeof entry === "string") &&
    Array.isArray(candidate.direct_scopes) &&
    candidate.direct_scopes.every(
      (entry) =>
        typeof entry === "string" &&
        (PROXY_SCOPES as readonly string[]).includes(entry),
    ) &&
    typeof candidate.per_protocol === "boolean" &&
    isProxyEndpointConfig(candidate.http) &&
    isProxyEndpointConfig(candidate.https) &&
    isProxyEndpointConfig(candidate.socks5)
  );
}
