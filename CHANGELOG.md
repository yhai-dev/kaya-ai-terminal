# Changelog

> 版本号倒序排列。版本号在 `package.json`、`package-lock.json`、`src-tauri/Cargo.toml`、`src-tauri/tauri.conf.json`、`src-tauri/tauri.intl.conf.json`、`src-tauri/tauri.intl.dev.conf.json` 与 `Cargo.lock` 之间保持同步。

## v4.0.0-rc.3（2027-01-01）

### 终端输入与 IME 修复

- 修复合成按键连发失控（synthetic key-repeat runaway）问题，在失焦、切窗或输入状态切换时可靠收敛连发状态。
- 允许在 IME 组合态下手动触发 `Ctrl+C` 中断，并同步对齐 Windows 选区复制与 IME 手动 `Ctrl+C` 判定逻辑。

### 后台终端宿主（`kaya-pty-host`）可靠性增强

- 为 `kaya-pty-host` 与 `pane_writer` 增加有界 PTY 写入保护，修复跨 IPC 分片读取（mid-frame read slices）时的帧解析中断，并在 GUI 干净轮换后重置高水位标记。
- 支持在 `WriteInput` 遇到瞬时传输断开后自动重连存活的 `kaya-pty-host` 并重新挂载活跃 UI 窗格；断连期间已退出的窗格补发 EOF 并在重连时对账清理孤儿会话。

## v4.0.0-rc.2（2026-12-30）

### 公开源码发布（ELv2）

- 以 **Elastic License 2.0 (ELv2)** 首次在 `yhai-dev/kaya-ai-terminal` 公开 Kaya 客户端与核心工作区源码，补充 `LICENSE`、`TRADEMARKS.md`、`THIRD_PARTY_NOTICES.md`、`SECURITY.md` 与 `CONTRIBUTING.md`。
- 将第三方编程 Agent 文档快照移出版本控制，改为构建期按需执行 `node scripts/fetch-agent-docs.mjs` 本地拉取，仓库内仅保留 Kaya 原创的 4 份 `docs/agents/*/INDEX.md`。
- 将开发与测试 staging 端点参数化为编译期环境变量（未配置时回退正式域名并 fail-closed 保护 `kaya://` 回调与凭据域隔离）。
- 启用基于 GitHub 官方标准 Runner（Linux / macOS / Windows）的跨平台 CI 与最小权限 Release 锚点工作流，商业签名与公证保持与源码仓库物理隔离。

### 终端与后台保活（macOS）

- macOS 默认启用本机托管终端宿主（`kaya-pty-host`）：常规退出（`⌘Q` / 关闭窗口）、重启或应用内升级时保留运行中的终端、TUI 与编程 Agent，重新打开后自动接回实时画面与滚动历史；关闭单个标签页/窗格显式终止对应会话。
- 新增「退出并结束所有终端」（`⌥⌘Q`）应用菜单与「设置 → 语言与终端 → 后台终端保持运行」状态管理。
- 新增可滚动的「Tab 总览」视图（实时只读分屏缩略图、项目/Agent 状态/关键词筛选、共享屏幕「隐藏画面」、新建 Tab / 项目启动与可选初始任务草稿）。

### 国际版

- 国际版（`intl`）服务端点、更新源、登录与用量上报地址及产品文案切换为 `yhai.dev`。
