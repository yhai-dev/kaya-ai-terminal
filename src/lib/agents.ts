import { invoke } from "@tauri-apps/api/core";
import type { ModelProvider, ProviderModel } from "./modelLibrary";
import { endpointUsable, gatewayOpenAiSlices, modelProtocolCovers } from "./modelLibrary";
import { refreshRunningAgentStatuses } from "./runningAgents";

export interface InstallMethodInfo {
  kind: "script" | "brew" | "npm" | "release";
  command: string;
  available: boolean;
  recommended: boolean;
}

export type AgentLaunchReadiness = "ready" | "not_installed" | "not_on_runtime_path" | "unknown";

export interface AgentInfo {
  id: string;
  display_name: string;
  homepage: string | null;
  installed: boolean;
  version: string | null;
  install_methods: InstallMethodInfo[];
  /** 本机是否有可用卸载途径(npm/brew 归属校验;script 装的恒 false) */
  can_uninstall: boolean;
  /** 2026-10-06(P1-4):是否有可用的更新途径(与 can_uninstall 同源);
   *  false 时面板禁用「更新」按钮,不再点了才报错。 */
  can_update: boolean;
  /** 现有 Codex 无法安全地自动更新时，显示保留安装的原因和手动切换方法。 */
  codex_update_error?: string;
  /** builtin 识别名(catalog detect.command;「识别名」展示的锚点,2026-09-13 改名覆盖层) */
  detect_command: string;
  /** 当前生效的自定义识别名(agent-overrides.json,无 → []);识别名全集 = [detect_command] ∪ aliases ∪ extra_commands */
  extra_commands: string[];
  /** catalog 内建进程别名(2026-09-27 v2.4.4,如 kimi-code 的 proctitle 改写;检测专用,不影响 launch) */
  aliases: string[];
  /** 有效启动命令:有 override 时首 token 已替换为 extra_commands[0](参数保留) */
  launch_command: string;
  launch_readiness?: AgentLaunchReadiness;
  /** 有效原生续聊命令;未声明时为 null,UI 不提供续聊入口 */
  resume_command: string | null;
  /** 探测到的绝对路径(未安装 / 解析不到 → null;分叉提示插值用) */
  bin_path: string | null;
  codex_install_source?: "managed" | "npm" | "homebrew" | "system";
  /**
   * 新终端 / 新 kaya tab 的 PATH 能否解析到该命令(2026-09-12)。
   * null = 未安装;false = 探测到了但运行时环境找不到(nvm 多版本分叉)。
   */
  runtime_visible: boolean | null;
  /** 是否可用「安装到当前环境」修复(runtime_visible==false 且当前环境 npm 可用) */
  repair_available: boolean;
}

export interface AgentsListResult {
  agents: AgentInfo[];
  warnings: string[];
}

export async function agentsList(): Promise<AgentsListResult> {
  return invoke<AgentsListResult>("agents_list");
}

/** agents_install 返回:后台任务已启动(进度走 agents-install 事件)。 */
export interface InstallStarted {
  operation_id: string;
  agent_id: string;
  method: "npm" | "brew" | "script" | "release";
  command: string;
}

export async function agentsInstall(agentId: string, enableObservation = false): Promise<InstallStarted> {
  return invoke<InstallStarted>("agents_install", { agentId, ...(enableObservation ? { enableObservation: true } : {}) });
}

/**
 * 把 agent 安装到**当前运行时环境**(新终端 / 新 tab 的 PATH,即 nvm 默认
 * 版本)。仅由面板在「探测到副本但运行时可见性为 false」时显式触发 ——
 * Rust 侧用运行时 PATH 上的 npm 安装(而不是探测到副本的 sibling npm),
 * 刻意多装一份副本到用户实际使用的 prefix(2026-09-12)。事件流复用
 * `agents-install`(进度/结果 toast 与普通安装同源)。
 */
export async function agentsInstallRuntime(agentId: string): Promise<InstallStarted> {
  return invoke<InstallStarted>("agents_install_runtime", { agentId });
}

/** agents_update 返回:后台任务已启动(进度走 agents-update 事件,payload 同 InstallEvent)。 */
export async function agentsUpdate(agentId: string): Promise<InstallStarted> {
  return invoke<InstallStarted>("agents_update", { agentId });
}

/** agents_uninstall(2026-08-27):进度走 agents-uninstall 事件;script 装的会被 Rust 拒绝。 */
export async function agentsUninstall(agentId: string): Promise<InstallStarted> {
  return invoke<InstallStarted>("agents_uninstall", { agentId });
}

// ─── 2026-09-13:改名 agent 命令名覆盖层 ───────────────────────────────
// 用户把 agent CLI 改名/包 wrapper 后,自定义命令名登记进
// agent-overrides.json;detect / 前台识别 / npm 归属 / launch 走
// builtin ∪ aliases(2026-09-27 进程别名)∪ overrides 并集,agent_id
// 身份不变( spec:
// docs/superpowers/specs/2026-09-13-renamed-agent-command-design.md)。

/** agent_overrides_get 的单条返回(字段 snake_case)。 */
export interface AgentOverrideEntry {
  agent_id: string;
  commands: string[];
}

/** 读改名覆盖表(缺文件/坏 JSON 时 Rust 降级为空数组)。 */
export async function agentOverridesGet(): Promise<AgentOverrideEntry[]> {
  return invoke<AgentOverrideEntry[]>("agent_overrides_get");
}

/**
 * 设置某 agent 的自定义识别名(整体替换;空数组 = 删除覆盖)。校验在
 * Rust `set_commands`(非空/裸命令名/≤128/去重),Err 文案直接 toast。
 * 顶层参数走默认 camelCase 映射(与 agentsModelBind 同款):传
 * `{ agentId, commands }`。
 */
export async function agentOverridesSet(
  agentId: string,
  commands: string[],
): Promise<void> {
  return invoke<void>("agent_overrides_set", { agentId, commands });
}

/** 单次安装方式尝试的报告(2026-09-17 方式降级链;字段 snake_case,
 *  与 Rust `AttemptReport` 同构)。 */
export interface InstallAttempt {
  /** "npm" | "brew" | "script" */
  method: string;
  /** 渲染出的完整命令(诊断展示用) */
  command: string;
  success: boolean;
  code: number | null;
  error: string | null;
  /** 该次尝试的子进程输出尾部(有界) */
  output_tail: string[];
}

/** `agents-install` 事件 payload(serde tag = kind)。 */
export type InstallEvent =
  | { kind: "log"; agent_id: string; operation_id?: string; line: string }
  | {
      kind: "done";
      agent_id: string;
      operation_id?: string;
      /** 2026-10-06(P1-3):显示名随事件携带,toast 用;可选是为了兼容
       *  测试/旧生产者的 payload,消费端 `?? agent_id` 兜底。 */
      display_name?: string;
      success: boolean;
      code: number | null;
      error: string | null;
      /** 子进程输出的最后若干行(2026-08-21,失败诊断用) */
      output_tail: string[];
      /** W3.4(2026-08-28):装完 detect 不到时的警告 —— npm 实际全局
       *  prefix 路径(空串 = prefix 也没查到);null = 无警告。 */
      warning: string | null;
      /** 终端安装成功后，系统 Codex 未通过 Chat 程序校验的原因。 */
      codex_chat_error?: string;
      /** 2026-09-17 方式降级链:全部尝试的报告(按执行顺序;成功时含
       *  成功前失败的尝试)。 */
      attempts: InstallAttempt[];
    };

/** agents_model_config_get 返回(永不含 key 明文)。 */
export interface ModelConfigStatus {
  supported: boolean;
  base_url: string | null;
  model: string | null;
  has_api_key: boolean;
  config_path: string | null;
  /**
   * 本 agent 绑定的库 provider id(库文件顶层 `bindings` 记录,2026-09-10
   * agent 绑定 spec §4.1);无绑定 → null。UI 的「使用中」由它判定 —— 值相同
   * 不代表在用(只改 key 时值仍相同,旧的值匹配判定会误报「使用中」)。
   *
   * 2026-10-16(供应商分层 Task 8/11):**wire 键名保留 `entry_id`,值现在是
   * provider id(`p_`…)**;v1→v2 迁移没能改写的 legacy 载体绑定仍可能装
   * 老 entry id(`m_`…),前端反查 provider 时要同时比 `id` 与
   * `legacy_entry_id`。绑定的模型 id 在 `model_id` 字段。
   */
  entry_id: string | null;
  /**
   * 绑定的模型 id(2026-10-16 Task 11 新增,与 entry_id 同源 = 库 bindings):
   * 新形状绑定 → 模型 id;legacy 载体绑定(模型待定)/ 无绑定 / 该 agent
   * 不支持配置 → null。两级「默认模型」select 的当前值由
   * `entry_id` + `model_id` 合成。
   */
  model_id?: string | null;
  /**
   * 绑定的库 provider 在 keychain 里**是否有 key**(m2,2026-09-10 复审修复):
   * 有绑定 → true / false;无绑定 / 该 agent 不支持配置 → null(此时本字段
   * 不参与 drift 判定)。
   *
   * 为什么需要它:drift 只比 base_url/model 时,「agent 配置文件里的 key 被
   * 外部改掉 / 删掉」既没有提示、按钮又因 active 被禁用 —— 用户没有把文件
   * 收敛回条目的路径。key 存在性与 `has_api_key`(配置文件里有没有 key)
   * 不一致同样是 drift。
   */
  entry_key_present: boolean | null;
  /**
   * 配置形态(模型网关 §14.1 期望态,2026-10-13):配置文件指向本机网关
   * 回环(`http://127.0.0.1:<port>`)且 model 是 `kaya/<slug>` 别名
   * (slug 缺失回退 `kaya/<entry_id>` legacy 形态)→
   * `"gateway"`;有端点值 → `"direct"`;空配置 → `null`。toast 分支
   * (§15.6:「即时生效」只在网关形态下说)与面板提示用;drift 判定不走它
   * (仍是配置值 vs 期望态比对)。
   */
  form: "direct" | "gateway" | null;
  /**
   * §17.3(2026-10-14):per-agent 网关开关(「经网关路由」)。有绑定 →
   * true / false;无绑定 / 不支持 → null(开关不渲染)。
   */
  via_gateway: boolean | null;
  /**
   * §17.5(2026-10-14):冲突徽标 —— 已接入网关(via=true)且配置被外部
   * 改动(§17.4 冲突态,Rust 只读复算,与 sync 裁决同一分类器),等用户
   * 显式「重新接入」。**不要用值比对代替它**(网关形态下端点值与条目
   * 永远不相等,值比对必误报)。
   */
  drift_conflict: boolean;
}

export async function agentsModelConfigGet(agentId: string): Promise<ModelConfigStatus> {
  return invoke<ModelConfigStatus>("agents_model_config_get", { agentId });
}

/**
 * 把 agent 绑定到库 provider 的某个模型,并立即按该绑定收敛一次 agent
 * 配置(2026-09-10 agent 配置归属收敛 §3.4):**前端只传「选哪条 provider
 * 的哪个模型」** —— base_url / model / api_key 全部由 Rust 从模型库 +
 * keychain 解析,不再跨越 IPC(旧的 `agents_model_config_apply` 接受裸的
 * 模型身份字段,是「两处配置都生效」的根源)。
 * 返回收敛后的 status + 目标 agent 的非致命警告,免去调用方再发一次
 * `agents_model_config_get`。
 *
 * 顶层参数名是 camelCase:tauri-macros 2.x 默认把 Rust 参数 `agent_id` /
 * `provider_id` / `model_id` 映射成 `agentId` / `providerId` / `modelId`
 * (2026-10-16 Task 6/7:参数从 `entryId` 换 `{providerId, modelId}`;
 * 需要 snake_case 的命令必须显式 `#[tauri::command(rename_all = "snake_case")]`)。
 */
/** agents_model_bind 返回(wire snake_case):收敛后的 status + 目标 agent
 *  的非致命警告(2026-10-07 review P2:codex 模型 catalog 生成失败等,此前
 *  只落 warn 级 app_log,面板看不到)。 */
export interface ModelBindResult {
  status: ModelConfigStatus;
  warnings: string[];
}

export async function agentsModelBind(
  agentId: string,
  providerId: string,
  modelId: string,
): Promise<ModelBindResult> {
  const result = await invoke<ModelBindResult>("agents_model_bind", {
    agentId,
    providerId,
    modelId,
  });
  // 绑定变更直接改写卡片模型段兜底来源,重拉快照刷新(2026-09-20 review R1)
  refreshRunningAgentStatuses();
  return result;
}

/**
 * §17.3(2026-10-14):翻转 per-agent 网关开关(「经网关路由」)。Rust 在
 * 同一把锁内置位 + force 全量 sync(显式用户动作:via=true + 网关 Active
 * → 收敛网关形态;via=true 但网关未启用 → 暂不写任何配置,前端 toast
 * 说明「启用后生效」;via=false → Revoke:撤除 kaya 写入的全部标记键,
 * agent 回落自有配置(§20 严格边界:真实 base_url / key 永不落配置)),返回收敛后的 status + 警告
 * (与 agentsModelBind 同形状)。owner 被异 variant 持有时 reject 的 error
 * 串带 `gateway_owner_blocked:<variant>` sentinel(同网关开关惯例)。
 */
export async function agentsModelSetViaGateway(
  agentId: string,
  viaGateway: boolean,
): Promise<ModelBindResult> {
  const result = await invoke<ModelBindResult>("agents_model_set_via_gateway", {
    agentId,
    viaGateway,
  });
  refreshRunningAgentStatuses();
  return result;
}

/**
 * 2026-10-19(全量模型目录 Task 2):翻转 per-agent「只显示绑定模型」开关
 * (模型网关卡的 onlyBoundModel)。true 时 agent picker / catalog 只写绑定
 * 模型一行;false(默认)写模型库全量可用候选。Rust 在同一把锁内置位 +
 * force sync 该 agent,返回收敛后的库 provider 列表(与 agentsModelUnbind
 * 同形状)。网关未接入时开关置灰是前端的事 —— 命令本身只改库 + 收敛。
 *
 * 顶层参数 camelCase:tauri-macros 默认映射 `agent_id` / `only_bound_model`
 * → `{ agentId, onlyBoundModel }`。
 */
export async function agentsModelSetScope(
  agentId: string,
  onlyBoundModel: boolean,
): Promise<ModelProvider[]> {
  const providers = await invoke<ModelProvider[]>("agents_model_set_scope", {
    agentId,
    onlyBoundModel,
  });
  refreshRunningAgentStatuses();
  return providers;
}

/**
 * 2026-10-19(全量模型目录 Task 13,spec §7.4):翻转 codex「全局接管」开关
 * (绑定上的 globalTakeover)。true 时网关形态除写 `kaya.config.toml`
 * profile 外,还写进官方 base `~/.codex/config.toml`(快照先行,只写
 * loopback + 占位 token)—— 裸跑 codex(含 ChatGPT 桌面版拉起的会话)
 * 也走网关;关闭 / 停网关 / 退出 / 崩溃对账经快照恢复用户原值。只对
 * codex 生效:其它 agentId reject(`model_agent_unsupported` sentinel)。
 * 返回收敛后的 status + 警告(与 agentsModelSetViaGateway 同形状,
 * 只回结果不回 key)。
 *
 * 顶层参数 camelCase:tauri-macros 默认映射 `agent_id` / `enabled`
 * → `{ agentId, enabled }`。
 */
export async function agentsModelSetGlobalTakeover(
  agentId: string,
  enabled: boolean,
): Promise<ModelBindResult> {
  const result = await invoke<ModelBindResult>(
    "agents_model_set_global_takeover",
    {
      agentId,
      enabled,
    },
  );
  refreshRunningAgentStatuses();
  return result;
}

/** 解析出的单协议端点(v2:base_url 来自 provider 端点切片,model 来自
 *  `ProviderModel` —— 绑定校验/禁选判定只需要「能不能用」,返回值主要供
 *  测试钉住解析口径)。 */
export interface ResolvedEndpoint {
  base_url: string;
  model: string;
}

export type AgentProtocol = "anthropic" | "openai";

/** agent → 协议矩阵(2026-09-08 spec §2.3);未知 agent → null。 */
export function agentProtocol(agentId: string): AgentProtocol | null {
  switch (agentId) {
    case "claude-code":
      return "anthropic";
    case "kimi-code":
    case "opencode":
    case "codex":
      return "openai";
    default:
      return null;
  }
}

/** 端点切片可用性(与 Rust `usable_v2` / `provider_endpoint_available`
 *  同口径):切片存在 + 启用 + base_url trim 后非空。v2 起 model 不在
 *  端点上,不参与这里的判定。 */
function usableBaseUrl(
  ep: { base_url: string; enabled?: boolean } | null,
): string | null {
  return endpointUsable(ep) ? ep!.base_url.trim() : null;
}

/** 按 agent 协议解析 (provider, model) 是否可绑定;不可 → null
 *  (UI 据此把模型在「默认模型」select 里禁选;Rust Bind 校验同口径,
 *  是最终的硬闸)。
 *
 *  v43(2026-09-10 统一模型库):数据源从 agent-providers.json 换成统一库;
 *  2026-10-16(供应商分层 Task 11):入参从 ModelEntry 换
 *  (ModelProvider, ProviderModel) —— 端点在 provider 级、模型自带
 *  enabled / protocols 归属。
 *
 *  判定 = 端点可用 + 模型启用 + 模型 protocols 覆盖该协议
 *  (`modelProtocolCovers`,与 Rust `model_protocol_covers` 同口径)。
 *  openai 族端点缺失 / 停用时**回退 chat 切片**(2026-09-10 实施中修订,
 *  「一处配置两处可用」):chat 端点本身就是 OpenAI 兼容 chat-completions
 *  语义。anthropic 侧**不回退**:Messages API 与 chat-completions 协议不通。
 *
 *  n2(2026-09-10 复审修复):返回值一律 trim —— Rust 侧比对是 trim 后相等,
 *  原样透传会让「库里被手工加了空格」变成「Rust 认为一致、UI 一直显示
 *  drift」。 */
export function resolveEndpoint(
  provider: ModelProvider,
  model: ProviderModel,
  agentId: string,
): ResolvedEndpoint | null {
  const proto = agentProtocol(agentId);
  if (!proto) return null;
  // 模型级停用(2026-10-16 v2):视同缺席 —— 与 Rust Bind 校验的
  // `model_provider_model_disabled` 分支同口径。
  if (model.enabled === false) return null;
  if (!modelProtocolCovers(model, proto)) return null;
  if (proto === "anthropic") {
    const base = usableBaseUrl(provider.anthropic);
    return base ? { base_url: base, model: model.id.trim() } : null;
  }
  // codex(2026-11-21 Responses→Chat):入站 Responses 的实际切片 =
  // `gatewayOpenAiSlices` 镜像 —— 原生优先,无原生时 Chat 适配,显式
  // `responses_via_chat` 强制走 Chat(无 Chat 切片 → 无切片,不回原生)。
  // 与 Rust `gateway_protocol_slice`(OpenAiResponses)同口径。
  if (agentId === "codex") {
    const base = gatewayOpenAiSlices(provider, model).responsesBaseUrl;
    return base ? { base_url: base, model: model.id.trim() } : null;
  }
  // openai 族(kimi-code / opencode):openai 切片优先,缺失 / 停用回退 chat 切片。
  const base = usableBaseUrl(provider.openai) ?? usableBaseUrl(provider.chat);
  return base ? { base_url: base, model: model.id.trim() } : null;
}

/**
 * 「端点存在但被停用」判定(2026-09-18 E52b):resolveEndpoint 解析不出时
 * 区分「从未配置」(面板给 noEndpoint)与「配过但被停用」—— 后者给可行动
 * 提示(去「设置 → 模型」重新启用)。返回应提示的切片名;无停用切片
 * 或切片从未配置 → null。
 *
 * openai 协议的口径:openai 切片存在且停用 → "openai";openai 缺失时回退源
 * chat 停用 → "chat"(与 resolveEndpoint 的回退顺序一致;codex 自
 * 2026-11-21 起同样认 Chat 适配,停用提示与 openai 族同走通用分支)。
 * 调用方只在「不可用」(resolveEndpoint === null)时才展示该提示 ——
 * openai 停用但 chat 回退可用时照常可绑定,不提示。
 *
 * 2026-10-16(v2):端点不再带 model,本判定只看 provider 的切片,
 * 与模型无关(模型级停用由 resolveEndpoint 的 enabled 闸表达)。
 */
export function disabledEndpointFor(
  provider: ModelProvider,
  agentId: string,
): "chat" | "anthropic" | "openai" | null {
  const proto = agentProtocol(agentId);
  if (!proto) return null;
  if (proto === "anthropic") {
    return provider.anthropic && provider.anthropic.enabled === false ? "anthropic" : null;
  }
  if (provider.openai) {
    return provider.openai.enabled === false ? "openai" : null;
  }
  return provider.chat && provider.chat.enabled === false ? "chat" : null;
}

/**
 * 该 agent 协议对应的 provider 端点是否可用(只看 provider 切片,不看模型
 * 级协议归属;与 `resolveEndpoint` 的端点闸同口径):
 *  - anthropic 族(Claude Code)只看 anthropic 切片(不回退);
 *  - openai 族(kimi-code / opencode)openai 切片优先、缺失 / 停用回退 chat;
 *  - codex(2026-11-21 Responses→Chat):入站 Responses 有实际切片即可 —
 *    原生 Responses 声明 **或** Chat 回退(适配)都算(`gatewayOpenAiSlices`
 *    以合成「清除行级偏好」的模型参数求 provider 级可用性,与 Rust
 *    `gateway_protocol_slice` 同口径)。
 *
 * 用途:把「端点在,但模型协议不覆盖」与「端点真的没有 / 停用」分开 ——
 * 两者的可行动路径不同(前者改模型的协议归属,后者去配端点)。Agents 详情页
 * 「默认模型」select 的禁选原因据此给出精确的 `protocolNotCovered`。
 *
 * 端点可用性复用 `modelLibrary.ts::endpointUsable`(与 Chat 投影同一口径),
 * 不另写一份端点谓词。
 */
export function protocolEndpointUsable(
  provider: ModelProvider,
  agentId: string,
): boolean {
  // 合成「清除行级偏好」的模型参数:provider 级可用性只看端点形态,
  // 不被某个模型的显式 responses_via_chat 影响。
  if (agentId === "codex") {
    return gatewayOpenAiSlices(provider, {}).responsesBaseUrl !== null;
  }
  const proto = agentProtocol(agentId);
  if (!proto) return false;
  if (proto === "anthropic") return endpointUsable(provider.anthropic);
  return endpointUsable(provider.openai) || endpointUsable(provider.chat);
}

/**
 * 解除某 agent 对当前绑定目标的绑定(un-apply 该 agent 的 kaya 配置 + 清
 * 绑定;provider 与其它 agent 不受影响)。返回清绑定后的库列表。
 *
 * 2026-10-15 UI 收敛(§20.5):生产 UI 已无调用方(详情页解绑 UI 已删),
 * 保留作 wire 契约锁,测试见 `__tests__/agents.test.ts`(或对应 wrapper
 * 测试)。
 */
export async function agentsModelUnbind(agentId: string): Promise<ModelProvider[]> {
  const providers = await invoke<ModelProvider[]>("agents_model_unbind", { agentId });
  refreshRunningAgentStatuses();
  return providers;
}

/** pane 标签同步条目(pane_labels_sync wire;struct 字段 snake_case)。
 *  两个字段都是可选的携带即权威语义:帧内缺省 = 无值 / 清除。 */
export interface PaneLabelEntry {
  tab_id: string;
  project?: string;
  /** 本机展示序号(2026-11-16):与 `runningAgents` 的 `#N` 同源投影,
   *  供对端侧栏显示同一实例号。只是展示元数据,不参与寻址或授权。 */
  instance_number?: number;
}

/** pane 标签 + 本机实例序号全量同步(2026-09-24,分层上下文 v2,spec §3.3):
 *  注册表 project / instance_number 字段的唯一写入通道;全量覆盖语义。 */
export async function paneLabelsSync(labels: PaneLabelEntry[]): Promise<void> {
  return invoke<void>("pane_labels_sync", { args: { labels } });
}

// —— Agent 优化配置(Agent Tune,2026-10-14)——
// 逻辑在 kaya-core `agents::tune`,壳层 `agent_tune_tauri.rs`;本组 wrapper
// 只透传。顶层参数 camelCase(tauri-macros 默认映射,与 agents_model_bind
// 同惯例);响应字段 snake_case。不支持的 agent 命令 reject(Err),UI 据此
// 静默降级(整段不渲染)。

/** tune 条目状态(wire snake_case 枚举值)。 */
export type TuneItemStatus = "applied" | "missing" | "conflict" | "unsupported";

/**
 * 单个 tune 条目。key 是稳定标识，例如 "statusline" / "autocompact" /
 * "compaction"；压缩触发阈值不属于内置推荐。
 * detail 是 Rust 侧短码（如 "windows_unsupported" / "user_value"），不含配置值，
 * 前端经 `agents.tune.detail.<code>` 映射 i18n，映射不到回落原文。
 */
export interface TuneItem {
  key: string;
  status: TuneItemStatus;
  detail: string | null;
}

/** agents_tune_* 返回(wire snake_case)。 */
export interface TuneStatus {
  agent_id: string;
  /** "applied" | "partial" | "conflict" | "none"(有任何 conflict →
   * "conflict";全部 applied → "applied";没有条目或全部 missing/unsupported →
   *  "none";否则 "partial")。 */
  overall: string;
  items: TuneItem[];
}

/** 读该 agent 的优化配置状态(只读,不写盘)。 */
export async function agentsTuneGet(agentId: string): Promise<TuneStatus> {
  return invoke<TuneStatus>("agents_tune_get", { agentId });
}

/** 只补缺失的内置项（状态行或自动压缩开关）；返回写入后的状态。 */
export async function agentsTuneApply(agentId: string): Promise<TuneStatus> {
  return invoke<TuneStatus>("agents_tune_apply", { agentId });
}

/** 摘除 kaya 写入的优化条目(用户自有条目保留;fill-missing 配置项不动)。 */
export async function agentsTuneUnapply(agentId: string): Promise<TuneStatus> {
  return invoke<TuneStatus>("agents_tune_unapply", { agentId });
}

// ─── 通用 Agent 配置优化(2026-10-21)────────────────────────────────────
//
// wire 约定(**两条命令两种形态,别混**):
// - `agent_config_optimize_grant` 带**结构体参数**(GrantArgs)→ Tauri
//   的 body 是 `{ args: { proposal_id, keys } }` 双层包裹(与
//   `audit_append_event` / `pane_labels_sync` 同款);结构体字段名按
//   serde 原样(snake_case),Rust 侧**没有** rename_all。
// - `agent_config_apply_proposal` / `agent_config_optimize_rollback` 是
//   标量参数 + Rust 侧显式 `#[tauri::command(rename_all = "snake_case")]`
//   → body 是扁平的 `{ proposal_id }` / `{ proposal_id, backup_hash }`。
// 响应体字段一律 snake_case(serde 默认)。

/** 建议条目(wire snake_case;值已双层脱敏)。
 *  与 `llmTypes.ts::ConfigOptimizeItemWire` 同一形状 —— **单一来源在
 *  llmTypes**(事件 wire 的定义处),这里转出给命令包装用。 */
export type { ConfigOptimizeItemWire } from "./llmTypes";

/** 单项读回结果(wire snake_case)。 */
export interface ConfigOptimizeOutcomeWire {
  key_path: string;
  expected: unknown;
  actual: unknown;
  verdict: string;
}

/** 验证报告(wire snake_case)。 */
export interface ConfigOptimizeReportWire {
  proposal_id: string;
  agent_id: string;
  path: string;
  outcomes: ConfigOptimizeOutcomeWire[];
  verified: boolean;
  rolled_back: boolean;
  backup_path: string | null;
  backup_hash: string | null;
  awaiting_confirmation: string[];
  /** 待生效确认的截止时刻(epoch 毫秒;无待确认键时 null / 缺失)。
   *  2026-10-22 台账 #122:壳层回带,前端不再自带一份 5 分钟硬编码;
   *  缺失(旧壳层)时回退本地常量。 */
  confirm_deadline?: number | null;
  /** 撤销是否可用(落盘回执在 + 写前备份形态可用)。 */
  undo_available: boolean;
}

/**
 * 一次性 patch 级授权:绑定 proposal 哈希 + 勾选子集哈希。
 * 内存态、用后即焚 —— 重启即清,apply 时校验一致才放行。
 */
export async function agentConfigOptimizeGrant(
  proposalId: string,
  keys: string[],
): Promise<void> {
  await invoke("agent_config_optimize_grant", {
    args: { proposal_id: proposalId, keys },
  });
}

/** 应用所选建议:消费一次性授权 → 写盘 → 读回校验 → 失败自动回滚。 */
export async function agentConfigApplyProposal(
  proposalId: string,
): Promise<ConfigOptimizeReportWire> {
  return invoke<ConfigOptimizeReportWire>("agent_config_apply_proposal", {
    proposal_id: proposalId,
  });
}

/** 撤销本次优化(从 .bak 恢复;幂等;.bak 被后续写覆盖时后端拒绝)。 */
export async function agentConfigOptimizeRollback(
  proposalId: string,
  backupHash: string,
): Promise<boolean> {
  return invoke<boolean>("agent_config_optimize_rollback", {
    proposal_id: proposalId,
    backup_hash: backupHash,
  });
}
