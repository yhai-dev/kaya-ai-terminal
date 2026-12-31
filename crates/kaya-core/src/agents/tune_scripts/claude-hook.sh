#!/bin/sh
# claude-hook.sh — kaya agent-tune 托管脚本(claude-code hooks)
# 用法: claude-hook.sh <Event>(SessionStart / UserPromptSubmit / Stop / Notification)
# stdin 收 hook JSON,提取元数据写状态文件(~/.kaya/agent-state/)。
# 契约:无 stdout 输出;任何失败静默退出 0(hook 失败不能阻塞 agent)。
JSON=$(cat 2>/dev/null) || JSON=""
DIR=$(CDPATH= cd -- "$(dirname -- "$0")" 2>/dev/null && pwd) || DIR=""
# 状态目录固定 $HOME/.kaya,与 Rust 侧 watcher 的解析单点一致;刻意不读
# KAYA_HOME 环境变量 —— 用户 shell 恰好导出同名变量会把状态写偏,watcher
# 静默失效(2026-10-15 review round-1 F4)。
KAYA_HOME="$HOME/.kaya"
if command -v python3 >/dev/null 2>&1 && [ -f "$DIR/kaya_tune_state.py" ]; then
  KAYA_TUNE_JSON=$JSON KAYA_TUNE_HOME=$KAYA_HOME \
    python3 "$DIR/kaya_tune_state.py" claude-code "$1"
fi
exit 0
