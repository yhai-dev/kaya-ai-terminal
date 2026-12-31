# Kimi Code 驾驶参考 / Driving Reference

> 供 kaya(kaya chat 的 LLM)查阅与驾驶 kimi-code tab。只收录已核实的事实。
> 本文件是索引:一句话答案 + 指向同目录可选的官方文档快照(不随仓库提交,
> 构建前可按需运行 `node scripts/fetch-agent-docs.mjs` 本地抓取并自动内嵌,
> 每页头部标注来源与抓取日期)。本地未抓取详情页或文档未写的内容一律不编。
>
> 最后核实 / Last verified:2026-08-20

---

## 中文参考

### 核心意图 → 命令转译表

| 用户意图 | 一句话答案 | 详情 |
|---|---|---|
| 设置目标 | `/goal <目标>`:goal 模式,跨轮次自动持续推进直到目标达成;`/goal status`/`pause`/`resume`/`cancel`/`replace`/`next` 管理目标 | slash-commands.md |
| 换模型 | `/model`(切换当前会话模型) | slash-commands.md |
| 清上下文 | `/new`(别名 `/clear`)开新会话、丢弃当前上下文 | slash-commands.md |
| 压缩上下文 | `/compact`(可带保留指令参数) | slash-commands.md |
| 权限/审批模式切换 | `/permission` 打开选择器选权限模式;`/auto` 自动权限模式;`/yolo`(别名 `/yes`)跳过常规工具审批;`/plan` 或 **Shift+Tab** 开关计划模式 | slash-commands.md、keyboard.md |
| 登录 | `/login`(Kimi Code 走 OAuth device-code;Kimi Platform 走 API key);`/logout` 清除凭证 | slash-commands.md |
| 查看帮助 | `/help`(打开内置快捷键参考) | slash-commands.md、keyboard.md |

### 其他常用意图

| 用户意图 | 转译为 | 详情 |
|---|---|---|
| 恢复/浏览历史会话 | `/sessions`(别名 `/resume`) | slash-commands.md、sessions.md |
| 撤销最近输入 | `/undo`(可带条数) | slash-commands.md |
| 查看用量/配额 | `/usage` | slash-commands.md |
| 查看当前状态 | `/status` | slash-commands.md |
| 打开设置面板 | `/settings`(别名 `/config`) | slash-commands.md、config-files.md |
| 生成项目 AGENTS.md | `/init` | slash-commands.md |
| 退出 | `/exit`(别名 `/quit`、`/q`) | slash-commands.md |
| CLI 启动参数(`--auto` / `-y` / `--plan` / `-m` 等) | — | kimi-command.md |
| 快捷键全表 | — | keyboard.md |
| 配置文件 / 环境变量 / provider | — | config-files.md、env-vars.md、providers.md |
| MCP / hooks / 插件 / skills / 主题 | — | mcp.md、hooks.md、plugins.md、skills.md、themes.md |

### 按键与交互

- `Shift-Tab`:切换 Plan 模式;`Esc` / `Ctrl-C`:中断流式输出;`Ctrl-S`:流式中途插入 steer 消息。
- `!`(空输入框时):进入 shell 模式,直接跑终端命令;`↑` / `↓`:浏览输入历史。
- 审批弹层:`↑`/`↓` 移动,`Enter` 确认,`1`~`9` 直选,`Esc`/`Ctrl-C` 拒绝。

### 驾驶注意(给 kaya)

- **idle-only 命令**:`/new`、`/compact`、`/undo`、`/init` 等只能在空闲态执行;agent 流式输出时会被拦,先发 `Esc` 中断再发命令。`/auto`、`/yolo`、`/plan`、`/model` 等模式类命令随时可用(slash-commands.md 的 Always available 列)。
- 发命令 = terminal_write 写入 `/xxx\n`(`\n` 收尾 = 打字并提交,kaya 会转成 Enter;注意 `\n` 本身在输入框里是 Ctrl-J 换行,不是提交)。多行消息的内部换行保留、结尾换行提交。
- `/model`、`/permission`、`/sessions` 是交互选择器:`key=up/down` 移动、`key=enter` 确认,选完 terminal_read 核对。
- 启动参数佐证:`kimi --auto`、`-y/--yolo`、`--plan`、`-m <model>`(详见 kimi-command.md)。

---

## English Reference

### Core intents → commands

| User intent | One-line answer | Details |
|---|---|---|
| Set a goal | `/goal <objective>`: goal mode — keeps working across auto-continuing turns until the objective is met; manage with `/goal status`/`pause`/`resume`/`cancel`/`replace`/`next` | slash-commands.md |
| Switch model | `/model` | slash-commands.md |
| Clear context | `/new`(alias `/clear`)starts a fresh session, discarding context | slash-commands.md |
| Compact context | `/compact`(optional keep-instruction argument) | slash-commands.md |
| Switch permission mode | `/permission` picker; `/auto` auto mode; `/yolo`(alias `/yes`)skips regular tool approvals; `/plan` or **Shift+Tab** toggles plan mode | slash-commands.md, keyboard.md |
| Login | `/login`(OAuth device-code for Kimi Code, API key for Kimi Platform); `/logout` clears credentials | slash-commands.md |
| Help | `/help`(opens the built-in shortcut reference) | slash-commands.md, keyboard.md |

### More common intents

| User intent | Translate to | Details |
|---|---|---|
| Browse / resume sessions | `/sessions`(alias `/resume`) | slash-commands.md, sessions.md |
| Undo recent prompts | `/undo`(optional count) | slash-commands.md |
| Usage / quota | `/usage` | slash-commands.md |
| Session status | `/status` | slash-commands.md |
| Settings panel | `/settings`(alias `/config`) | slash-commands.md, config-files.md |
| Generate project AGENTS.md | `/init` | slash-commands.md |
| Exit | `/exit`(aliases `/quit`, `/q`) | slash-commands.md |
| CLI launch flags (`--auto` / `-y` / `--plan` / `-m` …) | — | kimi-command.md |
| Full shortcut list | — | keyboard.md |
| Config files / env vars / providers | — | config-files.md, env-vars.md, providers.md |
| MCP / hooks / plugins / skills / themes | — | mcp.md, hooks.md, plugins.md, skills.md, themes.md |

### Keys & interaction

- `Shift-Tab`: toggle Plan mode; `Esc` / `Ctrl-C`: interrupt streaming; `Ctrl-S`: steer a running turn.
- `!` in an empty input box: shell mode; `↑` / `↓`: input history.
- Approval panel: `↑`/`↓` move, `Enter` confirm, `1`–`9` direct select, `Esc`/`Ctrl-C` reject.

### Driving notes (for kaya)

- Many commands (`/new`, `/compact`, `/undo`, `/init` …) are idle-only: blocked while the agent streams — send `Esc` first. Mode commands (`/auto`, `/yolo`, `/plan`, `/model`, …) are always available.
- Sending a command = terminal_write the `/xxx` text with a trailing `\n` (trailing newline = typed + submitted, kaya converts it to Enter; a bare `\n` in the input box is Ctrl-J newline, not submit). Multi-line messages keep internal newlines; the trailing newline submits.
- Pickers (`/model`, `/permission`, `/sessions`) are interactive UIs: move with `key=up/down`, confirm with `key=enter`, then verify via terminal_read.
