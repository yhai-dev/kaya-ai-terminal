# Codex 驾驶参考 / Driving Reference

> 供 kaya(kaya chat 的 LLM)查阅与驾驶 codex tab。本文件是索引:一句话答案 +
> 指向同目录可选的官方文档快照(不随仓库提交,构建前可按需运行
> `node scripts/fetch-agent-docs.mjs` 本地抓取并自动内嵌,每页头部标注来源与抓取
> 日期)。官方文档站已从 developers.openai.com/codex/* 迁移到
> learn.chatgpt.com/docs/*(2026-09-08 实测旧址一律 308 跳转;迁移起始日期未知,
> 2026-09-08 是发现日期)。本地未抓取详情页或文档未写的内容一律不编。
>
> 可选本地抓取的详情快照:
> - cli.md —— CLI 概览与安装
> - developer-commands.md —— CLI 子命令/flags + **全部内置斜杠命令**参考
> - config-reference.md —— config.toml 全量键参考(含 model_providers / wire_api)
> - config-basic.md —— 配置入门、配置层优先级、常用键示例
> - noninteractive.md —— `codex exec` 非交互模式(脚本/CI)
>
> 来源 / Source:官方文档核对 + 本机 `codex --help`(codex-cli 0.153.4)+ 实测 TUI 帧
> 最后核实 / Last verified:2026-09-08

---

## 中文参考

### 核心意图 → 命令转译表

| 用户意图 | 一句话答案 | 详情 |
|---|---|---|
| 设置目标 | `/goal`(设置/查看/暂停/恢复/清除任务目标) | developer-commands.md |
| 换模型 | TUI 内发 `/model`(选模型与 reasoning effort;标题栏实测提示 `/model to change`);换**默认**模型改 config.toml 的 `model = "..."` | developer-commands.md、config-basic.md |
| 换 provider / 自定义供应商 | 官方机制:`~/.codex/config.toml`:`[model_providers.<id>]` 表定义(base_url / env_key / wire_api …),顶层 `model_provider = "<id>"` 选中 + `model = "..."` 选模型。**kaya 里走配置层**:2026-09-09 起写入 `$CODEX_HOME/kaya.config.toml`(`--profile kaya` 选取的 profile 叠加层;kaya 的 launch 命令自带 `--profile kaya`,base config.toml 留给官方/桌面 app,不被 kaya 触碰)。**模型 / 供应商配置走模型库**(设置 → 模型 新增 / 修改条目,再到 Agents 面板点「使用」绑定给 codex):agent_config 工具**拒改** `model` / `model_provider` / `model_providers` / `model_catalog_json`(2026-09-10 起这类键由模型库独占写入),所以别拿本工具去改供应商 —— 模型库没有的键(如某个 provider 的边角字段)才需要用户手动编辑该 profile 文件 | config-reference.md、config-basic.md |
| 清上下文 / 新会话 | `/clear`(清屏并开新 chat)或 `/new`(同会话内开新 chat) | developer-commands.md |
| 压缩上下文 | `/compact`(摘要可见对话,释放 token) | developer-commands.md |
| 权限/审批模式切换 | TUI 内 `/permissions`(Auto ↔ Read Only 等之间切换);启动参数 `-a/--ask-for-approval`、`-s/--sandbox`;持久化键 `approval_policy` / `sandbox_mode` / `sandbox_workspace_write` —— 这几个键属执行/提权类,kaya 的 agent_config 工具**拒改**,需用户手动编辑 config.toml | developer-commands.md、config-reference.md |
| 登录 / 登出 | `codex login` / `codex logout`(TUI 内也可 `/logout`) | developer-commands.md |
| 查看帮助 | 输入行敲 `/` 弹出斜杠命令菜单(完整清单见 developer-commands.md);`?` 打开快捷键面板(标题栏实测 `? for shortcuts`);`/status` 查看当前模型/审批策略/可写根/剩余上下文 | developer-commands.md |
| 非交互执行(脚本/CI) | `codex exec "<task>"`:默认 read-only 沙箱;进度走 stderr、最终答案走 stdout,可直接管道;`--sandbox workspace-write` 放开写入 | noninteractive.md |
| 恢复/分叉历史会话 | `codex resume` / `codex fork`(TUI 内 `/resume` / `/fork`) | developer-commands.md |

### ⚠️ 自定义供应商硬约束:codex 只接受 Responses API 端点

config-reference.md 原文(`model_providers.<id>.wire_api` 条目):"Protocol used
by the provider. `responses` is the only supported value, and it is the default
when omitted." —— codex 自定义 provider **只接受 OpenAI Responses API** 形态的
端点;chat-completions-only 端点配给 codex 直连**不通**。帮用户选端点时必须先
确认该供应商提供 Responses API。这是 Codex 官方约束,与 kaya 无关;不要建议把
wire_api 改成别的值(不存在别的值)。

**2026-09-12 更正**:此前这里举例「DeepSeek 官方端点不通」——已过时。DeepSeek
官方已原生支持 OpenAI Responses API(`POST /v1/responses`,专为 Codex 适配)。
Responses 的 `model` 取 `deepseek-flash`(deepseek-v4.1-flash 的官方简称)或
`deepseek-v4-pro`,`base_url = https://api.deepseek.com/v1` 直连可用。
`deepseek-flash` 同时是 Chat Completions / Anthropic 两个协议的现行模型名;
旧名 `deepseek-chat` / `deepseek-reasoner` 已弃用。

> kaya 面板会替你把关:kaya 模型库(设置 → 模型)的 OpenAI 端点有「协议能力」声明(缺省 = Chat Completions),Codex 卡片只允许绑定声明了 Responses / 两者的条目 —— 只支持 chat-completions 的端点绑不上去(存量绑定不受影响,仅显示警告)。DeepSeek 官方端点请把「协议能力」设为 Responses 或两者。

### ⚠️ 手动启动必须带 `--profile kaya`:裸 `codex` 看不到 kaya 的模型配置

2026-09-09 起 kaya 的 codex 配置(provider 块 / bearer / model / catalog 指针)
只写 `$CODEX_HOME/kaya.config.toml`,**仅 `codex --profile kaya` 加载**(kaya
Agents 面板的启动命令自带此 flag)。用户自己手动跑裸 `codex` 时 kaya 配置完全
不生效:模型回退 ChatGPT 登录态,`/model` 只列官方模型——这是与 ChatGPT 桌面
app 共存的有意隔离(base config.toml 留给 app),**不是配置没写进去**。用户报
「在 kaya 里配了模型但 codex 看不到」时,先确认启动方式;验证配置本身用
`codex --profile kaya exec "<task>"`(非交互、端到端)。另注意:双协议供应商
下 codex 取的是 **OpenAI 协议端点那一栏**的 base_url 与模型名,Anthropic 栏的
配置只对 claude-code 等 Anthropic 协议 agent 生效,两侧模型名可以不同。

### 「全局接管」开关(2026-10-19 全量目录接管,可选、默认关)

Agents 详情页 codex 的「模型网关」卡有「全局接管」开关(开启前二次确认,
文案必须写明**影响所有 codex 会话,含 ChatGPT 桌面版**):开启后 kaya 除
`kaya.config.toml` profile 外,还把网关形态(回环 base_url + 占位 token +
`model_providers.kaya` 块)写进官方 base `$CODEX_HOME/config.toml`——裸跑
codex(含 ChatGPT 桌面版拉起的会话)也经网关。**快照先行**:接管前 base 的
对应键逐键快照;三条恢复路径覆盖——关闭开关 / 关闭「经网关接入」/ 停用
网关或退出 app(优雅退出写回)/ 崩溃后 boot 对账,均按快照合并恢复用户原值
(当前优先,只补缺失)。catalog 指针仍指 `$CODEX_HOME/kaya-model-catalog.json`
(全量目录:原生 Responses 行 + Chat 适配行,`context_window` 缺省回退 128k;
vision modality 字段现继承 donor,**待真机核验**——写错字段会导致 catalog
解析失败)。

### 已核实的 CLI 事实(本机 `codex --help`,0.153.4;**节选**——完整子命令/flag 表见 developer-commands.md)

codex 是 OpenAI 的命令行 coding agent(Rust alt-screen TUI),交互式会话启动形式:

```
codex [PROMPT] [-m MODEL] [-s SANDBOX_MODE] [-a APPROVAL_POLICY] \
      [-C DIR] [--add-dir DIR] [-c key=value] [--oss|--local-provider lmstudio|ollama]
```

- `-m/--model NAME`:指定本次会话模型;`-c key=value`:覆盖 `~/.codex/config.toml` 任意配置项(点分路径)。
- `-s/--sandbox`:执行模型生成命令的沙箱策略,取值 `read-only` / `workspace-write` / `danger-full-access`。
- `-a/--ask-for-approval`:`on-request`(模型决定何时请批)/ `never`(从不请批,失败直接回给模型)。
- `--search`:开启联网搜索(原生 web_search 工具,无逐次审批)。
- 子命令(节选):`exec`(非交互单发,别名 `e`)、`review`、`login`/`logout`、`mcp`、`mcp-server`、`resume`/`fork`(恢复/分叉历史会话)、`completion`、`update`(自更新)、`doctor`(安装/配置/登录自检)、`sandbox`、`app`(桌面 app)、`apply`(把最近 diff 落到 git)。
- 配置在 `~/.codex/config.toml`;首次进入某目录会弹信任确认(「Do you trust the contents of this directory?」),信任状态按目录路径持久化到 config 的 projects 表。

### 实测 TUI 画面事实(2026-09-08,0.153.4,alt-screen)

- 空闲输入行是占位文本 `› Ask Codex to do anything`;标题栏显示当前模型与 `/model to change`。
- 命令执行审批弹窗:`Would you like to run the following command?` + `$ <cmd>` + 数字选项 `1. Yes, proceed (y)` / `2. Yes, and don't ask again …` / `3. No, and tell Codex what to do differently (esc)`。回答方式:按 `1`/`2`/`3` 或 `y`/`p`/`esc`。
- 回合进行中底部有 `Working (Ns • esc to interrupt)` 计时行;中断当前输出用 `esc`。

### 驾驶注意(给 kaya)

- 发命令 = terminal_write 写入 `/xxx\n`(`\n` 收尾 = 打字并提交,kaya 会转成 Enter);提交键与正文分两次写是 kaya 侧既有约定,对 codex 照旧。
- 审批弹窗**由用户决策**:只读画面报状态,不代为批准。
- `/model`、`/permissions` 等打开交互列表/弹层:写入后等片刻用 terminal_read 读画面确认,再决定下一步。
- **不编造命令**:本文件与快照没写的 /命令、快捷键一律视为未知;完整斜杠命令表在 developer-commands.md,先查再答。
- 用户明确要求改配置时走 kaya 的 agent_config 工具(或指路 Agents 面板),不要自己改文件;**拒改键有两类、去处不同**:执行 / 提权类(`approval_policy` / `sandbox_mode` / `sandbox_workspace_write` / `rules` / `mcp_servers` / `notify` / `projects`)提示用户手动编辑 config.toml;模型 / 供应商类(`model` / `model_provider` / `model_providers` / `model_catalog_json`)不要去让用户手编文件,指路**模型库** —— 在「设置 → 模型」新增 / 修改条目,再到 Agents 面板点「使用」绑定给 codex。

---

## English Reference

Index: one-line answers + pointers to the official doc snapshots in this
directory (fetched 2026-09-08 from the official docs site; every page header
carries its source URL and fetch date). The docs site moved from
developers.openai.com/codex/* to learn.chatgpt.com/docs/* (old URLs 308 —
observed 2026-09-08; that is the discovery date, not necessarily the
migration start). Never invent what's not in the snapshots.

Snapshots: cli.md (CLI overview/install), developer-commands.md (subcommands,
flags, **all built-in slash commands**), config-reference.md (full config.toml
key reference incl. model_providers / wire_api), config-basic.md (config basics
and precedence), noninteractive.md (`codex exec`).

### Core intents → commands

| User intent | One-line answer | Details |
|---|---|---|
| Set a goal | `/goal` (set/view/pause/resume/clear a task goal) | developer-commands.md |
| Switch model | `/model` in the TUI (model + reasoning effort; header literally shows `/model to change`); change the **default** via `model = "..."` in config.toml | developer-commands.md, config-basic.md |
| Switch provider / custom provider | Official mechanism: `~/.codex/config.toml`: define a `[model_providers.<id>]` table (base_url / env_key / wire_api …), select with top-level `model_provider = "<id>"` + `model = "..."`. In kaya: since 2026-09-09 this writes `$CODEX_HOME/kaya.config.toml` (the profile layered by `--profile kaya`; kaya's launch command passes `--profile kaya`, and the base config.toml is left to official/desktop-app use, untouched by kaya). **Model / provider config belongs to the model library** (add or edit the entry under Settings → Models, then bind it to codex with Use in the Agents panel): the agent_config tool **refuses** `model` / `model_provider` / `model_providers` / `model_catalog_json` (since 2026-09-10 these keys are written by the model library alone), so never use that tool to change a provider — only keys the model library does not cover (e.g. an edge field of some provider) need the user to edit the profile file by hand | config-reference.md, config-basic.md |
| Clear context / new chat | `/clear` (clears screen + starts a fresh chat) or `/new` (new chat in the same CLI session) | developer-commands.md |
| Compact context | `/compact` (summarize the visible chat to free tokens) | developer-commands.md |
| Switch permission/approval mode | `/permissions` in the TUI (Auto ↔ Read Only etc.); launch flags `-a/--ask-for-approval`, `-s/--sandbox`; persistent keys `approval_policy` / `sandbox_mode` / `sandbox_workspace_write` are execution/escalation keys that kaya's agent_config tool **refuses** — the user must edit config.toml by hand | developer-commands.md, config-reference.md |
| Login / logout | `codex login` / `codex logout` (also `/logout` in the TUI) | developer-commands.md |
| Help | Type `/` in the composer for the slash-command popup (full list in developer-commands.md); `?` opens the shortcuts panel (header hint `? for shortcuts` observed); `/status` shows the active model / approval policy / writable roots / remaining context | developer-commands.md |
| Non-interactive runs (scripts/CI) | `codex exec "<task>"`: read-only sandbox by default; progress on stderr, final answer on stdout (pipe-friendly); `--sandbox workspace-write` to allow edits | noninteractive.md |
| Resume / fork sessions | `codex resume` / `codex fork` (in-TUI: `/resume` / `/fork`) | developer-commands.md |

### ⚠️ Hard constraint for custom providers: codex only accepts Responses API endpoints

From the config-reference.md snapshot (`model_providers.<id>.wire_api`):
"Protocol used by the provider. `responses` is the only supported value, and
it is the default when omitted." — a custom provider MUST expose the OpenAI
Responses API. Chat-completions-only endpoints do **not** work with codex
directly. When helping the user pick an endpoint, first confirm the vendor
offers a Responses API. This is an official Codex constraint, unrelated to
kaya; never suggest another wire_api value (none exists).

**2026-09-12 correction**: the earlier example "DeepSeek's official endpoint
does not work" is outdated. DeepSeek natively supports the OpenAI Responses
API (`POST /v1/responses`, adapted for Codex). For Responses, set `model` to
`deepseek-flash` (the official short name of deepseek-v4.1-flash) or
`deepseek-v4-pro`; `base_url = https://api.deepseek.com/v1` works with codex
directly. `deepseek-flash` is also the current model name for the Chat
Completions and Anthropic protocols; the old `deepseek-chat` /
`deepseek-reasoner` names are deprecated.

### ⚠️ Manual launches must pass `--profile kaya`: bare `codex` ignores kaya's config

Since 2026-09-09 kaya writes its codex config (provider block / bearer / model /
catalog pointer) only to `$CODEX_HOME/kaya.config.toml`, which is loaded **only by
`codex --profile kaya`** (kaya's Agents-panel launch command passes the flag). A
manually launched bare `codex` sees none of it: the model falls back to the
ChatGPT login and `/model` lists only official models — this is deliberate
isolation from the ChatGPT desktop app (base config.toml belongs to the app),
**not** a lost config. When a user reports "I configured a model in kaya but
codex doesn't show it", first ask how they launched codex; verify the config
itself with `codex --profile kaya exec "<task>"` (non-interactive, end-to-end).
Note: for dual-protocol providers, codex uses the **OpenAI-protocol entry's**
base_url and model name; the Anthropic entry only applies to Anthropic-protocol
agents like claude-code, and the two sides may name different models.

### "Global takeover" switch (2026-10-19 full-catalog takeover; optional, off by default)

The codex "Model Gateway" card on the Agents detail page has a "global takeover"
switch (a second confirmation is required before enabling; the copy must state
that it **affects all codex sessions, including those launched by the ChatGPT
desktop app**). Once on, kaya writes the gateway form (loopback base_url +
placeholder token + `model_providers.kaya` block) into the official base
`$CODEX_HOME/config.toml` in addition to the `kaya.config.toml` profile — bare
`codex` (including sessions spawned by the desktop app) also routes through the
gateway. **Snapshot first**: the corresponding base keys are snapshotted before
takeover; three restore paths are covered — turning the switch off / detaching
"Attach via gateway" / stopping the gateway or exiting the app (graceful
write-back) / boot reconcile after a crash — each restoring user values from the
snapshot with current-wins merge (missing entries only). The catalog pointer
still targets `$CODEX_HOME/kaya-model-catalog.json` (full catalog: native
Responses rows + Chat adapter rows, `context_window` default fallback 128k; the
vision modality field is currently inherited from the donor — **pending
real-device verification**, a wrong field name breaks catalog parsing).

### Verified CLI facts (local `codex --help`, 0.153.4; **excerpt** — full subcommand/flag tables in developer-commands.md)

codex is OpenAI's command-line coding agent (Rust alt-screen TUI). Interactive session:

```
codex [PROMPT] [-m MODEL] [-s SANDBOX_MODE] [-a APPROVAL_POLICY] \
      [-C DIR] [--add-dir DIR] [-c key=value] [--oss|--local-provider lmstudio|ollama]
```

- `-m/--model NAME`: model for this session; `-c key=value`: override any `~/.codex/config.toml` value (dotted path).
- `-s/--sandbox`: sandbox policy for model-generated commands: `read-only` / `workspace-write` / `danger-full-access`.
- `-a/--ask-for-approval`: `on-request` (model decides when to ask) / `never` (never ask; failures go back to the model).
- `--search`: enable live web search (native web_search tool, no per-call approval).
- Subcommands (excerpt): `exec` (non-interactive one-shot, alias `e`), `review`, `login`/`logout`, `mcp`, `mcp-server`, `resume`/`fork`, `completion`, `update`, `doctor`, `sandbox`, `app` (desktop app), `apply` (git-apply the latest diff).
- Config lives at `~/.codex/config.toml`; first entry into a directory shows a trust prompt ("Do you trust the contents of this directory?"), persisted per path in the config's projects table.

### Observed TUI facts (2026-09-08, 0.153.4, alt-screen)

- The idle composer shows the placeholder `› Ask Codex to do anything`; the header shows the current model with `/model to change`.
- Command-approval dialog: `Would you like to run the following command?` + `$ <cmd>` + numbered options `1. Yes, proceed (y)` / `2. Yes, and don't ask again …` / `3. No, and tell Codex what to do differently (esc)`. Answer with `1`/`2`/`3` or `y`/`p`/`esc`.
- While a turn runs, the bottom shows a `Working (Ns • esc to interrupt)` timer line; interrupt with `esc`.

### Driving notes (for kaya)

- Sending a command = terminal_write the `/xxx` text with a trailing `\n` (trailing newline = typed + submitted; kaya converts it to Enter). kaya's split write of body and submit key applies to codex as-is.
- Approval dialogs are **the user's call**: read and report, never approve on their behalf.
- `/model`, `/permissions` etc. open interactive lists/popups: after writing, wait and re-read the screen via terminal_read before the next step.
- **Never invent commands**: any /command or keybinding not listed here or in the snapshots is unknown; the full slash-command table is in developer-commands.md — check it before answering.
- When the user explicitly asks to change config, use kaya's agent_config tool (or point them to the Agents panel) — never edit files on your own. **There are two classes of denied keys with different destinations**: execution/escalation keys (`approval_policy` / `sandbox_mode` / `sandbox_workspace_write` / `rules` / `mcp_servers` / `notify` / `projects`) → tell the user to edit config.toml by hand; model/provider keys (`model` / `model_provider` / `model_providers` / `model_catalog_json`) → never send the user off to hand-edit files, point them at the **model library**: add or edit the entry under Settings → Models, then bind it to codex with Use in the Agents panel.
