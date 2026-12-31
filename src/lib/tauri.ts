// 跟 Rust 后端对话的 TS 包装
import { invoke } from "@tauri-apps/api/core";
import { deliverUserInput } from "./userInputDelivery";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { openUrl } from "@tauri-apps/plugin-opener";
import type { SessionMeta } from "./auditTypes";
// 类型-only 导入(编译期擦除):运行时配置的待生效变更类型由队列模块
// 统一定义,wire 包装复用同一形状,避免两处漂移。
import type { RuntimeConfigChanges } from "./agentRuntimeConfig";

/**
 * 识别 Rust 返的 "session_disconnected" 错误(Rust 端 `ensure_alive` 返的字符串)。
 * 用在 writeToShell 的 catch 块里,跟网络错误、超时等区分开。
 * 比 typeof === "string" === "session_disconnected" 直白,但集中放一起方便
 * 改字符串时只动一处。
 */
export function isSessionDisconnectedError(e: unknown): boolean {
  return (
    typeof e === "string"
      ? e === "session_disconnected"
      : e instanceof Error
        ? e.message === "session_disconnected"
        : false
  );
}

export interface AgentLaunchIdentity { attempt_id: string; agent_id: string }
export interface AgentLaunchObservation { state: "observed" | "exited" | "unknown"; generation: string | null }

export function agentLaunchObservation(paneId: string, sessionId: string, agentId: string, attemptId: string) {
  return invoke<AgentLaunchObservation>("agent_launch_observation", { paneId, sessionId, agentId, attemptId });
}

export interface CreateSessionArgs {
  launch?: AgentLaunchIdentity;
  shell?: string;
  cols?: number;
  rows?: number;
  /**
   * Locked root cwd that the LLM `probe_env` should report as the
   * user's working boundary. Propagated to the PTY shell as the
   * `YH_CWD` env var so probe_env's "CWD (locked root)" line is real
   * instead of defaulting to ~/.kaya. When omitted, the
   * Rust side falls back to ~/.kaya.
   */
  cwd?: string;
  /**
   * Round-111: per-tab history isolation. Used as the basename for
   * `~/.kaya/history/<tab_id>.history` (the per-session HISTFILE).
   * Frontend should always pass the active tab's UUID so each tab
   * has its own command history. Also keys the on-disk scrollback
   * log (`~/.kaya/terminal/<tab_id>.log`).
   */
  tab_id?: string;
  /**
   * Snapshot of the `scrollbackPersistence` setting at session
   * creation. Scrollback appends run on the Rust dispatcher thread
   * (the frontend no longer round-trips chunks); Rust starts the
   * session with this value and live toggles arrive via
   * `syncScrollbackPersistence`. Omit → Rust defaults to true.
   */
  scrollback_persistence?: boolean;
}

export interface CreateSessionResult {
  session_id: string;
  reattached?: boolean;
  live_snapshot_id?: string;
}

export type PtyHostMode = "hosted" | "in_process" | "degraded" | "unknown";

export interface PtyHostStatusDto {
  mode: PtyHostMode;
  host_count: number;
  live_sessions: number;
  live_pane_ids: string[];
  live_pane_agents: Record<string, string>;
  degraded_reason?: string;
}

export interface LiveAttachChunk {
  /** base64 编码的原始终端字节（热接回主屏尾部 + vt100 屏态）。 */
  data: string;
  next_offset: number;
  done: boolean;
}

/**
 * Round-105: `data` carries raw PTY bytes, not a lossy UTF-8 string —
 * xterm.js's `Utf8ToUtf32` decoder stores split multi-byte sequences
 * in an `interim` buffer (see node_modules/@xterm/xterm/src/common/input/
 * TextDecoder.ts:122), so a per-chunk `String::from_utf8_lossy` would
 * turn leading bytes of a split codepoint into U+FFFD and lose the
 * original character.
 *
 * M-perf-1(v2.1.10 review 修复):wire 形态从 JSON 数字数组(Rust
 * `Vec<u8>` 经 Tauri 事件序列化,热路径 ~3.5x 膨胀,单个合帧事件可达
 * ~1MB JSON 文本)改为 base64 字符串(1.33x)。前端在路由层统一
 * `atob` 解码成 Uint8Array(见 terminalTabs.ts `toUint8Array`)。
 */
export interface ShellOutputPayload {
  session_id: string;
  /** "stdout" | "error" | "eof" | "agy_query" */
  kind: string;
  /** base64 编码的原始 PTY 字节(M-perf-1 / v2.1.10 起)。 */
  data: string;
  /**
   * Task 6(parser credit,2026-11-12):data 帧的单调序号与原始字节数,
   * 均为十进制字符串;EOF/control 帧不带这两个字段。前端 parser 完成
   * (onParsed)后按精确范围经 shellOutputAck 归还信用。
   */
  seq?: string;
  raw_bytes?: string;
  agy_query?: AgyQueryIdentity;
}

export interface AgyQueryIdentity {
  generation: string;
  query_id: string;
}

/**
 * Task 6:ACK 的一条 contiguous 范围(与 Rust `AckRange` 一致)。
 * 所有数值均为十进制字符串;raw_bytes 必须等于该范围内各帧
 * 原始字节的精确和(Rust 整单原子校验,任一不符释放为零)。
 */
export interface ShellOutputAckRange {
  start_seq: string;
  end_seq: string;
  raw_bytes: string;
}

/**
 * Task 6:前端 parser 按精确范围归还 PTY 输出信用。fire-and-forget
 * 调用方自行 catch;结构性 malformed 由 Rust 返回 Err(零释放),
 * duplicate/stale/旧 consumer 是 Ok 零释放(重连竞争的正常形态)。
 */
export async function shellOutputAck(
  sessionId: string,
  consumerId: string,
  ranges: ShellOutputAckRange[],
): Promise<void> {
  return invoke("shell_output_ack", {
    args: { session_id: sessionId, consumer_id: consumerId, ranges },
  });
}

/**
 * Task 6:consumer 重载/首帧认领:整会话清账、设定当前 consumer。
 * 同 consumer 重复调用幂等;新 consumer 使旧 consumer 的 ACK 失配。
 * 会话不存在是幂等 no-op。
 */
export interface ShellOutputResetReceipt {
  /** reset 持锁时已分配的最大 seq;未知会话为 null(本地 lease 全清)。 */
  reset_watermark: string | null;
}

export async function shellOutputReset(
  sessionId: string,
  consumerId: string,
): Promise<ShellOutputResetReceipt> {
  return invoke("shell_output_reset", {
    args: { session_id: sessionId, consumer_id: consumerId },
  });
}

export async function createShellSession(
  args: CreateSessionArgs = {},
): Promise<CreateSessionResult> {
  return invoke<CreateSessionResult>("create_shell_session", { args });
}

/**
 * Close a PTY session and release its master FD. Singleton exception:
 * `close_shell_session` Rust signature is `session_id: String` (top-level
 * parameter, NOT wrapped in `args`).
 *
 * Wire key: 2026-08-16 复审实证 —— tauri-macros 2.x【默认】把顶层参数
 * wire 键转成 camelCase(`session_id` → `sessionId`),除非 command 显式
 * 标 `rename_all = "snake_case"`。`close_shell_session` 已加该属性,
 * 所以这里发 snake_case `session_id` 才正确(回归锁:
 * `close_shell_session_ipc_tests` 真 IPC 测试)。历史错误注释声称
 * "Tauri 2 does NOT auto-convert case" 与宏源码相悖 —— 那是把
 * 「serde 字段名」与「宏对顶层参数名的转换」混为一谈:struct args 的
 * 字段名由 serde 按原样反序列化(所以 write_to_shell 的
 * `{ session_id, data }` 能工作),而顶层标量参数名要过宏的
 * camelCase/snake_case 规则。
 */
export async function closeShellSession(sessionId: string): Promise<void> {
  return invoke("close_shell_session", { session_id: sessionId });
}

/** 静默解绑托管终端 UI（不杀宿主进程，零 EOF）；顶层 `session_id` 使用 snake_case。 */
export async function detachShellUi(sessionId: string): Promise<void> {
  return invoke("detach_shell_ui", { session_id: sessionId });
}

/** 分块读取热接回快照（base64 字节）；`done === true` 时 Rust 侧自动释放。 */
export async function readLiveAttachSnapshot(
  snapshotId: string,
  offset: number,
): Promise<LiveAttachChunk> {
  return invoke<LiveAttachChunk>("read_live_attach_snapshot", {
    args: { snapshot_id: snapshotId, offset },
  });
}

/** 主动丢弃未消费完的热接回快照（幂等）。 */
export async function discardLiveAttachSnapshot(
  snapshotId: string,
): Promise<void> {
  return invoke("discard_live_attach_snapshot", {
    args: { snapshot_id: snapshotId },
  });
}

/** 查询当前 macOS 托管 PTY 宿主状态（无参 singleton）。 */
export async function ptyHostStatus(): Promise<PtyHostStatusDto> {
  return invoke<PtyHostStatusDto>("pty_host_status");
}

/** 显式结束全部后台托管终端并返回终止会话数（无参 singleton）。 */
export async function ptyHostShutdownAll(): Promise<number> {
  return invoke<number>("pty_host_shutdown_all");
}

/** 降级态手动重试连接 `kaya-pty-host` 并重新登记存活窗格（无参 singleton）。 */
export async function ptyHostRetryConnect(): Promise<PtyHostStatusDto> {
  return invoke<PtyHostStatusDto>("pty_host_retry_connect");
}

/** 查询环境核心身份 —— 给 LLM 的 `probe_env` tool 用,Rust 端独立 command */
export async function probeEnv(): Promise<string> {
  // Singleton exception: `probe_env` Rust signature is `fn probe_env()`
  // (no parameters besides `State` injection). Per CLAUDE.md "Tauri
  // command call shape", no-arg Rust commands take no `args` field on
  // the JS side either — same exception as `get_home_dir` /
  // `llm_new_conversation`. The historical `{ args: {} }` wrapper was
  // dead weight (Rust ignored the empty object) and would break under
  // a future `#[serde(deny_unknown_fields)]` strictness bump.
  return invoke<string>("probe_env");
}

/** 以严格前台身份采样向 PTY 写入。 */
export async function writeToShell(
  sessionId: string,
  data: string,
  manualCancel = false,
  requireShellIdle = false,
  launch?: AgentLaunchIdentity,
): Promise<void> {
  return deliverUserInput(sessionId, data, manualCancel, { requireShellIdle, launch });
}

export type PasteChunk = { id: string; index: number; count: number };
export type TerminalInputIntent = "manual_cancel" | { rawPaste: boolean; pasteChunk?: PasteChunk };

/** 由本地终端输入控件直接发送的交互字节。 */
export function writeTerminalInput(sessionId: string, data: string, intent?: TerminalInputIntent): Promise<void> {
  const paste = typeof intent === "object" ? intent : undefined;
  return deliverUserInput(sessionId, data, intent === "manual_cancel", {
    inputSource: "direct_ui",
    rawPaste: paste?.rawPaste,
    pasteChunk: paste?.pasteChunk,
  });
}

export function writeTerminalReply(sessionId: string, data: string, agyQuery?: AgyQueryIdentity): Promise<void> {
  return deliverUserInput(sessionId, data, false, {
    terminalReport: data.startsWith("\x1b"), inputSource: "xterm_reply", agyQuery,
  });
}

export function writeAgyResume(sessionId: string, data: string, cwd: string): Promise<void> {
  return deliverUserInput(sessionId, data, false, { requireShellIdle: true, agyResumeCwd: cwd });
}

export const SHELL_INPUT_IDLE_TIMEOUT_MS = 4_000;

export async function shellInputIdle(
  tabId: string,
  sessionId: string,
  timeoutMs: number = SHELL_INPUT_IDLE_TIMEOUT_MS,
): Promise<boolean> {
  let timer: ReturnType<typeof setTimeout> | undefined;
  try {
    const invokePromise = invoke<boolean>("shell_input_idle", {
      args: { tab_id: tabId, session_id: sessionId },
    }).then((value) => value === true);
    if (!Number.isFinite(timeoutMs) || timeoutMs <= 0) {
      return await invokePromise;
    }
    const timeoutPromise = new Promise<boolean>((resolve) => {
      timer = setTimeout(() => resolve(false), timeoutMs);
    });
    return await Promise.race([invokePromise, timeoutPromise]);
  } catch {
    return false;
  } finally {
    if (timer !== undefined) clearTimeout(timer);
  }
}

/** 通知后端 PTY 窗口大小变化（vim/htop 需要） */
export async function resizeShell(
  sessionId: string,
  cols: number,
  rows: number,
): Promise<void> {
  return invoke("resize_shell", {
    args: { session_id: sessionId, cols, rows },
  });
}

// Per CLAUDE.md "every `listen()` site must be idempotent" — Tauri's
// `listen()` is async, double-mount in dev (or future StrictMode re-enable)
// would otherwise register two listeners for "shell:output" and duplicate
// xterm output. We use the same singleton pattern as
// `registerLlmEventListener`: the first call installs the handler and caches
// the unlisten fn; subsequent calls return the same cached unlisten fn
// without registering again. The wrapper invokes the latest handler
// passed in (Terminal may pass a fresh closure each mount, but the listener
// is still singular), so the visible behavior is unchanged. Unlisten clears
// the cache so re-mount after unmount registers fresh.
let shellOutputUnlisten: UnlistenFn | null = null;
let shellOutputPromise: Promise<UnlistenFn> | null = null;
let shellOutputHandler: ((p: ShellOutputPayload) => void) | null = null;
export async function onShellOutput(
  handler: (p: ShellOutputPayload) => void,
): Promise<UnlistenFn> {
  shellOutputHandler = handler;
  if (shellOutputUnlisten) return shellOutputUnlisten;
  // 2026-08-18 review 缺陷 #9:包装必须发生在【缓存 promise 内部】
  // (同 registerLlmEventListener 的结构)。旧实现把 wrapped 放在
  // `await shellOutputPromise` 之后创建,并发第二次调用命中
  // `return shellOutputPromise` 拿到的是裸 raw unlisten —— 调用它
  // 拆掉 listener,但缓存里仍留着第一调用者的 wrapped,之后重注册
  // 直接返回死缓存(listener 静默失活且无法恢复)。
  if (!shellOutputPromise) {
    shellOutputPromise = listen<ShellOutputPayload>("shell:output", (e) => {
      if (shellOutputHandler) shellOutputHandler(e.payload);
    }).then((raw) => {
      const wrapped: UnlistenFn = () => {
        if (shellOutputUnlisten === wrapped) {
          shellOutputUnlisten = null;
          shellOutputHandler = null;
        }
        raw();
      };
      shellOutputUnlisten = wrapped;
      // settled 后不再需要 promise 缓存 —— 后续调用走上面的 unlisten
      // 同步缓存;这里(而非 unlisten 里)清空,迟到的并发调用者仍能
      // 拿到已解析的同一个 wrapped。
      shellOutputPromise = null;
      return wrapped;
    });
  }
  return shellOutputPromise;
}

/**
 * Test-only: clear the module-level "shell:output" listener cache.
 * Production callers should not need this — unlisten() clears the cache
 * when the last unlisten runs. Tests use this in `beforeEach` so each
 * test re-installs the listener and `listenMock` is called per test.
 * @internal
 */
export function __resetShellOutputListenerForTests(): void {
  if (shellOutputUnlisten) {
    shellOutputUnlisten();
  }
  shellOutputUnlisten = null;
  shellOutputPromise = null;
  shellOutputHandler = null;
}

/** B 工作流(2026-08-16):Rust interaction watcher 的事件 payload,
 *  照 Task 3 的 TuiInteractionPayload(interaction_watch_tauri.rs)。 */
export interface InteractionMenuOption {
  key: string;
  label: string;
}

/** agent TUI 状态栏解析结果(2026-09-20,Rust AgentUiStatus 镜像):
 *  模型 / thinking 档位 / 权限模式 / context 用量。每段独立可选 ——
 *  缺段即不显示;permission 是规范化小写原文("never ask"/"ask when
 *  needed"/"manual"…,对齐 interaction_watch.rs),展示层 i18n 映射,
 *  未知值原样显示。 */
export interface AgentUiStatus {
  model?: string;
  thinking?: string;
  permission?: string;
  context_pct?: number;
  /** context 明细串(如 "132k/1M"),与 pct 同一来源行。 */
  context_detail?: string;
}

export interface TuiInteractionPayload {
  // coding 模式:union 含 "idle"/"busy"(由 Rust watcher 实时 emit,前端
  // coding 模式消费,不出通知卡片)。"busy" = idle→busy 迁移(2026-08-21,
  // 监控闭环:对方开始/继续处理)。"agent_appeared"/"agent_exited" =
  // 前台 agent 出现/退出迁移(2026-08-21:agent 进程退出回 shell 也要让
  // chat 感知,清 agentTarget 绑定残留)。"status_update"(2026-09-20)=
  // 状态栏解析值变化(模型 / thinking / 权限 / context),只更新卡片
  // 状态行,不动 state/excerpt。
  kind: "waiting" | "resolved" | "idle" | "busy" | "agent_appeared" | "agent_exited" | "status_update";
  tab_id: string;
  agent_id: string;
  excerpt: string;
  /** waiting 时解析出的菜单选项(卡片快捷回答按钮);无菜单/其他 kind 为空。 */
  options: InteractionMenuOption[];
  /** status_update 时携带;其他 kind 缺省(Rust 侧 None 不序列化)。 */
  status?: AgentUiStatus;
}

// 与 onShellOutput 同款三件套单例(CLAUDE.md "every listen() site must be
// idempotent"):App.tsx boot effect 在 dev double-mount / HMR 下重复调用
// 不会注册第二个 "tui:interaction" listener。
let tuiInteractionUnlisten: UnlistenFn | null = null;
let tuiInteractionPromise: Promise<UnlistenFn> | null = null;
let tuiInteractionHandler: ((p: TuiInteractionPayload) => void) | null = null;
export async function onTuiInteraction(
  handler: (p: TuiInteractionPayload) => void,
): Promise<UnlistenFn> {
  tuiInteractionHandler = handler;
  if (tuiInteractionUnlisten) return tuiInteractionUnlisten;
  // 2026-08-18 review 缺陷 #9:与 onShellOutput 同款修复 —— 包装在
  // 缓存 promise 内部,并发调用者共享同一个 wrapped。
  if (!tuiInteractionPromise) {
    tuiInteractionPromise = listen<TuiInteractionPayload>(
      "tui:interaction",
      (e) => {
        if (tuiInteractionHandler) tuiInteractionHandler(e.payload);
      },
    ).then((raw) => {
      const wrapped: UnlistenFn = () => {
        if (tuiInteractionUnlisten === wrapped) {
          tuiInteractionUnlisten = null;
          tuiInteractionHandler = null;
        }
        raw();
      };
      tuiInteractionUnlisten = wrapped;
      tuiInteractionPromise = null;
      return wrapped;
    });
  }
  return tuiInteractionPromise;
}

/**
 * Test-only: clear the module-level "tui:interaction" listener cache.
 * @internal
 */
export function __resetTuiInteractionListenerForTests(): void {
  if (tuiInteractionUnlisten) {
    tuiInteractionUnlisten();
  }
  tuiInteractionUnlisten = null;
  tuiInteractionPromise = null;
  tuiInteractionHandler = null;
}

/** debug 事件 —— Rust emit 的诊断信息，会打在前端 console */
export async function onShellDebug(
  handler: (msg: string) => void,
): Promise<UnlistenFn> {
  return listen<string>("shell:debug", (e) => handler(e.payload));
}

export interface ValidateDirResult {
  exists: boolean;
  is_dir: boolean;
  writable: boolean;
}

/** UI 在用户改 cwd 时调:确认路径存在/是目录/可写 */
export async function validateDir(path: string): Promise<ValidateDirResult> {
  return invoke<ValidateDirResult>("validate_dir", { args: { path } });
}

/** `validate_shell_path` 的失败类别(Rust `ValidateShellPathResult.error`)。 */
export type ShellPathError =
  | "empty"
  | "not_absolute"
  | "not_found"
  | "not_file"
  | "not_executable";

export interface ValidateShellPathResult {
  ok: boolean;
  /** 失败类别;ok=true 时 Rust 不序列化该字段(undefined)。 */
  error?: ShellPathError;
}

/**
 * E38(2026-09-18):Settings → 通用 → Shell 路径的保存前校验。
 * Rust 侧判定:非空 + 绝对路径 + 存在 + 是普通文件 + unix 下带可执行位
 * (Windows 存在且是文件即放行);失败类别见 ShellPathError。
 * 校验不过时前端不写 store、不走重连 —— 否则非法路径会让下一次
 * create_shell_session 失败,tab 静默 Disconnected。
 */
export async function validateShellPath(
  path: string,
): Promise<ValidateShellPathResult> {
  return invoke<ValidateShellPathResult>("validate_shell_path", {
    args: { path },
  });
}

/**
 * W01(2026-09-18,Windows 兼容):boot 调和用 —— 返回 create_shell_session
 * 对给定 shell 配置的实际裁决值(Rust `resolve_session_shell`)。
 * persisted store 的默认 shell 是硬编码 "/bin/zsh"(macOS 语义),
 * Windows 上 PTY 实际走 pwsh/powershell 兜底链;boot 时调用本命令把
 * store 调和到真实值,Settings → 通用 的显示与实际 PTY 自此一致。
 * unix 上非空 requested 恒被采用(返回值 == 入参),不会误改写;
 * blank(空/纯空白)入参返回兜底链具体路径 —— 调用方对 blank store
 * 值应跳过调和(blank = 「用系统默认」的合法语义,勿钉死成具体路径)。
 */
export async function resolveEffectiveShell(shell: string): Promise<string> {
  return invoke<string>("resolve_effective_shell", {
    args: { shell },
  });
}

/** Spec A: 从 Rust 拿 $HOME,前端无法直接读 process.env */
export async function getHomeDir(): Promise<string> {
  return invoke<string>("get_home_dir");
}

// ---- Round-89: terminal scrollback persistence ----------------------------
//
// Each PTY output chunk is appended to `~/.kaya/terminal/<tabId>.log`
// so the xterm display buffer survives app restart. Default ON;
// toggled via Settings → 终端 → "scrollbackPersistence" (round-89
// Task 9). Replay uses a prepared immutable snapshot, then reads bounded
// projected chunks by replay_id and releases the snapshot on done/discard.
//
// The per-chunk append moved INTO Rust (the dispatcher thread in
// `create_shell_session` appends directly — the bytes already exist
// there), eliminating the old frontend round-trip where every chunk
// crossed IPC a second time via an `append_scrollback` command. The
// frontend's remaining roles: pass the creation-time toggle in
// `CreateSessionArgs.scrollback_persistence`, and call
// `syncScrollbackPersistence` when the Settings toggle changes.

/**
 * Notify Rust that the scrollbackPersistence setting changed. Flips
 * the per-session append flag for all LIVE sessions (new sessions
 * get their initial value from CreateSessionArgs). Fire-and-forget
 * from the Settings toggle — a dropped call only means appends keep
 * the old value until the next toggle/session.
 */
export async function syncScrollbackPersistence(
  enabled: boolean,
): Promise<void> {
  return invoke("set_scrollback_persistence", { enabled });
}

export interface PrepareScrollbackReplayResult {
  replay_id: string | null;
  truncated: boolean;
}

export interface ScrollbackChunk {
  data: string;
  next_offset: number;
  done: boolean;
  degraded: boolean;
}

export async function prepareScrollbackReplay(
  tabId: string,
): Promise<PrepareScrollbackReplayResult> {
  return invoke<PrepareScrollbackReplayResult>("prepare_scrollback_replay", {
    args: { tab_id: tabId },
  });
}

export async function readScrollbackChunk(
  replayId: string,
  offset: number,
  rows: number,
  cols: number,
): Promise<ScrollbackChunk> {
  return invoke<ScrollbackChunk>("read_scrollback_chunk", {
    args: { replay_id: replayId, offset, rows, cols },
  });
}

export async function discardScrollbackReplay(replayId: string): Promise<void> {
  return invoke("discard_scrollback_replay", { args: { replay_id: replayId } });
}

/**
 * Delete a tab's scrollback log. Called when the user closes the tab
 * (via TabStrip X button or ⌘W). Idempotent on the Rust side — missing
 * file is not an error.
 */
export async function deleteScrollback(tabId: string): Promise<void> {
  return invoke("delete_scrollback", { args: { tab_id: tabId } });
}

// ---- Round-111: per-tab history persistence ----
//
// Per-tab HISTFILE (~/.kaya/history/<tab_id>.history) lives in
// kaya-core (crates/kaya-core/src/history/io.rs). The 6 Tauri
// commands below are thin wrappers around those pure helpers.
//
// Lifecycle:
//   1. ⌘T creates a new tab → copy_global_to_tab(tab_id) copies
//      ~/.zsh_history as the new tab's starting snapshot.
//   2. Tab close (⌘W) → append_history_to_global(tab_id) merges
//      the tab's commands back to ~/.zsh_history (byte-exact dedup).
//   3. App quit (⌘Q) → App.tsx iterates alive tabs and runs the
//      same merge for each before letting the close proceed.
//
// Wire shape: all use { args: { ... } } with snake_case field names.
// See src/lib/__tests__/history-wrappers.test.ts for tripwires.

export async function readHistory(tabId: string): Promise<string> {
  return invoke<string>("read_history", { args: { tab_id: tabId } });
}

export async function writeHistory(
  tabId: string,
  content: string,
): Promise<void> {
  return invoke("write_history", {
    args: { tab_id: tabId, content },
  });
}

export async function copyGlobalHistoryToTab(tabId: string): Promise<void> {
  return invoke("copy_global_to_tab", { args: { tab_id: tabId } });
}

export async function appendTabHistoryToGlobal(tabId: string): Promise<void> {
  return invoke("append_history_to_global", { args: { tab_id: tabId } });
}

export async function deleteHistory(tabId: string): Promise<void> {
  return invoke("delete_history", { args: { tab_id: tabId } });
}

// Round-113 (2026-07-12): boot-time orphan cleanup. Called once from
// App.tsx's boot IIFE after terminal.tabs[] is rehydrated. Deletes
// every `~/.kaya/history/<id>.history` file whose id is NOT in
// `keepTabIds`. Catches the close → quit race where closeTab ran
// append_history_to_global but the inline delete_history hadn't
// completed before app exit. Returns the count of files deleted (for
// log diagnostics only).
export async function pruneHistoryOrphans(
  keepTabIds: string[],
  preserveTabIds: string[] = [],
): Promise<number> {
  return invoke<number>("prune_history_orphans", {
    args: { keep_tab_ids: keepTabIds, preserve_tab_ids: preserveTabIds },
  });
}

/**
 * Result of validating a tab's persisted cwd against the
 * filesystem. When the directory was deleted between sessions,
 * Rust returns `cwd = $HOME` and `fell_back = true` so the
 * frontend can render a one-line notice in the terminal.
 */
export interface SetTabCwdResult {
  cwd: string;
  fell_back: boolean;
  original_cwd: string;
}

/**
 * Validates `cwd` server-side and returns the final cwd to persist
 * (either the input or `$HOME` as fallback). Called from the
 * Osc7Scanner when zsh emits a new working directory.
 *
 * Task 3 (2026-08-09, terminal_read): `tabId` is back on the wire —
 * round-111 review C13 had dropped it because the command was then a
 * pure validator with no state; it now has a real consumer: when
 * given, the validated cwd is recorded into the TerminalHistoryStore
 * entry for that tab so the LLM terminal_read tool can show per-tab
 * cwd. Omitted by legacy callers (Rust side treats it as a no-op).
 */
export async function setTabCwd(
  cwd: string,
  tabId?: string,
  host?: string,
): Promise<SetTabCwdResult> {
  return invoke<SetTabCwdResult>("set_tab_cwd", {
    args: {
      cwd,
      ...(tabId ? { tab_id: tabId } : {}),
      // 2026-10-04(P2-①):OSC 7 payload 的 host 字段,Rust 侧过
      // osc7_host_acceptable 白名单(空 / localhost / 本机 hostname)。
      ...(host !== undefined ? { host } : {}),
    },
  });
}

// ---- Locale detection ----

/**
 * Boot-time locale detection:Rust `sys-locale` crate 读 OS locale,返回
 * BCP-47 字符串(e.g. "zh-CN" / "en-US" / "ja-JP")。失败返回空串。
 * 前端用 `mapSystemLocale()` 映射到 `"zh-CN" | "en"`。
 *
 * Singleton exception(无 args):Rust 端 `fn detect_system_locale()` 不取参数。
 * 跟 `probeEnv` / `getHomeDir` 同款 — 参见 CLAUDE.md "Tauri command call shape"。
 */
export async function detectSystemLocale(): Promise<string> {
  return invoke<string>("detect_system_locale");
}

// ---- App diagnostic log wrappers ----
//
// Round-126 (2026-07-18): production `.dmg` users have no way to
// capture dev-only WebView `console.log` output. The cursor-not-
// visible bug (post-v1.1.8 reinstall, intermittent) needs diagnostic
// capture from release builds, so we write to a persistent file
// under `~/.kaya/logs/app-YYYY-MM-DD.jsonl`.
//
// Fire-and-forget from the call sites (snapshotCursor etc.). The
// Rust side spawns a blocking thread per write to avoid blocking
// the Tauri IPC main thread, and the file is created with mode
// 0o600 (round-119 history file pattern).
//
// Returns the absolute file path written — the Settings UI "Open
// app log folder" button uses this to know which file/dir to reveal.
// Callers can ignore the return value when they only want the side
// effect of writing the log line.

export type AppLogLevel = "info" | "warn" | "error" | "debug";

export async function appendAppLog(
  tag: string,
  level: AppLogLevel,
  payload: unknown,
): Promise<string> {
  return invoke<string>("app_log_append", {
    args: { tag, level, payload },
  });
}

/**
 * Rotate old app log files. Deletes `app-YYYY-MM-DD.jsonl` files
 * older than `keep_days` from `~/.kaya/logs/`. Returns the count
 * of files removed.
 *
 * Currently invoked from Settings → "Rotate old logs now" (manual).
 * Future round may chain this into append_line with a small sample
 * rate for self-cleaning without manual intervention.
 */
export async function rotateAppLog(keepDays: number): Promise<number> {
  return invoke<number>("app_log_rotate", {
    args: { keep_days: keepDays },
  });
}

// ---- Audit trail wrappers ----

export async function auditAppendEvent(
  sessionId: string,
  event: unknown,
): Promise<void> {
  return invoke("audit_append_event", {
    args: { session_id: sessionId, event },
  });
}

export async function auditListSessions(
  currentSessionId: string,
): Promise<SessionMeta[]> {
  return invoke("audit_list_sessions", {
    args: { current_session_id: currentSessionId },
  });
}

export async function auditReadSession(
  sessionId: string,
): Promise<unknown[]> {
  return invoke("audit_read_session", { args: { session_id: sessionId } });
}

export async function auditWriteReport(
  sessionId: string,
  report: unknown,
): Promise<void> {
  return invoke("audit_write_report", {
    args: { session_id: sessionId, report },
  });
}

// ---- Debug capture wrappers (dev-only) ----
// 与 audit 完全隔离:不同目录(~/.kaya/debug/)、不同命令、
// 不复用 SessionMeta 类型。Debug 是诊断 LLM "实际看到什么" + "实际产出什么"的工具,
// 跟 audit 的"policy gate 决策追溯"是不同关注点。
//
// 写盘路径(2026-06-17 round-3 之后):生产代码不再调 `debug_write_turn` —
// Rust 端的 `llm_commands.rs::write_debug_request` / `write_debug_response`
// + `DebugCaptureResponseGuard` 在 toggle on 时直接写盘,前端不参与。
// 这个 wrapper 仍然存在 —— 留给未来需要主动写 turn 的 tool 用
// (例如 round-2 的 turn-replay 工具),以及作为 wire 形状的 reference。
// UI 端的 list/read/purge 仍然走对应的 Tauri command,见下方。

export interface DebugSessionMeta {
  session_id: string;
  turn_count: number;
  total_bytes: number;
  last_captured_at: number;
}

export interface DebugTurnMeta {
  turn_index: number;
  size_bytes: number;
  captured_at: number;
  has_request: boolean;
  has_response: boolean;
}

export interface DebugPurgeResult {
  sessions_removed: number;
  turns_removed: number;
}

/**
 * 写一个 turn 文件。**生产代码不再调用**(2026-06-17 round-3 之后)——
 * Rust agent loop 直接调内部的 `debug::write_turn_to_dir`。保留这个
 * wrapper 是为未来的 turn-replay / 手动 debug 工具留口子,以及让 wire
 * 格式的 tripwire 仍然有"前端能发"的形状参考。当前 0 调用方。
 */
export async function debugWriteTurn(args: {
  sessionId: string;
  turnIndex: number;
  payload: unknown;
  mergeResponseOnly: boolean;
}): Promise<void> {
  return invoke("debug_write_turn", {
    args: {
      session_id: args.sessionId,
      turn_index: args.turnIndex,
      payload: args.payload,
      merge_response_only: args.mergeResponseOnly,
    },
  });
}

export async function debugListSessions(): Promise<DebugSessionMeta[]> {
  return invoke<DebugSessionMeta[]>("debug_list_sessions", { args: {} });
}

export async function debugListTurns(
  sessionId: string,
): Promise<DebugTurnMeta[]> {
  return invoke<DebugTurnMeta[]>("debug_list_turns", {
    args: { session_id: sessionId },
  });
}

export async function debugReadTurn(
  sessionId: string,
  turnIndex: number,
): Promise<unknown> {
  return invoke("debug_read_turn", {
    args: { session_id: sessionId, turn_index: turnIndex },
  });
}

export async function debugPurgeAll(): Promise<DebugPurgeResult> {
  return invoke<DebugPurgeResult>("debug_purge_all", { args: {} });
}

// ─── Window close-requested intercept (round-76) ─────────────────────────────
//
// 【v2.0.1 更新】⌘W 已不再路由到这里:原生菜单的 Close Window 项
// (自带 ⌘W accelerator → performClose:)已从 menu_tauri.rs 移除,
// ⌘W 只走 WebView keydown(App.tsx 独占,焦点在 shell 关 tab、否则
// 关 app)。close-requested 现在只剩红 X / 系统关闭。
//
// Why this exists (历史背景): on macOS, ⌘W used to trigger
// `NSWindow.performClose:` at the OS level via the menu item, BYPASSING
// the WKWebView's keydown event entirely.  A bubble-phase
// `window.addEventListener("keydown", …)` listener never saw the ⌘W key
// on a real Mac — the native close had already started by the time the
// webview would have received the event.  Chromium / Playwright (Linux
// runner) DOES surface the event to JS, which is why the e2e spec for
// ⌘W passed in browser automation but failed on a real device.
//
// Tauri's window API exposes `onCloseRequested`, which fires from the
// `tauri://close-requested` event — that's the WebView-side hook for the
// same native close intent that NSWindow.performClose: triggers.  Calling
// `event.preventDefault()` from this handler cancels the close.  ⌘Q on
// macOS does NOT route through here (it goes to NSApplication's
// applicationShouldTerminate: handler), so quit-the-app behavior is
// unaffected.
//
// Behavior contract (driven from App.tsx via the handler passed in):
//   - "allow" → don't preventDefault; window proceeds to close.
//   - "intercept" → preventDefault; App.tsx is then responsible for
//     doing whatever the close was meant to do (e.g. closing the active
//     tab instead).
//
// Singleton guard: Tauri fires CloseRequested for BOTH the red X button
// AND ⌘W, so installing twice would double-fire our handler.  We cache
// the unlisten fn (mirroring the pattern in onShellOutput above).
let windowCloseInterceptUnlisten: UnlistenFn | null = null;
// v2.0.1 双弹窗根因修复:注册进行中的 Promise。`onCloseRequested` 是
// async 注册,await 挂起期间上面的 singleton 还没赋值,两个并发
// install(App.tsx effect 因 locale/HMR 重跑)会双双通过 null 检查
// → 重复注册,一次关闭手势触发 N 个 handler → N 个 askConfirm
// (~/.kaya/logs 实证:2026-08-15 一次手势 2 个 handler、08-09 4 个,
// confirmDialog singleton 连环顶替,用户看到"弹两次")。sentinel
// 让并发调用复用同一次注册。
let windowCloseInterceptInstalling: Promise<UnlistenFn> | null = null;

export type WindowCloseDecision = "allow" | "intercept";

// Round-78: Keyboard-vs-X close-source flag.  ⌘W on macOS used to fire
// BOTH a webview keydown event AND a Tauri close-requested (via the
// default "Close Window" menu item bound to ⌘W, which called
// NSWindow.performClose:).  The two paths had to coordinate so we closed
// the active tab instead of the window when ⌘W was pressed, while the
// red X (close button) still closed the window normally.
//
// 【v2.0.1】菜单的 Close Window 项已移除,⌘W 不再产生 native
// close-requested,这套 flag 不再有配对事件 —— 保留作安全网(万一
// 未来 macOS/Tauri 又把 ⌘W 路由回来,行为立即可辨识),但当前它是
// legacy path。logs 实证该 flag 在真机从未命中(native 事件总是
// 抢在 keydown 前),这正是当初移除菜单项的依据。
//
// The flag carries "intent = ⌘W" from the JS keydown side to the
// Tauri close-requested side.  Window's onKey handler calls
// markKeyboardClosePending() before issuing closeTab(); the close-
// requested handler reads isKeyboardClosePending() to decide whether to
// intercept (⌘W) or allow (X click / system close).  Auto-reset after
// 200ms guards against stale-positive if the keydown fires but Tauri
// never emits close-requested for some reason.
let pendingKeyboardClose = false;
let keyboardCloseResetTimer: ReturnType<typeof setTimeout> | null = null;

export function markKeyboardClosePending(): void {
  pendingKeyboardClose = true;
  if (keyboardCloseResetTimer) clearTimeout(keyboardCloseResetTimer);
  keyboardCloseResetTimer = setTimeout(() => {
    pendingKeyboardClose = false;
    keyboardCloseResetTimer = null;
  }, 200);
}

/**
 * Internal helper: clear the keyboard-close flag immediately and cancel
 * its 200ms auto-reset timer. Used by `confirmCloseTab` (after the user
 * resolves the ⌘W confirm — they may want to switch to the X button
 * without the flag interfering) and by `__resetKeyboardClosePendingForTests`
 * (test-only entrypoint). Public surface is the `__reset*ForTests`
 * wrapper below to keep "test reset" discoverable in test files.
 *
 * Exported (not test-only) so production code (`tabCloseConfirm.ts`)
 * can call it. The naming follows the "production helper" convention
 * since this is no longer just a test concern — round-91 race fix.
 */
export function resetKeyboardClosePending(): void {
  if (keyboardCloseResetTimer) {
    clearTimeout(keyboardCloseResetTimer);
    keyboardCloseResetTimer = null;
  }
  pendingKeyboardClose = false;
}

export function isKeyboardClosePending(): boolean {
  return pendingKeyboardClose;
}

/**
 * Test-only: cancel the reset timer and clear the flag immediately.
 * Tests use this in `beforeEach` so the flag's state doesn't leak
 * between tests.
 * @internal
 */
export function __resetKeyboardClosePendingForTests(): void {
  resetKeyboardClosePending();
}

export async function installWindowCloseIntercept(
  handler: () => Promise<WindowCloseDecision> | WindowCloseDecision,
): Promise<UnlistenFn> {
  // Round-76 singleton: first call installs the listener and caches the
  // unlisten fn; subsequent calls return the same wrapper WITHOUT
  // registering again (idempotent — locked by
  // `install is idempotent: second install call does NOT register a
  // new listener` in tauri.closeIntercept.test.ts).
  //
  // The returned wrapper MUST clear the module singleton when unlisten
  // runs (same pattern as `onShellOutput` above). Without this, an App
  // effect that unlistens on cleanup and re-installs on re-run (the
  // window-close-intercept effect depends on `t`, so a locale switch
  // tears it down and rebuilds it) would get the STALE cached unlisten
  // back from the singleton guard — the old handler was already
  // unregistered by cleanup, so the intercept silently dies: red-X /
  // native ⌘W then closes the window with NO confirm dialog and NO
  // `drainBeforeClose` (HISTFILE merge + persist flush). Data-loss
  // class bug, first reachable on boot when LocaleProvider detects a
  // locale different from the initial zh-CN.
  if (windowCloseInterceptUnlisten) {
    return () => {
      const u = windowCloseInterceptUnlisten;
      windowCloseInterceptUnlisten = null;
      u?.();
    };
  }
  // v2.0.1 race fix: 注册在飞时并发 install 复用同一个 Promise,
  // 不再各自注册出孤儿 listener(孤儿永远 unlisten 不掉,是双弹窗
  // 的直接来源)。失败时 finally 清空 sentinel,下次调用可重试。
  if (windowCloseInterceptInstalling) {
    return windowCloseInterceptInstalling;
  }
  const installing = doInstallWindowCloseIntercept(handler);
  windowCloseInterceptInstalling = installing;
  try {
    return await installing;
  } finally {
    windowCloseInterceptInstalling = null;
  }
}

async function doInstallWindowCloseIntercept(
  handler: () => Promise<WindowCloseDecision> | WindowCloseDecision,
): Promise<UnlistenFn> {
  const window = getCurrentWindow();
  const raw = await window.onCloseRequested(async (event) => {
    // Round-91: ⌘W 在焦点不在 shell 时也会走 app close 路径(用户
    // 报告 "聚焦不在 shell 中时, 要能关闭整个 app?")。该路径已经
    // 在 JS 这边弹过 askConfirm 并 resolve=true,然后才调
    // requestAppClose() 触发 Tauri close()。Tauri 这次 close 也会
    // fire close-requested — 我们的 handler 必须知道"用户已经确认
    // 过了",直接 allow,不能再弹一次 confirm。
    if (isAppCloseConfirmed()) {
      // 真关闭后立刻清 flag,避免粘太久污染后续 X 按钮 / ⌘W 路径。
      // 200ms timer 兜底(防止外层异常下没走 resetAppCloseConfirmed),
      // 这里显式 reset 是 fast-path 干净退出。
      resetAppCloseConfirmed();
      return; // "allow" — fall through
    }
    const decision = await handler();
    if (decision === "intercept") {
      // CloseRequestedEvent has preventDefault(); Tauri marks the close as
      // cancelled so the OS / window-manager doesn't tear down the WebView.
      // Optional chain for tests that drive the handler without a mock event.
      event?.preventDefault();
      return;
    }
    // Round-129 (真根因修复 — user-reported "点红 X 确认后 app 不关闭",
    // 历经 round-84 → 122 → 128 三轮): 这里【不】自己调用
    // window.destroy() / window.close()。`@tauri-apps/api` 的
    // `onCloseRequested` wrapper (node_modules/@tauri-apps/api/window.js)
    // 在我们的 handler 返回且未 preventDefault 时, 内部固定执行
    // `await this.destroy()` 完成关闭 — 这是 Tauri 设计好的 allow 路径。
    // 该 invoke 需要 `core:window:allow-destroy` 权限:
    //   - round-84 首次授予 ("X button now closes");
    //   - round-122 (v1.1.8) 误判 "前端 0 调用 destroy" 将其从
    //     capabilities 删除 — 但 wrapper 的内部调用 grep 不到。此后
    //     红 X 确认后的 destroy 被 ACL 静默拒绝, 应用不关闭;
    //   - round-128 误诊为 "dev build default close 不执行", 在此处
    //     显式 destroy() — 同一个被拒命令, rejection 反而中断
    //     handler, 连 wrapper 的 destroy 都到不了 (app_log 2026-07-20
    //     实证: "calling window.destroy()" 后无 resolved)。
    // round-129 恢复 allow-destroy 后, 直接 return 让 wrapper 销毁
    // 窗口即可。window.destroy() 会触发 Destroyed → 最后一个窗口 →
    // RunEvent::ExitRequested(code=None, window_count=0) →
    // src-tauri/src/lib.rs 的 hook 放行 → 进程退出。
    // (同样不要在此 markAppCloseConfirmed — wrapper 的 destroy 不
    // 重新 fire close-requested, 没有递归需要防护。)
    await jsDebug("allow: delegating destroy to Tauri onCloseRequested wrapper");
  });
  const wrapped: UnlistenFn = () => {
    if (windowCloseInterceptUnlisten === wrapped) {
      windowCloseInterceptUnlisten = null;
    }
    // `raw` 是 onCloseRequested 返回的 unlisten;防御性 `?.` 防 mock /
    // 异常实现返回 undefined 时 wrapper 崩溃。
    raw?.();
  };
  windowCloseInterceptUnlisten = wrapped;
  return wrapped;
}

// ——— Round-91: ⌘W → 关闭整个 app 路径 ———
//
// 当 ⌘W 在焦点不在 shell 时(用户在 chat composer 写消息,或者
// focus 留在 body),用户希望"关闭整个 app"。这是 macOS 标准
// ⌘W 行为的延伸:⌘W 关"当前 active thing",shell 区域的 active thing
// 是 active tab,其他区域的 active thing 是 app 本身。
//
// 路径:
//   1. ⌘W 触发 → App.tsx 检测 focus 不在 terminal-overlay
//   2. 弹 askConfirm("确定要关闭 kaya 吗?")
//   3. 用户 resolve(true) → 调 requestAppClose()
//   4. requestAppClose() markAppCloseConfirmed() + getCurrentWindow().destroy()
//      (round-128 起用 destroy — 不重新 fire close-requested, 无递归;
//      round-129 恢复 allow-destroy 权限后该 invoke 真正生效)
//
// 200ms 自动 reset:与 isKeyboardClosePending 同样的护栏,防止
// 上游异常下"已确认"flag 永久粘住。
let appCloseConfirmed = false;
let appCloseResetTimer: ReturnType<typeof setTimeout> | null = null;

export function markAppCloseConfirmed(): void {
  appCloseConfirmed = true;
  if (appCloseResetTimer) clearTimeout(appCloseResetTimer);
  appCloseResetTimer = setTimeout(() => {
    appCloseConfirmed = false;
    appCloseResetTimer = null;
  }, 200);
}

export function isAppCloseConfirmed(): boolean {
  return appCloseConfirmed;
}

/**
 * Internal helper: cancel the reset timer and clear the flag immediately.
 * Used by `installWindowCloseIntercept` after the close-requested short
 * circuit (production path) and by `__resetAppCloseConfirmedForTests`
 * (test-only entrypoint). Public surface is the `__reset*ForTests`
 * wrapper below to keep "test reset" discoverable in test files.
 */
function resetAppCloseConfirmed(): void {
  if (appCloseResetTimer) {
    clearTimeout(appCloseResetTimer);
    appCloseResetTimer = null;
  }
  appCloseConfirmed = false;
}

/**
 * Test-only: cancel the reset timer and clear the flag immediately.
 * Tests use this in `beforeEach` so the flag's state doesn't leak.
 * @internal
 */
export function __resetAppCloseConfirmedForTests(): void {
  resetAppCloseConfirmed();
}

/**
 * Round-91: ⌘W 在非 shell 焦点下走这条路径。
 *
 * 1. markAppCloseConfirmed()  — 防御性保留: destroy() 不会重新 fire
 *    close-requested, 所以严格说不需要 flag; 但保留它可以在未来改回
 *    close() 时避免二次弹窗 (200ms 自动 reset, 无副作用)。
 * 2. getCurrentWindow().destroy() — 直接销毁窗口 (不 fire
 *    onCloseRequested)。需要 `core:window:allow-destroy` 权限 —
 *    round-129 已恢复 (round-122 误删导致此路径同样静默失效,
 *    详见 installWindowCloseIntercept 的 round-129 注释)。
 */
export async function requestAppClose(): Promise<void> {
  markAppCloseConfirmed();
  const window = getCurrentWindow();
  await window.destroy();
}

// Round-119: ⌘Q on macOS bypasses the WebView's onCloseRequested
// handler and fires a Tauri-level `RunEvent::ExitRequested` event
// that the Rust side in `src-tauri/src/lib.rs::run` catches with
// `api.prevent_exit()` + emit("app-exit-requested", ()). The
// WebView-side handler (installed in App.tsx::installAppExitHandler)
// calls `mergeAllAliveTabHistory` and then acks via this command,
// which calls `app.exit(0)`. The second ExitRequested (with
// `code: Some(0)`) is allowed through by the hook and the process
// actually exits.
//
// Wire format: this command takes NO arguments (the {} shape), unlike
// the rest of the `*_impl` family. Tauri treats bare invokes as
// singleton calls; see CLAUDE.md "Tauri command call shape" for the
// six other exceptions to the `{ args: { ... } }` wrapping convention.
export async function appExitAfterMerge(): Promise<void> {
  await invoke("app_exit_after_merge");
}

/**
 * Round-128 diagnostics: JS-side close-path logging that reaches the
 * dev terminal. WebView `console.log` is not always visible in
 * `npm run tauri:dev`, so we route through a Rust `eprintln!` instead.
 */
export async function jsDebug(message: string): Promise<void> {
  await invoke("js_debug", { message });
}

/**
 * Test-only: clear the singleton so the next `installWindowCloseIntercept`
 * call re-registers.  Tests use this in `beforeEach` so each test installs
 * a fresh handler with that test's expectations.
 * @internal
 */
export function __resetWindowCloseInterceptForTests(): void {
  if (windowCloseInterceptUnlisten) {
    windowCloseInterceptUnlisten();
  }
  windowCloseInterceptUnlisten = null;
  // v2.0.1: 注册在飞的 sentinel 也清掉(测试的 onCloseRequested mock
  // 立即 resolve,真实在飞的 install 不会跨 test 泄漏)。
  windowCloseInterceptInstalling = null;
}

// ===== v1.1.7: 外部链接通过 @tauri-apps/plugin-opener 打开 =====

/**
 * v1.1.7 外部链接统一出口。
 *
 * 背景：chat 里 LLM 输出 `<a href="https://...">` 时，react-markdown 默认
 * 渲染一个没有 `target="_blank"` 的 `<a>`，WKWebView 直接 in-place 导航，
 * 整个 kaya WebView 被替换为外部页面 → "全屏覆盖、回不来"的 bug。
 *
 * 修复点：chat 中所有渲染 markdown 的地方（当前仅 `MessageItem.tsx` 的
 * ReactMarkdown 主内容；ToolCallBlock 的 `tc-output` 是预格式化 `<pre>`
 * 不走 markdown,后续如要支持工具输出里的可点链接也走这个 wrapper）：
 * - onClick → `e.preventDefault()` + `openExternalUrl(href)` → macOS 系统默认浏览器打开
 * - 当前 WebView 保持原状，用户可切回 kaya
 *
 * 安全门（防 prompt injection 让模型塞恶意 URI）：
 * - 仅放 `http(s)://` / `mailto:` / `tel:` 四种 scheme
 * - 其它（`javascript:` / `data:` / `file:` / `vbscript:` ...）一律拒绝
 * - 畸形 URL（new URL 抛）一律静默吞掉，不弹错（用户体验优先）
 *
 * URL canonicalization（v1.1.7 hotfix）:
 * - remark-gfm autolink + remark markdown-link parser 都不识别全角 punctuation
 *   作为 URL 终止边界 —— LLM 输出 `(apply：https://pay.weixin.qq.com）`
 *   时,remark 把全角 `）`（U+FF09）吞进 `node.url`,GFM autolink 同样把
 *   ASCII `(` / `[` / `{` / `<` 当 URL 一部分(它们是 GFM 不识别的起始符)
 * - Node URL parser 进一步把 trailing char 塞进 `host`（probe：
 *   `new URL("https://pay.weixin.qq.com）").host === "pay.weixin.qq.com)"`）
 *   即 raw 字符串进 parse 出来的 `host` 也是污染态。
 * - `canonicalizeHttpHref` 反复剥 trailing GFM-noise 字符集 + 重新 parse,
 *   直到 host 不含 right-side 标点。最多 16 轮防死循环。
 *
 * 依赖链：
 * - Rust: `src-tauri/Cargo.toml::tauri-plugin-opener = "2"`（v1.1.7 已装）
 * - Rust 注册: `src-tauri/src/lib.rs:35 ::.plugin(tauri_plugin_opener::init())`
 * - 权限: `src-tauri/capabilities/default.json` 已有 `opener:default`
 *   （自动覆盖 `allow-open-url` + `allow-default-urls` = http/https/mailto/tel）
 * - 前端包: `package.json` 已有 `@tauri-apps/plugin-opener: "^2"`
 *
 * @param rawUrl - `<a href>` 的原始字符串（可能是 LLM 注入的恶意 URI）
 * @returns 是否真正调用了系统浏览器（false = 被 scheme allowlist / 解析失败拒绝）
 */
const ALLOWED_EXTERNAL_SCHEMES = new Set([
  "http:",
  "https:",
  "mailto:",
  "tel:",
]);

// GFM autolink / remark markdown-link parser 不识别为 URL 终止边界的字符集
// (probe3 实证,见 commit msg 链接)。注意:
//   - ASCII 半角 close (`)` `]` `}` `<`) 不在集里 —— GFM 自身已经 trim 这些
//     字符,remark 输出的 href 不会含它们,ReactMarkdown 不会带过来
//   - ASCII 半角 path-合法 char (`>` `,` `;` `:` `!` `?`) **不在集里** —— 它们
//     在 URL spec 里都是合法 path/query 字符(percent-encodable),user 真要写
//     `[a](https://x.com/foo>)` 时 `>` 是合法 path 数据,剥了会改资源。
//     GFM autolink 实际对 `>` 偶尔吞,这种情况下「合法数据 vs noise」边界需要
//     round-trip parse 二次确认 —— 当前实现对 GFM 输出 `>` 不剥,跟现有
//     conservative 倾向一致。
//   - ASCII 半角起始符 (`(` `[` `{`) 入集 —— GFM 视为 URL 一部分不 trim
//   - 全角 close (`）` `〉` `》` `」` `』` `】` `〕`) 必须入集 —— GFM/remark 不会 trim
//   - 全角 open (`（` `【` `〔` `〈` `《` `「` `『`) 入集 —— 同
//   - 全角 sentence punct (。/，/、/；/：/！/？) 入集
//   - 引号 (U+201D / U+2019) 入集
// 实现注意:如果以后把 ASCII `]` 加入 char class,必须 escape(`\]`),否则
// 首个 `]` 会关闭 class,剩余字符变成 loose literal。当前 class 不包含 ASCII close
// `)` / `]` / `}` / `<`,这些由 GFM 自身 trim。
const TRAILING_URL_NOISE_RE =
  /[(\[{（【〔〈《「『］〕〉》」』】）。，、：；！？”’]+$/u;

/**
 * Only strip punctuation from the authority portion of an http(s) URL.
 *
 * The same characters can be legitimate pathname/query data when they occur
 * after `/`, `?`, or `#` (for example `https://example.com/path(`).  The
 * GFM bug this guard fixes is specifically punctuation swallowed into the
 * host, so stripping it from a path would silently change the destination.
 * Opaque schemes such as `mailto:` and `tel:` keep the historical behavior:
 * their trailing punctuation is treated as chat noise.
 */
function shouldStripTrailingUrlNoise(raw: string): boolean {
  const match = raw.match(TRAILING_URL_NOISE_RE);
  if (!match) return false;

  const schemeSeparator = raw.indexOf("://");
  if (schemeSeparator < 0) return true;

  const authorityStart = schemeSeparator + 3;
  const firstPathOrQuery = raw.slice(authorityStart).search(/[\/?#]/);
  const authorityEnd =
    firstPathOrQuery < 0
      ? raw.length
      : authorityStart + firstPathOrQuery;
  const noiseStart = raw.length - match[0].length;
  return noiseStart < authorityEnd;
}

/**
 * Strip trailing GFM/remark-noise 字符(它们被 autolink 吞入但 GFM/remark 不会
 * trim),重新 parse,直到 URL parser 接受 + scheme 路由 + canonicalize。
 *
 * 关键设计 (emp_probe_v117):
 * - round i 试 new URL(cur) —— 失败剥,成功 check raw 末尾 noise
 * - raw 末尾含 noise(在 URL parser 规范化之前) → 先按原始字符串剥离,避免
 *   全角 punctuation 被 URL parser 折叠进 hostname (e.g. `https://x.com）`
 *   可能变成带 ASCII `)` 的 host),parse 看不出来,必须基于 raw 判断
 * - 16 轮不收敛 → 拒绝 (malformed URL)
 * - mailto: / tel: 同样走 strip —— GFM/remark 不会产生 `mailto:a@b)` 这种,
 *   但 LLM 在 markdown link 里直接写 `[mail](mailto:a@b）)` 是完全可能的,
 *   没剥的话 mailto URL 带全角 ）被 macOS Mail 拒/坏 compose。round 同样适用。
 */
function canonicalizeHttpHref(raw: string): string | null {
  let cur = raw;
  for (let i = 0; i < 16; i++) {
    let u: URL;
    try {
      u = new URL(cur);
    } catch {
      // raw 不可 parse —— 通常是 authority 被 trailing noise 污染。
      // 只允许剥已知 noise；不能删除任意 whitespace，否则
      // `https://exa mple.com` 会被拼成另一个合法 host `example.com`。
      const stripped = shouldStripTrailingUrlNoise(cur)
        ? cur.replace(TRAILING_URL_NOISE_RE, "")
        : cur;
      if (stripped === cur || stripped.length === 0) return null;
      cur = stripped;
      continue;
    }
    // raw 末尾含 GFM-noise → 剥,重新 parse(避免 URL parser 把全角 punctuation
    // 折叠进 hostname 后让我们看不见;同时 mailto/tel 带尾随全角 noise
    // 也走同一分支)
    if (shouldStripTrailingUrlNoise(cur)) {
      const stripped = cur.replace(TRAILING_URL_NOISE_RE, "");
      if (stripped === cur || stripped.length === 0) return null;
      cur = stripped;
      continue;
    }
    // v1.1.7 review fix:raw 含 raw whitespace。http(s) percent-encode 是 safe
    // (RFC 3986;`?q=hello world` 这种 search query 会被无声 strip 破坏 user
    // 数据 —— 实测 probe),mailto/tel percent-encode 会让 macOS app reject。
    // 区别处理:http(s) percent-encode,mailto/tel reject silently。
    if (/\s/.test(cur)) {
      const proto = u.protocol.toLowerCase();
      if (proto === "http:" || proto === "https:") {
        const encoded = cur.replace(/\s/g, "%20");
        cur = encoded;
        continue;
      }
      return null;
    }
    // 干净 → canonical URL (mailto/tel 一并支持 — u.toString() 会把 scheme
    // 转小写、host 转 lowercase 等,无需特殊路径)
    return u.toString();
  }
  return null;
}

export async function openExternalUrl(rawUrl: string): Promise<boolean> {
  if (typeof rawUrl !== "string" || rawUrl.length === 0) return false;
  // 1) canonicalize:剥 trailing GFM/remark 噪声 + percent-encode raw whitespace
  //    + 重新 parse + scheme 路由
  const canonical = canonicalizeHttpHref(rawUrl);
  if (!canonical) return false;
  let url: URL;
  try {
    url = new URL(canonical);
  } catch {
    return false;
  }
  if (!ALLOWED_EXTERNAL_SCHEMES.has(url.protocol.toLowerCase())) {
    // javascript: / data: / file: / vbscript: ... 一律不放
    return false;
  }
  // fire-and-forget 语义:即使 opener IPC / 系统默认浏览器启动失败,也不能让
  // 调用方(MessageItem.onClick)收到 rejection。失败返回 false；调用方当前
  // 会保持聊天内容不变,也不会把未验证的 URL 交给 WebView 导航。
  try {
    await openUrl(url.toString());
    return true;
  } catch {
    // The URL has already passed the scheme allowlist, but a failed native
    // opener must not fall back to WebView navigation: that would either be
    // blocked by the current Tauri capabilities or reintroduce in-app remote
    // page behavior.  Report failure to the fire-and-forget caller instead.
    return false;
  }
}

// =====================================================================
// Round-130: yunhouai.com OAuth/订阅接入 — 微信扫码 + 微信支付 wrappers
// 详见 docs/superpowers/specs/2026-07-29-kaya-auth-subscription-design.md
// =====================================================================

import type { EntitlementSnapshot } from "./auth";

// Round-137 review-6 修复:release dev-build(tauri build -c tauri.dev.conf.json)
// 时 import.meta.env.DEV 为 false,前端会错误地走 prod。这里读
// VITE_YUNHOU_ENV(dev conf 通过 beforeBuildCommand 注入)+ DEV fallback。
// 唯一定义处(review round-2 修复):auth.ts 直接 import,不再各写一份。
// export:Settings → 账户 → 高级 显示当前环境(staging / production)。
//
// 2026-07-31 P2-2 修复:去掉 `|| import.meta.env.DEV` fallback。
// 之前 DEV=true(vite dev server)就判 staging,跟 Rust identifier 判定漂移:
// `npm run tauri dev`(裸,prod identifier=Rust staging=false)下前端 STAGING=true,
// token 落 com.kaya.dev.auth 但 boot refresh 读 com.kaya.auth → 重启丢登录。
// 现在单一信号源:dev 流走 vite mode=development,`.env.development`
// 注入 VITE_YUNHOU_ENV=staging;build:staging 走 vite --mode staging,
// `.env.staging` 注入;prod build 不注入。三条路径与 Rust identifier 判定
// (com.kaya.dev → staging / com.kaya → prod)方向硬对齐。
// ⚠ `npm run tauri dev`(裸,非支持流)仍然存在错位:vite mode=development
// 加载 .env.development 让前端 STAGING=true,但 Rust identifier=com.kaya。
// 此模式下 boot log 会显式打印 identifier/staging 供识别,推荐用 `tauri:dev`。
export const STAGING = import.meta.env.VITE_YUNHOU_ENV === "staging";

/** intl 构建由 VITE_YUNHOU_REGION 镜像 Rust identifier 判定;缺省 cn。 */
export const REGION: "cn" | "intl" =
  import.meta.env.VITE_YUNHOU_REGION === "intl" ? "intl" : "cn";

/** 系统浏览器打开账号服务端微信扫码登录页(round-137:不再内嵌 webview)。 */
export async function authStartWechat(): Promise<void> {
  await invoke("auth_start_wechat", {
    args: { staging: STAGING },
  });
}

/** 系统浏览器打开 yhai.dev GitHub 登录页(intl 构建专用)。 */
export async function authStartGithub(): Promise<void> {
  await invoke("auth_start_github", {
    args: { staging: STAGING },
  });
}

/** 系统浏览器打开 yhai.dev Google 登录页(intl 构建专用)。 */
export async function authStartGoogle(): Promise<void> {
  await invoke("auth_start_google", {
    args: { staging: STAGING },
  });
}

/** bridge 页复制令牌后调用,先 refresh 验证 + rotate,再写 keychain。 */
export async function authCompleteCallback(
  accessToken: string,
  refreshToken: string,
  provider?: "auto" | "google" | "github"
): Promise<EntitlementSnapshot> {
  // wire 必须 snake_case —— Rust AuthCompleteCallbackArgs 无 serde rename。
  // round-130 曾发 camelCase,真机 serde 必拒(latent bug,round-137 修)。
  const args = provider
    ? { access_token: accessToken, refresh_token: refreshToken, provider }
    : { access_token: accessToken, refresh_token: refreshToken };
  return await invoke<EntitlementSnapshot>("auth_complete_callback", {
    args,
  });
}

/** 系统浏览器打开收银台。2026-08-19 起经 `/auth/login?next=<encoded
 *  /billing/checkout?…>` 中转:website 服务器对 /billing/checkout 无 SPA
 *  fallback,冷启动直达 404(详见 src-tauri/src/auth_tauri.rs pricing_url)。
 *  带 plan 直达下单(`?plan=<plan>&source=kaya`);不带 plan 只带
 *  `source=kaya`,网站 stash 回跳标记后弹回 `/#pricing` 自选 plan。
 *  支付完成同步:kaya(-intl|-dev)://billing/callback 即时刷新 + focus 补刷 + 1h 后台 refresh。 */
export async function authOpenPricing(plan?: "monthly" | "yearly"): Promise<void> {
  await invoke("auth_open_pricing", {
    args: { plan, staging: STAGING },
  });
}

/** 系统浏览器打开网页版用户中心(订阅管理 / 订单历史,website `/console`)。 */
export async function authOpenConsole(): Promise<void> {
  await invoke("auth_open_console", {
    args: { staging: STAGING },
  });
}

/** 强制重新拉 entitlement。返回最新 snapshot。 */
export async function authCheckEntitlement(): Promise<EntitlementSnapshot> {
  return await invoke<EntitlementSnapshot>("auth_check_entitlement");
}

/** 读当前缓存的 snapshot（不重新拉网络）。 */
export async function authGetSnapshot(): Promise<EntitlementSnapshot | null> {
  return await invoke<EntitlementSnapshot | null>("auth_get_snapshot");
}

/** 登出（清 keychain + 清 Tauri State 缓存）。 */
export async function authLogout(): Promise<void> {
  await invoke("auth_logout");
}

// ---- P1 (2026-08-16): chat 控制 tab 授权(TUI 受控写入)----
//
// 三个 command 的 Rust 签名是顶层参数(非 args struct):
//   control_grant_respond(tab_id, agent_id, pid, allow)
//   control_grant_revoke(tab_id)
//   control_grant_list() -> Vec<ControlGrantInfo>
// 遵循仓库约定显式 snake_case 键。注意:tauri-macros 2.x 默认会把
// 顶层参数 wire 键 rename 成 camelCase(close_shell_session 即因此
// 在生产断掉,见该注释先例),这三个 command 在 Rust 侧以
// `#[tauri::command(rename_all = "snake_case")]` 压住默认行为,
// snake_case wire 约定成立。Task 9 手工 e2e 实测验证。
// Wire 形状锁测试:src/lib/__tests__/tauri-wrappers.test.ts。

export async function controlGrantRespond(
  tabId: string,
  agentId: string,
  pid: number,
  allow: boolean,
): Promise<void> {
  await invoke("control_grant_respond", {
    tab_id: tabId,
    agent_id: agentId,
    pid,
    allow,
  });
}

/** 2026-09-22(spec §6.1):队列派发顺带授权 —— 前端主动请求某 pane 的
 *  terminal_write 授权,Rust 校验前台 agent 后 emit 授权卡事件。
 *  与 controlGrantRespond 同 snake_case wire 约定。
 *  返回三态(2026-09-23 发版 review M-1′):emitted(卡已发出)/
 *  already_pending(同 (tab,pid) 待决中,未重复发卡)/
 *  already_granted(Rust 侧已授权 —— IM/远程批准不经过前端镜像,
 *  调用方应自愈镜像并重走派发,而不是误以为「卡已发出」空等)。 */
export async function controlGrantRequest(tabId: string): Promise<string> {
  return invoke("control_grant_request", { tab_id: tabId });
}

/** coding 模式(2026-08-17):主动查询「此刻哪些 tab 正在等待用户决策」。
 *  事件流是转移触发的,模式开启前/ listener 就绪前已挂着的审批菜单不会
 *  再有新事件 —— 模式打开、app 启动(模式持久化为开)、chat 回合收尾时
 *  调用本函数回填。返回当前命中 waiting 的 payload 清单(已脱敏)。 */
export async function interactionWaitingNow(): Promise<TuiInteractionPayload[]> {
  return invoke<TuiInteractionPayload[]>("interaction_waiting_now");
}

/** idle 回填通道(2026-08-21):主动查询「此刻哪些 tab 空闲(对方跑完了)」。
 *  idle 事件是迁移触发的,LLM 长回合期间入队的 idle 超 5min TTL 被静默
 *  丢弃后永远丢失 —— chat 回合收尾时随 interactionWaitingNow 一起调用
 *  回填,前端按指纹去重(codingMode.ts)防重复汇报。 */
export async function interactionIdleNow(): Promise<TuiInteractionPayload[]> {
  return invoke<TuiInteractionPayload[]>("interaction_idle_now");
}

/** 交互卡片选项点击(2026-08-17):把用户选择的菜单数字键写回 TUI。
 *  Rust 侧复验(tab 存活 / 前台白名单 / 菜单仍在 / 选项合法)全部通过
 *  才写入;返回所选 label。拒绝/失败抛错(前端 toast)。
 *  设计原则:chat 里能完成 TUI 中的一切操作;点击是用户本人的显式
 *  动作(与在终端按键同级),不走 LLM 驾驶授权。 */
export async function interactionAnswer(tabId: string, key: string): Promise<string> {
  return invoke<string>("interaction_answer", { tabId, key });
}

/** chat slash 命令(2026-08-18):`/agents` 列表项(Rust coding_targets)。
 *  后端 tab_id 实为 paneId;waiting 是瞬时标注,写入闸在 agent_command 复验。 */
export interface AgentTarget {
  tab_id: string;
  agent_id: string;
  display_name: string;
  waiting: boolean;
}

/** 列出运行中的协同 agent pane(前台命中 catalog collaborative 白名单)。 */
export async function codingTargets(): Promise<AgentTarget[]> {
  return invoke<AgentTarget[]>("coding_targets");
}

// —— 聊天图片临时落盘(2026-10-02,粘贴图片 P2 / Task 9)——
//
// 发送时 stage:落 `~/.kaya/tmp-images/<chatSessionId>/img_<uuid>.<ext>`
// (0o600 原子写),返回绝对路径,供「发送给 agent」按钮交接;`/new`
// 边界 cleanup 删当次会话目录;boot sweep 清整个根(R6:图片不跨进程
// 存活)。顶层参数 camelCase(tauri-macros 默认映射,与 agents_model_bind
// 同惯例);images 条目字段 snake_case(Rust ImageArgs 无 serde rename,
// 与 llm_chat 的 args.images 同一 wire 形态)。

/** image_attachments_stage 的单图入参(data_base64 为纯 base64,
 *  不含 data: 前缀 —— 与 llmClient.llmChat 剥前缀口径一致)。 */
export interface ImageAttachmentWire {
  mime: string;
  data_base64: string;
}

/** 发送前落盘,返回与入参同序的绝对路径数组。失败 reject —— 调用方
 *  (runAgent)catch 后不带 path 继续发送,不阻断 LLM 回合。 */
export async function imageAttachmentsStage(
  chatSessionId: string,
  images: ImageAttachmentWire[],
): Promise<string[]> {
  return invoke<string[]>("image_attachments_stage", { chatSessionId, images });
}

/** `/new` 边界清理旧会话的临时图片目录(幂等,fire-and-forget)。 */
export async function imageAttachmentsCleanup(
  chatSessionId: string,
): Promise<void> {
  return invoke("image_attachments_cleanup", { chatSessionId });
}

/** boot 清扫:删整个 tmp-images 根(幂等,fire-and-forget)。 */
export async function imageAttachmentsSweep(): Promise<void> {
  return invoke("image_attachments_sweep");
}

/** 运行中 agent 状态栏(2026-09-14):首屏权威三态快照(Rust
 *  agent_status_snapshot)。wire snake_case;tab_id 实为 paneId。 */
export interface AgyStatus {
  session_id: string;
  generation: string | null;
  revision: string;
  state: "idle" | "working" | "waiting" | "done" | "error" | null;
}

export interface AgentStatusEntry {
  tab_id: string;
  agent_id: string;
  display_name: string;
  state: "waiting" | "idle" | "running";
  excerpt: string;
  options: { key: string; label: string }[];
  /** 状态栏解析(2026-09-20):与 status_update 事件同一来源;缺省 = 无信息。 */
  status?: AgentUiStatus;
  /** 仅供本机展示的 OSC 7501 状态，与协作/队列的 state 正交。 */
  agy_status?: AgyStatus;
}

/** 运行中 agent 三态快照(waiting/idle/running),excerpt/options 已脱敏。 */
export async function agentStatusSnapshot(): Promise<AgentStatusEntry[]> {
  return invoke<AgentStatusEntry[]>("agent_status_snapshot");
}

/** 把 /命令 原文写入目标 agent 输入行并回车。Rust 侧 fail-closed 复验
 *  (文本形状 / pane 存活 / 前台协同 agent / **绑定 agentId 身份比对** /
 *  非等待菜单),失败抛带可行动文案的 Error。agentId 是绑定快照里的
 *  agentId,供 Rust 侧比对「该 tab 前台仍是绑定的那个 agent」。 */
export async function agentCommand(
  tabId: string,
  text: string,
  agentId: string,
): Promise<void> {
  return invoke<void>("agent_command", { tabId, text, agentId });
}

// —— 运行中 Agent 实例级运行时配置(2026-10-29,spec §6)——
//
// 顶层参数 camelCase(tauri-macros 默认映射);内层 changes 的字段是
// struct 字段,保持 snake_case —— 与 Rust 的 RuntimeConfigPatch 逐字
// 对齐(model / thinking / permission 都是单词,两种命名同形)。

/** 当前实例的原生能力证据；只含已校验的别名和枚举，不含终端原文。 */
export interface RuntimeCapabilityEvidence {
  model_alias: string;
  available_values: string[];
}

/** 单字段失败(field + 固定错误码 + 可选的结构化能力证据)。 */
export interface RuntimeConfigFieldFailure {
  field: string;
  code: string;
  evidence?: RuntimeCapabilityEvidence;
}

/** 一次执行的逐字段结果 + 观察到的真实状态。 */
export interface RuntimeConfigOutcome {
  /** 已确认生效的字段名。 */
  applied: string[];
  /** 未生效的字段与固定错误码。 */
  failed: RuntimeConfigFieldFailure[];
  /** 执行后观察到的状态栏值(wire snake_case,与 AgentUiStatus 同形)。 */
  status?: AgentUiStatus;
}

/** 某个 tab 当前的前台实例读数(只读;wire snake_case)。 */
export interface AgentRuntimeInstanceInfo {
  tab_id: string;
  /** 当前前台 agent 身份。 */
  agent_id: string;
  /**
   * **实例代号**(不透明字符串,`<pid>:<started_at>`)。
   *
   * 「同一种 agent 的两个实例」在 agent_id 上分辨不出来 —— 前台 Kimi A
   * 退出、另一个 Kimi B 顶上,agent_id 完全一样,但实例已经换了。前端
   * 保存时记下这个代号,后端在**执行前**复核:代号变了 → 旧意图零写入
   * 地作废。前端的 instanceId 只是显示口径,端到端的保护落在后端。
   *
   * **刻意是字符串**:数字形态在真实系统上会溢出 u64 / 超出 JS 安全整数
   * 范围(经 IPC 往返被四舍五入 → 假「实例已换」)。前端只逐字比对。
   */
  generation: string;
}

/**
 * 只读:取某个 tab 当前的前台 agent 身份与实例代号。
 *
 * 零副作用:只采样,不碰 PTY、不按键。
 */
export async function agentRuntimeInstanceGet(
  tabId: string,
): Promise<AgentRuntimeInstanceInfo> {
  return invoke<AgentRuntimeInstanceInfo>("agent_runtime_instance_get", {
    tabId,
  });
}

/**
 * 只读原生探测(Task 6I 桌面验收)的结构化结果(fix round 4)。
 *
 * **预期的探测失败不走异常**:`{ value: null, error: <固定码> }` ——
 * 异常对象跨 IPC / WebDriver 边界会丢码(controller run 9d5c9ee2e623 的
 * 教训)。两个字段恰一非空;value 是闭集 token(含固定 `"unknown"` =
 * 读到真实值但不在闭集),error 是固定错误码(not_proven 语义,调用方
 * 不得猜默认值)。零正文。
 */
export interface NativeFieldProbeOutcome {
  value: string | null;
  error: string | null;
}

/**
 * 只读原生探测(Task 6I / 6J 桌面验收):对指定会话发一次**只读**交互,
 * 读当前字段的**真实**闭集值(这些字段不上状态栏,生产只读投影读不到
 * 会话当前值 —— codex 的 thinking / permission 发 `/status`;claude-code
 * 的 model 重开 `/model` picker 读 ✔ 行,Task 6J)。
 *
 * 窄边界:只在 isolated-test 构建下可用(feature-off 后端固定码拒绝);
 * agent / 字段双闭集(codex: thinking / permission;claude-code: model)。
 * 返回结构化 DTO(`{ value, error }` 恰一非空);预期的探测失败在 DTO 的
 * error 臂(not_proven 语义,调用方不得猜默认值)。
 */
export async function agentRuntimeNativeFieldProbe(
  tabId: string,
  agentId: string,
  field: "thinking" | "permission" | "model",
  expectedGeneration?: string,
): Promise<NativeFieldProbeOutcome> {
  return invoke<NativeFieldProbeOutcome>("agent_runtime_native_field_probe", {
    tabId,
    agentId,
    field,
    ...(expectedGeneration === undefined
      ? {}
      : { expectedGeneration }),
  });
}

/**
 * 只读 runtime idle proof 重签状态(Task 6N fix round 4)的结构化结果。
 *
 * 只含**结构元数据**:present(注册表此刻是否持有 Idle 证明)+ 全局单调
 * 签发序号 sample_seq + 采样年龄。零帧正文、零实例代号 —— 验收链用它等
 * 「探测后按当前帧重签的新证明」(与 dispatch 帧闸同一份证明对象)。
 */
export interface RuntimeIdleProofStatus {
  present: boolean;
  sample_seq: number | null;
  sampled_at_elapsed_ms: number | null;
}

/**
 * 只读查询常驻 watcher 签发的 runtime idle proof 重签状态(Task 6N fix
 * round 4):对指定 pane 回 `{ present, sample_seq, sampled_at_elapsed_ms }`。
 *
 * 窄边界:只在 isolated-test 构建下可用(feature-off 后端固定码拒绝);
 * agent 闭集 codex;只读,不进事件 wire、不落盘。
 */
export async function agentRuntimeIdleProofNow(
  tabId: string,
  agentId: string,
): Promise<RuntimeIdleProofStatus> {
  return invoke<RuntimeIdleProofStatus>("agent_runtime_idle_proof_now", {
    tabId,
    agentId,
  });
}

/**
 * 执行一次实例级运行时配置:改模型 / 思考档位 / Permission。
 *
 * Rust 侧写入前会复验 pane 存活、前台身份、当前画面是否空闲、有没有
 * waiting 菜单、同 pane 有没有别的执行在途 —— 任一不满足就零写入并
 * 返回固定错误码(前端按码分类:not_idle / waiting / busy 保持待生效,
 * instance_changed 作废旧意图)。
 *
 * `expectedGeneration` 是**闸**,不是配置值:调用方保存时看到的实例代号;
 * 与执行时的当前代号不符 → 零写入地作废旧意图(同类型换实例的唯一
 * 端到端保护)。不传 = 不加这道闸(兼容老调用方)。
 */
export async function agentRuntimeConfigApply(
  tabId: string,
  agentId: string,
  changes: RuntimeConfigChanges,
  expectedGeneration?: string,
): Promise<RuntimeConfigOutcome> {
  return invoke<RuntimeConfigOutcome>("agent_runtime_config_apply", {
    tabId,
    agentId,
    changes,
    ...(expectedGeneration === undefined
      ? {}
      : { expectedGeneration }),
  });
}

/** 仅绑定本机用户当前保存 / 重试点击；延迟队列不得使用这个入口。 */
export async function agentRuntimeConfigApplyUser(
  tabId: string,
  agentId: string,
  changes: RuntimeConfigChanges,
  expectedGeneration?: string,
): Promise<RuntimeConfigOutcome> {
  return invoke<RuntimeConfigOutcome>("agent_runtime_config_apply_user", {
    tabId, agentId, changes,
    ...(expectedGeneration === undefined ? {} : { expectedGeneration }),
  });
}

export async function controlGrantRevoke(tabId: string): Promise<void> {
  await invoke("control_grant_revoke", { tab_id: tabId });
}

/** Rust `ControlGrantInfo` 序列化不带 rename,wire 上是 snake_case。 */
export interface ControlGrantInfo {
  tab_id: string;
  agent_id: string;
  pid: number;
  granted_at: number;
}

export async function controlGrantList(): Promise<ControlGrantInfo[]> {
  return invoke("control_grant_list");
}

// P2-F1 (2026-08-17): agent_config edit 授权卡片的回写。
//   agent_config_edit_respond(conversation_id, agent_id, allow, keys)
// 同 control_grant_* 的显式 snake_case wire 约定(Rust 侧以
// `rename_all = "snake_case"` 压住 tauri-macros 的 camelCase 默认)。
// keys = 卡片上展示的、本次批准的顶层键集(round-2:授权绑定键集,
// 不再是 blanket;缺 keys 字段 Rust 侧一律 reject)。
// Wire 形状锁测试:src/lib/__tests__/tauri-wrappers.test.ts。
export async function agentConfigEditRespond(
  conversationId: string,
  agentId: string,
  allow: boolean,
  keys: string[],
): Promise<void> {
  await invoke("agent_config_edit_respond", {
    conversation_id: conversationId,
    agent_id: agentId,
    allow,
    keys,
  });
}

// —— 使用情况统计(2026-09-04,spec: docs/superpowers/specs/2026-09-04-usage-analytics-design.md) ——

/** 单拍心跳。字段刻意最小化,不含任何 PII(身份在 Rust 侧 JWT 里)。 */
export type UsageBeat = {
  client_event_id: string;
  occurred_at: string;
  local_date: string;
  active_seconds: number;
  platform: string;
  app_version: string;
};

/** 聚批上报;失败 reject,调用方(analytics.ts)保留缓冲重试。 */
export async function usageReportBeats(beats: UsageBeat[]): Promise<void> {
  return invoke("usage_report_beats", { args: { beats } });
}

// —— IM 渠道:tab 标题快照(2026-09-06,任务 6) ——

/** `channel_set_tab_titles`:把清洗后的 pane 标题全量快照推给 Rust
 *  (`titles` 是 `[paneId, title]` 二元组数组,wire 上 serde 元组形态
 *  `[["<pane_id>","<title>"], ...]`;key 与 watcher view.tab_id 同一
 *  命名空间 —— v31 起 tab_id 实为 paneId)。Rust 侧整表替换(快照语义
 *  同 channel_sync_tasks),IM 通知 / host 注入文本的 tab 展示名据此取。
 *  无付费门 / 无运行态要求:渠道未运行时 Rust 仅写内存表,直接推即可;
 *  失败由调用方(channelTabTitles.ts)静默吞掉。 */
export async function channelSetTabTitles(
  titles: Array<[string, string]>,
): Promise<void> {
  return invoke<void>("channel_set_tab_titles", { args: { titles } });
}

// —— 任务队列感知底座:git 只读摘要(2026-10-10,spec §4.2-①) ——

/** 任务队列感知底座(2026-10-10,spec §4.2):kaya 自采的 git 只读摘要。
 *  kind:"ok" = 是仓库(branch + 4KB 截断 + Strict scrub 后的摘要);
 *  "not_a_repo" / "unavailable" 是占位,调用方不阻断回合。 */
export type RepoDigestResult =
  | { kind: "ok"; branch: string; digest: string }
  | { kind: "not_a_repo" }
  | { kind: "unavailable" };

export async function taskRepoDigest(paneId: string): Promise<RepoDigestResult> {
  return invoke<RepoDigestResult>("task_repo_digest", { paneId });
}

// —— 项目维度只读 Git 身份探测、worktree 枚举与 URL 归一化(2026-11-30) ——

export interface NormalizedGitRepo {
  repo_key: string;
  repo_name: string;
  display_url: string;
}

export type GitDirIdentity =
  | {
      kind: "git_repo";
      repo_key: string;
      repo_name: string;
      display_url: string;
      top_level: string;
      branch?: string;
    }
  | {
      kind: "local_git";
      top_level: string;
      canonical_dir?: string;
      branch?: string;
    }
  | {
      kind: "directory";
      canonical_dir: string;
    }
  | { kind: "unavailable" };

export interface GitWorktreeEntry {
  path: string;
  branch?: string;
  is_main: boolean;
}

export async function gitProjectResolve(
  paths: string[],
  options?: { force?: boolean },
): Promise<Record<string, GitDirIdentity>> {
  const payload: { paths: string[]; force?: boolean } = options?.force
    ? { paths, force: true }
    : { paths };
  const result = await invoke<Record<string, GitDirIdentity> | undefined>(
    "git_project_resolve",
    payload,
  );
  return result && typeof result === "object" ? result : {};
}

export async function gitProjectWorktrees(
  path: string,
): Promise<GitWorktreeEntry[]> {
  const result = await invoke<GitWorktreeEntry[] | undefined>(
    "git_project_worktrees",
    { path },
  );
  return Array.isArray(result) ? result : [];
}

export async function gitProjectNormalizeUrl(
  raw: string,
): Promise<NormalizedGitRepo> {
  return invoke<NormalizedGitRepo>("git_project_normalize_url", { raw });
}


/** 精确恢复仅本地IPC，不能转发peer/remote。 */
export function llmTurnLifecycleSnapshot(): Promise<import("./turnRecovery").LifecycleSnapshot> {
  return invoke("llm_turn_lifecycle_snapshot");
}
export function llmAttachCurrentTurn(args: import("./turnRecovery").RecoveryTicket): Promise<import("./turnRecovery").TurnRecovery> {
  return invoke("llm_attach_current_turn", { args });
}
export function llmTurnRecover(args: import("./turnRecovery").TurnIdentity): Promise<import("./turnRecovery").TurnRecovery> {
  return invoke("llm_turn_recover", { args });
}

export function llmTurnDetach(args: { process_epoch: string; runtime_turn_id: string; owner_view_id: string }): Promise<void> {
  return invoke("llm_turn_detach", { args });
}
