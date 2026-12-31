本目录由 scripts/build-pty-host.mjs 在 macOS 构建时生成独立无头 PTY 宿主二进制与校验清单。
二进制和清单不提交版本库；非 macOS 平台跳过构建，终端回退到进程内 PTY。
