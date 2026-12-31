#!/bin/sh
# claude-statusline.sh — kaya agent-tune 托管脚本(claude-code statusLine)
# stdin 收 claude-code 传入的 JSON 快照,提取元数据写状态文件
# (~/.kaya/agent-state/),stdout 输出一行状态行。
# 契约:任何失败都静默退出 0 且 stdout 仍有一行兜底文本,
# 绝不让 agent TUI 因 statusline 命令失败而报错。
JSON=$(cat 2>/dev/null) || JSON=""
DIR=$(CDPATH= cd -- "$(dirname -- "$0")" 2>/dev/null && pwd) || DIR=""
# 状态目录固定 $HOME/.kaya,与 Rust 侧 watcher 的解析单点一致;刻意不读
# KAYA_HOME 环境变量 —— 用户 shell 恰好导出同名变量会把状态写偏,watcher
# 静默失效(2026-10-15 review round-1 F4)。
KAYA_HOME="$HOME/.kaya"
if command -v python3 >/dev/null 2>&1 && [ -f "$DIR/kaya_tune_state.py" ]; then
  KAYA_TUNE_JSON=$JSON KAYA_TUNE_HOME=$KAYA_HOME \
    python3 "$DIR/kaya_tune_state.py" claude-code statusline statusline
else
  # 无 python3 的降级路径:只输出静态兜底行,不写状态文件
  printf '%s\n' '🤖 claude'
fi
exit 0
