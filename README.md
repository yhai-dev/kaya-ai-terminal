# kaya

> **为 AI 开发者打造的 AI 终端**

[English](./README.en.md) · [用户手册](./docs/PRODUCT.md) · [隐私与安全设计](./docs/PRIVACY.md) · [安全披露](./SECURITY.md) · [贡献指南](./CONTRIBUTING.md)

> **开源与许可声明（Source-Available · ELv2）**：本仓库采用 **[Elastic License 2.0 (ELv2)](./LICENSE)** 发布。你可以自由查看、研究、修改和从源码构建 Kaya，但不得将其作为托管服务向第三方提供，亦不得绕过、禁用或篡改许可与访问控制机制。商标与品牌资产受 [TRADEMARKS.md](./TRADEMARKS.md) 保护，第三方依赖归属见 [THIRD_PARTY_NOTICES.md](./THIRD_PARTY_NOTICES.md)。

Kaya 是一个运行在你自己 Mac 上、为 AI 开发者打造的 AI 终端。在完整原生终端（macOS `zsh`）的基础上，集成**模型管理、编程 Agent 管理、安全网关和 AI 大脑**四项核心能力：同一个界面里，一边是你的真实终端，一边是与 AI 的协同对话；多个标签页各自持有独立 PTY，支持并行运行与指挥 Claude Code、Codex、OpenCode、Kimi Code 等编程 Agent。

## 核心能力与完整终端

| 核心能力 | 说明 |
|---|---|
| **模型管理与多供应商** | 统一模型库（供应商 → 模型两层，内置 200+ 供应商目录），支持自备 API Key、供应商 OAuth、自定义兼容端点与本地 Ollama，凭据仅存系统钥匙串 |
| **编程 Agent 管理** | 后台安装、配置与更新 Claude Code / Codex / OpenCode / Kimi Code，在独立标签页并行运行并通过 `@` 或 `/agents` 协同 |
| **安全网关（本机模型网关）** | 内部回环监听默认常驻，为 Kaya 对话及相关模型调用提供统一出口（故障零直连回退）；外部编程 Agent 接入默认关闭、可随时开关，支持出站可逆脱敏与保护记录查看 |
| **AI 大脑** | 结合终端上下文解释命令、错误与方案；开启 Coding 模式并经逐标签页授权后，可代为向受支持的编程 Agent 输入指令、交接任务与上下文 |

**完整终端是基础**：保留 `zsh`、shell 配置、alias、多标签页、分屏、Tab 总览与 macOS 后台终端保活（`kaya-pty-host`）。完整功能说明请阅读 [用户手册](./docs/PRODUCT.md)，五道隐私防线与数据边界请阅读 [docs/PRIVACY.md](./docs/PRIVACY.md)。

## 下载官方构建

官方经 Apple Developer ID 签名并公证的 **macOS Universal（Apple Silicon + Intel）** 安装包请前往官方下载页获取：

- 国内版下载页：[www.yunhouai.com/download](https://www.yunhouai.com/download)
- 国际版下载页：[yhai.dev/download](https://yhai.dev/download)

> 后续新版本发布时也将同步上架 [GitHub Releases](https://github.com/yhai-dev/kaya-ai-terminal/releases)。

桌面 Chat 使用官方账号登录与订阅/试用服务，纯终端标签页可独立使用。

## 从源码构建与本地开发

### 前置依赖

- **Node.js 20+**（使用 `npm ci`，**不要**使用 `npm install` 或 `pnpm`）
- **Rust 工具链**：仓库通过 [`rust-toolchain.toml`](./rust-toolchain.toml) 锁定版本（`1.96.0`，含 `rustfmt` 与 `clippy`）
- **macOS 桌面构建**：Xcode Command Line Tools（用于 Tauri 2 与本机 helper 构建）

### 安装与启动

```bash
git clone https://github.com/yhai-dev/kaya-ai-terminal.git
cd kaya-ai-terminal

# package.json 声明了 packageManager，先关闭 corepack 以便 npm ci 直接读取 package-lock.json
corepack disable
npm ci

# （可选）按需在本地拉取第三方编程 Agent 文档快照（不入库，构建时自动嵌入）
node scripts/fetch-agent-docs.mjs

# 启动隔离开发模式（独立 profile HOME、端口、identifier 与钥匙串命名空间，不与正式版冲突）
npm run tauri:dev
```

### 测试与构建命令

```bash
npx tsc --noEmit               # 前端 TypeScript 类型检查
npm test                       # Node 脚本测试 + Vitest 前端单测
npm run test:e2e               # Playwright E2E（Mock Tauri + Mock LLM）
cargo fmt --all -- --check     # Rust 格式检查
cargo test --workspace         # Rust 全工作区测试
npm run tauri build            # 本地单架构 Tauri 打包检查（非官方签名产物）
```

### Headless CLI（`kaya-cli`）

`kaya-cli` 为同一核心引擎的无界面终端版本（支持 Linux / macOS），直接从源码安装：

```bash
cargo install --path crates/kaya-cli
```

详细用法见 [crates/kaya-cli/README.md](./crates/kaya-cli/README.md)。

## 项目结构

```text
kaya-ai-terminal/
├── src/                      # React 19 + TypeScript + Vite 前端
├── src-tauri/                # Tauri 2 桌面宿主壳（IPC 命令、认证、更新、菜单）
├── crates/
│   ├── kaya-core/            # Tauri 无关核心：LLM 循环、隐私脱敏管道、模型网关、PTY、审计
│   ├── kaya-cli/             # Headless CLI (`kaya`)
│   ├── kaya-pty-protocol/    # 托管终端宿主协议定义
│   ├── kaya-pty-host/        # macOS 后台保活 PTY 守护进程
│   └── kaya-agent-observer/  # 编程 Agent 原生状态观测 helper
├── docs/
│   ├── PRODUCT.md            # 双语用户手册
│   ├── PRIVACY.md            # 隐私与安全边界（中文）
│   ├── PRIVACY.en.md         # Privacy & Security design (English)
│   └── agents/*/INDEX.md     # Kaya 原创 Agent 索引（详细快照本地按需拉取）
└── tests/e2e/                # Playwright E2E 测试
```

## 安全与贡献

- **安全漏洞披露**：请勿在公开 Issue 中披露安全漏洞，请参阅 [SECURITY.md](./SECURITY.md)。
- **参与贡献**：提交 PR 前请阅读 [CONTRIBUTING.md](./CONTRIBUTING.md)（含开发环境、测试要求与 Contributor License Agreement）。
- **许可与商标**：[LICENSE](./LICENSE) · [TRADEMARKS.md](./TRADEMARKS.md) · [THIRD_PARTY_NOTICES.md](./THIRD_PARTY_NOTICES.md)
