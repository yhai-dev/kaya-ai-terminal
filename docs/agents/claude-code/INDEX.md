# Claude Code 驾驶参考 / Driving Reference

> 供 kaya(kaya chat 的 LLM)查阅与驾驶 claude-code tab。只收录已核实的事实。
> 本文件是索引:一句话答案 + 指向同目录可选的官方文档快照(不随仓库提交,
> 构建前可按需运行 `node scripts/fetch-agent-docs.mjs` 本地抓取并自动内嵌,
> 每页头部标注来源与抓取日期)。本地未抓取详情页或文档未写的内容一律不编。
>
> 最后核实 / Last verified:2026-08-25

---

## 中文参考

### 核心意图 → 命令转译表

| 用户意图 | 一句话答案 | 详情 |
|---|---|---|
| 设置目标 | `/goal <条件>`:goal 模式,每轮结束后由模型评估条件是否达成,未达成就自动继续;`/goal clear` 提前清除 | goal.md |
| 换模型 | `/model`(打开选择器) | commands.md |
| 清上下文 | `/clear` 清空对话重来 | commands.md |
| 压缩上下文 | `/compact`(可带保留指令参数) | commands.md |
| 权限/审批模式切换 | 按键 **Shift+Tab** 循环(default → acceptEdits → plan;部分版本还有 bypassPermissions/auto),底部状态栏显示当前模式 | interactive-mode.md |
| 登录 | `/login` 登录 Anthropic 账户;`/logout` 登出 | commands.md |
| 查看帮助 | `/help` | commands.md |

### 其他常用意图

| 用户意图 | 转译为 | 详情 |
|---|---|---|
| 查看/修改权限规则(allow/deny) | `/permissions` | commands.md |
| 回溯对话/代码 | `/rewind`(或双击 `Esc`) | commands.md |
| 查看状态(版本/模型/账户) | `/status` | commands.md |
| 查看 token 用量/费用 | `/cost`、`/usage` | commands.md |
| 生成项目 CLAUDE.md | `/init` | commands.md |
| 编辑 CLAUDE.md 记忆 | `/memory` | commands.md |
| 管理 MCP 服务器 | `/mcp` | commands.md |
| 代码审查 | `/review` | commands.md |
| vim 输入模式 | `/vim` | commands.md |
| 键位绑定与自定义 | — | keybindings.md |
| 安装/登录/报错排查 | — | troubleshooting.md |
| 接第三方 Anthropic 兼容端点(DeepSeek 等) | `~/.claude/settings.json` 的 `env` 块设 `ANTHROPIC_BASE_URL` / `ANTHROPIC_AUTH_TOKEN` / `ANTHROPIC_MODEL`;kaya 面板选 DeepSeek（Anthropic 兼容）preset 即写入 | model-config.md, env-vars.md |

### 按键与交互

- `Shift-Tab`:循环权限模式;`Esc`:中断当前响应;`Esc Esc`:回溯(rewind)。
- `!`(消息开头):bash 模式,直接跑 shell 命令并把输出并入上下文。
- `@`:引用文件(模糊搜索);`#`(消息开头):快速写入 CLAUDE.md 记忆。
- 权限确认弹层用数字/方向键选择;**这类确认由用户决策,驾驶者只读画面报状态,不代为批准**(kaya 驾驶纪律)。

### 驾驶注意(给 kaya)

- 发命令 = terminal_write 写入 `/xxx\n`(`\n` 收尾 = 打字并提交,kaya 会转成 Enter)。
- `/model`、`/permissions` 等打开交互选择器:用 `key=up/down` 移动、`key=enter` 确认,操作后 terminal_read 读画面核对。
- Shift+Tab 是按键不是命令:terminal_write 的 key 枚举**没有 shift 修饰键**,发不出 Shift+Tab。需要切权限模式时,告知用户在 tab 里按 Shift+Tab。
- 命令表以 commands.md 快照为准;新版本可能新增命令,拿不准用 `/help` 或 terminal_read 看界面。
- **kaya 启动的 claude 恒带 `--settings "$HOME/.kaya/agents/claude/settings.json"`**(2026-10-19 全量目录接管):`--settings` 优先级高于 user / project / local 三层,隔离文件内容与 user settings 的 `env` + `modelPicker` 逐字相同 —— kaya 托管的网关形态(回环 base_url + `kaya/<slug>` 别名 + 占位 token + 全量 picker 行)对 kaya 启动的会话保证生效;用户在 kaya 之外手工启动的 claude(不带 `--settings`)不在保证范围,读的是 user settings 里同款的 env/modelPicker(接管期两者一致,但漂移裁决与强制层级只覆盖 `--settings` 路径)。旧版本 claude 对 `--settings` 的兼容下限**待真机核验**。
- **接管期删除用户自有 `ANTHROPIC_API_KEY` 以「删了能恢复」为前提**(2026-10-20):kaya 写入 `ANTHROPIC_AUTH_TOKEN` 后会移除与之冲突的用户 `ANTHROPIC_API_KEY` —— 接入前先把你的原值存进本地快照(**真拍**:无 kaya 标记 = 盘上是你的配置 → 逐字入快照),所以**断开接入时原样写回**;只有确实存不下来(快照里没有 / 是旧值)时才**保留**并留痕 `claude_user_api_key_kept:claude-code`。(该键始终不属于 kaya 托管字段,清 key / 撤除都不动它。)

---

## English Reference

### Core intents → commands

| User intent | One-line answer | Details |
|---|---|---|
| Set a goal | `/goal <condition>`: goal mode — after each turn a model checks whether the condition holds and Claude keeps going until it's met; `/goal clear` removes it early | goal.md |
| Switch model | `/model`(opens a picker) | commands.md |
| Clear context | `/clear` | commands.md |
| Compact context | `/compact`(optional focus instructions) | commands.md |
| Switch permission mode | **Shift+Tab** cycles modes (default → acceptEdits → plan; some versions add bypassPermissions/auto); current mode shown in the status line | interactive-mode.md |
| Login | `/login` to sign in to an Anthropic account; `/logout` to sign out | commands.md |
| Help | `/help` | commands.md |

### More common intents

| User intent | Translate to | Details |
|---|---|---|
| View/edit permission rules | `/permissions` | commands.md |
| Rewind conversation/code | `/rewind`(or double-`Esc`) | commands.md |
| Status (version/model/account) | `/status` | commands.md |
| Token usage / cost | `/cost`, `/usage` | commands.md |
| Generate project CLAUDE.md | `/init` | commands.md |
| Edit CLAUDE.md memory | `/memory` | commands.md |
| Manage MCP servers | `/mcp` | commands.md |
| Code review | `/review` | commands.md |
| Vim input mode | `/vim` | commands.md |
| Keybindings & customization | — | keybindings.md |
| Install/login/error fixes | — | troubleshooting.md |
| Use a third-party Anthropic-compatible endpoint (e.g. DeepSeek) | Set `ANTHROPIC_BASE_URL` / `ANTHROPIC_AUTH_TOKEN` / `ANTHROPIC_MODEL` in the `env` block of `~/.claude/settings.json`; kaya's DeepSeek (Anthropic) provider preset writes exactly these | model-config.md, env-vars.md |

### Keys & interaction

- `Shift-Tab`: cycle permission modes; `Esc`: interrupt; `Esc Esc`: rewind.
- `!` at message start: bash mode — run a shell command, output joins the context.
- `@`: file references; `#` at message start: quick-add to CLAUDE.md memory.
- Permission prompts are chosen with number/arrow keys; **they are the user's call — the driver reads and reports, never approves on their behalf**.

### Driving notes (for kaya)

- Sending a command = terminal_write the `/xxx` text with a trailing `\n` (trailing newline = typed + submitted, kaya converts it to Enter).
- `/model`, `/permissions` open interactive pickers: move with `key=up/down`, confirm with `key=enter`, then verify via terminal_read.
- Shift+Tab is a key chord, not a command: terminal_write's key enum has **no shift modifier**, so it cannot be sent — ask the user to press Shift+Tab in the tab.
- The command table follows the commands.md snapshot; newer versions may add commands — when unsure, use `/help` or terminal_read the UI.
- **claude launched by kaya always passes `--settings "$HOME/.kaya/agents/claude/settings.json"`** (2026-10-19 full-catalog takeover): `--settings` outranks the user / project / local layers, and the isolation file mirrors the `env` + `modelPicker` blocks of user settings verbatim — the managed gateway form (loopback base_url + `kaya/<slug>` aliases + placeholder token + full picker rows) is guaranteed for kaya-launched sessions. claude started by hand outside kaya (without `--settings`) is outside the guarantee: it reads the same-shaped env/modelPicker in user settings (both stay identical during takeover, but drift ruling and the enforcing layer only cover the `--settings` path). The compatibility floor of `--settings` on older claude versions is **pending real-device verification**.
- **Removing the user's own `ANTHROPIC_API_KEY` during takeover requires that it is restorable** (2026-10-20): after kaya writes `ANTHROPIC_AUTH_TOKEN` it removes the conflicting user `ANTHROPIC_API_KEY` — but your original value is stored in a local snapshot **first** (a real capture: no kaya marker means the config is yours, so its values go into the snapshot verbatim), so **detaching writes it back**; only when it genuinely cannot be stored (missing from the snapshot, or a stale value) is the key **kept** and a `claude_user_api_key_kept:claude-code` warning left (that key is never a kaya-managed field: neither clearing the key nor detaching touches it).
