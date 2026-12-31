// Task 4: 验收 supervisor 主入口 —— `npm run dev:verify -- --scenario boot --scenario gateway`。
//
// 顺序(设计 §7 修订):
//  1) runProfile + assertRunRootIsolated(先创建后校验);
//  2) fixture(动态端口)→ env KAYA_VERIFY_FIXTURE_PORT;
//  3) installed_commands 只读解析 → manifest.sandbox.install_roots
//     (不在启动阶段生成策略/探针;应用可先 boot);
//  4) 初始网关 config {enabled:true,port:0} 写入 runHome(空路由网关随 boot 启动);
//  5) startDesktopRun(profileA, …)(Vite+控制端+driver 注入+isolated-test 构建+tauri dev);
//  6) 控制端 start boot 场景 → driver 领取执行 → result;再 start gateway 场景;
//     gateway 场景的协议冒烟由 supervisor 在 onResult 后从本 runHome 的 synthetic
//     Agent 配置读占位 token、直接从 Node 发请求(G 裁决:token 不进控制协议/报告/日志);
//  7) C fresh run(Task 5–7;本任务不驱动);
//  8) 报告先行写 ~/.kaya-dev-home/reports/<checkout>/<run>.json(0700/0600,有界保留);
//  9) 统一收尾:main.stop() → fixture.close() → 按 --keep 决定 runRoot → 复核监听释放。
import { createHash, randomBytes } from "node:crypto";
import { existsSync, mkdirSync, readdirSync, readFileSync, realpathSync, rmSync, statSync, writeFileSync } from "node:fs";
import { portReleased } from "./dev-verify-shutdown.mjs";
import { homedir } from "node:os";
import { basename, dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { runProfile, assertRunRootIsolated, writeRuntimeManifest, readRuntimeManifest } from "./dev-profiles.mjs";
import { startFixture } from "./dev-verify-fixture.mjs";
import { resolveInstallRoots } from "./dev-verify-sandbox.mjs";
import { startDesktopRun } from "./dev-verify-desktop.mjs";
import { runWebdriverSmoke } from "./dev-verify-smoke.mjs";
import { startVerifyMcpClient, VERIFY_AUTOMATION_SERVER, VERIFY_EVIDENCE_SERVER } from "./dev-verify-mcp-client.mjs";
import { writeConnectionFile } from "./dev-verify-connection.mjs";
import { mirrorAppLog } from "./dev-verify-evidence-mirror.mjs";
import { readEvidence } from "./dev-verify-evidence.mjs";
import { createPage } from "../tests/live/webdriver-page.mjs";
import { PROBE_ERROR_CODES } from "../tests/live/scenarios/codex.mjs";
import { PROBE_STAGES } from "../tests/live/scenarios/probe-stages.mjs";
import { SCENARIOS } from "../tests/live/scenarios/registry.mjs";
import { createG2RunContext } from "../tests/live/scenarios/g2-pane-guard.mjs";
import { nativeSetupProfileSafe, nativeObserverArtifactValid } from "./g2-native-setup-scope.mjs";
import { injectedGapProfileSafe, injectedConflictProfileSafe } from "./g2-injected-gap-scope.mjs";
import { requestedKimiFullscreen, requestedKimiWaitChallenge, prepareKimiFullscreenProfile } from "./g2-kimi-tui-profile.mjs";
import { allowlistViolations, claudeDefaultWrites, codexDefaultWrites, diffTrees, fieldVerdict, hashTree, hashTreeDegraded, CONFIG_ALLOWLISTS } from "../tests/live/scenarios/evidence.mjs";

const projectRoot = resolve(dirname(fileURLToPath(import.meta.url)), "..");

export const SCENARIO_TIMEOUTS = {
  boot: 180_000, gateway: 420_000, "webdriver-smoke": 180_000,
  "g2-setup": 2_400_000,
  "g2-native-setup": 2_400_000,
  "g2-native-wait-probe": 3_600_000,
  "g2-injected-gap-probe": 2_400_000,
  "g2-injected-conflict-probe": 2_400_000,
  "g2-fixture-probe": 600_000,
  "g2-sample": 5_400_000,
  "g2-draft-diagnostic": 600_000,
  "g2-input-edit": 10_800_000,
  "g2-cold-start": 10_800_000,
  "g2-slow-start": 1_200_000,
  "g2-wait-probe": 900_000,
  "g2-failure-retry": 10_800_000,
  "g2-interrupt-probe": 600_000,
  "kimi-instances": 600_000,
  "kimi-model": 600_000, "kimi-model-return": 600_000,
  "kimi-thinking": 600_000, "kimi-thinking-return": 600_000,
  "kimi-permission": 600_000, "kimi-permission-return": 600_000,
  "fresh-default-kimi": 600_000,
  // Task 6H:codex 的 model 双向 + setup 相 + 真实 C。
  "codex-instances": 600_000,
  "codex-model": 600_000, "codex-model-return": 600_000,
  // Task 6I:codex 的 thinking / permission 双向。
  "codex-thinking": 600_000, "codex-thinking-return": 600_000,
  "codex-permission": 600_000, "codex-permission-return": 600_000,
  "fresh-default-codex": 600_000,
  // Task 6J:claude 的 model 双向 + setup 相 + 真实 C。
  "claude-instances": 600_000,
  "claude-model": 600_000, "claude-model-return": 600_000,
  // Task 6K:claude 的 thinking / permission 双向。
  "claude-thinking": 600_000, "claude-thinking-return": 600_000,
  "claude-permission": 600_000, "claude-permission-return": 600_000,
  "fresh-default-claude": 600_000,
  // Task 6L:opencode 的 model 双向 + setup 相 + 真实 C。
  "opencode-instances": 600_000,
  "opencode-model": 600_000, "opencode-model-return": 600_000,
  // Task 6M:opencode 的 thinking / Permission 双向。
  "opencode-thinking": 600_000, "opencode-thinking-return": 600_000,
  "opencode-permission": 600_000, "opencode-permission-return": 600_000,
  "fresh-default-opencode": 600_000,
};
const BASE_SCENARIOS = ["boot", "gateway"]; // Task 4 落地的页面闭集
// Task 5/6:Kimi 三个字段各自的**前向 + 返回**(Task 6G 补齐 thinking /
// permission 的返回场景)。
const KIMI_SCENARIOS = [
  "kimi-model", "kimi-model-return",
  "kimi-thinking", "kimi-thinking-return",
  "kimi-permission", "kimi-permission-return",
];
const KIMI_SETUP_SCENARIOS = ["boot", "gateway", "kimi-instances"]; // kimi 字段场景的前置(不判 diff)
// Task 6H:Codex 的 model 字段双向(前向 + 返回)与它自己的 setup 相。
// Task 6I:追加 thinking / permission 的双向(前向 + 返回)。
const CODEX_SCENARIOS = [
  "codex-model", "codex-model-return",
  "codex-thinking", "codex-thinking-return",
  "codex-permission", "codex-permission-return",
];
const CODEX_SETUP_SCENARIOS = ["boot", "gateway", "codex-instances"]; // codex 字段场景的前置(不判 diff)
// Task 6J:Claude 的 model 字段双向(前向 + 返回)与它自己的 setup 相。
// Task 6K:追加 thinking / permission 的双向(前向 + 返回)。
const CLAUDE_SCENARIOS = [
  "claude-model", "claude-model-return",
  "claude-thinking", "claude-thinking-return",
  "claude-permission", "claude-permission-return",
];
const CLAUDE_SETUP_SCENARIOS = ["boot", "gateway", "claude-instances"]; // claude 字段场景的前置(不判 diff)
// Task 6L:OpenCode 的 model 字段双向(前向 + 返回)与它自己的 setup 相。
// Task 6M:追加 thinking / Permission 的双向(前向 + 返回)。
const OPENCODE_SCENARIOS = [
  "opencode-model", "opencode-model-return",
  "opencode-thinking", "opencode-thinking-return",
  "opencode-permission", "opencode-permission-return",
];
const OPENCODE_SETUP_SCENARIOS = ["boot", "gateway", "opencode-instances"]; // opencode 字段场景的前置(不判 diff)
export const ALL_SCENARIOS = [
  "webdriver-smoke", "g2-setup", "g2-native-setup", "g2-native-wait-probe", "g2-injected-gap-probe", "g2-injected-conflict-probe", "g2-fixture-probe", "g2-sample", "g2-draft-diagnostic", "g2-input-edit", "g2-cold-start", "g2-slow-start", "g2-wait-probe", "g2-failure-retry", "g2-interrupt-probe", ...BASE_SCENARIOS,
  "kimi-instances", ...KIMI_SCENARIOS,
  "codex-instances", ...CODEX_SCENARIOS,
  "claude-instances", ...CLAUDE_SCENARIOS,
  "opencode-instances", ...OPENCODE_SCENARIOS,
  "launch-requests",
];
// Task 6O:`--all-agents` 全矩阵聚合的**严格闭集** —— 从**本文件已跟踪**
// 的 KIMI/CODEX/CLAUDE/OPENCODE_SCENARIOS 派生 24 个字段方向(四家 ×
// model/thinking/permission × 前向/返回;顺序 = kimi → codex → claude →
// opencode,每家 model → thinking → permission,前向在返回前)。
// 刻意不 import 未跟踪的 tests/live/agent-fields.mjs —— 被跟踪
// 代码依赖未跟踪文件会让干净 checkout / CI ERR_MODULE_NOT_FOUND
// (fix round 1)。聚合**不允许**悄悄降级成默认 boot/gateway 子集。
export const ALL_AGENTS_FIELD_SCENARIOS = [
  ...KIMI_SCENARIOS, ...CODEX_SCENARIOS, ...CLAUDE_SCENARIOS, ...OPENCODE_SCENARIOS,
];
// 聚合硬校验(fix round 1):方向被静删 / 夹带 / 重复时 fail-closed
// (固定码),绝不静默跑出一个缺项矩阵。
export function validateAllAgentsClosedSet(directions) {
  if (!Array.isArray(directions) || directions.length !== 24 ||
      new Set(directions).size !== 24 ||
      !directions.every((id) => typeof id === "string" && ALL_SCENARIOS.includes(id))) {
    throw new Error("verify_all_agents_closed_set_drift");
  }
  return directions;
}
// 报告骨架的 agents 段枚举四家(字段证据按 agent 归段,互不覆盖)。
export const REPORT_AGENT_IDS = ["kimi-code", "codex", "claude-code", "opencode"];

// —— 共享 fixture 的模型数量:显式验收契约(不是某一家改出来的副作用)——
//
// A 侧(instances + 24 个字段方向)统一 **20 个模型**:用户要求 Claude Code /
// OpenCode / Codex 也在同一「20 模型、目标在首屏外 / more」条件下确认。
// 数量由 supervisor **单点注入** `ctx.fixtureModelCount`,页面只校验形状 ——
// 任何一家场景都不能靠自己的默认值把 20 悄悄缩回 2 条。「首屏外」由
// `runtime-field.mjs` 的目录顺序契约保证:filler id 为 `live-a-filler-NN`
// 使目标 `live-b` 在 alias / model_id 排序下最后,保存后还用只读网关目录
// 逐序断言(20 / 2)。该顺序已在最终全矩阵 run `85166863007a`(2026-11-17)
// 取得证据:`live-a` < 18×`live-a-filler-NN` < `live-b`(目标最后),Claude
// 为 `Default` + 20 模型 = 21 编号行,「目标 / 当前行在首屏外」由该 run 的
// `claude-model-return`(apply 17.7s、`open_sequence_count=3`)直接证明。
// 更早的 run 6e4af 目标在第二位,不构成首屏外证据。
//
// fresh-default(C)**不继承**首屏外压力:它只回答「默认基线有没有变」,
// 库形态与 A 无关;把它钉在最小基线(= 只建 live-a / live-b)让 C 的
// 原生探测(重开 picker 读当前行)不被 20 行挤出屏幕。
export const ACCEPTANCE_FIXTURE_MODEL_COUNT = 20;
export const BASELINE_FIXTURE_MODEL_COUNT = 2;

export function scenarioFixtureModelCount(scenarioId) {
  return typeof scenarioId === "string" && scenarioId.startsWith("fresh-default-")
    ? BASELINE_FIXTURE_MODEL_COUNT
    : ACCEPTANCE_FIXTURE_MODEL_COUNT;
}
// 判定口径:字段操作只允许碰 agent 自己的配置根(.kimi-code/ / .codex/,
// 过该 agent 的运行态白名单);其余任何路径变化都是越界写 —— **除非**能
// 证明那是被别的生产者写下的操作者侧噪声(独立审查 I7:不能靠假定放宽
// 边界)。
//
// 1) `.kaya/` = 应用自己的运行态(审计/日志/协调库/控制面 sidecar)——
//    操作者侧。但**模型库**(全局默认)必须进 verdict:字段操作若把全局
//    默认写进模型库,那是越界写,不能被 `.kaya/` 整体豁免吞掉。
// 2) `.codex/tmp/arg0-macos/codex-arg0*/` = **codex CLI 的 arg0 shim**
//    (生产者已证明:`codex --version` 在 CODEX_HOME 下建
//    tmp/arg0-macos/codex-arg0XXXX/{.lock,applypatch,apply_patch};
//    应用探测其它 CLI 版本时触发)—— 只豁免这个精确形态。
const OPERATOR_OWNED_PREFIXES = [".kaya/"];
const OPERATOR_OWNED_EXCEPTIONS = [".kaya/model-library.json", ".kaya/model-library.json.bak"];
const CODEX_ARG0_SHIM = ".codex/tmp/arg0-macos/codex-arg0";

// agent 的**配置根之外**、但已由 run 实证为「该 agent CLI 自己产生的
// 运行态」的精确前缀(逐条来自真实 run 的字段窗口差异;不是操作者侧
// 噪声,也不是用户数据):
// - claude-code:`~/Applications/Claude Code URL Handler.app/` —— claude
//     2.1.319 在运行 HOME 内注册 URL handler(run 6a35487d58d7 实证
//   字段窗口出现 `Applications/Claude Code URL Handler.app/Contents/
//   {Info.plist,MacOS/claude}`)。
// - opencode(Task 6L):XDG 数据 / 状态 / 缓存目录 —— opencode(bun)的
//   运行时存储落在配置根之外(`~/.local/share|opencode`、
//   `~/.local/state|opencode`、`~/.cache|opencode`;与
//   native_harness.py 的 OPENCODE_CONFIG_ALLOWLIST 同源,2026-11-06 隔离
//   环境 OpenCode 1.19.5 真机验收的已证明生产者)。精确到 opencode 目录
//   前缀,不宽免整个 `.local/`。
const AGENT_RUNTIME_OUTSIDE_EXCEPTIONS = {
  "claude-code": ["Applications/Claude Code URL Handler.app/"],
  opencode: [".local/share/opencode/", ".local/state/opencode/", ".cache/opencode/"],
};

// claude 的**运行时配置备份**精确形态(run f6cef4dd2483 实证):claude
// 的 saveConfigWithLock 在写全局配置前先备份到
// `.claude/backups/.claude.json.backup.<epoch毫秒>`(两份实证:第一份
// 与 fixture 种子逐字同形,第二份是运行态配置 —— 生产者是 claude
// 自己)。备份是**时间点副本,不是活动配置**:它不能掩盖活动默认写入
// (真实默认写入落在活动 `.claude.json`,必被 claudeDefaultWrites 检
// 出;活动文件本身的变化仍走白名单 + 默认键扫描双闸)。只有**毫秒
// 时间戳逐字结尾**的精确形态豁免;前缀相似但非精确形态仍违规。
const CLAUDE_CONFIG_BACKUP_RE =
  /^\.claude\/backups\/\.claude\.json\.backup\.[0-9]+$/;

export function isClaudeConfigBackupPath(path) {
  return typeof path === "string" && CLAUDE_CONFIG_BACKUP_RE.test(path);
}

// 该路径是否算「agent 自己产生的运行态」(不计入字段操作的越界写)。
export function isAgentRuntimeOutsidePath(agentId, path) {
  return (AGENT_RUNTIME_OUTSIDE_EXCEPTIONS[agentId] ?? []).some((prefix) => path.startsWith(prefix));
}

// ── Task 6P 跨 Agent 运行态归属 ──
//
// `--all-agents` 全矩阵同 run 下,四家的 A/B 实例**并发存活**:任一字段
// 窗口内,其它 agent 的 CLI 都会写下自己的运行态(controller run
// c470966f96e8 实证:kimi/codex 窗口出现 claude 的 telemetry 缓存、
// codex 的 logs_2.sqlite-shm、opencode 的 .local 锁/日志)。这些路径
// 落在本 agent 配置根之外,但它们是**别的 agent 的已证明运行态**,不是
// 本字段写入 —— 本字段的写入只经生产弹窗落在本 agent 自己的配置根。
//
// 归属规则(刻意收窄,绝不按 `.claude/` / `.codex/` / `.local/` 整目录
// 宽豁免):路径必须命中**另一家 agent 自己的精确运行态白名单**
// (evidence.mjs CONFIG_ALLOWLISTS —— 逐条来自各家单独验收的真实 run)
// 或该 agent 登记过的配置根外运行态例外
// (AGENT_RUNTIME_OUTSIDE_EXCEPTIONS)。活动配置 / 模型库 / 全局默认 /
// 未知路径不在任何一张白名单里 → 照常违规。默认键扫描
// (codexDefaultWrites / claudeDefaultWrites)只扫本 agent 自己的配置根,
// 不受归属豁免影响。
export function foreignAgentRuntimeOwners(path, selfAgentId) {
  if (typeof path !== "string") return [];
  const owners = [];
  for (const [agentId, allowlistKey] of Object.entries(AGENT_ALLOWLIST_KEYS)) {
    if (agentId === selfAgentId) continue;
    const ownRuntime =
      (CONFIG_ALLOWLISTS[allowlistKey] ?? []).some((prefix) => path.startsWith(prefix)) ||
      (AGENT_RUNTIME_OUTSIDE_EXCEPTIONS[agentId] ?? []).some((prefix) => path.startsWith(prefix));
    if (ownRuntime) owners.push(agentId);
  }
  return owners;
}

// 该路径是否算「其它 agent 的已证明运行态」(不计入本字段越界写)。
export function isForeignAgentRuntimePath(selfAgentId, path) {
  return foreignAgentRuntimeOwners(path, selfAgentId).length > 0;
}

// 该路径是否算「操作者侧噪声」(不计入字段操作的越界写)。
export function isOperatorOwnedPath(path) {
  if (OPERATOR_OWNED_EXCEPTIONS.includes(path)) return false;
  if (path.startsWith(CODEX_ARG0_SHIM)) return true;
  return OPERATOR_OWNED_PREFIXES.some((prefix) => path.startsWith(prefix));
}

// agent 的**配置根**:字段操作只允许写它自己的配置根(过该 agent 的
// 运行态白名单);根之外的任何路径变化都是越界写 —— **除非**能证明那是
// 被别的生产者写下的操作者侧噪声(独立审查 I7:不能靠假定放宽边界)。
export const AGENT_CONFIG_ROOTS = {
  "kimi-code": ".kimi-code",
  codex: ".codex",
  "claude-code": ".claude",
  opencode: ".config/opencode",
};

// agent id → **运行态白名单键**(`CONFIG_ALLOWLISTS` 的键)。
//
// agent id 与白名单键**不是同一个字符串**(`kimi-code` vs `kimi`)—— 必须
// 显式映射:拿 agent id 直接查白名单会查不到,而 `allowlistViolations` 对
// 未知键是 fail-closed(全部判违规)→ Kimi 窗口内任何合法运行态变化都会
// 被判违规(独立审查 C1)。
//
// 未知 agent **不在这张表里** → 白名单键为 undefined → 仍然 fail-closed
// (全部变化都算违规),绝不静默放行。
export const AGENT_ALLOWLIST_KEYS = {
  "kimi-code": "kimi",
  codex: "codex",
  "claude-code": "claude",
  opencode: "opencode",
};

// —— 验收 stderr 固定事件解析(只认逐字 `^\[kaya-verify\] event=[a-z_]+$`
//    行;带附加正文的 [kaya-verify] 行进 rejected,不静默丢弃;窗口外历史
//    行由调用方按 offset 切片保证不进入 windowText)。
export function parseVerifyEvents(windowText) {
  const counts = new Map();
  const rejected = [];
  for (const line of String(windowText ?? "").split("\n")) {
    const trimmed = line.endsWith("\r") ? line.slice(0, -1) : line;
    const matched = trimmed.match(/^\[kaya-verify\] event=([a-z_]+)$/);
    if (matched) {
      counts.set(matched[1], (counts.get(matched[1]) ?? 0) + 1);
    } else if (trimmed.includes("[kaya-verify]")) {
      // 零内容描述符(绝不回显整行 —— 附加正文不落报告/日志)。
      const token = trimmed.match(/^\[kaya-verify\] event=([a-z_]+)/)?.[1];
      rejected.push(token ? `${token}+payload` : "no_event_token");
    }
  }
  return { counts, rejected };
}

export async function collectRuntimeOpenEvents({ home, evidenceRoot, reportRoot, runId, scenarioId }) {
  mirrorAppLog({ home, destPath: join(evidenceRoot, runId, "app_log.jsonl") });
  const counts = new Map();
  const rejected = [];
  const fieldOutcomes = [];
  // 取证读的是整份 app_log:别的场景(如前向场景)的 runtime 证据也在里面。
  // 它们**不是**「无归属」,不得进 rejected(否则本场景的 open_sequence
  // 判定永远为假)。Task 6P:改为按 scenario scope 行级过滤(server 侧只
  // 回本场景 runtime 行 + 无 scope 诊断行 + degraded 行)—— 全矩阵同 run
  // 的 app_log 可远超 32 页 × 200 行的取证预算(controller run
  // c470966f96e8 实证 6602 行),不过滤时尾部的场景事件永远扫不到。
  // 客户端按 scope 复核的判定语义不变;「别的场景的条目」由过滤层归属,
  // 不再进入下方计数(foreign 恒 0,rejected 语义只承载无 scope / 坏日志)。
  let foreign = 0;
  let cursor;
  for (let pageIndex = 0; pageIndex < 32; pageIndex++) {
    const page = await readEvidence({
      reportRoot, runRoot: evidenceRoot, runId, operation: "read_backend_log",
      cursor, limit: 200, scenario_id: scenarioId,
    });
    if (page.degraded) rejected.push("malformed_app_log");
    for (const entry of page.entries) {
      const runtimeOpen = entry.tag === "agent_runtime" && entry.event === "runtime_open_sequence";
      const fieldOutcome = entry.tag === "agent_runtime_config" && entry.event === "runtime_apply_field";
      if (!runtimeOpen && !fieldOutcome) continue;
      const scope = entry.verify;
      if (!scope || typeof scope.scenario_id !== "string" || !Number.isInteger(scope.action_seq)) {
        rejected.push(`${runtimeOpen ? "runtime_open_sequence" : "runtime_apply_field"}+unscoped`);
        continue;
      }
      if (scope.scenario_id !== scenarioId) {
        foreign += 1;
        continue;
      }
      if (runtimeOpen) counts.set(entry.event, (counts.get(entry.event) ?? 0) + 1);
      if (fieldOutcome) {
        fieldOutcomes.push({
          field: entry.field, target: entry.target, result: entry.result,
          ...(entry.error ? { error: entry.error } : {}), pane_id: entry.pane_id,
        });
      }
    }
    if (page.next_cursor === null) return { counts, rejected, fieldOutcomes, foreign };
    cursor = page.next_cursor;
  }
  rejected.push("pagination_budget_exceeded");
  return { counts, rejected, fieldOutcomes, foreign };
}

function parseArgs(argv) {
  const scenarios = [];
  let keep = false;
  let serve = false;
  let allAgents = false;
  for (let i = 0; i < argv.length; i++) {
    const a = argv[i];
    if (a === "--scenario") { scenarios.push(argv[++i]); }
    else if (a === "--all-agents") { allAgents = true; }
    else if (a === "--keep") { keep = true; }
    else if (a === "--serve") { serve = true; keep = true; } // serve 必须保留 runRoot
    else if (a === "--help" || a === "-h") { return { help: true, scenarios, keep, serve, allAgents }; }
    else { throw new Error(`unknown_arg: ${a}`); }
  }
  return { help: false, scenarios, keep, serve, allAgents };
}

/**
 * Task 6O:请求场景解析(`--all-agents` / `--scenario` / 默认)。
 *
 * `--all-agents` 是独立入口:与 `--scenario` 混用是**固定用法错误**
 * (verify_usage_error),不得静默忽略一边;聚合返回 24 个字段方向的
 * 严格闭集,绝不悄悄降级成默认 boot/gateway 子集。无参默认保持
 * boot + gateway(既有行为不变)。
 */
export function resolveRequestedScenarios({ allAgents, scenarios, quietCalibration = false }) {
  if (allAgents && scenarios.length > 0) {
    throw new Error("verify_usage_error: all_agents_mutually_exclusive_with_scenario");
  }
  if (scenarios.includes("g2-native-setup") && scenarios.length !== 1) throw new Error("verify_usage_error: native_setup_standalone");
  if (scenarios.includes("g2-native-wait-probe") && scenarios.length !== 1) throw new Error("verify_usage_error: native_wait_standalone");
  if (scenarios.includes("g2-injected-gap-probe") && scenarios.length !== 1) throw new Error("verify_usage_error: injected_gap_standalone");
  if (scenarios.includes("g2-injected-conflict-probe") && scenarios.length !== 1) throw new Error("verify_usage_error: injected_conflict_standalone");
  if (quietCalibration && (!scenarios.includes("g2-sample") || new Set(scenarios).size !== scenarios.length ||
      scenarios.some((scenario) => !["boot", "gateway", "g2-setup", "g2-sample"].includes(scenario)))) {
    throw new Error("verify_usage_error: quiet_calibration_standalone");
  }
  if (allAgents) return validateAllAgentsClosedSet([...ALL_AGENTS_FIELD_SCENARIOS]);
  return scenarios.length > 0 ? [...scenarios] : [...BASE_SCENARIOS];
}

/**
 * 字段场景声明了前置:boot(登录)/gateway(provider+绑定)/
 * <agent>-instances(A/B 稳定)。前置相不判 diff —— 字段基线只在 A/B
 * 稳定后取(native_harness 同口径);显式请求过的前置不重复跑。
 * 前置里的 **provider / 绑定写入**(模型库、agent 配置)必须落在前置相里:
 * 字段窗口内出现模型库或 agent 配置变化 = 越界写(violation)。
 * boot / gateway 是多家共享的前置 —— 去重后只跑一次。
 */
export function resolveSetupScenarios(requested) {
  const kimiRequested = requested.filter((s) => KIMI_SCENARIOS.includes(s));
  const codexRequested = requested.filter((s) => CODEX_SCENARIOS.includes(s));
  const claudeRequested = requested.filter((s) => CLAUDE_SCENARIOS.includes(s));
  const opencodeRequested = requested.filter((s) => OPENCODE_SCENARIOS.includes(s));
  const setupCandidates = [
    ...(requested.some((id) => id === "g2-fixture-probe" || id === "g2-sample" || id === "g2-draft-diagnostic" || id === "g2-input-edit" || id === "g2-cold-start" || id === "g2-slow-start" || id === "g2-wait-probe" || id === "g2-failure-retry" || id === "g2-interrupt-probe" || id === "g2-injected-gap-probe" || id === "g2-injected-conflict-probe") ? ["boot", "gateway", "g2-setup"] : []),
    ...(requested.some((id)=>id === "g2-setup" || id === "g2-native-setup" || id === "g2-native-wait-probe") ? ["boot", "gateway"] : []),
    ...(requested.includes("launch-requests") ? ["boot", "gateway", "codex-instances", "opencode-instances"] : []),
    ...(kimiRequested.length > 0 ? KIMI_SETUP_SCENARIOS : []),
    ...(codexRequested.length > 0 ? CODEX_SETUP_SCENARIOS : []),
    ...(claudeRequested.length > 0 ? CLAUDE_SETUP_SCENARIOS : []),
    ...(opencodeRequested.length > 0 ? OPENCODE_SETUP_SCENARIOS : []),
  ];
  return [...new Set(setupCandidates.filter((s) => !requested.includes(s)))];
}

// —— 初始网关 config:{enabled:true,port:0} —— 空路由网关随真实 boot 启动,
//    PTY 沙箱白名单需要网关实际端口(Task 3 端口时序)。flag "wx" 不覆盖。
function ensureRunGatewayConfig(profile) {
  const dir = join(profile.home, ".kaya", "gateway");
  mkdirSync(dir, { recursive: true, mode: 0o700 });
  const path = join(dir, "config.json");
  try {
    writeFileSync(path, `${JSON.stringify({ enabled: true, port: 0 }, null, 2)}\n`, { flag: "wx", mode: 0o600 });
  } catch (error) {
    if (error.code !== "EEXIST") throw error;
  }
}

// —— kimi 工作区信任预置:kimi 对未信任 cwd 弹「Trust this folder?」,
//    信任记录 = $KIMI_CODE_HOME/workspace-trust/wd_<basename>_<sha256
//    (realpath(root))[:12]>,内容 {"root","trustedAt"}(实测 kimi 2.5.2)。
//    隔离 HOME 没有真实数据可保护;预置等价 native_harness 的 Enter 应答,
//    但确定性 —— 场景里没有观测通道知道弹窗何时出现。
export function ensureRunWorkspaceTrust(profile, { includeWork = false } = {}) {
  const home = realpathSync(profile.home);
  for (const root of [home, join(home, ".kaya"), ...(includeWork ? [join(home, "work")] : [])]) {
    mkdirSync(root, { recursive: true, mode: 0o700 });
    const canonical = realpathSync(root);
    const name = `wd_${basename(canonical)}_${createHash("sha256").update(canonical).digest("hex").slice(0, 12)}`;
    const dir = join(home, ".kimi-code", "workspace-trust");
    mkdirSync(dir, { recursive: true, mode: 0o700 });
    writeFileSync(join(dir, name), JSON.stringify({ root: canonical, trustedAt: Date.now() }), { mode: 0o600 });
  }
}

// —— claude 首跑预置(Task 6J,2026-11-12 真机侦察实证):
//    claude 2.1.319 在隔离 HOME 的首跑有三道闸,缺一道都到不了 composer:
//    1) **全局配置在 `$CLAUDE_CONFIG_DIR/.claude.json`**(不是 ~/.claude.json
//       —— 设置 CLAUDE_CONFIG_DIR 后根文件不被读,侦察实测写入的是
//       `.claude/.claude.json`);缺 `hasCompletedOnboarding` → 主题选择 +
//       Security notes 向导。
//    2) 缺 `theme` → 同上向导(侦察实测 `theme: "Dark"` 直达 composer)。
//    3) **cwd == HOME 时信任弹窗每次必现**(二进制原文:home 目录的信任
//       从不被记录)—— agent tab 必须落在非 HOME 的工作目录,且该目录
//       的 `projects[<realpath>].hasTrustDialogAccepted: true` 预置在
//       同一份全局配置里(侦察实测未解析的 /var→/private/var 路径不命中,
//       必须 realpath)。
//    与 kimi 的 workspace-trust 预置同款:隔离 HOME 没有真实数据可保护,
//    预置等价 native_harness 的交互应答,但确定性。全部写在 setup 相
//    (字段快照之前),不构成字段窗口内的配置写入。
export function ensureRunClaudeOnboarding(profile) {
  const home = realpathSync(profile.home);
  const work = join(home, "work");
  mkdirSync(work, { recursive: true, mode: 0o700 });
  const dir = join(home, ".claude");
  mkdirSync(dir, { recursive: true, mode: 0o700 });
  const path = join(dir, ".claude.json");
  // 已存在(例如 C run 的 HOME 复用)不覆盖 —— 只补缺失的初始文件。
  if (existsSync(path)) return join(profile.home, "work");
  writeFileSync(path, `${JSON.stringify({
    hasCompletedOnboarding: true,
    theme: "Dark",
    projects: { [realpathSync(work)]: { hasTrustDialogAccepted: true } },
  }, null, 2)}\n`, { mode: 0o600 });
  return join(profile.home, "work");
}

// —— 占位 token 读取:本 runHome 的 synthetic Agent 配置(kimi-code 网关形态
//    写 providers."kaya-switch".api_key = kayagw_<agent>_<rand>)。token 只存在于
//    supervisor 进程内存,不进报告/日志/控制协议。解析失败 → null(该证据记
//    not_proven,不伪造)。
export function readPlaceholderToken(runHome) {
  const configPath = join(runHome, ".kimi-code", "config.toml");
  if (!existsSync(configPath)) return null;
  let text;
  try { text = readFileSync(configPath, "utf8"); } catch { return null; }
  // TOML 键两种形态都认:裸键 [providers.kaya-switch] 与引号键
  // [providers."kaya-switch"](toml crate 序列化形态随版本/内容变化)。
  const section = text.match(/\[providers\.(?:"kaya-switch"|kaya-switch)\]([\s\S]*?)(?=\n\[|$)/);
  const key = section?.[1]?.match(/api_key\s*=\s*"([^"]+)"/);
  const token = key?.[1];
  return typeof token === "string" && token.startsWith("kayagw_kimi-code_") ? token : null;
}

// —— 报告先行落盘:~/.kaya-dev-home/reports/<checkout>/<run>.json
//    (0700/0600;每 checkout 有界保留最新 20 份,不碰目录内其他文件)。
export function writeReport({ home, checkoutId, runId, report }) {
  const dir = join(home, ".kaya-dev-home", "reports", checkoutId);
  mkdirSync(dir, { recursive: true, mode: 0o700 });
  const path = join(dir, `${runId}.json`);
  writeFileSync(path, JSON.stringify(report, null, 2) + "\n", { mode: 0o600 });
  const peers = readdirSync(dir)
    .filter((n) => /^[a-z0-9]{12}\.json$/.test(n))
    .map((n) => ({ n, t: statSync(join(dir, n)).mtimeMs }))
    .sort((a, b) => b.t - a.t);
  for (const { n } of peers.slice(20)) {
    try { rmSync(join(dir, n)); } catch { /* 保留失败不影响本次报告 */ }
  }
  return path;
}

// —— 等应用就绪: 页面加载会请求注入的 /@kaya-verify/driver(cargo 的
//    Running 标记在 tauri dev 下不出现,stderr 不可靠);驱动请求 + 短暂
//    落定窗口后场景 DOM 等待接管。构建错误(error[/could not compile)提前失败。
//    exited 检测与真实 settled 竞速(race 的另一半是有界短延迟):应用退出
//    时立即落定,不挂到 timeout(settleMs/sleep 可注入,测试不依赖墙钟)。
async function raceWithAbort(promise, signal) {
  if (!signal) return await promise;
  if (signal.aborted) throw (signal.reason ?? new DOMException("aborted", "AbortError"));
  let onAbort;
  const aborted = new Promise((_, reject) => {
    onAbort = () => reject(signal.reason ?? new DOMException("aborted", "AbortError"));
    signal.addEventListener("abort", onAbort, { once: true });
  });
  try {
    return await Promise.race([promise, aborted]);
  } finally {
    signal.removeEventListener("abort", onAbort);
  }
}

export async function waitAppRunning(desktop, { timeoutMs = 900_000, settleMs = 2_000, sleep = (ms) => new Promise((r) => setTimeout(r, ms)), signal = null } = {}) {
  const deadline = Date.now() + timeoutMs;
  for (;;) {
    if (signal?.aborted) throw (signal.reason ?? new DOMException("aborted", "AbortError"));
    const text = desktop.stderrWindow();
    if (/^error(\[|:| )/m.test(text) || /could not compile/.test(text)) return "build_failed";
    if (desktop.stats.driverRequests > 0) {
      // 给 driver 轮询循环与 React 首渲染留落定窗口。
      await raceWithAbort(sleep(settleMs), signal);
      return "running";
    }
    const outcome = await raceWithAbort(Promise.race([
      sleep(500).then(() => null),
      Promise.resolve(desktop.run.settled).then(() => "exited", () => "exited"),
    ]), signal);
    if (outcome === "exited") return "exited";
    if (Date.now() > deadline) return "timeout";
  }
}

/**
 * 字段操作的**配置边界**判定(Node-only)。
 *
 * - agent 配置根之内:只允许该 agent 的**运行态**白名单路径(逐字白名单见
 *   evidence.mjs);`config.toml` / `kaya.config.toml` / 模型目录 / 其它 tmp
 *   内容都不在白名单里 —— 一旦出现在差异里就是「未声明变化」;
 * - agent 配置根之外:除操作者侧噪声(`.kaya/` 的应用自身状态、已证明的
 *   codex arg0 shim)外,任何路径变化都是越界写;
 * - codex 另加一道:**全局默认模型 / 权限写入**(把会话级选择落成全局默认
 *   的键)—— 见 evidence.mjs::codexDefaultWrites。
 */
export async function agentConfigViolations(agentId, diff, { home, trees = [] } = {}) {
  const root = AGENT_CONFIG_ROOTS[agentId] ?? null;
  const inRootAll = root
    ? diff.filter((d) => d.path === root || d.path.startsWith(`${root}/`))
    : [];
  // claude 的运行时配置备份(精确毫秒时间戳形态)是 claude 自己产生的
  // 运行态时间点副本 —— 豁免它(见 isClaudeConfigBackupPath);非精确
  // 形态与活动配置照常进白名单/默认键判定。
  const inRoot = inRootAll.filter(
    (d) => !(agentId === "claude-code" && isClaudeConfigBackupPath(d.path)),
  );
  const operatorOwned = diff.filter((d) => isOperatorOwnedPath(d.path));
  // 其它并发存活 agent 的已证明运行态(逐家精确白名单归属,Task 6P)——
  // 全矩阵下同 run 的并发实例噪声,不是本字段写入。单独成桶:其中
  // claude 的双角色活动配置(见下)还要过默认键内容检查。
  const foreignRuntime = diff.filter((d) =>
    !(root && (d.path === root || d.path.startsWith(`${root}/`))) &&
    !isOperatorOwnedPath(d.path) &&
    !isAgentRuntimeOutsidePath(agentId, d.path) &&
    isForeignAgentRuntimePath(agentId, d.path));
  const outside = diff.filter((d) =>
    !(root && (d.path === root || d.path.startsWith(`${root}/`))) &&
    !isOperatorOwnedPath(d.path) &&
    // agent CLI 自己产生的运行态(逐条实证,见 AGENT_RUNTIME_OUTSIDE_EXCEPTIONS)。
    !isAgentRuntimeOutsidePath(agentId, d.path) &&
    !isForeignAgentRuntimePath(agentId, d.path));
  const violations = [
    // 白名单键走**显式映射**(agent id ≠ 白名单键);未知 agent → undefined
    // → `allowlistViolations` fail-closed(全部变化都算违规)。
    ...allowlistViolations(AGENT_ALLOWLIST_KEYS[agentId], inRoot),
    ...outside.map((d) => `outside:${d.path}`),
  ];
  if (agentId === "codex" && typeof home === "string") {
    const hits = await codexDefaultWrites(home, inRoot.map((d) => d.path));
    violations.push(...hits.map((path) => `default_write:${path}`));
  }
  // claude 同款:白名单里的 `.claude/.claude.json` 一旦出现「全局默认
  // 模型 / 权限」键(把会话级选择落成默认的信号)同样是越界写。
  if (agentId === "claude-code" && typeof home === "string") {
    const hits = await claudeDefaultWrites(home, inRoot.map((d) => d.path));
    violations.push(...hits.map((path) => `default_write:${path}`));
  }
  // fix round 1(reviewer Minor-1):claude 的 `.claude/.claude.json` 是
  // **双角色**文件 —— 它在 claude 运行态白名单(已证明的运行态计数
  // 生产者)里,同时又在 claudeDefaultWrites 的精确扫描面
  // (CLAUDE_CONFIG_SCAN_PATHS = 活动配置)里。外国归属豁免它之前必须
  // 过默认键内容检查:无默认键 → 运行态,豁免;有默认键(会话级选择
  // 落成全局默认的信号)→ 仍违规。不得全豁免或全拒绝;claude 自己的
  // 窗口该文件走 inRoot 双闸(白名单 + 默认键扫描),不在本通道,无
  // 重复扫描。其它活动配置 / 未知路径不在任何白名单,口径不变。
  if (typeof home === "string") {
    const foreignHits = await claudeDefaultWrites(home, foreignRuntime.map((d) => d.path));
    violations.push(...foreignHits.map((path) => `default_write:${path}`));
  }
  if (trees.some((tree) => hashTreeDegraded(tree))) violations.push("verify_evidence_degraded");
  return { violations, operatorOwned };
}

export function overallRunResult({ scenarios, scenarioResults, gatewayResult }) {
  const scenariosProven = scenarios.every((id) => scenarioResults[id]?.result === "proven");
  const gatewayProven = !scenarios.includes("gateway") || gatewayResult === "proven";
  return scenariosProven && gatewayProven ? "proven" : "not_proven";
}

// —— 场景判定(页面只采集证据,四值判定由 supervisor 收口):
//    boot 需 booted + login_paid + gateway_running;gateway 需 ready=true
//    (协议冒烟另有独立判定,不入此口径)。
function scenarioVerdict(scenarioId, evidence) {
  const ev = evidence ?? {};
  if (ev.ok === false) return "not_proven";
  if (scenarioId === "boot") {
    return ev.booted === true && ev.login_paid === true && ev.gateway_running === true
      ? "proven" : "not_proven";
  }
  if (scenarioId === "gateway") {
    return ev.ready === true ? "proven" : "not_proven";
  }
  if (scenarioId === "launch-requests") {
    return ev.ok === true ? "proven" : "not_proven";
  }
  if (scenarioId === "g2-setup") return ev.ok === true && ev.instances === 8 ? "proven" : "not_proven";
  if (scenarioId === "g2-native-setup") return ev.ok === true && ev.scope === "native_setup_only" && ev.counts?.instances === 8 ? "proven" : "not_proven";
  if (scenarioId === "g2-fixture-probe") return ev.ok === true && ev.scope === "protocol_probe_only" ? "proven" : "not_proven";
  if (scenarioId === "g2-interrupt-probe") return ev.ok === true && ev.scope === "interrupt_truth_only" ? "proven" : "not_proven";
  if (scenarioId === "kimi-instances" || scenarioId === "codex-instances" || scenarioId === "claude-instances" || scenarioId === "opencode-instances") {
    // setup 相:页面自报 ok 即算完成(diff 不判;只负责 A/B 就绪)。
    return ev.ok === true || ev.instances === 2 ? "proven" : "not_proven";
  }
  return "not_proven";
}

export function recordPreconditionHalt(scenarioId, result, scenarios, index, scenarioResults) {
  const precondition = ["boot", "gateway", "kimi-instances", "codex-instances", "claude-instances", "opencode-instances", "g2-setup"].includes(scenarioId);
  if (!precondition || result?.result === "proven") return false;
  for (const pending of scenarios.slice(index + 1)) {
    scenarioResults[pending] ??= { result: "not_run", error: "precondition_failed" };
  }
  return true;
}

export function recordAbortOrTimeoutHalt(result, scenarios, index, scenarioResults) {
  if (result?.aborted !== true) return false;
  for (const pending of scenarios.slice(index + 1)) {
    scenarioResults[pending] ??= { result: "not_run", error: "scenario_aborted" };
  }
  return true;
}

export function admitG2Scenario(g2RunContext, scenarioId, scenarios, scenarioIndex, scenarioResults) {
  if (g2RunContext?.allows(scenarioId)) return { allowed: true, halted: false };
  scenarioResults[scenarioId] = { result: "not_proven", evidence: { ok: false, failure: "verify_g2_guard_unwired" } };
  const halted = recordPreconditionHalt(scenarioId, scenarioResults[scenarioId], scenarios, scenarioIndex, scenarioResults);
  return { allowed: false, halted };
}

// 场景依赖:返回场景依赖它的**前向**(同一字段、同一会话)。
//
// 前向失败 → 往返**不跑**:记 not_run / precondition_failed。往返在**已经
// 失败**的会话上等 idle,只会等出一个 `wait_for_timeout:kimi-agent-idle`
// —— 那是往返自己的超时,会把**前向的真实错误**盖掉(根因被掩盖)。
// 前向的真实错误原样带进往返的记录(根因不被掩盖)。
//
// 只拦**依赖它的**场景:其它独立字段场景(thinking / permission)照常跑。
//
// **按字段泛化**(Task 6G):每个字段的返回依赖**它自己的**前向,不是
// 「上一个场景」—— 依赖判定按**场景 id**,不按参数位置。
const SCENARIO_DEPENDENCIES = {
  "kimi-model-return": "kimi-model",
  "kimi-thinking-return": "kimi-thinking",
  "kimi-permission-return": "kimi-permission",
  // Task 6H:codex 的返回依赖**它自己的**前向(同一个 model 字段)。
  // Task 6I:thinking / permission 的返回各自依赖**它自己的**前向 ——
  // 按字段泛化,思考的前向失败不牵连权限的前向(独立字段不互相同失败)。
  "codex-model-return": "codex-model",
  "codex-thinking-return": "codex-thinking",
  "codex-permission-return": "codex-permission",
  // Task 6J:claude 的返回依赖**它自己的**前向(同一个 model 字段)。
  // Task 6K:thinking / permission 的返回各自依赖**它自己的**前向 ——
  // 按字段泛化,thinking 的前向失败不牵连 permission 的前向(独立字段
  // 不互相同失败)。
  "claude-model-return": "claude-model",
  "claude-thinking-return": "claude-thinking",
  "claude-permission-return": "claude-permission",
  // Task 6L:opencode 的返回依赖**它自己的**前向(同一个 model 字段)。
  "opencode-model-return": "opencode-model",
  // Task 6M:opencode 的 thinking / Permission 的返回各自依赖**它自己的**
  // 前向 —— 按字段泛化,thinking 的前向失败不牵连 Permission 的前向
  // (独立字段不互相同失败;参数顺序无关,顺序由 orderScenarios 收敛)。
  "opencode-thinking-return": "opencode-thinking",
  "opencode-permission-return": "opencode-permission",
};

/** 该场景依赖的前向场景 id(无依赖 → null)。 */
export function scenarioDependency(scenarioId) {
  return SCENARIO_DEPENDENCIES[scenarioId] ?? null;
}

/**
 * 执行顺序按**依赖**收敛:返回场景永远排在自己的前向之后。
 *
 * 「不按参数顺序碰巧正确」—— 同一组场景无论用户按什么顺序给出,执行
 * 顺序一致(前向先跑、返回后跑);否则「前向失败 → 返回不跑」这条闸在
 * 参数顺序反了时就形同虚设。其余场景保持用户给出的相对顺序。
 */
export function orderScenarios(scenarios) {
  const remaining = [...scenarios];
  const ordered = [];
  const placed = new Set();
  while (remaining.length > 0) {
    const index = remaining.findIndex((id) => {
      const dependency = SCENARIO_DEPENDENCIES[id];
      if (!dependency) return true;
      if (!scenarios.includes(dependency)) return true; // 本轮没有前向 → 不排在它后面
      return placed.has(dependency);
    });
    if (index < 0) {
      // 依赖成环(不该发生):按原顺序收尾,不丢场景。
      ordered.push(...remaining);
      break;
    }
    const [id] = remaining.splice(index, 1);
    ordered.push(id);
    placed.add(id);
  }
  return ordered;
}

export function recordDependencyHalt(scenarioId, scenarios, scenarioResults) {
  const dependency = SCENARIO_DEPENDENCIES[scenarioId];
  if (!dependency) return false;
  // 本轮没跑前向(用户只点了往返)→ 不拦。
  if (!scenarios.includes(dependency)) return false;
  const upstream = scenarioResults[dependency];
  // 前向**还没出结果**(顺序未到)也不放行:返回场景必须等自己的前向
  // 有结论 —— 否则「返回」会在一个没建立前向状态的会话上跑(盲等)。
  if (upstream && upstream.result === "proven") return false;
  scenarioResults[scenarioId] = {
    result: "not_run",
    error: "precondition_failed",
    blocked_by: dependency,
    // 前向的真实错误(字段级错误码优先,否则原生结局的错误码)。
    upstream_error: upstream?.error ?? upstream?.native_outcome?.error ?? null,
    upstream_result: upstream?.result ?? null,
  };
  return true;
}

// —— 网关协议冒烟(supervisor / Node 侧;占位 token 只进请求头,不进报告)。
export async function gatewayProtocolSmoke({ gatewayPort, alias, placeholderToken, observations = () => [] }) {
  const base = `http://127.0.0.1:${gatewayPort}`;
  const auth = { authorization: `Bearer ${placeholderToken}` };
  const attempts = [];
  const record = (protocol, ok, status) => attempts.push({ protocol, ok, status });
  const post = async (protocol, path, body, headers = {}) => {
    try {
      const res = await fetch(`${base}${path}`, {
        method: "POST",
        headers: { "content-type": "application/json", ...auth, ...headers },
        body: JSON.stringify(body),
      });
      record(protocol, res.status === 200, res.status);
      return res;
    } catch {
      record(protocol, false, 0);
      return null;
    }
  };
  // 网关本机自答 /v1/models：已验证 token 保留绑定别名；无 token 也返回
  // 200，但必须是 OpenAI Chat 目录视图。两次请求都不得触达模型发现等上游。
  try {
    const before = observations().length;
    const models = await fetch(`${base}/v1/models`, { headers: auth });
    const body = models.ok ? await models.json() : null;
    const unauthenticated = await fetch(`${base}/v1/models`);
    const unauthenticatedBody = unauthenticated.ok ? await unauthenticated.json() : null;
    const chatCatalog = unauthenticatedBody?.object === "list" &&
      Array.isArray(unauthenticatedBody.data) &&
      unauthenticatedBody.data.every((row) => row?.object === "model" &&
        typeof row.id === "string" && row.id.startsWith("kaya/") &&
        typeof row.created === "number" && typeof row.owned_by === "string");
    record("models", models.status === 200 && Array.isArray(body?.data) &&
      body.data.some((row) => row.id === alias) && unauthenticated.status === 200 &&
      chatCatalog && observations().length === before, models.status);
  } catch { record("models", false, 0); }
  await post("chat_completions", "/v1/chat/completions", { model: alias, messages: [{ role: "user", content: "hi" }] });
  const streamRes = await post("chat_completions_stream", "/v1/chat/completions", { model: alias, messages: [], stream: true });
  if (streamRes?.status === 200) { try { await streamRes.text(); } catch { /* 截断如实由 ok 记录 */ } }
  await post("responses", "/v1/responses", { model: alias, input: "hi" });
  await post("messages", "/v1/messages", { model: alias, max_tokens: 16, messages: [] }, { "x-api-key": placeholderToken, "anthropic-version": "2023-06-01" });
  // 未知别名与非白名单路径仍拒绝(不转发裸名、不放行未知路径)。
  const unknownAlias = await post("unknown_alias", "/v1/chat/completions", { model: "kaya/never-bound", messages: [] });
  const unknownPath = await post("unknown_path", "/v1/embeddings", { model: alias, input: "hi" });
  return {
    attempts,
    unknown_alias_rejected: unknownAlias ? unknownAlias.status !== 200 : null,
    unknown_path_rejected: unknownPath ? unknownPath.status !== 200 : null,
  };
}

// 从 runHome 模型库读某个 agent 绑定的 kaya/<slug> 别名(slug 是模型级
// 非敏感 id)。绑定必须是 **via_gateway**(真接网关)才产出别名。
export function readBoundAliasFor(runHome, agentId) {
  const path = join(runHome, ".kaya", "model-library.json");
  if (!existsSync(path)) return null;
  try {
    const lib = JSON.parse(readFileSync(path, "utf8"));
    const binding = lib?.bindings?.[agentId];
    if (!binding || binding.via_gateway !== true) return null;
    const provider = (lib.providers ?? []).find((p) => p.id === binding.provider_id);
    const model = provider?.models?.find((m) => m.id === binding.model_id);
    const slug = model?.slug ?? binding.provider_id;
    return typeof slug === "string" && slug.length > 0 ? `kaya/${slug}` : null;
  } catch { return null; }
}

// kimi-code 的绑定别名(既有调用方不变)。
export function readBoundAlias(runHome) {
  return readBoundAliasFor(runHome, "kimi-code");
}

// codex 的占位 token:gateway 形态下 codex 的 agent 配置
// (`$CODEX_HOME/kaya.config.toml`)里 `[model_providers."kaya"]` 块的
// `experimental_bearer_token`。token 只存在于 supervisor 进程内存,不进
// 报告/日志/控制协议;解析失败 → null(该证据记 not_proven,不伪造)。
export function readCodexPlaceholderToken(runHome) {
  const configPath = join(runHome, ".codex", "kaya.config.toml");
  if (!existsSync(configPath)) return null;
  let text;
  try { text = readFileSync(configPath, "utf8"); } catch { return null; }
  // TOML 键两种形态都认:裸键 [model_providers.kaya] 与引号键
  // [model_providers."kaya"]。
  const section = text.match(/\[model_providers\.(?:"kaya"|kaya)\]([\s\S]*?)(?=\n\[|$)/);
  const key = section?.[1]?.match(/experimental_bearer_token\s*=\s*"([^"]+)"/);
  const token = key?.[1];
  return typeof token === "string" && token.startsWith("kayagw_codex_") ? token : null;
}

// claude 的占位 token:gateway 形态下 claude 的 agent 配置
// (`$CLAUDE_CONFIG_DIR/settings.json`)里 `env.ANTHROPIC_AUTH_TOKEN` 的
// `kayagw_claude-code_*` 占位 token。token 只存在于 supervisor 进程内存,
// 不进报告/日志/控制协议;解析失败 → null(该证据记 not_proven,不伪造)。
export function readClaudePlaceholderToken(runHome) {
  const configPath = join(runHome, ".claude", "settings.json");
  if (!existsSync(configPath)) return null;
  let text;
  try { text = readFileSync(configPath, "utf8"); } catch { return null; }
  try {
    const token = JSON.parse(text)?.env?.ANTHROPIC_AUTH_TOKEN;
    return typeof token === "string" && token.startsWith("kayagw_claude-code_") ? token : null;
  } catch {
    return null;
  }
}

// opencode 的占位 token:gateway 形态下 opencode 的 agent 配置
// (`~/.config/opencode/opencode.json`)里 `provider.kaya.options.apiKey` 的
// `kayagw_opencode_*` 占位 token。token 只存在于 supervisor 进程内存,不
// 进报告/日志/控制协议;解析失败 → null(该证据记 not_proven,不伪造)。
export function readOpencodePlaceholderToken(runHome) {
  const configPath = join(runHome, ".config", "opencode", "opencode.json");
  if (!existsSync(configPath)) return null;
  let text;
  try { text = readFileSync(configPath, "utf8"); } catch { return null; }
  try {
    const token = JSON.parse(text)?.provider?.kaya?.options?.apiKey;
    return typeof token === "string" && token.startsWith("kayagw_opencode_") ? token : null;
  } catch {
    return null;
  }
}

// —— webdriver-smoke 场景(supervisor 侧驱动;真实 MCP stdio 调用)——
// 连接文件 0600 落在 runRoot(固定场景用;active.json 只在 --serve 发布),
// report 字段即本 run 最终报告绝对路径,run_root 即证据根。
export async function runSmokeScenario({
  desktop,
  profile,
  runId,
  evidenceRoot,
  reportPath,
  revision,
  signal = null,
  timeoutMs = SCENARIO_TIMEOUTS["webdriver-smoke"],
  startMcpClient = startVerifyMcpClient,
  runSmoke = runWebdriverSmoke,
  mirrorLog = mirrorAppLog,
}) {
  if (signal?.aborted) throw (signal.reason ?? new DOMException("aborted", "AbortError"));
  const controller = new AbortController();
  const abortWith = (reason) => {
    if (!controller.signal.aborted) controller.abort(reason);
  };
  const onOuterAbort = () => abortWith(signal?.reason ?? new DOMException("aborted", "AbortError"));
  if (signal) {
    if (signal.aborted) onOuterAbort();
    else signal.addEventListener("abort", onOuterAbort, { once: true });
  }
  let timeoutTimer = null;
  if (Number.isFinite(timeoutMs) && timeoutMs > 0) {
    timeoutTimer = setTimeout(() => abortWith(new DOMException("aborted", "AbortError")), timeoutMs);
    timeoutTimer.unref?.();
  }
  const wd = desktop.webdriver;
  let automation = null;
  let evidence = null;
  try {
    wd.proxy.updateScope({ scenario_id: "webdriver-smoke", revision });
    const connectionPath = join(profile.root, "connection.json");
    writeConnectionFile(connectionPath, {
      format_version: 1,
      run_id: runId,
      checkout_id: profile.checkoutId,
      proxy: { port: wd.proxyPort, token: wd.token },
      report: reportPath,
      run_root: evidenceRoot,
    });
    const automationPromise = Promise.resolve().then(() =>
      startMcpClient({ serverPath: VERIFY_AUTOMATION_SERVER, connectionPath }),
    );
    automationPromise.then((client) => {
      if (controller.signal.aborted) return client?.close?.().catch(() => {});
      return undefined;
    }, () => {});
    automation = await raceWithAbort(automationPromise, controller.signal);

    const evidencePromise = Promise.resolve().then(() =>
      startMcpClient({ serverPath: VERIFY_EVIDENCE_SERVER, connectionPath }),
    );
    evidencePromise.then((client) => {
      if (controller.signal.aborted) return client?.close?.().catch(() => {});
      return undefined;
    }, () => {});
    evidence = await raceWithAbort(evidencePromise, controller.signal);

    const smokePromise = Promise.resolve().then(() => runSmoke({
      runId,
      expectedOrigin: desktop.origin,
      proxy: { origin: wd.proxyOrigin, token: wd.token },
      upstreamPort: wd.port,
      forwarder: wd.forwarder,
      automation: { call: (name, args) => automation.call(name, args) },
      evidence: { call: (name, args) => evidence.call(name, args) },
      mirror: () => mirrorLog({ home: profile.home, destPath: join(evidenceRoot, runId, "app_log.jsonl") }),
    }));
    smokePromise.catch(() => {});
    const outcome = await raceWithAbort(smokePromise, controller.signal);
    return { result: outcome.result, evidence: outcome.checks };
  } finally {
    clearTimeout(timeoutTimer);
    if (signal) signal.removeEventListener("abort", onOuterAbort);
    try { if (evidence) await evidence.close(); } finally {
      try { detachSessionSafely(wd.forwarder); } finally {
        if (automation) await automation.close();
      }
    }
  }
}

// 断开 scope 会话:**不得**因为「还有未 flush 的 scope」把异常抛出去 ——
// 清理路径抛异常会顶掉主场景的结果,让整轮已收集的字段证据丢失
// (独立审查 I6)。失败记成固定短码,由报告的清理段承载。
export function detachSessionSafely(forwarder) {
  try {
    forwarder.detachSession();
    return null;
  } catch {
    return "scope_detach_failed";
  }
}

export function scenarioCallsite(error) {
  return String(error?.stack ?? "").match(/(?:tests\/live|scripts)\/[A-Za-z0-9._/-]+\.mjs:\d+:\d+/)?.[0] ?? null;
}

// 陈旧原因:界面文案 → 固定码。**映射只在 supervisor 做**(页面不读文件、
// 不做分类);文案本身不进报告 —— 报告里只有固定码。
const STALE_REASON_CODES = (() => {
  const map = new Map();
  for (const locale of ["zh-CN", "en"]) {
    try {
      const chat = JSON.parse(readFileSync(
        new URL(`../public/locales/${locale}/chat.json`, import.meta.url), "utf8"));
      for (const [code, text] of Object.entries(chat?.runtimeConfig?.stale ?? {})) {
        if (typeof text === "string") map.set(text.trim(), code);
      }
    } catch { /* locale 读不到就只回粗码 */ }
  }
  return map;
})();

export function staleReasonCode(text) {
  const code = STALE_REASON_CODES.get(String(text ?? "").trim());
  return code ? `config-stale-${code}` : "config-stale";
}

/**
 * 场景失败时的证据(纯函数;可回归)。
 *
 * 页面在抛出前可**附带**提交信息(`applyAttempts` / `applyFirstError`)——
 * 这条路径不能把「尝试次数 / 第一次的固定错误码」丢成 null(独立审查 I1)。
 */
export function scenarioFailureEvidence(error, { operation = null, cause_site = null } = {}) {
  const evidence = {
    ok: false,
    failure: scenarioFailure(error),
    operation,
    cause_site,
  };
  if (Number.isInteger(error?.applyAttempts)) evidence.applyAttempts = error.applyAttempts;
  if (typeof error?.applyFirstError === "string") evidence.applyFirstError = error.applyFirstError;
  // 探测失败的固定错误码(fix round 1):只带闭集内的固定码,自由文本
  // 绝不外泄(supervisor 侧再过一道,不依赖页面自觉)。
  if (typeof error?.probeError === "string" && PROBE_ERROR_CODES.includes(error.probeError)) {
    evidence.baselineProbeError = error.probeError;
  }
  // 探测失败的固定阶段码(fix round 5,闭集):报告据此分辨失败落在哪个
  // 桥边界(instance_get / ipc_invoke / dto_error / …),闭集外不带出。
  if (typeof error?.probeStage === "string" && PROBE_STAGES.includes(error.probeStage)) {
    evidence.baselineProbeStage = error.probeStage;
  }
  return evidence;
}

const WEBDRIVER_FAILURE_CODES = new Set(["verify_trace_rejected", "verify_action_unknown", "verify_webdriver_unavailable"]);

function webdriverFailureCode(error) {
  const message = String(error?.message ?? "");
  const wrapped = message.match(/^WebDriverError: ([a-z_]+) when running /)?.[1];
  const code = wrapped ?? message;
  return WEBDRIVER_FAILURE_CODES.has(code) ? code : null;
}

export function scenarioFailure(error) {
  const text = `${error?.name ?? ""}\n${error?.message ?? ""}`;
  const w3c = [
    "no such element", "stale element reference", "invalid session id",
    "element not interactable", "element click intercepted",
  ].find((code) => text.includes(code));
  if (w3c) return w3c.replaceAll(" ", "_");
  const message = String(error?.message ?? "");
  // WebDriver 包装原始固定码时保留其前缀；不回传 URL 或自由文本。
  const webdriverCode = webdriverFailureCode(error);
  if (webdriverCode) return webdriverCode;
  if (/^option_not_found:[a-z0-9-]+$/.test(message)) return "option_not_found";
  if (/^wait_for_timeout:[a-z0-9-]+$/.test(message)) return message;
  if (message === "wait_for_timeout") return message;
  // 场景自报的固定失败码(页面/workspace/配置弹窗各步骤):逐字回传,
  // 报告据此指出**卡在哪一步**,不回显任何界面文本。
  // 陈旧原因:页面带回界面文案 → 固定码(文案不进报告)。
  const stale = message.match(/^verify_stale_reason:(.*)$/s);
  if (stale) return staleReasonCode(stale[1]);
  if (/^(config|coding-mode|agents-sidebar|workspace|kimi|codex|claude)-[a-z0-9-]+$/.test(message)) return message;
  if (message.startsWith("verify_")) return message.match(/^verify_[a-z_]+/)?.[0] ?? "verify_failed";
  if (/^read_only_[a-z_]+$/.test(message)) return message;
  if (message === "aborted" || error?.name === "AbortError") return "aborted";
  return "scenario_error";
}

export async function publishGatewayPort(profile, port) {
  if (!Number.isInteger(port) || port < 1 || port > 65535) throw new Error("verify_gateway_port_invalid");
  const current = readRuntimeManifest(profile.env.KAYA_VERIFY_MANIFEST);
  writeRuntimeManifest(profile, {
    ...current,
    ports: { ...current.ports, gateway: port },
  });
}

export function scenarioUsesFixtureControl(id) {
  return ["g2-fixture-probe", "g2-sample", "g2-draft-diagnostic", "g2-input-edit", "g2-failure-retry", "g2-interrupt-probe", "g2-wait-probe", "g2-native-wait-probe"].includes(id);
}

export function installRunSignalHandlers({ onAbort, target = process } = {}) {
  let triggered = null;
  const handler = (sig) => {
    if (triggered) return;
    triggered = sig;
    onAbort?.(sig);
  };
  target.on("SIGINT", handler);
  target.on("SIGTERM", handler);
  return () => {
    target.off("SIGINT", handler);
    target.off("SIGTERM", handler);
  };
}

export async function runPageScenario({
  desktop,
  profile,
  scenarioId,
  fixture,
  revision,
  fixtureApiKey,
  g2RunContext = null,
  g2EvidenceDir = null,
  returnTarget = null,
  kimiWaitChallenge = false,
  scenarioTimeoutMs = SCENARIO_TIMEOUTS[scenarioId],
  abortSignal = null,
  cleanupGraceMs = 15_000,
}) {
  // 尚未接入共享 pane 租约的 G2 写入/关闭场景一律零动作，避免跨场景盲写。
  if ((scenarioId.startsWith("g2-") && !g2RunContext) || (g2RunContext && !g2RunContext.allows(scenarioId))) return {result:"not_proven",evidence:{ok:false,failure:"verify_g2_guard_unwired"},cleanupWarnings:[]};
  if (abortSignal?.aborted) {
    return {
      result: "not_proven",
      evidence: scenarioFailureEvidence(abortSignal.reason ?? new DOMException("aborted", "AbortError"), {
        operation: "scenario_start",
        cause_site: null,
      }),
      cleanupWarnings: [],
      aborted: true,
      cleanupConfirmed: true,
    };
  }
  const wd = desktop.webdriver;
  // 清理告警(scope 断开失败等):必须随结果一起带回,不能靠抛异常表达
  // —— 抛出去会把这一轮已经收集的字段结果全部顶掉(独立审查 I6)。
  const cleanupWarnings = [];
  wd.proxy.updateScope({ scenario_id: scenarioId, revision });
  // **不做**逐场景的窗口激活:实测 dev app 的窗口在 AX 里 count=0 →
  // System Events 的置前静默无效(frontmost 仍是别的应用),只会扰动当前
  // 前台应用;不能作为任何判据的依据。
  const page = await createPage({ port: wd.proxyPort, token: wd.token });
  try {
    await wd.forwarder.attachSession({ upstreamPort: wd.port, sessionId: page.browser.sessionId });
    if (abortSignal?.aborted) {
      return {
        result: "not_proven",
        evidence: scenarioFailureEvidence(abortSignal.reason ?? new DOMException("aborted", "AbortError"), {
          operation: page.ui.lastOperation,
          cause_site: null,
        }),
        cleanupWarnings,
        aborted: true,
        cleanupConfirmed: true,
      };
    }
    const scenario = SCENARIOS.get(scenarioId);
    if (!scenario) return { result: "not_proven", evidence: { ok: false, failure: "scenario_not_found" }, cleanupWarnings };
    const controller = new AbortController();
    const abortWith = (reason) => {
      if (!controller.signal.aborted) controller.abort(reason);
    };
    const onOuterAbort = () => abortWith(abortSignal?.reason ?? new DOMException("aborted", "AbortError"));
    if (abortSignal) {
      if (abortSignal.aborted) onOuterAbort();
      else abortSignal.addEventListener("abort", onOuterAbort, { once: true });
    }
    let timeoutTimer = null;
    if (Number.isFinite(scenarioTimeoutMs) && scenarioTimeoutMs > 0) {
      timeoutTimer = setTimeout(() => abortWith(new DOMException("aborted", "AbortError")), scenarioTimeoutMs);
      timeoutTimer.unref?.();
    }
    let onRaceAbort = null;
    const abortPromise = new Promise((_, reject) => {
      onRaceAbort = () => reject(controller.signal.reason ?? new DOMException("aborted", "AbortError"));
      if (controller.signal.aborted) onRaceAbort();
      else controller.signal.addEventListener("abort", onRaceAbort, { once: true });
    });
    let scenarioSettled = false;
    const scenarioPromise = Promise.resolve().then(() => scenario({
      signal: controller.signal,
      revision,
      runId: profile.id,
      ...(["g2-native-setup", "g2-native-wait-probe"].includes(scenarioId) ? {nativeSetupScopeSafe:()=>{
        try{return nativeSetupProfileSafe(profile,readRuntimeManifest(profile.env.KAYA_VERIFY_MANIFEST),homedir()) && nativeObserverArtifactValid(projectRoot);}catch{return false;}
      }} : {}),
      ...(scenarioId === "g2-injected-gap-probe" ? {gapScopeSafe:()=>{
        try{return injectedGapProfileSafe(profile,readRuntimeManifest(profile.env.KAYA_VERIFY_MANIFEST),homedir());}catch{return false;}
      }} : {}),
      ...(scenarioId === "g2-injected-conflict-probe" ? {conflictScopeSafe:()=>{
        try{return injectedConflictProfileSafe(profile,readRuntimeManifest(profile.env.KAYA_VERIFY_MANIFEST),homedir());}catch{return false;}
      }} : {}),
      ...(g2RunContext?.forScenario(scenarioId) ?? {}),
      ...(scenarioId === "g2-wait-probe" && kimiWaitChallenge ? {kimiWaitChallenge:true} : {}),
      ...(scenarioId.startsWith("g2-") ? { g2EvidenceDir } : {}),
      fixtureOrigin: fixture.origin,
      fixtureApiKey,
      ...(scenarioId === "launch-requests" || scenarioId === "g2-slow-start" || scenarioId === "g2-cold-start" ? { fixtureObservations: fixture.observations } : {}),
      ...(scenarioUsesFixtureControl(scenarioId) ? { fixtureControl: fixture } : {}),
      // 共享 fixture 的模型数量:显式注入,四家 A 场景同一条件;
      // fresh-default(C)拿最小基线(见 scenarioFixtureModelCount)。
      fixtureModelCount: scenarioFixtureModelCount(scenarioId),
      runHome: profile.home,
      // 返回场景的恢复目标 = **它自己的前向**在当轮取到的真实基线
      // (null = 本轮没有前向 → 返回场景记 not_proven;不用历史默认)。
      returnTarget,
      setGatewayPort: (port) => publishGatewayPort(profile, port),
    }));
    const scenarioDone = scenarioPromise.finally(() => {
      scenarioSettled = true;
    }).catch(() => {});
    try {
      const evidence = await Promise.race([scenarioPromise, abortPromise]);
      if (controller.signal.aborted) {
        return { result: "not_proven", evidence, cleanupWarnings, aborted: true, cleanupConfirmed: true };
      }
      return { result: scenarioVerdict(scenarioId, evidence), evidence, cleanupWarnings };
    } catch (error) {
      if (controller.signal.aborted) {
        if (!scenarioSettled) {
          let graceTimer = null;
          try {
            const graceMs = Number.isFinite(cleanupGraceMs) && cleanupGraceMs >= 0 ? cleanupGraceMs : 15_000;
            const gracePromise = new Promise((resolveGrace) => {
              graceTimer = setTimeout(resolveGrace, graceMs);
              graceTimer.unref?.();
            });
            await Promise.race([scenarioDone, gracePromise]);
          } finally {
            clearTimeout(graceTimer);
          }
        }
        const evidence = scenarioFailureEvidence(error, {
          operation: page.ui.lastOperation,
          cause_site: scenarioCallsite(error),
        });
        if (!scenarioSettled) {
          g2RunContext?.quarantine?.("cleanup_unconfirmed");
          cleanupWarnings.push("scenario_cleanup_unconfirmed");
          evidence.failure = "cleanup_unconfirmed";
        }
        return {
          result: "not_proven",
          evidence,
          cleanupWarnings,
          aborted: true,
          cleanupConfirmed: scenarioSettled,
        };
      }
      throw error;
    } finally {
      clearTimeout(timeoutTimer);
      if (abortSignal) abortSignal.removeEventListener("abort", onOuterAbort);
      if (onRaceAbort) controller.signal.removeEventListener("abort", onRaceAbort);
    }
  } catch (error) {
    return {
      result: "not_proven",
      evidence: scenarioFailureEvidence(error, {
        operation: page.ui.lastOperation,
        cause_site: scenarioCallsite(error),
      }),
      cleanupWarnings,
    };
  } finally {
    try {
      await page.close();
    } catch (error) {
      cleanupWarnings.push(`page_close_failed:${webdriverFailureCode(error) ?? "unknown"}`);
    } finally {
      const note = detachSessionSafely(wd.forwarder);
      if (note) cleanupWarnings.push(note);
    }
  }
}

export function recordPageScenarioResult(scenarioId, result, scenarioResults, report) {
  scenarioResults[scenarioId] = result;
  const cleanupFailure = recordPageCleanup(scenarioId, result, report);
  if (cleanupFailure) {
    report.cleanup.main_cleanup_error ??= cleanupFailure === "unconfirmed_cleanup"
      ? "scenario_cleanup_unconfirmed" : cleanupFailure;
    throw new Error(cleanupFailure === "unconfirmed_cleanup" ? "verify_scenario_cleanup_unconfirmed" : "verify_page_close_failed");
  }
}

export function recordFreshDefaultResult(scenarioId, freshId, outcome, scenarioResults, report) {
  const cleanupFailure = recordPageCleanup(freshId, outcome, report);
  if (outcome.rootCleanup) {
    (report.cleanup.fresh_defaults ??= {})[freshId] = outcome.rootCleanup;
  }
  if (outcome.resourceExitError || outcome.rootCleanup?.error) {
    report.cleanup.fresh_default_exit_unconfirmed = true;
    report.cleanup.unconfirmed_cleanup = true;
    report.cleanup.error ??= "fresh_default_exit_unconfirmed";
    report.cleanup.warnings = [
      ...(report.cleanup.warnings ?? []), `${freshId}:${outcome.resourceExitError ?? outcome.rootCleanup.error}`,
    ];
  }
  if (cleanupFailure) {
    scenarioResults[scenarioId].fresh_default = {
      error: outcome.error === null ? null : freshDefaultFailureCode(outcome.error),
      ...(outcome.failure_evidence ? { failure_evidence: freshDefaultFailureEvidence(outcome.failure_evidence) } : {}),
    };
    throw new Error(cleanupFailure === "unconfirmed_cleanup" ? "verify_scenario_cleanup_unconfirmed" : "verify_page_close_failed");
  }
}

const FRESH_FAILURE_CODES = new Set([...WEBDRIVER_FAILURE_CODES, "scenario_error", "read_only_failed", "read_only_rejected", "aborted", "cleanup_unconfirmed", "fresh_default_failed", "startup_cleanup_failed", "scenario_not_found"]);
const FRESH_OPERATIONS = new Set(["scenario_start", "invalid_operation", "read:auth_snapshot", "read:gateway_status", "read:model_library", "read:model_overview", "read:agents_list", "read:runtime_native_field", "read:idle_proof", "read:pane_session", "read:running_get", "read:running_list", "read:active_pane", "read:pane_cwd"]);
const FRESH_SITES = new Set(["tests/live/webdriver-page.mjs", ...["fresh-default", "runtime-field", "codex", "kimi", "claude", "opencode", "idle-edge"].map((name) => `tests/live/scenarios/${name}.mjs`)]);

function freshDefaultFailureCode(code) {
  return FRESH_FAILURE_CODES.has(code) ? code : "scenario_error";
}

export function freshDefaultFailureEvidence(evidence) {
  const site = typeof evidence?.cause_site === "string" ? evidence.cause_site.match(/^(.+\.mjs):([0-9]{1,6}):([0-9]{1,6})$/) : null;
  return { ok: false, failure: freshDefaultFailureCode(evidence?.failure),
    operation: FRESH_OPERATIONS.has(evidence?.operation) ? evidence.operation : null,
    cause_site: site && FRESH_SITES.has(site[1]) ? evidence.cause_site : null };
}

function recordPageCleanup(scenarioId, result, report) {
  const warnings = result.cleanupWarnings ?? [];
  if (warnings.length) {
    report.cleanup.warnings = [...(report.cleanup.warnings ?? []), ...warnings.map((note) => `${scenarioId}:${note}`)];
  }
  let unconfirmed = false;
  let pageCloseFailed = false;
  if (warnings.includes("scenario_cleanup_unconfirmed")) {
    report.cleanup.unconfirmed_cleanup = true;
    report.cleanup.error ??= "scenario_cleanup_unconfirmed";
    unconfirmed = true;
  }
  if (warnings.some((note) => note.startsWith("page_close_failed:"))) {
    report.cleanup.page_close_failed = true;
    pageCloseFailed = true;
  }
  if (unconfirmed) return "unconfirmed_cleanup";
  if (pageCloseFailed) return "page_close_failed";
  return null;
}

// —— Kimi 字段场景收口(Node-only;四值判定 + unsupported 闭集判定)——
// 场景 → 原生字段名:返回场景(kimi-*-return)与前向是**同一个字段**
// (model / thinking / permission),证据比对必须按原生字段名,不能按
// 场景 id 派生。
const KIMI_NATIVE_FIELD = {
  "kimi-model": "model",
  "kimi-model-return": "model",
  "kimi-thinking": "thinking",
  "kimi-thinking-return": "thinking",
  "kimi-permission": "permission",
  "kimi-permission-return": "permission",
};

// Task 6H:codex 的 model 字段(前向 + 返回是**同一个**原生字段)。
// Task 6I:追加 thinking / permission(各自的前向 + 返回是**同一个**原生
// 字段;证据比对按原生字段名,不按场景 id 派生)。
const CODEX_NATIVE_FIELD = {
  "codex-model": "model",
  "codex-model-return": "model",
  "codex-thinking": "thinking",
  "codex-thinking-return": "thinking",
  "codex-permission": "permission",
  "codex-permission-return": "permission",
};

// Task 6J + 6K:claude 的原生字段(前向 + 返回是**同一个**原生字段)。
const CLAUDE_NATIVE_FIELD = {
  "claude-model": "model",
  "claude-model-return": "model",
  "claude-thinking": "thinking",
  "claude-thinking-return": "thinking",
  "claude-permission": "permission",
  "claude-permission-return": "permission",
};

// Task 6L:opencode 的原生字段(前向 + 返回是**同一个**原生字段;Task 6M
// 追加 thinking / Permission)。
const OPENCODE_NATIVE_FIELD = {
  "opencode-model": "model",
  "opencode-model-return": "model",
  "opencode-thinking": "thinking",
  "opencode-thinking-return": "thinking",
  "opencode-permission": "permission",
  "opencode-permission-return": "permission",
};

// 报告键:往返与前向分开,往返证据不得覆盖前向证据。
export function kimiReportKey(scenarioId) {
  return scenarioId.replace(/^kimi-/, "");
}

export function codexReportKey(scenarioId) {
  return scenarioId.replace(/^codex-/, "");
}

export function claudeReportKey(scenarioId) {
  return scenarioId.replace(/^claude-/, "");
}

export function opencodeReportKey(scenarioId) {
  return scenarioId.replace(/^opencode-/, "");
}

export function kimiFieldName(scenarioId) {
  return KIMI_NATIVE_FIELD[scenarioId] ?? scenarioId.replace(/^kimi-/, "");
}

export function codexFieldName(scenarioId) {
  return CODEX_NATIVE_FIELD[scenarioId] ?? scenarioId.replace(/^codex-/, "");
}

export function claudeFieldName(scenarioId) {
  return CLAUDE_NATIVE_FIELD[scenarioId] ?? scenarioId.replace(/^claude-/, "");
}

export function opencodeFieldName(scenarioId) {
  return OPENCODE_NATIVE_FIELD[scenarioId] ?? scenarioId.replace(/^opencode-/, "");
}

export function kimiFieldResult(scenarioId, evidence, options) {
  return agentFieldResult(kimiFieldName(scenarioId), evidence, options);
}

export function codexFieldResult(scenarioId, evidence, options) {
  return agentFieldResult(codexFieldName(scenarioId), evidence, options);
}

export function claudeFieldResult(scenarioId, evidence, options) {
  return agentFieldResult(claudeFieldName(scenarioId), evidence, options);
}

export function opencodeFieldResult(scenarioId, evidence, options) {
  return agentFieldResult(opencodeFieldName(scenarioId), evidence, options);
}

// 字段场景的收口(Node-only;四值判定 + unsupported 闭集判定)。
// kimi / codex 共用同一份判定口径 —— 差别只在**原生字段名**、**配置根 /
// 白名单**与**C 实例**这三处(调用方给不同的入参),判定逻辑只有一份,
// 两边不会各写一套口径。
function agentFieldResult(nativeField, evidence, { diffCount, violations, verifyEvents, freshDefault, nativeOutcome = null, operatorChurn = [], fieldOutcomes = [], forwardBaseline = null }) {
  const openSequenceCount = verifyEvents.counts.get("runtime_open_sequence") ?? 0;
  // 时序证据:picker 发送序列真实发生(≥1 次;提交开 + 核验重开,实测
  // 变更字段 = 2 次),且窗口内零非精确形态标记行。exact 计数不钉死
  // Rust 内部重试结构 —— 最终 applied 证据是新鲜原生状态,不是计数。
  const openSequenceOk = openSequenceCount >= 1 && verifyEvents.rejected.length === 0;
  // 提交尝试的闸(独立审查 I1):验收场景**只提交一次**,error 相位直接
  // 返回真实失败证据 —— 场景可见码分不出「写闸**零字节**拒写」与
  // 「**已写**但核验失败」,所以:
  // - 页面观察到 error 相位 → 绝不判 applied(不得拼成成功);
  // - 尝试次数 ≠ 1 → 同样不判 applied(有第二次尝试就有歧义)。
  // 缺省(未报这两个字段,例如 Kimi 路径)不参与判定,行为不变。
  const applyOutcome = evidence.applyOutcome ?? null;
  const applyAttempts = evidence.applyAttempts ?? null;
  const applyFirstError = evidence.applyFirstError ?? null;
  const applyClean =
    (applyOutcome === null || applyOutcome === "applied") &&
    (applyAttempts === null || applyAttempts === 1);
  const nativeApplied = applyClean &&
    nativeOutcome?.field === nativeField &&
    nativeOutcome.target === evidence.targetValue &&
    nativeOutcome.pane_id === evidence.targetPane &&
    nativeOutcome.result === "applied";
  const base = {
    applied: nativeOutcome ? nativeApplied : null,
    status_observed_applied: evidence.applied ?? null,
    second_before: evidence.secondInstanceBefore ?? null,
    second_after: evidence.secondInstanceAfter ?? null,
    second_unchanged: null,
    fresh_default_unchanged: null,
    open_sequence_count: openSequenceCount,
    rejected_verify_lines: verifyEvents.rejected,
    foreign_scenario_entries: verifyEvents.foreign ?? 0,
    diff_count: diffCount,
    violations,
    operator_churn_paths: operatorChurn,
    native_outcome: nativeOutcome,
    // 取证到的逐字段结局(本场景 scope 内)与场景自报的目标 —— 判定不匹配
    // 时报告里能直接看出差在哪一项(非敏感:字段名/别名/结果码/pane id)。
    field_outcomes: fieldOutcomes,
    scenario_target: { pane: evidence.targetPane ?? null, value: evidence.targetValue ?? null },
    // 该字段**当轮真实基线**(生产投影实测 / 当轮只读原生探测)。返回
    // 场景据此恢复前向之前的值(前向场景把基线带给返回场景,见
    // runPageScenario 的 returnTarget);null = 没有可比基线(模型字段
    // 用别名比,或返回场景的基线探测失败)。
    baseline_value: evidence.baselineValue ?? null,
    // 基线来源:`status_bar` = 生产 watcher 状态栏读数(真实屏幕解析);
    // `native_probe` = 当轮只读原生探测(重开 picker);`default_first` =
    // thinking 未选 variant 时的结构化生产默认证据(当前模型身份 + 绑定 +
    // 有效集合当轮计算的首项,Task 6M)。历史默认不是当轮证据 —— 来源
    // 只有这三档,闭集外由 supervisor 归 null。
    baseline_source: evidence.baselineSource ?? null,
    // 返回场景的基线探测失败码(佐证缺失如实记录;null = 探测成功或前向
    // 场景)。
    baseline_probe_error: evidence.baselineProbeError ?? null,
    // 基线探测失败的固定阶段码(fix round 5,闭集):报告据此分辨失败落在
    // 哪个桥边界;null = 未附带或闭集外。
    baseline_probe_stage: evidence.baselineProbeStage ?? null,
    // 提交尝试:结局 / 尝试次数(固定为一次)/ 第一次的固定错误码。
    // (验收场景不做第二次 UI 重试 —— 零写入证据缺失时重试会拼出半份许可;
    //  error 相位如实报告,不得被拼成成功。)
    apply_outcome: applyOutcome,
    apply_attempts: applyAttempts,
    apply_first_error: applyFirstError,
    // 保存后输入检查证据(review I1):四家共用同一入口(runtime-field.mjs::
    // postSaveInputCheck);成功 = `{checks, settlement, rejected:false}`,
    // 提交未生效 = `{skipped:"apply_not_applied"}`。缺省显式 null(不是
    // undefined)—— 报告里能分辨「没做」与「做了」。
    input_check: evidence.inputCheck ?? null,
    native_evidence_types: nativeApplied ? ["rust_runtime_apply_field"] : [],
    version: evidence.version ?? null,
    instance_generation_present: evidence.instanceGenerationPresent ?? null,
    c_default_native_state: freshDefault?.default_native_state ?? null,
    // C 的当轮只读原生探测值(codex thinking / permission;fix round 4 起
    // **逐字段**独立,一个字段失败不阻断另一个;字段值为 null = 未取到,
    // 该字段的「默认不变」不得判 proven)。
    c_native_field_values: freshDefault?.native_field_values ?? null,
    // C 的逐字段探测固定错误码(闭集;null = 该字段探测成功)。fix round 4:
    // 报告必须能看到每字段的实际值**或**固定码(run 9d5c9ee2e623 的教训:
    // 单个 native_field_error 不进最终报告,c_error 为 null,完全看不到原因)。
    c_native_field_errors: freshDefault?.native_field_errors ?? null,
    // 逐字段固定阶段码(fix round 5,闭集):与错误码并列,报告分得清
    // 每个字段的失败落在哪个桥边界。
    c_native_field_stages: freshDefault?.native_field_stages ?? null,
    // 逐字段证据来源(fix round 1,Task 6K;Task 6M 起闭集 {status_bar,
    // native_probe, default_first},default_first = opencode thinking 未选
    // variant 时的结构化生产默认证据):claude 的 permission 可与 A 的基线
    // 同走生产 watcher
    // 状态栏读数;null = 未附带。
    c_native_field_sources: freshDefault?.native_field_sources ?? null,
    c_error: freshDefault?.error ?? null,
  };
  if (evidence.ok === false) {
    // **只有数据层明确证明目标在闭集外**才允许 unsupported(零写入)。
    // 其余一律 not_proven —— 生产弹窗没提供 credential-ready 目标是**生产
    // 缺陷**,按 unsupported 交付等于把缺陷藏起来(独立审查 I2)。
    const unsupported = evidence.failure === "verify_target_not_in_closed_set";
    return {
      ...base,
      result: unsupported ? "unsupported" : "not_proven",
      error: evidence.failure ?? "scenario_error",
      failure_operation: evidence.operation ?? null,
      failure_site: evidence.cause_site ?? null,
    };
  }
  base.second_unchanged = base.second_before !== null && base.second_before === base.second_after;
  // C 的「默认不变」两种口径:
  // - 状态栏可比字段(codex model / kimi 全字段):C 的默认态摘要 == B 的
  //   操作前摘要(既有口径);
  // - 不上状态栏的字段(codex 的 thinking / permission;claude 的 model /
  //   thinking —— Claude 状态栏没有模型段,摘要里的模型段是模型库绑定
  //   兜底,不是当轮真实证据):C 的**当轮只读原生探测**值必须逐字等于 A 的**前向**
  //   当轮真实基线(前向场景 = 它自己的基线;返回场景 = 前向场景的基线,
  //   由 supervisor 传入)。比较两个 `-` 或绑定兜底摘要都不构成证明;
  //   探测缺失(native_field_values 为 null)或任一侧为 "unknown" 一律
  //   不 proven。
  const cNativeFields = freshDefault?.native_field_values ?? null;
  const nativeProbeCompared =
    (freshDefault?.agent === "codex" && (nativeField === "thinking" || nativeField === "permission")) ||
    // Task 6K:claude 的 thinking / permission 与 model 同款 —— 状态栏上没有
    // thinking 段(model 段是绑定兜底),只认当轮只读原生探测;permission
    // 段虽是真实屏幕解析,C 的逐字段证据仍走同一探测口径(与 A 的状态栏
    // 基线同形可比)。
    (freshDefault?.agent === "claude-code" &&
      (nativeField === "model" || nativeField === "thinking" || nativeField === "permission")) ||
    // Task 6L:opencode 的 model —— C 的当轮真实证据(状态栏锚点段 / `●`
    // 只读探测)必须逐字等于 A 的前向基线;绑定兜底(裸模型 id)在映射层
    // 已被拒收,到不了比较层。
    // Task 6M:opencode 的 thinking / Permission 同款 —— C 的当轮真实证据
    // (thinking = 状态栏 variant / 生产默认首项 default_first;Permission =
    // 状态栏模式段)必须逐字等于 A 的前向基线;缺失 / "unknown" / 不一致
    // 一律不 proven。
    (freshDefault?.agent === "opencode" &&
      (nativeField === "model" || nativeField === "thinking" || nativeField === "permission"));
  if (nativeProbeCompared) {
    const anchor = typeof forwardBaseline === "string" && forwardBaseline.length > 0
      ? forwardBaseline
      : (evidence.baselineValue ?? null);
    base.fresh_default_unchanged =
      cNativeFields !== null &&
      anchor !== null && anchor !== "unknown" &&
      cNativeFields[nativeField] === anchor;
  } else {
    base.fresh_default_unchanged =
      base.c_default_native_state !== null && base.second_before !== null &&
      base.c_default_native_state === base.second_before;
  }
  const verdict = fieldVerdict({
    applied: base.applied,
    secondUnchanged: base.second_unchanged,
    freshDefaultUnchanged: base.fresh_default_unchanged,
    violations,
  });
  return { ...base, result: verdict === "proven" && openSequenceOk ? "proven" : "not_proven" };
}

// C(fresh-default)的页面证据 → supervisor outcome(纯函数;fix round 4)。
// codex 的 thinking / permission **逐字段独立**:一个字段探测失败不阻断
// 另一个字段的证据(run 9d5c9ee2e623 的教训:thinking 失败把 permission
// 一起吞掉,报告只看到整个 null)。逐字段形状校验:值只认非空字符串
// (闭集 token 或 "unknown"),缺省记 null;错误码过 PROBE_ERROR_CODES
// 闭集,自由文本一律不外泄。
export function codexNativeFieldOutcome(ev) {
  const outcome = { native_field_values: null, native_field_errors: null, native_field_stages: null };
  const nativeFields = ev?.nativeFieldValues;
  if (nativeFields && typeof nativeFields === "object" && !Array.isArray(nativeFields)) {
    const pick = (v) => (typeof v === "string" && v.length > 0 ? v : null);
    outcome.native_field_values = {
      thinking: pick(nativeFields.thinking),
      permission: pick(nativeFields.permission),
    };
  }
  const nativeErrors = ev?.nativeFieldErrors;
  if (nativeErrors && typeof nativeErrors === "object" && !Array.isArray(nativeErrors)) {
    const pick = (v) => (typeof v === "string" && PROBE_ERROR_CODES.includes(v) ? v : null);
    outcome.native_field_errors = {
      thinking: pick(nativeErrors.thinking),
      permission: pick(nativeErrors.permission),
    };
  }
  // 逐字段固定阶段码(fix round 5,闭集):报告据此分辨每个字段的失败
  // 落在哪个桥边界;闭集外/缺省记 null,不臆造。
  const nativeStages = ev?.nativeFieldStages;
  if (nativeStages && typeof nativeStages === "object" && !Array.isArray(nativeStages)) {
    const pick = (v) => (typeof v === "string" && PROBE_STAGES.includes(v) ? v : null);
    outcome.native_field_stages = {
      thinking: pick(nativeStages.thinking),
      permission: pick(nativeStages.permission),
    };
  }
  return outcome;
}

// claude 的 C 页面证据 → supervisor outcome(纯函数;Task 6J / 6K)。
// claude 的 model **不上状态栏**(摘要里的模型段是绑定兜底),thinking 也
// 不上状态栏;permission 段是真实屏幕解析 —— C 的当轮真实默认只认只读
// 原生探测值(model = 目录别名;thinking = slider 档位;permission = 闭集
// token 或固定 "unknown");形状校验与 codex 同款:值只认非空字符串,
// 错误码过 PROBE_ERROR_CODES 闭集,阶段码过 PROBE_STAGES 闭集,自由文本
// 一律不外泄。
export function claudeNativeFieldOutcome(ev) {
  const outcome = {
    native_field_values: null,
    native_field_errors: null,
    native_field_stages: null,
    native_field_sources: null,
  };
  const nativeFields = ev?.nativeFieldValues;
  if (nativeFields && typeof nativeFields === "object" && !Array.isArray(nativeFields)) {
    const pick = (v) => (typeof v === "string" && v.length > 0 ? v : null);
    outcome.native_field_values = {
      model: pick(nativeFields.model),
      thinking: pick(nativeFields.thinking),
      permission: pick(nativeFields.permission),
    };
  }
  const nativeErrors = ev?.nativeFieldErrors;
  if (nativeErrors && typeof nativeErrors === "object" && !Array.isArray(nativeErrors)) {
    const pick = (v) => (typeof v === "string" && PROBE_ERROR_CODES.includes(v) ? v : null);
    outcome.native_field_errors = {
      model: pick(nativeErrors.model),
      thinking: pick(nativeErrors.thinking),
      permission: pick(nativeErrors.permission),
    };
  }
  const nativeStages = ev?.nativeFieldStages;
  if (nativeStages && typeof nativeStages === "object" && !Array.isArray(nativeStages)) {
    const pick = (v) => (typeof v === "string" && PROBE_STAGES.includes(v) ? v : null);
    outcome.native_field_stages = {
      model: pick(nativeStages.model),
      thinking: pick(nativeStages.thinking),
      permission: pick(nativeStages.permission),
    };
  }
  // 逐字段证据来源(fix round 1,Task 6K):只认闭集 {status_bar,
  // native_probe} —— permission 可与 A 的基线同走生产 watcher 状态栏
  // 读数(真实屏幕解析),model / thinking 只可能来自原生探测;闭集外 /
  // 缺省一律 null,不臆造。
  const nativeSources = ev?.nativeFieldSources;
  if (nativeSources && typeof nativeSources === "object" && !Array.isArray(nativeSources)) {
    const pick = (v) =>
      typeof v === "string" && (v === "status_bar" || v === "native_probe") ? v : null;
    outcome.native_field_sources = {
      model: pick(nativeSources.model),
      thinking: pick(nativeSources.thinking),
      permission: pick(nativeSources.permission),
    };
  }
  return outcome;
}

// opencode 的 C 页面证据 → supervisor outcome(纯函数;Task 6L / 6M)。
// opencode 状态栏**有**模型段(完整行锚点形态)与 thinking / Permission
// 段 —— C 的当轮真实证据 = 状态栏段(锚点段映射的目录别名 / variant /
// 模式;来源 `status_bar`)、未选 variant 的生产默认首项(来源
// `default_first`)、`/models` 的 `●` 只读探测的别名(来源
// `native_probe`);形状校验与 claude 同款:值只认非空字符串,错误
// 码过 PROBE_ERROR_CODES 闭集,阶段码过 PROBE_STAGES 闭集,来源过
// {status_bar, native_probe, default_first} 闭集,自由文本一律不外泄。
export function opencodeNativeFieldOutcome(ev) {
  const outcome = {
    native_field_values: null,
    native_field_errors: null,
    native_field_stages: null,
    native_field_sources: null,
  };
  const pickSource = (v) =>
    typeof v === "string" && (v === "status_bar" || v === "native_probe" || v === "default_first") ? v : null;
  const nativeFields = ev?.nativeFieldValues;
  if (nativeFields && typeof nativeFields === "object" && !Array.isArray(nativeFields)) {
    const pick = (v) => (typeof v === "string" && v.length > 0 ? v : null);
    outcome.native_field_values = {
      model: pick(nativeFields.model),
      thinking: pick(nativeFields.thinking),
      permission: pick(nativeFields.permission),
    };
  }
  const nativeErrors = ev?.nativeFieldErrors;
  if (nativeErrors && typeof nativeErrors === "object" && !Array.isArray(nativeErrors)) {
    const pick = (v) => (typeof v === "string" && PROBE_ERROR_CODES.includes(v) ? v : null);
    outcome.native_field_errors = {
      model: pick(nativeErrors.model),
      thinking: pick(nativeErrors.thinking),
      permission: pick(nativeErrors.permission),
    };
  }
  const nativeStages = ev?.nativeFieldStages;
  if (nativeStages && typeof nativeStages === "object" && !Array.isArray(nativeStages)) {
    const pick = (v) => (typeof v === "string" && PROBE_STAGES.includes(v) ? v : null);
    outcome.native_field_stages = {
      model: pick(nativeStages.model),
      thinking: pick(nativeStages.thinking),
      permission: pick(nativeStages.permission),
    };
  }
  const nativeSources = ev?.nativeFieldSources;
  if (nativeSources && typeof nativeSources === "object" && !Array.isArray(nativeSources)) {
    outcome.native_field_sources = {
      model: pickSource(nativeSources.model),
      thinking: pickSource(nativeSources.thinking),
      permission: pickSource(nativeSources.permission),
    };
  }
  return outcome;
}

// codex 初始 profile 的受控初始状态(controller fix round 3 书面裁决):
// 在 A/B/C 启动前与配置快照前,显式建立 permission=auto 的共享初始状态。
// 只写 `approval_policy = "on-request"`(reviewer 默认 user → codex preset
// auto = `Workspace (Ask for approval)`);model / provider / catalog 由绑定
// sync 写,不在此越权。这不证明厂商出厂默认(出厂是 granular),报告披露
// 该覆盖边界。
export function codexInitialProfileToml() {
  return 'approval_policy = "on-request"\n';
}

// 把受控初始 profile 写进运行 HOME(启动前 / 快照前)。绑定 sync 的
// codex_apply 保留用户键(approval_policy 是用户键,且 apply_patch 拒写
// 它 —— sync 不会加,但已存在的会保留)。
function writeCodexInitialProfile(home) {
  const dir = join(home, ".codex");
  mkdirSync(dir, { recursive: true, mode: 0o700 });
  const path = join(dir, "kaya.config.toml");
  // 已存在(例如 C run 的 HOME 复用)不覆盖 —— 只补缺失的初始文件。
  if (existsSync(path)) return;
  writeFileSync(path, codexInitialProfileToml(), { mode: 0o600 });
}

// —— C(fresh-default-kimi):独立 run profile + 同一 startDesktopRun helper,
//    不做递归 CLI。C 失败如实返回 error(调用方记 not_proven),finally 里
//    收尾绝不跳过。
//
// C 实例的 profile 是**另建**的:必须把 fixture 端口带过去 —— 桌面 PTY
// 沙箱闸按「网关端口 + fixture 端口」生成策略,缺 fixture 端口时
// current_runtime_ports 返回 None → sandbox_unavailable:
// gateway_not_ready → 零 PTY(实测:C 实例的 pane 永远不 ready)。
export function freshDefaultProfile(realHome, projectRoot, fixturePort) {
  const profile = runProfile(realHome, projectRoot);
  if (Number.isInteger(fixturePort) && fixturePort > 0) {
    profile.env.KAYA_VERIFY_FIXTURE_PORT = String(fixturePort);
  }
  return profile;
}

async function runFreshDefaultKimi(options) {
  return runFreshDefaultAgent({ ...options, agentId: "kimi-code", scenarioId: "fresh-default-kimi" });
}

// Task 6H:codex 的 C 也是**真实 C**(独立 run profile + 同一 startDesktopRun
// helper):默认 HOME 里按同口径建 provider + 绑定 codex,起一个未做任何
// 字段修改的 codex 实例,读它的默认原生状态。C 失败如实返回 error,
// 调用方记 not_proven —— 不返回占位 null。
async function runFreshDefaultCodex(options) {
  return runFreshDefaultAgent({ ...options, agentId: "codex", scenarioId: "fresh-default-codex" });
}

// Task 6J:claude 的 C 同样是**真实 C**:默认 HOME 里按同口径建 provider +
// 绑定 claude-code,起一个未做任何字段修改的 claude 实例,读它的默
// 原生状态(状态栏摘要)与**当轮只读原生探测的当前模型**(✔ 行反查目
// 录别名 —— Claude 状态栏没有模型段,绑定兜底不算证据)。
async function runFreshDefaultClaude(options) {
  return runFreshDefaultAgent({ ...options, agentId: "claude-code", scenarioId: "fresh-default-claude" });
}

// Task 6L:opencode 的 C 同样是**真实 C**:默认 HOME 里按同口径建 provider +
// 绑定 opencode,起一个未做任何字段修改的 opencode 实例,读它的当轮真实
// 当前模型(状态栏锚点段优先,`/models` 的 `●` 只读探测兜底)。
async function runFreshDefaultOpencode(options) {
  return runFreshDefaultAgent({ ...options, agentId: "opencode", scenarioId: "fresh-default-opencode" });
}

export async function runFreshDefaultAgent({
  realHome, projectRoot, fixture, fixtureApiKey, installRoots, keep, agentId, scenarioId, signal = null,
  startDesktop = startDesktopRun, waitRunning = waitAppRunning, runScenario = runPageScenario,
}) {
  const cProfile = freshDefaultProfile(realHome, projectRoot, fixture.port);
  const outcome = { agent: agentId, default_native_state: null, version: null, error: null, native_field_values: null, native_field_errors: null, native_field_stages: null, native_field_sources: null };
  let cDesktop = null;
  try {
    if (signal?.aborted) throw (signal.reason ?? new DOMException("aborted", "AbortError"));
    assertRunRootIsolated(cProfile, realHome);
    mkdirSync(cProfile.home, { recursive: true, mode: 0o700 });
    ensureRunGatewayConfig(cProfile);
    ensureRunWorkspaceTrust(cProfile);
    // claude 首跑预置(Task 6J):onboarding + 主题 + 非 HOME 工作目录信任
    // (缺一道都到不了 composer)。work 目录由本预置创建。
    if (agentId === "claude-code") ensureRunClaudeOnboarding(cProfile);
    // 受控初始状态(controller fix round 3 裁决):codex 的 C 在启动前
    // 显式建立 permission=auto(只写 approval_policy;sync 保留用户键)。
    if (agentId === "codex") writeCodexInitialProfile(cProfile.home);
    writeRuntimeManifest(cProfile, {
      ports: { vite: 0, fixture: fixture.port, gateway: 0 },
      sandbox: { install_roots: installRoots },
      scenarios: [scenarioId],
    });
    readRuntimeManifest(cProfile.env.KAYA_VERIFY_MANIFEST);
    cDesktop = await startDesktop(cProfile, { signal });
    const appState = await waitRunning(cDesktop, { signal });
    if (appState !== "running") {
      outcome.error = `app_${appState}`;
      console.log(`[dev-verify] ${scenarioId} app_not_running=${appState}`);
      return outcome;
    }
    const result = await runScenario({
      desktop: cDesktop, profile: cProfile, scenarioId, fixture, fixtureApiKey, revision: 1, abortSignal: signal,
    });
    if (result.cleanupWarnings?.length) outcome.cleanupWarnings = result.cleanupWarnings;
    const ev = result.evidence ?? {};
    if (ev.ok === false && result.cleanupWarnings?.some((note) => note.startsWith("page_close_failed:") || note === "scenario_cleanup_unconfirmed")) {
      outcome.failure_evidence = freshDefaultFailureEvidence(ev);
    }
    if (ev.ok === false) {
      outcome.error = typeof ev.failure === "string" ? ev.failure : "scenario_error";
      return outcome;
    }
    outcome.default_native_state = typeof ev.defaultNativeState === "string" ? ev.defaultNativeState : null;
    outcome.version = typeof ev.version === "string" ? ev.version : null;
    // Task 6I(fix round 4):C 的当轮只读原生探测**逐字段**独立 ——
    // 一个字段的失败不阻断另一个字段的证据;逐字段形状校验(值缺省记
    // null,错误码过闭集,自由文本不外泄)。Task 6J:claude 的 C 收集
    // model 字段(✔ 行反查目录别名),codex 收集 thinking / permission。
    // Task 6L:opencode 的 C 收集 model(状态栏锚点段 / `●` 探测)。
    const nativeFieldOutcome = agentId === "claude-code"
      ? claudeNativeFieldOutcome(ev)
      : agentId === "opencode"
        ? opencodeNativeFieldOutcome(ev)
        : codexNativeFieldOutcome(ev);
    outcome.native_field_values = nativeFieldOutcome.native_field_values;
    outcome.native_field_errors = nativeFieldOutcome.native_field_errors;
    outcome.native_field_stages = nativeFieldOutcome.native_field_stages;
    // 逐字段证据来源(fix round 1,Task 6K):claude 的 C 标注每个字段的
    // 证据来自原生探测还是生产 watcher 状态栏读数(与 A 的基线同口径)。
    outcome.native_field_sources = nativeFieldOutcome.native_field_sources ?? null;
    return outcome;
  } catch (error) {
    outcome.error = error?.cleanup_failed === true ? "startup_cleanup_failed" : "fresh_default_failed";
    if (error?.cleanup_failed === true) outcome.resourceExitError = "startup_cleanup_failed";
    return outcome;
  } finally {
    const stopError = await stopVerifyDesktop(cDesktop);
    const pageFailure = outcome.cleanupWarnings?.includes("scenario_cleanup_unconfirmed")
      ? "scenario_cleanup_unconfirmed"
      : outcome.cleanupWarnings?.some((note) => note.startsWith("page_close_failed:")) ? "page_close_failed" : null;
    outcome.resourceExitError ??= stopError ?? pageFailure;
    outcome.rootCleanup = {
      run_id: cProfile.id,
      ...finishVerifyRoot(cProfile.root, keep, outcome.resourceExitError),
    };
    if (outcome.rootCleanup.error === "run_root_cleanup_failed") outcome.error ??= "c_root_cleanup_failed";
  }
}

async function stopVerifyDesktop(desktop) {
  let error = null;
  try { await desktop?.run.stop(); } catch { error = "stop_failed"; }
  try { await desktop?.closeVite(); } catch { error ??= "vite_close_failed"; }
  return error;
}

function finishVerifyRoot(root, keep, error) {
  if (error) return { error, run_root_removed: false, run_root_retained: "cleanup_unconfirmed" };
  if (keep) return { error: null, run_root_removed: null, run_root_retained: "keep" };
  try {
    rmSync(root, { recursive: true, force: true, maxRetries: 3, retryDelay: 100 });
    if (!existsSync(root)) return { error: null, run_root_removed: true, run_root_retained: null };
  } catch { /* 保留删除失败结论 */ }
  return { error: "run_root_cleanup_failed", run_root_removed: false, run_root_retained: "removal_failed" };
}

export async function verifyListenerCleanup(ports, { graceMs = 2000 } = {}) {
  const known = Object.entries(ports)
    .map(([name, value]) => [name, Number(value)])
    .filter(([, port]) => Number.isInteger(port) && port > 0 && port <= 65535);
  return Object.fromEntries(await Promise.all(known.map(async ([name, port]) => {
    const deadline = performance.now() + graceMs;
    for (;;) {
      const released = await portReleased(port);
      if (released || performance.now() >= deadline) return [name, { port, released }];
      await new Promise((resolve) => setTimeout(resolve, 100));
    }
  })));
}

export function finalizeRunVerdict({ aborted = false, abortReason = null, scenarios, scenarioResults, gatewayResult }) {
  if (aborted) throw (abortReason ?? new Error("verify_interrupted"));
  const result = overallRunResult({ scenarios, scenarioResults, gatewayResult });
  return { result, exitCode: result === "proven" ? 0 : 1 };
}

export function finalizeCleanupExitCode({ report, exitCode, interruptedSignal = null }) {
  const cleanupFailed = report.cleanup.error ||
    report.cleanup.unconfirmed_cleanup === true ||
    report.cleanup.page_close_failed === true ||
    report.cleanup.listeners_released === false ||
    report.cleanup.fixture_closed === false ||
    report.cleanup.run_root_removed === false;
  if (cleanupFailed && report.run) report.run.result = "not_proven";
  return cleanupFailed || interruptedSignal ? 1 : exitCode;
}

export async function finishVerifyRun({
  profile, desktop, fixture, keep, reportPath, report, exitCode, interruptedSignal = null, evidenceRoot = null,
}) {
  const stopError = await stopVerifyDesktop(desktop);
  report.cleanup.main_cleanup_error ??= stopError;
  try {
    if (fixture) {
      await fixture.close();
      report.cleanup.fixture_closed = true;
    }
  } catch {
    report.cleanup.fixture_closed = false;
    report.cleanup.main_cleanup_error ??= "fixture_close_failed";
  }
  report.cleanup.listener_ports = await verifyListenerCleanup({
    fixture: fixture?.port,
    vite: desktop && new URL(desktop.origin).port,
    webdriver: desktop?.webdriver?.port,
    webdriver_proxy: desktop?.webdriver?.proxyPort,
    gateway: report.gateway.port ?? report.run.scenario_results?.gateway?.evidence?.gateway_port
      ?? report.run.scenario_results?.boot?.evidence?.gateway_port,
  });
  report.cleanup.listeners_released = Object.values(report.cleanup.listener_ports).every((entry) => entry.released);
  if (!report.cleanup.listeners_released) report.cleanup.main_cleanup_error ??= "listener_release_unconfirmed";
  const rootCleanup = finishVerifyRoot(profile.root, keep, report.cleanup.main_cleanup_error);
  report.cleanup.run_root_removed = rootCleanup.run_root_removed;
  report.cleanup.run_root_retained = rootCleanup.run_root_retained;
  if (rootCleanup.error) {
    report.cleanup.error ??= rootCleanup.error;
    if (rootCleanup.run_root_retained === "cleanup_unconfirmed") report.cleanup.unconfirmed_cleanup = true;
  }
  // 退出后镜像已保留根内的证据，供 evidence MCP 复核。
  if (rootCleanup.run_root_retained && evidenceRoot && existsSync(profile.home)) {
    try { mirrorAppLog({ home: profile.home, destPath: join(evidenceRoot, profile.id, "app_log.jsonl") }); }
    catch { /* 保留已取得的场景与清理结论 */ }
  }
  exitCode = finalizeCleanupExitCode({ report, exitCode, interruptedSignal });
  writeFileSync(reportPath, JSON.stringify(report, null, 2) + "\n", { mode: 0o600 });
  console.log(`[dev-verify] report=${reportPath}`);
  console.log(`[dev-verify] result=${report.run.result} cleanup=${JSON.stringify(report.cleanup)}`);
  return exitCode;
}

export async function main(argv = process.argv.slice(2)) {
  const args = parseArgs(argv);
  if (args.help) {
    console.log("用法: npm run dev:verify -- [--all-agents | --scenario <id> ...] [--keep] [--serve]");
    console.log("  --all-agents: 全字段矩阵(24 个字段方向:Kimi / Codex / Claude Code / OpenCode 的 model/thinking/permission 前向 + 返回;不得与 --scenario 混用,不悄悄降级成默认子集)");
    console.log("  --scenario: boot | gateway | webdriver-smoke | g2-setup | g2-native-setup | g2-native-wait-probe | g2-injected-gap-probe | g2-injected-conflict-probe | g2-fixture-probe | g2-sample | g2-draft-diagnostic | g2-input-edit | g2-cold-start | g2-slow-start | g2-wait-probe | g2-failure-retry | g2-interrupt-probe | <agent>-instances | kimi-model|kimi-model-return|kimi-thinking|kimi-thinking-return|kimi-permission|kimi-permission-return | codex-model|codex-model-return|codex-thinking|codex-thinking-return|codex-permission|codex-permission-return | claude-model|claude-model-return|claude-thinking|claude-thinking-return|claude-permission|claude-permission-return | opencode-model|opencode-model-return|opencode-thinking|opencode-thinking-return|opencode-permission|opencode-permission-return");
    return 0;
  }
  const quietCalibration = process.env.KAYA_G2_FEED_CALIBRATION === "1";
  const requested = resolveRequestedScenarios({ allAgents: args.allAgents, scenarios: args.scenarios, quietCalibration });
  const kimiFullscreen = requestedKimiFullscreen(process.env.KAYA_G2_KIMI_FULLSCREEN, requested);
  const kimiWaitChallenge = requestedKimiWaitChallenge(process.env.KAYA_G2_KIMI_WAIT_CHALLENGE, kimiFullscreen);
  if (kimiWaitChallenge && (args.serve || args.keep)) throw new Error("verify_usage_error: kimi_wait_challenge_scope");
  for (const s of requested) {
    if (!ALL_SCENARIOS.includes(s)) throw new Error(`verify_scenario_closed_set: ${s}`);
  }
  // 前置相(setup 去重:显式请求过的前置不重复跑;boot/gateway 多家共享只跑一次)。
  const setup = resolveSetupScenarios(requested);
  // 执行顺序按**依赖**收敛:返回场景永远在自己的前向之后(与用户给的
  // 参数顺序无关)—— 否则「前向失败 → 返回不跑」这条闸会因顺序而失效。
  const scenarios = orderScenarios([...setup, ...requested]);

  const realHome = homedir();
  const profile = runProfile(realHome, projectRoot);
  if (kimiWaitChallenge) profile.env.KAYA_G2_KIMI_WAIT_CHALLENGE = "1";
  const runId = profile.id;
  const report = {
    run: { run_id: runId, checkout_id: profile.checkoutId, started_at: new Date().toISOString(), scenarios, result: "not_run",
      ...(quietCalibration ? { evidence_scope: "quiet_publication_calibration", eligibility: "excluded_from_frozen_g2" } : {}),
      ...(kimiWaitChallenge ? { evidence_scope: "kimi_wait_interaction", eligibility: "excluded_from_frozen_g2" } : {}) },
    isolation: { manifest_ok: false, run_root: profile.root, home: profile.home, identifier: profile.identifier },
    gateway: { result: "not_run" },
    agents: Object.fromEntries(REPORT_AGENT_IDS.map((id) => [id, {
      bound: null, placeholder_token_present: null, fields: {},
    }])),
    cleanup: { run_root_removed: null, listeners_released: null, fixture_closed: null },
  };

  let desktop = null;
  let fixture = null;
  let exitCode = 1;
  const scenarioResults = {};
  const g2RunContext = createG2RunContext();
  let installRoots = [];
  let fixtureApiKey = null;
  // C(fresh-default-*)每个 agent 只跑一次;失败如实记 error,不跳过收尾。
  let freshDefaultKimi = null;
  let freshDefaultCodex = null;
  let freshDefaultClaude = null;
  let freshDefaultOpencode = null;
  // 证据根与最终报告绝对路径(连接文件内容;报告先行落盘同一位置)。
  const evidenceRoot = join(profile.root, "evidence");
  const reportPath = join(realHome, ".kaya-dev-home", "reports", profile.checkoutId, `${runId}.json`);
  const runAbortController = new AbortController();
  let interruptedSignal = null;
  const removeRunSignalHandlers = installRunSignalHandlers({
    onAbort: (sig) => {
      interruptedSignal = sig;
      if (!runAbortController.signal.aborted) {
        runAbortController.abort(new Error(`verify_interrupted:${sig}`));
      }
    },
  });

  try {
    // 1) 运行身份(先创建后校验)。
    assertRunRootIsolated(profile, realHome);
    mkdirSync(profile.home, { recursive: true, mode: 0o700 });
    // 受控初始状态(controller fix round 3 裁决):codex 场景在启动前
    // 显式建立 permission=auto(只写 approval_policy;sync 保留用户键)。
    if (scenarios.some((id) => id.startsWith("codex-") || id === "g2-setup" || id === "g2-native-setup" || id === "g2-native-wait-probe" || id === "g2-injected-gap-probe" || id === "g2-injected-conflict-probe")) {
      writeCodexInitialProfile(profile.home);
    }

    // 2) fixture(动态端口)→ 应用 env。
    fixtureApiKey = `sk-${randomBytes(16).toString("hex")}`;
    fixture = await startFixture({ apiKey: fixtureApiKey, quietWindow: scenarios.includes("g2-sample") || kimiWaitChallenge });
    profile.env.KAYA_VERIFY_FIXTURE_PORT = String(fixture.port);

    // 3) installed_commands 只读解析 → install_roots(不执行 CLI)。
    installRoots = await resolveInstallRoots();
    writeRuntimeManifest(profile, {
      ports: { vite: 0, fixture: fixture.port, gateway: 0 },
      sandbox: { install_roots: installRoots },
      scenarios,
    });
    const manifest = readRuntimeManifest(profile.env.KAYA_VERIFY_MANIFEST);
    report.isolation.manifest_ok = true;
    if (kimiFullscreen) {
      prepareKimiFullscreenProfile(profile, manifest, realHome);
      report.isolation.kimi_tui_mode_request = "fullscreen";
    }

    // 4) 初始网关 config(空路由网关随 boot 启动)+ kimi 工作区信任预置。
    ensureRunGatewayConfig(profile);
    ensureRunWorkspaceTrust(profile, { includeWork: scenarios.includes("g2-setup") || scenarios.includes("g2-native-setup") || scenarios.includes("g2-native-wait-probe") || scenarios.includes("g2-injected-gap-probe") || scenarios.includes("g2-injected-conflict-probe") });
    // claude 首跑预置(Task 6J):claude 场景在启动前与配置快照前显式
    // 建立 onboarding/主题/工作目录信任(与 codex 受控初始 profile 同款
    // 口径 —— fixture setup,不证明厂商出厂流程)。
    if (scenarios.some((id) => id.startsWith("claude-") || id === "g2-setup" || id === "g2-native-setup" || id === "g2-native-wait-probe" || id === "g2-injected-gap-probe" || id === "g2-injected-conflict-probe")) {
      ensureRunClaudeOnboarding(profile);
    }

    if ((scenarios.includes("g2-native-setup") || scenarios.includes("g2-native-wait-probe")) && !nativeObserverArtifactValid(projectRoot)) throw new Error("verify_native_observer_artifact_unavailable");
    if (runAbortController.signal.aborted) throw runAbortController.signal.reason;

    // 5) 启动桌面(Vite+控制端+driver 注入+isolated-test 构建+tauri dev)。
    desktop = await startDesktopRun(profile, {
      stderrSink: process.env.KAYA_VERIFY_STDERR === "1" ? (chunk) => process.stderr.write(chunk) : undefined,
      signal: runAbortController.signal,
    });
    if (runAbortController.signal.aborted) throw runAbortController.signal.reason;
    console.log(`[dev-verify] run=${runId} vite=${desktop.origin} runHome=${profile.home}`);
    const appState = await waitAppRunning(desktop, { signal: runAbortController.signal });
    if (runAbortController.signal.aborted) throw runAbortController.signal.reason;
    if (appState !== "running") {
      console.log(`[dev-verify] app_not_running=${appState} stderr_tail:\n${desktop.stderrWindow().slice(-2000)}`);
      scenarioResults.boot = { result: "not_proven", error: `app_${appState}` };
      throw new Error(`startup_failed: app_${appState}`);
    }

    // 6) 逐场景:start → driver 领取执行 → result。
    //    kimi 字段场景:supervisor 在 start 前取 hashTree 基线 + stderr
    //    偏移,result 后取对照树并切片本场景 stderr 窗口(Node-only:
    //    哈希/diff/白名单/事件解析/四值判定全在 supervisor,页面只回传
    //    非敏感原始证据)。
    //    webdriver-smoke:supervisor 侧 MCP stdio 驱动(不经页面控制端)。
    let webdriverRevision = 0;
    for (const [scenarioIndex, scenarioId] of scenarios.entries()) {
      if (runAbortController.signal.aborted) throw runAbortController.signal.reason;
      const admission = admitG2Scenario(g2RunContext, scenarioId, scenarios, scenarioIndex, scenarioResults);
      if (!admission.allowed) {
        console.log(`[dev-verify] scenario=${scenarioId} result=not_proven (guard)`);
        if (admission.halted) break;
        continue;
      }
      if (scenarioId === "webdriver-smoke") {
        let smokeAborted = false;
        try {
          scenarioResults[scenarioId] = await runSmokeScenario({
            desktop, profile, runId, evidenceRoot, reportPath, revision: ++webdriverRevision,
            signal: runAbortController.signal,
          });
        } catch (error) {
          smokeAborted = error?.name === "AbortError" || runAbortController.signal.aborted;
          scenarioResults[scenarioId] = {
            result: "not_proven",
            error: String(error?.message ?? error).slice(0, 120),
            ...(smokeAborted ? { aborted: true } : {}),
          };
        }
        console.log(`[dev-verify] scenario=${scenarioId} result=${scenarioResults[scenarioId].result}`);
        if (recordAbortOrTimeoutHalt(scenarioResults[scenarioId], scenarios, scenarioIndex, scenarioResults)) {
          if (runAbortController.signal.aborted) throw runAbortController.signal.reason;
          break;
        }
        if (runAbortController.signal.aborted) throw runAbortController.signal.reason;
        continue;
      }
      const isKimi = KIMI_SCENARIOS.includes(scenarioId);
      const isCodex = CODEX_SCENARIOS.includes(scenarioId);
      const isClaude = CLAUDE_SCENARIOS.includes(scenarioId);
      const isOpencode = OPENCODE_SCENARIOS.includes(scenarioId);
      const isFieldScenario = isKimi || isCodex || isClaude || isOpencode;
      // 依赖闸:往返场景依赖它的前向 —— 前向失败就不跑往返(记
      // not_run / precondition_failed),别用往返在失败会话上的超时掩盖
      // 前向的真实错误。其它独立字段场景不受影响。
      if (recordDependencyHalt(scenarioId, scenarios, scenarioResults)) {
        console.log(`[dev-verify] scenario=${scenarioId} result=not_run (precondition_failed)`);
        continue;
      }
      const treeBefore = isFieldScenario ? await hashTree(profile.home) : null;
      // 返回场景的恢复目标 = **它自己的前向**在当轮取到的真实基线
      // (null = 本轮没有前向 → 返回场景记 not_proven,不用历史默认)。
      const forward = scenarioDependency(scenarioId);
      const forwardBaseline = forward ? scenarioResults[forward]?.baseline_value : null;
      const result = await runPageScenario({
        desktop, profile, scenarioId, fixture, fixtureApiKey, g2RunContext, kimiWaitChallenge,
        g2EvidenceDir: join(dirname(reportPath), "g2"), revision: ++webdriverRevision,
        returnTarget: typeof forwardBaseline === "string" ? forwardBaseline : null,
        abortSignal: runAbortController.signal,
      });
      const haltedByAbort = recordAbortOrTimeoutHalt(result, scenarios, scenarioIndex, scenarioResults);
      recordPageScenarioResult(scenarioId, result, scenarioResults, report);
      if (runAbortController.signal.aborted) throw runAbortController.signal.reason;
      if (haltedByAbort) {
        console.log(`[dev-verify] scenario=${scenarioId} result=${scenarioResults[scenarioId].result} (aborted)`);
        break;
      }
      const ev = result.evidence ?? {};
      if (isFieldScenario) {
        const agentId = isOpencode ? "opencode" : isCodex ? "codex" : isClaude ? "claude-code" : "kimi-code";
        const fieldNameOf = isOpencode ? opencodeFieldName : isCodex ? codexFieldName : isClaude ? claudeFieldName : kimiFieldName;
        const treeAfter = await hashTree(profile.home);
        const diff = diffTrees(treeBefore, treeAfter);
        // 判定口径:字段操作只允许写 agent 自己的配置根(.kimi-code/ /
        // .codex/ / .claude/ / .config|opencode,过该 agent 的运行态白名单);
        // .kaya/ 是 kaya 应用(操作者)自身状态,不计(模型库除外 —— 见
        // OPERATOR_OWNED_EXCEPTIONS);其余任何路径变化都是越界写,直接
        // 记违规。
        const { violations, operatorOwned } = await agentConfigViolations(agentId, diff, {
          home: profile.home, trees: [treeBefore, treeAfter],
        });
        const verifyEvents = await collectRuntimeOpenEvents({
          home: profile.home, evidenceRoot, reportRoot: dirname(reportPath), runId, scenarioId,
        });
        // 不做「C 之后复位前台」:实测对 dev app 无效(AX 里窗口 count=0,
        // System Events 的置前静默失败),只会扰动当前前台应用。
        const nativeOutcome = verifyEvents.fieldOutcomes?.findLast((outcome) =>
          outcome.field === fieldNameOf(scenarioId) &&
          outcome.target === ev.targetValue &&
          outcome.pane_id === ev.targetPane
        ) ?? null;
        if (isOpencode) {
          if (runAbortController.signal.aborted) throw runAbortController.signal.reason;
          // C(fresh-default-opencode)每个 agent 一次;失败如实记,不跳过收尾。
          freshDefaultOpencode ??= await runFreshDefaultOpencode({
            realHome, projectRoot, fixture, fixtureApiKey, installRoots, keep: args.keep, signal: runAbortController.signal,
          });
          recordFreshDefaultResult(scenarioId, "fresh-default-opencode", freshDefaultOpencode, scenarioResults, report);
          if (runAbortController.signal.aborted) throw runAbortController.signal.reason;
          scenarioResults[scenarioId] = opencodeFieldResult(scenarioId, ev, {
            diffCount: diff.length,
            violations,
            operatorChurn: operatorOwned.map((d) => d.path),
            verifyEvents,
            freshDefault: freshDefaultOpencode,
            fieldOutcomes: verifyEvents.fieldOutcomes ?? [],
            nativeOutcome,
            // C 的 native 字段比对锚点:返回场景用**前向**的当轮真实基线
            // (C 必须仍等于 A 的前向基线,不是返回场景的当前值)。
            forwardBaseline: typeof forwardBaseline === "string" ? forwardBaseline : null,
          });
          report.agents.opencode.fields[opencodeReportKey(scenarioId)] = scenarioResults[scenarioId];
        } else if (isCodex) {
          if (runAbortController.signal.aborted) throw runAbortController.signal.reason;
          // C(fresh-default-codex)每个 agent 一次;失败如实记,不跳过收尾。
          freshDefaultCodex ??= await runFreshDefaultCodex({
            realHome, projectRoot, fixture, fixtureApiKey, installRoots, keep: args.keep, signal: runAbortController.signal,
          });
          recordFreshDefaultResult(scenarioId, "fresh-default-codex", freshDefaultCodex, scenarioResults, report);
          if (runAbortController.signal.aborted) throw runAbortController.signal.reason;
          scenarioResults[scenarioId] = codexFieldResult(scenarioId, ev, {
            diffCount: diff.length,
            violations,
            operatorChurn: operatorOwned.map((d) => d.path),
            verifyEvents,
            freshDefault: freshDefaultCodex,
            fieldOutcomes: verifyEvents.fieldOutcomes ?? [],
            nativeOutcome,
            // C 的 native 字段比对锚点:返回场景用**前向**的当轮真实基线
            // (C 必须仍等于 A 的前向基线,不是返回场景的当前值)。
            forwardBaseline: typeof forwardBaseline === "string" ? forwardBaseline : null,
          });
          report.agents.codex.fields[codexReportKey(scenarioId)] = scenarioResults[scenarioId];
        } else if (isClaude) {
          if (runAbortController.signal.aborted) throw runAbortController.signal.reason;
          // C(fresh-default-claude)每个 agent 一次;失败如实记,不跳过收尾。
          freshDefaultClaude ??= await runFreshDefaultClaude({
            realHome, projectRoot, fixture, fixtureApiKey, installRoots, keep: args.keep, signal: runAbortController.signal,
          });
          recordFreshDefaultResult(scenarioId, "fresh-default-claude", freshDefaultClaude, scenarioResults, report);
          if (runAbortController.signal.aborted) throw runAbortController.signal.reason;
          scenarioResults[scenarioId] = claudeFieldResult(scenarioId, ev, {
            diffCount: diff.length,
            violations,
            operatorChurn: operatorOwned.map((d) => d.path),
            verifyEvents,
            freshDefault: freshDefaultClaude,
            fieldOutcomes: verifyEvents.fieldOutcomes ?? [],
            nativeOutcome,
            // C 的 native 字段比对锚点:返回场景用**前向**的当轮真实基线
            // (C 必须仍等于 A 的前向基线,不是返回场景的当前值)。
            forwardBaseline: typeof forwardBaseline === "string" ? forwardBaseline : null,
          });
          report.agents["claude-code"].fields[claudeReportKey(scenarioId)] = scenarioResults[scenarioId];
        } else {
          if (runAbortController.signal.aborted) throw runAbortController.signal.reason;
          // C(fresh-default)每个 agent 一次;失败如实记,不跳过收尾。
          freshDefaultKimi ??= await runFreshDefaultKimi({
            realHome, projectRoot, fixture, fixtureApiKey, installRoots, keep: args.keep, signal: runAbortController.signal,
          });
          recordFreshDefaultResult(scenarioId, "fresh-default-kimi", freshDefaultKimi, scenarioResults, report);
          if (runAbortController.signal.aborted) throw runAbortController.signal.reason;
          scenarioResults[scenarioId] = kimiFieldResult(scenarioId, ev, {
            diffCount: diff.length,
            violations,
            operatorChurn: operatorOwned.map((d) => d.path),
            verifyEvents,
            freshDefault: freshDefaultKimi,
            fieldOutcomes: verifyEvents.fieldOutcomes ?? [],
            nativeOutcome,
          });
          report.agents["kimi-code"].fields[kimiReportKey(scenarioId)] = scenarioResults[scenarioId];
        }
      }
      console.log(`[dev-verify] scenario=${scenarioId} result=${scenarioResults[scenarioId].result}`);
      if (report.cleanup.fresh_default_exit_unconfirmed) {
        throw new Error("fresh_default_exit_unconfirmed");
      }
      if (recordPreconditionHalt(scenarioId, scenarioResults[scenarioId], scenarios, scenarioIndex, scenarioResults)) break;
    }

    if (runAbortController.signal.aborted) throw runAbortController.signal.reason;
    // gateway 场景后的协议冒烟(G 裁决:Node 直发,占位 token 不进报告)。
    const gwEvidence = scenarioResults.gateway?.evidence;
    const placeholder = readPlaceholderToken(profile.home);
    const alias = readBoundAlias(profile.home);
    report.agents["kimi-code"].placeholder_token_present = placeholder !== null;
    report.agents["kimi-code"].bound = alias !== null;
    // codex 的占位 token / 绑定别名同样只回布尔与别名(非敏感 id)。
    report.agents.codex.placeholder_token_present = readCodexPlaceholderToken(profile.home) !== null;
    report.agents.codex.bound = readBoundAliasFor(profile.home, "codex") !== null;
    // claude 的占位 token / 绑定别名同款(只回布尔与别名)。
    report.agents["claude-code"].placeholder_token_present = readClaudePlaceholderToken(profile.home) !== null;
    report.agents["claude-code"].bound = readBoundAliasFor(profile.home, "claude-code") !== null;
    // opencode 的占位 token / 绑定别名同款(只回布尔与别名)。
    report.agents.opencode.placeholder_token_present = readOpencodePlaceholderToken(profile.home) !== null;
    report.agents.opencode.bound = readBoundAliasFor(profile.home, "opencode") !== null;
    if (scenarios.includes("gateway") && gwEvidence?.ready === true && placeholder && alias) {
      const port = typeof gwEvidence.gateway_port === "number" ? gwEvidence.gateway_port : null;
      if (port) {
        if (runAbortController.signal.aborted) throw runAbortController.signal.reason;
        const before = fixture.observations().at(-1)?.seq ?? 0;
        const smoke = await gatewayProtocolSmoke({ gatewayPort: port, alias, placeholderToken: placeholder, observations: fixture.observations });
        if (runAbortController.signal.aborted) throw runAbortController.signal.reason;
        const authMatched = {};
        for (const o of fixture.observations()) {
          if (o.seq > before && o.auth_matched === true && o.outcome === "ok") authMatched[o.protocol] = true;
        }
        const protocols = smoke.attempts.map((a) => ({
          protocol: a.protocol,
          ok: a.ok === true,
          auth_matched: a.protocol === "models" ? a.ok === true :
            !["unknown_alias", "unknown_path"].includes(a.protocol) &&
              authMatched[a.protocol === "chat_completions_stream" ? "chat_completions" : a.protocol] === true,
        }));
        const allOk = protocols.filter((p) => !["unknown_alias", "unknown_path"].includes(p.protocol)).every((p) => p.ok && p.auth_matched)
          && smoke.unknown_alias_rejected === true && smoke.unknown_path_rejected === true;
        report.gateway = {
          result: allOk ? "proven" : "not_proven",
          port,
          protocols,
          unknown_alias_rejected: smoke.unknown_alias_rejected,
          unknown_path_rejected: smoke.unknown_path_rejected,
        };
      } else {
        report.gateway = { result: "not_proven", error: "no_gateway_port" };
      }
    } else if (scenarios.includes("gateway")) {
      report.gateway = { result: "not_proven", error: "precondition_missing" };
    }

    const verdict = finalizeRunVerdict({
      aborted: runAbortController.signal.aborted,
      abortReason: runAbortController.signal.reason,
      scenarios,
      scenarioResults,
      gatewayResult: report.gateway.result,
    });
    report.run.result = verdict.result;
    exitCode = verdict.exitCode;
  } catch (error) {
    if (error?.cleanup_failed === true) report.cleanup.main_cleanup_error ??= "startup_cleanup_failed";
    report.run.error = String(error?.message ?? error).slice(0, 200);
    console.error(`[dev-verify] ${report.run.error}`);
    if (process.env.KAYA_VERIFY_STDERR === "1") console.error(error?.stack ?? error);
    exitCode = 1;
  } finally {
    removeRunSignalHandlers();
    // 9) 统一收尾(报告先行,清理结果如实回写)。
    report.run.scenario_results = scenarioResults;
    report.run.g2_write_guard = g2RunContext.counts();
    try { writeReport({ home: realHome, checkoutId: profile.checkoutId, runId, report }); }
    catch { report.cleanup.error ??= "report_write_failed"; }
    // —— serve 模式:固定场景已跑完,保留同一隔离实例供交互 MCP;
    //    只有此刻才发布 active.json,SIGINT/SIGTERM 后进入统一收尾并删除。
    let activePath = null;
    if (args.serve && !interruptedSignal && desktop && !report.cleanup.error && !report.cleanup.page_close_failed && !report.cleanup.unconfirmed_cleanup) {
      try { mirrorAppLog({ home: profile.home, destPath: join(evidenceRoot, runId, "app_log.jsonl") }); }
      catch { report.cleanup.warnings = [...(report.cleanup.warnings ?? []), "serve_log_snapshot_failed"]; }
      try {
        activePath = join(realHome, ".kaya-dev-home", "runs", profile.checkoutId, "active.json");
        writeConnectionFile(activePath, {
          format_version: 1,
          run_id: runId,
          checkout_id: profile.checkoutId,
          proxy: { port: desktop.webdriver.proxyPort, token: desktop.webdriver.token },
          report: reportPath,
          run_root: evidenceRoot,
        });
        console.log(`[dev-verify] serve: active.json=${activePath}(SIGINT 收尾)`);
      } catch {
        report.cleanup.error = "active_publish_failed";
      }
      await new Promise((resolveHold) => {
        const onSignal = () => resolveHold();
        process.once("SIGINT", onSignal);
        process.once("SIGTERM", onSignal);
      });
      try { rmSync(activePath, { force: true }); activePath = null; } catch { /* 收尾后删除失败如实留痕 */ }
    }
    exitCode = await finishVerifyRun({
      profile, desktop, fixture, keep: args.keep, reportPath, report, exitCode,
      interruptedSignal, evidenceRoot,
    });
  }
  return exitCode;
}

if (process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  process.exitCode = await main().catch((error) => {
    console.error(`[dev-verify] fatal: ${error?.message ?? error}`);
    return 1;
  });
}
