# Kaya 品牌母版（C1 Official Master · 身识）

本目录是 **Kaya（AI Terminal for Developers）** 最新正式版图标（C1 Official Master，圆点居中、饱满金珠）的完整母版（共 31 个资产文件），供桌面端 Tauri 打包和前端替换使用。

| 目录 | 内容 | 推荐在仓库中的替换目标 |
|---|---|---|
| `macos/Kaya.icns` | Apple HIG 规范 macOS 应用图标（824/1024 留白 + 阴影，含 10 尺寸槽位） | `src-tauri/icons/icon.icns` |
| `macos/kaya-macos-dock-1024.png` | macOS Dock 1024×1024 透明底母图 | Dock 预览 / `tauri icon` 源图（macOS 侧） |
| `macos/menubar/` | `kaya-menubar-template{,@2x,@3x}.png`（18/36/54px 纯黑透明底模板） | macOS 顶部菜单栏 / Tray 模板图标 |
| `png/` | `kaya-icon-dark-{32..1024}.png`、`light-{256..1024}.png`、无框 `mark-*-1024.png` | `src-tauri/icons/`（或用 `kaya-icon-dark-1024.png` 跑 `npx tauri icon` 生成全平台槽位）、`src/assets/kaya-logo.png`、`src-tauri/assets/` |
| `svg/` | `kaya-icon-{dark,light,mono-dark,mono-light}.svg`、`mark-{color,black,white}.svg`、`wordmark-{dark,light}.svg`、`menubar-template.svg` | `src/assets/kaya-icon.svg`（对应 `svg/kaya-icon-dark.svg`） |
| `web/` | `favicon.svg`（自适应深浅色）、`favicon-16x16.png`、`favicon-32x32.png`、`apple-touch-icon.png` | Web / 预览页 favicon |

> 注：仓库中的 `src-tauri/icons/`、`src-tauri/assets/`、`src/assets/` 与 `public/` 已按本目录母版资产同步替换；后续若需更新应用图标或品牌资源，请先更新本目录母版再同步生成上述目标文件。
