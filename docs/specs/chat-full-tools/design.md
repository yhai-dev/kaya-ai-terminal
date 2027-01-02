# 卡雅（Kaya）桌面 Chat 全量工具能力与 Codex 原生能力释放设计方案

- **模块标识**：`chat-full-tools`
- **目标分支**：`feat/codex-shell-ability`
- **适用范围**：macOS 桌面端 Chat（`crates/kaya-core/src/chat_runtime/`、`crates/kaya-core/src/llm/`、`crates/kaya-core/src/memory/`、`src-tauri/`、`src/`、`docs/PRIVACY*.md`）

---

## 1. 背景、意图与核心设计原则（Intent & Why）

### 1.1 现状问题与根因
尽管桌面端 Chat 底层已接入系统 `codex app-server`（`CodexRuntimeHost`），且前端已具备权限档位工具栏（`CodexNativeControls.tsx`）与 5 类原生审批弹窗（`CodexNativeApproval.tsx`），但在实际使用中，桌面 Chat 连基本的通用 Shell 与系统诊断能力都无法工作。经代码溯源，根因是**三道历史隔离锁叠加**：

1. **「未绑定预注册项目 ⇒ 静默强制只读沙箱」死锁**：
   - 桌面工作区选择器（`src/components/ChatWorkspacePicker.tsx`、`src-tauri/src/codex_projects.rs`）仅展示提前在 Coordination SQLite 注册且显式向 `codex` 授过权的项目；无此类项目时选择器直接隐藏（返回 `null`），`chatWorkspace` 恒为 `null`。
   - `crates/kaya-core/src/chat_runtime/codex_native_guard.rs` 的 `resolve_effective_native_policy` 规定 `!ctx.has_bound_project_root` 一律强制降级为 `CodexPermissionMode::ReadOnly` + 外层 `LaunchIsolationMode::ReadOnlySeatbelt`（`/usr/bin/sandbox-exec`），无视用户在工具栏选定的 `ask_workspace` / `auto_workspace` / `full_access`；且以单一布尔 `read_only_profile` 混同了「用户主动选定的 `ReadOnly`」与「不可信屏幕后台隔离回合」。
   - 在该只读态下，外层 Seatbelt 封死了本机绝大多数目录读取与工具链执行，`developer_instructions` 禁止 Codex 调用内置 Shell/改文件工具，且 `CODEX_NATIVE_READ_ONLY_HOST_TOOLS` 将卡雅 15 个宿主工具裁剪到仅剩 5 个（连 `run_shell`、`tavily_search`、`task_list` 等一并剥夺）。
2. **常规交互回合与自动化回合退化为禁 `fork` 的 `TemporarySeatbelt`**：
   - 只要回合携带粘贴图片（`!images.is_empty()`）、跨模型交接摘要（`handoff_summary`）、督导上下文（`pre_scoped`）、本机开有 `agy` 终端（`ephemeral_local_agy_block`），或是审批后自动续跑 / 用户配置的定时任务（`host_turn`），系统即路由至临时槽 `TemporarySeatbelt`（内核 `(deny process-fork)` + 协议层 `ShellDenied`），导致对话中途一切 Shell 与子进程能力断崖式失效。
3. **两套存量工具与配置各自受限**：
   - 在 `NativeDirect` 模式下，`CODEX_NATIVE_DROPPED_DYNAMIC_TOOLS` 主动丢弃了卡雅的 `run_shell`；同时 `codex_ecosystem_config.rs` 将 `sandbox_workspace_write` 硬编码为 `network_access = false`、`exclude_slash_tmp = true`、`exclude_tmpdir_env_var = true`，默认关闭外部生态与 `web_search`，`SidecarLaunchPolicy::child_env` 将 `TMPDIR` 放在 `~/.kaya-host/**` 内且未注入桌面登录 Shell `env_snapshot`。
   - 卡雅存量 `RunShellTool`（`crates/kaya-core/src/llm/tools/run_shell.rs` + `policy.rs`）沿用早期「只看元数据、禁读文件内容、8s 硬超时」白名单模型，且 `codex_ecosystem_config::is_protected_host_path` 与 `codex_launch.rs::check_no_domain_overlap` 使用双向包含判定，因 `~/.kaya` / `~/.kaya-host` 位于 `$HOME` 下而把 `$HOME` 本身拒为 `PermissionDenied`。

### 1.2 核心架构原则
1. **权限唯一跟随权限模式 + 卡雅高危业务授权卡**：
   - 完全释放 Chat 中 Codex 的原生能力（内置 Shell、文件读写补丁、联网搜索、子 Agent 协同、`~/.codex` Skills / Agents / MCP / Plugins 生态），不再叠加外层 `sandbox-exec` 枷锁，一切文件系统与命令执行边界直接跟随用户选择的 4 档 `CodexPermissionMode`（`ReadOnly` / `AskWorkspace` / `AutoWorkspace` / `FullAccess`）。
   - 完整保留卡雅自有宿主工具（含桌面权限跟随版 `DesktopShellTool`、Tavily 联网搜索/网页提取、终端读写、Agent 管理与配置优化、任务与定时调度）及卡雅自有业务授权卡（`terminal_write` 终端控制、`agent_config` 配置修改、`schedule_manage` 定时变更）。
   - 赋予整机系统运行状况分析能力：支持随时调用 `ps`、`top`、`pgrep`、`lsof`、`df`、`du`、`vm_stat`、`iostat`、`netstat`、`sysctl` 等工具诊断进程、文件句柄占用与系统资源。
2. **隐私控制收敛至「Chat 输入拦截 + 本地模型安全网关」**：
   - **输入侧**：保留 Chat 发送时的用户输入隐私拦截（前端 `applyUserInputGuard` + 后端 `apply_user_input_guard(..., ScrubLevel::Strict)`）。
   - **出站侧**：所有模型请求与工具返回结果的隐私脱敏统一交给本地模型安全网关（`kaya_gateway`，基于 `crates/kaya-core/src/gateway/action.rs` 字段语境 × 置信度可逆形状保持令牌化），不再用「禁读源码正文 / 仅元数据白名单」阉割工具能力。

---

## 2. 目标、非目标与反目标（Goals / Non-Goals / Anti-Goals）

### 2.1 目标（Goals）
- **G1 · 正交分层的全场景 `NativeDirect`**：桌面交互式 Chat（无论是否选定目录、是否带图/交接/督导/本机存在 `agy`）、审批后自动续跑（`GrantResume`）与用户定时任务（`Scheduled`）统一运行于 `TrustedNativeDirect`，工具栏展示档位与后端生效档位 100% 一致；仅不可信后台屏幕消费回合走 `UntrustedIsolatedSeatbelt`。
- **G2 · 固定默认 `$HOME` 执行目录与彻底解耦 `codex_grants`**：未手动指定工作区时，执行目录固定默认 `$HOME`（记忆与 `/sessions` 作用域保持 `MemoryScope::Unbound`，杜绝 `$HOME` 前缀与子项目记忆碰撞）；工作区选择器常驻可见，彻底解耦 Coordination 的 `codex_grants` 授权/撤权表，支持选择任意合法本地目录。
- **G3 · Codex 原生生态与网络/`/tmp` 全面解禁**：放开 `ReadOnly` / `workspaceWrite` 下的网络访问（`networkAccess: true`）与临时目录（`/tmp`、`$TMPDIR`），放开 `web_search` 与用户 `~/.codex` 外部生态（MCP、Skills、Agents、Plugins），并将 `codex app-server` 的 `TMPDIR` 迁出 `~/.kaya-host/**` 同时透传桌面登录 `env_snapshot`。
- **G4 · 卡雅全量自有工具与整机系统诊断**：所有可信桌面回合完整保留卡雅 15 项宿主工具，新增与 IM/CLI 旧白名单物理隔离的桌面 `DesktopShellTool`（wire 名 `kaya_tool__run_shell`）与 `ListDirAccessPolicy::DesktopNative`，确保在全部 4 档（含 `ReadOnly`）及非原生 `ResponsesToChat` 适配模型下稳定支持整机进程/文件占用/资源占用分析。
- **G5 · 网关强制路由与宿主控制面分层保护**：
  - **进程与配置层（对 `codex app-server` 全程强约束）**：严格锁定 `model_provider = "kaya_gateway"`（启动期不可变 `-c` 参数 + `verify_native_effective_config` 双检，严禁外部配置/子 Agent 篡改直连公网绕过网关脱敏），过滤外部 MCP 对 `KAYA_CODEX_GATEWAY_TOKEN` 的引用；
  - **OS / 工具层（对卡雅宿主工具与工作区根选择强约束）**：以单一权威路径清单 `is_protected_host_control_path` 在 OS Seatbelt 尾部 `deny` 与路径守卫层硬拦截 `~/.kaya-host/**` 与 `~/.kaya/{codex,gateway,auth,vault-locks,agent-runtimes,agents.d,proxy.json,proxy.pending.json,proxy.lock,agent-overrides.json}/**`；
  - **物理边界说明**：因 macOS 内核禁止嵌套 `sandbox-exec` 且 Codex v0.169.0 `SandboxWorkspaceWrite` schema 不提供子路径 `deny/exclude` 字段，`codex app-server` 在 `NativeDirect` 下不额外包裹外层 Seatbelt——其内置 `commandExecution` / `fileChange` 在用户授权的 `writableRoots`（默认 `$HOME`）或 `FullAccess` 内拥有与终端直跑 `codex` 同等的 OS 文件权限，路由与出站隐私由不可变 `-c` 网关锁与 `kaya_gateway` 统一保障。

### 2.2 非目标（Non-Goals）
- **NG1**：不修改 IM 渠道（`crates/kaya-core/src/channels/inbound.rs`）与无头 CLI（`crates/kaya-cli`）现有的 `RunShellTool`、`ListDirTool`（`LegacySandbox`）及双栈 `policy.rs` / `runShellPolicy.ts` 规则——零跨端回归。
- **NG2**：不放宽消费不可信终端屏幕的无人值守后台回合——`read_only_report == true`、任务队列 perceive/reflect（`!queue_item_ids.is_empty()`）、watcher `interaction_notice.is_some()`、设置页内联配置探针（`inline_optimize_attempt_id.is_some()`）以及 `DomainLane::Supervisor` 统一 fail-closed 归入 `UntrustedIsolated`。
- **NG3**：不扩展非 macOS Apple Silicon 平台的 `codex app-server` 桌面宿主运行支持（但所有新增跨平台 IPC 命令必须提供 `#[cfg(not(target_os = "macos"))]` 编译桩以确保 Ubuntu CI `lint-rust` 绿灯）。

### 2.3 反目标（Anti-Goals）
- **AG1（严禁绕过隐私网关）**：绝不允许 `~/.codex/config.toml`、Skill 或子 Agent 配置覆盖 `model_provider`、`base_url`、`openai_base_url`、`chatgpt_base_url` 或 `auth`。
- **AG2（严禁 UI 假状态或定时静默越权）**：绝不允许前端权限下拉框显示 `AskWorkspace` 而后端静默降级为不可用只读，也绝不允许处于 `AskWorkspace`（写前需确认）的会话在无人值守定时任务触发时静默提权为全 `$HOME` 免确认可写。
- **AG3（严禁用自研 Bash 正则充当安全边界）**：绝不在 `DesktopShellTool` 中编写启发式 Bash 语法/正则解析器判断命令是否只读或越界，一律采用操作系统内核级 Seatbelt 轮廓或显式 `NativeInteractionBroker` 审批作为闭式机制。

---

## 3. 架构方案对比与选型结论（Approaches）

| 维度 | 方案 A（已选定）：全场景 `NativeDirect` + 卡雅全量宿主工具（含桌面独立 `DesktopShellTool`） | 方案 B：全场景 `NativeDirect` + 卡雅非重叠工具，下线桌面 `kaya_tool__run_shell` | 方案 C：弱化 Codex 原生工具，由卡雅 Rust 侧自建全套读写/搜索/执行工具 |
|---|---|---|---|
| **Codex 原生能力** | 100% 释放（内置 Shell、`apply_patch`、子 Agent、WebSearch、MCP/Skills） | 100% 释放 | 被架空，丢失原生补丁、子 Agent 与生态 |
| **整机系统诊断（含 `ReadOnly` 档）** | 宿主 `DesktopShellTool` 可精确放行 `ps`/`top`/`lsof`/`vm_stat`/`netstat` 所需的 `process-info*` / `sysctl-read` 且内核级禁写盘 | 受限于 Codex 二进制内置 `readOnly` 沙箱，部分跨进程诊断命令可能被内核拒绝 | 完全自控，但开发维护成本极高 |
| **第三方模型（`ResponsesToChat` 适配）兼容性** | 非 OpenAI 原生模型可通过标准 function tool `kaya_tool__run_shell` + `tavily_*` 获得完整 Shell 与联网能力 | 部分第三方模型无法触发 Codex 私有内置工具，退化为无 Shell 可用 | 全模型一致 |
| **对 IM/CLI 存量双栈 `policy.rs` 的影响** | 物理隔离（新增 `desktop_shell.rs` 与 `ListDirAccessPolicy::DesktopNative`，不动 `policy.rs` / `runShellPolicy.ts`） | 无需改动 | 改动面极大 |
| **权衡代价** | 模型同时可见内置 Shell 与 `kaya_tool__run_shell`，需在 `developer_instructions` 明确主次分工 | 非原生模型与 `ReadOnly` 系统诊断存在能力盲区 | 与「完全释放 Codex 能力」背道而驰 |

**用户已拍板定案**：采用 **方案 A**；默认工作目录固定 `$HOME`；定时任务（Schedules）一并放开到 `NativeDirect`；彻底解耦 Coordination `codex_grants`。

---

## 4. 脊柱契约与核心技术架构（Spine Contracts & Technical Architecture）

```mermaid
flowchart LR
    U["用户输入 / 审批续跑 / 定时任务"] --> IG["输入隐私拦截\nuserInputGuard (Strict)"]
    IG --> CLS["DesktopTurnClass 唯一分类器\n& DesktopWorkspaceTarget 解析"]
    CLS --> CH["CodexRuntimeHost\nTrustIsolationTier × CodexPermissionMode"]
    CH -->|"内置工具: commandExecution / fileChange /\nwebSearch / collabAgent / MCP / Skills"| APP["系统 codex app-server\n(NativeDirect + 登录 PATH + 外部 TMPDIR)"]
    CH -->|"卡雅宿主工具: kaya_tool__*\n(DesktopShellTool / ListDir / Tavily / Terminal / Agent / Task)"| KT["Kaya Desktop ToolRegistry\n+ DesktopShellSessionContext"]
    APP <-->|"按档位触发审批"| BRK["NativeInteractionBroker\n& 卡雅自有业务授权卡"]
    KT <-->|"AskWorkspace 审批(不跨锁) / 业务授权"| BRK
    APP -->|"强制锁定 model_provider = kaya_gateway"| GW["本地模型安全网关 (kaya_gateway)\n字段语境可逆令牌化脱敏"]
    GW --> UP["上游模型 Provider / 云猴内置网关"]
```

### 4.1 强类型回合分类与正交权限策略契约（解决 `[C1]`）

1. **唯一闭式强类型回合分类枚举 `DesktopTurnClass`**（`crates/kaya-core/src/chat_runtime/codex_interaction.rs`）：
   - **Wire 侧增量字段（向后兼容）**：在 `ChatArgs`（`src-tauri/src/llm_commands.rs`）与 `ChatArgs.options` 旁新增 `#[serde(default)] pub turn_kind: Option<DesktopTurnKind>`，其中 `DesktopTurnKind` 闭集为 `#[serde(rename_all = "snake_case")] enum DesktopTurnKind { InteractiveUser, GrantResume, Scheduled, UntrustedIsolated }`。
   - **单一闭式解析函数 `resolve_desktop_turn_class(...) -> DesktopTurnClass`**（fail-closed）：
     - 凡命中以下任一条件，无条件归一为 `DesktopTurnClass::UntrustedIsolated`：
       - `read_only_report == true`
       - `!queue_item_ids.is_empty()`（任务队列 perceive / reflect）
       - `inline_optimize_attempt_id.is_some()`（设置页内联分析）
       - `interaction_notice.is_some()`（终端 watcher 交互提示）
       - `turn_kind == Some(DesktopTurnKind::UntrustedIsolated)`
       - `host_turn == true` 且 `turn_kind` 缺省或非 `Some(GrantResume | Scheduled)`（兼容旧前端未传 `turn_kind` 的全部 `host_turn`，fail-closed 零越权！）
       - 非 `"main"` 窗口发起的 `GrantResume` / `Scheduled` 请求
     - 否则：`Some(GrantResume)` → `DesktopTurnClass::GrantResume`；`Some(Scheduled)` → `DesktopTurnClass::Scheduled`；`host_turn == false` → `DesktopTurnClass::InteractiveUser`。

2. **拆分正交策略维度（废除混用的单布尔 `read_only_profile`）**（`crates/kaya-core/src/chat_runtime/codex_native_guard.rs`）：
   - `EffectiveNativePolicy` 拆分为三个正交字段：
     ```rust
     #[derive(Clone, Copy, Debug, PartialEq, Eq)]
     pub enum TrustIsolationTier {
         /// 桌面可信交互、审批续跑、用户定时任务：走 NativeDirect，全工具、联网、外部生态与跨机观察均按档位放开。
         TrustedNativeDirect,
         /// 不可信后台屏幕消费（UntrustedIsolated）、Supervisor、冻结样本或 native 未启用：走 Seatbelt 强隔离。
         UntrustedIsolatedSeatbelt,
     }

     pub struct EffectiveNativePolicy {
         pub trust_tier: TrustIsolationTier,
         pub effective_permission_mode: CodexPermissionMode,
         /// 无人值守非阻塞标志（仅 Scheduled 为 true）。
         pub unattended_no_prompt: bool,
         pub effective_allow_external_ecosystem: bool,
         pub isolation_mode: LaunchIsolationMode,
         pub native_protocol: bool,
     }
     ```
   - **单一校验与清洗契约**：
     - **`UntrustedIsolatedSeatbelt`**：入口 `validate_desktop_native_preferences` 与 `validate_codex_turn_native_origin` **主动将前端透传的权限与 `allow_external_ecosystem` 清洗降级为默认 `ReadOnly + allow_external_ecosystem = false`**（绝不因为前端默认值 `codexAllowExternalEcosystem = true` 而对后台汇报/队列报错 `codex_runtime:permission_denied`！）；且强制 `web_search = "disabled"`、`mcp_servers/plugins/marketplaces = {}`、切断 `remote_bridge`、跳过 `~/.codex/skills`、锁 `ListDirAccessPolicy::LegacySandbox`。
     - **`TrustedNativeDirect`（`"main"` 窗口的 `InteractiveUser` / `GrantResume` / `Scheduled`）**：允许携带用户选定的 4 档 `CodexPermissionMode` 与 `allow_external_ecosystem`；放开 `web_search`、外部生态、`~/.codex/skills` 与跨机 `remote_bridge`（在 `codex_host.rs` 中将 `arguments_target_remote` / `scope_block_remote_bridge` 与 `~/.codex/skills` 跳过门控改为仅针对 `trust_tier == UntrustedIsolatedSeatbelt` 生效！）。
     - **解除 `NativeDirect` 非空可写根硬崩溃**：`assert_launch_isolation_invariant`、`native_cli_override_args`、`spawn_command`、`verify_native_effective_config` 在 `trust_tier == TrustedNativeDirect` 且 `effective_permission_mode == ReadOnly` 时合法允许 `authorized_writable_roots = []`、允许 `web_search != "disabled"` 且允许合并外部生态。

3. **4 档权限模式 ×（交互 / 定时无人值守）协议矩阵**（精确对齐冻结 `tests/fixtures/codex-app-server/v0.169.0/schema/v2/{ThreadStartParams,TurnStartParams,ThreadStartResponse}.json`）：

   | `CodexPermissionMode` | `unattended_no_prompt` | `thread/start` `(sandbox, approvalPolicy)` | `turn/start` `sandboxPolicy` | 说明 |
   |---|---|---|---|---|
   | `ReadOnly` | `false`（交互/续跑） | `("read-only", "on-request")` | `{"type": "readOnly", "networkAccess": true}` | 可读全机与系统诊断、联网只读检索；Plan 提问/MCP 询问/`on-request` 升级正常弹 `CodexNativeApproval` |
   | `ReadOnly` | `true`（定时） | `("read-only", "never")` | `{"type": "readOnly", "networkAccess": true}` | 无人值守全系统只读巡检，不阻塞弹窗 |
   | `AskWorkspace`（默认） | `false`（交互/续跑） | `("workspace-write", "on-request")` | `{"type": "workspaceWrite", "writableRoots": [effective_cwd], "networkAccess": true, "excludeSlashTmp": false, "excludeTmpdirEnvVar": false}` | 当前目录（默认 `$HOME`）、`/tmp` 与网络直通，越权或写命令按需弹 `CodexNativeApproval` |
   | `AskWorkspace` | `true`（定时，未显式单任务提权） | `("read-only", "never")` | `{"type": "readOnly", "networkAccess": true}` | **Fail-closed 反越权（遵守 AG2）**：会话处于「写前需确认」时无人值守定时任务绝不静默写盘，自动以只读模式安全巡检；用户需定时写盘时将档位设为 `AutoWorkspace` / `FullAccess`（或单任务显式覆写） |
   | `AutoWorkspace` | `false` / `true` | `("workspace-write", "never")` | 同上 `workspaceWrite`（`networkAccess: true`、放开 `/tmp` 与 `$TMPDIR`） | 当前工作目录、`/tmp` 与网络免确认自动执行 |
   | `FullAccess` | `false` / `true` | `("danger-full-access", "never")` | `{"type": "dangerFullAccess"}` | 全机读写、系统命令与网络免确认自动执行 |

   - `native_thread_options(mode, iso, unattended)`、`native_turn_sandbox_policy(mode, iso, unattended, roots)` 与 `verify_thread_sandbox_response` 统一消费该矩阵；
   - `codex_host.rs:6822` 删除 `ReadOnly` 一刀切静默 `decline_response()`，改为仅对 `trust_tier == UntrustedIsolatedSeatbelt` 或 `unattended_no_prompt == true` 自动返回 `decline_response()`，交互式 `TrustedNativeDirect + ReadOnly` 全部 5 类 `NativeInteractionRequest` 均正常送达 `NativeInteractionBroker`；
   - 无审批卡的变更型卡雅宿主工具（`agent_manage`、`task_queue`、`task_list`）注入有效 `CodexPermissionMode`：在 `ReadOnly`（含 `Scheduled + AskWorkspace` 降级只读态）下仅允许只读查询子动作，任何变更子动作统一返回 `ToolError::Denied { stage: DeniedStage::Policy, reason }`；带显式卡雅授权卡的工具（`terminal_write`、`agent_config`、`schedule_manage`）在交互式 `ReadOnly` 下保持暴露并经授权卡确认（`unattended_no_prompt == true` 且只读时无头拒绝写入）。

4. **持久线程语义**：
   - `TrustedNativeDirect` 下的普通交互、粘贴图片（`!images.is_empty()`）、跨模型交接（`handoff_summary`）、督导上下文（`pre_scoped`）与 `GrantResume` 统一复用当前对话的**持久 `NativeDirect` 线程**（`ephemeral: false`，不触发 `RerouteToTemporary` 也不拆除 sidecar）；
   - 仅当本回合注入本机 `agy` 态势块（`ephemeral_local_agy_block`）时，保持 `ephemeral: true` 线程并禁止向 IM 镜像 / 远程 SPA 外扇（仍运行于 `TrustedNativeDirect`，不断工具能力）。

---

### 4.2 强类型工作区目标、解耦 `codex_grants` 与前后向兼容契约（解决 `[C2]`）

1. **单一权威强类型 `DesktopWorkspaceTarget`**（`crates/kaya-core/src/chat_runtime/codex_workspace_target.rs` 或 `codex_native_guard.rs`）：
   ```rust
   #[derive(Clone, Debug, PartialEq, Eq)]
   pub struct WorkspaceDirectoryPermit {
       pub canonical_root: PathBuf,
       pub directory_id: String,
   }

   #[derive(Clone, Debug, PartialEq, Eq)]
   pub enum DesktopWorkspaceTarget {
       /// 用户未手动选择目录：执行 cwd 固定为规范化 $HOME，记忆与 /sessions 作用域为 Unbound。
       DefaultHome { canonical_home: PathBuf },
       /// 用户手动选定任意合法本地目录：执行 cwd 与记忆作用域均绑定该目录。
       SelectedDirectory(WorkspaceDirectoryPermit),
   }
   ```
   - 提供唯一派生方法：
     - `effective_cwd(&self) -> &Path`：`DefaultHome => canonical_home`，`SelectedDirectory => canonical_root`；
     - `writable_roots(&self, writable: bool) -> Vec<PathBuf>`：`writable == true => vec![self.effective_cwd().to_path_buf()]`，`false => vec![]`；
     - `memory_scope(&self) -> MemoryScope`：`DefaultHome => MemoryScope::Unbound`，`SelectedDirectory => normalize_scope(&MemoryScope::Project(canonical_root))`；
   - **彻底绕开 `CallerScope` 注册表硬门禁**：桌面 Chat 路径（`llm_commands.rs`、`codex_projects.rs`、`codex_host.rs`）不再调用 `CallerScope::from_cwd_with_access(..., Enforced(ProjectRegistry))`、不再依赖 `ProjectHandoffPermit` 或 `~/.kaya-host/codex-grants/`，直接由 `DesktopWorkspaceTarget` 签发 `MemoryThreadProof`（携带 `effective_cwd` 与 `memory_scope`）。
   - **彻底分离 `SystemCodexHome` 的 `effective_cwd` 与 `memory_project_root`**：`SystemCodexHome` 与 `SystemMemoryPolicy::Shared` 分别携带 `effective_cwd: PathBuf` 与 `memory_scope: MemoryScope`；`SidecarLaunchPolicy::assemble` 在 `TrustedNativeDirect` 下恒以 `effective_cwd` 作为 `thread_cwd`，绝不再在 `project_root == None` 时回退为 `~/.kaya`（`kaya_root`）。
   - **移除 `retire_revoked_project_homes` 对桌面 Chat 工作区的驱逐**：在 Coordination 中撤销 `codex` 项目授权不再驱逐或阻断桌面 Chat 中对同一目录的使用。

2. **Expand-Contract 线级前后向兼容契约**：
   - **DTO `ChatProject` / `ChatWorkspace`**：
     - `src-tauri/src/codex_projects.rs` 中 `ChatProject` 将 `project_id`、`revision`、`grant_revision` 升级为 `#[serde(default, skip_serializing_if = "Option::is_none")] pub project_id: Option<String>`（同上 `revision`、`grant_revision`），保留 `#[serde(default)] pub directory_id: String` 与 `pub canonical_root: String`。
     - 旧前端/老 `localStorage` 携带 5 字段的 `ChatProject` 反序列化完全兼容；新任意目录项仅携带 `{ canonical_root, directory_id }` 亦合法反序列化。
     - 前端 `ChatWorkspacePicker.tsx` 的 `workspaceKey` 与 `store.ts` rehydrate 唯一按 `(canonical_root, directory_id)` 判等（不再拼入已废弃的 `project_id` / `revision` / `grant_revision`），老用户升级后零 `workspaceUnavailable` 失配。
   - **存量磁盘会话 `CodexThreadLink` 恢复兼容**（`crates/kaya-core/src/llm/conversation.rs`、`codex_host.rs::matches_saved_thread`）：
     - 放宽 `matches_saved_thread` 对旧盘记录的兼容性：① 磁盘 `CodexThreadLink` 若携带旧字段 `project_revision: Some(_)` 而当前 `WorkspaceDirectoryPermit` 为 `None`，只要 `canonical_root` 与 `directory_id`（及 `memory_scope` / `erasure_epoch`）一致即判定匹配，不因撤掉 `project_revision` 导致老会话报 `session_unavailable`；② 对历史 `MemoryScope::Unbound` 会话，兼容其旧指纹中 `cwd == ~/.kaya`（`kaya_root`）向新 `cwd == $HOME` 的平滑迁移（首次匹配时命中兼容指纹即可恢复线程）。
   - **新增原生目录选择 IPC `chat_pick_workspace_directory`**：
     - **精确签名**：`#[tauri::command] pub(crate) async fn chat_pick_workspace_directory<R: tauri::Runtime>(window: tauri::WebviewWindow<R>, app: tauri::AppHandle<R>) -> Result<Option<ChatProject>, String>`
     - **权限与返回码契约**：非 `"main"` 窗口直接返回 `Err("codex_runtime:permission_denied")`; 用户取消对话框返回 `Ok(None)`；选定目录规范化后若命中 `is_forbidden_workspace_root` 返回 `Err("codex_runtime:workspace_forbidden")`；合法目录计算 `directory_id` 后返回 `Ok(Some(ChatProject { canonical_root, directory_id, project_id: None, revision: None, grant_revision: None }))`。
     - **零新增依赖 + 主线程安全 + 跨平台编译桩**：macOS 侧通过 `app.run_on_main_thread` 调用工作区已有依赖 `objc2` + `objc2-app-kit` 的 `NSOpenPanel`（`canChooseDirectories = true`, `canChooseFiles = false`, `allowsMultipleSelection = false`）并经 `tokio::sync::oneshot` 回传路径——零新 crate、零 `Cargo.lock` 漂移、严守 `src-tauri/capabilities/` 5 条 tripwire 与禁止 `tauri-plugin-dialog` tripwire；`#[cfg(not(target_os = "macos"))]` 分支返回 `Err("codex_runtime:platform_unsupported".into())` 保证 Ubuntu CI 编译绿灯。

---

### 4.3 宿主控制面唯一保护清单、环境变量透传与 `ListDirTool` 分片（解决 `[C4]`）

1. **宿主控制面唯一权威保护路径**（`crates/kaya-core/src/chat_runtime/codex_ecosystem_config.rs`）：
   - 定义唯一常量表 `HOST_CONTROL_KAYA_SUBPATHS`：
     ```rust
     pub const HOST_CONTROL_KAYA_SUBPATHS: &[&str] = &[
         "codex",
         "gateway",
         "auth",
         "vault-locks",
         "agent-runtimes",
         "agents.d",
         "proxy.json",
         "proxy.pending.json",
         "proxy.lock",
         "agent-overrides.json",
     ];
     ```
   - **`is_protected_host_control_path(path, kaya_root, user_home) -> bool`**：规范化并处理 macOS 大小写无关及软链后，单向检查 `path` 是否等于或位于以下任一子树下：
     - `agent_host_root(user_home)`（`~/.kaya-host/**`）
     - `kaya_root.join(sub)`（涵盖受管 `CODEX_HOME` 即 `~/.kaya/codex/**` 及上述全部宿主控制文件/目录）。
   - **`is_forbidden_workspace_root(path, kaya_root, user_home) -> bool`**：
     - 拒绝非绝对路径、含控制字符或 `..`、不存在或非目录；
     - 复用 `is_protected_host_control_path`；
     - 精确拒绝 `kaya_root`（`~/.kaya` 根自身，但放行 `~/.kaya/work` 等非控制面子目录）；
     - 精确拒绝系统顶层根 `/`、`/Users`、`/home`、`/var`、`/private`、`/private/var`，子树拒绝 `/System`、`/Library`、`/usr`、`/bin`、`/sbin`、`/(private/)etc`、`/dev`、`/proc`、`/sys`、`/private/var/{db,root}`；
     - 子树拒绝常见凭证目录 `~/.ssh`、`~/.gnupg`、`~/.aws`、`~/.kube`；
     - **明确放行 `$HOME` 本身及其下任意普通用户目录**。
   - **同步放宽 `codex_launch.rs::check_no_domain_overlap`**：在 `TrustedNativeDirect` 模式下，仅禁止 `authorized_writable_roots` 自身落入 `domain_root` 子树内（单向 `nr.starts_with(&nd)`），不再因 `domain_root` 位于 `$HOME/.kaya-host/...` 而双向拒绝 `$HOME`。

2. **Codex 启动环境与 `TMPDIR` 迁移**（`crates/kaya-core/src/chat_runtime/codex_launch.rs`、`codex_host.rs`、`src-tauri/src/codex_runtime_tauri.rs`）：
   - `CodexRuntimeHost` 增加桌面启动期脱敏登录环境快照注入接口 `set_desktop_env_snapshot(Arc<HashMap<String, String>>)`（由 `src-tauri` 将 `LLMState.env_snapshot` 注入）；
   - `SidecarLaunchPolicy::child_env` 在 `NativeDirect` 模式下优先从 `desktop_env_snapshot` 合并登录 Shell `PATH`（并确保兜底包含 `/opt/homebrew/bin:/opt/homebrew/sbin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin`，解决打包 `.app` 从 Finder 启动缺少用户工具链与 `/usr/sbin` 诊断工具问题）；
   - `NativeDirect` 模式下子进程 `TMPDIR` 改用规范化的系统用户临时目录（`std::fs::canonicalize(std::env::temp_dir())`，回退 `/private/tmp`），且 `spawn_command` 的 `current_dir` 设为 `effective_cwd`（完全迁出 `~/.kaya-host/codex-memory/domains/shared/work/tmp`！）。

3. **`codex_ecosystem_config.rs` 网关硬锁与生态放开**：
   - `base_kaya_table` 与 `native_cli_override_args`（当 `trust_tier == TrustedNativeDirect`）：
     - `sandbox_workspace_write.network_access = true`、`exclude_slash_tmp = false`、`exclude_tmpdir_env_var = false`；
     - `web_search` 默认 `"live"`（尊重用户 `~/.codex/config.toml` 配置）；
     - 默认允许合并 `mcp_servers`、`plugins`、`marketplaces`、`skills`、`agents`、`personality` 与常规 `features`（从 `FORBIDDEN_FEATURE_KEYS` 移除 `shellsnapshot`、`apps`、`browseruse`、`computeruse`），前端 `codexAllowExternalEcosystem` 默认值升为 `true`（工具栏开关保留手动关闭）。
   - **唯一硬锁底线不变**：`model`、`model_provider = "kaya_gateway"`、`[model_providers.kaya_gateway]`、`approvals_reviewer = "user"` 不可被覆盖；递归剥离 `agents` / `skills` 路由覆写键；过滤引用 `KAYA_CODEX_GATEWAY_TOKEN` 的外部 MCP 条目。

4. **共享 `ListDirTool` 策略物理分片**（`crates/kaya-core/src/llm/tools/list_dir.rs`）：
   - 新增显式枚举 `ListDirAccessPolicy`：
     - `LegacySandbox(PolicyContext)`（默认，供 IM 渠道、`kaya-cli` 与 `UntrustedIsolated` 使用，保持 100% 字节级原行为与既有单测零改动）；
     - `DesktopNative { kaya_root: PathBuf, user_home: Option<PathBuf> }`（供 `TrustedNativeDirect` 桌面回合使用：允许列出整机任意可读目录，包括 `/tmp`、`/opt/homebrew`、`/Applications`、`/var/log` 等，同时统一拦截 `is_protected_host_control_path` 与 `~/.ssh`/`~/.gnupg`/`~/.aws`/`~/.kube`）。

---

### 4.4 桌面 `DesktopShellTool` 会话桥接、闭式沙箱、锁与取消回收契约（解决 `[C3]`）

1. **宿主会话上下文桥接接缝 `DesktopShellSessionContext`**（`crates/kaya-core/src/llm/tools/desktop_shell.rs` + `codex_host.rs`）：
   - `DomainSession.native_state` 将 `has_session_grant` 升级为 `Arc<AtomicBool>`，在 `SessionNativeState::requires_rebuild` 触发重建或降权时自动换发新的 `Arc<AtomicBool>`（旧会话批准不跨重建/降权泄漏）；
   - `CodexRuntimeHost` 在解析完 `DomainSession` 与当前 `thread_id`/`turn_id` 后、进入工具循环前，构造 `DesktopShellSessionContext` 并注册 `DesktopShellTool` 到当回合 `ToolRegistry`（覆盖原 `RunShellTool` 槽位，名称保持 `"run_shell"`，wire 名 `kaya_tool__run_shell`，总数恒 `<= MAX_BUILTIN_TOOLS = 16`）：
     ```rust
     pub type DesktopShellApprovalFn = Arc<
         dyn Fn(String, PathBuf) -> BoxFuture<'static, ApprovalDecision> + Send + Sync,
     >;

     pub struct DesktopShellSessionContext {
         pub effective_cwd: PathBuf,
         pub effective_permission_mode: CodexPermissionMode,
         pub unattended_no_prompt: bool,
         pub has_session_grant: Arc<AtomicBool>,
         pub kaya_root: PathBuf,
         pub user_home: Option<PathBuf>,
         pub env_snapshot: Arc<HashMap<String, String>>,
         pub shell_program: String,
         pub exec_lock: Arc<tokio::sync::Mutex<()>>,
         pub request_approval: DesktopShellApprovalFn,
     }
     ```
   - `request_approval` 由 `CodexRuntimeHost` 绑定当前 `(conversation_id, caller_window_label, turn_identity, thread_id, turn_id)` 调用 `NativeInteractionBroker::request(CommandExecutionApproval { .. })`；收到 `ApprovalDecision::AcceptForSession` 时由 `DesktopShellTool` 原子置位 `has_session_grant.store(true, Ordering::Release)`（与 `DomainSession.native_state` 共享同一份标志）。

2. **4 档闭式内核沙箱轮廓与 macOS SBPL 顺序不变量（严守 AG3，零 Bash 解析器）**：
   - **路径规范化预处理**：所有传入 SBPL 的目录均经 `std::fs::canonicalize`（使 macOS `/tmp` → `/private/tmp`、`/var/folders/...` → `/private/var/folders/...`、`effective_cwd` 实路径与内核 VFS 路径完全对齐）并经 `escape_sbpl_literal` 转义防注入；
   - **SBPL 规则严格顺序（macOS Seatbelt 为 last-match-wins）**：所有轮廓严格采用 **「先写基础允许 `(allow ...)` → 再写工作区写允许 → 最后在文件末尾追加宿主控制面 `(deny file-read* file-write* file-map-executable process-exec (subpath ...))`」**，确保宽泛的 `$HOME` 允许绝不会覆盖末尾的宿主控制面 `deny`！
   - **4 档精确执行策略**：
     - **`ReadOnly`（含 `Scheduled + AskWorkspace` 降级只读）**：无需弹窗，免 `exec_lock` 支持并行诊断。挂载**全系统可观测只读 SBPL**：允许 `process-fork`、`process-exec`、`signal (target self)`、`sysctl-read`、`process-info*`（`listpids`/`pidinfo`/`pidfdinfo`/`rusage`，确保 `ps`/`top`/`lsof`/`vm_stat`/`netstat` 100% 可用）、`mach-lookup`、`network-outbound` 及全盘 `file-read*`；内核级 `(deny file-write* (with no-log))`（仅放行 `/dev/null`、`/dev/dtracehelper`）；末尾追加宿主控制面 `deny`。
     - **`AskWorkspace`（交互）**：若 `!has_session_grant.load(Acquire)`，先**在未持 `exec_lock` 的状态下**调用 `(request_approval)(command, workdir).await` 弹出 `CodexNativeApproval`（最长 5 分钟人工等待期间绝不阻塞同回合其他宿主工具！）。批准（`Accept` 或 `AcceptForSession`）后，获取 `exec_lock` 并挂载与 `AutoWorkspace` **完全一致的内核写边界 SBPL**（全盘 `file-read*`、`process-info*`、`sysctl-read`、`network*` 全开；`file-write*` 仅限规范化 `[effective_cwd, /private/tmp, canonical($TMPDIR), /dev/null]`，末尾追加宿主控制面 `deny`；需要跨工作区写任意系统路径时由用户切 `FullAccess`）。
     - **`AutoWorkspace`**：免弹窗，获取 `exec_lock` 并挂载上述工作区写边界 SBPL + 末尾宿主控制面 `deny`。
     - **`FullAccess`**：免弹窗，获取 `exec_lock` 无沙箱直通执行（仅剥离 `KAYA_CODEX_GATEWAY_TOKEN` 等网关内部环境变量）。

3. **并发锁、3s 硬上限进程树回收与结构化错误映射**：
   - **绝不跨审批持锁**：在 `codex_host.rs` 中将 `DesktopShellTool` 的写串行锁收口至 `DesktopShellSessionContext.exec_lock`（仅在审批通过、子进程派生前获取），不再于 `codex_host.rs` 外层跨 `tool.execute()` 持有 `stateful_tool_lock`；`Tool::is_workspace_shell(&self) -> true` 继续用于审计 `stage = "workspace"` / `"workspace_denied"` 标记（绕开旧版 `runShellPolicy.ts` 误报）。
   - **取消回收硬上限 ≤ 3_000ms（严格 `< TOOL_SETTLE_TIMEOUT = 5_000ms`）**：`DesktopShellTool` 调用 `codex_launch_macos::reclaim_tree_with_timeouts`（为 `reclaim_tree` 抽出 `pub(crate)` 参数化版本），取消回收预算硬限定为 `eof_drain = 500ms`、`sigterm_grace = 500ms`、`sigkill_reap = 1_500ms`（总计 ≤ 2.5s < 5s），彻底杜绝用户点停止 ⏹ 时击穿 `TOOL_SETTLE_TIMEOUT` 将 `SYSTEM_CHAT_SLOT` 打入永久 `faulted_domains`！
   - **超时、输出截断与 `ToolError` 精确映射**：
     - 参数：`command`（必填 ≤ 32 KiB）、`workdir`（可选，缺省 `effective_cwd`）、`timeout_ms`（可选，默认 `120_000`，clamp `1_000..=300_000`）；输出上限 `256 KiB`（超限时按「头 64 KiB + 截断说明 + 尾 192 KiB」拼接，保住 `ps`/`lsof` 表头与末尾信息）；本地输出仅过 `ScrubLevel::Minimal`（上云由 `kaya_gateway` 统一令牌化）。
     - 错误映射闭集：
       - 审批 `Cancel` 或 `abort_rx` 触发 → `Err(ToolError::Aborted)`
       - 审批 `Decline` → `Err(ToolError::Denied { stage: DeniedStage::Policy, reason: "user_declined" })`（终态不重试）
       - 命令执行超时（回收后） → `Err(ToolError::Timeout)`（可重试）
       - 命令正常退出但非零退出码 → `Ok(ToolResult { output, metadata: Some(json!({"exit_code": code, "truncated": .., "redactions": ..})) })`
       - `spawn` / 沙箱初始化 / 进程树回收失败 → `Err(ToolError::Execution(..))`

---

### 4.5 隐私边界与文档同步
- **输入侧不变**：前端 `applyUserInputGuard(..., "aggressive")` 与后端 `apply_user_input_guard(..., ScrubLevel::Strict)` 保持原封不动。
- **出站侧**：Codex 内置工具与 `DesktopShellTool` 的全部请求/返回经 `kaya_gateway`（`crates/kaya-core/src/gateway/action.rs`）按字段语境执行可逆形状保持令牌化。
- **文档同步**：同步更新 `docs/PRIVACY.md` 与 `docs/PRIVACY.en.md` 第 1、2 章（4 档权限、固定默认 `$HOME`、解耦 `codex_grants`、带图/交接持久线程、开放联网与系统诊断、网关脱敏口径），不修改双栈 `policy.rs` / `runShellPolicy.ts` 存量逻辑。

---

## 5. 零泄漏渐进合入拓扑与双波次小栈实施计划（解决 `[C5]` & `[C6]`）

### 5.1 零泄漏渐进合入围栏（Zero-Leakage Rollout Invariant）
为保证**每一层 PR 独立合入 `main` 时主干 100% 编译通过、全部存量单测绿灯、绝不出现 `NativeDirect` 空根崩溃或 `thread_cwd = ~/.kaya` 可写外泄**，采用「**由底向上纯增量契约与独立模块先行 + 默认关闭内部切换开关 `desktop_full_tools_enabled` + 最终接线层原子开闸**」拓扑：
- 在 Wave A 落完强类型契约、单向路径守卫、`ListDirAccessPolicy::DesktopNative` 与独立 `DesktopShellTool` 模块时，活跃桌面路由保持原行为（全量存量测试 100% 绿灯，零半成品泄漏）；
- 在 Wave B 完成 `codex_host` 桥接、`llm_commands`/`codex_projects` 默认 `$HOME` 与 `WorkspaceDirectoryPermit` 接线后原子开启新路径，并紧跟前端常驻选择器、生态默认值迁移、端到端回归测试与 `docs/PRIVACY*.md` 同步。

### 5.2 双波次小栈切分（每波 ≤ 4 层、单层既有核心逻辑 ≤ 250 行、新模块 ≤ 400 行，底层契约同车自带黄金单测）

#### Wave A · 基础契约、路径守卫与独立工具模块（4 层小栈，合入即全绿、对现有运行时零破坏）
- **A1（契约脊柱层）· 强类型枚举、路径守卫与 Codex v0.169.0 协议矩阵**（预计净改动 ~220 核心行）：
  - 新增 `DesktopTurnKind` / `DesktopTurnClass` / `resolve_desktop_turn_class`、`TrustIsolationTier`、`WorkspaceDirectoryPermit` / `DesktopWorkspaceTarget`、`HOST_CONTROL_KAYA_SUBPATHS`、`is_protected_host_control_path`、`is_forbidden_workspace_root`；
  - 新增面向 `TrustedNativeDirect` 的协议映射辅助函数与单向 `check_no_domain_overlap`；
  - **同车契约黄金单测（零 `#[ignore]`）**：
    1. 对照冻结 `tests/fixtures/codex-app-server/v0.169.0/schema/v2/{ThreadStartParams,TurnStartParams,ThreadStartResponse}.json` 校验 4 档 ×（交互 / 定时无人值守）全部请求与响应报文 schema 合法性（含 `{"type":"readOnly","networkAccess":true}` 与 `("read-only","never")`）；
    2. `DesktopTurnClass` 正反双态与旧版缺省 `turn_kind` + `host_turn: true` → `UntrustedIsolated` fail-closed 反序列化黄金测试；
    3. `DesktopWorkspaceTarget`、`is_protected_host_control_path`、`is_forbidden_workspace_root` 正反双态测试（覆盖 `$HOME` 放行、`~/.kaya` 根与 `~/.kaya/codex` 与 `~/.kaya-host` 拦截、`~/.kaya/work` 放行、macOS 大小写变体及 `/tmp`→`/private/tmp`、`/var`→`/private/var` 软链规范化）；
    4. 网关硬锁防篡改黄金测试（恶意 `~/.codex/config.toml` 顶层/`agents`/`skills`/`mcp_servers` 注入路由键或 `KAYA_CODEX_GATEWAY_TOKEN` 引用均被拦截）。
- **A2 · `ListDirAccessPolicy` 跨端分片与 `codex_launch` 环境/临时目录/短超时回收原语**（预计净改动 ~180 核心行）：
  - `list_dir.rs` 引入 `ListDirAccessPolicy::{LegacySandbox, DesktopNative}`（默认 `LegacySandbox` 对 IM/CLI 零变动）+ 双态单测；
  - `codex_launch_macos.rs` 抽出 `pub(crate) reclaim_tree_with_timeouts` 供 `DesktopShellTool` 使用 ≤ 3_000ms 取消回收预算；
  - `codex_launch.rs` 支持 `desktop_env_snapshot` 透传与 `NativeDirect` 迁移 `TMPDIR` / `current_dir` 出 `~/.kaya-host/**` + 单元测试。
- **A3 · 独立新增桌面 `DesktopShellTool` 模块**（新模块 ≤ 400 行，暂未替换活跃宿主）：
  - 实现 `crates/kaya-core/src/llm/tools/desktop_shell.rs`（`DesktopShellSessionContext`、4 档闭式 SBPL 生成器含末尾宿主控制面 `deny`、不跨审批持 `exec_lock`、`<= 3_000ms` 取消回收、头 64 KiB + 尾 192 KiB 截断、完整 `ToolError` 分类映射）；
  - **同车黄金单测**：macOS 实机验证 `ReadOnly` 跑 `ps`/`lsof`/`df`/`vm_stat` 成功且写文件被内核拒绝、`AutoWorkspace` 仅可写 `[effective_cwd, /private/tmp]` 且读/写 `~/.kaya/codex` 与 `~/.kaya-host` 被末尾 `deny` 拦截、`AskWorkspace` 审批并发不阻塞其它任务且 `Decline`/`Cancel`/超时/非零退出码分类精确、忽略 `SIGTERM` 子进程在 < 3s 内回收完毕。
- **A4 · 卡雅无审批卡写工具的 `ReadOnly` 权限门控准备**（预计净改动 ~120 核心行）：
  - 为 `agent_manage.rs`、`task_queue.rs`、`task_list.rs` 增加可选 `read_only_enforced: bool`（默认 `false`，零破坏存量调用），开启时仅放行只读查询子动作、变更子动作固定返回 `ToolError::Denied { stage: DeniedStage::Policy, .. }` + 正反双态单测。

#### Wave B · 宿主桥接、Tauri 默认 `$HOME`、前端常驻选择器与隐私文档同步（4 层小栈，基于 Wave A 合入后的最新 `main` 开发）
- **B1 · `codex_host.rs` 全场景 `NativeDirect` 接线与持久线程/工具/审批收口**（预计净改动 ~240 核心行）：
  - `DomainSession.native_state.has_session_grant` 升为 `Arc<AtomicBool>`，注入 `DesktopShellSessionContext` 与 `ListDirAccessPolicy::DesktopNative`；
  - 将 `codex_host.rs` 全面切换至正交 `TrustIsolationTier × CodexPermissionMode`：解除交互/图片/交接/`pre_scoped`/`GrantResume`/`Scheduled` 的 `TemporarySeatbelt` 降级与 `ReadOnly` 审批静默拒绝，解除 `TrustedNativeDirect` 的 5 工具裁剪、`run_shell` 屏蔽、跨机只读观察阻断与 `~/.codex/skills` 跳过；
  - `matches_saved_thread` 兼容旧盘 `project_revision` 与旧 `Unbound` 指纹；更新桌面 Codex 提示词分工文案；补齐 `codex_host` 黄金回归测试。
- **B2 · Tauri 壳层默认 `$HOME`、解耦 `codex_grants` 与 `chat_pick_workspace_directory`**（预计净改动 ~230 核心行）：
  - `codex_projects.rs` 实现 `ChatProject` 向后兼容可选字段、`WorkspaceDirectoryPermit` 校验与跨平台 `chat_pick_workspace_directory`（macOS `NSOpenPanel` 主线程 + 非 macOS 编译桩）；
  - `llm_commands.rs` 与 `codex_runtime_tauri.rs` 接入 `DesktopTurnClass`、`DesktopWorkspaceTarget`（默认 `$HOME` + `MemoryScope::Unbound`）、`desktop_env_snapshot` 注入、清洗 `UntrustedIsolated` 提权偏好、移除 `retire_revoked_project_homes` 对桌面 Chat 驱逐，开启全链路；
  - **同车契约黄金单测**：`ChatProject` 新旧双形态往返与缺省兼容单测、`ChatArgs` 缺省 `turn_kind` fail-closed 单测、`codex_open_session` 存量会话恢复与撤权目录可自由选择单测。
- **B3 · 前端常驻工作区选择器、`DesktopTurnKind` 透传与生态默认态迁移**（预计净改动 ~210 核心行）：
  - `ChatWorkspacePicker.tsx` 常驻展示 `~`、常用目录与「选择目录…」（调用 `chat_pick_workspace_directory`），`workspaceKey` 收敛为 `(canonical_root, directory_id)`；
  - `llm.ts` / `controlGrants.ts` / `configEditGrants.ts` / `schedules.ts` 精确透传 `turn_kind`（`grant_resume` / `scheduled`）与会话工作区/权限偏好；
  - `store.ts` schema 迁移将 `codexAllowExternalEcosystem` 默认值升为 `true`，`CodexNativeControls.tsx` 移除只读态禁外部生态死锁；补齐 Vitest 组件与 store 迁移单测。
- **B4 · 端到端全场景验收测试与 `docs/PRIVACY*.md` 同步**（预计净改动 ~180 核心行 + 文档）：
  - 补充端到端黄金集成测试（默认 `$HOME` 全 4 档执行、`ReadOnly` 整机 `ps`/`lsof`/`vm_stat` + 拒绝写盘、`AskWorkspace` 审批流与 `AcceptForSession`、定时任务 `AskWorkspace` 安全降级只读 vs `AutoWorkspace` 自动执行、贴图复用持久线程、本机 `agy` 仍禁外扇、网关防绕过）；
  - 同步更新 `docs/PRIVACY.md` 与 `docs/PRIVACY.en.md` 第 1、2 章；全量跑通 `npx tsc --noEmit && npm test && cargo fmt --all -- --check && cargo test --locked --workspace --exclude kaya-cli -- --test-threads=4 && cargo test --locked -p kaya-cli -- --test-threads=4 < /dev/null && node scripts/check-public-hygiene.mjs --strict`。
