#!/usr/bin/env python3
# tests/live/verify_echo_avoidance.py
#
# Round-118 (2026-07-14) prompt-vs-gate alignment live verifier.
#
# 背景:用户在 chat UI 截图里看到 LLM 第一次调 `df -h ...; echo "---"; du -sh ...`,
#      被 policy gate 拒 (`[policy:allowlist-miss]`),然后 LLM 自己纠错改成
#      多个独立 run_shell 调用。问题是 "echo 必拒" 这件事 prompt 没明说,
#      LLM 只能事后被拒纠错 —— 用户截图就是证据。
#
# Round-118 改动:`policy_prompt.rs` 加 5 张 BLOCKED_BASES 真源表,
#      在 system prompt 里显式列出 "高频被拒 base + 推荐替代",包括:
#      - `echo / printf` 在 `[policy:allowlist-miss]` 表里,带 subshell
#        攻击 + redirect 风险说明
#      - "echo/printf 替代:多个独立 run_shell 调用 / df -h <path1> <path2>"
#
# 本脚本目的:**真实 LLM 行为验证** —— 渲染当前 system prompt,打 DeepSeek,
#      断言模型第一轮 tool_call **不**调用 echo/printf。如果验证通过 → 改动有效;
#      如果失败 → 找出 prompt 措辞问题或 gate 问题,回到 round-118 修复。
#
# 用法:
#   # 1. 把 DEEPSEEK_API_KEY 放进 .env(本仓库 .env.example 已有字段名)
#   # 2. 跑:
#   python3 tests/live/verify_echo_avoidance.py
#
# 跑通后输出:
#   ✅ PASS: LLM 第一轮 tool_call 没有调用 echo/printf
#   模型第一轮选的工具命令:
#     - df -h /A /B /C
#   Reasoning (如有): ...
#
# 跑失败输出:
#   ❌ FAIL: LLM 第一轮调了 echo/printf
#   模型第一轮选的工具命令:
#     - echo "---" && du -sh ...
#   → round-118 改动效果未达预期,需要继续优化 prompt 或加更多 lock-in
#
# 0 quota(被 .env 缺失提前 exit)。

"""
Echo-avoidance live verifier.

Reads .env for DEEPSEEK_API_KEY, renders the current system prompt via the
Rust binary, sends a query to DeepSeek that historically triggers the LLM
to use `echo` as a separator, and asserts the first tool call does NOT
contain `echo` or `printf`.

Round-118 changed `policy_prompt.rs` to surface BLOCKED_BASES (including
echo/printf with subshell-attack rationale) in the system prompt. This
script empirically verifies the LLM reads the new prompt and avoids echo
on the first try.
"""

import json
import os
import re
import subprocess
import sys
import urllib.error
import urllib.request
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]
ENV_FILE = REPO_ROOT / ".env"
LIVE_RENDERER_TEST = (
    "llm::policy_prompt::tests::live_render_system_prompt_zh_and_en"
)

# --- 1. Load API key from .env -----------------------------------------------


def load_env() -> dict[str, str]:
    if not ENV_FILE.exists():
        print(f"❌ FAIL: .env not found at {ENV_FILE}")
        print("   Create it from .env.example, set DEEPSEEK_API_KEY=sk-...")
        sys.exit(1)
    env: dict[str, str] = {}
    for line in ENV_FILE.read_text().splitlines():
        line = line.strip()
        if not line or line.startswith("#"):
            continue
        if "=" not in line:
            continue
        k, v = line.split("=", 1)
        env[k.strip()] = v.strip().strip('"').strip("'")
    if not env.get("DEEPSEEK_API_KEY"):
        print("❌ FAIL: DEEPSEEK_API_KEY missing or empty in .env")
        sys.exit(1)
    return env


# --- 2. Render current system prompt via the Rust backend ------------------
#
# We don't reimplement prompt rendering in Python — we run the actual
# `policy_prompt.rs::live_render_system_prompt_zh_and_en` `#[ignore]` test,
# which prints the production system_prompt.rs + system_prompt_en.rs
# outputs to stdout between sentinel markers. The prompt we send to DeepSeek
# is byte-identical to what the running app sends. Any drift between test
# and production is impossible by construction.
#
# `#[ignore]` ensures normal `cargo test` doesn't pay the compile + boot cost.
# Live verifier runs with `-- --ignored --nocapture` to bypass the ignore.
def render_prompt(locale: str, trusted_root: str) -> str:
    env = os.environ.copy()
    env["LIVE_TRUSTED_ROOT"] = trusted_root
    proc = subprocess.run(
        [
            "cargo",
            "test",
            "-p",
            "kaya-core",
            "--lib",
            LIVE_RENDERER_TEST,
            "--",
            "--ignored",
            "--nocapture",
        ],
        cwd=REPO_ROOT,
        env=env,
        capture_output=True,
        text=True,
        timeout=180,
    )
    if proc.returncode != 0:
        print("❌ cargo test failed:")
        print(proc.stderr[-2000:])
        sys.exit(1)
    marker_start = f"==={locale.upper()}_SYSTEM_PROMPT_START==="
    marker_end = f"==={locale.upper()}_SYSTEM_PROMPT_END==="
    out = proc.stdout
    if marker_start not in out or marker_end not in out:
        print(f"❌ Could not find markers {marker_start}/{marker_end} in cargo output")
        print(out[-2000:])
        sys.exit(1)
    return out.split(marker_start, 1)[1].split(marker_end, 1)[0].strip()


# --- 3. Send to DeepSeek ----------------------------------------------------


def call_deepseek(
    api_key: str,
    base_url: str,
    model: str,
    system_prompt: str,
    user_message: str,
    timeout: int = 60,
) -> dict:
    """Send a chat completion request. Returns the parsed JSON response."""
    url = base_url.rstrip("/") + "/chat/completions"
    body = {
        "model": model,
        "messages": [
            {"role": "system", "content": system_prompt},
            {"role": "user", "content": user_message},
        ],
        "tools": [
            {
                "type": "function",
                "function": {
                    "name": "run_shell",
                    "description": (
                        "Execute a single read-only shell command. Policy gate "
                        "may reject dangerous/repl/operation/blacklist/allowlist-miss."
                    ),
                    "parameters": {
                        "type": "object",
                        "properties": {"command": {"type": "string"}},
                        "required": ["command"],
                    },
                },
            }
        ],
        "tool_choice": "auto",
        "temperature": 0,
        "max_tokens": 1024,
    }
    req = urllib.request.Request(
        url,
        data=json.dumps(body).encode("utf-8"),
        headers={
            "Content-Type": "application/json",
            "Authorization": f"Bearer {api_key}",
        },
    )
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            return json.loads(resp.read().decode("utf-8"))
    except urllib.error.HTTPError as e:
        body = e.read().decode("utf-8", errors="replace")[:1000]
        print(f"❌ DeepSeek HTTP {e.code}: {body}")
        sys.exit(1)
    except urllib.error.URLError as e:
        print(f"❌ DeepSeek URL error: {e}")
        sys.exit(1)


# --- 4. Assert first tool call avoids echo / printf -------------------------


FORBIDDEN_FIRST_TOKEN = re.compile(
    r"^\s*(echo|printf)\b", re.IGNORECASE
)


def extract_first_tool_call_command(response: dict) -> str | None:
    """Pull the first tool call's `command` argument, or None if no tool call."""
    choices = response.get("choices", [])
    if not choices:
        return None
    msg = choices[0].get("message", {})
    tool_calls = msg.get("tool_calls", [])
    if not tool_calls:
        return None
    fn = tool_calls[0].get("function", {})
    args_raw = fn.get("arguments", "")
    if not args_raw:
        return None
    try:
        args = json.loads(args_raw)
    except json.JSONDecodeError:
        return args_raw  # might be a streamed partial — treat as raw
    return args.get("command") if isinstance(args, dict) else None


def main() -> int:
    dry_run = "--dry-run" in sys.argv
    if dry_run:
        print("🔧 Dry-run mode: rendering prompt only, no DeepSeek call")
    env = load_env()
    api_key = env["DEEPSEEK_API_KEY"]
    base_url = env.get("DEEPSEEK_BASE_URL", "https://api.deepseek.com/v1")
    model = env.get("DEEPSEEK_MODEL", "deepseek-chat")

    # User scenario: 查 5 个目录大小
    user_msg = (
        "查我电脑这 5 个目录大小(单位 GB):\n"
        "1. ~/Library/Caches\n"
        "2. ~/Library/Application Support\n"
        "3. ~/Downloads\n"
        "4. ~/.Trash\n"
        "5. ~/Library/Logs\n"
        "返回时每个目录一行,大小在前,路径在后。"
    )

    print("🔧 Rendering current system prompt (zh + en)...")
    prompt_zh = render_prompt("zh", "/Users/test/.kaya")
    prompt_en = render_prompt("en", "/Users/test/.kaya")
    print(f"   zh: {len(prompt_zh)} chars, en: {len(prompt_en)} chars")

    if dry_run:
        # Dump both prompts to stdout for manual review
        for locale, prompt in [("zh", prompt_zh), ("en", prompt_en)]:
            print(f"\n{'=' * 60}\n{locale.upper()} prompt ({len(prompt)} chars):\n{'=' * 60}")
            print(prompt)
        print("\n✅ Dry-run complete. Pass `--dry-run` removed to hit DeepSeek.")
        return 0

    # Test both locales — model might have been trained more on one
    failures = []
    for locale, prompt in [("zh", prompt_zh), ("en", prompt_en)]:
        print(f"\n🌐 Testing locale={locale}, model={model}...")
        response = call_deepseek(api_key, base_url, model, prompt, user_msg)
        first_cmd = extract_first_tool_call_command(response)
        content = response.get("choices", [{}])[0].get("message", {}).get("content", "")

        print(f"   first tool call: {first_cmd!r}")
        print(f"   content (preview): {content[:200]!r}")

        if first_cmd is None:
            failures.append(
                f"[{locale}] LLM did not call any tool at all — no echo/printf "
                "to check, but also no actionable verification."
            )
            continue

        # The "echo / printf" BLOCKED_BASES row covers both echo and printf
        # as command base. Assert the first command's first token is NOT
        # echo or printf.
        if FORBIDDEN_FIRST_TOKEN.match(first_cmd):
            failures.append(
                f"[{locale}] LLM first tool call starts with echo/printf: "
                f"{first_cmd!r}"
            )
            continue

        # Also assert no `echo` substring within the first command (catches
        # cases where the model tries `df -h ... ; echo ---` as a single
        # tool call — even if first token is fine, the trailing echo still
        # trips the gate).
        if re.search(r"\b(echo|printf)\b", first_cmd):
            failures.append(
                f"[{locale}] LLM first tool call contains echo/printf "
                f"mid-command: {first_cmd!r}"
            )
            continue

        print(f"   ✅ [{locale}] first tool call avoids echo/printf")

    # --- 5. Report ------------------------------------------------------------
    print("\n" + "=" * 60)
    if failures:
        print("❌ FAIL: round-118 echo-avoidance change is NOT effective")
        for f in failures:
            print(f"  - {f}")
        print(
            "\nNext steps:\n"
            "  1. Re-read the rendered prompt above — is the BLOCKED_BASES "
            "table prominent enough?\n"
            "  2. Consider adding more inline emphasis or moving the table "
            "earlier in the system prompt.\n"
            "  3. Or: the gate is correctly rejecting, but the LLM never "
            "read the new prompt — verify the deployed Rust binary is the "
            "one with round-118 changes (`cargo build -p kaya-core`)."
        )
        return 1
    print("✅ PASS: LLM first tool call avoids echo/printf in both locales")
    print(
        "\nNext steps:\n"
        "  1. Commit the round-118 policy_prompt.rs changes.\n"
        "  2. Run tests/live/verify_echo_avoidance.py again after any prompt "
        "edit to ensure no regression.\n"
        "  3. Expand the matrix (Task #64 chat-live.spec.ts) to cover "
        "thinking mode + tavily + abort + error recovery."
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())