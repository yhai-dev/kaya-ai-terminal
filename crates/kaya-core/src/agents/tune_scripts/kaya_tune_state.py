# kaya_tune_state.py — kaya agent-tune 共享状态写入器
#
# 由 agent-tune 目录下的 shell 脚本调用:
#   KAYA_TUNE_JSON=<payload> KAYA_TUNE_HOME=<~/.kaya> \
#     python3 kaya_tune_state.py <agent_id> <event> [statusline]
#
# 契约(隐私边界,与 docs/PRIVACY.md §8 一致):
#   - 只写**元数据**:agent_id / session_id / model / context_pct / cwd / event / ts;
#     绝不写 prompt、消息文本、工具入参、文件内容;
#   - 状态文件 ~/.kaya/agent-state/<agent>-<session>.json,0o600,同会话最新覆盖;
#   - stdin 为空 / 非法 JSON / 写文件失败 一律静默退出 0(hook 失败不能阻塞 agent);
#   - statusline 模式(第三个参数为 "statusline")无论成败都在 stdout 输出一行
#     兜底状态行,绝不让 agent TUI 因 statusline 命令失败而报错。
import hashlib
import json
import math
import re
import tempfile
import os
import subprocess
import sys
import time


def _pick(*vals):
    """多候选取第一个非空字符串(各家 stdin JSON 字段名不一致的防御)。"""
    for v in vals:
        if isinstance(v, str) and v.strip():
            return v.strip()
    return None


def _dig(obj, *keys):
    cur = obj
    for k in keys:
        if not isinstance(cur, dict):
            return None
        cur = cur.get(k)
    return cur


def _pct(*nums):
    """多候选取第一个数值,四舍五入并夹到 0-100。"""
    for n in nums:
        if isinstance(n, bool):
            continue
        if isinstance(n, (int, float)) and math.isfinite(n) and n >= 0:
            return max(0, min(100, int(round(float(n)))))
    return None


def _number(*nums):
    for n in nums:
        if isinstance(n, bool):
            continue
        try:
            value = float(n)
            if value == value and value >= 0:
                return int(round(value))
        except (TypeError, ValueError, OverflowError):
            pass
    return None


def _format_tokens(n):
    if n < 1000:
        return str(n)
    unit, divisor = ("M", 1000000) if n >= 1000000 else ("k", 1000)
    text = ("%.1f" % (float(n) / divisor)).rstrip("0").rstrip(".")
    return text + unit


def _short_path(path):
    home = os.path.expanduser("~")
    if path == home:
        return "~"
    if home and path.startswith(home.rstrip(os.sep) + os.sep):
        return "~" + path[len(home):]
    return path


# 固定单文件、最多32项；只缓存定位元数据，不缓存HEAD/文件正文。
_GIT_CACHE_LIMIT = 32
_GIT_CACHE_TTL = 5
_GIT_NEGATIVE_TTL = 1
_GIT_BUDGET = 0.5


def _run_git(cwd, deadline, *args):
    remaining = deadline - time.monotonic()
    if remaining <= 0:
        return None
    env = os.environ.copy()
    env["GIT_OPTIONAL_LOCKS"] = "0"
    env["GIT_TERMINAL_PROMPT"] = "0"
    try:
        result = subprocess.run(
            ["git", "-C", cwd] + list(args), stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL, universal_newlines=True,
            timeout=remaining, env=env,
        )
        if result.returncode == 0 and time.monotonic() <= deadline:
            return result.stdout.strip()
    except Exception:
        pass
    return None


def _metadata_stamp(path):
    try:
        st = os.stat(path)
        return [st.st_dev, st.st_ino, st.st_mtime_ns, st.st_size]
    except OSError:
        return None


def _cache_path():
    home = os.environ.get("KAYA_TUNE_HOME")
    return os.path.join(home, "agent-tune", "git-metadata-cache.json") if home else None


def _read_git_cache(path):
    try:
        with open(path, "r") as stream:
            data = json.loads(stream.read(131073))
        entries = data["entries"]
        if data["schema"] == 1 and isinstance(entries, dict) and len(entries) <= _GIT_CACHE_LIMIT:
            return entries
    except Exception:
        pass
    return {}


def _write_git_cache(path, entries):
    if not path:
        return
    temporary = None
    try:
        os.makedirs(os.path.dirname(path), mode=0o700, exist_ok=True)
        # 并发更新可丢一个缓存项（下次重算），不能产生半个JSON。
        bounded = dict(sorted(entries.items(), key=lambda item: item[1]["ts"], reverse=True)[:_GIT_CACHE_LIMIT])
        fd, temporary = tempfile.mkstemp(prefix=".git-cache-", dir=os.path.dirname(path))
        with os.fdopen(fd, "w") as stream:
            json.dump({"schema": 1, "entries": bounded}, stream)
        os.replace(temporary, path)
    except Exception:
        pass
    finally:
        if temporary:
            try:
                os.unlink(temporary)
            except OSError:
                pass


def _valid_locator(item, cwd, now):
    try:
        age = now - item["ts"]
        if item["cwd"] != cwd or age < 0:
            return False
        if item["root"] is None:
            return age < _GIT_NEGATIVE_TTL and item["stamp"] == _metadata_stamp(cwd)
        return (age < _GIT_CACHE_TTL
                and all(isinstance(item[k], str) and os.path.isabs(item[k]) and os.path.isdir(item[k])
                        for k in ("root", "git_dir", "common_dir"))
                and os.path.isfile(os.path.join(item["git_dir"], "HEAD"))
                and item["stamp"] == _metadata_stamp(os.path.join(item["root"], ".git")))
    except Exception:
        return False


def _head_branch(git_dir):
    try:
        with open(os.path.join(git_dir, "HEAD"), "r", encoding="ascii") as stream:
            head = stream.read(4097)
        if head.endswith("\n"):
            head = head[:-1]
        if re.fullmatch(r"(?:[0-9a-fA-F]{40}|[0-9a-fA-F]{64})", head):
            return head[:7]
        if not head.startswith("ref: refs/heads/"):
            return None
        ref = head[5:]
        if (len(head) > 4096 or ".." in ref or "@{" in ref
                or any(ord(c) < 33 or ord(c) == 127 or c in "~^:?*[\\" for c in ref)
                or ref.endswith(".")
                or any(not part or part.startswith(".") or part.endswith(".lock") for part in ref.split("/"))):
            return None
        return ref[len("refs/heads/"):]
    except Exception:
        return None


def _git_project(cwd):
    if not cwd or not os.path.isdir(cwd):
        return None, None
    cwd = os.path.realpath(cwd)
    now = time.time()
    key = hashlib.sha256(os.fsencode(cwd)).hexdigest()
    path = _cache_path()
    entries = _read_git_cache(path) if path else {}
    item = entries.get(key)
    if not _valid_locator(item, cwd, now):
        # 一次批量定位，共享绝对deadline；没有每个回退重新拿预算。
        metadata = _run_git(cwd, time.monotonic() + _GIT_BUDGET,
                            "rev-parse", "--path-format=absolute", "--show-toplevel",
                            "--absolute-git-dir", "--git-common-dir")
        rows = metadata.splitlines() if metadata else []
        item = {"cwd": cwd, "ts": now, "root": None, "stamp": _metadata_stamp(cwd)}
        if len(rows) == 3 and all(os.path.isabs(row) and os.path.isdir(row) for row in rows):
            root, git_dir, common_dir = map(os.path.realpath, rows)
            item.update(root=root, git_dir=git_dir, common_dir=common_dir,
                        stamp=_metadata_stamp(os.path.join(root, ".git")))
        # 读到损坏的其它entry不应阻止当前项写回。
        entries = {k: v for k, v in entries.items() if isinstance(v, dict) and isinstance(v.get("ts"), (int, float))}
        entries[key] = item
        _write_git_cache(path, entries)
    if item["root"] is None:
        return None, None
    branch = _head_branch(item["git_dir"])
    if branch is None:
        return None, None
    worktree = item["root"] if item["git_dir"] != item["common_dir"] else None
    return worktree, branch


def _sanitize(name):
    return "".join(
        c if (c.isascii() and (c.isalnum() or c in "-_")) else "_" for c in name
    )


def _printable(s):
    """剥掉非打印控制字符 —— model label 要原样进终端 stdout,
    控制字符(ESC 序列等)会被 TUI 直接解释(2026-10-15 review round-1 F4)。"""
    return "".join(c for c in s if c.isprintable())


def main():
    agent = _sanitize(sys.argv[1]) if len(sys.argv) > 1 else "unknown"
    event = (sys.argv[2] if len(sys.argv) > 2 else "").strip().lower()
    statusline = len(sys.argv) > 3 and sys.argv[3] in ("statusline", "render-only")
    render_only = len(sys.argv) > 3 and sys.argv[3] == "render-only"

    raw = os.environ.get("KAYA_TUNE_JSON") or ""
    try:
        data = json.loads(raw)
        if not isinstance(data, dict):
            data = {}
    except Exception:
        data = {}

    model_field = data.get("model")
    if isinstance(model_field, dict):
        model = _pick(
            model_field.get("display_name"),
            model_field.get("id"),
            model_field.get("name"),
        )
    else:
        model = _pick(
            model_field if isinstance(model_field, str) else None,
            data.get("model_name"),
        )
    session = _pick(
        data.get("session_id"),
        _dig(data, "session", "id"),
        data.get("thread-id"),  # codex notify payload
        data.get("thread_id"),
        _dig(data, "info", "id"),
    )
    cwd = _pick(
        data.get("cwd"),
        _dig(data, "workspace", "current_dir"),
        _dig(data, "workspace", "project_dir"),
    )
    pct = _pct(
        _dig(data, "context_window", "used_percentage"),
        _dig(data, "context", "used_percentage"),
        _dig(data, "context_usage", "percent"),
        _dig(data, "context_usage", "used_percentage"),
        _dig(data, "usage", "percent"),
    )
    current_usage = _dig(data, "context_window", "current_usage")
    usage_tokens = None
    if isinstance(current_usage, dict):
        usage_parts = [
            _number(current_usage.get(key))
            for key in (
                "input_tokens",
                "cache_creation_input_tokens",
                "cache_read_input_tokens",
            )
        ]
        if any(value is not None for value in usage_parts):
            usage_tokens = sum(value or 0 for value in usage_parts)
    used_tokens = _number(
        usage_tokens,
        _dig(data, "context_window", "used_tokens"),
        _dig(data, "context", "used_tokens"),
        _dig(data, "context_usage", "used_tokens"),
        data.get("used_tokens"),
    )
    total_tokens = _number(
        _dig(data, "context_window", "context_window_size"),
        _dig(data, "context_window", "total_tokens"),
        _dig(data, "context", "context_window_size"),
        data.get("context_window_size"),
        os.environ.get("CLAUDE_CODE_MAX_CONTEXT_TOKENS"),
    )
    if pct is None and total_tokens and used_tokens is not None:
        pct = _pct(used_tokens * 100.0 / total_tokens)
    effort = _pick(
        _dig(data, "effort", "level"),
        data.get("effort") if isinstance(data.get("effort"), str) else None,
        data.get("thinking_effort"),
        _dig(data, "thinking", "effort"),
        _dig(data, "model", "effort"),
        os.environ.get("CLAUDE_CODE_EFFORT_LEVEL"),
    ) or "default"

    try:
        home = os.environ.get("KAYA_TUNE_HOME") or ""
        if not render_only and home and session and session != "unknown":
            state_dir = os.path.join(home, "agent-state")
            os.makedirs(state_dir, mode=0o700, exist_ok=True)
            sid = session
            rec = {"agent_id": agent, "session_id": sid, "ts": int(time.time())}
            if event:
                rec["event"] = event
            if model:
                rec["model"] = model
            if pct is not None:
                rec["context_pct"] = pct
            if cwd:
                rec["cwd"] = cwd
            state_path = os.path.join(state_dir, "%s-%s.json" % (agent, _sanitize(sid)))
            if pct is None:
                try:
                    with open(state_path, "r") as existing_file:
                        existing = json.load(existing_file)
                    if isinstance(existing, dict) and "context_pct" in existing:
                        pct = _pct(existing["context_pct"])
                        if pct is not None:
                            rec["context_pct"] = pct
                except Exception:
                    pass
            fd = os.open(
                state_path,
                os.O_WRONLY | os.O_CREAT | os.O_TRUNC,
                0o600,
            )
            try:
                # mode 只对新建生效;既有 inode(手工创建/备份恢复/旧版
                # 残留)权限较宽时收紧到 0o600 契约。
                os.fchmod(fd, 0o600)
            except OSError:
                pass
            with os.fdopen(fd, "w") as f:
                json.dump(rec, f)
    except Exception:
        pass  # 写文件失败绝不非零退出(hook 失败不能阻塞 agent)

    if statusline:
        label = _printable(model or agent)
        parts = ["\U0001F916 %s" % label, "effort %s" % _printable(effort)]
        context = "ctx %d%%" % pct if pct is not None else "ctx —"
        if total_tokens is not None:
            used_display = (
                str(used_tokens)
                if used_tokens is not None
                else "?"
            )
            context += " (%s/%s)" % (
                used_display,
                _format_tokens(total_tokens),
            )
        parts.append(context)
        if cwd:
            parts.append("cwd %s" % _printable(_short_path(cwd)))
            worktree, branch = _git_project(cwd)
            if worktree:
                name = os.path.basename(worktree.rstrip(os.sep)) or worktree
                parts.append("worktree %s" % _printable(name))
            if branch:
                parts.append("branch %s" % _printable(branch))
        sys.stdout.write(" | ".join(parts) + "\n")


try:
    main()
except Exception:
    # statusline 场景连主流程都炸了也要给一行兜底,不能让 agent TUI 报错
    try:
        if len(sys.argv) > 3 and sys.argv[3] in ("statusline", "render-only"):
            sys.stdout.write(
                "\U0001F916 %s\n" % (sys.argv[1] if len(sys.argv) > 1 else "agent")
            )
    except Exception:
        pass
sys.exit(0)
