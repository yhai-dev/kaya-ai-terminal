// Node-only: 禁止被 tests/live/scenarios 下的页面 scenario import（node:fs/node:crypto）。
//
// Task 5: 验收证据的 Node-only 助手 —— A/B/C 汇总与四值判定全在这里
// (supervisor / Node 测试),页面 scenario 只回传非敏感原始证据。
// - hashTree:迁移 native_harness.py::manifest 语义(opendir 递归、容忍条目
//   在扫描期间消失、symlink 只记 "symlink-not-followed" 绝不下钻、文件记
//   sha256 hex)。kimi 的 projects.json 按 native_harness.py::
//   kimi_stable_manifest 口径归一化(剥离 last_opened_at 后按 sort_keys
//   重序列化再哈希),时间戳 churn 不误判成配置变化。
// - CONFIG_ALLOWLISTS:逐字移植 native_harness.py 的 KIMI_CONFIG_ALLOWLIST +
//   KIMI_CONFIG_ALLOWLIST_FILES(kimi)与 CODEX_CONFIG_ALLOWLIST(codex,
//   Task 6 用);条目形态混合「目录前缀/」与「临时文件前缀」(临时文件
//   前缀自带尾点,前缀匹配即可区分最终文件)。
import { createHash } from "node:crypto";
import { opendir, lstat, readFile } from "node:fs/promises";
import { join, relative, sep } from "node:path";

// kimi 的 projects.json 只刷新 last_opened_at(native_harness.py
// KIMI_VOLATILE_PROJECT_REGISTRY / kimi_stable_manifest 同口径)。
const KIMI_VOLATILE_PROJECT_REGISTRY = ".kimi-code/projects.json";

// 逐字移植 native_harness.py::KIMI_CONFIG_ALLOWLIST(目录前缀,含尾斜杠)。
const KIMI_CONFIG_ALLOWLIST_DIRS = [
  ".kimi-code/logs/",
  ".kimi-code/telemetry/",
  ".kimi-code/cache/",
  ".kimi-code/sessions/.index-cache/",
  ".kimi-code/user-history/",
];
// 逐字移植 native_harness.py::KIMI_CONFIG_ALLOWLIST_FILES(原子写临时文件
// 前缀;config.toml.tmp.* 刻意不在其中 —— 那是全局默认被写的信号)。
const KIMI_CONFIG_ALLOWLIST_FILES = [
  ".kimi-code/projects.json.tmp.",
  ".kimi-code/.projects-write-lock.tmp.",
];
// 逐字移植 native_harness.py::CODEX_CONFIG_ALLOWLIST(Task 6 用),**外加
// Task 6H 的收窄**:`.codex/tmp/` 的宽豁免只保留**已证明的生产者** ——
// codex CLI 的 arg0 shim(`codex --version` 在 CODEX_HOME 下建
// `tmp/arg0-macos/codex-arg0XXXX/{.lock,applypatch,apply_patch}`)。
// 其它 tmp 内容(以及没有已证明生产者的 `.codex/.tmp/`)一律**不豁免**:
// 「宽豁免 tmp」会把真正的配置写入一起吞掉。
//
// `config.toml` / `kaya.config.toml` / `kaya-model-catalog.json` /
// 模型库都不在白名单里 —— 它们是**配置**,不是会话期运行态;一旦出现在
// 差异里就是「未声明变化」。
const CODEX_CONFIG_ALLOWLIST = [
  ".codex/state_5.sqlite",
  ".codex/logs_2.sqlite",
  ".codex/goals_1.sqlite",
  ".codex/memories_1.sqlite",
  ".codex/queue_1.sqlite",
  ".codex/thread_history_1.sqlite",
  ".codex/sessions/",
  ".codex/archived_sessions/",
  ".codex/shell_snapshots/",
  ".codex/thread-writer-locks/",
  ".codex/tui-thread-reference-capabilities/",
  ".codex/tmp/arg0-macos/codex-arg0",
  ".codex/log/",
];

// claude-code 的运行态白名单(Task 6J,逐条来自 controller run
// 6a35487d58d7 字段窗口差异的**已证明生产者**):
// - `.claude/.claude.json` —— 全局配置里的**运行态计数**(numStartups /
//   tipsHistory / 每项目用量统计 lastDuration / lastFps 等,run 内实测
//   内容);模型默认键扫描另见 claudeDefaultWrites(写放行 = 把会话级
//   选择落成全局默认的信号,与 codex 同款对待)。
// - `.claude/history.jsonl` —— 命令 / 会话历史元数据。
// - `.claude/projects/` —— 会话 transcript(picker 交互也会记录)。
// - `.claude/sessions/` —— 会话状态。
// - `.claude/telemetry/` —— 遥测(断网失败事件缓存)。
// `.claude/settings.json`(env / modelPicker / model / effortLevel 等
// kaya 受管键)**永远不是**运行态 —— 它是配置,字段窗口内出现变化即违规。
const CLAUDE_CONFIG_ALLOWLIST = [
  ".claude/.claude.json",
  ".claude/history.jsonl",
  ".claude/projects/",
  ".claude/sessions/",
  ".claude/telemetry/",
];

// 「**全局默认**模型 / 权限」写入的键(claude;与 codex 同款对待:会话级
// 选择落成全局默认 = 越界写)。只扫**精确配置路径**
// (`CLAUDE_CONFIG_SCAN_PATHS`)里**发生变化**的文件 —— telemetry /
// transcript 等运行态的 .json 合法携带 model 字段,不按扩展名粗扫。
export const CLAUDE_DEFAULT_MODEL_KEYS = [
  '"model"',
  "modelPicker",
  "ANTHROPIC_MODEL",
  "effortLevel",
  "defaultModel",
];

// 「**全局默认**模型 / 权限」写入的键(逐字移植 native_harness.py 的
// _CODEX_MODEL_DEFAULT_KEYS 与 _CODEX_PERMISSION_DEFAULT_KEYS)。
//
// codex 的 model / thinking / permission 必须是**会话级**的:把这些键写进
// 任何配置文件 = 把本次会话的选择落成了全局默认(与默认模型写入同等对待)。
export const CODEX_DEFAULT_MODEL_KEYS = [
  "model =",
  "default_model",
  "defaultModel",
  "model_reasoning_effort",
  "plan_mode_reasoning_effort",
];
export const CODEX_DEFAULT_PERMISSION_KEYS = [
  "approval_policy",
  "approvals_reviewer",
  "sandbox_mode",
  "permission_profile",
  "default_permissions",
];

// opencode 的运行态白名单(Task 6L;逐条来自 native_harness.py 的
// OPENCODE_CONFIG_ALLOWLIST —— 2026-11-06 隔离环境 OpenCode 1.19.5 真机
// 验收的已证明生产者)。两个与 python 子串口径的差异,都是**更严**:
// - 全部锚定到 opencode 自己的目录(python 的 "share/" 等子串会顺带豁免
//   任意含该子串的路径,这里不允许);
// - XDG 数据 / 状态 / 缓存目录(`.local/share|opencode`、
//   `.local/state|opencode`、`.cache|opencode`)按整目录豁免 —— 对应
//   python 白名单里 "share/" / "state/" / "cache/" 子串的真实生产者。
// `opencode.json`(全局默认模型 / provider 配置)**永远不是**运行态 ——
// 字段窗口内出现变化即违规(配置级边界,不宽免整个配置目录)。
const OPENCODE_CONFIG_ALLOWLIST = [
  ".config/opencode/log/",
  ".config/opencode/cache/",
  ".config/opencode/storage/",
  ".config/opencode/data/",
  ".config/opencode/sessions/",
  ".config/opencode/share/",
  ".config/opencode/state/",
  ".local/share/opencode/",
  ".local/state/opencode/",
  ".cache/opencode/",
];

export const CONFIG_ALLOWLISTS = {
  kimi: [...KIMI_CONFIG_ALLOWLIST_DIRS, ...KIMI_CONFIG_ALLOWLIST_FILES],
  codex: CODEX_CONFIG_ALLOWLIST,
  claude: CLAUDE_CONFIG_ALLOWLIST,
  opencode: OPENCODE_CONFIG_ALLOWLIST,
};

const TREE_DEGRADED = Symbol("kaya-evidence-degraded");

function recordScanFailure(error, { disappearingEntry = false } = {}) {
  return !(disappearingEntry && (error?.code === "ENOENT" || error?.code === "ENOTDIR"));
}

async function* walk(root, onFailure) {
  const pending = [root];
  while (pending.length > 0) {
    const current = pending.pop();
    let handle;
    try {
      handle = await opendir(current);
    } catch (error) {
      onFailure(error, { disappearingEntry: current !== root });
      continue;
    }
    try {
      for await (const entry of handle) {
        const path = join(current, entry.name);
        yield path;
        if (entry.isDirectory() && !entry.isSymbolicLink()) pending.push(path);
      }
    } catch (error) {
      onFailure(error);
    }
  }
}

async function hashFile(path, readFileImpl) {
  const buf = await readFileImpl(path);
  return createHash("sha256").update(buf).digest("hex");
}

// kimi_stable_manifest 归一化:JSON 解析失败/非对象 → 回退原始字节哈希
// (与 python 语义一致:归一化只吞 OSError/ValueError)。
// python json.dumps(sort_keys=True) 的递归等价:所有层级的对象键都排序。
function canonicalize(value) {
  if (Array.isArray(value)) return value.map(canonicalize);
  if (value && typeof value === "object") {
    const out = {};
    for (const key of Object.keys(value).sort()) out[key] = canonicalize(value[key]);
    return out;
  }
  return value;
}

async function hashNormalized(path, rel, readFileImpl) {
  if (rel !== KIMI_VOLATILE_PROJECT_REGISTRY) return hashFile(path, readFileImpl);
  let payload;
  try {
    payload = JSON.parse(await readFileImpl(path, "utf8"));
  } catch (error) {
    if (error instanceof SyntaxError) return hashFile(path, readFileImpl);
    throw error;
  }
  const projects = payload?.projects;
  if (projects && typeof projects === "object") {
    for (const entry of Object.values(projects)) {
      if (entry && typeof entry === "object") delete entry.last_opened_at;
    }
  }
  const canonical = JSON.stringify(canonicalize(payload));
  return createHash("sha256").update(Buffer.from(canonical, "utf8")).digest("hex");
}

// 只遍历本运行 HOME;相对路径统一用 "/" 分隔。消失的并发条目可跳过；
// 其它读取失败在非枚举状态中保留，防止漏读被误判为无配置变化。
export async function hashTree(root, { readFile: readFileImpl = readFile } = {}) {
  const result = {};
  let degraded = false;
  const onFailure = (error, options) => {
    if (recordScanFailure(error, options)) degraded = true;
  };
  for await (const path of walk(root, onFailure)) {
    const rel = relative(root, path).split(sep).join("/");
    let st;
    try {
      st = await lstat(path);
    } catch (error) {
      onFailure(error, { disappearingEntry: true });
      continue;
    }
    try {
      if (st.isSymbolicLink()) {
        result[rel] = "symlink-not-followed";
      } else if (st.isFile()) {
        result[rel] = await hashNormalized(path, rel, readFileImpl);
      }
    } catch (error) {
      onFailure(error, { disappearingEntry: true });
    }
  }
  Object.defineProperty(result, TREE_DEGRADED, { value: degraded });
  return result;
}

export function hashTreeDegraded(...trees) {
  return trees.some((tree) => tree?.[TREE_DEGRADED] === true);
}

export function diffTrees(before, after) {
  const diff = [];
  for (const path of Object.keys(before)) {
    if (!(path in after)) diff.push({ path, before: before[path], after: null });
  }
  for (const path of Object.keys(after)) {
    if (!(path in before)) diff.push({ path, before: null, after: after[path] });
    else if (before[path] !== after[path]) diff.push({ path, before: before[path], after: after[path] });
  }
  return diff.sort((a, b) => (a.path < b.path ? -1 : a.path > b.path ? 1 : 0));
}

export function allowlistViolations(agent, diff) {
  const list = CONFIG_ALLOWLISTS[agent];
  if (!list) return diff.map((d) => d.path);
  const violations = [];
  for (const { path } of diff) {
    if (list.some((allowed) => path.startsWith(allowed))) continue;
    violations.push(path);
  }
  return violations;
}

/**
 * **全局默认模型 / 权限写入**:发生变化且落在 agent 配置根里的文本配置
 * (.toml / .json)里出现了「默认键」。
 *
 * 口径与 native_harness.py::codex_default_writes 一致:
 * - 只看**发生变化**的文件(未变化的文件不算「写入」—— `config.toml` 里
 *   本来就写着默认模型,逐字未变时不是写入);
 * - 只扫 agent 配置根(`.codex/`)里的文本配置,二进制状态库不扫;
 * - `kaya-model-catalog.json` 是**模型目录生成物**(内容是模型条目,不是
 *   默认值声明),按原生口径排除。
 *
 * 返回**路径**列表(报告里只有路径与计数,没有配置正文)。
 */
export async function codexDefaultWrites(home, changedPaths, { readFileImpl = readFile } = {}) {
  const hits = [];
  for (const relative of changedPaths) {
    if (typeof relative !== "string" || !relative.startsWith(".codex/")) continue;
    if (relative.endsWith("kaya-model-catalog.json")) continue;
    if (!/\.(toml|json)$/.test(relative)) continue;
    let content;
    try {
      content = await readFileImpl(join(home, relative), "utf8");
    } catch {
      continue; // 读不到(已删除 / 权限)→ 不判定,不算违规
    }
    const text = String(content);
    const hit =
      CODEX_DEFAULT_MODEL_KEYS.some((key) => text.includes(key)) ||
      CODEX_DEFAULT_PERMISSION_KEYS.some((key) => text.includes(key));
    if (hit) hits.push(relative);
  }
  return hits;
}

/**
 * claude 的**全局默认模型 / 权限写入**(Task 6J):发生变化的**精确配置
 * 路径**里出现了「默认键」(把会话级选择落成全局默认的信号 ——
 * `/model` picker 的 Enter 提交就写这里;生产适配器只用 `s`,绝不用
 * Enter)。telemetry / history / transcript 是已登记的**运行态**
 * (白名单内),其 .json 内容合法携带 model 等运行字段(controller run
 * a6f71233f78c 实证 telemetry 的 1p_failed_events.*.json 被扩展名粗扫
 * 误报成 default_write)—— **不按扩展名粗扫**,只扫这两份真实配置;
 * `.claude/backups/.claude.json.backup.*` 是 claude 写配置前的**时间
 * 点副本**(fix round 3 实证),同样不是活动配置 —— 真实默认写入只会
 * 落在活动 `.claude.json` 里并被本扫描检出,备份不能替它背锅也掩盖
 * 不了它(活动文件的变化独立走白名单 + 本扫描双闸)。
 *
 * 与 codexDefaultWrites 同口径:只看**发生变化**的文件;读不到不算。
 * 返回**路径**列表(报告里只有路径与计数,没有配置正文)。
 */
// claude 的文本**配置**文件(精确路径;其余 .claude/** 一律视为运行态
// 或已被白名单边界判违规,不做键级默认扫描)。
const CLAUDE_CONFIG_SCAN_PATHS = [".claude/settings.json", ".claude/.claude.json"];

export async function claudeDefaultWrites(home, changedPaths, { readFileImpl = readFile } = {}) {
  const hits = [];
  for (const relative of changedPaths) {
    if (typeof relative !== "string" || !CLAUDE_CONFIG_SCAN_PATHS.includes(relative)) continue;
    let content;
    try {
      content = await readFileImpl(join(home, relative), "utf8");
    } catch {
      continue; // 读不到(已删除 / 权限)→ 不判定,不算违规
    }
    const text = String(content);
    const hit = CLAUDE_DEFAULT_MODEL_KEYS.some((key) => text.includes(key));
    if (hit) hits.push(relative);
  }
  return hits;
}

// 四条件全真才 proven;任一 null/false/违规 → not_proven。目标不在数据层
// 闭集时 supervisor 直接给 unsupported(零写入),不走本函数。
export function fieldVerdict({ applied, secondUnchanged, freshDefaultUnchanged, violations }) {
  const clean =
    applied === true &&
    secondUnchanged === true &&
    freshDefaultUnchanged === true &&
    Array.isArray(violations) &&
    violations.length === 0;
  return clean ? "proven" : "not_proven";
}
