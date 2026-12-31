# OpenCode 驾驶参考 / Driving Reference

> 供 kaya(kaya chat 的 LLM)查阅与驾驶 opencode tab。只收录已核实的事实。
> 本文件是索引:一句话答案 + 指向同目录可选的官方文档快照(不随仓库提交,
> 构建前可按需运行 `node scripts/fetch-agent-docs.mjs` 本地抓取并自动内嵌,
> 每页头部标注来源与抓取日期)。本地未抓取详情页或文档未写的内容一律不编。
>
> 最后核实 / Last verified:2026-08-20

---

## 中文参考

### 模式 / agent 概念

opencode 内置两个 primary agent,用 **Tab 键**循环切换(`shift+tab` 反向):

- **build**:默认 agent,全部工具可用,直接改代码、跑命令。
- **plan**:只读受限 agent——文件编辑和 bash 默认都要逐项批准(ask),用于分析/规划不落地改动。

用户说「切成计划/只读模式」= 切到 plan agent;「恢复直接改」= 切回 build。当前 agent 显示在 TUI 界面里(terminal_read 确认)。详见 agents-config.md。

### 核心意图 → 命令转译表

| 用户意图 | 一句话答案 | 详情 |
|---|---|---|
| 设置目标 | **无专用命令**(官方 TUI 斜杠命令清单里没有 /goal 或等价物);惯例是把目标与验收标准写进项目 AGENTS.md(rules 机制),或直接在提示里说明 | tui.md、rules.md |
| 换模型 | `/models`(列出并选择可用模型) | tui.md、models.md |
| 清上下文 | `/new`(别名 `/clear`)开新会话 | tui.md |
| 压缩上下文 | `/compact`(别名 `/summarize`) | tui.md |
| 权限/审批模式切换 | 按键 **Tab** 在 build ↔ plan agent 间循环(plan = 编辑/bash 默认逐项 ask);细粒度 allow/ask/deny 在 `opencode.json` 的 `permission` 字段 | agents-config.md、keybinds.md、permissions.md |
| 登录 | `/connect`(选择 provider 并添加 API key) | tui.md |
| 查看帮助 | `/help` | tui.md |

### 其他常用意图

| 用户意图 | 转译为 | 详情 |
|---|---|---|
| 撤销上一条消息(含文件改动,基于 git) | `/undo` | tui.md |
| 重做 | `/redo` | tui.md |
| 浏览/切换历史会话 | `/sessions`(别名 `/resume`、`/continue`) | tui.md |
| 生成项目 AGENTS.md | `/init` | tui.md |
| 退出 | `/exit`(别名 `/quit`、`/q`) | tui.md |
| 自定义斜杠命令 | `.opencode/commands/*.md` 或 config 的 `command` 字段 | commands.md |
| 配置文件(opencode.json) | — | config.md |
| 键位绑定(默认 ctrl+x leader) | — | keybinds.md |
| MCP 服务器 / 插件 / 主题 | — | mcp-servers.md、plugins.md、themes.md |
| CLI 启动参数 | — | cli.md |
| 故障排除 | — | troubleshooting.md |

### 按键与交互

- `Tab`:循环切换 primary agent(build ↔ plan);命令面板快捷键以 `ctrl+x` 为前导(如 `ctrl+x m` = /models、`ctrl+x c` = /compact),`ctrl+p` 打开命令面板。
- `@`:引用文件(也可以 @ 提及 subagent);`!`(消息开头):跑 shell 命令,输出并入对话。
- 权限批准弹层在 plan 模式或未 allow 的操作上出现,**由用户决策**(kaya 驾驶纪律:只读画面报状态,不代为批准)。

### 驾驶注意(给 kaya)

- 发命令 = terminal_write 写入 `/xxx\n`(`\n` 收尾 = 打字并提交,kaya 会转成 Enter)。
- terminal_write 的 key 枚举只有 enter/esc/up/down/left/right/tab/backspace,**没有 ctrl 前导键**——`ctrl+x …` 快捷键发不了,一律用斜杠命令等价物。
- `/models`、`/sessions` 打开交互列表:`key=up/down` 移动、`key=enter` 确认,操作后 terminal_read 核对。
- 用户明确要求改配置时走 kaya 的 agent_config 工具,不要自己改文件 —— **模型 / 供应商键除外**:`provider` / `model` 是拒改键(agent 配置文件是模型库的投影),模型统一在**模型库**管理:在「设置 → 模型」新增 / 修改条目,再到 Agents 面板点「使用」绑定给 opencode;不要引导用户手编 `opencode.json`。

### Windows 已知问题(2026-08-26 真机确认)

- **zh-CN Windows 上工具输出中文乱码(GBK mojibake)**:opencode 的 shell 工具 spawn 的子进程(Windows PowerShell 5.1)按系统 ANSI 代码页(936/GBK)写重定向输出,opencode 按 UTF-8 解码 → 工具结果里的中文(如 PowerShell 错误消息)显示为乱码。这是 **opencode 侧缺陷,与 kaya 无关**(kaya 自己的 PTY 会话与 run_shell 均已强制 UTF-8);上游多个修复 PR(如 #23635 / #31297 / #36608)截至 2026-08-26 均未合并。
- **规避**:安装 pwsh 7 并确保在 PATH(opencode 选 shell 的顺序是 pwsh → powershell → git-bash → cmd,pwsh 7 重定向输出默认 UTF-8);或把 shell 配成 git-bash。显示乱码只是展示问题,不损坏文件;但若 AI 据此重写文件内容需警惕二次损坏。

---

## English Reference

### Mode / agent concepts

OpenCode ships two built-in primary agents; the **Tab key** cycles between them (`shift+tab` reverses):

- **build**: the default agent, all tools enabled — edits code and runs commands directly.
- **plan**: a restricted read-only agent — file edits and bash default to `ask`; for analysis/planning without landing changes.

"Switch to plan / read-only mode" = the plan agent; "go back to editing" = the build agent. The active agent is shown in the TUI (verify via terminal_read). See agents-config.md.

### Core intents → commands

| User intent | One-line answer | Details |
|---|---|---|
| Set a goal | **No dedicated command** (the official TUI slash-command list has no /goal or equivalent); the convention is to write the objective and acceptance criteria into the project AGENTS.md (rules mechanism) or state them in the prompt | tui.md, rules.md |
| Switch model | `/models`(list & pick) | tui.md, models.md |
| Clear context | `/new`(alias `/clear`) | tui.md |
| Compact context | `/compact`(alias `/summarize`) | tui.md |
| Switch permission mode | **Tab** cycles build ↔ plan agents (plan defaults edits/bash to `ask`); fine-grained allow/ask/deny lives in the `permission` field of `opencode.json` | agents-config.md, keybinds.md, permissions.md |
| Login | `/connect`(pick a provider and add its API key) | tui.md |
| Help | `/help` | tui.md |

### More common intents

| User intent | Translate to | Details |
|---|---|---|
| Undo last message (incl. file changes, git-based) | `/undo` | tui.md |
| Redo | `/redo` | tui.md |
| Browse / switch sessions | `/sessions`(aliases `/resume`, `/continue`) | tui.md |
| Generate project AGENTS.md | `/init` | tui.md |
| Exit | `/exit`(aliases `/quit`, `/q`) | tui.md |
| Custom slash commands | `.opencode/commands/*.md` or the config `command` field | commands.md |
| Config file (opencode.json) | — | config.md |
| Keybindings (default ctrl+x leader) | — | keybinds.md |
| MCP servers / plugins / themes | — | mcp-servers.md, plugins.md, themes.md |
| CLI launch flags | — | cli.md |
| Troubleshooting | — | troubleshooting.md |

### Keys & interaction

- `Tab`: cycle primary agents (build ↔ plan); command keybinds use the `ctrl+x` leader (e.g. `ctrl+x m` = /models, `ctrl+x c` = /compact); `ctrl+p` opens the command palette.
- `@`: file references (also @-mention subagents); `!` at message start: run a shell command, output joins the conversation.
- Permission prompts appear in plan mode or for non-allowed operations; **they are the user's call** (driving discipline: read and report, never approve on their behalf).

### Driving notes (for kaya)

- Sending a command = terminal_write the `/xxx` text with a trailing `\n` (trailing newline = typed + submitted, kaya converts it to Enter).
- terminal_write's key enum has enter/esc/up/down/left/right/tab/backspace only — **no ctrl leader** — so `ctrl+x …` chords can't be sent; always use the slash-command equivalent.
- `/models`, `/sessions` open interactive lists: move with `key=up/down`, confirm with `key=enter`, verify via terminal_read afterwards.
- When the user explicitly asks to change config, use kaya's agent_config tool — never edit files on your own. **Model/provider keys are the exception**: `provider` / `model` are denied (an agent config file is a projection of the model library). Models are managed in the **model library** only: add or edit the entry under Settings → Models, then bind it to opencode with Use in the Agents panel; never tell the user to hand-edit `opencode.json`.

### Known Windows issue (confirmed on real hardware 2026-08-26)

- **Garbled Chinese (GBK mojibake) in tool output on zh-CN Windows**: opencode's shell tool spawns child processes (Windows PowerShell 5.1) that write redirected output in the system ANSI codepage (936/GBK), while opencode decodes as UTF-8 → Chinese text in tool results (e.g. PowerShell error messages) renders as mojibake. This is an **opencode-side defect, not kaya's** (kaya's own PTY sessions and run_shell already force UTF-8); several upstream fix PRs (e.g. #23635 / #31297 / #36608) were still unmerged as of 2026-08-26.
- **Workaround**: install pwsh 7 and make sure it's on PATH (opencode picks shells in the order pwsh → powershell → git-bash → cmd; pwsh 7 defaults to UTF-8 for redirected output), or configure git-bash as the shell. The mojibake is display-only and doesn't corrupt files — but beware secondary corruption if the AI rewrites file content based on garbled reads.
